//! P6-V24a (finding 039, MF-22; consolidation spec §2 and §4's V24a row):
//! the input consolidation Core API — `plan_consolidation`,
//! `confirm_consolidation(_unlocked)`, `consolidation_status`,
//! `stop_consolidation` — over fixed keys and synthetic ledger rows.
//!
//! P6-V24b adds the round runner (spec §3): a confirmed run's thread sends
//! its transactions through the wired broadcaster. P6-X44: a run is ONE
//! round (round 1 of the plan); a later round is never signed or sent. Here that is [`Held`]: a
//! broadcast waits until the test hands out a permit, so a confirmed run
//! keeps its first transaction in flight and every one `Queued` until the
//! test lets them go. The tests read the signed transactions back through
//! the doc-hidden `Core::consolidation_signed_txs` seam and check each one
//! on their own (balance, fee, size, the one output). The runner's rules
//! are proven on scripted statuses in `src/consolidate/run.rs`.
//!
//! Keys: the published all-zero BIP39 vector, the pinned regtest dump in
//! `test-vectors/keys/`, and WIFs built at run time from fixed bytes. None
//! is a secret (AGENTS rule 8).
//!
//! `Core` keeps one runtime in a process-wide slot: every test holds the
//! module lock and shuts its core down, also when it panics (`Fx`'s `Drop`).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use rl_core::api::{
    ConsolidationEmpty, ConsolidationEnd, ConsolidationPlan, ConsolidationStatus,
    ConsolidationTxState, Core, CoreConfig, CoreError, PlanId, RestoreSource, RestoreWallet,
    SecretString, SendAmount, SendRequest, SpendProof,
};
use rl_core::broadcast::Broadcaster;
use rl_core::{Address, AssetTransfer, Chain, Params};
use rl_primitives::address::{wif_encode, wif_parse};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::script::Script;
use rl_primitives::tx::{OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::keys::ImportedAccount;
use rl_wallet::ledger::{Ledger, LedgerEvent};

/// One RTM in satoshi.
const RTM: u64 = 100_000_000;
/// The default threshold of the Tools page (finding 039).
const THRESHOLD: u64 = 200 * RTM;
/// Every plan here pays 1 sat/vB unless it says otherwise.
const RATE: Option<u32> = Some(1);
/// The vault password of every wallet here (meets the v1 password rule).
const PW: &str = "Consolidate-Test-1!";
/// The canonical BIP39 test vector (all-zero entropy).
const WORDS: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
/// `TxType::Coinbase` on the wire (immature until 101 confirmations, P6-X36).
const TX_TYPE_COINBASE: u16 = 5;
/// Core's standard size limit (`MAX_STANDARD_TX_SIZE`).
const STANDARD_LIMIT: usize = 100_000;

static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

// ---------------------------------------------------------------------------
// fixtures

/// The broadcaster of every test here (P6-V24b): a broadcast waits for a
/// permit, then succeeds. The test hands permits out; `close` fails every
/// broadcast, waiting or later (`Fx`'s `Drop`: a runner thread never waits
/// past its test).
struct Held {
    permits: tokio::sync::Semaphore,
    /// Every broadcast that started, in order.
    entered: std::sync::Mutex<Vec<RawTx>>,
    /// Every broadcast that succeeded, in order.
    sent: std::sync::Mutex<Vec<RawTx>>,
}

impl Held {
    fn new() -> Arc<Held> {
        Arc::new(Held {
            permits: tokio::sync::Semaphore::new(0),
            entered: std::sync::Mutex::default(),
            sent: std::sync::Mutex::default(),
        })
    }

    fn entered(&self) -> Vec<RawTx> {
        self.entered.lock().unwrap().clone()
    }

    fn sent(&self) -> Vec<RawTx> {
        self.sent.lock().unwrap().clone()
    }
}

impl Broadcaster for Held {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        Box::pin(async move {
            self.entered.lock().unwrap().push(tx.clone());
            match self.permits.acquire().await {
                Ok(p) => {
                    p.forget();
                    self.sent.lock().unwrap().push(tx.clone());
                    Ok(tx.txid())
                }
                Err(_) => Err(CoreError::Io("the test is over".into())),
            }
        })
    }
}

/// The production wrapper around a [`Held`] (P6-V24b): the
/// `RecordingBroadcaster` writes the ledger's own-broadcast row (the hold)
/// before it returns. `done` counts the returns, so a test knows that row
/// was written, or skipped.
struct Recorded {
    inner: rl_core::RecordingBroadcaster,
    done: std::sync::Mutex<usize>,
}

impl Recorded {
    /// Wire `held`, wrapped, as the running Core's broadcaster.
    fn wire(held: &Arc<Held>) -> Arc<Recorded> {
        let r = Arc::new(Recorded {
            inner: rl_core::RecordingBroadcaster::new(held.clone()),
            done: std::sync::Mutex::default(),
        });
        rl_core::set_broadcaster(r.clone()).unwrap();
        r
    }

    fn done(&self) -> usize {
        *self.done.lock().unwrap()
    }
}

impl Broadcaster for Recorded {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        Box::pin(async move {
            let r = self.inner.broadcast(tx).await;
            *self.done.lock().unwrap() += 1;
            r
        })
    }
}

/// P6-X44: a [`Held`] whose `nth` broadcast (from 1) every peer refuses
/// (`BroadcastRejected`); the others go through the `Held`.
struct RefuseNth {
    held: Arc<Held>,
    nth: usize,
    calls: std::sync::Mutex<usize>,
    /// The refused transaction.
    refused: std::sync::Mutex<Option<RawTx>>,
}

impl RefuseNth {
    /// Wire a refuser of the `nth` broadcast around `held`, wrapped in the
    /// production recorder, as the running Core's broadcaster.
    fn wire(held: &Arc<Held>, nth: usize) -> Arc<RefuseNth> {
        let r = Arc::new(RefuseNth {
            held: held.clone(),
            nth,
            calls: std::sync::Mutex::default(),
            refused: std::sync::Mutex::default(),
        });
        let recorder = rl_core::RecordingBroadcaster::new(r.clone());
        rl_core::set_broadcaster(Arc::new(recorder)).unwrap();
        r
    }
}

impl Broadcaster for RefuseNth {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        Box::pin(async move {
            let n = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if n == self.nth {
                *self.refused.lock().unwrap() = Some(tx.clone());
                return Err(CoreError::BroadcastRejected {
                    reason: "bad-txns-test".into(),
                    fee: false,
                });
            }
            self.held.broadcast(tx).await
        })
    }
}

/// Poll `done` every 20 ms, for up to 30 s.
async fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A broadcaster that reports success only once released, so a confirm
/// stays in flight (P6-V33's hold) while the test looks around.
#[derive(Default)]
struct Gate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Broadcaster for Gate {
    fn broadcast<'a>(
        &'a self,
        tx: &'a RawTx,
    ) -> Pin<Box<dyn Future<Output = Result<Txid, CoreError>> + Send + 'a>> {
        let id = tx.txid();
        Box::pin(async move {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(id)
        })
    }
}

fn p2pkh_script(addr: &Address) -> Vec<u8> {
    let h = match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only fixture: {other:?}"),
    };
    let mut s = vec![0x76u8, 0xa9, 0x14];
    s.extend_from_slice(h.as_bytes());
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

fn foreign() -> Address {
    Address::p2pkh(Hash160::of(&[0xAB_u8; 20]))
}

fn serialize(tx: &RawTx) -> Vec<u8> {
    let mut e = Encoder::new();
    tx.encode(&mut e).unwrap();
    e.finish()
}

