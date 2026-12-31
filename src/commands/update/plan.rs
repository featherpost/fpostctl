//! What an update goes to and what it writes, computed before anything changes.

use semver::Version;

use super::Args;
use crate::address::with_current_redirects;
use crate::commands::Ctx;
use crate::commands::rollback::OFFICIAL_IMAGE;
use crate::envfile::EnvFile;
use crate::error::{CtlError, Result};
use crate::release::{self, Release};
use crate::state::CtlFile;
use crate::templates::{self, FileKind, FilePlan};
use crate::types::Channel;

/// Where the update goes.
pub(super) struct Target {
    /// What the state records and the messages show: `0.4.3`, or the image reference.
    pub(super) label: String,
    /// The image to pull.
    pub(super) image: String,
    /// `FEATHERPOST_IMAGE` for `--image`.
    pub(super) repo: Option<String>,
    /// `FEATHERPOST_VERSION` to write.
    pub(super) tag: String,
    /// The release (none for `--image`) and the tag of the running version, if it is one.
    pub(super) release: Option<(Release, Option<String>)>,
    /// The release is older than the running one (`--to` an earlier version).
    pub(super) older: bool,
}

/// What the update writes, computed before anything changes.
pub(super) struct Prepared {
    pub(super) new_env: String,
    pub(super) files: Option<FilePlan>,
    pub(super) lines: Vec<String>,
    /// Shown as warnings before the question.
    pub(super) warnings: Vec<String>,
    pub(super) diffs: Vec<String>,
}

/// Whether the owner's `caddy.d/` holds rules (`*.caddy` files).
fn has_caddy_rules(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir.join("caddy.d")).is_ok_and(|it| {
        it.flatten()
            .any(|e| e.path().extension().is_some_and(|x| x == "caddy"))
    })
}

/// A recorded version as semver (`0.4.2` or `v0.4.2`); an image reference is none.
pub(super) fn semver_of(v: &str) -> Option<Version> {
    Version::parse(v.strip_prefix('v').unwrap_or(v)).ok()
}

/// `REPO:TAG` → (`REPO`, `TAG`).
pub(super) fn split_image(image: &str) -> Result<(String, String)> {
    let bad = || {
        CtlError::Usage(t!(
            en: "--image must be REPOSITORY:TAG, such as registry.example/me/featherpost:edge, not `{image}`",
            vi: "--image phải có dạng REPOSITORY:TAG, như registry.example/me/featherpost:edge, chứ không phải `{image}`"
        ))
    };
    let (repo, tag) = image.rsplit_once(':').ok_or_else(bad)?;
    if repo.is_empty() || tag.is_empty() || tag.contains('/') || image.contains(char::is_whitespace)
    {
        return Err(bad());
    }
    Ok((repo.to_string(), tag.to_string()))
}

/// The version to go to; `None` when it is the one running (or older, without `--to`).
pub(super) fn target(
    ctx: &Ctx,
    running: &str,
    current: Option<&Version>,
    channel: Channel,
    args: &Args,
    image: Option<(String, String)>,
) -> Result<Option<Target>> {
    if let Some((repo, tag)) = image {
        let label = format!("{repo}:{tag}");
        if label == running {
            return Ok(None);
        }
        return Ok(Some(Target {
            image: label.clone(),
            label,
            repo: Some(repo),
            tag,
            release: None,
            older: false,
        }));
    }
    let releases = release::list(ctx.r)?;
    let rel = release::pick(&releases, channel, args.to.as_deref())?.clone();
    if let Some(cur) = current
        && (rel.version == *cur || (args.to.is_none() && rel.version < *cur))
    {
        return Ok(None);
    }
    let from_tag = current.map(|c| {
        releases
            .iter()
            .find(|r| r.version == *c)
            .map_or_else(|| format!("v{c}"), |r| r.tag.clone())
    });
    let v = rel.version.to_string();
    let older = current.is_some_and(|c| rel.version < *c);
    Ok(Some(Target {
        older,
        label: v.clone(),
        image: format!("{OFFICIAL_IMAGE}:{v}"),
        repo: None,
        tag: v,
        release: Some((rel, from_tag)),
    }))
}

/// Writes the redirects from the old addresses into the planned Caddyfile, if there is one.
fn keep_redirects(plan: &mut FilePlan, file: &CtlFile, env: &str) -> Result<()> {
    let env = EnvFile::parse(env);
    for f in &mut plan.files {
        if f.path.to_string_lossy().starts_with("Caddyfile") {
            f.content = with_current_redirects(&f.content, &env, file.mode, &file.old_addresses)?;
        }
    }
    Ok(())
}

