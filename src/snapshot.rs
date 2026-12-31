//! Snapshots of a blog's data and configuration under `<dir>/snapshots/<stamp>-<reason>/`.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::address;
use crate::docker::{APP, Compose};
use crate::envfile::{EnvFile, PORTFOLIO_HOST};
use crate::error::{CtlError, Result};
use crate::runner::{Cmd, Runner};
use crate::state::CtlFile;
use crate::types::{DeployMode, Proxy};
use crate::ui::Ui;

/// The throw-away container that reads and writes the data folder (owned by uid 65532).
pub const HELPER_IMAGE: &str = "alpine:3";

/// Copied while the app runs.
const FILES: &[&str] = &["media", "pages", "themes"];
/// Copied while the app is stopped.
const DB: &[&str] = &[
    "featherpost.db",
    "featherpost.db-wal",
    "featherpost.db-shm",
    "secrets",
];
const ARCHIVES: [&str; 2] = ["files.tar.gz", "db.tar.gz"];
/// Moves every entry of `$1` (dot files too) into `$2`, then fails unless `$1` is empty.
const MOVE_SCRIPT: &str = "set -e; for f in \"$1\"/* \"$1\"/.[!.]* \"$1\"/..?*; do \
     if [ -e \"$f\" ] || [ -L \"$f\" ]; then mv \"$f\" \"$2\"/; fi; done; \
     [ -z \"$(ls -A \"$1\")\" ] || exit 81";
/// How [`MOVE_SCRIPT`] exits when `$1` is not empty.
const MOVE_NOT_EMPTY: i32 = 81;
/// Unpacks both archives into `/data`, refusing to if anything is still there.
const UNPACK_SCRIPT: &str = "set -e; [ -z \"$(ls -A /data)\" ] || exit 82; \
     tar -xzpf /in/files.tar.gz -C /data; tar -xzpf /in/db.tar.gz -C /data";
/// How [`UNPACK_SCRIPT`] exits when `/data` is not empty.
const UNPACK_NOT_EMPTY: i32 = 82;
/// The reason of the folders a restore (`restore`, `rollback`, an update that rolls back)
/// moves the current data into.
const ASIDE_REASON: &str = "before-restore";
/// The same folders as named up to 0.1.0-rc.2, still recognised.
const OLD_ASIDE_REASON: &str = "before-rollback";

fn is_aside(reason: &str) -> bool {
    reason == ASIDE_REASON || reason == OLD_ASIDE_REASON
}

/// One snapshot folder.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Snapshot {
    /// `<yyyymmdd-hhmmss>-<reason>`.
    pub name: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub reason: String,
}

fn stamp(r: &dyn Runner) -> String {
    r.now().strftime("%Y%m%d-%H%M%S").to_string()
}

/// The reason of a folder named `<yyyymmdd-hhmmss>-<reason>`.
fn reason_of(name: &str) -> Option<&str> {
    let (head, reason) = (name.get(..16)?, name.get(16..)?);
    let b = head.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    (digits(0..8) && b[8] == b'-' && digits(9..15) && b[15] == b'-' && !reason.is_empty())
        .then_some(reason)
}

/// `host:container[:ro]` for `docker run -v`.
fn mount(host: &Path, at: &str, read_only: bool) -> Result<String> {
    let h = host.display().to_string();
    if h.contains(':') {
        return Err(CtlError::Usage(t!(
            en: "{h} cannot be mounted into a container: the path contains ':'",
            vi: "không gắn được {h} vào container: đường dẫn có dấu ':'"
        )));
    }
    Ok(format!("{h}:{at}{}", if read_only { ":ro" } else { "" }))
}

/// `docker run --rm -v … <helper> <command…>`; a non-zero exit fails with `failed` (such as
/// `moving failed`, in the current language) and what it printed, or what the exit codes of the
/// scripts above mean.
fn helper(r: &dyn Runner, mounts: &[String], command: &[&str], failed: &str) -> Result<String> {
    let mut args = vec!["run".to_string(), "--rm".to_string()];
    for m in mounts {
        args.push("-v".into());
        args.push(m.clone());
    }
    args.push(HELPER_IMAGE.into());
    args.extend(command.iter().map(|a| a.to_string()));
    let out = r.run(&Cmd {
        program: "docker".into(),
        args,
    })?;
    let reason = match out.code {
        0 => return Ok(out.stdout),
        MOVE_NOT_EMPTY => t!(
            en: "the data folder is not empty after the move",
            vi: "thư mục dữ liệu vẫn còn tệp sau khi chuyển"
        ),
        UNPACK_NOT_EMPTY => t!(
            en: "the data folder is not empty; not unpacking over it",
            vi: "thư mục dữ liệu không trống, nên không giải nén đè lên"
        ),
        _ => out.stderr.trim().to_string(),
    };
    Err(CtlError::Failed(t!(
        en: "{failed} (exit {}): {reason}",
        vi: "{failed} (mã thoát {}): {reason}",
        out.code
    )))
}

/// The archive the helper container wrote must be in the folder on this machine. When Docker
/// runs in a VM that does not share the folder (Colima on a Mac, outside the home folder), the container writes into the VM and the snapshot would be empty here.
fn archive_here(dir: &Path, path: &Path, archive: &str) -> Result<()> {
    if path.join(archive).is_file() {
        return Ok(());
    }
    Err(CtlError::Failed(t!(
        en: "the helper container wrote {archive}, but it is not in {} on this machine: Docker does \
             not share {} with this machine. Docker in a VM (Colima or Docker Desktop on a Mac) sees \
             only the folders it shares, Colima only your home folder by default: put the deployment \
             there (`--dir ~/featherpost`) or share the folder in Docker's settings",
        vi: "container phụ đã ghi {archive}, nhưng tệp này không có trong {} trên máy này: Docker \
             không dùng chung thư mục {} với máy này. Docker chạy trong máy ảo (Colima hoặc Docker \
             Desktop trên Mac) chỉ thấy các thư mục được chia sẻ, riêng Colima mặc định chỉ thấy thư \
             mục cá nhân của bạn: hãy đặt thư mục cài đặt ở đó (`--dir ~/featherpost`) hoặc chia sẻ \
             thư mục này trong phần cài đặt của Docker",
        path.display(),
        dir.display()
    )))
}

/// Shell that sets `$@` to the members present in the current folder.
fn present(members: &[&str]) -> String {
    format!(
        "set --; for f in {}; do if [ -e \"$f\" ]; then set -- \"$@\" \"$f\"; fi; done",
        members.join(" ")
    )
}

/// Archive the members present in `/data` to `/out/<archive>`, owned like `/out` and readable
/// by that owner only (it holds the database and `secrets/`). It is written as
/// `<archive>.part` and renamed only once complete. With no member, write an empty archive
/// (two zero blocks) by hand: busybox tar refuses to.
fn tar_script(archive: &str, members: &[&str]) -> String {
    let part = format!("/out/{archive}.part");
    format!(
        "umask 077; set -e; cd /data; {}; if [ $# -eq 0 ]; then head -c 1024 /dev/zero | gzip -c > {part}; \
         else tar -czf {part} \"$@\"; fi; chown \"$(stat -c %u:%g /out)\" {part}; \
         mv {part} /out/{archive}",
        present(members)
    )
}

/// Remove `snapshots/<name>` through the helper container: what it holds may belong to root
/// or to the app's user.
fn remove_snapshot(r: &dyn Runner, dir: &Path, name: &str) -> Result<()> {
    let root = std::path::absolute(dir)?.join("snapshots");
    let target = format!("/s/{name}");
    let removed = helper(
        r,
        &[mount(&root, "/s", false)?],
        &["rm", "-rf", &target],
        &t!(en: "removing failed", vi: "lệnh xóa bị lỗi"),
    )
    .map(drop);
    // When Docker does not share the folder, the helper removed its copy in the VM: the
    // empty folder here is ours to remove (`remove_dir` touches nothing that is not empty).
    let _ = fs::remove_dir(root.join(name));
    removed
}

/// Total size of the files under `path` (what cannot be read counts as nothing).
fn size_of(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .map(|it| it.flatten().map(|e| size_of(&e.path())).sum())
        .unwrap_or(0)
}

/// Create the folder `path` (and its missing parents) readable by its owner only.
pub(crate) fn private_dir(path: &Path, recursive: bool) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(recursive)
        .mode(0o700)
        .create(path)
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    if src.is_dir() {
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
    } else {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, dst)?;
    }
    Ok(())
}

/// A relative path inside the deployment folder, or `None` (absolute, or leaving it).
fn inside(raw: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in Path::new(raw).components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// The Caddyfile the Compose file mounts with this `.env`.
pub(crate) fn caddyfile_in(env: &EnvFile) -> String {
    env.get("CADDYFILE")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "./Caddyfile.split".into())
}

