//! P2P broadcast seam (PLAN §5.9) — P3-B3-2.
//!
//! [`crate::api::Core::confirm`] (api.rs row 567) hands the signed tx to a
//! [`Broadcaster`]: the tx goes to two peers, and success is an `inv` echo
//! of its txid from a third peer (independent propagation) or an
//! InstantSend lock; a peer `reject` is [`CoreError::BroadcastRejected`].
//! Rebroadcast and the 48 h mempool drop land with B4-2.
//!
//! **Layering (PLAN §4.3).** The wire side lives in
//! [`rl_spv::broadcast`] (built on rl-p2p's transport, handshake and
//! framing — the same primitives as `rl_spv::sync::fetch`): layering
//! forbids `rl-core → rl-p2p`, so rl-core holds no wire code and wraps the
//! spv function behind the dyn-compatible [`Broadcaster`] trait instead.
//! (A first draft of this module carried a private copy of the spec-10
//! codec; the card review rejected the second codec after the P3-A4-4B
//! wire-format fixes — the network bytes are rl-p2p's, full stop.)
//!
//! Secrets never cross this boundary (AGENTS rule 8): only raw tx bytes,
//! public endpoints and node-side reject reasons.

use std::future::Future;
use std::pin::Pin;

use rl_primitives::network::Params;
use rl_primitives::tx::{RawTx, Txid};

use crate::api::CoreError;

/// Broadcasts signed transactions to the P2P network (PLAN §5.9).
///
/// Dyn-compatible on purpose: the runtime stores `Arc<dyn Broadcaster>`
/// and [`crate::api::Core::confirm`] awaits the boxed future only after dropping the
/// runtime's std-Mutex guard (never across `.await`).
pub trait Broadcaster: Send + Sync {
    /// Broadcast `tx`; resolves to the tx's txid once propagation is
    /// confirmed (echo / lock), or a typed error (reject / timeout /
    /// transport).
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>>;
}

/// The production broadcaster: two sender peers + a third echo listener via
/// [`rl_spv::broadcast::broadcast_tx`].
#[derive(Clone, Debug)]
pub struct P2pBroadcaster {
    /// Message magic for the chain (wire order; [`Params::magic`]).
    magic: [u8; 4],
    /// Peer endpoints as `host:port` — the first two receive the tx, the
    /// third waits for the `inv` echo (regtest: any three smartnodes).
    endpoints: Vec<(String, u16)>,
}

impl P2pBroadcaster {
    /// Build for an explicit magic.
    pub fn new(magic: [u8; 4], endpoints: Vec<(String, u16)>) -> Self {
        Self { magic, endpoints }
    }

    /// Build from chain params.
    pub fn from_params(params: &Params, endpoints: Vec<(String, u16)>) -> Self {
        Self::new(params.magic, endpoints)
    }
}

impl Broadcaster for P2pBroadcaster {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        let magic = self.magic;
        let endpoints = self.endpoints.clone();
        Box::pin(async move {
            rl_spv::broadcast::broadcast_tx(magic, &endpoints, tx)
                .await
                .map_err(|e| match e {
                    rl_spv::broadcast::BroadcastError::Rejected { reason, .. } => {
                        CoreError::BroadcastRejected(reason)
                    }
                    other => CoreError::Io(other.to_string()),
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Test fake: records what it was asked to broadcast.
    #[derive(Default)]
    pub struct FakeBroadcaster;

    impl Broadcaster for FakeBroadcaster {
        fn broadcast<'a>(
            &'a self,
            tx: &'a RawTx,
        ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
            let id = tx.txid();
            Box::pin(async move { Ok(id) })
        }
    }

    fn empty_tx() -> RawTx {
        RawTx {
            version: 1,
            tx_type: 0,
            inputs: vec![],
            outputs: vec![],
            nlocktime: 0,
            extra_payload: vec![],
        }
    }

    #[tokio::test]
    async fn dyn_compatibility_and_fake_roundtrip() {
        let b: Arc<dyn Broadcaster> = Arc::new(FakeBroadcaster);
        let tx = empty_tx();
        let id = b.broadcast(&tx).await.expect("fake broadcast");
        assert_eq!(id, tx.txid());
    }

    #[tokio::test]
    async fn p2p_broadcaster_needs_three_endpoints() {
        // Fewer than three endpoints fails closed before any network IO.
        let b: Arc<dyn Broadcaster> = Arc::new(P2pBroadcaster::from_params(
            &Params::REGTEST,
            vec![("127.0.0.1".into(), 1)],
        ));
        let tx = empty_tx();
        let e = b.broadcast(&tx).await.unwrap_err();
        assert!(
            matches!(e, CoreError::Io(ref m) if m.contains("needs 3 endpoints")),
            "unexpected error: {e:?}"
        );
    }
}
