//! The redirects from old addresses in a real Caddy. Needs Docker:
//! `cargo test --locked --test redirects -- --ignored`.

use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

use fp_ctl::address::{Addresses, OldAddress, OldRole, with_redirects};
use fp_ctl::templates::embedded_caddyfile;
use fp_ctl::types::DeployMode;

const IMAGE: &str = "caddy:2.11-alpine";
const CONFIG: &str = "/etc/caddy/Caddyfile";

fn run(program: &str, args: &[&str]) -> Output {
    Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{program}: {e}"))
}

/// Runs Docker, which must succeed; its standard output.
fn docker(args: &[&str]) -> String {
    let out = run("docker", args);
    assert!(
        out.status.success(),
        "docker {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A Caddy container of this test, removed with its anonymous volumes when dropped.
struct Caddy {
    name: String,
    port: String,
}

impl Drop for Caddy {
    fn drop(&mut self) {
        // No `docker()`: a panic here would hide the test's own.
        let _ = Command::new("docker")
            .args(["rm", "--force", "--volumes", &self.name])
            .output();
    }
}

impl Caddy {
    /// Validates `caddyfile` and serves it, on a free port of this machine.
    fn start(caddyfile: &str) -> Caddy {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let nanos = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let mut caddy = Caddy {
            name: format!(
                "fpostctl-test-redirects-{}-{nanos}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            ),
            port: String::new(),
        };
        // The container ends by itself, should this process be killed before it can remove it.
        // There is no app behind this Caddy: its name leads to a closed port.
        docker(&[
            "run",
            "--detach",
            "--rm",
            "--name",
            &caddy.name,
            "--publish",
            "127.0.0.1::443",
            "--add-host",
            "featherpost:127.0.0.1",
            "--env",
            "ACME_EMAIL=me@blog.test",
            "--env",
            "PUBLIC_HOST=blog.test",
            "--env",
            "ADMIN_HOST=admin.test",
            "--env",
            "PAGES_HOST=pages.test",
            IMAGE,
            "sleep",
            "300",
        ]);
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("Caddyfile");
        std::fs::write(&file, caddyfile).unwrap();
        docker(&[
            "cp",
            file.to_str().unwrap(),
            &format!("{}:{CONFIG}", caddy.name),
        ]);
        docker(&["exec", &caddy.name, "caddy", "validate", "--config", CONFIG]);
        docker(&["exec", &caddy.name, "caddy", "start", "--config", CONFIG]);
        let address = docker(&["port", &caddy.name, "443/tcp"]);
        caddy.port = address.rsplit(':').next().unwrap().to_string();
        caddy
    }

    /// The status and the `Location` for `https://{host}{path}`, sent exactly as written.
    fn get(&self, host: &str, path: &str) -> (u16, Option<String>) {
        let url = format!("https://{host}:{}{path}", self.port);
        // The name leads to this machine without a DNS question, and no proxy is asked.
        let resolve = format!("{host}:{}:127.0.0.1", self.port);
        let args = [
            "--silent",
            "--show-error",
            "--insecure",
            "--noproxy",
            "*",
            "--max-time",
            "10",
            "--resolve",
            &resolve,
            "--dump-header",
            "-",
            "--output",
            "/dev/null",
            &url,
        ];
        // The certificate of a name may still be in the making.
        let start = Instant::now();
        let out = loop {
            let out = run("curl", &args);
            if out.status.success() || start.elapsed() > Duration::from_secs(20) {
                break out;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        assert!(
            out.status.success(),
            "{url}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let head = String::from_utf8_lossy(&out.stdout).to_string();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        let location = head.lines().find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.eq_ignore_ascii_case("location")
                .then(|| value.trim().to_string())
        });
        (status, location)
    }

    fn assert_redirect(&self, host: &str, path: &str, to: &str) {
        assert_eq!(
            self.get(host, path),
            (302, Some(to.to_string())),
            "https://{host}{path}"
        );
    }
}

fn old(host: &str, role: OldRole) -> OldAddress {
    OldAddress {
        host: host.into(),
        role,
    }
}

/// The Caddyfile of `now` with the redirects from `old`, with certificates Caddy makes itself.
fn render(now: &Addresses, old: &[OldAddress]) -> String {
    let file = with_redirects(embedded_caddyfile(now.mode), now, old).unwrap();
    let email = "\temail {$ACME_EMAIL}\n";
    assert!(file.contains(email), "{file}");
    file.replacen(email, &format!("{email}\tlocal_certs\n"), 1)
}

#[test]
#[ignore = "needs Docker"]
fn split_redirects_the_links_of_one_name() {
    let now = Addresses {
        mode: DeployMode::Split,
        public: "blog.test".into(),
        admin: Some("admin.test".into()),
        pages: Some("pages.test".into()),
    };
    let names = [
        old("blog.test", OldRole::Single),
        old("first.test", OldRole::Single),
        old("admin1.test", OldRole::Admin),
    ];
    let caddy = Caddy::start(&render(&now, &names));
    // The same for the name the blog still has and for one it gave up.
    for host in ["blog.test", "first.test"] {
        caddy.assert_redirect(
            host,
            "/p/7/v1/b%C3%A0i%201.html?x=1",
            "https://pages.test/7/v1/b%C3%A0i%201.html?x=1",
        );
        caddy.assert_redirect(
            host,
            "/p/7/v1/a%25b.html",
            "https://pages.test/7/v1/a%25b.html",
        );
        caddy.assert_redirect(host, "/admin", "https://admin.test/admin");
        caddy.assert_redirect(
            host,
            "/admin/posts?page=2",
            "https://admin.test/admin/posts?page=2",
        );
    }
    // The path cannot make another host of the address.
    for host in ["blog.test", "first.test"] {
        for path in [
            "/p/%2F@evil.test/",
            "/p%2F@evil.test/",
            "/p/@evil.test/",
            "/p/.evil.test/",
            "/p//evil.test/",
            "/p%2f.evil.test/x",
            "/%70/@evil.test/",
            "/admin%2F@evil.test/",
            "/admin@evil.test/",
        ] {
            let (_, to) = caddy.get(host, path);
            if let Some(to) = to {
                let known = ["blog", "admin", "pages"].map(|name| format!("https://{name}.test/"));
                assert!(known.iter().any(|k| to.starts_with(k)), "{path} -> {to}");
            }
        }
    }
    caddy.assert_redirect("first.test", "/", "https://blog.test/");
    caddy.assert_redirect(
        "first.test",
        "/posts/b%C3%A0i?x=1",
        "https://blog.test/posts/b%C3%A0i?x=1",
    );
    caddy.assert_redirect("admin1.test", "/admin", "https://admin.test/admin");
    // What did not move goes to the app (none here), as does everything on the new names.
    for (host, path) in [
        ("blog.test", "/"),
        ("blog.test", "/posts/one"),
        ("pages.test", "/7/v1/"),
        ("admin.test", "/admin"),
    ] {
        assert_eq!(caddy.get(host, path), (502, None), "https://{host}{path}");
    }
}

#[test]
#[ignore = "needs Docker"]
fn single_redirects_the_links_of_three_names() {
    let now = Addresses {
        mode: DeployMode::Single,
        public: "blog.test".into(),
        admin: None,
        pages: None,
    };
    let names = [
        old("admin.test", OldRole::Admin),
        old("pages.test", OldRole::Pages),
        old("first.test", OldRole::Blog),
    ];
    let caddy = Caddy::start(&render(&now, &names));
    caddy.assert_redirect("admin.test", "/", "https://blog.test/admin");
    caddy.assert_redirect(
        "admin.test",
        "/admin/posts?page=2",
        "https://blog.test/admin/posts?page=2",
    );
    caddy.assert_redirect(
        "pages.test",
        "/7/v1/a%25b.html",
        "https://blog.test/p/7/v1/a%25b.html",
    );
    caddy.assert_redirect(
        "pages.test",
        "/7/v1/b%C3%A0i%201.html?x=1",
        "https://blog.test/p/7/v1/b%C3%A0i%201.html?x=1",
    );
    caddy.assert_redirect("first.test", "/one?x=1", "https://blog.test/one?x=1");
    for path in ["/", "/admin", "/p/7/v1/"] {
        assert_eq!(caddy.get("blog.test", path), (502, None), "{path}");
    }
}
