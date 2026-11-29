//! P6-V08a (finding 068 item 4): golden tests over the four draft paths.
//!
//! `draft_send`, `draft_send_max`, `draft_asset_send` and `sweep_imported`
//! share four copy-pasted blocks. Card V08b folds them into one shared
//! builder; these tests prove the fold changes nothing a caller can see.
//! Each case drives the PUBLIC API only (`draft_send`, `draft_asset_send`,
//! `sweep`, `confirm`) over fixed keys and synthetic ledger rows, and writes
//! one text dump:
//! - every field of the returned `Draft` (scripts in hex), or the error's
//!   `Debug` form (the variant and its fields; an `Other` carries its whole
//!   sentence there). The `Display` sentences of the typed variants live in
//!   `api.rs`, which no draft path writes, so they are not dumped;
//! - what the call persisted (the per-chain counters and new `addresses`
//!   rows), so "nothing is persisted at draft time" is pinned too;
//! - after `confirm`: the signed transaction (txid, size, and the raw hex
//!   when it is small). The capturing broadcaster sits behind
//!   `RecordingBroadcaster`, as in production, so a confirmed send holds
//!   its inputs and its change is the wallet's own pending coin.
//!
//! The dump is compared byte for byte with
//! `tests/golden/send/<case>.txt`. `RL_BLESS=1` rewrites the files; they
//! were written from the code BEFORE the refactor (card V08a) and the
//! refactor's diff holds none of them (card V08b).
//!
//! Every case passes an explicit fee rate, or stores one in the wallet
//! settings, except the four `*_default_rate` cases: a change of the
//! default preset (finding 004) then touches only those four files.
//!
//! Keys: the published all-zero BIP39 vector, the pinned regtest dump in
//! `test-vectors/keys/`, and WIFs built at run time from fixed bytes. None
//! is a secret (AGENTS rule 8), and the dumps hold public data only.
//!
//! `Core` keeps one runtime in a process-wide slot, so every case holds
//! the module lock for its whole body and shuts its core down, also when
//! it panics (`Fx`'s `Drop`).

#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use rl_core::api::{
    AssetSendRequest, Core, CoreConfig, CoreError, Draft, DraftId, FutureParams, LongLockOverride,
    RestoreSource, RestoreWallet, ScriptView, SecretString, SendAmount, SendRequest,
};
use rl_core::asset_meta::{CachedMeta, MetaSource, cache_upsert};
use rl_core::broadcast::Broadcaster;
use rl_core::{Address, Chain, Params};
use rl_primitives::address::{wif_encode, wif_parse};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::script::Script;
use rl_primitives::tx::{AssetTransfer, OutPoint, RawTx, TxIn, TxOut, Txid};
use rl_wallet::keys::ImportedAccount;
use rl_wallet::ledger::{Ledger, LedgerEvent};

/// One RTM in satoshi.
const RTM: u64 = 100_000_000;
/// One asset unit in base units.
const UNIT: i64 = 100_000_000;
/// The vault password of every wallet here. It meets the v1 password rule
/// (finding 064), so that card does not have to touch this file.
const PW: &str = "Golden-Test-1!";
/// The canonical BIP39 test vector (all-zero entropy).
const WORDS: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
/// 64-hex asset ids (display hex of creating NewAsset txids).
const FUNGIBLE: &str = "111111111111111111111111111111111111111111111111111111111111f00d";
const UNIQUE: &str = "222222222222222222222222222222222222222222222222222222222222e202";
/// `TxType::Coinbase` on the wire (rl-wallet's ledger flags such coins
/// immature until 101 confirmations, P6-X36).
const TX_TYPE_COINBASE: u16 = 5;
/// Signed transactions up to this size are dumped as hex; larger ones by
/// txid and size only (the txid commits to every byte).
const RAW_HEX_MAX: usize = 2_000;
/// A draft side (inputs or outputs) with more rows than this is dumped as
/// its count, its first and last row and a digest of every row.
const ROWS_MAX: usize = 20;

/// Serializes every case: one `Core` runtime per process.
static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

// ---------------------------------------------------------------------------
// dump helpers

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| "-".to_string(), |x| x.to_string())
}

fn view_line(v: &ScriptView) -> String {
    format!(
        "address={} value={} ours={} asset={} script={}",
        opt(v.address.as_ref().map(|a| a.display(&Params::REGTEST))),
        opt(v.value_sats),
        v.is_ours,
        v.asset
            .as_ref()
            .map_or_else(|| "-".to_string(), |a| format!("{a:?}")),
        hex(&v.script),
    )
}

/// Dump one side of a draft: every row, or a digest of them when there are
/// more than [`ROWS_MAX`].
fn dump_views(out: &mut String, side: &str, views: &[ScriptView]) {
    let lines: Vec<String> = views.iter().map(view_line).collect();
    if lines.len() <= ROWS_MAX {
        for (i, line) in lines.iter().enumerate() {
            let _ = writeln!(out, "{side} {i}: {line}");
        }
        return;
    }
    let last = lines.len() - 1;
    let _ = writeln!(out, "{side}s: {} rows", lines.len());
    let _ = writeln!(out, "{side} 0: {}", lines[0]);
    let _ = writeln!(out, "{side} {last}: {}", lines[last]);
    let _ = writeln!(
        out,
        "{side}s digest: {}",
        hex(Hash256::of(
            lines
                .join(
                    "
"
                )
                .as_bytes()
        )
        .as_bytes())
    );
}

fn serialize(tx: &RawTx) -> Vec<u8> {
    let mut e = Encoder::new();
    tx.encode(&mut e).unwrap();
    e.finish()
}

