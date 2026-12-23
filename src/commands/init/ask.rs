//! Step 1 of `init`: the questions, their checks and their defaults.

use std::path::Path;

use crate::commands::Ctx;
use crate::envfile::EnvFile;
use crate::error::{CtlError, Result};
use crate::runner::{Runner, cmd};
use crate::state::InitAnswers;
use crate::templates::{
    compose_project, network_app, valid_network_name, valid_publish_list, valid_subnet,
    valid_trusted_list,
};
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
    /// A text question that may be left empty.
    fn text_optional(
        &mut self,
        ui: &mut Ui,
        prompt: &str,
        default: Option<&str>,
        validate: Validate,
    ) -> Result<String> {
        self.text(ui, prompt, default, validate)
    }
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

    fn text_optional(
        &mut self,
        ui: &mut Ui,
        prompt: &str,
        default: Option<&str>,
        validate: Validate,
    ) -> Result<String> {
        ui.input_optional(prompt, default, validate)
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
    let project = compose_project(&ctx.dir);
    let r = ctx.r;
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
    // A proxy on another server, when the app is published for one.
    let mut trusted_proxies = if publish.is_empty() {
        Vec::new()
    } else {
        let old = default(
            "TRUSTED_PROXIES",
            prev.map(|p| p.trusted_proxies.join(", "))
                .filter(|t| !t.is_empty())
                .as_deref(),
        );
        let answer = ask.text(
            ui,
            "Your reverse proxy's address as this server sees it, for TRUSTED_PROXIES (IP or \
             range, such as 10.0.0.2): only it may set the client address",
            old.as_deref(),
            valid_trusted_answer,
        )?;
        valid_trusted_list(&answer).map_err(CtlError::Usage)?
    };
    let network = ask_network(r, ui, ask, prev, &project)?;
    // On a shared network without Caddy every container there reaches the app: the proxy
    // container on it is a second address, asked on its own (a remote proxy's address is
    // not the container's).
    if let (Proxy::None, Some(name)) = (proxy, network.name.as_deref()) {
        let old = if publish.is_empty() {
            default(
                "TRUSTED_PROXIES",
                prev.map(|p| p.trusted_proxies.join(", "))
                    .filter(|t| !t.is_empty())
                    .as_deref(),
            )
        } else {
            None
        };
        let empty = if trusted_proxies.is_empty() {
            "any container there may set the client address"
        } else {
            "no container there may set it, only the proxy above"
        };
        let answer = ask.text_optional(
            ui,
            &format!(
                "Your proxy container's address on {name}, for TRUSTED_PROXIES (IP or range, \
                 such as 172.20.0.5; empty or `none`: {empty})"
            ),
            old.as_deref(),
            valid_trusted_or_empty,
        )?;
        let mut container = Vec::new();
        if !is_none_answer(&answer) {
            container = valid_trusted_list(&answer).map_err(CtlError::Usage)?;
        }
        let remote = trusted_proxies.clone();
        for t in &container {
            if !trusted_proxies.contains(t) {
                trusted_proxies.push(t.clone());
            }
        }
        warn_shared(
            ui,
            name,
            proxy,
            &Trust {
                remote: &remote,
                container: &container,
            },
            &network_app(&project),
        );
    } else if let Some(name) = network.name.as_deref() {
        warn_shared(ui, name, proxy, &Trust::default(), &network_app(&project));
    }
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
        network: network.name,
        network_new: network.new,
        network_subnet: network.subnet,
        trusted_proxies,
    })
}

fn valid_trusted_answer(s: &str) -> std::result::Result<(), String> {
    valid_trusted_list(s).map(drop)
}

/// An empty answer, or `none`, to an optional question.
fn is_none_answer(s: &str) -> bool {
    let s = s.trim();
    s.is_empty() || s.eq_ignore_ascii_case("none")
}

fn valid_trusted_or_empty(s: &str) -> std::result::Result<(), String> {
    if is_none_answer(s) {
        Ok(())
    } else {
        valid_trusted_answer(s)
    }
}

/// The Docker networks a deployment can join: `(name, driver)`, without Docker's own
/// `bridge`, `host` and `none`, without this folder's own Compose network and without the
/// own network of another Featherpost deployment. Empty when Docker does not answer.
pub(super) fn joinable_networks(r: &dyn Runner, project: &str) -> Vec<(String, String)> {
    let out = r.run(&cmd(
        "docker",
        &["network", "ls", "--format", "{{.Name}}\t{{.Driver}}"],
    ));
    let out = match out {
        Ok(o) if o.code == 0 => o,
        _ => return Vec::new(),
    };
    let own = format!("{project}_default");
    let others = featherpost_networks(r);
    let mut list: Vec<(String, String)> = out
        .stdout
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(n, d)| (n.trim().to_string(), d.trim().to_string()))
        // Only bridge networks: on macvlan or ipvlan the app would get an address of its own on
        // the physical network, and overlay reaches containers on other hosts.
        .filter(|(n, d)| {
            !matches!(n.as_str(), "bridge" | "host" | "none")
                && d == "bridge"
                && *n != own
                && !others.contains(n)
                && valid_network_name(n).is_ok()
        })
        .collect();
    list.sort();
    list
}

