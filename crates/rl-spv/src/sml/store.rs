//! SML persistence (P3-A1-2) — PLAN §5.2 step 4, §5.6.
//!
//! The wallet's [`SmlState`] is serialized into the `state BLOB` column of
//! `sml_snapshots` (migration v2, [`crate::store::migrations`]). Row model:
//!
//! - the sliding **latest** snapshot lives at the reserved height
//!   [`LATEST_SNAPSHOT_HEIGHT`] (−1; a real chain height is never negative)
//!   and is refreshed by every [`SmlStore::save`];
//! - a **periodic** snapshot row (the full state blob) is written whenever
//!   the state reaches a height divisible by [`SNAPSHOT_PERIOD`] (1000);
//! - `merkle_root` stores the snapshot block's hash — Raptoreum commits no
//!   SML Merkle root in the block header (Core develop@458a069), so the
//!   block hash is the row's identity.
//!
//! A restart resumes from the latest row ([`SmlStore::load_latest`]) with an
//! incremental diff from that block onward — no full list re-fetch.
//!
//! Quorums are appended to the `quorums` table (v2 shape: commitment raw
//! bytes + `llmq_type` + nullable mined height). `mnlistdiff` carries no
//! mined height (PLAN §5.6), so the column stays NULL until P3-A1-3 resolves
//! it from the commitment transaction; lookups by mined height use the
//! `(llmq_type, height)` index.

use std::time::{SystemTime, UNIX_EPOCH};

use rl_primitives::encoding::{Decodable, Decoder, read_varint};
use rl_primitives::hash::Hash256;
use rl_primitives::special::{QuorumCommitment, SmlEntry};
use rusqlite::{Connection, params};

use super::{SmlError, SmlState, StoredQuorum, parse_commitment_fields};

/// Serialized state format version.
const STATE_VERSION: u32 = 0;

/// Reserved `sml_snapshots` height for the sliding "latest" snapshot row.
pub const LATEST_SNAPSHOT_HEIGHT: i64 = -1;

/// Keep a periodic snapshot row every N blocks (PLAN §5.6).
pub const SNAPSHOT_PERIOD: u32 = 1000;

/// Persistence over `Store::db()` for the SML state (PLAN §5.6).
///
/// Zero-sized: every method takes the open `&Connection` directly, so the
/// caller controls the transaction lifetime.
#[derive(Clone, Copy, Debug)]
pub struct SmlStore;

impl SmlStore {
    /// Persist `state` as the snapshot: upsert the latest row at
    /// [`LATEST_SNAPSHOT_HEIGHT`], plus a periodic row when
    /// `state.height()` is a positive multiple of [`SNAPSHOT_PERIOD`].
    pub fn save(db: &Connection, state: &SmlState) -> Result<(), SmlError> {
        let blob = state.serialize();
        let now = now_secs();
        db.execute(
            "INSERT INTO sml_snapshots (height, merkle_root, received_at, state)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(height) DO UPDATE SET
                 merkle_root = excluded.merkle_root,
                 received_at = excluded.received_at,
                 state = excluded.state",
            params![
                LATEST_SNAPSHOT_HEIGHT,
                state.block_hash().as_bytes(),
                now,
                blob
            ],
        )
        .map_err(SmlError::Db)?;
        let h = state.height() as i64;
        if h > 0 && h % SNAPSHOT_PERIOD as i64 == 0 {
            db.execute(
                "INSERT OR REPLACE INTO sml_snapshots (height, merkle_root, received_at, state)
                 VALUES (?1, ?2, ?3, ?4)",
                params![h, state.block_hash().as_bytes(), now, blob],
            )
            .map_err(SmlError::Db)?;
        }
        Ok(())
    }

    /// The latest snapshot (the row at [`LATEST_SNAPSHOT_HEIGHT`]), or
    /// `None` on a store that never saved one — resume from an empty state
    /// (base = zero, full diff).
    pub fn load_latest(db: &Connection) -> Result<Option<SmlState>, SmlError> {
        Self::row(db, LATEST_SNAPSHOT_HEIGHT)
    }

    /// A periodic snapshot row at exactly `height`, or `None`.
    pub fn load_at(db: &Connection, height: i64) -> Result<Option<SmlState>, SmlError> {
        Self::row(db, height)
    }

