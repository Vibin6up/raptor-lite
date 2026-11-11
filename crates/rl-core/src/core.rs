//! The process-wide runtime slot behind the frozen `Core` API (P2-B4-1).
//!
//! `crate::api::Core` is an opaque unit struct — its fields are frozen — so
//! the live [`wallet_runtime::CoreRuntime`] lives in a process-wide slot
//! here. `Core::start` fills it, `Core::shutdown` clears it, and every
//! other filled body routes through [`with_runtime`].
//!
//! PLAN §4.7: "CLI/GUI hold at most one instance" — enforced: a second
//! `start` while one is up is a typed error, not a second runtime.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rl_primitives::network::Params;
use rl_store::{StoreError, WalletDb};

use crate::api::{CoreConfig, CoreError, Event, SyncPhase, SyncProgress};
use crate::events::EventBus;
use crate::wallet_runtime::CoreRuntime;

/// The one process-wide slot; poisoned locks are recovered (a dropped
/// guard holding no secret is harmless to re-take).
static SLOT: Mutex<Option<CoreRuntime>> = Mutex::new(None);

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

/// Run `f` against the live runtime; `NotStarted` when there is none.
pub(crate) fn with_runtime<R>(
    f: impl FnOnce(&mut CoreRuntime) -> Result<R, CoreError>,
) -> Result<R, CoreError> {
    let mut slot = slot();
    let rt = slot.as_mut().ok_or(CoreError::NotStarted)?;
    f(rt)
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

    let events = Arc::new(EventBus::new(64));

    // First sync state (PLAN §5.2): idle until peers land (the P3 cards).
    // Published through the bus before it moves into the runtime, so the
    // cached snapshot (`Core::snapshot`) is current from `start` onward.
    events.emit(Event::Sync(SyncProgress {
        phase: SyncPhase::Idle,
        height: 0,
        target_height: 0,
        peers: 0,
        eta_secs: None,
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
    Ok(())
}

/// Clean shutdown (api.rs row 487): drop the runtime. `CoreRuntime`'s field
/// order drops the unlocked material (zeroized) before the DB handle, whose
/// drop flushes the WAL.
pub(crate) fn shutdown() {
    let mut slot = slot();
    *slot = None;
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
pub(crate) fn map_key(e: rl_wallet::keys::KeyError) -> CoreError {
    CoreError::Other(e.to_string())
}

/// `rl-wallet` import → `CoreError` (B3's errors carry line numbers, no
/// key material).
pub(crate) fn map_import(e: rl_wallet::import::ImportError) -> CoreError {
    CoreError::Other(e.to_string())
}

#[cfg(test)]
pub(crate) fn test_reset() {
    let mut slot = slot();
    *slot = None;
}

#[cfg(test)]
mod gen_guard_tests {
    //! P5-A0-F2: the driver-thread generation guard, proven without any
    //! network: a thread that recorded the OLDER Core's generation at
    //! spawn becomes stale after a restart, and the SPV entry points
    //! refuse it; non-driver threads are never stale.

    use super::*;
    use rl_primitives::network::Chain;

    fn fresh_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "rl-genguard-{}-{}",
            std::process::id(),
            generation()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn restart_generation_makes_old_driver_threads_stale() {
        // A non-driver thread is never stale.
        assert!(!crate::spv::stale_driver_thread());

        test_reset();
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
}
