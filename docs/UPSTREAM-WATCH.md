# Upstream watch — third-party dependencies

Third-party (non-Raptoreum-Core) upstream dependencies that sit on a
consensus-critical or supply-chain-sensitive path, and how we pin them so a
release cannot move or disappear under us.

> **Distinct from the Raptoreum *Core* protocol watchlist.** `cargo xtask
> upstream-watch` (PLAN Appendix D, `xtask/src/upstream.rs`) diffs Core
> `develop` against the pinned `458a069` over 22 consensus source pathspecs.
> That list is test-locked to Core `src/…` paths; third-party crates do **not**
> go there. This document is the companion list for external crates.

## Entries

| crate | pin | where | status | why watched |
|---|---|---|---|---|
| `dash-pkc` | `=0.2.0-beta` (features `bls`, `portable`) | workspace dep, **vendored** at `vendor/dash-pkc` | pinned + vendored (P6-W3a) | Beta third-party BLS crate on the consensus-critical ChainLock / isdlock path (ADR-0003; Fable F31). A yanked/retracted release, an API change, or a moved pin would alter the protocol code. Vendoring fixes the bytes (verbatim copy, `VENDORED.md` records the `.crate` sha256); `Cargo.lock` shows the same `0.2.0-beta` from the path. Its transitive deps (dash-num, dash-types, blst, …) stay crates.io deps and are covered by `cargo-deny`. |

## Conventions

- A watched crate that is consensus-critical gets an **exact pin** (`=x.y.z`)
  in `deps-allowlist.toml` plus golden-vector tests (from real network data
  where possible), so a behaviour change is caught before it ships.
- Before v1, a consensus-critical beta / third-party crate gets a **vendored
  copy**: `vendor/<crate>/`, a byte-identical copy of the registry source, with
  a `VENDORED.md` recording version, source, the `.crate` sha256, and the date.
  Clean rebuilds then never depend on crates.io availability or a moved pin.
- The vendored crate is consumed as a **path dependency** (`Cargo.toml`
  `path = "vendor/<crate>"`, `version` retained for `cargo xtask deps-check`);
  `deny.toml` documents that its source is a local path. Its transitive
  dependencies remain registry deps in `Cargo.lock`.
- A watched crate that is *not* yet consensus-critical stays a pinned registry
  dep (no vendoring) and is listed here for awareness.
