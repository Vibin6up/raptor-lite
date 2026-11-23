//! The newline-delimited JSON-RPC client for one ElectrumX server
//! (protocol 1.4).
//!
//! Framing (ElectrumX protocol): one JSON object per request line + `\n`;
//! a reply carries the same `id`. Single-request calls are strictly
//! sequential — one outstanding request at a time — so a reply line that
//! is not the one requested (wrong `id`, an unsolicited notification
//! while a request is pending) is a malformed response, never silently
//! consumed. Pipelined bursts ([`ElectrumClient::request_many`] and the
//! typed [`ElectrumClient::scripthash_get_histories`]) keep up to the
//! 32-reply window (`PIPELINE_WINDOW`) in flight on the same connection
//! and match each reply by its id, in any arrival order.
//!
//! Request builders and result decoders are pure functions (unit-tested
//! without a socket, like `rl-spv::electrumx`).

use std::fmt;
use std::time::{Duration, Instant};

use rl_primitives::block::BlockHeader;
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::time::timeout;

use crate::endpoint::{Endpoint, TransportKind};
use crate::error::ElectrumError;
use crate::transport::{ErasedStream, READ_TIMEOUT};

/// Client user agent for `server.version` (banner provenance).
pub const USER_AGENT: &str = "RaptorLite/0.1";
/// Protocol version advertised to `server.version`.
pub const PROTOCOL: &str = "1.4";

/// The pipelined burst's in-flight cap ([`ElectrumClient::request_many`]):
/// the client never sends a request while this many replies are still
/// uncollected. 32 keeps the pipe full over a transatlantic round trip
/// (~5–6 s of work in flight at ~180 ms RTT) without buffering an
/// unbounded burst of replies (P4-G-F11).
pub const PIPELINE_WINDOW: usize = 32;

/// The per-line reply size cap (P4F-6, finding 011): 8 MiB is generous —
/// a `get_history` of a very busy scripthash is ~100 B per entry, and the
/// largest raw-tx hex (a max-size transaction) is far under it. A line
/// that reaches the cap without a newline is refused as
/// [`ElectrumError::Malformed`] and the connection is dropped — a
/// malicious server (or a MITM, since TLS is unverified, finding 010)
/// must not be able to exhaust the wallet's memory with one endless line
/// (the old `read_line` grew a `String` unbounded until an OOM abort).
pub const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

/// The reply-line cap for one method (finding 041): most methods answer
/// in a few hundred bytes, so the blanket [`MAX_REPLY_BYTES`] (8 MiB) is
/// a generous worst case a malicious server (or a MITM, since TLS accepts
/// any certificate) can lean on per request. The two branch-bearing
/// methods are capped at 64 KiB — a 32-sibling `MAX_BRANCH_LEN` branch
/// is ~2 KiB of hex — and the raw-tx `get` at 512 KiB (a max-size
/// transaction is far smaller). Everything else keeps the blanket cap.
fn reply_cap(method: &str) -> usize {
    match method {
        "blockchain.transaction.get_merkle" | "blockchain.block.header" => 64 * 1024,
        "blockchain.transaction.get" => 512 * 1024,
        _ => MAX_REPLY_BYTES,
    }
}

/// Provenance of one connected ElectrumX server (PLAN §5.11: every fact
/// is proven — this records *who* the facts came from).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    /// Server host name as dialed.
    pub host: String,
    /// Server port as dialed.
    pub port: u16,
    /// How the socket was built.
    pub transport: TransportKind,
    /// The `server.version` banner (e.g. `"ElectrumX 1.16.0"`); `None`
    /// until [`ElectrumClient::server_version`] is called.
    pub version: Option<String>,
    /// SHA-256 fingerprint (lowercase 64-hex) of the TLS leaf certificate;
    /// `None` on plain-TCP endpoints. The certificate is accepted
    /// untrusted (every fact is proven — A1-2), so the fingerprint is
    /// provenance for a human / oracle mode, not a trust anchor.
    pub cert_fingerprint: Option<String>,
}

/// One entry of a `blockchain.scripthash.get_history` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// The transaction's txid (display hex from the server decoded into
    /// internal wire bytes — the sanctioned reversal site).
    pub tx_hash: Hash256,
    /// Block height of the entry, or `-1` for a mempool entry.
    pub height: i64,
}

/// One entry of a `blockchain.scripthash.listunspent` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Utxo {
    /// Block height, or `-1` for a mempool UTXO.
    pub height: i64,
    /// The UTXO's txid.
    pub tx_hash: Hash256,
    /// Position of the output in the transaction (mempool: `0`).
    pub tx_pos: u64,
    /// Output value in satoshis.
    pub value_sats: i64,
}

/// A decoded `blockchain.transaction.get_merkle` result: the branch
/// connecting the tx's txid to the block's merkle root (the tx counts
/// only after this verifies against a header we hold — A1-2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MerkleProof {
    /// The block the tx is included in.
    pub block_height: u64,
    /// The tx's position in the block (input to the branch computation).
    pub pos: u64,
    /// Branch digests (each a 32-byte hash in internal wire bytes).
    pub merkle: Vec<Hash256>,
}

