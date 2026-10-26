<!-- 3.13 — verbatim from docs/PLAN.md §3.13 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

### 3.13 HD wallets and dumps

- BIP39 (English list) → seed (PBKDF2-HMAC-SHA512, 2048 rounds, salt `"mnemonic" + passphrase`) → BIP32
  master → **`m/44'/<coin>'/<account>'/<change>/<index>`** with coin 200 on mainnet (`hdchain.cpp`).
- `dumpwallet` file (`src/wallet/rpcdump.cpp`) contains: header with best block height/time,
  `# mnemonic: …`, `# mnemonic passphrase: …`, `# HD seed: <hex>`, `# extended private masterkey: …`,
  per-account `# external chain counter: N` / `# internal chain counter: N`, then lines
  `<WIF> <ISO8601 time> label=…|reserve=1|change=1 # addr=…` and `<script hex> <time> script=1 # addr=…`.
  Key timestamps give the restore birthday; chain counters give the exact scan range.
- Payment URI scheme: `raptoreum:` (`src/qt/guiutil.cpp`), BIP21-style query (`amount`, `label`, `message`).
