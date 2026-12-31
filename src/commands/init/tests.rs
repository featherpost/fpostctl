//! Tests of `init` with scripted answers and a scripted machine.
use super::ask::Validate;
use super::*;
use crate::commands::testutil::deployment;
use crate::envfile::{EnvFile, Level};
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
    "featherpost-1  | INFO open https://admin.example/admin/setup?token=abc123 to set up";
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
    let r = FakeRunner::new();
    let p = format!("docker compose --project-directory {}", dir.display());
    r.on(
        "docker compose version",
        ok("Docker Compose version v2.30.0"),
    );
    r.on("docker info", ok("27.3.1\n"));
    for h in ["blog.example", "admin.example", "pages.example"] {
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

/// Run the flow with scripted answers in plain mode.
fn go(dir: &Path, r: &FakeRunner, force: bool, s: &mut Script) -> (Result<()>, Captured) {
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let existing = CtlFile::load(dir).unwrap();
    let res = flow(&mut ctx(dir, r, &mut ui), force, existing, s);
    (res, cap)
}

const SPLIT_CADDY: &[&str] = &[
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
        "docker run --rm -v {}:/p alpine:3 sh -c mkdir -p \"/p/$1\" && chown 65532:65532 \"/p/$1\" _ data",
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
    assert!(out.contains("/admin/setup?token=abc123"), "{out}");
}

#[test]
fn init_refuses_when_done() {
    let (_t, dir) = deployment(5);
    let before = std::fs::read_to_string(dir.join(".env")).unwrap();
    let r = FakeRunner::new();
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    match run(&mut ctx(&dir, &r, &mut ui), false) {
        Err(CtlError::Usage(m)) => {
            assert!(m.contains("already set up"), "{m}");
            assert!(m.contains("0.4.2"), "{m}");
            for cmd in ["config check", "update", "restart"] {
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
    match run(&mut ctx(&dir, &r, &mut ui), false) {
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
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("docker compose version"))
    );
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
        answers.extend(["Split", "", "", "", "Bundled Caddy", "", "Its own", ""]);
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
fn init_dns_mismatch_is_warning_not_error() {
    let (_t, dir) = tempdir();
    let r = machine(&dir, &["v0.4.2"]);
    r.on_resolve("admin.example", vec!["198.51.100.9".parse().unwrap()]);
    r.on_resolve("pages.example", vec![]);
    let mut s = script(SPLIT_CADDY);
    let (res, cap) = go(&dir, &r, false, &mut s);
    res.unwrap();
    let out = cap.out();
    assert!(
        out.contains("warning: admin.example points to 198.51.100.9"),
        "{out}"
    );
    assert!(
        out.contains("warning: pages.example does not resolve"),
        "{out}"
    );
    assert!(!out.contains("warning: blog.example"), "{out}");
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
        (&["Start over", "Single"], "DEPLOY_MODE=split"),
        (
            &["Start over", "Split", "new.example"],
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
                assert!(m.contains("change-host"), "{m}");
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(r.calls().is_empty(), "{:?}", r.calls());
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
    let r = FakeRunner::new();
    r.on(
        "docker compose version",
        ok("Docker Compose version v2.30.0"),
    );
    r.on(
        "docker info",
        Out {
            code: 1,
            stdout: String::new(),
            stderr: "permission denied while trying to connect to the Docker daemon".into(),
        },
    );
    let mut s = script(SPLIT_CADDY);
    let (res, _cap) = go(&dir, &r, false, &mut s);
    match res {
        Err(CtlError::Failed(m)) => {
            assert!(m.contains("this user cannot use it"), "{m}");
            assert!(m.contains("sudo usermod -aG docker $USER"), "{m}");
        }
        other => panic!("unexpected: {other:?}"),
    }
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
    let mut s = script(&["Single", "", "None", "On this server", "Its own", ""]);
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
