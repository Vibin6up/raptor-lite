//! P6-G12 (finding 051 split 1): `tools/verify-release.sh` checks the files
//! its checksum lists name, refuses files they do not name, and verifies the
//! signature on every checksum file before the artifacts' signatures.
//!
//! Each case builds a release folder under `std::env::temp_dir()` and runs
//! the script with `bash`. Signed cases make two throw-away minisign key
//! pairs (no password, `-W`) inside that temp dir; nothing here is committed
//! and no key is printed. `minisign` must be on PATH (`sudo apt install
//! minisign`): a missing tool fails the test, it never skips.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Fixture setup panics loudly on failure (workspace lints deny
/// unwrap/expect even in test files, so these match instead).
fn ok<T, E: std::fmt::Display>(r: Result<T, E>, what: &str) -> T {
    match r {
        Ok(v) => v,
        Err(e) => panic!("test fixture setup failed ({what}): {e}"),
    }
}

fn script() -> PathBuf {
    match Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        Some(root) => root.join("tools").join("verify-release.sh"),
        None => panic!("test fixture setup failed: xtask has no parent dir"),
    }
}

/// A fresh scratch dir holding `rel/` (the release folder) and `keys/`.
struct Fixture {
    base: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let base = std::env::temp_dir().join(format!(
            "rl-verify-release-{}-{tag}-{n}",
            std::process::id()
        ));
        if base.exists() {
            ok(fs::remove_dir_all(&base), "clear old fixture");
        }
        ok(fs::create_dir_all(base.join("rel")), "mkdir rel");
        ok(fs::create_dir_all(base.join("keys")), "mkdir keys");
        Fixture { base }
    }

    fn rel(&self) -> PathBuf {
        self.base.join("rel")
    }

    fn write(&self, name: &str, body: &[u8]) {
        let p = self.rel().join(name);
        if let Some(parent) = p.parent() {
            ok(fs::create_dir_all(parent), "mkdir artifact parent");
        }
        ok(fs::write(&p, body), "write artifact");
    }

    /// Writes `sums` listing `names` (each already written under rel/),
    /// computed with `sha256sum` in rel/ so the format is exactly the tool's.
    fn sums(&self, sums: &str, names: &[&str]) {
        let out = ok(
            Command::new("sha256sum")
                .args(names)
                .current_dir(self.rel())
                .output(),
            "run sha256sum",
        );
        assert!(out.status.success(), "sha256sum failed");
        ok(fs::write(self.rel().join(sums), out.stdout), "write sums");
    }

    /// Makes a no-password key pair `keys/<k>.pub` + `keys/<k>.key`.
    fn keygen(&self, k: &str) -> PathBuf {
        let pubk = self.base.join("keys").join(format!("{k}.pub"));
        let sec = self.base.join("keys").join(format!("{k}.key"));
        let out = ok(
            Command::new("minisign")
                .arg("-G")
                .arg("-W")
                .arg("-p")
                .arg(&pubk)
                .arg("-s")
                .arg(&sec)
                .output(),
            "minisign not on PATH (needs-tool: sudo apt install minisign)",
        );
        assert!(out.status.success(), "minisign -G failed");
        pubk
    }

    /// Signs rel/<name> for each name with key `k`, writing rel/<name>.minisig.
    fn sign(&self, k: &str, names: &[&str]) {
        let sec = self.base.join("keys").join(format!("{k}.key"));
        for n in names {
            let out = ok(
                Command::new("minisign")
                    .arg("-S")
                    .arg("-s")
                    .arg(&sec)
                    .arg("-m")
                    .arg(self.rel().join(n))
                    .output(),
                "minisign not on PATH (needs-tool: sudo apt install minisign)",
            );
            assert!(out.status.success(), "minisign -S failed for {n}");
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new("bash");
        c.arg(script()).arg(self.rel());
        c.args(args);
        ok(c.output(), "run bash")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap_or(-1)
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn show(o: &Output) -> String {
    format!(
        "exit {}\n--- stdout\n{}--- stderr\n{}",
        code(o),
        stdout(o),
        stderr(o)
    )
}

/// Two artifacts listed in `sums`, everything (sums file included) signed
/// with key `signer`. Returns the path of key A's public key.
fn signed_release(f: &Fixture, sums: &str, signer: &str) -> PathBuf {
    let a = f.keygen("a");
    if signer != "a" {
        f.keygen(signer);
    }
    f.write("raptor-lite-linux-x86_64.tar.gz", b"linux tarball bytes");
    f.write("raptor-lite-x86_64.AppImage", b"appimage bytes");
    let arts = [
        "raptor-lite-linux-x86_64.tar.gz",
        "raptor-lite-x86_64.AppImage",
    ];
    f.sums(sums, &arts);
    f.sign(signer, &arts);
    f.sign(signer, &[sums]);
    a
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

#[test]
fn happy_path_signed_per_platform_sums_exit_0() {
    let f = Fixture::new("happy");
    let a = signed_release(&f, "SHA256SUMS-linux", "a");
    let o = f.run(&[&path_str(&a), "--allow-other-key"]);
    assert_eq!(code(&o), 0, "{}", show(&o));
    assert!(
        stdout(&o).contains("minisign public key id"),
        "{}",
        show(&o)
    );
}

#[test]
fn unlisted_extra_file_exit_1_and_named() {
    let f = Fixture::new("unlisted");
    let a = signed_release(&f, "SHA256SUMS", "a");
    f.write("raptor-lite-setup.exe", b"never checked");
    let o = f.run(&[&path_str(&a), "--allow-other-key"]);
    assert_eq!(code(&o), 1, "{}", show(&o));
    assert!(
        stderr(&o).contains("unlisted file: raptor-lite-setup.exe"),
        "{}",
        show(&o)
    );
}

#[test]
fn listed_name_in_sub_folder_refused_exit_1() {
    let f = Fixture::new("subdir");
    let a = f.keygen("a");
    f.write("top.bin", b"top");
    f.write("sub/a.bin", b"nested");
    f.sums("SHA256SUMS", &["top.bin", "sub/a.bin"]);
    f.sign("a", &["top.bin", "sub/a.bin", "SHA256SUMS"]);
    let o = f.run(&[&path_str(&a), "--allow-other-key"]);
    assert_eq!(code(&o), 1, "{}", show(&o));
    assert!(
        stderr(&o).contains("refusing listed name: sub/a.bin"),
        "{}",
        show(&o)
    );
}

/// Changes one base64 character of the signature line (line 2) of a
/// `.minisig` file to another valid base64 character.
fn corrupt_sig(p: &Path) {
    let text = ok(fs::read_to_string(p), "read minisig");
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    assert!(lines.len() >= 2, "minisig too short");
    let sig = &lines[1];
    let i = sig.len() / 2;
    let mut bytes = sig.clone().into_bytes();
    bytes[i] = if bytes[i] == b'A' { b'B' } else { b'A' };
    lines[1] = ok(String::from_utf8(bytes), "minisig utf8");
    ok(fs::write(p, lines.join("\n") + "\n"), "write minisig");
}

#[test]
fn tampered_sums_signature_exit_1() {
    for sums in ["SHA256SUMS-linux", "SHA256SUMS"] {
        let f = Fixture::new("badsums");
        let a = signed_release(&f, sums, "a");
        corrupt_sig(&f.rel().join(format!("{sums}.minisig")));
        let o = f.run(&[&path_str(&a), "--allow-other-key"]);
        assert_eq!(code(&o), 1, "{sums}: {}", show(&o));
    }
}

#[test]
fn missing_sums_signature_exit_1() {
    let f = Fixture::new("nosumssig");
    let a = signed_release(&f, "SHA256SUMS", "a");
    ok(
        fs::remove_file(f.rel().join("SHA256SUMS.minisig")),
        "rm sums sig",
    );
    let o = f.run(&[&path_str(&a), "--allow-other-key"]);
    assert_eq!(code(&o), 1, "{}", show(&o));
}

#[test]
fn signed_with_other_key_exit_1() {
    let f = Fixture::new("wrongkey");
    let a = signed_release(&f, "SHA256SUMS-linux", "b");
    let o = f.run(&[&path_str(&a), "--allow-other-key"]);
    assert_eq!(code(&o), 1, "{}", show(&o));
}

/// The key id a test key's `minisign.pub` comment line names.
fn test_key_id(pubkey: &Path) -> String {
    let text = ok(fs::read_to_string(pubkey), "read test pubkey");
    match text
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("untrusted comment: minisign public key "))
    {
        Some(id) => format!("{:0>16}", id.trim()),
        None => panic!(
            "test fixture setup failed: no key id in {}",
            pubkey.display()
        ),
    }
}

/// Delta a6 F3 (P6-X14): a release signed with another key, and that key
/// passed as the argument (a swapped release with its own `minisign.pub`),
/// is refused with exit 1 naming both ids, although every signature is
/// valid for that key. `--allow-other-key` accepts it with a warning, and a
/// passing run ends with the key id.
#[test]
fn a_key_that_is_not_the_release_key_is_refused() {
    let f = Fixture::new("swapped");
    let a = signed_release(&f, "SHA256SUMS-linux", "a");
    let id = test_key_id(&a);
    assert_ne!(id, "ED7C043C2A7A9F70");
    let o = f.run(&[&path_str(&a)]);
    assert_eq!(code(&o), 1, "{}", show(&o));
    assert!(
        stderr(&o).contains(&format!(
            "key id {id} is NOT the Raptor Lite release key id ED7C043C2A7A9F70"
        )),
        "{}",
        show(&o)
    );
    assert!(!stdout(&o).contains("signature ok"), "{}", show(&o));
    let o = f.run(&[&path_str(&a), "--allow-other-key"]);
    assert_eq!(code(&o), 0, "{}", show(&o));
    let out = stdout(&o);
    assert!(out.contains("WARNING: key id"), "{}", show(&o));
    assert_eq!(
        out.lines().last(),
        Some(
            format!("verify-release: all signatures ok — key id {id}, NOT the release key (--allow-other-key)")
                .as_str()
        ),
        "{}",
        show(&o)
    );
    // An unknown option is still a usage error.
    let o = f.run(&[&path_str(&a), "--allow-any-key"]);
    assert_eq!(code(&o), 2, "{}", show(&o));
}

fn unsigned_release(f: &Fixture) {
    f.write("raptor-lite-windows-x86_64.zip", b"zip bytes");
    f.write("raptor-lite-setup.exe", b"setup bytes");
    f.sums(
        "SHA256SUMS-windows",
        &["raptor-lite-windows-x86_64.zip", "raptor-lite-setup.exe"],
    );
}

#[test]
fn unsigned_exit_3_and_allow_unsigned_exit_0() {
    let f = Fixture::new("unsigned");
    unsigned_release(&f);
    let o = f.run(&[]);
    assert_eq!(code(&o), 3, "{}", show(&o));
    let o = f.run(&["--allow-unsigned"]);
    assert_eq!(code(&o), 0, "{}", show(&o));
}

#[test]
fn unsigned_with_unlisted_file_and_allow_unsigned_exit_1() {
    let f = Fixture::new("unsigned-extra");
    unsigned_release(&f);
    f.write("extra.exe", b"not listed");
    let o = f.run(&["--allow-unsigned"]);
    assert_eq!(code(&o), 1, "{}", show(&o));
    assert!(
        stderr(&o).contains("unlisted file: extra.exe"),
        "{}",
        show(&o)
    );
}

#[test]
fn no_sums_file_exit_2() {
    let f = Fixture::new("nosums");
    f.write("a.bin", b"a");
    let o = f.run(&["--allow-unsigned"]);
    assert_eq!(code(&o), 2, "{}", show(&o));
}

#[test]
fn checksum_mismatch_exit_1() {
    let f = Fixture::new("flip");
    unsigned_release(&f);
    f.write("raptor-lite-setup.exe", b"setup bytez");
    let o = f.run(&["--allow-unsigned"]);
    assert_eq!(code(&o), 1, "{}", show(&o));
}

// J3-C (closing-review finding 330): the committed release key.

/// Standard base64 (RFC 4648, the alphabet minisign writes), `=` padding
/// optional. `None` on any other character or non-zero leftover bits.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((acc >> bits) & 0xff).ok()?);
            acc &= (1 << bits) - 1;
        }
    }
    (acc == 0).then_some(out)
}

