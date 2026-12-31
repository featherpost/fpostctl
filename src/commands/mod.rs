//! The commands an operator runs on a finished deployment.

use std::path::{Path, PathBuf};

use std::time::Duration;

use crate::caddy::{self, Trouble};
use crate::envfile::EnvFile;
use crate::error::{CtlError, Result};
use crate::files::cannot_read;
use crate::health::{check_hosts_again, here_only_note};
use crate::runner::Runner;
use crate::types::{DeployMode, Proxy};
use crate::ui::Ui;

pub mod change_host;
pub mod config;
pub mod init;
pub mod menu;
pub mod remote;
pub mod restore;
pub mod rollback;
pub mod service;
pub mod status;
pub mod update;
pub mod upgrade;

/// What every command needs: the deployment folder, the way to touch the outside world and the
/// output channel.
pub struct Ctx<'a> {
    pub dir: PathBuf,
    pub r: &'a dyn Runner,
    pub ui: &'a mut Ui,
    pub dry_run: bool,
}

/// Checks a typed answer; the error is shown under the prompt.
pub(crate) type Validate = fn(&str) -> std::result::Result<(), String>;

/// Where the answers come from: the terminal, or a script in tests.
pub(crate) trait Ask {
    /// The index of the chosen label.
    fn choose(&mut self, ui: &mut Ui, prompt: &str, labels: &[&str]) -> Result<usize>;
    fn text(
        &mut self,
        ui: &mut Ui,
        prompt: &str,
        default: Option<&str>,
        validate: Validate,
    ) -> Result<String>;
    /// A text question that may be left empty.
    fn text_optional(
        &mut self,
        ui: &mut Ui,
        prompt: &str,
        default: Option<&str>,
        validate: Validate,
    ) -> Result<String> {
        self.text(ui, prompt, default, validate)
    }
}

/// The operator at the terminal.
pub(crate) struct Terminal;

impl Ask for Terminal {
    fn choose(&mut self, ui: &mut Ui, prompt: &str, labels: &[&str]) -> Result<usize> {
        let items: Vec<(usize, String)> = labels
            .iter()
            .enumerate()
            .map(|(i, l)| (i, l.to_string()))
            .collect();
        ui.select(prompt, &items)
    }

    fn text(
        &mut self,
        ui: &mut Ui,
        prompt: &str,
        default: Option<&str>,
        validate: Validate,
    ) -> Result<String> {
        ui.input(prompt, default, validate)
    }

    fn text_optional(
        &mut self,
        ui: &mut Ui,
        prompt: &str,
        default: Option<&str>,
        validate: Validate,
    ) -> Result<String> {
        ui.input_optional(prompt, default, validate)
    }
}

/// Before Caddy gets a new container: an error when it could not start with the files as they
/// are and `change`. Putting the old files back would not help then, since the mistake was there
/// before. Never for a rollback, a restore or putting back: those are the way out.
pub(crate) fn refuse_unreadable_caddyfile(
    ctx: &mut Ctx,
    env: &EnvFile,
    change: caddy::Change,
) -> Result<()> {
    let Some(trouble) = check_caddyfile(ctx, env, change) else {
        return Ok(());
    };
    let (about, wrong) = trouble.told();
    Err(CtlError::Failed(match trouble {
        Trouble::Refused(why) => t!(
            en: "Caddy cannot read its configuration: {why}\nNothing was changed. Correct this, then run the command again. Your own lines are in the folder caddy.d; the mistake can also be in .env or in the Caddyfile",
            vi: "Caddy không đọc được cấu hình: {why}\nChưa có gì thay đổi. Hãy sửa lỗi này rồi chạy lại lệnh. Các dòng bạn tự thêm nằm trong thư mục caddy.d; lỗi cũng có thể nằm trong .env hoặc Caddyfile"
        ),
        Trouble::NotAsked(_) => t!(
            en: "{wrong}\nNothing was changed",
            vi: "{wrong}\nChưa có gì thay đổi"
        ),
        Trouble::NoFile(_) | Trouble::NoFolder => t!(
            en: "{about}: {wrong}\nNothing was changed",
            vi: "{about}: {wrong}\nChưa có gì thay đổi"
        ),
    }))
}

/// [`caddy::trouble`], shown as a step: a new container takes a moment, and longer when Docker
/// has to fetch the image.
pub(crate) fn check_caddyfile(
    ctx: &mut Ctx,
    env: &EnvFile,
    change: caddy::Change,
) -> Option<Trouble> {
    let step = ctx.ui.step_start(&t!(
        en: "Checking Caddy's configuration",
        vi: "Đang kiểm tra cấu hình Caddy"
    ));
    let trouble = caddy::trouble(ctx.r, &ctx.dir, env, change);
    match trouble {
        None => ctx.ui.step_ok(step, ""),
        Some(_) => ctx.ui.step_fail(step, ""),
    }
    trouble
}

