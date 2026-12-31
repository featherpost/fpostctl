//! `upgrade`: replace this `fpostctl` with a newer release. The server is not touched
//! (`update` does that).

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, chown};
use std::path::{Path, PathBuf};

use semver::Version;
use serde_json::json;

use crate::VERSION;
use crate::commands::update::UpdateOutcome::{self, Available, UpToDate, Updated};
use crate::error::{CtlError, Result};
use crate::release::{self, Release};
use crate::runner::{Runner, cmd};
use crate::shown;
use crate::types::Channel;
use crate::ui::{Mode, Ui};

const REPO: &str = "featherpost/fpostctl";
const SUMS: &str = "SHA256SUMS";
/// The archives are a few MiB; anything much larger is not ours.
const MAX_ARCHIVE: u64 = 64 * 1024 * 1024;

/// The program to replace.
pub struct Install {
    pub exe: PathBuf,
    pub version: Version,
    /// The release build that fits, or none when this program does not come from a release
    /// (a Mac, or `cargo install`).
    pub target: Option<&'static str>,
}

impl Install {
    /// The running program.
    pub fn current() -> Result<Install> {
        let exe = std::env::current_exe()
            .and_then(fs::canonicalize)
            .map_err(|e| {
                CtlError::Failed(t!(
                    en: "cannot find the fpostctl file: {e}",
                    vi: "không tìm thấy tệp chương trình fpostctl: {e}"
                ))
            })?;
        Ok(Install {
            target: release_target().filter(|_| !from_cargo(&exe)),
            exe,
            version: Version::parse(VERSION).map_err(|e| {
                CtlError::Failed(t!(en: "version {VERSION}: {e}", vi: "phiên bản {VERSION}: {e}"))
            })?,
        })
    }
}

/// The releases are static musl builds; `cargo install` on most systems is not.
fn release_target() -> Option<&'static str> {
    if !cfg!(all(target_os = "linux", target_env = "musl")) {
        None
    } else if cfg!(target_arch = "x86_64") {
        Some("x86_64-unknown-linux-musl")
    } else if cfg!(target_arch = "aarch64") {
        Some("aarch64-unknown-linux-musl")
    } else {
        None
    }
}

/// Whether the file lies where `cargo install` puts it.
fn from_cargo(exe: &Path) -> bool {
    exe.parent().is_some_and(|bin| bin.ends_with(".cargo/bin"))
}

