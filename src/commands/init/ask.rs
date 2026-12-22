//! Step 1 of `init`: the questions, their checks and their defaults.

use std::path::Path;

use crate::commands::Ctx;
use crate::envfile::EnvFile;
use crate::error::{CtlError, Result};
use crate::state::InitAnswers;
use crate::templates::valid_publish_list;
use crate::types::{DeployMode, Proxy};
use crate::ui::Ui;

/// Checks a typed answer; the error is shown under the prompt.
pub(crate) type Validate = fn(&str) -> std::result::Result<(), String>;

/// Where the answers come from: the terminal, or a script in tests.
pub(crate) trait Ask {
    /// The index of the chosen label.
    fn choose(&mut self, ui: &mut Ui, prompt: &str, labels: &[&str]) -> Result<usize>;
    fn text(
        &mut self,
        ui: &mut Ui,
        prompt: &str,
        default: Option<&str>,
        validate: Validate,
    ) -> Result<String>;
}

/// The operator at the terminal.
pub(super) struct Terminal;

impl Ask for Terminal {
    fn choose(&mut self, ui: &mut Ui, prompt: &str, labels: &[&str]) -> Result<usize> {
        let items: Vec<(usize, String)> = labels
            .iter()
            .enumerate()
            .map(|(i, l)| (i, l.to_string()))
            .collect();
        ui.select(prompt, &items)
    }

    fn text(
        &mut self,
        ui: &mut Ui,
        prompt: &str,
        default: Option<&str>,
        validate: Validate,
    ) -> Result<String> {
        ui.input(prompt, default, validate)
    }
}

fn valid_host(h: &str) -> std::result::Result<(), String> {
    let ok = !h.is_empty()
        && h.contains('.')
        && h.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-'))
        && !h.starts_with(['.', '-'])
        && !h.ends_with(['.', '-']);
    if ok {
        Ok(())
    } else {
        Err(
            "enter a lowercase host name like blog.example.com, without scheme, port or path"
                .into(),
        )
    }
}

fn valid_email(e: &str) -> std::result::Result<(), String> {
    match e.split_once('@') {
        Some((user, domain)) if !user.is_empty() && domain.contains('.') && !e.contains(' ') => {
            Ok(())
        }
        _ => Err("enter an email address".into()),
    }
}

/// An absolute path that is safe to pass to the helper container's shell.
pub(super) fn valid_data_path(p: &str) -> std::result::Result<(), String> {
    let name = Path::new(p).file_name();
    if !p.starts_with('/') || name.is_none() {
        return Err("enter an absolute path like /srv/featherpost/data".into());
    }
    if !p
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
    {
        return Err("use only letters, digits, `/`, `.`, `_` and `-`".into());
    }
    Ok(())
}

/// The usage error for an answer that differs from the existing `.env`.
fn agree(env: Option<&EnvFile>, key: &str, answer: &str) -> Result<()> {
    match env.and_then(|e| e.get(key)).filter(|v| !v.is_empty()) {
        Some(v) if v != answer => Err(CtlError::Usage(format!(
            "the existing .env says {key}={v}; changing it is `fpostctl change-host` \
             (not available yet). Edit .env by hand or answer the same."
        ))),
        _ => Ok(()),
    }
}

