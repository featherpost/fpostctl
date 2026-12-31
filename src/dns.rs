//! Whether a host name points to this machine, and waiting until it does: Caddy gets a
//! certificate only for a name whose DNS is right.

use std::net::IpAddr;
use std::time::Duration;

use crate::commands::Ask;
use crate::error::{CtlError, Result};
use crate::runner::{Runner, cmd};
use crate::templates::in_subnet;
use crate::ui::Ui;

/// Answers with the caller's public IPv4 address as plain text.
const PUBLIC_IP_URL: &str = "https://api.ipify.org";
/// How long one round of waiting takes, and how often it looks.
const WAIT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_secs(10);

/// IPv4 ranges that the internet cannot reach. The ranges for documentation are left out.
const NOT_PUBLIC: [&str; 10] = [
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.0.0.0/24",
    "192.168.0.0/16",
    "198.18.0.0/15",
    "224.0.0.0/3",
];

/// Cloudflare's proxies (<https://www.cloudflare.com/ips/>).
const CLOUDFLARE: [&str; 22] = [
    "173.245.48.0/20",
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "141.101.64.0/18",
    "108.162.192.0/18",
    "190.93.240.0/20",
    "188.114.96.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "162.158.0.0/15",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "172.64.0.0/13",
    "131.0.72.0/22",
    "2400:cb00::/32",
    "2606:4700::/32",
    "2803:f800::/32",
    "2405:b500::/32",
    "2405:8100::/32",
    "2a06:98c0::/29",
    "2c0f:f248::/32",
];

/// Where a host name points.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum HostDns {
    /// Every address is one of this machine.
    Here,
    /// The name does not resolve.
    Missing,
    /// Some addresses are not of this machine.
    Elsewhere {
        /// Those addresses, sorted, so that the resolver's order makes no difference.
        wrong: Vec<IpAddr>,
        /// Whether this machine's public IPv4 address is there too, so only leftovers are wrong.
        has_right: bool,
    },
    /// Cloudflare's proxy answers for the name.
    Cloudflare,
    /// Only loopback addresses: this machine's own `/etc/hosts` hides what DNS says.
    HostsFile,
}

/// How [`wait`] ended.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum DnsOutcome {
    Ready,
    /// Going on although these hosts do not point here, or nobody can tell.
    Skipped(Vec<String>),
    /// The person wants to continue another time.
    Quit,
}

/// What [`wait`] does after one round when nobody can be asked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NoPrompt {
    Fail,
    Skip,
}

/// This machine's addresses: those of its network cards and, when none of them is a public
/// IPv4 address, the one the internet sees. Empty when unknown.
pub fn here(r: &dyn Runner) -> Vec<IpAddr> {
    let mut ips = machine_addresses(r).unwrap_or_default();
    if public_ipv4(&ips).is_none()
        && let Ok(answer) = r.http_get(PUBLIC_IP_URL, None)
        && answer.status == 200
        && let Ok(ip) = answer.body.trim().parse()
    {
        ips.push(ip);
    }
    ips
}

/// The addresses in `ifconfig` output (a Mac has no `ip`).
fn ifconfig_addresses(text: &str) -> Vec<IpAddr> {
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            match w.next()? {
                "inet" | "inet6" => w.next()?.split('%').next()?.parse().ok(),
                _ => None,
            }
        })
        .collect()
}

/// The machine's addresses from `ip -j addr`, else `ifconfig`; `None` when it cannot tell.
fn machine_addresses(r: &dyn Runner) -> Option<Vec<IpAddr>> {
    let out = r.run(&cmd("ip", &["-j", "addr"])).ok();
    let Some(out) = out.filter(|o| o.code == 0) else {
        let out = r.run(&cmd("ifconfig", &[])).ok()?;
        return (out.code == 0).then(|| ifconfig_addresses(&out.stdout));
    };
    let ifaces: Vec<serde_json::Value> = serde_json::from_str(&out.stdout).ok()?;
    let ips = ifaces
        .iter()
        .flat_map(|i| i["addr_info"].as_array().cloned().unwrap_or_default())
        .filter_map(|a| a["local"].as_str()?.parse().ok())
        .collect();
    Some(ips)
}

fn in_any(ip: &IpAddr, ranges: &[&str]) -> bool {
    let ip = ip.to_string();
    ranges.iter().any(|range| in_subnet(&ip, range))
}

