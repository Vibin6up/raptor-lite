//! P6-X63a (the owner, 11-27 14:0x): the verified-Electrum fast path covers
//! every IMPORT source, not only the words. Restore from words already had
//! its proof (`fast_restore_proves_the_coin_without_p2p_headers_from_genesis`
//! in the parent); an import (a WIF, a `dumpwallet` file, an xpub) goes
//! through the same `Core::restore_wallet`, and these tests show the fast
//! path proves and books each one's coins with the same scripted side and
//! fake ElectrumX:
//!
//! - `fast_import_wif_compressed_books_its_coins` and
//!   `fast_import_wif_uncompressed_books_its_coin` — a WIF watches the
//!   address of its own form (P6-G08); both forms are asked and booked.
//! - `fast_import_dump_file_books_loose_keys_and_hd_chains` — a dump with
//!   an HD section and loose keys (compressed and uncompressed): the loose
//!   keys' addresses and both HD chains are asked and booked.
//! - `fast_import_xpub_books_both_chains` — a watch-only xpub: coins on
//!   the receive and the change chain.
//! - `fast_import_wif_falls_back_to_p2p_and_keeps_nothing` — a server whose
//!   history for the imported address carries an entry that does not prove
//!   (`Unproven`) gives the `ElectrumDisagreement` warning and the P2P scan:
//!   the forged tx never reaches the ledger, the real coin lands once, via
//!   the fallback.
//!
//! The successful cases also check what makes the path "fast": the header
//! pass asks for the new-wallet base only (no P2P headers from genesis),
//! the P2P scan never runs, and the resume point is the verified tip.
//!
//! Every key here is a test scalar (ASCII bytes, the dumpwallet vectors'
//! never-fund pattern) or the BIP39 test vector; only the fake pays them.
//! It lives under the parent module so the parent's scripted side, store
//! builders and fake server serve these tests unchanged.

use super::*;

use rl_core::Params;
use rl_core::api::CoreWarning;
use rl_primitives::address::wif_encode;
use rl_wallet::keys::{ImportedAccount, Keychain, Mnemonic, WatchOnly};

/// The WIF of the test scalar `[byte; 32]` in the given form, and the
/// hash160 of the address that form watches (P6-G08: the 33-byte key for a
/// compressed WIF, the 65-byte key for an uncompressed one).
fn wif_and_payee(byte: u8, compressed: bool) -> (String, Hash160, String) {
    let key = [byte; 32];
    let mut acc = ImportedAccount::new();
    acc.ingest(&key, compressed)
        .expect("the test scalar ingests");
    let addr = acc
        .keys()
        .next()
        .expect("one key")
        .address(&Params::MAINNET)
        .expect("the key has an address");
    (
        wif_encode(&key, compressed, &Params::MAINNET),
        p2pkh_of(&addr),
        addr,
    )
}

/// The hash160 of a P2PKH address string.
fn p2pkh_of(addr: &str) -> Hash160 {
    match Address::parse(addr, &Params::MAINNET).expect("a mainnet address") {
        Address::P2pkh(h) => h,
        other => panic!("expected a P2PKH address, got {other:?}"),
    }
}

/// The BIP39 test vector's account xpub (m/44'/200'/0').
fn mnemonic_account_xpub() -> String {
    let m = Mnemonic::from_words(MNEMONIC).expect("the BIP39 vector parses");
    Keychain::from_mnemonic(&m, "", &Params::MAINNET)
        .expect("the keychain derives")
        .xpub_for_account(0)
        .expect("account 0 derives")
        .to_string()
}

/// The P2PKH hash160 at `{chain}/{index}` under the account `xpub`.
fn hd_payee(xpub: &str, internal: bool, index: u32) -> Hash160 {
    let wo = WatchOnly::from_xpub(xpub, 0, &Params::MAINNET).expect("an account xpub");
    p2pkh_of(
        &wo.address(internal, index, &Params::MAINNET)
            .expect("the address derives"),
    )
}

