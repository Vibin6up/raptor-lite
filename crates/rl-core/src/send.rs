//! Draft → confirm (PLAN §6.6; api.rs rows 553/558/567) — P3-B3-2.
//!
//! [`draft_send`] runs B2 coin selection over the ledger's spendable coins
//! and shapes the draft per the frozen `Draft` contract: fee from the
//! request or the wallet settings (both sat/vB; default
//! [`rl_wallet::coinselect::FeeRate::NORMAL`]), P2PKH payment (+ change),
//! and the builder's inputs with their key paths. A future request is a
//! typed refusal (futures arrive in P4).
//!
//! [`prepare_confirm`] unlocks with the supplied password (the "unlock
//! check" — a wrong password is the frozen `WrongPassword`), removes the
//! draft, signs through the B3-1 builder, re-verifies with
//! `verify_signed`, and hands the signed tx to the caller, which then
//! broadcasts it through the runtime's [`crate::broadcast::Broadcaster`].
//!
//! v0 key-path mapping: inputs are matched against addresses derived from
//! the unlocked keychain (scan window = stored `addresses` rows + gap). A
//! coin whose address is outside the window is a typed error. The SPV
//! scan lane (P3-B4) refines this with ledger derivation rows.

use std::collections::HashMap;
use std::sync::Arc;

use rl_primitives::hash::Hash160;
use rl_primitives::tx::{RawTx, TxOut};
use rl_store::WalletDb;
use rl_wallet::builder::{self, BuildError, PrevOut, SpendInput};
use rl_wallet::coinselect::{self, Coin, FeeRate};
use rl_wallet::keys::Keychain;
use rl_wallet::ledger::{Ledger, LedgerError};

use crate::Address;
use crate::api::{CoreError, Draft, DraftId, SendRequest};
use crate::broadcast::Broadcaster;
use crate::wallet_runtime::CoreRuntime;

/// Default BIP44 account (wallet 0).
const ACCOUNT: u32 = 0;
/// Scan window beyond the highest stored address index (spec 13 gap).
const SCAN_GAP: u32 = 20;
/// Wallet-settings key carrying the default fee rate in sat/vB (shared
/// with the frozen `set_settings` row; `None`/absent = preset default).
pub(crate) const FEE_RATE_KEY: &str = "settings/fee_rate";

/// A stored draft awaiting `confirm`: exactly what the B3-1 builder needs.
#[derive(Debug)]
pub(crate) struct StoredDraft {
    /// The inputs (outpoint, value, prev script, key path) in spend order.
    pub inputs: Vec<SpendInput>,
    /// The outputs (payment first, change last when present).
    pub outputs: Vec<TxOut>,
    /// The change output's `(internal index, display address)` — present when
    /// a change output was built. `prepare_confirm` persists it into
    /// `addresses` and bumps the counter BEFORE broadcast (P3-B4-11 item 3):
    /// a crash after broadcast must not lose the change, and a rescan or a
    /// restored wallet can only record change for addresses it has a row for.
    pub change: Option<(u32, String)>,
}

// ---------------------------------------------------------------------------
// 553 — draft_send

