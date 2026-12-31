//! Tests of `init` with scripted answers and a scripted machine.
use super::ask::{normalise_host, valid_domain, valid_host};
use super::docker_setup::{DockerState, ScriptFile, detect, pretty_name};
use super::existing::{Found, Search, in_docker, in_folders, sudo_home};
use super::*;
use crate::commands::Validate;
use crate::commands::testutil::deployment;
use crate::dir::Later;
use crate::envfile::{EnvFile, Level};
use crate::i18n::Lang;
use crate::runner::fake::FakeRunner;
use crate::runner::{HttpResp, Out};
use crate::state::{InitAnswers, RunState};
use crate::types::{Channel, DeployMode, Proxy};
use crate::ui::{Captured, Mode};
use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const ENV_EXAMPLE: &str = include_str!("../../../deploy/.env.example");
const NO_PROXY: &str = include_str!("../../../deploy/docker-compose.no-proxy.yml");
const CADDY_COMPOSE: &str = include_str!("../../../deploy/docker-compose.yml");
const RELEASES: &str = "https://api.github.com/repos/featherpost/featherpost/releases";
const HEALTHY: &str =
    "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n";
const SETUP_LINE: &str =
    "featherpost-1  | WARN first-run setup: open /admin/setup?token=abc123 on the admin host";
const HERE: &str = "203.0.113.7";

/// Scripted answers: a select answer is the start of the label to pick, a text answer
/// of `""` takes the default. Records each prompt with its default.
struct Script {
    answers: VecDeque<&'static str>,
    asked: Vec<(String, Option<String>)>,
}

fn script(answers: &[&'static str]) -> Script {
    Script {
        answers: answers.iter().copied().collect(),
        asked: Vec::new(),
    }
}

impl Ask for Script {
    fn choose(&mut self, _ui: &mut Ui, prompt: &str, labels: &[&str]) -> Result<usize> {
        self.asked.push((prompt.to_string(), None));
        let a = self.answers.pop_front().expect("no scripted answer left");
        Ok(labels
            .iter()
            .position(|l| l.starts_with(a))
            .unwrap_or_else(|| panic!("no label starts with {a:?} in {labels:?}")))
    }

    fn text(
        &mut self,
        _ui: &mut Ui,
        prompt: &str,
        default: Option<&str>,
        validate: Validate,
    ) -> Result<String> {
        self.asked
            .push((prompt.to_string(), default.map(str::to_string)));
        let a = self.answers.pop_front().expect("no scripted answer left");
        // "" takes the default; "<empty>" answers with nothing.
        let v = if a == "<empty>" {
            String::new()
        } else if a.is_empty() {
            default.expect("no default to take").to_string()
        } else {
            a.to_string()
        };
        validate(&v).unwrap_or_else(|e| panic!("{v:?} rejected: {e}"));
        Ok(v)
    }
}

fn ok(stdout: &str) -> Out {
    Out {
        code: 0,
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

fn resp(status: u16, body: &str) -> std::result::Result<HttpResp, String> {
    Ok(HttpResp {
        status,
        body: body.into(),
        millis: 7,
    })
}

fn releases_json(tags: &[&str]) -> String {
    let items: Vec<String> = tags
        .iter()
        .map(|t| {
            format!(
                "{{\"tag_name\":\"{t}\",\"draft\":false,\"body\":\"\",\
                 \"published_at\":\"2026-12-01T00:00:00Z\"}}"
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn raw(tag: &str, file: &str) -> String {
    format!("https://raw.githubusercontent.com/featherpost/featherpost/{tag}/deploy/{file}")
}

const SS_FREE: &str = "LISTEN 0 4096 0.0.0.0:22 0.0.0.0:*\nLISTEN 0 4096 [::]:22 [::]:*\n";

fn ip_json() -> String {
    format!(
        "[{{\"ifname\":\"lo\",\"addr_info\":[{{\"local\":\"127.0.0.1\"}}]}},\
         {{\"ifname\":\"eth0\",\"addr_info\":[{{\"local\":\"{HERE}\"}},\
         {{\"local\":\"2001:db8::7\"}}]}}]"
    )
}

/// A machine with free ports and DNS pointing here (see [`base`]).
fn machine(dir: &Path, tags: &[&str]) -> FakeRunner {
    let r = base(dir, tags);
    r.on("ss -ltnH", ok(SS_FREE));
    r.on("ip -j addr", ok(&ip_json()));
    r
}

/// A machine with Docker, GitHub answering with `tags` and a container that becomes
/// healthy; the port and address probes are left to the test.
fn base(dir: &Path, tags: &[&str]) -> FakeRunner {
    base_on(FakeRunner::new(), dir, tags)
}

/// [`base`] with answers that `r` already has, which come first.
fn base_on(r: FakeRunner, dir: &Path, tags: &[&str]) -> FakeRunner {
    let p = format!("docker compose --project-directory {}", dir.display());
    r.on("docker --version", ok("Docker version 27.3.1"));
    r.on(
        "docker compose version",
        ok("Docker Compose version v2.30.0"),
    );
    r.on("docker info", ok("27.3.1\n"));
    for h in [
        "blog.example",
        "admin.example",
        "pages.example",
        "old.example",
    ] {
        r.on_resolve(h, vec![HERE.parse().unwrap()]);
    }
    r.on("docker run --rm", ok(""));
    r.on(&format!("{p} pull"), ok(""));
    r.on(&format!("{p} up"), ok(""));
    r.on(&format!("{p} ps"), ok(HEALTHY));
    r.on(&format!("{p} logs"), ok(&format!("{SETUP_LINE}\n")));
    r.on_http(RELEASES, resp(200, &releases_json(tags)));
    for tag in tags {
        r.on_http(&raw(tag, ".env.example"), resp(200, ENV_EXAMPLE));
        r.on_http(&raw(tag, "docker-compose.yml"), resp(200, CADDY_COMPOSE));
        r.on_http(
            &raw(tag, "docker-compose.no-proxy.yml"),
            resp(200, NO_PROXY),
        );
        r.on_http(&raw(tag, "Caddyfile.split"), resp(200, "split\n"));
        r.on_http(&raw(tag, "Caddyfile.single"), resp(200, "single\n"));
    }
    r.on_http("https://", resp(200, "ok"));
    r.on_http("http://127.0.0.1:3000/healthz", resp(200, "ok"));
    r
}

fn ctx<'a>(dir: &Path, r: &'a FakeRunner, ui: &'a mut Ui) -> Ctx<'a> {
    Ctx {
        dir: dir.to_path_buf(),
        r,
        ui,
        dry_run: false,
    }
}

/// A Linux server, as root.
const SERVER: Machine = Machine {
    linux: true,
    root: true,
};

/// Run the flow with scripted answers in plain mode, on a Linux server as root, in a folder
/// that `--dir` does not name.
fn go(dir: &Path, r: &FakeRunner, force: bool, s: &mut Script) -> (Result<()>, Captured) {
    let search = Search::new(r, dir, false, None, dir);
    let (res, cap, _) = go_after(dir, r, force, s, &search);
    (res, cap)
}

/// [`go`] with its own search for a blog; the last value is the folder it ended in.
///
/// `dir` is the folder that later commands pick by themselves.
fn go_after(
    dir: &Path,
    r: &FakeRunner,
    force: bool,
    s: &mut Script,
    search: &Search,
) -> (Result<()>, Captured, PathBuf) {
    go_with(dir, r, force, s, search, false)
}

/// [`go`] with the language question.
fn go_asking(dir: &Path, r: &FakeRunner, s: &mut Script) -> (Result<()>, Captured) {
    let search = Search::new(r, dir, false, None, dir);
    let (res, cap, _) = go_with(dir, r, false, s, &search, true);
    (res, cap)
}

fn go_with(
    dir: &Path,
    r: &FakeRunner,
    force: bool,
    s: &mut Script,
    search: &Search,
    ask_lang: bool,
) -> (Result<()>, Captured, PathBuf) {
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let mut c = ctx(dir, r, &mut ui);
    let later = Later {
        usual: dir.into(),
        env: None,
    };
    let caller = Caller::new(true, None, later);
    let res = flow(&mut c, force, ask_lang, search, s, &SERVER, caller);
    let ended = c.dir;
    (res, cap, ended)
}

const SPLIT_CADDY: &[&str] = &[
    "Custom",
    "Split",
    "blog.example",
    "admin.example",
    "pages.example",
    "Bundled Caddy",
    "me@blog.example",
    "Its own",
    "",
];

fn env_of(dir: &Path) -> EnvFile {
    EnvFile::parse(&std::fs::read_to_string(dir.join(".env")).unwrap())
}

fn answers(dir: &Path) -> InitAnswers {
    InitAnswers {
        mode: DeployMode::Split,
        public_host: "blog.example".into(),
        admin_host: Some("admin.example".into()),
        pages_host: Some("pages.example".into()),
        proxy: Proxy::Caddy,
        acme_email: Some("me@blog.example".into()),
        data_path: format!("{}/data", dir.display()),
        publish: Vec::new(),
        network: None,
        network_new: false,
        network_subnet: None,
        trusted_proxies: Vec::new(),
    }
}

/// The `fpostctl.toml` of an init that stopped after `step`.
fn stopped_at(dir: &Path, step: u8) {
    CtlFile {
        proxy: Proxy::Caddy,
        mode: DeployMode::Split,
        channel: Channel::Stable,
        keep_snapshots: 5,
        publish: Vec::new(),
        network: None,
        lang: None,
        init_step: Some(step),
        answers: Some(answers(dir)),
        state: None,
        old_addresses: Vec::new(),
    }
    .save(dir)
    .unwrap();
}

fn tempdir() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().to_path_buf();
    (t, p)
}

#[test]
fn init_happy_path_caddy_split() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2", "v0.4.1", "v0.5.0-rc.1"]);
    let mut s = script(SPLIT_CADDY);
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();

    let env = env_of(&dir);
    assert_eq!(env.get("FEATHERPOST_VERSION").as_deref(), Some("0.4.2"));
    assert_eq!(env.get("DEPLOY_MODE").as_deref(), Some("split"));
    assert_eq!(env.get("ADMIN_HOST").as_deref(), Some("admin.example"));
    assert_eq!(env.get("CADDYFILE").as_deref(), Some("./Caddyfile.split"));
    let secret = env.get("SESSION_SECRET").unwrap();
    assert_eq!(secret.len(), 64);
    assert!(secret.chars().all(|c| c.is_ascii_hexdigit()));
    let errors: Vec<_> = env
        .check(DeployMode::Split, Proxy::Caddy)
        .into_iter()
        .filter(|f| f.level == Level::Error)
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    let mode = std::fs::metadata(dir.join(".env"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    for f in [
        "docker-compose.yml",
        "Caddyfile.split",
        "caddy.d/custom.caddy",
    ] {
        assert!(dir.join(f).is_file(), "{f} missing");
    }

    let file = CtlFile::load(&dir).unwrap().unwrap();
    assert_eq!(file.init_step, None);
    assert_eq!(file.channel, Channel::Stable);
    assert_eq!(file.state.unwrap().version, "0.4.2");

    let calls = r.calls();
    let p = format!("docker compose --project-directory {}", dir.display());
    let data = dir.join("data");
    assert!(calls.contains(&format!(
        "docker run --rm -v {}:/p alpine:3 sh -c mkdir -p \"/p/$1\" && chown 65532:65532 \"/p/$1\" && chmod 700 \"/p/$1\" _ data",
        dir.display()
    )), "{calls:#?}");
    assert!(calls.contains(&"docker info --format {{.ServerVersion}}".to_string()));
    assert!(!data.exists() || data.read_dir().unwrap().next().is_none());
    let up = calls.iter().position(|c| *c == format!("{p} up -d"));
    let pull = calls
        .iter()
        .position(|c| c.starts_with(&format!("{p} pull")));
    assert!(pull.is_some() && up.is_some() && pull < up, "{calls:#?}");
    assert!(calls.contains(&"GET https://admin.example/healthz".to_string()));

    let out = cap.out();
    assert!(
        out.contains("fpostctl run -- create-admin --username <you>"),
        "{out}"
    );
    let link = "https://admin.example/admin/setup?token=abc123";
    assert!(out.lines().any(|l| l == link), "{out}");
}

#[test]
fn init_refuses_when_done() {
    let (_t, dir) = deployment(5);
    let before = std::fs::read_to_string(dir.join(".env")).unwrap();
    let r = FakeRunner::new();
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    match run(&mut ctx(&dir, &r, &mut ui), false, false) {
        Err(CtlError::Usage(m)) => {
            assert!(m.contains("already set up"), "{m}");
            assert!(m.contains("0.4.2"), "{m}");
            for cmd in ["config check", "status", "update", "change-host", "restart"] {
                assert!(m.contains(cmd), "{m}");
            }
        }
        other => panic!("unexpected: {other:?}"),
    }
    assert!(r.calls().is_empty());
    assert_eq!(std::fs::read_to_string(dir.join(".env")).unwrap(), before);
}

#[test]
fn init_needs_a_terminal() {
    let (_t, dir) = tempdir();
    let r = FakeRunner::new();
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    match run(&mut ctx(&dir, &r, &mut ui), false, false) {
        Err(CtlError::Usage(m)) => assert!(m.contains("init needs a terminal"), "{m}"),
        other => panic!("unexpected: {other:?}"),
    }
    assert!(r.calls().is_empty());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
}

#[test]
fn init_resume_continues_from_saved_step() {
    let (_t, dir) = tempdir();
    stopped_at(&dir, 4);
    std::fs::write(
        dir.join(".env"),
        format!(
            "DEPLOY_MODE=split\nPUBLIC_HOST=blog.example\nADMIN_HOST=admin.example\n\
             PAGES_HOST=pages.example\nSESSION_SECRET=kept-secret-kept-secret-kept-secret\n\
             FEATHERPOST_VERSION=0.4.1\nDATA_PATH={}/data\n",
            dir.display()
        ),
    )
    .unwrap();
    std::fs::write(dir.join("docker-compose.yml"), "services: {}\n").unwrap();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    std::fs::write(dir.join("data/featherpost.db"), "db").unwrap();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&["Continue"]);
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();

    assert_eq!(s.asked.len(), 1, "{:?}", s.asked);
    assert!(s.answers.is_empty());
    let calls = r.calls();
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("GET https://api.github.com"))
    );
    assert!(!calls.iter().any(|c| c.starts_with("ss ")));
    assert!(!calls.iter().any(|c| c.starts_with("docker run")));
    assert!(calls.iter().any(|c| c.ends_with(" up -d")), "{calls:#?}");
    assert!(
        cap.out().contains("existing data will be used"),
        "{}",
        cap.out()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("data/featherpost.db")).unwrap(),
        "db"
    );
    let file = CtlFile::load(&dir).unwrap().unwrap();
    assert_eq!(file.init_step, None);
    assert_eq!(file.state.unwrap().version, "0.4.1");
}

#[test]
fn init_resume_can_quit() {
    let (_t, dir) = tempdir();
    stopped_at(&dir, 2);
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&["Quit"]);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    assert!(r.calls().is_empty());
    assert!(!dir.join(".env").exists());
    assert_eq!(CtlFile::load(&dir).unwrap().unwrap().init_step, Some(2));
}

#[test]
fn init_start_over_keeps_session_secret() {
    for force in [false, true] {
        let (_t, dir) = tempdir();
        stopped_at(&dir, 5);
        let old = format!(
            "DEPLOY_MODE=split\nPUBLIC_HOST=old.example\nSESSION_SECRET=existing-secret-existing-secret-1\n\
             FEATHERPOST_VERSION=0.4.1\nDATA_PATH={}/data\nMY_OWN=keep me\n",
            dir.display()
        );
        std::fs::write(dir.join(".env"), &old).unwrap();
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("data/featherpost.db"), "db").unwrap();
        std::fs::create_dir_all(dir.join("caddy.d")).unwrap();
        std::fs::write(dir.join("caddy.d/custom.caddy"), "mine\n").unwrap();
        let r = machine(&dir, &["v0.4.2"]);
        let mut answers = if force { vec![] } else { vec!["Start over"] };
        answers.extend([
            "Custom",
            "Split",
            "",
            "",
            "",
            "Bundled Caddy",
            "",
            "Its own",
            "",
        ]);
        let mut s = script(&answers);
        let (res, cap) = go(&dir, &r, force, &mut s);
        res.unwrap();

        // The saved answers are offered as defaults.
        // Defaults come from .env first, then from the saved answers.
        let default = |w: &str| {
            s.asked
                .iter()
                .find(|(p, _)| p.contains(w))
                .unwrap()
                .1
                .clone()
        };
        assert_eq!(default("Public host").as_deref(), Some("old.example"));
        assert_eq!(default("Admin host").as_deref(), Some("admin.example"));
        let env = env_of(&dir);
        assert_eq!(
            env.get("SESSION_SECRET").as_deref(),
            Some("existing-secret-existing-secret-1")
        );
        assert_eq!(env.get("PUBLIC_HOST").as_deref(), Some("old.example"));
        assert_eq!(env.get("MY_OWN").as_deref(), Some("keep me"));
        assert_eq!(env.get("ADMIN_HOST").as_deref(), Some("admin.example"));
        assert_eq!(env.get("FEATHERPOST_VERSION").as_deref(), Some("0.4.2"));
        assert!(!cap.out().contains("existing-secret"));
        assert_eq!(
            std::fs::read_to_string(dir.join("data/featherpost.db")).unwrap(),
            "db"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("caddy.d/custom.caddy")).unwrap(),
            "mine\n"
        );
        assert!(dir.join("Caddyfile.split").is_file());
    }
}

