//! Draft → confirm (PLAN §6.6; api.rs rows 553/558/567) — P3-B3-2.
//!
//! [`draft_send`] runs B2 coin selection over the ledger's spendable coins
//! and shapes the draft per the frozen `Draft` contract: fee from the
//! request or the wallet settings (both sat/vB; default
//! [`rl_wallet::coinselect::FeeRate::NORMAL`]), P2PKH payment (+ change),
//! and the builder's inputs with their key paths. A future request (P4-B1-2,
//! PLAN §6.7) wraps the payment in a type-7 lock: the special fee comes from
//! spork 22 in the SPV chain store (`select_future` sizes the miner fee on
//! the full tx incl. the 84-byte `CFutureTx` payload), the draft carries
//! `special_fee_sats` and a warning naming the fee, and `prepare_confirm`
//! signs through the builder's `build_future`.
//!
//! [`prepare_confirm`] is the sign half of the "unlock check": the
//! [`crate::api::Core::confirm`] wrapper authenticates the password ONCE
//! (Fable F13 — one KDF run per send; a wrong password is the frozen
//! `WrongPassword`) and `prepare_confirm` reuses the loaded keychain
//! instead of re-running the KDF. Before signing it re-reads the ledger
//! (F13 staleness): every input must still be selectable — unspent, live,
//! not spent by another tx nor held by our own unmined broadcast (P3-H5).
//! It then removes the draft, signs through the B3-1 builder, re-verifies
//! with `verify_signed`, and hands the signed tx to the caller, which then
//! broadcasts it through the runtime's [`crate::broadcast::Broadcaster`].
//!
//! Drafts expire `DRAFT_TTL_SECS` after creation (F13): an expired id is
//! refused as `UnknownDraft` and its reserved change index is released.
//! Change indexes are reserved per draft IN MEMORY: two drafts made before
//! either confirm take different indexes (the persisted counter only
//! advances when a confirm persists its change).
//!
//! v0 key mapping: inputs are matched against addresses derived from the
//! unlocked keychain (scan window = stored `addresses` rows + gap) AND,
//! since P4-B5-1 (Fable F11), against the imported keys' addresses (the
//! WIF pseudo-account). A coin whose address is outside both is a typed
//! error. The SPV scan lane (P3-B4) refines this with ledger derivation
//! rows.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::Hash160;
use rl_primitives::script::Script;
use rl_primitives::tx::{AssetMeta, AssetTransfer, OutPoint, RawTx, TxOut};
use rl_store::WalletDb;
use rl_wallet::builder::{self, BuildError, KeySource, PrevOut, SpendInput};
use rl_wallet::coinselect::{self, AssetCoin, Coin, FeeRate};
use rl_wallet::keys::Keychain;
use rl_wallet::ledger::{FLAG_ASSET, Ledger, LedgerError, UtxoView};
use rusqlite::{Connection, params};

use crate::Address;
use crate::api::{
    AssetSendRequest, CoreError, Draft, DraftId, LongLockOverride, SendAmount, SendRequest,
};
use crate::broadcast::Broadcaster;
use crate::wallet_runtime::CoreRuntime;

/// Default BIP44 account (wallet 0).
const ACCOUNT: u32 = 0;
/// Scan window beyond the highest stored address index (spec 13 gap).
const SCAN_GAP: u32 = 20;
/// One RTM in satoshi (spec 01: 100,000,000 sat).
pub(crate) const COIN: u64 = 100_000_000;
/// The serialized size of the STANDARD type-7 `CFutureTx` payload
/// (spec 05 §3.5 layout: nVersion u16, maturity i32, lockTime i32,
/// lockOutputIndex u16, fee u16, updatableByDestination bool, exChainType
/// u16, empty externalPayoutScript (1-byte varint), externalTxid (32),
/// externalConfirmations u16, inputsHash (32) = 84 bytes — the builder's
/// `future_payload` documents the fixed layout). `select_future` adds it
/// (+ its varint prefix) to every size/fee estimate so the miner fee
/// covers the payload bytes (P4-B1-1).
pub(crate) const FUTURE_PAYLOAD_LEN: usize = 84;
/// The `sporks` table row for spork 22 (the name column is the decimal
/// spork id, matching Core's `mapSporksActive` string keys). Raptoreum's
/// ids are not `10000 + ordinal`: `SPORK_22_SPECIAL_TX_FEE = 10021`
/// (Core `src/spork.h:43`, spec 07) — the live e2e (P4-B1-3) caught a
/// lookup on `"22"` that can never match a stored row.
const SPORK_SPECIAL_TX_FEE_ID: &str = "10021";
/// Wallet-settings key carrying the default fee rate in sat/vB (shared
/// with the frozen `set_settings` row; `None`/absent = preset default).
pub(crate) const FEE_RATE_KEY: &str = "settings/fee_rate";

/// A draft is valid for ten minutes from creation (Fable F13): while it
/// sits unconfirmed its inputs can move under it — a spend by another tx,
/// our own unmined broadcast (the P3-H5 hold), a confirmation. An expired
/// id is refused as `UnknownDraft`, and the change index the draft
/// reserved is released so a fresh draft can take it again.
pub(crate) const DRAFT_TTL_SECS: i64 = 600;

/// Unit-test override for [`DRAFT_TTL_SECS`] (`-1` = use the constant).
/// A unit test cannot wait ten minutes; with `0` a draft is expired the
/// moment it is looked up. Integration tests never touch it.
static DRAFT_TTL_OVERRIDE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);

/// The TTL in force right now (the test override, else the constant).
fn draft_ttl_secs() -> i64 {
    match DRAFT_TTL_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        t if t >= 0 => t,
        _ => DRAFT_TTL_SECS,
    }
}

/// Unix seconds now (clock skew → 0; a timestamp, never a secret).
fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Remove every expired draft, releasing the change indexes they reserved.
/// Returns how many were removed. Called before a draft lookup
/// (`Core::confirm`) and before a fresh reservation (`draft_send`).
pub(crate) fn purge_expired_drafts(rt: &mut CoreRuntime) -> usize {
    let now = now_unix_secs();
    let ttl = draft_ttl_secs();
    let expired: Vec<DraftId> = rt
        .drafts
        .iter()
        .filter(|(_, d)| now.saturating_sub(d.created_at) >= ttl)
        .map(|(id, _)| *id)
        .collect();
    for id in &expired {
        rt.drafts.remove(id);
    }
    expired.len()
}

/// Where a draft's change output goes — or where its single sweep output
/// goes (P4-B5-1, Fable F11). `prepare_confirm` persists the derived
/// target BEFORE broadcast (P3-B4-11 item 3): a crash after broadcast must
/// not lose the destination, and a rescan or a restored wallet can only
/// record funds for an address it has a row for.
#[derive(Debug)]
pub(crate) enum DraftTarget {
    /// A derived internal-chain address (change, or a sweep
    /// `--to-internal` target): the reserved index + display address.
    Internal {
        /// The reserved internal-chain index.
        index: u32,
        /// The derived address (display order).
        address: String,
    },
    /// A derived external-chain address (a sweep default target): the
    /// reserved receive-chain index + display address.
    External {
        /// The reserved external-chain index.
        index: u32,
        /// The derived address (display order).
        address: String,
    },
    /// A WIF-only wallet's change: paid to an imported key's address — no
    /// derived index to reserve, and the SPV scanner already covers
    /// imported-key addresses without an `addresses` row.
    ImportedAddress,
}

/// A stored draft awaiting `confirm`: exactly what the B3-1 builder needs.
#[derive(Debug)]
pub(crate) struct StoredDraft {
    /// The inputs (outpoint, value, prev script, key source) in spend order.
    pub inputs: Vec<SpendInput>,
    /// The outputs (payment first, change last when present).
    pub outputs: Vec<TxOut>,
    /// The change/sweep output's destination — present when a change
    /// output was built or the draft is a sweep. `prepare_confirm`
    /// persists a derived target into `addresses` and bumps the counter
    /// BEFORE broadcast (P3-B4-11 item 3).
    pub dest: Option<DraftTarget>,
    /// Unix seconds the draft was made (Fable F13 expiry — a timestamp,
    /// never a secret; AGENTS rule 8).
    pub created_at: i64,
    /// The type-7 future wrapper (P4-B1-2) — present when the send wraps
    /// the payment in a future. `prepare_confirm` then signs through
    /// `build_future`, locking the FIRST output (the payment — step 6
    /// builds it first; `lockOutputIndex = 0`).
    pub future: Option<rl_wallet::builder::FutureParams>,
    /// The asset send's `(asset id, verified metadata)` (P4-B3-2, spec 06
    /// §3.6) — present when the draft is an asset transfer. The builder's
    /// `build_asset` needs the verified decimals for its `validateAmount`
    /// rule (PLAN §6.8). `prepare_confirm` signs such a draft through
    /// `build_asset`; an RTM (or future) draft is `None`.
    pub asset: Option<(String, AssetMeta)>,
}

// ---------------------------------------------------------------------------
// 553 — draft_send

/// The smallest long-lock tier (P4F-1, finding 001) covering these
/// effective triggers (`-1` = disabled): over one year — 31 536 000 s or
/// 262 800 blocks at the 2-minute target — needs at least `OverOneYear`;
/// over ten years — 315 360 000 s or 2 628 000 blocks — needs
/// `OverTenYears`. Exactly-at values stay in the lower tier.
fn long_lock_needed(maturity: i32, lock_time: i32) -> LongLockOverride {
    const TEN_YEARS_S: i32 = 315_360_000;
    const TEN_YEARS_BLOCKS: i32 = 2_628_000;
    const YEAR_S: i32 = 31_536_000;
    const YEAR_BLOCKS: i32 = 262_800;
    if lock_time > TEN_YEARS_S || maturity > TEN_YEARS_BLOCKS {
        return LongLockOverride::OverTenYears;
    }
    if lock_time > YEAR_S || maturity > YEAR_BLOCKS {
        return LongLockOverride::OverOneYear;
    }
    LongLockOverride::None
}

