//! Wallet lifecycle runtime (P2-B4-1, PLAN §6.1/§6.2/§6.9, spec 13, ADR-0005).
//!
//! [`CoreRuntime`] is the single process-wide state behind [`crate::api::Core`]
//! (held in [`crate::core`]'s slot): one open wallet database (B1 `rl-store`),
//! the vault-derived key material held in process memory while unlocked (B2
//! `rl-wallet` keys + B3 importers), and the persisted receive counters.
//!
//! Secret discipline (AGENTS rule 8, ADR-0005):
//! - vault payloads are B1's `Zeroizing` types — wiped on drop;
//! - [`CoreRuntime`]'s `Debug` prints flags/paths only: never words,
//!   passphrases, xprvs or key bytes;
//! - `lock()` and shutdown drop all derived material.
//!
//! v0 scope (this card): start/shutdown, create, restore (all four
//! [`crate::api::RestoreSource`] variants), lock/unlock, `receive_address`
//! (next unused external, local only) and the xpub read shortcut that the
//! P3-B4 snapshot flow supersedes. Peers, chain DBs and spend land in the
//! later P3 cards.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bitcoin::bip32::{ChildNumber, Xpub};
use bitcoin::secp256k1::{Secp256k1, Verification};
use rl_primitives::address::{Address, wif_encode};
use rl_primitives::hash::{Hash160, hash160};
use rl_primitives::network::{Chain, Params};
use rl_primitives::tx::RawTx;
use rl_store::{StoreError, VaultSecrets, WalletDb};
use rl_wallet::import::{self, ImportResult, WifImport, decode_wif, import_dump, import_wif};
use rl_wallet::keys::{
    GapPolicy, ImportedAccount, KeyError, Keychain, MAX_DERIVATION_INDEX, Mnemonic, WatchOnly,
};
use zeroize::Zeroizing;

use crate::api::{
    AddressSource, CoreConfig, CoreError, CreateWallet, DraftId, ReceiveAddress, RestoreSource,
    RestoreWallet, SecretString, WalletInfo, WordError,
};
use crate::core::{map_import, map_key, map_store};
use crate::events::EventBus;

/// The only account in v0 (BIP44 account 0).
pub(crate) const DEFAULT_ACCOUNT: u32 = 0;

/// P7-W2: the largest `wallet.dat` the restore reads — 4 GB, refused by its
/// declared size BEFORE anything is read (a sparse file trips it without a
/// single byte of disk). A busy Core wallet reaches 2 GB, nearly all of it
/// transactions, which the reader leaves out; the file itself is held in
/// memory while its keys are read.
pub(crate) const MAX_WALLET_DAT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Pseudo-account for imported (non-HD) keys (P4-B5-F1): their `addresses`
/// rows sit under this account, chain 0, with the key's vault position as
/// `derivation_index`. Far above any real BIP44 account, so every reader
/// that filters `account = 0` (counters, gap windows, key maps) never
/// sees them, and the account-agnostic readers (`relevant_on`, …) treat
/// a row as ours exactly like a derived address.
pub(crate) const IMPORTED_ACCOUNT: u32 = 0x7FFF_FFFF;
/// Settings key (P6-X74): "1" once the user acknowledged that new addresses
/// in a wallet holding imported keys come from the wallet's own chain, not
/// from an imported key. Per wallet: it lives in the wallet's own file.
pub(crate) const IMPORTED_WARNING_KEY: &str = "ui/imported_key_warning_seen";
/// `keys.chain` / `addresses.chain` value for the external (receive) chain.
pub(crate) const CHAIN_EXTERNAL: i64 = 0;
/// `keys.chain` / `addresses.chain` value for the internal (change) chain.
pub(crate) const CHAIN_INTERNAL: i64 = 1;
/// The maximum run of consecutive UNUSED external receive addresses a wallet
/// may hold (P5-FX-019a, the owner's D7): `new_receive_address` refuses beyond
/// this. It must stay well under the words-restore gap (`GapPolicy`'s
/// `DEFAULT_GAP`, 50) so every address the GUI can hand out sits inside the
/// startup watch window (`counter − 1 + 50`) — a session's allocations then
/// need no extra watch push (card item 3, proven in `tests/api_gui.rs`).
pub(crate) const MAX_UNUSED_EXTERNAL: u32 = 20;

/// The one process-wide wallet-lifecycle state (v0: one wallet per data dir).
pub(crate) struct CoreRuntime {
    pub(crate) cfg: CoreConfig,
    pub(crate) params: Params,
    /// `<data_dir>/<chain>` (e.g. `~/.local/share/raptorlite/regtest`).
    chain_dir: PathBuf,
    /// `<chain_dir>/wallets` — one `<name>.sqlite` per wallet (B1).
    wallets_dir: PathBuf,
    // Unlocked material first: on drop it is cleared before the DB handle.
    /// Loaded vault secrets (zeroized on drop) — `Some` iff unlocked.
    secrets: Option<VaultSecrets>,
    /// HD keychain rebuilt from the vault mnemonic (B2); `None` while locked.
    pub(crate) keychain: Option<Keychain>,
    /// WIF-imported keys (B2 pseudo-account, via B3); `None` while locked.
    pub(crate) imported: Option<ImportedAccount>,
    /// Gap policy for the default account; feeds the scan window P3 wires.
    pub(crate) gap: GapPolicy,
    /// Drafts awaiting `confirm` (api.rs row 553 → 567): id → inputs +
    /// outputs the B3-1 builder signs.
    pub(crate) drafts: HashMap<DraftId, crate::send::StoredDraft>,
    /// Next draft id handed out (monotonic within the process).
    pub(crate) next_draft_id: u64,
    /// P6-V06 (finding 004): the last send the network refused for its fee,
    /// remembered for ONE "Send again at Priority" re-draft over the same
    /// inputs (`send::note_refusal` / `send::redraft_at_priority`; memory
    /// only).
    pub(crate) refused_for_fee: Option<(DraftId, crate::send::Refused)>,
    /// P6-X78: refused sends whose settings-row write failed — kept for
    /// the session so the 48 h rule still binds (`refused_sends::note`).
    pub(crate) refused_unsaved: Vec<crate::refused_sends::RefusedSend>,
    /// P6-V24a (finding 039): the input consolidation slot — the one
    /// pending plan, the signing hold and the run (memory only).
    pub(crate) consolidation: crate::consolidate::ConsolidationSlot,
    /// The broadcaster `Core::confirm` hands the signed tx to (PLAN §5.9);
    /// wired at runtime via [`crate::core::set_broadcaster`] (the frozen
    /// `CoreConfig` carries no p2p peer list).
    pub(crate) broadcaster: Option<Arc<dyn crate::broadcast::Broadcaster>>,
    // Public material (survives lock — rebuildable from the xpub row).
    /// Account-xpub derived addresses (valid while locked).
    pub(crate) watch_only: Option<WatchOnly>,
    /// P6-V16c (finding 047): an unlock found that the plain xpub row no
    /// longer matches the vault. The cache built from that row is dropped
    /// and every receive call refuses with `WalletFileChanged` until an
    /// unlock verifies the row again.
    pub(crate) file_changed: bool,
    /// P6-V17a (finding 011): the open spending window, if any. Read it
    /// through [`Self::spend_secs_left`], which also applies the lock state
    /// and the "ask again" switch (see [`crate::lock_state`]).
    pub(crate) spend_window: Option<crate::lock_state::SpendWindow>,
    /// P6-V17b (finding 066): a two-step unlock setup that was started and
    /// not yet confirmed. Memory only; dropped (and wiped) on lock.
    pub(crate) pending_setup: Option<crate::second_factor::PendingSetup>,
    /// P6-V17b: this run's copy of a running wrong-code wait, as a
    /// monotonic deadline (the saved one is wall-clock time, which a clock
    /// set forward would shorten).
    pub(crate) code_wait_mono: Option<std::time::Duration>,
    /// P6-V17-F1: this run's last known count of wrong codes in a row, so a
    /// strike the file cannot take still counts.
    pub(crate) code_failed: u32,
    /// The open wallet database (B1) — `None` until a wallet exists.
    pub(crate) db: Option<WalletDb>,
    /// Name of the open wallet (file stem under `wallets/`).
    wallet_name: Option<String>,
    /// The shared event stream + cached snapshot (P3-B4-3): `Core::start`
    /// publishes the first sync state through it, `Core::subscribe` hands
    /// out receivers, `Core::snapshot` reads the cache, and the SPV
    /// runtime emits every [`crate::api::Event`] through it (attached via
    /// [`crate::spv::SpvRuntime::with_bus`]).
    pub(crate) events: Arc<EventBus>,
    /// The SPV side the runtime drives (PLAN §5.2, P3-B4-2); wired via
    /// [`crate::spv::set_spv_side`] after `start` (same seam as the
    /// broadcaster).
    pub(crate) spv_side: Option<std::sync::Arc<dyn crate::spv::SpvSide>>,
    /// The built SPV runtime (lazy: first `spv_*` call); `None` while no
    /// SPV side is wired.
    pub(crate) spv: Option<crate::spv::SpvRuntime>,
    /// Fable 013 (P6-W4): the runtime is **checked out** — the driver took
    /// `spv` out of the slot for a network sequence (the startup scan or a
    /// pump round). While set, [`crate::spv::ensure_spv`] must not build a
    /// second runtime: calls that need the runtime queue their facts in
    /// `pending_own` / `pending_used`, and the driver drains them when it
    /// stores the runtime back. Never held across network I/O (the whole
    /// point of the take-and-put pattern).
    pub(crate) spv_out: bool,
    /// Fable 013: own broadcasts made while `spv_out` — replayed through
    /// [`crate::spv::spv_register_own`] when the runtime is stored back. The
    /// durable `OwnBroadcast` ledger fact is written at queue time (so a Core
    /// that stops before the drain still repairs on restart).
    pub(crate) pending_own: Vec<RawTx>,
    /// Fable 013: used-address marks made while `spv_out` — applied to the
    /// stored runtime (gap window + watch set) and `extend_watch`ed when it
    /// is back. FIFO: drained in the order they queued.
    pub(crate) pending_used: Vec<(bool, u32)>,
    /// P6-X26: own sends undone while `spv_out`, or whose undo write failed.
    /// The put-back settles them on the stored runtime before the round's
    /// rebroadcast: an undone send leaves its rebroadcast registry, a failed
    /// write is tried again. The rebroadcast skips every id queued here.
    pub(crate) pending_undone: Vec<rl_primitives::tx::Txid>,
    /// P6-X26 (a4G F3): own sends whose first broadcast has not returned. The
    /// steady rebroadcast skips them, so that attempt alone decides whether
    /// the record stands or is undone.
    pub(crate) own_in_flight: Vec<rl_primitives::tx::Txid>,
    /// P6-X80: a "Send again" for an old backup's held sends (those
    /// recorded at or before this time) answered while `spv_out`; the
    /// put-back gives them their fresh 48 h clock before the round's tick.
    pub(crate) held_released: Option<u64>,
    /// P6-V41a (finding 057 item 1): bumped by [`Self::watch_changed`]
    /// wherever the watch set's inputs change in memory — a new or dropped
    /// watch-only xpub, the imported keys, the wallet db. The sync driver's
    /// cached watch set keys on it (with the derived index extent, the
    /// imported rows and the ledger change counter, which catch the rest).
    pub(crate) watch_rev: u64,
    /// P6-V41a: the last watch set built and the key it was built under
    /// ([`crate::spv::cached_watch_set`]).
    pub(crate) watch_cache: Option<crate::spv::WatchCache>,
}

impl fmt::Debug for CoreRuntime {
    /// Redacted: flags and paths only (AGENTS rule 8). No mnemonic words,
    /// passphrase, xprv or key bytes can appear.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreRuntime")
            .field("chain", &self.cfg.network)
            .field("chain_dir", &self.chain_dir)
            .field("wallet", &self.wallet_name())
            .field("db_path", &self.db.as_ref().map(|d| d.path()))
            .field("unlocked", &self.is_unlocked())
            .field("keychain", &self.keychain.is_some())
            .field(
                "imported_keys",
                &self
                    .imported
                    .as_ref()
                    .map(ImportedAccount::len)
                    .unwrap_or(0),
            )
            .field("watch_only", &self.watch_only.is_some())
            .field("drafts", &self.drafts.len())
            .field("broadcaster", &self.broadcaster.is_some())
            .field("spv_side", &self.spv_side.is_some())
            .field("spv", &self.spv.as_ref().map(|s| s.tip().height))
            .finish()
    }
}

impl CoreRuntime {
    /// Assemble the runtime after B1's DB was opened (or skipped). Builds the
    /// public watch-only cache from the stored xpub row when one exists.
    pub(crate) fn new(
        cfg: CoreConfig,
        params: Params,
        chain_dir: PathBuf,
        wallets_dir: PathBuf,
        db: Option<WalletDb>,
        wallet_name: Option<String>,
        events: Arc<EventBus>,
    ) -> Result<Self, CoreError> {
        let mut watch_only = None;
        if let Some(db) = &db
            && let Some(xpub) = Self::read_xpub_row(db)?
        {
            watch_only =
                Some(WatchOnly::from_xpub(&xpub, DEFAULT_ACCOUNT, &params).map_err(map_key)?);
        }
        let mut rt = Self {
            cfg,
            params,
            chain_dir,
            wallets_dir,
            secrets: None,
            keychain: None,
            imported: None,
            gap: GapPolicy::new(),
            drafts: HashMap::new(),
            next_draft_id: 1,
            refused_for_fee: None,
            refused_unsaved: Vec::new(),
            consolidation: crate::consolidate::ConsolidationSlot::default(),
            broadcaster: None,
            watch_only,
            file_changed: false,
            spend_window: None,
            pending_setup: None,
            code_wait_mono: None,
            code_failed: 0,
            db,
            wallet_name,
            events,
            spv_side: None,
            spv: None,
            spv_out: false,
            pending_own: Vec::new(),
            pending_used: Vec::new(),
            pending_undone: Vec::new(),
            own_in_flight: Vec::new(),
            held_released: None,
            watch_rev: 0,
            watch_cache: None,
        };
        // PLAN §3.13: the persisted counters give the exact scan range —
        // seed the gap window so a reopened wallet watches its allocated
        // addresses, not only 0..50 (P4F-21). No counter/rows → stays at
        // 0..50.
        rt.seed_gap_from_counters()?;
        rt.note_first_scan();
        Ok(rt)
    }

    /// True while the vault is loaded (key material held in memory).
    pub(crate) fn is_unlocked(&self) -> bool {
        self.secrets.is_some()
    }

    /// The loaded vault secrets (`None` while locked).
    pub(crate) fn secrets(&self) -> Option<&VaultSecrets> {
        self.secrets.as_ref()
    }

    /// The loaded vault secrets, to mirror a vault update that was just
    /// written (`None` while locked).
    pub(crate) fn secrets_mut(&mut self) -> Option<&mut VaultSecrets> {
        self.secrets.as_mut()
    }

    /// Name of the open wallet, if any.
    pub(crate) fn wallet_name(&self) -> Option<&str> {
        self.wallet_name.as_deref()
    }

    /// `<chain_dir>/wallets`, where every wallet file lives (P6-V23's
    /// restore places a backup there).
    pub(crate) fn wallets_dir(&self) -> &Path {
        &self.wallets_dir
    }

    // ------------------------------------------------------------------
    // create (api.rs row 504)

    /// Create a fresh wallet: a new 256-bit-entropy (24-word) BIP39 mnemonic
    /// per spec 13 and Core `hdchain.cpp:92` (`CMnemonic::Generate(256)`),
    /// stored through B1's vault; the keychain via B1's keys rows.
    ///
    /// The mnemonic rides out in the result **exactly once**; nothing but the
    /// vault-encrypted seed material persists it.
    pub(crate) fn create_wallet(&mut self, req: &CreateWallet) -> Result<WalletInfo, CoreError> {
        if self.db.is_some() {
            return Err(CoreError::Other(
                "a wallet already exists in this data directory (v0: one wallet per data dir)"
                    .into(),
            ));
        }
        validate_wallet_name(&req.name)?;
        // P6-V09 (finding 064): the new-password rule, before any file.
        crate::password_rule::enforce(req.password.as_str(), &req.name)?;

        // 256-bit entropy → 24 English words (spec 13; hdchain.cpp:92).
        let mnemonic = Mnemonic::generate_core_default().map_err(map_key)?;
        // P6-W1: the passphrase copy stays a SecretString (Zeroizing) for
        // the whole call — wiped when the function returns.
        let passphrase: SecretString = req.passphrase.clone().unwrap_or_default();
        let keychain = Keychain::from_mnemonic(&mnemonic, passphrase.as_str(), &self.params)
            .map_err(map_key)?;
        let xpub = keychain
            .xpub_for_account(DEFAULT_ACCOUNT)
            .map_err(map_key)?
            .to_string();
        let words = mnemonic.words();

        let (db, path) = self.open_new_db(&req.name)?;
        let mut secrets = VaultSecrets::new(
            words.as_str().as_bytes().to_vec(),
            passphrase.as_str().as_bytes().to_vec(),
            Vec::new(),
        );
        let r = persist_new_wallet(&db, req.password.as_bytes(), &mut secrets, &xpub);
        if let Err(e) = r {
            drop(db);
            discard_wallet_files(&path);
            return Err(e);
        }
        if let Err(e) = persist_scan_from(&db, self.cfg.network, false) {
            drop(db);
            discard_wallet_files(&path);
            return Err(e);
        }
        if let Err(e) = persist_created_birthday(&db, self.cfg.network) {
            drop(db);
            discard_wallet_files(&path);
            return Err(e);
        }
        self.activate(db, &req.name, Some(keychain), None, secrets)?;
        let words_vec: Vec<String> = words.split_whitespace().map(str::to_string).collect();
        self.wallet_info(&req.name, Some(words_vec))
    }

    // ------------------------------------------------------------------
    // restore (api.rs row 509)

