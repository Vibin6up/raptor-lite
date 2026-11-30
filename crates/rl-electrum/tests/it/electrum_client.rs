//! Scripted-server tests for the Electrum 1.4 client (card decision 5):
//! a `tokio::net::TcpListener` replay records replies for every call, the
//! client's exact request lines are captured and asserted, and the error
//! cases (RPC error, malformed line, id mismatch, missing result,
//! timeout, clean EOF) each land on the right typed error. A live check
//! against `x1.raptoreum.com` lives in `examples/electrum_probe.rs`, not
//! here (unit tests touch no network).
#![allow(clippy::expect_used, clippy::unwrap_used)] // test helpers panic on failure (clippy.toml intent)

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rl_electrum::{
    ElectrumClient, ElectrumError, Endpoint, HeaderProof, HistoryEntry, MerkleProof, PROTOCOL,
    ProxyAddr, ServerInfo, TransportKind, USER_AGENT, Utxo, cert_fingerprint, decode_header_proof,
    decode_hex_string, decode_history_result, decode_listunspent, decode_merkle_result,
    decode_status, parse_version_result, scripthash_of_script,
};
use rl_primitives::hash::Hash256;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// SHA256("hello world") — the public constant this crate's sha256 must
/// match (the same value `scripthash_of_script` and `cert_fingerprint`
/// feed through).
const SHA256_HELLO_WORLD: [u8; 32] = [
    0xb9, 0x4d, 0x27, 0xb9, 0x93, 0x4d, 0x3e, 0x08, 0xa5, 0x2e, 0x52, 0xd7, 0xda, 0x7d, 0xab, 0xfa,
    0xc4, 0x84, 0xef, 0xe3, 0x7a, 0x53, 0x80, 0xee, 0x90, 0x88, 0xf7, 0xac, 0xe2, 0xef, 0xcd, 0xe9,
];

fn reversed_hex(bytes: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in bytes.iter().rev() {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

// ---------------------------------------------------------------------------
// scripted server
// ---------------------------------------------------------------------------

/// Spawn a one-shot TCP server that accepts exactly one connection and
/// writes every recorded reply back-to-back (each newline-terminated, as
/// ElectrumX does — the client's `read_line` waits for the newline).
/// Replies are written on connect, not gated on request lines, because
/// `scripthash_notification` reads pushed lines the client never
/// requested. Every request line the client sends is forwarded to
/// `rx_requests`; the connection stays open until EOF so a silent
/// server (an empty `replies` list) makes the client time out rather
/// than hit a premature close.
async fn spawn_scripted(replies: Vec<String>) -> (SocketAddr, mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (req_tx, rx_requests) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(_) => return,
        };
        let (read_half, mut write_half) = tokio::io::split(stream);
        for reply in replies {
            let mut line = reply;
            line.push('\n');
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
        let _ = write_half.flush().await;
        let mut reader = tokio::io::BufReader::new(read_half);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            if line.trim().is_empty() {
                break;
            }
            let _ = req_tx.send(line.trim().to_string());
        }
    });
    (addr, rx_requests)
}

/// Connect a client to the scripted server with a short read timeout.
async fn client_with(replies: Vec<String>) -> (ElectrumClient, mpsc::UnboundedReceiver<String>) {
    let (addr, rx_requests) = spawn_scripted(replies).await;
    let client = ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", addr.port()))
        .await
        .expect("connect")
        .with_read_timeout(Duration::from_secs(5));
    (client, rx_requests)
}

/// Fetch (and drop) one recorded request line as parsed JSON.
async fn take_request(rx: &mut mpsc::UnboundedReceiver<String>) -> Value {
    let line = rx.recv().await.expect("request line");
    serde_json::from_str(&line).expect("request is valid JSON")
}

// ---------------------------------------------------------------------------
// endpoint / scripthash / fingerprint / decoders (pure)
// ---------------------------------------------------------------------------

#[test]
fn endpoint_constructors_and_accessors() {
    let tcp = Endpoint::tcp("x1.raptoreum.com", 50001);
    assert_eq!(tcp.transport(), TransportKind::Tcp);
    assert!(!tcp.transport().is_tls());
    assert_eq!(tcp.host(), "x1.raptoreum.com");
    assert_eq!(tcp.port(), 50001);

    let tls = Endpoint::tls("x1.raptoreum.com", 50002);
    assert_eq!(tls.transport(), TransportKind::Tls);
    assert!(tls.transport().is_tls());

    let proxy = ProxyAddr {
        host: "127.0.0.1".to_string(),
        port: 9050,
    };
    let via = Endpoint::socks5_tcp(&proxy, "x1.raptoreum.com", 50001);
    assert_eq!(via.transport(), TransportKind::Socks5Tcp);
    assert!(!via.transport().is_tls());
    assert_eq!(via.host(), "x1.raptoreum.com");
    assert_eq!(via.port(), 50001);

    let via_tls = Endpoint::socks5_tls(&proxy, "x1.raptoreum.com", 50002);
    assert_eq!(via_tls.transport(), TransportKind::Socks5Tls);
    assert!(via_tls.transport().is_tls());
}

