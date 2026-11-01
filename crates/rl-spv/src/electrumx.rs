//! Minimal ElectrumX JSON-RPC client — the second, independent source for
//! P2-A5-2's `gen_checkpoints` run (PLAN §5.11).
//!
//! The full Electrum wallet accelerator (`rl-electrum`) is a Phase-4 crate
//! and stays untouched by this card; this module does only three things:
//!
//! * plain-TCP connect to an ElectrumX port (`x1/x2.raptoreum.com:50001` —
//!   allowed by the network rule; no TLS on those ports),
//! * `server.version` for provenance,
//! * batched `blockchain.block.header` (the raw 80-byte header at each
//!   height) with rate-limit backoff and an adaptive batch size.
//!
//! Framing (ElectrumX protocol): one JSON object per request + `\n`; a batch
//! is a JSON *array* + `\n`, answered by the server with one JSON array of
//! per-request objects (we match by `id`, so order never matters).
//!
//! Everything here is side-effect-free except [`ElectrumClient`]: the
//! request builders and decoders are pure functions, unit-tested without a
//! socket (`crates/rl-spv/tests/gen_checkpoints.rs`).

use std::collections::BTreeMap;
use std::io;
use std::time::Duration;

use rl_primitives::hash::Hash256;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// TCP connect timeout for a new ElectrumX connection (step-0 probe uses the
/// same bound).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Read timeout for one response line. A 500-header batch reply is ~80 KB —
/// generous headroom keeps a slow but live server from being killed.
pub const READ_TIMEOUT: Duration = Duration::from_secs(120);
/// Backoff schedule for retryable failures: `1 s, 2 s, 4 s, …` capped at
/// [`BACKOFF_CAP`].
const BACKOFF_CAP: Duration = Duration::from_secs(30);
/// Give up (and report which server stopped answering) after this many
/// consecutive failed batch attempts.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 20;

/// An ElectrumX client failure (the generator maps it onto its own error).
#[derive(Debug, Error)]
pub enum ElectrumError {
    /// TCP connect failed (timeout / refused / no route).
    #[error("tcp connect to {host}:{port} failed: {reason}")]
    Connect {
        /// Host name used.
        host: String,
        /// Port used.
        port: u16,
        /// OS-level reason.
        reason: String,
    },
    /// The server stopped replying within [`READ_TIMEOUT`] (or closed the
    /// connection mid-batch).
    #[error("electrumx read timeout while waiting for a reply")]
    Timeout,
    /// A reply that is not valid JSON-RPC for what we sent.
    #[error("malformed electrumx response: {0}")]
    Malformed(String),
    /// The server returned a JSON-RPC error object.
    #[error("electrumx rpc error (code {code}): {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// JSON-RPC error message.
        message: String,
    },
    /// A `blockchain.block.header` result was not a 160-char hex string.
    #[error("electrumx header at height {height}: {reason}")]
    BadHeader {
        /// The height requested.
        height: u64,
        /// Why the result was rejected.
        reason: String,
    },
    /// [`MAX_CONSECUTIVE_FAILURES`] straight failures on this server.
    #[error("gave up on {host}:{port} after {n} consecutive failures")]
    GaveUp {
        /// Host name used.
        host: String,
        /// Port used.
        port: u16,
        /// Consecutive failures before giving up.
        n: u32,
    },
    /// I/O error on the socket.
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

/// A decoded `blockchain.block.header(height, merkle_height)` result — the
/// checkpoint-root proof (PLAN's Electrum section).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderProof {
    /// Height of the header the server returned (the requested height when
    /// the server omits the field — see [`decode_header_proof`]).
    pub height: u64,
    /// The Merkle root over all headers `0..=merkle_height` that the server
    /// reports — kept exactly as sent (a 64-char hex string, display order),
    /// so the caller compares it byte-for-byte with the table's stored root.
    pub root: String,
    /// Branch digests connecting the header to the root (empty when
    /// `height == merkle_height`; optional in the wire format).
    pub branch: Vec<String>,
}

