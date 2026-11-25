//! P2P transaction broadcast (PLAN §5.9) — P3-B3-2.
//!
//! [`broadcast_tx`] writes a signed raw tx to the two senders and reads
//! **all three** connections until the unwritten listener echoes the txid
//! as an `inv` (independent propagation). Each observation carries the
//! peer's role (P6-G03): a sender's `inv` is ignored, a reject ends the
//! send only when every written sender rejected our txid (a lone written
//! sender's reject first asks one second-opinion peer on another /16,
//! P6-X01 finding 110), and locks are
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

/// TCP connect budget per peer.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Whole-broadcast budget: handshakes + send + echo/lock wait.
pub const BROADCAST_TIMEOUT: Duration = Duration::from_secs(30);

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
    #[error("peer {endpoint} rejected the tx: {reason}")]
    Rejected { endpoint: String, reason: String },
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

/// Send `tx` to the senders, then read **all three** connections until the
/// unwritten listener echoes the txid as an `inv` (P6-F002 finding 002,
/// per-peer roles P6-G03).
///
/// At least three `host:port` endpoints must be supplied. The list is
/// walked in order and each failed open is skipped (one stderr line) until
/// three peers are open — fewer than three open is
/// [`BroadcastError::NotEnoughOpen`] with the count, and nothing is sent.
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
///   sender (distinct endpoints) has sent a `reject` for our txid, with the
///   first reason. A listener's reject, or one for another hash, is
///   ignored. A listener echo after a reject is still `Accepted`.
/// - One written sender never decides alone (P6-X01, finding 110): when
///   only one sender took the write and it rejects, the tx is written to
///   one **second-opinion** peer from the endpoints not used yet, on a /16
///   different from the rejecting sender's and the listener's
///   (`pick_second_opinion`). It is a written sender from then on, so
///   its reject makes the send `Rejected` (two written senders agree). No
///   such peer or a failed write is Unconfirmed with the one-peer note and
///   the reject reason. A second-opinion peer that took the write and did
///   not answer in the budget is Unconfirmed with the reject reason and NO
///   one-peer note: two peers took the tx.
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
    if endpoints.len() < 3 {
        return Err(BroadcastError::TooFewEndpoints { n: endpoints.len() });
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

    // Walk the list in order until three peers are open. Every opened peer
    // is relaying (relay: true) so any of them can serve as the random echo
    // listener — a non-relaying peer could never echo (see `open`).
    let mut peers: Vec<(Endpoint, Transport)> = Vec::with_capacity(3);
    let mut walk = endpoints.iter();
    for (host, port) in walk.by_ref() {
        let ep = Endpoint::new(host.clone(), *port);
        match open(magic, &ep, true, proxy).await {
            Ok(t) => peers.push((ep, t)),
            Err(e) => eprintln!("rl-spv broadcast: skipping {ep}: {e}"),
        }
        if peers.len() == 3 {
            break;
        }
    }
    if peers.len() < 3 {
        return Err(BroadcastError::NotEnoughOpen { n: peers.len() });
    }
    // P6-X01 (finding 110): the endpoints not walked yet are the only
    // source of a second-opinion peer. It is opened through the same proxy.
    let second = SecondOpinion {
        magic,
        proxy,
        rest: walk
            .map(|(host, port)| Endpoint::new(host.clone(), *port))
            .collect(),
    };
    send_and_watch(peers, &frame, txid, pick_listener, second).await
}

/// What a second opinion needs (P6-X01, finding 110): how to open a peer,
/// and the endpoints [`broadcast_tx`] was given and has not used, in order.
struct SecondOpinion {
    magic: [u8; 4],
    proxy: Proxy,
    rest: Vec<Endpoint>,
}

