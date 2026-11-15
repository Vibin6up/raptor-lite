//! Key-layer vector tests (P2-B2).
//!
//! Every value below comes from OUTSIDE the crate under test — either the
//! published BIP39 vector set (`bip39.json`, source documented in
//! `test-vectors/keys/README.md`) or the cached `raptoreumd` reference
//! binary run with `-usehd=1 -connect=0` (`mainnet_derivation.json` /
//! `regtest_derivation.json`; exact commands recorded there and in the
//! README). The assertions are exact round-trips: a mismatch in any byte
//! of mnemonic entropy, seed, extended key, or address fails the test.
//!
//! Covered per the card:
//! * all BIP39 vectors exact (12+24 words, ±passphrase — every row with
//!   the published TREZOR passphrase, plus the empty-passphrase seed
//!   verified against raptoreumd's `dumphdinfo` hdseed);
//! * derivation exact against raptoreumd (master xprv/xpub + 10 addresses
//!   on mainnet, same shape on regtest with the `44'/1'` coin type);
//! * watch-only xpub import derives the same addresses as the full
//!   keychain; cross-network import is a typed error;
//! * gap truth: used index 60 → window extends to 110;
//! * imported-key ingest reproduces every WIF→address pair from Core's
//!   own `dumpwallet`;
//! * no secret material (words, seed, xprv, WIF, key bytes) appears in any
//!   Debug/Display output.
#![allow(clippy::expect_used, clippy::unwrap_used)] // vector tests panic on mismatch (clippy.toml intent)

use rl_primitives::address::{Address, wif_parse};
use rl_primitives::network::Params;
use rl_wallet::keys::{GapPolicy, ImportedAccount, Keychain, Mnemonic, WatchOnly};

const VEC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test-vectors/keys");
const MAINNET: Params = Params::MAINNET;
const REGTEST: Params = Params::REGTEST;

fn load(name: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(format!("{VEC}/{name}"))
        .unwrap_or_else(|e| panic!("read {name}: {e}"));
    serde_json::from_str(&text).expect("vector JSON parses")
}

fn hex_to_bytes(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0, "odd-length hex: {hex:?}");
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex digit"))
        .collect()
}

fn bytes_to_hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

// ---------------------------------------------------------------------------
// BIP39: published rows, exact entropy + seed round-trip
// ---------------------------------------------------------------------------

#[test]
fn bip39_all_rows_entropy_and_seed_exact() {
    let v = load("bip39.json");
    let rows = v["vectors"].as_array().expect("vectors array");
    assert!(rows.len() >= 16, "expected the full 16-row English subset");
    let mut n12 = 0usize;
    let mut n24 = 0usize;
    for row in rows {
        let mnemonic = row["mnemonic"].as_str().expect("mnemonic");
        let words = row["words"].as_u64().expect("words");
        let m = Mnemonic::from_words(mnemonic).expect("published vector parses");
        assert_eq!(m.word_count() as u64, words, "word count for {mnemonic}");
        // entropy round-trip: words → identical bits
        assert_eq!(
            bytes_to_hex(&m.to_entropy()),
            row["entropy"].as_str().expect("entropy"),
            "entropy mismatch for {mnemonic}"
        );
        // seed with the row's passphrase (all rows use TREZOR) — exact 64 bytes
        let seed = m.seed(row["seed_passphrase"].as_str().expect("passphrase"));
        assert_eq!(
            bytes_to_hex(seed.as_slice()),
            row["seed"].as_str().expect("seed"),
            "seed mismatch for {mnemonic}"
        );
        assert_eq!(seed.len(), 64);
        match words {
            12 => n12 += 1,
            24 => n24 += 1,
            other => panic!("unexpected word count {other}"),
        }
    }
    assert_eq!(n12, 8, "eight 12-word rows");
    assert_eq!(n24, 8, "eight 24-word rows");
}