/// What a call persisted: the per-chain counters and the `addresses` rows.
#[derive(Clone, Default, PartialEq, Eq)]
struct Persisted {
    counters: BTreeMap<String, String>,
    addresses: BTreeSet<(i64, i64, String)>,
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

fn open_db(dir: &Path) -> Option<rusqlite::Connection> {
    let path = wallet_path(dir);
    if !path.exists() {
        return None;
    }
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    Some(conn)
}

fn persisted(dir: &Path) -> Persisted {
    let Some(conn) = open_db(dir) else {
        return Persisted::default();
    };
    let mut p = Persisted::default();
    let mut stmt = conn
        .prepare("SELECT key, value FROM settings WHERE key LIKE 'counter/%'")
        .unwrap();
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap();
    for row in rows {
        let (k, v) = row.unwrap();
        p.counters.insert(k, v);
    }
    let mut stmt = conn
        .prepare("SELECT chain, derivation_index, address FROM addresses")
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .unwrap();
    for row in rows {
        p.addresses.insert(row.unwrap());
    }
    p
}

/// Compare `got` with the golden file of `case` (or write it under
/// `RL_BLESS=1`).
fn check(case: &str, got: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join("send")
        .join(format!("{case}.txt"));
    if std::env::var_os("RL_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "golden file {} is missing ({e}); write it with RL_BLESS=1",
            path.display()
        )
    });
    if want == got {
        return;
    }
    let (mut w, mut g) = (want.lines(), got.lines());
    let mut n = 1;
    loop {
        match (w.next(), g.next()) {
            (Some(a), Some(b)) if a == b => n += 1,
            (a, b) => panic!(
                "golden {case} differs at line {n}:\n  want: {}\n  got:  {}",
                a.unwrap_or("<end of file>"),
                b.unwrap_or("<end of file>")
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// fixtures

/// A broadcaster that records the signed tx and reports success.
#[derive(Default)]
struct Capture(Mutex<Vec<RawTx>>);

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

fn h160(addr: &Address) -> Hash160 {
    match addr {
        Address::P2pkh(h) => *h,
        other => panic!("P2PKH-only fixture: {other:?}"),
    }
}

/// An address no wallet here owns.
fn foreign() -> Address {
    Address::p2pkh(Hash160::of(&[0xAB_u8; 20]))
}

/// A regtest WIF for a fixed 32-byte key (a test constant, never a real
/// secret) and its P2PKH address in the given compression form.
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

/// A `dumpwallet` file: the pinned regtest node capture's HD section
/// (`test-vectors/keys/regtest_derivation.json`, read at run time) plus one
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

/// One case: a started core on a fresh data dir, plus the dump so far.
struct Fx {
    core: Option<Core>,
    dir: PathBuf,
    out: String,
    /// Funding txs fed so far (makes each synthetic txid distinct).
    seq: u32,
    /// The persisted state after the previous step.
    base: Persisted,
    _guard: tokio::sync::MutexGuard<'static, ()>,
}

impl Drop for Fx {
    /// A case that panics must not leave its runtime in the process slot.
    fn drop(&mut self) {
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
    /// A started core with NO wallet.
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
            "rl-send-golden-{case}-{}-{nanos}",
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
        Fx {
            core: Some(core),
            dir,
            out: String::new(),
            seq: 0,
            base: Persisted::default(),
            _guard: guard,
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
        // P6-X77-f1: settled-wallet fixture — clear the flag the restore
        // wrote (the tests fund synthetically, never run the first scan).
        settle_first_scan(&self.dir);
    }

    async fn unlock(&self) {
        self.core()
            .unlock(SecretString::new(PW.to_string()))
            .await
            .unwrap_or_else(|e| panic!("unlock: {e}"));
    }

    /// An unlocked wallet from the BIP39 test vector.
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

    /// An unlocked wallet that holds ONE imported key and no words.
    async fn wif(case: &str, key_byte: u8, compressed: bool) -> (Fx, Address) {
        let (wif, addr) = imported_key(key_byte, compressed);
        let fx = Fx::start(case).await;
        fx.restore(RestoreSource::Wif(wif)).await;
        fx.unlock().await;
        (fx, addr)
    }

    /// An unlocked wallet with words AND imported keys (`(key byte,
    /// compressed)` each); returns the imported addresses in that order.
    async fn mixed(case: &str, keys: &[(u8, bool)]) -> (Fx, Vec<Address>) {
        let wifs: Vec<(String, Address)> = keys.iter().map(|(b, c)| imported_key(*b, *c)).collect();
        let fx = Fx::start(case).await;
        let dump = dump_file(&fx.dir, &wifs);
        fx.restore(RestoreSource::DumpFile(dump)).await;
        fx.unlock().await;
        (fx, wifs.into_iter().map(|(_, a)| a).collect())
    }

    /// The next fresh receive address of the wallet.
    async fn addr(&self) -> Address {
        self.core().receive_address(None).await
    }

    /// Store the wallet's default fee rate (sat/vB).
    async fn set_fee(&self, rate: Option<u32>) {
        let mut s = self.core().settings().await.unwrap();
        s.fee_rate_sats_per_vb = rate;
        self.core().set_settings(s).await.unwrap();
    }

    fn note(&mut self, text: &str) {
        let _ = writeln!(self.out, "# {text}");
    }

    // -- ledger ------------------------------------------------------------

    /// Record `outputs` as one mined transaction of type `tx_type`.
    fn feed(&mut self, tx_type: u16, outputs: Vec<TxOut>) -> Txid {
        self.seq += 1;
        let tx = RawTx {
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
        };
        let height = 100 + u64::from(self.seq);
        let mut ledger = Ledger::open(wallet_path(&self.dir), Params::REGTEST).unwrap();
        ledger
            .apply(&LedgerEvent::Mined {
                tx: tx.clone(),
                height,
                block_hash: Hash256::of(format!("golden-block-{}", self.seq).as_bytes()),
            })
            .unwrap();
        ledger
            .apply(&LedgerEvent::Tip {
                height,
                pow_verified_through: height,
                chainlocked_height: None,
            })
            .unwrap();
        tx.txid()
    }

    /// One mined transaction paying `addr` one coin per amount.
    fn fund(&mut self, addr: &Address, amounts: &[u64]) -> Txid {
        let script = p2pkh_script(addr);
        self.feed(
            0,
            amounts
                .iter()
                .map(|&value| TxOut {
                    value,
                    script: script.clone(),
                })
                .collect(),
        )
    }

    /// An immature coin: a coinbase mined at the tip.
    fn fund_immature(&mut self, addr: &Address, amount: u64) -> Txid {
        let script = p2pkh_script(addr);
        self.feed(
            TX_TYPE_COINBASE,
            vec![TxOut {
                value: amount,
                script,
            }],
        )
    }

    /// One mined transaction paying `addr` one asset coin per transfer.
    fn fund_asset(&mut self, addr: &Address, transfers: &[AssetTransfer]) -> Txid {
        let h = h160(addr);
        self.feed(
            0,
            transfers
                .iter()
                .map(|t| TxOut {
                    value: 0,
                    script: Script::p2pkh_asset_transfer(h, t)
                        .unwrap()
                        .as_bytes()
                        .to_vec(),
                })
                .collect(),
        )
    }

    fn freeze(&self, txid: &Txid, vout: u32) {
        Ledger::open(wallet_path(&self.dir), Params::REGTEST)
            .unwrap()
            .freeze_coin(txid, vout)
            .unwrap();
    }

    /// Record a mined transaction that spends `txid:vout` (pays a foreign
    /// address): the coin is gone from the wallet.
    fn spend_elsewhere(&mut self, txid: Txid, vout: u32) {
        self.seq += 1;
        let tx = RawTx {
            version: 1,
            tx_type: 0,
            inputs: vec![TxIn {
                prev_out: OutPoint { txid, vout },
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
        let height = 100 + u64::from(self.seq);
        let mut ledger = Ledger::open(wallet_path(&self.dir), Params::REGTEST).unwrap();
        ledger
            .apply(&LedgerEvent::Mined {
                tx,
                height,
                block_hash: Hash256::of(format!("golden-block-{}", self.seq).as_bytes()),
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

    /// One asset-metadata cache row.
    fn meta(&self, asset_id: &str, decimals: Option<u8>, unique: bool, source: MetaSource) {
        let conn = open_db(&self.dir).expect("wallet db");
        cache_upsert(
            &conn,
            &CachedMeta {
                asset_id: asset_id.into(),
                name: "golden".into(),
                decimals,
                unique,
                reference_hash: None,
                source,
            },
        )
        .unwrap();
    }

    /// Seed spork 22 (the futures fee) into the SPV chain store, the way
    /// the sporks phase does. 25,700 = 100 RTM, active.
    fn seed_spork22(&self, value: i64) {
        let chain_dir = self.dir.join("regtest");
        std::fs::create_dir_all(&chain_dir).unwrap();
        let conn = rusqlite::Connection::open(chain_dir.join("chain.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sporks (name TEXT PRIMARY KEY, value INTEGER NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO sporks (name, value) VALUES ('10021', ?1)",
            rusqlite::params![value],
        )
        .unwrap();
    }

    // -- steps -------------------------------------------------------------

    /// Start of the steps: what is persisted so far is the baseline.
    fn mark(&mut self) {
        self.base = persisted(&self.dir);
    }

    /// What the last step persisted, against the previous step.
    fn dump_persisted(&mut self) {
        let now = persisted(&self.dir);
        if now == self.base {
            self.out.push_str("persisted: unchanged\n");
        } else {
            self.out.push_str("persisted:\n");
            for (k, v) in &now.counters {
                if self.base.counters.get(k) != Some(v) {
                    let _ = writeln!(self.out, "  {k}: {} -> {v}", opt(self.base.counters.get(k)));
                }
            }
            for (chain, index, address) in now.addresses.difference(&self.base.addresses) {
                let _ = writeln!(
                    self.out,
                    "  + address chain={chain} index={index} {address}"
                );
            }
        }
        self.base = now;
    }

    /// Dump one draft call's result.
    fn draft(&mut self, label: &str, r: Result<Draft, CoreError>) -> Option<DraftId> {
        let _ = writeln!(self.out, "\n== {label}");
        let id = match &r {
            Ok(d) => {
                let _ = writeln!(self.out, "draft id: {}", d.id.0);
                dump_views(&mut self.out, "input", &d.inputs);
                dump_views(&mut self.out, "output", &d.outputs);
                let _ = writeln!(self.out, "miner_fee_sats: {}", d.miner_fee_sats);
                let _ = writeln!(self.out, "special_fee_sats: {}", opt(d.special_fee_sats));
                let _ = writeln!(self.out, "size_bytes: {}", d.size_bytes);
                let _ = writeln!(self.out, "change_index: {}", opt(d.change_index));
                let _ = writeln!(
                    self.out,
                    "asset_change_index: {}",
                    opt(d.asset_change_index)
                );
                for w in &d.warnings {
                    let _ = writeln!(self.out, "warning: {w}");
                }
                Some(d.id)
            }
            Err(e) => {
                self.dump_error(e);
                None
            }
        };
        self.dump_persisted();
        id
    }

    fn dump_error(&mut self, e: &CoreError) {
        let _ = writeln!(self.out, "error: {e:?}");
    }

    async fn send(
        &mut self,
        label: &str,
        to: Address,
        amount: SendAmount,
        rate: Option<u32>,
    ) -> Option<DraftId> {
        self.send_req(
            label,
            SendRequest {
                to,
                amount,
                label: None,
                fee_rate_sats_per_vb: rate,
                future: None,
            },
        )
        .await
    }

    async fn send_req(&mut self, label: &str, req: SendRequest) -> Option<DraftId> {
        let r = self.core().draft_send(req).await;
        self.draft(label, r)
    }

    async fn asset(
        &mut self,
        label: &str,
        to: Address,
        asset_id: &str,
        amount: i64,
        unique_ids: &[u64],
        rate: Option<u32>,
    ) -> Option<DraftId> {
        let r = self
            .core()
            .draft_asset_send(AssetSendRequest {
                to,
                asset_id: asset_id.into(),
                amount,
                unique_ids: unique_ids.to_vec(),
                fee_rate_sats_per_vb: rate,
            })
            .await;
        self.draft(label, r)
    }

    async fn sweep(&mut self, label: &str, to_internal: bool) -> Option<DraftId> {
        let r = self.core().sweep(to_internal).await;
        self.draft(label, r)
    }

    /// Confirm `id` through a capturing broadcaster and dump the outcome.
    async fn confirm_with(&mut self, label: &str, id: DraftId, password: &str) {
        let _ = writeln!(self.out, "\n== {label}");
        let cap = Arc::new(Capture::default());
        rl_core::set_broadcaster(Arc::new(rl_core::RecordingBroadcaster::new(cap.clone())))
            .unwrap();
        let r = self
            .core()
            .confirm(id, SecretString::new(password.to_string()))
            .await;
        match r {
            Ok(txid) => {
                let txs = cap.0.lock().unwrap();
                assert_eq!(txs.len(), 1, "one broadcast per confirm");
                let raw = serialize(&txs[0]);
                assert_eq!(txs[0].txid(), txid, "confirm returns the broadcast tx's id");
                let _ = writeln!(self.out, "txid: {txid}");
                let _ = writeln!(self.out, "signed size: {}", raw.len());
                let _ = writeln!(self.out, "tx type: {}", txs[0].tx_type);
                if raw.len() <= RAW_HEX_MAX {
                    let _ = writeln!(self.out, "raw: {}", hex(&raw));
                }
            }
            Err(e) => {
                assert!(
                    cap.0.lock().unwrap().is_empty(),
                    "a failed confirm broadcasts nothing"
                );
                self.dump_error(&e);
            }
        }
        self.dump_persisted();
    }

    async fn confirm(&mut self, label: &str, id: Option<DraftId>) {
        match id {
            Some(id) => self.confirm_with(label, id, PW).await,
            None => {
                let _ = writeln!(self.out, "\n== {label}\nno draft to confirm");
            }
        }
    }

    /// Shut the core down, then compare the dump with the golden file.
    async fn finish(mut self, case: &str) {
        if let Some(core) = self.core.take() {
            core.shutdown().await;
        }
        let out = std::mem::take(&mut self.out);
        check(case, out.trim_start_matches('\n'));
    }
}

fn fungible(amount: i64) -> AssetTransfer {
    AssetTransfer {
        asset_id: FUNGIBLE.into(),
        is_unique: false,
        unique_id: None,
        amount,
    }
}

fn unique(first_id: u64, count: i64) -> AssetTransfer {
    AssetTransfer {
        asset_id: UNIQUE.into(),
        is_unique: true,
        unique_id: Some(first_id),
        amount: count * UNIT,
    }
}

fn future(maturity: Option<i32>, lock_time: Option<i32>) -> FutureParams {
    FutureParams {
        maturity,
        lock_time,
        long_lock: LongLockOverride::None,
        updatable_by_destination: false,
    }
}

// ---------------------------------------------------------------------------
// draft_send

#[tokio::test]
async fn send_change() {
    let mut fx = Fx::hd("send_change").await;
    let a = fx.addr().await;
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::Sats(RTM), Some(2))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_change").await;
}

#[tokio::test]
async fn send_exact() {
    let mut fx = Fx::hd("send_exact").await;
    let a = fx.addr().await;
    // One input, one output is 192 bytes: this coin pays amount + fee exactly.
    fx.fund(&a, &[100_192, 7 * RTM]);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::Sats(100_000), Some(1))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_exact").await;
}

#[tokio::test]
async fn send_subdust_change() {
    let mut fx = Fx::hd("send_subdust_change").await;
    let a = fx.addr().await;
    fx.fund(&a, &[100_500]);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::Sats(100_000), Some(1))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_subdust_change").await;
}

/// P6-V37 (finding 029 item 4): the coin covers the TWO-output fee with
/// nothing to spare, so no change is made; the miner still gets 34 sat
/// beyond the quoted one-output fee, and the draft says so.
#[tokio::test]
async fn send_subdust_change_zero_surplus() {
    let mut fx = Fx::hd("send_subdust_change_zero_surplus").await;
    let a = fx.addr().await;
    // 1 input, 2 outputs is 226 bytes at 1 sat/vB.
    fx.fund(&a, &[100_226]);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::Sats(100_000), Some(1))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_subdust_change_zero_surplus").await;
}

/// P6-V37 (finding 029 item 5): 100,193 alone pays 100,000 + the 192-sat
/// one-output fee; the 1,000 coin is not added for a change output.
#[tokio::test]
async fn send_one_coin_pays_without_top_up() {
    let mut fx = Fx::hd("send_one_coin_pays_without_top_up").await;
    let a = fx.addr().await;
    fx.fund(&a, &[100_193, 1_000]);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::Sats(100_000), Some(1))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_one_coin_pays_without_top_up").await;
}

/// P6-V37 (finding 029 item 3): of the two exact subsets for a 4,000 sat
/// fee-included total at 8 sat/vB, 2,700 + 700 + 600 would leave the
/// recipient 96 sat (under dust); 2,100 + 1,900 leaves 1,280.
#[tokio::test]
async fn send_fee_included_exact_that_pays() {
    let mut fx = Fx::hd("send_fee_included_exact_that_pays").await;
    let a = fx.addr().await;
    fx.fund(&a, &[2_700, 2_100, 1_900, 700, 600]);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::FeeIncluded(4_000), Some(8))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_fee_included_exact_that_pays").await;
}

/// P6-V37 (Addendum-1 B): fourteen small coins sum to the 10,000 sat
/// total exactly, but their fee at 5 sat/vB (10,580) is more than the
/// total; the 20,000 coin pays 1,130 with 10,000 change.
#[tokio::test]
async fn send_fee_included_one_coin_beats_many() {
    let mut fx = Fx::hd("send_fee_included_one_coin_beats_many").await;
    let a = fx.addr().await;
    let mut amounts = vec![20_000, 3_500];
    amounts.extend([500u64; 13]);
    fx.fund(&a, &amounts);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::FeeIncluded(10_000), Some(5))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_fee_included_one_coin_beats_many").await;
}

#[tokio::test]
async fn send_many_inputs() {
    let mut fx = Fx::hd("send_many_inputs").await;
    let (a, b) = (fx.addr().await, fx.addr().await);
    fx.fund(&a, &[RTM, 3 * RTM, 2 * RTM]);
    fx.fund(&b, &[2 * RTM, RTM / 2]);
    fx.mark();
    let d = fx
        .send(
            "draft",
            foreign(),
            SendAmount::Sats(6 * RTM + RTM / 4),
            Some(3),
        )
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_many_inputs").await;
}

#[tokio::test]
async fn send_to_own_address() {
    let mut fx = Fx::hd("send_to_own_address").await;
    let (a, own) = (fx.addr().await, fx.addr().await);
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    let d = fx.send("draft", own, SendAmount::Sats(RTM), Some(2)).await;
    fx.confirm("confirm", d).await;
    fx.finish("send_to_own_address").await;
}

#[tokio::test]
async fn send_fee_included_change() {
    let mut fx = Fx::hd("send_fee_included_change").await;
    let a = fx.addr().await;
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::FeeIncluded(RTM), Some(2))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_fee_included_change").await;
}

#[tokio::test]
async fn send_fee_included_exact() {
    let mut fx = Fx::hd("send_fee_included_exact").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM]);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::FeeIncluded(RTM), Some(1))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_fee_included_exact").await;
}