/// What phase 3 copies: `.env`, `docker-compose.yml`, and with Caddy as the proxy the
/// Caddyfile in use and `caddy.d/`.
fn config_files(dir: &Path, ui: &mut Ui) -> Vec<PathBuf> {
    let mut files = vec![PathBuf::from(".env"), PathBuf::from("docker-compose.yml")];
    let proxy = CtlFile::load(dir).ok().flatten().map(|f| f.proxy);
    if proxy == Some(Proxy::Caddy) {
        let env = fs::read_to_string(dir.join(".env")).unwrap_or_default();
        let raw = caddyfile_in(&EnvFile::parse(&env));
        match inside(&raw) {
            Some(p) => files.push(p),
            None => ui.warn(&t!(
                en: "CADDYFILE={raw} is outside the deployment folder; it is not in the snapshot",
                vi: "CADDYFILE={raw} nằm ngoài thư mục cài đặt; tệp này không có trong bản sao lưu"
            )),
        }
        files.push(PathBuf::from("caddy.d"));
    }
    files.retain(|f| dir.join(f).exists());
    files
}

/// Take a snapshot in three phases: the files while the app runs, the database with the app
/// stopped (it starts again whatever happens), then the configuration.
pub fn create(
    c: &Compose,
    dir: &Path,
    data_path: &Path,
    reason: &str,
    ui: &mut Ui,
) -> Result<Snapshot> {
    let plain = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.');
    if reason.is_empty() || reason.starts_with('.') || !reason.chars().all(plain) {
        return Err(CtlError::Usage(t!(
            en: "snapshot reason `{reason}`: use letters, digits, '-', '_' and '.'",
            vi: "lý do `{reason}` của bản sao lưu: chỉ dùng chữ cái không dấu, chữ số, '-', '_' và '.'"
        )));
    }
    let dir = std::path::absolute(dir)?;
    let data = std::path::absolute(data_path)?;
    let name = format!("{}-{reason}", stamp(c.r));
    let root = dir.join("snapshots");
    private_dir(&root, true)?;
    let path = root.join(&name);
    match private_dir(&path, false) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(CtlError::Failed(t!(
                en: "snapshot {name} already exists",
                vi: "đã tồn tại bản sao lưu tên {name}"
            )));
        }
        other => other?,
    }
    if let Err(err) = phases(c, &dir, &data, &path, ui) {
        // The folder is new and ours. Its archives never got their final names, so it cannot
        // be mistaken for a snapshot even if this removal fails.
        if let Err(rm) = remove_snapshot(c.r, &dir, &name) {
            ui.warn(&t!(
                en: "could not remove the incomplete snapshot {}: {rm}",
                vi: "không xóa được bản sao lưu dở dang {}: {rm}",
                path.display()
            ));
        }
        return Err(err);
    }
    Ok(Snapshot {
        bytes: size_of(&path),
        name,
        path,
        reason: reason.to_string(),
    })
}

fn phases(c: &Compose, dir: &Path, data: &Path, path: &Path, ui: &mut Ui) -> Result<()> {
    let mounts = [mount(data, "/data", true)?, mount(path, "/out", false)?];

    let step = ui.step_start(&t!(
        en: "Copying media, pages and themes",
        vi: "Đang chép media, trang và giao diện"
    ));
    let script = tar_script(ARCHIVES[0], FILES);
    let failed = t!(en: "copying the files failed", vi: "không chép được các tệp");
    if let Err(err) = helper(c.r, &mounts, &["sh", "-c", &script], &failed) {
        ui.step_fail(step, "");
        return Err(err);
    }
    if let Err(err) = archive_here(dir, path, ARCHIVES[0]) {
        ui.step_fail(step, "");
        return Err(err);
    }
    ui.step_ok(step, "");

    let step = ui.step_start(&t!(
        en: "Copying the database (app stopped)",
        vi: "Đang chép cơ sở dữ liệu (app tạm dừng)"
    ));
    if let Err(err) = c.stop(APP) {
        let _ = c.start(APP);
        ui.step_fail(step, "");
        return Err(err);
    }
    let script = tar_script(ARCHIVES[1], DB);
    let failed = t!(en: "copying the database failed", vi: "không chép được cơ sở dữ liệu");
    let archived = helper(c.r, &mounts, &["sh", "-c", &script], &failed);
    // The app starts again whatever happened to the archive.
    let started = c.start(APP);
    let failure = match (archived, started) {
        (Ok(_), Ok(())) => None,
        (Err(a), Ok(())) => Some(a),
        (Ok(_), Err(s)) => Some(CtlError::Failed(t!(
            en: "the database was copied but the app did not start again: {s}",
            vi: "đã chép xong cơ sở dữ liệu nhưng app không bật lại được: {s}"
        ))),
        (Err(a), Err(s)) => Some(CtlError::Failed(t!(
            en: "{a}; the app did not start again either: {s}",
            vi: "{a}; app cũng không bật lại được: {s}"
        ))),
    };
    if let Some(err) = failure.or_else(|| archive_here(dir, path, ARCHIVES[1]).err()) {
        ui.step_fail(step, "");
        return Err(err);
    }
    ui.step_ok(step, "");

    let step = ui.step_start(&t!(
        en: "Copying the configuration",
        vi: "Đang chép cấu hình"
    ));
    let cfg = path.join("config");
    let copied = config_files(dir, ui)
        .iter()
        .try_for_each(|f| copy_tree(&dir.join(f), &cfg.join(f)));
    if let Err(err) = copied {
        ui.step_fail(step, "");
        return Err(err);
    }
    ui.step_ok(step, "");
    Ok(())
}

/// The folders under `snapshots/` named `<yyyymmdd-hhmmss>-<reason>`: (path, name, reason).
fn named_folders(dir: &Path) -> Result<Vec<(PathBuf, String, String)>> {
    let entries = match fs::read_dir(dir.join("snapshots")) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for e in entries {
        let e = e?;
        if !e.file_type()?.is_dir() {
            continue;
        }
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if let Some(reason) = reason_of(&name).map(str::to_string) {
            out.push((e.path(), name, reason));
        }
    }
    out.sort_by(|a, b| b.1.cmp(&a.1));
    Ok(out)
}

/// The complete snapshots (both archives under their final names), newest first. Folders a
/// restore moved data into are not snapshots: see [`list_aside`].
pub fn list(dir: &Path) -> Result<Vec<Snapshot>> {
    Ok(named_folders(dir)?
        .into_iter()
        .filter(|(path, _, reason)| {
            !is_aside(reason) && ARCHIVES.iter().all(|a| path.join(a).is_file())
        })
        .map(|(path, name, reason)| Snapshot {
            bytes: size_of(&path),
            path,
            name,
            reason,
        })
        .collect())
}

/// The `<stamp>-before-restore` folders (`-before-rollback` before 0.1.0-rc.3) a restore
/// moved data into, newest first.
pub fn list_aside(dir: &Path) -> Result<Vec<PathBuf>> {
    Ok(named_folders(dir)?
        .into_iter()
        .filter(|(_, _, reason)| is_aside(reason))
        .map(|(path, _, _)| path)
        .collect())
}

/// Remove a folder of [`list_aside`], through the helper container (the data in it belongs to
/// the app's user).
pub fn remove_aside(r: &dyn Runner, dir: &Path, folder: &Path) -> Result<()> {
    let name = folder
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| list_aside(dir).is_ok_and(|l| l.iter().any(|p| p.ends_with(n))))
        .ok_or_else(|| {
            CtlError::Failed(t!(
                en: "{} is not data moved aside",
                vi: "{} không phải dữ liệu được cất riêng khi khôi phục",
                folder.display()
            ))
        })?;
    remove_snapshot(r, dir, &name).map_err(|e| {
        CtlError::Failed(t!(
            en: "cannot remove {}: {e}",
            vi: "không xóa được {}: {e}",
            folder.display()
        ))
    })
}

/// Remove all but the `keep` newest snapshots, through the helper container. The names in
/// `protect` (the snapshot just made, the last update's) are never removed and do not count
/// toward `keep`, nor is any folder of [`list_aside`]. Returns the names removed, newest first.
pub fn prune(r: &dyn Runner, dir: &Path, keep: u32, protect: &[&str]) -> Result<Vec<String>> {
    let mut kept = 0;
    let mut removed = Vec::new();
    for s in list(dir)? {
        if protect.contains(&s.name.as_str()) {
            continue;
        }
        if kept < keep {
            kept += 1;
            continue;
        }
        remove_snapshot(r, dir, &s.name).map_err(|e| {
            CtlError::Failed(t!(
                en: "cannot remove snapshot {}: {e}",
                vi: "không xóa được bản sao lưu {}: {e}",
                s.path.display()
            ))
        })?;
        removed.push(s.name);
    }
    Ok(removed)
}

