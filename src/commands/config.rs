//! `config check`, `publish`, `portfolio` and `language`, and `init --print-proxy-config`.

use serde_json::json;

use super::{Ctx, check_caddyfile, hosts, read_env, refuse_unreadable_caddyfile};
use crate::address::{self, Addresses, with_redirects};
use crate::caddy::{self, Change, Trouble};
use crate::docker::{APP, Compose, Health};
use crate::envfile::{Finding, Level, PORTFOLIO_HOST, write_private};
use crate::error::{CtlError, Result};
use crate::files;
use crate::health::{check_hosts, here_only_note};
use crate::i18n::{self, LANG_ENV, Lang};
use crate::release;
use crate::shown;
use crate::snapshot::{self, caddyfile_in};
use crate::state::{self, CtlFile, FILE_NAME};
use crate::templates::{
    EMBEDDED_NO_PROXY, compose_project, diff, has_custom_import, proxy_requirements, proxy_target,
    valid_publish_list_with, valid_trusted_list, with_published,
};
use crate::types::{DeployMode, Proxy};
use crate::ui::Mode;

fn finding(level: Level, key: &str, message: impl Into<String>) -> Finding {
    Finding {
        level,
        key: key.to_string(),
        message: message.into(),
    }
}

/// `TRUSTED_PROXIES` against the deployment: a bad entry stops the app at start, a value
/// with the bundled Caddy hides every reader behind Caddy's address, and a deployment
/// reachable from other hosts or containers without one believes any of them.
fn trusted_findings(env: &crate::envfile::EnvFile, file: &CtlFile) -> Vec<Finding> {
    let mut out = Vec::new();
    let value = env.get("TRUSTED_PROXIES").filter(|v| !v.trim().is_empty());
    if let Some(v) = &value
        && let Err(e) = valid_trusted_list(v)
    {
        out.push(finding(
            Level::Error,
            "TRUSTED_PROXIES",
            t!(
                en: "{e}: the app does not start with it",
                vi: "{e}: để như vậy thì app không chạy được"
            ),
        ));
    }
    match (file.proxy, &value) {
        (Proxy::Caddy, Some(_)) => out.push(finding(
            Level::Warning,
            "TRUSTED_PROXIES",
            t!(
                en: "is set, but the bundled Caddy is the proxy: the app then ignores Caddy's \
                     X-Forwarded-For and sees every reader as one address. Leave it empty",
                vi: "đang được đặt, nhưng blog này dùng Caddy kèm sẵn: khi đó blog bỏ qua \
                     X-Forwarded-For của Caddy và thấy mọi người đọc có chung một địa chỉ. Hãy để \
                     trống"
            ),
        )),
        (Proxy::None, None) if !file.publish.is_empty() => out.push(finding(
            Level::Warning,
            "TRUSTED_PROXIES",
            t!(
                en: "is not set while the app is published for other servers: any host on that \
                     private network may set the client address (`{config_publish} --proxy <IP>`)",
                vi: "chưa được đặt trong khi blog mở cho máy chủ khác: máy nào trong mạng nội bộ đó \
                     cũng tự đặt được địa chỉ người đọc mà blog nhận \
                     (`{config_publish} --proxy <IP>`)",
                config_publish = shown::command("config publish")
            ),
        )),
        (Proxy::None, None) => {
            if let Some(n) = &file.network {
                out.push(finding(
                    Level::Warning,
                    "TRUSTED_PROXIES",
                    t!(
                        en: "is not set while the app is on the shared Docker network {n}: any \
                             container there may set the client address (`{config_publish} \
                             --proxy <IP>`)",
                        vi: "chưa được đặt trong khi blog dùng chung Docker network {n}: container \
                             nào ở đó cũng tự đặt được địa chỉ người đọc mà blog nhận \
                             (`{config_publish} --proxy <IP>`)",
                        config_publish = shown::command("config publish")
                    ),
                ));
            }
        }
        _ => {}
    }
    out
}

/// Without Caddy on a shared network, a proxy container there is believed only when
/// TRUSTED_PROXIES names an address on that network: warn when none of its entries does.
/// Silent when Docker cannot say the network's subnets.
fn container_trust(ctx: &Ctx, env: &crate::envfile::EnvFile, file: &CtlFile) -> Vec<Finding> {
    let (Proxy::None, Some(n)) = (file.proxy, &file.network) else {
        return Vec::new();
    };
    let Some(list) = env
        .get("TRUSTED_PROXIES")
        .and_then(|v| valid_trusted_list(&v).ok())
    else {
        return Vec::new();
    };
    let subnets: Vec<String> = match ctx.r.run(&crate::runner::cmd(
        "docker",
        &[
            "network",
            "inspect",
            "--format",
            "{{range .IPAM.Config}}{{.Subnet}} {{end}}",
            n,
        ],
    )) {
        Ok(o) if o.code == 0 => o.stdout.split_whitespace().map(String::from).collect(),
        _ => return Vec::new(),
    };
    if subnets.is_empty()
        || list
            .iter()
            .any(|e| subnets.iter().any(|s| crate::templates::in_subnet(e, s)))
    {
        return Vec::new();
    }
    vec![finding(
        Level::Warning,
        "TRUSTED_PROXIES",
        t!(
            en: "names no address on the shared Docker network {n} ({}): a proxy container there \
                 shows every reader as its own address. Add its address (`{config_publish} \
                 --proxy {},<IP>`)",
            vi: "không có địa chỉ nào thuộc Docker network dùng chung {n} ({}): nếu có container \
                 proxy ở đó, mọi người đọc sẽ hiện ra với địa chỉ của nó. Hãy thêm địa chỉ của nó \
                 (`{config_publish} --proxy {},<IP>`)",
            subnets.join(", "),
            list.join(","),
            config_publish = shown::command("config publish")
        ),
    )]
}

/// Says that the file `name` of the deployment is not there, and where to get it back.
fn missing(ctx: &Ctx, file: &CtlFile, name: &str) -> String {
    // `init` writes it only as long as it is not finished.
    let Some(st) = &file.state else {
        return t!(
            en: "is missing: run {init}",
            vi: "không có tệp này: hãy chạy {init}",
            init = shown::command("init")
        );
    };
    let saved = snapshot::list(&ctx.dir)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.path.join("config").join(name))
        .find(|p| p.is_file());
    if let Some(saved) = saved {
        let saved = shown::quoted(&saved);
        return t!(
            en: "is missing: copy it back from the newest snapshot that has it, {saved}",
            vi: "không có tệp này: hãy chép lại từ bản sao lưu gần nhất có tệp này, {saved}"
        );
    }
    let version = st.version.trim_start_matches('v');
    if semver::Version::parse(version).is_err() {
        return t!(en: "is missing", vi: "không có tệp này");
    }
    let original = match file.proxy {
        Proxy::None => "docker-compose.no-proxy.yml",
        Proxy::Caddy => name,
    };
    let url = format!(
        "https://github.com/{}/raw/v{version}/deploy/{original}",
        release::REPO
    );
    let mut said = t!(
        en: "is missing: download the original, {url}, and save it as {name} in the deployment folder. It has none of your own changes",
        vi: "không có tệp này: hãy tải bản gốc, {url}, rồi lưu vào thư mục cài đặt với tên {name}. Bản gốc không có những chỗ bạn đã tự sửa"
    );
    // What fpostctl itself adds to the original.
    if name == "docker-compose.yml" {
        if let Some(network) = &file.network {
            said += &t!(
                en: ". Nor is it on the shared Docker network {network}",
                vi: ". Bản gốc cũng không vào Docker network dùng chung {network}"
            );
        }
        if !file.publish.is_empty() {
            let list = file.publish.join(", ");
            said += &t!(
                en: ". Nor does it open the blog on {list}",
                vi: ". Bản gốc cũng không mở blog ở {list}"
            );
        }
    }
    said
}

/// Everything wrong with the deployment, without printing; the messages are in the current
/// language.
pub fn findings(ctx: &Ctx) -> Result<Vec<Finding>> {
    let file = state::require(&ctx.dir)?;
    let env = read_env(&ctx.dir)?;
    let trouble = (file.proxy == Proxy::Caddy)
        .then(|| caddy::trouble(ctx.r, &ctx.dir, &env, Change::default()))
        .flatten();
    findings_in(ctx, &file, &env, trouble.as_ref())
}

/// `trouble`: what is wrong with the configuration of the bundled Caddy.
fn findings_in(
    ctx: &Ctx,
    file: &CtlFile,
    env: &crate::envfile::EnvFile,
    trouble: Option<&Trouble>,
) -> Result<Vec<Finding>> {
    let mut out = env.check(file.mode, file.proxy);
    out.extend(trusted_findings(env, file));
    out.extend(container_trust(ctx, env, file));

    if !ctx.dir.join("docker-compose.yml").is_file() {
        out.push(finding(
            Level::Error,
            "docker-compose.yml",
            missing(ctx, file, "docker-compose.yml"),
        ));
    }

    if file.proxy == Proxy::Caddy {
        let name = match file.mode {
            DeployMode::Split => "Caddyfile.split",
            DeployMode::Single => "Caddyfile.single",
        };
        let c = Compose::new(ctx.r, &ctx.dir);
        let running = matches!(
            c.health("caddy"),
            Ok(Health::Healthy | Health::Starting | Health::Unhealthy)
        );
        match trouble {
            // Told below.
            Some(Trouble::NoFile(_)) if caddyfile_name(env) == name => {}
            Some(trouble) => {
                let (key, message) = trouble.told();
                out.push(finding(Level::Error, &key, message));
            }
            None => {}
        }
        if !running {
            out.push(finding(
                Level::Warning,
                name,
                t!(
                    en: "caddy is not running",
                    vi: "caddy không chạy"
                ),
            ));
        }
        match std::fs::read_to_string(ctx.dir.join(name)) {
            Ok(text) if !has_custom_import(&text) => out.push(finding(
                Level::Warning,
                name,
                t!(
                    en: "does not import caddy.d/*.caddy: your own Caddy config is ignored \
                         (add `import /etc/caddy/custom/*.caddy`)",
                    vi: "không đọc caddy.d/*.caddy: cấu hình Caddy riêng của bạn không có tác dụng \
                         (hãy thêm dòng `import /etc/caddy/custom/*.caddy`)"
                ),
            )),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                out.push(finding(Level::Error, name, missing(ctx, file, name)));
            }
            // Such as one that is not UTF-8.
            Err(e) => out.push(finding(
                Level::Error,
                name,
                t!(en: "cannot be read: {e}", vi: "không đọc được: {e}"),
            )),
        }
    }

    let names = hosts(env, file.mode);
    for h in check_hosts(ctx.r, &names, file.proxy) {
        if h.here_only {
            out.push(finding(Level::Warning, &h.host, here_only_note()));
        } else if !h.ok {
            out.push(finding(
                Level::Error,
                &h.host,
                t!(
                    en: "health check failed: {}",
                    vi: "kiểm tra không đạt: {}",
                    h.detail
                ),
            ));
        }
    }
    Ok(out)
}

pub fn check(ctx: &mut Ctx) -> Result<()> {
    let file = state::require(&ctx.dir)?;
    let env = read_env(&ctx.dir)?;
    if ctx.ui.mode != Mode::Json {
        ctx.ui.intro(&t!(
            en: "Featherpost config check",
            vi: "Kiểm tra cấu hình Featherpost"
        ));
    }
    let find = |ctx: &mut Ctx| {
        let trouble = if file.proxy == Proxy::Caddy {
            check_caddyfile(ctx, &env, Change::default())
        } else {
            None
        };
        findings_in(ctx, &file, &env, trouble.as_ref())
    };
    // The messages are values in `--json`, in English.
    let list = if ctx.ui.mode == Mode::Json {
        i18n::in_english(|| find(ctx))
    } else {
        find(ctx)
    }?;
    let errors = list.iter().filter(|f| f.level == Level::Error).count();
    let word = |l: Level| {
        if l == Level::Error {
            "error"
        } else {
            "warning"
        }
    };
    if ctx.ui.mode == Mode::Json {
        let value = json!({
            "findings": list.iter().map(|f| json!({
                "level": word(f.level), "key": f.key, "message": f.message,
            })).collect::<Vec<_>>(),
            "ok": errors == 0,
        });
        ctx.ui.json(&value);
    } else {
        let ui = &mut *ctx.ui;
        for f in &list {
            let (key, message) = (&f.key, &f.message);
            match f.level {
                Level::Error => ui.info(&t!(
                    en: "error: {key}: {message}",
                    vi: "lỗi: {key}: {message}"
                )),
                Level::Warning => ui.warn(&format!("{key}: {message}")),
            }
        }
        if list.is_empty() {
            ui.info(&t!(en: "No problems found", vi: "Không có lỗi nào"));
        }
    }
    if errors > 0 {
        return Err(CtlError::Failed(if errors == 1 {
            t!(en: "the configuration has 1 error", vi: "cấu hình có 1 lỗi")
        } else {
            t!(en: "the configuration has {errors} errors", vi: "cấu hình có {errors} lỗi")
        }));
    }
    Ok(())
}