#[test]
fn endpoint_parses() {
    let ep = Endpoint::parse_tcp("x1.raptoreum.com:50001").expect("parse");
    assert_eq!(ep, Endpoint::tcp("x1.raptoreum.com", 50001));
    assert!(
        Endpoint::parse_tcp("x1.raptoreum.com").is_err(),
        "port required"
    );
    assert!(Endpoint::parse_tcp(":50001").is_err(), "empty host");
    assert!(
        Endpoint::parse_tcp("x1:99999999999").is_err(),
        "port overflow"
    );

    let p = Endpoint::parse_socks5_url("socks5://127.0.0.1:9050").expect("parse");
    assert_eq!(
        p,
        ProxyAddr {
            host: "127.0.0.1".into(),
            port: 9050
        }
    );
    assert!(Endpoint::parse_socks5_url("http://127.0.0.1:9050").is_err());
    assert!(Endpoint::parse_socks5_url("socks5://127.0.0.1").is_err());

    // P5-FX-005 (the owner's D4): socks5h:// is an alias of socks5:// —
    // both mean the proxy resolves names.
    let alias = Endpoint::parse_socks5_url("socks5h://127.0.0.1:9050").expect("D4 alias");
    assert_eq!(
        alias,
        ProxyAddr {
            host: "127.0.0.1".into(),
            port: 9050
        }
    );
    assert!(
        Endpoint::parse_socks5_url("socks5h://127.0.0.1").is_err(),
        "alias still needs a port"
    );
}

#[test]
fn scripthash_is_single_sha256_display_reversed() {
    let sh = scripthash_of_script(b"hello world");
    // Stored bytes are the natural (wire-order) digest...
    assert_eq!(sh.as_bytes(), &SHA256_HELLO_WORLD);
    // ...and it goes over the wire display-reversed (AGENTS.md rule 7 —
    // to_display_hex is the only sanctioned reversal site).
    assert_eq!(sh.to_display_hex(), reversed_hex(&SHA256_HELLO_WORLD));
    // Round-trip: the display hex parses back to the same hash.
    let back = Hash256::from_display_hex(&sh.to_display_hex()).expect("parse back");
    assert_eq!(back, sh);
}

#[test]
fn cert_fingerprint_is_plain_sha256_hex() {
    let mut expected = String::with_capacity(64);
    for b in SHA256_HELLO_WORLD {
        expected.push_str(&format!("{b:02x}"));
    }
    // A certificate fingerprint is plain bytes — unlike consensus hashes
    // it is not display-reversed.
    assert_eq!(cert_fingerprint(b"hello world"), expected);
}

#[test]
fn parse_version_result_forms() {
    assert_eq!(
        parse_version_result(&json!("ElectrumX 1.16.0")).expect("string"),
        "ElectrumX 1.16.0"
    );
    assert_eq!(
        parse_version_result(&json!(["ElectrumX 1.16.0", "1.4"])).expect("array"),
        "ElectrumX 1.16.0"
    );
    // First element wins (server banner, then client version) — same as
    // the rl-spv::electrumx reference parser.
    assert_eq!(
        parse_version_result(&json!(["1.4", "ElectrumX"])).expect("first element"),
        "1.4"
    );
    assert!(parse_version_result(&json!(42)).is_err());
}

#[test]
fn decode_header_proof_wire_forms() {
    let header = "00".repeat(80);
    let root = reversed_hex(&SHA256_HELLO_WORLD);
    // Plain form (merkle_height == 0): the raw header, no root.
    let plain = decode_header_proof(&json!(header.clone()), 0).expect("plain form");
    assert_eq!(
        plain,
        HeaderProof {
            height: 0,
            header_hex: Some(header.clone()),
            root: None,
            branch: Vec::new(),
        }
    );
    // Object form (live ElectrumX with merkle_height > 0): no height key,
    // header + branch + root.
    let branch = vec![root.clone()];
    let ok = json!({ "header": header.clone(), "branch": branch.clone(), "root": root.clone() });
    let proof = decode_header_proof(&ok, 12).expect("object form");
    assert_eq!(
        proof,
        HeaderProof {
            height: 12,
            header_hex: Some(header),
            root: Some(root.clone()),
            branch,
        }
    );
    // Malformed shapes are errors, never panics (AGENTS.md rule 5).
    assert!(
        decode_header_proof(&json!("zz".repeat(80)), 0).is_err(),
        "non-hex plain"
    );
    assert!(
        decode_header_proof(&json!("00".repeat(79) + "q"), 0).is_err(),
        "wrong-length plain"
    );
    assert!(
        decode_header_proof(&json!({ "root": root }), 5).is_ok(),
        "root only is decodable"
    );
    assert!(
        decode_header_proof(&json!({ "root": "00".repeat(16) }), 5).is_err(),
        "short root"
    );
    assert!(
        decode_header_proof(&json!({ "header": "00" }), 5).is_err(),
        "short header"
    );
    assert!(
        decode_header_proof(&json!({ "branch": 42 }), 5).is_err(),
        "branch not an array"
    );
}

#[test]
fn decode_history_result_forms() {
    let ok = json!([
        { "tx_hash": reversed_hex(&SHA256_HELLO_WORLD), "height": 12 },
        { "tx_hash": "00".repeat(32), "height": -1 },
    ]);
    let entries = decode_history_result(&ok).expect("history");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].tx_hash, Hash256::from_stored(SHA256_HELLO_WORLD));
    assert_eq!(entries[0].height, 12);
    assert_eq!(entries[1].height, -1);

    assert!(decode_history_result(&json!("x")).is_err(), "not an array");
    assert!(
        decode_history_result(&json!([{"tx_hash": "zz"}])).is_err(),
        "bad hex"
    );
    assert!(
        decode_history_result(&json!([{"tx_hash": "00".repeat(32)}])).is_err(),
        "missing height"
    );
}

#[test]
fn decode_listunspent_forms() {
    let ok = json!([
        { "height": 100, "tx_hash": reversed_hex(&SHA256_HELLO_WORLD), "tx_pos": 1, "value": 546 },
        { "height": -1, "tx_hash": "ab".repeat(32), "tx_pos": 0, "value": -1 },
    ]);
    let utxos = decode_listunspent(&ok).expect("listunspent");
    assert_eq!(utxos.len(), 2);
    assert_eq!(utxos[0].height, 100);
    assert_eq!(utxos[0].tx_hash, Hash256::from_stored(SHA256_HELLO_WORLD));
    assert_eq!(utxos[0].tx_pos, 1);
    assert_eq!(utxos[0].value_sats, 546);
    assert_eq!(utxos[1].height, -1);
    assert_eq!(utxos[1].value_sats, -1);

    assert!(decode_listunspent(&json!({"height": 1})).is_err());
    assert!(decode_listunspent(&json!([{"height": 1, "tx_hash": "00".repeat(32)}])).is_err());
}

