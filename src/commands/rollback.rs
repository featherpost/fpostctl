//! `rollback`: go back to the version and data of the snapshot the last update made.

use std::path::Path;

use super::restore::pretty_time;
use super::{Ctx, data_path, hosts, read_env, refuse_unreadable_env, wait_for_hosts};
use crate::docker::{APP, Compose};
use crate::error::{CtlError, Result};
use crate::shown;
use crate::snapshot::{self, Fallback, PutBack, Snapshot};
use crate::state;
use crate::templates;
use crate::types::DeployMode;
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

/// A sentence for the question before a snapshot is put back, when today's addresses, which
/// stay, differ from the saved ones; else nothing.
pub(crate) fn addresses_stay(ctx: &Ctx, snap: &Snapshot, mode: DeployMode) -> Result<String> {
    if !snapshot::keeps_addresses(&snap.path.join("config"), &ctx.dir, mode)? {
        return Ok(String::new());
    }
    Ok(t!(
        en: " The blog's addresses stay as they are today.",
        vi: " Các tên miền của blog vẫn giữ như hiện nay."
    ))
}

fn restore_last_with(ctx: &mut Ctx, auto: bool, confirm: &mut Confirm) -> Result<Option<String>> {
    let file = state::require(&ctx.dir)?;
    refuse_unreadable_env(&ctx.dir)?;
    state::refuse_unfinished_change(&ctx.dir)?;
    let st = file
        .state
        .clone()
        .unwrap_or_else(|| unreachable!("require checks it"));
    let (Some(prev), Some(name)) = (st.previous_version.clone(), st.last_update_snapshot.clone())
    else {
        return Err(CtlError::Usage(t!(
            en: "nothing to roll back to: no update by fpostctl has left a version and a snapshot \
                 to go back to (`{restore}` puts back any snapshot)",
            vi: "không có bản nào để quay lại: chưa có lần cập nhật nào bằng fpostctl để lại phiên \
                 bản cũ và bản sao lưu (`{restore}` khôi phục được bất kỳ bản sao lưu nào)",
            restore = shown::command("restore")
        )));
    };
    let snap = snapshot::list(&ctx.dir)?
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| {
            CtlError::Failed(t!(
                en: "the snapshot of the last update, {name}, is not in {}; nothing was changed",
                vi: "bản sao lưu của lần cập nhật gần nhất, {name}, không có trong {}; chưa có gì thay đổi",
                ctx.dir.join("snapshots").display()
            ))
        })?;
    if !auto {
        let data = data_path(&read_env(&ctx.dir)?, &ctx.dir);
        let c = Compose::new(ctx.r, &ctx.dir);
        if ctx.dry_run {
            ctx.ui.info(&t!(
                en: "dry run: nothing is changed. Would run:",
                vi: "chạy thử: không có gì thay đổi. Khi chạy thật sẽ làm:"
            ));
            for l in put_back_plan(&c, &data, &snap, &ctx.dir, file.mode)? {
                ctx.ui.info(&format!("  {l}"));
            }
            return Ok(None);
        }
        let time = taken_at(&name);
        // After an update that did not finish, the recorded version is already the old one.
        let what = if st.version == prev {
            t!(
                en: "Roll back to the data from {time} (version {prev})?",
                vi: "Quay lại dữ liệu lúc {time} (bản {prev})?"
            )
        } else {
            t!(
                en: "Roll back from {} to {prev}?",
                vi: "Quay từ bản {} về lại bản {prev}?",
                st.version
            )
        };
        let question = t!(
            en: "{what} Everything written since {time} (posts, images, settings) will be lost.",
            vi: "{what} Mọi thứ thêm hoặc sửa từ {time} đến nay (bài viết, ảnh, cài đặt) sẽ mất."
        );
        let question = question + &addresses_stay(ctx, &snap, file.mode)?;
        if !confirm(ctx.ui, &question)? {
            ctx.ui.info(&t!(
                en: "Nothing rolled back.",
                vi: "Chưa quay lại bản trước."
            ));
            return Ok(None);
        }
    }

    let fallback = if auto {
        Fallback::Saved
    } else {
        Fallback::Current
    };
    let after = After::Rollback(prev.clone());
    match put_back_snapshot(ctx, &snap, &prev, after, fallback)? {
        None => {
            ctx.ui.outro_ok(&t!(
                en: "Rolled back to {prev} (snapshot {name}): {prev} is running again",
                vi: "Đã quay lại {prev} (bản sao lưu {name}): {prev} đã chạy trở lại"
            ));
            Ok(None)
        }
        Some(bad) => {
            ctx.ui.warn(&t!(
                en: "the app is healthy again, but {bad}",
                vi: "app đã chạy tốt trở lại, nhưng {bad}"
            ));
            ctx.ui.outro_ok(&t!(
                en: "Rolled back to {prev} (snapshot {name})",
                vi: "Đã quay lại {prev} (bản sao lưu {name})"
            ));
            Ok(Some(bad))
        }
    }
}

