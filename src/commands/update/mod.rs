//! `update`: move the deployment to another version, with a snapshot first and an automatic
//! rollback when the new version does not become healthy.

use std::path::Path;

use semver::Version;
use serde_json::json;

use UpdateOutcome::{Available, UpToDate, Updated};
use plan::{Prepared, prepare, semver_of, split_image, target};

use super::rollback::{self, OFFICIAL_IMAGE};
use super::{Answered, Ctx, config, data_path, hosts, human_bytes, read_env, wait_for_hosts};
use crate::docker::{APP, Compose};
use crate::envfile::{self, Level};
use crate::error::{CtlError, Result};
use crate::i18n;
use crate::release;
use crate::runner::cmd;
use crate::shown;
use crate::snapshot::{self, Fallback, PutBack, Snapshot};
use crate::state::{self, CtlFile, RunState};
use crate::templates;
use crate::types::{Channel, Proxy};
use crate::ui::{Mode, Ui};

mod plan;
#[cfg(test)]
mod tests;

/// The reason in the name of the snapshot an update takes.
const REASON: &str = "update";
/// Free disk a snapshot must leave.
const HEADROOM: u64 = 1024 * 1024 * 1024;
/// Log lines shown when the new version fails.
const LOG_LINES: u32 = 30;

/// What `update` found or did.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum UpdateOutcome {
    /// Already on the target version; nothing ran.
    UpToDate,
    /// A newer version exists (`--check`, `--dry-run`, or the update was declined).
    Available(String),
    /// The deployment now runs this version.
    Updated(String),
}

/// The command line of `update`.
struct Args {
    check: bool,
    to: Option<String>,
    channel: Option<Channel>,
    image: Option<String>,
}

/// A question to the operator; injected so tests can count and answer them.
type Confirm<'c> = dyn FnMut(&mut Ui, &str) -> Result<bool> + 'c;

pub fn run(
    ctx: &mut Ctx,
    check: bool,
    to: Option<String>,
    channel: Option<Channel>,
    image: Option<String>,
) -> Result<UpdateOutcome> {
    let args = Args {
        check,
        to,
        channel,
        image,
    };
    run_with(ctx, &args, &mut |ui, q| ui.confirm(q, false))
}