#[test]
fn decode_merkle_result_forms() {
    let branch = reversed_hex(&SHA256_HELLO_WORLD);
    let ok = json!({ "block_height": 1000, "pos": 42, "merkle": [branch, "ff".repeat(32)] });
    let proof = decode_merkle_result(&ok).expect("merkle");
    assert_eq!(proof.block_height, 1000);
    assert_eq!(proof.pos, 42);
    assert_eq!(proof.merkle.len(), 2);
    assert_eq!(proof.merkle[0], Hash256::from_stored(SHA256_HELLO_WORLD));

    assert!(decode_merkle_result(&json!([1])).is_err());
    assert!(decode_merkle_result(&json!({ "pos": 1 })).is_err());
    assert!(decode_merkle_result(&json!({ "block_height": 1, "pos": 1 })).is_err());
    assert!(decode_merkle_result(&json!({ "block_height": 1, "pos": 1, "merkle": [3] })).is_err());
}

#[test]
fn decode_hex_string_forms() {
    assert_eq!(
        decode_hex_string(&json!("deadbeef")).expect("hex"),
        vec![0xde, 0xad, 0xbe, 0xef]
    );
    assert_eq!(
        decode_hex_string(&json!("")).expect("empty"),
        Vec::<u8>::new()
    );
    assert!(decode_hex_string(&json!("abc")).is_err(), "odd length");
    assert!(decode_hex_string(&json!("zz")).is_err(), "non-hex");
    assert!(decode_hex_string(&json!(null)).is_err(), "null");
}

#[test]
fn decode_status_form() {
    assert_eq!(decode_status(&json!("0abc")).expect("status"), "0abc");
    assert!(decode_status(&json!([1])).is_err());
}

#[test]
fn untrusted_verifier_builds_from_embedded_anchor() {
    // The embedded dummy anchor must parse and the builder must accept it;
    // a corrupted constant would make every TLS connect fail.
    rl_electrum::UntrustedServerCert::new().expect("verifier builds");
}

// ---------------------------------------------------------------------------
// scripted TCP server: one test per call + the error cases
// ---------------------------------------------------------------------------

#[tokio::test]
async fn server_version_records_banner_and_sends_protocol() {
    let (mut client, mut rx) = client_with(vec![
        "{\"id\":1,\"result\":\"ElectrumX 1.16.0\"}".to_string(),
        "{\"id\":2,\"result\":[\"ElectrumX 1.16.0\",\"1.4\"]}".to_string(),
    ])
    .await;

    let banner = client.server_version().await.expect("version");
    assert_eq!(banner, "ElectrumX 1.16.0");

    let req = take_request(&mut rx).await;
    assert_eq!(req["id"], 1);
    assert_eq!(req["method"], "server.version");
    assert_eq!(req["params"][0], USER_AGENT);
    assert_eq!(req["params"][1], PROTOCOL);

    // Recorded in the ServerInfo provenance.
    assert_eq!(
        client.server_info().version.as_deref(),
        Some("ElectrumX 1.16.0")
    );

    // Current ElectrumX returns [banner, protocol] — also accepted.
    let banner2 = client.server_version().await.expect("version array");
    assert_eq!(banner2, "ElectrumX 1.16.0");
}

#[tokio::test]
async fn scripthash_get_history_round_trip() {
    let sh = "11".repeat(32);
    let reply = json!({
        "id": 1,
        "result": [
            { "tx_hash": reversed_hex(&SHA256_HELLO_WORLD), "height": 2000 },
            { "tx_hash": sh, "height": -1 },
        ],
    });
    let (mut client, mut rx) = client_with(vec![reply.to_string()]).await;

    let entries = client.scripthash_get_history(&sh).await.expect("history");
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[0],
        HistoryEntry {
            tx_hash: Hash256::from_stored(SHA256_HELLO_WORLD),
            height: 2000,
        }
    );
    assert_eq!(entries[1].height, -1);

    let req = take_request(&mut rx).await;
    assert_eq!(req["method"], "blockchain.scripthash.get_history");
    assert_eq!(req["params"][0], sh);
}

#[tokio::test]
async fn scripthash_get_history_empty() {
    let (mut client, mut rx) = client_with(vec!["{\"id\":1,\"result\":[]}".to_string()]).await;
    let entries = client
        .scripthash_get_history("00".repeat(32).as_str())
        .await
        .expect("empty");
    assert!(entries.is_empty());
    let _ = take_request(&mut rx).await;
}

#[tokio::test]
async fn scripthash_list_unspent_round_trip() {
    let reply = json!({
        "id": 1,
        "result": [
            { "height": 100, "tx_hash": reversed_hex(&SHA256_HELLO_WORLD), "tx_pos": 3, "value": 546 },
            { "height": -1, "tx_hash": "ab".repeat(32), "tx_pos": 0, "value": -1 },
        ],
    });
    let (mut client, mut rx) = client_with(vec![reply.to_string()]).await;

    let utxos = client
        .scripthash_list_unspent("22".repeat(32).as_str())
        .await
        .expect("utxos");
    assert_eq!(utxos.len(), 2);
    assert_eq!(
        utxos[0],
        Utxo {
            height: 100,
            tx_hash: Hash256::from_stored(SHA256_HELLO_WORLD),
            tx_pos: 3,
            value_sats: 546,
        }
    );
    assert_eq!(utxos[1].height, -1);
    assert_eq!(utxos[1].value_sats, -1);
    let _ = take_request(&mut rx).await;
}

