//! P6-L0: languages — the Rust side of the translation mechanism.
//!
//! Slint texts are translated by the compiler (`@tr` in `.slint` files plus
//! the bundled `.po` tables, `build.rs`); this module carries the SAME texts
//! for the RUST side: `tr` returns a text in the current language, and
//! `tr_args` does the same for texts with placeholders. Both screens' Rust
//! texts (the settings screen's error lines) go through here.
//!
//! English costs nothing: no table lookup, no allocation — `tr` borrows
//! the literal. Another language's texts come from ONE compact table —
//! `lang/rust-table.bin` (P6-X163): every Rust-side msgid stands once, then
//! one translation per language, derived from the 25 `.po` files (which stay
//! the source of truth — Slint still bundles them for its own strings,
//! `build.rs`). A msgid is Rust-side when Rust code can hand it to
//! `tr` / `tr_args` / `tr_dyn`: it stands as a string literal in any crate's
//! Rust code (a template's named placeholder `{asset}` reads as `{}` in the
//! `.po` file), or it is one of the templates the `.po` tool marks for the
//! core. The table is parsed ONCE, when the first non-English language is
//! chosen (`select`); no input can panic it. A missing text or a wrong
//! number of placeholders falls back to English.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// The Rust-side texts: every msgid once, then one translation per
/// language (P6-X163). Written by `cargo xtask i18n-table write` from the
/// 25 `.po` files; the gate's `i18n table` step fails when the two
/// disagree.
const TABLE: &[u8] = include_bytes!("../lang/rust-table.bin");

/// The current language's index into `Language::ALL` (0 = English).
static CURRENT: AtomicU8 = AtomicU8::new(0);

/// A parsed table (msgid → msgstr), shared read-only across threads.
type Table = Arc<HashMap<String, String>>;

/// The parsed table, one column per non-English language, in the order the
/// binary carries them (code → table). Parsed once; `None` if the bytes do
/// not parse (the texts then fall back to English, as a missing one does).
static COLUMNS: OnceLock<Option<Vec<(String, Table)>>> = OnceLock::new();

/// The table's columns (lazy).
fn columns() -> &'static Option<Vec<(String, Table)>> {
    COLUMNS.get_or_init(|| parse_table(TABLE))
}

/// The parsed tables, one per non-English language (`None` until chosen).
static TABLES: OnceLock<Mutex<Vec<Option<Table>>>> = OnceLock::new();

/// The per-language tables (lazy).
fn tables() -> &'static Mutex<Vec<Option<Table>>> {
    TABLES.get_or_init(|| Mutex::new(vec![None; crate::config::Language::ALL.len()]))
}

/// The column for language index `i` (its code must stand in the table).
fn column_for(i: usize) -> Option<Table> {
    let code = crate::config::Language::ALL
        .get(i)
        .map(crate::config::Language::as_str)?;
    let cols = columns().as_deref()?;
    cols.iter().find(|(c, _)| c == code).map(|(_, t)| t.clone())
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
        let Some(col) = column_for(i) else {
            return false;
        };
        let mut tables = tables().lock().unwrap_or_else(|p| p.into_inner());
        if tables[i].is_none() {
            tables[i] = Some(col);
        }
    }
    CURRENT.store(i as u8, Ordering::Relaxed);
    let _ = slint::select_bundled_translation(code);
    if SLINT_UP.load(Ordering::Relaxed) {
        han_fonts(lang);
    }
    true
}

/// The first component exists ([`sync_with_slint`]).
static SLINT_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// P6-X154 (the owner's rc3j test): on Windows the system's answer for a
/// Chinese character is one font, a Japanese one on most machines, and a
/// character it lacks (U+7B80 in the language list) drew as a box. These
/// families are asked one after the other, each character by the first that
/// has it: a Chinese font first, for the Japanese interface a Japanese one.
/// All are part of Windows; a missing one is skipped.
#[cfg(windows)]
fn han_fonts(lang: crate::config::Language) {
    use slint::fontique_011::{fontique, shared_collection};
    let chinese = ["Microsoft YaHei UI", "Microsoft YaHei"];
    let japanese = ["Yu Gothic UI", "Yu Gothic", "Meiryo UI"];
    let order: Vec<&str> = if lang.as_str() == "ja" {
        japanese.into_iter().chain(chinese).collect()
    } else {
        chinese.into_iter().chain(japanese).collect()
    };
    let mut fonts = shared_collection();
    let ids: Vec<_> = order.iter().filter_map(|n| fonts.family_id(n)).collect();
    if !ids.is_empty() {
        let han = fontique::FallbackKey::new(fontique::Script::from_bytes(*b"Hani"), None);
        fonts.set_fallbacks(han, ids.into_iter());
    }
}

