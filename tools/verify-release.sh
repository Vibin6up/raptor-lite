#!/usr/bin/env bash
# verify-release.sh — verify a Raptor Lite release directory (P6-B2c; hardened
# by P6-F008: an unsigned release no longer passes).
#
# Usage: tools/verify-release.sh <dir> [pubkey-file] [--allow-unsigned]
#
#   <dir>           directory holding the release artifacts and SHA256SUMS —
#                   the dist/ dir produced by `cargo xtask dist <platform>`,
#                   or the unpacked contents of a raptor-lite-*-windows-x86_64.zip.
#   [pubkey-file]   minisign public key to verify against. When omitted,
#                   packaging/minisign.pub at the repo root is used if present
#                   (the committed release key — a placeholder until the
#                   off-box key lands). No other source is trusted: a
#                   minisign.pub found inside <dir> is ignored, so a planted
#                   key cannot authorise a release.
#   [--allow-unsigned]
#                   accept an unsigned release (checksum step only) with exit
#                   0; without it an unsigned release exits 3.
#
# Steps:
#   1. sha256sum -c SHA256SUMS over every artifact the dist run wrote sums for.
#   2. Signatures:
#        - no *.minisig in <dir> → the release is unsigned: exit 3 unless
#          --allow-unsigned (verdict: "checksums ok, NOT signed");
#        - otherwise a usable public key is required (the argument, or
#          packaging/minisign.pub); its key id is printed so the verifier can
#          match the published key, then every *.minisig is checked with
#          minisign -V and coverage is required: every artifact listed in
#          SHA256SUMS must carry a signature.
#
# The minisign secret key stays off this box (D4): this script never reads
# one, and the key id it prints is public information (it is part of the
# public key file).
#
# Exit codes: 0 = ok (checksums pass; signatures verified, or unsigned with
#             --allow-unsigned),
#             1 = a checksum failed, a signature failed, signature coverage is
#                 incomplete, or signatures exist but no key can verify them,
#             2 = usage / missing SHA256SUMS / missing or invalid key file,
#             3 = checksums ok, NOT signed.

set -euo pipefail

die() { printf 'verify-release: %s\n' "$1" >&2; exit 1; }
missing() { printf 'verify-release: %s\n' "$1" >&2; exit 2; }
usage() { printf 'usage: %s <dir> [pubkey-file] [--allow-unsigned]\n' "${0##*/}" >&2; exit 2; }

allow_unsigned=0
pos=()
for a in "$@"; do
    case "$a" in
    --allow-unsigned) allow_unsigned=1 ;;
    -*) usage ;;
    *) pos+=("$a") ;;
    esac
done
if [ "${#pos[@]}" -lt 1 ] || [ "${#pos[@]}" -gt 2 ]; then
    usage
fi
dir=${pos[0]}
pubkey=${pos[1]:-}

[ -d "$dir" ] || die "not a directory: $dir"
[ -f "$dir/SHA256SUMS" ] || missing "no SHA256SUMS in $dir (run \`cargo xtask dist <platform>\` first)"

# 1. Checksums — sha256sum -c exits non-zero on any mismatch or missing file.
( cd "$dir" && sha256sum --strict --check SHA256SUMS )
printf 'verify-release: SHA256SUMS ok (%s entries)\n' "$(wc -l < "$dir/SHA256SUMS")"

# key_id FILE — prints the minisign key id (keynum) of a public key file as
# 16 hex digits: the same little-endian number minisign itself prints
# (le64_load + %016PRIX64 in minisign.c). Read from the public key blob —
# the 8 bytes after the 2-byte "Ed" signature algorithm, standard base64,
# 42 bytes total — which every minisign version writes, so the printed id
# matches the key that produced the signatures. Returns non-zero for
# anything that is not a valid minisign public key (e.g. the packaging/
# placeholder) so callers can tell a real key from a stub.
key_id() {
    local f=$1 line hex k rev i
    line=$(sed -n 2p "$f")
    [ -n "$line" ] || return 1
    hex=$(printf '%s' "$line" | base64 -d 2>/dev/null | od -An -v -tx1 | tr -d ' \n') || return 1
    [ "${#hex}" -eq 84 ] || return 1
    [ "${hex:0:4}" = "4564" ] || return 1
    k=${hex:4:16}
    rev=""
    for i in 14 12 10 8 6 4 2 0; do
        rev+="${k:$i:2}"
    done
    printf '%s\n' "$rev"
}

# 2. Public key: the argument, else packaging/minisign.pub at the repo root.
#    Never from <dir> itself (see the header).
key=""
kid=""
if [ -n "$pubkey" ]; then
    [ -f "$pubkey" ] || missing "public key not found: $pubkey"
    kid=$(key_id "$pubkey") || missing "not a valid minisign public key: $pubkey"
    key=$pubkey
else
    repo_root=$(cd "$(dirname "$0")/.." && pwd)
    fallback=$repo_root/packaging/minisign.pub
    if [ -f "$fallback" ]; then
        if kid=$(key_id "$fallback"); then
            key=$fallback
        else
            printf 'verify-release: %s is a placeholder (no release key committed yet) — no public key available\n' "$fallback"
        fi
    else
        printf 'verify-release: no minisign public key available (none passed, no packaging/minisign.pub)\n'
    fi
fi
if [ -n "$key" ]; then
    printf 'verify-release: minisign public key id %s (from %s)\n' "$kid" "$key"
fi

sigs=$(find "$dir" -maxdepth 1 -name '*.minisig' | sort)

if [ -z "$sigs" ]; then
    # Nothing signed: an unsigned release. Checksums are fine; signing is
    # not (yet) — fail unless explicitly allowed.
    if [ "$allow_unsigned" -eq 1 ]; then
        printf 'verify-release: checksums ok, NOT signed (--allow-unsigned: accepted)\n'
        exit 0
    fi
    printf 'verify-release: checksums ok, NOT signed — pass a minisign public key to verify, or --allow-unsigned to accept\n'
    exit 3
fi

command -v minisign >/dev/null 2>&1 || die "minisign not found on PATH (needed to verify signatures)"

if [ -z "$key" ]; then
    die "signatures present but no usable public key — pass one as an argument or commit packaging/minisign.pub"
fi

status=0
# Coverage: every artifact listed in SHA256SUMS must carry a signature.
artifacts=$(awk '{print $2}' "$dir/SHA256SUMS")
while IFS= read -r a; do
    [ -n "$a" ] || continue
    if [ ! -f "$dir/$a.minisig" ]; then
        printf 'verify-release: %s is NOT signed (no %s.minisig)\n' "$a" "$a" >&2
        status=1
    fi
done <<< "$artifacts"

while IFS= read -r sig; do
    [ -n "$sig" ] || continue
    artifact=${sig%.minisig}
    if minisign -V -p "$key" -x "$sig" -m "$artifact"; then
        printf 'verify-release: signature ok (%s)\n' "$(basename "$sig")"
    else
        printf 'verify-release: signature FAILED (%s)\n' "$(basename "$sig")" >&2
        status=1
    fi
done <<< "$sigs"
exit "$status"
