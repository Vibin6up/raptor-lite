<!-- 3.15 — verbatim from docs/PLAN.md §3.15 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

### 3.15 Checkpoints in Core

`{5145, 64c9cc82…1d9b}, {35000, b4fb191f…414f}, {61900, c146fc62…f25c}, {394273, 0dc274a2…dc04},
{1352257, 4cd8ad75…6c97}`; `nMinimumChainWork` at 1352257 = `0x…1995158ec834f2`. Raptor Lite embeds its own
denser table (every 10,000 blocks, §5.4) and checks it contains all of Core's.
