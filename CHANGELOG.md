# Changelog

All notable changes to Raptor Lite are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.0.0] - 2026-12-03

### Added

- Activity filters by kind (RTM, futures, assets) and by date.
- **25 languages** beside English, picked on the welcome screen or in Settings. They are machine-translated and
  machine-checked; a text without a translation stays English.
- A menu on every transaction row (right-click or the Menu key): details, copy the id, the address or the amount, edit
  the label, open the explorer.
- The Futures page shows the five newest futures you received or sent, and says when none is locked.
- **Import a key or wallet** on the welcome screen lists the five kinds (private key, Core wallet file, dump file,
  xpub, Raptor Lite backup file); each has its own page, and a file is picked with the system's file dialog.
- **Restore from a Core wallet file**: the import form takes Raptoreum Core's `wallet.dat` (up to 4 GB), plain or
  encrypted with its own password. That password can be kept for Raptor Lite when it is strong enough, or a new one
  chosen. Keys made under another coin number by an older Core are found too.
- The import form asks when a private key or an xpub was created, so the scan can start there instead of at the first
  block.
- The time left for every step of an import or restore, and how many payments were read.
- **Forgot your password?** on the lock screen: the recovery words set a new one. Coins, history and labels stay as they
  are; 2FA goes off. Not for wallets with imported private keys.
- Badges for mined coins, smartnode rewards and futures on a transaction's row, with a sentence on hover.

### Changed

- An import or restore ends as soon as the block scan begins: Home shows the balance, a progress bar and the time left
  while the rest goes on behind it.
- A Private import reads every block that can hold a future or an asset transaction, so it finds what Raptoreum Core
  shows.
- Scans are faster: more connections are tried, slow servers are replaced while the scan runs, and dead ones cost
  seconds less.
- A fast import's time limit follows the work, and it says when a server is slow.
- The proof-of-work check uses the processor's AES instructions: more than twice as fast (measured 2.3 times).
- A new wallet starts at a checkpoint of November 2026 (block 1,480,000), so the check in the background is much shorter.
- A peer that does not answer no longer holds up the end of a first sync (up to 40 seconds before).
- The last check before "Synced" uses up to eight processor threads (four before).
- Send all says once per kind what stays in the wallet. A large amount shrinks to fit a narrow window. Home keeps the
  last price for 30 minutes.
- The first-run forms keep the reason for a refusal in view, and say in plain words what was wrong.
- Settings: Language comes first, the colour schemes are the **Palette** (Blue, Ink, Raptoreum Classic), and a service
  switch takes effect as soon as it is changed (no Save button).
- Export transactions and About have a new layout, and the box Receive shows for a wallet of imported keys fits its text.
- The Windows download and the installed app are smaller: the C++ runtime comes without its debug data.
- The welcome screen has three choices: **Create a new wallet**, **Seed word restore** and **Import a key or wallet**.
- A wallet with very many coins no longer fills the scan filters to their size limit, which slowed its later scan
  passes: a coin whose key the wallet holds is found by that key.
- Hashing uses the processor's SHA instructions where it has them, and a scan works out each transaction's id once.
- The translations are stored once inside the app instead of once per language file, and four libraries are built
  with fewer features, so the app is smaller.

### Fixed

- A fast import failed when a block arrived while it ran, or when a payment was mined above the wallet's tip.
- A payment in a block from before the wallet's first header was not proved by a fast import.
- The header store opens again after its data file was lost.
- With no wallet open, a header store older than the app's newest checkpoint goes on from its own tip.
- A wallet folder of a newer version is refused with a plain sentence.
- Activity lists the whole history even when a payment arrives before its first visit.
- The Futures page lists a future you sent only while it is locked.
- The time left shows once there is an estimate, and a short catch-up says it at once.
- The time left keeps its estimate through a slow stretch of blocks, instead of going blank and then showing a far
  too long time.
- A scan over a run of very large blocks no longer drops one server after another: the wait for a slow block grows
  (up to 60 seconds) and goes back to normal after the run.
- **Cancel** on the seed word restore form goes back to the welcome screen (it did nothing).

## [1.0.0-rc.2] - 2026-11-29

A private test build.

### Added

