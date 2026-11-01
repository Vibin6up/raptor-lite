# WIRE-AUDIT — rl-p2p commands vs Raptoreum Core (@458a069): inbound real bytes, outbound proven by effect

Method: every row is checked against Core **send sites** (`grep 'Make(NetMsgType::X'`), not only
`SERIALIZE_METHODS` — `islock`-class bugs live at send sites. Evidence is **real node bytes**,
never a round trip: regtest corpus (`test-vectors/wire/regtest/`, captured against a
`role: smartnode` harness node) and a 3-minute mainnet capture from two port-10226 peers
(`test-vectors/wire/mainnet/`). `wire_vectors.rs` decodes every file under its arriving command,
asserts known field values, and re-encodes byte-identically where we encode the command.
Outbound commands are additionally proven by **what the node does next**, not by acceptance alone
(Core took our broken `filteradd` without a word): `crates/rl-p2p/tests/wire_effect.rs` drives every
command we send against the live regtest smartnode and asserts the resulting peer-visible state and
replies (getpeerinfo, pong nonces, header runs, PMT match extraction, `spork show`, mnlistdiff echo).
## First check: the `var_bytes` 0x80-vs-0xFD trap

Card directive: `Encoder::var_bytes` / `read_varint` (frozen `rl-primitives/src/encoding.rs`,
P0-06) switch form at **0x80**; Core compact-size switches at **0xFD** — bytes `0x80..=0xFC` are
literal 1-byte lengths in Core.

