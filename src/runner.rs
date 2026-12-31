//! Every effect on the outside world (processes, HTTP, DNS, the clock) goes through `Runner`,
//! so flows are tested with a scripted fake and never need Docker or the network.

use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

/// A program and its arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
}

/// Build a [`Cmd`].
pub fn cmd(program: &str, args: &[&str]) -> Cmd {
    Cmd {
        program: program.to_string(),
        args: args.iter().map(|a| a.to_string()).collect(),
    }
}

impl Cmd {
    /// The command as one line: `program arg1 arg2`.
    pub fn line(&self) -> String {
        let mut s = self.program.clone();
        for a in &self.args {
            s.push(' ');
            s.push_str(a);
        }
        s
    }
}

/// The result of a finished process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The answer of an HTTP GET.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResp {
    pub status: u16,
    pub body: String,
    pub millis: u64,
}

pub trait Runner {
    /// Run a process and capture its output.
    fn run(&self, cmd: &Cmd) -> std::io::Result<Out>;
    /// Run a process with inherited stdio (logs -f, ssh -t, run --); returns the exit code.
    fn run_attached(&self, cmd: &Cmd) -> std::io::Result<i32>;
    /// GET a URL; 4xx/5xx are answers, not errors. `Err` is a transport failure.
    fn http_get(
        &self,
        url: &str,
        host_header: Option<&str>,
    ) -> std::result::Result<HttpResp, String>;
    /// GET over HTTPS as [`Runner::http_get`] does, but from this machine, whatever the name's
    /// DNS says. The certificate is checked for the name all the same.
    fn http_get_here(&self, url: &str) -> std::result::Result<HttpResp, String>;
    /// The bytes at an HTTPS URL, at most `max` of them; any answer but 200 is an error.
    fn download(&self, url: &str, max: u64) -> std::result::Result<Vec<u8>, String>;
    /// Resolve a host name to addresses (empty when it does not resolve).
    fn resolve(&self, host: &str) -> Vec<IpAddr>;
    fn now(&self) -> jiff::Timestamp;
    fn sleep(&self, d: Duration);
}

/// The real thing.
pub struct SystemRunner;

fn exit_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(-1)
}

/// Whether `url` is HTTPS to `localhost` or a `.localhost` name: those always resolve to
/// this machine, and Caddy serves them with a certificate of its own local authority, which
/// no public root signs.
fn local_https(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', ':']).next().unwrap_or("");
    host == "localhost" || host.ends_with(".localhost")
}

/// How long a page may take, and a file.
const PAGE_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

fn agent(verify: bool, https_only: bool, timeout: Duration) -> ureq::Agent {
    config(verify, https_only, timeout).build().into()
}

fn config(
    verify: bool,
    https_only: bool,
    timeout: Duration,
) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(Arc::new(provider))
        .disable_verification(!verify)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .https_only(https_only)
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .user_agent(concat!("fpostctl/", env!("CARGO_PKG_VERSION")))
}

/// Leads every name to this machine.
#[derive(Debug)]
struct Here;

impl Resolver for Here {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        _: &ureq::config::Config,
        _: NextTimeout,
    ) -> std::result::Result<ResolvedSocketAddrs, ureq::Error> {
        let port = uri.port_u16().unwrap_or(443);
        let mut found = self.empty();
        found.push((Ipv4Addr::LOCALHOST, port).into());
        Ok(found)
    }
}

/// Why there was no answer, in words for the person.
fn no_answer(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Timeout(_) => t!(
            en: "no answer within {} seconds",
            vi: "không trả lời trong {} giây",
            PAGE_TIMEOUT.as_secs()
        ),
        ureq::Error::HostNotFound => t!(
            en: "the name does not resolve",
            vi: "tên miền chưa có bản ghi DNS"
        ),
        other => match other.to_string() {
            // Caddy has no certificate for the name to show.
            said if said.contains("fatal alert") => t!(
                en: "no HTTPS certificate yet ({said})",
                vi: "chưa có chứng chỉ HTTPS ({said})"
            ),
            said => said,
        },
    }
}

