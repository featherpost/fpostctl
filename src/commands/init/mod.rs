//! `init`: the guided set-up of a new deployment. It saves its progress after each step, so a
//! run that stopped half-way can continue, and it never replaces an existing `.env` value
//! (above all `SESSION_SECRET`) or touches the data folder's content.

mod ask;
mod docker_setup;
mod existing;
mod files;
mod probe;
#[cfg(test)]
mod tests;

use std::path::Path;

use self::ask::ask_answers;
use self::docker_setup::{Machine, ensure_docker};
use self::existing::{Search, in_docker, refusal, refuse_if_done};
use self::files::{data_folder, write_files};
use self::probe::checks;
use super::{Ask, Ctx, Terminal, hosts};
use crate::dir::SYSTEM_DIR;
use crate::dns::DnsOutcome;
use crate::docker::{APP, Compose};
use crate::envfile::EnvFile;
use crate::error::{CtlError, Result};
use crate::health::check_hosts;
use crate::release;
use crate::runner::cmd;
use crate::state::{CtlFile, InitAnswers, RunState};
use crate::templates::proxy_requirements;
use crate::types::{Channel, Proxy};
use crate::ui::Ui;

/// The steps, numbered from 1; `init_step` is the last one finished.
const STEPS: [&str; 7] = [
    "questions",
    "checks",
    "version",
    "files",
    "data folder",
    "start",
    "finish",
];

/// `explicit_dir`: the folder was named with `--dir`, so only that folder is searched for a
/// blog that is already there.
pub fn run(ctx: &mut Ctx, force: bool, explicit_dir: bool) -> Result<()> {
    if ctx.dry_run {
        return Err(CtlError::Usage("init has no --dry-run".into()));
    }
    refuse_if_done(std::slice::from_ref(&ctx.dir))?;
    if !ctx.ui.can_prompt() {
        return Err(CtlError::Usage(
            "init needs a terminal: run it in an interactive shell".into(),
        ));
    }
    let sudo_user = std::env::var("SUDO_USER").ok();
    let search = Search::new(
        ctx.r,
        &ctx.dir,
        explicit_dir,
        sudo_user.as_deref(),
        Path::new(SYSTEM_DIR),
    );
    flow(ctx, force, &search, &mut Terminal, &Machine::here())
}

