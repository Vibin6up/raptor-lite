//! Spork fetch over a live peer (spec 07, PLAN §3.7).
//!
//! Core answers a bare `getsporks` by pushing one `spork` message per stored
//! (spork id, signer) pair — `CSporkManager::ProcessSpork`'s GETSPORKS branch
//! iterates `mapSporkHashesToMessages` and sends each message in a single
//! burst (`net_processing.cpp`, develop@458a069). [`fetch_sporks`] replays
//! that exchange against one endpoint:
//!
//! 1. connect + version handshake;
//! 2. send a bare `getsporks`;
//! 3. read frames until the deadline, collecting every decodable `spork`
//!    payload; the burst completes once the settle window elapses after the
//!    first spork arrives. Unrelated pushes are skipped, not fatal; a
//!    `reject` ends the attempt on that peer.
//!
//! No signature is verified here — that is [`super::verify`]'s job. This
//! module only delivers the wire objects.

use std::time::{Duration, Instant};

use rl_p2p::cmd::{Command, names};
use rl_p2p::framing::Frame;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::{Endpoint, Proxy, connect};
use rl_p2p::spork::Spork;
use rl_primitives::network::Params;
use thiserror::Error;

/// Settle window after the first `spork` arrives before the burst is
/// considered complete: Core sends the whole burst synchronously inside the
/// `getsporks` handler, so everything lands within milliseconds of each
/// other. A 2 s window was already generous, and it was never actually
/// enforced — the completion check ran only between frames, so a peer that
/// went quiet right after the burst held the fetch out past the settle (the
/// P4-G-F12 timed run measured ~10.5 s of "settle"). The read loop now caps
/// its budget at this window as a hard timer, so the burst settles fast:
/// 500 ms is a wide margin over the observed sub-millisecond burst spread.
const SETTLE: Duration = Duration::from_millis(500);

/// Why no spork messages were obtained.
#[derive(Debug, Error)]
pub enum SporkFetchError {
    /// Connect or version handshake failed for the endpoint.
    #[error("{0}: {1}")]
    NoHandshake(String, String),
    /// The peer rejected the request.
    #[error("rejected by {0}: {1}")]
    Rejected(String, String),
}

/// Fetch the peer's spork messages.
///
/// * `params` — chain parameters (magic for framing + handshake).
/// * `ep` — the peer to ask (e.g. the regtest controller).
/// * `proxy` — routing (pass `Proxy::None` for direct).
/// * `connect_timeout` — connect/handshake budget.
/// * `deadline` — total wall-clock budget for the exchange; the result is
///   returned early once the burst has settled (see `SETTLE`).
pub async fn fetch_sporks(
    params: &Params,
    ep: &Endpoint,
    proxy: Proxy,
    connect_timeout: Duration,
    deadline: Duration,
) -> Result<Vec<Spork>, SporkFetchError> {
    let cfg = HandshakeConfig::from_params(params);
    let started = Instant::now();

    // 1. Connect + handshake.
    let transport =
        match tokio::time::timeout(connect_timeout, connect(ep, proxy, connect_timeout)).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                return Err(SporkFetchError::NoHandshake(
                    ep.to_string(),
                    format!("connect: {e}"),
                ));
            }
            Err(_) => {
                return Err(SporkFetchError::NoHandshake(
                    ep.to_string(),
                    "connect timeout".to_string(),
                ));
            }
        };
    let mut hs = Handshake::new(transport, cfg.clone());
    let _info = match tokio::time::timeout(connect_timeout, hs.start(connect_timeout)).await {
        Ok(Ok(i)) => i,
        Ok(Err(e)) => {
            return Err(SporkFetchError::NoHandshake(
                ep.to_string(),
                format!("handshake: {e}"),
            ));
        }
        Err(_) => {
            return Err(SporkFetchError::NoHandshake(
                ep.to_string(),
                "handshake timeout".to_string(),
            ));
        }
    };
    let mut t = hs.into_inner();

    // 2. Bare getsporks request (empty payload).
    let cmd = Command::new(names::GETSPORKS).map_err(|e| {
        SporkFetchError::NoHandshake(ep.to_string(), format!("build getsporks: {e}"))
    })?;
    let frame = Frame::new(cfg.magic, cmd, Vec::new()).map_err(|e| {
        SporkFetchError::NoHandshake(ep.to_string(), format!("frame getsporks: {e}"))
    })?;
    t.write_frame(&frame).await.map_err(|e| {
        SporkFetchError::NoHandshake(ep.to_string(), format!("write getsporks: {e}"))
    })?;

    // 3. Read until the burst settles.
    let mut sporks = Vec::new();
    let mut first_spork: Option<Instant> = None;
    loop {
        let now = Instant::now();
        let elapsed = now.duration_since(started);
        if elapsed >= deadline {
            break;
        }
        // P4-G-F12: Core pushes the whole spork set in one synchronous burst
        // (the GETSPORKS handler sends every stored message back-to-back), so
        // once the first spork has arrived the burst is done `SETTLE` later.
        // Cap the read budget at that window — a real timer, not a check that
        // only runs between frames — so a peer that goes quiet right after the
        // burst does not hold the fetch out to the full deadline. Before the
        // first spork the budget is just the remaining deadline.
        let budget = match first_spork {
            Some(first) => {
                let settle_at = first + SETTLE;
                if now >= settle_at {
                    break;
                }
                std::cmp::min(deadline - elapsed, settle_at - now)
            }
            None => deadline - elapsed,
        };
        let raw =
            match tokio::time::timeout(budget, t.read_frame()).await
            {
                Ok(Ok(raw)) => raw,
                Ok(Err(e)) => {
                    return Err(SporkFetchError::NoHandshake(
                        ep.to_string(),
                        format!("read: {e}"),
                    ));
                }
                Err(_) => break,
            };
        let f = Frame::decode(&raw).map_err(|e| {
            SporkFetchError::NoHandshake(ep.to_string(), format!("frame decode: {e}"))
        })?;
        let payload = match Payload::decode(&f.command, &f.payload) {
            Ok(p) => p,
            Err(e) => {
                // A push we cannot decode: skip, not fatal (mirrors CL fetch).
                eprintln!("spork_fetch: {ep}: undecodable {:?} frame: {e}", f.command);
                continue;
            }
        };
        match payload {
            Payload::Spork(s) => {
                if first_spork.is_none() {
                    first_spork = Some(Instant::now());
                }
                sporks.push(s);
            }
            Payload::Reject(r) => {
                return Err(SporkFetchError::Rejected(
                    ep.to_string(),
                    format!("{}: {}", r.message, r.reason),
                ));
            }
            // addr / sendheaders / ping / invs: skip.
            _ => {}
        }
    }

    if sporks.is_empty() {
        return Err(SporkFetchError::NoHandshake(
            ep.to_string(),
            "no spork messages before the deadline".to_string(),
        ));
    }
    Ok(sporks)
}