#[test]
fn bip39_master_xprv_matches_published() {
    // BIP32 master key derived from each row's seed must be byte-exact
    // against the published xprv_master (mainnet version prefix — the same
    // Raptoreum Core uses, pinned by the P0-06 oracle).
    let v = load("bip39.json");
    for row in v["vectors"].as_array().expect("vectors array") {
        let seed = hex_to_bytes(row["seed"].as_str().expect("seed"));
        let kc = Keychain::from_seed(&seed, &MAINNET).expect("master from seed");
        assert_eq!(
            kc.xprv().to_string(),
            row["xprv_master"].as_str().expect("xprv_master"),
            "master xprv mismatch"
        );
    }
}

// ---------------------------------------------------------------------------
// BIP32/44 derivation: exact against the raptoreumd capture
// ---------------------------------------------------------------------------

struct Capture {
    mnemonic: String,
    hdseed: Vec<u8>,
    xprv_master: String,
    xpub_master: String,
    external: Vec<(u32, String)>,
    internal: Vec<(u32, String)>,
    wif_lines: Vec<String>,
}

fn load_capture(name: &str) -> Capture {
    let v = load(name);
    let addrs = |arr: &serde_json::Value| -> Vec<(u32, String)> {
        arr.as_array()
            .expect("address array")
            .iter()
            .map(|e| {
                (
                    e["index"].as_u64().expect("index") as u32,
                    e["address"].as_str().expect("address").to_string(),
                )
            })
            .collect()
    };
    Capture {
        mnemonic: v["mnemonic"].as_str().expect("mnemonic").to_string(),
        hdseed: hex_to_bytes(v["hdinfo"]["hdseed"].as_str().expect("hdseed")),
        xprv_master: v["dumpwallet"]["xprv_master"]
            .as_str()
            .expect("xprv_master")
            .to_string(),
        xpub_master: v["dumpwallet"]["xpub_master"]
            .as_str()
            .expect("xpub_master")
            .to_string(),
        external: addrs(&v["external_addresses"]),
        internal: addrs(&v["internal_addresses"]),
        wif_lines: v["dumpwallet"]["wif_lines"]
            .as_array()
            .expect("wif lines")
            .iter()
            .map(|s| s.as_str().expect("wif line").to_string())
            .collect(),
    }
}

fn check_derivation(
    cap: &Capture,
    params: &Params,
    expected_path: &str,
    xprv_prefix: &str,
    xpub_prefix: &str,
) {
    // 1. mnemonic → empty-passphrase seed == node's hdseed (the ±passphrase
    //    "without" side; the "with" side is covered by the bip39.json rows).
    let m = Mnemonic::from_words(&cap.mnemonic).expect("capture mnemonic");
    assert_eq!(
        bytes_to_hex(m.seed("").as_slice()),
        bytes_to_hex(&cap.hdseed)
    );

    // 2. master extended keys are byte-exact vs dumpwallet.
    let kc = Keychain::from_seed(&cap.hdseed, params).expect("keychain from hdseed");
    assert!(kc.xprv().to_string().starts_with(xprv_prefix));
    assert_eq!(kc.xprv().to_string(), cap.xprv_master);
    assert!(kc.xpub().to_string().starts_with(xpub_prefix));
    assert_eq!(kc.xpub().to_string(), cap.xpub_master);

    // 3. BIP44 path shape for this network's coin type.
    let path = kc.path(0, false, 0).expect("path");
    assert_eq!(path.to_string(), expected_path);

    // 4. every captured address is reproduced exactly.
    for (i, addr) in &cap.external {
        assert_eq!(
            kc.address(0, false, *i, params).expect("external addr"),
            *addr,
            "external index {i}"
        );
    }
    for (i, addr) in &cap.internal {
        assert_eq!(
            kc.address(0, true, *i, params).expect("internal addr"),
            *addr,
            "internal index {i}"
        );
    }

    // 5. allocation counters: 5 getnewaddress + 5 getrawchangeaddress →
    //    next index 5 on both chains. (Core's own dumpwallet counters read
    //    1005/1004 because the keypool is topped up to >= 1000 — that is
    //    pool sizing, not allocation; the README documents it.)
    let mut kc2 = Keychain::from_seed(&cap.hdseed, params).expect("keychain 2");
    for i in 0..5u32 {
        kc2.advance(0, false, i);
        kc2.advance(0, true, i);
    }
    assert_eq!(kc2.next_index(0, false), 5);
    assert_eq!(kc2.next_index(0, true), 5);
}

