//! P6-AS4-f1 (A4 Fable review): the type-8 dispatch, live. An asset CREATE
//! takes `broadcast_one_first` — one peer, so a taken name costs exactly one
//! peer — while an ordinary send goes through `broadcast_tx`.
//!
//! Proof, against the regtest env (`send.rs`'s E2E shape): the harness's
//! `create-asset` puts a name on the chain, then THIS wallet tries to create
//! that same name again. Core refuses it with `bad-assets-dup-name`
//! (REJECT_INVALID, 0x10 — NOT the 0x12 duplicate code), so `one_first`
//! stops at the first peer and never relays. Exactly ONE node's debug.log
//! records the refusal; had the create gone out through `broadcast_tx` it
//! would have been written to two peers and two logs would carry it.
//!
//! The SPV side syncs from the regtest nodes (`LiveDriver`); the harness
//! pre-enables SPORK_22 (the asset-fee gate) and pre-mines to asset
//! activation on `up`.
//!
//! `Core` keeps one process-wide runtime slot, so the test serializes behind
//! the live lock and owns the harness (fresh `down` + `up`, down on every
//! exit).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rl_core::api::{Core, CoreConfig, CreateWallet, SecretString, SyncPhase};
use rl_core::driver::LiveDriver;
use rl_core::{Chain, Params};
use serde_json::Value;

static LIVE_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LIVE_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn xtask_regtest(verb: &str, extra: &[&str]) -> Output {
    let mut args = vec!["run", "--package", "xtask", "--", "regtest", verb];
    args.extend_from_slice(extra);
    Command::new("cargo")
        .args(&args)
        .current_dir(repo_root())
        .output()
        .unwrap_or_else(|e| panic!("spawn cargo xtask regtest {verb}: {e}"))
}

fn regtest_env() -> Value {
    let p = repo_root().join("tools/regtest/regtest-env.json");
    let raw = std::fs::read_to_string(&p)
        .unwrap_or_else(|e| panic!("read {}: {e} (run `cargo xtask regtest up`)", p.display()));
    serde_json::from_str(&raw).unwrap()
}

fn parse_json(out: &[u8]) -> Value {
    serde_json::from_str::<Value>(&String::from_utf8_lossy(out)).unwrap_or(Value::Null)
}

fn fresh_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("rl-dispatch-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn cfg(data_dir: &Path) -> CoreConfig {
    CoreConfig {
        data_dir: data_dir.to_path_buf(),
        network: Chain::Regtest,
        peer_limit: 8,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: vec![],
        paranoid: false,
    }
}

/// Fresh env: `down` (tolerated — nothing may be up) then `up`.
fn env_up() {
    let _ = xtask_regtest("down", &[]);
    let up = xtask_regtest("up", &[]);
    assert!(
        up.status.success(),
        "regtest up failed:\n{}",
        String::from_utf8_lossy(&up.stderr)
    );
}

struct HarnessDown;
impl Drop for HarnessDown {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = xtask_regtest("down", &[]);
            }));
        } else {
            let o = xtask_regtest("down", &[]);
            assert!(
                o.status.success(),
                "regtest down failed:\n{}",
                String::from_utf8_lossy(&o.stderr)
            );
        }
    }
}

fn chain_tip() -> u32 {
    let o = xtask_regtest("rpc", &["0", "getblockcount"]);
    assert!(
        o.status.success(),
        "getblockcount failed:\n{}",
        String::from_utf8_lossy(&o.stderr)
    );
    parse_json(&o.stdout)
        .as_u64()
        .map(|h| h as u32)
        .unwrap_or_else(|| {
            panic!(
                "getblockcount not a number: {}",
                String::from_utf8_lossy(&o.stdout)
            )
        })
}