/// A newline-delimited JSON-RPC client for one ElectrumX server.
///
/// Construct with [`ElectrumClient::connect`]; then call
/// [`ElectrumClient::server_version`] once (provenance) and
/// [`ElectrumClient::fetch_headers`] for the range you need.
#[derive(Debug)]
pub struct ElectrumClient {
    host: String,
    port: u16,
    writer: tokio::net::tcp::OwnedWriteHalf,
    reader: tokio::io::BufReader<tokio::net::tcp::OwnedReadHalf>,
    next_id: u64,
}

impl ElectrumClient {
    /// Plain-TCP connect (no TLS) to `host:port` within [`CONNECT_TIMEOUT`].
    pub async fn connect(host: &str, port: u16) -> Result<Self, ElectrumError> {
        let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
            .await
            .map_err(|_| ElectrumError::Connect {
                host: host.to_string(),
                port,
                reason: "connect timeout".to_string(),
            })?
            .map_err(|e| ElectrumError::Connect {
                host: host.to_string(),
                port,
                reason: e.to_string(),
            })?;
        let (r, w) = stream.into_split();
        Ok(Self {
            host: host.to_string(),
            port,
            writer: w,
            reader: tokio::io::BufReader::new(r),
            next_id: 1,
        })
    }

    /// `host:port` as a display string (logs / provenance).
    pub fn server(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// `server.version` — returns the server's version banner (recorded in
    /// the table's provenance).
    pub async fn server_version(&mut self) -> Result<String, ElectrumError> {
        let id = self.next_id;
        self.next_id += 1;
        let req =
            json!({ "id": id, "method": "server.version", "params": ["RaptorLite/0.1", "1.4"] });
        self.write_line(&req).await?;
        let v = self.read_object(id).await?;
        let result = v
            .get("result")
            .ok_or_else(|| ElectrumError::Malformed("server.version: missing result".into()))?;
        parse_version_result(result).map_err(ElectrumError::Malformed)
    }

    /// Fetch the raw 80-byte headers for heights `[from, to)` in ascending
    /// order; each one is passed to `sink` as soon as it is decoded.
    ///
    /// Batches of up to `initial_batch` heights share one round-trip. A
    /// failing batch backs off exponentially, halves the batch size, and is
    /// retried; after [`MAX_CONSECUTIVE_FAILURES`] straight failures the call
    /// returns [`ElectrumError::GaveUp`] (the caller rotates to the next
    /// server).
    pub async fn fetch_headers(
        &mut self,
        from: u64,
        to: u64,
        initial_batch: usize,
        mut sink: impl FnMut(u64, &[u8; 80]) -> Result<(), ElectrumError>,
    ) -> Result<u64, ElectrumError> {
        let mut height = from;
        let mut batch = initial_batch;
        let mut failures = 0u32;
        while height < to {
            let count = (batch as u64).min(to - height) as usize;
            let heights: Vec<u64> = (height..height + count as u64).collect();
            match self.fetch_batch(&heights).await {
                Ok(headers) => {
                    if failures > 0 && batch < initial_batch && count >= 256 {
                        // Steady again: climb back toward the initial size.
                        batch = (batch * 2).min(initial_batch);
                    }
                    failures = 0;
                    for (h, hdr) in heights.iter().zip(headers.iter()) {
                        sink(*h, hdr)?;
                    }
                    height += count as u64;
                }
                Err(e) => {
                    failures += 1;
                    batch = (batch / 2).max(1);
                    if failures >= MAX_CONSECUTIVE_FAILURES {
                        return Err(ElectrumError::GaveUp {
                            host: self.host.clone(),
                            port: self.port,
                            n: failures,
                        });
                    }
                    let backoff = BACKOFF_CAP.min(Duration::from_secs(1 << failures.min(5)));
                    eprintln!(
                        "[electrumx] {server}: batch at height {height} failed ({e}); backing off {backoff:?} (batch now {batch})",
                        server = self.server()
                    );
                    tokio::time::sleep(backoff).await;
                }
            }
        }
        Ok(to)
    }

    /// One batch round-trip: request `heights`, collect every reply by id.
    async fn fetch_batch(&mut self, heights: &[u64]) -> Result<Vec<[u8; 80]>, ElectrumError> {
        let base = self.next_id;
        self.next_id += heights.len() as u64;
        let req = build_header_batch(heights, base);
        self.write_line(&req).await?;

        // id -> decode result; `id_to_height` for error messages.
        let mut pending: BTreeMap<u64, Result<[u8; 80], ElectrumError>> = BTreeMap::new();
        let mut id_to_height: BTreeMap<u64, u64> = BTreeMap::new();
        for (i, h) in heights.iter().enumerate() {
            id_to_height.insert(base + i as u64, *h);
        }
        // A well-behaved server answers a batch with one JSON array, but we
        // accept per-line objects too, and keep reading until every id
        // arrives (at most `heights.len()` lines).
        for _ in 0..heights.len() {
            let line = self.read_line().await.map_err(|_| ElectrumError::Timeout)?;
            let v: Value = serde_json::from_str(&line).map_err(|e| {
                ElectrumError::Malformed(format!("line `{}`: {e}", truncate(&line, 120)))
            })?;
            if let Some(els) = v.as_array() {
                for el in els {
                    self.note_reply(el, &id_to_height, &mut pending)?;
                }
            } else {
                self.note_reply(&v, &id_to_height, &mut pending)?;
            }
            if pending.len() == heights.len() {
                break;
            }
        }
        if pending.len() != heights.len() {
            return Err(ElectrumError::Malformed(format!(
                "batch of {}: got {} replies",
                heights.len(),
                pending.len()
            )));
        }
        let mut out = Vec::with_capacity(heights.len());
        for i in 0..heights.len() {
            match pending.remove(&(base + i as u64)) {
                Some(Ok(hdr)) => out.push(hdr),
                Some(Err(e)) => return Err(e),
                None => {
                    return Err(ElectrumError::Malformed(format!(
                        "internal: reply for id {} vanished",
                        base + i as u64
                    )));
                }
            }
        }
        Ok(out)
    }

    /// Fold one reply element into `pending`.
    fn note_reply(
        &self,
        el: &Value,
        id_to_height: &BTreeMap<u64, u64>,
        pending: &mut BTreeMap<u64, Result<[u8; 80], ElectrumError>>,
    ) -> Result<(), ElectrumError> {
        let id = el
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| ElectrumError::Malformed("reply without integer id".into()))?;
        if let Some(err) = el.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("<no message>")
                .to_string();
            pending.insert(id, Err(ElectrumError::Rpc { code, message }));
            return Ok(());
        }
        let result = el.get("result").ok_or_else(|| {
            ElectrumError::Malformed(format!("id {id}: neither result nor error"))
        })?;
        let height = id_to_height.get(&id).copied().unwrap_or(0);
        let decoded = match decode_header(result) {
            Ok(b) => Ok(b),
            Err(reason) => Err(ElectrumError::BadHeader { height, reason }),
        };
        pending.insert(id, decoded);
        Ok(())
    }

    /// Send one JSON line.
    async fn write_line(&mut self, v: &Value) -> Result<(), ElectrumError> {
        let mut line = v.to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }

    /// Read one non-empty line within [`READ_TIMEOUT`]; `Err(())` on timeout,
    /// EOF, or an I/O error.
    async fn read_line(&mut self) -> Result<String, ()> {
        loop {
            let mut line = String::new();
            let n = match timeout(READ_TIMEOUT, self.reader.read_line(&mut line)).await {
                Ok(Ok(n)) => n,
                Ok(Err(_)) | Err(_) => return Err(()),
            };
            if n == 0 {
                return Err(());
            }
            if !line.trim().is_empty() {
                return Ok(line);
            }
        }
    }

    /// Read a single-object reply (used by [`ElectrumClient::server_version`]).
    async fn read_object(&mut self, id: u64) -> Result<Value, ElectrumError> {
        let line = self.read_line().await.map_err(|_| ElectrumError::Timeout)?;
        let v: Value = serde_json::from_str(&line).map_err(|e| {
            ElectrumError::Malformed(format!("line `{}`: {e}", truncate(&line, 120)))
        })?;
        let got = v.get("id").and_then(Value::as_u64).unwrap_or(u64::MAX);
        if got != id {
            return Err(ElectrumError::Malformed(format!(
                "id mismatch: sent {id}, got {got}"
            )));
        }
        if let Some(err) = v.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("<no message>")
                .to_string();
            return Err(ElectrumError::Rpc { code, message });
        }
        Ok(v)
    }

    /// `blockchain.block.header(height, merkle_height)` — the checkpoint-root
    /// proof: the server reports the Merkle root over all headers
    /// `0..=merkle_height` (the `cp_height` convention, PLAN's Electrum
    /// section) plus the branch connecting the header to it.
    pub async fn block_header_proof(
        &mut self,
        height: u64,
        merkle_height: u64,
    ) -> Result<HeaderProof, ElectrumError> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_line(&build_header_proof_request(height, merkle_height, id))
            .await?;
        let v = self.read_object(id).await?;
        let result = v
            .get("result")
            .ok_or_else(|| ElectrumError::Malformed("header proof: missing result".into()))?;
        decode_header_proof(result, height).map_err(ElectrumError::Malformed)
    }

    /// `blockchain.scripthash.get_history(scripthash)` — the full
    /// transaction history of a scripthash (P3-A4-6: the independent
    /// oracle for `scan_probe`).
    ///
    /// `scripthash` is the 64-char display-order hex of
    /// [`scripthash_of_script`] — the (single) SHA256 of the script,
    /// reversed for display, exactly as the Electrum protocol defines it.
    /// Entries are returned in the server's order (chronological on a
    /// healthy server); `height == -1` marks a mempool entry.
    pub async fn scripthash_get_history(
        &mut self,
        scripthash: &str,
    ) -> Result<Vec<ScripthashHistoryEntry>, ElectrumError> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_line(&build_scripthash_history_request(scripthash, id))
            .await?;
        let v = self.read_object(id).await?;
        let result = v.get("result").ok_or_else(|| {
            ElectrumError::Malformed("scripthash.get_history: missing result".into())
        })?;
        decode_history_result(result).map_err(ElectrumError::Malformed)
    }

    /// `blockchain.scripthash.get_balance(scripthash)` — confirmed
    /// and unconfirmed balances in satoshis.
    pub async fn scripthash_get_balance(
        &mut self,
        scripthash: &str,
    ) -> Result<ScripthashBalance, ElectrumError> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_line(&build_scripthash_balance_request(scripthash, id))
            .await?;
        let v = self.read_object(id).await?;
        let result = v.get("result").ok_or_else(|| {
            ElectrumError::Malformed("scripthash.get_balance: missing result".into())
        })?;
        decode_balance_result(result).map_err(ElectrumError::Malformed)
    }

    /// `blockchain.transaction.get(txid)` — the raw transaction bytes.
    ///
    /// The server answers with a hex string (no wrapper object), so the
    /// decoded bytes are returned as-is for the caller to parse.
    pub async fn tx_get_raw(&mut self, txid: &Hash256) -> Result<Vec<u8>, ElectrumError> {
        let id = self.next_id;
        self.next_id += 1;
        let txid_hex = txid.to_display_hex();
        self.write_line(&build_tx_get_request(&txid_hex, id))
            .await?;
        let v = self.read_object(id).await?;
        let result = v
            .get("result")
            .ok_or_else(|| ElectrumError::Malformed("transaction.get: missing result".into()))?;
        decode_hex_string(result).map_err(ElectrumError::Malformed)
    }
}

