//! The production [`SpvSide`] (P3-B4-6, PLAN §5.2/§4.3): a thin adapter
//! over [`rl_spv::live::LiveNet`]. rl-core may depend on rl-spv (PLAN
//! §4.3 layering, xtask deps-check) but not on rl-p2p, so all network
//! code lives in rl-spv and this file only forwards the five chain
//! phases.
//!
//! Scan is wired (P3-B4-7): [`LiveSide::scan`] runs a real BIP37 scan and
//! maps scanner events onto [`SpvEvent`]s. Mempool is wired (P3-B4-8):
//! [`LiveSide::mempool`] runs the one-shot mempool phase over the watch
//! scan kept (PLAN §5.9). Pump is wired (P4-A4-1): while running, a peer
//! announcing a new tip re-syncs headers — the first round always does —
//! the scan continues from `scanned_height + 1` to the new tip (same
//! scanner, same partition), and one mempool step runs; the runtime
//! applies the returned [`SpvEvent`]s exactly as the startup phases do
//! and, since P4F-13 (Fables F017/F020), grows the watch set the round's
//! payments opened before the next round. A quiet round — no peer
//! announces above the stored tip — is a handshake-only tip probe: at
//! most one connection per peer, no header pass, no fork re-probe.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_primitives::block::Block;
use rl_primitives::hash::Hash256;
use rl_spv::bloom::policy::WatchSet;
use rl_spv::live::{LiveNet, LiveScanBatch};
use rl_spv::peers::Endpoint;
use rl_spv::scan::scanner::ScanEvent;
use rl_spv::sync::TcpSegmentFetcher;
use rl_store::WalletDb;
use rl_wallet::ledger::Ledger;

use crate::api::CoreError;
use crate::spv::{
    ClPhase, HeaderPhase, HiddenBatchFetch, HiddenBlockFetcher, HiddenFetchError, MempoolPhase,
    PumpRound, PumpScanBatch, ScanBatch, ScanPhase, SpvError, SpvEvent, SpvSide,
};

/// How long after the startup's mempool settle a first steady round may
/// still reuse it instead of settling again (P6-A2q, Michael's choice B;
/// docs/perf/P6-NEWWALLET.md §2 rows 8–11): seconds earlier in the SAME
/// process the startup already fetched the peers' mempools (row 8, ~4.6 s),
/// so a first round within this window skips the second settle (row 11,
/// ~9.8 s). The next round — or a first round whose watch set grew since the
/// startup — settles as today.
pub const MEMPOOL_REUSE_WINDOW: Duration = Duration::from_secs(30);

/// P6-X64b (X64-DIAG Fix 2): the number of step-2 scan batches a single
/// pump round may drive before it ends and lets the next round continue.
///
/// Why 4: one batch is [`rl_spv::live::SCAN_BATCH_BLOCKS`] (2000)
/// fully-scanned blocks, so 4 batches cap one round's scan work at 8000
/// blocks — about three and a half weeks of mainnet chain. That is enough
/// for the measured launch-week deficit (~4000 blocks) to drain in ONE
/// quiet round, yet small enough that a far larger backlog (a wallet left
/// offline for weeks) never holds a single round open for minutes — quit
/// and the UI stay responsive — and the per-round resume-marker persist
/// (the runtime writes each batch's `resume` in its events' transaction)
/// shrinks the crash-restart rescan window to at most 8000 blocks.
const PUMP_SCAN_BATCHES_PER_ROUND: usize = 4;

/// The steps a steady round runs (P6-A2q), computed by [`round_plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundPlan {
    /// Step 1: run the header pass (a peer announced a higher tip, or the
    /// first round with no completed startup pass).
    pub header_pass: bool,
    /// Step 3: run the mempool step (always, except the first round that
    /// reuses a fresh startup settle over an unchanged watch set).
    pub mempool_step: bool,
}

/// The per-round decision for a steady pump ([`LiveSide::pump`]). Pure over
/// the round's observable inputs so the scripted tests can drive it and count
/// the steps without a live net (P6-A2q).
///
/// `announced` is the highest tip a peer ANNOUNCED this round (`None` when no
/// peer answered); `stored` is the store's current tip;
/// `startup_mempool_age` is how long ago this process's STARTUP mempool settle
/// finished (`None` when the startup had no mempool phase before the pump);
/// `watch_changed` is whether the watch set differs from the one the startup's
/// mempool used.
///
/// - `header_pass`: a peer announced a tip above the stored one, or this is
///   the first round and the startup did not already run a header pass (a
///   fresh mesh with no startup pass still verifies its tip once, as before).
/// - `mempool_step`: runs unless this is the first round right after a startup
///   whose settle is younger than [`MEMPOOL_REUSE_WINDOW`] and the watch set
///   hasn't changed since — the startup settled it seconds earlier in the same
///   process.
#[must_use]
pub fn round_plan(
    first_round: bool,
    startup_headers_done: bool,
    startup_mempool_age: Option<Duration>,
    announced: Option<u64>,
    stored: u64,
    watch_changed: bool,
) -> RoundPlan {
    let header_pass =
        (first_round && !startup_headers_done) || announced.is_some_and(|h| h > stored);
    let mempool_fresh = startup_mempool_age.is_some_and(|age| age < MEMPOOL_REUSE_WINDOW);
    let mempool_step = !(first_round && mempool_fresh && !watch_changed);
    RoundPlan {
        header_pass,
        mempool_step,
    }
}

/// The live SPV side: headers → SML → sporks → ChainLock → scan over real
/// peers ([`LiveNet`]). One instance per `Core` process; the runtime
/// (tokio + audit pool) is owned by the `LiveNet` and built in
/// [`LiveNet::new`].
pub struct LiveSide {
    net: LiveNet,
    /// The last `WatchSet` handed to [`LiveSide::scan`] — the live
    /// extension side (P3-B4-8) needs to know what is already watched.
    last_watch: Mutex<WatchSet>,
    /// The first steady pump round (P4F-13, Fable F020; P6-A2q): on it, a
    /// fresh mesh with no completed STARTUP header pass still verifies its tip
    /// once (the forced first pass); after a startup that already ran a pass
    /// the first round is quiet unless a peer announces a higher tip. Every
    /// later round advances only on a higher announced height.
    first_pump: AtomicBool,
    /// P5-FX-011: the handshake count of the side's last header pass
    /// (`LiveTip.peers`) — the startup phase or a pump round that
    /// re-synced on an announced tip — and (P6-G10, finding 024 a) the
    /// peers that completed that pass's handshake
    /// ([`LiveNet::last_handshaken`]), whose distinct /16 subnets are the
    /// diversity metric of the published peer facts
    /// ([`distinct_sixteens`]). A quiet round keeps the last value; the
    /// runtime publishes it unchanged (only a real change emits
    /// `PeersChanged`). `None` before the first pass.
    handshaken: Mutex<Option<(usize, Vec<Endpoint>)>>,
    /// P6-A2q: when this process's STARTUP finished its header pass (its
    /// [`LiveSide::headers`] — the startup phase; a pump re-sync goes through
    /// `LiveNet::headers` directly and does not touch this). `None` until
    /// then; the first steady round after a completed startup pass does not
    /// force its own pass ([`round_plan`]).
    startup_headers_at: Mutex<Option<Instant>>,
    /// P6-A2q: when this process's STARTUP finished its mempool settle (its
    /// [`LiveSide::mempool`] before the first pump). The first steady round
    /// reuses it — skipping the ~10 s settle — when it is younger than
    /// [`MEMPOOL_REUSE_WINDOW`] and the watch set hasn't changed since
    /// ([`round_plan`]).
    startup_mempool_at: Mutex<Option<Instant>>,
    /// P6-A2q: the watch set the startup's mempool settle used — the first
    /// steady round's mempool step runs only when the current watch set
    /// differs from it (a grown watch set must settle again).
    startup_mempool_watch: Mutex<WatchSet>,
    /// P6-X34: the pacing of the steady round's header passes that run
    /// only because a downward extension is pending
    /// ([`LiveNet::extension_pending`]).
    extension_pacing: Mutex<ExtensionPacing>,
    /// Test seam (P6-X52b): the result of the round's next header passes,
    /// in place of [`LiveNet::headers`] (which needs real peers).
    #[cfg(test)]
    scripted_passes: Mutex<Option<ScriptedPasses>>,
    /// Test seam (P6-X52b): how often a round's scan step asked the net
    /// for a batch.
    #[cfg(test)]
    scan_asks: std::sync::atomic::AtomicUsize,
    /// Test seam (P6-X64b): the pump's step-2 batch stream — when set, the
    /// round's step 2 asks this instead of [`LiveNet::scan_batch`], so a
    /// test can deliver a multi-batch range on an offline net.
    #[cfg(test)]
    scripted_scans: Mutex<Option<ScriptedScans>>,
}