/// The deployment's `.env`.
pub(crate) fn read_env(dir: &Path) -> Result<EnvFile> {
    let path = dir.join(".env");
    let text = std::fs::read_to_string(&path).map_err(|e| cannot_read(&path, &e))?;
    Ok(EnvFile::parse(&text))
}

/// The error of [`read_env`] when this user may not read `.env`. Docker Compose needs that file
/// for every command, and would only say so in its own words.
pub(crate) fn refuse_unreadable_env(dir: &Path) -> Result<()> {
    let path = dir.join(".env");
    match std::fs::File::open(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err(cannot_read(&path, &e)),
        _ => Ok(()),
    }
}

/// The data folder: `.env`'s `DATA_PATH`, relative paths taken from the deployment folder.
pub(crate) fn data_path(env: &EnvFile, dir: &Path) -> PathBuf {
    let raw = env
        .get("DATA_PATH")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/srv/featherpost/data".into());
    dir.join(raw)
}

/// The hosts the blog answers on.
pub(crate) fn hosts(env: &EnvFile, mode: DeployMode) -> Vec<String> {
    let keys: &[&str] = match mode {
        DeployMode::Single => &["PUBLIC_HOST"],
        DeployMode::Split => &["PUBLIC_HOST", "ADMIN_HOST", "PAGES_HOST"],
    };
    let mut out: Vec<String> = Vec::new();
    for key in keys {
        if let Some(h) = env.get(key).filter(|h| !h.is_empty())
            && !out.contains(&h)
        {
            out.push(h);
        }
    }
    out
}

/// How long the hosts may take to answer once the app is healthy (the proxy reconnects).
pub(crate) const HOST_WAIT: Duration = Duration::from_secs(60);
const HOST_POLL: Duration = Duration::from_secs(2);

/// The answers of hosts that all work.
#[derive(Debug, Default)]
pub(crate) struct Answered {
    /// The first host's answer (`/healthz 200 (14 ms)`).
    pub detail: String,
    /// The hosts that could only be asked on this machine; see
    /// [`crate::health::check_hosts`].
    pub here_only: Vec<String>,
}

impl Answered {
    /// Says what is not known about hosts that could only be asked on this machine.
    pub fn tell(&self, ui: &mut Ui) {
        if !self.here_only.is_empty() {
            let list = self.here_only.join(", ");
            ui.warn(&format!("{list}: {}", here_only_note()));
        }
    }
}

/// Waits for the hosts of a blog that ran before, for up to [`HOST_WAIT`]; see [`poll_hosts`].
pub(crate) fn wait_for_hosts(
    r: &dyn Runner,
    ui: &mut Ui,
    names: &[String],
    proxy: Proxy,
) -> std::result::Result<Answered, String> {
    let label = t!(
        en: "Check /healthz on every host",
        vi: "Kiểm tra /healthz trên mọi tên miền"
    );
    poll_hosts(r, ui, names, proxy, HOST_WAIT, &label)
}

/// Waits for the hosts for up to `limit`, whole minutes, and says so; see [`poll_hosts`].
pub(crate) fn wait_for_hosts_within(
    r: &dyn Runner,
    ui: &mut Ui,
    names: &[String],
    proxy: Proxy,
    limit: Duration,
) -> std::result::Result<Answered, String> {
    let minutes = limit.as_secs() / 60;
    let label = t!(
        en: "Waiting for the blog to answer, this can take {minutes} minutes",
        vi: "Đang chờ blog trả lời, có thể mất {minutes} phút"
    );
    poll_hosts(r, ui, names, proxy, limit, &label)
}