/// The first IPv4 address that the internet can reach.
pub(crate) fn public_ipv4(ips: &[IpAddr]) -> Option<IpAddr> {
    ips.iter()
        .find(|ip| ip.is_ipv4() && !in_any(ip, &NOT_PUBLIC))
        .copied()
}

/// Whether `host` is a name that always is this machine.
pub(crate) fn is_localhost(host: &str) -> bool {
    host == "localhost" || host.ends_with(".localhost")
}

/// Where `host` points, on a machine with the addresses `here`. `localhost` and `.localhost`
/// names always are this machine; not every system can resolve them.
pub fn state(r: &dyn Runner, host: &str, here: &[IpAddr]) -> HostDns {
    if is_localhost(host) {
        return HostDns::Here;
    }
    let all = r.resolve(host);
    if all.is_empty() {
        return HostDns::Missing;
    }
    if all.iter().all(IpAddr::is_loopback) {
        return HostDns::HostsFile;
    }
    let has_right = public_ipv4(here).is_some_and(|ip| all.contains(&ip));
    let mut wrong: Vec<IpAddr> = all
        .into_iter()
        .filter(|ip| ip.is_loopback() || !here.contains(ip))
        .collect();
    wrong.sort();
    if wrong.is_empty() {
        HostDns::Here
    } else if !has_right && wrong.iter().all(|ip| in_any(ip, &CLOUDFLARE)) {
        HostDns::Cloudflare
    } else {
        HostDns::Elsewhere { wrong, has_right }
    }
}

/// Whether an A record is still to be made or changed.
fn needs_record(state: &HostDns) -> bool {
    match state {
        HostDns::Missing | HostDns::Cloudflare => true,
        HostDns::Elsewhere { has_right, .. } => !has_right,
        // For a name in `/etc/hosts` nobody can tell.
        HostDns::Here | HostDns::HostsFile => false,
    }
}

/// A host that does not point here, and where it points.
type Wrong = (String, HostDns);

/// The hosts that do not point here.
fn wrong_hosts(r: &dyn Runner, hosts: &[String], here: &[IpAddr]) -> Vec<Wrong> {
    hosts
        .iter()
        .map(|host| (host.clone(), state(r, host, here)))
        .filter(|(_, state)| *state != HostDns::Here)
        .collect()
}

fn names(wrong: &[Wrong]) -> Vec<String> {
    wrong.iter().map(|(host, _)| host.clone()).collect()
}

/// The hosts that do not point here right now, or for which nobody can tell. One look, which
/// says nothing.
pub(crate) fn not_here(r: &dyn Runner, hosts: &[String]) -> Vec<String> {
    let here = here(r);
    if here.is_empty() {
        return hosts.to_vec();
    }
    forget_cached(r);
    names(&wrong_hosts(r, hosts, &here))
}

/// The hosts that surely do not lead here: no record at all, or only addresses of others.
/// Behind Cloudflare's proxy, or without knowing this machine's public address, nobody can tell.
pub(crate) fn surely_not_here(r: &dyn Runner, hosts: &[String]) -> Vec<String> {
    let here = here(r);
    let public = public_ipv4(&here).is_some();
    let wrong = wrong_hosts(r, hosts, &here).into_iter();
    wrong
        .filter(|(_, state)| match state {
            HostDns::Missing => true,
            HostDns::Elsewhere { has_right, .. } => public && !has_right,
            HostDns::Here | HostDns::Cloudflare | HostDns::HostsFile => false,
        })
        .map(|(host, _)| host)
        .collect()
}