/// The header passes a test scripts ([`LiveSide::header_pass`]).
#[cfg(test)]
type ScriptedPasses =
    Box<dyn FnMut() -> Result<rl_spv::live::LiveTip, rl_spv::live::LiveError> + Send>;

/// The step-2 scan batches a test scripts (the `pump_scan_batch` seam):
/// `(watch, start) -> batch`, standing in for [`LiveNet::scan_batch`].
#[cfg(test)]
type ScriptedScans =
    Box<dyn FnMut(&WatchSet, u64) -> Result<LiveScanBatch, rl_spv::live::LiveError> + Send>;

/// P6-X34: the least time between two steady-round header passes that run
/// only for a pending downward extension, measured from the END of the
/// last one. A pass that makes progress keeps its temp file, so the next
/// one resumes; a pass that fails (no peers) must not redial on every
/// 5-second round.
const EXTENSION_PASS_GAP: Duration = Duration::from_secs(20);

/// The longest wait between two such passes while they keep failing.
const EXTENSION_PASS_GAP_MAX: Duration = Duration::from_secs(300);

/// P6-X34 (review C4): when the next extension-only header pass may run.
/// The wait counts from the moment the last pass RETURNED (a pass can run
/// for minutes; counted from its start, a long extension ran passes back
/// to back), and doubles after each failed pass up to
/// [`EXTENSION_PASS_GAP_MAX`]; a good pass sets it back to
/// [`EXTENSION_PASS_GAP`]. What counts as failed: [`extension_pass_ok`].
#[derive(Clone, Copy, Debug)]
struct ExtensionPacing {
    /// When the last extension-only pass returned.
    ended: Option<Instant>,
    /// The wait after `ended`.
    gap: Duration,
}

impl ExtensionPacing {
    const fn new() -> Self {
        Self {
            ended: None,
            gap: EXTENSION_PASS_GAP,
        }
    }

    /// Whether a pass may start at `now`.
    fn due(&self, now: Instant) -> bool {
        self.ended
            .is_none_or(|t| now.saturating_duration_since(t) >= self.gap)
    }

    /// A pass returned at `now`; `ok` is [`extension_pass_ok`]'s verdict.
    fn finished(&mut self, now: Instant, ok: bool) {
        self.gap = if ok {
            EXTENSION_PASS_GAP
        } else {
            (self.gap * 2).min(EXTENSION_PASS_GAP_MAX)
        };
        self.ended = Some(now);
    }
}

/// P6-X52b (X34 review C4): whether an extension-only header pass counts
/// as good for the pacing. A pass that returns an error does not. Nor does
/// a SOFT failure: the extension failing inside the pass is only logged
/// there and the pass returns `Ok`, so the pass says so itself
/// ([`rl_spv::live::LiveTip::extension_pending`]). Before this the gap
/// stayed at 20 s for as long as the extension kept failing that way: a
/// full header pass (peer dials) every 20 s.
///
/// A pass that leaves the extension pending but stored more of it
/// (`extension_progressed`: a long extension cut by the pass's time
/// budget, which the next pass resumes) is good: backing off would only
/// stretch a restore that is working.
fn extension_pass_ok(pass: &Result<rl_spv::live::LiveTip, rl_spv::live::LiveError>) -> bool {
    pass.as_ref()
        .is_ok_and(|t| !t.extension_pending || t.extension_progressed)
}

impl LiveSide {
    #[must_use]
    pub fn new(net: LiveNet) -> Self {
        Self {
            net,
            last_watch: Mutex::new(WatchSet::default()),
            first_pump: AtomicBool::new(true),
            handshaken: Mutex::new(None),
            startup_headers_at: Mutex::new(None),
            startup_mempool_at: Mutex::new(None),
            startup_mempool_watch: Mutex::new(WatchSet::default()),
            extension_pacing: Mutex::new(ExtensionPacing::new()),
            #[cfg(test)]
            scripted_passes: Mutex::new(None),
            #[cfg(test)]
            scan_asks: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            scripted_scans: Mutex::new(None),
        }
    }

    /// The steady round's header pass ([`LiveNet::headers`]).
    fn header_pass(&self) -> Result<rl_spv::live::LiveTip, rl_spv::live::LiveError> {
        #[cfg(test)]
        if let Some(script) = self
            .scripted_passes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            return script();
        }
        self.net.headers()
    }

    /// The pump's step-2 batch ask ([`LiveNet::scan_batch`]): a scripted
    /// stream in tests (P6-X64b, so a multi-batch range can be driven on an
    /// offline net), the real net otherwise.
    fn pump_scan_batch(
        &self,
        watch: &WatchSet,
        start: u64,
    ) -> Result<LiveScanBatch, rl_spv::live::LiveError> {
        #[cfg(test)]
        if let Some(script) = self
            .scripted_scans
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            return script(watch, start);
        }
        self.net.scan_batch(watch, start)
    }

    /// The `WatchSet` most recently scanned (B4-8 hook; empty before the
    /// first scan).
    #[must_use]
    pub fn last_watch(&self) -> WatchSet {
        let g = self.last_watch.lock().unwrap_or_else(|p| p.into_inner());
        g.clone()
    }

    /// Map a live scan batch's scanner events onto wallet-facing
    /// [`SpvEvent`]s (P3-B4-7) — progress ticks are scanner bookkeeping,
    /// not wallet facts. Shared by the batched scan phase and the
    /// steady-state pump (P4-A4-1).
    fn scan_batch_events(batch: &LiveScanBatch) -> Vec<SpvEvent> {
        batch
            .events
            .iter()
            .filter_map(|ev| match ev {
                ScanEvent::Tx {
                    tx,
                    height,
                    block_hash,
                } => Some(SpvEvent::ScanTx {
                    tx: tx.clone(),
                    height: *height,
                    block_hash: *block_hash,
                }),
                ScanEvent::Warning { message } => Some(SpvEvent::ScanWarning {
                    message: message.clone(),
                }),
                ScanEvent::Done => Some(SpvEvent::ScanDone),
                ScanEvent::Progress { .. } => None,
            })
            .collect()
    }

    /// The persisted scan resume point (`scanned_height`, written by the
    /// runtime with each booked batch — P4-A6-2, P6-X03; this side only
    /// READS it). The pump scans from
    /// `scanned_height + 1` (P4-A4-1 decision 2); `None` when there is
    /// no wallet db or the startup scan has not persisted a resume
    /// point yet (the startup scan then owns the range).
    fn scanned_height(&self) -> Option<u64> {
        let path = LiveNet::wallet_db_path(self.net.store_dir())?;
        let db = WalletDb::open(&path).ok()?;
        db.settings_get("scanned_height")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<u64>().ok())
    }

    /// The PoW frontier the ledger already holds (P3-H4 F16 parity for
    /// the pump): when the pump's tip is not peer-agreed, the ledger
    /// keeps THIS value — Confirmed rows stay Confirmed until an agreed
    /// tip carries the frontier past the 6th confirmation. `None` when
    /// there is no wallet ledger or it cannot be read (the caller skips
    /// the round's tip rather than pass a wrong value).
    fn held_pow_verified(&self) -> Option<u64> {
        let path = LiveNet::wallet_db_path(self.net.store_dir())?;
        match Ledger::open(&path, self.net.params()) {
            Ok(l) => Some(l.chain().pow_verified_through),
            Err(e) => {
                eprintln!("live pump: reading the held PoW frontier failed: {e}");
                None
            }
        }
    }

    /// P5-FX-011: record the handshake count a header pass just saw
    /// (`LiveTip.peers` — the peers that answered its version exchange)
    /// and, P6-G10, those peers' endpoints (`eps`, the pass's
    /// [`LiveNet::last_handshaken`]). The steady round reads both through
    /// [`SpvSide::peer_facts`]. Each pass replaces the last (no union).
    fn note_handshake(&self, peers: usize, eps: Vec<Endpoint>) {
        *self.handshaken.lock().unwrap_or_else(|p| p.into_inner()) = Some((peers, eps));
    }
}

