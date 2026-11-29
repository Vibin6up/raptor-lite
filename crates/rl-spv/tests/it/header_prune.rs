//! Header pruning after a completed scan (P6-A2k — PLAN §4.6).
//!
//! A store based at an older checkpoint extends upward as it syncs (P5-FX-016a
//! gives a restore its space back); this suite proves the other direction:
//! after a scan completes, records below the keep-floor can be dropped while
//! every record verification needs (the 60-header DGW window below the newest
//! checkpoint, ChainLock-pinned heights, wallet-tx blocks) stays — and a crash
//! mid-prune leaves a store that opens.

#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use rl_primitives::block::{BlockHash, BlockHeader};
use rl_primitives::encoding::Encodable;
use rl_spv::store::headers_dat;
use rl_spv::store::{Checkpoint, CheckpointTable, MAINNET as CORE_CPS, Store, U256, prune};

/// Fixture chain height (the tip).
const TIP: u64 = 200;
/// The fixture store's cold base — an older checkpoint the store was restored
/// from (the P5-FX-016a shape).
const BASE: u64 = 40;
/// A checkpoint at the store's base (the restore's anchor).
const CP_OLD: u64 = 40;
/// The newest checkpoint at-or-below the tip.
const CP_NEW: u64 = 150;
/// A ChainLock pin between the base and the target (must survive the prune).
const CL_PIN: u64 = 60;
/// A wallet tx confirmed above the target (its block must survive too).
const WALLET_TX: u64 = 70;
/// The expected prune target: min(CL 60, wallet 70, CP_NEW-60=90) = 60.
const TARGET: u64 = 60;

const POW_LIMIT: u32 = 0x207f_ffff;

// --------------------------------------------------------------- fixtures

/// A deterministic fixture chain: height h is encoded into the nonce,
/// headers link via prev_block, and the hash is derived from the encoded
/// bytes.
fn build_chain(tip: u64) -> Vec<BlockHeader> {
    let mut headers = Vec::with_capacity(tip as usize + 1);
    let mut prev = BlockHash::ZERO;
    for h in 0..=tip {
        let hdr = BlockHeader {
            version: 0x04,
            prev_block: prev,
            merkle_root: BlockHash::ZERO,
            time: 1_700_000_000 + h as u32 * 10,
            bits: POW_LIMIT,
            nonce: h as u32,
        };
        prev = hdr.hash();
        headers.push(hdr);
    }
    headers
}

fn checkpoint(height: u64, header: &BlockHeader) -> Checkpoint {
    Checkpoint {
        height,
        hash: header.hash(),
        nbits: POW_LIMIT,
        time: header.time,
        chainwork: U256::from_limbs([0; 4]),
        merkle_root: header.hash(),
    }
}

fn cps(chain: &[BlockHeader]) -> CheckpointTable {
    let mut rows = vec![checkpoint(CP_OLD, &chain[CP_OLD as usize])];
    rows.push(checkpoint(CP_NEW, &chain[CP_NEW as usize]));
    rows.extend_from_slice(CORE_CPS);
    rows.sort_by_key(|c| c.height);
    CheckpointTable::load(&rows).expect("fixture table validates")
}

fn tmp_dir(tag: &str) -> std::path::PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "rl-spv-header-prune-{}-{}-{tag}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn sidecar_path(dir: &Path) -> std::path::PathBuf {
    dir.join(prune::PRUNE_PENDING_FILE)
}

fn write_sidecar(dir: &Path, old_base: u64, target: u64, records_old: u64) {
    std::fs::write(
        sidecar_path(dir),
        format!("{old_base}\n{target}\n{records_old}\n"),
    )
    .unwrap();
}

