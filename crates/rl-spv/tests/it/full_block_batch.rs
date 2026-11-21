//! P4-B1-F8: full blocks in batches over one connection.
//!
//! `TcpSegmentFetcher::fetch_full_blocks` is exercised against real
//! localhost scripted peers (handshake + frame round-trips, the
//! `sml_sync.rs` pattern): 16 blocks over ONE accepted connection,
//! out-of-order replies matched by header hash, one `notfound` failing
//! only its hash, a mid-batch close keeping what already arrived, a
//! wrong-header reply refused, a `ping` answered — and P6-F014b:
//! more than 16 blocks staying on ONE kept-open connection, the chunks
//! overlapping in time across two peers, and a refused block being
//! refetched from the other peer.
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rl_p2p::cmd::{Command, names};
use rl_p2p::discovery::{Inv, InvType};
use rl_p2p::framing::Frame;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::{Endpoint, Transport};
use rl_primitives::block::{Block, BlockHash, BlockHeader};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::tx::{RawTx, TxOut};
use rl_spv::sync::TcpSegmentFetcher;

/// Test magic — the handshake only needs both sides to agree.
const MAGIC: [u8; 4] = [0x70, 0x8d, 0x8e, 0x8f];
/// Core's notfound inv type (0xFFFFFFFF, `GetDataMsg::MSG_TYPE_NOTFOUND`).
const NOTFOUND_TYPE: InvType = InvType::Unknown(0xffff_ffff);
/// The ping nonce the scripted peers use.
const PING_NONCE: u64 = 0x00c0_ffee;

/// A deterministic coinbase-only full block (nothing here is consensus-
/// checked: the fetcher matches the reply by HEADER HASH only).
fn block(i: u64) -> Block {
    let coinbase = RawTx {
        version: 3,
        tx_type: 0,
        inputs: Vec::new(),
        outputs: vec![TxOut {
            script: vec![0x51],
            value: 1_000_000 + i,
        }],
        nlocktime: 0,
        extra_payload: Vec::new(),
    };
    let header = BlockHeader {
        version: 0x04,
        prev_block: if i == 0 {
            BlockHash::ZERO
        } else {
            block(i - 1).header.hash()
        },
        merkle_root: BlockHash::ZERO,
        time: 1_700_000_000 + i as u32 * 10,
        bits: 0,
        nonce: i as u32,
    };
    Block {
        header,
        transactions: vec![coinbase],
    }
}

/// Wire bytes of the block (what a `block` frame carries).
fn encode(b: &Block) -> Vec<u8> {
    let mut e = Encoder::new();
    b.encode(&mut e).unwrap();
    e.finish()
}

/// `(header hash, wire bytes)` for blocks `0..n`.
fn blocks(n: usize) -> Vec<(BlockHash, Vec<u8>)> {
    (0..n as u64)
        .map(|i| {
            let b = block(i);
            (b.header.hash(), encode(&b))
        })
        .collect()
}

fn map_of(pairs: &[(BlockHash, Vec<u8>)]) -> HashMap<BlockHash, Vec<u8>> {
    pairs.iter().map(|(h, p)| (*h, p.clone())).collect()
}

fn hashes_of(pairs: &[(BlockHash, Vec<u8>)]) -> Vec<BlockHash> {
    pairs.iter().map(|(h, _)| *h).collect()
}

fn fetcher() -> TcpSegmentFetcher {
    TcpSegmentFetcher::new(MAGIC)
}

/// Read the client's frames until its `getdata` arrives, returning the
/// invs. The client's handshake `verack` is fire-and-forget (spec 10
/// §3.10) and lands in the peer's buffer BEFORE the getdata — a real
/// Core peer's receive path simply processes it; a scripted peer must
/// drain it explicitly.
async fn read_getdata(t: &mut Transport) -> Vec<Inv> {
    loop {
        let raw = t.read_frame().await.unwrap();
        let f = Frame::decode(&raw).unwrap();
        match f.command.as_str() {
            names::VERACK => {} // handshake residue — drain
            names::GETDATA => {
                let Payload::GetData(invs) = Payload::decode(&f.command, &f.payload).unwrap()
                else {
                    panic!("malformed getdata payload");
                };
                return invs;
            }
            other => panic!("unexpected frame before the getdata: {other}"),
        }
    }
}

