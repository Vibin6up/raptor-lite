#!/usr/bin/env bash
# verify-release.sh — verify a Raptor Lite release download folder (P6-B2c;
# hardened by P6-F008: an unsigned release no longer passes; P6-G12: the
# checksum lists drive every check, unlisted files fail, the lists are signed).
#
# Usage: tools/verify-release.sh <dir> [pubkey-file] [--allow-unsigned]
#                                [--allow-other-key]
#
#   <dir>           the release download folder: the files you downloaded
#                   (artifacts, SHA256SUMS-linux / SHA256SUMS-windows /
#                   SHA256SUMS, and their .minisig signatures) side by side,
#                   or the folder one `cargo xtask dist <platform>` run's
#                   files were copied into and signed in (the off-box steps
#                   dist prints). Not the build dir's dist/ (or dist/test/)
#                   itself: it also holds cargo's build output (rl-gui,
#                   rl-cli, *.d) and dist's own files (installer-files.nsh),
#                   which fail as unlisted. Not the unpacked zip: it never
#                   held a checksum file.
#   [pubkey-file]   minisign public key to verify against. When omitted,
#                   packaging/minisign.pub at the repo root is used if present
#                   (the committed release key). No other source is trusted:
#                   a key file anywhere inside <dir> is refused (exit 2), also
#                   when a checksum file lists it.
#   [--allow-unsigned]
#                   accept an unsigned release (checksum steps only) with exit
#                   0; without it an unsigned release exits 3.
#   [--allow-other-key]
#                   accept a key that is not the Raptor Lite release key
#                   (RELEASE_KEY below) — for test builds signed with a test
#                   key only. Without it such a key exits 1 (P6-X14, delta a6
#                   F3: a key downloaded beside a swapped release would
#                   otherwise verify it).
#
# Steps:
#   1. Checksum files: every one of SHA256SUMS, SHA256SUMS-linux and
#      SHA256SUMS-windows present in <dir>; none → exit 2.
#   2. Listed names: every name they list must be a plain file name (not
#      empty, no '/', '\' or '..'), else exit 1 before any hashing; then
#      `sha256sum --strict --check` per checksum file.
#   3. Unlisted files: every file directly in <dir> must be a checksum file, a
#      listed artifact, or one of those plus .minisig; anything else exits 1
#      ("unlisted file: …"), also with --allow-unsigned. Sub-folders are
#      ignored (one line names them).
#   4. Signatures:
#        - the key (the argument, or packaging/minisign.pub) is read first
#          and its key id printed; a missing, invalid or inside-<dir> key
#          file exits 2, also for an unsigned folder;
#        - no .minisig in <dir> → the release is unsigned: exit 3 unless
#          --allow-unsigned (verdict: "checksums ok, NOT signed"), whatever
#          the key;
#        - otherwise a usable public key is required, and it must be the
#          release key, byte for byte (else exit 1, unless
#          --allow-other-key); the release key verifies by the pinned
#          string (minisign -P), never through a key file. Every
#          checksum file's <sums>.minisig is required and verified first,
#          then every listed artifact's .minisig, each with minisign -V; a
#          passing run ends with the key id again.
#
# The minisign secret key stays off this box (D4): this script never reads
# one, and the key id it prints is public information (it is part of the
# public key file).
#
# Exit codes: 0 = ok (checksums pass; signatures verified, or unsigned with
#             --allow-unsigned),
#             1 = a refused listed name, a checksum failed, an unlisted file,
#                 a signature missing or failed, signatures exist but no
#                 key can verify them, or the key is not the release key,
#             2 = usage / no checksum file / missing or invalid key file, or
#                 a key file inside <dir>,
#             3 = checksums ok, NOT signed.

set -euo pipefail

# The Raptor Lite release public key (packaging/minisign.pub line 2, J3-C),
# pinned whole (P6-X14d, fix-check a6 F1): the 8-byte key id is a label that
# any key pair can carry, so it names the key in messages but never decides
# whether a key is the release key. A key is the release key only when its
# 42 decoded bytes equal this key's, and release signatures are verified
# against this string itself (minisign -P), not against a key file.
RELEASE_KEY=RWRwn3oqPAR87cxIEOgHD4V/7L6jbTON/tsYRhVIpkXZ51koGPj8Tdf6
RELEASE_KEY_ID=ED7C043C2A7A9F70