/// Read what the target needs from GitHub and compute every file the update writes.
pub(super) fn prepare(ctx: &Ctx, file: &CtlFile, t: &Target, old_env: &str) -> Result<Prepared> {
    let r = ctx.r;
    let mut env = EnvFile::parse(old_env);
    let mut lines = Vec::new();
    let mut warnings = Vec::new();
    let mut diffs = Vec::new();
    let mut files = None;
    match &t.release {
        Some((rel, from_tag)) => {
            // Going back, the notes and migrations of the older release say what it added on
            // the way up: nothing of that applies.
            if t.older {
                lines.push(t!(
                    en: "Going back to {}: its release notes and migrations describe the way up, \
                         not back",
                    vi: "Đang quay về {}: ghi chú phát hành và migration của bản này dành cho \
                         lúc cập nhật lên, không áp dụng khi quay về",
                    rel.version
                ));
            } else if !rel.notes.trim().is_empty() {
                lines.push(t!(en: "Release notes:", vi: "Ghi chú phát hành:"));
                lines.extend(rel.notes.trim().lines().map(|l| format!("  {l}")));
            }
            lines.push(match from_tag {
                _ if t.older => t!(
                    en: "New migrations: none on the way back",
                    vi: "Migration mới: không có khi quay về bản cũ"
                ),
                Some(from) => {
                    let added = release::new_migrations(
                        &release::migrations_at(r, from)?,
                        &release::migrations_at(r, &rel.tag)?,
                    );
                    if added.is_empty() {
                        t!(en: "New migrations: none", vi: "Migration mới: không có")
                    } else {
                        t!(
                            en: "New migrations: {} (going back will need the snapshot)",
                            vi: "Migration mới: {} (muốn quay lại bản trước sẽ cần bản sao lưu)",
                            added.join(", ")
                        )
                    }
                }
                None => t!(
                    en: "New migrations: unknown (the running version is not a release)",
                    vi: "Migration mới: không rõ (phiên bản đang chạy không phải bản phát hành)"
                ),
            });
            let example = EnvFile::parse(&release::file_at(r, &rel.tag, "deploy/.env.example")?);
            let today = r.now().strftime("%Y-%m-%d").to_string();
            let report = env.merge_from_example(&example, &today);
            if !report.added.is_empty() {
                lines.push(t!(
                    en: "Configuration: .env +{} key(s): {}",
                    vi: "Cấu hình: .env thêm {} mục: {}",
                    report.added.len(),
                    report.added.join(", ")
                ));
            }
            if !report.obsolete.is_empty() {
                lines.push(t!(
                    en: "Configuration: kept in .env, no longer in .env.example: {}",
                    vi: "Cấu hình: vẫn giữ trong .env dù .env.example không còn: {}",
                    report.obsolete.join(", ")
                ));
            }
            env.set("FEATHERPOST_VERSION", &t.tag);
            // A previous `--image` update pointed at another image; this update is the official one.
            if env
                .get("FEATHERPOST_IMAGE")
                .is_some_and(|i| !i.is_empty() && i != OFFICIAL_IMAGE)
            {
                env.set("FEATHERPOST_IMAGE", OFFICIAL_IMAGE);
            }
            let mut plan = templates::plan(
                r,
                &rel.tag,
                file.proxy,
                file.mode,
                &file.publish,
                file.network.as_deref(),
                &templates::compose_project(&ctx.dir),
            )?;
            keep_redirects(&mut plan, file, old_env)?;
            // Releases before the caddy.d/ mount ship a Caddyfile without the import line.
            let ignores_rules = plan.files.iter().any(|f| {
                f.path.to_string_lossy().starts_with("Caddyfile")
                    && !templates::has_custom_import(&f.content)
            });
            if ignores_rules && has_caddy_rules(&ctx.dir) {
                warnings.push(t!(
                    en: "this version's Caddyfile does not read caddy.d/; your custom rules are \
                         ignored until a later release",
                    vi: "Caddyfile của phiên bản này không đọc caddy.d/; các quy tắc riêng của bạn \
                         chưa có tác dụng cho đến khi có bản phát hành sau hỗ trợ"
                ));
            }
            for f in &plan.files {
                let old = std::fs::read_to_string(ctx.dir.join(&f.path)).ok();
                if f.kind == FileKind::CreateIfMissing && old.is_some() {
                    continue;
                }
                let old = old.unwrap_or_default();
                if old != f.content {
                    diffs.push(templates::diff(
                        &f.path.display().to_string(),
                        &old,
                        &f.content,
                    ));
                }
            }
            files = Some(plan);
        }
        None => {
            lines.push(t!(
                en: "Custom image: release notes, migrations and templates are not checked; only \
                     .env changes.",
                vi: "Image riêng: không kiểm tra ghi chú phát hành, migration và các tệp mẫu; chỉ \
                     .env thay đổi."
            ));
            if let Some(repo) = &t.repo {
                env.set("FEATHERPOST_IMAGE", repo);
            }
            env.set("FEATHERPOST_VERSION", &t.tag);
        }
    }
    let new_env = env.to_string();
    if new_env != old_env {
        diffs.insert(0, templates::diff(".env", old_env, &new_env));
    }
    if diffs.is_empty() {
        lines.push(t!(
            en: "Configuration: no file changes",
            vi: "Cấu hình: không có tệp nào thay đổi"
        ));
    }
    Ok(Prepared {
        new_env,
        files,
        lines,
        warnings,
        diffs,
    })
}
