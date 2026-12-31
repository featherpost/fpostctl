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

fn needs_confirmation() -> CtlError {
    CtlError::Usage(t!(en: "this needs confirmation: add --yes", vi: "cần xác nhận: thêm --yes"))
}

fn needs_choice() -> CtlError {
    CtlError::Usage(t!(
        en: "this needs a choice: pass it as an option",
        vi: "cần chọn một mục: truyền nó bằng tùy chọn"
    ))
}

/// The answers of a yes/no question, in the current language.
pub(crate) fn yes_no() -> [(bool, String); 2] {
    [
        (true, t!(en: "Yes", vi: "Có")),
        (false, t!(en: "No", vi: "Không")),
    ]
}

/// Checks a typed answer: an empty one needs a default or an optional question, and then
/// `validate` decides. It replaces `cliclack`'s own "required" check, which is English only.
fn checked(
    s: &str,
    has_default: bool,
    optional: bool,
    validate: fn(&str) -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    if s.is_empty() && !has_default && !optional {
        return Err(t!(en: "Input required", vi: "Cần nhập mục này"));
    }
    validate(s)
}

/// What an empty line shows for a question with a default. `cliclack` writes its own only
/// when there is none, in English.
fn default_hint(default: &str) -> String {
    format!("{default} {}", t!(en: "(default)", vi: "(mặc định)"))
}

/// A text prompt that reports errors through [`checked`]. Enter on an empty line gives the
/// default when there is one.
fn text_prompt(
    prompt: &str,
    default: Option<&str>,
    optional: bool,
    validate: fn(&str) -> std::result::Result<(), String>,
) -> Result<String> {
    let has_default = default.is_some();
    let mut q = cliclack::input(prompt)
        .required(false)
        .validate(move |s: &String| checked(s, has_default, optional, validate));
    if let Some(d) = default {
        q = q.default_input(d).placeholder(&default_hint(d));
    }
    q.interact().map_err(prompt_error)
}

/// `cliclack`'s own look, with the line under a cancelled question in the language in use.
struct Look;

impl cliclack::Theme for Look {
    fn format_footer_with_message(&self, state: &cliclack::ThemeState, message: &str) -> String {
        use cliclack::ThemeState;
        /// The look without changes.
        struct Original;
        impl cliclack::Theme for Original {}
        let line = Original.format_footer_with_message(state, message);
        match state {
            ThemeState::Cancel => line.replace(
                "Operation cancelled.",
                &t!(en: "Operation cancelled.", vi: "Đã hủy."),
            ),
            _ => line,
        }
    }
}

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
        cliclack::set_theme(Look);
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
        let _ = writeln!(w, "{}", printable(text));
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
            let l = self.paint(
                &t!(en: "│ warning: {msg}", vi: "│ cảnh báo: {msg}"),
                |s| s.yellow(),
            );
            self.line(&l);
        } else {
            self.line(&t!(en: "warning: {msg}", vi: "cảnh báo: {msg}"));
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
            self.line(&t!(en: "failed: {name}{tail}", vi: "lỗi: {name}{tail}"));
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

    /// The last line of a run that neither succeeded nor failed.
    pub fn outro(&mut self, msg: &str) {
        if self.pretty() {
            self.line("│");
            self.line(&format!("◇ {msg}"));
        } else {
            self.line(msg);
        }
    }

    pub fn outro_fail(&mut self, msg: &str) {
        if self.pretty() {
            self.line("│");
            let l = self.paint(&format!("✗ {msg}"), |s| s.red());
            self.line(&l);
        } else {
            self.line(&t!(en: "failed: {msg}", vi: "lỗi: {msg}"));
        }
    }

    /// Fail like `confirm` would, but before anything has been changed.
    pub fn require_confirmable(&self) -> Result<()> {
        if self.yes || self.interactive() {
            Ok(())
        } else {
            Err(needs_confirmation())
        }
    }

    pub fn confirm(&mut self, question: &str, default: bool) -> Result<bool> {
        if self.yes {
            return Ok(true);
        }
        if !self.interactive() {
            return Err(needs_confirmation());
        }
        // `cliclack::confirm` has no way to translate its Yes and No.
        let mut sel = cliclack::select(question).initial_value(default);
        for (value, label) in yes_no() {
            sel = sel.item(value, label, "");
        }
        sel.interact().map_err(prompt_error)
    }

    pub fn select<T: Clone>(&mut self, prompt: &str, items: &[(T, String)]) -> Result<T> {
        if !self.interactive() {
            return Err(needs_choice());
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
                None => Err(needs_confirmation()),
            };
        }
        text_prompt(prompt, default, false, validate)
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
        text_prompt(prompt, default, true, validate)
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

/// `text` without what makes a terminal do something: release notes, logs and answers of other
/// servers are printed too. Line breaks, tabs and colours stay.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let colour = rest.strip_prefix("\u{1b}[").and_then(|t| {
            let end = t.find(|c: char| !c.is_ascii_digit() && c != ';')?;
            t[end..].starts_with('m').then_some(2 + end + 1)
        });
        let len = colour.unwrap_or(c.len_utf8());
        if colour.is_some() || !c.is_control() || matches!(c, '\n' | '\t') {
            out.push_str(&rest[..len]);
        }
        rest = &rest[len..];
    }
    out
}

