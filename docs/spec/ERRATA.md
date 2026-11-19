# ERRATA — where this spec disagrees with Raptoreum Core

Rule (PLAN §3): when `docs/spec/*` and Core (`develop@458a069`) disagree,
**Core wins**. The worker implements Core's behaviour and records the
difference here so the spec gets corrected.

Format per entry:

```
### <date> — <short title>  (card: <ID>)
Spec:  docs/spec/<file>.md said X
Core:  src/<path> does Y (develop@458a069)
Action: implemented Y; spec file updated in this card.
```

### 2026-10-26 — mainnet block time: freeze code said 60 s; spec and Core agree on 120 s (card: P0-06-F)
Spec:  docs/spec/01-networks.md footer said "Block time 120 s."
Core:  src/chainparams.cpp `CMainParams` sets `consensus.nPowTargetSpacing = 2 * 60` (120 s) (develop@458a069)
Action: spec and Core **agree** on 120 s, so no value change was needed: the frozen
        `Params::MAINNET.block_time_secs` (60, a Bitcoin-default value) was corrected to 120 in
        P0-06-F. Review P0-06-R had cited chainparams.cpp:362 as CMainParams' spacing; that line
        belongs to `CTestNetParams` (class starts at :331) — testnet's spacing is 60. Spec 01's
        footer now names the chains explicitly; no spec value changed.

### 2026-10-27 — mainnet chain name: freeze said "raptoreum"; Core's canonical `-chain` is "main" (card: P0-06-F2)
Spec:  docs/spec/01-networks.md names its columns "mainnet"/"regtest" and never specifies a
        `-chain` value, so no spec line contradicts Core here; the divergence was in the frozen code.
