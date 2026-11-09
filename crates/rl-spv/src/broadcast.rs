//! P2P transaction broadcast (PLAN §5.9) — P3-B3-2.
//!
//! [`broadcast_tx`] hands a signed raw tx to the first two endpoints that
//! open and listens on the third open endpoint until the txid comes back
//! as an `inv` echo (independent propagation) or an InstantSend lock; a
//! peer `reject` is a typed error. A dead peer is skipped (one stderr
//! line) so stale entries in a seed list cannot sink a send (P3-G-F2).
//! Rebroadcast and the 48 h mempool drop land with B4-2.
//!
//! Built on A1's transport — `connect` + `Handshake` + frame framing, the
//! same primitives `crate::sync::fetch` drives: there is no second codec
//! (a private copy was rejected in the P3-B3-2 review after the P3-A4-4B
//! wire-format fixes), and layering keeps all wire code below `rl-core`,
//! which wraps this module behind its `Broadcaster` trait.
//!
//! Regtest note: the harness freezes mocktime, so `inv` trickle fires only
//! once per connection on non-smartnodes (Core `fSendTrickle`); the echo
//! listener must be a smartnode — every non-controller node in the P0-05
//! env is one.
//!
//! Secrets never cross this boundary (AGENTS rule 8): only raw tx bytes,
//! public endpoints and node-side reject reasons.

use std::time::Duration;

use rl_p2p::cmd::Command;
use rl_p2p::discovery::InvType;
use rl_p2p::framing::Frame;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::{Endpoint, Proxy, Transport, connect};
use rl_primitives::encoding::{Encodable, Encoder};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::RawTx;
use thiserror::Error;

/// TCP connect budget per peer.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Whole-broadcast budget: handshakes + send + echo/lock wait.
pub const BROADCAST_TIMEOUT: Duration = Duration::from_secs(30);

/// A typed broadcast failure (node-side text only — no wallet material,
/// AGENTS rule 8).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum BroadcastError {
    /// Fewer than three endpoints were supplied.
    #[error("broadcast needs 3 endpoints (two senders + one echo listener), got {n}")]
    TooFewEndpoints {
        /// How many endpoints were supplied.
        n: usize,
    },
    /// Three or more endpoints were supplied but fewer than three could be
    /// opened (each failed peer skipped with one stderr line).
    #[error("could not open 3 endpoints (two senders + one echo listener): only {n} opened")]
    NotEnoughOpen {
        /// How many endpoints opened.
        n: usize,
    },
    /// The TCP connect to a peer failed.
    #[error("connect {endpoint}: {reason}")]
    Connect { endpoint: String, reason: String },
    /// The version handshake with a peer failed.
    #[error("handshake {endpoint}: {reason}")]
    Handshake { endpoint: String, reason: String },
    /// Encoding the raw tx failed.
    #[error("encode tx: {reason}")]
    Encode { reason: String },
    /// Frame construction or decode failed.
    #[error("frame: {reason}")]
    Frame { reason: String },
    /// Writing the tx frame to a sender peer failed.
    #[error("send to {endpoint}: {reason}")]
    Send { endpoint: String, reason: String },
    /// Reading from the echo listener failed.
    #[error("read from {endpoint}: {reason}")]
    Read { endpoint: String, reason: String },
    /// A peer rejected the tx (`reject` payload text).
    #[error("peer {endpoint} rejected the tx: {reason}")]
    Rejected { endpoint: String, reason: String },
    /// The budget expired without an echo or a lock.
    #[error("no inv echo or islock within the {secs}s broadcast budget")]
    NoEcho {
        /// The budget in seconds.
        secs: u64,
    },
}

