use super::*;
use crate::address::{Addresses, OldAddress, OldRole, with_redirects};
use crate::commands::testutil::{Rig, deployment};
use crate::envfile::EnvFile;
use crate::runner::{HttpResp, Out};
use crate::state::CtlFile;
use crate::ui::Mode;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const SECRET: &str = "0123456789abcdef0123456789abcdef-mine";
const HEALTHY: &str =
    "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n";
const UNHEALTHY: &str =
    "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"unhealthy\"}\n";
/// 40 GiB free.
const DF: &str =
    "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/x 100 1 41943040 1% /s\n";
const RELEASES: &str = "[\
    {\"tag_name\":\"v0.4.3\",\"draft\":false,\"body\":\"Fixes the feed.\",\"published_at\":\"2026-12-10T00:00:00Z\"},\
    {\"tag_name\":\"v0.4.2\",\"draft\":false,\"body\":\"\",\"published_at\":\"2026-12-01T00:00:00Z\"},\
    {\"tag_name\":\"v0.4.1\",\"draft\":false,\"body\":\"Notes of 0.4.1\",\"published_at\":\"2026-11-01T00:00:00Z\"}]";
const GH: &str = "https://api.github.com/repos/featherpost/featherpost";
const RAW: &str = "https://raw.githubusercontent.com/featherpost/featherpost";
const EXAMPLE: &str = "DEPLOY_MODE=split\nPUBLIC_HOST=blog.example.com\n\
    ADMIN_HOST=admin.example.com\nPAGES_HOST=pages.example.com\nSESSION_SECRET=\n\
    ACME_EMAIL=you@example.com\nDATA_PATH=/srv/featherpost/data\nFEATHERPOST_VERSION=0.4\n\
    # Async worker threads.\nWORKER_THREADS=2\n";
const SNAP: &str = "20261214-114500-update";
const HOSTS: [&str; 3] = ["blog.example", "admin.example", "pages.example"];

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

fn resp(status: u16, body: &str) -> std::result::Result<HttpResp, String> {
    Ok(HttpResp {
        status,
        body: body.into(),
        millis: 14,
    })
}

fn old_env(dir: &Path) -> String {
    format!(
        "DEPLOY_MODE=split\nPUBLIC_HOST=blog.example\nADMIN_HOST=admin.example\n\
         PAGES_HOST=pages.example\nSESSION_SECRET={SECRET}\nACME_EMAIL=me@blog.example\n\
         DATA_PATH={}/data\nFEATHERPOST_VERSION=0.4.2\nCUSTOM_THING=kept\n",
        dir.display()
    )
}

struct Setup {
    _t: tempfile::TempDir,
    dir: PathBuf,
    rig: Rig,
}

/// A healthy deployment on 0.4.2 with releases 0.4.1 to 0.4.3 on GitHub. `health` are the
/// answers of `ps` for the app, in order.
fn setup(health: &[&str]) -> Setup {
    setup_with(health, |_| {})
}

