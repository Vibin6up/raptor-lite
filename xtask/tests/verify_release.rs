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

    /// Runs the script with a stub `minisign` first on PATH: it accepts every
    /// signature and logs its arguments, one call per line. Returns the
    /// output and that log (empty when minisign never ran).
    fn run_stubbed(&self, args: &[&str]) -> (Output, String) {
        let stub = self.base.join("stub");
        ok(fs::create_dir_all(&stub), "mkdir stub");
        let log = stub.join("calls.log");
        let _ = fs::remove_file(&log);
        let bin = stub.join("minisign");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            log.display()
        );
        ok(fs::write(&bin, body), "write minisign stub");
        let st = ok(
            Command::new("chmod").arg("+x").arg(&bin).status(),
            "chmod stub",
        );
        assert!(st.success(), "chmod +x minisign stub failed");
        let path = format!(
            "{}:{}",
            stub.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut c = Command::new("bash");
        c.arg(script()).arg(self.rel()).args(args).env("PATH", path);
        let o = ok(c.output(), "run bash");
        (o, fs::read_to_string(&log).unwrap_or_default())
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
    // verify-release.sh names the release key by its id (delta a6 F3,
    // P6-X14) and pins the whole key (fix-check a6 F1, P6-X14d): the id
    // alone is a label any key can carry.
    let script_text = read("tools/verify-release.sh");
    assert!(
        script_text.contains(&format!("\nRELEASE_KEY_ID={id}\n")),
        "tools/verify-release.sh must name RELEASE_KEY_ID={id}"
    );
    assert!(
        script_text.contains(&format!("\nRELEASE_KEY={key_line}\n")),
        "tools/verify-release.sh must pin the whole release key RELEASE_KEY={key_line}"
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

// Fix-check a6 (P6-X14d): the whole release key is pinned, not its id.

fn repo_root() -> PathBuf {
    match Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        Some(root) => root.to_path_buf(),
        None => panic!("test fixture setup failed: xtask has no parent dir"),
    }
}

/// The committed release key line (line 2 of `packaging/minisign.pub`).
fn release_key_line() -> String {
    let text = ok(
        fs::read_to_string(repo_root().join("packaging/minisign.pub")),
        "read packaging/minisign.pub",
    );
    match text.lines().nth(1) {
        Some(l) => l.to_string(),
        None => panic!("test fixture setup failed: packaging/minisign.pub has no key line"),
    }
}

/// Standard base64 with `=` padding, as minisign writes it.
fn base64_encode(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | (u32::from(b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                let six = usize::try_from((n >> (18 - 6 * i)) & 63).unwrap_or(0);
                s.push(char::from(ABC[six]));
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// Rewrites bytes 2..10 (the key id) of the base64 blob on line 2 of a
/// minisign public key or signature file. Neither of minisign's signatures
/// covers these bytes: it only checks that the key and the signature carry
/// the same id.
fn set_key_id(p: &Path, id: &[u8]) {
    let text = ok(fs::read_to_string(p), "read minisign file");
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    assert!(lines.len() >= 2, "minisign file too short: {}", p.display());
    let Some(mut blob) = base64_decode(&lines[1]) else {
        panic!(
            "test fixture setup failed: line 2 of {} is not base64",
            p.display()
        );
    };
    assert!(blob.len() > 10, "minisign blob too short: {}", p.display());
    blob[2..10].copy_from_slice(id);
    lines[1] = base64_encode(&blob);
    ok(fs::write(p, lines.join("\n") + "\n"), "write minisign file");
}

/// Fix-check a6 F1 (Fable F1 + GPT F1): the key id is a free label. A key
/// that carries the release key id with other key bytes is not the release
/// key: exit 1 before any signature is checked; with `--allow-other-key` it
/// verifies, and the last line says it is NOT the release key.
/// (a) The reviewers' repro: a hand-made key file (the release key's first
/// 10 bytes, then 32 other bytes) and a stub minisign that accepts anything.
/// (b) A throw-away key whose id bytes, in the key and in every signature,
/// are rewritten to the release id: the real minisign verifies it.
#[test]
fn a_forged_key_with_the_release_key_id_is_refused() {
    let Some(release) = base64_decode(&release_key_line()) else {
        panic!("test fixture setup failed: the release key line is not base64");
    };
    let release_id = &release[2..10];

    // (a)
    let f = Fixture::new("forged-stub");
    f.write("a.bin", b"a");
    f.sums("SHA256SUMS", &["a.bin"]);
    for n in ["a.bin.minisig", "SHA256SUMS.minisig"] {
        f.write(n, b"stub signature\n");
    }
    let mut blob = release[..10].to_vec();
    blob.extend(0u8..32);
    let forged = f.base.join("keys").join("forged.pub");
    ok(
        fs::write(
            &forged,
            format!(
                "untrusted comment: minisign public key ED7C043C2A7A9F70\n{}\n",
                base64_encode(&blob)
            ),
        ),
        "write forged key",
    );
    let (o, calls) = f.run_stubbed(&[&path_str(&forged)]);
    assert_eq!(code(&o), 1, "{}", show(&o));
    assert!(
        stderr(&o).contains(
            "key id ED7C043C2A7A9F70 is the release key id, but this key is NOT the Raptor Lite \
             release key"
        ),
        "{}",
        show(&o)
    );
    assert!(calls.is_empty(), "minisign ran for a refused key: {calls}");

    // (b)
    let f = Fixture::new("forged-real");
    let a = signed_release(&f, "SHA256SUMS-linux", "a");
    set_key_id(&a, release_id);
    for n in [
        "raptor-lite-linux-x86_64.tar.gz",
        "raptor-lite-x86_64.AppImage",
        "SHA256SUMS-linux",
    ] {
        set_key_id(&f.rel().join(format!("{n}.minisig")), release_id);
    }
    let o = f.run(&[&path_str(&a)]);
    assert_eq!(code(&o), 1, "{}", show(&o));
    assert!(
        stderr(&o)
            .contains("is the release key id, but this key is NOT the Raptor Lite release key"),
        "{}",
        show(&o)
    );
    assert!(!stdout(&o).contains("signature ok"), "{}", show(&o));
    // The forged signatures are valid for the forged key (the real
    // minisign passes them), so only the whole-key pin tells it apart.
    let o = f.run(&[&path_str(&a), "--allow-other-key"]);
    assert_eq!(code(&o), 0, "{}", show(&o));
    assert!(stdout(&o).contains("WARNING: key id"), "{}", show(&o));
    assert_eq!(
        stdout(&o).lines().last(),
        Some(
            "verify-release: all signatures ok — key id ED7C043C2A7A9F70, NOT the release key \
             (--allow-other-key)"
        ),
        "{}",
        show(&o)
    );
}

/// Fix-check a6 F1: the release key verifies by the pinned key string
/// (`minisign -P`), never through a key file's layout. With no key passed
/// (the committed `packaging/minisign.pub`) and with a copy of it passed,
/// every minisign call gets `-P <release key>`, and the run ends "the
/// Raptor Lite release key". minisign is a stub (no release signature
/// exists outside the key's box).
#[test]
fn the_release_key_verifies_by_the_pinned_key_string() {
    let key_line = release_key_line();
    let f = Fixture::new("relpath");
    f.write("a.bin", b"a");
    f.sums("SHA256SUMS-linux", &["a.bin"]);
    for n in ["a.bin.minisig", "SHA256SUMS-linux.minisig"] {
        f.write(n, b"stub signature\n");
    }
    let copy = f.base.join("keys").join("minisign.pub");
    ok(
        fs::copy(repo_root().join("packaging/minisign.pub"), &copy),
        "copy the release public key",
    );
    let copy = path_str(&copy);
    for args in [&[][..], &[copy.as_str()][..]] {
        let (o, calls) = f.run_stubbed(args);
        assert_eq!(code(&o), 0, "{args:?}: {}", show(&o));
        assert_eq!(
            stdout(&o).lines().last(),
            Some(
                "verify-release: all signatures ok — key id ED7C043C2A7A9F70, the Raptor Lite \
                 release key"
            ),
            "{args:?}: {}",
            show(&o)
        );
        let calls: Vec<&str> = calls.lines().collect();
        assert_eq!(calls.len(), 2, "{args:?}: {calls:?}");
        for c in &calls {
            assert!(
                c.starts_with(&format!("-V -P {key_line} -x ")),
                "{args:?}: {c}"
            );
        }
    }
}

/// Fix-check a6, GPT F9: the key check runs on the signed path only. An
/// unsigned folder with a test key passed still exits 3, or 0 with
/// `--allow-unsigned`; one signature puts the folder back on the signed
/// path, where the test key is refused even with `--allow-unsigned`.
#[test]
fn an_unsigned_folder_keeps_its_exit_codes_with_another_key() {
    let f = Fixture::new("unsigned-key");
    let a = f.keygen("a");
    unsigned_release(&f);
    let o = f.run(&[&path_str(&a)]);
    assert_eq!(code(&o), 3, "{}", show(&o));
    let o = f.run(&[&path_str(&a), "--allow-unsigned"]);
    assert_eq!(code(&o), 0, "{}", show(&o));
    f.sign("a", &["raptor-lite-setup.exe"]);
    let o = f.run(&[&path_str(&a), "--allow-unsigned"]);
    assert_eq!(code(&o), 1, "{}", show(&o));
    assert!(
        stderr(&o).contains("is NOT the Raptor Lite release key"),
        "{}",
        show(&o)
    );
}

/// Fix-check a6 F1 (Fable): a key inside the download folder is never used,
/// also when the checksum list names it (so the unlisted-file rule does not
/// catch it), when it sits in a sub-folder, or when its path reaches the
/// folder through `..`: exit 2 before any signature is checked, even with
/// `--allow-other-key`.
#[test]
fn a_key_inside_the_download_folder_is_never_used() {
    let f = Fixture::new("key-in-dir");
    let a = f.keygen("a");
    let key_bytes = ok(fs::read(&a), "read test key");
    f.write("raptor-lite-x86_64.AppImage", b"appimage bytes");
    f.write("minisign.pub", &key_bytes);
    f.write("keys/minisign.pub", &key_bytes);
    let listed = ["raptor-lite-x86_64.AppImage", "minisign.pub"];
    f.sums("SHA256SUMS-linux", &listed);
    f.sign("a", &listed);
    f.sign("a", &["SHA256SUMS-linux"]);
    // The same key from outside the folder verifies (a test key: the flag).
    let o = f.run(&[&path_str(&a), "--allow-other-key"]);
    assert_eq!(code(&o), 0, "{}", show(&o));
    let dotdot = f
        .base
        .join("keys")
        .join("..")
        .join("rel")
        .join("minisign.pub");
    for inside in [
        f.rel().join("minisign.pub"),
        f.rel().join("keys").join("minisign.pub"),
        dotdot,
    ] {
        let o = f.run(&[&path_str(&inside), "--allow-other-key"]);
        assert_eq!(code(&o), 2, "{}: {}", inside.display(), show(&o));
        assert!(
            stderr(&o).contains("is inside the download folder"),
            "{}: {}",
            inside.display(),
            show(&o)
        );
        assert!(!stdout(&o).contains("signature ok"), "{}", show(&o));
    }
}
