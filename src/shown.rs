//! The fpostctl commands that messages show, as the person must type them: with `sudo` after a
//! run through `sudo`, and with `--dir` when they would work on another folder without it.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::commands::remote::quote;
use crate::dir::{self, Later, SYSTEM_DIR, same_folder};

const NAME: &str = "fpostctl";

/// Who runs fpostctl, so it can be tested without the real machine.
#[derive(Clone, Default)]
pub struct Caller {
    root: bool,
    /// Root through `sudo`: the next command needs it too. A direct login as root does not,
    /// and may have no `sudo` at all.
    sudo: bool,
    /// The full path of this program, when a shell would not find it by its name: `sudo` does
    /// not look in `/usr/local/bin` on Fedora and its relatives.
    path: Option<String>,
    /// `None` when unknown.
    later: Option<Later>,
}

impl Caller {
    /// `sudo_user`: `SUDO_USER`.
    pub(crate) fn new(root: bool, sudo_user: Option<&str>, later: Later) -> Caller {
        Caller {
            root,
            sudo: root && sudo_user.is_some_and(|user| !user.is_empty()),
            path: None,
            later: Some(later),
        }
    }

    /// The person at this machine.
    pub fn here() -> Caller {
        let sudo_user = std::env::var("SUDO_USER").ok();
        let mut caller = Caller::new(dir::is_root(), sudo_user.as_deref(), dir::later_here());
        caller.path = std::env::current_exe()
            .ok()
            .zip(std::env::var_os("PATH"))
            .and_then(|(program, path)| unlisted(&program, &path));
        caller
    }

    /// `fpostctl <words>` for the deployment in `dir`.
    fn command(&self, dir: &Path, words: &str) -> String {
        let at = match &self.later {
            Some(later) => dir_option(dir, later),
            None => format!(" --dir {}", quoted(dir)),
        };
        format!("{}{words}{at}", self.program())
    }

    fn program(&self) -> String {
        let sudo = if self.sudo { "sudo " } else { "" };
        format!("{sudo}{} ", self.path.as_deref().unwrap_or(NAME))
    }
}

/// The full path of `program`, unless its name leads to it through `path` (`PATH`).
fn unlisted(program: &Path, path: &OsStr) -> Option<String> {
    let found = std::env::split_paths(path)
        .map(|dir| dir.join(NAME))
        .find(|file| file.is_file());
    let same = found.is_some_and(|file| same_folder(&file, program));
    (!same).then(|| quoted(program))
}

thread_local! {
    /// The caller, and the folder this run works on when it is known.
    static NOW: RefCell<(Caller, Option<PathBuf>)> = RefCell::default();
}

/// Sets who runs fpostctl on this thread. Until then, commands are shown plain.
pub fn set(caller: Caller) {
    NOW.set((caller, None));
}

/// Sets the folder this run works on.
pub fn work_in(dir: &Path) {
    NOW.with_borrow_mut(|(_, now)| *now = Some(dir.to_path_buf()));
}

/// `fpostctl <words>` for the folder this run works on. `words` is the command alone, such as
/// `config check`; its arguments follow in the message.
pub(crate) fn command(words: &str) -> String {
    NOW.with_borrow(|(caller, dir)| match dir {
        Some(dir) => caller.command(dir, words),
        None => format!("{}{words}", caller.program()),
    })
}

/// [`command`] for another folder.
pub(crate) fn command_in(dir: &Path, words: &str) -> String {
    NOW.with_borrow(|(caller, _)| caller.command(dir, words))
}

/// `fpostctl <words>` without a folder, for a message that names one itself.
pub(crate) fn command_anywhere(words: &str) -> String {
    NOW.with_borrow(|(caller, _)| format!("{}{words}", caller.program()))
}

/// Runs `f` with plain commands, for text that goes into `--json`.
pub(crate) fn plain<T>(f: impl FnOnce() -> T) -> T {
    let before = NOW.take();
    let value = f();
    NOW.set(before);
    value
}