fn phase(phase: &'static str, e: impl std::fmt::Display) -> SpvError {
    SpvError::Phase {
        phase,
        message: e.to_string(),
    }
}

/// One mempool round's watcher events as runtime events. rl-spv's
/// `Seen.peers` is the peer-index set; rl-core counts distinct deliverers
/// (2+ ⇒ Pending). P6-V43 (finding 049): a `Seen` flagged `one_peer` (no
/// second relay can count) becomes a [`SpvEvent::SeenByOnePeer`] after the
/// round's other events, unless a second relay upgraded the same tx in this
/// round anyway (an item set spanning both shares of the two-peer split).
fn mempool_events(events: Vec<rl_spv::mempool::MempoolEvent>) -> Vec<SpvEvent> {
    use rl_spv::mempool::MempoolEvent;
    let mut one_peer: Vec<Hash256> = Vec::new();
    let mut upgraded: std::collections::HashSet<Hash256> = std::collections::HashSet::new();
    let mut out: Vec<SpvEvent> = events
        .into_iter()
        .map(|ev| match ev {
            MempoolEvent::Seen {
                tx,
                peers,
                one_peer: only,
            } => {
                // A `Seen` with 2+ deliverers is the watcher's upgrade.
                if peers.len() >= 2 {
                    upgraded.insert(tx.txid());
                } else if only {
                    let id = tx.txid();
                    if !one_peer.contains(&id) {
                        one_peer.push(id);
                    }
                }
                SpvEvent::Seen {
                    tx,
                    peers: peers.len() as u32,
                }
            }
            MempoolEvent::Locked { txid } => SpvEvent::Locked { txid },
            // The proven block's height/hash (P3-H1) — booked as-is,
            // never re-derived from the tip.
            MempoolEvent::Gone {
                txid,
                height,
                block_hash,
            } => SpvEvent::Gone {
                txid,
                height,
                block_hash,
            },
        })
        .collect();
    out.extend(
        one_peer
            .into_iter()
            .filter(|id| !upgraded.contains(id))
            .map(|txid| SpvEvent::SeenByOnePeer { txid }),
    );
    out
}

/// P5-FX-011: the distinct /16 networks `eps` span — the diversity
/// metric of the published peer facts (P6-G10: over the last pass's
/// handshaken peers). The key matches `rl-p2p`'s
/// `sixteen_key` (rl-core may not depend on rl-p2p, so it is
/// replicated here): IPv4 → its first two octets; IPv6 → the tagged
/// first two octets; a hostname → a per-name hash (each name is its own
/// network, like rl-p2p does).
fn distinct_sixteens(eps: &[Endpoint]) -> u32 {
    let mut keys = BTreeSet::new();
    for ep in eps {
        keys.insert(sixteen_key(&ep.host));
    }
    keys.len() as u32
}

/// P5-FX-011: one endpoint's /16 key — a verbatim copy of
/// `rl-p2p::peer::manager::sixteen_key` (rl-core may not depend on
/// rl-p2p, so the key must stay identical for both sides to count the
/// same networks): IPv4 → first two octets; IPv6 → the top bit tagged
/// with the first two octets; a hostname → the next top bit tagged with
/// a hash of the name (distinct names never collide with IPs).
fn sixteen_key(host: &str) -> u64 {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => {
                let o = v4.octets();
                ((o[0] as u64) << 8) | (o[1] as u64)
            }
            std::net::IpAddr::V6(v6) => {
                let o = v6.octets();
                (1u64 << 63) | ((o[0] as u64) << 8) | (o[1] as u64)
            }
        }
    } else {
        // Hostname: tag 2 + hash so distinct names never collide with IPs.
        use std::hash::Hasher;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        h.write(host.as_bytes());
        (2u64 << 63) | (h.finish() & ((1u64 << 63) - 1))
    }
}

