use std::fs;
use std::io::{BufReader, Write};
use std::path::Path;
use std::process::Command;

use mint_lib::mod_info::Meta;
use zip::{ZipWriter, write::SimpleFileOptions};

fn metadata(path: &Path) -> Meta {
    let mut file = BufReader::new(fs::File::open(path).unwrap());
    let pak = repak::PakBuilder::new().reader(&mut file).unwrap();
    postcard::from_bytes(&pak.get("meta", &mut file).unwrap()).unwrap()
}

#[test]
fn failed_import_preserves_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("ue4ss/0.31.0/UE4SSL.zip");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "original").unwrap();
    let corrupt = tmp.path().join("bad.zip");
    fs::write(&corrupt, vec![0; 4_982_822]).unwrap();
    assert!(mint::ue4ss::import_runtime(tmp.path(), &corrupt).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "original");
}

#[test]
fn cli_ue4ss_flags_are_mutually_exclusive() {
    for command in ["integrate", "profile"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mint"));
        cmd.args([command, "--ue4ss", "--no-ue4ss"]);
        if command == "profile" {
            cmd.arg("default");
        }
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    }
}

/// Run with MINT_TEST_GAME_PAK and MINT_TEST_UE4SSL pointing to the two input files.
/// All writes are isolated from the actual game and the user's mint profile.
#[test]
#[ignore = "requires the DRG game pak and pinned UE4SSL.zip"]
fn offline_install_switch_and_uninstall() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let input = fs::canonicalize(std::env::var_os("MINT_TEST_GAME_PAK").unwrap()).unwrap();
    let runtime = std::env::var_os("MINT_TEST_UE4SSL").unwrap();
    let paks = root.join("Content/Paks");
    let bin = root.join("Binaries/Win64");
    fs::create_dir_all(&paks).unwrap();
    fs::create_dir_all(&bin).unwrap();
    let game = paks.join("FSD-WindowsNoEditor.pak");
    #[cfg(unix)]
    std::os::unix::fs::symlink(input, &game).unwrap();
    #[cfg(not(unix))]
    fs::copy(input, &game).unwrap();
    let output = paks.join("mods_P.pak");
    let mixed = root.join("Mixed.zip");
    let mut zip = ZipWriter::new(fs::File::create(&mixed).unwrap());
    for (name, contents) in [
        (
            "wrapper/assets.pak",
            include_bytes!("../test_assets/lints/non_asset_files.pak").as_slice(),
        ),
        ("wrapper/main.dll", b"inert test data"),
        ("wrapper/js/main.js", b"// example"),
        ("wrapper/js/lib.js", b"// library"),
    ] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(contents).unwrap();
    }
    zip.finish().unwrap();
    let script = root.join("Second.js");
    fs::write(&script, "// another script").unwrap();
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mint"));
        cmd.arg("--appdata")
            .arg(root.join("app"))
            .args(["integrate", "-f"])
            .arg(&game);
        cmd
    };
    let mods = bin.join("ue4ss/mods");
    assert!(
        command()
            .arg("--ue4ss-zip")
            .arg(runtime)
            .arg("-m")
            .args([&mixed, &script])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(metadata(&output).mods.len(), 2);
    assert!(bin.join("dwmapi.dll").is_file());
    assert!(mods.join("UE4SSL.JavaScript/main.dll").is_file());
    assert!(
        mods.join("UE4SSL.JavaScript.Framework/js/main.js")
            .is_file()
    );
    assert!(mods.join("Mixed/js/lib.js").is_file());
    assert!(mods.join("Mixed/main.dll").is_file());
    let user_file = mods.join("Mixed/config.ini");
    fs::write(&user_file, "user data").unwrap();
    assert!(
        command()
            .args(["--ue4ss", "-m"])
            .arg(&script)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(metadata(&output).mods[0].name, "Second.js");
    assert!(!mods.join("Mixed/main.dll").exists());
    assert!(mods.join("Second/js/main.js").is_file());
    assert!(
        command()
            .arg("-m")
            .args([&mixed, &script])
            .status()
            .unwrap()
            .success()
    );
    let meta = metadata(&output);
    assert_eq!(meta.mods.len(), 1);
    assert_eq!(meta.mods[0].name, "Mixed.zip");
    assert!(!bin.join("dwmapi.dll").exists());
    assert!(!mods.join("Second/js/main.js").exists());
    assert!(
        command()
            .args(["--ue4ss", "-m"])
            .arg(&mixed)
            .status()
            .unwrap()
            .success()
    );
    mint::integrate::uninstall(&game, Default::default()).unwrap();
    assert!(!output.exists());
    assert!(!bin.join("dwmapi.dll").exists());
    assert!(!bin.join("mint-ue4ss-manifest.json").exists());
    assert!(!mods.join("Mixed/js/main.js").exists());
    assert_eq!(fs::read_to_string(user_file).unwrap(), "user data");
}