/// Waits until every host points to this machine: shows the records to create, looks every
/// 10 seconds for 2 minutes, then asks whether to go on. Does not wait when this machine's own
/// public address is unknown.
pub(crate) fn wait(
    r: &dyn Runner,
    ui: &mut Ui,
    mut ask: Option<&mut dyn Ask>,
    hosts: &[String],
    no_prompt: NoPrompt,
) -> Result<DnsOutcome> {
    let here = here(r);
    if here.is_empty() {
        ui.warn(&t!(
            en: "cannot read this machine's addresses (`ip -j addr` and `ifconfig` failed): DNS not checked",
            vi: "không đọc được địa chỉ của máy này (`ip -j addr` và `ifconfig` đều lỗi): chưa kiểm tra DNS"
        ));
        return Ok(DnsOutcome::Skipped(hosts.to_vec()));
    }
    let public = public_ipv4(&here);
    let mut shown = Vec::new();
    loop {
        let mut wrong = wrong_hosts(r, hosts, &here);
        if wrong.is_empty() {
            for host in hosts {
                ui.info(&t!(
                    en: "{host} points to this machine",
                    vi: "{host} đã trỏ về máy này"
                ));
            }
            return Ok(DnsOutcome::Ready);
        }
        let Some(public) = public else {
            let list = names(&wrong);
            let shown = list.join(", ");
            ui.warn(&t!(
                en: "cannot find out this machine's public address: DNS not checked for {shown}",
                vi: "không biết địa chỉ công khai của máy này: chưa kiểm tra DNS của {shown}"
            ));
            return Ok(DnsOutcome::Skipped(list));
        };
        if wrong != shown {
            show_problems(ui, &wrong, public, ask.is_some());
            shown = wrong;
        }
        wrong = watch(r, ui, hosts, &here);
        if wrong.is_empty() {
            return Ok(DnsOutcome::Ready);
        }
        if wrong != shown {
            show_problems(ui, &wrong, public, ask.is_some());
            shown = wrong.clone();
        }
        let Some(ask) = ask.as_mut() else {
            return match no_prompt {
                NoPrompt::Skip => Ok(DnsOutcome::Skipped(names(&wrong))),
                NoPrompt::Fail => Err(still_wrong(&wrong, public)),
            };
        };
        let labels = [
            t!(en: "Check again", vi: "Kiểm tra lại"),
            t!(
                en: "Continue anyway (the blog cannot be opened until DNS is right)",
                vi: "Vẫn tiếp tục (blog chưa mở được cho đến khi DNS đúng)"
            ),
            t!(en: "Quit and continue later", vi: "Thoát, làm tiếp sau"),
        ];
        let question = t!(
            en: "DNS is not right yet. What do you want to do?",
            vi: "DNS chưa đúng. Bạn muốn làm gì?"
        );
        match ask.choose(ui, &question, &labels.each_ref().map(String::as_str))? {
            0 => forget_cached(r),
            1 => return Ok(DnsOutcome::Skipped(names(&wrong))),
            _ => return Ok(DnsOutcome::Quit),
        }
    }
}

/// One round of waiting; the hosts that are still wrong at its end.
fn watch(r: &dyn Runner, ui: &mut Ui, hosts: &[String], here: &[IpAddr]) -> Vec<Wrong> {
    let (every, minutes) = (POLL.as_secs(), WAIT.as_secs() / 60);
    ui.info(&t!(
        en: "Checking every {every} seconds, for up to {minutes} minutes",
        vi: "Kiểm tra lại sau mỗi {every} giây, trong tối đa {minutes} phút"
    ));
    let step = ui.step_start(&t!(en: "Waiting for DNS", vi: "Đang chờ DNS"));
    let started = r.now();
    loop {
        r.sleep(POLL);
        forget_cached(r);
        let wrong = wrong_hosts(r, hosts, here);
        if wrong.is_empty() {
            ui.step_ok(step, "");
            return wrong;
        }
        if r.now().duration_since(started).unsigned_abs() >= WAIT {
            ui.step_fail(step, &names(&wrong).join(", "));
            return wrong;
        }
    }
}

/// Makes this machine forget that a name did not resolve. Not every machine has `resolvectl`,
/// and waiting works without it, only slower.
pub(crate) fn forget_cached(r: &dyn Runner) {
    let _ = r.run(&cmd("resolvectl", &["flush-caches"]));
}

/// The records to make or change, then what is wrong now with each host.
fn show_problems(ui: &mut Ui, wrong: &[Wrong], public: IpAddr, can_ask: bool) {
    let hosts: Vec<&str> = wrong
        .iter()
        .filter(|(_, state)| needs_record(state))
        .map(|(host, _)| host.as_str())
        .collect();
    if !hosts.is_empty() {
        show_records(ui, &hosts, public);
    }
    for (host, state) in wrong {
        explain(ui, host, state, public, can_ask);
    }
}