/// What [`put_back_snapshot`] runs, for a dry run.
pub(crate) fn put_back_plan(
    c: &Compose,
    data: &Path,
    snap: &Snapshot,
    dir: &Path,
    mode: DeployMode,
) -> Result<Vec<String>> {
    let name = &snap.name;
    let mut plan = vec![t!(
        en: "put back .env, docker-compose.yml and the Caddyfile saved in snapshot {name}",
        vi: "đưa lại .env, docker-compose.yml và Caddyfile lưu trong bản sao lưu {name}"
    )];
    if snapshot::keeps_addresses(&snap.path.join("config"), dir, mode)? {
        plan.push(t!(
            en: "keep the current addresses: the older ones in the snapshot are not brought back",
            vi: "giữ các tên miền hiện tại: tên miền cũ trong bản sao lưu không được đưa trở lại"
        ));
    }
    plan.extend([
        c.cmd(&["up", "--no-start", APP]).line(),
        c.cmd(&["stop", APP]).line(),
        t!(
            en: "move {} aside into snapshots/ and unpack snapshot {name}",
            vi: "cất riêng {} vào snapshots/ rồi giải nén bản sao lưu {name}",
            data.display()
        ),
        c.cmd(&["start", APP]).line(),
        t!(en: "wait until {APP} is healthy", vi: "chờ {APP} chạy tốt"),
        c.cmd(&["up", "-d"]).line(),
        t!(
            en: "check /healthz on every host",
            vi: "kiểm tra /healthz trên mọi tên miền"
        ),
        t!(
            en: "record the version in fpostctl.toml",
            vi: "ghi phiên bản vào fpostctl.toml"
        ),
    ]);
    Ok(plan)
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

/// A new, stopped container of the app from the files in the deployment folder.
fn recreate(ctx: &Ctx, c: &Compose) -> Result<()> {
    let out = ctx.r.run(&c.cmd(&["up", "--no-start", APP]))?;
    if out.code == 0 {
        return Ok(());
    }
    Err(CtlError::Failed(t!(
        en: "docker compose up --no-start failed (exit {}): {}",
        vi: "lệnh docker compose up --no-start bị lỗi (mã thoát {}): {}",
        out.code,
        out.stderr.trim()
    )))
}

/// Put a snapshot back, for `rollback` and `restore <snapshot>`. In order: the saved `.env`,
/// Compose file and Caddyfile (never `caddy.d/`), with today's addresses; the app's container
/// recreated from them, stopped, so the image of the moment never starts on the restored data; the data swapped
/// and the app started and waited for; `docker compose up -d` for the other services; the
/// hosts' `/healthz`; then the state. `label` names what comes back in messages (`0.4.2`).
/// `fallback` is for a saved Caddyfile that cannot take today's redirects.
/// `Ok(Some(problem))` when the app is healthy but a host does not answer.
pub(crate) fn put_back_snapshot(
    ctx: &mut Ctx,
    snap: &Snapshot,
    label: &str,
    after: After,
    fallback: Fallback,
) -> Result<Option<String>> {
    let file = state::require(&ctx.dir)?;
    let data = data_path(&read_env(&ctx.dir)?, &ctx.dir);
    let c = Compose::new(ctx.r, &ctx.dir);
    let step = ctx.ui.step_start(&t!(
        en: "Recreating the app container for {label}",
        vi: "Đang tạo lại container của app cho {label}"
    ));
    let put_back =
        snapshot::put_back_config_here(&snap.path.join("config"), &ctx.dir, &file, fallback);
    let (done, recreated) = match put_back {
        Ok(done) => (done, recreate(ctx, &c)),
        Err(err) => (PutBack::default(), Err(err)),
    };
    if let Err(err) = recreated {
        ctx.ui.step_fail(step, "");
        done.tell(ctx.ui);
        let failed = match after {
            After::Rollback(_) => t!(
                en: "rollback failed while recreating the app container",
                vi: "quay lại bản trước không thành công khi tạo lại container của app"
            ),
            After::Restore => t!(
                en: "restore failed while recreating the app container",
                vi: "khôi phục không thành công khi tạo lại container của app"
            ),
        };
        return Err(CtlError::Failed(t!(
            en: "{failed}: {err}. The data was not \
                 touched; the configuration of {label} is back in {}; the app may be stopped. \
                 The snapshot is in {}.",
            vi: "{failed}: {err}. Dữ liệu không bị đụng tới; cấu hình của {label} đã được đưa lại \
                 vào {}; app có thể đang dừng. Bản sao lưu nằm trong {}.",
            ctx.dir.display(),
            snap.path.display()
        )));
    }
    ctx.ui.step_ok(step, "");
    done.tell(ctx.ui);

    if let Err(err) = snapshot::restore(&c, &ctx.dir, &data, snap, ctx.ui) {
        return Err(match err {
            // Its text already says so.
            CtlError::AppStopped(_) => err,
            _ => {
                let said = err.to_string();
                // Some of these errors are sentences with a final dot, some are not.
                let dot = if said.ends_with('.') { "" } else { "." };
                CtlError::Failed(t!(
                    en: "{said}{dot} The app container was recreated and may be stopped.",
                    vi: "{said}{dot} Container của app đã được tạo lại và có thể đang dừng."
                ))
            }
        });
    }

    // Bring the other services (the proxy) in line with the restored configuration.
    if let Err(err) = c.up() {
        ctx.ui.warn(&t!(
            en: "the app runs {label}, but `docker compose up -d` failed: {err}",
            vi: "app đang chạy {label}, nhưng `docker compose up -d` không thành công: {err}"
        ));
    }
    let mut file = state::require(&ctx.dir)?;
    let env = read_env(&ctx.dir)?;
    let bad = match wait_for_hosts(ctx.r, ctx.ui, &hosts(&env, file.mode), file.proxy) {
        Ok(answered) => {
            answered.tell(ctx.ui);
            None
        }
        Err(bad) => Some(bad),
    };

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
    use crate::address::{Addresses, OldAddress, OldRole, with_redirects};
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
    const SAVED_ENV: &[u8] = b"PUBLIC_HOST=blog.example\r\nADMIN_HOST=admin.example  \n\
        PAGES_HOST='pages.example'\nSESSION_SECRET=old  \n# end";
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

    /// The blog's host answers `/healthz` with `status`, the other hosts with 200.
    fn rig_with(dir: &Path, status: u16) -> Rig {
        let rig = Rig::new(dir);
        rig.on(" ps --all --format json featherpost", ok(HEALTHY));
        rig.fake.on("docker", ok(""));
        for (host, status) in [
            ("blog.example", status),
            ("admin.example", 200),
            ("pages.example", 200),
        ] {
            rig.fake.on_http(
                &format!("https://{host}/"),
                Ok(crate::runner::HttpResp {
                    status,
                    body: String::new(),
                    millis: 9,
                }),
            );
        }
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
    fn the_question_says_that_todays_addresses_stay_when_they_differ() {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        let ask = || {
            let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
            let mut question = String::new();
            go(&dir, &rig(&dir), &mut ui, false, &mut |_, q| {
                question = q.to_string();
                Ok(false)
            })
            .unwrap();
            question
        };
        assert!(!ask().contains("addresses"), "{}", ask());
        let env = std::fs::read_to_string(dir.join(".env")).unwrap();
        std::fs::write(
            dir.join(".env"),
            env.replace("=blog.example", "=new.example"),
        )
        .unwrap();
        let want = "The blog's addresses stay as they are today.";
        assert!(ask().contains(want), "{}", ask());
        crate::i18n::set(crate::i18n::Lang::Vi);
        let want = "Các tên miền của blog vẫn giữ như hiện nay.";
        assert!(ask().contains(want), "{}", ask());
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
    fn a_typo_for_caddy_does_not_stop_a_rollback() {
        let (_t, dir) = deployment(5);
        let fail = Out {
            code: 1,
            stdout: String::new(),
            stderr: crate::commands::testutil::CADDY_TYPO.into(),
        };
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        let r = rig(&dir);
        r.on("caddy validate", fail);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        go(&dir, &r, &mut ui, false, &mut |_, _| Ok(true)).unwrap();
        assert!(!r.events().iter().any(|e| e.contains("caddy validate")));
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
        for (lang, stopped, recreated) in [
            (Lang::En, "The app is left stopped.", "may be stopped."),
            (
                Lang::Vi,
                "App đang dừng và chưa được bật lại.",
                "có thể đang dừng",
            ),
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
            assert!(msg.ends_with(stopped), "{msg}");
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
    fn a_reason_without_a_final_dot_gets_one() {
        for (lang, want) in [
            (
                Lang::En,
                "docker compose stop featherpost failed (exit 1): cannot stop container. The app \
                 container was recreated and may be stopped.",
            ),
            (
                Lang::Vi,
                "lệnh docker compose stop featherpost bị lỗi (mã thoát 1): cannot stop container. \
                 Container của app đã được tạo lại và có thể đang dừng.",
            ),
        ] {
            crate::i18n::set(lang);
            reason_without_a_dot(want);
        }
    }

    fn reason_without_a_dot(want: &str) {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        let r = rig(&dir);
        r.on(
            " stop featherpost",
            Out {
                code: 1,
                stdout: String::new(),
                stderr: "cannot stop container".into(),
            },
        );
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = go(&dir, &r, &mut ui, false, &mut |_, _| Ok(true)).unwrap_err();
        assert_eq!(err.to_string(), want);
    }

    #[test]
    fn rollback_question_says_what_is_lost_in_vietnamese() {
        crate::i18n::set(Lang::Vi);
        for (version, what) in [
            ("0.4.3", "Quay từ bản 0.4.3 về lại bản 0.4.2?"),
            (
                "0.4.2",
                "Quay lại dữ liệu lúc 2026-12-14 10:00:00 UTC (bản 0.4.2)?",
            ),
        ] {
            let (_t, dir) = deployment(5);
            set_state(&dir, version, Some("0.4.2"), Some(NAME));
            make_snapshot(&dir);
            let r = rig(&dir);
            let (mut ui, cap) = Ui::capture(Mode::Plain, true);
            let mut question = String::new();
            go(&dir, &r, &mut ui, false, &mut |_, q| {
                question = q.to_string();
                Ok(false)
            })
            .unwrap();
            assert_eq!(
                question,
                format!(
                    "{what} Mọi thứ thêm hoặc sửa từ 2026-12-14 10:00:00 UTC đến nay (bài viết, \
                     ảnh, cài đặt) sẽ mất."
                )
            );
            assert!(cap.out().contains("Chưa quay lại bản trước."));
            assert!(r.events().is_empty(), "{:?}", r.events());
        }
    }

    #[test]
    fn a_failed_recreation_says_in_vietnamese_that_the_data_is_untouched() {
        crate::i18n::set(Lang::Vi);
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
        assert_eq!(
            err.to_string(),
            format!(
                "quay lại bản trước không thành công khi tạo lại container của app: lệnh docker \
                 compose up --no-start bị lỗi (mã thoát 1): pull access denied. Dữ liệu không bị \
                 đụng tới; cấu hình của 0.4.2 đã được đưa lại vào {}; app có thể đang dừng. Bản \
                 sao lưu nằm trong {}.",
                dir.display(),
                dir.join("snapshots").join(NAME).display()
            )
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

    fn old(host: &str, role: OldRole) -> OldAddress {
        OldAddress {
            host: host.into(),
            role,
        }
    }

    /// Records `old` in `fpostctl.toml`.
    fn set_old(dir: &Path, old: &[OldAddress]) {
        let mut file = CtlFile::load(dir).unwrap().unwrap();
        file.old_addresses = old.to_vec();
        file.save(dir).unwrap();
    }

    /// Rolls back to [`NAME`]; what was printed.
    fn roll_back(dir: &Path, r: &Rig) -> String {
        let (mut ui, cap) = Ui::capture(Mode::Plain, true);
        go(dir, r, &mut ui, false, &mut |_, _| Ok(true)).unwrap();
        cap.out()
    }

    const KEPT: &str = "The blog keeps its current addresses";

    #[test]
    fn a_snapshot_from_before_change_host_keeps_todays_address() {
        for (lang, kept) in [
            (Lang::En, KEPT),
            (Lang::Vi, "Blog giữ các tên miền hiện tại"),
        ] {
            crate::i18n::set(lang);
            let (_t, dir) = deployment(5);
            set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
            set_old(&dir, &[old("blog.example", OldRole::Single)]);
            make_snapshot(&dir);
            let cfg = dir.join("snapshots").join(NAME).join("config");
            std::fs::write(
                cfg.join(".env"),
                "DEPLOY_MODE=single\nPUBLIC_HOST=one.example\nADMIN_HOST=\n\
                 PORTFOLIO_HOST=me.example\nCADDYFILE=./Caddyfile.single\nSESSION_SECRET=old\n",
            )
            .unwrap();
            std::fs::write(cfg.join("Caddyfile.single"), "one\n").unwrap();
            let data = format!("DATA_PATH={}/data\n", dir.display());
            std::fs::write(
                dir.join(".env"),
                format!(
                    "{data}DEPLOY_MODE=split\nPUBLIC_HOST=blog.example\nADMIN_HOST=admin.example\n\
                 PAGES_HOST=pages.example\nCADDYFILE=./Caddyfile.split\nSESSION_SECRET=new\n"
                ),
            )
            .unwrap();
            std::fs::write(dir.join("Caddyfile.split"), "three\n").unwrap();
            let r = rig(&dir);
            let out = roll_back(&dir, &r);
            // The portfolio has no domain today, so the snapshot's is gone.
            assert_eq!(
                std::fs::read_to_string(dir.join(".env")).unwrap(),
                "DEPLOY_MODE=split\nPUBLIC_HOST=blog.example\nADMIN_HOST=admin.example\n\
                 CADDYFILE=./Caddyfile.split\nSESSION_SECRET=old\nPAGES_HOST=pages.example\n"
            );
            assert_eq!(
                std::fs::read_to_string(dir.join("Caddyfile.split")).unwrap(),
                "three\n"
            );
            assert_eq!(out.matches(kept).count(), 1, "{out}");
            let events = r.events();
            assert!(
                !events.iter().any(|e| e.starts_with("GET https://raw.")),
                "{events:?}"
            );
            // One write: the old address is never in place, not even for a moment.
            assert_eq!(events.iter().filter(|e| *e == "write").count(), 1);
        }
    }

    #[test]
    fn a_restored_caddyfile_gets_todays_redirects() {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        // The portfolio has taken one of the old names.
        set_old(
            &dir,
            &[
                old("was.example", OldRole::Blog),
                old("me.example", OldRole::Admin),
            ],
        );
        make_snapshot(&dir);
        let env = dir.join(".env");
        let mut today = std::fs::read_to_string(&env).unwrap();
        today.push_str("PORTFOLIO_HOST=Me.example\n");
        std::fs::write(&env, today).unwrap();
        let clean = "# saved\n{$PUBLIC_HOST} {\n}\n";
        let now = Addresses::from_env(&read_env(&dir).unwrap(), DeployMode::Split);
        let saved = with_redirects(clean, &now, &[old("older.example", OldRole::Blog)]).unwrap();
        let cfg = dir.join("snapshots").join(NAME).join("config");
        std::fs::write(cfg.join("Caddyfile.split"), saved).unwrap();
        std::fs::write(dir.join("Caddyfile.split"), "today\n").unwrap();
        roll_back(&dir, &rig(&dir));
        assert_eq!(
            std::fs::read_to_string(dir.join("Caddyfile.split")).unwrap(),
            with_redirects(clean, &now, &[old("was.example", OldRole::Blog)]).unwrap()
        );
    }

    #[test]
    fn the_same_address_restores_env_byte_for_byte() {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        make_snapshot(&dir);
        // An empty value and the default Caddyfile are what a missing key means.
        let env = dir.join(".env");
        let mut today = std::fs::read_to_string(&env).unwrap();
        today.push_str("PORTFOLIO_HOST=\nCADDYFILE=./Caddyfile.split\n");
        std::fs::write(&env, today).unwrap();
        let out = roll_back(&dir, &rig(&dir));
        assert_eq!(std::fs::read(&env).unwrap(), SAVED_ENV);
        assert!(!out.contains(KEPT), "{out}");
    }

    #[test]
    fn a_caddyfile_that_cannot_take_the_redirects_does_not_stop_the_rollback() {
        for (lang, said) in [
            (Lang::En, "warning: the snapshot's Caddyfile.split"),
            (
                Lang::Vi,
                "cảnh báo: không thêm được phần chuyển hướng từ tên miền cũ vào Caddyfile.split",
            ),
        ] {
            crate::i18n::set(lang);
            let (_t, dir) = deployment(5);
            set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
            // The blog's name served everything once: that needs its block, which is not there.
            set_old(&dir, &[old("blog.example", OldRole::Single)]);
            make_snapshot(&dir);
            let cfg = dir.join("snapshots").join(NAME).join("config");
            std::fs::write(cfg.join("Caddyfile.split"), "edited\n").unwrap();
            let caddyfile = dir.join("Caddyfile.split");
            std::fs::write(&caddyfile, "today\n").unwrap();
            let out = roll_back(&dir, &rig(&dir));
            assert_eq!(std::fs::read_to_string(&caddyfile).unwrap(), "today\n");
            assert_eq!(std::fs::read(dir.join(".env")).unwrap(), SAVED_ENV);
            assert!(out.contains(said), "{out}");
            let st = CtlFile::load(&dir).unwrap().unwrap().state.unwrap();
            assert_eq!(st.version, "0.4.2");
        }
    }

    #[test]
    fn without_old_names_any_saved_caddyfile_comes_back() {
        let (_t, dir) = deployment(5);
        set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
        // The only old name is the portfolio's today, so there is nothing to redirect.
        set_old(&dir, &[old("me.example", OldRole::Blog)]);
        let env = std::fs::read_to_string(dir.join(".env")).unwrap();
        std::fs::write(dir.join(".env"), env + "PORTFOLIO_HOST=me.example\n").unwrap();
        make_snapshot(&dir);
        let cfg = dir.join("snapshots").join(NAME).join("config");
        std::fs::write(cfg.join("Caddyfile.split"), b"# caf\xff\n").unwrap();
        std::fs::write(dir.join("Caddyfile.split"), "today\n").unwrap();
        let out = roll_back(&dir, &rig(&dir));
        let now = std::fs::read(dir.join("Caddyfile.split")).unwrap();
        assert_eq!(now, b"# caf\xff\n");
        assert!(!out.contains("warning"), "{out}");
    }

    #[test]
    fn a_dry_run_says_when_the_current_addresses_stay() {
        for (lang, said) in [
            (Lang::En, "keep the current addresses"),
            (Lang::Vi, "giữ các tên miền hiện tại"),
        ] {
            crate::i18n::set(lang);
            for host in ["blog.example", "new.example"] {
                let (_t, dir) = deployment(5);
                set_state(&dir, "0.4.3", Some("0.4.2"), Some(NAME));
                make_snapshot(&dir);
                let env = std::fs::read_to_string(dir.join(".env")).unwrap();
                let env = env.replace("blog.example", host);
                std::fs::write(dir.join(".env"), &env).unwrap();
                let r = rig(&dir);
                let (mut ui, cap) = Ui::capture(Mode::Plain, true);
                let mut ctx = Ctx {
                    dir: dir.clone(),
                    r: &r,
                    ui: &mut ui,
                    dry_run: true,
                };
                restore_last_with(&mut ctx, false, &mut never).unwrap();
                let out = cap.out();
                assert_eq!(out.contains(said), host == "new.example", "{out}");
                assert_eq!(std::fs::read_to_string(dir.join(".env")).unwrap(), env);
            }
        }
    }
}
