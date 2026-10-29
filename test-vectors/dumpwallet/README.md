# dumpwallet vectors (P2-B3)

Generated from a running Raptoreum Core fork node — **not hand-made**.
Oracle: cached `raptoreumd` built from source commit **458a069** (the binary
reports `v2.0.04.01-unk`; the build does not embed `git describe`, so the dump
header shows that string). All nodes ran in **mainnet mode with
`-connect=0`** (no peers, block height 0, last block
`b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0`), each in a
fresh datadir.

**NEVER FUND** any address in these files or in `generate.sh`. The keys
belong to throwaway test wallets (two are deterministic: private key =
ASCII `'B'×32` and ASCII `'C'×32`); funds sent to them would be unrecoverable
except by these dumps, and the dumps are part of a public test suite.

## Regeneration

`bash generate.sh` (this directory; `OUT` resolves to this directory). It
starts three isolated nodes — `hd-pass :18801`, `legacy :18802`,
`hd-count :18804`, datadirs under `~/.cache/raptor-lite/{hd-pass,legacy,hd-count}`
(wiped first) — runs the RPC sequence below against each, and writes the three
dumps here. Every RPC body is validated as JSON before sending; a `-32700`
parse error is a hard failure (the generator exits non-zero), only `-28`
("Loading wallet…") is retried, and large RPCs wait until the wallet load
completes (`getwalletinfo` stops returning `-28`).

## Wallets and exact RPC sequence

### hd_passphrase.txt (port 18801)

`-wallet=p2b3hd -usehd=1 -mnemonic=<mnemonic> -mnemonicpassphrase="p2b3 vector passphrase"`
where `<mnemonic>` is the canonical 24-word BIP39 test mnemonic
(`letter advice cage … bless`).

1. `getnewaddress` ×2, `getrawchangeaddress` ×2.
2. `importmulti` — `scriptPubKey.address = ADDR_A`, `keys = [WIF_A]`,
   `timestamp = 1700000000` (2023-11-14T22:13:20Z), `label = "old key 2020"`,
   `rescan = false`.
3. `importmulti` — `scriptPubKey.address = P2SH_ADDR`
   (`7VgLqjJkjeWxPMJ8orUj7ZG1ZrqpreLLDj`), `redeemscript =
   76a91414db4138d56a2ecfb10881a9be394d9f321985b288ac`, `keys = [WIF_K]`,
   `timestamp = 1700000000`, `label = "p2sh script"`, `rescan = false`.
4. `dumpwallet <out>/hd_passphrase.txt` → the node reports `keys: 2005`.

Why step 3 provides the redeem key: `DumpWallet` lists scripts from
`mapScripts` only (`CBasicKeyStore::GetCScripts()` never includes
`setWatchOnly`). A keyless P2SH+redeemscript import is non-solvable
("some required keys are missing"), so the redeem is dropped and the script
lands in `setWatchOnly` — invisible in the dump. With the redeem key the
import is **spendable**: `ImportScripts()` → `AddCScriptWithDB` →
`mapScripts`, so the single script line is the **redeem script** hex, with
`# addr=` the P2SH wrapper (`EncodeDestination(CScriptID(redeem))`). That
line's time token is the literal `0` (spendable imports skip watch
metadata), which the parser reads as `None`. Key K's own WIF line shows
`change=1` and **no label** — `importmulti` binds the label to the P2SH
destination, which the dump never prints.

### legacy_wif.txt (port 18802)

`-wallet=p2b3legacy -usehd=0 -keypool=0` → exactly one forced keypool key
(dumps as `reserve=1` with the creation-time timestamp). Sequence:

1. `importmulti` — `ADDR_B` / `WIF_B`, `timestamp = 1600000000`
   (2020-09-13T12:26:40Z), `label = "legacy import"`, `rescan = false`.
2. `importmulti` — `ADDR_C` / `WIF_C`, `timestamp = 1600086400`
   (2020-09-14T12:26:40Z), `label = "second legacy"`, `rescan = false`.
3. `dumpwallet <out>/legacy_wif.txt` → `keys: 3`.

### hd_counter.txt (port 18804)

`-wallet=p2b3hdc -usehd=1 -mnemonic="abandon … about"` (canonical 12-word
test mnemonic, **no** passphrase — the `# mnemonic passphrase:` line is still
emitted, with an empty value). Sequence:

1. `getnewaddress` ×3, `getrawchangeaddress` ×2.
2. `dumpwallet <out>/hd_counter.txt` → `keys: 2004`.

## Key constants and the fork's hash160

- **K** (deterministic): private key = ASCII `'B'×32`, compressed WIF
  (`0x80||priv||0x01`), `H160_K = 14db4138…85b2`, P2PKH
  `RBBUFSZ8ZL1n7RSQmgxsqUeSJJQbPAAGND`, P2SH `7VgLqjJkjeWxPMJ8orUj7ZG1ZrqpreLLDj`,
  redeem `76a91414db4138d56a2ecfb10881a9be394d9f321985b288ac`.
- **C** (deterministic): private key = ASCII `'C'×32`, compressed WIF,
  P2PKH `RDwVL9GMJBKofJM4sA7T8aMwRnd3seDzBC`.
- **A / B**: captured once (`getnewaddress` + `dumpprivkey`) on a throwaway
  mainnet-mode wallet and embedded in `generate.sh` as constants so
  regeneration stays byte-identical on the imported lines.

`importmulti` drops a private key that does not match its `scriptPubKey`
P2PKH ("Ignoring irrelevant private key" — while still answering
`success:true`), so every (address, WIF) pair must be a true pair; these are
by construction.

Note on address derivation: Raptoreum Core ships a **modified RIPEMD-160**
(`src/crypto/ripemd160.cpp`, altered round-2+ schedule vs the reference
specification), so `hash160` here is RIPEMD160∘SHA256 with the **fork's**
RIPEMD-160 — the offline constants in `generate.sh` and the test pins were
derived with a Python port verified byte-exact against a binary compiled from
the fork's own `ripemd160.cpp`. Base58Check itself is standard (double-SHA256
checksum). Mainnet base58 prefixes: P2PKH `0x3c`, P2SH `0x10`, WIF `0x80`.

## Files

| file              | lines | key lines | script lines | notes                                    |
| ----------------- | ----- | --------- | ------------ | ---------------------------------------- |
| `hd_passphrase.txt` | 2025 | 2005      | 1            | mnemonic + passphrase, counters 1002/1001 |
| `legacy_wif.txt`  | 11    | 3         | 0            | non-HD, two imports + 1 pool key        |
| `hd_counter.txt`  | 2023  | 2004      | 0            | 12-word mnemonic, counters 1003/1001     |

HD wallets top up 1000 external + 1000 internal keys on load; the consumed
keys above leave counters 1002/1001 (hd_passphrase) and 1003/1001
(hd_counter). Key lines = external + internal chain keys (+ the two imported
WIF lines for hd_passphrase, which carry no `hdkeypath`). Pool-key
timestamps are creation times and are not pinned by the tests.
