use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;
use crate::address::Addresses;
use crate::address::{OldAddress, OldRole, with_redirects};
use crate::commands::testutil::{CADDY_TYPO, Rig, deployment, same_json};
use crate::commands::{Validate, config, restore, rollback, service, status, update};
use crate::envfile::EnvFile;
use crate::i18n::{Lang, set};
use crate::runner::{Cmd, HttpResp, Out, Runner};
use crate::state::CtlFile;
use crate::templates::embedded_caddyfile;
use crate::types::Proxy;
use crate::ui::{Captured, Mode};

const HERE: &str = "203.0.113.7";
const HEALTHY: &str = "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n\
     {\"Service\":\"caddy\",\"State\":\"running\",\"Health\":\"\"}\n";
/// What asks Docker about Caddy's container.
const CADDY_PS: &str = "ps --all --format json caddy";
const COMPOSE: &str = include_str!("../../../deploy/docker-compose.yml");
const NO_PROXY: &str = include_str!("../../../deploy/docker-compose.no-proxy.yml");
const EDIT: &str = "\t@blocked not remote_ip 198.51.100.1\n\trespond @blocked 403\n";

fn out(code: i32, stdout: &str, stderr: &str) -> Out {
    Out {
        code,
        stdout: stdout.into(),
        stderr: stderr.into(),
    }
}

fn http(status: u16, body: &str) -> std::result::Result<HttpResp, String> {
    Ok(HttpResp {
        status,
        body: body.into(),
        millis: 5,
    })
}

/// A running blog: blog.test, in split mode also admin.test and pages.test.
fn blog(mode: DeployMode, proxy: Proxy) -> (tempfile::TempDir, PathBuf) {
    let (tmp, dir) = deployment(5);
    let mut file = CtlFile::load(&dir).unwrap().unwrap();
    file.mode = mode;
    file.proxy = proxy;
    file.save(&dir).unwrap();
    let (admin, pages) = match mode {
        DeployMode::Split => ("admin.test", "pages.test"),
        DeployMode::Single => ("", ""),
    };
    let caddyfile = match proxy {
        Proxy::Caddy => format!("CADDYFILE=./Caddyfile.{}\n", mode.as_str()),
        Proxy::None => String::new(),
    };
    let env = format!(
        "# mine\nDEPLOY_MODE={}\nPUBLIC_HOST=blog.test # the blog\nADMIN_HOST={admin}\n\
         PAGES_HOST={pages}\nSESSION_SECRET=hunter2-very-secret\n{caddyfile}",
        mode.as_str()
    );
    std::fs::write(dir.join(".env"), env).unwrap();
    match proxy {
        Proxy::Caddy => {
            std::fs::write(dir.join("docker-compose.yml"), COMPOSE).unwrap();
            let name = format!("Caddyfile.{}", mode.as_str());
            std::fs::write(dir.join(name), embedded_caddyfile(mode)).unwrap();
            std::fs::create_dir(dir.join("caddy.d")).unwrap();
            std::fs::write(dir.join("caddy.d/custom.caddy"), "# mine\n").unwrap();
        }
        Proxy::None => std::fs::write(dir.join("docker-compose.yml"), NO_PROXY).unwrap(),
    }
    (tmp, dir)
}

/// Docker, GitHub and DNS all work, every `.test` name points here and answers.
fn rig(dir: &Path) -> Rig {
    let r = rig_without(dir, &[]);
    for mode in [DeployMode::Split, DeployMode::Single] {
        let url = format!(
            "https://raw.githubusercontent.com/featherpost/featherpost/v0.4.2/deploy/Caddyfile.{}",
            mode.as_str()
        );
        r.fake.on_http(&url, http(200, embedded_caddyfile(mode)));
    }
    r.fake
        .on_http("http://127.0.0.1:3000/healthz", http(200, ""));
    r
}

fn points_here(r: &Rig, host: &str) {
    r.fake.on_resolve(host, vec![HERE.parse().unwrap()]);
}

/// [`rig`] without GitHub, where these hosts do not answer.
fn rig_without(dir: &Path, silent: &[&str]) -> Rig {
    let r = Rig::new(dir);
    let addr = format!("[{{\"addr_info\":[{{\"local\":\"{HERE}\"}}]}}]");
    r.fake.on("ip -j addr", out(0, &addr, ""));
    r.fake.on("docker compose", out(0, HEALTHY, ""));
    for host in ["blog.test", "admin.test", "pages.test", "new.test"] {
        points_here(&r, host);
        let status = if silent.contains(&host) { 502 } else { 200 };
        r.fake
            .on_http(&format!("https://{host}/healthz"), http(status, ""));
    }
    r
}

/// Does something just before a command whose line contains `at`.
struct Hooked<'a> {
    r: &'a Rig,
    at: &'a str,
    act: &'a dyn Fn(),
}

impl Runner for Hooked<'_> {
    fn run(&self, cmd: &Cmd) -> std::io::Result<Out> {
        if cmd.line().contains(self.at) {
            (self.act)();
        }
        self.r.run(cmd)
    }

    fn run_attached(&self, cmd: &Cmd) -> std::io::Result<i32> {
        self.r.run_attached(cmd)
    }

    fn http_get(&self, url: &str, host: Option<&str>) -> std::result::Result<HttpResp, String> {
        self.r.http_get(url, host)
    }
    fn http_get_here(&self, url: &str) -> std::result::Result<HttpResp, String> {
        self.r.http_get_here(url)
    }

    fn download(&self, url: &str, max: u64) -> std::result::Result<Vec<u8>, String> {
        self.r.download(url, max)
    }

    fn resolve(&self, host: &str) -> Vec<std::net::IpAddr> {
        self.r.resolve(host)
    }

    fn now(&self) -> jiff::Timestamp {
        self.r.now()
    }

    fn sleep(&self, d: std::time::Duration) {
        self.r.sleep(d)
    }
}

/// Every file under the folder with its bytes, without `data/`.
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, at: &Path, all: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(at).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                all.insert(
                    format!("{}/", path.strip_prefix(root).unwrap().display()),
                    vec![],
                );
                walk(root, &path, all);
            } else {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                all.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut all = BTreeMap::new();
    walk(dir, dir, &mut all);
    all
}

/// Answers questions in order: a label by its start, a text as it is (`""` takes the default).
struct Script {
    answers: Vec<&'static str>,
    /// Prompt and default of each text question.
    asked: Vec<(String, Option<String>)>,
}

impl Ask for Script {
    fn choose(&mut self, _: &mut Ui, prompt: &str, labels: &[&str]) -> Result<usize> {
        assert!(!self.answers.is_empty(), "no answer for {prompt}");
        let a = self.answers.remove(0);
        Ok(labels
            .iter()
            .position(|l| l.starts_with(a))
            .unwrap_or_else(|| panic!("no `{a}` in {labels:?}")))
    }

    fn text(
        &mut self,
        _: &mut Ui,
        prompt: &str,
        default: Option<&str>,
        validate: Validate,
    ) -> Result<String> {
        self.asked
            .push((prompt.into(), default.map(str::to_string)));
        assert!(!self.answers.is_empty(), "no answer for {prompt}");
        let a = self.answers.remove(0);
        let a = if a.is_empty() { default.unwrap() } else { a };
        validate(a).unwrap();
        Ok(a.to_string())
    }
}

