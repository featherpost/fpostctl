//! `init`: the guided set-up of a new deployment. It saves its progress after each step, so a
//! run that stopped half-way can continue, and it never replaces an existing `.env` value
//! that was not asked for (above all `SESSION_SECRET`) or touches the data folder's content.

pub(crate) mod ask;
mod docker_setup;
mod existing;
mod files;
mod probe;
#[cfg(test)]
mod tests;

use std::path::Path;

use self::ask::{ask_answers, ask_quick};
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
use crate::i18n::{self, Lang};
use crate::release;
use crate::runner::cmd;
use crate::state::{CtlFile, InitAnswers, RunState};
use crate::templates::proxy_requirements;
use crate::types::{Channel, Proxy};
use crate::ui::Ui;

/// How many steps there are, numbered from 1; `init_step` is the last one finished.
const STEPS: u8 = 7;

/// The name of the step after `done`.
fn next_step_name(done: u8) -> String {
    match done {
        0 => t!(en: "questions", vi: "câu hỏi"),
        1 => t!(en: "checks", vi: "kiểm tra máy"),
        2 => t!(en: "version", vi: "chọn phiên bản"),
        3 => t!(en: "files", vi: "ghi tệp"),
        4 => t!(en: "data folder", vi: "thư mục dữ liệu"),
        5 => t!(en: "start", vi: "khởi động"),
        _ => t!(en: "finish", vi: "kết thúc"),
    }
}

/// `explicit_dir`: the folder was named with `--dir`, so only that folder is searched for a
/// blog that is already there.
pub fn run(ctx: &mut Ctx, force: bool, explicit_dir: bool) -> Result<()> {
    if ctx.dry_run {
        return Err(CtlError::Usage(t!(
            en: "init has no --dry-run",
            vi: "init không có --dry-run"
        )));
    }
    refuse_if_done(std::slice::from_ref(&ctx.dir))?;
    if !ctx.ui.can_prompt() {
        return Err(CtlError::Usage(t!(
            en: "init needs a terminal: run it in an interactive shell",
            vi: "init cần một terminal: hãy tự gõ lệnh này trong terminal"
        )));
    }
    let sudo_user = std::env::var("SUDO_USER").ok();
    let search = Search::new(
        ctx.r,
        &ctx.dir,
        explicit_dir,
        sudo_user.as_deref(),
        Path::new(SYSTEM_DIR),
    );
    let ask_lang = i18n::from_env().is_none();
    flow(
        ctx,
        force,
        ask_lang,
        &search,
        &mut Terminal,
        &Machine::here(),
    )
}