/// A store based at [`BASE`] with records `BASE..=TIP`, the fixture
/// checkpoints persisted into its table, and a ChainLock pin at [`CL_PIN`].
fn fixture_store(dir: &Path, chain: &[BlockHeader]) -> Store {
    let mut store = Store::open_cold(dir, BASE).unwrap();
    for hdr in &chain[BASE as usize..=TIP as usize] {
        let h = store.append(hdr).unwrap();
        assert_eq!(h, hdr.nonce as u64, "append writes the next record");
    }
    store
        .persist_checkpoint(checkpoint(CP_OLD, &chain[CP_OLD as usize]))
        .unwrap();
    store
        .persist_checkpoint(checkpoint(CP_NEW, &chain[CP_NEW as usize]))
        .unwrap();
    store
        .db()
        .execute(
            "INSERT INTO chainlocks (block_hash, height, quorum_hash, sig, received_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                chain[CL_PIN as usize].hash().as_bytes().to_vec(),
                CL_PIN as i64,
                vec![0u8; 32],
                vec![0u8; 33],
                1_700_000_000i64,
            ],
        )
        .unwrap();
    store.close().unwrap();
    store
}

/// The raw record bytes of `chain[keep_from..=TIP]` — the tail a prune to
/// `keep_from` must leave in place.
fn tail_bytes(chain: &[BlockHeader], keep_from: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity((TIP - keep_from + 1) as usize * 80);
    for hdr in &chain[keep_from as usize..=TIP as usize] {
        let mut e = rl_primitives::encoding::Encoder::new();
        hdr.encode(&mut e).unwrap();
        let v = e.finish();
        assert_eq!(v.len(), 80);
        out.extend_from_slice(&v);
    }
    out
}

// ------------------------------------------------------------------- tests

/// Card test: the keep-floor is the LOWEST of the checkpoint window, the
/// oldest wallet tx, and any ChainLock pin — and there is no prune target
/// when nothing sits strictly above the base.
#[test]
fn target_policy_table() {
    use prune::PRUNE_WINDOW;
    // Nothing at all: no floors.
    assert_eq!(prune::target(100, 1000, None, None, None), None);
    // Checkpoint floor only: cp 900 -> 840.
    assert_eq!(prune::target(100, 1000, Some(900), None, None), Some(840));
    // Wallet floor lower than the checkpoint window wins.
    assert_eq!(
        prune::target(100, 1000, Some(900), Some(800), None),
        Some(800)
    );
    // A ChainLock pin lower than both wins.
    assert_eq!(
        prune::target(100, 1000, Some(900), Some(800), Some(500)),
        Some(500)
    );
    // Floor at the base: nothing above it to drop.
    assert_eq!(prune::target(100, 1000, Some(160), None, None), None);
    // A checkpoint above the tip clamps to the tip (floor tip-60).
    assert_eq!(
        prune::target(100, 1000, Some(1100), None, None),
        Some(1000 - PRUNE_WINDOW)
    );
    // Only a wallet tx in the tip block: keep just the tip.
    assert_eq!(prune::target(100, 1000, None, Some(1000), None), Some(1000));
}

/// Card test 1 ("what is kept"): a pruned store keeps exactly
/// `[target..=tip]` — the ChainLock pin, the wallet-tx block and the
/// checkpoint window all survive — and the reopened store verifies and
/// accepts a new block.
#[test]
fn prune_keeps_the_verification_floors() {
    let chain = build_chain(TIP);
    let dir = tmp_dir("keep");
    let _store = fixture_store(&dir, &chain);

    let latest_cp = cps(&chain)
        .as_slice()
        .iter()
        .filter(|c| c.height <= TIP)
        .map(|c| c.height)
        .max()
        .unwrap();
    assert_eq!(latest_cp, CP_NEW);
    let target = prune::target(BASE, TIP, Some(latest_cp), Some(WALLET_TX), Some(CL_PIN));
    assert_eq!(target, Some(TARGET), "the CL pin is the lowest floor");

    {
        let store = Store::open(&dir).unwrap();
        let dropped = prune::prune_headers(&store, TARGET).unwrap();
        assert_eq!(dropped, TARGET - BASE, "the records below the floor drop");
    }
    assert!(!sidecar_path(&dir).exists());
    assert!(!dir.join(headers_dat::EXTEND_TMP_FILE).exists());

    let mut store = Store::open(&dir).unwrap();
    assert_eq!(store.dat.base_height(), TARGET, "the store rebases");
    assert_eq!(store.dat.len(), TIP - TARGET + 1, "the tail is kept whole");
    assert_eq!(store.dat.tip_height(), Some(TIP), "the tip is untouched");
    for h in TARGET..=TIP {
        assert_eq!(
            store.dat.read_at(h).unwrap(),
            chain[h as usize],
            "record {h} kept"
        );
    }
    store.check_links().unwrap();
    // The store is still usable after a prune: a new block links on.
    let next = BlockHeader {
        version: 0x04,
        prev_block: chain[TIP as usize].hash(),
        merkle_root: BlockHash::ZERO,
        time: 1_700_000_000 + (TIP + 1) as u32 * 10,
        bits: POW_LIMIT,
        nonce: (TIP + 1) as u32,
    };
    assert_eq!(store.append(&next).unwrap(), TIP + 1);
    drop(store);
}

