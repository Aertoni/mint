use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use fs_err as fs;
use mint_lib::DRGInstallation;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::runtime;
use crate::mod_package::{check_file_type, check_path};

const MANIFEST: &str = "mint-ue4ss-manifest.json";
const STANDARD_DLLS: [&str; 2] = ["UE4SS.dll", "ue4ss/UE4SS.dll"];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InstallationStatus {
    NotInstalled,
    Installed(semver::Version),
    External,
    Incomplete,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Manifest {
    version: String,
    files: BTreeMap<String, String>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: runtime::VERSION.to_owned(),
            files: BTreeMap::new(),
        }
    }
}

fn digest(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(hex::encode(hash.finalize()))
}

// Reject links even if they lead to a missing file. A manifest from disk is untrusted.
fn exists(bin: &Path, relative: &str) -> Result<bool> {
    check_path(relative)?;
    let mut path = bin.to_owned();
    for part in relative.split('/') {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) => check_file_type(&meta).with_context(|| path.display().to_string())?,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

fn allowed(path: &str) -> bool {
    runtime::FILES.contains(&path)
        || matches!(
            path.split('/').collect::<Vec<_>>().as_slice(),
            ["ue4ss", "mods", _, "main.dll"] | ["ue4ss", "mods", _, "js", _, ..]
        )
}

/// Check the runtime in the selected game, independently of the cache and mod list.
pub(crate) fn installation_status(pak: &Path) -> Result<InstallationStatus> {
    let game = DRGInstallation::from_pak_path(pak)?;
    ensure!(pak.is_file(), "DRG pak not found");
    let bin = game.binaries_directory();
    let Some(manifest) = Manifest::read(&bin)? else {
        for dll in STANDARD_DLLS
            .into_iter()
            .chain(["UE4SSL.dll", "ue4ss/UE4SSL.dll"])
        {
            if exists(&bin, dll)? && bin.join(dll).is_file() {
                return Ok(InstallationStatus::External);
            }
        }
        return Ok(InstallationStatus::NotInstalled);
    };

    for path in runtime::FILES {
        let Some(expected) = manifest.files.get(path) else {
            return Ok(InstallationStatus::Incomplete);
        };
        if !exists(&bin, path)? || digest(&bin.join(path))? != *expected {
            return Ok(InstallationStatus::Incomplete);
        }
    }
    Ok(InstallationStatus::Installed(manifest.version.parse()?))
}

impl Manifest {
    fn read(bin: &Path) -> Result<Option<Self>> {
        if let Ok(meta) = fs::symlink_metadata(bin) {
            check_file_type(&meta).with_context(|| bin.display().to_string())?;
        }
        if !exists(bin, MANIFEST)? {
            return Ok(None);
        }
        let manifest = serde_json::from_slice(&fs::read(bin.join(MANIFEST))?)
            .context("invalid UE4SS manifest")?;
        Ok(Some(manifest))
    }

    pub fn record(&mut self, stage: &Path, relative: String) -> Result<()> {
        let hash = digest(&stage.join(&relative))?;
        self.files.insert(relative, hash);
        Ok(())
    }

    /// Verify ownership before replacing anything. Leave configs, logs and user mods alone.
    pub fn changes(&self, bin: &Path, stage: &Path) -> Result<Vec<String>> {
        let old = Self::read(bin)?;
        if old.is_none() && self.files.is_empty() {
            return Ok(Vec::new());
        }
        let old = old.unwrap_or_default();
        if !self.files.is_empty() {
            for entry in STANDARD_DLLS {
                ensure!(
                    !exists(bin, entry)?,
                    "existing UE4SS installation at {entry}"
                );
            }
        }
        let mut changes = Vec::new();
        for path in old
            .files
            .keys()
            .chain(self.files.keys())
            .collect::<BTreeSet<_>>()
        {
            ensure!(allowed(path), "unexpected UE4SS manifest path {path:?}");
            let previous = old.files.get(path);
            let next = self.files.get(path);
            if exists(bin, path)? {
                let expected = previous
                    .with_context(|| format!("UE4SS file already exists outside mint: {path}"))?;
                ensure!(
                    digest(&bin.join(path))? == *expected,
                    "UE4SS file changed outside mint: {path}"
                );
                if previous == next {
                    continue;
                }
            } else if next.is_none() {
                continue;
            }
            changes.push(path.clone());
        }
        if !self.files.is_empty() {
            fs::write(stage.join(MANIFEST), serde_json::to_vec_pretty(self)?)?;
        }
        changes.push(MANIFEST.into());
        Ok(changes)
    }
}

/// Each destination is backed up on the same filesystem before its replacement.
/// A missing staged file denotes a removal.
pub(super) fn apply(work: tempfile::TempDir, changes: Vec<(PathBuf, PathBuf)>) -> Result<()> {
    let mut applied = Vec::new();
    let result = (|| -> Result<()> {
        for (target, staged) in &changes {
            let backup = work.path().join(format!("old-{}", applied.len()));
            let original = if target.try_exists()? {
                ensure!(
                    fs::symlink_metadata(target)?.is_file(),
                    "expected regular file at {}",
                    target.display()
                );
                fs::rename(target, &backup)?;
                Some(backup)
            } else {
                None
            };
            applied.push((target, original));
            if staged.try_exists()? {
                fs::create_dir_all(target.parent().unwrap())?;
                fs::rename(staged, target)?;
            }
        }
        Ok(())
    })();
    if let Err(reason) = result {
        let mut errors = Vec::new();
        for (target, backup) in applied.into_iter().rev() {
            if let Err(e) = fs::remove_file(target)
                && e.kind() != ErrorKind::NotFound
            {
                errors.push(e.to_string());
            }
            if let Some(backup) = backup
                && let Err(e) = fs::rename(backup, target)
            {
                errors.push(e.to_string());
            }
        }
        if !errors.is_empty() {
            anyhow::bail!(
                "{reason:#}. Recovery files in {}. {}",
                work.keep().display(),
                errors.join(", ")
            );
        }
        return Err(reason);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync(bin: &Path, files: &[(&str, &str)]) -> Result<()> {
        let work = tempfile::tempdir_in(bin)?;
        let mut manifest = Manifest::default();
        for (relative, contents) in files {
            let path = work.path().join(relative);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&path, contents)?;
            manifest.record(work.path(), relative.to_string())?;
        }
        let changes = manifest
            .changes(bin, work.path())?
            .iter()
            .map(|name| (bin.join(name), work.path().join(name)))
            .collect();
        apply(work, changes)
    }

    #[test]
    fn status_tracks_the_selected_games_runtime() -> Result<()> {
        use InstallationStatus::*;

        let root = tempfile::tempdir()?;
        let paks = root.path().join("Content/Paks");
        let pak = paks.join("FSD-WindowsNoEditor.pak");
        let bin = root.path().join("Binaries/Win64");
        fs::create_dir_all(&paks)?;
        fs::create_dir_all(&bin)?;
        assert!(installation_status(&pak).is_err());
        fs::write(&pak, [])?;
        assert_eq!(installation_status(&pak)?, NotInstalled);

        let files = runtime::FILES.map(|name| (name, "runtime"));
        sync(&bin, &files)?;
        let installed = Installed(runtime::VERSION.parse()?);
        assert_eq!(installation_status(&pak)?, installed);
        let plugin = bin.join("ue4ss/mods/UE4SSL.JavaScript/main.dll");
        fs::remove_file(&plugin)?;
        assert_eq!(installation_status(&pak)?, Incomplete);
        sync(&bin, &files)?;
        assert_eq!(installation_status(&pak)?, installed);
        fs::write(&plugin, "modified")?;
        assert_eq!(installation_status(&pak)?, Incomplete);
        fs::remove_file(&plugin)?;
        sync(&bin, &[])?;
        assert_eq!(installation_status(&pak)?, NotInstalled);
        Ok(())
    }

    #[test]
    fn status_distinguishes_external_ue4ss_from_an_unrelated_proxy() -> Result<()> {
        use InstallationStatus::*;

        let root = tempfile::tempdir()?;
        let pak = root.path().join("Content/Paks/FSD-WinGDK.pak");
        let bin = root.path().join("Binaries/WinGDK");
        fs::create_dir_all(pak.parent().unwrap())?;
        fs::create_dir_all(bin.join("ue4ss"))?;
        fs::write(&pak, [])?;
        fs::write(bin.join("dwmapi.dll"), "unrelated")?;
        assert_eq!(installation_status(&pak)?, NotInstalled);
        for dll in ["UE4SS.dll", "ue4ss/UE4SS.dll", "ue4ss/UE4SSL.dll"] {
            fs::write(bin.join(dll), "external")?;
            assert_eq!(installation_status(&pak)?, External);
            fs::remove_file(bin.join(dll))?;
        }
        fs::write(bin.join(MANIFEST), "invalid")?;
        assert!(installation_status(&pak).is_err());
        Ok(())
    }

    #[test]
    fn profile_changes_repair_update_and_remove_only_managed_files() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path();
        let a = "ue4ss/mods/A/main.dll";
        let b = "ue4ss/mods/B/js/main.js";
        sync(bin, &[(a, "v1"), (b, "v1")]).unwrap();
        let user_file = bin.join("ue4ss/mods/A/config.ini");
        fs::write(&user_file, "custom").unwrap();
        fs::remove_file(bin.join(b)).unwrap();
        sync(bin, &[(a, "v2"), (b, "v1")]).unwrap();
        assert_eq!(fs::read_to_string(bin.join(a)).unwrap(), "v2");
        assert_eq!(fs::read_to_string(bin.join(b)).unwrap(), "v1");
        sync(bin, &[(a, "v2")]).unwrap();
        assert!(!bin.join(b).exists());
        sync(bin, &[]).unwrap();
        sync(bin, &[]).unwrap();
        assert!(!bin.join(a).exists());
        assert!(!bin.join(MANIFEST).exists());
        assert_eq!(fs::read_to_string(user_file).unwrap(), "custom");
    }

    #[test]
    fn refuses_unowned_modified_and_out_of_scope_files() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path();
        let name = "dwmapi.dll";
        fs::write(bin.join(name), "manual").unwrap();
        assert!(sync(bin, &[(name, "v1")]).is_err());
        assert_eq!(fs::read_to_string(bin.join(name)).unwrap(), "manual");
        fs::remove_file(bin.join(name)).unwrap();
        sync(bin, &[(name, "v1")]).unwrap();
        fs::write(bin.join(name), "modified").unwrap();
        assert!(sync(bin, &[]).is_err());
        assert_eq!(fs::read_to_string(bin.join(name)).unwrap(), "modified");
        for bad in ["game.exe", "ue4ss/mods/A/js/../../../../game.exe"] {
            let manifest = Manifest {
                files: [(bad.into(), "hash".into())].into(),
                ..Default::default()
            };
            fs::write(bin.join(MANIFEST), serde_json::to_vec(&manifest).unwrap()).unwrap();
            assert!(sync(bin, &[]).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_in_game_directory() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("ue4ss")).unwrap();
        assert!(sync(root.path(), &[("ue4ss/UE4SSL.dll", "new")]).is_err());
        assert!(!outside.path().join("UE4SSL.dll").exists());
    }

    #[test]
    fn failure_restores_replaced_and_removed_files() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir_in(root.path()).unwrap();
        let target = root.path().join("mods_P.pak");
        let obsolete = root.path().join("obsolete");
        let staged = work.path().join("pak");
        fs::write(&target, "old").unwrap();
        fs::write(&obsolete, "still here").unwrap();
        fs::write(&staged, "new").unwrap();
        let changes = vec![
            (target.clone(), staged),
            (obsolete.clone(), work.path().join("absent")),
            (root.path().to_owned(), work.path().join("invalid")),
        ];
        assert!(apply(work, changes).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "old");
        assert_eq!(fs::read_to_string(obsolete).unwrap(), "still here");
    }
}