/// Connect + handshake one peer (the `fetch::open` pattern).
///
/// `relay`: advertise a relaying peer in the version services. Senders
/// stay `relay: false` (spec 10); the ECHO LISTENER must be `relay: true`
/// — Core clears the tx-inv queue for a peer with `fRelayTxes == false`
/// (`net_processing.cpp:4540`: `if (!pto->fRelayTxes)
/// pto->setInventoryTxToSend.clear();`), so a non-relaying listener never
/// receives the `inv` echo.
///
/// `proxy` routes the connect (`Proxy::None` direct; a SOCKS5 failure is
/// a `BroadcastError::Connect`, never a direct fallback — P4F-12
/// decision 2).
async fn open(
    magic: [u8; 4],
    ep: &Endpoint,
    relay: bool,
    proxy: Proxy,
) -> Result<Transport, BroadcastError> {
    let t = connect(ep, proxy, CONNECT_TIMEOUT)
        .await
        .map_err(|e| BroadcastError::Connect {
            endpoint: ep.to_string(),
            reason: e.to_string(),
        })?;
    let mut cfg = HandshakeConfig::new(magic);
    cfg.relay = relay;
    let mut hs = Handshake::new(t, cfg);
    let _info = hs
        .start(BROADCAST_TIMEOUT)
        .await
        .map_err(|e| BroadcastError::Handshake {
            endpoint: ep.to_string(),
            reason: e.to_string(),
        })?;
    Ok(hs.into_inner())
}