/// A decoded `blockchain.block.header(height, merkle_height)` result —
/// the checkpoint-root proof (PLAN §5.11): the server reports the Merkle
/// root over all headers `0..=merkle_height` (the `cp_height` convention,
/// ERRATA 2026-10-30/P2-A5-2) plus the branch connecting the header at
/// `height` to it.
///
/// The live Raptoreum ElectrumX uses two wire forms:
///
/// * **Object** (`merkle_height > 0`): `{"header": <160-hex>, "branch":
///   [64-hex ...], "root": <64-hex display>}`.
/// * **Plain** (`merkle_height == 0`): just the 160-hex raw header — a
///   single-leaf Merkle tree has no root to report, so the caller
///   derives it as `sha256d(header)` itself.
///
/// Both always carry the raw header, kept here as `header_hex` (wire
/// byte order, exactly as sent) so the caller can cross-check it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderProof {
    /// The requested height — the live server never sends a height field,
    /// so this is the height the caller asked for (see
    /// [`decode_header_proof`]).
    pub height: u64,
    /// The raw 80-byte block header as 160-char hex, exactly as sent by
    /// the server (wire byte order).
    pub header_hex: Option<String>,
    /// The Merkle root over all headers `0..=merkle_height` that the
    /// server reports — kept exactly as sent (a 64-char hex string,
    /// display order), so the caller compares it byte-for-byte with the
    /// table's stored root. `None` in the plain form (`merkle_height ==
    /// 0`), where the server reports no root.
    pub root: Option<String>,
    /// Branch digests connecting the header to the root (empty in the
    /// plain form; optional in the wire format).
    pub branch: Vec<String>,
}

/// A newline-delimited JSON-RPC client for one ElectrumX server.
///
/// Construct with [`ElectrumClient::connect`]; then call
/// [`ElectrumClient::server_version`] once (provenance) and the typed
/// calls as needed. Single-request calls run one outstanding request at
/// a time; bursts of requests run pipelined ([`ElectrumClient::request_many`])
/// with up to the 32-reply window in flight.
pub struct ElectrumClient {
    info: ServerInfo,
    writer: WriteHalf<ErasedStream>,
    reader: BufReader<ReadHalf<ErasedStream>>,
    next_id: u64,
    read_timeout: Duration,
    /// Optional overall deadline for this connection's reads (P4F-6,
    /// finding 012): every reply read is additionally bounded by the time
    /// left until the instant, so a slow or trickling server cannot
    /// stretch an exchange past its budget.
    read_deadline: Option<Instant>,
}

impl fmt::Debug for ElectrumClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Only the connection facts — the streams carry no printable
        // state and no secrets.
        f.debug_struct("ElectrumClient")
            .field("info", &self.info)
            .field("next_id", &self.next_id)
            .field("read_timeout", &self.read_timeout)
            .field("read_deadline", &self.read_deadline)
            .finish()
    }
}

impl ElectrumClient {
    /// Connect to `endpoint` (TCP / TLS / SOCKS5, see [`Endpoint`]) within
    /// the transport's connect timeout. TLS connections accept any
    /// certificate untrusted and record its fingerprint in
    /// [`ServerInfo::cert_fingerprint`].
    pub async fn connect(endpoint: &Endpoint) -> Result<Self, ElectrumError> {
        let c = crate::transport::connect(endpoint).await?;
        Ok(Self {
            info: ServerInfo {
                host: endpoint.host().to_string(),
                port: endpoint.port(),
                transport: c.kind,
                version: None,
                cert_fingerprint: c.fingerprint,
            },
            writer: c.writer,
            reader: c.reader,
            next_id: 1,
            read_timeout: READ_TIMEOUT,
            read_deadline: None,
        })
    }

    /// Override the per-request read timeout (default [`READ_TIMEOUT`],
    /// the same bound the gen_checkpoints client uses). Tests drive it
    /// short; production keeps the default.
    #[must_use]
    pub fn with_read_timeout(mut self, d: Duration) -> Self {
        self.read_timeout = d;
        self
    }

    /// Bound every reply read by an overall deadline (P4F-6, finding
    /// 012): the per-request timeout still applies, but a read may not
    /// outlive `deadline` — the remaining time shortens it, and an
    /// expired deadline fails the read immediately as a timeout. The
    /// fast-restore exchange shares one deadline across the whole
    /// exchange, so a slow or trickling server hits it instead of
    /// holding the restore out the per-reply timeout per request.
    #[must_use]
    pub fn with_read_deadline(mut self, deadline: Instant) -> Self {
        self.read_deadline = Some(deadline);
        self
    }

    /// Provenance of this connection (version once fetched, fingerprint
    /// for TLS).
    #[must_use]
    pub fn server_info(&self) -> &ServerInfo {
        &self.info
    }

    /// `host:port` as a display string (logs / provenance).
    #[must_use]
    pub fn server(&self) -> String {
        format!("{}:{}", self.info.host, self.info.port)
    }

