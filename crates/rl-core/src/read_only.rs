//! P6-V04-F1 (finding 012 item 4): read a wallet while another process
//! holds its data folder.
//!
//! `Core::start` takes the folder's one-copy lock (P6-V04), so a second
//! process — `rl-cli history` beside the GUI or beside `rl-cli sync
//! --follow` — cannot start a `Core` there. The CLI's read-only commands
//! (`balance`, `history`, `assets`, `future list`, `status`, `peers`) open a
//! [`ReadOnlyWallet`](crate::read_only::ReadOnlyWallet) instead: it never takes the lock, opens the wallet
//! database SQLite read-only with a 5 s busy timeout (finding 012 item 5),
//! creates no file or folder, wires no live side, and answers through the
//! same query code the `Core` uses — so the rows and balances are the
//! `Core`'s, read from what the running writer has committed.
//!
//! Additive, beside the frozen `Core` API (api.rs / driver.rs): nothing here
//! writes, so it needs no lock and no contract change.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rl_primitives::network::{Chain, Params};
use rl_store::WalletDb;

use crate::api::{
    AssetBalance, CoreConfig, CoreError, FutureLock, HistoryQuery, Snapshot, TxSummary,
};
use crate::events::EventBus;
use crate::wallet_runtime::CoreRuntime;

/// Nothing subscribes to a read-only wallet's bus: it only holds the
/// cached snapshot.
const EVENT_CAPACITY: usize = 4;

/// A wallet opened for reading only, beside whatever process holds the data
/// folder (see the module docs). Dropping it closes the read-only handle.
pub struct ReadOnlyWallet {
    rt: CoreRuntime,
}

impl std::fmt::Debug for ReadOnlyWallet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadOnlyWallet").finish_non_exhaustive()
    }
}

impl ReadOnlyWallet {
    /// Open the one wallet under `<data_dir>/<network>/wallets/` read-only.
    ///
    /// The same single-wallet rule as `Core::start`: no wallet (or no folder
    /// at all) opens an empty reader (empty history, zero balances); two or
    /// more wallet files are the v0 configuration error. A wallet whose
    /// schema needs a migration is refused (only a writer may migrate it).
    pub fn open(data_dir: &Path, network: Chain) -> Result<Self, CoreError> {
        let params = Params::for_chain(network);
        let chain_dir = data_dir.join(network.name());
        let wallets_dir = chain_dir.join("wallets");

        let mut found: Vec<PathBuf> = Vec::new();
        match std::fs::read_dir(&wallets_dir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(|e| {
                        CoreError::Io(format!("failed to read directory entry: {e}"))
                    })?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.ends_with(".sqlite") {
                        found.push(entry.path());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(CoreError::Io(format!(
                    "failed to read {}: {e}",
                    wallets_dir.display()
                )));
            }
        }
        found.sort();

        let (db, wallet_name) = match found.as_slice() {
            [] => (None, None),
            [path] => {
                let db = WalletDb::open_read_only(path).map_err(crate::core::map_store)?;
                let name = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (Some(db), Some(name))
            }
            many => {
                return Err(CoreError::Other(format!(
                    "{} wallet databases under {} (v0 runs one wallet per data dir)",
                    many.len(),
                    wallets_dir.display()
                )));
            }
        };

        // As in `Core::start` for a process without a live side: the cached
        // tip is the wallet's persisted chain tip (`ledger.tip_height`).
        let events = Arc::new(EventBus::new(EVENT_CAPACITY));
        if let Some(h) = db.as_ref().and_then(|db| {
            db.settings_get("ledger.tip_height")
                .ok()
                .flatten()
                .and_then(|raw| raw.parse::<u32>().ok())
        }) {
            events.seed_tip(h);
        }

        let cfg = CoreConfig {
            data_dir: data_dir.to_path_buf(),
            network,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: Vec::new(),
            paranoid: false,
        };
        let rt = CoreRuntime::new(cfg, params, chain_dir, wallets_dir, db, wallet_name, events)?;
        Ok(Self { rt })
    }

    /// The snapshot `Core::snapshot` would give a process without a live
    /// side: the persisted tip, idle sync, no peers, and the ledger's
    /// balances.
    pub fn snapshot(&self) -> Snapshot {
        let mut snap = self.rt.events.snapshot();
        if self.rt.db.is_some()
            && let Ok(ledger) = crate::queries::open_ledger(&self.rt)
            && let Ok(b) = ledger.balances()
        {
            snap.balances = crate::queries::map_balances(b);
        }
        snap
    }

    /// History rows, as `Core::history` (no wallet: empty). Corrupt ledger
    /// data is a typed error here, not a panic.
    pub fn history(&self, q: &HistoryQuery) -> Result<Vec<TxSummary>, CoreError> {
        empty_without_wallet(crate::queries::history(&self.rt, q))
    }

    /// Asset balances, as `Core::assets` (no wallet: empty).
    pub fn assets(&self) -> Result<Vec<AssetBalance>, CoreError> {
        empty_without_wallet(crate::queries::assets(&self.rt))
    }

    /// Future locks, as `Core::futures` (no wallet: empty).
    pub fn futures(&self) -> Result<Vec<FutureLock>, CoreError> {
        empty_without_wallet(crate::queries::futures(&self.rt))
    }
}

fn empty_without_wallet<T>(r: Result<Vec<T>, CoreError>) -> Result<Vec<T>, CoreError> {
    match r {
        Err(CoreError::NoWallet) => Ok(Vec::new()),
        other => other,
    }
}