- **Create and mint assets.** **Assets → Create asset** makes a token (name, decimals, amount per mint, number of mints,
  owner and mint address), and **Mint** on an asset you created mints the next amount. The creation and mint fees are
  read from the network and shown in the review. The same in the command line: `rl-cli asset create`, `asset mint` and
  `asset owned`. A restored wallet finds the assets it created and their mints.
- Activity and the transaction detail name a create ("Created asset …") and a mint ("Minted …").
- **Smartnode collateral lock.** A coin of exactly the collateral amount is locked until you unlock it in Tools.
- Coins too small to move economically are frozen when they arrive; Tools lists them while there are any.
- Futures: one **Send as a future**, with blocks or time, and a badge that says when it unlocks.
- A fast (Electrum) import for `dumpwallet` files, WIF keys and account xpubs.
- The address book groups the addresses you send to and your own; About links to 6up Labs and the source.

### Changed

- One scan, then only new blocks: a restart or a short break no longer scans again what was already scanned. The balance
  says when it is not final yet.
- Sending and minting wait until a newly restored wallet's first scan is done.
- A refused send frees its coins; a send another transaction replaced says so.
- Opening a large wallet, its Activity and a fast restore are faster.

### Fixed

- Backup target and CSV export races, a scan that was cut off mid-way, dropped and conflicted sends after a chain
  reorganisation, and many small layout problems at 480×360.

## [1.0.0-rc.1] - 2026-11-27

Raptor Lite is a fast, light (SPV), self-verifying desktop wallet for the Raptoreum (RTM)
network: a Rust core, a Slint UI, and light-client sync over P2P with GhostRider
proof-of-work verification, smartnode-list and ChainLock/InstantSend checks. No full node is
needed — the wallet keeps working if the Electrum servers disappear.

### Added

- Desktop wallet app (Slint UI) with Home, Activity, Transaction detail, Futures, Assets,
  Asset detail, Receive, Send, Address book, Tools and Settings screens, in light and dark
  themes and three colour schemes (a new install starts light, in Blue), down to a 480×360
  window.
- A scriptable command-line front-end (`rl-cli`) with `--json` output and typed exit codes.
- Wallet creation: a 24-word BIP39 mnemonic, a vault password and a three-word verification
  step. The words can be shown again later, only with your password (Settings → Security).
- Restore and import: a private full-history restore over P2P, a verified Electrum fast
  restore, or an import from a `dumpwallet` file, a WIF key or an account xpub; a restore
  birthday bounds how far back the scan goes. A scan that stops while it stores a block's
  payments scans that block again, so no payment is skipped. The same holds when the chain
  reorganises during a scan, even if the app closes before the scan ends. When a scan finds
  new addresses and then stops before it is done (the app closes or the scan pauses), it scans
  those blocks again for them when it goes on. New blocks keep arriving while that
  re-scan waits for peers, and if the wallet can't read where the re-scan starts, the scan stops
  instead of skipping it. A restore or import that reaches back before the block headers the app
  has stored downloads and checks the older headers first, then scans that history; until it is
  scanned, the sync line says "incomplete: history below N not scanned yet" and never Synced.
- Receiving: the next unused receive address, with optional labels.
- Sending: RTM spends with the **Minimum** (1 sat/vB, the default) and **Priority** (2 sat/vB)
  fee presets or a custom sat/vB rate, **Send all**, **Fee included**, a fiat-amount mode (an
  amount typed in fiat is cleared if the price goes away or the currency changes, so it is never
  sent as an RTM amount; turning the mode off changes it into RTM at the current price, and
  turning it on clears an amount typed in RTM), the address book on the Send form, a review sheet
  (a draft that finishes after you left the Send form or the asset's page opens nothing), and
  broadcast over P2P with a relay echo.
  **Send again at Priority (2 sat/vB)** after the network refuses a send for its fee.
- A payment is saved in the wallet before it is sent, so a crash or a closed app during the
  send can't forget it or free its coins. One peer's reject never fails a send on its own: it
  takes rejects from two peers in different parts of the network, and when the peers that
  rejected it share one part, one more peer from another part is asked. A refused send is taken
  back out of the wallet, so you can send again; if it can't be taken out (the network has
  already shown it), the app says the payment may still go through and keeps it, its coins held.
  An unconfirmed send keeps its coins reserved until it confirms, or until it is dropped after
  48 h without a sign of it on the network (never while the scan is paused or behind the newest
  block); the wallet sends it again until then without repeating its messages. This holds after
  a restart and for an unconfirmed send in a restored backup too: it comes back Unconfirmed,
  its coins held, and is not lost.