#[tokio::test]
async fn send_fee_included_refusals() {
    let mut fx = Fx::hd("send_fee_included_refusals").await;
    let a = fx.addr().await;
    fx.fund(&a, &[10_000]);
    fx.seed_spork22(25_700);
    fx.mark();
    fx.send(
        "recipient share under dust",
        foreign(),
        SendAmount::FeeIncluded(700),
        Some(1),
    )
    .await;
    fx.send(
        "total under dust",
        foreign(),
        SendAmount::FeeIncluded(545),
        Some(1),
    )
    .await;
    fx.send(
        "more than the wallet holds",
        foreign(),
        SendAmount::FeeIncluded(RTM),
        Some(1),
    )
    .await;
    fx.send_req(
        "with a future wrapper",
        SendRequest {
            to: foreign(),
            amount: SendAmount::FeeIncluded(5_000),
            label: None,
            fee_rate_sats_per_vb: Some(1),
            future: Some(future(Some(5), None)),
        },
    )
    .await;
    fx.finish("send_fee_included_refusals").await;
}

#[tokio::test]
async fn send_future() {
    let mut fx = Fx::hd("send_future").await;
    let a = fx.addr().await;
    fx.fund(&a, &[105 * RTM]);
    fx.seed_spork22(25_700);
    fx.mark();
    let d = fx
        .send_req(
            "draft",
            SendRequest {
                to: foreign(),
                amount: SendAmount::Sats(RTM / 2),
                label: None,
                fee_rate_sats_per_vb: Some(2),
                future: Some(future(Some(5), Some(3_600))),
            },
        )
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_future").await;
}

