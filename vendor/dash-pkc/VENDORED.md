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

## Fidelity (byte-identical)

Every vendored file is a **byte-identical** copy of the extracted registry
source. `diff -rq vendor/dash-pkc ~/.cargo/registry/src/*/dash-pkc-0.2.0-beta`
prints only the two files added by vendoring, listed below; every other file
(`src/**`, `LICENSE`, `README.md`, `CHANGELOG.md`, `Cargo.toml`,
`Cargo.toml.orig`, `Cargo.lock`) matches the `.crate` contents exactly, so the
`.crate` sha256 above pins this directory as well and a later upstream diff or
audit reads cleanly against the registry source.

Files added by vendoring (not part of the published artifact):

- `VENDORED.md` — this document; provenance, fidelity and consumption notes.
- `rustfmt.toml` — holds exactly `disable_all_formatting = true`; rustfmt
  resolves its config from each file's own folder upward, so formatting is
  off for the vendored crate only (the repo's `cargo fmt --check` gate step
  walks local path dependencies) while the rest of the repo stays checked.

## How it is consumed

The workspace root `Cargo.toml` references it as a **path dependency**:
`dash-pkc = { path = "vendor/dash-pkc", version = "=0.2.0-beta", features = ["bls", "portable"] }`.
Cargo resolves `dash-pkc` from this directory (the manifest version `0.2.0-beta`),
so `Cargo.lock` shows the same version with no registry `source`/`checksum`.
The `version` requirement is retained so `cargo xtask deps-check` (which requires
a `version` on every inline-table dep and compares it against
`deps-allowlist.toml`) still passes unchanged.
The crate is **excluded from the workspace** (`exclude = ["vendor/dash-pkc"]` in the
root `Cargo.toml`): cargo makes every path dependency under the workspace root an
implicit member, and as a member its own test modules would be built by
`cargo check --workspace --all-targets` — they import upstream's unpublished
`dash-dev` dev-dependency, which `cargo publish` stripped from the manifest.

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
