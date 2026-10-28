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

### 2026-10-27 — mainnet chain name: freeze said "raptoreum"; Core's canonical `-chain` is "main" (card: P0-06-F2)
Spec:  docs/spec/01-networks.md names its columns "mainnet"/"regtest" and never specifies a
        `-chain` value, so no spec line contradicts Core here; the divergence was in the frozen code.
Core:  src/chainparamsbase.cpp:15 `const std::string CBaseChainParams::MAIN = "main";` and
        `CreateBaseChainParams` (:63–74) accepts only main/test/devnet/regtest, throwing
        "Unknown chain" otherwise. "raptoreum" appears in Core only as an RPC module category
        (rpc/*.cpp) and a BIP39 word — never as a chain name. (develop@458a069)
Action: rule 11 — `Chain::name()` (crates/rl-primitives/src/network.rs) now returns "main" for
        mainnet (regtest stays "regtest"), which also makes the existing doc comment
        ("Canonical name as used in Core config (`-chain`)") true, and the `Chain::Mainnet`
        variant doc now names `main` too. No spec value changed; spec 01 keeps its
        "mainnet"/"regtest" column headers.

### 2026-10-27 — compact-target mantissa: Core masks to 23 bits (Dash lineage), not Bitcoin's 24 (card: P1-A1)
Spec:  docs/spec/02-headers-pow.md says the compact target (`nBits`) follows
        "Bitcoin-style" rules ("compact encoding rules as in Bitcoin
        (`CheckProofOfWork`)").
Core:  Raptoreum's `arith_uint256::SetCompact` (src/arith_uint256.cpp,
        develop@458a069, Dash lineage) masks the mantissa to **23 bits**
        (`nCompact & 0x007fffff`) where vanilla Bitcoin keeps 24
        (`& 0x00ffffff`); `GetCompact` is the inverse. For exponents ≥ 36 the
        256-bit shift overflows to a zero target, the same as Bitcoin's
        uint256 behaviour for those inputs. (develop@458a069)
Action: implemented `target_from_bits` with Core's 23-bit mask
        (crates/rl-primitives/src/block.rs). Spec 02 is not in this card's
        owns list, so its wording is unchanged; the divergence is recorded
        here per rule 11.