/// Put a snapshot's data back: stop the app, move the current data aside into
/// `snapshots/<stamp>-before-restore/data/`, unpack, start and wait for health. Once the data
/// is moved nothing is ever deleted: a failure names both folders. The configuration is the
/// caller's (see `rollback::put_back_snapshot`), so the container can be recreated first.
pub fn restore(
    c: &Compose,
    dir: &Path,
    data_path: &Path,
    snap: &Snapshot,
    ui: &mut Ui,
) -> Result<()> {
    for a in ARCHIVES {
        if !snap.path.join(a).is_file() {
            return Err(CtlError::Failed(t!(
                en: "snapshot {} is incomplete: {a} is missing",
                vi: "bản sao lưu {} không đầy đủ: thiếu {a}",
                snap.name
            )));
        }
    }
    // Canonical paths: a symlink or `..` in DATA_PATH must not hide the data from the move.
    let dir = fs::canonicalize(dir)?;
    let data = fs::canonicalize(data_path)?;
    let snap_path = fs::canonicalize(&snap.path)?;
    if dir.starts_with(&data) {
        return Err(CtlError::Usage(t!(
            en: "the data folder {} holds the deployment folder; restore cannot move it aside",
            vi: "thư mục dữ liệu {} chứa cả thư mục cài đặt, nên không thể cất riêng dữ liệu hiện tại để khôi phục",
            data.display()
        )));
    }
    let aside_rel = PathBuf::from("snapshots").join(format!("{}-{ASIDE_REASON}", stamp(c.r)));
    let aside_root = dir.join(&aside_rel);
    let aside = aside_root.join("data");

    // Every mount is checked before anything changes.
    let (move_mounts, src, dst) = match data.strip_prefix(&dir) {
        // Same mount for both ends, so `mv` renames instead of copying.
        Ok(rel) => (
            vec![mount(&dir, "/w", false)?],
            format!("/w/{}", rel.display()),
            format!("/w/{}/data", aside_rel.display()),
        ),
        Err(_) => (
            vec![
                mount(&data, "/data", false)?,
                mount(&aside, "/aside", false)?,
            ],
            "/data".to_string(),
            "/aside".to_string(),
        ),
    };
    let unpack_mounts = [
        mount(&data, "/data", false)?,
        mount(&snap_path, "/in", true)?,
    ];

    private_dir(&dir.join("snapshots"), true)?;
    private_dir(&aside_root, false).map_err(|e| {
        CtlError::Failed(t!(
            en: "cannot create {}: {e}",
            vi: "không tạo được {}: {e}",
            aside_root.display()
        ))
    })?;
    private_dir(&aside, false)?;

    let step = ui.step_start(&t!(en: "Stopping the app", vi: "Đang dừng app"));
    if let Err(err) = c.stop(APP) {
        ui.step_fail(step, "");
        let _ = c.start(APP);
        let _ = fs::remove_dir(&aside).and_then(|()| fs::remove_dir(&aside_root));
        return Err(err);
    }
    ui.step_ok(step, "");

    // In the current language: `failed` is a clause that the reason follows, `tail` a whole
    // sentence.
    let stopped = t!(
        en: " The app is left stopped.",
        vi: " App đang dừng và chưa được bật lại."
    );
    let recover = |failed: &str, err: CtlError, partial: bool, tail: &str| {
        let partial = if partial {
            t!(
                en: " (part of it may still be in {})",
                vi: " (một phần có thể vẫn còn trong {})",
                data.display()
            )
        } else {
            String::new()
        };
        t!(
            en: "{failed}: {err}\nNothing was deleted. The data that was in \
                 place is in {}{partial}; the snapshot is in {}.{tail}",
            vi: "{failed}: {err}\nKhông có gì bị xóa. Dữ liệu trước đó nằm trong {}{partial}; bản \
                 sao lưu nằm trong {}.{tail}",
            aside.display(),
            snap_path.display(),
        )
    };

    let step = ui.step_start(&t!(
        en: "Moving the current data aside",
        vi: "Đang cất riêng dữ liệu hiện tại"
    ));
    let args = ["sh", "-c", MOVE_SCRIPT, "sh", &src, &dst];
    let failed = t!(en: "moving failed", vi: "lệnh chuyển dữ liệu bị lỗi");
    if let Err(err) = helper(c.r, &move_mounts, &args, &failed) {
        ui.step_fail(step, "");
        let failed = t!(
            en: "restore failed while moving the current data aside",
            vi: "khôi phục không thành công khi cất riêng dữ liệu hiện tại"
        );
        let msg = recover(&failed, err, true, &stopped);
        return Err(CtlError::AppStopped(msg));
    }
    ui.step_ok(step, &aside.display().to_string());

    let step = ui.step_start(&t!(
        en: "Unpacking snapshot {}",
        vi: "Đang giải nén bản sao lưu {}",
        snap.name
    ));
    let args = ["sh", "-c", UNPACK_SCRIPT];
    let failed = t!(en: "unpacking failed", vi: "lệnh giải nén bị lỗi");
    if let Err(err) = helper(c.r, &unpack_mounts, &args, &failed) {
        ui.step_fail(step, "");
        let failed = t!(
            en: "restore failed while unpacking the snapshot",
            vi: "khôi phục không thành công khi giải nén bản sao lưu"
        );
        let msg = recover(&failed, err, false, &stopped);
        return Err(CtlError::AppStopped(msg));
    }
    ui.step_ok(step, "");

    let step = ui.step_start(&t!(en: "Starting the app", vi: "Đang bật app"));
    if let Err(err) = c.start(APP) {
        ui.step_fail(step, "");
        let failed = t!(
            en: "restore failed while starting the app",
            vi: "khôi phục không thành công khi bật app"
        );
        let tail = t!(
            en: " The app did not start; the blog is probably down.",
            vi: " App không bật lên được; nhiều khả năng blog đang không vào được."
        );
        let msg = recover(&failed, err, false, &tail);
        return Err(CtlError::AppStopped(msg));
    }
    ui.step_ok(step, "");
    c.wait_healthy(APP, ui).map_err(|err| {
        let failed = t!(
            en: "restore failed while waiting for the app",
            vi: "khôi phục không thành công khi chờ app chạy tốt"
        );
        CtlError::Failed(recover(&failed, err, false, ""))
    })
}

/// The owner's own Caddy snippets: copied into a snapshot, never put back.
const OWNER_CADDY: &str = "caddy.d";

/// The keys of `.env` that say where the blog answers.
const ADDRESS_KEYS: [&str; 6] = [
    "DEPLOY_MODE",
    "PUBLIC_HOST",
    "ADMIN_HOST",
    "PAGES_HOST",
    PORTFOLIO_HOST,
    "CADDYFILE",
];

/// What the operator should know once [`put_back_config_here`] is done.
#[derive(Default)]
pub(crate) struct PutBack {
    /// The snapshot had other addresses, which were not put back.
    kept_addresses: bool,
    /// Why the snapshot's Caddyfile did not get today's redirects.
    warning: Option<String>,
}

impl PutBack {
    /// Prints it; not while a step is running.
    pub(crate) fn tell(&self, ui: &mut Ui) {
        if self.kept_addresses {
            ui.info(&t!(
                en: "The blog keeps its current addresses: the older ones in the snapshot were not brought back.",
                vi: "Blog giữ các tên miền hiện tại: tên miền cũ trong bản sao lưu không được đưa trở lại."
            ));
        }
        if let Some(warning) = &self.warning {
            ui.warn(warning);
        }
    }
}

/// Which Caddyfile the blog gets when the saved one cannot take the redirects.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Fallback {
    /// The one in the deployment folder: it has today's redirects.
    Current,
    /// The saved one, unchanged: an update that failed has replaced the one in the folder, and
    /// the saved one was live just before it.
    Saved,
}