/// One entry of a `blockchain.scripthash.get_history` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScripthashHistoryEntry {
    /// The transaction's txid (display order as sent; internal wire
    /// bytes once decoded).
    pub tx_hash: Hash256,
    /// Block height of the entry, or `-1` for a mempool entry.
    pub height: i64,
}

/// A `blockchain.scripthash.get_balance` result, in satoshis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScripthashBalance {
    /// Confirmed balance (the `confirmed` field).
    pub confirmed_sats: i64,
    /// Unconfirmed balance (the `unconfirmed` field).
    pub unconfirmed_sats: i64,
}

/// The ElectrumX scripthash parameter for one script: the single SHA256
/// digest of the script bytes, held in the usual internal (wire) order;
/// send it in display (reversed) hex via [`Hash256::to_display_hex`] /
/// its `Display` (AGENTS.md rule 7 — no other reversal site exists).
#[must_use]
pub fn scripthash_of_script(script: &[u8]) -> Hash256 {
    Hash256::from_stored(rl_primitives::hash::sha256(script))
}

/// Parse a `server.version` result value into the version banner.
///
/// Older ElectrumX returns a plain string (`"ElectrumX 1.16.0"`); current
/// ElectrumX (≥ 1.16) returns the two-element array
/// `["ElectrumX 1.16.0", "1.4"]` (version + protocol). Both are accepted;
/// anything else is rejected.
pub fn parse_version_result(v: &Value) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Array(els) => els
            .first()
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "version array without a leading string".to_string()),
        other => Err(format!("result is neither a string nor an array: {other}")),
    }
}