/// [`weave_headers`] for several coins: a hash-consistent chain
/// `from..=TIP` that follows the canonical synthetic chain, except that
/// each coin's block holds `[filler, coin]` (the coin at pos 1), so the
/// fake server's single-sibling branch folds to its stored merkle root.
/// With no coins it IS the canonical chain.
fn weave_coins(from: u64, coins: &[(RawTx, u64)], hashes: &[BlockHash]) -> Vec<BlockHeader> {
    let filler = filler_tx().txid();
    let at: BTreeMap<u64, Hash256> = coins.iter().map(|(tx, h)| (*h, tx.txid())).collect();
    assert_eq!(at.len(), coins.len(), "one coin per block");
    let mut v = Vec::with_capacity((TIP - from + 1) as usize);
    let mut prev = hashes[(from - COVER) as usize];
    for h in from..=TIP {
        let bh = match at.get(&h) {
            Some(txid) => BlockHeader {
                version: 4,
                prev_block: prev,
                merkle_root: merkle_root(&[filler, *txid]),
                time: time_at(h),
                bits: 0x2000_1fff,
                nonce: (h % 0x100_000_000) as u32,
            },
            None => synth_header(prev, h),
        };
        prev = bh.hash();
        v.push(bh);
    }
    v
}

/// The fake's tables for several woven coins (each through the parent's
/// [`tables_for_coin`], which self-checks its branch against the block).
fn tables_for_coins(coins: &[(RawTx, Hash160, u64)], headers: &[BlockHeader], from: u64) -> Tables {
    let mut t = Tables::default();
    for (coin, payee, h) in coins {
        let one = tables_for_coin(coin, payee, *h, headers, from);
        for (sh, rows) in one.histories {
            t.histories.entry(sh).or_default().extend(rows);
        }
        t.raw.extend(one.raw);
        t.merkle.extend(one.merkle);
    }
    t
}

/// The parent's scripted side with nothing to extend: it delivers `coin`
/// only if the P2P scan runs (`None`: it delivers nothing).
fn scripted_side(
    chain_dir: &Path,
    tip_hash: BlockHash,
    coin: Option<(RawTx, u64)>,
    extended: Option<PathBuf>,
) -> Arc<RestoreSide> {
    Arc::new(RestoreSide {
        chain_dir: chain_dir.to_path_buf(),
        extended,
        extend_ok: Arc::new(AtomicBool::new(true)),
        pending_cover: Mutex::new(None),
        cover_requests: Mutex::new(Vec::new()),
        scan_starts: Mutex::new(Vec::new()),
        warnings: Mutex::new(Vec::new()),
        coin,
        coin_emitted: AtomicBool::new(false),
        step2_db: Mutex::new(None),
        handed: Mutex::new(WatchSet::default()),
        tip_hash,
    })
}

/// Every Electrum warning the bus carried so far.
fn electrum_disagreements(rx: &mut tokio::sync::broadcast::Receiver<Event>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::Warning(CoreWarning::ElectrumDisagreement(m)) = ev {
            out.push(m);
        }
    }
    out
}

