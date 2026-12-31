//! `status` and `versions`.

use semver::Version;
use serde_json::json;

use super::{Ctx, data_path, hosts, human_bytes, read_env};
use crate::docker::{APP, Compose, Health};
use crate::error::{CtlError, Result};
use crate::health::{check_hosts, here_only_note};
use crate::i18n::{self, Lang};
use crate::release;
use crate::runner::cmd;
use crate::shown;
use crate::snapshot::{self, Snapshot};
use crate::state::{self, CtlFile, RunState};
use crate::types::Proxy;
use crate::ui::Mode;

pub(super) fn health_word(h: Health) -> String {
    match h {
        Health::Healthy => t!(en: "healthy", vi: "chạy tốt"),
        Health::Starting => t!(en: "starting", vi: "đang khởi động"),
        Health::Unhealthy => t!(en: "unhealthy", vi: "đang gặp lỗi"),
        Health::Stopped => t!(en: "stopped", vi: "đã dừng"),
        Health::Restarting => t!(
            en: "restarting (it stops at start: see `{logs}`)",
            vi: "khởi động lại liên tục (vừa chạy đã dừng: xem `{logs}`)",
            logs = shown::command("logs")
        ),
        Health::Missing => t!(en: "not running", vi: "không chạy"),
    }
}

/// The container's state when Docker does not say.
pub(super) fn health_unknown() -> String {
    t!(en: "unavailable", vi: "không kiểm tra được")
}

pub(super) fn version_line(st: &RunState) -> String {
    t!(en: "Version: {}", vi: "Phiên bản: {}", st.version)
}

pub(super) fn last_snapshot_line(newest: Option<&Snapshot>) -> String {
    match newest {
        Some(s) => t!(
            en: "Last snapshot: {} ({})",
            vi: "Bản sao lưu gần nhất: {} ({})",
            s.name,
            human_bytes(s.bytes)
        ),
        None => t!(en: "Last snapshot: none", vi: "Bản sao lưu gần nhất: chưa có"),
    }
}

pub(super) fn newer_line(version: &str) -> String {
    t!(en: "Update: {version} is available", vi: "Cập nhật: đã có bản {version}")
}

/// The deployment's state, or an error when `init` did not finish.
fn deployed(ctx: &Ctx) -> Result<(CtlFile, RunState)> {
    let file = state::require(&ctx.dir)?;
    let st = file.state.clone().ok_or_else(state::init_not_finished)?;
    Ok((file, st))
}

