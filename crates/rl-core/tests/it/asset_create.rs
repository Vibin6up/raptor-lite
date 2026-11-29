//! P6-AS4 (asset-create spec, card A4): `Core::draft_asset_create`'s
//! refusals and draft shape, without a network.
//!
//! Every refusal is one of the spec's sentences (section 4): the form
//! checks of 1.4 first, then a watch-only wallet (S-R6), then the spork-22
//! fee gate (S-R1 no row, S-R2 switched off; S-R3 is the gate's unit test
//! in `rl-core/src/asset_issue.rs`, the spork byte cannot express 256),
//! then the coins (S-R5). A fee that changes between the draft and the
//! confirm is S-R4; S-R7 (the owner-key check) is unit-tested beside the
//! check. The confirm runs through a stand-in broadcaster (the reviewed
//! create goes out; a refusal comes back as S-E1/S-E2/S-E6). A regtest
//! create is A6's job.
//!
//! `Core` keeps one process-wide runtime slot, so every test takes the
//! module lock and stops its core.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rl_core::api::{
    AssetCreateDraft, AssetCreateRequest, Core, CoreConfig, CoreError, CreateWallet, OwnerChoice,
    RestoreSource, RestoreWallet, SecretString, TargetChoice,
};
use rl_core::broadcast::Broadcaster;
use rl_core::spv::{
    ClPhase, HeaderPhase, MempoolPhase, REBROADCAST_SECS, ScanPhase, SpvError, SpvEvent, SpvSide,
    spv_own_tracked, spv_rebroadcast_if_due, spv_register_own,
};
use rl_core::{Address, Chain, Params};
use rl_primitives::asset_tx::NewAssetTx;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_spv::bloom::policy::WatchSet;
use rl_wallet::keys::{Keychain, Mnemonic};
use rl_wallet::ledger::{Ledger, LedgerEvent};
use rusqlite::Connection;

use crate::core_guard::CoreOnly;

pub(crate) const PASSWORD: &str = "Kp4!zW9#mQ2x";
pub(crate) const COIN: u64 = 100_000_000;
/// Spork 22 at 0x6464: futures 100 RTM, asset 100 RTM (regtest today).
pub(crate) const SPORK_100: i64 = 25_700;
/// Spork 22 at 0x6564: the asset byte is 101 RTM.
pub(crate) const SPORK_101: i64 = 25_956;
/// Core's OFF value (src/spork.h:80): a future timestamp, so inactive.
pub(crate) const SPORK_OFF: i64 = 4_070_908_800;
/// Active, asset byte 0 (futures 100 RTM, asset 0): Core calls it
/// maintenance.
pub(crate) const SPORK_ASSET_ZERO: i64 = 100;

pub(crate) const S_R1: &str =
    "The wallet doesn't know the network's asset fee yet. Wait for sync to finish, then try again.";
pub(crate) const S_R2: &str =
    "The network has asset creation switched off right now. Try again later.";
pub(crate) const S_R4: &str =
    "The asset fee changed while you were reviewing. Nothing was sent. Review again.";
pub(crate) const S_R6: &str = "This is a watch-only wallet, so it can't create or mint assets.";

static LIVE_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

pub(crate) async fn lock() -> tokio::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

