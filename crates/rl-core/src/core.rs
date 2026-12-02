//! The process-wide runtime slot behind the frozen `Core` API (P2-B4-1).
//!
//! `crate::api::Core` is an opaque unit struct — its fields are frozen — so
//! the live [`wallet_runtime::CoreRuntime`] lives in a process-wide slot
//! here. `Core::start` fills it, `Core::shutdown` clears it, and every
//! other filled body routes through [`with_runtime`].
//!
//! PLAN §4.7: "CLI/GUI hold at most one instance" — enforced: a second
//! `start` while one is up is a typed error, not a second runtime. Across
//! processes (P6-V04, finding 012) `start` also takes the data folder's OS
//! lock (`<data>/<network>/.lock`): a second process gets
//! `CoreError::AlreadyRunning`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rl_primitives::network::Params;
use rl_store::{StoreError, WalletDb};

use crate::api::{CoreConfig, CoreError, Event, SyncPhase, SyncProgress};
use crate::events::EventBus;
use crate::wallet_runtime::CoreRuntime;

/// The broadcast channel capacity behind `Core::subscribe` (P6-A2g, Fable
/// 022 item 2): one scan batch covers at most `rl_spv::live::SCAN_BATCH_BLOCKS`
/// fully-scanned blocks and emits one `TxChanged` per wallet tx it books
/// (never collapsed, PLAN §4.5) plus the batch's single `BalanceChanged`.
/// Twice the batch's block count bounds its event set for up to two wallet
/// txs per block, so a whole batch reaches a briefly-behind subscriber
/// without a `Lagged` (which would make the pump ask for a snapshot and
/// recompute the balances the batch already emitted). tokio allocates
/// channel slots on demand, so the bound costs nothing while quiet.
const EVENT_CHANNEL_CAPACITY: usize = (rl_spv::live::SCAN_BATCH_BLOCKS as usize) * 2;

/// The one process-wide slot; poisoned locks are recovered (a dropped
/// guard holding no secret is harmless to re-take).
static SLOT: Mutex<Option<CoreRuntime>> = Mutex::new(None);

/// P6-V04 (finding 012): the running Core's data-folder lock, beside the
/// slot (the runtime's fields are another card's). Filled by [`start`] and
/// emptied by [`shutdown`], both under the slot's mutex.
static DIR_LOCK: Mutex<Option<crate::data_dir::DataDirLock>> = Mutex::new(None);

fn dir_lock() -> MutexGuard<'static, Option<crate::data_dir::DataDirLock>> {
    DIR_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// P5-A0-F2: how many Cores have entered the slot — the generation of
/// the runtime currently in it (`0` before the first [`start`]). A
/// driver thread records its own generation at thread start and
/// re-checks before writing long-lived results back: a restart swaps
/// the runtime under it, and a startup thread detached past
/// [`crate::driver::LiveDriver::stop`]'s join deadline must not write
/// the PREVIOUS Core's runtime into the next Core's slot.
static STARTED: AtomicU64 = AtomicU64::new(0);

/// The current Core generation (see [`STARTED`]).
pub(crate) fn generation() -> u64 {
    STARTED.load(Ordering::SeqCst)
}

fn slot() -> MutexGuard<'static, Option<CoreRuntime>> {
    SLOT.lock().unwrap_or_else(|p| p.into_inner())
}

