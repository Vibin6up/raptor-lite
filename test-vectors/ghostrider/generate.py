#!/usr/bin/env python3
"""Generate GhostRider vector set from Raptoreum mainnet block headers.

Fetches ``N_HEADERS`` blocks uniformly sampled across mainnet history from the
official Raptoreum explorer (which proxies Core RPC ``getblock``), reconstructs
each 80-byte serialised header from the RPC fields, cross-checks it against the
returned block hash (sha256d), and records the expected GhostRider PoW hash
computed by Raptoreum Core's own Python binding (``contrib/ghostrider-py``,
built from Core develop @ 458a069 — see README in this directory).

Output: ``mainnet_gr.json`` next to this script.

Usage:
    <python-with-raptoreum-hash> generate.py
"""

import hashlib
import json
import random
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

BASE_URL = "https://explorer.raptoreum.com/api"
N_HEADERS = 2200  # card requires >= 2000; headroom for fetch failures
OUT = Path(__file__).parent / "mainnet_gr.json"
CACHE = Path(__file__).parent / "mainnet_gr.jsonl"
UA = {"User-Agent": "Mozilla/5.0 (X11; Linux x86_64) raptor-lite-vector-gen/0.1",
      "Accept": "application/json"}
RETRIES = 8          # generous: 429 backoffs can be long
MIN_GAP = 1.2        # seconds between request starts (serial; WAF-limited host)
RATE_SLEEP = (60, 120, 180)  # 429 backoff schedule (repeat last)


class _Pacer:
    """Adaptive inter-request spacing.

    The explorer's WAF 429s bursts; a fixed delay either wastes time (too
    slow) or triggers a 429 cascade (too fast — and after a 429 cooldown the
    old "min gap since last start" logic emitted zero-gap bursts). Instead:
    base delay + jitter, multiplied by a penalty that doubles on every 429
    and decays slowly while requests keep succeeding.
    """

    def __init__(self, base: float, jitter: float, max_penalty: float = 64.0):
        self.base = base
        self.jitter = jitter
        self.max_penalty = max_penalty
        self.penalty = 1.0

    def wait(self):
        time.sleep(random.uniform(self.base, self.base + self.jitter) * self.penalty)

    def slow(self):
        self.penalty = min(self.max_penalty, self.penalty * 2.0)
        print(f"  pacer: 429 -> penalty x{self.penalty:.0f}", flush=True)

    def relax(self):
        if self.penalty > 1.0:
            self.penalty = max(1.0, self.penalty * 0.8)


PACER = _Pacer(MIN_GAP, 0.8)


def fetch_json(url: str):
    last = None
    for attempt in range(RETRIES):
        try:
            req = urllib.request.Request(url, headers=UA)
            with urllib.request.urlopen(req, timeout=60) as r:
                return json.loads(r.read())
        except urllib.error.HTTPError as e:
            last = e
            if e.code == 429:
                PACER.slow()
                sleep_s = RATE_SLEEP[min(attempt, len(RATE_SLEEP) - 1)]
                print(f"  429 on {url}; cooling {sleep_s}s", flush=True)
                time.sleep(sleep_s)
                continue
            time.sleep(2 * (attempt + 1))
        except (urllib.error.URLError, TimeoutError, json.JSONDecodeError) as e:
            last = e
            time.sleep(2 * (attempt + 1))
    raise RuntimeError(f"GET {url} failed after {RETRIES} tries: {last}")


def i(v):
    """RPC fields may come back as int or decimal/hex string."""
    if isinstance(v, (int, float)):
        return int(v)
    s = str(v)
    return int(s, 16) if s.lower().startswith("0x") or (s[:1].isdigit() is False) \
        else (int(s, 16) if all(c in "0123456789abcdefABCDEF" for c in s) and len(s) % 2 == 0 else int(s))


