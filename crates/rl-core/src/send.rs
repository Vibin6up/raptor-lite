//! Draft → confirm (PLAN §6.6; api.rs rows 553/558/567) — P3-B3-2.
//!
//! [`draft_send`] runs B2 coin selection over the ledger's spendable coins
//! and shapes the draft per the frozen `Draft` contract: fee from the
//! request or the wallet settings (both sat/vB; default
//! [`rl_wallet::coinselect::FeeRate::MINIMUM`]), P2PKH payment (+ change),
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
//!
//! P6-V08b (finding 068 item 4): the four draft paths share ONE set of
//! building blocks — `DraftContext` (the ledger read and the sized coins),
//! `reserve_index`, `match_inputs`, `exact_size` / `exact_output` and
//! `store_draft` — in the "shared builder" section below. Input
//! consolidation (finding 039) builds on the same blocks.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use rl_primitives::encoding::{Decodable, Decoder, Encodable, Encoder};
use rl_primitives::hash::Hash160;
use rl_primitives::script::Script;
use rl_primitives::tx::{AssetMeta, AssetTransfer, FutureTx, OutPoint, RawTx, TxOut, TxType, Txid};
use rl_store::WalletDb;
use rl_wallet::builder::{self, BuildError, KeySource, PrevOut, SpendInput};
use rl_wallet::coinselect::{self, AssetCoin, Coin, FeeRate};
use rl_wallet::keys::{Keychain, MAX_DERIVATION_INDEX};
use rl_wallet::ledger::{FLAG_ASSET, Ledger, LedgerError, UtxoView};
use rusqlite::{Connection, params};

use crate::api::{
    AssetSendRequest, CoreError, Draft, DraftId, LongLockOverride, SendAmount, SendRequest,
};
use crate::broadcast::Broadcaster;
use crate::wallet_runtime::CoreRuntime;
use crate::{Address, Params};

/// Default BIP44 account (wallet 0).
const ACCOUNT: u32 = 0;
/// Scan window beyond the highest stored address index (spec 13 gap).
const SCAN_GAP: u32 = 20;
// One RTM in satoshi (spec 01) — the one definition in `rl_core::amount`.
pub(crate) use crate::amount::COIN;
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

/// P6-X77-f1 (X77 Fable review C1/C2): the saved first-scan-pending flag.
/// The wallet's FIRST scan (the one that runs after a restore or key
/// import, from the persisted scan-from height) can still change the
/// coin list, so sends wait for it. The flag lives in the settings table
/// of the wallet file itself: `Some("1")` = pending, `Some("0")` =
/// settled marker, `None` (key absent — every wallet that was created,
/// not restored) = allowed. Written by the restore / import entry points
/// (`wallet_runtime`) and cleared at the ONE place the runtime declares
/// the scan settled (`spv::emit_steady`'s settled branch) — `rl sync`
/// reaches that point, a restart mid-first-scan keeps it set, and a plain
/// CLI one-shot that never syncs refuses until the user syncs (C1: the
/// live sync line read all four wrong).
pub(crate) const FIRST_SCAN_PENDING_KEY: &str = "first_scan_pending";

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

/// P6-G07: back to the constant TTL for the next test (called from
/// `crate::core::test_guard`).
#[cfg(test)]
pub(crate) fn test_reset() {
    DRAFT_TTL_OVERRIDE.store(-1, std::sync::atomic::Ordering::Relaxed);
}

/// The TTL in force right now (the test override, else the constant).
pub(crate) fn draft_ttl_secs() -> i64 {
    match DRAFT_TTL_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        t if t >= 0 => t,
        _ => DRAFT_TTL_SECS,
    }
}

/// Unix seconds now (clock skew → 0; a timestamp, never a secret).
pub(crate) fn now_unix_secs() -> i64 {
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
    /// P6-V32 (finding 071): what the user reviewed — taken from the
    /// frozen [`Draft`] the path returned ([`seal`]), not from `outputs`.
    /// `prepare_confirm` compares the SIGNED transaction with it
    /// ([`check_against_draft`]) before anything is persisted or
    /// broadcast. `None` only between `store_draft` and `seal`; a draft
    /// without it never confirms.
    pub reviewed: Option<Reviewed>,
    /// P6-V33 (addendum 1 addition G): set while the draft's confirm is in
    /// flight — signed, its change row persisted, the broadcast not back
    /// yet. The entry stays in `rt.drafts` only to HOLD its inputs and its
    /// change index before the runtime lock is released: a second confirm
    /// of a draft sharing a coin is refused before it is signed, and
    /// [`reserve_index`] skips the index. `Core::confirm` drops the entry
    /// when the broadcast returns ([`release_confirmed`]); a confirming
    /// draft never confirms again (`UnknownDraft`), and the expiry purge
    /// still covers it (its clock restarts at the confirm).
    pub confirming: bool,
    /// P6-V06 (finding 004): what the user asked for, kept so a send the
    /// network refuses for its fee can be re-drafted at Priority over the
    /// SAME inputs ([`redraft_at_priority`]). Set only on a plain RTM send
    /// of a fixed amount — no future wrapper, not fee-included, not Max,
    /// not an asset — where "same recipient, same amount" is well defined.
    pub resend: Option<Resend>,
    /// P6-X78: the draft is bound by the refused-send rule (an RTM send of
    /// any kind, Send all, an asset send — not a sweep): `prepare_confirm`
    /// refuses it as stale unless it spends a coin of every send the
    /// network refused in the last 48 h that is still offered — e.g. a
    /// draft made before such a refusal.
    pub guarded: bool,
    /// P6-AS4 (asset-create spec, card A4): the asset create this draft
    /// signs — the A3 request (the gated fee, the owner key source, the
    /// target) and the payload the user reviewed. `prepare_confirm` re-reads
    /// the fee, signs through `build_new_asset_with` and runs
    /// `verify_new_asset`. `None` for every other draft.
    pub issue: Option<crate::asset_issue::IssueOp>,
    /// P6-AS5 (asset-create spec, card A5): the asset mint this draft
    /// signs — the wallet's own creating tx, the supply count the owner
    /// signs over, the gated fee and the owner key source. `prepare_confirm`
    /// re-reads the fee and the mint count, signs through `build_mint_with`
    /// and runs `verify_mint`. `None` for every other draft.
    pub mint: Option<crate::asset_issue::MintOp>,
}

/// P6-V06 (finding 004, Michael 11-22): the request of a plain RTM send —
/// recipient, amount, label and the rate it was drafted at. Never the
/// coins: the re-draft takes those from the refused transaction itself.
#[derive(Clone, Debug)]
pub(crate) struct Resend {
    pub to: Address,
    pub amount_sat: u64,
    pub label: Option<String>,
    pub rate: FeeRate,
}

/// P6-V06: a send the network refused for its fee — the refused
/// transaction's inputs (in spend order) and its [`Resend`]. Kept in
/// `CoreRuntime::refused_for_fee` for the ONE re-draft it allows.
#[derive(Clone, Debug)]
pub(crate) struct Refused {
    pub inputs: Vec<OutPoint>,
    pub resend: Resend,
}

/// P6-V32 (finding 071): the parts of a [`Draft`] the user reviewed that
/// the signed transaction must reproduce exactly. Input consolidation
/// (finding 039, card V24) builds one per transaction of a plan and runs
/// [`check_against_draft`] on each before its broadcast.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reviewed {
    /// Every output in order — the recipients and the change — as
    /// `(script, value)`; `None` when the draft showed no value.
    pub(crate) outputs: Vec<(Vec<u8>, Option<u64>)>,
    /// The miner fee the draft showed.
    pub(crate) miner_fee_sats: u64,
    /// The special fee the draft showed (a future's), if any.
    pub(crate) special_fee_sats: Option<u64>,
    /// The draft's own size estimate in bytes (the ceiling compares with
    /// it, so a signature shorter than the estimate never trips it).
    pub(crate) size_bytes: usize,
    /// P6-V32-F1 (V33-R item D2): the indexes into `outputs` that go back
    /// to the wallet — the draft's RTM change and asset change, or a
    /// sweep's single output. `prepare_confirm` proves, before signing,
    /// that each one pays the key at the draft's change destination
    /// ([`check_change`]). Empty for a draft with no change destination.
    pub(crate) change_outputs: Vec<usize>,
    /// P6-V32-F1 (V33-R item D3): a future's triggers as the draft built
    /// them, `(maturity, lock_time)` (`-1` = disabled); `None` when the
    /// draft is not a future. The check compares them with the signed
    /// payload.
    pub(crate) future_triggers: Option<(i32, i32)>,
    /// P6-AS4 (card A4): an asset create's type-8 payload as the draft
    /// built it (its `inputsHash` is taken from the signed inputs, which
    /// the check binds to the draft's coins); `None` when the draft is not
    /// a create. The check compares the signed payload with it, field for
    /// field, and its fee with `special_fee_sats`.
    pub(crate) asset_create: Option<rl_primitives::asset_tx::NewAssetTx>,
    /// P6-AS5 (card A5): the asset id an asset mint's type-10 payload must
    /// name; `None` when the draft is not a mint. The check compares the
    /// signed payload with it (and its fee with `special_fee_sats`).
    pub(crate) asset_mint: Option<String>,
}

impl Reviewed {
    /// The reviewed parts of `d`: its change outputs are the ones the
    /// draft names (`change_index`, `asset_change_index`); [`seal`] adds a
    /// sweep's output and a future's triggers, which a `Draft` does not
    /// carry.
    pub(crate) fn of(d: &Draft) -> Self {
        Self {
            outputs: d
                .outputs
                .iter()
                .map(|o| (o.script.clone(), o.value_sats))
                .collect(),
            miner_fee_sats: d.miner_fee_sats,
            special_fee_sats: d.special_fee_sats,
            size_bytes: d.size_bytes as usize,
            change_outputs: d
                .change_index
                .into_iter()
                .chain(d.asset_change_index)
                .collect(),
            future_triggers: None,
            asset_create: None,
            asset_mint: None,
        }
    }
}

/// P6-V32: record what the user is about to review beside the stored
/// draft, and hand the draft back. Every draft path ends here.
///
/// P6-V32-F1 (V33-R item D1): each output's script is first built again
/// from what the user reads — its address, and its asset transfer when it
/// shows one ([`check_shown_scripts`]). A view that pays anything else, or
/// shows no address, drops the stored draft (its change index is released
/// with it) and refuses with [`DRAFT_MISMATCH`].
///
/// The change outputs are the ones the draft names. A draft that keeps a
/// change destination but names no change output is a sweep: its single
/// output is the destination (any other shape is refused here).
pub(crate) fn seal(rt: &mut CoreRuntime, d: Draft) -> Result<Draft, CoreError> {
    if let Err(e) = check_shown_scripts(&d) {
        rt.drafts.remove(&d.id);
        return Err(e);
    }
    let Some((has_dest, future, asset_create, asset_mint)) = rt.drafts.get(&d.id).map(|s| {
        (
            s.dest.is_some(),
            s.future,
            s.issue.as_ref().map(|i| i.payload.clone()),
            s.mint.as_ref().map(|m| m.asset_id.clone()),
        )
    }) else {
        // Not stored: it can never confirm (`UnknownDraft`).
        return Ok(d);
    };
    let mut reviewed = Reviewed::of(&d);
    if reviewed.change_outputs.is_empty() && has_dest {
        if d.outputs.len() != 1 {
            rt.drafts.remove(&d.id);
            return Err(mismatch(
                "the draft keeps a change address but names no change output",
            ));
        }
        reviewed.change_outputs = vec![0];
    }
    reviewed.future_triggers = future.map(|f| (f.maturity, f.lock_time));
    reviewed.asset_create = asset_create;
    reviewed.asset_mint = asset_mint;
    if let Some(s) = rt.drafts.get_mut(&d.id) {
        s.reviewed = Some(reviewed);
    }
    Ok(d)
}

/// P6-V32-F1 (V33-R item D1): the script each output view must carry,
/// built from what the user reads — the P2PKH script of its address, or
/// the asset transfer script on that address's key hash when the view
/// shows a transfer. `None` when the view shows no address it can pay.
fn shown_script(o: &crate::api::ScriptView) -> Option<Vec<u8>> {
    let addr = o.address.as_ref()?;
    match (&o.asset, addr) {
        (None, _) => p2pkh_script(addr).ok(),
        (Some(t), Address::P2pkh(h)) => Script::p2pkh_asset_transfer(*h, t)
            .ok()
            .map(|s| s.as_bytes().to_vec()),
        (Some(_), _) => None,
    }
}

