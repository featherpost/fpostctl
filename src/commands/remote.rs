//! `--host`: run the command on another machine over SSH.

use crate::VERSION;
use crate::error::{CtlError, Result};
use crate::i18n::{self, LANG_ENV};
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

/// Run `fpostctl <argv>` on `host` over `ssh -t`, in this run's language; the value is the
/// remote exit code.
pub fn forward(r: &dyn Runner, ui: &mut Ui, host: &str, argv: &[String]) -> Result<i32> {
    if host.is_empty() || host.starts_with('-') {
        return Err(CtlError::Usage(format!("not an SSH target: {host:?}")));
    }
    let probe = r.run(&cmd("ssh", &[host, "fpostctl", "--version"]))?;
    match probe.code {
        0 => {
            let remote = parse_version(&probe.stdout).unwrap_or("unknown");
            if remote != VERSION {
                ui.warn(&format!(
                    "fpostctl {remote} on {host} differs from this fpostctl {VERSION}"
                ));
            }
        }
        127 => {
            return Err(CtlError::Failed(format!(
                "fpostctl is not installed on {host}"
            )));
        }
        code => {
            let why = probe.stderr.trim();
            return Err(CtlError::Failed(if why.is_empty() {
                format!("cannot run fpostctl on {host} (exit {code})")
            } else {
                format!("cannot run fpostctl on {host}: {why}")
            }));
        }
    }
    let lang = format!("{LANG_ENV}={}", i18n::lang().as_str());
    let mut args: Vec<String> = vec![
        "-t".into(),
        host.into(),
        "env".into(),
        lang,
        "fpostctl".into(),
    ];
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
        assert_eq!(forward(&r, &mut ui, "me@h", &argv).unwrap(), 3);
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
        assert_eq!(forward(&r, &mut ui, "h", &s(&["status"])).unwrap(), 0);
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
        match forward(&r, &mut ui, "h", &s(&["status"])) {
            Err(CtlError::Failed(m)) => assert_eq!(m, "fpostctl is not installed on h"),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(r.calls().len(), 1);
        assert!(matches!(
            forward(&r, &mut ui, "-oProxyCommand=x", &[]),
            Err(CtlError::Usage(_))
        ));
    }
}
