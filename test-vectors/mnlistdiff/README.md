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
