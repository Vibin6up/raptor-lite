//! Live read-only probe for the Electrum 1.4 client and the proof layer
//! (PLAN §5.11; cards P4-A1-1 + P4-A1-2).
//!
//! Modes:
//!
//! * *(default)* — the P4-A1-1 wire checks against `x1.raptoreum.com` on
//!   both the plain-TCP port (50001) and the TLS port (50002):
//!
//!   * `server.version` (banner + provenance; the TLS leaf-cert
//!     fingerprint must be recorded),
//!   * `scripthash.get_history` / `listunspent` for the all-zero
//!     scripthash (a fresh address — must come back empty; read-only,
//!     no wallet data),
//!   * `blockchain.block.header(0, 0)` — the degenerate proof form: the
//!     server returns only the raw genesis header, so we verify it IS
//!     the documented genesis block by hashing it (`sha256d(header)`,
//!     the single-leaf Merkle root) against docs/spec/01-networks.md,
//!   * `blockchain.block.header(5145, 5145)` — the object proof form
//!     (header + branch + root): the root at this past height is fixed
//!     and was live-verified in ERRATA 2026-10-30 (P2-A5-2).
//!
//! * `record [host]` — card P4-A1-2 decision 4: record two real-mainnet
//!   proof vectors into `test-vectors/electrum/`, each **proven before
//!   being written** (a vector that fails `VerifiedEntry::prove` is not
//!   recorded):
//!
//!   * `above_store_base.json` — a tx at `H_ABOVE` (≥ the newest
//!     checkpoint 1460000, the header store's base): its `get_merkle`
//!     branch is verified against the held header's merkle root
//!     (decision 1); the held header's wire bytes come from the local
//!     mainnet node's `getblockheader` (read-only RPC 127.0.0.1:18776,
//!     which stands in for the P2P-synced store) and its identity is
//!     pinned by `getblockhash`,
//!   * `below_store_base.json` — a tx at `H_BELOW` (< 1460000): its
//!     block header is first proven against the embedded checkpoint
//!     table's header-merkle root (decision 2) and only then is the tx
//!     branch checked against the header's merkle root.
//!
//!   Both files carry full provenance (server, banner, tip, the RPC
//!   cross-checks, the checkpoint table row). After recording, run
//!   `cargo xtask vectors lock` from this vector card.
//!
//! Exits non-zero on any mismatch or error. No writes beyond the
//! `record` vectors, no broadcasts.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_electrum::{
    CheckpointAnchor, ElectrumClient, ElectrumError, Endpoint, HeldHeaders, HistoryEntry,
    VerifiedEntry, verify_checkpoint_header, verify_raw_tx_id, verify_tx_merkle,
};
use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use serde_json::{Value, json};

/// Mainnet genesis hash, display order (docs/spec/01-networks.md).
const GENESIS_MAINNET_DISPLAY: &str =
    "b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0";

/// Header-merkle root over `0..=5145` (cp convention, ERRATA 2026-10-30
/// P2-A5-2), display order. Height 5145 is in the past, so this value can
/// never change.
const ROOT_5145_DISPLAY: &str = "42e6d160171e360e7bf10c1384b7310a13ff1f679dc388206fcf0a6187a73413";

/// The newest checkpoint row of the embedded table — the header store's
/// base on mainnet (crates/rl-spv/checkpoints_mainnet.json).
const CP_HEIGHT: u64 = 1_460_000;
/// The above-base vector's height (≥ `CP_HEIGHT`; fixed in the past).
const H_ABOVE: u64 = 1_461_000;
/// The below-base vector's height (< `CP_HEIGHT`; fixed in the past).
const H_BELOW: u64 = 1_459_000;

/// Decode lowercase/uppercase hex (even length) into bytes.
fn hex_to_bytes(s: &str) -> Result<Vec<u8>, ElectrumError> {
    if !s.len().is_multiple_of(2) {
        return Err(ElectrumError::Malformed(format!(
            "odd hex length: {}",
            s.len()
        )));
    }
    (0..s.len() / 2)
        .map(|i| {
            u8::from_str_radix(&s[2 * i..2 * i + 2], 16)
                .map_err(|e| ElectrumError::Malformed(format!("bad hex: {e}")))
        })
        .collect()
}

