//! Featherpost releases on GitHub: which versions exist, which one an update targets,
//! and the files and migrations at a tag.

use semver::Version;

use crate::error::{CtlError, Result};
use crate::runner::Runner;
use crate::types::Channel;

/// A published release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub tag: String,
    pub notes: String,
    pub published: String,
}

pub(crate) const REPO: &str = "featherpost/featherpost";

pub(crate) fn get(r: &dyn Runner, url: &str) -> Result<String> {
    let resp = r.http_get(url, None).map_err(|e| {
        CtlError::Failed(t!(en: "GitHub unreachable: {e}", vi: "không kết nối được GitHub: {e}"))
    })?;
    if resp.status != 200 {
        return Err(CtlError::Failed(http_error(resp.status, url)));
    }
    Ok(resp.body)
}

/// The message for a GitHub answer other than 200: the status, the address asked, and the
/// likely reason for the two answers people meet.
fn http_error(status: u16, url: &str) -> String {
    match status {
        404 => t!(
            en: "GitHub: HTTP {status} for {url}: not found (the repository may be private, or the version not published)",
            vi: "GitHub trả lời HTTP {status} cho {url}: không tìm thấy (có thể kho mã không công khai, hoặc phiên bản này chưa phát hành)"
        ),
        403 | 429 => t!(
            en: "GitHub: HTTP {status} for {url}: refused (GitHub's rate limit for this address, try again later)",
            vi: "GitHub trả lời HTTP {status} cho {url}: bị từ chối (GitHub giới hạn số lần truy cập từ địa chỉ này, hãy thử lại sau)"
        ),
        _ => t!(
            en: "GitHub: HTTP {status} for {url}",
            vi: "GitHub trả lời HTTP {status} cho {url}"
        ),
    }
}

/// An answer of GitHub that is not the JSON it should be.
fn unexpected(e: serde_json::Error) -> CtlError {
    CtlError::Failed(t!(
        en: "GitHub: unexpected answer: {e}",
        vi: "GitHub trả lời không như mong đợi: {e}"
    ))
}

/// Published server releases, newest first. Other tags (`fp-theme-kit-v...`, `fpostctl-v...`)
/// and drafts are skipped.
pub fn list(r: &dyn Runner) -> Result<Vec<Release>> {
    list_of(r, REPO)
}

/// The same for any repository (`owner/name`) that tags its releases `vX.Y.Z`.
pub fn list_of(r: &dyn Runner, repo: &str) -> Result<Vec<Release>> {
    let body = get(
        r,
        &format!("https://api.github.com/repos/{repo}/releases?per_page=50"),
    )?;
    let items: Vec<serde_json::Value> = serde_json::from_str(&body).map_err(unexpected)?;
    let text = |v: &serde_json::Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let mut out: Vec<Release> = items
        .iter()
        .filter(|it| !it["draft"].as_bool().unwrap_or(false))
        .filter_map(|it| {
            let tag = text(it, "tag_name");
            let version = Version::parse(tag.strip_prefix('v')?).ok()?;
            Some(Release {
                version,
                tag,
                notes: text(it, "body"),
                published: text(it, "published_at"),
            })
        })
        .collect();
    out.sort_by(|a, b| b.version.cmp(&a.version));
    Ok(out)
}

/// Whether the version has a pre-release part (`0.4.0-rc.1`).
pub fn is_prerelease(v: &Version) -> bool {
    !v.pre.is_empty()
}

fn in_channel(r: &Release, channel: Channel) -> bool {
    channel == Channel::Rc || !is_prerelease(&r.version)
}

/// The release an update goes to: `to` if given, else the newest of the channel.
pub fn pick<'a>(
    releases: &'a [Release],
    channel: Channel,
    to: Option<&str>,
) -> Result<&'a Release> {
    if let Some(to) = to {
        let wanted = Version::parse(to.strip_prefix('v').unwrap_or(to)).map_err(|_| {
            CtlError::Usage(t!(
                en: "`{to}` is not a version like 0.4.1",
                vi: "`{to}` không phải số phiên bản như 0.4.1"
            ))
        })?;
        return releases
            .iter()
            .find(|r| r.version == wanted)
            .ok_or_else(|| {
                CtlError::Usage(t!(
                    en: "no release {wanted} on GitHub",
                    vi: "không có bản phát hành {wanted} trên GitHub"
                ))
            });
    }
    releases
        .iter()
        .filter(|r| in_channel(r, channel))
        .max_by(|a, b| a.version.cmp(&b.version))
        .ok_or_else(|| {
            CtlError::Failed(t!(
                en: "no release found on GitHub",
                vi: "không tìm thấy bản phát hành nào trên GitHub"
            ))
        })
}

