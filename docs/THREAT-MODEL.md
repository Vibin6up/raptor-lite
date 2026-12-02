# Raptor Lite — Threat Model

What the wallet protects, who we assume is hostile, what the software
**proves** versus what it **trusts**, and the known limits in plain words.
Companion to PLAN §8 (Security) and PLAN §5.12 (attacker table). Every claim
names the PLAN section or the code it rests on.

## 1. Assets

| Asset | What losing it means | Where it lives |
|---|---|---|
| Seed (BIP39 words) and derived keys | Whoever has them controls every account derived from the seed | Encrypted vault blob in `wallet.sqlite` (PLAN §6.2; `crates/rl-store/src/vault/`); in process memory only while unlocked (§5.5 below) |
| Vault password | Unlocks the vault — and thus the seed | Never stored; a key is derived from it with Argon2id and the per-store salt (m = 64 MiB, t = 3, p = 1; ADR-0005, `crates/rl-store/src/vault/kdf.rs`), after NFC normalisation for vaults written since P6-V09. A new password must meet the PLAN §6.2 rule (12+ characters, upper, lower, number, special; not common, not the wallet's name — `crates/rl-core/src/password_rule.rs`) |
| Balance correctness | A hostile peer could turn a fabricated payment Confirmed/Final, or hide a real one | Ledger in `crates/rl-wallet/src/ledger/`; status rules in PLAN §5.13 |
| Privacy | An observer learns which of your addresses are active, their amounts, and when you use the wallet | The watch set inside the BIP37 filter (PLAN §3.11, §5.8). Every peer also learns the app and its version from the P2P user agent (`raptor-lite/<version>`): normal for a wallet, and it names the software, not you. Input consolidation (Tools) writes a link onto the chain itself: combining coins proves to anyone who reads the chain that their addresses have one owner. An unused destination address keeps the combined coin apart from the addresses you have already shared; the review sheet says so before anything is signed (finding 039, PLAN §6.5) |

## 2. Adversaries (PLAN §8.1)

| Adversary | What it can attempt |
|---|---|
| One lying peer | Withhold txs, serve junk or a fake chain, inflate a tip announcement (PLAN §5.12); together with a peer in another part of the network (/16), refuse a send so the app undoes it and frees its coins (§5.8, PLAN §5.9) |
| Eclipse attacker (all peers hostile) | Feed a private chain with real-looking headers (PLAN §5.12) |
| Malicious Electrum server, or an attacker on the path to it | Withhold history, lie about the mempool (PLAN §5.11–5.12). An attacker on the path can no longer swap a server's TLS certificate after the wallet's first connection to it (keys pinned, P6-V31); that first connection is still trusted (the curated servers ship their pins). A key the app ships for a curated server stays accepted even after the user trusts a new one, so a shipped key is retired only by a new release (P6-X08) |
| Network observer | See that you use Raptoreum, correlate your addresses via the bloom filter (PLAN §5.12) |
| The block explorer site (only after you click an explorer link) | Learn the transaction or address you looked up, with your IP address and browser fingerprint, and link several lookups to each other. The wallet itself sends nothing: the system browser makes the request, so the SOCKS5 setting does not apply. Explorer links are on by default (mainnet only), a one-time notice at the first click says this, and the Settings switch turns them off (PLAN §7.2, finding 019) |
| The online services, while they are on (the RTM price and the update check are on by default; IPFS previews ask first) | Learn your IP address and when the wallet runs: the price source (CoinGecko) at each price fetch, GitHub at the update check (once a day), and the IPFS gateway (`https://ipfs.io` by default) when you open an asset preview. Each request also names the app and its version (the user agent); the price request names the currency, and the gateway learns which preview you opened. None of them learns your addresses or balance. With "Use a SOCKS5 proxy" on they go through the proxy; Settings → Services (or `rl-cli services set`) turns each one off (PLAN §6.10, finding 332; `crates/rl-services/src/lib.rs`) |
| Malware on your machine | Read the screen, capture input, dump process memory — out of scope beyond encryption at rest and auto-lock (PLAN §8.1) |
| Someone at the keyboard while the wallet is unlocked (a colleague, a visitor, a remote-desktop session) | See balances, history, addresses and labels. Send while the 5-minute sending window is open: an unlock opens it, and so does a send confirmed with the code (Two-Factor Authentication (2FA) on) or the password (off); sends inside it need nothing more, and nothing extends it. With "Ask again before sending" off there is no window: they can send everything until the wallet locks (auto-lock after 1–60 idle minutes, §5.5). With 2FA on, a closed window opens with the code alone, so someone who also holds the owner's phone can send. Not without the password (and the code when 2FA is on): show the words, change the password, make a backup file, turn the switch off, turn 2FA off. The window, the switch and 2FA are mitigations, not guarantees: physical access to an unlocked machine stays out of scope ([SECURITY.md](../SECURITY.md)). The padlock and "Lock now" end the session, close the window and drop every draft still awaiting confirmation at once (a send already broadcasting keeps its coins held; findings 011, 066 and 104, PLAN §4.7, §5.7 below) |
| Someone who can change the wallet file but does not know the password (a backup or data folder restored from somewhere untrusted, a synced or shared folder, another account on this computer) | Swap the plain account-xpub row, or plant address rows, so that new receive addresses belong to them. Caught at the next unlock: the row is checked against the vault and a mismatch refuses the unlock (`WalletFileChanged`; the lock screen says the file "was changed outside Raptor Lite"); unlocked, addresses come from the wallet's own keys (finding 047, PLAN §6.2; `crates/rl-core/src/wallet_runtime.rs`). Limit: an address shown while the wallet has not been unlocked in this run is not yet checked (`rl-cli receive` on a locked wallet prints a note saying so). They cannot turn off "Ask again before sending" or 2FA: both live inside the vault. They can reset the plain wrong-code counter and last-used code step (PLAN §6.2), but the password is checked before any code, and with the password they could open a copy anyway |
| Supply-chain compromise | Tampered dependencies or vendored C code (PLAN §8.3) |
| Our own build process | Code written by LLMs under gate control (PLAN §8.1, §13) |

## 3. What the wallet proves

Everything in this section is enforced by code, not by trust:

1. **Header PoW.** Every new header and every header within the last
   `TIP_WINDOW = 720` blocks passes full GhostRider verification before it
   counts toward "synced"; every other post-checkpoint header is verified
   in the background, newest first, and a tx becomes Final only once every
   header from the newest checkpoint through its 6th confirmation has passed
   (PLAN §5.5; PoW in `crates/rl-spv/src/pow/`). The audit watermark
   `pow_verified_through` is a real height, not the tip (fix of Fable P3
   finding F15; `crates/rl-spv/src/sync/driver.rs`).
2. **Confirmation proofs.** A filtered block confirms a tx only after its
   merkle proof verifies against the stored header's merkle root (PLAN §5.8;
   `crates/rl-spv/src/scan/scanner.rs`). A mempool peer's unsolicited
   `merkleblock` gets the same check before a tx may move to Mined (fix of
   Fable P3 finding F14; `crates/rl-spv/src/mempool/watch.rs`).