/// Build a spend draft (api.rs row 553). Requires an unlocked wallet (the
/// key paths are derived from the keychain — see the module doc).
pub(crate) fn draft_send(rt: &mut CoreRuntime, req: &SendRequest) -> Result<Draft, CoreError> {
    // P3-H9 (Fable F10): Core refuses an output below its dust threshold —
    // 546 sats for P2PKH (`GetDustThreshold`, src/policy/policy.cpp:18-33
    // @458a069) — so a sub-dust request must die here, before any state is
    // touched (no ledger open, no draft stored, no change index persisted):
    // otherwise the send would sign, persist a change index, broadcast and
    // exit 3 on the node's rejection.
    if req.amount_sats < coinselect::DUST_P2PKH {
        return Err(CoreError::Other(format!(
            "amount {} sats is below the dust threshold ({dust} sats)",
            req.amount_sats,
            dust = coinselect::DUST_P2PKH
        )));
    }
    // Futures are a P4 surface (card body): refuse before touching state.
    if req.future.is_some() {
        return Err(CoreError::Other("futures arrive in P4".into()));
    }
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let keychain = rt.keychain.as_ref().ok_or(CoreError::WalletLocked)?;

    // 1. Coins: the ledger's selectable utxos (read-only open on the same
    //    WAL file; the handle is dropped before any write path).
    let db_path = db.path();
    let ledger = Ledger::open(db_path, rt.params)
        .map_err(|e: LedgerError| CoreError::Other(format!("ledger open: {e}")))?;
    let views = ledger
        .selectable_utxos()
        .map_err(|e: LedgerError| CoreError::Other(format!("selectable_utxos: {e}")))?;
    drop(ledger);
    // P3-H6 (Fable F17): `Ledger::selectable_utxos` already excludes spent
    // coins — a spent coin is an orphan to consensus, Core stores it as an
    // orphan, no echo comes and `send` exits 3 (P3-B4-11 item 2) — AND the
    // untrusted unconfirmed: a foreign `Pending` coin is a peer-delivered
    // unsigned spend, so every send built on one is rejected by the network
    // and burns a change index; `Unverified` is one peer's word. Own change
    // (`Pending`) and `Instant` (quorum-verified lock) stay selectable.
    let coins: Vec<Coin> = views.iter().map(Coin::from).collect();

    // 2. Fee rate (sat/vB): request > settings > NORMAL preset.
    let sat_vb = match req.fee_rate_sats_per_vb {
        Some(v) => Some(v),
        None => settings_fee(db)?,
    };
    let rate = match sat_vb {
        Some(0) => {
            return Err(CoreError::Other(
                "fee rate 0 sat/vB is below the min relay (1 sat/vB = 1,000 sat/kB)".into(),
            ));
        }
        Some(v) => FeeRate::custom((v as u64).saturating_mul(1_000))
            .map_err(|e| CoreError::Other(e.to_string()))?,
        None => FeeRate::NORMAL,
    };

    // 3. Selection (B2): the caller's next internal index becomes the
    //    change index when a change output is warranted.
    // P3-B4-11 item 3: the FIRST unused internal index — not
    // `rt.gap.next_address_index(true)`, which is the END of the scan window,
    // so the old code paid one index outside the window, an address that is
    // never persisted, and whose change a rescan/restore cannot record.
    let change_index = crate::wallet_runtime::next_internal_index(db)?;
    let sel = coinselect::select(&coins, req.amount_sats, rate, Some(change_index))
        .map_err(map_select)?;

    // 4. Key-path map for the scan window (unlocked keychain derivation).
    let keymap = keymap(keychain, rt)?;

    // 5. Inputs: match each selected coin to its derived key.
    // Sub-dust payment outputs are refused at the top of this function
    // (P3-H9), so no dust warning can occur here.
    let mut warnings: Vec<String> = Vec::new();
    let mut inputs = Vec::with_capacity(sel.coins.len());
    let mut input_views = Vec::with_capacity(sel.coins.len());
    for c in &sel.coins {
        let view = views
            .iter()
            .find(|v| v.txid == c.outpoint.txid && v.vout == c.outpoint.vout)
            .ok_or_else(|| CoreError::Other("selected coin missing from the ledger".into()))?;
        let addr = Address::parse(&view.address, &rt.params)
            .map_err(|e| CoreError::Other(format!("utxo {}: {e}", view.address)))?;
        let script = p2pkh_script(&addr)?;
        let key_path = keymap.get(&view.address).copied().ok_or_else(|| {
            CoreError::Other(format!(
                "utxo {}:{} not owned by any derived key in the scan window",
                c.outpoint.txid, c.outpoint.vout
            ))
        })?;
        inputs.push(SpendInput {
            outpoint: c.outpoint,
            value: c.amount_sat,
            prev_script: script.clone(),
            key_path,
        });
        input_views.push(ScriptViewLike {
            script,
            address: addr,
            value: c.amount_sat,
        });
    }
    if sel.dropped_change_sat > 0 {
        warnings.push(format!(
            "sub-dust change {} sats absorbed into the fee",
            sel.dropped_change_sat
        ));
    }

    // 6. Outputs: payment first, change last (internal chain index from
    //    the selection).
    let to_script = p2pkh_script(&req.to)?;
    let to_ours = keymap.contains_key(&req.to.display(&rt.params));
    let mut outputs: Vec<TxOut> = vec![TxOut {
        value: req.amount_sats,
        script: to_script.clone(),
    }];
    let mut output_views: Vec<(ScriptViewLike, bool)> = vec![(
        ScriptViewLike {
            script: to_script,
            address: req.to.clone(),
            value: req.amount_sats,
        },
        to_ours,
    )];
    let mut change_info: Option<(u32, String)> = None;
    if sel.change_sat > 0 {
        let idx = sel
            .change_index
            .ok_or_else(|| CoreError::Other("selection lost its change index".into()))?;
        let pk = keychain
            .pubkey_at(ACCOUNT, true, idx)
            .map_err(|e| CoreError::Other(e.to_string()))?;
        let h = Hash160::of(&pk.serialize());
        let change_addr = Address::p2pkh(h);
        change_info = Some((idx, change_addr.display(&rt.params)));
        outputs.push(TxOut {
            value: sel.change_sat,
            script: p2pkh_script(&change_addr)?,
        });
        output_views.push((
            ScriptViewLike {
                script: p2pkh_script(&change_addr)?,
                address: change_addr,
                value: sel.change_sat,
            },
            true, // the change output sits on our internal chain
        ));
    }

    // 7. Store the draft and shape the frozen `Draft`.
    let id = DraftId(rt.next_draft_id);
    rt.next_draft_id += 1;
    rt.drafts.insert(
        id,
        StoredDraft {
            inputs: inputs.clone(),
            outputs: outputs.clone(),
            change: change_info,
        },
    );

    Ok(Draft {
        id,
        inputs: input_views
            .into_iter()
            .map(|v| crate::api::ScriptView {
                script: v.script,
                address: Some(v.address),
                value_sats: Some(v.value),
                is_ours: true,
                asset: None,
            })
            .collect(),
        outputs: output_views
            .into_iter()
            .map(|(v, ours)| crate::api::ScriptView {
                script: v.script,
                address: Some(v.address),
                value_sats: Some(v.value),
                is_ours: ours,
                asset: None,
            })
            .collect(),
        miner_fee_sats: sel.actual_fee(req.amount_sats),
        special_fee_sats: None,
        size_bytes: sel.size_bytes as u32,
        warnings,
    })
}