    /// Restore a wallet from any of the five [`RestoreSource`] variants.
    /// The variant alone decides the source type — no content sniffing:
    /// words → B2's mnemonic seed; xpub → B2's watch-only; dumpwallet /
    /// `wallet.dat` / WIF → B3's importers, whose results (labels /
    /// birthday / scan ranges) this card writes to B1's store.
    pub(crate) fn restore_wallet(&mut self, req: &RestoreWallet) -> Result<WalletInfo, CoreError> {
        if self.db.is_some() {
            return Err(CoreError::Other(
                "a wallet already exists in this data directory (v0: one wallet per data dir)"
                    .into(),
            ));
        }
        validate_wallet_name(&req.name)?;
        // P6-V09 (finding 064): the new-password rule for every source
        // (words, xpub, dump file, WIF — the GUI's Import uses the last
        // two), before the source is parsed or any file is created.
        crate::password_rule::enforce(req.password.as_str(), &req.name)?;

        match &req.source {
            RestoreSource::Mnemonic { words, passphrase } => {
                let m = Mnemonic::from_words(words).map_err(map_key)?;
                // P6-W1: zeroizing passphrase copy (wiped on drop).
                let pass: SecretString = passphrase.clone().unwrap_or_default();
                let keychain =
                    Keychain::from_mnemonic(&m, pass.as_str(), &self.params).map_err(map_key)?;
                let xpub = keychain
                    .xpub_for_account(DEFAULT_ACCOUNT)
                    .map_err(map_key)?
                    .to_string();

                let (db, path) = self.open_restored_db(&req.name)?;
                let mut secrets = VaultSecrets::new(
                    m.words().as_str().as_bytes().to_vec(),
                    pass.as_str().as_bytes().to_vec(),
                    Vec::new(),
                );
                let r = persist_new_wallet(&db, req.password.as_bytes(), &mut secrets, &xpub);
                if let Err(e) = r {
                    drop(db);
                    discard_wallet_files(&path);
                    return Err(e);
                }
                if let Err(e) = persist_scan_from(&db, self.cfg.network, true) {
                    drop(db);
                    discard_wallet_files(&path);
                    return Err(e);
                }
                let db = write_restore_birthday(db, &path, req.birthday)?;
                self.activate(db, &req.name, Some(keychain), None, secrets)?;
                self.wallet_info(&req.name, None)
            }
            RestoreSource::Xpub(xpub_str) => {
                let wo = WatchOnly::from_xpub(xpub_str, DEFAULT_ACCOUNT, &self.params)
                    .map_err(map_key)?;
                let xpub = wo.root().to_string();

                let (db, path) = self.open_restored_db(&req.name)?;
                let mut secrets = VaultSecrets::new(Vec::new(), Vec::new(), Vec::new());
                let r = persist_new_wallet(&db, req.password.as_bytes(), &mut secrets, &xpub);
                if let Err(e) = r {
                    drop(db);
                    discard_wallet_files(&path);
                    return Err(e);
                }
                if let Err(e) = persist_scan_from(&db, self.cfg.network, true) {
                    drop(db);
                    discard_wallet_files(&path);
                    return Err(e);
                }
                let db = write_restore_birthday(db, &path, req.birthday)?;
                self.activate(db, &req.name, None, None, secrets)?;
                self.wallet_info(&req.name, None)
            }
            RestoreSource::DumpFile(path) => {
                // B3's dumpwallet importer — parse BEFORE any file is created:
                // malformed content → typed error, store untouched.
                let read = std::fs::read(path).map_err(|e| {
                    CoreError::Io(format!("failed to read dump file {}: {e}", path.display()))
                })?;
                // P6-W1: the whole dump buffer (WIFs + HD section) is
                // Zeroizing — wiped when this arm exits.
                let bytes = Zeroizing::new(read);
                let res = import_dump(&bytes, &self.params).map_err(map_import)?;
                self.finish_file_restore(req, res)
            }
            RestoreSource::WalletDat { path, password } => {
                // P7-W2: a Core `wallet.dat` — the BDB file itself, plain
                // or encrypted. Item 4 finding, as found: there is no
                // cancel mechanism to wire — `restore_wallet` runs the
                // import INLINE in the caller's task (this fn), exactly
                // where the dump import runs (the arm above, ~line 443),
                // and neither rl-core, rl-cli nor rl-gui carries a cancel
                // token or a blocking lane (grep `cancel|spawn_blocking`:
                // none). The importer's progress callback reports and
                // never cancels (`|_| true`); the seconds-long key
                // derivation runs here, where the dump import runs. A
                // refused or failed import leaves no wallet file: the
                // importer runs BEFORE `open_restored_db`, and every
                // failure after it discards the files (see
                // `finish_file_restore`).
                //
                // Item 3: the file is judged by its SIZE before anything
                // is read (a sparse file is refused by its declared
                // length, nothing is touched on disk), then read whole —
                // CAPPED at the limit + 1 — into a Zeroizing buffer,
                // wiped when the arm exits. P7-W3: `symlink_metadata` (the
                // link itself, never its target) and a regular-file
                // check: a FIFO would hang the read forever and `/dev/zero`
                // (or a link to it) has length 0 but fills the memory, so
                // anything that isn't a regular file is refused at once
                // — the link's own type refuses it too (no link is
                // followed). The typed sentences carry no path (no user
                // name can reach a log).
                let meta = std::fs::symlink_metadata(path).map_err(|_| {
                    CoreError::Other("wallet.dat: the file could not be found".to_string())
                })?;
                if meta.is_dir() {
                    return Err(CoreError::Other(
                        "wallet.dat: the path is a folder, not a wallet file".to_string(),
                    ));
                }
                if !meta.file_type().is_file() {
                    return Err(CoreError::Other(
                        "wallet.dat: the path isn't a file".to_string(),
                    ));
                }
                if meta.len() > MAX_WALLET_DAT_BYTES {
                    return Err(CoreError::Other(
                        "wallet.dat: the file is larger than 4 GB and is refused without reading it"
                            .to_string(),
                    ));
                }
                let mut f = std::fs::File::open(path).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        CoreError::Other(
                            "wallet.dat: the file could not be read (no permission)".to_string(),
                        )
                    } else {
                        CoreError::Other("wallet.dat: the file could not be read".to_string())
                    }
                })?;
                // A file that GROWS past the limit after the check above
                // is refused too: the read is capped, and a cap-exceeding
                // result comes back as the same too-large sentence. The
                // buffer is sized up front to the file's own length + 1 (at
                // most the limit + 1) so the read fills it without regrowing
                // it, and it lives in a `Zeroizing` from the first byte —
                // including the too-large refusal below — so no copy of the
                // file's bytes outlives this scope un-wiped (P7-W3 review).
                let cap = ((meta.len() + 1) as usize).min((MAX_WALLET_DAT_BYTES + 1) as usize);
                let mut limited = std::io::Read::take(&mut f, MAX_WALLET_DAT_BYTES + 1);
                let mut read = Zeroizing::new(Vec::new());
                // A big file on a small machine is an answer, not an abort.
                read.try_reserve_exact(cap).map_err(|_| {
                    CoreError::Other("wallet.dat: not enough memory to read the file".to_string())
                })?;
                std::io::Read::read_to_end(&mut limited, &mut read).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        CoreError::Other(
                            "wallet.dat: the file could not be read (no permission)".to_string(),
                        )
                    } else {
                        CoreError::Other("wallet.dat: the file could not be read".to_string())
                    }
                })?;
                if read.len() > MAX_WALLET_DAT_BYTES as usize {
                    return Err(CoreError::Other(
                        "wallet.dat: the file is larger than 4 GB and is refused without reading it"
                            .to_string(),
                    ));
                }
                let bytes = read;
                // The file's OWN passphrase (Core's lock on it) — NOT the
                // new wallet's vault password, which arrives in
                // `req.password`. An encrypted file with none is refused
                // BEFORE the KDF rounds: the importer treats an empty
                // password as just another wrong one, so "it needs a
                // password" has to come from here (the pre-check reads the
                // file's structure only — no key material, no KDF).
                //
                // P6-X148: the same password for both wallets is refused when
                // the file has no lock: nothing would ever have checked what
                // was typed (once), and a slip would lock the new wallet.
                let pw = password.as_ref().cloned();
                let same = pw
                    .as_ref()
                    .is_some_and(|p| p.as_bytes() == req.password.as_bytes());
                if pw.is_none() || same {
                    let locked = import::wallet_dat_is_encrypted(&bytes).map_err(map_import)?;
                    if pw.is_none() && locked {
                        return Err(CoreError::Other(
                            "wallet.dat: the file is locked and a password is needed to open it"
                                .to_string(),
                        ));
                    }
                    if same && !locked {
                        return Err(CoreError::Other(
                            "wallet.dat: the file has no password, so the one entered can't be checked. Leave it empty and choose a new password"
                                .to_string(),
                        ));
                    }
                }
                // The importer's typed errors map one to one through
                // `map_import` (wrong password; not a wallet file; damaged
                // or not fully written while Core has it open; unsupported
                // kinds — see the pinned test in core.rs).
                let res = import::import_wallet_dat(
                    &bytes,
                    &self.params,
                    pw.as_ref().map(|p| p.as_str()).unwrap_or(""),
                    |_| true,
                )
                .map_err(map_import)?;
                let mut info = self.finish_file_restore(req, res)?;
                // Always carried for this source (card P7-W2): the
                // imported wallet and Core's own wallet diverge from now
                // on.
                info.warnings
                    .push(crate::api::WALLET_DAT_ONE_WALLET_WARNING.to_string());
                Ok(info)
            }
            RestoreSource::Wif(wif) => {
                // B3's standalone WIF importer (full-history birthday: v0's
                // restore carries no user date). Parse before creating files.
                let imp = import_wif(wif, &self.params, None, None).map_err(map_import)?;

                let (db, path) = self.open_restored_db(&req.name)?;
                // Store the original WIF string — it round-trips exactly.
                let secrets =
                    VaultSecrets::new(Vec::new(), Vec::new(), vec![wif.as_bytes().to_vec()]);
                let r =
                    persist_wif_restore(&db, req.password.as_bytes(), &self.params, &secrets, &imp);
                if let Err(e) = r {
                    drop(db);
                    discard_wallet_files(&path);
                    return Err(e);
                }
                if let Err(e) = persist_scan_from(&db, self.cfg.network, true) {
                    drop(db);
                    discard_wallet_files(&path);
                    return Err(e);
                }
                let db = write_restore_birthday(db, &path, req.birthday)?;
                self.activate(db, &req.name, None, Some(imp.account), secrets)?;
                self.wallet_info(&req.name, None)
            }
        }
    }

    /// P7-W2: the tail shared by the dump-file and the `wallet.dat`
    /// restores — both run a B3 importer on the file content and then the
    /// SAME persistence, which this helper factors out of the dump arm so
    /// the two sources share it (no copy): re-encode the imported WIFs,
    /// persist the vault payload + labels + scan ranges + birthday,
    /// rebuild the keychain from the HD section, activate, and report —
    /// the importer's warning lines included. The file was parsed BEFORE
    /// any file was created (in the arm that called), so a failed persist
    /// discards the files and the store ends up untouched: a refused,
    /// failed or cancelled import leaves no wallet file.
    fn finish_file_restore(
        &mut self,
        req: &RestoreWallet,
        res: import::ImportResult,
    ) -> Result<WalletInfo, CoreError> {
        // Re-encode the imported WIFs for the vault (deterministic:
        // same key bytes + compression flag + network → same WIF).
        let wifs: Vec<Vec<u8>> = res
            .imported
            .keys()
            .map(|k| wif_encode(&k.bytes(), k.is_compressed(), &self.params).into_bytes())
            .collect();
        let (mn, pass) = res
            .hd
            .as_ref()
            .map(|h| {
                (
                    h.mnemonic.words().as_str().as_bytes().to_vec(),
                    h.passphrase.as_str().as_bytes().to_vec(),
                )
            })
            .unwrap_or_default();
        let mut secrets = VaultSecrets::new(mn, pass, wifs);

        let (db, db_path) = self.open_restored_db(&req.name)?;
        let r = persist_dump_restore(
            &db,
            req.password.as_bytes(),
            &self.params,
            &res,
            &mut secrets,
        );
        if let Err(e) = r {
            drop(db);
            discard_wallet_files(&db_path);
            return Err(e);
        }
        if let Err(e) = persist_scan_from(&db, self.cfg.network, true) {
            drop(db);
            discard_wallet_files(&db_path);
            return Err(e);
        }
        // The importer's own birthday (derived from the file's account
        // timestamps) stands unless the request carries an explicit one,
        // which takes precedence (decision 4).
        let db = write_restore_birthday(db, &db_path, req.birthday)?;

        // Rebuild the keychain from the restored HD section (B3 already
        // cross-checked mnemonic ↔ seed ↔ xprv ↔ xpub).
        let keychain = res
            .hd
            .as_ref()
            .map(|h| {
                Keychain::from_mnemonic(&h.mnemonic, h.passphrase.as_str(), &self.params)
                    .map_err(map_key)
            })
            .transpose()?;
        self.activate(db, &req.name, keychain, Some(res.imported), secrets)?;
        let mut info = self.wallet_info(&req.name, None)?;
        // Fable F6 / card P3-H10 decision 2: surface the restore warning
        // lines (missing accounts, un-restored P2SH scripts) in the CLI
        // result.
        info.warnings = res.warnings;
        Ok(info)
    }

    // ------------------------------------------------------------------
    // lock / unlock (api.rs rows 519 / 514)

    /// Unlock: password → B1's vault load → the derived material held in
    /// process memory for as long as the wallet stays unlocked.
    ///
    /// P6-V17b (finding 066): the password alone. A wallet with two-step
    /// unlock on answers `SecondFactorRequired` and stays locked — see
    /// [`Self::unlock_with_code`].
    pub(crate) fn unlock(&mut self, password: &[u8]) -> Result<(), CoreError> {
        self.unlock_with_code(password, None).map(|_| ())
    }

    /// Open the vault with `password` and hand back its secrets, changing
    /// nothing (one KDF run). A wrong password is the typed `WrongPassword`
    /// (the AEAD tag check); no wallet is `NoWallet`.
    pub(crate) fn open_vault(&self, password: &[u8]) -> Result<VaultSecrets, CoreError> {
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        db.load_vault(password).map_err(map_store)
    }

    /// Make the wallet unlocked from freshly opened `secrets` (the caller
    /// has checked the password, and the code where one is needed): drop
    /// any earlier key material, rebuild it (the xpub row is checked
    /// against the vault there), and open the spending window — an unlock
    /// presents the proof that opens one (P6-V17a,
    /// [`crate::lock_state::UNLOCK_OPENS_WINDOW`]). Drafts are kept: the
    /// legacy `confirm(draft, password)` comes through here with its own
    /// draft waiting. A refused unlock leaves the wallet fully locked.
    pub(crate) fn enter_unlocked(
        &mut self,
        secrets: VaultSecrets,
        password: &[u8],
    ) -> Result<(), CoreError> {
        self.clear_keys();
        match self.materialize(secrets) {
            Ok(Some(row)) => self.bind_watch_only_xpub(password, &row),
            Ok(None) => {}
            Err(e) => {
                self.lock();
                return Err(e);
            }
        }
        if crate::lock_state::UNLOCK_OPENS_WINDOW {
            self.open_window();
        }
        Ok(())
    }

    /// P6-V16c (finding 047): compare the plain account-xpub row with the
    /// vault. The row sits outside the encryption (it lets the wallet show
    /// balances and derive addresses while locked), so it is only a
    /// convenience copy; the vault is the authority:
    ///
    /// - a wallet with words: the keychain's own account key must equal the
    ///   row (and the vault's bound copy, when it has one);
    /// - a watch-only wallet: the copy bound into its vault must equal the
    ///   row;
    /// - a watch-only vault written before the binding existed has no copy:
    ///   [`XpubBinding::bind`] asks the caller to bind the row now (trust on
    ///   first unlock, once);
    /// - a wallet made only from imported keys has no row, so one that
    ///   appears was planted.
    ///
    /// Any mismatch is the typed `WalletFileChanged`. Nothing is repaired.
    /// P6-X17: the answer carries the row text it checked
    /// ([`XpubBinding::row`]), so the caller builds from that text and never
    /// reads the row a second time.
    fn check_xpub_binding(
        &self,
        secrets: &VaultSecrets,
        keychain: Option<&Keychain>,
    ) -> Result<XpubBinding, CoreError> {
        let row = match self.db.as_ref() {
            Some(db) => Self::read_xpub_row(db)?,
            None => None,
        };
        let bound = secrets.account_xpub();
        if let Some(kc) = keychain {
            let derived = kc
                .xpub_for_account(DEFAULT_ACCOUNT)
                .map_err(map_key)?
                .to_string();
            let row_ok = row.as_deref() == Some(derived.as_str());
            let bound_ok = bound.is_none_or(|b| b == derived);
            return if row_ok && bound_ok {
                Ok(XpubBinding { row, bind: None })
            } else {
                Err(CoreError::WalletFileChanged)
            };
        }
        let bind = match (bound, row.as_deref()) {
            (Some(b), Some(r)) if b == r => None,
            (Some(_), _) => return Err(CoreError::WalletFileChanged),
            (None, None) => None,
            // No words and no bound copy, but a row: an older watch-only
            // vault (empty secrets) binds it; imported keys never had one.
            (None, Some(r)) if secrets.imported_wifs().is_empty() => Some(r.to_owned()),
            (None, Some(_)) => return Err(CoreError::WalletFileChanged),
        };
        Ok(XpubBinding { row, bind })
    }

    /// P6-V16c (finding 047): bind an older watch-only vault's xpub row into
    /// the vault (one in-place vault update, once). Best-effort: the unlock
    /// already succeeded, so a failed write is one log line and the next
    /// unlock tries again.
    fn bind_watch_only_xpub(&mut self, password: &[u8], row: &str) {
        let Some(db) = self.db.as_ref() else {
            return;
        };
        let bound: Result<Result<(), ()>, StoreError> = db.update_vault(password, |s| {
            s.set_account_xpub(Some(row.to_owned()));
            Ok(())
        });
        match bound {
            Ok(_) => {
                if let Some(s) = self.secrets.as_mut() {
                    s.set_account_xpub(Some(row.to_owned()));
                }
            }
            Err(e) => eprintln!("raptor-lite: could not bind the account xpub into the vault: {e}"),
        }
    }

    /// Lock: wipe every derived secret — exactly what goes:
    /// `VaultSecrets` zeroizes its mnemonic / passphrase / WIF payloads on
    /// drop; `Keychain` erases its stored master scalar in place
    /// (`non_secure_erase` in its `Drop` — secp256k1's `SecretKey` does not
    /// zeroize on drop); every `ImportedKey` scalar is erased in place when
    /// the account drops (`wipe_all` through `values_mut`: the only copy of
    /// each scalar). The map's keys are public Hash160s, so no secret sits
    /// there (P6-F006 item 3). Transient copies handed out by other entry points (e.g.
    /// `export_words` results) are `Zeroizing` and wipe on their own drop.
    /// Public material (the xpub-derived watch-only cache, gap counters,
    /// the DB handle) survives by design — it is rebuildable from the xpub
    /// row and the stored keys.
    ///
    /// P6-V17a (finding 011): a lock also closes the spending window and
    /// drops every draft awaiting confirmation. A draft must never be
    /// confirmable straight after an unlock without its owner seeing it
    /// again; the GUI closes an open review sheet on every lock.
    pub(crate) fn lock(&mut self) {
        self.clear_keys();
        self.spend_window = None;
        // P6-X01 (closing-review finding 104): the entries of sends being
        // broadcast right now (`confirming`) stay. They hold no secret and
        // can never be confirmed again; they are what holds the send's
        // change index (and, with the ledger record, its coins) until the
        // broadcast returns — `release_confirmed` or the expiry purge
        // removes them. Before, a lock in that wait (up to 30 s) dropped
        // the hold, and a send made right after the unlock could reuse it.
        // Every draft still awaiting confirmation goes, as before.
        self.drafts.retain(|_, d| d.confirming);
        // P6-V06-R: the remembered fee refusal goes with the drafts — a
        // "Send again at Priority" is never built from before a lock. That
        // covers a send in flight too: its kept entry forgets the request,
        // so a refusal that arrives after the lock offers nothing.
        for d in self.drafts.values_mut() {
            d.resend = None;
        }
        self.refused_for_fee = None;
        // P6-V24a: the pending consolidation plan goes with the drafts (it
        // is reviewed again after the unlock); a confirmed run holds signed
        // transactions only and keeps going.
        self.consolidation.plan = None;
        // P6-V17b: a setup in progress dies with the lock (its secret is
        // wiped on drop); nothing of it was written.
        self.pending_setup = None;
        // P6-G01 (finding 045): a change_password whose post-commit WAL
        // checkpoint stayed busy (a reader during a sync) left the
        // pre-change envelope in the WAL. The wallet is now locked and the
        // vault connection is quiet — finish that checkpoint here. A
        // failure is one log line, never an error: the lock itself already
        // succeeded, and the next quiet moment retries.
        if let Some(db) = self.db.as_ref()
            && let Err(e) = db.run_pending_checkpoint()
        {
            eprintln!("raptor-lite: pending WAL checkpoint still busy on lock: {e}");
        }
    }

    /// Drop (and wipe) the key material only: the secrets, the keychain and
    /// the imported keys. [`Self::lock`] is the whole lock; an unlock that
    /// replaces the material calls this, so the drafts and the window stay.
    fn clear_keys(&mut self) {
        self.secrets = None;
        self.keychain = None;
        self.imported = None;
        self.watch_changed();
    }

    /// P6-V41a (finding 057 item 1): the watch set's in-memory inputs
    /// changed — the next [`crate::spv::cached_watch_set`] rebuilds.
    pub(crate) fn watch_changed(&mut self) {
        self.watch_rev = self.watch_rev.wrapping_add(1);
        self.watch_cache = None;
    }

    /// Export the BIP39 mnemonic words of the active wallet (P5-C1-2,
    /// closed lane).
    ///
    /// The KDF re-runs exactly like [`Self::unlock`] (one derivation per
    /// operation — Fable F13): a wrong password fails with the typed
    /// `WrongPassword` at the AEAD tag check, before any word is read.
    /// An xpub or WIF restore stores a vault WITHOUT words, so those
    /// wallets answer the typed `NoWords`. Unlike `unlock` this does NOT
    /// materialize the keychain — the runtime's unlocked state is
    /// untouched. The returned vec is `Zeroizing` (wiped on drop; no
    /// `Debug` of the material — AGENTS rule 8).
    ///
    /// P6-V17b (finding 066): the password alone. A wallet with two-step
    /// unlock on answers `SecondFactorRequired` — see
    /// [`Self::export_words_with_code`].
    pub(crate) fn export_words(
        &mut self,
        password: &[u8],
    ) -> Result<Zeroizing<Vec<String>>, CoreError> {
        self.export_words_with_code(password, None)
    }

    /// Change the wallet password (P5-C1-2 decision 2, closed lane):
    /// B1 re-encrypts the stored vault blob under `new_password` with a
    /// fresh nonce in ONE database transaction (PLAN §6.2). Verifying the
    /// old password first means a wrong old password is the typed
    /// `WrongPassword` and the row is untouched (rollback on error). The
    /// in-memory material is unaffected — the same secrets were
    /// re-encrypted, so an unlocked runtime keeps working; the next
    /// `unlock` needs the new password.
    ///
    /// P6-V17b (finding 066): the passwords alone. A wallet with two-step
    /// unlock on answers `SecondFactorRequired` and nothing changes — see
    /// [`Self::change_password_with_code`].
    ///
    /// P6-V09 (finding 064): the NEW password must meet the rule
    /// ([`crate::password_rule`]); a refusal is `WeakPassword`, checked
    /// before any KDF run, and the row is untouched. The old password is
    /// never judged — an existing wallet always opens with it.
    pub(crate) fn change_password(
        &mut self,
        old_password: &[u8],
        new_password: &[u8],
    ) -> Result<(), CoreError> {
        self.change_password_with_code(old_password, new_password, None)
    }

    /// Rebuild the in-memory material from freshly loaded vault secrets.
    ///
    /// P6-V16c (finding 047): before anything is kept, the plain xpub row is
    /// checked against the vault ([`Self::check_xpub_binding`]). A mismatch
    /// refuses with `WalletFileChanged`: the wallet stays locked, the cache
    /// built from that row is dropped and receive calls refuse for the rest
    /// of this run. `Ok(Some(row))` = an older watch-only vault whose row
    /// the caller should bind.
    fn materialize(&mut self, secrets: VaultSecrets) -> Result<Option<String>, CoreError> {
        let mut keychain = None;
        if !secrets.mnemonic().is_empty() {
            // P6-W1: the transient word/passphrase copies are Zeroizing
            // (wiped on drop) — the keychain holds its own master copy.
            let words = Zeroizing::new(String::from_utf8_lossy(secrets.mnemonic()).into_owned());
            let m = Mnemonic::from_words(words.as_str()).map_err(map_key)?;
            let pass =
                Zeroizing::new(String::from_utf8_lossy(secrets.bip39_passphrase()).into_owned());
            keychain =
                Some(Keychain::from_mnemonic(&m, pass.as_str(), &self.params).map_err(map_key)?);
        }
        let mut imported = None;
        if !secrets.imported_wifs().is_empty() {
            let mut acc = ImportedAccount::new();
            for w in secrets.imported_wifs() {
                let s = std::str::from_utf8(w.as_slice()).map_err(|_| {
                    CoreError::Other("imported WIF payload is not valid UTF-8".into())
                })?;
                let (bytes, compressed) = decode_wif(s, &self.params).map_err(map_import)?;
                acc.ingest(&bytes, compressed).map_err(map_key)?;
            }
            imported = Some(acc);
        }
        let checked = match self.check_xpub_binding(&secrets, keychain.as_ref()) {
            Ok(checked) => checked,
            Err(e) => {
                if matches!(e, CoreError::WalletFileChanged) {
                    self.watch_only = None;
                    self.file_changed = true;
                    self.watch_changed();
                }
                return Err(e);
            }
        };
        #[cfg(test)]
        if let Some(db) = self.db.as_ref() {
            tests::after_xpub_check(db);
        }
        // The row is verified: receive calls work again, and the cache is
        // rebuilt from it. P6-X05 (finding 120): always, not only when an
        // earlier refusal dropped the cache. A cache built at start from a
        // row that was swapped then, and put back before this unlock, would
        // otherwise outlive the check and serve the locked wallet. The new
        // cache is built before anything is replaced, so a failure here
        // leaves the runtime as it was. P6-X17: from the very text the check
        // verified, not a second read (a row rewritten between the two
        // reads would have given the locked wallet an unverified cache).
        if self.db.is_some() {
            let cache = checked
                .row
                .as_deref()
                .map(|x| WatchOnly::from_xpub(x, DEFAULT_ACCOUNT, &self.params))
                .transpose()
                .map_err(map_key)?;
            self.watch_only = cache;
        }
        self.file_changed = false;
        // P4-B5-F1: every unlock re-registers the imported addresses' rows
        // (idempotent `INSERT OR IGNORE`) — this heals wallets restored
        // before the card: their first unlock after the upgrade gains the
        // rows the ledger relevance gate and the locked `watch_set` read.
        if let (Some(db), Some(acc)) = (self.db.as_ref(), imported.as_ref()) {
            persist_imported_addresses(db, acc, &self.params)?;
        }
        self.keychain = keychain;
        self.imported = imported;
        self.secrets = Some(secrets);
        self.watch_changed();
        Ok(checked.bind)
    }

    // ------------------------------------------------------------------
    // receive address (P5-FX-019a: `current` vs `new`)

    /// A WIF-only (no xpub row) wallet's receive address (P4-B5-F1 decision
    /// 4): UNLOCKED, every call returns the SAME first imported address —
    /// the row restore/unlock registered under [`IMPORTED_ACCOUNT`]
    /// (smallest vault position first). It writes no row and advances no
    /// counter. LOCKED, there is no vault material, so "no address source"
    /// (B5-1's loud-fail — the CLI turns it into exit 3 plus the unlock
    /// hint). Shared by [`Self::receive_address`],
    /// [`Self::current_receive_address`] and [`Self::new_receive_address`].
    fn wif_receive(&self) -> Result<Address, CoreError> {
        if self.file_changed {
            return Err(CoreError::WalletFileChanged);
        }
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        if let Some(acc) = self.imported.as_ref() {
            // Unlocked WIF-only: the FIRST imported row, by vault position.
            // No row write, no counter advance.
            let row: Option<String> = db
                .conn()
                .query_row(
                    "SELECT address FROM addresses WHERE account = ?1\n             ORDER BY derivation_index LIMIT 1",
                    rusqlite::params![IMPORTED_ACCOUNT as i64],
                    |r| r.get(0),
                )
                .map_err(|e| map_store(StoreError::Db(e)))?;
            match row {
                Some(s) => {
                    // P6-V16c (finding 047): the `addresses` table is as
                    // plain as the xpub row — the stored address must be
                    // one of the imported keys' own.
                    let own = acc.addresses(&self.params).map_err(map_key)?;
                    if !own.contains(&s) {
                        return Err(CoreError::WalletFileChanged);
                    }
                    Address::parse(&s, &self.params).map_err(|e| CoreError::Other(e.to_string()))
                }
                // A file restored before P4-B5-F1 whose heal has not run
                // yet cannot get here (`materialize` writes the rows before
                // `imported` becomes Some) — the typed fallback stands.
                None => self.derive_external(0),
            }
        } else {
            // Locked WIF-only: no address source (B5-1's loud-fail — the
            // CLI turns it into exit 3 plus the --password hint).
            self.derive_external(0)
        }
    }

    /// Persist one allocated external address: insert the row, advance the
    /// persisted counter and widen the gap scan window (a v0 allocated
    /// address is a known address — P3 refines it with tx data). Shared by
    /// [`Self::receive_address`], [`Self::current_receive_address`] and
    /// [`Self::new_receive_address`].
    fn persist_external(&mut self, index: u32, addr: &Address) -> Result<(), CoreError> {
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        db.conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address)\n             VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    DEFAULT_ACCOUNT as i64,
                    CHAIN_EXTERNAL,
                    index as i64,
                    addr.display(&self.params)
                ],
            )
            .map_err(|e| map_store(StoreError::Db(e)))?;
        db.settings_set(
            &format!("counter/{DEFAULT_ACCOUNT}/external"),
            &(index + 1).to_string(),
        )
        .map_err(map_store)?;
        self.gap.mark_used(false, index);
        Ok(())
    }

    /// The lowest-index ALLOCATED external address (account 0, chain 0) with
    /// no `utxos` row — the lowest one never paid. `None` when no allocated
    /// external address is unpaid (nothing allocated, or every one paid).
    /// Read-only: it allocates nothing (P5-FX-019a).
    ///
    /// P6-V16c (finding 047): the `addresses` table is as plain as the xpub
    /// row, so the stored text is not trusted — the address at that index
    /// is derived again ([`Self::derive_external`]) and must match, else
    /// `WalletFileChanged`.
    fn first_unpaid_external(&self) -> Result<Option<Address>, CoreError> {
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        // `query_row` reports a zero-row result as `QueryReturnedNoRows`
        // (never `Ok(None)`) — a fresh wallet has no allocated address yet,
        // which is the NORMAL "none" case here, not a fault.
        let row: Option<(String, i64)> = match db
            .conn()
            .query_row(
                "SELECT a.address, a.derivation_index FROM addresses a\n             WHERE a.account = ?1 AND a.chain = ?2\n               AND NOT EXISTS (SELECT 1 FROM utxos u WHERE u.address = a.address)\n             ORDER BY a.derivation_index ASC\n             LIMIT 1",
                rusqlite::params![DEFAULT_ACCOUNT as i64, CHAIN_EXTERNAL],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(map_store(StoreError::Db(e))),
        };
        match row {
            Some((s, index)) => {
                // P6-X24: a stored text that is no address of this network
                // cannot be the wallet's own: a changed file, like a
                // mismatch (was the generic error).
                let stored =
                    Address::parse(&s, &self.params).map_err(|_| CoreError::WalletFileChanged)?;
                let index = u32::try_from(index).map_err(|_| CoreError::WalletFileChanged)?;
                // P6-X17 round 2: a real index is a normal child number,
                // as in `receive_addresses` (2^31 and up was an `Other`
                // key error). P6-X62: and below the derivation cap.
                ChildNumber::from_normal_idx(index).map_err(|_| CoreError::WalletFileChanged)?;
                if index >= MAX_DERIVATION_INDEX {
                    return Err(CoreError::WalletFileChanged);
                }
                if self.derive_external(index)? != stored {
                    return Err(CoreError::WalletFileChanged);
                }
                Ok(Some(stored))
            }
            None => Ok(None),
        }
    }

    /// Next unused external address for the default account, **local only**:
    /// derive, persist, advance the persisted counter. No network broadcast
    /// (P3 wires peers). Works while locked for an xpub wallet — derivation
    /// is public (the xpub row).
    ///
    /// P5-FX-019a: the production GUI/CLI now use
    /// [`Self::current_receive_address`] / [`Self::new_receive_address`];
    /// this v0 entry point (api.rs row 546) is kept for the frozen-signature
    /// callers (test helpers) and always allocates a fresh external index —
    /// with NO unused-run brake (see [`Self::new_receive_address`]).
    ///
    /// WIF-only exception (P4-B5-F1 decision 4): see [`Self::wif_receive`].
    pub(crate) fn receive_address(&mut self, label: Option<&str>) -> Result<Address, CoreError> {
        let addr = if self.watch_only.is_none() {
            self.wif_receive()?
        } else {
            let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
            let index = allocatable(next_external_index(db)?)?;
            let a = self.derive_external(index)?;
            self.persist_external(index, &a)?;
            a
        };
        if let Some(l) = label
            && !l.is_empty()
        {
            let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
            // P6-BOOK-1: the address is ours (just persisted above) — the
            // row is kind `own`, never a sendable contact.
            upsert_label_row(db, &addr.display(&self.params), l, "own")?;
        }
        Ok(addr)
    }

    /// The lowest ALLOCATED external address that has never been paid
    /// (P5-FX-019a, the owner's D7): the address the Receive screen shows on
    /// entry. It allocates **only** when there is none (nothing allocated,
    /// or every allocated address already paid) — so a plain read neither
    /// burns an address nor advances the persisted counter (Fable 019).
    ///
    /// A WIF-only wallet has no derivation: it returns its single imported
    /// address (see [`Self::wif_receive`]).
    pub(crate) fn current_receive_address(&mut self) -> Result<Address, CoreError> {
        if self.watch_only.is_none() {
            return self.wif_receive();
        }
        if let Some(addr) = self.first_unpaid_external()? {
            // The lowest allocated, never-paid address: return it as-is —
            // write nothing, leave the counter alone.
            return Ok(addr);
        }
        // Nothing to show (no allocation, or every one paid): allocate the
        // next. `first_unpaid_external` found no unpaid address, so the
        // unused run is empty and this cannot hit the 20-address brake.
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let index = allocatable(next_external_index(db)?)?;
        let addr = self.derive_external(index)?;
        self.persist_external(index, &addr)?;
        Ok(addr)
    }

    /// Allocate a FRESH receive address (P5-FX-019a, the owner's D7): the
    /// "New address" action. Like [`Self::receive_address`] it derives,
    /// persists and advances the counter — but it refuses with
    /// [`CoreError::TooManyUnused`] when [`MAX_UNUSED_EXTERNAL`] consecutive
    /// external addresses are already unused, so the run of handed-out
    /// addresses stays inside the words-restore gap (50).
    ///
    /// A WIF-only wallet has no derivation or counter: it returns its single
    /// imported address (the brake does not apply — see [`Self::wif_receive`]).
    pub(crate) fn new_receive_address(&mut self) -> Result<Address, CoreError> {
        if self.watch_only.is_none() {
            return self.wif_receive();
        }
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let unused = count_unused_external(db)?;
        if unused >= MAX_UNUSED_EXTERNAL {
            return Err(CoreError::TooManyUnused { count: unused });
        }
        let index = allocatable(next_external_index(db)?)?;
        let addr = self.derive_external(index)?;
        self.persist_external(index, &addr)?;
        Ok(addr)
    }

    /// Where this wallet's new addresses come from (P6-X74): the GUI reads
    /// it before "New address". Read-only — no key is used, nothing is
    /// written.
    ///
    /// - `hd_chain`: the account xpub row exists — the same row the
    ///   watch-only cache [`Self::new_receive_address`] derives from is
    ///   built from (no row = the WIF-only branch, [`Self::wif_receive`]).
    /// - `imported_keys`: an [`IMPORTED_ACCOUNT`] address row exists (the
    ///   restore writes them and every unlock re-writes them), or the
    ///   unlocked imported account holds a key.
    /// - `words`: the keychain is loaded (it is built from the vault's
    ///   words, so only an unlocked words-holding wallet has one).
    /// - `imported_warning_seen`: [`IMPORTED_WARNING_KEY`] is set.
    pub(crate) fn address_source(&self) -> Result<AddressSource, CoreError> {
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let hd_chain = Self::read_xpub_row(db)?.is_some();
        let imported_rows: bool = db
            .conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM addresses WHERE account = ?1)",
                rusqlite::params![IMPORTED_ACCOUNT as i64],
                |r| r.get(0),
            )
            .map_err(|e| map_store(StoreError::Db(e)))?;
        let imported_keys = imported_rows
            || self
                .imported
                .as_ref()
                .is_some_and(|a| a.keys().next().is_some());
        let imported_warning_seen = db
            .settings_get(IMPORTED_WARNING_KEY)
            .map_err(map_store)?
            .as_deref()
            == Some("1");
        Ok(AddressSource {
            hd_chain,
            imported_keys,
            words: self.keychain.is_some(),
            imported_warning_seen,
        })
    }

    /// Record that the imported-key warning was acknowledged (P6-X74): one
    /// settings row in this wallet's own file, so the warning shows once
    /// per wallet and travels with the file. No key, address or counter is
    /// touched.
    pub(crate) fn acknowledge_imported_key_warning(&mut self) -> Result<(), CoreError> {
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        db.settings_set(IMPORTED_WARNING_KEY, "1")
            .map_err(map_store)
    }

    /// Set or delete the address book label for `address` (P5-C1-1
    /// decision 1): `Some(label)` upserts the row, `None` deletes it —
    /// the same table B3's importers and [`Self::receive_address`] write,
    /// and the one history labels resolve through (P3-B4-1). No wallet
    /// is a typed [`CoreError::NoWallet`].
    ///
    /// P5-FX-025: a label is validated before it reaches the DB —
    /// 1–64 visible characters, no control characters — a violation is
    /// the typed [`CoreError::BadLabel`] (the GUI mirrors the check in its
    /// form, but this is the single authority).
    ///
    /// P6-BOOK-1 (contract change): every write carries the row's `kind` —
    /// `own` when the address is the wallet's own (it has a row in the
    /// `addresses` table: allocated, watch-only or imported), else
    /// `contact`. Overwriting an existing CONTACT name needs the explicit
    /// `replace` flag (the GUI asks first); without it the typed
    /// [`CoreError::LabelAlreadySaved`] names the saved name. Own-address
    /// labels upsert without the flag.
    pub(crate) fn set_label(
        &mut self,
        address: &Address,
        label: Option<&str>,
        replace: bool,
    ) -> Result<(), CoreError> {
        if let Some(l) = label
            && let Some(e) = label_name_error(l)
        {
            return Err(CoreError::BadLabel(e));
        }
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let s = address.display(&self.params);
        let res: Result<(), CoreError> = match label {
            Some(l) => {
                // The overwrite guard (P6-BOOK-1) applies to contact names
                // only: an existing `contact` row refuses a new name until
                // the caller passes `replace`. Own-address labels (the
                // wallet's own) upsert freely.
                let existing: Option<(String, String)> = match db.conn().query_row(
                    "SELECT label, kind FROM address_book WHERE address = ?1",
                    rusqlite::params![s],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                ) {
                    Ok(v) => Some(v),
                    Err(rusqlite::Error::QueryReturnedNoRows) => None,
                    Err(e) => return Err(map_store(StoreError::Db(e))),
                };
                if let Some((name, kind)) = &existing
                    && kind == "contact"
                    && !replace
                {
                    return Err(CoreError::LabelAlreadySaved {
                        existing: name.clone(),
                    });
                }
                let ours = address_is_ours(db, &s)?;
                upsert_label_row(db, &s, l, if ours { "own" } else { "contact" })
            }
            None => db
                .conn()
                .execute(
                    "DELETE FROM address_book WHERE address = ?1",
                    rusqlite::params![s],
                )
                .map(|_| ())
                .map_err(|e| map_store(StoreError::Db(e))),
        };
        res?;
        Ok(())
    }

    /// The address book's CONTACT half (P6-BOOK-1, contract change):
    /// labels on addresses that are not the wallet's own, address →
    /// label, ordered by address. Own-address labels come from
    /// [`Self::own_labels`]. A stored row that no longer parses as an
    /// address is corrupt wallet data: a typed error, not a skip.
    pub(crate) fn address_book(&self) -> Result<Vec<(Address, String)>, CoreError> {
        self.book_kind("contact")
    }

    /// The address book's OWN half (P6-BOOK-1, contract change): labels
    /// on the wallet's own addresses (dump-import, `receive_address`,
    /// tx-detail edits — kind `own`), address → label, ordered by
    /// address. Same no-wallet and corrupt-data rules as
    /// [`Self::address_book`].
    pub(crate) fn own_labels(&self) -> Result<Vec<(Address, String)>, CoreError> {
        self.book_kind("own")
    }

    /// The receiving addresses (P6-V11, Fable 015): account 0's EXTERNAL
    /// chain (change is never listed), newest index first, `limit` rows
    /// from `offset`. One query: `addresses` LEFT JOIN the book's `own`
    /// rows, plus aggregates over the `utxos` rows that paid each address.
    /// `used` = any `utxos` row (spent rows stay — `spent_by_txid`), the
    /// test [`count_unused_external`] uses; the payment count and the
    /// received total skip asset coins and conflicted / dropped txs. A
    /// stored address that no longer parses (junk, another network's) is a
    /// changed file: `WalletFileChanged` (P6-X24; was the generic error).
    ///
    /// P6-X05 (finding 120): the `addresses` table is as plain as the xpub
    /// row, so the stored text is not trusted here either. Every listed
    /// row's address is derived again at the row's index (the keychain while
    /// unlocked — P6-X17: its external chain key, derived once per call —
    /// else the account key, [`Self::derive_external`]) and must match, and
    /// the index must be a real one (a normal child number); else
    /// the whole call is `WalletFileChanged`, as in
    /// [`Self::first_unpaid_external`]. Nothing is repaired or skipped: a
    /// list with a row left out would hide the change.
    pub(crate) fn receive_addresses(
        &self,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<ReceiveAddress>, CoreError> {
        if self.file_changed {
            return Err(CoreError::WalletFileChanged);
        }
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT a.address, a.derivation_index, b.label,
                        EXISTS (SELECT 1 FROM utxos u WHERE u.address = a.address),
                        (SELECT COUNT(DISTINCT u.txid) FROM utxos u
                           LEFT JOIN transactions t ON t.txid = u.txid
                          WHERE u.address = a.address AND (u.flags & 4) = 0
                            AND COALESCE(t.status, '') NOT IN ('Conflicted', 'Dropped')),
                        (SELECT COALESCE(SUM(u.amount_sat), 0) FROM utxos u
                           LEFT JOIN transactions t ON t.txid = u.txid
                          WHERE u.address = a.address AND (u.flags & 4) = 0
                            AND COALESCE(t.status, '') NOT IN ('Conflicted', 'Dropped')),
                        (SELECT MAX(t.time) FROM utxos u
                           JOIN transactions t ON t.txid = u.txid
                          WHERE u.address = a.address)
                   FROM addresses a
                   LEFT JOIN address_book b ON b.address = a.address AND b.kind = 'own'
                  WHERE a.account = ?1 AND a.chain = ?2
                  ORDER BY a.derivation_index DESC
                  LIMIT ?3 OFFSET ?4",
            )
            .map_err(|e| map_store(StoreError::Db(e)))?;
        let rows = stmt
            .query_map(
                rusqlite::params![
                    DEFAULT_ACCOUNT as i64,
                    CHAIN_EXTERNAL,
                    i64::from(limit),
                    i64::from(offset)
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, bool>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                    ))
                },
            )
            .map_err(|e| map_store(StoreError::Db(e)))?;
        // P6-X17 (P6-X05 review note 3): while unlocked, the external
        // chain's key comes from the keychain once per call, and each row
        // is one public step from it (was: the full path from the master
        // per row, ~0.25 ms a row). Locked, each row goes through
        // [`Self::derive_external`]: the address cache built from the
        // verified row where it already reaches, else one derivation from
        // the account key (P6-X17 round 2: the cache is never grown up to a
        // stored index).
        let secp = Secp256k1::verification_only();
        let unlocked_chain = self
            .keychain
            .as_ref()
            .map(|kc| external_chain_key(kc, &secp))
            .transpose()?;
        let mut out = Vec::new();
        for row in rows {
            let (a, index, label, used, payments, received, last_used) =
                row.map_err(|e| map_store(StoreError::Db(e)))?;
            // P6-X24: text that is no address of this network is a changed
            // row, as in `first_unpaid_external`.
            let address =
                Address::parse(&a, &self.params).map_err(|_| CoreError::WalletFileChanged)?;
            // A real index is a normal BIP32 child number (below 2^31).
            // P6-X62: and below the derivation cap, as the next index is.
            let index = u32::try_from(index).map_err(|_| CoreError::WalletFileChanged)?;
            let child =
                ChildNumber::from_normal_idx(index).map_err(|_| CoreError::WalletFileChanged)?;
            if index >= MAX_DERIVATION_INDEX {
                return Err(CoreError::WalletFileChanged);
            }
            let derived = match &unlocked_chain {
                Some(chain) => chain_address(chain, child, &secp)?,
                None => self.derive_external(index)?,
            };
            if derived != address {
                return Err(CoreError::WalletFileChanged);
            }
            out.push(ReceiveAddress {
                address,
                index,
                label,
                used,
                payments: u32::try_from(payments).unwrap_or(u32::MAX),
                received_sats: u64::try_from(received).unwrap_or(0),
                last_used,
            });
        }
        Ok(out)
    }

    /// One `kind` half of the book (P6-BOOK-1): that kind's rows,
    /// address → label, ordered by address.
    fn book_kind(&self, kind: &str) -> Result<Vec<(Address, String)>, CoreError> {
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let mut stmt = db
            .conn()
            .prepare("SELECT address, label FROM address_book WHERE kind = ?1 ORDER BY address")
            .map_err(|e| map_store(StoreError::Db(e)))?;
        let rows = stmt
            .query_map([kind], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| map_store(StoreError::Db(e)))?;
        let mut out = Vec::new();
        for row in rows {
            let (a, l) = row.map_err(|e| map_store(StoreError::Db(e)))?;
            let addr =
                Address::parse(&a, &self.params).map_err(|e| CoreError::Other(e.to_string()))?;
            out.push((addr, l));
        }
        Ok(out)
    }

    /// Derive the external address at `index`: the keychain while the
    /// wallet is unlocked (P6-V16c, finding 047: never the plain xpub row
    /// when the wallet's own keys are at hand), else the stored xpub row
    /// (a watch-only wallet, or an HD wallet while locked — public
    /// derivation), else the first imported key (needs the unlocked
    /// material). After an unlock found the row changed, it refuses.
    ///
    /// P6-X17 round 2: the stored xpub row's address comes from the
    /// address cache only where the cache already reaches `index`; further
    /// out it is derived straight from the account key and the cache is
    /// left as it is ([`watch_only_external`]). The index often comes from
    /// a stored row, and a planted far index must not make the cache grow
    /// up to it.
    fn derive_external(&self, index: u32) -> Result<Address, CoreError> {
        if self.file_changed {
            return Err(CoreError::WalletFileChanged);
        }
        let s = if let Some(kc) = &self.keychain {
            kc.address(DEFAULT_ACCOUNT, false, index, &self.params)
                .map_err(map_key)?
        } else if let Some(wo) = &self.watch_only {
            return watch_only_external(wo, index, &self.params);
        } else if let Some(k) = self.imported.as_ref().and_then(|a| a.keys().next()) {
            k.address(&self.params).map_err(map_key)?
        } else {
            return Err(CoreError::Other(
                "no address source: wallet has no xpub row and no imported keys".into(),
            ));
        };
        Address::parse(&s, &self.params).map_err(|e| CoreError::Other(e.to_string()))
    }

    // ------------------------------------------------------------------
    // persistence helpers

    /// Open a fresh `<wallets_dir>/<name>.sqlite` (B1 creates + migrates).
    fn open_new_db(&self, name: &str) -> Result<(WalletDb, PathBuf), CoreError> {
        let path = self.wallets_dir.join(format!("{name}.sqlite"));
        let db = WalletDb::create(&path).map_err(map_store)?;
        Ok((db, path))
    }

    /// [`Self::open_new_db`] for a restore or a key import: its FIRST scan is
    /// pending until the runtime declares the scan settled (P6-X77-f1).
    /// The flag is the file's first write, before the keys: a crash or a
    /// power cut in between never leaves a restored wallet without it.
    fn open_restored_db(&self, name: &str) -> Result<(WalletDb, PathBuf), CoreError> {
        let (db, path) = self.open_new_db(name)?;
        if let Err(e) = db.settings_set(crate::send::FIRST_SCAN_PENDING_KEY, "1") {
            // P6-X69f: closed first, Windows does not delete an open file.
            drop(db);
            discard_wallet_files(&path);
            return Err(map_store(e));
        }
        Ok((db, path))
    }

    /// Read the stored account-xpub row.
    ///
    /// v0 shortcut — superseded by the P3-B4 snapshot: single-process read
    /// from B1's keychain storage; the cross-instance flow lands in P3-B4.
    pub(crate) fn read_xpub_row(db: &WalletDb) -> Result<Option<String>, CoreError> {
        let mut stmt = db
            .conn()
            .prepare("SELECT xpub FROM keys WHERE account = ?1 AND chain = ?2 LIMIT 1")
            .map_err(|e| map_store(StoreError::Db(e)))?;
        let mut rows = stmt
            .query_map(
                rusqlite::params![DEFAULT_ACCOUNT as i64, CHAIN_EXTERNAL],
                |r| r.get::<_, Option<String>>(0),
            )
            .map_err(|e| map_store(StoreError::Db(e)))?;
        match rows.next() {
            Some(row) => Ok(row.map_err(|e| map_store(StoreError::Db(e)))?),
            // No keys rows at all (WIF-only wallet) — an empty table is not
            // an error.
            None => Ok(None),
        }
    }

    /// Move the open DB into the runtime and mark the wallet unlocked
    /// (the caller holds the fresh `VaultSecrets`).
    fn activate(
        &mut self,
        db: WalletDb,
        name: &str,
        keychain: Option<Keychain>,
        imported: Option<ImportedAccount>,
        secrets: VaultSecrets,
    ) -> Result<(), CoreError> {
        let xpub = Self::read_xpub_row(&db)?;
        self.watch_only = xpub
            .as_ref()
            .map(|x| WatchOnly::from_xpub(x, DEFAULT_ACCOUNT, &self.params))
            .transpose()
            .map_err(map_key)?;
        self.secrets = Some(secrets);
        self.keychain = keychain;
        self.imported = imported;
        self.db = Some(db);
        self.watch_changed();
        self.wallet_name = Some(name.to_string());
        // P6-V17a: a create or a restore presents the password, like an
        // unlock — the spending window opens.
        self.spend_window = None;
        if crate::lock_state::UNLOCK_OPENS_WINDOW {
            self.open_window();
        }
        // PLAN §3.13: a restore persists the dump's chain counters just
        // before this call — seed the gap window from them so the restored
        // wallet watches its counter range immediately, not only 0..50
        // (P4F-21; a create/xpub/WIF restore carries no counters and stays
        // at 0..50).
        self.seed_gap_from_counters()?;
        self.note_first_scan();
        Ok(())
    }

    /// P6-X153: what the screens read before a send ([`crate::spv::spv_first_scan_pending`]),
    /// from the wallet that just became the open one. An unreadable flag
    /// counts as set, as the sends read it.
    fn note_first_scan(&self) {
        let pending = self
            .db
            .as_ref()
            .is_some_and(|db| crate::send::first_scan_pending(db).unwrap_or(true));
        crate::spv::set_first_scan_pending(pending);
    }

    /// P6-V23 (finding 065 A): move a restored backup's database into the
    /// runtime **locked** — the way `start` finds a wallet that is already
    /// on disk, not the way a create or a words restore leaves it. No key
    /// material is held, no spending window opens, and the normal unlock
    /// (with the code when two-step unlock is on) follows. Everything that
    /// can fail is read before the runtime changes, so a refusal leaves the
    /// runtime as it was and the caller can remove the file.
    pub(crate) fn activate_locked(&mut self, db: WalletDb, name: &str) -> Result<(), CoreError> {
        let watch_only = Self::read_xpub_row(&db)?
            .map(|x| WatchOnly::from_xpub(&x, DEFAULT_ACCOUNT, &self.params))
            .transpose()
            .map_err(map_key)?;
        let external = next_external_index(&db)?;
        let internal = next_internal_index(&db)?;
        self.lock();
        self.watch_only = watch_only;
        self.file_changed = false;
        self.code_wait_mono = None;
        self.code_failed = 0;
        // PLAN §3.13: the backup's counters give the scan range, as at start.
        let mut gap = GapPolicy::new();
        if external > 0 {
            gap.mark_used(false, external - 1);
        }
        if internal > 0 {
            gap.mark_used(true, internal - 1);
        }
        self.gap = gap;
        self.db = Some(db);
        self.wallet_name = Some(name.to_string());
        self.watch_changed();
        self.note_first_scan();
        Ok(())
    }

    /// Seed the gap policy from the persisted allocation counters
    /// (PLAN §3.13: the dump's chain counters give the exact scan range).
    /// An allocated address is a known address — the same rule
    /// [`Self::receive_address`] applies in memory — so a wallet whose
    /// counters sit past the default window (a Core keypool is 1,000 keys;
    /// most dumps carry counters near 1,000) keeps watching
    /// `next − 1 + 50` per chain instead of only `0..50`. A wallet with no
    /// counter and no address rows still watches `0..50`. No schema change:
    /// nothing new is persisted.
    fn seed_gap_from_counters(&mut self) -> Result<(), CoreError> {
        let Some(db) = self.db.as_ref() else {
            return Ok(());
        };
        let external = next_external_index(db)?;
        if external > 0 {
            self.gap.mark_used(false, external - 1);
        }
        let internal = next_internal_index(db)?;
        if internal > 0 {
            self.gap.mark_used(true, internal - 1);
        }
        Ok(())
    }

    /// Build the result value; `words` is set only by create (the once-only
    /// channel, PLAN §4.7). The xpub is read back from B1's keys row (v0
    /// shortcut — superseded by the P3-B4 snapshot).
    pub(crate) fn wallet_info(
        &self,
        name: &str,
        words: Option<Vec<String>>,
    ) -> Result<WalletInfo, CoreError> {
        let xpub = self
            .db
            .as_ref()
            .and_then(|db| Self::read_xpub_row(db).ok().flatten());
        Ok(WalletInfo {
            name: name.to_string(),
            created_at: now_unix_secs(),
            words,
            xpub,
            warnings: Vec::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// Free functions outside the frozen `Core` impl: the set_label name check
// (P5-FX-025) and the v0 xpub read (the `rl-cli xpub` path; superseded by
// the P3-B4 snapshot).

/// The name check for `set_label` (P5-FX-025): 1–64 visible characters,
/// no control characters. Returns the user-safe reason when the name is
/// refused. The length is counted on the trimmed form (a whitespace-only
/// name is empty), but the stored label stays as given.
fn label_name_error(l: &str) -> Option<String> {
    let t = l.trim();
    if t.is_empty() {
        Some("the name is empty".to_string())
    } else if t.chars().count() > 64 {
        Some("the name is longer than 64 characters".to_string())
    } else if t.chars().any(char::is_control) {
        Some("the name contains a control character".to_string())
    } else {
        None
    }
}

/// Whether `address` (display form) is the wallet's own (P6-BOOK-1): it
/// has a row in the `addresses` table — every allocated, watch-only and
/// imported key persists one there (imported addresses are re-written on
/// every unlock). The same check the v6 migration's backfill uses, so a
/// write and a pre-migration row agree on the split.
fn address_is_ours(db: &WalletDb, address: &str) -> Result<bool, CoreError> {
    let row: Option<i64> = match db.conn().query_row(
        "SELECT 1 FROM addresses WHERE address = ?1 LIMIT 1",
        rusqlite::params![address],
        |r| r.get(0),
    ) {
        Ok(v) => Some(v),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(map_store(StoreError::Db(e))),
    };
    Ok(row.is_some())
}

/// Upsert an `address_book` row carrying its `kind` (P6-BOOK-1) — the
/// single write shape for every book writer (user `set_label`,
/// `receive_address`, dump/WIF import). A re-write also refreshes the
/// kind, so a row follows the address if ownership ever changes.
fn upsert_label_row(
    db: &WalletDb,
    address: &str,
    label: &str,
    kind: &str,
) -> Result<(), CoreError> {
    db.conn()
        .execute(
            "INSERT INTO address_book (address, label, kind)\n             VALUES (?1, ?2, ?3)\n             ON CONFLICT(address) DO UPDATE SET label = excluded.label, kind = excluded.kind",
            rusqlite::params![address, label, kind],
        )
        .map(|_| ())
        .map_err(|e| map_store(StoreError::Db(e)))
}

/// Read the stored account xpub of the wallet in `data_dir` without starting
/// the runtime (the `rl-cli xpub` shortcut).
///
/// Finds the wallet the same way `crate::core::start`'s single-wallet scan
/// does (`<data_dir>/<chain>/wallets/<name>.sqlite`, at most one), opens it
/// through B1's WAL-aware [`WalletDb::open`] (typed errors — a store SQLite
/// itself rejects as malformed fails closed, P2-B4-R F1), and returns the
/// stored xpub row:
///
/// - `Ok(Some(xpub))` — the stored account-xpub string;
/// - `Ok(None)` — no xpub row (WIF-only wallet; an empty table is not an
///   error);
/// - `Err(CoreError)` — no wallet in the data dir, or the store will not
///   open or read (corrupt file, I/O).
///
/// No vault password: the xpub row is public material (ADR-0005). v0 —
/// superseded by the P3-B4 snapshot, which exposes the xpub properly.
pub fn stored_account_xpub(data_dir: &Path, network: Chain) -> Result<Option<String>, CoreError> {
    let wallets_dir = data_dir.join(network.name()).join("wallets");

    // The single-wallet scan (same rule as `start`): `.sqlite` files only —
    // `-wal`/`-shm` sidecars never match the extension — sorted for
    // determinism.
    let mut found: Vec<PathBuf> = Vec::new();
    let entries = match std::fs::read_dir(&wallets_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(CoreError::NoWallet),
        Err(e) => {
            return Err(CoreError::Io(format!(
                "failed to read {}: {e}",
                wallets_dir.display()
            )));
        }
    };
    for entry in entries {
        let entry =
            entry.map_err(|e| CoreError::Io(format!("failed to read directory entry: {e}")))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sqlite") {
            found.push(entry.path());
        }
    }
    found.sort();

    let path = match found.len() {
        0 => return Err(CoreError::NoWallet),
        1 => found[0].clone(),
        n => {
            return Err(CoreError::Other(format!(
                "{n} wallet databases under {} (v0 runs one wallet per data dir)",
                wallets_dir.display()
            )));
        }
    };

    // B1's WAL-aware open (migrations on open): a corrupt store fails here
    // or on the first read with a typed error — the xpub is never served
    // from a store SQLite rejects (B4-R F1).
    let db = WalletDb::open(&path).map_err(map_store)?;
    CoreRuntime::read_xpub_row(&db)
}

/// Write the vault + keys rows for a brand-new wallet (create / words /
/// xpub restores). On error the caller discards the half-written file.
///
/// P6-V16c (finding 047): the account xpub is bound INTO the vault before
/// it is sealed, so the plain `keys` row written next is a convenience
/// copy that every unlock checks against the vault.
fn persist_new_wallet(
    db: &WalletDb,
    password: &[u8],
    secrets: &mut VaultSecrets,
    xpub: &str,
) -> Result<(), CoreError> {
    secrets.set_account_xpub(Some(xpub.to_owned()));
    db.store_vault(password, secrets).map_err(map_store)?;
    store_xpub_rows(db, xpub)
}

/// Write the scan-start setting for a freshly persisted wallet file
/// (P3-B4-7 item 3): `scan_from` = the network's newest checkpoint for a
/// created wallet, 1 for any restore (a restore must find older funds —
/// PLAN §5.4). No schema change: the existing `settings` table.
///
/// Fable 016 (D3): a created wallet's base comes from the SAME embedded
/// checkpoint table the live side resolves its cold store base against
/// (`checkpoint_at_or_below`, the legacy rule — newest checkpoint older
/// than a day), not from `Params::newest_checkpoint_height`: only then is
/// the first scan fully covered by the store the live side builds, and
/// the wallet never gets the "range below … was not scanned" warning
/// (or the `uncovered_below` refusal) on a fresh create.
fn persist_scan_from(db: &WalletDb, chain: Chain, restored: bool) -> Result<(), CoreError> {
    let from = if restored {
        1u64
    } else {
        match chain {
            Chain::Mainnet => rl_spv::live::checkpoint_at_or_below(
                chain,
                crate::spv::unix_now().saturating_sub(86_400),
            )
            .unwrap_or(rl_spv::params::MAINNET.newest_checkpoint_height),
            Chain::Regtest => 0,
        }
    };
    db.settings_set("scan_from", &from.to_string())
        .map_err(map_store)?;
    Ok(())
}

/// P6-A2n: persist a created wallet's birthday — its creation time
/// minus two hours, Bitcoin Core's `TIMESTAMP_WINDOW` for key birth
/// times. PLAN §5.2 step 7: "the scan start height is the birthday" —
/// for a created wallet that is its creation, but the creation moment
/// is the wallet's *earliest possible* activity, not a floor: the
/// creating machine's clock may run ahead of the chain, and a birthday
/// written as the raw now would resolve (`birthday_height`: newest
/// stored header with `time ≤ birthday`) past payments mined in the
/// first minutes after creation — silently missed forever, no rescan
/// once `scanned_height` persists. Two hours at Raptoreum's two-minute
/// blocks costs about 60 blocks on a fresh first sync. Regtest wallets
/// skip the write: their `scan_from` is 0 → genesis, which already
/// covers everything.
fn persist_created_birthday(db: &WalletDb, chain: Chain) -> Result<(), CoreError> {
    if !matches!(chain, Chain::Mainnet) {
        return Ok(());
    }
    let birthday = crate::spv::unix_now().saturating_sub(7_200);
    db.settings_set("birthday", &birthday.to_string())
        .map_err(map_store)
}

/// Write the user-given restore birthday (P5-C1-1 decision 4): `Some` sets
/// the `birthday` setting before the first scan exactly as B3's importers
/// do (spv resolves it to a height via `birthday_height`); `None` leaves
/// whatever the importers wrote (their derived value, or nothing = full
/// history). A negative value clamps to zero, mirroring the importers'
/// `unwrap_or(0)`. On write failure the fresh wallet files are discarded
/// like the other persist steps.
fn write_restore_birthday(
    db: WalletDb,
    path: &Path,
    birthday: Option<i64>,
) -> Result<WalletDb, CoreError> {
    let Some(b) = birthday.map(|b| b.max(0)) else {
        return Ok(db);
    };
    if let Err(e) = db.settings_set("birthday", &b.to_string()) {
        // Closed first, as everywhere: Windows does not delete an open file.
        drop(db);
        discard_wallet_files(path);
        return Err(map_store(e));
    }
    Ok(db)
}

/// Validate BIP39 words through rl-wallet's parser (P5-C1-1 decision 3) —
/// the GUI's word entry never touches wallet crypto. `KeyError` maps onto
/// the three [`WordError`] cases `from_words` can produce in this build
/// (English-only bip39): `UnknownWord(idx)` → `Unknown { position: idx }`,
/// `BadWordCount` → `Count`, `InvalidChecksum` → `Checksum`. The remaining
/// variants are unreachable through `from_words` here (`BadEntropyBitCount`
/// comes from entropy parsing; `AmbiguousLanguages` needs two enabled
/// languages) and fall into the count case.
pub(crate) fn check_words(words: &str) -> Result<(), WordError> {
    if let Err(e) = Mnemonic::from_words(words) {
        return Err(match e {
            KeyError::Mnemonic(bip39::Error::UnknownWord(index)) => {
                WordError::Unknown { position: index }
            }
            KeyError::Mnemonic(bip39::Error::InvalidChecksum) => WordError::Checksum,
            _ => WordError::Count,
        });
    }
    Ok(())
}

/// What [`CoreRuntime::check_xpub_binding`] verified (P6-X17).
struct XpubBinding {
    /// The account-xpub row exactly as the check read and verified it
    /// (`None`: the wallet has no row). The locked wallet's address cache is
    /// built from this text: the row is read once per unlock.
    row: Option<String>,
    /// An older watch-only vault's row to bind into the vault now (trust on
    /// first unlock, once); `None` otherwise.
    bind: Option<String>,
}

/// P6-X17 (P6-X05 review note 3): the external chain's public key
/// `m/44'/coin'/0'/0` from the keychain, derived once for a whole address
/// list (the account key, then its chain 0) instead of the full path from
/// the master for every row.
fn external_chain_key<C: Verification>(
    kc: &Keychain,
    secp: &Secp256k1<C>,
) -> Result<Xpub, CoreError> {
    let chain = ChildNumber::from_normal_idx(0).map_err(|e| map_key(e.into()))?;
    kc.xpub_for_account(DEFAULT_ACCOUNT)
        .map_err(map_key)?
        .ckd_pub(secp, chain)
        .map_err(|e| map_key(e.into()))
}

/// The P2PKH address at `child` of `chain` (one public step). At a normal
/// index this is the same key `Keychain::address` derives privately along
/// the full path.
fn chain_address<C: Verification>(
    chain: &Xpub,
    child: ChildNumber,
    secp: &Secp256k1<C>,
) -> Result<Address, CoreError> {
    let pk = chain
        .ckd_pub(secp, child)
        .map_err(|e| map_key(e.into()))?
        .public_key;
    Ok(Address::p2pkh(Hash160::from_stored(hash160(
        &pk.serialize(),
    ))))
}

/// P6-X17 round 2 (the locked-path hang from P6-X05): the external address
/// at `index` from a watch-only cache. Where the cache already reaches
/// `index` it is a lookup, as before; further out the address is derived
/// straight from the account key (its chain 0, then one public step) and
/// the cache is left as it is. `WatchOnly::address` grows the cache up to
/// the index it is asked for, so a stored row planted at a far normal
/// index (2^31 - 1) made a locked check derive and keep every address
/// below it: hours of work and out of memory on the command thread. An
/// index of 2^31 or more fails at once, with the same typed key error the
/// cache gave once it got there.
fn watch_only_external(wo: &WatchOnly, index: u32, params: &Params) -> Result<Address, CoreError> {
    let (covered, _, _) = wo.index_extent();
    if usize::try_from(index).is_ok_and(|i| i < covered) {
        let s = wo.address(false, index, params).map_err(map_key)?;
        return Address::parse(&s, params).map_err(|e| CoreError::Other(e.to_string()));
    }
    let secp = Secp256k1::verification_only();
    let child = ChildNumber::from_normal_idx(index).map_err(|e| map_key(e.into()))?;
    let chain = ChildNumber::from_normal_idx(0).map_err(|e| map_key(e.into()))?;
    let chain_key = wo
        .root()
        .ckd_pub(&secp, chain)
        .map_err(|e| map_key(e.into()))?;
    chain_address(&chain_key, child, &secp)
}

/// Store the account-xpub on both chains (B1's keychain storage).
fn store_xpub_rows(db: &WalletDb, xpub: &str) -> Result<(), CoreError> {
    for chain in [CHAIN_EXTERNAL, CHAIN_INTERNAL] {
        db.conn()
            .execute(
                "INSERT OR REPLACE INTO keys (account, chain, xpub) VALUES (?1, ?2, ?3)",
                rusqlite::params![DEFAULT_ACCOUNT as i64, chain, xpub],
            )
            .map_err(|e| map_store(StoreError::Db(e)))?;
    }
    Ok(())
}

/// Register the imported keys' addresses in the `addresses` table
/// (P4-B5-F1): one row per key under [`IMPORTED_ACCOUNT`], chain 0, with
/// the key's position as `derivation_index` — the vault position: the
/// iteration order of [`ImportedAccount::keys`] (sorted by key bytes) is
/// the vault's WIF order for every wallet this code persists, because
/// `restore_wallet` writes the vault WIFs in that same `keys()` order.
/// Without the rows the ledger's relevance gate (`relevant_on`) records
/// no coin paid to an imported address, and `watch_set` (spv.rs) watches
/// nothing while the vault is locked. Re-runs are idempotent
/// (UNIQUE(address)): the restore writes them, and every `unlock` re-writes
/// them (healing wallets restored before this card).
///
/// P6-X157: each row also keeps the key's public key (`pubkey`, schema v12),
/// in the form its address hashes (`ImportedKey::public_key_bytes`: 33 bytes
/// compressed, 65 uncompressed), so `watch_set` puts it in the scan filters
/// locked or unlocked. A row written before v12 gets it at the next unlock:
/// the upsert fills a NULL (or a different) pubkey of an
/// [`IMPORTED_ACCOUNT`] row and leaves everything else as it was. A
/// conflicting row of another account (the same address under the HD chain)
/// is left alone, as the old `INSERT OR IGNORE` did.
fn persist_imported_addresses(
    db: &WalletDb,
    imported: &ImportedAccount,
    params: &Params,
) -> Result<(), CoreError> {
    for (n, k) in imported.keys().enumerate() {
        let pubkey = k.public_key_bytes();
        let addr = Address::p2pkh(Hash160::from_stored(hash160(&pubkey))).display(params);
        db.conn()
            .execute(
                "INSERT INTO addresses (account, chain, derivation_index, address, pubkey)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (address) DO UPDATE SET pubkey = excluded.pubkey
                 WHERE addresses.account = excluded.account
                   AND addresses.pubkey IS NOT excluded.pubkey",
                rusqlite::params![
                    IMPORTED_ACCOUNT as i64,
                    CHAIN_EXTERNAL,
                    n as i64,
                    addr,
                    pubkey
                ],
            )
            .map_err(|e| map_store(StoreError::Db(e)))?;
    }
    Ok(())
}

/// Write B3's dumpwallet import result into B1's store: the vault (HD
/// material or the re-encoded WIFs), the keys rows (HD only), scan-range
/// counters, the address book, the imported addresses' rows and the
/// birthday.
fn persist_dump_restore(
    db: &WalletDb,
    password: &[u8],
    params: &Params,
    res: &ImportResult,
    secrets: &mut VaultSecrets,
) -> Result<(), CoreError> {
    // P6-V16c (finding 047): an HD dump binds its account xpub into the
    // vault before the vault is sealed (see `persist_new_wallet`).
    let hd_xpub = match &res.hd {
        Some(hd) => {
            let kc =
                Keychain::from_mnemonic(&hd.mnemonic, &hd.passphrase, params).map_err(map_key)?;
            Some(
                kc.xpub_for_account(DEFAULT_ACCOUNT)
                    .map_err(map_key)?
                    .to_string(),
            )
        }
        None => None,
    };
    secrets.set_account_xpub(hd_xpub.clone());
    db.store_vault(password, secrets).map_err(map_store)?;

    // P4-B5-F1: the imported keys' rows — written BEFORE `persist_scan_from`
    // (the caller's order), so the ledger's relevance gate sees them from
    // the restored wallet's first scan, locked or unlocked. And before the
    // xpub row (P6-X140): a restore cut off here never looks like a wallet
    // whose words bring everything back.
    persist_imported_addresses(db, &res.imported, params)?;

    if let Some(xpub) = &hd_xpub {
        store_xpub_rows(db, xpub)?;
        if let Some(c) = res.scan_ranges.first() {
            db.settings_set(
                &format!("counter/{DEFAULT_ACCOUNT}/external"),
                &c.external.to_string(),
            )
            .map_err(map_store)?;
            db.settings_set(
                &format!("counter/{DEFAULT_ACCOUNT}/internal"),
                &c.internal.to_string(),
            )
            .map_err(map_store)?;
        }
    }

    for al in &res.labels {
        // P6-BOOK-1: dump-import labels name the wallet's own keys —
        // kind `own`, never a sendable contact.
        upsert_label_row(db, &al.address, &al.label, "own")?;
    }
    if let Some(b) = res.birthday {
        db.settings_set("birthday", &b.to_string())
            .map_err(map_store)?;
    }
    Ok(())
}

/// Write B3's standalone WIF import result: the vault (the original WIF),
/// the imported address row and the label row when the importer carried one.
fn persist_wif_restore(
    db: &WalletDb,
    password: &[u8],
    params: &Params,
    secrets: &VaultSecrets,
    imp: &WifImport,
) -> Result<(), CoreError> {
    db.store_vault(password, secrets).map_err(map_store)?;
    // P4-B5-F1: the imported address row — BEFORE `persist_scan_from`
    // (the caller's order); a WIF-only wallet's ledger relevance depends
    // on it from the first scan.
    persist_imported_addresses(db, &imp.account, params)?;
    if let Some(label) = imp.label.as_deref()
        && !label.is_empty()
    {
        // P6-BOOK-1: the WIF's own address — kind `own`.
        upsert_label_row(db, &imp.address, label, "own")?;
    }
    if let Some(b) = imp.birthday {
        db.settings_set("birthday", &b.to_string())
            .map_err(map_store)?;
    }
    Ok(())
}

/// Best-effort removal of a half-created wallet file and its WAL sidecars.
pub(crate) fn discard_wallet_files(path: &Path) {
    for p in [
        path.to_path_buf(),
        path.with_extension("sqlite-wal"),
        path.with_extension("sqlite-shm"),
    ] {
        let _ = std::fs::remove_file(p);
    }
}

/// The maximum wallet-name length, in characters (Unicode scalar values).
/// One constant shared by Core, the GUI and the CLI (Fable 015): the length
/// is counted in characters everywhere, never in bytes.
pub const MAX_WALLET_NAME_CHARS: usize = 64;

/// The maximum wallet-name length, in bytes — a UTF-8 backstop behind
/// [`MAX_WALLET_NAME_CHARS`] (64 four-byte characters would be 256 bytes,
/// which both NTFS and POSIX would truncate).
pub const MAX_WALLET_NAME_BYTES: usize = 200;

/// A failed wallet-name check, naming the rule that was violated. A wallet
/// name becomes a file name (`<name>.sqlite`) on every supported OS, so the
/// rules cover path safety on POSIX *and* Windows' reserved device names.
/// One validator ([`wallet_name_error`]) is shared by Core (create/restore)
/// and the GUI, so the two can never drift apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletNameError {
    /// The name is empty.
    Empty,
    /// More than 64 characters (Unicode scalar values).
    TooManyCharacters,
    /// More than 200 bytes.
    TooManyBytes,
    /// Contains a control character (NUL, tab, …).
    ControlCharacter,
    /// Contains one of `< > : " / \ | ? *`.
    ForbiddenCharacter,
    /// Starts with `.` (a hidden-file / path-escape risk).
    LeadingDot,
    /// Ends with a space.
    TrailingSpace,
    /// Ends with `.`.
    TrailingDot,
    /// A Windows reserved device name (`CON`, `PRN`, `AUX`, `NUL`,
    /// `COM1`–`COM9`, `LPT1`–`LPT9`), with or without an extension.
    WindowsDeviceName,
}

impl WalletNameError {
    /// The user-facing message naming the failed rule. Static and echo-free:
    /// the message states only the rule, never the name itself.
    pub fn message(self) -> &'static str {
        match self {
            WalletNameError::Empty => "Choose a wallet name",
            WalletNameError::TooManyCharacters => "Name is too long (64 characters max)",
            WalletNameError::TooManyBytes => "Name is too long (200 bytes max)",
            WalletNameError::ControlCharacter => "The name contains a control character",
            WalletNameError::ForbiddenCharacter => "The name cannot contain '< > : \" / \\ | ? *'",
            WalletNameError::LeadingDot => "The name cannot start with '.'",
            WalletNameError::TrailingSpace => "The name cannot end with a space",
            WalletNameError::TrailingDot => "The name cannot end with '.'",
            WalletNameError::WindowsDeviceName => "The name is reserved on Windows",
        }
    }
}