/// `packaging/minisign.pub` is the real release key, not the P6-F008
/// placeholder, in the shape `minisign -G` writes: the comment line, then a
/// base64 line of 42 bytes ("Ed", the 8-byte key id, the 32-byte Ed25519
/// key). Its key id (the id bytes reversed, upper hex, as minisign and
/// verify-release.sh print it) equals the comment's id and is the id the
/// README, the user guide and `xtask dist`'s off-box text tell people to
/// match; the README and the guide also show the key line itself. Std only:
/// no minisign needed.
#[test]
fn committed_release_key_is_real_and_its_id_is_the_documented_one() {
    let root = match Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        Some(root) => root.to_path_buf(),
        None => panic!("test fixture setup failed: xtask has no parent dir"),
    };
    let read = |rel: &str| ok(fs::read_to_string(root.join(rel)), rel);
    let pubkey = read("packaging/minisign.pub");
    assert!(
        !pubkey.contains("PLACEHOLDER"),
        "packaging/minisign.pub is still the placeholder: commit the release public key"
    );
    let lines: Vec<&str> = pubkey.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "packaging/minisign.pub: want minisign's comment line and key line, got {lines:?}"
    );
    let Some(comment_id) = lines[0].strip_prefix("untrusted comment: minisign public key ") else {
        panic!(
            "packaging/minisign.pub line 1 is not minisign's comment: {:?}",
            lines[0]
        );
    };
    let key_line = lines[1];
    let Some(blob) = base64_decode(key_line) else {
        panic!("packaging/minisign.pub line 2 is not base64: {key_line:?}");
    };
    assert_eq!(blob.len(), 42, "a minisign public key is 42 bytes");
    assert_eq!(
        &blob[..2],
        b"Ed",
        "signature algorithm must be Ed (Ed25519)"
    );
    let id: String = blob[2..10]
        .iter()
        .rev()
        .map(|b| format!("{b:02X}"))
        .collect();
    assert_eq!(
        id, comment_id,
        "the key id in the blob must match the comment line"
    );
    for doc in ["README.md", "docs/USER-GUIDE.md"] {
        let text = read(doc);
        assert!(
            text.contains(&id),
            "{doc} must name the release key id {id}"
        );
        assert!(
            text.contains(key_line),
            "{doc} must show the release public key line {key_line}"
        );
    }
    assert!(
        read("xtask/src/dist.rs").contains(&format!("key id {id}")),
        "xtask dist's off-box verify step must name the release key id {id}"
    );
    // verify-release.sh refuses any other key id (delta a6 F3, P6-X14).
    assert!(
        read("tools/verify-release.sh").contains(&format!("\nRELEASE_KEY_ID={id}\n")),
        "tools/verify-release.sh must pin RELEASE_KEY_ID={id}"
    );
    // verify-release.sh, with no key passed, falls back to the committed key
    // and prints its id exactly as the docs write it (minisign's upper hex).
    let f = Fixture::new("relkey");
    unsigned_release(&f);
    let o = f.run(&["--allow-unsigned"]);
    assert!(
        stdout(&o).contains(&format!("minisign public key id {id} (from ")),
        "verify-release.sh must print the committed key id {id}\n{}",
        show(&o)
    );
}
