#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn codex_login_retries_an_interrupted_stage_and_preserves_home() {
    let tmp = TempDir::new().unwrap();
    let bin = tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let fake = bin.join("codex");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s|%s\\n' \"$*\" \"$CODEX_HOME\" >> \"$CODEX_TEST_LOG\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();

    let home = tmp.path().join("home");
    let base = home.join(".claude-switch");
    let stage = base.join("profiles/c");
    fs::create_dir_all(&stage).unwrap();
    fs::create_dir_all(home.join("project/nested")).unwrap();
    fs::create_dir_all(home.join(".codex")).unwrap();
    let planted = [
        ("top", b"top-level bytes".as_slice()),
        ("project/nested/data", b"nested bytes".as_slice()),
        (".codex/config.toml", b"model = 'fixture'\n".as_slice()),
    ];
    for (path, bytes) in planted {
        fs::write(home.join(path), bytes).unwrap();
    }
    fs::write(stage.join(".cswitch-login-stage"), b"codex\nc\n").unwrap();
    fs::write(stage.join("local"), b"interrupted login").unwrap();
    symlink(home.join("project"), stage.join("linked-project")).unwrap();

    let home_entries = || {
        let mut entries: Vec<_> = fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        entries.sort();
        entries
    };
    let before = home_entries();
    let log = tmp.path().join("codex-calls");
    let path =
        std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cswitch"))
        .args(["login", "c", "--tool", "codex"])
        .env("HOME", &home)
        .env("PATH", path)
        .env_remove("CODEX_HOME")
        .env("CODEX_TEST_LOG", &log)
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("Codex login did not complete for profile 'c'"),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(log).unwrap(),
        format!("login|{}\n", stage.display())
    );
    assert!(!stage.exists());
    let registry = base.join("registry.json");
    if registry.exists() {
        let registry: serde_json::Value =
            serde_json::from_slice(&fs::read(registry).unwrap()).unwrap();
        assert!(registry["profiles"].get("c").is_none());
    }
    assert_eq!(home_entries(), before);
    for (path, bytes) in planted {
        assert_eq!(fs::read(home.join(path)).unwrap(), bytes);
    }
}