/// A scripted peer on a fresh localhost port. Accepts as many
/// connections as arrive (counted in `conns`), completes the handshake
/// on each, and runs `handle` per connection. Returns the bound address.
async fn scripted_peer<F, Fut>(conns: &Arc<AtomicUsize>, handle: F) -> std::net::SocketAddr
where
    F: Fn(Transport) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let c = Arc::clone(conns);
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            c.fetch_add(1, Ordering::SeqCst);
            let mut hs = Handshake::new(Transport::Direct(stream), HandshakeConfig::new(MAGIC));
            if hs.start(Duration::from_secs(10)).await.is_err() {
                break;
            }
            handle(hs.into_inner()).await;
        }
    });
    addr
}

/// Read the client's `getdata` and reply to EVERY requested inv in order.
async fn serve_in_order(t: &mut Transport, blocks: &HashMap<BlockHash, Vec<u8>>) {
    let invs = read_getdata(t).await;
    for inv in invs {
        let payload = blocks.get(&inv.hash).cloned().unwrap();
        let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
        t.write_frame(&frame).await.unwrap();
    }
}

/// P6-F014b: like [`serve_in_order`] but keeps serving `getdata` frames
/// on the SAME connection until it ends — what a kept-open lane's peer
/// does for the lane's consecutive chunks.
async fn serve_all_getdata(t: &mut Transport, blocks: &HashMap<BlockHash, Vec<u8>>) {
    loop {
        let raw = match t.read_frame().await {
            Ok(raw) => raw,
            Err(_) => return, // the connection ended
        };
        let f = Frame::decode(&raw).unwrap();
        if f.command.as_str() != names::GETDATA {
            continue; // handshake residue
        }
        let Payload::GetData(invs) = Payload::decode(&f.command, &f.payload).unwrap() else {
            panic!("malformed getdata payload");
        };
        for inv in invs {
            let payload = blocks.get(&inv.hash).cloned().unwrap();
            let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
            t.write_frame(&frame).await.unwrap();
        }
    }
}

/// P6-F014b: a millisecond timestamp on the process clock — the peers'
/// overlap assertions compare moments on this same clock (one process).
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// One batch of 16 over ONE accepted connection: the peer sees a single
/// getdata carrying all 16 block invs and one connection is the only one
/// the client opens.
#[tokio::test]
async fn sixteen_blocks_arrive_over_one_accepted_connection() {
    let pairs = blocks(16);
    let blocks = Arc::new(map_of(&pairs));
    let conns = Arc::new(AtomicUsize::new(0));
    let addr = scripted_peer(&conns, move |t| {
        let b = Arc::clone(&blocks);
        async move {
            let mut t = t;
            serve_in_order(&mut t, &b).await;
        }
    })
    .await;

    let ep = Endpoint::new("127.0.0.1", addr.port());
    let res = fetcher()
        .fetch_full_blocks(std::slice::from_ref(&ep), &hashes_of(&pairs), None)
        .await;

    assert_eq!(res.len(), 16, "one result per requested hash");
    for (i, (r, (want, _))) in res.iter().zip(pairs.iter()).enumerate() {
        let got = r
            .as_ref()
            .unwrap_or_else(|e| panic!("hash {i} failed: {e}"));
        assert_eq!(&got.header.hash(), want, "in-order result {i}");
    }
    // Give a (bogus) second connection a moment to appear, then count.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        conns.load(Ordering::SeqCst),
        1,
        "16 blocks cost exactly one connection"
    );
}

