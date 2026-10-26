# Protocol spec (split of PLAN.md §3)

One file per §3.x subsection — cards load only what they need. Content is
**verbatim from `docs/PLAN.md` §3**; when this spec and Raptoreum Core
(`develop@458a069`) disagree, **Core wins** and the difference is recorded
in `ERRATA.md` (by the card that found it).

| File | Section |
|---|---|
| `01-networks.md` | 3.1 Networks (magic, ports, genesis, versions, LLMQ types, seeds) |
| `02-headers-pow.md` | 3.2 Headers and proof of work (GhostRider over Core sources) |
| `03-difficulty.md` | 3.3 Difficulty (DGW v3, min-difficulty window) |
| `04-transactions.md` | 3.4 Transactions and signature hashing (v3 payload, sighash, nType table) |
| `05-futures.md` | 3.5 Futures (type 7: serialization, maturity/lockTime triggers, spork-22 fee) |
| `06-assets.md` | 3.6 Assets (types 8–10, transfer outputs, `IsAssetScript` rules) |
| `07-sporks.md` | 3.7 Sporks (signature, activation, IDs, spork-22 decode) |
| `08-smartnode-list.md` | 3.8 Smartnode list DIP4 (mnlistdiff verification order, byte-order gotcha) |
| `09-llmq-finality.md` | 3.9 LLMQ signing, ChainLocks and InstantSend (requestIds, quorum selection, legacy BLS) |
| `10-p2p-messages.md` | 3.10 P2P messages Raptor Lite uses (framing, inv types) |
| `11-bloom.md` | 3.11 Bloom filters (BIP37, seed formula, policy) |
| `12-fees-policy.md` | 3.12 Fees and policy |
| `13-hd-wallets.md` | 3.13 HD wallets and dumps (BIP39/32/44, dumpwallet format, URI scheme) |
| `14-peers-seeds.md` | 3.14 Peers and seeds (preference order, /16 rule) |
| `15-checkpoints.md` | 3.15 Checkpoints in Core (embedded denser table) |