/// A scratch output/input view assembled before lifting to `ScriptView`
/// (keeps the map closures above short).
struct ScriptViewLike {
    script: Vec<u8>,
    address: Address,
    value: u64,
}

/// The wallet's persisted default fee rate (sat/vB) — read through the
/// shared settings table. Absent = `None` (preset default); a corrupt
/// value fails closed (v0 has no writer besides the settings row).
fn settings_fee(db: &WalletDb) -> Result<Option<u32>, CoreError> {
    match db.settings_get(FEE_RATE_KEY).map_err(core_err)? {
        None => Ok(None),
        Some(v) if v.is_empty() => Ok(None),
        Some(v) => v
            .parse::<u32>()
            .ok()
            .map(Some)
            .ok_or_else(|| CoreError::Other(format!("corrupt {FEE_RATE_KEY} setting"))),
    }
}

fn core_err(e: rl_store::StoreError) -> CoreError {
    use crate::core::map_store;
    map_store(e)
}

/// B2 selection error → frozen `CoreError` (the insufficient-funds pair is
/// the dedicated variant; everything else is user-safe text).
fn map_select(e: coinselect::SelectError) -> CoreError {
    match e {
        coinselect::SelectError::InsufficientFunds {
            required,
            available,
        } => CoreError::InsufficientFunds {
            required_sats: required,
            available_sats: available,
        },
        other => CoreError::Other(other.to_string()),
    }
}

/// B3-1 build error → frozen `CoreError` (no key material crosses, rule 8).
fn map_build(e: BuildError) -> CoreError {
    CoreError::Other(e.to_string())
}

/// The P2PKH `scriptPubKey` for an address (25 bytes). v0 builds P2PKH
/// payments only (RTM is No-SegWit, ADR-0004).
fn p2pkh_script(addr: &Address) -> Result<Vec<u8>, CoreError> {
    match addr {
        Address::P2pkh(h) => {
            let h = h.as_bytes();
            let mut s = Vec::with_capacity(25);
            s.extend_from_slice(&[0x76, 0xa9, 0x14]);
            s.extend_from_slice(h);
            s.extend_from_slice(&[0x88, 0xac]);
            Ok(s)
        }
        Address::P2sh(_) | Address::Bech32 { .. } => Err(CoreError::Other(
            "v0 builds P2PKH payments only (RTM is No-SegWit, ADR-0004)".into(),
        )),
    }
}