#[tokio::test]
async fn send_future_refusals() {
    let mut fx = Fx::hd("send_future_refusals").await;
    let a = fx.addr().await;
    fx.fund(&a, &[105 * RTM]);
    fx.mark();
    let req = |f: FutureParams| SendRequest {
        to: foreign(),
        amount: SendAmount::Sats(RTM / 2),
        label: None,
        fee_rate_sats_per_vb: Some(2),
        future: Some(f),
    };
    fx.send_req("spork 22 unknown", req(future(Some(5), None)))
        .await;
    fx.seed_spork22(25_700);
    fx.send_req("no trigger", req(future(None, None))).await;
    fx.send_req("negative maturity", req(future(Some(-1), None)))
        .await;
    fx.send_req("negative lock time", req(future(None, Some(-7))))
        .await;
    fx.send_req("over one year", req(future(Some(262_801), None)))
        .await;
    fx.send_req("over ten years", req(future(None, Some(315_360_001))))
        .await;
    fx.send_req(
        "one-year override is not enough for ten",
        req(FutureParams {
            long_lock: LongLockOverride::OverOneYear,
            ..future(None, Some(315_360_001))
        }),
    )
    .await;
    fx.send_req(
        "updatable by destination",
        req(FutureParams {
            updatable_by_destination: true,
            ..future(Some(5), None)
        }),
    )
    .await;
    fx.send_req(
        "cannot cover the special fee",
        SendRequest {
            amount: SendAmount::Sats(10 * RTM),
            ..req(future(Some(5), None))
        },
    )
    .await;
    fx.send_req(
        "over one year with its override",
        req(FutureParams {
            long_lock: LongLockOverride::OverOneYear,
            ..future(Some(262_801), None)
        }),
    )
    .await;
    fx.finish("send_future_refusals").await;
}

#[tokio::test]
async fn send_refusals() {
    let mut fx = Fx::hd("send_refusals").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM]);
    fx.mark();
    fx.send("dust amount", foreign(), SendAmount::Sats(545), Some(1))
        .await;
    fx.send(
        "more than the wallet holds",
        foreign(),
        SendAmount::Sats(2 * RTM),
        Some(1),
    )
    .await;
    fx.send(
        "the whole balance leaves nothing for the fee",
        foreign(),
        SendAmount::Sats(RTM),
        Some(1),
    )
    .await;
    fx.send("rate 0", foreign(), SendAmount::Sats(RTM / 2), Some(0))
        .await;
    fx.send(
        "rate 1001",
        foreign(),
        SendAmount::Sats(RTM / 2),
        Some(1_001),
    )
    .await;
    fx.send(
        "destination is not P2PKH",
        Address::p2sh(Hash160::of(&[0xCD_u8; 20])),
        SendAmount::Sats(RTM / 2),
        Some(1),
    )
    .await;
    // The refusals above stored nothing: this draft is the first.
    fx.send(
        "rate 1000 is the ceiling",
        foreign(),
        SendAmount::Sats(RTM / 2),
        Some(1_000),
    )
    .await;
    fx.finish("send_refusals").await;
}

#[tokio::test]
async fn send_skips_unspendable_coins() {
    let mut fx = Fx::hd("send_skips_unspendable_coins").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM]);
    let frozen = fx.fund(&a, &[50 * RTM]);
    fx.freeze(&frozen, 0);
    fx.fund_immature(&a, 60 * RTM);
    fx.fund_asset(&a, &[fungible(9 * UNIT)]);
    fx.mark();
    fx.send(
        "only the plain coin is offered",
        foreign(),
        SendAmount::Sats(2 * RTM),
        Some(1),
    )
    .await;
    let d = fx
        .send("draft", foreign(), SendAmount::Sats(RTM / 2), Some(1))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_skips_unspendable_coins").await;
}

#[tokio::test]
async fn send_too_many_coins() {
    let mut fx = Fx::hd("send_too_many_coins").await;
    let a = fx.addr().await;
    fx.fund(&a, &vec![RTM; 700]);
    fx.mark();
    fx.send(
        "needs 691 coins",
        foreign(),
        SendAmount::Sats(690 * RTM),
        Some(1),
    )
    .await;
    fx.send(
        "fee included, the whole balance",
        foreign(),
        SendAmount::FeeIncluded(700 * RTM),
        Some(1),
    )
    .await;
    fx.send(
        "a small amount still drafts",
        foreign(),
        SendAmount::Sats(3 * RTM / 2),
        Some(1),
    )
    .await;
    fx.finish("send_too_many_coins").await;
}

#[tokio::test]
async fn send_two_live_drafts() {
    let mut fx = Fx::hd("send_two_live_drafts").await;
    let a = fx.addr().await;
    fx.fund(&a, &[5 * RTM, 4 * RTM]);
    fx.mark();
    let first = fx
        .send("first draft", foreign(), SendAmount::Sats(RTM), Some(2))
        .await;
    let second = fx
        .send("second draft", foreign(), SendAmount::Sats(RTM), Some(2))
        .await;
    fx.confirm("confirm the second", second).await;
    fx.confirm("confirm the first: the second send holds its coin", first)
        .await;
    fx.send("third draft", foreign(), SendAmount::Sats(RTM), Some(2))
        .await;
    fx.finish("send_two_live_drafts").await;
}