/// A regtest WIF for a fixed 32-byte key (a test constant) and its address.
fn imported_key(key_byte: u8, compressed: bool) -> (String, Address) {
    let wif = wif_encode(&[key_byte; 32], compressed, &Params::REGTEST);
    let (key, compressed) = wif_parse(&wif, &Params::REGTEST).unwrap();
    let mut acc = ImportedAccount::new();
    acc.ingest(&key, compressed).unwrap();
    let s = acc
        .keys()
        .next()
        .expect("one key")
        .address(&Params::REGTEST)
        .unwrap();
    (wif, Address::parse(&s, &Params::REGTEST).unwrap())
}

/// A `dumpwallet` file: the pinned regtest capture's HD section plus one
/// imported line per WIF.
fn dump_file(dir: &Path, wifs: &[(String, Address)]) -> PathBuf {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../test-vectors/keys/regtest_derivation.json"
    );
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let d = &v["dumpwallet"];
    let s = |k: &str| d[k].as_str().unwrap_or_else(|| panic!("{k} missing"));
    let n = |k: &str| d[k].as_u64().unwrap_or_else(|| panic!("{k} missing"));
    let mut text = format!(
        "# Wallet dump created by Raptoreum Core v2.0.04.01-unk\n\
         # * Created on 2026-10-29T03:05:27Z\n\
         # * Best block at time of backup was 0 (b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0),\n\
         #   mined on 2021-02-26T20:00:00Z\n\
         \n\
         # mnemonic: {}\n\
         # mnemonic passphrase: {}\n\
         \n\
         # HD seed: {}\n\
         \n\
         # extended private masterkey: {}\n\
         # extended public masterkey: {}\n\
         \n\
         # external chain counter: {}\n\
         # internal chain counter: {}\n\
         \n",
        s("mnemonic_line"),
        s("mnemonic_passphrase_line"),
        s("hd_seed_line"),
        s("xprv_master"),
        s("xpub_master"),
        n("external_counter"),
        n("internal_counter"),
    );
    for (i, (wif, addr)) in wifs.iter().enumerate() {
        let _ = writeln!(
            text,
            "{wif} 2020-09-13T12:26:40Z label=imported%20{i} # addr={}",
            addr.display(&Params::REGTEST)
        );
    }
    text.push_str("\n# End of dump\n");
    let out = dir.join("mixed.dump");
    std::fs::write(&out, text).unwrap();
    out
}

fn wallet_path(dir: &Path) -> PathBuf {
    dir.join("regtest").join("wallets").join("w.sqlite")
}

/// P6-X77-f1: clear the saved first-scan-pending flag (`"0"` = the
/// settled marker) — the restore entry points write `"1"`, and these
/// fixtures stand for settled wallets (they fund synthetically, never
/// run the first scan). Must match `FIRST_SCAN_PENDING_KEY` in
/// `crates/rl-core/src/send.rs` (the module is private, so the literal
/// travels with each test file).
fn settle_first_scan(dir: &Path) {
    let db =
        rl_store::WalletDb::open(wallet_path(dir)).unwrap_or_else(|e| panic!("open ledger: {e}"));
    db.settings_set("first_scan_pending", "0")
        .unwrap_or_else(|e| panic!("settings_set: {e}"));
}

/// One test: a started core on a fresh data dir.
struct Fx {
    core: Option<Core>,
    dir: PathBuf,
    seq: u32,
    /// Every funded coin: outpoint → value.
    coins: HashMap<OutPoint, u64>,
    /// The wired broadcaster.
    bc: Arc<Held>,
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

impl Drop for Fx {
    fn drop(&mut self) {
        // A broadcast still waiting fails; the runner thread then finds
        // its Core gone and ends.
        self.bc.permits.close();
        if let Some(core) = self.core.take() {
            let _ = std::thread::spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread().build() {
                    rt.block_on(core.shutdown());
                }
            })
            .join();
        }
    }
}

impl Fx {
    async fn start(case: &str) -> Fx {
        let guard = LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rl-consolidate-{case}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let core = Core::start(CoreConfig {
            data_dir: dir.clone(),
            network: Chain::Regtest,
            peer_limit: 8,
            socks5: None,
            electrum_enabled: false,
            electrum_servers: vec![],
            paranoid: false,
        })
        .unwrap_or_else(|e| panic!("Core::start: {e}"));
        let bc = Held::new();
        rl_core::set_broadcaster(bc.clone()).unwrap();
        Fx {
            core: Some(core),
            dir,
            seq: 0,
            coins: HashMap::new(),
            bc,
            _guard: guard,
        }
    }