#[cfg(not(windows))]
fn han_fonts(_lang: crate::config::Language) {}

/// Re-apply the current language to the Slint texts. The bundled translation
/// table registers when the FIRST component instance exists, so a language
/// chosen before the `App` is built (the boot-time [`select`]) needs this
/// once, right after the first component is created. Cheap: the table is
/// already cached and Slint only re-points the selection (English included —
/// it costs nothing).
pub fn sync_with_slint() {
    let lang = crate::config::Language::from_index(CURRENT.load(Ordering::Relaxed) as i32);
    let _ = slint::select_bundled_translation(lang.as_str());
    SLINT_UP.store(true, Ordering::Relaxed);
    han_fonts(lang);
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

/// Like [`tr`] for a sentence that is not a `&'static str`: the words of a
/// lower layer (a Core `Display`, a password rule's sentence) reach the
/// screen at the moment it is shown. The WHOLE sentence is looked up first,
/// then the template it was built from ("All mints of {} are already used.
/// …"); a sentence with neither is shown as it is. English is the sentence
/// itself.
#[must_use]
pub fn tr_dyn(text: &str) -> String {
    let i = CURRENT.load(Ordering::Relaxed) as usize;
    if i == 0 || text.is_empty() {
        return text.to_owned();
    }
    let table = tables().lock().unwrap_or_else(|p| p.into_inner())[i].clone();
    match table {
        Some(table) => built_lookup(&table, text, true),
        None => text.to_owned(),
    }
}

/// [`tr_dyn`]'s lookup. Parts of a built sentence that are sentences of
/// their own ("{}. A peer rejected it ({}). {}. {}") are looked up too, but
/// only long ones: an asset may be named like a short text.
fn built_lookup(table: &HashMap<String, String>, text: &str, parts: bool) -> String {
    const SENTENCE: usize = 30;
    if let Some(s) = table.get(text)
        && !s.is_empty()
        && count_placeholders(s) == count_placeholders(text)
    {
        return s.clone();
    }
    if !parts {
        return text.to_owned();
    }
    let best = table
        .iter()
        .filter(|(en, s)| {
            count_placeholders(en) > 0 && count_placeholders(en) == count_placeholders(s)
        })
        .filter_map(|(en, s)| built_from(en, text).map(|args| (en.len(), en, s, args)))
        .max_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    let Some((_, _, s, args)) = best else {
        return by_sentences(table, text).unwrap_or_else(|| text.to_owned());
    };
    let args: Vec<String> = args
        .into_iter()
        .map(|a| {
            if a.len() >= SENTENCE {
                built_lookup(table, a, false)
            } else {
                a.to_owned()
            }
        })
        .collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    fill(s, &args)
}

/// Sentences a lower layer put together ("Sent — waiting …. The coins stay …"):
/// each one has to be known.
fn by_sentences(table: &HashMap<String, String>, text: &str) -> Option<String> {
    let parts: Vec<&str> = text.split(". ").collect();
    let last = parts.len() - 1;
    if last == 0 {
        return None;
    }
    let known = parts
        .iter()
        .map(|p| {
            let p = p.trim_end_matches('.');
            table
                .get(p)
                .or_else(|| table.get(format!("{p}.").as_str()))
                .filter(|s| !s.is_empty() && count_placeholders(s) == 0)
        })
        .collect::<Option<Vec<_>>>()?;
    let mut out = String::new();
    for (i, s) in known.iter().enumerate() {
        let s = s.trim_end_matches('.');
        out.push_str(s);
        let wide = s
            .chars()
            .last()
            .is_some_and(|c| ('\u{3000}'..='\u{9fff}').contains(&c));
        if s.ends_with('。') || (i == last && !text.ends_with('.')) {
        } else if wide {
            out.push('。');
        } else {
            out.push_str(if i == last { "." } else { ". " });
        }
    }
    Some(out)
}

/// The arguments that make `template` into `text`, if any. Only templates
/// with positional `{}` and enough words of their own to be recognised.
fn built_from<'a>(template: &str, text: &'a str) -> Option<Vec<&'a str>> {
    const OWN_LETTERS: usize = 12;
    let own: Vec<&str> = template.split("{}").collect();
    if own.iter().any(|p| p.contains(['{', '}']))
        || own
            .iter()
            .flat_map(|p| p.chars())
            .filter(|c| c.is_alphabetic())
            .count()
            < OWN_LETTERS
    {
        return None;
    }
    let (first, rest) = own.split_first()?;
    let (last, middle) = rest.split_last()?;
    let mut left = text.strip_prefix(first)?.strip_suffix(last)?;
    let mut args = Vec::with_capacity(rest.len());
    for p in middle {
        if p.is_empty() {
            return None;
        }
        let (arg, after) = left.split_once(p)?;
        args.push(arg);
        left = after;
    }
    args.push(left);
    args.iter().all(|a| !a.is_empty()).then_some(args)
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
/// entries (unreviewed) are skipped, so are entries with a context (only the
/// Slint side has those), as is an entry with an empty msgid (the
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
        } else if line.starts_with("msgctxt ") {
            next_fuzzy = true;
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

/// The table's magic (`cargo xtask i18n-table write` writes it).
const TABLE_MAGIC: &[u8; 6] = b"RLGTR1";

/// Parse the compact table into one map per language (code → msgid → text):
/// magic, then the language codes, then every msgid once and — per language —
/// its translation (absent when zero-length). No input can panic it: a bad
/// byte simply makes the table smaller or unparsable.
pub fn parse_table(data: &[u8]) -> Option<Vec<(String, Table)>> {
    if data.len() < 10 || &data[..6] != TABLE_MAGIC {
        return None;
    }
    let mut off = 6;
    let n_langs = read_u32(data, &mut off)? as usize;
    let mut codes = Vec::with_capacity(n_langs);
    for _ in 0..n_langs {
        if data.len() < off + 1 {
            return None;
        }
        let clen = data[off] as usize;
        off += 1;
        if clen == 0 || data.len() < off + clen {
            return None;
        }
        let code = std::str::from_utf8(&data[off..off + clen])
            .ok()
            .map(ToOwned::to_owned)?;
        off += clen;
        codes.push(code);
    }
    let n_entries = read_u32(data, &mut off)? as usize;
    let mut cols: Vec<HashMap<String, String>> = (0..n_langs).map(|_| HashMap::new()).collect();
    for _ in 0..n_entries {
        let len = read_u32(data, &mut off)? as usize;
        if data.len() < off + len {
            return None;
        }
        let msgid = std::str::from_utf8(&data[off..off + len])
            .ok()
            .map(ToOwned::to_owned)?;
        off += len;
        for col in &mut cols {
            let tlen = read_u32(data, &mut off)? as usize;
            if data.len() < off + tlen {
                return None;
            }
            if tlen > 0 {
                let text = std::str::from_utf8(&data[off..off + tlen])
                    .ok()
                    .map(ToOwned::to_owned)?;
                col.insert(msgid.clone(), text);
            }
            off += tlen;
        }
    }
    Some(
        codes
            .into_iter()
            .zip(cols)
            .map(|(c, m)| (c, Arc::new(m)))
            .collect(),
    )
}

/// One little-endian u32 at `*off` (advancing it).
fn read_u32(b: &[u8], off: &mut usize) -> Option<u32> {
    if b.len() < *off + 4 {
        return None;
    }
    let v = u32::from_le_bytes([b[*off], b[*off + 1], b[*off + 2], b[*off + 3]]);
    *off += 4;
    Some(v)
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

msgctxt "window"
msgid "Settings"
msgstr "Fenster"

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
        // fuzzy, obsolete, context, empty-msgstr and header entries are all skipped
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

    /// Every table entry carries as many placeholders as its msgid, and
    /// every column is a language that stands in `Language::ALL` (the files
    /// are written by a script from the texts that stand in the sources; a
    /// msgid no source has any more is harmless).
    #[test]
    fn every_table_entry_is_placeholder_balanced() {
        let cols = parse_table(TABLE).expect("the embedded table parses");
        assert!(!cols.is_empty(), "the table has no languages at all");
        for (code, table) in &cols {
            let lang = crate::config::Language::from_name(code);
            assert!(
                matches!(lang, Some(l) if l != crate::config::Language::English),
                "{code}: the table carries a column for a language it should not"
            );
            assert!(!table.is_empty(), "{code}: the column parsed empty");
            for (msgid, msgstr) in table.iter() {
                assert_eq!(
                    count_placeholders(msgid),
                    count_placeholders(msgstr),
                    "{code}: {msgid:?} and its msgstr disagree on placeholders"
                );
            }
        }
    }

    /// For EVERY Rust-side msgid and every language, the table gives the
    /// SAME string as parsing the `.po` file (read from the tree; the table
    /// is derived from it, and the gate keeps the two agreeing).
    #[test]
    fn the_table_agrees_with_the_po_files() {
        let cols = parse_table(TABLE).expect("the embedded table parses");
        assert_eq!(cols.len(), 25, "one column per non-English language");
        for (code, table) in &cols {
            let po_path = format!(
                "{}/lang/{code}/LC_MESSAGES/rl-gui.po",
                env!("CARGO_MANIFEST_DIR")
            );
            let src =
                std::fs::read_to_string(&po_path).unwrap_or_else(|e| panic!("{po_path}: {e}"));
            let po = parse_po(&src);
            for (msgid, msgstr) in table.iter() {
                assert_eq!(
                    po.get(msgid).map(String::as_str),
                    Some(msgstr.as_str()),
                    "{code}: {msgid:?} disagrees with the .po file"
                );
            }
        }
    }

    #[test]
    fn table_parser_never_panics_on_broken_input() {
        for broken in [
            b"" as &[u8],
            b"notatable" as &[u8],
            b"RLGTR1\x01\x02\x03\x04" as &[u8],
            b"RLGTR1\x00\x00\x00\x05de" as &[u8],
            &TABLE[..TABLE.len() - 1],
            &TABLE[1..],
        ] {
            let _ = parse_table(broken);
        }
    }

    #[test]
    fn a_built_sentence_is_found_by_its_template() {
        let table: HashMap<String, String> = [
            (
                "{}. A peer rejected it ({}). {}. {}",
                "{}. Ein Peer ({}) lehnte ab. {}. {}",
            ),
            (
                "All mints of {} are already used. Nothing was spent.",
                "Alle Prägungen von {} sind verbraucht.",
            ),
            (
                "This payment may still go through; check Activity",
                "Geht vielleicht noch durch",
            ),
            (
                "The coins stay reserved until it confirms",
                "Die Coins bleiben reserviert",
            ),
            ("Sent — waiting for the network to confirm it", "Gesendet"),
            ("Fee", "Gebühr"),
            ("{} of {}", "{} von {}"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
        .collect();
        let dyn_ = |t: &str| built_lookup(&table, t, true);
        // The asset's name stays what it is, whatever it is called.
        assert_eq!(
            dyn_("All mints of Fee are already used. Nothing was spent."),
            "Alle Prägungen von Fee sind verbraucht."
        );
        // Its long parts are sentences of their own.
        let built = "Sent — waiting for the network to confirm it. A peer rejected it (a. b). This payment may still go through; check Activity. The coins stay reserved until it confirms";
        assert_eq!(
            dyn_(built),
            "Gesendet. Ein Peer (a. b) lehnte ab. Geht vielleicht noch durch. Die Coins bleiben reserviert"
        );
        // Two sentences put together without a template of their own.
        assert_eq!(
            dyn_(
                "Sent — waiting for the network to confirm it. The coins stay reserved until it confirms"
            ),
            "Gesendet. Die Coins bleiben reserviert"
        );
        assert_eq!(dyn_("Fee. Something else"), "Fee. Something else");
        assert_eq!(dyn_("unknown words 3 of 4"), "unknown words 3 of 4");
        assert_eq!(dyn_("3 of 4"), "3 of 4", "too few words of its own");
        assert_eq!(
            built_from("{}. A peer rejected it ({}). {}. {}", built),
            Some(vec![
                "Sent — waiting for the network to confirm it",
                "a. b",
                "This payment may still go through; check Activity",
                "The coins stay reserved until it confirms",
            ])
        );
        assert_eq!(
            built_from("The {0} of the template {1}", "The a of the template b"),
            None
        );
    }
}
