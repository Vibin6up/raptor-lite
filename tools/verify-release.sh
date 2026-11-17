#!/usr/bin/env bash
# verify-release.sh — verify a Raptor Lite release directory (P6-B2c).
#
# Usage: tools/verify-release.sh <dir> [pubkey-file]
#
#   <dir>          directory holding the release artifacts and SHA256SUMS —
#                  the dist/ dir produced by `cargo xtask dist <platform>`,
#                  or the unpacked contents of a raptor-lite-*-windows-x86_64.zip.
#   [pubkey-file]  minisign public key to verify against. When omitted,
#                  <dir>/minisign.pub is used if present. Without any public
#                  key the script reports the release as unsigned and exits 0
#                  after the checksum step (signing happens at release time;
#                  the minisign secret key stays off this box — D4).
#
# Steps:
#   1. sha256sum -c SHA256SUMS over every artifact the dist run wrote sums for.
#   2. When a public key is available: minisign -V each *.minisig in <dir>
#      against its artifact; when none is available: note it and exit 0.
#
# Exit codes: 0 = ok (checksums pass; signatures verified or unsigned-by-design),
#             1 = a checksum or signature failed,
#             2 = usage / missing SHA256SUMS / missing key file.

set -euo pipefail

die() { printf 'verify-release: %s\n' "$1" >&2; exit 1; }
# Exit 2 per the header: usage / missing SHA256SUMS / missing key file.
# Checksum and signature failures stay exit 1 (via die / $status).
missing() { printf 'verify-release: %s\n' "$1" >&2; exit 2; }
usage() { printf 'usage: %s <dir> [pubkey-file]\n' "${0##*/}" >&2; exit 2; }

if [ $# -lt 1 ] || [ $# -gt 2 ]; then
    usage
fi
dir=$1
shift
pubkey=${1:-}

[ -d "$dir" ] || die "not a directory: $dir"
[ -f "$dir/SHA256SUMS" ] || missing "no SHA256SUMS in $dir (run \`cargo xtask dist <platform>\` first)"

# 1. Checksums — sha256sum -c exits non-zero on any mismatch or missing file.
( cd "$dir" && sha256sum --strict --check SHA256SUMS )
printf 'verify-release: SHA256SUMS ok (%s entries)\n' "$(wc -l < "$dir/SHA256SUMS")"

# 2. Signatures.
key=
if [ -n "$pubkey" ]; then
    [ -f "$pubkey" ] || missing "public key not found: $pubkey"
    key=$pubkey
elif [ -f "$dir/minisign.pub" ]; then
    key=$dir/minisign.pub
fi

if [ -z "$key" ]; then
    printf 'verify-release: no minisign public key (none passed, no minisign.pub in %s) — release is unsigned; checksum step only, exiting 0\n' "$dir"
    exit 0
fi

command -v minisign >/dev/null 2>&1 || die "minisign not found on PATH (needed to verify signatures)"

sigs=$(find "$dir" -maxdepth 1 -name '*.minisig' | sort)
if [ -z "$sigs" ]; then
    printf 'verify-release: public key %s present but no *.minisig files in %s — nothing signed; checksum step only\n' "$key" "$dir"
    exit 0
fi

status=0
while IFS= read -r sig; do
    artifact=${sig%.minisig}
    if minisign -V -P "$key" -x "$artifact" -m "$sig"; then
        printf 'verify-release: signature ok (%s)\n' "$(basename "$sig")"
    else
        printf 'verify-release: signature FAILED (%s)\n' "$(basename "$sig")" >&2
        status=1
    fi
done <<< "$sigs"
exit "$status"
