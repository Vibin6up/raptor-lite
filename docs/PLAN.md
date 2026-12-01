# Raptor Lite — Architecture & Build Plan

**A fast, light, self-verifying desktop wallet for Raptoreum (RTM).** Rust core, Slint UI, built by two
local Qwen3.8-27B workers (one per RTX 3090) orchestrated by Hermes kanban.

| | |
|---|---|
| Plan version | 1.1 — 2026-10-26: mainnet produces no ChainLocks or InstantSend locks, so finality = 6 PoW-verified confirmations (§1.4, §5.13) |
| Upstream analysed | `Raptor3um/raptoreum` branch `develop` @ `458a069` (committed 2026-10-25), protocol 70220 |
| Live mainnet probe | 2026-10-25: tip **1,458,817**; ElectrumX x1/x2 at tip. 2026-10-26: ChainLock + InstantSend sporks are on, but **neither is produced** (§1.4) |
| Repo | `/home/superinodez/src/raptor-lite` (WSL2 Ubuntu 24.04, ext4), branch `main` |
| Local origin | `/home/superinodez/git/raptor-lite.git` (bare) — workers push here; you push phases to GitHub |
| License | MIT; Slint used under its royalty-free license (attribution in About) |

**How to read this.** §0–§2 say why and what. §3 is the protocol reference workers implement against
(it gets split into `docs/spec/`). §4–§8 are the architecture. §9 is testing and the gates.
§10 is the operating manual for the two-GPU swarm. §11 is the phase-by-phase card plan.
Appendix A is the `AGENTS.md` every worker loads; Appendix B is the card template.

---

## 0. Decisions (settled in the design Q&A)

| Topic | Decision | What it implies |
|---|---|---|
| Client type | Light client (SPV). Never downloads or validates full blocks. | Seconds-to-minutes sync instead of days; trust anchored in checkpoints + verified GhostRider PoW + multi-peer tip agreement (+ ChainLocks if the network ever produces them again). |
| Trust model | **P2P first.** Talks to smartnodes/peers directly, verifies headers (GhostRider PoW, DGW), the smartnode list, and ChainLocks when the network produces them. ElectrumX is an **optional accelerator** whose answers are always proven against our own headers. | Wallet keeps working if x1/x2.raptoreum.com disappear. Full-history restore over P2P takes minutes; with Electrum, seconds. |
| Finality | **6 confirmations** (Core wallet's `RecommendedNumConfirmations`), on PoW-verified headers and a tip ≥ 3 peers agree on (§5.13). A verified *live* ChainLock finalizes at once. | Mainnet has produced no ChainLock since height 1,122,354 and no InstantSend locks (§1.4): payments are Pending until mined, Final ~12 min later. |
| Platforms | Desktop v1 (Linux, Windows; macOS via CI after the first GitHub push). Core API kept mobile-ready. | No desktop-only assumptions below `rl-gui`. Android/iOS later through Slint's mobile backends. |
| UI | **Slint 1.18** (native, all-Rust). | Less model training data than web stacks → cookbook + component kit + headless UI tests are mandatory (§7.5). |
| v1 RTM features | Send/receive, **Futures**, **Assets: hold & send**. InstantSend and ChainLocks are implemented (tested on regtest) and appear only when the network produces them. | Deferred: asset create/mint, smartnode tools, hardware wallets. |
| Migration | BIP39 seed restore on Core's path `m/44'/200'/…`, single WIF import, **`dumpwallet` file import**, **Core `wallet.dat` import** (owner's decision of 2026-12-01). | Importing further keys into an existing wallet (v1.1). |
| Privacy | Hardened bloom filters + optional **SOCKS5/Tor proxy**. | Embedded Tor (arti) is post-v1. |
| Outbound services | Fiat price, update check and IPFS asset previews **on by default**, each with a toggle; all routed through SOCKS5 when set. | Onboarding states plainly what is contacted. |
| Testing | Regtest (local `raptoreumd` with quorums) + read-only mainnet + **funded mainnet test wallet** (gated, capped). | Workers can reach a key holding real RTM → keep the balance small (§8.4). |
| Phase gate | **Green automated gates only** → you push to GitHub. | Gates replace human review, so they are strict and machine-enforced (§9). |
| Repo home | WSL ext4 `~/src/raptor-lite`. | Fast cargo/git for workers; Windows binaries are cross-built or built in CI. |
| Name | **Raptor Lite** | Crates `rl-*`, binaries `raptor-lite` (GUI) and `raptor-lite-cli`, data dir `RaptorLite`. |

---

## 1. Why a new wallet: analysis of Raptoreum Core

### 1.1 What Core is

- A **Dash 0.17-era fork** (protocol 70220, min peer 70219), ~243k lines of C++ excluding vendored libs.
  Qt5 Widgets GUI ~50k lines (`src/qt`), wallet ~22k lines (`src/wallet`).
- Consensus extras on top of Dash: **GhostRider** PoW (`src/hash_selection.cpp`, `src/cryptonote/`,
  `src/crypto/sph_*`), **Futures** (tx type 7, `src/future/`), **Assets** (types 8–10, `src/assets/`),
  smartnodes (Dash masternodes renamed, 1.8M RTM collateral), 5% founder payment, round voting for upgrades.
- Dash machinery kept: deterministic smartnode list (DIP3/DIP4), LLMQs, **ChainLocks**, deterministic
  **InstantSend locks** (`isdlock`), sporks, governance, CoinJoin.
- Development is active again: `develop` gained about 20 commits since Aug 2026 (assets, LLMQ off-by-one,
  test framework revival, GCC 15 build), and today's commit (#496) fixed a typo that **had silently
  disabled `assumevalid` on mainnet**.

### 1.2 Why it feels clunky (root causes, not cosmetics)

