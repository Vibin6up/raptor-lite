//! Asset metadata resolver (spec 06, PLAN §6.8; card P4-A3).
//!
//! A wallet holds asset coins whose `asset_id` is the txid of a creating
//! NewAsset tx it never saw (spec 06: the foreign creating tx is not
//! found by the BIP37 filter). Sending such an asset needs its decimals
//! (`nAmount % 10^(8-decimalPoint) == 0`, Core `validateAmount`), and
//! sending is **disabled until the decimals come from a verified
//! source** (PLAN §6.8). This module resolves one asset id through the
//! ladder and caches the result with its source:
//!
//! 1. the local `asset_meta` cache (ladder step 1 — the row stores the
//!    source with it, so readers always know which rung produced the
//!    value);
//! 2. Electrum `blockchain.transaction.get(asset_id)` plus a proof
//!    against our headers via A1-2's verifier (`VerifiedEntry::prove`),
//!    decoded as a NewAsset (type 8) → `verified`;
//! 3. an explorer API (only when a base URL is configured — none is by
//!    default; the documented Raptoreum explorer endpoint is
//!    `GET {base}/api/asset?id=<id>`, e.g.
//!    `https://explorer.raptoreum.com`) → `unverified`;
//! 4. the raw id only (`raw`: no metadata fields at all).
//!
//! The verified step needs the block height the NewAsset tx was mined
//! in. A caller may supply it (`height`); without one, rung 2 derives
//! it from the fetched tx itself — `blockchain.scripthash.get_history`
//! on the scripthash of the tx's first output carries `(tx_hash,
//! height)` (finding 004 step 2). When that history is refused — the
//! creating address lists more than the client's history cap (P6-V40a),
//! or the server refuses it — the height comes from the verbose
//! `blockchain.transaction.get(asset_id, true)` reply instead (P6-X41).
//! Either value is untrusted input: the merkle proof binds it to a held
//! header. A tx with no outputs has no height to derive, and rung 2 is
//! skipped for it. Any rung that fails
//! or yields nothing falls through to the next; only a bad asset id or
//! a cache failure is an error.
//!
//! A sub-asset's name is stored the way Core shows it (`ROOT|sub`,
//! finding 008): when the payload's `isRoot` is false, the `rootId` is
//! resolved through this same ladder and the root's name is prefixed.

use std::str::FromStr;

use rl_electrum::{
    CheckpointAnchor, ElectrumClient, ElectrumError, HeldHeaders, HistoryEntry, VerifiedEntry,
};
use rl_primitives::encoding::{Decodable, Decoder};
use rl_primitives::hash::Hash256;
use rl_primitives::tx::{AssetMeta, RawTx};
use rl_services::ServiceClient;
use thiserror::Error;

/// The transaction type of an asset-creating tx (Core `CNewAssetTx`,
/// spec 06).
pub const TX_TYPE_NEW_ASSET: u16 = 8;

// ---------------------------------------------------------------------------
// values
// ---------------------------------------------------------------------------

/// Which rung of the ladder produced a cached row (decision 1: the cache
/// stores the source with the row).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaSource {
    /// The proven NewAsset payload (rung 2): usable for sending.
    Verified,
    /// An explorer reply (rung 3): shown, but sends stay disabled.
    Unverified,
    /// Nothing resolved (rung 4): only the id is known.
    Raw,
}

impl MetaSource {
    /// Rank for the monotone-upsert rule (a re-run never downgrades a
    /// row a stronger source already filled).
    pub const fn rank(self) -> u8 {
        match self {
            MetaSource::Verified => 2,
            MetaSource::Unverified => 1,
            MetaSource::Raw => 0,
        }
    }

    /// The form stored in the cache table.
    pub const fn as_str(self) -> &'static str {
        match self {
            MetaSource::Verified => "verified",
            MetaSource::Unverified => "unverified",
            MetaSource::Raw => "raw",
        }
    }
}

