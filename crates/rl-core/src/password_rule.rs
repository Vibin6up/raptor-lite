//! The new-password rule (finding 064, card P6-V09; PLAN §6.2).
//!
//! One pure function, [`check`], judges a password the user wants to SET
//! (Create, Restore from any source, Import, Change password). The Core
//! enforces it through [`enforce`] (→ [`CoreError::WeakPassword`]) and the
//! GUI calls the same [`check`] on every keystroke for its checklist, so the
//! two can never disagree. Unlock never runs the rule: an existing wallet
//! always opens with its existing password, however weak.
//!
//! **The rule (the owner, 11-22).** After Unicode NFC normalisation the
//! password needs all five checklist lines:
//! 1. at least [`MIN_CHARS`] (12) characters;
//! 2. an upper-case letter; 3. a lower-case letter (Unicode case: an
//!    accented capital counts);
//! 4. a number (any Unicode numeric character);
//! 5. a special character: printable, not a letter, digit or whitespace
//!    (control and invisible format characters do not count).
//!
//! It is also refused when empty, all whitespace, longer than
//! [`MAX_CHARS`] (256), when it contains the wallet's name (names of three
//! or more characters, compared case-insensitively and with leetspeak
//! undone), or when it is **common** — even with all five lines met
//! (`Password123!` meets all five and is refused).
//!
//! **"Common", without downloading a list.** The composition rule already
//! refuses most entries of public top-10k lists as typed (they are short or
//! one- or two-class). What gets through is a base word dressed up to pass:
//! `Password123!`, `P@ssw0rd2024!`, `!Qwerty12345`. So the check is:
//! - normalise: NFC, lower case;
//! - strip the leading and trailing digits/symbols/spaces ("decoration");
//! - undo common leetspeak (`0→o 1→i/l 3→e 4→a 5→s 7→t @→a $→s`) and drop
//!   the separators ` - _ .`;
//! - refuse when what is left equals an entry of the embedded base-word
//!   list (`password_common.txt`, several hundred entries: the classics,
//!   keyboard walks, months and seasons, names, crypto and wallet words) —
//!   the entries go through the same normalisation;
//! - or when the password is mostly one repeated character, a repeated
//!   unit (`abcabcabc`), a sequential run (`abcdefgh`) or a keyboard walk
//!   (`!QAZ2wsx#EDC4rfv`): at least 80 % of neighbouring characters are the
//!   same key, the next/previous code point, or adjacent on a US keyboard.
//!
//! Secret discipline: every normalised copy of the password is
//! `Zeroizing`; [`PasswordReport`] holds only booleans; nothing here logs.

use std::collections::HashSet;
use std::sync::OnceLock;

use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use crate::api::{CoreError, PasswordProblem};

/// Minimum length in characters (after NFC).
pub const MIN_CHARS: usize = 12;
/// Maximum length in characters (after NFC).
pub const MAX_CHARS: usize = 256;
/// A wallet name shorter than this (in characters) is not searched for in
/// the password: a one- or two-letter name would refuse half of all
/// passwords.
pub const MIN_NAME_CHARS_CHECKED: usize = 3;

/// The embedded common base-word list (see the module docs).
const COMMON_LIST: &str = include_str!("password_common.txt");

/// What [`check`] found: one flag per checklist line plus the unlisted
/// checks. Booleans only — no password material (safe to `Debug`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PasswordReport {
    /// Line 1: at least [`MIN_CHARS`] characters.
    pub long_enough: bool,
    /// Line 2: an upper-case letter.
    pub has_upper: bool,
    /// Line 3: a lower-case letter.
    pub has_lower: bool,
    /// Line 4: a number.
    pub has_digit: bool,
    /// Line 5: a special character.
    pub has_special: bool,
    /// The password is empty.
    pub empty: bool,
    /// The password is non-empty and only whitespace.
    pub all_whitespace: bool,
    /// More than [`MAX_CHARS`] characters.
    pub too_long: bool,
    /// The password contains the wallet's name.
    pub contains_wallet_name: bool,
    /// The password is common (list base word, repeat, sequence or walk).
    pub common: bool,
}

