//! Best-ChainLock fetch over a live peer (PLAN §5.2 step 6).
//!
//! Core answers a BIP35 `mempool` request by queueing the mempool tx invs and
//! then appending the best ChainLock as an inventory entry:
//! `CInv(MSG_CLSIG, SerializeHash(pindexBestChainLock->GetBlockHash()))`
//! (`net_processing.cpp` ~4581, RTM develop@458a069). The block itself is
//! fetched with `getdata` as usual. [`fetch_best_clsig`] replays that exchange
//! against seeded endpoints:
//!
//! 1. connect + version handshake; require `NODE_BLOOM` — Core disconnects
//!    peers without it on `mempool`, so non-bloom seeds are skipped, not
//!    fatal;
//! 2. send a bare `mempool`;
//! 3. read frames until the deadline: the first `inv` entry of type `clsig`
//!    triggers one `getdata` for that hash; the resulting `clsig` message is
//!    returned decoded. Unrelated pushes (`addr`, `sendheaders`, txs from the
//!    mempool inv) are skipped, not fatal; a `reject` ends the attempt on that
//!    peer.
//!
//! No signature is verified here — that is [`super::ChainLockGuard::check`]'s
//! job. This module only delivers the wire object.

use std::time::{Duration, Instant};

use rl_p2p::cmd::{Command, names};
use rl_p2p::discovery::{Inv, InvType};
use rl_p2p::framing::Frame;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::{Endpoint, Proxy, connect};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::network::Params;
use thiserror::Error;

use super::Clsig;

/// `NODE_BLOOM` — Raptoreum Core `protocol.h` assigns it service bit 2
/// (`(1 << 2) = 0x4`), unlike Bitcoin Core where it is bit 8 (`0x100`).
pub const SERVICE_NODE_BLOOM: u64 = 0x4;

/// Why no best ChainLock was obtained.
#[derive(Debug, Error)]
pub enum ClsigFetchError {
    /// No endpoint completed a version handshake advertising `NODE_BLOOM`.
    #[error("no peer with NODE_BLOOM among {0} endpoints (handshake failures or services missing)")]
    NoBloomPeer(usize),
    /// Every bloom peer was asked but the deadline expired before a `clsig`
    /// arrived (or every attempt failed before the deadline).
    #[error("no clsig from any peer within the deadline")]
    DeadlineExceeded,
}

/// Fetch the best ChainLock signature from live peers.
///
/// Tries the endpoints in order; each attempt that fails (connect, handshake,
/// non-bloom peer, reject, per-peer timeout) moves on to the next until the
/// overall `deadline` expires. Returns the first `clsig` message delivered.
///
/// * `params` — chain parameters (magic for framing + handshake).
/// * `endpoints` — peers to try, in order.
/// * `proxy` — routing (pass `Proxy::None` for direct).
/// * `connect_timeout` — per-attempt connect/handshake budget.
/// * `deadline` — total wall-clock budget for the whole exchange.
pub async fn fetch_best_clsig(
    params: &Params,
    endpoints: &[Endpoint],
    proxy: Proxy,
    connect_timeout: Duration,
    deadline: Duration,
) -> Result<Clsig, ClsigFetchError> {
    let cfg = HandshakeConfig::from_params(params);
    let started = Instant::now();
    let mut bloom_peers = 0usize;

    for ep in endpoints {
        if started.elapsed() >= deadline {
            break;
        }
        let per_peer = deadline
            .saturating_sub(started.elapsed())
            .max(Duration::from_millis(1));
        let outcome = attempt_one(ep, proxy, connect_timeout, &cfg, per_peer).await;
        match outcome {
            Ok(clsig) => return Ok(clsig),
            Err(AttemptOutcome::NoHandshake(msg)) => {
                eprintln!("cl_fetch: {ep}: {msg}");
            }
            Err(AttemptOutcome::NoBloom) => {
                eprintln!("cl_fetch: {ep}: no NODE_BLOOM service, skipping mempool");
            }
            Err(AttemptOutcome::ExchangeFailed(msg)) => {
                bloom_peers += 1;
                eprintln!("cl_fetch: {ep}: {msg}");
            }
        }
    }

    if bloom_peers == 0 {
        Err(ClsigFetchError::NoBloomPeer(endpoints.len()))
    } else {
        Err(ClsigFetchError::DeadlineExceeded)
    }
}

/// One endpoint's attempt result.
#[derive(Debug)]
enum AttemptOutcome {
    /// Connect or version handshake failed — no services known.
    NoHandshake(String),
    /// Peer handshaken but has no NODE_BLOOM; `mempool` was never sent.
    NoBloom,
    /// Bloom peer handshaken, the exchange ran, but no `clsig` came back.
    ExchangeFailed(String),
}

