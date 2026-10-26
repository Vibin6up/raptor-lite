<!-- 3.3 — verbatim from docs/PLAN.md §3.3 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

### 3.3 Difficulty (`src/pow.cpp`)

`GetNextWorkRequired(pindexLast)`:
1. If `pindexLast.height < nMinimumDifficultyBlocks` → `powLimit`.
2. Else if `pindexLast.height + 1 < nPowDGWHeight` (mainnet 60) → Bitcoin-style retarget
   (`GetNextWorkRequiredBTC`, with min-difficulty rule only when `fPowAllowMinDifficultyBlocks`).
3. Else **Dark Gravity Wave v3** with `DGWBlocksAvg = 60`, target spacing 120 s.

The client starts sync `60` headers before a checkpoint so DGW always has its window. Full-history
restores apply rules 1–2 for the first 60 blocks.
