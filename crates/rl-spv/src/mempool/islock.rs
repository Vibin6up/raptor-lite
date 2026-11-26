//! `isdlock` (deterministic InstantSend lock) verification core
//! (P3-A5-1, spec 09-llmq-finality §3.9).
//!
//! Core (`quorums_instantsend.cpp` @ Raptoreum develop@458a069) accepts an
//! isdlock when, in order:
//! 1. structural preverify — `txid` non-null, `inputs` non-empty, no duplicate
//!    input (`PreVerifyInstantSendLock`);
//! 2. `cycleHash` is a block of our chain — the caller resolves its height
//!    (unknown → fetch headers first; the mempool watcher, P3-A5-2, owns that
//!    path) and passes it in;
//! 3. the §3.9 sign-height rule — with `h = height(cycleHash)` and `tip` our
//!    chain tip: `signHeight = h + dkgInterval − 1` when `h + dkgInterval <
//!    tip`, else `signHeight = tip`;
//! 4. the BLS quorum signature verifies in Core's two-pass search: the newest
//!    `signingActiveQuorumCount` type quorums mined at or below `signHeight`
//!    (pass 1, "quorum from the last DKG"), then the same pool at
//!    `signHeight − dkgInterval` (pass 2, "quorum from the DKG before last").
//!    `requestId = SHA256d(ser_string("islock") ‖ inputs)`, `msgHash = txid`.
//!
//! Each pass scores its pool and takes ONE quorum
//! (`SelectQuorumForSigning`, quorums_signing.cpp:996-1028); the pool at a
//! height is the verified SML state at that height
//! ([`SmlSync::quorums_at`], whose reported mined heights never exceed the
//! asked height — P6-X16).
//!
//! The signers selected at `tip − 8` (`SIGN_HEIGHT_OFFSET`,
//! quorums_signing.cpp:892); the verifier has NO `− 8` pass
//! (quorums_instantsend.cpp:866 passes offset 0, :879 `dkgInterval`). In the
//! 8 blocks after a new commitment is mined, a lock whose signing quorum is
//! selected by neither pass is dropped by a plain Core node that verifies at
//! the same two heights on the same chain — and here. The agreement holds
//! only at the same verification heights: a node at another tip (or on
//! another branch) derives its own sign height and pools, and may decide
//! differently around a commitment boundary (P6-X25, a4G F7).
//! Do not add a third pass: an accepted lock shows the payment as confirmed,
//! so the wallet is never wider than Core (P6-X16).

use rl_p2p::finality::IsdLock;
use rl_p2p::peer::transport::Endpoint;
use rusqlite::Connection;
use std::collections::HashSet;
use thiserror::Error;

use crate::params::InstantSendLlmq;
use crate::sml::{MnListFetcher, SmlError, SmlHeaderSource, SmlSync};

/// Outcome of a full isdlock check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsdLockCheck {
    /// The quorum signature verified against the selected quorum.
    Verified {
        /// `quorumHash` (internal byte order) of the quorum that signed.
        quorum_hash: [u8; 32],
    },
    /// Structure is valid but no quorum in either pass verified the
    /// signature.
    Rejected,
}

/// Structural rejection from [`preverify_isdlock`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IsdLockPreVerifyError {
    /// The locked txid is the null hash.
    #[error("isdlock txid is null")]
    NullTxid,
    /// The lock carries no inputs.
    #[error("isdlock carries no inputs")]
    NoInputs,
    /// The lock spends the same outpoint twice.
    #[error("isdlock carries a duplicate input")]
    DuplicateInput,
}

/// Structural half of Core `PreVerifyInstantSendLock`: `txid` non-null,
/// `inputs` non-empty, no duplicate inputs.
pub fn preverify_isdlock(isd: &IsdLock) -> Result<(), IsdLockPreVerifyError> {
    if isd.txid.as_bytes().iter().all(|&b| b == 0) {
        return Err(IsdLockPreVerifyError::NullTxid);
    }
    if isd.inputs.is_empty() {
        return Err(IsdLockPreVerifyError::NoInputs);
    }
    let mut seen: HashSet<([u8; 32], u32)> = HashSet::with_capacity(isd.inputs.len());
    for op in &isd.inputs {
        if !seen.insert((*op.txid.as_bytes(), op.vout)) {
            return Err(IsdLockPreVerifyError::DuplicateInput);
        }
    }
    Ok(())
}

