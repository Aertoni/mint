mod manifest;
mod runtime;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use fs_err as fs;
use mint_lib::{DRGInstallation, mod_info::ModInfo};

use crate::mod_package::{ModPackage, valid_component};
use manifest::Manifest;
pub(crate) use manifest::{InstallationStatus, installation_status};
pub(crate) use runtime::VERSION;
pub use runtime::{DownloadError, import_runtime};

fn install_name(info: &ModInfo) -> Result<String> {
    let name = if info.modio_id.is_some() {
        info.spec
            .url
            .split('#')
            .next()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
    } else {
        let path = Path::new(&info.name);
        if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "zip" | "js" | "dll"))
        {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&info.name)
        } else {
            &info.name
        }
    };
    let name = name.trim();
    ensure!(
        valid_component(name) && !name.to_ascii_lowercase().starts_with("ue4ssl."),
        "invalid or reserved UE4SS mod name {name:?}"
    );
    Ok(name.to_owned())
}

/// Build the pak, hook and optional extensions together before touching live files.
pub(crate) struct Deployment {
    work: tempfile::TempDir,
    stage: PathBuf,
    manifest: Manifest,
    names: HashSet<String>,
}

impl Deployment {
    pub fn new(game: &DRGInstallation) -> Result<Self> {
        let work = tempfile::Builder::new()
            .prefix(".mint-")
            .tempdir_in(&game.root)?;
        let stage = work.path().join("bin");
        fs::create_dir(&stage)?;
        Ok(Self {
            work,
            stage,
            manifest: Manifest::default(),
            names: HashSet::new(),
        })
    }

    pub fn pak(&self) -> PathBuf {
        self.work.path().join("mods_P.pak")
    }

    pub fn add(&mut self, info: &ModInfo, package: &mut ModPackage) -> Result<()> {
        let name = install_name(info)?;
        ensure!(
            self.names.insert(name.to_lowercase()),
            "duplicate UE4SS directory {name}"
        );
        let dir = format!("ue4ss/mods/{name}");
        for relative in package.extract_extensions(&self.stage.join(&dir))? {
            self.manifest
                .record(&self.stage, format!("{dir}/{relative}"))?;
        }
        Ok(())
    }

    pub fn commit(mut self, game: &DRGInstallation, cache: Option<&Path>) -> Result<()> {
        if !self.names.is_empty() {
            runtime::stage(cache.context("missing UE4SS cache directory")?, &self.stage)?;
            for name in runtime::FILES {
                self.manifest.record(&self.stage, name.into())?;
            }
        }
        let bin = game.binaries_directory();
        let files = self.manifest.changes(&bin, &self.stage)?;
        let mut changes = vec![(game.paks_path().join("mods_P.pak"), self.pak())];
        #[cfg(feature = "hook")]
        {
            let name = game.installation_type.hook_dll_name();
            let target = bin.join(name);
            let staged = self.stage.join(name);
            let hook = include_bytes!(env!("CARGO_CDYLIB_FILE_HOOK_hook"));
            if !self.pak().exists() {
                changes.push((target, staged));
            } else if fs::read(&target).as_deref().ok() != Some(hook.as_slice()) {
                fs::write(&staged, hook)?;
                changes.push((target, staged));
            }
        }
        changes.extend(
            files
                .iter()
                .map(|path| (bin.join(path), self.stage.join(path))),
        );
        manifest::apply(self.work, changes)?;
        for path in files {
            let path = bin.join(path);
            for parent in path.ancestors().skip(1).take_while(|p| *p != bin) {
                if fs::remove_dir(parent).is_err() {
                    break;
                }
            }
        }
        Ok(())
    }
}