/// Decode a 160-hex wire header into a [`BlockHeader`].
fn header_from_hex(s: &str) -> Result<BlockHeader, ElectrumError> {
    let raw = hex_to_bytes(s)?;
    if raw.len() != 80 {
        return Err(ElectrumError::Malformed(format!(
            "header is {} bytes (want 80)",
            raw.len()
        )));
    }
    BlockHeader::decode(&mut Decoder::new(&raw))
        .map_err(|e| ElectrumError::Malformed(format!("header does not decode: {e}")))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), ElectrumError> {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("record") => {
            let host = args
                .get(2)
                .map(String::as_str)
                .unwrap_or("x1.raptoreum.com");
            record(host).await
        }
        _ => {
            probe(
                args.get(1)
                    .map(String::as_str)
                    .unwrap_or("x1.raptoreum.com"),
            )
            .await
        }
    }
}

/// The P4-A1-1 wire checks on both transports.
async fn probe(host: &str) -> Result<(), ElectrumError> {
    for endpoint in [Endpoint::tcp(host, 50001), Endpoint::tls(host, 50002)] {
        let mut client = ElectrumClient::connect(&endpoint).await?;
        let banner = client.server_version().await?;
        println!("{} — {banner}", client.server());
        let info = client.server_info().clone();
        println!(
            "  transport={:?} fingerprint={}",
            info.transport,
            info.cert_fingerprint.as_deref().unwrap_or("-")
        );
        if info.transport.is_tls() && info.cert_fingerprint.is_none() {
            return Err(ElectrumError::Malformed(
                "TLS endpoint without a leaf-certificate fingerprint".into(),
            ));
        }

        let sh = "0".repeat(64);
        let history = client.scripthash_get_history(&sh).await?;
        let unspent = client.scripthash_list_unspent(&sh).await?;
        println!(
            "  history(entries)={len} listunspent={n}",
            len = history.len(),
            n = unspent.len()
        );
        if !history.is_empty() || !unspent.is_empty() {
            return Err(ElectrumError::Malformed(
                "the all-zero scripthash must have no history and no unspent outputs".into(),
            ));
        }

        // Degenerate form (cp_height == 0): the bare genesis header. No
        // root or branch may be reported.
        let proof = client.block_header_proof(0, 0).await?;
        if proof.root.is_some() || !proof.branch.is_empty() {
            return Err(ElectrumError::Malformed(
                "cp_height == 0 must carry no root and no branch".into(),
            ));
        }
        let header_hex = proof
            .header_hex
            .ok_or_else(|| ElectrumError::Malformed("genesis proof without a header".into()))?;
        let header = hex_to_bytes(&header_hex)?;
        let genesis_hash = Hash256::of(&header); // natural sha256d (rule 7)
        println!(
            "  genesis proof: {} bytes, sha256d={hash}",
            header.len(),
            hash = genesis_hash.to_display_hex()
        );
        if genesis_hash.to_display_hex() != GENESIS_MAINNET_DISPLAY {
            return Err(ElectrumError::Malformed(format!(
                "genesis header mismatch: got {}, expected {GENESIS_MAINNET_DISPLAY}",
                genesis_hash.to_display_hex()
            )));
        }

        // Object form (cp_height > 0): header + branch + root; the root at
        // the past height 5145 must equal the ERRATA-verified value.
        let proof5k = client.block_header_proof(5145, 5145).await?;
        let root = proof5k
            .root
            .as_deref()
            .ok_or_else(|| ElectrumError::Malformed("height-5145 proof without a root".into()))?;
        let branch_len = proof5k.branch.len();
        println!("  proof@5145: root={root} branch(len)={branch_len}");
        if root != ROOT_5145_DISPLAY {
            return Err(ElectrumError::Malformed(format!(
                "root mismatch at 5145: got {root}, expected {ROOT_5145_DISPLAY}",
            )));
        }
        if branch_len == 0 {
            return Err(ElectrumError::Malformed(
                "height-5145 proof without a branch".into(),
            ));
        }
    }
    println!("electrum_probe OK");
    Ok(())
}

