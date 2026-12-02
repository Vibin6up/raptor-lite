# Raptor Lite — User Guide

<!-- The label rule (P6-V29b): bold text in this guide is text the app shows (a button, field,
heading, chip, toggle or status word), written exactly as the app shows it. Use italics for
emphasis and code spans for CLI commands, flags and file names. A bold run-in paragraph heading
ends in "." or ":". crates/rl-gui/tests/it/docs_labels.rs checks every other bold span against
the strings in the GUI's .slint files and its Rust code; its allowlist holds the few bold words
that are not literal app text, each with a reason. -->

Raptor Lite is a desktop wallet for the Raptoreum (RTM) network. It is a *light wallet*: it
verifies the blocks itself (GhostRider proof-of-work, checkpoints, the smartnode list, and
ChainLocks when the network produces them) instead of running a full node, so it stays up to date in seconds and uses very
little disk. A Slint graphical app and a *command-line tool* (`rl-cli`) share the same
wallet. This guide covers both, and prefers the GUI.

> Raptoreum mainnet port is `10226`. One RTM = 100,000,000 sat. Blocks take ~120 s, and a
> payment reads **Confirmed** at 6 confirmations.

---

## Install

There is no install step for the source build — you run a packaged binary. Artifacts are
published for each release.

### Linux

- *AppImage* — `raptor-lite-<version>-x86_64.AppImage`. Make it executable and run it:
  ```
  chmod +x raptor-lite-<version>-x86_64.AppImage
  ./raptor-lite-<version>-x86_64.AppImage
  ```
  It bundles the GUI and `rl-cli`. Two things come from your system: the Save and Open dialogs
  need libdbus plus the desktop portal (`xdg-desktop-portal`) or `zenity`, and local times need
  the zone files in `/usr/share/zoneinfo` (package `tzdata`). With neither a portal nor zenity
  the app says "No file dialog is available. Install xdg-desktop-portal or zenity, then try
  again."
- **`.deb`** — `raptor-lite_<version>_amd64.deb`. Install with your package manager:
  ```
  sudo dpkg -i raptor-lite_<version>_amd64.deb
  ```
  The `.deb` declares the shared libraries the GUI needs, plus `libdbus-1-3` (the Save and Open
  dialogs reach the desktop portal through it) and `tzdata` (local times and zone names). It
  recommends `xdg-desktop-portal` or `zenity`, since one of them draws the dialog. Its
  third-party licence list is at `/usr/share/doc/raptor-lite/LICENSES/THIRD_PARTY_LICENSES.html`.

### Windows

- *Installer* — `raptor-lite-<version>-setup.exe`, an NSIS installer that puts the GUI and
  `rl-cli` on your machine.
- *Portable zip* — `raptor-lite-<version>-windows-x86_64.zip` (`x86_64-pc-windows-gnu`); unzip
  it anywhere and run the GUI or `rl-cli` from that folder. No installer is needed.

The Windows files are not code-signed yet: until the release carries a code-signing certificate,
Windows shows "unknown publisher" and a SmartScreen warning when you run the installer or an
exe. That warning says nothing about whether the file is genuine, so *verify your download
(below) before you run anything*.

### Verify your download

Every release is checksummed and signed with minisign. Each platform has its own checksum file,
`SHA256SUMS-linux` or `SHA256SUMS-windows`, and every artifact and checksum file has a `.minisig`
signature beside it. Download every file your platform's checksum file lists, that checksum file
and all their `.minisig` files into one folder: the script below checks every listed file, so a
folder with only some of them fails.