fn script(answers: &[&'static str]) -> Script {
    Script {
        answers: answers.to_vec(),
        asked: Vec::new(),
    }
}

/// Without a terminal, with `--yes`.
fn go_with(
    dir: &Path,
    r: &dyn Runner,
    a: &Args,
    mode: Mode,
    dry_run: bool,
) -> (Result<()>, Captured) {
    let (mut ui, cap) = Ui::capture(mode, true);
    let mut ctx = Ctx {
        dir: dir.to_path_buf(),
        r,
        ui: &mut ui,
        dry_run,
    };
    let res = flow(&mut ctx, a, None, &mut |ui, q| ui.confirm(q, false));
    (res, cap)
}

fn go(dir: &Path, r: &dyn Runner, a: &Args) -> (Result<()>, Captured) {
    go_with(dir, r, a, Mode::Plain, false)
}

/// At a terminal: `answers` to the questions, `yes` to each confirmation, whose texts are
/// returned with what was on the screen before the last one.
struct Asked {
    res: Result<()>,
    cap: Captured,
    script: Script,
    questions: Vec<String>,
    before: String,
}

fn at_terminal(
    dir: &Path,
    r: &Rig,
    a: &Args,
    answers: &[&'static str],
    confirms: &[bool],
) -> Asked {
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let mut ctx = Ctx {
        dir: dir.to_path_buf(),
        r,
        ui: &mut ui,
        dry_run: false,
    };
    let mut s = script(answers);
    let mut confirms = confirms.to_vec();
    let mut questions = Vec::new();
    let mut before = String::new();
    let res = flow(&mut ctx, a, Some(&mut s), &mut |_, q| {
        questions.push(q.to_string());
        before = cap.out();
        Ok(confirms.remove(0))
    });
    assert!(s.answers.is_empty(), "not asked: {:?}", s.answers);
    Asked {
        res,
        cap,
        script: s,
        questions,
        before,
    }
}

fn to_split() -> Args {
    Args {
        mode: Some(DeployMode::Split),
        admin_host: Some("admin.test".into()),
        pages_host: Some("pages.test".into()),
        ..Args::default()
    }
}

fn to_single() -> Args {
    Args {
        mode: Some(DeployMode::Single),
        ..Args::default()
    }
}

fn rename() -> Args {
    Args {
        public_host: Some("new.test".into()),
        ..Args::default()
    }
}

fn env_of(dir: &Path) -> EnvFile {
    EnvFile::parse(&std::fs::read_to_string(dir.join(".env")).unwrap())
}

fn text(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap()
}

fn append(path: &Path, more: &str) {
    let old = std::fs::read_to_string(path).unwrap();
    std::fs::write(path, old + more).unwrap();
}

/// The `up` calls, by service.
fn started(r: &Rig) -> Vec<String> {
    r.events()
        .iter()
        .filter_map(|e| e.split(" up -d --force-recreate ").nth(1))
        .map(str::to_string)
        .collect()
}

fn usage(res: Result<()>) -> String {
    match res {
        Err(CtlError::Usage(m)) => m,
        other => panic!("unexpected: {other:?}"),
    }
}

fn failed(res: Result<()>) -> String {
    match res {
        Err(CtlError::Failed(m)) => m,
        other => panic!("unexpected: {other:?}"),
    }
}

fn old(host: &str, role: OldRole) -> OldAddress {
    OldAddress {
        host: host.into(),
        role,
    }
}

#[test]
fn one_to_three_writes_env_state_and_caddyfile() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let r = rig(&dir);
    let (res, cap) = go(&dir, &r, &to_split());
    res.unwrap();
    let env = env_of(&dir);
    for (key, want) in [
        ("DEPLOY_MODE", "split"),
        ("PUBLIC_HOST", "blog.test"),
        ("ADMIN_HOST", "admin.test"),
        ("PAGES_HOST", "pages.test"),
        ("CADDYFILE", "./Caddyfile.split"),
        ("SESSION_SECRET", "hunter2-very-secret"),
    ] {
        assert_eq!(env.get(key).as_deref(), Some(want), "{key}");
    }
    assert!(text(&dir, ".env").contains("PUBLIC_HOST=blog.test # the blog\n"));
    let file = CtlFile::load(&dir).unwrap().unwrap();
    assert_eq!(file.mode, DeployMode::Split);
    assert_eq!(
        file.old_addresses,
        [old("blog.test", OldRole::Single)],
        "its old links to /p/ and /admin"
    );
    let caddyfile = text(&dir, "Caddyfile.split");
    assert!(caddyfile.contains("redir /admin* https://admin.test{uri} 302"));
    assert_eq!(started(&r), ["featherpost", "caddy"]);
    let out = cap.out();
    assert!(out.contains("Admin: https://admin.test\n"), "{out}");
    assert!(out.contains("HTML pages: https://pages.test\n"), "{out}");
    assert!(!out.contains("hunter2"), "{out}");
    assert!(!dir.join(".change-host").exists());
    assert!(!dir.join(".change-host.tmp").exists());
}

#[test]
fn three_to_one_blanks_the_other_hosts() {
    let (_t, dir) = blog(DeployMode::Split, Proxy::Caddy);
    let r = rig(&dir);
    let (res, cap) = go(&dir, &r, &to_single());
    res.unwrap();
    let env = env_of(&dir);
    for (key, want) in [
        ("DEPLOY_MODE", "single"),
        ("ADMIN_HOST", ""),
        ("PAGES_HOST", ""),
        ("CADDYFILE", "./Caddyfile.single"),
    ] {
        assert_eq!(env.get(key).as_deref(), Some(want), "{key}");
    }
    let file = CtlFile::load(&dir).unwrap().unwrap();
    assert_eq!(
        file.old_addresses,
        [
            old("admin.test", OldRole::Admin),
            old("pages.test", OldRole::Pages)
        ]
    );
    assert!(text(&dir, "Caddyfile.single").contains("\nadmin.test {"));
    let out = cap.out();
    assert!(out.contains("layer of protection"), "{out}");
    assert!(
        out.contains("DNS records of admin.test, pages.test"),
        "{out}"
    );
}

#[test]
fn a_host_that_does_not_answer_puts_everything_back() {
    for (from, args, silent) in [
        (DeployMode::Single, to_split(), "admin.test"),
        (DeployMode::Split, to_single(), "blog.test"),
        (DeployMode::Split, rename(), "new.test"),
    ] {
        let (_t, dir) = blog(from, Proxy::Caddy);
        let before = files(&dir);
        let r = rig_without(&dir, &[silent]);
        let (res, _) = go(&dir, &r, &args);
        let m = failed(res);
        assert!(m.contains(&format!("{silent} does not answer: 502")), "{m}");
        assert!(m.contains("put back"), "{m}");
        assert_eq!(files(&dir), before);
        assert_eq!(
            started(&r),
            ["featherpost", "caddy", "featherpost", "caddy"]
        );
    }
}

#[test]
fn an_app_that_does_not_start_puts_everything_back() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    let r = rig(&dir);
    r.on(" ps ", out(0, HEALTHY, ""));
    r.on(" ps ", out(0, &HEALTHY.replace("healthy", "unhealthy"), ""));
    r.on(" ps ", out(0, HEALTHY, ""));
    let (res, cap) = go(&dir, &r, &to_split());
    let m = failed(res);
    assert!(m.contains("featherpost is unhealthy"), "{m}");
    assert!(cap.out().contains("Last 30 log lines"), "{}", cap.out());
    assert_eq!(files(&dir), before);
    assert_eq!(started(&r), ["featherpost", "featherpost", "caddy"]);
}

