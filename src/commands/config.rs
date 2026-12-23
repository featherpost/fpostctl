//! `config check` and `init --print-proxy-config`.

use serde_json::json;

use super::{Ctx, hosts, read_env};
use crate::docker::{APP, Compose, Health};
use crate::envfile::{Finding, Level};
use crate::error::{CtlError, Result};
use crate::health::check_hosts;
use crate::release;
use crate::state::{self, CtlFile};
use crate::templates::{
    diff, has_custom_import, proxy_requirements, valid_publish_list, with_published,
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
pub fn findings(ctx: &Ctx) -> Result<Vec<Finding>> {
    let file = state::require(&ctx.dir)?;
    let env = read_env(&ctx.dir)?;
    let mut out = env.check(file.mode, file.proxy);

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
pub fn publish(ctx: &mut Ctx, addresses: &[String], none: bool) -> Result<()> {
    // Also on an init that stopped half way: a published address the machine does not have
    // stops init at "start", and this is how to change it before continuing.
    let mut file = match CtlFile::load(&ctx.dir)? {
        Some(f) if f.state.is_none() && f.answers.is_some() => f,
        _ => state::require(&ctx.dir)?,
    };
    let unfinished = file.state.is_none();
    if addresses.is_empty() && !none {
        if ctx.ui.mode == Mode::Json {
            ctx.ui
                .json(&json!({ "publish": file.publish, "always": "127.0.0.1:3000" }));
        } else {
            ctx.ui.info("127.0.0.1:3000 (always)");
            for p in &file.publish {
                ctx.ui.info(p);
            }
        }
        return Ok(());
    }
    if file.proxy == Proxy::Caddy {
        return Err(CtlError::Usage(
            "the bundled Caddy reaches the app inside Docker and is published on 80 and 443; \
             `config publish` is for a reverse proxy of your own (init with \"None\")"
                .into(),
        ));
    }
    let list = valid_publish_list(&addresses.join(",")).map_err(CtlError::Usage)?;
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
    if ctx.dry_run {
        ctx.ui.info("dry run: nothing is changed. Would write:");
        if let (Some(old), Some(new)) = (&old, &new) {
            ctx.ui.raw(&diff("docker-compose.yml", old, new));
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
    if let Some(a) = file.answers.as_mut() {
        a.publish = list.clone();
    }
    file.publish = list;
    file.save(&ctx.dir)?;
    if unfinished {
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
    ctx.ui.outro_ok(&format!("The app is published on {shown}"));
    Ok(())
}

pub fn print_proxy_config(ctx: &mut Ctx) -> Result<()> {
    // The running version's file when there is one and GitHub answers; else the built-in copy.
    let file = CtlFile::load(&ctx.dir).ok().flatten();
    // The addresses of this deployment, also while its init is stopped half way.
    let publish = file
        .as_ref()
        .map(|f| match (&f.state, &f.answers) {
            (None, Some(a)) => a.publish.clone(),
            _ => f.publish.clone(),
        })
        .unwrap_or_default();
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
    ctx.ui.raw(proxy_requirements(&text, &publish).trim_end());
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
            &addresses,
            none,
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
}