/// [`setup`], with `first` scripting answers before the default ones.
fn setup_with(health: &[&str], first: impl Fn(&Rig)) -> Setup {
    let (t, dir) = deployment(5);
    std::fs::write(dir.join(".env"), old_env(&dir)).unwrap();
    std::fs::write(dir.join("docker-compose.yml"), "old compose\n").unwrap();
    std::fs::write(
        dir.join("Caddyfile.split"),
        "old caddy\nimport /etc/caddy/custom/*.caddy\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("caddy.d")).unwrap();
    std::fs::write(dir.join("caddy.d/custom.caddy"), "# mine\n").unwrap();
    let rig = Rig::new(&dir);
    first(&rig);
    let f = &rig.fake;
    f.on_http(&format!("{GH}/releases"), resp(200, RELEASES));
    let old = "[{\"type\":\"file\",\"name\":\"0001_init.sql\"}]";
    let new = "[{\"type\":\"file\",\"name\":\"0001_init.sql\"},{\"type\":\"file\",\"name\":\"0002_feeds.sql\"}]";
    for (tag, list) in [("v0.4.1", old), ("v0.4.2", old), ("v0.4.3", new)] {
        f.on_http(
            &format!("{GH}/contents/migrations?ref={tag}"),
            resp(200, list),
        );
    }
    for tag in ["v0.4.1", "v0.4.3"] {
        f.on_http(
            &format!("{RAW}/{tag}/deploy/.env.example"),
            resp(200, EXAMPLE),
        );
        f.on_http(
            &format!("{RAW}/{tag}/deploy/docker-compose.yml"),
            resp(200, &format!("new compose {tag}\n")),
        );
        f.on_http(
            &format!("{RAW}/{tag}/deploy/Caddyfile.split"),
            resp(
                200,
                &format!("new caddy {tag}\nimport /etc/caddy/custom/*.caddy\n"),
            ),
        );
    }
    for h in HOSTS {
        f.on_http(&format!("https://{h}/healthz"), resp(200, ""));
    }
    rig.on("du -sk", ok("5120\n"));
    rig.on("df -Pk", ok(DF));
    for h in health {
        rig.on(" ps --all --format json featherpost", ok(h));
    }
    rig.on(
        " logs --no-color --tail 30 featherpost",
        ok("log line 1\nlog line 2: migration failed\n"),
    );
    f.on("docker", ok(""));
    Setup { _t: t, dir, rig }
}

fn args(check: bool, to: Option<&str>, image: Option<&str>) -> Args {
    Args {
        check,
        to: to.map(str::to_string),
        channel: None,
        image: image.map(str::to_string),
    }
}

fn go(
    s: &Setup,
    ui: &mut Ui,
    dry_run: bool,
    a: &Args,
    confirm: &mut Confirm,
) -> Result<UpdateOutcome> {
    let mut ctx = Ctx {
        dir: s.dir.clone(),
        r: &s.rig,
        ui,
        dry_run,
    };
    run_with(&mut ctx, a, confirm)
}

fn yes(_: &mut Ui, _: &str) -> Result<bool> {
    Ok(true)
}

fn never(_: &mut Ui, q: &str) -> Result<bool> {
    panic!("asked `{q}`")
}

fn state(dir: &Path) -> crate::state::RunState {
    CtlFile::load(dir).unwrap().unwrap().state.unwrap()
}

fn docker_calls(s: &Setup) -> Vec<String> {
    s.rig
        .events()
        .into_iter()
        .filter(|e| e.starts_with("docker") || e == "write")
        .collect()
}

/// Whether `want` appears in `labels` in this order (other labels may come between).
fn in_order(labels: &[&str], want: &[&str]) -> bool {
    let mut it = labels.iter();
    want.iter().all(|w| it.any(|l| l == w))
}

#[test]
fn check_exits_with_available_when_newer() {
    let s = setup(&[HEALTHY]);
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let got = go(&s, &mut ui, false, &args(true, None, None), &mut never).unwrap();
    assert_eq!(got, UpdateOutcome::Available("0.4.3".into()));
    assert!(docker_calls(&s).is_empty(), "{:?}", s.rig.events());

    // GitHub down: a failure with the reason, not "up to date".
    let (t, dir) = deployment(5);
    let rig = Rig::new(&dir);
    rig.fake
        .on_http(&format!("{GH}/releases"), Err("connection refused".into()));
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let mut ctx = Ctx {
        dir: dir.clone(),
        r: &rig,
        ui: &mut ui,
        dry_run: false,
    };
    let err = run_with(&mut ctx, &args(true, None, None), &mut never).unwrap_err();
    assert!(matches!(err, CtlError::Failed(_)), "{err}");
    assert!(err.to_string().contains("GitHub"), "{err}");
    assert!(err.to_string().contains("connection refused"), "{err}");
    drop(t);
}

#[test]
fn same_version_is_up_to_date_and_runs_nothing() {
    let s = setup(&[HEALTHY]);
    let (mut ui, cap) = Ui::capture(Mode::Plain, true);
    let got = go(
        &s,
        &mut ui,
        false,
        &args(false, Some("0.4.2"), None),
        &mut never,
    )
    .unwrap();
    assert_eq!(got, UpdateOutcome::UpToDate);
    assert!(docker_calls(&s).is_empty(), "{:?}", s.rig.events());
    assert!(cap.out().contains("0.4.2"), "{}", cap.out());

    // The newest release is the one running.
    let s = setup(&[HEALTHY]);
    let mut file = CtlFile::load(&s.dir).unwrap().unwrap();
    file.state.as_mut().unwrap().version = "0.4.3".into();
    file.save(&s.dir).unwrap();
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let got = go(&s, &mut ui, false, &args(false, None, None), &mut never).unwrap();
    assert_eq!(got, UpdateOutcome::UpToDate);
    assert!(docker_calls(&s).is_empty(), "{:?}", s.rig.events());
    assert_eq!(state(&s.dir).version, "0.4.3");
}

#[test]
fn update_happy_path_order() {
    let s = setup(&[HEALTHY]);
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let got = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap();
    assert_eq!(got, UpdateOutcome::Updated("0.4.3".into()));
    let labels = s.rig.labels();
    let from = labels.iter().position(|l| *l == "pull").unwrap();
    // Pull first, then the snapshot: the blog takes no writes the snapshot misses while the
    // image downloads.
    assert_eq!(
        labels[from..],
        [
            "pull",
            "tar files",
            "stop",
            "tar db",
            "start",
            "write",
            "up",
            "health",
            "host"
        ],
        "{labels:?}"
    );
    // The pre-flight ran before the pull.
    let events = s.rig.events();
    let pos = |p: &str| events.iter().position(|e| e.contains(p)).unwrap();
    assert!(pos("df -Pk") < pos("docker pull"), "{events:?}");
    assert!(
        events.contains(&"docker pull ghcr.io/featherpost/featherpost:0.4.3".to_string()),
        "{events:?}"
    );

    let st = state(&s.dir);
    assert_eq!(st.version, "0.4.3");
    assert_eq!(st.previous_version.as_deref(), Some("0.4.2"));
    assert_eq!(st.last_update_snapshot.as_deref(), Some(SNAP));
    assert_eq!(st.pending_version, None);
    assert_eq!(st.image, None);
    assert!(
        s.dir
            .join("snapshots")
            .join(SNAP)
            .join("db.tar.gz")
            .is_file()
    );
    let read = |p: &str| std::fs::read_to_string(s.dir.join(p)).unwrap();
    assert_eq!(read("docker-compose.yml"), "new compose v0.4.3\n");
    assert!(read("Caddyfile.split").starts_with("new caddy v0.4.3\n"));
    assert_eq!(read("caddy.d/custom.caddy"), "# mine\n");
    assert!(cap.out().contains("0.4.3 is running"), "{}", cap.out());
}

/// The no-proxy Compose file of the server release fpostctl knows.
const NO_PROXY: &str = include_str!("../../../deploy/docker-compose.no-proxy.yml");

#[test]
fn update_without_caddy_keeps_the_published_addresses() {
    let s = setup(&[HEALTHY]);
    let mut file = CtlFile::load(&s.dir).unwrap().unwrap();
    file.proxy = crate::types::Proxy::None;
    file.publish = vec!["10.0.0.5:3000".into()];
    file.save(&s.dir).unwrap();
    s.rig.fake.on_http(
        &format!("{RAW}/v0.4.3/deploy/docker-compose.no-proxy.yml"),
        resp(200, NO_PROXY),
    );
    s.rig
        .fake
        .on_http("http://127.0.0.1:3000/healthz", resp(200, ""));
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let got = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap();
    assert_eq!(got, UpdateOutcome::Updated("0.4.3".into()));
    let compose = std::fs::read_to_string(s.dir.join("docker-compose.yml")).unwrap();
    assert!(compose.contains("- \"127.0.0.1:3000:3000\"\n"), "{compose}");
    assert!(
        compose.contains("- \"10.0.0.5:3000:3000\"  # fpostctl publish"),
        "{compose}"
    );
}

#[test]
fn update_keeps_the_docker_network() {
    let s = setup(&[HEALTHY]);
    let mut file = CtlFile::load(&s.dir).unwrap().unwrap();
    file.proxy = crate::types::Proxy::None;
    file.network = Some("proxy".into());
    file.save(&s.dir).unwrap();
    s.rig.fake.on_http(
        &format!("{RAW}/v0.4.3/deploy/docker-compose.no-proxy.yml"),
        resp(200, NO_PROXY),
    );
    s.rig
        .fake
        .on_http("http://127.0.0.1:3000/healthz", resp(200, ""));
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let got = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap();
    assert_eq!(got, UpdateOutcome::Updated("0.4.3".into()));
    let compose = std::fs::read_to_string(s.dir.join("docker-compose.yml")).unwrap();
    assert!(
        compose.ends_with("  fpostctl-shared:\n    name: proxy\n    external: true\n"),
        "{compose}"
    );
}

/// The new Caddyfile comes with the redirects of the old names, except one the portfolio has.
#[test]
fn update_keeps_the_redirects() {
    let caddyfile = crate::templates::embedded_caddyfile(crate::types::DeployMode::Split);
    let new_file = |rig: &Rig| {
        rig.fake.on_http(
            &format!("{RAW}/v0.4.3/deploy/Caddyfile.split"),
            resp(200, caddyfile),
        )
    };
    let s = setup_with(&[HEALTHY], new_file);
    let env = format!("{}PORTFOLIO_HOST=me.example\n", old_env(&s.dir));
    std::fs::write(s.dir.join(".env"), env).unwrap();
    let mut file = CtlFile::load(&s.dir).unwrap().unwrap();
    file.old_addresses = [
        ("blog.example", OldRole::Single),
        ("old.example", OldRole::Blog),
        ("me.example", OldRole::Blog),
    ]
    .map(|(host, role)| OldAddress {
        host: host.into(),
        role,
    })
    .to_vec();
    file.save(&s.dir).unwrap();
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let got = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap();
    assert_eq!(got, UpdateOutcome::Updated("0.4.3".into()));
    let text = std::fs::read_to_string(s.dir.join("Caddyfile.split")).unwrap();
    for want in [
        "\t\tredir https://pages.example{uri} 302 #",
        "\tredir /admin* https://admin.example{uri} 302 #",
        "\nold.example { #",
        "\tredir https://blog.example{uri} 302 #",
    ] {
        assert!(text.contains(want), "{want}\n{text}");
    }
    assert!(!text.contains("me.example"), "{text}");
    assert!(cap.out().contains("+old.example {"), "{}", cap.out());
    let after = CtlFile::load(&s.dir).unwrap().unwrap();
    assert_eq!(after.old_addresses, file.old_addresses);

    // Without old names the file is the release's, byte for byte.
    let s = setup_with(&[HEALTHY], new_file);
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap();
    let text = std::fs::read_to_string(s.dir.join("Caddyfile.split")).unwrap();
    assert_eq!(text, caddyfile);
}

#[test]
fn pull_happens_before_the_snapshot() {
    let s = setup(&[HEALTHY]);
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap();
    let labels = s.rig.labels();
    let pull = labels.iter().position(|l| *l == "pull").unwrap();
    let snap = labels.iter().position(|l| *l == "tar files").unwrap();
    let up = labels.iter().position(|l| *l == "up").unwrap();
    // Nothing is stopped before the download; after the snapshot starts the app again only
    // `up` replaces the container.
    assert!(pull < snap && snap < up, "{labels:?}");
    assert!(!labels[..pull].contains(&"stop"), "{labels:?}");
    assert_eq!(labels[up - 1], "write", "{labels:?}");

    // A failed pull changes nothing, takes no snapshot and rolls nothing back.
    let s = setup(&[HEALTHY]);
    s.rig.on("docker pull ", fail("manifest unknown"));
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    assert!(matches!(err, CtlError::Failed(_)), "{err}");
    let msg = err.to_string();
    assert!(msg.contains("manifest unknown"), "{msg}");
    assert!(msg.contains("nothing was changed"), "{msg}");
    assert!(msg.contains("0.4.2 is still running"), "{msg}");
    let labels = s.rig.labels();
    let pull = labels.iter().position(|l| *l == "pull").unwrap();
    assert_eq!(labels[pull..], ["pull"], "{labels:?}");
    assert!(!labels.contains(&"tar files"), "{labels:?}");
    assert!(crate::snapshot::list(&s.dir).unwrap().is_empty());
    assert_eq!(state(&s.dir).version, "0.4.2");
    assert_eq!(
        std::fs::read_to_string(s.dir.join(".env")).unwrap(),
        old_env(&s.dir)
    );
}

/// The configuration is the old one again, byte for byte, and the state is the one before
/// the update: nothing ran on the new version.
fn assert_config_only_put_back(s: &Setup, msg: &str) {
    assert!(msg.contains("update to 0.4.3 failed"), "{msg}");
    assert!(
        msg.contains("Only the configuration was put back; the data was not touched"),
        "{msg}"
    );
    assert!(msg.contains("0.4.2 is running"), "{msg}");
    let labels = s.rig.labels();
    for l in ["recreate", "move aside", "unpack"] {
        assert!(!labels.contains(&l), "{labels:?}");
    }
    let read = |p: &str| std::fs::read_to_string(s.dir.join(p)).unwrap();
    assert_eq!(read(".env"), old_env(&s.dir));
    assert_eq!(read("docker-compose.yml"), "old compose\n");
    assert_eq!(
        read("Caddyfile.split"),
        "old caddy\nimport /etc/caddy/custom/*.caddy\n"
    );
    let st = state(&s.dir);
    assert_eq!(st.version, "0.4.2");
    assert_eq!(st.previous_version.as_deref(), Some("0.4.1"));
    assert_eq!(st.last_update_snapshot, None);
    assert_eq!(st.pending_version, None);
}

#[test]
fn failed_up_puts_back_only_the_configuration() {
    let s = setup(&[HEALTHY]);
    s.rig.on(" up -d", fail("port is already allocated"));
    s.rig.on(" up -d", ok(""));
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("port is already allocated"), "{msg}");
    assert_config_only_put_back(&s, &msg);
    // The old .env is written back, applied again and the old version waited for.
    let labels = s.rig.labels();
    let up = labels.iter().position(|l| *l == "up").unwrap();
    assert_eq!(labels[up..], ["up", "write", "up", "health"], "{labels:?}");
    assert_eq!(
        s.rig
            .events()
            .iter()
            .filter(|e| e.ends_with(" up -d"))
            .count(),
        2
    );
}