| Symptom users feel | Root cause in the code/docs |
|---|---|
| First sync takes **days**; the official guide's answer is "download a bootstrap tarball" (`learn-raptoreum/docs/handbook/wallets/core/bootstraps.md`). | It is a full node: 1.46M blocks, every header's GhostRider PoW (deliberately CPU/memory-heavy), the full UTXO set, the smartnode list, LLMQ DKG state and the asset DB, all rebuilt locally. Until #496 every historical signature was re-verified too. |
| "Assertion failed: oldDmn != nullptr" → **reindex** (top item in the official troubleshooting page). | Heavy local derived state (evo DB) that can desync from the block DB. |
| GBs of disk (`m_assumed_blockchain_size = 7`), high RAM, long shutdowns. | Full-node storage model. |
| UI freezes, dated look, asset dialogs still getting basic fixes (#440, #455, #458 in Aug–Sep 2026). | Bitcoin-era Qt Widgets with features bolted on; `cs_main` lock contention between validation and GUI. |
| Fragile peer bootstrap. | `chainparamsseeds.h` fixed-seed arrays are **empty**; one DNS seed (`lbdn.raptoreum.com`, returned **one** address in the probe) + one hardcoded IP. |

None of this is a bug in the sense of "wrong" — a full node *must* do this work. The wallet user just
shouldn't have to.

### 1.3 Keep vs drop

**Keep (bit-exact):** P2P protocol, tx/header serialization, signature hashing, HD derivation path,
address formats, Futures/asset transaction formats and wallet-relevant consensus rules.

**Drop:** block validation, UTXO set, mining, smartnode hosting, governance, CoinJoin mixing,
RPC server, Berkeley-DB wallets, Qt.

| | Raptoreum Core | Raptor Lite target (soft, §2.3) |
|---|---|---|
| Disk | 7 GB+ chain + indexes | < 60 MB steady state |
| New wallet usable | hours–days (or bootstrap download) | < 15 s |
| Restore from seed | full sync first | < 60 s with a birthday; < 10 min full history over P2P; < 30 s with Electrum |
| RAM | 1–2 GB | < 150 MB |

### 1.4 Ecosystem we can lean on

- **Every smartnode must serve BIP37 bloom filters** (`init.cpp`: "Smartnode must have bloom filters
  enabled"). The probed DNS-seed node advertised `NODE_NETWORK | NODE_BLOOM | NODE_NETWORK_LIMITED`.
  → BIP37 SPV works network-wide, and the smartnode list is a large, collateral-backed peer pool.
- **ChainLocks and InstantSend are switched on but not produced.** Sporks 19 and 2 have been on since
  2024-05-13 and 2024-11-08, but (checked 2026-10-26) the newest ChainLock any node holds is at height
  **1,122,354** (~July 2025), and ElectrumX reports `instantlock=False`, `instantlock_internal=False` and
  `chainlock=False` on every recent ordinary tx checked (12 txs at 15–54 confirmations; 130 type-0 txs in
  the last 400 blocks). A 5-minute P2P listen saw no `isdlock` or new `clsig` announcements. Quorum
  commitments (type 6, ~0.7 per block) are still mined: the LLMQ machinery runs but does not sign.
  Raptor Lite therefore cannot rely on either; finality comes from confirmations (§5.13).
- **BIP157/158 is not served.** `src/index/blockfilterindex.cpp` exists in-tree but isn't wired to P2P —
  a cheap upstream PR later (§12).
- **Official ElectrumX** (fork `Raptor3um/electrumx-RTM`, ElectrumX 1.16, protocol 1.4) live at
  `x1/x2.raptoreum.com` ports 50001 TCP / 50002 TLS / 50004 WSS. Last code change 2024-09 ("temp fix for
  raptoreum assets transactions") → use as accelerator/oracle only.
- **`contrib/ghostrider-py`** (added 2026-09) compiles Core's *own* GhostRider sources into a Python
  module — our golden-vector oracle, and the model for our Rust binding.
- **Functional test framework works again** (`[1/9]…[9/9]` commits): `RaptoreumTestFramework` can start
  smartnodes, mine quorums, and wait for ChainLocks/IS locks on regtest (test-only LLMQ types, #473).
- **`dashpay/rust-dashcore`** (CC0) and **`dashpay/base-sdk` `dash-pkc`** (MIT; legacy "chia" BLS scheme over
  `blst`) are references we borrow from. We do **not** fork rust-dashcore: its SPV is built on BIP157, and
  Dash's tx type numbers 8/9 (AssetLock/Unlock) collide with Raptoreum's NewAsset/UpdateAsset.

---

## 2. Product definition

### 2.1 Goals, in priority order

1. **Never lose or misreport funds.** Correctness beats speed beats features.
2. **Verify, don't trust.** Every fact shown to the user is proven against our header chain or marked unverified.
3. **Instant feel.** The UI never blocks; cached state renders in < 1 s; sync is visible but never in the way.
4. **Simple and beautiful.** Three primary actions (Send, Receive, Activity); RTM concepts explained in place.
5. **Small.** Small binary, small disk, few dependencies.

### 2.2 Non-goals for v1

Full validation, mining, hosting a smartnode, governance votes, CoinJoin, asset creation/minting,
smartnode registration (ProTx), hardware wallets, mobile builds, multisig/P2SH receive, PSBT.

### 2.3 Targets (timings are soft: measured and reported, never a pass/fail goal)

**Soft targets, 11-16 (Michael):** every timing below is a soft target. We strive for it, measure it, and
report what testing actually gets; missed targets are revisited once v1 runs fully. No card, test or gate
fails on a timing, and no status (synced, final, confirmed) is ever reported before it is true to make a
number. A speed-up that breaks anything is dropped. Correctness checks and hang guards (a run that never
finishes) still fail. `cargo xtask bench --check` reports the timing rows and checks only the RAM and disk
rows (P6-E6).

| Metric | Target | Measured how |
|---|---|---|
| Cold start → UI interactive (warm DB) | < 1.0 s | `gui_bench`: process start → first Home frame, warm wallet with 5,000 rows (P5-T3; recorded) |
| New wallet → first receive address | < 2 s | CLI timing (recorded) |
| New wallet → synced (50 Mbit) | < 15 s | mainnet-ro suite (recorded; see note) |
| Restore, birthday < 1 year | < 60 s | mainnet-ro suite (watch set, §9.4; recorded) |
| Restore, full history, P2P only | < 10 min | mainnet-ro (nightly profile; recorded) |
| Restore, full history, Electrum on | < 30 s | mainnet-ro suite (recorded; see note) |
| RAM steady state | < 150 MB RSS | bench harness; the GUI: `gui_bench` RSS after 10 s idle (a restore's peak is reported, not budgeted) |
| Disk steady state | < 60 MB (≈ 120 MB transient during full-history restore) | bench harness |
| UI thread stalls | none > 16 ms | `gui_bench`: longest frame while scrolling 5,000 Activity rows (recorded) |
| Idle CPU when synced | < 1 % | bench harness (recorded) |

**Binary size, 11-15 (Michael):** v1 has no binary-size budget. The old "< 25 MB" row was a
guess made while drafting this plan, never a requirement, so nothing tests for it. P6 works on speed;
app size is for later. `xtask dist` prints the stripped size for information only.

**Sync target, 11-07 (Michael):** the mainnet-ro suite records new-wallet sync
time against 15 s but doesn't fail on it. The same binary measured 6.2-9.4 s
in reviewed runs, then 56.9 s in gate attempt 5 while public peers were slow
(handshakes 24 s vs ~0.5 s). Peer and network conditions are outside the
client's control. Revisit at the end of v1.

**Fast restore, 11-07 (Michael):** gate attempt 8 failed at the suite's 90 s
hang guard (93.5 s). The restore measured 60-72 s in release runs and 47-93 s
in gates, so today it misses 30 s by design: about 28 s of Electrum requests
made one at a time, about 14 s while a second live pass waits on an
unreachable peer, and about 9 s waiting on sporks. The hang guard is now
180 s. The 30 s target stays as a soft target (recorded, also under --nightly,
11-16), and speed fixes followed the phase-4 tag.

---

## 3. Raptoreum protocol reference

This section is what workers implement. In Phase 0 it is split into `docs/spec/NN-*.md`, one file per
subsection, so a card only loads what it needs. **When this spec and Core (`develop@458a069`)
disagree, Core wins**; the worker records the difference in `docs/spec/ERRATA.md`.

### 3.1 Networks

| | mainnet | testnet (v4, 2024) | regtest |
|---|---|---|---|
| Magic (`pchMessageStart`) | `72 74 6d 2e` ("rtm.") | `74 72 74 6d` ("trtm") | `fc c1 b7 dc` |
| P2P port | 10226 | 10230 | 19899 |
| Genesis hash | `b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0` | `bbab22066081d3b466abd734de914e8092abf4e959bcd0fff978297c41591b23` | `485491468e03c8ac23dd38f70fc1cda9f98cbd0bf58945e2da6c94c2a2d8b044` |
| Genesis merkle root | `87a48bc22468acdd72ee540aab7c086a5bbcddc12b51c6ac925717a74c269453` (all three) | | |
| P2PKH version | 60 (`R…`) | 123 (`r…`) | 140 (`y…`) |
| P2SH version | 16 (`7…`) | 19 | 19 |
| WIF version | 128 | 239 | 239 |
| xpub / xprv | `0488B21E` / `0488ADE4` (Bitcoin `xpub`/`xprv`) | `043587CF` / `04358394` (`tpub`/`tprv`) | same as testnet |
| BIP44 coin type (Core default) | **200** | 10227 | 1 |
| ChainLock LLMQ | type 2 `LLMQ_400_60` → params `llmq_20_60` | type 2 | type 100 `LLMQ_5_60` (test quorum) |
| InstantSend LLMQ | type 1 `LLMQ_50_60` → params `llmq_3_60` | type 1 | type 100 |
| Spork address | `RWGvGpd3yJdnfh9ziyHNDEoHMJBvnZ23zK` | (read from chainparams) | test framework key |
| DNS seeds | `lbdn.raptoreum.com` (+ IP `51.89.21.112`) | `lbtn.raptoreum.com`, `47.151.9.131` | none |

> Testnet: there is an `ft/rip-testnet` branch upstream. **Do not depend on testnet.** Use regtest and mainnet.

Block time 120 s. Coinbase maturity 100 blocks. Smallest unit: 1 RTM = 100,000,000 sat.

### 3.2 Headers and proof of work

- 80-byte header: `nVersion i32 | hashPrevBlock 32 | hashMerkleRoot 32 | nTime u32 | nBits u32 | nNonce u32` (LE).
- **Block hash = SHA256d(header)** — cheap. This is the block ID and what `hashPrevBlock` links to.
- **PoW hash = GhostRider(header)**, seeded by `hashPrevBlock` (`CBlockHeader::ComputeHash` →
  `HashGR(BEGIN(nVersion), END(nNonce), hashPrevBlock)`). The algorithm order (15 core hashes in 3 groups
  of 5, plus 6 CryptoNight variants with scratchpads up to 2 MB) is chosen from nibbles of the previous
  block hash, so **an implementation can be right for some headers and wrong for others** — vectors
  must cover thousands of headers, not a handful.
- Valid PoW: `uint256_le(gr_hash) <= target(nBits)` and `target <= powLimit`, compact-encoding rules as
  in Bitcoin (`CheckProofOfWork`).
- Raptor Lite's GhostRider is a **binding over Core's own sources** (exactly like `contrib/ghostrider-py`
  compiles `src/hash_selection.cpp` + primitives), never a reimplementation.

### 3.3 Difficulty (`src/pow.cpp`)

`GetNextWorkRequired(pindexLast)`:
1. If `pindexLast.height < nMinimumDifficultyBlocks` → `powLimit`.
2. Else if `pindexLast.height + 1 < nPowDGWHeight` (mainnet 60) → Bitcoin-style retarget
   (`GetNextWorkRequiredBTC`, with min-difficulty rule only when `fPowAllowMinDifficultyBlocks`).
3. Else **Dark Gravity Wave v3** with `DGWBlocksAvg = 60`, target spacing 120 s.

The client starts sync `60` headers before a checkpoint so DGW always has its window. Full-history
restores apply rules 1–2 for the first 60 blocks.

### 3.4 Transactions and signature hashing

- Serialization: `int32 n32bitVersion = nVersion | (nType << 16)`, then `vin`, `vout`, `nLockTime`, then
  **if `nVersion == 3 && nType != 0`: `vExtraPayload` as var-bytes**. No SegWit. txid = SHA256d(serialization).
- **Sighash is legacy Bitcoin (no FORKID) but includes `vExtraPayload` for v3 special txs**
  (`src/script/interpreter.cpp:1371–1386`). Flags ALL/NONE/SINGLE/ANYONECANPAY. Policy requires low-S,
  strict DER, minimal data, CLEANSTACK, NULLFAIL; DIP0020 opcodes enabled.
- Message-signing magic (spork signatures, sign/verify message): **`"DarkCoin Signed Message:\n"`**.

| nType | Name | Wallet relevance (v1) |
|---|---|---|
| 0 | Normal | send/receive |
| 1–4 | ProRegTx / ProUpServTx / ProUpRegTx / ProUpRevTx | decode only (display); bloom matches ProTx fields |
| 5 | Coinbase (`CbTx` v2: `nVersion u16, nHeight i32, merkleRootMNList, merkleRootQuorums`) | SML/quorum proofs |
| 6 | Quorum commitment | decode only |
| 7 | **Future** (`CFutureTx`) | build + receive + display (§3.5) |
| 8 | **NewAsset** (`CNewAssetTx`) | read metadata (name, decimals, unique flag) |
| 9 | UpdateAsset | read metadata changes |
| 10 | MintAsset | recognise |

### 3.5 Futures (type 7)

`CFutureTx` serialization order: `nVersion u16 (=1), maturity i32, lockTime i32, lockOutputIndex u16,
fee u16, updatableByDestination bool, exChainType u16, externalPayoutScript (script), externalTxid uint256,
externalConfirmations u16, inputsHash uint256`.

- `inputsHash` = SHA256d over every `vin[i].prevout` serialized in order (`CalcTxInputsHash`).
- The output at `lockOutputIndex` is locked. It becomes spendable when **either** trigger fires
  (`validateFutureCoin`, `src/consensus/tx_verify.cpp`):
  - `maturity >= 0 && spendHeight - confirmedHeight >= maturity`, or
  - `lockTime >= 0 && adjustedNow - confirmedBlockTime >= lockTime` (seconds).
  `-1` disables a trigger.
- `fee` must equal **spork 22's futures fee** (whole RTM) when spork 22 is active; the transaction's input
  − output difference must cover `fee * COIN` **plus** the normal miner fee
  (`checkSpecialTxFee`: `nFeeTotal -= specialTxFee`). Confirm exact accounting with a regtest vector in P4.
- Live value 2026-10-25: spork 22 = 25700 = `0x6464` → **futures fee 100 RTM, asset fee 100 RTM**.

### 3.6 Assets (types 8–10 + transfer outputs)

- **Asset ID = txid (hex) of the creating NewAsset transaction.**
- A transfer output is a normal 25-byte P2PKH script followed by
  `OP_ASSET_ID (0xbc) <push: 'r' 't' 'm' || CAssetTransfer> OP_DROP`.
  `CAssetTransfer` = `assetId (string) | isUnique (bool) | [uniqueId u64 if isUnique] | nAmount i64`.
- Detection must replicate `CScript::IsAssetScript` exactly: `size > 31`, byte[25] == `0xbc`, and the
  `rtm` marker at index 27 (short push) **or** 28 (`size >= 105`, PUSHDATA1).
- Consensus rules a sender must satisfy (`checkOutput`, `checkAssetsOutputs`):
  - asset outputs carry **0 RTM** (`nValue == 0`);
  - per asset ID, sum(inputs) == sum(outputs);
  - unique-ID ranges `[uniqueId, uniqueId + nAmount/COIN)` in inputs must reappear exactly in outputs;
  - `nAmount % 10^(8 - decimalPoint) == 0`, `decimalPoint <= 8` (`validateAmount`) → **sending needs the
    asset's metadata**, not just the transfer data.
- Bloom: `bloom.cpp` has no special-case for types 8–10 (it logs "Unknown special transaction type") but
  output-script and outpoint matching still applies, so transfers *to us* are found. The creating
  transaction of a foreign asset is **not** found by our filter → metadata resolver (§6.8).

### 3.7 Sporks

- `getsporks` → peers send `spork` messages: `nSporkID i32, nValue i64, nTimeSigned i64, vchSig`.
- Mainnet/regtest signature: compact-signature over the Bitcoin-style message hash of
  `to_string(id) + to_string(value) + to_string(time)` with magic `"DarkCoin Signed Message:\n"`;
  recover the pubkey, `hash160` must equal the spork address. (Testnet uses `VerifyHash` over
  `SHA256d(id, value, time)`.)
- A spork is active when `nValue < adjustedNow` (strict, `CSporkManager::IsSporkActive`). Value-carrying
  sporks like 22 pass the same test (25700 is a tiny "timestamp") and carry their data in the value.
- IDs: 10001 INSTANTSEND_ENABLED, 10002 IS_BLOCK_FILTERING, 10016 QUORUM_DKG, 10018 CHAINLOCKS_ENABLED,
  10021 SPECIAL_TX_FEE (spork 22), 10023 QUORUM_ALL_CONNECTED, 10025 QUORUM_POSE.
- Spork 22 decode: futures fee = `value & 0xff`; asset fee = `(value >> 8) & 0xff` (whole RTM).

### 3.8 Smartnode list (DIP4)

- `getmnlistd(baseBlockHash, blockHash)` → `mnlistdiff`: `baseBlockHash, blockHash, cbTxMerkleTree (partial
  merkle tree), cbTx, deletedMNs[], mnList[] (SML entries), deletedQuorums[(llmqType u8, quorumHash)],
  newQuorums[CFinalCommitment]`. `baseBlockHash = 0` gives the full list.
- Verify in this order:
  1. `cbTxMerkleTree` proves `cbTx` is in block `blockHash` (merkle root == our header's `hashMerkleRoot`).
  2. Apply diff to the stored list; SML merkle root (entries sorted by `proRegTxHash`, leaf = SHA256d of
     the serialized SML entry) == `cbTx.merkleRootMNList`.
  3. Active quorum set root (leaves = SHA256d of each serialized active `CFinalCommitment`, sorted) ==
     `cbTx.merkleRootQuorums` (Core: `CalcCbTxMerkleRootQuorums`).
- **Ordering gotcha:** every "sorted" / "lowest" on a 256-bit value in Core uses `base_blob::Compare` =
  **`memcmp` over the raw stored bytes** (byte 0 first), *not* numeric order of the reversed hex string.
  This applies to the SML sort, the quorum-root sort and quorum selection scores (§3.9).
- Quorum public keys (48-byte BLS G1, legacy serialization) come from `newQuorums[].quorumPublicKey`.

### 3.9 LLMQ signing, ChainLocks and InstantSend

LLMQ types (`src/llmq/quorums_parameters.h`):

| Type ID | Name | Mainnet params | size / threshold | DKG interval | Active signing quorums |
|---|---|---|---|---|---|
| 1 | `LLMQ_50_60` (InstantSend) | `llmq_3_60` | **3 / 2** | 30 blocks | 2 |
| 2 | `LLMQ_400_60` (ChainLocks) | `llmq_20_60` | **20 / 12** (min size 15) | 360 blocks | 4 |
| 3 | `LLMQ_400_85` | `llmq_20_85` | not used by the wallet | | |
| 4 | `LLMQ_100_67` (platform) | `llmq_100_67_mainnet` | not used by the wallet | | |
| 100 | `LLMQ_5_60` (regtest CL + IS) | `llmq_test` | 3 / 2 | 30 | 2 |
| 101 | `LLMQ_TEST_V17` | | 3 / 2 | | |

> Mainnet quorums are far smaller than Dash's (12-of-20 for ChainLocks, **2-of-3 for InstantSend**).
> The UI therefore calls an IS lock "Instant", never "Final" (§6.3).
>
> **Mainnet status 2026-10-26:** no ChainLock since height 1,122,354 and no InstantSend locks at all
> (§1.4). Everything in this section is still implemented, tested on regtest, and used on mainnet only
> while the network actually produces it (live-mode detection, §5.7).

- **Mainnet status (verified 2026-10-26):** mainnet produces no current finality
  messages — the newest ChainLock is at height 1,122,354 (~July 2025) and ElectrumX
  reports `instantlock`/`chainlock` false on every recent tx, although sporks 2/19
  are on; the base-0 capture holds only four type-2 (ChainLock) quorum commitments
  chain-wide. CL/IS live-mode detection (§5.5/§5.13): "live" only when the newest
  is within `CL_LIVE_WINDOW` (24) blocks of the tip — otherwise never wait or warn.
  Phase 0 vectors therefore carry exactly that one historical ChainLock; `isdlock`
  vectors are regtest-only.

Signing primitives (`quorums_signing.cpp`, `quorums_utils.cpp`):

- `signHash = SHA256d(llmqType u8 || quorumHash || requestId || msgHash)`.
- **Quorum selection** for a request at `signHeight` with `signOffset = 8`: take the
  `signingActiveQuorumCount` most recent quorums mined at or before height `signHeight − 8`; score each as
  `SHA256d(llmqType || quorumHash || requestId)`; the **lowest** score (raw-byte `memcmp` order, §3.8)
  signs.
- **ChainLock** (`clsig`: `nHeight i32, blockHash, sig[96]`): `requestId = SHA256d(ser_string("clsig") || nHeight)`,
  `msgHash = blockHash`, `signHeight = nHeight`.
- **InstantSend deterministic lock** (`isdlock`, needs protocol ≥ 70220): `nVersion u8 (=1), inputs[COutPoint],
  txid, cycleHash, sig[96]`. `requestId = SHA256d(ser_string("islock") || inputs)`, `msgHash = txid`.
  `cycleHash` = block hash at `quorumHeight = H − (H mod dkgInterval)`. If
  `height(cycleHash) + dkgInterval < tipHeight`, then `signHeight = height(cycleHash) + dkgInterval − 1`;
  otherwise use the current tip (`-1`).
- **BLS**: Dash **legacy scheme only** (`fLegacyDefault = true`): 48-byte G1 public keys, 96-byte G2
  signatures, legacy (chia) serialization and hash-to-curve. Rust backend: `dash-pkc` (`scheme_chia.rs`,
  `chia_h2c.rs` over `blst`) — proven in Phase 0 against the network's best mainnet ChainLock (height
  1,122,354, verified with the quorum set at its sign height) and live regtest ChainLocks.

### 3.10 P2P messages Raptor Lite uses

Framing: `magic[4] | command[12, NUL-padded] | length u32 | checksum = SHA256d(payload)[0..4] | payload`.

| Purpose | Messages |
|---|---|
| Session | `version` (send protocol 70220, services 0, `relay = false` until filter loaded), `verack`, `ping`/`pong`, `addr`, `getaddr`, `reject` |
| Headers | `getheaders` (≤ 2000 per reply), `headers`, `sendheaders` |
| Discovery | `filterload`, `filteradd`, `filterclear`, `getdata(MSG_FILTERED_BLOCK=3)`, `merkleblock`, `tx`, `inv`, `notfound`, `mempool` |
| Smartnodes/quorums | `getmnlistd`, `mnlistdiff` |
| Finality | `clsig` (inv type 29), `isdlock` (31), legacy `islock` (30, decode only) |
| Sporks | `getsporks`, `spork` (inv type 6) |
| Ignore politely | `sendcmpct`, `senddsq`, `ssc`, governance, CoinJoin, `qsendrecsigs`, DKG messages |

### 3.11 Bloom filters (BIP37)

Standard BIP37: MurmurHash3 with seed `nHashNum * 0xFBA4C795 + nTweak`, max 36,000 bytes, max 50 hash
functions, flags `BLOOM_UPDATE_NONE / ALL / P2PUBKEY_ONLY`. Raptor Lite uses `BLOOM_UPDATE_NONE` and inserts
its own outpoints (§5.8). Raptoreum's low throughput (≈5.4M txs over 1.35M blocks) makes **high
false-positive rates cheap**: a 2 % fp rate costs well under one extra tx per block.

### 3.12 Fees and policy

Min relay fee 1,000 sat/kB; dust relay fee 3,000 sat/kB; incremental relay 1,000 sat/kB; max standard
tx 100,000 bytes; Core wallet min fee 1,000 sat/kB. Futures and asset-creation special fees come from
spork 22 (§3.7).

### 3.13 HD wallets and dumps

- BIP39 (English list) → seed (PBKDF2-HMAC-SHA512, 2048 rounds, salt `"mnemonic" + passphrase`) → BIP32
  master → **`m/44'/<coin>'/<account>'/<change>/<index>`** with coin 200 on mainnet (`hdchain.cpp`).
- `dumpwallet` file (`src/wallet/rpcdump.cpp`) contains: header with best block height/time,
  `# mnemonic: …`, `# mnemonic passphrase: …`, `# HD seed: <hex>`, `# extended private masterkey: …`,
  per-account `# external chain counter: N` / `# internal chain counter: N`, then lines
  `<WIF> <ISO8601 time> label=…|reserve=1|change=1 # addr=…` and `<script hex> <time> script=1 # addr=…`.
  Key timestamps give the restore birthday; chain counters give the exact scan range.
- Payment URI scheme: `raptoreum:` (`src/qt/guiutil.cpp`), BIP21-style query (`amount`, `label`, `message`).

### 3.14 Peers and seeds

Peer sources, in order of preference: cached good peers → smartnode list service addresses (every
smartnode serves bloom) → curated seed list shipped in the binary (`xtask gen-seeds`) → DNS seed →
`getaddr` gossip. Never fewer than 2 distinct /16 networks among outbound peers.

### 3.15 Checkpoints in Core

`{5145, 64c9cc82…1d9b}, {35000, b4fb191f…414f}, {61900, c146fc62…f25c}, {394273, 0dc274a2…dc04},
{1352257, 4cd8ad75…6c97}`; `nMinimumChainWork` at 1352257 = `0x…1995158ec834f2`. Raptor Lite embeds its own
denser table (every 10,000 blocks, §5.4) and checks it contains all of Core's.

---

## 4. Architecture

### 4.1 Shape

```
                 ┌──────────────────────── rl-gui (Slint) ─────┐   ┌──── rl-cli ────┐
                 │  views (.slint)  ←→  view-models (Rust)      │   │ clap, --json   │
                 └──────────────────────────┬──────────────────┘   └───────┬────────┘
                                            │  rl-core API (commands, events, queries)
   ┌────────────────────────────────────────┴───────────────────────────────┴──────┐
   │ rl-core: runtime owner, config, event bus, SyncCoordinator, WalletService     │
   └───┬─────────────┬──────────────┬──────────────┬──────────────┬────────────────┘
       │             │              │              │              │
   rl-spv        rl-wallet      rl-electrum    rl-services     rl-store
   headers, DGW  keys, ledger,  optional       price, update,  wallet.sqlite,
   PoW policy,   coin select,   accelerator,   IPFS (SOCKS5)   secret vault
   SML, CL, IS,  tx builder,    verified vs                    (Argon2id +
   sporks, bloom futures,assets our headers                    XChaCha20-Poly1305)
       │
   rl-p2p  (tokio, framing, peers, SOCKS5)        rl-ghostrider (FFI → Core C/C++)
       │                                          rl-bls (legacy BLS verify)
   rl-primitives (encoding, hashes, header, tx, script, address, network params) ← everyone
```

### 4.2 Crates and owners

| Crate | Responsibility | Lane / builder |
|---|---|---|
| `rl-primitives` | Consensus encoding (varint, `Encodable`/`Decodable`), `Hash256` (reversed display), sha256d/hash160, header, block, merkle + `PartialMerkleTree`, tx + special payloads, script, asset transfer, address/WIF, network params, `raptoreum:` URI. **No I/O.** | shared: `encoding`, `hash`, `network` frozen in P0; `block`, `merkle`, `special` → A; `tx`, `script`, `address`, `sighash` → B |
| `rl-ghostrider` | `build.rs` compiles Core's GhostRider sources (mirroring `contrib/ghostrider-py/setup.py`) + C shim; `pub fn pow_hash(header: &[u8; 80]) -> Hash256`. The only crate with `unsafe` (FFI). | A |
| `rl-bls` | `verify_legacy(pk48, msg32, sig96) -> bool` over `dash-pkc`; FFI fallback to Core's `src/dashbls` only if Phase 0 says so. | A |
| `rl-p2p` | Message codec, peer connection state machine, `PeerManager` (slots, diversity, scoring, bans, address book), SOCKS5. | A |
| `rl-spv` | Header store (`headers.dat`) + `chain.sqlite`, checkpoints, `HeaderChain`, DGW, PoW policy, SML + quorums, ChainLock/IS verification, sporks, bloom scanner, mempool watcher. | A |
| `rl-electrum` | Electrum protocol 1.4 client (TCP/TLS), scripthash history, tx + merkle proofs, header checkpoint proofs; every result verified before use. | A |
| `rl-store` | `wallet.sqlite` schema + migrations, secret vault, backups. | B |
| `rl-wallet` | Keychain (BIP39/32/44), gap limit, watch-only, imports, ledger/state machine, balances, coin selection, tx builder/signer, futures, assets. | B |
| `rl-services` | Fiat price, update check, IPFS preview fetcher; one HTTP client honouring SOCKS5 and toggles. | B |
| `rl-core` | The API boundary for CLI/GUI/future mobile FFI. Owns the tokio runtime, wires spv ↔ wallet, emits events. | B (contract frozen in P0) |
| `rl-cli` | `raptor-lite-cli` — every feature scriptable, `--json` output; the workers' main test surface. | B |
| `rl-gui` | `raptor-lite` — Slint views + Rust view-models. | B (kit, home/receive/settings) + A (shell, onboarding, send, assets) in P5 |
| `xtask` | Gates, vectors, regtest control, checkpoint/seed generation, bench, dist, upstream watch. | B |

### 4.3 Layering (enforced by `cargo xtask deps-check`)

```
rl-primitives ← rl-ghostrider, rl-bls ← rl-p2p ← rl-spv ← rl-electrum
rl-primitives ← rl-store ← rl-wallet
rl-spv, rl-wallet, rl-electrum, rl-services, rl-store ← rl-core ← rl-cli, rl-gui
```

- `rl-wallet` never depends on `rl-p2p`/`rl-spv`; it consumes `RelevantTx`/`ChainEvent` values defined in
  `rl-primitives::events` (frozen in P0). This keeps both lanes buildable in parallel.
- `rl-gui` and `rl-cli` depend **only** on `rl-core` (+ `slint`/`clap`).
- Chain state (`chain/`) is a disposable cache; wallet state (`wallets/*.sqlite`) is precious. Deleting
  `chain/` must always be safe.

### 4.4 Dependencies (pinned in `deps-allowlist.toml`; anything else needs a card that says so)

Versions verified on crates.io 2026-10-25: `tokio 1.54`, `tokio-socks 0.5.3`, `bitcoin 0.32` (**only**
`bip32`, `secp256k1`, `hashes`, `base58` modules — clippy `disallowed-types` bans its tx/block/address/
network types), `bip39 3.0`, `dash-pkc =0.2.0-beta` (feature `bls`, `portable`; pinned exactly, vendored
copy if it disappears), `rusqlite 0.41` (`bundled`), `argon2 0.6`, `chacha20poly1305 0.11`, `zeroize 1.9`,
`thiserror 2`, `tracing 0.1`, `serde 1`, `reqwest 0.13` (rustls + socks), `slint =1.18.1`, `slint-build`,
`i-slint-backend-testing =1.18.1` (dev), `qrcode 0.14`, `png 0.18` (ui-shots), `image 0.25` (no default features; png, jpeg, webp, gif;
IPFS previews), `arboard 3.7` (no default features; Receive's Copy), `toml 1.1` (`gui.toml`) — these four
already come in through Slint, as does its `renderer-software` feature (P5 S0) —, `directories 6`, `cc 1.10`, `proptest 1.12`,
`insta 1.49`, `cargo-fuzz 0.13` (tool). To be pinned in P0 at the then-current release: `rayon`, `ruint`
(U256 for targets/chainwork), `rand`, `clap`, `assert_cmd`, `tokio-rustls`, `serde_json`, `tracing-subscriber`.

### 4.5 Threads and runtime

- `rl-core` runs the live side through `LiveDriver` (P5-A0) on plain threads it owns: the startup sequence
  (§5.2) and the 5 s pump. `rl-spv`'s `LiveNet` blocks a private tokio runtime of its own, so `spv_*` never
  runs inside tokio. A separate small tokio runtime drives `Core`'s `async` methods.
- GhostRider verification runs on a dedicated `rayon` pool sized `max(1, cores − 2)`, low priority,
  cancellable; it never blocks networking.
- The Slint event loop owns the main thread. View-models receive events via
  `slint::invoke_from_event_loop`, throttled to ≤ 10 updates/s per stream. Commands go
  UI → `rl-core` through `CoreHandle`, which runs each call on that runtime, catches a panic as an error,
  and posts the result back with `invoke_from_event_loop`. Nothing heavy runs on the UI thread. Closing the
  window stops the driver (joins its threads) and shuts Core down within 5 s; a restore can be cancelled.

### 4.6 Storage layout

Data dir from `directories` (`RaptorLite`): Linux `~/.local/share/raptorlite/`, Windows
`%APPDATA%\RaptorLite\`, macOS `~/Library/Application Support/RaptorLite/`.

```
<data>/gui.toml            GUI settings: network, peers (+ Home pill), SOCKS5 (+ switch), Electrum, theme, auto-lock, explorer links
<data>/<network>/
  chain/headers.dat        80-byte records, index = height − store_base_height (mmap'd)
  chain/chain.sqlite       meta, checkpoints, chainlocks, SML snapshots, quorums, sporks, peers
  wallets/<name>.sqlite    accounts, addresses, txs, coins, labels, asset_meta, futures, settings, vault
  logs/raptor-lite.log     rotated; never contains secrets
  .lock                    empty; single-instance OS file lock (below)
```

One process per data folder (finding 012), enforced by a lock file: `Core::start` takes an exclusive OS lock on
`<data>/<network>/.lock` (GUI and CLI alike), a second process gets `CoreError::AlreadyRunning`, and the OS releases
the lock when the holder exits or crashes, so a leftover file never blocks a start.
While the wallet is open elsewhere (GUI or `rl-cli sync --follow`), the CLI's read-only commands (`balance`,
`history`, `assets`, `future list`, `status`, `peers`, `xpub`) still work: they open the wallet SQLite read-only
without the lock; every other command (`send`, `receive`, `sync`, restore, import, services, ...) refuses with the
already-running message (P6-V04-F1).

Header pruning: after a scan completes, keep headers from (latest checkpoint − 60) to tip plus headers of
blocks containing wallet txs (with their merkle proofs); older ranges can be re-fetched.

### 4.7 `rl-core` API contract (frozen in P0-06; changes need a contract-change card reviewed by both lanes)

```rust
pub struct Core { /* runtime, services */ }

impl Core {
    pub fn start(cfg: CoreConfig) -> Result<Core, CoreError>;
    pub async fn shutdown(self);
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Event>;
    pub fn snapshot(&self) -> Snapshot;                       // cheap, cached: balances, sync, tip, peers

    // wallet lifecycle
    pub async fn create_wallet(&self, req: CreateWallet) -> Result<WalletInfo, CoreError>;   // returns words once
    pub async fn restore_wallet(&self, req: RestoreWallet) -> Result<WalletInfo, CoreError>; // words|xpub|dumpwallet|wif
    pub async fn unlock(&self, password: SecretString) -> Result<(), CoreError>;
    pub async fn lock(&self);

    // queries
    pub async fn history(&self, q: HistoryQuery) -> Vec<TxSummary>;
    pub async fn tx_detail(&self, txid: Txid) -> Result<Option<TxDetail>, CoreError>; // P6-X24, below
    pub async fn assets(&self) -> Vec<AssetBalance>;
    pub async fn futures(&self) -> Vec<FutureLock>;
    pub async fn receive_address(&self, label: Option<String>) -> Address;

    // spending: build → review → confirm
    pub async fn draft_send(&self, req: SendRequest) -> Result<Draft, CoreError>;            // RTM, optional future
    pub async fn draft_asset_send(&self, req: AssetSendRequest) -> Result<Draft, CoreError>;
    pub async fn confirm(&self, draft: DraftId, password: SecretString) -> Result<Txid, CoreError>;

    // settings
    pub async fn set_settings(&self, s: Settings) -> Result<(), CoreError>;

    // phase 5 (P5-C1): what the GUI needs
    pub async fn set_label(&self, address: Address, label: Option<String>) -> Result<(), CoreError>;
    pub async fn address_book(&self) -> Vec<(Address, String)>;
    pub async fn check_words(&self, words: &str) -> Result<(), WordError>;          // position / count / checksum
    pub async fn export_words(&self, password: SecretString) -> Result<Zeroizing<Vec<String>>, CoreError>;
    pub async fn change_password(&self, old: SecretString, new: SecretString) -> Result<(), CoreError>;
}

// phase 5 (P5-A0): the live side, shared by rl-cli and rl-gui
pub struct LiveDriver { /* startup + pump threads, stop flag */ }
impl LiveDriver {
    pub fn start(cfg: CoreConfig, connect: Option<Vec<(String, u16)>>) -> Result<(Core, LiveDriver), CoreError>;
    pub fn spawn_startup(&self);                  // plain thread: §5.2 sequence, 5 s retry, stop flag
    pub fn spawn_pump(&self, every: Duration);    // plain thread: steady rounds
    pub fn restart(self, core: Core, cfg: CoreConfig) -> Result<(Core, LiveDriver), CoreError>;
    pub fn stop(self, core: Core);                // joins (5 s bound), then shutdown
}

pub enum Event {
    Sync(SyncProgress),                  // phase, height, target, peers, eta
    Tip { height: u32, hash: BlockHash, chainlocked: bool },
    TxChanged(TxSummary),
    BalanceChanged(Balances),
    PeersChanged(PeerSummary),
    Warning(CoreWarning),                // e.g. "only 1 peer", "Electrum disagreed with P2P"
}
```

`Draft` carries inputs, outputs, `miner_fee`, `special_fee` (futures), size, and warnings; nothing is
broadcast without `confirm`. The same API is what a future `uniffi` mobile binding wraps.
`RestoreWallet` carries `birthday: Option<i64>` (Unix seconds; `None` = full history). `SendRequest.amount` is
`SendAmount::{Sats(u64), Max}`; Core sizes Max. The constants `FINALITY_DEPTH` (6) and `FEE_PRESETS_SAT_PER_VB`
([1, 2] — Minimum, Priority; P6-V06) are exported so the GUI copies no wallet numbers (P5-C1), with the fee
limits `FEE_RATE_MIN_SAT_PER_VB` / `FEE_RATE_MAX_SAT_PER_VB` and `DUST_SATS` (P6-V06, finding 068 item 2).

**v1 additions (Michael 11-22, fable-findings-v1).** Card P6-V00 adds every new v1 `CoreError` variant at once,
each with a plain-words message: `WeakPassword(PasswordProblem)` (064; `PasswordProblem` = `Empty`,
`AllWhitespace`, `TooShort` (< 12), `TooLong` (> 256), `NoUpper`, `NoLower`, `NoDigit`, `NoSpecial`, `Common`,
`ContainsWalletName`), `AlreadyRunning` (012), `TxTooLarge { coins }` (026), `FeeTooLow` (004),
`UniqueIdsNotHeld { ids }` (027), `SecondFactorRequired`, `SecondFactorWrong`, `SecondFactorWait { seconds }` and
`ClockOff` (066), `SpendingWindowClosed` (011) and `WalletFileChanged` (047). The additive Core calls to come, one
card each: the receive address list (015), encrypted backup (065A), input consolidation (039), two-step unlock
(066) with the spending window (011), and the single-instance lock (012).

**`tx_detail` returns a typed error (P6-X24, from the P6-X23 review; frozen-API change).** It returned
`Option<TxDetail>` and panicked on a stored row that no longer reads (an undecodable tx body, a database or
ledger error), which broke AGENTS rule 5 (no panic on disk data). It now returns
`Result<Option<TxDetail>, CoreError>`: no wallet is still `Ok(None)`, and a ledger error is passed up typed. The
CSV export fails with that error through its normal error path; the transaction detail screen shows it as "not
found", as it shows any failed fetch.

**The lock and the spending window (P6-V17a; finding 011; Michael 11-22).** Additive: no existing signature
changes.

```rust
    pub fn lock_status(&self) -> LockStatus;   // exists, unlocked, second_factor, reset_kind, code_wait_secs,
                                               // ask_again, spend_secs_left, second_factor_reset
    pub async fn open_spending_window(&self, proof: SpendProof) -> Result<LockStatus, CoreError>;  // Password | Code
    pub async fn confirm_unlocked(&self, draft: DraftId) -> Result<Txid, CoreError>;
    pub async fn set_ask_again(&self, on: bool, password: SecretString, code: Option<SecretString>)
        -> Result<LockStatus, CoreError>;
```

- **Sending needs an open spending window of 5 minutes** (`SPEND_WINDOW_SECS`). Two-step unlock on: a current
  authenticator code opens it, no password. Off: the password opens it. A successful unlock, create or restore
  opens it too (it presents that proof; one constant, `UNLOCK_OPENS_WINDOW`). Inside the window a send needs
  nothing more. The window has its own timer on both clocks (so sleep ends it); sends, activity and navigation
  never extend it; it closes after 5 minutes, on every lock, and when the switch below changes.
- **"Ask again before sending"** is on by default. Off = no window: an unlocked wallet sends until it locks.
  The switch is stored inside the vault, so the wallet file cannot be edited to flip it; either direction needs
  the password, and turning it off also needs the code when two-step unlock is on.
- **The confirm rule**, enforced in rl-core for the GUI, the CLI and consolidation alike (`confirm_unlocked`):
  unlocked, else `WalletLocked`; the draft known, else `UnknownDraft`; the switch off or the window open, else
  `SpendingWindowClosed` with the draft **kept**; then sign and broadcast. The window is checked once, before
  signing.
- **Changed behaviour, same signatures.** `confirm(draft, password)` still checks the password first and then
  applies the confirm rule: without two-step unlock it works as before (the password opens the window); with
  it on, the password alone neither unlocks a locked wallet (`SecondFactorRequired`) nor opens a window.
  `lock()` also closes the window and drops every draft, so a draft made before a lock is never confirmable
  after the next unlock.

**Two-step unlock (2FA) (P6-V17b; finding 066; Michael 11-22).** Additive again.

```rust
    pub async fn unlock_with_code(&self, password: SecretString, code: Option<SecretString>) -> Result<LockStatus, CoreError>;
    pub async fn export_words_with_code(&self, password: SecretString, code: Option<SecretString>)
        -> Result<Zeroizing<Vec<String>>, CoreError>;
    pub async fn change_password_with_code(&self, old: SecretString, new: SecretString, code: Option<SecretString>)
        -> Result<(), CoreError>;
    pub async fn begin_second_factor_setup(&self) -> Result<SecondFactorSetup, CoreError>;   // key, QR text, reset code
    pub async fn cancel_second_factor_setup(&self);
    pub async fn confirm_second_factor_setup(&self, password: SecretString, code: SecretString) -> Result<LockStatus, CoreError>;
    pub async fn disable_second_factor(&self, password: SecretString, code: SecretString) -> Result<LockStatus, CoreError>;
    pub async fn reset_second_factor_with_words(&self, password: SecretString, words: SecretString,
        passphrase: Option<SecretString>) -> Result<(), CoreError>;
    pub async fn reset_second_factor_with_code(&self, password: SecretString, reset_code: SecretString) -> Result<(), CoreError>;
```

- **What it is.** TOTP (RFC 6238: SHA-1, 6 digits, 30 s; the step before and after are accepted). A rule the app
  enforces after the password has opened the vault: it protects this app on this computer; a copy of the wallet
  file plus the password still opens the wallet. The GUI says so under the title, always.
- **When a code is asked.** At every unlock, and to open each spending window (the code alone). Always, even
  inside an open window: show words, change password, backup and export, turning "Ask again before sending"
  off, turning two-step unlock off. `unlock`, `export_words` and `change_password` keep their signatures and
  answer `SecondFactorRequired` on a wallet with it on.
- **Order of every check.** The password first (`WrongPassword` says nothing about the code); no code =
  `SecondFactorRequired`, no strike; a wait running = `SecondFactorWait`; then the code. A code works once, for
  every purpose (one saved last step). A right code that was already used is `SecondFactorWait` with the seconds
  to the next one and no strike. `SecondFactorWait` reads "Wait N seconds, then enter a new code."
- **Wrong codes** are counted on disk before the answer goes out: 4 free, then 30 s doubling to 15 minutes; a
  restart does not reset it.
- **`ClockOff`** only ever replaces `SecondFactorWrong`, after a code failed, and only when the newest stored
  block time points at the clock: the PC more than 2 minutes behind it, or more than 1 hour ahead of it while
  synced (a block's age is normal; there is no peer clock to compare with).
- **Setup** holds the new secret in memory only, for 5 minutes; the confirm call takes the password and a code
  and does the one vault write. Abandoned, locked or timed out: nothing was written.
- **Lost authenticator.** No list of recovery codes. A wallet with recovery words: the password and the words
  (plus the BIP39 passphrase) turn it off; the words must give the vault's own seed. A wallet made only from
  imported keys: setup shows one reset code (24 Base32 characters; only its hash is stored, in the vault), and
  the password plus that code turn it off. A reset does not unlock, counts failures like wrong codes, answers
  every failure with the same `SecondFactorWrong`, and is recorded in the vault
  (`LockStatus::second_factor_reset`) until two-step unlock is on again.
- `CoreRuntime::authorize(password, code)` is the one gate for later calls that hand out secrets (the encrypted
  backup, exports).

**Input consolidation (P6-V24a, finding 039, Michael 11-22; additive contract change).** Five calls and one event
arm; no new `CoreError` variant (the texts ride `Other`):

```rust
impl Core {
    pub async fn plan_consolidation(&self, threshold_sats: u64, destination: Option<Address>,
                                    fee_rate_sats_per_vb: Option<u32>) -> Result<ConsolidationPlan, CoreError>;
    pub async fn confirm_consolidation(&self, plan: PlanId, password: SecretString) -> Result<RunId, CoreError>;
    pub async fn confirm_consolidation_unlocked(&self, plan: PlanId) -> Result<RunId, CoreError>;
    pub async fn consolidation_status(&self) -> Option<ConsolidationStatus>;   // the running or the last run
    pub async fn stop_consolidation(&self) -> Result<(), CoreError>;           // idempotent
}
pub enum Event { /* … */ Consolidation(ConsolidationProgress) }                // on every state change
```

- `plan_consolidation` uses no key and signs nothing. `destination: None` = "Your first address" (receive index 0;
  a WIF-only wallet: its imported address); `Some` must be an own receive or imported address ("Unused address" =
  pass `current_receive_address()`). A non-empty plan (`id: Some`) is the one pending plan: a newer plan replaces
  it, the draft TTL (10 minutes) expires it, a lock drops it. An empty plan has `id: None` and `empty`
  (`NoCoins` / `OneCoin`). The plan reports coins, total in, total fee, the rounds (transactions, inputs, fee
  each), the result coins and the coins skipped as uneconomic, unconfirmed, left for the next run, or still
  under the threshold.
- `confirm_consolidation` follows the confirm rule of `confirm` (and `_unlocked` that of `confirm_unlocked`): a
  wrong password, a missing code or a closed window keeps the plan. It signs every transaction of round 1 (the
  only round a run sends) at once (§6.6) and returns the `RunId`; nothing is broadcast by the call itself.
- `ConsolidationProgress` counts the run's transactions (total, sent, confirmed, not accepted, not sent), the
  coins combined and unchanged, the round, the next block's estimated time while waiting, the end
  (`Completed`, `Stopped`, `Partial`, `Failed`) and `fee_too_low`. `ConsolidationStatus` adds each transaction
  (round, txid, inputs, fee, state `Queued` / `Sent` / `Confirmed` / `TimedOut` / `NotAccepted` / `NotSent`) and
  the last refusal text.
- `TxSummary.consolidation: bool` (P6-V27; additive) marks a history row with an input consolidation's shape:
  type 0, at least two inputs, every one a coin of this wallet, and exactly one output, paying this wallet (a
  tracked coin: a derived or an imported address). The queries read it from the transaction itself, so it
  survives restarts and restores, and it also marks a sweep or a hand-made self-combine, which is accurate. A
  1-input self-send is not one. Activity and Home title such a row "Input consolidation", over its label.

**Encrypted wallet-file backup and its restore (P6-V23, finding 065 A; Michael 11-22 and 11-24; additive contract
change).** Two calls, one result type and six `CoreError` variants, each with a plain-words message:
`BackupFileExists`, `BackupDamaged`, `BackupTooNew`, `WalletAlreadyHere` ("This wallet is already on this
computer."), `BackupOldFormat` (P6-X02, below) and `BackupInDataFolder` (P6-X29: "Choose a folder outside Raptor
Lite's data folder."; a backup target inside the data folder is refused before the password is checked, and
`rl-cli backup` exits `1`).

**Backup format version 2 (P6-X02, closing-review finding 201; Michael 11-24: "Fix in v1").** The first format's
only check was an unkeyed SHA-256, so an edited backup (other contacts, other settings) restored cleanly. The
backup file is now authenticated with a MAC keyed from the wallet password, over the whole file, and that MAC is
checked before anything in the file is trusted (§6.2, ADR-0005). A format version 1 file is refused with
`BackupOldFormat` ("This backup was made by an early test version of Raptor Lite and can't be restored. Open the
wallet in Raptor Lite and make a new backup."): no release wrote version 1, and reading it would keep the hole.

```rust
impl Core {
    pub async fn backup_wallet(&self, dest: PathBuf, password: SecretString, code: Option<SecretString>)
        -> Result<BackupInfo, CoreError>;                       // BackupInfo { bytes, wallet_name }
    pub async fn restore_backup(&self, src: PathBuf, name: String, password: SecretString)
        -> Result<WalletInfo, CoreError>;
}
```

- `backup_wallet` asks the password, and the code when two-step unlock is on, every time (also while unlocked
  and inside an open spending window), through `CoreRuntime::authorize`, with the errors of
  `export_words_with_code`. A `dest` that exists is `BackupFileExists`, checked first, so it costs no password
  check and no code. The file is the store's backup envelope (§6.2, ADR-0005). It is written new, never over a
  file: a temporary file in the same folder (owner-only `0600` on Unix from creation; on Windows it takes the
  folder's permissions), flushed, then moved in without replacing anything. On any error nothing stays at `dest`
  and no temporary file is left. A watch-only wallet can be backed up. No path goes into an error, a log line or
  an event.
- `restore_backup` checks, in order: the file is a regular file under the size cap, read bounded; the envelope,
  authenticated with the password before any byte is written and before the database image is opened (not a
  backup, changed or damaged: `BackupDamaged`; a newer format: `BackupTooNew`; format version 1:
  `BackupOldFormat`; a wrong password: `WrongPassword`, which a change to the KDF cost, salt or password check
  that still parses also reads as); the name; the wallet schema (newer than this build: `BackupTooNew`); the
  password also opens the backup's vault (`WrongPassword`; the code is not asked); the same account xpub as the
  wallet already here (`WalletAlreadyHere`); a taken name, and the one-wallet-per-folder rule. Then the wallet is
  placed as `wallets/<name>.sqlite` (the store's WAL-sidecar rule), opened with its migrations, and comes up
  **locked**: the normal unlock follows, with the code when two-step unlock is on. It syncs from its stored scan
  height, so the first scan covers only the blocks after the backup was made. On any refusal no wallet is left
  behind.

---

## 5. Sync and verification

### 5.1 Chain of trust

```
embedded checkpoint (in signed binary)
  └─► headers linked by SHA256d, nBits = DGW(prev 60), GhostRider PoW verified (§5.5)
        └─► best tip = most work, agreed by ≥ 3 peers on ≥ 2 /16 networks (§5.13)
              └─► merkleblock proof for our tx (PMT vs header merkle root)        ⇒ CONFIRMED (1+)
              └─► 6 confirmations, all headers PoW-verified                       ⇒ FINAL
        └─► coinbase CbTx proven in header (partial merkle tree)
              └─► merkleRootMNList / merkleRootQuorums  ─► quorum public keys
                    └─► recent ChainLock verified (12-of-20)  ⇒ FINAL at once   (only while CLs are live)
                    └─► isdlock on tx verified (2-of-3)       ⇒ INSTANT         (only while IS is live)
```

On mainnet today only the first branch exists (§1.4); the quorum branch is kept for regtest and for the
day the network resumes signing.

### 5.2 Startup sequence

1. Load config; open `chain.sqlite`, `headers.dat`, wallet DB. Render cached balances immediately.
2. Connect up to 8 outbound peers (§5.3). In parallel, if Electrum is enabled, connect one server.
3. Header sync to the best tip (§5.4); PoW policy runs behind it (§5.5).
4. **Best effort, after headers (Fable 017 D2):** `getmnlistd` from the last verified SML block to
   `tip − 8`; verify (§3.8); update quorum history.
5. `getsporks`; verify; cache.
6. Fetch the best ChainLock (a `mempool` request makes a node announce it) and verify it. If it is within
   `CL_LIVE_WINDOW` blocks of the tip, pin it; otherwise run in no-ChainLock mode (§5.7). A failure
   anywhere in 4–6 does NOT stop the sequence — steps 7–8 run regardless: receive detection needs
   no finality. While 4–6 stay down, `cl_live` is false: InstantSend locks are ignored (an
   unverifiable lock isn't a lock), the ChainLock height is unknown, and Final comes from
   proof-of-work depth alone (mainnet's behaviour today). The chain is retried in the steady round;
   one `FinalityUnavailable` warning per outage, cleared when it recovers.
7. Load bloom filters on scan peers; scan merkleblocks from the wallet's `scanned_height` (or birthday).
8. `mempool`, then steady state: `sendheaders` announcements → fetch filtered block; `inv` for
   `clsig`/`isdlock`/`tx` → fetch + verify.

### 5.3 Peers

- 8 outbound slots: ≥ 2 distinct /16s; prefer smartnode addresses once the SML is known; ≤ 2 peers per /16.
- Scoring: handshake latency, header-sync throughput, merkleblock throughput, bad data → ban 24 h
  (invalid PoW in tip window, invalid PMT, bad signatures, malformed messages).
- Stall detection: a peer that hasn't advanced a requested range in 10 s loses the range to another peer.
- SOCKS5: all P2P, Electrum and services traffic goes through the proxy when set; DNS is resolved through
  the proxy (no local DNS leaks). `socks5h://` is an alias of `socks5://` (P2P targets already go as
  names, so both resolve through the proxy); one validator (`rl_core::validate_socks5_url`) covers the
  config and the GUI's Settings → SOCKS5 field (P5-FX-005, Michael's D4). The fail-closed rule covers
  gui.toml: a wrong-typed proxy value is an error (P6-G05).
- GUI proxy switch (P6-V15): "Use a SOCKS5 proxy", off by default, above a box prefilled with
  `socks5://127.0.0.1:9050` (Tor's port; Tor Browser uses 9150). gui.toml keeps the address while the
  switch is off (`socks5`) plus `socks5_enabled`; an older file with `socks5` and no `socks5_enabled`
  loads as on. Core gets the proxy only while the switch is on; on with an empty address is an error,
  never a direct connection.
- Floods (P6-V40c, finding 043b): every peer session's inbound queue is bounded (scan peers push back; a
  held mempool-pool peer whose queue stays full for 2 s is dropped), and a session drops a peer that sends
  over 100 frames or 1 MiB per second of commands the wallet did not ask for (replies never count).

### 5.4 Header sync

- Embedded checkpoint table every 10,000 blocks (height, hash, nBits, time, chainwork), plus the 60
  headers before the newest checkpoint. Generated by `cargo xtask gen-checkpoints`, which fetches headers
  from two independent sources (P2P peers and ElectrumX), verifies linkage, DGW and full GhostRider PoW
  once at build time, and asserts Core's checkpoints (§3.15) are included.
- **New wallet:** start at the newest checkpoint (typically < 50k headers ≈ 4 MB to tip).
- **Restore with birthday B:** start at the checkpoint ≤ B − 1 day.
- **Backfill below the stored headers (P6-X34, Michael 11-26):** when the header store already
  starts above the height a scan must start at (a restore or import into a data folder whose store
  began later — Michael's stage-1 import found every payment below the store's base missing), the
  store is first extended down to the checkpoint ≤ B − 1 day (genesis for a birthday before the
  table's first row) and the older headers are verified like any others. Until the store covers
  the scan start, the scan is held: nothing below the base is scanned or skipped and the marker
  does not move. The hold applies only to a start below the base (P6-X52a). While it lasts the
  wallet is never reported synced: the GUI's sync line and `rl-cli sync` say "incomplete: history
  below N not scanned yet". When the store covers the start, one Sync goes out and the scan runs
  from the birthday.
- **Full history:** segmented parallel download — each 10k-block segment between consecutive embedded
  checkpoints goes to a different peer (`getheaders` locator = segment start; must end exactly at the next
  checkpoint hash). Segments verify independently, so 8 peers fetch ~117 MB of headers concurrently.
- **Resumable progress:** the scan persists its position (`scanned_height`) every batch, capped
  below any height a peer withheld but has not served (a payment the peers withheld is asked
  again — P3-H7). Withheld entries resolve as the scan goes (P6-F015): once the frontier passes
  the lowest unresolved withheld height by 4,000 blocks, their full blocks are fetched and checked
  against their stored merkle roots — bloom false positives drop off and the cap moves up, genuine
  payments are booked and stay capped, and unserved heights keep their cap. The only remaining
  reset is the option-B rescan rollback (§5.8), which fires only when the watch grew between
  batches (P6-F011).
- Fork choice: most chainwork, and never reorg below a ChainLocked block (only matters while ChainLocks
  are live). A reorg that removes a block with ≥ `FINALITY_DEPTH` confirmations should not happen without
  an attack: it raises a `Warning`, marks affected txs Pending again and logs both branches.

### 5.5 PoW verification policy

GhostRider is expensive by design. Policy (constants finalized in ADR-0002 from the Phase 0 benchmark):

| Range | Rule |
|---|---|
| Headers before the newest embedded checkpoint | Linkage + DGW only (PoW was fully verified at build time). |
| Last `TIP_WINDOW = 720` headers (≈ 1 day) and every new header | **Always** full GhostRider verification before the header counts toward "synced". |
| Other post-checkpoint headers | **All** verified in the background, newest first (with no ChainLocks, PoW is the only thing that makes these blocks expensive to fake). A tx becomes Final only once every header from the newest checkpoint through its 6th confirmation has passed. Any failure → ban peer, drop branch, resync from another peer. |
| "Paranoid" setting (off by default) | Verify everything, in the background. |

The synchronous gate also enforces Core's two header-time rules, exactly as Core applies them
(`validation.cpp:3991-4001`, develop@458a069; P6-F010/F1):

- **time-too-new:** `nTime >` wall clock + `MAX_FUTURE_BLOCK_TIME` (15 min — Raptoreum's value,
  not Bitcoin's 2 h) + `DEFAULT_MAX_TIME_ADJUSTMENT` (70 min of clock-skew room, so a header any
  Core node can accept is never refused here). Refuses the header but **never bans** the serving
  peer (Core scores the rule DoS 0: a machine more than 15 min slow must not ban every honest
  peer) — the round ends at the last good header and a later round asks again.
- **time-too-old:** `nTime ≤ median-time-past` over the 11-header window (`chain.h:282-293`) —
  refused, and the peer is banned (an honest peer never serves such a header). The rule runs only
  when all 11 ancestors are known, or the chain truly starts there (Core's genesis runs the short
  window itself; below a checkpoint base the wallet holds fewer than 11 ancestors).

### 5.6 Smartnode list and quorums

- Persist SML snapshots every 1,000 blocks plus the latest; quorums keyed by mined height.
- To verify a signature at `signHeight`, the client needs the active quorum set at `signHeight − 8`. If
  the stored history doesn't cover it, request `getmnlistd(nearest stored, block(signHeight − 8))`.
- DIP4 trust: quorum keys are trusted because `merkleRootQuorums` is committed in a coinbase inside our
  verified header chain (miners/full nodes validate commitments). Verifying commitment aggregate
  signatures directly is a post-v1 "paranoid" option.

### 5.7 ChainLocks

Accept a `clsig` when: header at `nHeight` is known and equals `blockHash` (or fetch headers first),
quorum selected per §3.9 verifies the signature, and `nHeight` ≥ the last ChainLock. Effects: mark the
block and ancestors final, prune competing branches, emit `Tip { chainlocked: true }`.

**Live-mode detection.** ChainLocks count as live only while the best verified ChainLock is within
`CL_LIVE_WINDOW` = 24 blocks (~48 min) of the tip. Otherwise the client runs in no-ChainLock mode:
finality comes from depth (§5.13), nothing waits for or warns about missing ChainLocks, and Settings →
Network shows "ChainLocks: not produced by the network (last at height N)". Fresh ChainLocks switch the
mode back automatically.

### 5.8 Wallet discovery: hardened bloom scanning

- Elements: hash160 of every derived pubkey in the gap window (both chains), plus our unspent outpoints
  (we insert them ourselves; `BLOOM_UPDATE_NONE`), plus watched asset IDs during metadata lookups.
- **Privacy hardening:** fp rate 2 % by default (cheap on this chain, §3.11); filters are split across ≥ 2
  scan peers with the element set partitioned and padded with decoy elements (a peer's share depends on its
  identity, so it is stable per wallet and per peer and changes only when the peer set changes; P4F-14);
  `nTweak` re-randomised and
  filters reloaded on every reconnect and every 500 blocks scanned; never send the same full element set to
  two peers.
- Pipeline: `getdata` 500 `MSG_FILTERED_BLOCK`s per batch, up to 4 batches in flight per peer, 4 scan peers.
  Each `merkleblock` must verify (PMT → header merkle root) before its txs are accepted. Txs listed in
  the PMT but not delivered are re-requested from another peer.
- Gap limit 50 (default), "deep scan" 1000. When a used address extends the window, the filter is
  extended (`filteradd` on a fresh peer) — and growth happens between batches, not between passes
  (11-18 decision: step 1 always + option B; P6-F011): after each batch's payments are marked, the
  watch set is re-read; if it grew, the new elements are handed to the running session
  (`extend_watch`, no session teardown) and the scan continues from where it left off, so a wallet
  whose addresses keep being discovered costs one pass plus one rescan of `[start, growth point]`
  with the full grown window (option B: no coverage change versus a whole-pass rescan, a much
  smaller filter) — not a full pass per 50 addresses. At the 8-pass cap the scan warns ("still
  growing") and keeps its progress instead of failing.
- Re-cover after a stop (P6-X19, P6-X50): a pass that grew the watch set and was then cut (a kill, a
  pause) leaves a growth floor (`scan_growth_floor` in the settings table, committed in the same
  transaction as the mark that grew the window). At startup and at each pump round, the blocks
  `floor+1..=marker` are re-scanned with the current watch set without moving the marker,
  then the floor is cleared. Growth is a membership test (an address or outpoint the older set
  lacks), never a length test: the set also shrinks as spent coins leave it. A re-check scan that
  fails (too few scan peers) keeps the floor and no longer skips the round's header pass; a floor
  that can't be read stops the round before the marker moves (fails closed). A re-check below the
  stored headers is held like any scan (§5.4); coverage is tested before the pause, so a paused
  wallet whose history is not covered still reads incomplete (P6-X52a).
- Missing-tx defence: after a full scan, a second peer re-scans the last 2,000 blocks with a different
  filter partition; disagreement → warning + re-scan on a third peer. Outside that window, a random 10 % of
  each scan's batches is re-requested from a different peer under a re-salted split; a missing match bans
  the peer and re-scans the batch (probabilistic cover, P4F-14).

### 5.9 Mempool and InstantSend

- After `filterload`, send `mempool`. Unconfirmed txs from a single peer are "Unverified" until a second
  peer relays them, an IS lock verifies, or a block includes them.
  With exactly two mempool peers each watched item still goes to only one of them (so neither sees the
  whole watch set), so such a payment stays "Unverified" until a block and the wallet says so once
  ("seen by one peer; waiting for a block"); with three or more, each item's two holders are picked in
  different /16s when the cohort allows (P6-V43, finding 049).
- `isdlock` verification per §3.9; a verified lock marks the tx "Instant" and its inputs locked.
  InstantSend gets the same live-mode treatment as ChainLocks: nothing ever waits for a lock, and
  "Instant" appears only when a verified lock actually arrives (on mainnet today: never).
- Own broadcasts open 3 peers and write the tx to the senders only — one peer is left unwritten so
  its `inv` echo stays independent — and read all three connections (one reader task per peer,
  aborted when the send returns, so no idle connections linger). Each observation carries the
  peer's role, so no single peer decides the outcome: only the unwritten peer's echo counts (a
  sender's `inv` is ignored); a reject needs every written sender, on at least two /16s (one vote
  per /16, P6-X28; for IPv6 the range is the first 32 bits), and the reason reported is a fee
  refusal only when every vote was one, else the first non-fee reason (a listener echo after a
  reject still counts as success). A `0x12`
  (duplicate) reject never counts: that peer holds this tx or a competing spend, so the send can no
  longer end Rejected (it ends accepted on the echo, or Unconfirmed with that reason at the
  deadline). One /16 never decides alone (P6-X01, closing-review finding 110; Michael 11-25: a
  second opinion from another network neighborhood, "to be sure it's not a neighborhood issue";
  P6-X28): when every written sender rejected and they share one /16 (one sender took the write,
  or both sit in one /16), the tx is written to ONE second-opinion peer from the endpoints not used
  yet, on a /16 different from every opened peer's (the senders', the listener's and a failed
  sender's; never a same-subnet fallback). That peer rejects too → Rejected at once (two /16s
  agree; reason shown); the listener echoes → a normal send; no such peer or a failed write →
  Unconfirmed with the reject reason, plus the one-peer note when one sender took the write; that
  peer took the write but did not answer within the 30 s budget → Unconfirmed with the reject
  reason and no one-peer note (two peers took the tx; P6-X01-R); locks are confirmed
  by the mempool watcher, not on this path, which cannot verify their signature (P6-G03). The
  30 s deadline with at least one write ok (one reject or none) is **Unconfirmed** — the send is recorded exactly like a success
  (inputs held, rebroadcast registry) and the user is warned "Sent — waiting for the network to
  confirm it. The coins stay reserved until it confirms (up to 48 h)" (the warning rides the
  existing Warning event, so no contract change) (P6-F002); the 48 h count from the last sighting
  (below). A send only one of the two senders took still counts as sent, with the warning "Sent to
  one peer only", and a sender's reject shown in the Unconfirmed warning adds its reason and "This
  payment may still go through; check Activity before sending again" (P6-V40b); those two stay on
  screen until the user closes them. A Rejected send whose record the undo removed reads
  "Two network peers refused the send (reason). Nothing was recorded; you can send again"
  (P6-X28; for a fee reason, the fee sentence and the Priority offer). One whose record stayed (the
  network had already shown it, or the undo could not be written) fails with "Two network peers
  refused the send (reason). This payment may still go through; check Activity before sending
  again." instead, shown until closed, and keeps its record and coins (P6-X53). The rebroadcast of
  a send the wallet already knew shows none of these warnings (P6-X53).
- **When an own send becomes a ledger fact (P6-X01, closing-review finding 103; Michael 11-24:
  "Fix in v1").** An own send is recorded on disk BEFORE its first byte goes to a peer: the
  transaction row (Pending, own), its change coin and the hold on its inputs. If the record cannot
  be written, nothing is sent. Before this decision the record was written only after the broadcast
  returned (up to 30 s later), so an app killed in that window forgot the payment, showed the old
  balance, and could pay a second time with other coins. Now:
  - broadcast accepted or Unconfirmed: the record stands (rebroadcast registry, 48 h rule), as before;
  - the broadcast proves the network did not take it — the tx was never written to a peer, or
    every written sender rejected it (two /16s): the record is undone (row, change coin and input
    hold removed), so a rejected send leaves no row and its coins spendable, as before. A row that
    a peer has relayed, a lock has reached or a block has mined is never undone; then, or when the
    undo cannot be written, the send fails with "This payment may still go through" instead of
    "Nothing was recorded" (P6-X53);
  - unknown outcome (the app is killed, closed or crashes during the broadcast): the record stays.
    After the restart the payment is in Activity as Unconfirmed, its coins stay held, the reload
    puts it back in the rebroadcast registry, and the usual rules settle it (seen or mined,
    conflict, or dropped after 48 h unseen).
  Every sender goes through this one recorder: the GUI, the CLI and each transaction of an input
  consolidation. A lock during the broadcast keeps the in-flight send's hold on its coins and
  change index (finding 104); drafts still awaiting confirmation are dropped by the lock as before.
  Rebroadcast in the first steady round after start and every 10 minutes while unmined (the
  unmined set is reloaded from the ledger at startup and after a restored backup's wallet is
  attached while the app runs — a fresh process starts with an empty registry); drop after 48 h
  if never seen (user is told), but never while the wallet's scan marker is below the header tip
  (a paused, held or failed scan; no marker counts as behind — P6-X45b).

### 5.10 Reorgs

A fork is followed only after its headers are fetched from the voting peers, pass validation, and carry
more chainwork above the fork point than ours; an empty reply is never a fork vote (P4F-11).
On a reorg (never past a ChainLock): roll the ledger back to the fork point, mark affected txs
"Unconfirmed", re-scan the new branch, and emit `TxChanged` for each. Coinbase/futures maturity is
recomputed from the new heights.

### 5.11 Electrum accelerator (optional; Fast is the default on Restore and Import, steady-state sync stays P2P)

- The curated servers are one list, `rl_core::CURATED_ELECTRUM_SERVERS` (`x1.raptoreum.com:50002`,
  `x2.raptoreum.com:50002`), used by the CLI's default and the GUI's prefilled server box (P6-V15). In the
  GUI an empty box with Electrum on means the curated list; the Settings → Network switch stays off by
  default, so steady-state sync is P2P only.
- **Fast is the default first scan in the GUI** (P6-X63b, Michael 11-27 15:1x: "I don't think anyone
  cares about using electrum from the team so maybe we default to that … Most users will not and they will
  prefer the speed of electrum and they should be steered to it"). Both screens show the same Private / Fast cards
  (`ui/components/mode-cards.slint`), with Fast preselected. Fast works with the Settings switch off: it
  turns Electrum on **for that restore or import only** (the curated servers when the box is empty), never
  turns the switch on and never writes `gui.toml`, so the next launch is P2P only again. The GUI restarts
  the Core with the fast path on and creates the wallet before the new startup runs
  (`CoreHandle::restart_then`), so the startup Scan phase is the one that asks the servers (the only place
  the fast path runs; the pump's appear path never does).
- **Quick fallback** (P6-X63b): all the servers together get 10 s to connect and finish the TLS handshake
  (`ELECTRUM_CONNECT_BUDGET`). If none does, the startup runs the P2P scan with no error screen and no
  question, and the waiting screen shows one plain line: "Couldn't reach the Electrum servers. Using the
  peer-to-peer network instead (slower, more private)." A failure after a server connected keeps the old
  rule: `ElectrumDisagreement` (the warning) and the P2P scan.

- Uses `blockchain.scripthash.get_history`/`listunspent`/`subscribe`, `blockchain.transaction.get`,
  `blockchain.transaction.get_merkle`.
- **Every Electrum fact is proven:** a tx counts only after its merkle branch verifies against a header
  we hold. For old heights we don't hold, use `blockchain.block.header(height, cp_height)` and verify the
  branch against the **header-merkle root embedded with each checkpoint** (computed by `gen-checkpoints`).
  That lets a full-history restore finish in seconds without downloading 117 MB of headers.
- **Completeness is not proven:** a server can leave history out. After a fast restore, the other curated
  server's `scripthash.subscribe` status hashes are compared with the first's; a mismatch raises
  `ElectrumDisagreement` and falls back to the P2P scan; if it is unreachable the restore stands, with a
  warning (P4F-7).
- **TLS keys are pinned, trust on first use per server** (P6-V31, Michael 11-22): the leaf's public key
  (SPKI SHA-256, so a renewal that keeps the key still matches) is recorded at the first TLS connection in
  `<data_dir>/electrum-pins.txt`; the curated servers ship their fingerprints (`CURATED_ELECTRUM_PINS`,
  several per server allowed: P6-X08, Michael 11-24 "Build multi-pin + I ask ops"; a shipped key always
  passes, also over a stale recorded one, and a next key is one data line). A key outside every pin is
  refused and the server is handled like an unreachable one (the next server, or the P2P scan), with one
  plain sentence per server and key; Settings → Network lists every refused server and can trust a new
  key after a confirm step. The first use of a non-curated server is still trusted, but only once its key
  is saved (an unwritable pin file refuses it). Servers are keyed with the host lower-cased and one
  trailing dot dropped. Plain TCP (50001) carries no certificate.
- **Branches are length-capped** (P6-G04): a merkle branch over 32 siblings is refused before folding
  (`UnprovenKind::BranchTooLong`), so a hostile server can't overflow the fold's shift.
- **Exchanges are deadline-bounded** (P6-G04): a `request_many` burst with no caller deadline is given one
  (120 s + 2 s per request), so blank-line keep-alives can't hold it open forever.
- **Replies are per-method capped** (P6-G04): `get_merkle`/`block.header` at 64 KiB, `transaction.get` at
  512 KiB, everything else at the 8 MiB blanket cap.
- **Histories are capped** (P6-V40a): at most 10,000 entries per address and 50,000 per burst; beyond that
  the server is refused (`HistoryTooLarge`) and the restore falls back to the P2P scan.
- **Proofs verify as they stream** (P6-V40a): each proof reply is checked as it arrives and only the proven
  result is kept, so a proof burst's memory follows the 32-reply window, not the history's size.
- Oracle mode: tests (and a hidden diagnostics view) compare Electrum's view of a watch-only wallet with the
  P2P scan; disagreement is a bug or an attack and is reported.

### 5.12 What an attacker can and can't do

| Attacker | Can | Cannot / mitigation |
|---|---|---|
| One malicious peer | Withhold txs; send junk; delay | Fake a confirmed tx (PMT + header proof); fake finality (BLS). Withholding is caught by the 2,000-block re-scan near the tip and by random re-check batches elsewhere (probabilistic outside the window, §5.8). A lone inflated tip announcement is ignored (§5.13). |
| Eclipse (all peers hostile) | Feed a private chain with real-looking headers | Must mine every fed block at real GhostRider difficulty (we verify it), and at least 6 of them to make a tx Final. Peer diversity (≥ 2 /16s, smartnode peers), tip agreement (§5.13) and the Electrum tip cross-check (when enabled) make a full eclipse hard. Without ChainLocks this is the main residual risk: the same one Core's own wallet accepts. |
| Electrum operator (or a network attacker on its path) | Withhold history, lie about mempool | Can't fake confirmed txs (proofs); omitted history is caught by the second-server status check unless both servers collude (§5.11); P2P remains source of truth. A network attacker can't swap a server's TLS certificate after first use (keys pinned, P6-V31); the first use is still trusted (the curated servers ship their pins). |
| Network observer | See you use Raptoreum; correlate addresses via bloom filters | SOCKS5/Tor, high fp rate, partitioned filters. Residual risk is documented. |
| Colluding InstantSend quorum (2 of 3) | Sign a conflicting IS lock | "Instant" ≠ "Final"; Final needs 6 confirmations (or a live 12-of-20 ChainLock). Moot while mainnet produces no IS locks. |

- **The /16 second-relay gate is off on regtest, and the mempool phase skips the §5.3 per-/16 peer cap** — a local test harness is ONE /16 (every peer is 127.0.0.1): with the gate on no relay could ever lift a tx from `Unverified`, and the per-/16 cap plus the two-peer single-share split (F26) would leave a payment relayed by exactly one peer. So on regtest the legacy two-distinct-peers rule applies and the mempool phase dials the supplied endpoints directly; mainnet keeps both (decided from the chain params, never the addresses — P4-A2-F3).

Residual leaks the observer model accepts (documented, not mitigated):

- **The scan start height is the birthday** — filtering begins at our earliest-activity height, so a watching peer sees when the wallet was created and which range we care about.
- **BIP37's false-positive budget is small** — at a usable fp rate one filter hides only a limited number of elements; decoy padding beyond it raises the realized rate and thins the cover.
- **Decoys never match** — decoys are padding, not coverage; a persistent observer can in principle separate real elements (which match) from padding (which never does).

### 5.13 Finality without ChainLocks

- **Confirmed** = in a block on our best chain, with a verified merkleblock proof.
- **Final** = `FINALITY_DEPTH` = **6** confirmations (Core wallet's `RecommendedNumConfirmations`,
  `src/qt/transactionrecord.h:112`), every header from the newest checkpoint through the 6th confirmation
  PoW-verified (§5.5), on a tip the peers agree on (below). A verified live ChainLock (§5.7) makes a block
  Final immediately.
- **Tip agreement:** "Synced" requires ≥ `MIN_TIP_PEERS` = 3 handshaked peers on ≥ 2 distinct /16
  networks (smartnodes preferred) whose announced tips are on our best chain or within 2 blocks of it. If
  peers disagree, follow most work, raise a `Warning`, and fetch headers from 2 more peers. With Electrum
  enabled, its tip header is one more cross-check. "Most work" means headers a peer actually serves, never
  an announced number: the download target is the highest tip announced by ≥ 2 peers on distinct /16s
  (else the median); a lone higher announcement is ignored and its peer demoted for the run, and a full
  round of empty replies at our tip means we are at the tip (P4F-10).
- Coinbase/smartnode rewards can be spent at 101 confirmations, as Core's wallet spends them
  (consensus maturity is 100; P6-X36). Until then Home shows them as Maturing.
- Constants live in `rl-spv::params`, one table per network (`FINALITY_DEPTH = 6`, `CL_LIVE_WINDOW = 24`,
  `MIN_TIP_PEERS = 3`). Regtest tests both modes: sporks 2 and 19 on (Instant/ChainLock paths) and off
  (mainnet behaviour).

---

## 6. Wallet design

### 6.1 Keys and derivation

- Create: 24 words by default (12 optional), optional BIP39 passphrase ("25th word") behind an Advanced
  toggle. Account 0, path `m/44'/200'/0'/{0,1}/i` on mainnet.
- Restore presets: **Raptoreum Core** (`m/44'/200'/a'`), custom path. Third-party wallets' paths are
  researched in P4 and added as presets only when verified with a real seed vector.
- Watch-only: import an account xpub (Core `xpub` versions on mainnet) or a list of addresses.
- Imported keys (WIF/dumpwallet) live in an "Imported" pseudo-account; sweeping into the HD account is
  offered, never automatic.

### 6.2 Secrets at rest

- Vault blob in `wallet.sqlite`: Argon2id (m = 64 MiB, t = 3, p = 1; ADR records the final values and
  measured unlock time < 1 s) → 32-byte key → XChaCha20-Poly1305 over the serialized secrets (mnemonic,
  passphrase, imported WIFs). Fresh 24-byte nonce per write.
- **Vault payload version 2 (P6-V16b, Michael 11-22; findings 011, 047, 066).** Inside the ciphertext, after the
  three base fields, come tagged extensions: (1) the default account's xpub, (2) flags, bit 0 = "Ask again before
  sending" is off, (3) the two-step unlock (TOTP) secret, (4) the hash of the one reset code, (5) the reset record
  (when and how two-step unlock was last reset). A version 1 payload loads unchanged (no xpub copy, ask again on,
  two-step unlock off); writes are always version 2; an unknown tag is kept and written back. The payload version
  (inside the ciphertext) and the envelope version (the password encoding, below) are separate numbers. An
  in-place change (`update_vault`) re-seals under the same key with the header copied verbatim and a fresh nonce,
  except that a v2 envelope is written as v3 (P6-V17c, below); a password change can be gated by a caller's check
  between the old-password check and the commit (`change_password_gated`).
- **The plain `second_factor` row (migration 9)** holds only what must be read or written without the password:
  two hints for the lock screen (two-step unlock is on; which reset form), the wrong-code counter with its saved
  wait (4 free tries, then 30 s doubling to 15 minutes) and the last accepted time step. The vault decides whether
  two-step unlock is on, so deleting or changing this row cannot turn it off or skip the code. A file writer can
  reset the wrong-code wait and the last accepted time step this row holds; the password is still checked before
  any code (THREAT-MODEL §2; wording fixed in P6-X12a, finding 332 item 10).
- **Password encoding** (P6-V09, finding 064): a new password is Unicode **NFC**-normalised before the KDF,
  and the envelope records it — envelope **v3** (the v2 layout; the version byte says "NFC"). A **v2**
  envelope (no encoding recorded) derives from the bytes as typed, so every existing wallet unlocks with its
  existing password; its next write rewrites it as v3, once: a password change, or an in-place update
  (P6-V17c: the same key and salt with the version byte changed when NFC leaves the password as it is,
  otherwise one more KDF run from the NFC bytes with a fresh salt). Nothing is re-sealed under a key from
  non-NFC bytes. The KDF is unchanged.
- **The new-password rule** (Michael, 11-22; finding 064): Create, Restore (every source), Import and Change
  password refuse a password unless, after NFC, it has **at least 12 characters, an upper-case letter, a
  lower-case letter, a number and a special character** (printable, not a letter, digit or space; Unicode
  classes). Also refused: empty, all whitespace, more than 256 characters, containing the wallet's name (names
  of 3+ characters), or **common** even with all five met (`Password123!`): the base word left after
  lower-casing, stripping leading/trailing digits and symbols and undoing leetspeak is on the embedded list
  (`rl-core/src/password_common.txt`, several hundred base words, nothing downloaded), or the password is
  mostly a repeat, a sequence or a keyboard walk. Enforced in rl-core (`CoreError::WeakPassword`), so the CLI
  cannot differ; the GUI's checklist calls the same `rl_core::password_rule::check`. Unlock never runs the
  rule: existing wallets are never locked out or forced to change.
- Account xpubs, addresses and history are stored unencrypted so the wallet can sync and display while
  locked (Settings → "Require password to open" encrypts the whole metadata set too; post-v1 if SQLCipher
  is needed). These public rows are convenience copies, checked against the vault (P6-V16c, finding 047): at
  every unlock the account-xpub row must equal the keychain's own account key (or, for a watch-only wallet, the
  copy bound into its vault), else the unlock is refused with `WalletFileChanged` and nothing is repaired. While
  unlocked, receive addresses are derived from the keychain, and a stored address is derived again before it is
  handed out. A watch-only vault written before the binding binds its row at its first unlock.
- Secrets in memory: `Zeroizing<…>`/`SecretString`; no `Debug`/`Display` on secret types; auto-lock after
  10 min idle (configurable 1–60; a hand-edited `gui.toml` value is clamped at load; a resume after a gap over
  60 s locks at once; P6-V19a); clipboard cleared 60 s after copying a seed or WIF. v1 never copies a seed or WIF (there's no copy button for them);
  Receive's Copy (addresses only) goes through `arboard`.
- **The backup file (§4.7 `backup_wallet`; P6-X02, finding 201; Michael 11-24: "Fix in v1")** is a snapshot of
  `wallet.sqlite` in an envelope of format version 2 that is authenticated with the wallet password. One
  Argon2id run (the vault's constants, a random salt of the backup's own, both recorded in the header) gives a
  root from which two labelled HMAC-SHA-256 keys are derived: one for a password check in the header, one for the
  MAC over the whole file (magic, version, KDF cost, salt, password check, length, payload). The vault's
  encryption key is never used for either. Restore reads the file bounded (a regular file, at most 1 GiB of
  payload), then checks both tags in constant time before the image is written anywhere or opened by SQLite: a
  wrong password is `WrongPassword`, a changed or damaged file `BackupDamaged`. Version 1 (an unkeyed SHA-256;
  test builds only) is refused, never read (`BackupOldFormat`). The envelope authenticates; it does not encrypt:
  the addresses, labels, history and xpub in the file stay readable, so the file is private (THREAT-MODEL §5.6).
  Every wallet database connection is opened with `trusted_schema = OFF` and SQLite's defensive mode. Layout and
  design note: ADR-0005.
- While unlocked, sending still needs the 5-minute spending window (§4.7, P6-V17a): the idle auto-lock ends the
  unlocked session, the window bounds how long money can move without a fresh password or code. Both are
  mitigations against a person at an unlocked wallet, not guarantees (SECURITY.md keeps physical access to an
  unlocked machine out of scope).

### 6.3 Transaction and coin states

```
Unverified ─(2nd peer / own broadcast)→ Pending ───────────(in block)───────────→ Confirmed(n) ─(n ≥ 6, PoW-verified; or live ChainLock)→ Final
     │                                     └─(isdlock verified; only while IS is live)→ Instant ─(in block)─┘          │
     └──────────────(conflict seen / dropped 48 h)──────────→ Conflicted (v1.1) / Dropped                └─(reorg)→ Pending
```

Coin flags, independent of tx state: `Immature` (coinbase < 101 conf: spendable at 101 confirmations as
Core's wallet spends it, consensus maturity being 100; P6-X36, Michael 11-26), `FutureLocked { until_height,
until_time }` (spendable when either passes), `Asset { id, amount, unique_range }` (0 RTM; never used as
an RTM input), `Frozen` (user coin control).

**Status words the user reads** (owned by the VM; Michael 11-19; P6-BADGE-1/2): until six
confirmations a payment reads **Unconfirmed n/6**, then bare **Confirmed** — Final is the
internal state, never a user-facing word. A payment an InstantSend lock covered reads
**Confirmed** from its first block, with a lock icon beside the badge; the fact is the ledger's
`instant_locked` flag, which survives Confirmed, Final and a restart (P6-BADGE-1). Unverified and
Dropped keep their words. v1 never shows **Conflicted**: nothing reports a conflicting spend yet,
so a send that lost to a double-spend stays Unconfirmed until the 48 h rule drops it; the badge
code keeps the word for v1.1's double-spend work.

### 6.4 Balances shown

- **Available** = Confirmed + Final + Instant (incoming) + own unconfirmed change. With InstantSend off
  (mainnet today), incoming funds become Available at 1 confirmation (~2 min) and Final at 6.
- **Pending** = Unverified + Pending incoming.
- **Locked (futures)** = FutureLocked, with the next unlock time.
- **Maturing** = Immature: rewards under 101 confirmations, kept apart from Locked (P6-X36;
  `Balances.maturing_sats`, the CLI's `maturing:` line).
- Assets are listed separately per asset ID (name, decimals, NFT IDs).

### 6.5 Coin selection and fees

- Branch-and-bound (exact match, no change) with a largest-first fallback; never selects `Asset`,
  `FutureLocked`, `Immature`, `Frozen` or `Unverified` coins.
- Fee presets (Michael's decision 11-22, P6-V06): **Minimum** 1,000 sat/kB (1 sat/vB, the min relay
  floor — the default) and **Priority** 2,000 sat/kB (2 sat/vB); Economy and Normal are gone
  (Raptoreum has no fee market at current volume; presets are revisited if mempool pressure
  appears). Custom fee 1–1000 sat/vB. The limits have one definition (rl-wallet `FeeRate`,
  re-exported by `rl_core::api`). A send the network refuses for a fee too low offers ONE button,
  "Send again at Priority (2 sat/vB)": a new draft over exactly the refused transaction's inputs
  (same recipient and amount; only the fee and change move), shown for review; if those inputs
  can't all be reused, no button.
  Hard ceiling (P6-F005): no rate above 1,000 sat/vB is accepted — every draft path (send, max,
  sweep, asset) and the stored rate via `set_settings` refuse it with a typed error; the CLI
  refuses an over-ceiling `--fee-rate` before Core starts, and separately refuses a draft whose
  miner fee exceeds 1 RTM without `--allow-high-fee` (a usage refusal — the Core ceiling is hard
  and cannot be overridden).
- Size estimate (one sizing function, `coinselect::tx_size`, for every draft path): 148 B per input
  spent by a compressed key, **180 B per input of an uncompressed imported key** (65-byte key push;
  finding 025), 34 B per P2PKH output, 4 + 4 B version/locktime plus the compact-size counts (1 B
  below 253, 3 B from 253; finding 029).
- **Standard size limit (finding 026, Michael 11-22):** a transaction of 100,000 bytes or more is
  never built (Core `MAX_STANDARD_TX_SIZE`, `IsStandardTx` refuses `size >= 100000`). Every
  selection path (send, fee-included, future, Send all, sweep, asset fee coins) refuses with the
  typed `TxTooLarge { coins }`. **Send all refuses and never sends less than all**; the GUI points to
  Input Consolidation (Tools). `confirm` re-checks the signed transaction's real size and its fee
  (≥ 1 sat/byte of the real size, not far above the 1,000 sat/vB ceiling) before anything is stored
  or broadcast.
- Change to a fresh internal-chain address; no change below dust (3,000 sat/kB rule) — add it to the fee instead.
- Fee included (Michael 11-21): the recipient's output pays the fee; the typed amount is the
  total sent (`SendAmount::FeeIncluded`, CLI `send --fee-included`). Refused with a future wrapper;
  a recipient share below dust is a typed error.
- **Input consolidation (finding 039, Michael 11-22; Tools page).** Combines every coin a normal send could spend
  that is confirmed (Confirmed or Final) and holds less than the threshold (default 200 RTM) into one output to
  one own address, no change. Coins worth at most their own input fee are left out and counted, and so are the
  unconfirmed coins under the threshold, incoming ones and a run's own new outputs included (P6-X44 C3). At most
  600 inputs and an estimated 99,000 bytes per transaction (each input at its real size, 148 / 180 B); fee = size
  × rate. The coins, largest first, are dealt across the fewest transactions the limits allow, so the outputs are
  about equal. Outputs still under the threshold are combined in a next round, until fewer than two remain. One
  run signs and sends round 1 only (P6-X44, Michael 11-26); the later rounds are the plan's forecast, done by
  later runs once round 1 is in a block, and a plan of two or more rounds tells the user so before and after the
  run. At most 100 transactions in round 1 (60,000 coins); the smallest coins past that are left for the next
  run.
  While a confirm signs, its coins are **reserved**, and afterwards the inputs of every signed transaction not
  sent yet: no draft path selects a reserved coin, and a draft made before is stale at its confirm. A coin
  held by a confirm in flight cannot enter a plan.

### 6.6 Building and signing

P2PKH inputs only (v1). Legacy sighash including `vExtraPayload` for type-7 txs (§3.4). RFC 6979
deterministic low-S signatures. Every built tx is re-parsed and its signatures re-verified locally before
it can be confirmed.

**Input consolidation (finding 039).** One run signs and sends one round (P6-X44, Michael 11-26): every
transaction of round 1 is built and signed at confirm, inside the one spending window, and each is checked
against what the plan showed (one output to the destination, the planned value and fee, under the size limit, the
fee ≥ 1 sat/byte of the real size) before it is kept; the round-1 coins are re-checked first (still spendable and
confirmed, else nothing is signed), and the destination must be an address of the wallet's loaded keys
(P6-V24a-R). The run then holds signed transactions only, so a lock does not stop it; it sends them one after the
other and ends with the last broadcast, waiting for no block. While the run is still sending, a transaction it
sent more than 30 minutes earlier that is in no block yet shows as timed out (`TimedOut`, "Not confirmed in
time"); it stays an ordinary pending transaction of the wallet (rebroadcast, the 48 h rule). No transaction of a
run spends another one: the plan's later rounds, which would spend round 1's outputs, are never signed or sent.
They tell the user to run the tool again once round 1 is in a block, since only coins in a block are planned
(Core refuses more than 25 unconfirmed ancestors or 101 kB of them; one 600-input parent is about 89 kB). Stop
drops every transaction not sent yet. Nothing of a plan or a run is on disk: closing the app loses the
transactions not sent yet; what was sent is ordinary own transactions.

### 6.7 Futures

- Send form: recipient, amount, unlock rule — "N blocks after it confirms", "a time after it confirms", or
  both ("whichever comes first"); Core counts both from the confirming block (`lockTime` is seconds after
  confirmation). The CLI also takes a date and converts it to seconds from now; the GUI offers durations
  only. Over 1 year needs an override, over 10 years a double override (P4F-1). Shows the **special fee
  from spork 22** (100 RTM today, when the spork is active) above the miner fee with a warning.
- Build: `nVersion 3, nType 7`, payload per §3.5 with `lockOutputIndex` = recipient output index,
  `fee` = spork 22 value, `inputsHash` over the final input set.
- Receive: a type-7 tx paying us at `lockOutputIndex` creates a `FutureLocked` coin. Countdown from
  the confirming block: unlock height = confirmed height + N, unlock time = confirmed time + T, whichever
  comes first, estimated with 120 s blocks. Before confirmation it shows "waiting for confirmation". "Spendable"
  is Core's flag, never recomputed.

### 6.8 Assets: hold and send

- Detect transfer outputs (§3.6) to our addresses; track per-asset balances and unique-ID ranges.
- **Metadata resolver** (needed for display and for valid amounts): local cache → Electrum
  `transaction.get(assetId)` + merkle proof against our headers (verified) → explorer API (marked
  "unverified") → raw ID only. Sending an asset is **disabled until its decimals are known from a verified
  source**. Electrum is asked automatically only when it is enabled; otherwise only when the user asks for
  that asset (`asset resolve`, or a one-time sheet in the GUI) (P4F-5).
- Send: select asset coins for the amount (and exact unique ranges for NFTs), add an asset change output to
  self, fund the miner fee with separate RTM inputs, outputs with 0 RTM. Validate amount against decimals
  locally before building.

### 6.9 Import and restore

- Words → choose birthday ("I created it around …" month picker, or "unknown → full history") → choose
  "Private (P2P)" or "Fast (Electrum, verified)". The import screen (dump file, WIF, xpub) offers the same
  choice; Fast is preselected on both (P6-X63b, §5.11). The waiting screen lists the steps (done, now,
  next), the current step's bar with its X of Y, and a weighted total bar that never goes back.
- `dumpwallet` file: parse mnemonic/HD seed/xprv, chain counters (exact scan range), WIF lines with times
  (birthday = earliest key time − 1 day), labels → address book.
- Single WIF: imported key; scan from a user-given date or full history.

### 6.10 Outbound services (on by default, each toggleable, all through SOCKS5 when set)

| Service | Default source (verified in card P4-B4) | Notes |
|---|---|---|
| Fiat price | CoinGecko simple-price API | Currency selectable; 5 min cache; failure shows "—". |
| Update check | GitHub Releases API of the Raptor Lite repo | Daily; shows release notes link; never auto-installs. |
| IPFS previews | Configurable gateway | Only for asset `referenceHash` values that parse as CIDs; raster images only (PNG/JPEG/WebP/GIF), ≤ 2 MB, ≤ 2048 px; never SVG/HTML. |

First-run onboarding has one plain screen listing these with toggles.

---

## 7. UI (Slint)

### 7.1 Principles

One primary action per screen; amounts large and legible; every RTM-specific concept (Instant, Final,
Future, Asset) gets a one-line explanation on first sight; no modal dead-ends; keyboard-first on
desktop; dark and light themes; animations 150–200 ms, never blocking input. The Activity status
legend (what Unconfirmed/Confirmed/InstantSend mean) lives behind an info icon beside the Activity
title — hidden by default, shown on a press, hidden again on a second press or Escape
(P6-BADGE-2, Michael 11-19).

Windows: Raptor Lite draws its own title bar (Michael 11-21); Linux keeps the native one.

Navigation (P6-V10, findings 016/013/011, Michael 11-22): a permanent 40 px top strip inside the
window, on every route except the lock screen and onboarding — Menu at the left where the rail is
hidden (below 720 px on the rail screens), a Home icon and the wallet's lock icon at the right. Home
resets the stack to Home (hidden on Home itself; on a review sheet it cancels the draft first); the
lock icon locks at once through the idle timer's `Core::lock` path. Back is the arrow alone, and
Escape stays Back. Every icon-only control has an accessible name, a keyboard focus ring and a
tooltip.

The rail (and the narrow-window menu) holds seven rows: Home, Activity, Assets, Futures, Address
book, Tools and Settings. Tools sits above Settings (P6-V26, finding 039).

### 7.2 Screens

| Screen | Contents |
|---|---|
| Onboarding | Create (words shown once, verify 3 words, password) · Restore (words/passphrase, birthday month, Private vs Fast; v0 has one path) · Import (`dumpwallet`, WIF, watch-only xpub) · Restore from a backup file (P6-V26b) · Services toggles |
| Home | Balance (Available large; Locked (futures) / Maturing / Pending small, P6-X36; fiat), sync pill ("Synced · #1,458,817" / "Syncing 62 %"), optional peers pill under it ("8/8 Peers - 5 Subnets", P6-X38; a dot green/yellow/red by share of the peer limit, grey "No peers"/"Connecting…"; Network → "Show peers on Home", on by default since P6-W27, P6-V15), Send / Receive buttons, recent activity; after onboarding, once, the two-step unlock card ("Set up now" / "Later"), and after "Later" one dismissible line (P6-V21) |
| Lock | The padlock in the top strip on every wallet route (click = lock now; hover or keyboard focus shows "Locks in 12:40 · Sending open for 3:10"); the lock screen: password, plus a code box with two-step unlock on, and "Lost your authenticator?" (reset with the words, or with the reset code for an imported-keys wallet; P6-V10, V19a, V21) |
| Activity | Filterable list; status badges Unconfirmed n/6 · Confirmed (a lock icon for InstantSend-locked) · Unverified/Dropped (Conflicted only from v1.1), legend behind an info icon (P6-BADGE-2); futures countdowns; asset rows |
| Tx detail | Amounts, fee breakdown, confirmations toward Final ("3 of 6"), Instant/Final badge (no proof row in v1), inputs/outputs (repeated amount-less input addresses grouped "×N inputs"), label, explorer links (on by default, mainnet only; open only on a click, with a one-time notice at the first click; Settings switch turns them off) |
| Send | Address (paste, `raptoreum:` URI), amount (RTM/fiat toggle, Max), fee preset, "Make this a Future" expander (durations after confirmation; no date picker), review sheet with full fee breakdown; a code (two-step unlock on) or the password opens a 5-minute sending window, inside which the sheet shows "Unlocked 3:10 · Lock now" instead of a box (P6-V19b, §4.7) |
| Receive | QR, address, copy, new address, label (saved), amount request → URI, address list |
| Futures | Incoming/outgoing locks with unlock rules and countdowns |
| Assets | Balances, NFT IDs, IPFS preview, Send asset |
| Settings | Network & peers, SOCKS5, Electrum, services toggles, currency, theme, palette, explorer links, time, decimal places, security (auto-lock 1–60 minutes with "Lock now"; password; "Ask again before sending", which keeps the sending window and asks the password, plus the code to turn it off with two-step unlock on; show words = the backup, auto-hide after 5 minutes; two-step unlock (2FA): the honest sentence always, a one-page setup with QR, key, code and password, turn off with password and code; P6-V19c, V21), About (includes `AboutSlint`) |
| Tools | Back up the wallet file (encrypted) (P6-V26b) · Export transactions (CSV) · Input consolidation (P6-V26, finding 039): "Combine inputs smaller than" (200 RTM), the destination (your first address, an own used or labelled address, or "Unused address"), the Send form's fee chips, a live summary of this run from Core's plan, a review sheet in the Send style with one password (or code) for the run, then progress (each txid, Stop); one run sends one round, and a run whose plan had more rounds ends with a warning to run the tool again after its transactions confirm (P6-X44); closing the window while a transaction is still queued asks first. Send all refused as too large offers "Open Input Consolidation" |

### 7.3 Design system

`ui/theme.slint` holds tokens: colors (semantic: `bg`, `surface`, `border`, `text`, `muted`, `accent`, `accent-text`, `on-accent`,
`success`, `warning`, `danger`, `final`, `instant`), spacing on a 4 px grid, radii, typography scale, motion
durations. Colours from the Raptoreum palette (Michael 11-07: we have the rights; 11-09: the values
raptoreum.com uses until an official palette arrives): accent `#B64225`, darks `#000000`/`#242424`, light
`#E9E8E6`, border `#353534`, blue `#1275B1` (Instant). Dark mode lightens the accent for text (`#E2734F`).
Every text token is ≥ 4.5:1 on its background (a unit test checks). Embedded fonts must be OFL/Apache-licensed:
Inter 4.1 (OFL), static Regular/Medium/SemiBold/Bold TTFs in `crates/rl-gui/ui/fonts/`.

Component kit (`ui/components/`): `Button`, `IconButton`, `Card`, `AmountText`, `AmountInput`,
`AddressInput`, `Badge`, `SyncPill`, `ListRow`, `Sheet`, `Toast`, `QrView`, `Skeleton`, `Countdown`, `Toggle`,
`Field`.

Brand: feather-in-hexagon icon; About credits 6up Labs (Michael 11-22).

### 7.4 Code structure

```
crates/rl-gui/
  build.rs                 slint-build compiles ui/app.slint
  ui/app.slint             window + router
  ui/theme.slint
  ui/components/*.slint
  ui/screens/*.slint       thin: layout + bindings only
  src/main.rs              loads gui.toml, starts LiveDriver (rl-core), Slint on the main thread
  src/core_handle.rs       every Core call on the runtime, panics caught, results via invoke_from_event_loop
  src/events.rs            event coalescing (≤ 10 flushes/s; Warning and TxChanged never collapsed)
  src/config.rs            gui.toml
  src/vm/*.rs              one view-model per screen: owns Slint globals/models, calls Core, formats data
  tests/ui_*.rs            headless UI tests (i-slint-backend-testing)
```

Rule: **no business logic in `.slint` files**. Formatting (amounts, dates, statuses) happens in Rust
view-models and is unit-tested.

### 7.5 Making Slint safe for local models

1. **P5-B0 writes `docs/slint-cookbook.md`** first: ~25 patterns verified against `slint =1.18.1`
   (properties, two-way bindings, callbacks, globals, `VecModel`, `ListView`, `PopupWindow`, `TextInput`
   validation, animations, theming, images from Rust, `invoke_from_event_loop`). Each pattern has a compiling
   example and a UI test. Cards must reuse cookbook patterns; new patterns get added to the cookbook in the
   same card.
2. Headless UI tests with `i-slint-backend-testing`: find elements by `accessible-label`, click, type,
   assert text/visibility. Every screen ships with tests for its happy path and one error path.
3. Version pinned exactly; `slint` upgrades are their own card.
4. Reviewers run the UI tests and also render each screen with the software renderer to PNG for
   `PHASE_REPORT.md` (visual evidence for you, not a pass/fail gate).

### 7.6 Licensing obligations

MIT for our code. Slint under its Royalty-free Desktop/Mobile/Web license: include the `AboutSlint` widget
(or the attribution it requires) in About and a "Made with Slint" note in the README. P6-B2 re-reads the
current license text and confirms compliance. `cargo-about` generates `THIRD_PARTY_LICENSES.html`
(GhostRider sources: MIT; CryptoNight code: BSD-3 — notices kept).

---

## 8. Security

### 8.1 Threat model (summary)

Assets to protect: seed/keys, correctness of balances, user privacy. Adversaries: malicious peers, eclipse
attackers, Electrum operator, network observers, malware on the host (out of scope beyond encryption at
rest and auto-lock), supply-chain compromise, **and our own build process** (LLM-written code).

### 8.2 Non-negotiable rules

- No secret ever in logs, errors, events, panics, or CLI output (except the explicit `show-words` command
  with confirmation).
- All network input is untrusted: length-checked decoding with hard caps (message ≤ 32 MB, header batch ≤
  2000, PMT depth bounded), no panics on malformed data (fuzzed).
- Signatures re-verified after signing; built txs re-parsed before confirm.
- No `unsafe` outside `rl-ghostrider` (and `rl-bls` only if the FFI fallback is chosen).
- File permissions: on Unix the data dir, the per-chain dir and `wallets/` are created `0700`, and
  `wallet.sqlite` (and `-wal`/`-shm`) and `gui.toml` are `0600`; `wallet.sqlite` is re-checked on
  open (a too-permissive file is fixed and one line is logged) (P6-F006; stated in
  `docs/THREAT-MODEL.md` §5.5).

### 8.3 Supply chain

`cargo-deny` (advisories, licenses, bans, sources = crates.io only), `deps-allowlist.toml`, `Cargo.lock`
committed, vendored C sources pinned to the upstream commit with a hash manifest. Releases: SHA256SUMS +
minisign signature, built from a tagged commit.

### 8.4 Funded mainnet test wallet (your decision: allowed, so here are the guard rails)

- **You** create it at the Phase 3 gate with the Phase 2 CLI (`raptor-lite-cli create --network mainnet
  --wallet rl-test`), on your own terminal, and fund it. Suggested balance: enough for fees plus one Futures
  test (100 RTM special fee at today's spork 22) — e.g. ~250 RTM.
- Its password lives in `~/.config/raptor-lite-tests/mainnet.env` (`chmod 600`, outside the repo):
  `RL_TEST_WALLET=rl-test`, `RL_TEST_PASSWORD=…`.
- Spend tests run **only** inside `cargo xtask gate phase` (sets `RL_ALLOW_MAINNET_SPEND=1`); build and
  review cards are forbidden from running them (AGENTS.md rule + the test refuses without the variable).
- Harness caps: ≤ 5 RTM moved per run (Futures test exempt, run once per P4 gate), every send returns to the
  same wallet (only fees are lost), and the run aborts if the balance is below a floor.
- `gitleaks`-style pre-commit scan + a test that fails if any BIP39 word sequence ≥ 12 words or any WIF
  appears in the repo.
- Accepted residual risk: a worker could read the env file. Keep the balance small.

---

## 9. Testing and gates

### 9.1 Pyramid

1. Unit + property tests per crate (`proptest` for encoders, DGW, coin selection, state machine).
2. Golden vectors (§9.2) — the backbone; most consensus code is "decode/compute X, compare to Core".
3. Fuzz targets (`cargo-fuzz`): p2p frame, every message decoder, tx decoder, PMT, mnlistdiff,
   dumpwallet parser, URI parser.
4. Regtest end-to-end via `raptor-lite-cli --json` against a real `raptoreumd` with smartnodes (§9.3).
5. Mainnet read-only suite and the gated spend suite (§9.4).
6. Headless UI tests (P5+).
7. Benchmarks: measured against the §2.3 targets and reported; a steady-state measurement (disk,
   speed) is taken in the process that reached steady state — never from a separate probe or a
   restarted process (P6-F017a).

### 9.2 Golden vectors (`test-vectors/`, locked by `test-vectors/LOCK.sha256`)

Each JSON file records `source` (exact command/RPC/tool and commit), `captured_at`, and the data.
Changing a vector requires a **vector card** that states provenance; review cards check the LOCK diff.

| Set | Source | Used by |
|---|---|---|
| `headers/` mainnet ranges (genesis+2100, around each Core checkpoint, recent 2100) | ElectrumX `blockchain.block.headers` cross-checked with P2P `getheaders` | P1-A1, P2-A2/A3 |
| `ghostrider/` ≥ 2,000 headers sampled across history (+ all regtest early headers) | `contrib/ghostrider-py` built from `458a069` | P0-02, P2-A4 |
| `dgw/` (height → expected nBits) for 2,100 consecutive + heights 0–200 | mainnet headers | P2-A3 |
| `tx/` raw txs of types 0, 1–6 (sampled), 7, 8, 9, 10, asset transfers | regtest node RPC + mainnet samples | P1-B1, P1-A2 |
| `sighash/` signed regtest txs (incl. type 7) with keys | regtest node wallet | P1-B3 |
| `keys/` mnemonic → addresses (both chains, 0..49) on mainnet path | `raptoreumd -connect=0` mainnet-mode wallet with `-mnemonic` | P2-B2 |
| `dumpwallet/` real dump files (regtest + offline mainnet-mode) | node RPC | P2-B3 |
| `sporks/` captured live spork messages | `tools/vectors/capture_p2p.py` | P3-A3 |
| `mnlistdiff/` full + incremental diffs with expected roots | P2P capture (mainnet) + regtest | P1-A2, P3-A1 |
| `clsig/` the network's best mainnet ChainLock (height 1,122,354; none newer exist) + the quorum keys at its sign height; live ChainLocks from regtest | P2P capture (`mempool` → best-ChainLock `inv` → `getdata`) + regtest harness | P0-04, P3-A2 |
| `isdlock/` regtest locks only (mainnet produces none) | regtest harness | P3-A5 |
| `bloom/` BIP37 vectors + Raptoreum-captured filterload | BIP37 + capture | P3-A4 |
| `assets/` transfer scripts (short + PUSHDATA1 forms), NewAsset payloads | regtest `createasset`/`sendasset` | P1-B2, P4-B2/B3 |
| `futures/` future txs + spendability timeline | regtest | P4-B1 |

### 9.3 Regtest harness (`tools/regtest/`)

- `build-raptoreumd.sh`: builds `develop@458a069` in WSL per `doc/build-unix.md`
  (`sudo apt-get install curl build-essential libtool autotools-dev automake pkg-config python3 bsdmainutils
  bison` + the `depends` system), `--without-gui`, installs to `~/.cache/raptor-lite/raptoreumd/458a069/`.
  Idempotent; prints the binary path.
- `rl_env.py`: subclasses Core's `RaptoreumTestFramework` (vendored from the same commit, MIT): starts a
  controller + 4 smartnodes, activates DIP3, mines an `LLMQ_5_60` quorum, enables sporks (IS, CL, 22),
  funds a faucet, writes `regtest-env.json` (P2P/RPC ports, faucet RPC creds), and stays up until killed.
- `cargo xtask regtest up|down|status|mine N|fund ADDR AMT|mocktime +SECS|create-asset|send-asset`.
- E2E tests read `regtest-env.json` and drive `raptor-lite-cli --network regtest --connect 127.0.0.1:<port>`.

### 9.4 Mainnet suites

- `mainnet-ro` (from P2): handshake ≥ 3 peers; header sync newest-checkpoint → tip (timed and reported); tip
  agreement across ≥ 3 peers on ≥ 2 /16s; SML roots verify; the network's best ChainLock verifies against
  its historical quorum and the client reports ChainLocks and InstantSend as not live (a fresh ChainLock or
  IS lock instead is reported as a notable change, not a failure); the **watch set** — 3 public mainnet addresses with
  10–200 txs each, picked in P0-07 and stored in `test-vectors/mainnet/watch.json`, plus the test wallet's
  xpub from P3 on — has balance and history equal to the live Electrum oracle; bloom privacy stats recorded.
- `mainnet-spend` (from P3, gated): self-send 0.1 RTM → Pending → Confirmed → Final at 6 confirmations
  (~12 min); P4 adds one
  Future to self (unlock after 2 blocks) and, if the test wallet holds an asset, an asset self-transfer.

### 9.5 Gates

| Gate | Run by | Command | Contents |
|---|---|---|---|
| **G0 card** | builder before each commit, reviewer always | `cargo xtask gate card --crate <c> --card <ID>` | `fmt --check`; `clippy -D warnings`; crate tests; `deps-check`; `unsafe-check`; no new `#[ignore]`/`todo!()`/`unimplemented!()` vs `main`; vectors LOCK unchanged; changed files ⊆ card's owned globs (`.cards/<ID>.owns`) |
| **G1 integrate** | integrate card | `cargo xtask gate workspace` | G0 for all crates + `cargo doc -D warnings` + `cargo deny check` + regtest E2E suite + vector suite |
| **G2 phase** | phase-gate card | `cargo xtask gate phase --phase N` | G1 + `mainnet-ro` (P2+) + `mainnet-spend` (P3+) + `bench --check` (P2+; timings reported, RAM and disk checked) + fuzz smoke 60 s/target + upstream watch + writes `reports/PHASE_N_REPORT.md` and tags `phase-N` |

Because you push on green gates alone, G2 must **fail closed**: a skipped suite is a failure unless the
phase profile explicitly excludes it.

### 9.6 Machine-enforced rules (so the model can't "pass" by cheating)

`#![forbid(unsafe_code)]` in every crate but `rl-ghostrider` (FFI) and `rl-gui`, whose lib.rs carries
`#![deny(unsafe_code)]` because Slint's generated code opts out for its own glue (Michael 11-09; the token scan
still bans the word in every hand-written rl-gui file, its build.rs may only call `slint_build`, and no rl-gui
file may `include!()` code); clippy `disallowed-types`/`disallowed-methods`
(bitcoin tx/block/address types, `std::process::exit` in libs, `unwrap`/`expect` in lib code via
`clippy::unwrap_used = deny`); `deps-allowlist.toml`; owned-files check; vectors LOCK; ignore/todo diff
check; `cargo deny`; secret scan.
rl-gui's build.rs compiles the Slint UI and, for Windows targets only, embeds packaging/windows/raptor-lite.ico with mingw windres (Michael 11-22); nothing else. The same `.rc` also carries the exe's VERSIONINFO resource (P6-G19: the workspace version and the ONE publisher "6up Labs" from CARGO_PKG_VERSION*/CARGO_PKG_AUTHORS — the company name the code-signing certificate matches).

---

## 10. Swarm operating manual (2 workers, 2 GPUs)

### 10.1 Roles

| Who | Runs on | Does |
|---|---|---|
| You | — | Approve the plan, create/fund the mainnet test wallet (P3), push phases to GitHub, unblock "needs-human" cards. |
| Hermes orchestrator (`default`) | GPU0 :8000 | At each phase start: expand §11 rows into full card bodies (`docs/cards/PN.md`, committed to `main`), show you the graph, create the cards, subscribe Discord #kanban, create fix cards, report results. Loads skill `qwen-swarm`. |
| `worker-gpu0` | GPU0 :8000 | **Lane A builder** (chain); reviewer for lane B cards. |
| `worker-gpu1` | GPU1 :8001 | **Lane B builder** (wallet & app); reviewer for lane A cards; **integrate + phase gate** cards. |
| Subagents (`delegate_task`) | GPU1 :8001 | Short evaluation tasks inside a card (§10.5). |

### 10.2 Lanes keep the GPUs busy and the files disjoint

- Lane A owns `crates/{rl-ghostrider,rl-bls,rl-p2p,rl-spv,rl-electrum}`,
  `crates/rl-primitives/src/{block,merkle,special}`, `tools/vectors/`.
- Lane B owns `crates/{rl-store,rl-wallet,rl-services,rl-core,rl-cli,rl-gui}`,
  `crates/rl-primitives/src/{tx,script,address,sighash}`, `tools/regtest/`, `xtask/`. Lane A's tools
  (checkpoint/seed generators, GhostRider bench) live as bins/examples inside lane-A crates; P0-01 pre-wires
  the `xtask` dispatchers so lane A never edits `xtask/`.
- Frozen shared files (`rl-primitives/src/{encoding,hash,network,events}.rs`, `rl-core/src/api.rs`) change
  only through a **contract-change card**: built by either lane, reviewed by the other, merged before
  dependent cards start.
- In each wave, one lane-A build and one lane-B build run together; when they finish, their reviews run
  crossed (A's review on GPU1, B's on GPU0). `kanban.max_spawn = 2` keeps it to two at a time.

```
wave:   1            2              3            ...      last
GPU0:  A-build  →  B-review   →  A-build   →  …      (B-review)
GPU1:  B-build  →  A-review   →  B-build   →  …      integrate → phase gate
```

### 10.3 Card lifecycle

1. **Build** (`swarm/<slug>` worktree): read the card + the listed spec files → write tests first
   (vectors), then code → `cargo xtask gate card` green → commit(s) → `kanban_complete` with a summary and
   the gate output tail.
2. **Review** (other GPU, same worktree): run G0; read `git -C <wt> diff main...`; spawn one adversarial
   subagent (§10.5); any finding must come with a failing test or exact repro command. Clean →
   `kanban_complete {"approved": true, "tests_passed": N}`. Otherwise commit the failing tests,
   `kanban_block` reason `changes-requested`, create fix card → original builder, then a fresh review.
   **Max 2 fix rounds**, then block for you.
3. **Integrate** (GPU1, repo root): merge each approved `swarm/*` branch with `--no-ff` in dependency order,
   resolve conflicts, run G1, `git push origin main` (the local bare repo), remove merged worktrees.
4. **Phase gate** (GPU1): run G2, write `reports/PHASE_N_REPORT.md` (Appendix C), tag `phase-N`, push tag to
   `origin`. Discord gets the completion notice → you push to GitHub (§10.6).

### 10.4 Card sizing for a 27B model with 64 iterations

- One card = one module or one vertical slice: ≤ ~500 changed lines including tests, ≤ 6 owned files.
- Reading budget ≤ ~30k tokens: the card names the exact spec files and at most 3 source files to read.
- If a card can't reach green within its run, the worker commits WIP, writes what's left in the card
  comment, and blocks with `needs-split`; the orchestrator splits it.
- Every card body is self-contained (the worker has no memory of this plan beyond what the card and
  `AGENTS.md` say).

### 10.5 Subagents: when and how

Subagent calls go to the single-lane :8001 server shared with `worker-gpu1`, so keep them short and few:
at most 2 per card, one at a time.

| Use | Prompt shape |
|---|---|
| Spec cross-check (reviews) | "Here is `docs/spec/09-llmq.md` §ChainLocks and this diff. List every place the code differs from the spec, with file:line. No style comments." |
| Adversarial tests (reviews) | "Write up to 5 tests that should fail against this implementation of X. Return only test code." → reviewer runs them. |
| Vector re-derivation (builds) | "Using `raptoreumd` RPC at <port>, recompute expected values for these 3 inputs." |
| Error triage (builds) | "Here is the failing test output and the function. Give the most likely cause in ≤ 5 lines." |

### 10.6 Git flow

```
/home/superinodez/git/raptor-lite.git      bare "origin" (local) — integrate cards push main + tags here
/home/superinodez/src/raptor-lite          main checkout (only integrate/gate cards touch it)
/home/superinodez/src/raptor-lite/.worktrees/<slug>   per-card worktrees, branch swarm/<slug>
GitHub                                       remote "github", pushed by you only
```

- Commit message: `[P2-A3] spv: DGW v3 retarget` + body + trailer `Card: P2-A3`.
- After each green phase gate, you run (your SSH key's password is entered by you):
  ```bash
  git -C ~/src/raptor-lite push github main phase-N
  ```
  Phase tags are lightweight; name the tag (--follow-tags skips lightweight tags).
- One-time (done 2026-10-28): `git -C ~/src/raptor-lite remote add github git@github.com:Vibin6up/raptor-lite.git`.

### 10.7 Orchestrator prompt per phase

> Use the qwen-swarm skill. Repo: /home/superinodez/src/raptor-lite. Build Phase N of Raptor Lite exactly
> as `docs/PLAN.md` §11 Phase N describes. First write every card body (template: `docs/PLAN.md`
> Appendix B) into `docs/cards/PN.md`, commit it to main, and show me the card graph. Then create the
> cards (build → cross-review → integrate → phase gate), subscribe #kanban to each, and report.

### 10.8 One-time prerequisites (you, before Phase 0)

```bash
sudo apt-get install -y build-essential pkg-config libssl-dev clang cmake mold python3-dev python3-venv mingw-w64 libfontconfig1-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libx11-dev libxcursor-dev libxrandr-dev libxi-dev libgl1-mesa-dev curl libtool autotools-dev automake bsdmainutils bison
```
```bash
cargo install sccache --locked --no-default-features
```
```bash
cargo install cargo-deny cargo-fuzz --locked
```
```bash
cargo install cargo-about --locked --features cli
```
```bash
rustup toolchain install nightly --profile minimal && rustup target add x86_64-pc-windows-gnu
```
```bash
mkdir -p ~/src/raptor-lite ~/git && git init --bare -b main ~/git/raptor-lite.git
```

Then copy this file to `~/src/raptor-lite/docs/PLAN.md`, make the first commit, and start Phase 0. P0-01
commits `.cargo/config.toml` with `[build] rustc-wrapper = "sccache"` so worktrees share compiled
dependencies.

> Status 2026-10-25: repo, local origin, first commit, cargo tools, nightly and the Windows target are done.
> Only the `apt-get` line (needs your sudo password) remains.

---

## 11. Phases and cards

Notation: **A** = lane A, builder `worker-gpu0`, reviewer `worker-gpu1`. **B** = lane B, builder
`worker-gpu1`, reviewer `worker-gpu0`. Every build card gets a review card `<ID>-R`. `-I` = integrate,
`-G` = phase gate (both on `worker-gpu1`). Parents list only true dependencies; `Px-G` means "previous
phase gate".

### Phase 0 — Foundations and spikes (de-risk the three unknowns: GhostRider binding, legacy BLS + quorum selection, regtest quorums)

| ID | Lane | Parents | Scope | Done when |
|---|---|---|---|---|
| P0-01 | B | — | Workspace bootstrap: 12 crate stubs + `xtask`; `rust-toolchain.toml` (1.95.0, MSRV 1.93), edition 2024, workspace lints, `clippy.toml` disallowed types (+ `allow-unwrap-in-tests = true`), `deny.toml`, `deps-allowlist.toml`, `.cargo/config.toml` (`rustc-wrapper = "sccache"`); `AGENTS.md` (Appendix A verbatim); split §3 into `docs/spec/`; `.cards/` owns-files mechanism; `xtask gate card` / `gate workspace`, `deps-check`, `unsafe-check`, `owned-check`, `vectors lock` / `vectors check`; **pre-wire every other `xtask` subcommand in this plan as a dispatcher** to a crate-owned bin/example or `tools/` script (so lane A never edits `xtask/`); `.gitignore` (`/target`, `.worktrees/`); MIT `LICENSE`; `origin` remote. | `cargo xtask gate workspace` green on stubs |
| P0-02 | A | P0-01 | `rl-ghostrider`: vendor Core's GhostRider sources exactly as `contrib/ghostrider-py/setup.py` lists them (hash manifest), C shim, `pow_hash()`; build `ghostrider-py`; `tools/vectors/ghostrider/` generator (2,000+ mainnet headers via ElectrumX); benchmark example `crates/rl-ghostrider/examples/gr_bench.rs`. Writes ADR-0002 (PoW policy constants from measured hashes/s per thread). | all GR vectors pass; builds for `x86_64-unknown-linux-gnu` and `x86_64-pc-windows-gnu` |
| P0-03 | B | P0-01 | `tools/regtest/build-raptoreumd.sh` (develop@458a069, idempotent, cached). | `raptoreumd --version` prints 2.0.4.x from the cache path |
| P0-04 | A | P0-01 | BLS + ChainLock spike: `tools/vectors/capture_p2p.py` (handshake; `mempool` to get the node's best-ChainLock `inv`, `getdata` it — height 1,122,354, none newer exist; `getmnlistd` for the quorum set at its sign height; save raw); `rl-bls` over `dash-pkc`; Rust test verifies that ChainLock with §3.9 selection. Writes ADR-0003 (BLS backend). | captured clsig verifies; 1-bit tamper fails; selection picks the quorum that verifies |
| P0-05 | B | P0-03 | `tools/regtest/rl_env.py` + `xtask regtest …` (§9.3). | `xtask regtest up` reaches a ChainLocked block and an IS-locked tx within 10 min, twice in a row |
| P0-06 | B | P0-01 | Contract freeze: implement `rl-primitives::{encoding,hash,network,events}`; signatures + docs for all §3 types (`unimplemented!()` bodies allowed only here, tracked by a P1 checklist); `rl-core/src/api.rs` per §4.7. Writes ADR-0001 (layering). | compiles; `missing_docs` clean; reviewer (A) signs off the contract |
| P0-07 | A | P0-05, P0-06 | Vector corpus v1 (all §9.2 sets; live captures of sporks/mnlistdiff/clsig use P0-04's `capture_p2p.py`) + LOCK; pick the mainnet watch set (`test-vectors/mainnet/watch.json`). | `xtask vectors check` green; each folder has a README with provenance |
| P0-I, P0-G | B | all reviews | Integrate; gate profile P0 = G1 + ADRs present. | `phase-0` tag |

### Phase 1 — Primitives

| ID | Lane | Parents | Scope | Done when |
|---|---|---|---|---|
| P1-A1 | A | P0-G | Header (hash, compact target ↔ U256, chainwork), block decode, merkle root, `PartialMerkleTree`. Fuzz `header`, `pmt`. | `headers/`, merkleblock vectors |
| P1-A2 | A | P0-G | Special payloads: CbTx v2, `CFinalCommitment`, SML entry + hash, `mnlistdiff`, ProTx payloads (decode). | `mnlistdiff/` round-trip bytes identical |
| P1-A3 | A | P0-G | `rl-p2p::codec`: framing + all §3.10 messages + unknown passthrough. Fuzz `p2p_frame`. | captured-message round-trips |
| P1-B1 | B | P0-G | Tx/TxIn/TxOut/OutPoint, v3 type framing, txid, `CFutureTx`, asset payloads, inputs hash. | `tx/` all types round-trip + txid |
| P1-B2 | B | P0-G | Script, P2PKH/P2SH, asset transfer suffix (exact `IsAssetScript`), `CAssetTransfer`, addresses/WIF per network, `raptoreum:` URI. | `assets/`, address, URI vectors |
| P1-B3 | B | P1-B1, P1-B2 | Legacy sighash (incl. `vExtraPayload`), RFC 6979 low-S ECDSA sign/verify. | `sighash/` re-signs byte-identical |
| P1-I, P1-G | B | reviews | | `phase-1` |

### Phase 2 — Chain sync ‖ keys and store

| ID | Lane | Parents | Scope | Done when |
|---|---|---|---|---|
| P2-A1 | A | P1-G | Peer connection + `PeerManager` (§5.3), SOCKS5, address book, DNS/curated/cached seeds. | regtest handshake; mainnet-ro ≥ 3 handshakes in 30 s |
| P2-A2 | A | P1-G | `headers.dat` + `chain.sqlite`, checkpoint format/loader, `HeaderChain` (linkage, chainwork, ChainLock-pinned fork choice). | proptest random forks |
| P2-A3 | A | P2-A2 | DGW v3 + pre-DGW rule; `next_work_required`. | `dgw/` exact |
| P2-A4 | A | P2-A2 | PoW policy engine (§5.5) on rayon, cancellation, audit mode. | invalid PoW in tip window always rejected |
| P2-A5 | A | P2-A1, P2-A3, P2-A4 | Header sync driver (segmented parallel), progress events, tip agreement (§5.13); checkpoint generator bin `crates/rl-spv/src/bin/gen_checkpoints.rs` behind `xtask gen-checkpoints` (two sources + header-merkle roots + Core list check). | mainnet-ro sync timed and reported; regtest follows tip |
| P2-B1 | B | P1-G | `rl-store`: schema, migrations, vault (§6.2), DB backup. | wrong password fails; migration test |
| P2-B2 | B | P1-G | Keychain: BIP39 12–24 + passphrase, BIP32/44 per network, gap mgmt, watch-only (xpub or address list), imported keys. | `keys/` exact |
| P2-B3 | B | P2-B2 | Importers: `dumpwallet` (all line types), WIF, birthday. Fuzz `dumpwallet`. | `dumpwallet/` vectors |
| P2-B4 | B | P2-B1, P2-B2 | `rl-core` runtime v0 + `rl-cli` v0 (`create`, `restore`, `import`, `address`, `xpub`, `--json`). | `assert_cmd` tests |
| P2-I, P2-G | B | reviews | Gate adds `mainnet-ro` (headers part) + bench (startup, header sync). | `phase-2` |

### Phase 3 — Verification and discovery ‖ transaction engine → working CLI wallet

| ID | Lane | Parents | Scope | Done when |
|---|---|---|---|---|
| P3-A1 | A | P2-G | SML sync (§3.8, §5.6), quorum history, persistence. | mainnet roots match; regtest diff chain |
| P3-A2 | A | P3-A1 | ChainLock verifier + `clsig` handling + pinning + live-mode detection (§5.7). | `clsig/` vectors; live regtest CL; regtest with spork 19 off and mainnet both report "not live" |
| P3-A3 | A | P2-G | Sporks: fetch, signature verify, store, spork 22 decode. | `sporks/`; tampered rejected |
| P3-A4 | A | P2-G | Hardened bloom scanner (§5.8). | regtest: all txs to 60 addresses over 300 blocks found; mainnet-ro watch-only = Electrum oracle |
| P3-A5 | A | P3-A1, P3-A4 | Mempool + `isdlock` verification + IS live-mode detection (§5.9). | regtest IS lock verified; tamper rejected; with spork 2 off nothing waits for a lock |
| P3-B1 | B | P2-G | Ledger + state machine (§6.3) with `FINALITY_DEPTH` 6, balances (§6.4), reorg rollback. | proptest event sequences keep invariants |
| P3-B2 | B | P3-B1 | Coin selection + fees + change/dust (§6.5). | proptest never selects excluded coins |
| P3-B3 | B | P3-B2 | Builder + signer + draft/confirm + broadcast/rebroadcast (§6.6, §5.9). | regtest node accepts; local re-verify |
| P3-B4 | B | P3-A2, P3-A5, P3-B3 | `rl-core` spv↔wallet wiring + CLI v1 (`sync`, `balance`, `history`, `receive`, `send`, `status`, `peers`). | regtest E2E, sporks 2/19 on: receive → Instant → Confirmed → Final (ChainLock); sporks off (= mainnet): receive → Pending → Confirmed → Final at 6; send; reorg via `invalidateblock` |
| P3-I, P3-G | B | reviews | Gate adds full `mainnet-ro` + `mainnet-spend` (self-send). **You create/fund the test wallet before this gate.** | `phase-3` |

### Phase 4 — Raptoreum features and accelerators

| ID | Lane | Parents | Scope | Done when |
|---|---|---|---|---|
| P4-A1 | A | P3-G | `rl-electrum` + verified adapter + checkpoint-proof fast restore (§5.11). | mainnet-ro fast restore = P2P scan |
| P4-A2 | A | P3-G | Peer/privacy hardening (smartnode peers, seed generator bin in `rl-p2p` behind `xtask gen-seeds`, partitioned filters, stats). | 8 peers across ≥ 4 /16s; stats in report |
| P4-A3 | A | P4-A1 | Asset metadata resolver (§6.8). | regtest + mainnet samples resolve; unverified path flagged |
| P4-B1 | B | P3-G | Futures send/receive/countdown (§6.7) + CLI `future send` / `future list`. | regtest: premature spend rejected by node, mature accepted (blocks and mocktime paths) |
| P4-B2 | B | P3-G | Assets hold (§6.8) + CLI `assets`. | regtest asset received, balance + NFT ranges correct |
| P4-B3 | B | P4-B2, P4-A3 | Asset send + CLI `asset send`. | regtest accepted; bad decimals refused locally |
| P4-B4 | B | P3-G | `rl-services` (§6.10), toggles, SOCKS5. | mocked HTTP tests; zero network in unit tests |
| P4-I, P4-G | B | reviews | Gate adds mainnet Future self-test (once) + asset self-transfer if held. | `phase-4` |

### Phase 5 — Slint GUI

| ID | Lane | Parents | Scope | Done when |
|---|---|---|---|---|
| P5-B0 | B | P4-G | `docs/slint-cookbook.md`, `theme.slint`, component kit, UI test harness (§7.5). | every cookbook snippet compiles + has a UI test |
| P5-A1 | A | P4-G | App shell: threading, router, event→VM throttling, toasts, lock screen. | UI tests: navigation, lock/unlock |
| P5-A2 | A | P5-A1, P5-B0 | Onboarding: create/verify/password, restore, import, services screen. | UI flows on regtest core |
| P5-B1 | B | P5-A1, P5-B0 | Home, Activity, Tx detail. | UI tests |
| P5-A3 | A | P5-A2 | Send (RTM + Future), review sheet. | UI tests incl. fee breakdown + Future warning |
| P5-B2 | B | P5-B1 | Receive (QR, URI), labels, address book. | UI tests |
| P5-A4 | A | P5-A3 | Assets screen, NFT detail, IPFS preview, asset send. | UI tests |
| P5-B3 | B | P5-B2 | Settings, backup, About (`AboutSlint`). | UI tests |
| P5-I, P5-G | B | reviews | Gate adds UI suite + screenshots in report + GUI startup timing (reported) and RAM budget. | `phase-5` |

### Phase 6 — Hardening and release candidate

| ID | Lane | Parents | Scope | Done when |
|---|---|---|---|---|
| P6-A1 | A | P5-G | Fuzz campaign (10 min/target) + proptest expansion; findings → fix cards. | no open crashers |
| P6-A2 | A | P5-G | Performance pass vs §2.3, header pruning, startup profiling. | `bench --check` green |
| P6-B1 | B | P5-G | Packaging: Linux AppImage + `.deb`; Windows `x86_64-pc-windows-gnu` zip + NSIS installer (built in WSL). macOS left to CI after GitHub push. | artifacts run on your Windows host and in WSLg |
| P6-B2 | B | P5-G | Release engineering: SHA256SUMS + minisign, CHANGELOG, user guide, SECURITY.md, threat model, THIRD_PARTY_LICENSES, Slint license check. | docs complete |
| P6-I, P6-G | B | reviews | Full G2 + tag `v1.0.0-rc.1` (the workspace version is `1.0.0-rc.1`, and `cargo xtask dist` builds a release only from a tree tagged `v<workspace version>`). CHANGELOG: `[Unreleased]` becomes `[1.0.0-rc.1] - <date>`. | RC tag |
| P6-R1 | B | P6-G | Release day (Michael 11-25: rc for the P6-G gate and tag, 1.0.0 after the final gate). Bump the version to `1.0.0`, text only: the Cargo files and `Cargo.lock`, `THIRD_PARTY_LICENSES.html`, README's Status line, SECURITY.md's supported-versions row, the CHANGELOG heading (`[1.0.0-rc.1]` becomes `[1.0.0] - <date>`) and this PLAN. The release-day tag is `v1.0.0` (docs/RELEASE.md). | tag `v1.0.0` |

Totals: 50 build cards, 50 reviews, 14 integrate/gate cards (plus fix cards).

---

## 12. After v1

1. **v1.1** Asset create/mint (root/sub, unique, IPFS reference, owner signatures, 100 RTM fee UX).
2. **v1.2** Smartnode tools: collateral lock, reward tracking, ProTx status; later ProRegTx wizard.
3. **v1.3** Hardware wallet (Raptoreum maintains `trezor-firmware-rtm`; check its state first).
4. **Upstream PR to Raptoreum Core: serve BIP157/158** (the filter index already exists in-tree). Then add a
   compact-filter backend: better privacy, simpler scanning.
5. **v2** Android (Slint Android backend + `rl-core` unchanged), then iOS.
6. Embedded Tor (arti), multisig/P2SH receive, PSBT, sign/verify message, paranoid mode (verify LLMQ
   commitment signatures, full PoW audit).

---

## 13. Risks

| Risk | Likelihood | Mitigation |
|---|---|---|
| GhostRider C/C++ doesn't build cleanly for Windows-gnu / ARM | Medium | P0-02 builds both targets first; portable fallbacks in `slow-hash.c`; macOS arm64 handled in CI later. |
| ChainLocks and InstantSend not produced on mainnet (verified 2026-10-26) | Certain | Finality = 6 PoW-verified confirmations + tip agreement (§5.13); all post-checkpoint headers PoW-verified (§5.5); live-mode detection switches both back on automatically if the network resumes. |
| `dash-pkc` legacy BLS is beta / API churn | Medium | Exact pin + vendored copy; vectors from the best mainnet ChainLock and regtest; FFI fallback to Core's `dashbls`. |
| Quorum-selection subtleties (offset, scan order) | Medium | Verified in P0-04 against the best mainnet ChainLock (height 1,122,354) and live regtest ChainLocks, before any sync code exists. |
| Thin peer bootstrap (1 DNS address, empty fixed seeds) | High | Curated seed list, cached peers, smartnode peers, Electrum as discovery fallback. |
| Bloom privacy is weak by nature | Certain | High fp rate, partitioned filters, SOCKS5; BIP157 upstream PR. |
| Upstream consensus changes (active `develop`) | Medium | `xtask upstream-watch` at every phase gate (Appendix D); vectors re-captured on change. |
| ElectrumX stale on assets | Medium | Accelerator/oracle only; all data proven. |
| Spork-driven fees change | Low | Read live spork 22; show the fee in review. |
| Mainnet test funds exposed to workers | Accepted | Small balance, caps, gate-only spend tests (§8.4). |
| Model quality drift (Slint, crypto edge cases) | High | Vectors first, machine-enforced rules (§9.6), small cards, evidence-based cross-review, cookbook. |
| Testnet removal | Medium | Not used. |

---

## 14. Defaults I picked (change them before Phase 0 if you disagree)

- Mnemonic length 24 by default; gap limit 50; Electrum fast restore off by default but offered on the
  Restore screen; fiat currency USD; auto-lock 10 min; fp rate 2 %; `TIP_WINDOW` 720 (to be finalized by
  ADR-0002); `FINALITY_DEPTH` 6 (Core's rule, confirmed by you 2026-10-26); `CL_LIVE_WINDOW` 24 blocks;
  `MIN_TIP_PEERS` 3.
- `rust-toolchain` pinned to 1.95.0 (what WSL has); MSRV 1.93 (what Windows has).
- Windows dev builds cross-compiled from WSL (`x86_64-pc-windows-gnu`); release builds later in GitHub
  Actions.
- GitHub owner for the update check: fill in at P4 (`<you>/raptor-lite`).

---

## Appendix A — `AGENTS.md` (P0-01 copies this verbatim into the repo root)

```markdown
# AGENTS.md — rules for every Raptor Lite worker

You are building Raptor Lite, a Rust light (SPV) wallet for the Raptoreum network.
Your card body tells you what to build, which files you own, and which spec files to read.
Do not read the whole repo. Do not read docs/PLAN.md unless your card says so.

## Hard rules
1. Edit only files matching your card's "Owns" globs (also in .cards/<ID>.owns). Need more? Comment and
   kanban_block with reason "needs-scope".
2. Never edit test-vectors/ unless your card is a vector card. Never delete, weaken, or #[ignore] a test
   to get green. Never add todo!()/unimplemented!() outside P0-06.
3. No new dependencies unless the card lists them; add them to deps-allowlist.toml in the same commit.
4. unsafe is forbidden except in crates/rl-ghostrider/src/ffi.rs.
5. Library code: no unwrap/expect/panic on data from network or disk; return typed errors (thiserror).
6. Do not use bitcoin::{Transaction, Block, Address, Network, ScriptBuf, …}. Raptoreum has its own types in
   rl-primitives. Allowed from the bitcoin crate: bip32, secp256k1, hashes, base58.
7. A `Hash256`/`Hash160` always holds Core's internal (wire) bytes; `Hash256::of` is the natural sha256d
   digest. Only `Display`/`FromStr`/`to_display_hex`/`from_display_hex` reverse. Never reverse a hash
   anywhere else. When unsure about byte order, find a vector.
8. Secrets (words, seeds, keys, passwords) never go to logs, errors, Debug output, or test snapshots.
9. Never run mainnet spend tests (they need RL_ALLOW_MAINNET_SPEND, which only the phase gate sets).
10. Work only in your worktree. Never commit to main, never push, never touch another worktree.
    Sole exception: a review card whose verdict is CLEAN merges its branch into main and pushes
    main to local origin, exactly as its body says.
11. If the spec and Raptoreum Core (develop@458a069) disagree, Core wins: implement Core's behaviour and add
    an entry to docs/spec/ERRATA.md in your commit.

## Loop
1. Read the card, then the spec files it names (docs/spec/*), then at most the source files it names.
2. Write or wire the vector tests first. Run them; watch them fail.
3. Implement until `cargo xtask gate card --crate <crate> --card <ID>` is green.
4. Commit: "[<ID>] <crate>: <what>" + body + trailer "Card: <ID>".
5. kanban_complete with a 3-line summary and the last 20 lines of the gate output.

## Commands
- cargo xtask gate card --crate <crate> --card <ID>
- cargo test -p <crate> <filter>
- cargo xtask regtest up|status|mine N|fund ADDR AMT|down     (regtest node for E2E)
- cargo xtask vectors check

## Subagents (shared GPU — max 2 per card, one at a time, short prompts)
Good: spec cross-check of a diff; "write 5 tests that should fail"; recompute 3 expected values; triage one
failing test. Bad: "implement the module"; open-ended exploration.

## When stuck
After 3 failed attempts at the same error: write down what you tried in the card comment, commit WIP on
your branch, and kanban_block with reason "needs-split" or "needs-human".
```

---

## Appendix B — Card body template (example filled in)

```markdown
# P2-A3 — rl-spv: Dark Gravity Wave v3 difficulty

Lane A · builder worker-gpu0 · reviewer worker-gpu1 · parents: P2-A2
Repo root: /home/superinodez/src/raptor-lite
Worktree: /home/superinodez/src/raptor-lite/.worktrees/p2-a3-dgw
Setup: git -C /home/superinodez/src/raptor-lite worktree add -b swarm/p2-a3-dgw .worktrees/p2-a3-dgw main

## Goal
Implement `next_work_required` exactly as Raptoreum Core's GetNextWorkRequired (src/pow.cpp @ 458a069):
min-difficulty prefix, Bitcoin-style retarget below nPowDGWHeight, DGW v3 (60-block window) after.

## Owns (only these)
crates/rl-spv/src/pow/difficulty.rs
crates/rl-spv/src/pow/mod.rs            (add `pub mod difficulty;` only)
crates/rl-spv/tests/dgw_vectors.rs

## Read
docs/spec/03-difficulty.md
crates/rl-primitives/src/block.rs        (CompactTarget, U256 helpers — do not modify)
crates/rl-spv/src/chain/header_meta.rs   (HeaderMeta — do not modify)

## Contract (must match exactly)
pub fn next_work_required(last: &[HeaderMeta], params: &PowParams) -> CompactTarget
// `last` = up to the 61 most recent headers, oldest first; tip is last.

## Tests that must pass
- test-vectors/dgw/mainnet_2100.json: every expected nBits matches
- test-vectors/dgw/mainnet_0_200.json: early-chain rules
- proptest: result never exceeds powLimit; deterministic

## Definition of done
`cargo xtask gate card --crate rl-spv --card P2-A3` green; one commit; kanban_complete with gate tail.

## Out of scope
Header storage, PoW hashing, networking.

## Subagent suggestion
Spec cross-check: give docs/spec/03-difficulty.md + your diff; ask for discrepancies only.
```

---

## Appendix C — `reports/PHASE_N_REPORT.md` template

```markdown
# Phase N report — <date>
Commit: <sha> · Tag: phase-N · Gate profile: P<N>

## Result: GREEN | RED
| Suite | Result | Duration | Notes |
|---|---|---|---|
| fmt / clippy / doc | | | |
| unit + property tests | passed/total | | |
| vectors (LOCK verified) | | | |
| regtest E2E | | | |
| mainnet-ro | | | tip height, peers, ChainLock height |
| mainnet-spend | | | txids, fees spent, balance after |
| bench vs targets (measured) | | | table |
| fuzz smoke | | | targets × 60 s |
| upstream watch | | | changed files since 458a069 |

## Merged cards
<ID — title — builder — review rounds>

## Open issues / blocked cards
## Screenshots (P5+)
## What to try yourself (optional)
```

---

## Appendix D — Upstream watchlist (`cargo xtask upstream-watch`)

Diff `Raptor3um/raptoreum` `develop` against the pinned commit for: `src/chainparams.cpp`,
`src/primitives/`, `src/pow.cpp`, `src/hash_selection.*`, `src/hash.h`, `src/cryptonote/`, `src/crypto/sph_*`,
`src/evo/`, `src/llmq/`, `src/assets/`, `src/future/`, `src/consensus/tx_verify.cpp`,
`src/consensus/tx_check.cpp`, `src/script/interpreter.cpp`, `src/script/script.*`, `src/bloom.cpp`,
`src/protocol.*`, `src/version.h`, `src/spork.*`, `src/net_processing.cpp`, `src/wallet/rpcdump.cpp`,
`src/hdchain.cpp`. Any change → the phase report flags it and the orchestrator asks you before the next
phase.

---

## Appendix E — Sources

- Raptoreum Core: https://github.com/Raptor3um/raptoreum (`develop` @ `458a069`; files cited inline)
- Raptoreum docs (wallets, bootstraps, troubleshooting, futures): https://github.com/Raptor3um/learn-raptoreum
- Official ElectrumX fork: https://github.com/Raptor3um/electrumx-RTM ; server list:
  https://github.com/KomodoPlatform/coins/blob/master/electrums/RTM
- Dash Rust libraries: https://github.com/dashpay/rust-dashcore (CC0) ·
  https://github.com/dashpay/base-sdk (`pkgs/pkc`, MIT; `dash-pkc` on crates.io)
- Dash DIPs: DIP-0004 (simplified MN list), DIP-0006/7 (LLMQ), DIP-0008 (ChainLocks), DIP-0010 (IS)
- BIP37 (bloom filters), BIP32/39/44, Electrum protocol 1.4: https://electrum-protocol.readthedocs.io/
- Slint 1.18: https://slint.dev (license: Royalty-free Desktop, Mobile, and Web Applications License)
- Live probes (2026-10-25): P2P handshake + `getsporks` against the DNS-seed node; Electrum
  `server.version` + `blockchain.headers.subscribe` against x1/x2.raptoreum.com
- Local setup: `D:\Qwen3.8-27B\README.md` (two-GPU Hermes swarm), skill `qwen-swarm`
