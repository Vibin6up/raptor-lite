#!/bin/bash
# P2-B3 vector generation: isolated raptoreumd nodes (-connect=0, mainnet
# mode), 3 dumpwallet captures into test-vectors/dumpwallet/.
#
# Oracle: raptoreumd commit 458a069 (the cached binary reports
# v2.0.04.01-unk — the build does not embed the git describe). Format
# reference: src/wallet/rpcdump.cpp DumpWallet @ 458a069 (header, HD block,
# key lines, script lines).
#
# Fork specifics the vector design relies on (verified against source @ 458a069):
#  * DEFAULT_USE_HD_WALLET = false → -usehd=1 is required for an HD wallet;
#    -mnemonic/-mnemonicpassphrase are consumed on first run (wallet.cpp:5902).
#  * HD keypool: -keypool (default 1000) is doubled for HD → 1000+1000 pool keys.
#  * Non-HD + -keypool=0: TopUpKeyPool's forced minimum still yields exactly
#    1 external pool key.
#  * DumpWallet emits a script line only for scripts in mapScripts
#    (GetCScripts reads mapScripts; CBasicKeyStore::AddWatchOnly puts watch-only
#    scripts in setWatchOnly only). mapScripts is filled by AddCScript via
#    importmulti's redeemscript ONLY when the import is spendable (all redeem
#    keys provided): then ImportScripts() -> AddCScript() fills mapScripts and
#    the dumped line is the REDEEM script hex. `# addr=` is
#    EncodeDestination(CScriptID(redeem)) = the P2SH wrapper address, NOT the
#    redeem key's P2PKH. A no-key import is non-solvable here ("some required
#    keys are missing"): the redeem is dropped, the script lands in setWatchOnly
#    only, and never appears in the dump. AddCScriptWithDB (the ImportScripts
#    path) never writes m_script_metadata, so the script line's time token is
#    the literal string "0" (create_time stays unset). The imported redeem KEY
#    line shows no label (importmulti binds the label to the P2SH destination,
#    which the dump never prints) and the `change=1` marker (not in keypool).
#  * importmulti stamps the given timestamp as key creation time (deterministic
#    dump ordering and birthdays); importprivkey would stamp nTime=1 (1970).
#  * Consumed HD keys (getnewaddress/getrawchangeaddress) land in mapAddressBook
#    with an empty label → the dump writes `label=` (empty value).
#
# rpc() validates every request body with json.loads before sending; a
# -32700 Parse error is a hard failure (it means OUR body is malformed).
# Only -28 ("Loading wallet…") is retried.
set -euo pipefail
trap 'echo "DIED at line $LINENO (cmd: $BASH_COMMAND)" >&2' ERR

BIN="$HOME/.cache/raptor-lite/raptoreumd/458a069/raptoreumd"
BASE="$HOME/.cache/raptor-lite"
OUT="$(cd "$(dirname "$0")" && pwd)"
# Stable tmp dir (across runs) so safe_cleanup() can find stale pid files
# left by a crashed run. Override with P2B3_TMP if needed.
TMP="${P2B3_TMP:-$BASE/p2b3-gen}"
mkdir -p "$OUT" "$TMP"