#[test]
fn init_no_stable_release_uses_rc_channel() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.5.0-rc.2", "v0.5.0-rc.1"]);
    let mut s = script(SPLIT_CADDY);
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    assert_eq!(
        env_of(&dir).get("FEATHERPOST_VERSION").as_deref(),
        Some("0.5.0-rc.2")
    );
    let file = CtlFile::load(&dir).unwrap().unwrap();
    assert_eq!(file.channel, Channel::Rc);
    assert_eq!(
        file.state,
        Some(RunState {
            version: "0.5.0-rc.2".into(),
            previous_version: None,
            last_update_snapshot: None,
            image: None,
            pending_version: None,
        })
    );
    assert!(
        cap.out().contains("warning: no stable release"),
        "{}",
        cap.out()
    );
}

#[test]
fn init_waits_for_dns_and_can_continue_anyway() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on_resolve("admin.example", vec!["198.51.100.9".parse().unwrap()]);
    r.on_resolve("pages.example", vec![]);
    let mut s = script(&[SPLIT_CADDY, &["Continue anyway"]].concat());
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    assert!(s.answers.is_empty());
    let out = cap.out();
    for host in ["admin.example", "pages.example"] {
        let record = |l: &str| l.split_whitespace().eq(["A", host, HERE]);
        assert!(out.lines().any(record), "{host}: {out}");
    }
    assert!(
        out.contains("admin.example points to 198.51.100.9"),
        "{out}"
    );
    assert!(out.contains("pages.example does not resolve"), "{out}");
    assert!(!out.contains("warning: blog.example"), "{out}");
    assert_eq!(count(&r, "sleep 10000ms"), 12);
    assert!(CtlFile::load(&dir).unwrap().unwrap().state.is_some());
}

#[test]
fn init_that_quits_at_dns_checks_it_again_later() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on_resolve("admin.example", vec![]);
    let mut s = script(&[SPLIT_CADDY, &["Quit and continue later"]].concat());
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    let hint = "To continue: `fpostctl init`";
    assert!(cap.out().contains(hint), "{}", cap.out());
    assert_eq!(CtlFile::load(&dir).unwrap().unwrap().init_step, Some(1));
    assert!(!dir.join(".env").exists());

    // Still wrong: the check runs again.
    let mut s = script(&["Continue from step 2", "Quit and continue later"]);
    go(&dir, &r, false, &mut s).0.unwrap();
    assert!(s.answers.is_empty());
    assert_eq!(CtlFile::load(&dir).unwrap().unwrap().init_step, Some(1));

    r.on_resolve("admin.example", vec![HERE.parse().unwrap()]);
    let mut s = script(&["Continue from step 2"]);
    go(&dir, &r, false, &mut s).0.unwrap();
    assert!(CtlFile::load(&dir).unwrap().unwrap().state.is_some());
}

#[test]
fn init_cannot_tell_dns_or_ports_is_warning() {
    let (_t, dir) = tempdir();
    let r = base(&dir, &["v0.4.2"]);
    let missing = Out {
        code: 127,
        stdout: String::new(),
        stderr: "not found".into(),
    };
    r.on("ss -ltnH", missing.clone());
    r.on("ip -j addr", missing);
    let mut s = script(SPLIT_CADDY);
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    let out = cap.out();
    assert!(out.contains("warning: cannot tell whether ports"), "{out}");
    assert!(
        out.contains("warning: cannot read this machine's addresses"),
        "{out}"
    );
    assert!(!r.calls().iter().any(|c| c.starts_with("resolve ")));
}

#[test]
fn init_busy_port_fails_before_writing() {
    let (_t, dir) = tempdir();
    let r = base(&dir, &["v0.4.2"]);
    r.on(
        "ss -ltnH",
        ok("LISTEN 0 511 0.0.0.0:80 0.0.0.0:*\nLISTEN 0 511 [::]:443 [::]:*\n"),
    );
    r.on("ip -j addr", ok(&ip_json()));
    // `ps` lists only the app: no Caddy of this deployment holds the ports.
    let mut s = script(SPLIT_CADDY);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    match res {
        Err(CtlError::Failed(m)) => assert!(m.contains("80") && m.contains("443"), "{m}"),
        other => panic!("unexpected: {other:?}"),
    }
    assert!(!dir.join(".env").exists());
    assert_eq!(CtlFile::load(&dir).unwrap().unwrap().init_step, Some(1));
}

#[test]
fn init_none_proxy_skips_ports_and_dns() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&[
        "Custom",
        "Single",
        "blog.example",
        "None",
        "On this server",
        "Its own",
        "",
    ]);
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    assert!(s.answers.is_empty());
    assert!(!s.asked.iter().any(|(p, _)| p.contains("ACME")));
    let calls = r.calls();
    for c in &calls {
        assert!(
            !c.starts_with("ss ") && !c.starts_with("ip ") && !c.starts_with("resolve "),
            "{c}"
        );
    }
    assert!(calls.contains(&"GET http://127.0.0.1:3000/healthz (Host: blog.example)".to_string()));
    let env = env_of(&dir);
    assert_eq!(env.get("CADDYFILE"), None);
    assert_eq!(env.get("DEPLOY_MODE").as_deref(), Some("single"));
    assert_eq!(env.get("ADMIN_HOST").as_deref(), Some(""));
    assert_eq!(
        std::fs::read_to_string(dir.join("docker-compose.yml")).unwrap(),
        NO_PROXY
    );
    assert!(!dir.join("Caddyfile.single").exists());
    let out = cap.out();
    assert!(out.contains("Nginx example"), "{out}");
    assert_eq!(CtlFile::load(&dir).unwrap().unwrap().proxy, Proxy::None);
}

