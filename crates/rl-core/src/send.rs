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

use std::collections::HashMap;
use std::sync::Arc;

use rl_primitives::hash::Hash160;
use rl_primitives::tx::{OutPoint, RawTx, TxOut};
use rl_store::WalletDb;
use rl_wallet::builder::{self, BuildError, KeySource, PrevOut, SpendInput};
use rl_wallet::coinselect::{self, Coin, FeeRate};
use rl_wallet::keys::Keychain;
use rl_wallet::ledger::{Ledger, LedgerError};
use rusqlite::{Connection, params};

use crate::Address;
use crate::api::{CoreError, Draft, DraftId, SendRequest};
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
    // fee on the full tx incl. the 84-byte payload (P4-B1-1).
    let sel = match special_fee_sats {
        Some(sf) => coinselect::select_future(
            &coins,
            req.amount_sats.saturating_add(sf),
            rate,
            Some(change_index),
            FUTURE_PAYLOAD_LEN,
        ),
        None => coinselect::select(&coins, req.amount_sats, rate, Some(change_index)),
    }
    .map_err(map_select)?;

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
                Address::p2pkh(Hash160::of(&first.public_key().serialize()))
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
        },
    );

    // The MINER fee: `inputs − target − change`, where the future's
    // target includes the special fee (it is burned, not an output —
    // `checkSpecialTxFee` subtracts it from `inputs − outputs` before the
    // min-relay check).
    let fee_target = match special_fee_sats {
        Some(sf) => req.amount_sats.saturating_add(sf),
        None => req.amount_sats,
    };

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
    })
}

/// The network's futures special fee in whole RTM — spork 22's
/// `futures_fee_rtm`, decoded from the SPV chain store's `sporks` table
/// (`<data_dir>/<chain>/chain.sqlite`, written by the sporks phase, PLAN
/// §5.2 step 5). Read-only open: a missing store (no sync yet) or a
/// missing row is `None` (the caller refuses the future send) — never a
/// created file or a side effect (AGENTS rule 5).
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
    Some(rl_spv::sporks::decode_special_tx_fee(value).futures_fee_rtm)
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
        for internal in [false, true] {
            let chain: i64 = if internal { 1 } else { 0 };
            let m = max_idx(chain)?;
            // Empty chain (m == -1): scan 0..SCAN_GAP; else 0..=stored max + gap.
            let top = (if m < 0 { 0 } else { m + 1 }) as u64 + SCAN_GAP as u64;
            for idx in 0..top {
                let addr = kc
                    .address(ACCOUNT, internal, idx as u32, &rt.params)
                    .map_err(|e| CoreError::Other(e.to_string()))?;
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
            let pkh = Hash160::of(&key.public_key().serialize());
            map.entry(addr).or_insert(KeySource::Imported(pkh));
        }
    }
    Ok(map)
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
        let live = selectable
            .iter()
            .any(|v| v.txid == input.outpoint.txid && v.vout == input.outpoint.vout);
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
    // resolve each input's key source (derived leaf or imported key).
    let signed = match stored.future {
        Some(fp) => {
            builder::build_future_with(&stored.inputs, &stored.outputs, 0, &fp, keychain, imported)
        }
        None => builder::build_with(&stored.inputs, &stored.outputs, keychain, imported),
    }
    .map_err(map_build)?;
    // Re-parse + re-verify guard (B3-1): a tx that does not round-trip or
    // whose signatures do not check fails here, before broadcast.
    builder::verify_signed(&signed.tx, &prevouts).map_err(map_build)?;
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
/// The draft spends ALL selectable coins whose address is an imported
/// key's address (one payment output, no change), reserves its target
/// index per draft in memory (as change does — Fable F13), and persists
/// it at confirm (P3-B4-11 item 3).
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

    // 2. Which coins are imported: address → the key's hash160.
    let mut imported_pkh: HashMap<String, Hash160> = HashMap::new();
    for k in acc.keys() {
        let addr = k
            .address(&rt.params)
            .map_err(|e| CoreError::Other(e.to_string()))?;
        imported_pkh.insert(addr, Hash160::of(&k.public_key().serialize()));
    }
    let mut coins: Vec<(rl_wallet::ledger::UtxoView, u64, Hash160)> = Vec::new();
    for v in &views {
        let Some(pkh) = imported_pkh.get(&v.address).copied() else {
            continue;
        };
        coins.push((v.clone(), v.amount_sat, pkh));
    }
    if coins.is_empty() {
        return Err(CoreError::Other(
            "no imported coins to sweep (the ledger holds no spendable utxo on an imported address)"
                .into(),
        ));
    }

    // 3. Fee rate (sat/vB): settings > NORMAL preset (no request here).
    let rate = match settings_fee(db)? {
        Some(0) => {
            return Err(CoreError::Other(
                "fee rate 0 sat/vB is below the min relay (1 sat/vB = 1,000 sat/kB)".into(),
            ));
        }
        Some(v) => FeeRate::custom((v as u64).saturating_mul(1_000))
            .map_err(|e| CoreError::Other(e.to_string()))?,
        None => FeeRate::NORMAL,
    };

    // 4. Size/fee/target: one payment output, no change.
    let total: u64 = coins.iter().map(|(_, amount, _)| amount).sum();
    let size = coinselect::p2pkh_tx_size(coins.len(), 1);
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
    for (view, amount, pkh) in &coins {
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
        warnings: vec![format!(
            "sweep: moving {} imported coin(s) into a fresh {} address (offer-only, PLAN §6.1)",
            coins.len(),
            if to_internal { "internal" } else { "receive" }
        )],
    })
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
                    password: SecretString::new("pw".to_string()),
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
                    b"pw",
                    &VaultSecrets::new(words.join(" "), "", Vec::new()),
                    &TEST_KDF,
                )
                .unwrap_or_else(|e| panic!("re-store vault: {e}"));
            }
            core.unlock(SecretString::new("pw".to_string()))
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
                amount_sats,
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
                .confirm(d1.id, SecretString::new("pw".to_string()))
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
    }
}
