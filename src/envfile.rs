//! Reading, merging and checking the `.env` file without damaging it.
//!
//! Every line is kept verbatim, so `parse` then `to_string` gives back the
//! same bytes. Only the lines a caller asks to change are rewritten.

use std::fmt;
use std::path::Path;

use crate::types::{DeployMode, Proxy};

/// One line of the file, kept as written.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Line {
    Blank(String),
    /// A comment, or any line that is not `KEY=value` (kept untouched).
    Comment(String),
    Entry {
        key: String,
        /// The text after the first `=`, trimmed, quotes included.
        raw_value: String,
        /// The whole line as written.
        line: String,
    },
}

impl Line {
    fn text(&self) -> &str {
        match self {
            Line::Blank(t) | Line::Comment(t) => t,
            Line::Entry { line, .. } => line,
        }
    }
}

/// A parsed `.env` file.
#[derive(Clone, Debug)]
pub struct EnvFile {
    lines: Vec<Line>,
    trailing_newline: bool,
}

/// What `merge_from_example` did.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct MergeReport {
    /// Keys of the example that were missing and got appended.
    pub added: Vec<String>,
    /// Keys here that the example no longer has (and are not commented out).
    pub obsolete: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Error,
    Warning,
}

/// One problem found by `check`. The message, in the current language, never holds a secret
/// value.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Finding {
    pub level: Level,
    pub key: String,
    pub message: String,
}

/// Show a value safely: secret keys as `set`/`missing`, URL userinfo hidden.
pub fn mask_value(key: &str, value: &str) -> String {
    if EnvFile::is_secret(key) {
        return if value.is_empty() { "missing" } else { "set" }.to_string();
    }
    if let Some(i) = value.find("://") {
        let start = i + 3;
        let rest = &value[start..];
        // The last `@` of all: a password may hold a `/`, `?` or `#` that should be escaped.
        if let Some(at) = rest.rfind('@') {
            return format!(
                "{}\u{2022}\u{2022}\u{2022}\u{2022}{}",
                &value[..start],
                &rest[at..]
            );
        }
    }
    value.to_string()
}

fn parse_line(raw: &str) -> Line {
    if raw.trim().is_empty() {
        return Line::Blank(raw.to_string());
    }
    let t = raw.trim_start();
    if t.starts_with('#') {
        return Line::Comment(raw.to_string());
    }
    // Compose's dotenv reads `export KEY=value` as `KEY`.
    let t = strip_export(t).unwrap_or(t);
    if let Some((k, v)) = t.split_once('=') {
        let key = k.trim_end();
        let ok = key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
        if ok {
            return Line::Entry {
                key: key.to_string(),
                raw_value: v.trim().to_string(),
                line: raw.to_string(),
            };
        }
    }
    Line::Comment(raw.to_string())
}

/// The rest of `export<blanks>KEY=...`, or `None` without the prefix.
fn strip_export(t: &str) -> Option<&str> {
    let rest = t.strip_prefix("export")?;
    let after = rest.trim_start_matches([' ', '\t']);
    (after.len() < rest.len()).then_some(after)
}

/// `KEY` of a comment shaped like `#<spaces>KEY=...`.
fn commented_key(text: &str) -> Option<&str> {
    let t = text.trim_start().strip_prefix('#')?.trim_start();
    let key = t.split_once('=')?.0;
    let ok = key
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    ok.then_some(key)
}

fn unquote(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix('\'') {
        return rest.split('\'').next().unwrap_or("").to_string();
    }
    if let Some(rest) = raw.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => break,
                '\\' => match chars.next() {
                    Some(n @ ('"' | '\\')) => out.push(n),
                    Some(n) => {
                        out.push('\\');
                        out.push(n);
                    }
                    None => out.push('\\'),
                },
                c => out.push(c),
            }
        }
        return out;
    }
    let cut = raw
        .match_indices('#')
        .find(|(i, _)| raw[..*i].ends_with(char::is_whitespace))
        .map_or(raw.len(), |(i, _)| i);
    raw[..cut].trim().to_string()
}

