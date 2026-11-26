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
//! bytes + `llmq_type` + mined height, [`SmlStore::record_quorums`]).
//! `mnlistdiff` carries no mined height (PLAN §5.6), so the mined height is
//! the terminal height of the first diff that delivered the quorum — exact
//! for per-block application (`SmlSync::run`), an upper bound for jump
//! diffs (`SmlSync::state_at`). Lookups by mined height use the
//! `(llmq_type, height)` index. Rows recorded before P3-A1-3 stay NULL.

use std::time::{SystemTime, UNIX_EPOCH};

use rl_primitives::encoding::{Decodable, Decoder, read_varint};
use rl_primitives::hash::Hash256;
use rl_primitives::special::{QuorumCommitment, SmlEntry};
use rusqlite::{Connection, params};

use super::{SmlError, SmlState, StoredQuorum, parse_commitment_fields};

/// Serialized state format version.
///
/// Bumped to 1 by P6-F007: the varint lengths in the blob moved to Core's
/// CompactSize form (1 byte now covers 0..=252 instead of 0..=127), so a
/// v0 blob's 128..=252 lengths are misframed. A v0 blob is treated as
/// **absent** (a full refetch) — never misread (see [`decode_blob`]).
const STATE_VERSION: u32 = 1;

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
    /// (base = zero, full diff). A row whose blob predates the current
    /// `STATE_VERSION` (P6-F007 varint unification) also reads as `None`:
    /// a full refetch, never a misread.
    pub fn load_latest(db: &Connection) -> Result<Option<SmlState>, SmlError> {
        Self::row(db, LATEST_SNAPSHOT_HEIGHT)
    }

    /// A periodic snapshot row at exactly `height`, or `None`.
    pub fn load_at(db: &Connection, height: i64) -> Result<Option<SmlState>, SmlError> {
        Self::row(db, height)
    }

    /// Append quorums newly added by the last applied diff to the `quorums`
    /// table with their resolved mined height (`mnlistdiff` carries none —
    /// PLAN §5.6). `mined_height` is the terminal height of that diff:
    /// exact for per-block application (`SmlSync::run`), an upper bound for
    /// jump diffs (`SmlSync::state_at`). Rows are keyed
    /// `(quorum_hash, llmq_type)`; duplicates are ignored (a first-seen
    /// quorum keeps the height of the diff that first delivered it).
    pub fn record_quorums(
        db: &Connection,
        quorums: &[(u8, &StoredQuorum)],
        mined_height: u32,
    ) -> Result<(), SmlError> {
        let now = now_secs();
        for (llmq_type, q) in quorums {
            db.execute(
                "INSERT OR IGNORE INTO quorums (quorum_hash, llmq_type, height, commitment, public_key, received_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    q.quorum_hash,
                    *llmq_type as i64,
                    mined_height as i64,
                    q.commitment.raw,
                    q.public_key,
                    now
                ],
            )
            .map_err(SmlError::Db)?;
        }
        Ok(())
    }

    /// The mined height recorded for `(quorum_hash, llmq_type)`, or `None`
    /// when the quorum is unknown or was recorded before P3-A1-3 (NULL).
    /// Consumers treat `None` as the oldest possible height (include it in
    /// any `mined_height <= h` pool window).
    pub fn quorum_mined_height(
        db: &Connection,
        quorum_hash: &[u8],
        llmq_type: u8,
    ) -> Result<Option<u32>, SmlError> {
        let h: Option<i64> = match db.query_row(
            "SELECT height FROM quorums WHERE quorum_hash = ?1 AND llmq_type = ?2",
            params![quorum_hash, llmq_type as i64],
            |r| r.get(0),
        ) {
            Ok(h) => h,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(SmlError::Db(e)),
        };
        Ok(h.map(|h| h.max(0) as u32))
    }

    /// The newest **periodic** snapshot row at or below `height`
    /// (the sliding latest row at [`LATEST_SNAPSHOT_HEIGHT`] is excluded —
    /// its true height lives inside the blob), or `None` when the stored
    /// history doesn't reach that far down. This is the base a jump diff to
    /// a height above the latest snapshot starts from.
    pub fn load_newest_at_or_below(
        db: &Connection,
        height: i64,
    ) -> Result<Option<SmlState>, SmlError> {
        let blob: Option<Vec<u8>> = match db.query_row(
            "SELECT state FROM sml_snapshots
             WHERE height >= 0 AND height <= ?1
             ORDER BY height DESC LIMIT 1",
            params![height],
            |r| r.get::<_, Option<Vec<u8>>>(0),
        ) {
            Ok(b) => b,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(SmlError::Db(e)),
        };
        match blob {
            Some(b) => decode_blob(&b),
            None => Ok(None),
        }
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
            Some(b) => decode_blob(&b),
        }
    }
}

/// Decode a snapshot blob. A pre-P6-F007 version maps to `None` (the
/// snapshot is absent — resume starts a full refetch) instead of an error:
/// the varint lengths changed form at 128..=252, so an old blob must never
/// be misread. Other decode failures stay errors.
fn decode_blob(blob: &[u8]) -> Result<Option<SmlState>, SmlError> {
    match SmlState::deserialize(blob) {
        Ok(s) => Ok(Some(s)),
        Err(SmlError::UnsupportedStateVersion(v)) => {
            eprintln!(
                "sml: state blob version {v} predates the current format ({STATE_VERSION}); treating the snapshot as absent"
            );
            Ok(None)
        }
        Err(e) => Err(e),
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
    /// (format version `STATE_VERSION`).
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

#[cfg(test)]
mod tests {
    use super::*;
    use rl_primitives::special;

    /// P6-X32: the committed mainnet SML fixture (`test-vectors/sml/`, the
    /// input of `mainnet-ro`'s `sml` section, `sml_probe --from-snapshot`)
    /// must decode in the current state format. A `STATE_VERSION` or layout
    /// change without a re-encoded fixture goes red here, in G0, instead of
    /// at the phase gate (the v0 fixture failed every `sml` run after
    /// P6-F007 until P6-X32 re-encoded it).
    #[test]
    fn committed_mainnet_fixture_decodes_in_the_current_format() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../test-vectors/sml/snapshot-1460256.bin");
        let blob = std::fs::read(&path).expect("read the committed SML fixture");
        let state = SmlState::deserialize(&blob).expect("fixture decodes in the current format");

        assert_eq!(state.height(), 1_460_256);
        assert_eq!(
            state.block_hash().to_display_hex(),
            "15d85b9fc49246a6bb80f11194776cdf88856b73f09d43aa2ac69e4ece5ed71a"
        );
        assert_eq!(state.entries().len(), 1023);
        assert_eq!(state.llmq_types().len(), 4);
        assert_eq!(state.quorum_commitments().len(), 56);
        // Canonical: the current encoder writes the committed bytes back.
        assert_eq!(state.serialize(), blob);

        // Both coinbase roots of block 1460256 (smartnode list + quorum
        // commitment set), as verified at the fixture's creation (P6-W5a)
        // and unchanged by the v0 -> v1 re-encode (P6-X32).
        let entries: Vec<SmlEntry> = state.entries().values().cloned().collect();
        assert_eq!(
            special::sml_merkle_root(&entries).to_display_hex(),
            "636092741a604dfb9d7b56081f55f21097e1268d715394a8f96807e8d0046ff0"
        );
        assert_eq!(
            special::quorum_merkle_root(&state.quorum_commitments()).to_display_hex(),
            "e9c97acab09a8bbed6613385575377ed1df2f724c38b95e0969020b1a7def0c6"
        );
    }
}
