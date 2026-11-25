# Security policy — Raptor Lite

Raptor Lite is a light (SPV) desktop wallet for the Raptoreum (RTM) network.
A bug in a wallet can cost real funds or expose secrets, so we take security
reports seriously. This policy says how to report a vulnerability, which
versions we support, and what is in and out of scope.

## Supported versions

| Version line | Supported |
|---|---|
| **1.0.x** (current line — `1.0.0-rc.1` as of this writing; see README) | Yes — security fixes are released for the 1.0.x line |
| Pre-release builds before the 1.0 line | No |

## Reporting a vulnerability

Please report vulnerabilities **privately**, through the private security
advisory facility of this project's GitHub repository:

- Open the repository's **Security** tab and choose **Report a
  vulnerability**, or
- maintainers: *Settings → Code security and analysis → Security advisories
  → New draft advisory*.

The advisory is the only reporting channel. **Do not open a public issue or
pull request for a security problem** — it would expose the weakness before
a fix exists.

A useful report includes:

- the affected version (the `Status:` line in README),
- the component (crate or screen) you believe is affected,
- steps to reproduce — a regtest reproduction is especially welcome; the
  repo ships a local harness (`cargo xtask regtest up|down`),
- any proof of concept you have (never include real seeds or passwords).

### Response target

We aim to acknowledge receipt within **7 calendar days** and to keep you
updated as the investigation proceeds. We will work with you on a fix and
on coordinated disclosure before publication.

## Scope

**In scope**

- every crate in this workspace (`crates/rl-*`): the sync/verification
  stack (`rl-spv`), the transaction engine and ledger (`rl-wallet`),
  storage and the encrypted vault (`rl-store`), the Slint GUI (`rl-gui`),
  the CLI (`rl-cli`), and the core runtime (`rl-core`);
- release artifacts built from a tagged commit (signatures, `SHA256SUMS`,
  installers — PLAN §8.3);
- the vendored C source for GhostRider PoW (`rl-ghostrider`) and the
  vendored legacy BLS crate `vendor/dash-pkc` (wrapped by `rl-bls`) — if
  the flaw is upstream, we will also report it upstream.

**Out of scope**

- Raptoreum Core itself (an upstream project — report to its maintainers);
- third-party services the wallet talks to (full nodes, Electrum servers,
  DNS seeds) — we cannot secure your node;
- limits documented in [docs/THREAT-MODEL.md](docs/THREAT-MODEL.md) (bloom
  filter privacy leaks, Electrum completeness, finality without ChainLocks,
  secrets in memory while unlocked) — unless your report shows a deeper
  flaw than the one documented;
- denial of service, social engineering, phishing, and physical access to a
  machine while the wallet is unlocked. The app limits what such a person
  can do, but these are mitigations, not guarantees: sending needs an open
  5-minute sending window, the "Ask again before sending" switch (on by
  default) keeps that window, and two-step unlock (2FA) asks for an
  authenticator code to unlock and to open the window. Two-step unlock
  protects the app on this computer, not a copy of the wallet file (see
  [docs/THREAT-MODEL.md](docs/THREAT-MODEL.md) §2 and §5.7);
- behaviour that is unreachable on mainnet.

## Notes

This codebase was built by a two-GPU LLM swarm under machine-enforced gates
(golden vectors, fuzzing, dependency allow-list, secret scans — PLAN §9).
Reports showing that a gate missed something are especially valuable.
If you believe you have found a way to move someone else's funds, or to
recover a vault's secrets at rest, treat your report as critical.