/// `ask_lang`: `FPOSTCTL_LANG` does not give the language, so the chosen folder or the person
/// does.
fn flow(
    ctx: &mut Ctx,
    force: bool,
    ask_lang: bool,
    search: &Search,
    ask: &mut dyn Ask,
    machine: &Machine,
) -> Result<()> {
    if ask_lang {
        match saved_language(&ctx.dir) {
            Some(lang) => i18n::set(lang),
            None => ask_language(ctx.ui, ask)?,
        }
    }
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
            let (dir, list) = (ctx.dir.display(), theirs.join(", "));
            return Err(CtlError::Usage(t!(
                en: "{dir} already has {list}, not written by fpostctl (there is no fpostctl.toml): move it away, or run `fpostctl init --force` to replace it",
                vi: "{dir} đã có {list} không phải do fpostctl tạo (không có fpostctl.toml): hãy chuyển đi chỗ khác, hoặc chạy `fpostctl init --force` để thay thế"
            )));
        }
    }
    ctx.ui
        .intro(&t!(en: "Featherpost init", vi: "Cài đặt Featherpost"));
    let prev = existing.as_ref().and_then(|f| f.answers.clone());
    let stopped = existing
        .as_ref()
        .and_then(|f| f.init_step)
        .filter(|_| prev.is_some())
        .map(|s| s.min(STEPS - 1));
    let done = match stopped {
        Some(step) if !force => {
            let (next, name) = (step + 1, next_step_name(step));
            let labels = [
                t!(
                    en: "Continue from step {next} ({name})",
                    vi: "Làm tiếp từ bước {next} ({name})"
                ),
                t!(
                    en: "Start over (keeps .env values and the data folder)",
                    vi: "Làm lại từ đầu (giữ các giá trị trong .env và thư mục dữ liệu)"
                ),
                t!(en: "Quit", vi: "Thoát"),
            ];
            let prompt = t!(
                en: "init stopped after step {step} of {STEPS}",
                vi: "Lần cài trước dừng sau bước {step}/{STEPS}"
            );
            match ask.choose(ctx.ui, &prompt, &labels.each_ref().map(String::as_str))? {
                0 => step,
                1 => 0,
                _ => {
                    ctx.ui
                        .outro_ok(&t!(en: "Nothing changed", vi: "Không có gì thay đổi"));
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
        _ if wants_quick(ctx.ui, ask)? => ask_quick(ctx, ask, prev.as_ref())?,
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
        lang: Some(i18n::lang()),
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
                CtlError::Failed(t!(
                    en: ".env has no FEATHERPOST_VERSION: run `fpostctl init --force` to start over",
                    vi: ".env không có FEATHERPOST_VERSION: chạy `fpostctl init --force` để làm lại từ đầu"
                ))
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
    let dir = ctx.dir.display();
    ctx.ui.outro_ok(&t!(
        en: "Featherpost {version} is set up in {dir}",
        vi: "Đã cài xong Featherpost {version} ở {dir}"
    ));
    Ok(())
}

/// The language in the folder's `fpostctl.toml`. A file that cannot be read has none here:
/// the search for a blog reports it.
fn saved_language(dir: &Path) -> Option<Lang> {
    CtlFile::load(dir).ok().flatten()?.lang
}

/// Asks for the language and uses it from here on. The current one comes first, so Enter
/// keeps it. The question is the same in both languages.
fn ask_language(ui: &mut Ui, ask: &mut dyn Ask) -> Result<()> {
    let (vi, en) = ((Lang::Vi, "Tiếng Việt"), (Lang::En, "English"));
    let list = match i18n::lang() {
        Lang::Vi => [vi, en],
        Lang::En => [en, vi],
    };
    let pick = ask.choose(ui, "Ngôn ngữ / Language", &list.map(|(_, name)| name))?;
    i18n::set(list[pick].0);
    Ok(())
}

/// Whether to ask only what a Quick set-up needs.
fn wants_quick(ui: &mut Ui, ask: &mut dyn Ask) -> Result<bool> {
    let labels = [
        t!(
            en: "Quick: one domain, automatic HTTPS (recommended)",
            vi: "Nhanh: 1 tên miền, tự lo HTTPS (khuyên dùng)"
        ),
        t!(
            en: "Custom: three domains, your own proxy, Docker network...",
            vi: "Tùy chỉnh: 3 tên miền, proxy riêng, Docker network..."
        ),
    ];
    let question = t!(en: "How do you want to install?", vi: "Bạn muốn cài thế nào?");
    Ok(ask.choose(ui, &question, &labels.each_ref().map(String::as_str))? == 0)
}

/// The deployment folder, or an error that names it and how to pick another.
fn create_deployment_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| {
        let (dir, variable) = (dir.display(), crate::dir::DIR_ENV);
        CtlError::Failed(t!(
            en: "cannot create the deployment folder {dir}: {e}. Create it and give it to this user (sudo mkdir -p {dir} && sudo chown $USER: {dir}), or use another folder with --dir or {variable}",
            vi: "không tạo được thư mục cài đặt {dir}: {e}. Hãy tạo thư mục và giao cho người dùng này (sudo mkdir -p {dir} && sudo chown $USER: {dir}), hoặc chọn thư mục khác bằng --dir hoặc {variable}"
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
        let version = &r.version;
        ctx.ui
            .info(&t!(en: "Version {version}", vi: "Phiên bản {version}"));
        return Ok((r.version.to_string(), Channel::Stable));
    }
    let r = release::pick(&list, Channel::Rc, None)?;
    let version = &r.version;
    ctx.ui.warn(&t!(
        en: "no stable release yet: using release candidate {version} and following the rc channel",
        vi: "chưa có bản ổn định: dùng bản thử nghiệm {version} và theo kênh rc"
    ));
    Ok((r.version.to_string(), Channel::Rc))
}

/// Step 6: pull, start, wait for health, then ask each host.
fn start(ctx: &mut Ctx, env: &EnvFile, a: &InitAnswers) -> Result<()> {
    if let (Some(name), true) = (&a.network, a.network_new) {
        create_network(ctx, name, a.network_subnet.as_deref())?;
    }
    let c = Compose::new(ctx.r, &ctx.dir);
    let step = ctx.ui.step_start(&t!(
        en: "Pulling the Featherpost image",
        vi: "Đang tải Featherpost"
    ));
    let pulled = c.pull(APP);
    finish_step(ctx.ui, step, pulled)?;
    let step = ctx.ui.step_start(&t!(
        en: "Starting the containers",
        vi: "Đang khởi động các container"
    ));
    let up = c.up();
    finish_step(ctx.ui, step, up)?;
    c.wait_healthy(APP, ctx.ui)?;
    for h in check_hosts(ctx.r, &hosts(env, a.mode), a.proxy) {
        let (host, detail) = (&h.host, &h.detail);
        if h.ok {
            ctx.ui.info(&t!(
                en: "{host} answers: {detail}",
                vi: "{host} đã trả lời: {detail}"
            ));
        } else {
            ctx.ui.warn(&t!(
                en: "{host} does not answer yet ({detail}); certificates can take a minute. Check later with `fpostctl config check`",
                vi: "{host} chưa trả lời ({detail}); lấy chứng chỉ HTTPS có thể mất một phút. Kiểm tra lại sau bằng `fpostctl config check`"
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
        ctx.ui.info(&t!(
            en: "Network {name} is already there",
            vi: "Đã có sẵn Docker network {name}"
        ));
        return Ok(());
    }
    let step = ctx.ui.step_start(&t!(
        en: "Creating the Docker network {name}",
        vi: "Đang tạo Docker network {name}"
    ));
    let mut args = vec!["network", "create"];
    if let Some(s) = subnet {
        args.extend(["--subnet", s]);
    }
    args.push(name);
    let out = ctx.r.run(&cmd("docker", &args))?;
    if out.code != 0 {
        ctx.ui.step_fail(step, "");
        let (code, said) = (out.code, out.stderr.trim());
        return Err(CtlError::Failed(t!(
            en: "cannot create the Docker network {name} (exit {code}): {said}",
            vi: "không tạo được Docker network {name} (mã thoát {code}): {said}"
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
        ctx.ui.info(&t!(
            en: "Next: open the admin set-up link from the logs:",
            vi: "Tiếp theo: mở đường dẫn tạo tài khoản admin có trong dòng log này:"
        ));
        ctx.ui.raw(line.trim());
        ctx.ui.info(&t!(
            en: "or create the first admin with: fpostctl run -- create-admin --username <you>",
            vi: "hoặc tạo tài khoản admin đầu tiên bằng: fpostctl run -- create-admin --username <tên>"
        ));
    } else {
        ctx.ui.info(&t!(
            en: "Next: create the first admin with: fpostctl run -- create-admin --username <you>",
            vi: "Tiếp theo: tạo tài khoản admin đầu tiên bằng: fpostctl run -- create-admin --username <tên>"
        ));
    }
    if answers.proxy == Proxy::None {
        let compose = std::fs::read_to_string(ctx.dir.join("docker-compose.yml"))?;
        ctx.ui.info(&t!(
            en: "Your reverse proxy must do this:",
            vi: "Reverse proxy của bạn phải làm những việc sau:"
        ));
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
