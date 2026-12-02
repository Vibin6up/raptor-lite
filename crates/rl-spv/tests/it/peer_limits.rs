//! P6-V40c (finding 043b): every peer gets a bounded inbound queue, and a
//! peer over the unsolicited-traffic rate is disconnected. Scripted TCP
//! peers drive real [`TcpScanPeer`] sessions; the rate rule reads a
//! [`ManualClock`] the scripted peer advances only after a ping/pong sync,
//! so every outcome is deterministic (no wall-clock asserts; the time
//! limits below only guard against a hang).
//!
//! - a mempool-pool peer that streams 1,000 `inv` frames between rounds:
//!   the queued bytes never pass the pool bound and the peer is dropped;
//! - replies to our own `getdata` are not counted (150 `tx` frames, more
//!   than N, inside one frozen second);
//! - a peer over the rate is disconnected, one just under it is kept.
//!
//! The header-burst half ("an honest 2,000-header burst during sync is not
//! dropped") is in rl-p2p's `tests/it/rate.rs`: header sync runs on its own
//! request sessions, never on these workers.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rl_p2p::cmd::{Command, names};
use rl_p2p::framing::Frame;
use rl_p2p::peer::handshake::PROTOCOL_VERSION;
use rl_p2p::peer::rate::{Clock, ManualClock, RateLimit, UNSOLICITED_FRAMES_PER_SEC};
use rl_p2p::peer::transport::{Endpoint, Proxy};
use rl_primitives::block::BlockHeader;
use rl_primitives::hash::Hash256;
use rl_primitives::network::Params;
use rl_spv::scan::tcp::{
    HeightIndex, InboxBound, NODE_BLOOM, POOL_INBOX_BYTES, POOL_INBOX_MESSAGES, SessionLimits,
};
use rl_spv::scan::{MemoryHeaders, ScanMessage, ScanPeer, TcpScanPeer};

const MAGIC: [u8; 4] = Params::REGTEST.magic;
/// Hang guard only: no assert reads the wall clock.
const HANG_GUARD: Duration = Duration::from_secs(60);

fn frame(command: &str, payload: Vec<u8>) -> Vec<u8> {
    Frame::new(MAGIC, Command::new(command).unwrap(), payload)
        .unwrap()
        .encode()
}

/// The scripted peer's `version` (NODE_BLOOM), in Core's wire order.
fn version_frame() -> Vec<u8> {
    let mut p: Vec<u8> = Vec::new();
    p.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    p.extend_from_slice(&NODE_BLOOM.to_le_bytes());
    p.extend_from_slice(&1_700_000_000i64.to_le_bytes());
    for _ in 0..2 {
        p.extend_from_slice(&1u64.to_le_bytes());
        p.extend_from_slice(&[0u8; 16]);
        p.extend_from_slice(&10226u16.to_be_bytes());
    }
    p.extend_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    let sub = b"raptor-lite:scripted/";
    p.push(sub.len() as u8);
    p.extend_from_slice(sub);
    p.extend_from_slice(&0i32.to_le_bytes());
    p.push(0);
    p.extend_from_slice(&[0u8; 32]);
    p.push(0);
    frame(names::VERSION, p)
}

/// Read one frame: `(command, payload)`, `None` once the session closed.
fn read_frame(s: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut header = [0u8; 24];
    s.read_exact(&mut header).ok()?;
    let command = String::from_utf8_lossy(&header[4..16])
        .trim_end_matches('\0')
        .to_string();
    let len = u32::from_le_bytes(header[16..20].try_into().unwrap()) as usize;
    let mut payload = vec![0u8; len];
    s.read_exact(&mut payload).ok()?;
    Some((command, payload))
}

/// Accept our session and finish the handshake (read our version, send
/// one, read our verack).
fn accept(listener: &TcpListener) -> TcpStream {
    let (mut s, _) = listener.accept().unwrap();
    s.set_read_timeout(Some(HANG_GUARD)).unwrap();
    assert_eq!(read_frame(&mut s).unwrap().0, names::VERSION);
    s.write_all(&version_frame()).unwrap();
    assert_eq!(read_frame(&mut s).unwrap().0, names::VERACK);
    s
}

/// Send a `ping` carrying `nonce` and wait for the worker's `pong`: the
/// worker handles frames in order, so the pong means everything before it
/// was processed. `false` = the session closed instead (dropped).
fn sync(s: &mut TcpStream, nonce: u64) -> bool {
    if s.write_all(&frame(names::PING, nonce.to_le_bytes().to_vec()))
        .is_err()
    {
        return false;
    }
    loop {
        match read_frame(s) {
            Some((cmd, p)) if cmd == names::PONG && p == nonce.to_le_bytes() => return true,
            Some(_) => {} // our own pings, getdata, …
            None => return false,
        }
    }
}

