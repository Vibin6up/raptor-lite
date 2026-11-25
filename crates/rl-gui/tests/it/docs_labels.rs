//! P6-V29b (finding 044, the guide half): the user guide names the app's words as the app
//! shows them.
//!
//! The rule, stated at the top of docs/USER-GUIDE.md in an HTML comment: **bold** text in the
//! guide is text the app shows (a button, field, heading, chip, toggle or status word),
//! written exactly as the app shows it. Emphasis is *italic*; CLI commands, flags and file
//! names are `code`.
//!
//! The check reads every bold span of the guide (outside fenced code blocks and HTML
//! comments) and looks for it as a whole string literal in a `.slint` file under `ui/` (the
//! cookbook excluded: it holds examples, not the app) or in the crate's Rust source (`src/`,
//! for a label the VM sets). It skips a span that ends in "." or ":" (a run-in paragraph
//! heading) or holds `code`, and checks each part of a "Settings → Security" path on its own.
//! [`ALLOWLIST`] holds the few bold words that are not literal app text, each with its reason;
//! an entry the guide no longer uses fails too, so the list cannot rot.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Bold words in the guide that are not a literal string in the app, and why.
const ALLOWLIST: &[(&str, &str)] = &[
    (
        "Unconfirmed n/6",
        "the status word built from the count: format::status_badge writes \"Unconfirmed 3/6\"",
    ),
    (
        "×N inputs",
        "built from the count: vm/tx_detail.rs formats \"×{} inputs\" (\"×3 inputs\")",
    ),
    (
        "Send again at Priority (2 sat/vB)",
        "P6-V06: vm/send.rs priority_again_text formats \"Send again at {} ({} sat/vB)\" from \
         Core's Priority preset (no copy of the rate); ui_send_review asserts the exact text",
    ),
];

/// P6-V22 (findings 011, 064, 066; lock-2fa spec §6): the lock, sending-window, two-step
/// unlock and backup labels the guide's Send, Security, Lock and backup sections name. Each must
/// stay **bold** in the guide and be a string of the app, so a renamed control fails here and
/// in the check above, and so does a guide that stops naming it.
const SECURITY_LABELS: &[&str] = &[
    // Lock: the lock screen, auto-lock and Lock now.
    "Wallet locked",
    "Unlock",
    "Lost your authenticator?",
    "Lock now",
    "Idle minutes",
    // Send: the review sheet inside and outside the sending window.
    "Unlocked",
    "Code",
    "Password",
    "Confirm and send",
    // Settings → Security: the switch, the code boxes, two-step unlock on and off.
    "Sending",
    "Ask again before sending",
    "Turn off",
    "Turn on",
    "Authenticator code",
    "Your code",
    "Two-step unlock (2FA)",
    "Turn on two-step unlock",
    "Turn off two-step unlock",
    "Keep it on",
    "Code from your app",
    "Wallet password",
    // The setup page and the onboarding nudge.
    "Two-step unlock",
    "Reset code",
    "I have saved this",
    "Set up now",
    "Later",
    "Set it up",
    "Dismiss",
    // A lost phone: the reset form.
    "Recovery words",
    "Passphrase (optional)",
    // The encrypted backup file (P6-V26b; P6-V48's Save and Open dialog buttons, P6-X12a).
    "Two-step code",
    "Restore from a backup file",
    "Save wallet file…",
    "Choose wallet file…",
    // Show words (finding 332 item 5, P6-X12a): the button that hides them at once.
    "Hide words",
    // The privacy switch on Settings → Network (finding 331, P6-X12a): off by default, and
    // the prefilled address beside it is not used until it is on.
    "Use a SOCKS5 proxy",
];

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn guide() -> String {
    let path = crate_dir().join("../../docs/USER-GUIDE.md");
    std::fs::read_to_string(&path).expect("read docs/USER-GUIDE.md")
}

