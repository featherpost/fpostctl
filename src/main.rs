//! `fpostctl`: parses arguments and maps results to exit codes; the work is in
//! the library (`fp_ctl`).
//!
//! Exit codes: `0` ok, `1` failed, `2` usage, `10` `update --check` or
//! `upgrade --check` found a newer version. Errors print `error: …`
//! (`lỗi: …` in Vietnamese) on stderr.

use std::process::ExitCode;

use clap::FromArgMatches;
use fp_ctl::cli::{Cli, Command, ConfigCmd};
use fp_ctl::cli_help;
use fp_ctl::commands::update::UpdateOutcome;
use fp_ctl::commands::{
    Ctx, change_host, config, init, menu, remote, restore, rollback, service, status, update,
    upgrade,
};
use fp_ctl::dir::Source;
use fp_ctl::error::{CtlError, Result, exit_code};
use fp_ctl::i18n;
use fp_ctl::runner::SystemRunner;
use fp_ctl::shown;
use fp_ctl::t;
use fp_ctl::ui::{Mode, Ui};

/// Runs the command; the value is the process exit code.
fn run(cli: Cli) -> Result<u8> {
    let mut ui = Ui::new(Mode::detect(cli.json), cli.yes);
    if let Some(host) = &cli.host {
        let argv: Vec<String> = std::env::args().skip(1).collect();
        // The server's own language is what `config language` shows and changes.
        let own = matches!(
            cli.command,
            Some(Command::Config(ConfigCmd::Language { .. }))
        );
        let lang = (!own).then(i18n::lang);
        let code = remote::forward(&SystemRunner, &mut ui, host, &argv, lang)?;
        return Ok(exit_byte(code));
    }
    shown::set(shown::Caller::here());
    // About this program, not about a deployment: no folder is needed.
    if let Some(Command::Upgrade { check, channel }) = cli.command {
        let install = upgrade::Install::current()?;
        let outcome = upgrade::run(
            &SystemRunner,
            &mut ui,
            cli.dry_run,
            &install,
            check,
            channel,
        )?;
        return Ok(update_code(&outcome, check));
    }
    let (dir, source) = fp_ctl::dir::resolve_here(cli.dir);
    shown::work_in(&dir);
    let explicit_dir = source == Source::Flag;
    // `init` says it itself, once it knows the language.
    let init = matches!(cli.command, Some(Command::Init { .. }));
    if ui.mode == Mode::Pretty && !explicit_dir && !init {
        eprintln!(
            "{}",
            t!(
                en: "Deployment folder: {} ({})",
                vi: "Thư mục cài đặt: {} ({})",
                dir.display(),
                source.reason()
            )
        );
    }
    let Some(command) = cli.command else {
        if ui.mode != Mode::Pretty {
            let _ = cli_help::command(i18n::lang()).print_help();
            return Err(CtlError::Usage(t!(
                en: "no command given",
                vi: "chưa nhập lệnh nào"
            )));
        }
        let mut ctx = Ctx {
            dir: dir.clone(),
            r: &SystemRunner,
            ui: &mut ui,
            dry_run: cli.dry_run,
        };
        menu::run(&mut ctx, explicit_dir)?;
        return Ok(0);
    };
    let mut ctx = Ctx {
        dir,
        r: &SystemRunner,
        ui: &mut ui,
        dry_run: cli.dry_run,
    };
    match command {
        Command::Status => status::run(&mut ctx)?,
        Command::Versions => status::versions(&mut ctx)?,
        Command::Logs {
            follow,
            errors,
            since,
            caddy,
            all,
        } => service::logs(&mut ctx, follow, errors, since.as_deref(), caddy, all)?,
        Command::Start => service::start(&mut ctx)?,
        Command::Stop => service::stop(&mut ctx)?,
        Command::Restart => service::restart(&mut ctx)?,
        Command::Run { args } => {
            let code = service::run(&mut ctx, &args)?;
            return Ok(exit_byte(code));
        }
        Command::Snapshot => service::snapshot(&mut ctx)?,
        Command::Snapshots { remove_aside } => service::snapshots(&mut ctx, remove_aside)?,
        Command::Restore {
            snapshot,
            file,
            from,
        } => restore::run(&mut ctx, snapshot, file, from)?,
        Command::Config(ConfigCmd::Check) => config::check(&mut ctx)?,
        Command::Config(ConfigCmd::Portfolio { domain, none }) => {
            config::portfolio(&mut ctx, domain.as_deref(), none)?
        }
        Command::Config(ConfigCmd::Publish {
            addresses,
            none,
            proxy,
            allow_public,
        }) => config::publish(
            &mut ctx,
            &config::PublishArgs {
                addresses,
                none,
                proxy,
                allow_public,
            },
        )?,
        Command::Config(ConfigCmd::Language { lang }) => config::language(&mut ctx, lang)?,
        Command::Init {
            print_proxy_config: true,
            ..
        } => config::print_proxy_config(&mut ctx)?,
        Command::Init { force, .. } => init::run(&mut ctx, force, explicit_dir)?,
        Command::ChangeHost {
            mode,
            public_host,
            admin_host,
            pages_host,
            skip_dns_check,
            replace_caddyfile,
            forget_redirects,
        } => change_host::run(
            &mut ctx,
            &change_host::Args {
                mode,
                public_host,
                admin_host,
                pages_host,
                skip_dns_check,
                replace_caddyfile,
                forget_redirects,
            },
        )?,
        Command::Update {
            check,
            to,
            channel,
            image,
        } => {
            let outcome = update::run(&mut ctx, check, to, channel, image)?;
            return Ok(update_code(&outcome, check));
        }
        Command::Upgrade { .. } => unreachable!("handled above"),
        Command::Rollback => rollback::run(&mut ctx)?,
    }
    Ok(0)
}