// P6-G09 (finding 058): whether THIS thread is already inside
// `with_runtime`. The slot mutex is non-reentrant, so a second
// `with_runtime` on the same thread — a `WalletWatch` like
// `spv::RuntimeWatch` re-entering from inside a closure — would block on
// the lock this thread itself holds: a silent freeze. Debug builds make
// that mistake panic at the re-entry point instead, with a message that
// names it. (A plain comment: rustdoc does not document macro invocations.)
#[cfg(debug_assertions)]
thread_local! {
    static SLOT_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` against the live runtime; `NotStarted` when there is none.
pub(crate) fn with_runtime<R>(
    f: impl FnOnce(&mut CoreRuntime) -> Result<R, CoreError>,
) -> Result<R, CoreError> {
    #[cfg(debug_assertions)]
    {
        assert!(
            !SLOT_HELD.with(|h| h.get()),
            "with_runtime re-entered on one thread"
        );
        SLOT_HELD.with(|h| h.set(true));
    }
    // Clears the re-entrancy flag on every exit path, panic included
    // (the body is empty in release builds, where the flag does not exist).
    struct ReentryClear;
    impl Drop for ReentryClear {
        fn drop(&mut self) {
            #[cfg(debug_assertions)]
            SLOT_HELD.with(|h| h.set(false));
        }
    }
    let _reentry_clear = ReentryClear;
    let mut slot = slot();
    let rt = slot.as_mut().ok_or(CoreError::NotStarted)?;
    f(rt)
}

/// The outcome of [`store_spv`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SpvStoreOutcome {
    /// Stored: the caller's generation matched the slot's.
    Stored,
    /// Refused: the caller is a stale driver thread — nothing was written.
    Stale,
}

/// P5-X1 (P5-A0-F2-R note b): the post-sequence stale check and the slot
/// write under ONE lock acquisition. A restart bumps the generation and
/// swaps the runtime under this same lock, so it is atomic with respect
/// to this check: a stale driver thread can never write the PREVIOUS
/// Core's runtime into the next Core's slot (a check and a write in
/// separate acquisitions left a window for exactly that clobber).
/// On `Stale` the runtime is simply dropped here — `SpvRuntime` has no
/// `Drop` impl; its side is an `Arc` shared with `rt.spv_side`, so dropping
/// one reference stops nothing (the side lives on while the driver holds
/// it). On `Stored` the runtime was checked out by this thread, so the
/// `spv_out` marker is cleared for the next take (Fable 013).
pub(crate) fn store_spv(spv: crate::spv::SpvRuntime) -> Result<SpvStoreOutcome, CoreError> {
    let mut slot = slot();
    if crate::spv::stale_driver_thread() {
        return Ok(SpvStoreOutcome::Stale);
    }
    let rt = slot.as_mut().ok_or(CoreError::NotStarted)?;
    rt.spv = Some(spv);
    rt.spv_out = false;
    Ok(SpvStoreOutcome::Stored)
}

/// Wire the broadcaster `Core::confirm` hands the signed tx to (PLAN §5.9;
/// api.rs row 567). The frozen `CoreConfig` carries no p2p peer list, so the
/// caller supplies the implementation — e.g. [`crate::broadcast::P2pBroadcaster`]
/// (or a test fake) — after `start`. A later `start` replaces the runtime
/// and its broadcaster.
pub fn set_broadcaster(
    b: std::sync::Arc<dyn crate::broadcast::Broadcaster>,
) -> Result<(), CoreError> {
    let mut slot = slot();
    let rt = slot.as_mut().ok_or(CoreError::NotStarted)?;
    rt.broadcaster = Some(b);
    Ok(())
}

/// P6-F006 item 1: on Unix, set the app data dir, the per-chain dir and the
/// `wallets/` dir to owner-only `0700` (best-effort — a permission failure is
/// ignored so startup never fails on a mode call). Windows needs no change
/// (`%APPDATA%` is per-user already).
#[cfg(unix)]
fn tighten_data_dirs(
    data_dir: &std::path::Path,
    chain_dir: &std::path::Path,
    wallets_dir: &std::path::Path,
) {
    use std::os::unix::fs::PermissionsExt;
    for dir in [data_dir, chain_dir, wallets_dir] {
        if dir.is_dir() {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
}

/// Start the runtime (api.rs row 482): derive the chain params and data
/// dir (PLAN §4.6), open exactly the one existing wallet database (B1,
/// WAL-migrated on open), and publish the first sync state. A fresh data
/// dir starts with no wallet (create/restore later); two or more wallet
/// files are a v0 configuration error.
pub(crate) fn start(cfg: CoreConfig) -> Result<(), CoreError> {
    let mut slot = slot();
    if slot.is_some() {
        return Err(CoreError::Other("core is already started".into()));
    }

    let params = Params::for_chain(cfg.network);
    let chain_dir = cfg.data_dir.join(cfg.network.name());
    let wallets_dir = chain_dir.join("wallets");
    std::fs::create_dir_all(&wallets_dir)
        .map_err(|e| CoreError::Io(format!("failed to create {}: {e}", wallets_dir.display())))?;
    // P6-F006 item 1: the data dir, per-chain dir and wallets/ must be
    // owner-only 0700. A plain `create_dir_all` leaves them 0755 minus umask
    // (world-readable), so on a host with world-readable home dirs every
    // local user can read the wallet sqlite (xpub, history, vault blob).
    // Best-effort: a permission failure does not fail startup.
    #[cfg(unix)]
    tighten_data_dirs(&cfg.data_dir, &chain_dir, &wallets_dir);

    // P6-V04 (finding 012): one process per data folder. Take the folder's
    // OS lock before any wallet or chain file is opened; another process
    // holding it is `AlreadyRunning`. Held for this Core's life (dropped by
    // `shutdown`, or on any error return below; the OS drops it if the
    // process dies).
    let lock = crate::data_dir::DataDirLock::acquire(&cfg.data_dir, cfg.network)?;

    // At most one wallet per data dir in v0 (PLAN §6.1).
    let mut found: Vec<std::path::PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&wallets_dir)
        .map_err(|e| CoreError::Io(format!("failed to read {}: {e}", wallets_dir.display())))?
    {
        let entry =
            entry.map_err(|e| CoreError::Io(format!("failed to read directory entry: {e}")))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sqlite")
            && !name.ends_with(".sqlite-wal")
            && !name.ends_with(".sqlite-shm")
        {
            found.push(entry.path());
        }
    }
    found.sort();

    let (db, wallet_name) = match found.len() {
        0 => (None, None),
        1 => {
            let path = &found[0];
            let db = WalletDb::open(path).map_err(map_store)?;
            let name = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            (Some(db), Some(name))
        }
        n => {
            return Err(CoreError::Other(format!(
                "{n} wallet databases under {} (v0 runs one wallet per data dir)",
                wallets_dir.display()
            )));
        }
    };

    let events = Arc::new(EventBus::new(EVENT_CHANNEL_CAPACITY));

    // First sync state (PLAN §5.2): idle until peers land (the P3 cards).
    // Published through the bus before it moves into the runtime, so the
    // cached snapshot (`Core::snapshot`) is current from `start` onward.
    events.emit(Event::Sync(SyncProgress {
        phase: SyncPhase::Idle,
        height: 0,
        target_height: 0,
        peers: 0,
        eta_secs: None,
        last_error: None,
        next_retry_secs: None,
        uncovered_below: None,
    }));

    // Read-only processes never wire the live side, so no `Event::Tip`
    // reaches their bus: seed the cached tip from the wallet's persisted
    // chain tip (the `ledger.tip_height` settings key owned by
    // rl-wallet::ledger), so countdown displays agree with the ledger's
    // maturity rule, which spends against the same height.
    if let Some(h) = db.as_ref().and_then(|db| {
        db.settings_get("ledger.tip_height")
            .ok()
            .flatten()
            .and_then(|raw| raw.parse::<u32>().ok())
    }) {
        events.seed_tip(h);
    }

    let rt = CoreRuntime::new(cfg, params, chain_dir, wallets_dir, db, wallet_name, events)?;

    // P5-A0-F2: this runtime's generation — driver threads compare it
    // against the one they recorded at thread start (a mismatch means a
    // restart happened while they were running).
    STARTED.fetch_add(1, Ordering::SeqCst);
    slot.replace(rt);
    *dir_lock() = Some(lock);
    Ok(())
}

/// Clean shutdown (api.rs row 487): drop the runtime. `CoreRuntime`'s field
/// order drops the unlocked material (zeroized) before the DB handle, whose
/// drop flushes the WAL. The data-folder lock goes last (P6-V04), after
/// every file of the runtime is closed.
pub(crate) fn shutdown() {
    let mut slot = slot();
    *slot = None;
    *dir_lock() = None;
}

// ---------------------------------------------------------------------------
// error mapping (typed end-to-end: AGENTS rule 5)

/// `rl-store` → `CoreError`. Wrong-password is the one variant with a
/// dedicated frozen error; everything else is user-safe text (B1's error
/// types carry no secret material).
pub(crate) fn map_store(e: StoreError) -> CoreError {
    match e {
        StoreError::Vault(rl_store::VaultError::Authentication) => CoreError::WrongPassword,
        StoreError::Io(e) => CoreError::Io(e.to_string()),
        other => CoreError::Other(other.to_string()),
    }
}

/// `rl-wallet` keys → `CoreError` (B2's errors carry no key material).
///
/// P6-X62: an index past the derivation cap only ever comes from a changed
/// wallet file (a stored counter or row), so it reads as one.
pub(crate) fn map_key(e: rl_wallet::keys::KeyError) -> CoreError {
    match e {
        rl_wallet::keys::KeyError::IndexLimit => CoreError::WalletFileChanged,
        other => CoreError::Other(other.to_string()),
    }
}

/// `rl-wallet` import → `CoreError` (B3's errors carry line numbers, no
/// key material).
pub(crate) fn map_import(e: rl_wallet::import::ImportError) -> CoreError {
    CoreError::Other(e.to_string())
}

#[cfg(test)]
#[test]
fn import_error_beginnings_are_pinned() {
    // P6-X127: the GUI maps each `ImportError` beginning to a fixed sentence
    // (never the raw text, which could hold the pasted input). Pin every
    // variant's beginning here so a changed `Display` in rl-wallet breaks
    // this test. P7-W2: every variant — the dump-file ten plus the
    // wallet.dat fourteen — is listed, one to one.
    use rl_wallet::import::ImportError;
    let cases: [(ImportError, &str); 25] = [
        (ImportError::InvalidUtf8 { offset: 10 }, "dump file is not"),
        (
            ImportError::MalformedLine {
                line: 4,
                detail: "unexpected line".into(),
            },
            "malformed dump line ",
        ),
        (
            ImportError::Timestamp {
                line: 2,
                ts: "2026-13-99".into(),
                detail: "bad month".into(),
            },
            "bad timestamp ",
        ),
        (
            ImportError::Wif {
                line: 0,
                detail: "bad base58".into(),
            },
            "WIF at line ",
        ),
        (
            ImportError::XKey {
                line: 3,
                detail: "invalid base58".into(),
            },
            "extended key at line ",
        ),
        (
            ImportError::Mnemonic {
                line: 1,
                detail: "bad word count".into(),
            },
            "mnemonic at line ",
        ),
        (
            ImportError::Seed {
                line: 1,
                detail: "seed is 64 bits".into(),
            },
            "HD seed at line ",
        ),
        (
            ImportError::Counter {
                line: 2,
                detail: "not an integer".into(),
            },
            "chain counter at line ",
        ),
        (
            ImportError::AddressMismatch { line: 5 },
            "address mismatch at line ",
        ),
        (
            ImportError::ScriptAddressMismatch { line: 6 },
            "script address mismatch at line ",
        ),
        (
            ImportError::BdbFile {
                detail: "truncated file, or a page or item runs past the end".into(),
            },
            "wallet.dat file: ",
        ),
        (
            ImportError::MalformedRecord { rtype: "key" },
            "wallet.dat record of type",
        ),
        (ImportError::WrongPassword, "wallet.dat: wrong password"),
        (
            ImportError::DuplicateMkey { id: 7 },
            "wallet.dat carries two master-key records",
        ),
        (
            ImportError::UnsupportedMethod { method: 1 },
            "wallet.dat master-key record uses unsupported derivation method",
        ),
        (
            ImportError::BadKdfIterations { iterations: 0 },
            "wallet.dat master-key record has an unusable iteration count",
        ),
        (ImportError::Cancelled, "wallet.dat import cancelled"),
        (
            ImportError::MixedKeyCkey,
            "wallet.dat carries both plain key and ckey records",
        ),
        (
            ImportError::Wkey,
            "wallet.dat carries an unsupported wkey record",
        ),
        (
            ImportError::TooNew {
                minversion: 130_000,
                latest: 120_200,
            },
            "wallet.dat requires features newer than this build",
        ),
        (
            ImportError::KeyCorrupt,
            "wallet.dat key record carries a corrupt private key",
        ),
        (
            ImportError::KeyPubkeyMismatch,
            "wallet.dat key record: derived public key does not match",
        ),
        (
            ImportError::KeyHashMismatch,
            "wallet.dat key record: stored hash does not match",
        ),
        (
            ImportError::HdCorrupt,
            "wallet.dat hdchain record is damaged",
        ),
        (
            ImportError::NoPrivateKeys,
            "wallet.dat holds no private keys",
        ),
    ];
    for (e, beginning) in cases {
        let CoreError::Other(text) = map_import(e) else {
            panic!("map_import keeps the text as Other");
        };
        assert!(
            text.starts_with(beginning),
            "{text} does not begin with {beginning:?}"
        );
    }
}

#[cfg(test)]
pub(crate) fn test_reset() {
    let mut slot = slot();
    *slot = None;
    *dir_lock() = None;
}

/// P6-G07 (findings 054, 070 item 7): the ONE lock for the process-wide
/// runtime slot. Every lib test that starts a Core, uses `with_runtime`, or
/// reads one of the process-wide statics takes it as its first line, so
/// parallel tests no longer restart the runtime under each other. It then
/// clears what an earlier (perhaps panicked) test left behind: the runtime,
/// and the statics below. Poison-tolerant: a test that panics while holding
/// it does not fail the tests after it.
#[cfg(test)]
pub(crate) fn test_guard() -> std::sync::MutexGuard<'static, ()> {
    static TEST_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let g = TEST_GUARD.lock().unwrap_or_else(|p| p.into_inner());
    shutdown();
    test_reset();
    crate::queries::test_reset();
    crate::spv::test_reset();
    crate::send::test_reset();
    crate::lock_state::test_clock::reset();
    crate::second_factor::test_seam::set_clock_reference(None);
    g
}

#[cfg(all(test, unix))]
mod p6_f006_dir_mode_tests {
    use super::tighten_data_dirs;
    use std::os::unix::fs::PermissionsExt;

    /// P6-F006 item 1 (P6-F006-R note 2): the data dir, the chain dir and
    /// `wallets/` end owner-only 0700, even when they were created
    /// world-readable (a plain `create_dir_all` under umask 022 gives 0755).
    #[test]
    fn data_dirs_end_owner_only() {
        let base = std::env::temp_dir().join(format!("rl-core-f006-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let chain = base.join("regtest");
        let wallets = chain.join("wallets");
        std::fs::create_dir_all(&wallets).expect("create the dirs");
        for d in [&base, &chain, &wallets] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o755)).expect("chmod 755");
        }
        tighten_data_dirs(&base, &chain, &wallets);
        for d in [&base, &chain, &wallets] {
            let mode = std::fs::metadata(d).expect("stat").permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{} is {mode:o}, want 700", d.display());
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod gen_guard_tests {
    //! P5-A0-F2: the driver-thread generation guard, proven without any
    //! network: a thread that recorded the OLDER Core's generation at
    //! spawn becomes stale after a restart, and the SPV entry points
    //! refuse it; non-driver threads are never stale.

    use super::*;
    use rl_primitives::network::Chain;

    /// One runtime per process: the crate-wide guard (P6-G07) serializes
    /// these tests with every other test of the slot, and clears any runtime
    /// a previously panicked test left behind.
    fn guard() -> std::sync::MutexGuard<'static, ()> {
        crate::core::test_guard()
    }

    fn fresh_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "rl-genguard-{}-{}",
            std::process::id(),
            generation()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A standalone (side-only) runtime — enough to stand in for the
    /// sequence's result in the post-sequence store test.
    fn standalone_spv() -> crate::spv::SpvRuntime {
        let (sender, _rx) = tokio::sync::broadcast::channel(64);
        crate::spv::SpvRuntime::new(
            Chain::Regtest,
            Arc::new(crate::spv::tests::NullSide),
            None,
            sender,
            Box::new(|| 1_000_000),
            None,
        )
    }

    #[test]
    fn restart_generation_makes_old_driver_threads_stale() {
        // A non-driver thread is never stale.
        assert!(!crate::spv::stale_driver_thread());

        let _guard = guard();
        let dir = fresh_dir();
        let cfg = CoreConfig {
            data_dir: dir.clone(),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        };
        start(cfg).unwrap();
        let g1 = generation();

        // A driver thread records its generation at spawn and then
        // "works" (waits) — the shape of a startup thread inside a long
        // scan when a restart lands.
        let (report_tx, report_rx) = std::sync::mpsc::channel();
        let (wake_tx, wake_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            crate::spv::set_thread_generation();
            assert!(
                !crate::spv::stale_driver_thread(),
                "a freshly spawned driver thread must not be stale"
            );
            report_tx.send("ready".to_string()).unwrap();
            wake_rx.recv().unwrap();
            let stale = crate::spv::stale_driver_thread();
            // The startup entry point must REFUSE the stale thread
            // (no write into the next Core's runtime).
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let r = crate::spv::spv_startup_with_stop(&stop);
            report_tx
                .send(format!("stale={stale},startup={r:?}"))
                .unwrap();
        });
        assert_eq!(report_rx.recv().unwrap(), "ready");

        // The restart lands while the thread is in its scan.
        shutdown();
        let cfg2 = CoreConfig {
            data_dir: dir.clone(),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        };
        start(cfg2).unwrap();
        let g2 = generation();
        assert!(g2 > g1, "restart must bump the generation ({g1} -> {g2})");

        // The old thread wakes up: stale, and its startup refused.
        wake_tx.send(()).unwrap();
        let done = report_rx.recv().unwrap();
        assert_eq!(done, "stale=true,startup=Cancelled");
        worker.join().unwrap();

        // Non-driver threads stay non-stale; clean up.
        assert!(!crate::spv::stale_driver_thread());
        shutdown();
        test_reset();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_sequence_store_refuses_a_stale_thread() {
        // P5-X1 (P5-A0-F2-R note b): the thread was FRESH at its entry
        // check; the restart lands mid-"scan"; the post-sequence store —
        // stale check and slot write under ONE lock — must refuse to
        // write the old runtime into the next Core's slot (a split
        // check/write would clobber it), while a fresh thread still stores.
        let _guard = guard();
        let dir = fresh_dir();
        let cfg = CoreConfig {
            data_dir: dir.clone(),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        };
        start(cfg).unwrap();
        let g1 = generation();

        let (report_tx, report_rx) = std::sync::mpsc::channel();
        let (wake_tx, wake_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            crate::spv::set_thread_generation();
            assert!(
                !crate::spv::stale_driver_thread(),
                "fresh at the entry check"
            );
            report_tx.send("ready".to_string()).unwrap();
            wake_rx.recv().unwrap();
            // The restart landed while the thread was in its scan.
            assert!(crate::spv::stale_driver_thread());
            let r = crate::core::store_spv(standalone_spv());
            report_tx.send(format!("{r:?}")).unwrap();
        });
        assert_eq!(report_rx.recv().unwrap(), "ready");

        // The restart lands while the thread is away.
        shutdown();
        let cfg2 = CoreConfig {
            data_dir: dir.clone(),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        };
        start(cfg2).unwrap();
        let g2 = generation();
        assert!(g2 > g1, "restart must bump the generation ({g1} -> {g2})");

        // The old thread wakes: its post-sequence store is refused, and
        // the new Core's slot must be untouched — the clobber the split
        // check/write allowed.
        wake_tx.send(()).unwrap();
        assert_eq!(report_rx.recv().unwrap(), "Ok(Stale)");
        worker.join().unwrap();
        let clobbered = with_runtime(|rt| Ok(rt.spv.is_some())).unwrap();
        assert!(
            !clobbered,
            "the stale thread's runtime must not land in the next Core's slot"
        );

        // A fresh (non-driver) thread still stores: the refusal is
        // generation-specific, the slot itself is fine.
        let r = crate::core::store_spv(standalone_spv());
        assert_eq!(r, Ok(crate::core::SpvStoreOutcome::Stored));
        assert!(with_runtime(|rt| Ok(rt.spv.is_some())).unwrap());

        shutdown();
        test_reset();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_peers_skips_a_stale_thread() {
        // P6-W7 (P5-FX-RB-R N2): `spv_publish_peers` takes the
        // stale-driver guard like `spv_pump` and `spv_rebroadcast_if_due`
        // — a pre-restart driver thread must not publish peer facts into
        // the NEXT core: no runtime may be built for that core by the
        // stale call, and no `PeersChanged` (or `LowPeers` dip) may land
        // on the new core's bus. Best-effort at the call site, so a skip
        // is a quiet `Ok(())` the next FRESH round retries.
        let _guard = guard();
        let dir = fresh_dir();
        let builds_before = crate::spv::spv_build_count();
        let cfg = CoreConfig {
            data_dir: dir.clone(),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        };
        start(cfg).unwrap();
        let g1 = generation();

        let (report_tx, report_rx) = std::sync::mpsc::channel();
        let (wake_tx, wake_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            crate::spv::set_thread_generation();
            assert!(!crate::spv::stale_driver_thread(), "fresh at spawn");
            report_tx.send("ready".to_string()).unwrap();
            wake_rx.recv().unwrap();
            assert!(
                crate::spv::stale_driver_thread(),
                "the restart landed while the thread was away"
            );
            let r = crate::spv::spv_publish_peers();
            report_tx.send(format!("{r:?}")).unwrap();
        });
        assert_eq!(report_rx.recv().unwrap(), "ready");

        // The restart lands while the thread is away.
        shutdown();
        let cfg2 = CoreConfig {
            data_dir: dir.clone(),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        };
        start(cfg2).unwrap();
        let g2 = generation();
        assert!(g2 > g1, "restart must bump the generation ({g1} -> {g2})");
        // Give the new core a side: without the guard the stale publish
        // would build a runtime from it and emit its peer facts onto the
        // new core's bus.
        crate::spv::set_spv_side(std::sync::Arc::new(crate::spv::tests::NullSide)).unwrap();
        let mut rx = with_runtime(|rt| Ok(rt.events.subscribe())).unwrap();

        // The old thread wakes and publishes.
        wake_tx.send(()).unwrap();
        assert_eq!(
            report_rx.recv().unwrap(),
            "Ok(())",
            "the stale publish skips quietly (best-effort)"
        );
        worker.join().unwrap();

        // The next core is untouched: no runtime built for it, and no
        // stale peer summary (or LowPeers warning) on its bus.
        assert!(
            !with_runtime(|rt| Ok(rt.spv.is_some())).unwrap(),
            "the stale thread must not build a runtime into the next Core's slot"
        );
        assert_eq!(
            crate::spv::spv_build_count(),
            builds_before,
            "the stale publish must not build a runtime at all"
        );
        let mut stale = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            stale.push(ev);
        }
        assert!(
            !stale.iter().any(|ev| matches!(ev, Event::PeersChanged(_))),
            "no stale peer summary may reach the next core's bus; got {stale:?}"
        );
        assert!(
            !stale.iter().any(|ev| matches!(ev, Event::Warning(_))),
            "no stale LowPeers warning may reach the next core's bus; got {stale:?}"
        );

        shutdown();
        test_reset();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod p6_a2g_tests {
    use super::*;
    use crate::api::Balances;
    use tokio::sync::broadcast::error::TryRecvError;

    /// P6-A2g (Fable 022 item 2): the channel must hold a whole scan
    /// batch's event set — `SCAN_BATCH_BLOCKS`+1 events (one per booked
    /// tx plus the batch's single `BalanceChanged`) — with a subscriber
    /// that never drains: no `Lagged` over the burst. Red if the
    /// capacity ever drops below that bound.
    #[test]
    fn channel_holds_a_full_scan_batch() {
        let bus = EventBus::new(EVENT_CHANNEL_CAPACITY);
        let mut rx = bus.subscribe();
        let burst = (rl_spv::live::SCAN_BATCH_BLOCKS as usize) + 1;
        for _ in 0..burst {
            bus.emit(Event::BalanceChanged(Balances::default()));
        }
        let mut lagged: u64 = 0;
        let mut received = 0usize;
        loop {
            match rx.try_recv() {
                Ok(_) => received += 1,
                Err(TryRecvError::Lagged(n)) => lagged += n,
                Err(_) => break,
            }
        }
        assert_eq!(
            lagged, 0,
            "a full scan-batch burst ({burst} events) must not lag a subscriber"
        );
        assert_eq!(received, burst, "the burst reaches the subscriber whole");
    }
}