/// Send `tx` to the first two endpoints that **open**, then wait on the
/// third open endpoint for an `inv` echo of the txid or an `islock`.
///
/// At least three `host:port` endpoints must be supplied. The list is
/// walked in order and each failure is skipped (one stderr line) until
/// three peers are open — the first two open are senders, the third open
/// is the echo listener — so a dead peer ahead of live ones (stale seed
/// entries, P3-G-F2) does not sink the send. Fewer than three open is
/// [`BroadcastError::NotEnoughOpen`] with the count. No `select!` over
/// `read_frame` (it is not cancel-safe): both sends go out first, then the
/// listener is read sequentially until the deadline; `reject` is a typed
/// error, any other frame (ping, addr, …) is skipped.
///
/// `socks5` routes every open through the SOCKS5 proxy (PLAN §5.3 /
/// P4F-12): `None` connects direct; with a proxy set a refused tunnel is
/// a per-peer connect error, never a direct fallback — a send that
/// cannot use the proxy fails instead of leaking the user's IP.
pub async fn broadcast_tx(
    magic: [u8; 4],
    endpoints: &[(String, u16)],
    tx: &RawTx,
    socks5: Option<std::net::SocketAddr>,
) -> Result<Hash256, BroadcastError> {
    if endpoints.len() < 3 {
        return Err(BroadcastError::TooFewEndpoints { n: endpoints.len() });
    }
    // P4F-12 (decision 2): with a proxy set, every open below goes
    // through it — a proxy failure is a connect error, never a direct
    // fallback (the send must not leak the user's IP "partially").
    let proxy = socks5.map(Proxy::Socks5).unwrap_or(Proxy::None);

    // The `tx` command payload: the raw tx's wire bytes (spec 10).
    let mut enc = Encoder::new();
    tx.encode(&mut enc).map_err(|e| BroadcastError::Encode {
        reason: e.to_string(),
    })?;
    let payload = enc.finish();
    let tx_cmd = Command::new("tx").map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let frame = Frame::new(magic, tx_cmd, payload).map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let txid = tx.txid();

    // Walk the list in order until three peers are open. Open peers 0-1
    // are senders (relay: false per spec 10); peer 2 is the echo listener
    // (relay: true — see `open`).
    let mut peers: Vec<(Endpoint, Transport)> = Vec::with_capacity(3);
    for (host, port) in endpoints {
        if peers.len() == 3 {
            break;
        }
        let ep = Endpoint::new(host.clone(), *port);
        let is_listener = peers.len() == 2;
        match open(magic, &ep, is_listener, proxy).await {
            Ok(t) => peers.push((ep, t)),
            Err(e) => eprintln!("rl-spv broadcast: skipping {ep}: {e}"),
        }
    }
    if peers.len() < 3 {
        return Err(BroadcastError::NotEnoughOpen { n: peers.len() });
    }

    // Send to the first two peers.
    for (ep, t) in peers.iter_mut().take(2) {
        let w = tokio::time::timeout(BROADCAST_TIMEOUT, t.write_frame(&frame)).await;
        let res = match w {
            Ok(r) => r,
            Err(_) => {
                return Err(BroadcastError::Send {
                    endpoint: ep.to_string(),
                    reason: "write timeout".into(),
                });
            }
        };
        res.map_err(|e| BroadcastError::Send {
            endpoint: ep.to_string(),
            reason: e.to_string(),
        })?;
    }

    // Listen on the third open peer for the echo (or a lock / reject).
    let listener_ep = peers[2].0.clone();
    let inv_cmd = Command::new("inv").map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let reject_cmd = Command::new("reject").map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let islock_cmd = Command::new("islock").map_err(|e| BroadcastError::Frame {
        reason: e.to_string(),
    })?;
    let deadline = tokio::time::Instant::now() + BROADCAST_TIMEOUT;
    loop {
        let raw = tokio::time::timeout_at(deadline, peers[2].1.read_frame())
            .await
            .map_err(|_| BroadcastError::NoEcho {
                secs: BROADCAST_TIMEOUT.as_secs(),
            })?
            .map_err(|e| BroadcastError::Read {
                endpoint: listener_ep.to_string(),
                reason: e.to_string(),
            })?;
        let f = Frame::decode(&raw).map_err(|e| BroadcastError::Frame {
            reason: e.to_string(),
        })?;
        if f.command == reject_cmd {
            let reason = match Payload::decode(&f.command, &f.payload).map_err(|e| {
                BroadcastError::Frame {
                    reason: e.to_string(),
                }
            })? {
                Payload::Reject(r) => format!("{}: {}", r.message, r.reason),
                _ => "reject payload".to_string(),
            };
            return Err(BroadcastError::Rejected {
                endpoint: listener_ep.to_string(),
                reason,
            });
        }
        if f.command == islock_cmd {
            return Ok(txid);
        }
        if f.command != inv_cmd {
            continue;
        }
        let Payload::Inv(invs) =
            Payload::decode(&f.command, &f.payload).map_err(|e| BroadcastError::Frame {
                reason: e.to_string(),
            })?
        else {
            continue;
        };
        if invs
            .iter()
            .any(|i| i.inv_type == InvType::Tx && i.hash == txid)
        {
            return Ok(txid);
        }
        // Anything else (ping, addr, …) is skipped: the deadline bounds the loop.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::network::Params;
    use std::io::{Read, Write};
    use std::sync::Arc;

    #[tokio::test]
    async fn too_few_endpoints_fails_closed() {
        let tx = RawTx {
            version: 1,
            tx_type: 0,
            inputs: vec![],
            outputs: vec![],
            nlocktime: 0,
            extra_payload: vec![],
        };
        let e = broadcast_tx(Params::REGTEST.magic, &[], &tx, None)
            .await
            .unwrap_err();
        assert_eq!(e, BroadcastError::TooFewEndpoints { n: 0 });
    }

    /// P4F-12 (decision 2) fail closed: with a SOCKS5 proxy set, every
    /// open goes through it. A proxy that REFUSES the tunnel yields
    /// [`BroadcastError::NotEnoughOpen`] even though the three target
    /// peers sit on directly reachable loopback addresses — their accept
    /// counters prove no direct fallback leaked the send, and the stub
    /// proves all three CONNECTs went through the proxy.
    #[tokio::test]
    async fn proxied_broadcast_never_falls_back_to_direct() {
        use std::net::SocketAddr;
        use std::sync::atomic::{AtomicU32, Ordering};

        // Three directly reachable targets; any fallback accept is counted.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(AtomicU32::new(0));
        let seen_rx = Arc::clone(&seen);
        let target_thread = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                match listener.accept() {
                    Ok((s, _)) => {
                        seen_rx.fetch_add(1, Ordering::SeqCst);
                        drop(s);
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => break,
                }
            }
        });

        // SOCKS5 stub: refuses every CONNECT (reply code 1).
        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr: SocketAddr = proxy_listener.local_addr().unwrap();
        let connects = Arc::new(AtomicU32::new(0));
        let connects_stub = Arc::clone(&connects);
        let proxy_thread = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut s, _) = proxy_listener.accept().unwrap();
                let mut g = [0u8; 3];
                s.read_exact(&mut g).unwrap();
                assert_eq!(g, [5, 1, 0], "SOCKS5 greeting");
                s.write_all(&[5, 0]).unwrap();
                let mut head = [0u8; 4];
                s.read_exact(&mut head).unwrap();
                assert_eq!((head[0], head[1]), (5, 1), "CONNECT request");
                connects_stub.fetch_add(1, Ordering::SeqCst);
                match head[3] {
                    1 => {
                        let mut rest = [0u8; 6];
                        s.read_exact(&mut rest).unwrap();
                    }
                    3 => {
                        let mut lb = [0u8; 1];
                        s.read_exact(&mut lb).unwrap();
                        let len = lb[0] as usize;
                        let mut buf = vec![0u8; len + 2];
                        s.read_exact(&mut buf).unwrap();
                    }
                    other => panic!("unexpected atyp {other}"),
                }
                s.write_all(&[5, 1, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
            }
        });

        let tx = RawTx {
            version: 1,
            tx_type: 0,
            inputs: vec![],
            outputs: vec![],
            nlocktime: 0,
            extra_payload: vec![],
        };
        let endpoints = vec![
            ("127.0.0.1".into(), port),
            ("127.0.0.1".into(), port),
            ("127.0.0.1".into(), port),
        ];
        let e = broadcast_tx(Params::REGTEST.magic, &endpoints, &tx, Some(proxy_addr))
            .await
            .unwrap_err();
        assert_eq!(e, BroadcastError::NotEnoughOpen { n: 0 });

        // Every open went through the proxy ...
        proxy_thread.join().unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 3);
        // ... and the direct targets never saw the send.
        target_thread.join().unwrap();
        assert_eq!(
            seen.load(Ordering::SeqCst),
            0,
            "direct fallback in broadcast"
        );
    }

    #[test]
    fn error_display_is_user_safe() {
        let e = BroadcastError::Rejected {
            endpoint: "127.0.0.1:1".into(),
            reason: "minrelayfee (fee too low)".into(),
        };
        assert!(e.to_string().contains("minrelayfee"));
        assert!(e.to_string().contains("127.0.0.1:1"));
    }

    /// P3-G-F2 harness test (mirrors `rl-core/tests/send.rs`, a separate
    /// test crate whose helpers are not importable here). Test helpers
    /// panic on failure (clippy.toml intent).
    #[allow(clippy::expect_used, clippy::unwrap_used)]
    mod f2 {
        use super::*;
        use rl_primitives::Decodable;
        use rl_primitives::address::Address;
        use rl_primitives::encoding::Decoder;
        use rl_primitives::hash::Hash160;
        use rl_primitives::sighash::{SighashFlags, legacy_sighash};
        use rl_primitives::tx::{OutPoint, TxIn, TxOut};
        use secp256k1::{Secp256k1, SecretKey};
        use std::path::PathBuf;
        use std::process::{Command, Output};

        fn repo_root() -> PathBuf {
            let mut d = std::env::current_dir().expect("cwd");
            loop {
                if d.join("tools/regtest").is_dir() {
                    return d;
                }
                match d.parent() {
                    Some(p) => d = p.to_path_buf(),
                    None => panic!("no repo root with tools/regtest above {d:?}"),
                }
            }
        }

        /// `cargo xtask regtest <verb> <args…>` from the repo root.
        fn xtask_regtest(verb: &str, extra: &[&str]) -> Output {
            let mut args = vec!["run", "--package", "xtask", "--", "regtest", verb];
            args.extend_from_slice(extra);
            Command::new("cargo")
                .args(&args)
                .current_dir(repo_root())
                .output()
                .unwrap_or_else(|e| panic!("spawn cargo xtask regtest {verb}: {e}"))
        }

        fn parse_json(s: &str) -> serde_json::Value {
            serde_json::from_slice(s.as_bytes()).unwrap_or_else(|e| panic!("json: {e}"))
        }

        fn hex_decode(s: &str) -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex byte"))
                .collect()
        }

        /// The env description written by `regtest up` (faucet + nodes).
        fn regtest_env() -> serde_json::Value {
            let p = repo_root().join("tools/regtest/regtest-env.json");
            let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| {
                panic!("read {}: {e} (run `cargo xtask regtest up`)", p.display())
            });
            parse_json(&raw)
        }

        fn mempool_ids() -> Vec<String> {
            let m = xtask_regtest("rpc", &["0", "getrawmempool"]);
            assert!(
                m.status.success(),
                "getrawmempool failed:\n{}",
                String::from_utf8_lossy(&m.stderr)
            );
            let v = parse_json(&String::from_utf8_lossy(&m.stdout));
            v.as_array()
                .expect("mempool array")
                .iter()
                .map(|t| t.as_str().expect("txid").to_string())
                .collect()
        }

        /// A P2PKH `scriptPubKey` for `h160` (76 a9 14 <20> 88 ac).
        fn p2pkh_script(h160: &Hash160) -> Vec<u8> {
            let mut s = vec![0x76u8, 0xa9, 0x14];
            s.extend_from_slice(h160.as_bytes());
            s.push(0x88);
            s.push(0xac);
            s
        }

        #[tokio::test]
        async fn dead_peer_ahead_of_live_seeds_still_broadcasts() {
            // P3-G-F2 decision 7: a dead peer listed AHEAD of the live
            // regtest smartnodes must not sink the broadcast — the walk
            // skips it (one stderr line) and the first two OPEN endpoints
            // send, the third open listens. Reverting the skip (take(3)
            // of the listed endpoints) turns this red: the connect to
            // 127.0.0.1:1 fails before any live peer is tried.
            //
            // Uses the EXISTING harness — the gate's precondition is a fresh
            // `cargo xtask regtest up` env before G0. Like the other live
            // tests, this one does not own the harness lifecycle: it skips
            // when no env is up and leaves it as found (the card's finish
            // step runs the final `regtest down`). Funding detection is a
            // mempool DIFF (before/after), so stale mempool entries do not
            // affect it.
            let st = xtask_regtest("status", &[]);
            let v = if st.status.success() {
                serde_json::from_slice(&st.stdout).unwrap_or_default()
            } else {
                serde_json::Value::Null
            };
            if v["up"].as_bool() != Some(true) {
                eprintln!("SKIPPED: no live regtest env (run `cargo xtask regtest up`)");
                return;
            }
            let env = regtest_env();
            let smart: Vec<(String, u16)> = env["nodes"]
                .as_array()
                .expect("env nodes")
                .iter()
                .filter(|n| n["role"] == "smartnode")
                .take(3)
                .map(|n| {
                    (
                        "127.0.0.1".to_string(),
                        n["p2p_port"].as_u64().expect("p2p") as u16,
                    )
                })
                .collect();
            assert!(
                smart.len() == 3,
                "the env needs three smartnodes for the broadcast: {env}"
            );

            // Fund our own P2PKH address from the faucet (1 RTM) + mine one
            // block.
            let secp = Secp256k1::new();
            let sk = SecretKey::from_slice(&[7u8; 32]).expect("test key");
            let pk33 = sk.public_key(&secp).serialize();
            let h160 = Hash160::of(&pk33);
            let own_script = p2pkh_script(&h160);
            let addr = Address::p2pkh(h160).display(&Params::REGTEST);
            let before = mempool_ids();
            let f = xtask_regtest("fund", &[&addr, "1"]);
            assert!(
                f.status.success(),
                "fund failed:\n{}",
                String::from_utf8_lossy(&f.stderr)
            );
            let after = mempool_ids();
            let new: Vec<String> = after
                .iter()
                .filter(|t| !before.contains(t))
                .cloned()
                .collect();
            assert_eq!(
                new.len(),
                1,
                "expected exactly one new mempool tx after funding: before={before:?} after={after:?}"
            );
            let funding_txid = new[0].clone();
            let m = xtask_regtest("mine", &["1"]);
            assert!(
                m.status.success(),
                "mine failed:\n{}",
                String::from_utf8_lossy(&m.stderr)
            );

            // The funding tx; find the vout paying our script.
            let raw = xtask_regtest("rpc", &["0", "getrawtransaction", &funding_txid, "true"]);
            assert!(
                raw.status.success(),
                "getrawtransaction failed:\n{}",
                String::from_utf8_lossy(&raw.stderr)
            );
            let txv = parse_json(&String::from_utf8_lossy(&raw.stdout));
            let bytes = hex_decode(txv["hex"].as_str().expect("funding tx hex"));
            let funding: RawTx = RawTx::decode(&mut Decoder::new(&bytes))
                .unwrap_or_else(|e| panic!("decode funding tx: {e}"));
            let (vout, value) = funding
                .outputs
                .iter()
                .enumerate()
                .find(|(_, o)| o.script == own_script)
                .map(|(i, o)| (i as u32, o.value))
                .expect("funding pays our P2PKH script");

            // Hand-build the signed spend mirroring the suite's shape:
            // version 2, tx_type 0, one P2PKH input, 0.5 RTM to a second
            // address, change back to us, 10 k sat fee.
            let sk2 = SecretKey::from_slice(&[8u8; 32]).expect("dest key");
            let dest_script = p2pkh_script(&Hash160::of(&sk2.public_key(&secp).serialize()));
            const FEE: u64 = 10_000;
            let mut spend = RawTx {
                version: 2,
                tx_type: 0,
                inputs: vec![TxIn {
                    prev_out: OutPoint {
                        txid: Hash256::from_display_hex(&funding_txid).expect("funding txid"),
                        vout,
                    },
                    script_sig: vec![],
                    sequence: 0xFFFF_FFFF,
                }],
                outputs: vec![
                    TxOut {
                        value: 50_000_000,
                        script: dest_script,
                    },
                    TxOut {
                        value: value - 50_000_000 - FEE,
                        script: own_script.clone(),
                    },
                ],
                nlocktime: 0,
                extra_payload: vec![],
            };
            let digest = legacy_sighash(&spend, 0, &[&own_script], SighashFlags::ALL);
            let sig = rl_primitives::ecdsa::sign(digest.as_bytes(), &sk).expect("sign");
            let mut script_sig = Vec::new();
            script_sig.push((sig.len() + 1) as u8);
            script_sig.extend_from_slice(&sig);
            script_sig.push(0x01); // SIGHASH_ALL
            script_sig.push(pk33.len() as u8);
            script_sig.extend_from_slice(&pk33);
            spend.inputs[0].script_sig = script_sig;

            // The dead peer goes FIRST: take(3) dies on it; the walk skips
            // it and still opens the three smartnodes.
            let mut endpoints: Vec<(String, u16)> = vec![("127.0.0.1".into(), 1)];
            endpoints.extend_from_slice(&smart);
            let txid = broadcast_tx(Params::REGTEST.magic, &endpoints, &spend, None)
                .await
                .unwrap_or_else(|e| panic!("broadcast with dead peer ahead: {e}"));
            assert_eq!(txid, spend.txid());

            // It really relayed: the node's mempool carries the txid.
            let mem = mempool_ids();
            assert!(
                mem.contains(&spend.txid().to_display_hex()),
                "mempool missing the broadcast txid: {mem:?}"
            );

            // Leave the harness as found (env up, full mode): the remaining
            // live tests need it, and the card's finish step runs the final
            // `cargo xtask regtest down`.
        }
    }
}
