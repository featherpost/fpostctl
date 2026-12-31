//! Docker Compose in the deployment folder, and the wait for a healthy container.

use std::path::PathBuf;
use std::time::Duration;

use crate::error::{CtlError, Result};
use crate::runner::{Cmd, Out, Runner};
use crate::shown;
use crate::ui::Ui;

/// How long `wait_healthy` waits before giving up.
pub const HEALTH_TIMEOUT: Duration = Duration::from_secs(180);
/// How often `wait_healthy` asks Docker.
pub const HEALTH_POLL: Duration = Duration::from_secs(2);
/// How many log lines a failed wait shows.
const LOG_LINES: u32 = 30;
/// How often `wait_running` asks Docker, every [`HEALTH_POLL`]. Docker waits longer before
/// each start of a container that keeps stopping, so in this time it is seen between two.
const RUNNING_CHECKS: u32 = 5;
/// The app's Compose service. Its image has a healthcheck.
pub const APP: &str = "featherpost";

/// What Docker says about a service's container.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Health {
    Healthy,
    Starting,
    Unhealthy,
    /// The container exists but has exited (after `stop`, or it crashed). Docker keeps the
    /// last health status of such a container, so this is read from its state first.
    Stopped,
    /// The container exited and Docker is starting it again (its restart policy): it stops
    /// at start, such as on a bad setting.
    Restarting,
    Missing,
}

/// `docker compose --project-directory <dir> …`.
pub struct Compose<'a> {
    pub r: &'a dyn Runner,
    pub dir: PathBuf,
}

/// What to do when Docker cannot publish a port, from what Docker printed.
fn bind_hint(said: &str) -> Option<String> {
    if said.contains("cannot assign requested address") {
        Some(t!(
            en: "This machine has no such IP address: an address the app is published on must be one of this machine's own (see `ip -br addr`). Docker in a VM, such as Colima on a Mac, cannot publish on the Mac's addresses. Change the list with `{config_publish} <IP:PORT>...` or `{config_publish} --none`.",
            vi: "Máy này không có địa chỉ IP đó: blog chỉ mở được trên địa chỉ của chính máy này (xem `ip -br addr`). Docker chạy trong máy ảo, như Colima trên Mac, không dùng được địa chỉ của máy Mac. Đổi danh sách bằng `{config_publish} <IP:PORT>...` hoặc `{config_publish} --none`.",
            config_publish = shown::command("config publish")
        ))
    } else if said.contains("address already in use") || said.contains("port is already allocated")
    {
        Some(t!(
            en: "Another program already uses that port: stop it, or publish on another port (`{config_publish}`, without Caddy).",
            vi: "Cổng đó đang được chương trình khác dùng: hãy tắt chương trình đó, hoặc dùng cổng khác (`{config_publish}`, khi không dùng Caddy).",
            config_publish = shown::command("config publish")
        ))
    } else {
        None
    }
}

