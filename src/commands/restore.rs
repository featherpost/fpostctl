//! `restore`: put back a local snapshot, an off-site backup or an export zip.

use std::path::{Path, PathBuf};

use super::{Ctx, data_path, read_env, rollback};
use crate::docker::{APP, Compose};
use crate::envfile::EnvFile;
use crate::error::{CtlError, Result};
use crate::runner::Cmd;
use crate::snapshot::{self, Fallback, Snapshot};
use crate::state;
use crate::ui::Ui;

/// Where an export zip is mounted in the container.
const IMPORT_DIR: &str = "/import";
/// The places an off-site backup can be fetched from.
const OFFSITE: [&str; 2] = ["drive", "s3"];

/// Where the data comes from.
enum Source {
    Snapshot(Snapshot),
    /// `--from drive|s3`.
    Offsite(String),
    /// An existing export zip.
    Zip(PathBuf),
}

/// The choices of the menu.
#[derive(Clone)]
enum Choice {
    Snapshot(String),
    Offsite,
    Zip,
}

pub fn run(
    ctx: &mut Ctx,
    snapshot: Option<String>,
    file: Option<PathBuf>,
    from: Option<String>,
) -> Result<()> {
    let given = [snapshot.is_some(), file.is_some(), from.is_some()];
    // `--from` with `--file` would be two sources; a snapshot name excludes both.
    if given[0] && (given[1] || given[2]) || given[1] && given[2] {
        return Err(CtlError::Usage(
            "give one of a snapshot name, --file or --from".into(),
        ));
    }
    if let Some(f) = &from {
        check_from(f)?;
    }
    let file = file.map(|f| existing_file(&f)).transpose()?;
    state::require(&ctx.dir)?;
    state::refuse_unfinished_change(&ctx.dir)?;

    let source = match (snapshot, file, from) {
        (Some(name), _, _) => Source::Snapshot(find_snapshot(&ctx.dir, &name)?),
        (_, Some(f), _) => Source::Zip(f),
        (_, _, Some(from)) => Source::Offsite(from),
        _ => choose(ctx)?,
    };
    match source {
        Source::Snapshot(snap) => local(ctx, &snap),
        other => remote(ctx, &other),
    }
}

fn check_from(from: &str) -> Result<()> {
    if OFFSITE.contains(&from) {
        Ok(())
    } else {
        Err(CtlError::Usage(format!(
            "--from must be drive or s3, not {from}"
        )))
    }
}

/// An absolute path to a file that exists.
fn existing_file(path: &Path) -> Result<PathBuf> {
    if !path.is_file() {
        return Err(CtlError::Usage(format!("{} is not a file", path.display())));
    }
    std::path::absolute(path).map_err(CtlError::from)
}

fn find_snapshot(dir: &Path, name: &str) -> Result<Snapshot> {
    snapshot::list(dir)?
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| {
            CtlError::Failed(format!(
                "no snapshot named {name}; `fpostctl snapshots` lists them"
            ))
        })
}

/// No argument: ask. Refused when there is no terminal.
fn choose(ctx: &mut Ctx) -> Result<Source> {
    let mut items: Vec<(Choice, String)> = snapshot::list(&ctx.dir)?
        .into_iter()
        .map(|s| {
            (
                Choice::Snapshot(s.name.clone()),
                format!("Snapshot {}", pretty_time(&s.name)),
            )
        })
        .collect();
    items.push((Choice::Offsite, "An off-site backup (Drive or S3)".into()));
    items.push((Choice::Zip, "An export zip".into()));
    match ctx.ui.select("Restore from", &items)? {
        Choice::Snapshot(name) => Ok(Source::Snapshot(find_snapshot(&ctx.dir, &name)?)),
        Choice::Offsite => {
            let places: Vec<(String, String)> = [("drive", "Google Drive"), ("s3", "S3")]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            Ok(Source::Offsite(
                ctx.ui.select("Which off-site backup", &places)?,
            ))
        }
        Choice::Zip => {
            let path = ctx.ui.input("Path of the export zip", None, |s| {
                if s.trim().is_empty() {
                    Err("enter a path".into())
                } else {
                    Ok(())
                }
            })?;
            Ok(Source::Zip(existing_file(Path::new(path.trim()))?))
        }
    }
}