/// `config language`: show the language of the messages, or save another one and answer in it.
/// Also on an init that stopped half way.
pub fn language(ctx: &mut Ctx, lang: Option<Lang>) -> Result<()> {
    language_with(ctx, lang, i18n::from_env())
}

/// `variable`: the language `FPOSTCTL_LANG` gives, which wins over the saved one.
fn language_with(ctx: &mut Ctx, lang: Option<Lang>, variable: Option<Lang>) -> Result<()> {
    let Some(mut file) = state::load(&ctx.dir)? else {
        // Says that there is no deployment.
        return state::require(&ctx.dir).map(drop);
    };
    let warn_variable = |ctx: &mut Ctx, saved: Option<Lang>| {
        // With nothing saved there is nothing to win over.
        let wins = variable.filter(|v| saved.is_some_and(|s| s != *v));
        if let Some(name) = wins.map(Lang::as_str) {
            ctx.ui.warn(&t!(
                en: "{LANG_ENV}={name} is set, and it wins over the language saved in fpostctl.toml: \
                     remove that variable to use the saved one",
                vi: "đang có biến {LANG_ENV}={name}, và biến này được ưu tiên hơn ngôn ngữ lưu trong \
                     fpostctl.toml: hãy bỏ biến đó để dùng ngôn ngữ đã lưu"
            ));
        }
    };
    let Some(new) = lang else {
        if ctx.ui.mode == Mode::Json {
            // `lang` is the saved one, or null; `in_use` also counts the variable and the locale.
            ctx.ui
                .json(&json!({ "lang": file.lang, "in_use": i18n::lang() }));
            return Ok(());
        }
        // Whole sentences: each language offers the other one.
        ctx.ui.info(&t!(
            en: "The language is English. To change it: `{config_language} vi`",
            vi: "Đang dùng tiếng Việt. Muốn đổi: `{config_language} en`",
            config_language = shown::command("config language")
        ));
        warn_variable(ctx, file.lang);
        return Ok(());
    };
    // Putting the old files back would bring back the old language too.
    state::refuse_unfinished_change(&ctx.dir)?;
    let changed = file.lang != Some(new);
    if ctx.dry_run {
        let name = new.as_str();
        ctx.ui.info(&if changed {
            t!(
                en: "dry run: nothing is changed. Would write lang = \"{name}\" to fpostctl.toml",
                vi: "chạy thử: không có gì thay đổi. Khi chạy thật sẽ ghi lang = \"{name}\" vào fpostctl.toml"
            )
        } else {
            t!(
                en: "dry run: nothing is changed. fpostctl.toml already has lang = \"{name}\"",
                vi: "chạy thử: không có gì thay đổi. fpostctl.toml đã có sẵn lang = \"{name}\""
            )
        });
        if ctx.ui.mode == Mode::Json {
            ctx.ui
                .json(&json!({ "dry_run": true, "lang": new, "changed": changed }));
        }
        return Ok(());
    }
    if changed {
        file.lang = Some(new);
        file.save(&ctx.dir)?;
    }
    i18n::set(new);
    if ctx.ui.mode == Mode::Json {
        ctx.ui.json(&json!({ "lang": new, "changed": changed }));
    }
    warn_variable(ctx, Some(new));
    ctx.ui.outro_ok(&t!(
        en: "The saved language is English now",
        vi: "Đã lưu ngôn ngữ: tiếng Việt"
    ));
    Ok(())
}

/// The line above the diffs of a dry run.
fn would_write(ctx: &mut Ctx) {
    ctx.ui.info(&t!(
        en: "dry run: nothing is changed. Would write:",
        vi: "chạy thử: không có gì thay đổi. Khi chạy thật sẽ ghi:"
    ));
}

/// What `config publish` was given.
pub struct PublishArgs {
    pub addresses: Vec<String>,
    pub none: bool,
    /// For `TRUSTED_PROXIES`.
    pub proxy: Vec<String>,
    pub allow_public: bool,
}

/// `config publish`: show the addresses the app is published on, or replace them, rewrite
/// `docker-compose.yml` and start a new app container on them.
pub fn publish(ctx: &mut Ctx, args: &PublishArgs) -> Result<()> {
    // Also on an init that stopped half way: a published address the machine does not have
    // stops init at "start", and this is how to change it before continuing.
    let mut file = match state::load(&ctx.dir)? {
        Some(f) if f.state.is_none() && f.answers.is_some() => f,
        _ => state::require(&ctx.dir)?,
    };
    let unfinished = file.state.is_none();
    let env_path = ctx.dir.join(".env");
    let mut env = if env_path.exists() {
        Some(read_env(&ctx.dir)?)
    } else {
        None
    };
    let trusted_now = env
        .as_ref()
        .and_then(|e| e.get("TRUSTED_PROXIES"))
        .filter(|t| !t.is_empty());
    let shared = file
        .network
        .clone()
        .or_else(|| file.answers.as_ref().and_then(|a| a.network.clone()));
    if args.addresses.is_empty() && !args.none && args.proxy.is_empty() {
        if file.proxy == Proxy::Caddy {
            let note = || {
                t!(
                    en: "the bundled Caddy reaches the app inside Docker: the app is published on \
                         nothing else, and TRUSTED_PROXIES stays empty",
                    vi: "Caddy kèm sẵn gọi blog ngay trong Docker: blog không mở ở địa chỉ nào khác, \
                         và TRUSTED_PROXIES để trống"
                )
            };
            if ctx.ui.mode == Mode::Json {
                let note = i18n::in_english(note);
                ctx.ui
                    .json(&json!({ "proxy": "caddy", "publish": [], "note": note }));
            } else {
                ctx.ui.info(&note());
            }
            return Ok(());
        }
        if ctx.ui.mode == Mode::Json {
            ctx.ui.json(&json!({
                "publish": file.publish,
                "always": "127.0.0.1:3000",
                "trusted_proxies": trusted_now,
            }));
        } else {
            ctx.ui.info(&t!(
                en: "127.0.0.1:3000 (always)",
                vi: "127.0.0.1:3000 (luôn có)"
            ));
            for p in &file.publish {
                ctx.ui.info(p);
            }
            match &trusted_now {
                Some(t) => ctx.ui.info(&t!(
                    en: "TRUSTED_PROXIES={t}",
                    vi: "TRUSTED_PROXIES={t}"
                )),
                None => match &shared {
                    Some(n) => ctx.ui.info(&t!(
                        en: "TRUSTED_PROXIES is not set: any container on the Docker network {n} \
                             (and any private address) may set the client address",
                        vi: "chưa đặt TRUSTED_PROXIES: mọi container trên Docker network {n} (và mọi \
                             địa chỉ nội bộ) đều tự đặt được địa chỉ người đọc mà blog nhận"
                    )),
                    None => ctx.ui.info(&t!(
                        en: "TRUSTED_PROXIES is not set: any private address may set the client \
                             address",
                        vi: "chưa đặt TRUSTED_PROXIES: địa chỉ nội bộ nào cũng tự đặt được địa chỉ \
                             người đọc mà blog nhận"
                    )),
                },
            }
        }
        return Ok(());
    }
    state::refuse_unfinished_change(&ctx.dir)?;
    if file.proxy == Proxy::Caddy {
        return Err(CtlError::Usage(t!(
            en: "the bundled Caddy reaches the app inside Docker and is published on 80 and 443; \
                 `config publish` is for a reverse proxy of your own (init with \"None\")",
            vi: "Caddy kèm sẵn gọi blog ngay trong Docker và mở cổng 80 và 443; `config publish` chỉ \
                 dành cho reverse proxy riêng của bạn (khi init, chọn \"Không dùng Caddy\")"
        )));
    }
    let list = if args.addresses.is_empty() && !args.none {
        // Only `--proxy`: the addresses stay.
        file.publish.clone()
    } else {
        valid_publish_list_with(&args.addresses.join(","), args.allow_public)
            .map_err(CtlError::Usage)?
    };
    // On a shared Docker network every container there reaches the app, so TRUSTED_PROXIES
    // stays needed without published addresses: `--none` keeps it then.
    let trusted: Option<Vec<String>> = if !args.proxy.is_empty() {
        Some(valid_trusted_list(&args.proxy.join(",")).map_err(CtlError::Usage)?)
    } else if args.none {
        shared.is_none().then(Vec::new)
    } else {
        None
    };
    let path = ctx.dir.join("docker-compose.yml");
    // An init stopped before "files" has no Compose file yet: it writes one from the answers.
    let old = match std::fs::read_to_string(&path) {
        Err(e) if unfinished && e.kind() == std::io::ErrorKind::NotFound => None,
        other => Some(other?),
    };
    let new = old
        .as_deref()
        .map(|o| with_published(o, &list))
        .transpose()?;
    let new_env = match (&mut env, &trusted) {
        (Some(e), Some(t)) if !(t.is_empty() && e.get("TRUSTED_PROXIES").is_none()) => {
            let before = e.to_string();
            e.set("TRUSTED_PROXIES", &t.join(","));
            let after = e.to_string();
            (after != before).then_some((before, after))
        }
        _ => None,
    };
    if ctx.dry_run {
        would_write(ctx);
        let mut diffs = Vec::new();
        if let (Some(old), Some(new)) = (&old, &new) {
            diffs.push(diff("docker-compose.yml", old, new));
        }
        if let Some((before, after)) = &new_env {
            diffs.push(diff(".env", before, after));
        }
        for d in &diffs {
            ctx.ui.raw(d);
        }
        if ctx.ui.mode == Mode::Json {
            ctx.ui.json(&json!({
                "dry_run": true,
                "publish": list,
                "trusted_proxies": trusted.as_ref().map(|t| t.join(",")),
                "diffs": diffs,
            }));
        }
        if unfinished {
            ctx.ui.info(&t!(
                en: "and save the list for `{init}`",
                vi: "và lưu danh sách này cho `{init}`",
                init = shown::command("init")
            ));
        } else {
            ctx.ui.info(&t!(
                en: "and start a new {APP} container",
                vi: "và chạy container {APP} mới"
            ));
        }
        return Ok(());
    }
    if let (Some(old), Some(new)) = (&old, &new)
        && new != old
    {
        files::replace(&path, new.as_bytes(), None)?;
    }
    if let Some((_, after)) = &new_env {
        write_private(&env_path, after)?;
    }
    if let Some(a) = file.answers.as_mut() {
        a.publish = list.clone();
        if let Some(t) = &trusted {
            a.trusted_proxies = t.clone();
        }
    }
    file.publish = list;
    file.save(&ctx.dir)?;
    let trusted_after = match &trusted {
        Some(t) => (!t.is_empty()).then(|| t.join(",")),
        None => trusted_now,
    };
    if trusted_after.is_none() {
        if !file.publish.is_empty() {
            ctx.ui.warn(&t!(
                en: "TRUSTED_PROXIES is not set: any host on that private network may set the \
                     client address sign-in rate limiting uses. Name your proxy with `--proxy <IP>`",
                vi: "chưa đặt TRUSTED_PROXIES: máy nào trong mạng nội bộ đó cũng tự đặt được địa chỉ \
                     người đọc mà blog dùng để giới hạn số lần đăng nhập. Hãy khai báo proxy của bạn \
                     bằng `--proxy <IP>`"
            ));
        } else if let Some(n) = &shared {
            ctx.ui.warn(&t!(
                en: "TRUSTED_PROXIES is not set: any container on the Docker network {n} may set \
                     the client address sign-in rate limiting uses. Name your proxy container with \
                     `--proxy <IP>`",
                vi: "chưa đặt TRUSTED_PROXIES: container nào trên Docker network {n} cũng tự đặt được \
                     địa chỉ người đọc mà blog dùng để giới hạn số lần đăng nhập. Hãy \
                     khai báo container proxy của bạn bằng `--proxy <IP>`"
            ));
        }
    }
    let result = |started: bool| {
        json!({
            "publish": file.publish,
            "always": "127.0.0.1:3000",
            "trusted_proxies": trusted_after,
            "started": started,
        })
    };
    if unfinished {
        if ctx.ui.mode == Mode::Json {
            ctx.ui.json(&result(false));
        }
        ctx.ui.outro_ok(&t!(
            en: "Saved. Run `{init}` and continue: it starts the app with these addresses",
            vi: "Đã lưu. Hãy chạy `{init}` để làm tiếp: blog sẽ chạy với các địa chỉ này",
            init = shown::command("init")
        ));
        return Ok(());
    }
    let c = Compose::new(ctx.r, &ctx.dir);
    c.recreate(APP)?;
    c.wait_healthy(APP, ctx.ui)?;
    let shown = if file.publish.is_empty() {
        t!(en: "The app is published on 127.0.0.1:3000 only", vi: "Blog chỉ mở tại 127.0.0.1:3000")
    } else {
        t!(
            en: "The app is published on 127.0.0.1:3000, {}",
            vi: "Blog đang mở tại 127.0.0.1:3000, {}",
            file.publish.join(", ")
        )
    };
    if ctx.ui.mode == Mode::Json {
        let value = result(true);
        ctx.ui.json(&value);
    }
    let proxies = trusted_after
        .map(|t| format!("; TRUSTED_PROXIES={t}"))
        .unwrap_or_default();
    ctx.ui.outro_ok(&format!("{shown}{proxies}"));
    Ok(())
}