fn run_with(ctx: &mut Ctx, args: &Args, confirm: &mut Confirm) -> Result<UpdateOutcome> {
    if args.check && (args.to.is_some() || args.image.is_some()) {
        return Err(CtlError::Usage(t!(
            en: "--check takes no --to or --image",
            vi: "--check không dùng chung với --to hoặc --image"
        )));
    }
    if args.image.is_some() && (args.to.is_some() || args.channel.is_some()) {
        return Err(CtlError::Usage(t!(
            en: "--image takes no --to or --channel",
            vi: "--image không dùng chung với --to hoặc --channel"
        )));
    }
    let image = args.image.as_deref().map(split_image).transpose()?;
    let file = state::require(&ctx.dir)?;
    let st = file
        .state
        .clone()
        .unwrap_or_else(|| unreachable!("require checks it"));
    let channel = args.channel.unwrap_or(file.channel);
    let current = semver_of(&st.version);
    if args.check {
        return check(ctx, &st.version, current.as_ref(), channel);
    }
    state::refuse_unfinished_change(&ctx.dir)?;
    // An update that did not finish: only finishing it (or `rollback`) goes on from here.
    let finishing = match &st.pending_version {
        Some(pending) => {
            let to = args.to.as_deref().or(args.image.as_deref());
            match (to, &st.last_update_snapshot) {
                (Some(to), Some(_)) if same_version(to, pending) => true,
                _ => return Err(CtlError::Usage(unfinished(pending, &st))),
            }
        }
        None => false,
    };
    // `--image` works only through FEATHERPOST_IMAGE in the Compose file in place.
    if args.image.is_some() {
        let compose =
            std::fs::read_to_string(ctx.dir.join("docker-compose.yml")).unwrap_or_default();
        if !compose.contains("FEATHERPOST_IMAGE") {
            return Err(CtlError::Usage(t!(
                en: "this deployment's docker-compose.yml predates custom images (it does not read \
                     FEATHERPOST_IMAGE): update to a release that has it first",
                vi: "docker-compose.yml của blog này còn cũ, chưa dùng được image riêng (không đọc \
                     FEATHERPOST_IMAGE): hãy cập nhật lên bản phát hành có hỗ trợ trước"
            )));
        }
    }
    let Some(t) = target(ctx, &st.version, current.as_ref(), channel, args, image)? else {
        ctx.ui.info(&t!(
            en: "{} is running; there is nothing to update.",
            vi: "{} đang chạy; không có gì để cập nhật.",
            st.version
        ));
        return Ok(UpToDate);
    };
    let env = read_env(&ctx.dir)?;
    let old_env = env.to_string();
    let prep = prepare(ctx, &file, &t, &old_env)?;
    let downgrade = match (&current, &t.release) {
        (Some(cur), Some((rel, _))) if rel.version < *cur => Some(cur.to_string()),
        _ => None,
    };

    let ui = &mut *ctx.ui;
    ui.intro(&t!(
        en: "fpostctl update · {}",
        vi: "Cập nhật blog · {}",
        env.get("PUBLIC_HOST").unwrap_or_default()
    ));
    ui.info(&format!("{} → {}", st.version, t.label));
    for l in &prep.lines {
        ui.info(l);
    }
    for w in &prep.warnings {
        ui.warn(w);
    }
    for d in &prep.diffs {
        for l in d.lines() {
            ui.raw(l);
        }
    }
    if let Some(cur) = &downgrade {
        ui.warn(&t!(
            en: "{} is older than the running {cur}. An older server cannot read data that a newer \
                 one has migrated: the data must be restored from a snapshot taken on {} \
                 (`{restore}`).",
            vi: "{} cũ hơn bản {cur} đang chạy. Bản cũ không đọc được dữ liệu mà bản mới đã chuyển \
                 đổi: phải khôi phục dữ liệu từ một bản sao lưu tạo lúc blog đang chạy bản {} \
                 (`{restore}`).",
            t.label, t.label,
            restore = shown::command("restore")
        ));
    }

    let data = data_path(&env, &ctx.dir);
    let c = Compose::new(ctx.r, &ctx.dir);
    if ctx.dry_run {
        ui.info(&t!(
            en: "dry run: nothing is changed. Would run:",
            vi: "chạy thử: không có gì thay đổi. Khi chạy thật sẽ làm:"
        ));
        let kept = st.last_update_snapshot.as_deref().filter(|_| finishing);
        let steps = || dry_run_steps(&c, &t.image, &data, prep.files.is_some(), kept);
        for l in &steps() {
            ui.info(&format!("  {l}"));
        }
        if ui.mode == Mode::Json {
            ui.json(&json!({
                "dry_run": true,
                "from": st.version,
                "to": t.label,
                "diffs": prep.diffs,
                "steps": i18n::in_english(steps),
            }));
        }
        return Ok(Available(t.label));
    }
    let question = if finishing {
        let name = st.last_update_snapshot.as_deref().unwrap_or_default();
        t!(
            en: "Finish the update to {} now? If it fails, nothing is put back automatically; \
                 `{rollback}` would put back snapshot {name} from {}.",
            vi: "Làm nốt lần cập nhật lên {} ngay bây giờ? Nếu gặp lỗi, sẽ không có gì được tự động đưa \
                 lại như cũ; khi đó bạn có thể chạy `{rollback}` để khôi phục bản sao lưu \
                 {name} tạo lúc {}.",
            t.label,
            rollback::taken_at(name),
            rollback = shown::command("rollback")
        )
    } else if downgrade.is_some() {
        t!(en: "Go back to {} now?", vi: "Quay về {} ngay bây giờ?", t.label)
    } else {
        t!(en: "Update to {} now?", vi: "Cập nhật lên {} ngay bây giờ?", t.label)
    };
    let mut go = confirm(ui, &question)?;
    if go && let Some(cur) = &downgrade {
        go = confirm(
            ui,
            &t!(
                en: "{} is older than {cur}: the data must come from a snapshot taken on {}. Continue anyway?",
                vi: "{} cũ hơn {cur}: dữ liệu phải lấy từ một bản sao lưu tạo lúc blog đang chạy bản {}. Vẫn tiếp tục?",
                t.label, t.label
            ),
        )?;
    }
    if !go {
        ui.info(&t!(en: "Nothing changed.", vi: "Chưa có gì thay đổi."));
        return Ok(Available(t.label));
    }

    // Finishing takes no snapshot, and the half-updated blog may not answer the checks.
    if !finishing {
        let step = ctx.ui.step_start(&t!(
            en: "Pre-flight: disk, config",
            vi: "Kiểm tra trước: ổ đĩa, cấu hình"
        ));
        if let Err(err) = preflight(ctx, &data) {
            ctx.ui.step_fail(step, "");
            return Err(err);
        }
        ctx.ui.step_ok(step, "");
    }

    // Download first, while the old version keeps serving: the snapshot comes after, so the
    // blog takes no writes it would miss while the image downloads.
    let step = ctx
        .ui
        .step_start(&t!(en: "Pull image {}", vi: "Tải image {}", t.image));
    let said = match ctx.r.run(&cmd("docker", &["pull", &t.image])) {
        Ok(out) if out.code == 0 => None,
        Ok(out) => Some(t!(
            en: "exit {}: {}",
            vi: "mã thoát {}: {}",
            out.code,
            out.stderr.trim()
        )),
        Err(e) => Some(e.to_string()),
    };
    // An image of one's own may exist only here (`docker build -t`): use it as it is.
    let local = said.is_some()
        && t.repo.is_some()
        && ctx
            .r
            .run(&cmd(
                "docker",
                &["image", "inspect", "--format", "{{.Id}}", &t.image],
            ))
            .is_ok_and(|o| o.code == 0);
    match said {
        Some(_) if local => {
            ctx.ui.step_ok(
                step,
                &t!(
                    en: "not pulled: the image on this machine",
                    vi: "không tải: dùng image có trên máy này"
                ),
            );
            ctx.ui.warn(&t!(
                en: "{} could not be pulled, so the image already on this machine is used",
                vi: "không tải được {}, nên dùng image đã có sẵn trên máy này",
                t.image
            ));
        }
        Some(said) => {
            ctx.ui.step_fail(step, "");
            return Err(CtlError::Failed(t!(
                en: "could not pull {} ({said}); nothing was changed: {} is still running",
                vi: "không tải được {} ({said}); chưa có gì thay đổi: {} vẫn đang chạy",
                t.image, st.version
            )));
        }
        None => ctx.ui.step_ok(step, ""),
    }

    let mut file = file;
    let snap = if finishing {
        // The snapshot of the update being finished, taken before its data could change.
        let name = st.last_update_snapshot.clone().unwrap_or_default();
        Snapshot {
            path: ctx.dir.join("snapshots").join(&name),
            name,
            bytes: 0,
            reason: REASON.into(),
        }
    } else {
        let snap = snapshot::create(&c, &ctx.dir, &data, REASON, ctx.ui).map_err(|e| {
            CtlError::Failed(t!(
                en: "the snapshot failed: {e}; nothing was updated",
                vi: "không tạo được bản sao lưu: {e}; chưa cập nhật gì"
            ))
        })?;
        ctx.ui.info(&t!(
            en: "Snapshot {} ({})",
            vi: "Bản sao lưu {} ({})",
            snap.name,
            human_bytes(snap.bytes)
        ));

        // Recorded before anything changes, so `fpostctl rollback` works even if this process
        // dies. The running version stays the old one until the new one answers.
        file.state = Some(RunState {
            version: st.version.clone(),
            previous_version: Some(st.version.clone()),
            last_update_snapshot: Some(snap.name.clone()),
            image: st.image.clone(),
            pending_version: Some(t.label.clone()),
        });
        file.save(&ctx.dir).map_err(|e| {
            CtlError::Failed(t!(
                en: "cannot record the update in fpostctl.toml: {e}; nothing was changed: {} is \
                     still running",
                vi: "không ghi được lần cập nhật này vào fpostctl.toml: {e}; chưa có gì thay đổi: {} \
                     vẫn đang chạy",
                st.version
            ))
        })?;
        snap
    };

    let names = hosts(&env, file.mode);
    match switch(ctx, &c, &prep, &names, file.proxy) {
        Ok(answered) => {
            answered.tell(ctx.ui);
            let detail = &answered.detail;
            let previous = if finishing {
                st.previous_version.clone()
            } else {
                Some(st.version.clone())
            };
            file.state = Some(RunState {
                version: t.label.clone(),
                previous_version: previous,
                last_update_snapshot: Some(snap.name.clone()),
                image: t.repo.clone().filter(|r| r != OFFICIAL_IMAGE),
                pending_version: None,
            });
            file.save(&ctx.dir).map_err(|e| {
                CtlError::Failed(t!(
                    en: "{} is running, but fpostctl.toml could not record it: {e}",
                    vi: "{} đang chạy, nhưng không ghi được điều đó vào fpostctl.toml: {e}",
                    t.label
                ))
            })?;
            match snapshot::prune(ctx.r, &ctx.dir, file.keep_snapshots, &[&snap.name]) {
                Ok(removed) => {
                    for n in removed {
                        ctx.ui.info(&t!(
                            en: "Removed old snapshot {n}",
                            vi: "Đã xóa bản sao lưu cũ {n}"
                        ));
                    }
                }
                Err(e) => ctx.ui.warn(&t!(
                    en: "could not remove old snapshots: {e}",
                    vi: "không xóa được các bản sao lưu cũ: {e}"
                )),
            }
            ctx.ui.outro_ok(&t!(
                en: "{} is running · {detail}",
                vi: "Đã cập nhật xong: {} đang chạy · {detail}",
                t.label
            ));
            Ok(Updated(t.label))
        }
        // Finishing: the snapshot may be old, so putting it back is the operator's call.
        Err((err, Stage::Started { logs_shown })) if finishing => Err(left_unfinished(
            ctx, &c, &t.label, &st, &snap, err, logs_shown,
        )),
        Err((err, Stage::Started { logs_shown })) => Err(roll_back(
            ctx,
            &c,
            &t.label,
            &st.version,
            &snap,
            err,
            logs_shown,
        )),
        // The configuration before this run is not the one to go back to: leave it all.
        Err((err, Stage::NotStarted { .. })) if finishing => {
            let msg = err.to_string();
            let reason = msg.lines().next().unwrap_or_default();
            Err(CtlError::Failed(t!(
                en: "finishing the update failed ({reason}): {}",
                vi: "chưa làm xong được lần cập nhật ({reason}): {}",
                unfinished(&t.label, &st)
            )))
        }
        Err((err, Stage::NotStarted { up_ran })) => Err(put_back_config_only(
            ctx, file, &st, &t.label, &snap, err, up_ran,
        )),
    }
}