pub(crate) fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!(
        "rl-asset-create-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub(crate) fn start_core(dir: &Path) -> Core {
    Core::start(CoreConfig {
        data_dir: dir.to_path_buf(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    })
    .unwrap_or_else(|e| panic!("Core::start: {e}"))
}

/// P6-X77-f1 (X77 Fable review C1-C4): a restore writes the saved
/// first-scan flag (`"1"`); these fixtures fund the wallet with mined
/// coins — its first scan is settled, so clear it ("0"). The literal key
/// must stay equal to `FIRST_SCAN_PENDING_KEY` in crates/rl-core/src/send.rs
/// (the constant is private to the crate).
fn settle_first_scan(dir: &Path) {
    let db = rl_store::WalletDb::open(dir.join("regtest").join("wallets").join("w.sqlite"))
        .unwrap_or_else(|e| panic!("open wallet db: {e}"));
    db.settings_set("first_scan_pending", "0")
        .unwrap_or_else(|e| panic!("settings_set: {e}"));
}

/// A fresh HD wallet, unlocked.
pub(crate) async fn hd_wallet(tag: &str) -> (CoreOnly, PathBuf) {
    let dir = fresh_dir(tag);
    let core = start_core(&dir);
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new(PASSWORD.to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    core.unlock(SecretString::new(PASSWORD.to_string()))
        .await
        .unwrap_or_else(|e| panic!("unlock: {e}"));
    (CoreOnly::new(core), dir)
}

/// Write spork 22's row (or no row) into the SPV chain store, as the
/// sporks phase would. `None` creates the table with no row.
pub(crate) fn seed_spork22(data_dir: &Path, value: Option<i64>) {
    let chain_dir = data_dir.join("regtest");
    std::fs::create_dir_all(&chain_dir).unwrap();
    let conn = Connection::open(chain_dir.join("chain.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sporks (name TEXT PRIMARY KEY, value INTEGER NOT NULL);",
    )
    .unwrap();
    conn.execute("DELETE FROM sporks WHERE name = '10021'", [])
        .unwrap();
    if let Some(v) = value {
        conn.execute("INSERT INTO sporks (name, value) VALUES ('10021', ?1)", [v])
            .unwrap();
    }
}

/// Fund `addr` with one mined payment and advance the tip to cover it
/// (the fee_ceiling.rs helper; `n` makes the funding tx distinct).
pub(crate) fn fund(data_dir: &Path, addr: &Address, amount_sats: u64, n: u32) {
    let h160 = match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    };
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(h160.as_bytes());
    script.extend_from_slice(&[0x88, 0xac]);
    let tx = RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Hash256::ZERO,
                vout: n,
            },
            script_sig: vec![],
            sequence: 0xFFFF_FFFF,
        }],
        outputs: vec![TxOut {
            value: amount_sats,
            script,
        }],
        nlocktime: 0,
        extra_payload: vec![],
    };
    let path = data_dir.join("regtest").join("wallets").join("w.sqlite");
    let mut ledger = Ledger::open(&path, Params::REGTEST)
        .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
    ledger
        .apply(&LedgerEvent::Mined {
            tx,
            height: 5,
            block_hash: Hash256::of(b"block-5"),
        })
        .unwrap();
    ledger
        .apply(&LedgerEvent::Tip {
            height: 5,
            pow_verified_through: 5,
            chainlocked_height: None,
        })
        .unwrap();
}

pub(crate) fn request(name: &str) -> AssetCreateRequest {
    AssetCreateRequest {
        name: name.to_string(),
        decimals: 2,
        amount_per_mint: 1_000,
        max_mints: 10,
        updatable: false,
        reference_hash: String::new(),
        owner: OwnerChoice::New,
        target: TargetChoice::SameAsOwner,
    }
}

fn refusal(r: Result<AssetCreateDraft, CoreError>) -> String {
    match r {
        Err(CoreError::Other(m)) => m,
        other => panic!("expected a refusal sentence, got {other:?}"),
    }
}

/// An address no wallet in these tests owns.
pub(crate) fn foreign() -> Address {
    Address::P2pkh(Hash160::from_stored([0x5A; 20]))
}

/// The node stand-in: counts broadcasts, keeps the last tx, and answers
/// with its txid or with the peer's reject text (nothing leaves the test).
pub(crate) struct Answer {
    pub(crate) calls: AtomicU32,
    last: Mutex<Option<RawTx>>,
    reject: Option<String>,
}

impl Answer {
    pub(crate) fn new(reject: Option<&str>) -> Self {
        Self {
            calls: AtomicU32::new(0),
            last: Mutex::new(None),
            reject: reject.map(str::to_string),
        }
    }

    pub(crate) fn last(&self) -> Option<RawTx> {
        self.last.lock().unwrap().clone()
    }
}

impl Broadcaster for Answer {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last.lock().unwrap() = Some(tx.clone());
        let id = tx.txid();
        let reject = self.reject.clone();
        Box::pin(async move {
            match reject {
                None => Ok(id),
                Some(reason) => Err(CoreError::BroadcastRejected { reason, fee: false }),
            }
        })
    }
}

