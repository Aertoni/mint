//! Shared discovery for installation and linting. Only read selected entries.
use std::collections::HashSet;
use std::io::{self, BufReader, Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use fs_err as fs;
use zip::ZipArchive;

use crate::providers::ReadSeek;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extensions {
    pub dll: bool,
    pub js: bool,
}

impl Extensions {
    pub fn any(self) -> bool {
        self.dll || self.js
    }
}

enum Source {
    File(PathBuf),
    Zip(usize),
}

pub(crate) struct ModPackage {
    archive: Option<ZipArchive<BufReader<fs::File>>>,
    pub empty: bool,
    pub pak_count: usize,
    pak: Option<Source>,
    pub extensions: Extensions,
    files: Vec<(String, Source)>,
}

// Apply Windows path rules on Linux / Proton too.
pub(crate) fn valid_component(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    !part.is_empty()
        && !part.ends_with(['.', ' '])
        && !part.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        && !part.chars().any(char::is_control)
        && !matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        && !["COM", "LPT"].iter().any(|p| {
            stem.strip_prefix(p).is_some_and(|n| {
                matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
}

pub(crate) fn check_path(path: &str) -> Result<()> {
    ensure!(
        path.split('/').all(valid_component),
        "unsafe file path {path:?}"
    );
    Ok(())
}

pub(crate) fn check_file_type(meta: &std::fs::Metadata) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "unexpected reparse point"
        );
    }
    ensure!(
        meta.is_dir() || meta.is_file(),
        "unexpected link or special file"
    );
    Ok(())
}

fn directory(dir: &Path, prefix: &str, entries: &mut Vec<(String, Source)>) -> Result<()> {
    let mut children = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    children.sort_by_key(|e| e.file_name());
    for child in children {
        let path = child.path();
        let name = child
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid filename in {}", dir.display()))?;
        if prefix.is_empty()
            && !matches!(
                name.to_ascii_lowercase().as_str(),
                "pak" | "dll" | "js" | "main.dll"
            )
        {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        check_file_type(&meta).with_context(|| path.display().to_string())?;
        ensure!(valid_component(&name), "unsafe filename {name:?}");
        let name = format!("{prefix}{name}");
        if meta.is_dir() {
            directory(&path, &format!("{name}/"), entries)?;
        } else {
            entries.push((name, Source::File(path)));
        }
    }
    Ok(())
}

fn at_path(name: &str, suffix: &str) -> bool {
    name.strip_suffix(suffix)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
}

impl ModPackage {
    pub fn open(path: &Path) -> Result<Self> {
        Self::scan(path, true)
    }

    // When extensions are disabled, ambiguous entry points must not block PAK integration.
    pub fn scan(path: &Path, extensions_enabled: bool) -> Result<Self> {
        let mut entries = Vec::new();
        let mut archive = None;
        let meta = fs::symlink_metadata(path)?;
        check_file_type(&meta)?;
        if meta.is_dir() {
            directory(path, "", &mut entries)?;
        } else if let Ok(mut zip) = ZipArchive::new(BufReader::new(fs::File::open(path)?)) {
            // Provider cache files have no extension. Inspect the central directory.
            for index in 0..zip.len() {
                let entry = zip.by_index_raw(index)?;
                let name = entry.name().replace('\\', "/");
                let name = name.strip_prefix("./").unwrap_or(&name);
                check_path(name.strip_suffix('/').unwrap_or(name))?;
                ensure!(!entry.is_symlink(), "link in archive: {name}");
                if entry.is_file() {
                    entries.push((name.to_owned(), Source::Zip(index)));
                }
            }
            archive = Some(zip);
        } else {
            let name = match path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str()
            {
                "dll" => "main.dll",
                "js" => "js/main.js",
                "zip" => bail!("invalid ZIP archive"),
                _ => "mod.pak",
            };
            entries.push((name.into(), Source::File(path.to_owned())));
        }
        let mut package = Self {
            empty: archive
                .as_ref()
                .map_or(entries.is_empty(), ZipArchive::is_empty),
            archive,
            pak_count: 0,
            pak: None,
            extensions: Extensions::default(),
            files: Vec::new(),
        };
        let mut js_root = None;
        for (name, _) in &entries {
            let lower = name.to_ascii_lowercase();
            if at_path(&lower, "js/main.js") {
                ensure!(
                    !extensions_enabled || js_root.is_none(),
                    "multiple js/main.js entry points"
                );
                js_root = Some(lower[..lower.len() - "main.js".len()].to_owned());
            }
        }
        let mut dlls = Vec::new();
        let mut destinations = HashSet::new();
        for (name, source) in entries {
            let lower = name.to_ascii_lowercase();
            if let Some(root) = &js_root
                && lower.starts_with(root)
            {
                package.extensions.js = true;
                if !extensions_enabled {
                    continue;
                }
                let relative = &name[root.len()..];
                ensure!(
                    destinations.insert(relative.to_lowercase()),
                    "duplicate script file {name}"
                );
                let relative = if relative.eq_ignore_ascii_case("main.js") {
                    "main.js"
                } else {
                    relative
                };
                package.files.push((format!("js/{relative}"), source));
            } else if lower.ends_with(".pak") {
                package.pak_count += 1;
                package.pak.get_or_insert(source);
            } else if lower.ends_with(".dll") {
                package.extensions.dll = true;
                if !extensions_enabled {
                    continue;
                }
                let rank = if at_path(&lower, "main.dll") {
                    0
                } else if lower.rsplit('/').nth(1) == Some("dll") {
                    1
                } else {
                    2
                };
                dlls.push((rank, name, source));
            }
        }
        dlls.sort_by_key(|(rank, _, _)| *rank);
        if let [first, second, ..] = dlls.as_slice() {
            ensure!(
                first.0 != second.0,
                "ambiguous DLL entry point: {} and {}",
                first.1,
                second.1
            );
        }
        if let Some((_, _, source)) = dlls.into_iter().next() {
            package.files.push(("main.dll".into(), source));
        }
        Ok(package)
    }

    pub fn pak(&mut self) -> Result<Option<Box<dyn ReadSeek>>> {
        match self.pak.take() {
            None => Ok(None),
            Some(Source::File(path)) => Ok(Some(Box::new(BufReader::new(fs::File::open(path)?)))),
            Some(Source::Zip(index)) => {
                let mut bytes = Vec::new();
                self.archive
                    .as_mut()
                    .unwrap()
                    .by_index(index)?
                    .read_to_end(&mut bytes)?;
                Ok(Some(Box::new(Cursor::new(bytes))))
            }
        }
    }

    pub fn extract_extensions(&mut self, dir: &Path) -> Result<Vec<String>> {
        let mut files = Vec::new();
        let mut remaining = 512 * 1024 * 1024;
        for (relative, source) in &self.files {
            let path = dir.join(relative);
            fs::create_dir_all(path.parent().unwrap())?;
            let mut target = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?;
            let reader: Box<dyn Read + '_> = match source {
                Source::File(path) => Box::new(fs::File::open(path)?),
                Source::Zip(index) => Box::new(self.archive.as_mut().unwrap().by_index(*index)?),
            };
            let size = io::copy(&mut reader.take(remaining + 1), &mut target)?;
            ensure!(size <= remaining, "extension files exceed 512 MiB");
            remaining -= size;
            files.push(relative.clone());
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::{ZipWriter, write::SimpleFileOptions};

    fn archive(path: &Path, files: &[&str]) {
        let mut zip = ZipWriter::new(fs::File::create(path).unwrap());
        for name in files {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(name.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn mixed_blob_preserves_scripts_and_selects_only_main_dll_and_first_pak() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cached-hash");
        archive(
            &path,
            &[
                "foo/dependency.dll",
                "foo/a.PAK",
                "foo/b.pak",
                "foo/MAIN.dll",
                r"foo\JS\Main.js",
                "foo/JS/lib/util.js",
                "other.js",
            ],
        );
        let mut package = ModPackage::open(&path).unwrap();
        assert_eq!(package.pak_count, 2);
        let mut pak = String::new();
        package
            .pak()
            .unwrap()
            .unwrap()
            .read_to_string(&mut pak)
            .unwrap();
        assert_eq!(pak, "foo/a.PAK");
        let dst = tmp.path().join("out");
        assert_eq!(package.extract_extensions(&dst).unwrap().len(), 3);
        assert_eq!(
            fs::read_to_string(dst.join("main.dll")).unwrap(),
            "foo/MAIN.dll"
        );
        assert_eq!(
            fs::read_to_string(dst.join("js/main.js")).unwrap(),
            r"foo\JS\Main.js"
        );
        assert_eq!(
            fs::read_to_string(dst.join("js/lib/util.js")).unwrap(),
            "foo/JS/lib/util.js"
        );
    }

    #[test]
    fn rejects_ambiguous_or_unsafe_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bad.zip");
        for entries in [
            &["a.dll", "b.dll"][..],
            &["x/js/main.js", "y/js/main.js"],
            &["js/main.js", "js/../other"],
            &[r"js\..\other"],
            &["/js/main.js"],
            &[r"C:\main.dll"],
            &["NUL.dll"],
            &["js/main.js", "js/a", "js/A"],
        ] {
            archive(&path, entries);
            assert!(ModPackage::open(&path).is_err(), "{entries:?}");
        }
        archive(&path, &["a.dll", "b.dll", "assets.pak"]);
        let mut disabled = ModPackage::scan(&path, false).unwrap();
        assert!(disabled.extensions.dll && disabled.pak().unwrap().is_some());
        assert!(disabled.files.is_empty());
        archive(&path, &["notjs/main.js"]);
        assert!(!ModPackage::open(&path).unwrap().extensions.any());
    }

    #[test]
    fn loose_mod_and_folder_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for name in ["dll/Example.dll", "js/main.js", "pak/Example.pak"] {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, name).unwrap();
            let package = ModPackage::open(&path).unwrap();
            assert_eq!(package.extensions.dll, name.ends_with(".dll"));
            assert_eq!(package.extensions.js, name.ends_with(".js"));
            assert_eq!(package.pak_count == 1, name.ends_with(".pak"));
        }
        let mut package = ModPackage::open(dir).unwrap();
        assert!(package.extensions.dll && package.extensions.js);
        assert!(package.pak().unwrap().is_some());
        assert_eq!(
            package.extract_extensions(&dir.join("out")).unwrap().len(),
            2
        );
    }

    #[test]
    fn extension_only_archives_skip_asset_lints() {
        use crate::mod_lints::{LintId, run_lints};
        use crate::providers::ModSpecification;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("extensions.zip");
        archive(&path, &["js/main.js", "native.dll"]);
        let result = run_lints(
            &[
                LintId::ARCHIVE_WITH_ONLY_NON_PAK_FILES,
                LintId::CONFLICTING,
                LintId::EMPTY_ARCHIVE,
            ]
            .into(),
            [(ModSpecification::new("extensions".into()), path)].into(),
            None,
        )
        .unwrap();
        assert!(
            result
                .archive_with_only_non_pak_files_mods
                .unwrap()
                .is_empty()
        );
        assert!(result.empty_archive_mods.unwrap().is_empty());
        assert!(result.conflicting_mods.unwrap().is_empty());
    }
}