#[test]
fn a_skipped_host_is_a_warning_but_the_old_one_must_still_answer() {
    let args = Args {
        skip_dns_check: true,
        ..to_split()
    };
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let r = rig(&dir);
    r.fake.on_resolve("admin.test", vec![]);
    let (res, cap) = go_with(&dir, &r, &args, Mode::Json, false);
    res.unwrap();
    let v: serde_json::Value = serde_json::from_str(cap.out().trim()).unwrap();
    assert_eq!(
        v,
        serde_json::json!({
            "mode": "split",
            "public_host": "blog.test",
            "admin_host": "admin.test",
            "pages_host": "pages.test",
            "changed": true,
            "old_addresses": [{ "host": "blog.test", "role": "single" }],
            "skipped": ["admin.test"],
            "here_only": [],
        })
    );
    let err = cap.err();
    assert!(
        err.contains("warning: ") && err.contains("admin.test"),
        "{err}"
    );
    assert!(!err.contains("ok: The blog's addresses"), "{err}");
    let asked = r
        .events()
        .contains(&"GET https://admin.test/healthz".into());
    assert!(!asked, "another server may answer there");

    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    let r = rig_without(&dir, &["blog.test"]);
    r.fake.on_resolve("admin.test", vec![]);
    let (res, _) = go(&dir, &r, &args);
    assert!(failed(res).contains("blog.test does not answer"));
    assert_eq!(files(&dir), before);
}

/// Many servers cannot reach their own public address, so silence says nothing about a name
/// whose DNS nobody checked.
#[test]
fn a_skipped_host_that_points_here_but_is_silent_is_a_warning() {
    let args = Args {
        skip_dns_check: true,
        ..rename()
    };
    let run = |mode: Mode| {
        let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
        let r = rig_without(&dir, &["new.test"]);
        let (res, cap) = go_with(&dir, &r, &args, mode, false);
        res.unwrap();
        assert_eq!(env_of(&dir).get("PUBLIC_HOST").as_deref(), Some("new.test"));
        assert!(!dir.join(".change-host").exists());
        assert_eq!(started(&r), ["featherpost", "caddy"]);
        cap
    };
    let said = run(Mode::Plain).out();
    let warned = |l: &str| l.starts_with("warning: ") && l.contains("new.test does not answer");
    assert!(said.lines().any(warned), "{said}");
    assert!(said.contains("80 and 443"), "{said}");
    assert!(!said.contains("does not point to this machine"), "{said}");
    assert!(!said.contains("ok: The blog"), "{said}");
    let v: serde_json::Value = serde_json::from_str(run(Mode::Json).out().trim()).unwrap();
    assert_eq!(v["skipped"], serde_json::json!(["new.test"]));
    assert_eq!(v["changed"], true);

    // An answer from here is a check.
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let (res, cap) = go(&dir, &rig(&dir), &args);
    res.unwrap();
    let said = cap.out();
    assert!(
        said.contains("ok: The blog's addresses are changed"),
        "{said}"
    );
}

/// The same after "Continue anyway", when the record is right by the time of the switch.
#[test]
fn continue_anyway_makes_silence_a_warning() {
    let elsewhere = || vec!["198.51.100.9".parse().unwrap()];
    let looks = {
        let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
        let r = rig(&dir);
        r.fake.on_resolve("new.test", elsewhere());
        let asked = at_terminal(&dir, &r, &rename(), &["Continue anyway"], &[true]);
        asked.res.unwrap();
        let calls = r.fake.calls();
        calls.iter().filter(|c| *c == "resolve new.test").count() - 1
    };
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let r = rig_without(&dir, &["new.test"]);
    let mut answers = vec![elsewhere(); looks];
    answers.push(vec![HERE.parse().unwrap()]);
    r.fake.on_resolve_then("new.test", answers);
    let asked = at_terminal(&dir, &r, &rename(), &["Continue anyway"], &[true]);
    asked.res.unwrap();
    let said = asked.cap.out();
    assert!(said.contains("new.test does not answer"), "{said}");
    assert!(!said.contains("ok: The blog"), "{said}");
    assert_eq!(env_of(&dir).get("PUBLIC_HOST").as_deref(), Some("new.test"));
}

#[test]
fn a_host_that_was_not_skipped_still_fails_beside_a_skipped_one() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    let r = rig_without(&dir, &["pages.test"]);
    r.fake.on_resolve("admin.test", vec![]);
    let asked = at_terminal(&dir, &r, &to_split(), &["Continue anyway"], &[true]);
    let m = failed(asked.res);
    assert!(m.contains("pages.test does not answer: 502"), "{m}");
    assert_eq!(files(&dir), before);
}

#[test]
fn unconfirmed_names_and_the_next_update() {
    for (lang, want) in [
        (Lang::En, "stops at its check"),
        (Lang::Vi, "sẽ dừng ở bước kiểm tra"),
    ] {
        set(lang);
        let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
        let args = Args {
            skip_dns_check: true,
            ..rename()
        };
        let r = rig(&dir);
        r.fake.on_resolve("new.test", vec![]);
        let (res, cap) = go(&dir, &r, &args);
        res.unwrap();
        let said = cap.out();
        let named = |l: &str| l.contains("`fpostctl update`") && l.contains(want);
        assert!(said.lines().any(named), "{said}");
        // Nothing of it when all is well.
        let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
        let (res, cap) = go(&dir, &rig(&dir), &rename());
        res.unwrap();
        assert!(!cap.out().contains("fpostctl update"), "{}", cap.out());
    }
}

#[test]
fn a_dns_record_that_is_gone_is_not_to_be_kept() {
    let keep = "Keep the DNS records of ";
    let said = |points_to: &[&str]| {
        let (_t, dir) = blog(DeployMode::Split, Proxy::Caddy);
        let r = rig(&dir);
        let ips = points_to.iter().map(|ip| ip.parse().unwrap()).collect();
        r.fake.on_resolve("admin.test", ips);
        let (res, cap) = go(&dir, &r, &to_single());
        res.unwrap();
        cap.out()
    };
    for gone in [&[][..], &["198.51.100.9"]] {
        let out = said(gone);
        assert!(out.contains(&format!("{keep}pages.test:")), "{out}");
        let named = |l: &str| l.contains("admin.test") && l.contains("`--forget-redirects`");
        assert!(out.lines().any(named), "{out}");
    }
    // Cloudflare's proxy may well lead here, and a right record beside a leftover does.
    for kept in [&["104.16.0.1"][..], &[HERE, "198.51.100.9"], &[HERE]] {
        let out = said(kept);
        assert!(
            out.contains(&format!("{keep}admin.test, pages.test:")),
            "{out}"
        );
        assert!(!out.contains("--forget-redirects"), "{out}");
    }
}

/// The record can go wrong between the wait and the end.
#[test]
fn a_name_that_leaves_this_machine_again_is_not_asked() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let r = rig_without(&dir, &["new.test"]);
    r.fake.on_resolve_then(
        "new.test",
        vec![
            vec![HERE.parse().unwrap()],
            vec!["198.51.100.9".parse().unwrap()],
        ],
    );
    let (res, cap) = go(&dir, &r, &rename());
    res.unwrap();
    assert_eq!(env_of(&dir).get("PUBLIC_HOST").as_deref(), Some("new.test"));
    let out = cap.out();
    assert!(
        out.contains("warning: ") && !out.contains("ok: The blog"),
        "{out}"
    );
}

/// What a run that died after writing its files leaves behind.
fn interrupted(dir: &Path) {
    let r = rig_without(dir, &["admin.test"]);
    r.on("force-recreate featherpost", out(0, "", ""));
    r.on("force-recreate featherpost", out(1, "", "no docker"));
    let (res, cap) = go(dir, &r, &to_split());
    let m = failed(res);
    for want in [
        "admin.test does not answer",
        "no docker",
        ".change-host",
        "run `fpostctl change-host` again",
    ] {
        assert!(m.contains(want), "{want}: {m}\n{}", cap.out());
    }
}