/// Replies may arrive in ANY order: they are matched by header hash, and
/// a `ping` mid-stream is answered (the peer observes the `pong`).
#[tokio::test]
async fn out_of_order_replies_are_matched_and_ping_is_answered() {
    let pairs = blocks(16);
    let blocks = Arc::new(map_of(&pairs));
    let saw_pong = Arc::new(AtomicBool::new(false));
    let conns = Arc::new(AtomicUsize::new(0));
    let saw = Arc::clone(&saw_pong);
    let addr = scripted_peer(&conns, move |t| {
        let b = Arc::clone(&blocks);
        let s = Arc::clone(&saw);
        async move {
            let mut t = t;
            let invs = read_getdata(&mut t).await;
            // Everything except the last, REVERSED, then a ping, then the last.
            for inv in invs.iter().rev().skip(1) {
                let payload = b.get(&inv.hash).cloned().unwrap();
                let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
                t.write_frame(&frame).await.unwrap();
            }
            let mut enc = Encoder::new();
            Payload::Ping(PING_NONCE).encode(&mut enc).unwrap();
            let frame = Frame::new(MAGIC, Command::new("ping").unwrap(), enc.finish()).unwrap();
            t.write_frame(&frame).await.unwrap();
            // The client must answer with the same nonce before the final block.
            let raw = t.read_frame().await.unwrap();
            let f = Frame::decode(&raw).unwrap();
            match Payload::decode(&f.command, &f.payload).unwrap() {
                Payload::Pong(nonce) => assert_eq!(nonce, PING_NONCE, "pong carries the nonce"),
                other => panic!("expected pong, got {other:?}"),
            }
            s.store(true, Ordering::SeqCst);
            // invs[15] was the one the reversed loop skipped — send it now.
            let last = &invs[15];
            let payload = b.get(&last.hash).cloned().unwrap();
            let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
            t.write_frame(&frame).await.unwrap();
        }
    })
    .await;

    let ep = Endpoint::new("127.0.0.1", addr.port());
    let res = fetcher()
        .fetch_full_blocks(std::slice::from_ref(&ep), &hashes_of(&pairs), None)
        .await;
    for (i, (r, (want, _))) in res.iter().zip(pairs.iter()).enumerate() {
        let got = r
            .as_ref()
            .unwrap_or_else(|e| panic!("hash {i} failed: {e}"));
        assert_eq!(
            &got.header.hash(),
            want,
            "matched by header hash, not order"
        );
    }
    assert!(saw_pong.load(Ordering::SeqCst), "the ping was answered");
}