/// Build the JSON batch requesting the raw header at each `heights[i]`;
/// request ids are `id_base + i`.
pub fn build_header_batch(heights: &[u64], id_base: u64) -> Value {
    let els: Vec<Value> = heights
        .iter()
        .enumerate()
        .map(|(i, h)| {
            json!({ "id": id_base + i as u64, "method": "blockchain.block.header", "params": [*h] })
        })
        .collect();
    Value::Array(els)
}

/// Build a single `blockchain.block.header(height, merkle_height)` request —
/// the checkpoint-root proof (PLAN's Electrum section): the server replies
/// with the header, its branch, and the Merkle root over headers
/// `0..=merkle_height` (the `cp_height` convention).
#[must_use]
pub fn build_header_proof_request(height: u64, merkle_height: u64, id: u64) -> Value {
    json!({
        "id": id,
        "method": "blockchain.block.header",
        "params": [height, merkle_height],
    })
}

/// Decode a `blockchain.block.header` result value into the raw 80 header
/// bytes.
///
/// ElectrumX returns the header as a lowercase 160-char hex string; anything
/// else (null, wrong length, non-hex) is rejected.
pub fn decode_header(v: &Value) -> Result<[u8; 80], String> {
    let s = v
        .as_str()
        .ok_or_else(|| "result is not a hex string".to_string())?;
    if s.len() != 160 {
        return Err(format!("header hex is {} chars, expected 160", s.len()));
    }
    let mut out = [0u8; 80];
    for i in 0..80 {
        let byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)
            .map_err(|_| format!("non-hex bytes at position {}", 2 * i))?;
        out[i] = byte;
    }
    Ok(out)
}

