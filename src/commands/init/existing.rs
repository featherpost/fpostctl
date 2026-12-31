//! Finds a blog that is already on this machine, so `init` does not set up a second one by
//! accident.

use std::path::{Path, PathBuf};

use crate::dir::HOME_DIR_NAME;
use crate::error::{CtlError, Result};
use crate::runner::{Runner, cmd};
use crate::state::{CtlFile, FILE_NAME};

/// What every Featherpost image has in its name.
const IMAGE: &str = "featherpost/featherpost";
/// One line per container: its name, its Compose folder and its image. Docker turns `\t` into
/// a tab.
const FORMAT: &str =
    r#"{{.Names}}\t{{.Label "com.docker.compose.project.working_dir"}}\t{{.Image}}"#;

/// A blog that is already there.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum Found {
    /// A finished deployment in this folder.
    Done(PathBuf),
    /// An `init` that stopped before its end, in this folder.
    HalfWay(PathBuf),
    /// A container, running or not, and its Compose folder when it has one.
    Container { name: String, dir: Option<PathBuf> },
}

/// Where `init` looks for a blog.
pub(super) struct Search {
    /// The chosen folder first.
    pub folders: Vec<PathBuf>,
    /// Whether the containers count too.
    pub containers: bool,
}

impl Search {
    /// Everywhere a blog can be: `own`, the chosen folder, then `system`, the default folder on
    /// a server, then the home of the `sudo` user. Only `own` when `--dir` names it.
    pub fn new(
        r: &dyn Runner,
        own: &Path,
        explicit_dir: bool,
        sudo_user: Option<&str>,
        system: &Path,
    ) -> Search {
        let mut folders = vec![own.to_path_buf()];
        if !explicit_dir {
            let theirs = sudo_home(r, sudo_user).map(|home| home.join(HOME_DIR_NAME));
            for dir in std::iter::once(system.to_path_buf()).chain(theirs) {
                if !folders.iter().any(|known| same_folder(known, &dir)) {
                    folders.push(dir);
                }
            }
        }
        Search {
            folders,
            containers: !explicit_dir,
        }
    }
}

/// The blog in one of `folders`: a finished one, else the first half-way `init`.
pub(super) fn in_folders(folders: &[PathBuf]) -> Result<Option<Found>> {
    let mut half_way = None;
    for dir in folders {
        let Some(file) = load(dir)? else { continue };
        if file.state.is_some() {
            return Ok(Some(Found::Done(dir.clone())));
        }
        if file.init_step.is_some() && half_way.is_none() {
            half_way = Some(Found::HalfWay(dir.clone()));
        }
    }
    Ok(half_way)
}

/// [`CtlFile::load`], with the file's name in every error.
fn load(dir: &Path) -> Result<Option<CtlFile>> {
    CtlFile::load(dir).map_err(|err| match err {
        CtlError::Io(e) => {
            let path = dir.join(FILE_NAME);
            let path = path.display();
            CtlError::Failed(t!(
                en: "cannot read {path}: {e}",
                vi: "không đọc được {path}: {e}"
            ))
        }
        other => other,
    })
}

/// The first Featherpost container, running or not, of another folder than `own`. Docker
/// that does not answer counts as none: the check of the ports comes later.
pub(super) fn in_docker(r: &dyn Runner, own: &Path) -> Option<Found> {
    let out = r
        .run(&cmd("docker", &["ps", "-a", "--format", FORMAT]))
        .ok()
        .filter(|o| o.code == 0)?;
    out.stdout.lines().find_map(|line| {
        let mut fields = line.split('\t');
        let (name, dir, image) = (fields.next()?, fields.next()?, fields.next()?);
        if !image.contains(IMAGE) || same_folder(Path::new(dir), own) {
            return None;
        }
        Some(Found::Container {
            name: name.to_string(),
            dir: (!dir.is_empty()).then(|| dir.into()),
        })
    })
}

