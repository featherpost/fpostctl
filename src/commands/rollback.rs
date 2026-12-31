//! `rollback`: go back to the version and data of the snapshot the last update made.

use std::path::Path;

use super::restore::pretty_time;
use super::{Ctx, data_path, hosts, read_env, wait_for_hosts};
use crate::docker::{APP, Compose};
use crate::error::{CtlError, Result};
use crate::snapshot::{self, Snapshot};
use crate::state;
use crate::templates;
use crate::ui::Ui;

pub(crate) use crate::envfile::OFFICIAL_IMAGE;

/// A question to the operator; injected so tests can read and answer it.
type Confirm<'c> = dyn FnMut(&mut Ui, &str) -> Result<bool> + 'c;

pub fn run(ctx: &mut Ctx) -> Result<()> {
    restore_last(ctx, false).map(drop)
}

/// Put back the snapshot of the last update. `auto` is the rollback inside `update`: it asks
/// nothing (the snapshot is seconds old). `Ok(Some(problem))` when the app is healthy again
/// but a host does not answer `/healthz` (`blog.example does not answer: 502 (9 ms)`).
pub fn restore_last(ctx: &mut Ctx, auto: bool) -> Result<Option<String>> {
    restore_last_with(ctx, auto, &mut |ui, q| ui.confirm(q, false))
}

/// `FEATHERPOST_IMAGE` of a `.env`, when it names an image other than the official one.
pub(crate) fn custom_image(dir: &Path) -> Option<String> {
    read_env(dir)
        .ok()?
        .get("FEATHERPOST_IMAGE")
        .filter(|i| !i.is_empty() && i != OFFICIAL_IMAGE)
}

/// `2026-12-14 10:00:00 UTC` from `20261214-100000-update`.
pub(crate) fn taken_at(name: &str) -> String {
    let pretty = pretty_time(name);
    match pretty.split_once(" (") {
        Some((time, _)) => time.to_string(),
        None => pretty,
    }
}

fn restore_last_with(ctx: &mut Ctx, auto: bool, confirm: &mut Confirm) -> Result<Option<String>> {
    let file = state::require(&ctx.dir)?;
    let st = file
        .state
        .clone()
        .unwrap_or_else(|| unreachable!("require checks it"));
    let (Some(prev), Some(name)) = (st.previous_version.clone(), st.last_update_snapshot.clone())
    else {
        return Err(CtlError::Usage(
            "nothing to roll back to: no update by fpostctl has left a version and a snapshot \
             to go back to (`fpostctl restore` puts back any snapshot)"
                .into(),
        ));
    };
    let snap = snapshot::list(&ctx.dir)?
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| {
            CtlError::Failed(format!(
                "the snapshot of the last update, {name}, is not in {}; nothing was changed",
                ctx.dir.join("snapshots").display()
            ))
        })?;
    if !auto {
        let data = data_path(&read_env(&ctx.dir)?, &ctx.dir);
        let c = Compose::new(ctx.r, &ctx.dir);
        if ctx.dry_run {
            ctx.ui.info("dry run: nothing is changed. Would run:");
            for l in put_back_plan(&c, &data, &name) {
                ctx.ui.info(&format!("  {l}"));
            }
            return Ok(None);
        }
        let time = taken_at(&name);
        // After an update that did not finish, the recorded version is already the old one.
        let what = if st.version == prev {
            format!("Roll back to the data from {time} (version {prev})?")
        } else {
            format!("Roll back from {} to {prev}?", st.version)
        };
        let question = format!(
            "{what} Everything written since {time} (posts, images, settings) will be lost."
        );
        if !confirm(ctx.ui, &question)? {
            ctx.ui.info("Nothing rolled back.");
            return Ok(None);
        }
    }

    match put_back_snapshot(ctx, &snap, &prev, After::Rollback(prev.clone()))? {
        None => {
            ctx.ui.outro_ok(&format!(
                "Rolled back to {prev} (snapshot {name}): {prev} is running again"
            ));
            Ok(None)
        }
        Some(bad) => {
            ctx.ui.warn(&format!("the app is healthy again, but {bad}"));
            ctx.ui
                .outro_ok(&format!("Rolled back to {prev} (snapshot {name})"));
            Ok(Some(bad))
        }
    }
}

