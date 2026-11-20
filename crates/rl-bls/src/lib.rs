#![forbid(unsafe_code)]
//! rl-bls — legacy Dash BLS verification + §3.9 LLMQ quorum selection (P0-04 spike).
//!
//! Spike goal: prove that the legacy BLS primitives work on REAL mainnet data.
//! `verify_legacy` verifies a 48-byte legacy BLS public key / 96-byte signature over an
//! already-hashed 32-byte message via `dash-pkc` (0.2.0-beta, `BlsScChia` — the exact
//! scheme Core's `bls/bls.cpp` implements: `e(sig, G1) == e(H(msg), pk)`, digest used
//! directly, no domain separation).
//!
//! Quorum selection implements `CSigningManager::SelectQuorumForSigning`
//! (Raptor3um/raptoreum develop@458a069, `llmq/quorums_signing.cpp`), used for ChainLock
//! verification with `SIGN_HEIGHT_OFFSET = 8` (`quorums_signing.h:194`) and
//! `signingActiveQuorumCount = 4` for LLMQ_400_60 (`quorums_parameters.h`):
//!
//! 1. `startBlockHeight = signHeight - signOffset`; reject if `< 0` or `> tip`.
//! 2. Candidates = the `signingActiveQuorumCount` most-recently mined commitments of the
//!    llmq type with **mined height** ≤ `startBlockHeight` (the height of the block that
//!    mined the commitment, NOT the DKG-interval base block —
//!    `CQuorumBlockProcessor::GetMinedCommitmentsUntilBlock`, newest-mined first).
//! 3. Score each candidate: `SHA256d(u8 llmqType ‖ quorumHash ‖ selectionHash)`;
//!    the lowest score wins (raw byte compare, i.e. memcmp byte-0-first).
//!
//! ChainLock specifics (`llmq/quorums_chainlocks.cpp`):
//! * `requestId = SerializeHash(("clsig", nHeight))` = `SHA256d(varint(5) ‖ "clsig" ‖ u32le(nHeight))`,
//! * `msgHash` = the clsig's block hash,
//! * `signHash = CLLMQUtils::BuildSignHash` = `SHA256d(u8 llmqType ‖ quorumHash ‖ id ‖ msgHash)`.
//!
//! ADR-0003 records the backend decision (dash-pkc pinned vs FFI to Core's dashbls).

pub mod hash;

use dash_pkc::bls::{BlsPublicKey, BlsScChia, BlsSignature};

/// LLMQ_400_60 (= 2) — the ChainLock quorum type (`Consensus::llmqTypeChainLocks`).
pub const CHAINLOCK_LLMQ_TYPE: u8 = 2;
/// `CSigningManager::SIGN_HEIGHT_OFFSET` (quorums_signing.h:194).
pub const SIGN_HEIGHT_OFFSET: u32 = 8;
/// `signingActiveQuorumCount` for LLMQ_400_60 (quorums_parameters.h).
pub const CHAINLOCK_SIGNING_POOL: usize = 4;
/// CLSIG_REQUESTID_PREFIX (quorums_chainlocks.cpp:25).
pub const CLSIG_REQUESTID_PREFIX: &[u8] = b"clsig";

/// Verify a legacy (Dash) BLS signature: 48-byte G1 public key, 96-byte G2 signature,
/// over an already-hashed 32-byte message.
///
/// Mirrors Core `bls::Signature::Verify(pub, hash)` exactly; returns `false` (never
/// panics) when any input is not a valid point or the pairing check fails.
pub fn verify_legacy(pk48: &[u8; 48], msg32: &[u8; 32], sig96: &[u8; 96]) -> bool {
    match (
        BlsPublicKey::<BlsScChia>::from_bytes(pk48),
        BlsSignature::<BlsScChia>::from_bytes(sig96),
    ) {
        (Ok(pk), Ok(sig)) => pk.verify_digest(msg32, &sig).is_ok(),
        _ => false,
    }
}

/// A mined LLMQ commitment as needed for §3.9 signing: the aggregated quorum public
/// key, the DKG-interval base block, and the block that mined the commitment.
/// `activation_height` is the height of the block whose hash is `quorum_hash` — the
/// first block of the DKG interval. `mined_height` is the height of the block that
/// actually mined the commitment — the height Core's `GetMinedCommitmentsUntilBlock`
/// compares against (`nMinedHeight`, quorums_blockprocessor.cpp:462-468) and the
/// criterion the §3.9 pool filter uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quorum {
    /// Consensus llmq type (2 = llmq400_60, `consensus.llmqTypeChainLocks` on mainnet).
    pub llmq_type: u8,
    /// Quorum hash: the hash of the DKG-interval base block (internal byte order),
    /// exactly as stored in `CFinalCommitment::quorumHash`.
    pub quorum_hash: [u8; 32],
    /// Height of the DKG-interval base block (`activation_height` in Core).
    pub activation_height: u32,
    /// Height of the block that mined this commitment (`nMinedHeight` in Core). The
    /// §3.9 pool keeps commitments with `mined_height <= sign_height -
    /// SIGN_HEIGHT_OFFSET`, newest-mined first — NOT `activation_height`: on
    /// Raptoreum mainnet the commitment appears on-chain in a later block than its
    /// DKG-interval base, so the two criteria select different pools.
    pub mined_height: u32,
    /// Aggregated quorum BLS public key (48-byte compressed G1 point).
    pub public_key: [u8; 48],
}