    /// Poll the run's status until `done` holds (the runner thread works
    /// on its own).
    async fn until(
        &self,
        what: &str,
        done: impl Fn(&ConsolidationStatus) -> bool,
    ) -> ConsolidationStatus {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Some(s) = self.core().consolidation_status().await
                && done(&s)
            {
                return s;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    fn core(&self) -> &Core {
        self.core.as_ref().expect("core is running")
    }

    async fn restore(&self, source: RestoreSource) {
        self.core()
            .restore_wallet(RestoreWallet {
                name: "w".into(),
                password: SecretString::new(PW.to_string()),
                source,
                birthday: None,
            })
            .await
            .unwrap_or_else(|e| panic!("restore_wallet: {e}"));
        // P6-X77-f1: the fixture stands for a SETTLED wallet — the tests
        // fund it synthetically and never run its first scan, so clear
        // the flag the restore wrote.
        settle_first_scan(&self.dir);
    }

    async fn unlock(&self) {
        self.core()
            .unlock(SecretString::new(PW.to_string()))
            .await
            .unwrap_or_else(|e| panic!("unlock: {e}"));
    }

    async fn hd(case: &str) -> Fx {
        let fx = Fx::start(case).await;
        fx.restore(RestoreSource::Mnemonic {
            words: WORDS.to_string(),
            passphrase: None,
        })
        .await;
        fx.unlock().await;
        fx
    }

    /// Words AND imported keys (`(key byte, compressed)` each).
    async fn mixed(case: &str, keys: &[(u8, bool)]) -> (Fx, Vec<Address>) {
        let wifs: Vec<(String, Address)> = keys.iter().map(|(b, c)| imported_key(*b, *c)).collect();
        let fx = Fx::start(case).await;
        let dump = dump_file(&fx.dir, &wifs);
        fx.restore(RestoreSource::DumpFile(dump)).await;
        fx.unlock().await;
        (fx, wifs.into_iter().map(|(_, a)| a).collect())
    }

    /// A fresh receive address (the first call gives index 0).
    async fn addr(&self) -> Address {
        self.core().receive_address(None).await
    }

    fn ledger(&self) -> Ledger {
        Ledger::open(wallet_path(&self.dir), Params::REGTEST).unwrap()
    }

    fn synthetic(&mut self, tx_type: u16, outputs: Vec<TxOut>) -> RawTx {
        self.seq += 1;
        RawTx {
            version: 1,
            tx_type,
            inputs: vec![TxIn {
                prev_out: OutPoint {
                    txid: Hash256::ZERO,
                    vout: self.seq,
                },
                script_sig: vec![],
                sequence: 0xFFFF_FFFF,
            }],
            outputs,
            nlocktime: 0,
            extra_payload: vec![],
        }
    }

    fn mine(&mut self, tx: RawTx) {
        let height = 100 + u64::from(self.seq);
        let mut ledger = self.ledger();
        ledger
            .apply(&LedgerEvent::Mined {
                tx,
                height,
                block_hash: Hash256::of(format!("consolidate-block-{}", self.seq).as_bytes()),
            })
            .unwrap();
        ledger
            .apply(&LedgerEvent::Tip {
                height,
                pow_verified_through: height,
                chainlocked_height: None,
            })
            .unwrap();
    }

    /// A new tip, nothing mined (P6-X36: walks a reward to its boundary).
    fn tip(&mut self, height: u64) {
        self.ledger()
            .apply(&LedgerEvent::Tip {
                height,
                pow_verified_through: height,
                chainlocked_height: None,
            })
            .unwrap();
    }

    fn record(&mut self, tx: &RawTx) -> Vec<OutPoint> {
        let txid = tx.txid();
        (0..tx.outputs.len())
            .map(|vout| {
                let op = OutPoint {
                    txid,
                    vout: vout as u32,
                };
                self.coins.insert(op, tx.outputs[vout].value);
                op
            })
            .collect()
    }

    /// One mined transaction paying `addr` one coin per amount.
    fn fund(&mut self, addr: &Address, amounts: &[u64]) -> Vec<OutPoint> {
        let script = p2pkh_script(addr);
        let tx = self.synthetic(
            0,
            amounts
                .iter()
                .map(|&value| TxOut {
                    value,
                    script: script.clone(),
                })
                .collect(),
        );
        let ops = self.record(&tx);
        self.mine(tx);
        ops
    }

    /// `count` coins of `amount`, mined in transactions of at most 200
    /// outputs (the ledger's cost grows with outputs per transaction), one
    /// tip at the end.
    fn fund_many(&mut self, addr: &Address, amount: u64, count: usize) {
        let script = p2pkh_script(addr);
        let mut ledger = self.ledger();
        let mut left = count;
        while left > 0 {
            let n = left.min(200);
            left -= n;
            let tx = self.synthetic(
                0,
                vec![
                    TxOut {
                        value: amount,
                        script: script.clone(),
                    };
                    n
                ],
            );
            self.record(&tx);
            ledger
                .apply(&LedgerEvent::Mined {
                    tx,
                    height: 100 + u64::from(self.seq),
                    block_hash: Hash256::of(format!("consolidate-block-{}", self.seq).as_bytes()),
                })
                .unwrap();
        }
        let height = 100 + u64::from(self.seq);
        ledger
            .apply(&LedgerEvent::Tip {
                height,
                pow_verified_through: height,
                chainlocked_height: None,
            })
            .unwrap();
    }

    /// An immature coin: a coinbase mined at the tip.
    fn fund_immature(&mut self, addr: &Address, amount: u64) -> OutPoint {
        let tx = self.synthetic(
            TX_TYPE_COINBASE,
            vec![TxOut {
                value: amount,
                script: p2pkh_script(addr),
            }],
        );
        let op = self.record(&tx)[0];
        self.mine(tx);
        op
    }

    /// An asset coin (0 RTM, asset script).
    fn fund_asset(&mut self, addr: &Address) -> OutPoint {
        let h = match addr {
            Address::P2pkh(h) => *h,
            other => panic!("P2PKH-only fixture: {other:?}"),
        };
        let t = AssetTransfer {
            asset_id: "111111111111111111111111111111111111111111111111111111111111f00d".into(),
            is_unique: false,
            unique_id: None,
            amount: 5 * 100_000_000,
        };
        let tx = self.synthetic(
            0,
            vec![TxOut {
                value: 0,
                script: Script::p2pkh_asset_transfer(h, &t)
                    .unwrap()
                    .as_bytes()
                    .to_vec(),
            }],
        );
        let op = self.record(&tx)[0];
        self.mine(tx);
        op
    }

    /// An own unconfirmed coin: our own broadcast, not mined.
    fn fund_pending(&mut self, addr: &Address, amount: u64) -> OutPoint {
        let tx = self.synthetic(
            0,
            vec![TxOut {
                value: amount,
                script: p2pkh_script(addr),
            }],
        );
        let op = self.record(&tx)[0];
        self.ledger()
            .apply(&LedgerEvent::OwnBroadcast { tx })
            .unwrap();
        op
    }

    /// An InstantSend-locked unconfirmed coin: a send could spend it, a
    /// round does not.
    fn fund_instant(&mut self, addr: &Address, amount: u64) -> OutPoint {
        let tx = self.synthetic(
            0,
            vec![TxOut {
                value: amount,
                script: p2pkh_script(addr),
            }],
        );
        let op = self.record(&tx)[0];
        let mut ledger = self.ledger();
        let txid = tx.txid();
        ledger
            .apply(&LedgerEvent::SeenUnconfirmed { tx, peers: 2 })
            .unwrap();
        ledger.apply(&LedgerEvent::InstantLocked { txid }).unwrap();
        op
    }

    fn freeze(&self, op: &OutPoint) {
        self.ledger().freeze_coin(&op.txid, op.vout).unwrap();
    }

    /// A mined transaction elsewhere spends `op`.
    fn spend_elsewhere(&mut self, op: OutPoint) {
        self.seq += 1;
        let tx = RawTx {
            version: 1,
            tx_type: 0,
            inputs: vec![TxIn {
                prev_out: op,
                script_sig: vec![],
                sequence: 0xFFFF_FFFF,
            }],
            outputs: vec![TxOut {
                value: 1_000,
                script: p2pkh_script(&foreign()),
            }],
            nlocktime: 0,
            extra_payload: vec![],
        };
        self.mine(tx);
    }

    async fn plan(&self, threshold: u64, to: Option<Address>) -> ConsolidationPlan {
        self.core()
            .plan_consolidation(threshold, to, RATE)
            .await
            .unwrap_or_else(|e| panic!("plan_consolidation: {e}"))
    }

    async fn confirm(&self, id: PlanId) -> Result<rl_core::api::RunId, CoreError> {
        self.core()
            .confirm_consolidation(id, SecretString::new(PW.to_string()))
            .await
    }
}

/// The fee of `size` bytes at 1 sat/vB.
fn fee_at_rate(size: usize) -> u64 {
    size as u64
}

/// A consolidation transaction's estimated size (the planner's formula).
fn est_size(input_bytes: usize, n_in: usize) -> usize {
    let prefix = if n_in < 253 { 1 } else { 3 };
    4 + prefix + input_bytes + 1 + 34 + 4
}

/// Each signed transaction on its own: one output to `dest`, ≥ dust; the
/// fee (inputs − output, the inputs' values from `values`) is the estimated
/// size × 1 sat/vB and covers the real size; under the size limit; at most
/// 600 inputs. Returns the fees.
fn check_signed(
    txs: &[RawTx],
    dest: &Address,
    values: &HashMap<OutPoint, u64>,
    sizes: &dyn Fn(&OutPoint) -> usize,
) -> Vec<u64> {
    let mut fees = Vec::new();
    for tx in txs {
        assert!(tx.inputs.len() <= 600, "{} inputs", tx.inputs.len());
        let real = serialize(tx).len();
        assert!(real < STANDARD_LIMIT, "{real} bytes");
        assert_eq!(tx.outputs.len(), 1, "one output, no change");
        assert_eq!(
            tx.outputs[0].script,
            p2pkh_script(dest),
            "pays the destination"
        );
        assert!(tx.outputs[0].value >= 546, "the output clears dust");
        let ins: u64 = tx
            .inputs
            .iter()
            .map(|i| *values.get(&i.prev_out).expect("a known input"))
            .sum();
        let fee = ins - tx.outputs[0].value;
        let bytes: usize = tx.inputs.iter().map(|i| sizes(&i.prev_out)).sum();
        let est = est_size(bytes, tx.inputs.len());
        assert_eq!(fee, fee_at_rate(est), "fee = estimated size × rate");
        assert!(
            fee >= real as u64,
            "the fee covers the real size ({real} B)"
        );
        fees.push(fee);
    }
    fees
}

fn inputs_of(txs: &[RawTx]) -> HashSet<OutPoint> {
    txs.iter()
        .flat_map(|t| t.inputs.iter().map(|i| i.prev_out))
        .collect()
}

// ---------------------------------------------------------------------------
// the acceptance lines

/// 1,500 mixed coins under 200 RTM ⇒ 3 transactions, each ≤ 600 inputs and
/// < 100,000 bytes, balanced, fee = size × rate, all to the destination.
#[tokio::test]
async fn fifteen_hundred_mixed_coins_make_three_balanced_transactions() {
    let mut fx = Fx::hd("fifteen-hundred").await;
    let first = fx.addr().await;
    let second = fx.addr().await;
    let amounts = |k: u64| -> Vec<u64> {
        (0..500)
            .map(|i| (i % 7 + 1) * RTM + i * 1_000 + k)
            .collect()
    };
    fx.fund(&first, &amounts(1));
    fx.fund(&second, &amounts(2));
    fx.fund(&first, &amounts(3));

    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!(plan.destination, first, "None = the first address");
    assert_eq!(plan.coins, 1_500);
    assert_eq!(plan.rounds.len(), 1, "every output clears 200 RTM");
    assert_eq!(plan.rounds[0].txs, 3);
    assert_eq!(plan.rounds[0].inputs, 1_500);
    assert_eq!(plan.result_coins, 3);
    assert_eq!(plan.fee_rate_sats_per_vb, 1);
    assert_eq!(plan.empty, None);
    let total: u64 = fx.coins.values().sum();
    assert_eq!(plan.total_in_sats, total);
    let id = plan.id.expect("a stored plan");

    let run = fx
        .confirm(id)
        .await
        .unwrap_or_else(|e| panic!("confirm: {e}"));
    let status = fx.core().consolidation_status().await.expect("a run");
    assert_eq!(status.progress.run, run);
    assert_eq!((status.progress.total, status.progress.rounds), (3, 1));
    assert!(
        status
            .txs
            .iter()
            .all(|t| t.state == ConsolidationTxState::Queued)
    );

    let txs = fx.core().consolidation_signed_txs().await;
    assert_eq!(txs.len(), 3);
    let fees = check_signed(&txs, &first, &fx.coins, &|_| 148);
    assert_eq!(fees.iter().sum::<u64>(), plan.total_fee_sats);
    // Balanced: input counts differ by at most one, outputs by at most the
    // largest coin.
    let counts: Vec<usize> = txs.iter().map(|t| t.inputs.len()).collect();
    assert!(
        counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 1,
        "{counts:?}"
    );
    let outs: Vec<u64> = txs.iter().map(|t| t.outputs[0].value).collect();
    let largest = fx.coins.values().max().copied().unwrap();
    assert!(
        outs.iter().max().unwrap() - outs.iter().min().unwrap() <= largest,
        "{outs:?}"
    );
    // Every coin exactly once.
    assert_eq!(
        inputs_of(&txs),
        fx.coins.keys().copied().collect::<HashSet<_>>()
    );
    for (tx, st) in txs.iter().zip(&status.txs) {
        assert_eq!(tx.txid(), st.txid);
    }
}

/// Untouched: coins ≥ threshold, immature, frozen, asset, unconfirmed.
#[tokio::test]
async fn coins_a_send_could_not_spend_or_over_the_threshold_stay_out() {
    let mut fx = Fx::hd("untouched").await;
    let a = fx.addr().await;
    let eligible = fx.fund(&a, &[RTM, 2 * RTM, 3 * RTM]);
    let big = fx.fund(&a, &[THRESHOLD])[0];
    let frozen = fx.fund(&a, &[4 * RTM])[0];
    fx.freeze(&frozen);
    let asset = fx.fund_asset(&a);
    let immature = fx.fund_immature(&a, 5 * RTM);
    let pending = fx.fund_pending(&a, 6 * RTM);
    let instant = fx.fund_instant(&a, 7 * RTM);

    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!(plan.coins, 3);
    assert_eq!(plan.total_in_sats, 6 * RTM);
    // P6-X44 C3: the pending coin on a receive address (not selectable)
    // counts as not confirmed yet too, beside the instant-locked one.
    assert_eq!(
        plan.skipped_unconfirmed, 2,
        "the instant-locked coin and the pending one"
    );
    fx.confirm(plan.id.unwrap()).await.unwrap();
    let used = inputs_of(&fx.core().consolidation_signed_txs().await);
    assert_eq!(used, eligible.iter().copied().collect::<HashSet<_>>());
    for op in [big, frozen, asset, immature, pending, instant] {
        assert!(!used.contains(&op), "{op:?} must stay untouched");
    }
}

/// P6-X36 (the owner, 11-26): a reward (coinbase: mining or smartnode reward,
/// operator fee) joins a round only at 101 confirmations, as Core's wallet
/// spends it — at 100 it stays out — and a 0-conf regular coin, plain or
/// InstantSend-locked, never joins, however long the reward waits.
#[tokio::test]
async fn a_reward_joins_at_101_confirmations_and_0_conf_coins_never() {
    let mut fx = Fx::hd("reward-101").await;
    let a = fx.addr().await;
    let eligible = fx.fund(&a, &[RTM, 2 * RTM]);
    let reward = fx.fund_immature(&a, 5 * RTM);
    // `mine` puts the reward at 100 + seq and the tip there: 1 confirmation.
    let mined = 100 + u64::from(fx.seq);
    let pending = fx.fund_pending(&a, 6 * RTM);
    let instant = fx.fund_instant(&a, 7 * RTM);

    fx.tip(mined + 99); // 100 confirmations
    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!(
        (plan.coins, plan.total_in_sats),
        (2, 3 * RTM),
        "100 confirmations: the reward stays out"
    );

    fx.tip(mined + 100); // 101 confirmations
    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!(
        (plan.coins, plan.total_in_sats),
        (3, 8 * RTM),
        "101 confirmations: the reward joins"
    );
    fx.confirm(plan.id.unwrap()).await.unwrap();
    let used = inputs_of(&fx.core().consolidation_signed_txs().await);
    let mut want: HashSet<OutPoint> = eligible.iter().copied().collect();
    want.insert(reward);
    assert_eq!(used, want);
    for op in [pending, instant] {
        assert!(!used.contains(&op), "{op:?}: a 0-conf coin never joins");
    }
}

/// Coins that cost at least their value to spend are counted, not used.
#[tokio::test]
async fn uneconomic_coins_are_counted() {
    let mut fx = Fx::hd("uneconomic").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, RTM]);
    fx.fund(&a, &[100, 148, 120]);
    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!(plan.coins, 2);
    assert_eq!(plan.skipped_uneconomic, 3);
}