#[test]
fn init_start_over_cannot_change_mode_or_hosts() {
    let cases: [(&[&'static str], &str); 2] = [
        (&["Start over", "Custom", "Single"], "DEPLOY_MODE=split"),
        (
            &["Start over", "Custom", "Split", "new.example"],
            "PUBLIC_HOST=blog.example",
        ),
    ];
    for (answers, said) in cases {
        let (_t, dir) = tempdir();
        stopped_at(&dir, 5);
        let toml = std::fs::read_to_string(dir.join("fpostctl.toml")).unwrap();
        let env = "DEPLOY_MODE=split\nPUBLIC_HOST=blog.example\nSESSION_SECRET=s\n";
        std::fs::write(dir.join(".env"), env).unwrap();
        let r = machine(&dir, &["v0.4.2"]);
        let mut s = script(answers);
        let (res, _cap) = go(&dir, &r, false, &mut s);
        match res {
            Err(CtlError::Usage(m)) => {
                assert!(m.contains(&format!("the existing .env says {said}")), "{m}");
                assert!(
                    m.contains("then change it with `fpostctl change-host`"),
                    "{m}"
                );
                assert!(!m.contains("not available"), "{m}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(r.calls()[..3], DETECTION, "only Docker was looked at");
        assert_eq!(r.calls()[3..], [PS]);
        assert_eq!(std::fs::read_to_string(dir.join(".env")).unwrap(), env);
        assert_eq!(
            std::fs::read_to_string(dir.join("fpostctl.toml")).unwrap(),
            toml
        );
    }
}

#[test]
fn init_docker_without_daemon_access_fails() {
    let (_t, dir) = tempdir();
    let r = docker(ok(DOCKER), ok(COMPOSE), failed(1, DENIED));
    let mut s = script(SPLIT_CADDY);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    match res {
        Err(CtlError::Failed(m)) => {
            assert!(m.contains("this user cannot use it"), "{m}");
            assert!(m.contains("sudo usermod -aG docker $USER"), "{m}");
        }
        other => panic!("unexpected: {other:?}"),
    }
    assert!(s.asked.is_empty(), "{:?}", s.asked);
    assert!(!dir.join(".env").exists());
}

#[test]
fn init_rejects_unsafe_data_path_from_env() {
    let (_t, dir) = tempdir();
    stopped_at(&dir, 4);
    std::fs::write(
        dir.join(".env"),
        "DEPLOY_MODE=split\nPUBLIC_HOST=blog.example\nFEATHERPOST_VERSION=0.4.1\n\
         DATA_PATH='/srv/my data;reboot'\n",
    )
    .unwrap();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&["Continue"]);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    match res {
        Err(CtlError::Usage(m)) => assert!(m.contains("DATA_PATH"), "{m}"),
        other => panic!("unexpected: {other:?}"),
    }
    assert!(!r.calls().iter().any(|c| c.starts_with("docker run")));
    assert_eq!(CtlFile::load(&dir).unwrap().unwrap().init_step, Some(4));
}

#[test]
fn init_single_mode_keeps_sample_hosts_out_of_existing_env() {
    let (_t, dir) = tempdir();
    std::fs::write(
        dir.join(".env"),
        "DEPLOY_MODE=single\nPUBLIC_HOST=blog.example\n",
    )
    .unwrap();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&[
        "Custom",
        "Single",
        "",
        "None",
        "On this server",
        "Its own",
        "",
    ]);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    let env = env_of(&dir);
    assert_eq!(env.get("ADMIN_HOST").as_deref(), Some(""));
    assert_eq!(env.get("PAGES_HOST").as_deref(), Some(""));
    assert_eq!(env.get("PUBLIC_HOST").as_deref(), Some("blog.example"));
}

#[test]
fn listening_ports_are_parsed() {
    let ss = "LISTEN 0 4096 0.0.0.0:8080 0.0.0.0:*\nLISTEN 0 511 [::]:443 [::]:*\n\
              LISTEN 0 511 127.0.0.1:80 0.0.0.0:*\n";
    assert_eq!(probe::busy_ports(ss), vec![443, 80]);
    assert!(probe::busy_ports("").is_empty());
}

#[test]
fn init_without_caddy_publishes_the_app_on_more_addresses() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&[
        "Custom",
        "Single",
        "blog.example",
        "None",
        "From other servers",
        "10.0.0.5:3000, 10.8.0.5:3000",
        "10.0.0.2",
        "Its own",
        "",
    ]);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    let compose = std::fs::read_to_string(dir.join("docker-compose.yml")).unwrap();
    assert!(compose.contains("- \"127.0.0.1:3000:3000\"\n"), "{compose}");
    assert!(
        compose.contains("- \"10.0.0.5:3000:3000\"  # fpostctl publish"),
        "{compose}"
    );
    assert!(
        compose.contains("- \"10.8.0.5:3000:3000\"  # fpostctl publish"),
        "{compose}"
    );
    let file = CtlFile::load(&dir).unwrap().unwrap();
    assert_eq!(file.publish, ["10.0.0.5:3000", "10.8.0.5:3000"]);
    assert_eq!(
        env_of(&dir).get("TRUSTED_PROXIES").as_deref(),
        Some("10.0.0.2")
    );
}

#[test]
fn a_folder_that_cannot_be_created_is_named_with_the_way_out() {
    let tmp = tempfile::tempdir().unwrap();
    let blocker = tmp.path().join("file");
    std::fs::write(&blocker, "").unwrap();
    let err = create_deployment_dir(&blocker.join("deploy"))
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with(&format!(
            "cannot create the deployment folder {}: ",
            blocker.join("deploy").display()
        )),
        "{err}"
    );
    assert!(err.contains("--dir or FPOSTCTL_DIR"), "{err}");
}

const NETWORKS: &str = "bridge\tbridge\nhost\thost\nnone\tnull\nproxy\tbridge\nrest-net\tbridge\n\
                        lan\tmacvlan\nswarm\toverlay\n";

#[test]
fn init_joins_a_docker_network_that_is_there() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on("docker network ls", ok(NETWORKS));
    let mut s = script(&[
        "Custom",
        "Single",
        "blog.example",
        "None",
        "On this server",
        "Join proxy",
        "172.20.0.5",
        "",
    ]);
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    assert!(s.answers.is_empty());
    let env = std::fs::read_to_string(dir.join(".env")).unwrap();
    assert!(env.contains("\nTRUSTED_PROXIES=172.20.0.5\n"), "{env}");
    assert!(
        cap.out().contains("the address 172.20.0.5 on proxy")
            || cap.err().contains("the address 172.20.0.5 on proxy"),
        "{}{}",
        cap.out(),
        cap.err()
    );
    let compose = std::fs::read_to_string(dir.join("docker-compose.yml")).unwrap();
    assert!(
        compose.contains("  featherpost:\n    networks:  # fpostctl network\n")
            && compose.contains("-app]  # fpostctl network\n"),
        "{compose}"
    );
    assert!(
        compose.ends_with("  fpostctl-shared:\n    name: proxy\n    external: true\n"),
        "{compose}"
    );
    let file = CtlFile::load(&dir).unwrap().unwrap();
    assert_eq!(file.network.as_deref(), Some("proxy"));
    assert!(
        !r.calls()
            .iter()
            .any(|c| c.starts_with("docker network create"))
    );
    let out = cap.out();
    let alias = format!(
        "reverse_proxy {}",
        crate::templates::network_app(&crate::templates::compose_project(&dir))
    );
    assert!(out.contains(&alias), "{out}");
}

#[test]
fn init_creates_a_new_network_with_its_subnet_before_starting() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on("docker network ls", ok(NETWORKS));
    r.on(
        "docker network inspect",
        Out {
            code: 1,
            stdout: String::new(),
            stderr: "Error: No such network: blog-net".into(),
        },
    );
    r.on("docker network create", ok("abc123\n"));
    let mut s = script(&[
        "Custom",
        "Split",
        "blog.example",
        "admin.example",
        "pages.example",
        "Bundled Caddy",
        "me@blog.example",
        "Create a new network",
        "blog-net",
        "Set a subnet",
        "172.30.0.0/24",
        "",
    ]);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    let calls = r.calls();
    let create = calls
        .iter()
        .position(|c| c == "docker network create --subnet 172.30.0.0/24 blog-net")
        .unwrap_or_else(|| panic!("{calls:?}"));
    let up = calls.iter().position(|c| c.contains(" up")).unwrap();
    assert!(create < up, "{calls:?}");
    let compose = std::fs::read_to_string(dir.join("docker-compose.yml")).unwrap();
    assert!(
        compose.contains("name: blog-net\n    external: true")
            && compose.contains("  caddy:\n    networks: [default, fpostctl-shared]")
            && !compose.contains("  featherpost:\n    networks:"),
        "{compose}"
    );
    let file = CtlFile::load(&dir).unwrap().unwrap();
    assert_eq!(file.network.as_deref(), Some("blog-net"));
}

#[test]
fn a_shared_network_without_a_proxy_address_keeps_trusted_proxies_unset() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on("docker network ls", ok(NETWORKS));
    let mut s = script(&[
        "Custom",
        "Single",
        "blog.example",
        "None",
        "On this server",
        "Join proxy",
        "<empty>",
        "",
    ]);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    assert!(s.answers.is_empty());
    let env = std::fs::read_to_string(dir.join(".env")).unwrap();
    assert!(!env.contains("\nTRUSTED_PROXIES="), "{env}");
}

#[test]
fn joinable_networks_leave_out_other_featherpost_deployments() {
    let r = FakeRunner::new();
    r.on(
        "docker network ls",
        ok(&format!(
            "{NETWORKS}blog2_default\tbridge\nshop_default\tbridge\n"
        )),
    );
    r.on(
        "docker container ls",
        ok("blog2\tghcr.io/featherpost/featherpost:0.4.0-rc.7\n\
            shop\tnginx:1\n\
            \tredis:7\n"),
    );
    let got: Vec<String> = super::ask::joinable_networks(&r, "mysite")
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(got, ["proxy", "rest-net", "shop_default"]);
}

#[test]
fn joinable_networks_leave_out_dockers_own_and_this_folders() {
    let r = FakeRunner::new();
    r.on(
        "docker network ls",
        ok(&format!(
            "{NETWORKS}mysite_default\tbridge\nother_default\tbridge\n"
        )),
    );
    let got: Vec<String> = super::ask::joinable_networks(&r, "mysite")
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(got, ["other_default", "proxy", "rest-net"]);
    assert!(super::ask::joinable_networks(&FakeRunner::new(), "x").is_empty());
}

#[test]
fn the_shared_network_note_follows_trusted_proxies() {
    use super::ask::{Trust, shared_note};
    let t = "blog-app:3000";
    let (warn, none) = shared_note("proxy", Proxy::None, &Trust::default(), t);
    assert!(
        warn && none.contains("without TRUSTED_PROXIES the app believes"),
        "{none}"
    );
    assert!(none.contains("fpostctl config publish --proxy"), "{none}");
    let c = vec!["172.31.250.50".to_string()];
    let (warn, set) = shared_note(
        "proxy",
        Proxy::None,
        &Trust {
            remote: &[],
            container: &c,
        },
        t,
    );
    assert!(
        warn && set.contains("the address 172.31.250.50 on proxy"),
        "{set}"
    );
    let r = vec!["10.0.0.2".to_string()];
    let (_, remote) = shared_note(
        "proxy",
        Proxy::None,
        &Trust {
            remote: &r,
            container: &[],
        },
        t,
    );
    assert!(
        remote.contains("only from 10.0.0.2") && remote.contains("--proxy 10.0.0.2,<IP>"),
        "{remote}"
    );
    assert!(!remote.contains("give your proxy container the address 10.0.0.2"));
    let (warn, caddy) = shared_note("proxy", Proxy::Caddy, &Trust::default(), t);
    assert!(
        !warn && caddy.starts_with("Only Caddy joins proxy"),
        "{caddy}"
    );
}

#[test]
fn init_does_not_replace_a_compose_file_it_did_not_write() {
    let (_t, dir) = tempdir();
    std::fs::write(dir.join("docker-compose.yml"), "services: {}\n").unwrap();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&[]);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    assert!(
        matches!(res, Err(CtlError::Usage(ref m)) if m.contains("docker-compose.yml") && m.contains("--force")),
        "{res:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("docker-compose.yml")).unwrap(),
        "services: {}\n"
    );
    assert!(r.calls().is_empty());
}

#[test]
fn start_over_with_caddy_empties_an_old_trusted_proxies() {
    let (_t, dir) = tempdir();
    stopped_at(&dir, 5);
    let old = format!(
        "DEPLOY_MODE=split\nPUBLIC_HOST=old.example\nSESSION_SECRET=existing-secret-existing-secret-1\n\
         FEATHERPOST_VERSION=0.4.1\nDATA_PATH={}/data\nTRUSTED_PROXIES=10.0.0.2\n",
        dir.display()
    );
    std::fs::write(dir.join(".env"), &old).unwrap();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&[
        "Start over",
        "Custom",
        "Split",
        "",
        "",
        "",
        "Bundled Caddy",
        "",
        "Its own",
        "",
    ]);
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    let env = std::fs::read_to_string(dir.join(".env")).unwrap();
    assert!(env.contains("\nTRUSTED_PROXIES=\n"), "{env}");
    let all = format!("{}{}", cap.out(), cap.err());
    assert!(all.contains("TRUSTED_PROXIES was `10.0.0.2`"), "{all}");
}

#[test]
fn a_remote_proxy_and_a_proxy_container_are_both_trusted() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on("docker network ls", ok(NETWORKS));
    let mut s = script(&[
        "Custom",
        "Single",
        "blog.example",
        "None",
        "From other servers",
        "10.0.0.5:3000",
        "10.0.0.2",
        "Join proxy",
        "172.20.0.5",
        "",
    ]);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    assert!(s.answers.is_empty());
    let env = std::fs::read_to_string(dir.join(".env")).unwrap();
    assert!(
        env.contains("\nTRUSTED_PROXIES=10.0.0.2,172.20.0.5\n"),
        "{env}"
    );
    let asked: Vec<&str> = s.asked.iter().map(|(p, _)| p.as_str()).collect();
    assert!(
        asked
            .iter()
            .any(|p| p.starts_with("Your proxy container's address on proxy")),
        "{asked:?}"
    );
}

/// The commands that look for a ready Docker, in order.
const DETECTION: [&str; 3] = [
    "docker --version",
    "docker compose version",
    "docker info --format {{.ServerVersion}}",
];
const DOCKER: &str = "Docker version 27.3.1, build ce12230";
const COMPOSE: &str = "Docker Compose version v2.30.0";
const DENIED: &str = "permission denied while trying to connect to the Docker daemon";
const NO_DAEMON: &str = "Cannot connect to the Docker daemon. Is the docker daemon running?";
const GET_DOCKER: &str = "https://get.docker.com";