/// The own (Compose default) networks of the Featherpost deployments Docker knows: a
/// project with a container of the Featherpost image. Empty when Docker does not answer.
fn featherpost_networks(r: &dyn Runner) -> Vec<String> {
    let out = r.run(&cmd(
        "docker",
        &[
            "container",
            "ls",
            "--all",
            "--format",
            "{{.Label \"com.docker.compose.project\"}}\t{{.Image}}",
        ],
    ));
    let Ok(out) = out else { return Vec::new() };
    if out.code != 0 {
        return Vec::new();
    }
    let mut list: Vec<String> = out
        .stdout
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(p, image)| !p.trim().is_empty() && image.contains("featherpost/featherpost"))
        .map(|(p, _)| format!("{}_default", p.trim()))
        .collect();
    list.sort();
    list.dedup();
    list
}

/// The network answer.
struct NetworkAnswer {
    name: Option<String>,
    new: bool,
    subnet: Option<String>,
}

/// Which Docker network the containers run on: their own (Compose makes it), one already
/// there, or a new one `init` makes.
fn ask_network(
    r: &dyn Runner,
    ui: &mut Ui,
    ask: &mut dyn Ask,
    prev: Option<&InitAnswers>,
    project: &str,
) -> Result<NetworkAnswer> {
    let existing = joinable_networks(r, project);
    let own = format!("Its own network (Compose makes {project}_default)");
    let mut labels: Vec<String> = vec![own];
    labels.extend(existing.iter().map(|(n, d)| {
        format!(
            "Join {n} ({d}): containers on it reach the app as {}",
            network_app(project)
        )
    }));
    labels.push("Create a new network".into());
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let pick = ask.choose(ui, "Docker network for the containers", &refs)?;
    if pick == 0 {
        return Ok(NetworkAnswer {
            name: None,
            new: false,
            subnet: None,
        });
    }
    if let Some((name, _)) = existing.get(pick - 1) {
        return Ok(NetworkAnswer {
            name: Some(name.clone()),
            new: false,
            subnet: None,
        });
    }
    let old = prev
        .filter(|p| p.network_new)
        .and_then(|p| p.network.clone())
        .unwrap_or_else(|| "featherpost".into());
    let name = loop {
        let n = ask.text(
            ui,
            "Name of the new network",
            Some(&old),
            valid_network_name,
        )?;
        if existing.iter().any(|(e, _)| *e == n) {
            ui.warn(&format!(
                "{n} already exists: pick it from the list to join it, or choose another name"
            ));
        } else {
            break n;
        }
    };
    let subnet = match ask.choose(
        ui,
        "Subnet of the new network",
        &["Docker picks one", "Set a subnet (such as 172.30.0.0/24)"],
    )? {
        0 => None,
        _ => {
            let old = prev.and_then(|p| p.network_subnet.clone());
            Some(ask.text(ui, "Subnet (CIDR)", old.as_deref(), valid_subnet_answer)?)
        }
    };
    Ok(NetworkAnswer {
        name: Some(name),
        new: true,
        subnet,
    })
}

/// The `TRUSTED_PROXIES` answers: a proxy on another server, and the proxy container on the
/// shared network.
#[derive(Default)]
pub(super) struct Trust<'a> {
    pub remote: &'a [String],
    pub container: &'a [String],
}

/// What sharing a network means for the app.
fn warn_shared(ui: &mut Ui, name: &str, proxy: Proxy, trust: &Trust, target: &str) {
    match shared_note(name, proxy, trust, target) {
        (true, note) => ui.warn(&note),
        (false, note) => ui.info(&note),
    }
}

/// The note for [`warn_shared`], and whether it is a warning.
pub(super) fn shared_note(name: &str, proxy: Proxy, trust: &Trust, target: &str) -> (bool, String) {
    let reach = format!(
        "every container on {name} reaches the app directly ({target}), past your proxy's rules"
    );
    match (proxy, trust.container.is_empty(), trust.remote.is_empty()) {
        (Proxy::Caddy, _, _) => (
            false,
            format!("Only Caddy joins {name}; the app stays on its own network"),
        ),
        (Proxy::None, false, _) => (
            true,
            format!(
                "{reach}; the app believes the client address only from TRUSTED_PROXIES, so \
                 give your proxy container the address {} on {name}",
                trust.container.join(", ")
            ),
        ),
        (Proxy::None, true, false) => (
            true,
            format!(
                "{reach}; the app believes the client address only from {}, so a proxy \
                 container there would show every reader as its own address: add its address \
                 later (`fpostctl config publish --proxy {},<IP>`)",
                trust.remote.join(", "),
                trust.remote.join(",")
            ),
        ),
        (Proxy::None, true, true) => (
            true,
            format!(
                "{reach}, and without TRUSTED_PROXIES the app believes the client address any \
                 of them sends: put only your proxy and containers you trust on {name}, or give \
                 your proxy container a fixed address there and name it later with `fpostctl \
                 config publish --proxy <IP>`"
            ),
        ),
    }
}

fn valid_subnet_answer(s: &str) -> std::result::Result<(), String> {
    if s.is_empty() {
        return Err("enter a subnet like 172.30.0.0/24".into());
    }
    valid_subnet(s)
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