/// Releases of the channel newer than `current`, newest first.
pub fn newer_than<'a>(
    releases: &'a [Release],
    current: &Version,
    channel: Channel,
) -> Vec<&'a Release> {
    let mut v: Vec<&Release> = releases
        .iter()
        .filter(|r| in_channel(r, channel) && r.version > *current)
        .collect();
    v.sort_by(|a, b| b.version.cmp(&a.version));
    v
}

/// The text of a repository file at a tag.
pub fn file_at(r: &dyn Runner, tag: &str, path: &str) -> Result<String> {
    get(
        r,
        &format!("https://raw.githubusercontent.com/{REPO}/{tag}/{path}"),
    )
}

/// The names of the `.sql` files in `migrations/` at a tag, sorted.
pub fn migrations_at(r: &dyn Runner, tag: &str) -> Result<Vec<String>> {
    let body = get(
        r,
        &format!("https://api.github.com/repos/{REPO}/contents/migrations?ref={tag}"),
    )?;
    let items: Vec<serde_json::Value> = serde_json::from_str(&body).map_err(unexpected)?;
    let mut names: Vec<String> = items
        .iter()
        .filter(|it| it["type"].as_str() == Some("file"))
        .filter_map(|it| it["name"].as_str())
        .filter(|n| n.ends_with(".sql"))
        .map(str::to_string)
        .collect();
    names.sort();
    Ok(names)
}