/// Sends `req`, which started at `started`.
fn answer(
    req: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
    started: Instant,
) -> std::result::Result<HttpResp, String> {
    let mut resp = req.call().map_err(|e| no_answer(&e))?;
    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| no_answer(&e))?;
    Ok(HttpResp {
        status,
        body,
        millis: started.elapsed().as_millis() as u64,
    })
}

impl Runner for SystemRunner {
    fn run(&self, cmd: &Cmd) -> std::io::Result<Out> {
        let o = Command::new(&cmd.program)
            .args(&cmd.args)
            .stdin(std::process::Stdio::null())
            .output()?;
        Ok(Out {
            code: exit_code(o.status),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        })
    }

    fn run_attached(&self, cmd: &Cmd) -> std::io::Result<i32> {
        let status = Command::new(&cmd.program).args(&cmd.args).status()?;
        Ok(exit_code(status))
    }

    fn http_get(
        &self,
        url: &str,
        host_header: Option<&str>,
    ) -> std::result::Result<HttpResp, String> {
        let started = Instant::now();
        let mut req = agent(!local_https(url), false, PAGE_TIMEOUT).get(url);
        if let Some(h) = host_header {
            req = req.header("Host", h);
        }
        answer(req, started)
    }

    fn http_get_here(&self, url: &str) -> std::result::Result<HttpResp, String> {
        let started = Instant::now();
        let agent = ureq::Agent::with_parts(
            // A proxy would look the name up itself.
            config(!local_https(url), true, PAGE_TIMEOUT)
                .proxy(None)
                .build(),
            DefaultConnector::default(),
            Here,
        );
        answer(agent.get(url), started)
    }

    fn download(&self, url: &str, max: u64) -> std::result::Result<Vec<u8>, String> {
        let mut resp = agent(true, true, DOWNLOAD_TIMEOUT)
            .get(url)
            .call()
            .map_err(|e| e.to_string())?;
        if resp.status().as_u16() != 200 {
            return Err(t!(
                en: "HTTP {}",
                vi: "máy chủ trả lời HTTP {}",
                resp.status().as_u16()
            ));
        }
        resp.body_mut()
            .with_config()
            .limit(max)
            .read_to_vec()
            .map_err(|e| e.to_string())
    }

    fn resolve(&self, host: &str) -> Vec<IpAddr> {
        (host, 0)
            .to_socket_addrs()
            .map(|it| it.map(|a| a.ip()).collect())
            .unwrap_or_default()
    }