fn failed(code: i32, stderr: &str) -> Out {
    Out {
        code,
        stdout: String::new(),
        stderr: stderr.into(),
    }
}

/// A machine whose Docker gives these answers to the three commands of [`DETECTION`].
fn docker(version: Out, compose: Out, info: Out) -> FakeRunner {
    let r = FakeRunner::new();
    r.on(DETECTION[0], version);
    r.on(DETECTION[1], compose);
    r.on("docker info", info);
    r
}

/// `ensure_docker` with scripted answers.
fn ensure(r: &FakeRunner, m: &Machine, answers: &[&'static str]) -> (Result<()>, Script, String) {
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let mut s = script(answers);
    let res = ensure_docker(&mut ctx(Path::new("/x"), r, &mut ui), &mut s, m);
    (res, s, cap.out())
}

/// The message of a run that failed (exit 1).
fn failure(res: Result<()>) -> String {
    match res {
        Err(CtlError::Failed(m)) => m,
        other => panic!("unexpected: {other:?}"),
    }
}

/// How many calls start with `prefix`.
fn count(r: &FakeRunner, prefix: &str) -> usize {
    r.calls().iter().filter(|c| c.starts_with(prefix)).count()
}

#[test]
fn docker_states_are_told_apart() {
    let up = || ok("27.3.1\n");
    let state = |v, c, i| detect(&docker(v, c, i));
    let gone = || failed(127, "not found");
    assert_eq!(state(ok(DOCKER), ok(COMPOSE), up()), DockerState::Ready);
    assert_eq!(state(gone(), gone(), gone()), DockerState::Missing);
    let none = FakeRunner::new();
    none.absent("docker");
    assert_eq!(detect(&none), DockerState::Missing);
    assert_eq!(
        state(ok("podman version 4.9.3"), ok(COMPOSE), up()),
        DockerState::Podman
    );
    let mut emulated = ok("version 4.9.3");
    emulated.stderr = "Emulate Docker CLI using Podman.".into();
    assert_eq!(state(emulated, ok(COMPOSE), up()), DockerState::Podman);
    assert_eq!(
        state(ok(DOCKER), failed(1, "not a docker command"), up()),
        DockerState::NoCompose
    );
    assert_eq!(
        state(ok(DOCKER), ok(COMPOSE), failed(1, DENIED)),
        DockerState::NoAccess
    );
    assert_eq!(
        state(ok(DOCKER), ok(COMPOSE), failed(1, NO_DAEMON)),
        DockerState::Stopped
    );
}

#[test]
fn a_ready_docker_is_never_installed_or_restarted() {
    for root in [true, false] {
        for linux in [true, false] {
            let r = docker(ok(DOCKER), ok(COMPOSE), ok("27.3.1\n"));
            let (res, s, out) = ensure(&r, &Machine { linux, root }, &[]);
            res.unwrap();
            assert!(s.asked.is_empty(), "{:?}", s.asked);
            assert_eq!(r.calls(), DETECTION);
            assert_eq!(out.contains("ok: This machine is supported – "), linux);
        }
    }
}

#[test]
fn docker_is_installed_only_after_yes() {
    let machine = || {
        let r = docker(failed(127, ""), ok(COMPOSE), ok("27.3.1\n"));
        r.on(DETECTION[0], ok(DOCKER));
        r.on_http(GET_DOCKER, resp(200, "echo install\n"));
        r.on("sh ", ok(""));
        r
    };
    let r = machine();
    let (res, s, _) = ensure(&r, &SERVER, &["No"]);
    failure(res);
    assert_eq!(s.asked.len(), 1);
    assert_eq!(r.calls(), [DETECTION[0]]);

    let r = machine();
    let (res, s, _) = ensure(&r, &SERVER, &["Yes"]);
    res.unwrap();
    assert_eq!(s.asked.len(), 1);
    assert_eq!(count(&r, &format!("GET {GET_DOCKER}")), 1);
    assert_eq!(count(&r, "sh "), 1);
    assert_eq!(count(&r, "systemctl"), 0);
}

#[test]
fn the_yes_flag_does_not_install_or_start_docker() {
    for version in [failed(127, ""), ok(DOCKER)] {
        let r = docker(version, ok(COMPOSE), failed(1, NO_DAEMON));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let mut c = ctx(Path::new("/x"), &r, &mut ui);
        ensure_docker(&mut c, &mut Terminal, &SERVER).unwrap_err();
        assert!(r.calls().iter().all(|c| c.starts_with("docker ")));
    }
}

#[test]
fn a_docker_that_is_installed_but_stopped_is_started_without_a_second_question() {
    let r = docker(failed(127, ""), ok(COMPOSE), failed(1, NO_DAEMON));
    r.on(DETECTION[0], ok(DOCKER));
    r.on("docker info", ok("27.3.1\n"));
    r.on_http(GET_DOCKER, resp(200, "echo install\n"));
    r.on("sh ", ok(""));
    r.on("systemctl", ok(""));
    let (res, s, _) = ensure(&r, &SERVER, &["Yes"]);
    res.unwrap();
    assert_eq!(s.asked.len(), 1);
    assert_eq!(count(&r, "systemctl enable --now docker"), 1);
}

#[test]
fn a_failed_docker_install_shows_its_last_lines() {
    let r = docker(failed(127, ""), ok(COMPOSE), ok(""));
    r.on_http(GET_DOCKER, resp(200, "exit 1\n"));
    let lines: Vec<String> = (1..=30).map(|n| format!("<line {n}>")).collect();
    r.on("sh ", failed(1, &lines.join("\n")));
    let (res, _, _) = ensure(&r, &SERVER, &["Yes"]);
    let m = failure(res);
    assert!(m.contains(&lines[20..].join("\n")), "{m}");
    assert!(!m.contains("<line 1>") && !m.contains("<line 20>"), "{m}");
    let calls = r.calls();
    let file = calls.iter().find_map(|c| c.strip_prefix("sh ")).unwrap();
    assert!(!Path::new(file).parent().unwrap().exists(), "{file}");
}

#[test]
fn a_docker_script_that_cannot_be_downloaded_is_not_run() {
    let r = docker(failed(127, ""), ok(COMPOSE), ok(""));
    r.on_http(GET_DOCKER, Err("HTTP 503".into()));
    let (res, _, _) = ensure(&r, &SERVER, &["Yes"]);
    let m = failure(res);
    assert!(m.contains(GET_DOCKER) && m.contains("HTTP 503"), "{m}");
    assert_eq!(count(&r, "sh "), 0);
}

#[test]
fn an_install_that_leaves_no_docker_is_a_failure() {
    let r = docker(failed(127, ""), ok(COMPOSE), ok(""));
    r.on_http(GET_DOCKER, resp(200, "true\n"));
    r.on("sh ", ok(""));
    let (res, s, _) = ensure(&r, &SERVER, &["Yes"]);
    let m = failure(res);
    assert!(m.contains("still not"), "{m}");
    assert_eq!(s.asked.len(), 1);
    assert_eq!(count(&r, "sh "), 1);
}

#[test]
fn the_docker_script_is_private_and_removed() {
    let file = ScriptFile::new(b"echo hi\n").unwrap();
    let path = file.path();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "echo hi\n");
    assert_eq!(mode(&path), 0o600);
    let folder = path.parent().unwrap();
    assert_eq!(mode(folder), 0o700);
    drop(file);
    assert!(!folder.exists());
}

#[test]
fn a_stopped_docker_is_started_not_reinstalled() {
    let machine = || {
        let r = docker(ok(DOCKER), ok(COMPOSE), failed(1, NO_DAEMON));
        r.on("systemctl", ok(""));
        r
    };
    let r = machine();
    r.on("docker info", failed(1, NO_DAEMON));
    r.on("docker info", ok("27.3.1\n"));
    let (res, s, _) = ensure(&r, &SERVER, &["Yes"]);
    res.unwrap();
    assert_eq!(s.asked.len(), 1);
    assert_eq!(count(&r, "systemctl enable --now docker"), 1);
    assert_eq!(count(&r, "sleep 2000ms"), 1);
    assert_eq!(count(&r, "sh "), 0);
    assert_eq!(count(&r, "GET "), 0);

    let r = machine();
    failure(ensure(&r, &SERVER, &["No"]).0);
    assert_eq!(count(&r, "systemctl"), 0);
}

#[test]
fn a_docker_that_does_not_start_is_a_failure() {
    // It never answers: 30 seconds, one look every 2.
    let r = docker(ok(DOCKER), ok(COMPOSE), failed(1, NO_DAEMON));
    r.on("systemctl", ok(""));
    let m = failure(ensure(&r, &SERVER, &["Yes"]).0);
    assert!(m.contains("30 seconds"), "{m}");
    assert_eq!(count(&r, "sleep 2000ms"), 15);

    let r = docker(ok(DOCKER), ok(COMPOSE), failed(1, NO_DAEMON));
    r.on("systemctl", failed(1, "Unit docker.service is masked."));
    let m = failure(ensure(&r, &SERVER, &["Yes"]).0);
    assert!(m.contains("Unit docker.service is masked."), "{m}");
    assert_eq!(count(&r, "sleep"), 0);
}

#[test]
fn without_root_the_sudo_command_is_named() {
    let user = Machine {
        linux: true,
        root: false,
    };
    let r = docker(failed(127, ""), ok(COMPOSE), ok(""));
    let (res, s, _) = ensure(&r, &user, &[]);
    let m = failure(res);
    assert!(m.contains("sudo fpostctl init"), "{m}");
    assert!(s.asked.is_empty());

    let r = docker(ok(DOCKER), ok(COMPOSE), failed(1, NO_DAEMON));
    let m = failure(ensure(&r, &user, &[]).0);
    assert!(m.contains("sudo systemctl enable --now docker"), "{m}");
}

#[test]
fn a_docker_that_fpostctl_cannot_set_up_is_explained() {
    let mac = Machine {
        linux: false,
        root: true,
    };
    let said = |r: FakeRunner, m: &Machine| {
        let (res, s, _) = ensure(&r, m, &[]);
        assert!(s.asked.is_empty());
        assert!(r.calls().iter().all(|c| c.starts_with("docker ")));
        failure(res)
    };
    let m = said(docker(failed(127, ""), ok(""), ok("")), &mac);
    assert!(m.contains("Docker Desktop"), "{m}");
    let m = said(docker(ok(DOCKER), ok(""), failed(1, NO_DAEMON)), &mac);
    assert!(m.contains("open -a Docker"), "{m}");
    let m = said(docker(ok(DOCKER), failed(1, ""), ok("")), &SERVER);
    assert!(
        m.contains("https://docs.docker.com/compose/install/linux/"),
        "{m}"
    );
    let m = said(docker(ok("podman version 5"), ok(""), ok("")), &SERVER);
    assert!(m.contains("Podman is not supported yet"), "{m}");
}

#[test]
fn docker_setup_speaks_vietnamese() {
    crate::i18n::set(crate::i18n::Lang::Vi);
    let r = docker(failed(127, ""), ok(COMPOSE), ok(""));
    let (res, s, out) = ensure(&r, &SERVER, &["Không"]);
    failure(res);
    assert!(s.asked[0].0.contains("chưa có Docker"), "{:?}", s.asked);
    assert!(out.contains("Máy phù hợp – "), "{out}");
}

#[test]
fn the_system_name_is_read_from_os_release() {
    let text = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nID=ubuntu\n";
    assert_eq!(pretty_name(text).as_deref(), Some("Ubuntu 24.04.1 LTS"));
    assert_eq!(
        pretty_name("PRETTY_NAME='Alpine'\n").as_deref(),
        Some("Alpine")
    );
    assert_eq!(pretty_name("PRETTY_NAME=\"\"\n"), None);
    assert_eq!(pretty_name("ID=x\n"), None);
}

#[test]
fn a_resumed_init_checks_docker_again() {
    let (_t, dir) = tempdir();
    stopped_at(&dir, 4);
    let r = docker(ok(DOCKER), ok(COMPOSE), failed(1, NO_DAEMON));
    let mut s = script(&["Continue", "No"]);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    failure(res);
    assert!(s.answers.is_empty());
    assert_eq!(r.calls(), DETECTION);
    assert_eq!(CtlFile::load(&dir).unwrap().unwrap().init_step, Some(4));
}

/// The search for containers, as `in_docker` runs it.
const PS: &str = r#"docker ps -a --format {{.Names}}\t{{.Label "com.docker.compose.project.working_dir"}}\t{{.Image}}"#;
const IMAGE: &str = "ghcr.io/featherpost/featherpost:0.4.2";

