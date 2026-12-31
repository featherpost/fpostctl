//! The addresses of a deployment, the names it had before, and the redirects that keep
//! readers' old links working in the bundled Caddy.

use serde::{Deserialize, Serialize};

use crate::envfile::{EnvFile, PORTFOLIO_HOST, is_host_name};
use crate::error::{CtlError, Result};
use crate::types::DeployMode;

/// Ends every line [`with_redirects`] writes into a Caddyfile.
const REDIRECT_MARK: &str = "# fpostctl redirects";

/// The names a deployment answers on, without the portfolio's.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Addresses {
    pub mode: DeployMode,
    pub public: String,
    /// Only in split mode.
    pub admin: Option<String>,
    /// Only in split mode.
    pub pages: Option<String>,
}

impl Addresses {
    /// The addresses in `.env`, in lower case; those that `mode` does not use are left out.
    pub fn from_env(env: &EnvFile, mode: DeployMode) -> Addresses {
        let host = |key: &str| {
            env.get(key)
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty())
        };
        let split = |key: &str| host(key).filter(|_| mode == DeployMode::Split);
        Addresses {
            mode,
            public: host("PUBLIC_HOST").unwrap_or_default(),
            admin: split("ADMIN_HOST"),
            pages: split("PAGES_HOST"),
        }
    }

    /// Every name in use.
    pub fn live(&self) -> Vec<&str> {
        [
            Some(self.public.as_str()),
            self.admin.as_deref(),
            self.pages.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|h| !h.is_empty())
        .collect()
    }

    /// Every name in use with what it serves.
    fn roles(&self) -> Vec<OldAddress> {
        let entry = |host: &str, role| OldAddress {
            host: host.to_string(),
            role,
        };
        match self.mode {
            DeployMode::Single => vec![entry(&self.public, OldRole::Single)],
            DeployMode::Split => [
                (Some(&self.public), OldRole::Blog),
                (self.admin.as_ref(), OldRole::Admin),
                (self.pages.as_ref(), OldRole::Pages),
            ]
            .into_iter()
            .filter_map(|(host, role)| host.map(|h| entry(h, role)))
            .collect(),
        }
    }

    fn is_live(&self, host: &str) -> bool {
        self.live().iter().any(|h| h.eq_ignore_ascii_case(host))
    }
}

/// What a name served.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OldRole {
    /// Everything: the blog, `/admin` and the HTML posts under `/p/`.
    Single,
    Blog,
    Admin,
    Pages,
}

/// A name the deployment had and what it served. Where it redirects to is not stored: that
/// follows from today's addresses, so redirects never form a chain or a loop.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct OldAddress {
    pub host: String,
    pub role: OldRole,
}

/// Adds `new` as the newest entry, in place of an earlier one of the same name. A name that
/// served everything and then only the blog stays `Single`: its old links to HTML posts and
/// the admin are still out there, and `Single` redirects all that `Blog` does.
fn put(list: &mut Vec<OldAddress>, mut new: OldAddress) {
    list.retain(|o| {
        let same = o.host.eq_ignore_ascii_case(&new.host);
        if same && o.role == OldRole::Single && new.role == OldRole::Blog {
            new.role = OldRole::Single;
        }
        !same
    });
    list.push(new);
}

/// Whether `old` is still the blog's name, but no longer serves the HTML posts and the admin.
fn is_split_public(old: &OldAddress, now: &Addresses) -> bool {
    now.mode == DeployMode::Split
        && old.role == OldRole::Single
        && old.host.eq_ignore_ascii_case(&now.public)
}

/// The old names to keep when the addresses go from `before` to `after`: `old` and the names
/// of `before`, without those in use again and without the `portfolio`'s.
pub fn remember(
    before: &Addresses,
    after: &Addresses,
    old: &[OldAddress],
    portfolio: Option<&str>,
) -> Vec<OldAddress> {
    let mut out = Vec::new();
    for o in old.iter().cloned().chain(before.roles()) {
        put(&mut out, o);
    }
    out.retain(|o| !after.is_live(&o.host) || is_split_public(o, after));
    match portfolio {
        Some(host) => without(&out, host),
        None => out,
    }
}

