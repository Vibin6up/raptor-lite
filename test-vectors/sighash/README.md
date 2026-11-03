# test-vectors/sighash/

Sighash + ECDSA vectors for **P1-B3** (legacy Bitcoin sighash with the RTM
fork's `vExtraPayload` extension, and RFC 6979 ECDSA sign/verify). Each file
is one signed regtest transaction, recorded together with the private key,
the expected sighash, and the produced signature.

## Files

| vector | tx shape | notes |
|---|---|---|
| `type0_normal.json` | type 0, 1 input → 1 output | plain P2PKH payment, SIGHASH_ALL |
| `type0_multi_input.json` | type 0, 2 inputs → 1 output | exercises the non-signed-input branch (empty scriptSig, real sequence) of the preimage loop |
| `type7_future.json` | v3 special, type 7 (CFutureTx), 1 input | `future_maturity=10, future_locktime=-1, future_amount=1.0`; `vExtraPayload` participates in the digest |
| `type7_future2.json` | v3 special, type 7 (CFutureTx), 1 input | `future_maturity=5, future_amount=2.0`; second point on the special-tx path |
| `single_2in_2out.json` | type 0, 2 inputs → 2 outputs | signed with `SINGLE`; records **input 1**'s sighash + signature — the blanked output at index 0 serializes as a `CTxOut()` with `nValue = -1` (ff×8) |
| `none_2in_2out.json` | type 0, 2 inputs → 2 outputs | signed with `NONE` (zero outputs in the preimage); records input 1's sighash + signature |
| `all_acp_2in_2out.json` | type 0, 2 inputs → 2 outputs | signed with `ALL\|ANYONECANPAY` (preimage carries only the signed input); records input 0's sighash + signature |

The first four are signed by regtest wallet keys, broadcast to regtest
node0, IS-locked, and mined — so Raptoreum Core itself validated those
signatures end-to-end (`confirmed_in_block` is recorded per vector). The
special-hashtype three are **not** broadcast: `SIGHASH_SINGLE` and
`SIGHASH_NONE` transactions are non-standard (Core refuses to relay them),
so they are offline captures — signed by node RPC and verified only by the
Rust vector test (recompute + RFC 6979 re-sign + `ecdsa::verify`). Their
`txid` / `confirmed_in_block` are `null`.

## Schema

```jsonc
{
  "source": "… provenance: exact RPC recipe + node commit",
  "captured_at": "UTC timestamp",
  "txid": "display-reversed sha256d(signed_raw_hex) — raptoreumd's own string",
  "confirmed_in_block": "blockhash containing the tx",
  "network": "regtest",
  "node_commit": "raptoreumd develop commit the capture ran against",
  "private_key_wif": "WIF of the key that signed (regtest prefix)",
  "public_key_hex": "33-byte compressed pubkey",
  "unsigned_raw_hex": "shell tx (scriptSig empty)",
  "signed_raw_hex": "tx as broadcast",
  "version": "nVersion (2 for type 0 here; 3 for the special type-7 txs)",
  "tx_type": "upper-16 nType bits (0 or 7)",
  "nlocktime": "nLockTime exactly as serialized (the fork never zeroes it)",
  "extra_payload_hex": "vExtraPayload bytes (empty for type 0)",
  "num_inputs": "input count",
  "signing_input_index": "which input the signature covers (0 for most; 1 for the SINGLE/NONE 2-in/2-out vectors)",
  "prev_script_0": "scriptPubKey of the UTXO spent by input 0 (scriptCode source)",
  "inputs": "[{txid, vout, prev_script_hex}] provenance list",
  "outputs": "[{value (int64 base units), script}] as serialized",
  "flags": "sighash flags (1 = SIGHASH_ALL)",
  "hashtype": "same value, recorded where the scriptSig carries it",
  "expected_sighash": "32 bytes fed to ECDSA, in stored/wire order (as_bytes() of Hash256::of(preimage ‖ flags LE) — i.e. the natural SHA256d digest reversed)",
  "signature_hashtype_byte": "trailing byte of the sig push (0x01)",
  "produced_signature_der_hex": "DER signature exactly as the node produced it (low-S, strict DER)",
  "script_sig_hex": "full scriptSig: <varint L><DER||hashtype><0x21><pubkey>"
}
```

Byte-order note: `expected_sighash` matches `Hash256::of(…).as_bytes()`
(storage = wire order = the digest reversed, the same convention as the
corpus `txid` fields). The *natural-order* digest (what the secp256k1 C API
hashes) is its reversal.

## Oracle (what the expected sighash is)

Computed per Core `src/script/interpreter.cpp` `SignatureHash` /
`CTransactionSignatureSerializer` at `develop@458a069` (verified identical in
the local checkout):

1. `n32bit_version` (LE: version | type<<16), then inputs — exactly one
   input for SIGHASH_ANYONECANPAY, else all. For each input: prevout
   (txid wire-order, vout LE), scriptCode (`SerializeScriptCode(prev_script)`
   = length minus separators, separators stripped — a 0x61 inside push data
   is data), sequence (real) — but the *unsigned* input gets an empty
   script, and under SIGHASH_NONE/SINGLE the *other* inputs also get
   zeroed sequences.
2. Outputs — zero under NONE, `input_index+1` under SINGLE (every index
   OTHER than `input_index` serialized as a default `CTxOut()`: `nValue =
   -1`, i.e. ff×8, plus an empty script — 9 bytes each, per Core
   `transaction.h:150` `SetNull`), all under ALL.
3. The REAL `nLockTime` LE — the RTM fork deliberately does not zero it the
   way upstream Bitcoin does.
4. v3 special txs (`version == 3 && nType != 0`) append `vExtraPayload`
   (compact-len + bytes) — this is the RTM extension cited in spec 04
   (interpreter.cpp:1371–1386).
5. 4-byte LE sighash flags appended; digest = `SHA256d(preimage ‖ flags)`.
6. Degenerate SIGHASH_SINGLE (`input_index >= outputs.len()`) returns the
   constant `one` without serializing (checked first).

Sign/verify policy (enforced in `rl_primitives::ecdsa`): RFC 6979
deterministic (SHA-256), low-S (S ≤ order/2), strict DER — matching Core's
`AcceptSignature` for `ScriptError` purposes. Minimal-data-push / CLEANSTACK
/ NULLFAIL / DIP0020 opcodes are interpreter-level policy (P2).

## Vector test oracle (must pass)

`cargo test -p rl-primitives` runs, for **every** vector in this directory:

1. recomputed `legacy_sighash` == `expected_sighash`;
2. RFC 6979 re-sign with `private_key_wif` produces a **byte-identical**
   signature to `produced_signature_der_hex`;
3. `ecdsa::verify` passes on (digest, recorded DER, pubkey);
4. tamper suite: flipped digest bit → rejected; wrong key → rejected;
   high-S (s → n−s) → rejected by low-S policy;
5. the *signed* tx (scriptSig filled) hashes to the same digest — the
   preimage uses scriptCode, not the scriptSig — and the scriptSig splits
   into DER + hashtype byte as recorded.

Plus the structural guard that a type-7 vector exists and its
`vExtraPayload` round-trips through B1's encode/decode byte-identically.

## Regeneration

The generator is `generate.py` (this directory — the card's Owns globs do
not cover `tools/vectors/`, so the driver lives with the corpus). It needs
the shared regtest cluster up (G1 gate leaves it running):

```sh
cargo xtask regtest status                       # cluster up?
RAPTOR_LITE_ENV_JSON=<repo-root>/tools/regtest/regtest-env.json \
  python3 test-vectors/sighash/generate.py
```

What it does, per vector: picks UTXOs from the faucet wallet (the main
faucet is the address holding the largest UTXO balance; type-7 spends a
dedicated freshly-funded UTXO of exactly `future_amount + spork-22 fee`),
builds the shell via `createrawtransaction`, signs
(`signrawtransactionwithkey` for main-faucet-owned inputs,
`signrawtransactionwithwallet` for the type-7 dedicated inputs), computes
the expected sighash with an independent Python implementation of the same
serializer, broadcasts, waits for the InstantSend lock (the quorum signs on
the mocked clock — the script bumps it monotonically, 3 s per 0.5 s poll;
the `mocktime` CLI verb must NOT be used, it re-anchors to tip time and can
jump backwards, stranding the quorum session), mines one block
(`rl_env.py mine 1`) so `ConnectBlock` fully validates the signature, and
records everything above. Checkpoints (`.ckpt_*.json`) make an interrupted
run resumable; they are deleted on success.

Note: this fork's `signrawtransactionwithkey` 4-arg form accepts only the
SHORT sighash names — `ALL`, `NONE`, `SINGLE` and the `|ANYONECANPAY`
combinations (`ParseSighashString`, `src/core_read.cpp:141`); the legacy
`SIGHASH_ALL` spelling is rejected ("…is not a valid sighash parameter"),
so the generator passes the short names. This fork's `getaddressinfo`
returns `scriptPubKey` as a plain hex string (not the dict upstream
returns).

The special-hashtype vectors are captured OFFLINE: they are signed via
`signrawtransactionwithkey` but never broadcast (SIGHASH_SINGLE/NONE are
non-standard), so a run does not extend the chain for them. The generator
re-lists the faucet's UTXOs before every multi-input section
(`refresh_utxos`) because the start-of-run snapshot goes stale once earlier
vectors are mined.

After regenerating: `cargo xtask vectors lock` (re-hashes the corpus incl.
the new files) and the P1-B3 gate.

## Provenance

Captured 2026-10-27 against raptoreumd `develop@458a069327298fa10e4d5058369f935624e9ff6f`
on the shared regtest cluster (node0 faucet RPC, ports per
`tools/regtest/regtest-env.json`). The private keys are REGTEST wallet keys
of the throwaway faucet; recording them is required by the card ("each
recording: private key, expected sighash, produced signature, scriptSig")
so the RFC 6979 re-sign oracle can run without node access. Never treat
them as mainnet material.

P3-H8 (2026-11-02) re-captured the corpus on the same pinned commit and
added the three special-hashtype vectors (`single_2in_2out`,
`none_2in_2out`, `all_acp_2in_2out`) after fixing the SINGLE blanked-output
value (Core writes `nValue = -1`, not 0) and correcting the secp256k1
order constants in `ecdsa.rs`.