impl std::fmt::Display for WalletNameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for WalletNameError {}

/// The single wallet-name validator, shared by Core and the GUI. A name must
/// be 1–64 characters and at most 200 bytes; it may not contain a control
/// character, one of `< > : " / \ | ? *`, start with `.`, end with a space or
/// `.`, or be a Windows reserved device name. Returns `None` when the name is
/// a safe file name.
#[must_use]
pub fn wallet_name_error(name: &str) -> Option<WalletNameError> {
    if name.is_empty() {
        return Some(WalletNameError::Empty);
    }
    if name.chars().count() > MAX_WALLET_NAME_CHARS {
        return Some(WalletNameError::TooManyCharacters);
    }
    if name.len() > MAX_WALLET_NAME_BYTES {
        return Some(WalletNameError::TooManyBytes);
    }
    if name.bytes().any(|b| b.is_ascii_control()) {
        return Some(WalletNameError::ControlCharacter);
    }
    if name
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return Some(WalletNameError::ForbiddenCharacter);
    }
    if name.starts_with('.') {
        return Some(WalletNameError::LeadingDot);
    }
    if name.ends_with(' ') {
        return Some(WalletNameError::TrailingSpace);
    }
    if name.ends_with('.') {
        return Some(WalletNameError::TrailingDot);
    }
    if is_windows_device_name(name) {
        return Some(WalletNameError::WindowsDeviceName);
    }
    None
}