/// Put the configuration saved under `src` (a snapshot's `config/`) back into `dir`, but keep
/// today's addresses: `fpostctl.toml` (`file`) holds the mode and the old names, and no
/// snapshot brings those back. The bundled Caddy's file gets today's redirects, or what
/// `fallback` says.
pub(crate) fn put_back_config_here(
    src: &Path,
    dir: &Path,
    file: &CtlFile,
    fallback: Fallback,
) -> Result<PutBack> {
    let mut done = PutBack::default();
    // Everything is worked out before the first file is written.
    let mut instead = Vec::new();
    let Some(today) = read_if_there(&dir.join(".env"))? else {
        put_back_config(src, dir, Path::new(""), &instead)?;
        return Ok(done);
    };
    let today = EnvFile::parse(&today);
    if let Some(env) = env_with_current_addresses(src, &today, file.mode)? {
        done.kept_addresses = true;
        instead.push((PathBuf::from(".env"), Some(env)));
    }
    if file.proxy == Proxy::Caddy
        && let Some(rel) = inside(&caddyfile_in(&today))
        && src.join(&rel).is_file()
    {
        let saved = src.join(&rel);
        let text = fs::read_to_string(&saved)
            .map_err(CtlError::from)
            .and_then(|t| {
                address::with_current_redirects(&t, &today, file.mode, &file.old_addresses)
            });
        match text {
            Ok(text) => instead.push((rel, Some(text))),
            // Nothing to redirect: the saved file is as good as it was.
            Err(_) if address::old_in_use(&file.old_addresses, &today).is_empty() => {}
            // Without any Caddyfile the proxy would not start at all.
            Err(err) if fallback == Fallback::Current && dir.join(&rel).is_file() => {
                let (name, saved) = (rel.display(), saved.display());
                done.warning = Some(t!(
                    en: "the snapshot's {name} cannot take the redirects from the old addresses, so the current {name} stays: {err}. The snapshot's file is {saved}",
                    vi: "không thêm được phần chuyển hướng từ tên miền cũ vào {name} trong bản sao lưu, nên giữ {name} hiện tại: {err}. Tệp trong bản sao lưu nằm ở {saved}"
                ));
                instead.push((rel, None));
            }
            Err(err) => {
                let name = rel.display();
                done.warning = Some(t!(
                    en: "the snapshot's {name} was put back without the redirects from the old addresses: {err}",
                    vi: "{name} trong bản sao lưu được đưa trở lại nhưng thiếu phần chuyển hướng từ tên miền cũ: {err}"
                ));
            }
        }
    }
    put_back_config(src, dir, Path::new(""), &instead)?;
    Ok(done)
}

/// Whether [`put_back_config_here`] would keep addresses that differ from the saved ones.
pub(crate) fn keeps_addresses(src: &Path, dir: &Path, mode: DeployMode) -> Result<bool> {
    let Some(today) = read_if_there(&dir.join(".env"))? else {
        return Ok(false);
    };
    let env = env_with_current_addresses(src, &EnvFile::parse(&today), mode)?;
    Ok(env.is_some())
}

/// The `.env` saved under `src` with the addresses of `today`; `None` when it has them already
/// or there is none.
fn env_with_current_addresses(
    src: &Path,
    today: &EnvFile,
    mode: DeployMode,
) -> Result<Option<String>> {
    let Some(saved) = read_if_there(&src.join(".env"))? else {
        return Ok(None);
    };
    let mut env = EnvFile::parse(&saved);
    Ok(keep_addresses(&mut env, today, mode).then(|| env.to_string()))
}

/// The text of a file, or `None` when there is none.
fn read_if_there(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(crate::files::cannot_read(path, &e)),
    }
}

/// Give `env` the addresses of `today` where it has others; whether it had any. An empty value
/// is the same as none.
fn keep_addresses(env: &mut EnvFile, today: &EnvFile, mode: DeployMode) -> bool {
    let mut changed = false;
    for key in ADDRESS_KEYS {
        let value = |e: &EnvFile| e.get(key).filter(|v| !v.is_empty());
        let (saved, now) = (value(env), value(today));
        let same = match key {
            // Two ways to write one path are the same file.
            "CADDYFILE" => {
                let (saved, now) = (caddyfile_in(env), caddyfile_in(today));
                saved == now || inside(&saved).is_some_and(|p| Some(p) == inside(&now))
            }
            // An update copies the sample hosts of a release into a `.env` without them. In
            // single mode they mean nothing, and are not an address to keep.
            "ADMIN_HOST" | "PAGES_HOST" if mode == DeployMode::Single && saved.is_none() => true,
            _ => saved == now,
        };
        if same {
            continue;
        }
        match now {
            Some(value) => env.set(key, &value),
            None => env.remove(key),
        }
        changed = true;
    }
    changed
}