fn wait_steady(core: &Core, tip: u32, what: &str, bound: Duration) {
    let deadline = Instant::now() + bound;
    loop {
        let snap = core.snapshot();
        if snap.sync.phase == SyncPhase::SteadyState
            && snap.sync.height >= tip
            && snap.sync.target_height >= tip
        {
            eprintln!(
                "{what}: steady at h{}/{} (peers={})",
                snap.sync.height, snap.sync.target_height, snap.peers.connected
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: not steady within {bound:?}: phase={:?} h{}/{}",
            snap.sync.phase,
            snap.sync.height,
            snap.sync.target_height
        );
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// `xtask regtest fund ADDR RTM` + `mine 1`; returns the funding txid.
fn fund_and_mine(addr: &str, rtm: &str) -> String {
    let f = xtask_regtest("fund", &[addr, rtm]);
    assert!(
        f.status.success(),
        "fund failed:\n{}\n{}",
        String::from_utf8_lossy(&f.stdout),
        String::from_utf8_lossy(&f.stderr)
    );
    let txid = String::from_utf8_lossy(&f.stdout)
        .lines()
        .find(|l| l.starts_with("fund ok"))
        .and_then(|l| l.split_whitespace().find_map(|t| t.strip_prefix("txid=")))
        .unwrap_or_else(|| {
            panic!(
                "fund stdout has no txid: {}",
                String::from_utf8_lossy(&f.stdout)
            )
        })
        .to_string();
    let m = xtask_regtest("mine", &["1"]);
    assert!(
        m.status.success(),
        "mine failed:\n{}",
        String::from_utf8_lossy(&m.stderr)
    );
    txid
}

fn core_call<T, F, Fut>(rt: &tokio::runtime::Runtime, f: F) -> T
where
    F: FnOnce() -> Fut + Send,
    Fut: std::future::Future<Output = T> + Send,
    T: Send,
{
    rt.block_on(async { f().await })
}

#[test]
fn create_dispatches_one_first_not_broadcast() {
    let _lock = lock();
    env_up();
    let _env_down_on_exit = HarnessDown;
    let env = regtest_env();
    // Every node's p2p endpoint: the connect list doubles as the
    // broadcaster's endpoint list (the driver wires both).
    let ports: Vec<(String, u16)> = env["nodes"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|n| {
            (
                "127.0.0.1".to_string(),
                n["p2p_port"].as_u64().unwrap() as u16,
            )
        })
        .collect();
    assert!(ports.len() >= 3, "the env needs >=3 nodes: {env}");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // Sync from the regtest nodes (the spork-22 asset-fee gate comes with it).
    let dir = fresh_dir("w");
    let (core, drv) = LiveDriver::start(cfg(&dir), Some(ports))
        .unwrap_or_else(|e| panic!("LiveDriver::start: {e}"));
    drv.spawn_startup();
    drv.spawn_pump(Duration::from_secs(5));
    let tip = chain_tip();
    wait_steady(&core, tip, "dispatch", Duration::from_secs(180));

    // A wallet funded with enough RTM for the create's special fee
    // (~96 RTM at the harness's spork-22 value) plus the miner fee.
    core_call(&rt, || {
        core.create_wallet(CreateWallet {
            name: "w".into(),
            password: SecretString::new("Kp4!zW9#mQ2x".into()),
            passphrase: None,
        })
    })
    .unwrap();
    core_call(&rt, || {
        core.unlock(SecretString::new("Kp4!zW9#mQ2x".into()))
    })
    .unwrap();
    let addr = core_call(&rt, || core.receive_address(None));
    let addr_str = addr.display(&Params::REGTEST);
    let _fund_txid = fund_and_mine(&addr_str, "200");

    // Wait until the wallet books the funding (confirmed balance).
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let snap = core.snapshot();
        if snap.balances.confirmed_sats >= 19_000_000_000 {
            eprintln!(
                "dispatch: wallet confirmed {} sats",
                snap.balances.confirmed_sats
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "funding not booked: confirmed_sats {}",
            core.snapshot().balances.confirmed_sats
        );
        std::thread::sleep(Duration::from_secs(1));
    }

    // Put the name on the chain (faucet creates + mines + indexes it).
    let ca = xtask_regtest("create-asset", &["ASSETX"]);
    assert!(
        ca.status.success(),
        "create-asset ASSETX failed:\n{}\n{}",
        String::from_utf8_lossy(&ca.stdout),
        String::from_utf8_lossy(&ca.stderr)
    );

    // This wallet now creates the SAME name: a different mint amount
    // (a different tx), the same root name -> Core's bad-assets-dup-name.
    let req = rl_core::api::AssetCreateRequest {
        name: "ASSETX".into(),
        decimals: 2,
        amount_per_mint: 1_000,
        max_mints: 10,
        updatable: false,
        reference_hash: String::new(),
        owner: rl_core::api::OwnerChoice::New,
        target: rl_core::api::TargetChoice::SameAsOwner,
    };
    let draft = core_call(&rt, || core.draft_asset_create(req))
        .unwrap_or_else(|e| panic!("draft the dup create: {e}"));
    let res = core_call(&rt, || {
        core.confirm(draft.draft.id, SecretString::new("Kp4!zW9#mQ2x".into()))
    });
    match res {
        Err(rl_core::api::CoreError::BroadcastRejected { reason, .. }) => {
            eprintln!("dispatch: dup create rejected as expected: {reason}");
            // The user-facing reason is the C2 friendly text (rl-core
            // translates Core's raw `bad-assets-dup-name`); the raw code is
            // what the node logs (the debug.log grep below asserts one_first).
            assert!(
                reason.contains("already exists on the network"),
                "unexpected reject reason: {reason}"
            );
        }
        Ok(txid) => panic!("the dup create should have been rejected, but it broadcast: {txid}"),
        other => panic!("expected BroadcastRejected, got {other:?}"),
    }

    // Exactly ONE node's debug.log records the refusal: one_first writes the
    // create to a single peer and stops on the (non-0x12) rejection; a
    // broadcast_tx would have written it to two peers. The node's real
    // datadir is <datadir>/regtest (the .cookie sits there).
    let mut holders: Vec<String> = Vec::new();
    for n in env["nodes"].as_array().cloned().unwrap_or_default().iter() {
        let dd = n["datadir"].as_str().expect("node has no datadir");
        for cand in [
            Path::new(dd).join("regtest").join("debug.log"),
            Path::new(dd).join("debug.log"),
        ] {
            let text = std::fs::read_to_string(&cand).unwrap_or_default();
            if text.contains("bad-assets-dup-name") {
                holders.push(cand.display().to_string());
                break; // one hit per node is enough
            }
        }
    }
    eprintln!(
        "dispatch: {} node(s) logged bad-assets-dup-name: {holders:?}",
        holders.len()
    );
    assert_eq!(
        holders.len(),
        1,
        "one_first writes the create to exactly one peer; a broadcast_tx would log it on two"
    );
}
