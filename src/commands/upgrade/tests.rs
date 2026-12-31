use std::cell::RefCell;
use std::net::IpAddr;
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;

use super::*;
use crate::commands::testutil::same_json;
use crate::runner::fake::FakeRunner;
use crate::runner::{Cmd, HttpResp, Out, SystemRunner};
use crate::ui::Captured;

const TARGET: &str = "x86_64-unknown-linux-musl";
const API: &str = "https://api.github.com/repos/featherpost/fpostctl/releases";
const FILES: &str = "https://github.com/featherpost/fpostctl/releases/download/v0.2.0-rc.2";

/// GitHub is scripted; `tar` and the unpacked program really run.
struct Rig {
    web: FakeRunner,
    archive: Vec<u8>,
    downloads: RefCell<Vec<String>>,
}

impl Runner for Rig {
    fn run(&self, cmd: &Cmd) -> std::io::Result<Out> {
        SystemRunner.run(cmd)
    }
    fn run_attached(&self, cmd: &Cmd) -> std::io::Result<i32> {
        self.web.run_attached(cmd)
    }
    fn http_get(&self, url: &str, host: Option<&str>) -> std::result::Result<HttpResp, String> {
        self.web.http_get(url, host)
    }
    fn http_get_here(&self, url: &str) -> std::result::Result<HttpResp, String> {
        self.web.http_get_here(url)
    }
    fn download(&self, url: &str, _max: u64) -> std::result::Result<Vec<u8>, String> {
        self.downloads.borrow_mut().push(url.into());
        Ok(self.archive.clone())
    }
    fn resolve(&self, host: &str) -> Vec<IpAddr> {
        self.web.resolve(host)
    }
    fn now(&self) -> jiff::Timestamp {
        self.web.now()
    }
    fn sleep(&self, d: Duration) {
        self.web.sleep(d)
    }
}

fn page(body: String) -> std::result::Result<HttpResp, String> {
    Ok(HttpResp {
        status: 200,
        body,
        millis: 1,
    })
}

/// A release archive whose `fpostctl` is this shell script.
fn archive(script: &str) -> Vec<u8> {
    let d = TempDir::new().unwrap();
    let file = d.path().join("fpostctl");
    fs::write(&file, script).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new("tar")
        .args(["-czf", "a.tar.gz", "fpostctl"])
        .current_dir(d.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    fs::read(d.path().join("a.tar.gz")).unwrap()
}

const WORKS: &str = "#!/bin/sh\necho 'fpostctl 0.2.0-rc.2'\n";

struct Setup {
    rig: Rig,
    install: Install,
    dir: TempDir,
}

/// `installed` is in place; GitHub has 0.1.0, 0.2.0-rc.1 and 0.2.0-rc.2.
fn setup(installed: &str, script: &str) -> Setup {
    let dir = TempDir::new().unwrap();
    let exe = dir.path().join("fpostctl");
    fs::write(&exe, "old").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o750)).unwrap();
    let archive = archive(script);
    let web = FakeRunner::new();
    let tags: Vec<_> = ["v0.1.0", "v0.2.0-rc.2", "v0.2.0-rc.1"]
        .iter()
        .map(|t| json!({ "tag_name": t, "draft": false, "body": "", "published_at": "" }))
        .collect();
    web.on_http(API, page(json!(tags).to_string()));
    web.on_http(
        &format!("{FILES}/SHA256SUMS"),
        page(format!(
            "{}  fpostctl-aarch64-unknown-linux-musl.tar.gz\n{}  fpostctl-{TARGET}.tar.gz\n",
            "0".repeat(64),
            sha256(&archive)
        )),
    );
    Setup {
        rig: Rig {
            web,
            archive,
            downloads: RefCell::default(),
        },
        install: Install {
            exe,
            version: Version::parse(installed).unwrap(),
            target: Some(TARGET),
        },
        dir,
    }
}