fn flow(
    ctx: &mut Ctx,
    force: bool,
    search: &Search,
    ask: &mut dyn Ask,
    machine: &Machine,
) -> Result<()> {
    if let Some(dir) = refuse_if_done(&search.folders)?
        && dir != ctx.dir
    {
        let shown = dir.display();
        ctx.ui.info(&t!(
            en: "An init that did not finish is in {shown}: going on in that folder",
            vi: "Có lần cài chưa xong ở {shown}: làm tiếp ở thư mục đó"
        ));
        ctx.dir = dir;
    }
    let existing = CtlFile::load(&ctx.dir)?;
    // Files fpostctl did not write (no fpostctl.toml yet) are replaced only with --force.
    if existing.is_none() && !force {
        let theirs: Vec<&str> = ["docker-compose.yml", "Caddyfile.single", "Caddyfile.split"]
            .into_iter()
            .filter(|f| ctx.dir.join(f).exists())
            .collect();
        if !theirs.is_empty() {
            return Err(CtlError::Usage(format!(
                "{} already has {}, not written by fpostctl (there is no fpostctl.toml): move \
                 it away, or run `fpostctl init --force` to replace it",
                ctx.dir.display(),
                theirs.join(", ")
            )));
        }
    }
    ctx.ui.intro("Featherpost init");
    let prev = existing.as_ref().and_then(|f| f.answers.clone());
    let stopped = existing
        .as_ref()
        .and_then(|f| f.init_step)
        .filter(|_| prev.is_some())
        .map(|s| s.min(STEPS.len() as u8 - 1));
    let done = match stopped {
        Some(step) if !force => {
            let cont = format!(
                "Continue from step {} ({})",
                step + 1,
                STEPS[usize::from(step)]
            );
            let labels = [
                cont.as_str(),
                "Start over (keeps .env values and the data folder)",
                "Quit",
            ];
            let prompt = format!("init stopped after step {step} of {}", STEPS.len());
            match ask.choose(ctx.ui, &prompt, &labels)? {
                0 => step,
                1 => 0,
                _ => {
                    ctx.ui.outro_ok("Nothing changed");
                    return Ok(());
                }
            }
        }
        _ => 0,
    };

    // Also when an init resumes: Docker may have stopped or gone since.
    ensure_docker(ctx, ask, machine)?;
    // Only now: Docker may have been off before.
    if search.containers
        && let Some(found) = in_docker(ctx.r, &ctx.dir)
    {
        return Err(refusal(&found));
    }
    let answers = match (&prev, done) {
        (Some(a), 1..) => a.clone(),
        _ => ask_answers(ctx, ask, prev.as_ref())?,
    };
    create_deployment_dir(&ctx.dir)?;
    let mut file = CtlFile {
        proxy: answers.proxy,
        mode: answers.mode,
        channel: existing.as_ref().map_or(Channel::Stable, |f| f.channel),
        keep_snapshots: existing.as_ref().map_or(5, |f| f.keep_snapshots),
        publish: answers.publish.clone(),
        network: answers.network.clone(),
        lang: existing.as_ref().and_then(|f| f.lang),
        init_step: Some(done.max(1)),
        answers: Some(answers.clone()),
        state: None,
    };
    file.save(&ctx.dir)?;

    if done < 2 {
        if checks(ctx, ask, &answers)? == DnsOutcome::Quit {
            let dir = std::path::absolute(&ctx.dir)?;
            let dir = dir.display();
            ctx.ui.outro_ok(&t!(
                en: "Stopped here, your answers are saved. To continue: `fpostctl init --dir {dir}`",
                vi: "Đã dừng, các câu trả lời đã được lưu. Để làm tiếp: `fpostctl init --dir {dir}`"
            ));
            return Ok(());
        }
        progress(&mut file, &ctx.dir, 2)?;
    }
    let version = if done < 4 {
        let (rel, channel) = pick_version(ctx)?;
        file.channel = channel;
        progress(&mut file, &ctx.dir, 3)?;
        rel
    } else {
        crate::commands::read_env(&ctx.dir)?
            .get("FEATHERPOST_VERSION")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                CtlError::Failed(
                    ".env has no FEATHERPOST_VERSION: run `fpostctl init --force` to start over"
                        .into(),
                )
            })?
    };
    let tag = format!("v{version}");
    if done < 4 {
        write_files(ctx, &answers, &version, &tag)?;
        progress(&mut file, &ctx.dir, 4)?;
    }
    let env = crate::commands::read_env(&ctx.dir)?;
    if done < 5 {
        data_folder(ctx, &env)?;
        progress(&mut file, &ctx.dir, 5)?;
    }
    if done < 6 {
        start(ctx, &env, &answers)?;
        progress(&mut file, &ctx.dir, 6)?;
    }
    file.init_step = None;
    file.answers = None;
    file.state = Some(RunState {
        version: version.clone(),
        previous_version: None,
        last_update_snapshot: None,
        image: None,
        pending_version: None,
    });
    file.save(&ctx.dir)?;
    next_steps(ctx, &answers)?;
    ctx.ui.outro_ok(&format!(
        "Featherpost {version} is set up in {}",
        ctx.dir.display()
    ));
    Ok(())
}

/// The deployment folder, or an error that names it and how to pick another.
fn create_deployment_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| {
        CtlError::Failed(format!(
            "cannot create the deployment folder {}: {e}. Create it and give it to this user \
             (sudo mkdir -p {0} && sudo chown $USER: {0}), or use another folder with --dir \
             or {}",
            dir.display(),
            crate::dir::DIR_ENV
        ))
    })
}

fn progress(file: &mut CtlFile, dir: &Path, step: u8) -> Result<()> {
    file.init_step = Some(step);
    file.save(dir)
}