#[test]
fn failed_write_puts_back_only_the_configuration() {
    let s = setup(&[HEALTHY]);
    // caddy.d is a file: the template for caddy.d/custom.caddy cannot be written.
    std::fs::remove_dir_all(s.dir.join("caddy.d")).unwrap();
    std::fs::write(s.dir.join("caddy.d"), "not a folder").unwrap();
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    assert_config_only_put_back(&s, &err.to_string());
    assert!(!s.rig.labels().contains(&"up"), "{:?}", s.rig.labels());
}

#[test]
fn failed_up_whose_revert_fails_keeps_the_rollback_pointer() {
    let s = setup(&[UNHEALTHY]);
    s.rig.on(" up -d", fail("port is already allocated"));
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("update to 0.4.3 failed"), "{msg}");
    assert!(msg.contains("fpostctl rollback"), "{msg}");
    assert!(msg.contains(SNAP), "{msg}");
    let labels = s.rig.labels();
    assert!(!labels.contains(&"move aside"), "{labels:?}");
    let st = state(&s.dir);
    assert_eq!(st.version, "0.4.2");
    assert_eq!(st.previous_version.as_deref(), Some("0.4.2"));
    assert_eq!(st.last_update_snapshot.as_deref(), Some(SNAP));
    assert_eq!(st.pending_version.as_deref(), Some("0.4.3"));
}

#[test]
fn unhealthy_triggers_automatic_rollback() {
    let s = setup(&[UNHEALTHY, HEALTHY]);
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let mut asked = 0;
    let mut once = |_: &mut Ui, _: &str| {
        asked += 1;
        Ok(true)
    };
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut once).unwrap_err();
    assert_eq!(asked, 1, "the automatic rollback must not ask");
    assert!(matches!(err, CtlError::Failed(_)), "{err}");
    let msg = err.to_string();
    assert!(msg.contains("update to 0.4.3 failed"), "{msg}");
    assert!(msg.contains("rolled back"), "{msg}");
    assert!(msg.contains("0.4.2 is running again"), "{msg}");
    assert!(msg.contains(SNAP), "{msg}");
    let out = cap.out();
    assert!(out.contains("log line 2: migration failed"), "{out}");
    assert!(out.contains("update to 0.4.3 failed"), "{out}");
    assert!(
        out.contains("without asking: it was taken seconds ago"),
        "{out}"
    );

    let labels = s.rig.labels();
    assert!(
        in_order(
            &labels,
            &[
                "up",
                "health",
                "logs",
                "recreate",
                "stop",
                "move aside",
                "unpack",
                "start",
                "health",
                "up"
            ]
        ),
        "{labels:?}"
    );
    // The old configuration is back byte for byte; the state names the old version.
    assert_eq!(
        std::fs::read_to_string(s.dir.join(".env")).unwrap(),
        old_env(&s.dir)
    );
    assert_eq!(
        std::fs::read_to_string(s.dir.join("docker-compose.yml")).unwrap(),
        "old compose\n"
    );
    let st = state(&s.dir);
    assert_eq!(st.version, "0.4.2");
    assert_eq!(st.previous_version, None);
    assert_eq!(st.pending_version, None);
}