/// Install the newest release of the channel, or with `check` only look for it. Without a
/// channel, a pre-release follows `rc` and any other version `stable`.
pub fn run(
    r: &dyn Runner,
    ui: &mut Ui,
    dry_run: bool,
    install: &Install,
    check: bool,
    channel: Option<Channel>,
) -> Result<UpdateOutcome> {
    let current = &install.version;
    let channel = channel.unwrap_or(if release::is_prerelease(current) {
        Channel::Rc
    } else {
        Channel::Stable
    });
    let releases = release::list_of(r, REPO)?;
    let newest = release::newer_than(&releases, current, channel)
        .first()
        .copied();
    let report = |ui: &mut Ui, upgraded: bool| {
        if ui.mode == Mode::Json {
            ui.json(&json!({
                "installed": if upgraded { newest.map(|n| n.version.to_string()) } else { None }
                    .unwrap_or_else(|| current.to_string()),
                "available": newest.filter(|_| !upgraded).map(|n| n.version.to_string()),
                "upgraded": upgraded,
            }));
        }
    };
    let Some(new) = newest else {
        ui.info(&t!(
            en: "fpostctl {current} is the newest version",
            vi: "fpostctl {current} đã là phiên bản mới nhất"
        ));
        report(ui, false);
        return Ok(UpToDate);
    };
    let to = new.version.to_string();
    if check {
        ui.info(&t!(
            en: "fpostctl {to} is available (installed {current}): run `{upgrade}`",
            vi: "đã có fpostctl {to} (đang dùng {current}): hãy chạy `{upgrade}`",
            upgrade = shown::command("upgrade")
        ));
        report(ui, false);
        return Ok(Available(to));
    }
    let Some(target) = install.target else {
        return Err(CtlError::Usage(t!(
            en: "fpostctl {to} is available, but this one ({}) was built from source: in a checkout \
                 of https://github.com/{REPO}, run `git fetch --tags && git checkout {} && cargo \
                 install --locked --path .`",
            vi: "đã có fpostctl {to}, nhưng bản đang dùng ({}) được biên dịch từ mã nguồn: trong thư \
                 mục mã nguồn lấy từ https://github.com/{REPO}, hãy chạy `git fetch --tags && git \
                 checkout {} && cargo install --locked --path .`",
            install.exe.display(),
            new.tag
        )));
    };
    ui.intro(&t!(en: "fpostctl upgrade", vi: "Nâng cấp fpostctl"));
    ui.info(&t!(en: "fpostctl {current} → {to}", vi: "fpostctl {current} → {to}"));
    ui.info(&t!(en: "File: {}", vi: "Tệp: {}", install.exe.display()));
    ui.info(&t!(
        en: "Changes: https://github.com/{REPO}/releases/tag/{}",
        vi: "Các thay đổi: https://github.com/{REPO}/releases/tag/{}",
        new.tag
    ));
    ui.info(&t!(
        en: "The Featherpost server is not touched (`{update}` does that).",
        vi: "Blog không bị thay đổi (muốn cập nhật blog, dùng `{update}`).",
        update = shown::command("update")
    ));
    if dry_run {
        ui.info(&t!(
            en: "dry run: nothing is changed.",
            vi: "chạy thử: không có gì thay đổi."
        ));
        report(ui, false);
        return Ok(Available(to));
    }
    ui.require_confirmable()?;
    // Before the question: without the right to write here there is nothing to agree to.
    let work = WorkDir::beside(&install.exe)?;
    let question = t!(
        en: "Install fpostctl {to} now?",
        vi: "Cài fpostctl {to} ngay bây giờ?"
    );
    if !ui.confirm(&question, true)? {
        ui.info(&t!(en: "Nothing changed.", vi: "Chưa có gì thay đổi."));
        report(ui, false);
        return Ok(Available(to));
    }
    let step = ui.step_start(&t!(
        en: "Download and verify {}",
        vi: "Tải và kiểm tra {}",
        new.tag
    ));
    let program = match fetch(r, new, target, &work.0) {
        Ok(program) => {
            ui.step_ok(step, "");
            program
        }
        Err(e) => {
            ui.step_fail(step, "");
            return Err(CtlError::Failed(t!(
                en: "{e}; nothing was changed",
                vi: "{e}; chưa có gì thay đổi"
            )));
        }
    };
    replace(&program, &install.exe).map_err(|e| {
        CtlError::Failed(t!(
            en: "cannot replace {}: {e}; nothing was changed",
            vi: "không thay được tệp {}: {e}; chưa có gì thay đổi",
            install.exe.display()
        ))
    })?;
    ui.outro_ok(&t!(en: "fpostctl {to} is installed", vi: "Đã cài xong fpostctl {to}"));
    report(ui, true);
    Ok(Updated(to))
}

/// A private folder beside the program, so the last step is a rename on one file system.
/// Removed when dropped.
struct WorkDir(PathBuf);

