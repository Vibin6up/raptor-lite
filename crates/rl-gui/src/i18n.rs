//! P6-L0: languages — the Rust side of the translation mechanism.
//!
//! Slint texts are translated by the compiler (`@tr` in `.slint` files plus
//! the bundled `.po` tables, `build.rs`); this module carries the SAME texts
//! for the RUST side: [`tr`] returns a text in the current language, and
//! [`tr_args`] does the same for texts with placeholders. Both screens' Rust
//! texts (the settings screen's error lines) go through here.
//!
//! English costs nothing: no table, no allocation — [`tr`] borrows the
//! literal. Another language parses its `.po` file (the SAME file the
//! compiler bundles, via `include_str!`) ONCE, when that language is chosen
//! ([`select`]). The parser is our own (no gettext dependency): it reads
//! `msgid`/`msgstr` pairs with multi-line strings and the `\"`, `\n`, `\t`,
//! `\\` escapes; comments, `#, fuzzy` entries and empty msgstrs are skipped,
//! and no input can panic it. A missing text or a wrong number of
//! placeholders falls back to English.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// The `.po` file each language carries, aligned with
/// [`crate::config::Language::ALL`] (English has none: its texts ARE the
/// source texts).
const PO_SOURCES: [Option<&'static str>; 6] = [
    None,
    Some(include_str!("../lang/de/LC_MESSAGES/rl-gui.po")),
    Some(include_str!("../lang/es/LC_MESSAGES/rl-gui.po")),
    Some(include_str!("../lang/fr/LC_MESSAGES/rl-gui.po")),
    Some(include_str!("../lang/ru/LC_MESSAGES/rl-gui.po")),
    Some(include_str!("../lang/zh/LC_MESSAGES/rl-gui.po")),
];

/// The current language's index into `Language::ALL` (0 = English).
static CURRENT: AtomicU8 = AtomicU8::new(0);

/// A parsed table (msgid → msgstr), shared read-only across threads.
type Table = Arc<HashMap<String, String>>;

/// The parsed tables, one per non-English language (`None` until chosen).
static TABLES: OnceLock<Mutex<Vec<Option<Table>>>> = OnceLock::new();

/// The per-language tables (lazy).
fn tables() -> &'static Mutex<Vec<Option<Table>>> {
    TABLES.get_or_init(|| Mutex::new(vec![None; PO_SOURCES.len()]))
}

/// The current language's code (`"en"`, `"de"`, …).
#[must_use]
pub fn current_code() -> &'static str {
    let i = CURRENT.load(Ordering::Relaxed) as usize;
    crate::config::Language::ALL
        .get(i)
        .map_or("en", |l| l.as_str())
}

/// Choose the language — applied at once. The Rust texts follow through the
/// tables parsed here (once per language). The Slint texts follow through
/// `slint::select_bundled_translation`; that call is a no-op until the first
/// component instance exists (Slint registers the bundled table at component
/// init), so a choice made before the `App` is built needs one
/// [`sync_with_slint`] after it. An unknown code is ignored (`false`); English
/// needs no table.
pub fn select(code: &str) -> bool {
    let Some(lang) = crate::config::Language::from_name(code) else {
        return false;
    };
    let i = lang.index() as usize;
    if lang != crate::config::Language::English {
        let Some(po) = PO_SOURCES.get(i).copied().flatten() else {
            return false;
        };
        let mut tables = tables().lock().unwrap_or_else(|p| p.into_inner());
        if tables[i].is_none() {
            tables[i] = Some(Arc::new(parse_po(po)));
        }
    }
    CURRENT.store(i as u8, Ordering::Relaxed);
    let _ = slint::select_bundled_translation(code);
    true
}

/// Re-apply the current language to the Slint texts. The bundled translation
/// table registers when the FIRST component instance exists, so a language
/// chosen before the `App` is built (the boot-time [`select`]) needs this
/// once, right after the first component is created. Cheap: the table is
/// already cached and Slint only re-points the selection (English included —
/// it costs nothing).
pub fn sync_with_slint() {
    let lang = crate::config::Language::from_index(CURRENT.load(Ordering::Relaxed) as i32);
    let _ = slint::select_bundled_translation(lang.as_str());
}