    /// `server.version` — the server's version banner, recorded in
    /// [`ServerInfo::version`]. Advertisements are
    /// [`USER_AGENT`] + [`PROTOCOL`].
    pub async fn server_version(&mut self) -> Result<String, ElectrumError> {
        let id = self.next_id();
        self.write_line(&json!({
            "id": id,
            "method": "server.version",
            "params": [USER_AGENT, PROTOCOL],
        }))
        .await?;
        let result = self.result(id, reply_cap("server.version")).await?;
        let banner = parse_version_result(&result).map_err(ElectrumError::Malformed)?;
        self.info.version = Some(banner.clone());
        Ok(banner)
    }

    /// `blockchain.scripthash.get_history(scripthash)` — the full
    /// transaction history of a scripthash. `scripthash` is the 64-char
    /// display-order hex of [`crate::scripthash_of_script`] — the single
    /// SHA256 of the script, reversed for display, exactly as the Electrum
    /// protocol defines it. Entries come back in the server's order
    /// (chronological on a healthy server); `height == -1` marks a mempool
    /// entry.
    pub async fn scripthash_get_history(
        &mut self,
        scripthash: &str,
    ) -> Result<Vec<HistoryEntry>, ElectrumError> {
        let id = self.next_id();
        self.write_line(&json!({
            "id": id,
            "method": "blockchain.scripthash.get_history",
            "params": [scripthash],
        }))
        .await?;
        let result = self
            .result(id, reply_cap("blockchain.scripthash.get_history"))
            .await?;
        decode_history_result(&result).map_err(ElectrumError::Malformed)
    }

    /// `blockchain.scripthash.listunspent(scripthash)` — the unspent
    /// outputs of a scripthash.
    pub async fn scripthash_list_unspent(
        &mut self,
        scripthash: &str,
    ) -> Result<Vec<Utxo>, ElectrumError> {
        let id = self.next_id();
        self.write_line(&json!({
            "id": id,
            "method": "blockchain.scripthash.listunspent",
            "params": [scripthash],
        }))
        .await?;
        let result = self
            .result(id, reply_cap("blockchain.scripthash.listunspent"))
            .await?;
        decode_listunspent(&result).map_err(ElectrumError::Malformed)
    }

    /// `blockchain.scripthash.subscribe(scripthash)` — the current status
    /// hash of the scripthash (a hash over its history; compare against
    /// the P2P scan in oracle mode). Follow-ups arrive as notifications —
    /// read them with [`ElectrumClient::scripthash_notification`].
    pub async fn scripthash_subscribe(
        &mut self,
        scripthash: &str,
    ) -> Result<String, ElectrumError> {
        let id = self.next_id();
        self.write_line(&json!({
            "id": id,
            "method": "blockchain.scripthash.subscribe",
            "params": [scripthash],
        }))
        .await?;
        let result = self
            .result(id, reply_cap("blockchain.scripthash.subscribe"))
            .await?;
        decode_status(&result).map_err(ElectrumError::Malformed)
    }

