//! Two-step unlock (2FA): the plain state row (Fable 066, card P6-V16b).
//!
//! The authenticator secret and the reset-code hash live inside the
//! encrypted vault ([`crate::vault::VaultSecrets`]). This module owns the
//! single row of the plain `second_factor` table (migration 9), which holds
//! only what must be readable or writable without the password:
//!
//! - `enabled` / `reset_kind`: **hints** for the lock screen (show the code
//!   field, and which "Lost your authenticator?" form). The vault is the
//!   truth: deleting or flipping a hint bypasses nothing.
//! - `failed` / `wait_until`: the wrong-code counter and its backoff. They
//!   are saved so that restarting the app does not reset them.
//! - `last_step`: the last accepted time step, so a watched code cannot be
//!   used again. A code alone can open the spending window, with no
//!   password present, so this cannot live in the vault.
//!
//! Nothing here is secret. Every read is lenient (AGENTS rule 5): a missing
//! row or a damaged value reads as the default, never a panic, and every
//! write puts the row back first.

use rusqlite::OptionalExtension;
use rusqlite::types::Value;

use crate::db::WalletDb;
use crate::error::StoreError;

/// Wrong codes in a row that are free before the first wait.
pub const CODE_FREE_TRIES: u32 = 5;
/// The first wait (seconds); it doubles with every further wrong code.
pub const CODE_WAIT_BASE_SECS: u64 = 30;
/// The longest wait (seconds): 15 minutes.
pub const CODE_WAIT_MAX_SECS: u64 = 900;

/// How the owner turns two-step unlock off after losing the authenticator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetKind {
    /// With the password and the wallet's recovery words.
    Words,
    /// With the password and the one reset code shown at setup (a wallet
    /// made only from imported keys has no words).
    Code,
}

impl ResetKind {
    /// The text stored in the `reset_kind` column.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ResetKind::Words => "words",
            ResetKind::Code => "code",
        }
    }

    /// Parse the column text; anything else is `None`.
    #[must_use]
    pub fn from_text(s: &str) -> Option<Self> {
        match s {
            "words" => Some(ResetKind::Words),
            "code" => Some(ResetKind::Code),
            _ => None,
        }
    }

    /// The byte stored in the vault's reset record.
    #[must_use]
    pub fn as_byte(self) -> u8 {
        match self {
            ResetKind::Words => 1,
            ResetKind::Code => 2,
        }
    }

    /// Parse the vault byte; anything else is `None`.
    #[must_use]
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(ResetKind::Words),
            2 => Some(ResetKind::Code),
            _ => None,
        }
    }
}

/// The plain two-step state (one row).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SecondFactorState {
    /// Hint: two-step unlock is on (the vault decides).
    pub enabled: bool,
    /// Hint: which reset form the lock screen offers.
    pub reset_kind: Option<ResetKind>,
    /// Wrong codes (or reset tries) in a row.
    pub failed: u32,
    /// Unix seconds before which no code is checked (0 = no wait).
    pub wait_until: u64,
    /// The last accepted time step.
    pub last_step: Option<u64>,
}

/// The wait that follows the `failed`-th wrong code in a row: none for the
/// first four, then 30 s doubling to 15 minutes (30, 60, 120, 240, 480, 900).
#[must_use]
pub fn code_wait_secs(failed: u32) -> u64 {
    if failed < CODE_FREE_TRIES {
        return 0;
    }
    // Six doublings already exceed the cap, so the shift is bounded.
    let doublings = (failed - CODE_FREE_TRIES).min(6);
    (CODE_WAIT_BASE_SECS << doublings).min(CODE_WAIT_MAX_SECS)
}

const ENSURE_ROW: &str = "INSERT OR IGNORE INTO second_factor (id) VALUES (1)";
const SELECT_ROW: &str =
    "SELECT enabled, reset_kind, failed, wait_until, last_step FROM second_factor WHERE id = 1";

/// A column as a non-negative integer; anything else (NULL, text, a blob, a
/// negative number) is `None`.
fn non_negative(v: &Value) -> Option<u64> {
    match v {
        Value::Integer(i) => u64::try_from(*i).ok(),
        _ => None,
    }
}