/// Names in `to` that are not in `from`.
pub fn new_migrations(from: &[String], to: &[String]) -> Vec<String> {
    to.iter().filter(|n| !from.contains(n)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::HttpResp;
    use crate::runner::fake::FakeRunner;

    const URL: &str = "https://api.github.com/repos/featherpost/featherpost/releases";

    fn ok(body: &str) -> std::result::Result<HttpResp, String> {
        Ok(HttpResp {
            status: 200,
            body: body.to_string(),
            millis: 1,
        })
    }

    fn fixture() -> Vec<Release> {
        let r = FakeRunner::new();
        r.on_http(URL, ok(include_str!("../tests/fixtures/releases.json")));
        list(&r).unwrap()
    }

    fn tags(v: &[&Release]) -> Vec<String> {
        v.iter().map(|r| r.tag.clone()).collect()
    }

    #[test]
    fn list_keeps_server_tags_sorted() {
        let rel = fixture();
        let t: Vec<&str> = rel.iter().map(|r| r.tag.as_str()).collect();
        assert_eq!(t, ["v0.4.1", "v0.4.0", "v0.4.0-rc.2", "v0.4.0-rc.1"]);
        assert_eq!(rel[0].notes, "Fixes the feed cache.");
        assert_eq!(rel[0].published, "2026-12-12T09:30:00Z");
    }

    #[test]
    fn stable_channel_skips_rc() {
        let rel = fixture();
        assert_eq!(pick(&rel, Channel::Stable, None).unwrap().tag, "v0.4.1");
        let only_rc: Vec<Release> = rel
            .iter()
            .filter(|r| is_prerelease(&r.version))
            .cloned()
            .collect();
        assert!(pick(&only_rc, Channel::Stable, None).is_err());
    }

    #[test]
    fn rc_channel_takes_newest() {
        let mut rel = fixture();
        assert_eq!(pick(&rel, Channel::Rc, None).unwrap().tag, "v0.4.1");
        rel.retain(|r| r.tag != "v0.4.1" && r.tag != "v0.4.0");
        assert_eq!(pick(&rel, Channel::Rc, None).unwrap().tag, "v0.4.0-rc.2");
    }

    #[test]
    fn to_accepts_v_prefix() {
        let rel = fixture();
        assert_eq!(
            pick(&rel, Channel::Stable, Some("0.4.0")).unwrap().tag,
            "v0.4.0"
        );
        assert_eq!(
            pick(&rel, Channel::Stable, Some("v0.4.0")).unwrap().tag,
            "v0.4.0"
        );
        assert_eq!(
            pick(&rel, Channel::Stable, Some("0.4.0-rc.1")).unwrap().tag,
            "v0.4.0-rc.1"
        );
    }

    #[test]
    fn unknown_to_is_usage_error() {
        let rel = fixture();
        assert!(matches!(
            pick(&rel, Channel::Stable, Some("9.9.9")),
            Err(CtlError::Usage(_))
        ));
        assert!(matches!(
            pick(&rel, Channel::Stable, Some("nonsense")),
            Err(CtlError::Usage(_))
        ));
    }

    #[test]
    fn http_403_is_failed_with_status() {
        let r = FakeRunner::new();
        r.on_http(
            URL,
            Ok(HttpResp {
                status: 403,
                body: "rate limit".into(),
                millis: 1,
            }),
        );
        match list(&r) {
            Err(CtlError::Failed(m)) => assert_eq!(
                m,
                format!(
                    "GitHub: HTTP 403 for {URL}?per_page=50: refused (GitHub's rate limit for this address, try again later)"
                )
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn not_found_names_the_address_and_the_likely_reason() {
        let r = FakeRunner::new();
        r.on_http(
            URL,
            Ok(HttpResp {
                status: 404,
                body: "Not Found".into(),
                millis: 1,
            }),
        );
        match list(&r) {
            Err(CtlError::Failed(m)) => assert_eq!(
                m,
                format!(
                    "GitHub: HTTP 404 for {URL}?per_page=50: not found (the repository may be private, or the version not published)"
                )
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            http_error(500, "https://x"),
            "GitHub: HTTP 500 for https://x"
        );
    }

    #[test]
    fn unreachable_is_failed() {
        let r = FakeRunner::new();
        r.on_http(URL, Err("connection refused".into()));
        match list(&r) {
            Err(CtlError::Failed(m)) => assert_eq!(m, "GitHub unreachable: connection refused"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn errors_follow_the_language() {
        crate::i18n::set(crate::i18n::Lang::Vi);
        let r = FakeRunner::new();
        r.on_http(URL, Err("connection refused".into()));
        assert_eq!(
            list(&r).unwrap_err().to_string(),
            "không kết nối được GitHub: connection refused"
        );
        assert_eq!(
            http_error(500, "https://x"),
            "GitHub trả lời HTTP 500 cho https://x"
        );
        assert_eq!(
            pick(&[], Channel::Stable, Some("9.9.9"))
                .unwrap_err()
                .to_string(),
            "không có bản phát hành 9.9.9 trên GitHub"
        );
    }

    #[test]
    fn new_migrations_is_set_difference() {
        let from = vec!["0001_a.sql".to_string(), "0002_b.sql".to_string()];
        let to = vec![
            "0001_a.sql".to_string(),
            "0002_b.sql".to_string(),
            "0003_c.sql".to_string(),
        ];
        assert_eq!(new_migrations(&from, &to), ["0003_c.sql"]);
        assert!(new_migrations(&to, &from).is_empty());
    }

    #[test]
    fn newer_than_respects_channel() {
        let rel = fixture();
        let cur = Version::parse("0.4.0-rc.2").unwrap();
        assert_eq!(
            tags(&newer_than(&rel, &cur, Channel::Stable)),
            ["v0.4.1", "v0.4.0"]
        );
        let cur = Version::parse("0.4.0").unwrap();
        assert_eq!(tags(&newer_than(&rel, &cur, Channel::Rc)), ["v0.4.1"]);
    }

    #[test]
    fn file_and_migrations_at_tag() {
        let r = FakeRunner::new();
        r.on_http(
            "https://raw.githubusercontent.com/featherpost/featherpost/v0.4.1/deploy/compose.yml",
            ok("services: {}"),
        );
        assert_eq!(
            file_at(&r, "v0.4.1", "deploy/compose.yml").unwrap(),
            "services: {}"
        );
        r.on_http(
            "https://api.github.com/repos/featherpost/featherpost/contents/migrations?ref=v0.4.1",
            ok(r#"[{"name":"0002_b.sql","type":"file"},{"name":"0001_a.sql","type":"file"},{"name":"README.md","type":"file"},{"name":"old.sql","type":"dir"}]"#),
        );
        assert_eq!(
            migrations_at(&r, "v0.4.1").unwrap(),
            ["0001_a.sql", "0002_b.sql"]
        );
    }
}
