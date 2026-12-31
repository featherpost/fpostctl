//! HTTP checks of each host the blog answers on.

use std::cell::OnceCell;
use std::net::IpAddr;

use crate::dns::{self, HostDns};
use crate::runner::{HttpResp, Runner};
use crate::types::Proxy;

/// The answer of one host's `/healthz`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HostHealth {
    pub host: String,
    pub ok: bool,
    /// Only this machine itself could be asked, not its public address.
    pub here_only: bool,
    /// `"200 (14 ms)"`, or the transport error.
    pub detail: String,
}

/// GET `/healthz` on each host: through Caddy over HTTPS, or straight to the app's port with a
/// `Host` header when there is no proxy.
///
/// Some servers cannot open their own public address, although everybody else can. So when a
/// name that points here gives no answer at all, Caddy is asked on this machine: a right
/// answer, with a valid certificate, counts, and `here_only` says how it was got.
pub fn check_hosts(r: &dyn Runner, hosts: &[String], proxy: Proxy) -> Vec<HostHealth> {
    check_hosts_again(r, hosts, proxy, &OnceCell::new())
}

/// [`check_hosts`] for a loop: `here` keeps this machine's addresses, for which a public
/// service may have to be asked.
pub(crate) fn check_hosts_again(
    r: &dyn Runner,
    hosts: &[String],
    proxy: Proxy,
    here: &OnceCell<Vec<IpAddr>>,
) -> Vec<HostHealth> {
    hosts
        .iter()
        .map(|host| {
            let answer = match proxy {
                Proxy::Caddy => r.http_get(&format!("https://{host}/healthz"), None),
                Proxy::None => r.http_get("http://127.0.0.1:3000/healthz", Some(host)),
            };
            let (answer, here_only) = match answer {
                Err(_) if proxy == Proxy::Caddy => match answers_here(r, host, here) {
                    // A `.localhost` name has no other address.
                    Some(resp) => (Ok(resp), !dns::is_localhost(host)),
                    None => (answer, false),
                },
                _ => (answer, false),
            };
            let (ok, detail) = match answer {
                Ok(resp) => (
                    (200..300).contains(&resp.status),
                    format!("{} ({} ms)", resp.status, resp.millis),
                ),
                Err(err) => (false, no_answer(err)),
            };
            HostHealth {
                host: host.clone(),
                ok,
                here_only,
                detail,
            }
        })
        .collect()
}

/// The right answer of Caddy on this machine, for a name that points here.
fn answers_here(r: &dyn Runner, host: &str, here: &OnceCell<Vec<IpAddr>>) -> Option<HttpResp> {
    let resp = r.http_get_here(&format!("https://{host}/healthz")).ok()?;
    let right = (200..300).contains(&resp.status);
    let points_here = || {
        let ours = here.get().cloned().unwrap_or_else(|| {
            let ours = dns::here(r);
            // Without a public address the service may have failed: look again next time.
            if dns::public_ipv4(&ours).is_some() {
                let _ = here.set(ours.clone());
            }
            ours
        });
        dns::forget_cached(r);
        dns::state(r, host, &ours) == HostDns::Here
    };
    (right && points_here()).then_some(resp)
}

/// Why a host did not answer, in words for the person where the system's own say little.
fn no_answer(err: String) -> String {
    if err.contains("fatal alert") {
        // Caddy has no certificate to show for the name.
        t!(
            en: "no HTTPS certificate yet ({err})",
            vi: "chưa có chứng chỉ HTTPS ({err})"
        )
    } else if err.contains("failed to lookup address") || err.contains("host not found") {
        t!(
            en: "the name does not resolve ({err})",
            vi: "không tìm thấy tên miền này trong DNS ({err})"
        )
    } else {
        err
    }
}

/// What to know about hosts that could only be asked on this machine; their names go before it.
pub(crate) fn here_only_note() -> String {
    t!(
        en: "works on this machine, but this machine cannot open it at its public address. Some servers cannot open their own: open it in a browser on another device to see. If it does not open there, check that ports 80 and 443 are open in the firewall on your server provider's website",
        vi: "chạy tốt trên máy này, nhưng máy này không mở được qua địa chỉ công khai. Có những máy chủ không tự mở được địa chỉ của mình: hãy mở bằng trình duyệt trên thiết bị khác để xem. Nếu không mở được, hãy kiểm tra cổng 80 và 443 đã mở chưa trong phần tường lửa (firewall) trên trang của nhà cung cấp máy chủ"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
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
                here_only: false,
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
                "GET https://pages.example/healthz (here)",
            ]
        );
        assert_eq!((got[0].ok, got[0].detail.as_str()), (true, "200 (31 ms)"));
        assert_eq!((got[1].ok, got[1].detail.as_str()), (false, "502 (8 ms)"));
        assert!(!got[2].ok);
        assert!(got[2].detail.contains("no script"), "{}", got[2].detail);
    }

    /// A blog whose public address gives `answer`, while Caddy on the machine says 200.
    fn asked_here(answer: Result<HttpResp, String>, dns: &str) -> HostHealth {
        let r = FakeRunner::new();
        r.on_http("https://blog.example/healthz", answer);
        r.on_http("here https://blog.example/healthz", resp(200, 3));
        r.on(
            "ip -j addr",
            crate::runner::Out {
                code: 0,
                stdout: r#"[{"addr_info":[{"local":"203.0.113.7"}]}]"#.into(),
                stderr: String::new(),
            },
        );
        r.on_resolve("blog.example", vec![dns.parse().unwrap()]);
        check_hosts(&r, &["blog.example".to_string()], Proxy::Caddy).remove(0)
    }

    #[test]
    fn a_machine_that_cannot_open_its_public_address_asks_caddy_itself() {
        let got = asked_here(Err("timeout".into()), "203.0.113.7");
        assert_eq!(
            (got.ok, got.here_only, got.detail.as_str()),
            (true, true, "200 (3 ms)")
        );
        // The name leads to another server: this Caddy says nothing about it.
        let got = asked_here(Err("timeout".into()), "198.51.100.1");
        assert_eq!(
            (got.ok, got.here_only, got.detail.as_str()),
            (false, false, "timeout")
        );
        let got = asked_here(
            Err("received fatal alert: InternalError".into()),
            "198.51.100.1",
        );
        assert!(
            got.detail.starts_with("no HTTPS certificate yet"),
            "{}",
            got.detail
        );
        // An answer is an answer.
        let got = asked_here(resp(502, 8), "203.0.113.7");
        assert_eq!((got.ok, got.here_only), (false, false));
    }

    #[test]
    fn a_failed_look_for_the_public_address_is_tried_again() {
        let r = FakeRunner::new();
        r.on_http("https://blog.example/healthz", Err("timeout".into()));
        r.on_http("here https://blog.example/healthz", resp(200, 3));
        r.on_http("https://api.ipify.org", Err("timeout".into()));
        r.on_http(
            "https://api.ipify.org",
            Ok(HttpResp {
                status: 200,
                body: "203.0.113.7".into(),
                millis: 1,
            }),
        );
        r.on_resolve("blog.example", vec!["203.0.113.7".parse().unwrap()]);
        let (hosts, here) = (["blog.example".to_string()], OnceCell::new());
        let ok = || check_hosts_again(&r, &hosts, Proxy::Caddy, &here)[0].ok;
        assert_eq!([ok(), ok(), ok()], [false, true, true]);
        let asked = r.calls().iter().filter(|c| c.contains("ipify")).count();
        assert_eq!(asked, 2);
    }
}