def header80(b: dict) -> bytes:
    """Reconstruct the serialised 80-byte header from getblock fields."""
    # The explorer omits `previousblockhash` on the genesis block; genesis'
    # prev is 64 zeros by definition.
    prev = b.get("previousblockhash") or "0" * 64
    return (i(b["version"]).to_bytes(4, "little")
            + bytes.fromhex(prev)[::-1]
            + bytes.fromhex(b["merkleroot"])[::-1]
            + i(b["time"]).to_bytes(4, "little")
            + i(b["bits"]).to_bytes(4, "little")
            + i(b["nonce"]).to_bytes(4, "little"))


def block_id(h: bytes) -> bytes:
    return hashlib.sha256(hashlib.sha256(h).digest()).digest()[::-1]


def one(height: int, mod) -> dict:
    j = fetch_json(f"{BASE_URL}/getblock?height={height}&json=true")
    b = j["getblock"]
    hdr = header80(b)
    if block_id(hdr) != bytes.fromhex(b["hash"]):
        raise RuntimeError(f"height {height}: sha256d(reconstructed header) != "
                           f"reported block hash — reconstruction bug?")
    gr = mod.getPoWHash(hdr)
    if len(gr) != 32:
        raise RuntimeError(f"height {height}: reference returned {len(gr)} bytes")
    bits = i(b["bits"])
    return {"height": height,
            "header": hdr.hex(),
            "block_hash": b["hash"],
            "bits": f"{bits:08x}",
            "gr_hash": gr.hex()}


def main() -> None:
    try:
        import raptoreum_hash as ref  # built from Core contrib/ghostrider-py
    except ImportError as e:
        sys.exit(f"raptoreum_hash not importable ({e}); install per README first")

    tip = i(fetch_json(f"{BASE_URL}/getblockcount?json=true").get(
        "blockcount", fetch_json(f"{BASE_URL}/getblockcount?json=true")))

    # Uniform grid over [0, tip] inclusive, N_HEADERS points, deduped.
    step = max(1, tip // (N_HEADERS - 1))
    heights = sorted({min(h, tip) for h in range(0, tip + 1, step)} | {tip})

    done = {}
    if CACHE.exists():
        for line in CACHE.read_text().splitlines():
            if line.strip():
                row = json.loads(line)
                done[row["height"]] = row

    todo = [h for h in heights if h not in done]
    print(f"tip={tip} target={len(heights)} heights, {len(todo)} to fetch, "
          f"{len(done)} cached", flush=True)

    results = dict(done)
    t0 = time.time()
    with open(CACHE, "a") as cache_f:
        for n, h in enumerate(todo, 1):
            PACER.wait()  # adaptive spacing (penalty decays on success)
            row = one(h, ref)
            PACER.relax()
            results[row["height"]] = row
            cache_f.write(json.dumps(row) + "\n")
            cache_f.flush()
            if n % 50 == 0 or n == len(todo):
                eta = (time.time() - t0) / n * (len(todo) - n)
                print(f"  {n}/{len(todo)} fetched ({eta:.0f}s left)", flush=True)

    vectors = [results[h] for h in sorted(results)]
    out = {
        "meta": {
            "description": "GhostRider PoW vectors: mainnet headers, uniform sample across history",
            "source": BASE_URL + " (official Raptoreum explorer; proxies Core RPC getblock)",
            "tip_at_generation": tip,
            "generated_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "generator": f"{sys.argv[0]} ({sys.version.split()[0]}) + raptoreum_hash built from "
                         "Raptoreum Core develop @ 458a069 contrib/ghostrider-py",
            "byte_order": {"header": "serialised (as mined)",
                           "gr_hash": "internal little-endian (stored order); display = reversed"},
            "count": len(vectors),
        },
        "vectors": vectors,
    }
    OUT.write_text(json.dumps(out, indent=1) + "\n")
    print(f"wrote {OUT} ({len(vectors)} vectors)")


if __name__ == "__main__":
    main()