/// `old` without the name `host`.
pub fn without(old: &[OldAddress], host: &str) -> Vec<OldAddress> {
    old.iter()
        .filter(|o| !o.host.eq_ignore_ascii_case(host))
        .cloned()
        .collect()
}

/// The names in `old` that can redirect today: not the one `.env` gives the portfolio, which
/// may have been edited by hand. Caddy does not start with a name twice.
pub fn old_in_use(old: &[OldAddress], env: &EnvFile) -> Vec<OldAddress> {
    without(old, env.get(PORTFOLIO_HOST).unwrap_or_default().trim())
}

/// [`with_redirects`] to the addresses in `env`, from the names of [`old_in_use`].
pub fn with_current_redirects(
    caddyfile: &str,
    env: &EnvFile,
    mode: DeployMode,
    old: &[OldAddress],
) -> Result<String> {
    let now = Addresses::from_env(env, mode);
    with_redirects(caddyfile, &now, &old_in_use(old, env))
}

/// Today's names as the targets of redirects, all present and safe to write.
enum Targets<'a> {
    Single {
        public: &'a str,
    },
    Split {
        public: &'a str,
        admin: &'a str,
        pages: &'a str,
    },
}

impl<'a> Targets<'a> {
    fn of(now: &'a Addresses) -> Result<Targets<'a>> {
        let public = checked(&now.public, "PUBLIC_HOST")?;
        Ok(match now.mode {
            DeployMode::Single => Targets::Single { public },
            DeployMode::Split => Targets::Split {
                public,
                admin: checked(now.admin.as_deref().unwrap_or_default(), "ADMIN_HOST")?,
                pages: checked(now.pages.as_deref().unwrap_or_default(), "PAGES_HOST")?,
            },
        })
    }
}

/// `host`, when it is a plain host name; `from` says where it comes from.
fn checked<'a>(host: &'a str, from: &str) -> Result<&'a str> {
    if is_host_name(host) {
        return Ok(host);
    }
    Err(CtlError::Failed(t!(
        en: "{from}: `{host}` is not a lowercase host name such as blog.example.com, so the redirects from the old addresses cannot be written",
        vi: "{from}: `{host}` không phải tên miền viết thường như blog.example.com, nên không ghi được phần chuyển hướng từ tên miền cũ"
    )))
}

/// The rules for the paths that left a name which served everything.
fn moved(admin: &str, pages: &str) -> Vec<String> {
    // `handle_path` takes `/p` away and keeps the query and the escapes.
    vec![
        "handle_path /p/* {".into(),
        format!("\tredir https://{pages}{{uri}} 302"),
        "}".into(),
        format!("redir /admin* https://{admin}{{uri}} 302"),
    ]
}

/// The rules of the site block of a name that is no longer in use.
fn rules(role: OldRole, to: &Targets) -> Vec<String> {
    let all = |to: &str| format!("redir https://{to}{{uri}} 302");
    match (role, to) {
        (
            OldRole::Single,
            Targets::Split {
                public,
                admin,
                pages,
            },
        ) => {
            let mut out = moved(admin, pages);
            // Caddy runs a bare `redir` before every `handle_path`, so the rest needs a `handle`.
            out.extend(["handle {".into(), format!("\t{}", all(public)), "}".into()]);
            out
        }
        (OldRole::Single | OldRole::Blog, Targets::Single { public })
        | (OldRole::Blog, Targets::Split { public, .. }) => vec![all(public)],
        (OldRole::Admin, Targets::Split { admin, .. }) => vec![all(admin)],
        (OldRole::Admin, Targets::Single { public }) => {
            vec![format!("redir / https://{public}/admin 302"), all(public)]
        }
        (OldRole::Pages, Targets::Split { pages, .. }) => vec![all(pages)],
        (OldRole::Pages, Targets::Single { public }) => vec![all(&format!("{public}/p"))],
    }
}

