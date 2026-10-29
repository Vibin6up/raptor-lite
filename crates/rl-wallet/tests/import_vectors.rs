//! P2-B3 import-vector tests: every file in `test-vectors/dumpwallet/`
//! parses to exactly the line-type table the oracle (Raptoreum Core
//! 458a069 `dumpwallet`) produced, and imports with the expected
//! birthday / labels / scan ranges.
//!
//! Each vector also gets a hand-corrupted copy that must fail with a
//! typed error carrying the corrupted line number (never a panic).
//!
//! The vectors are mainnet-mode test wallets — see the README in the
//! vectors dir; the addresses are never funded.

use std::path::Path;

use rl_wallet::import::{
    AddressLabel, DumpCounters, ImportError, KeyMarker, LineKind, birthday_from_times, decode_wif,
    import_dump, import_wif, import_wif_on_date, parse_dumpwallet, parse_iso8601,
};

/// Workspace-root vectors dir (same convention as `keys_vectors.rs`).
const VECTORS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../test-vectors/dumpwallet");

fn read(name: &str) -> Vec<u8> {
    let p = Path::new(VECTORS).join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
}

/// Flip the last base58-looking character of the WIF token on `line_no`
/// (1-based), breaking the base58check checksum.
fn corrupt_wif_line(data: &[u8], line_no: usize) -> Vec<u8> {
    let mut lines: Vec<Vec<u8>> = data.split(|&b| b == b'\n').map(|l| l.to_vec()).collect();
    let Some(line) = lines.get_mut(line_no - 1) else {
        panic!("line {line_no} not present");
    };
    // the WIF is the first token; flip its last character
    let tok_end = line.iter().position(|&b| b == b' ').unwrap_or(line.len());
    let Some(pos) = (0..tok_end)
        .rev()
        .find(|&i| line[i].is_ascii_alphanumeric())
    else {
        panic!("WIF token not found on line {line_no}");
    };
    line[pos] = if line[pos] == b'2' { b'3' } else { b'2' };
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(l);
    }
    out
}

