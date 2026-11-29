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

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Mutex;

use rand::Rng;
use rand::seq::SliceRandom;
use rusqlite::{Connection, params};

use rl_p2p::peer::address::{AddressStoreError, endpoint_key};
use rl_p2p::peer::manager::{ManagerConfig, PeerManager, sixteen_key};
pub use rl_p2p::peer::transport::Endpoint;
use rl_primitives::special::SmlEntry;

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

    /// P6-X107: the endpoints found slow as scan peers (`host:port`) and the
    /// unix second each mark ends; empty when none was ever saved.
    pub(crate) fn slow_marks(&self) -> std::collections::BTreeMap<String, u64> {
        let read = || -> rusqlite::Result<_> {
            let conn = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut stmt = conn.prepare("SELECT address, slow_until FROM slow_peers")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))?;
            rows.collect()
        };
        read().unwrap_or_default()
    }

    /// P6-X107: save [`Self::slow_marks`]. The table is created here, outside
    /// the schema version: an older version of the wallet never looks at it.
    pub(crate) fn save_slow_marks(
        &self,
        marks: &std::collections::BTreeMap<String, u64>,
    ) -> Result<(), AddressStoreError> {
        let write = |conn: &Connection| -> rusqlite::Result<()> {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS slow_peers (
                     address TEXT PRIMARY KEY,
                     slow_until INTEGER NOT NULL
                 );
                 DELETE FROM slow_peers;",
            )?;
            for (address, until) in marks {
                tx.execute(
                    "INSERT INTO slow_peers (address, slow_until) VALUES (?1, ?2)",
                    params![address, *until as i64],
                )?;
            }
            tx.commit()
        };
        write(&*self.conn()?).map_err(|e| AddressStoreError::Persist(format!("slow peers: {e}")))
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

// ---------------------------------------------------------------------------
// Live-phase peer ordering and slot diversity (P4-A2-1, PLAN §5.3)
// ---------------------------------------------------------------------------

/// The tier of an outbound peer-slot candidate (P4-A2-1 decision 1, PLAN
/// §3.14): this run's handshaken peers come first; smartnodes (once the SML
/// is stored), address-book peers and embedded seeds are mixed after them
/// (P6-X107, `mix_tiers`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PeerTier {
    /// A peer that passed this run's `handshake_all` — best score first.
    Handshaken,
    /// A smartnode address from the stored SML (from the SML phase on).
    Smartnode,
    /// An address-book peer (a previous handshake or a known address).
    Book,
    /// An embedded seed (last resort).
    Seed,
}

/// One candidate for an outbound peer slot: the endpoint, its tier, and a
/// score for ordering WITHIN the tier (higher is better; equal scores are
/// shuffled per run).
#[derive(Clone, Debug)]
pub struct PeerSlot {
    pub endpoint: Endpoint,
    pub tier: PeerTier,
    pub score: f64,
}

/// Distinct /16 networks a live slot list should span when the candidate
/// pool has them (PLAN §5.3, P4-A2-1 decision 2). Note: rl-p2p's
/// `ManagerConfig::min_sixteens` (2) only feeds `plan_fill`'s
/// `diversity_ok` report; the live side targets 4.
pub const MIN_SIXTEENS: usize = 4;

/// Core's 16-byte address layout (src/netaddress.h:56): an IPv4 service is
/// ten zero bytes + `0xff 0xff` + the four IPv4 octets; TORv2 and internal
/// prefixes are not publicly routable.
const IPV4_IN_IPV6_PREFIX: [u8; 12] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff];
const TORV2_IN_IPV6_PREFIX: [u8; 6] = [0xfd, 0x87, 0xd8, 0x7e, 0xeb, 0x43];
const INTERNAL_IN_IPV6_PREFIX: [u8; 6] = [0xfd, 0x6b, 0x88, 0xc0, 0x87, 0x24];