/// Look the text up in the current language (the shared [`tr`] / [`tr_args`]
/// step): English borrows the literal; another language borrows the
/// translation when it exists, is non-empty and carries as many placeholders
/// as the original — anything else falls back to English.
fn resolve(text: &'static str) -> Cow<'static, str> {
    let i = CURRENT.load(Ordering::Relaxed) as usize;
    if i == 0 {
        return Cow::Borrowed(text);
    }
    let tables = tables().lock().unwrap_or_else(|p| p.into_inner());
    match tables[i].as_ref().and_then(|m| m.get(text)) {
        Some(s) if !s.is_empty() && count_placeholders(s) == count_placeholders(text) => {
            Cow::Owned(s.clone())
        }
        _ => Cow::Borrowed(text),
    }
}

/// A text in the current language (English: the literal itself — no table,
/// no allocation).
#[must_use]
pub fn tr(text: &'static str) -> Cow<'static, str> {
    resolve(text)
}

/// Like [`tr`] for texts with placeholders, filled from `args`: `{}` takes
/// the arguments in order, `{n}` by index — so a language may reorder them
/// (`"Reading {1} of {0} blocks"`). A missing argument renders empty.
#[must_use]
pub fn tr_args(template: &'static str, args: &[&str]) -> String {
    fill(&resolve(template), args)
}

/// Render a (possibly indexed) placeholder template with the given
/// arguments: `{}` positionally, `{n}` by index. Public for the unit tests
/// (the reordering case cannot be driven through a real msgid).
#[must_use]
pub fn fill(template: &str, args: &[&str]) -> String {
    let mut out =
        String::with_capacity(template.len() + args.iter().map(|a| a.len()).sum::<usize>());
    let mut positional = 0usize;
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '{' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('{') => {
                out.push('{'); // an escaped literal `{{`
                chars.next();
            }
            Some('}') => {
                if let Some(a) = args.get(positional) {
                    out.push_str(a);
                }
                positional += 1;
                chars.next();
            }
            Some(d) if d.is_ascii_digit() => {
                let mut index = 0usize;
                let mut digits = String::new();
                while let Some(&d) = chars.peek() {
                    if d.is_ascii_digit() {
                        digits.push(d);
                        index = index.saturating_mul(10) + d.to_digit(10).unwrap_or(0) as usize;
                        chars.next();
                    } else {
                        break;
                    }
                }
                if chars.peek() == Some(&'}') {
                    if let Some(a) = args.get(index) {
                        out.push_str(a);
                    }
                    chars.next();
                } else {
                    // a stray `{5` without a closing `}`: render it literally
                    out.push('{');
                    out.push_str(&digits);
                }
            }
            _ => out.push('{'), // a stray `{`
        }
    }
    out
}

/// Count the `{}` and `{n}` placeholders of a text (an escaped `{{` is not
/// one). Public for the unit tests and the `.po` cross-check.
#[must_use]
pub fn count_placeholders(s: &str) -> usize {
    let mut n = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '{' {
            continue;
        }
        match chars.peek().copied() {
            Some('{') => {
                chars.next();
            }
            Some('}') => {
                n += 1;
                chars.next();
            }
            Some(d) if d.is_ascii_digit() => {
                while let Some(&d) = chars.peek() {
                    if d.is_ascii_digit() {
                        chars.next();
                    } else {
                        break;
                    }
                }
                if chars.peek() == Some(&'}') {
                    n += 1;
                    chars.next();
                }
            }
            _ => {}
        }
    }
    n
}

/// Parse a `.po` file into `(msgid, msgstr)` pairs. Comments and `#, fuzzy`
/// entries (unreviewed) are skipped, as is an entry with an empty msgid (the
/// header) or msgstr. A quoted line continues the text before it. No input
/// can panic it — the result is simply smaller.
#[must_use]
pub fn parse_po(src: &str) -> HashMap<String, String> {
    #[derive(Clone, Copy, PartialEq)]
    enum At {
        Nothing,
        Id,
        Str,
    }
    let mut out = HashMap::new();
    let (mut id, mut text) = (String::new(), String::new());
    let (mut at, mut fuzzy, mut next_fuzzy) = (At::Nothing, false, false);
    for raw in src.lines() {
        let line = raw.trim();
        if line.starts_with('#') {
            next_fuzzy |= line.starts_with("#,") && line.contains("fuzzy");
        } else if let Some(rest) = line.strip_prefix("msgid ") {
            keep(&mut out, &id, &text, fuzzy);
            id = unquote(rest);
            text.clear();
            at = At::Id;
            (fuzzy, next_fuzzy) = (next_fuzzy, false);
        } else if let Some(rest) = line.strip_prefix("msgstr ") {
            text = unquote(rest);
            at = At::Str;
        } else if line.starts_with('"') {
            match at {
                At::Id => id.push_str(&unquote(line)),
                At::Str => text.push_str(&unquote(line)),
                At::Nothing => {}
            }
        }
    }
    keep(&mut out, &id, &text, fuzzy);
    out
}

/// One finished entry.
fn keep(out: &mut HashMap<String, String>, id: &str, text: &str, fuzzy: bool) {
    if !fuzzy && !id.is_empty() && !text.is_empty() {
        out.insert(id.to_owned(), text.to_owned());
    }
}

/// The text between the quotes: `\"`, `\\`, `\n` and `\t` are read, any other
/// escape keeps its character; a missing closing quote ends at the line's end.
fn unquote(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().skip_while(|c| *c != '"').skip(1);
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => {}
            },
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
msgid ""
msgstr ""
"Content-Type: text/plain; charset=UTF-8\n"
"Language: de\n"

#: crates/rl-gui/ui/screens/settings.slint:142
#~ msgid "obsolete"
#~ msgstr "veraltet"

#, fuzzy
msgid "fuzzy one"
msgstr "unscharf"

