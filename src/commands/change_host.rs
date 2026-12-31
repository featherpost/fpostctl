//! `change-host`: gives a running blog other host names, or moves it between one name
//! (`single`) and three (`split`). Everything is worked out before the first file is written,
//! and when the blog does not answer afterwards, the old files come back.

use std::path::{Path, PathBuf};

use serde_json::json;

use super::init::ask::{ask_host, normalise_host, valid_host};
use super::init::{FIRST_ANSWER_WAIT, finish_step};
use super::rollback::custom_image;
use super::{
    Answered, Ask, Ctx, Terminal, hosts, read_env, refuse_unreadable_caddyfile, update,
    wait_for_hosts, wait_for_hosts_within,
};
use crate::address::{
    self, Addresses, OldAddress, redirects_by_hand, with_current_redirects, with_redirects,
};
use crate::caddy::Change;
use crate::dns::{self, DnsOutcome, NoPrompt};
use crate::docker::{APP, Compose};
use crate::envfile::{EnvFile, PORTFOLIO_HOST, write_private};
use crate::error::{CtlError, Result};
use crate::files;
use crate::health::check_hosts;
use crate::release;
use crate::shown;
use crate::snapshot::caddyfile_in;
use crate::state::{self, CHANGE_DIR, CtlFile};
use crate::templates::{compose_project, diff, embedded_caddyfile, proxy_requirements};
use crate::types::{DeployMode, Proxy};
use crate::ui::{Mode, Ui};

#[cfg(test)]
mod tests;
mod undo;

/// The bundled proxy's Compose service.
const CADDY: &str = "caddy";

/// The command line of `change-host`.
#[derive(Clone, Default, Debug)]
pub struct Args {
    pub mode: Option<DeployMode>,
    pub public_host: Option<String>,
    pub admin_host: Option<String>,
    pub pages_host: Option<String>,
    pub skip_dns_check: bool,
    pub replace_caddyfile: bool,
    pub forget_redirects: bool,
}

impl Args {
    fn names_an_address(&self) -> bool {
        self.mode.is_some()
            || self.public_host.is_some()
            || self.admin_host.is_some()
            || self.pages_host.is_some()
    }
}

/// A question to the operator; injected so tests can read and answer it.
type Confirm<'c> = dyn FnMut(&mut Ui, &str) -> Result<bool> + 'c;

/// What a change writes, worked out before anything is written.
struct Plan {
    before: Addresses,
    after: Addresses,
    env: String,
    file: CtlFile,
    /// The bundled Caddy's file: where, and its new text.
    caddyfile: Option<(PathBuf, String)>,
    /// The Caddyfile that is no longer used after a change of mode.
    unused: Option<PathBuf>,
    /// The files as they were read, `None` for one that is not there.
    seen: Vec<(PathBuf, Option<Vec<u8>>)>,
}

impl Plan {
    /// The names the blog did not have before.
    fn new_names(&self) -> Vec<String> {
        not_in(&self.after, &self.before)
    }

    /// The names the blog gives up.
    fn given_up(&self) -> Vec<String> {
        not_in(&self.before, &self.after)
    }
}

/// The names of `a` that `b` does not have.
fn not_in(a: &Addresses, b: &Addresses) -> Vec<String> {
    let b = b.live();
    a.live()
        .into_iter()
        .filter(|host| !b.contains(host))
        .map(str::to_string)
        .collect()
}

pub fn run(ctx: &mut Ctx, a: &Args) -> Result<()> {
    let mut terminal = Terminal;
    let ask: Option<&mut dyn Ask> = if ctx.ui.can_prompt() {
        Some(&mut terminal)
    } else {
        None
    };
    flow(ctx, a, ask, &mut |ui, q| ui.confirm(q, false))
}