#[tokio::test]
async fn bad_form_is_refused_before_anything_else() {
    let _lock = lock().await;
    let (core, _dir) = hd_wallet("form").await;
    // No spork row and no coins: the form check still answers first.
    let cases: Vec<(AssetCreateRequest, &str)> = vec![
        (
            request("ab"),
            "Use 3 to 128 characters: A-Z, 0-9, dot or underscore.",
        ),
        (
            request("lower"),
            "Use 3 to 128 characters: A-Z, 0-9, dot or underscore.",
        ),
        (
            request(&"A".repeat(129)),
            "Use 3 to 128 characters: A-Z, 0-9, dot or underscore.",
        ),
        (request("RTMCOIN"), "This name is reserved."),
        (
            AssetCreateRequest {
                decimals: 9,
                ..request("GOOD")
            },
            "Enter 0 to 8.",
        ),
        (
            AssetCreateRequest {
                amount_per_mint: 0,
                ..request("GOOD")
            },
            "Enter a whole number from 1 to 21,000,000,000.",
        ),
        (
            AssetCreateRequest {
                amount_per_mint: 21_000_000_001,
                ..request("GOOD")
            },
            "Enter a whole number from 1 to 21,000,000,000.",
        ),
        (
            AssetCreateRequest {
                max_mints: 0,
                ..request("GOOD")
            },
            "Enter a number from 1 to 65535.",
        ),
        (
            AssetCreateRequest {
                max_mints: 65_536,
                ..request("GOOD")
            },
            "Enter a number from 1 to 65535.",
        ),
        (
            AssetCreateRequest {
                reference_hash: "x".repeat(129),
                ..request("GOOD")
            },
            "The IPFS hash is too long (128 characters at most).",
        ),
    ];
    for (req, want) in cases {
        let got = refusal(core.draft_asset_create(req.clone()).await);
        assert_eq!(got, want, "{req:?}");
    }
    core.stop();
}

/// S-R1: no store, or a store without the spork-22 row (unknown is not
/// zero). S-R2: the spork OFF (a future timestamp) or an asset byte of 0.
#[tokio::test]
async fn fee_gate_refuses_unknown_and_switched_off() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("gate").await;
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 500 * COIN, 0);

    assert_eq!(
        refusal(core.draft_asset_create(request("GATE")).await),
        S_R1
    );
    seed_spork22(&dir, None);
    assert_eq!(
        refusal(core.draft_asset_create(request("GATE")).await),
        S_R1
    );
    seed_spork22(&dir, Some(SPORK_OFF));
    assert_eq!(
        refusal(core.draft_asset_create(request("GATE")).await),
        S_R2
    );
    seed_spork22(&dir, Some(SPORK_ASSET_ZERO));
    assert_eq!(
        refusal(core.draft_asset_create(request("GATE")).await),
        S_R2
    );
    core.stop();
}

/// S-R5: 50 RTM cannot pay a 100 RTM creation fee.
#[tokio::test]
async fn not_enough_rtm_names_the_fee() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("poor").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 50 * COIN, 0);
    assert_eq!(
        refusal(core.draft_asset_create(request("POOR")).await),
        "Not enough RTM. You need 100 RTM for the fee."
    );
    core.stop();
}

/// S-R6: a watch-only wallet refuses before the fee gate and the coins.
#[tokio::test]
async fn watch_only_wallet_refuses() {
    let _lock = lock().await;
    let dir = fresh_dir("watch");
    let core = start_core(&dir);
    let m = Mnemonic::from_words(
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
    )
    .unwrap();
    let xpub = Keychain::from_mnemonic(&m, "", &Params::REGTEST)
        .unwrap()
        .xpub_for_account(0)
        .unwrap()
        .to_string();
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: SecretString::new(PASSWORD.to_string()),
        source: RestoreSource::Xpub(xpub),
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet: {e}"));
    let core = CoreOnly::new(core);
    seed_spork22(&dir, Some(SPORK_100));
    assert_eq!(
        refusal(core.draft_asset_create(request("WATCH")).await),
        S_R6
    );
    assert!(
        matches!(core.asset_owner_choices().await, Err(CoreError::Other(ref m)) if m == S_R6),
        "the owner picker refuses too"
    );
    core.stop();
}