#[tokio::test]
async fn subscribe_returns_initial_status_then_notification() {
    let sh = "33".repeat(32);
    let (mut client, mut rx) = client_with(vec![
        "{\"id\":1,\"result\":\"aaaa\"}".to_string(),
        format!(
            "{{\"id\":null,\"method\":\"blockchain.scripthash.subscribe\",\"params\":[{{\"scripthash\":\"{sh}\",\"status\":\"bbbb\"}}]}}"
        ),
    ])
    .await;

    let status = client.scripthash_subscribe(&sh).await.expect("subscribe");
    assert_eq!(status, "aaaa");

    let req = take_request(&mut rx).await;
    assert_eq!(req["method"], "blockchain.scripthash.subscribe");
    assert_eq!(req["params"][0], sh);

    let updated = client
        .scripthash_notification(&sh)
        .await
        .expect("notification");
    assert_eq!(updated, "bbbb");
}

#[tokio::test]
async fn subscribe_notification_rejects_other_scripthash() {
    let sh = "44".repeat(32);
    let other = "55".repeat(32);
    let (mut client, rx) = client_with(vec![format!(
        "{{\"id\":null,\"method\":\"blockchain.scripthash.subscribe\",\"params\":[{{\"scripthash\":\"{other}\",\"status\":\"c\"}}]}}"
    )])
    .await;

    let err = client
        .scripthash_notification(&sh)
        .await
        .expect_err("wrong scripthash");
    assert!(matches!(err, ElectrumError::Malformed(_)));
    drop(rx);
}

#[tokio::test]
async fn subscribe_notification_rejects_numbered_reply() {
    let (mut client, rx) = client_with(vec!["{\"id\":7,\"result\":\"x\"}".to_string()]).await;
    let err = client
        .scripthash_notification("44".repeat(32).as_str())
        .await
        .expect_err("id");
    assert!(matches!(err, ElectrumError::Malformed(_)));
    drop(rx);
}

#[tokio::test]
async fn tx_get_raw_decodes_hex() {
    let txid = Hash256::from_stored(SHA256_HELLO_WORLD);
    let (mut client, mut rx) =
        client_with(vec!["{\"id\":1,\"result\":\"deadbeef00\"}".to_string()]).await;

    let raw = client.tx_get_raw(&txid).await.expect("raw");
    assert_eq!(raw, vec![0xde, 0xad, 0xbe, 0xef, 0x00]);

    let req = take_request(&mut rx).await;
    assert_eq!(req["method"], "blockchain.transaction.get");
    assert_eq!(req["params"][0], txid.to_display_hex());
}

#[tokio::test]
async fn tx_get_merkle_round_trip() {
    let txid = Hash256::from_stored(SHA256_HELLO_WORLD);
    let reply = json!({
        "id": 1,
        "result": {
            "block_height": 123,
            "pos": 7,
            "merkle": [reversed_hex(&SHA256_HELLO_WORLD)],
        },
    });
    let (mut client, mut rx) = client_with(vec![reply.to_string()]).await;

    let proof = client.tx_get_merkle(&txid, 123).await.expect("merkle");
    assert_eq!(
        proof,
        MerkleProof {
            block_height: 123,
            pos: 7,
            merkle: vec![Hash256::from_stored(SHA256_HELLO_WORLD)],
        }
    );

    let req = take_request(&mut rx).await;
    assert_eq!(req["method"], "blockchain.transaction.get_merkle");
    assert_eq!(req["params"][0], txid.to_display_hex());
    assert_eq!(req["params"][1], 123);
}

#[tokio::test]
async fn block_header_proof_round_trip() {
    let root = reversed_hex(&SHA256_HELLO_WORLD);
    let header = "00".repeat(80);
    let (mut client, mut rx) = client_with(vec![format!(
        "{{\"id\":1,\"result\":{{\"header\":\"{header}\",\"root\":\"{root}\",\"branch\":[\"{root}\"]}}}}"
    )])
    .await;

    let proof = client.block_header_proof(12, 12).await.expect("proof");
    assert_eq!(
        proof,
        HeaderProof {
            height: 12,
            header_hex: Some(header),
            root: Some(root.clone()),
            branch: vec![root],
        }
    );

    let req = take_request(&mut rx).await;
    assert_eq!(req["method"], "blockchain.block.header");
    assert_eq!(req["params"][0], 12);
    assert_eq!(req["params"][1], 12);
}

#[tokio::test]
async fn block_header_proof_plain_form_when_cp_zero() {
    // Live ElectrumX answers (h, 0) with the raw header as a bare hex
    // string — no object, no root.
    let header = "04".repeat(80);
    let (mut client, mut rx) =
        client_with(vec![format!("{{\"id\":1,\"result\":\"{header}\"}}")]).await;

    let proof = client.block_header_proof(0, 0).await.expect("plain proof");
    assert_eq!(
        proof,
        HeaderProof {
            height: 0,
            header_hex: Some(header),
            root: None,
            branch: Vec::new(),
        }
    );

    let req = take_request(&mut rx).await;
    assert_eq!(req["params"][0], 0);
    assert_eq!(req["params"][1], 0);
}

// ---------------------------------------------------------------------------
// error cases
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rpc_error_object_is_typed() {
    let (mut client, rx) = client_with(vec![
        "{\"id\":1,\"error\":{\"code\":-8,\"message\":\"Unknown method\"}}".to_string(),
    ])
    .await;
    let err = client.server_version().await.expect_err("rpc error");
    match err {
        ElectrumError::Rpc { code, message } => {
            assert_eq!(code, -8);
            assert_eq!(message, "Unknown method");
        }
        other => panic!("expected Rpc, got {other:?}"),
    }
    drop(rx);
}