/// Decode a `blockchain.block.header(height, merkle_height)` result value
/// into the reported Merkle root (and the branch proof, when present).
///
/// ElectrumX returns an object: `{"height": u64, "root": <hex>, "branch":
/// [hex...]}` — `branch` is absent when `height == merkle_height` (the header
/// IS the proof's leaf) and optional in the wire format. `height` is
/// optional on the wire too: live ElectrumX 1.16 omits it, so when it is
/// absent we fall back to `fallback_height` (the height the caller
/// requested). The reported root is kept exactly as the server sent it (a
/// 64-char hex string, display order), so the caller compares it
/// byte-for-byte with the table's stored root.
pub fn decode_header_proof(v: &Value, fallback_height: u64) -> Result<HeaderProof, String> {
    let height = v
        .get("height")
        .and_then(Value::as_u64)
        .unwrap_or(fallback_height);
    let root = v
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| "header proof without a string root".to_string())?;
    if root.len() != 64 || !root.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("header proof root is not 64 hex chars: {root}"));
    }
    let branch = match v.get("branch") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(xs)) => xs
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| "header proof branch entry is not a string".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err("header proof branch is not an array".to_string()),
    };
    Ok(HeaderProof {
        height,
        root: root.to_string(),
        branch,
    })
}

/// Build a `blockchain.scripthash.get_history` request line. `scripthash`
/// is the 64-char display-order hex of [`scripthash_of_script`].
#[must_use]
pub fn build_scripthash_history_request(scripthash: &str, id: u64) -> Value {
    json!({
        "id": id,
        "method": "blockchain.scripthash.get_history",
        "params": [scripthash],
    })
}