/// P6-X61 C1: an unconfirmed coin too small to move counts as uneconomic,
/// not as "not confirmed yet" (what the run-again warning counts) — the
/// planner's own (an `Instant` coin) and an unlisted `Pending` one alike.
/// The coin worth moving still counts, and with this run's output under
/// the threshold it makes two inputs for a next run: the warning applies.
/// Red before the fix: 3 not confirmed yet, 0 uneconomic.
#[tokio::test]
async fn unconfirmed_dust_counts_as_uneconomic_not_unconfirmed() {
    let mut fx = Fx::hd("unconfirmed-dust").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, RTM]);
    // 148 bytes at 1 sat/vB: 148 sat or less costs its own value.
    fx.fund_pending(&a, 100);
    fx.fund_instant(&a, 120);
    fx.fund_pending(&a, 2 * RTM);
    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!(plan.coins, 2);
    assert_eq!(plan.skipped_unconfirmed, 1, "the coin worth moving only");
    assert_eq!(plan.skipped_uneconomic, 2, "the two unconfirmed dust coins");
    assert_eq!((plan.rounds.len(), plan.remaining_under_threshold), (1, 1));
    assert!(
        plan.run_again_after(),
        "the pending coin and this run's output make two inputs"
    );
}

/// 0 or 1 coin ⇒ `id: None` + the reason; nothing is stored.
#[tokio::test]
async fn zero_or_one_coin_plans_nothing() {
    let mut fx = Fx::hd("empty").await;
    let a = fx.addr().await;
    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!(
        (plan.id, plan.empty),
        (None, Some(ConsolidationEmpty::NoCoins))
    );
    assert!(plan.rounds.is_empty());
    fx.fund(&a, &[RTM]);
    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!(
        (plan.id, plan.empty),
        (None, Some(ConsolidationEmpty::OneCoin))
    );
    assert_eq!((plan.coins, plan.total_fee_sats), (0, 0));
    // A zero threshold is refused.
    let e = fx
        .core()
        .plan_consolidation(0, None, RATE)
        .await
        .unwrap_err();
    assert_eq!(e, CoreError::Other("Enter an amount above zero.".into()));
}

