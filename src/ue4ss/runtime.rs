//! The fixed MintCat stable release includes the matching JavaScript framework.
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use fs_err as fs;
use sha2::{Digest, Sha256};
use zip::ZipArchive;

pub(crate) const VERSION: &str = "0.31.0";
const SHA256: &str = "e4af3674571d79860a1522bb98ccddbe27a7132718b4d1817e73c12f48625890";
const SIZE: u64 = 4_982_822;
const ORIGINS: [&str; 2] = [
    "https://yuri-oss-sg.oss-ap-southeast-1.aliyuncs.com",
    "https://yuri-oss-hz.oss-cn-hangzhou.aliyuncs.com",
];
pub(super) const FILES: [&str; 4] = [
    "dwmapi.dll",
    "ue4ss/UE4SSL.dll",
    "ue4ss/mods/UE4SSL.JavaScript/main.dll",
    "ue4ss/mods/UE4SSL.JavaScript.Framework/js/main.js",
];

#[derive(Debug, thiserror::Error)]
#[error("Couldn't download UE4SS-Lite {VERSION}. Retry or use --ue4ss-zip PATH. {0}")]
pub struct DownloadError(String);

fn cache_path(cache: &Path) -> PathBuf {
    cache.join("ue4ss").join(VERSION).join("UE4SSL.zip")
}

fn verified(reader: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(SIZE + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == SIZE && hex::encode(Sha256::digest(&bytes)) == SHA256,
        "expected UE4SSL.zip {VERSION} with SHA-256 {SHA256}"
    );
    Ok(bytes)
}

fn store(cache: &Path, bytes: &[u8]) -> Result<()> {
    let path = cache_path(cache);
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.persist(path)?;
    Ok(())
}

pub fn import_runtime(cache: &Path, zip: &Path) -> Result<()> {
    let bytes =
        verified(fs::File::open(zip)?).context("The selected ZIP could not be verified.")?;
    store(cache, &bytes)
}

fn load(cache: &Path) -> Result<Vec<u8>> {
    if let Ok(file) = fs::File::open(cache_path(cache))
        && let Ok(bytes) = verified(file)
    {
        return Ok(bytes);
    }
    tracing::info!("Downloading UE4SS-Lite {VERSION}");
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| DownloadError(e.to_string()))?;
    let mut errors = Vec::new();
    for origin in ORIGINS {
        let url = format!("{origin}/releases/ue4ssl/windows/stable/{VERSION}/UE4SSL.zip");
        let result = client
            .get(url)
            .send()
            .and_then(|response| response.error_for_status())
            .map_err(anyhow::Error::from)
            .and_then(verified);
        match result {
            Ok(bytes) => {
                store(cache, &bytes)?;
                return Ok(bytes);
            }
            Err(e) => errors.push(format!("{e:#}")),
        }
    }
    Err(DownloadError(errors.join(", ")).into())
}

pub(super) fn stage(cache: &Path, output: &Path) -> Result<()> {
    let mut zip = ZipArchive::new(Cursor::new(load(cache)?))?;
    for relative in FILES {
        let mut entry = zip
            .by_name(relative)
            .with_context(|| format!("missing {relative}"))?;
        let path = output.join(relative);
        fs::create_dir_all(path.parent().unwrap())?;
        std::io::copy(&mut entry, &mut fs::File::create(path)?)?;
    }
    Ok(())
}
