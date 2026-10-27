# mnlistdiff/

Mainnet simplified-MN-list diffs captured via `getmnlistd`
(NetMsgType::GETMNLISTDIFF; note the wire name is "getmnlistd", 11 chars max)
against the Raptoreum Core develop@458a069 wire format:

- `full_base0_tip.json` — base = null (0x00..00), target = captured tip: the
  complete current MN list + full quorum commitment set + coinbase CBtx.
- `incremental_base<H>_tip.json` — base = grid anchor ~30 days (43200
  blocks) before the tip, target = tip: deletedMNs / delta list.
- `verification.json` — offline re-computation of the coinbase Merkle roots:
  SML root (entries sorted by proRegTxHash via uint256::Compare — memcmp on
  little-endian hash storage, i.e. reversed display bytes; leaves = SHA256d
  of the 151-byte entry serialization; the coinbase commits to the list AFTER
  the block's own votes, per src/evo/cbtx.cpp BuildNewListFromBlock) must
  equal `cb_tx.merkle_root_mn_list`; quorum root (leaves = SHA256d of each
  CFinalCommitment serialization, grouped by LLMQ type ascending, most
  recent first within a type) vs `cb_tx.merkle_root_quorums`.

CService is 18 bytes (legacy 16-byte CNetAddr + u16 port); entries are 151
bytes; CFinalCommitment carries a u16 nVersion and sentinel-terminated
quorumUpdateVotes. Each file carries `source`, `captured_at`, and the peer.

## Regtest sets (P0-07B)

`regtest_full_base0_tip.json`,
`regtest_incremental_59c1789ab790864e_881f3940d9262036.json` and
`regtest_verification.json` — the same three-part corpus against the
P0-05 regtest env (5 nodes, 4 registered smartnodes + driver-registered
MN, one LLMQ_5_60 quorum): full list from base null, one incremental
diff from the full-capture tip after one more ProTx registration (the
filename embeds the 16-char base/tip hash prefixes), and the offline
re-computation of both coinbase Merkle roots against that regtest tip.
Same root semantics as the mainnet files (SML entries sorted via
uint256::Compare = memcmp on little-endian hash storage; quorum leaves
SHA256d of CFinalCommitment serialization). Regtest heights/hashes are
capture-run-specific and not reproducible across env rebuilds; the
serialization is what downstream tests validate. Provenance in each
file's `source` field (driver + env commit).
