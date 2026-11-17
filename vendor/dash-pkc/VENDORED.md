# Vendored: `dash-pkc` 0.2.0-beta

This directory is the crates.io `dash-pkc` package at version `0.2.0-beta`,
vendored so the beta BLS crate on the consensus-critical ChainLock / isdlock
path (ADR-0003) cannot move under the pin or disappear from crates.io before v1
(Fable F31).

- **Version:** `0.2.0-beta`
- **Source:** crates.io [`dash-pkc`](https://crates.io/crates/dash-pkc) — upstream
  repository https://github.com/dashpay/base-sdk (`pkgs/pkc`, MIT).
- **`.crate` sha256:** `cc1610019433a13282d011a7294bf661d2937990f2cea01b28b3f3695583611a`
  — equals the `checksum` recorded for `dash-pkc` in the workspace `Cargo.lock`.
  **This is the fidelity anchor**: it is the sha256 of the canonical published
  artifact, and it is what proves the vendored source is exactly the pinned
  release.
- **Vendored:** 2026-11-17 (P6-W3a).
- **License:** MIT (see `LICENSE`).

## Fidelity / formatting note (important)

At vendor time the directory was a **byte-identical** copy of the extracted
registry source (`diff -r vendor/dash-pkc ~/.cargo/registry/src/*/<this>/` was
empty apart from this `VENDORED.md`). The on-disk `.rs` files were then
**rustfmt-normalized** so the crate satisfies the repo's `cargo xtask gate`
`fmt` step (`cargo fmt --check`, which in this virtual workspace also covers
local path-based dependencies).

- The normalization is **whitespace/formatting only** — indentation, line
  wrapping, and blank lines. No logic, identifiers, literals, or byte of the
  algorithm changed. It is deterministic and reproducible: fetch
  `dash-pkc 0.2.0-beta.crate` (sha256 above), extract it, and run `cargo fmt`
  to reproduce these files exactly.
- Because of that, a final `diff -r` against the unformatted registry source
  shows formatting-only deltas. The provenance of the *code* is pinned by the
  `.crate` sha256 above, not by a byte-for-byte on-disk match.
- `LICENSE`, `README.md`, `CHANGELOG.md`, `Cargo.toml`, `Cargo.toml.orig`,
  `Cargo.lock` and the non-`.rs` files are byte-identical to the registry
  source (rustfmt does not touch them).

## How it is consumed

The workspace root `Cargo.toml` references it as a **path dependency**:
`dash-pkc = { path = "vendor/dash-pkc", version = "=0.2.0-beta", features = ["bls", "portable"] }`.
Cargo resolves `dash-pkc` from this directory (the manifest version `0.2.0-beta`),
so `Cargo.lock` shows the same version with no registry `source`/`checksum`.
The `version` requirement is retained so `cargo xtask deps-check` (which requires
a `version` on every inline-table dep and compares it against
`deps-allowlist.toml`) still passes unchanged.

`deny.toml` documents that this crate's source is a local path; cargo-deny 0.20.2's
`sources` check does not flag local path sources (verified: `cargo deny check`
→ "sources ok"), and its license (MIT), advisories and bans are still checked.

## Transitive dependencies

Only the `dash-pkc` **package** itself is local. Its transitive dependencies
(`dash-num`, `dash-types`, `blst`, `secp256k1`, `subtle`, `thiserror`, `zeroize`, …)
remain ordinary crates.io registry dependencies in `Cargo.lock`. dash-pkc has **no**
path dependencies missing from crates.io: its upstream monorepo (`../num`,
`../types`, `../dev`) publishes `dash-num` / `dash-types` to crates.io and they are
pulled from the index; `dash-dev` is a dev-dependency of the upstream workspace only,
not of the published crate. No additional crate needed vendoring.