impl PasswordReport {
    /// All five checklist lines are met.
    pub const fn checklist_met(&self) -> bool {
        self.long_enough && self.has_upper && self.has_lower && self.has_digit && self.has_special
    }

    /// The one "This password is too common" line under the checklist:
    /// on the common list, or containing the wallet's name.
    pub const fn too_common(&self) -> bool {
        self.common || self.contains_wallet_name
    }

    /// The first rule the password breaks, in the order the user fixes
    /// them; `None` when it may be set.
    pub const fn problem(&self) -> Option<PasswordProblem> {
        if self.empty {
            Some(PasswordProblem::Empty)
        } else if self.all_whitespace {
            Some(PasswordProblem::AllWhitespace)
        } else if self.too_long {
            Some(PasswordProblem::TooLong)
        } else if !self.long_enough {
            Some(PasswordProblem::TooShort)
        } else if !self.has_upper {
            Some(PasswordProblem::NoUpper)
        } else if !self.has_lower {
            Some(PasswordProblem::NoLower)
        } else if !self.has_digit {
            Some(PasswordProblem::NoDigit)
        } else if !self.has_special {
            Some(PasswordProblem::NoSpecial)
        } else if self.contains_wallet_name {
            Some(PasswordProblem::ContainsWalletName)
        } else if self.common {
            Some(PasswordProblem::Common)
        } else {
            None
        }
    }

    /// The password may be set.
    pub const fn is_ok(&self) -> bool {
        self.problem().is_none()
    }
}

/// Judge a new `password` for the wallet called `wallet_name` (pure; cheap
/// enough to run on every keystroke).
pub fn check(password: &str, wallet_name: &str) -> PasswordReport {
    let nfc = nfc(password);
    let mut r = PasswordReport::default();
    let mut count = 0_usize;
    let mut all_ws = true;
    for c in nfc.chars() {
        count += 1;
        all_ws &= c.is_whitespace();
        r.has_upper |= c.is_uppercase();
        r.has_lower |= c.is_lowercase();
        r.has_digit |= c.is_numeric();
        r.has_special |= is_special(c);
    }
    r.empty = count == 0;
    r.all_whitespace = count > 0 && all_ws;
    r.long_enough = count >= MIN_CHARS;
    r.too_long = count > MAX_CHARS;
    if count == 0 || r.too_long {
        // Nothing to compare, or more than the field can take: skip the
        // list work (the length line already refuses it).
        return r;
    }
    let lower = lowercase(&nfc);
    r.contains_wallet_name = contains_name(&lower, wallet_name);
    r.common = is_common(&lower);
    r
}

/// Enforce the rule: `Ok(())` or the first broken rule as
/// [`CoreError::WeakPassword`]. The error names the rule, never the
/// password.
pub fn enforce(password: &str, wallet_name: &str) -> Result<(), CoreError> {
    match check(password, wallet_name).problem() {
        None => Ok(()),
        Some(p) => Err(CoreError::WeakPassword(p)),
    }
}

/// Printable, not a letter, digit or whitespace, and not an invisible
/// format character.
fn is_special(c: char) -> bool {
    !(c.is_alphabetic()
        || c.is_numeric()
        || c.is_whitespace()
        || c.is_control()
        || is_invisible_format(c))
}

/// The common zero-width / direction / soft-hyphen format characters
/// (general category Cf): typed by accident or by a paste, never seen.
const fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

/// Collect `chars` into a `Zeroizing` string whose buffer is reserved up
/// front (`cap` bytes), so the usual case never reallocates and leaves no
/// unwiped copy behind.
fn collect_z(chars: impl Iterator<Item = char>, cap: usize) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(cap));
    for c in chars {
        out.push(c);
    }
    out
}

/// NFC form of `s` (Zeroizing). NFC can grow a string, at most 3x.
pub(crate) fn nfc(s: &str) -> Zeroizing<String> {
    collect_z(s.nfc(), s.len().saturating_mul(3).saturating_add(4))
}

/// Lower-case form (Zeroizing). Lower-casing can grow a string, at most 3x.
fn lowercase(s: &str) -> Zeroizing<String> {
    collect_z(
        s.chars().flat_map(char::to_lowercase),
        s.len().saturating_mul(3).saturating_add(4),
    )
}