/// `requestId` for a ChainLock at `height`:
/// `SHA256d(varint(5) ‖ "clsig" ‖ u32le(height))` (quorums_chainlocks.cpp:127).
pub fn chainlock_request_id(height: u32) -> [u8; 32] {
    let mut pre = Vec::with_capacity(1 + CLSIG_REQUESTID_PREFIX.len() + 4);
    pre.push(CLSIG_REQUESTID_PREFIX.len() as u8); // varint: len < 0xfd
    pre.extend_from_slice(CLSIG_REQUESTID_PREFIX);
    pre.extend_from_slice(&height.to_le_bytes());
    hash::sha256d(&pre)
}

/// `CLLMQUtils::BuildSignHash` (quorums_utils.cpp:84):
/// `SHA256d(u8 llmqType ‖ quorumHash ‖ id ‖ msgHash)`.
pub fn build_sign_hash(
    llmq_type: u8,
    quorum_hash: &[u8; 32],
    id: &[u8; 32],
    msg_hash: &[u8; 32],
) -> [u8; 32] {
    let mut pre = Vec::with_capacity(1 + 32 + 32 + 32);
    pre.push(llmq_type);
    pre.extend_from_slice(quorum_hash);
    pre.extend_from_slice(id);
    pre.extend_from_slice(msg_hash);
    hash::sha256d(&pre)
}

/// `CSigningManager::SelectQuorumForSigning` (quorums_signing.cpp:995) with the
/// ChainLock offset baked in via [`SIGN_HEIGHT_OFFSET`].
///
/// `candidates` is the set of mined commitments of `llmq_type` known at
/// `sign_height - SIGN_HEIGHT_OFFSET` (any order; duplicates ignored by score only).
/// Returns the candidate whose score
/// `SHA256d(u8 llmqType ‖ quorumHash ‖ selectionHash)` is lowest (raw byte compare;
/// ties keep candidate-list order, matching `std::sort` of `(score, index)` pairs),
/// among the `pool_size` newest-mined candidates with
/// `mined_height <= sign_height - SIGN_HEIGHT_OFFSET`.
///
/// Returns `None` when `sign_height < SIGN_HEIGHT_OFFSET` (Core's
/// `startBlockHeight < 0` rejection) or when no candidate applies.
pub fn select_signing_quorum<'a>(
    llmq_type: u8,
    sign_height: u32,
    selection_hash: &[u8; 32],
    candidates: &'a [Quorum],
    pool_size: usize,
) -> Option<&'a Quorum> {
    if pool_size == 0 || sign_height < SIGN_HEIGHT_OFFSET {
        return None;
    }
    let start = sign_height - SIGN_HEIGHT_OFFSET;

    // GetMinedCommitmentsUntilBlock: commitments of the type MINED at or before
    // `start`, newest-mined first (Core scans its `q_mcih` evoDb index by inverted
    // mined height and stops at the first commitment mined after `start`).
    select_signing_quorum_start(llmq_type, start, selection_hash, candidates, pool_size)
}

/// Core of [`select_signing_quorum`] at an explicit `start_height`: among
/// `candidates` of `llmq_type` with `mined_height <= start_height`, keep the
/// `pool_size` newest-mined (Core's `ScanQuorums(llmqType, pindexStart,
/// poolSize)`) and return the one whose score
/// `SHA256d(u8 llmqType ‖ quorumHash ‖ selection_hash)` is lowest (raw byte
/// compare; ties keep candidate-list order).
///
/// Callers own the `signHeight − signOffset` arithmetic and its range guards
/// (ChainLock: offset 8 via [`select_signing_quorum`]; isdlock: offsets 0 and
/// `dkgInterval` via [`verify_isdlock`]).
pub fn select_signing_quorum_start<'a>(
    llmq_type: u8,
    start_height: u32,
    selection_hash: &[u8; 32],
    candidates: &'a [Quorum],
    pool_size: usize,
) -> Option<&'a Quorum> {
    if pool_size == 0 {
        return None;
    }

    // GetMinedCommitmentsUntilBlock: commitments of the type MINED at or before
    // `start_height`, newest-mined first (Core scans its `q_mcih` evoDb index by
    // inverted mined height and stops at the first commitment mined after
    // `start_height`).
    let mut fresh: Vec<&Quorum> = candidates
        .iter()
        .filter(|q| q.llmq_type == llmq_type && q.mined_height <= start_height)
        .collect();
    // Newest-mined first; stable sort keeps input order for commitments mined at
    // the same height (inexpressible in Core for one llmq type: the `q_mcih` key
    // (DB_MINED_COMMITMENT_BY_INVERSED_HEIGHT, llmqType, inverted mined height)
    // holds one entry per mined height).
    fresh.sort_by_key(|q| std::cmp::Reverse(q.mined_height));
    let pool: Vec<&Quorum> = fresh.iter().take(pool_size).copied().collect();
    if pool.is_empty() {
        return None;
    }

    // Score = SHA256d(u8 llmqType ‖ quorumHash ‖ selectionHash); lowest raw-bytes wins.
    let mut scored: Vec<([u8; 32], &Quorum)> = pool
        .into_iter()
        .map(|q| {
            let mut pre = Vec::with_capacity(1 + 32 + 32);
            pre.push(llmq_type);
            pre.extend_from_slice(&q.quorum_hash);
            pre.extend_from_slice(selection_hash);
            (hash::sha256d(&pre), q)
        })
        .collect();
    // Stable sort: on (astronomically impossible) score ties the earlier candidate
    // wins, exactly like std::sort over (uint256, size_t) pairs.
    scored.sort_by_key(|(a, _)| *a);
    Some(scored[0].1)
}

/// `ISLOCK_REQUESTID_PREFIX` (quorums_instantsend.cpp @ 458a069).
pub const ISLOCK_REQUESTID_PREFIX: &[u8] = b"islock";