impl FromStr for MetaSource {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "verified" => Ok(MetaSource::Verified),
            "unverified" => Ok(MetaSource::Unverified),
            "raw" => Ok(MetaSource::Raw),
            other => Err(format!("unknown asset metadata source {other:?}")),
        }
    }
}

impl std::fmt::Display for MetaSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One cached resolution: what the best reached source knows about the
/// asset, and which source said so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedMeta {
    /// The asset id (display hex of the creating NewAsset tx's txid) —
    /// the cache key, kept on the value for callers.
    pub asset_id: String,
    /// The asset name; `""` when the source carried none (a `raw` row).
    pub name: String,
    /// Decimal places (0–8, Core `validateAmount`); `None` when the
    /// source carried none — sending stays disabled for such assets.
    pub decimals: Option<u8>,
    /// Whether the asset is unique (NFT-like).
    pub unique: bool,
    /// The NewAsset `referenceHash` (e.g. an IPFS CID) when the source
    /// carried one.
    pub reference_hash: Option<String>,
    /// Which rung produced the row.
    pub source: MetaSource,
}

impl CachedMeta {
    /// The frozen [`AssetMeta`] shape when the row carries decimals;
    /// `None` otherwise (a `raw` row, or an explorer reply without a
    /// `Decimalpoint` field).
    #[must_use]
    pub fn meta(&self) -> Option<AssetMeta> {
        let decimals = self.decimals?;
        Some(AssetMeta {
            name: self.name.clone(),
            decimals,
            unique: self.unique,
        })
    }

    /// A `raw` row: only the id is known, no metadata fields.
    pub fn raw(asset_id: impl Into<String>) -> Self {
        Self {
            asset_id: asset_id.into(),
            name: String::new(),
            decimals: None,
            unique: false,
            reference_hash: None,
            source: MetaSource::Raw,
        }
    }
}

/// The outcome of one [`resolve`] call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolution {
    /// The resolved (or previously cached) row.
    pub meta: CachedMeta,
    /// `true` when rung 1 (the cache) answered; `false` when a later
    /// rung produced the row.
    pub from_cache: bool,
}

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

/// Resolver failures. Ladder rungs failing or finding nothing are NOT
/// errors — they fall through; only these stop a call.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum AssetMetaError {
    /// The id is not a 64-hex txid.
    #[error("asset id is not a 64-hex txid")]
    InvalidAssetId,
    /// The `asset_meta` cache could not be read or written.
    #[error("metadata cache: {0}")]
    Cache(String),
}

// ---------------------------------------------------------------------------
// explorer (rung 3)
// ---------------------------------------------------------------------------

/// The explorer step: an HTTP base URL behind which the
/// `GET {base}/api/asset?id=<id>` query sits (decision 2 — runs only
/// when a URL is configured; none is configured by default).
///
/// The documented Raptoreum explorer API lives at
/// `https://explorer.raptoreum.com` (`/api/metadata` lists its routes):
/// `Explorer::new("https://explorer.raptoreum.com", &service)` would
/// enable the step. Its `/api/asset` reply shape:
/// `{"success":"true","asset":{"Asset_name":…,"Decimalpoint":…,"Isunique":…,
/// "ReferenceHash":…}}`.
///
/// The GET goes over the wallet's one outbound client ([`ServiceClient`],
/// built from `CoreConfig`) — not a second client in this crate. That client
/// already honours `CoreConfig.socks5`, the 10 s timeout and the one retry
/// (decision 1, 11-02), so `Explorer` carries only the URL.
#[derive(Clone)]
pub struct Explorer {
    base_url: String,
    service: ServiceClient,
}

impl Explorer {
    /// An explorer behind `base_url`, fetched over `service` (the wallet's
    /// shared client, built from `CoreConfig` — it already honours
    /// `CoreConfig.socks5`, the 10 s timeout and the retry). Rung 3 stays
    /// off unless the caller configures a URL: the `None` passed to
    /// [`resolve`] keeps it off.
    pub fn new(base_url: impl Into<String>, service: &ServiceClient) -> Self {
        Self {
            base_url: base_url.into(),
            service: service.clone(),
        }
    }