/// A `notfound` from the peer fails ONLY the hash it names — the rest of
/// the batch still arrives over the same connection.
#[tokio::test]
async fn one_notfound_fails_only_that_hash() {
    let pairs = blocks(16);
    let blocks = Arc::new(map_of(&pairs));
    let missing = pairs[5].0;
    let conns = Arc::new(AtomicUsize::new(0));
    let addr = scripted_peer(&conns, move |t| {
        let b = Arc::clone(&blocks);
        async move {
            let mut t = t;
            let invs = read_getdata(&mut t).await;
            for inv in invs {
                if inv.hash == missing {
                    continue; // answered below by notfound
                }
                let payload = b.get(&inv.hash).cloned().unwrap();
                let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
                t.write_frame(&frame).await.unwrap();
            }
            let mut enc = Encoder::new();
            Payload::Notfound(vec![Inv {
                inv_type: NOTFOUND_TYPE,
                hash: missing,
            }])
            .encode(&mut enc)
            .unwrap();
            let frame =
                Frame::new(MAGIC, Command::new(names::NOTFOUND).unwrap(), enc.finish()).unwrap();
            t.write_frame(&frame).await.unwrap();
        }
    })
    .await;

    let ep = Endpoint::new("127.0.0.1", addr.port());
    let res = fetcher()
        .fetch_full_blocks(std::slice::from_ref(&ep), &hashes_of(&pairs), None)
        .await;
    for (i, r) in res.iter().enumerate() {
        if i == 5 {
            let e = r.as_ref().unwrap_err();
            assert!(
                e.to_string().contains("notfound"),
                "the named hash fails with the peer's notfound: {e}"
            );
        } else {
            let _ = r
                .as_ref()
                .unwrap_or_else(|e| panic!("hash {i} failed: {e}"));
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        conns.load(Ordering::SeqCst),
        1,
        "the notfound did not cost a second connection"
    );
}

/// A close after 5 of 16 replies: the 5 already served stay `Ok`, only
/// the 11 not yet received fail.
#[tokio::test]
async fn a_close_after_five_blocks_gives_five_oks() {
    let pairs = blocks(16);
    let blocks = Arc::new(map_of(&pairs));
    let conns = Arc::new(AtomicUsize::new(0));
    let addr = scripted_peer(&conns, move |t| {
        let b = Arc::clone(&blocks);
        async move {
            let mut t = t;
            let invs = read_getdata(&mut t).await;
            for inv in invs.iter().take(5) {
                let payload = b.get(&inv.hash).cloned().unwrap();
                let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
                t.write_frame(&frame).await.unwrap();
            }
            drop(t); // the rest never comes — the connection ends here
        }
    })
    .await;

    let ep = Endpoint::new("127.0.0.1", addr.port());
    let res = fetcher()
        .fetch_full_blocks(std::slice::from_ref(&ep), &hashes_of(&pairs), None)
        .await;
    for (i, r) in res.iter().enumerate() {
        if i < 5 {
            let got = r
                .as_ref()
                .unwrap_or_else(|e| panic!("hash {i} failed: {e}"));
            assert_eq!(&got.header.hash(), &pairs[i].0);
        } else {
            let e = r.as_ref().unwrap_err();
            assert!(
                !e.to_string().contains("notfound"),
                "an unreplied hash fails on the dropped connection, not a notfound: {e}"
            );
        }
    }
}

/// A reply whose header does not hash to ANY requested hash is refused:
/// it neither books nor fails anything — the two requested blocks still
/// arrive.
#[tokio::test]
async fn a_reply_with_the_wrong_header_hash_is_refused() {
    let pairs = blocks(2);
    let stranger_bytes = Arc::new(encode(&block(9)));
    let blocks = Arc::new(map_of(&pairs));
    let conns = Arc::new(AtomicUsize::new(0));
    let addr = scripted_peer(&conns, move |t| {
        let b = Arc::clone(&blocks);
        let stranger = Arc::clone(&stranger_bytes);
        async move {
            let mut t = t;
            let invs = read_getdata(&mut t).await;
            // First: a block nobody asked for.
            let frame =
                Frame::new(MAGIC, Command::new("block").unwrap(), (*stranger).clone()).unwrap();
            t.write_frame(&frame).await.unwrap();
            for inv in invs {
                let payload = b.get(&inv.hash).cloned().unwrap();
                let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
                t.write_frame(&frame).await.unwrap();
            }
        }
    })
    .await;

    let ep = Endpoint::new("127.0.0.1", addr.port());
    let res = fetcher()
        .fetch_full_blocks(std::slice::from_ref(&ep), &hashes_of(&pairs), None)
        .await;
    for (i, (r, (want, _))) in res.iter().zip(pairs.iter()).enumerate() {
        let got = r
            .as_ref()
            .unwrap_or_else(|e| panic!("hash {i} failed: {e}"));
        assert_eq!(
            &got.header.hash(),
            want,
            "the stranger's reply was not accepted"
        );
    }
}

/// P6-F014b: more than 16 hashes no longer costs one connection per 16 —
/// the lane keeps ONE connection open across its consecutive chunks.
/// 24 blocks arrive over a single accepted connection (two getdatas on
/// it); the per-chunk handshake (F6E's ~1 s each) is gone.
#[tokio::test]
async fn twenty_four_hashes_stay_on_one_kept_open_connection() {
    let pairs = blocks(24);
    let blocks = Arc::new(map_of(&pairs));
    let conns = Arc::new(AtomicUsize::new(0));
    let addr = scripted_peer(&conns, move |t| {
        let b = Arc::clone(&blocks);
        async move {
            let mut t = t;
            serve_all_getdata(&mut t, &b).await;
        }
    })
    .await;

    let ep = Endpoint::new("127.0.0.1", addr.port());
    let res = fetcher()
        .fetch_full_blocks(std::slice::from_ref(&ep), &hashes_of(&pairs), None)
        .await;
    assert_eq!(res.len(), 24);
    for (i, (r, (want, _))) in res.iter().zip(pairs.iter()).enumerate() {
        let got = r
            .as_ref()
            .unwrap_or_else(|e| panic!("hash {i} failed: {e}"));
        assert_eq!(&got.header.hash(), want, "in-order result {i}");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        conns.load(Ordering::SeqCst),
        1,
        "one connection serves all 24 blocks"
    );
}

/// P6-F014b (card Check): two peers, 32 blocks — the two 16-block chunks
/// go to the two lanes AT THE SAME TIME. Each scripted peer records when
/// its `getdata` arrived, then sleeps 300 ms before replying (serving
/// latency). Overlap proof: BOTH getdatas arrive before EITHER reply is
/// sent, so the whole fetch lands in well under the ≥ 600 ms a serial
/// fetcher would need (chunk 0 → 300 ms, then chunk 1 → 300 ms). The
/// results are identical to a serial run: all 32, in order.
#[tokio::test]
async fn the_chunks_overlap_in_time_across_two_peers() {
    let pairs = blocks(32);
    let all = Arc::new(map_of(&pairs));
    let conns_a = Arc::new(AtomicUsize::new(0));
    let conns_b = Arc::new(AtomicUsize::new(0));
    let arrived_a = Arc::new(AtomicU64::new(u64::MAX));
    let arrived_b = Arc::new(AtomicU64::new(u64::MAX));
    let replied_a = Arc::new(AtomicU64::new(0));
    let replied_b = Arc::new(AtomicU64::new(0));

    // Both peers serve the same full map; each records its getdata
    // arrival and its reply moment, sleeping 300 ms between them.
    let (all_a, all_b) = (Arc::clone(&all), Arc::clone(&all));
    let (arr_a, arr_b) = (Arc::clone(&arrived_a), Arc::clone(&arrived_b));
    let (rep_a, rep_b) = (Arc::clone(&replied_a), Arc::clone(&replied_b));
    let addr_a = scripted_peer(&conns_a, move |t| {
        let (b, a, r) = (all_a.clone(), arr_a.clone(), rep_a.clone());
        async move {
            let mut t = t;
            let invs = read_getdata(&mut t).await;
            a.store(now_ms(), Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(300)).await; // serving latency
            for inv in invs {
                let payload = b.get(&inv.hash).cloned().unwrap();
                let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
                t.write_frame(&frame).await.unwrap();
            }
            r.store(now_ms(), Ordering::SeqCst); // the reply went out
        }
    })
    .await;
    let addr_b = scripted_peer(&conns_b, move |t| {
        let (b, a, r) = (all_b.clone(), arr_b.clone(), rep_b.clone());
        async move {
            let mut t = t;
            let invs = read_getdata(&mut t).await;
            a.store(now_ms(), Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(300)).await; // serving latency
            for inv in invs {
                let payload = b.get(&inv.hash).cloned().unwrap();
                let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
                t.write_frame(&frame).await.unwrap();
            }
            r.store(now_ms(), Ordering::SeqCst); // the reply went out
        }
    })
    .await;

    let eps = vec![
        Endpoint::new("127.0.0.1", addr_a.port()),
        Endpoint::new("127.0.0.1", addr_b.port()),
    ];
    let started = Instant::now();
    let res = fetcher()
        .fetch_full_blocks(&eps, &hashes_of(&pairs), None)
        .await;
    let elapsed = started.elapsed();

    // Both peers took part (each got one of the two chunks).
    assert_eq!(conns_a.load(Ordering::SeqCst), 1, "peer A connected");
    assert_eq!(conns_b.load(Ordering::SeqCst), 1, "peer B connected");
    // OVERLAP: the second getdata arrived BEFORE the first reply went out
    // — impossible under the serial fetcher (which would not even open
    // peer B's connection until peer A's 300 ms reply had come back).
    let first_arrival = arrived_a
        .load(Ordering::SeqCst)
        .min(arrived_b.load(Ordering::SeqCst));
    let last_arrival = arrived_a
        .load(Ordering::SeqCst)
        .max(arrived_b.load(Ordering::SeqCst));
    let first_reply = replied_a
        .load(Ordering::SeqCst)
        .min(replied_b.load(Ordering::SeqCst));
    assert!(
        last_arrival < first_reply,
        "chunks must overlap in time: both getdatas (ms {first_arrival}, {last_arrival}) before the first reply (ms {first_reply})"
    );
    assert!(
        elapsed < Duration::from_millis(550),
        "concurrent fetch took {elapsed:?} — a serial fetcher needs ≥ 600 ms for two 300 ms replies"
    );
    // Identical results to a serial run: all 32, in order.
    assert_eq!(res.len(), 32);
    for (i, (r, (want, _))) in res.iter().zip(pairs.iter()).enumerate() {
        let got = r
            .as_ref()
            .unwrap_or_else(|e| panic!("hash {i} failed: {e}"));
        assert_eq!(&got.header.hash(), want, "in-order result {i}");
    }
}

/// P6-F014b (card Check): a block whose header does not hash to the
/// requested hash is REFUSED by the peer it comes from (it neither books
/// nor fails the hash), and the hash is REFETCHED ELSEWHERE. Peer A
/// answers hash #5 with a stranger block every time; the round-2 retry
/// of hash #5 goes to peer B, which serves it.
#[tokio::test]
async fn a_refused_block_is_refetched_from_the_other_peer() {
    let pairs = blocks(16);
    let missing = pairs[5].0;
    let stranger = Arc::new(encode(&block(64))); // hashes to nothing requested
    let all = Arc::new(map_of(&pairs));

    // Peer A: everything it is asked for, except hash #5, which it
    // answers with the stranger block (a reply that matches nothing).
    let conns_a = Arc::new(AtomicUsize::new(0));
    let (all_a, all_b) = (Arc::clone(&all), Arc::clone(&all));
    let addr_a = scripted_peer(&conns_a, move |t| {
        let (b, s) = (all_a.clone(), stranger.clone());
        async move {
            let mut t = t;
            let invs = read_getdata(&mut t).await;
            for inv in invs {
                let payload = if inv.hash == missing {
                    (*s).clone()
                } else {
                    b.get(&inv.hash).cloned().unwrap()
                };
                let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
                t.write_frame(&frame).await.unwrap();
            }
        }
    })
    .await;
    // Peer B: serves everything normally.
    let conns_b = Arc::new(AtomicUsize::new(0));
    let addr_b = scripted_peer(&conns_b, move |t| {
        let b = all_b.clone();
        async move {
            let mut t = t;
            serve_in_order(&mut t, &b).await;
        }
    })
    .await;

    let eps = vec![
        Endpoint::new("127.0.0.1", addr_a.port()),
        Endpoint::new("127.0.0.1", addr_b.port()),
    ];
    let res = fetcher()
        .fetch_full_blocks(&eps, &hashes_of(&pairs), None)
        .await;
    assert_eq!(res.len(), 16);
    for (i, (r, (want, _))) in res.iter().zip(pairs.iter()).enumerate() {
        let got = r
            .as_ref()
            .unwrap_or_else(|e| panic!("hash {i} failed: {e}"));
        assert_eq!(&got.header.hash(), want, "in-order result {i}");
    }
    assert_eq!(conns_a.load(Ordering::SeqCst), 1, "peer A served round 1");
    assert_eq!(
        conns_b.load(Ordering::SeqCst),
        1,
        "peer B refetched the refused hash #5"
    );
}

/// An empty list fetches nothing: no connection is opened at all.
#[tokio::test]
async fn an_empty_hash_list_fetches_nothing() {
    let conns = Arc::new(AtomicUsize::new(0));
    let addr = scripted_peer(&conns, |t| {
        async move {
            let mut t = t;
            // If a connection ever arrives it sits here until the test's
            // handshake deadline; the assertion below is what fails.
            let _ = tokio::time::timeout(Duration::from_secs(5), t.read_frame()).await;
            let _ = t;
        }
    })
    .await;

    let ep = Endpoint::new("127.0.0.1", addr.port());
    let res = fetcher()
        .fetch_full_blocks(std::slice::from_ref(&ep), &[], None)
        .await;
    assert!(res.is_empty(), "no hashes, no results");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(conns.load(Ordering::SeqCst), 0, "no connection was opened");
}