/// Caddy's container in this state, as Docker reports it.
fn caddy_is(state: &str) -> Out {
    let line = format!("{{\"Service\":\"caddy\",\"State\":\"{state}\",\"Health\":\"\"}}\n");
    out(0, &line, "")
}

/// Docker makes a folder where a container mounts a file that is not there, such as at a start
/// of the machine after a power loss.
#[test]
fn a_folder_docker_made_does_not_block_putting_back() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    interrupted(&dir);
    let new = dir.join("Caddyfile.split");
    assert!(new.is_file(), "Caddy's container still mounts it");
    for name in ["Caddyfile.split", "Caddyfile.single"] {
        std::fs::remove_file(dir.join(name)).unwrap();
        std::fs::create_dir(dir.join(name)).unwrap();
    }
    std::fs::write(new.join("mine"), "").unwrap();
    let r = rig(&dir);
    let m = failed(go(&dir, &r, &to_single()).0);
    assert!(m.contains(&new.display().to_string()), "{m}");
    assert!(dir.join(".change-host").is_dir());

    std::fs::remove_file(new.join("mine")).unwrap();
    go(&dir, &r, &to_single()).0.unwrap();
    assert_eq!(files(&dir), before);
}

#[test]
fn a_folder_docker_made_does_not_block_a_change() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let new = dir.join("Caddyfile.split");
    std::fs::create_dir(&new).unwrap();
    std::fs::write(new.join("mine"), "").unwrap();
    let before = files(&dir);
    let r = rig(&dir);
    let m = failed(go(&dir, &r, &to_split()).0);
    assert!(
        m.contains(&new.display().to_string()) && m.contains("Nothing was changed"),
        "{m}"
    );
    assert_eq!(files(&dir), before);

    std::fs::remove_file(new.join("mine")).unwrap();
    go(&dir, &r, &to_split()).0.unwrap();
    assert!(new.is_file());
}

/// Caddy still runs with what it read before the typo; a new container would not start.
#[test]
fn a_caddyfile_that_caddy_cannot_read_stops_the_change_before_it_starts() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    let r = rig(&dir);
    r.on("caddy validate", out(1, "", CADDY_TYPO));
    let (res, _) = go(&dir, &r, &rename());
    let m = failed(res);
    assert!(
        m.contains("custom.caddy:1: unrecognized directive: heder"),
        "{m}"
    );
    assert!(m.contains("Nothing was changed"), "{m}");
    assert!(!m.contains("level"), "Caddy's own log format: {m}");
    assert_eq!(files(&dir), before);
    assert!(started(&r).is_empty());
}

/// The running container may still hold a file that was replaced since, or none at all, so a
/// new one is asked: it sees the files as they are.
#[test]
fn a_new_container_reads_the_caddyfile_not_the_running_one() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let r = rig(&dir);
    let (res, cap) = go(&dir, &r, &rename());
    assert!(res.is_ok(), "{res:?} {}", cap.out());
    let asked = r.events().iter().position(|e| {
        e.contains(
            "run --rm --no-deps -T --entrypoint caddy caddy validate --config /etc/caddy/Caddyfile",
        )
    });
    let first_start = r
        .events()
        .iter()
        .position(|e| e.contains("--force-recreate"));
    assert!(asked.is_some() && asked < first_start, "{:?}", r.events());
}

/// The wait for DNS can take hours, and the owner may edit files meanwhile.
#[test]
fn a_typo_made_while_waiting_for_dns_stops_the_change() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    let r = rig(&dir);
    r.on("caddy validate", out(0, "Valid configuration\n", ""));
    r.on("caddy validate", out(1, "", CADDY_TYPO));
    let (res, _) = go(&dir, &r, &rename());
    let m = failed(res);
    assert!(
        m.contains("heder") && m.contains("Nothing was changed"),
        "{m}"
    );
    assert_eq!(files(&dir), before);
    assert!(started(&r).is_empty());
}

#[test]
fn a_missing_caddy_d_stops_the_change_before_docker_makes_one() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    std::fs::remove_dir_all(dir.join("caddy.d")).unwrap();
    let r = rig(&dir);
    let (res, _) = go(&dir, &r, &rename());
    let m = failed(res);
    assert!(
        m.contains("caddy.d") && m.contains("Nothing was changed"),
        "{m}"
    );
    assert!(!r.events().iter().any(|e| e.contains(" run ")));
    assert!(started(&r).is_empty());
}

/// Putting back is the way out: a typo in `caddy.d` must not stand in its way.
#[test]
fn putting_back_does_not_ask_whether_caddy_can_read_its_configuration() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    interrupted(&dir);
    assert_ne!(files(&dir), before);
    let r = rig(&dir);
    r.on("caddy validate", out(1, "", CADDY_TYPO));
    let (res, _) = go(&dir, &r, &rename());
    assert!(failed(res).contains("heder"));
    assert_eq!(files(&dir), before);
    let put_back = r
        .events()
        .iter()
        .position(|e| e.contains("--force-recreate"));
    let asked = r.events().iter().position(|e| e.contains("caddy validate"));
    assert!(put_back.is_some() && put_back < asked, "{:?}", r.events());
}

/// No host can be asked, so only Caddy's container can tell.
#[test]
fn a_caddy_that_does_not_start_puts_everything_back() {
    let args = Args {
        skip_dns_check: true,
        ..rename()
    };
    // A crash loop is "running" for moments.
    for states in [
        &["running", "running", "restarting", "running"][..],
        &["exited", "running"],
    ] {
        let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
        let before = files(&dir);
        let r = rig(&dir);
        r.fake.on_resolve("new.test", vec![]);
        for state in states {
            r.on(CADDY_PS, caddy_is(state));
        }
        r.on(" logs ", out(0, "unrecognized directive: foo\n", ""));
        let (res, cap) = go(&dir, &r, &args);
        let m = failed(res);
        assert!(m.contains("caddy") && m.contains("put back"), "{m}");
        assert!(!m.contains("Caddy was not seen running"), "{m}");
        let said = cap.out();
        assert!(said.contains("unrecognized directive: foo"), "{said}");
        assert_eq!(files(&dir), before);
        assert_eq!(
            started(&r),
            ["featherpost", "caddy", "featherpost", "caddy"]
        );
    }
}

#[test]
fn a_caddy_that_stays_down_after_putting_back_is_named() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    let r = rig(&dir);
    r.on(CADDY_PS, caddy_is("restarting"));
    let m = failed(go(&dir, &r, &rename()).0);
    assert!(
        m.contains(
            "Everything was put back, but Caddy was not seen running steadily: caddy keeps \
             restarting: it stops at start (see the logs) (`fpostctl logs --caddy` shows its logs)"
        ),
        "{m}"
    );
    assert_eq!(files(&dir), before);
}

/// Docker that stops answering says nothing about Caddy: its own words are the reason.
#[test]
fn putting_back_keeps_the_real_reason_when_docker_cannot_tell_about_caddy() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let r = rig(&dir);
    r.on(CADDY_PS, out(1, "", "Cannot connect to the Docker daemon"));
    let m = failed(go(&dir, &r, &rename()).0);
    let (_, back) = m.split_once("Everything was put back, but ").unwrap();
    assert!(back.contains("Cannot connect to the Docker daemon"), "{m}");
}