fn refused(res: Result<()>) -> String {
    match res {
        Err(CtlError::Usage(m)) => m,
        other => panic!("unexpected: {other:?}"),
    }
}

/// A home folder of `kei` with an empty `featherpost` in it, and a machine that knows it.
fn kei(dir: &Path) -> (tempfile::TempDir, PathBuf, FakeRunner) {
    let (t, home) = tempdir();
    let blog = home.join("featherpost");
    std::fs::create_dir(&blog).unwrap();
    let r = machine(dir, &["v0.4.2"]);
    r.on(
        "getent passwd kei",
        ok(&format!(
            "kei:x:1000:1000:Kei,,,:{}:/bin/bash\n",
            home.display()
        )),
    );
    (t, blog, r)
}

/// Makes `dir` a finished deployment.
fn finished(dir: &Path) {
    let (_t, done) = deployment(5);
    std::fs::copy(done.join("fpostctl.toml"), dir.join("fpostctl.toml")).unwrap();
}

fn is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().next().is_none()
}

#[test]
fn a_finished_blog_in_another_folder_stops_init() {
    // Also when the chosen folder has a half-way init.
    for half_way in [false, true] {
        let (_t, dir) = tempdir();
        if half_way {
            stopped_at(&dir, 2);
        }
        let (_h, blog, r) = kei(&dir);
        finished(&blog);
        let toml = std::fs::read_to_string(blog.join("fpostctl.toml")).unwrap();
        let search = Search::new(&r, &dir, false, Some("kei"), &dir);
        let mut s = script(&[]);
        let (res, _cap, _) = go_after(&dir, &r, true, &mut s, &search);
        let m = refused(res);
        assert!(m.contains(&blog.display().to_string()), "{m}");
        for word in ["0.4.2", "status", "update", "change-host", "init --dir"] {
            assert!(m.contains(word), "{word}: {m}");
        }
        assert_eq!(r.calls(), ["getent passwd kei"]);
        assert_eq!(is_empty(&dir), !half_way);
        assert_eq!(
            std::fs::read_to_string(blog.join("fpostctl.toml")).unwrap(),
            toml
        );
        assert_eq!(std::fs::read_dir(&blog).unwrap().count(), 1);
    }
}

#[test]
fn an_existing_blog_in_the_system_folder_stops_init() {
    let (_t, dir) = tempdir();
    let (_s, system) = tempdir();
    finished(&system);
    let r = machine(&dir, &["v0.4.2"]);
    let search = Search::new(&r, &dir, false, None, &system);
    let (res, _cap, _) = go_after(&dir, &r, false, &mut script(&[]), &search);
    let m = refused(res);
    assert!(m.contains(&format!("`--dir {}`", system.display())), "{m}");
    assert!(is_empty(&dir));
}

#[test]
fn a_half_way_init_in_the_sudo_users_home_is_continued_there() {
    let (_t, dir) = tempdir();
    let (_h, blog, r) = kei(&dir);
    stopped_at(&blog, 2);
    let search = Search::new(&r, &dir, false, Some("kei"), &dir);
    let mut s = script(&["Quit"]);
    let (res, cap, ended) = go_after(&dir, &r, false, &mut s, &search);
    res.unwrap();
    assert_eq!(ended, blog);
    assert!(
        s.asked[0].0.contains("stopped after step 2"),
        "{:?}",
        s.asked
    );
    assert!(
        cap.out().contains(&blog.display().to_string()),
        "{}",
        cap.out()
    );
    assert!(is_empty(&dir));
}

#[test]
fn a_half_way_init_in_the_chosen_folder_comes_first() {
    let (_t, dir) = tempdir();
    stopped_at(&dir, 3);
    let (_h, blog, r) = kei(&dir);
    stopped_at(&blog, 2);
    let search = Search::new(&r, &dir, false, Some("kei"), &dir);
    let mut s = script(&["Quit"]);
    let (res, _cap, ended) = go_after(&dir, &r, false, &mut s, &search);
    res.unwrap();
    assert_eq!(ended, dir);
    assert!(
        s.asked[0].0.contains("stopped after step 3"),
        "{:?}",
        s.asked
    );
}

#[test]
fn a_stopped_featherpost_container_stops_init() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on(
        PS,
        ok(&format!(
            "db\t/opt/db\tpostgres:17\nold-blog-1\t/opt/blog\t{IMAGE}\n"
        )),
    );
    let mut s = script(&[]);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    let m = refused(res);
    for word in [
        "old-blog-1",
        "/opt/blog",
        "status",
        "update",
        "change-host",
        "init --dir",
    ] {
        assert!(m.contains(word), "{word}: {m}");
    }
    // Docker was looked at, and nothing else ran.
    assert_eq!(r.calls()[..3], DETECTION);
    assert_eq!(r.calls()[3..], [PS]);
    assert!(is_empty(&dir));
}

#[test]
fn the_folder_of_an_existing_container_is_named_in_the_commands() {
    let (_t, dir) = tempdir();
    let (_b, blog) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on(PS, ok(&format!("old-1\t{}\t{IMAGE}\n", blog.display())));
    let shown = format!("`--dir {}`", blog.display());
    let m = refused(go(&dir, &r, false, &mut script(&[])).0);
    assert!(m.contains(&shown) && m.contains("fpostctl status"), "{m}");
    // An init that stopped there is continued, not operated.
    stopped_at(&blog, 5);
    let m = refused(go(&dir, &r, false, &mut script(&[])).0);
    let cont = format!("`fpostctl init --dir {}` continues it", blog.display());
    assert!(m.contains(&cont) && m.contains("old-1"), "{m}");
    assert!(!m.contains("fpostctl status"), "{m}");
    // Without a folder there is nothing to name.
    let r = machine(&dir, &["v0.4.2"]);
    r.on(PS, ok(&format!("by-hand\t\t{IMAGE}\n")));
    let m = refused(go(&dir, &r, false, &mut script(&[])).0);
    assert!(m.contains("--dir <its folder>"), "{m}");
}

#[test]
fn an_explicit_dir_looks_only_at_that_folder() {
    let (_t, dir) = tempdir();
    let (_h, blog, r) = kei(&dir);
    finished(&blog);
    r.on(PS, ok(&format!("old-blog-1\t/opt/blog\t{IMAGE}\n")));
    let search = Search::new(&r, &dir, true, Some("kei"), &dir);
    let mut s = script(SPLIT_CADDY);
    let (res, _cap, ended) = go_after(&dir, &r, false, &mut s, &search);
    res.unwrap();
    assert_eq!(ended, dir);
    let calls = r.calls();
    assert!(
        !calls.iter().any(|c| c == PS || c.starts_with("getent")),
        "{calls:#?}"
    );
    // A finished deployment in that folder itself is still refused.
    let mut s = script(&[]);
    let (res, _cap, _) = go_after(&dir, &r, false, &mut s, &search);
    assert!(refused(res).contains("already set up"));
}

#[test]
fn this_folders_own_containers_are_not_another_blog() {
    let (_t, dir) = tempdir();
    let r = FakeRunner::new();
    let own = dir.display();
    r.on(PS, ok(&format!("blog-1\t{own}\t{IMAGE}\n")));
    assert_eq!(in_docker(&r, &dir), None);
    // The same folder under another name.
    let (_l, links) = tempdir();
    let link = links.join("blog");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    assert_eq!(in_docker(&r, &link), None);
    // A container that Compose did not make has no folder.
    let r = FakeRunner::new();
    r.on(PS, ok(&format!("by-hand\t\t{IMAGE}\n")));
    assert_eq!(
        in_docker(&r, &dir),
        Some(Found::Container {
            name: "by-hand".into(),
            dir: None
        })
    );
}

#[test]
fn a_failed_container_search_finds_nothing() {
    let (_t, dir) = tempdir();
    let r = FakeRunner::new();
    r.on(PS, failed(1, "no"));
    assert_eq!(in_docker(&r, &dir), None);
    r.absent("docker");
    assert_eq!(in_docker(&r, &dir), None);
}

#[test]
fn an_existing_file_that_cannot_be_read_is_an_error() {
    let (_t, dir) = tempdir();
    let (_h, blog) = tempdir();
    let file = blog.join("fpostctl.toml");
    let folders = [dir, blog];
    std::fs::write(&file, "proxy = ").unwrap();
    let m = in_folders(&folders).unwrap_err().to_string();
    assert!(m.contains(&file.display().to_string()), "{m}");
    // Not readable as a file at all.
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let m = in_folders(&folders).unwrap_err().to_string();
    assert!(m.contains(&file.display().to_string()), "{m}");
}

#[test]
fn the_sudo_users_home_comes_from_getent() {
    let r = FakeRunner::new();
    r.on(
        "getent passwd kei",
        ok("kei:x:1000:1000:Kei:/home/kei:/bin/sh\n"),
    );
    r.on("getent passwd none", ok("none:x:1:1::\n"));
    assert_eq!(sudo_home(&r, Some("kei")), Some("/home/kei".into()));
    assert_eq!(sudo_home(&r, Some("none")), None);
    assert_eq!(sudo_home(&r, Some("unknown")), None);
    let asked = r.calls().len();
    assert_eq!(sudo_home(&r, None), None);
    assert_eq!(sudo_home(&r, Some("")), None);
    assert_eq!(r.calls().len(), asked);
}

#[test]
fn the_same_existing_folder_is_searched_once() {
    let r = FakeRunner::new();
    r.on(
        "getent passwd kei",
        ok("kei:x:1000:1000::/home/kei:/bin/sh\n"),
    );
    let own = Path::new("/home/kei/featherpost");
    let srv = Path::new("/srv/featherpost");
    let folders =
        |chosen: &Path, explicit| Search::new(&r, chosen, explicit, Some("kei"), srv).folders;
    assert_eq!(folders(own, false), [own, srv]);
    assert_eq!(folders(srv, false), [srv, own]);
    assert_eq!(folders(srv, true), [srv]);
    let other = Path::new("/opt/blog");
    assert_eq!(folders(other, false), [other, srv, own]);
    assert_eq!(folders(other, true), [other]);
}

#[test]
fn an_existing_blog_is_reported_in_vietnamese() {
    crate::i18n::set(crate::i18n::Lang::Vi);
    let (_t, dir) = deployment(5);
    let r = FakeRunner::new();
    let (res, _cap) = go(&dir, &r, false, &mut script(&[]));
    let m = refused(res);
    assert!(m.contains("đã có blog") && m.contains("change-host"), "{m}");
}

/// The answers of a Quick set-up in English.
const QUICK: &[&str] = &["Quick", "blog.example", "me@blog.example"];

const LANGUAGE: &str = "Ngôn ngữ / Language";

fn prompts(s: &Script) -> Vec<&str> {
    s.asked.iter().map(|(prompt, _)| prompt.as_str()).collect()
}

/// Saves `lang` in the `fpostctl.toml` that is already in `dir`.
fn save_lang(dir: &Path, lang: Lang) {
    let mut file = CtlFile::load(dir).unwrap().unwrap();
    file.lang = Some(lang);
    file.save(dir).unwrap();
}

fn saved_lang(dir: &Path) -> Option<Lang> {
    CtlFile::load(dir).unwrap().unwrap().lang
}

#[test]
fn pasted_addresses_become_host_names() {
    for (pasted, host) in [
        ("https://Blog.Tenmien.com/", "blog.tenmien.com"),
        ("  HTTP://blog.example/a/b?c#d ", "blog.example"),
        ("blog.example?x=1", "blog.example"),
        ("blog.example#top", "blog.example"),
        ("blog.example.", "blog.example"),
        ("https://blog.example./", "blog.example"),
        ("www.blog.example", "www.blog.example"),
        ("blog.example", "blog.example"),
    ] {
        assert_eq!(normalise_host(pasted), host);
        assert_eq!(valid_host(pasted), Ok(()), "{pasted}");
    }
    assert_eq!(normalise_host("Blog.example:8080/x"), "blog.example:8080");
    for bad in [
        "blog.example:8080",
        "https://blog.example:443/",
        "me@blog.example",
        "https://me:secret@blog.example/",
        "tênmiền.example",
        // The Kelvin sign, which lowercases to an ASCII k.
        "\u{212a}ei.example",
        "ftp://blog.example",
        "blog..example",
        "blog",
        "https://",
        "",
    ] {
        let said = valid_host(bad).unwrap_err();
        assert!(said.contains("like blog.example.com"), "{bad}: {said}");
    }
}

