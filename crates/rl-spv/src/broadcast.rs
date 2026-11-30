//! P2P transaction broadcast (PLAN §5.9) — P3-B3-2.
//!
//! [`broadcast_tx`] writes a signed raw tx to the two senders and reads
//! **all three** connections until the unwritten listener echoes the txid
//! as an `inv` (independent propagation). Each observation carries the
//! peer's role (P6-G03): a sender's `inv` is ignored, a reject ends the
//! send only when every written sender rejected our txid AND those senders
//! sit on at least two /16s (P6-X28; one /16's rejects first ask one
//! second-opinion peer on another /16, P6-X01 finding 110), a 0x12 reject
//! never counts (the network holds the tx or a competing spend), and locks are
//! left to the mempool watcher (this path cannot verify them). A send that
//! reached at least one peer but was not echoed within the budget is
//! `Unconfirmed`: it is returned `Ok` and flagged for the recording layer,
//! which stores it like a success and surfaces "waiting for confirmation"
//! — never "failed". A dead peer is skipped (one stderr line) so stale
//! entries in a seed list cannot sink a send (P3-G-F2). Rebroadcast and
//! the 48 h mempool drop land with B4-2.
//!
//! Built on A1's transport — `connect` + `Handshake` + frame framing, the
//! same primitives `crate::sync::fetch` drives: there is no second codec
//! (a private copy was rejected in the P3-B3-2 review after the P3-A4-4B
//! wire-format fixes), and layering keeps all wire code below `rl-core`,
//! which wraps this module behind its `Broadcaster` trait.
//!
//! Regtest note: the harness freezes mocktime, so `inv` trickle fires only
//! once per connection on non-smartnodes (Core `fSendTrickle`); the echo
//! listener must be a smartnode — every non-controller node in the P0-05
//! env is one.
//!
//! Secrets never cross this boundary (AGENTS rule 8): only raw tx bytes,
//! public endpoints and node-side reject reasons.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rl_p2p::cmd::Command;
use rl_p2p::discovery::InvType;
use rl_p2p::framing::Frame;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::{Endpoint, Proxy, Transport, connect};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::RawTx;
use thiserror::Error;
use tokio::task::JoinSet;

/// TCP connect budget per peer.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Whole-broadcast budget: handshakes + send + echo/lock wait.
pub const BROADCAST_TIMEOUT: Duration = Duration::from_secs(30);
/// How often [`open_ahead`] starts one more peer while fewer than `want` are
/// open (P6-X119: a slow peer is not waited on for its whole budget before
/// its successors are tried).
pub const OPEN_AHEAD: Duration = Duration::from_millis(1500);
/// The most peers [`open_ahead`] has opening at once.
pub const OPEN_AT_ONCE: usize = 8;

/// Core's `REJECT_DUPLICATE` (consensus/validation.h @458a069): for a tx,
/// "txn-already-in-mempool", "txn-mempool-conflict", "txn-already-known"
/// and "asset-dup" (validation.cpp:635/660/698/803) — the peer holds this
/// tx or a competing spend, so such a reject never counts toward
/// [`BroadcastError::Rejected`] (P6-X28): the wallet's undo of a rejected
/// send would free coins the network may still spend.
pub const REJECT_DUPLICATE: u8 = 0x12;

/// Core's `REJECT_INSUFFICIENTFEE` (consensus/validation.h @458a069): the
/// reasons in [`FEE_REJECT_REASONS`] (P6-X28). P6-X83: this code, not the
/// text, sets [`BroadcastError::Rejected`]'s `fee` flag.
pub const REJECT_INSUFFICIENTFEE: u8 = 0x42;

/// The reasons Core gives when it refuses a transaction for its fee
/// (`REJECT_INSUFFICIENTFEE`, core-src `validation.cpp` @458a069: the
/// relay floor, the mempool's raised floor, and a full mempool evicting
/// it). A reject reason reads `"{message}: {reason}"`. P6-X83: whether a
/// refusal was for the fee is the wire code's call
/// ([`BroadcastError::Rejected`]'s `fee`); this list only picks which fee
/// reject's text is reported.
pub const FEE_REJECT_REASONS: [&str; 3] = [
    "min relay fee not met",
    "mempool min fee not met",
    "mempool full",
];

/// The longest reject reason kept: Core caps its reason at 111 bytes
/// (`MAX_REJECT_MESSAGE_LENGTH`), plus the command prefix (`"tx: "`).
pub const REASON_MAX: usize = 120;

/// A peer's reject text as everything downstream sees it: printable ASCII
/// only, at most [`REASON_MAX`] characters (P6-X06 finding 115; applied once
/// where the frame is decoded since P6-X28, so stderr, the notes and the
/// error carry the same text). The text is the peer's: a hostile one must
/// not fill a line or a log, nor reorder, hide or forge part of it
/// (control, escape, bidi-override and zero-width characters are dropped;
/// Core's reasons are ASCII). rl-core reuses this rule for what it shows.
#[must_use]
pub fn clean_reason(r: &str) -> String {
    clean_chars(r.chars())
}

/// [`clean_reason`] over any character stream (no copy of a long reason).
fn clean_chars(chars: impl Iterator<Item = char>) -> String {
    chars
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(REASON_MAX)
        .collect()
}

/// The reject reason names one of Core's fee refusals
/// ([`FEE_REJECT_REASONS`], P6-V06). P6-X83: text only picks the reported
/// fee reject; it never decides that a refusal was for the fee.
fn is_fee_reason(reason: &str) -> bool {
    FEE_REJECT_REASONS.iter().any(|r| reason.contains(r))
}

/// A typed broadcast failure (node-side text only — no wallet material,
/// AGENTS rule 8).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum BroadcastError {
    /// Fewer than three endpoints were supplied.
    #[error("broadcast needs 3 endpoints (two senders + one echo listener), got {n}")]
    TooFewEndpoints {
        /// How many endpoints were supplied.
        n: usize,
    },
    /// Three or more endpoints were supplied but fewer than three could be
    /// opened (each failed peer skipped with one stderr line).
    #[error("could not open 3 endpoints (two senders + one echo listener): only {n} opened")]
    NotEnoughOpen {
        /// How many endpoints opened.
        n: usize,
    },
    /// The TCP connect to a peer failed.
    #[error("connect {endpoint}: {reason}")]
    Connect { endpoint: String, reason: String },
    /// The version handshake with a peer failed.
    #[error("handshake {endpoint}: {reason}")]
    Handshake { endpoint: String, reason: String },
    /// Encoding the raw tx failed.
    #[error("encode tx: {reason}")]
    Encode { reason: String },
    /// Frame construction or decode failed.
    #[error("frame: {reason}")]
    Frame { reason: String },
    /// Writing the tx frame to a sender peer failed.
    #[error("send to {endpoint}: {reason}")]
    Send { endpoint: String, reason: String },
    /// Reading from the echo listener failed.
    #[error("read from {endpoint}: {reason}")]
    Read { endpoint: String, reason: String },
    /// A peer rejected the tx (`reject` payload text).
    ///
    /// P6-X83 (a1 GPT part1 F4): `fee` is true only when EVERY reject vote
    /// carried Core's fee code (`REJECT_INSUFFICIENTFEE`, 0x42). It is the
    /// one fee signal downstream (the Priority offer): a reject text that
    /// merely reads like a fee refusal never sets it.
    #[error("peer {endpoint} rejected the tx: {reason}")]
    Rejected {
        endpoint: String,
        reason: String,
        fee: bool,
    },
    /// The budget expired without an echo or a lock.
    #[error("no inv echo or islock within the {secs}s broadcast budget")]
    NoEcho {
        /// The budget in seconds.
        secs: u64,
    },
}

/// Connect + handshake one peer (the `fetch::open` pattern).
///
/// `relay`: advertise a relaying peer in the version services. P6-F002
/// opens **every** peer `relay: true` so any of them can serve as the
/// random echo listener — Core clears the tx-inv queue for a peer with
/// `fRelayTxes == false` (`net_processing.cpp:4540`: `if (!pto->fRelayTxes)
/// pto->setInventoryTxToSend.clear();`), so a non-relaying peer never
/// receives the `inv` echo. (Before P6-F002 only the third peer was read,
/// so the two senders could be `relay: false`.)
///
/// `proxy` routes the connect (`Proxy::None` direct; a SOCKS5 failure is
/// a `BroadcastError::Connect`, never a direct fallback — P4F-12
/// decision 2).
async fn open(
    magic: [u8; 4],
    ep: &Endpoint,
    relay: bool,
    proxy: Proxy,
) -> Result<Transport, BroadcastError> {
    let t = connect(ep, proxy, CONNECT_TIMEOUT)
        .await
        .map_err(|e| BroadcastError::Connect {
            endpoint: ep.to_string(),
            reason: e.to_string(),
        })?;
    let mut cfg = HandshakeConfig::new(magic);
    cfg.relay = relay;
    let mut hs = Handshake::new(t, cfg);
    let _info = hs
        .start(BROADCAST_TIMEOUT)
        .await
        .map_err(|e| BroadcastError::Handshake {
            endpoint: ep.to_string(),
            reason: e.to_string(),
        })?;
    Ok(hs.into_inner())
}

/// The peers [`open_ahead`] opened, the ones whose open failed, and how many
/// endpoints were started (the cut-off boundary: `0..started` were tried, the
/// rest were never started).
struct Opened {
    /// The opened peers as `(list index, transport)`, sorted by list index.
    ok: Vec<(usize, Transport)>,
    /// The list indexes whose open failed (each logged with one stderr line).
    failed: Vec<usize>,
    /// How many endpoints were started.
    started: usize,
}

/// Open up to `want` peers of `list` (P6-X119): the first `want` at once, the
/// next one whenever an open fails, and one more every [`OPEN_AHEAD`] while
/// fewer than `want` are open. At most [`OPEN_AT_ONCE`] at a time. Ends when
/// `want` are open or every endpoint was tried; the opens still in flight are
/// then aborted (the `JoinSet` drops them). Nothing but the handshake of
/// [`open`] is ever written to a peer here — a payment must not wait on dead
/// or slow peers one after the other before it reaches a live one.
async fn open_ahead(magic: [u8; 4], list: &[Endpoint], want: usize, proxy: Proxy) -> Opened {
    let mut set: JoinSet<(usize, Result<Transport, BroadcastError>)> = JoinSet::new();
    let mut next = 0usize;
    let mut open_count = 0usize;
    let mut ok: Vec<(usize, Transport)> = Vec::new();
    let mut failed: Vec<usize> = Vec::new();

    // Start the first `want` at once (capped by [`OPEN_AT_ONCE`]).
    while next < list.len() && next < want && set.len() < OPEN_AT_ONCE {
        let idx = next;
        next += 1;
        let ep = list[idx].clone();
        set.spawn(async move { (idx, open(magic, &ep, true, proxy).await) });
    }

    loop {
        if open_count >= want {
            break; // enough peers open: abort what is still in flight
        }
        // Keep one open in flight while we still want more and have a next
        // peer to start (recovery; the completion arm normally does this).
        if set.is_empty() && next < list.len() {
            let idx = next;
            next += 1;
            let ep = list[idx].clone();
            set.spawn(async move { (idx, open(magic, &ep, true, proxy).await) });
        }
        if set.is_empty() {
            break; // every endpoint was tried and none is left in flight
        }
        tokio::select! {
            biased;
            maybe = set.join_next() => {
                // Only a FAILED open (or a panicked task) replaces itself: on
                // a success we are closer to `want` and open nothing new — so
                // when every peer answers at once exactly `want` are opened.
                let mut replace = false;
                match maybe {
                    Some(Ok((idx, r))) => match r {
                        Ok(t) => {
                            open_count += 1;
                            ok.push((idx, t));
                        }
                        Err(e) => {
                            failed.push(idx);
                            eprintln!("rl-spv broadcast: skipping {}: {e}", list[idx]);
                            replace = true;
                        }
                    },
                    Some(Err(_)) => replace = true, // a task panicked: count nothing
                    None => {}                       // set emptied; the loop top re-checks
                }
                if replace && open_count < want && next < list.len() && set.len() < OPEN_AT_ONCE {
                    let idx = next;
                    next += 1;
                    let ep = list[idx].clone();
                    set.spawn(async move { (idx, open(magic, &ep, true, proxy).await) });
                }
            }
            _ = tokio::time::sleep(OPEN_AHEAD) => {
                // One more every [`OPEN_AHEAD`] while fewer than `want` are
                // open (the slow peer that will not fail within its budget).
                if open_count < want && next < list.len() && set.len() < OPEN_AT_ONCE {
                    let idx = next;
                    next += 1;
                    let ep = list[idx].clone();
                    set.spawn(async move { (idx, open(magic, &ep, true, proxy).await) });
                }
            }
        }
    }

    ok.sort_by_key(|(i, _)| *i);
    failed.sort_unstable();
    Opened {
        ok,
        failed,
        started: next,
    }
}

/// The second-opinion source of [`broadcast_tx`] (P6-X01, finding 110): every
/// endpoint neither used nor failed — the never-started ones first (list
/// order), then those whose open was cut off (P6-X119).
fn second_opinion_rest(
    list: &[Endpoint],
    ok: &[usize],
    failed: &[usize],
    started: usize,
) -> Vec<Endpoint> {
    let okset: HashSet<usize> = ok.iter().copied().collect();
    let failset: HashSet<usize> = failed.iter().copied().collect();
    let lo = started.min(list.len());
    let mut rest = Vec::new();
    // Never-started endpoints first (list order):
    rest.extend(list[lo..].iter().cloned());
    // Then the cut-off ones: started, neither used nor failed.
    rest.extend(
        list[..lo]
            .iter()
            .enumerate()
            .filter(|(i, _)| !okset.contains(i) && !failset.contains(i))
            .map(|(_, ep)| ep.to_owned()),
    );
    rest
}

/// Send `tx` to the senders, then read **all three** connections until the
/// unwritten listener echoes the txid as an `inv` (P6-F002 finding 002,
/// per-peer roles P6-G03).
///
/// At least three distinct `host:port` endpoints must be supplied: a
/// repeated endpoint (the same host, case and a trailing dot aside, or the
/// same IP, an IPv4-mapped IPv6 address being its IPv4 one, on the same
/// port) is kept once, so two written senders are always two peers
/// (P6-X28, a1N F2). The list is walked in order — a later broadcast of the
/// SAME txid (the rebroadcast) starts behind the endpoints the previous one
/// walked, so it reaches other peers (P6-X28, a1F F5) — and each failed
/// open is skipped (one stderr line) until three peers are open — fewer
/// than three open is [`BroadcastError::NotEnoughOpen`] with the count, and
/// nothing is sent.
/// Every opened peer is relaying (`relay: true`) so any of them can supply
/// the echo — a non-relaying peer clears its tx-inv queue (Core
/// `net_processing.cpp:4540`) and could never echo, and the echo listener
/// is chosen randomly among them (`pick_listener`). The tx is written to
/// all of them (a failed write is skipped, one stderr line); at least one
/// successful write is required for the send to count as out, and a send
/// written to one sender only carries the one-peer note ([`SendNotes`],
/// P6-V40b).
///
/// All three written connections are read — one reader task per transport
/// feeding a shared channel. `read_frame` is not cancel-safe, so there is no
/// `select!` over it: each reader loops inside its own task, and the main
/// path `select!`s over the (cancel-safe) channel receive and the deadline.
/// Each observation is tagged with the peer's role (P6-G03, finding 040),
/// so no single peer decides the outcome:
/// - `Accepted` only for an `inv` of our txid from the **listener** (the
///   peer never written the tx); a sender's `inv` is ignored (logged) — it
///   got the tx from us, so it proves nothing.
/// - [`BroadcastError::Rejected`] only once **every** successfully written
///   sender (distinct endpoints) has sent a `reject` for our txid AND those
///   senders sit on at least two /16s (`subnet_key`, P6-X28 a1F F2 /
///   a1G F1): one vote per /16. The reason reported is a fee refusal only
///   when every reject was one (P6-X28 a1G F2: the GUI offers a higher fee
///   on a fee reason), else the first non-fee reason. A listener's reject,
///   or one for another hash, is ignored (logged once per peer). A
///   listener echo after a reject is still `Accepted`.
/// - A `REJECT_DUPLICATE` (0x12) reject from a written sender never counts
///   (P6-X28, a1G F2): that peer holds this tx or a competing spend, so the
///   send cannot be `Rejected` any more (its undo would free coins the
///   network may still spend); it ends `Accepted` on the echo or
///   Unconfirmed at the deadline, with that reason.
/// - One /16 never decides alone (P6-X01 finding 110, P6-X28): when every
///   written sender rejected and they share one /16 (one sender, or two on
///   one /16), the tx is written to one **second-opinion** peer from the
///   endpoints not used yet, on a /16 different from every opened peer's —
///   the senders', the listener's and a failed sender's
///   (`pick_second_opinion`). It is a written sender from then on, so its
///   reject makes the send `Rejected` (two /16s agree). No such peer or a
///   failed write is Unconfirmed with the reject reason, and with the
///   one-peer note when one sender took the write. A second-opinion peer
///   that took the write and did not answer in the budget is Unconfirmed
///   with the reject reason and NO one-peer note: two peers took the tx
///   (read from the write itself, not its later message, P6-X28 a1G F6).
/// - `islock` / `isdlock` frames are ignored: this path cannot verify a
///   quorum signature; the mempool watcher confirms locks later.
///
/// If the budget expires with no listener echo (one reject or none), the
/// outcome is `Unconfirmed`: the txid is flagged ([`SendNotes`]) and
/// returned `Ok` so the recording layer stores it like a success and
/// surfaces "waiting for confirmation" — never "failed"; a reject seen on
/// the way is one stderr line and rides the notes as the reason the user
/// is shown (P6-V40b).
///
/// `socks5` routes every open through the SOCKS5 proxy (PLAN §5.3 /
/// P4F-12): `None` connects direct; with a proxy set a refused tunnel is
/// a per-peer connect error, never a direct fallback — a send that
/// cannot use the proxy fails instead of leaking the user's IP.
pub async fn broadcast_tx(
    magic: [u8; 4],
    endpoints: &[(String, u16)],
    tx: &RawTx,
    socks5: Option<std::net::SocketAddr>,
) -> Result<Hash256, BroadcastError> {
    // P6-X28 (a1N F2): one connection per distinct endpoint.
    let mut list = distinct_endpoints(endpoints);
    if list.len() < 3 {
        return Err(BroadcastError::TooFewEndpoints { n: list.len() });
    }
    // P4F-12 (decision 2): with a proxy set, every open below goes
    // through it — a proxy failure is a connect error, never a direct
    // fallback (the send must not leak the user's IP "partially").
    let proxy = socks5.map(Proxy::Socks5).unwrap_or(Proxy::None);

    // The `tx` command payload: the raw tx's wire bytes (spec 10).
    let mut enc = Encoder::new();
    tx.encode(&mut enc).map_err(|e| BroadcastError::Encode {
        reason: e.to_string(),
    })?;
    let payload = enc.finish();
    let tx_cmd = Command::new("tx").map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let frame = Frame::new(magic, tx_cmd, payload).map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let txid = tx.txid();

    // P6-X28 (a1F F5): a rebroadcast of this txid starts behind the
    // previous walk (the first send starts at the top: the best peers).
    let start = walk_start(&txid, list.len());
    list.rotate_left(start);

    // P6-X119: open the three peers ahead of the slow ones (not one dead peer
    // after the other), so a payment reaches a live peer fast. Every opened
    // peer is relaying (relay: true) so any of them can serve as the random
    // echo listener — a non-relaying peer could never echo (see `open`).
    let opened = open_ahead(magic, &list, 3, proxy).await;
    let ok_idx: Vec<usize> = opened.ok.iter().map(|(i, _)| *i).collect();
    // P6-X119: the next walk starts behind the LAST endpoint used (max index
    // of the three + 1); when fewer than three opened, the whole list was
    // walked (as before).
    let walked = if ok_idx.len() == 3 {
        ok_idx.last().copied().map_or(list.len(), |i| i + 1)
    } else {
        list.len()
    };
    remember_walk(txid, (start + walked) % list.len());
    if ok_idx.len() < 3 {
        return Err(BroadcastError::NotEnoughOpen { n: ok_idx.len() });
    }
    let mut peers: Vec<(Endpoint, Transport)> = Vec::with_capacity(opened.ok.len());
    for (i, t) in opened.ok {
        peers.push((list[i].clone(), t));
    }
    // P6-X01 (finding 110) / P6-X119: the endpoints neither used nor failed
    // are the only source of a second-opinion peer — the never-started ones
    // first (list order), then those whose open was cut off. It is opened
    // through the same proxy.
    let second = SecondOpinion {
        magic,
        proxy,
        rest: second_opinion_rest(&list, &ok_idx, &opened.failed, opened.started),
        #[cfg(test)]
        announce_delay: Duration::ZERO,
    };
    send_and_watch(peers, &frame, txid, pick_listener, second).await
}