/// A power loss can leave an empty file.
#[test]
fn a_damaged_fpostctl_toml_is_repaired() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    interrupted(&dir);
    std::fs::write(dir.join("fpostctl.toml"), "").unwrap();
    // The others lead here.
    let m = usage(state::require(&dir).map(drop));
    assert!(m.contains("fpostctl change-host"), "{m}");
    let r = rig(&dir);
    go_with(&dir, &r, &to_single(), Mode::Plain, true)
        .0
        .unwrap();
    go(&dir, &r, &to_single()).0.unwrap();
    assert_eq!(files(&dir), before);
}

#[test]
fn a_caddy_that_cannot_be_restarted_puts_everything_back() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    let r = rig(&dir);
    r.on("force-recreate caddy", out(1, "", "port is taken"));
    r.on("force-recreate caddy", out(0, "", ""));
    let m = failed(go(&dir, &r, &to_split()).0);
    assert!(m.contains("port is taken"), "{m}");
    assert!(m.contains("Everything was put back"), "{m}");
    assert_eq!(files(&dir), before);
    assert_eq!(
        started(&r),
        ["featherpost", "caddy", "featherpost", "caddy"]
    );
}

#[test]
fn a_change_that_cannot_be_ended_says_what_to_do() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    let r = rig(&dir);
    // Not a folder, so it cannot be removed as one.
    let in_the_way = dir.join(".change-host.tmp");
    let hooked = Hooked {
        r: &r,
        at: CADDY_PS,
        act: &|| std::fs::write(&in_the_way, "").unwrap(),
    };
    let m = failed(go(&dir, &hooked, &rename()).0);
    let folder = dir.join(".change-host").display().to_string();
    assert!(m.contains(&folder) && m.contains("by hand"), "{m}");
    assert_eq!(env_of(&dir).get("PUBLIC_HOST").as_deref(), Some("new.test"));

    // The same at the end of putting back: it can be done again.
    let same = Args {
        public_host: Some("blog.test".into()),
        ..Args::default()
    };
    let m = failed(go(&dir, &hooked, &same).0);
    assert!(m.contains("run `fpostctl change-host` again"), "{m}");
    std::fs::remove_file(&in_the_way).unwrap();
    go(&dir, &r, &same).0.unwrap();
    assert_eq!(files(&dir), before);
}

#[test]
fn files_that_are_back_already_do_not_stop_putting_back() {
    for back in [".env", "fpostctl.toml", "Caddyfile.split"] {
        let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
        let before = files(&dir);
        interrupted(&dir);
        for name in [".env", "fpostctl.toml"] {
            std::fs::write(dir.join(name), "half").unwrap();
        }
        match before.get(back) {
            Some(bytes) => std::fs::write(dir.join(back), bytes).unwrap(),
            None => std::fs::remove_file(dir.join(back)).unwrap(),
        }
        go(&dir, &rig(&dir), &to_single()).0.unwrap();
        assert_eq!(files(&dir), before, "{back}");
    }
}

#[test]
fn a_dry_run_over_an_unfinished_change_prints_json() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    interrupted(&dir);
    let (res, cap) = go_with(&dir, &rig(&dir), &to_split(), Mode::Json, true);
    res.unwrap();
    let v: serde_json::Value = serde_json::from_str(cap.out().trim()).unwrap();
    assert_eq!(
        v,
        serde_json::json!({ "changed": false, "dry_run": true, "unfinished": true })
    );
}

#[test]
fn status_start_and_restart_name_an_unfinished_change() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let run = |command: &str, mode: Mode| {
        let r = rig(&dir);
        let (mut ui, cap) = Ui::capture(mode, false);
        let mut ctx = Ctx {
            dir: dir.clone(),
            r: &r,
            ui: &mut ui,
            dry_run: false,
        };
        match command {
            "start" => service::start(&mut ctx).unwrap(),
            "restart" => service::restart(&mut ctx).unwrap(),
            _ => status::run(&mut ctx).unwrap(),
        }
        cap
    };
    let json =
        |cap: &Captured| -> serde_json::Value { serde_json::from_str(cap.out().trim()).unwrap() };
    for command in ["status", "start", "restart"] {
        let out = run(command, Mode::Plain).out();
        assert!(!out.contains("change-host"), "{out}");
    }
    assert_eq!(
        json(&run("status", Mode::Json))["address_change_unfinished"],
        false
    );
    interrupted(&dir);
    for command in ["status", "start", "restart"] {
        let out = run(command, Mode::Plain).out();
        let named = |l: &&str| l.starts_with("warning: ") && l.contains("`fpostctl change-host`");
        assert_eq!(out.lines().filter(named).count(), 1, "{out}");
    }
    let cap = run("status", Mode::Json);
    assert_eq!(json(&cap)["address_change_unfinished"], true);
    assert!(!cap.out().contains("change-host"), "{}", cap.out());
}

#[test]
fn an_interrupted_run_is_put_back_first() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    interrupted(&dir);
    assert!(dir.join(".change-host").is_dir());
    // As if it had died before anything was put back, and once more half way through.
    std::fs::write(dir.join("Caddyfile.split"), "half").unwrap();
    std::fs::write(dir.join(".env"), "DEPLOY_MODE=split\n").unwrap();
    let mut file = CtlFile::load(&dir).unwrap().unwrap();
    file.mode = DeployMode::Split;
    file.save(&dir).unwrap();

    let r = rig(&dir);
    let (res, cap) = go_with(&dir, &r, &to_split(), Mode::Plain, true);
    res.unwrap();
    assert!(cap.out().contains("did not finish"), "{}", cap.out());
    assert_eq!(text(&dir, "Caddyfile.split"), "half", "a dry run");
    assert!(r.events().is_empty(), "{:?}", r.events());

    // The addresses of before are asked for: once put back, there is nothing to change.
    let (res, cap) = go(&dir, &r, &to_single());
    res.unwrap();
    let out = cap.out();
    let (first, then) = out.split_once("did not finish").unwrap();
    assert!(first.is_empty() || first == "warning: an earlier change of the blog's address ");
    assert!(then.contains("nothing to change"), "{out}");
    assert_eq!(files(&dir), before);
    assert_eq!(started(&r), ["featherpost", "caddy"]);
}

#[test]
fn a_half_made_or_half_removed_folder_is_not_an_unfinished_change() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let tmp = dir.join(".change-host.tmp");
    std::fs::create_dir(&tmp).unwrap();
    std::fs::write(tmp.join(".env"), "PUBLIC_HOST=wrong.test\n").unwrap();
    let (res, cap) = go(&dir, &rig(&dir), &rename());
    res.unwrap();
    assert!(!cap.out().contains("did not finish"), "{}", cap.out());
    assert!(!tmp.exists());
    assert_eq!(env_of(&dir).get("PUBLIC_HOST").as_deref(), Some("new.test"));
}

#[test]
fn the_saved_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let open = std::fs::Permissions::from_mode(0o644);
    std::fs::set_permissions(dir.join(".env"), open).unwrap();
    interrupted(&dir);
    let mode = |p: &str| dir.join(p).metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(".change-host"), 0o700);
    assert_eq!(mode(".change-host/.env"), 0o600);
    // Caddy runs without the right to read other users' private files.
    assert_eq!(mode("Caddyfile.single"), 0o644);
}