- **Fixed helpers exist.** `crates/rl-p2p/src/cs.rs:28/63` (`read_compact_size`/
  `write_compact_size`, `0..=252` → 1 byte) is what `payload.rs` uses for **every vec count**
  (addr, inv, getdata, notfound, headers) — an inv batch of 128–255 entries decodes correctly.
  `rl-primitives/src/tx.rs` carries its own copy for the tx wire framing, with the trap documented
  in place (tx.rs:229-233: "intentionally NOT crate::encoding::read_varint … rejects 1-byte
  lengths 0x80..=0xFC that Core accepts"). `RawTx::decode` reads the vExtraPayload length with
  the fixed helper (tx.rs:341-345), so **tx frames decode correctly regardless of extra-payload
  size**.
- **Remaining users of the divergent path** (var_bytes → `write_varint`/`read_varint`), and whether
  real data can reach 128 bytes there:

  | Site | Field | Real size | Can reach 128–253? |
  |---|---|---|---|
  | `session.rs` version | sub_version varstr | ~30-60 B (`/Raptoreum:…`) | no |
  | `session.rs` Reject | message / reason varstr | ≤12 B / ≤111 B (Core truncates) | no |
  | `spork.rs` | vchSig varbytes | 64/65 B | no |
  | `discovery.rs` FilterLoad/FilterAdd | data, items | items <128 B in practice; outbound-only (we are the bloom client; inbound filterload never expected) | outbound-only; ≥128 filter data would encode non-minimally (3-byte form) which Core still decodes — P3-A4-4C/4D move these wire uses to `cs.rs` |
  | `special.rs` ProTx | scriptPayout ≤~40 B, vchSig 96 B; `ProTxPayload::decode` reads the payload blob as var-bytes | ProUpRev blob = 132 B (0x84), ProUpServ ≈193 B (0xC1) — **1-byte form in Core** | **yes, latent**: `ProTxPayload::decode` (standalone blob decoder) would reject a Core-encoded 0x80–0xFC blob length. The **wire path is safe** — `RawTx::decode` uses `read_compact_size` — so tx frames with ProUp* extra payloads decode. Latent gap is in the standalone decoder, not in any received-frame codec. |
  | `special.rs` dyn_bitset | n_bits | ~50 (qfcommit commitments) | no (P3-Q1: 56 mainnet commitments round-trip byte-identical) |
  | `script.rs` | asset_id | short in practice | recorded; no observed frame near 128 |

  Verdict: **no live rl-p2p wire path breaks on real data** — every observed var_bytes payload in
  the corpus is <128 B, and every vec count rides the fixed `cs.rs` helper. The frozen `encoding.rs`
  helper stays divergent for 128–253-byte var_bytes until P0-06 unfreeze; `cs.rs`/`tx.rs` local
  fixes are the interim.

## Command table

`dir`: inbound = Core→us (we decode), outbound = us→Core (they decode). "Core serializer" is
file:line with Core's field order; "ours" names the matching rl-p2p codec. Evidence lists corpus
files (regtest `R/`, mainnet `M/`, both under `test-vectors/wire/`).

| cmd | dir | Core serializer (fields in order) | ours | Core send sites | Forms Core sends | Evidence | Verdict |
|---|---|---|---|---|---|---|---|
| version | in+out | no struct; `net_processing.cpp:487-499` (Make args): i32 version, u64 services, i64 nTime, CAddress addrYou, CAddress addrMe, u64 nonce, varstr subVersion, i32 startingHeight, bool relay, 32 B mnAuthChallenge, bool smartnode-conn | `Version` (session.rs) | handshake reply to our version | one (26- vs 30-byte addr form per CADDR_TIME_VERSION; version frames use the 26-byte address form without nTime — serialized at INIT_PROTO_VERSION=209 (version.h:17), below CADDR_TIME_VERSION=31402 (version.h:36), per protocol.h:386-389; the 30-byte form belongs to addr) | R/version-0.hex, M/version-0.hex | **MATCH** — decodes with nonce+sub_version, mainnet==70220; outbound proven by effect: wire_effect's
`getpeerinfo` shows subversion `raptor-lite/0.0.0-wire-effect`, protocol 70220, relay=true |
| verack | in+out | empty | empty | after version processed | one (0 B) | R/, M/ | **MATCH** (empty, both sides) |
| addr | in | CAddress `protocol.h:378`: nTime u32 (30 B form) \| nServices u64 **big-endian** (CustomUintFormatter, serialize.h:755) \| CService (16 B ip + u16 port LE) | `Address` (30 B) | getaddr reply (trickle-gated) | one (30-byte entries) | M/addr (mainnet); R/addr **not elicited** | codec verified on the mainnet capture; regtest reply needs relay=true AND the trickle gate released — with the pre-fund bump it still did not arrive (peer addr list stale/empty at the mocked clock, or nNextInvSend still ahead); manifest `addr_elicited=false` records it |
| getaddr | out | receive handler (empty payload) | empty | — | one (0 B) | — (send-only) | **OK** outbound — effect (wire_effect): sent; reply trickle-gated under the mocked clock (no addr within the window; manifest `addr_elicited=false`, same reason as the row above) |
| ping | in+out | u64 nonce | `Ping` | every 2 min (PING_INTERVAL = 120 s, net.h:60; probe :4264-4277) + on demand (RPC fPingQueued, :4260-4263) | one (8 B) | R/, M/ | **MATCH** |
| pong | in | u64 nonce (echo) | `Pong` | reply to ping | one (8 B) | R/pong-0.hex (W1 nonce `deadbeefcafe0001`), R/pong-1..7 (W2 `eefe00000001`/`eefe00000002`) | **MATCH** — wire_vectors checks every pong nonce against the session manifest (`ping_nonce`/`ping_nonces`) |
| reject | in | reader `net_processing.cpp:2325-2350`: varstr message \| **u8 code** (consensus/validation.h:12 REJECT_*) \| varstr reason (≤111) \| **32 B hash iff message ∈ {tx, block}** (:2336) | `Reject` (session.rs) — **fixed this card** | :3258/:3264 (tx), :3895/:3902 (block), dup-version path; behind `enable_bip61` (DEFAULT_ENABLE_BIP61=true) | 3-field + 2 hash-carrying (tx/block) | R/reject-0.hex (malformed getheaders, 34 B), R/reject-1.hex (duplicate version, 35 B), R/reject-2.hex (bad-format tx with hash, 50 B) | **FIXED** — old codec (i32 code, 5 fields) matched no Core send site; new form verified against live rejects, re-encodes byte-identical. ERRATA logged |
| inv | in+out | CInv `protocol.h:445`: i32 type (LE; member `int type`, protocol.h:460) + 32 B hash; types @400-445 (MSG_TX=1, MSG_BLOCK=2, filtered-block inv) | `Inv` / `InvType` | SendMessages inv flushes :4514 (blocks) / :4551 (txs, via queueAndMaybePushInv) / :4655 (final): new-tx relay RelayTransaction :1524 → setInventoryTxToSend (net.h:1268); mempool reply :4557-4588; trickle gate :4523-4525 | tx, block, filtered-block, mempool batch | R/inv-*.hex (mempool batch + funded-tx announce when elicited), M/inv-*.hex | **MATCH** — inv types∈{1,2} asserted; Raptoreum relays new mempool txs via inv (log "PushInventory -- inv: tx"), not raw tx frames |
| getdata | out | receive handler: vec<CInv> | `GetData` | — | tx, block, filtered-block | exercised live (notfound, funded tx, filtered block 1) | **OK** outbound — effect (wire_effect): MSG_TX→tx frame with matching txid; ISDLOCK hash→isdlock frame covering the funded tx; CLSIG hash→clsig frame whose height/block equal the env chainlock; bogus block→notfound; filtered block→merkleblock |
| notfound | in | vec<CInv> (same CInv) | `Notfound` | reply to unknown getdata | one | R/notfound-0.hex (contains our bogus hash per manifest) | **MATCH** — bogus-hash assert passes |
| getblocks | out | receive `net_processing.cpp:2880`: (CBlockLocator, hashStop); CBlockLocator `primitives/block.h` writes a **leading int32 nVersion** that Core consumes in the locator slot | `GetBlocks` (leading u32 = PROTOCOL_VERSION) | — | one | exercised live (no reply needed for audit) | **WIRE-COMPATIBLE, field misnamed** `start_height` — it sits in Core's nVersion locator slot. Leave (rl-spv uses the type); not a mismatch |
| getheaders | out | receive `:3003`: (CBlockLocator, hashStop) | `GetHeaders` (same shape) | — | one | R/getheaders-0.hex (reply to our request); control without nVersion word → no reply (manifest `getheaders_no_nversion_replied`) | **WIRE-COMPATIBLE, field misnamed** (same note as getblocks) — effect (wire_effect): full-locator request returned blocks 1..tip (first==block 1, last==tip); stop-hash honoured **inclusively** (`net_processing.cpp:3049-3052`) |
| headers | in | vec of (80 B CBlockHeader + nTx varint=0 → 1 B trailer) | `Headers` | reply :3067; initial sync :4464 | one | R/headers-0.hex (175 entries ×81 + 1-byte count; later 170/6-entry batches, R/headers-1..7), M/headers-0.hex (5 entries) | **MATCH** — size identity `len == count + n×81` asserted; reply proves our locator form is consumed |
| sendheaders | in | **empty** (Make with no args, `:2602`); handler `:2736` reads nothing, sets fPreferHeaders | empty payload | on handshake | one (0 B) | R/, M/ (1-byte files = trailing newline only) | **MATCH** (empty; our codec re-encodes 0 B) |
| mempool | out | receive: replies with an **inv list** (no dedicated message) | empty | — | — | R/inv-* (mempool batch), M/inv-* (3 batches) | **OK** — response arrives as inv; effect (wire_effect): with a bloom filter loaded the funded P2PKH tx is announced as an inv item, and the double-spend race produced ISDLOCK inv items |
| tx | in | CTransaction (tx.h) via RawTx framing; Raptoreum relays via inv→getdata, direct `tx` only for e.g. IS-lock races | `RawTx` (rl-primitives, frozen) | getdata serve :1755/:1766 (mapRelay/mempool); post-merkleblock vMatch push :1674 | legacy + typed (v3) | R/tx (run 7) | see manifest `tx_frame_received`; decode + non-empty outputs asserted when present. **Preconditions**: our version must carry relay=true (else fRelayTxes=false and net_processing.cpp:4540 drops every pending inv for us) and the trickle gate released by a mocktime advance; wire_effect re-proves inv→getdata→tx (txid match) and direct-tx acceptance stands on P3-B3-2's/P3-A4-4D's live tests |
| merkleblock | in | merkleblock.h:127 CMerkleBlock: 80 B header + CPartialMerkleTree (u32 nTransactions + vHash vec<32 B> + packed flag bytes; merkleblock.h:90-99) | `MerkleBlock` (rl-spv/rl-p2p finality) | GETDATA INV_FILTERED_BLOCK serve :1654-1665 (Make :1665) | one | R/merkleblock-0.hex (filtered block 1), A4-4B mainnet vector (501 blocks, full 0..500 coverage) | **MATCH** — re-encodes byte-identical; live-verified by P3-A4-4B acceptance |
| filterload | out | CBloomFilter (bloom.h @458a069): varbytes data, u32 nHashFuncs, u32 nTweak, u8 nFlags; handler :2321 (NODE_BLOOM required) | `FilterLoad` (discovery.rs) | — | BIP36 | outbound only; accepted live (merkleblock followed) | **OK** outbound — effect (wire_effect): filter holding the coinbase element (nFlags 0 and 1) → filtered merkleblock marks exactly that tx (PMT ExtractMatches port; Raptoreum relays no vMatch, merkleblock.h:154); filter without it → no match. A4-4C/4D move the wire use to `cs.rs` |
| filteradd | out | varbytes item (≤520 B); NODE_BLOOM guard :2320-2326, handler :3769-3791 | `FilterAdd` | — | BIP36 | outbound only (used by A4-4B self-spends) | **OK** outbound — effect (wire_effect): filteradd(coinbase hash160) made the next filtered getdata match; full live acceptance in P3-A4-4D (filteradd_live.rs) |
| filterclear | out | empty | empty | — | one | outbound only | **OK** outbound — effect (wire_effect): after filterclear the filtered getdata no longer matches the coinbase |
| getmnlistd | out | receive: (baseBlockHash, blockHash); zero base = full list (simplifiedmns.cpp:200-207) | `GetMnListD` | — | one | exercised live (full-list request at tip) | **OK** outbound — effect (wire_effect): base=target=tip request → mnlistdiff echoes both hashes; reply decoded + re-encoded below |
| mnlistdiff | in | `evo/simplifiedmns.h:95` CSimplifiedMNListDiff: baseBlockHash 32 \| blockHash 32 \| cbTxMerkleTree (PMT) \| cbTx (CTransactionRef) \| deletedMNs vec<32 B> \| mnList vec<entry> \| [≥LLMQS_PROTO_VERSION: deletedQuorums vec<(u8,32 B)>, newQuorums vec<CFinalCommitment>] | `MnListDiff` (discovery.rs/finality.rs) | smartnode list-change broadcast (validationinterface.cpp:307) | with/without quorum section by protocol version | R/mnlistdiff-0.hex | **MATCH** — decodes under the command; re-encodes byte-identical |
| getsporks | out | receive: empty → node replies with all sporks | empty | smartnode-sync.cpp:165/:199 | one (0 B) | exercised live | **OK** outbound — effect (wire_effect): reply values equal the node's `spork show` RPC for every spork id (10016–10026); spork frames decoded below |
| spork | in | `spork.h:105` CSporkMessage: nSporkID u32 \| nValue i64 \| nTimeSigned i64 \| vchSig varbytes | `Spork` (spork.rs) | re-broadcast spork.cpp:167 and :206 (`CSporkMessage::Relay`); `getsporks` reply spork.cpp:173; `getdata` serve net_processing.cpp:1776 | one per spork (65 B sig → 86 B frames) | R/spork-0.hex, M/spork-0..5.hex (86 B each; id 10016 value = activation timestamp, 65 B sig) | **MATCH** — byte-exact re-encode; layout verified against CSporkMessage |
| clsig | in | `llmq/quorums_chainlocks.h:33` CChainLockSig: nHeight i32 \| blockHash 32 B \| sig 96 B (CBLSSignature) | `Clsig` (finality.rs) | net_processing.cpp:1862 (chainlock broadcast) | one | **not elicited** (chainlock broadcast for the mined block did not reach our socket within the 25 s drain; soft) | codec re-encodes byte-identically on any capture; the harness mines under chainlock each run (env `chainlock` field), so the wire form is exercised on-chain even when the frame isn't delivered to us |
| islock | in | `llmq/quorums_instantsend.h:21` CInstantSendLock: [nVersion u8 iff deterministic ∧ ≥ISDLOCK_PROTO_VERSION] \| inputs vec<COutPoint 36 B> \| txid 32 B \| [cycleHash 32 B iff deterministic] \| sig 96 B (CBLSLazySignature) | `IsLock` (finality.rs) | net_processing.cpp:1679 (Make(ISLOCK)); **in practice announces via inv items** INV_ISLOCK=30 / INV_ISDLOCK=31 (CLSIG=29) — an inv item is an unverified hash; GETDATA also serves the lock frames (`net_processing.cpp:1862`/:1870, `protocol.cpp:282-286`), so a wallet must getdata + verify the BLS signature (P3-A2-2 `chainlock/fetch.rs`; P3-W2 `wire_effect` proves the round trip) | legacy (nVersion=0 → byte+cycleHash omitted) and deterministic | R/inv-* carry ISDLOCK items in the final run (the double-spend race **did** fire — manifest `lock_inv_items` > 0); M/inv-* carry a CLSIG item | codec re-encodes byte-identically on any capture; the double-spend step routes its second spend through a non-faucet node RPC (faucet alone rejects it `-26 txn-mempool-conflict`) |
| isdlock | in | same struct, deterministic form (nVersion=1, ISDLOCK_PROTO_VERSION=70220 = our PROTOCOL_VERSION) | `IsLock::IsdLock` | quorums_instantsend.cpp (quorum recovery) | deterministic | R/ (when the quorum emits the deterministic variant) | same codec as islock; captured form re-encodes byte-identical |

## Commands nodes send that we treat as Unknown (and why that is safe)

Observed on our wire: `mnauth` (M/mnauth-0.hex, 128 B = 32 B proRegTxHash + 96 B BLS sig (signs the VERSION challenge),
CMNAuth::PushMNAUTH, sent by the smartnode on connect — net_processing.cpp:2595),
`sendcmpct` (M/sendcmpct-0.hex, 9 B = bool fAnnounce + u64 version; handler :2742-2753),
`senddsq` (M/senddsq-0.hex, 1 B = bool; handler :2756-2761 reads it). Not observed on our sockets but in the Core message list
(protocol.cpp:20-82, 62 total): `block`, `cmpctblock`, `getblocktxn`, `blocktxn`, `ix`, the DS
suite (`dsa dsi dsf dss dsc dssu dstx dsq`), `ssc`, `govsync govobj govobjvote`, the LLMQ suite
(`qsendrecsigs qfcommit qcontrib qcomplaint qjustify qpcommit qwatch qsigsesann qsigsinv qgetsigs
qbsigs qsigrec qsigshare qgetdata qdata`).

Safe because: `Command::Unknown` preserves the raw payload losslessly and we drop it without
replying (spec §10 polite-ignore); we advertise none of these features (services = NODE_BLOOM),
so a conforming Core peer never *requires* a reply; and none of them alter the chain state we
verify independently (headers, blocks via merkleblock, sporks, mnlistdiff, clsig, islock).
`wire_vectors.rs` asserts Unknown raw bytes round-trip exactly, so a future codec change cannot
silently corrupt them.

## Findings this card acted on

1. **`Reject` was wrong** (5-field form, i32 code — matched no Core send site). Fixed to Core's
   `varstr msg | u8 code | varstr reason | [32 B hash iff tx|block]`; verified against live
   rejects (duplicate-version; bad-format tx with hash) and re-encoded byte-identically.
   ERRATA appended.
2. **`getheaders`/`getblocks` leading u32** is not a bug: it occupies the locator's nVersion slot
   (Core consumes it there). Field is misnamed `start_height`; left in place (rl-spv uses the
   type). Recorded here per the card.
3. **tx relay shape**: Raptoreum announces new mempool txs via `inv` then serves the body on
   `getdata` — the capture test follows that; a raw `tx` frame is not how new mempool txs arrive.
4. **Trickle gate + relay flag under mocked clock**: unsolicited relay (addr, tx-inv) needs
   `nNextInvSend < GetAdjustedTime()` (net_processing.cpp:4523-4525); the harness mocktime must be
   advanced with the `fund`/`mine`/`mocktime` verbs — real-time sleeps do nothing. Runs 1–4 of this
   card never saw the funded-tx inv for two compounding reasons: the capture handshake sent
   relay=false (fRelayTxes=false → net_processing.cpp:4540 drops every pending inv for that peer;
   same mechanism as the P3-B3-2 echo-listener exception) AND the clock was frozen. The final
   capture run sends relay=true (emulating a post-filterload bloom client — the wallet's
   relay-false-until-filter policy is P3-B3-2's scope, untouched here) and bumps mocktime before
   funding. Final-run results: the funded-tx inv→getdata→`tx` flow **elicited** (manifest
   `tx_elicited`/`tx_frame_received` = true); the double-spend lock **arrived as ISDLOCK inv
   items** (manifest `lock_inv_items` > 0). `addr` and the dedicated `clsig`/`islock` frames
   were not delivered to our socket in this run — recorded in the table rows and manifest with
   the reasons above (soft by design).
5. **Quorum finality is announced on inv items AND fetchable via `getdata`** (corrected in
   P3-W2 — the original claim that Core has no GETDATA handler for these types was wrong):
   CLSIG=29 / ISLOCK=30 / ISDLOCK=31 appear inside `inv` frames (final run: 3 ISDLOCK items;
   mainnet corpus: 1 CLSIG item), but Core's GETDATA dispatch also serves the real lock frames
   — the inv→command map is `protocol.cpp:282-286` (MSG_CLSIG→CLSIG, MSG_ISLOCK→ISLOCK,
   MSG_ISDLOCK→ISDLOCK) and the handler pushes them (`net_processing.cpp:1862` CLSIG, `:1870`
   ISLOCK/ISDLOCK). An inv is an unverified hash from one peer: a wallet must `getdata` the
   lock and verify its BLS signature before treating it as finality, or any peer could fake
   finality. P3-A2-2 does exactly this on mainnet (`crates/rl-spv/src/chainlock/fetch.rs`),
   and P3-W2's `wire_effect` proves the round trip live (getdata an announced ISDLOCK/CLSIG
   hash → the real `isdlock`/`clsig` frame comes back; corpus `R/isdlock-0.hex`,
   `R/clsig-0.hex`). rl-p2p models all three in `InvType` (discovery.rs:71-74);
   `wire_vectors` accepts any modelled type and fails on `Undefined`/`Unknown`.
