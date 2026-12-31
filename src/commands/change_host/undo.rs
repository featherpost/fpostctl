//! `.change-host/`: the files from before a change of address. The folder is there only while
//! a change is unfinished, and only complete: it gets its name last and loses it first.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::files::{at, replace, sync_dir};
use crate::snapshot::private_dir;
use crate::state::CHANGE_DIR;
use crate::ui::Ui;

/// The list of the files, inside the folder.
const LIST: &str = "files.json";

/// A file as it was before the change.
#[derive(Serialize, Deserialize)]
struct Before {
    /// Relative to the deployment folder, or absolute.
    path: PathBuf,
    /// The name of its copy in the folder; `None` when there was no such file.
    copy: Option<String>,
}

/// The folder while it is being made or removed.
fn unnamed(dir: &Path) -> PathBuf {
    dir.join(format!("{CHANGE_DIR}.tmp"))
}

/// Whether a change did not finish.
pub(super) fn is_there(dir: &Path) -> bool {
    dir.join(CHANGE_DIR).exists()
}

/// Copies the files into a new folder.
pub(super) fn save(dir: &Path, paths: &[PathBuf]) -> Result<()> {
    let tmp = unnamed(dir);
    let saved = fill(dir, &tmp, paths).and_then(|()| {
        // The folder counts from here on, also after a power loss.
        sync_dir(&tmp);
        fs::rename(&tmp, dir.join(CHANGE_DIR))?;
        sync_dir(dir);
        Ok(())
    });
    if saved.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    saved
}

fn fill(dir: &Path, tmp: &Path, paths: &[PathBuf]) -> Result<()> {
    if tmp.exists() {
        fs::remove_dir_all(tmp)?;
    }
    private_dir(tmp, false)?;
    let mut list: Vec<Before> = Vec::new();
    for path in paths {
        let from = dir.join(path);
        remove_folder(&from)?;
        if !from.exists() {
            list.push(Before {
                path: path.clone(),
                copy: None,
            });
            continue;
        }
        let mut name = from
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // A Caddyfile elsewhere can have the name of another file.
        while name == LIST || list.iter().any(|b| b.copy.as_ref() == Some(&name)) {
            name.insert(0, '_');
        }
        let to = tmp.join(&name);
        // The copy has the file's mode, which it needs when it is put back.
        fs::copy(&from, &to).map_err(|e| at(&from, e))?;
        if path == Path::new(".env") {
            fs::set_permissions(&to, fs::Permissions::from_mode(0o600))?;
        }
        fs::File::open(&to)?.sync_all()?;
        list.push(Before {
            path: path.clone(),
            copy: Some(name),
        });
    }
    let text = serde_json::to_string(&list).map_err(std::io::Error::from)?;
    let to = tmp.join(LIST);
    fs::write(&to, text)?;
    fs::File::open(&to)?.sync_all()?;
    Ok(())
}

/// Removes an empty folder where a file belongs: Docker makes one when a container mounts a
/// file that is not there.
fn remove_folder(path: &Path) -> Result<()> {
    if path.is_dir() {
        fs::remove_dir(path).map_err(|e| at(path, e))?;
    }
    Ok(())
}

fn list(dir: &Path) -> Result<Vec<Before>> {
    let path = dir.join(CHANGE_DIR).join(LIST);
    let text = fs::read_to_string(&path).map_err(|e| at(&path, e))?;
    serde_json::from_str(&text).map_err(|e| at(&path, e.into()))
}

/// Puts every file back as it was; those that were not there stay until [`remove_new_files`].
/// Doing it again does no harm.
pub(super) fn put_back_files(dir: &Path) -> Result<()> {
    for before in list(dir)? {
        let Some(name) = before.copy else { continue };
        let copy = dir.join(CHANGE_DIR).join(name);
        let to = dir.join(&before.path);
        let old = fs::read(&copy).map_err(|e| at(&copy, e))?;
        if fs::read(&to).is_ok_and(|now| now == old) {
            continue;
        }
        let mode = copy.metadata().map_err(|e| at(&copy, e))?.permissions();
        remove_folder(&to)?;
        replace(&to, &old, Some(mode.mode() & 0o7777))?;
    }
    Ok(())
}

/// Removes the files that were not there before. Only once no container mounts them: after a
/// restart of the machine, Docker would make a folder in the place of a missing one, and Caddy
/// could not start.
pub(super) fn remove_new_files(dir: &Path) -> Result<()> {
    for before in list(dir)?.iter().filter(|b| b.copy.is_none()) {
        let path = dir.join(&before.path);
        remove_folder(&path)?;
        match fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(at(&path, e)),
            _ => {}
        }
    }
    Ok(())
}

/// Ends the change: from here on the folder does not count, even when it cannot be removed.
pub(super) fn finish(dir: &Path, ui: &mut Ui) -> Result<()> {
    let tmp = unnamed(dir);
    if tmp.exists() {
        fs::remove_dir_all(&tmp)?;
    }
    fs::rename(dir.join(CHANGE_DIR), &tmp)?;
    sync_dir(dir);
    if let Err(e) = fs::remove_dir_all(&tmp) {
        let shown = tmp.display();
        ui.warn(&t!(
            en: "could not remove {shown}: {e}. Delete it by hand: it holds a copy of .env with its secrets",
            vi: "không xóa được {shown}: {e}. Hãy tự xóa thư mục này: trong đó có bản sao của .env kèm các khóa bí mật"
        ));
    }
    Ok(())
}
