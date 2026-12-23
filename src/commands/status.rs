//! `status` and `versions`.

use semver::Version;
use serde_json::json;

use super::{Ctx, data_path, hosts, human_bytes, read_env};
use crate::docker::{APP, Compose, Health};
use crate::error::{CtlError, Result};
use crate::health::check_hosts;
use crate::release;
use crate::runner::cmd;
use crate::snapshot;
use crate::state::{self, CtlFile, RunState};
use crate::types::Proxy;
use crate::ui::Mode;

pub(super) fn health_word(h: Health) -> &'static str {
    match h {
        Health::Healthy => "healthy",
        Health::Starting => "starting",
        Health::Unhealthy => "unhealthy",
        Health::Stopped => "stopped",
        Health::Restarting => "restarting (it stops at start: see `fpostctl logs`)",
        Health::Missing => "not running",
    }
}

/// The deployment's state, or an error when `init` did not finish.
fn deployed(ctx: &Ctx) -> Result<(CtlFile, RunState)> {
    let file = state::require(&ctx.dir)?;
    let st = file
        .state
        .clone()
        .ok_or_else(|| CtlError::Usage("init has not finished: run fpostctl init".into()))?;
    Ok((file, st))
}

/// The warning for an update that recorded its target and never finished.
pub(super) fn unfinished(st: &RunState) -> Option<String> {
    st.pending_version.as_ref().map(|v| {
        format!(
            "update to {v} did not finish \u{2014} run `{}` to finish it or `fpostctl rollback`",
            super::update::finish_command(v)
        )
    })
}

