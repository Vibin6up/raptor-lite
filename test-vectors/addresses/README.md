# addresses/

Mainnet + regtest address/WIF vectors captured from a live `raptoreumd` pinned
to Core `develop@458a069` (cached binary
`~/.cache/raptor-lite/raptoreumd/458a069/raptoreumd`, `--version` →
`v2.0.04.01-unk`). Two isolated local nodes were run — no peers, no shared
datadir:

- mainnet node: `-datadir=~/.cache/raptor-lite/p1-b2-main -connect=0
  -rpcport=18781 -rpcallowip=127.0.0.1 -rpcbind=127.0.0.1 -wallet=p1b2`
  (`-connect=0`: key derivation only, no sync needed).
- regtest node: `-regtest -datadir=~/.cache/raptor-lite/p1-b2-regtest
  -connect=0 -rpcport=18782 …`. In regtest mode the node keeps its runtime
  files (`.cookie`, `debug.log`, chain data) under the `<datadir>/regtest/`
  subdirectory.

RPC is POST-only with cookie auth (`<datadir>/.cookie`, regtest under
`<datadir>/regtest/.cookie`). The exact capture calls, per file:

- `mainnet.json` / `regtest.json` — one `p2pkh` entry: `getnewaddress [""]`,
  `dumpprivkey <addr>`, `getaddressinfo <addr>`, `validateaddress <addr>` (the
  full `getaddressinfo`/`validateaddress` payloads are the node's ground truth
  — `scriptPubKey`, `pubkey`, `iscompressed`); one `p2sh` entry: this fork's
  wallet RPC predates `address_type` (no P2SH generation), so the P2SH string
  is `base58Check(<chain P2SH prefix> || 20-byte hash taken from the freshly
  generated P2PKH scriptPubKey)` and its validity is recorded via the node's
  own `validateaddress` output; one `bech32_attempt` entry: the type-argument
  `getnewaddress` call and its usage error, recorded as ADR-0004 evidence.
- `uri.json` — `raptoreum:` payment URIs constructed per spec 13
  (`raptoreum:` scheme, BIP-21-style query `amount`/`label`/`message`) using
  the node-recorded addresses above; rendering = fixed key order
  `amount,label,message`, RFC3986 percent-encoding of values. The
  parse↔render byte-identical round-trip is what the Rust tests assert.

Provenance (`captured_at`, exact commands, node binary/commit) is embedded in
each JSON.

## No bech32 vectors

Core `develop@458a069` defines no bech32 HRP in any chain parameters (RTM is
No-SegWit; the wallet RPC cannot generate bech32) — see
`docs/adr/ADR-0004.md`. Per the card rule ("bech32 only if Core's HRP is
non-empty"), no bech32 vectors are recorded here; bech32 coverage lives in
`crates/rl-primitives/src/address.rs` tests via BIP-173 spec examples.