    /// Append quorums newly added by the last applied diff to the `quorums`
    /// table. Mined height stays NULL — the diff carries none (PLAN §5.6);
    /// P3-A1-3 resolves it from the commitment transaction. Rows are keyed
    /// `(quorum_hash, llmq_type)`; duplicates are ignored.
    pub fn record_quorums(
        db: &Connection,
        quorums: &[(u8, &StoredQuorum)],
    ) -> Result<(), SmlError> {
        let now = now_secs();
        for (llmq_type, q) in quorums {
            db.execute(
                "INSERT OR IGNORE INTO quorums (quorum_hash, llmq_type, height, commitment, public_key, received_at)
                 VALUES (?1, ?2, NULL, ?3, ?4, ?5)",
                params![
                    q.quorum_hash,
                    *llmq_type as i64,
                    q.commitment.raw,
                    q.public_key,
                    now
                ],
            )
            .map_err(SmlError::Db)?;
        }
        Ok(())
    }

    fn row(db: &Connection, height: i64) -> Result<Option<SmlState>, SmlError> {
        let blob: Option<Vec<u8>> = match db.query_row(
            "SELECT state FROM sml_snapshots WHERE height = ?1",
            params![height],
            |r| r.get::<_, Option<Vec<u8>>>(0),
        ) {
            Ok(b) => b,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(SmlError::Db(e)),
        };
        match blob {
            None => Err(SmlError::CorruptState(format!(
                "snapshot row at height {height} predates the state blob (pre-v2 row)"
            ))),
            Some(b) => SmlState::deserialize(&b).map(Some),
        }
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl SmlState {
    /// Serialize the state into the blob for `sml_snapshots.state`
    /// (format version [`STATE_VERSION`]).
    ///
    /// Layout: `u32 version | u32 height | 32B block hash (stored bytes) |
    /// varint n_entries × SmlEntry (151B) | varint n_types × (u8 llmq_type,
    /// varint n × var_bytes(raw commitment))`.
    pub fn serialize(&self) -> Vec<u8> {
        use rl_primitives::encoding::write_varint;
        let mut out = Vec::new();
        out.extend_from_slice(&STATE_VERSION.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(self.block_hash.as_bytes());
        write_varint(self.entries.len() as u64, &mut out);
        for entry in self.entries.values() {
            out.extend_from_slice(&entry.serialize());
        }
        write_varint(self.quorums.len() as u64, &mut out);
        for (llmq_type, list) in &self.quorums {
            out.push(*llmq_type);
            write_varint(list.len() as u64, &mut out);
            for q in list {
                write_varint(q.commitment.raw.len() as u64, &mut out);
                out.extend_from_slice(&q.commitment.raw);
            }
        }
        out
    }

    /// Decode a blob produced by [`SmlState::serialize`]. Rejects truncated,
    /// wrong-version, or malformed data (AGENTS.md rule 5).
    pub fn deserialize(blob: &[u8]) -> Result<Self, SmlError> {
        let corrupt =
            |e: rl_primitives::encoding::DecodeError| SmlError::CorruptState(e.to_string());
        let mut d = Decoder::new(blob);
        let version = d.u32().map_err(corrupt)?;
        if version != STATE_VERSION {
            return Err(SmlError::UnsupportedStateVersion(version));
        }
        let height = d.u32().map_err(corrupt)?;
        let block_hash = Hash256::from_stored(d.fixed::<32>().map_err(corrupt)?);

        let n_entries = read_varint(&mut d).map_err(corrupt)?;
        let mut entries = std::collections::BTreeMap::new();
        for _ in 0..n_entries {
            let entry = SmlEntry::decode(&mut d).map_err(corrupt)?;
            let h = entry.pro_reg_tx_hash;
            if entries.insert(h, entry).is_some() {
                return Err(SmlError::DuplicateEntry(h.to_display_hex()));
            }
        }

        let n_types = read_varint(&mut d).map_err(corrupt)?;
        let mut quorums: std::collections::BTreeMap<u8, Vec<StoredQuorum>> =
            std::collections::BTreeMap::new();
        for _ in 0..n_types {
            let llmq_type = d.u8().map_err(corrupt)?;
            let n = read_varint(&mut d).map_err(corrupt)?;
            let list = quorums.entry(llmq_type).or_default();
            for _ in 0..n {
                let raw = d.var_bytes().map_err(corrupt)?;
                let (quorum_hash, public_key) = parse_commitment_fields(&raw)?;
                if list.iter().any(|q| q.quorum_hash == quorum_hash) {
                    return Err(SmlError::DuplicateQuorum {
                        llmq_type,
                        quorum_hash: Hex32(quorum_hash).to_string(),
                    });
                }
                list.push(StoredQuorum {
                    commitment: QuorumCommitment { raw },
                    llmq_type,
                    quorum_hash,
                    public_key,
                });
            }
        }

        Ok(Self {
            block_hash,
            height,
            entries,
            quorums,
        })
    }
}

/// Display-hex of a 32-byte stored hash for error messages.
struct Hex32([u8; 32]);

impl std::fmt::Display for Hex32 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", Hash256::from_stored(self.0).to_display_hex())
    }
}