#[tokio::test]
async fn send_settings_rate() {
    let mut fx = Fx::hd("send_settings_rate").await;
    let a = fx.addr().await;
    fx.fund(&a, &[5 * RTM]);
    fx.set_fee(Some(7)).await;
    fx.mark();
    fx.send(
        "the stored rate applies",
        foreign(),
        SendAmount::Sats(RTM),
        None,
    )
    .await;
    fx.send(
        "the request's rate wins",
        foreign(),
        SendAmount::Sats(RTM),
        Some(3),
    )
    .await;
    fx.send("Max at the stored rate", foreign(), SendAmount::Max, None)
        .await;
    fx.finish("send_settings_rate").await;
}

#[tokio::test]
async fn send_default_rate() {
    let mut fx = Fx::hd("send_default_rate").await;
    let a = fx.addr().await;
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::Sats(RTM), None)
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_default_rate").await;
}

#[tokio::test]
async fn send_wif_only() {
    let (mut fx, a) = Fx::wif("send_wif_only", 0x2b, true).await;
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::Sats(RTM), Some(2))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_wif_only").await;
}

#[tokio::test]
async fn send_uncompressed_key() {
    let (mut fx, a) = Fx::wif("send_uncompressed_key", 0x41, false).await;
    fx.fund(&a, &[5 * RTM, RTM]);
    fx.mark();
    let d = fx
        .send("with change", foreign(), SendAmount::Sats(RTM), Some(1))
        .await;
    fx.confirm("confirm", d).await;
    let d = fx
        .send(
            "fee included",
            foreign(),
            SendAmount::FeeIncluded(RTM / 2),
            Some(1),
        )
        .await;
    fx.confirm("confirm fee included", d).await;
    fx.finish("send_uncompressed_key").await;
}

#[tokio::test]
async fn send_mixed_key_forms() {
    let (mut fx, imp) = Fx::mixed("send_mixed_key_forms", &[(0x35, true), (0x41, false)]).await;
    let a = fx.addr().await;
    fx.fund(&a, &[2 * RTM]);
    fx.fund(&imp[0], &[3 * RTM]);
    fx.fund(&imp[1], &[4 * RTM]);
    fx.mark();
    let d = fx
        .send(
            "all three coins",
            foreign(),
            SendAmount::Sats(8 * RTM + RTM / 2),
            Some(1),
        )
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("send_mixed_key_forms").await;
}

// ---------------------------------------------------------------------------
// draft_send_max

#[tokio::test]
async fn max_plain() {
    let mut fx = Fx::hd("max_plain").await;
    let (a, b) = (fx.addr().await, fx.addr().await);
    fx.fund(&a, &[RTM, 3 * RTM]);
    fx.fund(&b, &[2 * RTM]);
    fx.mark();
    let d = fx.send("draft", foreign(), SendAmount::Max, Some(2)).await;
    fx.confirm("confirm", d).await;
    fx.finish("max_plain").await;
}

#[tokio::test]
async fn max_to_own_address() {
    let mut fx = Fx::hd("max_to_own_address").await;
    let (a, own) = (fx.addr().await, fx.addr().await);
    fx.fund(&a, &[RTM, 3 * RTM]);
    fx.mark();
    let d = fx.send("draft", own, SendAmount::Max, Some(1)).await;
    fx.confirm("confirm", d).await;
    fx.finish("max_to_own_address").await;
}

#[tokio::test]
async fn max_skips_unspendable_coins() {
    let mut fx = Fx::hd("max_skips_unspendable_coins").await;
    let (a, b) = (fx.addr().await, fx.addr().await);
    fx.fund(&a, &[RTM]);
    let frozen = fx.fund(&b, &[50 * RTM, 2 * RTM]);
    fx.freeze(&frozen, 0);
    fx.fund_immature(&a, 60 * RTM);
    fx.fund_asset(&b, &[fungible(9 * UNIT)]);
    fx.mark();
    let d = fx.send("draft", foreign(), SendAmount::Max, Some(1)).await;
    fx.confirm("confirm", d).await;
    fx.finish("max_skips_unspendable_coins").await;
}

/// P6-V37 (Addendum-1 F): at 5 sat/vB an input costs 740 sat, so the 600
/// and 700 coins would lower the amount sent; Send all leaves them and
/// says how many. When every coin is that small, none is left out (the
/// usual refusal names the shortfall).
#[tokio::test]
async fn max_leaves_coins_too_small_to_move() {
    let mut fx = Fx::hd("max_leaves_coins_too_small_to_move").await;
    let (a, b) = (fx.addr().await, fx.addr().await);
    fx.fund(&a, &[RTM, 600]);
    fx.fund(&b, &[700]);
    fx.mark();
    let d = fx.send("draft", foreign(), SendAmount::Max, Some(5)).await;
    fx.confirm("confirm", d).await;
    // The confirmed send holds the large coin: only the two small ones
    // are left, and Send all no longer leaves them out.
    fx.send("all too small", foreign(), SendAmount::Max, Some(5))
        .await;
    fx.finish("max_leaves_coins_too_small_to_move").await;
}

#[tokio::test]
async fn max_refusals() {
    let mut fx = Fx::hd("max_refusals").await;
    let a = fx.addr().await;
    fx.mark();
    fx.send("zero balance", foreign(), SendAmount::Max, Some(1))
        .await;
    let frozen = fx.fund(&a, &[50 * RTM]);
    fx.freeze(&frozen, 0);
    fx.fund_immature(&a, 60 * RTM);
    fx.send(
        "only unspendable coins",
        foreign(),
        SendAmount::Max,
        Some(1),
    )
    .await;
    fx.fund(&a, &[100]);
    fx.send(
        "the coin is smaller than the fee",
        foreign(),
        SendAmount::Max,
        Some(1),
    )
    .await;
    fx.fund(&a, &[600]);
    fx.send(
        "the fee leaves a sub-dust output",
        foreign(),
        SendAmount::Max,
        Some(1),
    )
    .await;
    fx.fund(&a, &[RTM]);
    fx.send("rate 0", foreign(), SendAmount::Max, Some(0)).await;
    fx.send("rate 1001", foreign(), SendAmount::Max, Some(1_001))
        .await;
    fx.send(
        "destination is not P2PKH",
        Address::p2sh(Hash160::of(&[0xCD_u8; 20])),
        SendAmount::Max,
        Some(1),
    )
    .await;
    fx.seed_spork22(25_700);
    fx.send_req(
        "with a future wrapper",
        SendRequest {
            to: foreign(),
            amount: SendAmount::Max,
            label: None,
            fee_rate_sats_per_vb: Some(1),
            future: Some(future(Some(5), None)),
        },
    )
    .await;
    fx.finish("max_refusals").await;
}

#[tokio::test]
async fn max_too_many_coins() {
    let mut fx = Fx::hd("max_too_many_coins").await;
    let a = fx.addr().await;
    fx.fund(&a, &vec![RTM; 700]);
    fx.mark();
    fx.send("700 coins", foreign(), SendAmount::Max, Some(1))
        .await;
    fx.finish("max_too_many_coins").await;
}

#[tokio::test]
async fn max_253_coins() {
    // From 253 inputs the input count takes a 3-byte prefix. Draft only:
    // signing that many inputs takes the debug build half a minute, and
    // the signed-size check is not what card V08b moves.
    let mut fx = Fx::hd("max_253_coins").await;
    let a = fx.addr().await;
    fx.fund(&a, &vec![RTM / 10; 252]);
    fx.mark();
    fx.send("252 coins", foreign(), SendAmount::Max, Some(1))
        .await;
    fx.fund(&a, &[RTM / 10]);
    fx.send("253 coins", foreign(), SendAmount::Max, Some(1))
        .await;
    fx.finish("max_253_coins").await;
}

