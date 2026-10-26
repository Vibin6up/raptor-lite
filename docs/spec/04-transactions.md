<!-- 3.4 — verbatim from docs/PLAN.md §3.4 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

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
