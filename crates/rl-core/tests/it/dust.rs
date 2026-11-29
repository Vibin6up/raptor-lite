//! P6-X81 (dust): the Dust list through the Core API — incoming dust is
//! booked frozen and listed, and Unfreeze takes it off the list.
//! P6-X81b: the include-dust consolidation option takes the frozen dust
//! while the smartnode collateral lock still binds (the plan takes the
//! dust; a confirm that finds the collateral locked refuses before
//! signing). "Sweep alone" is gone (M1): a coin of at most 148 sats can
//! never pay the 192 sat a one-coin sweep costs, so there is nothing to
//! test there. No network: a synthetic funding tx feeds the ledger (the
//! fee_ceiling pattern); one `Core` per process, so every test takes
//! LIVE_LOCK and drops its Core before the next starts.

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use rl_core::api::{Core, CoreConfig, CoreError, CreateWallet, SecretString};
use rl_core::broadcast::Broadcaster;
use rl_core::{Address, Chain, Params};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::ledger::{Ledger, LedgerEvent};

use crate::core_guard::CoreOnly;

/// Serializes every test here: one `Core` runtime per process.
static LIVE_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

async fn lock() -> tokio::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-dust-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Start a Core on a fresh temp data dir and create the wallet (locked).
async fn start_wallet(tag: &str) -> (CoreOnly, PathBuf) {
    let dir = fresh_dir(tag);
    let cfg = CoreConfig {
        data_dir: dir.clone(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    };
    let core = Core::start(cfg).unwrap_or_else(|e| panic!("Core::start: {e}"));
    core.create_wallet(CreateWallet {
        name: "w".into(),
        password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
        passphrase: None,
    })
    .await
    .unwrap_or_else(|e| panic!("create_wallet: {e}"));
    (CoreOnly::new(core), dir)
}

/// One synthetic payment to `addr` (a raw P2PKH script for the address).
fn pay(tx: &mut RawTx, addr: &Address, amount_sats: u64) -> OutPoint {
    let h160 = match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only test: {other:?}"),
    };
    let mut script = vec![0x76u8, 0xa9, 0x14];
    script.extend_from_slice(h160.as_bytes());
    script.push(0x88);
    script.push(0xac);
    let vout = tx.outputs.len() as u32;
    tx.outputs.push(TxOut {
        value: amount_sats,
        script,
    });
    OutPoint {
        txid: tx.txid(),
        vout,
    }
}

fn base_tx(tag: u32) -> RawTx {
    RawTx {
        version: 1,
        tx_type: 0,
        inputs: vec![TxIn {
            prev_out: OutPoint {
                txid: Hash256::ZERO,
                vout: 0,
            },
            script_sig: vec![],
            sequence: 0xFFFFFFFF,
        }],
        outputs: vec![],
        // Unique per tx: identical payloads to the same address would
        // otherwise hash equal and collide in the ledger.
        nlocktime: tag,
        extra_payload: vec![],
    }
}

/// Mine one payment (height 5, tip 5 — confirmed) and return its outpoint.
fn fund_mined(data_dir: &Path, addr: &Address, amount_sats: u64, tag: u32) -> OutPoint {
    let mut tx = base_tx(tag);
    let op = pay(&mut tx, addr, amount_sats);
    let path = data_dir.join("regtest").join("wallets").join("w.sqlite");
    let mut ledger = Ledger::open(&path, Params::REGTEST)
        .unwrap_or_else(|e| panic!("ledger open {}: {e}", path.display()));
    ledger
        .apply(&LedgerEvent::Mined {
            tx,
            height: 5,
            block_hash: Hash256::of(b"block-5"),
        })
        .unwrap_or_else(|e| panic!("apply Mined: {e}"));
    ledger
        .apply(&LedgerEvent::Tip {
            height: 5,
            pow_verified_through: 5,
            chainlocked_height: None,
        })
        .unwrap_or_else(|e| panic!("apply Tip: {e}"));
    op
}

/// P6-X81b (M2): records every broadcast (the test's confirms all refuse
/// before signing, so it stays empty).
#[derive(Default)]
struct Capture(std::sync::Mutex<Vec<RawTx>>);

impl Broadcaster for Capture {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        self.0.lock().unwrap().push(tx.clone());
        let id = tx.txid();
        Box::pin(async move { Ok(id) })
    }
}