/// Build a spend draft (api.rs row 553). Requires an unlocked wallet (the
/// key paths are derived from the keychain — see the module doc).
pub(crate) fn draft_send(rt: &mut CoreRuntime, req: &SendRequest) -> Result<Draft, CoreError> {
    // P5-C1-2 decision 3: `Max` has its own builder — every spendable
    // RTM coin into one output, no change (`draft_send_max`). Fixed
    // amounts continue below. P6-M4b: `FeeIncluded` is a fixed total
    // (payment + miner fee) the recipient output pays the fee out of.
    let (amount, fee_included) = match req.amount {
        SendAmount::Max => return draft_send_max(rt, req),
        SendAmount::Sats(n) => (n, false),
        SendAmount::FeeIncluded(n) => (n, true),
    };
    // P3-H9 (Fable F10): Core refuses an output below its dust threshold —
    // 546 sats for P2PKH (`GetDustThreshold`, src/policy/policy.cpp:18-33
    // @458a069) — so a sub-dust request must die here, before any state is
    // touched (no ledger open, no draft stored, no change index persisted):
    // otherwise the send would sign, persist a change index, broadcast and
    // exit 3 on the node's rejection.
    if amount < coinselect::DUST_P2PKH {
        return Err(CoreError::Other(format!(
            "amount {} sats is below the dust threshold ({dust} sats)",
            amount,
            dust = coinselect::DUST_P2PKH
        )));
    }
    // P6-M4b: a fee-included total refuses a future wrapper — the total is
    // payment + MINER fee, and a future's special fee (spork 22, `fee ×
    // COIN`) would sit on top of it, so the typed amount could no longer
    // be the total sent. (Asset sends carry no `SendAmount` at all —
    // `AssetSendRequest::amount` is base units — so they cannot request
    // the option; this refusal covers the only path that can.)
    if fee_included && req.future.is_some() {
        return Err(CoreError::Other(
            "fee-included sends refuse a future wrapper (the total is payment + miner fee; the futures special fee would sit on top of it)".into(),
        ));
    }
    // Futures (P4-B1-2, PLAN §6.7): refuse BEFORE touching state when the
    // request cannot be honoured — no unlock trigger at all, a trigger the
    // v0 builder cannot honour (`updatableByDestination` is hardcoded
    // `false`, spec 05 §3.5), or the network's futures fee is unknown
    // (spork 22 has no stored value yet — the sporks phase, PLAN §5.2 step
    // 5, hasn't run). Core's `checkSpecialTxFee` would reject a built tx
    // whose fee doesn't match the active spork anyway (spec 05 §3.5).
    let (special_fee_sats, future_params) = match &req.future {
        Some(p) => {
            if p.maturity.is_none() && p.lock_time.is_none() {
                return Err(CoreError::Other(
                    "future send needs at least one unlock trigger (--after-blocks or --after-time)"
                        .into(),
                ));
            }
            // P4F-1 (finding 003): a NEGATIVE trigger disables itself in
            // Core — tx_verify.cpp:109 gates both on `>= 0` — so a wrapped
            // u32 (2^31 → i32::MIN) or a negative API value would build a
            // future with no live trigger: unspendable forever, the 100 RTM
            // special fee paid for it. Refuse it here; `-1` on the wire
            // stays the DISABLED marker written by `unwrap_or(-1)` below.
            if let Some(n) = p.maturity
                && n < 0
            {
                return Err(CoreError::Other(format!(
                    "future trigger maturity is {n}: triggers are non-negative block counts (omit the flag to disable the trigger)"
                )));
            }
            if let Some(n) = p.lock_time
                && n < 0
            {
                return Err(CoreError::Other(format!(
                    "future trigger lock_time is {n}: triggers are non-negative second durations (omit the flag to disable the trigger)"
                )));
            }
            // P4F-1 (finding 001): long-lock tiers. Core counts both
            // triggers from the confirming block, so a typo'd huge value
            // locks the coins for decades; a tiered override
            // (`LongLockOverride`) must be passed explicitly. The typed
            // error names the tier needed.
            let needed = long_lock_needed(p.maturity.unwrap_or(-1), p.lock_time.unwrap_or(-1));
            if needed > p.long_lock {
                return Err(CoreError::FutureTriggerTooLong { needed });
            }
            if p.updatable_by_destination {
                return Err(CoreError::Other(
                    "destination-updatable futures are not supported yet (the v0 builder hardcodes updatableByDestination=false)".into(),
                ));
            }
            let fee_rt = spork22_futures_fee_rt(rt).ok_or_else(|| {
                CoreError::Other(
                    "future send refused: spork 22 (the futures fee) is unknown — run `sync` so the sporks phase lands first"
                        .into(),
                )
            })?;
            // `fee_rt` is `value & 0xff` (≤ 255), so the `u16` fits exactly.
            (
                Some(fee_rt as u64 * COIN),
                Some(rl_wallet::builder::FutureParams {
                    maturity: p.maturity.unwrap_or(-1),
                    lock_time: p.lock_time.unwrap_or(-1),
                    fee: fee_rt as u16,
                }),
            )
        }
        None => (None, None),
    };
    // Fable F13: release the change indexes held by expired drafts before
    // reserving a fresh one (an expired draft never signs, so its index is
    // free again).
    purge_expired_drafts(rt);
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    // Fable F11 (P4-B5-1): a WIF-only wallet unlocks with `keychain == None`
    // but `imported == Some(..)` — it must still be able to send its
    // imported coins. Locked means NEITHER key source is loaded; the old
    // code keyed the lock check on the keychain alone (F11(a)).
    let keychain = rt.keychain.as_ref();
    let imported = rt.imported.as_ref();
    if keychain.is_none() && imported.is_none() {
        return Err(CoreError::WalletLocked);
    }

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
    // P6-V03 (finding 025): each coin carries its REAL input size — 180 B
    // on an uncompressed imported key's address, 148 B otherwise — so the
    // selectors size the fee on the real transaction.
    let coins = sized_coins(&views, rt)?;

    // 2. Fee rate (sat/vB): request > settings > NORMAL preset. The
    //    floor/ceiling both live in `fee_rate_from_sats_per_vb` (P6-F005).
    let sat_vb = match req.fee_rate_sats_per_vb {
        Some(v) => Some(v),
        None => settings_fee(db)?,
    };
    let rate = fee_rate_from_sats_per_vb(sat_vb)?;

    // 3. Selection (B2): the caller's next internal index becomes the
    //    change index when a change output is warranted.
    // P3-B4-11 item 3: the FIRST unused internal index — not
    // `rt.gap.next_address_index(true)`, which is the END of the scan window,
    // so the old code paid one index outside the window, an address that is
    // never persisted, and whose change a rescan/restore cannot record.
    // Fable F13: reserved PER DRAFT IN MEMORY — two drafts made before
    // either confirm used to take the same index (the persisted counter only
    // advances when a confirm persists its change). A draft holds its index
    // until it is confirmed (the counter then covers it) or expires
    // (`purge_expired_drafts` releases it).
    let base_index = crate::wallet_runtime::next_internal_index(db)?;
    let reserved: std::collections::BTreeSet<u32> = rt
        .drafts
        .values()
        .filter_map(|d| match &d.dest {
            Some(DraftTarget::Internal { index, .. }) => Some(*index),
            _ => None,
        })
        .collect();
    let mut change_index = base_index;
    while reserved.contains(&change_index) {
        change_index += 1;
    }
    // For a future, `target` = payment + special fee (satoshi): the built
    // tx's `inputs − outputs` must cover `fee × COIN` PLUS the miner fee
    // (`checkSpecialTxFee`, spec 05 §3.5), and `select_future` sizes that
    // fee on the full tx incl. the 84-byte payload (P4-B1-1). P6-M4b: a
    // fee-included total is covered by `select_fee_included` — the fee is
    // sized for the final tx and taken out of the recipient output.
    let sel = if let Some(sf) = special_fee_sats {
        coinselect::select_future(
            &coins,
            amount.saturating_add(sf),
            rate,
            Some(change_index),
            FUTURE_PAYLOAD_LEN,
        )
    } else if fee_included {
        coinselect::select_fee_included(&coins, amount, rate, Some(change_index))
    } else {
        coinselect::select(&coins, amount, rate, Some(change_index))
    }
    .map_err(map_select)?;

    // P6-M4b: the recipient share is the fee-included total minus the fee
    // of the selected tx. Below the P2PKH dust threshold it would build a
    // sub-dust payment output Core rejects — refuse with the typed error
    // before any state is touched (the draft is only stored at the end).
    let payment = if fee_included {
        let share = amount.saturating_sub(sel.fee_sat);
        if share < coinselect::DUST_P2PKH {
            return Err(CoreError::Other(format!(
                "fee-included amount {amount} sats: the recipient share {share} sats is below the dust threshold ({dust} sats)",
                dust = coinselect::DUST_P2PKH
            )));
        }
        share
    } else {
        amount
    };

    // 4. Key-source map for the scan window: derived addresses (when a
    //    keychain is loaded) plus the imported keys' addresses (Fable F11).
    let keymap = keymap(keychain, rt)?;

    // 5. Inputs: match each selected coin to its derived or imported key.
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
        let key_source = keymap.get(&view.address).copied().ok_or_else(|| {
            CoreError::Other(format!(
                "utxo {}:{} not owned by any derived or imported key in the scan window",
                c.outpoint.txid, c.outpoint.vout
            ))
        })?;
        inputs.push(SpendInput {
            outpoint: c.outpoint,
            value: c.amount_sat,
            prev_script: script.clone(),
            key_source,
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
    if let Some(sf) = special_fee_sats {
        warnings.push(format!(
            "this future costs {} RTM in network fees on top of the miner fee",
            sf / COIN
        ));
    }
    // P6-M4b: the draft reports the three numbers of a fee-included send —
    // what the recipient gets, the fee, and the total (the round number
    // that leaves the wallet). The GUI and the CLI render this line; the
    // same three numbers also hold structurally (recipient output +
    // `miner_fee_sats` = the total, the fee included or not).
    if fee_included {
        warnings.push(format!(
            "fee included: total {amount} sat = recipient {payment} sat + fee {} sat (the fee comes out of the recipient's output)",
            sel.fee_sat
        ));
    }

    // 6. Outputs: payment first, change last (internal chain index from
    //    the selection). P6-M4b: for a fee-included total the payment
    //    output is `amount − fee` — the fee comes out of it.
    let to_script = p2pkh_script(&req.to)?;
    let to_ours = keymap.contains_key(&req.to.display(&rt.params));
    let mut outputs: Vec<TxOut> = vec![TxOut {
        value: payment,
        script: to_script.clone(),
    }];
    let mut output_views: Vec<(ScriptViewLike, bool)> = vec![(
        ScriptViewLike {
            script: to_script,
            address: req.to.clone(),
            value: payment,
        },
        to_ours,
    )];
    let mut dest: Option<DraftTarget> = None;
    if sel.change_sat > 0 {
        let idx = sel
            .change_index
            .ok_or_else(|| CoreError::Other("selection lost its change index".into()))?;
        // Fable F11 (P4-B5-1): a mixed wallet pays change to a fresh
        // internal-chain address (as before); a WIF-only wallet has no
        // internal chain — change goes to the first imported key's address
        // (the same address `receive_address` falls back to, PLAN §6.1).
        // The derived index is a per-draft reservation placeholder there;
        // nothing is persisted for the imported destination.
        let change_addr = match keychain {
            Some(kc) => {
                let pk = kc
                    .pubkey_at(ACCOUNT, true, idx)
                    .map_err(|e| CoreError::Other(e.to_string()))?;
                Address::p2pkh(Hash160::of(&pk.serialize()))
            }
            None => {
                let acc = imported.ok_or(CoreError::WalletLocked)?;
                let first = acc.keys().next().ok_or_else(|| {
                    CoreError::Other("wallet holds no key for the change output".into())
                })?;
                // The key's address in ITS imported form (P4F-4): an
                // uncompressed key's coins live on its uncompressed address
                // (the 65-byte key's hash, not the compressed form's).
                Address::p2pkh(Hash160::of(&first.public_key_bytes()))
            }
        };
        let change_display = change_addr.display(&rt.params);
        dest = match keychain {
            Some(_) => Some(DraftTarget::Internal {
                index: idx,
                address: change_display,
            }),
            None => Some(DraftTarget::ImportedAddress),
        };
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
            true, // the change output sits on one of our own addresses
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
            dest,
            created_at: now_unix_secs(),
            future: future_params,
            asset: None,
        },
    );

    // The MINER fee: `inputs − target − change`, where the future's
    // target includes the special fee (it is burned, not an output —
    // `checkSpecialTxFee` subtracts it from `inputs − outputs` before the
    // min-relay check). The target is the PAYMENT output's value — for a
    // fee-included total that is `amount − fee` (the fee rides on top,
    // paid from the recipient output), so `actual_fee` recovers
    // `fee_sat` (+ any dropped sub-dust surplus) exactly.
    let fee_target = match special_fee_sats {
        Some(sf) => amount.saturating_add(sf),
        None => payment,
    };

    // P5-FX-008: say WHICH output is the change (the payment is always
    // index 0; the change sits at the end when present — the GUI renders
    // and totals from this, never from position).
    let rtm_change_index = (sel.change_sat > 0).then_some(output_views.len() - 1);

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
        miner_fee_sats: sel.actual_fee(fee_target),
        special_fee_sats,
        size_bytes: sel.size_bytes as u32,
        warnings,
        change_index: rtm_change_index,
        asset_change_index: None,
    })
}

// ---------------------------------------------------------------------------
// 553b — draft_send_max (P5-C1-2 decision 3)

/// Build a `SendAmount::Max` draft (api.rs row 553, P5-C1-2): spend
/// EVERY spendable RTM coin into ONE payment output — no change — and
/// size the miner fee like [`sweep_imported`]'s one-output path (input
/// sizes + one output + overhead). The [`Draft`] then shows the
/// resulting amount (Fable 048 — Core sizes Max): `amount +
/// miner_fee == the spendable total`, by construction.
///
/// Finding 001: only `Coin::is_spendable()` coins become inputs —
/// immature, frozen and asset rows are left in place, each named in the
/// draft's warnings with the same note [`sweep_imported`] uses
/// (finding 029), and the "no spendable coins" refusal looks at the
/// filtered list.
///
/// Refusals, before any state is touched:
/// - a future wrapper (v0: pass a fixed amount);
/// - a locked wallet (`WalletLocked`);
/// - no spendable coin (typed `Other` naming the state);
/// - fee rate 0 sat/vB (below the min relay);
/// - `total < fee` → typed `InsufficientFunds`;
/// - `total − fee` below the dust threshold → typed sub-dust refusal
///   (the same refusal `sweep_imported` makes).
pub(crate) fn draft_send_max(rt: &mut CoreRuntime, req: &SendRequest) -> Result<Draft, CoreError> {
    if req.future.is_some() {
        return Err(CoreError::Other(
            "Max amount does not combine with a future wrapper yet: pass a fixed amount".into(),
        ));
    }
    // Fable F13: release the indexes held by expired drafts first —
    // the same order as `draft_send`.
    purge_expired_drafts(rt);
    let keychain = rt.keychain.as_ref();
    let imported = rt.imported.as_ref();
    if keychain.is_none() && imported.is_none() {
        return Err(CoreError::WalletLocked);
    }
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;

    // 1. Coins: the ledger's selectable utxos (read-only open on the same
    //    WAL file; the handle drops before any write path) — ALL of them;
    //    there is no selection step for Max. Finding 001: only the
    //    spendable ones become inputs — immature, frozen and asset rows
    //    are left in place, each named in the draft's warnings with the
    //    same note `sweep_imported` uses (finding 029).
    let db_path = db.path();
    let ledger = Ledger::open(db_path, rt.params)
        .map_err(|e: LedgerError| CoreError::Other(format!("ledger open: {e}")))?;
    let views = ledger
        .selectable_utxos()
        .map_err(|e: LedgerError| CoreError::Other(format!("selectable_utxos: {e}")))?;
    drop(ledger);
    let all: Vec<Coin> = sized_coins(&views, rt)?;
    let mut skipped: Vec<String> = Vec::new();
    let coins: Vec<Coin> = all
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            if c.is_spendable() {
                Some(c.clone())
            } else {
                skipped.push(sweep_skip_note(c.flags, &views[i].address));
                None
            }
        })
        .collect();
    if coins.is_empty() {
        // The refusal looks at the FILTERED list (finding 001): nothing at
        // all vs. coins that are not spendable yet, named.
        let detail = if all.is_empty() {
            "the wallet balance is zero".to_string()
        } else {
            skipped.join("; ")
        };
        return Err(CoreError::Other(format!(
            "no spendable coins to send: {detail}"
        )));
    }

    // 2. Fee rate (sat/vB): request > settings > NORMAL preset — the same
    //    ladder as `draft_send` (floor/ceiling in one helper, P6-F005).
    let sat_vb = match req.fee_rate_sats_per_vb {
        Some(v) => Some(v),
        None => settings_fee(db)?,
    };
    let rate = fee_rate_from_sats_per_vb(sat_vb)?;

    // 3. Size: every (spendable) coin into one output, each input at its
    //    real size (P4F-4 / finding 025: an uncompressed imported key
    //    pushes 65 bytes, a 180 B input) — the one sizing function.
    //    Finding 026 (DECIDED by Michael 11-22): when the coins do not fit
    //    one standard transaction, Send all REFUSES — it never sends less
    //    than all.
    let size = coinselect::coins_tx_size(&coins, 1);
    if !coinselect::fits_standard(size) {
        return Err(CoreError::TxTooLarge { coins: coins.len() });
    }

    // 4. Inputs: every (spendable) coin, matched to its derived or imported
    //    key — the same keymap `draft_send` uses (scan window + imported
    //    keys).
    let keymap = keymap(keychain, rt)?;
    let mut inputs = Vec::with_capacity(coins.len());
    let mut input_views = Vec::with_capacity(coins.len());
    let mut total: u64 = 0;
    for c in &coins {
        let view = views
            .iter()
            .find(|v| v.txid == c.outpoint.txid && v.vout == c.outpoint.vout)
            .ok_or_else(|| CoreError::Other("selected coin missing from the ledger".into()))?;
        let addr = Address::parse(&view.address, &rt.params)
            .map_err(|e| CoreError::Other(format!("utxo {}: {e}", view.address)))?;
        let script = p2pkh_script(&addr)?;
        let key_source = keymap.get(&view.address).copied().ok_or_else(|| {
            CoreError::Other(format!(
                "utxo {}:{} not owned by any derived or imported key in the scan window",
                c.outpoint.txid, c.outpoint.vout
            ))
        })?;
        total += c.amount_sat;
        inputs.push(SpendInput {
            outpoint: c.outpoint,
            value: c.amount_sat,
            prev_script: script.clone(),
            key_source,
        });
        input_views.push(ScriptViewLike {
            script,
            address: addr,
            value: c.amount_sat,
        });
    }

    // 5. Fee: on the one-output size of step 3.
    let fee = coinselect::fee_for_size(rate, size);
    if total < fee {
        return Err(CoreError::InsufficientFunds {
            required_sats: fee,
            available_sats: total,
        });
    }
    let amount = total - fee;
    if amount < coinselect::DUST_P2PKH {
        return Err(CoreError::Other(format!(
            "Max would pay a sub-dust output: the {} sat miner fee leaves {} sats, below the {dust} sat threshold",
            fee,
            amount,
            dust = coinselect::DUST_P2PKH
        )));
    }

    // 6. Output: the single payment to the destination — no change output,
    //    so there is no destination to reserve (`dest` stays `None`).
    let to_script = p2pkh_script(&req.to)?;
    let to_ours = keymap.contains_key(&req.to.display(&rt.params));
    let outputs: Vec<TxOut> = vec![TxOut {
        value: amount,
        script: to_script.clone(),
    }];
    let output_views: Vec<(ScriptViewLike, bool)> = vec![(
        ScriptViewLike {
            script: to_script,
            address: req.to.clone(),
            value: amount,
        },
        to_ours,
    )];

    // 7. Store the draft and shape the frozen `Draft`.
    let id = DraftId(rt.next_draft_id);
    rt.next_draft_id += 1;
    rt.drafts.insert(
        id,
        StoredDraft {
            inputs,
            outputs: outputs.clone(),
            dest: None,
            created_at: now_unix_secs(),
            future: None,
            asset: None,
        },
    );

    // The miner fee is `inputs − output`; by construction `total −
    // amount == fee`, so the draft shows amount + fee = the spendable
    // total.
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
        miner_fee_sats: fee,
        special_fee_sats: None,
        size_bytes: size as u32,
        // Finding 001: the non-spendable coins left in place, each named.
        warnings: skipped,
        // Max spends everything into the one payment output — no change.
        change_index: None,
        asset_change_index: None,
    })
}

