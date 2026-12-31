//! Asks a new container of the bundled Caddy whether it can read its configuration.

use std::path::{Path, PathBuf};

use crate::docker::Compose;
use crate::envfile::{EnvFile, PORTFOLIO_HOST};
use crate::error::Result;
use crate::files;
use crate::runner::{Out, Runner};
use crate::snapshot::caddyfile_in;

/// Where the Compose file mounts the Caddyfile.
const CADDYFILE: &str = "/etc/caddy/Caddyfile";
/// What the Compose file gives Caddy when `.env` has no `PORTFOLIO_HOST`.
const NO_PORTFOLIO: &str = "http://portfolio.invalid";
/// Holds a Caddyfile that is not in use yet, while Caddy is asked about it.
const NEW_CADDYFILE: &str = ".Caddyfile.fpostctl-check";
/// Holds the Compose configuration without a network, while Caddy is asked.
const NO_NETWORK: &str = ".compose.fpostctl-check.json";

/// What a command is about to change. Caddy is asked about its configuration with this change,
/// so that a command which repairs it is not refused.
#[derive(Clone, Copy, Default)]
pub struct Change<'a> {
    /// The new `PORTFOLIO_HOST`; an empty one takes it away.
    pub portfolio: Option<&'a str>,
    /// The new text of the Caddyfile.
    pub caddyfile: Option<&'a str>,
}

/// Why a new Caddy container would not start, or why nobody knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// The Caddyfile, as `CADDYFILE` names it, is not a file.
    NoFile(String),
    /// The Compose file mounts `caddy.d/`, which is not there.
    NoFolder,
    /// Caddy's own words.
    Refused(String),
    /// Caddy could not be asked: what Docker said.
    NotAsked(String),
}

impl Trouble {
    /// What it is about, and what is wrong with it.
    pub fn told(&self) -> (String, String) {
        match self {
            Trouble::NoFile(path) => (
                path.clone(),
                t!(
                    en: "Caddy's configuration (CADDYFILE in .env) is missing, or is not a file",
                    vi: "không có tệp cấu hình Caddy này (CADDYFILE trong .env), hoặc đây không phải là tệp"
                ),
            ),
            Trouble::NoFolder => (
                "caddy.d".into(),
                t!(
                    en: "this folder is missing: create it, it may be empty",
                    vi: "không có thư mục này: hãy tạo lại, để trống cũng được"
                ),
            ),
            Trouble::Refused(why) => ("caddy".into(), why.clone()),
            Trouble::NotAsked(why) => (
                "caddy".into(),
                t!(
                    en: "could not check Caddy's configuration: {why}",
                    vi: "không kiểm tra được cấu hình Caddy: {why}"
                ),
            ),
        }
    }
}

/// What keeps a new Caddy container from starting with the files as they are and `change`, or
/// `None`. The running one cannot tell: it keeps what it read at its start, and a Caddyfile that
/// was replaced since is not the one it has.
pub fn trouble(r: &dyn Runner, dir: &Path, env: &EnvFile, change: Change) -> Option<Trouble> {
    let name = caddyfile_in(env);
    let used = dir.join(at_home(&name));
    // Left there when an earlier check was stopped.
    for left in [NEW_CADDYFILE, NO_NETWORK] {
        let _ = std::fs::remove_file(dir.join(left));
    }
    // In the place of a missing one, Docker makes a folder that belongs to root.
    if !used.is_file() {
        return Some(Trouble::NoFile(name));
    }
    if mounts_caddy_d(dir) && !dir.join("caddy.d").exists() {
        return Some(Trouble::NoFolder);
    }
    ask(r, dir, &used, change).unwrap_or_else(|e| Some(Trouble::NotAsked(e.to_string())))
}

/// `path`, where `~/` is the home folder, as it is for Compose.
fn at_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => path.into(),
    }
}

/// Whether the Compose file has `caddy.d/` in its short form, for which Docker makes the folder.
fn mounts_caddy_d(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("docker-compose.yml")).is_ok_and(|text| {
        text.lines()
            .map(str::trim)
            .any(|l| !l.starts_with('#') && l.contains("./caddy.d:"))
    })
}