fn cannot_read(name: &str, err: &std::io::Error) -> CtlError {
    CtlError::Failed(t!(
        en: "cannot read {name}: {err}",
        vi: "không đọc được {name}: {err}"
    ))
}

/// The files of the deployment that must read `PORTFOLIO_HOST` and do not: they are from a
/// server without the portfolio's domain.
fn without_portfolio(
    dir: &std::path::Path,
    file: &CtlFile,
    env: &crate::envfile::EnvFile,
) -> Result<Vec<String>> {
    let mut files = vec!["docker-compose.yml".to_string()];
    if file.proxy == Proxy::Caddy {
        files.push(caddyfile_name(env));
    }
    let mut out = Vec::new();
    for name in files {
        let text = std::fs::read_to_string(dir.join(&name)).map_err(|e| cannot_read(&name, &e))?;
        if !text.contains(PORTFOLIO_HOST) {
            out.push(name);
        }
    }
    Ok(out)
}

/// The Caddyfile in use, for paths and messages.
fn caddyfile_name(env: &crate::envfile::EnvFile) -> String {
    let path = caddyfile_in(env);
    path.strip_prefix("./").unwrap_or(&path).to_string()
}

/// What is left to do outside this server for the portfolio's domain `host`.
struct NextSteps {
    dns: String,
    /// The site block for a Caddy of their own; `None` with the bundled one.
    caddy: Option<String>,
}

fn next_steps(ctx: &Ctx, file: &CtlFile, host: &str) -> NextSteps {
    if file.proxy == Proxy::Caddy {
        return NextSteps {
            dns: t!(
                en: "DNS: point {host} to this server, like the blog's name. Caddy gets the \
                     certificate once the record is there",
                vi: "DNS: trỏ {host} về máy chủ này, giống như tên miền của blog. Khi bản ghi DNS đã \
                     có, Caddy sẽ tự lấy chứng chỉ HTTPS"
            ),
            caddy: None,
        };
    }
    let project = compose_project(&ctx.dir);
    let target = proxy_target(&file.publish, file.network.as_deref(), &project);
    NextSteps {
        dns: t!(
            en: "DNS: point {host} to the server your reverse proxy runs on",
            vi: "DNS: trỏ {host} về máy chủ đang chạy reverse proxy của bạn"
        ),
        caddy: Some(format!("{host} {{\n\treverse_proxy {target}\n}}\n")),
    }
}

/// The deployment's Caddyfile before and after `file`'s old addresses are written into it.
struct NewCaddyfile {
    name: String,
    before: String,
    after: String,
}

fn new_caddyfile(
    dir: &std::path::Path,
    file: &CtlFile,
    env: &crate::envfile::EnvFile,
) -> Result<NewCaddyfile> {
    let name = caddyfile_name(env);
    let before = std::fs::read_to_string(dir.join(&name)).map_err(|e| cannot_read(&name, &e))?;
    let now = Addresses::from_env(env, file.mode);
    let after = with_redirects(&before, &now, &file.old_addresses)?;
    Ok(NewCaddyfile {
        name,
        before,
        after,
    })
}

/// `config portfolio`: show the portfolio's own domain, set it or take it away, and start
/// new containers that know it.
pub fn portfolio(ctx: &mut Ctx, domain: Option<&str>, none: bool) -> Result<()> {
    let mut file = state::require(&ctx.dir)?;
    let mut env = read_env(&ctx.dir)?;
    let now = env.get(PORTFOLIO_HOST).filter(|h| !h.is_empty());
    // Where the page is without a domain: on the blog in single mode, else nowhere.
    let on_blog = match file.mode {
        DeployMode::Single => env
            .get("PUBLIC_HOST")
            .filter(|h| !h.is_empty())
            .map(|h| format!("{h}/portfolio")),
        DeployMode::Split => None,
    };
    if domain.is_none() && !none {
        if ctx.ui.mode == Mode::Json {
            ctx.ui.json(&json!({ "portfolio_host": now }));
        } else {
            match &now {
                Some(h) => ctx.ui.info(h),
                None => ctx.ui.info(&match &on_blog {
                    Some(address) => t!(
                        en: "The portfolio has no domain of its own: it is at {address}. To give it \
                             one: `{config_portfolio} me.example.com`",
                        vi: "Portfolio chưa có tên miền riêng: đang nằm ở {address}. Muốn đặt tên miền \
                             riêng: `{config_portfolio} me.example.com`",
                        config_portfolio = shown::command("config portfolio")
                    ),
                    None => t!(
                        en: "The portfolio has no domain, so it cannot be published. Set one \
                             with `{config_portfolio} me.example.com`",
                        vi: "Portfolio chưa có tên miền nên chưa đăng được. Hãy đặt tên miền bằng \
                             `{config_portfolio} me.example.com`",
                        config_portfolio = shown::command("config portfolio")
                    ),
                }),
            }
        }
        return Ok(());
    }
    state::refuse_unfinished_change(&ctx.dir)?;
    let new = domain
        .map(|d| env.portfolio_host(d, file.mode).map_err(CtlError::Usage))
        .transpose()?;
    if new.is_some() {
        let old = without_portfolio(&ctx.dir, &file, &env)?;
        if !old.is_empty() {
            return Err(CtlError::Failed(t!(
                en: "{} does not read {PORTFOLIO_HOST}: this server is from before the portfolio \
                     had a domain. Run `{update}` first; nothing was changed",
                vi: "{} không đọc {PORTFOLIO_HOST}: bản blog này còn cũ, chưa hỗ trợ tên miền riêng \
                     cho portfolio. Hãy chạy `{update}` trước; chưa có gì thay đổi",
                old.join(&t!(en: " and ", vi: " và ")),
                update = shown::command("update")
            )));
        }
    }
    let steps = || new.as_deref().map(|h| next_steps(ctx, &file, h));
    // Values in `--json`, in English; nothing else shows them then.
    let steps = if ctx.ui.mode == Mode::Json {
        i18n::in_english(steps)
    } else {
        steps()
    };
    let result = |changed: bool| {
        json!({
            "portfolio_host": new,
            "changed": changed,
            "dns": steps.as_ref().map(|s| &s.dns),
            "caddy": steps.as_ref().and_then(|s| s.caddy.as_ref()),
        })
    };
    let show_steps = |ctx: &mut Ctx| {
        let Some(steps) = steps.as_ref().filter(|_| ctx.ui.mode != Mode::Json) else {
            return;
        };
        ctx.ui.info(&steps.dns);
        if let Some(block) = &steps.caddy {
            ctx.ui.info(&t!(
                en: "Reverse proxy: send the name to the app with its own Host header. For Caddy \
                     (put the address your proxy reaches the app at):",
                vi: "Reverse proxy: chuyển tên miền này tới blog và giữ nguyên header Host. Với Caddy \
                     (ghi địa chỉ mà proxy của bạn gọi được blog):"
            ));
            ctx.ui.raw(block);
        }
    };
    // A name the blog had before stops redirecting when the portfolio takes it.
    let old_addresses = match &new {
        Some(host) => address::without(&file.old_addresses, host),
        None => file.old_addresses.clone(),
    };
    let was_old = old_addresses != file.old_addresses;
    file.old_addresses = old_addresses;
    if new == now && !was_old {
        if ctx.ui.mode == Mode::Json {
            ctx.ui.json(&result(false));
        }
        show_steps(ctx);
        ctx.ui.outro_ok(&match &new {
            Some(h) => t!(
                en: "The portfolio's domain is already {h}: nothing to change",
                vi: "Tên miền của portfolio đã là {h}: không cần đổi gì"
            ),
            None => t!(
                en: "The portfolio has no domain: nothing to change",
                vi: "Portfolio không có tên miền riêng: không cần đổi gì"
            ),
        });
        return Ok(());
    }
    let before = env.to_string();
    env.set(PORTFOLIO_HOST, new.as_deref().unwrap_or_default());
    let after = env.to_string();
    let caddy = file.proxy == Proxy::Caddy;
    let caddyfile = if caddy && was_old {
        Some(new_caddyfile(&ctx.dir, &file, &env)?)
    } else {
        None
    };
    if ctx.dry_run {
        would_write(ctx);
        let mut diffs = vec![diff(".env", &before, &after)];
        if let Some(c) = &caddyfile {
            diffs.push(diff(&c.name, &c.before, &c.after));
        }
        for d in &diffs {
            ctx.ui.raw(d);
        }
        if ctx.ui.mode == Mode::Json {
            ctx.ui.json(&json!({
                "dry_run": true,
                "portfolio_host": new,
                "diffs": diffs,
            }));
        }
        ctx.ui.info(&if caddy {
            t!(
                en: "and start a new {APP} container and a new caddy container",
                vi: "và chạy container {APP} mới cùng container caddy mới"
            )
        } else {
            t!(
                en: "and start a new {APP} container",
                vi: "và chạy container {APP} mới"
            )
        });
        return Ok(());
    }
    if let (None, Some(h)) = (&new, &now)
        && !ctx.ui.confirm(
            &match &on_blog {
                Some(address) => t!(
                    en: "Take {h} away? The portfolio is at {address} then",
                    vi: "Bỏ tên miền {h}? Khi đó portfolio sẽ nằm ở {address}"
                ),
                None => t!(
                    en: "Take {h} away? Nobody can open the portfolio then; its content stays",
                    vi: "Bỏ tên miền {h}? Khi đó không ai mở được portfolio; nội dung vẫn được giữ"
                ),
            },
            false,
        )?
    {
        ctx.ui
            .outro_ok(&t!(en: "Nothing was changed", vi: "Chưa có gì thay đổi"));
        return Ok(());
    }
    if caddy {
        let change = Change {
            portfolio: Some(new.as_deref().unwrap_or_default()),
            caddyfile: caddyfile.as_ref().map(|c| c.after.as_str()),
        };
        refuse_unreadable_caddyfile(ctx, &env, change)?;
    }
    let state_before = std::fs::read(ctx.dir.join(FILE_NAME))?;
    // `.env` last: when this stops half way, the same command does the rest.
    if let Some(c) = &caddyfile {
        files::replace(&ctx.dir.join(&c.name), c.after.as_bytes(), None)?;
    }
    if was_old {
        file.save(&ctx.dir)?;
    }
    write_private(&ctx.dir.join(".env"), &after)?;
    let c = Compose::new(ctx.r, &ctx.dir);
    c.recreate(APP)?;
    c.wait_healthy(APP, ctx.ui)?;
    if caddy {
        // Its configuration reads the name from its environment.
        let runs = c
            .recreate("caddy")
            .and_then(|()| c.wait_running("caddy", ctx.ui));
        if let Err(err) = runs {
            let old = BeforePortfolio {
                env: &before,
                state: was_old.then_some(&state_before),
                caddyfile: caddyfile.as_ref(),
            };
            return Err(old.put_back(ctx, &err));
        }
    }
    if ctx.ui.mode == Mode::Json {
        ctx.ui.json(&result(true));
    }
    show_steps(ctx);
    ctx.ui.outro_ok(&match &new {
        Some(h) => t!(
            en: "The portfolio's domain is {h}. Publish the page in the admin",
            vi: "Tên miền của portfolio là {h}. Hãy đăng trang này trong trang admin"
        ),
        None => match &on_blog {
            Some(address) => t!(
                en: "The portfolio is at {address} now",
                vi: "Portfolio giờ nằm ở {address}"
            ),
            None => t!(
                en: "The portfolio has no domain now",
                vi: "Portfolio giờ không có tên miền"
            ),
        },
    });
    Ok(())
}

/// The files as they were before `config portfolio` wrote them.
struct BeforePortfolio<'a> {
    env: &'a str,
    /// `fpostctl.toml`, when it was written.
    state: Option<&'a Vec<u8>>,
    caddyfile: Option<&'a NewCaddyfile>,
}