- The sending window: sending needs a 5-minute window that the code (Two-Factor Authentication
  (2FA) on) or the password opens; with **Ask again before sending** off (Settings → Security)
  there is no window.
- 2FA: a code from an authenticator app at every unlock and for the sensitive actions, with a
  reset for a lost phone (the recovery words, or a reset code for a wallet made from imported
  keys).
- Futures (type-7 locks): send RTM now that the receiver can spend only after a set number
  of blocks or a set time, with the spork-22 special fee shown before you confirm; a list of
  locks with the unlock countdown. **Confirm and send** stays off until the future is built, and
  while **Make this a Future** is off over a built future (the sheet says how to go on); a build
  that fails never turns into a plain payment, and one still running when you leave the sheet is
  dropped.
- Assets: per-asset holdings (fungible and unique), asset transfers behind a verified-metadata
  gate, and optional IPFS asset previews.
- An address book: named contacts you can add, edit and delete.
- Balances: available (with an optional fiat value), locked (futures), maturing and pending, on
  Home and in `rl-cli balance`. Maturing holds new mining and smartnode rewards: they can be
  spent at 101 confirmations (about 3½ hours), as Raptoreum Core's wallet spends them. In
  `rl-cli balance --json`, `future_locked_sats` counts futures only and maturing rewards have
  their own `maturing_sats`. A wallet restored or imported while the app runs shows its rewards
  as available or maturing at once, never as locked. While no price can be had, the fiat line
  shows `≈ —` with a short note, and it comes back by itself; a new currency shows as soon as
  its price arrives.
- Activity: a searchable, filterable, paged transaction history with plain status words
  (**Unconfirmed n/6**, **Confirmed** and the rest) and a legend behind the *i* button; a
  transaction detail with the fee of your own sends, and explorer links (mainnet only, on by
  default) with a one-time notice. Reaching the end of the list loads the next page, also after
  a fast scroll; later pages keep the chosen filter, and a page that fails to load (an asset's
  page on the Assets filter included) is asked again the next time you open Activity or change
  the filter. When nothing could be loaded, the list reads "Couldn't load activity. Open
  Activity page again to retry." Rows on Home and in Activity show their local time
  ("Today - 3:42 PM", "Yesterday - 3:42 PM", "Nov 10 - 3:42 PM").
