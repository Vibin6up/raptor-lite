//! SQLite-backed [`AddressStore`] over A2's `peers` table in `chain.sqlite`
//! (P2-A5-1).
//!
//! A1's `PeerManager` requires an address store; `rl-p2p` sits below
//! `rl-spv`, so the sqlite implementation lives here, on top of the schema
//! A2 created (`store/migrations.rs`):
//!
//! ```sql
//! peers(
//!   address    TEXT PRIMARY KEY,
//!   first_seen INTEGER NOT NULL,
//!   last_seen  INTEGER NOT NULL,
//!   last_error INTEGER,
//!   extra      TEXT
//! )
//! ```
//!
//! Mapping to [`PeerRecord`]:
//!
//! | column       | field                          |
//! | ------------ | ------------------------------ |
//! | `address`    | `endpoint_key(&endpoint)`      |
//! | `first_seen` | `first_seen`                   |
//! | `last_seen`  | `last_handshake`               |
//! | `last_error` | `banned_until` (NULL = unbanned) |
//! | `extra`      | `"{services}:{score_bits}:{escaped(ban_reason)}"` |
//!
//! `ban_reason` is escaped (`:` → `;`) so the field split is unambiguous.
//! Ban state therefore survives restarts: close and reopen `chain.sqlite`,
//! load, and `banned_until`/`ban_reason` are intact (P2-A5-1 acceptance (d)).
//!
//! `load` is a full snapshot read; `save` is a full snapshot replacement
//! (delete-all + insert), matching A1's contract that the manager persists
//! the whole book.

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, params};

use rl_p2p::peer::address::{AddressStoreError, endpoint_key};
pub use rl_p2p::peer::transport::Endpoint;

/// The rl-p2p address-book types, re-exported so the API boundary can reach
/// them: PLAN §4.3 (xtask deps-check) lets `rl-core` depend on `rl-spv` but
/// not on `rl-p2p`, and `rl-cli` on `rl-core` only — the CLI's broadcaster
/// fallback (P4-T2 decision 2) reads this store through that chain.
pub use rl_p2p::peer::address::{AddressStore, PeerRecord};

use crate::store::migrations;

/// `AddressStore` on the `peers` table (A2 schema) in `chain.sqlite`.
///
/// `Connection` is `Send` but not `Sync`; the trait bound is `Send + Sync`,
/// so the connection sits behind a [`Mutex`]. SQLite contention with the
/// store's own connection is avoided with a 5 s busy timeout.
pub struct SqliteAddressStore {
    inner: Mutex<Connection>,
}

impl SqliteAddressStore {
    /// Open (or create) the address book at `db_path`, applying migrations if
    /// needed (idempotent).
    pub fn open(db_path: &Path) -> Result<Self, AddressStoreError> {
        let conn = Connection::open(db_path)
            .map_err(|e| AddressStoreError::Persist(format!("open {}: {e}", db_path.display())))?;
        conn.pragma_update(None, "busy_timeout", 5000)
            .map_err(|e| AddressStoreError::Persist(format!("busy_timeout: {e}")))?;
        migrations::migrate(&conn)
            .map_err(|e| AddressStoreError::Persist(format!("migrate: {e}")))?;
        Ok(Self {
            inner: Mutex::new(conn),
        })
    }

    fn conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>, AddressStoreError> {
        self.inner
            .lock()
            .map_err(|e| AddressStoreError::Persist(format!("poisoned: {e}")))
    }
}

fn encode_extra(rec: &PeerRecord) -> String {
    let reason = rec.ban_reason.clone().unwrap_or_default().replace(':', ";");
    format!("{}:{}:{}", rec.services, rec.score.to_bits(), reason)
}

fn decode_extra(s: Option<&str>) -> (u64, f64, Option<String>) {
    let Some(s) = s else { return (1, 0.0, None) };
    let mut parts = s.splitn(3, ':');
    let services = parts.next().and_then(|v| v.parse().ok()).unwrap_or(1);
    let score = parts
        .next()
        .and_then(|v| v.parse().ok())
        .map(f64::from_bits)
        .unwrap_or(0.0);
    let reason = parts
        .next()
        .map(str::to_owned)
        .filter(|r| !r.is_empty())
        .map(|r| r.replace(";", ":"));
    (services, score, reason)
}

fn parse_endpoint(addr: &str) -> Option<Endpoint> {
    let (host, port) = addr.rsplit_once(':')?;
    let port = port.parse().ok()?;
    Some(Endpoint {
        host: host.to_owned(),
        port,
    })
}

impl AddressStore for SqliteAddressStore {
    fn load(&self) -> Vec<PeerRecord> {
        let conn = match self.conn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("peers: load failed: {e}");
                return Vec::new();
            }
        };
        let mut stmt = match conn.prepare(
            "SELECT address, first_seen, last_seen, last_error, extra \
             FROM peers ORDER BY address",
        ) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("peers: prepare failed: {e}");
                return Vec::new();
            }
        };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        });
        let iter = match rows {
            Ok(it) => it,
            Err(e) => {
                eprintln!("peers: query failed: {e}");
                return Vec::new();
            }
        };
        let mut out = Vec::new();
        for row in iter {
            let Ok((addr, first, last, ban, extra)) = row else {
                continue;
            };
            let Some(ep) = parse_endpoint(&addr) else {
                continue;
            };
            let (services, score, reason) = decode_extra(extra.as_deref());
            out.push(PeerRecord {
                endpoint: ep,
                services,
                score,
                first_seen: first as u32,
                last_handshake: last as u32,
                banned_until: ban.map(|b| b as u32),
                ban_reason: reason,
            });
        }
        out
    }

    fn save(&mut self, records: &[PeerRecord]) -> Result<(), AddressStoreError> {
        let conn = self.conn()?;
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| AddressStoreError::Persist(format!("tx: {e}")))?;
        tx.execute("DELETE FROM peers", [])
            .map_err(|e| AddressStoreError::Persist(format!("delete: {e}")))?;
        for r in records {
            tx.execute(
                "INSERT INTO peers (address, first_seen, last_seen, last_error, extra) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    endpoint_key(&r.endpoint),
                    r.first_seen as i64,
                    r.last_handshake as i64,
                    r.banned_until.map(|b| b as i64),
                    encode_extra(r),
                ],
            )
            .map_err(|e| AddressStoreError::Persist(format!("insert: {e}")))?;
        }
        tx.commit()
            .map_err(|e| AddressStoreError::Persist(format!("commit: {e}")))?;
        Ok(())
    }

    fn get(&self, ep: &Endpoint) -> Option<PeerRecord> {
        let conn = self.conn().ok()?;
        let mut stmt = conn
            .prepare(
                "SELECT address, first_seen, last_seen, last_error, extra \
                 FROM peers WHERE address = ?1",
            )
            .ok()?;
        let row = stmt
            .query_row(params![endpoint_key(ep)], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })
            .ok()?;
        let (addr, first, last, ban, extra) = row;
        let ep = parse_endpoint(&addr)?;
        let (services, score, reason) = decode_extra(extra.as_deref());
        Some(PeerRecord {
            endpoint: ep,
            services,
            score,
            first_seen: first as u32,
            last_handshake: last as u32,
            banned_until: ban.map(|b| b as u32),
            ban_reason: reason,
        })
    }
}