impl BeforePortfolio<'_> {
    /// Puts the files back, because Caddy does not run with the new ones (`err`), and starts
    /// new containers from them. The value is the error to end with.
    fn put_back(&self, ctx: &mut Ctx, err: &CtlError) -> CtlError {
        ctx.ui.warn(&err.to_string());
        let first_line =
            |e: &CtlError| e.to_string().lines().next().unwrap_or_default().to_string();
        let reason = first_line(err);
        let logs = shown::command("logs");
        CtlError::Failed(match self.try_put_back(ctx).map_err(|e| first_line(&e)) {
            Ok(()) => t!(
                en: "Caddy does not run with this change ({reason}). Everything was put back: the portfolio's domain is as it was",
                vi: "Caddy không chạy được với thay đổi này ({reason}). Mọi thứ đã được đưa lại như cũ: tên miền của portfolio vẫn như trước"
            ),
            Err(e) => t!(
                en: "Caddy does not run with this change ({reason}). The old files could not all be put back, or Caddy does not run with them either: {e}. `{logs} --caddy` shows Caddy's logs",
                vi: "Caddy không chạy được với thay đổi này ({reason}). Chưa đưa lại như cũ được hết, hoặc Caddy vẫn không chạy với các tệp cũ: {e}. Xem log của Caddy bằng `{logs} --caddy`"
            ),
        })
    }

    /// `.env` first: when this stops half way, the same command makes the whole change again.
    fn try_put_back(&self, ctx: &mut Ctx) -> Result<()> {
        write_private(&ctx.dir.join(".env"), self.env)?;
        if let Some(state) = self.state {
            files::replace(&ctx.dir.join(FILE_NAME), state, None)?;
        }
        if let Some(c) = self.caddyfile {
            files::replace(&ctx.dir.join(&c.name), c.before.as_bytes(), None)?;
        }
        let c = Compose::new(ctx.r, &ctx.dir);
        let app = c.recreate(APP).and_then(|()| c.wait_healthy(APP, ctx.ui));
        // Also when the app is not well: Caddy must not keep the new name.
        c.recreate("caddy")?;
        c.wait_running("caddy", ctx.ui)?;
        app
    }
}