/// What reaches the coordinator of one send.
enum Msg {
    /// A frame a peer sent, classified, with the peer's role and endpoint.
    Peer(Obs, Role, String),
    /// The second-opinion peer (this endpoint) took the write: it is a
    /// written sender from now on.
    SecondWritten(String),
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
async fn second_opinion(
    so: SecondOpinion,
    rejecting: Endpoint,
    listener: Endpoint,
    frame: Frame,
    txid: Hash256,
    out: tokio::sync::mpsc::Sender<Msg>,
) {
    let mut rest = so.rest.as_slice();
    let mut opened = None;
    while let Some(i) = pick_second_opinion(rest, &rejecting.host, &listener.host) {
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
    let who = ep.to_string();
    eprintln!("rl-spv broadcast: second-opinion peer {who} written");
    if out.send(Msg::SecondWritten(who.clone())).await.is_err() {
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
    let mut senders_ok = 0usize;
    let mut roles = vec![Role::Listener; peers.len()];
    for (i, (ep, t)) in peers.iter_mut().enumerate() {
        if i == listener_idx {
            continue;
        }
        let w = tokio::time::timeout(BROADCAST_TIMEOUT, t.write_frame(frame)).await;
        roles[i] = Role::Unwritten;
        match &w {
            Ok(Ok(())) => {
                senders_ok += 1;
                roles[i] = Role::Sender;
            }
            Ok(Err(e)) => eprintln!("rl-spv broadcast: write to {ep}: {e}"),
            Err(_) => eprintln!("rl-spv broadcast: write timeout to {ep}"),
        }
    }
    if senders_ok == 0 {
        return Err(BroadcastError::Send {
            endpoint: peers[0].0.to_string(),
            reason: "no sender accepted the tx".into(),
        });
    }
    // P6-V40b (finding 040): one sender of the two took the write. The send
    // is out, but never as a silent success: the notes say "sent to one
    // peer only" on every `Ok` below.
    let one_peer = senders_ok == 1;
    // P6-G03: a reject ends the send only once every written sender
    // (distinct endpoints) has rejected our txid. A second-opinion peer
    // joins this set when it takes the write (P6-X01).
    let mut written: std::collections::HashSet<String> = peers
        .iter()
        .zip(&roles)
        .filter(|(_, r)| **r == Role::Sender)
        .map(|((ep, _), _)| ep.to_string())
        .collect();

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
    // with ONE written sender can ever ask.
    let mut second = one_peer.then_some((second, obs_tx));

    // Wait for an outcome or the budget (P6-G03):
    // - the listener's `inv` echo of our txid → Accepted (even after a
    //   sender's reject); a sender's `inv` is not independent → ignored;
    // - every written sender rejected → Rejected with the first reason; a
    //   listener's or unwritten peer's reject is ignored. With only ONE
    //   written sender its reject is not proof: one second-opinion peer on
    //   another /16 is written, and only its reject too makes it Rejected;
    //   without that peer the send is Unconfirmed at once, with the reason
    //   (P6-X01, finding 110);
    // - the deadline → Unconfirmed, with the first reject reason (if any)
    //   on stderr.
    let deadline = tokio::time::Instant::now() + BROADCAST_TIMEOUT;
    let mut rejected: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut first_reject: Option<(String, String)> = None;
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
                note(txid, |n| {
                    n.unconfirmed = true;
                    n.one_peer = written.len() == 1;
                    n.reject_reason = first_reject.map(|(_, reason)| reason);
                });
                return Ok(txid);
            }
            Some(msg) = obs_rx.recv() => match msg {
                Msg::Peer(Obs::Echo, Role::Listener, _) => {
                    // One written sender only (no second-opinion peer took
                    // the write): the one-peer note (P6-V40b).
                    if written.len() == 1 {
                        note(txid, |n| n.one_peer = true);
                    }
                    return Ok(txid);
                }
                Msg::Peer(Obs::Echo, _, endpoint) => {
                    eprintln!("rl-spv broadcast: ignoring inv from sender {endpoint} (not an independent echo)");
                }
                Msg::Peer(Obs::Rejected { reason }, Role::Sender, endpoint) => {
                    if first_reject.is_none() {
                        first_reject = Some((endpoint.clone(), reason));
                    }
                    rejected.insert(endpoint);
                    if !written.is_subset(&rejected) {
                        continue;
                    }
                    let Some((endpoint, reason)) = first_reject.clone() else {
                        continue;
                    };
                    // Two written senders (the first round's two, or the
                    // lone one and the second opinion) all rejected.
                    if written.len() >= 2 {
                        return Err(BroadcastError::Rejected { endpoint, reason });
                    }
                    // P6-X01 (closing-review finding 110, Michael 11-25):
                    // with ONE written sender, its reject alone proves
                    // nothing — that peer may be dishonest or out of step
                    // and relay the tx itself. `Rejected` makes the wallet
                    // undo its record of the send and free the coins, so one
                    // peer must never decide it. One second-opinion peer on
                    // another /16 than this sender and the listener is
                    // written (once); with no such peer the send ends at
                    // once as Unconfirmed: it stays recorded, its coins stay
                    // held, and the user reads the reject reason and "may
                    // still go through".
                    let Some((so, out)) = second.take() else {
                        continue; // already asked: its answer is awaited
                    };
                    let rejecting = eps.iter().find(|ep| ep.to_string() == endpoint).filter(|r| {
                        pick_second_opinion(&so.rest, &r.host, &listener_ep.host).is_some()
                    });
                    let Some(rejecting) = rejecting else {
                        eprintln!(
                            "rl-spv broadcast: the only written sender {endpoint} rejected the tx ({reason}); no peer on another subnet for a second opinion, unconfirmed"
                        );
                        return Ok(lone_reject_unconfirmed(txid, reason));
                    };
                    eprintln!(
                        "rl-spv broadcast: the only written sender {endpoint} rejected the tx ({reason}); asking a second-opinion peer"
                    );
                    readers.0.push(tokio::spawn(second_opinion(
                        so,
                        rejecting.clone(),
                        listener_ep.clone(),
                        frame.clone(),
                        txid,
                        out,
                    )));
                }
                Msg::Peer(Obs::Rejected { reason }, _, endpoint) => {
                    eprintln!("rl-spv broadcast: ignoring reject from non-sender {endpoint}: {reason}");
                }
                Msg::Peer(Obs::Ignored, _, _) => {}
                Msg::SecondWritten(endpoint) => {
                    written.insert(endpoint);
                }
                Msg::SecondNone => {
                    // No peer on another subnet opened, or its write
                    // failed: the lone reject stays one peer's word.
                    if let Some((endpoint, reason)) = first_reject.clone() {
                        eprintln!(
                            "rl-spv broadcast: no second opinion on {endpoint}'s reject ({reason}); unconfirmed"
                        );
                        return Ok(lone_reject_unconfirmed(txid, reason));
                    }
                }
            },
        }
    }
}