// ---------------------------------------------------------------------------
// hd_passphrase.txt — HD wallet, published 24-word mnemonic + passphrase.
// HD top-up creates 1000 external + 1000 internal keys on load; the
// generator then consumes 2 external (getnewaddress) and 1 internal
// (getrawchangeaddress), leaving counters 1002/1001. Two more keys are
// imported ("old key 2020" WIF and deterministic key K from the spendable
// P2SH import — its redeem lands in mapScripts via AddCScript and is the
// single script line). Key lines = 1002 + 1001 HD chain keys + 2 imported =
// 2005; the exact totals are pinned to the frozen vector file.
// ---------------------------------------------------------------------------
#[test]
fn hd_passphrase_line_table() {
    let f = parse_dumpwallet(&read("hd_passphrase.txt")).unwrap();
    let c = &f.line_counts;
    assert_eq!(c.count(LineKind::HeaderVersion), 1);
    assert_eq!(c.count(LineKind::HeaderCreatedOn), 1);
    assert_eq!(c.count(LineKind::HeaderBestBlock), 1);
    assert_eq!(c.count(LineKind::HeaderMinedOn), 1);
    assert_eq!(c.count(LineKind::Mnemonic), 1);
    assert_eq!(c.count(LineKind::MnemonicPassphrase), 1);
    assert_eq!(c.count(LineKind::HdSeed), 1);
    assert_eq!(c.count(LineKind::XprvMaster), 1);
    assert_eq!(c.count(LineKind::XpubMaster), 1);
    assert_eq!(c.count(LineKind::ExternalCounter), 1);
    assert_eq!(c.count(LineKind::InternalCounter), 1);
    assert_eq!(c.count(LineKind::AccountMissing), 0);
    assert_eq!(
        c.count(LineKind::Key),
        2005,
        "pool remainder + 4 consumed + 2 imported"
    );
    assert_eq!(c.count(LineKind::Script), 1);
    assert_eq!(c.count(LineKind::EndOfDump), 1);

    // header sanity: the cached oracle binary reports v2.0.04.01-unk (its
    // build does not embed the git describe of the 458a069 source checkout)
    assert!(
        f.header.version.contains("v2.0.04.01"),
        "unexpected build string: {}",
        f.header.version
    );
    assert_eq!(f.header.best_block_height, 0);

    // HD section: exact published mnemonic + passphrase, 512-bit seed,
    // master keys present, accounts = [(2,2)]
    let hd = f.hd.as_ref().unwrap();
    assert_eq!(
        hd.mnemonic.words(),
        "letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd \
         amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic bless"
    );
    assert_eq!(hd.passphrase, "p2b3 vector passphrase");
    assert_eq!(hd.seed.len(), 64);
    assert!(hd.xprv.starts_with("xprv"));
    assert!(hd.xpub.starts_with("xpub"));
    assert_eq!(
        hd.accounts,
        vec![DumpCounters {
            external: 1002,
            internal: 1001
        }]
    );
    assert!(hd.missing_accounts.is_empty());

    // WIF_A carries its label; K carries none — importmulti binds K's label to
    // the P2SH destination (which the dump never prints), so K's line falls
    // through to the `change=1` marker (not in keypool). Every pool and
    // consumed HD key carries an hdkeypath (the fork keeps origin paths).
    let wifa = f
        .keys
        .iter()
        .find(|k| k.label.as_deref() == Some("old key 2020"))
        .unwrap_or_else(|| panic!("imported WIF with label \"old key 2020\""));
    assert!(wifa.hd_keypath.is_none(), "imported WIF is not HD-derived");
    let k = f
        .keys
        .iter()
        .find(|k| k.address == "RBBUFSZ8ZL1n7RSQmgxsqUeSJJQbPAAGND")
        .unwrap_or_else(|| panic!("imported key K line"));
    assert!(
        k.label.is_none(),
        "K's label binds to the P2SH destination, not its key line"
    );
    assert!(
        matches!(k.marker, KeyMarker::Change),
        "K line must be change=1"
    );
    assert!(k.hd_keypath.is_none(), "imported WIF is not HD-derived");
    let with_path = f.keys.iter().filter(|k| k.hd_keypath.is_some()).count();
    assert_eq!(with_path, 2003);

    // the script line: the REDEEM script (76a914<hash160(K)>88ac) of the
    // spendable P2SH import, stored in mapScripts because the import is
    // spendable (the redeem key K is provided): ImportScripts() ->
    // AddCScriptWithDB. DumpWallet lists only mapScripts (GetCScripts never
    // reads setWatchOnly); a no-key import would be watch-only and invisible.
    // `# addr=` is EncodeDestination(CScriptID(redeem)) = the P2SH wrapper
    // (prefix 0x10), NOT the redeem key's P2PKH. AddCScriptWithDB never writes
    // m_script_metadata, so the time token is the literal "0" -> None. K is
    // deterministic (private key b"B"*32, COMPRESSED WIF — the redeem hashes
    // the compressed pubkey), verified against libsecp256k1;
    // H160_K = 14db4138…85b2 — the FORK's hash160 (Raptoreum Core ships a
    // modified RIPEMD-160; the textbook digest of the same input differs).
    let s = &f.scripts[0];
    assert_eq!(
        s.script.as_slice(),
        &[
            0x76, 0xa9, 0x14, 0x14, 0xdb, 0x41, 0x38, 0xd5, 0x6a, 0x2e, 0xcf, 0xb1, 0x08, 0x81,
            0xa9, 0xbe, 0x39, 0x4d, 0x9f, 0x32, 0x19, 0x85, 0xb2, 0x88, 0xac
        ]
    );
    assert_eq!(s.time, None);
    // `# addr=` is the P2SH wrapper of the redeem script (prefix 0x10)
    assert_eq!(s.address, "7VgLqjJkjeWxPMJ8orUj7ZG1ZrqpreLLDj");
}

#[test]
fn hd_passphrase_import() {
    use rl_primitives::network::Params;
    let params = &Params::MAINNET;
    let r = import_dump(&read("hd_passphrase.txt"), params).unwrap();

    // birthday = earliest key creation time (both imported keys carry
    // 1700000000) minus 1 day
    assert_eq!(r.birthday, Some(1700000000 - 86400));

    // two truly imported keys (WIF_A + K); WIF_A's label rides in the result.
    // K's label ("p2sh script") binds to the P2SH destination in the wallet's
    // address book, which dumpwallet never prints, so it is not in the file.
    assert_eq!(r.imported.len(), 2);
    let addrs = r.imported.addresses(params).unwrap();
    assert_eq!(addrs.len(), 2);
    for addr in [
        "RDkgZRTecnsefMmLgxu3ZZhEUmDRfGmyGb",
        "RBBUFSZ8ZL1n7RSQmgxsqUeSJJQbPAAGND",
    ] {
        assert!(addrs.iter().any(|a| a == addr), "missing {addr}");
    }
    assert_eq!(
        r.labels.len(),
        1,
        "only WIF_A's label is visible in the dump"
    );
    assert!(
        r.labels.iter().any(|AddressLabel { address, label }| {
            address == "RDkgZRTecnsefMmLgxu3ZZhEUmDRfGmyGb" && label == "old key 2020"
        }),
        "missing WIF_A label"
    );

    // scan range = the counters from the dump
    assert_eq!(
        r.scan_ranges,
        vec![DumpCounters {
            external: 1002,
            internal: 1001
        }]
    );

    // HD material carried through; script carried through for B4-1
    assert!(r.hd.is_some());
    assert_eq!(r.scripts.len(), 1);
}

