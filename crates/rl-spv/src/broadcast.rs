//! P2P transaction broadcast (PLAN §5.9) — P3-B3-2.
//!
//! [`broadcast_tx`] hands a signed raw tx to the first two endpoints and
//! listens on the third until the txid comes back as an `inv` echo
//! (independent propagation) or an InstantSend lock; a peer `reject` is a
//! typed error. Rebroadcast and the 48 h mempool drop land with B4-2.
//!
//! Built on A1's transport — `connect` + `Handshake` + frame framing, the
//! same primitives [`crate::sync::fetch`] drives: there is no second codec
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
/// `relay`: advertise a relaying peer in the version services. Senders
/// stay `relay: false` (spec 10); the ECHO LISTENER must be `relay: true`
/// — Core clears the tx-inv queue for a peer with `fRelayTxes == false`
/// (`net_processing.cpp:4540`: `if (!pto->fRelayTxes)
/// pto->setInventoryTxToSend.clear();`), so a non-relaying listener never
/// receives the `inv` echo.
async fn open(magic: [u8; 4], ep: &Endpoint, relay: bool) -> Result<Transport, BroadcastError> {
    let t = connect(ep, Proxy::None, CONNECT_TIMEOUT)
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

/// Send `tx` to `endpoints[0]` and `endpoints[1]`, then wait on
/// `endpoints[2]` for an `inv` echo of the txid or an `islock`.
///
/// At least three `host:port` endpoints are required. No `select!` over
/// `read_frame` (it is not cancel-safe): both sends go out first, then the
/// listener is read sequentially until the deadline; `reject` is a typed
/// error, any other frame (ping, addr, …) is skipped.
pub async fn broadcast_tx(
    magic: [u8; 4],
    endpoints: &[(String, u16)],
    tx: &RawTx,
) -> Result<Hash256, BroadcastError> {
    if endpoints.len() < 3 {
        return Err(BroadcastError::TooFewEndpoints { n: endpoints.len() });
    }
    let eps: Vec<Endpoint> = endpoints
        .iter()
        .take(3)
        .map(|(h, p)| Endpoint::new(h.clone(), *p))
        .collect();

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

    let mut peers = Vec::with_capacity(3);
    for (i, ep) in eps.iter().enumerate() {
        // Indices 0-1 are senders (relay: false per spec 10); index 2 is
        // the echo listener (relay: true — see `open`).
        peers.push(open(magic, ep, i == 2).await?);
    }

    // Send to the first two peers.
    for (i, ep) in eps.iter().enumerate().take(2) {
        let w = tokio::time::timeout(BROADCAST_TIMEOUT, peers[i].write_frame(&frame)).await;
        let res = match w {
            Ok(r) => r,
            Err(_) => {
                return Err(BroadcastError::Send {
                    endpoint: ep.to_string(),
                    reason: "write timeout".into(),
                });
            }
        };
        res.map_err(|e| BroadcastError::Send {
            endpoint: ep.to_string(),
            reason: e.to_string(),
        })?;
    }

    // Listen on the third peer for the echo (or a lock / reject).
    let listener_ep = eps[2].clone();
    let inv_cmd = Command::new("inv").map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let reject_cmd = Command::new("reject").map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let islock_cmd = Command::new("islock").map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let deadline = tokio::time::Instant::now() + BROADCAST_TIMEOUT;
    loop {
        let raw = tokio::time::timeout_at(deadline, peers[2].read_frame())
            .await
            .map_err(|_| BroadcastError::NoEcho {
                secs: BROADCAST_TIMEOUT.as_secs(),
            })?
            .map_err(|e| BroadcastError::Read {
                endpoint: listener_ep.to_string(),
                reason: e.to_string(),
            })?;
        let f = Frame::decode(&raw).map_err(|e| BroadcastError::Frame {
            reason: e.to_string(),
        })?;
        if f.command == reject_cmd {
            let reason = match Payload::decode(&f.command, &f.payload).map_err(|e| {
                BroadcastError::Frame {
                    reason: e.to_string(),
                }
            })? {
                Payload::Reject(r) => format!("{} ({})", r.reason, r.sub_reason),
                _ => "reject payload".to_string(),
            };
            return Err(BroadcastError::Rejected {
                endpoint: listener_ep.to_string(),
                reason,
            });
        }
        if f.command == islock_cmd {
            return Ok(txid);
        }
        if f.command != inv_cmd {
            continue;
        }
        let Payload::Inv(invs) =
            Payload::decode(&f.command, &f.payload).map_err(|e| BroadcastError::Frame {
                reason: e.to_string(),
            })?
        else {
            continue;
        };
        if invs
            .iter()
            .any(|i| i.inv_type == InvType::Tx && i.hash == txid)
        {
            return Ok(txid);
        }
        // Anything else (ping, addr, …) is skipped: the deadline bounds the loop.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::network::Params;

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
        let e = broadcast_tx(Params::REGTEST.magic, &[], &tx)
            .await
            .unwrap_err();
        assert_eq!(e, BroadcastError::TooFewEndpoints { n: 0 });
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
}