/// What the update would do, for a dry run. `files`: it writes more than `.env`. `kept` is the
/// snapshot of the update being finished.
fn dry_run_steps(
    c: &Compose,
    image: &str,
    data: &Path,
    files: bool,
    kept: Option<&str>,
) -> Vec<String> {
    let mut steps = Vec::new();
    if kept.is_none() {
        steps.push(t!(
            en: "pre-flight: free disk for a snapshot, fpostctl config check",
            vi: "kiểm tra trước: chỗ trống cho bản sao lưu, fpostctl config check"
        ));
    }
    steps.push(cmd("docker", &["pull", image]).line());
    steps.push(match kept {
        Some(name) => t!(
            en: "no new snapshot: {name} is kept",
            vi: "không tạo bản sao lưu mới: giữ {name}"
        ),
        None => t!(
            en: "snapshot {} (reason {REASON})",
            vi: "tạo bản sao lưu của {} (lý do {REASON})",
            data.display()
        ),
    });
    steps.push(if files {
        t!(
            en: "write .env and the files shown above",
            vi: "ghi .env và các tệp ở trên"
        )
    } else {
        t!(en: "write .env", vi: "ghi .env")
    });
    steps.push(c.cmd(&["up", "-d"]).line());
    steps.push(t!(
        en: "wait until {APP} is healthy, then /healthz on every host",
        vi: "chờ {APP} chạy tốt, rồi kiểm tra /healthz trên mọi tên miền"
    ));
    steps.push(match kept {
        Some(name) => t!(
            en: "on failure after the restart: nothing is put back (`{rollback}` \
                 puts back {name})",
            vi: "nếu lỗi sau khi khởi động lại: không có gì được đưa lại như cũ (muốn khôi phục {name} \
                 thì chạy `{rollback}`)",
            rollback = shown::command("rollback")
        ),
        None => t!(
            en: "on failure: roll back to the snapshot",
            vi: "nếu lỗi: quay lại bản trước bằng bản sao lưu"
        ),
    });
    steps
}

