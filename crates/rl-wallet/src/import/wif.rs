//! Standalone WIF import (PLAN §6.9: "Single WIF: imported key; scan from a
//! user-given date or full history").
//!
//! The WIF itself decodes through B2's frozen surface
//! (`rl_primitives::address::wif_parse`) and lands in B2's imported
//! pseudo-account API (`keys::imported::ImportedAccount`). The birthday for
//! a standalone WIF is **user-given or full history — never "now"**: this
//! module has no clock call, so a stale host clock can never shrink the
//! scan window.

use rl_primitives::network::Params;

use crate::keys::ImportedAccount;

use super::birthday::{DAY_SECONDS, birthday_from_times, parse_iso8601};
use super::errors::ImportError;

/// Decode one WIF string for `params`: raw 32-byte key + compression flag.
/// Typed errors carry no key material (AGENTS rule 8).
pub fn decode_wif(wif: &str, params: &Params) -> Result<([u8; 32], bool), ImportError> {
    let (bytes, compressed) =
        rl_primitives::address::wif_parse(wif, params).map_err(|e| ImportError::Wif {
            line: 0,
            detail: e.to_string(),
        })?;
    let key: [u8; 32] = match bytes.as_slice().try_into() {
        Ok(k) => k,
        Err(_) => {
            return Err(ImportError::Wif {
                line: 0,
                detail: format!("payload is {} bytes; expected 32 key bytes", bytes.len()),
            });
        }
    };
    Ok((key, compressed))
}

/// Outcome of a standalone WIF import (PLAN §6.9). B4-1 persists the account
/// via B1's store API; B3 never opens sqlite.
#[derive(Clone)]
pub struct WifImport {
    /// The ingested key (B2 imported pseudo-account) — its Debug is
    /// redacted by B2.
    pub account: ImportedAccount,
    /// The key's P2PKH address under `params`.
    pub address: String,
    /// Whether the WIF carried the compression flag (0x01).
    pub compressed: bool,
    /// Birthday: `user_date − 1 day` when the user gave a date, else
    /// `None` = full history. Never "now".
    pub birthday: Option<i64>,
    /// A user-supplied label for the address book (B4-1 writes it).
    pub label: Option<String>,
}

impl std::fmt::Debug for WifImport {
    /// Redacted: the account Debug already hides key bytes; only public
    /// fields are printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WifImport")
            .field("account", &self.account)
            .field("address", &self.address)
            .field("compressed", &self.compressed)
            .field("birthday", &self.birthday)
            .field("label", &self.label)
            .finish()
    }
}

/// Import one WIF standalone (not via a dumpwallet file).
///
/// `user_date` is a user-given unix timestamp ("I created it around …"):
/// the birthday becomes `user_date − 1 day` (clamped at zero). With
/// `None` the wallet scans **full history** (`birthday = None`) — the
/// import never defaults to "now" (PLAN §6.9).
pub fn import_wif(
    wif: &str,
    params: &Params,
    user_date: Option<i64>,
    label: Option<String>,
) -> Result<WifImport, ImportError> {
    let (key, compressed) = decode_wif(wif, params)?;
    let mut account = ImportedAccount::new();
    account
        .ingest(&key, compressed)
        .map_err(|e| ImportError::Wif {
            line: 0,
            detail: e.to_string(),
        })?;
    // The address comes from B2's own key API (compressed per the WIF
    // flag) — no duplicated address math here.
    let address = account
        .keys()
        .next()
        .ok_or(ImportError::Wif {
            line: 0,
            detail: "account empty after ingest".into(),
        })?
        .address(params)
        .map_err(|e| ImportError::Wif {
            line: 0,
            detail: e.to_string(),
        })?;
    // `None` (full history) is deliberately not SystemTime.
    let birthday = user_date.map(|t| birthday_from_times(&[t]).unwrap_or(0));
    Ok(WifImport {
        account,
        address,
        compressed,
        birthday,
        label,
    })
}