/// Whether two paths name one folder, also through a link.
pub(super) fn same_folder(a: &Path, b: &Path) -> bool {
    let same = |x: std::io::Result<PathBuf>, y: std::io::Result<PathBuf>| matches!((x, y), (Ok(x), Ok(y)) if x == y);
    same(std::path::absolute(a), std::path::absolute(b)) || same(a.canonicalize(), b.canonicalize())
}

/// The home folder of the user who called `sudo`: field 6 of `getent passwd <user>`.
pub(super) fn sudo_home(r: &dyn Runner, sudo_user: Option<&str>) -> Option<PathBuf> {
    let user = sudo_user.filter(|u| !u.is_empty())?;
    let out = r
        .run(&cmd("getent", &["passwd", user]))
        .ok()
        .filter(|o| o.code == 0)?;
    let home = PathBuf::from(out.stdout.lines().next()?.split(':').nth(5)?);
    home.is_absolute().then_some(home)
}

/// Stops at a blog that is set up; the value is the folder of a half-way `init`.
pub(super) fn refuse_if_done(folders: &[PathBuf]) -> Result<Option<PathBuf>> {
    match in_folders(folders)? {
        Some(Found::HalfWay(dir)) => Ok(Some(dir)),
        Some(found) => Err(refusal(&found)),
        None => Ok(None),
    }
}

/// Why `init` stops at `found`, and what to use instead.
pub(super) fn refusal(found: &Found) -> CtlError {
    let (what, dir) = match found {
        Found::Done(dir) | Found::HalfWay(dir) => {
            (folder_with_details(dir), dir.display().to_string())
        }
        Found::Container { name, dir: None } => (
            in_container(name),
            t!(en: "<its folder>", vi: "<thư mục của blog>"),
        ),
        Found::Container {
            name,
            dir: Some(dir),
        } => {
            let shown = dir.display().to_string();
            let what = in_container(&format!("{name} ({shown})"));
            if let Ok(Some(Found::HalfWay(_))) = in_folders(std::slice::from_ref(dir)) {
                return CtlError::Usage(t!(
                    en: "{what}, from an init that did not finish. `fpostctl init --dir {shown}` continues it. For a second blog, name another folder: `fpostctl init --dir <folder>`",
                    vi: "{what}, từ một lần cài chưa xong. Chạy `fpostctl init --dir {shown}` để làm tiếp. Muốn có blog thứ hai, hãy ghi rõ thư mục khác: `fpostctl init --dir <thư mục>`"
                ));
            }
            (what, shown)
        }
    };
    CtlError::Usage(t!(
        en: "{what}. Use `fpostctl status`, `fpostctl update`, `fpostctl change-host`, `fpostctl config check` or `fpostctl restart`, with `--dir {dir}`. For a second blog, name another folder: `fpostctl init --dir <folder>`",
        vi: "{what}. Hãy dùng `fpostctl status`, `fpostctl update`, `fpostctl change-host`, `fpostctl config check` hoặc `fpostctl restart`, kèm `--dir {dir}`. Muốn có blog thứ hai, hãy ghi rõ thư mục khác: `fpostctl init --dir <thư mục>`"
    ))
}

fn in_container(name: &str) -> String {
    t!(
        en: "This machine already has a Featherpost blog, in the container {name}",
        vi: "Máy này đã có blog Featherpost, trong container {name}"
    )
}

/// The folder of a finished deployment, with its version, mode and proxy when known.
fn folder_with_details(dir: &Path) -> String {
    let file = CtlFile::load(dir).ok().flatten();
    let dir = dir.display();
    match file.as_ref().and_then(|f| Some((f, f.state.as_ref()?))) {
        Some((file, state)) => {
            let (version, mode, proxy) = (&state.version, file.mode.as_str(), file.proxy.as_str());
            t!(
                en: "{dir} is already set up (version {version}, {mode} mode, proxy {proxy})",
                vi: "{dir} đã có blog (bản {version}, chế độ {mode}, proxy {proxy})"
            )
        }
        None => t!(en: "{dir} is already set up", vi: "{dir} đã có blog"),
    }
}