impl SpvSide for LiveSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        let t = self.net.headers().map_err(|e| phase("headers", e))?;
        // P5-FX-011: the pass's handshake count is the side's peer
        // fact (the startup phase AND a pump re-sync both land here).
        self.note_handshake(t.peers, self.net.last_handshaken());
        // P6-A2q: this is the STARTUP's header pass (a pump re-sync goes
        // through `LiveNet::headers` directly, not this method) — remember
        // when it finished so the first steady round need not repeat it
        // ([`round_plan`]). Before the first pump `first_pump` is still set.
        if self.first_pump.load(Ordering::SeqCst) {
            *self
                .startup_headers_at
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        }
        Ok(HeaderPhase {
            tip: t.height,
            hash: t.hash,
            pow_verified_through: t.pow_verified_through,
            forked_at: t.forked_at,
            peers: t.peers,
            agreed: t.agreed,
        })
    }

    /// P5-FX-011: the side's peer facts — the last header pass's
    /// handshake count and (P6-G10, finding 024 a) the distinct /16
    /// subnets among the peers that completed that pass's handshake (the
    /// diversity the UI shows next to the limit; never the dial list's).
    /// Before the first pass: no handshakes yet — `(0, 0)`, which the
    /// runtime publishes once (its limit becomes visible instead of "0/0").
    fn peer_facts(&self) -> (u32, u32) {
        let g = self.handshaken.lock().unwrap_or_else(|p| p.into_inner());
        match g.as_ref() {
            Some((count, eps)) => (*count as u32, distinct_sixteens(eps)),
            None => (0, 0),
        }
    }

    /// Fable 016 (D3): pass the runtime's cover floor through — the
    /// header pass above extends the store down to the newest
    /// checkpoint at or below it (P5-FX-016a).
    fn cover_from(&self, height: u64) {
        self.net.set_cover_from(height);
    }

    /// The store covers `height` iff its base sits at or below it
    /// (Fable 016 D3 — the scan's refusal check).
    fn covers(&self, height: u64) -> bool {
        self.net.covers(height)
    }

    /// P6-A2k (PLAN §4.6): a scan just completed — prune the store's
    /// headers below the keep floor (the net does the Regtest no-op and
    /// the staged, crash-safe prune). Best-effort: a failure is logged
    /// and nothing asks again in this run (the runtime calls this once
    /// per startup scan and once per pump-path extension, P6-X52b); the
    /// store keeps the older headers until the next app start, whose
    /// startup scan prunes (P6-X45b, X52b review C1).
    fn prune_after_scan(&self, min_wallet_tx: Option<u64>) {
        match self.net.prune_headers(min_wallet_tx) {
            Ok(0) => {}
            Ok(n) => eprintln!("live: pruned {n} pre-scan headers (PLAN §4.6)"),
            Err(e) => eprintln!(
                "live: header prune failed: {e} (not retried in this run; the next start prunes)"
            ),
        }
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        self.net.sml(tip).map_err(|e| phase("sml", e))
    }

    fn sporks(&self) -> Result<(), SpvError> {
        self.net.sporks().map_err(|e| phase("sporks", e))
    }

    fn chainlock(&self, tip: u64) -> Result<ClPhase, SpvError> {
        let l = self.net.chainlock(tip).map_err(|e| phase("chainlock", e))?;
        Ok(ClPhase {
            chainlocked_height: l.height,
            live: l.live,
        })
    }

    fn scan(&self, watch: &WatchSet, start: u64) -> Result<ScanPhase, SpvError> {
        // P4-A6-2: one-shot convenience over `scan_batch` — drive the
        // streaming scan to completion in a single call.
        let mut batch = self.scan_batch(watch, start)?;
        let mut events = Vec::new();
        let mut withheld = Vec::new();
        let mut scanned = batch.scanned;
        events.extend(batch.events);
        withheld.extend(batch.withheld);
        while !batch.done {
            batch = self.scan_batch(watch, batch.scanned + 1)?;
            scanned = batch.scanned;
            events.extend(batch.events);
            withheld.extend(batch.withheld);
        }
        Ok(ScanPhase {
            scanned,
            events,
            withheld,
        })
    }

    fn scan_batch(&self, watch: &WatchSet, start: u64) -> Result<ScanBatch, SpvError> {
        // Remember the last watch set (B4-8 needs it).
        {
            let mut g = self.last_watch.lock().unwrap_or_else(|p| p.into_inner());
            *g = watch.clone();
        }
        let sc = self
            .net
            .scan_batch(watch, start)
            .map_err(|e| phase("scan", e))?;
        let events = Self::scan_batch_events(&sc);
        Ok(ScanBatch {
            scanned: sc.scanned,
            events,
            // P3-H7 (F20): the withheld payments ride through — the
            // runtime caps the persisted resume point below the lowest.
            withheld: sc.withheld,
            done: sc.done,
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        // The one-shot (P3-B4-8): the watch is the one scan kept — this
        // phase runs after scan on the same wallet, and `pump`/`extend_watch`
        // stay empty until a later live phase grows it.
        let watch = self.last_watch();
        let events = self.net.mempool(&watch).map_err(|e| phase("mempool", e))?;
        // P6-A2q: the STARTUP's mempool settle finished (before the first
        // pump `first_pump` is still set) — remember when, and the watch it
        // used, so the first steady round reuses it instead of settling
        // again ([`round_plan`]). A pump round's step 3 calls this with
        // `first_pump` already clear and leaves both untouched.
        if self.first_pump.load(Ordering::SeqCst) {
            *self
                .startup_mempool_at
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
            *self
                .startup_mempool_watch
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = watch.clone();
        }
        Ok(MempoolPhase {
            events: mempool_events(events),
        })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        // P6-X03: the runtime drives `pump_round`; this flat form drops
        // the batches' resume points (a caller that books these events
        // moves no marker — the range is re-asked, never skipped).
        let round = self.pump_round();
        let mut events = round.head;
        events.extend(round.scan.into_iter().flat_map(|b| b.events));
        events.extend(round.tail);
        events
    }

    fn pump_round(&self) -> PumpRound {
        // P4-A4-1 decision 2 — one steady-state pump, three steps. The
        // runtime applies the returned events exactly as the startup
        // phases do (no new paths into the ledger); every internal
        // failure is logged and skipped — the next pump retries, and a
        // missed round never loses a fact (headers resync from the
        // store, the scan resumes at the persisted point).
        // P6-X03 (finding 213): this side no longer writes the scan
        // marker. Each scan batch goes back with its resume point and the
        // runtime stores the batch's transactions and that marker in one
        // database transaction — a crash, an app close or a booking error
        // before the store leaves the old marker, and the next round
        // re-asks the range.
        let mut events = Vec::new();
        let mut scan = Vec::new();

        // Step 1: sync headers when a peer ANNOUNCED a new tip — or on
        // the very first pump round (a fresh mesh verifies its tip once
        // before settling into probe-only quiet rounds). The probe is
        // handshake-only — a peer announces its tip in the version
        // message — so a quiet round costs one handshake round and
        // nothing else, and its handshake results ride into the pass
        // when one runs (P4F-13, Fable F020).
        // P6-A2b item 2: a quiet round handshakes a ROTATING subset of
        // the ordered endpoints (three — `pick_slots` caps any /16 at
        // two peers, so any three span ≥ 2 distinct /16 groups and the
        // probe never probes fewer than tip agreement's floor); a
        // round whose responders disagree (spread > 2) or that saw a
        // NEW tip above the stored one widens the NEXT round to all
        // endpoints, restoring today's all-peer view exactly when it
        // matters. Detection is unchanged: the advance below still
        // fires on any announced tip above the stored one.
        let first_round = self.first_pump.swap(false, Ordering::SeqCst);
        let best_announced = match self.net.peer_tips() {
            Ok(h) => h,
            Err(e) => {
                eprintln!("live pump: peer tip probe failed: {e}");
                None
            }
        };
        let stored = self.net.tip_height();
        // P6-A2q: the round's plan — the first round after a completed
        // startup header pass does not force its own pass (a higher announced
        // tip still runs it), and the first round after a fresh startup mempool
        // settle with an unchanged watch reuses the startup's mempool instead
        // of settling again.
        let startup_headers_done = self
            .startup_headers_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some();
        let startup_mempool_age = self
            .startup_mempool_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map(|t| Instant::now() - t);
        let watch_changed = {
            let current = self.last_watch();
            let startup = self
                .startup_mempool_watch
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            current != *startup
        };
        let plan = round_plan(
            first_round,
            startup_headers_done,
            startup_mempool_age,
            best_announced,
            stored,
            watch_changed,
        );
        // P6-X34: a pending downward extension (a wallet restored or
        // imported while the app runs asked for headers below the store's
        // base) is header work too — run the pass without waiting for the
        // next block announcement. Paced: an extension that keeps failing
        // (no peers, refused) retries every `EXTENSION_PASS_GAP`, not
        // every round. Review C4: the gap counts from the end of the
        // last such pass and grows while they fail (`ExtensionPacing`).
        // P6-X52b: an extension that failed INSIDE a pass that returned
        // `Ok` counts as failed too (`extension_pass_ok`).
        let extension_pass = !plan.header_pass
            && self.net.extension_pending()
            && self
                .extension_pacing
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .due(Instant::now());
        if plan.header_pass || extension_pass {
            let pass = self.header_pass();
            if extension_pass {
                self.extension_pacing
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .finished(Instant::now(), extension_pass_ok(&pass));
            }
            match pass {
                Ok(t) => {
                    // P5-FX-011: a pump re-sync is a header pass too —
                    // its handshake count refreshes the peer fact.
                    self.note_handshake(t.peers, self.net.last_handshaken());
                    // P3-B4-10: a fork followed while running rolls back
                    // first — the startup Headers phase order (Reorg
                    // before Tip; the runtime caps the resume point).
                    if let Some(fork) = t.forked_at {
                        events.push(SpvEvent::Reorg { fork_height: fork });
                    }
                    // P3-H4 (Fable F16), as the startup Headers phase:
                    // an unagreed tip must not advance Final by depth —
                    // pass the ledger the `pow_verified_through` it
                    // already holds.
                    let pow = if t.agreed {
                        Some(t.pow_verified_through)
                    } else {
                        let unit = if t.peers == 1 { "peer" } else { "peers" };
                        eprintln!(
                            "live pump: tip not confirmed by peer agreement ({n} {unit}); Final by depth paused",
                            n = t.peers
                        );
                        self.held_pow_verified()
                    };
                    match pow {
                        Some(pow) => events.push(SpvEvent::Tip {
                            height: t.height,
                            hash: t.hash,
                            pow_verified_through: pow,
                            chainlocked_height: None,
                            // P5-FX-028a-F1: the round's own agreement —
                            // the event (not a stderr line) is how the
                            // CLI's `tip_agreed` learns it.
                            agreed: t.agreed,
                        }),
                        // The held frontier is unreadable: skip this
                        // round's tip rather than pass a wrong value —
                        // the next pump re-syncs and retries.
                        None => eprintln!(
                            "live pump: held PoW frontier unreadable; skipping this round's tip (retries next pump)"
                        ),
                    }
                }
                Err(e) => {
                    eprintln!("live pump: header sync failed: {e}");
                }
            }
        }

        // Step 2: scan from `scanned_height + 1` to the (new) tip — the
        // same scanner, the same partition: the session resumes at the
        // persisted resume point, and a fresh session reconnects with
        // the wallet's stable bloom partition key (P3-H5/F24).
        // P6-X34 (review C3): a resume point below the store's base is
        // not scanned (the scan would refuse it) and not even asked: the
        // runtime's gate holds the wallet and says so once, and the header
        // pass above is fetching the older headers. Asking every round
        // printed two refusal lines per round for as long as that took.
        let watch = self.last_watch();
        if !watch.is_empty()
            && let Some(scanned) = self.scanned_height()
            && !self.net.below_base(scanned + 1)
        {
            let mut cursor = scanned + 1;
            let mut lowest_withheld: Option<u64> = None;
            // P6-X64b (X64-DIAG Fix 2): at most K step-2 batches this round
            // ([`PUMP_SCAN_BATCHES_PER_ROUND`] for the why): the runtime
            // persists each batch's `resume` as the scan marker in the same
            // transaction as its events, so the next round continues from
            // it — a big deficit drains over a few quiet rounds instead of
            // holding one round open for minutes.
            let mut batches = 0usize;
            loop {
                #[cfg(test)]
                self.scan_asks.fetch_add(1, Ordering::SeqCst);
                match self.pump_scan_batch(&watch, cursor) {
                    Ok(batch) => {
                        // P3-H7 (F20): a payment the peers withheld
                        // caps the resume point below it — the next
                        // pump re-asks the range (the startup scan's
                        // persistence, per batch).
                        if let Some(h) = batch.withheld.iter().map(|(_, h)| *h).min() {
                            lowest_withheld = Some(lowest_withheld.map_or(h, |m| m.min(h)));
                        }
                        let resume = match lowest_withheld {
                            Some(h) => batch.scanned.min(h.saturating_sub(1)),
                            None => batch.scanned,
                        };
                        // P6-X03: the runtime writes `resume` in the same
                        // transaction as these events (never before them).
                        scan.push(PumpScanBatch {
                            events: Self::scan_batch_events(&batch),
                            resume,
                            // P6-X69: the runtime settles the withheld
                            // entries from their full blocks and raises
                            // the marker past the settled ones.
                            scanned: batch.scanned,
                            withheld: batch.withheld.clone(),
                        });
                        if batch.done {
                            break;
                        }
                        // P6-X64b: the round's step 2 ends here; the range
                        // resumes from the persisted marker next round.
                        batches += 1;
                        if batches >= PUMP_SCAN_BATCHES_PER_ROUND {
                            break;
                        }
                        cursor = batch.scanned + 1;
                    }
                    // P6-X69: the app is closing (the scanner saw the
                    // stop at its batch boundary): not a failure.
                    Err(_) if rl_spv::scan::scanner::stop_requested() => break,
                    Err(e) => {
                        eprintln!("live pump: scan failed: {e}");
                        break;
                    }
                }
            }
        }

        // Step 3: one mempool step over the last watched set — the same
        // one-shot phase the startup runs (PLAN §5.9). P6-A2q: the first round
        // skips it when it reuses the startup's settle over an unchanged watch
        // (the plan above decided that); every other round runs it as before.
        let mut tail = Vec::new();
        // P6-X80: a failed step is no mempool look (a round that reuses the
        // startup's settle over the same watch had its look there).
        let mut mempool_skipped = false;
        if plan.mempool_step {
            if rl_spv::scan::scanner::stop_requested() {
                // P6-X69: not on the way out. The step was due and did not
                // run, so for P6-X80 this round had no mempool look.
                mempool_skipped = true;
            } else {
                match self.mempool() {
                    Ok(mp) => tail = mp.events,
                    Err(e) => {
                        mempool_skipped = true;
                        eprintln!("live pump: mempool step failed: {e}");
                    }
                }
            }
        }
        PumpRound {
            head: events,
            scan,
            tail,
            mempool_skipped,
        }
    }

    fn extend_watch(&self, watch: &WatchSet) -> Result<(), SpvError> {
        // P4F-13 (Fable F017): hand the grown set to the scan side. The
        // next `scan_batch` with the wider set detects the mismatch
        // against the running session's watch and tears the session down
        // — fresh peers, fresh bloom from the stable partition key,
        // resume from the caller's floor — so the bloom reload IS that
        // rebuild; no extra push is needed.
        *self.last_watch.lock().unwrap_or_else(|p| p.into_inner()) = watch.clone();
        Ok(())
    }
}

/// Wire the production SPV side into the running core (P3-B4-6): read the
/// chain directory (`<data_dir>/<chain>`, exactly as `Core::start`
/// computes it) and the network from the runtime, build a [`LiveNet`]
/// over `endpoints` (an empty list means the embedded mainnet seeds),
/// and hand it to [`crate::spv::set_spv_side`].
///
/// Call after `Core::start`, next to `set_broadcaster`. A `LiveNet`
/// without usable endpoints (regtest without `--connect`) is an error —
/// the caller may log and continue sideless; sync commands then fail
/// with "no spv side wired".
///
/// P4-B1-F5 decision 3: the same endpoints also feed the hidden-tx
/// confirmation pass — the full-block fetcher is wired next to the side
/// ([`crate::spv::set_hidden_fetcher`]), so `ensure_spv` attaches it to
/// every runtime.
///
/// P4F-12: the side's P2P connections honour `CoreConfig.socks5`
/// (PLAN §5.3): with a proxy set, every connect goes through it and a
/// bad/unreachable proxy is an error — never a silent direct fallback.
/// The hidden-tx fetcher rides the same routing.
pub fn wire_live_side(endpoints: Vec<(String, u16)>) -> Result<(), CoreError> {
    let (chain, chain_dir, socks5) = crate::core::with_runtime(|rt| {
        let chain_dir = rt.cfg.data_dir.join(rt.cfg.network.name());
        Ok((rt.cfg.network, chain_dir, rt.cfg.socks5.clone()))
    })?;
    let proxy = socks5_proxy(socks5.as_deref())?;
    let net = LiveNet::new(chain, &chain_dir, endpoints.clone(), proxy)
        .map_err(|e| CoreError::Other(format!("live side: {e}")))?;
    let eps: Vec<Endpoint> = endpoints
        .iter()
        .map(|(host, port)| Endpoint {
            host: host.clone(),
            port: *port,
        })
        .collect();
    // P6-G10: the peer facts' /16 count comes from the handshaken peers
    // (`LiveNet::last_handshaken`), not this dial list.
    crate::spv::set_spv_side(Arc::new(LiveSide::new(net)))?;
    // P6-X60: a header extension moves no sync numbers for minutes; each
    // step of it re-sends the cached progress so the screens read
    // `spv_header_extension` again.
    rl_spv::live::set_extension_observer(Some(Arc::new(crate::spv::nudge_sync_progress)));
    let magic = rl_primitives::network::Params::for_chain(chain).magic;
    crate::spv::set_hidden_fetcher(Arc::new(TcpHiddenFetcher::new(magic, eps, proxy)));
    Ok(())
}

/// `CoreConfig.socks5` (`socks5://host:port`, the P4F-8 CLI shape) as a
/// resolved proxy address for the P2P side (P4F-12): parse the URL and
/// resolve the *proxy's own* host (the targets are always handed to the
/// proxy as names, so their DNS never touches the client). A malformed
/// URL or an unresolvable proxy host is an error (fail closed — the side
/// must not silently connect direct when a proxy was configured).
pub fn socks5_addr(url: &str) -> Result<std::net::SocketAddr, CoreError> {
    let addr = rl_electrum::Endpoint::parse_socks5_url(url)
        .map_err(|e| CoreError::Other(format!("socks5 proxy: {e}")))?;
    let mut addrs = std::net::ToSocketAddrs::to_socket_addrs(&(addr.host, addr.port))
        .map_err(|e| CoreError::Other(format!("socks5 proxy {}: {e}", url)))?;
    addrs
        .next()
        .ok_or_else(|| CoreError::Other(format!("socks5 proxy {url}: host does not resolve")))
}

/// Optional form of [`socks5_addr`] for the wiring seams: `None` means
/// direct connections.
fn socks5_proxy(socks5: Option<&str>) -> Result<Option<std::net::SocketAddr>, CoreError> {
    let Some(url) = socks5 else {
        return Ok(None);
    };
    Ok(Some(socks5_addr(url)?))
}

/// Validate (WITHOUT resolving) a `socks5://host:port` proxy URL — the
/// one validator for the GUI's SOCKS5 field (P5-FX-005, Michael's D4):
/// it is the SAME parser Core uses at start ([`socks5_addr`]), so the
/// field cannot accept what `LiveDriver::start` refuses. `socks5h://` is
/// an accepted **alias** of `socks5://` — both mean the proxy resolves
/// names (SOCKS5 ATYP 3), which the P2P side already does (its targets
/// go to the proxy as names), so the alias carries no extra behaviour.
pub fn validate_socks5_url(url: &str) -> Result<(), String> {
    rl_electrum::Endpoint::parse_socks5_url(url).map(|_| ())
}

/// P4-B1-F5 decision 3: the production [`HiddenBlockFetcher`]: one fresh
/// connection + handshake per height (F4's [`TcpSegmentFetcher`], which
/// costs one reconnect when a peer dies mid-block instead of wedging a
/// session), trying the wired endpoints in order.
///
/// P4F-12: with a proxy address wired (from `CoreConfig.socks5`), every
/// full-block fetch goes through it; a proxy failure is a fetch error for
/// that endpoint, never a direct fallback.
///
/// A height no endpoint can serve fails with the last endpoint's error —
/// the catch-up pass leaves that height unfetched and retries it on the
/// next pass (a silent peer never aborts sync, decision 3).
pub struct TcpHiddenFetcher {
    inner: TcpSegmentFetcher,
    endpoints: Vec<Endpoint>,
}

impl TcpHiddenFetcher {
    /// Build the fetcher for the chain's message magic over `endpoints`,
    /// routed through `socks5` (`None` connects direct — P4F-12).
    #[must_use]
    pub fn new(
        magic: [u8; 4],
        endpoints: Vec<Endpoint>,
        socks5: Option<std::net::SocketAddr>,
    ) -> Self {
        let inner = TcpSegmentFetcher::new(magic);
        let inner = match socks5 {
            Some(addr) => inner.with_proxy(addr),
            None => inner,
        };
        Self { inner, endpoints }
    }
}

impl HiddenBlockFetcher for TcpHiddenFetcher {
    fn fetch<'a>(
        &'a self,
        hash: Hash256,
    ) -> Pin<Box<dyn Future<Output = Result<Block, HiddenFetchError>> + Send + 'a>> {
        Box::pin(async move {
            let mut last = None;
            for ep in &self.endpoints {
                match self.inner.fetch_full_block(ep, hash).await {
                    Ok(block) => return Ok(block),
                    Err(e) => {
                        last = Some(HiddenFetchError {
                            endpoint: format!("{}:{}", ep.host, ep.port),
                            reason: e.to_string(),
                        });
                    }
                }
            }
            Err(last.unwrap_or_else(|| HiddenFetchError {
                endpoint: "<no endpoints>".to_string(),
                reason: "no endpoints wired".to_string(),
            }))
        })
    }

    /// P6-F014b: the whole batch CONCURRENTLY — every wired peer gets a
    /// lane at once (the 16-block chunks spread across them, one
    /// kept-open connection per peer for its consecutive chunks). A hash
    /// a peer failed is retried on another peer inside the fetcher, and
    /// the last peer's error is the one reported per hash (P4-B1-F11
    /// decision 3, now enforced in `fetch_full_blocks` itself). `deadline`
    /// (the sync's own, P4-B1-F10 decision 3) is enforced inside the
    /// fetcher: once it passes, the not-yet-served hashes fail and what
    /// already arrived is returned — the caller books the partial result
    /// and replans the rest.
    fn fetch_many<'a>(
        &'a self,
        hashes: &'a [Hash256],
        deadline: Option<Instant>,
    ) -> HiddenBatchFetch<'a> {
        Box::pin(async move {
            self.inner
                .fetch_full_blocks(&self.endpoints, hashes, deadline)
                .await
                .into_iter()
                .map(|r| match r {
                    Ok(block) => Ok(block),
                    // P4-B1-F11 decision 3: per-hash attribution — the
                    // fetcher names the LAST peer tried in the reason
                    // ("connect host:port: …", "host:port: …"); recover
                    // it into the endpoint field, the collective name
                    // only when no peer produced the error (deadline,
                    // nothing wired).
                    Err(e) => {
                        let reason = e.to_string();
                        let endpoint =
                            ep_from_reason(&reason).unwrap_or_else(|| "<wired peers>".to_string());
                        Err(HiddenFetchError { endpoint, reason })
                    }
                })
                .collect()
        })
    }
}