    /// Query the explorer for one asset. `Ok(None)`: the server
    /// reached but has no such asset (fall through to `raw`).
    pub async fn fetch(&self, asset_id: &str) -> Result<Option<CachedMeta>, AssetMetaError> {
        let url = format!(
            "{}/api/asset?id={}",
            self.base_url.trim_end_matches('/'),
            asset_id
        );
        let body = self
            .service
            .fetch_text(&url)
            .await
            .map_err(|e| AssetMetaError::Cache(format!("explorer unreachable: {e}")))?;
        Ok(parse_explorer_reply(&body, asset_id))
    }
}

/// Decode one explorer reply (pure; the test drives it without a server).
fn parse_explorer_reply(body: &str, asset_id: &str) -> Option<CachedMeta> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let success = match v.get("success") {
        Some(serde_json::Value::String(s)) => s.eq_ignore_ascii_case("true"),
        Some(serde_json::Value::Bool(b)) => *b,
        _ => false,
    };
    if !success {
        return None;
    }
    let asset = v.get("asset")?.as_object()?;
    let name = asset
        .get("Asset_name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    // Core `validateAmount` rejects decimalPoint > 8 — a reply claiming
    // more carries no usable decimals.
    let decimals = asset
        .get("Decimalpoint")
        .and_then(serde_json::Value::as_u64)
        .filter(|&d| d <= 8)
        .map(|d| d as u8);
    let unique = asset
        .get("Isunique")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let reference_hash = asset
        .get("ReferenceHash")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(CachedMeta {
        asset_id: asset_id.to_string(),
        name,
        decimals,
        unique,
        reference_hash,
        source: MetaSource::Unverified,
    })
}

// ---------------------------------------------------------------------------
// cache (rung 1)
// ---------------------------------------------------------------------------

