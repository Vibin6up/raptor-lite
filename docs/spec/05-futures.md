<!-- 3.5 — verbatim from docs/PLAN.md §3.5 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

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
