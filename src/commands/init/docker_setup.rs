//! Docker for `init`: tell its state, and on a Linux server install or start it, always
//! after asking.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::Duration;

use crate::commands::{Ask, Ctx};
use crate::docker::Compose;
use crate::error::{CtlError, Result};
use crate::runner::{Out, Runner, cmd};
use crate::shown;
use crate::ui::{Ui, yes_no};

/// Docker's own install script, for every common Linux distribution.
const INSTALL_SCRIPT: &str = "https://get.docker.com";
/// The script is a few dozen KiB.
const MAX_SCRIPT: u64 = 1024 * 1024;
/// How many lines a failed install shows.
const LAST_LINES: usize = 10;
/// How long Docker may take to start, and how often to look.
const START_TIMEOUT: Duration = Duration::from_secs(30);
const START_POLL: Duration = Duration::from_secs(2);

/// What `init` can expect from Docker.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum DockerState {
    Ready,
    Missing,
    /// Docker without its Compose plugin.
    NoCompose,
    /// Installed, but the daemon does not answer.
    Stopped,
    /// The daemon does not let this user in.
    NoAccess,
    /// `docker` is Podman under another name.
    Podman,
}

/// What decides whether fpostctl can set Docker up itself.
pub(super) struct Machine {
    pub linux: bool,
    pub root: bool,
}

impl Machine {
    /// The machine this runs on.
    pub fn here() -> Machine {
        Machine {
            linux: cfg!(target_os = "linux"),
            root: crate::dir::is_root(),
        }
    }

    /// Whether fpostctl may install and start programs here.
    fn can_set_up(&self) -> bool {
        self.linux && self.root
    }
}

/// The state of Docker; the first problem found counts.
pub(super) fn detect(r: &dyn Runner) -> DockerState {
    let version = match r.run(&cmd("docker", &["--version"])) {
        Ok(out) if out.code == 0 => out,
        _ => return DockerState::Missing,
    };
    let said = format!("{}{}", version.stdout, version.stderr);
    if said.to_lowercase().contains("podman") {
        return DockerState::Podman;
    }
    // `docker compose version` does not depend on the folder.
    if Compose::new(r, "").check_available().is_err() {
        return DockerState::NoCompose;
    }
    match r.run(&cmd("docker", &["info", "--format", "{{.ServerVersion}}"])) {
        Ok(out) if out.code == 0 => DockerState::Ready,
        Ok(out) if out.stderr.contains("permission denied") => DockerState::NoAccess,
        _ => DockerState::Stopped,
    }
}

/// Returns only when Docker is ready. Installs or starts it on a Linux server as root, after
/// a yes; anything else is an error that says what to do.
pub(super) fn ensure_docker(ctx: &mut Ctx, ask: &mut dyn Ask, m: &Machine) -> Result<()> {
    if m.linux {
        report_machine(ctx.ui);
    }
    match detect(ctx.r) {
        DockerState::Ready => Ok(()),
        DockerState::Missing if m.can_set_up() => {
            let question = t!(
                en: "Docker is not installed. Install and start it now with Docker's own script ({INSTALL_SCRIPT})?",
                vi: "Máy chưa có Docker. Cài và chạy Docker ngay bằng script chính thức ({INSTALL_SCRIPT})?"
            );
            agreed(ctx.ui, ask, &question)?;
            install(ctx)?;
            match detect(ctx.r) {
                DockerState::Ready => Ok(()),
                // Some distributions do not start what they install.
                DockerState::Stopped => start(ctx),
                DockerState::Missing => Err(CtlError::Failed(t!(
                    en: "Docker's install script finished, but Docker is still not installed: install it by hand (https://docs.docker.com/engine/install/), then run `{init}` again",
                    vi: "Script cài Docker đã chạy xong nhưng máy vẫn chưa có Docker: hãy tự cài (https://docs.docker.com/engine/install/), rồi chạy lại `{init}`",
                    init = shown::command("init")
                ))),
                other => Err(not_ready(other, m)),
            }
        }
        DockerState::Stopped if m.can_set_up() => {
            let question = t!(
                en: "Docker is installed but not running. Start it now, and at each boot?",
                vi: "Docker đã cài nhưng chưa chạy. Chạy Docker ngay và mỗi khi máy khởi động?"
            );
            agreed(ctx.ui, ask, &question)?;
            start(ctx)
        }
        other => Err(not_ready(other, m)),
    }
}