/// A Windows reserved device base name, case-insensitive, with or without an
/// extension: `CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`. Only
/// the base (the part before the first `.`) is matched, so `CON.txt` is
/// reserved while `CONX` stays a legal file name.
fn is_windows_device_name(name: &str) -> bool {
    let upper = name.to_uppercase();
    let base = upper.split('.').next().unwrap_or("");
    if base == "CON" || base == "PRN" || base == "AUX" || base == "NUL" {
        return true;
    }
    (1..=9).any(|n| base == format!("COM{n}") || base == format!("LPT{n}"))
}

/// Validate a wallet name: it becomes a filename under `wallets/`. Delegates
/// to the shared [`wallet_name_error`] so Core and the GUI share one rule set.
pub(crate) fn validate_wallet_name(name: &str) -> Result<(), CoreError> {
    if let Some(err) = wallet_name_error(name) {
        return Err(CoreError::Other(err.message().into()));
    }
    Ok(())
}

/// The next unused external index for the default account: the persisted
/// counter and the highest stored address row must both be honoured (a
/// restored scan range may sit far ahead of any stored address).
///
/// P6-X62: checked against [`MAX_DERIVATION_INDEX`] ([`checked_next_index`]):
/// a counter or row past it is `WalletFileChanged`.
pub(crate) fn next_external_index(db: &WalletDb) -> Result<u32, CoreError> {
    let counter = stored_counter(db, "external")?;
    let max_index: Option<i64> = db
        .conn()
        .query_row(
            "SELECT MAX(derivation_index) FROM addresses\n             WHERE account = ?1 AND chain = ?2",
            rusqlite::params![DEFAULT_ACCOUNT as i64, CHAIN_EXTERNAL],
            |r| r.get(0),
        )
        .map_err(|e| map_store(StoreError::Db(e)))?;
    checked_next_index(counter, max_index)
}