- **Tools** in the navigation: **Back up the wallet file (encrypted)**, saved with the system's
  Save dialog and restored with **Restore from a backup file** on the welcome screen (also
  `rl-cli backup` and `rl-cli restore-backup`);
  **Export transactions** (a CSV file of a date range, its dates in the time zone the app
  shows; a range from the first transaction starts on the day the file's name shows); and
  **Input consolidation**, which combines many small inputs into a few large ones (also
  `rl-cli consolidate`). One run sends one round of transactions; when the new outputs will
  still be under the threshold, the review says so before the run; then, or while inputs under
  the threshold are still unconfirmed, a run that sent anything ends with a warning to wait for
  its transactions to confirm (usually 1 block) and run the tool again. While a Tools sheet is
  open, the keyboard never lands on the page under it.
- Settings: Network (the peer line, for example "8/8 Peers - 5 Subnets", **Show peers on
  Home** (on by default), the SOCKS5 proxy, Electrum on/off and servers), Security (auto-lock
  idle minutes, **Lock now**, change password, **Ask again before sending**, show the backup
  words, Two-Factor Authentication (2FA)), Services (RTM price, update check, IPFS previews),
  currency, explorer links, theme, colour scheme, Time (a 12-hour or 24-hour clock and a
  manual time zone; times are local, and a transaction's time shows the zone's short name; a
  saved zone this version does not know falls back to the computer's zone and keeps the other
  settings) and **Decimal places** (0 to 8, 2 by default: RTM amounts you browse are rounded
  down, never up, while review and confirm sheets, fees, a transaction's detail, the CSV export
  and `rl-cli` stay exact).
- Messages you must read (a wallet file changed outside Raptor Lite, an Electrum disagreement, a
  send that only one peer took or that a peer rejected, a refused send that may still go
  through) stay on screen until you close them (Escape, or a click on the message); newer
  messages wait behind them, and a routine message never pushes one of them out.
- Electrum certificates are pinned on first use (the curated servers ship with theirs), and a
  changed one is refused until you press **Trust the new certificate**.
- A lock screen and auto-lock after a set number of idle minutes; the padlock in the top bar
  locks at once, and its tooltip shows the time left.
- Optional, fail-closed online services: a live RTM price (CoinGecko), an update check
  (GitHub — nothing is ever downloaded) and IPFS asset previews.
- SOCKS5/Tor proxy support: with **Use a SOCKS5 proxy** on (off by default), every connection
  the wallet makes (peers, Electrum, prices, updates, IPFS) goes through the proxy and none
  connect direct; if the proxy is down, the wallet does not connect. The address box is
  prefilled with Tor's default. Explorer links open in your browser, which does not use the
  proxy.
- Packaging: a Linux AppImage and `.deb` (the `.deb` depends on `libdbus-1-3` and `tzdata` and
  recommends `xdg-desktop-portal | zenity`), and a Windows `x86_64-pc-windows-gnu` zip plus an
  NSIS installer, with SHA256SUMS files signed with minisign. `cargo xtask dist` builds a
  release only from a clean tree tagged `v<version>`; `--allow-dirty` makes a test build that
  is never signed.

### Security

- A vault password protects the keychain. A new password must meet the password rule: at least
  12 characters, an upper-case and a lower-case letter, a number and a special character, and
  not a common password. Existing wallets still unlock with their old password.
- The words appear on screen only with your password. The encrypted backup file holds the
  whole vault, imported keys included, and is sealed with the wallet password (format version
  2): a changed file is refused, and backups from early test builds can't be restored. A backup
  can't be saved inside the wallet's data folder, or inside its wallets or chain folder, also
  when that folder is linked elsewhere (the app and `rl-cli backup` both refuse it; the CLI
  before it reads the password). The CSV export refuses the same folders.
- Every receive address is checked against the wallet's keys before it is shown: if the wallet
  file was changed outside Raptor Lite (an address that does not match, or can't be read), the
  app refuses the address list and says so until you close the message.
- The **Lost your authenticator?** form on the lock screen closes itself and empties its boxes
  after 5 minutes without input.
- Self-verifying sync: headers are checked against GhostRider proof-of-work, embedded
  checkpoints, the smartnode list and ChainLocks; on mainnet a payment counts as six deep
  (**Confirmed**) only on a tip that peers agree on.
- Verified Electrum: a fast-restore answer is proven against the wallet's own headers before it
  is used.
- Secret types are wiped from memory when dropped and at every lock, never written to logs or
  error output, and never appear in test snapshots. The GUI toolkit's text (a password you
  typed) is freed, not wiped (see `docs/THREAT-MODEL.md`).
- Strict decoding of network data; the only unsafe code is the isolated GhostRider FFI, and all
  dependencies are allowlisted.
- Payment URIs and addresses parse into Raptoreum's own types, and amounts are percent-encoded
  on re-render so a parsed URI always re-parses.
- Release verification: an unsigned release does not pass `tools/verify-release.sh` — it exits
  3 ("checksums ok, NOT signed"); `--allow-unsigned` accepts checksum-only verification. The
  minisign public key comes from the argument or `packaging/minisign.pub`, never from inside the
  release directory (a key file passed from inside it is refused). Only the Raptor Lite release key
  itself is accepted, the whole key and not just its id: another key exits 1 unless
  `--allow-other-key` (test builds only).

### Known limitations

- Bloom-filter privacy: P2P scanning uses BIP37 filters, so the peers it talks to learn the
  wallet's watched outpoints (and see a deliberately high false-positive rate). Use a proxy for
  stronger privacy; embedded Tor arrives after v1.
- Private (P2P) restore and old futures: the network does not put futures and asset transactions
  in filtered blocks, so after the scan a private restore reads every block that can hold one in
  full (a built-in list, and every block above its end). A wallet restored with a release candidate
  before this did not: restore it again.
- Speed targets are recorded, not enforced: new-wallet sync (under 15 s), full-history P2P
  restore (under 10 min) and Electrum fast restore (under 30 s) are soft targets measured
  against live peers. As of this release, a new wallet and a full-history P2P restore take
  longer than their targets, and a fast restore runs close to 30 s (sometimes over); the
  measured numbers are in `docs/perf/`. Peer and network conditions are outside the
  client's control.