/// Undo leetspeak; `one` is what `1` stands for (`i` or `l`).
fn deleet(s: &str, one: char) -> Zeroizing<String> {
    collect_z(
        s.chars().map(|c| match c {
            '0' => 'o',
            '1' => one,
            '3' => 'e',
            '4' | '@' => 'a',
            '5' | '$' => 's',
            '7' => 't',
            other => other,
        }),
        s.len(),
    )
}

/// Drop the separators people put between words.
fn drop_separators(s: &str) -> Zeroizing<String> {
    collect_z(
        s.chars().filter(|c| !matches!(c, ' ' | '-' | '_' | '.')),
        s.len(),
    )
}

/// Strip the leading and trailing non-letters (digits, symbols, spaces).
fn strip_both(s: &str) -> &str {
    s.trim_matches(|c: char| !c.is_alphabetic())
}

/// Strip only the trailing non-letters.
fn strip_trailing(s: &str) -> &str {
    s.trim_end_matches(|c: char| !c.is_alphabetic())
}

/// The base forms of a lower-cased password the list is compared against.
/// Three ways to peel the decoration — (a) strip both ends then undo leet,
/// (b) strip the end only and undo leet in the front (`4dmin2024!`),
/// (c) like (b) then strip the front again (`!4dmin2024`) — each with `1`
/// read as `i` and as `l`, with and without separators.
fn base_forms(lower: &str) -> Vec<Zeroizing<String>> {
    let mut out = Vec::with_capacity(12);
    for one in ['i', 'l'] {
        let a = deleet(strip_both(lower), one);
        let b = deleet(strip_trailing(lower), one);
        let c = Zeroizing::new(strip_both(&b).to_string());
        for f in [a, b, c] {
            let joined = drop_separators(&f);
            out.push(joined);
            out.push(f);
        }
    }
    out
}

/// The normalised base-word set (built once from the embedded list).
fn common_set() -> &'static HashSet<String> {
    static SET: OnceLock<HashSet<String>> = OnceLock::new();
    SET.get_or_init(|| {
        let mut set = HashSet::new();
        for line in COMMON_LIST.lines() {
            let entry = line.trim();
            if entry.is_empty() || entry.starts_with('#') {
                continue;
            }
            let lower = lowercase(&nfc(entry));
            for one in ['i', 'l'] {
                let base = deleet(strip_both(&lower), one);
                let joined = drop_separators(&base);
                if !joined.is_empty() {
                    set.insert(joined.to_string());
                }
            }
        }
        set
    })
}

/// Common: a list base word, or a trivial pattern (see the module docs).
fn is_common(lower: &str) -> bool {
    let set = common_set();
    if base_forms(lower).iter().any(|f| set.contains(f.as_str())) {
        return true;
    }
    is_trivial(lower) || is_trivial(strip_both(lower))
}

/// Mostly one character, a repeated unit, a sequential run or a keyboard
/// walk.
fn is_trivial(s: &str) -> bool {
    let chars: Zeroizing<Vec<char>> = Zeroizing::new(s.chars().collect());
    let n = chars.len();
    if n < 4 {
        return false;
    }
    // Mostly one character, or only a few distinct ones.
    let mut distinct: Vec<char> = Vec::new();
    let mut max_freq = 0_usize;
    for &c in chars.iter() {
        let freq = chars.iter().filter(|&&x| x == c).count();
        max_freq = max_freq.max(freq);
        if !distinct.contains(&c) {
            distinct.push(c);
        }
    }
    let few = distinct.len() <= 3;
    distinct.iter_mut().for_each(|c| *c = '\0');
    if few || max_freq * 2 > n {
        return true;
    }
    // A repeated unit: abcabcabc, Aa1!Aa1!Aa1!.
    if n >= 6 && (1..=n / 2).any(|u| (u..n).all(|i| chars[i] == chars[i % u])) {
        return true;
    }
    // Sequential runs and keyboard walks: >= 80 % easy neighbour pairs.
    let pairs = n - 1;
    let easy = chars.windows(2).filter(|w| easy_pair(w[0], w[1])).count();
    easy * 5 >= pairs * 4
}

