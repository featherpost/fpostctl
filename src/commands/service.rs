//! `start`, `stop`, `restart`, `logs`, `run`, `snapshot` and `snapshots`.
//!
//! These act on the app's container; the proxy keeps running.

use serde_json::json;

use super::{Ctx, data_path, human_bytes, read_env};
use crate::docker::{APP, Compose};
use crate::error::{CtlError, Result};
use crate::snapshot;
use crate::state::{self, CtlFile};
use crate::ui::Mode;

/// Snapshots need this much free space on top of what they copy.
const SNAPSHOT_HEADROOM: u64 = 1024 * 1024 * 1024;
/// How many log lines `logs` starts from.
const LOG_TAIL: &str = "200";
/// What `restart` runs before the service name: a new container, so `.env` changes apply.
const RECREATE: &[&str] = &["up", "-d", "--force-recreate"];
/// The reason of a snapshot taken by hand.
const MANUAL: &str = "manual";

fn load(ctx: &Ctx) -> Result<CtlFile> {
    state::require(&ctx.dir)
}

/// Print the commands a dry run would execute.
fn plan(ctx: &mut Ctx, lines: &[String]) {
    ctx.ui.info("dry run: nothing is changed. Would run:");
    for l in lines {
        ctx.ui.info(&format!("  {l}"));
    }
}

fn restart_plan(c: &Compose, verb: &[&str]) -> Vec<String> {
    let mut rest = verb.to_vec();
    rest.push(APP);
    vec![c.cmd(&rest).line(), format!("wait until {APP} is healthy")]
}

pub fn start(ctx: &mut Ctx) -> Result<()> {
    load(ctx)?;
    let c = Compose::new(ctx.r, &ctx.dir);
    if ctx.dry_run {
        plan(ctx, &restart_plan(&c, &["up", "-d"]));
        return Ok(());
    }
    c.up_service(APP)?;
    c.wait_healthy(APP, ctx.ui)?;
    ctx.ui.outro_ok("The server is running");
    Ok(())
}

pub fn stop(ctx: &mut Ctx) -> Result<()> {
    load(ctx)?;
    let c = Compose::new(ctx.r, &ctx.dir);
    if ctx.dry_run {
        plan(ctx, &[c.cmd(&["stop", APP]).line()]);
        return Ok(());
    }
    if !ctx
        .ui
        .confirm("Stop the server? The blog goes offline.", false)?
    {
        ctx.ui.info("Nothing stopped.");
        return Ok(());
    }
    c.stop(APP)?;
    ctx.ui.outro_ok("The server is stopped");
    Ok(())
}

pub fn restart(ctx: &mut Ctx) -> Result<()> {
    load(ctx)?;
    if let Some(w) = state::unfinished_change(&ctx.dir) {
        ctx.ui.warn(&w);
    }
    let c = Compose::new(ctx.r, &ctx.dir);
    if ctx.dry_run {
        plan(ctx, &restart_plan(&c, RECREATE));
        return Ok(());
    }
    c.recreate(APP)?;
    c.wait_healthy(APP, ctx.ui)?;
    ctx.ui.outro_ok("The server is running");
    Ok(())
}

pub fn logs(
    ctx: &mut Ctx,
    follow: bool,
    errors: bool,
    since: Option<&str>,
    caddy: bool,
) -> Result<()> {
    if errors && follow {
        return Err(CtlError::Usage(
            "--errors cannot be combined with --follow".into(),
        ));
    }
    load(ctx)?;
    let mut args: Vec<String> = Vec::new();
    if errors {
        args.push("--no-color".into());
    }
    if follow {
        args.push("-f".into());
    }
    if let Some(s) = since {
        args.push("--since".into());
        args.push(s.to_string());
    }
    args.push("--tail".into());
    args.push(LOG_TAIL.into());
    args.push(if caddy { "caddy" } else { APP }.into());

    let c = Compose::new(ctx.r, &ctx.dir);
    if !errors {
        let code = c.logs_attached(&args)?;
        // Ctrl-C (130) or a signal (-1) ends a followed log; that is how it is meant to end.
        return if code == 0 || (follow && matches!(code, -1 | 130)) {
            Ok(())
        } else {
            Err(CtlError::Failed(format!(
                "docker compose logs failed (exit {code})"
            )))
        };
    }
    let mut rest = vec!["logs"];
    rest.extend(args.iter().map(String::as_str));
    let out = ctx.r.run(&c.cmd(&rest))?;
    if out.code != 0 {
        return Err(CtlError::Failed(format!(
            "docker compose logs failed (exit {}): {}",
            out.code,
            out.stderr.trim()
        )));
    }
    for line in out.stdout.lines() {
        if line.contains(" ERROR ") || line.contains(" WARN ") {
            ctx.ui.raw(line);
        }
    }
    Ok(())
}