/// The draft binds inputs − outputs = miner fee + fee × COIN to the
/// satoshi; one change output, on the new owner address (it is paid, so
/// never handed out again); the special fee is 100 RTM. SameAsOwner
/// keeps the target in the wallet.
#[tokio::test]
async fn draft_amounts_match_the_review_to_the_satoshi() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("amounts").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 150 * COIN, 0);
    fund(&dir, &addr, 3 * COIN, 1);

    let d = core
        .draft_asset_create(request("EXACT"))
        .await
        .unwrap_or_else(|e| panic!("draft: {e}"));
    assert_eq!(d.fee_rtm, 100);
    assert_eq!(d.draft.special_fee_sats, Some(100 * COIN));
    let inputs: u64 = d.draft.inputs.iter().map(|i| i.value_sats.unwrap()).sum();
    let outputs: u64 = d.draft.outputs.iter().map(|o| o.value_sats.unwrap()).sum();
    assert_eq!(d.draft.outputs.len(), 1, "one change output, always");
    assert_eq!(d.draft.change_index, Some(0));
    assert_eq!(
        inputs - outputs,
        d.draft.miner_fee_sats + 100 * COIN,
        "inputs − outputs = miner fee + special fee"
    );
    assert!(d.draft.miner_fee_sats > 0);
    assert!(d.draft.outputs[0].value_sats.unwrap() >= 546);
    assert_eq!(
        d.draft.outputs[0].address.as_ref(),
        Some(&d.owner),
        "a new owner address takes the change"
    );
    assert!(d.target_in_wallet);
    assert_eq!(d.target, d.owner);
    assert!(!d.owner_imported);
    assert_eq!(
        (d.name.as_str(), d.decimals, d.amount_per_mint, d.max_mints),
        ("EXACT", 2, 1_000, 10)
    );

    // A second New draft takes another address while the first one lives.
    let d2 = core
        .draft_asset_create(request("EXACT.TWO"))
        .await
        .unwrap_or_else(|e| panic!("second draft: {e}"));
    assert_ne!(d2.owner, d.owner);
    core.stop();
}

/// The target outside the wallet is reported as such; an own address
/// inside it.
#[tokio::test]
async fn external_target_is_outside_the_wallet() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("target").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 300 * COIN, 0);
    let shown = foreign().display(&Params::REGTEST);
    let d = core
        .draft_asset_create(AssetCreateRequest {
            owner: OwnerChoice::Address(addr.display(&Params::REGTEST)),
            target: TargetChoice::Address(shown),
            ..request("OUTSIDE")
        })
        .await
        .unwrap_or_else(|e| panic!("draft: {e}"));
    assert!(!d.target_in_wallet);
    assert_eq!(d.target, foreign());
    assert_eq!(d.owner, addr);

    let own = core
        .draft_asset_create(AssetCreateRequest {
            owner: OwnerChoice::Address(addr.display(&Params::REGTEST)),
            target: TargetChoice::Address(addr.display(&Params::REGTEST)),
            ..request("INSIDE")
        })
        .await
        .unwrap_or_else(|e| panic!("draft: {e}"));
    assert!(own.target_in_wallet);

    // An owner the wallet cannot sign for is refused.
    let e = refusal(
        core.draft_asset_create(AssetCreateRequest {
            owner: OwnerChoice::Address(foreign().display(&Params::REGTEST)),
            ..request("NOTMINE")
        })
        .await,
    );
    assert_eq!(e, "The owner must be one of this wallet's own addresses.");
    core.stop();
}

/// An imported key can own an asset (Q5); the draft says it is imported.
#[tokio::test]
async fn imported_key_owner_is_accepted() {
    let _lock = lock().await;
    let dir = fresh_dir("imported");
    let core = start_core(&dir);
    let wif = rl_primitives::address::wif_encode(&[0x42; 32], true, &Params::REGTEST);
    core.restore_wallet(RestoreWallet {
        name: "w".into(),
        password: SecretString::new(PASSWORD.to_string()),
        source: RestoreSource::Wif(wif),
        birthday: None,
    })
    .await
    .unwrap_or_else(|e| panic!("restore_wallet: {e}"));
    // P6-X77-f1: settled fixture (see settle_first_scan).
    settle_first_scan(&dir);
    let core = CoreOnly::new(core);
    core.unlock(SecretString::new(PASSWORD.to_string()))
        .await
        .unwrap_or_else(|e| panic!("unlock: {e}"));
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 200 * COIN, 0);

    let choices = core.asset_owner_choices().await.unwrap();
    assert_eq!(choices[0].address, addr, "the imported address is first");
    assert!(choices[0].imported);

    let d = core
        .draft_asset_create(AssetCreateRequest {
            owner: OwnerChoice::Address(addr.display(&Params::REGTEST)),
            ..request("IMPORTED")
        })
        .await
        .unwrap_or_else(|e| panic!("draft: {e}"));
    assert!(d.owner_imported);
    assert_eq!(d.owner, addr);
    assert!(d.target_in_wallet);
    // A wallet of imported keys only has no new addresses.
    assert_eq!(
        refusal(core.draft_asset_create(request("NEWONE")).await),
        "This wallet has only imported keys, so it has no new address. Pick one of its addresses."
    );
    core.stop();
}