Core:  src/chainparamsbase.cpp:15 `const std::string CBaseChainParams::MAIN = "main";` and
        `CreateBaseChainParams` (:63–74) accepts only main/test/devnet/regtest, throwing
        "Unknown chain" otherwise. "raptoreum" appears in Core only as an RPC module category
        (rpc/*.cpp) and a BIP39 word — never as a chain name. (develop@458a069)
Action: rule 11 — `Chain::name()` (crates/rl-primitives/src/network.rs) now returns "main" for
        mainnet (regtest stays "regtest"), which also makes the existing doc comment
        ("Canonical name as used in Core config (`-chain`)") true, and the `Chain::Mainnet`
        variant doc now names `main` too. No spec value changed; spec 01 keeps its
        "mainnet"/"regtest" column headers.

### 2026-10-27 — compact-target mantissa: Core masks to 23 bits (Dash lineage), not Bitcoin's 24 (card: P1-A1)
Spec:  docs/spec/02-headers-pow.md says the compact target (`nBits`) follows
        "Bitcoin-style" rules ("compact encoding rules as in Bitcoin
        (`CheckProofOfWork`)").
Core:  Raptoreum's `arith_uint256::SetCompact` (src/arith_uint256.cpp,
        develop@458a069, Dash lineage) masks the mantissa to **23 bits**
        (`nCompact & 0x007fffff`) where vanilla Bitcoin keeps 24
        (`& 0x00ffffff`); `GetCompact` is the inverse. For exponents ≥ 36 the
        256-bit shift overflows to a zero target, the same as Bitcoin's
        uint256 behaviour for those inputs. (develop@458a069)
Action: implemented `target_from_bits` with Core's 23-bit mask
        (crates/rl-primitives/src/block.rs). Spec 02 is not in this card's
        owns list, so its wording is unchanged; the divergence is recorded
        here per rule 11.

### 2026-10-29 — headers.dat is a std::fs-backed buffer, not an mmap'd file (card: P2-A2)
Spec:  PLAN §4.6 / line 176 says `headers.dat` holds 80-byte records "mmap'd".
Core:  no conflict — Core prescribes the 80-byte record layout only (src/primitives/
        block.h `CBlockHeader`); how a light wallet maps the file is not Core behaviour.
Action: `headers.dat` keeps the exact 80-byte on-disk layout (index = height −
        base), but is backed by a userspace byte buffer over a pre-grown `File`;
        the dirty tail is written on `flush()` (close, and before checkpoint
        persistence). No memmap2 release offers a *safe* read-write file mapping:
        0.9.x `Mmap::map`/`map_mut` are `unsafe` and `map_if_safe` is read-only;
        0.5.10's `map`/`map_mut` are also `unsafe` (checked in both versions'
        sources). AGENTS.md rule 4 forbids `unsafe` in this crate, so memmap2 was
        never added to `deps-allowlist.toml` and the PLAN line above is superseded
        by this implementation for rl-spv.

### 2026-10-29 — rl-spv normalizes wire-decoded hashes to display byte order before any hash equality (card: P2-A2)
Spec:  01 (hash layout) + frozen `rl-primitives` contract (P0-06).
Core:  Core serializes each 32-byte hash field as stored in the struct
        (the computation-order `sha256d` digest); its display string is the
        reversal. Verified against `test-vectors/headers/`: record N+1's wire
        `prev_block` bytes are exactly the computation-order `sha256d` of
        record N's 80 raw bytes, while the recorded `hash` field is the
        display string (reversal).
Action: the frozen `rl-primitives` keeps `Hash256::of` (returned by
        `BlockHeader::hash()`) in the *display* byte order, while `Decodable`
        leaves wire fields untouched — the two representations of one hash
        are byte reversals, and `Hash256::to_display_hex()` is only correct
        for wire-ordered values. `rl-spv` therefore performs all hash
        equality in display byte order (node keys, anchors, pins, and the
        embedded checkpoint constants already are) and normalizes each
        decoded `prev_block` exactly once at ingest via
        `chain::hashes::wire_to_display`. `rl-primitives` is frozen (P0-06)
        and is not modified here; a later card should reconcile the two
        storage orders of `Hash256`.
### 2026-10-29 — version message: 26-byte CAddress in stream (INIT_PROTO_VERSION=209), full 11-field tail (card: P2-A1-1)
Spec:  docs/spec/10-p2p-messages.md lists the `version` fields but does not
        state the wire size of the embedded addresses (no nTime /
        CADDR_TIME_VERSION mention), so no spec line contradicts Core; the
        divergence is from the working assumption (30-byte addresses, as used
        by post-handshake `addr` messages).
Core:  The `version` exchange runs under stream version INIT_PROTO_VERSION =
        209 (src/net.h:18, develop@458a069), which is below CADDR_TIME_VERSION
        = 31402, so `CAddress::Serialize` (src/protocol.h:154–165) omits
        `nTime` → **26 bytes** (8 services + 16 ip + 2 port BE). Both addrMe
        and addrFrom in the sent version are 26 bytes (src/net_processing.cpp
        SendMessages, develop@458a069). A live regtest node emits a 154-byte
        version payload: 4+8+8+26+26+8+(1+36)+4+1+32+1 = 154 with the full
        eleven CNetMsgVersion fields incl. mnAuthChallenge + fSmartNode.
        Post-handshake messages (stream version ≥ 70000) use the 30-byte form.
Action: rl-p2p's handshake now (de)serializes `version` with 26-byte
        addresses (`write_caddress26`/`read_caddress26`,
        crates/rl-p2p/src/peer/handshake.rs) and the full 11-field tail;
        `decode_real_core_regtest_capture` decodes the captured 154-byte
        regtest payload byte-exact. Acceptance: p2p_probe against the P0-05
        regtest harness (run-1793254674, ports 12934–12938) → 5/5
        handshakes succeeded, exit 0. The session.rs `Version` codec
        (post-handshake context) is untouched — out of this card's owns.

### 2026-10-29 — rl-cli cannot construct `CoreConfig`: `Chain` is not re-exported from `rl-core` (card: P2-B4-2)
Spec:  PLAN §4.3 layering says `rl-cli` (and `rl-gui`) depend **only** on
        `rl-core`; §4.7 freezes `Core::start(cfg: CoreConfig)` with
        `CoreConfig.network: Chain` (`rl_primitives::network::Chain`).
Code:  `rl-core`'s public surface is `pub mod api` only (lib.rs); `api.rs`
        imports `Chain` privately and re-exports nothing (no `pub use`
        anywhere in crates/rl-core/src/). With no re-export, a
        layering-conformant consumer cannot name `Chain`, cannot construct
        `CoreConfig`, and therefore cannot start the runtime — the same gap
        would hit `rl-gui` in P5. (Related, smaller: printing an address
        needs `Params` for `Address::display(&Params)`.)
Action: RESOLVED (2026-10-29): option (a) + tokio rt, per Claude's
        decision on the card. `crates/rl-core/src/lib.rs` now re-exports
        the boundary types the `api` surface names (plus `Params` for
        `Address::display`): `Address`, `BlockHash`, `Chain`, `Params`,
        `AssetMeta`, `AssetTransfer`, `Txid` — additive only, `api.rs`
        untouched, no signature change; consumers (rl-cli, later
        rl-gui) stay on `rl-core` only (PLAN §4.3). `rl-cli` drives the
        async surface with one current-thread tokio runtime (`rt`
        feature, workspace pin 1.54 — allowlisted) built in-process;
        `Core::start` is called outside any `block_on`. The assert_cmd
        e2e suite enforces the create → address → restore (generated
        dump) → address-sequence-continues chain plus all exit codes.

### 2026-10-29 — `rl-cli xpub` reads the store through the new `rl_core::stored_account_xpub` v0 helper; the store-file scanner is deleted (card: P2-B4-F)
Spec:  PLAN §4.3 layering keeps `rl-cli` on `rl-core` only; ADR-0005 — the
        account xpub row is stored unencrypted (public material); PLAN §4.7
        freezes the `Core` impl (an additive free function is a card
        contract change, not a signature change).
Code:  P2-B4-2's `rl-cli xpub` shortcut (crates/rl-cli/src/storefile.rs)
        byte-scanned `<wallet>.sqlite` + `-wal` for Base58 runs and verified
        candidates with a hand-written SHA-256/Base58Check — it validated
        the candidate string, not the store: a main file truncated to one
        page with a committed change left in the `-wal` (partial copy /
        crash state) still yielded the xpub with exit 0, while `WalletDb`
        open (and sqlite3) rejects the same store as "database disk image
        is malformed" (P2-B4-R F1, t_b97f5dea comment 245). A wallet tool
        must fail closed on a corrupt store, like every other command.
Action: CONTRACT CHANGE (additive, card P2-B4-F): `crates/rl-core/src/lib.rs`
        re-exports one new v0 free function outside the frozen `Core`
        impl — `stored_account_xpub(data_dir: &Path, network: Chain) ->
        Result<Option<String>, CoreError>` (wallet_runtime.rs): B4-1's
        single-wallet scan + B1's WAL-aware `WalletDb::open` (typed
        errors) + the existing `read_xpub_row` — `Ok(Some(xpub))`,
        `Ok(None)` (no xpub row, e.g. WIF-only), `Err` (no wallet / store
        won't open or read). No vault password (public material,
        ADR-0005); `api.rs` byte-identical. `rl-cli` calls it: store
        errors → exit 3, both modes. storefile.rs (scanner + hand-written
        SHA-256 + Base58 decoder + their tests) is deleted; the plain
        `.sqlite` listing for the "wallet already exists" precheck moved
        into cli.rs (filesystem code, not crypto). Regression: a
        truncated store with a committed `-wal` frame fails closed
        (rl-core) and exits 3 in both modes (rl-cli assert_cmd).
        Superseded by the P3-B4 snapshot, which exposes the xpub properly.

### 2026-10-29 — `headers` wire form: Core replies with `vector<CBlock>`, so each entry carries an `nTx` trailer that must be zero (card: P2-A5-1)
Spec:  docs/spec/10-p2p.md prescribes no wire form for the `headers` reply.
Core:  Raptoreum Core serializes a `getheaders` reply as `vector<CBlock>`
        (`src/net_processing.cpp`, develop@458a069: "we must use CBlocks, as
        CBlockHeaders won't include the 0x00 nTx count at the end"), so each
        entry on the wire is the 80-byte block header plus a compact-size
        `nTx` — always zero for header-only blocks (81 bytes per entry).
        The live regtest cluster confirms it: the first sync run against
        `raptoreumd` failed with "170 trailing byte(s) after headers payload"
        (170 headers × 1 trailer byte each).
Action: `crates/rl-p2p/src/payload.rs` decodes each entry as `BlockHeader`
        + `read_compact_size` and rejects a non-zero `nTx` (naming the entry
        index); encode writes `write_compact_size(e, 0)` after each header,
        keeping round-trips byte-exact against Core's form. Pinned by
        `crates/rl-p2p/tests/headers.rs` (81-byte round-trip, nTx=1 rejected,
        bare 80-byte entries rejected).

### 2026-10-30 — Checkpoint header-merkle roots follow the ElectrumX cp_height convention; A2's M_* constants do not (card: P2-A5-2)
Spec:  docs/spec/15-checkpoints.md does not define the window or leaf order of the
        per-checkpoint "header-merkle root". PLAN's Electrum section uses these
        roots to check ElectrumX `blockchain.block.header(height, cp_height)`
        proofs, which defines the convention: leaves = header hashes over the full
        prefix 0..=cp_height, in wire (internal) byte order, standard tree (last
        leaf duplicated when the count is odd), sha256d; the reported `root` is in
        display order.
Core:  Verified live against x1/x2.raptoreum.com:50001 on 2026-10-30: the
        `blockchain.block.header(H, H)` root matches this construction at
        H = 5145 (`42e6d160…a73413`) and H = 1352257 (`575f86af…bf26847`).
        A2's `M_5145`/`M_1352257` (10k-block window, display-order leaves) match
        neither construction in either byte order.
Action: The `gen_checkpoints` table stores the ElectrumX-convention root in
        display order (same order as the hash column). The table phase
        cross-checks 5145 / 1352257 / newest against one live ElectrumX call
        each, and drops the comparison with A2's merkle constants (hash equality
        with A2's GENESIS/MAINNET rows is kept). P2-A2-F fixes A2's
        `header_window_root` and `M_*` constants to this convention; A2's files
        are not touched by this card.

### 2026-10-30 — regtest powLimit: the card body's `0x1d7fffff` is a typo; Core's `CRegTestParams` is `~uint256(0) >> 1` = compact `0x207fffff` (card: P2-A5-1-F)
Spec:  P2-A5-1's card body listed the regtest powLimit as `0x1d7fffff`
        (Bitcoin's regtest value), and `crates/rl-spv/src/params.rs` pointed
        at this entry for the divergence — but no entry existed (dangling
        pointer flagged by review A5-1-ER F2).
Core:  src/chainparams.cpp @ 458a069 `CRegTestParams` sets
        `powLimit = ~uint256(0) >> 1` — the largest target with the top bit
        clear, compact `0x207fffff`.
Action: rule 11 — the implementation follows Core: `params::REGTEST.pow_limit`
        is `0x207fffff` (with the matching `pow_limit_target` `0x7f` + 31 ×
        `0xff`), verified against the live regtest node at heights
        0/1/60/120/170 (every header carries these bits); pinned by
        `regtest_table_matches_c_reg_test_params`. The `params.rs` pointer
        now resolves to this entry.

### 2026-10-30 — Hash256::of / Hash160::of stored the digest reversed; now Core's internal order (card: P2-BO-1)
Spec:  The frozen contract (hash.rs module doc, AGENTS.md rule 7) says stored
        = the bytes Core puts on the wire, displayed reversed. But
        `Hash256::of` and `Hash160::of` stored the digest byte-REVERSED
        (display order), while decoded values (`from_stored`) held wire
        bytes — so a computed hash (block hash, txid, merkle root, sighash)
        was in the opposite order from the same hash decoded off the wire.
        `merkle_root` reversed at every level, wrong for any tree with 2+
        leaves (checked against real 4-tx block 1,462,093). Downstream code
        carried per-call `.reverse()` workarounds.
Core:  develop@458a069 keeps `Hash()`'s natural digest bytes in its
        `uint256` (the same bytes that go on the wire); only `GetHex()`
        reverses.
Action: Rule now (AGENTS.md rule 7): a `Hash256`/`Hash160` always holds
        Core's internal (wire) bytes, computed (`of`) and decoded alike;
        `Hash256::of` is the natural sha256d digest (`of(b"")` stores
        `5df6e0e2…9456`, displays `56944c5d…f65d`). Only
        `Display`/`FromStr`/`to_display_hex`/`from_display_hex` reverse.
        Any `.reverse()` on a hash elsewhere is a bug. P2-BO-2 withdraws
        the 2026-10-29 P2-A2 entry (rl-spv display-order normalization).
        Stores made before this fix hold display-order hash bytes and must
        be recreated; Michael deletes the old test dirs (no card deletes
        data). Signatures are unchanged (approved contract fix,
        2026-10-30).

### 2026-10-31 — merkleblock payload: the ported codec added fields Core never serializes (card: P3-A4-4F)
Spec:  docs/spec/10-p2p-messages.md lists `merkleblock` among the discovery
        messages and leaves the payload layout to the BIP37 port; the pre-fix
        `rl_p2p::MerkleBlock` (discovery.rs) encoded `blockHeader 80 |
        totalTransactions u32 | partial merkle tree | matchedTxIds (cs * 32)`
        — an extra count before the tree and a matched-txid list after it.
Core:  src/merkleblock.h @458a069 `CMerkleBlock::SERIALIZE_METHODS` reads
        only `obj.header` and `obj.txn` (`CPartialMerkleTree`); `vMatchedTxn`
        is a public test-only member that is never serialized. A real node's
        `merkleblock` is header + PMT and nothing else (verified against
        p0-04's `gettxoutproof` bytes: 119 bytes for a 1-tx block, 183 for
        a 3-tx block).
Action: `rl_p2p::MerkleBlock` is now `{ header, mtree }` — encode/decode are
        byte-exact with Core; the real captures decode, root-check, match
        their requested txid and round-trip in
        `crates/rl-p2p/tests/merkleblock_vectors.rs` (vectors in
        test-vectors/merkleblock/, locked). The scanner's count-comparison
        step (comparing the phantom top-level count with the PMT's
        `nTransactions`) is dropped — on real bytes the PMT's
        `nTransactions` equals the block's tx count by construction, and the
        PMT extraction + merkle-root equality check already guards the
        header. The old codec misparsed every real `merkleblock`
        (`Payload::decode` error → the scan read loop exits → socket reset),
        the live-scan blocker found by P3-A4-4.

### 2026-10-31 — filterload payload: the ported codec omitted the trailing nFlags byte (card: P3-A4-4F)
Spec:  docs/spec/10-p2p-messages.md lists `filterload` (BIP36) without a byte
        layout; the pre-fix `rl_p2p::FilterLoad` encoded `data cs-bytes |
        nHashFuncs u32 | nTweak u32` and `BloomFilter::to_filter_load`
        dropped the filter's `flags()`.
Core:  src/bloom.h @458a069 `CBloomFilter::SERIALIZE_METHODS` reads
        `obj.vData, obj.nHashFuncs, obj.nTweak, obj.nFlags` — the `nFlags`
        u8 is the last wire field. A node rejects the shorter frame
        ("shorter than its stated length") and disconnects (caught live by
        P3-A4-4's regtest acceptance, which then worked around it by sending
        raw `BloomFilter::to_bytes()`).
Action: `rl_p2p::FilterLoad` gained the `n_flags` field (encode + decode),
        `BloomFilter::to_filter_load` carries `flags()` through, and
        `TcpScanPeer::load_filter` sends the payload type again (byte-identical
        to `to_bytes()`). Asserted against the Core vectors in
        test-vectors/bloom/bloom_vectors.json: at every `serialize` step the
        `FilterLoad` encoding equals the expected `CBloomFilter` hex and
        `BloomFilter::to_bytes()`.
### 2026-10-30 — special::QuorumCommitment::decode whitelists regtest llmqTypes, rejecting mainnet commitments (card: P3-A1-1)
Spec:  No spec file prescribes an `llmqType` whitelist for `CFinalCommitment`;
        spec 08 only requires the quorum root check.
Core:  develop@458a069 `CFinalCommitment::Serialize` (src/llmq/quorums_commitment.h)
        writes `m_llmqType` with no value constraint — validity against the
        network's LLMQ parameters is enforced where the commitment is used,
        not in the serialization. Mainnet commitments use types 1–4 (seen in
        the `full_base0_tip.json` vector: llmqType 1).
FROZEN: `rl-primitives::special::validate_commitment` rejects every
        `llmqType != 100 && != 101`, so `QuorumCommitment::decode` cannot
        round-trip a mainnet commitment (the frozen API predates mainnet
        vectors; its validator was pinned by the regtest vectors of P1-A2).
Action: `rl-spv::sml::wire_commitment_to_special` builds the commitment as
        `QuorumCommitment { raw }` after a full structural layout check
        (`parse_commitment_fields`: version 1|2, exact field consumption,
        48B fixed quorumPublicKey, 224B tail) — everything `validate_commitment`
        checks except the type whitelist. The quorum Merkle root check
        (digest-ascending, vs the coinbase payload root) remains the
        integrity gate. P1-A2's regtest vectors still pass unchanged; the
        whitelist stays in the frozen validator for P1-A2's own tests.
        Future cards needing mainnet commitments must construct via
        `QuorumCommitment { raw }`, not `decode`.

### 2026-10-31 — spec 09 §3.9: isdlock quorum search uses signOffset 0 then dkgInterval, not the 8 (card: P3-A5-1)
Spec:  spec 09 §3.9 reads as if the 8-block offset applied to every request
        type; for isdlock it does not.
Core:  develop@458a069 `ProcessPendingInstantSendLocks`
        (src/llmq/quorums_instantsend.cpp:740-815) calls
        `SelectQuorumForSigning(type, requestId, signHeight, 0)` and only on
        failure retries with `signOffset = dkgInterval (30)`; the 8 is just
        the function's default argument (src/llmq/quorums_signing.cpp:996),
        used by chainlock, never passed for isdlock. A lock failing both
        passes is rejected, not an error.
Action: `rl-spv::mempool::islock::check_isdlock` runs the two passes with
        offsets 0 then dkgInterval (from `NetworkParams::instant_send_llmq`),
        mirroring Core.
### 2026-10-31 — broadcast echo listener is a spec-10 relay exception  (card: P3-B3-2)
Spec:  docs/spec/10-p2p-messages.md said the SPV client keeps `relay = false` (services 0) until a filter loads.
Core:  `net_processing.cpp:4540` — `if (!pto->fRelayTxes) pto->setInventoryTxToSend.clear();` — so a non-relaying peer never receives `inv` announcements of a mempool tx it did not originate (verified live in run-1793452874: node3 logged `PushInventory` for the tx, sent no inv to a relay-false listener). `rl_spv::broadcast` therefore hands the ECHO LISTENER connection `HandshakeConfig.relay = true` (an exception to spec 10's rule); the two sender connections keep `relay = false`. A `filterload` carrying the txid is deliberately NOT used to turn on relay: it would mark the listener as a transaction origin and defeat the purpose of a separate third-party listener.
Update (2026-10-31, card P3-Q1): the whitelist was removed from
        `validate_commitment` (the version check 1|2 is kept);
        `QuorumCommitment::decode` accepts every llmqType and round-trips all
        56 commitments of `full_base0_tip.json` (types 1–4; pinned by
        `crates/rl-spv/tests/commitment_decode.rs`). The `{ raw }`
        construction workaround is no longer needed.
        `rl-spv::sml::wire_commitment_to_special` keeps its own structural
        parser (left unchanged, per P3-Q1 scope).

### 2026-10-31 — scan filter sizing: spec's "2 % fp rate" is a per-tx budget, not a per-element rate (card: P3-A4-8)
Spec:  docs/spec/11-bloom.md (§5.8) — "a 2 % fp rate costs well under one extra tx per block".
        P3-A4-2's implementation applied the 2 % per filter ELEMENT
        (`BloomFilter::new(element_count, 0.02)`).
Core:  `src/bloom.cpp:210 @458a069` — `IsRelevantAndUpdate` tests the txid, every
        input prevout, every scriptSig push and every scriptPubKey push; a tx
        matches if ANY item matches. Measured mainnet 208900–209400 (4,626 txs):
        mean 79.9 / median 21 / max 2068 items per tx, so a per-element 2 % rate
        false-positives ~100 % of txs per pass: the 6,101-block probe (P3-A4-6)
        delivered 98 % of its range (50,511/≈51,600 txs; 2 % would be ≈1,030).
Action: `rl_spv::bloom::policy` now sizes scan filters for a 2 % **per-tx** budget:
        per-element rate `1-(1-0.02)^(1/(n_shares·TYPICAL_ITEMS_PER_TX))` with
        `TYPICAL_ITEMS_PER_TX = 80` (measured mean); shares are padded with
        decoys to a common element count raised to
        `MIN_SCAN_FILTER_ELEMENTS = 20` so every filter is *full* from the first
        load and realizes the rate (this entry originally named
        `FILTERADD_HEADROOM = 16` elements of constructor headroom; that
        constant no longer exists — corrected by P3-A4-11); `Share::filter_default`
        is replaced by `Share::scan_filter`, and `ScanLoad::filters` uses the
        derived rate.
        `BloomFilter::new`'s formula and the bloom vectors are unchanged (the
        vectors pin the constructor, not the policy's (n, p) choice).
### 2026-10-31 — wire-audit capture handshake must set relay=true to observe inv/addr (card: P3-W1)
Spec:  docs/spec/10-p2p-messages.md says the SPV client keeps `relay = false` (services 0) until a filter loads.
Core:  `net_processing.cpp:4540` — `if (!pto->fRelayTxes) pto->setInventoryTxToSend.clear();` — a peer with fRelayTxes=false never receives `inv` announcements, and its `addr` replies additionally sit behind the trickle gate (`net_processing.cpp:4523-4525`, needs `nNextInvSend < GetAdjustedTime()`).
Action: `crates/rl-p2p/tests/wire_capture.rs` handshake now advertises relay=true — the audit emulates a bloom client AFTER filterload, otherwise the funded-tx inv (and the addr reply) can never be captured (three prior runs failed on exactly this; see WIRE-AUDIT.md §findings). This is a test-harness flag only: the wallet's relay-false-until-filter policy (P3-B3-2, including its echo-listener exception in this file) is unchanged. Under the mocked clock the capture also advances mocktime via the harness `fund`/`mine`/`mocktime` verbs before any step that needs a relay; real-time sleeps do nothing there.

### 2026-11-01 — defence/third re-scan: a lone re-requesting peer needs the FULL element set, not a fresh disjoint split (card: P3-A4-11)
Spec:  docs/spec/11-bloom.md (§5.8) describes each rescan load as "a fresh random
        nTweak per load" with the usual per-peer partition; it does not say the
        re-requesting peer must see every element.
Core:  `src/merkleblock.cpp:55` + `src/bloom.cpp:250` — a PMT matches a tx only
        through the items in THAT peer's loaded filter. A defence or third re-scan
        is re-requested by a SINGLE peer; under a fresh N-way disjoint split that
        peer carries only ~1/n of each element's landing spots, so a tx whose
        delivery was lost in an earlier pass (self-spends are catchable only via
        their outpoint match in pass 2) is unrecoverable for most seeds —
        reproduced live (scan_regtest_acceptance failed 1 in 5 runs; the R2 run
        found 3/12 self-spends ≈ 1/3 per peer).
Action: `rl_spv::scan::Scanner` gives single-requester rescans (defence second,
        third rescan) a `rl_spv::bloom::policy::load_full` load: each listed peer
        receives a filter holding the ENTIRE watch set (fresh nTweak; decoy
        padding to `MIN_SCAN_FILTER_ELEMENTS` kept, so filters stay full).
        Multi-peer loads (pass 1, pass 2, growth, reassign) keep the disjoint
        partition unchanged. Privacy trade: the full set is disclosed to a peer
        that already participated in the scan, at most twice per scan.

### 2026-11-01 — the defence re-scans with EVERY live peer; single-requester full-set loads are gone (card: P3-A4-12)
Spec:  docs/spec/11-bloom.md (§5.8) describes the missing-tx defence as "a
        second peer" re-scanning the last 2,000 blocks and a disagreement
        sending "a third peer" out too — one re-requesting peer per rescan.
Core:  Core has no SPV client to disagree with; the constraint comes from
        `src/merkleblock.cpp:55` + `src/bloom.cpp:250` — a PMT matches a tx
        only through the items in THAT peer's loaded filter. The P3-A4-11
        single-requester full-set load still leaves one point of failure:
        if the re-requesting peer's node serves a stale filter view — the
        very failure mode the defence exists to catch — the whole rescan
        sees nothing and the lost delivery is unrecoverable (no second
        opinion exists).
Action: `rl_spv::scan::Scanner::begin_defence` now re-requests the window
        from EVERY live peer under a fresh disjoint partition
        (`begin_rescan(lo, tip, 3, &live, &live)`); each element's holder
        re-requests it, so a withheld tx always re-matches somewhere. A
        match whose delivered tx touches watched material emits one
        `ScanEvent::Warning` and queues AT MOST one extra pass of the same
        kind (`third_pending`/`third_used`), after which the scan ends.
        `Scanner::reload_full` and `rl_spv::bloom::policy::load_full` are
        deleted — no single-requester full-set load remains. Cost: n× the
        window traffic per defence pass (window ≤ 2,000 blocks, once per
        scan end; peers already carry full-size filters).

### 2026-11-04 — merkleblocks never carry v3 txs of type 6–10; futures and assets confirm only via full blocks (card: P4-B1-F4)
Spec:  docs/spec/11-bloom.md §3.11 says "Standard BIP37" — a loaded filter deciding which
        txs a filtered block carries.
Core:  src/merkleblock.cpp:37-49 (develop@458a069): `CMerkleBlock` is built from a fixed
        `allowedTxTypes` set `{NORMAL .. COINBASE}` (0–5); `isAllowedType =
        tx.nVersion != 3 || allowedTxTypes.count(tx.nType)` — v3 types 6–10 (quorum commit
        6, future 7, assets 8–10) appear in NO filtered block, mainnet included, even when
        the peer's filter matches them. The mempool still relays them.
Action: `rl_primitives::tx::RawTx::hidden_from_filtered_blocks()` (`version == 3 &&
        tx_type > 5`) names the gap. The confirm path for those coins is
        `rl_spv::sync::TcpSegmentFetcher::fetch_full_block` + `rl_primitives::block::
        verify_full_block` (non-empty, txids' root equals the STORED header's root, not
        mutated — CVE-2012-2459 flag via `merkle_root_mutated`), re-exported from `rl_spv`
        (`verify_full_block`, `FullBlockError`). Live proof: `crates/rl-spv/tests/full_block.rs`.

### 2026-11-11 — asset amounts sit on the 10^8 (COIN) grid; `decimalPoint` bounds INPUT precision, not the display scale (card: P5-A4-1b)
Spec:  P5-A4-1's `decimal_amount` divided base units by 10^(8−decimals), reading Core's
        `validateAmount` divisor table (src/assets/assets.cpp) as the display scale.
Core:  Asset amounts sit on the SAME 10^8 grid as RTM. `listassetsbalance` divides the raw
        amount by COIN regardless of `decimalPoint` (test/functional/feature_assets.py:162 —
        minted 10000×10^8 → balance 10000); `sendasset` parses its amount with `AmountFromValue`
        (COIN scale, src/rpc/rpcassets.cpp:627+) and then `validateAmount`'s divisor is an
        INPUT check (raw % 10^(8−d) == 0, i.e. at most d fraction digits); QT displays via
        `formatHtmlWithCustomName` → `formatWithCustomName(name, amount / factorAsset(8−d), …,
        d)` — the same ÷10^8, truncated to d fraction digits (src/qt/bitcoinunits.cpp:151-156,
        216-232; src/qt/sendassetsdialog.cpp:308-310); QT's asset input field is
        `assetParse` (≤ d fraction digits) × factorAsset(8−d) (src/qt/bitcoinamountfield.cpp:239-240).
        A run of unique ids costs N × 10^8 (src/qt/assetcontroldialog.cpp:682 renders
        `nAmount/COIN + uniqueId − 1`).
Action: `rl_gui::vm::assets::decimal_amount` now divides by 10^8 and truncates the fraction to
        `decimals` digits (trailing-zero-trimmed); `parse_asset_amount_to_base` ("X" → X×10^8)
        was already Core-conformant and is unchanged. P5-A4-1's `decimal_amount` unit tests and
        the GAMMA row fixture are re-pinned to the COIN scale (1_250_000_000 base = "12.5").

### 2026-11-12 — `mnList` re-adds an UPDATED smartnode; apply must replace the stored entry (card: P5-G-F1)
Spec:  08-smartnode-list.md §3.8 step 2 says "Apply diff to the stored list" but is
        silent about a `mnList` entry whose `proRegTxHash` is already in the stored state
        (DIP-0004 describes `mnList` as "new or updated"). Since ea32d6c3 (P3-A1-1),
        `apply_diff_with_root` treated such a re-add as `DuplicateEntry`, so any wallet
        whose snapshot predates a smartnode change failed the SML phase forever (P5-G
        mainnet-spend red: every driver startup `sml: duplicate smartnode entry in
        diff: 3a383399…`, retrying every 5 s).
Core:  `CDeterministicMNList::BuildSimplifiedDiff` (src/evo/deterministicmns.cpp:397-422,
        develop@458a069) puts an entry in `mnList` when it is new relative to the base OR
        when its fields changed (`sme1 != sme2`) — an update arrives as a re-add, and the
        resulting list is exactly the `to` list.
Action: step 2 of `rl_spv::sml::apply_diff_with_root` now replaces the stored entry when
        the diff's `mnList` carries a hash already in the base state; `DuplicateEntry`
        (same message) stays only for a `proRegTxHash` appearing twice inside the same
        diff's `mnList`. The SML merkle-root check after step 2 is untouched (it proves
        the result). New tests: `crates/rl-spv/tests/sml_update.rs` (re-add replaces the
        entry; duplicate inside one diff; a wrong root after a re-add still gives
        `SmlRootMismatch`).

### 2026-11-16 — an SML entry's `isValid` byte must be 0 or 1 (card: P6-A1a-F1)
Spec:  08-smartnode-list.md §wire layout lists `isValid u8` per entry but does not say
        how a byte outside 0/1 is read. `SmlEntry::decode` read it as `byte == 1`.
Core:  `Unserialize(Stream&, bool&)` (src/serialize.h:368-371, develop@458a069) takes
        ANY nonzero byte as true (`CSimplifiedMNListEntry::isValid` is a `bool`,
        simplifiedmns.h:33) — so for `isValid` 2-255 Core says valid and we said
        invalid, and our re-encode writes 0x00, breaking the byte-exact `mnlistdiff`
        round-trip (the two P6-A1a fuzz crashers, `p2p_frame` and `mnlistdiff`).
Action: `SmlEntry::decode` now reads `isValid` with the strict `bool::decode`
        (rl-primitives encoding.rs): anything but 0 or 1 is `DecodeError::Invalid`, so
        a non-canonical entry fails the whole message like any other malformed input.
        Core only ever writes 0 or 1, so honest peers are unaffected. The on-chain
        bool fields (special.rs, script.rs, tx decoders) keep the lenient `!= 0`
        reading: a block can carry anything Core accepts, so they must stay lenient.

### 2026-11-19 — time-too-new cap is 15 minutes, not 2 hours (card: P6-F010)
Spec:  the P6-F010 card body (finding fable-findings-p6/010) specifies the gate's
        time-too-new rule as `time <= wall clock + 2 h` — the Bitcoin-lineage value
        (`MAX_FUTURE_BLOCK_TIME = 2 * 60 * 60`). No spec file carries the line yet
        (P6-F018 adds the PLAN §5.5 line).
Core:  `ContextualCheckBlockHeader` (src/validation.cpp:3997-4001, develop@458a069)
        refuses `nTime > nAdjustedTime + MAX_FUTURE_BLOCK_TIME`, and Raptoreum
        defines `MAX_FUTURE_BLOCK_TIME = 15 * 60` (src/chain.h:24-25) — 15 minutes.
Action: rule 11 — the synchronous gate (crates/rl-spv/src/pow/verify.rs,
        `check_header_time`) implements Core's 15-minute cap
        (`pow::verify::MAX_FUTURE_BLOCK_TIME = 15 * 60`). A header 2 h + 1 s in
        the future is refused all the more; the difference from the card body
        only affects headers 15 min–2 h ahead of the wall clock, which Core
        itself would refuse. The time-too-old half of the rule (`nTime <=
        pindexPrev->GetMedianTimePast()`, validation.cpp:3992, window per
        chain.h:282-293) matches the card body exactly. P6-F018 should write
        the 15-minute value into PLAN §5.5.

### 2026-11-19 — header time rules: no ban for time-too-new, room for clock skew, no short median (card: P6-F010-F1)
Spec:  the P6-F010 card body (finding fable-findings-p6/010) had the gate ban
        the serving peer on EVERY timestamp refusal (like BadNBits) and run
        time-too-old against whatever ancestors happened to be held.
Core:  `ContextualCheckBlockHeader` (src/validation.cpp:3991-4001, develop@458a069)
        refuses both time-too-old and time-too-new with `state.Invalid(false, …)`,
        and `Invalid` is always DoS 0 (src/consensus/validation.h:52-55: the bool
        is only the return value), so Core bans for neither; the
        time-too-new comparison bounds against `nAdjustedTime`, which may
        differ from the wall clock by up to
        `DEFAULT_MAX_TIME_ADJUSTMENT = 70 * 60` seconds (src/timedata.h:13,
        the ±clamp in timedata.cpp:81); the median window is the full 11
        predecessors Core always has (fewer only at the genesis, where
        fewer exist).
Action: the wallet has no adjusted time (it reads the wall clock), so:
        1. the time-too-new cap became `wall + MAX_FUTURE_BLOCK_TIME +
           DEFAULT_MAX_TIME_ADJUSTMENT` (both named constants in verify.rs;
           the latter cites timedata.h:13) — a header a Core node with the
           largest allowed adjustment accepts is never refused: on a machine
           whose clock is more than 15 minutes slow (a dual-boot timezone
           mix-up), every new header looked "from the future" and the wallet
           banned every honest peer.
        2. time-too-new refuses the header but NEVER bans or retires the
           serving peer: the drivers' ban decisions (the sync driver's
           validate_batch in src/sync/driver.rs and the header-extension
           core extend_headers in src/live/mod.rs) skip the ban for that
           Gate reason. The stall count still bounds the re-request loop, so
           the round ends at the last good header and a later round asks
           again — no tight loop. One log line per refusal records the
           header's time and the local clock. The time-too-old ban stays, a
           wallet choice beyond Core's DoS 0: with the full 11-header window
           the rule is exact, so an honest peer never serves such a header.
        3. time-too-old runs only when all 11 ancestors are known, or the
           chain truly starts there (the header sits below the 11th height —
           Core's genesis, which runs the short window itself); below a
           checkpoint base the wallet holds fewer than 11 ancestors because
           of the cold start, and that short median can sit ABOVE Core's
           full 11-median, refusing a valid header and banning its honest
           peer — so the rule is skipped there.
