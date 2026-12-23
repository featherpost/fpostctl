//! Step 2 of `init`: Docker, and for the bundled Caddy the ports and DNS.

use std::net::IpAddr;

use super::ask::answer_hosts;
use crate::commands::Ctx;
use crate::docker::{Compose, Health};
use crate::error::{CtlError, Result};
use crate::runner::cmd;
use crate::state::InitAnswers;
use crate::types::Proxy;

/// Step 2: Docker, then for the bundled Caddy the ports and DNS.
pub(super) fn checks(ctx: &mut Ctx, answers: &InitAnswers) -> Result<()> {
    let step = ctx.ui.step_start("Checking Docker");
    if let Err(err) = Compose::new(ctx.r, &ctx.dir).check_available() {
        ctx.ui.step_fail(step, "");
        return Err(err);
    }
    let info = ctx
        .r
        .run(&cmd("docker", &["info", "--format", "{{.ServerVersion}}"]));
    if !matches!(info, Ok(ref o) if o.code == 0) {
        ctx.ui.step_fail(step, "");
        return Err(CtlError::Failed(
            "Docker is installed but this user cannot use it: add yourself to the docker group \
             (sudo usermod -aG docker $USER), then log in again"
                .into(),
        ));
    }
    ctx.ui.step_ok(step, "");
    if answers.proxy == Proxy::None {
        return Ok(());
    }
    check_ports(ctx)?;
    check_dns(ctx, &answer_hosts(answers));
    Ok(())
}

/// The ports 80 and 443 in `ss -ltnH` output, in the order seen.
pub(super) fn busy_ports(ss: &str) -> Vec<u16> {
    let mut out = Vec::new();
    for line in ss.lines() {
        let Some(local) = line.split_whitespace().nth(3) else {
            continue;
        };
        let port = local.rsplit(':').next().and_then(|p| p.parse::<u16>().ok());
        if let Some(p @ (80 | 443)) = port
            && !out.contains(&p)
        {
            out.push(p);
        }
    }
    out
}

/// The ports 80 and 443 listening in `lsof -nP -iTCP:80 -iTCP:443 -sTCP:LISTEN` output (on a
/// Mac, which has no `ss`).
fn busy_ports_lsof(text: &str) -> Vec<u16> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let Some(name) = line.split_whitespace().rev().nth(1) else {
            continue;
        };
        for p in [80, 443] {
            if name.ends_with(&format!(":{p}")) && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

fn check_ports(ctx: &mut Ctx) -> Result<()> {
    let lsof = || {
        ctx.r.run(&cmd(
            "lsof",
            &["-nP", "-iTCP:80", "-iTCP:443", "-sTCP:LISTEN"],
        ))
    };
    let busy = match ctx.r.run(&cmd("ss", &["-ltnH"])) {
        Ok(out) if out.code == 0 => busy_ports(&out.stdout),
        // lsof exits 1 with nothing printed when no port matches.
        _ => match lsof() {
            Ok(out) if out.code == 0 || (out.code == 1 && out.stdout.trim().is_empty()) => {
                busy_ports_lsof(&out.stdout)
            }
            _ => {
                ctx.ui.warn(
                    "cannot tell whether ports 80 and 443 are free (`ss -ltnH` and `lsof` failed)",
                );
                return Ok(());
            }
        },
    };
    if busy.is_empty() {
        ctx.ui.info("Ports 80 and 443 are free");
        return Ok(());
    }
    // A run that stopped after starting the containers holds the ports with its own Caddy.
    let ours = matches!(
        Compose::new(ctx.r, &ctx.dir).health("caddy"),
        Ok(Health::Healthy | Health::Starting | Health::Unhealthy | Health::Restarting)
    );
    if ours {
        ctx.ui
            .info("Ports 80 and 443 are used by this deployment's Caddy");
        return Ok(());
    }
    let list: Vec<String> = busy.iter().map(u16::to_string).collect();
    Err(CtlError::Failed(format!(
        "port {} already in use: the bundled Caddy needs 80 and 443. Stop the program that \
         uses {}, or choose the proxy `None` and keep your own reverse proxy",
        list.join(" and "),
        if busy.len() == 1 { "it" } else { "them" }
    )))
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
fn machine_addresses(ctx: &Ctx) -> Option<Vec<IpAddr>> {
    let out = ctx.r.run(&cmd("ip", &["-j", "addr"])).ok();
    let Some(out) = out.filter(|o| o.code == 0) else {
        let out = ctx.r.run(&cmd("ifconfig", &[])).ok()?;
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

fn join_ips(ips: &[IpAddr]) -> String {
    ips.iter()
        .map(IpAddr::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Warnings only: behind NAT the machine does not know its public address.
fn check_dns(ctx: &mut Ctx, hosts: &[String]) {
    let Some(here) = machine_addresses(ctx) else {
        ctx.ui
            .warn("cannot read this machine's addresses (`ip -j addr` and `ifconfig` failed): DNS not checked");
        return;
    };
    for host in hosts {
        let ips = ctx.r.resolve(host);
        if ips.is_empty() {
            ctx.ui.warn(&format!(
                "{host} does not resolve yet: Caddy cannot get its certificate until it does"
            ));
        } else if ips.iter().any(|ip| here.contains(ip)) {
            ctx.ui.info(&format!("{host} points to this machine"));
        } else {
            ctx.ui.warn(&format!(
                "{host} points to {}, not to this machine ({}); fine if it is behind NAT",
                join_ips(&ips),
                join_ips(&here)
            ));
        }
    }
}

#[cfg(test)]
mod mac_tests {
    #[test]
    fn lsof_and_ifconfig_are_read() {
        let lsof = "COMMAND   PID USER   FD   TYPE DEVICE SIZE/OFF NODE NAME\n\
                    limactl  1234 me   12u  IPv4 0x1      0t0  TCP *:443 (LISTEN)\n\
                    limactl  1234 me   13u  IPv6 0x2      0t0  TCP [::1]:8080 (LISTEN)\n";
        assert_eq!(super::busy_ports_lsof(lsof), [443]);
        let ifc = "en0: flags=8863<UP>\n\tinet 192.168.1.20 netmask 0xffffff00\n\
                   \tinet6 fe80::1%en0 prefixlen 64\nlo0: flags=8049\n\tinet 127.0.0.1 netmask 0xff000000\n";
        let got: Vec<String> = super::ifconfig_addresses(ifc)
            .iter()
            .map(|i| i.to_string())
            .collect();
        assert_eq!(got, ["192.168.1.20", "fe80::1", "127.0.0.1"]);
    }
}