/// What [`put_back_snapshot`] runs, for a dry run.
pub(crate) fn put_back_plan(c: &Compose, data: &Path, name: &str) -> Vec<String> {
    vec![
        format!("put back .env, docker-compose.yml and the Caddyfile saved in snapshot {name}"),
        c.cmd(&["up", "--no-start", APP]).line(),
        c.cmd(&["stop", APP]).line(),
        format!(
            "move {} aside into snapshots/ and unpack snapshot {name}",
            data.display()
        ),
        c.cmd(&["start", APP]).line(),
        format!("wait until {APP} is healthy"),
        c.cmd(&["up", "-d"]).line(),
        "check /healthz on every host".to_string(),
        "record the version in fpostctl.toml".to_string(),
    ]
}

/// How the state changes once a snapshot is back.
pub(crate) enum After {
    /// `rollback`: the version before the last update runs again.
    Rollback(String),
    /// `restore <snapshot>`: the version the restored `.env` names runs.
    Restore,
}

/// The version a deployment's `.env` names: `FEATHERPOST_VERSION`, or `<image>:<tag>` with a
/// custom `FEATHERPOST_IMAGE` (as `update --image` records it).
pub(crate) fn env_version(dir: &Path) -> Option<String> {
    let tag = read_env(dir)
        .ok()?
        .get("FEATHERPOST_VERSION")
        .filter(|v| !v.is_empty())?;
    Some(match custom_image(dir) {
        Some(image) => format!("{image}:{tag}"),
        None => tag,
    })
}