// ---------------------------------------------------------------------------
// record mode (card P4-A1-2 decision 4)
// ---------------------------------------------------------------------------

/// The checkpoint-table row at `CP_HEIGHT` plus the anchor built from it
/// (decision 2): the table's stored header-merkle root there is exactly
/// what `checkpoint_prefix_root` produces over the full leaf prefix —
/// pinned by the table and `test-vectors/LOCK.sha256`.
async fn load_anchor() -> Result<(CheckpointAnchor, String, String), ElectrumError> {
    let path = repo_root()?.join("crates/rl-spv/checkpoints_mainnet.json");
    let text = fs::read_to_string(&path)
        .map_err(|e| ElectrumError::Malformed(format!("{}: {e}", path.display())))?;
    let table: Value = serde_json::from_str(&text)
        .map_err(|e| ElectrumError::Malformed(format!("{}: {e}", path.display())))?;
    let row = table["checkpoints"]
        .as_array()
        .ok_or_else(|| ElectrumError::Malformed("table without a checkpoints array".into()))?
        .iter()
        .find(|r| r["height"].as_u64() == Some(CP_HEIGHT))
        .ok_or_else(|| {
            ElectrumError::Malformed(format!("table has no row at height {CP_HEIGHT}"))
        })?;
    let hash = row["hash"]
        .as_str()
        .ok_or_else(|| ElectrumError::Malformed("row without a hash".into()))?
        .to_string();
    let root = row["merkleRoot"]
        .as_str()
        .ok_or_else(|| ElectrumError::Malformed("row without a merkleRoot".into()))?
        .to_string();
    let anchor = CheckpointAnchor {
        height: CP_HEIGHT,
        root: Hash256::from_display_hex(&root)
            .map_err(|e| ElectrumError::Malformed(format!("row merkleRoot: {e}")))?,
    };
    Ok((anchor, hash, root))
}

/// The worktree root (two levels above the crate manifest dir).
fn repo_root() -> Result<PathBuf, ElectrumError> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(Path::to_path_buf)
        .ok_or_else(|| ElectrumError::Malformed("manifest dir not under a repo root".into()))
}

/// Read the node cookie (`user:pass`, first non-empty line) for Basic
/// auth.
fn read_cookie() -> Result<String, ElectrumError> {
    let home = env::var("HOME").map_err(|e| ElectrumError::Malformed(format!("$HOME: {e}")))?;
    let path = PathBuf::from(home).join(".cache/raptor-lite/p0-04-node/.cookie");
    let text = fs::read_to_string(&path)
        .map_err(|e| ElectrumError::Malformed(format!("{}: {e}", path.display())))?;
    text.lines()
        .find(|l| !l.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| ElectrumError::Malformed("cookie file is empty".into()))
}

/// Minimal base64 for the ASCII cookie (no padding tricks needed beyond
/// the standard one; input is `user:pass`).
fn b64(input: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// One read-only JSON-RPC call to the local mainnet node (HTTP/1.1 over
/// raw TCP; cookie Basic auth; `Connection: close` so one read to EOF
/// gets the whole reply). Read-only methods only — never stop or
/// restart the node.
async fn rpc(auth: &str, method: &str, params: Vec<Value>) -> Result<Value, ElectrumError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body =
        serde_json::json!({ "jsonrpc": "1.0", "id": "probe", "method": method, "params": params });
    let body = body.to_string();
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", 18776))
        .await
        .map_err(|e| ElectrumError::Connect {
            host: "127.0.0.1".into(),
            port: 18776,
            reason: e.to_string(),
        })?;
    let request = format!(
        "POST / HTTP/1.1\r\nHost: 127.0.0.1:18776\r\nAuthorization: Basic {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        b64(auth.as_bytes()),
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(ElectrumError::Io)?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let n = stream.read(&mut tmp).await.map_err(ElectrumError::Io)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    let body_start = text
        .find("\r\n\r\n")
        .ok_or_else(|| ElectrumError::Malformed("rpc reply without a header/body split".into()))?
        + 4;
    let v: Value = serde_json::from_str(&text[body_start..])
        .map_err(|e| ElectrumError::Malformed(format!("rpc reply is not JSON: {e}")))?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        return Err(ElectrumError::Malformed(format!(
            "rpc {method} error: {err}"
        )));
    }
    Ok(v["result"].clone())
}

