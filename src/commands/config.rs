//! `config check` and `init --print-proxy-config`.

use serde_json::json;

use super::{Ctx, hosts, read_env};
use crate::address::{self, Addresses, with_redirects};
use crate::docker::{APP, Compose, Health};
use crate::envfile::{Finding, Level, PORTFOLIO_HOST, write_private};
use crate::error::{CtlError, Result};
use crate::health::check_hosts;
use crate::release;
use crate::state::{self, CtlFile};
use crate::templates::{
    compose_project, diff, has_custom_import, proxy_requirements, proxy_target,
    valid_publish_list_with, valid_trusted_list, with_published,
};
use crate::types::{DeployMode, Proxy};
use crate::ui::Mode;

/// The no-proxy Compose file of the newest release known when fpostctl was built.
const EMBEDDED_NO_PROXY: &str = include_str!("../../deploy/docker-compose.no-proxy.yml");

fn finding(level: Level, key: &str, message: impl Into<String>) -> Finding {
    Finding {
        level,
        key: key.to_string(),
        message: message.into(),
    }
}

/// Everything wrong with the deployment, without printing.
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
            format!("{e}: the app does not start with it"),
        ));
    }
    match (file.proxy, &value) {
        (Proxy::Caddy, Some(_)) => out.push(finding(
            Level::Warning,
            "TRUSTED_PROXIES",
            "is set, but the bundled Caddy is the proxy: the app then ignores Caddy's \
             X-Forwarded-For and sees every reader as one address. Leave it empty",
        )),
        (Proxy::None, None) if !file.publish.is_empty() => out.push(finding(
            Level::Warning,
            "TRUSTED_PROXIES",
            "is not set while the app is published for other servers: any host on that \
             private network may set the client address (`fpostctl config publish --proxy <IP>`)",
        )),
        (Proxy::None, None) => {
            if let Some(n) = &file.network {
                out.push(finding(
                    Level::Warning,
                    "TRUSTED_PROXIES",
                    format!(
                        "is not set while the app is on the shared Docker network {n}: any \
                         container there may set the client address (`fpostctl config publish \
                         --proxy <IP>`)"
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
        format!(
            "names no address on the shared Docker network {n} ({}): a proxy container there \
             shows every reader as its own address. Add its address (`fpostctl config publish \
             --proxy {},<IP>`)",
            subnets.join(", "),
            list.join(",")
        ),
    )]
}

pub fn findings(ctx: &Ctx) -> Result<Vec<Finding>> {
    let file = state::require(&ctx.dir)?;
    let env = read_env(&ctx.dir)?;
    let mut out = env.check(file.mode, file.proxy);
    out.extend(trusted_findings(&env, &file));
    out.extend(container_trust(ctx, &env, &file));

    if !ctx.dir.join("docker-compose.yml").is_file() {
        out.push(finding(
            Level::Error,
            "docker-compose.yml",
            "is missing: run fpostctl init",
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
        if running {
            let exec = c.exec(
                "caddy",
                &["caddy", "validate", "--config", "/etc/caddy/Caddyfile"],
            )?;
            if exec.code != 0 {
                let said = exec.stderr.trim();
                let said = if said.is_empty() {
                    exec.stdout.trim()
                } else {
                    said
                };
                out.push(finding(Level::Error, "caddy", said));
            }
        } else {
            out.push(finding(
                Level::Warning,
                name,
                "caddy is not running: Caddyfile not validated",
            ));
        }
        match std::fs::read_to_string(ctx.dir.join(name)) {
            Ok(text) if !has_custom_import(&text) => out.push(finding(
                Level::Warning,
                name,
                "does not import caddy.d/*.caddy: your own Caddy config is ignored \
                 (add `import /etc/caddy/custom/*.caddy`)",
            )),
            Ok(_) => {}
            Err(_) => out.push(finding(Level::Error, name, "is missing: run fpostctl init")),
        }
    }

    let names = hosts(&env, file.mode);
    for h in check_hosts(ctx.r, &names, file.proxy) {
        if !h.ok {
            out.push(finding(
                Level::Error,
                &h.host,
                format!("health check failed: {}", h.detail),
            ));
        }
    }
    Ok(out)
}

pub fn check(ctx: &mut Ctx) -> Result<()> {
    let list = findings(ctx)?;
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
        ui.intro("Featherpost config check");
        for f in &list {
            match f.level {
                Level::Error => ui.info(&format!("error: {}: {}", f.key, f.message)),
                Level::Warning => ui.warn(&format!("{}: {}", f.key, f.message)),
            }
        }
        if list.is_empty() {
            ui.info("No problems found");
        }
    }
    if errors > 0 {
        return Err(CtlError::Failed(format!(
            "the configuration has {errors} error{}",
            if errors == 1 { "" } else { "s" }
        )));
    }
    Ok(())
}

/// `config publish`: show the addresses the app is published on, or replace them, rewrite
/// `docker-compose.yml` and start a new app container on them.
/// What `config publish` was given.
pub struct PublishArgs {
    pub addresses: Vec<String>,
    pub none: bool,
    /// For `TRUSTED_PROXIES`.
    pub proxy: Vec<String>,
    pub allow_public: bool,
}

pub fn publish(ctx: &mut Ctx, args: &PublishArgs) -> Result<()> {
    // Also on an init that stopped half way: a published address the machine does not have
    // stops init at "start", and this is how to change it before continuing.
    let mut file = match CtlFile::load(&ctx.dir)? {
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
            let note = "the bundled Caddy reaches the app inside Docker: the app is published on \
                        nothing else, and TRUSTED_PROXIES stays empty";
            if ctx.ui.mode == Mode::Json {
                ctx.ui
                    .json(&json!({ "proxy": "caddy", "publish": [], "note": note }));
            } else {
                ctx.ui.info(note);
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
            ctx.ui.info("127.0.0.1:3000 (always)");
            for p in &file.publish {
                ctx.ui.info(p);
            }
            match &trusted_now {
                Some(t) => ctx.ui.info(&format!("TRUSTED_PROXIES={t}")),
                None => match &shared {
                    Some(n) => ctx.ui.info(&format!(
                        "TRUSTED_PROXIES is not set: any container on the Docker network {n} \
                         (and any private address) may set the client address"
                    )),
                    None => ctx.ui.info(
                        "TRUSTED_PROXIES is not set: any private address may set the client \
                         address",
                    ),
                },
            }
        }
        return Ok(());
    }
    state::refuse_unfinished_change(&ctx.dir)?;
    if file.proxy == Proxy::Caddy {
        return Err(CtlError::Usage(
            "the bundled Caddy reaches the app inside Docker and is published on 80 and 443; \
             `config publish` is for a reverse proxy of your own (init with \"None\")"
                .into(),
        ));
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
        ctx.ui.info("dry run: nothing is changed. Would write:");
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
            ctx.ui.info("and save the list for `fpostctl init`");
        } else {
            ctx.ui.info(&format!("and start a new {APP} container"));
        }
        return Ok(());
    }
    if let (Some(old), Some(new)) = (&old, &new)
        && new != old
    {
        let tmp = ctx.dir.join("docker-compose.yml.fpostctl-tmp");
        std::fs::write(&tmp, new)?;
        std::fs::rename(&tmp, &path)?;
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
            ctx.ui.warn(
                "TRUSTED_PROXIES is not set: any host on that private network may set the \
                 client address sign-in rate limiting uses. Name your proxy with `--proxy <IP>`",
            );
        } else if let Some(n) = &shared {
            ctx.ui.warn(&format!(
                "TRUSTED_PROXIES is not set: any container on the Docker network {n} may set \
                 the client address sign-in rate limiting uses. Name your proxy container with \
                 `--proxy <IP>`"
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
        ctx.ui.outro_ok(
            "Saved. Run `fpostctl init` and continue: it starts the app with these addresses",
        );
        return Ok(());
    }
    let c = Compose::new(ctx.r, &ctx.dir);
    c.recreate(APP)?;
    c.wait_healthy(APP, ctx.ui)?;
    let shown = if file.publish.is_empty() {
        "127.0.0.1:3000 only".to_string()
    } else {
        format!("127.0.0.1:3000, {}", file.publish.join(", "))
    };
    if ctx.ui.mode == Mode::Json {
        let value = result(true);
        ctx.ui.json(&value);
    }
    let proxies = trusted_after
        .map(|t| format!("; TRUSTED_PROXIES={t}"))
        .unwrap_or_default();
    ctx.ui
        .outro_ok(&format!("The app is published on {shown}{proxies}"));
    Ok(())
}

/// The files of the deployment that must read `PORTFOLIO_HOST` and do not: they are from a
/// server without the portfolio's domain.
fn without_portfolio(dir: &std::path::Path, file: &CtlFile) -> Result<Vec<&'static str>> {
    let mut files = vec!["docker-compose.yml"];
    if file.proxy == Proxy::Caddy {
        files.push(match file.mode {
            DeployMode::Split => "Caddyfile.split",
            DeployMode::Single => "Caddyfile.single",
        });
    }
    let mut out = Vec::new();
    for name in files {
        let text = std::fs::read_to_string(dir.join(name))
            .map_err(|e| CtlError::Failed(format!("cannot read {name}: {e}")))?;
        if !text.contains(PORTFOLIO_HOST) {
            out.push(name);
        }
    }
    Ok(out)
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
            dns: format!(
                "DNS: point {host} to this server, like the blog's name. Caddy gets the \
                 certificate once the record is there"
            ),
            caddy: None,
        };
    }
    let project = compose_project(&ctx.dir);
    let target = proxy_target(&file.publish, file.network.as_deref(), &project);
    NextSteps {
        dns: format!("DNS: point {host} to the server your reverse proxy runs on"),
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
    let name = format!("Caddyfile.{}", file.mode.as_str());
    let before = std::fs::read_to_string(dir.join(&name)).map_err(|e| {
        CtlError::Failed(t!(
            en: "cannot read {name}: {e}",
            vi: "không đọc được {name}: {e}"
        ))
    })?;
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
                    Some(address) => format!(
                        "The portfolio has no domain of its own: it is at {address}. To give it \
                         one: `fpostctl config portfolio me.example.com`"
                    ),
                    None => "The portfolio has no domain, so it cannot be published. Set one \
                             with `fpostctl config portfolio me.example.com`"
                        .into(),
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
        let old = without_portfolio(&ctx.dir, &file)?;
        if !old.is_empty() {
            return Err(CtlError::Failed(format!(
                "{} does not read {PORTFOLIO_HOST}: this server is from before the portfolio \
                 had a domain. Run `fpostctl update` first; nothing was changed",
                old.join(" and ")
            )));
        }
    }
    let steps = new.as_deref().map(|h| next_steps(ctx, &file, h));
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
            ctx.ui.info(
                "Reverse proxy: send the name to the app with its own Host header. For Caddy \
                 (put the address your proxy reaches the app at):",
            );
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
            Some(h) => format!("The portfolio's domain is already {h}: nothing to change"),
            None => "The portfolio has no domain: nothing to change".into(),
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
        ctx.ui.info("dry run: nothing is changed. Would write:");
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
        let more = if caddy {
            " and a new caddy container"
        } else {
            ""
        };
        ctx.ui
            .info(&format!("and start a new {APP} container{more}"));
        return Ok(());
    }
    if let (None, Some(h)) = (&new, &now)
        && !ctx.ui.confirm(
            &match &on_blog {
                Some(address) => format!("Take {h} away? The portfolio is at {address} then"),
                None => {
                    format!("Take {h} away? Nobody can open the portfolio then; its content stays")
                }
            },
            false,
        )?
    {
        ctx.ui.outro_ok("Nothing was changed");
        return Ok(());
    }
    // `.env` last: when this stops half way, the same command does the rest.
    if let Some(c) = &caddyfile {
        let tmp = ctx.dir.join(format!("{}.fpostctl-tmp", c.name));
        std::fs::write(&tmp, &c.after)?;
        std::fs::rename(&tmp, ctx.dir.join(&c.name))?;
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
        c.recreate("caddy")?;
    }
    if ctx.ui.mode == Mode::Json {
        ctx.ui.json(&result(true));
    }
    show_steps(ctx);
    ctx.ui.outro_ok(&match &new {
        Some(h) => format!("The portfolio's domain is {h}. Publish the page in the admin"),
        None => match &on_blog {
            Some(address) => format!("The portfolio is at {address} now"),
            None => "The portfolio has no domain now".into(),
        },
    });
    Ok(())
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
        let note = "this deployment runs the bundled Caddy, which reaches the app inside Docker: \
                    there is no reverse proxy to configure. The settings below are for a \
                    deployment without it";
        if ctx.ui.mode == Mode::Json {
            ctx.ui.json(&json!({ "proxy": "caddy", "note": note }));
            return Ok(());
        }
        ctx.ui.warn(note);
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
        ctx.ui.info("(offline: using the copy built into fpostctl)");
    }
    let config = proxy_requirements(&text, &publish, network.as_deref(), &project);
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
    use crate::commands::testutil::deployment;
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
            &format!("{P} {} exec -T caddy", dir.display()),
            out(1, "", "Error: bad directive"),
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
            "Error: bad directive",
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
        // `exec` shares the prefix with ps; the same scripted answer (exit 0) is fine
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
                .contains("caddy is not running: Caddyfile not validated"),
            "{}",
            cap.out()
        );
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
    const HEALTHY: &str =
        "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n";

    fn portfolio_run(
        dir: &std::path::Path,
        r: &FakeRunner,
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
}