/// One chain's stored allocation counter (`counter/0/{side}`, the next
/// unused index). A value that is no non-negative integer counts as 0, as
/// before. P6-X62: read as a `u64`, so a value past `u32` is a counter past
/// the cap (it was read as 0) for [`checked_next_index`].
fn stored_counter(db: &WalletDb, side: &str) -> Result<u64, CoreError> {
    Ok(db
        .settings_get(&format!("counter/{DEFAULT_ACCOUNT}/{side}"))
        .map_err(map_store)?
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0))
}

/// P6-X62 (X17-R item 8): a chain's next unused index,
/// `max(counter, highest row + 1)`, checked against
/// [`MAX_DERIVATION_INDEX`]. The wallet stores rows below the cap and a
/// counter at most at it; anything else (a counter past the cap, a row at
/// or past it, a negative row) can only come from a changed wallet file and
/// is `WalletFileChanged`. Before the cap such a value seeded the gap
/// window at open, and the watch set and the send key map derived every
/// address up to it (a hang, then out of memory); a negative row wrapped
/// (`as u32`). Real wallets sit far below the cap, so their index is as
/// before.
fn checked_next_index(counter: u64, max_index: Option<i64>) -> Result<u32, CoreError> {
    let cap = u64::from(MAX_DERIVATION_INDEX);
    let after_rows = match max_index {
        None => 0,
        Some(m) => match u64::try_from(m) {
            Ok(m) if m < cap => m + 1,
            _ => return Err(CoreError::WalletFileChanged),
        },
    };
    if counter > cap {
        return Err(CoreError::WalletFileChanged);
    }
    // Both are at most the cap (2^20), so the value fits a u32.
    u32::try_from(counter.max(after_rows)).map_err(|_| CoreError::WalletFileChanged)
}

/// P6-X62: the index a new address takes, `next` from
/// [`next_external_index`] / [`next_internal_index`]: it must be one the
/// wallet derives (below [`MAX_DERIVATION_INDEX`]). A real chain never
/// fills (each address past the 20-unused brake needs a payment or a send,
/// over a million of them), so a stored state that says it is full is
/// refused like a changed file, and nothing is derived or stored.
pub(crate) fn allocatable(next: u32) -> Result<u32, CoreError> {
    if next < MAX_DERIVATION_INDEX {
        Ok(next)
    } else {
        Err(CoreError::WalletFileChanged)
    }
}

/// Next internal (change) index for account 0: `max(counter, max_index + 1)`.
///
/// Unlike [`GapPolicy::next_address_index`] this returns the first **unused**
/// index, not the end of the scan window: a send must pay change to a fresh
/// address that will actually be persisted (an address at the window edge is
/// never stored, and a rescan or restored wallet cannot record change paid
/// there — P3-B4-11 item 3). Mirrors [`next_external_index`].
pub(crate) fn next_internal_index(db: &WalletDb) -> Result<u32, CoreError> {
    let counter = stored_counter(db, "internal")?;
    let max_index: Option<i64> = db
        .conn()
        .query_row(
            "SELECT MAX(derivation_index) FROM addresses\n             WHERE account = ?1 AND chain = ?2",
            rusqlite::params![DEFAULT_ACCOUNT as i64, CHAIN_INTERNAL],
            |r| r.get(0),
        )
        .map_err(|e| map_store(StoreError::Db(e)))?;
    checked_next_index(counter, max_index)
}

/// The number of ALLOCATED external addresses (account 0, chain 0) that have
/// no `utxos` row — the wallet's current run of UNUSED receive addresses
/// (P5-FX-019a). An allocated address always has an `addresses` row
/// ([`CoreRuntime::persist_external`] inserts one), so this counts exactly
/// the addresses a words restore would have to reach: `new_receive_address`
/// refuses to grow this past [`MAX_UNUSED_EXTERNAL`].
pub(crate) fn count_unused_external(db: &WalletDb) -> Result<u32, CoreError> {
    let n: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM addresses a\n             WHERE a.account = ?1 AND a.chain = ?2\n               AND NOT EXISTS (SELECT 1 FROM utxos u WHERE u.address = a.address)",
            rusqlite::params![DEFAULT_ACCOUNT as i64, CHAIN_EXTERNAL],
            |r| r.get(0),
        )
        .map_err(|e| map_store(StoreError::Db(e)))?;
    Ok(n as u32)
}

