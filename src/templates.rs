//! The deployment files a version needs, writing them, diffs and the proxy requirements.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use similar::TextDiff;

use crate::envfile::mask_value;
use crate::error::{CtlError, Result};
use crate::i18n::{self, Lang};
use crate::release;
use crate::runner::Runner;
use crate::shown;
use crate::types::{DeployMode, Proxy};

/// How a file is written to the deployment folder.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileKind {
    /// Always written (the repository's version wins).
    Replace,
    /// Written only when the file is absent: it belongs to the owner.
    CreateIfMissing,
}

/// One file to write, with its path relative to the deployment folder.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PlannedFile {
    pub path: PathBuf,
    pub content: String,
    pub kind: FileKind,
}

/// The files a version needs.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FilePlan {
    pub files: Vec<PlannedFile>,
}

/// The line that makes a Caddyfile read the owner's own config.
pub const CUSTOM_IMPORT: &str = "import /etc/caddy/custom/*.caddy";

const CUSTOM_CADDY: &str = "# Your own Caddy config. fpostctl never overwrites this file.\n\
# Every *.caddy file in this folder is imported inside each site block of the\n\
# Caddyfile (for example a header, a log or an IP allow-list), but not inside\n\
# the blocks that redirect the blog's old addresses.\n";

/// The no-proxy Compose file of the newest release known when fpostctl was built.
pub(crate) const EMBEDDED_NO_PROXY: &str = include_str!("../deploy/docker-compose.no-proxy.yml");

/// The comment at the top of [`EMBEDDED_NO_PROXY`] in Vietnamese. A test tells when that file
/// has changed. `{target}` is where the proxy sends the blog.
const REQUIREMENTS_VI: &str = "\
Chỉ có Featherpost, dành cho máy chủ đã chạy sẵn một reverse proxy
(Nginx, Traefik, Nginx Proxy Manager, Cloudflare Tunnel, ...).

Proxy của bạn phải:
  - chuyển PUBLIC_HOST và ADMIN_HOST tới {target} và giữ nguyên header Host;
  - đặt X-Forwarded-For là địa chỉ thật của người đọc, thay cho mọi giá trị do họ gửi
    (Nginx: proxy_set_header X-Forwarded-For $remote_addr;). Việc giới hạn số lần đăng
    nhập dựa vào mục cuối của X-Forwarded-For; nếu người đọc tự đặt được giá trị này, họ
    sẽ lách được việc khóa theo IP (chỉ khi DEPLOY_MODE=single hoặc split:
    DEPLOY_MODE=local bỏ qua header này);
  - chuyển PAGES_HOST (split) hoặc /p/ (single) tới blog như các đường dẫn khác: blog tự
    trả các bài HTML, kèm header để cách ly chúng (đừng để proxy tự đọc tệp các trang này);
  - chuyển cả tên miền riêng của portfolio, nếu bạn có đặt PORTFOLIO_HOST,
    kèm chứng chỉ HTTPS của nó và giữ nguyên header Host;
  - chuyển /media/ tới blog như phần còn lại: blog trả các ảnh đã lưu kèm header của chúng
    (đừng để proxy đọc tệp trực tiếp từ $DATA_PATH);
  - nhận dữ liệu gửi lên tới 110 MB, chuyển đi ngay khi nhận và cho đủ thời gian để gửi:
    một bài HTML có thể là tệp zip 100 MiB, một lần nhập bài (import) có thể kèm cả thư
    mục ảnh. Với Nginx (mặc định là 1m):
      client_max_body_size 110m;
      proxy_request_buffering off;
      proxy_read_timeout 300s;
      proxy_send_timeout 300s;
    Gói miễn phí của Cloudflare (cả proxy lẫn Tunnel) chặn dữ liệu trên 100 MB: hãy giữ
    tệp zip của bài HTML nhỏ hơn mức đó, hoặc đặt bản ghi DNS của tên miền trang admin
    thành \"DNS only\".

Blog chỉ mở tại 127.0.0.1:3000. Nếu proxy nằm trên máy chủ khác, hãy thêm mỗi địa
chỉ một dòng dưới `ports`, như \"10.0.0.5:3000:3000\" (luôn ghi rõ IP: nếu không,
Docker mở cả trên địa chỉ công khai), và giữ lại dòng 127.0.0.1. Khi dùng fpostctl,
chỉ cần chạy `fpostctl config publish 10.0.0.5:3000`: lệnh này tự ghi các dòng đó,
cả sau mỗi lần cập nhật. Sau đó:
  - đặt TRUSTED_PROXIES trong .env là địa chỉ của proxy (10.0.0.2): mặc định, địa chỉ
    nội bộ nào cũng đặt được X-Forwarded-For, nên mọi máy trong mạng đó cũng vậy;
  - chỉ cho proxy vào cổng đó. ufw không chặn được các cổng do Docker mở: hãy dùng
    tường lửa của nhà cung cấp máy chủ, hoặc chuỗi DOCKER-USER, lọc theo địa chỉ đích
    ban đầu (Docker đổi địa chỉ này trước khi gói tin tới chuỗi đó):
      iptables -I DOCKER-USER -p tcp -m conntrack --ctorigdst 10.0.0.5 \\
        --ctorigdstport 3000 ! -s 10.0.0.2 -j DROP
  - mã hóa đường truyền giữa proxy và blog (như bằng WireGuard), trừ khi mạng đó chỉ
    mình bạn dùng: mật khẩu và cookie đăng nhập đi qua đó bằng HTTP không mã hóa.
";

/// Sample Caddy config for the proxy requirements. Caddy redirects HTTP to HTTPS itself.
pub const SAMPLE_CADDY: &str = "# single: the one host name; split: blog, admin and HTML pages hosts.\n\
blog.example.com, admin.example.com, pages.example.com {\n\
\theader Strict-Transport-Security \"max-age=31536000\"\n\
\trequest_body {\n\
\t\tmax_size 110MB\n\
\t}\n\
\treverse_proxy 127.0.0.1:3000\n\
}\n";

/// Sample Nginx config for the proxy requirements.
pub const SAMPLE_NGINX: &str = "# single: the one host name; split: blog, admin and HTML pages hosts.\n\
server {\n\
\tlisten 80;\n\
\tserver_name blog.example.com admin.example.com pages.example.com;\n\
\treturn 301 https://$host$request_uri;\n\
}\n\
server {\n\
\tserver_name blog.example.com admin.example.com pages.example.com;\n\
\t# listen 443 ssl; ssl_certificate ...; (your TLS setup)\n\
\tadd_header Strict-Transport-Security \"max-age=31536000\" always;\n\
\tclient_max_body_size 110m;\n\
\tproxy_request_buffering off;\n\
\tproxy_read_timeout 300s;\n\
\tproxy_send_timeout 300s;\n\
\tlocation / {\n\
\t\tproxy_pass http://127.0.0.1:3000;\n\
\t\tproxy_set_header Host $host;\n\
\t\tproxy_set_header X-Forwarded-For $remote_addr;\n\
\t}\n\
}\n";

