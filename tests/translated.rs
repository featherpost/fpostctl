//! A guard: in every source file, text for people goes through `t!`, so that it exists in both
//! languages. It reads the source as text and knows the calls that show something; a
//! message that is first kept in a variable or returned by a function is beyond it.

use std::path::{Path, PathBuf};

/// The calls whose arguments people read.
const CALLS: &[&str] = &[
    ".info(",
    ".warn(",
    ".intro(",
    ".outro(",
    ".outro_ok(",
    ".outro_fail(",
    ".step_start(",
    ".step_ok(",
    ".step_fail(",
    ".select(",
    ".input(",
    ".input_optional(",
    ".choose(",
    ".text(",
    ".text_optional(",
    // Also the `confirm` that tests replace: `confirm(ui, "...")`.
    "confirm(",
    "CtlError::Failed(",
    "CtlError::Usage(",
    "CtlError::AppStopped(",
    // What a validator says about a typed answer: `Err("...".into())`.
    "Err(",
    // `eprintln!` too.
    "println!(",
    // Lists of messages that are shown later.
    "lines.push(",
    "steps.push(",
    "warnings.push(",
    // What `config check` finds: `finding(level, "KEY", "...")`.
    "finding(",
    "add(",
];

/// The calls of [`CALLS`] that also take the key of a setting, which has no spaces.
const KEYED: &[&str] = &["finding(", "add("];

/// A question asked before the language is known: it is in both languages already.
const BILINGUAL: &str = "Ngôn ngữ / Language";

/// What may stand between the start of an argument and its literal.
const WRAPPERS: &[&str] = &["&", "format!(", "String::from("];

/// Every `src/**/*.rs`, relative to `root`, except the files that hold only tests.
fn done(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut folders = vec![root.join("src")];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|x| x == "rs")
                && path.file_name().is_some_and(|n| n != "tests.rs")
            {
                files.push(path.strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }
    files.sort();
    files
}

#[test]
fn no_file_has_an_untranslated_message() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut found = Vec::new();
    for file in done(root) {
        let source = std::fs::read_to_string(root.join(&file)).unwrap();
        found.extend(untranslated(&file.display().to_string(), &source));
    }
    assert!(
        found.is_empty(),
        "put these messages in t!(en: ..., vi: ...):\n{}",
        found.join("\n")
    );
}

#[test]
fn the_guard_reads_every_file_but_the_tests() {
    let files = done(Path::new(env!("CARGO_MANIFEST_DIR")));
    let has = |file: &str| files.contains(&PathBuf::from(file));
    for file in ["src/main.rs", "src/ui.rs", "src/commands/init/mod.rs"] {
        assert!(has(file), "{file}: {files:?}");
    }
    assert!(!has("src/commands/init/tests.rs"), "{files:?}");
}

/// `file:line: text` for each literal that a call of [`CALLS`] shows as it is.
fn untranslated(file: &str, source: &str) -> Vec<String> {
    let code = without_tests(source);
    let mut found = Vec::new();
    for call in CALLS {
        for (at, _) in code.match_indices(call) {
            for arg in arguments(code, at + call.len()) {
                let Some((start, text)) = literal(code, arg) else {
                    continue;
                };
                let key = KEYED.contains(call) && !text.contains(' ');
                if has_words(text) && text != BILINGUAL && !key {
                    let line = 1 + code[..start].matches('\n').count();
                    found.push((line, text));
                }
            }
        }
    }
    found.sort();
    found.dedup();
    let message = |(line, text)| format!("{file}:{line}: {text}");
    found.into_iter().map(message).collect()
}

/// The source up to its first module of tests. `#[cfg(test)] mod tests;` (tests in a file of
/// their own) stands near the top and ends nothing.
fn without_tests(source: &str) -> &str {
    source
        .match_indices("#[cfg(test)]")
        .find(|(at, attribute)| {
            let item = source[at + attribute.len()..].trim_start();
            let item = item.lines().next().unwrap_or_default();
            item.contains("mod ") && item.ends_with('{')
        })
        .map_or(source, |(at, _)| &source[..at])
}

/// Where each argument of a call starts; `open` is just after its parenthesis.
fn arguments(code: &str, open: usize) -> Vec<usize> {
    let mut starts = vec![open];
    let mut depth = 0;
    let mut at = open;
    while let Some(c) = code[at..].chars().next() {
        let rest = &code[at..];
        at += match c {
            '"' => string_len(rest),
            '/' if rest.starts_with("//") => rest.find('\n').unwrap_or(rest.len()),
            '\'' => char_len(rest),
            _ => c.len_utf8(),
        };
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth == 0 => break,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => starts.push(at),
            _ => {}
        }
    }
    starts
}