/// Hold the socket until the worker closes it (the test drops the peer).
fn hold(s: &mut TcpStream) {
    while read_frame(s).is_some() {}
}

/// A peer of the given limits connected to a fresh scripted listener.
fn connect(listener: &TcpListener, limits: SessionLimits) -> TcpScanPeer {
    let port = listener.local_addr().unwrap().port();
    let mut headers = MemoryHeaders::new();
    headers.push(BlockHeader {
        version: 3,
        prev_block: Hash256::ZERO,
        merkle_root: Hash256::ZERO,
        time: 1,
        bits: 0x1d00_ffff,
        nonce: 0,
    });
    let index = HeightIndex::build(&headers, 0).unwrap();
    let ep = Endpoint {
        host: "127.0.0.1".into(),
        port,
    };
    TcpScanPeer::connect_with_limits(
        MAGIC,
        ep,
        index,
        Duration::from_secs(30),
        Proxy::None,
        limits,
    )
    .unwrap()
}

fn limits(inbox: InboxBound, clock: &Arc<ManualClock>) -> SessionLimits {
    SessionLimits {
        inbox,
        rate: RateLimit::DEFAULT,
        clock: Clock::Manual(Arc::clone(clock)),
    }
}

/// Wait until the worker ended the session; its reported reason.
fn wait_closed(peer: &mut TcpScanPeer) -> String {
    let t0 = Instant::now();
    while !peer.poll_closed() {
        assert!(t0.elapsed() < HANG_GUARD, "hang guard: session never ended");
        std::thread::sleep(Duration::from_millis(20));
    }
    peer.failure_reason().unwrap_or_default()
}

/// An `inv` payload of `n` tx entries.
fn inv_payload(n: usize) -> Vec<u8> {
    let mut p = vec![0xfd];
    p.extend_from_slice(&(n as u16).to_le_bytes());
    for i in 0..n {
        p.extend_from_slice(&1u32.to_le_bytes());
        let mut h = [0u8; 32];
        h[..8].copy_from_slice(&(i as u64).to_le_bytes());
        p.extend_from_slice(&h);
    }
    p
}

/// A mempool-pool peer that streams 1,000 `inv` frames (1,000 entries,
/// ~36 KB each) between rounds — paced UNDER the rate (25 frames ≈ 0.9 MB
/// per clock second), so only the inbox bound can stop it. Nothing drains
/// the inbox (no round runs): the queued bytes never pass
/// [`POOL_INBOX_BYTES`] (the high-water mark reaches the bound), the
/// worker stops reading, and once the inbox stays full the peer is dropped
/// with the reason — long before all 1,000 frames were taken.
#[test]
fn pool_peer_streaming_invs_between_rounds_stays_bounded_and_is_dropped() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let clock = ManualClock::new();
    let peer_clock = Arc::clone(&clock);
    let inv = frame(names::INV, inv_payload(1_000));
    let inv_len = inv.len();
    let script = std::thread::spawn({
        let listener = listener.try_clone().unwrap();
        move || {
            let mut s = accept(&listener);
            let mut taken = 0usize;
            for batch in 0..40u64 {
                for _ in 0..25 {
                    if s.write_all(&inv).is_err() {
                        return taken;
                    }
                    taken += 1;
                }
                if !sync(&mut s, batch) {
                    return taken;
                }
                peer_clock.advance(Duration::from_secs(1));
            }
            taken
        }
    });
    let mut peer = connect(&listener, limits(InboxBound::POOL, &clock));
    let reason = wait_closed(&mut peer);
    let processed = script.join().unwrap();
    let stats = peer.inbox_stats();

    assert!(
        reason.contains("inbound queue stayed full"),
        "dropped for its full inbox, got: {reason}"
    );
    assert!(
        stats.peak_bytes <= POOL_INBOX_BYTES,
        "queued {} bytes, bound {POOL_INBOX_BYTES}",
        stats.peak_bytes
    );
    assert!(stats.peak_messages <= POOL_INBOX_MESSAGES);
    assert!(
        stats.peak_bytes + inv_len > POOL_INBOX_BYTES,
        "the bound itself held the stream (peak {} bytes)",
        stats.peak_bytes
    );
    assert!(
        processed < 1_000,
        "dropped before the stream ended ({processed} taken)"
    );
}