/// How long the first peer of a one-peer-first send
/// ([`broadcast_one_first`]) gets to refuse the tx before the other peers
/// hear of it (asset-create spec Q4: "~10 s").
pub const FIRST_PEER_WAIT: Duration = Duration::from_secs(10);

/// One peer first (asset-create spec Q4 and 3.2 step 5, P6-AS4): an asset
/// create goes to ONE peer, and to the others only when that peer has not
/// refused it within [`FIRST_PEER_WAIT`]. A taken name (`bad-assets-dup-name`)
/// is a DoS-100 refusal: each peer that gets the tx drops this wallet for a
/// day, so a refused create costs one peer, not every peer.
///
/// - The endpoint list (distinct, at least three) is walked in order until
///   one peer opens; a dead peer is skipped (one stderr line). A rebroadcast
///   of the same txid starts behind the previous walk (like [`broadcast_tx`]).
///   None opens: [`BroadcastError::NotEnoughOpen`], nothing sent. A failed
///   write: [`BroadcastError::Send`].
/// - Before that write one of the peers after it is opened to listen
///   (P6-AS6, A4 review C10; another /16 first, walked for at most
///   [`CONNECT_TIMEOUT`]) and is never sent the tx. A listener opened only
///   after the first peer's head start may hold the tx already; it then
///   never announces it. Its `inv` of our txid ends the send `Ok` at once,
///   with no relay, when it is independent evidence — on another /16 than
///   the first peer (in regtest every peer is one /16, so the shortcut stays).
/// - That first peer is read for [`FIRST_PEER_WAIT`], three times that with
///   a listener (Core announces to us after a random 5 s on average, per
///   hop); the wait falls back to one time the instant the listener's
///   connection dies. When the listener's `inv` and a refusal are ready
///   together the `inv` is polled first (the tie is [`broadcast_tx`]'s). A
///   reject of our txid with any code but [`REJECT_DUPLICATE`] is
///   [`BroadcastError::Rejected`] at once, and no other peer gets the tx.
///   A 0x12 reject (the peer holds this tx, or the same name is in its
///   mempool) is not a refusal; it ends the wait like silence or a dropped
///   connection, which keeps listening for the rest of the wait.
/// - Then the tx is relayed to the endpoints after that peer: through
///   [`broadcast_tx`] when three or more remain and enough of them open,
///   otherwise directly to each. A relay `Rejected` undoes the send only when
///   the first peer was silent AND [`broadcast_tx`]'s two-network vote says
///   the name is taken. After a 0x12 or the listener's `inv`, for one peer's
///   word, or for any other reason (a full mempool is a fee reject, and
///   another peer may hold the tx) it is `Ok`, flagged unconfirmed with the
///   reason: never "nothing was spent" while the create may still be mined.
pub async fn broadcast_one_first(
    magic: [u8; 4],
    endpoints: &[(String, u16)],
    tx: &RawTx,
    socks5: Option<std::net::SocketAddr>,
) -> Result<Hash256, BroadcastError> {
    one_first_with(magic, endpoints, tx, socks5, FIRST_PEER_WAIT).await
}

/// [`broadcast_one_first`] with the first peer's wait as a parameter
/// (tests shorten it).
async fn one_first_with(
    magic: [u8; 4],
    endpoints: &[(String, u16)],
    tx: &RawTx,
    socks5: Option<std::net::SocketAddr>,
    wait: Duration,
) -> Result<Hash256, BroadcastError> {
    let mut list = distinct_endpoints(endpoints);
    if list.len() < 3 {
        return Err(BroadcastError::TooFewEndpoints { n: list.len() });
    }
    let proxy = socks5.map(Proxy::Socks5).unwrap_or(Proxy::None);
    let mut enc = Encoder::new();
    tx.encode(&mut enc).map_err(|e| BroadcastError::Encode {
        reason: e.to_string(),
    })?;
    let tx_cmd = Command::new("tx").map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let frame = Frame::new(magic, tx_cmd, enc.finish()).map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let txid = tx.txid();

    // P6-AS4-f1 (AS6-A2): a rebroadcast of this txid starts its walk behind
    // the previous one (like [`broadcast_tx`]): the first send opens the top
    // of the list, the next opens further along. A separate walk memory from
    // [`broadcast_tx`]'s, so the relay's own rotation is untouched.
    let start = one_first_walk_start(&txid, list.len());
    list.rotate_left(start);
    // P6-X119: ONE peer at first; the next is tried only when that open
    // fails or after [`OPEN_AHEAD`] — a silent peer in front costs ~1.5 s,
    // not its whole handshake budget, before the first live peer is opened.
    let opened = open_ahead(magic, &list, 1, proxy).await;
    let Some((at, mut t)) = opened.ok.into_iter().next() else {
        return Err(BroadcastError::NotEnoughOpen { n: 0 });
    };
    remember_one_first_walk(txid, (start + at + 1) % list.len());
    let who = list[at].to_string();
    let mut ear = open_ear(magic, &list[at], &list[at + 1..], proxy).await;
    match tokio::time::timeout(BROADCAST_TIMEOUT, t.write_frame(&frame)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            return Err(BroadcastError::Send {
                endpoint: who,
                reason: e.to_string(),
            });
        }
        Err(_) => {
            return Err(BroadcastError::Send {
                endpoint: who,
                reason: "write timed out".into(),
            });
        }
    }
    // P6-AS4-f1: the wait is three times the refusal wait with a listener
    // that can end the send (its
    // head start may already hold the tx) and one time without. `base_wait` is
    // the 1x the send falls back to when the listener dies mid-wait (AS6-C3).
    let wait_start = tokio::time::Instant::now();
    let base_wait = wait;
    // P6-AS4-f1 (AS6-A1): the listener's echo ends the send without a relay
    // only when it is independent evidence — on another /16 than the first
    // peer. A same-/16 listener is not independent outside regtest (the e2e
    // keeps the shortcut, where every peer is one /16).
    let ear_independent = ear.as_ref().is_some_and(|(_, e)| {
        magic == rl_primitives::network::Params::REGTEST.magic
            || subnet_key(&list[at].host) != subnet_key(&e.host)
    });
    let wait = if ear_independent { wait * 3 } else { wait };
    // The deadline shared by the listener wait and the "first peer closed"
    // keep-listening below (AS6-C2).
    let deadline = wait_start + wait;
    // The listener's connection ending during the wait (AS6-C3): the 3x head
    // start is gone, fall back to the 1x refusal wait.
    let (ear_dead_tx, mut ear_dead_rx) = tokio::sync::watch::channel(false);
    let heard_signal = ear_dead_tx.clone();
    let mut held = false;
    let has_ear = ear.is_some();
    // `read_frame` is not cancel-safe: whichever branch ends the wait, both
    // transports are dropped after it, never read again.
    let refused = async {
        while let Ok(raw) = t.read_frame().await {
            if let Obs::Rejected { code, reason } = classify(&raw, &txid) {
                return Some((code, reason));
            }
        }
        // P6-AS4-f1 (AS6-C2): the first peer closed (`None`): keep listening
        // for the rest of the wait (the listener may still announce) instead
        // of relaying at once. With no listener there is nothing to wait for.
        if has_ear {
            tokio::time::sleep_until(deadline).await;
        }
        None
    };
    let heard = async {
        if let Some((ear_t, _)) = ear.as_mut() {
            while let Ok(raw) = ear_t.read_frame().await {
                if matches!(classify(&raw, &txid), Obs::Echo) {
                    return;
                }
            }
            // The listener's connection ended: signal the sleep arm to fall
            // back to the 1x refusal wait (AS6-C3).
            let _ = heard_signal.send(true);
        }
        std::future::pending().await
    };
    // P6-AS4-f1 (AS6-C2): the tie rule is `broadcast_tx`'s — when the
    // listener's `inv` and a refusal are ready at once, the `inv` is polled
    // first (it wins the tie): the network already has the tx.
    tokio::select! {
        biased;
        () = heard => {
            if ear_independent {
                return Ok(txid);
            }
            // Not independent, but another peer does hold the tx.
            held = true;
        }
        r = refused => match r {
            Some((REJECT_DUPLICATE, reason)) => {
                held = true;
                eprintln!("rl-spv broadcast: first peer {who} already holds the tx ({reason})");
            }
            Some((code, reason)) => {
                return Err(BroadcastError::Rejected {
                    endpoint: who,
                    reason,
                    fee: code == REJECT_INSUFFICIENTFEE,
                });
            }
            None => {}
        },
        () = async {
            // The full wait, shortened to the 1x refusal wait the instant the
            // listener dies (AS6-C3): new deadline = max(T, start + 1x).
            let mut dl = deadline;
            loop {
                tokio::select! {
                    _ = ear_dead_rx.changed() => {
                        if *ear_dead_rx.borrow_and_update() {
                            let t = tokio::time::Instant::now();
                            dl = dl.min(t.max(wait_start + base_wait));
                        }
                    }
                    _ = tokio::time::sleep_until(dl) => break,
                }
            }
        } => {}
    }
    drop((t, ear));
    // P6-AS4-f1 (A4 C3): relay over every endpoint after the first peer,
    // however many remain or still open. Too few for [`broadcast_tx`] (which
    // then wrote to nobody) is never turned into a refusal.
    let rest: Vec<(String, u16)> = list[at + 1..]
        .iter()
        .map(|ep| (ep.host.clone(), ep.port))
        .collect();
    // `voted`: the refusal below is [`broadcast_tx`]'s two-network vote.
    let mut voted = rest.len() >= 3;
    let mut relay = if voted {
        broadcast_tx(magic, &rest, tx, socks5).await
    } else {
        relay_direct(magic, &rest, &frame, txid, proxy).await
    };
    match relay {
        // Not one of them opens: no second walk over the same dead peers.
        Err(BroadcastError::NotEnoughOpen { n: 0 }) => {
            note(txid, |n| n.unconfirmed = true);
            return Ok(txid);
        }
        Err(BroadcastError::NotEnoughOpen { .. }) => {
            voted = false;
            relay = relay_direct(magic, &rest, &frame, txid, proxy).await;
        }
        _ => {}
    }
    match relay {
        Ok(h) => Ok(h),
        Err(BroadcastError::Rejected {
            endpoint,
            reason,
            fee,
        }) => {
            // P6-AS4-f1 (A4 C2): once any peer holds the tx it may be mined,
            // so the relay's refusal never undoes it. With a silent first
            // peer (Core answers an accepted tx with silence) a refusal undoes
            // only when two networks say the name is taken: Core reads
            // confirmed assets there, after the inputs check, so our own
            // create cannot be the one that took it. Any other reason depends
            // on the peer's own state.
            let undo = !held && voted && reason.contains(TAKEN_NAME);
            if undo {
                Err(BroadcastError::Rejected {
                    endpoint,
                    reason,
                    fee,
                })
            } else {
                eprintln!(
                    "rl-spv broadcast: the relay refused ({reason}) but the send may still be mined; unconfirmed"
                );
                note(txid, |n| {
                    n.unconfirmed = true;
                    n.reject_reason = Some(reason.clone());
                });
                Ok(txid)
            }
        }
        Err(e) => {
            eprintln!("rl-spv broadcast: relay after the first peer {who}: {e}");
            note(txid, |n| {
                n.unconfirmed = true;
                n.one_peer = true;
            });
            Ok(txid)
        }
    }
}

/// Core's reject reason for a create whose name another asset already has.
const TAKEN_NAME: &str = "bad-assets-dup-name";

/// The relay of a one-peer-first send when fewer than three peers remain, or
/// open, after the first (P6-AS4-f1, A4 C3): deliver to every remaining
/// endpoint, however many. A dead peer is skipped (one stderr line). A taken
/// name ends it (each further peer would drop us for a day); any other reject
/// of our txid but a 0x12 is returned after the last peer. `Ok` when nothing
/// refused, flagged unconfirmed: nobody announced the tx here.
async fn relay_direct(
    magic: [u8; 4],
    rest: &[(String, u16)],
    frame: &Frame,
    txid: Hash256,
    proxy: Proxy,
) -> Result<Hash256, BroadcastError> {
    let mut refused = None;
    for (host, port) in rest {
        let ep = Endpoint::new(host.clone(), *port);
        let mut t = match open(magic, &ep, true, proxy).await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("rl-spv broadcast: skipping relay to {ep}: {e}");
                continue;
            }
        };
        match tokio::time::timeout(BROADCAST_TIMEOUT, t.write_frame(frame)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                eprintln!("rl-spv broadcast: relay write to {ep} failed: {e}");
                continue;
            }
            Err(_) => {
                eprintln!("rl-spv broadcast: relay write to {ep} timed out");
                continue;
            }
        }
        // A brief read for an immediate reject of our txid. Loop over frames
        // for a short budget: the handshake's trailing `verack` lands first and
        // must be skipped before the reject (a single read would miss it).
        // `read_frame` is not cancel-safe, so a stalled read ends the loop.
        let budget = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let remaining = budget.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, t.read_frame()).await {
                Ok(Ok(raw)) => {
                    if let Obs::Rejected { code, reason } = classify(&raw, &txid) {
                        if code != REJECT_DUPLICATE {
                            let taken = reason.contains(TAKEN_NAME);
                            let e = BroadcastError::Rejected {
                                endpoint: ep.to_string(),
                                reason,
                                fee: code == REJECT_INSUFFICIENTFEE,
                            };
                            if taken {
                                return Err(e);
                            }
                            refused = Some(e);
                        }
                        break;
                    }
                }
                _ => break,
            }
        }
    }
    if let Some(e) = refused {
        return Err(e);
    }
    note(txid, |n| n.unconfirmed = true);
    Ok(txid)
}

/// The listener of a one-peer-first send: the first of `rest` that opens
/// within [`CONNECT_TIMEOUT`] for the whole walk, the peers on another /16
/// than `first` before those on its own. Returns the opened transport and the
/// endpoint (its /16 decides whether its echo is independent evidence,
/// P6-AS4-f1 A1). `None`: the send goes on without.
async fn open_ear(
    magic: [u8; 4],
    first: &Endpoint,
    rest: &[Endpoint],
    proxy: Proxy,
) -> Option<(Transport, Endpoint)> {
    let net = subnet_key(&first.host);
    let mut rest: Vec<&Endpoint> = rest.iter().collect();
    rest.sort_by_key(|ep| subnet_key(&ep.host) == net);
    let owned: Vec<Endpoint> = rest.into_iter().map(|ep| (*ep).clone()).collect();
    // P6-X119: open the ears ahead of the slow ones too (want 1 — one at
    // first, the next on a failure or after [`OPEN_AHEAD`]), still bounded by
    // [`CONNECT_TIMEOUT`] for the whole walk.
    let opened = tokio::time::timeout(CONNECT_TIMEOUT, open_ahead(magic, &owned, 1, proxy))
        .await
        .ok()?;
    opened
        .ok
        .into_iter()
        .next()
        .map(|(i, t)| (t, owned[i].clone()))
}

/// `endpoints` with every repeat dropped, first occurrence kept, in order
/// (P6-X28, a1N F2): a repeat is the same [`endpoint_key`].
fn distinct_endpoints(endpoints: &[(String, u16)]) -> Vec<Endpoint> {
    let mut seen = HashSet::with_capacity(endpoints.len());
    endpoints
        .iter()
        .filter(|(host, port)| seen.insert(endpoint_key(host, *port)))
        .map(|(host, port)| Endpoint::new(host.clone(), *port))
        .collect()
}

/// One peer's identity for the dedupe (P6-X28, a1N F2): the canonical IP
/// ([`host_ip`]) or the canonical hostname ([`host_name`]), and the port.
/// Hostnames are not resolved: two names for one peer stay two endpoints.
fn endpoint_key(host: &str, port: u16) -> (String, u16) {
    let host = host_ip(host).map_or_else(|| host_name(host), |ip| ip.to_string());
    (host, port)
}

/// Where the next broadcast of a txid starts its walk (P6-X28, a1F F5):
/// the index behind the last walk's final endpoint. A process-global like
/// [`SEND_NOTES`] (the rebroadcast calls [`broadcast_tx`] afresh); bounded
/// by [`WALK_MEMORY`] (cleared when full: a forgotten txid starts at the
/// top again, as a first send does).
static WALK_START: std::sync::LazyLock<std::sync::Mutex<HashMap<Hash256, usize>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// The most txids [`WALK_START`] remembers.
const WALK_MEMORY: usize = 1024;

/// The walk start for `txid` over a list of `n` distinct endpoints (0 for a
/// first send).
fn walk_start(txid: &Hash256, n: usize) -> usize {
    WALK_START
        .lock()
        .ok()
        .and_then(|m| m.get(txid).copied())
        .map_or(0, |s| s % n.max(1))
}

/// Remember where the next broadcast of `txid` starts.
fn remember_walk(txid: Hash256, next: usize) {
    if let Ok(mut m) = WALK_START.lock() {
        if m.len() >= WALK_MEMORY && !m.contains_key(&txid) {
            m.clear();
        }
        m.insert(txid, next);
    }
}

/// Where the next one-peer-first send of a txid opens its first peer
/// (P6-AS4-f1 AS6-A2). A SEPARATE map from [`WALK_START`]: the relay calls
/// [`broadcast_tx`], which reads and writes [`WALK_START`] itself — sharing
/// one map would double-rotate the relay's own walk.
static ONE_FIRST_WALK_START: std::sync::LazyLock<std::sync::Mutex<HashMap<Hash256, usize>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// The one-peer-first walk start for `txid` over `n` distinct endpoints (0
/// for a first send).
fn one_first_walk_start(txid: &Hash256, n: usize) -> usize {
    ONE_FIRST_WALK_START
        .lock()
        .ok()
        .and_then(|m| m.get(txid).copied())
        .map_or(0, |s| s % n.max(1))
}

/// Remember where the next one-peer-first send of `txid` opens its first peer.
fn remember_one_first_walk(txid: Hash256, next: usize) {
    if let Ok(mut m) = ONE_FIRST_WALK_START.lock() {
        if m.len() >= WALK_MEMORY && !m.contains_key(&txid) {
            m.clear();
        }
        m.insert(txid, next);
    }
}

/// What a second opinion needs (P6-X01, finding 110): how to open a peer,
/// and the endpoints [`broadcast_tx`] was given and has not used, in order.
struct SecondOpinion {
    magic: [u8; 4],
    proxy: Proxy,
    rest: Vec<Endpoint>,
    /// Tests only: hold [`Msg::SecondWritten`] back this long after the
    /// write completed (the deadline-between-the-two case, P6-X28 a1G F6).
    #[cfg(test)]
    announce_delay: Duration,
}

/// What reaches the coordinator of one send.
enum Msg {
    /// A frame a peer sent, classified, with the peer's role and endpoint.
    Peer(Obs, Role, String),
    /// The second-opinion peer (this endpoint, on this [`subnet_key`]) took
    /// the write: it is a written sender from now on.
    SecondWritten(String, String),
    /// No second opinion: no eligible peer opened, or its write failed.
    SecondNone,
}

/// Read `t` until it drops or the coordinator is gone, feeding each frame
/// (classified against `txid`) to `out` under `role`. `read_frame` is not
/// cancel-safe, so this loop owns the transport inside its own task.
async fn read_into(
    mut t: Transport,
    role: Role,
    who: String,
    txid: Hash256,
    out: tokio::sync::mpsc::Sender<Msg>,
) {
    loop {
        let raw = match t.read_frame().await {
            Ok(r) => r,
            Err(_) => break, // reader-side drop: stop feeding
        };
        let obs = classify(&raw, &txid);
        if out.send(Msg::Peer(obs, role, who.clone())).await.is_err() {
            break; // coordinator finished (accepted / rejected)
        }
    }
}

