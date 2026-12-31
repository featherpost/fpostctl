//! The check of Caddy's configuration with the real Compose and Caddy. Needs Docker:
//! `cargo test --locked --test caddy_check -- --ignored`.

use std::path::Path;
use std::process::Command;

use fp_ctl::address::{Addresses, OldAddress, OldRole, with_redirects};
use fp_ctl::caddy::{Change, Trouble, trouble};
use fp_ctl::envfile::EnvFile;
use fp_ctl::runner::SystemRunner;
use fp_ctl::templates::embedded_caddyfile;
use fp_ctl::types::DeployMode;

/// A deployment folder with the real Compose file, and its own Compose project. Dropping it
/// removes the project's containers, volumes and network, then the folder.
struct Blog(tempfile::TempDir);

impl Drop for Blog {
    fn drop(&mut self) {
        // No panic here: it would hide the test's own.
        let _ = self.compose(&["down", "--volumes", "--remove-orphans"]);
    }
}

impl Blog {
    fn new(own_rule: &str) -> Blog {
        // Below the home folder: Docker in a VM, such as Colima, sees no other.
        let home = std::env::var("HOME").unwrap();
        let folder = tempfile::Builder::new()
            .prefix(".fpostctl-test-")
            .tempdir_in(home)
            .unwrap();
        let blog = Blog(folder);
        let nanos = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_nanos();
        let env = format!(
            "COMPOSE_PROJECT_NAME=fpostctl-test-check-{}-{nanos}\nACME_EMAIL=me@blog.test\n\
             PUBLIC_HOST=blog.test\nADMIN_HOST=admin.test\nPAGES_HOST=pages.test\n",
            std::process::id()
        );
        blog.write(".env", &env);
        blog.write(
            "docker-compose.yml",
            include_str!("../deploy/docker-compose.yml"),
        );
        blog.write("Caddyfile.split", embedded_caddyfile(DeployMode::Split));
        std::fs::create_dir(blog.dir().join("caddy.d")).unwrap();
        blog.write("caddy.d/custom.caddy", own_rule);
        blog
    }

    fn dir(&self) -> &Path {
        self.0.path()
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.dir().join(name), text).unwrap();
    }

    fn compose(&self, args: &[&str]) -> std::io::Result<std::process::Output> {
        Command::new("docker")
            .args(["compose", "--project-directory"])
            .arg(self.dir())
            .args(args)
            .output()
    }

    fn trouble(&self, change: Change) -> Option<Trouble> {
        let env = EnvFile::parse(&std::fs::read_to_string(self.dir().join(".env")).unwrap());
        let found = trouble(&SystemRunner, self.dir(), &env, change);
        // Neither the container nor the file for the new Caddyfile stays.
        let left = self.compose(&["ps", "--all", "--quiet"]).unwrap();
        assert!(left.status.success() && left.stdout.is_empty(), "{left:?}");
        assert_eq!(std::fs::read_dir(self.dir()).unwrap().count(), 4);
        found
    }
}

#[track_caller]
fn assert_refused(found: Option<Trouble>, want: &str) {
    match found {
        Some(Trouble::Refused(why)) => assert!(why.contains(want), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
#[ignore = "needs Docker"]
fn a_typo_in_caddy_d_is_named_with_its_line() {
    let blog = Blog::new("# mine\nheder X-Mine yes\n");
    assert_refused(
        blog.trouble(Change::default()),
        "/etc/caddy/custom/custom.caddy:2: unrecognized directive: heder",
    );
}

#[test]
#[ignore = "needs Docker"]
fn good_files_pass_with_the_change_that_is_coming() {
    let blog = Blog::new("header X-Mine yes\n");
    assert_eq!(blog.trouble(Change::default()), None);

    // A wrong domain of the portfolio in `.env`, and the two commands that repair it.
    let env = std::fs::read_to_string(blog.dir().join(".env")).unwrap();
    blog.write(".env", &format!("{env}PORTFOLIO_HOST=blog.test\n"));
    assert_refused(blog.trouble(Change::default()), "blog.test");
    for host in ["me.test", ""] {
        let change = Change {
            portfolio: Some(host),
            caddyfile: None,
        };
        assert_eq!(blog.trouble(change), None, "`{host}`");
    }

    // The portfolio takes a name that the Caddyfile still redirects.
    let now = Addresses {
        mode: DeployMode::Split,
        public: "blog.test".into(),
        admin: Some("admin.test".into()),
        pages: Some("pages.test".into()),
    };
    let old = [OldAddress {
        host: "me.test".into(),
        role: OldRole::Blog,
    }];
    let plain = embedded_caddyfile(DeployMode::Split);
    blog.write(
        "Caddyfile.split",
        &with_redirects(plain, &now, &old).unwrap(),
    );
    let mut change = Change {
        portfolio: Some("me.test"),
        caddyfile: None,
    };
    assert_refused(blog.trouble(change), "me.test");
    change.caddyfile = Some(plain);
    assert_eq!(blog.trouble(change), None);
}
