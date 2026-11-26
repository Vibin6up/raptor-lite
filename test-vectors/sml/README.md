# test-vectors/sml/ — SML state snapshot fixtures

## snapshot-<height>.bin

A serialized `SmlState` blob (the same format the wallet stores in the
`sml_snapshots.state` column — `rl_spv::sml::store::SmlStore`, format
version 1): `u32 version | u32 height | 32B block hash (stored bytes) |
varint n_entries × SmlEntry (151B) | varint n_types × (u8 llmq_type,
varint n × var_bytes(raw commitment))`, varints in Core's CompactSize form
(P6-F007). A fixture must match the current `STATE_VERSION`:
`rl_spv::sml::store` tests decode the committed blob, so a format change
without a re-encoded fixture goes red in G0.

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
- **Re-encoded to format version 1 (card P6-X32, 2026-11-26):** P6-F007
  raised `STATE_VERSION` to 1, so the v0 blob failed every `sml` run
  ("unsupported SML state format version 0"). The v0 blob (sha256
  `9d3acbda…5354299`) was decoded with the pre-F007 decoder (a690b0e5^)
  and re-encoded with the current `SmlState::serialize`; no varint in it
  falls in the re-framed 128..=252 range, so only the version word
  changed. Same 1023 entries, 56 quorums, 173,957 bytes; both roots
  recomputed equal before and after (smartnode list
  `636092741a604dfb9d7b56081f55f21097e1268d715394a8f96807e8d0046ff0`,
  quorums `e9c97acab09a8bbed6613385575377ed1df2f724c38b95e0969020b1a7def0c6`,
  display hex), and the live `mainnet-ro --only sml` run re-verifies the
  blob through its incremental diff.
- **Consumer:** `mainnet-ro` section 4's incremental check
  (`sml_probe --from-snapshot`) applies one incremental diff to
  `height − 50`, then 50 per-block diffs to `height` (= `tip − 8`) —
  the restart path a real wallet takes after being closed for a while
  (Fable P5 028 item 2). The committed height must stay behind the
  chain tip for that to work; at the block rate above it stays valid for
  months.
