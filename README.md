# Raptor Lite

A fast, light, self-verifying desktop wallet for the Raptoreum (RTM) network.
Rust core, Slint UI, light-client (SPV) sync over P2P with ChainLock verification.

Status: **1.0.0-rc1** — release candidate; see [CHANGELOG.md](CHANGELOG.md).

- User guide: [docs/USER-GUIDE.md](docs/USER-GUIDE.md) (install, first run, restore, send, assets, settings, troubleshooting, CLI reference)
- Changelog: [CHANGELOG.md](CHANGELOG.md)
- Releases are checksummed and minisign-signed — verify a download with
  `tools/verify-release.sh` (User Guide, *Verify your download*).
- Master plan: [docs/PLAN.md](docs/PLAN.md)
- Security policy: [SECURITY.md](SECURITY.md) (how to report a vulnerability, supported versions)
- Threat model: [docs/THREAT-MODEL.md](docs/THREAT-MODEL.md) (what the wallet proves and trusts, known limits)
- Built by a two-GPU Hermes swarm (`worker-gpu0` = lane A chain, `worker-gpu1` = lane B wallet/app);
  workers follow `AGENTS.md` (created by card P0-01).

License: MIT (added by P0-01). Made with Slint.