/// The Caddyfile of `mode` of the newest release known when fpostctl was built.
pub fn embedded_caddyfile(mode: DeployMode) -> &'static str {
    match mode {
        DeployMode::Split => include_str!("../deploy/Caddyfile.split"),
        DeployMode::Single => include_str!("../deploy/Caddyfile.single"),
    }
}

/// Ends each line of the app's `ports` that fpostctl adds for `publish`.
const PUBLISH_MARK: &str = "# fpostctl publish";
/// The app's own entry in the no-proxy Compose file; the published addresses follow it.
const LOOPBACK_PORT: &str = "- \"127.0.0.1:3000:3000\"";

/// Whether an address is one a proxy on a private network reaches: loopback, RFC 1918,
/// shared (100.64.0.0/10, Tailscale and carrier NAT) or IPv6 unique local (fc00::/7).
pub fn is_private_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback() || v4.is_private() || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// `IP:PORT` for `publish`, normalised: IPv6 in brackets, never every address (`0.0.0.0`,
/// `::`), never `127.0.0.1:3000`, which is always there, and a private address only.
pub fn valid_publish(s: &str) -> std::result::Result<String, String> {
    valid_publish_with(s, false)
}

/// [`valid_publish`], which takes a public address too when `allow_public`.
pub fn valid_publish_with(s: &str, allow_public: bool) -> std::result::Result<String, String> {
    let how = || {
        t!(
            en: "write IP:PORT, such as 10.0.0.5:3000",
            vi: "viết theo dạng IP:PORT, như 10.0.0.5:3000"
        )
    };
    let s = s.trim();
    let (ip, port) = if let Some(rest) = s.strip_prefix('[') {
        let (ip, port) = rest.split_once("]:").ok_or_else(how)?;
        (ip, port)
    } else {
        let (ip, port) = s.rsplit_once(':').ok_or_else(how)?;
        if ip.contains(':') {
            return Err(t!(
                en: "write an IPv6 address in brackets, such as [fd00::5]:3000",
                vi: "địa chỉ IPv6 phải để trong ngoặc vuông, như [fd00::5]:3000"
            ));
        }
        (ip, port)
    };
    let port: u16 = port.parse().ok().filter(|p| *p > 0).ok_or_else(|| {
        t!(
            en: "{port} is not a port (1 to 65535)",
            vi: "{port} không phải số cổng (1 đến 65535)"
        )
    })?;
    let addr: IpAddr = ip.parse().map_err(|_| {
        let how = how();
        t!(
            en: "{ip} is not an IP address; {how}",
            vi: "{ip} không phải địa chỉ IP; {how}"
        )
    })?;
    if addr.is_unspecified() {
        return Err(t!(
            en: "{ip} publishes the app on every address, the public one included: give one address",
            vi: "{ip} mở blog trên mọi địa chỉ của máy, kể cả địa chỉ công khai: hãy ghi rõ một địa chỉ"
        ));
    }
    if addr.is_loopback() && port == 3000 {
        return Err(t!(
            en: "127.0.0.1:3000 is always published",
            vi: "127.0.0.1:3000 luôn được mở sẵn, không cần thêm"
        ));
    }
    if !allow_public && !is_private_address(addr) {
        return Err(t!(
            en: "{ip} is not a private address: the app would answer in plain HTTP to everyone who \
                 reaches it. Give the private address your proxy reaches (10.x, 172.16-31.x, \
                 192.168.x, 100.64-127.x, fd00::/8), or pass --allow-public to \
                 `{config_publish}` if a firewall keeps that address closed",
            vi: "{ip} không phải địa chỉ nội bộ: ai gọi tới địa chỉ này cũng vào được blog bằng HTTP \
                 không mã hóa. Hãy dùng địa chỉ nội bộ mà proxy của bạn gọi được (10.x, 172.16-31.x, \
                 192.168.x, 100.64-127.x, fd00::/8), hoặc thêm --allow-public vào \
                 `{config_publish}` nếu đã có tường lửa chặn địa chỉ đó",
            config_publish = shown::command("config publish")
        ));
    }
    Ok(match addr {
        IpAddr::V4(_) => format!("{addr}:{port}"),
        IpAddr::V6(_) => format!("[{addr}]:{port}"),
    })
}

/// A list of `IP:PORT`, separated by commas or spaces; empty for none. Duplicates go.
pub fn valid_publish_list(s: &str) -> std::result::Result<Vec<String>, String> {
    valid_publish_list_with(s, false)
}

/// [`valid_publish_list`], which takes public addresses too when `allow_public`.
pub fn valid_publish_list_with(
    s: &str,
    allow_public: bool,
) -> std::result::Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for item in s.split([',', ' ']).filter(|i| !i.trim().is_empty()) {
        let p =
            valid_publish_with(item, allow_public).map_err(|e| format!("{}: {e}", item.trim()))?;
        if !out.contains(&p) {
            out.push(p);
        }
    }
    Ok(out)
}

/// The no-proxy Compose file with the app also published on `publish`, in place of the
/// lines an earlier call added. Each line is the address and the app's port 3000.
pub fn with_published(compose: &str, publish: &[String]) -> Result<String> {
    let mut out = String::with_capacity(compose.len());
    let mut found = false;
    for line in compose.split_inclusive('\n') {
        if line.trim_end().ends_with(PUBLISH_MARK) {
            continue;
        }
        out.push_str(line);
        if line.trim() == LOOPBACK_PORT {
            found = true;
            let indent = &line[..line.len() - line.trim_start().len()];
            for p in publish {
                out.push_str(&format!("{indent}- \"{p}:3000\"  {PUBLISH_MARK}\n"));
            }
        }
    }
    if !found && !publish.is_empty() {
        return Err(CtlError::Failed(t!(
            en: "docker-compose.yml has no `{LOOPBACK_PORT}` line under the app's ports, so the \
                 addresses to publish ({}) cannot be added",
            vi: "docker-compose.yml không có dòng `{LOOPBACK_PORT}` trong phần ports của app, nên \
                 không thêm được các địa chỉ cần mở ({})",
            publish.join(", ")
        )));
    }
    Ok(out)
}