/// SQLite integers are signed 64-bit: clamp instead of wrapping.
fn to_sql_int(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

impl WalletDb {
    /// Read the plain two-step state. A missing row, or a value that is not
    /// what this module writes, reads as the default.
    pub fn second_factor_state(&self) -> Result<SecondFactorState, StoreError> {
        read_state(self.conn())
    }

    /// Write the lock-screen hints.
    pub fn set_second_factor_hint(
        &self,
        enabled: bool,
        reset_kind: Option<ResetKind>,
    ) -> Result<(), StoreError> {
        let conn = self.conn();
        conn.execute(ENSURE_ROW, [])?;
        conn.execute(
            "UPDATE second_factor SET enabled = ?1, reset_kind = ?2 WHERE id = 1",
            rusqlite::params![i64::from(enabled), reset_kind.map(ResetKind::as_str)],
        )?;
        Ok(())
    }

    /// A code was accepted: the counter and the wait are cleared, and
    /// `step` (when given) becomes the last accepted step unless a later
    /// one is already stored.
    pub fn record_code_ok(&self, step: Option<u64>) -> Result<(), StoreError> {
        let tx = self.conn().unchecked_transaction()?;
        tx.execute(ENSURE_ROW, [])?;
        let last = read_state(&tx)?.last_step;
        let next = match (last, step) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        tx.execute(
            "UPDATE second_factor SET failed = 0, wait_until = 0, last_step = ?1 WHERE id = 1",
            rusqlite::params![next.map(to_sql_int)],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// A code (or a reset try) was wrong: count it and start the wait that
    /// goes with the new count (see [`code_wait_secs`]). Committed before
    /// this returns, so the caller can answer only after the strike is on
    /// disk. Returns the new state.
    pub fn record_code_fail(&self, now_unix: u64) -> Result<SecondFactorState, StoreError> {
        let tx = self.conn().unchecked_transaction()?;
        tx.execute(ENSURE_ROW, [])?;
        let mut state = read_state(&tx)?;
        state.failed = state.failed.saturating_add(1);
        let wait = code_wait_secs(state.failed);
        state.wait_until = if wait == 0 {
            0
        } else {
            now_unix.saturating_add(wait)
        };
        tx.execute(
            "UPDATE second_factor SET failed = ?1, wait_until = ?2 WHERE id = 1",
            rusqlite::params![i64::from(state.failed), to_sql_int(state.wait_until)],
        )?;
        tx.commit()?;
        Ok(state)
    }

    /// Two-step unlock was turned off (or reset): hints off, counter, wait
    /// and last step cleared.
    pub fn clear_second_factor_state(&self) -> Result<(), StoreError> {
        clear_state(self.conn())
    }
}

/// [`WalletDb::clear_second_factor_state`] on `conn` (a transaction of the
/// vault's own, P6-X140).
pub(crate) fn clear_state(conn: &rusqlite::Connection) -> Result<(), StoreError> {
    conn.execute(ENSURE_ROW, [])?;
    conn.execute(
        "UPDATE second_factor SET enabled = 0, reset_kind = NULL, failed = 0, \
         wait_until = 0, last_step = NULL WHERE id = 1",
        [],
    )?;
    Ok(())
}

fn read_state(conn: &rusqlite::Connection) -> Result<SecondFactorState, StoreError> {
    let row: Option<(Value, Value, Value, Value, Value)> = conn
        .query_row(SELECT_ROW, [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    let Some((enabled, reset_kind, failed, wait_until, last_step)) = row else {
        return Ok(SecondFactorState::default());
    };
    Ok(SecondFactorState {
        enabled: non_negative(&enabled).is_some_and(|v| v != 0),
        reset_kind: match &reset_kind {
            Value::Text(s) => ResetKind::from_text(s),
            _ => None,
        },
        failed: non_negative(&failed)
            .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
            .unwrap_or(0),
        wait_until: non_negative(&wait_until).unwrap_or(0),
        last_step: non_negative(&last_step),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_table() {
        let want: [(u32, u64); 12] = [
            (0, 0),
            (1, 0),
            (4, 0),
            (5, 30),
            (6, 60),
            (7, 120),
            (8, 240),
            (9, 480),
            (10, 900),
            (11, 900),
            (64, 900),
            (u32::MAX, 900),
        ];
        for (failed, secs) in want {
            assert_eq!(code_wait_secs(failed), secs, "failed = {failed}");
        }
    }

    #[test]
    fn reset_kind_round_trips() {
        for k in [ResetKind::Words, ResetKind::Code] {
            assert_eq!(ResetKind::from_text(k.as_str()), Some(k));
            assert_eq!(ResetKind::from_byte(k.as_byte()), Some(k));
        }
        assert_eq!(ResetKind::from_text("Words"), None);
        assert_eq!(ResetKind::from_text(""), None);
        assert_eq!(ResetKind::from_byte(0), None);
        assert_eq!(ResetKind::from_byte(3), None);
    }
}