#[test]
fn failing_host_check_rolls_back() {
    let s = setup(&[HEALTHY]);
    // Healthy in the pre-flight, then 502 for ever.
    s.rig
        .fake
        .on_http("https://blog.example/healthz", resp(502, ""));
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("update to 0.4.3 failed"), "{msg}");
    assert!(msg.contains("blog.example"), "{msg}");
    assert!(msg.contains("rolled back"), "{msg}");
    // The rollback's own host check fails too: it does not claim the blog is back.
    assert!(
        msg.contains("the app is healthy again, but blog.example does not answer"),
        "{msg}"
    );
    assert!(!msg.contains("is running again"), "{msg}");
    assert!(cap.out().contains("log line 2"), "{}", cap.out());
    assert_eq!(state(&s.dir).version, "0.4.2");
}

#[test]
fn failed_rollback_reports_manual_steps() {
    let s = setup(&[UNHEALTHY]);
    s.rig.on("tar -xzpf", fail("no space left on device"));
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    assert!(matches!(err, CtlError::Failed(_)), "{err}");
    let msg = err.to_string();
    assert!(msg.contains("update to 0.4.3 failed"), "{msg}");
    assert!(msg.contains("rollback failed"), "{msg}");
    assert!(msg.contains("the blog may be down"), "{msg}");
    assert!(msg.contains(&format!("snapshots/{SNAP}")), "{msg}");
    assert!(msg.contains("fpostctl rollback"), "{msg}");
    assert!(msg.contains("no space left on device"), "{msg}");
    assert!(cap.out().contains("log line 2"), "{}", cap.out());
    // The state still allows a manual rollback to the same snapshot and does not claim the
    // new version runs.
    let st = state(&s.dir);
    assert_eq!(st.previous_version.as_deref(), Some("0.4.2"));
    assert_eq!(st.version, "0.4.2");
    assert_eq!(st.pending_version.as_deref(), Some("0.4.3"));
    assert_eq!(st.last_update_snapshot.as_deref(), Some(SNAP));
}

#[test]
fn recreate_failure_in_automatic_rollback_reports_manual_steps() {
    let s = setup(&[UNHEALTHY]);
    s.rig
        .on(" up --no-start featherpost", fail("pull access denied"));
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("update to 0.4.3 failed"), "{msg}");
    assert!(msg.contains("rollback failed"), "{msg}");
    assert!(msg.contains("the blog may be down"), "{msg}");
    assert!(msg.contains("recreating the app container"), "{msg}");
    assert!(msg.contains("pull access denied"), "{msg}");
    assert!(msg.contains(&format!("snapshots/{SNAP}")), "{msg}");
    assert!(msg.contains("fpostctl rollback"), "{msg}");
    let labels = s.rig.labels();
    assert!(!labels.contains(&"move aside"), "{labels:?}");
    let st = state(&s.dir);
    assert_eq!(st.version, "0.4.2");
    assert_eq!(st.pending_version.as_deref(), Some("0.4.3"));
}

const FIRST: &str = "20261214-090000-update";

/// An update to 0.4.3 died after recording its intent: the snapshot `FIRST` of 0.4.2 exists,
/// with the configuration of 0.4.2.
fn interrupted(health: &[&str]) -> Setup {
    let s = setup(health);
    let mut file = CtlFile::load(&s.dir).unwrap().unwrap();
    let st = file.state.as_mut().unwrap();
    st.previous_version = Some("0.4.2".into());
    st.last_update_snapshot = Some(FIRST.into());
    st.pending_version = Some("0.4.3".into());
    file.save(&s.dir).unwrap();
    let p = s.dir.join("snapshots").join(FIRST);
    std::fs::create_dir_all(p.join("config")).unwrap();
    std::fs::write(p.join("files.tar.gz"), "x").unwrap();
    std::fs::write(p.join("db.tar.gz"), "x").unwrap();
    std::fs::write(p.join("config/.env"), old_env(&s.dir)).unwrap();
    std::fs::write(p.join("config/docker-compose.yml"), "old compose\n").unwrap();
    s
}

#[test]
fn interrupted_update_refuses_every_other_update() {
    let want = format!(
        "an update to 0.4.3 did not finish: run `fpostctl rollback` to put back snapshot \
         {FIRST}, or `fpostctl update --to 0.4.3` to finish it"
    );
    let cases = [
        (args(false, None, None), false),
        (args(false, Some("0.4.1"), None), false),
        (
            args(false, None, Some("registry.example/me/fp:edge")),
            false,
        ),
        (args(false, None, None), true),
    ];
    for (a, dry_run) in cases {
        let s = interrupted(&[HEALTHY]);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = go(&s, &mut ui, dry_run, &a, &mut never).unwrap_err();
        assert!(matches!(err, CtlError::Usage(_)), "{err}");
        assert_eq!(err.to_string(), want);
        // Refused before GitHub or Docker is asked anything.
        assert!(s.rig.events().is_empty(), "{:?}", s.rig.events());
        let st = state(&s.dir);
        assert_eq!(st.last_update_snapshot.as_deref(), Some(FIRST));
        assert_eq!(st.pending_version.as_deref(), Some("0.4.3"));
    }
    // `--check` only looks: still allowed.
    let s = interrupted(&[HEALTHY]);
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let got = go(&s, &mut ui, false, &args(true, None, None), &mut never).unwrap();
    assert_eq!(got, UpdateOutcome::Available("0.4.3".into()));
}

#[test]
fn update_to_the_pending_version_finishes_it_without_a_new_snapshot() {
    let s = interrupted(&[HEALTHY]);
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let mut question = String::new();
    let got = go(
        &s,
        &mut ui,
        false,
        &args(false, Some("0.4.3"), None),
        &mut |_, q| {
            question = q.to_string();
            Ok(true)
        },
    )
    .unwrap();
    assert_eq!(got, UpdateOutcome::Updated("0.4.3".into()));
    assert_eq!(
        question,
        format!(
            "Finish the update to 0.4.3 now? If it fails, nothing is put back automatically; \
             `fpostctl rollback` would put back snapshot {FIRST} from 2026-12-14 09:00:00 UTC."
        )
    );
    let labels = s.rig.labels();
    assert!(
        !labels.contains(&"tar files"),
        "no new snapshot: {labels:?}"
    );
    assert!(
        in_order(&labels, &["pull", "write", "up", "health", "host"]),
        "{labels:?}"
    );
    let st = state(&s.dir);
    assert_eq!(st.version, "0.4.3");
    assert_eq!(st.previous_version.as_deref(), Some("0.4.2"));
    assert_eq!(st.last_update_snapshot.as_deref(), Some(FIRST));
    assert_eq!(st.pending_version, None);
    assert_eq!(crate::snapshot::list(&s.dir).unwrap().len(), 1);

    // A dry run of the same says so and runs nothing.
    let s = interrupted(&[HEALTHY]);
    let (mut ui, cap) = Ui::capture(Mode::Plain, true);
    go(
        &s,
        &mut ui,
        true,
        &args(false, Some("0.4.3"), None),
        &mut never,
    )
    .unwrap();
    assert!(docker_calls(&s).is_empty(), "{:?}", s.rig.events());
    let out = cap.out();
    assert!(
        out.contains(&format!("no new snapshot: {FIRST} is kept")),
        "{out}"
    );
    assert!(!out.contains("pre-flight"), "{out}");
}