/// Ask `/healthz` on every host every 2 s until all answer, for up to `limit`. `Err` names the hosts that do not answer
/// (`blog.example does not answer: 502 (14 ms)`). `label` names the step.
fn poll_hosts(
    r: &dyn Runner,
    ui: &mut Ui,
    names: &[String],
    proxy: Proxy,
    limit: Duration,
    label: &str,
) -> std::result::Result<Answered, String> {
    let step = ui.step_start(label);
    let started = r.now();
    let here = std::cell::OnceCell::new();
    loop {
        let checks = check_hosts_again(r, names, proxy, &here);
        let bad: Vec<String> = checks
            .iter()
            .filter(|h| !h.ok)
            .map(|h| {
                let (host, detail) = (&h.host, &h.detail);
                t!(
                    en: "{host} does not answer: {detail}",
                    vi: "{host} không trả lời: {detail}"
                )
            })
            .collect();
        if bad.is_empty() {
            ui.step_ok(step, "");
            return Ok(Answered {
                detail: checks
                    .first()
                    .map(|h| format!("/healthz {}", h.detail))
                    .unwrap_or_default(),
                here_only: checks
                    .into_iter()
                    .filter(|h| h.here_only)
                    .map(|h| h.host)
                    .collect(),
            });
        }
        if r.now().duration_since(started).unsigned_abs() >= limit {
            ui.step_fail(step, "");
            return Err(bad.join("; "));
        }
        r.sleep(HOST_POLL);
    }
}

/// `1.5 GiB`.
pub(crate) fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_bytes_picks_a_unit() {
        assert_eq!(human_bytes(12), "12 B");
        assert_eq!(human_bytes(2048), "2.0 KiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024 / 2), "1.5 GiB");
    }

    #[test]
    fn hosts_follow_the_mode() {
        let env =
            EnvFile::parse("PUBLIC_HOST=a.example\nADMIN_HOST=b.example\nPAGES_HOST=a.example\n");
        assert_eq!(hosts(&env, DeployMode::Single), ["a.example"]);
        assert_eq!(hosts(&env, DeployMode::Split), ["a.example", "b.example"]);
    }
}