fn quote(value: &str) -> String {
    let plain = !value
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '$' | '#' | '\'' | '"' | '\\' | '`'));
    if plain {
        value.to_string()
    } else if !value.contains('\'') {
        format!("'{value}'")
    } else {
        let esc = value.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{esc}\"")
    }
}

impl EnvFile {
    pub fn parse(text: &str) -> EnvFile {
        if text.is_empty() {
            return EnvFile {
                lines: Vec::new(),
                trailing_newline: false,
            };
        }
        let trailing_newline = text.ends_with('\n');
        let body = text.strip_suffix('\n').unwrap_or(text);
        EnvFile {
            lines: body.split('\n').map(parse_line).collect(),
            trailing_newline,
        }
    }

    fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.lines.iter().filter_map(|l| match l {
            Line::Entry { key, raw_value, .. } => Some((key.as_str(), raw_value.as_str())),
            _ => None,
        })
    }

    fn has_key(&self, key: &str) -> bool {
        self.entries().any(|(k, _)| k == key)
    }

    /// The unquoted value of `key`; the last entry wins, as in Docker Compose.
    pub fn get(&self, key: &str) -> Option<String> {
        self.entries()
            .filter(|(k, _)| *k == key)
            .last()
            .map(|(_, v)| unquote(v))
    }

    /// Replace the line of `key` (the last one), or append one at the end.
    pub fn set(&mut self, key: &str, value: &str) {
        let new = format!("{key}={}", quote(value));
        let pos = self
            .lines
            .iter()
            .rposition(|l| matches!(l, Line::Entry { key: k, .. } if k == key));
        match pos {
            Some(i) => {
                let old = self.lines[i].text();
                let cr = if old.ends_with('\r') { "\r" } else { "" };
                let export = if strip_export(old.trim_start()).is_some() {
                    "export "
                } else {
                    ""
                };
                self.lines[i] = parse_line(&format!("{export}{new}{cr}"));
            }
            None => {
                self.lines.push(parse_line(&new));
                self.trailing_newline = true;
            }
        }
    }

    /// Take away every line of `key`, so that it is not set.
    pub fn remove(&mut self, key: &str) {
        self.lines
            .retain(|l| !matches!(l, Line::Entry { key: k, .. } if k == key));
    }

    /// Append every key of `example` that is missing here, with the comment
    /// lines right above it and a `# added by fpostctl` line. Existing
    /// entries are never touched.
    pub fn merge_from_example(&mut self, example: &EnvFile, today: &str) -> MergeReport {
        let mut report = MergeReport::default();
        for (i, line) in example.lines.iter().enumerate() {
            let Line::Entry { key, .. } = line else {
                continue;
            };
            if self.has_key(key) {
                continue;
            }
            let start = example.lines[..i]
                .iter()
                .rposition(|l| !matches!(l, Line::Comment(_)))
                .map_or(0, |p| p + 1);
            if self
                .lines
                .last()
                .is_some_and(|l| !matches!(l, Line::Blank(_)))
            {
                self.lines.push(Line::Blank(String::new()));
            }
            self.lines.extend(example.lines[start..i].iter().cloned());
            self.lines
                .push(Line::Comment(format!("# added by fpostctl {today}")));
            self.lines.push(line.clone());
            self.trailing_newline = true;
            report.added.push(key.clone());
        }
        let commented: Vec<&str> = example
            .lines
            .iter()
            .filter_map(|l| match l {
                Line::Comment(t) => commented_key(t),
                _ => None,
            })
            .collect();
        for (k, _) in self.entries() {
            if !example.has_key(k)
                && !commented.contains(&k)
                && !report.obsolete.iter().any(|o| o == k)
            {
                report.obsolete.push(k.to_string());
            }
        }
        report
    }

    /// Keys whose value must never be printed.
    pub fn is_secret(key: &str) -> bool {
        let k = key.to_ascii_uppercase();
        // Whoever knows the heartbeat address can report in the blog's name.
        [
            "SECRET",
            "PASSPHRASE",
            "KEY",
            "TOKEN",
            "PASSWORD",
            "HEARTBEAT",
        ]
        .iter()
        .any(|w| k.contains(w))
    }

    /// Every entry with its value, secrets shown as `set` or `missing`.
    pub fn masked(&self) -> Vec<(String, String)> {
        let mut seen: Vec<&str> = Vec::new();
        let mut out = Vec::new();
        for (k, _) in self.entries() {
            if seen.contains(&k) {
                continue;
            }
            seen.push(k);
            let v = self.get(k).unwrap_or_default();
            out.push((k.to_string(), mask_value(k, &v)));
        }
        out
    }

    /// `name` as the portfolio's domain, in lower case, by the server's own rules: a domain
    /// name, and none of the hosts of `mode`.
    pub fn portfolio_host(
        &self,
        name: &str,
        mode: DeployMode,
    ) -> std::result::Result<String, String> {
        let host = name.trim().to_ascii_lowercase();
        let label = |l: &str| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        let last = host.rsplit('.').next().unwrap_or_default();
        if host.len() > 253
            || !host.contains('.')
            || !host.split('.').all(label)
            || last.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(t!(
                en: "`{name}` is not a domain such as me.example.com (no https://, port or path; \
                     other letters than a-z as xn--...)",
                vi: "`{name}` không phải tên miền như me.example.com (không kèm https://, cổng hay \
                     đường dẫn; chữ có dấu phải viết dạng xn--...)"
            ));
        }
        let keys: &[&str] = match mode {
            DeployMode::Split => &["PUBLIC_HOST", "ADMIN_HOST", "PAGES_HOST"],
            DeployMode::Single => &["PUBLIC_HOST"],
        };
        match keys
            .iter()
            .find(|k| self.get(k).is_some_and(|h| h.eq_ignore_ascii_case(&host)))
        {
            Some(key) => Err(t!(
                en: "`{host}` is already {key}: the portfolio needs its own",
                vi: "`{host}` đang là {key}: portfolio cần tên miền riêng"
            )),
            None => Ok(host),
        }
    }

    /// Check the values against the deployment `mode` and `proxy`.
    pub fn check(&self, mode: DeployMode, proxy: Proxy) -> Vec<Finding> {
        let mut out = Vec::new();
        let mut add = |level, key: &str, message: String| {
            out.push(Finding {
                level,
                key: key.to_string(),
                message,
            });
        };
        let missing = || t!(en: "is missing", vi: "chưa được đặt");
        let val = |k: &str| self.get(k).filter(|v| !v.is_empty());

        let want = match mode {
            DeployMode::Split => "split",
            DeployMode::Single => "single",
        };
        match val("DEPLOY_MODE").as_deref() {
            Some(m) if m == want => {}
            Some("split" | "single") => add(
                Level::Error,
                "DEPLOY_MODE",
                t!(
                    en: "is not `{want}`, the mode being deployed",
                    vi: "phải là `{want}`, đúng với chế độ của blog này"
                ),
            ),
            Some(_) => add(
                Level::Error,
                "DEPLOY_MODE",
                t!(
                    en: "must be `split` or `single`",
                    vi: "phải là `split` hoặc `single`"
                ),
            ),
            None => add(Level::Error, "DEPLOY_MODE", missing()),
        }

        let host_keys: &[&str] = match mode {
            DeployMode::Split => &["PUBLIC_HOST", "ADMIN_HOST", "PAGES_HOST"],
            DeployMode::Single => &["PUBLIC_HOST"],
        };
        let mut seen: Vec<(String, &str)> = Vec::new();
        for key in host_keys {
            let Some(h) = val(key) else {
                add(Level::Error, key, missing());
                continue;
            };
            if !is_host_name(&h) {
                add(
                    Level::Error,
                    key,
                    t!(
                        en: "must be a lowercase host name, without scheme, port or path",
                        vi: "phải là tên miền viết thường, không kèm https://, cổng hay đường dẫn"
                    ),
                );
            } else if let Some((_, other)) = seen.iter().find(|(s, _)| *s == h) {
                add(
                    Level::Error,
                    key,
                    t!(en: "must differ from {other}", vi: "phải khác {other}"),
                );
            }
            seen.push((h, key));
        }

        if let Some(h) = val(PORTFOLIO_HOST)
            && let Err(why) = self.portfolio_host(&h, mode)
        {
            add(
                Level::Error,
                PORTFOLIO_HOST,
                t!(
                    en: "{why}: the app does not start with it",
                    vi: "{why}: để như vậy thì app không chạy được"
                ),
            );
        }

        match (val("SESSION_SECRET"), val("SESSION_SECRET_FILE")) {
            (Some(s), _) if s.len() < 32 => add(
                Level::Error,
                "SESSION_SECRET",
                t!(en: "is shorter than 32 bytes", vi: "ngắn hơn 32 byte"),
            ),
            (None, None) => add(
                Level::Error,
                "SESSION_SECRET",
                t!(
                    en: "is missing (or set SESSION_SECRET_FILE)",
                    vi: "chưa được đặt (hoặc đặt SESSION_SECRET_FILE)"
                ),
            ),
            _ => {}
        }

        if proxy == Proxy::Caddy && !val("ACME_EMAIL").is_some_and(|e| e.contains('@')) {
            add(
                Level::Error,
                "ACME_EMAIL",
                t!(
                    en: "must be an email address when the proxy is caddy",
                    vi: "phải là một địa chỉ email khi dùng Caddy kèm sẵn"
                ),
            );
        }

        // `update --image` records a custom image's tag here: any Docker tag is a version of it.
        let custom = val("FEATHERPOST_IMAGE").filter(|i| i != OFFICIAL_IMAGE);
        match val("FEATHERPOST_VERSION") {
            None => add(Level::Error, "FEATHERPOST_VERSION", missing()),
            Some(v) if custom.is_some() && version_kind(&v) != VersionKind::Exact => {
                let image = custom.unwrap_or_default();
                if docker_tag(&v) {
                    add(
                        Level::Warning,
                        "FEATHERPOST_VERSION",
                        t!(
                            en: "`{v}` is a tag of your own image {image}, so it can change on its own",
                            vi: "`{v}` là tag của image riêng {image}, nên có thể tự thay đổi"
                        ),
                    );
                } else {
                    add(
                        Level::Error,
                        "FEATHERPOST_VERSION",
                        t!(
                            en: "`{v}` is not a Docker tag of {image}",
                            vi: "`{v}` không phải tag Docker của {image}"
                        ),
                    );
                }
            }
            Some(v) => match version_kind(&v) {
                VersionKind::Exact => {}
                VersionKind::Floating => add(
                    Level::Warning,
                    "FEATHERPOST_VERSION",
                    t!(
                        en: "`{v}` is not an exact version, so it can change on its own",
                        vi: "`{v}` không phải phiên bản cụ thể, nên có thể tự thay đổi"
                    ),
                ),
                VersionKind::Invalid => add(
                    Level::Error,
                    "FEATHERPOST_VERSION",
                    t!(en: "`{v}` is not a version", vi: "`{v}` không phải là phiên bản"),
                ),
            },
        }

        if !val("DATA_PATH").is_some_and(|p| p.starts_with('/')) {
            add(
                Level::Error,
                "DATA_PATH",
                t!(
                    en: "must be an absolute path",
                    vi: "phải là đường dẫn đầy đủ, bắt đầu bằng /"
                ),
            );
        }
        out
    }
}