/// Whether `--to`/`--image` names the version of an update that did not finish.
fn same_version(to: &str, pending: &str) -> bool {
    match (semver_of(to), semver_of(pending)) {
        (Some(a), Some(b)) => a == b,
        _ => to == pending,
    }
}

/// The command that finishes an update to `pending`.
pub(crate) fn finish_command(pending: &str) -> String {
    let update = shown::command("update");
    if semver_of(pending).is_some() {
        format!("{update} --to {pending}")
    } else {
        format!("{update} --image {pending}")
    }
}

/// What to do about the update to `pending` that did not finish.
pub(crate) fn unfinished(pending: &str, st: &RunState) -> String {
    let finish = finish_command(pending);
    match &st.last_update_snapshot {
        Some(snap) => t!(
            en: "an update to {pending} did not finish: run `{rollback}` to put back \
                 snapshot {snap}, or `{finish}` to finish it",
            vi: "lần cập nhật lên {pending} chưa xong: hãy chạy `{rollback}` để khôi phục bản \
                 sao lưu {snap}, hoặc `{finish}` để làm tiếp cho xong",
            rollback = shown::command("rollback")
        ),
        None => t!(
            en: "an update to {pending} did not finish and no snapshot was recorded: \
                 `{restore}` puts back a snapshot",
            vi: "lần cập nhật lên {pending} chưa xong và không ghi lại bản sao lưu nào: dùng \
                 `{restore}` để khôi phục một bản sao lưu",
            restore = shown::command("restore")
        ),
    }
}