#[test]
fn mainnet_derivation_exact_vs_raptoreumd() {
    check_derivation(
        &load_capture("mainnet_derivation.json"),
        &MAINNET,
        "44'/200'/0'/0/0",
        "xprv",
        "xpub",
    );
}

#[test]
fn regtest_derivation_exact_vs_raptoreumd() {
    check_derivation(
        &load_capture("regtest_derivation.json"),
        &REGTEST,
        "44'/1'/0'/0/0",
        "tprv",
        "tpub",
    );
}

// ---------------------------------------------------------------------------
// Watch-only: account-xpub import derives the same addresses
// ---------------------------------------------------------------------------

#[test]
fn watch_only_matches_keychain_on_both_networks() {
    for (name, params) in [
        ("mainnet_derivation.json", &MAINNET),
        ("regtest_derivation.json", &REGTEST),
    ] {
        let cap = load_capture(name);
        let kc = Keychain::from_seed(&cap.hdseed, params).expect("keychain");
        let xpub = kc.xpub_for_account(0).expect("account xpub");
        let wo = WatchOnly::from_xpub(&xpub.to_string(), 0, params).expect("import");
        assert!(!wo.has_private_keys(), "watch-only must hold no keys");
        for (i, addr) in &cap.external {
            assert_eq!(
                wo.address(false, *i, params).expect("wo addr"),
                *addr,
                "{name} external {i}"
            );
        }
        for (i, addr) in &cap.internal {
            assert_eq!(
                wo.address(true, *i, params).expect("wo addr"),
                *addr,
                "{name} internal {i}"
            );
        }
    }
}

#[test]
fn watch_only_cross_network_import_is_typed_error() {
    let mainnet = load_capture("mainnet_derivation.json");
    let regtest = load_capture("regtest_derivation.json");
    let xc = Keychain::from_seed(&mainnet.hdseed, &MAINNET)
        .expect("mainnet kc")
        .xpub_for_account(0)
        .expect("mainnet xpub");
    let xr = Keychain::from_seed(&regtest.hdseed, &REGTEST)
        .expect("regtest kc")
        .xpub_for_account(0)
        .expect("regtest tpub");
    assert!(xc.to_string().starts_with("xpub"));
    assert!(xr.to_string().starts_with("tpub"));
    assert!(matches!(
        WatchOnly::from_xpub(&xc.to_string(), 0, &REGTEST),
        Err(rl_wallet::keys::KeyError::VersionPrefix { .. })
    ));
    assert!(matches!(
        WatchOnly::from_xpub(&xr.to_string(), 0, &MAINNET),
        Err(rl_wallet::keys::KeyError::VersionPrefix { .. })
    ));
}

// ---------------------------------------------------------------------------
// Gap limit: card truth (used index 60 → window extends to 110)
// ---------------------------------------------------------------------------

#[test]
fn gap_used_60_extends_window_to_110() {
    let mut p = GapPolicy::new();
    assert_eq!(p.gap(), 50);
    assert_eq!(p.window(false), 0..50);
    p.mark_used(false, 60);
    assert_eq!(p.next_address_index(false), 110);
    assert_eq!(p.window(false), 0..110);
    // chains are independent
    assert_eq!(p.next_address_index(true), 50);
    p.mark_used(true, 10);
    assert_eq!(p.next_address_index(true), 60);
}

// ---------------------------------------------------------------------------
// Imported keys: every Core dumpwallet WIF line → same address via ingest
// ---------------------------------------------------------------------------