impl WorkDir {
    fn beside(exe: &Path) -> Result<WorkDir> {
        let parent = exe.parent().unwrap_or(Path::new("/"));
        let dir = parent.join(format!(".fpostctl-upgrade-{}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => Ok(WorkDir(dir)),
            Err(e) if e.kind() == ErrorKind::PermissionDenied => Err(CtlError::Usage(t!(
                en: "no permission to write to {}: run `sudo {} upgrade`",
                vi: "không có quyền ghi vào {}: hãy chạy `sudo {} upgrade`",
                parent.display(),
                exe.display()
            ))),
            Err(e) => Err(CtlError::Failed(t!(
                en: "cannot write to {}: {e}",
                vi: "không ghi được vào {}: {e}",
                parent.display()
            ))),
        }
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Download the release's archive into `dir`, check it, unpack it and try the program.
fn fetch(r: &dyn Runner, new: &Release, target: &str, dir: &Path) -> Result<PathBuf> {
    let name = format!("fpostctl-{target}.tar.gz");
    let base = format!("https://github.com/{REPO}/releases/download/{}", new.tag);
    let sums = release::get(r, &format!("{base}/{SUMS}"))?;
    let want = checksum(&sums, &name).ok_or_else(|| {
        CtlError::Failed(t!(
            en: "{SUMS} of {} has no {name}",
            vi: "{SUMS} của {} không có {name}",
            new.tag
        ))
    })?;
    let bytes = r
        .download(&format!("{base}/{name}"), MAX_ARCHIVE)
        .map_err(|e| {
            CtlError::Failed(t!(
                en: "cannot download {name}: {e}",
                vi: "không tải được {name}: {e}"
            ))
        })?;
    let got = sha256(&bytes);
    if got != want {
        return Err(CtlError::Failed(t!(
            en: "{name} does not match its checksum (expected {want}, got {got})",
            vi: "{name} không khớp mã kiểm tra (cần {want}, nhận được {got})"
        )));
    }
    let archive = dir.join(&name);
    fs::write(&archive, &bytes)?;
    // `-o`: files belong to who unpacks them, not to the user id of the build machine.
    let (archive, into) = (archive.to_string_lossy(), dir.to_string_lossy());
    let out = r
        .run(&cmd("tar", &["-xzof", &archive, "-C", &into, "fpostctl"]))
        .map_err(|e| {
            CtlError::Failed(t!(en: "cannot run tar: {e}", vi: "không chạy được tar: {e}"))
        })?;
    if out.code != 0 {
        return Err(CtlError::Failed(t!(
            en: "cannot unpack {name}: {}",
            vi: "không giải nén được {name}: {}",
            out.stderr.trim()
        )));
    }
    let program = dir.join("fpostctl");
    if !fs::symlink_metadata(&program)?.is_file() {
        return Err(CtlError::Failed(t!(
            en: "{name} holds no fpostctl file",
            vi: "trong {name} không có tệp fpostctl"
        )));
    }
    let out = r
        .run(&cmd(&program.to_string_lossy(), &["--version"]))
        .map_err(|e| {
            CtlError::Failed(t!(
                en: "the new fpostctl does not start: {e}",
                vi: "fpostctl mới không khởi động được: {e}"
            ))
        })?;
    let said = out.stdout.trim();
    if out.code != 0 || said != format!("fpostctl {}", new.version) {
        return Err(CtlError::Failed(t!(
            en: "the new fpostctl does not work here (exit {}: {said:?})",
            vi: "fpostctl mới không chạy được trên máy này (mã thoát {}: {said:?})",
            out.code
        )));
    }
    Ok(program)
}

/// Put `program` in place of `exe` in one step, with the mode and owner `exe` has.
fn replace(program: &Path, exe: &Path) -> std::io::Result<()> {
    let old = fs::metadata(exe)?;
    let new = fs::metadata(program)?;
    if (old.uid(), old.gid()) != (new.uid(), new.gid()) {
        // Only root may give a file away; without that the file stays the caller's.
        let _ = chown(program, Some(old.uid()), Some(old.gid()));
    }
    fs::set_permissions(program, fs::Permissions::from_mode(old.mode() & 0o777))?;
    fs::File::open(program)?.sync_all()?;
    fs::rename(program, exe)
}

/// The checksum of `name` in the output of `sha256sum`.
fn checksum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, file) = l.split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        let valid = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
        (file == name && valid).then(|| hash.to_ascii_lowercase())
    })
}

fn sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests;