/// Unix seconds now (clock skew → 0; a timestamp, never a secret).
fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{
        CreateWallet, RestoreSource, RestoreWallet, SecretString, WALLET_DAT_ONE_WALLET_WARNING,
    };
    use crate::core::{shutdown, start, test_reset, with_runtime};
    use rl_primitives::network::{Chain, Params};
    use rl_store::testing::temp_dir;
    use std::collections::{BTreeMap, BTreeSet};

    /// BIP39 vector #1 (published test vector, not a live seed).
    const M12: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    /// The master xprv of M12 (passphrase "") per the published BIP32/BIP39
    /// vectors — also the value in test-vectors/dumpwallet/hd_counter.txt.
    const M12_XPRV: &str = "xprv9s21ZrQH143K3GJpoapnV8SFfukcVBSfeCficPSGfubmSFDxo1kuHnLisriDvSnRRuL2Qrg5ggqHKNVpxR86QEC8w35uxmGoggxtQTPvfUu";

    /// One runtime per process: the crate-wide guard (P6-G07) serializes
    /// every test that touches the slot, and clears any runtime a previously
    /// panicked test left behind (a panic skips the test's `shutdown()`;
    /// without this, later tests see "core is already started").
    fn guard() -> std::sync::MutexGuard<'static, ()> {
        crate::core::test_guard()
    }

    // P5-FX-025: the set_label name check (1–64 visible characters, no
    // control characters).

    #[test]
    fn label_name_error_checks_length_and_control_chars() {
        assert_eq!(label_name_error(""), Some("the name is empty".to_string()));
        assert_eq!(
            label_name_error("   "),
            Some("the name is empty".to_string()),
            "whitespace-only is empty"
        );
        assert!(label_name_error("Alice").is_none(), "a plain name is fine");
        assert!(
            label_name_error(&"a".repeat(64)).is_none(),
            "64 is the limit, inclusive"
        );
        assert_eq!(
            label_name_error(&"a".repeat(65)),
            Some("the name is longer than 64 characters".to_string())
        );
        // A control character anywhere is refused…
        assert_eq!(
            label_name_error("Al\u{1}ice"),
            Some("the name contains a control character".to_string())
        );
        // …including the DEL and C1 ranges.
        assert!(label_name_error("a\u{7f}b").is_some());
        assert!(label_name_error("a\u{85}b").is_some());
        // Non-ASCII visible names count per character (not bytes).
        assert!(label_name_error("ééé").is_none());
        assert!(
            label_name_error(&"é".repeat(65)).is_some(),
            "65 accented chars is over the limit"
        );
    }

    fn cfg(dir: PathBuf, network: Chain) -> CoreConfig {
        CoreConfig {
            data_dir: dir,
            network,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        }
    }

    /// A compliant, unlisted test password (P6-V09: the new-password rule
    /// refuses the old "pw" fixture). Test data, never a real password.
    const TEST_PW: &str = "Kp4!zW9#mQ2x";

    fn pw(v: &str) -> SecretString {
        SecretString::new(v.to_string())
    }

    fn create_req(name: &str) -> CreateWallet {
        CreateWallet {
            name: name.to_string(),
            password: pw(TEST_PW),
            passphrase: None,
        }
    }

    fn new_dir(tag: &str) -> PathBuf {
        temp_dir(tag)
    }

    #[test]
    fn wallet_name_error_table() {
        // Fable 015 table: each name maps to the exact rule that fails, and
        // the shared validator is the single source of truth (Core + GUI).
        let table: [(&str, WalletNameError); 21] = [
            ("a:b", WalletNameError::ForbiddenCharacter),
            ("a*b", WalletNameError::ForbiddenCharacter),
            ("a/b", WalletNameError::ForbiddenCharacter),
            ("a\\b", WalletNameError::ForbiddenCharacter),
            ("a<b", WalletNameError::ForbiddenCharacter),
            ("a>b", WalletNameError::ForbiddenCharacter),
            ("a\"b", WalletNameError::ForbiddenCharacter),
            ("a|b", WalletNameError::ForbiddenCharacter),
            ("a?b", WalletNameError::ForbiddenCharacter),
            ("con", WalletNameError::WindowsDeviceName),
            ("CON.txt", WalletNameError::WindowsDeviceName),
            ("Com2", WalletNameError::WindowsDeviceName),
            ("lpt9", WalletNameError::WindowsDeviceName),
            ("NUL.bak", WalletNameError::WindowsDeviceName),
            ("aux", WalletNameError::WindowsDeviceName),
            ("prn", WalletNameError::WindowsDeviceName),
            ("x.", WalletNameError::TrailingDot),
            ("x ", WalletNameError::TrailingSpace),
            ("a\tb", WalletNameError::ControlCharacter),
            ("a\u{7f}b", WalletNameError::ControlCharacter),
            (".hidden", WalletNameError::LeadingDot),
        ];
        for (name, want) in table {
            assert_eq!(
                wallet_name_error(name),
                Some(want),
                "name {name:?} should fail with {want:?}"
            );
        }
        // 65 characters → too long (65 bytes would still be fine).
        assert_eq!(
            wallet_name_error(&"a".repeat(MAX_WALLET_NAME_CHARS + 1)),
            Some(WalletNameError::TooManyCharacters)
        );
        // Empty → the Empty rule.
        assert_eq!(wallet_name_error(""), Some(WalletNameError::Empty));
        // 64 four-byte emoji = 256 bytes → too many bytes (char count is fine).
        assert_eq!(
            wallet_name_error(&"\u{1F600}".repeat(MAX_WALLET_NAME_CHARS)),
            Some(WalletNameError::TooManyBytes)
        );
        // Accepted: an accented name (16 chars / 20 bytes) and 64 CJK chars
        // (64 chars / 192 bytes — the byte cap still holds).
        assert_eq!(wallet_name_error("Ünïcödé wallet 1"), None);
        assert_eq!(wallet_name_error(&"我".repeat(MAX_WALLET_NAME_CHARS)), None);
        // Device-name edges: the base (before the first dot) is matched
        // exactly and case-insensitively — `COM10`/`CONX`/`null` are legal
        // file names on Windows.
        assert_eq!(wallet_name_error("COM10"), None);
        assert_eq!(wallet_name_error("CONX"), None);
        assert_eq!(wallet_name_error("null"), None);
    }

    /// The address book as a map (test-only read-back): address →
    /// (label, kind) — P6-BOOK-1's split, read straight from the table.
    fn address_book(rt: &CoreRuntime) -> BTreeMap<String, (String, String)> {
        let db = rt.db.as_ref().expect("db");
        let mut stmt = db
            .conn()
            .prepare("SELECT address, label, kind FROM address_book ORDER BY address")
            .expect("prepare");
        let rows = stmt
            .query_map([], |r| {
                let a = r.get::<_, String>(0)?;
                let b = r.get::<_, String>(1)?;
                let k = r.get::<_, String>(2)?;
                Ok((a, (b, k)))
            })
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("rows");
        rows.into_iter().collect()
    }

    /// External derivation indices stored so far, in insertion order.
    fn stored_indices(rt: &CoreRuntime) -> Vec<i64> {
        let db = rt.db.as_ref().expect("db");
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT derivation_index FROM addresses\n             WHERE account = 0 AND chain = 0\n             ORDER BY id",
            )
            .expect("prepare");
        stmt.query_map([], |r| r.get::<_, i64>(0))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("rows")
    }

    /// P6-X62: the next-index check at the cap's edges. A counter may sit
    /// at the cap (a full chain), a row must sit below it; one past either,
    /// or a negative row, is a changed file (the row was cast `as u32`).
    /// A new address never takes the cap itself. Real values are unchanged.
    #[test]
    fn next_index_stops_at_the_derivation_cap() {
        let cap = MAX_DERIVATION_INDEX;
        assert_eq!(checked_next_index(0, None), Ok(0));
        assert_eq!(checked_next_index(3, Some(1)), Ok(3));
        assert_eq!(checked_next_index(1000, Some(1059)), Ok(1060));
        assert_eq!(checked_next_index(u64::from(cap), None), Ok(cap));
        assert_eq!(checked_next_index(0, Some(i64::from(cap) - 1)), Ok(cap));
        for (counter, row) in [
            (u64::from(cap) + 1, None),
            (u64::from(u32::MAX) + 1, None),
            (0, Some(i64::from(cap))),
            (0, Some(i64::from(u32::MAX))),
            (0, Some(-1)),
        ] {
            assert_eq!(
                checked_next_index(counter, row),
                Err(CoreError::WalletFileChanged),
                "counter {counter}, row {row:?}"
            );
        }
        assert_eq!(allocatable(cap - 1), Ok(cap - 1));
        assert_eq!(allocatable(cap), Err(CoreError::WalletFileChanged));
    }

    // ----------------------------------------------------------------
    // create: the word is shown exactly once

    #[test]
    fn create_wallet_shows_words_exactly_once() {
        let _g = guard();
        let dir = new_dir("z9k2-create");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");

        let info = with_runtime(|rt| rt.create_wallet(&create_req("w1"))).expect("create");
        // The result carries the 24-word mnemonic exactly once.
        let words = info.words.expect("words in result");
        assert_eq!(words.len(), 24, "256-bit entropy → 24 words (spec 13)");
        assert!(info.xpub.is_some(), "xpub exported (v0 shortcut)");
        assert!(info.created_at > 0);
        let mnemonic_full = words.join(" ");

        // No second read path returns the words: Debug is redacted.
        let dbg = with_runtime(|rt| Ok(format!("{rt:?}"))).expect("runtime");
        assert!(!dbg.contains(&mnemonic_full), "Debug leaked the mnemonic");
        // Nothing persists the mnemonic in the clear: the vault is AEAD.
        let db_path = dir.join("regtest").join("wallets").join("w1.sqlite");
        let raw = std::fs::read(&db_path).expect("read db file");
        let needle = mnemonic_full.as_bytes();
        let found = raw.windows(needle.len()).any(|w| w == needle);
        assert!(!found, "mnemonic persisted in the clear");

        // A second create cannot mint a second copy of the words.
        let err =
            with_runtime(|rt| rt.create_wallet(&create_req("w2"))).expect_err("second create");
        assert!(matches!(err, CoreError::Other(_)));

        shutdown();
        test_reset();
    }

    #[test]
    fn create_wallet_rejects_bad_names() {
        let _g = guard();
        let dir = new_dir("z9k2-badnames");
        start(cfg(dir, Chain::Regtest)).expect("start");
        for bad in ["", "a/b", "x\\y", ".hidden", "&".repeat(65).leak()] {
            let req = CreateWallet {
                name: bad.to_string(),
                password: pw(TEST_PW),
                passphrase: None,
            };
            let err = with_runtime(|rt| rt.create_wallet(&req)).expect_err(&format!("{bad:?}"));
            assert!(matches!(err, CoreError::Other(_)), "{bad:?}");
        }
        shutdown();
        test_reset();
    }

    // ----------------------------------------------------------------
    // lock clears secrets (canary)

    #[test]
    fn lock_clears_secrets() {
        let _g = guard();
        let dir = new_dir("z9k2-lock");
        start(cfg(dir, Chain::Regtest)).expect("start");

        let req = CreateWallet {
            name: "c".to_string(),
            password: pw(TEST_PW),
            passphrase: Some(SecretString::new("canary-passphrase-Z9".to_string())),
        };
        with_runtime(|rt| rt.create_wallet(&req)).expect("create");

        let canary = with_runtime(|rt| {
            Ok(rt
                .keychain
                .as_ref()
                .expect("unlocked after create")
                .xprv()
                .to_string())
        })
        .expect("xprv");
        assert!(!canary.is_empty());

        // Lock: no reference to the derived material remains.
        with_runtime(|rt| {
            rt.lock();
            Ok(())
        })
        .expect("lock");
        let (dbg, unlocked, kc) =
            with_runtime(|rt| Ok((format!("{rt:?}"), rt.is_unlocked(), rt.keychain.is_some())))
                .expect("post-lock");
        assert!(!unlocked, "still unlocked after lock");
        assert!(!kc, "keychain survived lock");
        assert!(!dbg.contains(&canary), "Debug carried xprv after lock");
        assert!(!dbg.contains("canary-passphrase-Z9"));

        // Wrong password → typed error; correct password restores the same
        // material.
        let wrong = with_runtime(|rt| rt.unlock(b"wrong-pw"));
        assert!(
            matches!(wrong, Err(CoreError::WrongPassword)),
            "wrong password must be typed, got {wrong:?}"
        );
        with_runtime(|rt| rt.unlock(TEST_PW.as_bytes())).expect("correct password unlocks");
        let again = with_runtime(|rt| Ok(rt.keychain.as_ref().expect("kc").xprv().to_string()))
            .expect("xprv again");
        assert_eq!(again, canary, "re-unlock rebuilds identical material");

        shutdown();
        test_reset();
    }

    // ----------------------------------------------------------------
    // restore routing: one fixture per RestoreSource variant

    /// A minimal mainnet dumpwallet fixture built from published vectors:
    /// the M12 HD section (passphrase empty), the node-generated index-0
    /// HD-derived line from test-vectors/dumpwallet/hd_counter.txt carrying
    /// a label, and one truly imported WIF line carrying a label. Counters
    /// mirror hd_counter.txt (external 1003 / internal 1001).
    fn dump_fixture() -> String {
        let m = Mnemonic::from_words(M12).expect("fixed vector");
        let kc = Keychain::from_mnemonic(&m, "", &Params::MAINNET).expect("derive");
        let xprv = kc.xprv().to_string();
        let xpub = kc.xpub().to_string();
        let seed_hex: String = m.seed("").iter().map(|b| format!("{b:02x}")).collect();
        let key = [1u8; 32];
        let wif = wif_encode(&key, true, &Params::MAINNET);
        let mut imp = ImportedAccount::new();
        imp.ingest(&key, true).expect("ingest");
        let addr = imp
            .keys()
            .next()
            .expect("key")
            .address(&Params::MAINNET)
            .expect("addr");
        format!(
            "# Wallet dump created by Raptoreum Core v2.0.04.01-unk\n\
             # * Created on 2026-10-29T16:15:19Z\n\
             # * Best block at time of backup was 0 (b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0),\n\
             #   mined on 2021-02-26T20:00:00Z\n\
             \n\
             # mnemonic: {m12}\n\
             # mnemonic passphrase: \n\
             \n\
             # HD seed: {seed_hex}\n\
             \n\
             # extended private masterkey: {xprv}\n\
             # extended public masterkey: {xpub}\n\
             \n\
             # external chain counter: 1003\n\
             # internal chain counter: 1001\n\
             \n\
             L2mD7Ugn5CzY8ovQzWFti6yugxdoRStNTQGn8ddZ3BPMwY5rsydQ 2026-10-29T16:15:17Z label=Friend # addr=RASnNhEeAfsrepCLefsugW57A5A1ZLSMW9 hdkeypath=m/44'/200'/0'/0/0\n\
             {wif} 2026-08-01T00:00:00Z label=OldKey # addr={addr}\n\
             \n\
             # End of dump\n",
            m12 = M12
        )
    }

    #[test]
    fn restore_dumpwallet_routes_to_b3_and_persists_result() {
        let _g = guard();
        let dir = new_dir("z9k2-dump");
        let dump_path = dir.join("dump.txt");
        std::fs::write(&dump_path, dump_fixture()).expect("write fixture");

        start(cfg(dir.clone(), Chain::Mainnet)).expect("start");
        let req = RestoreWallet {
            name: "dump".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::DumpFile(dump_path),
            birthday: None,
        };
        let info = with_runtime(|rt| rt.restore_wallet(&req)).expect("restore");
        assert_eq!(info.name, "dump");
        assert!(info.words.is_none(), "restore never re-shows words");
        assert!(info.xpub.is_some());
        let xpub = info.xpub.clone().expect("xpub");

        with_runtime(|rt| {
            // Routing spy: the B3 dumpwallet path was taken — HD section
            // rebuilt, exactly the non-hdkeypath line ingested.
            let kc = rt.keychain.as_ref().expect("HD keychain restored");
            assert_eq!(
                kc.xprv().to_string(),
                M12_XPRV,
                "restored keychain matches the B2 vector master"
            );
            let imported = rt.imported.as_ref().expect("imported account");
            assert_eq!(imported.len(), 1, "only the non-HD line is ingested");
            assert!(rt.watch_only.is_some(), "xpub row stored → public cache");
            // Label round-trip (moved from B3): B3's parsed labels are in
            // B1's address book, read back exactly — P6-BOOK-1: BOTH rows
            // are kind `own`. The "Friend" line names the restored
            // keychain's own m/44'/200'/0'/0/0 (its hdkeypath), and the
            // WIF line names its imported key — dump-import labels
            // always name the wallet's own addresses, never contacts.
            let book = address_book(rt);
            assert_eq!(
                book.get("RASnNhEeAfsrepCLefsugW57A5A1ZLSMW9")
                    .map(|(l, _)| l.as_str()),
                Some("Friend"),
                "import label on our restored derivation read back"
            );
            assert_eq!(
                book.get("RASnNhEeAfsrepCLefsugW57A5A1ZLSMW9")
                    .map(|(_, k)| k.as_str()),
                Some("own"),
                "the restored derivation is ours — kind own"
            );
            let old_addr = imported
                .keys()
                .next()
                .expect("k")
                .address(&rt.params)
                .expect("a");
            assert_eq!(
                book.get(&old_addr).map(|(l, _)| l.as_str()),
                Some("OldKey"),
                "the imported key's label read back"
            );
            assert_eq!(
                book.get(&old_addr).map(|(_, k)| k.as_str()),
                Some("own"),
                "the imported key's own address"
            );
            // Scan-range counters + birthday written to the store.
            let db = rt.db.as_ref().expect("db");
            assert_eq!(
                db.settings_get("counter/0/external")
                    .expect("get")
                    .as_deref(),
                Some("1003")
            );
            assert_eq!(
                db.settings_get("counter/0/internal")
                    .expect("get")
                    .as_deref(),
                Some("1001")
            );
            // earliest key time 2026-08-01T00:00:00Z (1785542400) − 1 day
            assert_eq!(
                db.settings_get("birthday").expect("get").as_deref(),
                Some("1785456000")
            );
            // The restored counter drives the next allocation: 1003, and
            // the address matches public derivation from the stored xpub.
            let addr = rt.receive_address(None).expect("receive");
            assert_eq!(stored_indices(rt), vec![1003]);
            let want = WatchOnly::from_xpub(&xpub, 0, &rt.params)
                .expect("wo")
                .address(false, 1003, &rt.params)
                .expect("addr");
            assert_eq!(addr.display(&rt.params), want);
            Ok(())
        })
        .expect("check");

        shutdown();
        test_reset();
    }

    // ── P7-W2: restoring from a Core `wallet.dat` file ────────────────

    /// The committed encrypted fixture's throwaway password (a test
    /// password from the W1c card, not a real secret — it exists only in
    /// the test).
    const FIXTURE_DAT_PW: &str = "w1c-regtest-throwaway-2026";

    /// The two committed fixtures — the same files the rl-wallet importer
    /// tests read (plain from the W1b card, encrypted from W1c; both real
    /// Core regtest `wallet.dat`s).
    fn wallet_dat_fixture(name: &str) -> PathBuf {
        PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../rl-wallet/tests/data/"
        ))
        .join(name)
    }

    /// The addresses the file's own keys hold (self-consistent: each key's
    /// stored address derives from the key itself — the W1b/W1c importer
    /// tests pin exactly that).
    fn fixture_addresses(name: &str, password: &str) -> BTreeSet<String> {
        let bytes = std::fs::read(wallet_dat_fixture(name)).expect("fixture reads");
        let file = rl_wallet::import::parse_wallet_dat(
            &bytes,
            &Params::for_chain(Chain::Regtest),
            password,
            |_| true,
        )
        .expect("fixture parses");
        file.keys.iter().map(|k| k.address.clone()).collect()
    }

    /// What the restored wallet REACHES: every derived index below the
    /// restored counters (both chains, account 0) plus every imported
    /// key's address — the union a dump restore of this file would give.
    fn restored_addresses(rt: &CoreRuntime) -> BTreeSet<String> {
        let params = &rt.params;
        let mut out = BTreeSet::new();
        if let Some(w) = rt.watch_only.as_ref() {
            let wo = WatchOnly::from_xpub(&w.root().to_string(), 0, params).expect("wo");
            let db = rt.db.as_ref().expect("db");
            let count = |side: &str| -> u32 {
                db.settings_get(&format!("counter/0/{side}"))
                    .ok()
                    .flatten()
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0)
            };
            for i in 0..count("external") {
                out.insert(wo.address(false, i, params).expect("addr"));
            }
            for i in 0..count("internal") {
                out.insert(wo.address(true, i, params).expect("addr"));
            }
        }
        if let Some(imp) = rt.imported.as_ref() {
            for k in imp.keys() {
                out.insert(k.address(params).expect("addr"));
            }
        }
        out
    }

    fn encrypted_dat_req(name: &str, password: Option<&str>) -> RestoreWallet {
        RestoreWallet {
            name: name.to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::WalletDat {
                path: wallet_dat_fixture("wallet-regtest-encrypted.dat"),
                password: password.map(pw),
            },
            birthday: None,
        }
    }

    #[test]
    fn restore_wallet_dat_encrypted_reaches_the_script_addresses() {
        let _g = guard();
        let dir = new_dir("w2-dat-enc");
        start(cfg(dir, Chain::Regtest)).expect("start");
        let req = encrypted_dat_req("w1c", Some(FIXTURE_DAT_PW));
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore");
        with_runtime(|rt| {
            let want = fixture_addresses("wallet-regtest-encrypted.dat", FIXTURE_DAT_PW);
            let got = restored_addresses(rt);
            assert!(!want.is_empty(), "the fixture has keys");
            assert!(
                want.is_subset(&got),
                "every file address is reachable; missing {:?}",
                want.difference(&got)
            );
            // The fixture is not HD (the importer carries its keys as
            // imported WIFs, no keychain and no counters): the restored
            // wallet's reachable addresses are EXACTLY the file's own —
            // the same addresses a `dumpwallet` restore of the file would
            // import, no more and no less.
            assert_eq!(
                got, want,
                "the restore reaches exactly the file's addresses"
            );
            Ok(())
        })
        .expect("check");
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_wallet_dat_plain_reaches_the_file_addresses_and_ignores_a_password() {
        let _g = guard();
        let dir = new_dir("w2-dat-plain");
        start(cfg(dir, Chain::Regtest)).expect("start");
        let req = RestoreWallet {
            name: "w1b".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::WalletDat {
                path: wallet_dat_fixture("wallet-regtest-plain.dat"),
                // A password on a PLAIN file is ignored — Core ignores it
                // too: without a ckey row there is no lock to unlock, so
                // nothing ever reads the value.
                password: Some(pw("an-irrelevant-file-password")),
            },
            birthday: None,
        };
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore");
        with_runtime(|rt| {
            let want = fixture_addresses("wallet-regtest-plain.dat", "");
            let got = restored_addresses(rt);
            assert!(!want.is_empty(), "the fixture has keys");
            assert!(
                want.is_subset(&got),
                "every file address is reachable; missing {:?}",
                want.difference(&got)
            );
            // Same non-HD shape as the encrypted fixture: the reachable
            // addresses are exactly the file's own.
            assert_eq!(
                got, want,
                "the restore reaches exactly the file's addresses"
            );
            Ok(())
        })
        .expect("check");
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_wallet_dat_reopens_with_the_new_password() {
        let _g = guard();
        let dir = new_dir("w2-dat-reopen");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.restore_wallet(&encrypted_dat_req("reopen", Some(FIXTURE_DAT_PW))))
            .expect("restore");
        // The NEW (vault) password opens the restored wallet...
        with_runtime(|rt| {
            rt.unlock(TEST_PW.as_bytes())
                .expect("the new password opens it");
            rt.lock();
            // ...and the Core file's OWN password does not.
            assert_eq!(
                rt.unlock(FIXTURE_DAT_PW.as_bytes()),
                Err(CoreError::WrongPassword)
            );
            Ok(())
        })
        .expect("check");
        shutdown();
        test_reset();
        // After a restart the wallet is found again and opens with the new
        // password (not the file's).
        start(cfg(dir, Chain::Regtest)).expect("restart");
        with_runtime(|rt| {
            rt.unlock(TEST_PW.as_bytes())
                .expect("the new password reopens it");
            Ok(())
        })
        .expect("check");
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_wallet_dat_wrong_core_password_is_typed_and_leaves_no_wallet_file() {
        let _g = guard();
        let dir = new_dir("w2-dat-wrongpw");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        let req = encrypted_dat_req("wrong", Some("definitely-not-the-file-password"));
        let err = with_runtime(|rt| rt.restore_wallet(&req)).expect_err("typed error");
        assert_eq!(
            err,
            CoreError::Other("wallet.dat: wrong password".to_string()),
            "typed wrong password"
        );
        // The import failed before the persist step — the wallet FILE is
        // never written (nothing openable is left behind).
        assert!(
            !dir.join("wallets").join("wrong.sqlite").exists(),
            "no wallet file on a wrong password"
        );
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_wallet_dat_encrypted_without_password_is_typed_and_leaves_no_wallet_file() {
        let _g = guard();
        let dir = new_dir("w2-dat-nopw");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        let req = encrypted_dat_req("nopw", None);
        let err = with_runtime(|rt| rt.restore_wallet(&req)).expect_err("typed error");
        assert_eq!(
            err,
            CoreError::Other(
                "wallet.dat: the file is locked and a password is needed to open it".to_string()
            )
        );
        assert!(
            !dir.join("wallets").join("nopw.sqlite").exists(),
            "no wallet file when the password is missing"
        );
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_wallet_dat_truncated_file_is_typed_and_leaves_no_wallet_file() {
        let _g = guard();
        let dir = new_dir("w2-dat-trunc");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        // Cut the encrypted fixture mid-page (a torn write): the importer
        // cannot read it, and the wallet file is never written.
        let bytes =
            std::fs::read(wallet_dat_fixture("wallet-regtest-encrypted.dat")).expect("read");
        let truncated = dir.join("cut.dat");
        std::fs::write(&truncated, &bytes[..bytes.len() - 128]).expect("write");
        let req = RestoreWallet {
            name: "cut".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::WalletDat {
                path: truncated,
                password: Some(pw(FIXTURE_DAT_PW)),
            },
            birthday: None,
        };
        let err = with_runtime(|rt| rt.restore_wallet(&req)).expect_err("typed error");
        // The importer's BDB reader hits the torn end: the typed
        // "wallet.dat file: …" sentence (the importer's own detail), not a
        // panic.
        match &err {
            CoreError::Other(m) => assert!(
                m.starts_with("wallet.dat file: "),
                "a cut file is the importer's typed file error, got {m}"
            ),
            other => panic!("expected the importer's typed file error, got {other:?}"),
        }
        assert!(
            !dir.join("wallets").join("cut.sqlite").exists(),
            "no wallet file on a truncated input"
        );
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_wallet_dat_folder_is_a_typed_file_error() {
        let _g = guard();
        let dir = new_dir("w2-dat-folder");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        let req = RestoreWallet {
            name: "folder".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::WalletDat {
                path: dir, // the data directory itself — a folder
                password: None,
            },
            birthday: None,
        };
        let err = with_runtime(|rt| rt.restore_wallet(&req)).expect_err("typed error");
        assert_eq!(
            err,
            CoreError::Other("wallet.dat: the path is a folder, not a wallet file".to_string())
        );
        shutdown();
        test_reset();
    }

    #[test]
    #[cfg(unix)]
    fn restore_wallet_dat_fifo_and_dev_zero_link_are_refused_at_once() {
        let _g = guard();
        let dir = new_dir("w2-dat-fifo");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        // A FIFO has length 0 and would HANG the read forever; a link to
        // /dev/zero has length 0 too and would FILL the memory. Both are
        // refused by the regular-file check — at once, before any read —
        // and no wallet file is written.
        let fifo = dir.join("pipe.dat");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo runs");
        assert!(status.success(), "the fifo is created");
        let zero_link = dir.join("zero.dat");
        std::os::unix::fs::symlink("/dev/zero", &zero_link).expect("link");
        for (name, path) in [("fifo", fifo), ("zero link", zero_link)] {
            let req = RestoreWallet {
                name: "nonfile".to_string(),
                password: pw(TEST_PW),
                source: RestoreSource::WalletDat {
                    path,
                    password: None,
                },
                birthday: None,
            };
            let err = with_runtime(|rt| rt.restore_wallet(&req)).expect_err("typed error");
            assert_eq!(
                err,
                CoreError::Other("wallet.dat: the path isn't a file".to_string()),
                "the {name} is refused at once"
            );
        }
        assert!(
            !dir.join("wallets").join("nonfile.sqlite").exists(),
            "no wallet file after a refused non-file"
        );
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_wallet_dat_missing_file_is_a_typed_error() {
        let _g = guard();
        let dir = new_dir("w2-dat-missing");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        let req = RestoreWallet {
            name: "missing".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::WalletDat {
                path: dir.join("no-such-file.dat"),
                password: None,
            },
            birthday: None,
        };
        let err = with_runtime(|rt| rt.restore_wallet(&req)).expect_err("typed error");
        assert_eq!(
            err,
            CoreError::Other("wallet.dat: the file could not be found".to_string())
        );
        shutdown();
        test_reset();
    }

    #[test]
    #[cfg(unix)]
    fn restore_wallet_dat_non_utf8_path_passes_through_and_names_nothing() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let _g = guard();
        let dir = new_dir("w2-dat-osstr");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        // A file name that is not valid UTF-8 arrives as an OsStr (the api
        // takes PathBuf) and passes through untouched — the typed error
        // carries no part of the name (no user name in logs).
        let weird = dir.join(OsStr::from_bytes(b"wei\xc3\x28rd.dat"));
        let req = RestoreWallet {
            name: "osstr".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::WalletDat {
                path: weird,
                password: None,
            },
            birthday: None,
        };
        let err = with_runtime(|rt| rt.restore_wallet(&req)).expect_err("typed error");
        assert_eq!(
            err,
            CoreError::Other("wallet.dat: the file could not be found".to_string()),
            "non-UTF-8 paths reach the file lookup"
        );
        assert!(
            !err.to_string().contains("wei"),
            "the error names no part of the path"
        );
        shutdown();
        test_reset();
    }

    /// P6-X148: "the same password for both wallets" needs a file whose lock
    /// checks it: an unlocked file refuses it, and no wallet is left behind.
    #[test]
    fn restore_wallet_dat_plain_refuses_the_same_password_for_both() {
        let _g = guard();
        let dir = new_dir("w2-dat-same");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        let mut req = RestoreWallet {
            name: "same".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::WalletDat {
                path: wallet_dat_fixture("wallet-regtest-plain.dat"),
                password: Some(pw(TEST_PW)),
            },
            birthday: None,
        };
        let err = with_runtime(|rt| rt.restore_wallet(&req)).expect_err("refused");
        assert_eq!(
            err,
            CoreError::Other(
                "wallet.dat: the file has no password, so the one entered can't be checked. Leave it empty and choose a new password"
                    .to_string()
            )
        );
        // Nothing was written: the name is free, and without the typed
        // password the same file restores.
        req.source = RestoreSource::WalletDat {
            path: wallet_dat_fixture("wallet-regtest-plain.dat"),
            password: None,
        };
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore");
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_wallet_dat_over_the_limit_is_refused_by_size_without_reading() {
        let _g = guard();
        let dir = new_dir("w2-dat-huge");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        // A SPARSE file: one byte past the cap as declared size,
        // zero bytes on disk. The size check refuses before any read —
        // the import never sees it, and no wallet file is written.
        let huge = dir.join("huge.dat");
        let f = std::fs::File::create(&huge).expect("create");
        f.set_len(MAX_WALLET_DAT_BYTES + 1).expect("set len");
        let req = RestoreWallet {
            name: "huge".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::WalletDat {
                path: huge,
                password: None,
            },
            birthday: None,
        };
        let err = with_runtime(|rt| rt.restore_wallet(&req)).expect_err("refused by size");
        assert_eq!(
            err,
            CoreError::Other(
                "wallet.dat: the file is larger than 4 GB and is refused without reading it"
                    .to_string()
            )
        );
        assert!(!dir.join("wallets").join("huge.sqlite").exists());
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_wallet_dat_labels_and_birthday_arrive() {
        let _g = guard();
        let dir = new_dir("w2-dat-labels");
        start(cfg(dir, Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.restore_wallet(&encrypted_dat_req("labels", Some(FIXTURE_DAT_PW))))
            .expect("restore");
        with_runtime(|rt| {
            // The label(s) the file carried arrive in the address book as
            // `own` rows on the file's own addresses (an import label
            // names the wallet's own address, never a contact).
            let book = address_book(rt);
            let file_addrs = fixture_addresses("wallet-regtest-encrypted.dat", FIXTURE_DAT_PW);
            let own_labeled: Vec<_> = book
                .iter()
                .filter(|(_, (l, k))| k == "own" && !l.is_empty())
                .collect();
            assert!(!own_labeled.is_empty(), "a label arrived: {book:?}");
            for (a, _) in &own_labeled {
                assert!(
                    file_addrs.contains(a.as_str()),
                    "the labeled address is the file's: {a}"
                );
            }
            // The file's earliest key time minus a day becomes the restored
            // birthday (the shared persist writes it).
            let db = rt.db.as_ref().expect("db");
            let b = db
                .settings_get("birthday")
                .expect("get")
                .expect("the birthday arrives")
                .parse::<i64>()
                .expect("unix seconds");
            assert!(b > 0, "a positive birthday, got {b}");
            Ok(())
        })
        .expect("check");
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_wallet_dat_result_carries_the_one_wallet_warning() {
        let _g = guard();
        let dir = new_dir("w2-dat-warn");
        start(cfg(dir, Chain::Regtest)).expect("start");
        let info =
            with_runtime(|rt| rt.restore_wallet(&encrypted_dat_req("warn", Some(FIXTURE_DAT_PW))))
                .expect("restore");
        assert!(
            info.warnings
                .iter()
                .any(|w| w == WALLET_DAT_ONE_WALLET_WARNING),
            "the one-wallet warning rides the result: {:?}",
            info.warnings
        );
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_wallet_dat_secrets_never_land_on_disk_or_in_errors() {
        let _g = guard();
        let dir = new_dir("w2-dat-secret");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.restore_wallet(&encrypted_dat_req("secret", Some(FIXTURE_DAT_PW))))
            .expect("restore");
        shutdown();
        test_reset();
        // The vault password (TEST_PW) and the Core file password
        // (FIXTURE_DAT_PW) appear NOWHERE in the store's bytes.
        let mut found = Vec::new();
        let mut stack = vec![dir.as_path().to_owned()];
        while let Some(p) = stack.pop() {
            let md = match std::fs::metadata(&p) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if md.is_dir() {
                stack.extend(
                    std::fs::read_dir(&p)
                        .expect("read dir")
                        .flatten()
                        .map(|e| e.path()),
                );
            } else {
                let bytes = std::fs::read(&p).expect("read");
                let hay = String::from_utf8_lossy(&bytes);
                for secret in [TEST_PW, FIXTURE_DAT_PW] {
                    if hay.contains(secret) {
                        found.push(format!("{p:?} contains a password"));
                    }
                }
            }
        }
        assert!(found.is_empty(), "{found:?}");
        // And neither password appears in the typed error texts.
        for msg in [
            "wallet.dat: wrong password",
            "wallet.dat: the file is locked and a password is needed to open it",
            "wallet.dat: the path is a folder, not a wallet file",
            "wallet.dat: the file could not be found",
            "wallet.dat: the file is larger than 4 GB and is refused without reading it",
        ] {
            assert!(!msg.contains(TEST_PW));
            assert!(!msg.contains(FIXTURE_DAT_PW));
        }
    }

    #[test]
    fn restore_wif_routes_to_b3_wif_path() {
        let _g = guard();
        let dir = new_dir("z9k2-wif");
        let wif = wif_encode(&[1u8; 32], true, &Params::REGTEST);

        start(cfg(dir, Chain::Regtest)).expect("start");
        let req = RestoreWallet {
            name: "wif".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::Wif(wif),
            birthday: None,
        };
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore");

        with_runtime(|rt| {
            assert!(rt.keychain.is_none(), "WIF import has no HD keychain");
            let want = rt
                .imported
                .as_ref()
                .expect("imported account")
                .keys()
                .next()
                .expect("k")
                .address(&rt.params)
                .expect("addr");
            assert_eq!(rt.imported.as_ref().expect("imported account").len(), 1);
            assert!(
                rt.watch_only.is_none(),
                "no xpub row for an imported-only wallet"
            );
            assert!(address_book(rt).is_empty());
            // Receive falls back to the imported key (unlocked material).
            let a = rt.receive_address(None).expect("receive");
            assert_eq!(a.display(&rt.params), want);
            Ok(())
        })
        .expect("check");

        shutdown();
        test_reset();
    }

    /// P6-X74 (the owner, 11-27): "New address" asks Core where new addresses
    /// come from. A WIF import has no key chain of its own (only the
    /// imported key); a dumpwallet file with an HD section has both (its
    /// words AND imported keys); a created wallet has its chain and no
    /// imported key. The imported-key warning's acknowledgement is per
    /// wallet: it lives in the wallet's own file and survives a restart.
    #[test]
    fn address_source_tells_imported_keys_from_the_wallets_own_chain() {
        let _g = guard();
        let src = || with_runtime(|rt| rt.address_source()).expect("address_source");

        // WIF import: imported key only, no chain, no words.
        let dir = new_dir("x74-wif");
        start(cfg(dir, Chain::Regtest)).expect("start");
        let req = RestoreWallet {
            name: "wif".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::Wif(wif_encode(&[1u8; 32], true, &Params::REGTEST)),
            birthday: None,
        };
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore wif");
        assert_eq!(
            src(),
            AddressSource {
                hd_chain: false,
                imported_keys: true,
                words: false,
                imported_warning_seen: false,
            },
            "a WIF wallet has no chain to make new addresses from"
        );
        // Locked, the imported key is still known (its address row).
        with_runtime(|rt| {
            rt.lock();
            Ok(())
        })
        .expect("lock");
        assert!(src().imported_keys && !src().hd_chain, "locked WIF wallet");
        shutdown();
        test_reset();

        // Dumpwallet with an HD section: the chain, its words, and an
        // imported key. The acknowledgement persists across a restart.
        let dir = new_dir("x74-dump");
        let dump_path = dir.join("dump.txt");
        std::fs::write(&dump_path, dump_fixture()).expect("write fixture");
        start(cfg(dir.clone(), Chain::Mainnet)).expect("start");
        let req = RestoreWallet {
            name: "dump".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::DumpFile(dump_path),
            birthday: None,
        };
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore dump");
        assert_eq!(
            src(),
            AddressSource {
                hd_chain: true,
                imported_keys: true,
                words: true,
                imported_warning_seen: false,
            },
            "a dump with an HD section has its own chain beside the imported key"
        );
        with_runtime(|rt| rt.acknowledge_imported_key_warning()).expect("acknowledge");
        assert!(
            src().imported_warning_seen,
            "the acknowledgement is recorded"
        );
        shutdown();
        start(cfg(dir, Chain::Mainnet)).expect("restart");
        assert!(
            src().imported_warning_seen,
            "the acknowledgement survives a restart (it is in the wallet file)"
        );
        with_runtime(|rt| rt.unlock(TEST_PW.as_bytes())).expect("unlock");
        let s = src();
        assert!(
            s.hd_chain && s.imported_keys && s.words,
            "after unlock: {s:?}"
        );
        shutdown();
        test_reset();

        // A created wallet: its chain and words, no imported key.
        let dir = new_dir("x74-create");
        start(cfg(dir, Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.create_wallet(&create_req("made"))).expect("create");
        assert_eq!(
            src(),
            AddressSource {
                hd_chain: true,
                imported_keys: false,
                words: true,
                imported_warning_seen: false,
            },
            "a created wallet has no imported key"
        );
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_words_routes_to_b2_mnemonic_seed() {
        let _g = guard();
        let dir = new_dir("z9k2-words");
        start(cfg(dir, Chain::Mainnet)).expect("start");
        let req = RestoreWallet {
            name: "words".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::Mnemonic {
                words: M12.to_string(),
                passphrase: None,
            },
            birthday: None,
        };
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore");

        with_runtime(|rt| {
            // B2's mnemonic-seed path: master xprv equals the published
            // vector for M12 (passphrase "").
            assert_eq!(
                rt.keychain.as_ref().expect("keychain").xprv().to_string(),
                M12_XPRV
            );
            assert!(rt.imported.is_none());
            assert!(rt.watch_only.is_some(), "xpub row stored");
            Ok(())
        })
        .expect("check");

        shutdown();
        test_reset();
    }

    /// P6-V17-F1 (review D1, finding 047): while unlocked, a receive address
    /// comes from the wallet's own keys, even when the in-memory xpub cache
    /// holds another account's xpub. (Mutation `xpubderive`, which makes
    /// `derive_external` ignore the keys, turns this red.)
    #[test]
    fn unlocked_receive_address_comes_from_the_keys_not_the_xpub_cache() {
        let _g = guard();
        let dir = new_dir("v17f1-keys-first");
        start(cfg(dir, Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.create_wallet(&create_req("own"))).expect("create");
        with_runtime(|rt| {
            let own = rt
                .keychain
                .as_ref()
                .expect("unlocked: the keys are at hand")
                .address(DEFAULT_ACCOUNT, false, 0, &rt.params)
                .expect("own address");
            let m = Mnemonic::from_words(M12).expect("vector");
            let foreign = Keychain::from_mnemonic(&m, "", &rt.params)
                .expect("derive")
                .xpub_for_account(0)
                .expect("xpub")
                .to_string();
            let wo =
                WatchOnly::from_xpub(&foreign, DEFAULT_ACCOUNT, &rt.params).expect("foreign cache");
            let theirs = wo.address(false, 0, &rt.params).expect("theirs");
            assert_ne!(own, theirs, "the swap is visible");
            rt.watch_only = Some(wo);
            let a0 = rt.receive_address(None).expect("receive");
            assert_eq!(a0.display(&rt.params), own, "the wallet's own address");
            Ok(())
        })
        .expect("check");
        shutdown();
        test_reset();
    }

    #[test]
    fn restore_xpub_routes_to_b2_watch_only() {
        let _g = guard();
        let dir = new_dir("z9k2-xpub");
        let m = Mnemonic::from_words(M12).expect("vector");
        let kc = Keychain::from_mnemonic(&m, "", &Params::MAINNET).expect("derive");
        let xpub = kc.xpub_for_account(0).expect("xpub").to_string();

        start(cfg(dir, Chain::Mainnet)).expect("start");
        let req = RestoreWallet {
            name: "watch".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::Xpub(xpub),
            birthday: None,
        };
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore");

        with_runtime(|rt| {
            assert!(rt.keychain.is_none(), "watch-only holds no keys");
            assert!(rt.imported.is_none());
            let want = rt
                .watch_only
                .as_ref()
                .expect("watch-only cache")
                .address(false, 0, &rt.params)
                .expect("addr");
            // Public derivation matches private derivation byte-for-byte.
            let a0 = rt.receive_address(None).expect("receive");
            assert_eq!(a0.display(&rt.params), want);
            assert_eq!(stored_indices(rt), vec![0]);
            Ok(())
        })
        .expect("check");

        shutdown();
        test_reset();
    }

    #[test]
    fn restore_malformed_is_typed_and_store_untouched() {
        let _g = guard();
        let dir = new_dir("z9k2-malformed");
        std::fs::write(dir.join("garbage.txt"), b"this is not a dump at all\n###\n")
            .expect("write");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");

        let bad_sources = [
            // words: not a BIP39 mnemonic
            RestoreSource::Mnemonic {
                words: "definitely not twelve valid bip39 words here nope".to_string(),
                passphrase: None,
            },
            // xpub: not base58check
            RestoreSource::Xpub("xpub-not-base58check!!".to_string()),
            // dumpwallet: garbage file
            RestoreSource::DumpFile(dir.join("garbage.txt")),
            // wif: garbage
            RestoreSource::Wif("LnotAWIF".to_string()),
        ];

        for (i, source) in bad_sources.iter().enumerate() {
            let err = with_runtime(|rt| {
                rt.restore_wallet(&RestoreWallet {
                    name: format!("bad{i}"),
                    password: pw(TEST_PW),
                    source: source.clone(),
                    birthday: None,
                })
            })
            .expect_err(&format!("source {i} must fail"));
            assert!(
                matches!(err, CoreError::Other(_)),
                "source {i}: expected typed Other, got {err:?}"
            );
        }
        with_runtime(|rt| {
            assert!(rt.db.is_none(), "no wallet opened");
            assert!(rt.wallet_name().is_none());
            Ok(())
        })
        .expect("check");
        // No partial files: the wallets dir is empty.
        let wallets = dir.join("regtest").join("wallets");
        let n = std::fs::read_dir(&wallets)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .count();
        assert_eq!(n, 0, "store must be untouched on malformed input");

        shutdown();
        test_reset();
    }

    // ----------------------------------------------------------------
    // receive_address: advances across calls and across lock/unlock + restart

    #[test]
    fn receive_address_advances_and_survives_restart() {
        let _g = guard();
        let dir = new_dir("z9k2-advance");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.create_wallet(&create_req("adv"))).expect("create");

        let a0 = with_runtime(|rt| rt.receive_address(None)).expect("a0");
        let a1 = with_runtime(|rt| rt.receive_address(Some("lbl"))).expect("a1");
        assert_ne!(a0, a1);

        // Locked: derivation is still possible via the xpub row.
        with_runtime(|rt| {
            rt.lock();
            Ok(())
        })
        .expect("lock");
        let a2 = with_runtime(|rt| rt.receive_address(None)).expect("a2 while locked");
        // Unlocked again.
        with_runtime(|rt| rt.unlock(TEST_PW.as_bytes())).expect("unlock");
        let a3 = with_runtime(|rt| rt.receive_address(None)).expect("a3");

        with_runtime(|rt| {
            assert_eq!(stored_indices(rt), vec![0, 1, 2, 3]);
            let book = address_book(rt);
            let a1s = a1.display(&rt.params);
            assert_eq!(
                book.get(&a1s),
                Some(&("lbl".to_string(), "own".to_string())),
                "the receive label is an own-address label"
            );
            Ok(())
        })
        .expect("check");

        // Restart: the counters and stored rows survive (B1 restart pattern).
        shutdown();
        start(cfg(dir.clone(), Chain::Regtest)).expect("restart");
        with_runtime(|rt| {
            assert_eq!(rt.wallet_name(), Some("adv"), "wallet reopened by name");
            assert!(!rt.is_unlocked(), "restart starts locked");
            Ok(())
        })
        .expect("check");
        let a4 = with_runtime(|rt| rt.receive_address(None)).expect("a4 after restart");
        with_runtime(|rt| {
            assert_eq!(stored_indices(rt), vec![0, 1, 2, 3, 4]);
            let a4s = a4.display(&rt.params);
            for prev in [&a0, &a1, &a2, &a3] {
                assert_ne!(a4s, prev.display(&rt.params), "duplicate address");
            }
            Ok(())
        })
        .expect("check");

        shutdown();
        test_reset();
    }

    // ----------------------------------------------------------------
    // gap-window seeding from the persisted counters (P4F-21)

    /// Write the persisted allocation counters for account 0.
    fn set_counters(rt: &mut CoreRuntime, external: u32, internal: u32) {
        let db = rt.db.as_ref().expect("db");
        db.settings_set(
            &format!("counter/{DEFAULT_ACCOUNT}/external"),
            &external.to_string(),
        )
        .expect("set external counter");
        db.settings_set(
            &format!("counter/{DEFAULT_ACCOUNT}/internal"),
            &internal.to_string(),
        )
        .expect("set internal counter");
    }

    #[test]
    fn reopened_wallet_watches_restored_counter_gap() {
        // PLAN §3.13: a Core dump carries the exact chain counters (a Core
        // keypool is 1,000 keys, so most dumps sit near 1,000); a wallet
        // reopened in a fresh runtime must watch `next - 1 + 50`, not only
        // 0..50 (P4F-4 scenario 6 live-found the 1005 counter case).
        let _g = guard();
        let dir = new_dir("z9k2-gapcounters");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.create_wallet(&create_req("gc"))).expect("create");
        with_runtime(|rt| {
            set_counters(rt, 1005, 1004);
            Ok(())
        })
        .expect("counters");
        shutdown();
        // Reopened in a fresh runtime — the gap policy starts fresh every
        // process, so the window must be seeded from the persisted
        // counters here.
        start(cfg(dir.clone(), Chain::Regtest)).expect("reopen");
        with_runtime(|rt| {
            assert_eq!(
                rt.gap.window(false),
                0..1054,
                "external: counter 1005 → used 1004 → window to 1054"
            );
            assert_eq!(
                rt.gap.window(true),
                0..1053,
                "internal: counter 1004 → used 1003 → window to 1053"
            );
            Ok(())
        })
        .expect("windows");
        shutdown();
        test_reset();
    }

    #[test]
    fn create_wallet_keeps_default_window() {
        // P4F-I guard (P4F-21-R F1): a freshly created wallet carries no
        // counters and no address rows — reopened in a fresh runtime it
        // must keep the default 0..50 window on both chains, not
        // over-seed.
        let _g = guard();
        let dir = new_dir("z9k2-dwcreate");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.create_wallet(&create_req("dw"))).expect("create");
        shutdown();
        start(cfg(dir.clone(), Chain::Regtest)).expect("reopen");
        with_runtime(|rt| {
            assert_eq!(
                rt.gap.window(false),
                0..50,
                "external: no counters → default window"
            );
            assert_eq!(
                rt.gap.window(true),
                0..50,
                "internal: no counters → default window"
            );
            Ok(())
        })
        .expect("windows");
        shutdown();
        test_reset();
    }

    #[test]
    fn xpub_restore_keeps_default_window() {
        // P4F-I guard (P4F-21-R F1): an xpub restore carries no counters
        // either — both chains keep the default 0..50 window in the
        // restore process, and again after a reopen.
        let _g = guard();
        let dir = new_dir("z9k2-dwxpub");
        let m = Mnemonic::from_words(M12).expect("vector");
        let kc = Keychain::from_mnemonic(&m, "", &Params::MAINNET).expect("derive");
        let xpub = kc.xpub_for_account(0).expect("xpub").to_string();
        start(cfg(dir.clone(), Chain::Mainnet)).expect("start");
        let req = RestoreWallet {
            name: "dw".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::Xpub(xpub),
            birthday: None,
        };
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore");
        with_runtime(|rt| {
            assert_eq!(
                rt.gap.window(false),
                0..50,
                "external: no counters → default window"
            );
            assert_eq!(
                rt.gap.window(true),
                0..50,
                "internal: no counters → default window"
            );
            Ok(())
        })
        .expect("windows");
        shutdown();
        start(cfg(dir.clone(), Chain::Mainnet)).expect("reopen");
        with_runtime(|rt| {
            assert_eq!(
                rt.gap.window(false),
                0..50,
                "external: default window survives the reopen"
            );
            assert_eq!(
                rt.gap.window(true),
                0..50,
                "internal: default window survives the reopen"
            );
            Ok(())
        })
        .expect("windows after reopen");
        shutdown();
        test_reset();
    }

    #[test]
    fn reopened_wallet_watches_allocated_receives_gap() {
        // The same seed rule covers a plain wallet across restarts:
        // `receive` marks its index used in memory only, so after a
        // restart the window was back to 0..50 and every address handed
        // out past 49 was invisible until a payment below it arrived.
        let _g = guard();
        let dir = new_dir("z9k2-gaprecv");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.create_wallet(&create_req("gr"))).expect("create");
        // Allocate 60 receive addresses: the counter reaches 60, the last
        // allocated index is 59.
        for _ in 0..60 {
            with_runtime(|rt| rt.receive_address(None)).expect("receive");
        }
        shutdown();
        start(cfg(dir.clone(), Chain::Regtest)).expect("reopen");
        with_runtime(|rt| {
            assert_eq!(
                rt.gap.window(false),
                0..109,
                "external: last allocation 59 + gap 50"
            );
            assert_eq!(rt.gap.window(true), 0..50, "internal untouched");
            Ok(())
        })
        .expect("windows");
        shutdown();
        test_reset();
    }

    #[test]
    fn mark_paid_records_payment_at_restored_gap() {
        use crate::spv::{RuntimeWatch, WalletWatch};
        use rl_primitives::address::Address;

        // A restored wallet (counters 1005/1004) that receives at index
        // 1004: `mark_paid` must resolve the hash inside the seeded
        // window, mark it used, and persist its row so the scan keeps
        // the coin (P3-B4-11 item 4).
        let _g = guard();
        let dir = new_dir("z9k2-gapmark");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.create_wallet(&create_req("gm"))).expect("create");
        with_runtime(|rt| {
            set_counters(rt, 1005, 1004);
            Ok(())
        })
        .expect("counters");
        shutdown();
        start(cfg(dir.clone(), Chain::Regtest)).expect("reopen");
        let h = with_runtime(|rt| {
            let wo = rt.watch_only.as_ref().expect("watch-only cache");
            let addr = wo.address(false, 1004, &rt.params).expect("derive 1004");
            match Address::parse(&addr, &rt.params) {
                Ok(Address::P2pkh(h)) | Ok(Address::P2sh(h)) => Ok(Some(h)),
                _ => Ok(None),
            }
        })
        .expect("resolve hash")
        .expect("p2pkh hash160");
        let watch = RuntimeWatch;
        WalletWatch::mark_paid(&watch, &h).expect("mark_paid");
        with_runtime(|rt| {
            assert_eq!(
                rt.gap.max_used(false),
                Some(1004),
                "the paid index is marked used (window now 0..1054)"
            );
            assert!(
                stored_indices(rt).contains(&1004),
                "mark_paid persisted the addresses row"
            );
            Ok(())
        })
        .expect("check");
        shutdown();
        test_reset();
    }

    // ----------------------------------------------------------------
    // xpub export (v0 shortcut) + start/shutdown shape

    #[test]
    fn xpub_export_matches_stored_row() {
        let _g = guard();
        let dir = new_dir("z9k2-xpub-export");
        start(cfg(dir, Chain::Regtest)).expect("start");
        let info = with_runtime(|rt| rt.create_wallet(&create_req("xp"))).expect("create");
        let info_xpub = info.xpub.expect("xpub in info");
        with_runtime(|rt| {
            // v0 shortcut — superseded by the P3-B4 snapshot: the exported
            // xpub is read back from B1's keychain storage.
            let row = CoreRuntime::read_xpub_row(rt.db.as_ref().expect("db")).expect("row");
            assert_eq!(row.as_deref(), Some(info_xpub.as_str()));
            let wo = rt.watch_only.as_ref().expect("cache");
            assert_eq!(wo.root().to_string(), info_xpub);
            Ok(())
        })
        .expect("check");
        shutdown();
        test_reset();
    }

    #[test]
    fn start_fresh_and_shutdown_clears_slot() {
        let _g = guard();
        let dir = new_dir("z9k2-start");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        with_runtime(|rt| {
            assert!(rt.db.is_none());
            assert!(rt.wallet_name().is_none());
            assert!(!rt.is_unlocked());
            Ok(())
        })
        .expect("fresh");
        shutdown();
        assert!(
            matches!(
                with_runtime(|rt| Ok(rt.is_unlocked())),
                Err(CoreError::NotStarted)
            ),
            "slot cleared after shutdown"
        );
        // A fresh start on the same dir works again.
        start(cfg(dir, Chain::Regtest)).expect("restart");
        shutdown();
        test_reset();
    }

    #[test]
    fn start_twice_fails() {
        let _g = guard();
        let dir = new_dir("z9k2-twice");
        start(cfg(dir.clone(), Chain::Regtest)).expect("first");
        let err = start(cfg(dir, Chain::Regtest)).expect_err("second start");
        assert!(matches!(err, CoreError::Other(_)));
        shutdown();
        test_reset();
    }

    #[test]
    fn start_with_multiple_wallets_fails() {
        let _g = guard();
        let dir = new_dir("z9k2-multi");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.create_wallet(&create_req("w1"))).expect("create");
        shutdown();
        let wallets = dir.join("regtest").join("wallets");
        std::fs::copy(wallets.join("w1.sqlite"), wallets.join("w2.sqlite")).expect("copy");
        let err = start(cfg(dir, Chain::Regtest)).expect_err("multiple wallets");
        assert!(matches!(err, CoreError::Other(_)));
        test_reset();
    }

    #[test]
    fn operations_before_start_are_not_started() {
        let _g = guard();
        assert!(matches!(
            with_runtime(|rt| {
                let _ = rt.unlock(TEST_PW.as_bytes());
                Ok(())
            }),
            Err(CoreError::NotStarted)
        ));
        test_reset();
    }

    // ----------------------------------------------------------------
    // stored_account_xpub — the v0 free function (card P2-B4-F; B4-R F1)

    #[test]
    fn stored_account_xpub_returns_stored_row() {
        let _g = guard();
        let dir = new_dir("z9k2-xpubfn");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        let info = with_runtime(|rt| rt.create_wallet(&create_req("w1"))).expect("create");
        let xpub = info.xpub.expect("create stores an xpub");
        shutdown();

        assert_eq!(stored_account_xpub(&dir, Chain::Regtest), Ok(Some(xpub)));
        test_reset();
    }

    #[test]
    fn stored_account_xpub_no_wallet_is_typed_error() {
        let _g = guard();
        let dir = new_dir("z9k2-xpubfn-nowallet");
        assert!(
            matches!(
                stored_account_xpub(&dir, Chain::Regtest),
                Err(CoreError::NoWallet)
            ),
            "an absent data dir has no wallet"
        );
        test_reset();
    }

    #[test]
    fn stored_account_xpub_wif_only_wallet_has_no_xpub() {
        let _g = guard();
        let dir = new_dir("z9k2-xpubfn-wif");
        let wif = wif_encode(&[1u8; 32], true, &Params::REGTEST);

        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        let req = RestoreWallet {
            name: "wif".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::Wif(wif),
            birthday: None,
        };
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore");
        shutdown();

        // No xpub row (WIF-only) — an empty table is not an error.
        assert_eq!(stored_account_xpub(&dir, Chain::Regtest), Ok(None));
        test_reset();
    }

    #[test]
    fn stored_account_xpub_fails_closed_on_truncated_store_with_wal() {
        // Card P2-B4-R F1 repro (t_b97f5dea comment 245): a committed
        // change sits in the `-wal` while the main file is truncated to
        // one page — the partial-copy / crash state SQLite itself
        // rejects ("database disk image is malformed"). The helper must
        // return `Err`, never `Ok(Some(_))`.
        let _g = guard();
        let dir = new_dir("z9k2-xpubfn-trunc");
        start(cfg(dir.clone(), Chain::Mainnet)).expect("start");
        with_runtime(|rt| rt.create_wallet(&create_req("w1"))).expect("create");
        shutdown();

        // Leave a committed change in the -wal: open the store, disable
        // auto-checkpoint, commit an UPDATE to `keys`, keep the
        // connection open (the frame stays unapplied).
        let db_path = dir
            .join(Chain::Mainnet.name())
            .join("wallets")
            .join("w1.sqlite");
        let conn = rusqlite::Connection::open(&db_path).expect("open");
        conn.execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .expect("disable auto-checkpoint");
        conn.execute("UPDATE keys SET xpub = xpub || 'A'", [])
            .expect("commit the UPDATE to the WAL");
        let wal = db_path.with_extension("sqlite-wal");
        assert!(wal.is_file(), "the committed change must sit in the -wal");

        // Second data dir, same layout: the main file truncated to one
        // page + the -wal sidecar as-is. The store is multi-page, so the
        // truncation drops referenced pages (the F1 state).
        assert!(
            std::fs::metadata(&db_path).expect("stat").len() > 4096,
            "the created store is multi-page before truncation"
        );
        let copy_dir = new_dir("z9k2-xpubfn-trunc-copy");
        let wallets = copy_dir.join(Chain::Mainnet.name()).join("wallets");
        std::fs::create_dir_all(&wallets).expect("mkdir");
        let raw = std::fs::read(&db_path).expect("read the main file");
        std::fs::write(wallets.join("w1.sqlite"), &raw[..4096]).expect("truncated copy");
        std::fs::copy(&wal, wallets.join("w1.sqlite-wal")).expect("wal copy");

        match stored_account_xpub(&copy_dir, Chain::Mainnet) {
            Ok(Some(_)) => panic!("a corrupt store must never serve an xpub"),
            Ok(None) => panic!("a corrupt store must not pass for a valid wallet"),
            Err(e) => assert!(
                matches!(e, CoreError::Io(_) | CoreError::Other(_)),
                "a typed store error, got {e:?}"
            ),
        }

        drop(conn); // the original store is not used any more
        let _ = std::fs::remove_dir_all(&copy_dir);
        test_reset();
    }

    // ----------------------------------------------------------------
    // P6-V09 (finding 064): the new-password rule on every entry point,
    // NFC before the KDF, and old vaults unlocking with the bytes as typed.

    /// A second compliant, unlisted test password (never a real one).
    const TEST_PW_2: &str = "Zx8$Lm3!qR7v";

    /// The weak passwords every entry point refuses for the wallet named
    /// `savings`, with the rule each one breaks first.
    fn weak_table() -> Vec<(&'static str, crate::api::PasswordProblem)> {
        use crate::api::PasswordProblem as P;
        vec![
            ("", P::Empty),
            (" ", P::AllWhitespace),
            ("Ab1!efghijk", P::TooShort), // 11 characters
            ("Password123!", P::Common),  // meets all five lines
            ("My-Savings-7Q", P::ContainsWalletName),
            ("kp4!zw9#mq2x", P::NoUpper),
            ("KP4!ZW9#MQ2X", P::NoLower),
            ("Kpx!zWy#mQqx", P::NoDigit),
            ("Kp4xzW9ymQ2x", P::NoSpecial),
        ]
    }

    fn assert_weak<T: std::fmt::Debug>(
        res: Result<T, CoreError>,
        want: crate::api::PasswordProblem,
        ctx: &str,
    ) {
        match res {
            Err(CoreError::WeakPassword(p)) => assert_eq!(p, want, "{ctx}"),
            other => panic!("{ctx}: expected WeakPassword({want:?}), got {other:?}"),
        }
    }

    fn hex_bytes(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    /// The stored vault envelope's first byte (its version).
    fn envelope_version(rt: &CoreRuntime) -> u8 {
        let blob: Vec<u8> = rt
            .db
            .as_ref()
            .expect("db")
            .conn()
            .query_row("SELECT blob FROM vault WHERE id = 1", [], |r| r.get(0))
            .expect("vault row");
        blob[0]
    }

    #[test]
    fn v09_create_refuses_weak_passwords_and_accepts_a_compliant_one() {
        let _g = guard();
        let dir = new_dir("v09-create");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        for (weak, want) in weak_table() {
            let req = CreateWallet {
                name: "savings".to_string(),
                password: pw(weak),
                passphrase: None,
            };
            assert_weak(
                with_runtime(|rt| rt.create_wallet(&req)),
                want,
                &format!("create {weak:?}"),
            );
            with_runtime(|rt| {
                assert!(rt.db.is_none(), "{weak:?}: no wallet opened");
                Ok(())
            })
            .expect("check");
            assert!(
                !dir.join("regtest/wallets/savings.sqlite").exists(),
                "{weak:?}: no wallet file written"
            );
        }
        let req = CreateWallet {
            name: "savings".to_string(),
            password: pw(TEST_PW),
            passphrase: None,
        };
        with_runtime(|rt| rt.create_wallet(&req)).expect("a compliant password creates");
        shutdown();
        test_reset();
    }

    #[test]
    fn v09_restore_refuses_weak_passwords_from_all_four_sources() {
        let _g = guard();
        let m = Mnemonic::from_words(M12).expect("vector");
        let kc = Keychain::from_mnemonic(&m, "", &Params::MAINNET).expect("derive");
        let xpub = kc.xpub_for_account(0).expect("xpub").to_string();
        let wif = wif_encode(&[1u8; 32], true, &Params::MAINNET);
        for (tag, which) in [("words", 0), ("xpub", 1), ("dump", 2), ("wif", 3)] {
            let dir = new_dir(&format!("v09-restore-{tag}"));
            let dump_path = dir.join("dump.txt");
            std::fs::write(&dump_path, dump_fixture()).expect("write fixture");
            let source = match which {
                0 => RestoreSource::Mnemonic {
                    words: M12.to_string(),
                    passphrase: None,
                },
                1 => RestoreSource::Xpub(xpub.clone()),
                2 => RestoreSource::DumpFile(dump_path),
                _ => RestoreSource::Wif(wif.clone()),
            };
            start(cfg(dir.clone(), Chain::Mainnet)).expect("start");
            for (weak, want) in weak_table() {
                let req = RestoreWallet {
                    name: "savings".to_string(),
                    password: pw(weak),
                    source: source.clone(),
                    birthday: None,
                };
                assert_weak(
                    with_runtime(|rt| rt.restore_wallet(&req)),
                    want,
                    &format!("restore {tag} {weak:?}"),
                );
                with_runtime(|rt| {
                    assert!(rt.db.is_none(), "{tag} {weak:?}: no wallet opened");
                    Ok(())
                })
                .expect("check");
            }
            let req = RestoreWallet {
                name: "savings".to_string(),
                password: pw(TEST_PW),
                source,
                birthday: None,
            };
            with_runtime(|rt| rt.restore_wallet(&req))
                .unwrap_or_else(|e| panic!("{tag}: a compliant password restores: {e}"));
            shutdown();
            test_reset();
        }
    }

    #[test]
    fn v09_change_password_refuses_weak_and_keeps_the_old_one() {
        let _g = guard();
        let dir = new_dir("v09-change");
        start(cfg(dir, Chain::Regtest)).expect("start");
        let req = CreateWallet {
            name: "savings".to_string(),
            password: pw(TEST_PW),
            passphrase: None,
        };
        with_runtime(|rt| rt.create_wallet(&req)).expect("create");
        for (weak, want) in weak_table() {
            assert_weak(
                with_runtime(|rt| rt.change_password(TEST_PW.as_bytes(), weak.as_bytes())),
                want,
                &format!("change to {weak:?}"),
            );
        }
        // Every refusal left the old password in place.
        with_runtime(|rt| rt.unlock(TEST_PW.as_bytes())).expect("old password still unlocks");
        with_runtime(|rt| rt.change_password(TEST_PW.as_bytes(), TEST_PW_2.as_bytes()))
            .expect("a compliant new password is accepted");
        with_runtime(|rt| rt.unlock(TEST_PW_2.as_bytes())).expect("new password unlocks");
        assert!(matches!(
            with_runtime(|rt| rt.unlock(TEST_PW.as_bytes())),
            Err(CoreError::WrongPassword)
        ));
        shutdown();
        test_reset();
    }

    #[test]
    fn v09_composed_and_decomposed_e_unlock_the_same_new_vault() {
        let _g = guard();
        let dir = new_dir("v09-nfc");
        start(cfg(dir, Chain::Regtest)).expect("start");
        let composed = "Caf\u{e9}-Strong-9x!";
        let decomposed = "Cafe\u{301}-Strong-9x!";
        assert_ne!(composed.as_bytes(), decomposed.as_bytes());
        let req = CreateWallet {
            name: "nfc".to_string(),
            password: pw(composed),
            passphrase: None,
        };
        with_runtime(|rt| rt.create_wallet(&req)).expect("create");
        with_runtime(|rt| {
            assert_eq!(envelope_version(rt), 3, "a new vault records NFC (v3)");
            rt.lock();
            Ok(())
        })
        .expect("lock");
        with_runtime(|rt| rt.unlock(decomposed.as_bytes())).expect("decomposed unlocks");
        with_runtime(|rt| rt.unlock(composed.as_bytes())).expect("composed unlocks");
        // Change password typed decomposed; the composed form opens it.
        let new_decomposed = "Ne\u{301}e-Vault-42#x";
        let new_composed = "N\u{e9}e-Vault-42#x";
        with_runtime(|rt| rt.change_password(decomposed.as_bytes(), new_decomposed.as_bytes()))
            .expect("change");
        with_runtime(|rt| rt.unlock(new_composed.as_bytes())).expect("composed new unlocks");
        shutdown();
        test_reset();
    }

    /// A v2 vault row written by the pre-V09 code (`store_vault_with_params`
    /// at base 77f791c2, light KDF m = 8 KiB / t = 1 / p = 1): mnemonic M12,
    /// empty passphrase, password `Cafe\u{301}-Old-Vault-7!` typed with a
    /// DECOMPOSED é. Test data only.
    const V2_NONCE_HEX: &str = "15b5b412c1a47d189e19fef4343d868fd7a2d2a0067f3238";
    const V2_BLOB_HEX: &str = "02080000000100000001000000e4b81ad9a97534f05d045ef84c03c3f574894d110678e786b3dfd1ca30a5be1c57bfa0394824dd7e9dba87a1a8573f0fda212566eab8d983573cce409426038f324dbcaa34eaefa54f2ecace91017a165155d64fefe0f451b7c0b65e8383bc269adab1f702747fd7a752eb351c3cbce02a1be88d083559f0b8a733e20626702dac7483a5eb735146b04c5ff5c5de97204c66afc5c4b385aa7c7c";

    #[test]
    fn v09_old_raw_bytes_vault_still_unlocks() {
        let _g = guard();
        let dir = new_dir("v09-oldvault");
        start(cfg(dir, Chain::Mainnet)).expect("start");
        let req = RestoreWallet {
            name: "old".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::Mnemonic {
                words: M12.to_string(),
                passphrase: None,
            },
            birthday: None,
        };
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore");
        // Put the old code's vault row in place of the new one.
        with_runtime(|rt| {
            rt.db
                .as_ref()
                .expect("db")
                .conn()
                .execute(
                    "UPDATE vault SET nonce = ?1, blob = ?2 WHERE id = 1",
                    rusqlite::params![hex_bytes(V2_NONCE_HEX), hex_bytes(V2_BLOB_HEX)],
                )
                .expect("swap the vault row");
            rt.lock();
            Ok(())
        })
        .expect("swap");
        let old_typed = "Cafe\u{301}-Old-Vault-7!";
        with_runtime(|rt| rt.unlock(old_typed.as_bytes()))
            .expect("the old vault unlocks with the bytes as typed");
        with_runtime(|rt| {
            assert_eq!(
                rt.keychain.as_ref().expect("keychain").xprv().to_string(),
                M12_XPRV
            );
            Ok(())
        })
        .expect("check");
        // The old vault keeps its bytes: the other form was never its password.
        assert!(matches!(
            with_runtime(|rt| rt.unlock("Caf\u{e9}-Old-Vault-7!".as_bytes())),
            Err(CoreError::WrongPassword)
        ));
        // A password change moves it to the NFC encoding (v3).
        with_runtime(|rt| rt.change_password(old_typed.as_bytes(), TEST_PW_2.as_bytes()))
            .expect("change from the old vault");
        with_runtime(|rt| {
            assert_eq!(envelope_version(rt), 3, "changed vault is v3");
            Ok(())
        })
        .expect("check");
        with_runtime(|rt| rt.unlock(TEST_PW_2.as_bytes())).expect("new password unlocks");
        shutdown();
        test_reset();
    }

    // P6-X17 (P6-X05 review note 1): `materialize` builds the locked
    // wallet's address cache from the xpub row `check_xpub_binding` verified,
    // with no second read.

    thread_local! {
        /// The xpub the seam below writes into the row, once.
        static AFTER_XPUB_CHECK: std::cell::RefCell<Option<String>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Test-only seam (this module's builds only): `materialize` calls it
    /// between the binding check and the cache build. When a test has set
    /// an xpub, the row is rewritten to it there, once.
    pub(super) fn after_xpub_check(db: &WalletDb) {
        if let Some(xpub) = AFTER_XPUB_CHECK.with(|h| h.borrow_mut().take()) {
            store_xpub_rows(db, &xpub).expect("rewrite the xpub row");
        }
    }

    /// A row rewritten after the unlock checked it never reaches the locked
    /// cache: the cache is the verified row's. (Red before P6-X17:
    /// `materialize` read the row a second time and cached the rewrite.)
    #[test]
    fn the_locked_cache_comes_from_the_row_the_unlock_verified() {
        let _g = guard();
        let dir = new_dir("x17-one-read");
        start(cfg(dir, Chain::Regtest)).expect("start");
        with_runtime(|rt| rt.create_wallet(&create_req("own"))).expect("create");
        with_runtime(|rt| {
            let own = rt
                .keychain
                .as_ref()
                .expect("unlocked")
                .address(DEFAULT_ACCOUNT, false, 0, &rt.params)
                .map_err(map_key)?;
            let m = Mnemonic::from_words(M12).map_err(map_key)?;
            let foreign = Keychain::from_mnemonic(&m, "", &rt.params)
                .map_err(map_key)?
                .xpub_for_account(DEFAULT_ACCOUNT)
                .map_err(map_key)?
                .to_string();
            rt.lock();
            AFTER_XPUB_CHECK.with(|h| *h.borrow_mut() = Some(foreign));
            rt.unlock(TEST_PW.as_bytes())?;
            assert!(
                AFTER_XPUB_CHECK.with(|h| h.borrow().is_none()),
                "the seam ran"
            );
            let cached = rt
                .watch_only
                .as_ref()
                .expect("the locked cache")
                .address(false, 0, &rt.params)
                .map_err(map_key)?;
            assert_eq!(cached, own, "the cache is the verified row's");
            Ok(())
        })
        .expect("check");
        shutdown();
        test_reset();
    }

    /// P6-X157: an older (v11) wallet file opens as v12. Its imported rows
    /// have no pubkey until the next unlock re-writes them; from then on the
    /// LOCKED watch set carries each imported key's pubkey too (read from the
    /// row, the vault closed). The watch cache's key moves with the column.
    #[test]
    fn x157_v11_file_gets_imported_pubkeys_on_unlock_for_the_locked_watch() {
        let _g = guard();
        let dir = new_dir("x157-v12");
        start(cfg(dir.clone(), Chain::Regtest)).expect("start");
        let req = RestoreWallet {
            name: "wif".to_string(),
            password: pw(TEST_PW),
            source: RestoreSource::Wif(wif_encode(&[1u8; 32], true, &Params::REGTEST)),
            birthday: None,
        };
        with_runtime(|rt| rt.restore_wallet(&req)).expect("restore wif");
        let want: Vec<Vec<u8>> = with_runtime(|rt| {
            Ok(rt
                .imported
                .as_ref()
                .expect("unlocked after the restore")
                .keys()
                .map(|k| k.public_key_bytes())
                .collect())
        })
        .expect("keys");
        assert_eq!(want.len(), 1);
        assert_eq!(want[0].len(), 33, "a compressed WIF");
        let h = Hash160::from_stored(hash160(&want[0]));

        let row_pubkeys = |rt: &CoreRuntime| -> Vec<Option<Vec<u8>>> {
            let conn = rt.db.as_ref().expect("db").conn();
            let mut stmt = conn
                .prepare("SELECT pubkey FROM addresses WHERE account = ?1")
                .expect("prepare");
            stmt.query_map([IMPORTED_ACCOUNT as i64], |r| r.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rows")
        };

        // A v12 restore writes the pubkey with the row; then lock and turn
        // the file into a true v11 one (no column, no v12 record).
        with_runtime(|rt| {
            assert_eq!(row_pubkeys(rt), vec![Some(want[0].clone())], "restore");
            rt.lock();
            rt.db
                .as_ref()
                .expect("db")
                .conn()
                .execute_batch(
                    "ALTER TABLE addresses DROP COLUMN pubkey;
                     DELETE FROM schema_version WHERE version = 12;",
                )
                .expect("make v11");
            assert_eq!(
                rl_store::migrations::current_version(rt.db.as_ref().expect("db").conn())
                    .expect("version"),
                11
            );
            Ok(())
        })
        .expect("v11");
        shutdown();

        // Reopened: v12, the column is there and NULL, the locked watch set
        // has the imported hash160 and no pubkey.
        start(cfg(dir.clone(), Chain::Regtest)).expect("restart");
        with_runtime(|rt| {
            assert_eq!(
                rl_store::migrations::current_version(rt.db.as_ref().expect("db").conn())
                    .expect("version"),
                12
            );
            assert!(rt.imported.is_none(), "locked");
            assert_eq!(row_pubkeys(rt), vec![None], "a v11 row before the unlock");
            let ws = crate::spv::watch_set(rt).expect("watch");
            assert!(ws.hash160s.contains(&h), "the imported hash160 is watched");
            assert!(ws.pubkeys.is_empty(), "a NULL row gives no pubkey");

            // The cache follows the column: a pubkey appearing in a row (and
            // nothing else changing) rebuilds the set.
            let before = crate::spv::cached_watch_set(rt).expect("cached");
            assert!(before.pubkeys.is_empty());
            rt.db
                .as_ref()
                .expect("db")
                .conn()
                .execute(
                    "UPDATE addresses SET pubkey = ?1 WHERE account = ?2",
                    rusqlite::params![want[0], IMPORTED_ACCOUNT as i64],
                )
                .expect("set");
            let after = crate::spv::cached_watch_set(rt).expect("cached");
            assert_eq!(after.pubkeys, want, "the cache key moved with the pubkey");
            rt.db
                .as_ref()
                .expect("db")
                .conn()
                .execute(
                    "UPDATE addresses SET pubkey = NULL WHERE account = ?1",
                    [IMPORTED_ACCOUNT as i64],
                )
                .expect("clear");
            Ok(())
        })
        .expect("v12 locked");

        // The unlock fills the rows; locked again, the set carries the
        // pubkey from the row alone.
        with_runtime(|rt| rt.unlock(TEST_PW.as_bytes())).expect("unlock");
        with_runtime(|rt| {
            assert_eq!(row_pubkeys(rt), vec![Some(want[0].clone())], "unlock");
            rt.lock();
            assert!(rt.imported.is_none(), "locked");
            let ws = crate::spv::watch_set(rt).expect("watch");
            assert!(ws.hash160s.contains(&h));
            assert_eq!(ws.pubkeys, want, "the locked set carries the row's pubkey");
            Ok(())
        })
        .expect("after unlock");
        shutdown();
        test_reset();
    }
}