#[tokio::test]
async fn incoming_dust_is_listed_and_unfreeze_works() {
    let _lock = lock().await;
    let (core, dir) = start_wallet("dustlist").await;
    let addr = core.receive_address(None).await;

    let dust_op = fund_mined(&dir, &addr, 100, 1); // below the uneconomic limit
    fund_mined(&dir, &addr, 5_000, 2); // a real coin: never dust

    let dust = core
        .list_dust()
        .await
        .unwrap_or_else(|e| panic!("list_dust: {e}"));
    assert_eq!(dust.len(), 1, "exactly the dust coin is listed: {dust:?}");
    let d = &dust[0];
    assert_eq!(d.txid, dust_op.txid);
    assert_eq!(d.vout, dust_op.vout);
    assert_eq!(d.amount_sat, 100);
    assert!(!d.address.is_empty());

    // Unfreeze: it leaves the list and becomes selectable again.
    core.unfreeze_coin(d.txid, d.vout)
        .await
        .unwrap_or_else(|e| panic!("unfreeze_coin: {e}"));
    assert!(
        core.list_dust().await.unwrap().is_empty(),
        "unfrozen: the list is empty"
    );
    let path = dir.join("regtest").join("wallets").join("w.sqlite");
    let ledger = Ledger::open_read_only(&path, Params::REGTEST).unwrap();
    let selectable = ledger.selectable_utxos().unwrap();
    assert!(
        selectable
            .iter()
            .any(|v| v.txid == d.txid && v.vout == d.vout),
        "the unfrozen coin is selectable again"
    );

    // Unknown outpoint: a typed refusal, not a panic.
    let bad = Hash256::of(b"no such coin");
    let err = core.unfreeze_coin(bad, 0).await.unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("unknown coin"),
        "typed refusal for an unknown coin: {err}"
    );
    drop(ledger);
}

/// P6-X81b (M2): with "Include dust in consolidation" on, an include-dust
/// plan takes the frozen dust coin (and the collateral under the
/// threshold while it is still unlocked); locking the collateral again
/// before the confirm makes the confirm refuse to spend it — the
/// include-dust option does not loosen the smartnode lock. On regtest the
/// lock's collateral amount is 1,800 RTM (P6-X88,
/// `rl_wallet::smartnode::lock`).
#[tokio::test]
async fn an_include_dust_plan_takes_the_dust_but_confirm_refuses_the_locked_collateral() {
    let _lock = lock().await;
    const RTM: u64 = 100_000_000;
    const COLLATERAL: u64 = 1_800 * RTM;
    let (core, dir) = start_wallet("collateral").await;
    let addr = core.receive_address(None).await;

    // Exactly the collateral amount arrives: LOCKED by default. Five
    // normal coins under the threshold, and one mined dust coin (frozen on
    // arrival).
    let op = fund_mined(&dir, &addr, COLLATERAL, 20);
    for tag in [21u32, 22, 23, 24, 25] {
        fund_mined(&dir, &addr, RTM, tag);
    }
    let dust_op = fund_mined(&dir, &addr, 100, 30);
    assert!(
        core.collateral_coins()
            .await
            .unwrap_or_else(|e| panic!("collateral_coins: {e}"))
            .iter()
            .any(|c| c.outpoint == op && c.locked),
        "the collateral arrives locked"
    );
    assert!(
        core.list_dust()
            .await
            .unwrap_or_else(|e| panic!("list_dust: {e}"))
            .iter()
            .any(|c| (c.txid, c.vout) == (dust_op.txid, dust_op.vout)),
        "the dust coin arrives frozen"
    );

    // Unlock the collateral so the plan can take it (it is under the
    // threshold, like the small coins), and plan WITH the include-dust
    // option: the frozen dust joins round 1 alongside them.
    core.set_collateral_locked(op, false)
        .await
        .unwrap_or_else(|e| panic!("unlock the collateral: {e}"));
    let plan = core
        .plan_consolidation_including_dust(2_000 * RTM, None, None)
        .await
        .unwrap_or_else(|e| panic!("plan_consolidation_including_dust: {e}"));
    assert_eq!(
        plan.coins, 7,
        "the five small coins, the collateral and the dust coin: {plan:?}"
    );
    assert_eq!(
        plan.total_in_sats,
        COLLATERAL + 5 * RTM + 100,
        "the plan took the dust coin (its value is in the total)"
    );

    // Locked again inside the plan's draft TTL: the confirm must refuse
    // the collateral before anything is signed or broadcast — the
    // include-dust option loosened nothing (P6-X88b C1, with the dust in).
    core.set_collateral_locked(op, true)
        .await
        .unwrap_or_else(|e| panic!("lock the collateral again: {e}"));
    let cap = Arc::new(Capture::default());
    rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(cap.clone()))).unwrap();
    assert_eq!(
        core.confirm_consolidation(
            plan.id.unwrap(),
            SecretString::new("Kp4!zW9#mQ2x".to_string())
        )
        .await
        .unwrap_err(),
        CoreError::CollateralLocked { outpoint: op },
        "the locked collateral is refused before signing"
    );
    assert!(cap.0.lock().unwrap().is_empty(), "nothing broadcast");
}
