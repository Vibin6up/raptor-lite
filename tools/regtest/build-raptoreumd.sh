#!/usr/bin/env bash
# build-raptoreumd.sh — P0-03: build Raptoreum Core once, cache the raptoreumd binary.
#
# Builds Raptoreum Core (Raptor3um/raptoreum, branch develop @ 458a069) per
# doc/build-unix.md + doc/build-generic.md: system base tools (apt line below)
# + the `depends` system + `--without-gui`. The result is cached so every
# later regtest run (P0-05, xtask regtest) reuses it.
#
# Usage:   bash tools/regtest/build-raptoreumd.sh
# Contract: prints the ABSOLUTE path of the raptoreumd binary on the LAST
#           line of stdout. Idempotent — a cached, working binary short-
#           circuits the build ("cache hit").
#
# If build tools are missing, install them (Debian/Ubuntu):
#   sudo apt-get install curl build-essential libtool autotools-dev automake \
#       pkg-config python3 bsdmainutils bison
#
# Layout (all under ${RAPTOR_LITE_CACHE:-$HOME/.cache/raptor-lite}):
#   raptoreum-src/         persistent git checkout of the Core repo (fetched by this script)
#   raptoreumd/458a069/    install dir for the pinned commit (contract cache dir)
set -euo pipefail

COMMIT="458a069327298fa10e4d5058369f935624e9ff6f"  # Raptoreum Core develop @ 458a069 (pinned; protocol 70220)
COMMIT_SHORT="${COMMIT:0:7}"
REPO_URL="https://github.com/Raptor3um/raptoreum.git"
HOST_TRIPLET="x86_64-pc-linux-gnu"                  # doc/build-generic.md: Linux64 triplet
# Version check regex: Core @ 458a069 prints "Raptoreum Core Daemon version
# v2.0.04.01-unk" (2.0.4.x family; Core's exact wording wins over the card's
# sketch regex — see commit message / P0-03 card comment).
VERSION_RE='^Raptoreum Core Daemon version v2\.0\.0?4'

CACHE_DIR="${RAPTOR_LITE_CACHE:-$HOME/.cache/raptor-lite}"
SRC_DIR="$CACHE_DIR/raptoreum-src"
DEST_DIR="$CACHE_DIR/raptoreumd/$COMMIT_SHORT"
BIN="$DEST_DIR/raptoreumd"
JOBS="${JOBS:-$(( $(nproc) / 2 ))}"                 # depends/core builds are RAM-heavy; half the cores by default

log() { printf '[build-raptoreumd] %s\n' "$*" >&2; }

# ---------------------------------------------------------------- cache hit
# A working binary already cached for this commit => skip the build entirely.
if [[ -x "$BIN" ]]; then
    ver="$( "$BIN" --version 2>/dev/null | head -1 || true )"
    if [[ -n "$ver" ]] && grep -Eq "$VERSION_RE" <<<"$ver"; then
        log "cache hit: $BIN ($ver)"
        printf '%s\n' "$BIN"
        exit 0
    fi
    log "cached binary at $BIN is broken or wrong version ('$ver') — rebuilding"
fi

# ------------------------------------------------------------------- lock
# One build at a time (P0-05 may want the same binary concurrently).
mkdir -p "$CACHE_DIR"
exec 9>"$CACHE_DIR/.build-raptoreumd.lock"
flock 9

# Re-check after acquiring the lock (another process may have finished meanwhile).
if [[ -x "$BIN" ]] && grep -Eq "$VERSION_RE" <<<"$( "$BIN" --version 2>/dev/null | head -1 || true )"; then
    log "cache hit (after lock): $BIN"
    printf '%s\n' "$BIN"
    exit 0
fi

# ------------------------------------------------- build tools (build-unix.md)
need=()
for t in curl gcc g++ make bison libtoolize automake pkg-config python3; do
    command -v "$t" >/dev/null 2>&1 || need+=("$t")
done
if ((${#need[@]})); then
    log "missing build tools: ${need[*]}"
    log "install them (Debian/Ubuntu): sudo apt-get install curl build-essential libtool autotools-dev automake pkg-config python3 bsdmainutils bison"
    exit 1
fi

# Sanitize PATH before touching depends: depends expands the inherited PATH
# unquoted into `export PATH=...` (see EXTRA_ENV in depends/Makefile), so a
# WSL PATH with spaces or parentheses (e.g. "/mnt/c/Program Files (x86)/...")
# breaks /bin/sh syntax, and Windows interop entries are unwanted here anyway.
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
log "build PATH sanitized to $PATH"

# --------------------------------------------------------- source checkout
if [[ -d "$SRC_DIR/.git" ]]; then
    log "fetching updates in existing checkout $SRC_DIR"
    git -C "$SRC_DIR" fetch --prune origin
else
    log "cloning $REPO_URL -> $SRC_DIR"
    rm -rf "$SRC_DIR"
    git clone --quiet --branch develop "$REPO_URL" "$SRC_DIR"
fi
git -C "$SRC_DIR" checkout --quiet --detach "$COMMIT"
head="$(git -C "$SRC_DIR" rev-parse HEAD)"
if [[ "$head" != "$COMMIT" ]]; then
    log "refusing to build: checkout HEAD is $head, expected $COMMIT"
    exit 1
fi
log "checkout at $head"

# ------------------------------------------------------------------ build
cd "$SRC_DIR"

log "building depends (-j$JOBS, host $HOST_TRIPLET) — this downloads and compiles all dependencies"
make -C depends -j"$JOBS"

if [[ ! -d "depends/$HOST_TRIPLET" ]]; then
    log "depends did not produce a $HOST_TRIPLET tree (found: $(find depends -mindepth 1 -maxdepth 1 -printf '%f '))"
    exit 1
fi

log "autogen"
./autogen.sh

log "configure --prefix=depends/$HOST_TRIPLET --without-gui"
./configure --prefix="$PWD/depends/$HOST_TRIPLET" --without-gui

log "make -j$JOBS (building raptoreumd)"
make -j"$JOBS"

# ------------------------------------------------------------ install to cache
mkdir -p "$DEST_DIR"
cp -f src/raptoreumd "$BIN"
chmod +x "$BIN"

# --------------------------------------------------------------- verify
ver="$( "$BIN" --version 2>&1 | head -1 || true )"
if ! grep -Eq "$VERSION_RE" <<<"$ver"; then
    log "built binary failed version check: '$ver'"
    exit 1
fi
log "built and verified: $ver"

# Last line of stdout: the absolute binary path (read by P0-05 / xtask regtest).
printf '%s\n' "$BIN"