/// Step 3: the newest stable release, or the newest release candidate when there is none.
fn pick_version(ctx: &mut Ctx) -> Result<(String, Channel)> {
    let list = release::list(ctx.r)?;
    if let Ok(r) = release::pick(&list, Channel::Stable, None) {
        ctx.ui.info(&format!("Version {}", r.version));
        return Ok((r.version.to_string(), Channel::Stable));
    }
    let r = release::pick(&list, Channel::Rc, None)?;
    ctx.ui.warn(&format!(
        "no stable release yet: using release candidate {} and following the rc channel",
        r.version
    ));
    Ok((r.version.to_string(), Channel::Rc))
}

/// Step 6: pull, start, wait for health, then ask each host.
fn start(ctx: &mut Ctx, env: &EnvFile, a: &InitAnswers) -> Result<()> {
    if let (Some(name), true) = (&a.network, a.network_new) {
        create_network(ctx, name, a.network_subnet.as_deref())?;
    }
    let c = Compose::new(ctx.r, &ctx.dir);
    let step = ctx.ui.step_start("Pulling the Featherpost image");
    let pulled = c.pull(APP);
    finish_step(ctx.ui, step, pulled)?;
    let step = ctx.ui.step_start("Starting the containers");
    let up = c.up();
    finish_step(ctx.ui, step, up)?;
    c.wait_healthy(APP, ctx.ui)?;
    for h in check_hosts(ctx.r, &hosts(env, a.mode), a.proxy) {
        if h.ok {
            ctx.ui.info(&format!("{} answers: {}", h.host, h.detail));
        } else {
            ctx.ui.warn(&format!(
                "{} does not answer yet ({}); certificates can take a minute. \
                 Check later with `fpostctl config check`",
                h.host, h.detail
            ));
        }
    }
    Ok(())
}

/// The new network of the answers, unless it is already there (an init that resumes).
fn create_network(ctx: &mut Ctx, name: &str, subnet: Option<&str>) -> Result<()> {
    let there = ctx
        .r
        .run(&cmd(
            "docker",
            &["network", "inspect", "--format", "{{.Name}}", name],
        ))
        .is_ok_and(|o| o.code == 0);
    if there {
        ctx.ui.info(&format!("Network {name} is already there"));
        return Ok(());
    }
    let step = ctx
        .ui
        .step_start(&format!("Creating the Docker network {name}"));
    let mut args = vec!["network", "create"];
    if let Some(s) = subnet {
        args.extend(["--subnet", s]);
    }
    args.push(name);
    let out = ctx.r.run(&cmd("docker", &args))?;
    if out.code != 0 {
        ctx.ui.step_fail(step, "");
        return Err(CtlError::Failed(format!(
            "cannot create the Docker network {name} (exit {}): {}",
            out.code,
            out.stderr.trim()
        )));
    }
    ctx.ui.step_ok(step, subnet.unwrap_or(""));
    Ok(())
}

fn finish_step(ui: &mut Ui, step: crate::ui::StepId, res: Result<()>) -> Result<()> {
    match res {
        Ok(()) => {
            ui.step_ok(step, "");
            Ok(())
        }
        Err(err) => {
            ui.step_fail(step, "");
            Err(err)
        }
    }
}

/// Step 7: how to create the first admin, and for no proxy what the proxy must do.
fn next_steps(ctx: &mut Ctx, answers: &InitAnswers) -> Result<()> {
    let logs = Compose::new(ctx.r, &ctx.dir)
        .logs(APP, 200)
        .unwrap_or_default();
    if let Some(line) = logs.lines().find(|l| l.contains("/admin/setup?token=")) {
        ctx.ui
            .info("Next: open the admin set-up link from the logs:");
        ctx.ui.raw(line.trim());
        ctx.ui
            .info("or create the first admin with: fpostctl run -- create-admin --username <you>");
    } else {
        ctx.ui.info(
            "Next: create the first admin with: fpostctl run -- create-admin --username <you>",
        );
    }
    if answers.proxy == Proxy::None {
        let compose = std::fs::read_to_string(ctx.dir.join("docker-compose.yml"))?;
        ctx.ui.info("Your reverse proxy must do this:");
        ctx.ui.raw(
            proxy_requirements(
                &compose,
                &answers.publish,
                answers.network.as_deref(),
                &crate::templates::compose_project(&ctx.dir),
            )
            .trim_end(),
        );
    }
    Ok(())
}
