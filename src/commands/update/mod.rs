//! `update`: move the deployment to another version, with a snapshot first and an automatic
//! rollback when the new version does not become healthy.

use std::path::Path;

use semver::Version;
use serde_json::json;

use UpdateOutcome::{Available, UpToDate, Updated};
use plan::{Prepared, prepare, semver_of, split_image, target};

use super::rollback::{self, OFFICIAL_IMAGE};
use super::{Ctx, config, data_path, hosts, human_bytes, wait_for_hosts};
use crate::docker::{APP, Compose};
use crate::envfile::{self, EnvFile, Level};
use crate::error::{CtlError, Result};
use crate::release;
use crate::runner::Cmd;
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
        return Err(CtlError::Usage("--check takes no --to or --image".into()));
    }
    if args.image.is_some() && (args.to.is_some() || args.channel.is_some()) {
        return Err(CtlError::Usage("--image takes no --to or --channel".into()));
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
            return Err(CtlError::Usage(
                "this deployment's docker-compose.yml predates custom images (it does not read \
                 FEATHERPOST_IMAGE): update to a release that has it first"
                    .into(),
            ));
        }
    }
    let Some(t) = target(ctx, &st.version, current.as_ref(), channel, args, image)? else {
        ctx.ui.info(&format!(
            "{} is running; there is nothing to update.",
            st.version
        ));
        return Ok(UpToDate);
    };
    let old_env = std::fs::read_to_string(ctx.dir.join(".env"))?;
    let prep = prepare(ctx, &file, &t, &old_env)?;
    let env = EnvFile::parse(&old_env);
    let downgrade = match (&current, &t.release) {
        (Some(cur), Some((rel, _))) if rel.version < *cur => Some(cur.to_string()),
        _ => None,
    };

    let ui = &mut *ctx.ui;
    ui.intro(&format!(
        "fpostctl update · {}",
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
        ui.warn(&format!(
            "{} is older than the running {cur}. An older server cannot read data that a newer \
             one has migrated: the data must be restored from a snapshot taken on {} \
             (`fpostctl restore`).",
            t.label, t.label
        ));
    }

    let data = data_path(&env, &ctx.dir);
    let c = Compose::new(ctx.r, &ctx.dir);
    if ctx.dry_run {
        ui.info("dry run: nothing is changed. Would run:");
        let mut steps = Vec::new();
        if !finishing {
            steps.push("pre-flight: free disk for a snapshot, fpostctl config check".to_string());
        }
        steps.push(format!("docker pull {}", t.image));
        match &st.last_update_snapshot {
            Some(name) if finishing => steps.push(format!("no new snapshot: {name} is kept")),
            _ => steps.push(format!("snapshot {} (reason {REASON})", data.display())),
        }
        steps.extend([
            if prep.files.is_none() {
                "write .env".to_string()
            } else {
                "write .env and the files shown above".to_string()
            },
            c.cmd(&["up", "-d"]).line(),
            format!("wait until {APP} is healthy, then /healthz on every host"),
            match &st.last_update_snapshot {
                Some(name) if finishing => format!(
                    "on failure after the restart: nothing is put back (`fpostctl rollback` \
                     puts back {name})"
                ),
                _ => "on failure: roll back to the snapshot".to_string(),
            },
        ]);
        for l in &steps {
            ui.info(&format!("  {l}"));
        }
        if ui.mode == Mode::Json {
            ui.json(&json!({
                "dry_run": true,
                "from": st.version,
                "to": t.label,
                "diffs": prep.diffs,
                "steps": steps,
            }));
        }
        return Ok(Available(t.label));
    }
    let question = if finishing {
        let name = st.last_update_snapshot.as_deref().unwrap_or_default();
        format!(
            "Finish the update to {} now? If it fails, nothing is put back automatically; \
             `fpostctl rollback` would put back snapshot {name} from {}.",
            t.label,
            rollback::taken_at(name)
        )
    } else if downgrade.is_some() {
        format!("Go back to {} now?", t.label)
    } else {
        format!("Update to {} now?", t.label)
    };
    let mut go = confirm(ui, &question)?;
    if go && let Some(cur) = &downgrade {
        go = confirm(
            ui,
            &format!(
                "{} is older than {cur}: the data must come from a snapshot taken on {}. Continue anyway?",
                t.label, t.label
            ),
        )?;
    }
    if !go {
        ui.info("Nothing changed.");
        return Ok(Available(t.label));
    }

    // Finishing takes no snapshot, and the half-updated blog may not answer the checks.
    if !finishing {
        let step = ctx.ui.step_start("Pre-flight: disk, config");
        if let Err(err) = preflight(ctx, &data) {
            ctx.ui.step_fail(step, "");
            return Err(err);
        }
        ctx.ui.step_ok(step, "");
    }

    // Download first, while the old version keeps serving: the snapshot comes after, so the
    // blog takes no writes it would miss while the image downloads.
    let step = ctx.ui.step_start(&format!("Pull image {}", t.image));
    let pull = Cmd {
        program: "docker".into(),
        args: vec!["pull".into(), t.image.clone()],
    };
    let said = match ctx.r.run(&pull) {
        Ok(out) if out.code == 0 => None,
        Ok(out) => Some(format!("exit {}: {}", out.code, out.stderr.trim())),
        Err(e) => Some(e.to_string()),
    };
    // An image of one's own may exist only here (`docker build -t`): use it as it is.
    let local = said.is_some()
        && t.repo.is_some()
        && ctx
            .r
            .run(&Cmd {
                program: "docker".into(),
                args: vec![
                    "image".into(),
                    "inspect".into(),
                    "--format".into(),
                    "{{.Id}}".into(),
                    t.image.clone(),
                ],
            })
            .is_ok_and(|o| o.code == 0);
    match said {
        Some(_) if local => {
            ctx.ui
                .step_ok(step, "not pulled: the image on this machine");
            ctx.ui.warn(&format!(
                "{} could not be pulled, so the image already on this machine is used",
                t.image
            ));
        }
        Some(said) => {
            ctx.ui.step_fail(step, "");
            return Err(CtlError::Failed(format!(
                "could not pull {} ({said}); nothing was changed: {} is still running",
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
            CtlError::Failed(format!("the snapshot failed: {e}; nothing was updated"))
        })?;
        ctx.ui.info(&format!(
            "Snapshot {} ({})",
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
            CtlError::Failed(format!(
                "cannot record the update in fpostctl.toml: {e}; nothing was changed: {} is \
                 still running",
                st.version
            ))
        })?;
        snap
    };

    let names = hosts(&env, file.mode);
    match switch(ctx, &c, &prep, &names, file.proxy) {
        Ok(detail) => {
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
                CtlError::Failed(format!(
                    "{} is running, but fpostctl.toml could not record it: {e}",
                    t.label
                ))
            })?;
            match snapshot::prune(ctx.r, &ctx.dir, file.keep_snapshots, &[&snap.name]) {
                Ok(removed) => {
                    for n in removed {
                        ctx.ui.info(&format!("Removed old snapshot {n}"));
                    }
                }
                Err(e) => ctx.ui.warn(&format!("could not remove old snapshots: {e}")),
            }
            ctx.ui
                .outro_ok(&format!("{} is running · {detail}", t.label));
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
            Err(CtlError::Failed(format!(
                "finishing the update failed ({reason}): {}",
                unfinished(&t.label, &st)
            )))
        }
        Err((err, Stage::NotStarted { up_ran })) => Err(put_back_config_only(
            ctx, file, &st, &t.label, &snap, err, up_ran,
        )),
    }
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
    if semver_of(pending).is_some() {
        format!("fpostctl update --to {pending}")
    } else {
        format!("fpostctl update --image {pending}")
    }
}

