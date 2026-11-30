//! P2P broadcast seam (PLAN §5.9) — P3-B3-2.
//!
//! [`crate::api::Core::confirm`] (api.rs row 567) hands the signed tx to a
//! [`Broadcaster`]: the tx goes to two peers, and success is an `inv` echo
//! of its txid from a third peer (independent propagation) or an
//! InstantSend lock; rejects from every written peer, on two subnets
//! (rl-spv's vote rule, P6-X28), are [`CoreError::BroadcastRejected`].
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

use crate::api::{CoreError, CoreWarning};

pub use rl_spv::broadcast::SendNotes;

/// The Unconfirmed warning (P6-F002): the tx went out, nothing echoed it
/// within the budget.
pub const UNCONFIRMED_WARNING: &str = "Sent — waiting for the network to confirm it";

/// What the user is told after a peer rejected a send that still went out
/// (Unconfirmed, P6-V40b finding 040): that reject does not prove the tx is
/// dead — another peer may have relayed it — so a retry could pay twice.
pub const MAY_STILL_GO_THROUGH: &str =
    "This payment may still go through; check Activity before sending again";

/// What the user is told while an Unconfirmed send's coins stay held
/// (P6-X28, a1F Q1): until it confirms, or until the 48 h mempool drop.
pub const COINS_RESERVED: &str = "The coins stay reserved until it confirms (up to 48 h)";

/// What the user is told when the send failed with
/// [`CoreError::BroadcastRejected`] (P6-X28, the owner, 21:1x Q1 = A): two
/// network peers on different subnets refused it (rl-spv's vote rule), so
/// the send was undone — followed by the reason and [`NOTHING_RECORDED`].
pub const REFUSED_BY_TWO_PEERS: &str = "Two network peers refused the send";

/// What follows a refused send (P6-X28, Q1 = A): the wallet undid its
/// record and freed the coins.
pub const NOTHING_RECORDED: &str = "Nothing was recorded; you can send again";

/// How a send that never left starts (P6-R13 F1): fewer peers than a send
/// needs could be reached. A [`CoreError::Io`] like a file failure, so the
/// GUI tells the two apart by these words.
pub const NETWORK_NOT_REACHED: &str = "the network could not be reached";

/// How every other failed broadcast starts (P6-R13 F1): not a file failure.
pub const BROADCAST_FAILED: &str = "the broadcast failed";

/// What the user is told when two network peers refused the send for its
/// fee (P6-V06 finding 004, the owner, 11-22; P6-X28 Q1 = A) — in plain words,
/// followed by [`NOTHING_RECORDED`] and the GUI's Priority offer.
pub const FEE_TOO_LOW: &str = "Two network peers refused the send: its fee was too low";

/// The tx went out to one of the two senders only (P6-V40b).
pub const ONE_PEER_WARNING: &str = "Sent to one peer only — the second peer did not take it";

/// The draft warning on a send that spends a coin of a send the network
/// refused in the last 48 h (P6-X78, option C): the review sheet states
/// that only one of the two can confirm. Core has no replace-by-fee, so
/// this is the wallet's answer to "cancel" and "speed up".
pub const SPENDS_A_REFUSED_COIN: &str = "This send spends a coin of a send the network refused, so only one of the two can ever go through";

/// What the user is told when a peer answered the send with Core's
/// double-spend reject (P6-X79, drafted in the a1 fix-check, v1.1 brief):
/// another transaction already spends one of its coins in that peer's
/// mempool. The send stays recorded and its coins stay held (a peer's 0x12
/// never undoes it, P6-X28) until one of the two confirms, or the 48 h drop.
pub const CONFLICT_WARNING: &str = "Another transaction is spending the same coins, so this \
     payment will probably not go through. Check Activity before sending again. The coins stay \
     reserved until one of them confirms (up to 48 h)";

/// Core's reject reason (code 0x12) for a tx that spends a coin a mempool
/// tx already spends (validation.cpp:660). Core's other 0x12 reasons
/// (`txn-already-in-mempool`, `txn-already-known`) mean the peer holds this
/// very tx, so they are no conflict.
const MEMPOOL_CONFLICT: &str = "txn-mempool-conflict";

/// P6-X79: the peer's reject reason says another spend of the same coins
/// is in its mempool (read from the cleaned text that `shown_reason` gives).
#[must_use]
pub fn is_conflict_reason(reason: &str) -> bool {
    shown_reason(reason).contains(MEMPOOL_CONFLICT)
}

/// P6-X79: the send went out but a peer reported it as a double spend
/// (Unconfirmed with a conflict reason). The recorder then keeps its own
/// change out of coin selection while it stays unconfirmed.
#[must_use]
pub fn conflict_reported(notes: &SendNotes) -> bool {
    notes.unconfirmed
        && notes
            .reject_reason
            .as_deref()
            .is_some_and(is_conflict_reason)
}

