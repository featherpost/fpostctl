//! `config check` and `init --print-proxy-config`.

use serde_json::json;

use super::{Ctx, hosts, read_env};
use crate::docker::{Compose, Health};
use crate::envfile::{Finding, Level};
use crate::error::{CtlError, Result};
use crate::health::check_hosts;
use crate::release;
use crate::state::{self, CtlFile};
use crate::templates::{has_custom_import, proxy_requirements};
use crate::types::{DeployMode, Proxy};
use crate::ui::Mode;

/// The no-proxy Compose file of the newest release known when fpostctl was built.
const EMBEDDED_NO_PROXY: &str = include_str!("../../../../deploy/docker-compose.no-proxy.yml");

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

pub fn print_proxy_config(ctx: &mut Ctx) -> Result<()> {
    // The running version's file when there is one and GitHub answers; else the built-in copy.
    let running = CtlFile::load(&ctx.dir)
        .ok()
        .flatten()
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
    ctx.ui.raw(proxy_requirements(&text).trim_end());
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
}