/// Build a `blockchain.scripthash.get_balance` request line.
#[must_use]
pub fn build_scripthash_balance_request(scripthash: &str, id: u64) -> Value {
    json!({
        "id": id,
        "method": "blockchain.scripthash.get_balance",
        "params": [scripthash],
    })
}

/// Build a `blockchain.transaction.get` request line. `txid` is a 64-char
/// display-order hex string (see [`Hash256::to_display_hex`]).
#[must_use]
pub fn build_tx_get_request(txid: &str, id: u64) -> Value {
    json!({
        "id": id,
        "method": "blockchain.transaction.get",
        "params": [txid],
    })
}

/// Decode a lowercase/uppercase hex string result value into bytes.
/// `null`, a non-string, an odd length, or any non-hex pair is rejected.
pub fn decode_hex_string(v: &Value) -> Result<Vec<u8>, String> {
    let s = v
        .as_str()
        .ok_or_else(|| "result is not a hex string".to_string())?;
    if s.len() % 2 != 0 {
        return Err(format!("hex string is {} chars (odd)", s.len()));
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let b = s.as_bytes();
    for i in (0..b.len()).step_by(2) {
        let hi = (b[i] as char)
            .to_digit(16)
            .ok_or_else(|| format!("non-hex at position {i}"))?;
        let lo = (b[i + 1] as char)
            .to_digit(16)
            .ok_or_else(|| format!("non-hex at position {}", i + 1))?;
        out.push((hi * 16 + lo) as u8);
    }
    Ok(out)
}

/// Decode a `blockchain.scripthash.get_history` result value: an array of
/// `{tx_hash: <64-hex display>, height: i64}` objects (`height == -1` for
/// mempool entries). The txid is decoded into its internal wire bytes via
/// [`Hash256::from_display_hex`] (the only sanctioned reversal site).
pub fn decode_history_result(v: &Value) -> Result<Vec<ScripthashHistoryEntry>, String> {
    let els = v
        .as_array()
        .ok_or_else(|| "scripthash.get_history result is not an array".to_string())?;
    let mut out = Vec::with_capacity(els.len());
    for el in els {
        let obj = el
            .as_object()
            .ok_or_else(|| "history entry is not an object".to_string())?;
        let txs = obj
            .get("tx_hash")
            .and_then(Value::as_str)
            .ok_or_else(|| "history entry without a tx_hash string".to_string())?;
        let tx_hash = Hash256::from_display_hex(txs)
            .map_err(|e| format!("history entry tx_hash {txs}: {e}"))?;
        let height = obj
            .get("height")
            .and_then(Value::as_i64)
            .ok_or_else(|| "history entry without an integer height".to_string())?;
        out.push(ScripthashHistoryEntry { tx_hash, height });
    }
    Ok(out)
}

/// Decode a `blockchain.scripthash.get_balance` result value:
/// `{tx: <confirmed sats>, change: <unconfirmed sats>}`.
pub fn decode_balance_result(v: &Value) -> Result<ScripthashBalance, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| "scripthash.get_balance result is not an object".to_string())?;
    let confirmed = obj
        .get("confirmed")
        .and_then(Value::as_i64)
        .ok_or_else(|| "balance result without an integer confirmed field".to_string())?;
    let unconfirmed = obj
        .get("unconfirmed")
        .and_then(Value::as_i64)
        .ok_or_else(|| "balance result without an integer unconfirmed field".to_string())?;
    Ok(ScripthashBalance {
        confirmed_sats: confirmed,
        unconfirmed_sats: unconfirmed,
    })
}

/// Trim a log fragment to `n` chars (response fragments only — never a
/// secret).
fn truncate(s: &str, n: usize) -> String {
    let t: String = s.chars().take(n).collect();
    if t.len() >= n && s.len() > n {
        format!("{t}…")
    } else {
        t
    }
}