/// One line about the machine: its system, when known, and its processor.
fn report_machine(ui: &mut Ui) {
    let arch = std::env::consts::ARCH;
    let detail = match fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| pretty_name(&text))
    {
        Some(name) => format!("{name}, {arch}"),
        None => arch.to_string(),
    };
    let step = ui.step_start(&t!(en: "This machine is supported", vi: "Máy phù hợp"));
    ui.step_ok(step, &detail);
}

/// `PRETTY_NAME` in the text of `/etc/os-release`.
pub(super) fn pretty_name(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| v.trim().trim_matches(['"', '\'']).to_string())
        .filter(|v| !v.is_empty())
}

/// Asks through [`Ask`], not [`Ui::confirm`]: `--yes` does not agree to this.
fn agreed(ui: &mut Ui, ask: &mut dyn Ask, question: &str) -> Result<()> {
    let answers = yes_no();
    let labels: Vec<&str> = answers.iter().map(|(_, label)| label.as_str()).collect();
    if answers[ask.choose(ui, question, &labels)?].0 {
        return Ok(());
    }
    Err(CtlError::Failed(t!(
        en: "Featherpost needs a running Docker: nothing was changed. Set Docker up yourself, then run `{init}` again",
        vi: "Featherpost cần Docker đang chạy: chưa có gì thay đổi. Hãy tự cài và chạy Docker, rồi chạy lại `{init}`",
        init = shown::command("init")
    )))
}

/// Downloads Docker's install script and runs it.
fn install(ctx: &mut Ctx) -> Result<()> {
    let name = t!(
        en: "Installing Docker (this can take a few minutes)",
        vi: "Đang cài Docker (có thể mất vài phút)"
    );
    let step = ctx.ui.step_start(&name);
    let done = run_install_script(ctx.r);
    super::finish_step(ctx.ui, step, done)
}

fn run_install_script(r: &dyn Runner) -> Result<()> {
    let script = r.download(INSTALL_SCRIPT, MAX_SCRIPT).map_err(|e| {
        CtlError::Failed(t!(
            en: "cannot download Docker's install script from {INSTALL_SCRIPT}: {e}",
            vi: "không tải được script cài Docker từ {INSTALL_SCRIPT}: {e}"
        ))
    })?;
    let file = ScriptFile::new(&script)?;
    let out = r.run(&cmd("sh", &[&file.path().to_string_lossy()]))?;
    if out.code == 0 {
        return Ok(());
    }
    let (code, said) = (out.code, last_lines(&out));
    Err(CtlError::Failed(t!(
        en: "Docker could not be installed (exit {code}). The last lines of its install script:\n{said}",
        vi: "không cài được Docker (mã thoát {code}). Các dòng cuối của script cài:\n{said}"
    )))
}

/// The end of what a program printed as errors, or of its output when there are none.
fn last_lines(out: &Out) -> String {
    let said = match out.stderr.trim_end() {
        "" => out.stdout.trim_end(),
        errors => errors,
    };
    let lines: Vec<&str> = said.lines().collect();
    lines[lines.len().saturating_sub(LAST_LINES)..].join("\n")
}

/// Starts Docker, now and at each boot, and waits until it answers.
fn start(ctx: &mut Ctx) -> Result<()> {
    let step = ctx
        .ui
        .step_start(&t!(en: "Starting Docker", vi: "Đang chạy Docker"));
    let done = start_and_wait(ctx.r);
    super::finish_step(ctx.ui, step, done)
}