/// P6-V32-F1 (V33-R item D1): every output view's script is the one its
/// address (and asset transfer) gives ([`shown_script`]).
fn check_shown_scripts(d: &Draft) -> Result<(), CoreError> {
    for (i, o) in d.outputs.iter().enumerate() {
        match shown_script(o) {
            None => {
                return Err(mismatch(format!(
                    "output {i} shows no address the wallet can pay"
                )));
            }
            Some(s) if s != o.script => {
                return Err(mismatch(format!(
                    "output {i} does not pay the address it shows"
                )));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// P6-V32-F1: whether `script` pays the key hash `h` — its P2PKH script, or
/// an asset transfer script on `h` (rebuilt byte for byte from the
/// transfer the script carries).
fn pays_hash(script: &[u8], h: Hash160) -> bool {
    if p2pkh_script(&Address::p2pkh(h)).is_ok_and(|s| s == script) {
        return true;
    }
    let sc = Script::new(script.to_vec());
    sc.is_asset_script()
        && sc
            .asset_transfer()
            .ok()
            .and_then(|t| Script::p2pkh_asset_transfer(h, &t).ok())
            .is_some_and(|rebuilt| rebuilt.as_bytes() == script)
}

/// P6-V32-F1 (V33-R item D2): the change is proven to be the wallet's,
/// before anything is signed. For a derived destination (the change, or a
/// sweep's target) the key at its chain and index is derived again: its
/// address must be the destination's address text (the `addresses` row
/// `prepare_confirm` writes next), and every change output must pay that
/// key's hash. For an imported-key wallet's change every change output
/// must pay one of the imported keys' hashes. A draft with no destination
/// has no change output. Refusals are [`DRAFT_MISMATCH`].
fn check_change(
    rt: &CoreRuntime,
    dest: Option<&DraftTarget>,
    reviewed: &Reviewed,
) -> Result<(), CoreError> {
    let Some(dest) = dest else {
        if reviewed.change_outputs.is_empty() {
            return Ok(());
        }
        return Err(mismatch(
            "the draft shows change but keeps no change address",
        ));
    };
    if reviewed.change_outputs.is_empty() {
        return Err(mismatch(
            "the draft keeps a change address but no output pays it",
        ));
    }
    let hashes: Vec<Hash160> = match dest {
        DraftTarget::Internal { index, address } | DraftTarget::External { index, address } => {
            let internal = matches!(dest, DraftTarget::Internal { .. });
            let chain = if internal { "internal" } else { "external" };
            let kc = rt
                .keychain
                .as_ref()
                .ok_or_else(|| mismatch("no keychain is loaded to prove the change address"))?;
            let pk = kc
                .pubkey_at(ACCOUNT, internal, *index)
                .map_err(|e| mismatch(format!("the {chain} key at index {index}: {e}")))?;
            let h = Hash160::of(&pk.serialize());
            if Address::p2pkh(h).display(&rt.params) != *address {
                return Err(mismatch(format!(
                    "the change address is not the wallet's {chain} key at index {index}"
                )));
            }
            vec![h]
        }
        DraftTarget::ImportedAddress => rt
            .imported
            .as_ref()
            .map(|acc| {
                acc.keys()
                    .map(|k| Hash160::of(&k.public_key_bytes()))
                    .collect()
            })
            .unwrap_or_default(),
    };
    for &i in &reviewed.change_outputs {
        let (script, _) = reviewed
            .outputs
            .get(i)
            .ok_or_else(|| mismatch(format!("change output {i} does not exist")))?;
        if !hashes.iter().any(|h| pays_hash(script, *h)) {
            return Err(mismatch(format!(
                "change output {i} does not pay the wallet's change key"
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// the shared builder (P6-V08b, finding 068 item 4)
//
// `draft_send`, `draft_send_max`, `draft_asset_send` and `sweep_imported`
// each used to carry their own copy of four blocks: (a) open the ledger and
// list the coins, (b) reserve a derived index, (c) match inputs to keys,
// (d) store the draft. The copies drifted (findings 025, 026 and 030 were
// each "one copy was fixed, the others were not"). They now live here once.
// Each path still calls them in its OWN order: the order of the refusals is
// part of what a caller sees, and it differs between the paths.

/// The open wallet database, or the typed `NoWallet`.
pub(crate) fn wallet_db(rt: &CoreRuntime) -> Result<&WalletDb, CoreError> {
    rt.db.as_ref().ok_or(CoreError::NoWallet)
}

/// Locked means NEITHER key source is loaded (Fable F11, P4-B5-1): a
/// WIF-only wallet unlocks with no keychain but a loaded imported account.
pub(crate) fn require_keys(rt: &CoreRuntime) -> Result<(), CoreError> {
    if rt.keychain.is_none() && rt.imported.is_none() {
        return Err(CoreError::WalletLocked);
    }
    Ok(())
}

/// The ledger's selectable utxos (read-only open on the same WAL file; the
/// handle is dropped before any write path) plus the ledger's tip height,
/// which the smartnode collateral lock reads the payable amount at
/// (P6-X88). `Ledger::selectable_utxos` already excludes spent coins and the
/// untrusted unconfirmed (P3-H6, Fable F17); the coin flags are left to
/// `Coin::is_spendable`.
pub(crate) fn selectable_with_tip(
    db: &WalletDb,
    params: Params,
) -> Result<(Vec<UtxoView>, Option<u64>), CoreError> {
    let ledger = Ledger::open(db.path(), params)
        .map_err(|e: LedgerError| CoreError::Other(format!("ledger open: {e}")))?;
    let views = ledger
        .selectable_utxos()
        .map_err(|e: LedgerError| CoreError::Other(format!("selectable_utxos: {e}")))?;
    Ok((views, ledger.chain().tip_height))
}

/// Block (a): what every draft path reads first — the selectable ledger
/// rows, and which addresses belong to UNCOMPRESSED imported keys (their
/// inputs are 180 bytes, not 148: finding 025). Owned data: it borrows
/// nothing from the runtime, so a path can store its draft afterwards.
pub(crate) struct DraftContext {
    /// `Ledger::selectable_utxos`, in ledger order.
    pub(crate) views: Vec<UtxoView>,
    /// Addresses of the uncompressed imported keys.
    uncompressed: HashSet<String>,
    /// P6-X88: the locked smartnode collaterals `load` left out of
    /// `views` (ledger order), for Send max's line and the "Not enough
    /// funds" refusal ([`crate::collateral::cover`]).
    pub(crate) locked: Vec<UtxoView>,
}

impl DraftContext {
    /// Read the ledger rows, then the key forms.
    ///
    /// P6-V24a (finding 039, consolidation spec §3.4): a coin an input
    /// consolidation holds — the round-1 inputs while it signs, the inputs
    /// of every signed transaction not sent yet — is left out, so no draft
    /// path can select a coin a signed round needs.
    ///
    /// P6-X88 (smartnode collateral lock): a LOCKED collateral coin is
    /// moved out of `views` into `locked` here, the one choke point, so no
    /// draft path (Send, Send max, asset sends, futures, sweeps, input
    /// consolidation) can select it. An unreadable lock state locks every
    /// collateral (fail closed).
    pub(crate) fn load(rt: &CoreRuntime, db: &WalletDb) -> Result<Self, CoreError> {
        let (mut views, tip) = selectable_with_tip(db, rt.params)?;
        let locked = crate::collateral::split_locked(&mut views, db, &rt.params, tip);
        let reserved = rt.consolidation.reserved();
        if !reserved.is_empty() {
            views.retain(|v| {
                !reserved.contains(&OutPoint {
                    txid: v.txid,
                    vout: v.vout,
                })
            });
        }
        let uncompressed = uncompressed_addresses(rt)?;
        Ok(Self {
            views,
            uncompressed,
            locked,
        })
    }

    /// P6-X88: `outpoint` is a locked smartnode collateral.
    pub(crate) fn is_locked(&self, outpoint: &OutPoint) -> bool {
        self.locked
            .iter()
            .any(|v| v.txid == outpoint.txid && v.vout == outpoint.vout)
    }

    /// The address belongs to an uncompressed imported key: a coin there
    /// is a 180-byte input (finding 025).
    pub(crate) fn is_uncompressed(&self, address: &str) -> bool {
        self.uncompressed.contains(address)
    }

    /// One ledger row as a selection [`Coin`] with its REAL input size
    /// (`coinselect::input_size`): 180 B on an uncompressed imported key's
    /// address, 148 B otherwise.
    pub(crate) fn coin(&self, v: &UtxoView) -> Coin {
        Coin::from(v).with_input_size(coinselect::input_size(
            !self.uncompressed.contains(&v.address),
        ))
    }

    /// Every row as a sized [`Coin`], in ledger order.
    pub(crate) fn coins(&self) -> Vec<Coin> {
        self.views.iter().map(|v| self.coin(v)).collect()
    }

    /// The row of `outpoint`, if the ledger listed it.
    pub(crate) fn view(&self, outpoint: &OutPoint) -> Option<&UtxoView> {
        self.views
            .iter()
            .find(|v| v.txid == outpoint.txid && v.vout == outpoint.vout)
    }
}

/// The fee rate of a draft: the request's, else the wallet setting, else
/// the preset default. The floor and the ceiling both live in
/// [`fee_rate_from_sats_per_vb`] (P6-F005). A request rate is used without
/// reading the setting.
pub(crate) fn resolve_rate(db: &WalletDb, requested: Option<u32>) -> Result<FeeRate, CoreError> {
    let sat_vb = match requested {
        Some(v) => Some(v),
        None => settings_fee(db)?,
    };
    fee_rate_from_sats_per_vb(sat_vb)
}

/// Which derived chain an index is reserved on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DerivedChain {
    /// The internal (change) chain.
    Internal,
    /// The external (receive) chain.
    External,
}

/// Block (b): the FIRST unused index of `chain` that no live draft holds.
///
/// P3-B4-11 item 3: the first unused index, not the end of the scan
/// window (an address outside the window is never persisted, and a
/// rescan or restore cannot record its coins). Fable F13: reserved PER
/// DRAFT IN MEMORY — the persisted counter only advances when a confirm
/// persists its target, so two drafts made before either confirm must not
/// take the same index. A draft holds its index until it is confirmed (the
/// counter then covers it) or expires (`purge_expired_drafts`).
///
/// P6-V33 (finding 073): "unused" means NEVER PAID — the lowest stored
/// address of the chain with no `utxos` row (the rule
/// `first_unpaid_external` gives the Receive screen), and only when there
/// is none the next index past every row and the counter. A failed send
/// leaves its change row unpaid, so the next send uses that address again
/// instead of moving one further: twenty failed sends no longer push later
/// change past a restore's scan gap. An address a broadcast transaction
/// pays, confirmed or not, has a `utxos` row (the own broadcast's
/// `upsert_incoming_utxos`) and is never handed out again.
pub(crate) fn reserve_index(
    rt: &CoreRuntime,
    db: &WalletDb,
    chain: DerivedChain,
) -> Result<u32, CoreError> {
    let reserved: BTreeSet<u32> = rt
        .drafts
        .values()
        .filter_map(|d| match (&d.dest, chain) {
            (Some(DraftTarget::Internal { index, .. }), DerivedChain::Internal)
            | (Some(DraftTarget::External { index, .. }), DerivedChain::External) => Some(*index),
            _ => None,
        })
        .collect();
    let chain_id = match chain {
        DerivedChain::Internal => crate::wallet_runtime::CHAIN_INTERNAL,
        DerivedChain::External => crate::wallet_runtime::CHAIN_EXTERNAL,
    };
    for index in unpaid_indexes(db, chain_id)? {
        if !reserved.contains(&index) {
            return Ok(index);
        }
    }
    let mut index = match chain {
        DerivedChain::Internal => crate::wallet_runtime::next_internal_index(db)?,
        DerivedChain::External => crate::wallet_runtime::next_external_index(db)?,
    };
    while reserved.contains(&index) {
        index += 1;
    }
    // P6-X62: never an index past the derivation cap.
    crate::wallet_runtime::allocatable(index)
}

/// P6-V33 (finding 073): the stored indexes of `chain` (account 0) whose
/// address has no `utxos` row — never paid — lowest first.
fn unpaid_indexes(db: &WalletDb, chain: i64) -> Result<Vec<u32>, CoreError> {
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT a.derivation_index FROM addresses a\n             WHERE a.account = ?1 AND a.chain = ?2\n               AND NOT EXISTS (SELECT 1 FROM utxos u WHERE u.address = a.address)\n             ORDER BY a.derivation_index ASC",
        )
        .map_err(|e| CoreError::Io(e.to_string()))?;
    let rows = stmt
        .query_map(rusqlite::params![ACCOUNT as i64, chain], |r| {
            r.get::<_, i64>(0)
        })
        .map_err(|e| CoreError::Io(e.to_string()))?;
    let mut out = Vec::new();
    for r in rows {
        let i = r.map_err(|e| CoreError::Io(e.to_string()))?;
        // A corrupt negative or oversized index is skipped, never a panic
        // (AGENTS rule 5); the fallback path still finds a fresh index.
        // P6-X62: an index at or past the derivation cap is oversized too
        // (the fallback's `next_*_index` then refuses the changed file).
        if let Ok(i) = u32::try_from(i)
            && i < MAX_DERIVATION_INDEX
        {
            out.push(i);
        }
    }
    Ok(out)
}

/// One coin a draft spends, as block (c) needs it.
pub(crate) struct WantedCoin<'a> {
    /// The coin.
    pub(crate) outpoint: OutPoint,
    /// The RTM value its input carries (0 for an asset coin).
    pub(crate) value: u64,
    /// The asset coin's FULL script (P4-B3-1); `None` for a plain coin,
    /// whose script is the P2PKH script of its address.
    pub(crate) prev_script: Option<&'a [u8]>,
}

/// One input of block (c): the address is parsed, the previous script is
/// set (the asset script when given, else the address's P2PKH script), and
/// the key source comes from `key_of`.
pub(crate) fn match_one(
    params: &Params,
    address: &str,
    coin: &WantedCoin<'_>,
    key_of: &dyn Fn(&str) -> Option<KeySource>,
) -> Result<(SpendInput, ScriptViewLike), CoreError> {
    let addr = Address::parse(address, params)
        .map_err(|e| CoreError::Other(format!("utxo {address}: {e}")))?;
    let script = match coin.prev_script {
        Some(s) => s.to_vec(),
        None => p2pkh_script(&addr)?,
    };
    let key_source = key_of(address).ok_or_else(|| {
        CoreError::Other(format!(
            "utxo {}:{} not owned by any derived or imported key in the scan window",
            coin.outpoint.txid, coin.outpoint.vout
        ))
    })?;
    Ok((
        SpendInput {
            outpoint: coin.outpoint,
            value: coin.value,
            prev_script: script.clone(),
            key_source,
        },
        ScriptViewLike {
            script,
            address: addr,
            value: coin.value,
        },
    ))
}

/// Block (c): match each coin, in order, to its ledger row and its key.
/// `missing` is the refusal for a coin the ledger no longer lists.
pub(crate) fn match_inputs<'a>(
    ctx: &DraftContext,
    params: &Params,
    coins: impl IntoIterator<Item = WantedCoin<'a>>,
    missing: &str,
    key_of: &dyn Fn(&str) -> Option<KeySource>,
) -> Result<(Vec<SpendInput>, Vec<ScriptViewLike>), CoreError> {
    let mut inputs = Vec::new();
    let mut views = Vec::new();
    for coin in coins {
        let view = ctx
            .view(&coin.outpoint)
            .ok_or_else(|| CoreError::Other(missing.into()))?;
        let (input, shown) = match_one(params, &view.address, &coin, key_of)?;
        inputs.push(input);
        views.push(shown);
    }
    Ok((inputs, views))
}

/// A plain RTM coin as block (c) wants it.
pub(crate) fn wanted(coin: &Coin) -> WantedCoin<'static> {
    WantedCoin {
        outpoint: coin.outpoint,
        value: coin.amount_sat,
        prev_script: None,
    }
}

/// The estimated size of "exactly these coins into ONE P2PKH output, no
/// change", each input at its real size (the one sizing function). Finding
/// 026 (DECIDED by Michael 11-22): coins that do not fit one standard
/// transaction are REFUSED — never a partial send.
fn exact_size(coins: &[Coin]) -> Result<usize, CoreError> {
    let size = coinselect::coins_tx_size(coins, 1);
    if !coinselect::fits_standard(size) {
        return Err(CoreError::TxTooLarge { coins: coins.len() });
    }
    Ok(size)
}

/// The fee and the single output's value of "exactly these coins into one
/// output": `(fee, total − fee)`. Refuses a total below the fee (typed
/// `InsufficientFunds`) and a sub-dust output; `who` starts that sentence
/// ("Max", "sweep").
fn exact_output(
    total: u64,
    size: usize,
    rate: FeeRate,
    who: &str,
) -> Result<(u64, u64), CoreError> {
    let fee = coinselect::fee_for_size(rate, size);
    if total < fee {
        return Err(CoreError::InsufficientFunds {
            required_sats: fee,
            available_sats: total,
        });
    }
    let value = total - fee;
    if value < coinselect::DUST_P2PKH {
        return Err(CoreError::Other(format!(
            "{who} would pay a sub-dust output: the {} sat miner fee leaves {} sats, below the {dust} sat threshold",
            fee,
            value,
            dust = coinselect::DUST_P2PKH
        )));
    }
    Ok((fee, value))
}

/// Addendum-1 F (P6-V37): Send all and the sweep leave out the coins worth
/// no more than the fee of their own input at `rate` — each one would
/// lower the amount that arrives — by the rule the input consolidation
/// uses ([`coinselect::consolidate::is_economic`]). Returns the draft note
/// "N coins too small to move were left", or `None` when none was. When
/// every coin is that small none is left out, so the usual refusal (the
/// fee is more than the total) names the shortfall. A coin of `keep`
/// (P6-X78: a refused send's coin Send all must spend) is never left.
fn leave_too_small(coins: &mut Vec<Coin>, rate: FeeRate, keep: &[Coin]) -> Option<String> {
    let economic = |c: &Coin| {
        keep.iter().any(|k| k.outpoint == c.outpoint)
            || coinselect::consolidate::is_economic(c.amount_sat, c.input_size, rate)
    };
    let small = coins.iter().filter(|c| !economic(c)).count();
    if small == 0 || small == coins.len() {
        return None;
    }
    coins.retain(economic);
    Some(if small == 1 {
        "1 coin too small to move was left".to_string()
    } else {
        format!("{small} coins too small to move were left")
    })
}

/// Block (d): store the draft under the next id (monotonic within the
/// process), stamped with the time it was made (Fable F13 expiry).
pub(crate) fn store_draft(
    rt: &mut CoreRuntime,
    inputs: Vec<SpendInput>,
    outputs: Vec<TxOut>,
    dest: Option<DraftTarget>,
    future: Option<rl_wallet::builder::FutureParams>,
    asset: Option<(String, AssetMeta)>,
) -> DraftId {
    let id = DraftId(rt.next_draft_id);
    rt.next_draft_id += 1;
    rt.drafts.insert(
        id,
        StoredDraft {
            inputs,
            outputs,
            dest,
            created_at: now_unix_secs(),
            future,
            asset,
            reviewed: None,
            confirming: false,
            resend: None,
            guarded: false,
            issue: None,
            mint: None,
        },
    );
    id
}

/// P6-X78: bind the stored draft `id` to the refused-send rule
/// ([`StoredDraft::guarded`]).
pub(crate) fn guard_draft(rt: &mut CoreRuntime, id: DraftId) {
    if let Some(stored) = rt.drafts.get_mut(&id) {
        stored.guarded = true;
    }
}

/// Lift a scratch view into the frozen [`crate::api::ScriptView`].
pub(crate) fn lift(
    v: ScriptViewLike,
    is_ours: bool,
    asset: Option<AssetTransfer>,
) -> crate::api::ScriptView {
    crate::api::ScriptView {
        script: v.script,
        address: Some(v.address),
        value_sats: Some(v.value),
        is_ours,
        asset,
    }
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
    draft_send_from(rt, req, None)
}

/// [`draft_send`], or — with `only` — the P6-V06 Priority re-draft: the
/// selection is EXACTLY the coins `only` names, in that order
/// ([`coinselect::select_all`]); a coin the ledger no longer offers
/// (spent, gone, held by an input consolidation, no longer spendable) is a
/// refusal, never a substitute. `only` is passed by
/// [`redraft_at_priority`] alone, with a plain fixed-amount request.
fn draft_send_from(
    rt: &mut CoreRuntime,
    req: &SendRequest,
    only: Option<&[OutPoint]>,
) -> Result<Draft, CoreError> {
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
            // P6-X77-f1: early in a first scan the spork row is missing too;
            // the first-scan refusal is the one to show.
            if first_scan_pending(wallet_db(rt)?)? {
                return Err(CoreError::FirstScanPending);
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
    let db = wallet_db(rt)?;
    // Fable F11 (P4-B5-1): a WIF-only wallet unlocks with `keychain == None`
    // but `imported == Some(..)` — it must still be able to send its
    // imported coins. Locked means NEITHER key source is loaded; the old
    // code keyed the lock check on the keychain alone (F11(a)).
    let keychain = rt.keychain.as_ref();
    let imported = rt.imported.as_ref();
    require_keys(rt)?;

    // P6-X77-f1 (X77 Fable review C1/C2; supersedes P6-X77): refuse Send
    // (fixed amount — `Max` dispatches to `draft_send_max` above, which
    // carries the same guard) while this wallet's FIRST scan is pending —
    // the saved flag, set by the restore / import entry points and
    // cleared at the one place the runtime declares the scan settled.
    // The live sync line was the wrong source (it read settled in the
    // CLI — which never syncs — after a restart mid-first-scan, while a
    // first scan is paused, and right after a restore; and unsettled on
    // every app start of a settled wallet). No key (created or older
    // wallets) is allowed; any other value is refused (fail closed).
    if first_scan_pending(db)? {
        return Err(CoreError::FirstScanPending);
    }

    // 1. Coins: the ledger's selectable utxos (`DraftContext`). P6-V03
    //    (finding 025): each coin carries its REAL input size — 180 B on an
    //    uncompressed imported key's address, 148 B otherwise — so the
    //    selectors size the fee on the real transaction.
    let ctx = DraftContext::load(rt, db)?;
    let coins = ctx.coins();

    // 2. Fee rate (sat/vB): request > settings > MINIMUM preset. The
    //    floor/ceiling both live in `fee_rate_from_sats_per_vb` (P6-F005).
    let rate = resolve_rate(db, req.fee_rate_sats_per_vb)?;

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
    let change_index = reserve_index(rt, db, DerivedChain::Internal)?;
    // For a future, `target` = payment + special fee (satoshi): the built
    // tx's `inputs − outputs` must cover `fee × COIN` PLUS the miner fee
    // (`checkSpecialTxFee`, spec 05 §3.5), and `select_future` sizes that
    // fee on the full tx incl. the 84-byte payload (P4-B1-1). P6-M4b: a
    // fee-included total is covered by `select_fee_included` — the fee is
    // sized for the final tx and taken out of the recipient output.
    // P6-X78: for 48 h after a send the network refused, the selection
    // spends a coin of it (of each, when several are live), so a retry can
    // only conflict with it: the free pick when it already does, else one
    // coin of each forced in (`refused_sends::pick`). With none live the
    // free pick is the only pick.
    let refused = crate::refused_sends::groups(rt, db, &coins)?;
    let select_with = |forced: &[Coin]| {
        if let Some(sf) = special_fee_sats {
            coinselect::select_future_forced(
                &coins,
                forced,
                amount.saturating_add(sf),
                rate,
                Some(change_index),
                FUTURE_PAYLOAD_LEN,
            )
        } else if fee_included {
            coinselect::select_fee_included_forced(&coins, forced, amount, rate, Some(change_index))
        } else {
            coinselect::select_forced(&coins, forced, amount, rate, Some(change_index))
        }
    };
    let sel = if let Some(only) = only {
        // P6-V06 (money rule): the re-draft spends exactly the refused
        // transaction's inputs, so at most one of the two can confirm.
        if special_fee_sats.is_some() || fee_included {
            return Err(CoreError::Other(
                "a Priority re-draft is only made for a plain fixed-amount send".into(),
            ));
        }
        let mut picked = Vec::with_capacity(only.len());
        for op in only {
            // P6-X88: a coin locked since the refused send is the typed
            // refusal, never a substitute.
            if ctx.is_locked(op) {
                return Err(CoreError::CollateralLocked { outpoint: *op });
            }
            let coin = coins
                .iter()
                .find(|c| c.outpoint == *op)
                .ok_or_else(|| CoreError::Other(REDRAFT_COINS_GONE.into()))?;
            picked.push(coin.clone());
        }
        coinselect::select_all(&picked, amount, rate, Some(change_index))
    } else {
        crate::refused_sends::pick(&refused, select_with)
    }
    // P6-X88: "Not enough funds" names a locked collateral that would
    // cover the send.
    .map_err(|e| crate::collateral::cover(map_select(e), &ctx.locked))?;
    // P6-X78: checked on the result, whatever path chose it — the
    // re-draft's fixed coins included (fail closed).
    if !crate::refused_sends::covers_coins(&sel.coins, &refused) {
        return Err(CoreError::Other(crate::refused_sends::NOT_COVERED.into()));
    }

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
    let (inputs, input_views) = match_inputs(
        &ctx,
        &rt.params,
        sel.coins.iter().map(wanted),
        "selected coin missing from the ledger",
        &|a| keymap.get(a).copied(),
    )?;
    // Finding 029 item 4 (P6-V37): the number is what the miner gets
    // beyond the quoted one-output fee (`actual_fee − fee_sat`, so it
    // includes the suppressed change output's own fee), shown whenever it
    // is above zero.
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
    // P6-X78: the review sheet states that only one of the two can confirm.
    if !refused.is_empty() {
        warnings.push(crate::broadcast::SPENDS_A_REFUSED_COIN.to_string());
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

    // 7. Store the draft and shape the frozen `Draft`. P6-V06: a plain
    //    fixed-amount send keeps its request for a fee-refusal re-draft.
    let id = store_draft(rt, inputs, outputs, dest, future_params, None);
    guard_draft(rt, id);
    if special_fee_sats.is_none()
        && !fee_included
        && let Some(stored) = rt.drafts.get_mut(&id)
    {
        stored.resend = Some(Resend {
            to: req.to.clone(),
            amount_sat: amount,
            label: req.label.clone(),
            rate,
        });
    }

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

    let draft = Draft {
        id,
        inputs: input_views
            .into_iter()
            .map(|v| lift(v, true, None))
            .collect(),
        outputs: output_views
            .into_iter()
            .map(|(v, ours)| lift(v, ours, None))
            .collect(),
        miner_fee_sats: sel.actual_fee(fee_target),
        special_fee_sats,
        size_bytes: sel.size_bytes as u32,
        warnings,
        change_index: rtm_change_index,
        asset_change_index: None,
    };
    seal(rt, draft)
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
/// filtered list. Addendum-1 F (P6-V37): a coin worth no more than the fee
/// of its own input is left too, and a note says how many
/// (`leave_too_small`).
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
    require_keys(rt)?;
    let db = wallet_db(rt)?;
    // P6-X77-f1: the same first-scan guard as `draft_send_from` — Send
    // all is its own builder (line: the `Max` arm returns here), so it
    // needs the same saved-flag refusal while the wallet's first scan
    // has not settled (C1/C2: the flag, not the live line).
    if first_scan_pending(db)? {
        return Err(CoreError::FirstScanPending);
    }

    // 1. Coins: the ledger's selectable utxos (`DraftContext`) — ALL of
    //    them; there is no selection step for Max. Finding 001: only the
    //    spendable ones become inputs — immature, frozen and asset rows
    //    are left in place, each named in the draft's warnings with the
    //    same note `sweep_imported` uses (finding 029).
    let ctx = DraftContext::load(rt, db)?;
    let mut skipped: Vec<String> = Vec::new();
    let mut coins: Vec<Coin> = Vec::new();
    for v in &ctx.views {
        let c = ctx.coin(v);
        if c.is_spendable() {
            coins.push(c);
        } else {
            skipped.push(sweep_skip_note(c.flags, &v.address));
        }
    }
    if coins.is_empty() {
        // P6-X88: only a locked collateral holds funds: the typed refusal.
        if let Some(first) = ctx.locked.first() {
            return Err(CoreError::CollateralLocked {
                outpoint: OutPoint {
                    txid: first.txid,
                    vout: first.vout,
                },
            });
        }
        // The refusal looks at the FILTERED list (finding 001): nothing at
        // all vs. coins that are not spendable yet, named.
        let detail = if ctx.views.is_empty() {
            "the wallet balance is zero".to_string()
        } else {
            skipped.join("; ")
        };
        return Err(CoreError::Other(format!(
            "no spendable coins to send: {detail}"
        )));
    }

    // 2. Fee rate (sat/vB): request > settings > the preset default — the
    //    same ladder as `draft_send` (`resolve_rate`). Addendum-1 F: the
    //    coins worth no more than their own input fee are left, counted.
    let rate = resolve_rate(db, req.fee_rate_sats_per_vb)?;
    // P6-X78: Send all spends a coin of every live refused send — the
    // largest of each is kept even when it is too small to move.
    let refused = crate::refused_sends::groups(rt, db, &coins)?;
    let too_small = leave_too_small(
        &mut coins,
        rate,
        &crate::refused_sends::forced_for(&refused),
    );
    if !crate::refused_sends::covers_coins(&coins, &refused) {
        return Err(CoreError::Other(crate::refused_sends::NOT_COVERED.into()));
    }
    let refused_note =
        (!refused.is_empty()).then(|| crate::broadcast::SPENDS_A_REFUSED_COIN.to_string());

    // 3. Size: every (spendable) coin into one output, each input at its
    //    real size (P4F-4 / finding 025: an uncompressed imported key
    //    pushes 65 bytes, a 180 B input) — the one sizing function.
    //    Finding 026 (DECIDED by Michael 11-22): when the coins do not fit
    //    one standard transaction, Send all REFUSES — it never sends less
    //    than all.
    let size = exact_size(&coins)?;

    // 4. Inputs: every (spendable) coin, matched to its derived or imported
    //    key — the same keymap `draft_send` uses (scan window + imported
    //    keys).
    let keymap = keymap(keychain, rt)?;
    let (inputs, input_views) = match_inputs(
        &ctx,
        &rt.params,
        coins.iter().map(wanted),
        "selected coin missing from the ledger",
        &|a| keymap.get(a).copied(),
    )?;

    // 5. Fee: on the one-output size of step 3.
    let total: u64 = coins.iter().map(|c| c.amount_sat).sum();
    let (fee, amount) = exact_output(total, size, rate, "Max")
        .map_err(|e| crate::collateral::cover(e, &ctx.locked))?;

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
    let id = store_draft(rt, inputs, outputs, None, None, None);
    guard_draft(rt, id);

    // The miner fee is `inputs − output`; by construction `total −
    // amount == fee`, so the draft shows amount + fee = the spendable
    // total.
    let draft = Draft {
        id,
        inputs: input_views
            .into_iter()
            .map(|v| lift(v, true, None))
            .collect(),
        outputs: output_views
            .into_iter()
            .map(|(v, ours)| lift(v, ours, None))
            .collect(),
        miner_fee_sats: fee,
        special_fee_sats: None,
        size_bytes: size as u32,
        // P6-X88: first the one line for the locked smartnode collaterals
        // left out; finding 001: the non-spendable coins left in place,
        // each named; Addendum-1 F: then how many were too small to move.
        // P6-X78: then that only one of it and a refused send can confirm.
        warnings: crate::collateral::left_out_line(&ctx.locked.iter().collect::<Vec<_>>())
            .into_iter()
            .chain(skipped)
            .chain(too_small)
            .chain(refused_note)
            .collect(),
        // Max spends everything into the one payment output — no change.
        change_index: None,
        asset_change_index: None,
    };
    seal(rt, draft)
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
    let db = wallet_db(rt)?;
    // P6-X77-f1 (C3): the first-scan guard before the metadata gate — a
    // wallet whose first scan is still running may gain (or lose) asset
    // coins as it settles, so an asset send waits for it like a plain
    // send does.
    if first_scan_pending(db)? {
        return Err(CoreError::FirstScanPending);
    }
    // P6-AS5 (spec 3.4): an asset this wallet created gets its verified row
    // from its own confirmed creating tx, once.
    crate::asset_issue::verify_meta_from_ledger(db, &req.asset_id);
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
    let ctx = DraftContext::load(rt, db)?;
    let asset_coins: Vec<AssetCoin> = ctx
        .views
        .iter()
        .filter_map(|v| AssetCoin::from_view(v, &rt.params))
        .collect();
    // P6-V03 (finding 025): every input at its real size — 180 B on an
    // uncompressed imported key's address.
    let rtm_coins: Vec<Coin> = ctx
        .views
        .iter()
        .map(|v| ctx.coin(v))
        .filter(|c| c.is_spendable())
        .collect();
    // P6-X78: the RTM fee coins include a coin of every send the network
    // refused in the last 48 h that is still offered (step 8).
    let refused = crate::refused_sends::groups(rt, db, &rtm_coins)?;
    let forced = crate::refused_sends::forced_for(&refused);

    // 3. Fee rate (sat/vB): request > settings > MINIMUM preset (same
    //    priority as `draft_send`; floor/ceiling in one helper, P6-F005).
    let rate = resolve_rate(db, req.fee_rate_sats_per_vb)?;

    // 4. Change index: the FIRST unused internal index, reserved per
    //    draft in memory (Fable F13). Shared by the asset change output
    //    and the RTM change output when both are built.
    let change_index = reserve_index(rt, db, DerivedChain::Internal)?;

    // 5. Asset selection (P4-B3-1): largest-first + asset change for a
    //    fungible target; exact-id match when unique ids are named.
    let sel = if named_ids.is_empty() {
        coinselect::select_asset(&asset_coins, &req.asset_id, req.amount, Some(change_index))
            .map_err(map_select_asset)?
    } else {
        select_unique_by_ids(&asset_coins, &req.asset_id, &named_ids)?
    };
    // P6-V36 (finding 027): the selection carries exactly the requested
    // amount, on both branches, so request and selection stay in step for
    // good (a named-id send once drafted only the ids it found; a corrupt
    // fractional unique coin would spend more than its output).
    if sel.inputs_amount.checked_sub(sel.change_amount) != Some(req.amount) {
        return Err(CoreError::Other(format!(
            "asset {}: the selected coins ({} base units, change {}) are out of step with the {} base units requested; nothing was drafted",
            req.asset_id, sel.inputs_amount, sel.change_amount, req.amount
        )));
    }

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
            ctx.view(&c.outpoint)
                .map_or(coinselect::INPUT_SIZE_P2PKH, |v| ctx.coin(v).input_size)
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
        // P6-X88: a locked collateral that would pay the fee is named.
        return Err(crate::collateral::cover(
            CoreError::InsufficientFunds {
                required_sats: fee_of(1, coinselect::INPUT_SIZE_P2PKH, false),
                available_sats: 0,
            },
            &ctx.locked,
        ));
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
    // shape). P6-X78: with refused-send coins to spend, pass A is skipped
    // and pass B takes those coins first — all of them, then on as usual.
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
        .filter(|_| forced.is_empty())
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
        let mut desc: Vec<Coin> = rtm_coins
            .iter()
            .filter(|c| !forced.iter().any(|f| f.outpoint == c.outpoint))
            .cloned()
            .collect();
        desc.sort_by(|a, b| {
            b.amount_sat
                .cmp(&a.amount_sat)
                .then_with(|| a.outpoint.txid.cmp(&b.outpoint.txid))
                .then_with(|| a.outpoint.vout.cmp(&b.outpoint.vout))
        });
        let mut sum: u64 = 0;
        let mut rtm_bytes: usize = 0;
        for c in forced.iter().cloned().chain(desc) {
            rtm_inputs.push(c.clone());
            sum += c.amount_sat;
            rtm_bytes += c.input_size;
            if rtm_inputs.len() < forced.len() {
                continue;
            }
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
            return Err(crate::collateral::cover(
                CoreError::InsufficientFunds {
                    required_sats: fee_of(rtm_inputs.len(), rtm_bytes, false),
                    available_sats: sum,
                },
                &ctx.locked,
            ));
        }
    }
    // P6-X78: checked on the result (fail closed), then said on the sheet.
    if !crate::refused_sends::covers_coins(&rtm_inputs, &refused) {
        return Err(CoreError::Other(crate::refused_sends::NOT_COVERED.into()));
    }
    if !refused.is_empty() {
        warnings.push(crate::broadcast::SPENDS_A_REFUSED_COIN.to_string());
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
    let key_of = |a: &str| keymap.get(a).copied();
    let (mut inputs, asset_views) = match_inputs(
        &ctx,
        &rt.params,
        sel.coins.iter().map(|c| WantedCoin {
            outpoint: c.outpoint,
            value: 0,
            prev_script: Some(c.prev_script.as_slice()),
        }),
        "selected asset coin missing from the ledger",
        &key_of,
    )?;
    let (fee_inputs, fee_views) = match_inputs(
        &ctx,
        &rt.params,
        rtm_inputs.iter().map(wanted),
        "selected fee coin missing from the ledger",
        &key_of,
    )?;
    inputs.extend(fee_inputs);
    let input_views: Vec<(ScriptViewLike, Option<AssetTransfer>)> = asset_views
        .into_iter()
        .zip(&sel.coins)
        .map(|(v, c)| {
            let t = AssetTransfer {
                asset_id: c.asset_id.clone(),
                is_unique: c.is_unique,
                unique_id: c.unique_id,
                amount: c.amount,
            };
            (v, Some(t))
        })
        .chain(fee_views.into_iter().map(|v| (v, None)))
        .collect();

    // 11. Store the draft and shape the frozen `Draft`.
    let asset_meta = meta.meta().ok_or_else(|| {
        CoreError::Other("verified asset row lost its metadata (corrupt cache)".into())
    })?;
    let id = store_draft(
        rt,
        inputs,
        outputs,
        change_info.map(|(index, address)| DraftTarget::Internal { index, address }),
        None,
        Some((req.asset_id.clone(), asset_meta)),
    );
    guard_draft(rt, id);

    // The MINER fee: what the RTM coins leave behind after the change
    // (always ≥ the sized fee — pass A/B guarantee it; an exact-hit or
    // absorbed-surplus case just pays a little more).
    let miner_fee: u64 = rtm_inputs
        .iter()
        .map(|c| c.amount_sat)
        .sum::<u64>()
        .saturating_sub(rtm_change);
    let draft = Draft {
        id,
        inputs: input_views
            .into_iter()
            .map(|(v, asset)| lift(v, true, asset))
            .collect(),
        outputs: output_views
            .into_iter()
            .map(|(v, ours, asset)| lift(v, ours, asset))
            .collect(),
        miner_fee_sats: miner_fee,
        special_fee_sats: None,
        size_bytes: size as u32,
        warnings,
        change_index: rtm_change_index,
        asset_change_index,
    };
    seal(rt, draft)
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
///
/// P6-V36 (finding 027): every named id must be held. When some are and
/// some are not, the refusal names each missing id
/// ([`CoreError::UniqueIdsNotHeld`]); it used to send the ids it found.
/// When no coin covers any named id, the older message stays (V08's
/// golden `asset_unique_by_ids` records it).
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
    let mut missing: BTreeSet<u64> = ids.clone();
    for c in &mine {
        let start = c.unique_id.unwrap_or(0);
        let end = start.saturating_add(u64::try_from(c.unique_count()).unwrap_or(0));
        // The named ids inside the coin's range: a range query, so the work
        // is the named ids, never the size of the coin's range.
        let named = ids.range(start..end).count() as u64;
        if named > 0 {
            // Whole-coin rule: EVERY id the coin holds must be named,
            // or the request would split the coin's range.
            if named != end - start {
                return Err(CoreError::Other(format!(
                    "unique ids refused for {asset_id}: the coin holding {start}-{end} includes ids not named — raptor-lite spends unique coins whole (a range is never split)"
                )));
            }
            // Every id of this coin is named (above), so this walks named
            // ids only.
            for id in start..end {
                missing.remove(&id);
            }
            chosen.push((**c).clone());
        }
    }
    if chosen.is_empty() {
        return Err(CoreError::Other(format!(
            "no coin holdings cover the named unique ids for {asset_id} (held ranges never overlap them)"
        )));
    }
    if !missing.is_empty() {
        return Err(CoreError::UniqueIdsNotHeld {
            ids: missing.into_iter().collect(),
        });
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
    spork22_fees_rt(rt).map(|f| f.futures_fee_rtm)
}

/// P6-AS4 (asset-create spec §2, card A4): the asset fee in whole RTM,
/// beside the futures one and from the same stored spork-22 row and active
/// gate (Core's `getAssetsFees`, the second byte): `0` while the spork is
/// inactive or the byte is 0, `None` with no store or no row (unknown is
/// not zero). No network request, no per-block work: one read-only open
/// per draft and one per confirm.
pub(crate) fn spork22_asset_fee_rt(rt: &CoreRuntime) -> Option<u32> {
    spork22_fees_rt(rt).map(|f| f.asset_fee_rtm)
}

/// The stored spork-22 row decoded under its active gate — shared by the
/// futures and the asset fee reads.
fn spork22_fees_rt(rt: &CoreRuntime) -> Option<rl_spv::sporks::SpecialTxFee> {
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
    Some(rl_spv::sporks::special_fee_when_active(
        value,
        now_unix_secs(),
    ))
}

/// A scratch output/input view assembled before lifting to `ScriptView`
/// (keeps the map closures above short).
pub(crate) struct ScriptViewLike {
    pub(crate) script: Vec<u8>,
    pub(crate) address: Address,
    pub(crate) value: u64,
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

/// P6-X77-f1 (X77 Fable review C1/C2): the send-side read of the saved
/// first-scan flag. This REPLACES the live sync line (`scan_settled`) as
/// the Send / Send-all / redraft / sweep / asset-send gate:
///
/// - absent key (`None`) = allowed — created wallets and every wallet
///   written before this flag existed;
/// - `"1"` = refused with [`CoreError::FirstScanPending`] until the
///   runtime clears it at the settled point (`spv::note_settled`);
/// - `"0"` = allowed (the settled marker, kept so a re-restore into the
///   same file sees a definite state);
/// - anything else is refused like `"1"` (fail closed) until a settled
///   scan clears it the same way; a read error is refused too.
///
/// The live line is kept only for consolidation (X61), which has its own
/// window semantics; the flag is what makes the CLI one-shot, a restart
/// mid-first-scan, a paused scan and the first seconds after a restore
/// all behave the same (C1), and stops a settled wallet from reading
/// "unsettled" on every app start (C2).
pub(crate) fn first_scan_pending(db: &WalletDb) -> Result<bool, CoreError> {
    match db.settings_get(FIRST_SCAN_PENDING_KEY).map_err(core_err)? {
        None => Ok(false),
        Some(v) => Ok(v != "0"),
    }
}

/// P6-F005 (finding 005): the ceiling for a custom fee rate in sat/vB —
/// the GUI form's limit (`rl-gui` caps a custom rate at 1..=1,000
/// sat/vB). Core enforces it too: a request rate, the stored settings
/// row and every frontend pay at most this rate. The presets (1 / 2
/// sat/vB) sit far below it. P6-V06 (finding 068 item 2): the one
/// definition is rl-wallet's `FeeRate::MAX_SAT_PER_VB`; this names it.
pub(crate) const MAX_FEE_RATE_SAT_PER_VB: u32 = FeeRate::MAX_SAT_PER_VB;

/// P6-F005 (finding 005): the ONE rate→[`FeeRate`] conversion on the send
/// path — `draft_send`, `draft_send_max`, `draft_asset_send` and
/// `sweep_imported` each used to repeat the same match verbatim. `0` is
/// below the min relay (the pre-existing refusal), above
/// [`MAX_FEE_RATE_SAT_PER_VB`] is a typed error naming the limit and the
/// unit, `None` falls back to the MINIMUM preset. The ×1,000
/// sat/vB→sat/kB boundary happens here and only here. `set_settings`
/// validates the stored rate through the same rule.
pub(crate) fn fee_rate_from_sats_per_vb(sat_vb: Option<u32>) -> Result<FeeRate, CoreError> {
    // P6-V06 (finding 068 item 2): every number in these texts comes from
    // the one definition in rl-wallet — none is written here. P6-V06-F2:
    // the limits keep their thousands separator ("1,000"), as before V06.
    use crate::amount::group_digits;
    let [minimum, priority] = crate::api::FEE_PRESETS_SAT_PER_VB;
    match sat_vb {
        Some(v) if v < FeeRate::MIN_SAT_PER_VB => Err(CoreError::Other(format!(
            "fee rate {v} sat/vB is below the min relay ({} sat/vB = {} sat/kB)",
            group_digits(u64::from(FeeRate::MIN_SAT_PER_VB)),
            group_digits(FeeRate::MIN_RELAY)
        ))),
        Some(v) if v > MAX_FEE_RATE_SAT_PER_VB => Err(CoreError::Other(format!(
            "fee rate {v} sat/vB is above the max of {} sat/vB (the GUI form's limit); the \
             presets are minimum {minimum}, priority {priority} sat/vB",
            group_digits(u64::from(MAX_FEE_RATE_SAT_PER_VB))
        ))),
        Some(v) => FeeRate::custom((v as u64).saturating_mul(1_000))
            .map_err(|e| CoreError::Other(e.to_string())),
        None => Ok(FeeRate::MINIMUM),
    }
}

fn core_err(e: rl_store::StoreError) -> CoreError {
    use crate::core::map_store;
    map_store(e)
}

/// B2 selection error → frozen `CoreError` (the insufficient-funds pair is
/// the dedicated variant; everything else is user-safe text).
pub(crate) fn map_select(e: coinselect::SelectError) -> CoreError {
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
pub(crate) fn map_build(e: BuildError) -> CoreError {
    CoreError::Other(e.to_string())
}

/// The P2PKH `scriptPubKey` for an address (25 bytes). v0 builds P2PKH
/// payments only (RTM is No-SegWit, ADR-0004).
pub(crate) fn p2pkh_script(addr: &Address) -> Result<Vec<u8>, CoreError> {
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
pub(crate) fn keymap(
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
            // P6-X62 (X17-R item 8): a stored row at or past the derivation
            // cap is a changed file; before, the map derived every address
            // up to it (a hang, then out of memory, at every draft).
            if m >= i64::from(MAX_DERIVATION_INDEX) {
                return Err(CoreError::WalletFileChanged);
            }
            // Empty chain (m == -1): scan 0..SCAN_GAP; else 0..=stored max + gap,
            // never past the cap (P6-X62; real wallets sit far below it).
            let top = ((if m < 0 { 0 } else { m + 1 }) as u64 + SCAN_GAP as u64)
                .min(u64::from(MAX_DERIVATION_INDEX));
            for idx in 0..top {
                let addr = match via_index {
                    Some(wo) => wo
                        .address(internal, idx as u32, &rt.params)
                        .map_err(crate::core::map_key)?,
                    None => kc
                        .address(ACCOUNT, internal, idx as u32, &rt.params)
                        .map_err(crate::core::map_key)?,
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

/// Bytes per input a real signature may be shorter than the size
/// estimate's (72-byte signature push): the fee ceiling allows them, so a
/// short signature never refuses a valid draft (P6-V32; the V03 review's
/// false refusal at 1,000 sat/vB).
const SHORT_SIG_SLACK: usize = 3;

/// The start of every draft-mismatch refusal (P6-V32, finding 071).
pub(crate) const DRAFT_MISMATCH: &str = "the signed transaction did not match its draft";

/// A draft-mismatch refusal naming what differed.
pub(crate) fn mismatch(detail: impl std::fmt::Display) -> CoreError {
    CoreError::Other(format!("{DRAFT_MISMATCH}: {detail}; nothing was sent"))
}

/// P6-V32 (finding 071; P6-V03, finding 025): the last check on a SIGNED
/// transaction before anything is persisted or broadcast — every send
/// path runs it (`prepare_confirm`; input consolidation, finding 039, runs
/// it on each transaction of a plan). `spent` is each coin of the draft
/// (its outpoint and its RTM value), in input order, read from the ledger
/// (an asset coin carries 0). Refuses:
/// - a real serialized size of 100,000 bytes or more (Core's
///   `MAX_STANDARD_TX_SIZE`) → [`CoreError::TxTooLarge`];
/// - a miner fee (`inputs − outputs − special fee`) below the 1 sat/byte
///   relay floor on the REAL size (Core: `fee < minRelayTxFee.GetFee(size)`),
///   or outputs that exceed the inputs;
/// - a miner fee above the 1,000 sat/vB ceiling: the ceiling rate on the
///   larger of the draft's own size estimate and the real size plus 3 bytes
///   per input (a signature may be shorter than the estimate's 72 bytes),
///   plus one change output and dust — the most a dropped sub-dust change
///   adds. So a short signature never trips it;
/// - and, as a draft mismatch ([`DRAFT_MISMATCH`]): an input that is not
///   the draft's coin at that position (P6-V33-R: the fee is computed
///   from `spent`, so each value must belong to the outpoint really
///   spent); a miner fee that is not EXACTLY the draft's; outputs (script
///   and value, in order — the recipients and the change) that differ
///   from the draft's; an RTM
///   output below dust (546 sat) other than an asset output (which must
///   carry 0) or a future's locked output; a future whose special fee is
///   not the draft's, or a special transaction where the draft shows none;
///   a future that locks any output but the payment (`lockOutputIndex`
///   must be 0) or whose triggers are not the ones the draft was built
///   with (P6-V32-F1, V33-R item D3).
///
/// Fee refusals keep V03's "fee check failed" wording; a size refusal is
/// the typed `TxTooLarge`; everything else is `Other`, starting with
/// [`DRAFT_MISMATCH`].
pub(crate) fn check_against_draft(
    tx: &RawTx,
    spent: &[(OutPoint, u64)],
    reviewed: &Reviewed,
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
    if spent.len() != tx.inputs.len() {
        return Err(mismatch(format!(
            "{} spent coins for {} inputs",
            spent.len(),
            tx.inputs.len()
        )));
    }
    // P6-V33-R: the inputs are exactly the draft's coins, in order. The
    // fee below is computed from `spent`, so each value must belong to the
    // outpoint the signed transaction really spends.
    if let Some(i) = tx
        .inputs
        .iter()
        .zip(spent)
        .position(|(input, (coin, _))| input.prev_out != *coin)
    {
        return Err(mismatch(format!("input {i} is not the draft's coin")));
    }
    // The special fee the SIGNED transaction carries, and a future's locked
    // output (exempt from the dust rule).
    let (special_fee, locked) = match reviewed.special_fee_sats {
        None => {
            if tx.tx_type != TxType::Normal.to_u8() as u16 || !tx.extra_payload.is_empty() {
                return Err(mismatch(
                    "a special transaction where the draft shows a plain send",
                ));
            }
            (0, None)
        }
        // P6-AS4 (card A4): an asset create carries its fee in the type-8
        // payload; the payload is the reviewed one, field for field.
        Some(sf) if reviewed.asset_create.is_some() => {
            crate::asset_issue::check_reviewed_payload(tx, sf, reviewed.asset_create.as_ref())?;
            (sf, None)
        }
        // P6-AS5 (card A5): an asset mint carries its fee in the type-10
        // payload, which names the reviewed asset over the signed inputs.
        // The asset output and the change are bound below like any output.
        Some(sf) if reviewed.asset_mint.is_some() => {
            crate::asset_issue::check_reviewed_mint(tx, sf, reviewed.asset_mint.as_deref())?;
            (sf, None)
        }
        Some(sf) => {
            if tx.tx_type != TxType::Future.to_u8() as u16 {
                return Err(mismatch(
                    "the draft shows a future, the transaction is not one",
                ));
            }
            let mut payload = Decoder::new(&tx.extra_payload);
            let ft = FutureTx::decode(&mut payload)
                .map_err(|err| mismatch(format!("the future payload does not decode: {err}")))?;
            // P6-X28 (a1F F6 / a1N F4): the payload is exactly one future;
            // bytes behind it were never reviewed.
            if !payload.is_finished() {
                return Err(mismatch("bytes after the future payload"));
            }
            let carried = u64::from(ft.fee).saturating_mul(COIN);
            if carried != sf {
                return Err(mismatch(format!(
                    "a special fee of {carried} sats where the draft shows {sf}"
                )));
            }
            // P6-V32-F1 (V33-R item D3): the future locks the payment
            // (output 0, built first by every future path), never the
            // change, and with the triggers the draft was built with.
            if ft.lock_output_index != 0 {
                return Err(mismatch(format!(
                    "the future locks output {}, not the payment (output 0)",
                    ft.lock_output_index
                )));
            }
            // P6-X01 (closing-review finding 113): the WHOLE payload is
            // the one the builder writes for this draft. No draft can ask
            // for a destination-updatable or external-payee future (the
            // draft step refuses the flag, the builder hardcodes the rest),
            // so every field but the fee and the triggers has one allowed
            // value — compared as a struct, so a field added later cannot
            // be skipped. The fee and the triggers are compared with the
            // draft above and below (their own messages).
            let expected = FutureTx {
                version: 1,
                maturity: ft.maturity,
                lock_time: ft.lock_time,
                lock_output_index: 0,
                fee: ft.fee,
                updatable_by_destination: false,
                ex_chain_type: 0,
                external_payout_script: Vec::new(),
                external_txid: rl_primitives::tx::Txid::ZERO,
                external_confirmations: 0,
                inputs_hash: rl_primitives::tx::inputs_hash(&tx.inputs),
            };
            if ft != expected {
                return Err(mismatch(
                    "the future payload is not the plain same-chain future the draft shows \
                     (destination-updatable flag, external payee fields, version or inputs hash)",
                ));
            }
            match reviewed.future_triggers {
                Some((maturity, lock_time))
                    if ft.maturity == maturity && ft.lock_time == lock_time => {}
                Some((maturity, lock_time)) => {
                    return Err(mismatch(format!(
                        "the future's triggers (maturity {}, lock time {}) are not the draft's ({maturity}, {lock_time})",
                        ft.maturity, ft.lock_time
                    )));
                }
                None => {
                    return Err(mismatch("the draft shows a future but no triggers"));
                }
            }
            (sf, Some(0))
        }
    };
    let inputs = spent
        .iter()
        .try_fold(0u64, |a, (_, v)| a.checked_add(*v))
        .ok_or_else(|| mismatch("the spent coins overflow"))?;
    let outputs = tx
        .outputs
        .iter()
        .try_fold(0u64, |a, o| a.checked_add(o.value))
        .ok_or_else(|| mismatch("the outputs overflow"))?;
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
    let sized = reviewed
        .size_bytes
        .max(size.saturating_add(tx.inputs.len().saturating_mul(SHORT_SIG_SLACK)));
    let ceiling = (sized.saturating_add(coinselect::OUTPUT_SIZE_P2PKH) as u64)
        .saturating_mul(u64::from(MAX_FEE_RATE_SAT_PER_VB))
        .saturating_add(coinselect::DUST_P2PKH);
    if fee > ceiling {
        return Err(CoreError::Other(format!(
            "fee check failed: the signed transaction pays {fee} sats for {size} bytes, above the 1,000 sat per byte ceiling; nothing was sent"
        )));
    }
    if fee != reviewed.miner_fee_sats {
        return Err(mismatch(format!(
            "a miner fee of {fee} sats where the draft shows {}",
            reviewed.miner_fee_sats
        )));
    }
    if tx.outputs.len() != reviewed.outputs.len() {
        return Err(mismatch(format!(
            "{} outputs where the draft shows {}",
            tx.outputs.len(),
            reviewed.outputs.len()
        )));
    }
    for (i, (out, (script, value))) in tx.outputs.iter().zip(&reviewed.outputs).enumerate() {
        if out.script != *script || Some(out.value) != *value {
            return Err(mismatch(format!("output {i} differs from the draft")));
        }
        if Script::new(out.script.clone()).is_asset_script() {
            if out.value != 0 {
                return Err(mismatch(format!(
                    "asset output {i} carries {} sats (must be 0)",
                    out.value
                )));
            }
        } else if locked != Some(i) && out.value < coinselect::DUST_P2PKH {
            return Err(mismatch(format!(
                "output {i} pays {} sats, below the {} sat dust threshold",
                out.value,
                coinselect::DUST_P2PKH
            )));
        }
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
    // P6-V33 (addition G): a draft whose confirm is already in flight is
    // not a draft any more — and its entry (the hold) stays where it is.
    if rt.drafts.get(&draft).is_some_and(|d| d.confirming) {
        return Err(CoreError::UnknownDraft);
    }
    let stored = rt.drafts.remove(&draft).ok_or(CoreError::UnknownDraft)?;
    // P6-V33 (addition G): a coin a confirm in flight spends is held until
    // that broadcast returns (its own-broadcast hold lands only then). The
    // draft is already removed: like a stale draft, a refusal drops it —
    // before anything is signed.
    let held = rt.drafts.values().filter(|d| d.confirming).any(|d| {
        d.inputs
            .iter()
            .any(|h| stored.inputs.iter().any(|i| i.outpoint == h.outpoint))
    });
    if held {
        return Err(CoreError::Other(
            "draft is stale: an input is held by another send".into(),
        ));
    }
    // P6-V24a (consolidation spec §3.4): a coin an input consolidation
    // holds is stale for a draft made before the consolidation took it.
    let reserved = rt.consolidation.reserved();
    if stored.inputs.iter().any(|i| reserved.contains(&i.outpoint)) {
        return Err(CoreError::Other("draft is stale: inputs changed".into()));
    }
    // Fable F13 staleness re-check, BEFORE signing: re-read the ledger on
    // the same WAL file (read-only open; the handle is dropped before any
    // write path, as in `draft_send`). `selectable_utxos` is the exact
    // filter the draft was built from: a coin a later tx holds is an
    // orphan to consensus, a foreign pending coin is one peer's word, an
    // own unmined broadcast's hold marks its inputs spent.
    let db = wallet_db(rt)?;
    let (selectable, tip) = selectable_with_tip(db, rt.params)?;
    // P6-X88: a smartnode collateral locked after the draft was made is
    // never signed (the draft is already removed, as for a stale one).
    if let Some(outpoint) = crate::collateral::first_locked(
        &selectable,
        stored.inputs.iter().map(|i| i.outpoint),
        db,
        &rt.params,
        tip,
    ) {
        return Err(CoreError::CollateralLocked { outpoint });
    }
    // P6-V32 (finding 071): the RTM value of every spent coin, read from
    // the ledger row (an asset coin carries 0 RTM by rule), not from the
    // stored draft — the last check computes the real fee from these.
    let mut spent: Vec<(OutPoint, u64)> = Vec::with_capacity(stored.inputs.len());
    for input in &stored.inputs {
        // P6-V03 (finding 030 item 1): the same coin rules the draft used.
        // `selectable_utxos` keeps immature, frozen and asset rows, so each
        // matched row must still pass `Coin::is_spendable` — an asset input
        // `AssetCoin::is_selectable`, and only in an asset draft.
        let row = selectable
            .iter()
            .find(|v| v.txid == input.outpoint.txid && v.vout == input.outpoint.vout);
        let value = row.map_or(0, |v| {
            if v.flags & FLAG_ASSET != 0 {
                0
            } else {
                v.amount_sat
            }
        });
        spent.push((input.outpoint, value));
        let live = row.is_some_and(|v| {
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
    // P6-X78: a send the network refused since the draft was made binds it
    // too — the draft must spend a coin of every live refused send the
    // ledger still offers (the coins a draft may select: these rows
    // without the consolidation's), else it is stale like any draft whose
    // coins changed.
    if stored.guarded {
        let offered: Vec<Coin> = selectable
            .iter()
            .filter(|v| {
                !reserved.contains(&OutPoint {
                    txid: v.txid,
                    vout: v.vout,
                })
            })
            .map(Coin::from)
            .collect();
        let refused = crate::refused_sends::groups(rt, db, &offered)?;
        let spends: Vec<OutPoint> = stored.inputs.iter().map(|i| i.outpoint).collect();
        if !crate::refused_sends::covers(&spends, &refused) {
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
    // P6-V32 (finding 071): what the user reviewed. P6-V32-F1 (V33-R item
    // D2): before signing, the change is proven to be the wallet's — the
    // key at the destination's index gives its address, and every change
    // output pays that key. The draft is already removed: a refusal drops
    // it, writes no address row and broadcasts nothing.
    let reviewed = stored
        .reviewed
        .as_ref()
        .ok_or_else(|| mismatch("the draft has no reviewed copy"))?;
    check_change(rt, stored.dest.as_ref(), reviewed)?;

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
    // all run there; PLAN §6.8). P6-AS4 (card A4): an asset create re-reads
    // the spork-22 fee (a different value refuses, S-R4), signs through
    // A3's `build_new_asset_with` and runs `verify_new_asset` (the owner-key
    // check, S-R7) before the common checks below. P6-AS5 (card A5): an
    // asset mint re-reads the fee (S-R4) and the mint count, signs through
    // A3's `build_mint_with` (the owner key signs over the supply count)
    // and runs `verify_mint`.
    let signed = if let Some(op) = &stored.issue {
        crate::asset_issue::sign_create(
            op,
            spork22_asset_fee_rt(rt),
            &stored.inputs,
            &stored.outputs,
            &prevouts,
            keychain,
            imported,
        )?
    } else if let Some(op) = &stored.mint {
        crate::asset_issue::sign_mint(rt, op, &stored.inputs, &stored.outputs, &prevouts)?
    } else {
        match (&stored.future, &stored.asset) {
            (Some(fp), _) => builder::build_future_with(
                &stored.inputs,
                &stored.outputs,
                0,
                fp,
                keychain,
                imported,
            ),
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
            (None, None) => {
                builder::build_with(&stored.inputs, &stored.outputs, keychain, imported)
            }
        }
        .map_err(map_build)?
    };
    // Re-parse + re-verify guard (B3-1): a tx that does not round-trip or
    // whose signatures do not check fails here, before broadcast.
    builder::verify_signed(&signed.tx, &prevouts).map_err(map_build)?;
    // P6-V03 (finding 025): the last check — the signed transaction's real
    // size and miner fee — before anything is persisted or broadcast ...
    // P6-V32 (finding 071): ... and against the draft the user reviewed
    // (fee exact, outputs exact, dust, the future's special fee, lock
    // index and triggers). The draft is already removed: a refusal drops
    // it.
    check_against_draft(&signed.tx, &spent, reviewed)?;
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
    // P6-AS7 (A7 review C1): the same for a mint that pays one of this
    // wallet's own addresses: without a row the minted units would never
    // show.
    if let Some((internal, index, address)) =
        stored.mint.as_ref().and_then(|m| m.target_row.as_ref())
    {
        let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
        let (chain, side) = if *internal {
            (crate::wallet_runtime::CHAIN_INTERNAL, "internal")
        } else {
            (crate::wallet_runtime::CHAIN_EXTERNAL, "external")
        };
        persist_derived_target(db, chain, side, *index, address)?;
        rt.gap.mark_used(*internal, *index);
    }
    // P6-V33 (addition G): hold the inputs (and the change index) BEFORE
    // the runtime lock is released — the entry goes back as `confirming`
    // until `Core::confirm` sees the broadcast return.
    rt.drafts.insert(
        draft,
        StoredDraft {
            confirming: true,
            created_at: now_unix_secs(),
            ..stored
        },
    );
    Ok(signed.tx)
}

/// P6-V06: the refusal when a refused send's coins are not all still
/// offered by the ledger — the re-draft never substitutes a coin.
const REDRAFT_COINS_GONE: &str = "the refused send's coins are no longer all available, so it cannot be sent again over the same coins";

/// P6-V06 (finding 004, Michael 11-22): the broadcast of `draft` returned.
/// When the network refused it for its fee
/// (`BroadcastRejected` with its `fee` flag set, wire code 0x42, P6-X83) and it was a plain fixed-amount
/// send, remember its inputs and request for ONE [`redraft_at_priority`];
/// any other outcome clears the slot. Called by
/// `Core::confirm`/`confirm_unlocked` BEFORE [`release_confirmed`], while
/// the in-flight entry still holds the inputs. Releases nothing itself.
pub(crate) fn note_refusal(
    rt: &mut CoreRuntime,
    draft: DraftId,
    sent: &Result<rl_primitives::tx::Txid, CoreError>,
) {
    // P6-X78: a refusal binds every send of the next 48 h to its coins.
    crate::refused_sends::note(rt, draft, sent);
    let refused = match sent {
        Err(CoreError::BroadcastRejected { fee: true, .. }) => rt
            .drafts
            .get(&draft)
            .filter(|d| d.confirming)
            .and_then(|d| {
                d.resend.clone().map(|resend| Refused {
                    inputs: d.inputs.iter().map(|i| i.outpoint).collect(),
                    resend,
                })
            }),
        _ => None,
    };
    rt.refused_for_fee = refused.map(|r| (draft, r));
}

/// P6-V06 (finding 004, Michael 11-22): "Send again at Priority (2
/// sat/vB)". Re-drafts the send the network refused for its fee
/// (`refused`, remembered by [`note_refusal`]) at the Priority preset over
/// EXACTLY the refused transaction's inputs, in the same order — same
/// recipient, same amount, same label; only the fee and the change move.
/// The result is an ordinary draft: nothing is signed or sent until the
/// user reviews it and confirms (`prepare_confirm` re-checks every hold
/// then).
///
/// Single use: the remembered refusal is taken whatever the outcome.
/// Refused (`UnknownDraft` for no or another remembered refusal; a typed
/// `Other` otherwise) when the refused send already paid Priority or more,
/// when a send in flight holds any of its inputs (P6-V33's hold — never
/// released here), or when any input is no longer offered by the ledger
/// (spent, gone, held by an input consolidation). No hold is released or
/// widened: the refused send's own in-flight hold was dropped by
/// [`release_confirmed`] when its broadcast returned, as for every failed
/// send.
pub(crate) fn redraft_at_priority(
    rt: &mut CoreRuntime,
    refused: DraftId,
) -> Result<Draft, CoreError> {
    // P6-X77-f1 (C4): the first-scan guard BEFORE `refused_for_fee.take()`
    // — a refused redraft must not consume the single-use remembered
    // entry, or the next attempt would see `UnknownDraft` and the
    // "send again at Priority" offer would be lost.
    let db = wallet_db(rt)?;
    if first_scan_pending(db)? {
        return Err(CoreError::FirstScanPending);
    }
    let Some((id, r)) = rt.refused_for_fee.take() else {
        return Err(CoreError::UnknownDraft);
    };
    if id != refused {
        return Err(CoreError::UnknownDraft);
    }
    if r.resend.rate >= FeeRate::PRIORITY {
        return Err(CoreError::Other(
            "the refused send already paid the Priority rate or more".into(),
        ));
    }
    let held = rt
        .drafts
        .values()
        .any(|d| d.confirming && d.inputs.iter().any(|i| r.inputs.contains(&i.outpoint)));
    if held {
        return Err(CoreError::Other(REDRAFT_COINS_GONE.into()));
    }
    let [_, priority] = crate::api::FEE_PRESETS_SAT_PER_VB;
    let req = SendRequest {
        to: r.resend.to,
        amount: SendAmount::Sats(r.resend.amount_sat),
        label: r.resend.label,
        fee_rate_sats_per_vb: Some(priority),
        future: None,
    };
    draft_send_from(rt, &req, Some(&r.inputs))
}

/// P6-V33 (addition G): the broadcast of `draft` returned (sent or failed):
/// drop its in-flight entry, releasing the hold on its inputs and change
/// index. After a success the own-broadcast record holds both (the inputs
/// spent, the change address paid); after a failure the coins are free
/// again and the next send reuses the unpaid change address (finding 073).
pub(crate) fn release_confirmed(rt: &mut CoreRuntime, draft: DraftId) {
    if rt.drafts.get(&draft).is_some_and(|d| d.confirming) {
        rt.drafts.remove(&draft);
    }
}

/// Persist a derived destination index (P3-B4-11 item 3): the `addresses`
/// row plus the per-chain counter, both before the broadcast.
///
/// P6-V33 (finding 073): the counter only moves forward —
/// `max(stored, index + 1)`, so confirming an older draft after a newer one
/// never lowers it — and the row and the counter commit in ONE database
/// transaction.
fn persist_derived_target(
    db: &WalletDb,
    chain: i64,
    counter_name: &str,
    index: u32,
    address: &str,
) -> Result<(), CoreError> {
    let txn = db
        .conn()
        .unchecked_transaction()
        .map_err(|e| CoreError::Io(e.to_string()))?;
    txn.execute(
            "INSERT OR IGNORE INTO addresses\n             (account, chain, derivation_index, address)\n             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![ACCOUNT as i64, chain, index as i64, address],
        )
        .map_err(|e| CoreError::Io(e.to_string()))?;
    let key = format!("counter/{ACCOUNT}/{counter_name}");
    // An unparseable stored value counts as 0 (never a panic, rule 5).
    let stored = db
        .settings_get(&key)
        .map_err(core_err)?
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let next = std::cmp::max(stored, index.saturating_add(1));
    db.settings_set(&key, &next.to_string()).map_err(core_err)?;
    txn.commit().map_err(|e| CoreError::Io(e.to_string()))?;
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
/// are left in place and named in the draft's warnings. Addendum-1 F
/// (P6-V37): so is a coin worth no more than the fee of its own input,
/// counted in one note (`leave_too_small`).
pub(crate) fn sweep_imported(rt: &mut CoreRuntime, to_internal: bool) -> Result<Draft, CoreError> {
    // Fable F13: release the target indexes held by expired drafts
    // before reserving a fresh one (an expired draft never signs, so its
    // index is free again) — same order as `draft_send`.
    purge_expired_drafts(rt);
    let keychain = rt.keychain.as_ref();
    require_keys(rt)?;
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
    let db = wallet_db(rt)?;
    // P6-X77-f1 (C3): the same first-scan guard as `draft_send` — a sweep
    // built on a coin list the first scan can still change is a sweep of
    // nothing.
    if first_scan_pending(db)? {
        return Err(CoreError::FirstScanPending);
    }

    // 1. Coins: the ledger's selectable utxos (`DraftContext`).
    let ctx = DraftContext::load(rt, db)?;

    // 2. Which coins are imported: address → the key's hash160. P4F-4: the
    //    hash is over the key's IMPORTED serialization (33 or 65 bytes) — an
    //    uncompressed key's coins live on that form's address; the form
    //    also sizes the input (`DraftContext::coin`: a 65-byte key push is
    //    180 B, not 148).
    let mut imported_pkh: HashMap<String, Hash160> = HashMap::new();
    for k in acc.keys() {
        let addr = k
            .address(&rt.params)
            .map_err(|e| CoreError::Other(e.to_string()))?;
        imported_pkh.insert(addr, Hash160::of(&k.public_key_bytes()));
    }
    let mut coins: Vec<Coin> = Vec::new();
    // Skipped (unspendable) imported coins, named for the draft's warnings
    // (finding 029).
    let mut skipped: Vec<String> = Vec::new();
    for v in &ctx.views {
        if !imported_pkh.contains_key(&v.address) {
            continue;
        }
        let coin = ctx.coin(v);
        if !coin.is_spendable() {
            skipped.push(sweep_skip_note(coin.flags, &v.address));
            continue;
        }
        coins.push(coin);
    }
    // P6-X88: a locked smartnode collateral on an imported address stays
    // where it is; the sweep says so in one line.
    let locked_here: Vec<&UtxoView> = ctx
        .locked
        .iter()
        .filter(|v| imported_pkh.contains_key(&v.address))
        .collect();
    skipped.extend(crate::collateral::left_out_line(&locked_here));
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

    // 3. Fee rate (sat/vB): settings > the preset default (no request
    //    here); the ceiling applies to a stored rate too (P6-F005).
    //    Addendum-1 F: the coins worth no more than their own input fee
    //    are left, counted.
    let rate = resolve_rate(db, None)?;
    let too_small = leave_too_small(&mut coins, rate, &[]);

    // 4. Size/fee/target: one payment output, no change, each input at its
    //    real size (P4F-4). P6-V03 (finding 026): refused over the standard
    //    size limit — never a partial sweep.
    let total: u64 = coins.iter().map(|c| c.amount_sat).sum();
    let size = exact_size(&coins)?;
    let (fee, target_value) = exact_output(total, size, rate, "sweep")?;

    // 5. Target: the first unused derived index on the requested chain,
    //    reserved per draft in memory (Fable F13), as change is.
    let chain = if to_internal {
        DerivedChain::Internal
    } else {
        DerivedChain::External
    };
    let target_index = reserve_index(rt, db, chain)?;
    let pk = kc
        .pubkey_at(ACCOUNT, to_internal, target_index)
        .map_err(|e| CoreError::Other(e.to_string()))?;
    let target_addr = Address::p2pkh(Hash160::of(&pk.serialize()));

    // 6. Inputs: every imported coin, in ledger order, each signed by its
    //    imported key.
    let (inputs, input_views) = match_inputs(
        &ctx,
        &rt.params,
        coins.iter().map(wanted),
        "selected coin missing from the ledger",
        &|a| imported_pkh.get(a).map(|pkh| KeySource::Imported(*pkh)),
    )?;

    // 7. Store the draft and shape the frozen `Draft`.
    let target_script = p2pkh_script(&target_addr)?;
    let address = target_addr.display(&rt.params);
    let dest = if to_internal {
        DraftTarget::Internal {
            index: target_index,
            address,
        }
    } else {
        DraftTarget::External {
            index: target_index,
            address,
        }
    };
    let id = store_draft(
        rt,
        inputs,
        vec![TxOut {
            value: target_value,
            script: target_script.clone(),
        }],
        Some(dest),
        None,
        None,
    );

    let draft = Draft {
        id,
        inputs: input_views
            .into_iter()
            .map(|v| lift(v, true, None))
            .collect(),
        outputs: vec![crate::api::ScriptView {
            script: target_script,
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
            // left in place (exclusion flags), alongside the move note;
            // Addendum-1 F: and how many were too small to move.
            let mut warnings = skipped;
            warnings.extend(too_small);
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
    };
    seal(rt, draft)
}

/// P6-X81 (dust): sweep ONE dust coin alone — that single coin by itself
/// through the normal send review (the returned [`Draft`] shows the fee),
/// never mixed with other coins. The coin is read from the ledger by
/// outpoint: a frozen coin is not in `selectable_utxos`, and this path
/// spends it on purpose. It must be a plain RTM coin of this wallet
/// (no asset / future-lock / immature flag), instant-locked or confirmed
/// — a pending one might never confirm — and neither spent nor held by a
/// running consolidation.
///
/// The move goes to the first unused derived index on the requested chain
/// (as [`sweep_imported`]): `to_internal` = the internal (change) chain,
/// else a fresh external (receive) address. A WIF-only wallet refuses —
/// there is no derived address to move into. The size and fee rules are
/// the send rules: [`exact_output`] refuses a move whose fee eats the
/// coin and a sub-dust result — the review showing the fee.
pub(crate) fn sweep_one_dust(
    rt: &mut CoreRuntime,
    txid: &Txid,
    vout: u32,
    to_internal: bool,
) -> Result<Draft, CoreError> {
    // Fable F13: release the target indexes held by expired drafts
    // before reserving a fresh one — same order as `draft_send`.
    purge_expired_drafts(rt);
    let keychain = rt.keychain.as_ref();
    require_keys(rt)?;
    let kc = match keychain {
        Some(kc) => kc,
        None => {
            return Err(CoreError::Other(
                "sweep refuses on a WIF-only wallet: there is no HD account to sweep into — \
                 the dust coin has nowhere derived to go (PLAN §6.1). Restore a wallet \
                 with a mnemonic first"
                    .into(),
            ));
        }
    };
    let db = wallet_db(rt)?;
    // P6-X77-f1 (C3): the same first-scan guard as `draft_send`.
    if first_scan_pending(db)? {
        return Err(CoreError::FirstScanPending);
    }

    // 1. The one coin, straight from the ledger (frozen coins are not in
    //    `selectable_utxos`; this path spends it on purpose).
    let ledger = Ledger::open_read_only(db.path(), rt.params)
        .map_err(|e: LedgerError| CoreError::Other(format!("ledger open: {e}")))?;
    let view = ledger
        .utxos()
        .map_err(|e: LedgerError| CoreError::Other(format!("utxos: {e}")))?
        .into_iter()
        .find(|v| v.txid == *txid && v.vout == vout)
        .ok_or_else(|| {
            CoreError::Other(format!("Unknown coin {}:{vout}", txid.to_display_hex()))
        })?;
    if view.spent_by.is_some() {
        return Err(CoreError::Other(
            "The coin is already spent — it cannot be swept.".into(),
        ));
    }
    if rt
        .consolidation
        .reserved()
        .contains(&OutPoint { txid: *txid, vout })
    {
        return Err(CoreError::Other(
            "The coin is held by a running consolidation.".into(),
        ));
    }
    match view.flags
        & (rl_wallet::ledger::FLAG_ASSET
            | rl_wallet::ledger::FLAG_FUTURE_LOCKED
            | rl_wallet::ledger::FLAG_IMMATURE)
    {
        rl_wallet::ledger::FLAG_ASSET => {
            return Err(CoreError::Other(
                "The coin is an asset transfer — send it with an asset send, not a dust sweep."
                    .into(),
            ));
        }
        rl_wallet::ledger::FLAG_IMMATURE => {
            return Err(CoreError::Other(
                "The coin is immature — it must mature before it can be swept.".into(),
            ));
        }
        rl_wallet::ledger::FLAG_FUTURE_LOCKED => {
            return Err(CoreError::Other(
                "The coin is future-locked — it can be swept once the lock matures.".into(),
            ));
        }
        _ => {}
    }
    if !matches!(
        view.status,
        rl_wallet::ledger::TxStatus::Instant
            | rl_wallet::ledger::TxStatus::Confirmed
            | rl_wallet::ledger::TxStatus::Final
    ) {
        return Err(CoreError::Other(
            "The coin is not confirmed yet — it cannot be swept.".into(),
        ));
    }

    // 2. One-coin context: the selectable views plus this row —
    //    `match_inputs` looks the row up in the context, and the input
    //    size is 180 only on an uncompressed imported key's address.
    let mut ctx = DraftContext::load(rt, db)?;
    if ctx.view(&OutPoint { txid: *txid, vout }).is_none() {
        ctx.views.push(view.clone());
    }
    let coin = ctx.coin(&view);

    // 3. Fee rate (sat/vB): settings > the preset default; the ceiling
    //    applies to a stored rate too (P6-F005).
    let rate = resolve_rate(db, None)?;

    // 4. Size/fee: one input into one payment output, no change. The fee
    //    the review shows is computed at the wallet's rate; a coin whose
    //    fee would eat it (or leave a sub-dust output) refuses here.
    let total = coin.amount_sat;
    let size = exact_size(std::slice::from_ref(&coin))?;
    let (fee, target_value) = exact_output(total, size, rate, "the dust sweep")?;

    // 5. Target: the first unused derived index on the requested chain,
    //    reserved per draft in memory (Fable F13), as change is.
    let chain = if to_internal {
        DerivedChain::Internal
    } else {
        DerivedChain::External
    };
    let target_index = reserve_index(rt, db, chain)?;
    let pk = kc
        .pubkey_at(ACCOUNT, to_internal, target_index)
        .map_err(|e| CoreError::Other(e.to_string()))?;
    let target_addr = Address::p2pkh(Hash160::of(&pk.serialize()));

    // 6. Input: the one coin, matched to its key (derived or imported).
    let keys = keymap(keychain, rt)?;
    let (inputs, input_views) = match_inputs(
        &ctx,
        &rt.params,
        std::iter::once(wanted(&coin)),
        "selected coin missing from the ledger",
        &|a| keys.get(a).cloned(),
    )?;

    // 7. Store the draft and shape the frozen `Draft`.
    let target_script = p2pkh_script(&target_addr)?;
    let address = target_addr.display(&rt.params);
    let dest = if to_internal {
        DraftTarget::Internal {
            index: target_index,
            address,
        }
    } else {
        DraftTarget::External {
            index: target_index,
            address,
        }
    };
    let id = store_draft(
        rt,
        inputs,
        vec![TxOut {
            value: target_value,
            script: target_script.clone(),
        }],
        Some(dest),
        None,
        None,
    );

    let draft = Draft {
        id,
        inputs: input_views
            .into_iter()
            .map(|v| lift(v, true, None))
            .collect(),
        outputs: vec![crate::api::ScriptView {
            script: target_script,
            address: Some(target_addr),
            value_sats: Some(target_value),
            is_ours: true, // the target is one of our own derived addresses
            asset: None,
        }],
        miner_fee_sats: fee,
        special_fee_sats: None,
        size_bytes: size as u32,
        warnings: vec![format!(
            "sweep: moving 1 dust coin into a fresh {} address (offer-only, PLAN §6.1)",
            if to_internal { "internal" } else { "receive" }
        )],
        // The sweep's single output is the payment itself — no change.
        change_index: None,
        asset_change_index: None,
    };
    seal(rt, draft)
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
// P6-G07: the tests hold the crate-wide test guard across awaits on purpose
// (one runtime per process, so they run one at a time).
#[allow(clippy::await_holding_lock)]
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
            let _g = crate::core::test_guard();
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

        pub(super) fn ledger_path(data_dir: &std::path::Path) -> PathBuf {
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
        pub(super) fn feed_mined_funding(
            data_dir: &std::path::Path,
            addr: &Address,
            amount_sats: u64,
        ) {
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
        pub(super) async fn start_unlocked(tag: &str) -> (Core, PathBuf) {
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

        pub(super) fn foreign_addr() -> Address {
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
            let _g = crate::core::test_guard();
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
            let _g = crate::core::test_guard();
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
        pub(super) struct CountingBroadcaster(pub(super) std::sync::Mutex<usize>);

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
            let _g = crate::core::test_guard();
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
            let _g = crate::core::test_guard();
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
        use rl_wallet::ledger::{FLAG_ASSET, FLAG_FUTURE_LOCKED, TxStatus};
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
        pub(super) const FUNGIBLE_ID: &str =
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
        pub(super) async fn start_unlocked(tag: &str) -> (Core, PathBuf) {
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
        pub(super) fn cache_row(dir: &Path, asset_id: &str, source: MetaSource) {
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
        pub(super) fn feed_mined_tx(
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

        /// P6-V36 (finding 027): named ids the wallet does not hold are
        /// refused, and the error names every one of them. The old
        /// selection dropped them and sent the ids it found.
        #[test]
        fn unique_by_ids_names_every_id_not_held() {
            let coins = vec![coin(1, UNIQUE_ID, true, Some(42), ASSET_COIN)]; // [42,43)
            let ids: BTreeSet<u64> = [42, 99].into_iter().collect();
            let e = select_unique_by_ids(&coins, UNIQUE_ID, &ids).unwrap_err();
            assert!(
                matches!(e, CoreError::UniqueIdsNotHeld { ref ids } if ids == &[99]),
                "{e:?}"
            );
            let ids: BTreeSet<u64> = [7, 42, 99, 100].into_iter().collect();
            let e = select_unique_by_ids(&coins, UNIQUE_ID, &ids).unwrap_err();
            assert!(
                matches!(e, CoreError::UniqueIdsNotHeld { ref ids } if ids == &[7, 99, 100]),
                "{e:?}"
            );
            // Only the held id: one coin, exactly id 42.
            let ids: BTreeSet<u64> = [42].into_iter().collect();
            let sel = select_unique_by_ids(&coins, UNIQUE_ID, &ids)
                .unwrap_or_else(|e| panic!("select: {e}"));
            assert_eq!(sel.coins.len(), 1, "{sel:?}");
            assert_eq!(sel.coins[0].unique_id, Some(42), "{sel:?}");
            assert_eq!(sel.inputs_amount, ASSET_COIN, "{sel:?}");
            // Addendum D: a future-locked coin holding 42 is not offered.
            let mut locked = coins[0].clone();
            locked.flags |= FLAG_FUTURE_LOCKED;
            assert!(select_unique_by_ids(&[locked], UNIQUE_ID, &ids).is_err());
        }

        // — through the api (verified gate + build) —

        #[tokio::test]
        async fn unknown_and_unverified_assets_are_refused() {
            let _g = crate::core::test_guard();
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
            let _g = crate::core::test_guard();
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
            let _g = crate::core::test_guard();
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
            let _g = crate::core::test_guard();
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
        async fn x78_an_asset_send_pays_its_fee_from_a_refused_coin() {
            let _g = crate::core::test_guard();
            // P6-X78: pass A's smallest covering fee coin is the 1 RTM one;
            // a send the network refused 10 minutes ago spent the 10 RTM
            // one, so the asset send pays its fee from that coin instead,
            // and says only one of the two can go through.
            let (core, dir) = start_unlocked("x78-asset").await;
            let addr = core.receive_address(None).await;
            let t = AssetTransfer {
                asset_id: FUNGIBLE_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 2_550_000_000,
            };
            feed_mined_tx_two_rtm(&dir, &addr, &t, RTM, 10 * RTM);
            cache_row(&dir, FUNGIBLE_ID, MetaSource::Verified);
            let ledger = Ledger::open(ledger_path(&dir), Params::REGTEST)
                .unwrap_or_else(|e| panic!("ledger open: {e}"));
            let big = ledger
                .utxos()
                .unwrap_or_else(|e| panic!("utxos: {e}"))
                .into_iter()
                .find(|u| u.amount_sat == 10 * RTM)
                .unwrap_or_else(|| panic!("the 10 RTM coin"));
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_else(|e| panic!("clock: {e}"))
                .as_secs();
            WalletDb::open(ledger_path(&dir))
                .unwrap_or_else(|e| panic!("db open: {e}"))
                .settings_set(
                    "send.refused_recent",
                    &format!("{} {}:{}", now - 600, big.txid, big.vout),
                )
                .unwrap_or_else(|e| panic!("settings_set: {e}"));
            let d = core
                .draft_asset_send(req(foreign_addr(), FUNGIBLE_ID, 550_000_000, vec![]))
                .await
                .unwrap_or_else(|e| panic!("draft_asset_send: {e}"));
            assert_eq!(d.inputs.len(), 2, "{d:?}");
            assert!(d.inputs[0].asset.is_some(), "{d:?}");
            assert_eq!(d.inputs[1].value_sats, Some(10 * RTM), "{d:?}");
            assert!(
                d.warnings.iter().any(|w| w
                    == "This send spends a coin of a send the network refused, so only one of the two can ever go through"),
                "{d:?}"
            );
            rtm_invariants_hold(&d);
            core.shutdown().await;
        }

        #[tokio::test]
        async fn fee_coin_between_the_shape_fees_pays_the_no_change_shape() {
            let _g = crate::core::test_guard();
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
            let _g = crate::core::test_guard();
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
            let _g = crate::core::test_guard();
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

        /// P6-V36 (finding 027) through the api: ids {42, 99} with only 42
        /// held is refused and names 99 (the old draft sent 42 alone); {42}
        /// builds one asset output for exactly id 42.
        #[tokio::test]
        async fn unique_named_ids_not_held_are_named() {
            let _g = crate::core::test_guard();
            let (core, dir) = start_unlocked("notheld").await;
            let addr = core.receive_address(None).await;
            let t = AssetTransfer {
                asset_id: UNIQUE_ID.into(),
                is_unique: true,
                unique_id: Some(42),
                amount: ASSET_COIN,
            };
            feed_mined_tx(&dir, &addr, &[&t], 2 * RTM);
            cache_row(&dir, UNIQUE_ID, MetaSource::Verified);
            let e = core
                .draft_asset_send(req(foreign_addr(), UNIQUE_ID, 2 * ASSET_COIN, vec![42, 99]))
                .await
                .unwrap_err();
            assert!(
                matches!(e, CoreError::UniqueIdsNotHeld { ref ids } if ids == &[99]),
                "{e:?}"
            );
            assert_eq!(e.to_string(), "This wallet does not hold unique id #99.");
            let d = core
                .draft_asset_send(req(foreign_addr(), UNIQUE_ID, ASSET_COIN, vec![42]))
                .await
                .unwrap_or_else(|e| panic!("draft_asset_send: {e}"));
            let sent: Vec<AssetTransfer> =
                d.outputs.iter().filter_map(|o| o.asset.clone()).collect();
            assert_eq!(sent.len(), 1, "{d:?}");
            assert!(
                sent[0].is_unique && sent[0].unique_id == Some(42) && sent[0].amount == ASSET_COIN,
                "{sent:?}"
            );
            core.shutdown().await;
        }

        /// P6-V36 (finding 027, second half): after selection, on both
        /// branches, the selected amount minus the change must equal the
        /// request. A unique coin whose amount is not a whole number of ids
        /// (1.5, corrupt data) matches one id; the old code drafted a send
        /// that spends 1.5 for an output of 1 (and the count branch tripped
        /// a debug assertion). Now a typed refusal.
        #[tokio::test]
        async fn asset_selection_out_of_step_with_the_request_is_refused() {
            let _g = crate::core::test_guard();
            let (core, dir) = start_unlocked("outofstep").await;
            let addr = core.receive_address(None).await;
            let t = AssetTransfer {
                asset_id: UNIQUE_ID.into(),
                is_unique: true,
                unique_id: Some(7),
                amount: ASSET_COIN + ASSET_COIN / 2,
            };
            feed_mined_tx(&dir, &addr, &[&t], 2 * RTM);
            cache_row(&dir, UNIQUE_ID, MetaSource::Verified);
            for ids in [vec![7], vec![]] {
                let e = core
                    .draft_asset_send(req(foreign_addr(), UNIQUE_ID, ASSET_COIN, ids.clone()))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(e, CoreError::Other(ref m) if m.contains("out of step")),
                    "ids {ids:?}: {e:?}"
                );
            }
            core.shutdown().await;
        }
    }

    /// P6-V32 (finding 071): the signed transaction is checked against the
    /// draft the user reviewed, right before the broadcaster, on every
    /// send path. A mutation after selection (a dropped change output, a
    /// mis-computed amount) is a typed refusal: nothing is broadcast and
    /// the draft is dropped.
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    mod v32 {
        use super::b32;
        use super::f13::{
            CountingBroadcaster, feed_mined_funding, foreign_addr, ledger_path, start_unlocked,
        };
        use super::*;
        use crate::api::{AssetSendRequest, RestoreSource, RestoreWallet};
        use crate::asset_meta::MetaSource;
        use rl_primitives::address::{wif_encode, wif_parse};
        use rl_primitives::tx::AssetTransfer;
        use rl_wallet::keys::ImportedAccount;
        use std::sync::Arc;

        /// The wallet password of every wallet below: `start_unlocked`'s, and
        /// the restored ones'. P6-V17 checks it first on `confirm`, before
        /// the draft check (P6-V24a: the V17/V33 merge).
        const PW: &str = "Kp4!zW9#mQ2x";

        /// Wire a counting broadcaster into the running core.
        fn counting() -> Arc<CountingBroadcaster> {
            let cap = Arc::new(CountingBroadcaster::default());
            crate::core::set_broadcaster(cap.clone()).unwrap();
            cap
        }

        /// Change the stored draft the way a buggy path would have built it.
        fn doctor(id: DraftId, f: impl FnOnce(&mut Vec<TxOut>)) {
            crate::core::with_runtime(|rt| {
                f(&mut rt.drafts.get_mut(&id).unwrap().outputs);
                Ok(())
            })
            .unwrap();
        }

        /// Confirm a doctored draft: the typed mismatch, nothing broadcast,
        /// and the draft is gone (a second confirm is `UnknownDraft`).
        async fn assert_refused(core: &Core, id: DraftId, cap: &CountingBroadcaster, tag: &str) {
            let e = core
                .confirm(id, SecretString::new(PW.to_string()))
                .await
                .unwrap_err();
            assert!(
                matches!(e, CoreError::Other(ref m) if m.starts_with(DRAFT_MISMATCH)),
                "{tag}: {e:?}"
            );
            assert_eq!(*cap.0.lock().unwrap(), 0, "{tag}: nothing broadcast");
            let again = core
                .confirm(id, SecretString::new(PW.to_string()))
                .await
                .unwrap_err();
            assert_eq!(
                again,
                CoreError::UnknownDraft,
                "{tag}: the draft is dropped"
            );
        }

        fn send(to: Address, amount: SendAmount, rate: u32) -> SendRequest {
            SendRequest {
                to,
                amount,
                label: None,
                fee_rate_sats_per_vb: Some(rate),
                future: None,
            }
        }

        /// A regtest WIF for a fixed 32-byte key (a test constant, never a
        /// real secret) and its P2PKH address in the given form.
        fn imported_key(key_byte: u8, compressed: bool) -> (String, Address) {
            let wif = wif_encode(&[key_byte; 32], compressed, &Params::REGTEST);
            let (key, compressed) = wif_parse(&wif, &Params::REGTEST).unwrap();
            let mut acc = ImportedAccount::new();
            acc.ingest(&key, compressed).unwrap();
            let s = acc
                .keys()
                .next()
                .unwrap()
                .address(&Params::REGTEST)
                .unwrap();
            (wif, Address::parse(&s, &Params::REGTEST).unwrap())
        }

        /// A `dumpwallet` file: the pinned regtest capture's HD section
        /// plus one imported line (as the send goldens build it).
        fn dump_file(dir: &std::path::Path, wif: &str, addr: &Address) -> PathBuf {
            let path = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test-vectors/keys/regtest_derivation.json"
            );
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            let d = &v["dumpwallet"];
            let s = |k: &str| d[k].as_str().unwrap().to_string();
            let n = |k: &str| d[k].as_u64().unwrap();
            let text = format!(
                "# Wallet dump created by Raptoreum Core v2.0.04.01-unk\n\
                 # * Created on 2026-10-29T03:05:27Z\n\
                 # * Best block at time of backup was 0 (b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0),\n\
                 #   mined on 2021-02-26T20:00:00Z\n\
                 \n\
                 # mnemonic: {}\n\
                 # mnemonic passphrase: {}\n\
                 \n\
                 # HD seed: {}\n\
                 \n\
                 # extended private masterkey: {}\n\
                 # extended public masterkey: {}\n\
                 \n\
                 # external chain counter: {}\n\
                 # internal chain counter: {}\n\
                 \n\
                 {wif} 2020-09-13T12:26:40Z label=imported%200 # addr={}\n\
                 \n# End of dump\n",
                s("mnemonic_line"),
                s("mnemonic_passphrase_line"),
                s("hd_seed_line"),
                s("xprv_master"),
                s("xpub_master"),
                n("external_counter"),
                n("internal_counter"),
                addr.display(&Params::REGTEST)
            );
            let out = dir.join("v32.dump");
            std::fs::write(&out, text).unwrap();
            out
        }

        /// A started core restored from `source` and unlocked.
        async fn restored(
            tag: &str,
            source: impl FnOnce(&std::path::Path) -> RestoreSource,
        ) -> (Core, PathBuf) {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir()
                .join(format!("rl-send-v32-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let core = Core::start(CoreConfig {
                data_dir: dir.clone(),
                network: Chain::Regtest,
                peer_limit: 8,
                socks5: None,
                electrum_enabled: false,
                electrum_servers: vec![],
                paranoid: false,
            })
            .unwrap();
            core.restore_wallet(RestoreWallet {
                name: "w".into(),
                password: SecretString::new(PW.to_string()),
                source: source(&dir),
                birthday: None,
            })
            .await
            .unwrap();
            core.unlock(SecretString::new(PW.to_string()))
                .await
                .unwrap();
            // P6-X77-f1 (X77 Fable review C1): the fixture funds the wallet
            // with mined coins — its first scan is settled, so clear the
            // saved first-scan flag the restore writes ("0" = settled).
            WalletDb::open(ledger_path(&dir))
                .unwrap()
                .settings_set("first_scan_pending", "0")
                .unwrap();
            (core, dir)
        }

        /// Path 1 (`draft_send`): the change output removed after
        /// selection. The 19,774-sat change stays under the V03 fee
        /// ceiling, so only the draft comparison catches it.
        #[tokio::test]
        async fn send_without_its_change_is_refused() {
            let _g = crate::core::test_guard();
            let (core, dir) = start_unlocked("v32-send").await;
            let addr = core.receive_address(None).await;
            feed_mined_funding(&dir, &addr, 1_000_000);
            let cap = counting();
            let d = core
                .draft_send(send(foreign_addr(), SendAmount::Sats(980_000), 1))
                .await
                .unwrap();
            assert_eq!(d.change_index, Some(1), "{d:?}");
            doctor(d.id, |o| {
                o.pop();
            });
            assert_refused(&core, d.id, &cap, "send").await;
            core.shutdown().await;
        }

        /// Path 2 (`draft_send_max`): the single output 1,000 sats short
        /// of what the draft showed (the difference would go to the miner).
        #[tokio::test]
        async fn max_with_a_short_output_is_refused() {
            let _g = crate::core::test_guard();
            let (core, dir) = start_unlocked("v32-max").await;
            let addr = core.receive_address(None).await;
            feed_mined_funding(&dir, &addr, 1_000_000);
            let cap = counting();
            let d = core
                .draft_send(send(foreign_addr(), SendAmount::Max, 1))
                .await
                .unwrap();
            assert_eq!(d.outputs.len(), 1, "{d:?}");
            doctor(d.id, |o| o[0].value -= 1_000);
            assert_refused(&core, d.id, &cap, "max").await;
            core.shutdown().await;
        }

        /// Path 3 (`draft_asset_send`): the RTM change removed after
        /// selection (the asset sums still balance, so the builder signs).
        #[tokio::test]
        async fn asset_send_without_its_rtm_change_is_refused() {
            let _g = crate::core::test_guard();
            let (core, dir) = b32::start_unlocked("v32-asset").await;
            let addr = core.receive_address(None).await;
            let t = AssetTransfer {
                asset_id: b32::FUNGIBLE_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 2_550_000_000,
            };
            b32::feed_mined_tx(&dir, &addr, &[&t], 100_000);
            b32::cache_row(&dir, b32::FUNGIBLE_ID, MetaSource::Verified);
            let cap = counting();
            let d = core
                .draft_asset_send(AssetSendRequest {
                    to: foreign_addr(),
                    asset_id: b32::FUNGIBLE_ID.into(),
                    amount: 550_000_000,
                    unique_ids: vec![],
                    fee_rate_sats_per_vb: Some(1),
                })
                .await
                .unwrap();
            let rtm_change = d.change_index.expect("an RTM change output");
            assert_eq!(rtm_change, d.outputs.len() - 1, "{d:?}");
            doctor(d.id, |o| {
                o.pop();
            });
            assert_refused(&core, d.id, &cap, "asset").await;
            core.shutdown().await;
        }

        /// Path 4 (`sweep_imported`): the sweep output 1,000 sats short.
        #[tokio::test]
        async fn sweep_with_a_short_output_is_refused() {
            let _g = crate::core::test_guard();
            let (wif, imp) = imported_key(0x42, true);
            let (core, dir) = restored("v32-sweep", |dir| {
                RestoreSource::DumpFile(dump_file(dir, &wif, &imp))
            })
            .await;
            feed_mined_funding(&dir, &imp, 1_000_000);
            let cap = counting();
            let d = core.sweep(true).await.unwrap();
            assert_eq!(d.outputs.len(), 1, "{d:?}");
            doctor(d.id, |o| o[0].value -= 1_000);
            assert_refused(&core, d.id, &cap, "sweep").await;
            core.shutdown().await;
        }

        /// Finding 025 under the check: a coin on an UNCOMPRESSED imported
        /// key (a 180-byte input) at 1 sat/vB passes and goes out — the
        /// draft is sized on the real input, so the real fee clears the
        /// floor and equals the draft's.
        #[tokio::test]
        async fn uncompressed_key_at_one_sat_passes() {
            let _g = crate::core::test_guard();
            let (wif, addr) = imported_key(0x41, false);
            let (core, dir) = restored("v32-uncompressed", |_| RestoreSource::Wif(wif)).await;
            feed_mined_funding(&dir, &addr, 1_000_000);
            let cap = counting();
            let d = core
                .draft_send(send(foreign_addr(), SendAmount::Sats(500_000), 1))
                .await
                .unwrap();
            core.confirm(d.id, SecretString::new(PW.to_string()))
                .await
                .unwrap_or_else(|e| panic!("uncompressed send refused: {e:?}"));
            assert_eq!(*cap.0.lock().unwrap(), 1, "the send went out");
            core.shutdown().await;
        }

        /// One P2PKH input whose scriptSig is `sig_len` bytes long (the
        /// estimate's is 107: a 72-byte signature push and a 33-byte key).
        fn one_input_tx(script_sig_len: usize, value: u64) -> RawTx {
            RawTx {
                version: 2,
                tx_type: 0,
                inputs: vec![TxIn {
                    prev_out: OutPoint {
                        txid: Hash256::of(b"v32-short-sig"),
                        vout: 0,
                    },
                    script_sig: vec![0x01; script_sig_len],
                    sequence: 0xFFFF_FFFF,
                }],
                outputs: vec![TxOut {
                    value,
                    script: p2pkh_script(&foreign_addr()).unwrap(),
                }],
                nlocktime: 0,
                extra_payload: vec![],
            }
        }

        /// The ceiling never refuses a valid draft (the V03 review's false
        /// refusal): at exactly 1,000 sat/vB, with a sub-dust change
        /// absorbed (the most a valid draft pays: 34 bytes at the rate
        /// plus 545 sats), and a signature 2 bytes shorter than the
        /// estimate, the check passes. Far above the ceiling still fails.
        #[test]
        fn short_signature_at_the_ceiling_passes() {
            let est = coinselect::TX_OVERHEAD
                + coinselect::INPUT_SIZE_P2PKH
                + coinselect::OUTPUT_SIZE_P2PKH;
            let value = 1_000_000;
            let tx = one_input_tx(105, value);
            let mut e = Encoder::new();
            tx.encode(&mut e).unwrap();
            assert_eq!(e.finish().len(), est - 2, "2 bytes under the estimate");
            let fee = (est as u64) * 1_000 + 34 * 1_000 + (coinselect::DUST_P2PKH - 1);
            let reviewed = |fee| Reviewed {
                outputs: vec![(tx.outputs[0].script.clone(), Some(value))],
                miner_fee_sats: fee,
                special_fee_sats: None,
                size_bytes: est,
                change_outputs: vec![],
                future_triggers: None,
                asset_create: None,
                asset_mint: None,
            };
            let coin = tx.inputs[0].prev_out;
            check_against_draft(&tx, &[(coin, value + fee)], &reviewed(fee))
                .unwrap_or_else(|e| panic!("valid 1,000 sat/vB draft refused: {e:?}"));
            // The plain 1,000 sat/vB fee on the estimate passes too.
            let plain = (est as u64) * 1_000;
            check_against_draft(&tx, &[(coin, value + plain)], &reviewed(plain)).unwrap();
            // Far above: refused.
            let far = 300_000;
            assert!(check_against_draft(&tx, &[(coin, value + far)], &reviewed(far)).is_err());
        }

        /// P6-V33-R: each draft comparison refuses by itself. The fee is
        /// the draft's in every case but one, so only the named rule can
        /// catch the change.
        #[test]
        fn each_draft_comparison_refuses_alone() {
            let (value, change, fee) = (600_000, 300_000, 1_000);
            let mut tx = one_input_tx(107, value);
            let mut other_script = tx.outputs[0].script.clone();
            other_script[5] ^= 1;
            tx.outputs.push(TxOut {
                value: change,
                script: other_script,
            });
            let coin = tx.inputs[0].prev_out;
            let spent = [(coin, value + change + fee)];
            let mut e = Encoder::new();
            tx.encode(&mut e).unwrap();
            let reviewed = Reviewed {
                outputs: tx
                    .outputs
                    .iter()
                    .map(|o| (o.script.clone(), Some(o.value)))
                    .collect(),
                miner_fee_sats: fee,
                special_fee_sats: None,
                size_bytes: e.finish().len(),
                change_outputs: vec![],
                future_triggers: None,
                asset_create: None,
                asset_mint: None,
            };
            check_against_draft(&tx, &spent, &reviewed).expect("the draft's own transaction");
            let refused = |tx: &RawTx, spent: &[(OutPoint, u64)], shown: &Reviewed, what: &str| {
                let e = check_against_draft(tx, spent, shown).unwrap_err();
                assert!(
                    matches!(e, CoreError::Other(ref m) if m.starts_with(DRAFT_MISMATCH) && m.contains(what)),
                    "{what}: {e:?}"
                );
            };
            // 1 sat moved from the payment to the change (same fee).
            let mut moved = tx.clone();
            moved.outputs[0].value -= 1;
            moved.outputs[1].value += 1;
            refused(&moved, &spent, &reviewed, "output 0 differs");
            // The payment sent to another script (same value, same fee).
            let mut redirected = tx.clone();
            redirected.outputs[0].script[7] ^= 1;
            refused(&redirected, &spent, &reviewed, "output 0 differs");
            // The two outputs in the other order.
            let mut swapped = tx.clone();
            swapped.outputs.swap(0, 1);
            refused(&swapped, &spent, &reviewed, "output 0 differs");
            // Another coin spent in place of the draft's.
            let mut other_coin = tx.clone();
            other_coin.inputs[0].prev_out.vout = 1;
            refused(
                &other_coin,
                &spent,
                &reviewed,
                "input 0 is not the draft's coin",
            );
            // The ledger holds 1 sat more than the draft's sums: the fee differs.
            let richer = [(coin, value + change + fee + 1)];
            refused(&tx, &richer, &reviewed, "a miner fee of");
            // A special transaction where the draft shows a plain send.
            let mut special = tx.clone();
            special.tx_type = TxType::Future.to_u8() as u16;
            refused(&special, &spent, &reviewed, "a special transaction");
            // An output below dust, even when the draft shows the same.
            let mut dusty = tx.clone();
            dusty.outputs[1].value = 500;
            let mut shown = reviewed.clone();
            shown.outputs[1].1 = Some(500);
            let less = [(coin, value + 500 + fee)];
            refused(&dusty, &less, &shown, "dust threshold");
        }

        /// A tiny deterministic generator (xorshift64*): the "random valid
        /// requests" of the property test, reproducible from the seed.
        struct Rng(u64);
        impl Rng {
            fn step(&mut self) -> u64 {
                self.0 ^= self.0 >> 12;
                self.0 ^= self.0 << 25;
                self.0 ^= self.0 >> 27;
                self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
            }
            fn below(&mut self, n: u64) -> u64 {
                self.step() % n
            }
        }

        /// Property: for seeded random valid requests (fixed, fee-included
        /// and Max; 1, 1,000 and random rates in between), the signed
        /// transaction always passes the check.
        #[tokio::test]
        async fn valid_requests_always_pass_the_check() {
            let _g = crate::core::test_guard();
            let (core, dir) = start_unlocked("v32-prop").await;
            let addr = core.receive_address(None).await;
            for amount in [
                130_000_000,
                270_000_000,
                90_000_000,
                510_000_000,
                35_000_000,
                330_000_000,
                1_200_000,
            ] {
                feed_mined_funding(&dir, &addr, amount);
            }
            let mut rng = Rng(0x0071_5EED_D1CE_0071);
            let mut signed = 0;
            for case in 0..48 {
                let rate = match rng.below(4) {
                    0 => 1,
                    1 => 1_000,
                    _ => 1 + rng.below(1_000) as u32,
                };
                let amount = coinselect::DUST_P2PKH + rng.below(400_000_000);
                let amount = match rng.below(3) {
                    0 => SendAmount::Sats(amount),
                    1 => SendAmount::FeeIncluded(amount),
                    _ => SendAmount::Max,
                };
                let to = if rng.below(4) == 0 {
                    addr.clone()
                } else {
                    foreign_addr()
                };
                let req = send(to, amount, rate);
                let Ok(d) = core.draft_send(req.clone()).await else {
                    continue; // not a valid request (funds, dust share)
                };
                // P6-V33: no broadcast follows here, so release the hold
                // `prepare_confirm` puts on the inputs (as `Core::confirm`
                // does when its broadcast returns) — cases share coins.
                crate::core::with_runtime(|rt| {
                    let tx = prepare_confirm(rt, d.id);
                    release_confirmed(rt, d.id);
                    tx
                })
                .unwrap_or_else(|e| panic!("case {case} {req:?}: valid draft refused: {e:?}"));
                signed += 1;
            }
            assert!(signed >= 30, "only {signed} valid cases were signed");
            core.shutdown().await;
        }

        // -------------------------------------------------------------------
        // P6-V32-F1 (V33-R item D): the guards that re-derive what the user
        // reads instead of trusting what the path built.

        /// A refusal is the typed draft mismatch naming `what`.
        fn assert_mismatch(r: Result<(), CoreError>, what: &str) {
            let e = r.unwrap_err();
            assert!(
                matches!(e, CoreError::Other(ref m) if m.starts_with(DRAFT_MISMATCH) && m.contains(what)),
                "{what}: {e:?}"
            );
        }

        /// The wallet's `addresses` rows on the internal chain.
        fn internal_rows() -> i64 {
            crate::core::with_runtime(|rt| {
                rt.db
                    .as_ref()
                    .unwrap()
                    .conn()
                    .query_row(
                        "SELECT COUNT(*) FROM addresses WHERE chain = ?1",
                        [crate::wallet_runtime::CHAIN_INTERNAL],
                        |r| r.get(0),
                    )
                    .map_err(|e| CoreError::Io(e.to_string()))
            })
            .unwrap()
        }

        /// The address of the wallet's internal key at `index`.
        fn internal_addr(rt: &CoreRuntime, index: u32) -> String {
            let pk = rt
                .keychain
                .as_ref()
                .unwrap()
                .pubkey_at(ACCOUNT, true, index)
                .unwrap();
            Address::p2pkh(Hash160::of(&pk.serialize())).display(&rt.params)
        }

        /// Change the stored draft's change destination after `seal`.
        fn doctor_dest(id: DraftId, f: impl FnOnce(&CoreRuntime, u32) -> (u32, String)) {
            crate::core::with_runtime(|rt| {
                let (index, address) = match rt.drafts[&id].dest.as_ref() {
                    Some(DraftTarget::Internal { index, address }) => (*index, address.clone()),
                    other => panic!("not an internal change: {other:?}"),
                };
                let (new_index, new_address) = f(rt, index);
                assert!(new_index != index || new_address != address, "unchanged");
                rt.drafts.get_mut(&id).unwrap().dest = Some(DraftTarget::Internal {
                    index: new_index,
                    address: new_address,
                });
                Ok(())
            })
            .unwrap();
        }

        /// A send with change whose destination is doctored by `f` after
        /// `seal`: refused before signing, no address row, no broadcast.
        async fn doctored_change_is_refused(
            tag: &str,
            f: impl FnOnce(&CoreRuntime, u32) -> (u32, String),
        ) {
            let (core, dir) = start_unlocked(tag).await;
            let addr = core.receive_address(None).await;
            feed_mined_funding(&dir, &addr, 1_000_000);
            let cap = counting();
            let rows = internal_rows();
            let d = core
                .draft_send(send(foreign_addr(), SendAmount::Sats(500_000), 1))
                .await
                .unwrap();
            assert_eq!(d.change_index, Some(1), "{d:?}");
            doctor_dest(d.id, f);
            assert_refused(&core, d.id, &cap, tag).await;
            assert_eq!(internal_rows(), rows, "{tag}: no address row written");
            core.shutdown().await;
        }

        /// D1: `seal` builds each output's script again from what the user
        /// reads (the address, and the asset transfer when shown). A view
        /// whose script pays another hash, a view with no address, and an
        /// asset view whose script carries another transfer are refused;
        /// through `seal`, the stored draft is dropped. Red with the
        /// comparison in `check_shown_scripts` switched off.
        #[tokio::test]
        async fn seal_refuses_a_view_that_pays_another_hash() {
            let _g = crate::core::test_guard();
            let to = foreign_addr();
            let Address::P2pkh(h) = to.clone() else {
                panic!("P2PKH test address")
            };
            let t = AssetTransfer {
                asset_id: b32::FUNGIBLE_ID.into(),
                is_unique: false,
                unique_id: None,
                amount: 5,
            };
            let view = |script: Vec<u8>, address: Option<Address>, asset: Option<AssetTransfer>| {
                crate::api::ScriptView {
                    script,
                    address,
                    value_sats: Some(1_000),
                    is_ours: false,
                    asset,
                }
            };
            let draft = |outputs: Vec<crate::api::ScriptView>| Draft {
                id: DraftId(u64::MAX),
                inputs: vec![],
                outputs,
                miner_fee_sats: 0,
                special_fee_sats: None,
                size_bytes: 0,
                warnings: vec![],
                change_index: None,
                asset_change_index: None,
            };
            let pay = p2pkh_script(&to).unwrap();
            let asset_pay = Script::p2pkh_asset_transfer(h, &t)
                .unwrap()
                .as_bytes()
                .to_vec();
            check_shown_scripts(&draft(vec![
                view(pay.clone(), Some(to.clone()), None),
                view(asset_pay.clone(), Some(to.clone()), Some(t.clone())),
            ]))
            .expect("views that pay what they show");
            let mut other = pay.clone();
            other[5] ^= 1;
            assert_mismatch(
                check_shown_scripts(&draft(vec![view(other.clone(), Some(to.clone()), None)])),
                "output 0 does not pay the address it shows",
            );
            assert_mismatch(
                check_shown_scripts(&draft(vec![view(pay.clone(), None, None)])),
                "output 0 shows no address",
            );
            let more = AssetTransfer {
                amount: 6,
                ..t.clone()
            };
            assert_mismatch(
                check_shown_scripts(&draft(vec![
                    view(pay.clone(), Some(to.clone()), None),
                    view(asset_pay.clone(), Some(to.clone()), Some(more)),
                ])),
                "output 1 does not pay the address it shows",
            );
            assert_mismatch(
                check_shown_scripts(&draft(vec![view(
                    asset_pay.clone(),
                    Some(to.clone()),
                    None,
                )])),
                "output 0 does not pay the address it shows",
            );

            // Through `seal`: a real draft whose payment view pays another
            // hash than the address it shows.
            let (core, dir) = start_unlocked("v32f1-seal").await;
            let addr = core.receive_address(None).await;
            feed_mined_funding(&dir, &addr, 1_000_000);
            let d = core
                .draft_send(send(foreign_addr(), SendAmount::Sats(500_000), 1))
                .await
                .unwrap();
            crate::core::with_runtime(|rt| {
                let mut shown = d.clone();
                shown.outputs[0].script[5] ^= 1;
                assert_mismatch(seal(rt, shown).map(|_| ()), "output 0 does not pay");
                assert!(
                    !rt.drafts.contains_key(&d.id),
                    "the stored draft is dropped"
                );
                Ok(())
            })
            .unwrap();
            core.shutdown().await;
        }

        /// D2: the change index raised by one after `seal` (the address
        /// text left as it was): refused before signing, no address row,
        /// no broadcast. Red with `check_change` switched off.
        #[tokio::test]
        async fn change_index_raised_after_seal_is_refused() {
            let _g = crate::core::test_guard();
            doctored_change_is_refused("v32f1-index", |rt, i| (i + 1, internal_addr(rt, i))).await;
        }

        /// D2: the change address text changed after `seal` (the index left
        /// as it was; the change output still pays the key at that index):
        /// refused. Red with the address comparison in `check_change`
        /// switched off.
        #[tokio::test]
        async fn change_address_text_changed_is_refused() {
            let _g = crate::core::test_guard();
            doctored_change_is_refused("v32f1-address", |rt, i| (i, internal_addr(rt, i + 1)))
                .await;
        }

        /// D2: index and address moved together to the next key after
        /// `seal`, so the destination is a real wallet key but the change
        /// output does not pay it (the row would not cover the paid
        /// address): refused. Red with the per-output test in
        /// `check_change` switched off.
        #[tokio::test]
        async fn change_output_not_paying_the_destination_is_refused() {
            let _g = crate::core::test_guard();
            doctored_change_is_refused("v32f1-pays", |rt, i| (i + 1, internal_addr(rt, i + 1)))
                .await;
        }

        /// D2 for a WIF-only wallet: its change must pay one of the imported
        /// keys. A change output (stored and reviewed alike, so the draft
        /// comparison agrees) that pays another key is refused; the honest
        /// draft passes and goes out.
        #[tokio::test]
        async fn imported_change_must_pay_an_imported_key() {
            let _g = crate::core::test_guard();
            let (wif, imp) = imported_key(0x43, true);
            let (core, dir) = restored("v32f1-imported", |_| RestoreSource::Wif(wif)).await;
            feed_mined_funding(&dir, &imp, 1_000_000);
            let cap = counting();
            let req = send(foreign_addr(), SendAmount::Sats(500_000), 1);
            let d = core.draft_send(req.clone()).await.unwrap();
            let ci = d.change_index.expect("a change output");
            let elsewhere = p2pkh_script(&Address::p2pkh(Hash160::of(&[0xCD_u8; 20]))).unwrap();
            crate::core::with_runtime(|rt| {
                let s = rt.drafts.get_mut(&d.id).unwrap();
                assert!(
                    matches!(s.dest, Some(DraftTarget::ImportedAddress)),
                    "{:?}",
                    s.dest
                );
                s.outputs[ci].script = elsewhere.clone();
                s.reviewed.as_mut().unwrap().outputs[ci].0 = elsewhere.clone();
                Ok(())
            })
            .unwrap();
            assert_refused(&core, d.id, &cap, "imported").await;
            let d = core.draft_send(req).await.unwrap();
            core.confirm(d.id, SecretString::new(PW.to_string()))
                .await
                .unwrap_or_else(|e| panic!("imported change refused: {e:?}"));
            assert_eq!(*cap.0.lock().unwrap(), 1, "the honest send went out");
            core.shutdown().await;
        }

        /// Seed spork 22 (a 100 RTM futures fee) the way the sporks phase
        /// would (the same seed as `tests/it/futures_triggers.rs`).
        fn seed_spork22(data_dir: &std::path::Path) {
            let chain_dir = data_dir.join("regtest");
            std::fs::create_dir_all(&chain_dir).unwrap();
            let conn = Connection::open(chain_dir.join("chain.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS sporks (name TEXT PRIMARY KEY, value INTEGER NOT NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO sporks (name, value) VALUES ('10021', 25700)",
                [],
            )
            .unwrap();
        }

        /// D3: the stored future's maturity, then its lock time, changed
        /// after `seal` (the builder signs what is stored): each refused,
        /// nothing broadcast. The honest future passes and goes out. Red
        /// with the trigger comparison in `check_against_draft` switched
        /// off.
        #[tokio::test]
        async fn future_triggers_changed_after_seal_are_refused() {
            let _g = crate::core::test_guard();
            let (core, dir) = start_unlocked("v32f1-future").await;
            seed_spork22(&dir);
            let addr = core.receive_address(None).await;
            feed_mined_funding(&dir, &addr, 300 * COIN);
            let cap = counting();
            let req = SendRequest {
                future: Some(crate::api::FutureParams {
                    maturity: Some(10),
                    lock_time: Some(3_600),
                    long_lock: LongLockOverride::None,
                    updatable_by_destination: false,
                }),
                ..send(foreign_addr(), SendAmount::Sats(COIN), 1)
            };
            for tag in ["maturity", "lock time"] {
                let d = core.draft_send(req.clone()).await.unwrap();
                assert!(d.special_fee_sats.is_some(), "{d:?}");
                crate::core::with_runtime(|rt| {
                    let f = rt.drafts.get_mut(&d.id).unwrap().future.as_mut().unwrap();
                    if tag == "maturity" {
                        f.maturity += 1;
                    } else {
                        f.lock_time += 1;
                    }
                    Ok(())
                })
                .unwrap();
                assert_refused(&core, d.id, &cap, tag).await;
            }
            let d = core.draft_send(req).await.unwrap();
            core.confirm(d.id, SecretString::new(PW.to_string()))
                .await
                .unwrap_or_else(|e| panic!("honest future refused: {e:?}"));
            assert_eq!(*cap.0.lock().unwrap(), 1, "the honest future went out");
            core.shutdown().await;
        }

        /// D3 on the check itself: a future whose payload locks output 1
        /// (the change) is refused, and so are triggers that are not the
        /// draft's, or a reviewed future with no triggers. Red with the
        /// lock-index test (and the trigger comparison) switched off.
        #[test]
        fn future_payload_must_lock_the_payment_with_the_drafts_triggers() {
            let (value, change, fee, sf) = (600_000, 300_000, 1_000, 100 * COIN);
            let payload = |lock_output_index: u16, maturity: i32, lock_time: i32| {
                let ft = FutureTx {
                    version: 1,
                    maturity,
                    lock_time,
                    lock_output_index,
                    fee: 100,
                    updatable_by_destination: false,
                    ex_chain_type: 0,
                    external_payout_script: vec![],
                    external_txid: Hash256::ZERO,
                    external_confirmations: 0,
                    inputs_hash: Hash256::ZERO,
                };
                let mut e = Encoder::new();
                ft.encode(&mut e).unwrap();
                e.finish()
            };
            let mut tx = one_input_tx(107, value);
            tx.version = 3;
            tx.tx_type = TxType::Future.to_u8() as u16;
            tx.outputs.push(TxOut {
                value: change,
                script: p2pkh_script(&Address::p2pkh(Hash160::of(&[0xCD_u8; 20]))).unwrap(),
            });
            // P6-X01 (finding 113): the guard compares the whole payload,
            // the inputs hash included, so the fixture carries the real one.
            let with_hash = |p: Vec<u8>, edit: &dyn Fn(&mut FutureTx)| {
                let mut ft = FutureTx::decode(&mut Decoder::new(&p)).unwrap();
                ft.inputs_hash = rl_primitives::tx::inputs_hash(&tx.inputs);
                edit(&mut ft);
                let mut e = Encoder::new();
                ft.encode(&mut e).unwrap();
                e.finish()
            };
            let payload = |i: u16, m: i32, l: i32| with_hash(payload(i, m, l), &|_| {});
            tx.extra_payload = payload(0, 10, 3_600);
            let coin = tx.inputs[0].prev_out;
            let spent = [(coin, value + change + fee + sf)];
            let mut e = Encoder::new();
            tx.encode(&mut e).unwrap();
            let reviewed = Reviewed {
                outputs: tx
                    .outputs
                    .iter()
                    .map(|o| (o.script.clone(), Some(o.value)))
                    .collect(),
                miner_fee_sats: fee,
                special_fee_sats: Some(sf),
                size_bytes: e.finish().len(),
                change_outputs: vec![],
                future_triggers: Some((10, 3_600)),
                asset_create: None,
                asset_mint: None,
            };
            check_against_draft(&tx, &spent, &reviewed).expect("the draft's own future");
            let with = |p: Vec<u8>| RawTx {
                extra_payload: p,
                ..tx.clone()
            };
            assert_mismatch(
                check_against_draft(&with(payload(1, 10, 3_600)), &spent, &reviewed),
                "the future locks output 1",
            );
            assert_mismatch(
                check_against_draft(&with(payload(0, 11, 3_600)), &spent, &reviewed),
                "the future's triggers",
            );
            assert_mismatch(
                check_against_draft(&with(payload(0, 10, 3_601)), &spent, &reviewed),
                "the future's triggers",
            );
            // P6-X01 (closing-review finding 113): every other payload field
            // has one allowed value. Each of these passed before.
            let flipped = |edit: &dyn Fn(&mut FutureTx)| with_hash(tx.extra_payload.clone(), edit);
            for (what, p) in [
                (
                    "the destination-updatable flag",
                    flipped(&|ft| ft.updatable_by_destination = true),
                ),
                ("the chain type", flipped(&|ft| ft.ex_chain_type = 1)),
                (
                    "an external payee script",
                    flipped(&|ft| ft.external_payout_script = vec![0x51]),
                ),
                (
                    "an external txid",
                    flipped(&|ft| ft.external_txid = Hash256::of(b"x01-ext")),
                ),
                (
                    "external confirmations",
                    flipped(&|ft| ft.external_confirmations = 1),
                ),
                ("the version", flipped(&|ft| ft.version = 2)),
                (
                    "the inputs hash",
                    flipped(&|ft| ft.inputs_hash = Hash256::ZERO),
                ),
            ] {
                let r = check_against_draft(&with(p), &spent, &reviewed);
                assert!(r.is_err(), "{what} changed: the guard must refuse");
                assert_mismatch(r, "the future payload is not the plain same-chain future");
            }
            // P6-X28 (a1F F6 / a1N F4): bytes after a valid payload decode to
            // the same struct, so the guard checks the payload is used up.
            let mut trailing = tx.extra_payload.clone();
            trailing.push(0);
            assert_mismatch(
                check_against_draft(&with(trailing), &spent, &reviewed),
                "bytes after the future payload",
            );
            let untriggered = Reviewed {
                future_triggers: None,
                asset_create: None,
                asset_mint: None,
                ..reviewed.clone()
            };
            assert_mismatch(
                check_against_draft(&tx, &spent, &untriggered),
                "no triggers",
            );
        }

        /// D2 on the helper: a sweep keeps a destination and names no change
        /// output, so `seal` marks its single output; a change destination
        /// with two outputs and none named is refused. `check_change`
        /// refuses change with no destination and a destination with no
        /// change.
        #[tokio::test]
        async fn change_outputs_and_destination_go_together() {
            let _g = crate::core::test_guard();
            let (core, dir) = start_unlocked("v32f1-shape").await;
            let addr = core.receive_address(None).await;
            feed_mined_funding(&dir, &addr, 1_000_000);
            let d = core
                .draft_send(send(foreign_addr(), SendAmount::Sats(500_000), 1))
                .await
                .unwrap();
            crate::core::with_runtime(|rt| {
                let s = &rt.drafts[&d.id];
                let reviewed = s.reviewed.clone().unwrap();
                assert_eq!(reviewed.change_outputs, vec![1]);
                check_change(rt, s.dest.as_ref(), &reviewed).expect("the honest change");
                let none = Reviewed {
                    change_outputs: vec![],
                    ..reviewed.clone()
                };
                assert_mismatch(
                    check_change(rt, s.dest.as_ref(), &none),
                    "no output pays it",
                );
                assert_mismatch(check_change(rt, None, &reviewed), "keeps no change address");
                // The change index not named, two outputs: refused by seal.
                let unnamed = Draft {
                    change_index: None,
                    ..d.clone()
                };
                assert_mismatch(seal(rt, unnamed).map(|_| ()), "names no change output");
                assert!(
                    !rt.drafts.contains_key(&d.id),
                    "the stored draft is dropped"
                );
                Ok(())
            })
            .unwrap();
            core.shutdown().await;
        }
    }

    /// P6-X62 (X17-R item 8): the send key map and the change index stop at
    /// the derivation cap. Test helpers panic on failure (clippy.toml
    /// intent).
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    mod x62 {
        use super::*;

        /// Move the wallet's one external row to `index` (its text stays).
        fn set_row_index(index: i64) {
            crate::core::with_runtime(|rt| {
                rt.db
                    .as_ref()
                    .unwrap()
                    .conn()
                    .execute(
                        "UPDATE addresses SET derivation_index = ?1 WHERE chain = ?2",
                        rusqlite::params![index, crate::wallet_runtime::CHAIN_EXTERNAL],
                    )
                    .map_err(|e| CoreError::Io(e.to_string()))
            })
            .unwrap();
        }

        /// A stored row at or past the cap is a changed file for the key map
        /// (a draft's step 4) and for the next change index, at once. Before
        /// the cap the key map derived every address up to the row: minutes
        /// at the cap, out of memory near 2^31. Below the cap the map is as
        /// before: `0..=row + 20` external, `0..20` internal.
        #[tokio::test]
        async fn the_key_map_refuses_a_row_past_the_cap() {
            let _g = crate::core::test_guard();
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir =
                std::env::temp_dir().join(format!("rl-send-x62-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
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
            core.receive_address(None).await;

            let map_len = || {
                crate::core::with_runtime(|rt| keymap(rt.keychain.as_ref(), rt).map(|m| m.len()))
            };
            assert_eq!(map_len().unwrap(), 21 + 20, "one row at index 0");
            for past in [MAX_DERIVATION_INDEX, 5_000_000, (1 << 31) - 1] {
                set_row_index(i64::from(past));
                let t = std::time::Instant::now();
                assert_eq!(
                    map_len(),
                    Err(CoreError::WalletFileChanged),
                    "row at {past}"
                );
                let next = crate::core::with_runtime(|rt| {
                    let db = rt.db.as_ref().unwrap();
                    reserve_index(rt, db, DerivedChain::External)
                });
                assert_eq!(next, Err(CoreError::WalletFileChanged), "next at {past}");
                assert!(
                    t.elapsed() < std::time::Duration::from_secs(2),
                    "row at {past}: took {:?}",
                    t.elapsed()
                );
            }
            set_row_index(100);
            assert_eq!(map_len().unwrap(), 121 + 20, "one row at index 100");
            core.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
