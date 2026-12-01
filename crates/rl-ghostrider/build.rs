//! Builds the vendored GhostRider C/C++ sources (PLAN §4.2).
//!
//! Mirrors Raptoreum Core `contrib/ghostrider-py/setup.py`:
//! the same file list (the Python module replaced by `vendor/rl_gr_shim.cpp`),
//! the same include dirs (`src/`, `src/config/`, a boost root — here the
//! vendored boost 1.84.0 header set under `vendor/third_party/`, matching the
//! version Core's `depends` builds) and the same base compile flag (`-O2`).
//! F31 adds hardening flags on top, for both targets: `-fstack-protector-strong`
//! and `-U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=3` (the always-present `-O2` is
//! what `_FORTIFY_SOURCE` requires; level 3 matches the gcc default on the
//! build box and is never weaker than 2 — glibc < 2.34 clamps 3 to 2 — while
//! MinGW predefines none, so the flag is a real gain there). A
//! `cargo:warning=` names `BOOST_INCLUDEDIR` when it overrides the vendored
//! include path.
//!
//! Fail-closed: before compiling, every file in `vendor/HASHMANIFEST.sha256`
//! is re-hashed; any drift or missing file aborts the build.
//!
//! Local changes to the vendored tree (P7-S2): `src/cryptonote/aesni.c` is a
//! new Raptor Lite-owned file (MIT) with the AES-NI versions of the two
//! table-AES rounds from `aesb.c`; it detects AES once at first use
//! (`__builtin_cpu_supports("aes")`, one atomic) and `slow-hash.c` selects
//! between the hardware and the untouched software version from it. The
//! hardware copies carry `target("aes,sse2")` — the base flags never gain
//! `-march`/`-maes`, so a CPU without AES runs exactly the old code. No
//! other vendored file was modified (the manifest pins them all, local file
//! included).

use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// SHA-256 (FIPS 180-4), pure std — same implementation as xtask/src/sha256.rs
// (verified against Python hashlib in P0-01). Build scripts cannot depend on
// workspace crates, so it is duplicated here verbatim.

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

// ---------------------------------------------------------------------------

/// Abort the build fail-closed. A panic in a build script fails the build
/// with the message as the cause; `std::process::exit` is banned by the
/// workspace lints (clippy disallowed-methods), so panic is the mechanism.
#[track_caller]
fn fail(msg: &str) -> ! {
    println!("cargo:warning=rl-ghostrider build.rs: {msg}");
    eprintln!("rl-ghostrider build.rs: {msg}");
    panic!("rl-ghostrider build aborted: {msg}")
}

/// Re-hash every file in the given manifest; abort on any drift. `base` is
/// the directory the manifest's relative paths resolve against; the manifest
/// file itself must sit inside `base`.
fn verify_manifest(base: &Path, manifest_name: &str) {
    let manifest_path = base.join(manifest_name);
    let text = match std::fs::read_to_string(&manifest_path) {
        Ok(t) => t,
        Err(e) => fail(&format!("cannot read {}: {e}", manifest_path.display())),
    };
    let mut checked = 0usize;
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let Some((want, rel)) = l.split_once("  ") else {
            fail(&format!("malformed manifest line: {l}"));
        };
        let rel = rel.trim();
        let data = match std::fs::read(base.join(rel)) {
            Ok(d) => d,
            Err(e) => fail(&format!("manifest lists {rel} but it is unreadable: {e}")),
        };
        let got = hex(&sha256(&data));
        if got != want {
            fail(&format!(
                "hash drift: {rel} — manifest {want}, actual {got}"
            ));
        }
        checked += 1;
    }
    if checked == 0 {
        fail("manifest lists no files");
    }
    println!(
        "cargo:warning=rl-ghostrider: {checked} vendored file(s) verified against HASHMANIFEST.sha256"
    );
}

/// Boost header root: $BOOST_INCLUDEDIR (setup.py's first choice), else the
/// vendored boost 1.84.0 tree (same version Core's depends build uses), else
/// the system include dir if it carries boost. An override prints a
/// `cargo:warning=` naming the directory (F31).
fn boost_include_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("BOOST_INCLUDEDIR") {
        let p = PathBuf::from(dir);
        if p.join("boost/version.hpp").is_file() {
            println!(
                "cargo:warning=rl-ghostrider: BOOST_INCLUDEDIR={} overrides \
                 the vendored boost include path (vendor/third_party)",
                p.display()
            );
            return p;
        }
    }
    let vendored = Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/third_party");
    if vendored.join("boost/version.hpp").is_file() {
        return vendored;
    }
    if Path::new("/usr/include/boost/version.hpp").is_file() {
        return PathBuf::from("/usr/include");
    }
    fail(
        "no boost headers found: set BOOST_INCLUDEDIR, or vendor/third_party/boost \
          must contain boost/version.hpp (build-time boost 1.84.0 header set)",
    );
}