fn start_and_wait(r: &dyn Runner) -> Result<()> {
    let said = match r.run(&cmd("systemctl", &["enable", "--now", "docker"])) {
        Ok(out) if out.code == 0 => None,
        Ok(out) => Some(last_lines(&out)),
        Err(e) => Some(e.to_string()),
    };
    if let Some(said) = said {
        return Err(CtlError::Failed(t!(
            en: "Docker could not be started (`systemctl enable --now docker`): {said}",
            vi: "không chạy được Docker (`systemctl enable --now docker`): {said}"
        )));
    }
    let mut waited = Duration::ZERO;
    while detect(r) != DockerState::Ready {
        if waited >= START_TIMEOUT {
            let secs = START_TIMEOUT.as_secs();
            return Err(CtlError::Failed(t!(
                en: "Docker does not answer {secs} seconds after its start: see `systemctl status docker`, then run `{init}` again",
                vi: "Docker không trả lời sau {secs} giây: xem `systemctl status docker`, rồi chạy lại `{init}`",
                init = shown::command("init")
            )));
        }
        r.sleep(START_POLL);
        waited += START_POLL;
    }
    Ok(())
}

/// Why `init` cannot go on, and what the operator can do.
fn not_ready(state: DockerState, m: &Machine) -> CtlError {
    CtlError::Failed(match state {
        DockerState::Missing if m.linux => t!(
            en: "Docker is not installed, and only root can install it: run `sudo {init}`",
            vi: "Máy chưa có Docker và chỉ root mới cài được: chạy `sudo {init}`",
            init = shown::command("init")
        ),
        DockerState::Missing => t!(
            en: "Docker is not installed: install Docker Desktop first (https://docs.docker.com/desktop/), then run `{init}` again",
            vi: "Máy chưa có Docker: hãy cài Docker Desktop trước (https://docs.docker.com/desktop/), rồi chạy lại `{init}`",
            init = shown::command("init")
        ),
        DockerState::Stopped if m.linux => t!(
            en: "Docker is not running: start it with `sudo systemctl enable --now docker`, then run `{init}` again",
            vi: "Docker chưa chạy: chạy `sudo systemctl enable --now docker`, rồi chạy lại `{init}`",
            init = shown::command("init")
        ),
        DockerState::Stopped => t!(
            en: "Docker is not running: start Docker Desktop (`open -a Docker`) or your own Docker VM, then run `{init}` again",
            vi: "Docker chưa chạy: mở Docker Desktop (`open -a Docker`) hoặc máy ảo Docker của bạn, rồi chạy lại `{init}`",
            init = shown::command("init")
        ),
        DockerState::NoCompose => t!(
            en: "Docker has no Compose plugin: install it (https://docs.docker.com/compose/install/linux/), then run `{init}` again",
            vi: "Docker thiếu plugin Compose: hãy cài (https://docs.docker.com/compose/install/linux/), rồi chạy lại `{init}`",
            init = shown::command("init")
        ),
        DockerState::Podman => t!(
            en: "`docker` on this machine is Podman, and Podman is not supported yet: install Docker, then run `{init}` again",
            vi: "Lệnh `docker` trên máy này là Podman, và Podman chưa được hỗ trợ: hãy cài Docker, rồi chạy lại `{init}`",
            init = shown::command("init")
        ),
        DockerState::NoAccess | DockerState::Ready => t!(
            en: "Docker is installed but this user cannot use it: add yourself to the docker group (sudo usermod -aG docker $USER), then log in again",
            vi: "Docker đã cài nhưng người dùng này không dùng được: thêm bạn vào nhóm docker (sudo usermod -aG docker $USER), rồi đăng nhập lại"
        ),
    })
}

/// The downloaded script in a new folder that only this user can open. Removed when dropped.
pub(super) struct ScriptFile {
    dir: PathBuf,
}

impl ScriptFile {
    pub fn new(script: &[u8]) -> Result<ScriptFile> {
        ScriptFile::write(script).map_err(|e| {
            CtlError::Failed(t!(
                en: "cannot write Docker's install script to the temporary folder: {e}",
                vi: "không ghi được script cài Docker vào thư mục tạm: {e}"
            ))
        })
    }

    fn write(script: &[u8]) -> std::io::Result<ScriptFile> {
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(std::io::Error::other)?;
        let name = format!("fpostctl-docker-{:016x}", u64::from_ne_bytes(random));
        let dir = std::env::temp_dir().join(name);
        // `create` fails when the folder is there, so nobody can prepare it.
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let file = ScriptFile { dir };
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(file.path())?
            .write_all(script)?;
        Ok(file)
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join("install.sh")
    }
}

impl Drop for ScriptFile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