/// `update --check` or `upgrade --check` that finds a newer version exits 10; every other
/// outcome is success.
fn update_code(outcome: &UpdateOutcome, check: bool) -> u8 {
    match outcome {
        UpdateOutcome::Available(_) if check => 10,
        _ => 0,
    }
}

/// A child's exit code as a process exit code.
fn exit_byte(code: i32) -> u8 {
    if code < 0 { 1 } else { code.min(255) as u8 }
}

/// The arguments, or the exit clap makes for `--help`, `--version` and a usage error, with
/// the help and the explaining sentence in the chosen language.
fn parse() -> Cli {
    let lang = i18n::lang();
    let matches = cli_help::command(lang)
        .try_get_matches()
        .unwrap_or_else(|err| {
            let sentence = cli_help::explain(lang, err.kind());
            if !sentence.is_empty() {
                eprintln!("{sentence}");
            }
            err.exit()
        });
    Cli::from_arg_matches(&matches).unwrap_or_else(|err| err.exit())
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    i18n::set(i18n::for_argv(&argv));
    let cli = parse();
    match run(cli) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            let said = t!(en: "error: {err}", vi: "lỗi: {err}");
            eprintln!("{}", fp_ctl::ui::printable(&said));
            ExitCode::from(exit_code(&err))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{UpdateOutcome, exit_byte, update_code};

    #[test]
    fn update_check_with_a_newer_version_exits_10() {
        let available = UpdateOutcome::Available("0.4.3".into());
        assert_eq!(update_code(&available, true), 10);
        assert_eq!(update_code(&available, false), 0);
        assert_eq!(update_code(&UpdateOutcome::UpToDate, true), 0);
        assert_eq!(
            update_code(&UpdateOutcome::Updated("0.4.3".into()), false),
            0
        );
    }

    #[test]
    fn child_codes_map_to_exit_bytes() {
        assert_eq!(exit_byte(-1), 1);
        assert_eq!(exit_byte(0), 0);
        assert_eq!(exit_byte(3), 3);
        assert_eq!(exit_byte(300), 255);
    }
}
