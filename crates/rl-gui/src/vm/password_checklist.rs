//! The password checklist (P6-V20, finding 064 DECIDED): one state type for
//! the four places a new password is set (Create, Restore from words,
//! Import, Change password).
//!
//! It holds rl-core's own [`PasswordReport`] — every edit runs
//! [`rl_core::password_rule::check`], the function the Core enforces with
//! (`CoreError::WeakPassword`), so the checklist and the Core cannot differ
//! (Unicode letters/digits, "special" = printable and not a letter, digit
//! or space, NFC: all in rl-core). The report is booleans only; no copy of
//! the password is kept here.

use rl_core::api::PasswordProblem;
use rl_core::password_rule::{self, PasswordReport};

/// The line under the list when all five lines are met but the password is
/// on the common list or contains the wallet's name.
pub const TOO_COMMON: &str = "This password is too common. Choose another.";

/// The notice after unlocking a wallet whose password fails today's rule
/// (finding 064 item 7: existing wallets are warned, never forced).
pub const WEAK_UNLOCK_NOTICE: &str = "Your password is shorter than Raptor Lite now \
                                      recommends. Change it in Settings → Security.";

/// The Security page line while such a wallet is unlocked.
pub const WEAK_SECURITY_LINE: &str = "Your password is shorter than Raptor Lite now \
                                      recommends. Change it below.";

/// The checklist state for one new-password field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasswordChecklist {
    report: PasswordReport,
}

impl Default for PasswordChecklist {
    /// The empty field (rl-core's report for "").
    fn default() -> Self {
        Self {
            report: password_rule::check("", ""),
        }
    }
}

impl PasswordChecklist {
    /// The password (or the wallet name it is judged against) changed:
    /// judge it again with rl-core's rule.
    pub fn edited(&mut self, password: &str, wallet_name: &str) {
        self.report = password_rule::check(password, wallet_name);
    }

    /// Back to the empty-field state (the field was cleared).
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// rl-core's report for the current field content.
    #[must_use]
    pub const fn report(&self) -> PasswordReport {
        self.report
    }

    /// Core's rule passes: Save may be enabled.
    #[must_use]
    pub const fn ok(&self) -> bool {
        self.report.is_ok()
    }

    /// The line under the list ("" = none).
    #[must_use]
    pub fn note(&self) -> String {
        let r = &self.report;
        if r.too_long {
            PasswordProblem::TooLong.to_string()
        } else if r.all_whitespace {
            crate::i18n::tr_dyn(&PasswordProblem::AllWhitespace.to_string())
        } else if r.checklist_met() && r.too_common() {
            crate::i18n::tr(TOO_COMMON).into_owned()
        } else {
            String::new()
        }
    }

    /// The UI struct the checklist component draws.
    #[must_use]
    pub fn to_ui(&self) -> crate::PasswordChecks {
        let r = &self.report;
        crate::PasswordChecks {
            long: r.long_enough && !r.too_long,
            upper: r.has_upper,
            lower: r.has_lower,
            digit: r.has_digit,
            special: r.has_special,
            ok: self.ok(),
            note: self.note().into(),
        }
    }
}

/// The field error a Save press shows when the rule fails (`None` = the
/// password may be set). The message names the rule, never the password.
#[must_use]
pub fn problem_message(password: &str, wallet_name: &str) -> Option<String> {
    let r = password_rule::check(password, wallet_name);
    match r.problem() {
        None => None,
        Some(PasswordProblem::Common | PasswordProblem::ContainsWalletName) => {
            Some(crate::i18n::tr(TOO_COMMON).into_owned())
        }
        Some(p) => Some(crate::i18n::tr_dyn(&p.to_string())),
    }
}

/// Judge a password typed at UNLOCK (never refused there): does it fail
/// today's rule? Used only for the in-memory notice (P6-V20: nothing about
/// the password's strength is written to disk, logs or events). The wallet
/// name is not known to the GUI at unlock, so the name check is skipped.
#[must_use]
pub fn fails_rule_at_unlock(password: &str) -> bool {
    !password_rule::check(password, "").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strong_password_turns_everything_green() {
        let mut c = PasswordChecklist::default();
        c.edited("Gu7$hYp2!kMz", "main");
        let ui = c.to_ui();
        assert!(ui.long && ui.upper && ui.lower && ui.digit && ui.special && ui.ok);
        assert_eq!(ui.note.as_str(), "");
    }

    #[test]
    fn password123_is_five_green_and_too_common() {
        let mut c = PasswordChecklist::default();
        c.edited("Password123!", "main");
        let ui = c.to_ui();
        assert!(ui.long && ui.upper && ui.lower && ui.digit && ui.special);
        assert!(!ui.ok);
        assert_eq!(ui.note.as_str(), TOO_COMMON);
    }

    #[test]
    fn wallet_name_is_refused_with_five_green() {
        let mut c = PasswordChecklist::default();
        c.edited("Kestrel#2026qz", "kestrel");
        assert!(c.report().checklist_met());
        assert!(!c.ok());
        assert_eq!(c.note(), TOO_COMMON);
        // The same text for another wallet name passes.
        c.edited("Kestrel#2026qz", "main");
        assert!(c.ok());
    }

    #[test]
    fn whitespace_and_too_long_get_their_line() {
        let mut c = PasswordChecklist::default();
        c.edited(&" ".repeat(16), "main");
        assert!(!c.ok());
        assert_eq!(c.note(), PasswordProblem::AllWhitespace.to_string());
        let long = format!("Aa1!{}", "x".repeat(300));
        c.edited(&long, "main");
        assert!(!c.ok());
        assert!(!c.to_ui().long, "over 256 is not a met length line");
        assert_eq!(c.note(), PasswordProblem::TooLong.to_string());
        c.clear();
        assert_eq!(c.to_ui(), PasswordChecklist::default().to_ui());
    }

    #[test]
    fn problem_message_never_echoes_the_password() {
        for pw in ["", "short", "Password123!", "aaaaaaaaaaaaaaaa"] {
            let m = problem_message(pw, "main").expect("refused");
            assert!(pw.is_empty() || !m.contains(pw), "{m}");
        }
        assert_eq!(problem_message("Gu7$hYp2!kMz", "main"), None);
    }

    #[test]
    fn unlock_judgement() {
        assert!(fails_rule_at_unlock("short"));
        assert!(fails_rule_at_unlock("Password123!"));
        assert!(!fails_rule_at_unlock("Gu7$hYp2!kMz"));
    }
}