/// `ask`: `None` when nobody can answer.
fn flow(
    ctx: &mut Ctx,
    a: &Args,
    mut ask: Option<&mut dyn Ask>,
    confirm: &mut Confirm,
) -> Result<()> {
    // First: the change that did not finish may have left any of the files damaged.
    if undo::is_there(&ctx.dir) {
        ctx.ui.warn(&t!(
            en: "an earlier change of the blog's address did not finish",
            vi: "lần đổi tên miền trước chưa xong"
        ));
        if ctx.dry_run {
            ctx.ui.info(&t!(
                en: "dry run: nothing is changed. Without --dry-run, the old addresses are put back first",
                vi: "chạy thử: không có gì thay đổi. Khi chạy thật, các tên miền cũ được đưa lại trước"
            ));
            if ctx.ui.mode == Mode::Json {
                let value = json!({ "changed": false, "dry_run": true, "unfinished": true });
                ctx.ui.json(&value);
            }
            return Ok(());
        }
        continue_putting_back(ctx)?;
    }
    let file = state::require(&ctx.dir)?;
    if let Some(st) = &file.state
        && let Some(pending) = &st.pending_version
    {
        return Err(CtlError::Usage(update::unfinished(pending, st)));
    }

    let env = read_env(&ctx.dir)?;
    let before = Addresses::from_env(&env, file.mode);
    if before.public.is_empty() {
        return Err(CtlError::Usage(t!(
            en: ".env has no PUBLIC_HOST: run `{config_check}`",
            vi: ".env không có PUBLIC_HOST: hãy chạy `{config_check}`",
            config_check = shown::command("config check")
        )));
    }
    let after = if a.forget_redirects && !a.names_an_address() {
        before.clone()
    } else {
        choose(ctx.ui, a, reborrow(&mut ask), &before, &env)?
    };
    if after == before && !a.forget_redirects {
        nothing_to_change(ctx, &after, &file.old_addresses);
        return Ok(());
    }
    ctx.ui
        .intro(&t!(en: "Change the blog's address", vi: "Đổi tên miền"));
    let can_ask = ask.is_some();
    let Some(plan) = plan(ctx, a, &file, &env, before, after, can_ask, confirm)? else {
        nothing_changed(ctx, &file, &env);
        return Ok(());
    };
    if plan.after == plan.before
        && plan.file == file
        && plan
            .caddyfile
            .as_ref()
            .is_none_or(|(path, text)| plan.reads(path, text))
    {
        nothing_to_change(ctx, &plan.after, &file.old_addresses);
        return Ok(());
    }

    show(ctx, a, &plan, &env)?;
    if ctx.dry_run {
        ctx.ui.info(&t!(
            en: "dry run: nothing is changed",
            vi: "chạy thử: không có gì thay đổi"
        ));
        if ctx.ui.mode == Mode::Json {
            let mut value = result(&plan.after, &plan.file.old_addresses, false, &[]);
            value["dry_run"] = true.into();
            ctx.ui.json(&value);
        }
        return Ok(());
    }
    let question = t!(
        en: "Make these changes now? The blog is offline for a short moment.",
        vi: "Thay đổi ngay bây giờ? Blog sẽ tạm ngừng trong chốc lát."
    );
    if !confirm(ctx.ui, &question)? {
        nothing_changed(ctx, &file, &env);
        return Ok(());
    }

    // Without Docker, neither the change nor putting it back would work.
    Compose::new(ctx.r, &ctx.dir).health(APP).map_err(|e| {
        CtlError::Failed(t!(
            en: "{e}\nNothing was changed",
            vi: "{e}\nChưa có gì thay đổi"
        ))
    })?;
    if file.proxy == Proxy::Caddy {
        refuse_unreadable_caddyfile(ctx, &env, Change::default())?;
    }
    let new = plan.new_names();
    // The names to go on with although nobody knows where they point.
    let skipped = if file.proxy == Proxy::None || new.is_empty() {
        Vec::new()
    } else if a.skip_dns_check {
        new
    } else {
        let skipped = match dns::wait(ctx.r, ctx.ui, reborrow(&mut ask), &new, NoPrompt::Fail)? {
            DnsOutcome::Ready => Vec::new(),
            DnsOutcome::Skipped(names) => names,
            DnsOutcome::Quit => {
                nothing_changed(ctx, &file, &env);
                return Ok(());
            }
        };
        // That can take hours, in which the owner may have edited a file.
        if file.proxy == Proxy::Caddy {
            refuse_unreadable_caddyfile(ctx, &env, Change::default())?;
        }
        skipped
    };
    plan.check_unchanged(&ctx.dir)?;
    let paths: Vec<PathBuf> = plan.seen.iter().map(|(path, _)| path.clone()).collect();
    undo::save(&ctx.dir, &paths).map_err(|e| {
        CtlError::Failed(t!(
            en: "cannot save the current files in {CHANGE_DIR}: {e}. Nothing was changed",
            vi: "không lưu được các tệp hiện tại vào {CHANGE_DIR}: {e}. Chưa có gì thay đổi"
        ))
    })?;
    match switch(ctx, &plan, &skipped) {
        Ok(unknown) => finish(ctx, &plan, &unknown),
        Err(err) => Err(undo_change(ctx, &err)),
    }
}

/// `ask` for one call, so that it can be used again.
fn reborrow<'a>(ask: &'a mut Option<&mut dyn Ask>) -> Option<&'a mut dyn Ask> {
    match ask {
        Some(ask) => Some(&mut **ask),
        None => None,
    }
}

/// The `--json` output.
fn result(
    now: &Addresses,
    old: &[OldAddress],
    changed: bool,
    skipped: &[String],
) -> serde_json::Value {
    json!({
        "mode": now.mode,
        "public_host": now.public,
        "admin_host": now.admin,
        "pages_host": now.pages,
        "changed": changed,
        "old_addresses": old,
        "skipped": skipped,
        "here_only": [],
    })
}

fn nothing_to_change(ctx: &mut Ctx, now: &Addresses, old: &[OldAddress]) {
    if ctx.ui.mode == Mode::Json {
        ctx.ui.json(&result(now, old, false, &[]));
    }
    ctx.ui.outro_ok(&t!(
        en: "The blog has these addresses already: nothing to change",
        vi: "Blog đã dùng đúng các tên miền này: không cần đổi gì"
    ));
}

/// The operator said no, or wants to go on another time.
fn nothing_changed(ctx: &mut Ctx, file: &CtlFile, env: &EnvFile) {
    if ctx.ui.mode == Mode::Json {
        let now = Addresses::from_env(env, file.mode);
        ctx.ui.json(&result(&now, &file.old_addresses, false, &[]));
    }
    ctx.ui
        .outro(&t!(en: "Nothing was changed", vi: "Chưa có gì thay đổi"));
}

/// Second labels under which countries register names, as in `example.com.vn`.
const REGISTRY_LABELS: &[&str] = &[
    "ac", "ai", "biz", "co", "com", "edu", "gen", "go", "gob", "gov", "id", "info", "int", "io",
    "ltd", "me", "mil", "name", "ne", "net", "nom", "or", "org", "plc", "pro", "sch", "web",
];

/// A suggestion for the name of the admin or the pages: beside the blog's name when that is a
/// name below its owner's domain, else below it.
fn suggested(name: &str, public: &str) -> String {
    let labels: Vec<&str> = public.split('.').collect();
    let below_a_domain = match labels[..] {
        [_, second, last] => last.len() != 2 || !REGISTRY_LABELS.contains(&second),
        _ => labels.len() > 3,
    };
    let parent = match public.split_once('.') {
        Some((_, rest)) if below_a_domain => rest,
        _ => public,
    };
    format!("{name}.{parent}")
}

/// One host name to find out.
struct Wanted<'a> {
    flag: &'static str,
    given: Option<&'a str>,
    today: Option<&'a str>,
    /// Offered when there is none today.
    suggestion: Option<String>,
    prompt: String,
    /// What has this name, for a message.
    what: String,
}