/// `Your first address` (receive index 0) leads the owner picker.
#[tokio::test]
async fn owner_choices_put_the_first_address_first() {
    let _lock = lock().await;
    let (core, _dir) = hd_wallet("choices").await;
    let first = core.receive_address(None).await;
    let choices = core.asset_owner_choices().await.unwrap();
    assert_eq!(choices[0].address, first);
    assert!(choices[0].first);
    assert_eq!(choices[0].label.as_deref(), Some("Your first address"));
    assert!(!choices[0].imported);
    assert!(choices[1..].iter().all(|c| !c.first));
    core.stop();
}

/// S-R4: the spork changed after the review — the confirm refuses before
/// anything is signed or sent, and the draft is gone.
#[tokio::test]
async fn fee_changed_at_confirm_is_refused() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("feechange").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 300 * COIN, 0);
    let answer = Arc::new(Answer::new(None));
    rl_core::set_broadcaster(answer.clone()).unwrap_or_else(|e| panic!("set_broadcaster: {e}"));

    let d = core.draft_asset_create(request("CHANGED")).await.unwrap();
    seed_spork22(&dir, Some(SPORK_101));
    let e = core
        .confirm(d.draft.id, SecretString::new(PASSWORD.to_string()))
        .await
        .unwrap_err();
    assert!(matches!(e, CoreError::Other(ref m) if m == S_R4), "{e:?}");
    assert_eq!(answer.calls.load(Ordering::SeqCst), 0, "nothing was sent");
    assert!(matches!(
        core.confirm(d.draft.id, SecretString::new(PASSWORD.to_string()))
            .await,
        Err(CoreError::UnknownDraft)
    ));
    core.stop();
}

/// The confirm signs through A2's wired signer and broadcasts the type-8
/// create the user reviewed: the payload's fields, owner and target, one
/// change output on the new owner, and inputs − outputs = the reviewed
/// miner fee + 100 RTM. Once out, the new owner address is labelled.
#[tokio::test]
async fn confirm_broadcasts_the_reviewed_create() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("confirm").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 300 * COIN, 0);
    let answer = Arc::new(Answer::new(None));
    rl_core::set_broadcaster(answer.clone()).unwrap_or_else(|e| panic!("set_broadcaster: {e}"));

    let d = core.draft_asset_create(request("SENT")).await.unwrap();
    core.confirm(d.draft.id, SecretString::new(PASSWORD.to_string()))
        .await
        .unwrap_or_else(|e| panic!("confirm: {e}"));
    let tx = answer.last().expect("the create was broadcast");
    assert_eq!(tx.tx_type, 8);
    let p = NewAssetTx::from_payload(&tx.extra_payload).unwrap();
    let owner_h = match &d.owner {
        Address::P2pkh(h) => *h,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        (p.name.as_str(), p.fee, p.decimal_point, p.max_mint_count),
        ("SENT", 100, 2, 10)
    );
    assert_eq!(p.amount, 1_000 * COIN as i64);
    assert_eq!((p.owner_address, p.target_address), (owner_h, owner_h));
    assert_eq!(tx.outputs.len(), 1);
    assert_eq!(Some(tx.outputs[0].value), d.draft.outputs[0].value_sats);
    let inputs: u64 = d.draft.inputs.iter().map(|i| i.value_sats.unwrap()).sum();
    assert_eq!(
        inputs - tx.outputs[0].value,
        d.draft.miner_fee_sats + 100 * COIN
    );
    let labels = core.own_labels().await;
    assert!(
        labels
            .iter()
            .any(|(a, l)| *a == d.owner && l == "Owner of SENT"),
        "{labels:?}"
    );
    core.stop();
}