/// One spent output of an `IsdLock`-protected transaction, in the wire/
/// internal byte order the lock carries (txid bytes as decoded; never
/// display-reversed here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IsdLockInput {
    /// Spent txid (internal byte order).
    pub txid: [u8; 32],
    /// Spent output index (`COutPoint::nIndex`, u32 little-endian on the wire).
    pub index: u32,
}

/// `CInstantSendLock::GetRequestId` (quorums_instantsend.cpp @ 458a069):
/// `SHA256d(SerializeString("islock") ‖ Serialize(inputs))` —
/// `varint(len) ‖ "islock" ‖ varint(nInputs) ‖ Σ (txid 32 ‖ nIndex u32le)`.
pub fn islock_request_id(inputs: &[IsdLockInput]) -> [u8; 32] {
    let mut pre = Vec::with_capacity(1 + ISLOCK_REQUESTID_PREFIX.len() + 1 + inputs.len() * 36);
    pre.push(ISLOCK_REQUESTID_PREFIX.len() as u8); // varint: len < 0xfd
    pre.extend_from_slice(ISLOCK_REQUESTID_PREFIX);
    push_compact_size(&mut pre, inputs.len() as u64);
    for input in inputs {
        pre.extend_from_slice(&input.txid);
        pre.extend_from_slice(&input.index.to_le_bytes());
    }
    hash::sha256d(&pre)
}

/// Append a Bitcoin-style compact size to `out` (vector length prefix).
/// Total over `u64`: values above `u32::MAX` use the `0xff` form (8-byte
/// little-endian body), byte-for-byte what Core's `WriteCompactSize` (and
/// rl-primitives' `write_csize`) writes (P6-SMALL2: the missing branch
/// truncated such values to their low 32 bits).
fn push_compact_size(out: &mut Vec<u8>, value: u64) {
    if value < 0xfd {
        out.push(value as u8);
    } else if value <= u16::MAX as u64 {
        out.push(0xfd);
        out.extend_from_slice(&(value as u16).to_le_bytes());
    } else if value <= u32::MAX as u64 {
        out.push(0xfe);
        out.extend_from_slice(&(value as u32).to_le_bytes());
    } else {
        out.push(0xff);
        out.extend_from_slice(&value.to_le_bytes());
    }
}

/// The §3.9 isdlock sign-height rule (Core `PreVerifyInstantSendLock`,
/// quorums_instantsend.cpp @ 458a069): with `cycle_height` the height of the
/// `cycleHash` block, `dkg_interval` the llmq's `dkgInterval` and `tip` the
/// chain tip — `signHeight = h + dkg − 1` when `h + dkg < tip`, else `tip`
/// (Core stores `-1`, meaning tip).
pub fn isdlock_sign_height(cycle_height: u64, dkg_interval: u32, tip: u64) -> u32 {
    let dkg = u64::from(dkg_interval);
    let sign_height = if cycle_height + dkg < tip {
        cycle_height + dkg - 1
    } else {
        tip
    };
    u32::try_from(sign_height).unwrap_or(u32::MAX)
}

/// isdlock signing context — the four §3.9 inputs (spec 09 §3.9; card
/// P3-A5-1) bundled so [`verify_isdlock`] / [`verify_isdlock_quorum`] stay
/// inside clippy's argument budget: the InstantSend llmq's type and signing
/// pool, the sign height from [`isdlock_sign_height`], and the pass's
/// `signOffset` (Core passes `0` first, then `dkgInterval`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IsdLockSignContext {
    /// `LLMQType` of the InstantSend quorum (mainnet 1, regtest 100).
    pub llmq_type: u8,
    /// The llmq's `signingActiveQuorumCount`: the newest `pool_size`
    /// commitments mined at or below the search height form the pool.
    pub pool_size: usize,
    /// Sign height from the §3.9 rule ([`isdlock_sign_height`]).
    pub sign_height: u32,
    /// The pass's `signOffset`: pass 1 is `0`, pass 2 is `dkgInterval`.
    pub sign_offset: u32,
}

/// isdlock signature check (Core two-pass quorum search,
/// quorums_instantsend.cpp @ 458a069): select the signing quorum from
/// `quorums` at `sign_height − sign_offset` (pass 1: `0` = quorum from the
/// last DKG, pass 2: `dkgInterval` = quorum from the DKG before last; callers
/// run both and accept on the first hit), then verify the 96-byte signature
/// over `signHash = BuildSignHash(llmq_type, quorumHash, requestId, msgHash)`
/// where `requestId = islock_request_id(inputs)` and `msgHash = msg_txid`
/// (the locked transaction's txid).
pub fn verify_isdlock(
    ctx: &IsdLockSignContext,
    inputs: &[IsdLockInput],
    msg_txid: &[u8; 32],
    sig96: &[u8; 96],
    quorums: &[Quorum],
) -> bool {
    if ctx.pool_size == 0 || ctx.sign_height < ctx.sign_offset {
        return false;
    }
    let request_id = islock_request_id(inputs);
    let Some(quorum) = select_signing_quorum_start(
        ctx.llmq_type,
        ctx.sign_height - ctx.sign_offset,
        &request_id,
        quorums,
        ctx.pool_size,
    ) else {
        return false;
    };
    let sign_hash = build_sign_hash(ctx.llmq_type, &quorum.quorum_hash, &request_id, msg_txid);
    verify_legacy(&quorum.public_key, &sign_hash, sig96)
}

