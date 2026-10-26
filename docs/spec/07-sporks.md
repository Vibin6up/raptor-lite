<!-- 3.7 — verbatim from docs/PLAN.md §3.7 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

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
