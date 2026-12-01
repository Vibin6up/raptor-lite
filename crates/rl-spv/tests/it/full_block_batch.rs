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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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

/// P6-V42: count one arrived `getdata` in `arrived`, then wait (polling,
/// up to a 20 s guard) until `want` have arrived; returns the count seen
/// when the wait ended — the reply goes out right after.
async fn wait_for_getdatas(arrived: &AtomicUsize, want: usize) -> usize {
    arrived.fetch_add(1, Ordering::SeqCst);
    let guard = Instant::now() + Duration::from_secs(20);
    while arrived.load(Ordering::SeqCst) < want && Instant::now() < guard {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    arrived.load(Ordering::SeqCst)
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
/// go to the two lanes AT THE SAME TIME. The results are identical to a
/// serial run: all 32, in order.
///
/// P6-V42 (finding 070 item 6): the overlap is counted, not timed. Each
/// scripted peer, on its `getdata`, waits (up to a 20 s guard) until BOTH
/// getdatas have arrived, then replies, recording how many had arrived at
/// that moment. The concurrent fetcher has both chunks out at once, so
/// both replies see 2; a serial fetcher opens peer B only after peer A's
/// reply, so peer A's reply sees 1. The fetch time is printed.
#[tokio::test]
async fn the_chunks_overlap_in_time_across_two_peers() {
    let pairs = blocks(32);
    let all = Arc::new(map_of(&pairs));
    let conns_a = Arc::new(AtomicUsize::new(0));
    let conns_b = Arc::new(AtomicUsize::new(0));
    // Getdatas arrived so far (both peers), and what each peer's reply saw.
    let arrived = Arc::new(AtomicUsize::new(0));
    let seen_a = Arc::new(AtomicUsize::new(0));
    let seen_b = Arc::new(AtomicUsize::new(0));
    const BOTH: usize = 2;

    // Both peers serve the same full map.
    let (all_a, all_b) = (Arc::clone(&all), Arc::clone(&all));
    let (arr_a, arr_b) = (Arc::clone(&arrived), Arc::clone(&arrived));
    let (saw_a, saw_b) = (Arc::clone(&seen_a), Arc::clone(&seen_b));
    let addr_a = scripted_peer(&conns_a, move |t| {
        let (b, a, s) = (all_a.clone(), arr_a.clone(), saw_a.clone());
        async move {
            let mut t = t;
            let invs = read_getdata(&mut t).await;
            s.store(wait_for_getdatas(&a, BOTH).await, Ordering::SeqCst);
            for inv in invs {
                let payload = b.get(&inv.hash).cloned().unwrap();
                let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
                t.write_frame(&frame).await.unwrap();
            }
        }
    })
    .await;
    let addr_b = scripted_peer(&conns_b, move |t| {
        let (b, a, s) = (all_b.clone(), arr_b.clone(), saw_b.clone());
        async move {
            let mut t = t;
            let invs = read_getdata(&mut t).await;
            s.store(wait_for_getdatas(&a, BOTH).await, Ordering::SeqCst);
            for inv in invs {
                let payload = b.get(&inv.hash).cloned().unwrap();
                let frame = Frame::new(MAGIC, Command::new("block").unwrap(), payload).unwrap();
                t.write_frame(&frame).await.unwrap();
            }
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
    eprintln!("concurrent fetch of 32 blocks from two peers took {elapsed:?}");

    // Both peers took part (each got one of the two chunks).
    assert_eq!(conns_a.load(Ordering::SeqCst), 1, "peer A connected");
    assert_eq!(conns_b.load(Ordering::SeqCst), 1, "peer B connected");
    // OVERLAP: each reply went out with BOTH getdatas in — impossible under
    // the serial fetcher (which would not even open peer B's connection
    // until peer A's reply had come back).
    let (sa, sb) = (seen_a.load(Ordering::SeqCst), seen_b.load(Ordering::SeqCst));
    assert_eq!(
        (sa, sb),
        (BOTH, BOTH),
        "chunks must overlap: getdatas in when peer A / peer B replied"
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

// ---- P6-X116: dead and slow peers -------------------------------------

/// What an X116 test peer does, and what it was asked.
#[derive(Default)]
struct PeerLog {
    /// Connections accepted.
    conns: AtomicUsize,
    /// Block hashes asked for, in order.
    asked: Mutex<Vec<BlockHash>>,
    /// While set: accept, then never answer (the handshake runs into the
    /// client's timeout).
    mute: AtomicBool,
}

impl PeerLog {
    fn new(mute: bool) -> Arc<Self> {
        let log = Self::default();
        log.mute.store(mute, Ordering::SeqCst);
        Arc::new(log)
    }

    fn conns(&self) -> usize {
        self.conns.load(Ordering::SeqCst)
    }

    fn asked(&self) -> Vec<BlockHash> {
        self.asked.lock().unwrap().clone()
    }
}

/// A peer serving `have` (a `notfound` for anything else), `per_block`
/// apart, each connection in its own task.
async fn x116_peer(
    log: &Arc<PeerLog>,
    have: &[(BlockHash, Vec<u8>)],
    per_block: Duration,
) -> Endpoint {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (log, have) = (Arc::clone(log), Arc::new(map_of(have)));
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            log.conns.fetch_add(1, Ordering::SeqCst);
            let (log, have) = (Arc::clone(&log), Arc::clone(&have));
            tokio::spawn(async move {
                if log.mute.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    drop(stream);
                    return;
                }
                let mut hs = Handshake::new(Transport::Direct(stream), HandshakeConfig::new(MAGIC));
                if hs.start(Duration::from_secs(10)).await.is_err() {
                    return;
                }
                let mut t = hs.into_inner();
                while let Ok(raw) = t.read_frame().await {
                    let f = Frame::decode(&raw).unwrap();
                    let Ok(Payload::GetData(invs)) = Payload::decode(&f.command, &f.payload) else {
                        continue; // handshake residue
                    };
                    log.asked
                        .lock()
                        .unwrap()
                        .extend(invs.iter().map(|i| i.hash));
                    for inv in invs {
                        tokio::time::sleep(per_block).await;
                        let (cmd, payload) = match have.get(&inv.hash) {
                            Some(p) => ("block", p.clone()),
                            None => {
                                let mut enc = Encoder::new();
                                Payload::Notfound(vec![Inv {
                                    inv_type: NOTFOUND_TYPE,
                                    hash: inv.hash,
                                }])
                                .encode(&mut enc)
                                .unwrap();
                                (names::NOTFOUND, enc.finish())
                            }
                        };
                        let frame = Frame::new(MAGIC, Command::new(cmd).unwrap(), payload).unwrap();
                        if t.write_frame(&frame).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    Endpoint::new("127.0.0.1", port)
}

/// Every result is the requested block, in input order.
fn assert_all_served(res: &[Result<Block, rl_spv::sync::SyncError>], want: &[BlockHash]) {
    assert_eq!(res.len(), want.len(), "one result per requested hash");
    for (i, (r, w)) in res.iter().zip(want).enumerate() {
        let got = r
            .as_ref()
            .unwrap_or_else(|e| panic!("hash {i} failed: {e}"));
        assert_eq!(&got.header.hash(), w, "in-order result {i}");
    }
}

/// A peer that failed the handshake in one call is not connected to in the
/// next: that call takes no timeout.
#[tokio::test]
async fn a_mute_peer_is_left_alone_by_the_next_call() {
    let pairs = blocks(32);
    let hashes = hashes_of(&pairs);
    let (good, mute) = (PeerLog::new(false), PeerLog::new(true));
    let eps = vec![
        x116_peer(&mute, &pairs, Duration::ZERO).await,
        x116_peer(&good, &pairs, Duration::ZERO).await,
    ];
    let timeout = Duration::from_secs(3);
    let f = fetcher().with_read_timeout(timeout);

    assert_all_served(&f.fetch_full_blocks(&eps, &hashes, None).await, &hashes);
    assert_eq!(mute.conns(), 1, "the first call finds the mute peer out");

    let started = Instant::now();
    assert_all_served(&f.fetch_full_blocks(&eps, &hashes, None).await, &hashes);
    let took = started.elapsed();
    assert_eq!(
        mute.conns(),
        1,
        "the second call leaves the mute peer alone"
    );
    assert!(
        took < timeout / 2,
        "no timeout in the second call: {took:?}"
    );
}

/// A hash the good peer has not got (`notfound`) is served by the resting
/// peer in the same call, which is asked for nothing else.
#[tokio::test]
async fn a_hash_only_the_resting_peer_has_is_served_in_the_same_call() {
    let pairs = blocks(32);
    let hashes = hashes_of(&pairs);
    let (good, back) = (PeerLog::new(false), PeerLog::new(true));
    let eps = vec![
        x116_peer(&back, &pairs, Duration::ZERO).await,
        x116_peer(&good, &pairs[..31], Duration::ZERO).await,
    ];
    let f = fetcher().with_read_timeout(Duration::from_secs(1));
    // Two chunks: the mute peer fails its one and rests.
    assert_all_served(
        &f.fetch_full_blocks(&eps, &hashes[..31], None).await,
        &hashes[..31],
    );
    assert_eq!(back.conns(), 1);

    back.mute.store(false, Ordering::SeqCst);
    assert_all_served(&f.fetch_full_blocks(&eps, &hashes, None).await, &hashes);
    assert_eq!(
        back.asked(),
        vec![hashes[31]],
        "the resting peer is asked for what nobody else served"
    );
}

/// With every peer resting the call tries them all (as before X116), the
/// errors name the last peer, and a peer that came back is used again at
/// once while the other keeps resting.
#[tokio::test]
async fn all_peers_resting_are_all_tried_and_one_that_came_back_is_cleared() {
    let pairs = blocks(32);
    let hashes = hashes_of(&pairs);
    let (a, b) = (PeerLog::new(true), PeerLog::new(true));
    let eps = vec![
        x116_peer(&a, &pairs, Duration::ZERO).await,
        x116_peer(&b, &pairs, Duration::ZERO).await,
    ];
    let f = fetcher().with_read_timeout(Duration::from_millis(500));
    let ports: Vec<String> = eps.iter().map(|e| format!(":{}", e.port)).collect();
    for call in 1..=2 {
        let res = f.fetch_full_blocks(&eps, &hashes, None).await;
        assert_eq!(
            (a.conns(), b.conns()),
            (call, call),
            "call {call} tries both"
        );
        for (i, r) in res.iter().enumerate() {
            let e = r.as_ref().unwrap_err().to_string();
            assert!(
                e.contains("handshake with") && ports.iter().any(|p| e.contains(p)),
                "hash {i}: the peer's own error: {e}"
            );
        }
    }

    a.mute.store(false, Ordering::SeqCst);
    assert_all_served(&f.fetch_full_blocks(&eps, &hashes, None).await, &hashes);
    assert_eq!(b.conns(), 3, "all resting: b is tried with a");
    assert_all_served(&f.fetch_full_blocks(&eps, &hashes, None).await, &hashes);
    assert_eq!(b.conns(), 3, "a is back in use, b still rests");
}

/// The rest ends: the peer is tried again.
#[tokio::test]
async fn a_peer_is_tried_again_when_its_rest_is_over() {
    let pairs = blocks(32);
    let hashes = hashes_of(&pairs);
    let (good, mute) = (PeerLog::new(false), PeerLog::new(true));
    let eps = vec![
        x116_peer(&mute, &pairs, Duration::ZERO).await,
        x116_peer(&good, &pairs, Duration::ZERO).await,
    ];
    let rest = Duration::from_secs(2);
    let f = fetcher()
        .with_read_timeout(Duration::from_millis(500))
        .with_dead_peer_rest(rest);
    for _ in 0..2 {
        assert_all_served(&f.fetch_full_blocks(&eps, &hashes, None).await, &hashes);
    }
    assert_eq!(mute.conns(), 1, "resting");
    tokio::time::sleep(rest).await;
    assert_all_served(&f.fetch_full_blocks(&eps, &hashes, None).await, &hashes);
    assert_eq!(mute.conns(), 2, "the rest is over");
}

/// Every peer is asked for a hash, once, before the hash is given up, also
/// when a dead peer leaves the list between two rounds.
#[tokio::test]
async fn every_peer_is_asked_once_before_a_hash_is_given_up() {
    let pairs = blocks(1);
    let hashes = hashes_of(&pairs);
    let (empty, dead, good) = (PeerLog::new(false), PeerLog::new(true), PeerLog::new(false));
    let eps = vec![
        x116_peer(&empty, &[], Duration::ZERO).await,
        x116_peer(&dead, &pairs, Duration::ZERO).await,
        x116_peer(&good, &pairs, Duration::ZERO).await,
    ];
    let f = fetcher().with_read_timeout(Duration::from_millis(500));
    assert_all_served(&f.fetch_full_blocks(&eps, &hashes, None).await, &hashes);
    assert_eq!(
        (empty.asked().len(), dead.conns(), good.asked().len()),
        (1, 1, 1)
    );
}

/// A slow peer holds one chunk, not its share: the fast one takes the rest.
#[tokio::test]
async fn a_fast_peer_takes_the_chunks_a_slow_one_has_not_started() {
    let pairs = blocks(96); // 6 chunks
    let hashes = hashes_of(&pairs);
    let per_block = Duration::from_millis(60);
    let (slow, fast) = (PeerLog::new(false), PeerLog::new(false));
    let eps = vec![
        x116_peer(&slow, &pairs, per_block).await,
        x116_peer(&fast, &pairs, Duration::ZERO).await,
    ];
    let f = fetcher();
    let started = Instant::now();
    assert_all_served(&f.fetch_full_blocks(&eps, &hashes, None).await, &hashes);
    let took = started.elapsed();
    eprintln!(
        "slow served {}, fast {}, in {took:?}",
        slow.asked().len(),
        fast.asked().len()
    );
    assert!(
        fast.asked().len() > 48,
        "the fast peer serves more than half"
    );
    assert!(
        took < per_block * 48,
        "the static split took the slow peer's 48 blocks: {took:?}"
    );

    // The next call starts with the peer that was fast.
    let (slow_conns, asked) = (slow.conns(), fast.asked().len());
    assert_all_served(
        &f.fetch_full_blocks(&eps, &hashes[..16], None).await,
        &hashes[..16],
    );
    assert_eq!(
        slow.conns(),
        slow_conns,
        "one chunk: the slow peer is not asked"
    );
    assert_eq!(fast.asked().len(), asked + 16);
}

/// A peer that answers `notfound` at once does not eat the queue: after one
/// chunk with nothing served it leaves the rest to the others.
#[tokio::test]
async fn a_peer_that_serves_nothing_gets_one_chunk() {
    let pairs = blocks(96);
    let hashes = hashes_of(&pairs);
    let (empty, good) = (PeerLog::new(false), PeerLog::new(false));
    let eps = vec![
        x116_peer(&empty, &[], Duration::ZERO).await,
        x116_peer(&good, &pairs, Duration::from_millis(5)).await,
    ];
    assert_all_served(
        &fetcher().fetch_full_blocks(&eps, &hashes, None).await,
        &hashes,
    );
    assert_eq!(empty.asked(), hashes[..16].to_vec());
    assert_eq!(good.conns(), 2, "its round-1 chunks, then the failed one");
}

// ---- P7-S5: a silent peer does not hold the call ----------------------

/// Far more than a test may take.
const NEVER: Duration = Duration::from_secs(60);

/// Two good peers and a silent one that holds the first chunk: the call ends
/// soon after `hedge_after`, every block is there, and the next call leaves
/// the silent peer alone.
async fn a_silent_peer_costs_the_hedge_only(mute: bool) {
    let pairs = blocks(62);
    let hashes = hashes_of(&pairs);
    let (silent, one, two) = (PeerLog::new(mute), PeerLog::new(false), PeerLog::new(false));
    let eps = vec![
        x116_peer(&silent, &pairs, NEVER).await,
        x116_peer(&one, &pairs, Duration::ZERO).await,
        x116_peer(&two, &pairs, Duration::ZERO).await,
    ];
    let f = fetcher().with_hedge_after(Duration::from_millis(400));
    let started = Instant::now();
    assert_all_served(&f.fetch_full_blocks(&eps, &hashes, None).await, &hashes);
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(5),
        "the silent peer held it: {took:?}"
    );
    assert_eq!(silent.conns(), 1);
    let asked = one.asked().len() + two.asked().len();
    assert_eq!(asked, 62, "the good peers are asked once for each block");

    let started = Instant::now();
    assert_all_served(
        &f.fetch_full_blocks(&eps, &hashes[..16], None).await,
        &hashes[..16],
    );
    let took = started.elapsed();
    assert!(
        took < Duration::from_millis(400),
        "no hedge needed: {took:?}"
    );
    assert_eq!(silent.conns(), 1, "one chunk: the silent peer is not asked");
}

#[tokio::test]
async fn a_peer_that_never_shakes_hands_costs_the_hedge_only() {
    a_silent_peer_costs_the_hedge_only(true).await;
}

#[tokio::test]
async fn a_peer_that_never_sends_a_block_costs_the_hedge_only() {
    a_silent_peer_costs_the_hedge_only(false).await;
}

/// A slow peer that does bring its blocks is not asked for twice, however
/// long its chunk takes.
#[tokio::test]
async fn a_slow_peer_that_brings_blocks_is_not_hedged() {
    let pairs = blocks(48);
    let hashes = hashes_of(&pairs);
    let (slow, fast) = (PeerLog::new(false), PeerLog::new(false));
    let eps = vec![
        x116_peer(&slow, &pairs, Duration::from_millis(100)).await,
        x116_peer(&fast, &pairs, Duration::ZERO).await,
    ];
    let f = fetcher().with_hedge_after(Duration::from_millis(600));
    assert_all_served(&f.fetch_full_blocks(&eps, &hashes, None).await, &hashes);
    let mut asked = [slow.asked(), fast.asked()].concat();
    assert_eq!(asked.len(), 48, "each block is asked for once");
    asked.sort();
    asked.dedup();
    assert_eq!(asked.len(), 48);
    assert_eq!(slow.asked().len(), 16, "the slow peer kept its chunk");
}

/// Only silent peers: the call still ends, with an error for every hash.
#[tokio::test]
async fn only_silent_peers_end_in_errors() {
    let pairs = blocks(3);
    let hashes = hashes_of(&pairs);
    let (a, b) = (PeerLog::new(false), PeerLog::new(false));
    let eps = vec![
        x116_peer(&a, &pairs, NEVER).await,
        x116_peer(&b, &pairs, NEVER).await,
    ];
    let f = fetcher()
        .with_read_timeout(Duration::from_secs(1))
        .with_hedge_after(Duration::from_millis(200));
    let started = Instant::now();
    let res = f.fetch_full_blocks(&eps, &hashes, None).await;
    assert!(res.iter().all(Result::is_err));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!((a.asked().len(), b.asked().len()), (3, 3), "once per peer");
}

/// A deadline that passes while the queue still holds chunks: what arrived
/// is kept, the rest fails on the deadline, no further `getdata` goes out.
#[tokio::test]
async fn a_passed_deadline_stops_the_queue() {
    let pairs = blocks(64);
    let hashes = hashes_of(&pairs);
    let slow = PeerLog::new(false);
    let eps = vec![x116_peer(&slow, &pairs, Duration::from_millis(50)).await];
    let deadline = Instant::now() + Duration::from_millis(1200); // in chunk 2
    let res = fetcher()
        .fetch_full_blocks(&eps, &hashes, Some(deadline))
        .await;
    let ok = res.iter().take_while(|r| r.is_ok()).count();
    assert!((1..64).contains(&ok), "a partial result: {ok}");
    for r in &res[ok..] {
        let e = r.as_ref().unwrap_err().to_string();
        assert!(e.contains("the sync deadline passed"), "{e}");
        assert!(e.contains("127.0.0.1:"), "names the last peer: {e}");
    }
    assert!(
        slow.asked().len() < 64,
        "nothing is asked past the deadline"
    );
    assert_eq!(slow.conns(), 1);
}