/// The new addresses: from the flags, with today's for those that are not given, or from the
/// answers when there are no flags.
fn choose(
    ui: &mut Ui,
    a: &Args,
    mut ask: Option<&mut dyn Ask>,
    before: &Addresses,
    env: &EnvFile,
) -> Result<Addresses> {
    let by_flags = a.names_an_address();
    let mode = match (a.mode, reborrow(&mut ask)) {
        (Some(mode), _) => mode,
        (None, _) if by_flags => before.mode,
        (None, Some(ask)) => ask_mode(ui, ask, before.mode)?,
        (None, None) => {
            return Err(CtlError::Usage(t!(
                en: "without a terminal, say what to change with --mode, --public-host, --admin-host or --pages-host: an address that is not given stays as it is",
                vi: "khi không có terminal, hãy ghi rõ cần đổi gì bằng --mode, --public-host, --admin-host hoặc --pages-host: tên miền nào không ghi thì giữ nguyên"
            )));
        }
    };
    if mode == DeployMode::Single {
        for (flag, given) in [
            ("--admin-host", &a.admin_host),
            ("--pages-host", &a.pages_host),
        ] {
            if given.is_some() {
                return Err(CtlError::Usage(t!(
                    en: "{flag} is only for three addresses: add --mode split",
                    vi: "{flag} chỉ dùng khi có 3 tên miền: hãy thêm --mode split"
                )));
            }
        }
    }

    let mut missing = Vec::new();
    let mut taken = Vec::new();
    let mut find = |ui: &mut Ui, wanted: Wanted| -> Result<String> {
        let host = one_host(ui, by_flags, reborrow(&mut ask), &wanted, &taken, env)?;
        match &host {
            Some(host) => taken.push((wanted.what, host.clone())),
            None => missing.push(wanted.flag),
        }
        Ok(host.unwrap_or_default())
    };
    let public = find(
        ui,
        Wanted {
            flag: "--public-host",
            given: a.public_host.as_deref(),
            today: Some(&before.public),
            suggestion: None,
            prompt: t!(en: "Public host name (the blog)", vi: "Tên miền của blog"),
            what: t!(en: "the blog", vi: "blog"),
        },
    )?;
    let (mut admin, mut pages) = (None, None);
    if mode == DeployMode::Split {
        admin = Some(find(
            ui,
            Wanted {
                flag: "--admin-host",
                given: a.admin_host.as_deref(),
                today: before.admin.as_deref(),
                suggestion: Some(suggested("admin", &public)),
                prompt: t!(en: "Admin host name", vi: "Tên miền của trang admin"),
                what: t!(en: "the admin", vi: "trang admin"),
            },
        )?);
        pages = Some(find(
            ui,
            Wanted {
                flag: "--pages-host",
                given: a.pages_host.as_deref(),
                today: before.pages.as_deref(),
                suggestion: Some(suggested("pages", &public)),
                prompt: t!(en: "HTML pages host name", vi: "Tên miền của các trang HTML"),
                what: t!(en: "the HTML pages", vi: "trang HTML"),
            },
        )?);
    }
    if !missing.is_empty() {
        let list = missing.join(", ");
        return Err(CtlError::Usage(t!(
            en: "three addresses need names for the admin and the HTML pages too: add {list}",
            vi: "dùng 3 tên miền thì cần cả tên cho trang admin và trang HTML: hãy thêm {list}"
        )));
    }
    Ok(Addresses {
        mode,
        public,
        admin,
        pages,
    })
}

fn ask_mode(ui: &mut Ui, ask: &mut dyn Ask, today: DeployMode) -> Result<DeployMode> {
    let modes = [DeployMode::Split, DeployMode::Single];
    let labels = [
        t!(
            en: "Three addresses: blog, admin and HTML pages apart (safer)",
            vi: "3 tên miền: tách riêng blog, admin và trang HTML (an toàn hơn)"
        ),
        t!(
            en: "One address: admin under /admin, HTML pages under /p/",
            vi: "1 tên miền: admin ở /admin, trang HTML ở /p/"
        ),
    ];
    let mut shown = Vec::new();
    for (mode, label) in modes.iter().zip(labels) {
        shown.push(if *mode == today {
            t!(en: "{label} - as it is now", vi: "{label} - như hiện nay")
        } else {
            label
        });
    }
    let question = t!(en: "How is the blog reached?", vi: "Blog dùng mấy tên miền?");
    let refs: Vec<&str> = shown.iter().map(String::as_str).collect();
    Ok(modes[ask.choose(ui, &question, &refs)?])
}

/// A host name that differs from those `taken` (what has it, and the name); `None` when it is
/// missing and nobody can be asked.
fn one_host(
    ui: &mut Ui,
    by_flags: bool,
    ask: Option<&mut dyn Ask>,
    wanted: &Wanted,
    taken: &[(String, String)],
    env: &EnvFile,
) -> Result<Option<String>> {
    let flag = wanted.flag;
    let known = match wanted.given {
        Some(given) => {
            valid_host(given).map_err(|e| CtlError::Usage(format!("{flag} {given}: {e}")))?;
            Some(normalise_host(given))
        }
        None if by_flags => wanted.today.map(str::to_string),
        None => None,
    };
    if let Some(host) = known {
        return match clash(&host, &wanted.what, taken, env) {
            // A name of today can clash with a new one: no flag to blame then.
            Some(why) if wanted.given.is_none() => Err(CtlError::Usage(why)),
            Some(why) => Err(CtlError::Usage(format!("{flag}: {why}"))),
            None => Ok(Some(host)),
        };
    }
    let Some(ask) = ask else { return Ok(None) };
    let suggestion = wanted
        .suggestion
        .as_deref()
        .filter(|s| clash(s, &wanted.what, taken, env).is_none());
    loop {
        let default = wanted.today.or(suggestion);
        let host = ask_host(ui, ask, &wanted.prompt, default, valid_host)?;
        match clash(&host, &wanted.what, taken, env) {
            Some(why) => ui.warn(&why),
            None => return Ok(Some(host)),
        }
    }
}