/// A peer's refusal is the spec's sentence (S-E1 duplicate name, S-E2
/// fee, S-E6 anything else), never retried, and a refused create labels
/// nothing.
#[tokio::test]
async fn rejects_come_back_as_the_spec_sentences() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("rejects").await;
    seed_spork22(&dir, Some(SPORK_100));
    let addr = core.receive_address(None).await;
    fund(&dir, &addr, 300 * COIN, 0);
    let cases = [
        (
            "tx: bad-assets-dup-name",
            "The name TAKEN already exists on the network. Nothing was spent. Pick another name and try again.",
        ),
        (
            "tx: bad-txns-wrong-future-fee-or-not-enable",
            "The network's asset fee just changed. Nothing was spent. Try again in a minute.",
        ),
        (
            "tx: bad-assets-name",
            "The network did not accept this. Nothing was spent. (tx: bad-assets-name)",
        ),
    ];
    for (reason, want) in cases {
        let answer = Arc::new(Answer::new(Some(reason)));
        rl_core::set_broadcaster(answer.clone()).unwrap_or_else(|e| panic!("set_broadcaster: {e}"));
        let d = core.draft_asset_create(request("TAKEN")).await.unwrap();
        let e = core
            .confirm(d.draft.id, SecretString::new(PASSWORD.to_string()))
            .await
            .unwrap_err();
        assert!(
            matches!(e, CoreError::BroadcastRejected { ref reason, fee: false } if reason == want),
            "{e:?}"
        );
        assert_eq!(answer.calls.load(Ordering::SeqCst), 1, "no retry");
        assert!(
            !core.own_labels().await.iter().any(|(a, _)| *a == d.owner),
            "a refused create labels nothing"
        );
    }
    core.stop();
}

// ── P6-AS4-f1 (Fable C1): the steady rebroadcast ───────────────────

/// A side whose phases are all no-ops: the rebroadcast test needs the
/// SPV runtime built (`ensure_spv`), never a phase.
struct NoopSide;

impl SpvSide for NoopSide {
    fn headers(&self) -> Result<HeaderPhase, SpvError> {
        Ok(HeaderPhase {
            tip: 0,
            hash: Hash256::of(&[0u8; 32]),
            pow_verified_through: 0,
            forked_at: None,
            peers: 0,
            agreed: false,
        })
    }

    fn sml(&self, tip: u64) -> Result<u64, SpvError> {
        Ok(tip)
    }

    fn sporks(&self) -> Result<(), SpvError> {
        Ok(())
    }

    fn chainlock(&self, _tip: u64) -> Result<ClPhase, SpvError> {
        Ok(ClPhase {
            chainlocked_height: None,
            live: false,
        })
    }

    fn scan(&self, _watch: &WatchSet, _start: u64) -> Result<ScanPhase, SpvError> {
        Ok(ScanPhase {
            scanned: 0,
            events: Vec::new(),
            withheld: Vec::new(),
        })
    }

    fn mempool(&self) -> Result<MempoolPhase, SpvError> {
        Ok(MempoolPhase { events: Vec::new() })
    }

    fn pump(&self) -> Vec<SpvEvent> {
        Vec::new()
    }

    fn extend_watch(&self, _watch: &WatchSet) -> Result<(), SpvError> {
        Ok(())
    }
}

/// A minimal unmined own tx of `tx_type`; `n` keeps the txids distinct.
fn make_tx(tx_type: u16, n: u32) -> RawTx {
    RawTx {
        version: 1,
        tx_type,
        inputs: vec![],
        outputs: vec![],
        nlocktime: 0,
        extra_payload: n.to_le_bytes().to_vec(),
    }
}

/// The rebroadcast builds a runtime of its own (like `spv_pump`): it cannot
/// run on a test runtime's thread.
fn run_rebroadcast(now: Instant) -> u32 {
    std::thread::spawn(move || spv_rebroadcast_if_due(now).unwrap())
        .join()
        .expect("the rebroadcast ran")
}

