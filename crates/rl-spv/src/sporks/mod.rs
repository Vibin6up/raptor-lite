//! Spork fetch, verification, storage and spork-22 decoding (spec 07, PLAN §3.7).
//!
//! Wire: a bare `getsporks` makes Core push one `spork` message per stored
//! (id, signer) pair (`CSporkManager::ProcessSpork`'s GETSPORKS branch iterates
//! `mapSporkHashesToMessages`, develop@458a069). [`fetch::fetch_sporks`]
//! replays that exchange against a live endpoint.
//!
//! Verification mirrors Core's acceptance (non-testnet branch of
//! `ProcessSpork` + `GetSignerKeyID`; spec 07):
//! - message = `to_string(id) + to_string(value) + to_string(time_signed)`;
//! - digest  = sha256d(varstr("DarkCoin Signed Message:\n") ‖ varstr(message));
//! - recover the pubkey from the 65-byte compact signature;
//! - `hash160(pubkey)` must equal the hash160 of the network's spork address
//!   (`Params::spork_address` — chainparams.cpp `vSporkAddresses`: mainnet
//!   `RWGvGpd3yJdnfh9ziyHNDEoHMJBvnZ23zK`, regtest
//!   `yaackz5YDLnFuuX6gGzEs9EMRQGfqmNYjc`).
//!
//! Storage: the `sporks` table (v1 columns `name`/`value`/`updated_at`)
//! through `Store::db()`; a strictly newer `time_signed` wins — Core drops a
//! message whose stored time is >= the incoming one ("seen").
//!
//! Activation: `is_active(id, adjusted_now)` = stored `value < adjusted_now`
//! (strict — `CSporkManager::IsSporkActive`); an id with no stored value
//! reports inactive, agreeing with Core's compile-time defaults (all OFF,
//! year 2100).
//!
//! Spork 22 (`SPORK_22_SPECIAL_TX_FEE`, id 10021) carries both special fees
//! in its value: futures fee = `value & 0xff`, asset fee = `(value >> 8) & 0xff`
//! (whole RTM).

pub mod fetch;

use rl_p2p::spork::Spork;
use rl_primitives::address::Address;
use rl_primitives::ecdsa;
use rl_primitives::encoding::Encoder;
use rl_primitives::hash::{Hash160, Hash256};
use rl_primitives::network::Params;
use rusqlite::Connection;
use thiserror::Error;

/// `SPORK_22_SPECIAL_TX_FEE` — "spork 22"'s id (Core src/spork.h:43).
pub const SPORK_22_SPECIAL_TX_FEE: i32 = 10021;

/// Core's `strMessageMagic` (util/validation.cpp:20) prepended to every
/// signed message.
const MESSAGE_MAGIC: &[u8] = b"DarkCoin Signed Message:\n";

/// Errors for spork verification and storage. No variant carries key
/// material (AGENTS.md rule 8).
#[derive(Debug, Error)]
pub enum SporkError {
    /// The signature is not a well-formed 65-byte compact recovery
    /// signature.
    #[error("spork signature is not a 65-byte compact signature")]
    BadSignature,
    /// The compact signature did not recover a curve point.
    #[error("spork signature did not recover a public key")]
    RecoveryFailed,
    /// The recovered signer's hash160 differs from the network's spork
    /// address.
    #[error("spork signed by an unexpected signer for {network}")]
    WrongSigner {
        /// The chain the spork address came from.
        network: &'static str,
    },
    /// The network's spork address failed to parse (build-time constant —
    /// a `Params`/base58 regression, not peer data).
    #[error("spork address for {network} failed to parse")]
    BadSporkAddress {
        /// The chain name.
        network: &'static str,
    },
    /// A `chain.sqlite` failure while storing or reading sporks.
    #[error("sporks store: {0}")]
    Db(rusqlite::Error),
}

/// The message hash a spork signature covers (spec 07): the sha256d of
/// `varstr("DarkCoin Signed Message:\n") ‖ varstr(message)` where
/// `message = to_string(id) + to_string(value) + to_string(time_signed)`.
///
/// Core computes the same digest in `CMessageSigner::Hash` /
/// `CSporkManager::GetSignerKeyID` (non-testnet branch).
pub fn message_hash(spork_id: i32, value: i64, time_signed: i64) -> [u8; 32] {
    let message = format!("{spork_id}{value}{time_signed}");
    let mut enc = Encoder::new();
    enc.var_bytes(MESSAGE_MAGIC);
    enc.var_bytes(message.as_bytes());
    let h = Hash256::of(&enc.finish());
    *h.as_bytes()
}

/// Verify `msg` against the network's spork address.
///
/// Recovers the signer from the compact signature over [`message_hash`] and
/// requires `hash160(pubkey) == hash160(spork_address(params))`. Callers
/// must invoke this before [`insert`] — the store has no trust of its own.
pub fn verify(msg: &Spork, params: &Params) -> Result<(), SporkError> {
    let expected = spork_address_hash160(params)?;
    let digest = message_hash(msg.spork_id, msg.value, msg.time_signed);
    let signer = ecdsa::recover_compact(&digest, &msg.signature).map_err(|e| match e {
        ecdsa::EcdsaError::MalformedCompact => SporkError::BadSignature,
        ecdsa::EcdsaError::RecoveryFailed => SporkError::RecoveryFailed,
        // recover_compact emits only the two variants above; anything else
        // is a future EcdsaError variant misrouted here.
        other => {
            debug_assert!(matches!(
                other,
                ecdsa::EcdsaError::MalformedDer
                    | ecdsa::EcdsaError::HighS
                    | ecdsa::EcdsaError::InvalidSignature
                    | ecdsa::EcdsaError::BadKeyEncoding
            ));
            SporkError::RecoveryFailed
        }
    })?;
    if Hash160::of(&signer.serialize()) != expected {
        return Err(SporkError::WrongSigner {
            network: params.chain.name(),
        });
    }
    Ok(())
}