/// No-op: when the floor does not sit strictly above the base, the store
/// is untouched (no sidecar, no staging, same layout).
#[test]
fn prune_noop_when_nothing_sits_above_the_base() {
    let chain = build_chain(TIP);
    let dir = tmp_dir("noop");
    let _store = fixture_store(&dir, &chain);

    // Floors at/below the base yield no target — nothing to prune.
    assert_eq!(
        prune::target(BASE, TIP, Some(100), Some(BASE), Some(BASE)),
        None
    );
    // A floor at the base prunes zero records and touches nothing.
    let store = Store::open(&dir).unwrap();
    assert_eq!(prune::prune_headers(&store, BASE).unwrap(), 0);
    assert_eq!(store.dat.base_height(), BASE);
    assert_eq!(store.dat.len(), TIP - BASE + 1);
    drop(store);
    // Reopens cleanly; no artifacts.
    let mut store = Store::open(&dir).unwrap();
    store.check_links().unwrap();
    assert!(!sidecar_path(&dir).exists());
    assert!(!dir.join(headers_dat::EXTEND_TMP_FILE).exists());
}

/// A corrupt record in the tail is refused before anything is staged: the
/// store is byte-identical afterwards and reopens at its old base.
#[test]
fn prune_refuses_a_corrupt_tail_and_leaves_no_artifacts() {
    let chain = build_chain(TIP);
    let dir = tmp_dir("corrupt");
    let _store = fixture_store(&dir, &chain);
    let before = std::fs::read(dir.join("headers.dat")).unwrap();

    // Flip one byte inside record 100's prev_block (well inside the tail).
    let mut bytes = before.clone();
    let off = (100 * 80 + 4 + 10) as usize; // record 100, inside prev_block
    bytes[off] ^= 0xFF;
    std::fs::write(dir.join("headers.dat"), &bytes).unwrap();

    let store = Store::open(&dir).unwrap();
    let err = prune::prune_headers(&store, TARGET).unwrap_err();
    assert!(
        matches!(
            err,
            rl_spv::store::StoreError::CorruptRecord { .. }
                | rl_spv::store::StoreError::BrokenLink { .. }
        ),
        "a corrupt tail is a typed error, got {err:?}"
    );
    drop(store);
    // Nothing was staged or renamed: the file is exactly as corrupted.
    assert_eq!(std::fs::read(dir.join("headers.dat")).unwrap(), bytes);
    assert!(!sidecar_path(&dir).exists());
    assert!(!dir.join(headers_dat::EXTEND_TMP_FILE).exists());
    // The store reopens at its old base (recovery of a genuinely corrupt
    // store is not this card's job — the typed error is the contract).
    let store = Store::open(&dir).unwrap();
    assert_eq!(store.dat.base_height(), BASE);
}

