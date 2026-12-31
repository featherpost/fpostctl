//! Step 2 of `init`: for the bundled Caddy, the ports and DNS.

use super::ask::answer_hosts;
use crate::commands::{Ask, Ctx};
use crate::dns::{self, DnsOutcome, NoPrompt};
use crate::docker::{Compose, Health};
use crate::error::{CtlError, Result};
use crate::runner::cmd;
use crate::shown;
use crate::state::InitAnswers;
use crate::types::Proxy;

/// Step 2: for the bundled Caddy, the ports, then waiting for DNS.
pub(super) fn checks(
    ctx: &mut Ctx,
    ask: &mut dyn Ask,
    answers: &InitAnswers,
) -> Result<DnsOutcome> {
    if answers.proxy == Proxy::None {
        return Ok(DnsOutcome::Ready);
    }
    check_ports(ctx)?;
    let hosts = answer_hosts(answers);
    dns::wait(ctx.r, ctx.ui, Some(ask), &hosts, NoPrompt::Fail)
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
                ctx.ui.warn(&t!(
                    en: "cannot tell whether ports 80 and 443 are free (`ss -ltnH` and `lsof` failed)",
                    vi: "không biết cổng 80 và 443 còn trống không (`ss -ltnH` và `lsof` đều lỗi)"
                ));
                return Ok(());
            }
        },
    };
    if busy.is_empty() {
        ctx.ui.info(&t!(
            en: "Ports 80 and 443 are free",
            vi: "Cổng 80 và 443 còn trống"
        ));
        return Ok(());
    }
    // A run that stopped after starting the containers holds the ports with its own Caddy.
    let ours = matches!(
        Compose::new(ctx.r, &ctx.dir).health("caddy"),
        Ok(Health::Healthy | Health::Starting | Health::Unhealthy | Health::Restarting)
    );
    if ours {
        ctx.ui.info(&t!(
            en: "Ports 80 and 443 are used by this deployment's Caddy",
            vi: "Cổng 80 và 443 đang do Caddy của chính blog này dùng"
        ));
        return Ok(());
    }
    let first = busy[0];
    Err(CtlError::Failed(match busy.get(1) {
        None => t!(
            en: "port {first} already in use: the bundled Caddy needs 80 and 443. Stop the program that uses it, then run `{init}` again. If it is your own reverse proxy and you want to keep it, run `{init}` again and choose `Start over`, then `Custom`, then `None` for the reverse proxy",
            vi: "cổng {first} đang có chương trình khác dùng: Caddy kèm sẵn cần cổng 80 và 443. Hãy tắt chương trình đó rồi chạy lại `{init}`. Nếu đó là reverse proxy của bạn và bạn muốn giữ nó, hãy chạy lại `{init}` rồi chọn `Làm lại từ đầu`, `Tùy chỉnh`, và `Không dùng Caddy` ở câu hỏi về reverse proxy",
            init = shown::command("init")
        ),
        Some(second) => t!(
            en: "port {first} and {second} already in use: the bundled Caddy needs 80 and 443. Stop the program that uses them, then run `{init}` again. If it is your own reverse proxy and you want to keep it, run `{init}` again and choose `Start over`, then `Custom`, then `None` for the reverse proxy",
            vi: "cổng {first} và {second} đang có chương trình khác dùng: Caddy kèm sẵn cần cổng 80 và 443. Hãy tắt chương trình đó rồi chạy lại `{init}`. Nếu đó là reverse proxy của bạn và bạn muốn giữ nó, hãy chạy lại `{init}` rồi chọn `Làm lại từ đầu`, `Tùy chỉnh`, và `Không dùng Caddy` ở câu hỏi về reverse proxy",
            init = shown::command("init")
        ),
    }))
}

#[cfg(test)]
mod mac_tests {
    #[test]
    fn lsof_is_read() {
        let lsof = "COMMAND   PID USER   FD   TYPE DEVICE SIZE/OFF NODE NAME\n\
                    limactl  1234 me   12u  IPv4 0x1      0t0  TCP *:443 (LISTEN)\n\
                    limactl  1234 me   13u  IPv6 0x2      0t0  TCP [::1]:8080 (LISTEN)\n";
        assert_eq!(super::busy_ports_lsof(lsof), [443]);
    }
}
