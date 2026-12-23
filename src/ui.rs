//! Output for every command: pretty on a terminal, plain lines in pipes, JSON for scripts.

use std::io::{IsTerminal, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use console::style;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use crate::error::{CtlError, Result};

/// How output is written.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Pretty,
    Plain,
    Json,
}

impl Mode {
    /// `Json` with `--json`; `Pretty` on a terminal without `NO_COLOR`; else `Plain`.
    pub fn detect(json: bool) -> Mode {
        if json {
            Mode::Json
        } else if std::io::stdout().is_terminal() && !no_color(std::env::var_os("NO_COLOR")) {
            Mode::Pretty
        } else {
            Mode::Plain
        }
    }
}

/// `NO_COLOR` counts only when set to a non-empty value (no-color.org).
fn no_color(value: Option<std::ffi::OsString>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

/// Handle of a running step.
pub struct StepId {
    name: String,
    spinner: Option<ProgressBar>,
}

/// What a test `Ui` wrote.
pub struct Captured {
    out: Arc<Mutex<Vec<u8>>>,
    err: Arc<Mutex<Vec<u8>>>,
}

impl Captured {
    /// Everything written to stdout.
    pub fn out(&self) -> String {
        String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned()
    }
    /// Everything written to stderr.
    pub fn err(&self) -> String {
        String::from_utf8_lossy(&self.err.lock().unwrap()).into_owned()
    }
}

struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

const NEEDS_CONFIRMATION: &str = "this needs confirmation: add --yes";
const NEEDS_CHOICE: &str = "this needs a choice: pass it as an option";

/// The output channel of a command.
pub struct Ui {
    pub mode: Mode,
    pub yes: bool,
    /// Real terminal streams: spinners, colours and prompts are allowed.
    live: bool,
    out: Box<dyn Write>,
    err: Box<dyn Write>,
}

impl Ui {
    pub fn new(mode: Mode, yes: bool) -> Ui {
        Ui {
            mode,
            yes,
            live: std::io::stdin().is_terminal(),
            out: Box::new(std::io::stdout()),
            err: Box::new(std::io::stderr()),
        }
    }

    /// A `Ui` that writes to memory, for tests. It never prompts and never uses colour.
    pub fn capture(mode: Mode, yes: bool) -> (Ui, Captured) {
        let out = Arc::new(Mutex::new(Vec::new()));
        let err = Arc::new(Mutex::new(Vec::new()));
        let ui = Ui {
            mode,
            yes,
            live: false,
            out: Box::new(Shared(out.clone())),
            err: Box::new(Shared(err.clone())),
        };
        (ui, Captured { out, err })
    }

    fn interactive(&self) -> bool {
        self.mode == Mode::Pretty && self.live
    }

    /// Whether `select`, `input` and `confirm` can ask the operator.
    pub fn can_prompt(&self) -> bool {
        self.interactive()
    }

    /// Where messages go: stdout, except in JSON mode where stdout is for `json()` only.
    fn line(&mut self, text: &str) {
        let w = if self.mode == Mode::Json {
            &mut self.err
        } else {
            &mut self.out
        };
        let _ = writeln!(w, "{text}");
    }

    fn paint(
        &self,
        text: &str,
        f: fn(console::StyledObject<String>) -> console::StyledObject<String>,
    ) -> String {
        if self.live {
            f(style(text.to_string())).to_string()
        } else {
            text.to_string()
        }
    }

    fn pretty(&self) -> bool {
        self.mode == Mode::Pretty
    }

    pub fn intro(&mut self, title: &str) {
        if self.pretty() {
            let head = self.paint(&format!("◆ {title}"), |s| s.bold());
            self.line(&head);
            self.line("│");
        } else {
            self.line(title);
        }
    }

    pub fn info(&mut self, msg: &str) {
        if self.pretty() {
            self.line(&format!("│ {msg}"));
        } else {
            self.line(msg);
        }
    }

    pub fn warn(&mut self, msg: &str) {
        if self.pretty() {
            let l = self.paint(&format!("│ warning: {msg}"), |s| s.yellow());
            self.line(&l);
        } else {
            self.line(&format!("warning: {msg}"));
        }
    }

    pub fn step_start(&mut self, name: &str) -> StepId {
        let spinner = if self.interactive() {
            let bar = ProgressBar::with_draw_target(None, ProgressDrawTarget::stdout());
            bar.set_style(
                ProgressStyle::with_template("{spinner} {msg}")
                    .unwrap_or_else(|_| ProgressStyle::default_spinner())
                    .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", "◇"]),
            );
            bar.set_message(name.to_string());
            bar.enable_steady_tick(Duration::from_millis(80));
            Some(bar)
        } else {
            None
        };
        StepId {
            name: name.to_string(),
            spinner,
        }
    }

    fn step_end(&mut self, id: StepId, ok: bool, detail: &str) {
        if let Some(bar) = &id.spinner {
            bar.finish_and_clear();
        }
        let tail = if detail.is_empty() {
            String::new()
        } else {
            format!(" – {detail}")
        };
        let name = id.name;
        if self.pretty() {
            if ok {
                let mark = self.paint("✓", |s| s.green());
                self.line(&format!("{mark} {name}{tail}"));
            } else {
                let mark = self.paint("✗", |s| s.red());
                self.line(&format!("{mark} {name}{tail}"));
            }
        } else if ok {
            self.line(&format!("ok: {name}{tail}"));
        } else {
            self.line(&format!("failed: {name}{tail}"));
        }
    }

    pub fn step_ok(&mut self, id: StepId, detail: &str) {
        self.step_end(id, true, detail);
    }

    pub fn step_fail(&mut self, id: StepId, detail: &str) {
        self.step_end(id, false, detail);
    }

    pub fn outro_ok(&mut self, msg: &str) {
        if self.pretty() {
            self.line("│");
            let l = self.paint(&format!("◇ {msg}"), |s| s.green());
            self.line(&l);
        } else {
            self.line(&format!("ok: {msg}"));
        }
    }

    pub fn outro_fail(&mut self, msg: &str) {
        if self.pretty() {
            self.line("│");
            let l = self.paint(&format!("✗ {msg}"), |s| s.red());
            self.line(&l);
        } else {
            self.line(&format!("failed: {msg}"));
        }
    }

    /// Fail like `confirm` would, but before anything has been changed.
    pub fn require_confirmable(&self) -> Result<()> {
        if self.yes || self.interactive() {
            Ok(())
        } else {
            Err(CtlError::Usage(NEEDS_CONFIRMATION.into()))
        }
    }

    pub fn confirm(&mut self, question: &str, default: bool) -> Result<bool> {
        if self.yes {
            return Ok(true);
        }
        if !self.interactive() {
            return Err(CtlError::Usage(NEEDS_CONFIRMATION.into()));
        }
        cliclack::confirm(question)
            .initial_value(default)
            .interact()
            .map_err(prompt_error)
    }

    pub fn select<T: Clone>(&mut self, prompt: &str, items: &[(T, String)]) -> Result<T> {
        if !self.interactive() {
            return Err(CtlError::Usage(NEEDS_CHOICE.into()));
        }
        let mut sel = cliclack::select(prompt);
        for (i, (_, label)) in items.iter().enumerate() {
            sel = sel.item(i, label, "");
        }
        let i = sel.interact().map_err(prompt_error)?;
        Ok(items[i].0.clone())
    }

    pub fn input(
        &mut self,
        prompt: &str,
        default: Option<&str>,
        validate: fn(&str) -> std::result::Result<(), String>,
    ) -> Result<String> {
        if !self.interactive() {
            return match default {
                Some(d) => Ok(d.to_string()),
                None => Err(CtlError::Usage(NEEDS_CONFIRMATION.into())),
            };
        }
        let mut q = cliclack::input(prompt).validate(move |s: &String| validate(s));
        if let Some(d) = default {
            q = q.default_input(d);
        }
        q.interact().map_err(prompt_error)
    }

    /// [`Ui::input`] for a question that may be left empty: Enter on an empty line (without
    /// a default) gives `""` to `validate` and returns it.
    pub fn input_optional(
        &mut self,
        prompt: &str,
        default: Option<&str>,
        validate: fn(&str) -> std::result::Result<(), String>,
    ) -> Result<String> {
        if !self.interactive() {
            return Ok(default.unwrap_or_default().to_string());
        }
        let mut q = cliclack::input(prompt)
            .required(false)
            .validate(move |s: &String| validate(s));
        if let Some(d) = default {
            q = q.default_input(d);
        }
        q.interact().map_err(prompt_error)
    }

    /// One line of program output (log lines) exactly as given, without decoration.
    /// With `--json` it goes to stderr: stdout holds only the JSON line.
    pub fn raw(&mut self, text: &str) {
        self.line(text);
    }

    /// The one thing `--json` writes to stdout: a single line.
    pub fn json(&mut self, value: &serde_json::Value) {
        let _ = writeln!(self.out, "{value}");
    }
}

fn prompt_error(e: std::io::Error) -> CtlError {
    if e.kind() == std::io::ErrorKind::Interrupted {
        CtlError::Failed("cancelled".into())
    } else {
        CtlError::Io(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_steps_print_ok_and_failed_lines() {
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        ui.warn("disk is low");
        let id = ui.step_start("pull image");
        ui.step_ok(id, "3 layers");
        let id = ui.step_start("start");
        ui.step_fail(id, "exit 1");
        assert_eq!(
            cap.out(),
            "warning: disk is low\nok: pull image – 3 layers\nfailed: start – exit 1\n"
        );
        assert_eq!(cap.err(), "");
        assert!(!cap.out().contains('\u{1b}'));
    }

    #[test]
    fn json_mode_keeps_stdout_for_json_only() {
        let (mut ui, cap) = Ui::capture(Mode::Json, false);
        ui.intro("Update");
        ui.info("checking");
        ui.warn("careful");
        let id = ui.step_start("pull");
        ui.step_ok(id, "done");
        ui.outro_ok("finished");
        ui.json(&serde_json::json!({"status": "ok"}));
        assert_eq!(cap.out(), "{\"status\":\"ok\"}\n");
        assert!(cap.err().contains("warning: careful"));
        assert!(cap.err().contains("ok: pull – done"));
    }

    #[test]
    fn confirm_without_tty_and_without_yes_is_usage_error() {
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        match ui.confirm("Go?", true) {
            Err(CtlError::Usage(m)) => assert_eq!(m, "this needs confirmation: add --yes"),
            other => panic!("unexpected: {other:?}"),
        }
        let (mut ui, _cap) = Ui::capture(Mode::Json, false);
        assert!(matches!(ui.confirm("Go?", false), Err(CtlError::Usage(_))));
    }

    #[test]
    fn confirm_with_yes_is_true_without_prompt() {
        for mode in [Mode::Plain, Mode::Json, Mode::Pretty] {
            let (mut ui, cap) = Ui::capture(mode, true);
            assert!(ui.confirm("Go?", false).unwrap());
            assert_eq!(cap.out(), "");
        }
    }

    #[test]
    fn input_without_tty_uses_default() {
        fn ok(_: &str) -> std::result::Result<(), String> {
            Ok(())
        }
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        assert_eq!(
            ui.input("Domain", Some("example.org"), ok).unwrap(),
            "example.org"
        );
        assert!(matches!(
            ui.input("Domain", None, ok),
            Err(CtlError::Usage(_))
        ));
        let items = [(1u8, "one".to_string())];
        match ui.select("Pick", &items) {
            Err(CtlError::Usage(m)) => assert_eq!(m, "this needs a choice: pass it as an option"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn empty_no_color_is_ignored() {
        use std::ffi::OsString;
        assert!(!no_color(None));
        assert!(!no_color(Some(OsString::new())));
        assert!(no_color(Some(OsString::from("1"))));
    }

    #[test]
    fn detect_json_flag_wins() {
        assert_eq!(Mode::detect(true), Mode::Json);
    }

    #[test]
    fn pretty_captured_does_not_panic_and_uses_glyphs() {
        let (mut ui, cap) = Ui::capture(Mode::Pretty, false);
        ui.intro("Install");
        ui.info("hello");
        ui.warn("hmm");
        let id = ui.step_start("one");
        ui.step_ok(id, "fine");
        let id = ui.step_start("two");
        ui.step_fail(id, "bad");
        ui.outro_ok("done");
        ui.outro_fail("broken");
        let out = cap.out();
        for g in ["◆", "│", "◇", "✓", "✗"] {
            assert!(out.contains(g), "missing {g} in {out}");
        }
        assert!(!out.contains('\u{1b}'));
        assert!(matches!(
            ui.select("Pick", &[(1u8, "a".to_string())]),
            Err(CtlError::Usage(_))
        ));
    }
}