#[test]
fn hd_passphrase_corruption_is_typed() {
    let data = read("hd_passphrase.txt");
    // corrupt the first pool WIF line → base58check fails → typed error at
    // exactly that line
    let f = parse_dumpwallet(&data).unwrap();
    let line = f.keys[0].line;
    let corrupted = corrupt_wif_line(&data, line);
    let err = parse_dumpwallet(&corrupted).unwrap_err();
    assert!(
        matches!(err, ImportError::Wif { line: l, .. } if l == line),
        "expected Wif at line {line}, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// legacy_wif.txt — non-HD wallet (usehd=0, keypool=0): no HD block at all;
// the two imported WIF lines (importmulti timestamps 1600000000 /
// 1600086400, labels "legacy import" / "second legacy" — importmulti gives
// deterministic times; importprivkey would stamp nTime=1) plus the single
// keypool key TopUpKeyPool forces even at keypool=0.
// ---------------------------------------------------------------------------
#[test]
fn legacy_wif_line_table() {
    let f = parse_dumpwallet(&read("legacy_wif.txt")).unwrap();
    let c = &f.line_counts;
    assert_eq!(c.count(LineKind::HeaderVersion), 1);
    assert_eq!(c.count(LineKind::HeaderCreatedOn), 1);
    assert_eq!(c.count(LineKind::HeaderBestBlock), 1);
    assert_eq!(c.count(LineKind::HeaderMinedOn), 1);
    assert_eq!(c.count(LineKind::Mnemonic), 0);
    assert_eq!(c.count(LineKind::MnemonicPassphrase), 0);
    assert_eq!(c.count(LineKind::HdSeed), 0);
    assert_eq!(c.count(LineKind::XprvMaster), 0);
    assert_eq!(c.count(LineKind::XpubMaster), 0);
    assert_eq!(c.count(LineKind::ExternalCounter), 0);
    assert_eq!(c.count(LineKind::InternalCounter), 0);
    assert_eq!(c.count(LineKind::AccountMissing), 0);
    assert_eq!(
        c.count(LineKind::Key),
        3,
        "2 imported WIFs + 1 forced keypool key"
    );
    assert_eq!(c.count(LineKind::Script), 0);
    assert_eq!(c.count(LineKind::EndOfDump), 1);
    assert!(f.hd.is_none(), "usehd=0 wallet has no HD section");

    let labels: Vec<&str> = f
        .keys
        .iter()
        .map(|k| k.label.as_deref().unwrap_or(""))
        .collect();
    // time-sorted: the two 2020 imports first, then the 2026 keypool key
    assert_eq!(labels, vec!["legacy import", "second legacy", ""]);
    assert!(
        f.keys.iter().all(|k| k.hd_keypath.is_none()),
        "legacy wallet keys have no hdkeypath"
    );
}

#[test]
fn legacy_wif_import_birthday_is_min_minus_day() {
    use rl_primitives::network::Params;
    let params = &Params::MAINNET;
    let data = read("legacy_wif.txt");
    let f = parse_dumpwallet(&data).unwrap();
    let min_time = f.keys.iter().map(|k| k.time).min().unwrap();
    let r = import_dump(&data, params).unwrap();
    assert_eq!(r.birthday, Some(min_time.saturating_sub(86400)));
    assert_eq!(
        r.imported.len(),
        3,
        "2 imported WIFs + the 1 forced keypool key (no hdkeypath → ingested)"
    );
    assert!(r.hd.is_none());
    assert!(r.scan_ranges.is_empty(), "non-HD: no scan ranges");
}

#[test]
fn legacy_wif_corruption_is_typed() {
    let data = read("legacy_wif.txt");
    let f = parse_dumpwallet(&data).unwrap();
    let line = f.keys[0].line;
    let corrupted = corrupt_wif_line(&data, line);
    let err = parse_dumpwallet(&corrupted).unwrap_err();
    assert!(
        matches!(err, ImportError::Wif { line: l, .. } if l == line),
        "expected Wif at line {line}, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// hd_counter.txt — HD wallet, 12-word canonical mnemonic, no passphrase
// (the `# mnemonic passphrase:` line is still emitted, with an empty value).
// HD top-up creates 1000 external + 1000 internal keys on load; the
// generator then consumes 3 external (getnewaddress) and 1 internal
// (getrawchangeaddress), leaving counters 1003/1001. Key lines = 1003 + 1001
// = 2004 (no imported keys).
// ---------------------------------------------------------------------------
#[test]
fn hd_counter_line_table() {
    let f = parse_dumpwallet(&read("hd_counter.txt")).unwrap();
    let c = &f.line_counts;
    assert_eq!(c.count(LineKind::HeaderVersion), 1);
    assert_eq!(c.count(LineKind::HeaderCreatedOn), 1);
    assert_eq!(c.count(LineKind::HeaderBestBlock), 1);
    assert_eq!(c.count(LineKind::HeaderMinedOn), 1);
    assert_eq!(c.count(LineKind::Mnemonic), 1);
    assert_eq!(
        c.count(LineKind::MnemonicPassphrase),
        1,
        "line present, empty value"
    );
    assert_eq!(c.count(LineKind::HdSeed), 1);
    assert_eq!(c.count(LineKind::XprvMaster), 1);
    assert_eq!(c.count(LineKind::XpubMaster), 1);
    assert_eq!(c.count(LineKind::ExternalCounter), 1);
    assert_eq!(c.count(LineKind::InternalCounter), 1);
    assert_eq!(c.count(LineKind::AccountMissing), 0);
    assert_eq!(
        c.count(LineKind::Key),
        2004,
        "pool remainder + 4 consumed keys"
    );
    assert_eq!(c.count(LineKind::Script), 0);
    assert_eq!(c.count(LineKind::EndOfDump), 1);

    let hd = f.hd.as_ref().unwrap();
    assert_eq!(
        hd.mnemonic.words(),
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
    );
    assert_eq!(hd.passphrase, "");
    assert_eq!(hd.seed.len(), 64);
    assert_eq!(
        hd.accounts,
        vec![DumpCounters {
            external: 1003,
            internal: 1001
        }]
    );
}

#[test]
fn hd_counter_scan_range() {
    use rl_primitives::network::Params;
    let r = import_dump(&read("hd_counter.txt"), &Params::MAINNET).unwrap();
    assert_eq!(
        r.scan_ranges,
        vec![DumpCounters {
            external: 1003,
            internal: 1001
        }]
    );
    assert!(r.hd.is_some());
    assert!(
        r.imported.is_empty(),
        "pool keys are HD-derived, not imported"
    );
}

#[test]
fn hd_counter_corruption_is_typed() {
    let data = read("hd_counter.txt");
    let f = parse_dumpwallet(&data).unwrap();
    let line = f.keys[0].line;
    let corrupted = corrupt_wif_line(&data, line);
    let err = parse_dumpwallet(&corrupted).unwrap_err();
    assert!(
        matches!(err, ImportError::Wif { line: l, .. } if l == line),
        "expected Wif at line {line}, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// Standalone WIF path against a real WIF from the vectors (the imported
// "old key 2020" line of hd_passphrase.txt).
// ---------------------------------------------------------------------------
#[test]
fn standalone_wif_matches_dump_line() {
    use rl_primitives::network::Params;
    let params = &Params::MAINNET;
    let f = parse_dumpwallet(&read("hd_passphrase.txt")).unwrap();
    let imported = f
        .keys
        .iter()
        .find(|k| k.label.as_deref() == Some("old key 2020"))
        .unwrap()
        .clone();

    // decode: 32 key bytes + compression flag
    let (key, compressed) = decode_wif(&imported.wif, params).unwrap();
    assert_eq!(key.len(), 32);

    // standalone import (no user date → birthday from … nothing: None until
    // B4-1 combines it with the dump's timestamps; the key itself lands in
    // the pseudo-account with the same address as the dump line)
    let imp = import_wif(&imported.wif, params, None, None).unwrap();
    assert_eq!(imp.address, imported.address);
    assert_eq!(imp.compressed, compressed);
    assert_eq!(imp.account.len(), 1);

    // user-given date drives the birthday (user date − 1 day)
    let t = parse_iso8601("2020-01-15T00:00:00Z").unwrap();
    let imp2 = import_wif_on_date(&imported.wif, "2020-01-15T00:00:00Z", params, None).unwrap();
    assert_eq!(imp2.birthday, Some(t.saturating_sub(86400)));

    // single-WIF birthday rule: its timestamp − 1 day
    assert_eq!(
        birthday_from_times(&[imported.time]),
        Some(imported.time.saturating_sub(86400))
    );
}

/// The README must carry the "never fund these" line (card requirement).
#[test]
fn readme_carries_never_fund_warning() {
    let readme = std::fs::read_to_string(Path::new(VECTORS).join("README.md")).unwrap();
    assert!(
        readme.to_lowercase().contains("never fund"),
        "README missing never-fund warning"
    );
}
