//! Step 1 of `init`: the questions, their checks and their defaults.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;

use crate::commands::{Ask, Ctx, Validate};
use crate::envfile::EnvFile;
use crate::error::{CtlError, Result};
use crate::runner::{Runner, cmd};
use crate::shown;
use crate::state::InitAnswers;
use crate::templates::{
    compose_project, network_app, valid_network_name, valid_publish_list, valid_subnet,
    valid_trusted_list,
};
use crate::types::{DeployMode, Proxy};
use crate::ui::Ui;

/// The address in `.env.example`: it belongs to nobody, so it is never offered.
const SAMPLE_EMAIL: &str = "you@example.com";

/// The host name in a typed or pasted address: `https://Blog.Example/` gives `blog.example`.
/// A port or a user name stays, so that [`valid_host`] refuses it.
pub(crate) fn normalise_host(s: &str) -> String {
    // Only ASCII: some other letters turn into ASCII ones in lowercase.
    let s = s.trim().to_ascii_lowercase();
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(&s);
    let host = s.split(['/', '?', '#']).next().unwrap_or_default();
    host.strip_suffix('.').unwrap_or(host).to_string()
}

/// Checks what [`normalise_host`] makes of `s`.
pub(crate) fn valid_host(s: &str) -> std::result::Result<(), String> {
    let h = normalise_host(s);
    let ok = !h.is_empty()
        && h.contains('.')
        && h.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-'))
        && !h.contains("..")
        && !h.starts_with(['.', '-'])
        && !h.ends_with(['.', '-']);
    if ok {
        Ok(())
    } else {
        Err(t!(
            en: "enter a host name like blog.example.com, with no port, no user name and no accents (capitals and a pasted https:// are fine)",
            vi: "nhập tên miền như blog.example.com, không dấu, không kèm cổng hay tên người dùng (chữ hoa và https:// dán kèm đều được)"
        ))
    }
}

/// [`valid_host`] for a Quick set-up, which needs a name: an IP address is refused.
pub(super) fn valid_domain(s: &str) -> std::result::Result<(), String> {
    let h = normalise_host(s);
    let bare = h.trim_matches(['[', ']']);
    if bare.parse::<IpAddr>().is_ok() || h.parse::<SocketAddr>().is_ok() {
        return Err(t!(
            en: "this is an IP address, but a domain name is needed, because HTTPS is set up for a name: enter one like blog.example.com",
            vi: "đây là địa chỉ IP, nhưng cần có tên miền vì HTTPS được cấp cho tên miền: hãy nhập tên miền như blog.example.com"
        ));
    }
    valid_host(s)
}

fn valid_email(e: &str) -> std::result::Result<(), String> {
    match e.split_once('@') {
        Some((user, domain)) if !user.is_empty() && domain.contains('.') && !e.contains(' ') => {
            Ok(())
        }
        _ => Err(t!(en: "enter an email address", vi: "nhập một địa chỉ email")),
    }
}

/// An absolute path that is safe to pass to the helper container's shell.
pub(super) fn valid_data_path(p: &str) -> std::result::Result<(), String> {
    let name = Path::new(p).file_name();
    if !p.starts_with('/') || name.is_none() {
        return Err(t!(
            en: "enter an absolute path like /srv/featherpost/data",
            vi: "nhập đường dẫn đầy đủ như /srv/featherpost/data"
        ));
    }
    if !p
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
    {
        return Err(t!(
            en: "use only letters, digits, `/`, `.`, `_` and `-`",
            vi: "chỉ dùng chữ không dấu, số, `/`, `.`, `_` và `-`"
        ));
    }
    Ok(())
}

/// The usage error for an answer that differs from the existing `.env`. Host names are
/// compared as [`normalise_host`] writes them.
fn agree(env: Option<&EnvFile>, key: &str, answer: &str) -> Result<()> {
    let same = |v: &str| v == answer || (key.ends_with("_HOST") && normalise_host(v) == answer);
    match env.and_then(|e| e.get(key)).filter(|v| !v.is_empty()) {
        Some(v) if !same(&v) => Err(CtlError::Usage(t!(
            en: "the existing .env says {key}={v}, and init does not change it. Answer the same to finish the installation, then change it with `{change_host}`.",
            vi: "Tệp .env đang ghi {key}={v}, và init không đổi giá trị này. Hãy trả lời giống như vậy để cài xong, rồi đổi bằng `{change_host}`.",
            change_host = shown::command("change-host")
        ))),
        _ => Ok(()),
    }
}