/// Copy the files under `config/` back to the deployment folder (write then rename): `.env`,
/// the Compose file and the Caddyfile. `caddy.d/` belongs to the owner and is left alone, as
/// are files the snapshot does not hold. A path in `instead` gets that text, or with `None`
/// stays as it is in the deployment folder.
fn put_back_config(
    src: &Path,
    dir: &Path,
    rel: &Path,
    instead: &[(PathBuf, Option<String>)],
) -> Result<()> {
    let here = src.join(rel);
    if !here.exists() {
        return Ok(());
    }
    for e in fs::read_dir(&here)? {
        let e = e?;
        if rel.as_os_str().is_empty() && e.file_name() == OWNER_CADDY {
            continue;
        }
        let rel = rel.join(e.file_name());
        if e.file_type()?.is_dir() {
            put_back_config(src, dir, &rel, instead)?;
            continue;
        }
        let text = match instead.iter().find(|(path, _)| *path == rel) {
            Some((_, None)) => continue,
            Some((_, text)) => text.as_deref(),
            None => None,
        };
        let dest = dir.join(&rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        // With the mode of the saved file.
        let mode =
            std::os::unix::fs::PermissionsExt::mode(&e.path().metadata()?.permissions()) & 0o7777;
        let bytes = match text {
            Some(text) => text.as_bytes().to_vec(),
            None => fs::read(e.path())?,
        };
        crate::files::replace(&dest, &bytes, Some(mode))?;
    }
    Ok(())
}

/// What a snapshot copies, measured in the helper container (`du -sk`).
pub fn bytes_to_copy(r: &dyn Runner, data_path: &Path) -> Result<u64> {
    let data = std::path::absolute(data_path)?;
    let mut members = FILES.to_vec();
    members.extend_from_slice(DB);
    let script = format!(
        "cd /data; {}; if [ $# -eq 0 ]; then echo 0; else du -sk \"$@\" | awk '{{s+=$1}} END {{print s}}'; fi",
        present(&members)
    );
    let mounts = [mount(&data, "/data", true)?];
    let failed = t!(
        en: "measuring the data failed",
        vi: "không đo được dung lượng dữ liệu"
    );
    let out = helper(r, &mounts, &["sh", "-c", &script], &failed)?;
    out.trim().parse::<u64>().map(|k| k * 1024).map_err(|_| {
        CtlError::Failed(t!(
            en: "cannot read the data size from `{}`",
            vi: "không đọc được dung lượng dữ liệu từ `{}`",
            out.trim()
        ))
    })
}

/// Free space where snapshots go, measured in the helper container (`df -k`).
pub fn free_bytes(r: &dyn Runner, dir: &Path) -> Result<u64> {
    let root = std::path::absolute(dir)?.join("snapshots");
    fs::create_dir_all(&root)?;
    let mounts = [mount(&root, "/s", true)?];
    let failed = t!(
        en: "measuring free space failed",
        vi: "không đo được chỗ trống trên ổ đĩa"
    );
    let out = helper(r, &mounts, &["df", "-Pk", "/s"], &failed)?;
    out.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .and_then(|l| l.split_whitespace().nth(3))
        .and_then(|v| v.parse::<u64>().ok())
        .map(|k| k * 1024)
        .ok_or_else(|| {
            CtlError::Failed(t!(
                en: "cannot read free space from `{}`",
                vi: "không đọc được chỗ trống trên ổ đĩa từ `{}`",
                out.trim()
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::Out;
    use crate::runner::fake::FakeRunner;
    use crate::ui::Mode;
    use std::fs;

    fn ok(stdout: &str) -> Out {
        Out {
            code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    fn fail(stderr: &str) -> Out {
        Out {
            code: 1,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    /// A deployment folder (proxy: caddy) with its configuration files and a data folder
    /// inside it. The path is canonical, as `restore` sees it.
    fn deployment() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(
            dir.join(".env"),
            "CADDYFILE=./Caddyfile.split\nSESSION_SECRET=s\n",
        )
        .unwrap();
        fs::write(
            dir.join("fpostctl.toml"),
            "proxy = \"caddy\"\nmode = \"split\"\nchannel = \"stable\"\n",
        )
        .unwrap();
        fs::write(dir.join("docker-compose.yml"), "services: {}\n").unwrap();
        fs::write(dir.join("Caddyfile.split"), "blog.example {}\n").unwrap();
        fs::write(dir.join("Caddyfile.single"), "unused\n").unwrap();
        fs::create_dir_all(dir.join("caddy.d")).unwrap();
        fs::write(dir.join("caddy.d/site.caddy"), "# mine\n").unwrap();
        (tmp, dir, data)
    }

    fn compose_prefix(dir: &Path, sub: &str) -> String {
        format!("docker compose --project-directory {} {sub}", dir.display())
    }

    /// The calls that matter for ordering, as short labels.
    fn labels(r: &FakeRunner) -> Vec<&'static str> {
        r.calls()
            .iter()
            .filter_map(|c| {
                if c.starts_with("docker run")
                    && c.contains("tar -czf")
                    && c.contains("files.tar.gz")
                {
                    Some("tar files")
                } else if c.starts_with("docker run")
                    && c.contains("tar -czf")
                    && c.contains("db.tar.gz")
                {
                    Some("tar db")
                } else if c.starts_with("docker run") && c.contains(" rm -rf ") {
                    Some("rm")
                } else if c.starts_with("docker run") && c.contains("mv ") {
                    Some("move aside")
                } else if c.starts_with("docker run") && c.contains("tar -xzpf") {
                    Some("unpack")
                } else if c.ends_with(" stop featherpost") {
                    Some("stop")
                } else if c.ends_with(" start featherpost") {
                    Some("start")
                } else if c.contains(" ps --all ") {
                    Some("ps")
                } else {
                    None
                }
            })
            .collect()
    }

    fn healthy(r: &FakeRunner, dir: &Path) {
        r.on(
            &compose_prefix(dir, "ps"),
            ok("{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n"),
        );
    }

    fn rm_call(dir: &Path, name: &str) -> String {
        format!(
            "docker run --rm -v {}/snapshots:/s alpine:3 rm -rf /s/{name}",
            dir.display()
        )
    }

    #[test]
    fn snapshot_runs_phases_in_order_and_restarts_app() {
        let (_tmp, dir, data) = deployment();
        let r = FakeRunner::new();
        r.on("docker", ok(""));
        let c = Compose::new(&r, &dir);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let snap = create(&c, &dir, &data, "before-update", &mut ui).unwrap();

        assert_eq!(labels(&r), vec!["tar files", "stop", "tar db", "start"]);
        assert_eq!(snap.name, "20261214-114500-before-update");
        assert_eq!(snap.reason, "before-update");
        assert_eq!(
            snap.path,
            dir.join("snapshots/20261214-114500-before-update")
        );

        let calls = r.calls();
        let files = calls.iter().find(|c| c.contains("files.tar.gz")).unwrap();
        assert!(
            files.contains(&format!("-v {}:/data:ro", data.display())),
            "{files}"
        );
        assert!(
            files.contains(&format!("-v {}:/out", snap.path.display())),
            "{files}"
        );
        assert!(files.contains(" alpine:3 "), "{files}");
        assert!(files.contains("media pages themes"), "{files}");
        // Busybox tar refuses an empty archive: a blog with none of the members still gets a
        // valid (empty) one.
        assert!(!files.contains("-T /dev/null"), "{files}");
        assert!(
            files.contains("head -c 1024 /dev/zero | gzip -c > /out/files.tar.gz.part"),
            "{files}"
        );
        // Written under a temporary name, renamed into place only at the end.
        assert!(files.contains("tar -czf /out/files.tar.gz.part"), "{files}");
        assert!(
            files.ends_with("; mv /out/files.tar.gz.part /out/files.tar.gz"),
            "{files}"
        );
        let db = calls.iter().find(|c| c.contains("db.tar.gz")).unwrap();
        assert!(
            db.contains("featherpost.db featherpost.db-wal featherpost.db-shm secrets"),
            "{db}"
        );
        assert!(
            db.ends_with("; mv /out/db.tar.gz.part /out/db.tar.gz"),
            "{db}"
        );

        let cfg = snap.path.join("config");
        assert_eq!(
            fs::read(cfg.join(".env")).unwrap(),
            fs::read(dir.join(".env")).unwrap()
        );
        assert!(cfg.join("docker-compose.yml").is_file());
        assert!(cfg.join("Caddyfile.split").is_file());
        assert!(!cfg.join("Caddyfile.single").exists());
        assert!(!cfg.join("fpostctl.toml").exists());
        assert_eq!(
            fs::read_to_string(cfg.join("caddy.d/site.caddy")).unwrap(),
            "# mine\n"
        );
        let expected: u64 = [
            ".env",
            "docker-compose.yml",
            "Caddyfile.split",
            "caddy.d/site.caddy",
        ]
        .iter()
        .map(|f| fs::metadata(dir.join(f)).unwrap().len())
        .sum();
        assert_eq!(snap.bytes, expected);
    }

    fn mode_of(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn snapshots_are_private_to_the_owner() {
        let (_tmp, dir, data) = deployment();
        let r = FakeRunner::new();
        r.on("docker", ok(""));
        let c = Compose::new(&r, &dir);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let snap = create(&c, &dir, &data, "manual", &mut ui).unwrap();
        // The archives hold the database and secrets/: the helper writes them 0600.
        for call in r.calls().iter().filter(|c| c.contains("tar -czf")) {
            assert!(call.contains(" sh -c umask 077; "), "{call}");
        }
        assert!(tar_script("x.tar.gz", FILES).starts_with("umask 077; "));
        assert_eq!(mode_of(&dir.join("snapshots")), 0o700);
        assert_eq!(mode_of(&snap.path), 0o700);

        // The folders a restore moves the data into are private too.
        fs::write(snap.path.join("files.tar.gz"), "f").unwrap();
        fs::write(snap.path.join("db.tar.gz"), "d").unwrap();
        let r = FakeRunner::new();
        healthy(&r, &dir);
        r.on("docker", ok(""));
        restore(&Compose::new(&r, &dir), &dir, &data, &snap, &mut ui).unwrap();
        let aside = dir.join("snapshots/20261214-114500-before-restore");
        assert_eq!(mode_of(&aside), 0o700);
        assert_eq!(mode_of(&aside.join("data")), 0o700);
    }

    #[test]
    fn snapshot_restarts_app_even_if_db_archive_fails() {
        let (_tmp, dir, data) = deployment();
        let r = FakeRunner::new();
        r.on("docker run", ok(""));
        r.on("docker run", fail("tar: short write"));
        r.on("docker run", ok(""));
        r.on("docker compose", ok(""));
        let c = Compose::new(&r, &dir);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = create(&c, &dir, &data, "manual", &mut ui).unwrap_err();

        assert!(matches!(err, CtlError::Failed(_)));
        assert!(err.to_string().contains("short write"), "{err}");
        assert_eq!(
            labels(&r),
            vec!["tar files", "stop", "tar db", "start", "rm"]
        );
        // The half-made snapshot is removed through the helper (its files may belong to
        // root), and until then it never looks complete.
        assert_eq!(
            r.calls().last().unwrap(),
            &rm_call(&dir, "20261214-114500-manual")
        );
        assert!(list(&dir).unwrap().is_empty());
    }

    #[test]
    fn snapshot_fails_before_stopping_the_app_when_docker_does_not_share_the_folder() {
        let (_tmp, dir, data) = deployment();
        let r = FakeRunner::new();
        r.unshared();
        r.on("docker run", ok(""));
        r.on("docker compose", ok(""));
        let c = Compose::new(&r, &dir);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = create(&c, &dir, &data, "manual", &mut ui).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("files.tar.gz, but it is not in"), "{msg}");
        assert!(msg.contains("Colima"), "{msg}");
        // The app was never stopped, and the empty snapshot is removed.
        assert_eq!(labels(&r), vec!["tar files", "rm"]);
        assert!(list(&dir).unwrap().is_empty());
        assert_eq!(fs::read_dir(dir.join("snapshots")).unwrap().count(), 0);
    }

    #[test]
    fn snapshot_starts_app_again_when_stop_fails() {
        let (_tmp, dir, data) = deployment();
        let r = FakeRunner::new();
        r.on(&compose_prefix(&dir, "stop"), fail("cannot stop container"));
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = create(&Compose::new(&r, &dir), &dir, &data, "manual", &mut ui).unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)));
        assert!(err.to_string().contains("cannot stop container"), "{err}");
        assert_eq!(labels(&r), vec!["tar files", "stop", "start", "rm"]);
    }

    #[test]
    fn snapshot_skips_caddy_files_without_proxy_and_missing_files() {
        let (_tmp, dir, data) = deployment();
        fs::write(
            dir.join("fpostctl.toml"),
            "proxy = \"none\"\nmode = \"split\"\nchannel = \"stable\"\n",
        )
        .unwrap();
        fs::remove_file(dir.join("docker-compose.yml")).unwrap();
        let r = FakeRunner::new();
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let snap = create(&Compose::new(&r, &dir), &dir, &data, "manual", &mut ui).unwrap();
        let cfg = snap.path.join("config");
        assert!(cfg.join(".env").is_file());
        assert!(!cfg.join("docker-compose.yml").exists());
        assert!(!cfg.join("Caddyfile.split").exists());
        assert!(!cfg.join("caddy.d").exists());
    }

    #[test]
    fn snapshot_reason_must_be_a_plain_word() {
        let (_tmp, dir, data) = deployment();
        let r = FakeRunner::new();
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = create(&Compose::new(&r, &dir), &dir, &data, "../x", &mut ui).unwrap_err();
        assert!(matches!(err, CtlError::Usage(_)));
        assert!(r.calls().is_empty());
    }

    /// A complete snapshot folder.
    fn make(dir: &Path, name: &str) {
        let p = dir.join("snapshots").join(name);
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("files.tar.gz"), "12").unwrap();
        fs::write(p.join("db.tar.gz"), "345").unwrap();
    }

    #[test]
    fn list_is_newest_first_and_ignores_other_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        make(dir, "20261201-090000-manual");
        make(dir, "20261210-120000-before-update");
        make(dir, "notes");
        fs::write(dir.join("snapshots/20261211-000000-file"), "x").unwrap();
        // Incomplete: an archive still under its temporary name.
        let partial = dir.join("snapshots/20261212-000000-manual");
        fs::create_dir_all(&partial).unwrap();
        fs::write(partial.join("files.tar.gz"), "1").unwrap();
        fs::write(partial.join("db.tar.gz.part"), "1").unwrap();
        // Data moved aside by a restore: not a snapshot.
        fs::create_dir_all(dir.join("snapshots/20261213-000000-before-rollback/data")).unwrap();

        let got = list(dir).unwrap();
        let names: Vec<_> = got.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["20261210-120000-before-update", "20261201-090000-manual"]
        );
        assert_eq!(got[0].reason, "before-update");
        assert_eq!(got[0].bytes, 5);
        assert!(list(&dir.join("nowhere")).unwrap().is_empty());
    }

    #[test]
    fn list_aside_finds_the_folders_restore_moved_data_into() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        make(dir, "20261201-090000-manual");
        // The name up to 0.1.0-rc.2 and the current one.
        for n in [
            "20261203-000000-before-rollback",
            "20261205-000000-before-restore",
        ] {
            fs::create_dir_all(dir.join("snapshots").join(n).join("data")).unwrap();
        }
        assert_eq!(
            list_aside(dir).unwrap(),
            vec![
                dir.join("snapshots/20261205-000000-before-restore"),
                dir.join("snapshots/20261203-000000-before-rollback"),
            ]
        );
        assert!(list_aside(&dir.join("nowhere")).unwrap().is_empty());
    }

    #[test]
    fn prune_keeps_n_and_never_the_protected_one() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        for d in 1..=6 {
            make(&dir, &format!("202612{d:02}-000000-manual"));
        }
        make(&dir, "notes");
        fs::create_dir_all(dir.join("snapshots/20261130-000000-before-rollback/data")).unwrap();
        let r = FakeRunner::new();
        r.on("docker run", ok(""));
        // The just-made snapshot and the last update's are both protected and not counted.
        let protect = ["20261206-000000-manual", "20261201-000000-manual"];
        let removed = prune(&r, &dir, 2, &protect).unwrap();
        assert_eq!(
            removed,
            vec!["20261203-000000-manual", "20261202-000000-manual"]
        );
        // Removed through the helper container; folders moved aside by a restore are never
        // touched.
        assert_eq!(
            r.calls(),
            vec![
                rm_call(&dir, "20261203-000000-manual"),
                rm_call(&dir, "20261202-000000-manual"),
            ]
        );
        let r = FakeRunner::new();
        assert!(prune(&r, &dir, 10, &[]).unwrap().is_empty());
        assert!(r.calls().is_empty());
    }

    #[test]
    fn prune_reports_a_folder_it_cannot_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        make(dir, "20261201-000000-manual");
        let r = FakeRunner::new();
        r.on("docker run", fail("rm: permission denied"));
        let err = prune(&r, dir, 0, &[]).unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)));
        assert!(err.to_string().contains("20261201-000000-manual"), "{err}");
        assert!(err.to_string().contains("permission denied"), "{err}");
    }

    /// A snapshot as `create` leaves it, with an older configuration.
    fn saved(dir: &Path) -> Snapshot {
        let path = dir.join("snapshots/20261201-090000-before-update");
        fs::create_dir_all(path.join("config/caddy.d")).unwrap();
        fs::write(path.join("files.tar.gz"), "f").unwrap();
        fs::write(path.join("db.tar.gz"), "d").unwrap();
        fs::write(path.join("config/.env"), "FEATHERPOST_VERSION=0.4.2\n").unwrap();
        fs::write(path.join("config/caddy.d/site.caddy"), "# old\n").unwrap();
        list(dir).unwrap().remove(0)
    }

    const ASIDE: &str = "snapshots/20261214-114500-before-restore/data";

    /// A script that exits with `code` and prints nothing.
    fn exits(code: i32) -> Out {
        Out { code, ..ok("") }
    }

    /// Nothing was deleted: the moved-aside folder, the snapshot and its archives remain.
    fn nothing_deleted(dir: &Path, snap: &Snapshot) {
        assert!(dir.join(ASIDE).is_dir());
        assert!(snap.path.join("files.tar.gz").is_file());
        assert!(snap.path.join("db.tar.gz").is_file());
    }

    fn names_both(msg: &str, dir: &Path, snap: &Snapshot) {
        assert!(
            msg.contains(&dir.join(ASIDE).display().to_string()),
            "{msg}"
        );
        assert!(msg.contains(&snap.path.display().to_string()), "{msg}");
    }

    #[test]
    fn restore_moves_current_data_aside_before_unpacking() {
        let (_tmp, dir, data) = deployment();
        let snap = saved(&dir);
        let r = FakeRunner::new();
        healthy(&r, &dir);
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        restore(&Compose::new(&r, &dir), &dir, &data, &snap, &mut ui).unwrap();

        assert_eq!(
            labels(&r),
            vec!["stop", "move aside", "unpack", "start", "ps"]
        );
        assert!(dir.join(ASIDE).is_dir());
        let calls = r.calls();
        // Default layout: one mount, so `mv` renames within it.
        let mv = calls.iter().find(|c| c.contains("mv ")).unwrap();
        assert_eq!(
            mv,
            &format!(
                "docker run --rm -v {}:/w alpine:3 sh -c {MOVE_SCRIPT} sh /w/data /w/{ASIDE}",
                dir.display()
            )
        );
        assert!(
            MOVE_SCRIPT.contains("[ -z \"$(ls -A \"$1\")\" ]"),
            "the move checks that the data folder is empty"
        );
        let unpack = calls.iter().find(|c| c.contains("tar -xzpf")).unwrap();
        assert!(
            unpack.contains(&format!(
                "-v {}:/data -v {}:/in:ro alpine:3 sh -c ",
                data.display(),
                snap.path.display()
            )),
            "{unpack}"
        );
        assert!(
            unpack.contains("[ -z \"$(ls -A /data)\" ] || "),
            "unpacks only into an empty folder: {unpack}"
        );
        assert!(
            unpack.contains("files.tar.gz") && unpack.contains("db.tar.gz"),
            "{unpack}"
        );
        // The configuration is the caller's: the data swap leaves it alone.
        assert!(
            fs::read_to_string(dir.join(".env"))
                .unwrap()
                .contains("CADDYFILE")
        );
        assert_eq!(
            fs::read_to_string(dir.join("caddy.d/site.caddy")).unwrap(),
            "# mine\n"
        );
    }

    /// Puts back `saved` over `today` (both `.env`) with `toml` as `fpostctl.toml`; the `.env`
    /// after it, and whether addresses were kept.
    fn put_back_env(toml: &str, today: &str, saved: &str) -> (String, bool) {
        let (_tmp, dir, _data) = deployment();
        fs::write(dir.join("fpostctl.toml"), toml).unwrap();
        fs::write(dir.join(".env"), today).unwrap();
        let cfg = dir.join("saved");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join(".env"), saved).unwrap();
        let file = CtlFile::load(&dir).unwrap().unwrap();
        let caddyfile = fs::read(dir.join("Caddyfile.split")).unwrap();
        let done = put_back_config_here(&cfg, &dir, &file, Fallback::Current).unwrap();
        // The snapshot holds no Caddyfile: today's is not touched.
        assert!(done.warning.is_none());
        assert_eq!(fs::read(dir.join("Caddyfile.split")).unwrap(), caddyfile);
        let env = fs::read_to_string(dir.join(".env")).unwrap();
        (env, done.kept_addresses)
    }

    #[test]
    fn addresses_stay_todays_with_and_without_the_bundled_caddy() {
        for proxy in ["caddy", "none"] {
            let toml = format!("proxy = \"{proxy}\"\nmode = \"split\"\nchannel = \"stable\"\n");
            let got = put_back_env(
                &toml,
                "PUBLIC_HOST=b.test\nADMIN_HOST=a.test\nX=new\n",
                "export PUBLIC_HOST=old.test\nX=old\nPORTFOLIO_HOST=me.test\n\
                 CADDYFILE=./Caddyfile.single\n",
            );
            let env = "export PUBLIC_HOST=b.test\nX=old\nADMIN_HOST=a.test\n";
            assert_eq!(got, (env.to_string(), true), "{proxy}");
        }
    }

    /// An update merges the sample hosts of `.env.example` into a single deployment's `.env`.
    #[test]
    fn sample_hosts_of_a_failed_update_are_not_kept_in_single_mode() {
        let toml = "proxy = \"none\"\nmode = \"single\"\nchannel = \"stable\"\n";
        let saved = "DEPLOY_MODE=single\nCADDYFILE=Caddyfile.single\nPUBLIC_HOST=b.test";
        let today = saved.replace("=Caddy", "=./Caddy");
        let today = format!("{today}\nADMIN_HOST=admin.example.com\nPAGES_HOST=p.example.com\n");
        assert_eq!(put_back_env(toml, &today, saved), (saved.into(), false));
    }

    /// After a failed update the file in the folder is the new release's.
    #[test]
    fn a_saved_caddyfile_that_is_not_text_comes_back_byte_for_byte() {
        for fallback in [Fallback::Saved, Fallback::Current] {
            let (_tmp, dir, _data) = deployment();
            let cfg = dir.join("saved");
            fs::create_dir_all(&cfg).unwrap();
            fs::write(cfg.join("Caddyfile.split"), b"# caf\xff\n").unwrap();
            let file = CtlFile::load(&dir).unwrap().unwrap();
            let done = put_back_config_here(&cfg, &dir, &file, fallback).unwrap();
            assert!(done.warning.is_none());
            let now = fs::read(dir.join("Caddyfile.split")).unwrap();
            assert_eq!(now, b"# caf\xff\n");
        }
    }

    #[test]
    fn a_missing_caddyfile_comes_back_even_without_redirects() {
        let (_tmp, dir, _data) = deployment();
        let cfg = dir.join("saved");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("Caddyfile.split"), b"\xff").unwrap();
        let mut file = CtlFile::load(&dir).unwrap().unwrap();
        file.old_addresses = vec![address::OldAddress {
            host: "old.test".into(),
            role: address::OldRole::Blog,
        }];
        fs::remove_file(dir.join("Caddyfile.split")).unwrap();
        let done = put_back_config_here(&cfg, &dir, &file, Fallback::Current).unwrap();
        assert!(done.warning.unwrap().contains("put back without"));
        assert_eq!(fs::read(dir.join("Caddyfile.split")).unwrap(), b"\xff");
    }

    #[test]
    fn put_back_config_restores_files_byte_for_byte_but_never_caddy_d() {
        let (_tmp, dir, _data) = deployment();
        let snap = saved(&dir);
        let cfg = snap.path.join("config");
        fs::write(cfg.join("docker-compose.yml"), b"old\r\ncompose").unwrap();
        fs::create_dir_all(cfg.join("conf")).unwrap();
        fs::write(cfg.join("conf/Caddyfile"), "old caddy\n").unwrap();
        put_back_config(&cfg, &dir, Path::new(""), &[]).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join(".env")).unwrap(),
            "FEATHERPOST_VERSION=0.4.2\n"
        );
        assert_eq!(
            fs::read(dir.join("docker-compose.yml")).unwrap(),
            b"old\r\ncompose"
        );
        assert_eq!(
            fs::read_to_string(dir.join("conf/Caddyfile")).unwrap(),
            "old caddy\n"
        );
        // The owner's snippets stay as they are; files the snapshot lacks stay too.
        assert_eq!(
            fs::read_to_string(dir.join("caddy.d/site.caddy")).unwrap(),
            "# mine\n"
        );
        assert!(dir.join("Caddyfile.split").is_file());
    }

    #[test]
    fn restore_sees_through_a_symlinked_data_path() {
        let (tmp, dir, data) = deployment();
        let snap = saved(&dir);
        let link = tmp.path().join("data-link");
        std::os::unix::fs::symlink(&data, &link).unwrap();
        let r = FakeRunner::new();
        healthy(&r, &dir);
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let odd = dir.join("caddy.d/../data-link");
        fs::rename(&link, dir.join("data-link")).unwrap();
        restore(&Compose::new(&r, &dir), &dir, &odd, &snap, &mut ui).unwrap();
        let mv = r.calls().into_iter().find(|c| c.contains("mv ")).unwrap();
        assert!(mv.ends_with(&format!(" sh /w/data /w/{ASIDE}")), "{mv}");
    }

    #[test]
    fn restore_failure_after_moving_names_both_folders_and_deletes_nothing() {
        let (_tmp, dir, data) = deployment();
        let snap = saved(&dir);
        let r = FakeRunner::new();
        r.on("docker run", ok(""));
        r.on("docker run", fail("tar: invalid magic"));
        r.on("docker compose", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = restore(&Compose::new(&r, &dir), &dir, &data, &snap, &mut ui).unwrap_err();

        assert!(matches!(err, CtlError::AppStopped(_)), "{err:?}");
        let msg = err.to_string();
        names_both(&msg, &dir, &snap);
        assert!(msg.contains("invalid magic"), "{msg}");
        assert!(msg.contains("The app is left stopped."), "{msg}");
        assert_eq!(labels(&r), vec!["stop", "move aside", "unpack"]);
        nothing_deleted(&dir, &snap);
        // The configuration was not touched either.
        assert!(
            fs::read_to_string(dir.join(".env"))
                .unwrap()
                .contains("CADDYFILE")
        );
    }

    #[test]
    fn restore_never_unpacks_when_the_data_folder_is_not_empty_after_the_move() {
        let (_tmp, dir, data) = deployment();
        let snap = saved(&dir);
        let r = FakeRunner::new();
        r.on("docker run", exits(MOVE_NOT_EMPTY));
        r.on("docker compose", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = restore(&Compose::new(&r, &dir), &dir, &data, &snap, &mut ui).unwrap_err();

        assert_eq!(labels(&r), vec!["stop", "move aside"]);
        assert!(matches!(err, CtlError::AppStopped(_)), "{err:?}");
        let msg = err.to_string();
        names_both(&msg, &dir, &snap);
        assert!(
            msg.contains("moving failed (exit 81): the data folder is not empty after the move\n"),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("(part of it may still be in {})", data.display())),
            "{msg}"
        );
        assert!(msg.contains("The app is left stopped."), "{msg}");
        nothing_deleted(&dir, &snap);
    }

    /// The scripts as the shell runs them; nothing is printed in English.
    #[test]
    fn a_data_folder_that_is_not_empty_has_its_own_exit_codes() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, aside) = (tmp.path().join("data"), tmp.path().join("aside"));
        fs::create_dir(&data).unwrap();
        fs::create_dir(&aside).unwrap();
        fs::write(data.join(".hidden"), "x").unwrap();
        let run = |script: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", script, "sh"])
                .args([&data, &aside])
                .output()
                .unwrap();
            assert!(out.stderr.is_empty(), "{out:?}");
            out.status.code()
        };
        let unpack = UNPACK_SCRIPT.replace("/data", &data.display().to_string());
        assert_eq!(run(&unpack), Some(UNPACK_NOT_EMPTY));
        // A move that leaves files behind.
        assert_eq!(
            run(&format!("mv() {{ :; }}; {MOVE_SCRIPT}")),
            Some(MOVE_NOT_EMPTY)
        );
        assert_eq!(run(MOVE_SCRIPT), Some(0));
        assert!(aside.join(".hidden").is_file());
    }

    #[test]
    fn restore_failure_starting_the_app_says_it_is_down() {
        let (_tmp, dir, data) = deployment();
        let snap = saved(&dir);
        let r = FakeRunner::new();
        r.on(
            &compose_prefix(&dir, "start"),
            fail("port is already allocated"),
        );
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = restore(&Compose::new(&r, &dir), &dir, &data, &snap, &mut ui).unwrap_err();

        assert_eq!(labels(&r), vec!["stop", "move aside", "unpack", "start"]);
        assert!(matches!(err, CtlError::AppStopped(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("port is already allocated"), "{msg}");
        assert!(
            msg.contains("The app did not start; the blog is probably down."),
            "{msg}"
        );
        names_both(&msg, &dir, &snap);
        nothing_deleted(&dir, &snap);
    }

    #[test]
    fn restore_failure_waiting_for_health_deletes_nothing() {
        let (_tmp, dir, data) = deployment();
        let snap = saved(&dir);
        let r = FakeRunner::new();
        r.on(
            &compose_prefix(&dir, "ps"),
            ok("{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"unhealthy\"}\n"),
        );
        r.on(&compose_prefix(&dir, "logs"), ok("schema too new\n"));
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = restore(&Compose::new(&r, &dir), &dir, &data, &snap, &mut ui).unwrap_err();

        assert_eq!(
            labels(&r),
            vec!["stop", "move aside", "unpack", "start", "ps"]
        );
        // Started but unhealthy: the text does not say it is stopped.
        assert!(matches!(err, CtlError::Failed(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("waiting for the app"), "{msg}");
        assert!(msg.contains("schema too new"), "{msg}");
        names_both(&msg, &dir, &snap);
        nothing_deleted(&dir, &snap);
    }

    /// The error of a restore on the canned answers of `script`, in Vietnamese.
    fn restore_failure_in_vietnamese(
        script: impl Fn(&FakeRunner, &Path),
    ) -> (String, PathBuf, Snapshot, tempfile::TempDir) {
        crate::i18n::set(crate::i18n::Lang::Vi);
        let (tmp, dir, data) = deployment();
        let snap = saved(&dir);
        let r = FakeRunner::new();
        script(&r, &dir);
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = restore(&Compose::new(&r, &dir), &dir, &data, &snap, &mut ui).unwrap_err();
        (err.to_string(), dir, snap, tmp)
    }

    #[test]
    fn a_failed_restore_says_in_vietnamese_where_the_data_is_and_what_runs() {
        let kept = |dir: &Path, snap: &Snapshot, partial: &str| {
            format!(
                "\nKhông có gì bị xóa. Dữ liệu trước đó nằm trong {}{partial}; bản sao lưu nằm \
                 trong {}.",
                dir.join(ASIDE).display(),
                snap.path.display()
            )
        };

        let (msg, dir, snap, _tmp) =
            restore_failure_in_vietnamese(|r, _| r.on("docker run", fail("disk full")));
        let partial = format!(
            " (một phần có thể vẫn còn trong {})",
            dir.join("data").display()
        );
        assert_eq!(
            msg,
            format!(
                "khôi phục không thành công khi cất riêng dữ liệu hiện tại: lệnh chuyển dữ liệu \
                 bị lỗi (mã thoát 1): disk full{} App đang dừng và chưa được bật lại.",
                kept(&dir, &snap, &partial)
            )
        );

        let (msg, dir, snap, _tmp) = restore_failure_in_vietnamese(|r, _| {
            r.on("docker run", ok(""));
            r.on("docker run", fail("invalid magic"));
        });
        assert_eq!(
            msg,
            format!(
                "khôi phục không thành công khi giải nén bản sao lưu: lệnh giải nén bị lỗi (mã \
                 thoát 1): invalid magic{} App đang dừng và chưa được bật lại.",
                kept(&dir, &snap, "")
            )
        );

        let (msg, dir, snap, _tmp) = restore_failure_in_vietnamese(|r, dir| {
            r.on(&compose_prefix(dir, "start"), fail("no such container"));
        });
        assert_eq!(
            msg,
            format!(
                "khôi phục không thành công khi bật app: lệnh docker compose start featherpost bị \
                 lỗi (mã thoát 1): no such container{} App không bật lên được; nhiều khả năng \
                 blog đang không vào được.",
                kept(&dir, &snap, "")
            )
        );
    }

    #[test]
    fn a_data_folder_that_is_not_empty_is_said_in_vietnamese() {
        let (msg, ..) =
            restore_failure_in_vietnamese(|r, _| r.on("docker run", exits(MOVE_NOT_EMPTY)));
        assert!(
            msg.contains(
                "lệnh chuyển dữ liệu bị lỗi (mã thoát 81): thư mục dữ liệu vẫn còn tệp sau khi \
                 chuyển\n"
            ),
            "{msg}"
        );
        let (msg, ..) = restore_failure_in_vietnamese(|r, _| {
            r.on("docker run", ok(""));
            r.on("docker run", exits(UNPACK_NOT_EMPTY));
        });
        assert!(
            msg.contains(
                "lệnh giải nén bị lỗi (mã thoát 82): thư mục dữ liệu không trống, nên không giải \
                 nén đè lên\n"
            ),
            "{msg}"
        );
    }

    #[test]
    fn an_unhealthy_app_after_a_restore_is_not_called_stopped_in_vietnamese() {
        let (msg, dir, snap, _tmp) = restore_failure_in_vietnamese(|r, dir| {
            r.on(
                &compose_prefix(dir, "ps"),
                ok("{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"unhealthy\"}\n"),
            );
            r.on(&compose_prefix(dir, "logs"), ok("schema too new\n"));
        });
        assert_eq!(
            msg,
            format!(
                "khôi phục không thành công khi chờ app chạy tốt: featherpost đang gặp lỗi\n30 \
                 dòng log cuối:\nschema too new\nKhông có gì bị xóa. Dữ liệu trước đó nằm trong \
                 {}; bản sao lưu nằm trong {}.",
                dir.join(ASIDE).display(),
                snap.path.display()
            )
        );
        assert!(!msg.contains("dừng"), "{msg}");
    }

    #[test]
    fn an_app_that_stays_down_after_a_snapshot_is_said_in_vietnamese() {
        crate::i18n::set(crate::i18n::Lang::Vi);
        for (tar_fails, want) in [
            (
                false,
                "đã chép xong cơ sở dữ liệu nhưng app không bật lại được: lệnh docker compose \
                 start featherpost bị lỗi (mã thoát 1): boom",
            ),
            (
                true,
                "không chép được cơ sở dữ liệu (mã thoát 1): short write; app cũng không bật lại \
                 được: lệnh docker compose start featherpost bị lỗi (mã thoát 1): boom",
            ),
        ] {
            let (_tmp, dir, data) = deployment();
            let r = FakeRunner::new();
            if tar_fails {
                r.on("docker run", ok(""));
                r.on("docker run", fail("short write"));
            }
            r.on(&compose_prefix(&dir, "start"), fail("boom"));
            r.on("docker", ok(""));
            let c = Compose::new(&r, &dir);
            let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
            let err = create(&c, &dir, &data, "manual", &mut ui).unwrap_err();
            assert_eq!(err.to_string(), want);
        }
    }

    #[test]
    fn restore_checks_every_mount_before_stopping_the_app() {
        let (tmp, dir, _data) = deployment();
        let snap = saved(&dir);
        let bad = tmp.path().join("da:ta");
        fs::create_dir_all(&bad).unwrap();
        let r = FakeRunner::new();
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = restore(&Compose::new(&r, &dir), &dir, &bad, &snap, &mut ui).unwrap_err();
        assert!(matches!(err, CtlError::Usage(_)), "{err}");
        assert!(r.calls().is_empty(), "{:?}", r.calls());
    }

    #[test]
    fn restore_refuses_an_incomplete_snapshot_before_touching_anything() {
        let (_tmp, dir, data) = deployment();
        let snap = saved(&dir);
        fs::remove_file(snap.path.join("db.tar.gz")).unwrap();
        let r = FakeRunner::new();
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = restore(&Compose::new(&r, &dir), &dir, &data, &snap, &mut ui).unwrap_err();
        assert!(err.to_string().contains("db.tar.gz"), "{err}");
        assert!(r.calls().is_empty());
    }

    #[test]
    fn sizes_come_from_the_helper_container() {
        let r = FakeRunner::new();
        r.on("docker run", ok("2048\n"));
        assert_eq!(
            bytes_to_copy(&r, Path::new("/srv/fp/data")).unwrap(),
            2048 * 1024
        );
        let call = r.calls().pop().unwrap();
        assert!(call.contains("-v /srv/fp/data:/data:ro alpine:3"), "{call}");
        assert!(call.contains("du -sk"), "{call}");
        assert!(
            call.contains("featherpost.db featherpost.db-wal featherpost.db-shm"),
            "{call}"
        );

        let tmp = tempfile::tempdir().unwrap();
        let r = FakeRunner::new();
        r.on(
            "docker run",
            ok(
                "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                /dev/sda1 1000 600 400 60% /s\n",
            ),
        );
        assert_eq!(free_bytes(&r, tmp.path()).unwrap(), 400 * 1024);
        let call = r.calls().pop().unwrap();
        assert!(call.contains("df -Pk /s"), "{call}");
        assert!(tmp.path().join("snapshots").is_dir());

        let r = FakeRunner::new();
        r.on("docker run", ok("garbage"));
        assert!(bytes_to_copy(&r, Path::new("/srv/fp/data")).is_err());
    }
}