/// The addresses an earlier [`with_published`] added to `compose`, in order.
pub fn published_in(compose: &str) -> Vec<String> {
    compose
        .lines()
        .filter(|l| l.trim_end().ends_with(PUBLISH_MARK))
        .filter_map(|l| {
            let v = l.trim_start().strip_prefix("- \"")?;
            let v = v.split('"').next()?;
            v.strip_suffix(":3000").map(str::to_string)
        })
        .collect()
}

/// The shared Docker network an earlier [`with_network`] wrote into `compose`.
pub fn network_in(compose: &str) -> Option<String> {
    let at = compose.find(&format!("\n{NETWORK_MARK}: "))?;
    compose[at..]
        .lines()
        .find_map(|l| l.trim().strip_prefix("name: "))
        .map(|n| n.trim().to_string())
}

/// The line that starts the block [`with_network`] writes at the end of the Compose file.
const NETWORK_MARK: &str = "# fpostctl network";

/// One entry of `TRUSTED_PROXIES`: an IP address or a CIDR range (`10.0.0.2`, `10.0.0.0/24`,
/// `fd00:1::/64`).
pub fn valid_trusted_proxy(s: &str) -> std::result::Result<(), String> {
    let bad = || {
        t!(
            en: "{s} is not an IP address or a range like 10.0.0.0/24",
            vi: "{s} không phải địa chỉ IP hay dải IP như 10.0.0.0/24"
        )
    };
    let (ip, bits) = match s.split_once('/') {
        Some((ip, bits)) => (ip, Some(bits)),
        None => (s, None),
    };
    let ip: IpAddr = ip.parse().map_err(|_| bad())?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    match bits.map(str::parse::<u8>) {
        None => Ok(()),
        Some(Ok(b)) if b <= max => Ok(()),
        Some(_) => Err(bad()),
    }
}

/// `TRUSTED_PROXIES` entries, separated by commas or spaces; at least one. Duplicates go.
/// Whether a publish address (`IP:PORT` or `[IPv6]:PORT`) is on loopback.
fn is_loopback_publish(p: &str) -> bool {
    let host = match p.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => p.rsplit_once(':').map_or(p, |(h, _)| h),
    };
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

pub fn valid_trusted_list(s: &str) -> std::result::Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for item in s.split([',', ' ']).map(str::trim).filter(|i| !i.is_empty()) {
        valid_trusted_proxy(item)?;
        if !out.iter().any(|o| o == item) {
            out.push(item.to_string());
        }
    }
    if out.is_empty() {
        return Err(t!(
            en: "give the proxy's address, such as 10.0.0.2",
            vi: "nhập địa chỉ của proxy, như 10.0.0.2"
        ));
    }
    Ok(out)
}

/// Whether the address of `entry` (an IP, or a range's first address) lies in `subnet`
/// (CIDR). False when either does not parse or the families differ.
pub fn in_subnet(entry: &str, subnet: &str) -> bool {
    use std::net::IpAddr;
    let bits = |ip: IpAddr| match ip {
        IpAddr::V4(a) => (u128::from(u32::from(a)) << 96, 32u32, true),
        IpAddr::V6(a) => (u128::from(a), 128u32, false),
    };
    let addr = entry.split('/').next().unwrap_or("");
    let Some((net, len)) = subnet.split_once('/') else {
        return false;
    };
    let (Ok(addr), Ok(net), Ok(len)) = (
        addr.parse::<IpAddr>(),
        net.parse::<IpAddr>(),
        len.parse::<u32>(),
    ) else {
        return false;
    };
    let ((a, width, v4), (n, _, nv4)) = (bits(addr), bits(net));
    if v4 != nv4 || len > width {
        return false;
    }
    // An IPv4 address sits in the top 32 bits, so one prefix mask serves both families.
    let mask = if len == 0 {
        0
    } else {
        u128::MAX << (128 - len)
    };
    a & mask == n & mask
}

/// A Docker network name: a letter or digit, then letters, digits, `_`, `.` and `-`.
pub fn valid_network_name(s: &str) -> std::result::Result<(), String> {
    let mut chars = s.chars();
    let ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && s.len() <= 64;
    if ok {
        Ok(())
    } else {
        Err(t!(
            en: "use letters, digits, '_', '.' and '-', starting with a letter or digit",
            vi: "chỉ dùng chữ cái không dấu, chữ số, '_', '.' và '-', bắt đầu bằng chữ cái hoặc chữ số"
        ))
    }
}

/// An IPv4 or IPv6 subnet in CIDR form (`172.30.0.0/24`, `fd00:30::/64`), or empty.
pub fn valid_subnet(s: &str) -> std::result::Result<(), String> {
    if s.is_empty() {
        return Ok(());
    }
    let bad = || {
        t!(
            en: "enter a subnet like 172.30.0.0/24, or leave it empty",
            vi: "nhập một subnet như 172.30.0.0/24, hoặc để trống"
        )
    };
    let (ip, bits) = s.split_once('/').ok_or_else(bad)?;
    let ip: std::net::IpAddr = ip.parse().map_err(|_| bad())?;
    let bits: u8 = bits.parse().map_err(|_| bad())?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    if bits == 0 || bits > max {
        return Err(bad());
    }
    Ok(())
}

/// The Compose project name Docker gives the deployment folder (its own network is
/// `<project>_default`).
pub fn compose_project(dir: &Path) -> String {
    let p: String = std::path::absolute(dir)
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .collect();
    if p.is_empty() {
        "featherpost".into()
    } else {
        p
    }
}

/// The app's own name on a shared Docker network: `<project>-app`. Every deployment's app
/// service is called `featherpost`, so on a network two of them share, only this name tells
/// them apart.
pub fn app_alias(project: &str) -> String {
    format!("{project}-app")
}

/// How a proxy container on the deployment's shared Docker network reaches the app.
pub fn network_app(project: &str) -> String {
    format!("{}:3000", app_alias(project))
}

/// The Compose network name fpostctl gives the external network inside the file.
const NETWORK_KEY: &str = "fpostctl-shared";