/// The warning for an update that recorded its target and never finished.
pub(super) fn unfinished(st: &RunState) -> Option<String> {
    st.pending_version.as_ref().map(|v| {
        let finish = super::update::finish_command(v);
        t!(
            en: "update to {v} did not finish \u{2014} run `{finish}` to finish it or `{rollback}`",
            vi: "lần cập nhật lên {v} chưa xong \u{2014} hãy chạy `{finish}` để làm tiếp cho xong, hoặc `{rollback}` để quay lại bản trước",
            rollback = shown::command("rollback")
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

/// Docker's `3 hours ago` or `About a minute ago` in Vietnamese; other words stay.
fn ago_in_vietnamese(up: &str) -> String {
    let words: Vec<&str> = up.split_whitespace().collect();
    let (about, number, unit) = match words[..] {
        ["Less", "than", "a", "second", "ago"] => return "vừa xong".into(),
        ["About", "a" | "an", unit, "ago"] => ("khoảng ", "1", unit),
        [number, unit, "ago"] if number.parse::<u32>().is_ok() => ("", number, unit),
        _ => return up.into(),
    };
    let unit = match unit.trim_end_matches('s') {
        "second" => "giây",
        "minute" => "phút",
        "hour" => "giờ",
        "day" => "ngày",
        "week" => "tuần",
        "month" => "tháng",
        "year" => "năm",
        _ => return up.into(),
    };
    format!("{about}{number} {unit} trước")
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
    let (env, no_env) = match read_env(&ctx.dir) {
        Ok(env) => (Some(env), None),
        Err(err) => (None, Some(err)),
    };
    let c = Compose::new(ctx.r, &ctx.dir);

    let state = c.health(APP).ok();
    let json = ctx.ui.mode == Mode::Json;
    let health = || state.map_or_else(health_unknown, health_word);
    // The values of `--json` are in English.
    let health = if json {
        i18n::in_english(health)
    } else {
        health()
    };
    // Docker's "up" of a container that keeps restarting counts from its last start: noise.
    let uptime = running_for(&c).filter(|_| state != Some(Health::Restarting));
    let host_names = env
        .as_ref()
        .map(|e| hosts(e, file.mode))
        .unwrap_or_default();
    let ask_hosts = || check_hosts(ctx.r, &host_names, file.proxy);
    let host_health = if json {
        i18n::in_english(ask_hosts)
    } else {
        ask_hosts()
    };
    let free = snapshot::free_bytes(ctx.r, &ctx.dir).ok();
    let data = env
        .as_ref()
        .and_then(|e| snapshot::bytes_to_copy(ctx.r, &data_path(e, &ctx.dir)).ok());
    let mem = memory(ctx);
    let vm_mem = mem.is_none().then(|| docker_memory(ctx)).flatten();
    let newest = snapshot::list(&ctx.dir)
        .ok()
        .and_then(|l| l.into_iter().next());
    // Whether every host answers over HTTPS, with Caddy.
    let tls = (file.proxy == Proxy::Caddy)
        .then(|| !host_health.is_empty() && host_health.iter().all(|h| h.ok));
    let find_update = || -> std::result::Result<Option<String>, String> {
        let rels = release::list(ctx.r).map_err(|e| e.to_string())?;
        if let Some(note) = own_image(&st) {
            return Err(note);
        }
        let current = Version::parse(st.version.trim_start_matches('v'))
            .map_err(|e| unreadable_version(&e))?;
        Ok(release::newer_than(&rels, &current, file.channel)
            .first()
            .map(|r| r.version.to_string()))
    };
    let update = if json {
        i18n::in_english(find_update)
    } else {
        find_update()
    };
    let aside = snapshot::list_aside(&ctx.dir).unwrap_or_default();

    if json {
        let value = json!({
            "version": st.version,
            "pending_version": st.pending_version,
            "address_change_unfinished": state::unfinished_change(&ctx.dir).is_some(),
            "container": { "health": health, "uptime": uptime },
            "hosts": host_health.iter().map(|h| json!({
                "host": h.host, "ok": h.ok, "here_only": h.here_only, "detail": h.detail,
            })).collect::<Vec<_>>(),
            "disk_free_bytes": free,
            "data_bytes": data,
            "memory": mem
                .map(|(t, a)| json!({ "total_bytes": t, "available_bytes": a }))
                .or(vm_mem.map(|t| json!({ "total_bytes": t, "available_bytes": null }))),
            "newest_snapshot": newest.as_ref().map(|s| json!({ "name": s.name, "bytes": s.bytes })),
            "tls": tls.map(|ok| if ok { "valid" } else { "unavailable" }),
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
    ui.intro(&t!(en: "Featherpost status", vi: "Tình trạng Featherpost"));
    ui.info(&version_line(&st));
    if let Some(w) = state::unfinished_change(&ctx.dir) {
        ui.warn(&w);
    }
    if let Some(w) = unfinished(&st) {
        ui.warn(&w);
    }
    if let Some(err) = no_env {
        ui.warn(&err.to_string());
    }
    match &uptime {
        Some(up) => {
            let up = match i18n::lang() {
                Lang::En => up.clone(),
                Lang::Vi => ago_in_vietnamese(up),
            };
            ui.info(&t!(
                en: "Container: {health} (up {up})",
                vi: "Container: {health} (chạy từ {up})"
            ));
        }
        None => ui.info(&t!(en: "Container: {health}", vi: "Container: {health}")),
    }
    for h in &host_health {
        let word = if h.ok {
            t!(en: "ok", vi: "ok")
        } else {
            t!(en: "failed", vi: "lỗi")
        };
        ui.info(&format!("{}: {word} {}", h.host, h.detail));
    }
    let here_only: Vec<&str> = host_health
        .iter()
        .filter(|h| h.here_only)
        .map(|h| h.host.as_str())
        .collect();
    if !here_only.is_empty() {
        let list = here_only.join(", ");
        ui.warn(&format!("{list}: {}", here_only_note()));
    }
    let size = |n: Option<u64>| n.map_or_else(|| t!(en: "unknown", vi: "không rõ"), human_bytes);
    ui.info(&t!(
        en: "Disk: {} free, data {}",
        vi: "Ổ đĩa: còn trống {}, dữ liệu {}",
        size(free),
        size(data)
    ));
    match mem {
        Some((t, a)) => ui.info(&t!(
            en: "Memory: {} available of {}",
            vi: "Bộ nhớ: còn {} trên tổng {}",
            human_bytes(a),
            human_bytes(t)
        )),
        None => match vm_mem {
            Some(t) => ui.info(&t!(
                en: "Memory: {} in Docker's VM (available unknown)",
                vi: "Bộ nhớ: {} trong máy ảo của Docker (không rõ còn trống bao nhiêu)",
                human_bytes(t)
            )),
            None => ui.info(&t!(en: "Memory: unknown", vi: "Bộ nhớ: không rõ")),
        },
    }
    ui.info(&last_snapshot_line(newest.as_ref()));
    match tls {
        Some(true) => ui.info(&t!(en: "TLS: valid", vi: "TLS: hợp lệ")),
        Some(false) => ui.info(&t!(
            en: "TLS: unavailable",
            vi: "TLS: chưa xác nhận được"
        )),
        None => {}
    }
    match &update {
        Ok(Some(v)) => ui.info(&newer_line(v)),
        Ok(None) => ui.info(&t!(
            en: "Update: up to date",
            vi: "Cập nhật: đang dùng bản mới nhất"
        )),
        Err(e) if own_image(&st).is_some() => ui.info(&t!(
            en: "Update: not checked: {e}",
            vi: "Cập nhật: không kiểm tra: {e}"
        )),
        Err(e) => ui.info(&t!(
            en: "update check: unavailable ({e})",
            vi: "Cập nhật: chưa kiểm tra được ({e})"
        )),
    }
    if !aside.is_empty() {
        let list: Vec<String> = aside.iter().map(|p| p.display().to_string()).collect();
        ui.warn(&t!(
            en: "data moved aside when a snapshot was put back: {} \u{2014} remove it when you no \
                 longer need it (`{snapshots} --remove-aside`)",
            vi: "dữ liệu cũ được cất riêng khi khôi phục bản sao lưu: {} \u{2014} khi không cần nữa, \
                 hãy xóa bằng `{snapshots} --remove-aside`",
            list.join(", "),
            snapshots = shown::command("snapshots")
        ));
    }
    Ok(())
}

/// Why releases are not compared, when the deployment runs an image of its own (`update
/// --image`): its tag is no release.
fn own_image(st: &RunState) -> Option<String> {
    let image = st.image.as_ref()?;
    Version::parse(st.version.trim_start_matches('v'))
        .is_err()
        .then(|| {
            t!(
                en: "this deployment runs your own image {image}, which fpostctl cannot compare \
                     with the releases (`{update} --to <VERSION>` goes back to an official one)",
                vi: "blog này chạy image riêng {image}, fpostctl không so sánh được với các bản phát \
                     hành (muốn quay về bản chính thức: `{update} --to <phiên bản>`)",
                update = shown::command("update")
            )
        })
}

fn unreadable_version(err: &semver::Error) -> String {
    t!(
        en: "cannot read the running version: {err}",
        vi: "không đọc được phiên bản đang chạy: {err}"
    )
}

pub fn versions(ctx: &mut Ctx) -> Result<()> {
    let (file, st) = deployed(ctx)?;
    let note = if ctx.ui.mode == Mode::Json {
        i18n::in_english(|| own_image(&st))
    } else {
        own_image(&st)
    };
    let newer = match &note {
        Some(_) => Vec::new(),
        None => {
            let current = Version::parse(st.version.trim_start_matches('v'))
                .map_err(|e| CtlError::Failed(unreadable_version(&e)))?;
            let releases = release::list(ctx.r)?;
            release::newer_than(&releases, &current, file.channel)
                .into_iter()
                .cloned()
                .collect()
        }
    };
    if ctx.ui.mode == Mode::Json {
        let value = json!({
            "running": st.version,
            "previous": st.previous_version,
            "pending": st.pending_version,
            "note": note,
            "newer": newer.iter().map(|r| json!({
                "version": r.version.to_string(), "tag": r.tag, "published": r.published,
            })).collect::<Vec<_>>(),
        });
        ctx.ui.json(&value);
        return Ok(());
    }
    let ui = &mut *ctx.ui;
    ui.info(&t!(en: "Running: {}", vi: "Đang chạy: {}", st.version));
    if let Some(w) = unfinished(&st) {
        ui.warn(&w);
    }
    match &st.previous_version {
        Some(p) => ui.info(&t!(en: "Previous: {p}", vi: "Bản trước: {p}")),
        None => ui.info(&t!(en: "Previous: none", vi: "Bản trước: không có")),
    }
    if let Some(n) = &note {
        ui.info(&t!(
            en: "Newer: not checked: {n}",
            vi: "Bản mới hơn: không kiểm tra: {n}"
        ));
    } else if newer.is_empty() {
        ui.info(&t!(en: "Newer: none", vi: "Bản mới hơn: không có"));
    }
    for r in newer {
        let day = r.published.get(..10).unwrap_or("");
        ui.info(&t!(
            en: "Newer: {} ({day})",
            vi: "Bản mới hơn: {} ({day})",
            r.version
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testutil::{deployment, same_json};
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
            "remove it when you no longer need it (`fpostctl snapshots --remove-aside`)",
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

    /// What `status` or `versions` prints with `--json`, the same in both languages.
    fn json_of(
        dir: &std::path::Path,
        script: impl Fn(&FakeRunner),
        command: fn(&mut Ctx) -> Result<()>,
    ) -> serde_json::Value {
        let out = same_json(|| {
            let r = FakeRunner::new();
            script(&r);
            let (mut ui, cap) = Ui::capture(Mode::Json, false);
            command(&mut Ctx {
                dir: dir.to_path_buf(),
                r: &r,
                ui: &mut ui,
                dry_run: false,
            })
            .unwrap();
            cap.out()
        });
        serde_json::from_str(out.trim()).unwrap()
    }

    #[test]
    fn json_is_the_same_in_both_languages() {
        let (_t, dir) = deployment(5);
        let v = json_of(&dir, |r| script(r, resp(200, RELEASES)), run);
        assert_eq!(v["container"]["health"], "healthy");
        assert_eq!(v["tls"], "valid");
        let v = json_of(&dir, |r| script(r, resp(200, RELEASES)), versions);
        assert_eq!(v["newer"][0]["version"], "0.4.3");

        let no_certificate = |r: &FakeRunner| {
            let alert = "received fatal alert: InternalError";
            r.on_http("https://", Err(alert.into()));
        };
        let v = json_of(&dir, no_certificate, run);
        let detail = v["hosts"][0]["detail"].as_str().unwrap();
        assert!(detail.starts_with("no HTTPS certificate yet"), "{detail}");

        // Nothing answers.
        let v = json_of(&dir, |_| {}, run);
        assert_eq!(v["container"]["health"], "unavailable");
        assert_eq!(v["tls"], "unavailable");
        for (state, want) in [
            ("exited", "stopped"),
            (
                "restarting",
                "restarting (it stops at start: see `fpostctl logs`)",
            ),
        ] {
            let ps = format!("{{\"Service\":\"featherpost\",\"State\":\"{state}\"}}\n");
            let v = json_of(&dir, |r| r.on("docker compose", ok(&ps)), run);
            assert_eq!(v["container"]["health"], want);
        }

        // GitHub's error, a version that is none and an image of one's own.
        let v = json_of(&dir, |r| script(r, resp(403, "rate limited")), run);
        let error = v["update"]["error"].as_str().unwrap();
        assert!(
            error.contains(": refused (GitHub's rate limit for this address"),
            "{error}"
        );
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.state.as_mut().unwrap().version = "edge".into();
        file.save(&dir).unwrap();
        let v = json_of(&dir, |r| script(r, resp(200, RELEASES)), run);
        let error = v["update"]["error"].as_str().unwrap();
        assert!(
            error.starts_with("cannot read the running version"),
            "{error}"
        );
        file.state.as_mut().unwrap().image = Some("me/featherpost".into());
        file.save(&dir).unwrap();
        let note = "this deployment runs your own image me/featherpost";
        let v = json_of(&dir, |r| script(r, resp(200, RELEASES)), run);
        assert!(v["update"]["error"].as_str().unwrap().starts_with(note));
        let v = json_of(&dir, |r| script(r, resp(200, RELEASES)), versions);
        assert!(v["note"].as_str().unwrap().starts_with(note));
    }

    #[test]
    fn status_and_versions_speak_vietnamese() {
        crate::i18n::set(crate::i18n::Lang::Vi);
        let (_t, dir) = deployment(5);
        make_snapshot(&dir, "20261213-100000-manual");
        std::fs::create_dir_all(dir.join("snapshots/20261212-100000-before-restore")).unwrap();
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.state.as_mut().unwrap().pending_version = Some("0.4.3".into());
        file.save(&dir).unwrap();
        let r = FakeRunner::new();
        script(&r, resp(200, RELEASES));
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        let mut ctx = Ctx {
            dir,
            r: &r,
            ui: &mut ui,
            dry_run: false,
        };
        run(&mut ctx).unwrap();
        versions(&mut ctx).unwrap();
        let out = cap.out();
        for want in [
            "Tình trạng Featherpost\n",
            "Phiên bản: 0.4.2\n",
            "cảnh báo: lần cập nhật lên 0.4.3 chưa xong",
            "Container: chạy tốt (chạy từ 3 giờ trước)\n",
            "blog.example: ok 200 (12 ms)\n",
            "Ổ đĩa: còn trống 40.0 GiB, dữ liệu 5.0 MiB\n",
            "Bộ nhớ: còn 976.6 MiB trên tổng 1.9 GiB\n",
            "Bản sao lưu gần nhất: 20261213-100000-manual (2 B)\n",
            "TLS: hợp lệ\n",
            "Cập nhật: đã có bản 0.4.3\n",
            "`fpostctl snapshots --remove-aside`",
            "Đang chạy: 0.4.2\n",
            "Bản trước: 0.4.1\n",
            "Bản mới hơn: 0.4.3 (2026-12-10)\n",
        ] {
            assert!(out.contains(want), "missing `{want}` in:\n{out}");
        }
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
    fn status_and_versions_explain_an_image_of_ones_own() {
        let (_t, dir) = deployment(5);
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        let st = file.state.as_mut().unwrap();
        st.version = "localhost:5000/me/featherpost:edge".into();
        st.image = Some("localhost:5000/me/featherpost".into());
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
        versions(&mut ctx).unwrap();
        run(&mut ctx).unwrap();
        let out = cap.out();
        assert!(out.contains("Newer: not checked: this deployment runs your own image localhost:5000/me/featherpost"), "{out}");
        assert!(
            out.contains("Update: not checked: this deployment runs your own image"),
            "{out}"
        );
        assert!(!out.contains("cannot read the running version"), "{out}");
    }

    #[test]
    fn the_uptime_is_told_in_vietnamese() {
        for (docker, want) in [
            ("29 seconds ago", "29 giây trước"),
            ("1 second ago", "1 giây trước"),
            ("About a minute ago", "khoảng 1 phút trước"),
            ("About an hour ago", "khoảng 1 giờ trước"),
            ("3 weeks ago", "3 tuần trước"),
            ("Less than a second ago", "vừa xong"),
            ("some other words", "some other words"),
        ] {
            assert_eq!(ago_in_vietnamese(docker), want);
        }
    }

    #[test]
    fn a_restarting_container_shows_no_uptime() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on(
            "docker compose",
            ok("{\"Service\":\"featherpost\",\"State\":\"restarting\",\"Health\":\"\",\"RunningFor\":\"3 seconds ago\"}\n"),
        );
        script(&r, resp(200, RELEASES));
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
            out.contains("Container: restarting (it stops at start: see `fpostctl logs`)\n"),
            "{out}"
        );
        assert!(!out.contains("(up 3 seconds ago)"), "{out}");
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