/// An uncompressed imported key's coin is a 180-byte input: the plan's fee
/// counts 180 for it, and the signed transaction (whose real size needs
/// it at 1 sat/vB) passes the last check.
#[tokio::test]
async fn an_uncompressed_coin_is_sized_180() {
    let (mut fx, imported) = Fx::mixed("uncompressed", &[(0x31, false)]).await;
    let unc = imported[0].clone();
    let hd = fx.addr().await;
    let unc_coins = fx.fund(&unc, &[RTM, 2 * RTM]);
    fx.fund(&hd, &[3 * RTM]);
    // The uncompressed imported address is an own destination.
    let to_unc = fx.plan(THRESHOLD, Some(unc.clone())).await;
    assert_eq!(to_unc.destination, unc);
    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!(plan.coins, 3);
    assert_eq!(plan.total_fee_sats, fee_at_rate(est_size(2 * 180 + 148, 3)));
    fx.confirm(plan.id.unwrap()).await.unwrap();
    let txs = fx.core().consolidation_signed_txs().await;
    let unc_set: HashSet<OutPoint> = unc_coins.into_iter().collect();
    check_signed(&txs, &plan.destination, &fx.coins, &|op| {
        if unc_set.contains(op) { 180 } else { 148 }
    });
}

/// Destination: the first address; an unused one (the same address twice,
/// also with 20 unused addresses handed out); a foreign one refused.
#[tokio::test]
async fn destination_first_unused_and_foreign() {
    let mut fx = Fx::hd("destination").await;
    let first = fx.addr().await;
    let second = fx.addr().await;
    fx.fund(&first, &[RTM]);
    fx.fund(&second, &[RTM, RTM]);
    assert_eq!(fx.plan(THRESHOLD, None).await.destination, first);

    let unused = fx.core().current_receive_address().await.unwrap();
    assert_eq!(
        fx.core().current_receive_address().await.unwrap(),
        unused,
        "same until paid"
    );
    assert!(unused != first && unused != second);
    let plan = fx.plan(THRESHOLD, Some(unused.clone())).await;
    assert_eq!(plan.destination, unused);

    // Hand out addresses until the 20-unused brake: "Unused address" still
    // works and plans.
    let mut n = 0;
    while fx.core().new_receive_address().await.is_ok() {
        n += 1;
        assert!(n < 30, "the brake must stop new addresses");
    }
    assert_eq!(fx.core().current_receive_address().await.unwrap(), unused);
    let plan = fx.plan(THRESHOLD, Some(unused.clone())).await;
    assert_eq!(plan.destination, unused);

    // A foreign address is refused (the stored plan stays).
    let e = fx
        .core()
        .plan_consolidation(THRESHOLD, Some(foreign()), RATE)
        .await
        .unwrap_err();
    assert_eq!(
        e,
        CoreError::Other("Choose one of this wallet's own addresses.".into())
    );

    fx.confirm(plan.id.unwrap()).await.unwrap();
    let txs = fx.core().consolidation_signed_txs().await;
    check_signed(&txs, &unused, &fx.coins, &|_| 148);
    // While the run is in progress, planning is refused.
    let e = fx
        .core()
        .plan_consolidation(THRESHOLD, None, RATE)
        .await
        .unwrap_err();
    assert_eq!(
        e,
        CoreError::Other("An input consolidation is already running.".into())
    );
}

impl Fx {
    /// Shut `old` down and start a fresh unlocked HD wallet.
    async fn hd_after(old: Fx, case: &str) -> Fx {
        drop(old);
        Fx::hd(case).await
    }
}

/// A wrong password keeps the plan; a lock drops it.
#[tokio::test]
async fn a_wrong_password_keeps_the_plan_and_a_lock_drops_it() {
    let mut fx = Fx::hd("password").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, RTM, RTM]);
    let id = fx.plan(THRESHOLD, None).await.id.unwrap();
    let e = fx
        .core()
        .confirm_consolidation(id, SecretString::new("Not-The-Password-9!".into()))
        .await
        .unwrap_err();
    assert_eq!(e, CoreError::WrongPassword);
    assert!(fx.core().consolidation_status().await.is_none());
    fx.confirm(id)
        .await
        .unwrap_or_else(|e| panic!("the plan survived: {e}"));

    let mut fx = Fx::hd_after(fx, "password-lock").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, RTM]);
    let id = fx.plan(THRESHOLD, None).await.id.unwrap();
    fx.core().lock().await;
    fx.unlock().await;
    assert_eq!(fx.confirm(id).await.unwrap_err(), CoreError::UnknownDraft);
}

/// The no-password confirm follows V17's rule: unlocked and an open window.
#[tokio::test]
async fn confirm_unlocked_follows_the_spending_window_rule() {
    let mut fx = Fx::hd("unlocked").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, RTM]);
    let id = fx.plan(THRESHOLD, None).await.id.unwrap();
    // The unlock opened a window; turning "Ask again before sending" off
    // and on again closes it. No window, no confirm, and the plan is kept.
    for on in [false, true] {
        let pw = SecretString::new(PW.into());
        fx.core().set_ask_again(on, pw, None).await.unwrap();
    }
    assert_eq!(
        fx.core()
            .confirm_consolidation_unlocked(id)
            .await
            .unwrap_err(),
        CoreError::SpendingWindowClosed
    );
    assert!(fx.core().consolidation_status().await.is_none());
    fx.core()
        .open_spending_window(SpendProof::Password(SecretString::new(PW.into())))
        .await
        .unwrap();
    let run = fx.core().confirm_consolidation_unlocked(id).await;
    assert!(run.is_ok(), "an open window confirms: {run:?}");
}

/// A second plan replaces the first.
#[tokio::test]
async fn a_second_plan_replaces_the_first() {
    let mut fx = Fx::hd("replace").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, RTM, RTM]);
    let p1 = fx.plan(THRESHOLD, None).await.id.unwrap();
    let p2 = fx.plan(THRESHOLD, None).await.id.unwrap();
    assert_ne!(p1, p2);
    assert_eq!(fx.confirm(p1).await.unwrap_err(), CoreError::UnknownDraft);
    fx.confirm(p2)
        .await
        .unwrap_or_else(|e| panic!("the newer plan confirms: {e}"));
}

/// A coin spent elsewhere between plan and confirm ⇒ nothing is signed, the
/// plan is gone, nothing stays reserved.
#[tokio::test]
async fn a_stale_coin_at_confirm_signs_nothing() {
    let mut fx = Fx::hd("stale").await;
    let a = fx.addr().await;
    let coins = fx.fund(&a, &[RTM, RTM, RTM]);
    let id = fx.plan(THRESHOLD, None).await.id.unwrap();
    fx.spend_elsewhere(coins[1]);
    let e = fx.confirm(id).await.unwrap_err();
    assert_eq!(
        e,
        CoreError::Other(
            "The coins changed since this plan was made. Nothing was sent. Review it again.".into()
        )
    );
    assert!(fx.core().consolidation_status().await.is_none());
    assert!(fx.core().consolidation_signed_txs().await.is_empty());
    assert_eq!(fx.confirm(id).await.unwrap_err(), CoreError::UnknownDraft);
    // Nothing is held: a new plan takes the two coins left.
    assert_eq!(fx.plan(THRESHOLD, None).await.coins, 2);
}