    /// Wait for the next `blockchain.scripthash.subscribe` notification
    /// for `scripthash` and return its new status hash.
    ///
    /// Notifications carry `"id": null` (no request behind them). This
    /// client is strictly one-request-at-a-time, so any other line — a
    /// numbered reply, another method, another scripthash — is a
    /// [`ElectrumError::Malformed`].
    pub async fn scripthash_notification(
        &mut self,
        scripthash: &str,
    ) -> Result<String, ElectrumError> {
        let line = self
            .read_line(reply_cap("blockchain.scripthash.subscribe"))
            .await
            .map_err(read_end_error)?;
        let v: Value = serde_json::from_str(&line).map_err(|e| {
            ElectrumError::Malformed(format!("line `{}`: {e}", truncate(&line, 120)))
        })?;
        if !v.get("id").is_some_and(Value::is_null) {
            return Err(ElectrumError::Malformed(
                "expected a null-id notification while waiting for a subscribe update".into(),
            ));
        }
        if v.get("method").and_then(Value::as_str) != Some("blockchain.scripthash.subscribe") {
            return Err(ElectrumError::Malformed(format!(
                "unexpected notification method in {line}"
            )));
        }
        let el = v
            .get("params")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .ok_or_else(|| {
                ElectrumError::Malformed("subscribe notification without a params entry".into())
            })?;
        let got_sh = el
            .get("scripthash")
            .and_then(Value::as_str)
            .ok_or_else(|| ElectrumError::Malformed("notification without a scripthash".into()))?;
        if got_sh != scripthash {
            return Err(ElectrumError::Malformed(format!(
                "notification for {got_sh}, not {scripthash}"
            )));
        }
        el.get("status")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| ElectrumError::Malformed("notification without a status".into()))
    }

    /// `blockchain.transaction.get(txid)` — the raw transaction bytes.
    ///
    /// The server answers with a hex string (no wrapper object); the
    /// decoded bytes are returned as-is for the caller to parse.
    pub async fn tx_get_raw(&mut self, txid: &Hash256) -> Result<Vec<u8>, ElectrumError> {
        let id = self.next_id();
        let txid_hex = txid.to_display_hex();
        self.write_line(&json!({
            "id": id,
            "method": "blockchain.transaction.get",
            "params": [txid_hex],
        }))
        .await?;
        let result = self
            .result(id, reply_cap("blockchain.transaction.get"))
            .await?;
        decode_hex_string(&result).map_err(ElectrumError::Malformed)
    }

    /// `blockchain.transaction.get_merkle(txid, block_height)` — the
    /// branch proving the tx is in the block's merkle tree
    /// ([`MerkleProof`]; verify against a header we hold — A1-2).
    pub async fn tx_get_merkle(
        &mut self,
        txid: &Hash256,
        block_height: u64,
    ) -> Result<MerkleProof, ElectrumError> {
        let id = self.next_id();
        let txid_hex = txid.to_display_hex();
        self.write_line(&json!({
            "id": id,
            "method": "blockchain.transaction.get_merkle",
            "params": [txid_hex, block_height],
        }))
        .await?;
        let result = self
            .result(id, reply_cap("blockchain.transaction.get_merkle"))
            .await?;
        decode_merkle_result(&result).map_err(ElectrumError::Malformed)
    }

    /// `blockchain.block.header(height, merkle_height)` — the
    /// checkpoint-root proof (PLAN §5.11, `cp_height` convention): the
    /// server reports the Merkle root over all headers
    /// `0..=merkle_height` plus the branch connecting the header at
    /// `height` to it. The caller holds the raw 80 header bytes and
    /// verifies the branch against them — and, for old heights it does
    /// not hold, against the header-merkle root embedded with each
    /// checkpoint.
    pub async fn block_header_proof(
        &mut self,
        height: u64,
        merkle_height: u64,
    ) -> Result<HeaderProof, ElectrumError> {
        let id = self.next_id();
        self.write_line(&json!({
            "id": id,
            "method": "blockchain.block.header",
            "params": [height, merkle_height],
        }))
        .await?;
        let result = self
            .result(id, reply_cap("blockchain.block.header"))
            .await?;
        decode_header_proof(&result, height).map_err(ElectrumError::Malformed)
    }

    /// `blockchain.headers.subscribe` — the server's current tip as the
    /// status object `{height, hash}` (`hash`: display-order hex of the
    /// tip header). After the initial reply the server pushes
    /// `{"id": null, "result": {"status": "new_block"}}` on every new
    /// block, so the caller ends the subscription with
    /// [`Self::headers_unsubscribe`] (P4F-6, finding 013: the fast
    /// restore reads the server's tip this way — a server that has not
    /// yet indexed our newest block answers `block.header(our tip)`
    /// with a JSON-RPC error, but always knows its own tip).
    pub async fn headers_subscribe(&mut self) -> Result<(u64, String), ElectrumError> {
        let id = self.next_id();
        self.write_line(&json!({
            "id": id,
            "method": "blockchain.headers.subscribe",
            "params": [],
        }))
        .await?;
        let result = self
            .result(id, reply_cap("blockchain.headers.subscribe"))
            .await?;
        decode_headers_status(&result).map_err(ElectrumError::Malformed)
    }

    /// `blockchain.headers.unsubscribe` — end the subscription started
    /// by [`Self::headers_subscribe`], so the `new_block` pushes cannot
    /// land between the replies of a later pipelined burst (where an
    /// unsolicited line would fail the burst as malformed).
    pub async fn headers_unsubscribe(&mut self) -> Result<bool, ElectrumError> {
        let id = self.next_id();
        self.write_line(&json!({
            "id": id,
            "method": "blockchain.headers.unsubscribe",
            "params": [],
        }))
        .await?;
        let result = self
            .result(id, reply_cap("blockchain.headers.unsubscribe"))
            .await?;
        result
            .as_bool()
            .ok_or_else(|| ElectrumError::Malformed("unsubscribe result is not a boolean".into()))
    }

    /// Fire a burst of requests on this one connection and collect their
    /// replies matched by JSON-RPC id (P4-G-F11: the fast-restore
    /// pipeline). Up to `PIPELINE_WINDOW` (32) replies are in flight at
    /// once
    /// — the client never sends a request while the window is full, so a
    /// burst of N requests costs `ceil(N / window)` round trips instead
    /// of N. Replies may arrive in any order; each is matched by its id.
    ///
    /// One JSON-RPC error object (any id), a malformed line, a reply for
    /// an id this burst did not assign (including a pushed
    /// notification), a timeout or an EOF fails the whole burst — nothing
    /// is returned partial. Returns one `result` value per request, in
    /// request order.
    pub async fn request_many(
        &mut self,
        reqs: &[(&str, Value)],
    ) -> Result<Vec<Value>, ElectrumError> {
        // Finding 041: when the caller has not set a read deadline, bound
        // the whole burst with one — a base of 120 s plus 2 s per request —
        // so a server that answers with blank lines (or stalls) cannot
        // hold the exchange open indefinitely. The prior deadline is
        // restored on every exit (the inner burst completes either way).
        let prev = self.read_deadline;
        if prev.is_none() {
            // 120 s base + 2 s per request, in one addition.
            self.read_deadline =
                Some(Instant::now() + Duration::from_secs(120 + 2 * reqs.len() as u64));
        }
        // The largest reply cap among the burst's methods: one in-flight
        // `get` (512 KiB) must not be throttled by a `get_merkle`'s
        // 64 KiB cap (finding 041).
        let cap = reqs
            .iter()
            .map(|(method, _)| reply_cap(method))
            .max()
            .unwrap_or(MAX_REPLY_BYTES);
        let result = self.burst(reqs, cap).await;
        self.read_deadline = prev;
        result
    }

    /// The pipelined burst itself (the [`Self::request_many`] body):
    /// fire the requests up to the window, collect each reply by id.
    /// `cap` is the largest reply cap among the burst's methods.
    async fn burst(
        &mut self,
        reqs: &[(&str, Value)],
        cap: usize,
    ) -> Result<Vec<Value>, ElectrumError> {
        // Every reply still awaited, as `(id, position in reqs)`.
        let mut pending: Vec<(u64, usize)> = Vec::new();
        let mut out: Vec<Value> = vec![Value::Null; reqs.len()];
        for (i, (method, params)) in reqs.iter().enumerate() {
            while pending.len() == PIPELINE_WINDOW {
                let (pos, result) = self.take_reply(&pending, cap).await?;
                out[pos] = result;
                pending.retain(|&p| p.1 != pos);
            }
            let id = self.next_id();
            self.write_line(&json!({
                "id": id,
                "method": method,
                "params": params,
            }))
            .await?;
            pending.push((id, i));
        }
        while !pending.is_empty() {
            let (pos, result) = self.take_reply(&pending, cap).await?;
            out[pos] = result;
            pending.retain(|&p| p.1 != pos);
        }
        Ok(out)
    }

    /// The typed history burst: every `scripthash`'s full history in one
    /// pipelined exchange (see [`Self::request_many`]). Position `i` of
    /// the result is `scripthashes[i]`'s history, decoded — a bad reply
    /// shape for one scripthash names it in the error and fails the
    /// whole burst.
    pub async fn scripthash_get_histories(
        &mut self,
        scripthashes: &[&str],
    ) -> Result<Vec<Vec<HistoryEntry>>, ElectrumError> {
        let reqs: Vec<(&str, Value)> = scripthashes
            .iter()
            .map(|sh| ("blockchain.scripthash.get_history", json!([sh])))
            .collect();
        let results = self.request_many(&reqs).await?;
        let mut histories = Vec::with_capacity(scripthashes.len());
        for (i, result) in results.into_iter().enumerate() {
            let history = decode_history_result(&result)
                .map_err(|m| ElectrumError::Malformed(format!("{}: {m}", scripthashes[i])))?;
            histories.push(history);
        }
        Ok(histories)
    }

    /// Read one line and match it against `pending` by JSON-RPC id (the
    /// replies of a pipelined burst may arrive in any order). A line
    /// whose id is not among the pending ids — including a pushed
    /// null-id notification — is [`ElectrumError::Malformed`]; a JSON-RPC
    /// error object is [`ElectrumError::Rpc`]; a missing `result` is
    /// [`ElectrumError::Malformed`]. Hands back the reply's position in
    /// the burst and its `result` value.
    async fn take_reply(
        &mut self,
        pending: &[(u64, usize)],
        cap: usize,
    ) -> Result<(usize, Value), ElectrumError> {
        let line = self.read_line(cap).await.map_err(read_end_error)?;
        let v: Value = serde_json::from_str(&line).map_err(|e| {
            ElectrumError::Malformed(format!("line `{}`: {e}", truncate(&line, 120)))
        })?;
        let id = v.get("id").and_then(Value::as_u64).ok_or_else(|| {
            ElectrumError::Malformed(format!(
                "reply without an unsigned-integer id in {}",
                truncate(&line, 120)
            ))
        })?;
        let pos = pending
            .iter()
            .find(|&&(pid, _)| pid == id)
            .map(|&(_, p)| p)
            .ok_or_else(|| {
                ElectrumError::Malformed(format!(
                    "reply for id {id} is not among the {} pending ids",
                    pending.len()
                ))
            })?;
        if let Some(err) = v.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("<no message>")
                .to_string();
            return Err(ElectrumError::Rpc { code, message });
        }
        let result = v.get("result").cloned().ok_or_else(|| {
            ElectrumError::Malformed(format!("id {id}: neither result nor error"))
        })?;
        Ok((pos, result))
    }

    /// The next request id (counting up from 1).
    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Send one JSON line.
    async fn write_line(&mut self, v: &Value) -> Result<(), ElectrumError> {
        let mut line = v.to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }

    /// Read one non-empty line within a single read bound (the
    /// per-request timeout, shortened by the read deadline's remaining
    /// time, [`Self::with_read_deadline`]). The end instant is computed
    /// once at entry; blank lines (a server — or a MITM on the path —
    /// keep-alive arriving every < the timeout) are consumed against that
    /// one budget and never restart it (finding 041). A line that reaches
    /// the method's cap without a newline is refused as
    /// [`ReadEnd::OverCap`]; [`ReadEnd::Timeout`] on timeout,
    /// [`ReadEnd::Eof`] on close.
    async fn read_line(&mut self, cap: usize) -> Result<String, ReadEnd> {
        // One end instant for the whole read: the per-request timeout,
        // shortened by the read deadline when one is set. A blank line
        // loops back against this same end, so a keep-alive every N
        // seconds cannot stretch the read past its budget (finding 041).
        let end = match self.read_deadline {
            Some(deadline) => (Instant::now() + self.read_timeout).min(deadline),
            None => Instant::now() + self.read_timeout,
        };
        loop {
            let bound = end.saturating_duration_since(Instant::now());
            if bound.is_zero() {
                return Err(ReadEnd::Timeout);
            }
            let line = match timeout(bound, self.read_capped_line(cap)).await {
                Ok(Ok(l)) => l,
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(ReadEnd::Timeout),
            };
            if line.iter().all(|b| b.is_ascii_whitespace()) {
                continue; // blank line
            }
            return Ok(String::from_utf8_lossy(&line).into_owned());
        }
    }

    /// Read one line (up to and including the newline) into a byte
    /// buffer bounded by the caller's `cap` (P4F-6, finding 011; the
    /// per-method cap from [`reply_cap`], finding 041): the old
    /// unbounded `read_line` let a server streaming bytes without a
    /// newline grow a `String` until the allocator failed — an abort,
    /// not a typed error. Here the buffer stops at the cap; the caller
    /// sees [`ReadEnd::OverCap`] and drops the connection.
    async fn read_capped_line(&mut self, cap: usize) -> Result<Vec<u8>, ReadEnd> {
        let mut line: Vec<u8> = Vec::with_capacity(4 * 1024);
        loop {
            let filled = self.reader.fill_buf().await.map_err(ReadEnd::Io)?;
            if filled.is_empty() {
                if line.is_empty() {
                    return Err(ReadEnd::Eof);
                }
                // EOF before the newline: hand back what we have (a
                // partial line fails the JSON parse, as before).
                return Ok(line);
            }
            match filled.iter().position(|&b| b == b'\n') {
                Some(pos) => {
                    let n = pos + 1;
                    // The cap is on the reply line regardless of how the
                    // bytes arrive: a line whose first (only) read already
                    // carries the newline must still be checked, or a
                    // single-segment over-cap reply slips through.
                    if line.len() + n > cap {
                        return Err(ReadEnd::OverCap(cap));
                    }
                    line.extend_from_slice(&filled[..n]);
                    self.reader.consume(n);
                    return Ok(line);
                }
                None => {
                    let n = filled.len();
                    if line.len() + n > cap {
                        return Err(ReadEnd::OverCap(cap));
                    }
                    line.extend_from_slice(&filled[..n]);
                    self.reader.consume(n);
                }
            }
        }
    }

    /// Read the single-object reply for `id` and hand back its `result`
    /// value; a JSON-RPC error object becomes [`ElectrumError::Rpc`].
    /// The reply line is bounded by the method's cap (`cap`).
    async fn result(&mut self, id: u64, cap: usize) -> Result<Value, ElectrumError> {
        let line = self.read_line(cap).await.map_err(read_end_error)?;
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
        v.get("result")
            .cloned()
            .ok_or_else(|| ElectrumError::Malformed(format!("id {id}: neither result nor error")))
    }
}