/// Where `switch` failed.
enum Stage {
    /// Before `docker compose up -d` returned success: the new version may never have run,
    /// so the data is left alone. `up_ran`: `up -d` was tried (and failed).
    NotStarted { up_ran: bool },
    /// `up -d` succeeded, then a health check failed. `logs_shown`: the error holds the logs.
    Started { logs_shown: bool },
}

/// `--check`: is there a newer release in the channel?
fn check(
    ctx: &mut Ctx,
    running: &str,
    current: Option<&Version>,
    channel: Channel,
) -> Result<UpdateOutcome> {
    let releases = release::list(ctx.r)?;
    let cur = current.ok_or_else(|| {
        CtlError::Failed(t!(
            en: "the running version {running} is not a release; --check cannot compare it",
            vi: "phiên bản đang chạy {running} không phải bản phát hành; --check không so sánh được"
        ))
    })?;
    let newest = release::newer_than(&releases, cur, channel)
        .first()
        .map(|r| r.version.to_string());
    if ctx.ui.mode == Mode::Json {
        ctx.ui
            .json(&json!({ "running": running, "available": newest }));
    } else {
        match &newest {
            Some(v) => ctx.ui.info(&t!(
                en: "{v} is available (running {running})",
                vi: "đã có bản {v} (đang chạy {running})"
            )),
            None => ctx.ui.info(&t!(
                en: "{running} is the newest version",
                vi: "{running} đã là phiên bản mới nhất"
            )),
        }
    }
    Ok(newest.map_or(UpToDate, Available))
}