/// The redirects from the `old` names as pairs of addresses (`https://a.test/p/*` to
/// `https://pages.test/*`), for a proxy that fpostctl does not write.
pub fn redirects_by_hand(now: &Addresses, old: &[OldAddress]) -> Result<Vec<(String, String)>> {
    let to = Targets::of(now)?;
    let mut out = Vec::new();
    for o in old {
        let mut add = |path: &str, target: String| {
            out.push((
                format!("https://{}{path}", o.host),
                format!("https://{target}"),
            ));
        };
        match (o.role, &to) {
            (
                OldRole::Single,
                Targets::Split {
                    public,
                    admin,
                    pages,
                },
            ) => {
                add("/p/*", format!("{pages}/*"));
                add("/admin*", format!("{admin}/admin*"));
                if !now.is_live(&o.host) {
                    add("/*", format!("{public}/*"));
                }
            }
            (OldRole::Single | OldRole::Blog, Targets::Single { public })
            | (OldRole::Blog, Targets::Split { public, .. }) => add("/*", format!("{public}/*")),
            (OldRole::Admin, Targets::Split { admin, .. }) => add("/*", format!("{admin}/*")),
            (OldRole::Admin, Targets::Single { public }) => {
                add("/", format!("{public}/admin"));
                add("/*", format!("{public}/*"));
            }
            (OldRole::Pages, Targets::Split { pages, .. }) => add("/*", format!("{pages}/*")),
            (OldRole::Pages, Targets::Single { public }) => add("/*", format!("{public}/p/*")),
        }
    }
    Ok(out)
}

/// A Caddyfile line without its comment.
fn code(line: &str) -> &str {
    let line = line.trim();
    if line.starts_with('#') {
        return "";
    }
    line.split(" #").next().unwrap_or_default().trim_end()
}

/// The names of a site block's address list.
fn names_in(list: &str) -> impl Iterator<Item = &str> {
    list.split([',', ' ', '\t']).filter(|n| !n.is_empty())
}

/// Whether `name` is `{$KEY}`, with or without a default value.
fn is_variable(name: &str, key: &str) -> bool {
    name.strip_prefix("{$")
        .and_then(|n| n.strip_prefix(key))
        .is_some_and(|rest| rest.starts_with(['}', ':']))
}

/// Whether a Caddyfile line opens the site block of the blog.
fn opens_public(line: &str) -> bool {
    code(line)
        .strip_suffix('{')
        .is_some_and(|names| names_in(names).any(|n| is_variable(n, "PUBLIC_HOST")))
}

/// The first name in the address list `list` that is the admin's or the HTML posts'.
fn other_site<'a>(list: &'a str, admin: &str, pages: &str) -> Option<&'a str> {
    names_in(list).find(|name| {
        let bare = ["https://", "http://"]
            .iter()
            .find_map(|scheme| {
                let (start, rest) = name.split_at_checked(scheme.len())?;
                start.eq_ignore_ascii_case(scheme).then_some(rest)
            })
            .unwrap_or(name);
        let host = bare.split(':').next().unwrap_or_default();
        [("ADMIN_HOST", admin), ("PAGES_HOST", pages)]
            .iter()
            .any(|(key, now)| is_variable(bare, key) || host.eq_ignore_ascii_case(now))
    })
}

/// The Caddyfile without the lines an earlier [`with_redirects`] wrote. A line of someone
/// else inside one of those blocks is an error: on its own it would break the file.
fn without_redirects(caddyfile: &str) -> Result<String> {
    let mut out = String::with_capacity(caddyfile.len());
    let mut depth = 0usize;
    let mut ours_last = false;
    for line in caddyfile.split_inclusive('\n') {
        let code = line.trim_end().strip_suffix(REDIRECT_MARK).map(str::trim);
        ours_last = code.is_some();
        match code {
            Some("}") => depth = depth.saturating_sub(1),
            Some(code) if code.ends_with('{') => depth += 1,
            Some(_) => {}
            None if depth > 0 && !line.trim().is_empty() => {
                let line = line.trim();
                return Err(CtlError::Failed(t!(
                    en: "the Caddyfile has `{line}` inside a block that fpostctl writes (its lines end with `{REDIRECT_MARK}`): move it out of that block first",
                    vi: "Caddyfile có dòng `{line}` nằm trong khối do fpostctl ghi (các dòng kết thúc bằng `{REDIRECT_MARK}`): hãy chuyển dòng đó ra ngoài trước"
                )));
            }
            None => out.push_str(line),
        }
    }
    // `with_redirects` ended the last line of a file that had no newline there, and left its
    // own last line without one.
    if ours_last && !caddyfile.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    Ok(out)
}

