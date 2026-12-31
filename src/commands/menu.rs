//! The menu: `fpostctl` with no command on a terminal.

use semver::Version;

use super::{Ctx, change_host, init, restore, rollback, service, status, update};
use crate::docker::{APP, Compose};
use crate::error::{CtlError, Result};
use crate::release;
use crate::snapshot;
use crate::state::{self, CtlFile, RunState};

/// What the operator can pick.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Init,
    Update,
    Status,
    Logs,
    Snapshot,
    Restore,
    Rollback,
    Restart,
    ChangeHost,
    Quit,
}

/// The items for a running deployment: "Update" only with a newer version (`newer`), "Roll
/// back" only with a previous version whose snapshot still exists (`rollback_ready`).
pub fn items(state: &RunState, newer: Option<&str>, rollback_ready: bool) -> Vec<(Action, String)> {
    let mut out = Vec::new();
    if let Some(v) = newer {
        out.push((
            Action::Update,
            t!(en: "Update to {v}", vi: "Cập nhật lên {v}"),
        ));
    }
    out.push((Action::Status, t!(en: "Status", vi: "Xem tình trạng")));
    out.push((Action::Logs, t!(en: "Logs", vi: "Xem log")));
    out.push((
        Action::Snapshot,
        t!(en: "Snapshot now", vi: "Tạo bản sao lưu ngay"),
    ));
    out.push((
        Action::Restore,
        t!(en: "Restore\u{2026}", vi: "Khôi phục\u{2026}"),
    ));
    if let Some(prev) = state.previous_version.as_ref().filter(|_| rollback_ready) {
        out.push((
            Action::Rollback,
            t!(en: "Roll back to {prev}", vi: "Quay lại bản {prev}"),
        ));
    }
    out.push((Action::Restart, t!(en: "Restart", vi: "Khởi động lại")));
    out.push((
        Action::ChangeHost,
        t!(en: "Change domain\u{2026}", vi: "Đổi tên miền\u{2026}"),
    ));
    out.push(quit());
    out
}

fn quit() -> (Action, String) {
    (Action::Quit, t!(en: "Quit", vi: "Thoát"))
}

/// Whether `rollback` has something to put back: a previous version and the snapshot of the
/// last update, still in `snapshots/`.
fn can_roll_back(dir: &std::path::Path, st: &RunState) -> bool {
    let (Some(_), Some(name)) = (&st.previous_version, &st.last_update_snapshot) else {
        return false;
    };
    snapshot::list(dir).is_ok_and(|l| l.iter().any(|s| &s.name == name))
}

/// The items when there is no deployment yet.
pub fn items_without_deployment() -> Vec<(Action, String)> {
    vec![
        (
            Action::Init,
            t!(en: "Set up a new deployment (init)", vi: "Cài blog mới (init)"),
        ),
        quit(),
    ]
}

/// Print the header; the value is the newer version, when there is one. Nothing slow runs
/// here (no size probes) and a GitHub failure only leaves the update line out.
fn header(ctx: &mut Ctx, file: &CtlFile, st: &RunState) -> Option<String> {
    let health = Compose::new(ctx.r, &ctx.dir)
        .health(APP)
        .map_or_else(|_| status::health_unknown(), status::health_word);
    let newest = snapshot::list(&ctx.dir)
        .ok()
        .and_then(|l| l.into_iter().next());
    let newer = release::list(ctx.r).ok().and_then(|rels| {
        let current = Version::parse(st.version.trim_start_matches('v')).ok()?;
        release::newer_than(&rels, &current, file.channel)
            .first()
            .map(|r| r.version.to_string())
    });
    let ui = &mut *ctx.ui;
    ui.intro(&title());
    ui.info(&status::version_line(st));
    if let Some(w) = status::unfinished(st) {
        ui.warn(&w);
    }
    if let Some(w) = state::unfinished_change(&ctx.dir) {
        ui.warn(&w);
    }
    ui.info(&t!(en: "Container: {health}", vi: "Container: {health}"));
    ui.info(&status::last_snapshot_line(newest.as_ref()));
    if let Some(v) = &newer {
        ui.info(&status::newer_line(v));
    }
    newer
}

/// The name of the program, the same in both languages.
fn title() -> String {
    t!(en: "Featherpost", vi: "Featherpost")
}