/// The `.env` that is already in the deployment folder.
fn existing_env(ctx: &Ctx) -> Result<Option<EnvFile>> {
    if !ctx.dir.join(".env").exists() {
        return Ok(None);
    }
    crate::commands::read_env(&ctx.dir).map(Some)
}

/// The default of a question: the value in an existing `.env`, else the earlier answer.
fn default_for(env: Option<&EnvFile>, key: &str, old: Option<&str>) -> Option<String> {
    env.and_then(|e| e.get(key))
        .filter(|v| !v.is_empty())
        .or_else(|| old.map(str::to_string))
}

/// The default of the email question, never the sample of `.env.example`.
fn default_email(env: Option<&EnvFile>, prev: Option<&InitAnswers>) -> Option<String> {
    let real = |e: &String| !e.is_empty() && e != SAMPLE_EMAIL;
    env.and_then(|e| e.get("ACME_EMAIL"))
        .filter(real)
        .or_else(|| prev?.acme_email.clone().filter(real))
}

/// The data folder when nobody names another: `data` in the deployment folder.
fn data_in(dir: &Path) -> Result<String> {
    Ok(std::path::absolute(dir)?.join("data").display().to_string())
}

/// Asks for a host name; any pasted address of it will do.
pub(crate) fn ask_host(
    ui: &mut Ui,
    ask: &mut dyn Ask,
    prompt: &str,
    default: Option<&str>,
    validate: Validate,
) -> Result<String> {
    Ok(normalise_host(&ask.text(ui, prompt, default, validate)?))
}

/// Step 1 of a Quick set-up: only the domain and the email. The rest is one host name, the
/// bundled Caddy, Compose's own network and the data in the deployment folder. The defaults
/// and the check against an existing `.env` are those of [`ask_answers`].
pub(super) fn ask_quick(
    ctx: &mut Ctx,
    ask: &mut dyn Ask,
    prev: Option<&InitAnswers>,
) -> Result<InitAnswers> {
    let env = existing_env(ctx)?;
    let env = env.as_ref();
    let mode = DeployMode::Single;
    if env.and_then(|e| e.get("DEPLOY_MODE")).as_deref() == Some(DeployMode::Split.as_str()) {
        let dir = ctx.dir.display();
        return Err(CtlError::Usage(t!(
            en: "{dir} is already set up for three domains, and Quick uses only one. Nothing was changed. To keep the three domains, run `{init}` again and choose `Custom`",
            vi: "{dir} đã được thiết lập cho 3 tên miền, còn kiểu Nhanh chỉ dùng 1. Chưa có gì thay đổi. Muốn giữ 3 tên miền, hãy chạy lại `{init}` rồi chọn `Tùy chỉnh`",
            init = shown::command("init")
        )));
    }
    agree(env, "DEPLOY_MODE", mode.as_str())?;
    let data_path = data_in(&ctx.dir)?;
    // Nobody is asked for this folder here: say now what is wrong with it, before the questions.
    let used = match env {
        Some(env) if env.get("DATA_PATH").is_some_and(|p| !p.is_empty()) => {
            std::path::absolute(crate::commands::data_path(env, &ctx.dir))?
                .display()
                .to_string()
        }
        _ => data_path.clone(),
    };
    valid_data_path(&used).map_err(|why| {
        CtlError::Usage(t!(
            en: "the data cannot be in {used}: {why}. Nothing was changed. Name another deployment folder with --dir",
            vi: "không đặt được dữ liệu ở {used}: {why}. Chưa có gì thay đổi. Hãy chọn thư mục cài đặt khác bằng --dir"
        ))
    })?;
    let ui = &mut *ctx.ui;
    ui.info(&t!(
        en: "The blog and the admin share one address. To separate them later, which is safer, run: {change_host}",
        vi: "Blog và trang admin dùng chung một tên miền. Muốn tách riêng cho an toàn hơn, sau này chạy: {change_host}",
        change_host = shown::command("change-host")
    ));
    let public_host = ask_host(
        ui,
        ask,
        &t!(en: "Your blog's domain", vi: "Tên miền của blog"),
        default_for(env, "PUBLIC_HOST", prev.map(|p| p.public_host.as_str())).as_deref(),
        valid_domain,
    )?;
    agree(env, "PUBLIC_HOST", &public_host)?;
    let acme_email = ask.text(
        ui,
        &t!(en: "Email for HTTPS notices", vi: "Email nhận thông báo về HTTPS"),
        default_email(env, prev).as_deref(),
        valid_email,
    )?;
    Ok(InitAnswers {
        mode,
        public_host,
        admin_host: None,
        pages_host: None,
        proxy: Proxy::Caddy,
        acme_email: Some(acme_email),
        data_path,
        publish: Vec::new(),
        network: None,
        network_new: false,
        network_subnet: None,
        trusted_proxies: Vec::new(),
    })
}