/// [`verify_isdlock`] returning the selected quorum's `quorum_hash` when its
/// signature verifies (and `None` otherwise).
pub fn verify_isdlock_quorum(
    ctx: &IsdLockSignContext,
    inputs: &[IsdLockInput],
    msg_txid: &[u8; 32],
    sig96: &[u8; 96],
    quorums: &[Quorum],
) -> Option<[u8; 32]> {
    if ctx.pool_size == 0 || ctx.sign_height < ctx.sign_offset {
        return None;
    }
    let request_id = islock_request_id(inputs);
    let quorum = select_signing_quorum_start(
        ctx.llmq_type,
        ctx.sign_height - ctx.sign_offset,
        &request_id,
        quorums,
        ctx.pool_size,
    )?;
    let sign_hash = build_sign_hash(ctx.llmq_type, &quorum.quorum_hash, &request_id, msg_txid);
    if verify_legacy(&quorum.public_key, &sign_hash, sig96) {
        Some(quorum.quorum_hash)
    } else {
        None
    }
}

/// `LLMQ_5_60` — the regtest ChainLock llmq type (chainparams.cpp
/// `CRegTestParams` @ 458a069).
pub const REGTEST_CHAINLOCK_LLMQ_TYPE: u8 = 100;

/// `signingActiveQuorumCount` for the regtest ChainLock llmq (pool of 2).
pub const REGTEST_CHAINLOCK_SIGNING_POOL: usize = 2;

/// Generalized ChainLock signature check over an explicit llmq type and
/// signing pool (spec 09 §3.9; card P3-A2-1).
///
/// `quorums` is the full captured set; the newest `pool_size` commitments of
/// `llmq_type` mined at or below `clsig_height − SIGN_HEIGHT_OFFSET` form the
/// signing pool. Returns `true` only when the selected quorum's aggregated
/// key verifies `signHash = BuildSignHash(llmq_type, quorumHash, requestId,
/// blockHash)` against `clsig_sig96`.
pub fn verify_chainlock_with(
    llmq_type: u8,
    pool_size: usize,
    clsig_height: u32,
    clsig_block_hash: &[u8; 32],
    clsig_sig96: &[u8; 96],
    quorums: &[Quorum],
) -> bool {
    let request_id = chainlock_request_id(clsig_height);
    let Some(quorum) =
        select_signing_quorum(llmq_type, clsig_height, &request_id, quorums, pool_size)
    else {
        return false;
    };
    let sign_hash = build_sign_hash(
        llmq_type,
        &quorum.quorum_hash,
        &request_id,
        clsig_block_hash,
    );
    verify_legacy(&quorum.public_key, &sign_hash, clsig_sig96)
}