async fn attempt_one(
    ep: &Endpoint,
    proxy: Proxy,
    connect_timeout: Duration,
    cfg: &HandshakeConfig,
    budget: Duration,
) -> Result<Clsig, AttemptOutcome> {
    // 1. Connect + handshake; require NODE_BLOOM.
    let transport =
        match tokio::time::timeout(connect_timeout, connect(ep, proxy, connect_timeout)).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => return Err(AttemptOutcome::NoHandshake(format!("connect: {e}"))),
            Err(_) => return Err(AttemptOutcome::NoHandshake("connect timeout".to_string())),
        };
    let mut hs = Handshake::new(transport, cfg.clone());
    let info = match tokio::time::timeout(connect_timeout, hs.start(connect_timeout)).await {
        Ok(Ok(i)) => i,
        Ok(Err(e)) => return Err(AttemptOutcome::NoHandshake(format!("handshake: {e}"))),
        Err(_) => return Err(AttemptOutcome::NoHandshake("handshake timeout".to_string())),
    };
    if info.services & SERVICE_NODE_BLOOM == 0 {
        return Err(AttemptOutcome::NoBloom);
    }
    let mut t = hs.into_inner();

    // 2. Bare mempool request (empty payload).
    let mempool_cmd =
        Command::new(names::MEMPOOL).map_err(|e| AttemptOutcome::ExchangeFailed(e.to_string()))?;
    let frame = Frame::new(cfg.magic, mempool_cmd, Vec::new())
        .map_err(|e| AttemptOutcome::ExchangeFailed(e.to_string()))?;
    t.write_frame(&frame)
        .await
        .map_err(|e| AttemptOutcome::ExchangeFailed(format!("write mempool: {e}")))?;

    // 3. Read until clsig. The mempool inv may be split across messages and
    // interleaved with pushes (addr, sendheaders); collect clsig entries as
    // they arrive and getdata the first one.
    let getdata_cmd =
        Command::new(names::GETDATA).map_err(|e| AttemptOutcome::ExchangeFailed(e.to_string()))?;
    let reject_cmd =
        Command::new(names::REJECT).map_err(|e| AttemptOutcome::ExchangeFailed(e.to_string()))?;
    let mut getdata_sent = false;
    let peer_started = Instant::now();

    loop {
        if peer_started.elapsed() >= budget || budget <= Duration::from_millis(1) {
            return Err(AttemptOutcome::ExchangeFailed(
                "per-peer deadline expired waiting for clsig".to_string(),
            ));
        }
        let raw = match tokio::time::timeout(
            budget.saturating_sub(peer_started.elapsed()),
            t.read_frame(),
        )
        .await
        {
            Ok(Ok(raw)) => raw,
            Ok(Err(e)) => return Err(AttemptOutcome::ExchangeFailed(format!("read: {e}"))),
            Err(_) => {
                return Err(AttemptOutcome::ExchangeFailed(
                    "per-peer deadline expired waiting for clsig".to_string(),
                ));
            }
        };
        let f = Frame::decode(&raw)
            .map_err(|e| AttemptOutcome::ExchangeFailed(format!("frame decode: {e}")))?;
        let payload = match Payload::decode(&f.command, &f.payload) {
            Ok(p) => p,
            Err(e) => {
                // A push we cannot decode: skip, not fatal (mirrors SML fetch).
                eprintln!("cl_fetch: {ep}: undecodable {:?} frame: {e}", f.command);
                continue;
            }
        };
        match payload {
            Payload::Inv(items) => {
                if let Some(inv) = items.iter().find(|i| i.inv_type == InvType::Clsig)
                    && !getdata_sent
                {
                    getdata_sent = true;
                    let fd = Frame::new(
                        cfg.magic,
                        getdata_cmd,
                        encode_inv(*inv)
                            .map_err(|e| AttemptOutcome::ExchangeFailed(e.to_string()))?,
                    )
                    .map_err(|e| AttemptOutcome::ExchangeFailed(format!("frame getdata: {e}")))?;
                    t.write_frame(&fd).await.map_err(|e| {
                        AttemptOutcome::ExchangeFailed(format!("write getdata: {e}"))
                    })?;
                }
            }
            Payload::Clsig(c) => return Ok(c),
            // Core rejects malformed requests with `reject`; a rejected
            // attempt ends on this peer (try the next).
            Payload::Reject(r) if f.command == reject_cmd => {
                return Err(AttemptOutcome::ExchangeFailed(format!(
                    "rejected by peer ({}): {} / {}",
                    r.message, r.reason, r.sub_reason
                )));
            }
            // addr / sendheaders / ping / mempool txs / blocks: skip.
            _ => {}
        }
    }
}

/// Encode an inv vector (compact size + entries) for a `getdata` frame.
fn encode_inv(inv: Inv) -> Result<Vec<u8>, String> {
    let mut enc = Encoder::new();
    Payload::GetData(vec![inv])
        .encode(&mut enc)
        .map_err(|e| format!("encode getdata payload: {e}"))?;
    Ok(enc.finish())
}