/// Derived-address → key-path map over the scan window: external
/// `0..=(stored_max + gap)` and internal likewise (the stored max comes
/// from the `addresses` rows; an empty table scans `0..gap`).
fn keymap(
    keychain: &Keychain,
    rt: &CoreRuntime,
) -> Result<HashMap<String, rl_wallet::builder::KeyPath>, CoreError> {
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let max_idx = |chain: i64| -> Result<i64, CoreError> {
        // `MAX` aggregate: one row; NULL (empty table) → -1 (scan 0..gap).
        let row: Option<i64> = db
            .conn()
            .query_row(
                "SELECT MAX(derivation_index) FROM addresses WHERE account = ?1 AND chain = ?2",
                rusqlite::params![ACCOUNT as i64, chain],
                |r| r.get(0),
            )
            .map_err(|e| CoreError::Io(e.to_string()))?;
        Ok(row.unwrap_or(-1))
    };
    let mut map: HashMap<String, rl_wallet::builder::KeyPath> = HashMap::new();
    for internal in [false, true] {
        let chain: i64 = if internal { 1 } else { 0 };
        let m = max_idx(chain)?;
        // Empty chain (m == -1): scan 0..SCAN_GAP; else 0..=stored max + gap.
        let top = (if m < 0 { 0 } else { m + 1 }) as u64 + SCAN_GAP as u64;
        for idx in 0..top {
            let addr = keychain
                .address(ACCOUNT, internal, idx as u32, &rt.params)
                .map_err(|e| CoreError::Other(e.to_string()))?;
            let kp = rl_wallet::builder::KeyPath {
                account: ACCOUNT,
                internal,
                index: idx as u32,
            };
            map.insert(addr, kp);
        }
    }
    Ok(map)
}

// ---------------------------------------------------------------------------
// 567 — confirm (the sign half; the broadcast half lives in api.rs)

/// Unlock with `password`, remove the draft, sign and re-verify it.
/// Leaves the runtime unlocked (the caller broadcasts next).
pub(crate) fn prepare_confirm(
    rt: &mut CoreRuntime,
    draft: DraftId,
    password: &[u8],
) -> Result<RawTx, CoreError> {
    // The unlock check: a wrong password is the frozen `WrongPassword`
    // (load_vault authenticates every time, even when already unlocked).
    rt.unlock(password)?;
    let stored = rt.drafts.remove(&draft).ok_or(CoreError::UnknownDraft)?;
    let keychain = rt.keychain.as_ref().ok_or(CoreError::WalletLocked)?;

    let prevouts: Vec<PrevOut> = stored
        .inputs
        .iter()
        .map(|i| PrevOut {
            value: i.value,
            script: i.prev_script.clone(),
        })
        .collect();
    let signed = builder::build(&stored.inputs, &stored.outputs, keychain).map_err(map_build)?;
    // Re-parse + re-verify guard (B3-1): a tx that does not round-trip or
    // whose signatures do not check fails here, before broadcast.
    builder::verify_signed(&signed.tx, &prevouts).map_err(map_build)?;
    // P3-B4-11 item 3: persist the change address BEFORE the broadcast. A
    // crash after broadcast must not lose the change, and neither a rescan
    // nor a restored wallet can record change for an address with no
    // `addresses` row (`upsert_mined_utxos` only records known addresses).
    if let Some((idx, addr)) = &stored.change {
        let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
        db.conn()
            .execute(
                "INSERT OR IGNORE INTO addresses\n             (account, chain, derivation_index, address)\n             VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    ACCOUNT as i64,
                    crate::wallet_runtime::CHAIN_INTERNAL,
                    *idx as i64,
                    addr
                ],
            )
            .map_err(|e| CoreError::Io(e.to_string()))?;
        db.settings_set(
            &format!("counter/{ACCOUNT}/internal"),
            &(*idx + 1).to_string(),
        )
        .map_err(core_err)?;
        rt.gap.mark_used(true, *idx);
    }
    Ok(signed.tx)
}

