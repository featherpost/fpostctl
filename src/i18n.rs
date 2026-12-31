//! The language of fpostctl's messages: English or Vietnamese. Command names, flags, `.env`
//! keys, `--json` output, exit codes and paths are the same in both.

use std::cell::Cell;
use std::path::PathBuf;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::state::CtlFile;

/// The environment variable that chooses the language.
pub const LANG_ENV: &str = "FPOSTCTL_LANG";

/// A language fpostctl speaks.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    En,
    Vi,
}

impl Lang {
    /// The name in `fpostctl.toml`, `FPOSTCTL_LANG` and on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Vi => "vi",
        }
    }
}

thread_local! {
    static CURRENT: Cell<Lang> = const { Cell::new(Lang::En) };
}

/// This thread's language; English until [`set`].
pub fn lang() -> Lang {
    CURRENT.get()
}

/// Sets this thread's language.
pub fn set(lang: Lang) {
    CURRENT.set(lang);
}

/// Runs `f` with English messages and plain commands, for text that goes into `--json`.
pub(crate) fn in_english<T>(f: impl FnOnce() -> T) -> T {
    let chosen = lang();
    set(Lang::En);
    let value = crate::shown::plain(f);
    set(chosen);
    value
}

/// What the choice depends on, so it can be tested without the real machine.
pub struct LangFacts {
    /// `FPOSTCTL_LANG`.
    pub env: Option<String>,
    /// `lang` in `fpostctl.toml`.
    pub saved: Option<Lang>,
    /// The locale, such as `vi_VN.UTF-8`.
    pub locale: Option<String>,
}

/// `FPOSTCTL_LANG`, else `fpostctl.toml`, else the locale, else English.
pub fn choose(f: &LangFacts) -> Lang {
    let vietnamese = |locale: &str| locale.split(['_', '.', '@']).next() == Some("vi");
    f.env
        .as_deref()
        .and_then(named)
        .or(f.saved)
        .or_else(|| {
            f.locale
                .as_deref()
                .filter(|l| vietnamese(l))
                .map(|_| Lang::Vi)
        })
        .unwrap_or(Lang::En)
}

/// The language called `name`; `None` for anything but `vi` and `en`.
fn named(name: &str) -> Option<Lang> {
    [Lang::En, Lang::Vi]
        .into_iter()
        .find(|l| l.as_str() == name)
}

/// `FPOSTCTL_LANG`, when it is `vi` or `en`.
pub fn from_env() -> Option<Lang> {
    named(&std::env::var(LANG_ENV).ok()?)
}

/// The language for this run, before the arguments (without the program name) are parsed.
/// A missing or unreadable `fpostctl.toml` counts as no saved language.
pub fn for_argv(argv: &[String]) -> Lang {
    let (dir, _) = crate::dir::resolve_here(dir_flag(argv));
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|v| !v.is_empty());
    choose(&LangFacts {
        env: from_env().map(|l| l.as_str().into()),
        saved: CtlFile::load(&dir).ok().flatten().and_then(|f| f.lang),
        locale,
    })
}

/// The value of `--dir` or `--dir=`; nothing after `--` counts.
fn dir_flag(argv: &[String]) -> Option<PathBuf> {
    let mut it = argv.iter().take_while(|a| *a != "--");
    while let Some(a) = it.next() {
        if a == "--dir" {
            return it.next().map(PathBuf::from);
        }
        if let Some(dir) = a.strip_prefix("--dir=") {
            return Some(dir.into());
        }
    }
    None
}

/// The message in the current language, as a `String`. Both languages are required, and both
/// take the same arguments as `format!`.
#[macro_export]
macro_rules! t {
    (en: $en:literal, vi: $vi:literal $(, $($rest:tt)*)?) => {
        match $crate::i18n::lang() {
            $crate::i18n::Lang::En => format!($en, $($($rest)*)?),
            $crate::i18n::Lang::Vi => format!($vi, $($($rest)*)?),
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_picks_the_language_and_captures_arguments() {
        let host = "blog.example";
        assert_eq!(
            t!(en: "{host} is ready", vi: "{host} đã sẵn sàng"),
            "blog.example is ready"
        );
        set(Lang::Vi);
        assert_eq!(
            t!(en: "{host} is ready", vi: "{host} đã sẵn sàng"),
            "blog.example đã sẵn sàng"
        );
        assert_eq!(t!(en: "{} left", vi: "còn {}", 3), "còn 3");
        set(Lang::En);
    }

    #[test]
    fn json_text_is_english_and_the_choice_stays() {
        set(Lang::Vi);
        assert_eq!(in_english(|| t!(en: "ready", vi: "sẵn sàng")), "ready");
        assert_eq!(lang(), Lang::Vi);
    }

    #[test]
    fn the_order_is_variable_file_locale_english() {
        let f = |e: Option<&str>, s, l: Option<&str>| {
            choose(&LangFacts {
                env: e.map(Into::into),
                saved: s,
                locale: l.map(Into::into),
            })
        };
        assert_eq!(f(Some("vi"), Some(Lang::En), None), Lang::Vi);
        assert_eq!(f(Some("fr"), Some(Lang::Vi), None), Lang::Vi); // unknown value is ignored
        assert_eq!(f(None, None, Some("vi_VN.UTF-8")), Lang::Vi);
        assert_eq!(f(None, None, Some("C.UTF-8")), Lang::En);
        assert_eq!(f(None, None, None), Lang::En);
    }

    #[test]
    fn the_folder_flag_is_read_up_to_the_separator() {
        let f = |args: &[&str]| dir_flag(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert_eq!(f(&["status", "--dir", "/a b"]), Some("/a b".into()));
        assert_eq!(f(&["--dir=/x", "status"]), Some("/x".into()));
        assert_eq!(f(&["run", "--", "--dir", "/x"]), None);
        assert_eq!(f(&["status", "--dir"]), None);
    }
}