#[test]
fn finishing_an_update_that_fails_after_up_puts_nothing_back() {
    let s = interrupted(&[UNHEALTHY, HEALTHY]);
    let before = std::fs::read_to_string(s.dir.join("fpostctl.toml")).unwrap();
    let (mut ui, cap) = Ui::capture(Mode::Plain, true);
    let err = go(
        &s,
        &mut ui,
        false,
        &args(false, Some("0.4.3"), None),
        &mut yes,
    )
    .unwrap_err();
    assert!(matches!(err, CtlError::Failed(_)), "{err}");
    let msg = err.to_string();
    assert!(
        msg.contains("The update to 0.4.3 did not finish and the new version is not healthy"),
        "{msg}"
    );
    assert!(msg.contains("Nothing was put back."), "{msg}");
    assert!(
        msg.contains(&format!(
            "To go back to 0.4.2, run `fpostctl rollback`: it puts back snapshot {FIRST} from \
             2026-12-14 09:00:00 UTC; everything written since then is lost."
        )),
        "{msg}"
    );
    let out = cap.out();
    assert!(out.contains("log line 2: migration failed"), "{out}");
    assert!(!out.contains("without asking"), "{out}");
    assert!(!out.contains("Rolling back"), "{out}");
    // No data is touched: no snapshot, no move aside, no unpack.
    let labels = s.rig.labels();
    assert!(in_order(&labels, &["up", "health"]), "{labels:?}");
    for l in ["tar files", "recreate", "stop", "move aside", "unpack"] {
        assert!(!labels.contains(&l), "{labels:?}");
    }
    assert!(
        !s.rig.events().iter().any(|e| e.contains("tar -xzpf")),
        "{:?}",
        s.rig.events()
    );
    // The state still points `rollback` at the first snapshot.
    assert_eq!(
        std::fs::read_to_string(s.dir.join("fpostctl.toml")).unwrap(),
        before
    );
    let st = state(&s.dir);
    assert_eq!(st.version, "0.4.2");
    assert_eq!(st.previous_version.as_deref(), Some("0.4.2"));
    assert_eq!(st.last_update_snapshot.as_deref(), Some(FIRST));
    assert_eq!(st.pending_version.as_deref(), Some("0.4.3"));
}

#[test]
fn finishing_an_update_that_fails_before_up_changes_no_state() {
    let s = interrupted(&[HEALTHY]);
    std::fs::remove_dir_all(s.dir.join("caddy.d")).unwrap();
    std::fs::write(s.dir.join("caddy.d"), "not a folder").unwrap();
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let err = go(
        &s,
        &mut ui,
        false,
        &args(false, Some("0.4.3"), None),
        &mut yes,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("update to 0.4.3 did not finish"), "{msg}");
    assert!(msg.contains("`fpostctl update --to 0.4.3`"), "{msg}");
    assert!(msg.contains(&format!("snapshot {FIRST}")), "{msg}");
    let labels = s.rig.labels();
    for l in ["up", "recreate", "move aside"] {
        assert!(!labels.contains(&l), "{labels:?}");
    }
    let st = state(&s.dir);
    assert_eq!(st.version, "0.4.2");
    assert_eq!(st.last_update_snapshot.as_deref(), Some(FIRST));
    assert_eq!(st.pending_version.as_deref(), Some("0.4.3"));
}