#[test]
fn quick_asks_only_domain_and_email() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on("docker network ls", ok(NETWORKS));
    let mut s = script(&["Quick", "https://Blog.Example/", "me@blog.example"]);
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    assert_eq!(
        prompts(&s),
        [
            "How do you want to install?",
            "Your blog's domain",
            "Email for HTTPS notices",
        ]
    );
    let env = env_of(&dir);
    for (key, value) in [
        ("DEPLOY_MODE", "single"),
        ("PUBLIC_HOST", "blog.example"),
        ("CADDYFILE", "./Caddyfile.single"),
        ("ACME_EMAIL", "me@blog.example"),
        ("DATA_PATH", &format!("{}/data", dir.display())),
    ] {
        assert_eq!(env.get(key).as_deref(), Some(value), "{key}");
    }
    let file = CtlFile::load(&dir).unwrap().unwrap();
    assert_eq!((file.mode, file.proxy), (DeployMode::Single, Proxy::Caddy));
    assert_eq!((file.network, file.publish), (None, Vec::new()));
    assert!(file.state.is_some());
    assert!(
        cap.out().contains(
            "The blog and the admin share one address. To separate them later, which is safer, \
             run: fpostctl change-host"
        ),
        "{}",
        cap.out()
    );
}

#[test]
fn quick_refuses_a_folder_the_data_cannot_be_in_before_its_questions() {
    let (_t, dir) = tempdir();
    let dir = dir.join("my blog");
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&["Quick"]);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    let said = res.unwrap_err().to_string();
    assert!(
        said.contains("my blog/data") && said.contains("--dir"),
        "{said}"
    );
    assert_eq!(prompts(&s), ["How do you want to install?"]);
    assert!(!dir.exists());
}

#[test]
fn quick_takes_a_relative_data_folder_of_an_existing_env() {
    let (_t, dir) = tempdir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".env"), "DATA_PATH=./data\n").unwrap();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&["Quick", "blog.example", "me@blog.example"]);
    let (res, cap) = go(&dir, &r, false, &mut s);
    assert!(res.is_ok(), "{res:?} {}", cap.out());
}

#[test]
fn quick_offers_the_values_of_an_existing_env_and_of_earlier_answers() {
    let (_t, dir) = tempdir();
    stopped_at(&dir, 1);
    std::fs::write(
        dir.join(".env"),
        "DEPLOY_MODE=single\nPUBLIC_HOST=old.example\n",
    )
    .unwrap();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&["Start over", "Quick", "", ""]);
    go(&dir, &r, false, &mut s).0.unwrap();
    let default = |i: usize| s.asked[i].1.as_deref();
    assert_eq!(default(2), Some("old.example"));
    assert_eq!(default(3), Some("me@blog.example"));
    assert_eq!(
        env_of(&dir).get("ACME_EMAIL").as_deref(),
        Some("me@blog.example")
    );
}

#[test]
fn quick_over_an_existing_split_env_is_refused_without_changes() {
    let (_t, dir) = tempdir();
    let env = "DEPLOY_MODE=split\nPUBLIC_HOST=blog.example\nSESSION_SECRET=s\n";
    std::fs::write(dir.join(".env"), env).unwrap();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&["Quick"]);
    let m = refused(go(&dir, &r, false, &mut s).0);
    assert!(
        m.contains("set up for three domains")
            && m.contains("run `fpostctl init` again and choose `Custom`"),
        "{m}"
    );
    assert_eq!(r.calls()[3..], [PS]);
    crate::i18n::set(Lang::Vi);
    let m = refused(go(&dir, &r, false, &mut script(&["Nhanh"])).0);
    assert!(
        m.contains("3 tên miền") && m.contains("chạy lại `fpostctl init` rồi chọn `Tùy chỉnh`"),
        "{m}"
    );
    assert_eq!(std::fs::read_to_string(dir.join(".env")).unwrap(), env);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn custom_takes_pasted_addresses_too() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    let mut answers = SPLIT_CADDY.to_vec();
    answers[2] = "https://Blog.Example/";
    answers[3] = "http://ADMIN.example/admin";
    let mut s = script(&answers);
    go(&dir, &r, false, &mut s).0.unwrap();
    let env = env_of(&dir);
    assert_eq!(env.get("PUBLIC_HOST").as_deref(), Some("blog.example"));
    assert_eq!(env.get("ADMIN_HOST").as_deref(), Some("admin.example"));
}

#[test]
fn the_language_is_asked_first_and_saved() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&["Tiếng Việt", "Nhanh", "blog.example", "me@blog.example"]);
    let (res, cap) = go_asking(&dir, &r, &mut s);
    res.unwrap();
    assert_eq!(
        prompts(&s),
        [
            LANGUAGE,
            "Bạn muốn cài thế nào?",
            "Tên miền của blog",
            "Email nhận thông báo về HTTPS",
        ]
    );
    assert_eq!(saved_lang(&dir), Some(Lang::Vi));
    let out = cap.out();
    assert!(
        out.contains(
            "Blog và trang admin dùng chung một tên miền. Muốn tách riêng cho an toàn hơn, sau \
             này chạy: fpostctl change-host"
        ),
        "{out}"
    );
    assert!(out.contains("Cổng 80 và 443 còn trống"), "{out}");
}

#[test]
fn the_language_can_be_changed_to_english() {
    crate::i18n::set(Lang::Vi);
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&[&["English"], QUICK].concat());
    go_asking(&dir, &r, &mut s).0.unwrap();
    assert_eq!(s.asked[1].0, "How do you want to install?");
    assert_eq!(saved_lang(&dir), Some(Lang::En));
}

#[test]
fn the_current_language_is_first_in_the_list() {
    // An empty answer picks the first label, as Enter does.
    for lang in [Lang::En, Lang::Vi] {
        crate::i18n::set(lang);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        ask_language(&mut ui, &mut script(&[""])).unwrap();
        assert_eq!(crate::i18n::lang(), lang);
    }
}

#[test]
fn fpostctl_lang_skips_the_question() {
    // `main` has set the language of the variable; it wins over the saved one.
    crate::i18n::set(Lang::Vi);
    let (_t, dir) = tempdir();
    stopped_at(&dir, 1);
    save_lang(&dir, Lang::En);
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&["Làm lại", "Nhanh", "", ""]);
    go(&dir, &r, false, &mut s).0.unwrap();
    assert!(!prompts(&s).contains(&LANGUAGE), "{:?}", s.asked);
    assert_eq!(saved_lang(&dir), Some(Lang::Vi));
}

#[test]
fn a_saved_language_is_not_asked_again() {
    let (_t, dir) = tempdir();
    stopped_at(&dir, 2);
    save_lang(&dir, Lang::Vi);
    let r = machine(&dir, &["v0.4.2"]);
    let mut s = script(&["Làm tiếp"]);
    go_asking(&dir, &r, &mut s).0.unwrap();
    assert_eq!(prompts(&s), ["Lần cài trước dừng sau bước 2/7"]);
    assert_eq!(saved_lang(&dir), Some(Lang::Vi));

    // A finished blog is refused in its language.
    crate::i18n::set(Lang::En);
    let mut s = script(&[]);
    let m = refused(go_asking(&dir, &r, &mut s).0);
    assert!(m.contains("đã có blog"), "{m}");
}

#[test]
fn an_init_continued_elsewhere_keeps_the_language_just_chosen() {
    let (_t, dir) = tempdir();
    let (_h, blog, r) = kei(&dir);
    stopped_at(&blog, 5);
    save_lang(&blog, Lang::En);
    std::fs::write(
        blog.join(".env"),
        "PUBLIC_HOST=blog.example\nFEATHERPOST_VERSION=0.4.2\n",
    )
    .unwrap();
    std::fs::write(blog.join("docker-compose.yml"), "services: {}\n").unwrap();
    let p = format!("docker compose --project-directory {}", blog.display());
    for (cmd, out) in [("pull", ""), ("up", ""), ("ps", HEALTHY), ("logs", "")] {
        r.on(&format!("{p} {cmd}"), ok(out));
    }
    let search = Search::new(&r, &dir, false, Some("kei"), &dir);
    let mut s = script(&["Tiếng Việt", "Làm tiếp"]);
    let (res, _cap, ended) = go_with(&dir, &r, false, &mut s, &search, true);
    res.unwrap();
    assert_eq!(ended, blog);
    assert_eq!(saved_lang(&blog), Some(Lang::Vi));
}

#[test]
fn custom_speaks_vietnamese() {
    crate::i18n::set(Lang::Vi);
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on("docker network ls", ok(NETWORKS));
    let mut s = script(&[
        "Tùy chỉnh",
        "Tách riêng",
        "blog.example",
        "admin.example",
        "pages.example",
        "Không dùng Caddy",
        "Từ máy chủ khác nữa",
        "10.0.0.5:3000",
        "10.0.0.2",
        "Dùng chung proxy",
        "none",
        "",
    ]);
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    assert!(s.answers.is_empty());
    assert_eq!(s.asked[2].0, "Tên miền của blog");
    let out = cap.out();
    assert!(out.contains("fpostctl run -- create-admin"), "{out}");
    assert!(
        out.contains("chỉ tin địa chỉ người đọc do 10.0.0.2 báo"),
        "{out}"
    );
    assert_eq!(
        env_of(&dir).get("TRUSTED_PROXIES").as_deref(),
        Some("10.0.0.2")
    );
}

#[test]
fn the_typed_email_replaces_the_one_in_env() {
    let quick: &[&str] = &["Quick", "", "new@blog.example"];
    let custom: &[&str] = &[
        "Custom",
        "Single",
        "",
        "Bundled Caddy",
        "new@blog.example",
        "Its own",
        "",
    ];
    for answers in [quick, custom] {
        let (_t, dir) = tempdir();
        std::fs::write(
            dir.join(".env"),
            "DEPLOY_MODE=single\nPUBLIC_HOST=blog.example\nACME_EMAIL=old@blog.example\n",
        )
        .unwrap();
        let r = machine(&dir, &["v0.4.2"]);
        let mut s = script(answers);
        let (res, cap) = go(&dir, &r, false, &mut s);
        res.unwrap();
        let email = s.asked.iter().find(|(p, _)| p.contains("Email")).unwrap();
        assert_eq!(email.1.as_deref(), Some("old@blog.example"));
        assert_eq!(
            env_of(&dir).get("ACME_EMAIL").as_deref(),
            Some("new@blog.example")
        );
        assert!(!cap.out().contains("ACME_EMAIL kept"), "{}", cap.out());
    }
}

#[test]
fn the_sample_email_is_never_offered() {
    let quick: &[&str] = &["Quick", "", "me@blog.example"];
    let custom: &[&str] = &[
        "Custom",
        "Single",
        "",
        "Bundled Caddy",
        "me@blog.example",
        "Its own",
        "",
    ];
    for answers in [quick, custom] {
        let (_t, dir) = tempdir();
        std::fs::write(
            dir.join(".env"),
            "DEPLOY_MODE=single\nPUBLIC_HOST=blog.example\nACME_EMAIL=you@example.com\n",
        )
        .unwrap();
        let r = machine(&dir, &["v0.4.2"]);
        let mut s = script(answers);
        go(&dir, &r, false, &mut s).0.unwrap();
        let email = s.asked.iter().find(|(p, _)| p.contains("Email")).unwrap();
        assert_eq!(email.1, None);
        assert_eq!(
            env_of(&dir).get("ACME_EMAIL").as_deref(),
            Some("me@blog.example")
        );
    }
    assert!(ENV_EXAMPLE.contains("\nACME_EMAIL=you@example.com\n"));
}

#[test]
fn quick_needs_a_name_and_custom_takes_an_ip_address() {
    for ip in [
        "203.0.113.7",
        "http://203.0.113.7/",
        "203.0.113.7:8080",
        "2001:db8::7",
        "http://[2001:db8::7]/",
        "[2001:db8::7]:443",
    ] {
        let said = valid_domain(ip).unwrap_err();
        assert!(said.contains("a domain name is needed"), "{ip}: {said}");
    }
    assert_eq!(valid_domain("https://Blog.Example/"), Ok(()));
    assert!(valid_domain("blog..example").is_err());
    assert_eq!(valid_host("203.0.113.7"), Ok(()));
    crate::i18n::set(Lang::Vi);
    let said = valid_domain("203.0.113.7").unwrap_err();
    assert!(said.contains("cần có tên miền"), "{said}");
}

#[test]
#[should_panic(expected = "a domain name is needed")]
fn quick_refuses_an_ip_address_at_its_question() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    let _ = go(&dir, &r, false, &mut script(&["Quick", "203.0.113.7"]));
}

