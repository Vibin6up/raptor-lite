# Raptor Lite

A fast, light, self-verifying desktop wallet for the Raptoreum (RTM) network.
Rust core, Slint UI, light-client (SPV) sync over P2P with ChainLock verification.

Status: **1.0.0-rc.1** — release candidate; see [CHANGELOG.md](CHANGELOG.md).

- User guide: [docs/USER-GUIDE.md](docs/USER-GUIDE.md) (install, first run, restore, send, assets, settings, troubleshooting, CLI reference)
- Changelog: [CHANGELOG.md](CHANGELOG.md)
- Releases are checksummed and minisign-signed — verify a download with
  `tools/verify-release.sh` (User Guide, *Verify your download*), or by hand with
  `minisign -Vm <file> -P RWRwn3oqPAR87cxIEOgHD4V/7L6jbTON/tsYRhVIpkXZ51koGPj8Tdf6`.
  Release key id: `ED7C043C2A7A9F70`; the key file is
  [packaging/minisign.pub](packaging/minisign.pub) (also published with each release).
- Master plan: [docs/PLAN.md](docs/PLAN.md)
- Release builds: [docs/RELEASE.md](docs/RELEASE.md) (`cargo xtask dist`, the release tree, signing)
- Security policy: [SECURITY.md](SECURITY.md) (how to report a vulnerability, supported versions)
- Threat model: [docs/THREAT-MODEL.md](docs/THREAT-MODEL.md) (what the wallet proves and trusts, known limits)
- Built by a two-GPU Hermes swarm (`worker-gpu0` = lane A chain, `worker-gpu1` = lane B wallet/app);
  workers follow `AGENTS.md` (created by card P0-01).

License: MIT (added by P0-01). Made with Slint.
Built by 6up Labs: https://www.6uplabs.com