/// What to add to `err`: how to run the command again when only root may do this.
pub(crate) fn root_advice(err: &std::io::Error) -> String {
    if err.kind() != std::io::ErrorKind::PermissionDenied {
        return String::new();
    }
    NOW.with_borrow(|(caller, dir)| {
        if caller.root {
            return String::new();
        }
        // Root picks this folder by itself, whatever folder this user has.
        let roots = Later {
            usual: SYSTEM_DIR.into(),
            env: None,
        };
        let at = dir.as_ref().map(|dir| dir_option(dir, &roots));
        match at.as_deref().map(str::trim).filter(|at| !at.is_empty()) {
            Some(at) => t!(
                en: ". Run the command again with `sudo` in front of it and with `{at}`",
                vi: ". Hãy chạy lại lệnh, thêm `sudo` ở đầu và thêm `{at}`"
            ),
            None => t!(
                en: ". Run the command again with `sudo` in front of it",
                vi: ". Hãy chạy lại lệnh, thêm `sudo` ở đầu"
            ),
        }
    })
}

/// ` --dir <folder>`, or nothing when a later command works on `dir` anyway.
fn dir_option(dir: &Path, later: &Later) -> String {
    let env_agrees = later.env.as_ref().is_none_or(|env| same_folder(dir, env));
    if env_agrees && same_folder(dir, &later.usual) {
        return String::new();
    }
    format!(" --dir {}", quoted(dir))
}

