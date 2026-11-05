//! The process-wide runtime slot behind the frozen `Core` API (P2-B4-1).
//!
//! `crate::api::Core` is an opaque unit struct — its fields are frozen — so
//! the live [`wallet_runtime::CoreRuntime`] lives in a process-wide slot
//! here. `Core::start` fills it, `Core::shutdown` clears it, and every
//! other filled body routes through [`with_runtime`].
//!
//! PLAN §4.7: "CLI/GUI hold at most one instance" — enforced: a second
//! `start` while one is up is a typed error, not a second runtime.

use std::sync::{Arc, Mutex, MutexGuard};

use rl_primitives::network::Params;
use rl_store::{StoreError, WalletDb};

use crate::api::{CoreConfig, CoreError, Event, SyncPhase, SyncProgress};
use crate::events::EventBus;
use crate::wallet_runtime::CoreRuntime;

/// The one process-wide slot; poisoned locks are recovered (a dropped
/// guard holding no secret is harmless to re-take).
static SLOT: Mutex<Option<CoreRuntime>> = Mutex::new(None);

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
