//! Event values that `rl-wallet` consumes from the SPV lane (PLAN §4.3 / §4.7).
//!
//! These are plain in-process data — no channels, no `Core` handle, no wire
//! format (the SPV lane hands them straight to the wallet callback). Keeping
//! them in `rl-primitives` is what lets both lanes compile in parallel on top
//! of one frozen contract.
//!
//! [`ChainEvent`] is the closed set the GUI observes; adding a variant is a
//! contract change (PLAN §4.7), so P1 cards extend through the checklist
//! process rather than in place.

use crate::hash::Hash256;
use crate::tx::RawTx;

/// A transaction relevant to the wallet plus its confirmation context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelevantTx {
    /// The decoded transaction (spec 04-transactions).
    pub tx: RawTx,
    /// Confirmations at delivery time (0 = seen unconfirmed).
    pub confirmations: u64,
    /// Depth in the mempool/chain when first observed, if known
    /// (`None` for a just-observed unconfirmed tx).
    pub depth: Option<u64>,
}

/// The closed set of chain-side events the wallet (and GUI) consume (PLAN §4.7
/// `Event` enum). `rl-core` emits these; `rl-wallet` matches on them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChainEvent {
    /// A tx touching our scripts arrived (mempool or newly mined).
    RelevantTx(RelevantTx),
    /// A block we have been following was seen at this height.
    BlockSeen(u64),
    /// LLMQ finality reached this block hash (spec 09-llmq-chainlocks):
    /// the wallet may treat everything up to it as irreversible.
    Finalized(Hash256),
    /// Peer connection count changed.
    ConnectionState {
        /// Peers currently connected.
        connected: u32,
        /// Peer limit configured on the node.
        limit: u32,
    },
    /// The SPV lane hit an error the wallet should surface to the user.
    Error(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tx() -> RawTx {
        // Contract-shape tx (P0-06 stub): placeholder fields; the event layer
        // needs the type to move, clone and compare — nothing more.
        RawTx {
            version: 2,
            tx_type: 0,
            inputs: Vec::new(),
            outputs: Vec::new(),
            nlocktime: 0,
            extra_payload: Vec::new(),
        }
    }

    #[test]
    fn events_are_plain_data() {
        let ev = ChainEvent::RelevantTx(RelevantTx {
            tx: sample_tx(),
            confirmations: 0,
            depth: None,
        });
        let _cloned = ev.clone();

        let finalized = ChainEvent::Finalized(Hash256::ZERO);
        assert_eq!(finalized, ChainEvent::Finalized(Hash256::ZERO));
        assert_ne!(finalized, ChainEvent::BlockSeen(1));

        assert_eq!(
            ChainEvent::ConnectionState {
                connected: 3,
                limit: 8
            },
            ChainEvent::ConnectionState {
                connected: 3,
                limit: 8
            }
        );
        assert_eq!(ChainEvent::BlockSeen(42), ChainEvent::BlockSeen(42));
        assert_eq!(
            ChainEvent::Error("boom".into()),
            ChainEvent::Error("boom".into())
        );
    }

    #[test]
    fn relevant_tx_carries_confirmation_context() {
        let rt = RelevantTx {
            tx: sample_tx(),
            confirmations: 7,
            depth: Some(2),
        };
        assert_eq!(rt.confirmations, 7);
        assert_eq!(rt.depth, Some(2));
        assert_eq!(rt, rt.clone());

        let unconfirmed = RelevantTx {
            tx: sample_tx(),
            confirmations: 0,
            depth: None,
        };
        assert_ne!(unconfirmed, rt);
    }
}