/// The A record each of `hosts` needs, as a table.
fn show_records(ui: &mut Ui, hosts: &[&str], public: IpAddr) {
    ui.info(&t!(
        en: "These names do not point to this machine yet. Where you bought the domain, create these records, or correct the ones that are there:",
        vi: "Tên miền chưa trỏ về máy này. Vào nơi bạn mua tên miền, tạo các bản ghi sau, hoặc sửa bản ghi đang có:"
    ));
    let (kind, name, value) = (
        t!(en: "Type", vi: "Loại"),
        t!(en: "Name", vi: "Tên"),
        t!(en: "Value", vi: "Giá trị"),
    );
    let width = hosts
        .iter()
        .map(|host| host.len())
        .max()
        .unwrap_or(0)
        .max(name.chars().count());
    ui.info(&format!("  {kind:<5} {name:<width$}  {value}"));
    for host in hosts {
        ui.info(&format!("  {:<5} {host:<width$}  {public}", "A"));
    }
}

/// What is wrong with one host.
fn explain(ui: &mut Ui, host: &str, state: &HostDns, public: IpAddr, can_ask: bool) {
    match state {
        HostDns::Here => {}
        HostDns::Missing => ui.warn(&t!(
            en: "{host} does not resolve yet: Caddy cannot get its certificate until it does",
            vi: "{host} chưa có bản ghi: Caddy chưa lấy được chứng chỉ HTTPS cho đến khi có"
        )),
        HostDns::Elsewhere { wrong, has_right } => {
            let (v4, v6): (Vec<IpAddr>, Vec<IpAddr>) = wrong.iter().partition(|ip| ip.is_ipv4());
            if !v4.is_empty() {
                let list = join_ips(&v4);
                ui.warn(&if *has_right {
                    t!(
                        en: "{host} has the right A record, but an old one is still there: remove the old A record {list}",
                        vi: "{host} đã có bản ghi A đúng, nhưng vẫn còn bản ghi cũ: hãy xóa bản ghi A cũ {list}"
                    )
                } else {
                    t!(
                        en: "{host} points to {list}, not to this machine: change its A record to {public}",
                        vi: "{host} đang trỏ về {list}, không phải máy này: hãy sửa bản ghi A thành {public}"
                    )
                });
            }
            if !v6.is_empty() {
                let list = join_ips(&v6);
                ui.warn(&t!(
                    en: "{host} has an AAAA record to {list}, not to this machine: remove or correct it",
                    vi: "{host} có bản ghi AAAA trỏ về {list}, không phải máy này: hãy xóa hoặc sửa nó"
                ));
            }
        }
        HostDns::HostsFile => ui.warn(&t!(
            en: "{host} leads to this machine only inside this machine, usually because of a line in its own /etc/hosts, so its DNS cannot be checked from here. Remove that line, or check where you bought the domain that the A record is {public}",
            vi: "{host} chỉ trỏ về máy này ở ngay trên máy này, thường do một dòng trong /etc/hosts của máy, nên không kiểm tra được DNS từ đây. Hãy xóa dòng đó, hoặc vào nơi bạn mua tên miền xem bản ghi A có đúng là {public} không"
        )),
        HostDns::Cloudflare if can_ask => ui.warn(&t!(
            en: "{host} goes through Cloudflare's proxy: switch the proxy off in Cloudflare (grey cloud), or choose \"Continue anyway\" when asked",
            vi: "{host} đang đi qua proxy của Cloudflare: hãy tắt proxy trong Cloudflare (đám mây xám), hoặc chọn \"Vẫn tiếp tục\" khi được hỏi"
        )),
        HostDns::Cloudflare => ui.warn(&t!(
            en: "{host} goes through Cloudflare's proxy: switch the proxy off in Cloudflare (grey cloud)",
            vi: "{host} đang đi qua proxy của Cloudflare: hãy tắt proxy trong Cloudflare (đám mây xám)"
        )),
    }
}

fn still_wrong(wrong: &[Wrong], public: IpAddr) -> CtlError {
    let (list, minutes) = (names(wrong).join(", "), WAIT.as_secs() / 60);
    CtlError::Failed(t!(
        en: "DNS is still not right after {minutes} minutes for {list}: these names must point to this machine ({public}). Follow the advice above, then run the command again",
        vi: "sau {minutes} phút, DNS vẫn chưa đúng cho {list}: các tên miền này phải trỏ về máy này ({public}). Hãy làm theo hướng dẫn ở trên, rồi chạy lại lệnh"
    ))
}