/// "The headers we hold" for the record pass: the store starts at the
/// newest checkpoint; `held` are the headers fetched via read-only RPC
/// (the P2P-synced store's stand-in).
#[derive(Clone)]
struct ProbeStore {
    base: u64,
    tip: u64,
    held: BTreeMap<u64, BlockHeader>,
}

impl HeldHeaders for ProbeStore {
    fn base(&self) -> u64 {
        self.base
    }
    fn tip(&self) -> u64 {
        self.tip
    }
    fn header_at(&self, height: u64) -> Option<BlockHeader> {
        self.held.get(&height).copied()
    }
}

/// Record one vector at `h`: pick a non-coinbase tx in the block (via
/// read-only RPC), fetch Electrum's claims, verify them all (decisions
/// 1, 2, 5) — pure checks AND the full `VerifiedEntry::prove` round
/// trip — and build the vector document.
async fn record_tx(
    auth: &str,
    client: &mut ElectrumClient,
    anchor: &CheckpointAnchor,
    cp_header: &BlockHeader,
    tip: u64,
    mut h: u64,
    below: bool,
) -> Result<Value, ElectrumError> {
    // The block's identity and a non-coinbase tx in its middle (index 0
    // is the coinbase). Mainnet blocks are sparse — most carry the
    // coinbase only — so scan down from `h` (at most 500 blocks) for
    // one with a non-coinbase tx. Below base the scan stays below the
    // checkpoint; above base it stays strictly above it.
    let start = h;
    let mut found: Option<(String, Vec<Value>)> = None;
    for _ in 0..500 {
        let block_hash = rpc(auth, "getblockhash", vec![json!(h)])
            .await?
            .as_str()
            .ok_or_else(|| ElectrumError::Malformed("getblockhash without a string result".into()))?
            .to_string();
        let block = rpc(auth, "getblock", vec![json!(&block_hash), json!(true)]).await?;
        let txids = block["tx"]
            .as_array()
            .ok_or_else(|| ElectrumError::Malformed("getblock without a tx array".into()))?
            .clone();
        if txids.len() >= 2 {
            found = Some((block_hash, txids));
            break;
        }
        if below {
            if h == 1 {
                return Err(ElectrumError::Malformed(
                    "no populated block below the reference height".into(),
                ));
            }
        } else if h == CP_HEIGHT + 1 {
            return Err(ElectrumError::Malformed(
                "no populated block above the store base".into(),
            ));
        }
        h -= 1;
    }
    let (block_hash, txids) = found.ok_or_else(|| {
        ElectrumError::Malformed(format!("no populated block within 500 of {start}"))
    })?;
    if start != h {
        println!("    (scanned down: {start} -> {h})");
    }
    let idx = txids.len() / 2;
    let txid_s = txids[idx]
        .as_str()
        .ok_or_else(|| ElectrumError::Malformed(format!("txid at index {idx} is not a string")))?;
    let txid = Hash256::from_display_hex(txid_s)
        .map_err(|e| ElectrumError::Malformed(format!("txid at index {idx}: {e}")))?;

    // Electrum's claims for the tx.
    let merkle = client.tx_get_merkle(&txid, h).await?;
    let raw = client.tx_get_raw(&txid).await?;

    // The header: held (above base — wire bytes from read-only RPC) or
    // checkpoint-proven (below base — the server's own proof, verified
    // against the table root before use).
    let (header_hex, cp_proof): (String, Option<Value>) = if below {
        let proof = client.block_header_proof(h, anchor.height).await?;
        let hhex = proof.header_hex.ok_or_else(|| {
            ElectrumError::Malformed(format!("below-base proof at {h} without a header"))
        })?;
        (
            hhex,
            Some(json!({
                "branch": proof.branch,
                "root": proof.root,
            })),
        )
    } else {
        (
            // Raptoreum Core's getblockheader is verbose-by-default;
            // `false` selects the 160-hex wire header.
            rpc(
                auth,
                "getblockheader",
                vec![json!(&block_hash), json!(false)],
            )
            .await?
            .as_str()
            .ok_or_else(|| ElectrumError::Malformed("getblockheader without a hex result".into()))?
            .to_string(),
            None,
        )
    };
    let header = header_from_hex(&header_hex)?;
    if header.hash().to_display_hex() != block_hash {
        return Err(ElectrumError::Malformed(format!(
            "header hash {} != getblockhash {block_hash} at {h}",
            header.hash().to_display_hex()
        )));
    }

    // Decision 2 first (below base): the header proof must verify
    // against the table root before the header may be trusted.
    if let Some(cp) = &cp_proof {
        let reported = Hash256::from_display_hex(
            cp["root"]
                .as_str()
                .ok_or_else(|| ElectrumError::Malformed("cp proof without a root".into()))?,
        )
        .map_err(|e| ElectrumError::Malformed(format!("cp proof root: {e}")))?;
        let branch = cp["branch"]
            .as_array()
            .ok_or_else(|| ElectrumError::Malformed("cp proof without a branch".into()))?
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let x = b.as_str().ok_or_else(|| {
                    ElectrumError::Malformed(format!("cp branch entry {i} is not a string"))
                })?;
                Hash256::from_display_hex(x)
                    .map_err(|e| ElectrumError::Malformed(format!("cp branch entry {i}: {e}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        verify_checkpoint_header(&header.hash(), h, &branch, &reported, anchor)?;
    }
    // Decision 1: the tx branch folds to the (proven) header's merkle root.
    verify_tx_merkle(&txid, merkle.pos, &merkle.merkle, &header.merkle_root)?;
    // Decision 4: the raw tx re-hashes to the claimed txid.
    verify_raw_tx_id(&raw, &txid)?;

    // End to end through the verified path (a fresh fetch round trip):
    // the store starts at the newest checkpoint; below-base heights
    // return through the checkpoint anchor.
    let mut held = BTreeMap::new();
    held.insert(CP_HEIGHT, *cp_header);
    if !below {
        held.insert(h, header);
    }
    let store = ProbeStore {
        base: CP_HEIGHT,
        tip,
        held,
    };
    let entry = HistoryEntry {
        tx_hash: txid,
        height: h as i64,
    };
    let v = VerifiedEntry::prove(client, &store, anchor, &entry).await?;
    assert_eq!(v.txid, txid);
    assert_eq!(v.height, h);
    assert_eq!(v.block_hash, header.hash());
    assert_eq!(v.raw_tx, raw);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok(json!({
        "card": "P4-A1-2",
        "name": if below {
            "mainnet proof BELOW the header store base (checkpoint-root path, decision 2)"
        } else {
            "mainnet proof ABOVE the header store base (held-header path, decision 1)"
        },
        "note": "64-hex values are display order (as sent by server/RPC); the test folds \
                 them in internal order via Hash256::from_display_hex (AGENTS.md rule 7)",
        "height": h,
        "tx": {
            "txid": txid.to_display_hex(),
            "tx_index_in_block": idx,
            "block_tx_count": txids.len(),
            "raw": raw.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "merkle": {
                "pos": merkle.pos,
                "branch": merkle.merkle.iter().map(|m| m.to_display_hex()).collect::<Vec<_>>(),
            },
        },
        "block": {
            "hash": header.hash().to_display_hex(),
            "rpc_getblockhash": block_hash,
            "header": header_hex,
            "merkle_root": header.merkle_root.to_display_hex(),
        },
        "checkpoint": cp_proof.map(|p| {
            // The table row's values, re-expressed from what we verified
            // against: cp_header.hash() is pinned to the row's hash in
            // `record`, and anchor.root is the row's merkleRoot decoded
            // (display round-trips).
            json!({
                "height": CP_HEIGHT,
                "row": {
                    "hash": cp_header.hash().to_display_hex(),
                    "merkleRoot": anchor.root.to_display_hex(),
                },
                "source": "crates/rl-spv/checkpoints_mainnet.json (LOCK.sha256-pinned)",
                "proof": p,
            })
        }),
        "provenance": {
            "server": format!("{}:50001", client.server_info().host),
            "banner": client.server_info().version.clone(),
            "tip_at_recording": tip,
            "recorded_at": now,
            "recorded_by": "cargo run --example electrum_probe -- record (this card)",
            "held_header_source": if below {
                "block_header_proof (verified against the checkpoint table root)"
            } else {
                "RPC getblockheader, local mainnet node 127.0.0.1:18776 (read-only)"
            },
            "checkpoint_table": "crates/rl-spv/checkpoints_mainnet.json",
        },
    }))
}

/// The recorded txid of a vector document (for the progress print).
fn txid_of(doc: &Value) -> Result<&str, ElectrumError> {
    doc["tx"]["txid"]
        .as_str()
        .ok_or_else(|| ElectrumError::Malformed("vector without a tx txid".into()))
}

/// Record the two mainnet proof vectors (card P4-A1-2 decision 4).
async fn record(host: &str) -> Result<(), ElectrumError> {
    let (anchor, cp_hash, cp_root) = load_anchor().await?;
    let auth = read_cookie()?;
    let tip = rpc(&auth, "getblockcount", Vec::new())
        .await?
        .as_u64()
        .ok_or_else(|| ElectrumError::Malformed("getblockcount without a number".into()))?;
    if tip < H_ABOVE {
        return Err(ElectrumError::Malformed(format!(
            "node tip {tip} is below H_ABOVE {H_ABOVE} — the above-base height would not exist"
        )));
    }

    let mut client = ElectrumClient::connect(&Endpoint::tcp(host, 50001)).await?;
    let banner = client.server_version().await?;
    println!(
        "recording from {} — {banner} (node tip {tip})",
        client.server()
    );

    // Pin the RPC's checkpoint header against the embedded table row
    // before anything is recorded (independent sources must agree).
    let cp_block_hash = rpc(&auth, "getblockhash", vec![json!(CP_HEIGHT)])
        .await?
        .as_str()
        .ok_or_else(|| ElectrumError::Malformed("getblockhash without a string result".into()))?
        .to_string();
    if cp_block_hash != cp_hash {
        return Err(ElectrumError::Malformed(format!(
            "getblockhash({CP_HEIGHT}) = {cp_block_hash} != table row hash {cp_hash}"
        )));
    }
    let cp_header_hex = rpc(
        &auth,
        "getblockheader",
        vec![json!(&cp_block_hash), json!(false)],
    )
    .await?
    .as_str()
    .ok_or_else(|| ElectrumError::Malformed("getblockheader without a hex result".into()))?
    .to_string();
    let cp_header = header_from_hex(&cp_header_hex)?;
    assert_eq!(cp_header.hash().to_display_hex(), cp_hash);
    println!("  cp@{CP_HEIGHT}: header pinned to the table row (root {cp_root})");

    let above = record_tx(&auth, &mut client, &anchor, &cp_header, tip, H_ABOVE, false).await?;
    println!(
        "  H_ABOVE {H_ABOVE}: above_store_base proven (tx {})",
        txid_of(&above)?
    );
    let below = record_tx(&auth, &mut client, &anchor, &cp_header, tip, H_BELOW, true).await?;
    println!(
        "  H_BELOW {H_BELOW}: below_store_base proven (tx {})",
        txid_of(&below)?
    );

    let out_dir = repo_root()?.join("test-vectors/electrum");
    fs::create_dir_all(&out_dir).map_err(ElectrumError::Io)?;
    for (name, doc) in [
        ("above_store_base.json", &above),
        ("below_store_base.json", &below),
    ] {
        let path = out_dir.join(name);
        let text = serde_json::to_string_pretty(doc)
            .map_err(|e| ElectrumError::Malformed(format!("vector does not serialize: {e}")))?;
        fs::write(&path, text).map_err(ElectrumError::Io)?;
        println!("  wrote {}", path.display());
    }
    println!("run `cargo xtask vectors lock` to lock the new files");
    Ok(())
}