impl<'a> Compose<'a> {
    pub fn new(r: &'a dyn Runner, dir: impl Into<PathBuf>) -> Compose<'a> {
        Compose { r, dir: dir.into() }
    }

    /// `docker compose --project-directory <dir> <rest…>`.
    pub fn cmd(&self, rest: &[&str]) -> Cmd {
        let mut args = vec![
            "compose".to_string(),
            "--project-directory".to_string(),
            self.dir.display().to_string(),
        ];
        args.extend(rest.iter().map(|a| a.to_string()));
        Cmd {
            program: "docker".into(),
            args,
        }
    }

    /// Run and require exit code 0; the error carries what Compose printed.
    fn run_ok(&self, rest: &[&str]) -> Result<Out> {
        let out = self.r.run(&self.cmd(rest))?;
        if out.code != 0 {
            let said = out.stderr.trim();
            let said = if said.is_empty() {
                out.stdout.trim()
            } else {
                said
            };
            let (args, code) = (rest.join(" "), out.code);
            let mut message = t!(
                en: "docker compose {args} failed (exit {code}): {said}",
                vi: "lệnh docker compose {args} bị lỗi (mã thoát {code}): {said}"
            );
            if let Some(hint) = bind_hint(said) {
                message = format!("{message}\n{hint}");
            }
            return Err(CtlError::Failed(message));
        }
        Ok(out)
    }

    pub fn check_available(&self) -> Result<()> {
        let c = Cmd {
            program: "docker".into(),
            args: vec!["compose".into(), "version".into()],
        };
        match self.r.run(&c) {
            Ok(out) if out.code == 0 => Ok(()),
            _ => Err(CtlError::Failed(t!(
                en: "Docker Compose is not available to this user",
                vi: "người dùng này không dùng được Docker Compose"
            ))),
        }
    }

    pub fn pull(&self, service: &str) -> Result<()> {
        self.run_ok(&["pull", service]).map(drop)
    }

    pub fn up(&self) -> Result<()> {
        self.run_ok(&["up", "-d"]).map(drop)
    }

    pub fn stop(&self, service: &str) -> Result<()> {
        self.run_ok(&["stop", service]).map(drop)
    }

    pub fn start(&self, service: &str) -> Result<()> {
        self.run_ok(&["start", service]).map(drop)
    }

    /// `up -d <service>`: starts a stopped container, and creates it when there is none
    /// (before the first start, or after `docker compose down`), which `start` cannot.
    pub fn up_service(&self, service: &str) -> Result<()> {
        self.run_ok(&["up", "-d", service]).map(drop)
    }

    /// `up -d --force-recreate <service>`: unlike `compose restart`, the new container reads
    /// the current `.env` and Compose file.
    pub fn recreate(&self, service: &str) -> Result<()> {
        self.run_ok(&["up", "-d", "--force-recreate", service])
            .map(drop)
    }

    /// Why the running Caddy cannot read its configuration as the files are now, or `None`.
    /// Caddy keeps what it read at its start, so a wrong line shows only in the next
    /// container. A Caddy that does not run cannot be asked: `None`.
    pub fn caddy_refuses(&self) -> Result<Option<String>> {
        let out = self.exec(
            "caddy",
            &["caddy", "validate", "--config", "/etc/caddy/Caddyfile"],
        )?;
        if out.code == 0 {
            return Ok(None);
        }
        let said = match out.stderr.trim() {
            "" => out.stdout.trim(),
            err => err,
        };
        // Docker's words for a container that cannot be asked.
        if ["is not running", "is restarting"]
            .iter()
            .any(|s| said.contains(s))
        {
            return Ok(None);
        }
        Ok(Some(caddy_error(said).unwrap_or_else(|| said.to_string())))
    }

    /// `--all` so a container that exited shows as such instead of as missing.
    pub fn health(&self, service: &str) -> Result<Health> {
        let out = self.run_ok(&["ps", "--all", "--format", "json", service])?;
        parse_health(service, &out.stdout)
    }

    /// Poll every 2 s for up to 180 s. Unhealthy, or still not healthy at the end, fails with
    /// the service's last 30 log lines.
    pub fn wait_healthy(&self, service: &str, ui: &mut Ui) -> Result<()> {
        let step = ui.step_start(&t!(
            en: "Waiting for {service} to be healthy",
            vi: "Đang chờ {service} chạy tốt"
        ));
        let started = self.r.now();
        let failure = loop {
            let health = match self.health(service) {
                Ok(h) => h,
                Err(err) => {
                    ui.step_fail(step, "");
                    return Err(err);
                }
            };
            let waited = self.r.now().duration_since(started).unsigned_abs();
            match health {
                Health::Healthy => {
                    let secs = waited.as_secs();
                    ui.step_ok(step, &t!(en: "{secs} s", vi: "{secs} giây"));
                    return Ok(());
                }
                Health::Unhealthy => {
                    break t!(en: "{service} is unhealthy", vi: "{service} đang gặp lỗi");
                }
                Health::Stopped => {
                    break t!(en: "{service} stopped", vi: "{service} đã dừng");
                }
                Health::Restarting => {
                    break t!(
                        en: "{service} keeps restarting: it stops at start (see the logs)",
                        vi: "{service} khởi động lại liên tục: vừa chạy đã dừng (xem log)"
                    );
                }
                Health::Starting | Health::Missing if waited >= HEALTH_TIMEOUT => {
                    let secs = HEALTH_TIMEOUT.as_secs();
                    break if health == Health::Missing {
                        t!(
                            en: "{service} did not become healthy within {secs} s (no container)",
                            vi: "sau {secs} giây {service} vẫn chưa chạy tốt (không có container)"
                        )
                    } else {
                        t!(
                            en: "{service} did not become healthy within {secs} s (still starting)",
                            vi: "sau {secs} giây {service} vẫn chưa chạy tốt (còn đang khởi động)"
                        )
                    };
                }
                Health::Starting | Health::Missing => self.r.sleep(HEALTH_POLL),
            }
        };
        ui.step_fail(step, &failure);
        Err(self.with_logs(service, &failure))
    }

    /// For a service without a healthcheck: watches its container for 10 s. One that stops at
    /// start is "running" for moments, so a single look is not enough. The error has the
    /// service's last 30 log lines.
    pub fn wait_running(&self, service: &str, ui: &mut Ui) -> Result<()> {
        let step = ui.step_start(&t!(
            en: "Checking that {service} keeps running",
            vi: "Đang kiểm tra {service} có chạy ổn định không"
        ));
        for _ in 0..RUNNING_CHECKS {
            self.r.sleep(HEALTH_POLL);
            let failure = match self.health(service) {
                Ok(Health::Stopped) => t!(en: "{service} stopped", vi: "{service} đã dừng"),
                Ok(Health::Restarting) => t!(
                    en: "{service} keeps restarting: it stops at start (see the logs)",
                    vi: "{service} khởi động lại liên tục: vừa chạy đã dừng (xem log)"
                ),
                Ok(Health::Missing) => t!(
                    en: "{service} is not running (no container)",
                    vi: "{service} không chạy (không có container)"
                ),
                Ok(Health::Healthy | Health::Starting | Health::Unhealthy) => continue,
                Err(err) => {
                    ui.step_fail(step, "");
                    return Err(err);
                }
            };
            ui.step_fail(step, &failure);
            return Err(self.with_logs(service, &failure));
        }
        ui.step_ok(step, "");
        Ok(())
    }

    /// `failure` with the service's last log lines.
    fn with_logs(&self, service: &str, failure: &str) -> CtlError {
        let logs = match self.logs(service, LOG_LINES) {
            Ok(text) if text.trim().is_empty() => {
                t!(en: "(no log lines)", vi: "(không có dòng log nào)")
            }
            Ok(text) => text.trim_end().to_string(),
            Err(err) => {
                t!(en: "(logs unavailable: {err})", vi: "(không xem được log: {err})")
            }
        };
        // Callers show the first line alone as the reason.
        CtlError::Failed(t!(
            en: "{failure}\nLast {LOG_LINES} log lines:\n{logs}",
            vi: "{failure}\n{LOG_LINES} dòng log cuối:\n{logs}"
        ))
    }

    pub fn logs(&self, service: &str, tail: u32) -> Result<String> {
        let tail = tail.to_string();
        let out = self.run_ok(&["logs", "--no-color", "--tail", &tail, service])?;
        Ok(out.stdout)
    }

    /// `docker compose logs <args…>` on the terminal.
    pub fn logs_attached(&self, args: &[String]) -> Result<i32> {
        let mut rest = vec!["logs"];
        rest.extend(args.iter().map(String::as_str));
        Ok(self.r.run_attached(&self.cmd(&rest))?)
    }

    /// `docker compose run --rm featherpost <args…>` on the terminal.
    pub fn run_attached(&self, args: &[String]) -> Result<i32> {
        let mut rest = vec!["run", "--rm", APP];
        rest.extend(args.iter().map(String::as_str));
        Ok(self.r.run_attached(&self.cmd(&rest))?)
    }

    /// `docker compose exec -T <service> <args…>`; the caller reads the exit code.
    pub fn exec(&self, service: &str, args: &[&str]) -> Result<Out> {
        let mut rest = vec!["exec", "-T", service];
        rest.extend_from_slice(args);
        Ok(self.r.run(&self.cmd(&rest))?)
    }
}

/// The last error in what Caddy printed: the message of its JSON log line, or the text after
/// `Error:`. `None` when there is neither.
fn caddy_error(said: &str) -> Option<String> {
    said.lines().rev().find_map(|line| {
        let line = line.trim();
        if let Some(text) = line.strip_prefix("Error:") {
            return Some(text.trim().to_string());
        }
        let log: serde_json::Value = serde_json::from_str(line).ok()?;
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

/// Reads `docker compose ps --format json`: one object per line, or one array (older Compose).
fn parse_health(service: &str, text: &str) -> Result<Health> {
    let bad = |err: serde_json::Error| {
        CtlError::Failed(t!(
            en: "cannot read `docker compose ps` output: {err}",
            vi: "không đọc được kết quả của `docker compose ps`: {err}"
        ))
    };
    let text = text.trim();
    let items: Vec<serde_json::Value> = if text.starts_with('[') {
        serde_json::from_str(text).map_err(bad)?
    } else {
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()
            .map_err(bad)?
    };
    let field = |v: &serde_json::Value, k: &str| {
        v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
    };
    let Some(item) = items.iter().find(|v| field(v, "Service") == service) else {
        return Ok(Health::Missing);
    };
    Ok(
        match (
            field(item, "Health").as_str(),
            field(item, "State").as_str(),
        ) {
            (_, "exited" | "dead") => Health::Stopped,
            ("healthy", _) => Health::Healthy,
            ("unhealthy", _) => Health::Unhealthy,
            ("starting", _) => Health::Starting,
            // No health status. The app's image has a healthcheck, so it is not up yet; other
            // services (Caddy) have none, so running is as good as it gets.
            (_, "running") if service == APP => Health::Starting,
            (_, "running") => Health::Healthy,
            (_, "restarting") => Health::Restarting,
            (_, "created") => Health::Starting,
            _ => Health::Unhealthy,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::fake::FakeRunner;
    use crate::ui::{Mode, Ui};

    const PS: &str = "docker compose --project-directory /srv/fp ps";

    fn ok(stdout: &str) -> Out {
        Out {
            code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    fn fail(stderr: &str) -> Out {
        Out {
            code: 1,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    fn ps(state: &str, health: &str) -> Out {
        ok(&format!(
            "{{\"Service\":\"featherpost\",\"State\":\"{state}\",\"Health\":\"{health}\"}}\n"
        ))
    }

    fn sleeps(r: &FakeRunner) -> usize {
        r.calls().iter().filter(|c| c.starts_with("sleep")).count()
    }

    #[test]
    fn commands_run_in_the_deployment_folder() {
        let r = FakeRunner::new();
        r.on("docker compose", ok(""));
        let c = Compose::new(&r, "/srv/fp");
        c.check_available().unwrap();
        c.pull(APP).unwrap();
        c.up().unwrap();
        c.stop(APP).unwrap();
        c.start(APP).unwrap();
        c.recreate("caddy").unwrap();
        c.exec(APP, &["fpost", "version"]).unwrap();
        c.run_attached(&["fpost".into(), "check".into()]).unwrap();
        c.logs_attached(&["-f".into(), APP.into()]).unwrap();
        let p = "docker compose --project-directory /srv/fp";
        assert_eq!(
            r.calls(),
            vec![
                "docker compose version".to_string(),
                format!("{p} pull featherpost"),
                format!("{p} up -d"),
                format!("{p} stop featherpost"),
                format!("{p} start featherpost"),
                format!("{p} up -d --force-recreate caddy"),
                format!("{p} exec -T featherpost fpost version"),
                format!("{p} run --rm featherpost fpost check"),
                format!("{p} logs -f featherpost"),
            ]
        );
    }

    #[test]
    fn compose_missing_is_reported() {
        let r = FakeRunner::new();
        let c = Compose::new(&r, "/srv/fp");
        let err = c.check_available().unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)));
        assert_eq!(
            err.to_string(),
            "Docker Compose is not available to this user"
        );
    }

    #[test]
    fn a_failed_command_names_its_stderr() {
        let r = FakeRunner::new();
        r.on("docker compose", fail("no such service: web"));
        let err = Compose::new(&r, "/srv/fp").stop("web").unwrap_err();
        assert!(err.to_string().contains("no such service: web"), "{err}");
    }

    #[test]
    fn a_failed_bind_explains_itself() {
        let r = FakeRunner::new();
        r.on(
            "docker compose",
            fail("Error: failed to bind host port 192.168.0.163:3000/tcp: cannot assign requested address"),
        );
        let err = Compose::new(&r, "/srv/fp").up().unwrap_err().to_string();
        assert!(err.contains("cannot assign requested address"), "{err}");
        assert!(err.contains("no such IP address"), "{err}");
        assert!(err.contains("fpostctl config publish --none"), "{err}");
        let r = FakeRunner::new();
        r.on(
            "docker compose",
            fail("Bind for 0.0.0.0:80 failed: port is already allocated"),
        );
        let err = Compose::new(&r, "/srv/fp").up().unwrap_err().to_string();
        assert!(
            err.contains("Another program already uses that port"),
            "{err}"
        );
        assert_eq!(bind_hint("no such service: web"), None);
    }

    #[test]
    fn health_reads_lines_and_arrays() {
        let line = "{\"Service\":\"caddy\",\"State\":\"running\",\"Health\":\"\"}\n\
                    {\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n";
        assert_eq!(parse_health(APP, line).unwrap(), Health::Healthy);
        let arr = "[{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"unhealthy\"}]";
        assert_eq!(parse_health(APP, arr).unwrap(), Health::Unhealthy);
        let starting =
            "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"starting\"}";
        assert_eq!(parse_health(APP, starting).unwrap(), Health::Starting);
        assert_eq!(parse_health(APP, "").unwrap(), Health::Missing);
        assert_eq!(parse_health(APP, "[]").unwrap(), Health::Missing);
        assert_eq!(
            parse_health(APP, line.lines().next().unwrap()).unwrap(),
            Health::Missing
        );
        // Running with no health status: the app has a healthcheck, so it is still starting;
        // Caddy has none, so running is healthy.
        let empty = "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"\"}";
        assert_eq!(parse_health(APP, empty).unwrap(), Health::Starting);
        assert_eq!(parse_health("caddy", line).unwrap(), Health::Healthy);
        let exited = "{\"Service\":\"featherpost\",\"State\":\"exited\",\"Health\":\"\"}";
        assert_eq!(parse_health(APP, exited).unwrap(), Health::Stopped);
        // A stopped container keeps its last health status: the state wins.
        let stopped = "{\"Service\":\"featherpost\",\"State\":\"exited\",\"Health\":\"unhealthy\"}";
        assert_eq!(parse_health(APP, stopped).unwrap(), Health::Stopped);
        let dead = "{\"Service\":\"featherpost\",\"State\":\"dead\",\"Health\":\"healthy\"}";
        assert_eq!(parse_health(APP, dead).unwrap(), Health::Stopped);
        let restarting = "{\"Service\":\"featherpost\",\"State\":\"restarting\",\"Health\":\"\"}";
        assert_eq!(parse_health(APP, restarting).unwrap(), Health::Restarting);
        assert!(parse_health(APP, "not json").is_err());
    }

    #[test]
    fn health_asks_for_stopped_containers_too() {
        let r = FakeRunner::new();
        r.on(PS, ps("running", "healthy"));
        assert_eq!(
            Compose::new(&r, "/srv/fp").health(APP).unwrap(),
            Health::Healthy
        );
        assert_eq!(
            r.calls(),
            vec![format!("{PS} --all --format json featherpost")]
        );
    }

    #[test]
    fn wait_healthy_succeeds_when_healthy() {
        let r = FakeRunner::new();
        r.on(PS, ps("running", "starting"));
        r.on(PS, ps("running", "starting"));
        r.on(PS, ps("running", "healthy"));
        let (mut ui, cap) = Ui::capture(Mode::Plain, true);
        Compose::new(&r, "/srv/fp")
            .wait_healthy(APP, &mut ui)
            .unwrap();
        assert_eq!(sleeps(&r), 2);
        assert!(r.calls().iter().all(|c| !c.contains(" logs ")));
        assert!(cap.out().contains("ok: "), "{}", cap.out());
    }

    #[test]
    fn wait_healthy_times_out_after_180s_with_logs() {
        let r = FakeRunner::new();
        r.on(PS, ps("running", "starting"));
        r.on(
            "docker compose --project-directory /srv/fp logs",
            ok("line one\nmigration 12 is slow\n"),
        );
        let (mut ui, cap) = Ui::capture(Mode::Plain, true);
        let err = Compose::new(&r, "/srv/fp")
            .wait_healthy(APP, &mut ui)
            .unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)));
        let msg = err.to_string();
        assert!(msg.contains("180 s"), "{msg}");
        assert!(msg.contains("migration 12 is slow"), "{msg}");
        // 180 s at one poll every 2 s.
        assert_eq!(sleeps(&r), 90);
        assert!(
            r.calls()
                .iter()
                .all(|c| !c.starts_with("sleep") || c == "sleep 2000ms")
        );
        let logs =
            "docker compose --project-directory /srv/fp logs --no-color --tail 30 featherpost";
        assert!(r.calls().iter().any(|c| c == logs));
        assert!(cap.out().contains("failed: "), "{}", cap.out());
    }

    #[test]
    fn wait_healthy_stops_at_unhealthy_with_logs() {
        let r = FakeRunner::new();
        r.on(PS, ps("running", "starting"));
        r.on(PS, ps("running", "unhealthy"));
        r.on(
            "docker compose --project-directory /srv/fp logs",
            ok("db locked\n"),
        );
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = Compose::new(&r, "/srv/fp")
            .wait_healthy(APP, &mut ui)
            .unwrap_err();
        assert!(err.to_string().contains("unhealthy"), "{err}");
        assert!(err.to_string().contains("db locked"), "{err}");
        assert_eq!(sleeps(&r), 1);
    }

    #[test]
    fn wait_running_sees_a_crash_loop_between_its_starts() {
        let caddy = |state: &str| {
            ok(&format!(
                "{{\"Service\":\"caddy\",\"State\":\"{state}\",\"Health\":\"\"}}\n"
            ))
        };
        let wait = |answers: Vec<Out>| {
            let r = FakeRunner::new();
            for out in answers {
                r.on(PS, out);
            }
            r.on(
                "docker compose --project-directory /srv/fp logs",
                ok("unrecognized directive\n"),
            );
            let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
            let res = Compose::new(&r, "/srv/fp").wait_running("caddy", &mut ui);
            (res.map_err(|e| e.to_string()), sleeps(&r))
        };
        assert_eq!(wait(vec![caddy("running")]), (Ok(()), 5));
        let (res, slept) = wait(vec![
            caddy("running"),
            caddy("running"),
            caddy("restarting"),
        ]);
        let err = res.unwrap_err();
        assert!(err.starts_with("caddy keeps restarting"), "{err}");
        // The first line is the reason alone: callers show it without the logs.
        assert!(
            err.ends_with("(see the logs)\nLast 30 log lines:\nunrecognized directive"),
            "{err}"
        );
        assert_eq!(slept, 3);
        let err = wait(vec![caddy("exited")]).0.unwrap_err();
        assert!(err.starts_with("caddy stopped"), "{err}");
        let err = wait(vec![ok("")]).0.unwrap_err();
        assert!(err.contains("no container"), "{err}");
        assert!(wait(vec![fail("no daemon")]).0.is_err());
    }

    #[test]
    fn a_failure_is_explained_in_vietnamese_with_dockers_own_words() {
        crate::i18n::set(crate::i18n::Lang::Vi);
        let r = FakeRunner::new();
        r.on(
            "docker compose",
            fail("Bind for 0.0.0.0:80 failed: port is already allocated"),
        );
        let err = Compose::new(&r, "/srv/fp").up().unwrap_err().to_string();
        let (first, hint) = err.split_once('\n').unwrap();
        assert!(first.ends_with("Bind for 0.0.0.0:80 failed: port is already allocated"));
        assert!(hint.starts_with("Cổng đó đang được chương trình khác dùng"));

        let r = FakeRunner::new();
        r.on(PS, ps("running", "unhealthy"));
        r.on(
            "docker compose --project-directory /srv/fp logs",
            ok("db locked\n"),
        );
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = Compose::new(&r, "/srv/fp")
            .wait_healthy(APP, &mut ui)
            .unwrap_err();
        // Callers show the first line as the reason.
        assert_eq!(
            err.to_string(),
            "featherpost đang gặp lỗi\n30 dòng log cuối:\ndb locked"
        );
    }
}