/// The length of the string literal `rest` starts with, quotes included.
fn string_len(rest: &str) -> usize {
    let mut escaped = false;
    for (i, c) in rest.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return i + 1,
            _ => {}
        }
    }
    rest.len()
}

/// The length of a character literal such as `'('` or `'\''`; 1 for the quote of a lifetime.
fn char_len(rest: &str) -> usize {
    let mut chars = rest.char_indices().skip(1);
    let first = chars.next().map(|(_, c)| c);
    if first == Some('\\') {
        chars.next();
        return rest[3..].find('\'').map_or(1, |i| i + 4);
    }
    match chars.next() {
        Some((i, '\'')) => i + 1,
        _ => 1,
    }
}

/// The string literal an argument consists of, in one of the [`WRAPPERS`] or not, and where it
/// is. What follows it (`.into()`, more arguments of `format!`) does not matter.
fn literal(code: &str, arg: usize) -> Option<(usize, &str)> {
    let mut rest = code[arg..].trim_start();
    while let Some(inner) = WRAPPERS.iter().find_map(|w| rest.strip_prefix(w)) {
        rest = inner.trim_start();
    }
    let start = code.len() - rest.len();
    rest.starts_with('"')
        .then(|| (start, &rest[1..string_len(rest) - 1]))
}

/// Whether a literal has letters besides its placeholders and escapes.
fn has_words(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // `{{` is a brace to show, not the start of a placeholder.
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
            }
            '{' => {
                chars.find(|c| *c == '}');
            }
            // `\n`, or `\u{2014}`, whose braces are next.
            '\\' => {
                chars.next();
            }
            _ if c.is_alphabetic() => return true,
            _ => {}
        }
    }
    false
}

#[test]
fn the_guard_sees_every_form_of_a_literal() {
    for code in [
        r#"ui.info("Nothing changed.");"#,
        r#"ui.info(&format!("{n} left"));"#,
        r#"ui.warn(&String::from("careful"));"#,
        r#"ui.warn(&"careful".to_string());"#,
        "ui.info(\n    \"on the next line\",\n);",
        "ctx.ui\n    .outro_ok(&format!(\n        \"{x} is running\",\n        x\n    ));",
        r#"Err(CtlError::Failed("no release".into()))"#,
        "CtlError::Usage(\n    \"no release\"\n        .into(),\n)",
        r#"CtlError::AppStopped(format!("{e}: stopped"))"#,
        r#"ui.step_ok(step, "not pulled");"#,
        r#"ui.step_fail(f(a, '(', ")"), &format!("exit {code}"));"#,
        r#"confirm(ui, &format!("Go back to {v}?"))?;"#,
        r#"lines.push("Release notes:".into());"#,
        r#"println!("Nothing changed.");"#,
        r#"eprintln!("folder: {dir}");"#,
        r#"Err("enter a path".into())"#,
        r#"return Err(format!("{n} is too long"));"#,
        r#"ui.info(&format!("{{careful}}"));"#,
        r#"finding(Level::Error, "DATA_PATH", "is missing");"#,
        r#"add(Level::Error, key, format!("must differ from {other}"));"#,
        "#[cfg(test)]\nmod tests;\nfn f() { ui.info(\"after\") }",
    ] {
        assert_eq!(untranslated("a.rs", code).len(), 1, "{code}");
    }
}

#[test]
fn the_guard_names_file_and_line() {
    let code = "fn f() {\n    ui.info(\n        \"Nothing changed.\",\n    );\n}\n";
    assert_eq!(
        untranslated("src/a.rs", code),
        ["src/a.rs:3: Nothing changed."]
    );
}

#[test]
fn the_guard_lets_translated_text_and_bare_values_through() {
    for code in [
        r#"ui.info(&t!(en: "Nothing changed.", vi: "Chưa có gì thay đổi."));"#,
        "CtlError::Failed(t!(\n    en: \"no release\",\n    vi: \"không có bản nào\"\n))",
        r#"ui.info(&format!("  {l}"));"#,
        r#"CtlError::Usage(format!("{flag} {given}: {e}"))"#,
        r#"ui.info(&format!("{a}\u{2014}{b}\n"));"#,
        r#"ui.step_ok(step, "");"#,
        "ui.info(&message);",
        r#"println!("{}", t!(en: "error: {err}", vi: "lỗi: {err}"));"#,
        r#"Err(bad(raw))"#,
        r#"finding(Level::Error, "docker-compose.yml", said);"#,
        r#"ui.info(&format!("{{{n}}}"));"#,
        "#[cfg(test)]\nmod tests {\n    fn f() { ui.info(\"in a test\") }\n}",
    ] {
        assert_eq!(untranslated("a.rs", code), [""; 0], "{code}");
    }
}
