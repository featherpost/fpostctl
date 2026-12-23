//! Steps 4 and 5 of `init`: `.env`, the template files and the data folder.

use super::ask::valid_data_path;
use crate::commands::{Ctx, data_path};
use crate::envfile::{EnvFile, write_private};
use crate::error::{CtlError, Result};
use crate::release;
use crate::runner::cmd;
use crate::state::InitAnswers;
use crate::templates;
use crate::types::{DeployMode, Proxy};

/// The helper image that creates the data folder with the app's owner.
const HELPER_IMAGE: &str = "alpine:3";

/// The app's user and group inside the image.
const APP_OWNER: &str = "65532:65532";

/// The `.env` values the answers give.
fn answer_values(a: &InitAnswers) -> Vec<(&'static str, String)> {
    let mut v = vec![
        ("DEPLOY_MODE", a.mode.as_str().to_string()),
        ("PUBLIC_HOST", a.public_host.clone()),
    ];
    match a.mode {
        DeployMode::Split => {
            v.push(("ADMIN_HOST", a.admin_host.clone().unwrap_or_default()));
            v.push(("PAGES_HOST", a.pages_host.clone().unwrap_or_default()));
        }
        // Blank, so the example's sample hosts are not merged in: they mean nothing here.
        DeployMode::Single => {
            v.push(("ADMIN_HOST", String::new()));
            v.push(("PAGES_HOST", String::new()));
        }
    }
    if a.proxy == Proxy::Caddy {
        v.push(("ACME_EMAIL", a.acme_email.clone().unwrap_or_default()));
        v.push(("CADDYFILE", format!("./Caddyfile.{}", a.mode.as_str())));
    }
    v.push(("DATA_PATH", a.data_path.clone()));
    v
}

/// 32 random bytes as hex.
fn new_secret() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|e| CtlError::Failed(format!("random number generator: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Step 4: `.env` and the template files. A `.env` already there keeps every value; only
/// the version is replaced and missing keys are added.
pub(super) fn write_files(ctx: &mut Ctx, a: &InitAnswers, version: &str, tag: &str) -> Result<()> {
    let step = ctx.ui.step_start("Writing the deployment files");
    let example = EnvFile::parse(&release::file_at(ctx.r, tag, "deploy/.env.example")?);
    let plan = templates::plan(
        ctx.r,
        tag,
        a.proxy,
        a.mode,
        &a.publish,
        a.network.as_deref(),
        &templates::compose_project(&ctx.dir),
    )?;
    let path = ctx.dir.join(".env");
    let fresh = !path.exists();
    let mut env = if fresh {
        example.clone()
    } else {
        crate::commands::read_env(&ctx.dir)?
    };
    let mut kept = Vec::new();
    for (key, value) in answer_values(a) {
        match env.get(key).filter(|v| !v.is_empty()) {
            Some(old) if !fresh => {
                if old != value && !value.is_empty() {
                    kept.push(format!("{key} kept as `{old}` (from the existing .env)"));
                }
            }
            _ => env.set(key, &value),
        }
    }
    // TRUSTED_PROXIES follows the answers, also over an existing .env: a value left from
    // other answers (a proxy on another server, then the bundled Caddy) would make the app
    // ignore the real proxy's X-Forwarded-For, or believe a peer no longer meant.
    let want = a.trusted_proxies.join(",");
    let old = env.get("TRUSTED_PROXIES").unwrap_or_default();
    if old != want {
        env.set("TRUSTED_PROXIES", &want);
        if !old.is_empty() {
            let new = if want.is_empty() {
                "empty"
            } else {
                want.as_str()
            };
            kept.push(format!(
                "TRUSTED_PROXIES was `{old}` in the existing .env and is now {new}, from the \
                 answers"
            ));
        }
    }
    if !fresh {
        let today = ctx.r.now().strftime("%Y-%m-%d").to_string();
        env.merge_from_example(&example, &today);
    }
    let has = |k: &str| env.get(k).is_some_and(|v| !v.is_empty());
    if !has("SESSION_SECRET") && !has("SESSION_SECRET_FILE") {
        env.set("SESSION_SECRET", &new_secret()?);
    }
    env.set("FEATHERPOST_VERSION", version);
    write_private(&path, &env.to_string())?;
    templates::apply(&ctx.dir, &plan)?;
    ctx.ui.step_ok(step, &format!("version {version}"));
    for k in kept {
        ctx.ui.warn(&k);
    }
    Ok(())
}

/// Step 5: create the data folder owned by the app's user; existing data is used as is.
pub(super) fn data_folder(ctx: &mut Ctx, env: &EnvFile) -> Result<()> {
    let data = std::path::absolute(data_path(env, &ctx.dir))?;
    let shown = data.display().to_string();
    valid_data_path(&shown).map_err(|e| CtlError::Usage(format!("DATA_PATH {shown}: {e}")))?;
    let has_content = data
        .read_dir()
        .map(|mut d| d.next().is_some())
        .unwrap_or(false);
    if has_content {
        ctx.ui.info(&format!(
            "{} is not empty: existing data will be used (the server migrates it on start)",
            data.display()
        ));
        return Ok(());
    }
    let (Some(parent), Some(name)) = (data.parent(), data.file_name()) else {
        return Err(CtlError::Usage(format!(
            "DATA_PATH {} is not a folder path",
            data.display()
        )));
    };
    let name = name.to_string_lossy();
    let step = ctx.ui.step_start(&format!("Creating {}", data.display()));
    let c = cmd(
        "docker",
        &[
            "run",
            "--rm",
            "-v",
            &format!("{}:/p", parent.display()),
            HELPER_IMAGE,
            "sh",
            "-c",
            &format!("mkdir -p \"/p/$1\" && chown {APP_OWNER} \"/p/$1\""),
            "_",
            &name,
        ],
    );
    let out = ctx.r.run(&c)?;
    if out.code != 0 {
        ctx.ui.step_fail(step, "");
        return Err(CtlError::Failed(format!(
            "cannot create {} (exit {}): {}",
            data.display(),
            out.code,
            out.stderr.trim()
        )));
    }
    ctx.ui.step_ok(step, &format!("owner {APP_OWNER}"));
    Ok(())
}
