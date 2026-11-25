# Changelog

All notable changes to Raptor Lite are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Two-step unlock (2FA): a code from an authenticator app at every unlock and for the
  sensitive actions, with a reset for a lost phone (the recovery words, or a reset code for a
  wallet made from imported keys).
- The sending window: sending needs a 5-minute window that the code (two-step unlock on) or the
  password opens; **Ask again before sending** in Settings → Security turns it off.
- The padlock in the top bar locks at once, and its tooltip shows the time left; **Lock now** on the
  Security page and on the review sheet.
- **Tools** in the navigation: **Back up the wallet file (encrypted)**, saved with the system's
  Save dialog and restored with **Restore from a backup file** on the welcome screen;
  **Export transactions** (a CSV file of a date range); and **Input consolidation**, which
  combines many small coins into a few large ones (also `rl-cli consolidate`).
- Settings → Time: a 12-hour or 24-hour clock and a manual time zone. Times are local, and a
  transaction's time shows the zone's short name.
- Settings → Network: **Show peers on Home** (on by default); Electrum certificates are pinned
  on first use, and a changed one is refused until you press **Trust the new certificate**.
- Send: **Send again at Priority (2 sat/vB)** after the network refuses a send for its fee.
- Explorer links in a transaction's detail (on by default, mainnet only), with a one-time notice.

### Changed

- A new password must meet the password rule: at least 12 characters, an upper-case and a lower-case
  letter, a number and a special character, and not a common password. Existing wallets still
  unlock with their old password.
- The SOCKS5 proxy is now a switch, **Use a SOCKS5 proxy**, off by default, above an address box
  prefilled with Tor's default; the address is used only while the switch is on. A proxy set in
  an older `gui.toml` stays on.
- Fee presets: **Minimum** (1 sat/vB, the default) and **Priority** (2 sat/vB), or a custom
  rate.
- The backup file uses format version 2, sealed with the wallet password: a changed file is
  refused, and backups from early test builds can't be restored.
- Release verification: an unsigned release no longer passes `tools/verify-release.sh` — it exits
  3 ("checksums ok, NOT signed"); `--allow-unsigned` accepts checksum-only verification. The
  minisign public key comes from the argument or `packaging/minisign.pub`, never from inside the
  release directory (a planted key is ignored). Only the Raptor Lite release key id is accepted:
  another key exits 1 unless `--allow-other-key` (test builds only).
- The `.deb` also depends on `libdbus-1-3` and `tzdata`, recommends `xdg-desktop-portal | zenity`,
  and keeps its licence list under `/usr/share/doc/raptor-lite/`.
- `cargo xtask dist` builds a release only from a clean tree tagged `v<version>`; `--allow-dirty`
  makes a test build that is never signed.

## [1.0.0-rc1] - 2026-11-17

Raptor Lite is a fast, light (SPV), self-verifying desktop wallet for the Raptoreum (RTM)
network: a Rust core, a Slint UI, and light-client sync over P2P with GhostRider
proof-of-work verification, smartnode-list and ChainLock/InstantSend checks. No full node is
needed — the wallet keeps working if the Electrum servers disappear.

### Added

- Desktop wallet app (Slint UI) with Home, Activity, Transaction detail, Futures, Assets,
  Asset detail, Receive, Send, Address book and Settings screens, in light and dark themes
  down to a 480×360 window.
- A scriptable command-line front-end (`rl-cli`) with `--json` output and typed exit codes.
- Wallet creation: a 24-word BIP39 mnemonic shown once, a vault password, and a
  three-word verification step.
- Restore and import: a private full-history restore over P2P, a verified Electrum fast
  restore, or an import from a `dumpwallet` file, a WIF key or an account xpub; a restore
  birthday bounds how far back the scan goes.
- Receiving: the next unused receive address, with optional address-book labels.
- Sending: RTM spends with fee presets or a custom sat/vB rate, a fiat-amount mode, a review
  sheet, and broadcast over P2P with a relay echo.
- Futures (type-7 locks): send RTM now that the receiver can spend only after a set number
  of blocks or a set time, with the spork-22 special fee shown before you confirm; a list of
  locks with the unlock countdown.
- Assets: per-asset holdings (fungible and unique), asset transfers behind a verified-metadata
  gate, and optional IPFS asset previews.
- An address book: named contacts you can add, edit and delete.
- Balances: available (with an optional fiat value), pending, and locked (futures).
- Activity: a searchable, filterable transaction history with an Instant/Final legend and
  paging; a transaction detail with a fee breakdown.
- Settings: Network (peers, SOCKS5 proxy, Electrum on/off and servers), Security (change
  password, auto-lock idle minutes, show the backup words), Services (RTM price, update
  check, IPFS previews), currency, explorer links and theme.
- A lock screen and auto-lock after a set number of idle minutes.
- Optional, fail-closed online services: a live RTM price (CoinGecko), an update check
  (GitHub — nothing is ever downloaded) and IPFS asset previews.
- SOCKS5/Tor proxy support: with a proxy set, every connection (P2P, Electrum, services) goes
  through it and none connect direct.
- Packaging: a Linux AppImage and `.deb`, and a Windows `x86_64-pc-windows-gnu` zip plus an
  NSIS installer.

### Security

- A vault password protects the keychain; the words appear on screen only with your password,
  and there is no file export — the words are the backup.
- Self-verifying sync: headers are checked against GhostRider proof-of-work, embedded
  checkpoints, the smartnode list and ChainLocks; a mainnet tip is Final only when peers agree
  on it.
- Verified Electrum: a fast-restore answer is proven against the wallet's own headers before it
  is used.
- Secrets are erased from memory, never written to logs or error output, and never appear in
  test snapshots.
- Strict decoding of network data; the only unsafe code is the isolated GhostRider FFI, and all
  dependencies are allowlisted.
- Payment URIs and addresses parse into Raptoreum's own types, and amounts are percent-encoded
  on re-render so a parsed URI always re-parses.

### Known limitations

- Bloom-filter privacy: P2P scanning uses BIP37 filters, so the peers it talks to learn the
  wallet's watched outpoints (and see a deliberately high false-positive rate). Use a proxy for
  stronger privacy; embedded Tor arrives after v1.
- Private (P2P) restore and old futures: a private restore can miss futures and asset
  transactions older than about a day — the network does not put those transaction types in
  filtered blocks — and a coin an old future spent can still read as spendable. If such a wallet
  used them, restore in Fast mode.
- Speed targets are recorded, not enforced: new-wallet sync (under 15 s), full-history P2P
  restore (under 10 min) and Electrum fast restore (under 30 s) are soft targets measured
  against live peers. As of this release, a new wallet and a full-history P2P restore take
  longer than their targets, and a fast restore runs close to 30 s (sometimes over); the
  measured numbers are in `docs/perf/`. Peer and network conditions are outside the
  client's control.