/// One fresh full-history import (`birthday: None`) of `source` with
/// Electrum on: the fake serves one coin per payee (woven into the store's
/// own blocks, above the new-wallet base), the startup runs once, and the
/// fast path must have proven and booked every coin without the P2P scan.
fn fast_import_books_every_coin(tag: &str, source: RestoreSource, payees: &[Hash160]) {
    let dir = data_dir(tag);
    let chain_dir = dir.join("main");
    let base = new_wallet_base();
    assert_eq!(
        base, OLD_BASE,
        "constant drift — recompute the scenario heights"
    );
    let hashes = chain_hashes();
    // One coin per payee, each in its own block between the base and the
    // tip (distinct tags keep the txids distinct).
    let coins: Vec<(RawTx, Hash160, u64)> = payees
        .iter()
        .enumerate()
        .map(|(i, p)| (pay_tx(p, 0x10 + i as u8), *p, base + 10 + 7 * i as u64))
        .collect();
    assert!(
        coins.iter().all(|(_, _, h)| *h < TIP),
        "coins below the tip"
    );
    let woven: Vec<(RawTx, u64)> = coins.iter().map(|(t, _, h)| (t.clone(), *h)).collect();
    let headers = weave_coins(base, &woven, &hashes);
    build_weave_store(&chain_dir, base, &headers);

    let fake = FakeElectrum::start();
    *fake.state.lock().unwrap() = FakeState {
        server_tip: TIP,
        server_tip_header_hex: header_hex(&headers[(TIP - base) as usize]),
        tables: tables_for_coins(&coins, &headers, base),
    };
    let core = core_with_electrum(&dir, &fake.server);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: tag.into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source,
        birthday: None,
    }))
    .expect("the import lands");
    assert_eq!(
        wallet_setting(&dir, tag, "scan_from"),
        Some("1".to_string()),
        "an import scans full history"
    );
    assert_eq!(wallet_setting(&dir, tag, "scanned_height"), None);

    let side = scripted_side(
        &chain_dir,
        headers[(TIP - base) as usize].hash(),
        None,
        None,
    );
    set_spv_side(side.clone()).expect("spv side wires");
    let mut events = core.subscribe();

    spv_startup().expect("startup: the fast path proves the import's coins");

    let snap = core.snapshot();
    assert_eq!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    assert_eq!(snap.sync.uncovered_below, None, "{snap:?}");
    assert_eq!(
        electrum_disagreements(&mut events),
        Vec::<String>::new(),
        "the fast path must not have fallen back"
    );
    // Fast: the header pass asked for the new-wallet base only (no P2P
    // headers from genesis), and the P2P scan never ran.
    assert_eq!(*side.cover_requests.lock().unwrap(), vec![base]);
    assert!(
        side.scan_starts.lock().unwrap().is_empty(),
        "the P2P scan must not run behind a successful fast import"
    );
    let calls = fake.calls();
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    for (coin, payee, h) in &coins {
        let sh = sh_of(payee);
        assert!(
            calls
                .iter()
                .any(|c| c == &format!("blockchain.scripthash.get_history {sh}")),
            "the fast path must ask the server for {payee:?}'s history"
        );
        let row = hist
            .iter()
            .find(|t| t.txid == coin.txid())
            .unwrap_or_else(|| panic!("the proven coin at {h} is booked: {hist:?}"));
        assert_eq!(row.height, Some(*h as u32));
        assert_eq!(row.net_sats, COIN_SATS as i64);
    }
    assert_eq!(hist.len(), coins.len(), "nothing else is booked: {hist:?}");
    assert_eq!(
        wallet_setting(&dir, tag, "scanned_height"),
        Some(TIP.to_string()),
        "the resume point is the verified tip"
    );

    core.stop();
}

#[test]
fn fast_import_wif_compressed_books_its_coins() {
    let (wif, payee, _) = wif_and_payee(0x42, true);
    // Two coins on the one address: the whole history is asked and kept.
    fast_import_books_every_coin("fi-wif-c", RestoreSource::Wif(wif), &[payee, payee]);
}

#[test]
fn fast_import_wif_uncompressed_books_its_coin() {
    let (wif, payee, _) = wif_and_payee(0x43, false);
    fast_import_books_every_coin("fi-wif-u", RestoreSource::Wif(wif), &[payee]);
}

