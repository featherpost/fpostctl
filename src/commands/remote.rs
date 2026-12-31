//! `--host`: run the command on another machine over SSH.

use crate::VERSION;
use crate::error::{CtlError, Result};
use crate::i18n::{LANG_ENV, Lang};
use crate::runner::{Cmd, Runner, cmd};
use crate::ui::Ui;

/// The arguments for the remote `fpostctl`: `--host X` and `--host=X` removed (everything after
/// `--` belongs to the command and stays), the rest quoted for the remote shell.
pub fn remote_args(argv: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            out.push(a.clone());
            out.extend(it.by_ref().cloned());
            break;
        }
        if a == "--host" {
            it.next();
        } else if !a.starts_with("--host=") {
            out.push(a.clone());
        }
    }
    out.iter().map(|a| quote(a)).collect()
}

/// `'text'` for a POSIX shell: `'` becomes `'\''`.
pub fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// The version in `fpostctl 0.1.0`.
fn parse_version(stdout: &str) -> Option<&str> {
    stdout.split_whitespace().nth(1)
}

/// Run `fpostctl <argv>` on `host` over `ssh -t`, in the language `lang`, or with `None` in the
/// one that machine uses itself; the value is the remote exit code.
pub fn forward(
    r: &dyn Runner,
    ui: &mut Ui,
    host: &str,
    argv: &[String],
    lang: Option<Lang>,
) -> Result<i32> {
    if host.is_empty() || host.starts_with('-') {
        return Err(CtlError::Usage(t!(
            en: "not an SSH target: {host:?}",
            vi: "không phải địa chỉ SSH hợp lệ: {host:?}"
        )));
    }
    let probe = r.run(&cmd("ssh", &[host, "fpostctl", "--version"]))?;
    match probe.code {
        0 => {
            let remote = parse_version(&probe.stdout)
                .map_or_else(|| t!(en: "unknown", vi: "không rõ bản"), str::to_string);
            if remote != VERSION {
                ui.warn(&t!(
                    en: "fpostctl {remote} on {host} differs from this fpostctl {VERSION}",
                    vi: "fpostctl {remote} trên {host} khác với fpostctl {VERSION} trên máy này"
                ));
            }
        }
        127 => {
            return Err(CtlError::Failed(t!(
                en: "fpostctl is not installed on {host}",
                vi: "máy {host} chưa cài fpostctl"
            )));
        }
        code => {
            let why = probe.stderr.trim();
            return Err(CtlError::Failed(if why.is_empty() {
                t!(
                    en: "cannot run fpostctl on {host} (exit {code})",
                    vi: "không chạy được fpostctl trên {host} (mã thoát {code})"
                )
            } else {
                t!(
                    en: "cannot run fpostctl on {host}: {why}",
                    vi: "không chạy được fpostctl trên {host}: {why}"
                )
            }));
        }
    }
    let mut args: Vec<String> = vec!["-t".into(), host.into()];
    if let Some(lang) = lang {
        args.extend(["env".into(), format!("{LANG_ENV}={}", lang.as_str())]);
    }
    args.push("fpostctl".into());
    args.extend(remote_args(argv));
    Ok(r.run_attached(&Cmd {
        program: "ssh".into(),
        args,
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::Out;
    use crate::runner::fake::FakeRunner;
    use crate::ui::Mode;

    const EN: Option<Lang> = Some(Lang::En);

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|a| a.to_string()).collect()
    }

    fn out(code: i32, stdout: &str, stderr: &str) -> Out {
        Out {
            code,
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn forward_strips_host_flag_and_keeps_others() {
        let r = FakeRunner::new();
        r.on(
            "ssh me@h fpostctl --version",
            out(0, &format!("fpostctl {VERSION}\n"), ""),
        );
        r.on("ssh -t me@h env FPOSTCTL_LANG=en fpostctl", out(3, "", ""));
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        let argv = s(&["--host", "me@h", "logs", "--since=1h", "--dir", "/a b"]);
        assert_eq!(forward(&r, &mut ui, "me@h", &argv, EN).unwrap(), 3);
        assert_eq!(
            r.calls(),
            [
                "ssh me@h fpostctl --version",
                "ssh -t me@h env FPOSTCTL_LANG=en fpostctl 'logs' '--since=1h' '--dir' '/a b'"
            ]
        );
        assert_eq!(cap.out(), "");
        assert_eq!(
            remote_args(&s(&[
                "change-host",
                "--host",
                "h",
                "--public-host",
                "a.test",
                "--admin-host=b.test"
            ])),
            [
                "'change-host'",
                "'--public-host'",
                "'a.test'",
                "'--admin-host=b.test'"
            ]
        );
        assert_eq!(
            remote_args(&s(&["--host=x", "run", "--", "--host", "it's"])),
            ["'run'", "'--'", "'--host'", "'it'\\''s'"]
        );
    }

    #[test]
    fn forward_warns_on_version_mismatch() {
        let r = FakeRunner::new();
        r.on("ssh h fpostctl --version", out(0, "fpostctl 9.9.9\n", ""));
        r.on("ssh -t h env FPOSTCTL_LANG=en fpostctl", out(0, "", ""));
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        assert_eq!(forward(&r, &mut ui, "h", &s(&["status"]), EN).unwrap(), 0);
        let text = cap.out();
        assert!(
            text.contains("warning:") && text.contains("9.9.9"),
            "{text}"
        );
        assert!(text.contains(VERSION), "{text}");
    }

    #[test]
    fn forward_without_remote_binary_fails() {
        let r = FakeRunner::new();
        r.on("ssh h fpostctl --version", out(127, "", "not found"));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        match forward(&r, &mut ui, "h", &s(&["status"]), EN) {
            Err(CtlError::Failed(m)) => assert_eq!(m, "fpostctl is not installed on h"),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(r.calls().len(), 1);
        assert!(matches!(
            forward(&r, &mut ui, "-oProxyCommand=x", &[], EN),
            Err(CtlError::Usage(_))
        ));
    }

    /// `config language` is about the server's own setting, which `FPOSTCTL_LANG` would hide.
    #[test]
    fn without_a_language_the_other_machine_uses_its_own() {
        let r = FakeRunner::new();
        let version = format!("fpostctl {VERSION}\n");
        r.on("ssh h fpostctl --version", out(0, &version, ""));
        r.on("ssh -t h fpostctl", out(0, "", ""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        let argv = s(&["--host", "h", "config", "language", "vi"]);
        assert_eq!(forward(&r, &mut ui, "h", &argv, None).unwrap(), 0);
        assert_eq!(
            r.calls().last().unwrap(),
            "ssh -t h fpostctl 'config' 'language' 'vi'"
        );
    }

    #[test]
    fn a_machine_without_fpostctl_is_explained_in_vietnamese() {
        crate::i18n::set(Lang::Vi);
        let r = FakeRunner::new();
        r.on("ssh h fpostctl --version", out(127, "", "not found"));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        let err = forward(&r, &mut ui, "h", &[], Some(Lang::Vi)).unwrap_err();
        assert_eq!(err.to_string(), "máy h chưa cài fpostctl");
    }
}