/// Every file under `dir` with extension `ext`, the `cookbook` folder skipped.
fn files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read dir").flatten() {
        let p = entry.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n != "cookbook") {
                files(&p, ext, out);
            }
        } else if p.extension().is_some_and(|e| e == ext) {
            out.push(p);
        }
    }
}

/// Every string literal of the app (the `.slint` files under `ui/` and the Rust under `src/`),
/// as written: not trimmed, so the "Copy " of `"Copy " + address` is not a "Copy" button.
fn app_strings() -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for (dir, ext, rust) in [("ui", "slint", false), ("src", "rs", true)] {
        let mut found = Vec::new();
        files(&crate_dir().join(dir), ext, &mut found);
        assert!(!found.is_empty(), "no .{ext} files under {dir}/");
        for f in found {
            let text = std::fs::read_to_string(&f).expect("read source file");
            set.extend(string_literals(&text, rust));
        }
    }
    set
}

/// Every string literal in `src`, comments skipped. Escapes resolve to the escaped
/// character, and a Slint `\{…}` interpolation becomes `{}` (so "Sent \{txid}" never matches
/// a bare "Sent"); the strings nested inside an interpolation are literals of their own.
/// `rust` turns on Rust's char literals (`'"'`) and raw strings (`r#"…"#`).
fn string_literals(src: &str, rust: bool) -> Vec<String> {
    let c: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        match c[i] {
            '/' if c.get(i + 1) == Some(&'/') => {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            }
            '/' if c.get(i + 1) == Some(&'*') => {
                i += 2;
                while i < c.len() && !(c[i] == '*' && c.get(i + 1) == Some(&'/')) {
                    i += 1;
                }
                i += 2;
            }
            '"' => i = read_string(&c, i + 1, rust, &mut out),
            'r' if rust
                && (i == 0 || !(c[i - 1].is_alphanumeric() || c[i - 1] == '_'))
                && matches!(c.get(i + 1), Some('"' | '#')) =>
            {
                i = read_raw_string(&c, i + 1, &mut out);
            }
            '\'' if rust => {
                if c.get(i + 1) == Some(&'\\') {
                    // '\n', '\'', '\u{…}': on to the closing quote.
                    i += 3;
                    while i < c.len() && c[i] != '\'' {
                        i += 1;
                    }
                    i += 1;
                } else if c.get(i + 2) == Some(&'\'') {
                    i += 3; // 'x', '"'
                } else {
                    i += 1; // a lifetime
                }
            }
            _ => i += 1,
        }
    }
    out
}

/// One `"…"` literal from just after its opening quote; returns the index after its close.
fn read_string(c: &[char], mut i: usize, rust: bool, out: &mut Vec<String>) -> usize {
    let mut s = String::new();
    while i < c.len() {
        match c[i] {
            '"' => {
                out.push(s);
                return i + 1;
            }
            '\\' if !rust && c.get(i + 1) == Some(&'{') => {
                s.push_str("{}");
                i += 2;
                let mut depth = 1;
                while i < c.len() && depth > 0 {
                    match c[i] {
                        '{' => {
                            depth += 1;
                            i += 1;
                        }
                        '}' => {
                            depth -= 1;
                            i += 1;
                        }
                        '"' => i = read_string(c, i + 1, rust, out),
                        _ => i += 1,
                    }
                }
            }
            '\\' => {
                match c.get(i + 1) {
                    Some('n') => s.push('\n'),
                    Some('t') => s.push('\t'),
                    Some('\n') => {
                        // A Rust line continuation: the next line's indent is not text.
                        i += 2;
                        while i < c.len() && c[i].is_whitespace() {
                            i += 1;
                        }
                        continue;
                    }
                    Some(&ch) => s.push(ch),
                    None => {}
                }
                i += 2;
            }
            ch => {
                s.push(ch);
                i += 1;
            }
        }
    }
    out.push(s);
    i
}