#[tokio::test]
async fn malformed_line_is_typed() {
    let (mut client, rx) = client_with(vec!["this is not json".to_string()]).await;
    let err = client.server_version().await.expect_err("malformed");
    assert!(matches!(err, ElectrumError::Malformed(_)));
    drop(rx);
}

#[tokio::test]
async fn wrong_id_is_malformed() {
    let (mut client, rx) = client_with(vec!["{\"id\":99,\"result\":\"x\"}".to_string()]).await;
    let err = client.server_version().await.expect_err("id");
    assert!(matches!(err, ElectrumError::Malformed(_)));
    drop(rx);
}

#[tokio::test]
async fn missing_result_and_error_is_malformed() {
    let (mut client, rx) = client_with(vec!["{\"id\":1}".to_string()]).await;
    let err = client.server_version().await.expect_err("missing");
    assert!(matches!(err, ElectrumError::Malformed(_)));
    drop(rx);
}

#[tokio::test]
async fn bad_result_shape_is_malformed() {
    // A history entry with a non-hex tx_hash must be Malformed, not panic.
    let (mut client, rx) = client_with(vec![
        "{\"id\":1,\"result\":[{\"tx_hash\":\"zz\",\"height\":1}]}".to_string(),
    ])
    .await;
    let err = client
        .scripthash_get_history("00".repeat(32).as_str())
        .await
        .expect_err("bad txid");
    assert!(matches!(err, ElectrumError::Malformed(_)));
    drop(rx);
}

#[tokio::test]
async fn read_timeout_when_server_stays_silent() {
    let (addr, rx_requests) = spawn_scripted(Vec::new()).await;
    let mut client = ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", addr.port()))
        .await
        .expect("connect")
        .with_read_timeout(Duration::from_millis(200));
    let start = std::time::Instant::now();
    let err = client.server_version().await.expect_err("timeout");
    assert!(matches!(err, ElectrumError::Timeout));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "timed out too late"
    );
    drop(rx_requests);
}

#[tokio::test]
async fn clean_eof_is_disconnected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        // Read the request to completion first, then close: a clean FIN
        // after the request (no reply). Dropping before the request
        // arrives races a RST, which would surface as Io, not EOF.
        let mut reader = tokio::io::BufReader::new(&mut stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read request");
        drop(stream); // close after the request — no reply
    });
    let mut client = ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", addr.port()))
        .await
        .expect("connect")
        .with_read_timeout(Duration::from_secs(5));
    let err = client.server_version().await.expect_err("eof");
    assert!(matches!(err, ElectrumError::Disconnected));
}

#[tokio::test]
async fn connect_refused_is_typed() {
    // Nothing listens on this port.
    let ep = Endpoint::tcp("127.0.0.1", 1);
    let err = ElectrumClient::connect(&ep).await.expect_err("refused");
    assert!(matches!(err, ElectrumError::Connect { .. }));
}

// ---------------------------------------------------------------------------
// SOCKS5: the domain target proves DNS resolves proxy-side
// ---------------------------------------------------------------------------

#[tokio::test]
async fn socks5_routes_domain_target_and_carries_frames() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let proxy_addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        // Greeting: 05 01 00 (one method offered: no-auth).
        let mut greeting = [0u8; 3];
        stream.read_exact(&mut greeting).await.expect("greeting");
        assert_eq!(greeting, [5, 1, 0], "greeting");
        stream.write_all(&[5, 0]).await.expect("greeting reply");
        // CONNECT request: 05 01 00 ATYP …
        let mut head = [0u8; 4];
        stream.read_exact(&mut head).await.expect("connect head");
        assert_eq!(&head[..3], &[5, 1, 0], "connect head");
        let domain = match head[3] {
            3 => {
                let mut len = [0u8; 1];
                stream.read_exact(&mut len).await.expect("domain len");
                let mut name = vec![0u8; len[0] as usize];
                stream.read_exact(&mut name).await.expect("domain name");
                name
            }
            other => panic!("expected a domain target (ATYP 3), got ATYP {other}"),
        };
        let mut port = [0u8; 2];
        stream.read_exact(&mut port).await.expect("target port");
        // ATYP 3 + the *hostname* (not an IP literal) is what proves the
        // proxy resolves DNS.
        assert_eq!(
            String::from_utf8(domain).expect("utf8"),
            "x1.raptoreum.com",
            "the target must arrive as a domain name"
        );
        assert_eq!(u16::from_be_bytes(port), 50001);
        // Success reply; bound address 0.0.0.0:0.
        stream
            .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
            .await
            .expect("connect reply");
        // From here the socket *is* the target host: play an ElectrumX
        // server answering server.version.
        let mut buf = tokio::io::BufReader::new(&mut stream);
        let mut line = String::new();
        buf.read_line(&mut line).await.expect("request line");
        let v: Value = serde_json::from_str(&line).expect("request json");
        assert_eq!(v["method"], "server.version");
        stream
            .write_all(b"{\"id\":1,\"result\":\"ElectrumX 1.16.0\"}\n")
            .await
            .expect("reply");
    });

    let proxy = ProxyAddr {
        host: "127.0.0.1".to_string(),
        port: proxy_addr.port(),
    };
    let ep = Endpoint::socks5_tcp(&proxy, "x1.raptoreum.com", 50001);
    let mut client = ElectrumClient::connect(&ep)
        .await
        .expect("connect via socks5");
    let banner = client.server_version().await.expect("version");
    assert_eq!(banner, "ElectrumX 1.16.0");
    let info = client.server_info().clone();
    assert_eq!(
        info,
        ServerInfo {
            host: "x1.raptoreum.com".to_string(),
            port: 50001,
            transport: TransportKind::Socks5Tcp,
            version: Some("ElectrumX 1.16.0".to_string()),
            cert_fingerprint: None,
        }
    );
}