/// Free disk for the snapshot and a configuration without errors.
fn preflight(ctx: &Ctx, data: &Path) -> Result<()> {
    let need = snapshot::bytes_to_copy(ctx.r, data)?;
    let free = snapshot::free_bytes(ctx.r, &ctx.dir)?;
    if free < need + HEADROOM {
        return Err(CtlError::Failed(t!(
            en: "not enough free disk space for the snapshot: {} free, it needs {} plus 1.0 GiB; \
                 nothing was changed",
            vi: "ổ đĩa không đủ chỗ cho bản sao lưu: còn trống {}, cần {} cộng thêm 1.0 GiB; chưa có \
                 gì thay đổi",
            human_bytes(free),
            human_bytes(need)
        )));
    }
    let errors: Vec<String> = config::findings(ctx)?
        .into_iter()
        .filter(|f| f.level == Level::Error)
        .map(|f| format!("{}: {}", f.key, f.message))
        .collect();
    if !errors.is_empty() {
        return Err(CtlError::Failed(t!(
            en: "the configuration check failed, nothing was changed (`{config_check}` \
                 shows the details):\n  {}",
            vi: "cấu hình có lỗi, chưa có gì thay đổi (xem chi tiết bằng `{config_check}`):\n  {}",
            errors.join("\n  "),
            config_check = shown::command("config check")
        )));
    }
    Ok(())
}

/// Write the configuration, restart and wait for health. On failure: the error and where.
fn switch(
    ctx: &mut Ctx,
    c: &Compose,
    prep: &Prepared,
    names: &[String],
    proxy: Proxy,
) -> std::result::Result<Answered, (CtlError, Stage)> {
    let step = ctx
        .ui
        .step_start(&t!(en: "Write configuration", vi: "Ghi cấu hình"));
    let written = envfile::write_private(&ctx.dir.join(".env"), &prep.new_env).and_then(|()| {
        match &prep.files {
            Some(plan) => templates::apply(&ctx.dir, plan).map(drop),
            None => Ok(()),
        }
    });
    if let Err(err) = written {
        ctx.ui.step_fail(step, "");
        return Err((err, Stage::NotStarted { up_ran: false }));
    }
    ctx.ui.step_ok(step, "");

    let step = ctx.ui.step_start(&t!(en: "Restart", vi: "Khởi động lại"));
    if let Err(err) = c.up() {
        ctx.ui.step_fail(step, "");
        return Err((err, Stage::NotStarted { up_ran: true }));
    }
    ctx.ui.step_ok(step, "");
    c.wait_healthy(APP, ctx.ui)
        .map_err(|e| (e, Stage::Started { logs_shown: true }))?;

    wait_for_hosts(ctx.r, ctx.ui, names, proxy).map_err(|bad| {
        (
            CtlError::Failed(t!(
                en: "health check failed: {bad}",
                vi: "kiểm tra blog không đạt: {bad}"
            )),
            Stage::Started { logs_shown: false },
        )
    })
}