/// The warnings a sent tx's [`SendNotes`] raise (P6-V40b): each one rides
/// `Event::Warning`, never a failure — the send went out. P6-X79: a peer's
/// double-spend reject raises [`CONFLICT_WARNING`] instead of the generic
/// reject text.
#[must_use]
pub fn send_warnings(notes: &SendNotes) -> Vec<CoreWarning> {
    let mut out = Vec::new();
    if notes.unconfirmed {
        out.push(CoreWarning::Message(match &notes.reject_reason {
            Some(r) if is_conflict_reason(r) => CONFLICT_WARNING.to_owned(),
            Some(r) => format!(
                "{UNCONFIRMED_WARNING}. A peer rejected it ({}). {MAY_STILL_GO_THROUGH}. {COINS_RESERVED}",
                shown_reason(r)
            ),
            None => format!("{UNCONFIRMED_WARNING}. {COINS_RESERVED}"),
        }));
    }
    if notes.one_peer {
        out.push(CoreWarning::Message(ONE_PEER_WARNING.to_owned()));
    }
    out
}

/// A peer's reject text as the user sees it: printable ASCII only, at most
/// [`rl_spv::broadcast::REASON_MAX`] characters — the text is the peer's, so a hostile
/// one must not fill the line, nor reorder or hide part of it (P6-X06,
/// finding 115). rl-spv already cleans it where the frame is decoded; this
/// applies the same rule ([`rl_spv::broadcast::clean_reason`], P6-X28) to
/// whatever reaches the user, so the rule lives in one place.
fn shown_reason(r: &str) -> String {
    rl_spv::broadcast::clean_reason(r)
}

/// Broadcasts signed transactions to the P2P network (PLAN §5.9).
///
/// Dyn-compatible on purpose: the runtime stores `Arc<dyn Broadcaster>`
/// and [`crate::api::Core::confirm`] awaits the boxed future only after dropping the
/// runtime's std-Mutex guard (never across `.await`).
pub trait Broadcaster: Send + Sync {
    /// Broadcast `tx`; resolves to the tx's txid once it is out: accepted
    /// (echo / lock) or unconfirmed (written to a peer, nothing echoed
    /// within the budget — the notes say so).
    ///
    /// The contract P6-X01 relies on: `Err` means the network did NOT take
    /// the tx — it was never written to a peer (too few peers, connect,
    /// handshake, write failure), or every peer it was written to rejected
    /// it, from two subnets and never with a duplicate (0x12) code
    /// ([`CoreError::BroadcastRejected`], P6-X28). The recorder then undoes the
    /// send's ledger record and frees its coins. An outcome the broadcaster
    /// cannot know (a timeout after a write) must be `Ok`, never `Err`.
    ///
    /// A create goes to one peer first (P6-AS4), so a taken name costs one
    /// peer, not the whole set. Once any peer holds the tx (a 0x12, the
    /// listener's announcement) a later refusal is `Ok` unconfirmed, never
    /// `Err`: the create may still be mined. With a silent first peer a relay
    /// refusal undoes the send only when two networks say the name is taken;
    /// any other refusal is likewise `Ok` unconfirmed. It never reports `Err`
    /// ("nothing was spent") while the create may go through.
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>>;

    /// P6-X56: `true` only for the recording layer
    /// ([`crate::spv::RecordingBroadcaster`]), which records an own send,
    /// announces it and raises its caveats. The SPV runtime adds that layer
    /// to the wired broadcaster only when this says `false`, so the stack
    /// holds exactly one, whoever wired it. Two layers lose every caveat:
    /// the inner one finds the outer one's record, takes the send notes and
    /// stays silent.
    fn records_own_sends(&self) -> bool {
        false
    }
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
    /// SOCKS5 proxy address every open is routed through (P4F-12
    /// decision 1; the resolved form of `CoreConfig.socks5`, parsed in the
    /// CLI): `None` connects direct; a set address that cannot be reached
    /// is a broadcast error — never a partially direct send.
    socks5: Option<std::net::SocketAddr>,
}

impl P2pBroadcaster {
    /// Build for an explicit magic.
    pub fn new(magic: [u8; 4], endpoints: Vec<(String, u16)>) -> Self {
        Self {
            magic,
            endpoints,
            socks5: None,
        }
    }

    /// Build from chain params.
    pub fn from_params(params: &Params, endpoints: Vec<(String, u16)>) -> Self {
        Self::new(params.magic, endpoints)
    }

    /// Route every broadcast open through the SOCKS5 proxy at that
    /// address (P4F-12): fail closed — a proxy failure is a
    /// [`CoreError::Io`], never a direct fallback that would leak the
    /// user's IP for a send that was supposed to go through the proxy.
    #[must_use]
    pub fn with_socks5(mut self, socks5: Option<std::net::SocketAddr>) -> Self {
        self.socks5 = socks5;
        self
    }
}