/// The Compose file with `service` also on the external Docker network `network`, besides
/// the project's own network (`None`: only its own). With Caddy the service is `caddy`, so
/// the app itself stays off the shared network; without, it is the app, for a proxy
/// container on that network, which reaches it as [`app_alias`] of `project`. An earlier
/// change of ours is replaced.
pub fn with_network(
    compose: &str,
    network: Option<&str>,
    service: &str,
    project: &str,
) -> Result<String> {
    // Our block at the end starts with the mark on a line of its own.
    let head = match compose.find(&format!("\n{NETWORK_MARK}: ")) {
        Some(at) => compose[..at].trim_end().to_string() + "\n",
        None => compose.to_string(),
    };
    let clean: String = head
        .split_inclusive('\n')
        .filter(|l| !l.trim_end().contains(NETWORK_MARK))
        .collect();
    let Some(name) = network else {
        return Ok(clean);
    };
    valid_network_name(name)
        .map_err(|e| CtlError::Usage(t!(en: "network {name}: {e}", vi: "network {name}: {e}")))?;
    if clean
        .lines()
        .any(|l| l.trim_start().starts_with("networks:"))
    {
        return Err(CtlError::Failed(t!(
            en: "docker-compose.yml already has its own `networks:`, so the network {name} cannot be \
                 added: edit the file by hand",
            vi: "docker-compose.yml đã có phần `networks:` riêng, nên không thêm được network {name}: \
                 hãy tự sửa tệp này"
        )));
    }
    let key = format!("  {service}:");
    let mut out = String::with_capacity(clean.len() + 200);
    let mut found = false;
    for line in clean.split_inclusive('\n') {
        out.push_str(line);
        if line.trim_end() == key {
            found = true;
            if service == crate::docker::APP {
                let alias = app_alias(project);
                out.push_str(&format!(
                    "    networks:  {NETWORK_MARK}\n      default:  {NETWORK_MARK}\n      \
                     {NETWORK_KEY}:  {NETWORK_MARK}\n        aliases: [{alias}]  {NETWORK_MARK}\n"
                ));
            } else {
                out.push_str(&format!(
                    "    networks: [default, {NETWORK_KEY}]  {NETWORK_MARK}\n"
                ));
            }
        }
    }
    if !found {
        return Err(CtlError::Failed(t!(
            en: "docker-compose.yml has no `{service}` service, so it cannot join the network {name}",
            vi: "docker-compose.yml không có service `{service}`, nên không vào được network {name}"
        )));
    }
    out.push_str(&format!(
        "\n{NETWORK_MARK}: {service} also joins this Docker network (written by fpostctl from \
         fpostctl.toml;\n# Compose does not create or remove it).\nnetworks:\n  {NETWORK_KEY}:\n    \
         name: {name}\n    external: true\n"
    ));
    Ok(out)
}

/// The files a version needs for a proxy and a mode, fetched at `tag`. Without Caddy, the
/// Compose file also publishes the app on `publish`; with `network`, the containers join it.
pub fn plan(
    r: &dyn Runner,
    tag: &str,
    proxy: Proxy,
    mode: DeployMode,
    publish: &[String],
    network: Option<&str>,
    project: &str,
) -> Result<FilePlan> {
    let mut files = Vec::new();
    match proxy {
        Proxy::Caddy => {
            let caddyfile = match mode {
                DeployMode::Split => "Caddyfile.split",
                DeployMode::Single => "Caddyfile.single",
            };
            files.push(PlannedFile {
                path: "docker-compose.yml".into(),
                content: with_network(
                    &release::file_at(r, tag, "deploy/docker-compose.yml")?,
                    network,
                    "caddy",
                    project,
                )?,
                kind: FileKind::Replace,
            });
            files.push(PlannedFile {
                path: caddyfile.into(),
                content: release::file_at(r, tag, &format!("deploy/{caddyfile}"))?,
                kind: FileKind::Replace,
            });
            files.push(PlannedFile {
                path: "caddy.d/custom.caddy".into(),
                content: CUSTOM_CADDY.to_string(),
                kind: FileKind::CreateIfMissing,
            });
        }
        Proxy::None => files.push(PlannedFile {
            path: "docker-compose.yml".into(),
            content: with_network(
                &with_published(
                    &release::file_at(r, tag, "deploy/docker-compose.no-proxy.yml")?,
                    publish,
                )?,
                network,
                crate::docker::APP,
                project,
            )?,
            kind: FileKind::Replace,
        }),
    }
    Ok(FilePlan { files })
}

/// Whether a Caddyfile already reads the owner's `caddy.d` folder.
pub fn has_custom_import(caddyfile: &str) -> bool {
    caddyfile.lines().any(|l| {
        let t = l.trim();
        !t.starts_with('#') && t.starts_with("import /etc/caddy/custom/")
    })
}

/// Hide the value of a `KEY=value` line (secrets and URL passwords).
fn mask_line(line: &str) -> String {
    let Some((key, value)) = line.split_once('=') else {
        return line.to_string();
    };
    // A value that is commented out is a secret all the same.
    let k = key.trim_start_matches(|c: char| c == '#' || c.is_whitespace());
    let k = k.trim_start_matches("export ").trim();
    if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return line.to_string();
    }
    let v = value.trim().trim_matches(['"', '\'']);
    let shown = if crate::envfile::EnvFile::is_secret(k) {
        if v.is_empty() {
            ""
        } else {
            "\u{2022}\u{2022}\u{2022}\u{2022}"
        }
        .to_string()
    } else {
        mask_value(k, v)
    };
    format!("{key}={shown}")
}

fn mask_text(text: &str) -> String {
    let mut out: Vec<String> = text.lines().map(mask_line).collect();
    if text.ends_with('\n') {
        out.push(String::new());
    }
    out.join("\n")
}

/// A unified diff (3 lines of context). For `.env` files, secret values are hidden.
pub fn diff(path: &str, old: &str, new: &str) -> String {
    let is_env = path
        .rsplit('/')
        .next()
        .is_some_and(|f| f.starts_with(".env"));
    let (old, new) = if is_env {
        (mask_text(old), mask_text(new))
    } else {
        (old.to_string(), new.to_string())
    };
    TextDiff::from_lines(&old, &new)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string()
}

/// The local address every no-proxy deployment publishes the app on.
const LOCAL_APP: &str = "127.0.0.1:3000";

/// The address of the app a proxy most likely reaches: on `network` the app's name there,
/// else the first of `publish`, else `127.0.0.1:3000`.
pub fn proxy_target(publish: &[String], network: Option<&str>, project: &str) -> String {
    match (network, publish.first()) {
        (Some(_), _) => network_app(project),
        (None, Some(p)) => p.clone(),
        (None, None) => LOCAL_APP.to_string(),
    }
}

/// The comment at the top of a Compose file, without its `#`.
fn leading_comment(compose: &str) -> String {
    let mut out = String::new();
    for line in compose.lines() {
        let Some(rest) = line.strip_prefix('#') else {
            break;
        };
        out.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        out.push('\n');
    }
    out
}

