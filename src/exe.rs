use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Keep a path Claude can invoke after an installer replaces a symlink target.
pub(crate) fn path_visible(executable: &Path) -> PathBuf {
    let path = std::env::var_os("PATH");
    let argv0 = std::env::args_os().next();
    resolve_path(executable, path.as_deref(), argv0.as_deref())
}

fn resolve_path(executable: &Path, path: Option<&OsStr>, argv0: Option<&OsStr>) -> PathBuf {
    let Ok(running) = executable.canonicalize() else {
        return executable.to_path_buf();
    };
    let same_file = |candidate: &Path| candidate.canonicalize().is_ok_and(|path| path == running);
    if let (Some(path), Some(name)) = (path, executable.file_name())
        && let Some(candidate) = std::env::split_paths(path)
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(name))
            .find(|candidate| same_file(candidate))
    {
        return candidate;
    }
    if let Some(argv0) = argv0
        && argv0
            .as_encoded_bytes()
            .iter()
            .any(|byte| std::path::is_separator(char::from(*byte)))
        && let Ok(candidate) = std::path::absolute(argv0)
        && same_file(&candidate)
    {
        return candidate;
    }
    executable.to_path_buf()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn executable_resolution_preserves_the_installer_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let cellar = tmp.path().join("cellar/1.0/bin");
        let bin = tmp.path().join("bin");
        let other = tmp.path().join("other");
        for dir in [&cellar, &bin, &other] {
            fs::create_dir_all(dir).unwrap();
        }
        let running = cellar.join("cswitch");
        let visible = bin.join("cswitch");
        fs::write(&running, "running executable").unwrap();
        fs::write(other.join("cswitch"), "another executable").unwrap();
        std::os::unix::fs::symlink(&running, &visible).unwrap();
        let path = std::env::join_paths([Path::new("relative"), &other, &bin]).unwrap();

        assert_eq!(resolve_path(&running, Some(&path), None), visible);
        assert_eq!(
            resolve_path(&running, None, Some(visible.as_os_str())),
            visible
        );
        assert_eq!(resolve_path(&visible, None, None), visible);
        assert_eq!(
            resolve_path(&running, None, Some(OsStr::new("cswitch"))),
            running
        );
    }
}