fn main() {
    let vendor = Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor");

    verify_manifest(&vendor, "HASHMANIFEST.sha256");
    // The vendored boost tree (setup.py pulls whatever depends/ provides — the
    // full tree) is pinned the same way: fail-closed on any drift.
    verify_manifest(&vendor.join("third_party"), "third_party.sha256");
    let boost = boost_include_dir();

    // Exact source list from contrib/ghostrider-py/setup.py (the Python module
    // file needs Python.h and is replaced by our C shim), plus the shim itself.
    let core_sources = [
        "src/hash_selection.cpp",
        "src/uint256.cpp",
        "src/util/strencodings.cpp",
        "src/crypto/aes_helper.c",
        "src/crypto/blake.c",
        "src/crypto/bmw.c",
        "src/crypto/cubehash.c",
        "src/crypto/echo.c",
        "src/crypto/groestl.c",
        "src/crypto/jh.c",
        "src/crypto/keccak.c",
        "src/crypto/luffa.c",
        "src/crypto/shavite.c",
        "src/crypto/simd.c",
        "src/crypto/skein.c",
        "src/crypto/sph_fugue.c",
        "src/crypto/sph_hamsi.c",
        "src/crypto/sph_hamsi_helper.c",
        "src/crypto/sph_sha2.c",
        "src/crypto/sph_sha512.c",
        "src/crypto/sph_shabal.c",
        "src/crypto/sph_whirlpool.c",
        "src/cryptonote/aesb.c",
        "src/cryptonote/aesni.c",
        "src/cryptonote/c_blake256.c",
        "src/cryptonote/c_groestl.c",
        "src/cryptonote/c_jh.c",
        "src/cryptonote/c_keccak.c",
        "src/cryptonote/c_skein.c",
        "src/cryptonote/hash-ops.c",
        "src/cryptonote/oaes_lib.c",
        "src/cryptonote/slow-hash.c",
        "src/cryptonote/wild_keccak.cpp",
    ];

    let mut build = cc::Build::new();
    // setup.py: extra_compile_args=["-O2"]. cc picks g++ for .cpp, cc for .c.
    build.flag("-O2");
    // F31: harden the vendored C/C++, both targets. -fstack-protector-strong
    // is supported by the MinGW toolchain too. _FORTIFY_SOURCE is a glibc
    // feature that needs optimization (-O2, always present above) and is a
    // harmless no-op where a toolchain lacks the feature. Level 3: on the build
    // box gcc already predefines _FORTIFY_SOURCE 3 at -O2 (an explicit =2 would
    // lower it); glibc < 2.34 clamps any level > 2 to 2, so 3 is never weaker
    // than 2; MinGW predefines none, where the flag is a real gain. -U clears
    // any predefined value first, so no "redefined" warning appears on a
    // toolchain that predefines one.
    build.flag("-fstack-protector-strong");
    build.flag("-U_FORTIFY_SOURCE");
    build.flag("-D_FORTIFY_SOURCE=3");
    // setup.py: include_dirs=[SRC, SRC/config] + boost_include_dir()
    build.include(vendor.join("src"));
    if vendor.join("src/config").is_dir() {
        build.include(vendor.join("src/config"));
    }
    build.include(&boost);

    build.file(vendor.join("rl_gr_shim.cpp"));
    for rel in &core_sources {
        build.file(vendor.join(rel));
    }
    build.compile("rl_gr_ffi");

    // The vendored Core sources are C++ and use the standard library (e.g.
    // sized operator delete); cc does not emit link-lib for us.
    println!("cargo:rustc-link-lib=stdc++");

    println!("cargo:rerun-if-changed=vendor");
    println!("cargo:rerun-if-changed=build.rs");
}

#[cfg(test)]
mod tests {
    use super::sha256;

    #[test]
    fn self_check() {
        // Same known vectors as xtask/src/sha256.rs (hashlib-verified).
        assert_eq!(
            super::hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            super::hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