    fn now(&self) -> jiff::Timestamp {
        jiff::Timestamp::now()
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// A scripted `Runner` for tests of every later flow.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    type HttpScript = (String, Vec<std::result::Result<HttpResp, String>>);

    pub struct FakeRunner {
        scripts: RefCell<Vec<(String, Vec<Out>)>>,
        http: RefCell<Vec<HttpScript>>,
        dns: RefCell<HashMap<String, Vec<Vec<IpAddr>>>>,
        calls: RefCell<Vec<String>>,
        clock: RefCell<jiff::Timestamp>,
        /// Docker runs where the host folders are not shared (a VM): helpers write nothing here.
        unshared: std::cell::Cell<bool>,
        /// Programs that are not on this machine.
        absent: RefCell<Vec<String>>,
    }

    impl Default for FakeRunner {
        fn default() -> Self {
            Self::new()
        }
    }

    impl FakeRunner {
        pub fn new() -> FakeRunner {
            FakeRunner {
                scripts: RefCell::new(Vec::new()),
                http: RefCell::new(Vec::new()),
                dns: RefCell::new(HashMap::new()),
                calls: RefCell::new(Vec::new()),
                clock: RefCell::new("2026-12-14T11:45:00Z".parse().unwrap()),
                unshared: std::cell::Cell::new(false),
                absent: RefCell::new(Vec::new()),
            }
        }

        /// Script an answer for commands whose line starts with `prefix`. Answers for the
        /// same prefix are consumed in order; the last one repeats.
        pub fn on(&self, prefix: &str, out: Out) {
            let mut s = self.scripts.borrow_mut();
            match s.iter_mut().find(|(p, _)| p == prefix) {
                Some((_, v)) => v.push(out),
                None => s.push((prefix.to_string(), vec![out])),
            }
        }

        /// Script an HTTP answer for URLs starting with `url_prefix` (same ordering rule).
        pub fn on_http(&self, url_prefix: &str, r: std::result::Result<HttpResp, String>) {
            let mut s = self.http.borrow_mut();
            match s.iter_mut().find(|(p, _)| p == url_prefix) {
                Some((_, v)) => v.push(r),
                None => s.push((url_prefix.to_string(), vec![r])),
            }
        }

        pub fn on_resolve(&self, host: &str, ips: Vec<IpAddr>) {
            self.on_resolve_then(host, vec![ips]);
        }

        /// The addresses of `host`, one answer after the other; the last one repeats.
        pub fn on_resolve_then(&self, host: &str, answers: Vec<Vec<IpAddr>>) {
            self.dns.borrow_mut().insert(host.to_string(), answers);
        }

        /// Docker in a VM that does not share the host folders: a helper's `mv /out/…` leaves
        /// nothing in the mounted folder.
        pub fn unshared(&self) {
            self.unshared.set(true);
        }

        /// Running `program` fails as it does when no such file is in `PATH`.
        pub fn absent(&self, program: &str) {
            self.absent.borrow_mut().push(program.to_string());
        }

        /// Every call so far, one line each.
        pub fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    /// Like a real helper container on a shared folder: `docker run -v HOST:/out … mv
    /// /out/A.part /out/A` leaves `HOST/A` (empty) when the folder exists.
    fn write_helper_archives(cmd: &Cmd) {
        if cmd.program != "docker" || cmd.args.first().map(String::as_str) != Some("run") {
            return;
        }
        let Some(out) = cmd.args.iter().find_map(|a| a.strip_suffix(":/out")) else {
            return;
        };
        for arg in &cmd.args {
            for part in arg.split("mv /out/").skip(1) {
                if let Some(name) = part
                    .split_whitespace()
                    .nth(1)
                    .and_then(|d| d.strip_prefix("/out/"))
                {
                    let name = name.trim_end_matches(';');
                    let dir = std::path::Path::new(out);
                    if dir.is_dir() {
                        let _ = std::fs::write(dir.join(name), "");
                    }
                }
            }
        }
    }

    /// Take the next scripted answer of the first matching entry; the last one repeats.
    fn next<T: Clone>(scripts: &mut [(String, Vec<T>)], line: &str) -> Option<T> {
        let (_, v) = scripts
            .iter_mut()
            .find(|(p, _)| line.starts_with(p.as_str()))?;
        if v.len() > 1 {
            Some(v.remove(0))
        } else {
            v.first().cloned()
        }
    }

    impl Runner for FakeRunner {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Out> {
            let line = cmd.line();
            self.calls.borrow_mut().push(line.clone());
            if self.absent.borrow().contains(&cmd.program) {
                return Err(std::io::ErrorKind::NotFound.into());
            }
            let out = next(&mut self.scripts.borrow_mut(), &line).unwrap_or(Out {
                code: 127,
                stdout: String::new(),
                stderr: format!("fake: no script for `{line}`"),
            });
            if out.code == 0 && !self.unshared.get() {
                write_helper_archives(cmd);
            }
            Ok(out)
        }

        fn run_attached(&self, cmd: &Cmd) -> std::io::Result<i32> {
            self.run(cmd).map(|o| o.code)
        }

        fn http_get(
            &self,
            url: &str,
            host_header: Option<&str>,
        ) -> std::result::Result<HttpResp, String> {
            let call = match host_header {
                Some(h) => format!("GET {url} (Host: {h})"),
                None => format!("GET {url}"),
            };
            self.calls.borrow_mut().push(call);
            next(&mut self.http.borrow_mut(), url)
                .unwrap_or_else(|| Err(format!("fake: no script for {url}")))
        }

        /// Scripted as `here URL`.
        fn http_get_here(&self, url: &str) -> std::result::Result<HttpResp, String> {
            self.calls.borrow_mut().push(format!("GET {url} (here)"));
            next(&mut self.http.borrow_mut(), &format!("here {url}"))
                .unwrap_or_else(|| Err(format!("fake: no script for here {url}")))
        }

        fn download(&self, url: &str, _max: u64) -> std::result::Result<Vec<u8>, String> {
            self.http_get(url, None).map(|r| r.body.into_bytes())
        }

        fn resolve(&self, host: &str) -> Vec<IpAddr> {
            self.calls.borrow_mut().push(format!("resolve {host}"));
            match self.dns.borrow_mut().get_mut(host) {
                Some(answers) if answers.len() > 1 => answers.remove(0),
                Some(answers) => answers.first().cloned().unwrap_or_default(),
                None => Vec::new(),
            }
        }

        fn now(&self) -> jiff::Timestamp {
            *self.clock.borrow()
        }

        fn sleep(&self, d: Duration) {
            self.calls
                .borrow_mut()
                .push(format!("sleep {}ms", d.as_millis()));
            let mut c = self.clock.borrow_mut();
            *c = c.checked_add(d).expect("clock overflow");
        }
    }

    fn ok(stdout: &str) -> Out {
        Out {
            code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    #[test]
    fn scripted_responses_are_consumed_in_order() {
        let r = FakeRunner::new();
        r.on("docker compose ps", ok("first"));
        r.on("docker compose ps", ok("second"));
        let c = cmd("docker", &["compose", "ps", "--all"]);
        assert_eq!(r.run(&c).unwrap().stdout, "first");
        assert_eq!(r.run(&c).unwrap().stdout, "second");
        assert_eq!(r.run(&c).unwrap().stdout, "second");
        let miss = r.run(&cmd("git", &["status"])).unwrap();
        assert_eq!(miss.code, 127);

        r.on_http(
            "http://x/",
            Ok(HttpResp {
                status: 503,
                body: String::new(),
                millis: 1,
            }),
        );
        r.on_http(
            "http://x/",
            Ok(HttpResp {
                status: 200,
                body: "ok".into(),
                millis: 1,
            }),
        );
        assert_eq!(r.http_get("http://x/healthz", None).unwrap().status, 503);
        assert_eq!(r.http_get("http://x/healthz", None).unwrap().status, 200);
        assert!(r.http_get("http://other/", None).is_err());

        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        r.on_resolve("example.org", vec![ip]);
        assert_eq!(r.resolve("example.org"), vec![ip]);
        assert!(r.resolve("nope.invalid").is_empty());
    }

    #[test]
    fn calls_are_recorded() {
        let r = FakeRunner::new();
        r.run(&cmd("docker", &["compose", "up", "-d"])).unwrap();
        r.run_attached(&cmd("ssh", &["-t", "host"])).unwrap();
        r.http_get("http://x/", Some("blog.example")).ok();
        assert_eq!(
            r.calls(),
            vec![
                "docker compose up -d",
                "ssh -t host",
                "GET http://x/ (Host: blog.example)"
            ]
        );
    }

    #[test]
    fn sleep_advances_clock() {
        let r = FakeRunner::new();
        let t0 = r.now();
        assert_eq!(t0.to_string(), "2026-12-14T11:45:00Z");
        r.sleep(Duration::from_secs(2));
        assert_eq!(r.now().to_string(), "2026-12-14T11:45:02Z");
        assert_eq!(r.now().duration_since(t0).as_secs(), 2);
    }
}

#[cfg(test)]
mod local_tests {
    #[test]
    fn only_localhost_names_skip_certificate_checks() {
        assert!(super::local_https("https://localhost/healthz"));
        assert!(super::local_https("https://blog.localhost/healthz"));
        assert!(super::local_https("https://admin.localhost:8443/x"));
        assert!(!super::local_https("http://blog.localhost/healthz"));
        assert!(!super::local_https("https://blog.example.com/healthz"));
        assert!(!super::local_https("https://localhost.example.com/"));
    }
}
