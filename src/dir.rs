//! Which deployment folder a command works on, when `--dir` is not given.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The folder on a server, where root installs by default.
pub const SYSTEM_DIR: &str = "/srv/featherpost";
/// The environment variable that names the folder.
pub const DIR_ENV: &str = "FPOSTCTL_DIR";
/// The folder under the user's home, for a user who cannot write to `/srv`.
pub const HOME_DIR_NAME: &str = "featherpost";

/// Where the folder came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Flag,
    Env,
    System,
    Home,
}

impl Source {
    /// How the folder was picked, for the line a command prints.
    pub fn reason(self) -> String {
        match self {
            Source::Flag => "--dir".into(),
            Source::Env => DIR_ENV.into(),
            Source::System => t!(en: "default", vi: "mặc định"),
            Source::Home => t!(
                en: "default for a user without root",
                vi: "mặc định khi không dùng quyền root"
            ),
        }
    }
}

/// What the choice depends on, so it can be tested without the real machine.
pub struct Facts<'a> {
    pub env: Option<OsString>,
    pub home: Option<PathBuf>,
    pub root: bool,
    /// Whether a folder exists.
    pub exists: &'a dyn Fn(&Path) -> bool,
}

/// `--dir`, else `FPOSTCTL_DIR`, else `/srv/featherpost` when it exists or for root, else
/// `~/featherpost`.
pub fn resolve(flag: Option<PathBuf>, facts: &Facts) -> (PathBuf, Source) {
    if let Some(dir) = flag {
        return (dir, Source::Flag);
    }
    if let Some(env) = facts.env.as_ref().filter(|v| !v.is_empty()) {
        return (PathBuf::from(env), Source::Env);
    }
    let system = PathBuf::from(SYSTEM_DIR);
    if facts.root || (facts.exists)(&system) {
        return (system, Source::System);
    }
    match &facts.home {
        Some(home) if home.is_absolute() => (home.join(HOME_DIR_NAME), Source::Home),
        _ => (system, Source::System),
    }
}

/// Whether two paths name one folder, also through a link.
pub(crate) fn same_folder(a: &Path, b: &Path) -> bool {
    let same = |x: std::io::Result<PathBuf>, y: std::io::Result<PathBuf>| matches!((x, y), (Ok(x), Ok(y)) if x == y);
    same(std::path::absolute(a), std::path::absolute(b)) || same(a.canonicalize(), b.canonicalize())
}

/// What a later command without `--dir` may work on.
#[derive(Clone)]
pub(crate) struct Later {
    /// The folder picked without `FPOSTCTL_DIR`, which may be set for one command only.
    pub usual: PathBuf,
    /// The folder `FPOSTCTL_DIR` names, which may be set for good.
    pub env: Option<PathBuf>,
}

fn later(facts: Facts) -> Later {
    let env = facts
        .env
        .clone()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let usual = resolve(None, &Facts { env: None, ..facts }).0;
    Later { usual, env }
}

/// This machine.
fn facts_here() -> Facts<'static> {
    Facts {
        env: std::env::var_os(DIR_ENV),
        home: std::env::var_os("HOME").map(PathBuf::from),
        root: is_root(),
        exists: &|p: &Path| p.is_dir(),
    }
}

/// The choice on this machine.
pub fn resolve_here(flag: Option<PathBuf>) -> (PathBuf, Source) {
    resolve(flag, &facts_here())
}

/// [`later`] on this machine.
pub(crate) fn later_here() -> Later {
    later(facts_here())
}

/// Whether this process runs as root.
pub(crate) fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts<'a>(
        env: Option<&str>,
        home: Option<&str>,
        root: bool,
        exists: &'a dyn Fn(&Path) -> bool,
    ) -> Facts<'a> {
        Facts {
            env: env.map(OsString::from),
            home: home.map(PathBuf::from),
            root,
            exists,
        }
    }

    const NOTHING: &dyn Fn(&Path) -> bool = &|_| false;
    const SRV: &dyn Fn(&Path) -> bool = &|p| p == Path::new(SYSTEM_DIR);

    #[test]
    fn the_flag_wins() {
        let f = facts(Some("/env"), Some("/home/kei"), true, SRV);
        assert_eq!(
            resolve(Some("/x".into()), &f),
            (PathBuf::from("/x"), Source::Flag)
        );
    }

    #[test]
    fn the_environment_comes_next_and_empty_is_ignored() {
        let f = facts(Some("/env"), Some("/home/kei"), true, SRV);
        assert_eq!(resolve(None, &f), (PathBuf::from("/env"), Source::Env));
        let f = facts(Some(""), Some("/home/kei"), false, NOTHING);
        assert_eq!(resolve(None, &f).1, Source::Home);
    }

    #[test]
    fn root_and_an_existing_srv_folder_use_srv() {
        let f = facts(None, Some("/root"), true, NOTHING);
        assert_eq!(
            resolve(None, &f),
            (PathBuf::from(SYSTEM_DIR), Source::System)
        );
        let f = facts(None, Some("/home/kei"), false, SRV);
        assert_eq!(
            resolve(None, &f),
            (PathBuf::from(SYSTEM_DIR), Source::System)
        );
    }

    #[test]
    fn a_user_without_srv_uses_the_home_folder() {
        let f = facts(None, Some("/Users/kei"), false, NOTHING);
        assert_eq!(
            resolve(None, &f),
            (PathBuf::from("/Users/kei/featherpost"), Source::Home)
        );
    }

    #[test]
    fn a_later_command_may_or_may_not_have_the_variable() {
        // `FPOSTCTL_DIR=/x fpostctl init`, or `export FPOSTCTL_DIR=/x`.
        let l = later(facts(Some("/x"), Some("/root"), true, NOTHING));
        assert_eq!(l.usual, PathBuf::from(SYSTEM_DIR));
        assert_eq!(l.env, Some(PathBuf::from("/x")));
        let l = later(facts(Some("/x"), Some("/home/kei"), false, NOTHING));
        assert_eq!(l.usual, PathBuf::from("/home/kei/featherpost"));
        // Empty is not set.
        let l = later(facts(Some(""), Some("/root"), true, NOTHING));
        assert_eq!(l.env, None);
    }

    #[test]
    fn no_usable_home_falls_back_to_srv() {
        let f = facts(None, None, false, NOTHING);
        assert_eq!(resolve(None, &f).1, Source::System);
        let f = facts(None, Some("relative"), false, NOTHING);
        assert_eq!(resolve(None, &f).1, Source::System);
    }
}
