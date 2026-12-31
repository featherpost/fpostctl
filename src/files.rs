//! Writing files so that a crash or a power loss leaves the old one or the new one, whole.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::error::{CtlError, Result};
use crate::shown::root_advice;

/// `err` with the path it is about.
pub(crate) fn at(path: &Path, err: std::io::Error) -> CtlError {
    // Without the `.` of a path such as `/srv/blog/./Caddyfile.split`.
    let path: PathBuf = path.components().collect();
    CtlError::Failed(format!("{}: {err}{}", path.display(), root_advice(&err)))
}

/// The error for a file that cannot be read, with what to do when only root may.
pub(crate) fn cannot_read(path: &Path, err: &std::io::Error) -> CtlError {
    let (path, advice) = (path.display(), root_advice(err));
    CtlError::Failed(t!(
        en: "cannot read {path}: {err}{advice}",
        vi: "không đọc được {path}: {err}{advice}"
    ))
}

/// Writes a file through a temporary one beside it, synced to disk before it takes the name.
/// `mode`: its permissions; `None` keeps those of the file that is there.
pub(crate) fn replace(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    let mode = mode.or_else(|| {
        path.metadata()
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    });
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".fpostctl-tmp");
    let tmp = path.with_file_name(name);
    // One left by a crash may have other permissions.
    let _ = fs::remove_file(&tmp);
    let write = || {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode.unwrap_or(0o666))
            .open(&tmp)?;
        if let Some(mode) = mode {
            f.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    };
    if let Err(err) = write() {
        let _ = fs::remove_file(&tmp);
        return Err(at(path, err));
    }
    if let Some(parent) = path.parent() {
        sync_dir(parent);
    }
    Ok(())
}

/// Syncs the names in a folder to disk. Some file systems cannot, and then there is nothing to
/// be done about it.
pub(crate) fn sync_dir(dir: &Path) {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let _ = fs::File::open(dir).and_then(|d| d.sync_all());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(path: &Path) -> u32 {
        path.metadata().unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn replace_keeps_the_mode_or_sets_it_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        // Left by a crash.
        fs::write(dir.path().join("a.fpostctl-tmp"), "half, and longer").unwrap();
        replace(&path, b"new", None).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(mode(&path), 0o640);
        replace(&path, b"private", Some(0o600)).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_replace_names_the_path_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        fs::create_dir(&path).unwrap();
        let err = replace(&path, b"new", None).unwrap_err().to_string();
        assert!(err.starts_with(&path.display().to_string()), "{err}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
