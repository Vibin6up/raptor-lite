<!-- 3.9 — verbatim from docs/PLAN.md §3.9 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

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
> The UI therefore calls an IS lock "Instant" and reserves "Final" for ChainLocked (§6.3).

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
  `chia_h2c.rs` over `blst`) — proven against captured mainnet ChainLocks in Phase 0.