/// The hash160 of the network's spork address (`Params::spork_address` —
/// chainparams.cpp `vSporkAddresses`).
fn spork_address_hash160(params: &Params) -> Result<Hash160, SporkError> {
    let addr =
        Address::parse(params.spork_address, params).map_err(|_| SporkError::BadSporkAddress {
            network: params.chain.name(),
        })?;
    match addr {
        Address::P2pkh(hash) => Ok(hash),
        _ => Err(SporkError::BadSporkAddress {
            network: params.chain.name(),
        }),
    }
}

/// Store a verified spork in the `sporks` table (v1 columns: `name` = the
/// decimal spork id, `value`, `updated_at` = `time_signed`) via
/// `Store::db()`.
///
/// A strictly newer `time_signed` wins; an equal or older message is
/// dropped — Core's `CSporkManager::ProcessSpork` logs "seen" and returns
/// for that case (spork.cpp develop@458a069).
pub fn insert(conn: &Connection, msg: &Spork) -> Result<(), SporkError> {
    conn.execute(
        "INSERT INTO sporks (name, value, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(name) DO UPDATE SET
            value = excluded.value,
            updated_at = excluded.updated_at
         WHERE excluded.updated_at > sporks.updated_at",
        (msg.spork_id.to_string(), msg.value, msg.time_signed),
    )
    .map_err(SporkError::Db)?;
    Ok(())
}

/// The stored value for `spork_id`, if the store has one.
pub fn stored_value(conn: &Connection, spork_id: i32) -> Result<Option<i64>, SporkError> {
    let mut stmt = conn
        .prepare("SELECT value FROM sporks WHERE name = ?1")
        .map_err(SporkError::Db)?;
    let mut rows = stmt.query((msg_name(spork_id),)).map_err(SporkError::Db)?;
    let Some(row) = rows.next().map_err(SporkError::Db)? else {
        return Ok(None);
    };
    Ok(Some(row.get::<_, i64>(0).map_err(SporkError::Db)?))
}

/// `CSporkManager::IsSporkActive`: the spork is active iff its stored
/// `value < adjusted_now` (strict). An id with no stored value reports
/// inactive — Core falls back to compile-time defaults (all OFF = year
/// 2100), so the outcome agrees.
pub fn is_active(conn: &Connection, spork_id: i32, adjusted_now: i64) -> Result<bool, SporkError> {
    Ok(stored_value(conn, spork_id)?.is_some_and(|v| v < adjusted_now))
}

/// Spork 22's ([`SPORK_22_SPECIAL_TX_FEE`]) fee decode (spec 07).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpecialTxFee {
    /// Futures (type-7) special fee, whole RTM: `value & 0xff`.
    pub futures_fee_rtm: u32,
    /// Asset-transfer special fee, whole RTM: `(value >> 8) & 0xff`.
    pub asset_fee_rtm: u32,
}

/// Decode a spork-22 value into its fees.
///
/// Mainnet today (live vector, value 25700): futures 100 RTM, asset 100
/// RTM — PLAN §6.7's "special fee from spork 22 (100 RTM today)".
pub fn decode_special_tx_fee(value: i64) -> SpecialTxFee {
    SpecialTxFee {
        futures_fee_rtm: (value & 0xff) as u32,
        asset_fee_rtm: ((value >> 8) & 0xff) as u32,
    }
}

/// Core's spork-22 fee rule: the decoded fee only while the spork is
/// active; `0`/`0` otherwise. Core's `getFutureFees` and `getAssetsFees`
/// both `return 0` BEFORE decoding when
/// `!IsSporkActive(SPORK_22_SPECIAL_TX_FEE)` (src/future/fee.cpp:14-19,
/// src/assets/assets.cpp:34-39), and `IsSporkActive` is
/// `value < GetAdjustedTime()` (src/spork.cpp:210-228) — the same
/// strict test as [`is_active`].
///
/// The gate matters because the network switches the spork OFF by
/// storing a FUTURE timestamp (the compile-time default `4070908800` =
/// 0xF2A52380, src/spork.h:80), which blindly decoded would read as a
/// 128 RTM futures fee / 35 RTM asset fee.
pub fn special_fee_when_active(value: i64, adjusted_now: i64) -> SpecialTxFee {
    if value >= adjusted_now {
        return SpecialTxFee {
            futures_fee_rtm: 0,
            asset_fee_rtm: 0,
        };
    }
    decode_special_tx_fee(value)
}

/// The `name` column is the decimal spork id (matches Core's
/// `mapSporksActive` string keys).
fn msg_name(spork_id: i32) -> String {
    spork_id.to_string()
}