/// Removes the file when dropped.
struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn ask(r: &dyn Runner, dir: &Path, used: &Path, change: Change) -> Result<Option<Trouble>> {
    let mut args: Vec<String> = ["run", "--rm", "--no-deps", "-T"].map(String::from).into();
    if let Some(host) = change.portfolio {
        let host = if host.is_empty() { NO_PORTFOLIO } else { host };
        args.extend(["-e".into(), format!("{PORTFOLIO_HOST}={host}")]);
    }
    let mut _new = None;
    if let Some(text) = change.caddyfile {
        // In this folder, which Docker can mount, and as readable as the one in use.
        let path = std::path::absolute(dir)?.join(NEW_CADDYFILE);
        let mode = std::os::unix::fs::PermissionsExt::mode(&used.metadata()?.permissions());
        files::replace(&path, text.as_bytes(), Some(mode & 0o777))?;
        args.extend(["-v".into(), format!("{}:{CADDYFILE}:ro", path.display())]);
        _new = Some(Temporary(path));
    }
    // The entrypoint by name: a custom image may have another one.
    args.extend(
        [
            "--entrypoint",
            "caddy",
            "caddy",
            "validate",
            "--config",
            CADDYFILE,
        ]
        .map(String::from),
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut out = r.run(&Compose::new(r, dir).cmd(&args))?;
    // A fixed address of Caddy's in the Compose file: the running container has it already.
    if out.code != 0
        && said(&out).to_lowercase().contains("address already in use")
        && let Some(file) = without_network(r, dir)?
    {
        let path = file.0.to_string_lossy();
        let args = [&["-f", &path], &args[..]].concat();
        out = r.run(&Compose::new(r, dir).cmd(&args))?;
    }
    if out.code == 0 {
        return Ok(None);
    }
    let said = said(&out);
    Ok(Some(match caddy_error(said) {
        Some(why) => Trouble::Refused(why),
        None => Trouble::NotAsked(
            docker_error(said)
                .unwrap_or_else(|| t!(en: "exit code {}", vi: "mã thoát {}", out.code)),
        ),
    }))
}

/// What a program printed as errors, or its output when there are none.
fn said(out: &Out) -> &str {
    match out.stderr.trim() {
        "" => &out.stdout,
        _ => &out.stderr,
    }
}

/// A file with the Caddy service of this deployment's Compose configuration, without a network:
/// Caddy needs none to read its own configuration. Nothing of the app, which has the secrets.
/// `None` when Compose does not print the configuration.
fn without_network(r: &dyn Runner, dir: &Path) -> Result<Option<Temporary>> {
    let out = r.run(&Compose::new(r, dir).cmd(&["config", "--format", "json"]))?;
    let Ok(mut config) = serde_json::from_str::<serde_json::Value>(&out.stdout) else {
        return Ok(None);
    };
    let Some(caddy) = config["services"]["caddy"].as_object_mut() else {
        return Ok(None);
    };
    for key in ["networks", "ports", "depends_on"] {
        caddy.remove(key);
    }
    caddy.insert("network_mode".into(), "none".into());
    // The names of the secrets and configs that Caddy itself uses.
    let used = ["secrets", "configs"].map(|kind| {
        let list = caddy.get(kind).and_then(|v| v.as_array());
        let names = list
            .into_iter()
            .flatten()
            .filter_map(|v| v["source"].as_str());
        (kind, names.map(String::from).collect::<Vec<_>>())
    });
    if let Some(services) = config["services"].as_object_mut() {
        services.retain(|name, _| name == "caddy");
    }
    if let Some(all) = config.as_object_mut() {
        for (kind, names) in &used {
            if let Some(defined) = all.get_mut(*kind).and_then(|v| v.as_object_mut()) {
                defined.retain(|name, _| names.contains(name));
            }
        }
        let kept = ["name", "services", "volumes", "secrets", "configs"];
        all.retain(|key, _| kept.contains(&key.as_str()));
    }
    let file = Temporary(std::path::absolute(dir)?.join(NO_NETWORK));
    files::replace(&file.0, config.to_string().as_bytes(), Some(0o600))?;
    Ok(Some(file))
}

/// A line of Caddy's log.
fn caddy_log(line: &str) -> Option<serde_json::Value> {
    let log: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    (log["level"].is_string() && log["msg"].is_string()).then_some(log)
}

/// The last error in what Caddy printed: the message of its log line, or the text after
/// `Error:`. `None` when there is neither, or when Caddy did not get to run: Docker can print
/// `Error:` too, but no log line.
fn caddy_error(said: &str) -> Option<String> {
    if !said.lines().any(|l| caddy_log(l).is_some()) {
        return None;
    }
    said.lines().rev().find_map(|line| {
        if let Some(text) = line.trim().strip_prefix("Error:") {
            return Some(text.trim().to_string());
        }
        let log = caddy_log(line)?;
        if log["level"] != "error" {
            return None;
        }
        let msg = log["msg"].as_str()?;
        Some(match log["error"].as_str() {
            Some(error) => format!("{msg}: {error}"),
            None => msg.to_string(),
        })
    })
}

/// The reason in what Compose printed: its first line that is not progress (which Compose
/// starts with a space), a warning or Caddy's log.
fn docker_error(said: &str) -> Option<String> {
    said.lines()
        .find(|l| {
            !l.trim().is_empty()
                && !l.starts_with(' ')
                && !l.starts_with("time=")
                && caddy_log(l).is_none()
        })
        .map(|l| l.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testutil::{CADDY_TYPO, NO_IMAGE};
    use crate::runner::fake::FakeRunner;

    /// The trouble when the check ends with `code` and prints `stderr`.
    fn after(code: i32, stderr: &str) -> Option<Trouble> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Caddyfile.split"), "").unwrap();
        let r = FakeRunner::new();
        r.on(
            "docker compose",
            Out {
                code,
                stdout: String::new(),
                stderr: stderr.into(),
            },
        );
        trouble(&r, dir.path(), &EnvFile::parse(""), Change::default())
    }

    fn refused(why: &str) -> Option<Trouble> {
        Some(Trouble::Refused(why.into()))
    }

    fn not_asked(why: &str) -> Option<Trouble> {
        Some(Trouble::NotAsked(why.into()))
    }

    #[test]
    fn caddys_own_error_is_found_among_its_log_lines() {
        assert_eq!(after(0, CADDY_TYPO), None);
        assert_eq!(
            after(1, CADDY_TYPO),
            refused(
                "adapting config using caddyfile: /etc/caddy/custom/custom.caddy:1: \
                 unrecognized directive: heder"
            )
        );
        // The reason in a field of its own.
        assert_eq!(
            after(
                1,
                "{\"level\":\"error\",\"msg\":\"loading module\",\"error\":\"no such module\"}\n\
                 {\"level\":\"info\",\"msg\":\"servers shutting down\"}\n"
            ),
            refused("loading module: no such module")
        );
        assert_eq!(
            after(
                1,
                "{\"level\":\"info\",\"msg\":\"using config from file\"}\nError: bad directive\n"
            ),
            refused("bad directive")
        );
    }

    #[test]
    fn a_failure_of_docker_is_not_caddys() {
        assert_eq!(
            after(1, NO_IMAGE),
            not_asked(
                "Error response from daemon: failed to resolve reference \
                 \"caddy:2.11-alpine\": connection refused"
            )
        );
        assert_eq!(
            after(1, "Error: failed to bind host port\n"),
            not_asked("Error: failed to bind host port")
        );
        assert_eq!(
            after(
                1,
                "time=\"2026-12-31\" level=warning msg=\"version is obsolete\"\n\
                 yaml: line 2: did not find expected node content\n"
            ),
            not_asked("yaml: line 2: did not find expected node content")
        );
        // Such as a container that was killed.
        assert_eq!(
            after(
                137,
                "{\"level\":\"info\",\"msg\":\"using config from file\"}\n"
            ),
            not_asked("exit code 137")
        );
    }

    #[test]
    fn a_docker_that_cannot_be_run_is_told() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Caddyfile.split"), "").unwrap();
        let r = FakeRunner::new();
        r.absent("docker");
        let res = trouble(&r, dir.path(), &EnvFile::parse(""), Change::default());
        assert!(matches!(res, Some(Trouble::NotAsked(_))), "{res:?}");
    }

    #[test]
    fn the_file_without_a_network_has_no_secrets_and_a_leftover_goes() {
        let dir = tempfile::tempdir().unwrap();
        let r = FakeRunner::new();
        let config = r#"{"name":"blog","networks":{"default":{}},"services":{
            "featherpost":{"environment":{"SESSION_SECRET":"hush"}},
            "caddy":{"image":"caddy","ports":[],"networks":{"default":{}},
                "secrets":[{"source":"token"}]}},
            "secrets":{"token":{"file":"/t"},"other":{"file":"/o"}}}"#;
        r.on(
            "docker compose",
            Out {
                code: 0,
                stdout: config.into(),
                stderr: String::new(),
            },
        );
        let file = without_network(&r, dir.path()).unwrap().unwrap();
        let text = std::fs::read_to_string(&file.0).unwrap();
        let written: serde_json::Value = serde_json::from_str(&text).unwrap();
        let want = serde_json::json!({
            "name": "blog",
            "services": { "caddy": {
                "image": "caddy", "network_mode": "none", "secrets": [{ "source": "token" }],
            } },
            "secrets": { "token": { "file": "/t" } },
        });
        assert_eq!(written, want);
        // Stopped before it could clean up.
        std::mem::forget(file);
        std::fs::write(dir.path().join("Caddyfile.split"), "").unwrap();
        let _ = trouble(&r, dir.path(), &EnvFile::parse(""), Change::default());
        assert!(!dir.path().join(NO_NETWORK).exists());
    }

    #[test]
    fn a_fixed_address_of_caddys_is_no_trouble() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Caddyfile.split"), "").unwrap();
        let r = FakeRunner::new();
        let at = format!(
            "docker compose --project-directory {}",
            dir.path().display()
        );
        let out = |code, stdout: &str, stderr: &str| Out {
            code,
            stdout: stdout.into(),
            stderr: stderr.into(),
        };
        let taken = "Error response from daemon: failed to set up container networking: \
                     Address already in use\n";
        r.on(&format!("{at} run"), out(1, "", taken));
        r.on(
            &format!("{at} config"),
            out(
                0,
                r#"{"services":{"caddy":{"image":"caddy","networks":{"default":{}}}}}"#,
                "",
            ),
        );
        r.on(&format!("{at} -f"), out(0, "", ""));
        let ask = || trouble(&r, dir.path(), &EnvFile::parse(""), Change::default());
        assert_eq!(ask(), None);
        // The file for it is gone.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