/// Why [`ElectrumClient::read_line`] ended without a line.
#[derive(Debug)]
enum ReadEnd {
    /// The per-request timeout (or the read deadline) expired.
    Timeout,
    /// The server closed the connection (clean EOF).
    Eof,
    /// An I/O error on the socket.
    Io(std::io::Error),
    /// The line reached the caller's reply cap without a newline
    /// (P4F-6, finding 011; the per-method cap, finding 041) — the reply
    /// is too large to serve; the caller drops the connection. Carries
    /// the cap that was hit, so the error names the right number.
    OverCap(usize),
}

fn read_end_error(e: ReadEnd) -> ElectrumError {
    match e {
        ReadEnd::Timeout => ElectrumError::Timeout,
        ReadEnd::Eof => ElectrumError::Disconnected,
        ReadEnd::Io(e) => ElectrumError::Io(e),
        ReadEnd::OverCap(cap) => ElectrumError::Malformed(format!(
            "reply line exceeds the {cap}-byte cap — disconnecting"
        )),
    }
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

/// Decode a `blockchain.scripthash.get_history` result value: an array of
/// `{tx_hash: <64-hex display>, height: i64}` objects (`height == -1` for
/// mempool entries). The txid is decoded into its internal wire bytes via
/// [`Hash256::from_display_hex`] (the only sanctioned reversal site).
pub fn decode_history_result(v: &Value) -> Result<Vec<HistoryEntry>, String> {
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
        out.push(HistoryEntry { tx_hash, height });
    }
    Ok(out)
}