/// Why `host` cannot be the name of `what`.
fn clash(host: &str, what: &str, taken: &[(String, String)], env: &EnvFile) -> Option<String> {
    let portfolio = env.get(PORTFOLIO_HOST).unwrap_or_default();
    if let Some((other, _)) = taken.iter().find(|(_, name)| name == host) {
        Some(t!(
            en: "{other} and {what} would both be at {host}: each host name must differ",
            vi: "{other} và {what} cùng dùng {host}: mỗi tên miền phải khác nhau"
        ))
    } else if portfolio.trim().eq_ignore_ascii_case(host) {
        Some(t!(
            en: "{host} is the portfolio's domain ({PORTFOLIO_HOST}): choose another name",
            vi: "{host} đang là tên miền của portfolio ({PORTFOLIO_HOST}): hãy chọn tên khác"
        ))
    } else {
        None
    }
}

/// Works out every file of the change; `None` when the operator keeps the edited Caddyfile.
#[allow(clippy::too_many_arguments)]
fn plan(
    ctx: &mut Ctx,
    a: &Args,
    file: &CtlFile,
    env: &EnvFile,
    before: Addresses,
    after: Addresses,
    can_ask: bool,
    confirm: &mut Confirm,
) -> Result<Option<Plan>> {
    let mut seen = Vec::new();
    for name in [".env", "docker-compose.yml", state::FILE_NAME] {
        seen.push((PathBuf::from(name), Some(read(&ctx.dir, Path::new(name))?)));
    }
    let portfolio = env.get(PORTFOLIO_HOST).filter(|h| !h.trim().is_empty());
    let old_addresses = if a.forget_redirects {
        Vec::new()
    } else {
        let portfolio = portfolio.as_deref().map(str::trim);
        address::remember(&before, &after, &file.old_addresses, portfolio)
    };
    let new_file = CtlFile {
        mode: after.mode,
        old_addresses,
        ..file.clone()
    };

    let mut new_env = env.clone();
    // A line that already has the value keeps its comment and quotes.
    let mut set = |key: &str, value: &str| {
        if new_env.get(key).unwrap_or_default() != value {
            new_env.set(key, value);
        }
    };
    set("DEPLOY_MODE", after.mode.as_str());
    set("PUBLIC_HOST", &after.public);
    set("ADMIN_HOST", after.admin.as_deref().unwrap_or_default());
    set("PAGES_HOST", after.pages.as_deref().unwrap_or_default());

    let (mut caddyfile, mut unused) = (None, None);
    if file.proxy == Proxy::Caddy {
        let today = PathBuf::from(caddyfile_in(env));
        let bytes = read(&ctx.dir, &today)?;
        let text = String::from_utf8(bytes.clone()).map_err(|_| {
            let name = today.display();
            CtlError::Failed(t!(
                en: "{name} is not a text file. Nothing was changed",
                vi: "{name} không phải tệp văn bản. Chưa có gì thay đổi"
            ))
        })?;
        seen.push((today.clone(), Some(bytes)));
        let redirected = |text: &str, env: &EnvFile| {
            with_current_redirects(text, env, after.mode, &new_file.old_addresses)
        };
        if before.mode == after.mode {
            let text = redirected(&text, &new_env)?;
            caddyfile = Some((today, text));
        } else {
            let mine = with_redirects(&text, &before, &[])?;
            let (own, target) = originals(ctx, file, before.mode, after.mode);
            let path = PathBuf::from(format!("./Caddyfile.{}", after.mode.as_str()));
            let same_file = ctx.dir.join(&path) == ctx.dir.join(&today);
            let new = redirected(&target, &new_env)?;
            if mine != own && !go_on_without_edits(ctx, a, &today, &own, &mine, can_ask, confirm)? {
                return Ok(None);
            }
            if !same_file {
                let there = std::fs::read(ctx.dir.join(&path)).ok();
                if let Some(there) = &there {
                    show_replaced(
                        ctx,
                        &path,
                        &String::from_utf8_lossy(there),
                        &target,
                        &before,
                    );
                }
                seen.push((path.clone(), there));
                new_env.set("CADDYFILE", &path.display().to_string());
                unused = Some(today);
            }
            caddyfile = Some((path, new));
        }
    }
    Ok(Some(Plan {
        before,
        after,
        env: new_env.to_string(),
        file: new_file,
        caddyfile,
        unused,
        seen,
    }))
}

fn read(dir: &Path, path: &Path) -> Result<Vec<u8>> {
    std::fs::read(dir.join(path)).map_err(|e| {
        let (name, advice) = (path.display(), shown::root_advice(&e));
        CtlError::Failed(t!(
            en: "cannot read {name}: {e}{advice}. Nothing was changed",
            vi: "không đọc được {name}: {e}{advice}. Chưa có gì thay đổi"
        ))
    })
}

/// The running version's Caddyfiles of both modes as they are published; those built into
/// fpostctl when they cannot be had.
fn originals(ctx: &mut Ctx, file: &CtlFile, from: DeployMode, to: DeployMode) -> (String, String) {
    let own_image =
        custom_image(&ctx.dir).is_some() || file.state.as_ref().is_some_and(|s| s.image.is_some());
    let version = file.state.as_ref().map(|s| s.version.as_str());
    let tag = format!("v{}", version.unwrap_or_default().trim_start_matches('v'));
    let get = |mode: DeployMode| {
        let path = format!("deploy/Caddyfile.{}", mode.as_str());
        release::file_at(ctx.r, &tag, &path)
    };
    let why = if own_image {
        t!(
            en: "The blog runs an image of its own",
            vi: "Blog đang chạy image riêng"
        )
    } else {
        match get(from).and_then(|own| Ok((own, get(to)?))) {
            Ok(both) => return both,
            Err(e) => e.to_string(),
        }
    };
    ctx.ui.info(&t!(
        en: "{why}: using the Caddyfile built into fpostctl",
        vi: "{why}: dùng Caddyfile có sẵn trong fpostctl"
    ));
    (
        embedded_caddyfile(from).to_string(),
        embedded_caddyfile(to).to_string(),
    )
}

