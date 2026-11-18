# test-vectors/sml/ — SML state snapshot fixtures

## snapshot-<height>.bin

A serialized `SmlState` blob (the same format the wallet stores in the
`sml_snapshots.state` column — `rl_spv::sml::store::SmlStore`, format
version 0): `u32 version | u32 height | 32B block hash (stored bytes) |
varint n_entries × SmlEntry (151B) | varint n_types × (u8 llmq_type,
varint n × var_bytes(raw commitment))`.

### snapshot-1460256.bin — provenance (card P6-W5a)

- **Height:** 1460256 — mined ~2026-10-28 (`getblock` time 1793146748,
  3 weeks before the commit; RTM mainnet block time ~2 min, so "weeks"
  are ~15 k blocks).
- **Block hash (display):** `15d85b9fc49246a6bb80f11194776cdf88856b73f09d43aa2ac69e4ece5ed71a`.
- **Source:** the operator's synced local mainnet node
  (`raptoreumd` @ 458a069, datadir `~/.cache/raptor-lite/p0-04-node`),
  queried read-only: the display hash from its JSON-RPC
  `getblockhash` (127.0.0.1:18776), the full list as one zero-base
  `mnlistdiff` plus the height's header over its local P2P port
  127.0.0.1:18775 (no public peers touched; the node was never stopped).
- **Content:** 1023 smartnode entries, 56 quorums across 4 LLMQ types,
  173,957 bytes. Both coinbase roots (smartnode-list Merkle root +
  quorum-commitment-set root) were verified against the block's header
  with `rl_spv::sml::apply_diff` at creation.
- **Consumer:** `mainnet-ro` section 4's incremental check
  (`sml_probe --from-snapshot`) applies one incremental diff to
  `height − 50`, then 50 per-block diffs to `height` (= `tip − 8`) —
  the restart path a real wallet takes after being closed for a while
  (Fable P5 028 item 2). The committed height must stay behind the
  chain tip for that to work; at the block rate above it stays valid for
  months.
