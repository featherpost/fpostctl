//! The deployment files a version needs, writing them, diffs and the proxy requirements.

use std::path::{Path, PathBuf};

use similar::TextDiff;

use crate::envfile::mask_value;
use crate::error::Result;
use crate::release;
use crate::runner::Runner;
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
# Caddyfile (for example a header, a log or an IP allow-list).\n";

/// Sample Caddy config for the proxy requirements.
pub const SAMPLE_CADDY: &str = "blog.example.com, admin.example.com {\n\
\trequest_body {\n\
\t\tmax_size 110MB\n\
\t}\n\
\treverse_proxy 127.0.0.1:3000\n\
}\n";

/// Sample Nginx config for the proxy requirements.
pub const SAMPLE_NGINX: &str = "server {\n\
\tserver_name blog.example.com admin.example.com;\n\
\t# listen 443 ssl; ssl_certificate ...; (your TLS setup)\n\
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

/// The files a version needs for a proxy and a mode, fetched at `tag`.
pub fn plan(r: &dyn Runner, tag: &str, proxy: Proxy, mode: DeployMode) -> Result<FilePlan> {
    let mut files = Vec::new();
    match proxy {
        Proxy::Caddy => {
            let caddyfile = match mode {
                DeployMode::Split => "Caddyfile.split",
                DeployMode::Single => "Caddyfile.single",
            };
            files.push(PlannedFile {
                path: "docker-compose.yml".into(),
                content: release::file_at(r, tag, "deploy/docker-compose.yml")?,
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
            content: release::file_at(r, tag, "deploy/docker-compose.no-proxy.yml")?,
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
    let t = line.trim_start();
    if t.starts_with('#') {
        return line.to_string();
    }
    let Some((key, value)) = line.split_once('=') else {
        return line.to_string();
    };
    let k = key.trim().trim_start_matches("export ").trim();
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

/// What a reverse proxy must do: the leading comment of `docker-compose.no-proxy.yml`,
/// then sample Caddy and Nginx configs.
pub fn proxy_requirements(compose_no_proxy: &str) -> String {
    let mut out = String::new();
    for line in compose_no_proxy.lines() {
        let Some(rest) = line.strip_prefix('#') else {
            break;
        };
        out.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        out.push('\n');
    }
    out.push_str("\nCaddy example:\n\n");
    out.push_str(SAMPLE_CADDY);
    out.push_str("\nNginx example:\n\n");
    out.push_str(SAMPLE_NGINX);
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

    const SPLIT: &str = include_str!("../../../deploy/Caddyfile.split");
    const SINGLE: &str = include_str!("../../../deploy/Caddyfile.single");
    const COMPOSE: &str = include_str!("../../../deploy/docker-compose.yml");
    const NO_PROXY: &str = include_str!("../../../deploy/docker-compose.no-proxy.yml");
    const ENV_EXAMPLE: &str = include_str!("../../../deploy/.env.example");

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
            .filter(|l| l.starts_with("{$") && l.trim_end().ends_with("_HOST} {"))
            .count()
    }

    #[test]
    fn repo_caddyfiles_import_custom_folder() {
        for (name, text, blocks) in [("split", SPLIT, 3), ("single", SINGLE, 1)] {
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
                if l.starts_with("{$") && l.ends_with("_HOST} {") {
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
        let p = plan(&runner(), "v0.4.1", Proxy::Caddy, DeployMode::Split).unwrap();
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
        let single = plan(&runner(), "v0.4.1", Proxy::Caddy, DeployMode::Single).unwrap();
        assert_eq!(single.files[1].path, PathBuf::from("Caddyfile.single"));
    }

    #[test]
    fn plan_none_writes_no_proxy_as_docker_compose_yml() {
        let p = plan(&runner(), "v0.4.1", Proxy::None, DeployMode::Split).unwrap();
        assert_eq!(p.files.len(), 1);
        assert_eq!(p.files[0].path, PathBuf::from("docker-compose.yml"));
        assert_eq!(p.files[0].content, "noproxy");
        assert_eq!(p.files[0].kind, FileKind::Replace);
    }

    #[test]
    fn apply_never_overwrites_custom_caddy() {
        let tmp = tempfile::tempdir().unwrap();
        let p = plan(&runner(), "v0.4.1", Proxy::Caddy, DeployMode::Split).unwrap();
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
    fn proxy_requirements_mentions_110_mb() {
        let t = proxy_requirements(NO_PROXY);
        assert!(t.contains("110 MB"), "{t}");
        assert!(t.starts_with("Featherpost only"), "{t}");
        assert!(!t.contains("services:"));
        assert!(t.contains("reverse_proxy") && t.contains("proxy_pass"));
    }
}