pub fn print_proxy_config(ctx: &mut Ctx) -> Result<()> {
    // The running version's file when there is one and GitHub answers; else the built-in copy.
    let file = CtlFile::load(&ctx.dir).ok().flatten();
    // The addresses of this deployment, also while its init is stopped half way.
    let (publish, network) = file
        .as_ref()
        .map(|f| match (&f.state, &f.answers) {
            (None, Some(a)) => (a.publish.clone(), a.network.clone()),
            _ => (f.publish.clone(), f.network.clone()),
        })
        .unwrap_or_default();
    if file.as_ref().is_some_and(|f| f.proxy == Proxy::Caddy) {
        let note = || {
            t!(
                en: "this deployment runs the bundled Caddy, which reaches the app inside Docker: \
                     there is no reverse proxy to configure. The settings below are for a \
                     deployment without it",
                vi: "blog này dùng Caddy kèm sẵn, gọi blog ngay trong Docker: không có reverse proxy \
                     nào cần cấu hình. Phần dưới đây dành cho blog không dùng Caddy kèm sẵn"
            )
        };
        if ctx.ui.mode == Mode::Json {
            let note = i18n::in_english(note);
            ctx.ui.json(&json!({ "proxy": "caddy", "note": note }));
            return Ok(());
        }
        ctx.ui.warn(&note());
    }
    let project = crate::templates::compose_project(&ctx.dir);
    let running = file
        .and_then(|f| f.state)
        .map(|s| format!("v{}", s.version.trim_start_matches('v')));
    let remote = running
        .and_then(|tag| release::file_at(ctx.r, &tag, "deploy/docker-compose.no-proxy.yml").ok());
    let (text, offline) = match remote {
        Some(t) => (t, false),
        None => (EMBEDDED_NO_PROXY.to_string(), true),
    };
    if offline {
        ctx.ui.info(&t!(
            en: "(offline: using the copy built into fpostctl)",
            vi: "(không tải được từ GitHub: dùng bản có sẵn trong fpostctl)"
        ));
    }
    let config = || proxy_requirements(&text, &publish, network.as_deref(), &project);
    let config = if ctx.ui.mode == Mode::Json {
        i18n::in_english(config)
    } else {
        config()
    };
    if ctx.ui.mode == Mode::Json {
        ctx.ui.json(&json!({
            "publish": publish,
            "network": network,
            "app_on_network": network.as_ref().map(|_| crate::templates::network_app(&project)),
            "offline": offline,
            "text": config.trim_end(),
        }));
    } else {
        ctx.ui.raw(config.trim_end());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testutil::{CADDY_TYPO, NO_IMAGE};
    use crate::commands::testutil::{deployment, same_json};
    use crate::error::CtlError;
    use crate::runner::fake::FakeRunner;
    use crate::runner::{HttpResp, Out};
    use crate::ui::{Mode, Ui};

    const P: &str = "docker compose --project-directory";

    fn out(code: i32, stdout: &str, stderr: &str) -> Out {
        Out {
            code,
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    fn resp(status: u16) -> std::result::Result<HttpResp, String> {
        Ok(HttpResp {
            status,
            body: String::new(),
            millis: 5,
        })
    }

    const CADDY_PS: &str = "{\"Service\":\"caddy\",\"State\":\"running\",\"Health\":\"\"}\n";

    /// A complete deployment whose `.env` is valid for split mode.
    fn good(dir: &std::path::Path) {
        std::fs::write(
            dir.join(".env"),
            format!(
                "DEPLOY_MODE=split\nPUBLIC_HOST=blog.example\nADMIN_HOST=admin.example\n\
                 PAGES_HOST=pages.example\nSESSION_SECRET=0123456789abcdef0123456789abcdef0123\n\
                 ACME_EMAIL=me@blog.example\nFEATHERPOST_VERSION=0.4.2\nDATA_PATH={}/data\n",
                dir.display()
            ),
        )
        .unwrap();
        std::fs::write(dir.join("docker-compose.yml"), "services: {}\n").unwrap();
        std::fs::write(
            dir.join("Caddyfile.split"),
            "import /etc/caddy/custom/*.caddy\nblog.example {}\n",
        )
        .unwrap();
    }

    fn script_ok(r: &FakeRunner) {
        r.on(&format!("{P} "), out(0, CADDY_PS, ""));
        r.on_http("https://blog.example/healthz", resp(200));
        r.on_http("https://admin.example/healthz", resp(200));
        r.on_http("https://pages.example/healthz", resp(200));
    }

    fn ctx_run(
        dir: std::path::PathBuf,
        r: &FakeRunner,
        mode: Mode,
    ) -> (Result<()>, crate::ui::Captured) {
        let (mut ui, cap) = Ui::capture(mode, false);
        let res = check(&mut Ctx {
            dir,
            r,
            ui: &mut ui,
            dry_run: false,
        });
        (res, cap)
    }

    #[test]
    fn check_reports_all_findings_then_fails() {
        let (_t, dir) = deployment(5);
        // no compose file, no Caddyfile import, hosts down, caddy invalid
        std::fs::write(dir.join("Caddyfile.split"), "blog.example {}\n").unwrap();
        let r = FakeRunner::new();
        r.on(
            &format!("{P} {} run --rm --no-deps -T", dir.display()),
            out(1, "", CADDY_TYPO),
        );
        r.on(&format!("{P} "), out(0, CADDY_PS, ""));
        r.on_http(
            "https://blog.example/healthz",
            Err("connection refused".into()),
        );
        r.on_http("https://admin.example/healthz", resp(200));
        r.on_http("https://pages.example/healthz", resp(200));
        let (res, cap) = ctx_run(dir, &r, Mode::Plain);
        let err = res.unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err:?}");
        let o = cap.out();
        for want in [
            "docker-compose.yml",
            "error: caddy: adapting config using caddyfile: /etc/caddy/custom/custom.caddy:1: \
             unrecognized directive: heder\n",
            "blog.example",
            "connection refused",
            "DEPLOY_MODE",
        ] {
            assert!(o.contains(want), "missing `{want}` in:\n{o}");
        }
        assert!(!o.contains("hunter2"), "{o}");
    }

    #[test]
    fn check_passes_on_a_good_deployment() {
        let (_t, dir) = deployment(5);
        good(&dir);
        let r = FakeRunner::new();
        script_ok(&r);
        // The check of the Caddyfile and `ps` share a prefix: one answer (exit 0) does for both.
        let (res, cap) = ctx_run(dir, &r, Mode::Plain);
        res.unwrap_or_else(|e| panic!("{e}\n{}", cap.out()));
        assert!(!cap.out().contains("hunter2"));
    }

    #[test]
    fn check_warns_when_caddyfile_lacks_custom_import() {
        let (_t, dir) = deployment(5);
        good(&dir);
        std::fs::write(dir.join("Caddyfile.split"), "blog.example {}\n").unwrap();
        let r = FakeRunner::new();
        script_ok(&r);
        let (res, cap) = ctx_run(dir, &r, Mode::Plain);
        res.unwrap_or_else(|e| panic!("{e}\n{}", cap.out()));
        let o = cap.out();
        assert!(o.contains("warning:"), "{o}");
        assert!(o.contains("caddy.d"), "{o}");
    }

    #[test]
    fn check_warns_when_caddy_is_not_running() {
        let (_t, dir) = deployment(5);
        good(&dir);
        let r = FakeRunner::new();
        r.on(&format!("{P} "), out(0, "", ""));
        r.on_http("https://blog.example/healthz", resp(200));
        r.on_http("https://admin.example/healthz", resp(200));
        r.on_http("https://pages.example/healthz", resp(200));
        let (res, cap) = ctx_run(dir, &r, Mode::Plain);
        res.unwrap_or_else(|e| panic!("{e}\n{}", cap.out()));
        assert!(
            cap.out()
                .contains("warning: Caddyfile.split: caddy is not running\n"),
            "{}",
            cap.out()
        );
        assert_eq!(caddy_checks(&r).len(), 1);
    }

    /// The commands that asked a new container of Caddy.
    fn caddy_checks(r: &FakeRunner) -> Vec<String> {
        let mut calls = r.calls();
        calls.retain(|c| c.contains(" caddy validate "));
        calls
    }

    /// A good deployment where Caddy is `state` and a new container of it prints `said`.
    fn check_with(state: &str, said: &str) -> String {
        let (_t, dir) = deployment(5);
        good(&dir);
        let r = FakeRunner::new();
        r.on(&format!("{P} {} ps", dir.display()), caddy_is(state));
        r.on(&format!("{P} {} run", dir.display()), out(1, "", said));
        script_ok(&r);
        let (res, cap) = ctx_run(dir, &r, Mode::Plain);
        assert!(res.is_err(), "{}", cap.out());
        cap.out()
    }

    /// The typo is what keeps Caddy down, so this is when the line must be named.
    #[test]
    fn check_names_the_line_that_keeps_caddy_from_starting() {
        for state in ["restarting", "exited"] {
            let o = check_with(state, CADDY_TYPO);
            assert!(o.contains("custom.caddy:1: unrecognized directive"), "{o}");
            assert!(o.contains("caddy is not running\n"), "{o}");
        }
    }

    #[test]
    fn check_does_not_blame_the_caddyfile_for_docker() {
        let o = check_with("running", NO_IMAGE);
        assert!(
            o.contains(
                "error: caddy: could not check Caddy's configuration: Error response from daemon: \
                 failed to resolve reference"
            ),
            "{o}"
        );
        assert!(!o.contains("Pulling"), "{o}");
    }

    /// Docker would make a folder, owned by root, in the place of what is missing.
    #[test]
    fn check_runs_nothing_when_a_mounted_file_or_folder_is_missing() {
        for (name, want) in [
            ("Caddyfile.split", "error: Caddyfile.split: is missing"),
            ("mine/Caddyfile", "error: ./mine/Caddyfile: "),
            ("caddy.d", "error: caddy.d: "),
        ] {
            let (_t, dir) = deployment(5);
            with_caddy(&dir);
            if name == "mine/Caddyfile" {
                // A folder that Docker made earlier is no better.
                std::fs::create_dir_all(dir.join(name)).unwrap();
                let env = env_of(&dir) + "CADDYFILE=./mine/Caddyfile\n";
                std::fs::write(dir.join(".env"), env).unwrap();
            } else if name == "caddy.d" {
                std::fs::remove_dir(dir.join(name)).unwrap();
            } else {
                std::fs::remove_file(dir.join(name)).unwrap();
            }
            let r = FakeRunner::new();
            script_ok(&r);
            let (res, cap) = ctx_run(dir, &r, Mode::Plain);
            let o = cap.out();
            assert!(res.is_err(), "{o}");
            assert!(o.contains(want), "missing `{want}` in:\n{o}");
            assert_eq!(o.matches("error: ").count(), 1, "{o}");
            assert!(caddy_checks(&r).is_empty(), "{:?}", r.calls());
        }
    }

    #[test]
    fn a_missing_file_is_taken_from_the_newest_snapshot_that_has_it() {
        let (_t, dir) = deployment(5);
        with_caddy(&dir);
        std::fs::remove_file(dir.join("Caddyfile.split")).unwrap();
        for (name, has_it) in [
            ("20261211-100000-manual", true),
            ("20261212-100000-manual", true),
            ("20261213-100000-manual", false),
        ] {
            let config = dir.join("snapshots").join(name).join("config");
            std::fs::create_dir_all(&config).unwrap();
            for archive in ["files.tar.gz", "db.tar.gz"] {
                std::fs::write(config.with_file_name(archive), "").unwrap();
            }
            if has_it {
                std::fs::write(config.join("Caddyfile.split"), "").unwrap();
            }
        }
        let r = FakeRunner::new();
        script_ok(&r);
        let (res, cap) = ctx_run(dir, &r, Mode::Plain);
        let o = cap.out();
        assert!(res.is_err(), "{o}");
        let saved = "snapshots/20261212-100000-manual/config/Caddyfile.split";
        assert!(o.contains(saved), "{o}");
        assert!(!o.contains("fpostctl init"), "{o}");
    }

    #[test]
    fn a_public_address_that_this_machine_cannot_open_is_only_a_warning() {
        let (_t, dir) = deployment(5);
        with_caddy(&dir);
        let r = FakeRunner::new();
        // Before the usual answers: the first script that fits counts.
        r.on_http("https://blog.example/healthz", Err("timeout".into()));
        r.on_http(
            "here https://blog.example/healthz",
            Ok(crate::runner::HttpResp {
                status: 200,
                body: String::new(),
                millis: 3,
            }),
        );
        r.on(
            "ip -j addr",
            Out {
                code: 0,
                stdout: r#"[{"addr_info":[{"local":"203.0.113.7"}]}]"#.into(),
                stderr: String::new(),
            },
        );
        r.on_resolve("blog.example", vec!["203.0.113.7".parse().unwrap()]);
        script_ok(&r);
        let (res, cap) = ctx_run(dir, &r, Mode::Plain);
        let o = cap.out();
        assert!(res.is_ok(), "{res:?} {o}");
        let want = "warning: blog.example: works on this machine";
        assert!(o.contains(want), "{o}");
    }

    #[test]
    fn check_json_lists_findings_and_ok() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        script_ok(&r);
        let (res, cap) = ctx_run(dir, &r, Mode::Json);
        assert!(res.is_err());
        let v: serde_json::Value = serde_json::from_str(cap.out().trim()).unwrap();
        assert_eq!(v["ok"], false);
        assert!(!v["findings"].as_array().unwrap().is_empty());
        assert!(v["findings"][0]["level"].is_string());
        assert!(!cap.out().contains("hunter2"));
    }

    #[test]
    fn check_without_a_deployment_is_a_usage_error() {
        let tmp = tempfile::tempdir().unwrap();
        let r = FakeRunner::new();
        let (res, _cap) = ctx_run(tmp.path().to_path_buf(), &r, Mode::Plain);
        assert!(matches!(res.unwrap_err(), CtlError::Usage(_)));
    }

    #[test]
    fn print_proxy_config_works_offline() {
        let tmp = tempfile::tempdir().unwrap();
        let r = FakeRunner::new();
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        print_proxy_config(&mut Ctx {
            dir: tmp.path().to_path_buf(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let o = cap.out();
        assert!(o.contains("Caddy example"), "{o}");
        assert!(o.contains("Nginx example"), "{o}");
        assert!(
            o.contains("(offline: using the copy built into fpostctl)"),
            "{o}"
        );
    }

    #[test]
    fn print_proxy_config_prefers_the_running_tag() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on_http(
            "https://raw.githubusercontent.com/featherpost/featherpost/v0.4.2/deploy/docker-compose.no-proxy.yml",
            Ok(HttpResp {
                status: 200,
                body: "# Remote requirement line\nservices: {}\n".into(),
                millis: 1,
            }),
        );
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        print_proxy_config(&mut Ctx {
            dir,
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let o = cap.out();
        assert!(o.contains("Remote requirement line"), "{o}");
        assert!(!o.contains("offline"), "{o}");
    }

    fn publish_run(
        dir: &std::path::Path,
        r: &FakeRunner,
        addresses: &[&str],
        none: bool,
    ) -> (Result<()>, crate::ui::Captured) {
        let (mut ui, cap) = Ui::capture(Mode::Plain, true);
        let addresses: Vec<String> = addresses.iter().map(|a| a.to_string()).collect();
        let res = publish(
            &mut Ctx {
                dir: dir.to_path_buf(),
                r,
                ui: &mut ui,
                dry_run: false,
            },
            &PublishArgs {
                addresses,
                none,
                proxy: Vec::new(),
                allow_public: false,
            },
        );
        (res, cap)
    }

    /// The test deployment, without Caddy, with the real no-proxy Compose file.
    fn no_proxy(dir: &std::path::Path) {
        let mut file = CtlFile::load(dir).unwrap().unwrap();
        file.proxy = Proxy::None;
        file.save(dir).unwrap();
        std::fs::write(dir.join("docker-compose.yml"), EMBEDDED_NO_PROXY).unwrap();
    }

    #[test]
    fn publish_rewrites_compose_saves_the_list_and_recreates_the_app() {
        let (_t, dir) = deployment(5);
        no_proxy(&dir);
        let r = FakeRunner::new();
        r.on(
            &format!("{P} "),
            out(
                0,
                "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n",
                "",
            ),
        );
        let (res, cap) = publish_run(&dir, &r, &["10.0.0.5:3000", "10.8.0.5:3000"], false);
        res.unwrap();
        let compose = std::fs::read_to_string(dir.join("docker-compose.yml")).unwrap();
        assert!(
            compose.contains("- \"10.0.0.5:3000:3000\"  # fpostctl publish"),
            "{compose}"
        );
        assert!(
            compose.contains("- \"10.8.0.5:3000:3000\"  # fpostctl publish"),
            "{compose}"
        );
        let file = CtlFile::load(&dir).unwrap().unwrap();
        assert_eq!(file.publish, ["10.0.0.5:3000", "10.8.0.5:3000"]);
        assert!(
            r.calls()
                .iter()
                .any(|c| c.ends_with("up -d --force-recreate featherpost")),
            "{:?}",
            r.calls()
        );
        assert!(cap.out().contains("10.8.0.5:3000"), "{}", cap.out());

        // --none takes them away again.
        let (res, _) = publish_run(&dir, &r, &[], true);
        res.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("docker-compose.yml")).unwrap(),
            EMBEDDED_NO_PROXY
        );
        assert!(CtlFile::load(&dir).unwrap().unwrap().publish.is_empty());
    }

    #[test]
    fn publish_without_addresses_lists_them_and_changes_nothing() {
        let (_t, dir) = deployment(5);
        no_proxy(&dir);
        let r = FakeRunner::new();
        let (res, cap) = publish_run(&dir, &r, &[], false);
        res.unwrap();
        assert!(
            cap.out().contains("127.0.0.1:3000 (always)"),
            "{}",
            cap.out()
        );
        assert!(r.calls().is_empty());
    }

    #[test]
    fn publish_refuses_caddy_and_bad_addresses() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        let (res, _) = publish_run(&dir, &r, &["10.0.0.5:3000"], false);
        assert!(
            matches!(res, Err(CtlError::Usage(ref m)) if m.contains("Caddy")),
            "{res:?}"
        );
        no_proxy(&dir);
        let (res, _) = publish_run(&dir, &r, &["0.0.0.0:3000"], false);
        assert!(
            matches!(res, Err(CtlError::Usage(ref m)) if m.contains("every address")),
            "{res:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("docker-compose.yml")).unwrap(),
            EMBEDDED_NO_PROXY
        );
        assert!(r.calls().is_empty());
    }

    /// The test deployment as an init that stopped at "start", with `publish` in its answers.
    fn stopped_init(dir: &std::path::Path, publish: &[&str]) {
        no_proxy(dir);
        let mut file = CtlFile::load(dir).unwrap().unwrap();
        file.state = None;
        file.init_step = Some(5);
        file.publish = publish.iter().map(|p| p.to_string()).collect();
        file.answers = Some(crate::state::InitAnswers {
            mode: DeployMode::Single,
            public_host: "blog.example.com".into(),
            admin_host: None,
            pages_host: None,
            proxy: Proxy::None,
            acme_email: None,
            data_path: "/srv/featherpost/data".into(),
            publish: file.publish.clone(),
            network: None,
            network_new: false,
            network_subnet: None,
            trusted_proxies: Vec::new(),
        });
        file.save(dir).unwrap();
        let compose = with_published(EMBEDDED_NO_PROXY, &file.publish).unwrap();
        std::fs::write(dir.join("docker-compose.yml"), compose).unwrap();
    }

    #[test]
    fn publish_on_a_stopped_init_saves_for_init_and_starts_nothing() {
        let (_t, dir) = deployment(5);
        stopped_init(&dir, &["192.168.0.163:3000"]);
        let r = FakeRunner::new();
        let (res, cap) = publish_run(&dir, &r, &[], true);
        res.unwrap();
        let compose = std::fs::read_to_string(dir.join("docker-compose.yml")).unwrap();
        assert_eq!(compose, EMBEDDED_NO_PROXY);
        let file = CtlFile::load(&dir).unwrap().unwrap();
        assert!(file.publish.is_empty());
        assert!(file.answers.unwrap().publish.is_empty());
        assert!(file.state.is_none() && file.init_step == Some(5));
        assert!(
            cap.out().contains("Run `fpostctl init` and continue"),
            "{}",
            cap.out()
        );
        assert!(r.calls().is_empty());
    }

    #[test]
    fn publish_on_an_init_stopped_before_the_files_keeps_the_answers_only() {
        let (_t, dir) = deployment(5);
        stopped_init(&dir, &[]);
        std::fs::remove_file(dir.join("docker-compose.yml")).unwrap();
        let r = FakeRunner::new();
        let (res, _) = publish_run(&dir, &r, &["10.0.0.5:3000"], false);
        res.unwrap();
        assert!(!dir.join("docker-compose.yml").exists());
        let file = CtlFile::load(&dir).unwrap().unwrap();
        assert_eq!(file.answers.unwrap().publish, ["10.0.0.5:3000"]);
        assert!(r.calls().is_empty());
    }

    #[test]
    fn publish_without_any_init_points_to_init() {
        let t = tempfile::tempdir().unwrap();
        let r = FakeRunner::new();
        let (res, _) = publish_run(t.path(), &r, &["10.0.0.5:3000"], false);
        assert!(
            matches!(res, Err(CtlError::Usage(ref m)) if m.contains("run fpostctl init")),
            "{res:?}"
        );
    }

    fn publish_with(
        dir: &std::path::Path,
        r: &FakeRunner,
        args: PublishArgs,
    ) -> (Result<()>, crate::ui::Captured) {
        let (mut ui, cap) = Ui::capture(Mode::Plain, true);
        let res = publish(
            &mut Ctx {
                dir: dir.to_path_buf(),
                r,
                ui: &mut ui,
                dry_run: false,
            },
            &args,
        );
        (res, cap)
    }

    fn healthy(r: &FakeRunner) {
        r.on(
            &format!("{P} "),
            out(
                0,
                "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n",
                "",
            ),
        );
    }

    fn env_value(dir: &std::path::Path, key: &str) -> Option<String> {
        read_env(dir).unwrap().get(key)
    }

    #[test]
    fn publish_with_proxy_writes_trusted_proxies_and_none_drops_it() {
        let (_t, dir) = deployment(5);
        no_proxy(&dir);
        let r = FakeRunner::new();
        healthy(&r);
        let args = |a: &[&str], p: &[&str], none| PublishArgs {
            addresses: a.iter().map(|s| s.to_string()).collect(),
            none,
            proxy: p.iter().map(|s| s.to_string()).collect(),
            allow_public: false,
        };
        let (res, cap) = publish_with(&dir, &r, args(&["10.0.0.5:3000"], &["10.0.0.2"], false));
        res.unwrap();
        assert_eq!(
            env_value(&dir, "TRUSTED_PROXIES").as_deref(),
            Some("10.0.0.2")
        );
        assert!(
            cap.out().contains("TRUSTED_PROXIES=10.0.0.2"),
            "{}",
            cap.out()
        );

        // `--proxy` alone changes the proxy and keeps the addresses.
        let (res, _) = publish_with(&dir, &r, args(&[], &["10.0.0.3"], false));
        res.unwrap();
        assert_eq!(
            env_value(&dir, "TRUSTED_PROXIES").as_deref(),
            Some("10.0.0.3")
        );
        assert_eq!(
            CtlFile::load(&dir).unwrap().unwrap().publish,
            ["10.0.0.5:3000"]
        );

        let (res, _) = publish_with(&dir, &r, args(&[], &[], true));
        res.unwrap();
        assert_eq!(env_value(&dir, "TRUSTED_PROXIES").as_deref(), Some(""));
        assert!(CtlFile::load(&dir).unwrap().unwrap().publish.is_empty());
    }

    #[test]
    fn check_reads_trusted_proxies() {
        let (_t, dir) = deployment(5);
        no_proxy(&dir);
        let file = CtlFile::load(&dir).unwrap().unwrap();
        let env = |v: &str| crate::envfile::EnvFile::parse(&format!("TRUSTED_PROXIES={v}\n"));
        let keys = |f: Vec<Finding>| -> Vec<(Level, String)> {
            f.into_iter().map(|f| (f.level, f.message)).collect()
        };
        let bad = keys(trusted_findings(&env("proxy.lan"), &file));
        assert!(
            bad.iter()
                .any(|(l, m)| *l == Level::Error && m.contains("does not start")),
            "{bad:?}"
        );
        assert!(trusted_findings(&env("10.0.0.2"), &file).is_empty());
        assert!(trusted_findings(&env(""), &file).is_empty());

        let mut shared = file.clone();
        shared.network = Some("proxy".into());
        let w = keys(trusted_findings(&env(""), &shared));
        assert!(w.iter().any(|(_, m)| m.contains("network proxy")), "{w:?}");
        let mut published = file.clone();
        published.publish = vec!["10.0.0.5:3000".into()];
        let w = keys(trusted_findings(&env(""), &published));
        assert!(w.iter().any(|(_, m)| m.contains("other servers")), "{w:?}");
        let mut caddy = file;
        caddy.proxy = Proxy::Caddy;
        let w = keys(trusted_findings(&env("10.0.0.2"), &caddy));
        assert!(w.iter().any(|(_, m)| m.contains("bundled Caddy")), "{w:?}");
    }

    #[test]
    fn check_warns_when_no_trusted_address_is_on_the_shared_network() {
        let (_t, dir) = deployment(5);
        no_proxy(&dir);
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.network = Some("proxy".into());
        let env = |v: &str| crate::envfile::EnvFile::parse(&format!("TRUSTED_PROXIES={v}\n"));
        let found = |r: &FakeRunner, v: &str| {
            let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
            let ctx = Ctx {
                dir: dir.clone(),
                r,
                ui: &mut ui,
                dry_run: false,
            };
            container_trust(&ctx, &env(v), &file)
        };
        let r = FakeRunner::new();
        r.on(
            "docker network inspect",
            Out {
                code: 0,
                stdout: "172.31.250.0/24 \n".into(),
                stderr: String::new(),
            },
        );
        let w = found(&r, "10.0.0.2");
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].message.contains("network proxy (172.31.250.0/24)"),
            "{w:?}"
        );
        assert!(w[0].message.contains("--proxy 10.0.0.2,<IP>"), "{w:?}");
        assert!(found(&r, "10.0.0.2,172.31.250.50").is_empty());
        assert!(found(&r, "").is_empty());
        // Docker cannot say: no guess.
        assert!(found(&FakeRunner::new(), "10.0.0.2").is_empty());
    }

    #[test]
    fn none_with_proxy_sets_the_proxy_container() {
        let (_t, dir) = deployment(5);
        no_proxy(&dir);
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.network = Some("proxy".into());
        file.save(&dir).unwrap();
        let r = FakeRunner::new();
        healthy(&r);
        let args = |a: &[&str], p: &[&str], none| PublishArgs {
            addresses: a.iter().map(|s| s.to_string()).collect(),
            none,
            proxy: p.iter().map(|s| s.to_string()).collect(),
            allow_public: false,
        };
        let (res, _) = publish_with(&dir, &r, args(&["10.0.0.5:3000"], &["10.0.0.2"], false));
        res.unwrap();
        let (res, _) = publish_with(&dir, &r, args(&[], &["172.20.0.5"], true));
        res.unwrap();
        assert_eq!(
            env_value(&dir, "TRUSTED_PROXIES").as_deref(),
            Some("172.20.0.5")
        );
        assert!(CtlFile::load(&dir).unwrap().unwrap().publish.is_empty());
    }

    #[test]
    fn none_keeps_trusted_proxies_on_a_shared_network() {
        let (_t, dir) = deployment(5);
        no_proxy(&dir);
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.network = Some("proxy".into());
        file.save(&dir).unwrap();
        let r = FakeRunner::new();
        healthy(&r);
        let args = |a: &[&str], p: &[&str], none| PublishArgs {
            addresses: a.iter().map(|s| s.to_string()).collect(),
            none,
            proxy: p.iter().map(|s| s.to_string()).collect(),
            allow_public: false,
        };
        let (res, _) = publish_with(&dir, &r, args(&["10.0.0.5:3000"], &["172.20.0.5"], false));
        res.unwrap();
        let (res, cap) = publish_with(&dir, &r, args(&[], &[], true));
        res.unwrap();
        assert_eq!(
            env_value(&dir, "TRUSTED_PROXIES").as_deref(),
            Some("172.20.0.5")
        );
        assert!(CtlFile::load(&dir).unwrap().unwrap().publish.is_empty());
        assert!(
            cap.out().contains("TRUSTED_PROXIES=172.20.0.5"),
            "{}",
            cap.out()
        );

        // Without one, the warning names the network.
        let mut env = std::fs::read_to_string(dir.join(".env")).unwrap();
        env = env.replace("TRUSTED_PROXIES=172.20.0.5", "TRUSTED_PROXIES=");
        std::fs::write(dir.join(".env"), env).unwrap();
        let (res, cap) = publish_with(&dir, &r, args(&[], &[], true));
        res.unwrap();
        let all = format!("{}{}", cap.out(), cap.err());
        assert!(
            all.contains("any container on the Docker network proxy"),
            "{all}"
        );
    }

    #[test]
    fn publish_without_a_proxy_warns_and_public_needs_allow_public() {
        let (_t, dir) = deployment(5);
        no_proxy(&dir);
        let r = FakeRunner::new();
        healthy(&r);
        let mut a = PublishArgs {
            addresses: vec!["10.0.0.5:3000".into()],
            none: false,
            proxy: Vec::new(),
            allow_public: false,
        };
        let (res, cap) = publish_with(&dir, &r, PublishArgs { ..a });
        res.unwrap();
        assert!(
            cap.out().contains("TRUSTED_PROXIES is not set"),
            "{}",
            cap.out()
        );

        a = PublishArgs {
            addresses: vec!["203.0.113.5:3000".into()],
            none: false,
            proxy: vec!["10.0.0.2".into()],
            allow_public: false,
        };
        let (res, _) = publish_with(&dir, &r, a);
        assert!(
            matches!(res, Err(CtlError::Usage(ref m)) if m.contains("--allow-public")),
            "{res:?}"
        );
        let (res, _) = publish_with(
            &dir,
            &r,
            PublishArgs {
                addresses: vec!["203.0.113.5:3000".into()],
                none: false,
                proxy: vec!["10.0.0.2".into()],
                allow_public: true,
            },
        );
        res.unwrap();
        assert_eq!(
            CtlFile::load(&dir).unwrap().unwrap().publish,
            ["203.0.113.5:3000"]
        );
    }

    const CADDY_COMPOSE: &str = include_str!("../../deploy/docker-compose.yml");
    const SPLIT: &str = include_str!("../../deploy/Caddyfile.split");
    const HEALTHY: &str = "\
        {\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n\
        {\"Service\":\"caddy\",\"State\":\"running\",\"Health\":\"\"}\n";

    fn portfolio_run(
        dir: &std::path::Path,
        r: &dyn crate::runner::Runner,
        domain: Option<&str>,
        (mode, yes, dry_run): (Mode, bool, bool),
    ) -> (Result<()>, crate::ui::Captured) {
        let (mut ui, cap) = Ui::capture(mode, yes);
        let mut ctx = Ctx {
            dir: dir.to_path_buf(),
            r,
            ui: &mut ui,
            dry_run,
        };
        let res = portfolio(
            &mut ctx,
            domain.filter(|d| *d != "none"),
            domain == Some("none"),
        );
        (res, cap)
    }

    const PLAIN: (Mode, bool, bool) = (Mode::Plain, false, false);

    fn env_of(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join(".env")).unwrap()
    }

    /// The test deployment with the bundled Caddy and today's files.
    fn with_caddy(dir: &std::path::Path) {
        good(dir);
        std::fs::write(dir.join("docker-compose.yml"), CADDY_COMPOSE).unwrap();
        std::fs::write(dir.join("Caddyfile.split"), SPLIT).unwrap();
        std::fs::create_dir(dir.join("caddy.d")).unwrap();
    }

    fn recreated(r: &FakeRunner) -> Vec<String> {
        r.calls()
            .iter()
            .filter_map(|c| {
                c.split_once("--force-recreate ")
                    .map(|(_, s)| s.to_string())
            })
            .collect()
    }

    #[test]
    fn portfolio_sets_shows_and_removes_the_domain() {
        let (_t, dir) = deployment(5);
        with_caddy(&dir);
        let r = FakeRunner::new();
        r.on(&format!("{P} "), out(0, HEALTHY, ""));
        let (res, cap) = portfolio_run(&dir, &r, None, PLAIN);
        res.unwrap();
        assert!(cap.out().contains("has no domain"), "{}", cap.out());

        let (res, cap) = portfolio_run(&dir, &r, Some("Me.Example"), PLAIN);
        res.unwrap();
        assert!(env_of(&dir).contains("PORTFOLIO_HOST=me.example\n"));
        assert_eq!(recreated(&r), ["featherpost", "caddy"]);
        assert!(cap.out().contains("point me.example to this server"));
        assert!(!cap.out().contains("reverse_proxy"), "{}", cap.out());

        // Again: nothing restarts.
        let (res, _) = portfolio_run(&dir, &r, Some("me.example"), PLAIN);
        res.unwrap();
        assert_eq!(recreated(&r).len(), 2);
        let (res, cap) = portfolio_run(&dir, &r, None, (Mode::Json, false, false));
        res.unwrap();
        let v: serde_json::Value = serde_json::from_str(cap.out().trim()).unwrap();
        assert_eq!(v["portfolio_host"], "me.example");

        // Taking it away asks first.
        let (res, _) = portfolio_run(&dir, &r, Some("none"), PLAIN);
        assert!(matches!(res, Err(CtlError::Usage(_))), "{res:?}");
        assert!(env_of(&dir).contains("PORTFOLIO_HOST=me.example\n"));
        let (res, _) = portfolio_run(&dir, &r, Some("none"), (Mode::Plain, true, false));
        res.unwrap();
        assert!(
            env_of(&dir).contains("PORTFOLIO_HOST=\n"),
            "{}",
            env_of(&dir)
        );
        assert_eq!(recreated(&r).len(), 4);
    }

    /// In single mode the domain is optional: without it the page is on the blog.
    #[test]
    fn portfolio_in_single_mode_is_on_the_blog_without_a_domain() {
        let (_t, dir) = deployment(5);
        with_caddy(&dir);
        let single = include_str!("../../deploy/Caddyfile.single");
        std::fs::write(dir.join("Caddyfile.single"), single).unwrap();
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.mode = DeployMode::Single;
        file.save(&dir).unwrap();
        let blog = crate::envfile::EnvFile::parse(&env_of(&dir))
            .get("PUBLIC_HOST")
            .unwrap();
        let at = format!("at {blog}/portfolio");
        let r = FakeRunner::new();
        r.on(&format!("{P} "), out(0, HEALTHY, ""));
        let (res, cap) = portfolio_run(&dir, &r, None, PLAIN);
        res.unwrap();
        let o = cap.out();
        assert!(o.contains(&at) && !o.contains("cannot be published"), "{o}");

        portfolio_run(&dir, &r, Some("me.example"), PLAIN)
            .0
            .unwrap();
        assert!(env_of(&dir).contains("PORTFOLIO_HOST=me.example\n"));
        let (res, cap) = portfolio_run(&dir, &r, Some("none"), (Mode::Plain, true, false));
        res.unwrap();
        let o = format!("{}{}", cap.out(), cap.err());
        assert!(o.contains(&at) && !o.contains("Nobody can open"), "{o}");
    }

    #[test]
    fn a_portfolio_can_take_an_old_name() {
        use crate::address::{Addresses, OldAddress, OldRole, with_redirects};
        let old = |host: &str| OldAddress {
            host: host.into(),
            role: OldRole::Blog,
        };
        let (_t, dir) = deployment(5);
        with_caddy(&dir);
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.old_addresses = vec![old("me.example"), old("old.example")];
        file.save(&dir).unwrap();
        let env = crate::envfile::EnvFile::parse(&env_of(&dir));
        let now = Addresses::from_env(&env, DeployMode::Split);
        // With an edit of the owner, which stays.
        let mine = format!("# mine\n{SPLIT}");
        let caddyfile = dir.join("Caddyfile.split");
        let before = with_redirects(&mine, &now, &file.old_addresses).unwrap();
        std::fs::write(&caddyfile, &before).unwrap();
        let after = with_redirects(&mine, &now, &[old("old.example")]).unwrap();
        let read = || std::fs::read_to_string(&caddyfile).unwrap();
        let r = FakeRunner::new();
        r.on(&format!("{P} "), out(0, HEALTHY, ""));

        // Another name leaves the file alone.
        portfolio_run(&dir, &r, Some("new.example"), PLAIN)
            .0
            .unwrap();
        assert_eq!(read(), before);

        let (res, cap) = portfolio_run(&dir, &r, Some("Me.example"), (Mode::Plain, false, true));
        res.unwrap();
        assert!(cap.out().contains("-me.example {"), "{}", cap.out());
        assert_eq!(read(), before);
        assert_eq!(CtlFile::load(&dir).unwrap().unwrap(), file);

        portfolio_run(&dir, &r, Some("Me.example"), PLAIN)
            .0
            .unwrap();
        assert_eq!(read(), after);
        assert!(env_of(&dir).contains("PORTFOLIO_HOST=me.example\n"));
        let saved = CtlFile::load(&dir).unwrap().unwrap();
        assert_eq!(saved.old_addresses, [old("old.example")]);

        // Also when .env has the name already: the old block would stop Caddy.
        file.save(&dir).unwrap();
        std::fs::write(&caddyfile, &before).unwrap();
        portfolio_run(&dir, &r, Some("me.example"), PLAIN)
            .0
            .unwrap();
        assert_eq!(read(), after);

        // With a proxy of their own only the list changes.
        no_proxy(&dir);
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.old_addresses = vec![old("own.example")];
        file.save(&dir).unwrap();
        std::fs::write(&caddyfile, "theirs\n").unwrap();
        portfolio_run(&dir, &r, Some("own.example"), PLAIN)
            .0
            .unwrap();
        assert_eq!(read(), "theirs\n");
        let saved = CtlFile::load(&dir).unwrap().unwrap();
        assert_eq!(saved.old_addresses, []);
    }

    const CADDY_STATE: &str = "ps --all --format json caddy";

    fn caddy_is(state: &str) -> Out {
        let line = format!("{{\"Service\":\"caddy\",\"State\":\"{state}\",\"Health\":\"\"}}\n");
        out(0, &line, "")
    }

    /// A deployment whose Caddyfile is the one `CADDYFILE` names, with a redirect from
    /// me.example.
    fn with_own_caddyfile(dir: &std::path::Path) -> std::path::PathBuf {
        use crate::address::{Addresses, OldAddress, OldRole, with_redirects};
        with_caddy(dir);
        let mut env = env_of(dir);
        env.push_str("CADDYFILE=./mine/Caddyfile\n");
        std::fs::write(dir.join(".env"), &env).unwrap();
        let mut file = CtlFile::load(dir).unwrap().unwrap();
        file.old_addresses = vec![OldAddress {
            host: "me.example".into(),
            role: OldRole::Blog,
        }];
        file.save(dir).unwrap();
        let now = Addresses::from_env(&crate::envfile::EnvFile::parse(&env), DeployMode::Split);
        let path = dir.join("mine/Caddyfile");
        std::fs::create_dir(dir.join("mine")).unwrap();
        std::fs::write(
            &path,
            with_redirects(SPLIT, &now, &file.old_addresses).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("Caddyfile.split"), "# not in use\n").unwrap();
        path
    }

    #[test]
    fn portfolio_edits_the_caddyfile_in_use() {
        let (_t, dir) = deployment(5);
        let used = with_own_caddyfile(&dir);
        let r = FakeRunner::new();
        r.on(&format!("{P} "), out(0, HEALTHY, ""));
        portfolio_run(&dir, &r, Some("me.example"), PLAIN)
            .0
            .unwrap();
        assert_eq!(std::fs::read_to_string(&used).unwrap(), SPLIT);
        let other = std::fs::read_to_string(dir.join("Caddyfile.split")).unwrap();
        assert_eq!(other, "# not in use\n");
    }

    #[test]
    fn a_caddyfile_that_caddy_cannot_read_stops_the_portfolio_before_it_starts() {
        let (_t, dir) = deployment(5);
        let used = with_own_caddyfile(&dir);
        let files = || [&used, &dir.join(".env")].map(|p| std::fs::read(p).unwrap());
        let before = files();
        let r = crate::commands::testutil::Rig::new(&dir);
        r.fake.on(&format!("{P} "), out(0, HEALTHY, ""));
        r.on("caddy validate", out(1, "", CADDY_TYPO));
        let (res, _) = portfolio_run(&dir, &r, Some("me.example"), PLAIN);
        let m = res.unwrap_err().to_string();
        for want in ["directive: heder", "Nothing was changed", "caddy.d", ".env"] {
            assert!(m.contains(want), "missing `{want}` in: {m}");
        }
        assert!(!m.contains("still runs"), "{m}");
        assert_eq!(files(), before);
        assert!(!r.events().iter().any(|e| e.contains("--force-recreate")));
    }

    #[test]
    fn a_docker_failure_stops_the_portfolio_without_blaming_the_caddyfile() {
        for (lang, could_not, nothing) in [
            (Lang::En, "could not check", "Nothing was changed"),
            (Lang::Vi, "không kiểm tra được", "Chưa có gì thay đổi"),
        ] {
            i18n::set(lang);
            let (_t, dir) = deployment(5);
            with_caddy(&dir);
            let before = env_of(&dir);
            let r = crate::commands::testutil::Rig::new(&dir);
            r.fake.on(&format!("{P} "), out(0, HEALTHY, ""));
            r.on("caddy validate", out(1, "", NO_IMAGE));
            let m = portfolio_run(&dir, &r, Some("me.example"), PLAIN)
                .0
                .unwrap_err()
                .to_string();
            assert!(m.contains(could_not) && m.contains(nothing), "{m}");
            assert!(m.contains("Error response from daemon"), "{m}");
            assert!(!m.contains("caddy.d") && !m.contains("Pulling"), "{m}");
            assert_eq!(env_of(&dir), before);
        }
    }

    /// A wrong domain in `.env` is what this command repairs, so the old one is not asked about.
    #[test]
    fn the_portfolio_is_checked_with_the_domain_it_gets() {
        for (lang, step) in [
            (Lang::En, "ok: Checking Caddy's configuration\n"),
            (Lang::Vi, "ok: Đang kiểm tra cấu hình Caddy\n"),
        ] {
            i18n::set(lang);
            let (_t, dir) = deployment(5);
            with_caddy(&dir);
            let env = env_of(&dir) + "PORTFOLIO_HOST=blog.example\n";
            std::fs::write(dir.join(".env"), env).unwrap();
            let r = FakeRunner::new();
            r.on(&format!("{P} "), out(0, HEALTHY, ""));
            let yes = (Mode::Plain, true, false);
            for (domain, value) in [
                ("me.example", "me.example"),
                ("none", "http://portfolio.invalid"),
            ] {
                let (res, cap) = portfolio_run(&dir, &r, Some(domain), yes);
                res.unwrap();
                assert!(cap.out().contains(step), "{}", cap.out());
                let asked = caddy_checks(&r).pop().unwrap();
                let with = format!(" -e PORTFOLIO_HOST={value} ");
                assert!(asked.contains(&with), "{asked}");
                // The Caddyfile stays as it is, so the mounted one is right.
                assert!(!asked.contains(" -v "), "{asked}");
            }
        }
        assert!(CADDY_COMPOSE.contains("${PORTFOLIO_HOST:-http://portfolio.invalid}"));
    }

    /// Today's Caddyfile still redirects the name, and Caddy takes no name twice.
    #[test]
    fn a_portfolio_that_takes_an_old_name_is_checked_with_the_new_caddyfile() {
        let (_t, dir) = deployment(5);
        let used = with_own_caddyfile(&dir);
        let r = FakeRunner::new();
        r.on(&format!("{P} "), out(0, HEALTHY, ""));
        portfolio_run(&dir, &r, Some("me.example"), PLAIN)
            .0
            .unwrap();
        let asked = caddy_checks(&r).pop().unwrap();
        let (_, mount) = asked.split_once(" -v ").unwrap();
        let (file, _) = mount.split_once(":/etc/caddy/Caddyfile:ro ").unwrap();
        assert_ne!(std::path::Path::new(file), used);
        assert!(!std::path::Path::new(file).exists(), "{file} is left");
    }

    #[test]
    fn a_caddy_that_does_not_run_with_the_portfolios_name_puts_the_files_back() {
        use crate::commands::testutil::Rig;
        for (lang, back) in [
            (crate::i18n::Lang::En, "put back"),
            (crate::i18n::Lang::Vi, "đưa lại như cũ"),
        ] {
            crate::i18n::set(lang);
            // It stops at start, cannot be started, or stays down after putting back too.
            for (caddy, recreate, still_down) in [
                (&["running", "restarting", "running"][..], &[0][..], false),
                (&["running"], &[1, 0], false),
                (&["exited"], &[0], true),
            ] {
                let (_t, dir) = deployment(5);
                let used = with_own_caddyfile(&dir);
                let toml = dir.join("fpostctl.toml");
                let files = || [&used, &toml, &dir.join(".env")].map(|p| std::fs::read(p).unwrap());
                let before = files();
                let r = Rig::new(&dir);
                r.fake.on(&format!("{P} "), out(0, HEALTHY, ""));
                for state in caddy {
                    r.on(CADDY_STATE, caddy_is(state));
                }
                for code in recreate {
                    r.on("--force-recreate caddy", out(*code, "", "no such image"));
                }
                let (res, cap) = portfolio_run(&dir, &r, Some("me.example"), PLAIN);
                let m = res.unwrap_err().to_string();
                assert!(m.contains(back) && m.contains("addy"), "{m}");
                assert_eq!(m.contains("`fpostctl logs --caddy`"), still_down, "{m}");
                assert!(!cap.out().contains("DNS:"), "{}", cap.out());
                assert_eq!(files(), before);
                let started: Vec<String> = r
                    .events()
                    .iter()
                    .filter_map(|c| c.split_once("--force-recreate ").map(|(_, s)| s.into()))
                    .collect();
                assert_eq!(started, ["featherpost", "caddy", "featherpost", "caddy"]);
            }
        }
    }

    #[test]
    fn portfolio_with_an_own_proxy_prints_its_site() {
        let (_t, dir) = deployment(5);
        good(&dir);
        no_proxy(&dir);
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.publish = vec!["10.0.0.5:3000".into()];
        file.save(&dir).unwrap();
        let r = FakeRunner::new();
        r.on(&format!("{P} "), out(0, HEALTHY, ""));
        let (res, cap) = portfolio_run(&dir, &r, Some("me.example"), PLAIN);
        res.unwrap();
        assert_eq!(recreated(&r), ["featherpost"]);
        let o = cap.out();
        assert!(o.contains("the server your reverse proxy runs on"), "{o}");
        assert!(
            o.contains("me.example {\n\treverse_proxy 10.0.0.5:3000\n}"),
            "{o}"
        );
    }

    #[test]
    fn portfolio_refuses_bad_names_old_servers_and_dry_runs_write_nothing() {
        let (_t, dir) = deployment(5);
        with_caddy(&dir);
        let r = FakeRunner::new();
        let before = env_of(&dir);
        for bad in [
            "me",
            "https://me.example",
            "me.example/x",
            "10.0.0.5",
            "me.example:80",
        ] {
            let (res, _) = portfolio_run(&dir, &r, Some(bad), PLAIN);
            assert!(matches!(res, Err(CtlError::Usage(_))), "{bad}: {res:?}");
        }
        let (res, _) = portfolio_run(&dir, &r, Some("Admin.example"), PLAIN);
        assert!(
            matches!(res, Err(CtlError::Usage(ref m)) if m.contains("ADMIN_HOST")),
            "{res:?}"
        );
        let (res, cap) = portfolio_run(&dir, &r, Some("me.example"), (Mode::Plain, false, true));
        res.unwrap();
        assert!(
            cap.out().contains("+PORTFOLIO_HOST=me.example"),
            "{}",
            cap.out()
        );
        std::fs::write(dir.join("Caddyfile.split"), "blog.example {}\n").unwrap();
        let (res, _) = portfolio_run(&dir, &r, Some("me.example"), PLAIN);
        let err = res.unwrap_err().to_string();
        assert!(
            err.contains("Caddyfile.split") && err.contains("fpostctl update"),
            "{err}"
        );
        assert_eq!(env_of(&dir), before);
        assert!(r.calls().is_empty(), "{:?}", r.calls());
    }

    /// A bad name stops the app, so it is an error; a good one is not asked for `/healthz`:
    /// a missing DNS record must never fail an update.
    #[test]
    fn check_reads_the_portfolio_domain_and_does_not_ask_it() {
        let (_t, dir) = deployment(5);
        with_caddy(&dir);
        let r = FakeRunner::new();
        script_ok(&r);
        let base = env_of(&dir);
        let set = |h: &str| {
            std::fs::write(dir.join(".env"), format!("{base}PORTFOLIO_HOST={h}\n")).unwrap()
        };
        set("me.example");
        let (res, cap) = ctx_run(dir.clone(), &r, Mode::Plain);
        res.unwrap_or_else(|e| panic!("{e}\n{}", cap.out()));
        for bad in ["blog.example", "me.example/cv"] {
            set(bad);
            let (res, cap) = ctx_run(dir.clone(), &r, Mode::Plain);
            assert!(res.is_err(), "{bad}");
            assert!(cap.out().contains("PORTFOLIO_HOST"), "{}", cap.out());
        }
    }

    /// `config language` with `env` as `FPOSTCTL_LANG`; nothing may be run.
    fn language_run(
        dir: &std::path::Path,
        lang: Option<Lang>,
        env: Option<Lang>,
        (mode, dry_run): (Mode, bool),
    ) -> (Result<()>, crate::ui::Captured) {
        let r = FakeRunner::new();
        let (mut ui, cap) = Ui::capture(mode, false);
        let mut ctx = Ctx {
            dir: dir.to_path_buf(),
            r: &r,
            ui: &mut ui,
            dry_run,
        };
        let res = language_with(&mut ctx, lang, env);
        assert!(r.calls().is_empty(), "{:?}", r.calls());
        (res, cap)
    }

    fn saved_lang(dir: &std::path::Path) -> Option<Lang> {
        CtlFile::load(dir).unwrap().unwrap().lang
    }

    const SHOWN: (Mode, bool) = (Mode::Plain, false);

    #[test]
    fn config_language_shows_and_saves() {
        let (_t, dir) = deployment(5);
        let before = CtlFile::load(&dir).unwrap().unwrap();
        let (res, cap) = language_run(&dir, None, None, SHOWN);
        res.unwrap();
        assert_eq!(
            cap.out(),
            "The language is English. To change it: `fpostctl config language vi`\n"
        );
        assert_eq!(saved_lang(&dir), None);

        let (res, cap) = language_run(&dir, Some(Lang::Vi), None, (Mode::Plain, true));
        res.unwrap();
        assert!(cap.out().starts_with("dry run: "), "{}", cap.out());
        assert!(cap.out().contains("Would write lang"), "{}", cap.out());
        assert_eq!(saved_lang(&dir), None);

        // The answer is in the new language already.
        let (res, cap) = language_run(&dir, Some(Lang::Vi), None, SHOWN);
        res.unwrap();
        assert_eq!(cap.out(), "ok: Đã lưu ngôn ngữ: tiếng Việt\n");
        let text = std::fs::read_to_string(dir.join("fpostctl.toml")).unwrap();
        assert!(text.contains("\nlang = \"vi\"\n"), "{text}");
        let after = CtlFile::load(&dir).unwrap().unwrap();
        assert_eq!(
            after,
            CtlFile {
                lang: Some(Lang::Vi),
                ..before
            }
        );
        // Nothing would be written when it is saved already.
        let (_, cap) = language_run(&dir, Some(Lang::Vi), None, (Mode::Plain, true));
        assert_eq!(
            cap.out(),
            "chạy thử: không có gì thay đổi. fpostctl.toml đã có sẵn lang = \"vi\"\n"
        );
        let (_, cap) = language_run(&dir, None, None, SHOWN);
        assert_eq!(
            cap.out(),
            "Đang dùng tiếng Việt. Muốn đổi: `fpostctl config language en`\n"
        );

        let (_, cap) = language_run(&dir, Some(Lang::En), None, SHOWN);
        assert_eq!(cap.out(), "ok: The saved language is English now\n");
        assert_eq!(saved_lang(&dir), Some(Lang::En));
    }

    #[test]
    fn config_language_says_when_the_variable_wins() {
        let (_t, dir) = deployment(5);
        let en = Some(Lang::En);
        // Nothing is saved: there is no other language to win over.
        let (_, cap) = language_run(&dir, None, en, SHOWN);
        assert!(!cap.out().contains("FPOSTCTL_LANG"), "{}", cap.out());
        let (res, cap) = language_run(&dir, Some(Lang::Vi), en, SHOWN);
        res.unwrap();
        let out = cap.out();
        assert!(out.starts_with("cảnh báo: "), "{out}");
        assert!(out.contains("FPOSTCTL_LANG=en"), "{out}");
        assert_eq!(saved_lang(&dir), Some(Lang::Vi));
        i18n::set(Lang::En);
        let (_, cap) = language_run(&dir, None, en, SHOWN);
        assert!(cap.out().contains("wins over"), "{}", cap.out());
        // The same language: nothing to say.
        let (_, cap) = language_run(&dir, en, en, SHOWN);
        assert!(!cap.out().contains("FPOSTCTL_LANG"), "{}", cap.out());
    }

    #[test]
    fn config_language_needs_a_deployment_but_not_a_finished_one() {
        let (_t, dir) = deployment(5);
        stopped_init(&dir, &[]);
        language_run(&dir, Some(Lang::Vi), None, SHOWN).0.unwrap();
        assert_eq!(saved_lang(&dir), Some(Lang::Vi));
        let none = tempfile::tempdir().unwrap();
        for lang in [None, Some(Lang::Vi)] {
            let (res, _) = language_run(none.path(), lang, None, SHOWN);
            assert!(matches!(res, Err(CtlError::Usage(_))), "{res:?}");
        }
        assert_eq!(std::fs::read_dir(none.path()).unwrap().count(), 0);
    }

    #[test]
    fn json_is_the_same_in_both_languages() {
        const JSON: (Mode, bool, bool) = (Mode::Json, true, false);
        const JSON_DRY: (Mode, bool, bool) = (Mode::Json, true, true);
        let docker = || {
            let r = FakeRunner::new();
            r.on(&format!("{P} "), out(0, HEALTHY, ""));
            r
        };
        let publish_json = |dir: &std::path::Path, addresses: &[&str], dry_run: bool| {
            let (mut ui, cap) = Ui::capture(Mode::Json, true);
            let args = PublishArgs {
                addresses: addresses.iter().map(|a| a.to_string()).collect(),
                none: false,
                proxy: Vec::new(),
                allow_public: false,
            };
            let mut ctx = Ctx {
                dir: dir.to_path_buf(),
                r: &docker(),
                ui: &mut ui,
                dry_run,
            };
            publish(&mut ctx, &args).unwrap();
            cap.out()
        };
        let proxy_json = |dir: &std::path::Path| {
            let (mut ui, cap) = Ui::capture(Mode::Json, true);
            print_proxy_config(&mut Ctx {
                dir: dir.to_path_buf(),
                r: &FakeRunner::new(),
                ui: &mut ui,
                dry_run: false,
            })
            .unwrap();
            cap.out()
        };

        // With the bundled Caddy.
        let (_t, dir) = deployment(5);
        let checked = same_json(|| ctx_run(dir.clone(), &docker(), Mode::Json).1.out());
        assert!(checked.contains("is missing"), "{checked}");
        assert!(same_json(|| publish_json(&dir, &[], false)).contains("the bundled Caddy reaches"));
        assert!(same_json(|| proxy_json(&dir)).contains("no reverse proxy to configure"));
        with_caddy(&dir);
        let portfolio_json = |domain, how| portfolio_run(&dir, &docker(), domain, how).1.out();
        same_json(|| portfolio_json(None, JSON));
        same_json(|| portfolio_json(Some("me.example"), JSON_DRY));
        let set = same_json(|| {
            portfolio_json(Some("none"), JSON);
            portfolio_json(Some("me.example"), JSON)
        });
        assert!(set.contains("point me.example to this server"), "{set}");
        let again = same_json(|| portfolio_json(Some("me.example"), JSON));
        assert!(again.contains("\"changed\":false"), "{again}");

        // With a proxy of their own.
        no_proxy(&dir);
        let theirs = same_json(|| portfolio_json(Some("me.example"), JSON));
        assert!(theirs.contains("your reverse proxy runs on"), "{theirs}");
        same_json(|| publish_json(&dir, &["10.0.0.5:3000"], true));
        same_json(|| publish_json(&dir, &["10.0.0.5:3000"], false));
        same_json(|| publish_json(&dir, &[], false));
        let needs = same_json(|| proxy_json(&dir));
        assert!(needs.contains("Your proxy must"), "{needs}");

        // `config language` itself.
        // `in_use` is the language itself, so it is what differs here.
        for (lang, name) in [(Lang::En, "en"), (Lang::Vi, "vi")] {
            i18n::set(lang);
            let shown = language_run(&dir, None, None, (Mode::Json, false)).1.out();
            assert_eq!(shown, format!("{{\"in_use\":\"{name}\",\"lang\":null}}\n"));
        }
        for dry_run in [true, false] {
            same_json(|| {
                let mut file = CtlFile::load(&dir).unwrap().unwrap();
                file.lang = None;
                file.save(&dir).unwrap();
                let how = (Mode::Json, dry_run);
                language_run(&dir, Some(Lang::Vi), None, how).1.out()
            });
        }
    }

    #[test]
    fn check_speaks_vietnamese() {
        i18n::set(Lang::Vi);
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        r.on_http("https://", Err("connection refused".into()));
        let (res, cap) = ctx_run(dir.clone(), &r, Mode::Plain);
        let err = res.unwrap_err().to_string();
        assert!(
            err.starts_with("cấu hình có ") && err.ends_with(" lỗi"),
            "{err}"
        );
        let o = cap.out();
        for want in [
            "Kiểm tra cấu hình Featherpost\n",
            "lỗi: DEPLOY_MODE: chưa được đặt\n",
            "lỗi: docker-compose.yml: không có tệp này: hãy tải bản gốc, https://github.com/featherpost/featherpost/raw/v0.4.2/deploy/docker-compose.yml, ",
            "cảnh báo: Caddyfile.split: caddy không chạy\n",
            "lỗi: Caddyfile.split: không có tệp này: hãy tải bản gốc, ",
            "lỗi: blog.example: kiểm tra không đạt: connection refused\n",
        ] {
            assert!(o.contains(want), "missing `{want}` in:\n{o}");
        }
    }

    /// Whoever is not named may set the address, not only report it.
    #[test]
    fn the_warnings_about_trusted_proxies_are_as_strong_in_vietnamese() {
        i18n::set(Lang::Vi);
        let (_t, dir) = deployment(5);
        no_proxy(&dir);
        let r = FakeRunner::new();
        r.on(&format!("{P} "), out(0, HEALTHY, ""));
        let found = |dir: &std::path::Path| {
            let file = CtlFile::load(dir).unwrap().unwrap();
            let list = trusted_findings(&read_env(dir).unwrap(), &file);
            list.into_iter().map(|f| f.message).collect::<String>()
        };
        let mut said = vec![publish_run(&dir, &r, &[], false).1.out()];
        said.push(publish_run(&dir, &r, &["10.0.0.5:3000"], false).1.out());
        said.push(found(&dir));
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.publish.clear();
        file.network = Some("proxy".into());
        file.save(&dir).unwrap();
        said.push(found(&dir));
        said.push(publish_run(&dir, &r, &[], false).1.out());
        said.push(publish_run(&dir, &r, &[], true).1.out());
        for text in said {
            assert!(text.contains("tự đặt được địa chỉ người đọc"), "{text}");
        }
    }

    #[test]
    fn publish_and_portfolio_speak_vietnamese() {
        i18n::set(Lang::Vi);
        let (_t, dir) = deployment(5);
        with_caddy(&dir);
        let r = FakeRunner::new();
        r.on(&format!("{P} "), out(0, HEALTHY, ""));
        let (res, _) = publish_run(&dir, &r, &["10.0.0.5:3000"], false);
        assert!(res.unwrap_err().to_string().contains("Caddy kèm sẵn"));
        let (_, cap) = portfolio_run(&dir, &r, Some("me.example"), PLAIN);
        let o = cap.out();
        assert!(o.contains("DNS: trỏ me.example về máy chủ này"), "{o}");
        assert!(
            o.contains("ok: Tên miền của portfolio là me.example"),
            "{o}"
        );

        no_proxy(&dir);
        let (res, cap) = publish_run(&dir, &r, &["10.0.0.5:3000"], false);
        res.unwrap();
        let o = cap.out();
        assert!(o.contains("cảnh báo: chưa đặt TRUSTED_PROXIES"), "{o}");
        assert!(
            o.ends_with("ok: Blog đang mở tại 127.0.0.1:3000, 10.0.0.5:3000\n"),
            "{o}"
        );
    }
}
