//! The command line surface: version, usage errors and argument parsing.

use std::path::PathBuf;
use std::process::Command as Process;

use clap::Parser;
use fp_ctl::cli::{Cli, Command, ConfigCmd};
use fp_ctl::i18n::Lang;
use fp_ctl::types::{Channel, DeployMode, Proxy};

fn parse(args: &[&str]) -> Cli {
    Cli::try_parse_from(std::iter::once("fpostctl").chain(args.iter().copied())).unwrap()
}

/// The built binary, in English whatever the machine's locale.
fn fpostctl() -> Process {
    let program = PathBuf::from(env!("CARGO_BIN_EXE_fpostctl"));
    // Installed, as the name leads to it.
    let before = std::env::var_os("PATH").unwrap_or_default();
    let folders = std::iter::once(program.parent().unwrap().to_path_buf())
        .chain(std::env::split_paths(&before));
    let path = std::env::join_paths(folders).unwrap();
    let mut command = Process::new(program);
    command.env("FPOSTCTL_LANG", "en").env("PATH", path);
    command
}

#[test]
fn errors_are_marked_in_the_chosen_language() {
    let out = fpostctl().env("FPOSTCTL_LANG", "vi").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("lỗi: "), "{err}");
}

#[test]
fn version_flag_prints_version() {
    let out = fpostctl().arg("--version").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("fpostctl 0.1.0"));
}