impl Broadcaster for P2pBroadcaster {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        let magic = self.magic;
        let endpoints = self.endpoints.clone();
        let socks5 = self.socks5;
        Box::pin(async move {
            // P6-AS4 (asset-create spec Q4): a create goes to one peer
            // first, so a taken name costs one peer, not all of them.
            // Mints and every other tx use the normal broadcast.
            if tx.tx_type == u16::from(rl_primitives::tx::TxType::NewAsset.to_u8()) {
                return rl_spv::broadcast::broadcast_one_first(magic, &endpoints, tx, socks5)
                    .await
                    .map_err(core_error);
            }
            rl_spv::broadcast::broadcast_tx(magic, &endpoints, tx, socks5)
                .await
                .map_err(core_error)
        })
    }
}

/// A broadcast failure as Core reports it. A peer's reject keeps only its
/// cleaned text ([`shown_reason`], P6-X06 finding 115): the send's failure
/// line and a consolidation's last reason read this one string. P6-X83:
/// whether it was a fee refusal is rl-spv's typed flag (every vote had the
/// fee code), carried as it is; nothing reads it from the text.
fn core_error(e: rl_spv::broadcast::BroadcastError) -> CoreError {
    use rl_spv::broadcast::BroadcastError as E;
    match e {
        E::Rejected { reason, fee, .. } => CoreError::BroadcastRejected {
            reason: shown_reason(&reason),
            fee,
        },
        // Nothing was sent: no peer had it yet.
        E::TooFewEndpoints { .. }
        | E::NotEnoughOpen { .. }
        | E::Connect { .. }
        | E::Handshake { .. } => CoreError::Io(format!("{NETWORK_NOT_REACHED}: {e}")),
        other => CoreError::Io(format!("{BROADCAST_FAILED}: {other}")),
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

    /// P6-R13 F1: a broadcast that reached too few peers and one that failed
    /// later start with their own words: neither is a file problem.
    #[test]
    fn a_failed_broadcast_is_not_a_file_problem() {
        use rl_spv::broadcast::BroadcastError as E;
        for (e, starts) in [
            (E::NotEnoughOpen { n: 1 }, NETWORK_NOT_REACHED),
            (E::TooFewEndpoints { n: 0 }, NETWORK_NOT_REACHED),
            (E::NoEcho { secs: 30 }, BROADCAST_FAILED),
        ] {
            let CoreError::Io(m) = core_error(e) else {
                panic!("Io");
            };
            assert!(m.starts_with(starts), "{m}");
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

    /// P6-V40b (finding 040): a sent tx's notes reach the caller as
    /// warnings — the one-peer note and an Unconfirmed send's reject reason
    /// (with the "may still go through" text), never a failure. A plain
    /// Accepted send raises none; the plain Unconfirmed text is unchanged.
    #[test]
    fn send_notes_reach_the_caller_as_warnings() {
        let msg = |s: &str| CoreWarning::Message(s.to_owned());
        assert_eq!(send_warnings(&SendNotes::default()), vec![]);
        assert_eq!(
            send_warnings(&SendNotes {
                unconfirmed: true,
                ..SendNotes::default()
            }),
            vec![msg(
                "Sent — waiting for the network to confirm it. The coins stay reserved \
                 until it confirms (up to 48 h)"
            )]
        );
        assert_eq!(
            send_warnings(&SendNotes {
                one_peer: true,
                ..SendNotes::default()
            }),
            vec![msg(
                "Sent to one peer only — the second peer did not take it"
            )]
        );
        assert_eq!(
            send_warnings(&SendNotes {
                unconfirmed: true,
                one_peer: true,
                reject_reason: Some("tx: bad-txns".into()),
            }),
            vec![
                msg(
                    "Sent — waiting for the network to confirm it. A peer rejected it \
                     (tx: bad-txns). This payment may still go through; check Activity \
                     before sending again. The coins stay reserved until it confirms (up \
                     to 48 h)"
                ),
                msg("Sent to one peer only — the second peer did not take it"),
            ]
        );
        // The reason is the peer's text: control characters dropped, and
        // capped, so a hostile peer cannot fill the warning.
        let long = format!("tx: a\nb{}", "x".repeat(500));
        let w = send_warnings(&SendNotes {
            unconfirmed: true,
            reject_reason: Some(long),
            ..SendNotes::default()
        });
        let [CoreWarning::Message(m)] = w.as_slice() else {
            panic!("one warning: {w:?}");
        };
        assert!(m.contains("(tx: abxxx"), "control chars dropped: {m}");
        let fixed = format!(
            "{UNCONFIRMED_WARNING}. A peer rejected it (). {MAY_STILL_GO_THROUGH}. {COINS_RESERVED}"
        );
        assert!(
            m.len() <= fixed.len() + rl_spv::broadcast::REASON_MAX,
            "capped: {} bytes",
            m.len()
        );
    }

    /// P6-X06 (finding 115): a peer's reject text keeps printable ASCII
    /// only — a bidi override (U+202E), an isolate (U+2066), zero-width
    /// characters (U+200B, U+FEFF) and controls are dropped — in the
    /// warning and in the rejection the failure line and a consolidation
    /// show. The cap holds. P6-X83: the fee flag is carried as rl-spv set
    /// it, whatever the text says.
    #[test]
    fn a_peers_reject_text_keeps_printable_ascii_only() {
        let hostile = "tx: min\u{200B} relay \u{202E}fee not met\u{2066}\t!\u{FEFF}";
        let clean = "tx: min relay fee not met!";
        assert_eq!(shown_reason(hostile), clean);
        let w = send_warnings(&SendNotes {
            unconfirmed: true,
            reject_reason: Some(hostile.into()),
            ..SendNotes::default()
        });
        let [CoreWarning::Message(m)] = w.as_slice() else {
            panic!("one warning: {w:?}");
        };
        assert!(m.contains(&format!("({clean})")), "warning: {m:?}");
        let rejected = |reason: String, fee: bool| {
            core_error(rl_spv::broadcast::BroadcastError::Rejected {
                endpoint: "127.0.0.1:1".into(),
                reason,
                fee,
            })
        };
        let e = rejected(hostile.into(), true);
        let CoreError::BroadcastRejected { reason: r, fee } = &e else {
            panic!("a reject stays BroadcastRejected: {e:?}");
        };
        assert_eq!(r, clean, "the rejection carries the cleaned text");
        assert!(*fee, "the fee flag is carried");
        let e = rejected(format!("tx: {}", "x".repeat(500)), false);
        assert!(
            matches!(&e, CoreError::BroadcastRejected { reason: r, fee: false } if r.len() == rl_spv::broadcast::REASON_MAX),
            "capped: {e:?}"
        );
        // P6-X83: a fee-looking text with no fee code stays a plain refusal.
        assert_eq!(
            rejected("tx: mempool full".into(), false),
            CoreError::BroadcastRejected {
                reason: "tx: mempool full".into(),
                fee: false
            }
        );
    }

    /// P6-X83 (X56 review C3): wrapping a broadcaster that already records
    /// would lose every caveat (the inner layer takes the notes and stays
    /// silent), so a debug build refuses it where it is built.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "already records own sends")]
    fn a_second_recording_layer_is_refused_in_debug_builds() {
        let once = crate::spv::RecordingBroadcaster::new(Arc::new(FakeBroadcaster));
        let _twice = crate::spv::RecordingBroadcaster::new(Arc::new(once));
    }

    /// P6-X79 item 2: a peer's double-spend reject (0x12
    /// `txn-mempool-conflict`) raises the conflict text, as drafted, in
    /// place of "may still go through"; the recorder reads the same notes
    /// as "conflict reported". Core's other 0x12 reasons (the peer holds
    /// this very tx) and any other reject keep the generic text.
    #[test]
    fn a_double_spend_reject_raises_the_conflict_warning() {
        let conflict = SendNotes {
            unconfirmed: true,
            reject_reason: Some("tx: txn-mempool-conflict".into()),
            ..SendNotes::default()
        };
        assert_eq!(
            send_warnings(&conflict),
            vec![CoreWarning::Message(
                "Another transaction is spending the same coins, so this payment will \
                 probably not go through. Check Activity before sending again. The coins \
                 stay reserved until one of them confirms (up to 48 h)"
                    .to_owned()
            )]
        );
        assert!(conflict_reported(&conflict));
        for other in [
            "tx: txn-already-in-mempool",
            "tx: txn-already-known",
            "tx: bad-txns",
        ] {
            let notes = SendNotes {
                unconfirmed: true,
                reject_reason: Some(other.into()),
                ..SendNotes::default()
            };
            assert!(!conflict_reported(&notes), "{other}");
            let w = send_warnings(&notes);
            let [CoreWarning::Message(m)] = w.as_slice() else {
                panic!("one warning: {w:?}");
            };
            assert!(m.contains(MAY_STILL_GO_THROUGH), "{other}: {m}");
        }
        // An accepted send carries no reason; a reason alone (not
        // Unconfirmed) is no report.
        assert!(!conflict_reported(&SendNotes::default()));
        assert!(!conflict_reported(&SendNotes {
            reject_reason: Some("tx: txn-mempool-conflict".into()),
            ..SendNotes::default()
        }));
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