fn join_ips(ips: &[IpAddr]) -> String {
    ips.iter()
        .map(IpAddr::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Validate;
    use crate::i18n::{Lang, set};
    use crate::runner::fake::FakeRunner;
    use crate::runner::{HttpResp, Out};
    use crate::ui::{Captured, Mode};

    const HERE: &str = "203.0.113.7";
    const IPIFY: &str = "GET https://api.ipify.org";
    const FLUSH: &str = "resolvectl flush-caches";

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn ips(list: &[&str]) -> Vec<IpAddr> {
        list.iter().map(|s| ip(s)).collect()
    }

    fn elsewhere(wrong: &[&str], has_right: bool) -> HostDns {
        HostDns::Elsewhere {
            wrong: ips(wrong),
            has_right,
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// A machine whose only network card has these addresses.
    fn machine(addresses: &[&str]) -> FakeRunner {
        let r = FakeRunner::new();
        let list: Vec<String> = ["127.0.0.1", "::1"]
            .iter()
            .chain(addresses)
            .map(|a| format!("{{\"local\":\"{a}\"}}"))
            .collect();
        r.on(
            "ip -j addr",
            Out {
                code: 0,
                stdout: format!("[{{\"addr_info\":[{}]}}]", list.join(",")),
                stderr: String::new(),
            },
        );
        r
    }

    fn says(r: &FakeRunner, status: u16, body: &str) {
        r.on_http(
            "https://api.ipify.org",
            Ok(HttpResp {
                status,
                body: body.into(),
                millis: 1,
            }),
        );
    }

    /// Picks the labels that start with these, one after the other.
    struct Pick(Vec<&'static str>);

    impl Ask for Pick {
        fn choose(&mut self, _ui: &mut Ui, _prompt: &str, labels: &[&str]) -> Result<usize> {
            let a = self.0.remove(0);
            Ok(labels.iter().position(|l| l.starts_with(a)).unwrap())
        }

        fn text(&mut self, _: &mut Ui, _: &str, _: Option<&str>, _: Validate) -> Result<String> {
            unreachable!("wait asks for no text")
        }
    }

    /// [`wait`] with these answers, or with nobody to ask when there are none.
    fn waited(
        r: &FakeRunner,
        hosts: &[&str],
        picks: &[&'static str],
        no_prompt: NoPrompt,
    ) -> (Result<DnsOutcome>, Captured) {
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        let mut pick = Pick(picks.to_vec());
        let ask: Option<&mut dyn Ask> = if picks.is_empty() {
            None
        } else {
            Some(&mut pick)
        };
        let res = wait(r, &mut ui, ask, &names(hosts), no_prompt);
        assert!(pick.0.is_empty(), "not asked: {:?}", pick.0);
        (res, cap)
    }

    fn count(r: &FakeRunner, call: &str) -> usize {
        r.calls().iter().filter(|c| *c == call).count()
    }

    /// Seconds on the fake clock since it was made.
    fn seconds(r: &FakeRunner) -> i64 {
        r.now().duration_since(FakeRunner::new().now()).as_secs()
    }

    #[test]
    fn ifconfig_is_read_when_there_is_no_ip_program() {
        let r = FakeRunner::new();
        r.absent("ip");
        r.on(
            "ifconfig",
            Out {
                code: 0,
                stdout: "en0: flags=8863<UP>\n\tinet 203.0.113.7 netmask 0xffffff00\n\
                         \tinet6 fe80::1%en0 prefixlen 64\nlo0: flags=8049\n\
                         \tinet 127.0.0.1 netmask 0xff000000\n"
                    .into(),
                stderr: String::new(),
            },
        );
        assert_eq!(here(&r), ips(&[HERE, "fe80::1", "127.0.0.1"]));
    }

    #[test]
    fn a_name_is_here_only_when_every_address_is() {
        let r = FakeRunner::new();
        let own = ips(&["127.0.0.1", "192.168.1.20", HERE, "2001:db8::7"]);
        let of = |answer: &[&str]| {
            r.on_resolve("blog.example", ips(answer));
            state(&r, "blog.example", &own)
        };
        assert_eq!(of(&[HERE]), HostDns::Here);
        assert_eq!(of(&[HERE, "2001:db8::7"]), HostDns::Here);
        assert_eq!(of(&["192.168.1.20"]), HostDns::Here);
        assert_eq!(of(&[]), HostDns::Missing);
        assert_eq!(
            of(&["198.51.100.9", HERE]),
            elsewhere(&["198.51.100.9"], true)
        );
    }

    #[test]
    fn a_stale_aaaa_record_is_not_here() {
        let r = machine(&[HERE]);
        r.on_resolve("blog.example", ips(&[HERE, "2001:db8::99"]));
        assert_eq!(
            state(&r, "blog.example", &here(&r)),
            elsewhere(&["2001:db8::99"], true)
        );
        let (res, cap) = waited(&r, &["blog.example"], &[], NoPrompt::Skip);
        assert_eq!(res.unwrap(), DnsOutcome::Skipped(names(&["blog.example"])));
        let out = cap.out();
        assert!(out.contains("AAAA record to 2001:db8::99"), "{out}");
        assert!(out.contains("remove or correct"), "{out}");
    }

    /// Whether the table asks for an A record of `host`.
    fn asks_for_record(out: &str, host: &str) -> bool {
        out.lines()
            .any(|l| l.split_whitespace().eq(["A", host, HERE]))
    }

    const OLD: &str = "198.51.100.9";

    #[test]
    fn an_old_record_beside_the_right_one_is_to_be_removed() {
        for (lang, change, remove, again) in [
            (
                Lang::En,
                "change its A record to 203.0.113.7",
                "remove the old A record 198.51.100.9",
                "Check again",
            ),
            (
                Lang::Vi,
                "sửa bản ghi A thành 203.0.113.7",
                "xóa bản ghi A cũ 198.51.100.9",
                "Kiểm tra lại",
            ),
        ] {
            set(lang);
            let r = machine(&[HERE]);
            let mut answers = vec![ips(&[OLD])];
            answers.extend(vec![ips(&[OLD, HERE]); 12]);
            answers.push(ips(&[HERE]));
            r.on_resolve_then("blog.example", answers);
            let (res, cap) = waited(&r, &["blog.example"], &[again], NoPrompt::Fail);
            assert_eq!(res.unwrap(), DnsOutcome::Ready);
            let out = cap.out();
            let (before, after) = out.split_once(remove).expect(&out);
            assert!(before.contains(change), "{out}");
            assert!(asks_for_record(before, "blog.example"), "{out}");
            assert!(!asks_for_record(after, "blog.example"), "{out}");
            assert_eq!(out.matches(change).count(), 1, "{out}");
        }
        set(Lang::En);
    }

    #[test]
    fn the_order_of_the_answers_is_no_change() {
        let r = machine(&[HERE]);
        let (a, b) = (ips(&[OLD, "192.0.2.4"]), ips(&["192.0.2.4", OLD]));
        r.on_resolve_then("blog.example", vec![a.clone(), b.clone(), a, b]);
        let of = || state(&r, "blog.example", &ips(&[HERE]));
        assert_eq!(of(), of());
        let (_, cap) = waited(&r, &["blog.example"], &["Quit"], NoPrompt::Fail);
        let out = cap.out();
        assert_eq!(out.matches("not to this machine").count(), 1, "{out}");
    }

    #[test]
    fn only_records_to_make_or_change_are_listed() {
        let r = machine(&[HERE]);
        let stale = "2001:db8::99";
        r.on_resolve("aaaa.example", ips(&[HERE, stale]));
        r.on_resolve("old.example", ips(&[HERE, OLD]));
        let right = ["aaaa.example", "old.example"];
        let (_, cap) = waited(&r, &right, &["Quit"], NoPrompt::Fail);
        let out = cap.out();
        assert!(!out.contains("Type") && !out.contains("create"), "{out}");
        assert!(out.contains("aaaa.example has an AAAA record"), "{out}");
        // Next to hosts that do need one.
        r.on_resolve("noa.example", ips(&[stale]));
        r.on_resolve("wrong.example", ips(&[OLD]));
        let all = [&right[..], &["noa.example", "wrong.example", "new.example"]].concat();
        let (_, cap) = waited(&r, &all, &["Quit"], NoPrompt::Fail);
        let out = cap.out();
        for host in all {
            assert_eq!(asks_for_record(&out, host), !right.contains(&host), "{out}");
        }
    }

    #[test]
    fn a_name_in_the_hosts_file_is_not_checked() {
        for address in [&["127.0.1.1"][..], &["127.0.0.1", "::1"]] {
            let r = machine(&[HERE]);
            r.on_resolve("blog.example", ips(address));
            let picks = ["Continue anyway"];
            let (res, cap) = waited(&r, &["blog.example"], &picks, NoPrompt::Fail);
            assert_eq!(res.unwrap(), DnsOutcome::Skipped(names(&["blog.example"])));
            let out = cap.out();
            assert!(out.contains("/etc/hosts"), "{out}");
            assert!(!out.contains("points to this machine"), "{out}");
        }
        // A loopback address in a real record does not lead here.
        let r = machine(&[HERE]);
        r.on_resolve("blog.example", ips(&["127.0.0.1", HERE]));
        assert_ne!(state(&r, "blog.example", &here(&r)), HostDns::Here);
        // `.localhost` names are for tests on this machine.
        r.on_resolve("blog.localhost", ips(&["127.0.0.1", "::1"]));
        let (res, _) = waited(&r, &["blog.localhost"], &[], NoPrompt::Fail);
        assert_eq!(res.unwrap(), DnsOutcome::Ready);
    }

    #[test]
    fn a_localhost_name_is_here_also_when_the_system_cannot_resolve_it() {
        let r = FakeRunner::new();
        for host in ["localhost", "blog.localhost"] {
            assert_eq!(state(&r, host, &[]), HostDns::Here, "{host}");
        }
        assert_eq!(state(&r, "blog.notlocalhost", &[]), HostDns::Missing);
    }

    #[test]
    fn cloudflare_is_recognised() {
        let r = machine(&[HERE]);
        r.on_resolve("blog.example", ips(&["104.21.5.6", "2606:4700::6810:1"]));
        assert_eq!(state(&r, "blog.example", &here(&r)), HostDns::Cloudflare);
        let (_, cap) = waited(&r, &["blog.example"], &["Continue"], NoPrompt::Fail);
        let out = cap.out();
        assert!(out.contains("grey cloud"), "{out}");
        assert!(out.contains("Continue anyway"), "{out}");
        // With another wrong address, that one has to go too.
        r.on_resolve("blog.example", ips(&["104.21.5.6", "198.51.100.9"]));
        assert_eq!(
            state(&r, "blog.example", &here(&r)),
            elsewhere(&["104.21.5.6", "198.51.100.9"], false)
        );
    }

    #[test]
    fn a_private_only_machine_asks_for_its_public_address() {
        for own in [
            "10.0.0.5",
            "100.64.3.4",
            "169.254.1.1",
            "192.0.0.2",
            "172.31.0.9",
        ] {
            let r = machine(&[own, "2001:db8::7"]);
            says(&r, 200, "203.0.113.7\n");
            assert!(here(&r).contains(&ip(HERE)), "{own}");
            assert_eq!(count(&r, IPIFY), 1, "{own}");
        }
        // Anything but an address is no answer.
        for (status, body) in [(200, "<html>"), (500, HERE)] {
            let r = machine(&["10.0.0.5"]);
            says(&r, status, body);
            assert_eq!(here(&r), ips(&["127.0.0.1", "::1", "10.0.0.5"]));
        }
    }

    #[test]
    fn a_public_machine_asks_nobody() {
        let r = machine(&["10.0.0.5", HERE]);
        assert!(here(&r).contains(&ip(HERE)));
        assert_eq!(r.calls(), ["ip -j addr"]);
    }

    #[test]
    fn names_that_are_right_do_not_wait() {
        let r = machine(&[HERE]);
        r.on_resolve("blog.example", ips(&[HERE]));
        let (res, cap) = waited(&r, &["blog.example"], &[], NoPrompt::Fail);
        assert_eq!(res.unwrap(), DnsOutcome::Ready);
        assert_eq!(cap.out(), "blog.example points to this machine\n");
        assert_eq!(seconds(&r), 0);
    }

    #[test]
    fn waiting_sees_a_record_that_appears_later() {
        let r = machine(&[HERE]);
        // The local cache may be missing its program.
        r.absent("resolvectl");
        r.on_resolve_then("blog.example", vec![vec![], vec![], ips(&[HERE])]);
        let (res, cap) = waited(&r, &["blog.example"], &[], NoPrompt::Fail);
        assert_eq!(res.unwrap(), DnsOutcome::Ready);
        assert_eq!(seconds(&r), 20);
        assert_eq!(count(&r, FLUSH), 2);
        let record = |l: &str| l.split_whitespace().eq(["A", "blog.example", HERE]);
        assert!(cap.out().lines().any(record), "{}", cap.out());
    }

    #[test]
    fn check_again_waits_two_more_minutes() {
        let r = machine(&[HERE]);
        let picks = ["Check again", "Quit and continue later"];
        let (res, _) = waited(&r, &["blog.example"], &picks, NoPrompt::Fail);
        assert_eq!(res.unwrap(), DnsOutcome::Quit);
        assert_eq!(seconds(&r), 240);
        // It looks at once, not after ten seconds.
        let r = machine(&[HERE]);
        let mut answers = vec![vec![]; 13];
        answers.push(ips(&[HERE]));
        r.on_resolve_then("blog.example", answers);
        let (res, _) = waited(&r, &["blog.example"], &["Check again"], NoPrompt::Fail);
        assert_eq!(res.unwrap(), DnsOutcome::Ready);
        assert_eq!(seconds(&r), 120);
        assert_eq!(count(&r, FLUSH), 13);
    }

    #[test]
    fn a_problem_that_changes_while_waiting_is_shown() {
        let r = machine(&[HERE]);
        r.on_resolve_then("blog.example", vec![vec![], ips(&["104.21.5.6"])]);
        let (_, cap) = waited(&r, &["blog.example"], &["Quit"], NoPrompt::Fail);
        let out = cap.out();
        assert!(out.contains("does not resolve"), "{out}");
        assert!(out.contains("grey cloud"), "{out}");
    }

    #[test]
    fn continue_anyway_names_only_the_wrong_hosts() {
        let r = machine(&[HERE]);
        r.on_resolve("blog.example", ips(&[HERE]));
        r.on_resolve("admin.example", ips(&["198.51.100.9"]));
        let hosts = ["blog.example", "admin.example"];
        let (res, cap) = waited(&r, &hosts, &["Continue anyway"], NoPrompt::Fail);
        assert_eq!(res.unwrap(), DnsOutcome::Skipped(names(&["admin.example"])));
        let record = |l: &str| l.split_whitespace().eq(["A", "blog.example", HERE]);
        assert!(!cap.out().lines().any(record), "{}", cap.out());
    }

    #[test]
    fn nobody_to_ask_fails_after_two_minutes() {
        let r = machine(&[HERE]);
        let (res, _) = waited(&r, &["blog.example"], &[], NoPrompt::Fail);
        match res {
            Err(CtlError::Failed(m)) => assert!(m.contains("blog.example"), "{m}"),
            other => panic!("unexpected: {other:?}"),
        }
        assert!(seconds(&r) >= 120);
        let (res, _) = waited(&r, &["blog.example"], &[], NoPrompt::Skip);
        assert_eq!(res.unwrap(), DnsOutcome::Skipped(names(&["blog.example"])));
    }

    #[test]
    fn an_unknown_own_address_does_not_block() {
        let hosts = ["blog.example", "blog.localhost"];
        let r = FakeRunner::new();
        let (res, cap) = waited(&r, &hosts, &[], NoPrompt::Fail);
        assert_eq!(res.unwrap(), DnsOutcome::Skipped(names(&hosts)));
        assert!(cap.out().starts_with("warning: "), "{}", cap.out());
        // Behind NAT and offline: only names of this machine itself can be checked.
        let r = machine(&["10.0.0.5"]);
        r.on_resolve("blog.example", ips(&["198.51.100.9"]));
        r.on_resolve("blog.localhost", ips(&["127.0.0.1"]));
        let (res, cap) = waited(&r, &hosts, &[], NoPrompt::Fail);
        assert_eq!(res.unwrap(), DnsOutcome::Skipped(names(&["blog.example"])));
        assert!(cap.out().contains("warning: "), "{}", cap.out());
        assert_eq!(seconds(&r), 0);
        // A test on one's own machine needs no public address.
        let (res, _) = waited(&r, &["blog.localhost"], &[], NoPrompt::Fail);
        assert_eq!(res.unwrap(), DnsOutcome::Ready);
    }

    #[test]
    fn dns_help_speaks_vietnamese() {
        set(Lang::Vi);
        let r = machine(&[HERE]);
        r.on_resolve("a.example", ips(&["104.21.5.6"]));
        r.on_resolve("b.example", ips(&["2001:db8::99"]));
        let picks = ["Kiểm tra lại", "Vẫn tiếp tục (blog chưa mở được"];
        let (_, cap) = waited(&r, &["a.example", "b.example"], &picks, NoPrompt::Fail);
        let out = cap.out();
        for words in ["Loại", "đám mây xám", "Vẫn tiếp tục", "xóa hoặc sửa"] {
            assert!(out.contains(words), "{words}: {out}");
        }
        let (res, _) = waited(&r, &["a.example"], &["Thoát, làm tiếp sau"], NoPrompt::Fail);
        assert_eq!(res.unwrap(), DnsOutcome::Quit);
    }
}