/// The update failed before `up -d` succeeded: put back only the configuration saved in the
/// snapshot (the data stays as it is), apply it again if `up -d` was tried, and record the
/// state from before the update. If that fails too, the state keeps pointing `rollback` at the
/// snapshot.
fn put_back_config_only(
    ctx: &mut Ctx,
    mut file: CtlFile,
    before: &RunState,
    label: &str,
    snap: &Snapshot,
    err: CtlError,
    up_ran: bool,
) -> CtlError {
    let old = &before.version;
    let c = Compose::new(ctx.r, &ctx.dir);
    ctx.ui.warn(&t!(
        en: "The update to {label} failed: {err}",
        vi: "Cập nhật lên {label} không thành công: {err}"
    ));
    let msg = err.to_string();
    let reason = msg.lines().next().unwrap_or_default();
    let step = ctx.ui.step_start(&t!(
        en: "Putting back the configuration",
        vi: "Đang đưa lại cấu hình cũ"
    ));
    let put_back =
        snapshot::put_back_config_here(&snap.path.join("config"), &ctx.dir, &file, Fallback::Saved);
    let (done, back) = match put_back {
        Ok(done) => (done, if up_ran { c.up() } else { Ok(()) }),
        Err(e) => (PutBack::default(), Err(e)),
    };
    let back = match back {
        Ok(()) => {
            ctx.ui.step_ok(step, "");
            done.tell(ctx.ui);
            if up_ran {
                c.wait_healthy(APP, ctx.ui)
            } else {
                Ok(())
            }
        }
        Err(e) => {
            ctx.ui.step_fail(step, "");
            done.tell(ctx.ui);
            Err(e)
        }
    };
    if let Err(e) = back {
        return CtlError::Failed(t!(
            en: "the update to {label} failed ({reason}), and putting back the configuration of \
                 {old} failed too: {e}\nThe data was not touched by fpostctl. Run `{rollback}` to put back snapshot {} (configuration and data); `{status}` \
                 shows what runs.",
            vi: "cập nhật lên {label} không thành công ({reason}), và cũng không đưa lại được cấu hình \
                 của {old}: {e}\nfpostctl chưa đụng tới dữ liệu. Hãy chạy `{rollback}` để khôi \
                 phục bản sao lưu {} (cấu hình và dữ liệu); xem bản nào đang chạy bằng `{status}`.",
            snap.name,
            rollback = shown::command("rollback"),
            status = shown::command("status")
        ));
    }
    file.state = Some(before.clone());
    let saved = match file.save(&ctx.dir) {
        Ok(()) => String::new(),
        Err(e) => t!(
            en: " fpostctl.toml could not record it: {e}.",
            vi: " Không ghi được điều đó vào fpostctl.toml: {e}."
        ),
    };
    CtlError::Failed(t!(
        en: "the update to {label} failed ({reason}). Only the configuration was put back; the \
             data was not touched: {old} is running.{saved} Snapshot {} was kept.",
        vi: "cập nhật lên {label} không thành công ({reason}). Chỉ cấu hình được đưa lại như cũ; dữ \
             liệu không bị đụng tới: {old} đang chạy.{saved} Bản sao lưu {} vẫn được giữ.",
        snap.name
    ))
}