/// Errors from a full isdlock check ([`preverify_isdlock`]).
#[derive(Debug, Error)]
pub enum IsdLockError {
    /// The lock failed the structural preverify.
    #[error("isdlock preverify: {0}")]
    PreVerify(#[from] IsdLockPreVerifyError),
    /// Fetching/verifying the SML quorum history at `height` failed.
    #[error("SML quorum history at height {height}: {source}")]
    QuorumHistory {
        /// Height the SML state was requested at.
        height: u64,
        /// The underlying SML error.
        #[source]
        source: SmlError,
    },
}

/// §3.9 isdlock checker bound to one network's InstantSend llmq and one SML
/// store / header chain / peer set — mirrors the [`crate::chainlock`] guard
/// shape; P3-A5-2's mempool watcher owns one per peer connection and calls
/// [`IsdLockChecker::check`] per lock.
pub struct IsdLockChecker<'a, F: MnListFetcher, H: SmlHeaderSource> {
    /// The network's InstantSend LLMQ params (type, signing pool, dkgInterval).
    pub is_llmq: InstantSendLlmq,
    /// The SML sync engine serving the quorum history.
    pub sml: &'a SmlSync<F>,
    /// The store connection the SML history reads through.
    pub db: &'a Connection,
    /// Header source for the quorum state heights.
    pub headers: &'a H,
    /// The SML fetch peer list.
    pub peers: &'a [Endpoint],
}

impl<'a, F: MnListFetcher, H: SmlHeaderSource> IsdLockChecker<'a, F, H> {
    /// Full §3.9 isdlock check (the verification half of Core
    /// `ProcessNewISDLock`).
    ///
    /// `cycle_height` is the height of `isd.cycle_hash` in our chain — the
    /// caller resolves it (header lookup; unknown → fetch headers, P3-A5-2)
    /// and `tip` is our current chain tip. The caller must also enforce
    /// Core's `ProcessMessageInstantSendLock` gate on the same lookup: a
    /// cycle block whose `height % dkgInterval != 0` is an invalid lock
    /// (peer misbehaviour, not a `Rejected` here — the peer-scoring surface
    /// is P3-A5-2's). Returns [`IsdLockCheck::Rejected`] when no quorum in
    /// either pass verifies the signature; errors only on preverify failures
    /// and SML history failures.
    pub async fn check(
        &self,
        isd: &IsdLock,
        cycle_height: u64,
        tip: u64,
    ) -> Result<IsdLockCheck, IsdLockError> {
        let is_llmq = self.is_llmq;
        preverify_isdlock(isd)?;
        let sign_height = rl_bls::isdlock_sign_height(cycle_height, is_llmq.dkg_interval, tip);
        let inputs: Vec<rl_bls::IsdLockInput> = isd
            .inputs
            .iter()
            .map(|op| rl_bls::IsdLockInput {
                txid: *op.txid.as_bytes(),
                index: op.vout,
            })
            .collect();
        let txid = isd.txid.as_bytes();

        // Pass 1: quorum from the last DKG (offset 0 — Core's first
        // SelectQuorumForSigning call in ProcessNewISDLock).
        let quorums = self
            .sml
            .quorums_at(
                self.db,
                self.headers,
                is_llmq.llmq_type,
                u64::from(sign_height),
                self.peers,
            )
            .await
            .map_err(|source| IsdLockError::QuorumHistory {
                height: u64::from(sign_height),
                source,
            })?;
        let pass1 = rl_bls::IsdLockSignContext {
            llmq_type: is_llmq.llmq_type,
            pool_size: is_llmq.signing_pool,
            sign_height,
            sign_offset: 0,
        };
        if let Some(quorum_hash) =
            rl_bls::verify_isdlock_quorum(&pass1, &inputs, txid, &isd.signature, &quorums)
        {
            return Ok(IsdLockCheck::Verified { quorum_hash });
        }

        // Pass 2: quorum from the DKG before last (offset dkgInterval — Core's
        // second SelectQuorumForSigning call). Skipped below the offset (Core:
        // startBlockHeight < 0 → no quorum).
        if sign_height >= is_llmq.dkg_interval {
            let prev_height = sign_height - is_llmq.dkg_interval;
            let prev = self
                .sml
                .quorums_at(
                    self.db,
                    self.headers,
                    is_llmq.llmq_type,
                    u64::from(prev_height),
                    self.peers,
                )
                .await
                .map_err(|source| IsdLockError::QuorumHistory {
                    height: u64::from(prev_height),
                    source,
                })?;
            if let Some(quorum_hash) = rl_bls::verify_isdlock_quorum(
                &rl_bls::IsdLockSignContext {
                    llmq_type: is_llmq.llmq_type,
                    pool_size: is_llmq.signing_pool,
                    sign_height,
                    sign_offset: is_llmq.dkg_interval,
                },
                &inputs,
                txid,
                &isd.signature,
                &prev,
            ) {
                return Ok(IsdLockCheck::Verified { quorum_hash });
            }
        }

        Ok(IsdLockCheck::Rejected)
    }
}