// ---------------------------------------------------------------------------
// pipelined bursts (P4-G-F11): id matching, one bad reply fails the batch,
// the 32-in-flight window cap
// ---------------------------------------------------------------------------

/// A GATED scripted server: unlike [`spawn_scripted`] (which writes every
/// reply up front), this one answers each request only after reading it,
/// and it READS AHEAD — a reader task counts every request the client
/// sent as soon as it arrives (that is the client's in-flight count, as
/// observed from the server side) while a writer task replies one every
/// few milliseconds. The maximum counted is what
/// `request_many_window_cap_holds` asserts against the window.
async fn spawn_gated(max_pending_out: Arc<AtomicUsize>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let max_pending = max_pending_out;
    tokio::spawn(async move {
        let (stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(_) => return,
        };
        let (read_half, mut write_half) = tokio::io::split(stream);
        let pending = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let r_p = pending.clone();
        let reader = tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let v: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let n = r_p.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = max_pending.fetch_max(n, Ordering::Relaxed);
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        let w_p = pending;
        let writer = async {
            while let Some(v) = rx.recv().await {
                let id = v.get("id").cloned().unwrap_or(Value::Null);
                // Slow replies: the client's window must do the pacing.
                tokio::time::sleep(Duration::from_millis(5)).await;
                let out = format!("{{\"id\":{id},\"result\":\"r{id}\"}}\n");
                if write_half.write_all(out.as_bytes()).await.is_err() {
                    break;
                }
                let _ = write_half.flush().await;
                w_p.fetch_sub(1, Ordering::Relaxed);
            }
        };
        let (reader_result, _) = tokio::join!(reader, writer);
        // The reader task owns the socket's read half; a join error here
        // means the test runtime panicked — nothing else to do.
        let _ = reader_result;
    });
    addr
}

/// Out-of-order replies match their requests by JSON-RPC id: the server
/// answers 5..1 while the client asked 1..5, and each position of the
/// result still carries its own request's reply.
#[tokio::test]
async fn request_many_out_of_order_replies_match_their_requests() {
    let replies: Vec<String> = (1..=5u64)
        .rev()
        .map(|id| format!("{{\"id\":{id},\"result\":\"r{id}\"}}"))
        .collect();
    let (mut client, mut rx) = client_with(replies).await;
    let reqs: Vec<(&str, Value)> = (0..5)
        .map(|i| ("blockchain.transaction.get", json!([format!("tx{i}")])))
        .collect();

    let out = client.request_many(&reqs).await.expect("burst completes");

    assert_eq!(out.len(), 5, "one result per request");
    for (i, v) in out.iter().enumerate() {
        assert_eq!(
            v.as_str(),
            Some(format!("r{}", i + 1).as_str()),
            "position {i} carries its own request's reply"
        );
    }
    // The request lines keep their methods and params in ask order.
    for i in 0..5 {
        let r = take_request(&mut rx).await;
        assert_eq!(
            r.get("method").and_then(Value::as_str),
            Some("blockchain.transaction.get")
        );
        assert_eq!(r["params"][0].as_str(), Some(format!("tx{i}").as_str()));
    }
}

