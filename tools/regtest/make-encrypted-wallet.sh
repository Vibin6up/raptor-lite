#!/usr/bin/env bash
# make-encrypted-wallet.sh — P7-W1c: produce crates/rl-wallet/tests/data/
# wallet-regtest-encrypted.dat, the importer's encrypted-wallet vector.
#
# Starts the pinned raptoreumd (the cached binary build-raptoreumd.sh
# resolves) in regtest mode with a fresh datadir under a temp folder,
# creates two addresses and one label, encrypts the wallet with a
# throwaway password (Core's `encryptwallet`), stops the node and copies
# its wallet.dat to the fixture path.
#
# Usage:   bash tools/regtest/make-encrypted-wallet.sh <throwaway password>
#
# The password itself lives in the fixture test
# (crates/rl-wallet/src/import/wallet_dat.rs,
# `fixture_encrypted_wallet_imports`) — pass that same password to
# reproduce the committed fixture. The password never touches this repo
# beyond the test.

set -euo pipefail
cd "$(dirname "$0")/../.."

PASS="${1:?usage: $0 <throwaway password>}"
RPCPORT="${RPCPORT:-19878}"

BIN="$(bash tools/regtest/build-raptoreumd.sh 2>/dev/null | tail -n1)"
if [[ ! -x "$BIN" ]]; then
    echo "make-encrypted-wallet: no raptoreumd binary (build-raptoreumd.sh failed)" >&2
    exit 1
fi
echo "node binary: $BIN"

TMP="$(mktemp -d)"
cleanup() {
    if [[ -n "${NODE_PID:-}" ]] && kill -0 "$NODE_PID" 2>/dev/null; then
        python3 - "$TMP" "$RPCPORT" <<'PYEOF' 2>/dev/null || true
import base64, http.client, json, os, sys
dd, port = sys.argv[1], int(sys.argv[2])
try:
    cookie = open(os.path.join(dd, "regtest", ".cookie")).read().strip()
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    c.request("POST", "/", json.dumps({"method": "stop", "params": []}),
              {"Content-Type": "application/json",
               "Authorization": "Basic " + base64.b64encode(cookie.encode()).decode()})
    c.getresponse().read()
except Exception:
    pass
PYEOF
        wait "$NODE_PID" 2>/dev/null || true
    fi
    rm -rf "$TMP"
}
trap cleanup EXIT

"$BIN" -regtest -datadir="$TMP" -keypool=5 -listen=0 -rpcport="$RPCPORT" \
    -server -printtoconsole=0 &
NODE_PID=$!

python3 - "$TMP" "$RPCPORT" "$PASS" <<'PYEOF'
import base64, http.client, json, os, sys, time

dd, port, password = sys.argv[1], int(sys.argv[2]), sys.argv[3]
cookie_path = os.path.join(dd, "regtest", ".cookie")

for _ in range(180):
    if os.path.isfile(cookie_path):
        break
    time.sleep(1)
else:
    sys.exit("node did not create its RPC cookie in 180 s")

cookie = open(cookie_path).read().strip()

def rpc(method, params=None):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
    c.request(
        "POST",
        "/",
        json.dumps({"method": method, "params": params or []}),
        {
            "Content-Type": "application/json",
            "Authorization": "Basic " + base64.b64encode(cookie.encode()).decode(),
        },
    )
    out = json.loads(c.getresponse().read().decode())
    if out.get("error"):
        sys.exit("rpc %s failed: %s" % (method, out["error"]))
    return out["result"]

addr1 = rpc("getnewaddress")
addr2 = rpc("getnewaddress")
rpc("setlabel", [addr1, "w1c"])
print("encrypting wallet …", flush=True)
rpc("encryptwallet", [password])

# encryptwallet reloads the wallet inside the daemon; poll until the
# wallet reports itself encrypted. This Core has no `iscrypted` field
# on getwalletinfo — it only emits `unlocked_until` when IsCrypted().
for _ in range(60):
    info = rpc("getwalletinfo")
    if "unlocked_until" in info:
        break
    time.sleep(1)
else:
    print("last getwalletinfo:", json.dumps(info), file=sys.stderr)
    sys.exit("wallet never reported unlocked_until")
print("wallet encrypted: keys=%s pool=%s" % (info.get("keypoolsize", "?"), info.get("walletversion")), flush=True)
PYEOF

python3 - "$TMP" "$RPCPORT" <<'PYEOF'
import base64, http.client, json, os, sys
dd, port = sys.argv[1], int(sys.argv[2])
cookie = open(os.path.join(dd, "regtest", ".cookie")).read().strip()
c = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
c.request(
    "POST",
    "/",
    json.dumps({"method": "stop", "params": []}),
    {"Content-Type": "application/json",
     "Authorization": "Basic " + base64.b64encode(cookie.encode()).decode()},
)
c.getresponse().read()
PYEOF
wait "$NODE_PID" 2>/dev/null || true
trap - EXIT

W=""
for cand in "$TMP/regtest/wallets/wallet.dat" "$TMP/regtest/wallet.dat" "$TMP/regtest/default"; do
    [[ -f "$cand" ]] && { W="$cand"; break; }
done
if [[ -z "$W" ]]; then
    echo "make-encrypted-wallet: no wallet file in $TMP/regtest" >&2
    exit 1
fi
cp "$W" crates/rl-wallet/tests/data/wallet-regtest-encrypted.dat
echo "fixture written: crates/rl-wallet/tests/data/wallet-regtest-encrypted.dat ($(stat -c%s crates/rl-wallet/tests/data/wallet-regtest-encrypted.dat) bytes)"