/// Crash before the sidecar arms (staging file exists, no sidecar): the
/// stray staging bytes are dropped and the store opens unchanged.
#[test]
fn crash_before_arming_drops_the_stray_staging() {
    let chain = build_chain(TIP);
    let dir = tmp_dir("stale-staging");
    let _store = fixture_store(&dir, &chain);

    std::fs::write(dir.join(prune::PRUNE_TMP_FILE), tail_bytes(&chain, TARGET)).unwrap();

    let store = Store::open(&dir).unwrap();
    assert_eq!(store.dat.base_height(), BASE, "base unchanged");
    assert_eq!(store.dat.len(), TIP - BASE + 1, "full layout kept");
    assert!(
        !dir.join(prune::PRUNE_TMP_FILE).exists(),
        "stray staging dropped"
    );
    drop(store);
}

/// Crash after arming (sidecar + staging exist, the dat is still the old
/// layout): the next open finishes the swap — the store reopens at the
/// target with the verified tail, and no artifacts remain.
#[test]
fn crash_between_arming_and_the_swap_completes_the_prune() {
    let chain = build_chain(TIP);
    let dir = tmp_dir("arm-crash");
    let _store = fixture_store(&dir, &chain);
    let records_old = TIP - BASE + 1;

    std::fs::write(dir.join(prune::PRUNE_TMP_FILE), tail_bytes(&chain, TARGET)).unwrap();
    write_sidecar(&dir, BASE, TARGET, records_old);

    let mut store = Store::open(&dir).unwrap();
    assert_eq!(store.dat.base_height(), TARGET, "the swap completed");
    assert_eq!(store.dat.len(), TIP - TARGET + 1);
    for h in TARGET..=TIP {
        assert_eq!(
            store.dat.read_at(h).unwrap(),
            chain[h as usize],
            "record {h}"
        );
    }
    store.check_links().unwrap();
    assert!(!dir.join(prune::PRUNE_TMP_FILE).exists());
    assert!(!sidecar_path(&dir).exists());
    drop(store);
    // A second open is a plain open (no sidecar left behind).
    let store = Store::open(&dir).unwrap();
    assert_eq!(store.dat.base_height(), TARGET);
}

/// Crash after the rename but before the meta commit (the dat holds the
/// tail, the meta still names the old base, the sidecar is armed): the
/// next open verifies the tail, commits the new base and disarms.
#[test]
fn crash_after_the_rename_recovers_to_the_new_base() {
    let chain = build_chain(TIP);
    let dir = tmp_dir("rename-crash");
    let _store = fixture_store(&dir, &chain);
    let records_old = TIP - BASE + 1;

    // The rename landed: the dat is the tail; the meta commit did not.
    std::fs::write(dir.join("headers.dat"), tail_bytes(&chain, TARGET)).unwrap();
    write_sidecar(&dir, BASE, TARGET, records_old);

    let mut store = Store::open(&dir).unwrap();
    assert_eq!(
        store.dat.base_height(),
        TARGET,
        "meta committed on recovery"
    );
    assert_eq!(store.dat.len(), TIP - TARGET + 1);
    assert!(!sidecar_path(&dir).exists());
    store.check_links().unwrap();
    drop(store);
}

/// Crash after the meta commit but before the sidecar is removed: the
/// sidecar is stale (its old base no longer matches the meta) and is
/// dropped without touching the verified store.
#[test]
fn crash_after_the_meta_commit_drops_the_stale_sidecar() {
    let chain = build_chain(TIP);
    let dir = tmp_dir("meta-crash");
    let _store = fixture_store(&dir, &chain);
    let records_old = TIP - BASE + 1;

    // The rename AND the meta commit landed; only the disarm is missing.
    std::fs::write(dir.join("headers.dat"), tail_bytes(&chain, TARGET)).unwrap();
    let db = rusqlite::Connection::open(dir.join("chain.sqlite")).unwrap();
    db.execute(
        "UPDATE meta SET value = ?1 WHERE key = 'base_height'",
        rusqlite::params![TARGET.to_string()],
    )
    .unwrap();
    drop(db);
    write_sidecar(&dir, BASE, TARGET, records_old);

    let mut store = Store::open(&dir).unwrap();
    assert_eq!(
        store.dat.base_height(),
        TARGET,
        "opened at the committed base"
    );
    assert_eq!(store.dat.len(), TIP - TARGET + 1);
    assert!(!sidecar_path(&dir).exists());
    store.check_links().unwrap();
    drop(store);
}