#[tokio::test]
async fn max_default_rate() {
    let mut fx = Fx::hd("max_default_rate").await;
    let a = fx.addr().await;
    fx.fund(&a, &[RTM, 3 * RTM]);
    fx.mark();
    let d = fx.send("draft", foreign(), SendAmount::Max, None).await;
    fx.confirm("confirm", d).await;
    fx.finish("max_default_rate").await;
}

#[tokio::test]
async fn max_wif_only() {
    let (mut fx, a) = Fx::wif("max_wif_only", 0x2b, true).await;
    fx.fund(&a, &[5 * RTM, RTM]);
    fx.mark();
    let d = fx.send("draft", foreign(), SendAmount::Max, Some(2)).await;
    fx.confirm("confirm", d).await;
    fx.finish("max_wif_only").await;
}

#[tokio::test]
async fn max_mixed_key_forms() {
    let (mut fx, imp) = Fx::mixed("max_mixed_key_forms", &[(0x35, true), (0x41, false)]).await;
    let a = fx.addr().await;
    fx.fund(&a, &[2 * RTM]);
    fx.fund(&imp[1], &[4 * RTM, RTM]);
    fx.fund(&imp[0], &[3 * RTM]);
    fx.mark();
    let d = fx.send("draft", foreign(), SendAmount::Max, Some(1)).await;
    fx.confirm("confirm", d).await;
    fx.finish("max_mixed_key_forms").await;
}

// ---------------------------------------------------------------------------
// draft_asset_send

#[tokio::test]
async fn asset_fungible_both_changes() {
    let mut fx = Fx::hd("asset_fungible_both_changes").await;
    let (a, b) = (fx.addr().await, fx.addr().await);
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Verified);
    fx.fund_asset(&a, &[fungible(10 * UNIT), fungible(2 * UNIT)]);
    fx.fund(&b, &[5 * RTM]);
    fx.mark();
    let d = fx
        .asset("draft", foreign(), FUNGIBLE, 3 * UNIT, &[], Some(2))
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("asset_fungible_both_changes").await;
}

#[tokio::test]
async fn asset_whole_coin_no_asset_change() {
    let mut fx = Fx::hd("asset_whole_coin_no_asset_change").await;
    let (a, own) = (fx.addr().await, fx.addr().await);
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Verified);
    fx.fund_asset(&a, &[fungible(10 * UNIT), fungible(2 * UNIT)]);
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    let d = fx
        .asset(
            "both coins, to an own address",
            own,
            FUNGIBLE,
            12 * UNIT,
            &[],
            Some(1),
        )
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("asset_whole_coin_no_asset_change").await;
}

#[tokio::test]
async fn asset_fee_coin_shapes() {
    let mut fx = Fx::hd("asset_fee_coin_shapes").await;
    let a = fx.addr().await;
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Verified);
    fx.fund_asset(&a, &[fungible(10 * UNIT)]);
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    // The with-change shape; its size prices the coins below at 1 sat/vB.
    let r = fx
        .core()
        .draft_asset_send(AssetSendRequest {
            to: foreign(),
            asset_id: FUNGIBLE.into(),
            amount: 3 * UNIT,
            unique_ids: vec![],
            fee_rate_sats_per_vb: Some(1),
        })
        .await;
    let with_change = u64::from(r.as_ref().unwrap().size_bytes);
    fx.draft("one large fee coin: RTM change", r);
    // Each coin below is smaller than the ones before it, and the smallest
    // coin that covers the fee is the one taken.
    let cases: [(&str, u64); 4] = [
        ("the change is exactly dust", with_change + 546),
        (
            "one sat short of a dust change: no RTM change",
            with_change + 545,
        ),
        (
            "a coin between the two fees: no RTM change",
            with_change - 34 + 100,
        ),
        ("a coin that is exactly the no-change fee", with_change - 34),
    ];
    for (label, value) in cases {
        fx.fund(&a, &[value]);
        fx.asset(label, foreign(), FUNGIBLE, 3 * UNIT, &[], Some(1))
            .await;
    }
    fx.finish("asset_fee_coin_shapes").await;
}

#[tokio::test]
async fn asset_several_fee_coins() {
    let mut fx = Fx::hd("asset_several_fee_coins").await;
    let (a, b) = (fx.addr().await, fx.addr().await);
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Verified);
    fx.fund_asset(&a, &[fungible(10 * UNIT)]);
    // No single coin pays the fee: a largest-first run of them does.
    fx.fund(&b, &[250, 260, 270, 280, 290, 300]);
    fx.mark();
    let d = fx
        .asset("small coins", foreign(), FUNGIBLE, 3 * UNIT, &[], Some(1))
        .await;
    fx.confirm("confirm", d).await;
    fx.fund(&b, &[400, 410, 420, 430]);
    let d = fx
        .asset("larger coins", foreign(), FUNGIBLE, 2 * UNIT, &[], Some(1))
        .await;
    fx.confirm("confirm the second", d).await;
    fx.finish("asset_several_fee_coins").await;
}

#[tokio::test]
async fn asset_fee_coins_cannot_pay() {
    let mut fx = Fx::hd("asset_fee_coins_cannot_pay").await;
    let a = fx.addr().await;
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Verified);
    fx.fund_asset(&a, &[fungible(10 * UNIT)]);
    fx.mark();
    fx.asset(
        "no RTM coin at all",
        foreign(),
        FUNGIBLE,
        3 * UNIT,
        &[],
        Some(1),
    )
    .await;
    fx.fund(&a, &[150, 160]);
    fx.asset(
        "every RTM coin together is short",
        foreign(),
        FUNGIBLE,
        3 * UNIT,
        &[],
        Some(1),
    )
    .await;
    fx.finish("asset_fee_coins_cannot_pay").await;
}

#[tokio::test]
async fn asset_unique_by_count() {
    let mut fx = Fx::hd("asset_unique_by_count").await;
    let a = fx.addr().await;
    fx.meta(UNIQUE, Some(0), true, MetaSource::Verified);
    fx.fund_asset(&a, &[unique(0, 2), unique(5, 1), unique(9, 3)]);
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    let d = fx
        .asset(
            "three ids by count",
            foreign(),
            UNIQUE,
            3 * UNIT,
            &[],
            Some(2),
        )
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("asset_unique_by_count").await;
}

#[tokio::test]
async fn asset_unique_by_ids() {
    let mut fx = Fx::hd("asset_unique_by_ids").await;
    let a = fx.addr().await;
    fx.meta(UNIQUE, Some(0), true, MetaSource::Verified);
    fx.fund_asset(
        &a,
        &[unique(0, 2), unique(5, 1), unique(2, 1), unique(9, 3)],
    );
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    fx.asset(
        "an id the wallet does not hold",
        foreign(),
        UNIQUE,
        UNIT,
        &[7],
        Some(2),
    )
    .await;
    fx.asset(
        "part of a coin's range",
        foreign(),
        UNIQUE,
        UNIT,
        &[9],
        Some(2),
    )
    .await;
    fx.asset(
        "ids and amount out of step",
        foreign(),
        UNIQUE,
        2 * UNIT,
        &[5],
        Some(2),
    )
    .await;
    let d = fx
        .asset(
            "ids 0 1 2 and 5: two runs",
            foreign(),
            UNIQUE,
            4 * UNIT,
            &[5, 0, 1, 2],
            Some(2),
        )
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("asset_unique_by_ids").await;
}