/// Decode a smartnode entry's `net_addr` into a connect endpoint (P4-A2-1
/// decision 2): v4-mapped IPv4 → dotted quad, raw IPv6 → its string form;
/// TORv2/internal prefixes yield `None` (not publicly routable).
#[must_use]
pub fn smartnode_endpoint(entry: &SmlEntry) -> Option<Endpoint> {
    let s = entry.net_addr;
    let ip = if s[..12] == IPV4_IN_IPV6_PREFIX {
        IpAddr::V4(Ipv4Addr::new(s[12], s[13], s[14], s[15]))
    } else if s[..6] == TORV2_IN_IPV6_PREFIX || s[..6] == INTERNAL_IN_IPV6_PREFIX {
        return None;
    } else {
        let mut o = [0u8; 16];
        o.copy_from_slice(&s);
        IpAddr::V6(Ipv6Addr::from(o))
    };
    Some(Endpoint {
        host: ip.to_string(),
        port: entry.port,
    })
}

/// Order the candidates for connecting: tier, then score descending; equal
/// scores are shuffled by `rng` (per run, so the same seeds never always get
/// the scan — Fable F24, peer half); then the tiers below the handshaken
/// peers are mixed ([`mix_tiers`]). Deterministic per seed — tests use a
/// seeded `StdRng`, production uses the entropy-seeded `rand::make_rng`.
fn order_slots<R: Rng>(cands: &[PeerSlot], rng: &mut R) -> Vec<usize> {
    // Tier ascending, then score descending (a stable sort keeps the input
    // order inside equal-score runs).
    let mut out: Vec<usize> = (0..cands.len()).collect();
    out.sort_by(|&a, &b| {
        cands[a].tier.cmp(&cands[b].tier).then_with(|| {
            cands[b]
                .score
                .partial_cmp(&cands[a].score)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    // Shuffle each equal (tier, score) run in place — the per-run tie
    // order (Fable F24's peer half).
    let mut i = 0usize;
    while i < out.len() {
        let mut j = i + 1;
        while j < out.len()
            && cands[out[j]].tier == cands[out[i]].tier
            && cands[out[j]].score == cands[out[i]].score
        {
            j += 1;
        }
        if j - i > 1 {
            out[i..j].shuffle(rng);
        }
        i = j;
    }
    mix_tiers(cands, &out)
}

/// P6-X107: mix the tiers of an ordered candidate list. The handshaken
/// peers stay first; after them every four places go to two smartnodes, one
/// address-book peer and one seed, so no tier can take them all (mainnet's
/// smartnode list is long and full of dead nodes, and it used to fill every
/// place before the book and the seeds got one). A tier that runs out gives
/// its places to the others. The order inside each tier is kept.
fn mix_tiers(cands: &[PeerSlot], order: &[usize]) -> Vec<usize> {
    const TURNS: [PeerTier; 4] = [
        PeerTier::Smartnode,
        PeerTier::Book,
        PeerTier::Smartnode,
        PeerTier::Seed,
    ];
    let of = |tier: PeerTier| {
        order
            .iter()
            .copied()
            .filter(move |&i| cands[i].tier == tier)
    };
    let mut out: Vec<usize> = of(PeerTier::Handshaken).collect();
    let mut smartnodes = of(PeerTier::Smartnode);
    let mut book = of(PeerTier::Book);
    let mut seeds = of(PeerTier::Seed);
    while out.len() < order.len() {
        for turn in TURNS {
            out.extend(match turn {
                PeerTier::Smartnode => smartnodes.next(),
                PeerTier::Book => book.next(),
                _ => seeds.next(),
            });
        }
    }
    out
}

/// Pick up to `cfg.outbound_slots` endpoints from `cands` in connect order
/// (see the private `order_slots`), enforcing PLAN §5.3's hard numbers
/// (P4-A2-1 decision 2):
///
/// - at most `cfg.outbound_slots` outbound peers (8);
/// - at most `cfg.max_per_sixteen` per /16 (via [`sixteen_key`]) — a
///   saturated /16 is skipped entirely: slots stay empty rather than break
///   the cap (A1-R F1);
/// - at least [`MIN_SIXTEENS`] distinct /16s WHEN AVAILABLE: while fewer
///   than `MIN_SIXTEENS` distinct /16s are secured, a candidate whose /16
///   is already counted is deferred to the fill pass — after the diversity
///   floor is met, or when no new /16 remains in the pool. A pool with
///   fewer than `MIN_SIXTEENS` distinct /16s simply fills the slots it has.
///
/// The tie shuffle makes the result depend on the `rng` seed, not just on
/// candidate identity.
#[must_use]
pub fn pick_slots<R: Rng>(cands: &[PeerSlot], cfg: &ManagerConfig, rng: &mut R) -> Vec<Endpoint> {
    let order = order_slots(cands, rng);
    let mut taken = vec![false; cands.len()];
    let mut picked: Vec<usize> = Vec::with_capacity(cfg.outbound_slots);
    let mut net_counts: BTreeMap<u64, usize> = BTreeMap::new();

    // Two passes over the SAME ordered list: pass 0 secures the diversity
    // floor (deferring same-/16 repeats until `MIN_SIXTEENS` distinct
    // /16s are in); pass 1 fills the remaining slots from the deferred
    // candidates in their original priority order.
    for pass in 0..2 {
        if picked.len() >= cfg.outbound_slots {
            break;
        }
        for &i in &order {
            if picked.len() >= cfg.outbound_slots || taken[i] {
                continue;
            }
            let ep = &cands[i].endpoint;
            let net = sixteen_key(&ep.host);
            let n = net_counts.get(&net).copied().unwrap_or(0);
            if n >= cfg.max_per_sixteen {
                // Saturated /16: never take it (A1-R F1).
                continue;
            }
            let distinct_after = if net_counts.contains_key(&net) {
                net_counts.len()
            } else {
                net_counts.len() + 1
            };
            if pass == 0 && n > 0 && distinct_after < MIN_SIXTEENS {
                // Diversity floor unmet and this /16 is already counted:
                // defer (pass 1 takes it once new /16s are secured, or if
                // none remain).
                continue;
            }
            taken[i] = true;
            *net_counts.entry(net).or_insert(0) += 1;
            picked.push(i);
        }
    }
    picked
        .into_iter()
        .map(|i| cands[i].endpoint.clone())
        .collect()
}

/// Fold one header pass's handshake results into the cumulative
/// handshaken list — tier 1 of [`pick_slots`] (P4-A2-F1, fixing
/// P4-A2-R1 F1).
///
/// Rules:
/// - every peer that answered this pass's handshake
///   (`height.is_some()`) stays in the list or enters it — whether
///   [`PeerManager::mark_connected`] takes its slot (`Ok`) or already
///   holds it (`AlreadyConnected`). Slot bookkeeping never disqualifies
///   a good peer; the entry's score is the pool's score for that peer
///   (the recorded one for `Ok`, the credited one from an earlier pass
///   for `AlreadyConnected`);
/// - earlier entries not tried this pass carry over untouched;
/// - a peer tried this pass that fails its handshake is dropped.
///
/// `mark_connected` stays bookkeeping for new peers (slot, ban and /16
/// checks, the address-store record) — its verdict only picks the score
/// source.
#[must_use]
pub fn settle_handshaken<S: AddressStore>(
    mgr: &mut PeerManager<S>,
    carried: Vec<(Endpoint, f64)>,
    results: &[(Endpoint, Option<u64>, u64)],
    now: u32,
) -> Vec<(Endpoint, f64)> {
    let mut list = carried;
    for (ep, height, ms) in results {
        match *height {
            Some(_) => {
                let idx = list.iter().position(|(pe, _)| pe == ep);
                let fresh = match mgr.mark_connected(ep, *ms, now) {
                    Ok(cp) => Some(cp.score.value),
                    Err(_) => mgr
                        .connected()
                        .iter()
                        .find(|c| c.endpoint == *ep)
                        .map(|c| c.score.value),
                };
                if let Some(score) = fresh {
                    match idx {
                        Some(i) => list[i] = (ep.clone(), score),
                        None => list.push((ep.clone(), score)),
                    }
                }
            }
            None => list.retain(|(pe, _)| pe != ep),
        }
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    fn slot(host: &str, tier: PeerTier, score: f64) -> PeerSlot {
        PeerSlot {
            endpoint: Endpoint::new(host.to_owned(), 10226),
            tier,
            score,
        }
    }

    #[test]
    fn caps_are_the_plan_values() {
        let cfg = ManagerConfig::default();
        assert_eq!(cfg.outbound_slots, 8);
        assert_eq!(cfg.max_per_sixteen, 2);
        assert_eq!(MIN_SIXTEENS, 4);
    }

    #[test]
    fn single_net_pool_fills_to_two() {
        // A pool of one /16: two slots fill, the rest stay empty
        // (A1-R F1) rather than the cap breaking.
        let cands = vec![
            slot("10.7.0.1", PeerTier::Seed, 0.0),
            slot("10.7.0.2", PeerTier::Seed, 0.0),
            slot("10.7.0.3", PeerTier::Seed, 0.0),
        ];
        let mut rng = StdRng::seed_from_u64(0);
        let picked = pick_slots(&cands, &ManagerConfig::default(), &mut rng);
        assert_eq!(picked.len(), 2, "{picked:?}");
    }

    /// How many of `picked` are in each tier of `cands` (handshaken,
    /// smartnode, book, seed).
    fn tiers(cands: &[PeerSlot], picked: &[Endpoint]) -> [usize; 4] {
        let mut n = [0; 4];
        for ep in picked {
            let c = cands.iter().find(|c| c.endpoint == *ep).unwrap();
            n[c.tier as usize] += 1;
        }
        n
    }

    fn pool(handshaken: u8, smartnodes: u8, book: u8, seeds: u8) -> Vec<PeerSlot> {
        let mut cands = Vec::new();
        for (net, count, tier) in [
            (10u8, handshaken, PeerTier::Handshaken),
            (11, smartnodes, PeerTier::Smartnode),
            (12, book, PeerTier::Book),
            (13, seeds, PeerTier::Seed),
        ] {
            for i in 0..count {
                cands.push(slot(&format!("{net}.{i}.0.1"), tier, f64::from(i)));
            }
        }
        cands
    }

    fn picks(cands: &[PeerSlot], slots: usize) -> Vec<Endpoint> {
        let cfg = ManagerConfig {
            outbound_slots: slots,
            ..ManagerConfig::default()
        };
        pick_slots(cands, &cfg, &mut StdRng::seed_from_u64(107))
    }

    /// P6-X107: a huge smartnode list takes half of the places, not all.
    #[test]
    fn a_huge_smartnode_list_leaves_places_for_book_and_seeds() {
        let cands = pool(0, 200, 20, 16);
        assert_eq!(tiers(&cands, &picks(&cands, 24)), [0, 12, 6, 6]);
        assert_eq!(tiers(&cands, &picks(&cands, 8)), [0, 4, 2, 2]);
    }

    /// The handshaken peers keep the first places; the mix fills the rest.
    #[test]
    fn handshaken_peers_come_before_the_mix() {
        let cands = pool(4, 200, 20, 16);
        let picked = picks(&cands, 12);
        assert_eq!(tiers(&cands, &picked), [4, 4, 2, 2]);
        assert!(picked[..4].iter().all(|e| e.host.starts_with("10.")));
        assert_eq!(picked[0].host, "10.3.0.1", "best score first");
    }

    /// A short tier gives its places to the others.
    #[test]
    fn a_short_tier_gives_its_places_away() {
        let cands = pool(0, 3, 0, 40);
        assert_eq!(tiers(&cands, &picks(&cands, 24)), [0, 3, 0, 21]);
        let cands = pool(0, 40, 1, 0);
        assert_eq!(tiers(&cands, &picks(&cands, 8)), [0, 7, 1, 0]);
    }

    /// The best-scored book peers are the ones picked, and never more than
    /// two peers per /16 among 24.
    #[test]
    fn best_book_peers_and_two_per_sixteen() {
        let mut cands = pool(0, 60, 40, 16);
        for i in 0..3u8 {
            // Every node of these three networks beats the others.
            for host in 1..5u8 {
                let host = format!("14.{i}.0.{host}");
                cands.push(slot(&host, PeerTier::Smartnode, 500.0));
            }
        }
        let picked = picks(&cands, 24);
        let book: Vec<f64> = picked
            .iter()
            .filter_map(|e| cands.iter().find(|c| c.endpoint == *e))
            .filter(|c| c.tier == PeerTier::Book)
            .map(|c| c.score)
            .collect();
        assert!(book.len() >= 6, "{book:?}");
        let best: Vec<f64> = (0..book.len()).map(|i| 39.0 - i as f64).collect();
        assert_eq!(book, best, "the best book peers, best first");
        let mut nets: BTreeMap<u64, usize> = BTreeMap::new();
        for e in &picked {
            *nets.entry(sixteen_key(&e.host)).or_insert(0) += 1;
        }
        assert_eq!(picked.len(), 24);
        assert!(nets.values().all(|&n| n <= 2), "{nets:?}");
        assert_eq!(nets.values().filter(|&&n| n == 2).count(), 3, "{nets:?}");
    }
}