/// Full §3.9 ChainLock acceptance path: select the signing quorum for a clsig at
/// `clsig_height` from the captured quorum set and verify its aggregated public key
/// against the captured 96-byte signature.
///
/// Mainnet llmq (LLMQ_400_60, pool 4) wrapper over
/// [`verify_chainlock_with`]; keep your P0-04 tests here.
pub fn verify_chainlock(
    clsig_height: u32,
    clsig_block_hash: &[u8; 32],
    clsig_sig96: &[u8; 96],
    quorums: &[Quorum],
) -> bool {
    verify_chainlock_with(
        CHAINLOCK_LLMQ_TYPE,
        CHAINLOCK_SIGNING_POOL,
        clsig_height,
        clsig_block_hash,
        clsig_sig96,
        quorums,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use dash_pkc::bls::BlsSecretKey;

    /// A fixed test scalar (test-only; not a real MN key, never a secret in logs).
    const TEST_SK: [u8; 32] = [
        0x2b, 0x6c, 0x8a, 0x41, 0x7f, 0x3e, 0xd9, 0x52, 0x0c, 0xa7, 0x91, 0x4b, 0xe6, 0xf0, 0x38,
        0x1d, 0x5a, 0xc2, 0x74, 0x0e, 0x9b, 0x66, 0x35, 0xd8, 0xfa, 0x12, 0x47, 0xb9, 0x03, 0x5c,
        0xe8, 0x71,
    ];

    /// Test-only: unwrap an `Option` without `.unwrap()` (workspace lints deny it).
    fn must<T>(v: Option<T>, what: &str) -> T {
        match v {
            Some(x) => x,
            None => panic!("{what}: None"),
        }
    }

    /// Test-only: unwrap a `Result` without `.unwrap()` (workspace lints deny it).
    fn ok<T, E: std::fmt::Debug>(r: Result<T, E>, what: &str) -> T {
        match r {
            Ok(x) => x,
            Err(e) => panic!("{what}: {e:?}"),
        }
    }

    fn test_keypair() -> (BlsSecretKey<BlsScChia>, [u8; 48]) {
        let sk = ok(
            BlsSecretKey::<BlsScChia>::from_bytes(&TEST_SK),
            "TEST_SK is valid",
        );
        let pk = sk.public_key().to_bytes();
        (sk, pk)
    }

    /// A type-100 (regtest ChainLock llmq) quorum mined at `mined_height`.
    fn regtest_quorum(mined_height: u32, seed: u8, pk: [u8; 48]) -> Quorum {
        Quorum {
            llmq_type: REGTEST_CHAINLOCK_LLMQ_TYPE,
            quorum_hash: core::array::from_fn(|i| (i as u8).wrapping_mul(seed.wrapping_add(1))),
            activation_height: mined_height.saturating_sub(1),
            mined_height,
            public_key: pk,
        }
    }

    #[test]
    fn regtest_pool_selects_type_100_and_pool_two() {
        let (_, pk) = test_keypair();
        let qs = vec![
            Quorum {
                llmq_type: CHAINLOCK_LLMQ_TYPE,
                quorum_hash: [1u8; 32],
                activation_height: 9,
                mined_height: 10,
                public_key: pk,
            },
            regtest_quorum(5, 2, pk),
            regtest_quorum(4, 3, [0u8; 48]),
            regtest_quorum(3, 4, [0u8; 48]),
        ];
        let req = chainlock_request_id(20);
        // regtest: type 100, pool 2 — the newest two type-100 entries mined
        // at or below 20 - 8 = 12 (all three qualify; the pool takes two).
        let sel = select_signing_quorum(
            REGTEST_CHAINLOCK_LLMQ_TYPE,
            20,
            &req,
            &qs,
            REGTEST_CHAINLOCK_SIGNING_POOL,
        );
        let sel = must(sel, "two type-100 quorums are inside the pool window");
        assert_eq!(sel.llmq_type, REGTEST_CHAINLOCK_LLMQ_TYPE);
        // The mainnet wrapper still looks for type 2: the single type-2
        // quorum is mined at 10 <= 12, so it forms a (partial) pool and is
        // selected — Core takes up to signingActiveQuorumCount from what
        // exists; a non-empty but undersized pool is the guard's PoolSize
        // rejection, not the selector's (see `reject_wrong_pool_size` in
        // `rl-spv::tests::chainlock`).
        let sel2 =
            select_signing_quorum(CHAINLOCK_LLMQ_TYPE, 20, &req, &qs, CHAINLOCK_SIGNING_POOL);
        let sel2 = must(sel2, "the lone type-2 quorum is inside the pool window");
        assert_eq!(sel2.llmq_type, CHAINLOCK_LLMQ_TYPE);
        assert_eq!(sel2.quorum_hash, [1u8; 32]);
    }

    #[test]
    fn verify_chainlock_with_accepts_regtest_signature_and_rejects_garbage() {
        let (sk, pk) = test_keypair();
        let qs = vec![regtest_quorum(1, 9, pk)];
        let height = 20u32;
        let block_hash = [9u8; 32];
        let req = chainlock_request_id(height);
        let sign_hash = build_sign_hash(
            REGTEST_CHAINLOCK_LLMQ_TYPE,
            &qs[0].quorum_hash,
            &req,
            &block_hash,
        );
        let sig = sk.sign_digest(&sign_hash).to_bytes();
        assert!(
            verify_chainlock_with(
                REGTEST_CHAINLOCK_LLMQ_TYPE,
                REGTEST_CHAINLOCK_SIGNING_POOL,
                height,
                &block_hash,
                &sig,
                &qs
            ),
            "the selected type-100 quorum verifies its own signature"
        );
        let mut bad = sig;
        bad[0] ^= 0x01;
        assert!(!verify_chainlock_with(
            REGTEST_CHAINLOCK_LLMQ_TYPE,
            REGTEST_CHAINLOCK_SIGNING_POOL,
            height,
            &block_hash,
            &bad,
            &qs
        ));
        // The mainnet wrapper must NOT accept a type-100 signature (wrong llmq
        // type → different request/sign hash domain and no type-2 quorum).
        assert!(!verify_chainlock(height, &block_hash, &sig, &qs));
    }

    #[test]
    fn verify_legacy_accepts_valid_signature() {
        let (sk, pk) = test_keypair();
        let msg = hash::sha256d(b"P0-04 spike test message");
        let sig = sk.sign_digest(&msg);
        assert!(verify_legacy(&pk, &msg, &sig.to_bytes()));
    }

    #[test]
    fn verify_legacy_rejects_wrong_message() {
        let (sk, pk) = test_keypair();
        let msg = hash::sha256d(b"message A");
        let wrong_msg = hash::sha256d(b"message B");
        let sig = sk.sign_digest(&msg);
        assert!(!verify_legacy(&pk, &wrong_msg, &sig.to_bytes()));
    }

    #[test]
    fn verify_legacy_rejects_wrong_key() {
        let (sk, pk) = test_keypair();
        let other = ok(
            BlsSecretKey::<BlsScChia>::from_bytes(&{
                let mut b = [0u8; 32];
                b[31] = 2; // scalar 2: valid, distinct from TEST_SK
                b
            }),
            "scalar-2 key is valid",
        );
        let other_pk = other.public_key().to_bytes();
        let msg = hash::sha256d(b"message");
        let sig = sk.sign_digest(&msg);
        assert!(!verify_legacy(&other_pk, &msg, &sig.to_bytes()));
        let sig_other = other.sign_digest(&msg);
        assert!(!verify_legacy(&pk, &msg, &sig_other.to_bytes()));
    }

    #[test]
    fn verify_legacy_rejects_invalid_points() {
        let zero_pk = [0u8; 48];
        let zero_sig = [0u8; 96];
        let msg = [7u8; 32];
        assert!(!verify_legacy(&zero_pk, &msg, &zero_sig));
        let (_sk, pk) = test_keypair();
        assert!(!verify_legacy(&pk, &msg, &zero_sig));
    }

    #[test]
    fn chainlock_request_id_is_deterministic() {
        // Cross-checked against tools/vectors/capture_p2p.py (same construction).
        let id = chainlock_request_id(0);
        let expected = hash::sha256d(&[5, b'c', b'l', b's', b'i', b'g', 0, 0, 0, 0]);
        assert_eq!(id, expected);
    }

    #[test]
    fn build_sign_hash_layout() {
        let h = build_sign_hash(2, &[1; 32], &[2; 32], &[3; 32]);
        let mut pre = Vec::new();
        pre.push(2u8);
        pre.extend_from_slice(&[1u8; 32]);
        pre.extend_from_slice(&[2u8; 32]);
        pre.extend_from_slice(&[3u8; 32]);
        assert_eq!(h, hash::sha256d(&pre));
    }

    /// Synthetic commitment mined in its own base block (`mined_height == height`);
    /// these synthetic selection tests are indifferent to the two heights being equal.
    fn quorum(height: u32, tag: u8) -> Quorum {
        let mut h = [0u8; 32];
        h[..4].copy_from_slice(&height.to_le_bytes());
        h[4] = tag;
        Quorum {
            llmq_type: CHAINLOCK_LLMQ_TYPE,
            quorum_hash: h,
            activation_height: height,
            mined_height: height,
            public_key: [tag.wrapping_mul(7).wrapping_add(1); 48],
        }
    }

    #[test]
    fn selection_excludes_future_quorums_via_offset() {
        // sign_height 100 -> start 92; a quorum mined at 93 is too new and must not be
        // in the pool even though it is the newest overall.
        let qs = [quorum(50, 1), quorum(80, 2), quorum(92, 3), quorum(93, 4)];
        let sel = must(
            select_signing_quorum(CHAINLOCK_LLMQ_TYPE, 100, &[0xaa; 32], &qs, 4),
            "selection at height 100",
        );
        // Winner = lowest score over the valid pool {50, 80, 92} (93 excluded).
        let pool = [50u32, 80, 92];
        let mut best: Option<(u32, [u8; 32])> = None;
        for h in pool {
            let q = must(
                qs.iter().find(|q| q.activation_height == h),
                "quorum lookup",
            );
            let mut pre = vec![CHAINLOCK_LLMQ_TYPE];
            pre.extend_from_slice(&q.quorum_hash);
            pre.extend_from_slice(&[0xaa; 32]);
            let s = hash::sha256d(&pre);
            if best.as_ref().map(|(_, b)| s < *b).unwrap_or(true) {
                best = Some((h, s));
            }
        }
        assert_eq!(sel.activation_height, must(best, "pool score").0);
        assert_ne!(sel.activation_height, 93);
    }

    #[test]
    fn selection_picks_lowest_score_of_latest_pool() {
        let qs = [
            quorum(90, 1),
            quorum(91, 2),
            quorum(92, 3),
            quorum(93, 4),
            quorum(94, 5),
        ];
        let id = [0x11; 32];
        // sign_height 102 -> start 94; pool = 4 most recent (94..91); 90 excluded.
        let sel = must(
            select_signing_quorum(CHAINLOCK_LLMQ_TYPE, 102, &id, &qs, 4),
            "selection at height 102",
        );
        // Brute-force cross-check: winner must be the min-scored member of the pool.
        let scores: Vec<(u32, [u8; 32])> = [94, 93, 92, 91]
            .into_iter()
            .map(|h| {
                let q = must(
                    qs.iter().find(|q| q.activation_height == h),
                    "quorum lookup",
                );
                let mut pre = vec![CHAINLOCK_LLMQ_TYPE];
                pre.extend_from_slice(&q.quorum_hash);
                pre.extend_from_slice(&id);
                (h, hash::sha256d(&pre))
            })
            .collect();
        let (winner_h, _) = *must(scores.iter().min_by(|a, b| a.1.cmp(&b.1)), "min score");
        assert_eq!(sel.activation_height, winner_h);
    }

    #[test]
    fn selection_rejects_too_young_sign_height() {
        let qs = [quorum(0, 1)];
        assert!(select_signing_quorum(CHAINLOCK_LLMQ_TYPE, 7, &[0; 32], &qs, 4).is_none());
        assert!(select_signing_quorum(CHAINLOCK_LLMQ_TYPE, 8, &[0; 32], &qs, 4).is_some());
    }

    #[test]
    fn selection_rejects_other_types_and_empty_set() {
        let is_q = Quorum {
            llmq_type: 1,
            quorum_hash: [9u8; 32],
            activation_height: 90,
            mined_height: 90,
            public_key: [9; 48],
        };
        assert!(select_signing_quorum(CHAINLOCK_LLMQ_TYPE, 100, &[0; 32], &[is_q], 4).is_none());
        assert!(select_signing_quorum(CHAINLOCK_LLMQ_TYPE, 100, &[0; 32], &[], 4).is_none());
    }

    // Staged by P0-04-R (review): the selection_hash brute-forced so that in the
    // scenario below the late-mined quorum C scores below both A and B.
    const SELECTION_HASH: [u8; 32] = [
        0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1,
        0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0xe1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x02,
    ];

    /// §3.9 / Core `GetMinedCommitmentsUntilBlock` (quorums_blockprocessor.cpp:440):
    /// the signing pool is the commitments **mined** at or before
    /// `sign_height - SIGN_HEIGHT_OFFSET` (`nMinedHeight <= pindex->nHeight`), NOT the
    /// commitments whose DKG-interval base block is at or before it. On Raptoreum
    /// mainnet commitments are mined long after their base block (at capture time
    /// the live node still lists base 1,068,480 as active llmq_400_60 at tip
    /// 1,459,650), so the two criteria diverge there.
    ///
    /// Scenario (llmq_20_60, dkgInterval 360); quorumHash = SHA256d(b"quorum-hash-X"):
    ///   A: base 0,    mined 350
    ///   B: base 360,  mined 720
    ///   C: base 720,  mined 1100   (late commitment)
    /// sign_height 800 => start 792:
    ///   Core pool (mined <= 792, newest first): [B, A]     -> winner A (score ba540b09..)
    ///   base-height pool (current impl):        [C, B, A]  -> winner C (score 4c43efbd..)
    ///
    /// If the fix adds a mined-height field to `Quorum`, keep this scenario (mined
    /// heights 350/720/1100) and the expected winner A.
    #[test]
    fn selection_pool_uses_mined_height_not_base_height() {
        let h_a = hash::sha256d(b"quorum-hash-A");
        let h_b = hash::sha256d(b"quorum-hash-B");
        let h_c = hash::sha256d(b"quorum-hash-C");
        let mk = |activation: u32, mined: u32, h: [u8; 32]| Quorum {
            llmq_type: CHAINLOCK_LLMQ_TYPE,
            quorum_hash: h,
            activation_height: activation,
            mined_height: mined,
            public_key: [0; 48],
        };
        let qs = [mk(0, 350, h_a), mk(360, 720, h_b), mk(720, 1100, h_c)];
        let sel = must(
            select_signing_quorum(CHAINLOCK_LLMQ_TYPE, 800, &SELECTION_HASH, &qs, 4),
            "selection at height 800",
        );
        // Core excludes C (mined 1100 > 792) and picks A, the lower score of {A, B}.
        assert_eq!(
            sel.quorum_hash, h_a,
            "Core winner is A; base-height filter wrongly admits late-mined C \
             (score 4c43efbd.. < ba540b09..)"
        );
    }

    /// End-to-end synthetic ChainLock: the selected quorum's key signs the BuildSignHash
    /// digest and `verify_chainlock` accepts it; a different block hash must fail.
    #[test]
    fn verify_chainlock_end_to_end_synthetic() {
        let (sk, pk) = test_keypair();
        let mut qs = [
            quorum(90, 1),
            quorum(91, 2),
            quorum(92, 3),
            quorum(93, 4),
            quorum(94, 5),
        ];
        // Give the pool a real key; selection decides which one actually verifies.
        let height = 102u32;
        let id = chainlock_request_id(height);
        let sel = must(
            select_signing_quorum(CHAINLOCK_LLMQ_TYPE, height, &id, &qs, 4),
            "synthetic selection",
        );
        let idx = must(
            qs.iter()
                .position(|q| q.activation_height == sel.activation_height),
            "selected quorum index",
        );
        qs[idx].public_key = pk;
        let block_hash = [0x42; 32];
        let sign_hash =
            build_sign_hash(CHAINLOCK_LLMQ_TYPE, &qs[idx].quorum_hash, &id, &block_hash);
        let sig = sk.sign_digest(&sign_hash);

        assert!(verify_chainlock(height, &block_hash, &sig.to_bytes(), &qs));
        // Tamper the block hash -> the selected quorum's key does not verify it.
        let bad_block = [0x43; 32];
        assert!(!verify_chainlock(height, &bad_block, &sig.to_bytes(), &qs));
    }
}

/// P0-04 acceptance on REAL mainnet data: the captured ChainLock in
/// `tools/vectors/clsig/` must verify against the quorum selected by the §3.9 rule.
#[cfg(test)]
mod vectors {
    use super::*;

    const CLSIG: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tools/vectors/clsig/clsig.bin"
    );
    const QUORUMS: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tools/vectors/clsig/quorums.bin"
    );

    /// Read a captured vector file; panics with a message on failure (test-only —
    /// the workspace lints deny unwrap/expect outright).
    fn read_vector(path: &str) -> Vec<u8> {
        match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => panic!("{path} unreadable ({e}); run the P0-04 capture first"),
        }
    }

    /// `u32` little-endian from an exactly 4-byte slice (test-only).
    fn u32_le4(b: &[u8]) -> u32 {
        assert_eq!(b.len(), 4);
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }

    /// Mined heights of the four captured ChainLock commitments (P0-04-F, F1): resolved
    /// from the local non-pruned node (tip 1,459,668 on 2026-10-27) via
    /// `quorum info 2 <quorumHash>` -> `minedBlock` -> `getblock(...).height`.
    /// Full derivation (mined-block hashes, confirmations, cross-checks):
    /// `tools/vectors/clsig/README.md`, section "Mined heights".
    const MINED_HEIGHTS: &[(u32, u32)] = &[
        // (activation_height, mined_height)
        (1_064_160, 1_064_182),
        (1_065_600, 1_065_622),
        (1_068_120, 1_068_142),
        (1_068_480, 1_068_501),
    ];

    /// Load the captured CChainLockSig (132B) + packed quorum set. Mined heights are
    /// attached from [`MINED_HEIGHTS`] (provenance above): `quorums.bin`'s frozen
    /// 84-byte-per-entry layout does not carry them.
    fn load() -> (u32, [u8; 32], [u8; 96], Vec<Quorum>) {
        let clsig = read_vector(CLSIG);
        assert_eq!(clsig.len(), 132, "CChainLockSig wire size");
        let height = u32_le4(&clsig[0..4]);
        let mut block_hash = [0u8; 32];
        block_hash.copy_from_slice(&clsig[4..36]);
        let mut sig = [0u8; 96];
        sig.copy_from_slice(&clsig[36..132]);
        let raw = read_vector(QUORUMS);
        let n = u32_le4(&raw[0..4]) as usize;
        let mut quorums = Vec::with_capacity(n);
        let mut off = 4;
        for _ in 0..n {
            let activation_height = u32_le4(&raw[off..off + 4]);
            let mut quorum_hash = [0u8; 32];
            quorum_hash.copy_from_slice(&raw[off + 4..off + 36]);
            let mut public_key = [0u8; 48];
            public_key.copy_from_slice(&raw[off + 36..off + 84]);
            off += 84;
            let mined_height = must(
                MINED_HEIGHTS
                    .iter()
                    .find(|(a, _)| *a == activation_height)
                    .map(|(_, m)| *m),
                "mined height for captured quorum",
            );
            quorums.push(Quorum {
                llmq_type: CHAINLOCK_LLMQ_TYPE,
                quorum_hash,
                activation_height,
                mined_height,
                public_key,
            });
        }
        (height, block_hash, sig, quorums)
    }

    /// Test-only: unwrap an `Option` without `.unwrap()` (workspace lints deny it).
    fn must<T>(v: Option<T>, what: &str) -> T {
        match v {
            Some(x) => x,
            None => panic!("{what}: None"),
        }
    }

    fn selected_quorum(quorums: &[Quorum], height: u32) -> Option<Quorum> {
        let id = chainlock_request_id(height);
        select_signing_quorum(
            CHAINLOCK_LLMQ_TYPE,
            height,
            &id,
            quorums,
            CHAINLOCK_SIGNING_POOL,
        )
        .cloned()
    }

    /// Acceptance 1: the captured mainnet ChainLock verifies end-to-end
    /// (selection + BuildSignHash + dash-pkc BLS verify).
    #[test]
    fn captured_mainnet_clsig_verifies() {
        let (height, block_hash, sig, quorums) = load();
        assert!(!quorums.is_empty(), "empty captured quorum set");
        assert!(
            verify_chainlock(height, &block_hash, &sig, &quorums),
            "captured clsig at height {height} must verify"
        );
    }

    /// Acceptance 2: a 1-bit flip of the signed message (block hash) must fail.
    #[test]
    fn captured_clsig_tampered_msg_rejected() {
        let (height, block_hash, sig, quorums) = load();
        let mut tampered = block_hash;
        tampered[0] ^= 1;
        assert!(!verify_chainlock(height, &tampered, &sig, &quorums));
    }

    /// Acceptance 3: a 1-bit flip of the signature must fail.
    #[test]
    fn captured_clsig_tampered_sig_rejected() {
        let (height, block_hash, sig, quorums) = load();
        let mut tampered = sig;
        tampered[0] ^= 1;
        assert!(!verify_chainlock(height, &block_hash, &tampered, &quorums));
    }

    /// Acceptance 4: a 1-bit flip of the selected quorum's public key must fail.
    #[test]
    fn captured_clsig_tampered_pk_rejected() {
        let (height, block_hash, sig, quorums) = load();
        let sel = must(
            selected_quorum(&quorums, height),
            "selection on the capture",
        );
        let id = chainlock_request_id(height);
        let sign_hash = build_sign_hash(CHAINLOCK_LLMQ_TYPE, &sel.quorum_hash, &id, &block_hash);
        assert!(
            verify_legacy(&sel.public_key, &sign_hash, &sig),
            "baseline must verify"
        );
        let mut bad_pk = sel.public_key;
        bad_pk[0] ^= 1;
        assert!(!verify_legacy(&bad_pk, &sign_hash, &sig));
    }

    /// Acceptance 5: §3.9 selection picks exactly the quorum whose aggregated key
    /// verifies the captured signature (exhaustive scan of the pool candidates).
    #[test]
    fn selection_picks_exactly_the_verifying_quorum() {
        let (height, block_hash, sig, quorums) = load();
        let id = chainlock_request_id(height);
        let start = height - SIGN_HEIGHT_OFFSET;
        let pool: Vec<Quorum> = quorums
            .iter()
            .filter(|q| q.mined_height <= start)
            .cloned()
            .collect();
        assert!(
            pool.len() >= CHAINLOCK_SIGNING_POOL,
            "pool smaller than {CHAINLOCK_SIGNING_POOL}"
        );
        let verifying: Vec<Quorum> = pool
            .iter()
            .filter(|q| {
                let sign_hash =
                    build_sign_hash(CHAINLOCK_LLMQ_TYPE, &q.quorum_hash, &id, &block_hash);
                verify_legacy(&q.public_key, &sign_hash, &sig)
            })
            .cloned()
            .collect();
        assert_eq!(
            verifying.len(),
            1,
            "exactly one quorum may verify the signature"
        );
        let sel = must(
            selected_quorum(&quorums, height),
            "selection on the capture",
        );
        assert_eq!(
            sel.quorum_hash, verifying[0].quorum_hash,
            "selected quorum must be the verifying quorum (height {})",
            sel.activation_height
        );
    }

    /// P6-SMALL2: `push_compact_size` is total over `u64`. At each form
    /// boundary the bytes are exactly what Core's `WriteCompactSize`
    /// writes (rl-primitives' `write_csize` is bound to it) — hard-coded
    /// here so the check needs no cross-crate dependency: `0xfc` and
    /// `0xfd`/`0xffff` in the 1/2-byte forms, `0x1_0000` and `u32::MAX` in
    /// the 4-byte form, and `u32::MAX + 1` in the 8-byte `0xff` form (the
    /// branch the old code lacked, which truncated to the low 32 bits).
    #[test]
    fn push_compact_size_matches_core_csize_at_every_boundary() {
        let cases: [(u64, &[u8]); 6] = [
            (0xfc, &[0xfc]),
            (0xfd, &[0xfd, 0xfd, 0x00]),
            (0xffff, &[0xfd, 0xff, 0xff]),
            (0x1_0000, &[0xfe, 0x00, 0x00, 0x01, 0x00]),
            (u32::MAX as u64, &[0xfe, 0xff, 0xff, 0xff, 0xff]),
            (
                u32::MAX as u64 + 1,
                &[0xff, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00],
            ),
        ];
        for (value, want) in cases {
            let mut out = Vec::new();
            push_compact_size(&mut out, value);
            assert_eq!(out.as_slice(), want, "compact size of {value:#x}");
        }
    }
}