/// Run a server command in a fresh container; the result is the child's exit code.
pub fn run(ctx: &mut Ctx, args: &[String]) -> Result<i32> {
    load(ctx)?;
    let c = Compose::new(ctx.r, &ctx.dir);
    if ctx.dry_run {
        let mut rest = vec!["run", "--rm", APP];
        rest.extend(args.iter().map(String::as_str));
        plan(ctx, &[c.cmd(&rest).line()]);
        return Ok(0);
    }
    c.run_attached(args)
}

pub fn snapshot(ctx: &mut Ctx) -> Result<()> {
    let file = load(ctx)?;
    let env = read_env(&ctx.dir)?;
    let data = data_path(&env, &ctx.dir);
    let c = Compose::new(ctx.r, &ctx.dir);
    if ctx.dry_run {
        plan(
            ctx,
            &[
                format!(
                    "copy the media, pages and themes of {} to snapshots/",
                    data.display()
                ),
                c.cmd(&["stop", APP]).line(),
                "copy the database".to_string(),
                c.cmd(&["start", APP]).line(),
                "copy the configuration".to_string(),
                format!("remove snapshots beyond the newest {}", file.keep_snapshots),
            ],
        );
        return Ok(());
    }
    let need = snapshot::bytes_to_copy(ctx.r, &data)?;
    let free = snapshot::free_bytes(ctx.r, &ctx.dir)?;
    if free < need + SNAPSHOT_HEADROOM {
        return Err(CtlError::Failed(format!(
            "not enough free disk space: {} free, a snapshot needs {} plus 1.0 GiB",
            human_bytes(free),
            human_bytes(need)
        )));
    }
    let snap = snapshot::create(&c, &ctx.dir, &data, MANUAL, ctx.ui)?;
    // The last update's snapshot is what `rollback` needs: never pruned.
    let mut protect = vec![snap.name.as_str()];
    protect.extend(
        file.state
            .as_ref()
            .and_then(|s| s.last_update_snapshot.as_deref()),
    );
    let removed = snapshot::prune(ctx.r, &ctx.dir, file.keep_snapshots, &protect)?;
    if ctx.ui.mode == Mode::Json {
        let value = json!({ "name": snap.name, "bytes": snap.bytes, "removed": removed });
        ctx.ui.json(&value);
        return Ok(());
    }
    for name in &removed {
        ctx.ui.info(&format!("Removed old snapshot {name}"));
    }
    ctx.ui.outro_ok(&format!(
        "Snapshot {} ({})",
        snap.name,
        human_bytes(snap.bytes)
    ));
    Ok(())
}

pub fn snapshots(ctx: &mut Ctx, remove_aside: bool) -> Result<()> {
    load(ctx)?;
    if remove_aside {
        return remove_moved_aside(ctx);
    }
    let list = snapshot::list(&ctx.dir)?;
    if ctx.ui.mode == Mode::Json {
        let value = json!(
            list.iter()
                .map(|s| json!({
                    "name": s.name, "reason": s.reason, "bytes": s.bytes,
                }))
                .collect::<Vec<_>>()
        );
        ctx.ui.json(&value);
        return Ok(());
    }
    if list.is_empty() {
        ctx.ui.info("No snapshots yet.");
    }
    for s in &list {
        ctx.ui
            .info(&format!("{} ({})", s.name, human_bytes(s.bytes)));
    }
    Ok(())
}