/// P6-X44 (one round per run): a two-round plan's confirm signs round 1
/// only. Every signed transaction spends wallet coins and nothing else (no
/// transaction of the run spends another one's output), the fees are round
/// 1's, and the run is a one-round run. Red on the base: four transactions
/// were signed, the fourth spending the first three.
#[tokio::test]
async fn a_two_round_plan_signs_round_one_only() {
    let mut fx = Fx::hd("two-rounds").await;
    let a = fx.addr().await;
    fx.fund(&a, &vec![RTM / 100; 650]);
    fx.fund(&a, &vec![RTM / 100; 650]);
    let plan = fx.plan(THRESHOLD, None).await;
    // The plan still shows both rounds (information for the user).
    assert_eq!(plan.rounds.len(), 2);
    assert_eq!((plan.rounds[0].txs, plan.rounds[1].txs), (3, 1));
    assert_eq!(plan.result_coins, 1);
    fx.confirm(plan.id.unwrap()).await.unwrap();
    let txs = fx.core().consolidation_signed_txs().await;
    assert_eq!(txs.len(), 3, "round 1 only is signed");
    // Wallet coins only: `check_signed` reads every input's value from the
    // funded coins and panics on any other outpoint.
    let fees = check_signed(&txs, &a, &fx.coins, &|_| 148);
    assert_eq!(fees.iter().sum::<u64>(), plan.rounds[0].fee_sats);
    assert_eq!(
        inputs_of(&txs),
        fx.coins.keys().copied().collect::<HashSet<_>>(),
        "every funded coin once, and no other outpoint"
    );
    let own: HashSet<Txid> = txs.iter().map(RawTx::txid).collect();
    assert!(
        inputs_of(&txs).iter().all(|op| !own.contains(&op.txid)),
        "no transaction of the run spends another one"
    );
    let status = fx.core().consolidation_status().await.unwrap();
    assert_eq!(
        status.txs.iter().map(|t| t.round).collect::<Vec<_>>(),
        vec![1, 1, 1]
    );
    assert_eq!(
        (
            status.progress.round,
            status.progress.rounds,
            status.progress.total
        ),
        (1, 1, 3)
    );
}

/// A lock right after confirm returns leaves the run intact; its coins stay
/// reserved, and a normal draft never selects a reserved coin.
#[tokio::test]
async fn a_lock_after_confirm_leaves_the_run_and_drafts_skip_reserved_coins() {
    let mut fx = Fx::hd("lock-reserved").await;
    let a = fx.addr().await;
    let small = fx.fund(&a, &[RTM, RTM, RTM]);
    let big = fx.fund(&a, &[THRESHOLD])[0];
    let send_all = SendRequest {
        to: foreign(),
        amount: SendAmount::Max,
        label: None,
        fee_rate_sats_per_vb: RATE,
        future: None,
    };
    // A draft made BEFORE the consolidation takes its coins.
    let early = fx.core().draft_send(send_all.clone()).await.unwrap();
    assert_eq!(early.inputs.len(), 4);

    let id = fx.plan(THRESHOLD, None).await.id.unwrap();
    let run = fx.confirm(id).await.unwrap();
    fx.core().lock().await;
    let status = fx
        .core()
        .consolidation_status()
        .await
        .expect("the run survives a lock");
    assert_eq!(status.progress.run, run);
    assert!(
        status
            .txs
            .iter()
            .all(|t| t.state == ConsolidationTxState::Queued)
    );
    fx.unlock().await;

    let d = fx.core().draft_send(send_all.clone()).await.unwrap();
    let ins: Vec<Address> = d.inputs.iter().filter_map(|v| v.address.clone()).collect();
    assert_eq!(
        d.inputs.len(),
        1,
        "only the coin over the threshold: {ins:?}"
    );
    assert_eq!(d.inputs[0].value_sats, Some(THRESHOLD));
    let _ = (small, big);

    // The early draft is lost (the lock dropped it); one made before the
    // confirm without a lock is stale instead.
    let mut fx = Fx::hd_after(fx, "reserved-stale").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, RTM, RTM]);
    let early = fx.core().draft_send(send_all).await.unwrap();
    let id = fx.plan(THRESHOLD, None).await.id.unwrap();
    fx.confirm(id).await.unwrap();
    let e = fx
        .core()
        .confirm(early.id, SecretString::new(PW.into()))
        .await
        .unwrap_err();
    assert_eq!(e, CoreError::Other("draft is stale: inputs changed".into()));
    // Stop drops every queued transaction and frees the coins. P6-V24b:
    // the runner's broadcast in flight finishes first (here it fails), and
    // its coins stay held until then.
    fx.until("the first broadcast", |_| fx.bc.entered().len() == 1)
        .await;
    fx.core().stop_consolidation().await.unwrap();
    fx.core().stop_consolidation().await.unwrap();
    let status = fx.core().consolidation_status().await.unwrap();
    assert_eq!(status.progress.end, None, "a broadcast is in flight");
    assert_eq!(
        fx.core()
            .plan_consolidation(THRESHOLD, None, RATE)
            .await
            .unwrap_err(),
        CoreError::Other("An input consolidation is already running.".into())
    );
    fx.bc.permits.close();
    let status = fx
        .until("the stopped end", |s| s.progress.end.is_some())
        .await;
    assert_eq!(status.progress.end, Some(ConsolidationEnd::Stopped));
    assert!(
        status
            .txs
            .iter()
            .all(|t| t.state == ConsolidationTxState::NotSent)
    );
    assert_eq!(fx.plan(THRESHOLD, None).await.coins, 3);
}