/// The Caddyfile with redirects from the `old` names to those of `now`, in place of the ones
/// an earlier call wrote. Every written line ends with [`REDIRECT_MARK`]; all others stay as
/// they are.
pub fn with_redirects(caddyfile: &str, now: &Addresses, old: &[OldAddress]) -> Result<String> {
    let clean = without_redirects(caddyfile)?;
    if old.is_empty() {
        return Ok(clean);
    }
    let to = Targets::of(now)?;
    let mut names = Vec::new();
    for o in old {
        checked(
            &o.host,
            &t!(en: "old_addresses in fpostctl.toml", vi: "old_addresses trong fpostctl.toml"),
        )?;
        put(&mut names, o.clone());
    }
    let marked = |line: &str| format!("{line} {REDIRECT_MARK}\n");

    let mut out = String::with_capacity(clean.len() + 1024);
    match to {
        Targets::Split { admin, pages, .. } if names.iter().any(|o| is_split_public(o, now)) => {
            let mut found = false;
            // The addresses of a block; a comma at the end of a line continues them.
            let mut list = String::new();
            for line in clean.split_inclusive('\n') {
                out.push_str(line);
                list.push_str(code(line));
                if !found && opens_public(line) {
                    found = true;
                    if let Some(name) = other_site(&list, admin, pages) {
                        return Err(CtlError::Failed(t!(
                            en: "the Caddyfile has `{name}` in the same site block as `{{$PUBLIC_HOST}}`, so the redirects from the blog's old links would also catch that name: give `{{$PUBLIC_HOST}}` a block of its own first",
                            vi: "Caddyfile để `{name}` chung khối với `{{$PUBLIC_HOST}}`, nên phần chuyển hướng cho link cũ của blog sẽ ảnh hưởng cả tên đó: hãy tách `{{$PUBLIC_HOST}}` ra khối riêng trước"
                        )));
                    }
                    for l in moved(admin, pages) {
                        out.push_str(&marked(&format!("\t{l}")));
                    }
                }
                if !list.ends_with(',') {
                    list.clear();
                }
            }
            if !found {
                return Err(CtlError::Failed(t!(
                    en: "the Caddyfile has no `{{$PUBLIC_HOST}} {{` line, so the redirects from the blog's old links cannot be added to that block",
                    vi: "Caddyfile không có dòng `{{$PUBLIC_HOST}} {{`, nên không thêm được phần chuyển hướng cho link cũ của blog vào khối đó"
                )));
            }
        }
        _ => out.push_str(&clean),
    }

    let mut blocks = String::new();
    // A name in use has a site block already, and Caddy refuses a second one.
    for o in names.iter().filter(|o| !now.is_live(&o.host)) {
        blocks.push_str(&marked(&format!("{} {{", o.host)));
        for l in rules(o.role, &to) {
            blocks.push_str(&marked(&format!("\t{l}")));
        }
        blocks.push_str(&marked("}"));
    }
    if blocks.is_empty() {
        return Ok(out);
    }
    if !out.is_empty() && !out.ends_with('\n') {
        // `without_redirects` undoes this by the missing newline at the end.
        out.push('\n');
        blocks.pop();
    }
    out.push_str(&blocks);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::embedded_caddyfile;

    fn single(public: &str) -> Addresses {
        Addresses {
            mode: DeployMode::Single,
            public: public.into(),
            admin: None,
            pages: None,
        }
    }

    fn split(public: &str, admin: &str, pages: &str) -> Addresses {
        Addresses {
            mode: DeployMode::Split,
            public: public.into(),
            admin: Some(admin.into()),
            pages: Some(pages.into()),
        }
    }

    fn three() -> Addresses {
        split("blog.test", "admin.test", "pages.test")
    }

    fn old(host: &str, role: OldRole) -> OldAddress {
        OldAddress {
            host: host.into(),
            role,
        }
    }

    /// The lines [`with_redirects`] wrote, without their mark.
    fn written(caddyfile: &str) -> String {
        caddyfile
            .lines()
            .filter_map(|l| l.strip_suffix(REDIRECT_MARK))
            .map(|l| format!("{}\n", l.trim_end()))
            .collect()
    }

    /// The embedded Caddyfile of `now`'s mode with the redirects from `old`.
    fn render(now: &Addresses, old: &[OldAddress]) -> String {
        with_redirects(embedded_caddyfile(now.mode), now, old).unwrap()
    }

    #[test]
    fn addresses_come_from_the_env_file_of_the_mode() {
        let env = EnvFile::parse("PUBLIC_HOST=Blog.test\nADMIN_HOST=admin.test\nPAGES_HOST=\n");
        assert_eq!(
            Addresses::from_env(&env, DeployMode::Single),
            single("blog.test")
        );
        let now = Addresses::from_env(&env, DeployMode::Split);
        assert_eq!(now.live(), ["blog.test", "admin.test"]);
        assert_eq!(now.pages, None);
    }

    #[test]
    fn one_to_three_redirects_only_the_paths_that_moved() {
        let kept = remember(&single("blog.test"), &three(), &[], None);
        assert_eq!(kept, [old("blog.test", OldRole::Single)]);
        let file = render(&three(), &kept);
        let rules = "\thandle_path /p/* {\n\t\tredir https://pages.test{uri} 302\n\t}\n\
                     \tredir /admin* https://admin.test{uri} 302\n";
        assert_eq!(written(&file), rules);
        // Inside the blog's own block, right after its first line.
        assert!(
            file.contains(&format!(
                "\n{{$PUBLIC_HOST}} {{\n\thandle_path /p/* {{ {REDIRECT_MARK}\n"
            )),
            "{file}"
        );

        // Given up at the same time, the old name gets a block for all its paths.
        let now = split("new.test", "admin.test", "pages.test");
        let kept = remember(&single("blog.test"), &now, &[], None);
        assert_eq!(
            written(&render(&now, &kept)),
            format!(
                "blog.test {{\n{rules}\thandle {{\n\t\tredir https://new.test{{uri}} 302\n\t}}\n}}\n"
            )
        );
    }

    #[test]
    fn three_to_one_sends_admin_and_pages_to_the_blog() {
        let now = single("blog.test");
        let kept = remember(&three(), &now, &[], None);
        assert_eq!(
            kept,
            [
                old("admin.test", OldRole::Admin),
                old("pages.test", OldRole::Pages)
            ]
        );
        assert_eq!(
            written(&render(&now, &kept)),
            "admin.test {\n\tredir / https://blog.test/admin 302\n\
             \tredir https://blog.test{uri} 302\n}\n\
             pages.test {\n\tredir https://blog.test/p{uri} 302\n}\n"
        );
    }

    /// The pairs for a proxy of one's own say what the Caddyfile does.
    #[test]
    fn redirects_by_hand_match_the_caddyfile() {
        let every = [
            old("one.test", OldRole::Single),
            old("b.test", OldRole::Blog),
            old("a.test", OldRole::Admin),
            old("p.test", OldRole::Pages),
        ];
        for now in [three(), single("blog.test")] {
            let pairs = redirects_by_hand(&now, &every).unwrap();
            let caddyfile = written(&render(&now, &every));
            assert_eq!(caddyfile.matches("redir ").count(), pairs.len());
            for (_, to) in &pairs {
                let to = match to.strip_suffix("/admin*").or(to.strip_suffix("/*")) {
                    Some(start) => format!("redir https://{}{{uri}} 302", &start[8..]),
                    None => format!("redir / {to} 302"),
                };
                let to = to.replace("redir https://admin.test", "https://admin.test");
                assert!(caddyfile.contains(&to), "{to}: {caddyfile}");
            }
        }
        // The rest of a name that is still the blog's stays there.
        let pairs = redirects_by_hand(&three(), &[old("blog.test", OldRole::Single)]).unwrap();
        assert_eq!(pairs.len(), 2);
    }

    #[test]
    fn there_and_back_again_leaves_no_live_host_redirected() {
        let one = single("blog.test");
        let mut kept = Vec::new();
        for (before, after) in [(&one, &three()), (&three(), &one), (&one, &three())] {
            kept = remember(before, after, &kept, None);
            let file = render(after, &kept);
            for o in &kept {
                assert!(
                    !after.is_live(&o.host) || is_split_public(o, after),
                    "{kept:?}"
                );
                assert_eq!(
                    kept.iter().filter(|k| k.host == o.host).count(),
                    1,
                    "{kept:?}"
                );
            }
            for host in after.live() {
                assert!(!file.contains(&format!("\n{host} {{")), "{file}");
            }
        }
        assert_eq!(kept, [old("blog.test", OldRole::Single)]);
    }

    /// The blog's name served everything once: another change must not lose those links.
    #[test]
    fn links_from_the_single_days_outlive_later_changes() {
        let kept = remember(&single("blog.test"), &three(), &[], None);
        let now = split("blog.test", "admin2.test", "pages.test");
        let kept = remember(&three(), &now, &kept, None);
        assert_eq!(
            kept,
            [
                old("blog.test", OldRole::Single),
                old("admin.test", OldRole::Admin)
            ]
        );
        let after = split("new.test", "admin2.test", "pages.test");
        let kept = remember(&now, &after, &kept, None);
        let text = written(&render(&after, &kept));
        assert!(text.contains("blog.test {\n\thandle_path /p/* {"), "{text}");
    }

    #[test]
    fn renaming_twice_goes_straight_to_the_last_name() {
        let (a, b, c) = (single("a.test"), single("b.test"), single("c.test"));
        let kept = remember(&a, &b, &[], None);
        let kept = remember(&b, &c, &kept, None);
        assert_eq!(
            written(&render(&c, &kept)),
            "a.test {\n\tredir https://c.test{uri} 302\n}\n\
             b.test {\n\tredir https://c.test{uri} 302\n}\n"
        );

        // In split mode each name follows its own role.
        let now = split("b.test", "admin2.test", "pages2.test");
        let kept = remember(&three(), &now, &[], None);
        assert_eq!(
            written(&render(&now, &kept)),
            "blog.test {\n\tredir https://b.test{uri} 302\n}\n\
             admin.test {\n\tredir https://admin2.test{uri} 302\n}\n\
             pages.test {\n\tredir https://pages2.test{uri} 302\n}\n"
        );
    }

    #[test]
    fn redirects_are_302_and_rendering_twice_changes_nothing() {
        let kept = [
            old("blog.test", OldRole::Single),
            old("older.test", OldRole::Single),
            old("a.test", OldRole::Admin),
        ];
        for now in [three(), single("now.test")] {
            let clean = embedded_caddyfile(now.mode);
            // Also a file whose last line has no newline.
            for clean in [clean, clean.trim_end()] {
                let once = with_redirects(clean, &now, &kept).unwrap();
                assert_ne!(once, clean);
                for l in once.lines().filter(|l| l.contains("redir ")) {
                    assert!(l.contains(" 302 "), "{l}");
                }
                assert_eq!(with_redirects(&once, &now, &kept).unwrap(), once);
                // Without old names, exactly the first file is back.
                assert_eq!(with_redirects(&once, &now, &[]).unwrap(), clean);
            }
        }
    }

    #[test]
    fn without_old_names_the_file_stays_as_it_is() {
        for text in ["", "x", "# mine\r\n\r\nblog.test {\r\n}", "a {\n}\n\n\n"] {
            assert_eq!(with_redirects(text, &single(""), &[]).unwrap(), text);
        }
    }

    #[test]
    fn edits_of_the_owner_stay() {
        let mine = "{$PUBLIC_HOST}, www.test { # mine\r\n\trespond 403\r\n}";
        let kept = [
            old("blog.test", OldRole::Single),
            old("a.test", OldRole::Admin),
        ];
        let file = with_redirects(mine, &three(), &kept).unwrap();
        let rest: String = file
            .split_inclusive('\n')
            .filter(|l| !l.trim_end().ends_with(REDIRECT_MARK))
            .collect();
        assert_eq!(rest.trim_end(), mine);
        assert_eq!(with_redirects(&file, &three(), &[]).unwrap(), mine);

        // Taking the block away around a line of theirs would break the file.
        let edited = file.replacen(
            &format!("a.test {{ {REDIRECT_MARK}\n"),
            &format!("a.test {{ {REDIRECT_MARK}\n\tlog\n"),
            1,
        );
        let err = with_redirects(&edited, &three(), &[]).unwrap_err();
        assert!(err.to_string().contains("`log`"), "{err}");
    }

    #[test]
    fn a_portfolio_name_is_never_also_an_old_name() {
        let now = single("new.test");
        let before = [old("me.test", OldRole::Blog)];
        let kept = remember(&single("blog.test"), &now, &before, Some("Me.test"));
        assert_eq!(kept, [old("blog.test", OldRole::Single)]);
        let kept = remember(&single("blog.test"), &now, &[], Some("blog.test"));
        assert_eq!(kept, []);
    }

    #[test]
    fn a_caddyfile_without_the_public_block_is_an_error() {
        let kept = [old("blog.test", OldRole::Single)];
        for text in ["blog.test {\n}\n", "# {$PUBLIC_HOST} {\n", ""] {
            let err = with_redirects(text, &three(), &kept).unwrap_err();
            assert!(err.to_string().contains("{$PUBLIC_HOST} {"), "{err}");
        }
    }

    /// `/admin*` would redirect the admin's name to itself, and lock the owner out.
    #[test]
    fn a_site_block_shared_with_the_admin_or_the_pages_is_an_error() {
        let kept = [old("blog.test", OldRole::Single)];
        for names in [
            "{$PUBLIC_HOST}, {$ADMIN_HOST}",
            "{$PAGES_HOST:pages.test} {$PUBLIC_HOST}",
            "{$PUBLIC_HOST}, {$ADMIN_HOST:http://x}",
            "{$PUBLIC_HOST}, https://{$PAGES_HOST:x}",
            "{$PUBLIC_HOST}, Admin.test",
            "{$PUBLIC_HOST}, https://pages.test:443",
            "{$PUBLIC_HOST}, HTTPS://admin.test",
            "{$PUBLIC_HOST}, Http://{$PAGES_HOST}",
            "{$ADMIN_HOST},\n{$PUBLIC_HOST}",
        ] {
            let text = format!("{names} {{\n\trespond hi\n}}\n");
            let err = with_redirects(&text, &three(), &kept).unwrap_err();
            assert!(err.to_string().contains("of its own"), "{names}: {err}");
            // Redirects from other names go into blocks of their own.
            let other = [old("a.test", OldRole::Admin)];
            assert!(with_redirects(&text, &three(), &other).is_ok(), "{names}");
        }
        let text = "{$ADMIN_HOST} {\n}\nwww.test,\n{$PUBLIC_HOST}, my-admin.test {\n}\n";
        assert!(with_redirects(text, &three(), &kept).is_ok());
    }

    /// `fpostctl.toml` can be edited by hand; what is in it never breaks the Caddyfile.
    #[test]
    fn only_host_names_reach_the_caddyfile() {
        let now = single("blog.test");
        let file = embedded_caddyfile(now.mode);
        for bad in [
            "",
            "a.test {\n\trespond hi\n}\nb.test",
            "a.test b.test",
            "a.test{",
            "{$X}",
            "https://a.test",
            "a.test/x",
            "*.test",
            "A.test",
            "a.test#",
        ] {
            let list = [old(bad, OldRole::Blog)];
            let err = with_redirects(file, &now, &list).unwrap_err().to_string();
            assert!(err.contains("fpostctl.toml"), "{err}");
        }
        let list = [old("a.test", OldRole::Blog)];
        assert!(with_redirects(file, &single("x.test {"), &list).is_err());
        let half = Addresses {
            admin: None,
            ..three()
        };
        let err = with_redirects(file, &half, &list).unwrap_err().to_string();
        assert!(err.contains("ADMIN_HOST"), "{err}");

        // A name twice, or one in use, gives no second site block.
        let list = [
            old("a.test", OldRole::Pages),
            old("a.test", OldRole::Blog),
            old("blog.test", OldRole::Admin),
        ];
        assert_eq!(
            written(&render(&now, &list)),
            "a.test {\n\tredir https://blog.test{uri} 302\n}\n"
        );
    }
}