/// `2026-12-01 09:30:00` from `20261201-093000-manual`; the name itself if it does not parse.
pub(crate) fn pretty_time(name: &str) -> String {
    let b = name.as_bytes();
    let ok = name.len() >= 15
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'-'
        && b[9..15].iter().all(u8::is_ascii_digit);
    if !ok {
        return name.to_string();
    }
    let reason = name.get(16..).unwrap_or("");
    format!(
        "{}-{}-{} {}:{}:{} UTC ({reason})",
        &name[..4],
        &name[4..6],
        &name[6..8],
        &name[9..11],
        &name[11..13],
        &name[13..15]
    )
}

fn local(ctx: &mut Ctx, snap: &Snapshot) -> Result<()> {
    local_with(ctx, snap, &mut |ui, q| ui.confirm(q, false))
}

/// `local` with the confirmation injected, so tests can read and answer it.
fn local_with(
    ctx: &mut Ctx,
    snap: &Snapshot,
    confirm: &mut dyn FnMut(&mut Ui, &str) -> Result<bool>,
) -> Result<()> {
    if ctx.dry_run {
        let data = data_path(&read_env(&ctx.dir)?, &ctx.dir);
        let mode = state::require(&ctx.dir)?.mode;
        ctx.ui.info("dry run: nothing is changed. Would run:");
        let c = Compose::new(ctx.r, &ctx.dir);
        for l in rollback::put_back_plan(&c, &data, snap, &ctx.dir, mode)? {
            ctx.ui.info(&format!("  {l}"));
        }
        return Ok(());
    }
    let saved =
        EnvFile::parse(&std::fs::read_to_string(snap.path.join("config/.env")).unwrap_or_default());
    let version = saved.get("FEATHERPOST_VERSION").filter(|v| !v.is_empty());
    let time = pretty_time(&snap.name);
    let time = time.split_once(" (").map_or(time.as_str(), |(t, _)| t);
    let label = version.clone().unwrap_or_else(|| snap.name.clone());
    let question = format!(
        "Restore the snapshot of {time}? .env, docker-compose.yml and the Caddyfile go back to \
         how they were at {time}{}. Everything written since then (posts, images, settings) \
         will be lost.",
        version
            .map(|v| format!(" (version {v})"))
            .unwrap_or_default()
    );
    if !confirm(ctx.ui, &question)? {
        ctx.ui.info("Nothing restored.");
        return Ok(());
    }
    let bad = rollback::put_back_snapshot(
        ctx,
        snap,
        &label,
        rollback::After::Restore,
        Fallback::Current,
    )?;
    if let Some(bad) = bad {
        ctx.ui.warn(&format!("the app is healthy again, but {bad}"));
    }
    ctx.ui.outro_ok(&format!("Restored snapshot {}", snap.name));
    Ok(())
}

/// The `fpost restore` arguments that name the source.
fn source_args(source: &Source) -> (Option<PathBuf>, Vec<String>) {
    match source {
        Source::Offsite(from) => (None, vec!["--from".into(), from.clone()]),
        Source::Zip(path) => {
            let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (
                Some(parent),
                vec!["--file".into(), format!("{IMPORT_DIR}/{name}")],
            )
        }
        Source::Snapshot(_) => (None, Vec::new()),
    }
}

/// `docker compose run --rm [-v <dir>:/import:ro] featherpost restore <flags…> <source…>`.
fn restore_cmd(c: &Compose, mount: &Option<PathBuf>, flags: &[&str], src: &[String]) -> Cmd {
    let volume = mount
        .as_ref()
        .map(|m| format!("{}:{IMPORT_DIR}:ro", m.display()));
    let mut rest: Vec<&str> = vec!["run", "--rm"];
    if let Some(v) = &volume {
        rest.extend(["-v", v]);
    }
    rest.extend([APP, "restore"]);
    rest.extend(flags);
    rest.extend(src.iter().map(String::as_str));
    c.cmd(&rest)
}

/// An off-site backup or an export zip: the server's own restore does the work.
fn remote(ctx: &mut Ctx, source: &Source) -> Result<()> {
    remote_with(ctx, source, &mut |ui| {
        ui.confirm(
            "This replaces the blog's data with the backup. The current data is kept in pre-restore-<time> inside the data folder.",
            false,
        )
    })
}