/// The outcome of a lone written sender's reject that no second opinion
/// settled (P6-X01, finding 110): Unconfirmed, with the one-peer note and
/// the reject reason. Returns `txid` for the `Ok`.
fn lone_reject_unconfirmed(txid: Hash256, reason: String) -> Hash256 {
    note(txid, |n| {
        n.unconfirmed = true;
        n.one_peer = true;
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
    /// A `reject` for our txid (the node-side reason).
    Rejected { reason: String },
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
                Obs::Rejected {
                    reason: format!("{}: {}", r.message, r.reason),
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

/// The /16 key of an endpoint host: the first 16 bits of an IP literal, or
/// the hostname (treated as its own subnet) for a non-IP host.
fn subnet_key(host: &str) -> String {
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => {
            format!("{:02x}{:02x}", v4.octets()[0], v4.octets()[1])
        }
        Ok(std::net::IpAddr::V6(v6)) => format!("{:04x}", v6.segments()[0]),
        Err(_) => format!("host:{host}"),
    }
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
/// first of `candidates` whose subnet ([`subnet_key`], the same /16 rule
/// as [`pick_listener`]) differs from both the rejecting sender's and the
/// listener's — one operator or one network area must not cast both
/// votes. `None` when every candidate shares a subnet with either: there
/// is no fallback to a same-subnet peer.
fn pick_second_opinion(candidates: &[Endpoint], rejecting: &str, listener: &str) -> Option<usize> {
    let taken = [subnet_key(rejecting), subnet_key(listener)];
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
    /// The first written sender's reject reason (node-side text) on an
    /// Unconfirmed send — one reject and no echo (P6-G03). A warning, not
    /// a failure: the other sender may have relayed the tx.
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

        // Three directly reachable targets; any fallback accept is counted.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(AtomicU32::new(0));
        let seen_rx = Arc::clone(&seen);
        let target_thread = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                match listener.accept() {
                    Ok((s, _)) => {
                        seen_rx.fetch_add(1, Ordering::SeqCst);
                        drop(s);
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => break,
                }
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
        let endpoints = vec![
            ("127.0.0.1".into(), port),
            ("127.0.0.1".into(), port),
            ("127.0.0.1".into(), port),
        ];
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
            Obs::Rejected { reason } if reason.contains("minrelayfee")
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

    /// A loopback endpoint nobody listens on (bound, then dropped).
    fn dead_endpoint(host: &str) -> (String, u16) {
        let l = std::net::TcpListener::bind((host, 0)).expect("bind");
        let addr = l.local_addr().expect("addr");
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
    #[tokio::test]
    async fn both_senders_reject_is_rejected() {
        let magic = Params::REGTEST.magic;
        let (tx, txid) = test_tx();
        let p0 = spawn_mock_peer(
            magic,
            vec![reject_frame(magic, txid, "minrelayfee (fee too low)")],
        )
        .await;
        let p1 = spawn_mock_peer(
            magic,
            vec![reject_frame(magic, txid, "minrelayfee (fee too low)")],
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

    /// P6-X01 (closing-review finding 110, Michael 11-25): the pick takes
    /// the first candidate on a /16 that is neither the rejecting sender's
    /// nor the listener's, and returns none when only same-subnet peers
    /// remain (no fallback).
    #[test]
    fn pick_second_opinion_wants_another_subnet() {
        let (rejecting, listener) = ("10.0.1.1", "192.168.1.1");
        let eps = vec![
            Endpoint::new("10.0.9.9", 1),    // the rejecting sender's /16
            Endpoint::new("192.168.7.7", 2), // the listener's /16
            Endpoint::new("172.16.0.1", 3),  // another /16
            Endpoint::new("172.17.0.1", 4),
        ];
        assert_eq!(pick_second_opinion(&eps, rejecting, listener), Some(2));
        // After a dead pick the walk goes on behind it.
        assert_eq!(pick_second_opinion(&eps[3..], rejecting, listener), Some(0));
        // Only same-subnet peers remain: no second opinion.
        assert_eq!(pick_second_opinion(&eps[..2], rejecting, listener), None);
        assert_eq!(pick_second_opinion(&[], rejecting, listener), None);
        // Sender and listener on one /16: only that /16 is barred.
        assert_eq!(pick_second_opinion(&eps, rejecting, "10.0.2.2"), Some(1));
        // A hostname is its own subnet (the `subnet_key` rule), but not
        // against the same hostname.
        let named = vec![Endpoint::new("seed.example.com", 5)];
        assert_eq!(pick_second_opinion(&named, rejecting, listener), Some(0));
        assert_eq!(
            pick_second_opinion(&named, "seed.example.com", listener),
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
            BroadcastError::Rejected { endpoint, reason } => {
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
        let p1 = spawn_mock_peer(magic, vec![reject_frame(magic, txid, "bad-txns")]).await;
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
}