#[test]
fn an_edited_caddyfile_is_refused_without_the_flag() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    append(&dir.join("Caddyfile.single"), EDIT);
    let before = files(&dir);
    let r = rig(&dir);
    let (res, cap) = go(&dir, &r, &to_split());
    let m = usage(res);
    assert!(m.contains("--replace-caddyfile"), "{m}");
    assert!(
        cap.out().contains("+\trespond @blocked 403"),
        "{}",
        cap.out()
    );
    assert_eq!(files(&dir), before);
    assert!(started(&r).is_empty());

    // At a terminal it is a question of its own, before the general one.
    let asked = at_terminal(&dir, &r, &to_split(), &[], &[false]);
    asked.res.unwrap();
    assert_eq!(asked.questions.len(), 1);
    assert!(asked.questions[0].contains("Caddyfile.single"));
    assert_eq!(files(&dir), before);

    let args = Args {
        replace_caddyfile: true,
        ..to_split()
    };
    let (res, _) = go(&dir, &r, &args);
    res.unwrap();
    assert!(!text(&dir, "Caddyfile.split").contains("@blocked not remote_ip 198"));
    assert!(text(&dir, "Caddyfile.single").contains(EDIT));
}

/// Redirects that fpostctl wrote are no edits.
#[test]
fn there_and_back_again_asks_nothing_about_the_caddyfile() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let r = rig(&dir);
    for args in [to_split(), to_single(), to_split()] {
        let (res, cap) = go(&dir, &r, &args);
        res.unwrap();
        assert!(!cap.out().contains("+++"), "{}", cap.out());
    }
    // One left in the folder with edits is replaced, but not unseen.
    append(&dir.join("Caddyfile.single"), EDIT);
    let (res, cap) = go(&dir, &r, &to_single());
    res.unwrap();
    assert!(
        cap.out().contains("-\trespond @blocked 403"),
        "{}",
        cap.out()
    );
}

#[test]
fn a_rename_keeps_edits_in_the_caddyfile() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let path = dir.join("Caddyfile.single");
    append(&path, EDIT);
    let mine = text(&dir, "Caddyfile.single");
    let r = rig(&dir);
    let (res, _) = go(&dir, &r, &rename());
    res.unwrap();
    let now = text(&dir, "Caddyfile.single");
    assert!(now.starts_with(&mine), "{now}");
    assert!(now.contains("\nblog.test {"), "{now}");
    assert!(!r.events().iter().any(|e| e.contains("githubusercontent")));
}

#[test]
fn a_custom_caddyfile_path_stays_only_for_a_rename() {
    let custom = |mode| {
        let (t, dir) = blog(mode, Proxy::Caddy);
        std::fs::create_dir(dir.join("conf")).unwrap();
        let name = format!("Caddyfile.{}", mode.as_str());
        std::fs::rename(dir.join(name), dir.join("conf/my.caddyfile")).unwrap();
        let env = text(&dir, ".env");
        let line = format!("./Caddyfile.{}", mode.as_str());
        std::fs::write(dir.join(".env"), env.replace(&line, "conf/my.caddyfile")).unwrap();
        (t, dir)
    };
    let (_t, dir) = custom(DeployMode::Single);
    let (res, _) = go(&dir, &rig(&dir), &rename());
    res.unwrap();
    let env = env_of(&dir);
    assert_eq!(env.get("CADDYFILE").as_deref(), Some("conf/my.caddyfile"));
    assert!(text(&dir, "conf/my.caddyfile").contains("\nblog.test {"));
    assert!(!dir.join("Caddyfile.single").exists());

    let (_t, dir) = custom(DeployMode::Single);
    let mine = text(&dir, "conf/my.caddyfile");
    let (res, cap) = go(&dir, &rig(&dir), &to_split());
    res.unwrap();
    let env = env_of(&dir);
    assert_eq!(env.get("CADDYFILE").as_deref(), Some("./Caddyfile.split"));
    assert_eq!(text(&dir, "conf/my.caddyfile"), mine);
    let out = cap.out();
    assert!(
        out.contains("conf/my.caddyfile stays on disk, unused"),
        "{out}"
    );
}

#[test]
fn a_caddyfile_that_cannot_take_the_redirects_stops_before_any_change() {
    let (_t, dir) = blog(DeployMode::Split, Proxy::Caddy);
    let path = dir.join("Caddyfile.split");
    let shared = text(&dir, "Caddyfile.split")
        .replace("{$PUBLIC_HOST} {", "{$PUBLIC_HOST}, {$ADMIN_HOST} {");
    let mut file = CtlFile::load(&dir).unwrap().unwrap();
    file.old_addresses = vec![old("blog.test", OldRole::Single)];
    file.save(&dir).unwrap();
    let addresses = Addresses::from_env(&env_of(&dir), DeployMode::Split);
    let marked = with_redirects(
        embedded_caddyfile(DeployMode::Split),
        &addresses,
        &[old("a.test", OldRole::Admin)],
    )
    .unwrap();
    let edited = marked.replacen(
        "a.test { # fpostctl redirects\n",
        "a.test { # fpostctl redirects\n\tlog\n",
        1,
    );
    assert_ne!(edited, marked);
    let args = Args {
        admin_host: Some("new.test".into()),
        ..Args::default()
    };
    for (caddyfile, said) in [(shared, "of its own"), (edited, "`log`")] {
        std::fs::write(&path, caddyfile).unwrap();
        let before = files(&dir);
        let r = rig(&dir);
        let (res, _) = go(&dir, &r, &args);
        let m = failed(res);
        assert!(m.contains(said), "{m}");
        assert_eq!(files(&dir), before);
        assert!(started(&r).is_empty());
    }
}

#[test]
fn yes_does_not_skip_dns() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    let r = rig(&dir);
    r.fake.on_resolve("admin.test", vec![]);
    let (res, _) = go(&dir, &r, &to_split());
    let m = failed(res);
    assert!(
        m.contains("DNS is still not right") && m.contains("admin.test"),
        "{m}"
    );
    assert_eq!(files(&dir), before);
    assert!(started(&r).is_empty());

    let asked = at_terminal(&dir, &r, &to_split(), &["Quit"], &[true]);
    asked.res.unwrap();
    let out = asked.cap.out();
    assert!(out.contains("Nothing was changed"), "{out}");
    assert_eq!(files(&dir), before);
}

#[test]
fn offline_uses_the_built_in_caddyfile() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    // This rig knows no GitHub.
    let r = rig_without(&dir, &[]);
    let (res, cap) = go(&dir, &r, &to_split());
    res.unwrap();
    assert!(cap.out().contains("built into fpostctl"), "{}", cap.out());
    assert!(text(&dir, "Caddyfile.split").contains("{$ADMIN_HOST} {"));

    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    append(&dir.join(".env"), "FEATHERPOST_IMAGE=me/blog\n");
    let r = rig(&dir);
    let (res, cap) = go(&dir, &r, &to_split());
    res.unwrap();
    assert!(cap.out().contains("built into fpostctl"), "{}", cap.out());
    assert!(!r.events().iter().any(|e| e.contains("githubusercontent")));
}

#[test]
fn an_unfinished_update_refuses() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let mut file = CtlFile::load(&dir).unwrap().unwrap();
    file.state.as_mut().unwrap().pending_version = Some("0.4.3".into());
    file.save(&dir).unwrap();
    let before = files(&dir);
    let r = rig(&dir);
    let (res, _) = go(&dir, &r, &rename());
    assert!(usage(res).contains("0.4.3 did not finish"));
    assert_eq!(files(&dir), before);
    assert!(r.events().is_empty());
}

