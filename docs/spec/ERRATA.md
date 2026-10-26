# ERRATA — where this spec disagrees with Raptoreum Core

Rule (PLAN §3): when `docs/spec/*` and Core (`develop@458a069`) disagree,
**Core wins**. The worker implements Core's behaviour and records the
difference here so the spec gets corrected.

Format per entry:

```
### <date> — <short title>  (card: <ID>)
Spec:  docs/spec/<file>.md said X
Core:  src/<path> does Y (develop@458a069)
Action: implemented Y; spec file updated in this card.
```

### 2026-10-26 — mainnet block time: freeze code said 60 s; spec and Core agree on 120 s (card: P0-06-F)
Spec:  docs/spec/01-networks.md footer said "Block time 120 s."
Core:  src/chainparams.cpp `CMainParams` sets `consensus.nPowTargetSpacing = 2 * 60` (120 s) (develop@458a069)
Action: spec and Core **agree** on 120 s, so no value change was needed: the frozen
        `Params::MAINNET.block_time_secs` (60, a Bitcoin-default value) was corrected to 120 in
        P0-06-F. Review P0-06-R had cited chainparams.cpp:362 as CMainParams' spacing; that line
        belongs to `CTestNetParams` (class starts at :331) — testnet's spacing is 60. Spec 01's
        footer now names the chains explicitly; no spec value changed.