/// `snapshots --remove-aside`: remove the folders a restore moved the old data into.
fn remove_moved_aside(ctx: &mut Ctx) -> Result<()> {
    let aside = snapshot::list_aside(&ctx.dir)?;
    let names: Vec<String> = aside.iter().map(|p| p.display().to_string()).collect();
    if aside.is_empty() {
        if ctx.ui.mode == Mode::Json {
            ctx.ui.json(&json!({ "removed": [] }));
        } else {
            ctx.ui.info("No data moved aside: nothing to remove.");
        }
        return Ok(());
    }
    if ctx.dry_run {
        ctx.ui.info("dry run: nothing is changed. Would remove:");
        for n in &names {
            ctx.ui.info(&format!("  {n}"));
        }
        return Ok(());
    }
    let question = format!(
        "Remove {} folder(s) of data a restore moved aside? It cannot be brought back:\n  {}",
        aside.len(),
        names.join("\n  ")
    );
    if !ctx.ui.confirm(&question, false)? {
        ctx.ui.info("Nothing removed.");
        return Ok(());
    }
    let mut removed = Vec::new();
    for (p, n) in aside.iter().zip(&names) {
        snapshot::remove_aside(ctx.r, &ctx.dir, p)?;
        removed.push(n.clone());
    }
    if ctx.ui.mode == Mode::Json {
        ctx.ui.json(&json!({ "removed": removed }));
    } else {
        ctx.ui
            .outro_ok(&format!("Removed {} folder(s)", removed.len()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testutil::deployment;
    use crate::runner::Out;
    use crate::runner::fake::FakeRunner;
    use crate::ui::{Mode, Ui};

    fn ok(stdout: &str) -> Out {
        Out {
            code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    const HEALTHY: &str =
        "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n";

    #[test]
    fn stop_without_yes_in_plain_is_usage() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        let err = stop(&mut Ctx {
            dir,
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap_err();
        assert!(matches!(err, CtlError::Usage(_)), "{err}");
        assert!(r.calls().is_empty(), "{:?}", r.calls());
    }

    #[test]
    fn stop_with_yes_stops_the_app() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        stop(&mut Ctx {
            dir: dir.clone(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        assert_eq!(
            r.calls(),
            [format!(
                "docker compose --project-directory {} stop featherpost",
                dir.display()
            )]
        );
    }

    #[test]
    fn logs_errors_with_follow_is_usage() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        let err = logs(
            &mut Ctx {
                dir,
                r: &r,
                ui: &mut ui,
                dry_run: false,
            },
            true,
            true,
            None,
            false,
        )
        .unwrap_err();
        assert!(matches!(err, CtlError::Usage(_)), "{err}");
        assert!(r.calls().is_empty());
    }

    #[test]
    fn logs_map_flags_to_compose() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        logs(
            &mut Ctx {
                dir: dir.clone(),
                r: &r,
                ui: &mut ui,
                dry_run: false,
            },
            true,
            false,
            Some("1h"),
            true,
        )
        .unwrap();
        assert_eq!(
            r.calls(),
            [format!(
                "docker compose --project-directory {} logs -f --since 1h --tail 200 caddy",
                dir.display()
            )]
        );
    }

    fn followed(code: i32) -> Result<()> {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on(
            "docker",
            Out {
                code,
                stdout: String::new(),
                stderr: String::new(),
            },
        );
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        logs(
            &mut Ctx {
                dir,
                r: &r,
                ui: &mut ui,
                dry_run: false,
            },
            true,
            false,
            None,
            false,
        )
    }

    #[test]
    fn followed_logs_end_cleanly_on_ctrl_c_or_signal() {
        followed(130).unwrap();
        followed(-1).unwrap();
        followed(0).unwrap();
        assert!(followed(1).is_err());
    }

    #[test]
    fn logs_errors_keep_only_error_and_warn_lines() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on("docker", ok("f-1 | 2026 INFO started\nf-1 | 2026 ERROR boom\nf-1 | 2026 WARN slow\nf-1 | ERRORS none\n"));
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        logs(
            &mut Ctx {
                dir,
                r: &r,
                ui: &mut ui,
                dry_run: false,
            },
            false,
            true,
            None,
            false,
        )
        .unwrap();
        assert_eq!(cap.out(), "f-1 | 2026 ERROR boom\nf-1 | 2026 WARN slow\n");
    }

    #[test]
    fn run_passes_args_and_returns_the_childs_code() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on(
            "docker",
            Out {
                code: 7,
                stdout: String::new(),
                stderr: String::new(),
            },
        );
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        let code = run(
            &mut Ctx {
                dir: dir.clone(),
                r: &r,
                ui: &mut ui,
                dry_run: false,
            },
            &["create-admin".into(), "--username".into(), "a".into()],
        )
        .unwrap();
        assert_eq!(code, 7);
        assert_eq!(
            r.calls(),
            [format!(
                "docker compose --project-directory {} run --rm featherpost create-admin --username a",
                dir.display()
            )]
        );
    }

    #[test]
    fn restart_waits_for_health() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on(
            &format!("docker compose --project-directory {} ps", dir.display()),
            ok(HEALTHY),
        );
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        restart(&mut Ctx {
            dir: dir.clone(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let calls = r.calls();
        // Recreated, not `compose restart`: a changed `.env` takes effect.
        assert!(
            calls[0].ends_with(" up -d --force-recreate featherpost"),
            "{calls:?}"
        );
        assert!(calls[1].contains(" ps "), "{calls:?}");
    }

    #[test]
    fn start_creates_the_container_when_there_is_none() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on(
            &format!("docker compose --project-directory {} ps", dir.display()),
            ok(HEALTHY),
        );
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        start(&mut Ctx {
            dir: dir.clone(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let calls = r.calls();
        // `up -d`, not `compose start`: it also works before the first start and after
        // `docker compose down`, and leaves a running container alone.
        assert!(calls[0].ends_with(" up -d featherpost"), "{calls:?}");
        assert!(calls[1].contains(" ps "), "{calls:?}");
    }

    #[test]
    fn dry_run_restart_runs_nothing() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        restart(&mut Ctx {
            dir: dir.clone(),
            r: &r,
            ui: &mut ui,
            dry_run: true,
        })
        .unwrap();
        assert!(r.calls().is_empty(), "{:?}", r.calls());
        assert!(
            cap.out().contains(&format!(
                "docker compose --project-directory {} up -d --force-recreate featherpost",
                dir.display()
            )),
            "{}",
            cap.out()
        );
    }

    fn make_snapshot(dir: &std::path::Path, name: &str) {
        let p = dir.join("snapshots").join(name);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("files.tar.gz"), "x").unwrap();
        std::fs::write(p.join("db.tar.gz"), "x").unwrap();
    }

    #[test]
    fn snapshot_command_prunes_after_create() {
        let (_t, dir) = deployment(1);
        make_snapshot(&dir, "20261201-000000-manual");
        make_snapshot(&dir, "20261202-000000-manual");
        let r = FakeRunner::new();
        r.on("docker run", ok("1024\n"));
        r.on("docker run", ok("Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/x 1 1 41943040 1% /s\n"));
        r.on("docker run", ok(""));
        r.on("docker compose", ok(""));
        let (mut ui, cap) = Ui::capture(Mode::Plain, true);
        snapshot(&mut Ctx {
            dir: dir.clone(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let calls = r.calls();
        let rm = format!(
            "docker run --rm -v {}/snapshots:/s alpine:3 rm -rf /s/20261201-000000-manual",
            dir.display()
        );
        assert!(calls.contains(&rm), "{calls:?}");
        assert!(
            !calls
                .iter()
                .any(|c| c.ends_with("rm -rf /s/20261202-000000-manual")),
            "{calls:?}"
        );
        assert!(
            cap.out().contains("20261214-114500-manual"),
            "{}",
            cap.out()
        );
    }

    #[test]
    fn snapshot_command_never_prunes_the_rollback_snapshot() {
        let (_t, dir) = deployment(1);
        make_snapshot(&dir, "20261201-000000-update");
        make_snapshot(&dir, "20261202-000000-manual");
        make_snapshot(&dir, "20261203-000000-manual");
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.state.as_mut().unwrap().last_update_snapshot = Some("20261201-000000-update".into());
        file.save(&dir).unwrap();
        let r = FakeRunner::new();
        r.on("docker run", ok("1024\n"));
        r.on("docker run", ok("Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/x 1 1 41943040 1% /s\n"));
        r.on("docker run", ok(""));
        r.on("docker compose", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        snapshot(&mut Ctx {
            dir: dir.clone(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let removed: Vec<String> = r
            .calls()
            .into_iter()
            .filter(|c| c.contains(" rm -rf "))
            .collect();
        // The new snapshot and the update's are protected; of the rest the newest one stays.
        assert_eq!(
            removed,
            [format!(
                "docker run --rm -v {}/snapshots:/s alpine:3 rm -rf /s/20261202-000000-manual",
                dir.display()
            )]
        );
    }

    #[test]
    fn snapshot_refuses_when_the_disk_is_too_full() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on("docker run", ok("1024\n"));
        r.on(
            "docker run",
            ok("Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/x 1 1 100 1% /s\n"),
        );
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = snapshot(&mut Ctx {
            dir,
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err}");
        assert!(err.to_string().contains("free"), "{err}");
    }

    #[test]
    fn snapshots_lists_newest_first() {
        let (_t, dir) = deployment(5);
        make_snapshot(&dir, "20261201-000000-manual");
        make_snapshot(&dir, "20261202-000000-before-update");
        let r = FakeRunner::new();
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        snapshots(
            &mut Ctx {
                dir,
                r: &r,
                ui: &mut ui,
                dry_run: false,
            },
            false,
        )
        .unwrap();
        let out = cap.out();
        let a = out.find("20261202-000000-before-update").unwrap();
        let b = out.find("20261201-000000-manual").unwrap();
        assert!(a < b, "{out}");
    }

    #[test]
    fn remove_aside_removes_only_the_moved_data_after_asking() {
        let (_t, dir) = deployment(5);
        make_snapshot(&dir, "20261201-000000-manual");
        std::fs::create_dir_all(dir.join("snapshots/20261202-000000-before-restore/data")).unwrap();
        let r = FakeRunner::new();
        r.on(
            "docker run",
            Out {
                code: 0,
                stdout: String::new(),
                stderr: String::new(),
            },
        );
        // Without --yes and no terminal: refused, nothing run.
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        fn ctx<'a>(
            dir: &std::path::Path,
            r: &'a FakeRunner,
            ui: &'a mut Ui,
            dry_run: bool,
        ) -> Ctx<'a> {
            Ctx {
                dir: dir.to_path_buf(),
                r,
                ui,
                dry_run,
            }
        }
        assert!(snapshots(&mut ctx(&dir, &r, &mut ui, false), true).is_err());
        assert!(r.calls().is_empty(), "{:?}", r.calls());
        // Dry run: lists, runs nothing.
        let (mut ui, cap) = Ui::capture(Mode::Plain, true);
        snapshots(&mut ctx(&dir, &r, &mut ui, true), true).unwrap();
        assert!(
            cap.out().contains("20261202-000000-before-restore"),
            "{}",
            cap.out()
        );
        assert!(r.calls().is_empty(), "{:?}", r.calls());
        // --yes: one rm of that folder, never of the snapshot.
        let (mut ui, cap) = Ui::capture(Mode::Plain, true);
        snapshots(&mut ctx(&dir, &r, &mut ui, false), true).unwrap();
        let calls = r.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(
            calls[0].contains("rm -rf /s/20261202-000000-before-restore"),
            "{calls:?}"
        );
        assert!(cap.out().contains("Removed 1 folder(s)"), "{}", cap.out());
    }
}