#[test]
fn google_portfolio_and_sign_in_notes_come_before_the_question() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    append(&dir.join(".env"), "GOOGLE_CLIENT_ID=abc\n");
    let before = files(&dir);
    let r = rig(&dir);
    let asked = at_terminal(&dir, &r, &to_split(), &[], &[false]);
    asked.res.unwrap();
    for want in [
        "sign in again",
        "https://admin.test/admin/auth/google/callback",
        "https://admin.test/admin/settings/backup/drive/callback",
        "fpostctl config portfolio <domain>",
    ] {
        assert!(asked.before.contains(want), "{want}: {}", asked.before);
    }
    assert!(!asked.before.contains("layer of protection"));
    assert_eq!(files(&dir), before);

    // None of it when only the pages move.
    let (_t, dir) = blog(DeployMode::Split, Proxy::Caddy);
    append(&dir.join(".env"), "GOOGLE_CLIENT_ID=abc\n");
    let args = Args {
        pages_host: Some("new.test".into()),
        ..Args::default()
    };
    let asked = at_terminal(&dir, &rig(&dir), &args, &[], &[true]);
    asked.res.unwrap();
    for not in ["sign in again", "callback", "portfolio"] {
        assert!(!asked.before.contains(not), "{not}: {}", asked.before);
    }
    assert!(asked.before.contains("DNS records of pages.test"));
}

#[test]
fn without_caddy_the_proxy_is_left_to_its_owner() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::None);
    let r = rig(&dir);
    let (res, cap) = go(&dir, &r, &to_split());
    res.unwrap();
    for e in r.fake.calls() {
        assert!(!e.contains("caddy") && !e.starts_with("resolve"), "{e}");
    }
    assert_eq!(started(&r), ["featherpost"]);
    assert_eq!(env_of(&dir).get("CADDYFILE"), None);
    assert!(!dir.join("Caddyfile.split").exists());
    let out = cap.out();
    for want in [
        "Nginx example",
        "https://blog.test/p/* -> https://pages.test/*",
        "https://blog.test/admin* -> https://admin.test/admin*",
    ] {
        assert!(out.contains(want), "{want}: {out}");
    }
}

#[test]
fn dry_run_changes_nothing() {
    for proxy in [Proxy::Caddy, Proxy::None] {
        let (_t, dir) = blog(DeployMode::Single, proxy);
        let before = files(&dir);
        let r = rig(&dir);
        let (res, cap) = go_with(&dir, &r, &to_split(), Mode::Plain, true);
        res.unwrap();
        assert_eq!(files(&dir), before);
        for e in r.fake.calls() {
            assert!(e.starts_with("GET https://raw."), "{e}");
        }
        let out = cap.out();
        assert!(out.contains("https://admin.test"), "{out}");
        assert!(out.contains("nothing is changed"), "{out}");
    }
    // An edited Caddyfile is shown, not refused.
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    append(&dir.join("Caddyfile.single"), EDIT);
    let (res, cap) = go_with(&dir, &rig(&dir), &to_split(), Mode::Plain, true);
    res.unwrap();
    assert!(cap.out().contains("--replace-caddyfile"), "{}", cap.out());
}

#[test]
fn forget_redirects_empties_the_list_and_the_caddyfile() {
    let forget = Args {
        forget_redirects: true,
        ..Args::default()
    };
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let r = rig(&dir);
    go(&dir, &r, &rename()).0.unwrap();
    assert!(text(&dir, "Caddyfile.single").contains("fpostctl redirects"));
    // Alone it keeps the addresses and needs no other flag.
    let (res, cap) = go(&dir, &r, &forget);
    res.unwrap();
    let said = cap.out();
    assert!(said.contains("blog.test"), "{said}");
    assert!(
        said.contains("ok: The old addresses no longer lead to the blog"),
        "{said}"
    );
    assert!(!said.contains("addresses are changed"), "{said}");
    assert_eq!(
        text(&dir, "Caddyfile.single"),
        embedded_caddyfile(DeployMode::Single)
    );
    let file = CtlFile::load(&dir).unwrap().unwrap();
    assert_eq!(file.old_addresses, []);
    assert_eq!(env_of(&dir).get("PUBLIC_HOST").as_deref(), Some("new.test"));
    let (res, cap) = go(&dir, &r, &forget);
    res.unwrap();
    assert!(cap.out().contains("nothing to change"), "{}", cap.out());

    // With a change of address the name given up is forgotten too.
    let args = Args {
        public_host: Some("blog.test".into()),
        ..forget
    };
    go(&dir, &r, &args).0.unwrap();
    assert!(!text(&dir, "Caddyfile.single").contains("fpostctl redirects"));

    // Without Caddy nothing was shown, so nothing is referred to.
    let (_t, dir) = blog(DeployMode::Single, Proxy::None);
    let r = rig(&dir);
    go(&dir, &r, &rename()).0.unwrap();
    let forget = Args {
        forget_redirects: true,
        ..Args::default()
    };
    let (res, cap) = go(&dir, &r, &forget);
    res.unwrap();
    let said = cap.out();
    assert!(
        !said.contains("shown above") && !said.contains("addresses are changed"),
        "{said}"
    );
    assert!(said.contains("your reverse proxy"), "{said}");
}

#[test]
fn data_is_never_touched() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let r = rig(&dir);
    go(&dir, &r, &to_split()).0.unwrap();
    let r2 = rig_without(&dir, &["blog.test"]);
    go(&dir, &r2, &to_single()).0.unwrap_err();
    for e in r.events().iter().chain(&r2.events()) {
        assert!(!e.contains("tar ") && !e.contains("docker run"), "{e}");
    }
    assert_eq!(text(&dir, "caddy.d/custom.caddy"), "# mine\n");
}

#[test]
fn the_same_addresses_change_nothing() {
    let (_t, dir) = blog(DeployMode::Split, Proxy::Caddy);
    let before = files(&dir);
    let r = rig(&dir);
    let args = Args {
        public_host: Some("https://Blog.test/".into()),
        ..to_split()
    };
    let (res, cap) = go_with(&dir, &r, &args, Mode::Json, false);
    res.unwrap();
    let v: serde_json::Value = serde_json::from_str(cap.out().trim()).unwrap();
    assert_eq!(v["changed"], false);
    assert_eq!(files(&dir), before);
    assert!(r.events().is_empty(), "{:?}", r.events());
}

#[test]
fn missing_and_wrong_flags_are_named() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    append(&dir.join(".env"), "PORTFOLIO_HOST=me.test\n");
    let before = files(&dir);
    let r = rig(&dir);
    let host = |h: &str| Some(h.to_string());
    let split = |admin: Option<String>, pages: Option<String>| Args {
        mode: Some(DeployMode::Split),
        admin_host: admin,
        pages_host: pages,
        ..Args::default()
    };
    for (args, want) in [
        (Args::default(), &["--mode", "--public-host"][..]),
        (split(None, None), &["--admin-host", "--pages-host"]),
        (split(host("a.test"), None), &["--pages-host"]),
        (split(host("a.test"), host("A.test")), &["a.test", "differ"]),
        (split(host("me.test"), host("p.test")), &["PORTFOLIO_HOST"]),
        (split(host("a b"), host("p.test")), &["--admin-host"]),
        (
            Args {
                admin_host: host("a.test"),
                ..Args::default()
            },
            &["--admin-host", "--mode split"],
        ),
    ] {
        let m = usage(go(&dir, &r, &args).0);
        for w in want {
            assert!(m.contains(w), "{w}: {m}");
        }
    }
    let m = usage(go(&dir, &r, &split(host("a.test"), None)).0);
    assert!(!m.contains("--admin-host"), "{m}");
    let m = usage(go(&dir, &r, &split(host("a.test"), host("a.test"))).0);
    assert!(m.starts_with("--pages-host: "), "{m}");
    assert_eq!(files(&dir), before);
    assert!(r.events().is_empty());
}