/// The second opinion (P6-X01, finding 110): open the first eligible peer
/// of `so.rest` ([`pick_second_opinion`]; a dead one is skipped, one stderr
/// line, and the next eligible one is tried), write it the tx once, and
/// read it as a written sender. Exactly one peer is written at most. The
/// coordinator's deadline bounds this task (it is aborted on return).
/// `taken` is every opened peer's /16 (P6-X28, a1N Q1 point 3); `took` is
/// set the moment the write completes (P6-X28, a1G F6).
async fn second_opinion(
    so: SecondOpinion,
    taken: Vec<String>,
    frame: Frame,
    txid: Hash256,
    out: tokio::sync::mpsc::Sender<Msg>,
    took: Arc<AtomicBool>,
) {
    let mut rest = so.rest.as_slice();
    let mut opened = None;
    while let Some(i) = pick_second_opinion(rest, &taken) {
        let ep = rest[i].clone();
        rest = &rest[i + 1..];
        match open(so.magic, &ep, true, so.proxy).await {
            Ok(t) => {
                opened = Some((ep, t));
                break;
            }
            Err(e) => eprintln!("rl-spv broadcast: skipping second-opinion peer {ep}: {e}"),
        }
    }
    let Some((ep, mut t)) = opened else {
        let _ = out.send(Msg::SecondNone).await;
        return;
    };
    match tokio::time::timeout(BROADCAST_TIMEOUT, t.write_frame(&frame)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            eprintln!("rl-spv broadcast: write to second-opinion peer {ep}: {e}");
            let _ = out.send(Msg::SecondNone).await;
            return;
        }
        Err(_) => {
            eprintln!("rl-spv broadcast: write timeout to second-opinion peer {ep}");
            let _ = out.send(Msg::SecondNone).await;
            return;
        }
    }
    // P6-X28 (a1G F6): the write completed. The coordinator's one-peer
    // note reads this flag, so a deadline that fires before the message
    // below arrives cannot claim "sent to one peer only".
    took.store(true, Ordering::SeqCst);
    let who = ep.to_string();
    eprintln!("rl-spv broadcast: second-opinion peer {who} written");
    #[cfg(test)]
    tokio::time::sleep(so.announce_delay).await;
    if out
        .send(Msg::SecondWritten(who.clone(), subnet_key(&ep.host)))
        .await
        .is_err()
    {
        return;
    }
    read_into(t, Role::Sender, who, txid, out).await;
}

/// The send after the opens: pick the listener (`pick`, which tests fix),
/// write the senders, and read every connection until an outcome (P6-G03).
async fn send_and_watch(
    mut peers: Vec<(Endpoint, Transport)>,
    frame: &Frame,
    txid: Hash256,
    pick: fn(&[Endpoint]) -> usize,
    second: SecondOpinion,
) -> Result<Hash256, BroadcastError> {
    // The echo listener is picked at random among the open peers,
    // preferring a /16 different from the senders (a diversity measure).
    // Crucially it is NOT written the tx: it must learn it from the network
    // (relayed by the senders) and re-announce it back as an independent
    // `inv` echo. A node does not re-inv a tx it just received directly from
    // you, so writing the listener would suppress that echo and the wait
    // would run the whole budget to the Unconfirmed path.
    let eps: Vec<Endpoint> = peers.iter().map(|(ep, _)| ep.clone()).collect();
    let listener_idx = pick(&eps);
    let listener_ep = eps[listener_idx].clone();
    eprintln!(
        "rl-spv broadcast: echo listener {listener_ep} (senders: other {}, reading all {})",
        peers.len() - 1,
        peers.len()
    );

    // Write the tx to every sender (all open peers except the listener). A
    // failed write is noted (one stderr line) so a flaky peer does not sink
    // the send; at least one sender must accept it for the send to count as
    // "out". The listener stays unwritten (see above).
    let mut roles = vec![Role::Listener; peers.len()];
    for (i, (ep, t)) in peers.iter_mut().enumerate() {
        if i == listener_idx {
            continue;
        }
        let w = tokio::time::timeout(BROADCAST_TIMEOUT, t.write_frame(frame)).await;
        roles[i] = Role::Unwritten;
        match &w {
            Ok(Ok(())) => roles[i] = Role::Sender,
            Ok(Err(e)) => eprintln!("rl-spv broadcast: write to {ep}: {e}"),
            Err(_) => eprintln!("rl-spv broadcast: write timeout to {ep}"),
        }
    }
    // P6-G03: a reject ends the send only once every written sender
    // (distinct endpoints, each with its /16) has rejected our txid. A
    // second-opinion peer joins this map when it takes the write (P6-X01).
    // P6-X28 (a1N F2): the write count and the one-peer note read this one
    // map, so they cannot disagree.
    let mut written: HashMap<String, String> = peers
        .iter()
        .zip(&roles)
        .filter(|(_, r)| **r == Role::Sender)
        .map(|((ep, _), _)| (ep.to_string(), subnet_key(&ep.host)))
        .collect();
    if written.is_empty() {
        return Err(BroadcastError::Send {
            endpoint: peers[0].0.to_string(),
            reason: "no sender accepted the tx".into(),
        });
    }
    // P6-X28 (a1N Q1 point 3): every opened peer's /16 — the senders', the
    // listener's and a failed sender's — is barred for the second opinion.
    let taken: Vec<String> = eps.iter().map(|ep| subnet_key(&ep.host)).collect();
    // P6-X28 (a1G F6): set by the second-opinion task the moment its write
    // completes, before its `SecondWritten` reaches this loop.
    let second_took = Arc::new(AtomicBool::new(false));
    // P6-V40b (finding 040): one sender took the write. The send is out,
    // but never as a silent success: the notes say "sent to one peer only"
    // on every `Ok` below. Not once a second-opinion peer took the write.
    let one_peer = |written: &HashMap<String, String>| {
        written.len() == 1 && !second_took.load(Ordering::SeqCst)
    };

    // Read every opened connection: one reader task per transport feeding a
    // shared channel, each observation tagged with the peer's role and
    // endpoint (P6-G03). `read_frame` is not cancel-safe, so each reader
    // loops inside its own task and the main path `select!`s over the
    // (cancel-safe) channel receive and the deadline.
    let (obs_tx, mut obs_rx) = tokio::sync::mpsc::channel::<Msg>(16);
    // P6-F002-R note 2: every return path below aborts the readers (and the
    // second-opinion task), so no connection outlives the send (see
    // [`AbortOnDrop`]).
    let mut readers = AbortOnDrop(Vec::with_capacity(peers.len() + 1));
    for ((ep, t), role) in peers.into_iter().zip(roles) {
        readers.0.push(tokio::spawn(read_into(
            t,
            role,
            ep.to_string(),
            txid,
            obs_tx.clone(),
        )));
    }
    // P6-X01 (finding 110): the second opinion is asked at most once; it
    // needs a sender of its own, so both are kept until then. Only a send
    // whose rejects all came from one /16 asks (P6-X28).
    let mut second = Some((second, obs_tx));

    // Wait for an outcome or the budget (P6-G03):
    // - the listener's `inv` echo of our txid → Accepted (even after a
    //   sender's reject); a sender's `inv` is not independent → ignored;
    // - every written sender rejected, on at least two /16s → Rejected
    //   (`reported_reject`: a fee refusal only when every reject carried
    //   the fee code, P6-X83);
    //   a listener's or unwritten peer's reject is ignored. Rejects from
    //   ONE /16 (one sender, or two on one /16) are not proof: one
    //   second-opinion peer on another /16 is written, and only its reject
    //   too makes it Rejected; without that peer the send is Unconfirmed at
    //   once, with the reason (P6-X01 finding 110, P6-X28);
    // - a written sender's 0x12 reject → never Rejected (P6-X28): wait for
    //   the echo or the deadline;
    // - the deadline → Unconfirmed, with the first reject reason (if any)
    //   on stderr.
    let deadline = tokio::time::Instant::now() + BROADCAST_TIMEOUT;
    // One vote per written endpoint, in arrival order (P6-X28).
    let mut votes: Vec<Vote> = Vec::new();
    let mut first_reject: Option<(String, String)> = None;
    // A written sender sent 0x12: the send can no longer be `Rejected`.
    let mut held = false;
    // Peers whose ignored frame was logged (once per peer per send): a
    // non-sender's reject, or a sender's inv of our txid (P6-X83).
    let mut logged: HashSet<String> = HashSet::new();
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                if let Some((endpoint, reason)) = &first_reject {
                    eprintln!(
                        "rl-spv broadcast: {endpoint} rejected the tx ({reason}); no echo yet, unconfirmed"
                    );
                }
                // P6-V40b: the reject reason reaches the user as a warning
                // (not a failure), beside the one-peer note. P6-X01-R: the
                // note counts the peers that took the write, so a silent
                // second-opinion peer (written) ends it — "sent to one peer
                // only" would be false then.
                let one = one_peer(&written);
                note(txid, |n| {
                    n.unconfirmed = true;
                    n.one_peer = one;
                    n.reject_reason = first_reject.map(|(_, reason)| reason);
                });
                return Ok(txid);
            }
            Some(msg) = obs_rx.recv() => match msg {
                Msg::Peer(Obs::Echo, Role::Listener, _) => {
                    // One written sender only (no second-opinion peer took
                    // the write): the one-peer note (P6-V40b).
                    if one_peer(&written) {
                        mark_one_peer(txid);
                    }
                    return Ok(txid);
                }
                Msg::Peer(Obs::Echo, _, endpoint) => {
                    // P6-X83 (a1 Fable F3): a peer that streams inv frames
                    // for our txid logs one line per send, not one per frame.
                    if logged.insert(endpoint.clone()) {
                        log_sender_inv(txid, &endpoint);
                    }
                }
                Msg::Peer(Obs::Rejected { code, reason }, Role::Sender, endpoint) => {
                    if votes.iter().any(|v| v.endpoint == endpoint) {
                        continue; // one vote per peer
                    }
                    if first_reject.is_none() {
                        first_reject = Some((endpoint.clone(), reason.clone()));
                    }
                    // P6-X28 (a1G F2, Q1): 0x12 says this peer holds the tx
                    // or a competing spend. `Rejected` makes the wallet undo
                    // the send and free its coins, which the network may
                    // still spend: never after a 0x12.
                    if code == REJECT_DUPLICATE && !held {
                        held = true;
                        eprintln!(
                            "rl-spv broadcast: {endpoint} already holds this tx or a competing spend ({reason}); the send is not refused"
                        );
                    }
                    votes.push(Vote { endpoint, code, reason });
                    if held || !written.keys().all(|ep| votes.iter().any(|v| &v.endpoint == ep)) {
                        continue;
                    }
                    // P6-X28 (a1F F2, a1G F1): rejects from two /16s agree.
                    let subnets: HashSet<&str> = votes
                        .iter()
                        .filter_map(|v| written.get(&v.endpoint))
                        .map(String::as_str)
                        .collect();
                    let refused = (subnets.len() >= 2).then(|| reported_reject(&votes)).flatten();
                    if let Some((v, fee)) = refused {
                        return Err(BroadcastError::Rejected {
                            endpoint: v.endpoint.clone(),
                            reason: v.reason.clone(),
                            fee,
                        });
                    }
                    let Some((endpoint, reason)) = first_reject.clone() else {
                        continue;
                    };
                    // P6-X01 (closing-review finding 110, the owner, 11-25),
                    // P6-X28: rejects from ONE /16 prove nothing — that
                    // peer (or that operator's pair) may be dishonest or out
                    // of step and relay the tx itself. `Rejected` makes the
                    // wallet undo its record of the send and free the coins,
                    // so one /16 must never decide it. One second-opinion
                    // peer on a /16 no opened peer uses is written (once);
                    // with no such peer the send ends at once as
                    // Unconfirmed: it stays recorded, its coins stay held,
                    // and the user reads the reject reason and "may still go
                    // through".
                    let Some((so, out)) = second.take() else {
                        continue; // already asked: its answer is awaited
                    };
                    if pick_second_opinion(&so.rest, &taken).is_none() {
                        eprintln!(
                            "rl-spv broadcast: the written senders' rejects ({endpoint}: {reason}) all came from one subnet; no peer on another subnet for a second opinion, unconfirmed"
                        );
                        return Ok(lone_reject_unconfirmed(txid, reason, one_peer(&written)));
                    }
                    eprintln!(
                        "rl-spv broadcast: the written senders' rejects ({endpoint}: {reason}) all came from one subnet; asking a second-opinion peer"
                    );
                    readers.0.push(tokio::spawn(second_opinion(
                        so,
                        taken.clone(),
                        frame.clone(),
                        txid,
                        out,
                        Arc::clone(&second_took),
                    )));
                }
                Msg::Peer(Obs::Rejected { reason, .. }, _, endpoint) => {
                    if logged.insert(endpoint.clone()) {
                        eprintln!("rl-spv broadcast: ignoring reject from non-sender {endpoint}: {reason}");
                    }
                }
                Msg::Peer(Obs::Ignored, _, _) => {}
                Msg::SecondWritten(endpoint, subnet) => {
                    written.insert(endpoint, subnet);
                }
                Msg::SecondNone => {
                    // No peer on another subnet opened, or its write
                    // failed: the rejects stay one /16's word.
                    if let Some((endpoint, reason)) = first_reject.clone() {
                        eprintln!(
                            "rl-spv broadcast: no second opinion on {endpoint}'s reject ({reason}); unconfirmed"
                        );
                        return Ok(lone_reject_unconfirmed(txid, reason, one_peer(&written)));
                    }
                }
            },
        }
    }
}

/// A written sender's reject of our txid (P6-X28): one per endpoint.
struct Vote {
    endpoint: String,
    code: u8,
    reason: String,
}

/// The reject a `Rejected` reports (P6-X28, a1G F2), and whether the
/// refusal was for the fee (P6-X83, a1 GPT part1 F4). The GUI offers a
/// higher fee for a fee refusal, so it is one only when EVERY vote carried
/// Core's fee code (0x42): then the first vote whose text names a fee
/// refusal (else the first vote). Otherwise the first vote with another
/// code — a fee bump cannot cure spent inputs — and `fee` is false whatever
/// its text says (a non-fee code whose text reads "mempool full" offers no
/// Priority re-send).
///
/// P6-AS4-f2: a taken name ([`TAKEN_NAME`]) undoes a create, so it is
/// reported only when every vote says it. Next to another reason that one is
/// reported: one network's word is no verdict.
fn reported_reject(votes: &[Vote]) -> Option<(&Vote, bool)> {
    let taken = |v: &&Vote| v.reason.contains(TAKEN_NAME);
    if votes.iter().any(|v| taken(&v))
        && let Some(v) = votes.iter().find(|v| !taken(v))
    {
        return Some((v, false));
    }
    if let Some(v) = votes.iter().find(|v| v.code != REJECT_INSUFFICIENTFEE) {
        return Some((v, false));
    }
    votes
        .iter()
        .find(|v| is_fee_reason(&v.reason))
        .or_else(|| votes.first())
        .map(|v| (v, true))
}

/// P6-X83 (a1 Fable F3): the "ignoring inv from sender" line, written once
/// per peer per send. Tests count the lines per txid.
fn log_sender_inv(txid: Hash256, endpoint: &str) {
    #[cfg(test)]
    if let Ok(mut m) = SENDER_INV_LOGS.lock() {
        *m.entry(txid).or_default() += 1;
    }
    #[cfg(not(test))]
    let _ = txid;
    eprintln!("rl-spv broadcast: ignoring inv from sender {endpoint} (not an independent echo)");
}

/// P6-X83: how many "ignoring inv from sender" lines each txid's sends
/// wrote (test support; keyed by txid, as parallel tests share it).
#[cfg(test)]
static SENDER_INV_LOGS: std::sync::LazyLock<std::sync::Mutex<HashMap<Hash256, usize>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// The outcome of rejects from one /16 that no second opinion settled
/// (P6-X01 finding 110, P6-X28): Unconfirmed, with the reject reason and
/// the one-peer note when one peer took the write. Returns `txid` for the
/// `Ok`.
fn lone_reject_unconfirmed(txid: Hash256, reason: String, one_peer: bool) -> Hash256 {
    note(txid, |n| {
        n.unconfirmed = true;
        n.one_peer = one_peer;
        n.reject_reason = Some(reason);
    });
    txid
}

/// A peer's part in one broadcast (P6-G03).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// The unwritten echo listener: only its `inv` counts as the echo.
    Listener,
    /// A sender written successfully: its reject counts toward Rejected.
    Sender,
    /// A sender whose write failed: neither its echo nor its reject counts.
    Unwritten,
}

/// Aborts the broadcast's reader tasks when it goes out of scope, on every
/// return path of [`broadcast_tx`] (P6-F002-R note 2). A reader parked in
/// `read_frame` on a quiet peer otherwise kept that connection open after
/// the send returned, and the long-lived GUI collected idle connections.
struct AbortOnDrop(Vec<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

/// A frame read from a peer, classified against our broadcast. What it
/// means depends on the peer's [`Role`] (P6-G03).
#[derive(Debug)]
enum Obs {
    /// A `reject` for our txid: the wire code (P6-X28) and the node-side
    /// reason, cleaned and capped ([`clean_reason`]).
    Rejected { code: u8, reason: String },
    /// An `inv` of our txid.
    Echo,
    /// Any other frame (another hash's reject, any `islock` / `isdlock`,
    /// ping, addr, …) — skip.
    Ignored,
}

/// Decode `raw` and classify it against `txid`. A decode failure is
/// `Ignored` — a stray or malformed frame from one peer must not sink a
/// send that is propagating through the others. Locks are `Ignored` too:
/// this path cannot verify a quorum signature, so the mempool watcher
/// confirms them later (P6-G03).
fn classify(raw: &[u8], txid: &Hash256) -> Obs {
    let Ok(f) = Frame::decode(raw) else {
        return Obs::Ignored;
    };
    match f.command.as_str() {
        "reject" => {
            let Ok(Payload::Reject(r)) = Payload::decode(&f.command, &f.payload) else {
                return Obs::Ignored;
            };
            if r.hash == Some(*txid) {
                // P6-X28 (a1F F4 / a1G F5): cleaned and capped once, here.
                Obs::Rejected {
                    code: r.code,
                    reason: clean_chars(
                        r.message
                            .chars()
                            .chain(": ".chars())
                            .chain(r.reason.chars()),
                    ),
                }
            } else {
                Obs::Ignored
            }
        }
        "inv" => {
            let Ok(Payload::Inv(invs)) = Payload::decode(&f.command, &f.payload) else {
                return Obs::Ignored;
            };
            if invs
                .iter()
                .any(|i| i.inv_type == InvType::Tx && i.hash == *txid)
            {
                Obs::Echo
            } else {
                Obs::Ignored
            }
        }
        _ => Obs::Ignored,
    }
}

/// The subnet key of an endpoint host (P6-X28, a1N F1): the first 16 bits
/// of an IPv4 address (an IPv4-mapped IPv6 address is its IPv4 one), the
/// first 32 bits of an IPv6 address (one provider's allocation; a /16 of
/// IPv6 holds whole regions), or the canonical hostname — its own subnet,
/// not resolved — for a non-IP host.
fn subnet_key(host: &str) -> String {
    match host_ip(host) {
        Some(IpAddr::V4(v4)) => {
            let o = v4.octets();
            format!("{:02x}{:02x}", o[0], o[1])
        }
        Some(IpAddr::V6(v6)) => {
            let s = v6.segments();
            format!("{:04x}:{:04x}", s[0], s[1])
        }
        None => format!("host:{}", host_name(host)),
    }
}

/// The IP of an IP-literal host (brackets allowed), an IPv4-mapped IPv6
/// address unwrapped to its IPv4 one (P6-X28, a1N F1); `None` for a name.
fn host_ip(host: &str) -> Option<IpAddr> {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    match bare.parse::<IpAddr>().ok()? {
        IpAddr::V6(v6) => Some(v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4)),
        v4 => Some(v4),
    }
}

/// A hostname as one name (P6-X28, a1N F1): DNS names are case-blind and a
/// trailing dot names the same host.
fn host_name(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// Pick the echo listener among the open peers. When exactly one peer sits
/// on a /16 different from the other two (which share a /16), it is chosen
/// — a diverse echo avoids sharing a partition with the senders. Otherwise
/// the pick is random. Returns an index in `0..endpoints.len()`.
fn pick_listener(endpoints: &[Endpoint]) -> usize {
    let n = endpoints.len();
    debug_assert!(n > 0);
    if n == 3 {
        let keys = [
            subnet_key(&endpoints[0].host),
            subnet_key(&endpoints[1].host),
            subnet_key(&endpoints[2].host),
        ];
        for i in 0..3 {
            let me = &keys[i];
            let a = keys[(i + 1) % 3].as_str();
            let b = keys[(i + 2) % 3].as_str();
            if a == b && a != me && b != me {
                return i;
            }
        }
    }
    rand::random_range(0..n)
}

/// Pick the second-opinion peer (P6-X01, finding 110): the index of the
/// first of `candidates` whose subnet ([`subnet_key`], the same rule as
/// [`pick_listener`]) is none of `taken` — every opened peer's: the
/// rejecting senders', the listener's and a failed sender's (P6-X28,
/// a1N Q1 point 3) — one operator or one network area must not cast both
/// votes. `None` when every candidate shares a taken subnet: there is no
/// fallback to a same-subnet peer.
fn pick_second_opinion(candidates: &[Endpoint], taken: &[String]) -> Option<usize> {
    candidates
        .iter()
        .position(|ep| !taken.contains(&subnet_key(&ep.host)))
}

/// What the recording layer must tell the user about a send that went out
/// (`Ok` from [`broadcast_tx`]): the typed side of its outcome (P6-F002,
/// P6-V40b finding 040). All `false` / `None` is a plain Accepted send.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SendNotes {
    /// No listener echo within the budget: Unconfirmed (P6-F002).
    pub unconfirmed: bool,
    /// Only one of the two senders took the write: "sent to one peer
    /// only" (P6-V40b). A warning, never a failure. Also set when that
    /// one sender rejected and no second-opinion peer took the write
    /// (P6-X01); not set once a second-opinion peer was written.
    pub one_peer: bool,
    /// The first written sender's reject reason (node-side text, cleaned:
    /// [`clean_reason`]) on an Unconfirmed send — a reject and no echo
    /// (P6-G03), rejects from one /16 only, or a 0x12 reject (P6-X28). A
    /// warning, not a failure: another peer may have relayed the tx.
    pub reject_reason: Option<String>,
}