/// P6-AS4-f1 (Fable C1): a rebroadcast of a create that a peer refused
/// (the name is taken — re-sending costs a peer a day) is never sent
/// again, and its refusal does NOT undo the record. The failed round
/// moves the timer on, so a normal send that was refused retries on the
/// 10-minute cadence, not every steady round.
#[tokio::test]
async fn a_rejected_create_rebroadcast_is_never_sent_again_and_the_timer_moves_on() {
    let _lock = lock().await;
    let (core, dir) = hd_wallet("rbcreate").await;
    rl_core::set_spv_side(Arc::new(NoopSide)).unwrap_or_else(|e| panic!("set_spv_side: {e}"));
    let answer = Arc::new(Answer::new(Some("tx: bad-assets-dup-name")));
    rl_core::set_broadcaster(answer.clone()).unwrap_or_else(|e| panic!("set_broadcaster: {e}"));

    let create = make_tx(8, 0);
    let send = make_tx(0, 1);
    spv_register_own(&create);
    spv_register_own(&send);
    assert!(spv_own_tracked(create.txid()), "the create is tracked");
    assert!(spv_own_tracked(send.txid()), "the send is tracked");

    // Round 1: both go out, both are refused.
    let t0 = Instant::now();
    let n = run_rebroadcast(t0);
    assert_eq!(
        answer.calls.load(Ordering::SeqCst),
        2,
        "both unmined txs went out"
    );
    assert_eq!(n, 0, "both were refused");

    // Both stay tracked: the 48 h drop must still find the create (its coins
    // come back there) and so must its block.
    assert!(spv_own_tracked(create.txid()), "the create stays tracked");
    assert!(spv_own_tracked(send.txid()), "the refused send retries");

    // The refusal did not undo the create's record (the coins stay held).
    let ledger = Ledger::open(
        dir.join("regtest").join("wallets").join("w.sqlite"),
        Params::REGTEST,
    )
    .unwrap_or_else(|e| panic!("ledger open: {e}"));
    assert!(
        matches!(ledger.status_of(&create.txid()), Ok(Some(_))),
        "the create's ledger row stands (no undo)"
    );
    drop(ledger);

    // The failed round moved the timer: before the period, nothing runs.
    let early = t0 + Duration::from_secs(REBROADCAST_SECS - 1);
    assert_eq!(run_rebroadcast(early), 0);
    assert_eq!(
        answer.calls.load(Ordering::SeqCst),
        2,
        "not due: no re-send"
    );

    // At the period: only the send goes out again.
    let due = t0 + Duration::from_secs(REBROADCAST_SECS);
    assert_eq!(run_rebroadcast(due), 0);
    assert_eq!(
        answer.calls.load(Ordering::SeqCst),
        3,
        "only the send re-sent"
    );
    assert_eq!(
        answer.last().expect("re-sent").txid(),
        send.txid(),
        "the create was never re-sent"
    );
    core.stop();
}

/// A broadcaster that reaches no peer.
struct Offline(AtomicU32);

impl Broadcaster for Offline {
    fn broadcast<'a>(
        &'a self,
        _tx: &'a RawTx,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(CoreError::Other("no peer opened".into())) })
    }
}

/// P6-AS4-f1: a rebroadcast round that reached no peer arms no timer. The
/// next steady round tries again, so a send goes out when the network is
/// back, not up to ten minutes later.
#[tokio::test]
async fn a_rebroadcast_that_reached_no_peer_is_tried_again_at_once() {
    let _lock = lock().await;
    let (core, _dir) = hd_wallet("rboffline").await;
    rl_core::set_spv_side(Arc::new(NoopSide)).unwrap_or_else(|e| panic!("set_spv_side: {e}"));
    let offline = Arc::new(Offline(AtomicU32::new(0)));
    rl_core::set_broadcaster(offline.clone()).unwrap_or_else(|e| panic!("set_broadcaster: {e}"));
    spv_register_own(&make_tx(0, 2));
    let t0 = Instant::now();
    assert_eq!(run_rebroadcast(t0), 0);
    assert_eq!(run_rebroadcast(t0 + Duration::from_secs(1)), 0);
    assert_eq!(offline.0.load(Ordering::SeqCst), 2, "tried both rounds");
    core.stop();
}