/// The same key, the next/previous code point, or keys adjacent on a US
/// keyboard.
fn easy_pair(a: char, b: char) -> bool {
    if (a as i64 - b as i64).abs() <= 1 {
        return true;
    }
    match (key_pos(a), key_pos(b)) {
        (Some((ra, ca)), Some((rb, cb))) => (ra - rb).abs() <= 1 && (ca - cb).abs() <= 1,
        _ => false,
    }
}

/// (row, column) of the key that types `c` on a US layout (shifted symbols
/// map to their key); `None` off the main block.
fn key_pos(c: char) -> Option<(i32, i32)> {
    const ROWS: [&str; 4] = [
        "1234567890-=",
        "qwertyuiop[]\\",
        "asdfghjkl;'",
        "zxcvbnm,./",
    ];
    const SHIFTED: [&str; 4] = [
        "!@#$%^&*()_+",
        "QWERTYUIOP{}|",
        "ASDFGHJKL:\"",
        "ZXCVBNM<>?",
    ];
    for (r, (plain, shifted)) in ROWS.iter().zip(SHIFTED.iter()).enumerate() {
        if let Some(col) = plain.chars().position(|k| k == c) {
            return Some((r as i32, col as i32));
        }
        if let Some(col) = shifted.chars().position(|k| k == c) {
            return Some((r as i32, col as i32));
        }
    }
    None
}