impl Setup {
    fn go(
        &self,
        mode: Mode,
        yes: bool,
        dry: bool,
        check: bool,
    ) -> (Result<UpdateOutcome>, Captured) {
        let (mut ui, cap) = Ui::capture(mode, yes);
        (
            run(&self.rig, &mut ui, dry, &self.install, check, None),
            cap,
        )
    }

    /// The old program is in place and nothing is left beside it.
    fn assert_untouched(&self) {
        assert_eq!(fs::read_to_string(&self.install.exe).unwrap(), "old");
        self.assert_clean();
    }

    fn assert_clean(&self) {
        assert_eq!(fs::read_dir(self.dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn upgrade_replaces_the_program_and_keeps_its_mode() {
    let s = setup("0.2.0-rc.1", WORKS);
    let (got, cap) = s.go(Mode::Plain, true, false, false);
    assert_eq!(got.unwrap(), Updated("0.2.0-rc.2".into()));
    assert_eq!(fs::read_to_string(&s.install.exe).unwrap(), WORKS);
    let mode = fs::metadata(&s.install.exe).unwrap().mode();
    assert_eq!(mode & 0o777, 0o750);
    s.assert_clean();
    assert_eq!(
        *s.rig.downloads.borrow(),
        [format!("{FILES}/fpostctl-{TARGET}.tar.gz")]
    );
    assert!(cap.out().contains("ok: fpostctl 0.2.0-rc.2 is installed"));
}

#[test]
fn a_wrong_checksum_changes_nothing() {
    let mut s = setup("0.2.0-rc.1", WORKS);
    s.rig.archive = archive("#!/bin/sh\necho 'fpostctl 0.2.0-rc.2' # tampered\n");
    let err = s.go(Mode::Plain, true, false, false).0.unwrap_err();
    assert!(
        err.to_string().contains("does not match its checksum"),
        "{err}"
    );
    s.assert_untouched();
}

#[test]
fn a_missing_checksum_downloads_nothing() {
    let mut s = setup("0.2.0-rc.1", WORKS);
    s.install.target = Some("riscv64-unknown-linux-musl");
    let err = s.go(Mode::Plain, true, false, false).0.unwrap_err();
    assert!(
        err.to_string().contains("SHA256SUMS of v0.2.0-rc.2 has no"),
        "{err}"
    );
    assert!(s.rig.downloads.borrow().is_empty());
    s.assert_untouched();
}

#[test]
fn a_program_that_does_not_work_is_not_installed() {
    for script in [
        "#!/bin/sh\nexit 1\n",
        "#!/bin/sh\necho 'fpostctl 0.2.0-rc.1'\n",
        "#!/no/such/interpreter\n",
    ] {
        let s = setup("0.2.0-rc.1", script);
        let err = s.go(Mode::Plain, true, false, false).0.unwrap_err();
        assert!(err.to_string().contains("nothing was changed"), "{err}");
        s.assert_untouched();
    }
}

#[test]
fn check_and_dry_run_only_look() {
    let s = setup("0.2.0-rc.1", WORKS);
    for (dry, check) in [(false, true), (true, false)] {
        let (got, cap) = s.go(Mode::Json, false, dry, check);
        assert_eq!(got.unwrap(), Available("0.2.0-rc.2".into()));
        let v: serde_json::Value = serde_json::from_str(&cap.out()).unwrap();
        assert_eq!(
            v,
            json!({ "installed": "0.2.0-rc.1", "available": "0.2.0-rc.2", "upgraded": false })
        );
    }
    assert!(s.rig.downloads.borrow().is_empty());
    s.assert_untouched();
}

#[test]
fn json_reports_the_new_version() {
    let s = setup("0.2.0-rc.1", WORKS);
    let (got, cap) = s.go(Mode::Json, true, false, false);
    got.unwrap();
    let v: serde_json::Value = serde_json::from_str(&cap.out()).unwrap();
    assert_eq!(
        v,
        json!({ "installed": "0.2.0-rc.2", "available": null, "upgraded": true })
    );
}

#[test]
fn a_stable_version_stays_on_stable_unless_asked() {
    let s = setup("0.1.0", WORKS);
    let (got, _) = s.go(Mode::Plain, true, false, false);
    assert_eq!(got.unwrap(), UpToDate);
    s.assert_untouched();
    let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
    let rc = Some(Channel::Rc);
    let got = run(&s.rig, &mut ui, false, &s.install, true, rc).unwrap();
    assert_eq!(got, Available("0.2.0-rc.2".into()));
}

#[test]
fn without_a_terminal_it_needs_yes() {
    let s = setup("0.2.0-rc.1", WORKS);
    let got = s.go(Mode::Plain, false, false, false).0;
    assert!(matches!(got, Err(CtlError::Usage(_))), "{got:?}");
    s.assert_untouched();
}

#[test]
fn a_build_from_source_gets_the_cargo_command() {
    let mut s = setup("0.2.0-rc.1", WORKS);
    s.install.target = None;
    let err = s.go(Mode::Plain, true, false, false).0.unwrap_err();
    assert!(err.to_string().contains("cargo install --locked"), "{err}");
    s.assert_untouched();
    assert!(from_cargo(Path::new("/home/me/.cargo/bin/fpostctl")));
    assert!(!from_cargo(Path::new("/usr/local/bin/fpostctl")));
}

#[test]
fn a_folder_without_write_permission_asks_for_sudo() {
    let s = setup("0.2.0-rc.1", WORKS);
    let set = |mode| fs::set_permissions(s.dir.path(), fs::Permissions::from_mode(mode)).unwrap();
    set(0o555);
    // Root may write anywhere.
    let root = fs::write(s.dir.path().join("probe"), "").is_ok();
    let got = (!root).then(|| s.go(Mode::Plain, true, false, false).0);
    set(0o755);
    if let Some(got) = got {
        let err = got.unwrap_err();
        assert!(err.to_string().contains("run `sudo "), "{err}");
        assert!(s.rig.downloads.borrow().is_empty());
        s.assert_untouched();
    }
}

#[test]
fn checksums_are_read_strictly() {
    let hash = "AB".repeat(32);
    let sums = format!("short  a\n{hash} *b\n{hash}  a.tar.gz.sig\n");
    assert_eq!(checksum(&sums, "b"), Some(hash.to_lowercase()));
    assert_eq!(checksum(&sums, "a"), None);
    assert_eq!(checksum(&sums, "a.tar.gz"), None);
    assert_eq!(
        sha256(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn upgrade_speaks_vietnamese_but_not_in_json() {
    crate::i18n::set(crate::i18n::Lang::Vi);
    let s = setup("0.2.0-rc.1", WORKS);
    let (got, cap) = s.go(Mode::Json, true, false, false);
    got.unwrap();
    assert_eq!(
        cap.out(),
        "{\"available\":null,\"installed\":\"0.2.0-rc.2\",\"upgraded\":true}\n"
    );
    assert!(
        cap.err().contains("Đã cài xong fpostctl 0.2.0-rc.2"),
        "{}",
        cap.err()
    );

    let s = setup("0.2.0-rc.1", "#!/bin/sh\necho other\n");
    let err = s.go(Mode::Plain, true, false, false).0.unwrap_err();
    assert_eq!(
        err.to_string(),
        "fpostctl mới không chạy được trên máy này (mã thoát 0: \"other\"); chưa có gì thay đổi"
    );
    s.assert_untouched();
}

#[test]
fn json_is_the_same_in_both_languages() {
    for (installed, dry, check) in [
        ("0.2.0-rc.1", false, true),
        ("0.2.0-rc.1", true, false),
        ("0.2.0-rc.1", false, false),
        ("0.2.0-rc.2", false, false),
    ] {
        same_json(|| {
            let (got, cap) = setup(installed, WORKS).go(Mode::Json, true, dry, check);
            got.unwrap();
            cap.out()
        });
    }
}