3. **Full blocks for hidden types.** v3 txs of type 6–10 (quorum commit,
   futures, assets) appear in no filtered block at all (Core
   `src/merkleblock.cpp:37-49`, develop@458a069; `docs/spec/ERRATA.md`
   2026-11-04). They confirm only through full-block fetches whose txid root
   must equal the stored header's root (`verify_full_block`,
   `crates/rl-primitives/src/block.rs`; the hidden-tx catch-up in
   `crates/rl-core/src/spv.rs`).
4. **Finality.** `FINALITY_DEPTH = 6` confirmations (PLAN §5.13;
   `crates/rl-wallet/src/ledger/mod.rs`), with every header up to the 6th
   confirmation PoW-verified, on a tip that ≥ 3 handshaked peers on ≥ 2
   distinct /16 networks agree on (PLAN §5.13;
   `crates/rl-spv/src/sync/tip_agreement.rs`). A verified live ChainLock
   finalizes a block immediately (PLAN §5.7; `crates/rl-spv/src/chainlock/`)
   — but see §5.3.
5. **Electrum facts.** When the optional Electrum accelerator is on, a tx
   counts only after its `get_merkle` branch verifies against a header we
   hold, or against the header-merkle root embedded with the newest
   checkpoint (PLAN §5.11; `crates/rl-electrum/src/lib.rs`).