/// P6-F014b: the last peer a per-hash error names, recovered from the
/// reason string for the `HiddenFetchError.endpoint` field (P4-B1-F11
/// decision 3). The fetcher spells it as "connect host:port: …",
/// "handshake with host:port: …" or "host:port: …" (possibly behind the
/// `fetch block <hash>:` display prefix); anything else (the deadline,
/// nothing wired) has no peer.
fn ep_from_reason(reason: &str) -> Option<String> {
    if let Some(ep) = ep_at_front(reason) {
        return Some(ep);
    }
    ["connect ", "handshake with ", "getheaders from "]
        .iter()
        .filter_map(|m| {
            let i = reason.find(m)?;
            ep_at_front(&reason[i + m.len()..])
        })
        .next()
}

/// "host:port" at the front of `s` (a digit-only port), if so. The host
/// may carry dots, dashes and alphanumerics (an IPv4 address) but no
/// spaces — a `fetch block <hash>:` prefix therefore never matches.
fn ep_at_front(s: &str) -> Option<String> {
    let host_end = s.find(':')?;
    let host = &s[..host_end];
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return None;
    }
    let rest = &s[host_end + 1..];
    let port_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if port_len == 0 {
        return None;
    }
    Some(format!("{host}:{}", &rest[..port_len]))
}