// ---------------------------------------------------------------------------
// 558 — draft_asset_send (P4-B3-2; spec 06 §3.6)

/// Build an asset-spend draft (api.rs row 558).
///
/// Refused UNLESS the asset's decimals come from a **verified** source
/// (P4-A3, PLAN §6.8): a missing cached row, an `Unverified` (explorer)
/// row or a `Raw` row refuses BEFORE any state is touched — an
/// unverified send never becomes a draft. Then it builds through P4-B3-1:
/// asset selection over the ledger's asset rows (`select_asset`), RTM fee
/// coins funding the network fee (asset outputs carry 0 RTM — an asset
/// transfer has no RTM payment), and `prepare_confirm` signs through the
/// builder's `build_asset`, where the four sender-consensus rules and the
/// verified `validateAmount` rule run.
pub(crate) fn draft_asset_send(
    rt: &mut CoreRuntime,
    req: &AssetSendRequest,
) -> Result<Draft, CoreError> {
    // 0. Purge expired drafts FIRST (Fable F13 — `draft_send`'s order;
    //    before the db borrow below).
    purge_expired_drafts(rt);

    // 1. Verified-metadata gate (PLAN §6.8) — before the ledger, before
    //    any draft state.
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let cached = crate::asset_meta::cache_get(db.conn(), &req.asset_id)
        .map_err(|e| CoreError::Other(e.to_string()))?;
    let meta = match cached {
        Some(m) if m.source == crate::asset_meta::MetaSource::Verified => m,
        Some(m) => {
            return Err(CoreError::Other(format!(
                "asset {} send refused: decimals not verified (source {}); sending stays disabled until the decimals come from the verified NewAsset payload",
                req.asset_id, m.source
            )));
        }
        None => {
            return Err(CoreError::Other(format!(
                "unknown asset {}: no metadata resolved (run `sync` so the resolver lands a row)",
                req.asset_id
            )));
        }
    };
    let decimals = meta.decimals.ok_or_else(|| {
        CoreError::Other(format!(
            "asset {}: verified row carries no decimals (corrupt cache); run `sync`",
            req.asset_id
        ))
    })?;
    // P6-V03 (finding 030 item 2): consensus caps decimals at 8, so a row
    // above that is corrupt — a typed error, never a panic on data from
    // disk (AGENTS rule 5; `10^(8 − decimals)` used to underflow).
    if decimals > 8 {
        return Err(CoreError::Other(format!(
            "asset {}: corrupt asset metadata (decimals {decimals}; the network allows 0-8); run `sync` to resolve it again",
            req.asset_id
        )));
    }

    // Core's `validateAmount` (spec 06 §3.6): positive and a multiple of
    // 10^(8−decimals) base units. A too-many-decimals amount is refused
    // locally here, never by the node.
    if req.amount <= 0 {
        return Err(CoreError::Other(format!(
            "asset {} amount must be positive (got {} base units)",
            req.asset_id, req.amount
        )));
    }
    let step: i64 = 10i64.checked_pow(8 - u32::from(decimals)).ok_or_else(|| {
        CoreError::Other(format!(
            "asset {}: corrupt asset metadata (decimals {decimals})",
            req.asset_id
        ))
    })?;
    if req.amount % step != 0 {
        return Err(CoreError::Other(format!(
            "asset {} amount {} base units fails validateAmount ({} decimals): too many decimal places",
            req.asset_id, req.amount, decimals
        )));
    }
    let named_ids: BTreeSet<u64> = req.unique_ids.iter().copied().collect();
    if !named_ids.is_empty() {
        if !meta.unique {
            return Err(CoreError::Other(format!(
                "unique ids are only for unique assets ({})",
                req.asset_id
            )));
        }
        let want = (named_ids.len() as i64) * coinselect::ASSET_COIN;
        if req.amount != want {
            return Err(CoreError::Other(format!(
                "--unique-id names {} id(s) = {} base units but the amount is {}; keep them in step",
                named_ids.len(),
                want,
                req.amount
            )));
        }
    }

    // v0 builds P2PKH payments only (ADR-0004) — same rule as `draft_send`.
    let to_hash = match &req.to {
        Address::P2pkh(h) => *h,
        other => {
            return Err(CoreError::Other(format!(
                "v0 builds P2PKH payments only (destination {other:?} is not P2PKH)"
            )));
        }
    };

    // 2. Coins: the ledger's selectable utxos (read-only open on the same
    //    WAL file; the handle is dropped before any write path). Asset
    //    rows (FLAG_ASSET) become `AssetCoin`s; the rest are RTM fee
    //    coins — `Coin::is_spendable` already excludes the asset rows, so
    //    the network fee can never be funded by asset value. The wallet
    //    must be UNLOCKED: the key paths come from the keychain.
    // P6-V03 (finding 030 item 3): a WIF-only wallet is unlocked with no
    // keychain — say what is true instead of "wallet is locked" (the asset
    // change needs a derived internal address).
    let keychain = match (rt.keychain.as_ref(), rt.imported.as_ref()) {
        (Some(kc), _) => kc,
        (None, None) => return Err(CoreError::WalletLocked),
        (None, Some(_)) => {
            return Err(CoreError::Other(
                "asset sends need a wallet created from words: this wallet was restored from WIF keys, so it has no address for the asset change".into(),
            ));
        }
    };
    let db_path = db.path();
    let ledger = Ledger::open(db_path, rt.params)
        .map_err(|e: LedgerError| CoreError::Other(format!("ledger open: {e}")))?;
    let views = ledger
        .selectable_utxos()
        .map_err(|e: LedgerError| CoreError::Other(format!("selectable_utxos: {e}")))?;
    drop(ledger);
    let asset_coins: Vec<AssetCoin> = views
        .iter()
        .filter_map(|v| AssetCoin::from_view(v, &rt.params))
        .collect();
    // P6-V03 (finding 025): every input at its real size — 180 B on an
    // uncompressed imported key's address.
    let uncompressed = uncompressed_addresses(rt)?;
    let rtm_coins: Vec<Coin> = views
        .iter()
        .map(|v| sized_coin(v, &uncompressed))
        .filter(|c| c.is_spendable())
        .collect();

    // 3. Fee rate (sat/vB): request > settings > NORMAL preset (same
    //    priority as `draft_send`; floor/ceiling in one helper, P6-F005).
    let sat_vb = match req.fee_rate_sats_per_vb {
        Some(v) => Some(v),
        None => settings_fee(db)?,
    };
    let rate = fee_rate_from_sats_per_vb(sat_vb)?;

    // 4. Change index: the FIRST unused internal index, reserved per
    //    draft in memory (Fable F13). Shared by the asset change output
    //    and the RTM change output when both are built.
    let base_index = crate::wallet_runtime::next_internal_index(db)?;
    let reserved: BTreeSet<u32> = rt
        .drafts
        .values()
        .filter_map(|d| match &d.dest {
            Some(DraftTarget::Internal { index, .. }) => Some(*index),
            _ => None,
        })
        .collect();
    let mut change_index = base_index;
    while reserved.contains(&change_index) {
        change_index += 1;
    }

    // 5. Asset selection (P4-B3-1): largest-first + asset change for a
    //    fungible target; exact-id match when unique ids are named.
    let sel = if named_ids.is_empty() {
        coinselect::select_asset(&asset_coins, &req.asset_id, req.amount, Some(change_index))
            .map_err(map_select_asset)?
    } else {
        select_unique_by_ids(&asset_coins, &req.asset_id, &named_ids)?
    };

    // 6. Key-path map for the scan window (unlocked keychain derivation).
    let keymap = keymap(Some(keychain), rt)?;
    let mut warnings: Vec<String> = Vec::new();

    // 7. Payment outputs first. A unique send gets one output per
    //    contiguous run of the sent ids — a single `(uniqueId, amount)`
    //    pair expresses exactly one contiguous range, and the selected
    //    coins' ranges (combined, adjacent runs merged) are the sent set:
    //    a count-matched send picked several coins, a named-id send's
    //    coins cover exactly the named ids (the whole-coin rule in
    //    `select_unique_by_ids`).
    let is_unique = meta.unique;
    let to_ours = keymap.contains_key(&req.to.display(&rt.params));
    let mut outputs: Vec<TxOut> = Vec::new();
    let mut output_views: Vec<(ScriptViewLike, bool, Option<AssetTransfer>)> = Vec::new();
    let push_asset_output =
        |outputs: &mut Vec<TxOut>,
         output_views: &mut Vec<(ScriptViewLike, bool, Option<AssetTransfer>)>,
         t: AssetTransfer,
         hash: Hash160,
         addr: Address,
         ours: bool|
         -> Result<(), CoreError> {
            let script = Script::p2pkh_asset_transfer(hash, &t)
                .map_err(|e| CoreError::Other(format!("asset script: {e}")))?;
            let script = script.as_bytes().to_vec();
            outputs.push(TxOut {
                value: 0,
                script: script.clone(),
            });
            output_views.push((
                ScriptViewLike {
                    script,
                    address: addr,
                    value: 0,
                },
                ours,
                Some(t),
            ));
            Ok(())
        };
    if is_unique {
        let ranges: Vec<(u64, u64)> = sel
            .coins
            .iter()
            .map(|c| {
                let start = c.unique_id.unwrap_or(0);
                (start, start + c.unique_count() as u64)
            })
            .collect();
        for (start, end) in coinselect::combine_unique_ranges(ranges) {
            let t = AssetTransfer {
                asset_id: req.asset_id.clone(),
                is_unique: true,
                unique_id: Some(start),
                amount: (end - start) as i64 * coinselect::ASSET_COIN,
            };
            push_asset_output(
                &mut outputs,
                &mut output_views,
                t,
                to_hash,
                req.to.clone(),
                to_ours,
            )?;
        }
    } else {
        let t = AssetTransfer {
            asset_id: req.asset_id.clone(),
            is_unique: false,
            unique_id: None,
            amount: req.amount,
        };
        push_asset_output(
            &mut outputs,
            &mut output_views,
            t,
            to_hash,
            req.to.clone(),
            to_ours,
        )?;
    }

    // 8. RTM fee coins: asset outputs carry 0 RTM, so the network fee
    //    comes from RTM coins alone (no RTM payment). The fee is sized on
    //    the tx's EXACT size — asset scripts are longer than P2PKH, so
    //    `p2pkh_tx_size` would underprice it. The asset change output
    //    (step 9) is already accounted for here at its REAL script length
    //    — a 64-hex fungible id serializes to 106 bytes (P2PKH frame ‖
    //    OP_ASSET_ID ‖ PUSHDATA1("rtm" ‖ CAssetTransfer) ‖ OP_DROP); the
    //    old flat 72-byte guess was 34 short (P4F-3). An RTM change adds
    //    9 + 25.
    let payment_out_bytes: usize = outputs.iter().map(|o| 9 + o.script.len()).sum();
    // Sized from the script step 9 will actually build (same id, same
    // `is_unique: false` shape), not a constant.
    let asset_change_bytes: usize = if sel.change_amount > 0 {
        let t = AssetTransfer {
            asset_id: req.asset_id.clone(),
            is_unique: false,
            unique_id: None,
            amount: sel.change_amount,
        };
        let len = Script::asset_transfer_script_len(&t)
            .map_err(|e| CoreError::Other(format!("asset script: {e}")))?;
        9 + len
    } else {
        0
    };
    // P6-V03: the one sizing function (`coinselect::tx_size`) over the
    // REAL input sizes — the asset coins' (per key form) plus the RTM fee
    // coins' `rtm_bytes` — and the real output count and bytes (9 + 25 for
    // an RTM change output).
    let asset_in_bytes: usize = sel
        .coins
        .iter()
        .map(|c| {
            views
                .iter()
                .find(|v| v.txid == c.outpoint.txid && v.vout == c.outpoint.vout)
                .map_or(coinselect::INPUT_SIZE_P2PKH, |v| {
                    sized_coin(v, &uncompressed).input_size
                })
        })
        .sum();
    let n_asset_out = outputs.len() + usize::from(sel.change_amount > 0);
    let fee_size = |n_rtm: usize, rtm_bytes: usize, rtm_change: bool| {
        coinselect::tx_size(
            sel.coins.len() + n_rtm,
            asset_in_bytes + rtm_bytes,
            n_asset_out + usize::from(rtm_change),
            payment_out_bytes
                + asset_change_bytes
                + if rtm_change {
                    coinselect::OUTPUT_SIZE_P2PKH
                } else {
                    0
                },
        )
    };
    let fee_of = |n_rtm: usize, rtm_bytes: usize, rtm_change: bool| {
        coinselect::fee_for_size(rate, fee_size(n_rtm, rtm_bytes, rtm_change))
    };
    if rtm_coins.is_empty() {
        return Err(CoreError::InsufficientFunds {
            required_sats: fee_of(1, coinselect::INPUT_SIZE_P2PKH, false),
            available_sats: 0,
        });
    }
    // Pass A: the smallest RTM coin that covers the fee (no
    // fragmentation when one coin suffices). The coin's value picks the
    // SHAPE, judged against that shape's OWN fee: ≥ the with-change fee +
    // dust → an RTM change output; between the two fees (or above the
    // no-change fee only) → the no-change shape, with the surplus over the
    // no-change fee absorbed into the fee (the with-change fee is 34 B —
    // the change output — MORE, so subtracting it of a smaller coin
    // underflows; P4F-3). A sub-dust change output would itself be a node
    // rejection — the same drop rule as `draft_send`. Pass B: a
    // largest-first prefix until the fee is covered (`largest_first`'s
    // shape).
    let mut rtm_inputs: Vec<Coin> = Vec::new();
    let mut rtm_change: u64 = 0;
    let mut asc = rtm_coins.clone();
    asc.sort_by(|a, b| {
        a.amount_sat
            .cmp(&b.amount_sat)
            .then_with(|| a.outpoint.txid.cmp(&b.outpoint.txid))
            .then_with(|| a.outpoint.vout.cmp(&b.outpoint.vout))
    });
    if let Some(c) = asc
        .iter()
        .find(|c| c.amount_sat >= fee_of(1, c.input_size, false))
    {
        let c = c.clone();
        let f_no = fee_of(1, c.input_size, false);
        let f_chg = fee_of(1, c.input_size, true);
        if c.amount_sat >= f_chg.saturating_add(coinselect::DUST_P2PKH) {
            rtm_change = c.amount_sat.saturating_sub(f_chg);
        } else if c.amount_sat > f_no {
            warnings.push(format!(
                "RTM surplus {} sats absorbed into the fee (no-change shape)",
                c.amount_sat.saturating_sub(f_no)
            ));
        }
        rtm_inputs.push(c);
    } else {
        let mut desc = rtm_coins.clone();
        desc.sort_by(|a, b| {
            b.amount_sat
                .cmp(&a.amount_sat)
                .then_with(|| a.outpoint.txid.cmp(&b.outpoint.txid))
                .then_with(|| a.outpoint.vout.cmp(&b.outpoint.vout))
        });
        let mut sum: u64 = 0;
        let mut rtm_bytes: usize = 0;
        for c in desc {
            rtm_inputs.push(c.clone());
            sum += c.amount_sat;
            rtm_bytes += c.input_size;
            let fee_chg = fee_of(rtm_inputs.len(), rtm_bytes, true);
            if sum >= fee_chg {
                let surplus = sum - fee_chg;
                if surplus >= coinselect::DUST_P2PKH {
                    rtm_change = surplus;
                } else if surplus > 0 {
                    warnings.push(format!(
                        "sub-dust RTM change {} sats absorbed into the fee",
                        surplus
                    ));
                }
                break;
            }
            if sum >= fee_of(rtm_inputs.len(), rtm_bytes, false) {
                break;
            }
        }
        if rtm_change == 0 && sum < fee_of(rtm_inputs.len(), rtm_bytes, false) {
            return Err(CoreError::InsufficientFunds {
                required_sats: fee_of(rtm_inputs.len(), rtm_bytes, false),
                available_sats: sum,
            });
        }
    }
    // P6-V03 (finding 026): the standard size limit, on the final shape.
    let rtm_bytes_total: usize = rtm_inputs.iter().map(|c| c.input_size).sum();
    let size = fee_size(rtm_inputs.len(), rtm_bytes_total, rtm_change > 0);
    if !coinselect::fits_standard(size) {
        return Err(CoreError::TxTooLarge {
            coins: sel.coins.len() + rtm_inputs.len(),
        });
    }

    // 9. Change: the asset surplus (fungible only — unique sends are
    //    exact id matches) and the RTM fee surplus both go to ONE fresh
    //    internal address (Core's dust policy exempts asset outputs, so
    //    the asset surplus is used as-is).
    let mut change_info: Option<(u32, String)> = None;
    // P5-FX-008: WHICH outputs are the change (an asset draft can carry
    // BOTH an asset change and an RTM change on one fresh internal
    // address) — recorded at the push sites, never inferred from
    // position by the GUI.
    let mut asset_change_index: Option<usize> = None;
    let mut rtm_change_index: Option<usize> = None;
    if sel.change_amount > 0 || rtm_change > 0 {
        let idx = if sel.change_amount > 0 {
            sel.change_index
                .ok_or_else(|| CoreError::Other("asset selection lost its change index".into()))?
        } else {
            change_index
        };
        let pk = keychain
            .pubkey_at(ACCOUNT, true, idx)
            .map_err(|e| CoreError::Other(e.to_string()))?;
        let h = Hash160::of(&pk.serialize());
        let addr = Address::p2pkh(h);
        change_info = Some((idx, addr.display(&rt.params)));
        if sel.change_amount > 0 {
            let t = AssetTransfer {
                asset_id: req.asset_id.clone(),
                is_unique: false,
                unique_id: None,
                amount: sel.change_amount,
            };
            asset_change_index = Some(output_views.len());
            push_asset_output(&mut outputs, &mut output_views, t, h, addr.clone(), true)?;
        }
        if rtm_change > 0 {
            rtm_change_index = Some(output_views.len());
            outputs.push(TxOut {
                value: rtm_change,
                script: p2pkh_script(&addr)?,
            });
            output_views.push((
                ScriptViewLike {
                    script: p2pkh_script(&addr)?,
                    address: addr,
                    value: rtm_change,
                },
                true,
                None,
            ));
        }
    }

    // 10. Inputs: the asset coins first (their FULL asset script as
    //     `prev_script` — P4-B3-1), then the RTM fee coins.
    let mut inputs: Vec<SpendInput> = Vec::with_capacity(sel.coins.len() + rtm_inputs.len());
    let mut input_views: Vec<(ScriptViewLike, Option<AssetTransfer>)> =
        Vec::with_capacity(sel.coins.len() + rtm_inputs.len());
    for c in &sel.coins {
        let view = views
            .iter()
            .find(|v| v.txid == c.outpoint.txid && v.vout == c.outpoint.vout)
            .ok_or_else(|| {
                CoreError::Other("selected asset coin missing from the ledger".into())
            })?;
        let addr = Address::parse(&view.address, &rt.params)
            .map_err(|e| CoreError::Other(format!("utxo {}: {e}", view.address)))?;
        let key_source = keymap.get(&view.address).copied().ok_or_else(|| {
            CoreError::Other(format!(
                "utxo {}:{} not owned by any derived or imported key in the scan window",
                c.outpoint.txid, c.outpoint.vout
            ))
        })?;
        inputs.push(SpendInput {
            outpoint: c.outpoint,
            value: 0,
            prev_script: c.prev_script.clone(),
            key_source,
        });
        let t = AssetTransfer {
            asset_id: c.asset_id.clone(),
            is_unique: c.is_unique,
            unique_id: c.unique_id,
            amount: c.amount,
        };
        input_views.push((
            ScriptViewLike {
                script: c.prev_script.clone(),
                address: addr,
                value: 0,
            },
            Some(t),
        ));
    }
    for c in &rtm_inputs {
        let view = views
            .iter()
            .find(|v| v.txid == c.outpoint.txid && v.vout == c.outpoint.vout)
            .ok_or_else(|| CoreError::Other("selected fee coin missing from the ledger".into()))?;
        let addr = Address::parse(&view.address, &rt.params)
            .map_err(|e| CoreError::Other(format!("utxo {}: {e}", view.address)))?;
        let script = p2pkh_script(&addr)?;
        let key_source = keymap.get(&view.address).copied().ok_or_else(|| {
            CoreError::Other(format!(
                "utxo {}:{} not owned by any derived or imported key in the scan window",
                c.outpoint.txid, c.outpoint.vout
            ))
        })?;
        inputs.push(SpendInput {
            outpoint: c.outpoint,
            value: c.amount_sat,
            prev_script: script.clone(),
            key_source,
        });
        input_views.push((
            ScriptViewLike {
                script,
                address: addr,
                value: c.amount_sat,
            },
            None,
        ));
    }

    // 11. Store the draft and shape the frozen `Draft`.
    let id = DraftId(rt.next_draft_id);
    rt.next_draft_id += 1;
    let asset_meta = meta.meta().ok_or_else(|| {
        CoreError::Other("verified asset row lost its metadata (corrupt cache)".into())
    })?;
    rt.drafts.insert(
        id,
        StoredDraft {
            inputs: inputs.clone(),
            outputs: outputs.clone(),
            dest: change_info.map(|(index, address)| DraftTarget::Internal { index, address }),
            created_at: now_unix_secs(),
            future: None,
            asset: Some((req.asset_id.clone(), asset_meta)),
        },
    );

    // The MINER fee: what the RTM coins leave behind after the change
    // (always ≥ the sized fee — pass A/B guarantee it; an exact-hit or
    // absorbed-surplus case just pays a little more).
    let miner_fee: u64 = rtm_inputs
        .iter()
        .map(|c| c.amount_sat)
        .sum::<u64>()
        .saturating_sub(rtm_change);
    Ok(Draft {
        id,
        inputs: input_views
            .into_iter()
            .map(|(v, asset)| crate::api::ScriptView {
                script: v.script,
                address: Some(v.address),
                value_sats: Some(v.value),
                is_ours: true,
                asset,
            })
            .collect(),
        outputs: output_views
            .into_iter()
            .map(|(v, ours, asset)| crate::api::ScriptView {
                script: v.script,
                address: Some(v.address),
                value_sats: Some(v.value),
                is_ours: ours,
                asset,
            })
            .collect(),
        miner_fee_sats: miner_fee,
        special_fee_sats: None,
        size_bytes: size as u32,
        warnings,
        change_index: rtm_change_index,
        asset_change_index,
    })
}