/// Decode a `blockchain.scripthash.listunspent` result value: an array of
/// `{height: i64, tx_hash: <64-hex display>, tx_pos: u64, value: i64}`
/// objects.
pub fn decode_listunspent(v: &Value) -> Result<Vec<Utxo>, String> {
    let els = v
        .as_array()
        .ok_or_else(|| "scripthash.listunspent result is not an array".to_string())?;
    let mut out = Vec::with_capacity(els.len());
    for el in els {
        let obj = el
            .as_object()
            .ok_or_else(|| "listunspent entry is not an object".to_string())?;
        let height = obj
            .get("height")
            .and_then(Value::as_i64)
            .ok_or_else(|| "listunspent entry without an integer height".to_string())?;
        let txs = obj
            .get("tx_hash")
            .and_then(Value::as_str)
            .ok_or_else(|| "listunspent entry without a tx_hash string".to_string())?;
        let tx_hash = Hash256::from_display_hex(txs)
            .map_err(|e| format!("listunspent entry tx_hash {txs}: {e}"))?;
        let tx_pos = obj
            .get("tx_pos")
            .and_then(Value::as_u64)
            .ok_or_else(|| "listunspent entry without an integer tx_pos".to_string())?;
        let value = obj
            .get("value")
            .and_then(Value::as_i64)
            .ok_or_else(|| "listunspent entry without an integer value".to_string())?;
        out.push(Utxo {
            height,
            tx_hash,
            tx_pos,
            value_sats: value,
        });
    }
    Ok(out)
}