fn prompt_error(e: std::io::Error) -> CtlError {
    if e.kind() == std::io::ErrorKind::Interrupted {
        CtlError::Failed(t!(en: "cancelled", vi: "đã hủy"))
    } else {
        CtlError::Io(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Lang;

    #[test]
    fn a_cancelled_question_says_so_in_the_language_in_use() {
        use crate::i18n::{Lang, set};
        use cliclack::{Theme, ThemeState};
        struct Original;
        impl Theme for Original {}
        let footer = |state: &ThemeState| Look.format_footer_with_message(state, "help");
        let states = [
            ThemeState::Active,
            ThemeState::Submit,
            ThemeState::Error("bad".into()),
        ];
        for lang in [Lang::En, Lang::Vi] {
            set(lang);
            for state in &states {
                let original = Original.format_footer_with_message(state, "help");
                assert_eq!(footer(state), original);
            }
        }
        set(Lang::En);
        let original = Original.format_footer(&ThemeState::Cancel);
        assert_eq!(Look.format_footer(&ThemeState::Cancel), original);
        set(Lang::Vi);
        let said = Look.format_footer(&ThemeState::Cancel);
        assert_eq!(said, original.replace("Operation cancelled.", "Đã hủy."));
        assert!(said.contains("Đã hủy."), "{said}");
    }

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
    fn yes_no_and_required_follow_the_language() {
        fn any(_: &str) -> std::result::Result<(), String> {
            Ok(())
        }
        assert_eq!(yes_no().map(|(_, l)| l), ["Yes", "No"]);
        assert_eq!(checked("", false, false, any), Err("Input required".into()));
        crate::i18n::set(Lang::Vi);
        assert_eq!(yes_no().map(|(v, _)| v), [true, false]);
        assert_eq!(yes_no().map(|(_, l)| l), ["Có", "Không"]);
        assert_eq!(
            checked("", false, false, any),
            Err("Cần nhập mục này".into())
        );
        assert!(checked("", true, false, any).is_ok());
        assert!(checked("", false, true, any).is_ok());
    }

    #[test]
    fn the_default_hint_follows_the_language() {
        assert_eq!(default_hint("/srv/blog"), "/srv/blog (default)");
        crate::i18n::set(Lang::Vi);
        assert_eq!(default_hint("/srv/blog"), "/srv/blog (mặc định)");
    }

    #[test]
    fn a_filled_answer_goes_to_the_validator() {
        fn no(s: &str) -> std::result::Result<(), String> {
            Err(format!("bad {s}"))
        }
        assert_eq!(checked("x", false, false, no), Err("bad x".into()));
        assert_eq!(checked("", false, true, no), Err("bad ".into()));
    }

    #[test]
    fn plain_markers_follow_the_language() {
        crate::i18n::set(Lang::Vi);
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        ui.warn("x");
        let s = ui.step_start("y");
        ui.step_fail(s, "");
        ui.outro_fail("z");
        assert_eq!(cap.out(), "cảnh báo: x\nlỗi: y\nlỗi: z\n");
    }

    #[test]
    fn prompt_errors_follow_the_language() {
        crate::i18n::set(Lang::Vi);
        let (mut ui, _cap) = Ui::capture(Mode::Plain, false);
        let message = |r: Result<bool>| r.unwrap_err().to_string();
        assert_eq!(message(ui.confirm("Go?", true)), "cần xác nhận: thêm --yes");
        assert_eq!(
            ui.select("Pick", &[(1u8, "a".to_string())])
                .unwrap_err()
                .to_string(),
            "cần chọn một mục: truyền nó bằng tùy chọn"
        );
        let interrupted = std::io::Error::from(std::io::ErrorKind::Interrupted);
        assert_eq!(prompt_error(interrupted).to_string(), "đã hủy");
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

    #[test]
    fn what_controls_a_terminal_is_not_printed() {
        let text = "a\u{1b}]52;c;eA==\u{7}b\u{1b}[2J\r\u{9b}1mc\n\t\u{1b}[1;31mđỏ\u{1b}[0m\u{1b}[";
        assert_eq!(
            printable(text),
            "a]52;c;eA==b[2J1mc\n\t\u{1b}[1;31mđỏ\u{1b}[0m["
        );
        let (mut ui, cap) = Ui::capture(Mode::Plain, false);
        ui.info("x\u{1b}[2Jy");
        assert_eq!(cap.out(), "x[2Jy\n");
    }
}
