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
  It bundles the GUI and `rl-cli`; no packages are required.
- **`.deb`** — `raptor-lite_<version>_amd64.deb`. Install with your package manager:
  ```
  sudo dpkg -i raptor-lite_<version>_amd64.deb
  ```
  The `.deb` declares the shared libraries the GUI needs.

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
signature beside it. Download the files you want, their platform's checksum file and all their
`.minisig` files into one folder.

The release public key is `packaging/minisign.pub` in the source repository; never use a key that
came inside the download folder. Its key id is published in two independent places (the release
notes and the project's announcement): check that both match the id below before you trust a file.

*With bash* (Linux, or WSL / Git Bash on Windows):

```
tools/verify-release.sh <dir> [minisign.pub] [--allow-unsigned]
```

It verifies each checksum file's `.minisig` first, then checks every listed artifact against its
checksum and its `.minisig`, with the public key you pass (or `packaging/minisign.pub` — the
committed release key), and prints the key id to match against the published one. A key planted
inside the folder is ignored. Exit codes: `0` ok — or an unsigned release accepted with
`--allow-unsigned`; `1` a checksum or signature failed, a file in the folder is not listed, or
signatures exist but no usable key verifies them; `2` no `SHA256SUMS-*` file or an invalid key;
`3` checksums ok but *not signed* — an unsigned release is refused unless you pass
`--allow-unsigned`.

*On Windows without bash* (PowerShell, plus the minisign Windows binary from the minisign
project's releases), in the download folder:

```
minisign -Vm SHA256SUMS-windows -p minisign.pub
Get-FileHash -Algorithm SHA256 raptor-lite-<version>-setup.exe
minisign -Vm raptor-lite-<version>-setup.exe -p minisign.pub
```

The hash `Get-FileHash` prints must equal the file's line in `SHA256SUMS-windows` (upper or lower
case does not matter), and each `minisign` line must print "Signature and comment signature
verified". Do the same for the zip if you use it. The key id is the hex after "minisign public
key" on the first line of `minisign.pub`.

### Data directory

The wallet stores everything under one data directory:

- Windows: `%APPDATA%\RaptorLite`
- Linux: `$RL_DATA_DIR`, else `$XDG_DATA_HOME/raptorlite`, else `~/.local/share/raptorlite`

Both the GUI and `rl-cli` use the same directory, so a wallet you create in one is visible in
the other. Pass `--data-dir <PATH>` to either to use a different one.

---

## First run — create a wallet

On first launch the welcome screen offers **Create a new wallet**, **Restore from words**,
**Import a private key** and **Restore from a backup file**. Creating a wallet takes three steps.

![Create a wallet](../reports/p5-shots/onboarding-create-light-1024x700.png)

1. **Name and password.** Give the wallet a **Wallet name** (1–64 characters; no `/`, `\` or a
   leading `.`), choose a **Vault password** and type it again in **Repeat the password**, then
   press **Create wallet**. The password unlocks the keys; you will enter it when the app is
   locked and when sending.

   **The password rule.** A new password needs all five: **12 characters**,
   **An upper-case letter**, **A lower-case letter**, **A number** and **A special character**
   (any printable character that is not a letter, a digit or a space). A checklist under the box turns each
   line green with a tick as you meet it, and the button stays off until all five are met.
   A password on the built-in common list (`Password123!`) or one that contains the wallet's
   name is refused even with five green lines: "This password is too common. Choose
   another." Paste works, **Show** reveals what you typed, and the limit is 256 characters.
   Tip: a few random words with a capital, a number and a symbol are strong and easy to type.
   The same rule and checklist apply to restore, import and **Change password**, and
   `rl-cli` enforces it too. A wallet made from imported keys or a dump file has no recovery
   words: if you forget its password, keep your original key or file.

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

`create`, `restore`, `import`, `address`, `receive`, `send`, `sweep`, `asset send` and
`future send` take `--password-file`; `create`/`restore` also take `--passphrase-file`;
`restore` takes `--words-file` and `--wif-file`; `import`'s positional `WIF_FILE`
accepts `-` for stdin.

---

## Restore and import

Restore a wallet you created before, or import keys from another tool. The welcome screen keeps
the two apart: **Restore from words** takes your recovery words, and **Import a private key**
takes a dump file, a WIF key or an xpub. **Restore from a backup file** opens a backup file made
under **Tools** (see [Back up and restore](#back-up-and-restore)).

### Restore from words

![Restore](../reports/p5-shots/onboarding-restore-light-1024x700.png)

The **Restore a wallet** screen asks for a **Wallet name**, a **Vault password** (typed again
in **Repeat the password**), **Your 12 or 24 words** (pick **12 words** or **24 words**), and
**Passphrase (optional)** if your words had one. Then it asks **When was it created?** (see
*Birthday* below) and how to scan:

- **Private** (P2P only, slower). The wallet talks only to Raptoreum peers and verifies
  everything itself. This is the private choice.
- **Fast** (Electrum, verified). A curated Electrum server supplies history quickly, and every
  answer is proven against the wallet's own headers before it is used. The trade-off is
  privacy: *the Electrum server learns this wallet's addresses.*

Press **Restore wallet** to start. The restore shows its progress; you can close the window,
and it picks up where it left off when you open the wallet again.

**The old-futures note.** Under the **Private** choice the app warns:

> Private can miss futures and asset transactions older than about a day. If this wallet used
> them, choose Fast.

That is because the network does not include futures and asset transaction types in filtered
(P2P) blocks, so a private restore sees them only through full-block catch-up (roughly the last
day). If the wallet ever sent futures or assets, restore in **Fast** mode so nothing is missed.

**Birthday.** When restoring you are asked when the wallet was first used: pick a month, or
**I don't know**. A birthday bounds the scan — a recent birthday means a short restore;
**I don't know** scans the full history (slower, and the app shows what that costs before you
start).

### Import a private key

The **Import a wallet** screen
([`onboarding-import`](../reports/p5-shots/onboarding-import-light-1024x700.png)) asks for a
**Wallet name** and a **Vault password** (typed again in **Repeat the password**), then the
source:

- **Dump file** — a Raptoreum Core `dumpwallet` export; type its location in
  **dumpwallet file path**.
- **WIF** — one private key from another wallet, in **WIF private key**.
- **xpub** — a watch-only account key, in **Account xpub (watch-only)**. The wallet can receive
  and follow balances, but it cannot spend.

Press **Import wallet** to start. An imported wallet has no recovery words: if you forget its
password, keep your original key or file.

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

Addresses start with `R` on mainnet. Send RTM to this address from any Raptoreum source.

From the command line, `rl-cli receive` (or the alias `rl-cli address`) prints the next unused
address; `--label <L>` attaches an address-book label to it. Imported-key wallets need a
password (`--password-file`, or the hidden `--password`) to unlock the keychain first.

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
  **Total sent**. It is off for every new send, and it is on, and locked, while Send all is
  on (Send all already takes the fee out of the amount); a Future can't be made from a
  fee-included send. A **Fiat** toggle
  lets you type an amount in the selected currency and shows the RTM equivalent.
- **Fee** — three chips: **Minimum**, **Priority** and **Custom**. **Minimum** (1 sat/vB, the
  lowest rate the network relays) is the default and uses the wallet's default fee rate;
  **Priority** is 2 sat/vB. The line under the chips names the rate, for example
  "Minimum · 1 sat/vB (wallet default)". **Custom** opens **Custom fee (sat/vB)**, 1–1000.
- **Label** — optional; tag the destination.

![Review](../reports/p5-shots/send-review-light-1024x700.png)

Press **Next** and the review sheet (**Review send**) shows each output (the **Recipient** and
your change), the **Miner fee** and the **Total leaving your wallet**. Type your **Password**
and press **Confirm and send** to broadcast, or **Cancel** to go back: the transaction is written to two peers and a third — left unwritten —
must relay it back as an echo; a sender's rejection fails the send. Until the network confirms
it, the payment appears in **Activity** (below). A send that no peer echoes within 30 s is still
recorded as unconfirmed, and the app warns: "Sent — waiting for the network to confirm it" —
check Activity before sending again.

If the network refuses the send because its fee was too low, the app says so ("The network
refused the send: its fee was too low") and the Send form offers one button,
**Send again at Priority (2 sat/vB)**. It opens a new review for the same payment over the
same coins at the Priority rate — only the fee and your change differ — so only one of the two
can ever go through. Nothing is sent until you confirm it. If those coins are no longer all
available, no button appears: check Activity before sending again.

A sub-dust amount is refused before anything is drafted — you get an error, and nothing is
broadcast. A wrong vault password likewise stops the send as a hard error; nothing is written.

From the command line:
```
rl-cli send <ADDRESS> <AMOUNT_SATS> --password-file pw.txt --yes
```
`<AMOUNT_SATS>` is in satoshi (0.5 RTM = `50000000`). The default fee is the Minimum preset,
1 sat/vB (or the rate stored in your settings); `--fee-rate <SATS_PER_VB>` overrides it (1–1000;
2 is the Priority preset). Without `--yes` the CLI prompts you to confirm.

### Futures

A *future* is RTM sent now that the receiver can spend only after a set number of blocks, or
a set time, past its confirmation.

![Futures](../reports/p5-shots/futures-light-1024x700.png)

The **Futures** screen lists your **Incoming** and **Outgoing** locks, each with its amount,
unlock rule (blocks or time) and a live countdown. A lock is spendable when either trigger has
fired. **Send a future** opens the Send screen.

To send a future, fill in the Send form as usual and press **Next**. On the review sheet, turn
on **Make this a Future** and set the unlock: **Unlock after (blocks)**, a time from now in
**Days**, **Hours** and **Minutes**, or both (at least one; the earlier one unlocks). A lock
over one year asks you to tick **I understand — locked over one year** (over ten years, also
**I understand — locked over ten years**). Press **Build future send**: the sheet becomes
**Review future send** and shows the **Special (future) fee**, taken from spork 22 (currently
100 RTM on mainnet), on top of the miner fee *before* you confirm. A **Fee included** send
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
[Tools](#tools)).

Each row carries a status word:

- **Unconfirmed n/6** — the payment's confirmation count, growing toward six.
- **Confirmed** — six confirmations deep, every header PoW-verified.
- **Unverified** — one peer reported the payment and no second peer has relayed it yet.
- **Conflicted** — a double-spend of the same coins was seen.
- **Dropped** — an unconfirmed send that never reached a block (48 h).

Received funds count as **Available** and can be spent after one block, as the Raptoreum chain
allows, while the row still reads Unconfirmed 1/6, 2/6 and so on until six.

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
the same review sheet as an RTM send opens (**Review asset send**), and you confirm with your
password.

From the command line, `rl-cli asset send` moves an asset:

- *Fungible* — pass `--amount` in the asset's units (a plain decimal, e.g. `1.5`).
- *Unique* — name the ids with `--unique-id N ...`; the amount must equal their count.

To verify an asset's metadata from the command line:
```
rl-cli asset resolve <ID>
```
where `<ID>` is the asset id (the creating NewAsset txid, 64 hex chars).

---

## Address book

The **Address book** keeps named contacts.

![Address book](../reports/p5-shots/address-book-light-1024x700.png)

- **Add** opens a form with **Name** and **Address**.
- Each contact can be edited or deleted; deleting asks for confirmation.

You can also tag an address inline with `--label` on `send`, `receive` or `address`.

---

## Tools

**Tools** sits in the navigation above Settings. It holds the tools you need now and then: first
**Back up the wallet file (encrypted)** (see [Back up and restore](#back-up-and-restore)), then
**Input consolidation**.

### Input consolidation

A wallet that receives mining payouts or many small payments fills up with small coins. One
transaction can only hold so many of them (the network refuses a transaction above a size
limit), so a wallet with thousands of small coins cannot send a large amount
or use **Send all**: Send says "This wallet has too many small coins to send in one
transaction." and offers **Open Input Consolidation**. Input consolidation combines the small
coins into a few large ones, paid to one of this wallet's own addresses. Only the fees leave
the wallet.

- **Combine coins smaller than** — the threshold in RTM, 200 RTM to start. Every confirmed coin
  under it that a normal send could spend is combined. Coins that are locked in a future, not
  yet mature, still unconfirmed, or worth less than the fee to move them are left as they are,
  and the summary counts them.
- **Send the combined coins to** — **Your first address** to start, or another of this
  wallet's used or labelled addresses. **Unused address** fills in the address the Receive
  screen shows, and the same one again on a second press until it is paid.
- The fee — the same fee choice as on Send. A low fee is fine here: nothing is in a hurry.
- Under the form, a summary from the wallet's own plan: how many coins, how many
  transactions, about how many coins you end up with, the fee, and the coins too small to move.

Press **Input Consolidation** to review the plan. The review sheet,
**Review input consolidation**, shows the coins, the transactions of each round, the total fee,
the destination with its label, and the total leaving your wallet, which is the fees only. Type
your **Password** once and press **Confirm and send**: every transaction of every round is
signed now. **Cancel** goes back, and nothing is signed or sent.

*Rounds.* One transaction combines at most 600 coins, so many coins need several
transactions; round 1 sends them all right away. When round 1 leaves more than one combined
coin, round 2 combines those, and so on. The network takes a transaction only once the coins
it spends are in a block, so each later round goes out after the next block, usually about 2
minutes; the page counts down to it. The review sheet says how many rounds the plan needs.
*Keep Raptor Lite open until it finishes*: the app sends the later rounds itself. The wallet
may lock meanwhile; the run goes on, since every transaction was signed at confirm.

*Stop.* **Stop** stops before the next transaction. The one being sent finishes, the ones
already sent stay sent (each stands on its own), and nothing after it is sent; the coins of
the transactions not sent are unchanged.

*Closing the app.* While a round is still waiting, closing the window asks first:
**Keep open**, or **Close anyway**. Closing (or a crash) loses the rounds not sent yet, because
nothing of a run is kept on disk. The transactions already sent are ordinary transactions and
confirm as usual; once they are confirmed, plan again and the combined coins are picked up.

*Afterwards.* Each transaction appears in **Activity** as one row for its fee only (for
example −0.0015 RTM), titled **Input consolidation**, so a list of small minus amounts is not
a mystery. The title comes from the transaction itself (two or more of your coins combined
into one coin of yours), so it stays after a restart or a restore, and it also names a sweep
or a combine you made by hand. A send to yourself from a single coin keeps its usual title.

*Privacy.* Combining coins links their addresses together on the blockchain: anyone who reads
the chain can see they have one owner. An unused address keeps the combined coin apart from
the addresses you have already shared.

From the command line, `rl-cli consolidate --below <SATS>` does the same (see the
[CLI reference](#cli-reference)).

---

## Settings

![Settings](../reports/p5-shots/settings-light-1024x700.png)

The **Settings** screen leads to three pages, **Network and peers**, **Security** and
**About**. Below them it holds **Currency**, **General** (**Explorer links**), **Theme**
(**Light**, **Dark** or **System**) and **Colour scheme**, and then the **Services** section.

**Colour scheme** offers **Raptoreum Classic** (the raptoreum.com palette — the default),
**Blue**, and **Ink**. Picking one applies at once and is saved in `gui.toml` as `scheme`.
**Explorer links** (on by default) make the transaction id and the addresses in a transaction's
detail open the block explorer in your browser; turning the switch off removes the links at
once, no restart.

### Network and peers

![Network](../reports/p5-shots/settings-network-light-1024x700.png)

The page (titled **Network**) starts with the live peer line: how many peers are connected out
of the limit, and in how many network groups. Under the **Connections** heading:

- **SOCKS5 proxy** — a `socks5://host:port` URL. With it set, *every* connection (P2P, Electrum,
  the online services) goes through the proxy and none connect direct; a bad or unreachable
  proxy is a command error (fail-closed).
- **Enable Electrum** — turn the verified-Electrum accelerator on or off, with the privacy note
  that the server learns your addresses.
- **Electrum servers** — override the curated servers (comma-separated `host:port`; port 50002
  is TLS, 50001 plain).
- **Save** reconnects the network with your changes.

### Security

![Security](../reports/p5-shots/settings-security-light-1024x700.png)

- **Auto-lock** — the wallet locks itself after *N* idle minutes.
- **Change password** — set a new vault password (current + new + repeat), with the same
  checklist as Create: the button turns on only when the new password meets the rule.
- **Show words (the backup)** — with your password, re-display the 24 words. *Your password
  proves it's you. The words appear on this screen only — keep it private. The words ARE the
  backup: there is no file export.*

### Services

The **Services** section, at the bottom of the Settings screen, holds the outbound online
services. They are optional and fail-closed — turning one off never blocks the wallet. Press
**Save services** to keep your changes.

- **Show RTM prices** — fetches the live RTM price from CoinGecko (that request exposes your IP
  to them).
- **Check for updates** — asks GitHub once a day whether a newer Raptor Lite exists; nothing is
  downloaded automatically.
- **IPFS asset previews** — downloads a preview image from the IPFS gateway only when you open
  an asset. Choose **Ask first** (a consent sheet on the first preview), **Always on**, or
  **Off**.

From the command line, `rl-cli services set <name> on|off|ask` manages the same toggles — names
are `fiat-price`, `update-check`, `ipfs-previews` (`ask` only applies to `ipfs-previews`).

---

## Back up and restore

*The 24 words are the backup* — for the coins on addresses the words derive. There is no cloud
backup. Write the words down in a safe place; anyone who has the words (and, if you set one, the
passphrase) can restore your wallet. You can re-show the words at any time under
**Settings → Security** with your password.

### The encrypted backup file

**Tools → Back up the wallet file (encrypted)** saves a copy of the whole wallet file. The path
field suggests a file in your home folder named after the wallet and today's date
(`.rlbackup`); change it if you like. Enter the wallet password (and the code, if two-step unlock
is on) and press **Back up**. The password is asked every time, also while the wallet is unlocked.
The app never overwrites a file: if one with that name is already there, pick another name.

What the file holds: the wallet's vault, locked with your password — the keys from the words
*and* any keys you imported — plus, readable to anyone who has the file, your addresses, labels,
history and the account's public key (xpub). Keep it private, like the words. A watch-only wallet
backs up too; its file holds no keys. The app makes a backup only when you press **Back up**:
nothing is saved, sent or uploaded on its own.

To restore it, choose **Restore from a backup file** on the welcome screen, enter the **Backup
file** path, a **Wallet name** and the **Backup password**, then press **Restore**. The wallet opens
locked: unlock it with the backup's password (and code, if two-step unlock was on). It then
catches up from where the backup was made. A file that is not a Raptor Lite backup, a backup
from a newer version, or a wallet that is already on this computer is refused, and nothing is
created.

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

Raptor Lite locks itself after the idle minutes you set in **Settings → Security**. The open
padlock icon at the right of the top bar locks it at once.

![Lock](../reports/p5-shots/lock-light-1024x700.png)

While locked, the app shows only the **Wallet locked** screen; enter your password to **Unlock**.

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
- Behind a firewall? Set a **SOCKS5 proxy** (Tor works) — with a proxy set, no connection goes
  direct, which often resolves reachability problems.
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
- Restore in **Fast** mode, with **Enable Electrum** on in **Settings → Network**; the answers
  are still verified against your own headers.
- `rl-cli sync --follow` keeps following new tips after steady state (a steady-state pump every
  5 s) until Ctrl-C.

### Electrum off

If you disabled Electrum, the wallet falls back to P2P only: everything still works and is fully
self-verified, but restores and initial syncs are slower. Turn **Enable Electrum** back on
under **Settings → Network** when you want the speed. Note again the privacy trade-off: the Electrum
server learns your wallet's addresses.

### A future looks spendable but isn't (or vice versa)

If a coin was spent by an old future and you restored in **Private** mode, the wallet may still
show it as spendable (see the old-futures note under *Restore*). Re-restore in **Fast** mode to
pick up the hidden future and asset transactions.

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
| `--code <CODE>` | Two-step unlock (2FA) code from your authenticator app, for `send`, `sweep`, `consolidate`, `asset send`, `future send` and `receive --password-file` on a wallet with two-step unlock on; without it (and without `RL_2FA_CODE`) the CLI asks at a terminal and stops with an error otherwise. The CLI cannot turn two-step unlock on or off: use the app. |
| `RL_2FA_CODE` | Environment fallback for `--code` (the flag wins); never printed. |
| `-V, --version` / `-h, --help` | Version / help. |

Commands:

| Command | What it does |
|---|---|
| `create` | Create a new wallet; prints the mnemonic exactly once. `--name`, `--password-file` (or hidden `--password`), `--passphrase-file`. |
| `restore` | Restore from `--words-file` / `--file` (dumpwallet) / `--wif-file` / `--xpub` (watch-only), or the hidden inline `--words` / `--wif`. `--password-file`, `--passphrase-file`. |
| `import <WIF_FILE>` | Import a WIF key file into the wallet (`-` = stdin). `--password-file`. |
| `address` / `receive` | Print the next unused receive address (`receive` is the v1 name). `--label`, `--password-file`. |
| `xpub` | Print the wallet's account xpub. |
| `version` | Print the CLI version (no runtime). |
| `sync` | Run until the wallet is synced, printing progress. `--timeout`, `--follow`, `--follow-secs`, `--electrum`, `--electrum-server`. |
| `balance` | Print RTM balances (confirmed / unconfirmed / future-locked). |
| `assets` | List per-asset holdings (id, name, decimals, amount, unique ranges). |
| `asset send` | Draft and broadcast an asset transfer. `--asset`, `--to`, `--amount`, `--unique-id`, `--password-file`. |
| `asset resolve` | Resolve one asset's metadata now (turns Electrum on for its own run). `<ID>` positional. |
| `history` | Print transaction history. `--from`, `--to`, `--label`, `--asset`, `--limit`. |
| `send <TO> <AMOUNT_SATS>` | Draft a spend, show it, confirm and broadcast. `--fee-rate`, `--label`, `--password-file`, `--yes`, `--fee-included` (the typed amount is the TOTAL sent — payment plus miner fee; the recipient gets AMOUNT_SATS − fee). |
| `sweep` | Move every imported coin into a fresh address of the HD account. `--to-internal`, `--password-file`, `--yes`. Offered, never automatic. |
| `consolidate --below <SATS>` | Input consolidation: combine every confirmed coin worth less than SATS into a few large coins, paid to one of this wallet's own addresses (default: its first receive address; `--to <ADDR>` another of its own; `--unused` the address Receive shows). Prints the plan (rounds, transactions and inputs per round, fees, the destination) and sends nothing. With `--yes` it signs every round at once and sends them; each later round goes out after the round before it is in a block (usually about 2 minutes), so keep the command running. One line per change. Ctrl-C stops it: the transaction being sent finishes and nothing after it is sent. Exit `0` when every transaction was sent, else `3`. `--fee-rate`, `--allow-high-fee` (fees over 1 RTM, every round together), `--password-file`, `--code`, `--json` (one JSON object per line: the plan, each change, the end). Run `sync` first so the plan sees every coin. |
| `future send` | Draft and broadcast a future (type-7) lock. `--to`, `--amount`, `--after-blocks`, `--after-time`, `--password-file`, `--yes`. |
| `future list` | List the wallet's future locks with the unlock countdown. |
| `status` | Print tip, chainlock state, sync progress and live finality modes. |
| `peers` | Print connected peers, slot limit and /16-subnet diversity. |
| `price` | Print the RTM fiat price (CoinGecko; `—` when off or failed). |
| `update-check` | Print the latest release (GitHub; nothing is downloaded). |
| `services set` | Set a service toggle: `fiat-price`, `update-check`, `ipfs-previews` → `on`/`off` (`ask` only for `ipfs-previews`). |

Run `rl-cli <command> --help` for every flag on a command.

**Exit codes:** `0` ok · `1` usage error (bad arguments, missing input) · `2` vault / wrong
password or two-step unlock code · `3` store error (I/O, no wallet, wallet already exists, runtime) · `4` import parse
error (the restore/import source is malformed) · `5` sync timed out before reaching steady
state.