/// Decode a `blockchain.scripthash.subscribe` result value — the current
/// status hash, a plain string.
pub fn decode_status(v: &Value) -> Result<String, String> {
    v.as_str()
        .map(str::to_string)
        .ok_or_else(|| "subscribe result is not a status string".to_string())
}

/// Decode a `blockchain.transaction.get` result value — a hex string of
/// the raw transaction bytes. `null`, a non-string, an odd length, or any
/// non-hex pair is rejected.
pub fn decode_hex_string(v: &Value) -> Result<Vec<u8>, String> {
    let s = v
        .as_str()
        .ok_or_else(|| "result is not a hex string".to_string())?;
    // Cap before allocating (P4F-6, finding 011): the raw-tx hex rides
    // on a reply line already bounded by MAX_REPLY_BYTES; a string over
    // the cap is a lie and is refused before the `s.len()/2` allocation.
    if s.len() > MAX_REPLY_BYTES {
        return Err(format!(
            "hex string is {} chars, over the {MAX_REPLY_BYTES}-byte reply cap",
            s.len()
        ));
    }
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

/// Decode a `blockchain.transaction.get_merkle` result value:
/// `{block_height: u64, pos: u64, merkle: [<64-hex display>]}`. Each
/// branch digest is decoded into internal wire bytes via
/// [`Hash256::from_display_hex`].
pub fn decode_merkle_result(v: &Value) -> Result<MerkleProof, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| "get_merkle result is not an object".to_string())?;
    let block_height = obj
        .get("block_height")
        .and_then(Value::as_u64)
        .ok_or_else(|| "merkle result without an integer block_height".to_string())?;
    let pos = obj
        .get("pos")
        .and_then(Value::as_u64)
        .ok_or_else(|| "merkle result without an integer pos".to_string())?;
    let els = obj
        .get("merkle")
        .and_then(Value::as_array)
        .ok_or_else(|| "merkle result without a merkle array".to_string())?;
    let mut merkle = Vec::with_capacity(els.len());
    for el in els {
        let s = el
            .as_str()
            .ok_or_else(|| "merkle branch entry is not a string".to_string())?;
        merkle.push(
            Hash256::from_display_hex(s).map_err(|e| format!("merkle branch entry {s}: {e}"))?,
        );
    }
    Ok(MerkleProof {
        block_height,
        pos,
        merkle,
    })
}

/// Decode a `blockchain.block.header(height, merkle_height)` result value
/// into the reported Merkle root (and the branch proof, when present).
///
/// Two wire forms (live Raptoreum ElectrumX, verified on
/// x1.raptoreum.com:50001, card P4-A1-1):
///
/// * **Object** (`merkle_height > 0`): `{"header": <160-hex>, "branch":
///   [hex ...], "root": <64-hex display>}`. The server sends no `height`
///   field, so the decoded height falls back to `fallback_height` (the
///   height the caller requested).
/// * **Plain** (`merkle_height == 0`): the result is just the 160-hex raw
///   header. A single-leaf tree has no root, so `root` is `None` and the
///   caller derives `sha256d(header)` itself.
///
/// The reported `header`/`root` are kept exactly as the server sent them
/// (hex strings; the root in display order), so the caller compares them
/// byte-for-byte with stored values.
pub fn decode_header_proof(v: &Value, fallback_height: u64) -> Result<HeaderProof, String> {
    if let Some(s) = v.as_str() {
        // Plain form: cp_height == 0 — the raw header, no Merkle proof.
        let header = hex160(s, "header proof plain form")?;
        return Ok(HeaderProof {
            height: fallback_height,
            header_hex: Some(header),
            root: None,
            branch: Vec::new(),
        });
    }
    let header = match v.get("header").and_then(Value::as_str) {
        Some(h) => Some(hex160(h, "header proof header")?),
        None => None,
    };
    let root = match v.get("root").and_then(Value::as_str) {
        Some(r) => Some(hex64(r, "header proof root")?),
        None => None,
    };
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
        height: fallback_height,
        header_hex: header,
        root,
        branch,
    })
}