/// Shows the owner's edits in the Caddyfile that a change of mode leaves behind, and whether
/// to go on.
fn go_on_without_edits(
    ctx: &mut Ctx,
    a: &Args,
    path: &Path,
    original: &str,
    mine: &str,
    can_ask: bool,
    confirm: &mut Confirm,
) -> Result<bool> {
    let name = path.display().to_string();
    ctx.ui.warn(&t!(
        en: "{name} was edited (the lines with + and -), and the new Caddyfile does not have these edits:",
        vi: "{name} đã được sửa (các dòng có + và -), và Caddyfile mới không có những chỗ sửa này:"
    ));
    for line in diff(&name, original, mine).lines() {
        ctx.ui.raw(line);
    }
    if a.replace_caddyfile {
        return Ok(true);
    }
    if ctx.dry_run {
        ctx.ui.warn(&t!(
            en: "without --dry-run this needs --replace-caddyfile, or your answer at a terminal",
            vi: "khi chạy thật cần thêm --replace-caddyfile, hoặc câu trả lời của bạn trong terminal"
        ));
        return Ok(true);
    }
    if ctx.ui.yes || !can_ask {
        return Err(CtlError::Usage(t!(
            en: "{name} was edited, and the edits shown above would no longer apply: add --replace-caddyfile to go on without them. Nothing was changed",
            vi: "{name} đã được sửa, và những chỗ sửa ở trên sẽ không còn tác dụng: thêm --replace-caddyfile để vẫn tiếp tục. Chưa có gì thay đổi"
        )));
    }
    confirm(
        ctx.ui,
        &t!(
            en: "Go on without your edits in {name}? You can add them to the new Caddyfile afterwards.",
            vi: "Tiếp tục mà không có những chỗ bạn đã sửa trong {name}? Sau đó bạn có thể thêm lại vào Caddyfile mới."
        ),
    )
}

/// Shows what goes from a Caddyfile of the new mode that is still there from an earlier time.
fn show_replaced(ctx: &mut Ctx, path: &Path, there: &str, target: &str, before: &Addresses) {
    let clean = with_redirects(there, before, &[]).unwrap_or_else(|_| there.to_string());
    if clean == target {
        return;
    }
    let name = path.display().to_string();
    ctx.ui.warn(&t!(
        en: "{name} is there from an earlier time, and will be replaced:",
        vi: "{name} còn lại từ trước, và sẽ bị thay thế:"
    ));
    for line in diff(&name, &clean, target).lines() {
        ctx.ui.raw(line);
    }
}

impl Plan {
    /// Whether the file at `path` already has `text`.
    fn reads(&self, path: &Path, text: &str) -> bool {
        self.seen
            .iter()
            .any(|(p, bytes)| p == path && bytes.as_deref() == Some(text.as_bytes()))
    }

    /// An error when a file is not as it was read: waiting for DNS can take long, and what
    /// somebody wrote in the meantime must not be lost.
    fn check_unchanged(&self, dir: &Path) -> Result<()> {
        for (path, bytes) in &self.seen {
            if std::fs::read(dir.join(path)).ok() != *bytes {
                let name = path.display();
                return Err(CtlError::Failed(t!(
                    en: "{name} was changed in the meantime: run the command again. Nothing was changed",
                    vi: "{name} vừa bị thay đổi trong lúc chờ: hãy chạy lại lệnh. Chưa có gì được đổi"
                )));
            }
        }
        Ok(())
    }

    fn write(&self, dir: &Path) -> Result<()> {
        if let Some((path, text)) = &self.caddyfile {
            files::replace(&dir.join(path), text.as_bytes(), None)?;
        }
        self.file.save(dir)?;
        write_private(&dir.join(".env"), &self.env)
    }
}

/// Where the blog, the admin and the HTML pages are.
fn places(a: &Addresses) -> [String; 3] {
    let public = &a.public;
    match a.mode {
        DeployMode::Single => [
            format!("https://{public}"),
            format!("https://{public}/admin"),
            format!("https://{public}/p/"),
        ],
        DeployMode::Split => [Some(public), a.admin.as_ref(), a.pages.as_ref()]
            .map(|host| format!("https://{}", host.map_or("", String::as_str))),
    }
}

/// The host name the admin is on.
fn admin_host(a: &Addresses) -> &str {
    a.admin.as_deref().unwrap_or(&a.public)
}

