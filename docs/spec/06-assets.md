<!-- 3.6 — verbatim from docs/PLAN.md §3.6 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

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