/// `RunningFor` of the app's container, as Docker words it (`3 hours ago`).
fn running_for(c: &Compose) -> Option<String> {
    let out =
        c.r.run(&c.cmd(&["ps", "--format", "json", APP]))
            .ok()
            .filter(|o| o.code == 0)?;
    let text = out.stdout.trim();
    let items: Vec<serde_json::Value> = if text.starts_with('[') {
        serde_json::from_str(text).ok()?
    } else {
        text.lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    };
    items
        .iter()
        .find(|v| v["Service"].as_str() == Some(APP))
        .and_then(|v| v["RunningFor"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The memory Docker's machine has, for a host without `/proc/meminfo` (a Mac, where
/// Docker runs in a VM): the total only.
fn docker_memory(ctx: &Ctx) -> Option<u64> {
    let out = ctx
        .r
        .run(&cmd("docker", &["info", "--format", "{{.MemTotal}}"]))
        .ok()
        .filter(|o| o.code == 0)?;
    out.stdout.trim().parse().ok()
}

/// `(total, available)` bytes from `/proc/meminfo`.
fn memory(ctx: &Ctx) -> Option<(u64, u64)> {
    let out = ctx
        .r
        .run(&cmd("cat", &["/proc/meminfo"]))
        .ok()
        .filter(|o| o.code == 0)?;
    let kb = |key: &str| {
        out.stdout
            .lines()
            .find_map(|l| {
                l.strip_prefix(key)?
                    .trim()
                    .strip_suffix("kB")?
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .map(|k| k * 1024)
    };
    Some((kb("MemTotal:")?, kb("MemAvailable:")?))
}

pub fn run(ctx: &mut Ctx) -> Result<()> {
    let (file, st) = deployed(ctx)?;
    let env = read_env(&ctx.dir).ok();
    let c = Compose::new(ctx.r, &ctx.dir);

    let health = c.health(APP).map(health_word).unwrap_or("unavailable");
    let uptime = running_for(&c);
    let host_names = env
        .as_ref()
        .map(|e| hosts(e, file.mode))
        .unwrap_or_default();
    let host_health = check_hosts(ctx.r, &host_names, file.proxy);
    let free = snapshot::free_bytes(ctx.r, &ctx.dir).ok();
    let data = env
        .as_ref()
        .and_then(|e| snapshot::bytes_to_copy(ctx.r, &data_path(e, &ctx.dir)).ok());
    let mem = memory(ctx);
    let vm_mem = mem.is_none().then(|| docker_memory(ctx)).flatten();
    let newest = snapshot::list(&ctx.dir)
        .ok()
        .and_then(|l| l.into_iter().next());
    let tls = (file.proxy == Proxy::Caddy).then(|| {
        if !host_health.is_empty() && host_health.iter().all(|h| h.ok) {
            "valid"
        } else {
            "unavailable"
        }
    });
    let update: std::result::Result<Option<String>, String> = release::list(ctx.r)
        .map_err(|e| e.to_string())
        .and_then(|rels| {
            let current = Version::parse(st.version.trim_start_matches('v'))
                .map_err(|e| format!("cannot read the running version: {e}"))?;
            Ok(release::newer_than(&rels, &current, file.channel)
                .first()
                .map(|r| r.version.to_string()))
        });
    let aside = snapshot::list_aside(&ctx.dir).unwrap_or_default();

    if ctx.ui.mode == Mode::Json {
        let value = json!({
            "version": st.version,
            "pending_version": st.pending_version,
            "container": { "health": health, "uptime": uptime },
            "hosts": host_health.iter().map(|h| json!({
                "host": h.host, "ok": h.ok, "detail": h.detail,
            })).collect::<Vec<_>>(),
            "disk_free_bytes": free,
            "data_bytes": data,
            "memory": mem
                .map(|(t, a)| json!({ "total_bytes": t, "available_bytes": a }))
                .or(vm_mem.map(|t| json!({ "total_bytes": t, "available_bytes": null }))),
            "newest_snapshot": newest.as_ref().map(|s| json!({ "name": s.name, "bytes": s.bytes })),
            "tls": tls,
            "update": match &update {
                Ok(latest) => json!({ "available": latest.is_some(), "latest": latest, "error": null }),
                Err(e) => json!({ "available": false, "latest": null, "error": e }),
            },
            "aside": aside.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        });
        ctx.ui.json(&value);
        return Ok(());
    }

    let ui = &mut *ctx.ui;
    ui.intro("Featherpost status");
    ui.info(&format!("Version: {}", st.version));
    if let Some(w) = unfinished(&st) {
        ui.warn(&w);
    }
    match &uptime {
        Some(up) => ui.info(&format!("Container: {health} (up {up})")),
        None => ui.info(&format!("Container: {health}")),
    }
    for h in &host_health {
        let word = if h.ok { "ok" } else { "failed" };
        ui.info(&format!("{}: {word} {}", h.host, h.detail));
    }
    let size = |n: Option<u64>| n.map_or("unknown".to_string(), human_bytes);
    ui.info(&format!("Disk: {} free, data {}", size(free), size(data)));
    match mem {
        Some((t, a)) => ui.info(&format!(
            "Memory: {} available of {}",
            human_bytes(a),
            human_bytes(t)
        )),
        None => match vm_mem {
            Some(t) => ui.info(&format!(
                "Memory: {} in Docker's VM (available unknown)",
                human_bytes(t)
            )),
            None => ui.info("Memory: unknown"),
        },
    }
    match &newest {
        Some(s) => ui.info(&format!(
            "Last snapshot: {} ({})",
            s.name,
            human_bytes(s.bytes)
        )),
        None => ui.info("Last snapshot: none"),
    }
    if let Some(tls) = tls {
        ui.info(&format!("TLS: {tls}"));
    }
    match &update {
        Ok(Some(v)) => ui.info(&format!("Update: {v} is available")),
        Ok(None) => ui.info("Update: up to date"),
        Err(e) => ui.info(&format!("update check: unavailable ({e})")),
    }
    for p in &aside {
        ui.warn(&format!(
            "data moved aside when a snapshot was put back: {} \u{2014} remove it when you no longer need it",
            p.display()
        ));
    }
    Ok(())
}

pub fn versions(ctx: &mut Ctx) -> Result<()> {
    let (file, st) = deployed(ctx)?;
    let current = Version::parse(st.version.trim_start_matches('v'))
        .map_err(|e| CtlError::Failed(format!("cannot read the running version: {e}")))?;
    let releases = release::list(ctx.r)?;
    let newer = release::newer_than(&releases, &current, file.channel);
    if ctx.ui.mode == Mode::Json {
        let value = json!({
            "running": st.version,
            "previous": st.previous_version,
            "pending": st.pending_version,
            "newer": newer.iter().map(|r| json!({
                "version": r.version.to_string(), "tag": r.tag, "published": r.published,
            })).collect::<Vec<_>>(),
        });
        ctx.ui.json(&value);
        return Ok(());
    }
    let ui = &mut *ctx.ui;
    ui.info(&format!("Running: {}", st.version));
    if let Some(w) = unfinished(&st) {
        ui.warn(&w);
    }
    match &st.previous_version {
        Some(p) => ui.info(&format!("Previous: {p}")),
        None => ui.info("Previous: none"),
    }
    if newer.is_empty() {
        ui.info("Newer: none");
    }
    for r in newer {
        let day = r.published.get(..10).unwrap_or("");
        ui.info(&format!("Newer: {} ({day})", r.version));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testutil::deployment;
    use crate::runner::fake::FakeRunner;
    use crate::runner::{HttpResp, Out};
    use crate::ui::{Mode, Ui};

    fn ok(stdout: &str) -> Out {
        Out {
            code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    fn resp(status: u16, body: &str) -> std::result::Result<HttpResp, String> {
        Ok(HttpResp {
            status,
            body: body.into(),
            millis: 12,
        })
    }

    const PS: &str = "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\",\"RunningFor\":\"3 hours ago\"}\n";
    const DF: &str =
        "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/x 100 1 41943040 1% /s\n";
    const MEMINFO: &str =
        "MemTotal:        2000000 kB\nMemFree:          100000 kB\nMemAvailable:    1000000 kB\n";
    const RELEASES: &str = "[{\"tag_name\":\"v0.4.3\",\"draft\":false,\"body\":\"n\",\"published_at\":\"2026-12-10T00:00:00Z\"},{\"tag_name\":\"v0.4.2\",\"draft\":false,\"body\":\"\",\"published_at\":\"2026-12-01T00:00:00Z\"}]";

    fn script(r: &FakeRunner, releases: std::result::Result<HttpResp, String>) {
        r.on("docker compose", ok(PS));
        r.on("docker run", ok(DF));
        r.on("docker run", ok("5120\n"));
        r.on("cat /proc/meminfo", ok(MEMINFO));
        r.on_http("https://blog.example/healthz", resp(200, ""));
        r.on_http("https://admin.example/healthz", resp(200, ""));
        r.on_http("https://pages.example/healthz", resp(200, ""));
        r.on_http(
            "https://api.github.com/repos/featherpost/featherpost/releases",
            releases,
        );
    }

    fn make_snapshot(dir: &std::path::Path, name: &str) {
        let p = dir.join("snapshots").join(name);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("files.tar.gz"), "x").unwrap();
        std::fs::write(p.join("db.tar.gz"), "x").unwrap();
    }

    #[test]
    fn status_prints_all_fields_plain() {
        let (_t, dir) = deployment(5);
        make_snapshot(&dir, "20261213-100000-manual");
        std::fs::create_dir_all(dir.join("snapshots/20261212-100000-before-rollback")).unwrap();
        let r = FakeRunner::new();
        script(&r, resp(200, RELEASES));
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        run(&mut Ctx {
            dir: dir.clone(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let out = cap.out();
        for want in [
            "Version: 0.4.2",
            "Container: healthy (up 3 hours ago)",
            "blog.example: ok 200 (12 ms)",
            "admin.example: ok",
            "Disk: 40.0 GiB free, data 5.0 MiB",
            "Memory: 976.6 MiB available of 1.9 GiB",
            "Last snapshot: 20261213-100000-manual",
            "TLS: valid",
            "Update: 0.4.3 is available",
            "warning: data moved aside when a snapshot was put back:",
            "remove it when you no longer need it",
        ] {
            assert!(out.contains(want), "missing `{want}` in:\n{out}");
        }
        assert!(!out.contains("hunter2"), "{out}");
    }

    #[test]
    fn a_stopped_container_reads_stopped_not_its_last_health() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        // Docker keeps the last health status of a container that has exited.
        r.on(
            "docker compose",
            ok("{\"Service\":\"featherpost\",\"State\":\"exited\",\"Health\":\"unhealthy\",\"RunningFor\":\"3 hours ago\"}\n"),
        );
        r.on("docker run", ok(DF));
        r.on("docker run", ok("5120\n"));
        r.on("cat /proc/meminfo", ok(MEMINFO));
        r.on_http("https://", Err("connection refused".into()));
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        run(&mut Ctx {
            dir,
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let out = cap.out();
        assert!(out.contains("Container: stopped"), "{out}");
        assert!(!out.contains("unhealthy"), "{out}");
    }

    #[test]
    fn status_survives_github_403() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        script(&r, resp(403, "rate limited"));
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        run(&mut Ctx {
            dir,
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let out = cap.out();
        assert!(
            out.contains("update check: unavailable (GitHub: HTTP 403 for "),
            "{out}"
        );
        assert!(out.contains("Version: 0.4.2"), "{out}");
    }

    #[test]
    fn status_json_has_version_and_hosts() {
        let (_t, dir) = deployment(5);
        std::fs::create_dir_all(dir.join("snapshots/20261212-100000-before-rollback")).unwrap();
        let r = FakeRunner::new();
        script(&r, resp(200, RELEASES));
        let (mut ui, cap) = Ui::capture(Mode::Json, false);
        run(&mut Ctx {
            dir,
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(cap.out().trim()).unwrap();
        assert_eq!(v["version"], "0.4.2");
        assert_eq!(v["container"]["health"], "healthy");
        assert_eq!(v["hosts"].as_array().unwrap().len(), 3);
        assert_eq!(v["hosts"][0]["host"], "blog.example");
        assert_eq!(v["hosts"][0]["ok"], true);
        assert_eq!(v["update"]["latest"], "0.4.3");
        assert_eq!(v["aside"].as_array().unwrap().len(), 1);
        assert!(!cap.out().contains("hunter2"));
    }

    #[test]
    fn versions_lists_running_previous_and_newer() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        script(&r, resp(200, RELEASES));
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        versions(&mut Ctx {
            dir,
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let out = cap.out();
        assert!(out.contains("Running: 0.4.2"), "{out}");
        assert!(out.contains("Previous: 0.4.1"), "{out}");
        assert!(out.contains("0.4.3"), "{out}");
    }

    #[test]
    fn status_and_versions_show_an_unfinished_update() {
        const LINE: &str = "update to 0.4.3 did not finish \u{2014} run `fpostctl update --to 0.4.3` to finish it or `fpostctl rollback`";
        let (_t, dir) = deployment(5);
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.state.as_mut().unwrap().pending_version = Some("0.4.3".into());
        file.save(&dir).unwrap();
        let r = FakeRunner::new();
        script(&r, resp(200, RELEASES));
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        let mut ctx = Ctx {
            dir: dir.clone(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        };
        run(&mut ctx).unwrap();
        versions(&mut ctx).unwrap();
        let out = cap.out();
        assert_eq!(out.matches(LINE).count(), 2, "{out}");

        let (mut ui, cap) = Ui::capture(Mode::Json, false);
        run(&mut Ctx {
            dir,
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(cap.out().trim()).unwrap();
        assert_eq!(v["pending_version"], "0.4.3");
    }
}