/// Convenience for the "I created it around `<date>`" picker: parse the user
/// date as Core's ISO shape and run [`import_wif`].
pub fn import_wif_on_date(
    wif: &str,
    iso_date: &str,
    params: &Params,
    label: Option<String>,
) -> Result<WifImport, ImportError> {
    let t = match parse_iso8601(iso_date) {
        Ok(t) => t,
        Err(ImportError::Timestamp { detail, .. }) => {
            return Err(ImportError::Timestamp {
                line: 0,
                ts: iso_date.to_string(),
                detail,
            });
        }
        Err(e) => return Err(e),
    };
    import_wif(wif, params, Some(t), label)
}

/// The birthday margin, re-exported so callers (and B4-1) share the
/// constant.
pub const ONE_DAY: i64 = DAY_SECONDS;

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::address::wif_encode;

    const MAINNET: Params = Params::MAINNET;

    /// A valid mainnet WIF built from a known scalar (test data, not a
    /// secret).
    fn make_wif(compressed: bool) -> (String, [u8; 32]) {
        let mut key = [0u8; 32];
        key[31] = 7; // small nonzero scalar
        key[0] = 0xAB;
        (wif_encode(&key, compressed, &MAINNET), key)
    }

    #[test]
    fn standalone_wif_import_full_history() {
        let (wif, key) = make_wif(true);
        let imp = import_wif(&wif, &MAINNET, None, None).expect("import");
        assert!(imp.account.contains(&key), "key ingested");
        assert_eq!(imp.account.len(), 1);
        assert!(imp.compressed);
        assert_eq!(
            imp.birthday, None,
            "no user date ⇒ full history, never 'now'"
        );
        assert!(imp.address.starts_with('R'), "mainnet P2PKH prefix");
    }

    #[test]
    fn standalone_wif_user_date_drives_birthday() {
        let (wif, _) = make_wif(false);
        let t = 1_700_000_000;
        let imp = import_wif(&wif, &MAINNET, Some(t), Some("my old key".into())).expect("import");
        assert_eq!(imp.birthday, Some(t - DAY_SECONDS), "date − 1 day");
        assert_eq!(imp.label.as_deref(), Some("my old key"));
        assert!(!imp.compressed, "uncompressed flag preserved");
    }

    #[test]
    fn standalone_wif_user_date_clamps_at_zero() {
        let (wif, _) = make_wif(true);
        let imp = import_wif(&wif, &MAINNET, Some(1_000), None).expect("import");
        assert_eq!(imp.birthday, Some(0), "negative clamp → 0");
    }

    #[test]
    fn bad_wif_is_typed_not_panicky() {
        for bad in ["", "nothex", "L", "S", "7K3", "x"] {
            assert!(
                matches!(
                    import_wif(bad, &MAINNET, None, None),
                    Err(ImportError::Wif { .. })
                ),
                "{bad:?} must be a typed Wif error"
            );
        }
    }

    #[test]
    fn regtest_wif_on_mainnet_rejected() {
        let mut key = [0u8; 32];
        key[31] = 3;
        let regtest_wif = wif_encode(&key, true, &Params::REGTEST);
        assert!(
            matches!(
                import_wif(&regtest_wif, &MAINNET, None, None),
                Err(ImportError::Wif { .. })
            ),
            "cross-network WIF must fail"
        );
    }

    #[test]
    fn date_helper_rejects_garbage() {
        let (wif, _) = make_wif(true);
        assert!(matches!(
            import_wif_on_date(&wif, "yesterday-ish", &MAINNET, None),
            Err(ImportError::Timestamp { .. })
        ));
        let ok =
            import_wif_on_date(&wif, "2020-05-04T03:02:01Z", &MAINNET, None).expect("date import");
        assert_eq!(ok.birthday, Some(1_588_561_321 - DAY_SECONDS));
    }
}