msgid "Settings"
msgstr "Einstellungen"

msgid "A long "
"text"
msgstr ""
"Ein langer "
"Text"

msgid "Quoted \"word\" and \n newline"
msgstr "Ange \"wort\" und \n zeile"

msgid ""
msgstr ""

msgid "untranslated"
msgstr ""

msgid "Reading {} of {} blocks"
msgstr "Lese {1} von {0} Blöcken"
"#;

    #[test]
    fn parser_reads_pairs_and_skips_the_rest() {
        let t = parse_po(GOOD);
        assert_eq!(t.get("Settings").map(String::as_str), Some("Einstellungen"));
        assert_eq!(
            t.get("A long text").map(String::as_str),
            Some("Ein langer Text")
        );
        assert_eq!(
            t.get("Quoted \"word\" and \n newline").map(String::as_str),
            Some("Ange \"wort\" und \n zeile")
        );
        assert_eq!(
            t.get("Reading {} of {} blocks").map(String::as_str),
            Some("Lese {1} von {0} Blöcken")
        );
        // fuzzy, obsolete, empty-msgstr and header entries are all skipped
        assert!(!t.contains_key("fuzzy one"));
        assert!(!t.contains_key("obsolete"));
        assert!(!t.contains_key("untranslated"));
        assert!(!t.contains_key(""));
        assert_eq!(t.len(), 4);
    }

    #[test]
    fn parser_never_panics_on_broken_input() {
        for broken in [
            "",
            "# only comments\n",
            "msgid \"unterminated\n",
            "msgstr \"no msgid before me\"\n",
            "garbage without quotes\n",
            "msgid \"a\"\n", // msgid only, no msgstr
            "\x01\x02 binary-ish\n",
        ] {
            let _ = parse_po(broken);
        }
    }

    #[test]
    fn fill_handles_indexes_positionals_and_strays() {
        assert_eq!(fill("a{}b{}c", &["1", "2"]), "a1b2c");
        assert_eq!(fill("a{1}b{0}c", &["1", "2"]), "a2b1c");
        assert_eq!(fill("{{ literal", &[]), "{ literal");
        assert_eq!(fill("missing {}", &[]), "missing ");
        assert_eq!(fill("stray { and {5}x", &[]), "stray { and x");
    }

    #[test]
    fn placeholders_are_counted() {
        assert_eq!(count_placeholders("Reading {} of {} blocks"), 2);
        assert_eq!(count_placeholders("Lese {1} von {0} Blöcken"), 2);
        assert_eq!(count_placeholders("no placeholders"), 0);
        assert_eq!(count_placeholders("{{ not a placeholder"), 0);
        assert_eq!(count_placeholders("{bad"), 0);
    }

    /// Every msgid of every `.po` is used in the crate's sources (a `.slint`
    /// `@tr`/`tr` call carries it) and carries as many placeholders as its
    /// msgstr — the two halves of the mechanism can never drift apart.
    #[test]
    fn every_po_msgid_is_used_and_placeholder_balanced() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut joined = String::new();
        let mut stack = vec![manifest.join("ui"), manifest.join("src")];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !name.ends_with(".slint") && !name.ends_with(".rs") {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(&path) {
                    joined.push_str(&text);
                    joined.push('\n');
                }
            }
        }
        // A Rust literal may run over lines (`\` at the end of a line).
        let mut whole = String::with_capacity(joined.len());
        let mut parts = joined.split("\\\n");
        whole.push_str(parts.next().unwrap_or_default());
        for p in parts {
            whole.push_str(p.trim_start());
        }
        let joined = whole;
        // Every quoted piece of a line (a search of the whole text per msgid
        // takes half a minute; it is the second try).
        let literals: std::collections::HashSet<&str> = joined
            .lines()
            .flat_map(|l| {
                let mut pieces = Vec::new();
                let (mut from, mut escaped) = (None, false);
                for (i, c) in l.char_indices() {
                    match c {
                        _ if escaped => escaped = false,
                        '\\' => escaped = true,
                        '"' => match from.take() {
                            Some(a) => pieces.push(&l[a..i]),
                            None => from = Some(i + 1),
                        },
                        _ => {}
                    }
                }
                pieces
            })
            .collect();
        for (i, po) in PO_SOURCES.iter().enumerate() {
            let Some(po) = po else { continue };
            let code = crate::config::Language::ALL[i].as_str();
            let table = parse_po(po);
            assert!(!table.is_empty(), "{code}: the table parsed empty");
            for (msgid, msgstr) in &table {
                // On disk a literal carries its quotes and line breaks escaped.
                let escaped = msgid.replace('"', "\\\"").replace('\n', "\\n");
                let used = literals.contains(escaped.as_str())
                    || joined.contains(msgid)
                    || joined.contains(&escaped);
                assert!(used, "{code}: msgid {msgid:?} is not used in any source");
                assert_eq!(
                    count_placeholders(msgid),
                    count_placeholders(msgstr),
                    "{code}: {msgid:?} and its msgstr disagree on placeholders"
                );
            }
        }
    }
}