/// Decode a `blockchain.headers.subscribe` status into `(height, the
/// display-order hex hash of the server's tip header)`. Wire forms
/// (P4F-6, finding 013 — verified against the live ElectrumX 1.16.0 at
/// x1.raptoreum.com:50001): Raptoreum's server returns an object
/// `{height, hex}` carrying the full tip header itself — no hash field,
/// so the client hashes the header; the plain ElectrumX string
/// `"height/hash"` and the `{height, hash}` object are also accepted.
pub fn decode_headers_status(v: &Value) -> Result<(u64, String), String> {
    // Plain ElectrumX form: a status STRING "height/hash" (hash =
    // display hex, per the protocol).
    if let Some(s) = v.as_str() {
        let (h, x) = s
            .rsplit_once('/')
            .ok_or_else(|| format!("status string {s:?} is not \"height/hash\""))?;
        let height = h
            .parse::<u64>()
            .map_err(|e| format!("status height {h:?}: {e}"))?;
        return Ok((height, x.to_string()));
    }
    let height = v
        .get("height")
        .and_then(Value::as_u64)
        .ok_or_else(|| "status object has no integer height".to_string())?;
    if let Some(h) = v.get("hash").and_then(Value::as_str) {
        return Ok((height, h.to_string()));
    }
    // The real Raptoreum ElectrumX form: the tip header itself
    // (`{height, hex}`) — decode it and take its own hash (sha256d of
    // the 80 encoded bytes).
    let hex = v
        .get("hex")
        .and_then(Value::as_str)
        .ok_or_else(|| "status object has neither a hash string nor a header hex".to_string())?;
    let hex = hex160(hex, "status header hex")?;
    let mut bytes = [0u8; 80];
    for i in 0..80 {
        bytes[i] = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
            .map_err(|e| format!("status header hex at byte {i}: {e}"))?;
    }
    let header = BlockHeader::decode(&mut Decoder::new(&bytes))
        .map_err(|e| format!("status header hex does not decode: {e}"))?;
    Ok((height, header.hash().to_display_hex()))
}

/// Validate a 160-char (80-byte header) hex string; returned unchanged.
fn hex160(s: &str, what: &str) -> Result<String, String> {
    if s.len() != 160 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{what} is not 160 hex chars: {s}"));
    }
    Ok(s.to_string())
}

/// Validate a 64-char (32-byte hash) hex string; returned unchanged.
fn hex64(s: &str, what: &str) -> Result<String, String> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{what} is not 64 hex chars: {s}"));
    }
    Ok(s.to_string())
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// All three `blockchain.headers.subscribe` wire forms decode
    /// (P4F-6, finding 013); malformed shapes are errors, never panics.
    #[test]
    fn decode_headers_status_wire_forms() {
        // Plain ElectrumX string "height/hash".
        let (h, x) = decode_headers_status(&json!("123456/abcd")).expect("string form");
        assert_eq!((h, x), (123456, "abcd".to_string()));
        // Object with an explicit hash.
        let (h, x) =
            decode_headers_status(&json!({"height": 5, "hash": "beef"})).expect("hash object");
        assert_eq!((h, x), (5, "beef".to_string()));
        // The live Raptoreum ElectrumX form: the header itself — the
        // hash is the header's own sha256d.
        let (h, x) = decode_headers_status(&json!({"height": 7, "hex": "00".repeat(80)}))
            .expect("hex object");
        assert_eq!(h, 7);
        assert_eq!(x, Hash256::of(&[0u8; 80]).to_display_hex());
        // Malformed shapes.
        assert!(
            decode_headers_status(&json!("no-slash")).is_err(),
            "string without /"
        );
        assert!(
            decode_headers_status(&json!("x/abcd")).is_err(),
            "non-numeric height"
        );
        assert!(decode_headers_status(&json!({})).is_err(), "no height");
        assert!(
            decode_headers_status(&json!({"height": 9})).is_err(),
            "neither hash nor hex"
        );
        assert!(
            decode_headers_status(&json!({"height": 9, "hex": "00".repeat(79)})).is_err(),
            "short hex"
        );
        assert!(
            decode_headers_status(&json!({"height": 9, "hex": "zz".repeat(80)})).is_err(),
            "non-hex hex"
        );
    }
}