#[test]
fn unknown_command_exits_2() {
    let out = fpostctl().arg("frobnicate").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn no_command_without_tty_prints_help_exit_2() {
    let out = fpostctl().output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Usage:"));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("error: "));
}

#[test]
fn host_starting_with_a_dash_is_usage() {
    let out = fpostctl()
        .args(["--host=-oProxyCommand=x", "status"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn rollback_and_update_without_a_deployment_are_usage() {
    let dir = std::env::temp_dir().join(format!("fpostctl-none-{}", std::process::id()));
    for args in [&["rollback"][..], &["update", "--check"][..]] {
        let out = fpostctl()
            .arg("--dir")
            .arg(&dir)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("run fpostctl init"), "{err}");
    }
}

#[test]
fn upgrade_parses() {
    match parse(&["upgrade", "--check", "--channel", "rc"]).command {
        Some(Command::Upgrade { check, channel }) => {
            assert!(check);
            assert_eq!(channel, Some(Channel::Rc));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn update_check_and_to_parse() {
    let cli = parse(&["update", "--to", "0.4.1", "--dry-run"]);
    assert!(cli.dry_run);
    match cli.command {
        Some(Command::Update {
            check,
            to,
            channel,
            image,
        }) => {
            assert!(!check);
            assert_eq!(to.as_deref(), Some("0.4.1"));
            assert_eq!(channel, None);
            assert_eq!(image, None);
        }
        _ => panic!("not update"),
    }
    let cli = parse(&["update", "--check", "--channel", "rc"]);
    match cli.command {
        Some(Command::Update { check, channel, .. }) => {
            assert!(check);
            assert_eq!(channel, Some(Channel::Rc));
        }
        _ => panic!("not update"),
    }
}

#[test]
fn change_host_parses() {
    let args = [
        "change-host",
        "--mode",
        "split",
        "--public-host",
        "a.test",
        "--admin-host=b.test",
        "--pages-host",
        "c.test",
        "--skip-dns-check",
        "--replace-caddyfile",
        "--forget-redirects",
    ];
    match parse(&args).command {
        Some(Command::ChangeHost {
            mode,
            public_host,
            admin_host,
            pages_host,
            skip_dns_check,
            replace_caddyfile,
            forget_redirects,
        }) => {
            assert_eq!(mode, Some(DeployMode::Split));
            assert_eq!(public_host.as_deref(), Some("a.test"));
            assert_eq!(admin_host.as_deref(), Some("b.test"));
            assert_eq!(pages_host.as_deref(), Some("c.test"));
            assert!(skip_dns_check && replace_caddyfile && forget_redirects);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn run_takes_trailing_args() {
    let cli = parse(&["run", "--", "create-admin", "--username", "a"]);
    match cli.command {
        Some(Command::Run { args }) => assert_eq!(args, ["create-admin", "--username", "a"]),
        _ => panic!("not run"),
    }
}

#[test]
fn global_flags_and_defaults() {
    let cli = parse(&["status"]);
    assert_eq!(cli.dir, None);
    assert_eq!(cli.host, None);
    assert!(!cli.dry_run && !cli.json && !cli.yes);
    let cli = parse(&[
        "--dir", "/x", "--host", "me@h", "--json", "--yes", "restart",
    ]);
    assert_eq!(cli.dir, Some(PathBuf::from("/x")));
    assert_eq!(cli.host.as_deref(), Some("me@h"));
    assert!(cli.json && cli.yes);
    assert!(matches!(cli.command, Some(Command::Restart)));
}

#[test]
fn other_commands_parse() {
    assert!(matches!(
        parse(&["config", "check"]).command,
        Some(Command::Config(ConfigCmd::Check))
    ));
    assert!(matches!(
        parse(&["init", "--force", "--print-proxy-config"]).command,
        Some(Command::Init {
            force: true,
            print_proxy_config: true
        })
    ));
    for (args, want) in [
        (&["config", "language"][..], None),
        (&["config", "language", "vi"], Some(Lang::Vi)),
        (&["config", "language", "en"], Some(Lang::En)),
    ] {
        match parse(args).command {
            Some(Command::Config(ConfigCmd::Language { lang })) => assert_eq!(lang, want),
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(Cli::try_parse_from(["fpostctl", "config", "language", "fr"]).is_err());
    match parse(&["logs", "-f", "--errors", "--since", "1h", "--caddy"]).command {
        Some(Command::Logs {
            follow,
            errors,
            since,
            caddy,
            all,
        }) => {
            assert!(!all);
            assert!(follow && errors && caddy);
            assert_eq!(since.as_deref(), Some("1h"));
        }
        _ => panic!("not logs"),
    }
    match parse(&["restore", "--file", "a.tgz", "--from", "h"]).command {
        Some(Command::Restore {
            snapshot,
            file,
            from,
        }) => {
            assert_eq!(snapshot, None);
            assert_eq!(file, Some(PathBuf::from("a.tgz")));
            assert_eq!(from.as_deref(), Some("h"));
        }
        _ => panic!("not restore"),
    }
    assert!(parse(&[]).command.is_none());
}

#[test]
fn enums_are_lowercase_in_serde() {
    use clap::ValueEnum;

    fn names<T: ValueEnum + serde::Serialize>(items: &[(T, &str)]) {
        for (value, want) in items {
            let cli_name = value.to_possible_value().unwrap();
            assert_eq!(cli_name.get_name(), *want);
            assert_eq!(serde_json::to_string(value).unwrap(), format!("\"{want}\""));
        }
    }
    names(&[(Channel::Stable, "stable"), (Channel::Rc, "rc")]);
    names(&[(DeployMode::Split, "split"), (DeployMode::Single, "single")]);
    names(&[(Proxy::Caddy, "caddy"), (Proxy::None, "none")]);
}

#[test]
fn status_without_a_deployment_is_usage() {
    let tmp = tempfile::tempdir().unwrap();
    let out = fpostctl()
        .args(["status", "--dir"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("fpostctl init"));
}

#[test]
fn init_without_a_terminal_is_usage_and_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let out = fpostctl()
        .args(["init", "--dir"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("init needs a terminal"));
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[test]
fn the_folder_comes_from_fpostctl_dir_without_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let out = fpostctl()
        .env("FPOSTCTL_DIR", tmp.path())
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!("no deployment in {}", tmp.path().display())),
        "{err}"
    );
}

/// The folder's file cannot give the language then, so the locale does.
#[test]
fn an_unreadable_fpostctl_toml_is_reported_in_the_language_of_the_locale() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fpostctl.toml"), "half").unwrap();
    let out = fpostctl()
        .env_remove("FPOSTCTL_LANG")
        .env("LC_ALL", "vi_VN.UTF-8")
        .args(["status", "--dir"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("lỗi: không đọc được "), "{err}");
}

#[test]
fn config_language_changes_the_language_of_the_next_command() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("fpostctl.toml"),
        "proxy = \"caddy\"\nmode = \"single\"\nchannel = \"stable\"\n\n[state]\nversion = \"0.4.1\"\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = fpostctl()
            .env_remove("FPOSTCTL_LANG")
            .env("LC_ALL", "C")
            .args(args)
            .arg("--dir")
            .arg(tmp.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(run(&["config", "language"]).contains("English"));
    assert!(run(&["config", "language", "vi"]).contains("tiếng Việt"));
    assert!(run(&["config", "language"]).contains("Muốn đổi"));
}

#[test]
fn help_is_vietnamese_when_asked() {
    let out = fpostctl()
        .env("FPOSTCTL_LANG", "vi")
        .arg("--help")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("Đổi tên miền"), "{help}");
    assert!(help.contains("Cách dùng:"), "{help}");
}

#[test]
fn an_argument_error_is_explained_before_claps_own_text() {
    let out = fpostctl()
        .env("FPOSTCTL_LANG", "vi")
        .arg("nope")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("Không có lệnh này.\nerror: "), "{err}");

    let english = fpostctl().arg("nope").output().unwrap();
    let english = String::from_utf8_lossy(&english.stderr);
    assert!(english.starts_with("error: "), "{english}");
    assert!(err.ends_with(&*english), "{err}");
}
