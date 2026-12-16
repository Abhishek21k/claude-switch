use anyhow::Result;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Replace one file only after its complete contents have reached the filesystem.
pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    write_inner(path, bytes, true, false).map(|_| ())
}

/// Atomically replace a private file, creating it with owner-only access on Unix.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    if cfg!(unix) {
        write_inner(path, bytes, true, true).map(|_| ())
    } else {
        write(path, bytes)
    }
}

/// Publish a complete new private file, leaving an existing file untouched even in a race.
pub fn write_once(path: &Path, bytes: &[u8]) -> Result<bool> {
    write_inner(path, bytes, false, true)
}

fn write_inner(path: &Path, bytes: &[u8], replace: bool, private: bool) -> Result<bool> {
    let parent = path.parent().expect("file has a parent");
    fs::create_dir_all(parent)?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut index = 0;
    let (temporary, mut file) = loop {
        let candidate = parent.join(format!(
            ".{}.{}.{}.{}.tmp",
            path.file_name().unwrap().to_string_lossy(),
            std::process::id(),
            stamp,
            index
        ));
        match options.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => index += 1,
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| -> Result<bool> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if replace {
            fs::rename(&temporary, path)?;
            Ok(true)
        } else {
            match fs::hard_link(&temporary, path) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                Err(error) => Err(error.into()),
            }
        }
    })();
    let _ = fs::remove_file(temporary);
    result
}