/// Card test 2 ("a later deeper restore"): after a prune re-based the store,
/// the P5-FX-016a extension path still fetches the records below it — the
/// final dat spans the whole fixture chain again, linked through the pruned
/// base.
#[test]
fn a_later_deeper_restore_reextends_downward() {
    let chain = build_chain(TIP);
    let dir = tmp_dir("reextend");
    let _store = fixture_store(&dir, &chain);

    // Prune to the target (as a completed scan would).
    {
        let store = Store::open(&dir).unwrap();
        let dropped = prune::prune_headers(&store, TARGET).unwrap();
        assert_eq!(dropped, TARGET - BASE);
    }
    // Reopen: the pruned layout the restore extends from.
    let store = Store::open(&dir).unwrap();
    assert_eq!(store.dat.base_height(), TARGET);
    let current = store.dat.raw_records().to_vec();
    assert_eq!(current.len() as u64, (TIP - TARGET + 1) * 80);

    // The restore's fetched prefix `[CP_OLD..TARGET)` — the extension core
    // persists it to the temp file exactly this way.
    headers_dat::append_extension_records(&dir, &chain[CP_OLD as usize..TARGET as usize]).unwrap();
    // Finalize: the temp file's prefix followed by the store's records.
    headers_dat::finish_extension(&dir, store.db(), &current, TARGET - CP_OLD, CP_OLD, &[])
        .unwrap();
    drop(store);

    let mut store = Store::open(&dir).expect("the re-extended store reopens");
    assert_eq!(
        store.dat.base_height(),
        CP_OLD,
        "based at the older checkpoint"
    );
    assert_eq!(store.dat.len(), TIP - CP_OLD + 1, "the whole chain is back");
    for h in CP_OLD..=TIP {
        assert_eq!(
            store.dat.read_at(h).unwrap(),
            chain[h as usize],
            "record {h}"
        );
    }
    // The records fetched below the pruned base link THROUGH it: the record
    // at the old (pruned) base now follows its fetched parent.
    assert_eq!(
        store.dat.read_at(TARGET).unwrap().prev_block,
        store.dat.read_at(TARGET - 1).unwrap().hash(),
        "the chain links through the pruned base"
    );
    drop(store);
}

/// P6-X100 (G2, X82b review item 2): with `base.prune-pending` present and
/// `headers.dat` gone (item 1's data loss), the open must NOT fail every
/// time with an Io error from the missing file: a source that is not found
/// disarms the marker and keeps the base — the header run then reseeds the
/// empty dat (its G1 cold open). Any other read error stays an error.
#[test]
fn a_sidecar_with_a_missing_dat_disarms_and_keeps_the_base() {
    let chain = build_chain(TIP);
    let dir = tmp_dir("sidecar-missing-dat");
    let _store = fixture_store(&dir, &chain);
    let records_old = TIP - BASE + 1;

    // The prune was armed, then the headers file was lost.
    write_sidecar(&dir, BASE, TARGET, records_old);
    std::fs::remove_file(dir.join("headers.dat")).unwrap();

    let store = Store::open(&dir)
        .expect("a missing dat disarms the sidecar instead of erroring every open");
    assert_eq!(store.dat.base_height(), BASE, "the base is preserved");
    assert_eq!(
        store.dat.len(),
        0,
        "the dat reopens empty for the run to reseed"
    );
    assert!(!sidecar_path(&dir).exists(), "the marker is disarmed");
    // The rest of the store is intact: the checkpoint table re-validates on
    // this very open, and a second open is a plain warm open.
    assert!(store.checkpoint_table().get(CP_OLD).is_some());
    drop(store);
    let store = Store::open(&dir).expect("the second open is a plain warm open");
    assert_eq!(store.dat.base_height(), BASE);
    drop(store);
}