/// Says what changes and what is left to do.
fn show(ctx: &mut Ctx, a: &Args, plan: &Plan, env: &EnvFile) -> Result<()> {
    let (before, after) = (&plan.before, &plan.after);
    let ui = &mut *ctx.ui;
    let names = [
        t!(en: "Blog", vi: "Blog"),
        t!(en: "Admin", vi: "Trang admin"),
        t!(en: "HTML pages", vi: "Trang HTML"),
    ];
    for ((name, old), new) in names.iter().zip(places(before)).zip(places(after)) {
        ui.info(&if old == new {
            t!(en: "{name}: {new} (stays)", vi: "{name}: {new} (giữ nguyên)")
        } else {
            format!("{name}: {old} -> {new}")
        });
    }

    let to_split = before.mode != after.mode && after.mode == DeployMode::Split;
    let to_single = before.mode != after.mode && after.mode == DeployMode::Single;
    let admin = admin_host(after);
    let is_set = |key: &str| env.get(key).is_some_and(|v| !v.trim().is_empty());
    if admin != admin_host(before) {
        ui.info(&t!(
            en: "Everyone has to sign in again, because the admin's address changes.",
            vi: "Mọi người phải đăng nhập lại, vì tên miền của trang admin thay đổi."
        ));
    }
    if to_single {
        ui.warn(&t!(
            en: "the admin loses its own address, and with it one layer of protection",
            vi: "trang admin không còn tên miền riêng, nên bớt đi một lớp bảo vệ"
        ));
    }
    if admin != admin_host(before) && is_set("GOOGLE_CLIENT_ID") {
        ui.info(&t!(
            en: "Google sign-in and Google Drive backups: add these two addresses in Google Cloud, under the authorized redirect URIs of your OAuth client:",
            vi: "Đăng nhập bằng Google và sao lưu lên Google Drive: hãy thêm hai địa chỉ này trong Google Cloud, ở mục Authorized redirect URIs của OAuth client:"
        ));
        ui.raw(&format!("  https://{admin}/admin/auth/google/callback"));
        ui.raw(&format!(
            "  https://{admin}/admin/settings/backup/drive/callback"
        ));
    }
    if to_split && !is_set(PORTFOLIO_HOST) {
        ui.info(&t!(
            en: "The portfolio, if you use it, is hidden until it has a domain of its own: `{config_portfolio} <domain>`",
            vi: "Trang portfolio, nếu bạn có dùng, sẽ bị ẩn cho đến khi có tên miền riêng: `{config_portfolio} <tên miền>`",
            config_portfolio = shown::command("config portfolio")
        ));
    }
    let given_up = plan.given_up();
    if a.forget_redirects {
        let mut gone = given_up;
        for o in &state::require(&ctx.dir)?.old_addresses {
            if !gone.contains(&o.host) {
                gone.push(o.host.clone());
            }
        }
        if !gone.is_empty() {
            let list = gone.join(", ");
            ui.warn(&t!(
                en: "old links that start with {list} no longer lead to their new address",
                vi: "các link cũ bắt đầu bằng {list} sẽ không còn dẫn tới tên miền mới"
            ));
        }
    } else {
        // Where a proxy of their own runs is not known.
        let gone = match plan.file.proxy {
            Proxy::Caddy if !given_up.is_empty() => dns::surely_not_here(ctx.r, &given_up),
            _ => Vec::new(),
        };
        let kept: Vec<String> = given_up.into_iter().filter(|h| !gone.contains(h)).collect();
        if !kept.is_empty() {
            let list = kept.join(", ");
            ui.info(&t!(
                en: "Keep the DNS records of {list}: links people saved go through them to the new address.",
                vi: "Giữ bản ghi DNS của {list}: các link người đọc đã lưu cần chúng để tới tên miền mới."
            ));
        }
        if !gone.is_empty() {
            let list = gone.join(", ");
            ui.info(&t!(
                en: "{list} does not point to this machine, so links people saved with it cannot lead to the new address. If you no longer use it, add `--forget-redirects`: the blog then forgets its old addresses.",
                vi: "{list} không trỏ về máy này, nên các link cũ bắt đầu bằng tên này không dẫn tới tên miền mới được. Nếu không còn dùng nữa, hãy thêm `--forget-redirects`: blog sẽ bỏ các tên miền cũ."
            ));
        }
    }
    if let (Some((now, _)), Some(then)) = (&plan.caddyfile, &plan.unused) {
        let (now, then) = (now.display(), then.display());
        ui.info(&t!(
            en: "Caddy will read {now}; {then} stays on disk, unused.",
            vi: "Caddy sẽ đọc {now}; {then} vẫn nằm trên máy nhưng không dùng nữa."
        ));
    }
    if plan.file.proxy == Proxy::None && before != after {
        show_proxy_work(ctx, plan)?;
    }
    Ok(())
}

/// What the operator's own reverse proxy must do for the new addresses.
fn show_proxy_work(ctx: &mut Ctx, plan: &Plan) -> Result<()> {
    let compose = std::fs::read_to_string(ctx.dir.join("docker-compose.yml"))?;
    ctx.ui.info(&t!(
        en: "Your reverse proxy must send the new addresses to the blog:",
        vi: "Reverse proxy của bạn phải chuyển các tên miền mới tới blog:"
    ));
    let needs = proxy_requirements(
        &compose,
        &plan.file.publish,
        plan.file.network.as_deref(),
        &compose_project(&ctx.dir),
    );
    ctx.ui.raw(needs.trim_end());
    let env = EnvFile::parse(&plan.env);
    let old = address::old_in_use(&plan.file.old_addresses, &env);
    let pairs = redirects_by_hand(&plan.after, &old)?;
    if !pairs.is_empty() {
        ctx.ui.info(&t!(
            en: "So that old links keep working, make these redirects (302) in your reverse proxy:",
            vi: "Để link cũ vẫn dùng được, hãy tạo các chuyển hướng (302) này trong reverse proxy:"
        ));
        for (from, to) in pairs {
            ctx.ui.raw(&format!("  {from} -> {to}"));
        }
    }
    Ok(())
}

/// Writes the files, starts new containers and asks every host. Silence from the hosts in
/// `skipped`, whose DNS was not confirmed, is no failure.
fn switch(ctx: &mut Ctx, plan: &Plan, skipped: &[String]) -> Result<Unchecked> {
    let step = ctx.ui.step_start(&t!(
        en: "Writing the new addresses",
        vi: "Đang ghi các tên miền mới"
    ));
    let written = plan.write(&ctx.dir);
    finish_step(ctx.ui, step, written)?;
    let caddy = plan.file.proxy == Proxy::Caddy;
    restart(ctx, APP)?;
    Compose::new(ctx.r, &ctx.dir).wait_healthy(APP, ctx.ui)?;
    if caddy {
        restart(ctx, CADDY)?;
        // It may be that no host can be asked below.
        Compose::new(ctx.r, &ctx.dir).wait_running(CADDY, ctx.ui)?;
    }
    let names: Vec<String> = plan.after.live().iter().map(|h| h.to_string()).collect();
    // Caddy gets a certificate for a new name first.
    let first = caddy && !plan.new_names().is_empty();
    let reach = reach(ctx, &names, skipped, plan.file.proxy, first);
    match reach.silent {
        Some(silent) => Err(CtlError::Failed(silent)),
        None => Ok(reach.unchecked),
    }
}

/// A new container of `service`, which reads the current files.
fn restart(ctx: &mut Ctx, service: &str) -> Result<()> {
    let step = ctx.ui.step_start(&t!(
        en: "Restarting {service}",
        vi: "Đang khởi động lại {service}"
    ));
    let started = Compose::new(ctx.r, &ctx.dir).recreate(service);
    finish_step(ctx.ui, step, started)
}