/// Put a snapshot back, for `rollback` and `restore <snapshot>`. In order: the saved `.env`,
/// Compose file and Caddyfile (never `caddy.d/`); the app's container recreated from them,
/// stopped, so the image of the moment never starts on the restored data; the data swapped
/// and the app started and waited for; `docker compose up -d` for the other services; the
/// hosts' `/healthz`; then the state. `label` names what comes back in messages (`0.4.2`).
/// `Ok(Some(problem))` when the app is healthy but a host does not answer.
pub(crate) fn put_back_snapshot(
    ctx: &mut Ctx,
    snap: &Snapshot,
    label: &str,
    after: After,
) -> Result<Option<String>> {
    let what = match after {
        After::Rollback(_) => "rollback",
        After::Restore => "restore",
    };
    let data = data_path(&read_env(&ctx.dir)?, &ctx.dir);
    let c = Compose::new(ctx.r, &ctx.dir);
    let step = ctx
        .ui
        .step_start(&format!("Recreating the app container for {label}"));
    let recreated = snapshot::put_back_config(&snap.path.join("config"), &ctx.dir, Path::new(""))
        .and_then(|()| {
            let out = ctx.r.run(&c.cmd(&["up", "--no-start", APP]))?;
            if out.code == 0 {
                Ok(())
            } else {
                Err(CtlError::Failed(format!(
                    "docker compose up --no-start failed (exit {}): {}",
                    out.code,
                    out.stderr.trim()
                )))
            }
        });
    if let Err(err) = recreated {
        ctx.ui.step_fail(step, "");
        return Err(CtlError::Failed(format!(
            "{what} failed while recreating the app container: {err}. The data was not \
             touched; the configuration of {label} is back in {}; the app may be stopped. \
             The snapshot is in {}.",
            ctx.dir.display(),
            snap.path.display()
        )));
    }
    ctx.ui.step_ok(step, "");

    if let Err(err) = snapshot::restore(&c, &ctx.dir, &data, snap, ctx.ui) {
        return Err(match err {
            // Its text already says so.
            CtlError::AppStopped(_) => err,
            _ => {
                let recreated = t!(
                    en: " The app container was recreated and may be stopped.",
                    vi: " Container của app đã được tạo lại và có thể đang dừng."
                );
                CtlError::Failed(format!("{err}{recreated}"))
            }
        });
    }

    // Bring the other services (the proxy) in line with the restored configuration.
    if let Err(err) = c.up() {
        ctx.ui.warn(&format!(
            "the app runs {label}, but `docker compose up -d` failed: {err}"
        ));
    }
    let mut file = state::require(&ctx.dir)?;
    let env = read_env(&ctx.dir)?;
    let bad = wait_for_hosts(ctx.r, ctx.ui, &hosts(&env, file.mode), file.proxy).err();

    let mut st = file
        .state
        .clone()
        .unwrap_or_else(|| unreachable!("require checks it"));
    st.version = match after {
        After::Rollback(prev) => prev,
        After::Restore => env_version(&ctx.dir).unwrap_or(st.version),
    };
    st.previous_version = None;
    st.pending_version = None;
    st.image = custom_image(&ctx.dir);
    file.state = Some(st);
    // The Compose file came back from the snapshot: its published addresses and shared
    // network are now the deployment's, or the next update would write today's back.
    if let Ok(compose) = std::fs::read_to_string(ctx.dir.join("docker-compose.yml")) {
        file.publish = templates::published_in(&compose);
        file.network = templates::network_in(&compose);
    }
    file.save(&ctx.dir)?;
    Ok(bad)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testutil::{Rig, deployment};
    use crate::i18n::Lang;
    use crate::runner::Out;
    use crate::state::CtlFile;
    use crate::ui::Mode;
    use std::path::Path;

    const NAME: &str = "20261214-100000-update";
    const HEALTHY: &str =
        "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n";
    /// Odd bytes on purpose: CRLF, trailing spaces, no final newline.
    const SAVED_ENV: &[u8] = b"PUBLIC_HOST=blog.example\r\nSESSION_SECRET=old  \n# end";
    const SAVED_COMPOSE: &[u8] = b"services:\n  featherpost:\n    image: old\n";

    fn ok(stdout: &str) -> Out {
        Out {
            code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    fn set_state(dir: &Path, version: &str, prev: Option<&str>, snap: Option<&str>) {
        let mut file = CtlFile::load(dir).unwrap().unwrap();
        let st = file.state.as_mut().unwrap();
        st.version = version.into();
        st.previous_version = prev.map(str::to_string);
        st.last_update_snapshot = snap.map(str::to_string);
        file.save(dir).unwrap();
    }

    fn make_snapshot(dir: &Path) {
        let p = dir.join("snapshots").join(NAME);
        std::fs::create_dir_all(p.join("config")).unwrap();
        std::fs::write(p.join("files.tar.gz"), "x").unwrap();
        std::fs::write(p.join("db.tar.gz"), "x").unwrap();
        std::fs::write(p.join("config/.env"), SAVED_ENV).unwrap();
        std::fs::write(p.join("config/docker-compose.yml"), SAVED_COMPOSE).unwrap();
        std::fs::create_dir_all(p.join("config/caddy.d")).unwrap();
        std::fs::write(p.join("config/caddy.d/custom.caddy"), "# old\n").unwrap();
        std::fs::create_dir_all(dir.join("caddy.d")).unwrap();
        std::fs::write(dir.join("caddy.d/custom.caddy"), "# mine\n").unwrap();
    }

    fn rig(dir: &Path) -> Rig {
        rig_with(dir, 200)
    }

    /// The host of the saved `.env` answers `/healthz` with `status`.
    fn rig_with(dir: &Path, status: u16) -> Rig {
        let rig = Rig::new(dir);
        rig.on(" ps --all --format json featherpost", ok(HEALTHY));
        rig.fake.on("docker", ok(""));
        rig.fake.on_http(
            "https://blog.example",
            Ok(crate::runner::HttpResp {
                status,
                body: String::new(),
                millis: 9,
            }),
        );
        rig
    }

    fn go(
        dir: &Path,
        r: &Rig,
        ui: &mut Ui,
        auto: bool,
        confirm: &mut Confirm,
    ) -> Result<Option<String>> {
        let mut ctx = Ctx {
            dir: dir.to_path_buf(),
            r,
            ui,
            dry_run: false,
        };
        restore_last_with(&mut ctx, auto, confirm)
    }

    fn never(_: &mut Ui, q: &str) -> Result<bool> {
        panic!("asked `{q}`")
    }

    #[test]
    fn rollback_without_previous_is_usage() {
        // The test deployment has a previous version but no update snapshot.
        let (_t, dir) = deployment(5);
        for (prev, snap) in [(Some("0.4.1"), None), (None, Some(NAME)), (None, None)] {
            set_state(&dir, "0.4.2", prev, snap);
            make_snapshot(&dir);
            let r = rig(&dir);
            let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
            let err = go(&dir, &r, &mut ui, false, &mut never).unwrap_err();
            assert!(matches!(err, CtlError::Usage(_)), "{err}");
            assert!(err.to_string().contains("nothing to roll back"), "{err}");
            assert!(r.events().is_empty(), "{:?}", r.events());
        }
    }

    #[test]
    fn missing_snapshot_fails_and_changes_nothing() {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        let r = rig(&dir);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = go(&dir, &r, &mut ui, false, &mut never).unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err}");
        assert!(err.to_string().contains(NAME), "{err}");
        assert!(r.events().is_empty(), "{:?}", r.events());
    }

    #[test]
    fn rollback_restores_config_byte_for_byte() {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        std::fs::write(dir.join("docker-compose.yml"), "services: {new: 1}\n").unwrap();

        // Declined: nothing runs.
        let r = rig(&dir);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        go(&dir, &r, &mut ui, false, &mut |_, _| Ok(false)).unwrap();
        assert!(r.events().is_empty(), "{:?}", r.events());

        let r = rig(&dir);
        let (mut ui, cap) = Ui::capture(Mode::Plain, true);
        let mut question = String::new();
        go(&dir, &r, &mut ui, false, &mut |_, q| {
            question = q.to_string();
            Ok(true)
        })
        .unwrap();
        assert!(
            question.contains(
                "Everything written since 2026-12-14 10:00:00 UTC (posts, images, settings) will be lost."
            ),
            "{question}"
        );
        assert_eq!(std::fs::read(dir.join(".env")).unwrap(), SAVED_ENV);
        assert_eq!(
            std::fs::read(dir.join("docker-compose.yml")).unwrap(),
            SAVED_COMPOSE
        );
        // The owner's caddy.d/ is never put back.
        assert_eq!(
            std::fs::read_to_string(dir.join("caddy.d/custom.caddy")).unwrap(),
            "# mine\n"
        );
        let labels = r.labels();
        assert_eq!(
            labels,
            [
                "write",
                "recreate",
                "stop",
                "move aside",
                "unpack",
                "start",
                "health",
                "up",
                "host"
            ],
            "{labels:?}"
        );
        let st = CtlFile::load(&dir).unwrap().unwrap().state.unwrap();
        assert_eq!(st.version, "0.4.2");
        assert_eq!(st.previous_version, None);
        assert!(cap.out().contains("Rolled back to 0.4.2"), "{}", cap.out());
        assert!(
            cap.out().contains("0.4.2 is running again"),
            "{}",
            cap.out()
        );
        assert_eq!(st.pending_version, None);

        // Nothing left to roll back to.
        let r = rig(&dir);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = go(&dir, &r, &mut ui, false, &mut never).unwrap_err();
        assert!(matches!(err, CtlError::Usage(_)), "{err}");
    }

    #[test]
    fn automatic_rollback_asks_nothing() {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        let r = rig(&dir);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        go(&dir, &r, &mut ui, true, &mut never).unwrap();
        assert_eq!(std::fs::read(dir.join(".env")).unwrap(), SAVED_ENV);
    }

    #[test]
    fn dry_run_changes_nothing() {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        let before = std::fs::read(dir.join(".env")).unwrap();
        let r = rig(&dir);
        let (mut ui, cap) = Ui::capture(Mode::Plain, true);
        let mut ctx = Ctx {
            dir: dir.clone(),
            r: &r,
            ui: &mut ui,
            dry_run: true,
        };
        restore_last_with(&mut ctx, false, &mut never).unwrap();
        assert!(r.events().is_empty(), "{:?}", r.events());
        assert_eq!(std::fs::read(dir.join(".env")).unwrap(), before);
        assert!(cap.out().contains("dry run"), "{}", cap.out());
        assert!(cap.out().contains(NAME), "{}", cap.out());
    }

    #[test]
    fn rollback_after_interrupted_update_names_the_data_not_two_versions() {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.2", Some("0.4.2"), Some(NAME));
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.state.as_mut().unwrap().pending_version = Some("0.4.3".into());
        file.save(&dir).unwrap();
        make_snapshot(&dir);
        let r = rig(&dir);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let mut question = String::new();
        go(&dir, &r, &mut ui, false, &mut |_, q| {
            question = q.to_string();
            Ok(true)
        })
        .unwrap();
        assert!(
            question
                .starts_with("Roll back to the data from 2026-12-14 10:00:00 UTC (version 0.4.2)?"),
            "{question}"
        );
        assert!(question.contains("will be lost."), "{question}");
        let st = CtlFile::load(&dir).unwrap().unwrap().state.unwrap();
        assert_eq!(st.version, "0.4.2");
        assert_eq!(st.previous_version, None);
        assert_eq!(st.pending_version, None);
    }

    #[test]
    fn recreate_failure_leaves_the_data_untouched() {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        let r = rig(&dir);
        r.on(
            " up --no-start featherpost",
            Out {
                code: 1,
                stdout: String::new(),
                stderr: "pull access denied".into(),
            },
        );
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = go(&dir, &r, &mut ui, false, &mut |_, _| Ok(true)).unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err}");
        let msg = err.to_string();
        assert!(msg.contains("recreating the app container"), "{msg}");
        assert!(msg.contains("pull access denied"), "{msg}");
        assert!(msg.contains("data was not touched"), "{msg}");
        let labels = r.labels();
        assert!(!labels.contains(&"stop"), "{labels:?}");
        assert!(!labels.contains(&"move aside"), "{labels:?}");
        let st = CtlFile::load(&dir).unwrap().unwrap().state.unwrap();
        assert_eq!(st.version, "0.4.3");
    }

    #[test]
    fn failed_restore_says_the_container_was_recreated() {
        const RECREATED: &str = "The app container was recreated and may be stopped.";
        let unhealthy =
            "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"unhealthy\"}\n";
        // The restore fails after starting the app: say the container may be stopped.
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        let r = rig(&dir);
        r.replace(" ps --all --format json featherpost", ok(unhealthy));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = go(&dir, &r, &mut ui, false, &mut |_, _| Ok(true)).unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err}");
        assert!(err.to_string().ends_with(RECREATED), "{err}");

        // The restore already says the app is left stopped: not said twice.
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        let r = rig(&dir);
        r.on(
            "tar -xzpf",
            Out {
                code: 1,
                stdout: String::new(),
                stderr: "disk full".into(),
            },
        );
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = go(&dir, &r, &mut ui, false, &mut |_, _| Ok(true)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("left stopped"), "{msg}");
        assert!(!msg.contains(RECREATED), "{msg}");
    }

    #[test]
    fn a_stopped_app_is_said_once_in_either_language() {
        for (lang, recreated) in [
            (Lang::En, "may be stopped."),
            (Lang::Vi, "có thể đang dừng"),
        ] {
            crate::i18n::set(lang);
            let (_t, dir) = deployment(5);
            set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
            make_snapshot(&dir);
            let r = rig(&dir);
            r.on(
                "tar -xzpf",
                Out {
                    code: 1,
                    stdout: String::new(),
                    stderr: "disk full".into(),
                },
            );
            let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
            let err = go(&dir, &r, &mut ui, false, &mut |_, _| Ok(true)).unwrap_err();
            assert!(matches!(err, CtlError::AppStopped(_)), "{err:?}");
            let msg = err.to_string();
            assert!(msg.ends_with("The app is left stopped."), "{msg}");
            assert!(!msg.contains(recreated), "{msg}");
        }
    }

    #[test]
    fn the_recreated_container_is_said_in_vietnamese() {
        crate::i18n::set(Lang::Vi);
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        let r = rig(&dir);
        r.replace(
            " ps --all --format json featherpost",
            ok("{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"unhealthy\"}\n"),
        );
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = go(&dir, &r, &mut ui, false, &mut |_, _| Ok(true)).unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err:?}");
        let msg = err.to_string();
        assert!(
            msg.ends_with(" Container của app đã được tạo lại và có thể đang dừng."),
            "{msg}"
        );
    }

    #[test]
    fn hosts_failing_after_rollback_are_a_warning() {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        let r = rig_with(&dir, 502);
        let (mut ui, cap) = Ui::capture(Mode::Plain, true);
        go(&dir, &r, &mut ui, false, &mut |_, _| Ok(true)).unwrap();
        let out = cap.out();
        assert!(
            out.contains(
                "warning: the app is healthy again, but blog.example does not answer: 502"
            ),
            "{out}"
        );
        assert!(!out.contains("is running again"), "{out}");
        let st = CtlFile::load(&dir).unwrap().unwrap().state.unwrap();
        assert_eq!(st.version, "0.4.2");
    }
}