/// The new version failed: show why, put the snapshot back without asking, and say what the
/// blog runs now.
fn roll_back(
    ctx: &mut Ctx,
    c: &Compose,
    label: &str,
    old: &str,
    snap: &Snapshot,
    err: CtlError,
    logs_shown: bool,
) -> CtlError {
    ctx.ui.warn(&t!(
        en: "The update to {label} failed: {err}",
        vi: "Cập nhật lên {label} không thành công: {err}"
    ));
    if !logs_shown {
        show_logs(ctx, c);
    }
    ctx.ui.info(&t!(
        en: "Rolling back to {old} with snapshot {}, without asking: it was taken seconds ago.",
        vi: "Đang tự động quay lại bản {old} bằng bản sao lưu {} vừa tạo ít giây trước.",
        snap.name
    ));
    let msg = err.to_string();
    let reason = msg.lines().next().unwrap_or_default();
    match rollback::restore_last(ctx, true) {
        Ok(None) => CtlError::Failed(t!(
            en: "the update to {label} failed ({reason}). It was rolled back: {old} is running again \
                 with the data and configuration of snapshot {}.",
            vi: "cập nhật lên {label} không thành công ({reason}). Đã quay lại bản trước: {old} đã \
                 chạy trở lại với dữ liệu và cấu hình của bản sao lưu {}.",
            snap.name
        )),
        Ok(Some(bad)) => CtlError::Failed(t!(
            en: "the update to {label} failed ({reason}). It was rolled back to the data and \
                 configuration of snapshot {}: the app is healthy again, but {bad}.",
            vi: "cập nhật lên {label} không thành công ({reason}). Đã quay lại dữ liệu và cấu hình của \
                 bản sao lưu {}: app đã chạy tốt trở lại, nhưng {bad}.",
            snap.name
        )),
        Err(e) => CtlError::Failed(t!(
            en: "the update to {label} failed ({reason}), and the automatic rollback failed too, so \
                 the blog may be down: {e}\nThe snapshot of {old} is in {}. Run `{rollback}` \
                 to try again; `{status}` shows what runs.",
            vi: "cập nhật lên {label} không thành công ({reason}), và cũng không tự động quay lại bản \
                 trước được, nên blog có thể đang không vào được: {e}\nBản sao lưu của {old} nằm trong \
                 {}. Hãy chạy `{rollback}` để thử lại; xem bản nào đang chạy bằng `{status}`.",
            snap.path.display(),
            rollback = shown::command("rollback"),
            status = shown::command("status")
        )),
    }
}

/// The last log lines of the app, for an update that failed.
fn show_logs(ctx: &mut Ctx, c: &Compose) {
    match c.logs(APP, LOG_LINES) {
        Ok(text) => {
            ctx.ui.info(&t!(
                en: "Last {LOG_LINES} log lines of {APP}:",
                vi: "{LOG_LINES} dòng log cuối của {APP}:"
            ));
            for l in text.trim_end().lines() {
                ctx.ui.raw(l);
            }
        }
        Err(e) => ctx
            .ui
            .warn(&t!(en: "logs unavailable: {e}", vi: "không xem được log: {e}")),
    }
}

/// Finishing an update failed after the new version started: show why and put nothing back.
/// The snapshot dates from the first try, so whatever the blog took since would be lost; the
/// state keeps pointing `fpostctl rollback` at it.
fn left_unfinished(
    ctx: &mut Ctx,
    c: &Compose,
    label: &str,
    before: &RunState,
    snap: &Snapshot,
    err: CtlError,
    logs_shown: bool,
) -> CtlError {
    ctx.ui.warn(&t!(
        en: "Finishing the update to {label} failed: {err}",
        vi: "Chưa làm xong được lần cập nhật lên {label}: {err}"
    ));
    if !logs_shown {
        show_logs(ctx, c);
    }
    let msg = err.to_string();
    let reason = msg.lines().next().unwrap_or_default();
    let prev = before
        .previous_version
        .as_deref()
        .unwrap_or(&before.version);
    CtlError::Failed(t!(
        en: "The update to {label} did not finish and the new version is not healthy: {reason}. \
             Nothing was put back. To go back to {prev}, run `{rollback}`: it puts back \
             snapshot {} from {}; everything written since then is lost.",
        vi: "Lần cập nhật lên {label} chưa xong và bản mới không chạy tốt: {reason}. Chưa có gì được \
             đưa lại như cũ. Muốn quay lại {prev}, hãy chạy `{rollback}`: lệnh này khôi phục \
             bản sao lưu {} tạo lúc {}; mọi thứ thêm hoặc sửa từ lúc đó đến nay sẽ mất.",
        snap.name,
        rollback::taken_at(&snap.name),
        rollback = shown::command("rollback")
    ))
}