/// Read one cached row (rung 1).
pub fn cache_get(
    cache: &rusqlite::Connection,
    asset_id: &str,
) -> Result<Option<CachedMeta>, AssetMetaError> {
    use rusqlite::OptionalExtension;
    let row: Option<(String, Option<i64>, i64, String, String)> = cache
        .query_row(
            "SELECT name, decimals, is_unique, reference_hash, source
             FROM asset_meta WHERE asset_id = ?1",
            [asset_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(|e| AssetMetaError::Cache(e.to_string()))?;
    let Some((name, decimals, is_unique, reference_hash, source)) = row else {
        return Ok(None);
    };
    let source = MetaSource::from_str(&source).map_err(AssetMetaError::Cache)?;
    Ok(Some(CachedMeta {
        asset_id: asset_id.to_string(),
        name,
        decimals: decimals.map(|d| d as u8),
        unique: is_unique != 0,
        reference_hash: (!reference_hash.is_empty()).then_some(reference_hash),
        source,
    }))
}

/// Write a resolved row. Rank-monotone: an existing row is replaced
/// only when the new source is at least as strong (a `raw` resolution
/// never clobbers an `unverified` or `verified` row).
pub fn cache_upsert(cache: &rusqlite::Connection, row: &CachedMeta) -> Result<(), AssetMetaError> {
    cache
        .execute(
            "INSERT INTO asset_meta (asset_id, name, decimals, is_unique, reference_hash, source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (asset_id) DO UPDATE SET
                 name = excluded.name,
                 decimals = excluded.decimals,
                 is_unique = excluded.is_unique,
                 reference_hash = excluded.reference_hash,
                 source = excluded.source,
                 fetched_at = strftime('%Y-%m-%dT%H:%M:%SZ','now')
             WHERE (CASE excluded.source WHEN 'verified' THEN 2 WHEN 'unverified' THEN 1 ELSE 0 END)
                   >= (CASE asset_meta.source WHEN 'verified' THEN 2 WHEN 'unverified' THEN 1 ELSE 0 END)",
            rusqlite::params![
                row.asset_id,
                row.name,
                row.decimals.map(i64::from),
                i64::from(row.unique),
                row.reference_hash.clone().unwrap_or_default(),
                row.source.as_str()
            ],
        )
        .map_err(|e| AssetMetaError::Cache(e.to_string()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// the ladder
// ---------------------------------------------------------------------------

/// Resolve one asset id through the §6.8 ladder and cache the result.
///
/// * `cache` — the wallet database connection (the `asset_meta` table,
///   migration 4).
/// * `electrum` — a connected client for rung 2; `None` skips the rung.
/// * `headers` — the headers we hold (A1-2's [`HeldHeaders`]) the merkle
///   proof folds against; `None` skips rung 2.
/// * `anchor` — the checkpoint anchor for heights below the store's
///   base (A1-2 decision 2); used only when `headers` is `Some`.
/// * `explorer` — rung 3; `None` (the default: no URL configured) skips
///   it.
/// * `height` — the block height the creating NewAsset tx was mined in,
///   when known. `None` derives it from the fetched tx (rung 2's
///   `get_history` of the first output's scripthash, finding 004 step
///   2); a tx with no outputs has no height, so rung 2 is skipped for
///   it.
/// * `asset_id` — the asset id (display hex of the NewAsset txid).
pub async fn resolve(
    cache: &rusqlite::Connection,
    electrum: Option<&mut ElectrumClient>,
    headers: Option<&dyn HeldHeaders>,
    anchor: &CheckpointAnchor,
    explorer: Option<&Explorer>,
    height: Option<u64>,
    asset_id: &str,
) -> Result<Resolution, AssetMetaError> {
    resolve_depth(
        cache, electrum, headers, anchor, explorer, height, asset_id, 0,
    )
    .await
}

/// Join-depth cap (finding 008): a sub-asset's `rootId` is resolved
/// through this same ladder, one `|` level at a time; the cap stops a
/// hostile `rootId` chain from recursing.
const JOIN_DEPTH_CAP: u8 = 2;

/// [`resolve`] with the join-depth bookkeeping (internal — the public
/// entry point resets the depth to zero).
#[allow(clippy::too_many_arguments)]
async fn resolve_depth(
    cache: &rusqlite::Connection,
    electrum: Option<&mut ElectrumClient>,
    headers: Option<&dyn HeldHeaders>,
    anchor: &CheckpointAnchor,
    explorer: Option<&Explorer>,
    height: Option<u64>,
    asset_id: &str,
    depth: u8,
) -> Result<Resolution, AssetMetaError> {
    let txid = Hash256::from_display_hex(asset_id).map_err(|_| AssetMetaError::InvalidAssetId)?;

    // Rung 1: the local cache — a `Verified` row answers (Fable 024).
    // A `raw` or `unverified` row does NOT: it falls through to the
    // network rungs so a later retry can prove the asset; the
    // rank-monotone upsert then keeps the stronger row, and a verified
    // row is never downgraded.
    if let Some(row) = cache_get(cache, asset_id)?
        && row.source == MetaSource::Verified
    {
        return Ok(Resolution {
            meta: row,
            from_cache: true,
        });
    }

    // Rungs 2–4 (network phases; the cache is touched before and after
    // them only, never held across an await).
    let row = resolve_remote(
        cache, electrum, headers, anchor, explorer, height, &txid, asset_id, depth,
    )
    .await?;
    cache_upsert(cache, &row)?;
    Ok(Resolution {
        meta: row,
        from_cache: false,
    })
}

/// Rungs 2–4. Every rung that fails or finds nothing falls through;
/// rung 4 (`raw`) always yields a row, so this cannot fail once rung 1
/// has not answered.
#[allow(clippy::too_many_arguments)]
async fn resolve_remote(
    cache: &rusqlite::Connection,
    electrum: Option<&mut ElectrumClient>,
    headers: Option<&dyn HeldHeaders>,
    anchor: &CheckpointAnchor,
    explorer: Option<&Explorer>,
    height: Option<u64>,
    txid: &Hash256,
    asset_id: &str,
    depth: u8,
) -> Result<CachedMeta, AssetMetaError> {
    // Rung 2: Electrum + A1-2's verifier → `verified`.
    if let Some(row) = proven_meta(
        cache, electrum, headers, anchor, explorer, height, txid, asset_id, depth,
    )
    .await
    {
        return Ok(row);
    }

    // Rung 3: explorer (configured only) → `unverified`.
    if let Some(e) = explorer
        && let Ok(Some(row)) = e.fetch(asset_id).await
    {
        return Ok(row);
    }

    // Rung 4: the raw id only.
    Ok(CachedMeta::raw(asset_id))
}

/// Rung 2: fetch the raw tx, confirm it IS the claimed tx and a NewAsset,
/// decode its head (and the `isRoot`/`rootId` tail, finding 008), bind
/// the height to a held header via A1-2's verifier, and — for a
/// sub-asset — resolve the root through this same ladder so the stored
/// name is `ROOT|sub` as Core shows it. Any refusal — unreachable
/// server, tampered proof, header not held, not a NewAsset — returns
/// `None` (the ladder falls through; nothing unproven is ever returned
/// as proven).
#[allow(clippy::too_many_arguments)]
async fn proven_meta(
    cache: &rusqlite::Connection,
    electrum: Option<&mut ElectrumClient>,
    headers: Option<&dyn HeldHeaders>,
    anchor: &CheckpointAnchor,
    explorer: Option<&Explorer>,
    height: Option<u64>,
    txid: &Hash256,
    asset_id: &str,
    depth: u8,
) -> Option<CachedMeta> {
    let (client, headers) = match (electrum, headers) {
        (Some(client), Some(headers)) => (client, headers),
        _ => return None,
    };

    // The raw tx — and it must actually be the claimed tx.
    let raw = client.tx_get_raw(txid).await.ok()?;
    rl_electrum::verify_raw_tx_id(&raw, txid).ok()?;

    // It must decode as a NewAsset (type 8) carrying a sane head. The
    // AssetMeta head lives in the tx's vExtraPayload (version 3, type
    // 8): u16 version, varstr name, u8 updatable, u8 unique, u16
    // maxMintCount, u8 decimalPoint, then referenceHash (Core
    // CNewAssetTx serialization order).
    let mut d = Decoder::new(&raw);
    let tx = RawTx::decode(&mut d).ok()?;
    if tx.tx_type != TX_TYPE_NEW_ASSET {
        return None;
    }
    let mut pd = Decoder::new(&tx.extra_payload);
    let meta = AssetMeta::decode(&mut pd).ok()?;
    if meta.decimals > 8 {
        // Core `validateAmount` rejects decimalPoint > 8 — such a "tx"
        // carries no usable decimals.
        return None;
    }
    // The field just past the AssetMeta head (Core CNewAssetTx
    // serialization order): referenceHash.
    let reference_hash = match pd.var_bytes() {
        Ok(b) => std::str::from_utf8(&b)
            .ok()
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        Err(_) => None, // truncated tail: the head is what we need
    };
    // The tail after referenceHash (Core CNewAssetTx serialization
    // order): fee u16, type u8, targetAddress (20 B), issueFrequency u8,
    // amount i64, ownerAddress (20 B), collateralAddress (20 B), then
    // isRoot u8 and — when the asset is a sub-asset — the root id
    // varstr (finding 008).
    let (is_root, root_id) = decode_new_asset_tail(&mut pd);

    // The height the tx was mined in: caller-provided, or derived from
    // the tx's first output (finding 004 step 2) — untrusted until the
    // merkle proof binds it to a held header.
    let h = match height {
        Some(h) => h,
        None => derive_height(client, &tx, txid).await?,
    };

    // The proof against our headers (A1-2): the get_merkle branch folds
    // to the held (or checkpoint-proven) header's merkle root, and the
    // raw re-hashes to the txid.
    let entry = HistoryEntry {
        tx_hash: *txid,
        height: h as i64,
    };
    VerifiedEntry::prove(client, headers, anchor, &entry)
        .await
        .ok()?;

    // Finding 008: Core names a sub-asset `ROOT|sub` (CAssetMetaData
    // constructor). Resolve the root through this same ladder (its own
    // rung 2 proves the root against our headers) and prefix its name.
    // A root that cannot be resolved keeps the bare sub-name — a
    // documented deviation: Core would show `|sub` for a root missing
    // from ITS cache, a state this resolver treats as unresolved.
    let name = match (&root_id, is_root) {
        (Some(root_id), false)
            if !root_id.is_empty() && root_id != asset_id && depth < JOIN_DEPTH_CAP =>
        {
            match Box::pin(resolve_depth(
                cache,
                Some(&mut *client),
                Some(headers),
                anchor,
                explorer,
                None,
                root_id,
                depth + 1,
            ))
            .await
            {
                Ok(res) if !res.meta.name.is_empty() => format!("{}|{}", res.meta.name, meta.name),
                _ => meta.name,
            }
        }
        _ => meta.name,
    };

    Some(CachedMeta {
        asset_id: asset_id.to_string(),
        name,
        decimals: Some(meta.decimals),
        unique: meta.unique,
        reference_hash,
        source: MetaSource::Verified,
    })
}

/// The block height of the fetched NewAsset tx (finding 004 step 2):
/// `blockchain.scripthash.get_history` on the scripthash of the tx's
/// FIRST output returns `(tx_hash, height)` pairs; the mined entry whose
/// tx_hash is the claimed id carries the height. Untrusted input — the
/// merkle proof binds it. `None` when the tx has no outputs (nothing to
/// look up) or the history has no mined entry for the id.
///
/// P6-X41: a history the client refuses as too large (over
/// [`rl_electrum::MAX_HISTORY_PER_ADDRESS`], P6-V40a) or the server
/// refuses with an RPC error falls back to [`verbose_height`]. A NewAsset
/// tx's first output is often the creator's change, and a busy creator's
/// history is long: RAPTOR_LITE's lists 65,293 entries (mainnet, 11-26),
/// so before X41 every resolve of it ended here as `raw` (no name, no
/// decimals). Any other error (timeout, disconnect) ends the rung as
/// before.
async fn derive_height(client: &mut ElectrumClient, tx: &RawTx, txid: &Hash256) -> Option<u64> {
    let script = tx.outputs.first()?.script.clone();
    let scripthash = rl_electrum::scripthash_of_script(&script).to_display_hex();
    let history = match client.scripthash_get_history(&scripthash).await {
        Ok(history) => history,
        Err(ElectrumError::HistoryTooLarge { .. } | ElectrumError::Rpc { .. }) => {
            return verbose_height(client, txid).await;
        }
        Err(_) => return None,
    };
    history
        .iter()
        .find(|e| e.tx_hash == *txid && e.height >= 0)
        .map(|e| e.height as u64)
}

/// P6-X41: the block height the server reports for `txid` — the `height`
/// member of the verbose `blockchain.transaction.get(txid, true)` reply
/// (Raptoreum Core's getrawtransaction JSON, which ElectrumX passes
/// through; x1/x2.raptoreum.com both answer it, 11-26). One small reply
/// instead of a busy address's whole history. Untrusted like the history
/// height: the merkle proof binds it to a held header. `None` when the
/// server refuses the call or reports no mined height (a mempool tx).
async fn verbose_height(client: &mut ElectrumClient, txid: &Hash256) -> Option<u64> {
    let req = [(
        "blockchain.transaction.get",
        serde_json::json!([txid.to_display_hex(), true]),
    )];
    let reply = client.request_many(&req).await.ok()?;
    reply.first()?.get("height")?.as_u64().filter(|&h| h > 0)
}

/// The CNewAssetTx tail after the AssetMeta head + referenceHash (Core
/// serialization order): fee u16, type u8, targetAddress (20 B),
/// issueFrequency u8, amount i64, ownerAddress (20 B),
/// collateralAddress (20 B), then `isRoot` u8 and — when false — the
/// root id varstr. A truncated tail never fails the rung: the head
/// (name/decimals) is what the send gate needs, so an unreadable tail
/// reports `is_root = true` and no root id.
fn decode_new_asset_tail(d: &mut Decoder) -> (bool, Option<String>) {
    let _fee = match d.u16() {
        Ok(v) => v,
        Err(_) => return (true, None),
    };
    let _tx_type = match d.u8() {
        Ok(v) => v,
        Err(_) => return (true, None),
    };
    let _target = match d.bytes(20) {
        Ok(v) => v,
        Err(_) => return (true, None),
    };
    let _issue_frequency = match d.u8() {
        Ok(v) => v,
        Err(_) => return (true, None),
    };
    let _amount = match d.i64() {
        Ok(v) => v,
        Err(_) => return (true, None),
    };
    let _owner = match d.bytes(20) {
        Ok(v) => v,
        Err(_) => return (true, None),
    };
    let _collateral = match d.bytes(20) {
        Ok(v) => v,
        Err(_) => return (true, None),
    };
    let is_root = match d.u8() {
        Ok(v) => v,
        Err(_) => return (true, None),
    };
    if is_root != 0 {
        return (true, None);
    }
    let root_id = match d.var_bytes() {
        Ok(b) => std::str::from_utf8(&b)
            .ok()
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        Err(_) => return (false, None),
    };
    (false, root_id)
}

// ---------------------------------------------------------------------------
// unit tests (pure parts; the scripted-server ladder tests live in
// tests/asset_meta.rs)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_rank_orders_verified_over_unverified_over_raw() {
        assert!(MetaSource::Verified.rank() > MetaSource::Unverified.rank());
        assert!(MetaSource::Unverified.rank() > MetaSource::Raw.rank());
        assert_eq!(MetaSource::Verified.as_str(), "verified");
        assert_eq!(MetaSource::Unverified.as_str(), "unverified");
        assert_eq!(MetaSource::Raw.as_str(), "raw");
        assert_eq!(
            MetaSource::from_str("verified").unwrap(),
            MetaSource::Verified
        );
        assert!(MetaSource::from_str("bogus").is_err());
    }

    #[test]
    fn raw_row_carries_no_metadata() {
        let r = CachedMeta::raw("abc");
        assert_eq!(r.source, MetaSource::Raw);
        assert!(r.name.is_empty());
        assert!(r.decimals.is_none());
        assert!(!r.unique);
        assert!(r.reference_hash.is_none());
        assert!(r.meta().is_none());
    }

    #[test]
    fn meta_shape_only_when_decimals_known() {
        let mut r = CachedMeta::raw("id");
        r.source = MetaSource::Unverified;
        r.name = "FOO".into();
        assert!(r.meta().is_none(), "no decimals → no meta");
        r.decimals = Some(4);
        assert_eq!(
            r.meta(),
            Some(AssetMeta {
                name: "FOO".into(),
                decimals: 4,
                unique: false
            })
        );
    }

    #[test]
    fn explorer_reply_parses_documented_shape() {
        // The live-verified shape of explorer.raptoreum.com /api/asset.
        let body = r#"{"success":"true","asset":{"Asset_id":"x","Asset_name":"INODEZ","Circulating_supply":1000,"MintCount":0,"maxMintCount":0,"owner":"R…","Isunique":false,"Updatable":true,"Decimalpoint":0,"ReferenceHash":""}}"#;
        let m = parse_explorer_reply(body, "x").expect("parses");
        assert_eq!(m.source, MetaSource::Unverified);
        assert_eq!(m.name, "INODEZ");
        assert_eq!(m.decimals, Some(0));
        assert!(!m.unique);
        assert!(m.reference_hash.is_none(), "empty ReferenceHash → None");

        // No such asset → None (fall through).
        assert!(parse_explorer_reply(r#"{"success":"false"}"#, "x").is_none());
        assert!(parse_explorer_reply("not json", "x").is_none());

        // decimalPoint > 8 carries no usable decimals (Core validateAmount).
        let body = r#"{"success":true,"asset":{"Asset_name":"BIG","Decimalpoint":9}}"#;
        let m = parse_explorer_reply(body, "x").expect("parses");
        assert_eq!(m.decimals, None);
    }
}