/// Notes per sent txid. Set by [`broadcast_tx`], consumed by the recording
/// layer ([`take_send_notes`]). A process-global because the frozen
/// `Broadcaster` seam flattens the outcome to `Result<Txid, CoreError>` —
/// the notes cannot ride the return value, so they ride this map. One
/// confirm runs per process at a time (the wallet confirms sequentially).
static SEND_NOTES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<Hash256, SendNotes>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Edit the notes of `txid` (created empty on first use).
fn note(txid: Hash256, edit: impl FnOnce(&mut SendNotes)) {
    if let Ok(mut m) = SEND_NOTES.lock() {
        edit(m.entry(txid).or_default());
    }
}

/// Flag `txid` as sent-but-unconfirmed; the recorder surfaces a "waiting
/// for confirmation" warning for it (and records it like a success). Set by
/// [`broadcast_tx`] on the deadline path; `pub` so the recording layer
/// (`rl-core`) and its tests drive the same flag the broadcaster sets.
pub fn mark_unconfirmed(txid: Hash256) {
    note(txid, |n| n.unconfirmed = true);
}

/// Flag `txid` as written to one sender only (P6-V40b); the recorder
/// surfaces "sent to one peer only" for it. Set by [`broadcast_tx`]; `pub`
/// for the same reason as [`mark_unconfirmed`] (P6-X56: the recording
/// layer's tests drive the flag the broadcaster sets). P6-X83 (X56 review
/// C2): hidden from the docs, since it has no production caller outside
/// this module; a note left for a txid that is never sent would raise a
/// false caveat on a later send of it.
#[doc(hidden)]
pub fn mark_one_peer(txid: Hash256) {
    note(txid, |n| n.one_peer = true);
}

/// Consume every note of `txid` (default = a plain Accepted send). The
/// recorder reads it exactly once per broadcast.
#[must_use]
pub fn take_send_notes(txid: Hash256) -> SendNotes {
    SEND_NOTES
        .lock()
        .ok()
        .and_then(|mut m| m.remove(&txid))
        .unwrap_or_default()
}