/// Whether `h` is a lowercase host name, without scheme, port or path.
pub(crate) fn is_host_name(h: &str) -> bool {
    !h.is_empty()
        && h.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-'))
        && !h.starts_with(['.', '-'])
        && !h.ends_with(['.', '-'])
}

/// The key of the portfolio's own domain.
pub const PORTFOLIO_HOST: &str = "PORTFOLIO_HOST";

impl fmt::Display for EnvFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, l) in self.lines.iter().enumerate() {
            if i > 0 {
                f.write_str("\n")?;
            }
            f.write_str(l.text())?;
        }
        if self.trailing_newline {
            f.write_str("\n")?;
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
enum VersionKind {
    Exact,
    Floating,
    Invalid,
}

fn numeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))
}

/// The image the Compose files use when `FEATHERPOST_IMAGE` is not set.
pub const OFFICIAL_IMAGE: &str = "ghcr.io/featherpost/featherpost";

/// A Docker tag: `[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}`.
fn docker_tag(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 128
        && !t.starts_with(['.', '-'])
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn version_kind(v: &str) -> VersionKind {
    let core = v.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    let tail = &v[core.len()..];
    let tail_ok = tail
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    if !parts.iter().all(|p| numeric(p)) || !tail_ok {
        return if v == "latest" {
            VersionKind::Floating
        } else {
            VersionKind::Invalid
        };
    }
    match parts.len() {
        3 => VersionKind::Exact,
        1 | 2 if tail.is_empty() => VersionKind::Floating,
        _ => VersionKind::Invalid,
    }
}

/// Write a file only its owner can read (mode 600), through a temporary file.
pub fn write_private(path: &Path, text: &str) -> crate::error::Result<()> {
    crate::files::replace(path, text.as_bytes(), Some(0o600))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../deploy/.env.example");

    fn good() -> EnvFile {
        EnvFile::parse(&format!(
            "DEPLOY_MODE=split\nPUBLIC_HOST=blog.example.com\nADMIN_HOST=admin.example.com\n\
             PAGES_HOST=pages.example.com\nSESSION_SECRET={}\nACME_EMAIL=me@example.com\n\
             DATA_PATH=/srv/featherpost/data\nFEATHERPOST_VERSION=0.4.2\n",
            "a".repeat(40)
        ))
    }

    fn errors(f: &[Finding]) -> Vec<&str> {
        f.iter()
            .filter(|x| x.level == Level::Error)
            .map(|x| x.key.as_str())
            .collect()
    }

    #[test]
    fn round_trip_is_byte_exact() {
        let text = format!("{EXAMPLE}\nBACKUP_PASSPHRASE='my$secret phrase'\n");
        let env = EnvFile::parse(&text);
        assert_eq!(env.to_string(), text);
        assert_eq!(env.get("BACKUP_PASSPHRASE").unwrap(), "my$secret phrase");
        for t in [
            "",
            "\n",
            "A=1",
            "A=1\r\nB=2\r\n",
            "\n\n# c\n  X = 1 \nweird line\n",
        ] {
            assert_eq!(EnvFile::parse(t).to_string(), t, "{t:?}");
        }
    }

    #[test]
    fn get_unquotes_values() {
        let env = EnvFile::parse(
            "A=plain\nB='a $b #c'\nC=\"say \\\"hi\\\"\"\nD=x # note\nE=\nF=1\nF=2\n",
        );
        assert_eq!(env.get("A").unwrap(), "plain");
        assert_eq!(env.get("B").unwrap(), "a $b #c");
        assert_eq!(env.get("C").unwrap(), "say \"hi\"");
        assert_eq!(env.get("D").unwrap(), "x");
        assert_eq!(env.get("E").unwrap(), "");
        assert_eq!(env.get("F").unwrap(), "2");
        assert!(env.get("RUST_LOG").is_none());
    }

    #[test]
    fn set_version_changes_one_line_only() {
        let old = format!("{EXAMPLE}\nBACKUP_PASSPHRASE='my$secret phrase'\n");
        let mut env = EnvFile::parse(&old);
        env.set("FEATHERPOST_VERSION", "0.4.2");
        let new = env.to_string();
        let (o, n): (Vec<_>, Vec<_>) = (old.lines().collect(), new.lines().collect());
        assert_eq!(o.len(), n.len());
        let changed: Vec<_> = o.iter().zip(&n).filter(|(a, b)| a != b).collect();
        assert_eq!(changed.len(), 1);
        assert_eq!(*changed[0].1, "FEATHERPOST_VERSION=0.4.2");
        assert_eq!(env.get("FEATHERPOST_VERSION").unwrap(), "0.4.2");
    }

    #[test]
    fn set_quotes_and_appends() {
        let mut env = EnvFile::parse("A=1");
        env.set("P", "my$secret phrase");
        env.set("Q", "plain");
        assert_eq!(env.to_string(), "A=1\nP='my$secret phrase'\nQ=plain\n");
        assert_eq!(env.get("P").unwrap(), "my$secret phrase");
        env.set("A", "two words");
        assert_eq!(env.get("A").unwrap(), "two words");
    }

    #[test]
    fn merge_adds_missing_keys_with_their_comments() {
        let mut env = EnvFile::parse("DEPLOY_MODE=single\nPUBLIC_HOST=b.example.com\n");
        let report = env.merge_from_example(&EnvFile::parse(EXAMPLE), "2026-12-14");
        assert!(report.added.contains(&"WORKER_THREADS".to_string()));
        assert!(report.added.contains(&"SESSION_SECRET".to_string()));
        assert!(!report.added.contains(&"DEPLOY_MODE".to_string()));
        assert!(!report.added.contains(&"RUST_LOG".to_string()));
        let out = env.to_string();
        assert!(out.contains(
            "# Async worker threads (2 is plenty for a 1 vCPU server).\n\
             # added by fpostctl 2026-12-14\nWORKER_THREADS=2\n"
        ));
        assert!(!out.contains("RUST_LOG"));
        // a second merge adds nothing
        let again = env.merge_from_example(&EnvFile::parse(EXAMPLE), "2026-12-15");
        assert!(again.added.is_empty());
    }

    #[test]
    fn export_lines_are_entries_kept_byte_for_byte() {
        let old = "export SESSION_SECRET=abc\n  export\tWORKER_THREADS='9 9'\r\nexport=1\n";
        let mut env = EnvFile::parse(old);
        assert_eq!(env.to_string(), old);
        assert_eq!(env.get("SESSION_SECRET").unwrap(), "abc");
        assert_eq!(env.get("WORKER_THREADS").unwrap(), "9 9");
        // `export=1` is a key named `export`, not a prefix.
        assert_eq!(env.get("export").unwrap(), "1");
        // The merge sees the exported keys: no second `KEY=<example>` that would win.
        let report = env.merge_from_example(&EnvFile::parse(EXAMPLE), "2026-12-14");
        assert!(!report.added.contains(&"SESSION_SECRET".to_string()));
        assert!(!report.added.contains(&"WORKER_THREADS".to_string()));
        let out = env.to_string();
        assert!(out.starts_with(old), "{out}");
        assert_eq!(out.matches("SESSION_SECRET=").count(), 1, "{out}");
        assert_eq!(out.matches("WORKER_THREADS=").count(), 1, "{out}");
        // Setting an exported key keeps the prefix.
        let mut env = EnvFile::parse("export FEATHERPOST_VERSION=0.4.2\n");
        env.set("FEATHERPOST_VERSION", "0.4.3");
        assert_eq!(env.to_string(), "export FEATHERPOST_VERSION=0.4.3\n");
    }

    #[test]
    fn merge_never_changes_existing_values() {
        let old = "DEPLOY_MODE=single\nSESSION_SECRET=abc\nWORKER_THREADS='9 9'\n";
        let mut env = EnvFile::parse(old);
        env.merge_from_example(&EnvFile::parse(EXAMPLE), "2026-12-14");
        assert!(env.to_string().starts_with(old));
        assert_eq!(env.get("SESSION_SECRET").unwrap(), "abc");
        assert_eq!(env.get("WORKER_THREADS").unwrap(), "9 9");
    }

    #[test]
    fn merge_reports_obsolete_keys() {
        let mut env = EnvFile::parse("OLD_KEY=1\n# GONE=2\nWORKER_THREADS=2\n");
        let report = env.merge_from_example(&EnvFile::parse(EXAMPLE), "2026-12-14");
        assert_eq!(report.obsolete, vec!["OLD_KEY".to_string()]);
    }

    #[test]
    fn merge_skips_keys_the_example_only_comments_out() {
        let mut env = EnvFile::parse("RUST_LOG=debug\nOLD_KEY=1\n");
        let example = EnvFile::parse("# Log filter.\n# RUST_LOG=info\n#FEATHERPOST_IMAGE=x\nA=1\n");
        let report = env.merge_from_example(&example, "2026-12-14");
        assert_eq!(report.obsolete, vec!["OLD_KEY".to_string()]);
    }

    #[test]
    fn mask_value_hides_secrets_and_url_userinfo() {
        assert_eq!(mask_value("SESSION_SECRET", "abc"), "set");
        assert_eq!(mask_value("SESSION_SECRET", ""), "missing");
        assert_eq!(mask_value("HEARTBEAT_URL", "https://hc.example/id"), "set");
        for password in ["a/b", "a?b", "a#b", "a@b"] {
            let shown = mask_value("SMTP_URL", &format!("smtps://me:{password}@mail.example"));
            assert_eq!(
                shown,
                "smtps://\u{2022}\u{2022}\u{2022}\u{2022}@mail.example"
            );
        }
        assert_eq!(
            mask_value("SMTP_URL", "smtps://user:password@smtp.example.com:465"),
            "smtps://\u{2022}\u{2022}\u{2022}\u{2022}@smtp.example.com:465"
        );
        assert_eq!(
            mask_value("SMTP_URL", "smtp://smtp.example.com:25"),
            "smtp://smtp.example.com:25"
        );
        assert_eq!(
            mask_value("PUBLIC_HOST", "blog.example.com"),
            "blog.example.com"
        );
        let env = EnvFile::parse("SMTP_URL=smtps://u:pw@h:465\n");
        assert_eq!(
            env.masked()[0].1,
            "smtps://\u{2022}\u{2022}\u{2022}\u{2022}@h:465"
        );
    }

    #[test]
    fn secrets_are_masked() {
        let env = EnvFile::parse(
            "SESSION_SECRET=abc\nBACKUP_PASSPHRASE='x y'\nGOOGLE_CLIENT_SECRET=\n\
             PUBLIC_HOST=blog.example.com\nsmtp_password=pw\n",
        );
        assert!(EnvFile::is_secret("session_secret"));
        assert!(!EnvFile::is_secret("PUBLIC_HOST"));
        let m = env.masked();
        let s = |k: &str| m.iter().find(|(a, _)| a == k).unwrap().1.clone();
        assert_eq!(s("SESSION_SECRET"), "set");
        assert_eq!(s("BACKUP_PASSPHRASE"), "set");
        assert_eq!(s("GOOGLE_CLIENT_SECRET"), "missing");
        assert_eq!(s("smtp_password"), "set");
        assert_eq!(s("PUBLIC_HOST"), "blog.example.com");
        assert!(!format!("{m:?}").contains("abc"));
    }

    #[test]
    fn check_good_env_has_no_errors() {
        let f = good().check(DeployMode::Split, Proxy::Caddy);
        assert!(f.is_empty(), "{f:?}");
    }

    #[test]
    fn check_split_needs_three_distinct_hosts() {
        let mut env = good();
        env.set("PAGES_HOST", "blog.example.com");
        let f = env.check(DeployMode::Split, Proxy::Caddy);
        assert_eq!(errors(&f), vec!["PAGES_HOST"]);

        let env = EnvFile::parse("DEPLOY_MODE=split\nPUBLIC_HOST=blog.example.com\n");
        let f = env.check(DeployMode::Split, Proxy::None);
        let e = errors(&f);
        assert!(e.contains(&"ADMIN_HOST") && e.contains(&"PAGES_HOST"));

        let mut env = good();
        env.set("ADMIN_HOST", "https://admin.example.com");
        env.set("PUBLIC_HOST", "Blog.example.com");
        env.set("PAGES_HOST", "pages.example.com:8080");
        let e = env.check(DeployMode::Split, Proxy::Caddy);
        assert_eq!(errors(&e).len(), 3);

        let mut env = good();
        env.set("DEPLOY_MODE", "single");
        assert!(
            env.check(DeployMode::Single, Proxy::Caddy).is_empty(),
            "single needs only PUBLIC_HOST"
        );
        env.set("DEPLOY_MODE", "local");
        assert_eq!(
            errors(&env.check(DeployMode::Single, Proxy::Caddy)),
            vec!["DEPLOY_MODE"]
        );
    }

    #[test]
    fn check_short_session_secret_is_error() {
        let mut env = good();
        env.set("SESSION_SECRET", "tiny-value");
        let f = env.check(DeployMode::Split, Proxy::Caddy);
        assert_eq!(errors(&f), vec!["SESSION_SECRET"]);
        assert!(!f[0].message.contains("tiny-value"));
        env.set("SESSION_SECRET", "");
        assert_eq!(errors(&env.check(DeployMode::Split, Proxy::Caddy)).len(), 1);
        env.set("SESSION_SECRET_FILE", "/run/secrets/session");
        assert!(env.check(DeployMode::Split, Proxy::Caddy).is_empty());
    }

    #[test]
    fn check_floating_version_is_warning() {
        let mut env = good();
        env.set("FEATHERPOST_VERSION", "0.4");
        let f = env.check(DeployMode::Split, Proxy::Caddy);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].level, Level::Warning);
        env.set("FEATHERPOST_VERSION", "0.5.0-rc.1");
        assert!(env.check(DeployMode::Split, Proxy::Caddy).is_empty());
        env.set("FEATHERPOST_VERSION", "banana");
        assert_eq!(errors(&env.check(DeployMode::Split, Proxy::Caddy)).len(), 1);
    }

    #[test]
    fn a_custom_image_takes_any_docker_tag() {
        let mut env = good();
        env.set("FEATHERPOST_IMAGE", "localhost:5000/me/featherpost");
        env.set("FEATHERPOST_VERSION", "edge");
        let f = env.check(DeployMode::Split, Proxy::Caddy);
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!(f[0].level, Level::Warning);
        assert!(
            f[0].message.contains("localhost:5000/me/featherpost"),
            "{f:?}"
        );
        env.set("FEATHERPOST_VERSION", "0.4.2");
        assert!(env.check(DeployMode::Split, Proxy::Caddy).is_empty());
        env.set("FEATHERPOST_VERSION", "bad tag");
        assert_eq!(errors(&env.check(DeployMode::Split, Proxy::Caddy)).len(), 1);
        // The official image keeps the release rule.
        env.set("FEATHERPOST_IMAGE", OFFICIAL_IMAGE);
        env.set("FEATHERPOST_VERSION", "edge");
        assert_eq!(errors(&env.check(DeployMode::Split, Proxy::Caddy)).len(), 1);
    }

    #[test]
    fn check_email_and_data_path() {
        let mut env = good();
        env.set("ACME_EMAIL", "nope");
        env.set("DATA_PATH", "data");
        let f = env.check(DeployMode::Split, Proxy::Caddy);
        assert_eq!(errors(&f), vec!["ACME_EMAIL", "DATA_PATH"]);
        let f = env.check(DeployMode::Split, Proxy::None);
        assert_eq!(errors(&f), vec!["DATA_PATH"]);
    }

    #[test]
    fn findings_are_in_the_current_language() {
        let env = EnvFile::parse(
            "DEPLOY_MODE=local\nPUBLIC_HOST=https://a.test\nADMIN_HOST=b.test\nPAGES_HOST=b.test\n\
             SESSION_SECRET=short\nPORTFOLIO_HOST=me\nFEATHERPOST_VERSION=latest\nDATA_PATH=data\n",
        );
        let check = || -> Vec<String> {
            env.check(DeployMode::Split, Proxy::Caddy)
                .into_iter()
                .map(|f| format!("{}: {}", f.key, f.message))
                .collect()
        };
        let english = check();
        crate::i18n::set(crate::i18n::Lang::Vi);
        let vietnamese = check();
        assert_eq!(english.len(), 8, "{english:?}");
        assert_eq!(
            vietnamese,
            [
                "DEPLOY_MODE: phải là `split` hoặc `single`",
                "PUBLIC_HOST: phải là tên miền viết thường, không kèm https://, cổng hay đường dẫn",
                "PAGES_HOST: phải khác ADMIN_HOST",
                "PORTFOLIO_HOST: `me` không phải tên miền như me.example.com (không kèm https://, \
                 cổng hay đường dẫn; chữ có dấu phải viết dạng xn--...): để như vậy thì app không \
                 chạy được",
                "SESSION_SECRET: ngắn hơn 32 byte",
                "ACME_EMAIL: phải là một địa chỉ email khi dùng Caddy kèm sẵn",
                "FEATHERPOST_VERSION: `latest` không phải phiên bản cụ thể, nên có thể tự thay đổi",
                "DATA_PATH: phải là đường dẫn đầy đủ, bắt đầu bằng /",
            ]
        );
    }
}