/// What a user who may not read the deployment's files is told.
#[cfg(test)]
mod denied_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::testutil::deployment;
    use super::*;
    use crate::dir::{Later, is_root};
    use crate::runner::fake::FakeRunner;
    use crate::shown::{self, Caller};
    use crate::ui::Mode;

    fn close(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn as_user(dir: &Path) {
        let later = Later {
            usual: dir.into(),
            env: None,
        };
        shown::set(Caller::new(false, None, later));
        shown::work_in(dir);
    }

    type Command = fn(&mut Ctx) -> Result<()>;

    fn error_of(dir: &Path, run: Command) -> String {
        let r = FakeRunner::new();
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let mut ctx = Ctx {
            dir: dir.to_path_buf(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        };
        let err = run(&mut ctx).unwrap_err().to_string();
        assert_eq!(r.calls(), [""; 0], "{err}");
        err
    }

    #[test]
    fn every_command_names_the_env_file_it_may_not_read_and_sudo() {
        // Root may read everything.
        if is_root() {
            return;
        }
        let commands: [(&str, Command); 12] = [
            ("update", |c| {
                update::run(c, false, None, None, Some("x/y:1".into())).map(drop)
            }),
            ("rollback", rollback::run),
            ("restore", |c| {
                restore::run(c, None, None, Some("s3".into()))
            }),
            ("change-host", |c| change_host::run(c, &Default::default())),
            ("config check", config::check),
            ("portfolio", |c| config::portfolio(c, None, false)),
            ("start", service::start),
            ("stop", service::stop),
            ("restart", service::restart),
            ("logs", |c| {
                service::logs(c, false, false, None, false, false)
            }),
            ("run", |c| service::run(c, &[]).map(drop)),
            ("snapshots", |c| service::snapshots(c, false)),
        ];
        let (_t, dir) = deployment(5);
        std::fs::write(dir.join("docker-compose.yml"), "FEATHERPOST_IMAGE").unwrap();
        as_user(&dir);
        let env = dir.join(".env");
        close(&env, 0o000);
        for (name, run) in commands {
            let said = error_of(&dir, run);
            let start = format!("cannot read {}: Permission denied", env.display());
            assert!(said.starts_with(&start), "{name}: {said}");
            assert!(said.contains("with `sudo` in front"), "{name}: {said}");
        }
    }

    #[test]
    fn a_closed_state_file_or_folder_is_named_too() {
        if is_root() {
            return;
        }
        let (_t, dir) = deployment(5);
        as_user(&dir);
        let toml = dir.join("fpostctl.toml");
        let start = format!("cannot read {}: Permission denied", toml.display());
        for (path, open) in [(&toml, 0o644), (&dir, 0o755)] {
            close(path, 0o000);
            let said = error_of(&dir, service::start);
            close(path, open);
            assert!(said.starts_with(&start), "{said}");
            assert!(said.contains("with `sudo` in front"), "{said}");
        }
        // Reading is allowed here, writing is not.
        close(&dir, 0o555);
        let said = error_of(&dir, |c| config::language(c, Some(crate::i18n::Lang::En)));
        close(&dir, 0o755);
        assert!(said.starts_with(&toml.display().to_string()), "{said}");
        assert!(said.contains("with `sudo` in front"), "{said}");
    }

    #[test]
    fn status_warns_about_an_env_file_it_may_not_read() {
        if is_root() {
            return;
        }
        let (_t, dir) = deployment(5);
        as_user(&dir);
        close(&dir.join(".env"), 0o000);
        let r = FakeRunner::new();
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        status::run(&mut Ctx {
            dir: dir.clone(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        })
        .unwrap();
        let said = format!("warning: cannot read {}", dir.join(".env").display());
        assert!(cap.out().contains(&said), "{}", cap.out());
        assert!(cap.out().contains("with `sudo` in front"), "{}", cap.out());
    }
}

/// A deployment folder for the command tests.
#[cfg(test)]
pub(crate) mod testutil {
    use crate::state::{CtlFile, RunState};
    use crate::types::{Channel, DeployMode, Proxy};
    use std::path::PathBuf;

    pub fn deployment(keep: u32) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        CtlFile {
            proxy: Proxy::Caddy,
            mode: DeployMode::Split,
            channel: Channel::Stable,
            keep_snapshots: keep,
            publish: Vec::new(),
            network: None,
            lang: None,
            init_step: None,
            answers: None,
            state: Some(RunState {
                version: "0.4.2".into(),
                previous_version: Some("0.4.1".into()),
                last_update_snapshot: None,
                image: None,
                pending_version: None,
            }),
            old_addresses: Vec::new(),
        }
        .save(&dir)
        .unwrap();
        std::fs::write(
            dir.join(".env"),
            format!(
                "PUBLIC_HOST=blog.example\nADMIN_HOST=admin.example\nPAGES_HOST=pages.example\n\
                 SESSION_SECRET=hunter2-very-secret\nDATA_PATH={}/data\n",
                dir.display()
            ),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("data")).unwrap();
        (tmp, dir)
    }

    /// What Compose and Caddy really print when a new container of Caddy finds a wrong line in a
    /// file of `caddy.d/`.
    pub const CADDY_TYPO: &str = " Container blog-caddy-run-95be0c142530 Creating \n \
        Container blog-caddy-run-95be0c142530 Created \n\
        {\"level\":\"info\",\"ts\":1798727525.4,\"msg\":\"using config from file\",\"file\":\"/etc/caddy/Caddyfile\"}\n\
        {\"level\":\"error\",\"ts\":1798727525.4,\"msg\":\"adapting config using caddyfile: \
        /etc/caddy/custom/custom.caddy:1: unrecognized directive: heder\"}\n";

    /// What Compose prints (shortened) when Caddy's image is not here and cannot be pulled.
    pub const NO_IMAGE: &str = " Image caddy:2.11-alpine Pulling \n \
        Image caddy:2.11-alpine Error failed to resolve reference \"caddy:2.11-alpine\": connection refused\n\
        Error response from daemon: failed to resolve reference \"caddy:2.11-alpine\": connection refused\n";

    /// What `run` prints with `--json`, once it is certain that it prints the same bytes in both
    /// languages.
    pub fn same_json(run: impl Fn() -> String) -> String {
        use crate::i18n::{Lang, set};
        set(Lang::En);
        let english = run();
        set(Lang::Vi);
        let vietnamese = run();
        assert!(!english.is_empty());
        assert_eq!(english, vietnamese);
        english
    }

    /// A [`FakeRunner`](crate::runner::fake::FakeRunner) that behaves enough like Docker for the
    /// update and rollback flows: a successful archive command leaves its archive in the
    /// snapshot folder, answers can be scripted by a substring of the command line, and every
    /// change of `.env` is recorded among the calls as `write`, so tests can check the order of
    /// files written against commands run.
    pub struct Rig {
        pub fake: crate::runner::fake::FakeRunner,
        env: PathBuf,
        last_env: std::cell::RefCell<Vec<u8>>,
        events: std::cell::RefCell<Vec<String>>,
        scripts: std::cell::RefCell<Vec<(String, Vec<crate::runner::Out>)>>,
    }

    impl Rig {
        pub fn new(dir: &std::path::Path) -> Rig {
            let env = dir.join(".env");
            Rig {
                fake: crate::runner::fake::FakeRunner::new(),
                last_env: std::cell::RefCell::new(std::fs::read(&env).unwrap_or_default()),
                env,
                events: std::cell::RefCell::new(Vec::new()),
                scripts: std::cell::RefCell::new(Vec::new()),
            }
        }

        /// Answer commands whose line contains `part`; answers are used in order, the last one
        /// repeats. Checked before the fake's own scripts.
        pub fn on(&self, part: &str, out: crate::runner::Out) {
            let mut s = self.scripts.borrow_mut();
            match s.iter_mut().find(|(p, _)| p == part) {
                Some((_, v)) => v.push(out),
                None => s.push((part.to_string(), vec![out])),
            }
        }

        /// Like [`Rig::on`], dropping the answers given so far for `part`.
        pub fn replace(&self, part: &str, out: crate::runner::Out) {
            self.scripts.borrow_mut().retain(|(p, _)| p != part);
            self.on(part, out);
        }

        /// Every call (and `write`), one line each.
        pub fn events(&self) -> Vec<String> {
            self.events.borrow().clone()
        }

        /// The events as short labels, consecutive repeats merged.
        pub fn labels(&self) -> Vec<&'static str> {
            let mut out: Vec<&'static str> = Vec::new();
            for e in self.events() {
                let label = if e == "write" {
                    "write"
                } else if e.contains("tar -czf") && e.contains("files.tar.gz") {
                    "tar files"
                } else if e.contains("tar -czf") && e.contains("db.tar.gz") {
                    "tar db"
                } else if e.contains("tar -xzpf") {
                    "unpack"
                } else if e.starts_with("docker run") && e.contains("mv ") {
                    "move aside"
                } else if e.starts_with("docker pull ") {
                    "pull"
                } else if e.ends_with(" stop featherpost") {
                    "stop"
                } else if e.ends_with(" start featherpost") {
                    "start"
                } else if e.ends_with(" up --no-start featherpost") {
                    "recreate"
                } else if e.ends_with(" up -d") {
                    "up"
                } else if e.contains(" ps --all ") && e.ends_with(" featherpost") {
                    "health"
                } else if e.contains(" logs ") {
                    "logs"
                } else if e.starts_with("GET https://") && e.contains("/healthz") {
                    "host"
                } else {
                    continue;
                };
                if out.last() != Some(&label) {
                    out.push(label);
                }
            }
            out
        }

        fn note_write(&self) {
            let now = std::fs::read(&self.env).unwrap_or_default();
            if now != *self.last_env.borrow() {
                self.events.borrow_mut().push("write".into());
                *self.last_env.borrow_mut() = now;
            }
        }

        fn scripted(&self, line: &str) -> Option<crate::runner::Out> {
            let mut s = self.scripts.borrow_mut();
            let (_, v) = s.iter_mut().find(|(p, _)| line.contains(p.as_str()))?;
            if v.len() > 1 {
                Some(v.remove(0))
            } else {
                v.first().cloned()
            }
        }
    }

    impl crate::runner::Runner for Rig {
        fn run(&self, cmd: &crate::runner::Cmd) -> std::io::Result<crate::runner::Out> {
            self.note_write();
            let line = cmd.line();
            self.events.borrow_mut().push(line.clone());
            let mut out = self.fake.run(cmd)?;
            if let Some(o) = self.scripted(&line) {
                out = o;
            }
            if out.code == 0 && line.contains("tar -czf") {
                let at = cmd
                    .args
                    .iter()
                    .find_map(|a| a.strip_suffix(":/out"))
                    .expect("archive mount");
                let name = if line.contains("files.tar.gz") {
                    "files.tar.gz"
                } else {
                    "db.tar.gz"
                };
                std::fs::write(std::path::Path::new(at).join(name), "archive").unwrap();
            }
            Ok(out)
        }

        fn run_attached(&self, cmd: &crate::runner::Cmd) -> std::io::Result<i32> {
            self.run(cmd).map(|o| o.code)
        }

        fn http_get(
            &self,
            url: &str,
            host_header: Option<&str>,
        ) -> std::result::Result<crate::runner::HttpResp, String> {
            self.note_write();
            self.events.borrow_mut().push(format!("GET {url}"));
            self.fake.http_get(url, host_header)
        }
        fn http_get_here(&self, url: &str) -> std::result::Result<crate::runner::HttpResp, String> {
            self.fake.http_get_here(url)
        }

        fn download(&self, url: &str, max: u64) -> std::result::Result<Vec<u8>, String> {
            self.fake.download(url, max)
        }
        fn resolve(&self, host: &str) -> Vec<std::net::IpAddr> {
            self.fake.resolve(host)
        }

        fn now(&self) -> jiff::Timestamp {
            self.fake.now()
        }

        fn sleep(&self, d: std::time::Duration) {
            self.fake.sleep(d)
        }
    }
}