The release public key is `packaging/minisign.pub` in the source repository, and the same key is
published with each release; never use a key that came inside the download folder. Its public key
line is published in two independent places (the release notes and the project's announcement):
check that both show exactly the key line below, not just its id, before you trust a file.

The release key id is `ED7C043C2A7A9F70`. Its public key line (the second line of
`minisign.pub`) is:

```
RWRwn3oqPAR87cxIEOgHD4V/7L6jbTON/tsYRhVIpkXZ51koGPj8Tdf6
```

*With bash* (Linux, or WSL / Git Bash on Windows):

```
tools/verify-release.sh <dir> [minisign.pub] [--allow-unsigned] [--allow-other-key]
```

It checks every listed artifact against its checksum, then verifies the `.minisig` of each
checksum file and then of each artifact, with the public key you pass (or `packaging/minisign.pub`
— the committed release key), and prints the key id. It accepts only the Raptor Lite release key
itself, the whole key line above, not just its id `ED7C043C2A7A9F70` (an id is a label any key
can carry): any other key is refused with exit `1`, even if a download page offers it or it
shows the same id. `--allow-other-key` is for test builds signed with a test key only, and it
prints a WARNING. If the key file you pass is inside the download folder, it is refused: with
exit `1` when no checksum file lists it (every file in the folder must be listed), else with
exit `2`. A passing run ends with
`verify-release: all signatures ok — key id ED7C043C2A7A9F70, the Raptor Lite release key`.
Exit codes: `0` ok — or an unsigned release accepted with `--allow-unsigned`; `1` a checksum or
signature failed, a file in the folder is not listed, signatures exist but no usable key
verifies them, or the key of a signed release is not the Raptor Lite release key; `2` wrong
usage, no checksum file (`SHA256SUMS`, `SHA256SUMS-linux` or `SHA256SUMS-windows`), a missing or
invalid key file, or a key file inside the download folder;
`3` checksums ok but *not signed*, with any valid key or none — an unsigned release is
refused unless you pass `--allow-unsigned`.

*On Windows without bash* (PowerShell, plus the minisign Windows binary from the minisign
project's releases), in the download folder:

```
minisign -Vm SHA256SUMS-windows -P RWRwn3oqPAR87cxIEOgHD4V/7L6jbTON/tsYRhVIpkXZ51koGPj8Tdf6
Get-FileHash -Algorithm SHA256 raptor-lite-<version>-setup.exe
minisign -Vm raptor-lite-<version>-setup.exe -P RWRwn3oqPAR87cxIEOgHD4V/7L6jbTON/tsYRhVIpkXZ51koGPj8Tdf6
```

The hash `Get-FileHash` prints must equal the file's line in `SHA256SUMS-windows` (upper or lower
case does not matter), and each `minisign` line must print "Signature and comment signature
verified". Do the same for the zip if you use it. `-P` takes the public key line above, so no key
file is needed. To use the repository's key file instead, pass `-p` with its path in your clone of
the repository, never a `minisign.pub` from the download folder
(`minisign -Vm <file> -p C:\src\raptor-lite\packaging\minisign.pub`). With `-p`, check that the
second line of that `minisign.pub` is exactly the key line above; the id on its first line
alone proves nothing.

### Data directory

The wallet stores everything under one data directory:

- Windows: `%APPDATA%\RaptorLite`
- Linux: `$XDG_DATA_HOME/raptorlite`, else `~/.local/share/raptorlite`

Both the GUI and `rl-cli` use the same directory, so a wallet you create in one is visible in
the other. To use a different one, set the environment variable `RL_DATA_DIR` to its path before
you start either program, on Windows too (PowerShell: `$env:RL_DATA_DIR = 'D:\folder'`, then
start the app from that window: `& "$env:LOCALAPPDATA\Programs\Raptor Lite\rl-gui.exe"`, or
`& 'D:\your folder\rl-gui.exe'` if you installed to another folder). The variable lasts only for
that window: started from the Start menu, the app uses the default folder again. `rl-cli` also
takes `--data-dir <PATH>`, which wins over the variable; the app has no such option. Inside the
data directory, each network has its own folder (the chain folder, `main` on mainnet), and the
wallet file sits in that folder's `wallets` folder.

---

## First run — create a wallet

On first launch the welcome screen offers **Create a new wallet**, **Seed word restore**
and **Import a Key or Wallet** — the last one opens a page with one choice per type:
**WIF** (a private key from another wallet), **Core wallet file**, **Dump file**, **xpub**
and **Raptor Lite backup file**. Its
**Language** list changes the language at once (see [Settings](#settings)). Creating a wallet
takes three steps.

![Create a wallet](../reports/p5-shots/onboarding-create-light-1024x700.png)

1. **Name and password.** Give the wallet a **Wallet name** (1–64 characters;
   none of `< > : " / \ | ? *`, no `.` at the start, no space or `.` at the end), choose a **Vault password** and type it again in **Repeat the password**, then
   press **Create wallet**. The password unlocks the keys; you enter it to unlock the app,
   and to open sending when the 5-minute sending window is closed (see [Send](#send)).

   **The password rule.** A new password needs all five: **12 characters**,
   **An upper-case letter**, **A lower-case letter**, **A number** and **A special character**
   (any printable character that is not a letter, a digit or a space). A checklist under the box turns each
   line green with a tick as you meet it, and the button stays off until all five are met.
   A password on the built-in common list (`Password123!`) or one that contains the wallet's
   name is refused even with five green lines: "This password is too common. Choose
   another." Paste works, **Show** reveals what you typed, and the limit is 256 characters.
   **Show** (then **Hide**) is a Tab stop after the box: Space or Enter switches it, here and
   beside the password box on restore, import and **Change password**. On a greyed-out box it
   does nothing.
   Tip: a few random words with a capital, a number and a symbol are strong and easy to type.
   The same rule and checklist apply to restore, import and **Change password**, and
   `rl-cli` enforces it too. A wallet made from imported keys or a dump file has no recovery
   words: keep your original key or file, because without it a forgotten password can't be
   reset (see [If you forget your password](#if-you-forget-your-password)).

   *Existing wallets are never locked out.* If you unlock with a password made before this
   rule and it does not meet it, the app says so once and **Settings → Security** shows a
   line until you change it.
2. **Write down the words.** The app generates a 24-word BIP39 mnemonic and shows it in a
   numbered grid. The words cannot be selected or copied: write them on paper. As the screen
   says, you can see them again later in **Settings → Security** with your password. Press
   **I wrote them down** when you have them.
3. **Verify.** The app asks for three of the words by their grid position. Type them and press
   **Verify** to confirm you recorded them correctly. A wrong word is marked in its own field
   so you can try again, and **Show the words again** shows the grid once more.

The create steps have no passphrase field: a BIP39 passphrase at creation is CLI-only
(`rl-cli create` takes `--passphrase-file`). The restore screen does offer
**Passphrase (optional)** for your words.

Before the words are shown, Back leaves without creating anything. After that, leaving asks
first (**Leave onboarding?**, with **Stay** and **Leave**): the wallet already exists, and its
words can be shown again in Settings → Security.

When you finish creating, restoring or importing a wallet, the **Outbound services** screen lists
the requests Raptor Lite makes for you (prices, the update check, the asset name check, asset
previews), each with a switch. All are optional, and you can change them later in
**Settings → Services** (see
[Services](#services)).

Then Home asks once: "Turn on Two-Factor Authentication (2FA)?" with **Set up now** and
**Later**. **Later** leaves one line on Home ("Two-Factor Authentication (2FA) is off.") with
**Set it up** and a ✕ (**Dismiss**); after that the app does not ask again, and the setting
stays in **Settings → Security** (see
[Two-Factor Authentication (2FA)](#two-factor-authentication-2fa)).

From the command line the same thing is `rl-cli create`:
```
rl-cli create --name main --password-file pw.txt
```
It prints the mnemonic *exactly once* to standard output.

**Passing secrets.** The CLI reads secrets from a *file or stdin*, not the command
line (a `--password` there sits in your shell history and is visible to other users in
the process list for the process's life):

- `--<name>-file <PATH>` — the value comes from a file; one trailing line ending (LF or CR LF) is removed.
- `--<name>-file -` — the value is read from *stdin* to EOF.
- The inline `--password` / `--passphrase` / `--words` / `--wif` still work but are
  hidden from `--help` and print a one-line warning to stderr each time.
- With nothing given, `$RL_VAULT_PASSWORD` (vault password only) is the fallback;
  precedence is file > inline flag > environment.

`create`, `restore`, `import`, `backup`, `restore-backup`, `address`, `receive`, `send`,
`sweep`, `consolidate`, `asset create`, `asset mint`, `asset send` and `future send` take `--password-file`;
`create`/`restore` also take `--passphrase-file`; `restore` takes `--words-file` and
`--wif-file`; `import`'s positional `WIF_FILE` accepts `-` for stdin.

---

## Restore and import

Restore a wallet you created before, or import keys from another tool. The welcome screen
keeps them apart: **Seed word restore** takes your recovery words, and **Import a Key or
Wallet** opens a page with one choice per type — **WIF**, **Core wallet file**, **Dump
file**, **xpub** and **Raptor Lite backup file** — each on its own page. On the **Dump file**
page, **Choose dump file…** opens the system's file dialog, so you pick the `dumpwallet`
file with your operating system instead of typing its path. The **Core wallet file** page:
**Choose wallet file…** picks Raptoreum
Core's `wallet.dat`, and the form asks for the file's own **Raptoreum Core password** (leave it
empty if the wallet has none). **Use this password for Raptor Lite too** keeps that password for
the wallet here; switch it off to choose a new one, which a password too weak for Raptor Lite
always needs. The file itself is never changed. Close Core before the import, and use only one of
the two wallets afterwards, because coins Core receives on new keys are not seen here. A file of up
to 4 GB can be read; a wallet with a very long history takes its time to scan. The
**Raptor Lite backup file** row opens a backup file made under **Tools** (see
[Back up and restore](#back-up-and-restore)).

### Restore from words

![Restore](../reports/p5-shots/onboarding-restore-light-1024x700.png)

The **Seed Word Restore** screen asks for a **Wallet name**, a **Vault password** (typed again
in **Repeat the password**), **Your 12 or 24 words** (pick **12 words** or **24 words**), and
**Passphrase (optional)** if your words had one. Then it asks **When was it created?** (see
*Birthday* below) and how to scan:

- **Private** (P2P only, slower). *Raptoreum peers only. A key or wallet with a long history can
  take an hour or more.* The wallet talks only to Raptoreum peers and verifies everything itself.
- **Fast** (Electrum, verified), picked for you. *Asks Electrum servers, which see your IP address
  and the addresses you ask about (a VPN hides your IP).* A curated Electrum server supplies
  history quickly, and every answer is proven against the wallet's own headers before it is used.
  Fast works even with **Enable Electrum** off in **Settings → Network**: it asks the servers for
  this one restore only and leaves the setting off, so afterwards the wallet syncs over P2P only.

From the keyboard, Tab reaches the **Private** and **Fast** cards: Space or Enter picks one, and
the arrow keys switch between them (Left or Up for Private, Right or Down for Fast). A screen
reader reads them as two radio buttons and can pick one.

Press **Restore wallet** to start. The restore shows its progress: the steps (**Connect to the
network**, **Download block headers**, **Ask the Electrum servers** for Fast), each marked done,
now or next; and the current step's bar with its numbers. While the block headers download, it
also shows the time left, and the bar only moves forward. If no Electrum server answers within
about 10 seconds, Fast switches to the peer-to-peer scan by itself and says so: *Couldn't reach
the Electrum servers. Using the peer-to-peer network instead (slower, more private).* **Cancel**
stops it here. Try not to close Raptor Lite while it restores. If you do, the restore picks up
where it left off. If the app closes or fails while it is storing a block's payments, it scans
that block again next time, so no payment is skipped.

When the scan of the blocks begins, the app shows the Services screen and then Home, and the scan
goes on there: Home shows its bar and the time left, and your coins appear as they are found. If
more than 20,000 blocks are left, a notice says so once: **Scanning the blockchain**. You can look
around and change settings meanwhile. Sending, minting and consolidating stay off until the scan
is done, and the balance is not final before that.

When a restore or an import reaches back before the block headers the app has already stored, it
first downloads and checks the older headers, then scans that history. Until it is scanned, the
sync line (on Home and in `rl-cli sync`) names the height,
for example "incomplete: history below 1458000 not scanned yet", and never reads Synced. For a
full-history restore this can last tens of minutes.

**Futures and assets.** Under the **Fast** choice the app warns:

> Fast can miss tokens other people sent you. Private finds those.

Here is why, in plain words. A private restore asks the peer-to-peer network for the wallet's
history, and the network's filtered blocks never carry futures, asset creates or mints. Only a
few blocks hold any. The app carries their list up to its release, so after the scan a Private
restore reads those blocks and every block after the list's end in full: about 33 MB more. The
sync line says for example `reading 2,638 blocks for futures and assets` meanwhile, and the
balance is not final before they are read. A wallet with old ones is then scanned again from the
first of them. The Fast path asks the Electrum servers instead: they list everything that pays
the wallet's own scripts, so they find the wallet's own futures, creates and mints, and tokens
the wallet sent or got back as change. But a token someone else sends sits in an output whose
script carries the asset's data, and the servers index outputs by the hash of the whole script,
so that token comes back only if the same transaction also paid the wallet RTM.

Which mode to pick: both find the wallet's own futures and the assets it created or minted.
**Fast** is quicker, and the wallet still proves each answer against its own headers before it
uses it (a server cannot fake a transaction, but it can leave one out). A wallet that also
received tokens from other people, in transactions that paid it no RTM, sees those only in a
**Private** restore.

**Birthday.** When restoring you are asked when the wallet was first used: pick a month, or
**I don't know**. A birthday bounds the scan — a recent birthday means a short restore;
**I don't know** scans the full history (slower, and the app shows what that costs before you
start).

### Import a key or wallet

Each type's page under **Import a Key or Wallet** (the router names them
**Import a wallet**; [`onboarding-import`](../reports/p5-shots/onboarding-import-light-1024x700.png)) asks for a
**Wallet name** and a **Vault password** (typed again in **Repeat the password**), then its own
fields:

- **Dump file** — a Raptoreum Core `dumpwallet` export; **Choose dump file…** opens the
  system's file dialog, so you pick the file with your operating system instead of typing its
  path.
- **WIF** — one private key from another wallet, in **WIF private key**.
- **xpub** — a watch-only account key, in **Account xpub (watch-only)**. The wallet can receive
  and follow balances, but it cannot spend.

For a **WIF** or an **xpub** key it then asks **When was it created?** — the same month picker
as the restore screen (see *Birthday* above); **I don't know** keeps the full history. A dump
file brings its own dates, so there is no question for it.

Then it asks how to scan, with the same **Private** and **Fast** cards as the restore screen,
and **Fast** picked for you. Press **Import wallet** to start; the import shows the same steps
and bar as a restore, and goes on at Home in the same way. An imported wallet has no recovery words: keep your
original key or file, because without it a forgotten password can't be reset (see
[If you forget your password](#if-you-forget-your-password)).

### From the command line
```
rl-cli restore --words-file words.txt --password-file pw.txt
rl-cli restore --file dump.txt --password-file pw.txt
rl-cli restore --wif-file wif.txt --password-file pw.txt
rl-cli restore --xpub '<account xpub>'
```
Exactly one of `--words / --file / --wif / --xpub` is required (the `--words-file` /
`--wif-file` forms read the same values from a file or stdin).

To bring a single WIF key into a wallet you already have, use `rl-cli import <WIF_FILE>` (it
reads the first non-comment line's first token; `-` reads the key from stdin). Imported keys
spend like any other coin; see *sweep* in the CLI reference.

To restore an encrypted backup file, use `rl-cli restore-backup` (see
[The encrypted backup file](#the-encrypted-backup-file)).

---

## Receive

The **Receive** screen shows the wallet's next unused receive address and its QR code.

![Receive](../reports/p5-shots/receive-light-1024x700.png)

- The copy icon beside the address copies the address to the clipboard.
- **Amount (RTM)** and **Label** are optional. An amount turns the QR code into a payment
  request, and **Copy payment link** copies that link (the address is the same regardless). A
  label is saved for this address when you press Enter or leave the field.
- **New address** issues the next unused address.
- **Your addresses** lists the wallet's receiving addresses, newest first; click one to show it
  at the top. **Show more** lists more.

Every address in **Your addresses** is checked against your wallet's keys before it is shown.
If an address in the wallet file was changed outside Raptor Lite, the wallet refuses the whole
list (no new rows appear), and a message stays on screen until you close it (Escape, or a
click on the message): "The
wallet file was changed outside Raptor Lite and no longer matches. Restore the wallet from its
words or a backup." Newer messages wait behind it until then. The address at the top of
Receive and **New address** do the same. Do not use an address from an older screenshot or note
of that list.

Addresses start with `R` on mainnet. Send RTM to this address from any Raptoreum source.

From the command line, `rl-cli receive` (or the alias `rl-cli address`) prints the next unused
address; `--label <L>` attaches an address-book label to it. Imported-key wallets need a
password (`--password-file`, or the hidden `--password`) to unlock the keychain first. Without a
password, the CLI prints a note beside the address: it is not checked against the wallet's keys
until you unlock (pass `--password-file` to check it).

---

## Send

The **Send** screen drafts a spend, shows it for review, then broadcasts.

![Send](../reports/p5-shots/send-light-1024x700.png)

- **Available** shows how much you can spend right now.
- **Address** — paste a destination address or a `raptoreum:` payment URI. The **Address book** button on the
  label row lists your saved addresses (with a search box once the list is long): pick one to fill the address
  and its label. An address you paste that is already in your book fills an empty **Label** with its saved
  name; a label you typed is never overwritten.
- **Amount (RTM)** — the amount. The **Send all** switch below the box sends your whole
  spendable amount: while it is on, the box is read-only and shows what the recipient gets
  after the fee, and the **Fee** and the **Total** (your spendable balance) show directly
  under the box, above the switches. Turning Send all off puts the amount you had typed
  back in the box; that is the amount Next sends.
  If you type more than you can spend, the error names both amounts and offers
  **Send all instead**.
  The **Fee included** switch beside it makes the amount you type the *total* that leaves
  your wallet: the fee comes out of it, so the recipient gets the amount minus the fee and
  your history shows a round number. The review shows **Recipient gets**, **Fee** and
  **Total sent**. It is off for every new send, and a pasted payment link (`raptoreum:` URI)
  that names an amount turns it off (the link's amount is what the recipient gets). It is on,
  and locked, while Send all is
  on (Send all already takes the fee out of the amount); a Future can't be made from a
  fee-included send. A **Fiat** toggle
  lets you type an amount in the selected currency and shows the RTM equivalent. Turning it on
  empties an amount typed in RTM (it is never read as fiat); turning it off changes a fiat
  amount into RTM at the current price, or empties the box when it can't be converted.
- **Fee** — three chips: **Minimum**, **Priority** and **Custom**. **Minimum** (1 sat/vB, the
  lowest rate the network relays) is the default and uses the wallet's default fee rate;
  **Priority** is 2 sat/vB. The line under the chips names the rate, for example
  "Minimum · 1 sat/vB (wallet default)". **Custom** opens **Custom fee (sat/vB)**, 1–1000.
- **Label** — optional; tag the destination.

![Review](../reports/p5-shots/send-review-light-1024x700.png)

Press **Next** and the review sheet (**Review send**) shows each output (the **Recipient** and
your change), the **Miner fee** and the **Total leaving your wallet**. Press **Confirm and send**
to broadcast, or **Cancel** to go back. What the sheet asks before Confirm depends on the
sending window (below): nothing, a code, or your password. When it asks for one, the sheet
opens with the keyboard focus in its **Password** (or **Code**) box, also for a future send. If
the box changes while the sheet is open (the sending window opens or closes), the focus follows:
into the new box, or back to the sheet when no box is needed, so Escape still goes back. If you
are typing in another field at that moment (a future's unlock fields), the focus stays there.

**The sending window.** An unlocked wallet does not send on its own say-so: sending needs an
open *sending window* of 5 minutes.

- With Two-Factor Authentication (2FA) on, the code from your authenticator app opens it (no password). With
  it off, your password opens it. Unlocking the app opens it too, so you can unlock and send
  straight away.
- While the window is open, the review sheet shows **Unlocked** with the time left (for example
  "Unlocked 3:10") and **Lock now** instead of a box: press **Confirm and send** and it goes.
  Every send inside the window needs nothing more.
- When the window is closed, the sheet shows a **Code** box (2FA on) or a
  **Password** box (off). Type it and press **Confirm and send**: this opens a new window and
  sends.
- The window closes after 5 minutes, whatever you do: sending, clicking around and moving
  between screens never make it longer. It also closes when the wallet locks. If it runs out
  while the sheet is open, the sheet switches to the box (with "The sending window closed." if
  you had just pressed Confirm); your draft stays.
- **Lock now** on the sheet cancels this send, takes you back to the Send form and locks the
  wallet. An auto-lock while the sheet is open does the same, so a send is never one click away
  after the next unlock.
- With **Ask again before sending** turned off in **Settings → Security** there is no window:
  the sheet always shows the **Unlocked** row (with the time until auto-lock), and an unlocked
  wallet sends without asking until it locks.

A code works only once. If you just used one, the sheet says "Wait 20 seconds, then enter a new
code." and you type the next code your app shows.

When you confirm, the payment is saved in the wallet first, then sent. If it can't be saved,
nothing is sent. If the app closes or crashes while sending, the payment is still there after a
restart, as Unconfirmed, and its coins stay held until it confirms, or until it is dropped after
48 hours without a sign of it on the network. An unconfirmed send in a backup you restore comes
back the same way (see [The encrypted backup file](#the-encrypted-backup-file)). While the scan
is paused (Home says "Scan paused") or has not reached the newest block yet, the 48-hour rule
waits: no send is dropped and its coins stay reserved; the wallet sends it again once it is in
step with the network.

While a payment is being sent, the button reads **Sending…**, and **Cancel** and **Lock now**
are off. If you leave the sheet anyway (the wallet locks, or you press Escape or go Home), the
send goes on: the Send form and an asset's send form stay off until it ends. If you unlock
before then, the app says "Your payment is still being sent". Its result follows as a message:
"Sent" with the start and end of the transaction id, or what went wrong (a wrong password or
code, or a sending window that closed, also shows this way, since no sheet is left to show it).

The transaction is written to two peers and a third — left unwritten — must relay it back as an
echo. Until the network confirms it, the payment appears in **Activity** (below). A send that
no peer echoes within 30 s is still recorded as unconfirmed, and the app warns: "Sent — waiting
for the network to confirm it. The coins stay reserved until it confirms (up to 48 h)". (The 48
hours count from the last time a peer showed the payment, so a payment still being relayed keeps
its coins longer, and so does a wallet whose scan is paused or behind.) If a peer rejected it,
the warning also gives that peer's reason and "This
payment may still go through; check Activity before sending again". If only one of the two
peers took the transaction and no extra peer took it later (below), the app also says "Sent to
one peer only — the second peer did not take it". The warning with a peer's reason and the
one-peer message stay on screen until you close them (Escape, or a click on the message); newer
messages wait behind them. They come once, for the send itself: until the payment is in a block
the wallet sends it to the network again every 10 minutes, and those repeats do not show these
messages again (a repeat that fails can show its own short error).

Once a peer has taken it, the send fails only when *every* peer it was written to rejects it,
and those are always at least two peers in different parts of the network. A reject that means
the network already has this payment, or another spend of the same coins, never counts. When the
send fails, the app says "Two network peers refused the send" with the reason, then "Nothing was
recorded; you can send again": the payment is taken out of the wallet and its coins are free
again. It says so only when the payment is really gone from the wallet. If the payment stays
(the network has already shown it, or the wallet could not take it out), the message reads "Two
network peers refused the send (reason). This payment may still go through; check Activity
before sending again." and stays on screen until you close it; the payment stays in Activity as
Unconfirmed, with its coins held.

*One part of the network never decides alone.* If the peers that rejected the payment are all
in one part of the network (only one peer took it, or both peers sit in the same part), Raptor
Lite asks one more peer, in a part of the network none of its other peers are in. If that peer
rejects it too, the send fails as above. If no such peer can be reached, the payment shows as
Unconfirmed with the reject reason, and with "Sent to one peer only" when only one peer took it.
If that peer takes it but gives no answer within the 30 s, the payment shows as Unconfirmed with
the first peer's reason, without "Sent to one peer only" (at least two peers took it); it may still
go through, so check Activity before sending again.

If every peer that refused the send gave its low fee as the reason and nothing was recorded, the
app says so ("Two network peers refused the send: its fee was too low") and the Send form offers
one button,
**Send again at Priority (2 sat/vB)**. It opens a new review for the same payment over the
same coins at the Priority rate — the same recipient and amount; only the fee and your change
differ — so only one of the two can ever go through. Nothing is sent until you confirm it. The
button is offered only for a plain send of a typed amount that paid less than the Priority
rate: after a
**Send all**, a **Fee included** send or a future no button appears, and neither does it when
those coins are no longer all available. Then check Activity before sending again.

A sub-dust amount is refused before anything is drafted — you get an error, and nothing is
broadcast. A wrong vault password or code keeps the sheet and your draft: the box empties, the
line under it says what was wrong, and nothing is written.

From the command line:
```
rl-cli send <ADDRESS> <AMOUNT_SATS> --password-file pw.txt --yes
```
`<AMOUNT_SATS>` is in satoshi (0.5 RTM = `50000000`). The default fee is the Minimum preset,
1 sat/vB (or the rate stored in your settings); `--fee-rate <SATS_PER_VB>` overrides it (1–1000;
2 is the Priority preset). Without `--yes` the CLI prompts you to confirm. Each command unlocks
the wallet (with the code too, if 2FA is on: `--code`, see the
[CLI reference](#cli-reference)), and that unlock opens the 5-minute sending window. If the
`confirm send?` prompt waits longer than that, nothing is sent and the CLI says to run the
command again.

### Futures

A *future* is RTM sent now that the receiver can spend only after a set number of blocks, or
a set time, past its confirmation.

![Futures](../reports/p5-shots/futures-light-1024x700.png)

The **Futures** screen lists your **Incoming** and **Outgoing** locks, each with its amount,
unlock rule (blocks or time) and a live countdown. A lock is spendable when either trigger has
fired. Without any, it says "No actively locked futures transactions detected for the addresses
in this wallet": if you expected one, rescan the wallet. **Recent activity** below shows the five newest futures you received or sent, also after they are spent; **See all** opens
Activity with only futures. **Send a future** opens the Send screen.

To send a future, fill in the Send form as usual and press **Next**. On the review sheet, turn
on **Make this a Future** and set the unlock: **Unlock after (blocks)**, a time from now in
**Days**, **Hours** and **Minutes**, or both (at least one; the earlier one unlocks). A lock
over one year asks you to tick **I understand — locked over one year** (over ten years, also
**I understand — locked over ten years**). Press **Build future send**: the sheet becomes
**Review future send** and shows the **Special (future) fee**, taken from spork 22 (currently
100 RTM on mainnet), on top of the miner fee *before* you confirm. **Confirm and send** stays
off until you press **Build future send** and the build is done: it is off while the unlock you
typed (or changed) is not built yet, while the button reads **Building…**, and after a build
that fails. It comes back once the sheet shows the built future's terms. Turning
**Make this a Future** off over a built future does not make it a plain send: **Confirm and
send** stays off, and the sheet says "This draft is still a Future. Turn the switch back on to
send it, or Cancel and press Next for a plain send." If you leave the sheet
(Escape, **Cancel** or Home) while it reads **Building…**, that build is dropped and nothing opens
later. A **Fee included** send
can't be made a future, and an asset send has no **Make this a Future** switch.

From the command line, set the unlock with `--after-blocks <N>` and/or
`--after-time <UNIX|ISO8601>`; at least one is required:
```
rl-cli future send --to <ADDR> --amount <SAT> --after-blocks 1000 --password-file pw.txt --yes
rl-cli future list
```

---

## Activity

**Activity** is the wallet's transaction history: every payment in and out, searchable,
filterable and paged. A row is titled by its label, or by its direction (**Received** or
**Sent**); the transactions of an input consolidation read **Input consolidation** (see
[Tools](#tools)). A page of the list that fails to load is asked again the next time you open
Activity or change the filter; when nothing could be loaded, the list reads "Couldn't load
activity. Open Activity page again to retry."

Under the title, the **All**, **Received** and **Sent** chips show every payment, the ones in and
the ones out. If the wallet has had a future or an asset, three switches join them — **RTM**,
**Futures** and **Assets** — and the last switch left on cannot go off. The **Dates** drop-down
narrows the list by time: All time, Past 7 days, Past 30 days, Year to date, or **Custom**, which
adds **From** and **To** day buttons; a day left open reads First transaction or Today, and a day
after the other takes its place so both sides read the same day.

Home lists the newest transactions under **Recent activity** (**See all** opens Activity). From
the keyboard, Tab into the list: Up and Down move through it, and the page scrolls to keep the
chosen row in view, also in a small window; Enter or Space opens it.

A right-click on a row (or the Menu key on the chosen row) opens a menu: **Show details**,
**Copy transaction ID**, **Copy address**, **Copy amount**, **Edit label** and **View in
explorer**. An item that does not fit the row is greyed out.

Each row, here and on Home, shows when the payment happened in local time: "Today - 3:42 PM",
"Yesterday - 3:42 PM", "Nov 10 - 3:42 PM" for an earlier day this year, and
"Nov 10, 2025 - 3:42 PM" for an earlier year. With 24-hour time the shape stays the same:
"Today - 15:42". Today and Yesterday are calendar days in the time zone **Settings** uses
(see [Settings](#settings)), and the rows turn over at local midnight. An unconfirmed payment
shows the time the wallet first saw it. A transaction's detail keeps the full date and time.
The amounts follow **Decimal places** in Settings.

Each row carries a status word:

- **Unconfirmed n/6** — the payment's confirmation count, growing toward six (plain
  **Unconfirmed** while the wallet does not know the chain's tip yet).
- **Confirmed** — six confirmations deep, every header PoW-verified.
- **Unverified** — one peer reported the payment and no second peer has relayed it yet.
- **Conflicted** — another spend of the same coins reached a block first, so this payment can't
  confirm any more. The coins it held that the other spend did not take are free again at once.
- **Dropped** — an unconfirmed send that no peer has shown for 48 hours (never while the scan is
  paused or behind); the coins it still held are free again.

Received funds count as **Available** and can be spent after one block, as the Raptoreum chain
allows, while the row still reads Unconfirmed 1/6, 2/6 and so on until six.

Under Available, Home's balance card shows three smaller amounts, left to right:
**Locked (futures)**, coins held in a future until its block or time trigger passes;
**Maturing**, new mining and smartnode rewards (operator fees too), which can be spent once
they are 101 blocks old, about 3½ hours (point at the line to read why); and **Pending**,
payments that are not in a block yet. Each shows 0.00 RTM when it is empty (at the default two
**Decimal places**), and in a narrow window
the three stack in the same order. A reward moves from Maturing to Available at its 101st block.

A payment an InstantSend lock covered reads **Confirmed** from its first block, with a small
lock icon beside the badge; the network produces no such locks on mainnet today, so you will
not see the icon there. "Final" is not a word you will read — it is the wallet's internal name
for a payment confirmed six deep. The legend explaining the statuses (**What the statuses
mean**) sits behind the *i* button beside the search box: a press shows it, and a second press,
**Close** or Escape hides it.

### Transaction detail

Click a row to open its detail: the status, the transaction id, the amount and time, the label,
and the inputs and outputs. A light wallet does not know the amounts of coins someone else
spent, so a sender's address that paid with several coins shows once, as **×N inputs**. The
**Fee** card appears only when the wallet knows the fee — your own sends; a payment you
received shows none.

On mainnet the transaction id and each address are explorer links: a click opens
explorer.raptoreum.com in your browser. Nothing is sent until you click. The first click shows
a one-time notice: the site sees the transaction or address you look up and your internet (IP)
address, and the wallet's proxy setting does not apply to the browser. Choose **Open** to go
on (the notice does not come back) or **Cancel**. Turn the links off with **Explorer links** in
Settings.

---

## Assets

Raptoreum supports user-created assets (fungible tokens and unique items). The **Assets**
screen lists your holdings per asset: name, amount, and any unique ranges.

**Recent activity** below the list shows the five newest of your asset transactions (whether
they moved RTM or not); **See all** opens Activity with only assets.

![Assets](../reports/p5-shots/assets-light-1024x700.png)

Open an asset to see its detail (its decimals, and the unique IDs you hold), including an
optional IPFS preview image (downloaded only when you open it — see Services).

An asset's fee is paid in RTM (asset outputs carry 0 RTM), and the asset's decimals must be
*verified* before you can send it — the verified-metadata gate. Until then the detail reads
"Metadata unverified — sending disabled." Press **Verify this asset**: the app names the
Electrum server it will ask (the server learns you are interested in this asset), and
**Verify** asks it, or **Cancel** stops.

To send an asset, fill in the form under the detail: **Address**, then **Amount** in the asset's
units, or for a unique asset the **Unique IDs** to send (for example `5, 7-9`). Press **Send**;
the same review sheet as an RTM send opens (**Review asset send**), and you confirm it the same
way: inside the sending window with no box, else with your code or password (see *The sending
window* under [Send](#send)). A wrong password or code, or a sending window that closed, keeps
the sheet open with the message: try again without filling in the form again.

From the command line, `rl-cli asset send` moves an asset:

- *Fungible* — pass `--amount` in the asset's units (a plain decimal, e.g. `1.5`).
- *Unique* — name the ids with `--unique-id N ...`; the amount must equal their count.

To verify an asset's metadata from the command line:
```
rl-cli asset resolve <ID>
```
where `<ID>` is the asset id (the creating NewAsset txid, 64 hex chars).

### Create and mint an asset

Press **Create asset** on the Assets screen and fill in the form:

- **Name** — 3 to 128 characters: A-Z, 0-9, dot and underscore. Names are first come, first
  served. With *Check asset names with the Raptoreum explorer* on (see Services) the app tells
  you whether the name is taken before you review; without it the network checks the name when
  you create, and a taken name costs nothing.
- **Decimals** — 0 to 8.
- **Amount per mint** and **Number of mints** — every mint makes exactly this many tokens, and
  the number of mints cannot be raised later. The line under them shows the maximum supply.
- **Owner address** — controls the asset and signs every mint, so it must stay in this wallet.
  If it is an imported address, keep its private key: your recovery phrase can't restore it.
- **Mint to** — where each mint's tokens are sent, **Same as owner** unless you pick another
  address. The app asks before it accepts an address outside this wallet, because tokens minted
  there belong to whoever holds that address.
- **Allow changes later** and an IPFS hash are optional.

**Review** opens the review sheet with every value, the **Creation fee**, the **Network fee** and the
total. The network sets the creation and mint fees (100 RTM each when this was written), they
are not refundable, and the name and decimals can never be changed.

Creating makes no tokens yet. When the asset is in a block, its page says **You own this asset**
and shows how many mints are used. Press the mint button, check the review sheet and confirm.
One mint can wait for a block at a time. Activity shows both, and a restored wallet finds the
assets it created and their mints again.

From the command line:
```
rl-cli asset create --name GOLD.COIN --decimals 2 --amount-per-mint 1000 --mints 5
rl-cli asset owned
rl-cli asset mint <ID>
```
`asset create` also takes `--owner`, `--mint-to`, `--updatable` and `--ipfs-hash`.

---

## Address book

The **Address book** has two groups. **Addresses I send to** holds your named contacts, each marked
**Contact** and with a **Send** button. **My addresses** lists this wallet's own receiving addresses,
each marked **Mine**; **Show more** loads more of them.

![Address book](../reports/p5-shots/address-book-light-1024x700.png)

- **Add** opens a form with **Name** and **Address**.
- Each contact can be edited or deleted; deleting asks for confirmation.

You can also tag an address inline with `--label` on `send`, `receive` or `address`.

---

## Tools

**Tools** sits in the navigation above Settings. It holds the tools you need now and then:
**Input consolidation**, **Export transactions** and **Back up the wallet file (encrypted)** (see
[Back up and restore](#back-up-and-restore)). Two more sections show up only when the wallet holds
such coins: **Smartnode collateral** and **Dust**.

### Export transactions

**Export transactions…** saves your transactions for a date range as a CSV file, for a
spreadsheet or your records. **From** is **First transaction** and **To** is **Today** until
you pick a day; the ✕ beside a day goes back. **First transaction** starts the file on the day
of your first transaction, the day its suggested name starts with. **Current time zone selected**
names the zone the file's dates use, for example "America/New_York (EST, UTC-5)", the same
name Settings → Time's **Time zone** drop-down shows: the zone you picked while
**Manually adjust time zone** is on, otherwise your computer's zone. The From and To days, the
dates in the file and in the suggested file name, and the date picker's today all use it. Hold
the mouse over the zone, or Tab to it, to read how to change it. The file's `date_local` column
always uses 24-hour times
(`2026-01-05 19:00:00 MST`), whatever you chose under **Time format**, so spreadsheets read it
the same way; `date_utc` is in UTC (`2026-01-06T02:00:00Z`). The sheet shows how many
transactions the range holds, and a start after the end turns **Export** off with a line that
says why. **Export** opens the system's Save dialog on a suggested name
(`raptor-lite-transactions-<from>-to-<to>.csv`); **Cancel** in the dialog writes nothing. The
file is plain text, so anyone who gets it can read your history: keep it private. The button is off while
the wallet is locked, and a lock closes the sheet.

Opened from the keyboard, the sheet starts with the focus on the **From** day, and a day button opens the
date picker with the focus on its month wheel (the arrow keys roll it). While the sheet is open, the
page under it, its Back arrow included, is out of the Tab order (the same under the
input consolidation review sheet): Tab reaches the sheet, the top bar and the side menu. If you
used the keyboard in the sheet last, closing it puts the focus back on **Export transactions…**.
A screen reader
reads the From and To days as buttons ("From: …", "To: …") and can press them.

### Input consolidation

A wallet that receives mining payouts or many small payments fills up with small inputs (each
payment it received is one input of a later transaction). One
transaction can only hold so many of them (the network refuses a transaction above a size
limit), so a wallet with thousands of small inputs cannot send a large amount
or use **Send all**: Send says "This wallet has too many small coins to send in one
transaction." and offers **Open Input Consolidation**. Input consolidation combines the small
inputs into a few large ones, paid to one of this wallet's own addresses. Only the fees leave
the wallet.

- **Combine inputs smaller than** — the threshold in RTM, 200 RTM to start. Every input under it
  that is in a block (one confirmation or more) and that a normal send could spend is combined.
  Inputs that are locked in a future, and mining and smartnode rewards younger than 101 blocks
  (Home's **Maturing** amount), are left as they are. Inputs still unconfirmed and inputs worth
  less than the fee to move them are left too; the summary counts the inputs too small to move
  and the unconfirmed ones under the threshold, payments you received and a run's own new
  outputs included (a payment still **Unverified** is counted once a second peer relays it).
- **Send the combined inputs to** — **Your first address** to start (the wallet's first
  receiving address; in a wallet imported from a private key, the imported address), or another
  of this wallet's used or labelled addresses. The box says which address it is: its label, or
  **Your first address** or **Unused address**, over the address cut to its first and last six
  characters, for example `REJf93…3anB3e`; the review sheet shows it in full.
  **Unused address** fills in the address the Receive screen shows, and the same one again on a
  second press until it is paid. If the wallet file was changed outside Raptor Lite, the address
  list and **Unused address** show the same message as Receive (see [Receive](#receive)).
- The fee — the same fee choice as on Send. A low fee is fine here: nothing is in a hurry.
- Under the form, a summary from the wallet's own plan. A run of one transaction reads, for
  example, "This run: 1 transaction, combining 500 inputs into one output. Fee Estimate:
  0.00074046 RTM." A run of several reads "This run: 5 transactions, each combining up to 487
  inputs into one output. Fee Estimate: 0.0036 RTM.", with "Run again after they confirm to
  combine those." while more than one run is needed. Each transaction makes one output. The line describes this run only (the inputs, transactions and fee of one
  round; see *One run, one round* below). The inputs left as they are come
  after it: "12 inputs are worth less than the fee to move them, so they stay.", "3 inputs are
  not confirmed yet.", "2 inputs are left for the next run." When nothing can be combined the line reads "Nothing to
  consolidate under 200 RTM.", with the same notes after it: if it says inputs are not
  confirmed yet, wait for the next block.

Press **Input Consolidation** to review the plan. The review sheet,
**Review input consolidation**, shows this run's inputs, **Total in** (the value of those inputs), transactions and fee,
the destination (under **To**: its label, or **Your first address** or **Unused address**,
then the full address), and the total leaving your wallet, which is the fees only. It
asks once for the whole run, exactly what the Send review sheet asks (see *The sending window*
under [Send](#send)): inside an open sending window it shows **Unlocked** with the time left
and **Lock now**, and needs nothing more; when the window is closed it shows a **Code** box
(2FA on) or a **Password** box (off), and the code or password opens a new 5-minute
window; the sheet opens with the keyboard focus in that box. Press **Confirm and send**: every
transaction of the run is signed now. **Cancel** goes back, and nothing is signed or sent. A
wrong password or code keeps the sheet and the plan;
**Lock now** locks the wallet and closes the sheet. When one run cannot finish the job (see
*One run, one round* below), the sheet says so: "One run will not finish consolidation: some of
the new outputs will still be under the threshold. After this run, wait for its transactions to
confirm (usually 1 block), then run the consolidation tool again."

*One run, one round.* One transaction combines at most 600 inputs, so many inputs need several
transactions; a run sends them all right away, one after the other, and then it is finished.
It waits for no block. Each transaction makes one output, and when there is more than one,
some of them may still be under your threshold. Raptor Lite combines only inputs that are in a
block, so a run never combines its own new outputs. When some are
left under the threshold, the run ends with this message, and **OK** (or Enter or Escape)
closes it:

> Warning: Some outputs were below your chosen consolidation threshold. If you want to complete
> consolidation, you must wait for these transactions to confirm (usually 1 block) and then run
> the consolidation process again.

A block usually takes about 2 minutes; a very large run may need more than one block before all
of its transactions are in. Running again before then is harmless: the new outputs are not
confirmed yet, so the plan leaves them out, and the summary counts them ("5 inputs are not
confirmed yet."). A run that was stopped, or that the network partly refused, shows the same
message when it sent at least one transaction. The message also shows after a one-round run
while inputs under the threshold are still unconfirmed; a run that sent nothing shows none. The
wallet may lock while a run is sending; the run goes on, since its
transactions were signed at confirm. If the run ends while the wallet is locked, the message
waits behind the lock screen and shows once you unlock.

*Stop.* **Stop** stops before the next transaction. The one being sent finishes, the ones
already sent stay sent (each stands on its own), and nothing after it is sent; the inputs of
the transactions not sent are unchanged.

*Fee refused.* If the network refuses a transaction because its fee is too low, the run goes on
with the others and the page shows the network's reason. When the run ends it offers **Plan
again at Priority**: the fee switches to Priority (2 sat/vB) and the wallet plans again, and
you review and confirm the new plan as before. Nothing is signed again until you confirm.

*Closing the app.* While transactions of a run are still waiting to be sent, closing the window
asks first: **Keep open**, or **Close anyway**. Closing (or a crash) loses the transactions not
sent yet, because nothing of a run is kept on disk. The transactions already sent are ordinary
transactions and confirm as usual; once they are confirmed, plan again and their outputs are
picked up.

*Afterwards.* Each transaction appears in **Activity** as one row for its fee only (for
example −0.0015 RTM), titled **Input consolidation**, so a list of small minus amounts is not
a mystery. The title comes from the transaction itself (two or more of your inputs combined
into one output of yours), so it stays after a restart or a restore, and it also names a sweep
or a combine you made by hand. A send to yourself from a single input keeps its usual title.

*Privacy.* Combining inputs links their addresses together on the blockchain: anyone who reads
the chain can see they have one owner. An unused address keeps the combined output apart from
the addresses you have already shared.

From the command line, `rl-cli consolidate --below <SATS>` does the same, one round per run,
and prints the same warning when a second run is needed (see the
[CLI reference](#cli-reference)).

### Smartnode collateral

A coin of exactly the smartnode collateral amount (1,800,000 RTM) is locked by itself, so no send,
sweep or consolidation spends it. Each such coin has a row with its amount, where it sits on the
chain, and **Unlock** or **Lock**. **Unlock** asks first: spending that coin ends its smartnode,
which then earns no more rewards.

### Dust

Coins too small to move economically are frozen when they arrive. Each one has a row with
**Unfreeze**, which lets you spend it with your other coins. **Include dust in consolidation** is
off by default: spending dust together with real coins lets an observer link your addresses (a
dust attack).

---

## Settings

![Settings](../reports/p5-shots/settings-light-1024x700.png)

The **Settings** screen leads to three pages, **Network and peers**, **Security** and
**About**. Below them it holds **Language**, **Currency**, **General** (**Explorer links**),
**Theme** (**Light**, **Dark** or **System**), **Palette**, **Time** and **Decimal
places**, and then the **Services** section.

**Language** offers English and 25 more: Chinese (Simplified), Czech, Danish, Dutch, Filipino,
Finnish, French, German, Greek, Hungarian, Indonesian, Italian, Japanese, Korean, Malay,
Norwegian, Polish, Portuguese, Romanian, Russian, Spanish, Swedish, Turkish, Ukrainian and
Vietnamese. Open the list, type to search (a language's own name or its English one) and pick
one: the app changes at once. The translations are machine-made and machine-checked; a text
without one stays English. Recovery words, RTM, this guide, the command line, the exported CSV
file and a few technical messages are English in every language. Dates follow the language,
times follow **Time format**. Chinese, Japanese and Korean use the computer's fonts: Windows has
them; on Linux install one if the letters show as boxes (for example `fonts-noto-cjk`).

**Palette** offers **Blue**, **Ink** and **Raptoreum Classic** (the raptoreum.com colors).
Picking one applies at once and is saved in `gui.toml` as `scheme`. A new install
starts with **Light** and **Blue**. An upgrade keeps what you saved; if `gui.toml` holds no
`scheme` yet, the palette is **Blue**.

**Explorer links** (on by default) make the transaction id and the addresses in a transaction's
detail open the block explorer in your browser; turning the switch off removes the links at
once, no restart.

**Time** sets how the app shows times; both settings apply at once. **Time format** is
**12-hour** (the default) or **24-hour**. **Manually adjust time zone** is off by default, so
times follow your computer's time zone, and the greyed-out **Time zone** drop-down shows that
zone. Turn the switch on to pick a zone: open the drop-down, type to search, use Up and Down to
move, Return to pick and Escape to close. Each zone shows its short name and its offset now,
for example "America/New_York (EST, UTC-5)". Turning the switch off keeps your pick for next
time but stops using it. If the saved zone is one this version does not know (it was renamed,
or a newer version saved it), the app starts with the switch off and uses your computer's zone;
your other settings are kept. Dates and times on Home, in Activity and in a transaction's detail
follow this zone, and the detail's time carries the zone's short name for that moment, for
example "Jul 4, 2026, 12:00 PM EDT" (a zone without a letter name shows its offset, such as
"UTC+4"). The date in a backup file's suggested name follows it too.

**Decimal places** sets how many decimals RTM amounts show while you browse: from 0 (whole
RTM) to 8 (the exact amount), 2 by default. A pick applies at once and is saved in `gui.toml`
as `rtm_decimals`. Amounts are always rounded down, never up, so the app never shows more than is there:
at 2 places 1,234.56789012 RTM shows as 1,234.56 RTM, and a payment you sent is cut the same
way. An amount that would show as zero reads "< 0.01 RTM" ("< 1 RTM" at 0 places,
"< 0.0001 RTM" at 4). The live example under the choices shows the rule for your pick. It
covers Home (the balances and **Recent activity**), Activity, Futures and the received totals in
Receive's address list; the fiat line under the balance is unchanged. Amounts stay exact wherever
you act on them or check them: the send review and every other review or confirm sheet, fees
(the consolidation summary's too), a transaction's detail, the amount box, the CSV export and
rl-cli.

### Network and peers

![Network](../reports/p5-shots/settings-network-light-1024x700.png)

The page (titled **Network**) starts with the live peer line, for example "8/8 Peers - 8 Subnets":
how many peers are connected out of the limit, and in how many different subnets (/16 address
ranges) they sit. A screen reader reads it as a sentence, the same one Home's line gives, for
example "8 of 8 peers connected, 8 subnets". **Show peers on Home** (on by default) shows the
same line on Home under the
sync line; the switch applies at once. Under the **Connections**
heading:

- **Use a SOCKS5 proxy** — off by default. Turn it on (and press **Save**) to send *every*
  connection (peers, Electrum, prices, updates, IPFS) through the address in **SOCKS5 proxy**.
  None connect direct, and if the proxy is down the wallet does not connect (fail-closed). The
  switch will not turn on while the address is not valid. A proxy you had set before this
  switch existed stays on.
- **SOCKS5 proxy** — a `socks5://host:port` address, prefilled with Tor's default
  (`socks5://127.0.0.1:9050`; Tor Browser uses port 9150). While the switch is off the box is
  greyed out: the address is kept but *not used*, and every connection goes direct.
- **Enable Electrum** — turn the verified-Electrum accelerator on or off, with the privacy note
  that the server learns your addresses.
- **Electrum servers** — override the curated servers (comma-separated `host:port`; port 50002
  is TLS, 50001 plain).
- **Save** reconnects the network with your changes.

*Server certificates.* The wallet remembers each Electrum server's TLS key the first time it
connects (the curated servers come with theirs) and stops using a server whose key changes
later. The page then lists every refused server, one per line ("The certificate of <server>
changed, so the wallet doesn't use this server: …"), and the wallet goes on with its other
servers or with peers. **Trust the new certificate** asks first (**Trust the new
certificate?**, with the old and the new key's short fingerprints): press **Trust** only if you
know the server changed its key. If you're not sure, press **Cancel**: the wallet keeps using
its other servers, and the next **Trust the new certificate** moves to the next refused server.
A key the app ships for a server stays accepted after you trust a new one. A server that renews
its certificate with a new key is refused until you trust it or an update adds the new key; the
wallet keeps working through its other servers or peers.

If the saved certificates file (`electrum-pins.txt` in the data folder) can't be written, the
wallet does not use a server it has not met before and says so once: "The certificate of
<server> can't be recorded because the saved certificates file (electrum-pins.txt in the data
folder) can't be written, so the wallet doesn't use this server: check that the data folder is
writable and not full". If that file is damaged, the page says so and the wallet uses only the
servers whose certificates it ships with; move the file aside to start over.

### Security

![Security](../reports/p5-shots/settings-security-light-1024x700.png)

- **Auto-lock** — the wallet locks itself after this many **Idle minutes** (1–60, 10 to start;
  see [Lock](#lock)). **Lock now** beside it locks the wallet at once.
- **Change password** — set a new vault password (**Current password**, **New password**,
  **Repeat the new password**), with the same checklist as Create: the button turns on only
  when the new password meets the rule (see *The password rule* under
  [First run](#first-run--create-a-wallet)). With Two-Factor Authentication (2FA) on, it also asks for an
  **Authenticator code**. If your current password was made before the rule and does not meet
  it, a line here says so until you change it.
- **Sending** — the switch **Ask again before sending**, on to start. On, sending needs the
  5-minute sending window (see [Send](#send)), and the line under the switch says: *If you turn
  this off, anyone at this computer can send while the wallet is unlocked.* Off, there is no
  window, and the line says: *Anyone at this computer can send while the wallet is unlocked.*
  Either way the switch moves only after a small prompt:
  turning it off asks for your **Password**, and also a **Code** when 2FA is on
  (**Turn off**); turning it back on asks for your password (**Turn on**). **Cancel** leaves it
  as it was.
- **Show words (the backup)** — with your password (**Your password**, plus **Your code** when
  2FA is on), re-display the 24 words. *Shown here only, for 5 minutes. Keep them
  private: they ARE the backup. Tools also saves an encrypted wallet file.* That is **Tools →
  Back up the wallet file (encrypted)** (see [Back up and restore](#back-up-and-restore)). The
  words hide on their own after 5 minutes (a countdown beside them shows the time left, and
  activity does not extend it), when you leave the page, when another window comes in front of
  the app or it is minimized, and when the wallet locks; **Hide words** (or Escape) hides them
  at once.
- **Two-Factor Authentication (2FA)** — see below.

#### Two-Factor Authentication (2FA)

2FA asks for a 6-digit code from an authenticator app on your phone (Google
Authenticator, Aegis, Authy, Microsoft Authenticator, 1Password and others) as well as your
password. The page says what it does, always:

> Asks for a code from your authenticator app when you unlock. It protects this app on this
> computer. Someone with a copy of your wallet file and your password can still open it, so
> keep a strong password.

With it on, the app asks for a code:

- at every unlock (start, after auto-lock, after **Lock now**);
- to open each 5-minute sending window (the code alone, no password);
- always, even inside an open window: to show the words, change the password, make a backup
  file, turn **Ask again before sending** off and turn 2FA off.

A code works once. If you just used one, wait for the next code your app shows. Five wrong
codes in a row make you wait 30 seconds, then longer each time, up to 15 minutes; restarting
the app does not end the wait. Codes depend on the time: if a code fails and this computer's
clock looks wrong next to the latest block, the app says "Check this computer's date and time."
instead of "That code is not right. Try again."

*Turn it on.* Press **Turn 2FA ON**. One page, **Two-Factor Authentication (2FA)**, shows a QR code
and the setup key: "Open your authenticator app and scan this, or type the key." Then type
the code your app shows in **Code from your app** (the keyboard focus starts there), your
**Wallet password**, and press
**Turn on**. **Cancel** leaves without turning anything on. While **Turn on** is working, **Cancel** is off; if you
leave the page then, 2FA may still turn on, and a message says so.

- A wallet made from recovery words: the page reminds you that *your recovery words still open
  this wallet without a code.* Keep them safe.
- A wallet made only from imported keys (no words): the page also shows one **Reset code**.
  Write it down and switch on **I have saved this**: **Turn on** stays off until you do. Without
  the reset code you will need your original key or file to turn 2FA off if you
  lose your phone. Each new setup makes a new reset code.
- The page closes after 5 minutes, when you leave it, and when the wallet locks; start again
  from Settings. While it shows, Windows and macOS keep the window out of screenshots and screen
  recordings. Linux does not, so make sure nothing is recording your screen.

*Turn it off.* Press **Turn 2FA OFF**, enter your **Wallet password** and the
**Code from your app**, and press **Turn 2FA OFF** again (**Keep it on** cancels).

*Lost your phone?* On the lock screen, press **Lost your authenticator?**. The page opens with
the keyboard focus in its first box. After 5 minutes without input the page closes itself, its
boxes empty, and the lock screen is back: press **Lost your authenticator?** to start again.

- A wallet made from recovery words asks for your **Recovery words**, the **Passphrase
  (optional)** if the wallet has one, and your **Wallet password**.
- A wallet made only from imported keys asks for the **Reset code** you saved and your
  **Wallet password**.

Press **Turn 2FA OFF**. If everything matches, 2FA is off; the wallet
stays locked, so unlock it with your password and set 2FA up again with the new
phone. Your labels, history and settings stay as they are: nothing is restored or rescanned. A
wrong entry says only "That did not match this wallet." and counts like a wrong code. Until
2FA is on again, the Security page says "2FA was turned off with the
recovery words on …" (or "with the reset code"), so you notice if someone else did it.

2FA protects Raptor Lite on this computer. It does not protect a copy of the wallet
file or a backup file: anyone who has one needs only your password. It does not change the
password rule, and your recovery words still restore the wallet anywhere without a code.

### Services

The **Services** section, at the bottom of the Settings screen, holds the outbound online
services. They are optional and fail-closed — turning one off never blocks the wallet. Each
change is saved as you make it.

- **Show RTM prices** — fetches the live RTM price from CoinGecko (that request exposes your IP
  to them). Home then shows what your balance is worth under **Available** (for example
  `≈ $12.00`), in the currency picked under **Currency**; a new pick shows on Home as soon as its
  price arrives. While no price can be had (offline, or the price server is busy or out of
  reach), Home shows `≈ —` in its place; point at it for a short note. While Home is shown,
  Raptor Lite tries again every two minutes and the figure comes back by itself. On the Send
  screen, an amount typed in **Fiat** mode is cleared if the price goes away or you change the
  currency, so it is never sent as an RTM amount. Turning **Fiat** off yourself changes the
  amount into RTM at the current price instead, or clears it when there is no price; turning it
  on clears an amount typed in RTM. With the switch off, Home shows no price line at all
  (nothing is fetched).
- **Check for updates** — asks GitHub once a day whether a newer Raptor Lite exists; nothing is
  downloaded automatically.
- **Check asset names with the Raptoreum explorer** — only when you create an asset: sends the
  name you pick to explorer.raptoreum.com. It starts on. Turn it off and no name is sent; this
  switch is saved at once.
- **IPFS asset previews** — downloads a preview image from the IPFS gateway only when you open
  an asset. Choose **Ask first** (a consent sheet on the first preview), **Always on**, or
  **Off**.

From the command line, `rl-cli services set <name> on|off|ask` manages three of them — names
are `fiat-price`, `update-check`, `ipfs-previews` (`ask` only applies to `ipfs-previews`). The asset
name check has its switch in Settings only.

---

## Back up and restore

*The 24 words are the backup* — for the coins on addresses the words derive. There is no cloud
backup. Write the words down in a safe place; anyone who has the words (and, if you set one, the
passphrase) can restore your wallet. You can re-show the words at any time under
**Settings → Security** with your password.

### The encrypted backup file

**Tools → Back up the wallet file (encrypted)** saves a copy of the whole wallet file. Enter
the **Wallet password** (and the **2FA code**, if 2FA is on) and press **Save
wallet file…**. The password is asked every time, also while the wallet is unlocked and inside
an open sending window. The system's Save dialog opens on a suggested name with today's date
(the day in the time zone the app shows, see *Time* under [Settings](#settings)) and the
`.rlbackup` ending; pick a folder and change the name if you like. **Cancel** in the dialog
saves nothing and empties the password and code boxes. If you pick a file that is already
there, the dialog asks before replacing it, and the old file stays whole until the new one is
complete. Only a file the dialog asked about is replaced: if a file with that name appears after
the dialog closed, it is kept and the app says "A file with that name is already there. Pick
another name." The app never writes the file's
path to its log, and the line that says the backup was saved names the file, not its folder.

*Where it can't go.* A backup can't be saved inside Raptor Lite's data folder (the wallet
itself lives there, so a copy beside it protects little), or inside its wallets or chain
folder (also when that folder is linked elsewhere): the app says "Choose a folder outside
Raptor Lite's data folder." and saves nothing. `rl-cli backup` refuses it too, before it reads
the password. If the wallet locks while the Save dialog is open, nothing is saved; after you
unlock, the app says "The wallet locked while the Save dialog was open. Nothing was saved." On
Linux the dialog comes from the desktop portal (`xdg-desktop-portal`) or `zenity`; with
neither installed the app says "No file dialog is available. Install xdg-desktop-portal or
zenity, then try again." The same rules hold for **Export transactions** (see
[Tools](#tools)), linked wallets and chain folders included.

What the file holds: the wallet's vault, locked with your password — the keys from the words
*and* any keys you imported — plus, readable to anyone who has the file, your addresses, labels,
history and the account's public key (xpub). Keep it private, like the words. On Linux the file
is created readable by you only (`0600`); on Windows it takes the permissions of the folder you
save it in. A watch-only wallet backs up too; its file holds no keys. The app makes a backup
only when you press **Save wallet file…** and pick a file: nothing is saved, sent or uploaded on
its own. The file is sealed with your wallet password (format version 2, ADR-0005), so a backup
that was changed after it was made is refused.

*2FA does not protect the backup file.* Anyone who has the file needs only your
wallet password to open its vault with their own tool. The code is asked when you make the
backup and when the restored wallet unlocks in Raptor Lite, but that protects the app, not the
file.

To restore it, choose **Import a Key or Wallet** on the welcome screen, then the
**Raptor Lite backup file** row. Under **Backup
file**, press **Choose wallet file…** (the keyboard focus starts on it): the system's Open
dialog lists backup files (**Raptor Lite backup**, the `.rlbackup` ending). If your backup has
another name, switch the dialog's file type to **All files**. Then enter a
**Wallet name** and the **Backup password** (the wallet password the backup was made with) and
press **Restore**. The wallet opens locked: unlock it with the backup's password (and code, if
2FA was on). It then catches up from where the backup was made. An unconfirmed send in the
backup is not lost: it comes back as Unconfirmed, its coins stay held, and the wallet sends it
again (see [Send](#send)). If you paid again after that send was dropped, check **Activity**
after the restore: the restored wallet can send the old payment as well. A wrong password
and a backup that is damaged at its start look the same to the app, so both say "Wrong password,
or the backup file is damaged." A file that is not
a Raptor Lite backup or is damaged (also one that was changed after it was made), a backup from
a newer version, or a wallet that is already on this computer is refused, and nothing is
created. Backups from early test builds of Raptor Lite can't be restored: open that wallet in
Raptor Lite and make a new backup. From the command line: `rl-cli backup --out <file>` and
`rl-cli restore-backup --file <file> --name <name>` (see the [CLI reference](#cli-reference)).

**Keys you imported are not covered by the words.** Keys brought in with `rl-cli import` (a WIF)
or as the non-HD keys of a `dumpwallet` restore are not derived from the words: they live only
in the wallet's vault. The encrypted backup file carries them (it holds the vault); the words do
not. If you keep receiving on such an address, keep the original WIF or dump file or a fresh
backup file — or move the coins with `rl-cli sweep` to an address the words do cover. A restore
from the words alone will not bring imported coins back.

Store your data directory separately if you want a convenience copy of cached chain data — but
restoring it does *not* recover keys. The words recover the keys the words derive; imported
keys come back only from their WIF or dump file, or from an encrypted backup file.

---

## Lock

![Lock](../reports/p5-shots/lock-light-1024x700.png)

*The padlock.* The open padlock at the right of the top bar shows that the wallet is unlocked.
Click it (or press Space or Return on it) to lock at once; there is no confirm, since locking is
always safe. Rest the mouse on it, or move the keyboard focus to it, and a tooltip shows the
time left, for example "Locks in 12:40 · Sending open for 3:10". When the sending window is
closed it says "Sending needs your code" (2FA on) or "Sending needs your password";
with **Ask again before sending** off it shows only "Locks in 12:40". Hovering does not count
as activity, so the countdown keeps running while you watch it.

*Lock now.* **Lock now** on the Security page and on the review sheet does the same as the
padlock (on the sheet it also cancels the send).

*Auto-lock.* The wallet locks itself after the **Idle minutes** you set in
**Settings → Security** (1–60; 10 to start). A key press, a click or an edit counts as
activity; moving the mouse or hovering does not. A value outside 1–60 typed into `gui.toml`
by hand is read as the nearest end of that range. If the computer sleeps for more than a
minute, the wallet locks as soon as it wakes. Auto-lock cannot be turned off.

Every lock forgets the keys, closes the sending window, cancels an open review sheet and
empties every password and code box.

*The lock screen.* While locked, the app shows only the **Wallet locked** screen: enter your
**Password** (and, with Two-Factor Authentication (2FA) on, the **Code** from your authenticator app) and press
**Unlock**. Enter works too, Escape does nothing. After five wrong passwords in a row, each
further try waits a little ("Wrong password. Try again in 2 seconds."), up to 30 seconds. With
2FA on, the code box comes with **Lost your authenticator?**, which opens the reset (see
[Two-Factor Authentication (2FA)](#two-factor-authentication-2fa)). If the wallet file was changed outside Raptor Lite so
that it no longer matches its keys, the screen says so and does not unlock: restore the wallet
from its words or a backup file.

### If you forget your password

Nobody can look the password up: it is the key of the wallet file. But the recovery words are
everything the wallet protects, so they can set a new one. On the lock screen, press **Forgot
your password?** and enter your **Recovery words**, the **Passphrase (optional)** if the wallet
has one, and the new password twice (**New password**, **Repeat the new password**; the password
rule applies). Press **Set new password**. The lock screen says "Your new password is set. Unlock
with it."

- Your coins, history, labels, contacts and settings stay as they are: nothing is restored or
  rescanned.
- If Two-Factor Authentication (2FA) was on, it is off afterwards, because its secret was locked
  with the old password. Remove the old entry from your authenticator app and set 2FA up again.
- Backup files you saved before keep their old password. Make a new one.
- After 5 minutes without input the page closes itself and its boxes empty.

*A wallet with imported private keys can't do this*, whether it was made from a private key or a
dump file or a key was imported into it: those keys were only in the locked file, and words can't
bring them back. The page says so. What gets your coins back there is what you kept:

1. Close Raptor Lite and move its data folder somewhere safe (don't delete it: you may remember
   the password; see [Data directory](#data-directory)).
2. Start Raptor Lite and, on the Welcome page, use **Import a Key or Wallet** (a backup
   file asks for the password it was made
   with).

Labels and contacts of the old folder don't come with a private key or a dump file; a backup
file has them.

What the vault password protects at rest: the seed words and private keys (the vault blob in
`wallet.sqlite`) are encrypted. What it does not protect: the account xpub (every address the
wallet will ever have), the transaction history, labels and contacts are plain SQLite, readable
without the password. On Unix the data directory is created `0700` and `wallet.sqlite` and
`gui.toml` are `0600`, so another local user on the same machine cannot read them; on Windows
`%APPDATA%` is per-user already.

---

## Troubleshooting

### Diagnostics log

The GUI's diagnostic lines (peer connections, sync steps, errors) go to a log file in the data
directory — the Windows GUI opens no console window, and a Linux app started from the desktop
has no terminal:

- Windows: `%APPDATA%\RaptorLite\logs\rl-gui.log` — the current log.
- Linux: `~/.local/share/raptorlite/logs/rl-gui.log` (`$XDG_DATA_HOME/raptorlite/logs/` if you
  set `XDG_DATA_HOME`).
- If you set `RL_DATA_DIR`, the log is under `logs/` in that directory instead.
- `rl-gui.log.1` beside it — the previous part. The log is capped at two files of 5 MiB each;
  the oldest lines are dropped first.

Each start of the app writes a `--- raptor-lite <version> start` line; a run that ended with an
error ends with an `exited with code` line. Most lines are normal: peers that are offline or
refuse connections show up as "connect timed out" or "handshake failed", and the wallet simply
tries other peers. The log never contains seed words, passwords or keys.

### "Raptor Lite is already running with this wallet folder"

Only one copy of Raptor Lite can use a wallet folder at a time. If you start the app again while it
is already open (for example, its window is minimized or behind another window), the second copy
shows this message with a **Quit** button and does not open the wallet: find the first window on
the taskbar instead. While the app (or `rl-cli sync --follow`) has the wallet open, the
read-only `rl-cli` commands still work on the same folder: `balance`, `history`, `assets`,
`future list`, `status`, `peers` and `xpub`. Every other command (`send`, `receive`, `sync`,
`restore`, `import`, `services`, `price` and the rest) stops with the same message and exit
code 3 and changes nothing; close the app first. After a crash nothing needs cleaning up: the
next start works.

Release check (Windows, manual): double-click `rl-gui.exe` twice; one wallet window opens, and the
second start shows only this message.

### No peers / not syncing

- The wallet finds peers in tiers: peers it has talked to before (best score first), then the
  curated seed list shipped in the binary, then peers it knows of but has never handshaken. If
  you pass `--connect` endpoints, those are used alone. Once the smartnode list is known,
  smartnode addresses are preferred. It always keeps at least two distinct /16 networks among
  outbound peers.
- Check **Settings → Network** for the live connection count, and run `rl-cli status` to see the
  tip and sync progress and `rl-cli peers` to see connected peers and /16 diversity.
- Behind a firewall? Turn on **Use a SOCKS5 proxy** in **Settings → Network** with your
  proxy's address in **SOCKS5 proxy** (Tor works) and press **Save**. While the switch is on, no
  connection goes direct, which often resolves reachability problems; while it is off, the
  address in the box is not used.
- If `status` shows the network reconnecting, wait; the app re-establishes peers automatically.

### Slow sync

Sync speed depends on peer and network conditions, which are outside the wallet's control. The
recorded targets (see the changelog's known limitations) are: a new wallet under 15 s, a
full-history P2P restore under 10 minutes, and an Electrum fast restore under 30 s — all soft
targets, not guarantees. As of this release, a new wallet and a full-history P2P restore take
longer than their targets, and a fast restore runs close to 30 s (sometimes over); the details
are in the changelog's known limitations.

- To catch a stale wallet up quickly, run `rl-cli sync`, which runs until the wallet is steady
  (add `--timeout 5m` to stop after a duration). A one-shot short `sync` saves progress per scan
  batch, so for a very stale wallet use a longer run (or the GUI, which runs a catch-up sync).
- Restore or import in **Fast** mode (the default; it works with **Enable Electrum** off too);
  the answers are still verified against your own headers.
- `rl-cli sync --follow` keeps following new tips after steady state (a steady-state pump every
  5 s) until Ctrl-C.

### Electrum off

If you disabled Electrum, the wallet falls back to P2P only: everything still works and is fully
self-verified, but syncs are slower. A **Fast** restore or import still asks the Electrum servers
for that one scan (pick **Private** to avoid it). Turn **Enable Electrum** back on
under **Settings → Network** when you want the speed. Note again the privacy trade-off: the Electrum
server learns your wallet's addresses.

### A future looks spendable but isn't (or vice versa)

If a coin was spent by an old future and you restore in **Private** mode, the wallet shows it as
spendable until it has read the blocks that hold futures (see *Futures and assets* under
*Restore*); it does not call the balance final before that. A wallet restored in **Private** mode
by a version that did not read them (1.0.0-rc.2 and older) keeps showing it: restore it again, in
either mode.

### Times differ from the Windows clock

If Windows has "Adjust for daylight saving time automatically" turned off, Raptor Lite still
shows your zone's daylight-saving time (for example "12:00 PM EDT"): the right moment, labelled,
but it can differ from the taskbar clock by an hour. To match the clock, open **Settings**, turn
on **Manually adjust time zone** under **Time** and pick a fixed-offset zone: `Etc/GMT+5`, for
example, shows times as "UTC-5" all year.

### Update check

**Settings → About** shows the running version and the latest release from GitHub
(`rl-cli update-check` does the same). Nothing is downloaded automatically — you install a new
release yourself.

---

## CLI reference

`rl-cli` is the scriptable front-end. Global options, accepted by most commands:

| Option | Meaning |
|---|---|
| `--data-dir <PATH>` | Data directory (defaults as described in *Install*). |
| `--network <mainnet\|regtest>` | Network; mainnet's canonical name is `main`. Default `mainnet`. |
| `--connect <HOST:PORT[,...]>` | P2P endpoints for a `send` broadcast — the send opens these peers, writes the tx to the senders and keeps one unwritten for its relay echo, so pass at least three. |
| `--socks5 <SOCKS5_URL>` | Route every connection through a SOCKS5 proxy (fail-closed). |
| `--json` | Strict JSON output (where supported). |
| `--code <CODE>` | Two-Factor Authentication (2FA) code from your authenticator app, for `send`, `sweep`, `consolidate`, `asset send`, `future send`, `backup` and `address` / `receive --password-file` on a wallet with 2FA on; without it (and without `RL_2FA_CODE`) the CLI asks at a terminal (`2FA code:`; the terminal shows what you type) and stops with an error otherwise, never waiting for input. A code works once. The CLI cannot set up, turn off or reset 2FA: use the app. |
| `RL_2FA_CODE` | Environment fallback for `--code` (the flag wins); never printed. |
| `-V, --version` / `-h, --help` | Version / help. |

**The sending window in the CLI.** The CLI has no session: each command that spends unlocks the
wallet with your password (and code), and that unlock opens the 5-minute sending window, so
the command's own confirm goes through. If an interactive `confirm send?` waits longer than 5
minutes, the CLI says the window closed, sends nothing and exits with `2`: run the command
again.

Commands:

| Command | What it does |
|---|---|
| `create` | Create a new wallet; prints the mnemonic exactly once. `--name`, `--password-file` (or hidden `--password`), `--passphrase-file`. |
| `restore` | Restore from `--words-file` / `--file` (dumpwallet) / `--wif-file` / `--xpub` (watch-only), or the hidden inline `--words` / `--wif`. `--password-file`, `--passphrase-file`, `--name`, `--birthday <YYYY-MM>` (skips the blocks before that month), `--fast` and `--electrum` (see `restore --help`). |
| `import <WIF_FILE>` | Import a WIF key file into the wallet (`-` = stdin). `--password-file`. |
| `backup --out <FILE>` | Write an encrypted backup of the wallet file to a new FILE (the same file as Tools → Back up the wallet file (encrypted)). Needs the wallet password on every run (`--password-file`), and the 2FA code when 2FA is on (`--code`, `$RL_2FA_CODE`, or asked at a terminal). Never overwrites a file: an existing FILE exits `3`. FILE must be outside the data directory, where the wallet itself lives, and outside its wallets and chain folders (also when one is linked elsewhere): such a FILE exits `1` with `the backup can't go in the data directory: choose a folder outside it`. It exits before the password is read. Keep the file private. `--json`. |
| `restore-backup --file <FILE> --name <NAME>` | Restore a backup file as a new wallet in a data folder that has no wallet yet (`--name` defaults to `main`). `--password-file` takes the wallet password the backup was made with. A wrong password exits `2` with `wrong password, or the backup file is damaged: enter the wallet password the backup was made with` (a backup whose password-check part of the header is damaged fails the same check, so it gets the same message and exit code); another damaged or changed file, a backup from an early test build ("make a new backup") or from a newer version exits `4`; a data folder that already has a wallet exits `3`. The wallet comes back locked. `--json`. |
| `address` / `receive` | Print the next unused receive address (`receive` is the v1 name). `--label`, `--password-file`. |
| `xpub` | Print the wallet's account xpub. |
| `version` | Print the CLI version (no runtime). |
| `sync` | Run until the wallet is synced, printing progress. `--timeout`, `--follow`, `--follow-secs`, `--electrum`, `--electrum-server`. |
| `balance` | Print RTM balances (confirmed / unconfirmed / future-locked / maturing rewards). |
| `assets` | List per-asset holdings (id, name, decimals, amount, unique ranges). |
| `asset create` | Create an asset: draft it, show the review, confirm and broadcast. `--name`, `--decimals`, `--amount-per-mint`, `--mints`, `--owner`, `--mint-to`, `--updatable`, `--ipfs-hash`, `--password-file`, `--yes`. Run `sync` first. |
| `asset mint <ID>` | Sync, draft the next mint of an asset this wallet owns, show the review, confirm and broadcast. `--timeout`, `--password-file`, `--yes`. |
| `asset owned` | List the assets this wallet can mint, with the mints used and the supply. |
| `asset send` | Draft and broadcast an asset transfer. `--asset`, `--to`, `--amount`, `--unique-id`, `--password-file`. |
| `asset resolve` | Resolve one asset's metadata now (turns Electrum on for its own run). `<ID>` positional. |
| `history` | Print transaction history. `--from`, `--to`, `--label`, `--asset`, `--limit`. |
| `send <TO> <AMOUNT_SATS>` | Draft a spend, show it, confirm and broadcast. `--fee-rate`, `--label`, `--password-file`, `--yes`, `--fee-included` (the typed amount is the TOTAL sent — payment plus miner fee; the recipient gets AMOUNT_SATS − fee), `--allow-high-fee` (accepts a fee over 1 RTM for this run). |
| `sweep` | Move every imported coin into a fresh address of the HD account. `--to-internal`, `--password-file`, `--yes`. Offered, never automatic. |
| `consolidate --below <SATS>` | Input consolidation: combine the inputs in a block (one confirmation or more) worth less than SATS into a few large ones (inputs worth less than the fee to move them stay, and one run makes at most 100 transactions), paid to one of this wallet's own addresses (default: its first receive address; `--to <ADDR>` another of its own; `--unused` the address Receive shows). Prints the plan (what this run sends: its transactions, inputs and fee; the destination) and sends nothing. With `--yes` it signs and sends that one round and ends; it waits for no block. One line per change. Ctrl-C stops it: the transaction being sent finishes and nothing after it is sent. Exit `0` when every transaction was sent, else `3`. When one run cannot finish the job (some of the new outputs are still under SATS), the plan says so. Then, and also after a one-round run while inputs under SATS are still unconfirmed, a run that sent at least one transaction (also a stopped or partly refused one) ends with the line `Warning: Some outputs were below your chosen consolidation threshold. If you want to complete consolidation, you must wait for these transactions to confirm (usually 1 block) and then run the consolidation process again.` (with `--json`, the end object's `"warning"`; `null` otherwise): wait for its transactions to confirm, run `sync`, then run the command again. When a run ends after a refusal for the fee, it prints `the network refused a transaction as paying too little fee: plan again with a higher --fee-rate (priority is 2 sat/vB)`; with `--json`, the end object's `progress` has `"fee_too_low": true`. `--fee-rate`, `--allow-high-fee` (this run's fees over 1 RTM), `--password-file`, `--code`, `--json` (one JSON object per line: the plan, each change, the end; in the plan object, this run's transactions, inputs and fee are `rounds[0]`, while `total_fee_sats` and `result_coins` count every round of the plan, the later runs included). Run `sync` first so the plan sees every input. |
| `future send` | Draft and broadcast a future (type-7) lock. `--to`, `--amount`, `--after-blocks`, `--after-time`, `--password-file`, `--yes`. |
| `future list` | List the wallet's future locks with the unlock countdown. |
| `status` | Print tip, chainlock state, sync progress and live finality modes. |
| `peers` | Print connected peers, slot limit and /16-subnet diversity. |
| `price` | Print the RTM fiat price (CoinGecko; `—` when off or failed). |
| `update-check` | Print the latest release (GitHub; nothing is downloaded). |
| `services set` | Set a service toggle: `fiat-price`, `update-check`, `ipfs-previews` → `on`/`off` (`ask` only for `ipfs-previews`). |

Run `rl-cli <command> --help` for every flag on a command.

**Exit codes:** `0` ok · `1` usage error (bad arguments, missing input, a `backup --out` inside
the data directory or its wallets or chain folder, or a new password the password rule refuses:
the message is the rule's sentence) · `2` vault / wrong password, 2FA code or a closed sending
window (at `restore-backup`, a wrong password and a backup whose password-check part of the
header is damaged look the same) · `3` store error (I/O, no wallet, wallet or backup file already
exists, runtime) · `4` import parse error (the restore/import source or backup file is malformed
or damaged, or from an early test build or a newer version) · `5` sync timed out before reaching
steady state. A send that exits `3` with "broadcast rejected" was refused by two network peers
and nothing was recorded: read the reason before you send again, and never let a script retry it
blindly. A refused send whose record stayed (the network had already shown it, or the wallet
could not take it out) also exits `3`, with "Two network peers refused the send (reason). This
payment may still go through; check Activity before sending again.": the payment and its coins
stay in the wallet, so check `history` before you send again.