/// P6-X44 (one round per run; P6-V24b's runner): a two-round plan's confirm
/// sends exactly round 1's transactions and the run ends `Completed` with
/// the last broadcast, waiting for no block. A lock right after the confirm
/// does not stop it (no key is needed), and the runner sends the exact
/// bytes signed at confirm. Round 2 is never sent: not when round 1 is
/// sent, and not after round 1 is in a block. A second run finishes the
/// job: planned early it finds nothing (round 1's outputs are unconfirmed),
/// planned after the block it combines them.
/// Red on the base: four transactions were signed, the run did not end
/// after round 1, and the fourth went out after the block.
#[tokio::test]
async fn a_two_round_plan_sends_exactly_round_one_and_ends() {
    let mut fx = Fx::hd("runner").await;
    // The production wrapper: a sent transaction becomes an own row, so
    // the ledger holds its inputs and knows its output (unconfirmed).
    let _rec = Recorded::wire(&fx.bc);
    let a = fx.addr().await;
    fx.fund(&a, &vec![RTM / 100; 650]);
    fx.fund(&a, &vec![RTM / 100; 650]);
    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!((plan.rounds[0].txs, plan.rounds[1].txs), (3, 1));
    fx.confirm(plan.id.unwrap()).await.unwrap();

    // The first broadcast waits for a permit.
    fx.until("the first broadcast", |_| !fx.bc.entered().is_empty())
        .await;
    let signed = fx.core().consolidation_signed_txs().await;
    assert_eq!(signed.len(), 3, "round 1 only is signed");
    assert_eq!(fx.bc.entered(), signed[..1].to_vec());

    // Lock, then let the broadcasts through (more permits than round 1
    // needs): round 1 goes out and the run ends at once.
    fx.core().lock().await;
    fx.bc.permits.add_permits(10);
    let s = fx.until("the end", |s| s.progress.end.is_some()).await;
    assert_eq!(s.progress.end, Some(ConsolidationEnd::Completed));
    use ConsolidationTxState::Sent;
    let states: Vec<ConsolidationTxState> = s.txs.iter().map(|t| t.state).collect();
    assert_eq!(states, [Sent, Sent, Sent]);
    assert_eq!((s.progress.round, s.progress.rounds), (1, 1));
    assert_eq!((s.progress.sent, s.progress.total), (3, 3));
    assert_eq!(s.progress.coins_combined, 1300);
    assert_eq!(
        s.progress.next_block_eta_unix, None,
        "no block is waited for"
    );
    assert_eq!(
        fx.bc.sent(),
        signed,
        "the bytes signed at confirm, in plan order"
    );
    assert!(!fx.core().lock_status().unlocked, "sent while locked");

    // Running again early is safe: the ledger holds round 1's inputs (the
    // own-broadcast rows) and its outputs are not confirmed coins, so a new
    // plan has nothing to combine and nothing to confirm.
    fx.unlock().await;
    let early = fx.plan(THRESHOLD, None).await;
    assert_eq!((early.id, early.coins), (None, 0));
    assert!(early.rounds.is_empty());
    // C3: the summary counts round 1's three new outputs as not confirmed
    // yet (they are unspent `Pending` coins of the wallet under the
    // threshold), so the user sees why nothing is planned.
    assert_eq!(early.skipped_unconfirmed, 3, "round 1's outputs");

    // Round 1 in a block: still nothing more is sent by the ended run.
    for tx in &signed {
        fx.mine(tx.clone());
    }
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(fx.bc.entered(), signed, "round 2 is never sent");
    let s = fx.core().consolidation_status().await.unwrap();
    assert_eq!(s.txs.len(), 3);
    assert_eq!(s.progress.end, Some(ConsolidationEnd::Completed));

    // The second run: one transaction over round 1's three outputs.
    let again = fx.plan(THRESHOLD, None).await;
    assert_eq!(again.coins, 3);
    assert_eq!(again.skipped_unconfirmed, 0, "all three are in a block");
    assert_eq!(again.rounds.len(), 1);
    assert_eq!((again.rounds[0].txs, again.rounds[0].inputs), (1, 3));
    fx.confirm(again.id.unwrap()).await.unwrap();
    let s = fx
        .until("the second end", |s| s.progress.end.is_some())
        .await;
    assert_eq!(s.progress.end, Some(ConsolidationEnd::Completed));
    let second = fx.core().consolidation_signed_txs().await;
    assert_eq!(second.len(), 1);
    let parents: HashSet<OutPoint> = signed
        .iter()
        .map(|t| OutPoint {
            txid: t.txid(),
            vout: 0,
        })
        .collect();
    assert_eq!(inputs_of(&second), parents);
    assert_eq!(fx.bc.sent().len(), 4);
}

/// P6-X44 (closing review): a two-round plan's run that the network partly
/// refuses ends `Partial` after round 1, and running again early plans only
/// the refused transaction's coins. The recorder freed them; the sent
/// transactions' inputs stay held by their own-broadcast rows, and their
/// two outputs are not confirmed yet, so the summary counts them (C3).
/// The second run sends one transaction over exactly the refused coins.
/// Red with C3's count left out of the plan (0 not confirmed yet).
#[tokio::test]
async fn a_partly_refused_run_then_an_early_plan_takes_only_the_refused_coins() {
    let mut fx = Fx::hd("partial").await;
    let refuse = RefuseNth::wire(&fx.bc, 2);
    let a = fx.addr().await;
    fx.fund(&a, &vec![RTM / 100; 650]);
    fx.fund(&a, &vec![RTM / 100; 650]);
    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!((plan.rounds[0].txs, plan.rounds[1].txs), (3, 1));
    fx.bc.permits.add_permits(10);
    fx.confirm(plan.id.unwrap()).await.unwrap();
    let s = fx.until("the end", |s| s.progress.end.is_some()).await;
    assert_eq!(s.progress.end, Some(ConsolidationEnd::Partial));
    use ConsolidationTxState::{NotAccepted, Sent};
    let states: Vec<ConsolidationTxState> = s.txs.iter().map(|t| t.state).collect();
    assert_eq!(states, [Sent, NotAccepted, Sent]);
    assert_eq!((s.progress.sent, s.progress.total), (2, 3));
    let signed = fx.core().consolidation_signed_txs().await;
    let refused = refuse.refused.lock().unwrap().clone();
    assert_eq!(refused.as_ref(), Some(&signed[1]), "the second was refused");
    assert_eq!(fx.bc.sent(), [signed[0].clone(), signed[2].clone()]);
    let refused_coins = inputs_of(&signed[1..2]);

    // Early, before any block: the refused transaction's coins only.
    let early = fx.plan(THRESHOLD, None).await;
    assert_eq!(early.coins as usize, refused_coins.len());
    assert_eq!(
        early.skipped_unconfirmed, 2,
        "the two sent transactions' outputs"
    );
    assert_eq!(early.rounds.len(), 1);
    assert_eq!(early.rounds[0].txs, 1);
    fx.confirm(early.id.unwrap()).await.unwrap();
    let s = fx
        .until("the second end", |s| s.progress.end.is_some())
        .await;
    assert_eq!(s.progress.end, Some(ConsolidationEnd::Completed));
    let second = fx.core().consolidation_signed_txs().await;
    assert_eq!(second.len(), 1);
    assert_eq!(
        inputs_of(&second),
        refused_coins,
        "exactly the refused coins"
    );
    assert_eq!(fx.bc.sent().len(), 3);
}

/// A coin held by an in-flight confirm (P6-V33) cannot enter a plan.
#[tokio::test]
async fn a_coin_held_by_an_in_flight_confirm_stays_out_of_a_plan() {
    let mut fx = Fx::hd("in-flight").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, RTM, RTM]);
    let gate = Arc::new(Gate::default());
    rl_core::set_broadcaster(gate.clone()).unwrap();
    let d = fx
        .core()
        .draft_send(SendRequest {
            to: foreign(),
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: RATE,
            future: None,
        })
        .await
        .unwrap();
    let core = fx.core();
    let (sent, plan) = tokio::join!(core.confirm(d.id, SecretString::new(PW.into())), async {
        gate.entered.notified().await;
        let p = core.plan_consolidation(THRESHOLD, None, RATE).await;
        gate.release.notify_one();
        p
    });
    sent.unwrap();
    let plan = plan.unwrap();
    assert_eq!(
        (plan.coins, plan.empty),
        (0, Some(ConsolidationEmpty::NoCoins))
    );
}

/// Over the cap (100 transactions in round 1) ⇒ the rest is left for the
/// next run.
#[tokio::test]
async fn over_the_cap_leaves_the_rest_for_the_next_run() {
    let mut fx = Fx::hd("cap").await;
    let a = fx.addr().await;
    fx.fund_many(&a, RTM, 60_050);
    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!(plan.rounds[0].txs, 100);
    assert_eq!(plan.coins, 60_000);
    assert_eq!(plan.left_for_next_run, 50);
}

/// P6-V24a-R: the destination is proven by key before anything is signed.
/// The plan reads "Your first address" from its `addresses` row; with that
/// row changed behind the wallet's back the plan shows a stranger's
/// address, and the confirm refuses it: no key of this wallet pays it.
/// The same for the row passed as a chosen destination.
#[tokio::test]
async fn a_destination_no_wallet_key_pays_is_refused_at_confirm() {
    let mut fx = Fx::hd("forged-destination").await;
    let _first = fx.addr().await;
    let second = fx.addr().await;
    fx.fund(&second, &[RTM, RTM, RTM]);
    let stranger = foreign();
    let changed = rusqlite::Connection::open(wallet_path(&fx.dir))
        .unwrap()
        .execute(
            "UPDATE addresses SET address = ?1 WHERE chain = 0 AND derivation_index = 0",
            [stranger.display(&Params::REGTEST)],
        )
        .unwrap();
    assert_eq!(changed, 1, "the first address row");
    for to in [None, Some(stranger.clone())] {
        let plan = fx.plan(THRESHOLD, to).await;
        assert_eq!(plan.destination, stranger, "the plan reads the row");
        let e = fx.confirm(plan.id.unwrap()).await.unwrap_err();
        assert!(
            matches!(e, CoreError::Other(ref m) if m.contains("the destination is not an address of this wallet's keys")),
            "{e:?}"
        );
        assert!(fx.core().consolidation_status().await.is_none());
        assert!(fx.core().consolidation_signed_txs().await.is_empty());
    }
    // Nothing is held: a plan to a real address takes the three coins.
    assert_eq!(fx.plan(THRESHOLD, Some(second)).await.coins, 3);
}