#[test]
fn fast_import_dump_file_books_loose_keys_and_hd_chains() {
    let dir = data_dir("fi-dump-src");
    let loose: Vec<(String, Hash160, String)> = vec![
        wif_and_payee(0x44, true),
        wif_and_payee(0x45, false),
        wif_and_payee(0x46, true),
    ];
    let xpub = mnemonic_account_xpub();
    // The HD section is the BIP39 vector's (the seed, master keys and
    // counters as Core writes them — `test-vectors/dumpwallet/hd_counter.txt`
    // carries the same lines); the loose keys are stamped 2021, older than
    // any stored header, so the derived birthday leaves the scan at full
    // history.
    let mut dump = String::from(
        "# Wallet dump created by Raptoreum Core v2.0.04.01-unk\n\
         # * Created on 2026-10-29T16:15:19Z\n\
         # * Best block at time of backup was 0 (b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0),\n\
         #   mined on 2021-02-26T20:00:00Z\n\
         \n",
    );
    dump.push_str(&format!(
        "# mnemonic: {MNEMONIC}\n# mnemonic passphrase: \n\n"
    ));
    dump.push_str(
        "# HD seed: 5eb00bbddcf069084889a8ab9155568165f5c453ccb85e70811aaed6f6da5fc19a5ac40b389cd370d086206dec8aa6c43daea6690f20ad3d8d48b2d2ce9e38e4\n\
         \n\
         # extended private masterkey: xprv9s21ZrQH143K3GJpoapnV8SFfukcVBSfeCficPSGfubmSFDxo1kuHnLisriDvSnRRuL2Qrg5ggqHKNVpxR86QEC8w35uxmGoggxtQTPvfUu\n\
         # extended public masterkey: xpub661MyMwAqRbcFkPHucMnrGNzDwb6teAX1RbKQmqtEF8kK3Z7LZ59qafCjB9eCRLiTVG3uxBxgKvRgbubRhqSKXnGGb1aoaqLrpMBDrVxga8\n\
         \n\
         # external chain counter: 3\n\
         # internal chain counter: 1\n\
         \n",
    );
    for (i, (wif, _, addr)) in loose.iter().enumerate() {
        dump.push_str(&format!(
            "{wif} 2021-03-01T00:00:00Z label=loose-{i} # addr={addr}\n"
        ));
    }
    dump.push_str("\n# End of dump\n");
    let dump_path = dir.join("dump.txt");
    fs::write(&dump_path, dump).expect("the dump is written");

    let mut payees: Vec<Hash160> = loose.iter().map(|(_, h, _)| *h).collect();
    payees.push(hd_payee(&xpub, false, 2)); // receive chain, inside the counter
    payees.push(hd_payee(&xpub, true, 0)); // change chain
    fast_import_books_every_coin("fi-dump", RestoreSource::DumpFile(dump_path), &payees);
}

#[test]
fn fast_import_xpub_books_both_chains() {
    let xpub = mnemonic_account_xpub();
    let payees = [
        hd_payee(&xpub, false, 0),
        hd_payee(&xpub, false, 4),
        hd_payee(&xpub, true, 1),
    ];
    fast_import_books_every_coin("fi-xpub", RestoreSource::Xpub(xpub), &payees);
}

