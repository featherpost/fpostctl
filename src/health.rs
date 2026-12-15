//! HTTP checks of each host the blog answers on.

use crate::runner::Runner;
use crate::types::Proxy;

/// The answer of one host's `/healthz`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HostHealth {
    pub host: String,
    pub ok: bool,
    /// `"200 (14 ms)"`, or the transport error.
    pub detail: String,
}

/// GET `/healthz` on each host: through Caddy over HTTPS, or straight to the app's port with a
/// `Host` header when there is no proxy.
pub fn check_hosts(r: &dyn Runner, hosts: &[String], proxy: Proxy) -> Vec<HostHealth> {
    hosts
        .iter()
        .map(|host| {
            let answer = match proxy {
                Proxy::Caddy => r.http_get(&format!("https://{host}/healthz"), None),
                Proxy::None => r.http_get("http://127.0.0.1:3000/healthz", Some(host)),
            };
            let (ok, detail) = match answer {
                Ok(resp) => (
                    (200..300).contains(&resp.status),
                    format!("{} ({} ms)", resp.status, resp.millis),
                ),
                Err(err) => (false, err),
            };
            HostHealth {
                host: host.clone(),
                ok,
                detail,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::HttpResp;
    use crate::runner::fake::FakeRunner;

    fn resp(status: u16, millis: u64) -> Result<HttpResp, String> {
        Ok(HttpResp {
            status,
            body: String::new(),
            millis,
        })
    }

    #[test]
    fn check_hosts_no_proxy_sends_host_header() {
        let r = FakeRunner::new();
        r.on_http("http://127.0.0.1:3000/healthz", resp(200, 14));
        let hosts = vec!["blog.example".to_string(), "admin.example".to_string()];
        let got = check_hosts(&r, &hosts, Proxy::None);
        assert_eq!(
            r.calls(),
            vec![
                "GET http://127.0.0.1:3000/healthz (Host: blog.example)",
                "GET http://127.0.0.1:3000/healthz (Host: admin.example)",
            ]
        );
        assert_eq!(
            got[0],
            HostHealth {
                host: "blog.example".into(),
                ok: true,
                detail: "200 (14 ms)".into()
            }
        );
        assert!(got[1].ok);
    }

    #[test]
    fn check_hosts_caddy_uses_https_and_reports_failures() {
        let r = FakeRunner::new();
        r.on_http("https://blog.example/healthz", resp(200, 31));
        r.on_http("https://admin.example/healthz", resp(502, 8));
        let hosts = vec![
            "blog.example".to_string(),
            "admin.example".to_string(),
            "pages.example".to_string(),
        ];
        let got = check_hosts(&r, &hosts, Proxy::Caddy);
        assert_eq!(
            r.calls(),
            vec![
                "GET https://blog.example/healthz",
                "GET https://admin.example/healthz",
                "GET https://pages.example/healthz",
            ]
        );
        assert_eq!((got[0].ok, got[0].detail.as_str()), (true, "200 (31 ms)"));
        assert_eq!((got[1].ok, got[1].detail.as_str()), (false, "502 (8 ms)"));
        assert!(!got[2].ok);
        assert!(got[2].detail.contains("no script"), "{}", got[2].detail);
    }
}