/// The password (lower-cased, NFC) contains the wallet's name: as typed,
/// with leetspeak undone, or with separators dropped.
fn contains_name(lower_pw: &str, wallet_name: &str) -> bool {
    let name = lowercase(&nfc(wallet_name.trim()));
    if name.chars().count() < MIN_NAME_CHARS_CHECKED {
        return false;
    }
    if lower_pw.contains(name.as_str()) {
        return true;
    }
    for one in ['i', 'l'] {
        let pw = deleet(lower_pw, one);
        let nm = deleet(&name, one);
        if pw.contains(nm.as_str()) {
            return true;
        }
        let pw_joined = drop_separators(&pw);
        let nm_joined = drop_separators(&nm);
        if nm_joined.chars().count() >= MIN_NAME_CHARS_CHECKED
            && pw_joined.contains(nm_joined.as_str())
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A compliant, unlisted test password (never a real one).
    const GOOD: &str = "Kp4!zW9#mQ2x";

    #[test]
    fn a_compliant_unlisted_password_passes_every_line() {
        let r = check(GOOD, "w");
        assert!(r.checklist_met(), "{r:?}");
        assert!(!r.too_common(), "{r:?}");
        assert_eq!(r.problem(), None);
        assert!(enforce(GOOD, "w").is_ok());
        assert!(check("Correct-Horse-Battery-7", "default").is_ok());
        assert!(check("Tip: a few Random words 9", "main").is_ok());
    }

    #[test]
    fn each_line_names_its_problem() {
        let table: [(&str, PasswordProblem); 9] = [
            ("", PasswordProblem::Empty),
            (" ", PasswordProblem::AllWhitespace),
            ("            \t ", PasswordProblem::AllWhitespace),
            ("Ab1!efghijk", PasswordProblem::TooShort), // 11 characters
            ("kp4!zw9#mq2x", PasswordProblem::NoUpper),
            ("KP4!ZW9#MQ2X", PasswordProblem::NoLower),
            ("Kpx!zWy#mQqx", PasswordProblem::NoDigit),
            ("Kp4xzW9ymQ2x", PasswordProblem::NoSpecial),
            ("Password123!", PasswordProblem::Common),
        ];
        for (pw, want) in table {
            assert_eq!(check(pw, "w").problem(), Some(want), "{pw:?}");
            assert!(
                matches!(enforce(pw, "w"), Err(CoreError::WeakPassword(p)) if p == want),
                "{pw:?}"
            );
        }
        let long = format!("{GOOD}{}", "x".repeat(MAX_CHARS - GOOD.len() + 1));
        assert_eq!(check(&long, "w").problem(), Some(PasswordProblem::TooLong));
        let max = format!("{GOOD}{}", "Zq9!".repeat((MAX_CHARS - GOOD.len()) / 4));
        assert!(max.chars().count() <= MAX_CHARS);
        assert_eq!(check(&max, "w").problem(), None);
    }

    #[test]
    fn password123_meets_all_five_lines_and_is_still_refused() {
        let r = check("Password123!", "w");
        assert!(r.checklist_met(), "all five lines are green: {r:?}");
        assert!(r.common && r.too_common());
        assert_eq!(r.problem(), Some(PasswordProblem::Common));
    }

    #[test]
    fn decorated_and_leet_base_words_are_common() {
        for pw in [
            "P@ssw0rd2024!",
            "Passw0rd!2345",
            "!Qwerty12345",
            "Qwerty123456!",
            "4Dmin12345!#",
            "Letmein!2024",
            "Trustno1!234",
            "1Qaz2wsx!@#$",
            "Raptoreum2024!",
            "R4pt0r-Lite-99!",
            "Bitcoin#12345",
            "Satoshi!2009#",
            "Welcome-2024!",
            "December2024!",
            "Summer!202424",
            "IloveYou2024!",
        ] {
            let r = check(pw, "w");
            assert!(r.common, "{pw:?} must be common: {r:?}");
        }
    }

    #[test]
    fn repeats_sequences_and_keyboard_walks_are_common() {
        for pw in [
            "Aaaaaaaaaa1!",
            "Aa1!Aa1!Aa1!",
            "abcABCabcABC!1",
            "Abcdefghijk1!",
            "!QAZ2wsx#EDC4rfv",
            "Zxcvbnm,./12!A",
            "1234567890Aa!",
        ] {
            assert!(check(pw, "w").common, "{pw:?} must be common");
        }
    }

    #[test]
    fn the_wallet_name_is_refused_in_any_case_or_leet() {
        for (pw, name) in [
            ("My-Savings-7Q", "savings"),
            ("SAVINGS!9xQz2", "Savings"),
            ("S4vings!9xQz2", "savings"),
            ("Kp4!Hot-Wallet9", "hot wallet"),
        ] {
            let r = check(pw, name);
            assert!(r.contains_wallet_name, "{pw:?} / {name:?}");
            assert_eq!(r.problem(), Some(PasswordProblem::ContainsWalletName));
        }
        // A one- or two-letter name is not searched for.
        assert!(!check("Kp4!zW9#mQ2x", "w").contains_wallet_name);
        assert!(!check("Kp4!zW9#mQ2x", "zW").contains_wallet_name);
    }

    #[test]
    fn unicode_classes_and_nfc_length() {
        // An accented capital counts as upper case; Arabic-Indic digits as
        // a number; a decomposed é counts as ONE character after NFC.
        let composed = "Él\u{e9}phant-9xyz";
        let decomposed = "E\u{301}le\u{301}phant-9xyz";
        let a = check(composed, "w");
        let b = check(decomposed, "w");
        assert_eq!(a, b, "the same visible password, the same report");
        assert!(a.has_upper && a.has_lower && a.has_digit && a.has_special);
        assert!(check("Kp\u{664}!zW#mQ\u{662}xyz", "w").has_digit);
        // 11 visible characters typed decomposed are still 11, not 13.
        assert_eq!(
            check("E\u{301}le\u{301}pha-9xyz", "w").problem(),
            Some(PasswordProblem::TooShort)
        );
        // Invisible format characters and spaces are not "special".
        assert!(!check("Kp4xzW9ymQ2x\u{200B}", "w").has_special);
        assert!(!check("Kp4 zW9 mQ2x", "w").has_special);
        assert!(check("Kp4£zW9ymQ2x", "w").has_special);
    }

    #[test]
    fn report_debug_carries_no_password() {
        let dbg = format!("{:?}", check(GOOD, "w"));
        assert!(!dbg.contains(GOOD));
        assert!(!dbg.contains("Kp4"));
    }

    #[test]
    fn the_embedded_list_is_several_hundred_base_words() {
        let set = common_set();
        assert!(set.len() >= 400, "{} entries", set.len());
        for w in [
            "password",
            "qwerty",
            "raptoreum",
            "bitcoin",
            "trustno",
            "qazwsx",
        ] {
            assert!(set.contains(w), "{w}");
        }
    }
}
