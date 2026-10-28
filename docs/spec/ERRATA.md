# ERRATA — spec deviations discovered during implementation

When an implementation reveals that a `docs/spec/*.md` document disagrees with
Raptoreum Core (develop@458a069), Core wins (AGENTS.md rule 11). Each entry
records: what the spec said, what Core does, what we implemented, and (when
the owning card's scope allows) the spec fix.

Format per entry:

```
### YYYY-MM-DD — <one-line title> (card: <ID>)
Spec:  docs/spec/<file>.md <line/section> says: "<quote or paraphrase>"
Core:  <what develop@458a069 actually does, with source file/line>
Action: <what we implemented + whether the spec was corrected in-card>
```

## Entries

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