6. **Local integrity.** Signatures are re-verified after signing, and built
   txs are re-parsed before confirm (PLAN §8.2). All network decoding is
   length-capped (message ≤ 32 MB, bounded PMT depth) and fuzzed (PLAN §8.2);
   `unsafe` exists only in the `rl-ghostrider` FFI (PLAN §8.2; enforced by
   the gate's unsafe check).

## 4. What the wallet trusts

Trust is minimized and named:

- **Checkpoints.** Headers before the newest embedded checkpoint had their
  PoW fully verified at build time (`gen-checkpoints`, PLAN §5.5, §9.2).
- **DIP4 quorum keys.** Trusted because `merkleRootQuorums` is committed in
  a coinbase inside our verified header chain (PLAN §5.6).
- **Peers as data sources.** A peer can lie about what *exists* but cannot
  forge the proofs in §3 (PLAN §5.12).
- **Consensus semantics.** The wallet verifies the cryptographic layer (PoW,
  merkle proofs, quorum signatures) and structural validity, and relies on
  Core-compatible consensus rules as implemented in `rl-spv`. A missing or
  wrong consensus rule is a software bug — report it via
  [SECURITY.md](../SECURITY.md).
- **Vendored libraries.**
  - *GhostRider C source* (`crates/rl-ghostrider/vendor/`): Core's PoW
    sources pinned to the exact upstream commit (Core develop @ 458a069)
    with a per-file hash manifest
    (`crates/rl-ghostrider/vendor/HASHMANIFEST.sha256`) (PLAN §8.3).
  - *Legacy BLS* (`vendor/dash-pkc`, wrapped by `rl-bls`): a byte-identical
    copy of the crates.io `dash-pkc 0.2.0-beta` release, pinned by the
    `.crate` sha256 recorded in `vendor/dash-pkc/VENDORED.md`; updates are
    tracked in [UPSTREAM-WATCH.md](UPSTREAM-WATCH.md) (PLAN §13).
- **Bootstrap peers.** A curated seed list and cached peers, because
  mainnet bootstrap is thin (PLAN §13).
- **Your review screen.** The GUI shows balance, recipient and amount before
  you send; a stale display is possible, and the send screen is the last
  human gate.

## 5. Known limits, in plain words

### 5.1 Bloom filters leak which addresses are yours

P2P sync works by telling each peer a filter and receiving *filtered*
blocks — blocks containing only the txs that match (BIP37, PLAN §3.11). By
design this means a peer watching you can learn **which of your addresses
have activity** (though not your seed). We mitigate, not eliminate, this
(PLAN §5.8): a 2 % false-positive rate, filters split across ≥ 2 scan peers
and padded with decoy elements, re-randomized on every reconnect. The
residual leaks we accept rather than mitigate (PLAN §5.12): the scan start
height is your wallet's birthday; BIP37's false-positive budget is small, so
one filter hides only a limited number of elements; and decoys never match,
so a persistent observer can in principle separate real elements from
padding. SOCKS5/Tor (PLAN §5.12) hides *who* is asking, not *what* is asked.
PLAN §13 rates bloom privacy "weak by nature — Certain".

### 5.2 Electrum proves facts, not completeness

The Electrum accelerator's Settings switch is off by default, so steady-state
sync is P2P only (PLAN §5.11). The GUI's restore-from-words and import screens
preselect **Fast** (P6-X63b, Michael 11-27: "they will prefer the speed of
electrum and they should be steered to it"): unless the user picks Private, that one
first scan asks the Electrum servers, even with the switch off. The servers
then see the user's IP address and the addresses the wallet asks about (a VPN
or the SOCKS5 setting hides the IP; the addresses are what Fast trades for
speed). The card says so in those words before the user starts. When no
server connects within 10 s the scan falls back to P2P on its own and the
screen says so. When on, every fact
it reports is cryptographically proven (§3.5), so a malicious server cannot
forge a confirmed tx. What it cannot prove is **completeness**: a server can
silently leave history out. Detection is a cross-check, not a guarantee —
the second independent server's scripthash status hashes are compared with
the first's; a mismatch raises `ElectrumDisagreement` and the wallet falls
back to the P2P scan; if the second server is unreachable the restore stands
with a warning (PLAN §5.11). Transport is plain TCP (the 50001 port family,
no certificate) or TLS. No public CA is consulted; instead each server's
TLS key is pinned on first use (P6-V31, finding 010 layer 2): the leaf's
SPKI SHA-256 is recorded in `<data_dir>/electrum-pins.txt` (the curated
servers ship theirs, several keys per server allowed, P6-X08; a shipped
key always passes), and a key outside every pin is refused — the server
is handled like an unreachable one — until the user trusts it in Settings
→ Network after a confirm step (`crates/rl-core/src/electrum_pins.rs`).
The first connection to a non-curated server is still trusted, but only
once its key is saved: a pin file that can't be written refuses the
server rather than trusting it unrecorded. P2P remains the source of
truth.

### 5.3 Mainnet has no working ChainLocks or InstantSend — Final means 6 PoW-verified confirmations

Mainnet produces no ChainLocks and no InstantSend locks (verified
2026-10-26; PLAN §13 rates this "Certain"). Consequence: nothing is ever
finalized by a quorum signature. A tx becomes **Final** after **6
confirmations**, every header through which PoW-verified (§3.1, §3.4), on a
tip the peers agree on — the same standard Core's own wallet uses
(`FINALITY_DEPTH = 6`, PLAN §5.13). The wallet runs live-mode detection
(`CL_LIVE_WINDOW = 24` blocks, PLAN §5.7) and switches back to
ChainLock/InstantSend finality automatically if the network starts producing
them again. Until then, an eclipse attack must mine every block it feeds at
real GhostRider difficulty — hard, but the main residual risk of the design
(PLAN §5.12).

### 5.4 Old futures (and asset) txs are hidden from filtered blocks

Core builds filtered blocks from tx types 0–5 only (`src/merkleblock.cpp:37-49`,
develop@458a069; `docs/spec/ERRATA.md` 2026-11-04). Futures (type 7) and
assets (types 8–10) therefore **never appear in a filtered block, even when
the peer's filter matches them** — `RawTx::hidden_from_filtered_blocks()`
(`crates/rl-primitives/src/tx.rs`) names the gap. The wallet compensates: a
hidden tx seen in the mempool triggers full-block fetches for the range it
could have been mined in, and after a scan the full blocks of the scan range
that can hold one are read too (`plan_hidden_catchup`,
`crates/rl-core/src/spv.rs`). On mainnet (owner decision 2026-11-29) those are
the blocks of a built-in list, `crates/rl-core/src/hidden_heights_mainnet.bin`
(2,638 blocks up to `LIST_END` = 1,484,000, built from Core's block files by
`cargo xtask hidden-list`; a test pins its SHA-256), and every block above
`LIST_END`. The list only says what to read: each block is proved against the
stored header, so a wrong list cannot add a transaction; one that leaves a
height out hides that block's transactions. On other chains the last
`CATCHUP_FULL_BLOCKS = 720` heights are read, and a futures or assets tx older
than that, one the wallet has never seen in the mempool, is not found; the
wallet warns once about the unchecked remainder.

### 5.5 Secrets live in process memory while unlocked

At rest, the mnemonic, passphrase and imported WIFs sit in the
`wallet.sqlite` vault blob, together with the 2FA secret, the
hash of the reset code, the reset record (when and how 2FA was
last reset, kept until it is turned on again), the "Ask again before
sending" flag and a copy of the account xpub (payload version 2,
`crates/rl-store/src/vault/secrets.rs`):
Argon2id (m = 64 MiB, t = 3, p = 1; ADR-0005)
derives a 32-byte key that encrypts them with XChaCha20-Poly1305 under a
fresh 24-byte nonce per write (PLAN §6.2; `crates/rl-store/src/vault/`).
On disk the wallet is also protected from **other local users on the same
host** (PLAN §8.1 scopes host malware; another unprivileged user is a
weaker attacker that file modes cover): on Unix the data dir, the per-chain
dir and `wallets/` are created `0700`, and `wallet.sqlite` and `gui.toml`
are `0600` — tightened right after create, and `wallet.sqlite` is
re-checked on open (a too-permissive file is fixed and one line is logged)
(P6-F006 item 1; `crates/rl-core/src/core.rs`, `crates/rl-store/src/db.rs`,
`crates/rl-gui/src/vm/mod.rs`). On Windows `%APPDATA%` is per-user already,
so no change.
In memory, secret types are `Zeroizing`/`SecretString` with no `Debug` or
`Display` (PLAN §6.2); card P6-W1 extended zeroization past the vault
boundary (mnemonic words/seed, dumpwallet buffers — Fable P3 finding F3).
The remaining limit, in plain words: **while the wallet is unlocked, the key
material exists in process RAM.** A memory dump, OS swap, or host malware
reading another process during the unlocked window can recover it; this is
not mitigated — PLAN §8.1 puts host malware out of scope beyond encryption
at rest and auto-lock. What bounds the exposure: auto-lock after the idle
minutes set in Settings → Security (10 by default, 1–60; a hand-edited
`gui.toml` value outside that range is clamped at load), and at once when
the computer resumes after a gap of more than 60 s (sleep or suspend). Idle
means no key press, click or edit; moving the mouse or hovering does not
count (`crates/rl-gui/src/vm/mod.rs`, `crates/rl-gui/src/config.rs`;
finding 011). The padlock in the top strip and "Lock now" lock at once.
Each lock wipes the keys, closes the sending window and drops every draft
still awaiting confirmation (a send already broadcasting keeps its coins
held; §5.7). Also: zeroization at the vault boundary and on lock (P6-W1), and v1
never copies a seed or WIF — there is no copy button for them (PLAN §6.2).
The GUI toolkit's strings are not zeroized: a typed password or code lives
in the GUI process "until the field is cleared" (freed, not wiped). Every
password and code box is cleared right after its call and when its screen
is left or the lock screen shows, and a password box exposes no readable
copy of its text (P6-V01; Fable 001/009). The same holds for the 2FA
setup page's QR image, setup key and reset code (§5.7).