/// The broadcaster `Core::confirm` hands the signed tx to (`None` when
/// nothing was wired via [`crate::core::set_broadcaster`]).
pub(crate) fn broadcaster_of(rt: &CoreRuntime) -> Option<Arc<dyn Broadcaster>> {
    rt.broadcaster.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Core, CoreConfig, CreateWallet, SecretString};
    use crate::{Chain, Params};
    use rl_primitives::hash::Hash256;
    use rl_primitives::tx::{OutPoint, RawTx, TxIn};
    use rl_wallet::ledger::{Ledger, LedgerEvent};
    use std::path::PathBuf;

    /// P3-H6 (Fable F17) helpers mirror the api.rs `f2` helpers (separate
    /// modules — not importable across). Test helpers panic on failure
    /// (clippy.toml intent).
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    mod f17 {
        use super::*;

        fn fresh_dir(tag: &str) -> PathBuf {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let d = std::env::temp_dir()
                .join(format!("rl-send-f17-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        /// The wallet's ledger file (B1 layout: `<data>/<chain>/wallets/<name>.sqlite`).
        fn ledger_path(data_dir: &std::path::Path) -> PathBuf {
            data_dir.join("regtest").join("wallets").join("w.sqlite")
        }

        /// An unsigned spend paying `addr` (P2PKH) with a foreign input —
        /// a peer-delivered tx we did not author.
        fn foreign_funding(addr: &Address, amount_sats: u64) -> RawTx {
            let h160 = match addr {
                Address::P2pkh(h) => *h,
                other => panic!("P2PKH-only test: {other:?}"),
            };
            let mut script = vec![0x76u8, 0xa9, 0x14];
            script.extend_from_slice(h160.as_bytes());
            script.push(0x88);
            script.push(0xac);
            RawTx {
                version: 1,
                tx_type: 0,
                inputs: vec![TxIn {
                    prev_out: OutPoint {
                        txid: Hash256::ZERO,
                        vout: 0,
                    },
                    script_sig: vec![],
                    sequence: 0xFFFF_FFFF,
                }],
                outputs: vec![TxOut {
                    value: amount_sats,
                    script,
                }],
                nlocktime: 0,
                extra_payload: vec![],
            }
        }

        /// P3-H6 (Fable F17): the wallet's ONLY coin is a foreign `Pending`
        /// one — an unsigned spend relayed by two peers. Selection must
        /// ignore it: `draft_send` is a typed `InsufficientFunds`, not a
        /// draft built on the fake coin that the network would reject on
        /// broadcast (burning a change index per attempt).
        #[tokio::test]
        async fn foreign_pending_coin_yields_insufficient_funds() {
            let dir = fresh_dir("foreign");
            let core = Core::start(CoreConfig {
                data_dir: dir.clone(),
                network: Chain::Regtest,
                peer_limit: 8,
                socks5: None,
                electrum_enabled: false,
                electrum_servers: vec![],
                paranoid: false,
            })
            .unwrap_or_else(|e| panic!("Core::start: {e}"));
            core.create_wallet(CreateWallet {
                name: "w".into(),
                password: SecretString::new("pw".to_string()),
                passphrase: None,
            })
            .await
            .unwrap_or_else(|e| panic!("create_wallet: {e}"));
            core.unlock(SecretString::new("pw".to_string()))
                .await
                .unwrap();
            let dest = core.receive_address(None).await;

            // Feed the one coin: relayed by two peers → Pending. No mining,
            // no tip — it never lands in a block.
            let path = ledger_path(&dir);
            let mut ledger = Ledger::open(&path, Params::REGTEST)
                .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
            ledger
                .apply(&LedgerEvent::SeenUnconfirmed {
                    tx: foreign_funding(&dest, 1_000_000),
                    peers: 2,
                })
                .unwrap_or_else(|e| panic!("apply SeenUnconfirmed: {e}"));
            drop(ledger);

            // 1_000_000 > 500_000 + fee: pre-F17, largest-first would have
            // drafted on the fake coin. Now it is invisible to selection.
            let e = core
                .draft_send(SendRequest {
                    to: dest,
                    amount_sats: 500_000,
                    label: None,
                    fee_rate_sats_per_vb: None,
                    future: None,
                })
                .await
                .unwrap_err();
            assert!(
                matches!(
                    e,
                    CoreError::InsufficientFunds {
                        available_sats: 0,
                        ..
                    }
                ),
                "unexpected error: {e:?}"
            );
            core.shutdown().await;
        }
    }
}