die() { printf 'verify-release: %s\n' "$1" >&2; exit 1; }
missing() { printf 'verify-release: %s\n' "$1" >&2; exit 2; }
usage() { printf 'usage: %s <dir> [pubkey-file] [--allow-unsigned] [--allow-other-key]\n  <dir> = the release download folder (artifacts, SHA256SUMS*, *.minisig)\n' "${0##*/}" >&2; exit 2; }

allow_unsigned=0
allow_other_key=0
pos=()
for a in "$@"; do
    case "$a" in
    --allow-unsigned) allow_unsigned=1 ;;
    --allow-other-key) allow_other_key=1 ;;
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

# 1. Checksum files.
sums_files=()
for s in SHA256SUMS SHA256SUMS-linux SHA256SUMS-windows; do
    if [ -f "$dir/$s" ]; then
        sums_files+=("$s")
    fi
done
[ "${#sums_files[@]}" -gt 0 ] || missing "no SHA256SUMS, SHA256SUMS-linux or SHA256SUMS-windows in $dir (run \`cargo xtask dist <platform>\` first)"

# 2. Listed names, refused before anything is hashed. A line is
#    "<hash><space><space or *><name>"; the name is what follows.
declare -A allowed=()
listed=()
for s in "${sums_files[@]}"; do
    allowed[$s]=1
    allowed[$s.minisig]=1
    while IFS= read -r line || [ -n "$line" ]; do
        name=${line#* }
        [ "$name" != "$line" ] || name=""
        case "$name" in
        ' '* | '*'*) name=${name:1} ;;
        esac
        case "$name" in
        '' | */* | *\\* | *..*) die "refusing listed name: $name (in $s)" ;;
        esac
        if [ -z "${allowed[$name]:-}" ]; then
            listed+=("$name")
        fi
        allowed[$name]=1
        allowed[$name.minisig]=1
    done < "$dir/$s"
done

for s in "${sums_files[@]}"; do
    ( cd "$dir" && sha256sum --strict --check -- "$s" )
    printf 'verify-release: %s ok (%s entries)\n' "$s" "$(wc -l < "$dir/$s")"
done

# 3. Unlisted files: everything directly in <dir> must be accounted for.
shopt -s nullglob dotglob
subdirs=()
signed=0
for p in "$dir"/*; do
    n=${p##*/}
    if [ -d "$p" ]; then
        subdirs+=("$n")
        continue
    fi
    [ -n "${allowed[$n]:-}" ] || die "unlisted file: $n"
    case "$n" in
    *.minisig) signed=1 ;;
    esac
done
shopt -u nullglob dotglob
if [ "${#subdirs[@]}" -gt 0 ]; then
    printf 'verify-release: ignoring sub-folders: %s\n' "${subdirs[*]}"
fi

# blob_hex LINE — a minisign public key line (standard base64, 42 bytes) as
# 84 lower-case hex digits: "Ed" (the Ed25519 signature algorithm), the
# 8-byte key id, the 32-byte key, the blob every minisign version writes.
# Returns non-zero for anything that is not a valid minisign public key
# (e.g. the packaging/ placeholder) so callers can tell a real key from a
# stub.
blob_hex() {
    local hex
    [ -n "$1" ] || return 1
    hex=$(printf '%s' "$1" | base64 -d 2>/dev/null | od -An -v -tx1 | tr -d ' \n') || return 1
    [ "${#hex}" -eq 84 ] || return 1
    [ "${hex:0:4}" = "4564" ] || return 1
    printf '%s\n' "$hex"
}

# hex_key_id HEX — the key id (keynum) of a blob_hex blob as 16 upper-case
# hex digits: the same little-endian number, in the same form, minisign
# itself prints (le64_load + %016PRIX64 in minisign.c) and its key file's
# comment line holds (J3-C). A name for messages only: see RELEASE_KEY.
hex_key_id() {
    local k=${1:4:16} rev="" i
    for i in 14 12 10 8 6 4 2 0; do
        rev+="${k:$i:2}"
    done
    printf '%s\n' "${rev^^}"
}

release_hex=$(blob_hex "$RELEASE_KEY")