#[test]
fn a_clash_does_not_name_a_flag_that_was_not_given() {
    let (_t, dir) = blog(DeployMode::Split, Proxy::Caddy);
    for (taken, other) in [
        ("admin.test", "the admin"),
        ("pages.test", "the HTML pages"),
    ] {
        let args = Args {
            public_host: Some(taken.into()),
            ..Args::default()
        };
        let m = usage(go(&dir, &rig(&dir), &args).0);
        assert!(!m.contains("--"), "{m}");
        for want in ["the blog", other, taken] {
            assert!(m.contains(want), "{want}: {m}");
        }
    }
}

#[test]
fn the_questions_suggest_names() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let r = rig(&dir);
    for host in ["www.blog.test", "admin.blog.test", "pages.blog.test"] {
        points_here(&r, host);
        r.fake
            .on_http(&format!("https://{host}/healthz"), http(200, ""));
    }
    // A name that is taken is asked for again.
    let answers = ["Three", "www.blog.test", "www.blog.test", "", ""];
    let asked = at_terminal(&dir, &r, &Args::default(), &answers, &[true]);
    asked.res.unwrap();
    let defaults: Vec<Option<&str>> = asked.script.asked.iter().map(|a| a.1.as_deref()).collect();
    assert_eq!(
        defaults,
        [
            Some("blog.test"),
            Some("admin.blog.test"),
            Some("admin.blog.test"),
            Some("pages.blog.test"),
        ]
    );
    let env = env_of(&dir);
    assert_eq!(env.get("PAGES_HOST").as_deref(), Some("pages.blog.test"));
    assert_eq!(suggested("admin", "blog.test"), "admin.blog.test");
    for (public, want) in [
        ("blog.example.com", "admin.example.com"),
        ("tenban.com.vn", "admin.tenban.com.vn"),
        ("example.co.vn", "admin.example.co.vn"),
        ("tenban.id.vn", "admin.tenban.id.vn"),
        ("blog.tenban.com.vn", "admin.tenban.com.vn"),
        ("blog.example.vn", "admin.example.vn"),
        ("blog.com.example", "admin.com.example"),
    ] {
        assert_eq!(suggested("admin", public), want);
    }
}

#[test]
fn a_file_that_changes_meanwhile_stops_the_change() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let r = rig(&dir);
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let mut ctx = Ctx {
        dir: dir.clone(),
        r: &r,
        ui: &mut ui,
        dry_run: false,
    };
    let env = dir.join(".env");
    let res = flow(&mut ctx, &rename(), None, &mut |_, _| {
        append(&env, "NEW=1\n");
        Ok(true)
    });
    let m = failed(res);
    assert!(
        m.contains(".env") && m.contains("Nothing was changed"),
        "{m}"
    );
    assert!(started(&r).is_empty());
    assert_eq!(env_of(&dir).get("NEW").as_deref(), Some("1"));
    assert!(!dir.join(".change-host").exists());
}

#[test]
fn without_docker_nothing_is_written() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    let before = files(&dir);
    let r = rig(&dir);
    r.on(" ps ", out(1, "", "cannot connect to the Docker daemon"));
    let (res, _) = go(&dir, &r, &rename());
    let m = failed(res);
    assert!(
        m.contains("Docker daemon") && m.contains("Nothing was changed"),
        "{m}"
    );
    assert_eq!(files(&dir), before);
}

#[test]
fn the_portfolios_name_is_not_redirected() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    append(&dir.join(".env"), "PORTFOLIO_HOST=me.test\n");
    let mut file = CtlFile::load(&dir).unwrap().unwrap();
    file.old_addresses = vec![old("me.test", OldRole::Blog)];
    file.save(&dir).unwrap();
    go(&dir, &rig(&dir), &rename()).0.unwrap();
    let caddyfile = text(&dir, "Caddyfile.single");
    assert!(caddyfile.contains("\nblog.test {") && !caddyfile.contains("me.test"));
}

#[test]
fn other_commands_wait_for_an_unfinished_change() {
    let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
    interrupted(&dir);
    let before = files(&dir);
    let r = rig(&dir);
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let mut ctx = Ctx {
        dir: dir.clone(),
        r: &r,
        ui: &mut ui,
        dry_run: false,
    };
    let publish = config::PublishArgs {
        addresses: vec!["10.0.0.5:3000".into()],
        none: false,
        proxy: vec![],
        allow_public: false,
    };
    let results = [
        update::run(&mut ctx, false, None, None, None).map(drop),
        rollback::run(&mut ctx),
        restore::run(&mut ctx, Some("x".into()), None, None),
        config::portfolio(&mut ctx, Some("me.test"), false),
        config::publish(&mut ctx, &publish),
        // It would be lost when the old files come back.
        config::language(&mut ctx, Some(Lang::Vi)),
    ];
    for res in results {
        assert!(usage(res).contains("fpostctl change-host"));
    }
    assert!(r.events().is_empty(), "{:?}", r.events());
    assert_eq!(files(&dir), before);
}

#[test]
fn change_host_speaks_vietnamese() {
    set(Lang::Vi);
    let (_t, dir) = blog(DeployMode::Split, Proxy::Caddy);
    let (res, cap) = go(&dir, &rig(&dir), &to_single());
    res.unwrap();
    let out = cap.out();
    for want in ["đăng nhập lại", "Giữ bản ghi DNS", "Trang admin"] {
        assert!(out.contains(want), "{want}: {out}");
    }
    assert!(out.contains("Đổi tên miền"), "{out}");
    let (res, _) = go(&dir, &rig(&dir), &Args::default());
    assert!(usage(res).contains("--public-host"));
    let args = Args {
        skip_dns_check: true,
        ..rename()
    };
    let r = rig(&dir);
    r.fake.on_resolve("new.test", vec![]);
    let (res, cap) = go(&dir, &r, &args);
    res.unwrap();
    let out = cap.out();
    let want = "chưa kiểm tra được new.test có mở được hay không";
    assert!(out.contains(want), "{out}");
    assert!(!out.contains("địa chỉ"), "{out}");
    set(Lang::En);
}

#[test]
fn json_is_the_same_in_both_languages() {
    let json = |args: &Args, unfinished: bool, dry_run: bool| {
        same_json(|| {
            let (_t, dir) = blog(DeployMode::Single, Proxy::Caddy);
            if unfinished {
                crate::i18n::in_english(|| interrupted(&dir));
            }
            let (res, cap) = go_with(&dir, &rig(&dir), args, Mode::Json, dry_run);
            res.unwrap();
            cap.out()
        })
    };
    assert!(json(&to_split(), false, false).contains("\"changed\":true"));
    assert!(json(&to_split(), false, true).contains("\"dry_run\":true"));
    assert!(json(&to_split(), true, true).contains("\"unfinished\":true"));
    let same = Args {
        public_host: Some("blog.test".into()),
        ..Args::default()
    };
    assert!(json(&same, false, false).contains("\"changed\":false"));
}

#[test]
fn the_work_for_an_own_proxy_is_in_vietnamese() {
    set(Lang::Vi);
    let (_t, dir) = blog(DeployMode::Single, Proxy::None);
    let (res, cap) = go(&dir, &rig(&dir), &rename());
    res.unwrap();
    let out = cap.out();
    assert!(out.contains("Proxy của bạn phải:"), "{out}");
    assert!(!out.contains("Your proxy must"), "{out}");
}
