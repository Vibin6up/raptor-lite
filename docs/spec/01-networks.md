<!-- 3.1 — verbatim from docs/PLAN.md §3.1 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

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

Block time 120 s (mainnet and regtest — Core `consensus.nPowTargetSpacing`; testnet is 60 s). Coinbase maturity 100 blocks. Smallest unit: 1 RTM = 100,000,000 sat.