/// One Rust raw string from its first `#` or `"`; returns the index after its close.
fn read_raw_string(c: &[char], mut i: usize, out: &mut Vec<String>) -> usize {
    let mut hashes = 0;
    while c.get(i) == Some(&'#') {
        hashes += 1;
        i += 1;
    }
    if c.get(i) != Some(&'"') {
        return i;
    }
    i += 1;
    let mut s = String::new();
    while i < c.len() {
        if c[i] == '"' && (1..=hashes).all(|k| c.get(i + k) == Some(&'#')) {
            out.push(s);
            return i + 1 + hashes;
        }
        s.push(c[i]);
        i += 1;
    }
    out.push(s);
    i
}

/// Every **bold** span of the guide outside fenced code blocks and HTML comments: (line
/// number, the span with its line breaks and indents folded to single spaces). A span that
/// runs over a blank line is an unbalanced `**` and comes back as `Err(line)`.
fn bold_spans(guide: &str) -> Vec<Result<(usize, String), usize>> {
    // Blank out the fenced blocks and the comments, keeping every line break.
    let mut text = String::new();
    let mut fenced = false;
    let mut comment = false;
    for line in guide.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        } else if !fenced {
            let mut rest = line;
            loop {
                if comment {
                    let Some(end) = rest.find("-->") else { break };
                    comment = false;
                    rest = &rest[end + 3..];
                } else if let Some(start) = rest.find("<!--") {
                    text.push_str(&rest[..start]);
                    comment = true;
                    rest = &rest[start + 4..];
                } else {
                    text.push_str(rest);
                    break;
                }
            }
        }
        text.push('\n');
    }
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(a) = text[at..].find("**") {
        let open = at + a + 2;
        let Some(b) = text[open..].find("**") else {
            out.push(Err(1 + text[..open].matches('\n').count()));
            break;
        };
        let span = &text[open..open + b];
        let line = 1 + text[..open].matches('\n').count();
        let parts: Vec<&str> = span.split('\n').collect();
        let blank_inside = parts.len() > 2
            && parts[1..parts.len() - 1]
                .iter()
                .any(|l| l.trim().is_empty());
        if blank_inside {
            out.push(Err(line));
        } else {
            out.push(Ok((
                line,
                span.split_whitespace().collect::<Vec<_>>().join(" "),
            )));
        }
        at = open + b + 2;
    }
    out
}

/// The span is outside the rule: a run-in paragraph heading ("**Birthday.**") or `code`.
fn skipped(span: &str) -> bool {
    span.ends_with('.') || span.ends_with(':') || span.contains('`')
}