#[tokio::test]
async fn asset_refusals() {
    let mut fx = Fx::hd("asset_refusals").await;
    let a = fx.addr().await;
    fx.fund_asset(&a, &[fungible(10 * UNIT)]);
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    fx.asset(
        "no metadata row",
        foreign(),
        FUNGIBLE,
        3 * UNIT,
        &[],
        Some(1),
    )
    .await;
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Unverified);
    fx.asset(
        "unverified metadata",
        foreign(),
        FUNGIBLE,
        3 * UNIT,
        &[],
        Some(1),
    )
    .await;
    fx.meta(FUNGIBLE, None, false, MetaSource::Raw);
    fx.asset("raw metadata", foreign(), FUNGIBLE, 3 * UNIT, &[], Some(1))
        .await;
    fx.meta(FUNGIBLE, None, false, MetaSource::Verified);
    fx.asset(
        "verified row without decimals",
        foreign(),
        FUNGIBLE,
        3 * UNIT,
        &[],
        Some(1),
    )
    .await;
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Verified);
    fx.asset("amount zero", foreign(), FUNGIBLE, 0, &[], Some(1))
        .await;
    fx.asset("negative amount", foreign(), FUNGIBLE, -5, &[], Some(1))
        .await;
    fx.asset(
        "too many decimal places",
        foreign(),
        FUNGIBLE,
        3 * UNIT + 1,
        &[],
        Some(1),
    )
    .await;
    fx.asset(
        "unique ids on a fungible asset",
        foreign(),
        FUNGIBLE,
        UNIT,
        &[1],
        Some(1),
    )
    .await;
    fx.asset(
        "destination is not P2PKH",
        Address::p2sh(Hash160::of(&[0xCD_u8; 20])),
        FUNGIBLE,
        3 * UNIT,
        &[],
        Some(1),
    )
    .await;
    fx.asset(
        "more than the wallet holds",
        foreign(),
        FUNGIBLE,
        11 * UNIT,
        &[],
        Some(1),
    )
    .await;
    fx.asset("rate 0", foreign(), FUNGIBLE, 3 * UNIT, &[], Some(0))
        .await;
    fx.asset("rate 1001", foreign(), FUNGIBLE, 3 * UNIT, &[], Some(1_001))
        .await;
    fx.meta(UNIQUE, Some(0), true, MetaSource::Verified);
    fx.asset(
        "a unique asset the wallet does not hold",
        foreign(),
        UNIQUE,
        UNIT,
        &[3],
        Some(1),
    )
    .await;
    // The refusals above stored nothing: this draft is the first.
    fx.asset("a good draft", foreign(), FUNGIBLE, 3 * UNIT, &[], Some(1))
        .await;
    fx.finish("asset_refusals").await;
}

#[tokio::test]
async fn asset_too_many_fee_coins() {
    let mut fx = Fx::hd("asset_too_many_fee_coins").await;
    let a = fx.addr().await;
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Verified);
    fx.fund_asset(&a, &[fungible(10 * UNIT)]);
    // At 2 sat/vB an input costs 296 sat: each coin pays for itself and
    // one sat more, so the fee needs more coins than fit one standard
    // transaction.
    fx.fund(&a, &vec![297; 800]);
    fx.mark();
    fx.asset(
        "the fee needs too many coins",
        foreign(),
        FUNGIBLE,
        3 * UNIT,
        &[],
        Some(2),
    )
    .await;
    fx.asset(
        "at 1 sat/vB the same coins fit",
        foreign(),
        FUNGIBLE,
        3 * UNIT,
        &[],
        Some(1),
    )
    .await;
    fx.finish("asset_too_many_fee_coins").await;
}

#[tokio::test]
async fn asset_wif_only_wallet() {
    let (mut fx, a) = Fx::wif("asset_wif_only_wallet", 0x2b, true).await;
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Verified);
    fx.fund_asset(&a, &[fungible(10 * UNIT)]);
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    fx.asset("draft", foreign(), FUNGIBLE, 3 * UNIT, &[], Some(1))
        .await;
    fx.finish("asset_wif_only_wallet").await;
}

#[tokio::test]
async fn asset_imported_coins() {
    // Asset and fee coins on imported keys, one of them uncompressed.
    let (mut fx, imp) = Fx::mixed("asset_imported_coins", &[(0x35, true), (0x41, false)]).await;
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Verified);
    fx.fund_asset(&imp[1], &[fungible(10 * UNIT)]);
    fx.fund(&imp[0], &[5 * RTM]);
    fx.mark();
    let d = fx
        .asset("draft", foreign(), FUNGIBLE, 3 * UNIT, &[], Some(1))
        .await;
    fx.confirm("confirm", d).await;
    fx.fund(&imp[1], &[3 * RTM]);
    let d = fx
        .asset(
            "uncompressed fee coin",
            foreign(),
            FUNGIBLE,
            2 * UNIT,
            &[],
            Some(1),
        )
        .await;
    fx.confirm("confirm the second", d).await;
    fx.finish("asset_imported_coins").await;
}

#[tokio::test]
async fn asset_default_rate() {
    let mut fx = Fx::hd("asset_default_rate").await;
    let a = fx.addr().await;
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Verified);
    fx.fund_asset(&a, &[fungible(10 * UNIT)]);
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    let d = fx
        .asset("draft", foreign(), FUNGIBLE, 3 * UNIT, &[], None)
        .await;
    fx.confirm("confirm", d).await;
    fx.finish("asset_default_rate").await;
}

// ---------------------------------------------------------------------------
// sweep_imported (it takes no rate: each case stores one, except the
// default-rate case)

#[tokio::test]
async fn sweep_external() {
    let (mut fx, imp) = Fx::mixed("sweep_external", &[(0x35, true), (0x36, true)]).await;
    let a = fx.addr().await;
    fx.fund(&imp[0], &[3 * RTM, RTM]);
    fx.fund(&imp[1], &[2 * RTM]);
    fx.fund(&a, &[9 * RTM]);
    fx.set_fee(Some(2)).await;
    fx.mark();
    let d = fx.sweep("draft", false).await;
    fx.confirm("confirm", d).await;
    fx.finish("sweep_external").await;
}

#[tokio::test]
async fn sweep_internal() {
    let (mut fx, imp) = Fx::mixed("sweep_internal", &[(0x35, true), (0x36, true)]).await;
    fx.fund(&imp[1], &[2 * RTM]);
    fx.fund(&imp[0], &[3 * RTM, RTM]);
    fx.set_fee(Some(2)).await;
    fx.mark();
    let d = fx.sweep("draft", true).await;
    fx.confirm("confirm", d).await;
    fx.finish("sweep_internal").await;
}

#[tokio::test]
async fn sweep_uncompressed_key() {
    let (mut fx, imp) = Fx::mixed("sweep_uncompressed_key", &[(0x35, true), (0x41, false)]).await;
    fx.fund(&imp[0], &[3 * RTM]);
    fx.fund(&imp[1], &[2 * RTM, RTM]);
    fx.set_fee(Some(1)).await;
    fx.mark();
    let d = fx.sweep("draft", false).await;
    fx.confirm("confirm", d).await;
    fx.finish("sweep_uncompressed_key").await;
}

#[tokio::test]
async fn sweep_skips_unspendable_coins() {
    let (mut fx, imp) = Fx::mixed(
        "sweep_skips_unspendable_coins",
        &[(0x35, true), (0x36, true)],
    )
    .await;
    fx.fund(&imp[0], &[3 * RTM]);
    fx.fund_asset(&imp[0], &[fungible(5 * UNIT)]);
    let frozen = fx.fund(&imp[1], &[7 * RTM]);
    fx.freeze(&frozen, 0);
    fx.fund_immature(&imp[1], 60 * RTM);
    fx.set_fee(Some(1)).await;
    fx.mark();
    let d = fx.sweep("draft", false).await;
    fx.confirm("confirm", d).await;
    fx.finish("sweep_skips_unspendable_coins").await;
}

/// P6-V37 (Addendum-1 F): the sweep leaves the imported coins worth no
/// more than their own input fee (740 sat at 5 sat/vB) and says how many.
#[tokio::test]
async fn sweep_leaves_coins_too_small_to_move() {
    let (mut fx, imp) = Fx::mixed(
        "sweep_leaves_coins_too_small_to_move",
        &[(0x35, true), (0x36, true)],
    )
    .await;
    fx.fund(&imp[0], &[3 * RTM, 740]);
    fx.fund(&imp[1], &[650]);
    fx.set_fee(Some(5)).await;
    fx.mark();
    let d = fx.sweep("draft", false).await;
    fx.confirm("confirm", d).await;
    fx.finish("sweep_leaves_coins_too_small_to_move").await;
}