/// Consume the notes of `txid` ([`take_send_notes`]) and return its
/// unconfirmed flag: `true` if it was set, `false` otherwise.
#[must_use]
pub fn take_unconfirmed(txid: Hash256) -> bool {
    take_send_notes(txid).unconfirmed
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_p2p::IsLockPayload;
    use rl_primitives::network::Params;
    use std::io::{Read, Write};
    use std::sync::Arc;

    #[tokio::test]
    async fn too_few_endpoints_fails_closed() {
        let tx = RawTx {
            version: 1,
            tx_type: 0,
            inputs: vec![],
            outputs: vec![],
            nlocktime: 0,
            extra_payload: vec![],
        };
        let e = broadcast_tx(Params::REGTEST.magic, &[], &tx, None)
            .await
            .unwrap_err();
        assert_eq!(e, BroadcastError::TooFewEndpoints { n: 0 });
    }

    /// P4F-12 (decision 2) fail closed: with a SOCKS5 proxy set, every
    /// open goes through it. A proxy that REFUSES the tunnel yields
    /// [`BroadcastError::NotEnoughOpen`] even though the three target
    /// peers sit on directly reachable loopback addresses — their accept
    /// counters prove no direct fallback leaked the send, and the stub
    /// proves all three CONNECTs went through the proxy.
    #[tokio::test]
    async fn proxied_broadcast_never_falls_back_to_direct() {
        use std::net::SocketAddr;
        use std::sync::atomic::{AtomicU32, Ordering};

        // Three directly reachable targets (three ports: a repeated
        // endpoint is opened once, P6-X28); any fallback accept is counted.
        let listeners: Vec<std::net::TcpListener> = (0..3)
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let ports: Vec<u16> = listeners
            .iter()
            .map(|l| l.local_addr().unwrap().port())
            .collect();
        let seen = Arc::new(AtomicU32::new(0));
        let seen_rx = Arc::clone(&seen);
        let target_thread = std::thread::spawn(move || {
            for l in &listeners {
                let _ = l.set_nonblocking(true);
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                for l in &listeners {
                    match l.accept() {
                        Ok((s, _)) => {
                            seen_rx.fetch_add(1, Ordering::SeqCst);
                            drop(s);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => return,
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });

        // SOCKS5 stub: refuses every CONNECT (reply code 1).
        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr: SocketAddr = proxy_listener.local_addr().unwrap();
        let connects = Arc::new(AtomicU32::new(0));
        let connects_stub = Arc::clone(&connects);
        let proxy_thread = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut s, _) = proxy_listener.accept().unwrap();
                let mut g = [0u8; 3];
                s.read_exact(&mut g).unwrap();
                assert_eq!(g, [5, 1, 0], "SOCKS5 greeting");
                s.write_all(&[5, 0]).unwrap();
                let mut head = [0u8; 4];
                s.read_exact(&mut head).unwrap();
                assert_eq!((head[0], head[1]), (5, 1), "CONNECT request");
                connects_stub.fetch_add(1, Ordering::SeqCst);
                match head[3] {
                    1 => {
                        let mut rest = [0u8; 6];
                        s.read_exact(&mut rest).unwrap();
                    }
                    3 => {
                        let mut lb = [0u8; 1];
                        s.read_exact(&mut lb).unwrap();
                        let len = lb[0] as usize;
                        let mut buf = vec![0u8; len + 2];
                        s.read_exact(&mut buf).unwrap();
                    }
                    other => panic!("unexpected atyp {other}"),
                }
                s.write_all(&[5, 1, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
            }
        });

        let tx = RawTx {
            version: 1,
            tx_type: 0,
            inputs: vec![],
            outputs: vec![],
            nlocktime: 0,
            extra_payload: vec![],
        };
        let endpoints: Vec<(String, u16)> =
            ports.iter().map(|p| ("127.0.0.1".into(), *p)).collect();
        let e = broadcast_tx(Params::REGTEST.magic, &endpoints, &tx, Some(proxy_addr))
            .await
            .unwrap_err();
        assert_eq!(e, BroadcastError::NotEnoughOpen { n: 0 });

        // Every open went through the proxy ...
        proxy_thread.join().unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 3);
        // ... and the direct targets never saw the send.
        target_thread.join().unwrap();
        assert_eq!(
            seen.load(Ordering::SeqCst),
            0,
            "direct fallback in broadcast"
        );
    }

    #[test]
    fn error_display_is_user_safe() {
        let e = BroadcastError::Rejected {
            endpoint: "127.0.0.1:1".into(),
            reason: "minrelayfee (fee too low)".into(),
            fee: true,
        };
        assert!(e.to_string().contains("minrelayfee"));
        assert!(e.to_string().contains("127.0.0.1:1"));
    }

    // ------------------------------------------------------------------
    // P6-F002: frame classification, listener pick, and the unconfirmed
    // side channel.
    // ------------------------------------------------------------------

    /// Encode a full frame (header + payload) for a test to feed
    /// [`classify`] or a mock peer.
    fn frame_bytes(magic: [u8; 4], cmd: &str, payload: &Payload) -> Vec<u8> {
        let c = Command::new(cmd).expect("command");
        let mut e = Encoder::new();
        payload.encode(&mut e).expect("encode payload");
        Frame::new(magic, c, e.finish()).expect("frame").encode()
    }

    /// A test tx and its txid (so a mock peer's reject/lock can carry the
    /// exact hash we broadcast).
    fn test_tx() -> (RawTx, Hash256) {
        let tx = RawTx {
            version: 1,
            tx_type: 0,
            inputs: vec![],
            outputs: vec![],
            nlocktime: 0,
            extra_payload: vec![],
        };
        (tx.clone(), tx.txid())
    }

    /// P6-F002 item 3+4: a frame counts toward the outcome only when its
    /// decoded txid matches ours. A reject/lock for another hash, and a
    /// garbage frame, are ignored — one bad peer must not sink the send.
    #[test]
    fn classify_counts_only_our_txid() {
        let magic = Params::REGTEST.magic;
        let our = Hash256::from_stored([0x11; 32]);
        let other = Hash256::from_stored([0x22; 32]);

        let rej_ours = Payload::Reject(rl_p2p::session::Reject {
            message: "tx".into(),
            code: 16,
            reason: "minrelayfee (fee too low)".into(),
            hash: Some(our),
        });
        assert!(matches!(
            classify(&frame_bytes(magic, "reject", &rej_ours), &our),
            Obs::Rejected { reason, .. } if reason.contains("minrelayfee")
        ));

        let rej_other = Payload::Reject(rl_p2p::session::Reject {
            message: "tx".into(),
            code: 16,
            reason: "bad-txns".into(),
            hash: Some(other),
        });
        assert!(matches!(
            classify(&frame_bytes(magic, "reject", &rej_other), &our),
            Obs::Ignored
        ));

        let inv_ours = Payload::Inv(vec![rl_p2p::discovery::Inv {
            inv_type: InvType::Tx,
            hash: our,
        }]);
        assert!(matches!(
            classify(&frame_bytes(magic, "inv", &inv_ours), &our),
            Obs::Echo
        ));

        let inv_other = Payload::Inv(vec![rl_p2p::discovery::Inv {
            inv_type: InvType::Tx,
            hash: other,
        }]);
        assert!(matches!(
            classify(&frame_bytes(magic, "inv", &inv_other), &our),
            Obs::Ignored
        ));

        let lock_ours = Payload::IsLock(IsLockPayload::IsLock(rl_p2p::IsLock {
            inputs: vec![],
            txid: our,
            signature: [0; 96],
        }));
        // P6-G03: even a lock naming our txid is ignored here (its quorum
        // signature cannot be verified on this path).
        assert!(matches!(
            classify(&frame_bytes(magic, "islock", &lock_ours), &our),
            Obs::Ignored
        ));

        // An islock for ANOTHER txid must not end the wait (item 4).
        let lock_other = Payload::IsLock(IsLockPayload::IsLock(rl_p2p::IsLock {
            inputs: vec![],
            txid: other,
            signature: [0; 96],
        }));
        assert!(matches!(
            classify(&frame_bytes(magic, "islock", &lock_other), &our),
            Obs::Ignored
        ));

        let dlock_ours = Payload::IsLock(IsLockPayload::IsdLock(rl_p2p::IsdLock {
            version: 1,
            inputs: vec![],
            txid: our,
            cycle_hash: other,
            signature: [0; 96],
        }));
        assert!(matches!(
            classify(&frame_bytes(magic, "isdlock", &dlock_ours), &our),
            Obs::Ignored
        ));

        // A garbage frame from a stray peer is ignored, not a failure.
        assert!(matches!(classify(&[0u8; 5], &our), Obs::Ignored));
    }

    /// Item 4: the echo listener is the peer on the odd /16 (diversity from
    /// the senders); with no odd one out the pick is a valid index.
    #[test]
    fn pick_listener_prefers_a_diverse_subnet() {
        let eps = vec![
            Endpoint::new("10.0.1.1", 1),
            Endpoint::new("10.0.2.2", 2),
            Endpoint::new("192.168.9.9", 3),
        ];
        assert_eq!(pick_listener(&eps), 2);

        let eps2 = vec![
            Endpoint::new("10.9.9.9", 1),
            Endpoint::new("192.168.1.1", 2),
            Endpoint::new("192.168.2.2", 3),
        ];
        assert_eq!(pick_listener(&eps2), 0);

        // No odd one out (all one /16): any index is acceptable.
        let eps3 = vec![
            Endpoint::new("10.0.1.1", 1),
            Endpoint::new("10.0.1.2", 2),
            Endpoint::new("10.0.1.3", 3),
        ];
        assert!(pick_listener(&eps3) < 3);
    }

    #[test]
    fn subnet_key_buckets_by_16_bits() {
        assert_eq!(subnet_key("10.0.1.1"), subnet_key("10.0.9.9"));
        assert_ne!(subnet_key("10.0.1.1"), subnet_key("10.1.1.1"));
        assert_eq!(subnet_key("seed.example.com"), "host:seed.example.com");
    }

    /// P6-X28 (a1N F1): a hostname is compared case-folded without its
    /// trailing dot, an IPv4-mapped IPv6 address keys as its IPv4 /16, and
    /// plain IPv6 keys at /32 (Core's netgroup), bracketed or not.
    #[test]
    fn subnet_key_normalises_hosts_and_keys_ipv6_at_32_bits() {
        assert_eq!(
            subnet_key("198.51.100.1"),
            subnet_key("::ffff:198.51.100.99")
        );
        assert_eq!(
            subnet_key("Seed.Example.COM"),
            subnet_key("seed.example.com.")
        );
        assert_ne!(subnet_key("2a01:04f8::1"), subnet_key("2a01:0e00::1"));
        assert_eq!(subnet_key("2a01:04f8:1::1"), subnet_key("2a01:04f8:2::1"));
        assert_eq!(subnet_key("[2a01:4f8::1]"), subnet_key("2a01:4f8::2"));
        assert_ne!(
            subnet_key("seed.example.com"),
            subnet_key("seed2.example.com")
        );
    }

    /// The unconfirmed flag is set once and consumed once (the recorder
    /// reads it exactly per confirm).
    #[test]
    fn unconfirmed_flag_round_trips() {
        let t = Hash256::from_stored([0x77; 32]);
        assert!(!take_unconfirmed(t), "no stale flag for a fresh txid");
        mark_unconfirmed(t);
        assert!(take_unconfirmed(t), "flag set by mark");
        assert!(!take_unconfirmed(t), "flag consumed by take");
    }

    /// A mock peer: completes the P2P handshake, then sends `preset`
    /// encoded frames (in order) and holds the connection open so a silent
    /// peer is read as "no echo" (not EOF) across the whole wait window.
    async fn spawn_mock_peer(magic: [u8; 4], preset: Vec<Vec<u8>>) -> (String, u16) {
        spawn_mock_peer_after(magic, preset, Duration::ZERO).await
    }

    /// [`spawn_mock_peer`] that waits `delay` after the handshake before
    /// sending `preset` (orders frames across peers in a test).
    async fn spawn_mock_peer_after(
        magic: [u8; 4],
        preset: Vec<Vec<u8>>,
        delay: Duration,
    ) -> (String, u16) {
        spawn_mock_peer_on("127.0.0.1", magic, preset, delay).await
    }

    /// [`spawn_mock_peer_after`] bound to `host`: any `127.x.y.z` is
    /// loopback, so `127.9.0.1` is a peer on another /16 than `127.0.0.1`
    /// (P6-X01, the second-opinion tests).
    async fn spawn_mock_peer_on(
        host: &str,
        magic: [u8; 4],
        preset: Vec<Vec<u8>>,
        delay: Duration,
    ) -> (String, u16) {
        let listener = tokio::net::TcpListener::bind((host, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (stream, _peer) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => return,
            };
            let cfg = HandshakeConfig::new(magic);
            let mut hs = Handshake::new(stream, cfg);
            if hs.start(Duration::from_secs(15)).await.is_err() {
                return;
            }
            let mut s = hs.into_inner();
            use tokio::io::AsyncWriteExt;
            tokio::time::sleep(delay).await;
            for f in &preset {
                if s.write_all(f).await.is_err() {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_secs(120)).await;
        });
        (addr.ip().to_string(), addr.port())
    }

    /// A mock peer that completes the handshake, drains what the send writes
    /// to it for `close_after`, then closes its side of the connection — a
    /// first peer that drops out (AS6-C2) or a listener that dies mid-wait
    /// (AS6-C3).
    async fn spawn_closing_peer_on(
        host: &str,
        magic: [u8; 4],
        close_after: Duration,
    ) -> (String, u16) {
        let listener = tokio::net::TcpListener::bind((host, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (stream, _) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => return,
            };
            let mut hs = Handshake::new(stream, HandshakeConfig::new(magic));
            if hs.start(Duration::from_secs(15)).await.is_err() {
                return;
            }
            let mut s = hs.into_inner();
            use tokio::io::AsyncReadExt;
            // Drain (consume) whatever the send writes until `close_after`,
            // then drop the stream so the peer's side of the connection ends.
            let mut buf = [0u8; 1024];
            let until = tokio::time::Instant::now() + close_after;
            loop {
                if tokio::time::Instant::now() >= until {
                    break;
                }
                match tokio::time::timeout(Duration::from_millis(20), s.read(&mut buf)).await {
                    Ok(Ok(0)) => break,
                    Ok(Err(_)) => break,
                    _ => {}
                }
            }
            drop(s);
        });
        (addr.ip().to_string(), addr.port())
    }

    /// A mock peer that accepts every connection; each one sends
    /// `inv_frame(magic, txid)` after `delay` (an echo, whether the peer is
    /// walked or the ear) and flags `got` if it also receives a `tx` — so a
    /// test can tell the walked first peer (written) from the ear (not written)
    /// (P6-AS4-f1 A2 rotation test).
    async fn spawn_echo_flag_peer_on(
        host: &str,
        magic: [u8; 4],
        txid: Hash256,
        delay: Duration,
        got: Arc<AtomicBool>,
    ) -> (String, u16) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind((host, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let inv = inv_frame(magic, txid);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (inv, got, delay) = (inv.clone(), got.clone(), delay);
                tokio::spawn(async move {
                    let mut hs = Handshake::new(stream, HandshakeConfig::new(magic));
                    if hs.start(Duration::from_secs(15)).await.is_err() {
                        return;
                    }
                    let (mut rd, mut wr) = tokio::io::split(hs.into_inner());
                    let echo = async {
                        tokio::time::sleep(delay).await;
                        let _ = wr.write_all(&inv).await;
                    };
                    let reader = async {
                        let (mut seen, mut buf) = (Vec::new(), [0u8; 1024]);
                        while let Ok(n) = rd.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            seen.extend_from_slice(&buf[..n]);
                            if seen.windows(12).any(|w| w == b"tx\0\0\0\0\0\0\0\0\0\0") {
                                got.store(true, Ordering::SeqCst);
                                break;
                            }
                        }
                    };
                    tokio::join!(echo, reader);
                    tokio::time::sleep(Duration::from_secs(120)).await;
                });
            }
        });
        (addr.ip().to_string(), addr.port())
    }

    // ------------------------------------------------------------------
    // P6-G03: per-peer roles. The listener is fixed at index 2 (all mock
    // peers share 127.0.0.1, so `pick_listener` would be random).
    // ------------------------------------------------------------------

    /// The fixed listener choice for the role tests.
    fn third(_: &[Endpoint]) -> usize {
        2
    }

    /// Open the mock peers (as `broadcast_tx` does) and run the send with
    /// the listener fixed by `pick`.
    async fn send_fixed(
        magic: [u8; 4],
        endpoints: &[(String, u16)],
        tx: &RawTx,
        pick: fn(&[Endpoint]) -> usize,
    ) -> Result<Hash256, BroadcastError> {
        send_fixed_broken(magic, endpoints, tx, pick, &[]).await
    }

    /// [`send_fixed`] where the peers at `broken` lose their write half
    /// before the send (our side shuts it down), so the tx write to them
    /// fails (EPIPE) while their reads still work (P6-V40b).
    async fn send_fixed_broken(
        magic: [u8; 4],
        endpoints: &[(String, u16)],
        tx: &RawTx,
        pick: fn(&[Endpoint]) -> usize,
        broken: &[usize],
    ) -> Result<Hash256, BroadcastError> {
        send_fixed_second(magic, endpoints, tx, pick, broken, &[]).await
    }

    /// [`send_fixed_broken`] with `rest`: the endpoints not used yet, the
    /// source of a second-opinion peer (P6-X01, finding 110).
    async fn send_fixed_second(
        magic: [u8; 4],
        endpoints: &[(String, u16)],
        tx: &RawTx,
        pick: fn(&[Endpoint]) -> usize,
        broken: &[usize],
        rest: &[(String, u16)],
    ) -> Result<Hash256, BroadcastError> {
        send_fixed_second_after(magic, endpoints, tx, pick, broken, rest, Duration::ZERO).await
    }

    /// [`send_fixed_second`] whose second-opinion task holds its
    /// `SecondWritten` back `announce_delay` after the write (P6-X28).
    async fn send_fixed_second_after(
        magic: [u8; 4],
        endpoints: &[(String, u16)],
        tx: &RawTx,
        pick: fn(&[Endpoint]) -> usize,
        broken: &[usize],
        rest: &[(String, u16)],
        announce_delay: Duration,
    ) -> Result<Hash256, BroadcastError> {
        use tokio::io::AsyncWriteExt;
        let mut enc = Encoder::new();
        tx.encode(&mut enc).expect("encode tx");
        let frame =
            Frame::new(magic, Command::new("tx").expect("cmd"), enc.finish()).expect("frame");
        let mut peers = Vec::new();
        for (i, (h, p)) in endpoints.iter().enumerate() {
            let ep = Endpoint::new(h.clone(), *p);
            let mut t = open(magic, &ep, true, Proxy::None).await.expect("open");
            if broken.contains(&i) {
                t.shutdown().await.expect("shut the write half");
            }
            peers.push((ep, t));
        }
        let second = SecondOpinion {
            magic,
            proxy: Proxy::None,
            rest: rest
                .iter()
                .map(|(h, p)| Endpoint::new(h.clone(), *p))
                .collect(),
            announce_delay,
        };
        send_and_watch(peers, &frame, tx.txid(), pick, second).await
    }

    /// A listening socket on `host` that only records whether anyone
    /// connected to it (it never handshakes).
    async fn spawn_untouched_peer(
        host: &str,
    ) -> ((String, u16), Arc<std::sync::atomic::AtomicBool>) {
        let listener = tokio::net::TcpListener::bind((host, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let touched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = touched.clone();
        tokio::spawn(async move {
            if listener.accept().await.is_ok() {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });
        ((addr.ip().to_string(), addr.port()), touched)
    }

    /// A loopback endpoint nobody listens on: bound, never listening, and
    /// held until the test process ends. A port that is only bound and dropped
    /// can be another test's mock a moment later (WSL has 4,096 of them).
    fn dead_endpoint(host: &str) -> (String, u16) {
        let s = tokio::net::TcpSocket::new_v4().expect("socket");
        s.bind(std::net::SocketAddr::new(host.parse().expect("ip"), 0))
            .expect("bind");
        let addr = s.local_addr().expect("addr");
        std::mem::forget(s);
        (addr.ip().to_string(), addr.port())
    }

    /// A test tx of its own (`nlocktime` = `n`): the notes are a
    /// process-global map keyed by txid, so tests that read them use a
    /// txid no parallel test touches.
    fn test_tx_n(n: u32) -> (RawTx, Hash256) {
        let (mut tx, _) = test_tx();
        tx.nlocktime = n;
        let id = tx.txid();
        (tx, id)
    }

    fn reject_frame(magic: [u8; 4], txid: Hash256, reason: &str) -> Vec<u8> {
        frame_bytes(
            magic,
            "reject",
            &Payload::Reject(rl_p2p::session::Reject {
                message: "tx".into(),
                code: 16,
                reason: reason.into(),
                hash: Some(txid),
            }),
        )
    }

    fn inv_frame(magic: [u8; 4], txid: Hash256) -> Vec<u8> {
        frame_bytes(
            magic,
            "inv",
            &Payload::Inv(vec![rl_p2p::discovery::Inv {
                inv_type: InvType::Tx,
                hash: txid,
            }]),
        )
    }

    /// P6-G03: every written sender rejects our txid (distinct endpoints)
    /// → `Rejected` with the node-side reason, well under the budget.
    /// P6-X28: the two senders sit on two /16s (one /16's pair is one vote).
    #[tokio::test]
    async fn both_senders_reject_is_rejected() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx();
        let p0 = spawn_mock_peer(
            magic,
            vec![reject_frame(magic, txid, "minrelayfee (fee too low)")],
        )
        .await;
        let p1 = spawn_mock_peer_on(
            "127.7.0.1",
            magic,
            vec![reject_frame(magic, txid, "minrelayfee (fee too low)")],
            Duration::ZERO,
        )
        .await;
        let p2 = spawn_mock_peer(magic, vec![]).await;

        let t0 = std::time::Instant::now();
        let e = send_fixed(magic, &[p0, p1, p2], &tx, third)
            .await
            .unwrap_err();
        let el = t0.elapsed();
        assert!(el.as_secs() < 30, "reject reported after {el:?}");
        match &e {
            BroadcastError::Rejected { reason, .. } => {
                assert!(reason.contains("minrelayfee"), "reason: {reason}");
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    /// P6-G03: a sender's `inv` of our txid is not an echo (the sender got
    /// the tx from us). Listener silent → Unconfirmed (flag set), not
    /// Accepted. Main accepted it at once.
    #[tokio::test]
    async fn sender_inv_is_not_accepted() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx();
        let _ = take_unconfirmed(txid);
        let p0 = spawn_mock_peer(magic, vec![inv_frame(magic, txid)]).await;
        let p1 = spawn_mock_peer(magic, vec![]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;

        let r = send_fixed(magic, &[p0, p1, p2], &tx, third).await;
        assert_eq!(r, Ok(txid));
        assert!(
            take_unconfirmed(txid),
            "a sender's inv must not count as the echo"
        );
    }

    /// P6-G03: one sender rejects, then the listener echoes → Accepted
    /// (`Ok`, no unconfirmed flag). The listener waits 1 s so the reject
    /// lands first; main returned `Rejected` here.
    #[tokio::test]
    async fn one_reject_then_listener_echo_is_accepted() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx();
        let _ = take_unconfirmed(txid);
        let p0 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p1 = spawn_mock_peer(magic, vec![]).await;
        let p2 = spawn_mock_peer_after(magic, vec![inv_frame(magic, txid)], Duration::from_secs(1))
            .await;

        let r = send_fixed(magic, &[p0, p1, p2], &tx, third).await;
        assert_eq!(r, Ok(txid));
        assert!(!take_unconfirmed(txid), "a listener echo is Accepted");
    }

    /// P6-G03: one sender rejects, no echo by the deadline → Unconfirmed
    /// (`Ok` + flag), not Rejected (the other sender may have relayed it).
    /// P6-V40b: the reject reason rides the notes, so the user is shown it
    /// as a warning (main left it on stderr only).
    #[tokio::test]
    async fn one_reject_and_no_echo_is_unconfirmed() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_002);
        let p0 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p1 = spawn_mock_peer(magic, vec![]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;

        let r = send_fixed(magic, &[p0, p1, p2], &tx, third).await;
        assert_eq!(r, Ok(txid));
        assert_eq!(
            take_send_notes(txid),
            SendNotes {
                unconfirmed: true,
                one_peer: false,
                reject_reason: Some("tx: bad-txns".into()),
            },
            "one reject alone is Unconfirmed, with the reason"
        );
    }

    /// P6-V40b (finding 040, "require both writes"): one sender's write
    /// fails, the other's succeeds, the listener echoes → Accepted WITH the
    /// one-peer note (main: a silent Accepted).
    #[tokio::test]
    async fn one_write_ok_and_listener_echo_is_accepted_with_the_one_peer_note() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_000);
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![]).await;
        let p2 = spawn_mock_peer(magic, vec![inv_frame(magic, txid)]).await;

        let r = send_fixed_broken(magic, &[p0, p1, p2], &tx, third, &[0]).await;
        assert_eq!(r, Ok(txid), "one written sender is enough to send");
        assert_eq!(
            take_send_notes(txid),
            SendNotes {
                one_peer: true,
                ..SendNotes::default()
            },
            "a send written to one peer only says so"
        );
    }

    /// P6-X01 (closing-review finding 110, the owner, 11-25): the pick takes
    /// the first candidate on a /16 that is neither the rejecting sender's
    /// nor the listener's, and returns none when only same-subnet peers
    /// remain (no fallback).
    #[test]
    fn pick_second_opinion_wants_another_subnet() {
        let taken = |hosts: &[&str]| hosts.iter().map(|h| subnet_key(h)).collect::<Vec<_>>();
        let (rejecting, listener) = ("10.0.1.1", "192.168.1.1");
        let both = taken(&[rejecting, listener]);
        let eps = vec![
            Endpoint::new("10.0.9.9", 1),    // the rejecting sender's /16
            Endpoint::new("192.168.7.7", 2), // the listener's /16
            Endpoint::new("172.16.0.1", 3),  // another /16
            Endpoint::new("172.17.0.1", 4),
        ];
        assert_eq!(pick_second_opinion(&eps, &both), Some(2));
        // After a dead pick the walk goes on behind it.
        assert_eq!(pick_second_opinion(&eps[3..], &both), Some(0));
        // Only same-subnet peers remain: no second opinion.
        assert_eq!(pick_second_opinion(&eps[..2], &both), None);
        assert_eq!(pick_second_opinion(&[], &both), None);
        // Sender and listener on one /16: only that /16 is barred.
        assert_eq!(
            pick_second_opinion(&eps, &taken(&[rejecting, "10.0.2.2"])),
            Some(1)
        );
        // P6-X28: a failed sender's /16 is barred too.
        assert_eq!(
            pick_second_opinion(&eps, &taken(&[rejecting, listener, "172.16.9.9"])),
            Some(3)
        );
        // A hostname is its own subnet (the `subnet_key` rule), but not
        // against the same hostname (case and a trailing dot aside).
        let named = vec![Endpoint::new("seed.example.com", 5)];
        assert_eq!(pick_second_opinion(&named, &both), Some(0));
        assert_eq!(
            pick_second_opinion(&named, &taken(&["Seed.Example.com.", listener])),
            None
        );
    }

    /// P6-X01 (finding 110): one sender's write fails, the only written
    /// sender rejects, and the second-opinion peer (another /16) rejects
    /// too → `Rejected` at once with the FIRST reason: two written senders
    /// agree. The same-subnet candidate ahead of it is never connected.
    #[tokio::test]
    async fn lone_reject_and_second_opinion_reject_is_rejected() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_111);
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let (near, near_touched) = spawn_untouched_peer("127.0.0.1").await;
        let far = spawn_mock_peer_on(
            "127.9.0.1",
            magic,
            vec![reject_frame(magic, txid, "second-says-no")],
            Duration::ZERO,
        )
        .await;

        let t0 = std::time::Instant::now();
        let e = send_fixed_second(magic, &[p0, p1.clone(), p2], &tx, third, &[0], &[near, far])
            .await
            .unwrap_err();
        assert!(
            t0.elapsed().as_secs() < 20,
            "two rejects end the send at once: {:?}",
            t0.elapsed()
        );
        match &e {
            BroadcastError::Rejected {
                endpoint, reason, ..
            } => {
                assert_eq!(reason, "tx: bad-txns", "the first reason is reported");
                assert_eq!(endpoint, &format!("{}:{}", p1.0, p1.1));
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
        assert!(
            !near_touched.load(std::sync::atomic::Ordering::SeqCst),
            "a same-subnet peer is never asked"
        );
        assert_eq!(take_send_notes(txid), SendNotes::default());
    }

    /// P6-X01 (finding 110): the lone sender rejects, the second-opinion
    /// peer takes the write and stays silent, then the listener echoes → a
    /// normal success: no unconfirmed flag, no one-peer note (two peers
    /// were written), no reason.
    #[tokio::test]
    async fn lone_reject_then_listener_echo_after_the_second_write_is_a_plain_success() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_112);
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p2 = spawn_mock_peer_after(magic, vec![inv_frame(magic, txid)], Duration::from_secs(5))
            .await;
        let far = spawn_mock_peer_on("127.9.0.1", magic, vec![], Duration::ZERO).await;

        let t0 = std::time::Instant::now();
        let r = send_fixed_second(magic, &[p0, p1, p2], &tx, third, &[0], &[far]).await;
        assert_eq!(r, Ok(txid));
        assert!(
            t0.elapsed().as_secs() >= 4,
            "the send waited for the echo: {:?}",
            t0.elapsed()
        );
        assert_eq!(take_send_notes(txid), SendNotes::default());
    }

    /// P6-X01 (finding 110): the lone sender rejects and the only unused
    /// peer shares its /16 → no second opinion and no fallback: Unconfirmed
    /// (`Ok`) at once with the one-peer note and the reason, and the
    /// same-subnet peer is never connected. (First version of this card:
    /// `the_only_written_senders_reject_is_unconfirmed_at_once`; before the
    /// card: `Rejected`.)
    #[tokio::test]
    async fn lone_reject_with_no_other_subnet_peer_is_unconfirmed_at_once() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_110);
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let (near, near_touched) = spawn_untouched_peer("127.0.0.1").await;

        let t0 = std::time::Instant::now();
        let r = send_fixed_second(magic, &[p0, p1, p2], &tx, third, &[0], &[near]).await;
        assert_eq!(r, Ok(txid), "a lone sender's reject does not fail the send");
        assert!(
            t0.elapsed().as_secs() < 20,
            "no echo wait after the lone reject: {:?}",
            t0.elapsed()
        );
        assert_eq!(
            take_send_notes(txid),
            SendNotes {
                unconfirmed: true,
                one_peer: true,
                reject_reason: Some("tx: bad-txns".into()),
            }
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !near_touched.load(std::sync::atomic::Ordering::SeqCst),
            "a same-subnet peer is never asked"
        );
    }

    /// P6-X01 (finding 110): a dead second-opinion candidate is skipped and
    /// the next other-subnet peer is asked; its reject makes it `Rejected`.
    #[tokio::test]
    async fn a_dead_second_opinion_peer_is_skipped() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_113);
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let dead = dead_endpoint("127.9.0.1");
        let far = spawn_mock_peer_on(
            "127.8.0.1",
            magic,
            vec![reject_frame(magic, txid, "bad-txns")],
            Duration::ZERO,
        )
        .await;

        let e = send_fixed_second(magic, &[p0, p1, p2], &tx, third, &[0], &[dead, far])
            .await
            .unwrap_err();
        assert!(
            matches!(e, BroadcastError::Rejected { .. }),
            "expected Rejected, got {e:?}"
        );
    }

    /// P6-X01 (finding 110): every other-subnet candidate is dead → no
    /// second opinion: Unconfirmed at once with the one-peer note and the
    /// reason.
    #[tokio::test]
    async fn an_unreachable_second_opinion_is_unconfirmed() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_114);
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let dead = dead_endpoint("127.9.0.1");

        let t0 = std::time::Instant::now();
        let r = send_fixed_second(magic, &[p0, p1, p2], &tx, third, &[0], &[dead]).await;
        assert_eq!(r, Ok(txid));
        assert!(t0.elapsed().as_secs() < 20, "at once: {:?}", t0.elapsed());
        assert_eq!(
            take_send_notes(txid),
            SendNotes {
                unconfirmed: true,
                one_peer: true,
                reject_reason: Some("tx: bad-txns".into()),
            }
        );
    }

    /// P6-X01 (finding 110): the second-opinion peer takes the write and
    /// neither it nor the listener answers → Unconfirmed at the deadline,
    /// with the first reject reason and WITHOUT the one-peer note: two
    /// peers took the write, so "sent to one peer only" would be false
    /// (P6-X01-R).
    #[tokio::test]
    async fn lone_reject_and_a_silent_second_opinion_is_unconfirmed_at_the_deadline() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_115);
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let far = spawn_mock_peer_on("127.9.0.1", magic, vec![], Duration::ZERO).await;

        let t0 = std::time::Instant::now();
        let r = send_fixed_second(magic, &[p0, p1, p2], &tx, third, &[0], &[far]).await;
        assert_eq!(r, Ok(txid));
        assert!(
            t0.elapsed().as_secs() >= 25,
            "the second opinion had the whole budget: {:?}",
            t0.elapsed()
        );
        assert_eq!(
            take_send_notes(txid),
            SendNotes {
                unconfirmed: true,
                one_peer: false,
                reject_reason: Some("tx: bad-txns".into()),
            }
        );
    }

    /// P6-X01 (finding 110): two written senders that both reject fail the
    /// send at once WITHOUT a second opinion — the unused other-subnet
    /// peer is never connected.
    #[tokio::test]
    async fn two_rejecting_senders_ask_no_second_opinion() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_116);
        let p0 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        // P6-X28: the two senders sit on two /16s.
        let p1 = spawn_mock_peer_on(
            "127.7.0.1",
            magic,
            vec![reject_frame(magic, txid, "bad-txns")],
            Duration::ZERO,
        )
        .await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let (far, far_touched) = spawn_untouched_peer("127.9.0.1").await;

        let e = send_fixed_second(magic, &[p0, p1, p2], &tx, third, &[], &[far])
            .await
            .unwrap_err();
        assert!(matches!(e, BroadcastError::Rejected { .. }), "got {e:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !far_touched.load(std::sync::atomic::Ordering::SeqCst),
            "no second opinion when two written senders reject"
        );
    }

    // ------------------------------------------------------------------
    // P6-X28: reject votes per subnet, the wire code, endpoint dedupe and
    // the rebroadcast walk.
    // ------------------------------------------------------------------

    /// A reject frame for `txid` with an explicit wire `code`.
    fn reject_frame_code(magic: [u8; 4], txid: Hash256, code: u8, reason: &str) -> Vec<u8> {
        frame_bytes(
            magic,
            "reject",
            &Payload::Reject(rl_p2p::session::Reject {
                message: "tx".into(),
                code,
                reason: reason.into(),
                hash: Some(txid),
            }),
        )
    }

    /// A mock peer on `host` that accepts EVERY connection and counts it;
    /// each one completes the handshake, gets `preset` and is held open.
    async fn spawn_counting_peer_on(
        host: &str,
        magic: [u8; 4],
        preset: Vec<Vec<u8>>,
    ) -> ((String, u16), Arc<std::sync::atomic::AtomicU32>) {
        let listener = tokio::net::TcpListener::bind((host, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let opens = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = opens.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let preset = preset.clone();
                tokio::spawn(async move {
                    let mut hs = Handshake::new(stream, HandshakeConfig::new(magic));
                    if hs.start(Duration::from_secs(15)).await.is_err() {
                        return;
                    }
                    let mut s = hs.into_inner();
                    use tokio::io::AsyncWriteExt;
                    for f in &preset {
                        if s.write_all(f).await.is_err() {
                            return;
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(120)).await;
                });
            }
        });
        ((addr.ip().to_string(), addr.port()), opens)
    }

    // ------------------------------------------------------------------
    // P6-AS4: one peer first (asset-create spec Q4).
    // ------------------------------------------------------------------

    /// A mock peer on `host` that accepts EVERY connection, completes the
    /// handshake, sends `preset` and flags a `tx` message sent to it.
    async fn spawn_tx_flag_peer_on(
        host: &str,
        magic: [u8; 4],
        preset: Vec<Vec<u8>>,
    ) -> ((String, u16), Arc<AtomicBool>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind((host, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let got_tx = Arc::new(AtomicBool::new(false));
        let flag = got_tx.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (preset, flag) = (preset.clone(), flag.clone());
                tokio::spawn(async move {
                    let mut hs = Handshake::new(stream, HandshakeConfig::new(magic));
                    if hs.start(Duration::from_secs(15)).await.is_err() {
                        return;
                    }
                    let mut s = hs.into_inner();
                    for f in &preset {
                        if s.write_all(f).await.is_err() {
                            return;
                        }
                    }
                    let (mut seen, mut buf) = (Vec::new(), [0u8; 1024]);
                    while let Ok(n) = s.read(&mut buf).await {
                        if n == 0 {
                            return;
                        }
                        seen.extend_from_slice(&buf[..n]);
                        // The 12-byte command field of a `tx` message.
                        if seen.windows(12).any(|w| w == b"tx\0\0\0\0\0\0\0\0\0\0") {
                            flag.store(true, Ordering::SeqCst);
                        }
                    }
                });
            }
        });
        ((addr.ip().to_string(), addr.port()), got_tx)
    }

    /// The first peer refuses the create: `Rejected` with its reason, and
    /// no other peer ever gets the tx (a taken name costs one peer), the
    /// listener included.
    #[tokio::test]
    async fn one_first_reject_reaches_no_other_peer() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_301);
        let first = spawn_mock_peer(
            magic,
            vec![reject_frame(magic, txid, "bad-assets-dup-name")],
        )
        .await;
        let (a, a_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let (b, b_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let (c, c_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let r = one_first_with(magic, &[first, a, b, c], &tx, None, Duration::from_secs(5)).await;
        assert!(
            matches!(
                r,
                Err(BroadcastError::Rejected { ref reason, fee: false, .. })
                    if reason == "tx: bad-assets-dup-name"
            ),
            "{r:?}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        for got_tx in [a_tx, b_tx, c_tx] {
            assert!(!got_tx.load(Ordering::SeqCst), "relayed after a refusal");
        }
    }

    /// P6-AS6 (A4 review C10): the listener, opened before the first peer
    /// is written and on another /16 when there is one, announces the tx:
    /// Accepted at once with no note, and no peer but the first got the tx.
    #[tokio::test]
    async fn one_first_listeners_echo_is_accepted_without_a_relay() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_304);
        let (first, first_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let (a, a_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let (b, b_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let (ear, ear_tx) =
            spawn_tx_flag_peer_on("127.9.0.1", magic, vec![inv_frame(magic, txid)]).await;
        let t0 = std::time::Instant::now();
        let r = one_first_with(magic, &[first, a, b, ear], &tx, None, FIRST_PEER_WAIT).await;
        assert_eq!(r, Ok(txid));
        assert!(t0.elapsed() < Duration::from_secs(8), "{:?}", t0.elapsed());
        assert_eq!(take_send_notes(txid), SendNotes::default());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(first_tx.load(Ordering::SeqCst), "the first peer gets it");
        for got_tx in [a_tx, b_tx, ear_tx] {
            assert!(!got_tx.load(Ordering::SeqCst), "relayed after the echo");
        }
    }

    /// The listener announces our txid while the first peer is about to refuse
    /// it (P6-AS4-f1, AS6-C2). A true same-instant socket tie cannot be made
    /// deterministic across two connections, so the inv is delivered first
    /// (300 ms) and the refusal a little later (500 ms): by the time the
    /// refusal lands the listener has already given independent evidence, the
    /// `biased` select resolves in the listener's favour, and the send ends
    /// `Ok` without a relay. The refusal never undoes it.
    #[tokio::test]
    async fn one_first_reject_and_inv_ready_together_end_ok() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_305);
        // The first peer (walked, index 0) will refuse — but only at 500 ms.
        let first = spawn_mock_peer_on(
            "127.0.0.1",
            magic,
            vec![reject_frame(magic, txid, "bad-assets-dup-name")],
            Duration::from_millis(500),
        )
        .await;
        let (a, a_tx) = spawn_tx_flag_peer_on("127.20.0.1", magic, vec![]).await;
        let (b, b_tx) = spawn_tx_flag_peer_on("127.21.0.1", magic, vec![]).await;
        // The listener (smallest /16 of the rest) announces the txid at 300 ms.
        let ear = spawn_mock_peer_on(
            "127.9.0.1",
            magic,
            vec![inv_frame(magic, txid)],
            Duration::from_millis(300),
        )
        .await;
        let endpoints = vec![first, ear, a, b];
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_secs(2)).await;
        assert_eq!(
            r,
            Ok(txid),
            "the inv of our txid ends the send before the refusal"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        for got_tx in [a_tx, b_tx] {
            assert!(!got_tx.load(Ordering::SeqCst), "relayed after the echo");
        }
    }

    /// AS6-C2: the first peer closes during the wait and the listener then
    /// announces our txid — the send ends `Ok` without a relay (the close keeps
    /// listening instead of relaying at once). RED before the fix: the close
    /// relayed straight away.
    #[tokio::test]
    async fn one_first_first_peer_closes_then_listener_announces() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_306);
        let first = spawn_closing_peer_on("127.0.0.1", magic, Duration::from_millis(120)).await;
        let (a, a_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let (b, b_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let ear = spawn_mock_peer_on(
            "127.9.0.1",
            magic,
            vec![inv_frame(magic, txid)],
            Duration::from_millis(500),
        )
        .await;
        let endpoints = vec![first, a, b, ear];
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_secs(3)).await;
        assert_eq!(
            r,
            Ok(txid),
            "the listener's announcement ends the send after the first peer closed"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        for got_tx in [a_tx, b_tx] {
            assert!(
                !got_tx.load(Ordering::SeqCst),
                "relayed when the first peer closed"
            );
        }
    }

    /// AS6-C3: the listener dies mid-wait — the send falls back to the 1x
    /// refusal wait instead of the 3x head start. Measured by wall time (1x
    /// with a dead listener, 3x otherwise): the threshold sits between the two.
    #[tokio::test]
    async fn one_first_listener_dies_waits_once_not_three() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_307);
        let first = spawn_mock_peer_on("127.0.0.1", magic, vec![], Duration::ZERO).await;
        // The listener (smallest /16 of the rest) is a closing peer: it dies
        // mid-wait and must cut the wait back to the 1x refusal wait.
        let ear = spawn_closing_peer_on("127.0.0.5", magic, Duration::from_millis(120)).await;
        // The relay target also closes quickly so the relay does not add its
        // full read budget to the measured wait.
        let filler = spawn_closing_peer_on("127.5.0.1", magic, Duration::from_millis(50)).await;
        let endpoints = vec![first, ear, filler];
        let t0 = tokio::time::Instant::now();
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_millis(1000)).await;
        let elapsed = t0.elapsed();
        assert_eq!(r, Ok(txid));
        assert!(
            elapsed < Duration::from_millis(2000),
            "waited the 3x head start ({} ms) despite the listener dying",
            elapsed.as_millis()
        );
    }

    /// A1: outside regtest a same-/16 listener is not independent evidence —
    /// its `inv` ends the wait but does NOT skip the relay (regtest keeps the
    /// shortcut, where every peer is one /16).
    #[tokio::test]
    async fn one_first_same_subnet_listener_still_relays_outside_regtest() {
        let magic = [0xdeu8, 0xad, 0xbe, 0xef];
        let (tx, txid) = test_tx_n(40_308);
        let first = spawn_mock_peer_on("127.0.0.1", magic, vec![], Duration::ZERO).await;
        let ear = spawn_mock_peer_on(
            "127.0.0.2",
            magic,
            vec![inv_frame(magic, txid)],
            Duration::from_millis(300),
        )
        .await;
        let (a, a_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let endpoints = vec![first, ear, a];
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_millis(800)).await;
        assert_eq!(r, Ok(txid));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            a_tx.load(Ordering::SeqCst),
            "a same-/16 listener is not independent evidence: the relay must still happen"
        );
    }

    /// C2: the first peer answered 0x12 (it holds the tx) and the relay is
    /// refused — the send stays unconfirmed with the reason, never undone (the
    /// create may still be mined).
    #[tokio::test]
    async fn one_first_held_then_relay_reject_is_unconfirmed() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_309);
        let first = spawn_mock_peer_on(
            "127.0.0.1",
            magic,
            vec![reject_frame_code(
                magic,
                txid,
                REJECT_DUPLICATE,
                "bad-assets-dup-name",
            )],
            Duration::ZERO,
        )
        .await;
        let (ear, _) = spawn_tx_flag_peer_on("127.9.0.1", magic, vec![]).await;
        let rej = spawn_mock_peer_on(
            "127.0.0.1",
            magic,
            vec![reject_frame(magic, txid, "bad-assets-dup-name")],
            Duration::ZERO,
        )
        .await;
        let endpoints = vec![first, ear, rej];
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_millis(300)).await;
        assert_eq!(
            r,
            Ok(txid),
            "a 0x12 hold means the relay's refusal never undoes the send"
        );
        let notes = take_send_notes(txid);
        assert!(notes.unconfirmed, "{notes:?}");
        assert!(
            notes
                .reject_reason
                .as_deref()
                .is_some_and(|s| s.contains("bad-assets-dup-name")),
            "{:?}",
            notes.reject_reason
        );
    }

    /// Three relay peers on three networks, each refusing with `code` and
    /// `reason`, behind a silent first peer.
    async fn silent_then_relay_vote(
        n: u32,
        code: u8,
        reason: &str,
    ) -> (Result<Hash256, BroadcastError>, Hash256) {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(n);
        let mut endpoints =
            vec![spawn_mock_peer_on("127.0.0.1", magic, vec![], Duration::ZERO).await];
        for host in ["127.9.0.1", "127.30.0.1", "127.31.0.1"] {
            let preset = vec![reject_frame_code(magic, txid, code, reason)];
            endpoints.push(spawn_tx_flag_peer_on(host, magic, preset).await.0);
        }
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_millis(300)).await;
        (r, txid)
    }

    /// A4 C2: a silent first peer and two networks that say the name is
    /// taken: the tx can never be mined, the refusal undoes the send.
    #[tokio::test]
    async fn one_first_silent_then_two_networks_say_taken_is_rejected() {
        match silent_then_relay_vote(40_310, 0x10, "bad-assets-dup-name")
            .await
            .0
        {
            Err(BroadcastError::Rejected { reason, .. }) => {
                assert!(reason.contains("bad-assets-dup-name"), "{reason}");
            }
            other => panic!("a taken name must undo the send, got {other:?}"),
        }
    }

    /// Core's `mempool full` is 0x42, a fee reject. The silent first peer may
    /// hold the tx, so not even two networks' fee rejects undo the send.
    #[tokio::test]
    async fn one_first_silent_then_relay_fee_reject_is_unconfirmed() {
        let (r, txid) =
            silent_then_relay_vote(40_314, REJECT_INSUFFICIENTFEE, "mempool full").await;
        assert_eq!(r, Ok(txid), "a full mempool is not a verdict on the tx");
        let notes = take_send_notes(txid);
        assert!(notes.unconfirmed, "{notes:?}");
        assert!(notes.reject_reason.is_some(), "{notes:?}");
    }

    /// Two networks, but only one says the name is taken: no verdict on the
    /// name, in both orders.
    #[test]
    fn a_taken_name_is_reported_only_when_every_vote_says_it() {
        let vote = |code: u8, reason: &str| Vote {
            endpoint: "p".into(),
            code,
            reason: reason.into(),
        };
        let taken = || vote(0x10, "tx: bad-assets-dup-name");
        let full = || vote(REJECT_INSUFFICIENTFEE, "tx: mempool full");
        for votes in [[taken(), full()], [full(), taken()]] {
            let (v, fee) = reported_reject(&votes).expect("two votes");
            assert_eq!((v.reason.as_str(), fee), ("tx: mempool full", false));
        }
        let both = [taken(), taken()];
        let (v, fee) = reported_reject(&both).expect("two votes");
        assert_eq!((v.reason.as_str(), fee), ("tx: bad-assets-dup-name", false));
    }

    /// One peer's word is no vote: with two peers left the taken name of one
    /// of them keeps the send, unconfirmed with the reason.
    #[tokio::test]
    async fn one_first_silent_then_one_peers_taken_name_is_unconfirmed() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_315);
        let first = spawn_mock_peer_on("127.0.0.1", magic, vec![], Duration::ZERO).await;
        let (ear, _) = spawn_tx_flag_peer_on("127.9.0.1", magic, vec![]).await;
        let rej = spawn_mock_peer_on(
            "127.0.0.1",
            magic,
            vec![reject_frame(magic, txid, "bad-assets-dup-name")],
            Duration::ZERO,
        )
        .await;
        let endpoints = vec![first, ear, rej];
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_millis(300)).await;
        assert_eq!(r, Ok(txid), "one peer never undoes the send");
        let notes = take_send_notes(txid);
        assert!(notes.unconfirmed, "{notes:?}");
        assert!(
            notes
                .reject_reason
                .as_deref()
                .is_some_and(|s| s.contains("bad-assets-dup-name")),
            "{notes:?}"
        );
    }

    /// Three peers are left but only one opens: it still gets the tx, and the
    /// result never says that a second peer refused it.
    #[tokio::test]
    async fn one_first_relay_reaches_the_one_peer_that_opens() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_316);
        let first = spawn_mock_peer_on("127.0.0.1", magic, vec![], Duration::ZERO).await;
        let (a, a_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let endpoints = vec![
            first,
            a,
            dead_endpoint("127.0.0.1"),
            dead_endpoint("127.0.0.1"),
        ];
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_millis(300)).await;
        assert_eq!(r, Ok(txid));
        assert!(a_tx.load(Ordering::SeqCst), "the open peer got the tx");
        let notes = take_send_notes(txid);
        assert!(notes.unconfirmed, "{notes:?}");
        assert!(!notes.one_peer, "nobody refused it: {notes:?}");
    }

    /// The first peer closes and no listener opened: the relay starts at once
    /// instead of sitting out the wait. Nobody is left: unconfirmed.
    #[tokio::test]
    async fn one_first_closes_without_a_listener_does_not_wait() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_317);
        let first = spawn_closing_peer_on("127.0.0.1", magic, Duration::from_millis(120)).await;
        let endpoints = vec![
            first,
            dead_endpoint("127.0.0.1"),
            dead_endpoint("127.0.0.1"),
        ];
        let t0 = std::time::Instant::now();
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_secs(20)).await;
        assert_eq!(r, Ok(txid));
        assert!(t0.elapsed().as_secs() < 10, "{:?}", t0.elapsed());
        assert!(take_send_notes(txid).unconfirmed, "reached nobody else");
    }

    /// C2: a silent first peer and a relay refusal of any other reason — the
    /// tx may still be mined, so it stays unconfirmed with the reason (never
    /// "nothing was spent").
    #[tokio::test]
    async fn one_first_silent_then_relay_other_reject_is_unconfirmed() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_311);
        let first = spawn_mock_peer_on("127.0.0.1", magic, vec![], Duration::ZERO).await;
        let (ear, _) = spawn_tx_flag_peer_on("127.9.0.1", magic, vec![]).await;
        let rej = spawn_mock_peer_on(
            "127.0.0.1",
            magic,
            vec![reject_frame(magic, txid, "mempool full")],
            Duration::ZERO,
        )
        .await;
        let endpoints = vec![first, ear, rej];
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_millis(300)).await;
        assert_eq!(
            r,
            Ok(txid),
            "a non-permanent relay refusal keeps the send unconfirmed"
        );
        let notes = take_send_notes(txid);
        assert!(notes.unconfirmed, "{notes:?}");
        assert!(
            notes
                .reject_reason
                .as_deref()
                .is_some_and(|s| s.contains("mempool full")),
            "{:?}",
            notes.reject_reason
        );
    }

    /// C3: with only three endpoints the relay reaches BOTH remaining peers
    /// (a small network never turns a TooFewEndpoints into a fake refusal).
    #[tokio::test]
    async fn one_first_relay_reaches_every_remaining_peer() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_312);
        let first = spawn_mock_peer_on("127.0.0.1", magic, vec![], Duration::ZERO).await;
        let (a, a_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let (b, b_tx) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let endpoints = vec![first, a, b];
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_millis(300)).await;
        assert_eq!(r, Ok(txid));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            a_tx.load(Ordering::SeqCst),
            "first remaining peer never got the tx"
        );
        assert!(
            b_tx.load(Ordering::SeqCst),
            "second remaining peer never got the tx"
        );
    }

    /// A2: a rebroadcast of the same txid starts its walk at another peer (the
    /// first peer is the one written; the ear is never written).
    #[tokio::test]
    async fn one_first_rebroadcast_starts_at_another_peer() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_313);
        let a_flag = Arc::new(AtomicBool::new(false));
        let b_flag = Arc::new(AtomicBool::new(false));
        let c_flag = Arc::new(AtomicBool::new(false));
        let a = spawn_echo_flag_peer_on(
            "127.0.0.1",
            magic,
            txid,
            Duration::from_millis(200),
            a_flag.clone(),
        )
        .await;
        let b = spawn_echo_flag_peer_on(
            "127.0.0.1",
            magic,
            txid,
            Duration::from_millis(200),
            b_flag.clone(),
        )
        .await;
        let c = spawn_echo_flag_peer_on(
            "127.0.0.1",
            magic,
            txid,
            Duration::from_millis(200),
            c_flag.clone(),
        )
        .await;
        let endpoints = vec![a, b, c];
        let r1 = one_first_with(magic, &endpoints, &tx, None, Duration::from_millis(1500)).await;
        assert_eq!(r1, Ok(txid));
        assert!(
            a_flag.load(Ordering::SeqCst),
            "the first send writes the top peer"
        );
        assert!(!b_flag.load(Ordering::SeqCst), "the ear is never written");
        assert!(
            !c_flag.load(Ordering::SeqCst),
            "an independent echo ends the send before the relay"
        );
        let r2 = one_first_with(magic, &endpoints, &tx, None, Duration::from_millis(1500)).await;
        assert_eq!(r2, Ok(txid));
        assert!(
            b_flag.load(Ordering::SeqCst),
            "the rebroadcast starts at the next peer"
        );
    }

    /// The first peer and the listener (last, on another /16) stay quiet
    /// for the wait: the tx is relayed to the other peers through
    /// `broadcast_tx` (each opened; the echo makes it Accepted).
    #[tokio::test]
    async fn one_first_relays_when_the_first_peer_is_quiet() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_302);
        let first = spawn_mock_peer(magic, vec![]).await;
        let mut rest = Vec::new();
        let mut opens = Vec::new();
        for _ in 0..3 {
            let (ep, n) =
                spawn_counting_peer_on("127.0.0.1", magic, vec![inv_frame(magic, txid)]).await;
            rest.push(ep);
            opens.push(n);
        }
        let mut endpoints = vec![first];
        endpoints.extend(rest);
        endpoints.push(spawn_tx_flag_peer_on("127.9.0.1", magic, vec![]).await.0);
        let t0 = std::time::Instant::now();
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_millis(300)).await;
        assert_eq!(r, Ok(txid));
        assert!(t0.elapsed().as_secs() < 20, "{:?}", t0.elapsed());
        for n in opens {
            assert!(
                n.load(std::sync::atomic::Ordering::SeqCst) >= 1,
                "not relayed"
            );
        }
        assert_eq!(take_send_notes(txid), SendNotes::default());
    }

    /// A 0x12 reject from the first peer (it holds the tx, or the same
    /// name sits in its mempool) is not a refusal: the relay still runs.
    #[tokio::test]
    async fn one_first_duplicate_reject_is_not_a_refusal() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_303);
        let first = spawn_mock_peer(
            magic,
            vec![reject_frame_code(
                magic,
                txid,
                REJECT_DUPLICATE,
                "asset-dup",
            )],
        )
        .await;
        let mut endpoints = vec![first];
        let mut opens = Vec::new();
        for _ in 0..3 {
            let (ep, n) =
                spawn_counting_peer_on("127.0.0.1", magic, vec![inv_frame(magic, txid)]).await;
            endpoints.push(ep);
            opens.push(n);
        }
        endpoints.push(spawn_tx_flag_peer_on("127.9.0.1", magic, vec![]).await.0);
        let r = one_first_with(magic, &endpoints, &tx, None, Duration::from_secs(5)).await;
        assert_eq!(r, Ok(txid));
        for n in opens {
            assert!(
                n.load(std::sync::atomic::Ordering::SeqCst) >= 1,
                "not relayed"
            );
        }
        let _ = take_send_notes(txid);
    }

    /// P6-X28 (a1F F2 / a1G F1): both written senders reject but sit on ONE
    /// /16 (the pair `pick_listener` makes the senders) — one network
    /// area's word, so not `Rejected`. The only unused peer shares the
    /// listener's /16: no second opinion, Unconfirmed at once with the
    /// reason and WITHOUT the one-peer note (two peers took the write).
    /// Before the card: `Rejected`.
    #[tokio::test]
    async fn two_same_subnet_rejects_with_no_other_subnet_peer_are_unconfirmed() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_203);
        let p0 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p1 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p2 = spawn_mock_peer_on("127.9.0.1", magic, vec![], Duration::ZERO).await;
        let (near, near_touched) = spawn_untouched_peer("127.9.0.1").await;

        let t0 = std::time::Instant::now();
        let r = send_fixed_second(magic, &[p0, p1, p2], &tx, third, &[], &[near]).await;
        assert_eq!(r, Ok(txid), "two rejects from one /16 do not fail the send");
        assert!(t0.elapsed().as_secs() < 20, "at once: {:?}", t0.elapsed());
        assert_eq!(
            take_send_notes(txid),
            SendNotes {
                unconfirmed: true,
                one_peer: false,
                reject_reason: Some("tx: bad-txns".into()),
            }
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !near_touched.load(std::sync::atomic::Ordering::SeqCst),
            "a peer on the listener's /16 is never asked"
        );
    }

    /// P6-X28 (a1F F2): two same-/16 senders reject → the second opinion is
    /// asked on another /16, and its reject makes it `Rejected` (two /16s
    /// agree). Before the card the pair decided alone and the other-subnet
    /// peer was never connected.
    #[tokio::test]
    async fn two_same_subnet_rejects_ask_a_second_opinion_on_another_subnet() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_208);
        let p0 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p1 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p2 = spawn_mock_peer_on("127.9.0.1", magic, vec![], Duration::ZERO).await;
        let (far, far_opens) = spawn_counting_peer_on(
            "127.8.0.1",
            magic,
            vec![reject_frame(magic, txid, "second-says-no")],
        )
        .await;

        let t0 = std::time::Instant::now();
        let e = send_fixed_second(magic, &[p0, p1, p2], &tx, third, &[], &[far])
            .await
            .unwrap_err();
        assert!(matches!(e, BroadcastError::Rejected { .. }), "got {e:?}");
        assert!(t0.elapsed().as_secs() < 20, "at once: {:?}", t0.elapsed());
        assert_eq!(
            far_opens.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the other-subnet peer was asked"
        );
        assert_eq!(take_send_notes(txid), SendNotes::default());
    }

    /// P6-X28 (a1N Q1 point 3): the second opinion also skips the FAILED
    /// sender's /16 — one operator's broken sender plus its neighbour must
    /// not cast the second vote. The only candidate shares that /16: no
    /// second opinion, Unconfirmed at once with the one-peer note.
    #[tokio::test]
    async fn the_second_opinion_skips_the_failed_senders_subnet() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_204);
        let p0 = spawn_mock_peer_on("127.7.0.1", magic, vec![], Duration::ZERO).await;
        let p1 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let (near, near_touched) = spawn_untouched_peer("127.7.0.1").await;

        let t0 = std::time::Instant::now();
        let r = send_fixed_second(magic, &[p0, p1, p2], &tx, third, &[0], &[near]).await;
        assert_eq!(r, Ok(txid));
        assert!(t0.elapsed().as_secs() < 20, "at once: {:?}", t0.elapsed());
        assert_eq!(
            take_send_notes(txid),
            SendNotes {
                unconfirmed: true,
                one_peer: true,
                reject_reason: Some("tx: bad-txns".into()),
            }
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !near_touched.load(std::sync::atomic::Ordering::SeqCst),
            "a peer on the failed sender's /16 is never asked"
        );
    }

    /// P6-X28 (a1G F6): the second-opinion peer took the write but its
    /// `SecondWritten` has not reached the coordinator when the deadline
    /// fires (held back past the budget here): two peers took the tx, so
    /// the Unconfirmed send carries NO one-peer note. Before the card the
    /// note read the message, not the write, and said "one peer only".
    #[tokio::test]
    async fn a_second_write_completed_at_the_deadline_drops_the_one_peer_note() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_209);
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let (far, far_opens) = spawn_counting_peer_on("127.8.0.1", magic, vec![]).await;

        let r = send_fixed_second_after(
            magic,
            &[p0, p1, p2],
            &tx,
            third,
            &[0],
            &[far],
            BROADCAST_TIMEOUT + Duration::from_secs(10),
        )
        .await;
        assert_eq!(r, Ok(txid));
        assert_eq!(far_opens.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            take_send_notes(txid),
            SendNotes {
                unconfirmed: true,
                one_peer: false,
                reject_reason: Some("tx: bad-txns".into()),
            },
            "the second peer took the write: not \"one peer only\""
        );
    }

    /// P6-X28 (a1G F2): the reported reason classifies as a fee refusal
    /// (the GUI's Priority offer) only when BOTH rejects are fee rejects.
    /// A fee reject (0x42) plus an inputs-spent reject reports the non-fee
    /// reason, whatever arrived first; two fee rejects report a fee reason.
    #[tokio::test]
    async fn a_fee_reason_is_reported_only_when_both_rejects_are_fee_rejects() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_205);
        let p0 = spawn_mock_peer(
            magic,
            vec![reject_frame_code(
                magic,
                txid,
                0x42,
                "min relay fee not met",
            )],
        )
        .await;
        let p1 = spawn_mock_peer_on(
            "127.7.0.1",
            magic,
            vec![reject_frame_code(
                magic,
                txid,
                0x10,
                "bad-txns-inputs-missingorspent",
            )],
            Duration::from_millis(500),
        )
        .await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        match send_fixed(magic, &[p0, p1.clone(), p2], &tx, third).await {
            Err(BroadcastError::Rejected {
                endpoint,
                reason,
                fee,
            }) => {
                assert_eq!(reason, "tx: bad-txns-inputs-missingorspent");
                assert_eq!(endpoint, format!("{}:{}", p1.0, p1.1));
                assert!(!reason.contains("fee"), "no fee reason: {reason}");
                assert!(!fee, "one non-fee code: not a fee refusal");
            }
            other => panic!("expected Rejected, got {other:?}"),
        }

        let (tx, txid) = test_tx_n(40_206);
        let p0 = spawn_mock_peer(
            magic,
            vec![reject_frame_code(magic, txid, 0x42, "mempool full")],
        )
        .await;
        let p1 = spawn_mock_peer_on(
            "127.7.0.1",
            magic,
            vec![reject_frame_code(
                magic,
                txid,
                0x42,
                "min relay fee not met",
            )],
            Duration::from_millis(500),
        )
        .await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        match send_fixed(magic, &[p0, p1, p2], &tx, third).await {
            Err(BroadcastError::Rejected { reason, fee, .. }) => {
                assert_eq!(reason, "tx: mempool full", "two fee rejects: a fee reason");
                assert!(fee, "two fee codes: a fee refusal");
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    /// One `Rejected` from two senders on two /16s: p0 (127.0.0.1) answers
    /// `first`, p1 (127.7.0.1) answers `second` 500 ms later.
    async fn two_subnet_rejects(n: u32, first: (u8, &str), second: (u8, &str)) -> BroadcastError {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(n);
        let p0 = spawn_mock_peer(
            magic,
            vec![reject_frame_code(magic, txid, first.0, first.1)],
        )
        .await;
        let p1 = spawn_mock_peer_on(
            "127.7.0.1",
            magic,
            vec![reject_frame_code(magic, txid, second.0, second.1)],
            Duration::from_millis(500),
        )
        .await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        send_fixed(magic, &[p0, p1, p2], &tx, third)
            .await
            .expect_err("two /16s refused it")
    }

    /// P6-X83 (a1 GPT part1 F4): the fee flag is the wire code's, never the
    /// text's. A fee code (0x42) plus a non-fee code (0x10) whose text reads
    /// like a fee refusal ("mempool full") is NOT a fee refusal, in both
    /// arrival orders; two fee codes with text outside Core's list ARE one.
    /// Red before: the first case was fee-classified (the text matched), and
    /// the second reported an unknown text that nothing read as a fee.
    #[tokio::test]
    async fn the_fee_flag_follows_the_wire_code_not_the_text() {
        for (n, first, second) in [
            (
                40_301,
                (0x42, "min relay fee not met"),
                (0x10, "mempool full"),
            ),
            (
                40_302,
                (0x10, "mempool full"),
                (0x42, "min relay fee not met"),
            ),
        ] {
            match two_subnet_rejects(n, first, second).await {
                BroadcastError::Rejected { reason, fee, .. } => {
                    assert_eq!(reason, "tx: mempool full", "the non-fee code's vote");
                    assert!(
                        !fee,
                        "a non-fee code is never a fee refusal: {first:?} {second:?}"
                    );
                }
                other => panic!("expected Rejected, got {other:?}"),
            }
        }
        match two_subnet_rejects(40_303, (0x42, "fee rule 7"), (0x42, "fee rule 9")).await {
            BroadcastError::Rejected { reason, fee, .. } => {
                assert_eq!(reason, "tx: fee rule 7", "the first vote's text");
                assert!(fee, "two fee codes are a fee refusal whatever the text");
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    /// P6-X83 (a1 Fable F3): a written sender that streams `inv` frames for
    /// our txid writes ONE "ignoring inv from sender" line per send, not one
    /// per frame; the frames still never count as the echo (Unconfirmed at
    /// the deadline). Red before: one line per frame (1,000).
    #[tokio::test]
    async fn a_sender_streaming_invs_logs_once() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_304);
        let p0 = spawn_mock_peer(magic, vec![inv_frame(magic, txid); 1_000]).await;
        let p1 = spawn_mock_peer(magic, vec![]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let r = send_fixed(magic, &[p0, p1, p2], &tx, third).await;
        assert_eq!(r, Ok(txid));
        assert!(take_unconfirmed(txid), "a sender's inv is never the echo");
        let lines = SENDER_INV_LOGS
            .lock()
            .expect("the log counter")
            .get(&txid)
            .copied()
            .unwrap_or(0);
        assert_eq!(lines, 1, "one line per peer per send");
    }

    /// P6-X28 (a1F Q1, a1N Q1): a 0x12 reject (txn-mempool-conflict,
    /// txn-already-in-mempool, txn-already-known) says the network holds
    /// this tx or a competing spend, so it never counts toward `Rejected`
    /// (whose undo would free the coins): the send ends Unconfirmed at the
    /// deadline with that reason. Before the card: `Rejected`.
    #[tokio::test]
    async fn a_duplicate_code_reject_never_fails_the_send() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_207);
        let p0 = spawn_mock_peer(
            magic,
            vec![reject_frame_code(magic, txid, 0x12, "txn-mempool-conflict")],
        )
        .await;
        let p1 = spawn_mock_peer_on(
            "127.7.0.1",
            magic,
            vec![reject_frame_code(magic, txid, 0x10, "bad-txns")],
            Duration::from_millis(300),
        )
        .await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let r = send_fixed(magic, &[p0, p1, p2], &tx, third).await;
        assert_eq!(r, Ok(txid), "a 0x12 reject never fails the send");
        assert_eq!(
            take_send_notes(txid),
            SendNotes {
                unconfirmed: true,
                one_peer: false,
                reject_reason: Some("tx: txn-mempool-conflict".into()),
            }
        );
    }

    /// P6-X28 (a1F F4 / a1G F5): the reject reason is cleaned and capped
    /// once, where it is decoded — printable ASCII, at most 120 characters
    /// — so every stderr line, the notes and the error carry that text.
    #[test]
    fn classify_cleans_and_caps_the_reason() {
        let magic = Params::REGTEST.magic;
        let our = Hash256::from_stored([0x11; 32]);
        let reason = format!("a\n\x1b[2K\u{202E}{}", "x".repeat(5_000));
        let raw = frame_bytes(
            magic,
            "reject",
            &Payload::Reject(rl_p2p::session::Reject {
                message: "tx".into(),
                code: 0x42,
                reason,
                hash: Some(our),
            }),
        );
        let Obs::Rejected { code, reason } = classify(&raw, &our) else {
            panic!("a reject for our txid");
        };
        assert_eq!(code, REJECT_INSUFFICIENTFEE, "the wire code is kept");
        assert!(reason.len() <= 120, "capped: {} bytes", reason.len());
        assert!(
            reason.chars().all(|c| c.is_ascii_graphic() || c == ' '),
            "printable ASCII only: {reason:?}"
        );
        assert!(reason.starts_with("tx: a[2Kxxx"), "{reason:?}");
    }

    /// P6-X28 (a1N F2): a repeated endpoint is opened once, so two written
    /// slots are always two distinct peers (`written` and the write count
    /// cannot disagree).
    #[tokio::test]
    async fn a_repeated_endpoint_is_opened_once() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_201);
        let echo = vec![inv_frame(magic, txid)];
        let (p0, n0) = spawn_counting_peer_on("127.0.0.1", magic, echo.clone()).await;
        let (p1, n1) = spawn_counting_peer_on("127.0.0.1", magic, echo.clone()).await;
        let (p2, n2) = spawn_counting_peer_on("127.0.0.1", magic, echo).await;

        let r = broadcast_tx(magic, &[p0.clone(), p0, p1, p2], &tx, None).await;
        assert_eq!(r, Ok(txid));
        let opens = [n0, n1, n2].map(|n| n.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(opens, [1, 1, 1], "one connection per distinct endpoint");
        assert_eq!(take_send_notes(txid), SendNotes::default());
    }

    /// P6-X28 (a1F F5): a later broadcast of the SAME tx (the 10-minute
    /// rebroadcast) starts its walk behind the endpoints the previous one
    /// walked, so it reaches other peers; the first send of a tx still
    /// starts at the top of the list (the best peers).
    #[tokio::test]
    async fn a_second_broadcast_of_one_tx_starts_behind_the_first_walk() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_202);
        let echo = vec![inv_frame(magic, txid)];
        let mut eps = Vec::new();
        let mut counts = Vec::new();
        for _ in 0..6 {
            let (ep, n) = spawn_counting_peer_on("127.0.0.1", magic, echo.clone()).await;
            eps.push(ep);
            counts.push(n);
        }
        let opens = || {
            counts
                .iter()
                .map(|n| n.load(std::sync::atomic::Ordering::SeqCst))
                .collect::<Vec<_>>()
        };
        assert_eq!(broadcast_tx(magic, &eps, &tx, None).await, Ok(txid));
        assert_eq!(
            opens(),
            [1, 1, 1, 0, 0, 0],
            "the first send walks from the top"
        );
        assert_eq!(broadcast_tx(magic, &eps, &tx, None).await, Ok(txid));
        assert_eq!(
            opens(),
            [1, 1, 1, 1, 1, 1],
            "the rebroadcast starts behind it"
        );
        let _ = take_send_notes(txid);
    }

    /// P6-V40b: both writes succeed, the listener echoes → Accepted with no
    /// note at all (nothing left in the map either).
    #[tokio::test]
    async fn both_writes_ok_and_listener_echo_has_no_note() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_001);
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![]).await;
        let p2 = spawn_mock_peer(magic, vec![inv_frame(magic, txid)]).await;

        let r = send_fixed(magic, &[p0, p1, p2], &tx, third).await;
        assert_eq!(r, Ok(txid));
        assert_eq!(take_send_notes(txid), SendNotes::default(), "no note");
    }

    /// P6-V40b: one sender's write fails and nothing echoes by the deadline
    /// → Unconfirmed AND the one-peer note.
    #[tokio::test]
    async fn one_write_ok_and_no_echo_is_unconfirmed_with_the_one_peer_note() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(40_003);
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;

        let r = send_fixed_broken(magic, &[p0, p1, p2], &tx, third, &[1]).await;
        assert_eq!(r, Ok(txid));
        assert_eq!(
            take_send_notes(txid),
            SendNotes {
                unconfirmed: true,
                one_peer: true,
                reject_reason: None,
            }
        );
    }

    /// P6-G03: the listener's `inv` of our txid → Accepted (happy path).
    #[tokio::test]
    async fn listener_echo_is_accepted() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx();
        let _ = take_unconfirmed(txid);
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![]).await;
        let p2 = spawn_mock_peer(magic, vec![inv_frame(magic, txid)]).await;

        let t0 = std::time::Instant::now();
        let r = send_fixed(magic, &[p0, p1, p2], &tx, third).await;
        assert_eq!(r, Ok(txid));
        assert!(t0.elapsed().as_secs() < 30, "the echo ends the wait early");
        assert!(!take_unconfirmed(txid), "a listener echo is Accepted");
    }

    /// P6-F002 item 2/3: the tx reached a peer but was never echoed within
    /// the budget -> Unconfirmed: `Core::confirm` returns `Ok(txid)` and the
    /// recording layer sees the flag (records it like a success + warns),
    /// never "failed". (Main returned a `NoEcho` error here.)
    #[tokio::test]
    async fn silent_peers_are_unconfirmed_not_failed() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx();
        let _ = take_unconfirmed(txid); // clear any stale flag
        let p0 = spawn_mock_peer(magic, vec![]).await;
        let p1 = spawn_mock_peer(magic, vec![]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let endpoints = vec![p0, p1, p2];

        let r = broadcast_tx(magic, &endpoints, &tx, None).await;
        assert_eq!(r, Ok(txid));
        assert!(
            take_unconfirmed(txid),
            "a sent-but-unechoed tx must carry the unconfirmed flag"
        );
    }

    /// P6-G03: a forged `islock` for our txid (zero signature) from a
    /// sender is ignored — this path cannot verify a quorum signature; the
    /// mempool watcher confirms locks later. → Unconfirmed (flag set).
    /// Main accepted any lock naming our txid.
    #[tokio::test]
    async fn forged_sender_islock_is_ignored() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx();
        let _ = take_unconfirmed(txid);
        let lock = Payload::IsLock(IsLockPayload::IsLock(rl_p2p::IsLock {
            inputs: vec![],
            txid,
            signature: [0; 96],
        }));
        let frame = frame_bytes(magic, "islock", &lock);
        let p0 = spawn_mock_peer(magic, vec![frame]).await;
        let p1 = spawn_mock_peer(magic, vec![]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;

        let r = send_fixed(magic, &[p0, p1, p2], &tx, third).await;
        assert_eq!(r, Ok(txid));
        assert!(
            take_unconfirmed(txid),
            "an unverified lock must not count as Accepted"
        );
    }

    /// [`spawn_mock_peer`] that also reports when its connection closes:
    /// after the handshake and `preset` it reads until EOF, then fires the
    /// returned receiver.
    async fn spawn_mock_peer_watching_close(
        magic: [u8; 4],
        preset: Vec<Vec<u8>>,
    ) -> ((String, u16), tokio::sync::oneshot::Receiver<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let Ok((stream, _peer)) = listener.accept().await else {
                return;
            };
            let cfg = HandshakeConfig::new(magic);
            let mut hs = Handshake::new(stream, cfg);
            if hs.start(Duration::from_secs(15)).await.is_err() {
                return;
            }
            let mut s = hs.into_inner();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for f in &preset {
                if s.write_all(f).await.is_err() {
                    return;
                }
            }
            let mut buf = [0u8; 1024];
            loop {
                match tokio::time::timeout(Duration::from_secs(60), s.read(&mut buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) => {
                        let _ = closed_tx.send(());
                        return;
                    }
                    Ok(Ok(_)) => {}
                    // Still open after 60 s: give up (the test's 5 s wait fails first).
                    Err(_) => return,
                }
            }
        });
        ((addr.ip().to_string(), addr.port()), closed_rx)
    }

    /// P6-F002-R note 2: the per-peer readers end with the send. The
    /// listener's echo ends the wait at once while the senders stay silent;
    /// every mock peer must then see its connection close. Before, a reader
    /// on a silent peer stayed blocked in `read_frame` and held the
    /// connection open until that peer sent another frame. (P6-G03: the
    /// early end is now the listener's echo, not a lock.)
    #[tokio::test]
    async fn every_connection_closes_when_the_send_returns() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx();
        let _ = take_unconfirmed(txid);
        let (p0, c0) = spawn_mock_peer_watching_close(magic, vec![]).await;
        let (p1, c1) = spawn_mock_peer_watching_close(magic, vec![]).await;
        let (p2, c2) = spawn_mock_peer_watching_close(magic, vec![inv_frame(magic, txid)]).await;
        let endpoints = vec![p0, p1, p2];

        let r = send_fixed(magic, &endpoints, &tx, third).await;
        assert_eq!(r, Ok(txid));
        for (i, closed) in [c0, c1, c2].into_iter().enumerate() {
            assert!(
                matches!(
                    tokio::time::timeout(Duration::from_secs(5), closed).await,
                    Ok(Ok(()))
                ),
                "peer {i}'s connection is still open 5 s after the send returned"
            );
        }
    }

    /// P6-F002 item 4 end-to-end: an `islock` for ANOTHER txid does not end
    /// the wait — the send runs the full budget and comes back Unconfirmed
    /// (main returned `Ok` immediately on any islock).
    #[tokio::test]
    async fn foreign_islock_does_not_end_the_wait() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx();
        let _ = take_unconfirmed(txid);
        let other = Hash256::from_stored([0x22; 32]);
        let lock = Payload::IsLock(IsLockPayload::IsLock(rl_p2p::IsLock {
            inputs: vec![],
            txid: other,
            signature: [0; 96],
        }));
        let frame = frame_bytes(magic, "islock", &lock);
        let p0 = spawn_mock_peer(magic, vec![frame]).await;
        let p1 = spawn_mock_peer(magic, vec![]).await;
        let p2 = spawn_mock_peer(magic, vec![]).await;
        let endpoints = vec![p0, p1, p2];

        let r = broadcast_tx(magic, &endpoints, &tx, None).await;
        assert_eq!(r, Ok(txid));
        assert!(
            take_unconfirmed(txid),
            "a foreign islock must not end the wait as success"
        );
    }

    /// P3-G-F2 harness test (mirrors `rl-core/tests/send.rs`, a separate
    /// test crate whose helpers are not importable here). Test helpers
    /// panic on failure (clippy.toml intent).
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    mod f2 {
        use super::*;
        use rl_primitives::Decodable;
        use rl_primitives::address::Address;
        use rl_primitives::encoding::Decoder;
        use rl_primitives::hash::Hash160;
        use rl_primitives::sighash::{SighashFlags, legacy_sighash};
        use rl_primitives::tx::{OutPoint, TxIn, TxOut};
        use secp256k1::{Secp256k1, SecretKey};
        use std::path::PathBuf;
        use std::process::{Command, Output};

        fn repo_root() -> PathBuf {
            let mut d = std::env::current_dir().expect("cwd");
            loop {
                if d.join("tools/regtest").is_dir() {
                    return d;
                }
                match d.parent() {
                    Some(p) => d = p.to_path_buf(),
                    None => panic!("no repo root with tools/regtest above {d:?}"),
                }
            }
        }

        /// `cargo xtask regtest <verb> <args…>` from the repo root.
        fn xtask_regtest(verb: &str, extra: &[&str]) -> Output {
            let mut args = vec!["run", "--package", "xtask", "--", "regtest", verb];
            args.extend_from_slice(extra);
            Command::new("cargo")
                .args(&args)
                .current_dir(repo_root())
                .output()
                .unwrap_or_else(|e| panic!("spawn cargo xtask regtest {verb}: {e}"))
        }

        fn parse_json(s: &str) -> serde_json::Value {
            serde_json::from_slice(s.as_bytes()).unwrap_or_else(|e| panic!("json: {e}"))
        }

        fn hex_decode(s: &str) -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex byte"))
                .collect()
        }

        /// The env description written by `regtest up` (faucet + nodes).
        fn regtest_env() -> serde_json::Value {
            let p = repo_root().join("tools/regtest/regtest-env.json");
            let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| {
                panic!("read {}: {e} (run `cargo xtask regtest up`)", p.display())
            });
            parse_json(&raw)
        }

        fn mempool_ids() -> Vec<String> {
            let m = xtask_regtest("rpc", &["0", "getrawmempool"]);
            assert!(
                m.status.success(),
                "getrawmempool failed:\n{}",
                String::from_utf8_lossy(&m.stderr)
            );
            let v = parse_json(&String::from_utf8_lossy(&m.stdout));
            v.as_array()
                .expect("mempool array")
                .iter()
                .map(|t| t.as_str().expect("txid").to_string())
                .collect()
        }

        /// A P2PKH `scriptPubKey` for `h160` (76 a9 14 <20> 88 ac).
        fn p2pkh_script(h160: &Hash160) -> Vec<u8> {
            let mut s = vec![0x76u8, 0xa9, 0x14];
            s.extend_from_slice(h160.as_bytes());
            s.push(0x88);
            s.push(0xac);
            s
        }

        #[tokio::test]
        async fn dead_peer_ahead_of_live_seeds_still_broadcasts() {
            // P3-G-F2 decision 7: a dead peer listed AHEAD of the live
            // regtest smartnodes must not sink the broadcast — the walk
            // skips it (one stderr line) and the first two OPEN endpoints
            // send, the third open listens. Reverting the skip (take(3)
            // of the listed endpoints) turns this red: the connect to
            // 127.0.0.1:1 fails before any live peer is tried.
            //
            // Uses the EXISTING harness — the gate's precondition is a fresh
            // `cargo xtask regtest up` env before G0. Like the other live
            // tests, this one does not own the harness lifecycle: it skips
            // when no env is up and leaves it as found (the card's finish
            // step runs the final `regtest down`). Funding detection is a
            // mempool DIFF (before/after), so stale mempool entries do not
            // affect it.
            let st = xtask_regtest("status", &[]);
            let v = if st.status.success() {
                serde_json::from_slice(&st.stdout).unwrap_or_default()
            } else {
                serde_json::Value::Null
            };
            if v["up"].as_bool() != Some(true) {
                // P6-V42 (finding 070 item 5): the gates' skip marker, past
                // libtest's capture (it was a bare `SKIPPED:` line no gate
                // counted).
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "E2E-SKIP: dead_peer_ahead_of_live_seeds_still_broadcasts: no live regtest env (run `cargo xtask regtest up`)"
                );
                return;
            }
            let env = regtest_env();
            let smart: Vec<(String, u16)> = env["nodes"]
                .as_array()
                .expect("env nodes")
                .iter()
                .filter(|n| n["role"] == "smartnode")
                .take(3)
                .map(|n| {
                    (
                        "127.0.0.1".to_string(),
                        n["p2p_port"].as_u64().expect("p2p") as u16,
                    )
                })
                .collect();
            assert!(
                smart.len() == 3,
                "the env needs three smartnodes for the broadcast: {env}"
            );

            // Fund our own P2PKH address from the faucet (1 RTM) + mine one
            // block.
            let secp = Secp256k1::new();
            let sk = SecretKey::from_slice(&[7u8; 32]).expect("test key");
            let pk33 = sk.public_key(&secp).serialize();
            let h160 = Hash160::of(&pk33);
            let own_script = p2pkh_script(&h160);
            let addr = Address::p2pkh(h160).display(&Params::REGTEST);
            let before = mempool_ids();
            let f = xtask_regtest("fund", &[&addr, "1"]);
            assert!(
                f.status.success(),
                "fund failed:\n{}",
                String::from_utf8_lossy(&f.stderr)
            );
            let after = mempool_ids();
            let new: Vec<String> = after
                .iter()
                .filter(|t| !before.contains(t))
                .cloned()
                .collect();
            assert_eq!(
                new.len(),
                1,
                "expected exactly one new mempool tx after funding: before={before:?} after={after:?}"
            );
            let funding_txid = new[0].clone();
            let m = xtask_regtest("mine", &["1"]);
            assert!(
                m.status.success(),
                "mine failed:\n{}",
                String::from_utf8_lossy(&m.stderr)
            );

            // The funding tx; find the vout paying our script.
            let raw = xtask_regtest("rpc", &["0", "getrawtransaction", &funding_txid, "true"]);
            assert!(
                raw.status.success(),
                "getrawtransaction failed:\n{}",
                String::from_utf8_lossy(&raw.stderr)
            );
            let txv = parse_json(&String::from_utf8_lossy(&raw.stdout));
            let bytes = hex_decode(txv["hex"].as_str().expect("funding tx hex"));
            let funding: RawTx = RawTx::decode(&mut Decoder::new(&bytes))
                .unwrap_or_else(|e| panic!("decode funding tx: {e}"));
            let (vout, value) = funding
                .outputs
                .iter()
                .enumerate()
                .find(|(_, o)| o.script == own_script)
                .map(|(i, o)| (i as u32, o.value))
                .expect("funding pays our P2PKH script");

            // Hand-build the signed spend mirroring the suite's shape:
            // version 2, tx_type 0, one P2PKH input, 0.5 RTM to a second
            // address, change back to us, 10 k sat fee.
            let sk2 = SecretKey::from_slice(&[8u8; 32]).expect("dest key");
            let dest_script = p2pkh_script(&Hash160::of(&sk2.public_key(&secp).serialize()));
            const FEE: u64 = 10_000;
            let mut spend = RawTx {
                version: 2,
                tx_type: 0,
                inputs: vec![TxIn {
                    prev_out: OutPoint {
                        txid: Hash256::from_display_hex(&funding_txid).expect("funding txid"),
                        vout,
                    },
                    script_sig: vec![],
                    sequence: 0xFFFF_FFFF,
                }],
                outputs: vec![
                    TxOut {
                        value: 50_000_000,
                        script: dest_script,
                    },
                    TxOut {
                        value: value - 50_000_000 - FEE,
                        script: own_script.clone(),
                    },
                ],
                nlocktime: 0,
                extra_payload: vec![],
            };
            let digest = legacy_sighash(&spend, 0, &[&own_script], SighashFlags::ALL);
            let sig = rl_primitives::ecdsa::sign(digest.as_bytes(), &sk).expect("sign");
            let mut script_sig = Vec::new();
            script_sig.push((sig.len() + 1) as u8);
            script_sig.extend_from_slice(&sig);
            script_sig.push(0x01); // SIGHASH_ALL
            script_sig.push(pk33.len() as u8);
            script_sig.extend_from_slice(&pk33);
            spend.inputs[0].script_sig = script_sig;

            // The dead peer goes FIRST: take(3) dies on it; the walk skips
            // it and still opens the three smartnodes.
            let mut endpoints: Vec<(String, u16)> = vec![("127.0.0.1".into(), 1)];
            endpoints.extend_from_slice(&smart);
            let txid = broadcast_tx(Params::REGTEST.magic, &endpoints, &spend, None)
                .await
                .unwrap_or_else(|e| panic!("broadcast with dead peer ahead: {e}"));
            assert_eq!(txid, spend.txid());

            // It really relayed: the node's mempool carries the txid.
            let mem = mempool_ids();
            assert!(
                mem.contains(&spend.txid().to_display_hex()),
                "mempool missing the broadcast txid: {mem:?}"
            );

            // Leave the harness as found (env up, full mode): the remaining
            // live tests need it, and the card's finish step runs the final
            // `cargo xtask regtest down`.
        }
    }

    // ------------------------------------------------------------------
    // P6-X119: a payment must not wait on dead or slow peers one after the
    // other (rc.3, PAYMENT PATH). One helper, `open_ahead`, opens the needed
    // peers ahead of the slow ones; `broadcast_tx` (want 3), `one_first_with`
    // (want 1) and `open_ear` (want 1) all use it.
    // ------------------------------------------------------------------

    /// A peer that accepts the TCP connection and then holds it open without
    /// ever answering the handshake (a dead peer whose connect succeeds but
    /// whose `version` never arrives). Each connection is held for the whole
    /// test so the send's handshake read blocks until its budget.
    async fn spawn_silent_peer(host: &str) -> (String, u16) {
        let listener = tokio::net::TcpListener::bind((host, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    // Hold the connection open and silent (no version frame):
                    // the send's handshake read blocks on it until its budget.
                    let keeper = stream;
                    tokio::time::sleep(Duration::from_secs(300)).await;
                    drop(keeper);
                });
            }
        });
        (addr.ip().to_string(), addr.port())
    }

    /// [`spawn_tx_flag_peer_on`] that waits `delay` before it even starts the
    /// handshake — a slow peer (P6-X119 test 3). If the send abandons it
    /// before `delay` elapses, the handshake never completes and `got` stays
    /// unset.
    async fn spawn_slow_peer_on(
        host: &str,
        magic: [u8; 4],
        delay: Duration,
        got: Arc<AtomicBool>,
    ) -> (String, u16) {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind((host, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (magic, delay, got) = (magic, delay, got.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let mut hs = Handshake::new(stream, HandshakeConfig::new(magic));
                    if hs.start(Duration::from_secs(15)).await.is_err() {
                        return;
                    }
                    let mut s = hs.into_inner();
                    let (mut seen, mut buf) = (Vec::new(), [0u8; 1024]);
                    while let Ok(n) = s.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        seen.extend_from_slice(&buf[..n]);
                        if seen.windows(12).any(|w| w == b"tx\0\0\0\0\0\0\0\0\0\0") {
                            got.store(true, Ordering::SeqCst);
                        }
                    }
                });
            }
        });
        (addr.ip().to_string(), addr.port())
    }

    /// Poll until at least `want` of `flags` read true, or the deadline passes
    /// (returning the count reached). A fixed sleep is load-fragile (a sender's
    /// reader task may not be scheduled in time); waiting on the condition is
    /// not.
    async fn count_true(flags: &[Arc<AtomicBool>], want: usize, deadline: Duration) -> usize {
        let start = std::time::Instant::now();
        loop {
            let n = flags.iter().filter(|f| f.load(Ordering::SeqCst)).count();
            if n >= want || start.elapsed() > deadline {
                return n;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// 1. Four peers that accept and never answer, in front of three good
    /// ones: the send ends under 8 s and the three good ones have the tx.
    /// (The old sequential walk opened the four silent peers one after the
    /// other, each to its full 30 s handshake budget, before trying a good
    /// one — about two minutes.)
    #[tokio::test]
    async fn silent_peers_in_front_do_not_hold_up_the_payment() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(119_101);
        let mut eps: Vec<(String, u16)> = Vec::new();
        for _ in 0..4 {
            eps.push(spawn_silent_peer("127.0.0.1").await);
        }
        let mut got: Vec<Arc<AtomicBool>> = Vec::new();
        for _ in 0..3 {
            let flag = Arc::new(AtomicBool::new(false));
            eps.push(
                spawn_echo_flag_peer_on("127.0.0.1", magic, txid, Duration::ZERO, flag.clone())
                    .await,
            );
            got.push(flag);
        }
        let t0 = std::time::Instant::now();
        let res =
            tokio::time::timeout(Duration::from_secs(9), broadcast_tx(magic, &eps, &tx, None))
                .await;
        let elapsed = t0.elapsed();
        let h = match res {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => panic!("send errored: {e}"),
            Err(_) => panic!("send did not end within 9 s (took {elapsed:?})"),
        };
        assert_eq!(h, txid);
        assert!(
            elapsed < Duration::from_secs(8),
            "the send waited on the silent peers: {elapsed:?}"
        );
        // Two of the three good peers are the written senders; the third is
        // the unwritten echo listener (it learns the tx via relay in a real
        // network, `send_and_watch`). So exactly two received the `tx` frame
        // directly — proving the send reached the live peers, not the silent
        // ones.
        // Wait for the two senders' readers to register the tx (a fixed sleep
        // is load-fragile).
        let got2 = count_true(&got, 2, Duration::from_secs(3)).await;
        assert_eq!(
            got2, 2,
            "the two good senders must have the tx (the third is the echo listener)"
        );
    }

    /// 2. All seven alive: exactly three connections get past the handshake
    /// with a use — the first three of the list, when they answer at once —
    /// and no other peer receives a `tx` frame. (Two of the three opened are
    /// the written senders; the third is the unwritten echo listener.)
    #[tokio::test]
    async fn all_alive_opens_exactly_the_first_three() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(119_201);
        let mut eps: Vec<(String, u16)> = Vec::new();
        let mut got: Vec<Arc<AtomicBool>> = Vec::new();
        for _ in 0..7 {
            let flag = Arc::new(AtomicBool::new(false));
            eps.push(
                spawn_echo_flag_peer_on("127.0.0.1", magic, txid, Duration::ZERO, flag.clone())
                    .await,
            );
            got.push(flag);
        }
        let h = broadcast_tx(magic, &eps, &tx, None)
            .await
            .unwrap_or_else(|e| panic!("broadcast: {e}"));
        assert_eq!(h, txid);
        // Of the three opened, exactly two are the written senders (the
        // third is the unwritten echo listener). Poll for the two senders to
        // register the tx.
        let head = count_true(&got[..3], 2, Duration::from_secs(3)).await;
        assert_eq!(
            head, 2,
            "the first three opened, two of them written the senders"
        );
        // Only the first three were opened: the other four never connected,
        // so none of them received the `tx`.
        let tail: Vec<bool> = got[3..].iter().map(|f| f.load(Ordering::SeqCst)).collect();
        assert_eq!(
            tail,
            vec![false; 4],
            "a peer beyond the first three received the tx: {tail:?}"
        );
    }

    /// 3a. A slow peer (it opens after 4 s) at index 0 is NOT used when three
    /// others open first, and receives no `tx`; the three fast ones do.
    #[tokio::test]
    async fn slow_peer_in_front_is_not_used_and_gets_no_tx() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx_n(119_301);
        let slow_flag = Arc::new(AtomicBool::new(false));
        let slow = spawn_slow_peer_on(
            "127.0.0.1",
            magic,
            Duration::from_secs(4),
            slow_flag.clone(),
        )
        .await;
        let mut eps: Vec<(String, u16)> = vec![slow];
        let mut got: Vec<Arc<AtomicBool>> = Vec::new();
        for _ in 0..3 {
            let flag = Arc::new(AtomicBool::new(false));
            eps.push(
                spawn_echo_flag_peer_on("127.0.0.1", magic, txid, Duration::ZERO, flag.clone())
                    .await,
            );
            got.push(flag);
        }
        // Two more alive peers, so the cut-off peer is not the only remainder.
        for _ in 0..2 {
            let flag = Arc::new(AtomicBool::new(false));
            eps.push(
                spawn_echo_flag_peer_on("127.0.0.1", magic, txid, Duration::ZERO, flag.clone())
                    .await,
            );
            got.push(flag);
        }
        let h = broadcast_tx(magic, &eps, &tx, None)
            .await
            .unwrap_or_else(|e| panic!("broadcast: {e}"));
        assert_eq!(h, txid);
        // The three fast peers opened; two of them are the written senders
        // (the third is the unwritten echo listener). Poll for the two
        // senders to register the tx.
        let head = count_true(&got[..3], 2, Duration::from_secs(3)).await;
        assert_eq!(
            head, 2,
            "the three fast peers opened, two of them written the senders"
        );
        // The slow peer was cut off before its 4 s handshake completed, so it
        // is never used and receives no `tx`.
        assert!(
            !slow_flag.load(Ordering::SeqCst),
            "the slow peer was used / got the tx"
        );
        // The two extras (indices 4,5) were never started.
        let tail: Vec<bool> = got[3..].iter().map(|f| f.load(Ordering::SeqCst)).collect();
        assert_eq!(
            tail,
            vec![false, false],
            "an extra peer received the tx: {tail:?}"
        );
    }

    /// 3b. The second-opinion list puts the never-started peers first (list
    /// order) and the cut-off ones last — so a slow peer abandoned at index 0
    /// sits at the END (P6-X119).
    #[test]
    fn second_opinion_rest_puts_the_cut_off_last() {
        let list: Vec<Endpoint> = (0..6)
            .map(|i| Endpoint::new("127.0.0.1".to_string(), 9000 + i as u16))
            .collect();
        // ok = [1,2,3] (the three used), failed = [], started = 4: never-
        // started = [4,5], cut-off = [0].
        let rest = second_opinion_rest(&list, &[1, 2, 3], &[], 4);
        assert_eq!(
            rest,
            vec![list[4].clone(), list[5].clone(), list[0].clone()],
            "never-started first (list order), then the cut-off"
        );
    }

    /// 4. Two good peers only, the rest refusing the connect:
    /// `NotEnoughOpen { n: 2 }`, and no peer received a `tx`.
    #[tokio::test]
    async fn two_good_and_the_rest_refused_is_not_enough_open() {
        let magic = Params::REGTEST.magic;
        let (tx, _txid) = test_tx_n(119_401);
        let (good0, got0) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let (good1, got1) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let mut eps: Vec<(String, u16)> = vec![good0, good1];
        for _ in 0..4 {
            eps.push(dead_endpoint("127.0.0.1"));
        }
        let r = broadcast_tx(magic, &eps, &tx, None).await;
        assert_eq!(r, Err(BroadcastError::NotEnoughOpen { n: 2 }), "{r:?}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!got0.load(Ordering::SeqCst), "a good peer got the tx");
        assert!(!got1.load(Ordering::SeqCst), "a good peer got the tx");
    }

    /// 5a. `one_first`: a mute (silent) peer in front costs about the
    /// [`OPEN_AHEAD`] tick (1.5 s), not its whole handshake budget, before
    /// the first live peer is opened.
    #[tokio::test]
    async fn one_first_mute_peer_in_front_costs_ahead_not_the_budget() {
        let magic = Params::REGTEST.magic;
        let (tx, _txid) = test_tx_n(119_501);
        let mute = spawn_silent_peer("127.0.0.1").await;
        let (good, good_got) = spawn_tx_flag_peer_on("127.0.0.1", magic, vec![]).await;
        let dead = dead_endpoint("127.0.0.1");
        let t0 = std::time::Instant::now();
        let r = one_first_with(
            magic,
            &[mute, good, dead],
            &tx,
            None,
            Duration::from_millis(100),
        )
        .await;
        let elapsed = t0.elapsed();
        assert!(r.is_ok(), "one_first: {r:?}");
        assert!(
            elapsed < Duration::from_secs(4),
            "the mute peer was waited on for its whole budget: {elapsed:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            good_got.load(Ordering::SeqCst),
            "the good peer did not get the tx"
        );
    }

    /// 5b. `one_first`: with the first peer alive, the open phase (want 1)
    /// opens ONLY that peer — no second connection is opened before its turn.
    /// Peers 1 and 2 stay untouched during the open phase (they are reached,
    /// if at all, only by the later relay).
    #[tokio::test]
    async fn one_first_no_second_open_before_the_first_peers_turn() {
        let magic = Params::REGTEST.magic;
        let first = spawn_mock_peer(magic, vec![]).await;
        let (a, a_opens) = spawn_counting_peer_on("127.0.0.1", magic, vec![]).await;
        let (b, b_opens) = spawn_counting_peer_on("127.0.0.1", magic, vec![]).await;
        let list = [
            Endpoint::new(first.0, first.1),
            Endpoint::new(a.0, a.1),
            Endpoint::new(b.0, b.1),
        ];
        let opened = open_ahead(magic, &list, 1, Proxy::None).await;
        assert_eq!(
            opened.started, 1,
            "a second connection was started before the first peer's turn"
        );
        assert_eq!(opened.ok.len(), 1);
        assert_eq!(opened.ok[0].0, 0, "the first peer must be the one opened");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            a_opens.load(Ordering::SeqCst),
            0,
            "peer 1 was opened during the open phase"
        );
        assert_eq!(
            b_opens.load(Ordering::SeqCst),
            0,
            "peer 2 was opened during the open phase"
        );
    }
}