#[test]
fn fast_import_wif_falls_back_to_p2p_and_keeps_nothing() {
    let dir = data_dir("fi-fallback");
    let chain_dir = dir.join("main");
    let base = new_wallet_base();
    assert_eq!(
        base, OLD_BASE,
        "constant drift — recompute the scenario heights"
    );
    let hashes = chain_hashes();
    // The canonical chain: no block holds the forged tx.
    let headers = weave_coins(base, &[], &hashes);
    build_weave_store(&chain_dir, base, &headers);
    // What the live side's background header passes land while the gate
    // refuses the fallback's uncovered start: the store extended down to
    // the genesis cover (as the parent's disagreement scenario).
    let recovery = dir.join("recovery");
    build_genesis_store(&recovery);

    let (wif, payee, _) = wif_and_payee(0x47, true);
    let real = pay_tx(&payee, 0x21);
    let forged = pay_tx(&payee, 0x66);
    // The server agrees on the tip, then claims the forged payment at
    // COIN_H2 with a branch that cannot fold to that block's merkle root.
    let fdisp = forged.txid().to_display_hex();
    let mut tables = Tables::default();
    tables
        .histories
        .insert(sh_of(&payee), vec![(fdisp.clone(), COIN_H2 as i64)]);
    tables.raw.insert(fdisp.clone(), tx_raw_hex(&forged));
    tables.merkle.insert(
        fdisp,
        (COIN_H2, 1, vec![filler_tx().txid().to_display_hex()]),
    );
    let fake = FakeElectrum::start();
    *fake.state.lock().unwrap() = FakeState {
        server_tip: TIP,
        server_tip_header_hex: header_hex(&headers[(TIP - base) as usize]),
        tables,
    };

    let core = core_with_electrum(&dir, &fake.server);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime builds");
    rt.block_on(core.restore_wallet(RestoreWallet {
        name: "fi-fallback".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        source: RestoreSource::Wif(wif),
        birthday: None,
    }))
    .expect("the import lands");

    // The P2P side holds the REAL payment at the same height.
    let side = scripted_side(
        &chain_dir,
        headers[(TIP - base) as usize].hash(),
        Some((real.clone(), COIN_H2)),
        Some(recovery),
    );
    set_spv_side(side.clone()).expect("spv side wires");
    let mut events = core.subscribe();

    // Round 1: the exchange reaches the history (the tip agreed), the
    // forged entry does not prove, and the scan falls back to P2P — whose
    // full-history start the store does not cover yet.
    let err = spv_startup().expect_err("the uncovered fallback start fails the startup");
    assert!(
        err.to_string().contains("below the stored headers"),
        "typed refusal, got: {err}"
    );
    let warned = electrum_disagreements(&mut events);
    assert_eq!(warned.len(), 1, "one ElectrumDisagreement: {warned:?}");
    assert!(
        fake.calls()
            .iter()
            .any(|c| c == &format!("blockchain.scripthash.get_history {}", sh_of(&payee))),
        "the fast path asked for the imported address's history"
    );
    assert_eq!(*side.cover_requests.lock().unwrap(), vec![base, 0]);
    assert!(side.scan_starts.lock().unwrap().is_empty());
    assert_eq!(wallet_setting(&dir, "fi-fallback", "scanned_height"), None);
    let asked = fake.calls().len();

    // A background header pass extends the store down to genesis; the
    // retry runs the P2P scan from height 1 and books the real coin.
    side.headers()
        .expect("the background header pass extends down");
    assert_eq!(side.store_base(), 0, "the extension reached genesis");
    spv_startup().expect("startup: covered — the P2P fallback scans from genesis");
    let snap = core.snapshot();
    assert_eq!(snap.sync.phase, SyncPhase::SteadyState, "{snap:?}");
    let starts = side.scan_starts.lock().unwrap().clone();
    assert!(
        !starts.is_empty() && starts.iter().all(|s| *s == 1),
        "the fallback scans from height 1, got {starts:?}"
    );
    assert_eq!(
        fake.calls().len(),
        asked,
        "one exchange per process: the retry does not ask the server again"
    );
    let hist = rt.block_on(core.history(HistoryQuery::default()));
    assert!(
        hist.iter().all(|t| t.txid != forged.txid()),
        "nothing the server said is kept: {hist:?}"
    );
    let rows: Vec<_> = hist.iter().filter(|t| t.txid == real.txid()).collect();
    assert_eq!(rows.len(), 1, "the real coin lands once: {hist:?}");
    assert_eq!(rows[0].height, Some(COIN_H2 as u32));
    assert_eq!(rows[0].net_sats, COIN_SATS as i64);
    assert_eq!(
        wallet_setting(&dir, "fi-fallback", "scanned_height"),
        Some(TIP.to_string())
    );

    core.stop();
}