#[cfg(test)]
mod tests {
    //! P6-G10 (finding 024 split a): the published "network groups" count
    //! is the /16 spread of the peers that completed the handshake on the
    //! last header pass — never the dial list's.
    use super::*;
    use rl_primitives::network::Chain;

    fn ep(host: &str) -> Endpoint {
        Endpoint {
            host: host.to_string(),
            port: 10226,
        }
    }

    fn eps(hosts: &[&str]) -> Vec<Endpoint> {
        hosts.iter().map(|h| ep(h)).collect()
    }

    /// An offline side (no connection is opened) whose dial list holds 30
    /// endpoints in 30 different /16s.
    fn side(tag: &str) -> LiveSide {
        let dir = std::env::temp_dir().join(format!(
            "rl-core-g10-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dial: Vec<(String, u16)> = (0..30u16)
            .map(|i| (format!("172.{i}.0.1"), 10226))
            .collect();
        let hosts: Vec<Endpoint> = dial.iter().map(|(h, _)| ep(h)).collect();
        assert_eq!(distinct_sixteens(&hosts), 30, "the dial list spans 30 /16s");
        let net = LiveNet::new(Chain::Mainnet, &dir, dial, None).unwrap();
        assert!(net.last_handshaken().is_empty(), "no pass yet");
        LiveSide::new(net)
    }

    const EIGHT_IN_FIVE: [&str; 8] = [
        "10.1.0.1", "10.1.0.2", "10.2.0.1", "10.2.0.2", "10.3.0.1", "10.3.0.2", "10.4.0.1",
        "10.5.0.1",
    ];

    /// P6-X34 (review C4): the extension-only pass waits from the END of
    /// the last one, longer after each failure, and a good pass resets it.
    #[test]
    fn extension_pacing_counts_from_the_pass_end_and_backs_off() {
        let t0 = Instant::now();
        let mut p = ExtensionPacing::new();
        assert!(p.due(t0), "the first pass runs at once");
        // A pass that ran 300 s and returned without an error: the next
        // one waits a full gap after its END (not its start).
        let end = t0 + Duration::from_secs(300);
        p.finished(end, true);
        assert!(!p.due(end), "no pass right behind a long one");
        assert!(!p.due(end + EXTENSION_PASS_GAP - Duration::from_secs(1)));
        assert!(p.due(end + EXTENSION_PASS_GAP));
        // Failures double the wait, up to the cap.
        let mut at = end;
        let mut want = EXTENSION_PASS_GAP;
        for _ in 0..8 {
            want = (want * 2).min(EXTENSION_PASS_GAP_MAX);
            at += Duration::from_secs(1);
            p.finished(at, false);
            assert!(!p.due(at + want - Duration::from_secs(1)), "gap {want:?}");
            assert!(p.due(at + want), "gap {want:?}");
        }
        assert_eq!(want, EXTENSION_PASS_GAP_MAX, "the wait is capped");
        // A pass that works again: back to the short gap.
        p.finished(at, true);
        assert!(p.due(at + EXTENSION_PASS_GAP));
    }

    #[test]
    fn peer_facts_zero_before_first_pass() {
        assert_eq!(side("zero").peer_facts(), (0, 0));
    }

    #[test]
    fn peer_facts_count_handshaken_sixteens() {
        let s = side("eight");
        s.note_handshake(8, eps(&EIGHT_IN_FIVE));
        assert_eq!(s.peer_facts(), (8, 5));
    }

    #[test]
    fn peer_facts_follow_the_last_pass() {
        let s = side("last");
        s.note_handshake(8, eps(&EIGHT_IN_FIVE));
        s.note_handshake(3, eps(&["10.9.0.1", "10.9.0.2", "10.9.7.7"]));
        assert_eq!(s.peer_facts(), (3, 1), "the last pass, not a union");
    }

    /// P6-V43 (finding 049): a `Seen` the watcher flags `one_peer` reaches
    /// the runtime as a trailing `SeenByOnePeer` (after the round's other
    /// events), unless the same round's second relay upgraded the tx; the
    /// `Seen`s themselves map one to one, in order.
    #[test]
    fn one_peer_seen_becomes_a_trailing_reason() {
        use rl_primitives::tx::RawTx;
        use rl_spv::mempool::MempoolEvent;
        let tx = |n: u32| RawTx {
            version: 3,
            tx_type: 0,
            inputs: Vec::new(),
            outputs: Vec::new(),
            nlocktime: n,
            extra_payload: Vec::new(),
        };
        let (only, upgraded, plain) = (tx(1), tx(2), tx(3));
        let seen = |t: &RawTx, peers: Vec<usize>, one_peer: bool| MempoolEvent::Seen {
            tx: t.clone(),
            peers,
            one_peer,
        };
        let out = mempool_events(vec![
            seen(&only, vec![0], true),
            seen(&upgraded, vec![1], true),
            seen(&upgraded, vec![1, 0], false),
            seen(&plain, vec![0], false),
        ]);
        let counts: Vec<u32> = out
            .iter()
            .filter_map(|e| match e {
                SpvEvent::Seen { peers, .. } => Some(*peers),
                _ => None,
            })
            .collect();
        assert_eq!(counts, vec![1, 1, 2, 1]);
        let reasons: Vec<Hash256> = out
            .iter()
            .filter_map(|e| match e {
                SpvEvent::SeenByOnePeer { txid } => Some(*txid),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasons,
            vec![only.txid()],
            "only the tx no second relay joined"
        );
        assert!(
            matches!(out.last(), Some(SpvEvent::SeenByOnePeer { .. })),
            "the reason trails the round's events: {out:?}"
        );
    }

    // ---- P6-X52b (X34 review C4): the extension pacing through pump_round ----

    use rl_spv::live::{LiveError, LiveTip};

    /// An offline mainnet side whose header store starts at the newest
    /// checkpoint (three fixture headers) and whose cover asks for full
    /// history: a downward extension is pending. Its one endpoint is the
    /// limited-broadcast address, which the kernel refuses for TCP at once
    /// (no packet leaves the machine, nothing local can answer). The
    /// startup header pass counts as done, so a round forces no pass of
    /// its own.
    fn pending_side(tag: &str) -> (LiveSide, std::path::PathBuf) {
        use rl_primitives::block::{BlockHash, BlockHeader};
        let dir = std::env::temp_dir().join(format!(
            "rl-core-x52b-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let base = rl_spv::params::MAINNET.newest_checkpoint_height;
        let mut store = rl_spv::store::Store::open_cold(&dir, base).unwrap();
        let mut prev = BlockHash::ZERO;
        for _ in 0..3 {
            let hdr = BlockHeader {
                version: 0x04,
                prev_block: prev,
                merkle_root: BlockHash::ZERO,
                time: 1_700_000_000,
                bits: 0x2000_ffff,
                nonce: 0,
            };
            prev = hdr.hash();
            store.append(&hdr).unwrap();
        }
        store.close().unwrap();
        let net = LiveNet::new(
            Chain::Mainnet,
            &dir,
            vec![("255.255.255.255".to_string(), 10226)],
            None,
        )
        .unwrap();
        net.set_cover_from(1);
        assert!(net.extension_pending(), "full history is below the base");
        let side = LiveSide::new(net);
        *side.startup_headers_at.lock().unwrap() = Some(Instant::now());
        (side, dir)
    }

    /// The tip a scripted pass returns.
    fn scripted_tip(pending: bool, progressed: bool) -> Result<LiveTip, LiveError> {
        Ok(LiveTip {
            height: rl_spv::params::MAINNET.newest_checkpoint_height + 2,
            hash: Hash256::of(&[0x52; 32]),
            pow_verified_through: rl_spv::params::MAINNET.newest_checkpoint_height,
            forked_at: None,
            peers: 8,
            agreed: true,
            extension_pending: pending,
            extension_progressed: progressed,
        })
    }

    /// Script the side's header passes: each pass takes the next result
    /// (the last one repeats) and is counted. `Some((pending,
    /// progressed))` is a pass that returns `Ok` with those two facts;
    /// `None` is a pass that returns an error.
    fn script_passes(
        side: &LiveSide,
        results: Vec<Option<(bool, bool)>>,
    ) -> Arc<std::sync::atomic::AtomicUsize> {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = count.clone();
        *side.scripted_passes.lock().unwrap() = Some(Box::new(move || {
            let n = seen.fetch_add(1, Ordering::SeqCst);
            match results[n.min(results.len() - 1)] {
                Some((pending, progressed)) => scripted_tip(pending, progressed),
                None => Err(LiveError::NoPeers),
            }
        }));
        count
    }

    /// Make the pacing's wait run out without sleeping: move the end of
    /// the last pass `gap` into the past.
    fn let_the_gap_pass(side: &LiveSide) {
        let mut p = side.extension_pacing.lock().unwrap();
        let ended = p.ended.expect("a pass ran");
        p.ended = Some(ended.checked_sub(p.gap).expect("the clock is past the gap"));
    }

    fn gap(side: &LiveSide) -> Duration {
        side.extension_pacing.lock().unwrap().gap
    }

    /// P6-X52b (X34 review C4): what a pass means for the pacing.
    #[test]
    fn extension_pass_ok_counts_a_soft_failure_as_failed() {
        assert!(extension_pass_ok(&scripted_tip(false, false)), "done");
        assert!(extension_pass_ok(&scripted_tip(false, true)), "done now");
        assert!(
            extension_pass_ok(&scripted_tip(true, true)),
            "under way: the next pass resumes"
        );
        assert!(
            !extension_pass_ok(&scripted_tip(true, false)),
            "pending and nothing stored: the extension failed inside the pass"
        );
        assert!(
            !extension_pass_ok(&Err(LiveError::NoPeers)),
            "a hard failure"
        );
    }

    /// P6-X52b (X34 review C4 + the A-review's missing wiring test), through
    /// `pump_round` itself: with a downward extension pending, a quiet
    /// round runs a header pass only for it; a pass that returns `Ok` with
    /// the extension still pending and nothing stored (the soft failure,
    /// only a log line inside the pass) doubles the wait like a hard one,
    /// up to the cap; a pass that stores part of the extension or finishes
    /// it sets the wait back. Before P6-X52b the soft failure kept the
    /// 20 s gap: a full header pass every 20 s for as long as it failed.
    #[test]
    fn pump_round_backs_off_a_soft_failed_extension_and_resets_on_success() {
        let (side, dir) = pending_side("pacing");
        let passes = script_passes(
            &side,
            vec![
                Some((true, false)), // soft failure
                Some((true, false)), // soft failure
                None,                // hard failure
                Some((true, true)),  // under way
                Some((true, false)), // soft failure
                Some((false, true)), // done
            ],
        );
        let n = || passes.load(Ordering::SeqCst);

        // Round 1: nothing announced, the startup pass is done — the pass
        // runs only because the extension is pending. It fails softly.
        let round = side.pump_round();
        assert_eq!(n(), 1, "the extension-only pass ran");
        assert!(
            round.head.iter().any(|e| matches!(e, SpvEvent::Tip { .. })),
            "an Ok pass still reports its tip"
        );
        assert_eq!(gap(&side), EXTENSION_PASS_GAP * 2, "soft failure: doubled");

        // Round 2, right behind it: not due.
        side.pump_round();
        assert_eq!(n(), 1, "no pass inside the wait");
        // The plain 20 s are not enough any more.
        {
            let mut p = side.extension_pacing.lock().unwrap();
            let ended = p.ended.expect("a pass ran");
            p.ended = Some(ended.checked_sub(EXTENSION_PASS_GAP).expect("clock"));
        }
        side.pump_round();
        assert_eq!(n(), 1, "20 s after a soft failure: still waiting");

        // After the doubled wait the next pass runs; it fails softly again.
        let_the_gap_pass(&side);
        side.pump_round();
        assert_eq!(n(), 2);
        assert_eq!(gap(&side), EXTENSION_PASS_GAP * 4);

        // A hard failure doubles the same way.
        let_the_gap_pass(&side);
        side.pump_round();
        assert_eq!(n(), 3);
        assert_eq!(gap(&side), EXTENSION_PASS_GAP * 8);

        // A pass that stored part of the extension: back to the short gap.
        let_the_gap_pass(&side);
        side.pump_round();
        assert_eq!(n(), 4);
        assert_eq!(gap(&side), EXTENSION_PASS_GAP, "progress resets the wait");

        // Soft again, then done: reset again.
        let_the_gap_pass(&side);
        side.pump_round();
        assert_eq!((n(), gap(&side)), (5, EXTENSION_PASS_GAP * 2));
        let_the_gap_pass(&side);
        side.pump_round();
        assert_eq!((n(), gap(&side)), (6, EXTENSION_PASS_GAP), "done resets");

        // The cap.
        *side.scripted_passes.lock().unwrap() = None;
        let passes = script_passes(&side, vec![Some((true, false))]);
        for _ in 0..8 {
            let_the_gap_pass(&side);
            side.pump_round();
        }
        assert_eq!(passes.load(Ordering::SeqCst), 8);
        assert_eq!(gap(&side), EXTENSION_PASS_GAP_MAX, "capped at 300 s");

        // No extension pending (the cover is at the base): a due round
        // runs no pass at all.
        side.net
            .set_cover_from(rl_spv::params::MAINNET.newest_checkpoint_height + 1);
        assert!(!side.net.extension_pending());
        let_the_gap_pass(&side);
        side.pump_round();
        assert_eq!(passes.load(Ordering::SeqCst), 8, "nothing to extend");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P6-X52b (the A-review's missing wiring test), through `pump_round`:
    /// a resume point below the store's base is not even asked of the scan
    /// (P6-X34 review C3: the scan would refuse it, with two log lines per
    /// round); one at or above the base is asked.
    #[test]
    fn pump_round_skips_the_scan_step_below_the_store_base() {
        let (side, dir) = pending_side("below-base");
        script_passes(&side, vec![Some((true, true))]);
        let base = rl_spv::params::MAINNET.newest_checkpoint_height;
        let wallets = dir.join("wallets");
        std::fs::create_dir_all(&wallets).unwrap();
        let db = WalletDb::create(wallets.join("w.sqlite")).unwrap();
        *side.last_watch.lock().unwrap() = WatchSet {
            hash160s: vec![rl_primitives::hash::Hash160::of(&[7u8; 20])],
            outpoints: Vec::new(),
        };

        // Scanned through base - 10: the next start is below the base.
        db.settings_set("scanned_height", &(base - 10).to_string())
            .unwrap();
        assert!(side.net.below_base(base - 9));
        let round = side.pump_round();
        assert_eq!(
            side.scan_asks.load(Ordering::SeqCst),
            0,
            "a start below the base is not asked"
        );
        assert!(round.scan.is_empty());

        // Scanned through the base: the next start is covered.
        db.settings_set("scanned_height", &base.to_string())
            .unwrap();
        assert!(!side.net.below_base(base + 1));
        side.pump_round();
        assert_eq!(
            side.scan_asks.load(Ordering::SeqCst),
            1,
            "a covered start is asked (offline, the ask fails; the round goes on)"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P6-X64b (X64-DIAG Fix 2): the round's step 2 drives at most
    /// [`PUMP_SCAN_BATCHES_PER_ROUND`] (K) scan batches — the range
    /// continues from the persisted resume marker in the NEXT round — so a
    /// large backlog never holds one round open for minutes. A range that
    /// finishes before K batches completes in one round (the final batch's
    /// `done` still ends it).
    #[test]
    fn pump_round_step_two_caps_at_k_batches_and_resumes_next_round() {
        fn scan_side(tag: &str, tip_offset: u64) -> (LiveSide, std::path::PathBuf, WalletDb) {
            let (side, dir) = pending_side(tag);
            script_passes(&side, vec![Some((true, true))]);
            let base = rl_spv::params::MAINNET.newest_checkpoint_height;
            let wallets = dir.join("wallets");
            std::fs::create_dir_all(&wallets).unwrap();
            let db = WalletDb::create(wallets.join("w.sqlite")).unwrap();
            *side.last_watch.lock().unwrap() = WatchSet {
                hash160s: vec![rl_primitives::hash::Hash160::of(&[7u8; 20])],
                outpoints: Vec::new(),
            };
            // Step 2 serves 500-block batches from `start` up to the tip.
            side.scripted_scans
                .lock()
                .unwrap()
                .replace(Box::new(move |_watch, start| {
                    let tip = base + tip_offset;
                    let end = (start + 499).min(tip);
                    Ok(LiveScanBatch {
                        scanned: end,
                        events: Vec::new(),
                        withheld: Vec::new(),
                        banned: Vec::new(),
                        done: end == tip,
                    })
                }));
            db.settings_set("scanned_height", &base.to_string())
                .unwrap();
            (side, dir, db)
        }
        let base = rl_spv::params::MAINNET.newest_checkpoint_height;
        let step = 500u64;

        // A 4500-block deficit = 9 batches: K per round, resumed from the
        // marker the runtime persisted (the last batch's `resume`).
        let (side, dir, db) = scan_side("x64b-cap", 4500);
        let round = side.pump_round();
        assert_eq!(
            side.scan_asks.load(Ordering::SeqCst),
            PUMP_SCAN_BATCHES_PER_ROUND,
            "step 2 stops after K batches"
        );
        assert_eq!(
            round.scan.len(),
            PUMP_SCAN_BATCHES_PER_ROUND,
            "one batch event per driven batch"
        );
        let resume = round.scan.last().expect("a batch").resume;
        assert_eq!(
            resume,
            base + (PUMP_SCAN_BATCHES_PER_ROUND as u64) * step,
            "the last batch's resume is the round's marker"
        );

        // The marker persisted: the next round resumes from it and drives
        // the next K batches.
        db.settings_set("scanned_height", &resume.to_string())
            .unwrap();
        let round = side.pump_round();
        assert_eq!(
            side.scan_asks.load(Ordering::SeqCst),
            PUMP_SCAN_BATCHES_PER_ROUND * 2,
            "the next round drives the next K batches"
        );
        assert_eq!(round.scan.len(), PUMP_SCAN_BATCHES_PER_ROUND);
        let resume = round.scan.last().expect("a batch").resume;
        assert_eq!(
            resume,
            base + (PUMP_SCAN_BATCHES_PER_ROUND as u64) * 2 * step
        );

        // The remaining batch finishes the range (done) — one ask.
        db.settings_set("scanned_height", &resume.to_string())
            .unwrap();
        let round = side.pump_round();
        assert_eq!(
            side.scan_asks.load(Ordering::SeqCst),
            PUMP_SCAN_BATCHES_PER_ROUND * 2 + 1,
            "the final batch finishes the range"
        );
        assert_eq!(round.scan.len(), 1, "one final batch");
        assert_eq!(
            round.scan.last().expect("a batch").resume,
            base + 4500,
            "the range is fully scanned"
        );
        std::fs::remove_dir_all(&dir).ok();

        // A range shorter than K batches completes in ONE round.
        let (side, dir, _db) = scan_side("x64b-cap-short", 900);
        let round = side.pump_round();
        assert_eq!(
            side.scan_asks.load(Ordering::SeqCst),
            2,
            "two batches fit under K"
        );
        assert_eq!(round.scan.len(), 2, "done before the cap ends the round");
        assert_eq!(
            round.scan.last().expect("a batch").resume,
            base + 900,
            "the whole short range scanned in one round"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