/// One JSON-RPC error object among valid replies fails the whole burst —
/// nothing partial is returned (P4-G-F11 decision 2).
#[tokio::test]
async fn request_many_one_bad_reply_fails_the_batch() {
    let replies: Vec<String> = [
        r#"{"id":1,"result":"ok1"}"#,
        r#"{"id":2,"error":{"code":-8,"message":"Unknown method"}}"#,
        r#"{"id":3,"result":"ok3"}"#,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    let (mut client, _rx) = client_with(replies).await;
    let reqs: Vec<(&str, Value)> = [
        ("blockchain.transaction.get", json!([])),
        ("blockchain.transaction.get", json!([])),
        ("blockchain.transaction.get", json!([1])),
    ]
    .to_vec();

    let err = client
        .request_many(&reqs)
        .await
        .expect_err("one error object must fail the whole burst");
    match &err {
        ElectrumError::Rpc { code, message } => {
            assert_eq!(*code, -8);
            assert_eq!(message, "Unknown method");
        }
        other => panic!("expected the Rpc error object, got {other:?}"),
    }
}

/// A reply line whose id is not among the burst's ids is malformed (a
/// pushed notification or a stray numbered reply in burst mode).
#[tokio::test]
async fn request_many_unsolicited_line_is_malformed() {
    let replies: Vec<String> = [
        r#"{"id":null,"method":"blockchain.scripthash.subscribe","params":[{"scripthash":"ab","status":"cd"}]}"#,
        r#"{"id":1,"result":"ok1"}"#,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    let (mut client, _rx) = client_with(replies).await;
    let reqs: Vec<(&str, Value)> = vec![("m", json!([]))];

    let err = client
        .request_many(&reqs)
        .await
        .expect_err("a null-id notification in burst mode is malformed");
    assert!(matches!(err, ElectrumError::Malformed(_)));
}

/// P6-X128: the new-block push of a headers subscription (ElectrumX 1.16
/// sends it without an id; a null id is the same) may arrive between the
/// replies of a burst or before a single reply. It is skipped, and every
/// reply still reaches its own request.
#[tokio::test]
async fn header_pushes_between_replies_are_skipped() {
    let push = r#"{"jsonrpc":"2.0","method":"blockchain.headers.subscribe","params":[{"hex":"00","height":7}]}"#;
    let null_push = r#"{"id":null,"method":"blockchain.headers.subscribe","params":[]}"#;
    let replies: Vec<String> = [
        push,
        r#"{"id":2,"result":"two"}"#,
        null_push,
        push,
        r#"{"id":1,"result":"one"}"#,
        push,
        r#"{"id":3,"result":[]}"#,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    let (mut client, _rx) = client_with(replies).await;
    let reqs: Vec<(&str, Value)> = vec![("a", json!([])), ("b", json!([]))];
    let out = client
        .request_many(&reqs)
        .await
        .expect("the burst completes");
    assert_eq!(out, vec![json!("one"), json!("two")]);
    let hist = client
        .scripthash_get_history(&"ab".repeat(32))
        .await
        .expect("the single reply after a push");
    assert!(hist.is_empty());
}

/// P6-X128: a server that only pushes never holds a wait open: after a few
/// pushes the reply is malformed.
#[tokio::test]
async fn header_pushes_alone_do_not_hold_a_wait_open() {
    let push = r#"{"jsonrpc":"2.0","method":"blockchain.headers.subscribe","params":[{"hex":"00","height":7}]}"#;
    let (mut client, _rx) = client_with(vec![push.to_string(); 40]).await;
    let reqs: Vec<(&str, Value)> = vec![("a", json!([]))];
    let err = client
        .request_many(&reqs)
        .await
        .expect_err("no reply ever came");
    assert!(
        matches!(&err, ElectrumError::Malformed(m) if m.contains("announcements")),
        "{err:?}"
    );
}

/// The window cap holds: 40 requests on a gated server never leave more
/// than the 32-reply window in flight (a client without the window would
/// let all 40 pile up), and all 40 still complete.
#[tokio::test]
async fn request_many_window_cap_holds() {
    let max_pending = Arc::new(AtomicUsize::new(0));
    let addr = spawn_gated(max_pending.clone()).await;
    let mut client = ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", addr.port()))
        .await
        .expect("connect")
        .with_read_timeout(Duration::from_secs(10));

    let reqs: Vec<(&str, Value)> = (0..40).map(|_| ("m", json!([]))).collect();
    let out = client.request_many(&reqs).await.expect("burst completes");

    assert_eq!(out.len(), 40, "every request is answered");
    assert!(
        max_pending.load(Ordering::Relaxed) <= 32,
        "the window cap was exceeded: {} requests in flight at once",
        max_pending.load(Ordering::Relaxed)
    );
    assert!(
        max_pending.load(Ordering::Relaxed) >= 16,
        "the burst never kept the pipe full (max {} in flight)",
        max_pending.load(Ordering::Relaxed)
    );
}

/// The typed history burst: two scripthashes, replies arriving out of
/// order — each decoded history lands under its own request's position,
/// mempool entries (`height == -1`) included.
#[tokio::test]
async fn scripthash_get_histories_burst_decodes_per_position() {
    let sh1 = reversed_hex(&SHA256_HELLO_WORLD);
    let sh2 = "bb".repeat(32);
    let replies = vec![
        // id 2 (the second ask) arrives first.
        format!(r#"{{"id":2,"result":[{{"tx_hash":"{sh2}","height":7}}]}}"#),
        format!(
            r#"{{"id":1,"result":[{{"tx_hash":"{sh1}","height":3}},{{"tx_hash":"{sh1}","height":-1}}]}}"#
        ),
    ];
    let (mut client, mut rx) = client_with(replies).await;

    let hs = client
        .scripthash_get_histories(&[&sh1, &sh2])
        .await
        .expect("burst decodes");

    assert_eq!(hs.len(), 2);
    assert_eq!(hs[0].len(), 2);
    assert_eq!(hs[0][0].tx_hash.to_display_hex(), sh1);
    assert_eq!(hs[0][0].height, 3);
    assert_eq!(hs[0][1].height, -1);
    assert_eq!(hs[1].len(), 1);
    assert_eq!(hs[1][0].tx_hash.to_display_hex(), sh2);
    assert_eq!(hs[1][0].height, 7);

    for i in 0..2 {
        let r = take_request(&mut rx).await;
        assert_eq!(
            r.get("method").and_then(Value::as_str),
            Some("blockchain.scripthash.get_history")
        );
        let want = if i == 0 { sh1.as_str() } else { sh2.as_str() };
        assert_eq!(r["params"][0].as_str(), Some(want));
    }
}

// ---------------------------------------------------------------------------
// P4F-6: the reply cap, the read deadline, the headers.subscribe tip read
// ---------------------------------------------------------------------------

/// Finding 011: a server that streams a line without a newline must hit
/// the 8 MiB reply cap and be refused as a typed `Malformed` — not grow
/// the buffer until the allocator aborts the process. 16 MiB of bytes,
/// no newline.
#[tokio::test]
async fn endless_line_is_refused_at_the_reply_cap() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut w = stream;
        let chunk: Vec<u8> = vec![b'a'; 1 << 20]; // 1 MiB
        for _ in 0..16 {
            if w.write_all(&chunk).await.is_err() {
                break;
            }
        }
        // no newline — the line is endless; keep the socket open so the
        // client cannot fall back to an EOF error.
        let _ = w.flush().await;
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    let mut client = ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", addr.port()))
        .await
        .expect("connect")
        .with_read_timeout(Duration::from_secs(10));
    let err = client
        .server_version()
        .await
        .expect_err("the cap must fire");
    match &err {
        ElectrumError::Malformed(msg) => {
            assert!(msg.contains("cap"), "the refusal must name the cap: {msg}")
        }
        other => panic!("expected the Malformed cap refusal, got {other:?}"),
    }
}

/// The cap is generous enough for real replies: a 160-char header
/// (the largest routine single-line reply in the fast restore) comes
/// back intact, and a hex string of exactly the cap decodes.
#[tokio::test]
async fn a_normal_reply_well_under_the_cap_is_untouched() {
    let header = "ab".repeat(80); // a full 160-char header hex
    let replies = vec![format!(r#"{{"id":1,"result":"{header}"}}"#)];
    let (mut client, _rx) = client_with(replies).await;
    let txid = Hash256::from_display_hex("cd".repeat(32).as_str()).expect("txid");
    let raw = client.tx_get_raw(&txid).await.expect("the reply is small");
    assert_eq!(raw.len(), 80);
}

/// Finding 012: with a read deadline set, a stalled reply fails at the
/// deadline — not at the per-request timeout, which is 9 s here while
/// the deadline is 500 ms.
#[tokio::test]
async fn read_deadline_bounds_a_stalled_reply() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        // Accept but never reply; keep the socket open so the client
        // hits the read bound, not an EOF.
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(stream);
    });
    let mut client = ElectrumClient::connect(&Endpoint::tcp("127.0.0.1", addr.port()))
        .await
        .expect("connect")
        .with_read_timeout(Duration::from_secs(9))
        .with_read_deadline(Instant::now() + Duration::from_millis(500));
    let started = Instant::now();
    let err = client
        .server_version()
        .await
        .expect_err("the read must fail");
    assert!(
        matches!(err, ElectrumError::Timeout),
        "an expired deadline is a timeout: {err:?}"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "the 500 ms deadline must bound the read, not the 9 s timeout: {elapsed:?}"
    );
}

/// Finding 013: the tip cross-check reads the server's own tip via
/// `blockchain.headers.subscribe` — the status object decodes to
/// `(height, display hash)`, the exact request line is sent, and the
/// matching `unsubscribe` ends the subscription (so the pushed
/// `new_block` lines cannot land between the replies of a later burst).
#[tokio::test]
async fn headers_subscribe_reports_the_servers_tip() {
    let hash = reversed_hex(&SHA256_HELLO_WORLD);
    let replies = vec![
        // The plain ElectrumX wire form: a status string "height/hash".
        format!(r#"{{"id":1,"result":"123456/{hash}"}}"#),
        r#"{"id":2,"result":true}"#.to_string(),
    ];
    let (mut client, mut rx) = client_with(replies).await;
    let (height, got) = client.headers_subscribe().await.expect("subscribe");
    assert_eq!(height, 123456);
    assert_eq!(got, hash);
    let ok = client.headers_unsubscribe().await.expect("unsubscribe");
    assert!(ok);
    let req1 = take_request(&mut rx).await;
    assert_eq!(
        req1.get("method").and_then(Value::as_str),
        Some("blockchain.headers.subscribe")
    );
    let req2 = take_request(&mut rx).await;
    assert_eq!(
        req2.get("method").and_then(Value::as_str),
        Some("blockchain.headers.unsubscribe")
    );
}

/// The wire form the LIVE Raptoreum ElectrumX actually returns (verified
/// 11-08 against x1.raptoreum.com:50001): an object `{height, hex}`
/// carrying the full tip header itself — no hash field. The client
/// decodes the header and takes its own hash.
#[tokio::test]
async fn headers_subscribe_hashes_the_servers_header_hex() {
    let hex = "00".repeat(80);
    let hash = Hash256::of(&[0u8; 80]).to_display_hex();
    let replies = vec![
        format!(r#"{{"id":1,"result":{{"height":123456,"hex":"{hex}"}}}}"#),
        r#"{"id":2,"result":true}"#.to_string(),
    ];
    let (mut client, mut rx) = client_with(replies).await;
    let (height, got) = client.headers_subscribe().await.expect("subscribe");
    assert_eq!(height, 123456);
    assert_eq!(got, hash);
    let ok = client.headers_unsubscribe().await.expect("unsubscribe");
    assert!(ok);
    let req1 = take_request(&mut rx).await;
    assert_eq!(
        req1.get("method").and_then(Value::as_str),
        Some("blockchain.headers.subscribe")
    );
    let req2 = take_request(&mut rx).await;
    assert_eq!(
        req2.get("method").and_then(Value::as_str),
        Some("blockchain.headers.unsubscribe")
    );
}

/// Why the tip check unsubscribes: a `new_block` push (id null) arriving
/// after the subscribe reply is not skipped by the single-reply read —
/// it fails the next request as malformed (id mismatch). An open
/// subscription between the tip check and the history burst would break
/// the exchange; `headers_unsubscribe` prevents it.
#[tokio::test]
async fn a_pushed_new_block_line_after_subscribe_is_malformed() {
    let replies = vec![
        r#"{"id":1,"result":{"height":100,"hash":"aa"}}"#.to_string(),
        r#"{"id":null,"result":{"status":"new_block"}}"#.to_string(),
    ];
    let (mut client, _rx) = client_with(replies).await;
    let (h, x) = client.headers_subscribe().await.expect("first subscribe");
    assert_eq!((h, x), (100, "aa".to_string()));
    let err = client
        .headers_unsubscribe()
        .await
        .expect_err("the pushed line must not be served as the reply");
    assert!(matches!(err, ElectrumError::Malformed(_)), "{err:?}");
}

/// Finding 011 (the decode side): the raw-tx hex is capped before the
/// `s.len()/2` allocation — a string over the 8 MiB reply cap is
/// refused, at the cap it decodes.
#[test]
fn decode_hex_string_enforces_the_reply_cap() {
    // Over the cap (8 * 1024 * 1024 bytes = 16 MiB of hex chars is two
    // over; use cap+2 chars to stay safely beyond it).
    let over = "ab".repeat(8 * 1024 * 1024 / 2 + 1);
    let err = decode_hex_string(&json!(over)).expect_err("over the cap");
    assert!(err.contains("cap"), "{err}");
    // At the cap: 8 MiB of hex = 4 MiB of bytes — accepted.
    let at = "ab".repeat(8 * 1024 * 1024 / 2);
    assert_eq!(
        decode_hex_string(&json!(at))
            .expect("at the cap decodes")
            .len(),
        8 * 1024 * 1024 / 2
    );
}
