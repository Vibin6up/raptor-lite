# dgw/

Height -> expected nBits, derived CPU-side from the captured headers in
`headers/` using the exact `GetNextWorkRequired`/`DarkGravityWave` (DGW v3)
algorithm of Raptoreum Core develop@458a069 (src/pow.cpp) with mainnet parameters from chainparams.cpp
(powLimit, nPowDGWHeight=60, DGWBlocksAvg=60, spacing 120s).

- `heights_0_200.json` — heights 0..200 (genesis + BTC-carry + DGW onset).
- `recent_2100.json` — the most recent 2100 heights ending at the captured tip.

Every non-genesis entry is cross-checked against the actual header bits:
verification.match must equal verification.checked (consensus enforces the
schedule, so any mismatch indicates a derivation bug).

Each file carries `source`, `captured_at`, and the parameters used.