#[tokio::test]
async fn sweep_live_drafts_share_no_index() {
    let (mut fx, imp) = Fx::mixed(
        "sweep_live_drafts_share_no_index",
        &[(0x35, true), (0x36, true)],
    )
    .await;
    let a = fx.addr().await;
    fx.fund(&imp[0], &[3 * RTM]);
    fx.fund(&a, &[9 * RTM]);
    fx.set_fee(Some(1)).await;
    fx.mark();
    fx.sweep("first sweep, external", false).await;
    fx.sweep("second sweep, external: the next index", false)
        .await;
    fx.send(
        "a send with change takes an internal index",
        foreign(),
        SendAmount::Sats(RTM),
        Some(1),
    )
    .await;
    let third = fx
        .sweep("a sweep to the internal chain: the next index", true)
        .await;
    fx.confirm("confirm the internal sweep", third).await;
    fx.send(
        "the next change index follows it",
        foreign(),
        SendAmount::Sats(RTM),
        Some(1),
    )
    .await;
    fx.finish("sweep_live_drafts_share_no_index").await;
}

#[tokio::test]
async fn sweep_refusals() {
    let (mut fx, imp) = Fx::mixed("sweep_refusals", &[(0x35, true), (0x36, true)]).await;
    fx.set_fee(Some(1)).await;
    fx.mark();
    fx.sweep("no imported coin", false).await;
    fx.fund_asset(&imp[0], &[fungible(5 * UNIT)]);
    let frozen = fx.fund(&imp[1], &[7 * RTM]);
    fx.freeze(&frozen, 0);
    fx.sweep("only unspendable imported coins", false).await;
    fx.fund(&imp[0], &[100]);
    fx.sweep("the coin is smaller than the fee", false).await;
    fx.fund(&imp[0], &[600]);
    fx.sweep("the fee leaves a sub-dust output", true).await;
    fx.set_fee(Some(1_000)).await;
    fx.fund(&imp[0], &[RTM]);
    fx.sweep("at the 1000 sat/vB ceiling", false).await;
    fx.finish("sweep_refusals").await;
}

#[tokio::test]
async fn sweep_too_many_coins() {
    let (mut fx, imp) = Fx::mixed("sweep_too_many_coins", &[(0x35, true), (0x36, true)]).await;
    fx.fund(&imp[0], &vec![RTM; 700]);
    fx.set_fee(Some(1)).await;
    fx.mark();
    fx.sweep("700 imported coins", false).await;
    fx.finish("sweep_too_many_coins").await;
}

#[tokio::test]
async fn sweep_wallets_without_a_target() {
    let (mut fx, a) = Fx::wif("sweep_wallets_without_a_target", 0x2b, true).await;
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    fx.sweep("a WIF-only wallet", false).await;
    fx.finish("sweep_wallets_without_a_target").await;
}

#[tokio::test]
async fn sweep_without_imported_keys() {
    let mut fx = Fx::hd("sweep_without_imported_keys").await;
    let a = fx.addr().await;
    fx.fund(&a, &[5 * RTM]);
    fx.mark();
    fx.sweep("a wallet from words only", false).await;
    fx.finish("sweep_without_imported_keys").await;
}

#[tokio::test]
async fn sweep_default_rate() {
    let (mut fx, imp) = Fx::mixed("sweep_default_rate", &[(0x35, true), (0x36, true)]).await;
    fx.fund(&imp[0], &[3 * RTM, RTM]);
    fx.mark();
    let d = fx.sweep("draft", false).await;
    fx.confirm("confirm", d).await;
    fx.finish("sweep_default_rate").await;
}

// ---------------------------------------------------------------------------
// every path: locked, no wallet; confirm's own refusals

/// The four draft calls on the current wallet state, with fixed requests.
async fn all_paths(fx: &mut Fx) {
    fx.send("draft_send", foreign(), SendAmount::Sats(RTM), Some(1))
        .await;
    fx.send(
        "draft_send, fee included",
        foreign(),
        SendAmount::FeeIncluded(RTM),
        Some(1),
    )
    .await;
    fx.send(
        "draft_send, dust amount",
        foreign(),
        SendAmount::Sats(100),
        Some(1),
    )
    .await;
    fx.send("draft_send, Max", foreign(), SendAmount::Max, Some(1))
        .await;
    fx.asset(
        "draft_asset_send",
        foreign(),
        FUNGIBLE,
        3 * UNIT,
        &[],
        Some(1),
    )
    .await;
    fx.sweep("sweep", false).await;
    fx.sweep("sweep to internal", true).await;
}

#[tokio::test]
async fn paths_without_a_wallet() {
    let mut fx = Fx::start("paths_without_a_wallet").await;
    fx.mark();
    all_paths(&mut fx).await;
    fx.confirm_with("confirm an unknown draft", DraftId(1), PW)
        .await;
    fx.finish("paths_without_a_wallet").await;
}

#[tokio::test]
async fn paths_on_a_locked_wallet() {
    let mut fx = Fx::hd("paths_on_a_locked_wallet").await;
    let a = fx.addr().await;
    fx.meta(FUNGIBLE, Some(4), false, MetaSource::Verified);
    fx.fund_asset(&a, &[fungible(10 * UNIT)]);
    fx.fund(&a, &[5 * RTM]);
    fx.core().lock().await;
    fx.mark();
    fx.note("words wallet, locked");
    all_paths(&mut fx).await;
    fx.finish("paths_on_a_locked_wallet").await;
}

#[tokio::test]
async fn paths_on_a_locked_mixed_wallet() {
    let (mut fx, imp) = Fx::mixed(
        "paths_on_a_locked_mixed_wallet",
        &[(0x35, true), (0x36, true)],
    )
    .await;
    fx.fund(&imp[0], &[5 * RTM]);
    fx.core().lock().await;
    fx.mark();
    fx.note("words + imported keys, locked");
    all_paths(&mut fx).await;
    fx.finish("paths_on_a_locked_mixed_wallet").await;
}

#[tokio::test]
async fn confirm_refusals() {
    let mut fx = Fx::hd("confirm_refusals").await;
    let a = fx.addr().await;
    fx.fund(&a, &[5 * RTM]);
    let second_coin = fx.fund(&a, &[4 * RTM]);
    fx.mark();
    fx.confirm_with("an unknown draft id", DraftId(77), PW)
        .await;
    let d = fx
        .send("draft", foreign(), SendAmount::Sats(RTM), Some(2))
        .await
        .expect("draft");
    fx.confirm_with("wrong password: the draft survives", d, "not-the-password")
        .await;
    fx.confirm_with("right password", d, PW).await;
    fx.confirm_with("the same draft again", d, PW).await;
    // The first send holds the 5 RTM coin, so this draft spends the 4 RTM
    // one (it is larger than the first send's change). That coin is then
    // spent elsewhere before the confirm.
    let d = fx
        .send(
            "second draft",
            foreign(),
            SendAmount::Sats(3 * RTM),
            Some(2),
        )
        .await
        .expect("draft");
    fx.spend_elsewhere(second_coin, 0);
    fx.confirm_with("its coin was spent elsewhere", d, PW).await;
    fx.confirm_with("a stale draft is gone", d, PW).await;
    fx.send(
        "the next draft spends the first send's change",
        foreign(),
        SendAmount::Sats(RTM),
        Some(2),
    )
    .await;
    fx.finish("confirm_refusals").await;
}

#[tokio::test]
async fn confirm_refuses_a_flagged_coin() {
    let mut fx = Fx::hd("confirm_refuses_a_flagged_coin").await;
    let a = fx.addr().await;
    let coin = fx.fund(&a, &[5 * RTM]);
    fx.mark();
    let d = fx
        .send("draft", foreign(), SendAmount::Sats(RTM), Some(2))
        .await;
    fx.freeze(&coin, 0);
    fx.confirm("the coin was frozen after the draft", d).await;
    fx.finish("confirm_refuses_a_flagged_coin").await;
}