### 5.6 A backup file is private, even though it is encrypted

The wallet backup (`Core::backup_wallet`, finding 065 A; PLAN §4.7) is a copy
of `wallet.sqlite` in an envelope authenticated with the wallet password
(format version 2, ADR-0005), so a file changed after it was made does not
restore, and a version 1 file from an early test build is refused (P6-X02,
finding 201). The envelope is authenticated, not encrypted. The vault inside
stays encrypted under the wallet password, so no key can be read from the file
without it. But the file also holds **plain wallet data**: every address, the
labels and the address book, the transaction history and the account xpub. The
xpub alone lists every past and future address of the account (finding 047).
So whoever gets a copy learns the whole wallet's balance and history, and can
try passwords against it offline (Argon2id, §5.5, makes each guess slow). Keep
the file as private as the words. On Linux (any Unix) it is created owner-only
(`0600`) from its first byte; on Windows it takes the permissions of the
folder the user picks. The user picks the file in the system's Save dialog
(P6-V48); for a file that is already there the dialog asks before replacing
it, and the app writes the backup to a new owner-only file beside it and
renames that into place, so the old file stays whole until the new one is
complete. A target inside the app's data folder (the live wallet file,
`gui.toml`, the logs), or inside its wallets or chain folder, also when that
folder is linked elsewhere (P6-X43, P6-X51), is refused before anything is
written, and so is one whose folder can't be resolved (P6-X13); `rl-cli
backup` refuses it before it reads the password. The app never logs the file's
path (no path goes into an error, a log line or an event). Making it asks for
the password, and the code when 2FA is on, every time. **2FA does not protect
the backup file**: anyone who has it needs only the wallet password. The file
holds the 2FA secret inside the vault, so the restored wallet keeps 2FA and
asks the code at its unlock, but that is a rule of this app on this computer
(§5.7), not of the file. A restore checks the envelope and the password before
it places anything, and the restored wallet still meets the xpub check at its
first unlock (§2, finding 047).

### 5.7 Two-Factor Authentication (2FA) and the sending window protect this app, not the file

**Two-Factor Authentication (2FA; finding 066, PLAN §4.7).** With it on, the app asks
for a 6-digit code from an authenticator app (TOTP, RFC 6238) at every
unlock, to open each sending window, and always — even inside an open
window — to show the words, change the password, make a backup file, turn
"Ask again before sending" off and turn 2FA off. A code works
once. The wallet has no server: the code's secret sits inside the vault, so
the app can check the code only after the password has opened the vault. It
is a rule the app enforces, not part of the encryption. The Security page
says so under the title, always: "Someone with a copy of your wallet file
and your password can still open it, so keep a strong password."

| Who | Stopped by 2FA? |
|---|---|
| Someone at this computer who learned or watched the password, using Raptor Lite while it is locked | **Yes**: the unlock also needs a current code |
| Someone who guesses the password at the lock screen | **Yes**: they also need the code. Five wrong passwords in a row add a delay (1 s, doubling to 30 s, in memory); wrong codes are counted on disk (4 free, then 30 s doubling to 15 minutes; a restart does not reset it) |
| Someone with a copy of the wallet file, or a backup file, and the password, using their own tool | **No** |
| Someone with the file and no password | No change: the password is the protection (Argon2id, §5.5; the PLAN §6.2 rule, which 2FA does not relax) |
| Someone at the keyboard while the wallet is unlocked | Partly: the sending window and the switch decide what they can send (§2) |
| Malware running as you | **No** |
| Anyone holding the recovery words | **No**: the words restore the wallet anywhere, with no password and no code |

*A lost phone.* No list of recovery codes. A wallet made from recovery
words turns 2FA off with the password plus the words (and the
BIP39 passphrase, if it has one); the words must give the vault's own seed.
A wallet made only from imported keys uses the password plus the one reset
code shown at setup (24 characters; only its hash is stored, in the vault).
A reset does not unlock, counts failures like wrong codes, never says which
input was wrong, and leaves a line on the Security page ("2FA
was turned off with the recovery words on …") until 2FA is on
again, so an owner who did not do it notices. It adds no weakness: the
words already control the wallet, and the reset code has 120 bits. The CLI
asks for codes but cannot set up or reset 2FA.

*A forgotten password (P6-X140; `crates/rl-core/src/password_reset.rs`).* The
lock screen takes the recovery words (and the BIP39 passphrase) and a new
password, without the old one. The words must give the account key the wallet
file already shows (the plain account-xpub row); then the vault is sealed again
from the words under the new password and the old envelope is purged. It needs
no more proof than a restore on another computer, which the words allow anyway,
and it opens nothing by itself: the wallet stays locked. 2FA goes off, because
its secret was in the old vault, and the Security page says so until 2FA is on
again. A wallet that holds an imported private key is refused before anything
is written, because the words could not bring that key back. Wrong words are
not counted: 12 or 24 words have 128 or 256 bits. Someone who can write the
wallet file could swap the xpub row for their own wallet's and reset it with
their words: that destroys the owner's vault (a file they could delete anyway)
and gives them nothing, and the owner's password no longer opens it. Backup
files keep the password they were made with.

*The setup page.* While it shows, the app asks the system to keep the
window out of screenshots and screen recordings. That works on Windows and
macOS only; on Linux nothing stops a screenshot. The page closes after 5
minutes, when it is left and on any lock, and it clears the QR image, the
setup key and the reset code. Core drops the pending secret, zeroised; the
GUI's copies (the QR pixels and the toolkit strings) are freed, not wiped
(§5.5).

**The sending window (finding 011).** Unlocked is not enough to send:
sending needs an open window of 5 minutes. With 2FA on, a
current code opens it (no password); off, the password does. A successful
unlock opens it too. It closes after 5 minutes on its own clock (sleep ends
it; sends, activity and navigation never extend it) and on every lock. The
switch "Ask again before sending" is on by default and lives inside the
vault, so editing the wallet file cannot turn it off. Turning it off needs
the password, plus the code with 2FA on; then an unlocked
wallet sends with no further check until it locks. Core enforces the rule
for the GUI, the CLI and input consolidation alike (`confirm_unlocked`;
`crates/rl-core/src/lock_state.rs`). Each `rl-cli` command unlocks, which
opens the window, and confirms inside it.

### 5.8 A failed send is decided by peer refusals, which carry no proof

A send fails, and the app undoes its record, frees its coins and says "you
can send again", only when every peer it was written to refused it and
those peers sit in at least two parts of the network (/16 address ranges,
for IPv6 the first 32 bits, one vote per range; a refusal that means the
peer already holds this payment or another spend of its coins never
counts; PLAN §5.9, `crates/rl-spv/src/broadcast.rs`). A refusal carries no
proof. Peers in two /16s run by one attacker, two hostnames of one operator
(a hostname counts as its own range; it is not resolved), or a hostile
proxy or local network that answers for every peer can fake a failed send
while the payment still reaches the network. A record the network has
already shown is never undone: that send says "This payment may still go
through" instead. The first payment may still go through, so check
Activity and the recipient before sending again.

## 6. Independent review

An independent model (Claude Fable 5.1) reviewed the wallet read-only at
Phase 3 (31 findings: 1 critical, 1 high, 8 medium — including F14, a single
mempool peer making a fabricated payment Confirmed, and F15, background PoW
audited for at most 61 of every 2000 post-checkpoint headers), Phase 4
(51 findings: 1 critical, 4 high) and Phase 5 (34 findings: 5 high). All
were addressed in follow-up fix cards and re-verified at the phase gates;
the one deliberate deferral, the Electrum TLS trust anchor, is now
trust-on-first-use key pinning (§5.2, P6-V31).
Independent review is part of the build process (PLAN §10.2, §13), and the
Fable finding archives live outside the repo (see the build handoffs).