/// Step 1. Defaults come from an existing `.env`, then from earlier answers; the mode and
/// the hosts must agree with that `.env`.
pub(super) fn ask_answers(
    ctx: &mut Ctx,
    ask: &mut dyn Ask,
    prev: Option<&InitAnswers>,
) -> Result<InitAnswers> {
    let env = existing_env(ctx)?;
    let env = env.as_ref();
    let default = |key: &str, old: Option<&str>| default_for(env, key, old);
    let default_data = data_in(&ctx.dir)?;
    let project = compose_project(&ctx.dir);
    let r = ctx.r;
    let ui = &mut *ctx.ui;
    let labels = [
        t!(
            en: "Split: blog, admin and HTML pages on three host names (recommended)",
            vi: "Tách riêng: blog, admin và trang HTML trên 3 tên miền (khuyên dùng)"
        ),
        t!(
            en: "Single: one host name; admin under /admin, HTML pages under /p/",
            vi: "Dùng chung: 1 tên miền; admin ở /admin, trang HTML ở /p/"
        ),
    ];
    let mode = match ask.choose(
        ui,
        &t!(en: "How is the blog reached?", vi: "Blog dùng mấy tên miền?"),
        &labels.each_ref().map(String::as_str),
    )? {
        0 => DeployMode::Split,
        _ => DeployMode::Single,
    };
    agree(env, "DEPLOY_MODE", mode.as_str())?;
    let public = ask_host(
        ui,
        ask,
        &t!(en: "Public host name (the blog)", vi: "Tên miền của blog"),
        default("PUBLIC_HOST", prev.map(|p| p.public_host.as_str())).as_deref(),
        valid_host,
    )?;
    agree(env, "PUBLIC_HOST", &public)?;
    let (mut admin, mut pages) = (None, None);
    if mode == DeployMode::Split {
        let mut taken = vec![public.clone()];
        for (prompt, key, old, slot) in [
            (
                t!(en: "Admin host name", vi: "Tên miền của trang admin"),
                "ADMIN_HOST",
                prev.and_then(|p| p.admin_host.as_deref()),
                &mut admin,
            ),
            (
                t!(en: "HTML pages host name", vi: "Tên miền của các trang HTML"),
                "PAGES_HOST",
                prev.and_then(|p| p.pages_host.as_deref()),
                &mut pages,
            ),
        ] {
            let old = default(key, old);
            let host = loop {
                let h = ask_host(ui, ask, &prompt, old.as_deref(), valid_host)?;
                agree(env, key, &h)?;
                if taken.contains(&h) {
                    ui.warn(&t!(
                        en: "{h} is already used: each host name must differ",
                        vi: "{h} đã được dùng: mỗi tên miền phải khác nhau"
                    ));
                } else {
                    break h;
                }
            };
            taken.push(host.clone());
            *slot = Some(host);
        }
    }
    // The message about busy ports names the second label, and others of `init`.
    let labels = [
        t!(
            en: "Bundled Caddy: automatic HTTPS, needs ports 80 and 443",
            vi: "Caddy kèm sẵn: tự lo HTTPS, cần cổng 80 và 443"
        ),
        t!(
            en: "None: I already run a reverse proxy",
            vi: "Không dùng Caddy: tôi đã có reverse proxy riêng"
        ),
    ];
    let proxy = match ask.choose(
        ui,
        &t!(en: "Reverse proxy", vi: "Reverse proxy"),
        &labels.each_ref().map(String::as_str),
    )? {
        0 => Proxy::Caddy,
        _ => Proxy::None,
    };
    let acme_email = match proxy {
        Proxy::Caddy => Some(ask.text(
            ui,
            &t!(
                en: "Email for Let's Encrypt notices (ACME_EMAIL)",
                vi: "Email nhận thông báo về HTTPS"
            ),
            default_email(env, prev).as_deref(),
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
            &t!(
                en: "Your reverse proxy's address as this server sees it, for TRUSTED_PROXIES (IP or range, such as 10.0.0.2): only it may set the client address",
                vi: "Địa chỉ của reverse proxy mà máy chủ này nhìn thấy, cho TRUSTED_PROXIES (IP hoặc dải IP, như 10.0.0.2): chỉ nó được báo địa chỉ của người đọc"
            ),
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
        let prompt = if trusted_proxies.is_empty() {
            t!(
                en: "Your proxy container's address on {name}, for TRUSTED_PROXIES (IP or range, such as 172.20.0.5; empty or `none`: any container there may set the client address)",
                vi: "Địa chỉ của container proxy trên {name}, cho TRUSTED_PROXIES (IP hoặc dải IP, như 172.20.0.5; để trống hoặc `none`: container nào ở đó cũng được báo địa chỉ của người đọc)"
            )
        } else {
            t!(
                en: "Your proxy container's address on {name}, for TRUSTED_PROXIES (IP or range, such as 172.20.0.5; empty or `none`: no container there may set it, only the proxy above)",
                vi: "Địa chỉ của container proxy trên {name}, cho TRUSTED_PROXIES (IP hoặc dải IP, như 172.20.0.5; để trống hoặc `none`: không container nào ở đó được báo địa chỉ của người đọc, chỉ proxy ở trên)"
            )
        };
        let answer = ask.text_optional(ui, &prompt, old.as_deref(), valid_trusted_or_empty)?;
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
        &t!(en: "Data folder (DATA_PATH)", vi: "Thư mục dữ liệu (DATA_PATH)"),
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
    let app = network_app(project);
    let mut labels = vec![t!(
        en: "Its own network (Compose makes {project}_default)",
        vi: "Network riêng của blog (Compose tạo {project}_default)"
    )];
    labels.extend(existing.iter().map(|(n, d)| {
        t!(
            en: "Join {n} ({d}): containers on it reach the app as {app}",
            vi: "Dùng chung {n} ({d}): container ở đó gọi blog bằng {app}"
        )
    }));
    labels.push(t!(en: "Create a new network", vi: "Tạo network mới"));
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let question = t!(
        en: "Docker network for the containers",
        vi: "Docker network cho các container"
    );
    let pick = ask.choose(ui, &question, &refs)?;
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
            &t!(en: "Name of the new network", vi: "Tên của network mới"),
            Some(&old),
            valid_network_name,
        )?;
        if existing.iter().any(|(e, _)| *e == n) {
            ui.warn(&t!(
                en: "{n} already exists: pick it from the list to join it, or choose another name",
                vi: "{n} đã có rồi: hãy chọn nó trong danh sách để dùng chung, hoặc đặt tên khác"
            ));
        } else {
            break n;
        }
    };
    let labels = [
        t!(en: "Docker picks one", vi: "Để Docker tự chọn"),
        t!(
            en: "Set a subnet (such as 172.30.0.0/24)",
            vi: "Tự đặt subnet (như 172.30.0.0/24)"
        ),
    ];
    let subnet = match ask.choose(
        ui,
        &t!(en: "Subnet of the new network", vi: "Subnet của network mới"),
        &labels.each_ref().map(String::as_str),
    )? {
        0 => None,
        _ => {
            let old = prev.and_then(|p| p.network_subnet.clone());
            let prompt = t!(en: "Subnet (CIDR)", vi: "Subnet (CIDR)");
            Some(ask.text(ui, &prompt, old.as_deref(), valid_subnet_answer)?)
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
    match (proxy, trust.container.is_empty(), trust.remote.is_empty()) {
        (Proxy::Caddy, _, _) => (
            false,
            t!(
                en: "Only Caddy joins {name}; the app stays on its own network",
                vi: "Chỉ Caddy vào {name}; blog vẫn ở network riêng của nó"
            ),
        ),
        (Proxy::None, false, _) => {
            let container = trust.container.join(", ");
            (
                true,
                t!(
                    en: "every container on {name} reaches the app directly ({target}), past your proxy's rules; the app believes the client address only from TRUSTED_PROXIES, so give your proxy container the address {container} on {name}",
                    vi: "mọi container trên {name} đều gọi thẳng được blog ({target}), không qua các quy tắc của proxy; blog chỉ tin địa chỉ người đọc do TRUSTED_PROXIES báo, nên hãy đặt cho container proxy địa chỉ {container} trên {name}"
                ),
            )
        }
        (Proxy::None, true, false) => {
            let (remote, flag) = (trust.remote.join(", "), trust.remote.join(","));
            (
                true,
                t!(
                    en: "every container on {name} reaches the app directly ({target}), past your proxy's rules; the app believes the client address only from {remote}, so a proxy container there would show every reader as its own address: add its address later (`{config_publish} --proxy {flag},<IP>`)",
                    vi: "mọi container trên {name} đều gọi thẳng được blog ({target}), không qua các quy tắc của proxy; blog chỉ tin địa chỉ người đọc do {remote} báo, nên nếu có container proxy ở đó, mọi người đọc sẽ hiện ra với địa chỉ của nó: khi ấy hãy thêm địa chỉ của nó (`{config_publish} --proxy {flag},<IP>`)",
                    config_publish = shown::command("config publish")
                ),
            )
        }
        (Proxy::None, true, true) => (
            true,
            t!(
                en: "every container on {name} reaches the app directly ({target}), past your proxy's rules, and without TRUSTED_PROXIES the app believes the client address any of them sends: put only your proxy and containers you trust on {name}, or give your proxy container a fixed address there and name it later with `{config_publish} --proxy <IP>`",
                vi: "mọi container trên {name} đều gọi thẳng được blog ({target}), không qua các quy tắc của proxy, và khi không có TRUSTED_PROXIES thì blog tin địa chỉ người đọc do bất kỳ container nào báo: chỉ để proxy và các container bạn tin tưởng trên {name}, hoặc đặt cho container proxy một địa chỉ cố định ở đó rồi khai báo sau bằng `{config_publish} --proxy <IP>`",
                config_publish = shown::command("config publish")
            ),
        ),
    }
}

fn valid_subnet_answer(s: &str) -> std::result::Result<(), String> {
    if s.is_empty() {
        return Err(t!(
            en: "enter a subnet like 172.30.0.0/24",
            vi: "nhập một subnet như 172.30.0.0/24"
        ));
    }
    valid_subnet(s)
}

/// Without Caddy the app is published on `127.0.0.1:3000`; a proxy on another server needs
/// it on a private address too.
fn ask_publish(ui: &mut Ui, ask: &mut dyn Ask, prev: &[String]) -> Result<Vec<String>> {
    let labels = [
        t!(
            en: "On this server: 127.0.0.1:3000 only",
            vi: "Trên máy chủ này: chỉ 127.0.0.1:3000"
        ),
        t!(
            en: "From other servers too: add addresses (such as a private IP)",
            vi: "Từ máy chủ khác nữa: thêm địa chỉ (như IP nội bộ)"
        ),
    ];
    let more = ask.choose(
        ui,
        &t!(
            en: "Where does your reverse proxy reach the app?",
            vi: "Reverse proxy của bạn gọi blog từ đâu?"
        ),
        &labels.each_ref().map(String::as_str),
    )?;
    if more == 0 {
        return Ok(Vec::new());
    }
    let old = prev.join(", ");
    let answer = ask.text(
        ui,
        &t!(
            en: "Addresses for the app, IP:PORT, separated by commas (such as 10.0.0.5:3000)",
            vi: "Các địa chỉ của blog, dạng IP:PORT, cách nhau bằng dấu phẩy (như 10.0.0.5:3000)"
        ),
        (!old.is_empty()).then_some(old.as_str()),
        valid_publish_answer,
    )?;
    valid_publish_list(&answer).map_err(CtlError::Usage)
}

fn valid_publish_answer(s: &str) -> std::result::Result<(), String> {
    match valid_publish_list(s)? {
        list if list.is_empty() => Err(t!(
            en: "give at least one address",
            vi: "nhập ít nhất một địa chỉ"
        )),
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