#[test]
fn hosts_in_env_are_compared_without_their_spelling() {
    let (_t, dir) = tempdir();
    std::fs::write(
        dir.join(".env"),
        "DEPLOY_MODE=split\nPUBLIC_HOST=Blog.Example\nADMIN_HOST=https://admin.example/\n",
    )
    .unwrap();
    let r = machine(&dir, &["v0.4.2"]);
    let mut answers = SPLIT_CADDY.to_vec();
    answers[2] = "";
    answers[3] = "";
    let (res, cap) = go(&dir, &r, false, &mut script(&answers));
    res.unwrap();
    // The server takes only the plain form.
    let env = env_of(&dir);
    assert_eq!(env.get("PUBLIC_HOST").as_deref(), Some("blog.example"));
    assert_eq!(env.get("ADMIN_HOST").as_deref(), Some("admin.example"));
    assert!(!cap.out().contains("_HOST kept"), "{}", cap.out());
}

#[test]
fn a_host_changed_in_env_since_the_answers_is_kept() {
    let (_t, dir) = tempdir();
    stopped_at(&dir, 2);
    std::fs::write(dir.join(".env"), "PUBLIC_HOST=old.example\n").unwrap();
    let r = machine(&dir, &["v0.4.2"]);
    let (res, cap) = go(&dir, &r, false, &mut script(&["Continue"]));
    res.unwrap();
    assert_eq!(
        env_of(&dir).get("PUBLIC_HOST").as_deref(),
        Some("old.example")
    );
    assert!(cap.out().contains("PUBLIC_HOST kept"), "{}", cap.out());
}

#[test]
fn the_way_out_of_busy_ports_names_labels_that_are_there() {
    const BUSY: &str = "LISTEN 0 511 0.0.0.0:80 0.0.0.0:*\nLISTEN 0 511 [::]:443 [::]:*\n";
    let english: (&[&str], &[&str]) = (
        QUICK,
        &[
            "Start over",
            "Custom",
            "Single",
            "",
            "None",
            "On this server",
            "Its own",
            "",
        ],
    );
    let vietnamese: (&[&str], &[&str]) = (
        &["Nhanh", "blog.example", "me@blog.example"],
        &[
            "Làm lại từ đầu",
            "Tùy chỉnh",
            "Dùng chung",
            "",
            "Không dùng Caddy",
            "Trên máy chủ này",
            "Network riêng",
            "",
        ],
    );
    for (lang, (first, way_out)) in [(Lang::En, english), (Lang::Vi, vietnamese)] {
        crate::i18n::set(lang);
        for ss in [BUSY, BUSY.lines().next().unwrap()] {
            let (_t, dir) = tempdir();
            let r = base(&dir, &["v0.4.2"]);
            r.on("ss -ltnH", ok(ss));
            let m = failure(go(&dir, &r, false, &mut script(first)).0);
            assert!(m.contains("`fpostctl init`"), "{m}");
            let mut rest = m.as_str();
            for label in [way_out[0], way_out[1], way_out[4]] {
                let quoted = format!("`{label}`");
                rest = rest.split_once(&quoted).unwrap_or_else(|| panic!("{m}")).1;
            }
            go(&dir, &r, false, &mut script(way_out)).0.unwrap();
        }
    }
}

#[test]
fn a_wrong_host_name_is_explained() {
    let said = valid_host("me@blog.example").unwrap_err();
    for word in ["no port", "no user name", "no accents", "https:// are fine"] {
        assert!(said.contains(word), "{word}: {said}");
    }
    assert!(!said.contains("lowercase"), "{said}");
    crate::i18n::set(Lang::Vi);
    let said = valid_host("me@blog.example").unwrap_err();
    assert!(
        said.contains("không dấu") && !said.contains("viết thường"),
        "{said}"
    );
}

#[test]
fn lines_of_env_that_already_hold_the_answer_stay_as_they_are() {
    let (_t, dir) = tempdir();
    let kept = [
        "PUBLIC_HOST=blog.example # main",
        "  ACME_EMAIL=\"me@blog.example\"  # for the certificate",
        "FEATHERPOST_VERSION='0.4.2' # current",
    ];
    std::fs::write(
        dir.join(".env"),
        format!("DEPLOY_MODE=single\n{}\n", kept.join("\n")),
    )
    .unwrap();
    let r = machine(&dir, &["v0.4.2"]);
    let (res, _cap) = go(&dir, &r, false, &mut script(&["Quick", "", ""]));
    res.unwrap();
    let env = std::fs::read_to_string(dir.join(".env")).unwrap();
    for line in kept {
        assert!(env.lines().any(|l| l == line), "{line}: {env}");
    }
}

const LINK: &str = "https://blog.example/admin/setup?token=abc123";

const NOT_CONFIRMED: &str = "it could not be confirmed that the blog can be reached";

/// [`machine`] where `/healthz` of these hosts never answers.
fn silent(dir: &Path, hosts: &[&str]) -> FakeRunner {
    let r = FakeRunner::new();
    for host in hosts {
        let url = format!("https://{host}/healthz");
        r.on_http(&url, Err("connection refused".into()));
    }
    let r = base_on(r, dir, &["v0.4.2"]);
    r.on("ss -ltnH", ok(SS_FREE));
    r.on("ip -j addr", ok(&ip_json()));
    r
}

/// Asserts that the state is saved as finished and that the screen does not claim success.
fn finished_without_success(dir: &Path, out: &str) {
    let file = CtlFile::load(dir).unwrap().unwrap();
    assert!(file.state.is_some() && file.init_step.is_none());
    assert!(!out.contains("ok: Featherpost"), "{out}");
    assert!(!out.contains("is set up in"), "{out}");
}

#[test]
fn the_setup_link_is_complete() {
    let logs = "a | first-run setup: open /admin/setup?token=old on the admin host\n\
                a | first-run setup: open /admin/setup?token=new on the admin host\n";
    assert_eq!(
        setup_link(logs, "blog.example").unwrap(),
        "https://blog.example/admin/setup?token=new"
    );
    assert_eq!(
        setup_link("open /admin/setup?token=end", "blog.example").unwrap(),
        "https://blog.example/admin/setup?token=end"
    );
    assert_eq!(setup_link("a | listening\n", "blog.example"), None);
    assert_eq!(setup_link("/admin/setup?token= x", "blog.example"), None);
}

#[test]
fn success_is_not_claimed_while_the_blog_does_not_answer() {
    let (_t, dir) = tempdir();
    let r = silent(&dir, &["blog.example"]);
    let (res, cap) = go(&dir, &r, false, &mut script(QUICK));
    res.unwrap();
    let out = cap.out();
    finished_without_success(&dir, &out);
    assert!(out.lines().any(|l| l == LINK), "{out}");
    for said in [
        "Waiting for the blog to answer, this can take 2 minutes",
        "The containers run, but the blog cannot be reached yet",
        "Ports 80 and 443 may be closed",
        "connection refused",
        "DNS",
        "80",
        "443",
        "`fpostctl config check`",
    ] {
        assert!(out.contains(said), "{said}: {out}");
    }
    assert!(!out.contains("/healthz"), "{out}");
    // Two minutes, one look every 2 seconds.
    assert_eq!(count(&r, "sleep 2000ms"), 60);
}

/// Whoever stops during the wait, or loses the connection, has the link already.
#[test]
fn the_link_is_on_the_screen_before_the_wait() {
    for (lang, quick, waiting) in [
        (Lang::En, QUICK, "Waiting for the blog to answer"),
        (
            Lang::Vi,
            &["Nhanh", "blog.example", "me@blog.example"],
            "Đang chờ blog trả lời",
        ),
    ] {
        crate::i18n::set(lang);
        let (_t, dir) = tempdir();
        let r = silent(&dir, &["blog.example"]);
        let (res, cap) = go(&dir, &r, false, &mut script(quick));
        res.unwrap();
        let out = cap.out();
        let (before, after) = out.split_once(waiting).unwrap();
        assert!(before.lines().any(|l| l == LINK), "{out}");
        assert!(after.lines().any(|l| l == LINK), "{out}");
    }
}

#[test]
fn an_init_without_confirmation_says_that_update_waits_for_it() {
    let (_t, dir) = tempdir();
    let r = silent(&dir, &["blog.example"]);
    let (res, cap) = go(&dir, &r, false, &mut script(QUICK));
    res.unwrap();
    let named = |l: &str| l.contains("`fpostctl update`") && l.contains("stops at its check");
    assert!(cap.out().lines().any(named), "{}", cap.out());
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    let (res, cap) = go(&dir, &r, false, &mut script(QUICK));
    res.unwrap();
    assert!(!cap.out().contains("stops at its check"), "{}", cap.out());
}

#[test]
fn the_refusal_of_a_finished_blog_says_where_the_link_is() {
    let (_t, dir) = tempdir();
    finished(&dir);
    for (lang, want) in [(Lang::En, "admin account"), (Lang::Vi, "tài khoản admin")] {
        crate::i18n::set(lang);
        let m = refusal(&Found::Done(dir.clone())).to_string();
        assert!(m.contains("`fpostctl logs`") && m.contains(want), "{m}");
    }
}

#[test]
fn success_names_the_blog_and_the_link() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    let (res, cap) = go(&dir, &r, false, &mut script(QUICK));
    res.unwrap();
    let out = cap.out();
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines.contains(&"Blog address: https://blog.example"),
        "{out}"
    );
    let at = lines.iter().position(|l| *l == LINK).unwrap();
    assert!(lines[at - 1].contains("create the admin account"), "{out}");
    for command in ["`fpostctl status`", "`fpostctl update`"] {
        assert!(out.contains(command), "{command}: {out}");
    }
    assert!(!out.contains("--dir") && !out.contains("warning"), "{out}");
    let end = format!("ok: Featherpost 0.4.2 is set up in {}", dir.display());
    assert_eq!(lines.last(), Some(&end.as_str()));
}

#[test]
fn a_blog_that_answers_late_is_a_success() {
    let (_t, dir) = tempdir();
    let r = FakeRunner::new();
    let url = "https://blog.example/healthz";
    // Later than the 60 seconds that an update waits.
    for _ in 0..45 {
        r.on_http(url, Err("no certificate yet".into()));
    }
    r.on_http(url, resp(200, "ok"));
    let r = base_on(r, &dir, &["v0.4.2"]);
    r.on("ss -ltnH", ok(SS_FREE));
    r.on("ip -j addr", ok(&ip_json()));
    let (res, cap) = go(&dir, &r, false, &mut script(QUICK));
    res.unwrap();
    assert!(cap.out().contains("ok: Featherpost 0.4.2"), "{}", cap.out());
    assert_eq!(count(&r, "sleep 2000ms"), 45);
}

#[test]
fn hosts_skipped_at_the_dns_step_are_not_waited_for() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on_resolve("blog.example", vec![]);
    let mut s = script(&[QUICK, &["Continue anyway"]].concat());
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    let out = cap.out();
    finished_without_success(&dir, &out);
    assert_eq!(count(&r, "GET https://blog.example/"), 0);
    assert_eq!(count(&r, "sleep 2000ms"), 0);
    assert!(out.contains(NOT_CONFIRMED), "{out}");
    assert!(
        out.contains("blog.example does not point to this machine"),
        "{out}"
    );
    assert!(out.contains("Cloudflare"), "{out}");
    assert!(!out.contains("cannot be reached"), "{out}");
    assert!(out.lines().any(|l| l == LINK), "{out}");

    // The others are waited for, and one missing host is enough for no success.
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on_resolve("pages.example", vec![]);
    let mut s = script(&[SPLIT_CADDY, &["Continue anyway"]].concat());
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    let out = cap.out();
    finished_without_success(&dir, &out);
    assert_eq!(count(&r, "GET https://pages.example/"), 0);
    assert_eq!(count(&r, "GET https://admin.example/"), 1);
    assert!(out.contains(NOT_CONFIRMED), "{out}");
}

#[test]
fn without_a_setup_link_the_logs_are_named() {
    for logs in [ok("featherpost-1  | listening\n"), failed(1, "no logs")] {
        let (_t, dir) = tempdir();
        let r = FakeRunner::new();
        let p = format!("docker compose --project-directory {}", dir.display());
        // Before the wait and at the end.
        r.on(&format!("{p} logs"), logs.clone());
        r.on(&format!("{p} logs"), logs);
        let r = base_on(r, &dir, &["v0.4.2"]);
        r.on("ss -ltnH", ok(SS_FREE));
        r.on("ip -j addr", ok(&ip_json()));
        let (res, cap) = go(&dir, &r, false, &mut script(QUICK));
        res.unwrap();
        let out = cap.out();
        assert!(!out.contains("/admin/setup"), "{out}");
        assert!(out.contains("`fpostctl logs`"), "{out}");
        assert!(
            out.contains("fpostctl run -- create-admin --username <you>"),
            "{out}"
        );
        assert!(out.contains("ok: Featherpost 0.4.2"), "{out}");
    }
}