/// Step 1. Defaults come from an existing `.env`, then from earlier answers; the mode and
/// the hosts must agree with that `.env`.
pub(super) fn ask_answers(
    ctx: &mut Ctx,
    ask: &mut dyn Ask,
    prev: Option<&InitAnswers>,
) -> Result<InitAnswers> {
    let env = if ctx.dir.join(".env").exists() {
        Some(crate::commands::read_env(&ctx.dir)?)
    } else {
        None
    };
    let env = env.as_ref();
    let default = |key: &str, old: Option<&str>| {
        env.and_then(|e| e.get(key))
            .filter(|v| !v.is_empty())
            .or_else(|| old.map(str::to_string))
    };
    let default_data = std::path::absolute(&ctx.dir)?.join("data");
    let default_data = default_data.display().to_string();
    let ui = &mut *ctx.ui;
    let mode = match ask.choose(
        ui,
        "How is the blog reached?",
        &[
            "Split: blog, admin and HTML pages on three host names (recommended)",
            "Single: one host name; admin under /admin, HTML pages under /p/",
        ],
    )? {
        0 => DeployMode::Split,
        _ => DeployMode::Single,
    };
    agree(env, "DEPLOY_MODE", mode.as_str())?;
    let public = ask.text(
        ui,
        "Public host name (the blog)",
        default("PUBLIC_HOST", prev.map(|p| p.public_host.as_str())).as_deref(),
        valid_host,
    )?;
    agree(env, "PUBLIC_HOST", &public)?;
    let (mut admin, mut pages) = (None, None);
    if mode == DeployMode::Split {
        let mut taken = vec![public.clone()];
        for (prompt, key, old, slot) in [
            (
                "Admin host name",
                "ADMIN_HOST",
                prev.and_then(|p| p.admin_host.as_deref()),
                &mut admin,
            ),
            (
                "HTML pages host name",
                "PAGES_HOST",
                prev.and_then(|p| p.pages_host.as_deref()),
                &mut pages,
            ),
        ] {
            let old = default(key, old);
            let host = loop {
                let h = ask.text(ui, prompt, old.as_deref(), valid_host)?;
                agree(env, key, &h)?;
                if taken.contains(&h) {
                    ui.warn(&format!("{h} is already used: each host name must differ"));
                } else {
                    break h;
                }
            };
            taken.push(host.clone());
            *slot = Some(host);
        }
    }
    let proxy = match ask.choose(
        ui,
        "Reverse proxy",
        &[
            "Bundled Caddy: automatic HTTPS, needs ports 80 and 443",
            "None: I already run a reverse proxy",
        ],
    )? {
        0 => Proxy::Caddy,
        _ => Proxy::None,
    };
    let acme_email = match proxy {
        Proxy::Caddy => Some(ask.text(
            ui,
            "Email for Let's Encrypt notices (ACME_EMAIL)",
            default("ACME_EMAIL", prev.and_then(|p| p.acme_email.as_deref())).as_deref(),
            valid_email,
        )?),
        Proxy::None => None,
    };
    let publish = match proxy {
        Proxy::Caddy => Vec::new(),
        Proxy::None => ask_publish(ui, ask, prev.map_or(&[][..], |p| p.publish.as_slice()))?,
    };
    let data_default = default(
        "DATA_PATH",
        Some(prev.map_or(default_data.as_str(), |p| p.data_path.as_str())),
    );
    let data_path = ask.text(
        ui,
        "Data folder (DATA_PATH)",
        data_default.as_deref(),
        valid_data_path,
    )?;
    Ok(InitAnswers {
        mode,
        public_host: public,
        admin_host: admin,
        pages_host: pages,
        proxy,
        acme_email,
        data_path,
        publish,
    })
}

/// Without Caddy the app is published on `127.0.0.1:3000`; a proxy on another server needs
/// it on a private address too.
fn ask_publish(ui: &mut Ui, ask: &mut dyn Ask, prev: &[String]) -> Result<Vec<String>> {
    let more = ask.choose(
        ui,
        "Where does your reverse proxy reach the app?",
        &[
            "On this server: 127.0.0.1:3000 only",
            "From other servers too: add addresses (such as a private IP)",
        ],
    )?;
    if more == 0 {
        return Ok(Vec::new());
    }
    let old = prev.join(", ");
    let answer = ask.text(
        ui,
        "Addresses for the app, IP:PORT, separated by commas (such as 10.0.0.5:3000)",
        (!old.is_empty()).then_some(old.as_str()),
        valid_publish_answer,
    )?;
    valid_publish_list(&answer).map_err(CtlError::Usage)
}

fn valid_publish_answer(s: &str) -> std::result::Result<(), String> {
    match valid_publish_list(s)? {
        list if list.is_empty() => Err("give at least one address".into()),
        _ => Ok(()),
    }
}

/// The host names of the answers.
pub(super) fn answer_hosts(a: &InitAnswers) -> Vec<String> {
    std::iter::once(&a.public_host)
        .chain(a.admin_host.iter())
        .chain(a.pages_host.iter())
        .cloned()
        .collect()
}