/// Replies to our own `getdata` are never counted: 150 `tx` frames (more
/// than N) inside ONE frozen clock second keep the session up.
#[test]
fn replies_to_our_getdata_are_not_counted() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let clock = ManualClock::new(); // never advanced: one window
    let (done_tx, done_rx) = mpsc::channel::<bool>();
    let script = std::thread::spawn({
        let listener = listener.try_clone().unwrap();
        move || {
            let mut s = accept(&listener);
            // Wait for our getdata, then answer each entry with a tx.
            let n = loop {
                let (cmd, p) = read_frame(&mut s).unwrap();
                if cmd == names::GETDATA {
                    break usize::from(p[0]);
                }
            };
            // A minimal legacy tx: 1 input, 1 output.
            let mut tx = Vec::new();
            tx.extend_from_slice(&1u32.to_le_bytes());
            tx.push(1);
            tx.extend_from_slice(&[0u8; 32]);
            tx.extend_from_slice(&u32::MAX.to_le_bytes());
            tx.push(0);
            tx.extend_from_slice(&u32::MAX.to_le_bytes());
            tx.push(1);
            tx.extend_from_slice(&1_000u64.to_le_bytes());
            tx.push(0);
            tx.extend_from_slice(&0u32.to_le_bytes());
            for _ in 0..n {
                s.write_all(&frame(names::TX, tx.clone())).unwrap();
            }
            done_tx.send(sync(&mut s, 7)).unwrap();
            hold(&mut s);
        }
    });
    let mut peer = connect(&listener, limits(InboxBound::SCAN, &clock));
    let txids: Vec<Hash256> = (0..150u8)
        .map(|i| {
            let mut h = [0u8; 32];
            h[0] = i;
            Hash256::from_stored(h)
        })
        .collect();
    assert!(150 > UNSOLICITED_FRAMES_PER_SEC as usize);
    peer.request_txs(&txids).unwrap();
    let ponged = done_rx.recv_timeout(HANG_GUARD).unwrap();
    assert!(
        ponged,
        "the session answered after 150 replies in one second"
    );
    let mut txs = 0;
    while let Some(m) = peer.next_message() {
        // P6-X162: the TCP peer reports a received tx as TxWithId.
        if matches!(m, ScanMessage::Tx(_) | ScanMessage::TxWithId { .. }) {
            txs += 1;
        }
    }
    assert_eq!(txs, 150, "every reply delivered");
    assert!(!peer.poll_closed(), "kept: {:?}", peer.failure_reason());
    drop(peer);
    script.join().unwrap();
}

/// Run three clock seconds of `junk` frames (+ the sync ping, itself
/// unsolicited) at `per_second` frames a second; `true` = every sync
/// answered (the peer was kept).
fn junk_stream(per_second: u32) -> (bool, TcpScanPeer, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let clock = ManualClock::new();
    let peer_clock = Arc::clone(&clock);
    let (done_tx, done_rx) = mpsc::channel::<bool>();
    let script = std::thread::spawn({
        let listener = listener.try_clone().unwrap();
        move || {
            let mut s = accept(&listener);
            // 24-byte empty frames with valid checksums (finding 043).
            let junk = frame("junk", Vec::new());
            let mut kept = true;
            for second in 0..3u64 {
                for _ in 0..per_second - 1 {
                    if s.write_all(&junk).is_err() {
                        kept = false;
                    }
                }
                if !kept || !sync(&mut s, second) {
                    kept = false;
                    break;
                }
                peer_clock.advance(Duration::from_secs(1));
            }
            done_tx.send(kept).unwrap();
            hold(&mut s);
        }
    });
    let peer = connect(&listener, limits(InboxBound::POOL, &clock));
    let kept = done_rx.recv_timeout(HANG_GUARD).unwrap();
    (kept, peer, script)
}

/// N unsolicited frames a second (99 `junk` + the ping) for three seconds:
/// kept.
#[test]
fn peer_just_under_the_rate_is_kept() {
    let (kept, mut peer, script) = junk_stream(UNSOLICITED_FRAMES_PER_SEC);
    assert!(kept, "N frames a second is within the rate");
    assert!(!peer.poll_closed(), "kept: {:?}", peer.failure_reason());
    drop(peer);
    script.join().unwrap();
}

/// N + 1 unsolicited frames inside one second: disconnected, named.
#[test]
fn peer_over_the_rate_is_disconnected() {
    let (kept, mut peer, script) = junk_stream(UNSOLICITED_FRAMES_PER_SEC + 1);
    assert!(!kept, "N + 1 frames in one second must end the session");
    let reason = wait_closed(&mut peer);
    assert!(
        reason.contains("unsolicited traffic over the rate"),
        "named reason, got: {reason}"
    );
    drop(peer);
    script.join().unwrap();
}