/// P6-V24a-R: a coin held by an in-flight confirm (P6-V33) fails the
/// consolidation's own confirm too — the plan was made before that send
/// was confirmed, so only the re-check at confirm can see the hold.
#[tokio::test]
async fn a_coin_held_by_an_in_flight_confirm_fails_the_confirm() {
    let mut fx = Fx::hd("in-flight-confirm").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, RTM, RTM]);
    let gate = Arc::new(Gate::default());
    rl_core::set_broadcaster(gate.clone()).unwrap();
    let d = fx
        .core()
        .draft_send(SendRequest {
            to: foreign(),
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: RATE,
            future: None,
        })
        .await
        .unwrap();
    let plan = fx.plan(THRESHOLD, None).await;
    assert_eq!(plan.coins, 3, "a draft alone holds nothing");
    let id = plan.id.unwrap();
    let core = fx.core();
    let (sent, run) = tokio::join!(core.confirm(d.id, SecretString::new(PW.into())), async {
        gate.entered.notified().await;
        let r = core
            .confirm_consolidation(id, SecretString::new(PW.into()))
            .await;
        gate.release.notify_one();
        r
    });
    sent.unwrap();
    assert_eq!(
        run.unwrap_err(),
        CoreError::Other(
            "The coins changed since this plan was made. Nothing was sent. Review it again.".into()
        )
    );
    assert!(fx.core().consolidation_status().await.is_none());
    assert!(fx.core().consolidation_signed_txs().await.is_empty());
}

/// P6-V24a-R (finding 030): a coin frozen between the plan and the confirm
/// is no longer spendable — nothing is signed, and the next plan leaves
/// it out.
#[tokio::test]
async fn a_coin_frozen_after_the_plan_signs_nothing() {
    let mut fx = Fx::hd("frozen-late").await;
    let a = fx.addr().await;
    let coins = fx.fund(&a, &[RTM, RTM, RTM]);
    let id = fx.plan(THRESHOLD, None).await.id.unwrap();
    fx.freeze(&coins[0]);
    assert_eq!(
        fx.confirm(id).await.unwrap_err(),
        CoreError::Other(
            "The coins changed since this plan was made. Nothing was sent. Review it again.".into()
        )
    );
    assert!(fx.core().consolidation_signed_txs().await.is_empty());
    assert_eq!(fx.plan(THRESHOLD, None).await.coins, 2);
}

/// P6-V24b (the V24a review's note 1): a wallet switch ends the run. The
/// run lives in the closed wallet's Core, so the next wallet starts with
/// none; and a broadcast in flight across the switch writes nothing into
/// the next wallet when it returns (the runner thread's generation, checked
/// by the own-broadcast write under the slot lock).
#[tokio::test]
async fn a_wallet_switch_ends_the_run_and_the_next_wallet_gets_none_of_it() {
    let mut fx = Fx::hd("switch-a").await;
    let a_rec = Recorded::wire(&fx.bc);
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, RTM, RTM]);
    let id = fx.plan(THRESHOLD, None).await.id.unwrap();
    fx.confirm(id).await.unwrap();
    fx.until("the broadcast in flight", |_| fx.bc.entered().len() == 1)
        .await;
    let a_tx = fx.bc.entered()[0].txid();
    // Close wallet A with its broadcast still waiting (`Drop` closes the
    // stand-in), then open wallet B in another data folder.
    let a_bc = std::mem::replace(&mut fx.bc, Held::new());
    let mut fx = Fx::hd_after(fx, "switch-b").await;
    assert!(
        fx.core().consolidation_status().await.is_none(),
        "wallet B starts with no run"
    );
    let b = fx.addr().await;
    fx.fund(&b, &[RTM, RTM]);
    assert_eq!(
        fx.plan(THRESHOLD, None).await.coins,
        2,
        "wallet B plans: nothing is running"
    );
    // A's broadcast returns now, with B's Core in the slot.
    a_bc.permits.add_permits(1);
    wait_for("A's broadcast to return", || a_rec.done() == 1).await;
    assert_eq!(a_bc.sent().len(), 1);
    assert!(
        fx.ledger().status_of(&a_tx).unwrap().is_none(),
        "A's transaction is not in B's ledger"
    );
    assert!(fx.core().consolidation_status().await.is_none());
    assert!(
        fx.bc.entered().is_empty(),
        "B's broadcaster saw nothing of A's"
    );
    a_bc.permits.close();
}

/// P6-V24b (the V24a review's note 2): from Queued to Sent a run's coin is
/// never free for a draft. While its transaction is queued or in flight it
/// is reserved; the RecordingBroadcaster writes the ledger's own-broadcast
/// row (the hold) before it sends (P6-X01, closing-review finding 103: a
/// kill mid-broadcast must not forget the transaction), and only after it
/// returns is the transaction Sent and its coins out of the reserved set.
#[tokio::test]
async fn a_coin_is_reserved_until_sent_and_held_by_the_ledger_after() {
    let mut fx = Fx::hd("queued-to-sent").await;
    let rec = Recorded::wire(&fx.bc);
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, RTM, RTM]);
    fx.fund(&a, &[THRESHOLD]);
    let send_all = SendRequest {
        to: foreign(),
        amount: SendAmount::Max,
        label: None,
        fee_rate_sats_per_vb: RATE,
        future: None,
    };
    let id = fx.plan(THRESHOLD, None).await.id.unwrap();
    fx.confirm(id).await.unwrap();

    // In flight: still Queued, so reserved; the ledger's row is there
    // already (P6-X01: recorded before the broadcast).
    fx.until("the broadcast in flight", |_| fx.bc.entered().len() == 1)
        .await;
    let txid = fx.bc.entered()[0].txid();
    let s = fx.core().consolidation_status().await.unwrap();
    assert_eq!(s.txs[0].state, ConsolidationTxState::Queued);
    assert!(
        fx.ledger().status_of(&txid).unwrap().is_some(),
        "the own-broadcast row is written before the broadcast"
    );
    let d = fx.core().draft_send(send_all.clone()).await.unwrap();
    assert_eq!(
        d.inputs
            .iter()
            .filter(|v| v.value_sats == Some(RTM))
            .count(),
        0,
        "a coin in flight is reserved"
    );

    // Sent: out of the reserved set, and the ledger's row is already there.
    fx.bc.permits.add_permits(1);
    fx.until("Sent", |s| s.txs[0].state == ConsolidationTxState::Sent)
        .await;
    assert!(
        fx.ledger().status_of(&txid).unwrap().is_some(),
        "the own-broadcast row stays once the transaction is Sent"
    );
    assert_eq!(rec.done(), 1);
    let d = fx.core().draft_send(send_all).await.unwrap();
    assert_eq!(
        d.inputs
            .iter()
            .filter(|v| v.value_sats == Some(RTM))
            .count(),
        0,
        "a Sent coin is held by the ledger"
    );
    assert!(
        d.inputs.iter().any(|v| v.value_sats == Some(THRESHOLD)),
        "the free coin is still spendable"
    );
}