#[test]
fn every_bold_label_in_the_user_guide_is_text_the_app_shows() {
    let strings = app_strings();
    let mut wrong = Vec::new();
    for item in bold_spans(&guide()) {
        let (line, span) = match item {
            Ok(v) => v,
            Err(line) => {
                wrong.push(format!(
                    "USER-GUIDE.md:{line}: an unbalanced ** (the bold runs on)"
                ));
                continue;
            }
        };
        if skipped(&span) || ALLOWLIST.iter().any(|(w, _)| *w == span) {
            continue;
        }
        for part in span.split('→').map(str::trim) {
            if !strings.contains(part) {
                wrong.push(format!("USER-GUIDE.md:{line}: **{span}** (\"{part}\")"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "bold text in the guide that the app does not show (fix the guide to the app's words, \
         de-bold it if it is not app text, or allowlist it with a reason in \
         tests/it/docs_labels.rs):\n{}",
        wrong.join("\n")
    );
}

#[test]
fn the_guide_states_its_label_rule_at_the_top() {
    let guide = guide();
    let head: String = guide.lines().take(12).collect::<Vec<_>>().join("\n");
    assert!(
        head.contains("<!--") && head.contains("tests/it/docs_labels.rs"),
        "the guide's first lines carry the label rule in an HTML comment naming this check"
    );
}

#[test]
fn every_allowlisted_word_is_still_bold_in_the_guide() {
    let spans: Vec<String> = bold_spans(&guide())
        .into_iter()
        .flatten()
        .map(|(_, s)| s)
        .collect();
    for (word, reason) in ALLOWLIST {
        assert!(
            !reason.is_empty(),
            "{word}: an allowlist entry needs its reason"
        );
        assert!(
            spans.iter().any(|s| s == word),
            "the guide no longer uses **{word}**: drop it from the allowlist"
        );
    }
}

#[test]
fn the_guide_names_the_lock_and_two_step_labels_in_bold() {
    let bold: BTreeSet<String> = bold_spans(&guide())
        .into_iter()
        .flatten()
        .flat_map(|(_, s)| {
            s.split('→')
                .map(|p| p.trim().to_owned())
                .collect::<Vec<_>>()
        })
        .collect();
    let strings = app_strings();
    let not_in_guide: Vec<&str> = SECURITY_LABELS
        .iter()
        .copied()
        .filter(|l| !bold.contains(*l))
        .collect();
    assert!(
        not_in_guide.is_empty(),
        "the guide no longer names these lock / two-step labels in bold (name them, or drop \
         them from SECURITY_LABELS if the app dropped them): {not_in_guide:?}"
    );
    let not_in_app: Vec<&str> = SECURITY_LABELS
        .iter()
        .copied()
        .filter(|l| !strings.contains(*l))
        .collect();
    assert!(
        not_in_app.is_empty(),
        "SECURITY_LABELS holds words the app does not show: {not_in_app:?}"
    );
}

/// Finding 332 item 7 (P6-X12a): README's Status line and SECURITY.md's supported-versions
/// row name the version the build carries (the workspace version, which rl-gui inherits),
/// spelled exactly as Cargo.toml spells it ("1.0.0-rc.1", not "1.0.0-rc1").
#[test]
fn readme_and_security_name_the_build_version() {
    let version = env!("CARGO_PKG_VERSION");
    let read = |name: &str| {
        std::fs::read_to_string(crate_dir().join("../..").join(name))
            .unwrap_or_else(|e| panic!("read {name}: {e}"))
    };
    let readme = read("README.md");
    let status = readme
        .lines()
        .find(|l| l.starts_with("Status:"))
        .expect("README.md has a Status: line");
    assert!(
        status.starts_with(&format!("Status: **{version}**")),
        "README.md's Status line names another version than the build's {version}: {status}"
    );
    let security = read("SECURITY.md");
    assert!(
        security.contains(&format!("`{version}` as of this writing")),
        "SECURITY.md's supported-versions row does not name the build's version {version}"
    );
}

#[test]
fn the_scanner_reads_literals_and_skips_comments() {
    let slint = "// \"not this\"\n/* \"nor this\" */ text: \"Send all\";\n\
                 t: \"Version \\{a ? \"x\" : \"\"} now\"; o: [\"A\", \"B\"];";
    assert_eq!(
        string_literals(slint, false),
        ["Send all", "x", "", "Version {} now", "A", "B"]
    );
    let rust = "let q = '\"'; let e = '\\''; fn f<'a>(s: &'a str) {}\n/// \"doc\"\n\
                let s = \"Fee \\\"x\\\"\"; let r = r#\"raw \"q\"\"#; let w = \"one \\\n    two\";";
    assert_eq!(
        string_literals(rust, true),
        ["Fee \"x\"", "raw \"q\"", "one two"]
    );
    let md = "<!-- **Not** -->\nA **Send\n  all** b\n```\n**Code**\n```\n**Fee**\n\n**Runs\n\non**";
    let spans = bold_spans(md);
    assert_eq!(
        spans,
        [
            Ok((2, "Send all".to_owned())),
            Ok((7, "Fee".to_owned())),
            Err(9)
        ]
    );
}