#[test]
fn env_merge_shown_and_values_kept() {
    let s = setup(&[HEALTHY]);
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let mut shown = String::new();
    let mut look = |_: &mut Ui, _: &str| {
        shown = cap.out();
        Ok(true)
    };
    go(&s, &mut ui, false, &args(false, None, None), &mut look).unwrap();
    // Everything is shown before the question.
    for want in [
        "0.4.2 → 0.4.3",
        "Fixes the feed.",
        "New migrations: 0002_feeds.sql",
        "WORKER_THREADS",
        "CUSTOM_THING",
        "-FEATHERPOST_VERSION=0.4.2",
        "+FEATHERPOST_VERSION=0.4.3",
        "+WORKER_THREADS=2",
        "a/docker-compose.yml",
        "+new compose v0.4.3",
        "+new caddy v0.4.3",
    ] {
        assert!(shown.contains(want), "missing `{want}` in:\n{shown}");
    }
    let all = cap.out();
    assert!(!all.contains(SECRET), "{all}");

    let env_path = s.dir.join(".env");
    let env = std::fs::read_to_string(&env_path).unwrap();
    assert!(
        env.starts_with(&old_env(&s.dir).replace("0.4.2", "0.4.3")),
        "{env}"
    );
    assert!(env.contains(&format!("SESSION_SECRET={SECRET}\n")), "{env}");
    assert!(env.contains("CUSTOM_THING=kept\n"), "{env}");
    assert!(env.contains("\nWORKER_THREADS=2\n"), "{env}");
    assert_eq!(env.matches("FEATHERPOST_VERSION=").count(), 1, "{env}");
    let mode = std::fs::metadata(&env_path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn downgrade_needs_extra_confirm() {
    let s = setup(&[HEALTHY]);
    let (mut ui, cap) = Ui::capture(Mode::Plain, true);
    let mut questions: Vec<String> = Vec::new();
    let mut answers = vec![true, false].into_iter();
    let mut ask = |_: &mut Ui, q: &str| {
        questions.push(q.to_string());
        Ok(answers.next().unwrap())
    };
    let got = go(
        &s,
        &mut ui,
        false,
        &args(false, Some("0.4.1"), None),
        &mut ask,
    )
    .unwrap();
    assert_eq!(got, UpdateOutcome::Available("0.4.1".into()));
    assert_eq!(questions.len(), 2, "{questions:?}");
    assert!(questions[1].contains("0.4.1"), "{questions:?}");
    assert!(
        cap.out().contains("snapshot taken on 0.4.1"),
        "{}",
        cap.out()
    );
    assert!(cap.out().contains("Going back to 0.4.1"), "{}", cap.out());
    assert!(!cap.out().contains("Notes of 0.4.1"), "{}", cap.out());
    assert!(docker_calls(&s).is_empty(), "{:?}", s.rig.events());

    let s = setup(&[HEALTHY]);
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let mut asked = 0;
    let mut both = |_: &mut Ui, _: &str| {
        asked += 1;
        Ok(true)
    };
    let got = go(
        &s,
        &mut ui,
        false,
        &args(false, Some("0.4.1"), None),
        &mut both,
    )
    .unwrap();
    assert_eq!(got, UpdateOutcome::Updated("0.4.1".into()));
    assert_eq!(asked, 2);
    assert_eq!(state(&s.dir).version, "0.4.1");
}

#[test]
fn declined_update_runs_nothing() {
    let s = setup(&[HEALTHY]);
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let got = go(&s, &mut ui, false, &args(false, None, None), &mut |_, _| {
        Ok(false)
    })
    .unwrap();
    assert_eq!(got, UpdateOutcome::Available("0.4.3".into()));
    assert!(docker_calls(&s).is_empty(), "{:?}", s.rig.events());
}

#[test]
fn dry_run_changes_nothing() {
    let s = setup(&[HEALTHY]);
    let (mut ui, cap) = Ui::capture(Mode::Plain, true);
    go(&s, &mut ui, true, &args(false, None, None), &mut never).unwrap();
    assert!(docker_calls(&s).is_empty(), "{:?}", s.rig.events());
    assert!(!s.dir.join("snapshots").exists());
    assert_eq!(
        std::fs::read_to_string(s.dir.join(".env")).unwrap(),
        old_env(&s.dir)
    );
    let out = cap.out();
    for want in [
        "dry run",
        "New migrations: 0002_feeds.sql",
        "+FEATHERPOST_VERSION=0.4.3",
        "+new compose v0.4.3",
        "docker pull ghcr.io/featherpost/featherpost:0.4.3",
        "snapshot",
    ] {
        assert!(out.contains(want), "missing `{want}` in:\n{out}");
    }
    assert!(!out.contains(SECRET), "{out}");
}

#[test]
fn failed_preflight_runs_nothing() {
    let s = setup(&[HEALTHY]);
    s.rig.replace(
        "df -Pk",
        ok("Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/x 100 1 10 1% /s\n"),
    );
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    assert!(err.to_string().contains("free disk"), "{err}");
    assert!(!s.rig.labels().contains(&"tar files"));

    let s = setup_with(&[HEALTHY], |rig| {
        rig.fake
            .on_http("https://admin.example/healthz", resp(503, ""))
    });
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    assert!(err.to_string().contains("admin.example"), "{err}");
    assert!(!s.rig.labels().contains(&"tar files"));
    assert_eq!(state(&s.dir).version, "0.4.2");
}

/// Caddy is down because of the typo; the update would fail for it and be rolled back.
#[test]
fn a_line_caddy_cannot_read_stops_the_update() {
    use crate::commands::testutil::CADDY_TYPO;
    let restarting = "{\"Service\":\"caddy\",\"State\":\"restarting\",\"Health\":\"\"}\n";
    let s = setup_with(&[HEALTHY], |rig| {
        rig.on("caddy validate", fail(CADDY_TYPO));
        rig.on("--format json caddy", ok(restarting));
    });
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    let m = err.to_string();
    assert!(m.contains("custom.caddy:1: unrecognized directive"), "{m}");
    assert!(m.contains("nothing was changed"), "{m}");
    assert!(!s.rig.labels().contains(&"tar files"));
    assert_eq!(state(&s.dir).version, "0.4.2");
}

const IMAGE_COMPOSE: &str = "services:\n  featherpost:\n    image: ${FEATHERPOST_IMAGE:-ghcr.io/featherpost/featherpost}:${FEATHERPOST_VERSION}\n";

#[test]
fn image_is_refused_when_the_compose_file_ignores_it() {
    // Today's compose file of the setup has no FEATHERPOST_IMAGE.
    let s = setup(&[HEALTHY]);
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let err = go(
        &s,
        &mut ui,
        false,
        &args(false, None, Some("registry.example/me/fp:edge")),
        &mut never,
    )
    .unwrap_err();
    assert!(matches!(err, CtlError::Usage(_)), "{err}");
    let msg = err.to_string();
    assert!(msg.contains("FEATHERPOST_IMAGE"), "{msg}");
    assert!(msg.contains("predates custom images"), "{msg}");
    assert!(s.rig.events().is_empty(), "{:?}", s.rig.events());
}

const IGNORED: &str = "warning: this version's Caddyfile does not read caddy.d/; your custom rules are ignored until a later release";

#[test]
fn target_caddyfile_without_the_import_warns_about_caddy_d() {
    let old_caddy = |rig: &Rig| {
        rig.fake.on_http(
            &format!("{RAW}/v0.4.3/deploy/Caddyfile.split"),
            resp(200, "new caddy v0.4.3\n"),
        )
    };
    // caddy.d/ holds the owner's rules: warned before the question.
    let s = setup_with(&[HEALTHY], old_caddy);
    let (mut ui, cap) = Ui::capture(Mode::Plain, true);
    let mut shown = String::new();
    go(&s, &mut ui, false, &args(false, None, None), &mut |_, _| {
        shown = cap.out();
        Ok(false)
    })
    .unwrap();
    assert!(shown.contains(IGNORED), "{shown}");

    // No .caddy file in caddy.d/: nothing is ignored, no warning.
    let s = setup_with(&[HEALTHY], old_caddy);
    std::fs::remove_file(s.dir.join("caddy.d/custom.caddy")).unwrap();
    std::fs::write(s.dir.join("caddy.d/notes.txt"), "x").unwrap();
    let (mut ui, cap) = Ui::capture(Mode::Plain, true);
    go(&s, &mut ui, false, &args(false, None, None), &mut |_, _| {
        Ok(false)
    })
    .unwrap();
    assert!(!cap.out().contains(IGNORED), "{}", cap.out());

    // The target reads caddy.d/: no warning.
    let s = setup(&[HEALTHY]);
    let (mut ui, cap) = Ui::capture(Mode::Plain, true);
    go(&s, &mut ui, false, &args(false, None, None), &mut |_, _| {
        Ok(false)
    })
    .unwrap();
    assert!(!cap.out().contains(IGNORED), "{}", cap.out());
}

#[test]
fn an_image_that_cannot_be_pulled_is_used_when_it_is_on_this_machine() {
    let img = "fp-local/featherpost:mine";
    let s = setup(&[HEALTHY]);
    std::fs::write(s.dir.join("docker-compose.yml"), IMAGE_COMPOSE).unwrap();
    s.rig.on("docker pull ", fail("pull access denied"));
    s.rig.on("docker image inspect", ok("sha256:abc\n"));
    let (mut ui, cap) = Ui::capture(Mode::Plain, true);
    let got = go(&s, &mut ui, false, &args(false, None, Some(img)), &mut yes).unwrap();
    assert_eq!(got, UpdateOutcome::Updated(img.into()));
    assert!(
        cap.err()
            .contains("the image already on this machine is used")
            || cap
                .out()
                .contains("the image already on this machine is used"),
        "{}{}",
        cap.out(),
        cap.err()
    );

    // Not here either: nothing changes.
    let s = setup(&[HEALTHY]);
    std::fs::write(s.dir.join("docker-compose.yml"), IMAGE_COMPOSE).unwrap();
    s.rig.on("docker pull ", fail("pull access denied"));
    s.rig.on("docker image inspect", fail("No such image"));
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let err = go(&s, &mut ui, false, &args(false, None, Some(img)), &mut yes).unwrap_err();
    assert!(err.to_string().contains("nothing was changed"), "{err}");

    // The official image is never taken from the machine.
    let s = setup(&[HEALTHY]);
    s.rig.on("docker pull ", fail("manifest unknown"));
    s.rig.on("docker image inspect", ok("sha256:abc\n"));
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    assert!(go(&s, &mut ui, false, &args(false, None, None), &mut yes).is_err());
}

#[test]
fn image_sets_image_and_version_and_skips_templates() {
    let s = setup(&[HEALTHY]);
    std::fs::write(s.dir.join("docker-compose.yml"), IMAGE_COMPOSE).unwrap();
    let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
    let img = "registry.example:5000/me/fp:edge";
    let got = go(&s, &mut ui, false, &args(false, None, Some(img)), &mut yes).unwrap();
    assert_eq!(got, UpdateOutcome::Updated(img.into()));
    let env = std::fs::read_to_string(s.dir.join(".env")).unwrap();
    assert!(
        env.contains("FEATHERPOST_IMAGE=registry.example:5000/me/fp\n"),
        "{env}"
    );
    assert!(env.contains("FEATHERPOST_VERSION=edge\n"), "{env}");
    assert!(!env.contains("WORKER_THREADS"), "{env}");
    assert_eq!(
        std::fs::read_to_string(s.dir.join("docker-compose.yml")).unwrap(),
        IMAGE_COMPOSE
    );
    let events = s.rig.events();
    assert!(events.contains(&format!("docker pull {img}")), "{events:?}");
    assert!(!events.iter().any(|e| e.contains(RAW)), "{events:?}");
    let st = state(&s.dir);
    assert_eq!(st.version, img);
    assert_eq!(st.image.as_deref(), Some("registry.example:5000/me/fp"));

    for bad in ["noversion", "repo:", ":tag", "host:5000/repo"] {
        let s = setup(&[HEALTHY]);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = go(
            &s,
            &mut ui,
            false,
            &args(false, None, Some(bad)),
            &mut never,
        )
        .unwrap_err();
        assert!(matches!(err, CtlError::Usage(_)), "{bad}: {err}");
        assert!(s.rig.events().is_empty(), "{bad}");
    }
}

/// Both ways back, only the configuration and the whole snapshot, end with the addresses and
/// the redirects from before the update.
#[test]
fn a_failed_update_ends_with_the_address_it_had() {
    for up_fails in [true, false] {
        let s = setup(if up_fails {
            &[HEALTHY]
        } else {
            &[UNHEALTHY, HEALTHY]
        });
        if up_fails {
            s.rig.on(" up -d", fail("port is already allocated"));
            s.rig.on(" up -d", ok(""));
        }
        let mut file = CtlFile::load(&s.dir).unwrap().unwrap();
        file.old_addresses = vec![OldAddress {
            host: "was.example".into(),
            role: OldRole::Blog,
        }];
        file.save(&s.dir).unwrap();
        let now = Addresses::from_env(&EnvFile::parse(&old_env(&s.dir)), file.mode);
        let caddyfile = s.dir.join("Caddyfile.split");
        let clean = std::fs::read_to_string(&caddyfile).unwrap();
        let before = with_redirects(&clean, &now, &file.old_addresses).unwrap();
        std::fs::write(&caddyfile, &before).unwrap();
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
        assert_eq!(std::fs::read_to_string(&caddyfile).unwrap(), before);
        assert_eq!(
            std::fs::read_to_string(s.dir.join(".env")).unwrap(),
            old_env(&s.dir)
        );
        assert!(!cap.out().contains("current addresses"), "{}", cap.out());
        let unpacked = s.rig.labels().contains(&"unpack");
        assert_eq!(unpacked, !up_fails);
        let after = CtlFile::load(&s.dir).unwrap().unwrap();
        assert_eq!(after.old_addresses, file.old_addresses);
    }
}

/// The update has replaced the Caddyfile when it fails: the owner's own comes back as it was,
/// also when fpostctl cannot take its redirects out of it or add them.
#[test]
fn a_failed_update_brings_back_the_owners_caddyfile() {
    let shared = b"{$PUBLIC_HOST}, {$ADMIN_HOST} {\n\timport /etc/caddy/custom/*.caddy\n}\n";
    // A line of the owner inside a block that fpostctl wrote.
    let edited = b"a.test { # fpostctl redirects\n\tlog\n} # fpostctl redirects\n\
        import /etc/caddy/custom/*.caddy\n";
    let single = OldAddress {
        host: "blog.example".into(),
        role: OldRole::Single,
    };
    let cases: [(&[u8], Vec<OldAddress>); 3] = [
        (shared, vec![single.clone()]),
        (edited, vec![single]),
        (edited, Vec::new()),
    ];
    for (mine, old) in cases {
        for up_fails in [true, false] {
            let health: &[&str] = if up_fails {
                &[HEALTHY]
            } else {
                &[UNHEALTHY, HEALTHY]
            };
            let s = setup_with(health, |rig| {
                rig.fake.on_http(
                    &format!("{RAW}/v0.4.3/deploy/Caddyfile.split"),
                    resp(200, "{$PUBLIC_HOST} {\n}\n"),
                );
            });
            if up_fails {
                s.rig.on(" up -d", fail("port is already allocated"));
                s.rig.on(" up -d", ok(""));
            }
            let mut file = CtlFile::load(&s.dir).unwrap().unwrap();
            file.old_addresses = old.clone();
            file.save(&s.dir).unwrap();
            let caddyfile = s.dir.join("Caddyfile.split");
            std::fs::write(&caddyfile, mine).unwrap();
            let (mut ui, cap) = Ui::capture(Mode::Plain, false);
            go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
            assert_eq!(s.rig.labels().contains(&"unpack"), !up_fails);
            assert_eq!(std::fs::read(&caddyfile).unwrap(), mine, "{old:?}");
            let warned = cap.out().contains("put back without the redirects");
            assert_eq!(warned, !old.is_empty(), "{}", cap.out());
        }
    }
}

#[test]
fn update_speaks_vietnamese() {
    crate::i18n::set(crate::i18n::Lang::Vi);
    let s = setup(&[HEALTHY]);
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let mut question = String::new();
    go(&s, &mut ui, false, &args(false, None, None), &mut |_, q| {
        question = q.to_string();
        Ok(true)
    })
    .unwrap();
    assert_eq!(question, "Cập nhật lên 0.4.3 ngay bây giờ?");
    let out = cap.out();
    assert!(
        out.contains("Đã cập nhật xong: 0.4.3 đang chạy · /healthz 200 (14 ms)"),
        "{out}"
    );
    // The release notes are GitHub's own words.
    assert!(out.contains("\n  Fixes the feed.\n"), "{out}");
}

#[test]
fn a_failed_update_is_explained_in_vietnamese() {
    crate::i18n::set(crate::i18n::Lang::Vi);
    let s = setup(&[HEALTHY]);
    s.rig.on("docker pull ", fail("manifest unknown"));
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    assert_eq!(
        err.to_string(),
        "không tải được ghcr.io/featherpost/featherpost:0.4.3 (mã thoát 1: manifest unknown); \
         chưa có gì thay đổi: 0.4.2 vẫn đang chạy"
    );

    // The reason comes from another module: it is in the same language.
    let s = setup(&[UNHEALTHY, HEALTHY]);
    let (mut ui, cap) = Ui::capture(Mode::Plain, false);
    let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("(featherpost đang gặp lỗi)."), "{msg}");
    assert!(!msg.contains("failed"), "{msg}");
    // The app's own log lines stay as they are.
    assert!(cap.out().contains("log line 2: migration failed"));
}

/// The error of an update to 0.4.3 that fails, in Vietnamese; everything is answered with yes.
fn failure_in_vietnamese(s: &Setup, to: Option<&str>) -> (String, String) {
    crate::i18n::set(crate::i18n::Lang::Vi);
    let (mut ui, cap) = Ui::capture(Mode::Plain, true);
    let err = go(s, &mut ui, false, &args(false, to, None), &mut yes).unwrap_err();
    (err.to_string(), cap.out())
}

#[test]
fn an_automatic_rollback_says_in_vietnamese_what_runs_now() {
    let s = setup(&[UNHEALTHY, HEALTHY]);
    let (msg, out) = failure_in_vietnamese(&s, None);
    assert!(
        msg.starts_with("cập nhật lên 0.4.3 không thành công (featherpost đang gặp lỗi). "),
        "{msg}"
    );
    assert!(
        msg.ends_with(&format!(
            "Đã quay lại bản trước: 0.4.2 đã chạy trở lại với dữ liệu và cấu hình của bản sao lưu \
             {SNAP}."
        )),
        "{msg}"
    );
    assert!(
        out.contains(&format!(
            "Đang tự động quay lại bản 0.4.2 bằng bản sao lưu {SNAP} vừa tạo ít giây trước."
        )),
        "{out}"
    );
}

#[test]
fn a_rollback_with_a_silent_host_does_not_say_in_vietnamese_that_the_blog_is_back() {
    let s = setup(&[HEALTHY]);
    s.rig
        .fake
        .on_http("https://blog.example/healthz", resp(502, ""));
    let (msg, _) = failure_in_vietnamese(&s, None);
    assert_eq!(
        msg,
        format!(
            "cập nhật lên 0.4.3 không thành công (kiểm tra blog không đạt: blog.example không trả \
             lời: 502 (14 ms)). Đã quay lại dữ liệu và cấu hình của bản sao lưu {SNAP}: app đã \
             chạy tốt trở lại, nhưng blog.example không trả lời: 502 (14 ms)."
        )
    );
}

#[test]
fn a_failed_automatic_rollback_says_in_vietnamese_what_to_do() {
    let s = setup(&[UNHEALTHY]);
    s.rig.on("tar -xzpf", fail("no space left on device"));
    let (msg, _) = failure_in_vietnamese(&s, None);
    assert!(
        msg.contains(
            "và cũng không tự động quay lại bản trước được, nên blog có thể đang không vào được: \
             khôi phục không thành công khi giải nén bản sao lưu: lệnh giải nén bị lỗi (mã thoát \
             1): no space left on device\nKhông có gì bị xóa. Dữ liệu trước đó nằm trong "
        ),
        "{msg}"
    );
    assert!(
        msg.contains(". App đang dừng và chưa được bật lại.\nBản sao lưu"),
        "{msg}"
    );
    assert!(
        msg.ends_with(&format!(
            "\nBản sao lưu của 0.4.2 nằm trong {}. Hãy chạy `fpostctl rollback` để thử lại; xem \
             bản nào đang chạy bằng `fpostctl status`.",
            s.dir.join("snapshots").join(SNAP).display()
        )),
        "{msg}"
    );
}

#[test]
fn a_failed_snapshot_reads_well_in_the_vietnamese_of_update() {
    let s = setup(&[HEALTHY]);
    s.rig.on(" start featherpost", fail("boom"));
    let (msg, _) = failure_in_vietnamese(&s, None);
    assert_eq!(
        msg,
        "không tạo được bản sao lưu: đã chép xong cơ sở dữ liệu nhưng app không bật lại được: \
         lệnh docker compose start featherpost bị lỗi (mã thoát 1): boom; chưa cập nhật gì"
    );
}

#[test]
fn an_update_left_unfinished_says_in_vietnamese_what_would_be_lost() {
    let s = interrupted(&[UNHEALTHY]);
    let (msg, _) = failure_in_vietnamese(&s, Some("0.4.3"));
    assert!(
        msg.starts_with("Lần cập nhật lên 0.4.3 chưa xong và bản mới không chạy tốt: featherpost đang gặp lỗi. Chưa"),
        "{msg}"
    );
    assert!(
        msg.ends_with(&format!(
            "Chưa có gì được đưa lại như cũ. Muốn quay lại 0.4.2, hãy chạy `fpostctl rollback`: \
             lệnh này khôi phục bản sao lưu {FIRST} tạo lúc 2026-12-14 09:00:00 UTC; mọi thứ \
             thêm hoặc sửa từ lúc đó đến nay sẽ mất."
        )),
        "{msg}"
    );
}

#[test]
fn json_is_the_same_in_both_languages() {
    let json = |lang, dry_run, check| {
        crate::i18n::set(lang);
        let s = setup(&[HEALTHY]);
        let (mut ui, cap) = Ui::capture(Mode::Json, true);
        go(&s, &mut ui, dry_run, &args(check, None, None), &mut never).unwrap();
        assert_eq!(crate::i18n::lang(), lang);
        // The data folder is a new temporary one each time.
        let out = cap.out().replace(&s.dir.display().to_string(), "DIR");
        (out, cap.err())
    };
    use crate::i18n::Lang::{En, Vi};
    for (dry_run, check) in [(true, false), (false, true)] {
        assert_eq!(json(En, dry_run, check).0, json(Vi, dry_run, check).0);
    }
    let (out, shown) = json(Vi, true, false);
    assert!(
        out.contains("on failure: roll back to the snapshot"),
        "{out}"
    );
    assert!(shown.contains("nếu lỗi: quay lại bản trước"), "{shown}");
}

#[test]
fn a_caddyfile_that_is_not_text_is_not_called_missing() {
    for (lang, want) in [
        (
            crate::i18n::Lang::En,
            "Caddyfile.split: cannot be read: stream did not contain valid UTF-8",
        ),
        (
            crate::i18n::Lang::Vi,
            "Caddyfile.split: không đọc được: stream did not contain valid UTF-8",
        ),
    ] {
        crate::i18n::set(lang);
        let s = setup(&[HEALTHY]);
        std::fs::write(s.dir.join("Caddyfile.split"), b"# caf\xff\n").unwrap();
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        let err = go(&s, &mut ui, false, &args(false, None, None), &mut yes).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(want), "{msg}");
        assert!(!msg.contains("fpostctl init"), "{msg}");
    }
}