/// The full path, in quotes when a shell would not take it as it is.
pub(crate) fn quoted(dir: &Path) -> String {
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let dir = dir.display().to_string();
    let plain = dir
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'));
    if plain { dir } else { quote(&dir) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Lang, in_english};

    fn usual(dir: &str) -> Later {
        Later {
            usual: dir.into(),
            env: None,
        }
    }

    #[test]
    fn sudo_is_shown_only_to_root_through_sudo() {
        for (root, sudo_user, want) in [
            (true, Some("kei"), "sudo fpostctl status"),
            (true, None, "fpostctl status"),
            (true, Some(""), "fpostctl status"),
            // Left over in a shell of the user.
            (false, Some("kei"), "fpostctl status"),
        ] {
            let caller = Caller::new(root, sudo_user, usual("/srv/featherpost"));
            let shown = caller.command(Path::new("/srv/featherpost"), "status");
            assert_eq!(shown, want, "{root} {sudo_user:?}");
        }
    }

    #[test]
    fn the_full_path_is_shown_when_the_name_does_not_lead_to_this_program() {
        let dir = tempfile::tempdir().unwrap();
        let (ours, other) = (dir.path().join("a"), dir.path().join("b"));
        for folder in [&ours, &other] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("fpostctl"), "").unwrap();
        }
        let program = ours.join("fpostctl");
        let path = |dirs: &[&Path]| std::env::join_paths(dirs).unwrap();
        let empty = dir.path();
        assert_eq!(unlisted(&program, &path(&[empty, &ours, &other])), None);
        let full = Some(program.display().to_string());
        assert_eq!(unlisted(&program, &path(&[empty])), full);
        assert_eq!(unlisted(&program, &path(&[&other, &ours])), full);

        let mut caller = Caller::new(true, Some("kei"), usual("/srv/featherpost"));
        caller.path = Some("/usr/local/bin/fpostctl".into());
        assert_eq!(
            caller.command(Path::new("/srv/featherpost"), "status"),
            "sudo /usr/local/bin/fpostctl status"
        );
    }

    #[test]
    fn the_folder_is_shown_when_a_later_command_would_not_find_it() {
        let caller = Caller::new(true, Some("kei"), usual("/srv/featherpost"));
        assert_eq!(
            caller.command(Path::new("/opt/my blog"), "config check"),
            "sudo fpostctl config check --dir '/opt/my blog'"
        );
        let elsewhere = Later {
            usual: "/srv/featherpost".into(),
            env: Some("/other".into()),
        };
        let caller = Caller::new(true, None, elsewhere);
        assert_eq!(
            caller.command(Path::new("/srv/featherpost"), "logs"),
            "fpostctl logs --dir /srv/featherpost"
        );
    }

    #[test]
    fn a_run_shows_commands_for_its_caller_and_folder() {
        assert_eq!(command("status"), "fpostctl status");
        set(Caller::new(true, Some("kei"), usual("/srv/featherpost")));
        assert_eq!(command("upgrade"), "sudo fpostctl upgrade");
        work_in(Path::new("/opt/blog"));
        assert_eq!(command("status"), "sudo fpostctl status --dir /opt/blog");
        assert_eq!(
            command_in(Path::new("/srv/featherpost"), "init"),
            "sudo fpostctl init"
        );
        assert_eq!(command_anywhere("init"), "sudo fpostctl init");
        // `--json` is the same for everybody.
        assert_eq!(in_english(|| command("status")), "fpostctl status");
        assert_eq!(command("status"), "sudo fpostctl status --dir /opt/blog");
    }

    #[test]
    fn only_a_user_who_is_refused_is_told_about_sudo() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        set(Caller::new(false, None, usual("/home/kei/featherpost")));
        assert_eq!(root_advice(&missing), "");
        work_in(Path::new("/srv/featherpost"));
        assert_eq!(
            root_advice(&denied),
            ". Run the command again with `sudo` in front of it"
        );
        // This user's own folder is not the one root picks.
        work_in(Path::new("/home/kei/featherpost"));
        assert_eq!(
            root_advice(&denied),
            ". Run the command again with `sudo` in front of it and with \
             `--dir /home/kei/featherpost`"
        );
        crate::i18n::set(Lang::Vi);
        assert_eq!(
            root_advice(&denied),
            ". Hãy chạy lại lệnh, thêm `sudo` ở đầu và thêm `--dir /home/kei/featherpost`"
        );
        set(Caller::new(true, None, usual("/srv/featherpost")));
        assert_eq!(root_advice(&denied), "");
    }

    #[test]
    fn the_dir_option_is_quoted_when_needed() {
        let option = |dir: &str| dir_option(Path::new(dir), &usual("/srv/featherpost"));
        assert_eq!(option("/srv/featherpost"), "");
        assert_eq!(option("/srv/featherpost/"), "");
        assert_eq!(
            option("/home/kei/featherpost"),
            " --dir /home/kei/featherpost"
        );
        assert_eq!(option("/home/kei/my blog"), " --dir '/home/kei/my blog'");
        assert_eq!(option("/home/kei/$x;'y"), " --dir '/home/kei/$x;'\\''y'");
    }

    #[test]
    fn the_dir_option_stays_when_the_variable_names_another_folder() {
        let option = |dir: &str, env: &str| {
            let env = Some(env.into());
            let usual = "/srv/featherpost".into();
            dir_option(Path::new(dir), &Later { usual, env })
        };
        assert_eq!(
            option("/srv/featherpost", "/other"),
            " --dir /srv/featherpost"
        );
        assert_eq!(option("/srv/featherpost", "/srv/featherpost/"), "");
        // Named by the variable, which may have been set for `init` alone.
        assert_eq!(option("/other", "/other"), " --dir /other");
    }

    /// Messages of the commands other than `init`, for root through `sudo`.
    #[test]
    fn messages_of_every_command_show_sudo_and_the_folder() {
        use crate::commands::update;
        use crate::state::{self, CtlFile};
        let (_t, dir) = crate::commands::testutil::deployment(5);
        set(Caller::new(true, Some("kei"), usual("/srv/featherpost")));
        work_in(&dir);
        let at = format!("--dir {}", dir.display());
        let state = CtlFile::load(&dir).unwrap().unwrap().state.unwrap();
        std::fs::create_dir(dir.join(state::CHANGE_DIR)).unwrap();
        for lang in [Lang::En, Lang::Vi] {
            crate::i18n::set(lang);
            for (said, command) in [
                (state::unfinished_change(&dir).unwrap(), "change-host"),
                (state::init_not_finished().to_string(), "init"),
                (update::unfinished("0.4.3", &state), "restore"),
                (update::finish_command("0.4.3"), "update"),
            ] {
                let want = format!("sudo fpostctl {command} {at}");
                assert!(said.contains(&want), "{want}: {said}");
            }
        }
        assert_eq!(
            update::finish_command("0.4.3"),
            format!("sudo fpostctl update {at} --to 0.4.3")
        );
    }
}