/// `select_asset`'s error → frozen `CoreError` (asset-specific variants
/// keep their messages; the id-less `InsufficientFunds` carries base
/// units, which its message names).
fn map_select_asset(e: coinselect::SelectError) -> CoreError {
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

/// Exact-id unique selection (P4-B3-2): the coins whose id ranges cover
/// the requested ids, refused when a covering coin holds ids that were
/// not named — raptor-lite spends unique coins WHOLE: a coin's range is
/// never split (Core's `sendasset` splits ranges wallet-side; the SPV
/// wallet keeps the stricter, simpler rule).
fn select_unique_by_ids(
    coins: &[AssetCoin],
    asset_id: &str,
    ids: &BTreeSet<u64>,
) -> Result<coinselect::AssetSelection, CoreError> {
    let mine: Vec<&AssetCoin> = coins
        .iter()
        .filter(|c| c.is_selectable() && c.asset_id == asset_id && c.is_unique)
        .collect();
    if mine.is_empty() {
        return Err(CoreError::Other(format!(
            "no selectable unique coins for asset {asset_id} (named ids {}…{})",
            ids.iter().next().unwrap_or(&0),
            ids.iter().next_back().unwrap_or(&0)
        )));
    }
    let mut chosen: Vec<AssetCoin> = Vec::new();
    for c in &mine {
        let start = c.unique_id.unwrap_or(0);
        let end = start + c.unique_count() as u64;
        if (start..end).any(|id| ids.contains(&id)) {
            // Whole-coin rule: EVERY id the coin holds must be named,
            // or the request would split the coin's range.
            if !(start..end).all(|id| ids.contains(&id)) {
                return Err(CoreError::Other(format!(
                    "unique ids refused for {asset_id}: the coin holding {start}-{end} includes ids not named — raptor-lite spends unique coins whole (a range is never split)"
                )));
            }
            chosen.push((**c).clone());
        }
    }
    if chosen.is_empty() {
        return Err(CoreError::Other(format!(
            "no coin holdings cover the named unique ids for {asset_id} (held ranges never overlap them)"
        )));
    }
    chosen.sort_by_key(|c| c.unique_id.unwrap_or(0));
    let inputs_amount: i64 = chosen.iter().map(|c| c.amount).sum();
    Ok(coinselect::AssetSelection {
        coins: chosen,
        inputs_amount,
        change_amount: 0,
        change_index: None,
    })
}

/// The network's futures special fee in whole RTM — spork 22's
/// `futures_fee_rtm`, read from the SPV chain store's `sporks` table
/// (`<data_dir>/<chain>/chain.sqlite`, written by the sporks phase, PLAN
/// §5.2 step 5) and gated on the spork's active state exactly like
/// Core's `getFutureFees` (src/future/fee.cpp:14-19): `0` while the
/// spork is inactive (an OFF spork stores a future timestamp, never a
/// fee — blindly decoding one would burn its low bytes), the decoded
/// low byte while active. Read-only open: a missing store (no sync yet)
/// or a missing row is `None` (the caller refuses the future send) —
/// unknown is not zero — never a created file or a side effect
/// (AGENTS rule 5).
fn spork22_futures_fee_rt(rt: &CoreRuntime) -> Option<u32> {
    let db = rt
        .cfg
        .data_dir
        .join(rt.cfg.network.name())
        .join("chain.sqlite");
    let conn = Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let value: i64 = conn
        .query_row(
            "SELECT value FROM sporks WHERE name = ?1",
            params![SPORK_SPECIAL_TX_FEE_ID],
            |r| r.get(0),
        )
        .ok()?;
    Some(rl_spv::sporks::special_fee_when_active(value, now_unix_secs()).futures_fee_rtm)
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

/// P6-F005 (finding 005): the ceiling for a custom fee rate in sat/vB —
/// the GUI form's limit (`rl-gui` caps a custom rate at 1..=1,000
/// sat/vB). Core enforces it too: a request rate, the stored settings
/// row and every frontend pay at most this rate. The presets (1 / 2 /
/// 5 sat/vB) sit far below it.
pub(crate) const MAX_FEE_RATE_SAT_PER_VB: u32 = 1_000;

/// P6-F005 (finding 005): the ONE rate→[`FeeRate`] conversion on the send
/// path — `draft_send`, `draft_send_max`, `draft_asset_send` and
/// `sweep_imported` each used to repeat the same match verbatim. `0` is
/// below the min relay (the pre-existing refusal), above
/// [`MAX_FEE_RATE_SAT_PER_VB`] is a typed error naming the limit and the
/// unit, `None` falls back to the NORMAL preset. The ×1,000
/// sat/vB→sat/kB boundary happens here and only here. `set_settings`
/// validates the stored rate through the same rule.
pub(crate) fn fee_rate_from_sats_per_vb(sat_vb: Option<u32>) -> Result<FeeRate, CoreError> {
    match sat_vb {
        Some(0) => Err(CoreError::Other(
            "fee rate 0 sat/vB is below the min relay (1 sat/vB = 1,000 sat/kB)".into(),
        )),
        Some(v) if v > MAX_FEE_RATE_SAT_PER_VB => Err(CoreError::Other(format!(
            "fee rate {v} sat/vB is above the max of 1,000 sat/vB (the GUI form's limit); \
             the presets are economy 1, normal 2, priority 5 sat/vB"
        ))),
        Some(v) => FeeRate::custom((v as u64).saturating_mul(1_000))
            .map_err(|e| CoreError::Other(e.to_string())),
        None => Ok(FeeRate::NORMAL),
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
        // P6-V03 (finding 026): more inputs than fit one standard tx.
        coinselect::SelectError::TxTooLarge { coins } => CoreError::TxTooLarge { coins },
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

/// Key-source map over the spendable addresses: derived addresses from
/// the scan window (external `0..=(stored_max + gap)` and internal
/// likewise — the stored max comes from the `addresses` rows; an empty
/// table scans `0..gap`) when a keychain is loaded, PLUS the imported
/// keys' addresses (Fable F11, P4-B5-1) when the imported account is
/// loaded. A WIF-only wallet therefore gets a map of its imported
/// addresses alone.
fn keymap(
    keychain: Option<&Keychain>,
    rt: &CoreRuntime,
) -> Result<HashMap<String, KeySource>, CoreError> {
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
    let mut map: HashMap<String, KeySource> = HashMap::new();
    if let Some(kc) = keychain {
        // P6-F016: when the watch-only xpub is loaded, read the
        // scan-window addresses from the shared derived-address index
        // (one-step extends + base58 encode) — the same xpub the
        // keychain exports, so byte-identical strings; the pre-P6-F016
        // path ran a fresh five-step derivation with a new context per
        // address per draft.
        let via_index = rt.watch_only.as_ref();
        for internal in [false, true] {
            let chain: i64 = if internal { 1 } else { 0 };
            let m = max_idx(chain)?;
            // Empty chain (m == -1): scan 0..SCAN_GAP; else 0..=stored max + gap.
            let top = (if m < 0 { 0 } else { m + 1 }) as u64 + SCAN_GAP as u64;
            for idx in 0..top {
                let addr = match via_index {
                    Some(wo) => wo
                        .address(internal, idx as u32, &rt.params)
                        .map_err(|e| CoreError::Other(e.to_string()))?,
                    None => kc
                        .address(ACCOUNT, internal, idx as u32, &rt.params)
                        .map_err(|e| CoreError::Other(e.to_string()))?,
                };
                let kp = rl_wallet::builder::KeyPath {
                    account: ACCOUNT,
                    internal,
                    index: idx as u32,
                };
                map.insert(addr, KeySource::KeyPath(kp));
            }
        }
    }
    // Imported keys: each key's address maps to its hash160. `or_insert`
    // keeps a derived entry when both sources cover the same address (an
    // HD key imported as WIF) — they spend identically either way.
    if let Some(acc) = rt.imported.as_ref() {
        for key in acc.keys() {
            let addr = key
                .address(&rt.params)
                .map_err(|e| CoreError::Other(e.to_string()))?;
            // P4F-4: the hash of the key in its IMPORTED form (33/65 bytes)
            // — an uncompressed key's coins live on that form's address.
            let pkh = Hash160::of(&key.public_key_bytes());
            map.entry(addr).or_insert(KeySource::Imported(pkh));
        }
    }
    Ok(map)
}

/// P6-V03 (finding 025): the addresses of the UNCOMPRESSED imported keys
/// (in their imported form). A coin there is spent with a 65-byte key
/// push — a 180-byte input. Derived keys are always compressed, and a
/// derived address can never equal an uncompressed key's address.
fn uncompressed_addresses(rt: &CoreRuntime) -> Result<HashSet<String>, CoreError> {
    let mut set = HashSet::new();
    if let Some(acc) = rt.imported.as_ref() {
        for k in acc.keys().filter(|k| !k.is_compressed()) {
            set.insert(
                k.address(&rt.params)
                    .map_err(|e| CoreError::Other(e.to_string()))?,
            );
        }
    }
    Ok(set)
}

/// One ledger row as a selection [`Coin`] with its REAL input size
/// (`coinselect::input_size`): 180 B on an uncompressed imported key's
/// address, 148 B otherwise.
fn sized_coin(v: &UtxoView, uncompressed: &HashSet<String>) -> Coin {
    Coin::from(v).with_input_size(coinselect::input_size(!uncompressed.contains(&v.address)))
}

/// Every ledger row as a sized [`Coin`] (see [`sized_coin`]).
fn sized_coins(views: &[UtxoView], rt: &CoreRuntime) -> Result<Vec<Coin>, CoreError> {
    let uncompressed = uncompressed_addresses(rt)?;
    Ok(views.iter().map(|v| sized_coin(v, &uncompressed)).collect())
}

/// P6-V03 (finding 025; reusable by input consolidation, finding 039):
/// the last check on a SIGNED transaction before anything is persisted or
/// broadcast — a cheap guard against every present and future sizing
/// mistake. Refuses:
/// - a real serialized size of 100,000 bytes or more (Core's
///   `MAX_STANDARD_TX_SIZE`) → [`CoreError::TxTooLarge`];
/// - a miner fee (`inputs − outputs − special_fee`) below the 1 sat/byte
///   relay floor on the REAL size (Core: `fee < minRelayTxFee.GetFee(size)`),
///   or outputs that exceed the inputs;
/// - a miner fee far above the 1,000 sat/vB ceiling: more than the
///   ceiling rate on the real size plus one change output and one byte per
///   input (the estimate's 72-byte signatures may be 71), plus dust — the
///   most a dropped sub-dust change can add at that rate.
pub(crate) fn check_signed_tx(
    tx: &RawTx,
    prevouts: &[PrevOut],
    special_fee: u64,
) -> Result<(), CoreError> {
    let mut e = Encoder::new();
    tx.encode(&mut e)
        .map_err(|err| CoreError::Other(format!("fee check failed: {err}; nothing was sent")))?;
    let size = e.finish().len();
    if !coinselect::fits_standard(size) {
        return Err(CoreError::TxTooLarge {
            coins: tx.inputs.len(),
        });
    }
    let inputs = prevouts.iter().fold(0u64, |a, p| a.saturating_add(p.value));
    let outputs = tx
        .outputs
        .iter()
        .fold(0u64, |a, o| a.saturating_add(o.value));
    let fee = inputs
        .checked_sub(outputs)
        .and_then(|f| f.checked_sub(special_fee))
        .ok_or_else(|| {
            CoreError::Other(
                "fee check failed: the outputs spend more than the inputs; nothing was sent".into(),
            )
        })?;
    let floor = (size as u64) * FeeRate::MIN_RELAY / 1_000;
    if fee < floor.max(1) {
        return Err(CoreError::Other(format!(
            "fee check failed: the signed transaction pays {fee} sats for {size} bytes, below the network minimum of 1 sat per byte; nothing was sent"
        )));
    }
    let ceiling = ((size + tx.inputs.len() + coinselect::OUTPUT_SIZE_P2PKH) as u64)
        .saturating_mul(u64::from(MAX_FEE_RATE_SAT_PER_VB))
        .saturating_add(coinselect::DUST_P2PKH);
    if fee > ceiling {
        return Err(CoreError::Other(format!(
            "fee check failed: the signed transaction pays {fee} sats for {size} bytes, above the 1,000 sat per byte ceiling; nothing was sent"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 567 — confirm (the sign half; the broadcast half lives in api.rs)

/// Sign half of `confirm` (the broadcast half lives in api.rs). The
/// caller has authenticated ONCE already (Fable F13 — one KDF run per
/// send), so this does not re-unlock: it reuses the loaded keychain.
/// Before signing it re-reads the ledger (F13 staleness): every input
/// must still be selectable — unspent, live, and not spent by another tx
/// nor held by our own unmined broadcast (P3-H5) — otherwise the draft is
/// dropped (a stale draft can never become valid) with
/// `Other("draft is stale: inputs changed")`. Leaves the runtime unlocked
/// (the caller broadcasts next).
pub(crate) fn prepare_confirm(rt: &mut CoreRuntime, draft: DraftId) -> Result<RawTx, CoreError> {
    let stored = rt.drafts.remove(&draft).ok_or(CoreError::UnknownDraft)?;
    // Fable F13 staleness re-check, BEFORE signing: re-read the ledger on
    // the same WAL file (read-only open; the handle is dropped before any
    // write path, as in `draft_send`). `selectable_utxos` is the exact
    // filter the draft was built from: a coin a later tx holds is an
    // orphan to consensus, a foreign pending coin is one peer's word, an
    // own unmined broadcast's hold marks its inputs spent.
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
    let ledger = Ledger::open(db.path(), rt.params)
        .map_err(|e: LedgerError| CoreError::Other(format!("ledger open: {e}")))?;
    let selectable = ledger
        .selectable_utxos()
        .map_err(|e: LedgerError| CoreError::Other(format!("selectable_utxos: {e}")))?;
    drop(ledger);
    for input in &stored.inputs {
        // P6-V03 (finding 030 item 1): the same coin rules the draft used.
        // `selectable_utxos` keeps immature, frozen and asset rows, so each
        // matched row must still pass `Coin::is_spendable` — an asset input
        // `AssetCoin::is_selectable`, and only in an asset draft.
        let live = selectable
            .iter()
            .find(|v| v.txid == input.outpoint.txid && v.vout == input.outpoint.vout)
            .is_some_and(|v| {
                if v.flags & FLAG_ASSET != 0 {
                    stored.asset.is_some()
                        && AssetCoin::from_view(v, &rt.params).is_some_and(|c| c.is_selectable())
                } else {
                    Coin::from(v).is_spendable()
                }
            });
        if !live {
            // The draft is already removed: it can never confirm, and its
            // reserved change index is released with it.
            return Err(CoreError::Other("draft is stale: inputs changed".into()));
        }
    }
    let keychain = rt.keychain.as_ref();
    let imported = rt.imported.as_ref();
    // Fable F11 (P4-B5-1): a draft may mix key sources — a WIF-only
    // wallet's draft spends imported keys with no keychain at all.
    if keychain.is_none() && imported.is_none() {
        return Err(CoreError::WalletLocked);
    }

    let prevouts: Vec<PrevOut> = stored
        .inputs
        .iter()
        .map(|i| PrevOut {
            value: i.value,
            script: i.prev_script.clone(),
        })
        .collect();
    // P4-B1-2: a future draft signs through `build_future` (type 7,
    // `CFutureTx` payload, nVersion 3) — the locked output is the FIRST
    // one: draft_send builds the payment first and the change last, so
    // `lockOutputIndex = 0` names the payment exactly. P4-B5-1: both
    // resolve each input's key source (derived leaf or imported key) via
    // the `_with` variants. P4-B3-2: an asset draft signs through
    // `build_asset_with` (the four sender-consensus rules, the asset
    // script's 3-byte type prefix, and the verified `validateAmount` rule
    // all run there; PLAN §6.8).
    let signed = match (&stored.future, &stored.asset) {
        (Some(fp), _) => {
            builder::build_future_with(&stored.inputs, &stored.outputs, 0, fp, keychain, imported)
        }
        (None, Some((id, meta))) => {
            let mut meta_map: BTreeMap<String, AssetMeta> = BTreeMap::new();
            meta_map.insert(id.clone(), meta.clone());
            builder::build_asset_with(
                &stored.inputs,
                &stored.outputs,
                &meta_map,
                keychain,
                imported,
            )
        }
        (None, None) => builder::build_with(&stored.inputs, &stored.outputs, keychain, imported),
    }
    .map_err(map_build)?;
    // Re-parse + re-verify guard (B3-1): a tx that does not round-trip or
    // whose signatures do not check fails here, before broadcast.
    builder::verify_signed(&signed.tx, &prevouts).map_err(map_build)?;
    // P6-V03 (finding 025): the last check — the signed transaction's real
    // size and miner fee — before anything is persisted or broadcast.
    let special_fee = stored
        .future
        .as_ref()
        .map_or(0, |fp| u64::from(fp.fee) * COIN);
    check_signed_tx(&signed.tx, &prevouts, special_fee)?;
    // P3-B4-11 item 3: persist a derived destination BEFORE the broadcast.
    // A crash after broadcast must not lose the destination, and neither
    // a rescan nor a restored wallet can record funds for an address with
    // no `addresses` row (`upsert_mined_utxos` only records known
    // addresses). An imported-key destination needs no row — the scanner
    // covers imported addresses without one.
    if let Some(dest) = &stored.dest {
        let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
        match dest {
            DraftTarget::Internal { index, address } => {
                persist_derived_target(
                    db,
                    crate::wallet_runtime::CHAIN_INTERNAL,
                    "internal",
                    *index,
                    address,
                )?;
                rt.gap.mark_used(true, *index);
            }
            DraftTarget::External { index, address } => {
                persist_derived_target(
                    db,
                    crate::wallet_runtime::CHAIN_EXTERNAL,
                    "external",
                    *index,
                    address,
                )?;
                rt.gap.mark_used(false, *index);
            }
            DraftTarget::ImportedAddress => {}
        }
    }
    Ok(signed.tx)
}

/// Persist a derived destination index (P3-B4-11 item 3): the `addresses`
/// row plus the per-chain counter, both before the broadcast.
fn persist_derived_target(
    db: &WalletDb,
    chain: i64,
    counter_name: &str,
    index: u32,
    address: &str,
) -> Result<(), CoreError> {
    db.conn()
        .execute(
            "INSERT OR IGNORE INTO addresses\n             (account, chain, derivation_index, address)\n             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![ACCOUNT as i64, chain, index as i64, address],
        )
        .map_err(|e| CoreError::Io(e.to_string()))?;
    db.settings_set(
        &format!("counter/{ACCOUNT}/{counter_name}"),
        &(index + 1).to_string(),
    )
    .map_err(core_err)?;
    Ok(())
}

/// Sweep every imported coin into a fresh address of the HD account
/// (Fable F11, PLAN §6.1): builds a DRAFT — never broadcasts; the caller
/// confirms it with [`crate::api::Core::confirm`]. `to_internal` targets
/// the internal (change) chain; otherwise a fresh external (receive)
/// address.
///
/// Offered, never automatic (PLAN §6.1). Every refusal happens BEFORE any
/// state is touched:
/// - locked (no keychain AND no imported account) → [`CoreError::WalletLocked`];
/// - a WIF-only wallet (keychain `None`) has no HD account to sweep into
///   — refused with a message explaining why;
/// - no imported keys / no imported coins in the ledger → nothing to do;
/// - the miner fee would leave a sub-dust output → refused.
///
/// The draft spends every SPENDABLE coin whose address is an imported
/// key's address (one payment output, no change), reserves its target
/// index per draft in memory (as change does — Fable F13), and persists
/// it at confirm (P3-B4-11 item 3).
///
/// P4F-4: (a) an imported key is addressed in its IMPORTED form — an
/// uncompressed WIF's coins live on its uncompressed (65-byte-key) address;
/// (b) exclusion flags are enforced here, not left to the node (finding
/// 029): `selectable_utxos` enforces only the tx-state and future-lock
/// rules, so an asset / immature / frozen coin on an imported address
/// would otherwise be built as a plain P2PKH input and the whole sweep
/// rejected AFTER `prepare_confirm` persisted the target index. Such coins
/// are left in place and named in the draft's warnings.
pub(crate) fn sweep_imported(rt: &mut CoreRuntime, to_internal: bool) -> Result<Draft, CoreError> {
    // Fable F13: release the target indexes held by expired drafts
    // before reserving a fresh one (an expired draft never signs, so its
    // index is free again) — same order as `draft_send`.
    purge_expired_drafts(rt);
    let keychain = rt.keychain.as_ref();
    if keychain.is_none() && rt.imported.is_none() {
        return Err(CoreError::WalletLocked);
    }
    let kc = match keychain {
        Some(kc) => kc,
        None => {
            // A WIF-only wallet: there is no HD account, so a sweep —
            // "move every imported coin into a fresh address of the HD
            // account" — has nowhere to go.
            return Err(CoreError::Other(
                "sweep refuses on a WIF-only wallet: there is no HD account to sweep into — \
                 imported coins have nowhere derived to go (PLAN §6.1). Restore a wallet \
                 with a mnemonic first"
                    .into(),
            ));
        }
    };
    let acc = rt.imported.as_ref().ok_or_else(|| {
        CoreError::Other("this wallet holds no imported keys — import one first".into())
    })?;
    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;

    // 1. Coins: the ledger's selectable utxos (read-only open on the same
    //    WAL file; the handle is dropped before any write path).
    let db_path = db.path();
    let ledger = Ledger::open(db_path, rt.params)
        .map_err(|e: LedgerError| CoreError::Other(format!("ledger open: {e}")))?;
    let views = ledger
        .selectable_utxos()
        .map_err(|e: LedgerError| CoreError::Other(format!("selectable_utxos: {e}")))?;
    drop(ledger);

    // 2. Which coins are imported: address → (the key's hash160, its
    //    compression form). P4F-4: the hash is over the key's IMPORTED
    //    serialization (33 or 65 bytes) — an uncompressed key's coins
    //    live on that form's address; the form also sizes the input in
    //    step 4 (a 65-byte key push is 180 B, not 148).
    let mut imported_pkh: HashMap<String, (Hash160, bool)> = HashMap::new();
    for k in acc.keys() {
        let addr = k
            .address(&rt.params)
            .map_err(|e| CoreError::Other(e.to_string()))?;
        imported_pkh.insert(
            addr,
            (Hash160::of(&k.public_key_bytes()), k.is_compressed()),
        );
    }
    let mut coins: Vec<(rl_wallet::ledger::UtxoView, u64, Hash160, bool)> = Vec::new();
    // Skipped (unspendable) imported coins, named for the draft's warnings
    // (finding 029).
    let mut skipped: Vec<String> = Vec::new();
    for v in &views {
        let Some(&(pkh, compressed)) = imported_pkh.get(&v.address) else {
            continue;
        };
        let coin = Coin::from(v);
        if !coin.is_spendable() {
            skipped.push(sweep_skip_note(coin.flags, &v.address));
            continue;
        }
        coins.push((v.clone(), v.amount_sat, pkh, compressed));
    }
    if coins.is_empty() {
        let detail = if skipped.is_empty() {
            "the ledger holds no spendable utxo on an imported address".to_string()
        } else {
            format!("no spendable imported utxo — {}", skipped.join("; "))
        };
        return Err(CoreError::Other(format!(
            "no imported coins to sweep ({detail})"
        )));
    }

    // 3. Fee rate (sat/vB): settings > NORMAL preset (no request here);
    //    the ceiling applies to a stored rate too (P6-F005).
    let rate = fee_rate_from_sats_per_vb(settings_fee(db)?)?;

    // 4. Size/fee/target: one payment output, no change. Inputs are sized
    //    per key form (P4F-4): a compressed key pushes a 33-byte pubkey
    //    (the 148 B estimate); an uncompressed one pushes 65 (+32 B → 180).
    let total: u64 = coins.iter().map(|(_, amount, _, _)| amount).sum();
    let input_bytes: usize = coins
        .iter()
        .map(|(_, _, _, compressed)| coinselect::input_size(*compressed))
        .sum();
    let size = coinselect::tx_size(coins.len(), input_bytes, 1, coinselect::OUTPUT_SIZE_P2PKH);
    // P6-V03 (finding 026): refused over the standard size limit — never a
    // partial sweep.
    if !coinselect::fits_standard(size) {
        return Err(CoreError::TxTooLarge { coins: coins.len() });
    }
    let fee = coinselect::fee_for_size(rate, size);
    if total < fee {
        return Err(CoreError::InsufficientFunds {
            required_sats: fee,
            available_sats: total,
        });
    }
    let target_value = total - fee;
    if target_value < coinselect::DUST_P2PKH {
        return Err(CoreError::Other(format!(
            "sweep would pay a sub-dust output: the {} sat miner fee leaves {} sats, below the {dust} sat threshold",
            fee,
            target_value,
            dust = coinselect::DUST_P2PKH
        )));
    }

    // 5. Target: the first unused derived index on the requested chain,
    //    reserving per draft in memory (Fable F13), as change does.
    let base = if to_internal {
        crate::wallet_runtime::next_internal_index(db)?
    } else {
        crate::wallet_runtime::next_external_index(db)?
    };
    let reserved: std::collections::BTreeSet<u32> = rt
        .drafts
        .values()
        .filter_map(|d| match &d.dest {
            Some(DraftTarget::Internal { index, .. }) if to_internal => Some(*index),
            Some(DraftTarget::External { index, .. }) if !to_internal => Some(*index),
            _ => None,
        })
        .collect();
    let mut target_index = base;
    while reserved.contains(&target_index) {
        target_index += 1;
    }
    let pk = kc
        .pubkey_at(ACCOUNT, to_internal, target_index)
        .map_err(|e| CoreError::Other(e.to_string()))?;
    let target_addr = Address::p2pkh(Hash160::of(&pk.serialize()));

    // 6. Inputs: every imported coin, in ledger order.
    let mut inputs: Vec<SpendInput> = Vec::with_capacity(coins.len());
    let mut input_views: Vec<crate::api::ScriptView> = Vec::with_capacity(coins.len());
    for (view, amount, pkh, _compressed) in &coins {
        let addr = Address::parse(&view.address, &rt.params)
            .map_err(|e| CoreError::Other(format!("utxo {}: {e}", view.address)))?;
        let script = p2pkh_script(&addr)?;
        inputs.push(SpendInput {
            outpoint: OutPoint {
                txid: view.txid,
                vout: view.vout,
            },
            value: *amount,
            prev_script: script.clone(),
            key_source: KeySource::Imported(*pkh),
        });
        input_views.push(crate::api::ScriptView {
            script,
            address: Some(addr),
            value_sats: Some(*amount),
            is_ours: true,
            asset: None,
        });
    }

    // 7. Store the draft and shape the frozen `Draft`.
    let id = DraftId(rt.next_draft_id);
    rt.next_draft_id += 1;
    rt.drafts.insert(
        id,
        StoredDraft {
            inputs,
            outputs: vec![TxOut {
                value: target_value,
                script: p2pkh_script(&target_addr)?,
            }],
            dest: if to_internal {
                Some(DraftTarget::Internal {
                    index: target_index,
                    address: target_addr.display(&rt.params),
                })
            } else {
                Some(DraftTarget::External {
                    index: target_index,
                    address: target_addr.display(&rt.params),
                })
            },
            created_at: now_unix_secs(),
            future: None,
            asset: None,
        },
    );

    Ok(Draft {
        id,
        inputs: input_views,
        outputs: vec![crate::api::ScriptView {
            script: p2pkh_script(&target_addr)?,
            address: Some(target_addr),
            value_sats: Some(target_value),
            is_ours: true, // the target is one of our own derived addresses
            asset: None,
        }],
        miner_fee_sats: fee,
        special_fee_sats: None,
        size_bytes: size as u32,
        warnings: {
            // Finding 029: name the imported coins the sweep deliberately
            // left in place (exclusion flags), alongside the move note.
            let mut warnings = skipped;
            warnings.push(format!(
                "sweep: moving {} imported coin(s) into a fresh {} address (offer-only, PLAN §6.1)",
                coins.len(),
                if to_internal { "internal" } else { "receive" }
            ));
            warnings
        },
        // The sweep's single output is the payment itself — no change.
        change_index: None,
        asset_change_index: None,
    })
}

/// P4F-4 (finding 029): a sweep-skipped imported coin, named for the
/// draft's warnings — which exclusion flag(s) it carries and the user's
/// way out. `selectable_utxos` already cleared matured future locks and
/// dropped unconfirmed ones, so `FLAG_FUTURE_LOCKED` here is defensive.
fn sweep_skip_note(flags: u32, addr: &str) -> String {
    let notes: Vec<(&str, &str)> = [
        (
            rl_wallet::ledger::FLAG_ASSET,
            "asset",
            "spend it with `asset send`",
        ),
        (
            rl_wallet::ledger::FLAG_IMMATURE,
            "immature",
            "it must mature before a sweep can take it",
        ),
        (
            rl_wallet::ledger::FLAG_FROZEN,
            "frozen",
            "unfreeze it to include it",
        ),
        (
            rl_wallet::ledger::FLAG_FUTURE_LOCKED,
            "future-locked",
            "its lock is still live",
        ),
    ]
    .into_iter()
    .filter_map(|(flag, name, hint)| (flags & flag != 0).then_some((name, hint)))
    .collect();
    let notes = if notes.is_empty() {
        vec![("unspendable", "it cannot be swept yet")]
    } else {
        notes
    };
    let names: Vec<&str> = notes.iter().map(|(n, _)| *n).collect();
    let hints: Vec<&str> = notes.iter().map(|(_, h)| *h).collect();
    format!(
        "sweep left one {} coin in place on {} — {}",
        names.join("+"),
        addr,
        hints.join("; ")
    )
}

/// The broadcaster `Core::confirm` hands the signed tx to (`None` when
/// nothing was wired via [`crate::core::set_broadcaster`]).
pub(crate) fn broadcaster_of(rt: &CoreRuntime) -> Option<Arc<dyn Broadcaster>> {
    rt.broadcaster.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Core, CoreConfig, CreateWallet, Draft, SecretString};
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
                password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
                passphrase: None,
            })
            .await
            .unwrap_or_else(|e| panic!("create_wallet: {e}"));
            core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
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
                    amount: SendAmount::Sats(500_000),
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

    /// Fable F13: draft expiry — unit-level (the TTL override makes drafts
    /// expire immediately; an integration test cannot wait ten minutes).
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    mod f13 {
        use super::*;
        use crate::api::Draft;
        use rl_primitives::hash::Hash160;
        use rl_store::VaultSecrets;
        use rl_store::vault::KdfParams;
        use std::sync::atomic::Ordering;

        /// One RTM in satoshi.
        const RTM: u64 = 100_000_000;

        /// Test-only KDF cost profile (the memory ceiling, one pass): the
        /// production profile (t = 3) would make every unlock in this test
        /// take several seconds. The production constants stay untouched.
        const TEST_KDF: KdfParams = KdfParams {
            m_kib: 262_144,
            t: 1,
            p: 1,
        };

        fn fresh_dir(tag: &str) -> PathBuf {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let d = std::env::temp_dir()
                .join(format!("rl-send-f13-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        fn ledger_path(data_dir: &std::path::Path) -> PathBuf {
            data_dir.join("regtest").join("wallets").join("w.sqlite")
        }

        /// A synthetic funding tx paying `addr` (P2PKH) — feeds the ledger
        /// without a node.
        fn funding_tx(addr: &Address, amount_sats: u64) -> RawTx {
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

        /// Record a funding tx in the ledger as mined at height 100.
        fn feed_mined_funding(data_dir: &std::path::Path, addr: &Address, amount_sats: u64) {
            let funding = funding_tx(addr, amount_sats);
            let path = ledger_path(data_dir);
            let mut ledger = Ledger::open(&path, Params::REGTEST)
                .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
            ledger
                .apply(&LedgerEvent::Mined {
                    tx: funding.clone(),
                    height: 100,
                    block_hash: Hash256::of(b"f13-block"),
                })
                .unwrap_or_else(|e| panic!("apply Mined: {e}"));
            ledger
                .apply(&LedgerEvent::Tip {
                    height: 100,
                    pow_verified_through: 100,
                    chainlocked_height: None,
                })
                .unwrap_or_else(|e| panic!("apply Tip: {e}"));
        }

        /// Start a Core, create the wallet, re-store its vault under the
        /// test-only KDF cost profile (so the unlocks below are fast) and
        /// unlock it. Returns the core + data dir.
        async fn start_unlocked(tag: &str) -> (Core, PathBuf) {
            let dir = fresh_dir(tag);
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
            let info = core
                .create_wallet(CreateWallet {
                    name: "w".into(),
                    password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
                    passphrase: None,
                })
                .await
                .unwrap_or_else(|e| panic!("create_wallet: {e}"));
            let words = info
                .words
                .clone()
                .unwrap_or_else(|| panic!("create_wallet returned no words"));
            {
                let db =
                    WalletDb::open(ledger_path(&dir)).unwrap_or_else(|e| panic!("open db: {e}"));
                db.store_vault_with_params(
                    b"Kp4!zW9#mQ2x",
                    &VaultSecrets::new(words.join(" "), "", Vec::new()),
                    &TEST_KDF,
                )
                .unwrap_or_else(|e| panic!("re-store vault: {e}"));
            }
            core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
                .await
                .unwrap_or_else(|e| panic!("unlock: {e}"));
            (core, dir)
        }

        fn foreign_addr() -> Address {
            Address::p2pkh(Hash160::of(&[0xAB_u8; 20]))
        }

        fn send_req(to: Address, amount_sats: u64) -> SendRequest {
            SendRequest {
                to,
                amount: SendAmount::Sats(amount_sats),
                label: None,
                fee_rate_sats_per_vb: None,
                future: None,
            }
        }

        /// The draft's change address (the last output when a change
        /// output was built) — equal addresses mean equal change indexes.
        fn change_addr(d: &Draft) -> Address {
            d.outputs
                .last()
                .and_then(|o| o.address.clone())
                .expect("draft has a change output")
        }

        /// A draft older than the TTL is refused with `UnknownDraft`, and
        /// the change index it reserved is released: the next draft takes
        /// it again (the same change address).
        #[tokio::test]
        async fn expired_draft_is_refused_and_releases_its_index() {
            let (core, dir) = start_unlocked("expired").await;
            let addr = core.receive_address(None).await;
            feed_mined_funding(&dir, &addr, 2 * RTM);

            // Immediate expiry: a draft is stale the moment it is looked up.
            DRAFT_TTL_OVERRIDE.store(0, Ordering::Relaxed);
            let to = foreign_addr();
            let d1 = core
                .draft_send(send_req(to.clone(), RTM))
                .await
                .unwrap_or_else(|e| panic!("draft_send: {e}"));
            // Confirm on the expired draft is `UnknownDraft` (the purge
            // runs before the lookup, after the password check).
            let e = core
                .confirm(d1.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
                .await
                .unwrap_err();
            assert!(
                matches!(e, CoreError::UnknownDraft),
                "an expired draft must be refused: {e:?}"
            );
            // The expired draft released its reserved index: the next
            // draft takes it again (the same change address, since the
            // counter was never persisted).
            let d2 = core
                .draft_send(send_req(to.clone(), RTM))
                .await
                .unwrap_or_else(|e| panic!("draft_send: {e}"));
            assert_eq!(
                change_addr(&d1),
                change_addr(&d2),
                "an expired draft must release its reserved change index"
            );
            // Restore the default TTL for any later test in this binary.
            DRAFT_TTL_OVERRIDE.store(-1, Ordering::Relaxed);
            core.shutdown().await;
        }

        /// P5-FX-008: the draft SAYS which output is the change. An RTM
        /// draft's `change_index` points at the change output itself (the
        /// GUI renders and totals from it — never from position); a Max
        /// draft spends everything into one output and carries no change.
        #[tokio::test]
        async fn change_index_points_at_the_change_output() {
            let (core, dir) = start_unlocked("chgidx").await;
            let addr = core.receive_address(None).await;
            feed_mined_funding(&dir, &addr, 2 * RTM);
            let to = foreign_addr();

            // A plain send funded by 2 RTM: payment first, change last —
            // `change_index` names that last output.
            let d = core
                .draft_send(send_req(to.clone(), RTM))
                .await
                .unwrap_or_else(|e| panic!("draft_send: {e}"));
            assert_eq!(d.outputs.len(), 2, "{d:?}");
            assert!(!d.outputs[0].is_ours, "payment goes to the foreign address");
            assert_eq!(d.change_index, Some(1), "{d:?}");
            assert!(
                d.change_index.is_some_and(|i| d.outputs[i].is_ours),
                "the indexed output is the change (ours)"
            );
            assert_eq!(d.asset_change_index, None, "{d:?}");

            // Max: one output, no change at all.
            let dm = core
                .draft_send(SendRequest {
                    to: to.clone(),
                    amount: SendAmount::Max,
                    label: None,
                    fee_rate_sats_per_vb: None,
                    future: None,
                })
                .await
                .unwrap_or_else(|e| panic!("draft_send max: {e}"));
            assert_eq!(dm.outputs.len(), 1, "{dm:?}");
            assert_eq!(dm.change_index, None, "{dm:?}");
            assert_eq!(dm.asset_change_index, None, "{dm:?}");
            core.shutdown().await;
        }

        /// P6-V03: a broadcaster that only counts — "nothing was sent"
        /// is `0` after a refused confirm.
        #[derive(Default)]
        struct CountingBroadcaster(std::sync::Mutex<usize>);

        impl crate::broadcast::Broadcaster for CountingBroadcaster {
            fn broadcast<'a>(
                &'a self,
                tx: &'a RawTx,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<rl_primitives::tx::Txid, CoreError>>
                        + Send
                        + 'a,
                >,
            > {
                *self.0.lock().unwrap() += 1;
                let id = tx.txid();
                Box::pin(async move { Ok(id) })
            }
        }

        /// What `prepare_confirm` may persist before a broadcast: the
        /// internal-chain address rows and the internal counter.
        fn persisted_internal(dir: &std::path::Path) -> (i64, Option<String>) {
            let db = WalletDb::open(ledger_path(dir)).unwrap();
            let rows: i64 = db
                .conn()
                .query_row("SELECT COUNT(*) FROM addresses WHERE chain = 1", [], |r| {
                    r.get(0)
                })
                .unwrap();
            (rows, db.settings_get("counter/0/internal").unwrap())
        }

        /// P6-V03 (finding 025): the last check in `prepare_confirm` — a
        /// draft doctored to underpay (fee 0) or to overpay far past the
        /// 1,000 sat/vB ceiling is refused after signing, nothing is
        /// broadcast and nothing is persisted.
        #[tokio::test]
        async fn doctored_draft_fails_the_signed_fee_check() {
            let (core, dir) = start_unlocked("feecheck").await;
            let addr = core.receive_address(None).await;
            feed_mined_funding(&dir, &addr, 2 * RTM);
            let cap = std::sync::Arc::new(CountingBroadcaster::default());
            crate::core::set_broadcaster(cap.clone()).unwrap();
            let before = persisted_internal(&dir);
            for doctor in ["underpay", "overpay"] {
                let mut req = send_req(foreign_addr(), RTM);
                req.fee_rate_sats_per_vb = Some(1);
                let d = core.draft_send(req).await.unwrap();
                assert_eq!(d.outputs.len(), 2, "{d:?}");
                let fee = d.miner_fee_sats;
                crate::core::with_runtime(|rt| {
                    let s = rt.drafts.get_mut(&d.id).unwrap();
                    match doctor {
                        // The whole fee moved into the change output.
                        "underpay" => s.outputs[1].value += fee,
                        // Nearly the whole change burned as fee.
                        _ => s.outputs[1].value = 1_000,
                    }
                    Ok(())
                })
                .unwrap();
                let e = core
                    .confirm(d.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(e, CoreError::Other(ref m) if m.contains("fee check")),
                    "{doctor}: {e:?}"
                );
                assert_eq!(*cap.0.lock().unwrap(), 0, "{doctor}: nothing broadcast");
                assert_eq!(
                    persisted_internal(&dir),
                    before,
                    "{doctor}: nothing persisted"
                );
            }
            core.shutdown().await;
        }

        /// P6-V03 (finding 030 item 1): a coin that turns immature or
        /// frozen during the draft's life makes the draft stale at
        /// confirm — nothing signed, nothing broadcast, nothing persisted.
        #[tokio::test]
        async fn coin_flagged_after_the_draft_makes_it_stale() {
            for (tag, flag) in [
                ("immature", rl_wallet::ledger::FLAG_IMMATURE),
                ("frozen", rl_wallet::ledger::FLAG_FROZEN),
            ] {
                let (core, dir) = start_unlocked(tag).await;
                let addr = core.receive_address(None).await;
                feed_mined_funding(&dir, &addr, 2 * RTM);
                let d = core
                    .draft_send(send_req(foreign_addr(), RTM))
                    .await
                    .unwrap();
                let before = persisted_internal(&dir);
                {
                    let db = WalletDb::open(ledger_path(&dir)).unwrap();
                    db.conn()
                        .execute(
                            "UPDATE utxos SET flags = flags | ?1",
                            rusqlite::params![flag as i64],
                        )
                        .unwrap();
                }
                let cap = std::sync::Arc::new(CountingBroadcaster::default());
                crate::core::set_broadcaster(cap.clone()).unwrap();
                let e = core
                    .confirm(d.id, SecretString::new("Kp4!zW9#mQ2x".to_string()))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(e, CoreError::Other(ref m) if m.contains("draft is stale")),
                    "{tag}: {e:?}"
                );
                assert_eq!(*cap.0.lock().unwrap(), 0, "{tag}: nothing broadcast");
                assert_eq!(persisted_internal(&dir), before, "{tag}: nothing persisted");
                core.shutdown().await;
            }
        }
    }

    /// P4-B3-2: `draft_asset_send` — the verified-metadata gate (PLAN
    /// §6.8), Core's `validateAmount` rule, exact-id unique selection and
    /// the RTM-only fee coin (asset outputs carry 0 RTM).
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    mod b32 {
        use super::*;
        use crate::api::AssetSendRequest;
        use crate::asset_meta::{CachedMeta, MetaSource, cache_upsert};
        use rl_primitives::script::Script;
        use rl_primitives::tx::AssetTransfer;
        use rl_store::VaultSecrets;
        use rl_store::vault::KdfParams;
        use rl_wallet::coinselect::ASSET_COIN;
        use rl_wallet::ledger::{FLAG_ASSET, TxStatus};
        use std::collections::BTreeSet;
        use std::path::Path;

        /// One RTM in satoshi (same profile as f13's unlocks).
        const RTM: u64 = 100_000_000;

        const TEST_KDF: KdfParams = KdfParams {
            m_kib: 262_144,
            t: 1,
            p: 1,
        };

        /// 64-hex asset ids (display hex of creating NewAsset txids).
        const FUNGIBLE_ID: &str =
            "111111111111111111111111111111111111111111111111111111111111f00d";
        const UNIQUE_ID: &str = "222222222222222222222222222222222222222222222222222222222222e202";

        fn fresh_dir(tag: &str) -> PathBuf {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let d = std::env::temp_dir()
                .join(format!("rl-send-b32-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        fn ledger_path(data_dir: &std::path::Path) -> PathBuf {
            data_dir.join("regtest").join("wallets").join("w.sqlite")
        }

        /// Start a Core, create the wallet under the test-only KDF cost
        /// profile (fast unlocks) and unlock it.
        async fn start_unlocked(tag: &str) -> (Core, PathBuf) {
            let dir = fresh_dir(tag);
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
            let info = core
                .create_wallet(CreateWallet {
                    name: "w".into(),
                    password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
                    passphrase: None,
                })
                .await
                .unwrap_or_else(|e| panic!("create_wallet: {e}"));
            let words = info
                .words
                .clone()
                .unwrap_or_else(|| panic!("create_wallet returned no words"));
            {
                let db =
                    WalletDb::open(ledger_path(&dir)).unwrap_or_else(|e| panic!("open db: {e}"));
                db.store_vault_with_params(
                    b"Kp4!zW9#mQ2x",
                    &VaultSecrets::new(words.join(" "), "", Vec::new()),
                    &TEST_KDF,
                )
                .unwrap_or_else(|e| panic!("re-store vault: {e}"));
            }
            core.unlock(SecretString::new("Kp4!zW9#mQ2x".to_string()))
                .await
                .unwrap_or_else(|e| panic!("unlock: {e}"));
            (core, dir)
        }

        fn foreign_addr() -> Address {
            Address::p2pkh(Hash160::of(&[0xAB_u8; 20]))
        }

        /// Insert one asset-meta cache row (the resolver's rung-1 store).
        fn cache_row(dir: &Path, asset_id: &str, source: MetaSource) {
            let db = WalletDb::open(ledger_path(dir)).unwrap_or_else(|e| panic!("open db: {e}"));
            cache_upsert(
                db.conn(),
                &CachedMeta {
                    asset_id: asset_id.into(),
                    name: "test".into(),
                    decimals: Some(4),
                    unique: asset_id == UNIQUE_ID,
                    reference_hash: None,
                    source,
                },
            )
            .unwrap_or_else(|e| panic!("cache_upsert: {e}"));
        }

        /// A synthetic mined tx paying `addr` the asset transfers plus an
        /// RTM output (the fee coin) — feeds the ledger without a node.
        fn feed_mined_tx(
            data_dir: &Path,
            addr: &Address,
            transfers: &[&AssetTransfer],
            rtm_sats: u64,
        ) {
            let h160 = match addr {
                Address::P2pkh(h) => *h,
                other => panic!("P2PKH-only test: {other:?}"),
            };
            let asset_outputs: Vec<TxOut> = transfers
                .iter()
                .map(|t| {
                    let script = Script::p2pkh_asset_transfer(h160, t)
                        .unwrap_or_else(|e| panic!("asset script: {e}"))
                        .as_bytes()
                        .to_vec();
                    TxOut { value: 0, script }
                })
                .collect();
            let mut script = vec![0x76u8, 0xa9, 0x14];
            script.extend_from_slice(h160.as_bytes());
            script.push(0x88);
            script.push(0xac);
            let tx = RawTx {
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
                outputs: [
                    asset_outputs,
                    vec![TxOut {
                        value: rtm_sats,
                        script,
                    }],
                ]
                .concat(),
                nlocktime: 0,
                extra_payload: vec![],
            };
            let path = ledger_path(data_dir);
            let mut ledger = Ledger::open(&path, Params::REGTEST)
                .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
            ledger
                .apply(&LedgerEvent::Mined {
                    tx,
                    height: 100,
                    block_hash: Hash256::of(b"b32-block"),
                })
                .unwrap_or_else(|e| panic!("apply Mined: {e}"));
            ledger
                .apply(&LedgerEvent::Tip {
                    height: 100,
                    pow_verified_through: 100,
                    chainlocked_height: None,
                })
                .unwrap_or_else(|e| panic!("apply Tip: {e}"));
        }

        fn req(to: Address, asset_id: &str, amount: i64, unique_ids: Vec<u64>) -> AssetSendRequest {
            AssetSendRequest {
                to,
                asset_id: asset_id.into(),
                amount,
                unique_ids,
                fee_rate_sats_per_vb: None,
            }
        }

        // — pure selection logic (no core) —

        fn coin(
            tag: u8,
            asset_id: &str,
            is_unique: bool,
            unique_id: Option<u64>,
            amount: i64,
        ) -> AssetCoin {
            AssetCoin {
                outpoint: OutPoint {
                    txid: Hash256::of(&[tag; 32]),
                    vout: 0,
                },
                prev_script: vec![],
                asset_id: asset_id.into(),
                is_unique,
                unique_id,
                amount,
                status: TxStatus::Confirmed,
                flags: FLAG_ASSET,
            }
        }

        #[test]
        fn unique_by_ids_refuses_splitting_a_coin_range() {
            // The wallet holds [0,100) in ONE coin; sending only id 99
            // would split the range → refused (raptor-lite spends unique
            // coins whole).
            let coins = vec![coin(1, UNIQUE_ID, true, Some(0), 100 * ASSET_COIN)];
            let ids: BTreeSet<u64> = [99].iter().copied().collect();
            let e = select_unique_by_ids(&coins, UNIQUE_ID, &ids).unwrap_err();
            assert!(e.to_string().contains("never split"), "{e}");
        }

        #[test]
        fn unique_by_ids_takes_exactly_the_covering_coin() {
            let coins = vec![
                coin(1, UNIQUE_ID, true, Some(0), 99 * ASSET_COIN), // [0,99)
                coin(2, UNIQUE_ID, true, Some(99), ASSET_COIN),     // [99,100)
            ];
            let ids: BTreeSet<u64> = [99].iter().copied().collect();
            let sel = select_unique_by_ids(&coins, UNIQUE_ID, &ids)
                .unwrap_or_else(|e| panic!("select: {e}"));
            assert_eq!(sel.coins.len(), 1, "{sel:?}");
            assert_eq!(sel.coins[0].unique_id, Some(99), "{sel:?}");
            assert_eq!(sel.change_amount, 0);
            assert!(sel.change_index.is_none());
        }

        #[test]
        fn unique_by_ids_refuses_ids_the_wallet_does_not_hold() {
            let coins = vec![coin(1, UNIQUE_ID, true, Some(0), 2 * ASSET_COIN)]; // [0,2)
            let ids: BTreeSet<u64> = [5].iter().copied().collect();
            let e = select_unique_by_ids(&coins, UNIQUE_ID, &ids).unwrap_err();
            assert!(e.to_string().contains("no coin holdings cover"), "{e}");
        }

        // — through the api (verified gate + build) —

        #[tokio::test]
        async fn unknown_and_unverified_assets_are_refused() {
            let (core, dir) = start_unlocked("gate").await;
            // No row at all: refused before any state.
            let e = core
                .draft_asset_send(req(foreign_addr(), FUNGIBLE_ID, 10_000, vec![]))
                .await
                .unwrap_err();
            assert!(e.to_string().contains("unknown asset"), "{e}");
            // An explorer row: decimals known but NOT verified → refused
            // (PLAN §6.8: sending stays disabled).
            cache_row(&dir, FUNGIBLE_ID, MetaSource::Unverified);
            let e = core
                .draft_asset_send(req(foreign_addr(), FUNGIBLE_ID, 10_000, vec![]))
                .await
                .unwrap_err();
            assert!(e.to_string().contains("not verified"), "{e}");
            core.shutdown().await;
        }

        #[tokio::test]
        async fn toomany_decimals_is_refused_locally() {
            let (core, dir) = start_unlocked("decimals").await;
            cache_row(&dir, FUNGIBLE_ID, MetaSource::Verified);
            // 12_345 base units at 4 decimals: not a multiple of 10_000.
            let e = core
                .draft_asset_send(req(foreign_addr(), FUNGIBLE_ID, 12_345, vec![]))
                .await
                .unwrap_err();
            assert!(e.to_string().contains("too many decimal places"), "{e}");
            core.shutdown().await;
        }

        /// P6-V03 (finding 030 item 2): a verified cache row with decimals
        /// above 8 (a corrupt row; consensus caps them at 8) is a typed
        /// error — the old `10i64.pow(8 - decimals)` panicked (AGENTS
        /// rule 5: no panic on data from disk).
        #[tokio::test]
        async fn corrupt_decimals_is_a_typed_error() {
            let (core, dir) = start_unlocked("baddecimals").await;
            for decimals in [9u8, 255] {
                {
                    let db = WalletDb::open(ledger_path(&dir))
                        .unwrap_or_else(|e| panic!("open db: {e}"));
                    // The table's CHECK (0..=8) stops a normal write; a
                    // corrupt file is simulated by switching it off.
                    db.conn()
                        .execute_batch("PRAGMA ignore_check_constraints = ON;")
                        .unwrap_or_else(|e| panic!("pragma: {e}"));
                    cache_upsert(
                        db.conn(),
                        &CachedMeta {
                            asset_id: FUNGIBLE_ID.into(),
                            name: "test".into(),
                            decimals: Some(decimals),
                            unique: false,
                            reference_hash: None,
                            source: MetaSource::Verified,
                        },
                    )
                    .unwrap_or_else(|e| panic!("cache_upsert: {e}"));
                }
                let e = core
                    .draft_asset_send(req(foreign_addr(), FUNGIBLE_ID, 100_000_000, vec![]))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(e, CoreError::Other(ref m) if m.contains("corrupt asset metadata")),
                    "decimals {decimals}: {e:?}"
                );
            }
            core.shutdown().await;
        }

        #[tokio::test]
        async fn verified_fungible_send_builds_the_asset_draft() {
            let (core, dir) = start_unlocked("fungible").await;
            let addr = core.receive_address(None).await;
            // 25.5 units (4 decimals) + a 10 RTM fee coin, one mined tx.
            let t = AssetTransfer {
                asset_id: FUNGIBLE_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 2_550_000_000,
            };
            feed_mined_tx(&dir, &addr, &[&t], 10 * RTM);
            cache_row(&dir, FUNGIBLE_ID, MetaSource::Verified);
            let d = core
                .draft_asset_send(req(foreign_addr(), FUNGIBLE_ID, 550_000_000, vec![]))
                .await
                .unwrap_or_else(|e| panic!("draft_asset_send: {e}"));
            // Two inputs: the asset coin (0 RTM) + one RTM fee coin.
            assert_eq!(d.inputs.len(), 2, "{d:?}");
            assert!(
                d.inputs[0].asset.is_some(),
                "the asset input carries its transfer"
            );
            assert!(
                d.inputs[1].asset.is_none(),
                "the RTM fee input has no asset data"
            );
            // Three outputs: 5.5 payment (foreign), 20.0 asset change
            // (ours), the RTM change (ours, plain).
            assert_eq!(d.outputs.len(), 3, "{d:?}");
            assert!(!d.outputs[0].is_ours, "payment goes to the foreign address");
            let pay = d.outputs[0]
                .asset
                .clone()
                .unwrap_or_else(|| panic!("the payment output must carry the transfer"));
            assert!(!pay.is_unique && pay.unique_id.is_none(), "{pay:?}");
            assert_eq!(pay.amount, 550_000_000, "{pay:?}");
            let chg = d.outputs[1]
                .asset
                .clone()
                .unwrap_or_else(|| panic!("the asset change output must carry the transfer"));
            assert_eq!(chg.amount, 2_000_000_000, "{chg:?}");
            assert!(d.outputs[1].is_ours, "asset change is ours");
            assert!(d.outputs[2].asset.is_none(), "the RTM change is plain");
            // P5-FX-008: the draft names BOTH change outputs — the asset
            // change at 1 and the RTM change at 2 (the GUI renders and
            // totals from these, never from position).
            assert_eq!(d.change_index, Some(2), "{d:?}");
            assert_eq!(d.asset_change_index, Some(1), "{d:?}");
            // The fee is RTM-funded and clears the min relay (1 sat/vB).
            let fee = d.miner_fee_sats;
            assert!(
                fee >= d.size_bytes as u64,
                "fee below min relay: {fee} sat / {} bytes",
                d.size_bytes
            );
            assert!(fee < 10 * RTM / 2, "the fee ate half the RTM coin: {fee}");
            core.shutdown().await;
        }

        /// P4F-3 (006) fixtures: a mined tx with the asset transfer plus
        /// TWO RTM outputs — the underflow repro needs the smallest
        /// covering coin to sit BETWEEN the two shape fees while a larger
        /// coin also exists (so pass A's `find` prefers the small one).
        fn feed_mined_tx_two_rtm(
            data_dir: &Path,
            addr: &Address,
            t: &AssetTransfer,
            rtm_a: u64,
            rtm_b: u64,
        ) {
            let h160 = match addr {
                Address::P2pkh(h) => *h,
                other => panic!("P2PKH-only test: {other:?}"),
            };
            let asset_script = Script::p2pkh_asset_transfer(h160, t)
                .unwrap_or_else(|e| panic!("asset script: {e}"))
                .as_bytes()
                .to_vec();
            let mut rtm_script = vec![0x76u8, 0xa9, 0x14];
            rtm_script.extend_from_slice(h160.as_bytes());
            rtm_script.push(0x88);
            rtm_script.push(0xac);
            let tx = RawTx {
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
                outputs: vec![
                    TxOut {
                        value: 0,
                        script: asset_script,
                    },
                    TxOut {
                        value: rtm_a,
                        script: rtm_script.clone(),
                    },
                    TxOut {
                        value: rtm_b,
                        script: rtm_script,
                    },
                ],
                nlocktime: 0,
                extra_payload: vec![],
            };
            let path = ledger_path(data_dir);
            let mut ledger = Ledger::open(&path, Params::REGTEST)
                .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
            ledger
                .apply(&LedgerEvent::Mined {
                    tx,
                    height: 100,
                    block_hash: Hash256::of(b"b32-block"),
                })
                .unwrap_or_else(|e| panic!("apply Mined: {e}"));
            ledger
                .apply(&LedgerEvent::Tip {
                    height: 100,
                    pow_verified_through: 100,
                    chainlocked_height: None,
                })
                .unwrap_or_else(|e| panic!("apply Tip: {e}"));
        }

        /// P4F-3 (006) invariants over any `draft_asset_send` result: RTM
        /// conservation (Σ inputs = Σ outputs + miner fee) and no output
        /// beyond MAX_MONEY — the underflow that once leaked an ≈1.8e19-sat
        /// RTM change fails both.
        fn rtm_invariants_hold(d: &Draft) {
            let rtm_in: u64 = d
                .inputs
                .iter()
                .filter(|i| i.asset.is_none())
                .map(|i| i.value_sats.unwrap_or(0))
                .sum();
            let rtm_out: u64 = d
                .outputs
                .iter()
                .filter(|o| o.asset.is_none())
                .map(|o| o.value_sats.unwrap_or(0))
                .sum();
            assert_eq!(
                rtm_in,
                rtm_out.saturating_add(d.miner_fee_sats),
                "RTM inputs {rtm_in} != outputs {rtm_out} + miner fee {}",
                d.miner_fee_sats
            );
            for o in &d.outputs {
                assert!(
                    o.value_sats.unwrap_or(0) < 21_000_000 * 100_000_000,
                    "output beyond MAX_MONEY: {o:?}"
                );
            }
        }

        #[tokio::test]
        async fn fee_coin_between_the_shape_fees_pays_the_no_change_shape() {
            // P4F-3 (006): pass A's smallest covering coin (550 sat) sits
            // BETWEEN the no-change fee (536 at 1 sat/vB) and the
            // with-change fee (570) — the old code subtracted the
            // with-change fee: a debug panic (subtraction overflow) and a
            // ≈1.8e19-sat phantom RTM change in release. The coin pays the
            // no-change shape; the 14-sat surplus is absorbed (warned).
            let (core, dir) = start_unlocked("underflow").await;
            let addr = core.receive_address(None).await;
            let t = AssetTransfer {
                asset_id: FUNGIBLE_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 2_550_000_000,
            };
            feed_mined_tx_two_rtm(&dir, &addr, &t, 550, 50_000);
            cache_row(&dir, FUNGIBLE_ID, MetaSource::Verified);
            let mut req = req(foreign_addr(), FUNGIBLE_ID, 550_000_000, vec![]);
            req.fee_rate_sats_per_vb = Some(1); // min relay: 1,000 sat/kB
            let d = core
                .draft_asset_send(req)
                .await
                .unwrap_or_else(|e| panic!("draft_asset_send: {e}"));
            // Pass A takes the 550 coin (smallest ≥ 536), not the 50_000
            // one: two inputs, and NO RTM change output (550 < 570 + dust).
            assert_eq!(d.inputs.len(), 2, "{d:?}");
            assert_eq!(d.outputs.len(), 2, "{d:?}");
            assert!(
                !d.outputs.iter().any(|o| o.asset.is_none()),
                "no RTM change output between the shape fees: {d:?}"
            );
            assert_eq!(d.miner_fee_sats, 550, "{d:?}");
            assert_eq!(
                d.size_bytes, 536,
                "the no-change shape's fee size (not the with-change 570)"
            );
            assert!(
                d.warnings.iter().any(|w| w.contains("absorbed")),
                "the 14-sat surplus warns: {d:?}"
            );
            rtm_invariants_hold(&d);
            core.shutdown().await;
        }

        #[tokio::test]
        async fn asset_change_output_is_sized_from_its_real_script() {
            // P4F-3 (007): the asset change output's script is 106 bytes
            // for the 64-hex fungible id, not the old 72-byte guess — at 1
            // sat/vB the 34-byte shortfall priced the fee below min relay
            // (the node would reject it after the change index persisted).
            // Size and fee now reflect the REAL script length.
            let (core, dir) = start_unlocked("chgsize").await;
            let addr = core.receive_address(None).await;
            let t = AssetTransfer {
                asset_id: FUNGIBLE_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 2_550_000_000,
            };
            feed_mined_tx(&dir, &addr, &[&t], 50_000);
            cache_row(&dir, FUNGIBLE_ID, MetaSource::Verified);
            let mut req = req(foreign_addr(), FUNGIBLE_ID, 550_000_000, vec![]);
            req.fee_rate_sats_per_vb = Some(1);
            let d = core
                .draft_asset_send(req)
                .await
                .unwrap_or_else(|e| panic!("draft_asset_send: {e}"));
            // 4 + 1 + 2·148 + 1 + (9+106) + (9+106) + (9+25) + 4 = 570 —
            // the old constant sized it 536.
            assert_eq!(
                d.size_bytes, 570,
                "two 106-B asset scripts + the 25-B RTM change: {d:?}"
            );
            // The 50_000 coin covers with-change fee + dust: RTM change
            // 49_430, miner fee exactly the sized fee — clears min relay
            // at 1 sat/vB.
            assert_eq!(d.outputs.len(), 3, "{d:?}");
            assert_eq!(d.miner_fee_sats, 570, "{d:?}");
            assert!(d.miner_fee_sats >= d.size_bytes as u64, "{d:?}");
            rtm_invariants_hold(&d);
            core.shutdown().await;
        }

        #[tokio::test]
        async fn unique_named_ids_spend_whole_coins_only() {
            let (core, dir) = start_unlocked("unique").await;
            let addr = core.receive_address(None).await;
            // The wallet holds [0,99) and [99,100) + RTM fee coins.
            let a = AssetTransfer {
                asset_id: UNIQUE_ID.into(),
                is_unique: true,
                unique_id: Some(0),
                amount: 99 * ASSET_COIN,
            };
            let b = AssetTransfer {
                asset_id: UNIQUE_ID.into(),
                is_unique: true,
                unique_id: Some(99),
                amount: ASSET_COIN,
            };
            feed_mined_tx(&dir, &addr, &[&a, &b], 2 * RTM);
            cache_row(&dir, UNIQUE_ID, MetaSource::Verified);
            // Amount out of step with the named ids: refused locally.
            let e = core
                .draft_asset_send(req(foreign_addr(), UNIQUE_ID, 2 * ASSET_COIN, vec![99]))
                .await
                .unwrap_err();
            assert!(e.to_string().contains("keep them in step"), "{e}");
            // Id 99: exactly the [99,100) coin — one contiguous run, no
            // asset change, the [0,99) coin untouched.
            let d = core
                .draft_asset_send(req(foreign_addr(), UNIQUE_ID, ASSET_COIN, vec![99]))
                .await
                .unwrap_or_else(|e| panic!("draft_asset_send: {e}"));
            assert_eq!(d.outputs.len(), 2, "{d:?}");
            let pay = d.outputs[0]
                .asset
                .clone()
                .unwrap_or_else(|| panic!("the payment output must carry the transfer"));
            assert!(
                pay.is_unique && pay.unique_id == Some(99) && pay.amount == ASSET_COIN,
                "{pay:?}"
            );
            // Id 50: the covering coin is [0,99), which also holds ids
            // that were not named → the whole-coin rule refuses.
            let e = core
                .draft_asset_send(req(foreign_addr(), UNIQUE_ID, ASSET_COIN, vec![50]))
                .await
                .unwrap_err();
            assert!(e.to_string().contains("never split"), "{e}");
            core.shutdown().await;
        }
    }
}