/// What the file says a proxy that sends the blog to `target` must do, in the current
/// language. Vietnamese exists for the
/// file built into fpostctl; another release's own words stay English, with a line about it.
fn requirements(compose_no_proxy: &str, target: &str) -> String {
    let english = leading_comment(compose_no_proxy);
    if i18n::lang() == Lang::Vi && english == leading_comment(EMBEDDED_NO_PROXY) {
        return REQUIREMENTS_VI.replace("{target}", target);
    }
    let mut out = t!(
        en: "",
        vi: "(Phần yêu cầu dưới đây chỉ có tiếng Anh ở phiên bản này.)\n\n"
    );
    for line in english.lines() {
        // The file itself names the local address.
        if line.contains("forward PUBLIC_HOST") {
            out.push_str(&line.replace(LOCAL_APP, target));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// A sample config for a proxy that reaches the app at `target`, its comments in the current
/// language.
fn sample(config: &str, target: &str) -> String {
    config
        .replace(LOCAL_APP, target)
        .replace(
            "# single: the one host name; split: blog, admin and HTML pages hosts.",
            &t!(
                en: "# single: the one host name; split: blog, admin and HTML pages hosts.",
                vi: "# single: tên miền duy nhất; split: tên miền của blog, trang admin và trang HTML."
            ),
        )
        .replace(
            "(your TLS setup)",
            &t!(en: "(your TLS setup)", vi: "(phần TLS của bạn)"),
        )
}

/// What the proxy must do, then a Caddy and an Nginx example. The examples use the address a
/// proxy most likely reaches: on `network`, the app's name there (a proxy container on that
/// network); else the first of `publish` (a proxy on another server); else `127.0.0.1:3000`.
/// When there is more than one way, a line lists them.
pub fn proxy_requirements(
    compose_no_proxy: &str,
    publish: &[String],
    network: Option<&str>,
    project: &str,
) -> String {
    let on_network = network_app(project);
    let target = proxy_target(publish, network, project);
    let target = target.as_str();
    let mut out = requirements(compose_no_proxy, target).replace(
        "`fpostctl config publish ",
        &format!("`{} ", shown::command("config publish")),
    );
    let (here, other): (Vec<&String>, Vec<&String>) =
        publish.iter().partition(|p| is_loopback_publish(p));
    let mut local = vec![LOCAL_APP.to_string()];
    local.extend(here.into_iter().cloned());
    let and = t!(en: " and ", vi: " và ");
    let mut ways = vec![t!(
        en: "{} from this server",
        vi: "{} từ máy chủ này",
        local.join(&and)
    )];
    if !other.is_empty() {
        let other: Vec<&str> = other.iter().map(|p| p.as_str()).collect();
        ways.push(t!(
            en: "{} from other servers",
            vi: "{} từ máy chủ khác",
            other.join(&and)
        ));
    }
    if let Some(n) = network {
        ways.push(t!(
            en: "{on_network} from a container on the Docker network {n}",
            vi: "{on_network} từ container trên Docker network {n}"
        ));
    }
    if !publish.is_empty() || network.is_some() {
        out.push_str(&t!(
            en: "\nThis deployment's app answers on {}. The examples use {target}: put the address \
                 your proxy reaches in its configuration.\n",
            vi: "\nBlog này trả lời tại {}. Các ví dụ dùng {target}: trong cấu hình của proxy, hãy \
                 ghi địa chỉ mà proxy gọi được.\n",
            ways.join(", ")
        ));
    }
    out.push_str(&t!(en: "\nCaddy example:\n\n", vi: "\nVí dụ cho Caddy:\n\n"));
    out.push_str(&sample(SAMPLE_CADDY, target));
    out.push_str(&t!(en: "\nNginx example:\n\n", vi: "\nVí dụ cho Nginx:\n\n"));
    out.push_str(&sample(SAMPLE_NGINX, target));
    out
}

/// Write the plan under `dir`. Returns the paths written (relative to `dir`).
pub fn apply(dir: &Path, plan: &FilePlan) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    for f in &plan.files {
        let target = dir.join(&f.path);
        if f.kind == FileKind::CreateIfMissing && target.exists() {
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, &f.content)?;
        written.push(f.path.clone());
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::HttpResp;
    use crate::runner::fake::FakeRunner;

    const SPLIT: &str = include_str!("../deploy/Caddyfile.split");
    const SINGLE: &str = include_str!("../deploy/Caddyfile.single");
    const COMPOSE: &str = include_str!("../deploy/docker-compose.yml");
    const NO_PROXY: &str = include_str!("../deploy/docker-compose.no-proxy.yml");
    const ENV_EXAMPLE: &str = include_str!("../deploy/.env.example");

    fn ok(body: &str) -> std::result::Result<HttpResp, String> {
        Ok(HttpResp {
            status: 200,
            body: body.to_string(),
            millis: 1,
        })
    }

    fn raw(path: &str) -> String {
        format!("https://raw.githubusercontent.com/featherpost/featherpost/v0.4.1/deploy/{path}")
    }

    fn runner() -> FakeRunner {
        let r = FakeRunner::new();
        r.on_http(&raw("docker-compose.yml"), ok("compose"));
        r.on_http(&raw("docker-compose.no-proxy.yml"), ok("noproxy"));
        r.on_http(&raw("Caddyfile.split"), ok("split"));
        r.on_http(&raw("Caddyfile.single"), ok("single"));
        r
    }

    fn site_blocks(c: &str) -> usize {
        c.lines()
            .filter(|l| l.starts_with("{$") && l.trim_end().ends_with("} {"))
            .count()
    }

    #[test]
    fn repo_caddyfiles_import_custom_folder() {
        for (name, text, blocks) in [("split", SPLIT, 4), ("single", SINGLE, 2)] {
            assert_eq!(site_blocks(text), blocks, "{name} blocks");
            assert_eq!(
                text.matches(CUSTOM_IMPORT).count(),
                blocks,
                "{name} imports"
            );
            assert!(has_custom_import(text), "{name}");
        }
        // The import is the first line inside every site block.
        for text in [SPLIT, SINGLE] {
            let lines: Vec<&str> = text.lines().collect();
            for (i, l) in lines.iter().enumerate() {
                if l.starts_with("{$") && l.ends_with("} {") {
                    assert_eq!(lines[i + 1], format!("\t{CUSTOM_IMPORT}"));
                }
            }
        }
    }

    #[test]
    fn repo_compose_mounts_caddy_d() {
        assert!(COMPOSE.contains("./caddy.d:/etc/caddy/custom:ro"));
    }

    #[test]
    fn repo_compose_image_is_overridable() {
        let want = "image: ${FEATHERPOST_IMAGE:-ghcr.io/featherpost/featherpost}:${FEATHERPOST_VERSION:-0.4}";
        assert!(COMPOSE.contains(want));
        assert!(NO_PROXY.contains(want));
        assert!(ENV_EXAMPLE.contains("# FEATHERPOST_IMAGE="));
    }

    #[test]
    fn plan_caddy_split_has_three_files() {
        let p = plan(
            &runner(),
            "v0.4.1",
            Proxy::Caddy,
            DeployMode::Split,
            &[],
            None,
            "blog",
        )
        .unwrap();
        let got: Vec<(String, FileKind)> = p
            .files
            .iter()
            .map(|f| (f.path.to_string_lossy().into_owned(), f.kind))
            .collect();
        assert_eq!(
            got,
            [
                ("docker-compose.yml".to_string(), FileKind::Replace),
                ("Caddyfile.split".to_string(), FileKind::Replace),
                (
                    "caddy.d/custom.caddy".to_string(),
                    FileKind::CreateIfMissing
                ),
            ]
        );
        assert_eq!(p.files[0].content, "compose");
        assert_eq!(p.files[1].content, "split");
        assert!(p.files[2].content.starts_with('#'));
        let single = plan(
            &runner(),
            "v0.4.1",
            Proxy::Caddy,
            DeployMode::Single,
            &[],
            None,
            "blog",
        )
        .unwrap();
        assert_eq!(single.files[1].path, PathBuf::from("Caddyfile.single"));
    }

    #[test]
    fn plan_none_writes_no_proxy_as_docker_compose_yml() {
        let p = plan(
            &runner(),
            "v0.4.1",
            Proxy::None,
            DeployMode::Split,
            &[],
            None,
            "blog",
        )
        .unwrap();
        assert_eq!(p.files.len(), 1);
        assert_eq!(p.files[0].path, PathBuf::from("docker-compose.yml"));
        assert_eq!(p.files[0].content, "noproxy");
        assert_eq!(p.files[0].kind, FileKind::Replace);
    }

    #[test]
    fn apply_never_overwrites_custom_caddy() {
        let tmp = tempfile::tempdir().unwrap();
        let p = plan(
            &runner(),
            "v0.4.1",
            Proxy::Caddy,
            DeployMode::Split,
            &[],
            None,
            "blog",
        )
        .unwrap();
        let first = apply(tmp.path(), &p).unwrap();
        assert_eq!(first.len(), 3);
        let custom = tmp.path().join("caddy.d/custom.caddy");
        std::fs::write(&custom, "header X-Mine 1\n").unwrap();
        std::fs::write(tmp.path().join("docker-compose.yml"), "old").unwrap();
        let second = apply(tmp.path(), &p).unwrap();
        assert_eq!(second.len(), 2);
        assert_eq!(
            std::fs::read_to_string(&custom).unwrap(),
            "header X-Mine 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("docker-compose.yml")).unwrap(),
            "compose"
        );
    }

    #[test]
    fn diff_masks_secrets() {
        let old = "A=1\nSESSION_SECRET=oldsecretvalue\nSMTP_URL=smtp://u:hunter2@h:587\nB=2\n";
        let new = "A=1\nSESSION_SECRET=newsecretvalue\nSMTP_URL=smtp://u:hunter2@h:587\nB=3\n";
        let d = diff(".env", old, new);
        assert!(!d.contains("secretvalue"), "{d}");
        assert!(!d.contains("hunter2"), "{d}");
        assert!(
            d.contains("SESSION_SECRET=\u{2022}\u{2022}\u{2022}\u{2022}"),
            "{d}"
        );
        assert!(d.contains("-B=2") && d.contains("+B=3"), "{d}");
        assert!(d.starts_with("--- a/.env\n+++ b/.env\n"), "{d}");
    }

    #[test]
    fn diff_of_other_files_is_verbatim() {
        let d = diff("docker-compose.yml", "a\nb\n", "a\nc\n");
        assert!(d.contains("-b\n") && d.contains("+c\n"), "{d}");
    }

    #[test]
    fn has_custom_import_ignores_comments() {
        assert!(!has_custom_import("# import /etc/caddy/custom/*.caddy\n"));
        assert!(!has_custom_import("{$PUBLIC_HOST} {\n}\n"));
    }

    #[test]
    fn proxy_requirements_group_the_addresses() {
        let list = vec![
            "127.0.0.1:3001".to_string(),
            "10.0.0.5:3000".to_string(),
            "[::1]:3002".to_string(),
        ];
        let t = proxy_requirements(NO_PROXY, &list, Some("proxy"), "blog");
        assert!(
            t.contains(
                "answers on 127.0.0.1:3000 and 127.0.0.1:3001 and [::1]:3002 from this server, \
                 10.0.0.5:3000 from other servers, blog-app:3000 from a container on the \
                 Docker network proxy."
            ),
            "{t}"
        );
        let t = proxy_requirements(NO_PROXY, &[], Some("proxy"), "blog");
        assert!(
            t.contains("answers on 127.0.0.1:3000 from this server, blog-app:3000 from"),
            "{t}"
        );
    }

    #[test]
    fn proxy_requirements_mentions_110_mb() {
        let t = proxy_requirements(NO_PROXY, &[], None, "blog");
        assert!(t.contains("110 MB"), "{t}");
        assert!(t.starts_with("Featherpost only"), "{t}");
        assert!(!t.contains("services:"));
        assert!(t.contains("reverse_proxy") && t.contains("proxy_pass"));
    }

    #[test]
    fn proxy_requirements_use_the_published_address() {
        let local = proxy_requirements(NO_PROXY, &[], None, "blog");
        assert!(local.contains("reverse_proxy 127.0.0.1:3000"), "{local}");
        assert!(
            local.contains("proxy_pass http://127.0.0.1:3000;"),
            "{local}"
        );
        assert!(!local.contains("This deployment's app answers"), "{local}");

        let list = vec!["10.0.0.5:3000".to_string(), "[fd00::5]:3000".to_string()];
        let t = proxy_requirements(NO_PROXY, &list, None, "blog");
        assert!(t.contains("reverse_proxy 10.0.0.5:3000"), "{t}");
        assert!(t.contains("proxy_pass http://10.0.0.5:3000;"), "{t}");
        assert!(t.contains("ADMIN_HOST to 10.0.0.5:3000"), "{t}");
        assert!(
            t.contains(
                "answers on 127.0.0.1:3000 from this server, 10.0.0.5:3000 and \
                 [fd00::5]:3000 from other servers. The examples use 10.0.0.5:3000"
            ),
            "{t}"
        );
        // The file's own explanation of the default stays as it is.
        assert!(
            t.contains("The app is published on 127.0.0.1:3000 only"),
            "{t}"
        );
    }

    #[test]
    fn proxy_requirements_on_a_network_use_the_app_name() {
        let t = proxy_requirements(NO_PROXY, &[], Some("proxy"), "blog");
        assert!(t.contains("reverse_proxy blog-app:3000"), "{t}");
        assert!(t.contains("proxy_pass http://blog-app:3000;"), "{t}");
        assert!(
            t.contains("blog-app:3000 from a container on the Docker network proxy"),
            "{t}"
        );
    }

    #[test]
    fn in_subnet_reads_ips_and_ranges() {
        assert!(in_subnet("172.31.250.50", "172.31.250.0/24"));
        assert!(in_subnet("172.31.250.0/28", "172.31.250.0/24"));
        assert!(!in_subnet("10.0.0.2", "172.31.250.0/24"));
        assert!(in_subnet("10.9.9.9", "0.0.0.0/0"));
        assert!(in_subnet("fd00:30::5", "fd00:30::/64"));
        assert!(!in_subnet("fd00:30::5", "172.31.250.0/24"));
        assert!(!in_subnet("proxy.lan", "172.31.250.0/24"));
        assert!(!in_subnet("172.31.250.50", "172.31.250.0/40"));
    }

    #[test]
    fn published_and_network_are_read_back() {
        let list = vec!["10.0.0.5:3000".to_string(), "[fd00::5]:3001".to_string()];
        let c = with_published(NO_PROXY, &list).unwrap();
        let c = with_network(&c, Some("proxy"), "featherpost", "blog").unwrap();
        assert_eq!(published_in(&c), list);
        assert_eq!(network_in(&c).as_deref(), Some("proxy"));
        assert!(c.contains("aliases: [blog-app]"), "{c}");
        assert!(published_in(NO_PROXY).is_empty() && network_in(NO_PROXY).is_none());
    }

    #[test]
    fn with_network_adds_replaces_and_removes_its_block() {
        let one = with_network(NO_PROXY, Some("proxy"), "featherpost", "blog").unwrap();
        assert!(
            one.contains(
                "  featherpost:\n    networks:  # fpostctl network\n      default:  # fpostctl \
                 network\n      fpostctl-shared:  # fpostctl network\n        aliases: [blog-app]  \
                 # fpostctl network\n"
            ),
            "{one}"
        );
        assert!(
            one.ends_with("networks:\n  fpostctl-shared:\n    name: proxy\n    external: true\n"),
            "{one}"
        );
        let two = with_network(&one, Some("rest-net"), "featherpost", "blog").unwrap();
        assert_eq!(two.matches("aliases:").count(), 1, "{two}");
        assert!(two.contains("name: rest-net") && !two.contains("name: proxy"));
        assert_eq!(
            with_network(&two, None, "featherpost", "blog").unwrap(),
            NO_PROXY
        );
        assert_eq!(
            with_network(NO_PROXY, None, "featherpost", "blog").unwrap(),
            NO_PROXY
        );
        let theirs = format!("{NO_PROXY}networks:\n  web: {{}}\n");
        assert!(with_network(&theirs, Some("proxy"), "featherpost", "blog").is_err());
        assert!(with_network(NO_PROXY, Some("bad name"), "featherpost", "blog").is_err());
        assert!(with_network(NO_PROXY, Some("proxy"), "caddy", "blog").is_err());
    }

    #[test]
    fn with_caddy_only_caddy_joins_the_network() {
        let compose = include_str!("../deploy/docker-compose.yml");
        let out = with_network(compose, Some("proxy"), "caddy", "blog").unwrap();
        assert!(
            out.contains(
                "  caddy:\n    networks: [default, fpostctl-shared]  # fpostctl network\n"
            ),
            "{out}"
        );
        assert!(!out.contains("  featherpost:\n    networks:"), "{out}");
        assert_eq!(with_network(&out, None, "caddy", "blog").unwrap(), compose);
    }

    #[test]
    fn publish_takes_private_addresses_only_unless_allowed() {
        for ok in [
            "10.0.0.5:3000",
            "172.20.0.5:3000",
            "192.168.1.5:3000",
            "100.100.1.1:3000",
            "[fd00::5]:3000",
        ] {
            assert!(valid_publish(ok).is_ok(), "{ok}");
        }
        for public in ["203.0.113.5:3000", "100.128.0.1:3000", "[2001:db8::5]:3000"] {
            let err = valid_publish(public).unwrap_err();
            assert!(
                err.contains("not a private address") && err.contains("--allow-public"),
                "{err}"
            );
            assert!(valid_publish_with(public, true).is_ok(), "{public}");
        }
    }

    #[test]
    fn trusted_proxies_are_checked() {
        assert_eq!(
            valid_trusted_list("10.0.0.2, 10.0.0.0/24 10.0.0.2").unwrap(),
            ["10.0.0.2", "10.0.0.0/24"]
        );
        assert!(valid_trusted_list("fd00:1::/64").is_ok());
        for bad in ["", "proxy.lan", "10.0.0.0/33", "10.0.0.300"] {
            assert!(valid_trusted_list(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn network_names_and_subnets_are_checked() {
        for good in ["proxy", "rest-net", "a.b_c-1", "1net"] {
            assert!(valid_network_name(good).is_ok(), "{good}");
        }
        for bad in ["", "-net", "my net", "net/x", "ñet"] {
            assert!(valid_network_name(bad).is_err(), "{bad}");
        }
        for good in ["", "172.30.0.0/24", "10.10.0.0/16", "fd00:30::/64"] {
            assert!(valid_subnet(good).is_ok(), "{good}");
        }
        for bad in [
            "172.30.0.0",
            "172.30.0.0/33",
            "10.0.0.0/0",
            "x/24",
            "fd00::/129",
        ] {
            assert!(valid_subnet(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn publish_addresses_are_checked_and_normalised() {
        assert_eq!(valid_publish(" 10.0.0.5:3000 ").unwrap(), "10.0.0.5:3000");
        assert_eq!(
            valid_publish("192.168.1.20:8080").unwrap(),
            "192.168.1.20:8080"
        );
        assert_eq!(valid_publish("[fd00:0::5]:3000").unwrap(), "[fd00::5]:3000");
        assert_eq!(valid_publish("127.0.0.1:3001").unwrap(), "127.0.0.1:3001");
        for bad in [
            "10.0.0.5",
            "3000",
            "10.0.0.5:0",
            "10.0.0.5:70000",
            "blog.example:3000",
            "fd00::5:3000",
            "0.0.0.0:3000",
            "[::]:3000",
            "127.0.0.1:3000",
        ] {
            assert!(valid_publish(bad).is_err(), "{bad}");
        }
        assert_eq!(
            valid_publish_list("10.0.0.5:3000, 10.8.0.5:3000 10.0.0.5:3000").unwrap(),
            ["10.0.0.5:3000", "10.8.0.5:3000"]
        );
        assert!(valid_publish_list("").unwrap().is_empty());
        assert!(
            valid_publish_list("10.0.0.5:3000, nope")
                .unwrap_err()
                .starts_with("nope: ")
        );
    }

    #[test]
    fn published_addresses_follow_the_loopback_port_and_replace_earlier_ones() {
        let one = with_published(NO_PROXY, &["10.0.0.5:3000".into()]).unwrap();
        assert!(
            one.contains(
                "      - \"127.0.0.1:3000:3000\"\n      - \"10.0.0.5:3000:3000\"  # fpostctl publish\n"
            ),
            "{one}"
        );
        let two = with_published(&one, &["10.8.0.5:3000".into(), "[fd00::5]:8080".into()]).unwrap();
        assert!(
            !two.contains("10.0.0.5:3000:3000\"  # fpostctl publish"),
            "{two}"
        );
        assert!(two.contains("- \"10.8.0.5:3000:3000\"  # fpostctl publish"));
        assert!(two.contains("- \"[fd00::5]:8080:3000\"  # fpostctl publish"));
        assert_eq!(with_published(&two, &[]).unwrap(), NO_PROXY);
        assert_eq!(with_published(NO_PROXY, &[]).unwrap(), NO_PROXY);
        assert!(with_published("services: {}\n", &["10.0.0.5:3000".into()]).is_err());
        assert_eq!(
            with_published("services: {}\n", &[]).unwrap(),
            "services: {}\n"
        );
    }

    #[test]
    fn plan_without_caddy_publishes_the_addresses() {
        let r = FakeRunner::new();
        r.on_http(&raw("docker-compose.yml"), ok("compose"));
        r.on_http(&raw("Caddyfile.split"), ok("split"));
        r.on_http(&raw("docker-compose.no-proxy.yml"), ok(NO_PROXY));
        let p = plan(
            &r,
            "v0.4.1",
            Proxy::None,
            DeployMode::Split,
            &["10.0.0.5:3000".into()],
            None,
            "blog",
        )
        .unwrap();
        assert!(
            p.files[0]
                .content
                .contains("- \"10.0.0.5:3000:3000\"  # fpostctl publish")
        );
        // Caddy reaches the app inside Docker: nothing is published for it.
        let c = plan(
            &r,
            "v0.4.1",
            Proxy::Caddy,
            DeployMode::Split,
            &["10.0.0.5:3000".into()],
            None,
            "blog",
        )
        .unwrap();
        assert_eq!(c.files[0].content, "compose");
    }

    #[test]
    fn the_checks_of_addresses_speak_vietnamese() {
        crate::i18n::set(crate::i18n::Lang::Vi);
        for (bad, want) in [
            ("nope", "viết theo dạng IP:PORT, như 10.0.0.5:3000"),
            ("fd00::5:3000", "địa chỉ IPv6 phải để trong ngoặc vuông"),
            ("10.0.0.5:0", "0 không phải số cổng (1 đến 65535)"),
            ("a.test:3000", "a.test không phải địa chỉ IP"),
            ("0.0.0.0:3000", "mọi địa chỉ"),
            ("127.0.0.1:3000", "luôn được mở sẵn"),
            ("203.0.113.5:3000", "không phải địa chỉ nội bộ"),
        ] {
            let err = valid_publish(bad).unwrap_err();
            assert!(err.contains(want), "{bad}: {err}");
        }
        let err = valid_trusted_list("x").unwrap_err();
        assert!(err.starts_with("x không phải địa chỉ IP"), "{err}");
        let err = valid_trusted_list("").unwrap_err();
        assert!(err.starts_with("nhập địa chỉ của proxy"), "{err}");
        let err = valid_network_name("-").unwrap_err();
        assert!(err.starts_with("chỉ dùng chữ cái"), "{err}");
        let err = valid_subnet("x").unwrap_err();
        assert!(err.starts_with("nhập một subnet"), "{err}");
    }

    #[test]
    fn proxy_requirements_speak_vietnamese() {
        crate::i18n::set(crate::i18n::Lang::Vi);
        let list = vec!["10.0.0.5:3000".to_string()];
        let t = proxy_requirements(NO_PROXY, &list, Some("proxy"), "blog");
        assert!(t.starts_with("Chỉ có Featherpost, dành cho "), "{t}");
        for want in [
            "chuyển PUBLIC_HOST và ADMIN_HOST tới blog-app:3000",
            "Blog này trả lời tại 127.0.0.1:3000 từ máy chủ này, 10.0.0.5:3000 từ máy chủ khác, \
             blog-app:3000 từ container trên Docker network proxy.",
            "\nVí dụ cho Caddy:\n\n# single: ",
            "\nVí dụ cho Nginx:\n\n# single: ",
            "proxy_pass http://blog-app:3000;",
        ] {
            assert!(t.contains(want), "missing `{want}` in:\n{t}");
        }
        for english in [
            "Your proxy",
            "example:",
            "host name",
            "your TLS",
            "{target}",
        ] {
            assert!(!t.contains(english), "{english}: {t}");
        }

        // Another release may ask for other things: its own words, and a line that says so.
        let t = proxy_requirements("# Send all of it.\nservices: {}\n", &[], None, "blog");
        assert!(
            t.starts_with("(Phần yêu cầu dưới đây chỉ có tiếng Anh ở phiên bản này.)\n\nSend all"),
            "{t}"
        );
    }

    /// Everything in the English requirements that is not a plain word is in the Vietnamese ones.
    /// When this fails, the comment of docker-compose.no-proxy.yml has changed: change
    /// `REQUIREMENTS_VI` too, then the sum.
    #[test]
    fn the_vietnamese_requirements_follow_the_file() {
        let english = leading_comment(NO_PROXY);
        let exact = |w: &&str| {
            w.chars()
                .any(|c| c.is_ascii_digit() || matches!(c, '_' | '$' | '/'))
        };
        // The place of the proxy's target is marked, not found by its words.
        assert_eq!(REQUIREMENTS_VI.matches("{target}").count(), 1);
        for word in english.split_whitespace().filter(exact) {
            let word = word.trim_matches(['(', ')', ';', ',', ':', '.', '`', '"']);
            assert!(REQUIREMENTS_VI.contains(word), "{word}");
        }
        let sum = english
            .bytes()
            .fold(0u32, |s, b| s.wrapping_mul(31).wrapping_add(b.into()));
        assert_eq!(sum, 1_802_819_056);
    }

    #[test]
    fn a_diff_hides_secrets_that_are_commented_out() {
        let old = "# BACKUP_PASSPHRASE=hunter2\n#SMTP_URL=smtps://me:hun/ter2@mail.example\n";
        let shown = diff(".env", old, "# A note: x=1\n");
        assert!(!shown.contains("hun"), "{shown}");
        assert!(shown.contains("# BACKUP_PASSPHRASE=") && shown.contains("x=1"));
    }
}