/// `explicit_dir`: the folder was named with `--dir` (see [`init::run`]).
pub fn run(ctx: &mut Ctx, explicit_dir: bool) -> Result<()> {
    if !ctx.ui.can_prompt() {
        return Err(CtlError::Usage(t!(
            en: "the menu needs a terminal",
            vi: "menu chỉ dùng được trong terminal"
        )));
    }
    let loaded = state::load(&ctx.dir)?;
    let question = t!(en: "What do you want to do?", vi: "Bạn muốn làm gì?");
    let action = match loaded
        .as_ref()
        .and_then(|f| f.state.as_ref().map(|s| (f, s)))
    {
        Some((file, st)) => {
            let newer = header(ctx, file, st);
            let ready = can_roll_back(&ctx.dir, st);
            ctx.ui
                .select(&question, &items(st, newer.as_deref(), ready))?
        }
        None => {
            ctx.ui.intro(&title());
            ctx.ui.info(&t!(
                en: "No finished deployment in {}",
                vi: "Chưa có blog nào cài xong trong {}",
                ctx.dir.display()
            ));
            ctx.ui.select(&question, &items_without_deployment())?
        }
    };
    match action {
        Action::Init => init::run(ctx, false, explicit_dir),
        Action::Update => update::run(ctx, false, None, None, None).map(drop),
        Action::Status => status::run(ctx),
        Action::Logs => service::logs(ctx, false, false, None, false, false),
        Action::Snapshot => service::snapshot(ctx),
        Action::Restore => restore::run(ctx, None, None, None),
        Action::Rollback => rollback::run(ctx),
        Action::Restart => service::restart(ctx),
        Action::ChangeHost => change_host::run(ctx, &change_host::Args::default()),
        Action::Quit => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::fake::FakeRunner;
    use crate::ui::{Mode, Ui};

    fn state(prev: Option<&str>) -> RunState {
        RunState {
            version: "0.4.1".into(),
            previous_version: prev.map(str::to_string),
            last_update_snapshot: None,
            image: None,
            pending_version: None,
        }
    }

    fn actions(v: &[(Action, String)]) -> Vec<Action> {
        v.iter().map(|(a, _)| *a).collect()
    }

    #[test]
    fn menu_hides_rollback_without_previous_version() {
        let none = items(&state(None), None, false);
        assert_eq!(
            actions(&none),
            [
                Action::Status,
                Action::Logs,
                Action::Snapshot,
                Action::Restore,
                Action::Restart,
                Action::ChangeHost,
                Action::Quit
            ]
        );
        assert_eq!(none[5].1, "Change domain\u{2026}");
        let all = items(&state(Some("0.4.0")), Some("0.4.3"), true);
        assert_eq!(all[0], (Action::Update, "Update to 0.4.3".to_string()));
        assert!(all.contains(&(Action::Rollback, "Roll back to 0.4.0".to_string())));
        assert_eq!(all.last().unwrap().0, Action::Quit);
        // A previous version whose snapshot is gone cannot be rolled back to.
        let gone = items(&state(Some("0.4.0")), None, false);
        assert!(!actions(&gone).contains(&Action::Rollback), "{gone:?}");
    }

    #[test]
    fn rollback_is_offered_only_when_its_snapshot_exists() {
        let (_t, dir) = crate::commands::testutil::deployment(5);
        let mut st = state(Some("0.4.0"));
        st.last_update_snapshot = Some("20261201-000000-update".into());
        assert!(!can_roll_back(&dir, &st));
        let p = dir.join("snapshots/20261201-000000-update");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("files.tar.gz"), "x").unwrap();
        std::fs::write(p.join("db.tar.gz"), "x").unwrap();
        assert!(can_roll_back(&dir, &st));
        assert!(!can_roll_back(&dir, &state(Some("0.4.0"))));
    }

    #[test]
    fn menu_without_deployment_offers_init_and_quit() {
        let v = items_without_deployment();
        assert_eq!(actions(&v), [Action::Init, Action::Quit]);
        assert_eq!(v[0].1, "Set up a new deployment (init)");
    }

    #[test]
    fn header_survives_github_failure_and_skips_size_probes() {
        let dir = tempfile::tempdir().unwrap();
        let r = FakeRunner::new();
        let (mut ui, cap) = Ui::capture(Mode::Pretty, false);
        let mut ctx = Ctx {
            dir: dir.path().to_path_buf(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        };
        let file = CtlFile {
            proxy: crate::types::Proxy::Caddy,
            mode: crate::types::DeployMode::Single,
            channel: crate::types::Channel::Stable,
            keep_snapshots: 5,
            publish: Vec::new(),
            network: None,
            lang: None,
            init_step: None,
            answers: None,
            state: None,
            old_addresses: Vec::new(),
        };
        let mut st = state(None);
        st.pending_version = Some("0.4.3".into());
        assert_eq!(header(&mut ctx, &file, &st), None);
        let text = cap.out();
        assert!(text.contains("Version: 0.4.1"), "{text}");
        assert!(text.contains("did not finish"), "{text}");
        assert!(text.contains("Last snapshot: none"), "{text}");
        assert!(!text.contains("Update:"), "{text}");
        assert!(
            r.calls().iter().all(|c| !c.contains("du ")),
            "{:?}",
            r.calls()
        );
    }

    #[test]
    fn the_header_names_an_unfinished_change_of_address() {
        let (_t, dir) = crate::commands::testutil::deployment(5);
        let file = CtlFile::load(&dir).unwrap().unwrap();
        let r = FakeRunner::new();
        let shown = || {
            let (mut ui, cap) = Ui::capture(Mode::Plain, false);
            let mut ctx = Ctx {
                dir: dir.clone(),
                r: &r,
                ui: &mut ui,
                dry_run: false,
            };
            header(&mut ctx, &file, file.state.as_ref().unwrap());
            cap.out()
        };
        assert!(!shown().contains("change-host"), "{}", shown());
        std::fs::create_dir(dir.join(state::CHANGE_DIR)).unwrap();
        assert!(shown().contains("`fpostctl change-host`"), "{}", shown());
    }

    #[test]
    fn the_menu_speaks_vietnamese() {
        crate::i18n::set(crate::i18n::Lang::Vi);
        let all = items(&state(Some("0.4.0")), Some("0.4.3"), true);
        let labels: Vec<&str> = all.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Cập nhật lên 0.4.3",
                "Xem tình trạng",
                "Xem log",
                "Tạo bản sao lưu ngay",
                "Khôi phục\u{2026}",
                "Quay lại bản 0.4.0",
                "Khởi động lại",
                "Đổi tên miền\u{2026}",
                "Thoát"
            ]
        );
        assert_eq!(items_without_deployment()[0].1, "Cài blog mới (init)");
    }
}