# 4. Public key: the argument, else packaging/minisign.pub at the repo root.
#    Only the key file's own problems stop the run here (exit 2); whether it
#    is the release key matters only for a signed folder, below (fix-check
#    a6, GPT F9: an unsigned folder keeps exit 3 / --allow-unsigned).
key=""
kid=""
hex=""
is_release=0
if [ -n "$pubkey" ]; then
    [ -f "$pubkey" ] || missing "public key not found: $pubkey"
    # A key from the download folder proves nothing, even one a checksum
    # file lists (fix-check a6 F1): refused before it is read.
    key_real=$(realpath -- "$pubkey") || missing "cannot resolve the public key path: $pubkey"
    dir_real=$(realpath -- "$dir") || missing "cannot resolve the folder path: $dir"
    case "$key_real" in
    "$dir_real"/*) missing "refusing public key $pubkey: it is inside the download folder $dir. Use packaging/minisign.pub from the source repository, never a key from the download page" ;;
    esac
    hex=$(blob_hex "$(sed -n 2p "$pubkey")") || missing "not a valid minisign public key: $pubkey"
    key=$pubkey
else
    repo_root=$(cd "$(dirname "$0")/.." && pwd)
    fallback=$repo_root/packaging/minisign.pub
    if [ -f "$fallback" ]; then
        if hex=$(blob_hex "$(sed -n 2p "$fallback")"); then
            key=$fallback
        else
            printf 'verify-release: %s is a placeholder (no release key committed yet) — no public key available\n' "$fallback"
        fi
    else
        printf 'verify-release: no minisign public key available (none passed, no packaging/minisign.pub)\n'
    fi
fi
if [ -n "$key" ]; then
    kid=$(hex_key_id "$hex")
    if [ "$hex" = "$release_hex" ]; then
        is_release=1
    fi
    printf 'verify-release: minisign public key id %s (from %s)\n' "$kid" "$key"
fi

if [ "$signed" -eq 0 ]; then
    # Nothing signed: an unsigned release. Checksums are fine; signing is
    # not — fail unless explicitly allowed.
    if [ "$allow_unsigned" -eq 1 ]; then
        printf 'verify-release: checksums ok, NOT signed (--allow-unsigned: accepted)\n'
        exit 0
    fi
    printf 'verify-release: checksums ok, NOT signed — pass a minisign public key to verify, or --allow-unsigned to accept\n'
    exit 3
fi

if [ -z "$key" ]; then
    die "signatures present but no usable public key — pass one as an argument or commit packaging/minisign.pub"
fi

# The one check a swapped key cannot pass (delta a6 F3, fix-check a6 F1): a
# key fetched from the same place as the files proves nothing on its own,
# and its id is a label any key can carry, so the whole key is compared.
# The release key verifies by the pinned string, never through the file.
if [ "$is_release" -eq 1 ]; then
    verify_key=(-P "$RELEASE_KEY")
else
    if [ "$kid" = "$RELEASE_KEY_ID" ]; then
        why="key id $kid is the release key id, but this key is NOT the Raptor Lite release key (its key bytes differ)"
    else
        why="key id $kid is NOT the Raptor Lite release key id $RELEASE_KEY_ID"
    fi
    if [ "$allow_other_key" -eq 1 ]; then
        printf 'verify-release: WARNING: %s (accepted: --allow-other-key, test builds only)\n' "$why"
    else
        die "$why: refusing it. Use packaging/minisign.pub from the source repository, never a key from the download page (--allow-other-key only for a test build signed with a test key)"
    fi
    verify_key=(-p "$key")
fi

command -v minisign >/dev/null 2>&1 || die "minisign not found on PATH (needed to verify signatures)"

# verify NAME — minisign -V of <dir>/NAME against <dir>/NAME.minisig.
verify() {
    local a=$1
    if [ ! -f "$dir/$a.minisig" ]; then
        printf 'verify-release: %s is NOT signed (no %s.minisig)\n' "$a" "$a" >&2
        return 1
    fi
    if minisign -V "${verify_key[@]}" -x "$dir/$a.minisig" -m "$dir/$a"; then
        printf 'verify-release: signature ok (%s.minisig)\n' "$a"
    else
        printf 'verify-release: signature FAILED (%s.minisig)\n' "$a" >&2
        return 1
    fi
}

# The checksum files first: their content names everything else.
for s in "${sums_files[@]}"; do
    verify "$s" || exit 1
done

status=0
for a in "${listed[@]}"; do
    verify "$a" || status=1
done
if [ "$status" -eq 0 ]; then
    if [ "$is_release" -eq 1 ]; then
        printf 'verify-release: all signatures ok — key id %s, the Raptor Lite release key\n' "$kid"
    else
        printf 'verify-release: all signatures ok — key id %s, NOT the release key (--allow-other-key)\n' "$kid"
    fi
fi
exit "$status"