fn check_wif_lines(cap: &Capture, params: &Params, hd_prefix: &str) {
    let mut acc = ImportedAccount::new();
    assert!(!acc.is_hd(), "imported pseudo-account never derives");
    for line in &cap.wif_lines {
        let wif = line.split(' ').next().expect("WIF token");
        let rest = line.rsplit('#').next().expect("# comment");
        let addr = rest
            .split_whitespace()
            .find_map(|t| t.strip_prefix("addr=").map(str::to_string))
            .expect("addr= field");
        let hdkeypath = rest
            .split_whitespace()
            .find_map(|t| t.strip_prefix("hdkeypath=").map(str::to_string))
            .expect("hdkeypath= field");
        assert!(
            hdkeypath.starts_with(hd_prefix),
            "hdkeypath {hdkeypath} should start with {hd_prefix}"
        );
        // frozen P0-06 surface parses the WIF; ingest turns it into a key.
        let (bytes, compressed) =
            wif_parse(wif, params).expect("WIF parses (frozen rl-primitives surface)");
        let k = acc.ingest(&bytes, compressed).expect("ingest");
        assert_eq!(
            k.address(params).expect("addr"),
            addr,
            "address mismatch for WIF ending {}",
            &wif[wif.len().saturating_sub(4)..]
        );
    }
    assert_eq!(
        acc.addresses(params).expect("list").len(),
        cap.wif_lines.len()
    );
}

#[test]
fn imported_keys_match_every_dumpwallet_line_mainnet() {
    check_wif_lines(
        &load_capture("mainnet_derivation.json"),
        &MAINNET,
        "m/44'/200'/0'/",
    );
}

#[test]
fn imported_keys_match_every_dumpwallet_line_regtest() {
    check_wif_lines(
        &load_capture("regtest_derivation.json"),
        &REGTEST,
        "m/44'/1'/0'/",
    );
}

#[test]
fn ingest_rejects_malformed_scalars() {
    let mut acc = ImportedAccount::new();
    assert!(acc.ingest(&[0u8; 31], true).is_err(), "31 bytes");
    assert!(acc.ingest(&[0u8; 33], true).is_err(), "33 bytes");
    assert!(acc.ingest(&[0u8; 32], true).is_err(), "zero scalar");
    let mut over = [0xffu8; 32];
    over[31] = 0xff;
    assert!(acc.ingest(&over, true).is_err(), "> curve order");
    assert!(acc.is_empty());
}

// ---------------------------------------------------------------------------
// Secrets never reach Debug/Display output
// ---------------------------------------------------------------------------

#[test]
fn no_secret_material_in_debug_output() {
    let cap = load_capture("mainnet_derivation.json");
    let m = Mnemonic::from_words(&cap.mnemonic).expect("mnemonic");
    let kc = Keychain::from_seed(&cap.hdseed, &MAINNET).expect("keychain");
    let (key_bytes, _) =
        wif_parse(cap.wif_lines[0].split(' ').next().expect("wif"), &MAINNET).expect("wif");
    let mut acc = ImportedAccount::new();
    acc.ingest(&key_bytes, true).expect("ingest");

    let rendered = format!("{m} {m:?} {kc:?} {acc:?}");
    // never the words, seed, master xprv, WIF, or key bytes:
    assert!(!rendered.contains(&cap.mnemonic), "mnemonic words leaked");
    assert!(
        !rendered.contains(
            &cap.hdseed[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ),
        "seed leaked"
    );
    assert!(!rendered.contains(&cap.xprv_master), "xprv leaked");
    assert!(!rendered.contains(&cap.wif_lines[0]), "WIF leaked");
    assert!(
        !rendered.contains(&bytes_to_hex(&key_bytes)),
        "key bytes leaked"
    );
    // and the Display surface is the redacted summary:
    assert_eq!(format!("{m}"), "24-word mnemonic (english)");
}

#[test]
fn addresses_round_trip_through_rl_primitives_decode() {
    // the addresses we produce must parse back through the frozen decoder
    // to the same hash160 (guards against display/encode drift).
    let cap = load_capture("mainnet_derivation.json");
    let kc = Keychain::from_seed(&cap.hdseed, &MAINNET).expect("keychain");
    for (i, addr) in &cap.external {
        let decoded = Address::parse(addr, &MAINNET).expect("decode captured address");
        let mine = kc.address(0, false, *i, &MAINNET).expect("our address");
        assert_eq!(decoded.display(&MAINNET), mine, "round trip index {i}");
    }
}