/// `remote` with the confirmation injected, so tests can decline or fail it.
fn remote_with(
    ctx: &mut Ctx,
    source: &Source,
    confirm: &mut dyn FnMut(&mut Ui) -> Result<bool>,
) -> Result<()> {
    let c = Compose::new(ctx.r, &ctx.dir);
    let (mount, src) = source_args(source);
    let check = restore_cmd(&c, &mount, &["--check"], &src);
    let real = restore_cmd(&c, &mount, &["--force"], &src);
    if ctx.dry_run {
        ctx.ui.info("dry run: nothing is changed. Would run:");
        for l in [
            c.cmd(&["stop", APP]).line(),
            check.line(),
            real.line(),
            c.cmd(&["start", APP]).line(),
            format!("wait until {APP} is healthy"),
        ] {
            ctx.ui.info(&format!("  {l}"));
        }
        return Ok(());
    }

    // Fail on a missing confirmation before anything is stopped.
    ctx.ui.require_confirmable()?;

    if let Err(e) = c.stop(APP) {
        let state = match c.start(APP) {
            Ok(()) => "the server is running".to_string(),
            Err(_) => "the server may be stopped".to_string(),
        };
        return Err(CtlError::Failed(format!(
            "could not stop the server: {e}; {state}"
        )));
    }
    // The server is down from here; every way out starts it again.
    let again = |c: &Compose| {
        c.start(APP)
            .err()
            .map(|e| format!(" The server could not be started again: {e}"))
            .unwrap_or_default()
    };

    ctx.ui.info("Checking the backup...");
    let code = match c.r.run_attached(&check) {
        Ok(code) => code,
        Err(e) => {
            let extra = again(&c);
            return Err(CtlError::Failed(format!(
                "cannot run the check: {e}.{extra}"
            )));
        }
    };
    if code != 0 {
        let extra = again(&c);
        return Err(CtlError::Failed(format!(
            "the backup check failed (exit {code}); nothing was changed.{extra}"
        )));
    }

    let confirmed = confirm(ctx.ui);
    match confirmed {
        Ok(true) => {}
        Ok(false) => {
            return match c.start(APP) {
                Ok(()) => {
                    ctx.ui.info("Nothing restored.");
                    Ok(())
                }
                Err(e) => Err(CtlError::Failed(format!(
                    "Nothing restored. The server is stopped: could not start it again: {e}"
                ))),
            };
        }
        Err(e) => {
            return Err(match c.start(APP) {
                Ok(()) => e,
                Err(s) => CtlError::Failed(format!(
                    "{e}. The server is stopped: could not start it again: {s}"
                )),
            });
        }
    }

    let code = c.r.run_attached(&real);
    match code {
        Ok(0) => {}
        other => {
            let said = match other {
                Ok(code) => format!("exit {code}"),
                Err(e) => e.to_string(),
            };
            let extra = again(&c);
            return Err(CtlError::Failed(format!(
                "the restore failed ({said}); the data may be partly restored. \
                 pre-restore-* in the data folder holds the previous data.{extra}"
            )));
        }
    }
    if let Err(e) = c.start(APP) {
        return Err(CtlError::Failed(format!(
            "Restored, but the server could not be started: {e}"
        )));
    }
    c.wait_healthy(APP, ctx.ui)?;
    ctx.ui.outro_ok("Restored; the server is running");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testutil::{Rig, deployment};
    use crate::runner::Out;
    use crate::runner::fake::FakeRunner;
    use crate::ui::{Mode, Ui};
    use std::path::Path;

    fn ok(stdout: &str) -> Out {
        Out {
            code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    const HEALTHY: &str =
        "{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"healthy\"}\n";

    fn make_snapshot(dir: &Path, name: &str) {
        let p = dir.join("snapshots").join(name);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("files.tar.gz"), "x").unwrap();
        std::fs::write(p.join("db.tar.gz"), "x").unwrap();
    }

    fn ctx<'a>(dir: &Path, r: &'a FakeRunner, ui: &'a mut Ui) -> Ctx<'a> {
        Ctx {
            dir: dir.to_path_buf(),
            r,
            ui,
            dry_run: false,
        }
    }

    fn healthy_runner(dir: &Path) -> FakeRunner {
        let r = FakeRunner::new();
        r.on(
            &format!("docker compose --project-directory {} ps", dir.display()),
            ok(HEALTHY),
        );
        r
    }

    #[test]
    fn restore_local_by_name_confirms_and_restores() {
        let (_t, dir) = deployment(5);
        make_snapshot(&dir, "20261201-093000-manual");
        let r = healthy_runner(&dir);
        r.on("docker", ok(""));
        // Without a yes the confirm is refused and nothing runs.
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        let err = run(
            &mut ctx(&dir, &r, &mut ui),
            Some("20261201-093000-manual".into()),
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, CtlError::Usage(_)), "{err}");
        assert!(r.calls().is_empty(), "{:?}", r.calls());

        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        run(
            &mut ctx(&dir, &r, &mut ui),
            Some("20261201-093000-manual".into()),
            None,
            None,
        )
        .unwrap();
        let calls = r.calls();
        let has = |p: &str| calls.iter().any(|c| c.contains(p));
        assert!(has(" stop featherpost"), "{calls:?}");
        assert!(has("-before-restore"), "{calls:?}");
        assert!(has(" start featherpost"), "{calls:?}");
    }

    const SNAP: &str = "20261201-093000-manual";

    /// A snapshot taken on 0.4.1 with its configuration, while 0.4.2 runs with a newer one.
    fn versioned_snapshot(dir: &Path) {
        make_snapshot(dir, SNAP);
        let cfg = dir.join("snapshots").join(SNAP).join("config");
        std::fs::create_dir_all(cfg.join("caddy.d")).unwrap();
        let env = format!(
            "PUBLIC_HOST=blog.example\nADMIN_HOST=admin.example\nPAGES_HOST=pages.example\n\
             SESSION_SECRET=old\r\nDATA_PATH={}/data\nFEATHERPOST_VERSION=0.4.1\n",
            dir.display()
        );
        std::fs::write(cfg.join(".env"), env).unwrap();
        std::fs::write(cfg.join("docker-compose.yml"), "compose 0.4.1\n").unwrap();
        std::fs::write(cfg.join("Caddyfile.split"), "caddy 0.4.1\n").unwrap();
        std::fs::write(cfg.join("caddy.d/custom.caddy"), "# old\n").unwrap();
        let mut env = std::fs::read_to_string(dir.join(".env")).unwrap();
        env.push_str("FEATHERPOST_VERSION=0.4.2\n");
        std::fs::write(dir.join(".env"), env).unwrap();
        std::fs::write(dir.join("docker-compose.yml"), "compose 0.4.2\n").unwrap();
        std::fs::write(dir.join("Caddyfile.split"), "caddy 0.4.2\n").unwrap();
        std::fs::create_dir_all(dir.join("caddy.d")).unwrap();
        std::fs::write(dir.join("caddy.d/custom.caddy"), "# mine\n").unwrap();
        let mut file = crate::state::CtlFile::load(dir).unwrap().unwrap();
        let st = file.state.as_mut().unwrap();
        st.previous_version = Some("0.4.1".into());
        st.pending_version = Some("0.4.3".into());
        file.save(dir).unwrap();
    }

    fn rig(dir: &Path) -> Rig {
        let rig = Rig::new(dir);
        rig.on(" ps --all --format json featherpost", ok(HEALTHY));
        rig.fake.on("docker", ok(""));
        for h in ["blog.example", "admin.example", "pages.example"] {
            rig.fake.on_http(
                &format!("https://{h}/healthz"),
                Ok(crate::runner::HttpResp {
                    status: 200,
                    body: String::new(),
                    millis: 9,
                }),
            );
        }
        rig
    }

    fn state(dir: &Path) -> crate::state::RunState {
        crate::state::CtlFile::load(dir)
            .unwrap()
            .unwrap()
            .state
            .unwrap()
    }

    fn local_go(
        dir: &Path,
        r: &Rig,
        confirm: &mut dyn FnMut(&mut Ui, &str) -> Result<bool>,
    ) -> Result<()> {
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let snap = find_snapshot(dir, SNAP).unwrap();
        let mut ctx = Ctx {
            dir: dir.to_path_buf(),
            r,
            ui: &mut ui,
            dry_run: false,
        };
        local_with(&mut ctx, &snap, confirm)
    }

    #[test]
    fn local_restore_recreates_the_container_from_the_snapshot_and_records_its_version() {
        let (_t, dir) = deployment(5);
        versioned_snapshot(&dir);
        let saved = dir.join("snapshots").join(SNAP).join("config");
        let r = rig(&dir);
        let mut question = String::new();
        local_go(&dir, &r, &mut |_, q| {
            question = q.to_string();
            Ok(true)
        })
        .unwrap();
        assert!(
            question.contains(
                ".env, docker-compose.yml and the Caddyfile go back to how they were at \
                 2026-12-01 09:30:00 UTC (version 0.4.1)"
            ),
            "{question}"
        );
        assert!(question.contains("will be lost"), "{question}");
        // The rollback sequence: configuration, container recreated stopped, data, start,
        // the other services, the hosts.
        let labels = r.labels();
        assert_eq!(
            labels,
            [
                "write",
                "recreate",
                "stop",
                "move aside",
                "unpack",
                "start",
                "health",
                "up",
                "host"
            ],
            "{labels:?}"
        );
        for f in [".env", "docker-compose.yml", "Caddyfile.split"] {
            assert_eq!(
                std::fs::read(dir.join(f)).unwrap(),
                std::fs::read(saved.join(f)).unwrap(),
                "{f}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("caddy.d/custom.caddy")).unwrap(),
            "# mine\n"
        );
        let st = state(&dir);
        assert_eq!(st.version, "0.4.1");
        assert_eq!(st.previous_version, None);
        assert_eq!(st.pending_version, None);
    }

    #[test]
    fn declined_local_restore_changes_nothing() {
        let (_t, dir) = deployment(5);
        versioned_snapshot(&dir);
        let before = std::fs::read(dir.join(".env")).unwrap();
        let r = rig(&dir);
        local_go(&dir, &r, &mut |_, _| Ok(false)).unwrap();
        assert!(r.events().is_empty(), "{:?}", r.events());
        assert_eq!(std::fs::read(dir.join(".env")).unwrap(), before);
        assert_eq!(state(&dir).version, "0.4.2");
    }

    #[test]
    fn local_restore_recreate_failure_leaves_data_and_state() {
        let (_t, dir) = deployment(5);
        versioned_snapshot(&dir);
        let r = rig(&dir);
        r.on(
            " up --no-start featherpost",
            Out {
                code: 1,
                stdout: String::new(),
                stderr: "pull access denied".into(),
            },
        );
        let err = local_go(&dir, &r, &mut |_, _| Ok(true)).unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err}");
        let msg = err.to_string();
        assert!(
            msg.contains("restore failed while recreating the app container"),
            "{msg}"
        );
        assert!(msg.contains("data was not touched"), "{msg}");
        let labels = r.labels();
        assert!(!labels.contains(&"stop"), "{labels:?}");
        assert!(!labels.contains(&"move aside"), "{labels:?}");
        let st = state(&dir);
        assert_eq!(st.version, "0.4.2");
        assert_eq!(st.pending_version.as_deref(), Some("0.4.3"));
    }

    #[test]
    fn local_restore_failing_health_keeps_the_state_and_names_both_folders() {
        let (_t, dir) = deployment(5);
        versioned_snapshot(&dir);
        let r = rig(&dir);
        r.replace(
            " ps --all --format json featherpost",
            ok("{\"Service\":\"featherpost\",\"State\":\"running\",\"Health\":\"unhealthy\"}\n"),
        );
        let err = local_go(&dir, &r, &mut |_, _| Ok(true)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Nothing was deleted"), "{msg}");
        assert!(msg.contains("-before-restore"), "{msg}");
        let labels = r.labels();
        assert!(!labels.contains(&"up"), "{labels:?}");
        assert_eq!(state(&dir).version, "0.4.2");
    }

    #[test]
    fn local_restore_unknown_name_fails() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = run(&mut ctx(&dir, &r, &mut ui), Some("nope".into()), None, None).unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err}");
        assert!(r.calls().is_empty());
    }

    #[test]
    fn restore_zip_checks_before_writing() {
        let (_t, dir) = deployment(5);
        let zip = dir.join("export.zip");
        std::fs::write(&zip, "zip").unwrap();
        let r = healthy_runner(&dir);
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        run(&mut ctx(&dir, &r, &mut ui), None, Some(zip), None).unwrap();
        let calls = r.calls();
        let pos = |p: &str| calls.iter().position(|c| c.contains(p)).unwrap();
        let (stop, check, real, start) = (
            pos(" stop featherpost"),
            pos(" restore --check "),
            pos(" restore --force "),
            pos(" start featherpost"),
        );
        assert!(stop < check && check < real && real < start, "{calls:?}");
        assert!(
            calls[check].ends_with(&format!(
                "run --rm -v {}:/import:ro featherpost restore --check --file /import/export.zip",
                dir.display()
            )),
            "{}",
            calls[check]
        );
        assert!(
            calls[real].ends_with("featherpost restore --force --file /import/export.zip"),
            "{}",
            calls[real]
        );
    }

    /// A zip restore where `docker compose run` answers with these exit codes, in order.
    fn zip_run(codes: &[i32]) -> (Vec<String>, Result<()>) {
        let (_t, dir) = deployment(5);
        let zip = dir.join("export.zip");
        std::fs::write(&zip, "zip").unwrap();
        let r = healthy_runner(&dir);
        for code in codes {
            r.on(
                &format!("docker compose --project-directory {} run", dir.display()),
                Out {
                    code: *code,
                    stdout: String::new(),
                    stderr: String::new(),
                },
            );
        }
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let res = run(&mut ctx(&dir, &r, &mut ui), None, Some(zip), None);
        (r.calls(), res)
    }

    #[test]
    fn failed_check_starts_the_app_again_and_writes_nothing() {
        let (calls, res) = zip_run(&[1]);
        let err = res.unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err}");
        assert!(err.to_string().contains("nothing was changed"), "{err}");
        assert!(!calls.iter().any(|c| c.contains("--force")), "{calls:?}");
        assert!(
            calls.last().unwrap().ends_with(" start featherpost"),
            "{calls:?}"
        );
    }

    #[test]
    fn failed_restore_starts_the_app_again_and_names_the_old_data() {
        let (calls, res) = zip_run(&[0, 1]);
        let err = res.unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err}");
        let msg = err.to_string();
        assert!(msg.contains("partly restored"), "{msg}");
        assert!(msg.contains("pre-restore-"), "{msg}");
        assert!(
            calls.iter().any(|c| c.ends_with(" start featherpost")),
            "{calls:?}"
        );
    }

    #[test]
    fn offsite_restore_passes_from() {
        let (_t, dir) = deployment(5);
        let r = healthy_runner(&dir);
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        run(
            &mut ctx(&dir, &r, &mut ui),
            None,
            None,
            Some("drive".into()),
        )
        .unwrap();
        let calls = r.calls();
        let ends = |p: &str| calls.iter().any(|c| c.ends_with(p));
        assert!(
            ends(" run --rm featherpost restore --check --from drive"),
            "{calls:?}"
        );
        assert!(
            ends(" run --rm featherpost restore --force --from drive"),
            "{calls:?}"
        );
    }

    #[test]
    fn bad_arguments_are_usage() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        let env = dir.join(".env");
        let cases: [(Option<String>, Option<PathBuf>, Option<String>); 4] = [
            (None, None, Some("ftp".into())),
            (None, Some(dir.join("missing.zip")), None),
            (Some("a".into()), Some(env.clone()), None),
            (None, Some(env), Some("s3".into())),
        ];
        for (s, f, from) in cases {
            let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
            let err = run(&mut ctx(&dir, &r, &mut ui), s, f, from).unwrap_err();
            assert!(matches!(err, CtlError::Usage(_)), "{err}");
        }
        assert!(r.calls().is_empty(), "{:?}", r.calls());
    }

    #[test]
    fn restore_without_argument_in_plain_is_usage() {
        let (_t, dir) = deployment(5);
        let r = FakeRunner::new();
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        let err = run(&mut ctx(&dir, &r, &mut ui), None, None, None).unwrap_err();
        assert!(matches!(err, CtlError::Usage(_)), "{err}");
        assert!(r.calls().is_empty(), "{:?}", r.calls());
    }

    fn fail_verb(r: &FakeRunner, dir: &Path, verb: &str) {
        r.on(
            &format!(
                "docker compose --project-directory {} {verb}",
                dir.display()
            ),
            Out {
                code: 1,
                stdout: String::new(),
                stderr: "boom".into(),
            },
        );
    }

    fn zip_source(dir: &Path) -> Source {
        let zip = dir.join("export.zip");
        std::fs::write(&zip, "zip").unwrap();
        Source::Zip(zip)
    }

    #[test]
    fn declined_confirm_with_failing_start_says_the_server_is_stopped() {
        let (_t, dir) = deployment(5);
        let r = healthy_runner(&dir);
        fail_verb(&r, &dir, "start");
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let src = zip_source(&dir);
        let err = remote_with(&mut ctx(&dir, &r, &mut ui), &src, &mut |_| Ok(false)).unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err}");
        let msg = err.to_string();
        assert!(msg.contains("Nothing restored"), "{msg}");
        assert!(
            msg.contains("The server is stopped: could not start it again"),
            "{msg}"
        );
    }

    #[test]
    fn declined_confirm_restarts_the_app() {
        let (_t, dir) = deployment(5);
        let r = healthy_runner(&dir);
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let src = zip_source(&dir);
        remote_with(&mut ctx(&dir, &r, &mut ui), &src, &mut |_| Ok(false)).unwrap();
        let calls = r.calls();
        assert!(
            calls.last().unwrap().ends_with(" start featherpost"),
            "{calls:?}"
        );
        assert!(!calls.iter().any(|c| c.contains("--force")), "{calls:?}");
    }

    #[test]
    fn confirm_error_with_failing_start_names_both() {
        let (_t, dir) = deployment(5);
        let r = healthy_runner(&dir);
        fail_verb(&r, &dir, "start");
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let src = zip_source(&dir);
        let err = remote_with(&mut ctx(&dir, &r, &mut ui), &src, &mut |_| {
            Err(CtlError::Failed("prompt broke".into()))
        })
        .unwrap_err();
        assert!(matches!(err, CtlError::Failed(_)), "{err}");
        let msg = err.to_string();
        assert!(msg.contains("prompt broke"), "{msg}");
        assert!(msg.contains("server is stopped"), "{msg}");
    }

    #[test]
    fn non_interactive_without_yes_runs_nothing() {
        let (_t, dir) = deployment(5);
        let r = healthy_runner(&dir);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        let zip = dir.join("export.zip");
        std::fs::write(&zip, "zip").unwrap();
        let err = run(&mut ctx(&dir, &r, &mut ui), None, Some(zip), None).unwrap_err();
        assert!(matches!(err, CtlError::Usage(_)), "{err}");
        assert!(r.calls().is_empty(), "{:?}", r.calls());
    }

    #[test]
    fn failed_stop_tries_to_start_and_says_whether_it_runs() {
        let (_t, dir) = deployment(5);
        let r = healthy_runner(&dir);
        fail_verb(&r, &dir, "stop");
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let src = zip_source(&dir);
        let err = remote_with(&mut ctx(&dir, &r, &mut ui), &src, &mut |_| Ok(true)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("could not stop"), "{msg}");
        assert!(msg.contains("is running"), "{msg}");
        assert!(r.calls().last().unwrap().ends_with(" start featherpost"));

        let r = healthy_runner(&dir);
        fail_verb(&r, &dir, "stop");
        fail_verb(&r, &dir, "start");
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let err = remote_with(&mut ctx(&dir, &r, &mut ui), &src, &mut |_| Ok(true)).unwrap_err();
        assert!(err.to_string().contains("may be stopped"), "{err}");
    }

    #[test]
    fn failed_start_after_restore_says_restored() {
        let (_t, dir) = deployment(5);
        let r = healthy_runner(&dir);
        fail_verb(&r, &dir, "start");
        r.on("docker", ok(""));
        let (mut ui, _cap) = Ui::capture(Mode::Plain, true);
        let src = zip_source(&dir);
        let err = remote_with(&mut ctx(&dir, &r, &mut ui), &src, &mut |_| Ok(true)).unwrap_err();
        assert!(
            err.to_string()
                .contains("Restored, but the server could not be started"),
            "{err}"
        );
    }
}
