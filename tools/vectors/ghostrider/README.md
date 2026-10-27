# tools/vectors/ghostrider/

GhostRider PoW vectors: real Raptoreum **mainnet** block headers with the
expected GhostRider PoW hash for each. Consumed by
`crates/rl-ghostrider/tests/gr_vectors.rs`, which requires **>= 2,000**
vectors and additionally asserts the consensus invariant
`GhostRider(header) <= target(nBits)` for every one of them (a byte-order
mistake in the FFI would fail).

## Files

| File | Purpose |
|---|---|
| `generate.py` | Regenerates `mainnet_gr.json` (resumable; cache in `mainnet_gr.jsonl`). |
| `mainnet_gr.json` | The locked vector set. Do not edit by hand; regenerate and re-commit. |
| `mainnet_gr.jsonl` | Per-block fetch cache used by the generator for resume. Not a deliverable. |

## Vectors

`mainnet_gr.json` holds 2,202 headers on a uniform grid across
heights 0..tip (generated at mainnet tip 1,458,989; includes genesis).

Entry fields:

| Field | Meaning |
|---|---|
| `height` | Mainnet block height. |
| `header` | Serialised 80-byte header exactly as mined (160 hex chars). |
| `block_hash` | The RPC-reported block id (sha256d of `header`, display order) — cross-reference only; the generator asserts equality at fetch time. |
| `bits` | `nBits` (8 hex chars), so consumers can check difficulty. |
| `gr_hash` | Expected GhostRider hash in **internal little-endian (stored) order**; display/RPC order is the reversal. |

## Provenance (exact)

- **Headers.** Official Raptoreum explorer, `https://explorer.raptoreum.com/api`
  (proxies Core RPC `getblock`), fetched 2026-10-26 while the mainnet tip was
  height **1,458,989**. No ElectrumX server exists for Raptoreum (Core's
  `chainparams.cpp` lists none; no public instance found 2026-10-26), so the
  official explorer API is the header source. Each fetched header was
  verified by the generator: `sha256d(reconstructed 80-byte header)` must equal
  the RPC-reported block hash before any vector is written.
- **Expected hashes.** Raptoreum Core's own Python binding —
  `contrib/ghostrider-py` (module `raptoreum_hash`, `getPoWHash`) built from
  Core **develop @ 458a069327298fa10e4d5058369f935624e9ff6f** (`/home/superinodez/raptoreum-scan`).
  The docstring of that binding states the result is "in internal
  (little-endian) byte order, matching the node", i.e. the same stored order
  our `pow_hash().inner()` returns.
- **Generator.** Python 3.14.9, `tools/vectors/ghostrider/generate.py`, stdlib
  only plus the `raptoreum_hash` extension.

## Regenerating

```sh
# 1. Build the reference binding from the Core tree (needs Boost headers):
uv venv /tmp/grref && uv pip install -p /tmp/grref/bin/python --python 3.14 \
    --extra-index-url https://pypi.org/simple \
    <core-tree>/contrib/ghostrider-py
#   e.g. BOOST_INCLUDEDIR=<boost root> uv pip install -p /tmp/grref/bin/python <core-tree>/contrib/ghostrider-py

# 2. Generate (resumable; safe to interrupt and re-run):
/tmp/grref/bin/python tools/vectors/ghostrider/generate.py
```

Then re-run `cargo test -p rl-ghostrider --test gr_vectors` and re-commit the
JSON with its new provenance (tip height + date) in this README.