# Stop only this script's own nodes from previous runs: kill the pid in each
# pid file, and only when that pid's command line carries -datadir=$BASE/<dir>.
# Never pkill by pattern — other raptoreumd instances (e.g. the p0-04 node)
# must stay untouched.
safe_cleanup() {
  local d pid
  for d in aux hd-pass legacy hd-count; do
    [ -f "$TMP/$d.pid" ] || continue
    pid=$(cat "$TMP/$d.pid" 2>/dev/null) || continue
    [ -n "$pid" ] || continue
    if tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null | grep -q -- "-datadir=$BASE/$d"; then
      echo "stale node for $d (pid $pid) — stopping"
      kill "$pid" 2>/dev/null || true
    fi
  done
  sleep 1
}
safe_cleanup
# previous run's dump files make dumpwallet refuse ("already exists") — clear
# them now that the stale nodes are down (pid files are kept; they're in
# *.pid, not *.txt)
rm -f "$TMP"/*.txt
rm -rf "$BASE"/aux "$BASE"/hd-pass "$BASE"/legacy "$BASE"/hd-count

MN24="letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic bless"
MN12="abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"

CUR="" # current datadir (for cookie selection)

resp_ok() { case "$1" in *'"error":null'*|*'"error": null'*) return 0 ;; *) return 1 ;; esac; }

rpc() { # $1=port $2=json — the body must already be valid JSON (validated here);
  # asserts the call authenticated (error:null); retries -28 (wallet still
  # loading). A -32700 means our body is malformed → hard error, never retried.
  python3 -I -c 'import json,sys; json.loads(sys.argv[1])' "$2" \
    || { echo "BAD JSON body for port $1: $2" >&2; exit 1; }
  local resp i
  for i in $(seq 1 30); do
    resp=$(curl -s --max-time 120 --user "$(cat "$BASE/$CUR/.cookie")" \
      -H 'Content-Type: application/json' -H 'Connection: close' --no-keepalive \
      --data-binary "$2" \
      "http://127.0.0.1:$1/") || { echo "CURL FAIL $1: $resp" >&2; exit 1; }
    resp_ok "$resp" && { echo "$resp"; return 0; }
    case "$resp" in
      *'-28'*) echo "wallet still loading, retry $i: $resp" >&2; sleep 3 ;;
      *) echo "RPC ERROR $1: $resp" >&2; exit 1 ;;
    esac
  done
  echo "RPC ERROR $1 after retries: $resp" >&2
  exit 1
}

imok() { # $1=tag $2=importmulti response — must report per-item success and
  # must not carry a silent-drop/reject warning. Every response is echoed so
  # "success:true + warning" cannot hide a discarded import again.
  local tag="$1" resp="$2"
  echo "  $tag resp: $resp"
  case "$resp" in
    *'"success":false'*)
      echo "IMPORTMULTI FAILED ($tag, success:false): $resp" >&2; return 1 ;;
  esac
  case "$resp" in
    *"Ignoring irrelevant"*|*"non-solvable"*|*"wallet already contains"*)
      echo "IMPORTMULTI DROPPED/REJECTED ($tag) — warning present: $resp" >&2; return 1 ;;
  esac
  case "$resp" in *'"success":true'*) return 0 ;; *) echo "IMPORTMULTI NOT SUCCESS ($tag): $resp" >&2; return 1 ;; esac
}

wait_rpc() { # $1=port — wait for authenticated RPC
  local i resp
  for i in $(seq 1 90); do
    resp=$(curl -s --max-time 5 --user "$(cat "$BASE/$CUR/.cookie" 2>/dev/null)" \
      -H 'Content-Type: application/json' -H 'Connection: close' --no-keepalive \
      -d '{"id":1,"method":"getblockcount","params":[]}' \
      "http://127.0.0.1:$1/" 2>/dev/null) || true
    resp_ok "$resp" && return 0
    sleep 1
  done
  echo "RPC $1 never came up (last: ${resp:-none})" >&2
  return 1
}

wait_wallet_ready() { # $1=port $2=label — wait until the wallet is fully
  # loaded: getwalletinfo only answers once the load finishes, so it is the
  # gate before any importmulti.
  local i resp
  for i in $(seq 1 120); do
    resp=$(curl -s --max-time 30 --user "$(cat "$BASE/$CUR/.cookie")" \
      -H 'Content-Type: application/json' -H 'Connection: close' --no-keepalive \
      --data-binary '{"id":1,"method":"getwalletinfo","params":[]}' \
      "http://127.0.0.1:$1/" 2>/dev/null) || true
    case "$resp" in
      *'-28'*) echo "  $2: wallet loading (try $i)"; sleep 5 ;;
      *'"error":null'*) echo "  $2: wallet ready"; return 0 ;;
      *) echo "  $2: odd response, retrying: ${resp:0:80}" >&2; sleep 5 ;;
    esac
  done
  echo "WARN: $2 wallet not ready after 10 min; proceeding anyway" >&2
}

start() { # $1=datadir $2=port  $3...=extra args
  local dir="$1" port="$2"; shift 2
  CUR="$dir"
  rm -rf "$BASE/$dir"
  mkdir -p "$BASE/$dir"
  wait_port_free "$port"
  "$BIN" -datadir="$BASE/$dir" -connect=0 -rpcport="$port" \
    -rpcbind=127.0.0.1 -rpcallowip=127.0.0.1 "$@" \
    > "$TMP/$dir.log" 2>&1 &
  echo $! > "$TMP/$dir.pid"
  wait_rpc "$port"
  echo "started $dir :$port (pid $(cat "$TMP/$dir.pid"))"
}

wait_port_free() { # $1=port — don't bind while a dying node still holds it
  local i
  for i in $(seq 1 90); do
    curl -s --max-time 1 -o /dev/null "http://127.0.0.1:$1/" || return 0
    sleep 1
  done
  echo "WARN: port $1 still busy after 90s" >&2
}

stop() {
  local dir="$1" port="$2"
  CUR="$dir"
  rpc "$port" '{"id":1,"method":"stop","params":[]}' >/dev/null || true
  kill "$(cat "$TMP/$dir.pid")" 2>/dev/null || true
  wait "$(cat "$TMP/$dir.pid")" 2>/dev/null || true
  echo "stopped $dir"
}

res() { python3 -c 'import json,sys; print(json.load(sys.stdin)["result"])'; }

# ------------------------------------------------------- fixed WIF pairs
# Deterministic (address, WIF) pairs — all foreign to the vector wallets, so
# importmulti's "irrelevant private key" drop path never triggers:
#   A/B: captured once via getnewaddress+dumpprivkey on a throwaway
#        mainnet-mode wallet (the original aux design; kept as constants so
#        regenerated vectors stay byte-identical on the imported lines)
#   C:   derived offline like K — k = b"C"*32, COMPRESSED WIF (0x01 suffix),
#        ADDR_C = P2PKH(prefix 0x3c || h160_fork(compressed pubkey)),
#        h160_fork = 331eb609… (see the fork-hash note below)
# importmulti drops keys that don't match the scriptPubKey's P2PKH
# (ProcessImportLegacy: "Ignoring irrelevant private key", yet success:true),
# so each (address, WIF) pair must be a true pair — these are, by construction.
ADDR_A="RDkgZRTecnsefMmLgxu3ZZhEUmDRfGmyGb"; WIF_A="KxPgPRgLXi5Sn7StfGqAVH6ET2CyoSjBmV9EVeYTYSE5LrfRLonj"
ADDR_B="RQLMm7WvXw6Cx7FogCP5D8ydNtfiGiDu9s"; WIF_B="L5JX8TMbaEnxUKXVphcdLv9jWCZZxegbg31tri2HPXqMR3rTGod4"
ADDR_C="RDwVL9GMJBKofJM4sA7T8aMwRnd3seDzBC"; WIF_C="KyUTgcaZad9s1uWqTqGrUnq3VAMgFXDRqJKHbD5vnMrHCmPD3pkW"
echo "fixed pairs A/B/C ready (deterministic)"

# ------------------------------------------------- vector A: hd_passphrase
# HD wallet (usehd=1): published 24-word mnemonic + passphrase, counters 2/2,
# one imported WIF (importmulti @ 1700000000, label "old key 2020"), one
# SPENDABLE P2SH import (importmulti @ 1700000000, label "p2sh script"):
#   scriptPubKey = P2SH(base58check(0x10 || H160_K)), redeemscript =
#   76a914<H160_K>88ac, keys = [WIF_K]. K is a deterministic test key
#   (private key = b"B"*32), so every regeneration is byte-identical.
# WHY the key must be provided: this fork's DumpWallet only lists scripts from
# mapScripts (GetCScripts() never includes setWatchOnly). importmulti with no
# keys hits "some required keys are missing" -> the redeem is dropped and the
# script lands in setWatchOnly -> invisible in the dump. With all redeem keys
# present the import is spendable: ImportScripts() -> AddCScript() ->
# mapScripts, so DumpWallet emits the REDEEM hex with # addr= the redeem
# P2SH wrapper address (EncodeDestination of CScriptID(redeem)). The script
# line's time token is the literal "0" (AddCScriptWithDB never writes
# m_script_metadata), and the key line for K shows change=1 with no label
# (the label binds to the P2SH destination, which the dump never prints).
start hd-pass 18801 -wallet=p2b3hd -usehd=1 \
  -mnemonic="$MN24" -mnemonicpassphrase="p2b3 vector passphrase"
wait_wallet_ready 18801 hd-pass
for i in 1 2; do rpc 18801 '{"id":1,"method":"getnewaddress","params":[]}' >/dev/null; done
for i in 1 2; do rpc 18801 '{"id":1,"method":"getrawchangeaddress","params":[]}' >/dev/null; done
IM=$(rpc 18801 "{\"id\":1,\"method\":\"importmulti\",\"params\":[[{\"scriptPubKey\":{\"address\":\"$ADDR_A\"},\"keys\":[\"$WIF_A\"],\"timestamp\":1700000000,\"label\":\"old key 2020\"}],{\"rescan\":false}]}")
imok wif_a "$IM"; echo "importmulti (imported WIF) ok"
# deterministic K: privkey = b"B"*32 (K_REF verified against libsecp256k1).
# WIF_K MUST be the COMPRESSED form (0x01 suffix): REDEEM_HEX hashes the
# COMPRESSED pubkey (H160_K = 14db4138… — FORK hash160, see below).
# Two prior root causes: (1) the old WIF was the uncompressed form — its
# key's h160 differs, RecurseImportData found no solver, import silently
# dropped; (2) Raptoreum Core @458a069 uses a MODIFIED RIPEMD-160
# (src/crypto/ripemd160.cpp, altered round-2+ schedules) — so every address
# constant here uses the fork's hash160 (Python port verified byte-exact
# against a binary compiled from the fork's own ripemd160.cpp), NOT the
# textbook digest. Base58check itself is standard (sha256d), and mainnet
# prefixes are P2PKH=60 (0x3c byte), P2SH=16 (0x10 byte), WIF=128 (0x80).
WIF_K="KySWVo1GmjG2JyGGzQvHyivUrFwkRZrDPLGBsgjNvD6fZQF2pVcu"
ADDR_K="RBBUFSZ8ZL1n7RSQmgxsqUeSJJQbPAAGND"
REDEEM_HEX="76a91414db4138d56a2ecfb10881a9be394d9f321985b288ac"
# P2SH wrapper = base58check(0x10 || h160_fork(REDEEM_HEX)) — hash of the
# REDEEM SCRIPT bytes (23e01435…), not of the pubkey (earlier constants
# used the pubkey hash; RecurseImportData then found no redeem under that
# CScriptID and the import went watch-only -> invisible in the dump).
P2SH_ADDR="7VgLqjJkjeWxPMJ8orUj7ZG1ZrqpreLLDj"
[ -n "$REDEEM_HEX" ] || { echo "REDEEM_HEX empty — refusing importmulti" >&2; exit 1; }
[ -n "$P2SH_ADDR" ] || { echo "P2SH_ADDR empty — refusing importmulti" >&2; exit 1; }
IM=$(rpc 18801 "{\"id\":1,\"method\":\"importmulti\",\"params\":[[{\"scriptPubKey\":{\"address\":\"$P2SH_ADDR\"},\"redeemscript\":\"$REDEEM_HEX\",\"keys\":[\"$WIF_K\"],\"timestamp\":1700000000,\"label\":\"p2sh script\"}],{\"rescan\":false}]}")
imok p2sh_k "$IM"; echo "importmulti (spendable P2SH + redeemscript) ok"
D=$(rpc 18801 "{\"id\":1,\"method\":\"dumpwallet\",\"params\":[\"$TMP/hd_passphrase.txt\"]}")
echo "dumpA: $D"
cp "$TMP/hd_passphrase.txt" "$OUT/hd_passphrase.txt"
stop hd-pass 18801

# --------------------------------------------- vector B: legacy_wif (usehd=0)
# Non-HD wallet, keypool=0 → exactly one forced pool key; two imported WIFs
# via importmulti with distinct timestamps (deterministic dump ordering).
start legacy 18802 -wallet=p2b3legacy -usehd=0 -keypool=0
wait_wallet_ready 18802 legacy
IM=$(rpc 18802 "{\"id\":1,\"method\":\"importmulti\",\"params\":[[{\"scriptPubKey\":{\"address\":\"$ADDR_B\"},\"keys\":[\"$WIF_B\"],\"timestamp\":1600000000,\"label\":\"legacy import\"}],{\"rescan\":false}]}")
imok legacy_b "$IM"
IM=$(rpc 18802 "{\"id\":1,\"method\":\"importmulti\",\"params\":[[{\"scriptPubKey\":{\"address\":\"$ADDR_C\"},\"keys\":[\"$WIF_C\"],\"timestamp\":1600086400,\"label\":\"second legacy\"}],{\"rescan\":false}]}")
imok legacy_c "$IM"; echo "legacy imports ok"
D=$(rpc 18802 "{\"id\":1,\"method\":\"dumpwallet\",\"params\":[\"$TMP/legacy_wif.txt\"]}")
echo "dumpB: $D"
cp "$TMP/legacy_wif.txt" "$OUT/legacy_wif.txt"
stop legacy 18802

# --------------------------------------- vector C: hd_counter (12-word mnemonic)
# HD wallet (usehd=1), canonical 12-word mnemonic, no passphrase (the dump still
# carries the empty `# mnemonic passphrase:` line), counters 3/2.
start hd-count 18804 -wallet=p2b3counters -usehd=1 -mnemonic="$MN12"
wait_wallet_ready 18804 hd-count
for i in 1 2 3; do rpc 18804 '{"id":1,"method":"getnewaddress","params":[]}' >/dev/null; done
for i in 1 2; do rpc 18804 '{"id":1,"method":"getrawchangeaddress","params":[]}' >/dev/null; done
D=$(rpc 18804 "{\"id\":1,\"method\":\"dumpwallet\",\"params\":[\"$TMP/hd_counter.txt\"]}")
echo "dumpC: $D"
cp "$TMP/hd_counter.txt" "$OUT/hd_counter.txt"
stop hd-count 18804

echo "ALL DONE"
wc -l "$OUT"/*.txt