/// The hosts for which nobody can tell whether the blog is reached there.
#[derive(Default)]
struct Unchecked {
    /// Not asked: with Caddy, a name that does not point to this machine may lead to another
    /// server, whose answer says nothing about this blog.
    elsewhere: Vec<String>,
    /// Without an answer, and their DNS was not confirmed before.
    silent: Vec<String>,
    /// They work, but could only be asked on this machine.
    here_only: Vec<String>,
}

impl Unchecked {
    fn names(&self) -> Vec<String> {
        [&self.elsewhere[..], &self.silent].concat()
    }
}

/// Whether the hosts answer.
struct Reach {
    unchecked: Unchecked,
    /// Which of the others do not answer.
    silent: Option<String>,
}

fn reach(ctx: &mut Ctx, names: &[String], skipped: &[String], proxy: Proxy, first: bool) -> Reach {
    let elsewhere = match proxy {
        Proxy::Caddy => dns::not_here(ctx.r, names),
        Proxy::None => Vec::new(),
    };
    let (unsure, sure): (Vec<String>, Vec<String>) = names
        .iter()
        .filter(|name| !elsewhere.contains(name))
        .cloned()
        .partition(|name| skipped.contains(name));
    let mut here_only = Vec::new();
    let mut wait = |asked: &[String]| {
        if asked.is_empty() {
            return None;
        }
        let answered = if first {
            wait_for_hosts_within(ctx.r, ctx.ui, asked, proxy, FIRST_ANSWER_WAIT)
        } else {
            wait_for_hosts(ctx.r, ctx.ui, asked, proxy)
        };
        match answered {
            Ok(answered) => {
                answered.tell(ctx.ui);
                here_only.extend(answered.here_only);
                None
            }
            Err(silent) => Some(silent),
        }
    };
    let mut unchecked = Unchecked {
        elsewhere,
        ..Default::default()
    };
    let silent = wait(&sure);
    if silent.is_none() && wait(&unsure).is_some() {
        let checks = check_hosts(ctx.r, &unsure, proxy);
        let answered = Answered {
            here_only: checks
                .iter()
                .filter(|h| h.here_only)
                .map(|h| h.host.clone())
                .collect(),
            ..Default::default()
        };
        answered.tell(ctx.ui);
        here_only.extend(answered.here_only);
        let silent = checks.into_iter().filter(|h| !h.ok).map(|h| h.host);
        unchecked.silent = silent.collect();
    }
    unchecked.here_only = here_only;
    Reach { unchecked, silent }
}

/// The new addresses are in use: ends the change and says where the blog is.
fn finish(ctx: &mut Ctx, plan: &Plan, unchecked: &Unchecked) -> Result<()> {
    undo::finish(&ctx.dir, ctx.ui).map_err(|e| {
        let folder = ctx.dir.join(CHANGE_DIR);
        let folder = folder.display();
        CtlError::Failed(t!(
            en: "the change is done, but {folder} could not be removed: {e}. Delete that folder by hand, or the next `{change_host}` puts the old addresses back",
            vi: "đã đổi xong, nhưng không xóa được {folder}: {e}. Hãy tự xóa thư mục đó, nếu không lần chạy `{change_host}` sau sẽ đưa lại các tên miền cũ",
            change_host = shown::command("change-host")
        ))
    })?;
    let unknown = unchecked.names();
    if ctx.ui.mode == Mode::Json {
        let mut value = result(&plan.after, &plan.file.old_addresses, true, &unknown);
        value["here_only"] = json!(unchecked.here_only);
        ctx.ui.json(&value);
    }
    let [blog, admin, pages] = places(&plan.after);
    // `--forget-redirects` alone.
    let same = plan.after == plan.before;
    ctx.ui.info(&t!(en: "Blog: {blog}", vi: "Blog: {blog}"));
    ctx.ui
        .info(&t!(en: "Admin: {admin}", vi: "Trang admin: {admin}"));
    ctx.ui
        .info(&t!(en: "HTML pages: {pages}", vi: "Trang HTML: {pages}"));
    if !unchecked.elsewhere.is_empty() {
        let list = unchecked.elsewhere.join(", ");
        ctx.ui.warn(&t!(
            en: "it could not be confirmed that {list} can be reached: as far as can be told from here, it does not point to this machine. Correct its DNS record; behind Cloudflare's proxy, open it in a browser to see",
            vi: "chưa kiểm tra được {list} có mở được hay không: theo những gì máy này thấy, tên này chưa trỏ về máy này. Hãy sửa bản ghi DNS của nó; nếu dùng proxy của Cloudflare, hãy mở bằng trình duyệt để xem"
        ));
    }
    if !unchecked.silent.is_empty() {
        let list = unchecked.silent.join(", ");
        ctx.ui.warn(&t!(
            en: "{list} does not answer from this machine, and its DNS was not confirmed, so it is not known whether others can reach it. Open it in a browser to see. If it does not open there, check its DNS record, and that ports 80 and 443 are open: Caddy needs both right to get the HTTPS certificate",
            vi: "{list} không trả lời khi gọi từ máy này, và DNS chưa được xác nhận, nên chưa biết người khác có vào được hay không. Hãy mở bằng trình duyệt để xem. Nếu không mở được, hãy kiểm tra bản ghi DNS, và xem cổng 80 và 443 đã mở chưa: Caddy cần cả hai mới lấy được chứng chỉ HTTPS"
        ));
    }
    if !unknown.is_empty() {
        let list = unknown.join(", ");
        ctx.ui.info(&t!(
            en: "Until {list} can be reached, `{update}` stops at its check and changes nothing",
            vi: "Khi chưa vào được {list}, `{update}` sẽ dừng ở bước kiểm tra và không thay đổi gì",
            update = shown::command("update")
        ));
        ctx.ui.outro(&if same {
            t!(
                en: "The old addresses no longer lead to the blog, but not all of today's could be checked",
                vi: "Tên miền cũ không còn dẫn tới blog, nhưng chưa kiểm tra được hết các tên miền hiện tại"
            )
        } else {
            t!(
                en: "The new addresses are set up, but not all of them could be checked",
                vi: "Đã đặt tên miền mới, nhưng chưa kiểm tra được hết"
            )
        });
    } else if same && plan.file.proxy == Proxy::None {
        ctx.ui.outro_ok(&t!(
            en: "The old addresses are forgotten. If your reverse proxy still redirects them, remove those redirects there",
            vi: "Đã bỏ các tên miền cũ. Nếu reverse proxy của bạn còn chuyển hướng chúng, hãy xóa các chuyển hướng đó"
        ));
    } else if same {
        ctx.ui.outro_ok(&t!(
            en: "The old addresses no longer lead to the blog",
            vi: "Tên miền cũ không còn dẫn tới blog"
        ));
    } else if plan.file.proxy == Proxy::None {
        ctx.ui.outro_ok(&t!(
            en: "The blog's addresses are changed. Now change your reverse proxy as shown above",
            vi: "Đã đổi tên miền của blog. Bây giờ hãy sửa reverse proxy của bạn như hướng dẫn ở trên"
        ));
    } else {
        ctx.ui.outro_ok(&t!(
            en: "The blog's addresses are changed",
            vi: "Đã đổi tên miền của blog"
        ));
    }
    Ok(())
}