const OWN_PROXY: &[&str] = &[
    "Custom",
    "Single",
    "blog.example",
    "None",
    "On this server",
    "Its own",
    "",
];

#[test]
fn with_an_own_proxy_the_link_is_complete_too() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    let (res, cap) = go(&dir, &r, false, &mut script(OWN_PROXY));
    res.unwrap();
    let out = cap.out();
    assert!(out.contains("blog.example answers: 200"), "{out}");
    assert!(out.lines().any(|l| l == LINK), "{out}");
    assert!(out.contains("Your reverse proxy must do this:"), "{out}");
    assert!(out.contains("ok: Featherpost 0.4.2"), "{out}");
}

#[test]
fn with_an_own_proxy_an_app_that_does_not_answer_is_no_success() {
    let (_t, dir) = tempdir();
    let r = FakeRunner::new();
    r.on_http("http://127.0.0.1:3000/healthz", resp(502, ""));
    let r = base_on(r, &dir, &["v0.4.2"]);
    let (res, cap) = go(&dir, &r, false, &mut script(OWN_PROXY));
    res.unwrap();
    let out = cap.out();
    finished_without_success(&dir, &out);
    assert_eq!(count(&r, "sleep"), 0);
    assert!(
        out.contains("blog.example does not answer yet (502"),
        "{out}"
    );
    assert!(out.lines().any(|l| l == LINK), "{out}");
    assert!(out.contains("Your reverse proxy must do this:"), "{out}");
}

#[test]
fn the_token_is_only_on_the_screen() {
    let (_t, dir) = tempdir();
    let r = silent(&dir, &["blog.example"]);
    let (res, cap) = go(&dir, &r, false, &mut script(QUICK));
    res.unwrap();
    // Before the wait and at the end.
    assert_eq!(cap.out().matches("abc123").count(), 2);
    for file in std::fs::read_dir(&dir).unwrap() {
        let path = file.unwrap().path();
        if path.is_file() {
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains("abc123"), "{}", path.display());
        }
    }
}

#[test]
fn the_folder_is_named_in_the_commands_when_it_is_not_the_usual_one() {
    let (_t, dir) = tempdir();
    let (_h, blog, r) = kei(&dir);
    let r = base_on(r, &blog, &["v0.4.2"]);
    r.on("ss -ltnH", ok(SS_FREE));
    r.on("ip -j addr", ok(&ip_json()));
    stopped_at(&blog, 2);
    let search = Search::new(&r, &dir, false, Some("kei"), &dir);
    let (res, cap, ended) = go_after(&dir, &r, false, &mut script(&["Continue"]), &search);
    res.unwrap();
    assert_eq!(ended, blog);
    let out = cap.out();
    let folder = blog.display();
    for command in [
        format!("`fpostctl status --dir {folder}`"),
        format!("`fpostctl update --dir {folder}`"),
        format!("fpostctl run --dir {folder} -- create-admin"),
    ] {
        assert!(out.contains(&command), "{command}: {out}");
    }
}

/// Root on a server whose usual folder is `/srv/featherpost`.
fn server_root(sudo_user: Option<&str>) -> Caller {
    let later = Later {
        usual: "/srv/featherpost".into(),
        env: None,
    };
    Caller::new(true, sudo_user, later)
}

/// The finish screen of an init whose folder is not the usual one.
fn finish_screen(dir: &Path, r: &FakeRunner, answers: &[&'static str], mode: Mode) -> String {
    finish_screen_for(server_root(None), dir, r, answers, mode)
}

fn finish_screen_for(
    caller: Caller,
    dir: &Path,
    r: &FakeRunner,
    answers: &[&'static str],
    mode: Mode,
) -> String {
    let (mut ui, cap) = Ui::capture(mode, false);
    let mut c = ctx(dir, r, &mut ui);
    let search = Search::new(r, dir, true, None, dir);
    let mut s = script(answers);
    flow(&mut c, false, false, &search, &mut s, &SERVER, caller).unwrap();
    let out = cap.out();
    let (_, screen) = out.split_once("to be healthy").unwrap();
    screen.to_string()
}

#[test]
fn the_commands_on_the_finish_screen_exist() {
    use clap::Parser;
    let (_a, reached) = tempdir();
    let (_b, quiet) = tempdir();
    let (_c, no_link) = tempdir();
    let (_d, own) = tempdir();
    let r = FakeRunner::new();
    let p = format!("docker compose --project-directory {}", no_link.display());
    r.on(&format!("{p} logs"), ok(""));
    r.on(&format!("{p} logs"), ok(""));
    let r = base_on(r, &no_link, &["v0.4.2"]);
    r.on("ss -ltnH", ok(SS_FREE));
    r.on("ip -j addr", ok(&ip_json()));
    let own_down = FakeRunner::new();
    own_down.on_http("http://127.0.0.1:3000/healthz", resp(502, ""));
    let own_down = base_on(own_down, &own, &["v0.4.2"]);
    let mut seen = std::collections::BTreeSet::new();
    for (dir, r, answers) in [
        (&reached, machine(&reached, &["v0.4.2"]), QUICK),
        (&quiet, silent(&quiet, &["blog.example"]), QUICK),
        (&no_link, r, QUICK),
        (&own, own_down, OWN_PROXY),
    ] {
        let out = finish_screen(dir, &r, answers, Mode::Plain);
        // What the proxy must do is not part of these commands.
        let out = out
            .split("Your reverse proxy must do this:")
            .next()
            .unwrap();
        for (at, _) in out.match_indices("fpostctl ") {
            let line = out[at..].split(['`', '\n']).next().unwrap();
            let cli = crate::cli::Cli::try_parse_from(line.split(' '))
                .unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(cli.dir.as_deref(), Some(dir.as_path()), "{line}");
            seen.insert(line.split(' ').nth(1).unwrap().to_string());
        }
    }
    let seen: Vec<&str> = seen.iter().map(String::as_str).collect();
    assert_eq!(seen, ["config", "logs", "run", "status", "update"]);
}

#[test]
fn the_screen_is_closed_without_a_claim_too() {
    let (_t, dir) = tempdir();
    let r = silent(&dir, &["blog.example"]);
    let out = finish_screen(&dir, &r, QUICK, Mode::Pretty);
    let lines: Vec<&str> = out.lines().collect();
    let end = format!("◇ Featherpost 0.4.2 is in the folder {}", dir.display());
    assert_eq!(lines[lines.len() - 2..], ["│", end.as_str()]);
    finished_without_success(&dir, &out);
}

/// A Quick init that goes on although the domain points to another server, which answers,
/// and then fails to start; the caller resumes it.
fn moved_blog(dir: &Path) -> FakeRunner {
    let r = FakeRunner::new();
    let p = format!("docker compose --project-directory {}", dir.display());
    r.on(&format!("{p} up"), failed(1, "no space left"));
    let r = base_on(r, dir, &["v0.4.2"]);
    r.on("ss -ltnH", ok(SS_FREE));
    r.on("ip -j addr", ok(&ip_json()));
    r.on_resolve("blog.example", vec!["198.51.100.9".parse().unwrap()]);
    let mut s = script(&[QUICK, &["Continue anyway"]].concat());
    failure(go(dir, &r, false, &mut s).0);
    assert_eq!(CtlFile::load(dir).unwrap().unwrap().init_step, Some(5));
    r
}

#[test]
fn a_resumed_init_never_takes_another_servers_answer() {
    let (_t, dir) = tempdir();
    let r = moved_blog(&dir);
    let (res, cap) = go(&dir, &r, false, &mut script(&["Continue"]));
    res.unwrap();
    let out = cap.out();
    finished_without_success(&dir, &out);
    assert_eq!(count(&r, "GET https://blog.example/"), 0);
    assert_eq!(count(&r, "sleep 2000ms"), 0);
    assert!(out.contains(NOT_CONFIRMED), "{out}");
}

#[test]
fn a_resumed_init_notices_corrected_dns() {
    let (_t, dir) = tempdir();
    let r = moved_blog(&dir);
    r.on_resolve("blog.example", vec![HERE.parse().unwrap()]);
    let (res, cap) = go(&dir, &r, false, &mut script(&["Continue"]));
    res.unwrap();
    assert!(cap.out().contains("ok: Featherpost 0.4.2"), "{}", cap.out());
    assert_eq!(count(&r, "GET https://blog.example/"), 1);
}

#[test]
fn dns_that_changes_during_init_is_noticed_at_the_end() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    let (here, old) = (HERE.parse().unwrap(), "198.51.100.9".parse().unwrap());
    r.on_resolve_then("blog.example", vec![vec![here], vec![old]]);
    let (res, cap) = go(&dir, &r, false, &mut script(QUICK));
    res.unwrap();
    finished_without_success(&dir, &cap.out());
    assert_eq!(count(&r, "GET https://blog.example/"), 0);
}

#[test]
fn the_finish_screen_speaks_vietnamese() {
    let quick = ["Nhanh", "blog.example", "me@blog.example"];
    crate::i18n::set(Lang::Vi);
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    let (res, cap) = go(&dir, &r, false, &mut script(&quick));
    res.unwrap();
    let out = cap.out();
    for said in [
        "Địa chỉ blog: https://blog.example",
        "tạo tài khoản admin",
        LINK,
        "`fpostctl status`",
        "`fpostctl update`",
        "ok: Đã cài xong Featherpost 0.4.2",
    ] {
        assert!(out.contains(said), "{said}: {out}");
    }

    let (_t, dir) = tempdir();
    let r = silent(&dir, &["blog.example"]);
    let (res, cap) = go(&dir, &r, false, &mut script(&quick));
    res.unwrap();
    let out = cap.out();
    for said in [
        "chưa vào được blog",
        "blog.example không trả lời: connection refused",
        "Đang chờ blog trả lời, có thể mất 2 phút",
        "Cổng 80 và 443 có thể đang bị chặn",
        "`fpostctl config check`",
        LINK,
    ] {
        assert!(out.contains(said), "{said}: {out}");
    }
    assert!(!out.contains("Đã cài xong"), "{out}");
    assert!(!out.contains("does not answer"), "{out}");
}

/// Every `fpostctl <command>` in `text` starts with `sudo`.
fn all_with_sudo(text: &str) {
    let mut found = 0;
    for command in [
        "init",
        "status",
        "update",
        "change-host",
        "config",
        "restart",
        "logs",
        "run",
    ] {
        for (at, _) in text.match_indices(&format!("fpostctl {command}")) {
            assert!(text[..at].ends_with("sudo "), "{command}: {text}");
            found += 1;
        }
    }
    assert!(found > 0, "{text}");
}

#[test]
fn after_sudo_every_command_of_init_starts_with_sudo() {
    for (lang, quick) in [
        (Lang::En, QUICK),
        (Lang::Vi, &["Nhanh", "blog.example", "me@blog.example"]),
    ] {
        crate::i18n::set(lang);
        for quiet in [false, true] {
            let (_t, dir) = tempdir();
            let r = if quiet {
                silent(&dir, &["blog.example"])
            } else {
                machine(&dir, &["v0.4.2"])
            };
            let (mut ui, cap) = Ui::capture(Mode::Plain, false);
            let mut c = ctx(&dir, &r, &mut ui);
            let search = Search::new(&r, &dir, true, None, &dir);
            let caller = server_root(Some("kei"));
            flow(
                &mut c,
                false,
                false,
                &search,
                &mut script(quick),
                &SERVER,
                caller,
            )
            .unwrap();
            all_with_sudo(&cap.out());
            let folder = dir.display();
            let run = format!("sudo fpostctl run --dir {folder} -- create-admin");
            assert!(cap.out().contains(&run), "{}", cap.out());
        }
    }
}

#[test]
fn after_sudo_the_refusal_of_an_existing_blog_starts_its_commands_with_sudo() {
    shown::set(server_root(Some("kei")));
    let (_t, tmp) = tempdir();
    let blog = tmp.join("my blog");
    std::fs::create_dir(&blog).unwrap();
    finished(&blog);
    for lang in [Lang::En, Lang::Vi] {
        crate::i18n::set(lang);
        let m = refusal(&Found::Done(blog.clone())).to_string();
        all_with_sudo(&m);
        let quoted = format!("`--dir '{}'`", blog.display());
        assert!(m.contains(&quoted), "{m}");
        stopped_at(&blog, 3);
        let container = Found::Container {
            name: "blog-1".into(),
            dir: Some(blog.clone()),
        };
        let m = refusal(&container).to_string();
        all_with_sudo(&m);
        let go_on = format!("`sudo fpostctl init --dir '{}'`", blog.display());
        assert!(m.contains(&go_on), "{m}");
        finished(&blog);
    }
}