/// What to do about the update to `pending` that did not finish.
pub(crate) fn unfinished(pending: &str, st: &RunState) -> String {
    let finish = finish_command(pending);
    match &st.last_update_snapshot {
        Some(snap) => format!(
            "an update to {pending} did not finish: run `fpostctl rollback` to put back \
             snapshot {snap}, or `{finish}` to finish it"
        ),
        None => format!(
            "an update to {pending} did not finish and no snapshot was recorded: \
             `fpostctl restore` puts back a snapshot"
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
        CtlError::Failed(format!(
            "the running version {running} is not a release; --check cannot compare it"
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
            Some(v) => ctx
                .ui
                .info(&format!("{v} is available (running {running})")),
            None => ctx.ui.info(&format!("{running} is the newest version")),
        }
    }
    Ok(newest.map_or(UpToDate, Available))
}

/// Free disk for the snapshot and a configuration without errors.
fn preflight(ctx: &Ctx, data: &Path) -> Result<()> {
    let need = snapshot::bytes_to_copy(ctx.r, data)?;
    let free = snapshot::free_bytes(ctx.r, &ctx.dir)?;
    if free < need + HEADROOM {
        return Err(CtlError::Failed(format!(
            "not enough free disk space for the snapshot: {} free, it needs {} plus 1.0 GiB; \
             nothing was changed",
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
        return Err(CtlError::Failed(format!(
            "the configuration check failed, nothing was changed (`fpostctl config check` \
             shows the details):\n  {}",
            errors.join("\n  ")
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
) -> std::result::Result<String, (CtlError, Stage)> {
    let step = ctx.ui.step_start("Write configuration");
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

    let step = ctx.ui.step_start("Restart");
    if let Err(err) = c.up() {
        ctx.ui.step_fail(step, "");
        return Err((err, Stage::NotStarted { up_ran: true }));
    }
    ctx.ui.step_ok(step, "");
    c.wait_healthy(APP, ctx.ui)
        .map_err(|e| (e, Stage::Started { logs_shown: true }))?;

    wait_for_hosts(ctx.r, ctx.ui, names, proxy).map_err(|bad| {
        (
            CtlError::Failed(format!("health check failed: {bad}")),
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
    ctx.ui.warn(&format!("The update to {label} failed: {err}"));
    let msg = err.to_string();
    let reason = msg.lines().next().unwrap_or_default();
    let step = ctx.ui.step_start("Putting back the configuration");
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
        return CtlError::Failed(format!(
            "the update to {label} failed ({reason}), and putting back the configuration of \
             {old} failed too: {e}\nThe data was not touched by fpostctl. Run `fpostctl \
             rollback` to put back snapshot {} (configuration and data); `fpostctl status` \
             shows what runs.",
            snap.name
        ));
    }
    file.state = Some(before.clone());
    let saved = match file.save(&ctx.dir) {
        Ok(()) => String::new(),
        Err(e) => format!(" fpostctl.toml could not record it: {e}."),
    };
    CtlError::Failed(format!(
        "the update to {label} failed ({reason}). Only the configuration was put back; the \
         data was not touched: {old} is running.{saved} Snapshot {} was kept.",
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
    ctx.ui.warn(&format!("The update to {label} failed: {err}"));
    if !logs_shown {
        show_logs(ctx, c);
    }
    ctx.ui.info(&format!(
        "Rolling back to {old} with snapshot {}, without asking: it was taken seconds ago.",
        snap.name
    ));
    let msg = err.to_string();
    let reason = msg.lines().next().unwrap_or_default();
    match rollback::restore_last(ctx, true) {
        Ok(None) => CtlError::Failed(format!(
            "the update to {label} failed ({reason}). It was rolled back: {old} is running again \
             with the data and configuration of snapshot {}.",
            snap.name
        )),
        Ok(Some(bad)) => CtlError::Failed(format!(
            "the update to {label} failed ({reason}). It was rolled back to the data and \
             configuration of snapshot {}: the app is healthy again, but {bad}.",
            snap.name
        )),
        Err(e) => CtlError::Failed(format!(
            "the update to {label} failed ({reason}), and the automatic rollback failed too, so \
             the blog may be down: {e}\nThe snapshot of {old} is in {}. Run `fpostctl rollback` \
             to try again; `fpostctl status` shows what runs.",
            snap.path.display()
        )),
    }
}

/// The last log lines of the app, for an update that failed.
fn show_logs(ctx: &mut Ctx, c: &Compose) {
    match c.logs(APP, LOG_LINES) {
        Ok(text) => {
            ctx.ui
                .info(&format!("Last {LOG_LINES} log lines of {APP}:"));
            for l in text.trim_end().lines() {
                ctx.ui.raw(l);
            }
        }
        Err(e) => ctx.ui.warn(&format!("logs unavailable: {e}")),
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
    ctx.ui
        .warn(&format!("Finishing the update to {label} failed: {err}"));
    if !logs_shown {
        show_logs(ctx, c);
    }
    let msg = err.to_string();
    let reason = msg.lines().next().unwrap_or_default();
    let prev = before
        .previous_version
        .as_deref()
        .unwrap_or(&before.version);
    CtlError::Failed(format!(
        "The update to {label} did not finish and the new version is not healthy: {reason}. \
         Nothing was put back. To go back to {prev}, run `fpostctl rollback`: it puts back \
         snapshot {} from {}; everything written since then is lost.",
        snap.name,
        rollback::taken_at(&snap.name)
    ))
}