fn first_line(err: &CtlError) -> String {
    let text = err.to_string();
    text.lines().next().unwrap_or_default().to_string()
}

/// The change failed: puts the old files back and gives the error to end with.
fn undo_change(ctx: &mut Ctx, err: &CtlError) -> CtlError {
    ctx.ui.warn(&t!(
        en: "the change failed: {err}",
        vi: "đổi tên miền không thành công: {err}"
    ));
    let reason = first_line(err);
    CtlError::Failed(match put_back(ctx) {
        Ok(None) => t!(
            en: "the addresses were not changed ({reason}). Everything was put back: the blog has its old addresses again",
            vi: "chưa đổi được tên miền ({reason}). Mọi thứ đã được đưa lại như cũ: blog dùng lại các tên miền cũ"
        ),
        Ok(Some(bad)) => t!(
            en: "the addresses were not changed ({reason}). Everything was put back, but {bad}. `{status}` shows how the blog is doing",
            vi: "chưa đổi được tên miền ({reason}). Mọi thứ đã được đưa lại như cũ, nhưng {bad}. Xem tình trạng blog bằng `{status}`",
            status = shown::command("status")
        ),
        Err(e) => {
            let left = still_unfinished(ctx, &e);
            t!(
                en: "the addresses could not be changed ({reason}). {left}",
                vi: "chưa đổi được tên miền ({reason}). {left}"
            )
        }
    })
}

/// What to say when the old files could not be put back.
fn still_unfinished(ctx: &Ctx, err: &CtlError) -> String {
    let folder = ctx.dir.join(CHANGE_DIR);
    let folder = folder.display();
    t!(
        en: "Putting the old addresses back failed: {err}\nThe blog may be offline. The old files are safe in {folder}. Once the problem is solved, run `{change_host}` again: it goes on putting them back",
        vi: "Đưa lại các tên miền cũ không thành công: {err}\nBlog có thể đang không vào được. Các tệp cũ vẫn còn trong {folder}. Khi đã xử lý xong lỗi, hãy chạy lại `{change_host}`: lệnh sẽ tiếp tục đưa chúng trở lại",
        change_host = shown::command("change-host")
    )
}

/// A run before this one did not finish: puts its old files back.
fn continue_putting_back(ctx: &mut Ctx) -> Result<()> {
    match put_back(ctx) {
        Ok(problem) => {
            ctx.ui.info(&t!(
                en: "The blog has its old addresses again",
                vi: "Blog đã dùng lại các tên miền cũ"
            ));
            if let Some(bad) = problem {
                ctx.ui.warn(&bad);
            }
            Ok(())
        }
        Err(e) => Err(CtlError::Failed(still_unfinished(ctx, &e))),
    }
}

/// Puts the saved files back, starts new containers from them and ends the change. `Some` says
/// what is wrong with the blog although it is all back: that does not keep the change
/// unfinished, or `update` and `restore`, which may help, would be refused.
fn put_back(ctx: &mut Ctx) -> Result<Option<String>> {
    let step = ctx.ui.step_start(&t!(
        en: "Putting the old files back",
        vi: "Đang đưa lại các tệp cũ"
    ));
    let files = undo::put_back_files(&ctx.dir);
    finish_step(ctx.ui, step, files)?;
    let file = state::require(&ctx.dir)?;
    let env = read_env(&ctx.dir)?;
    restart(ctx, APP)?;
    let mut problems = Vec::new();
    if let Err(e) = Compose::new(ctx.r, &ctx.dir).wait_healthy(APP, ctx.ui) {
        problems.push(first_line(&e));
    }
    if file.proxy == Proxy::Caddy {
        restart(ctx, CADDY)?;
        undo::remove_new_files(&ctx.dir)?;
        if let Err(e) = Compose::new(ctx.r, &ctx.dir).wait_running(CADDY, ctx.ui) {
            // It may be Docker that does not answer, not Caddy that stopped.
            let reason = first_line(&e);
            problems.push(t!(
                en: "Caddy was not seen running steadily: {reason} (`{logs} --caddy` shows its logs)",
                vi: "chưa thấy Caddy chạy ổn định: {reason} (xem log của Caddy bằng `{logs} --caddy`)",
                logs = shown::command("logs")
            ));
        }
    }
    if problems.is_empty() {
        problems.extend(reach(ctx, &hosts(&env, file.mode), &[], file.proxy, false).silent);
    }
    undo::finish(&ctx.dir, ctx.ui)?;
    Ok((!problems.is_empty()).then(|| problems.join("; ")))
}
