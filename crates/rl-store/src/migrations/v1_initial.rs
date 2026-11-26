//! Migration 1 — the initial `wallet.sqlite` schema (PLAN §4.6, spec 13).
//!
//! Tables:
//! - `keys`: HD account public keys (xpub only — unencrypted so the wallet
//!   can sync/display while locked, PLAN §6.2). Imported WIFs deliberately
//!   have NO row here; they live inside the encrypted vault blob.
//! - `addresses`: derived addresses with their derivation position.
//! - `address_book`: labels for known addresses.
//! - `transactions`: wallet txs (raw bytes stored as transmitted; hashes in
//!   stored byte order — display reversal is an application concern, AGENTS
//!   rule 7).
//! - `utxos`: coins with independent coin flags (PLAN §6.3 bitmask).
//! - `settings`: free-form key/value wallet settings.
//! - `vault`: the single encrypted secret row (layout in `src/vault`,
//!   parameters in ADR-0005).

use super::Migration;
use rusqlite::Connection;

pub const MIGRATION: Migration = Migration {
    version: 1,
    description: "initial wallet schema (keys, addresses, address_book, transactions, utxos, settings, vault)",
    up,
};

const DDL: &str = r#"
CREATE TABLE keys (
    id         INTEGER PRIMARY KEY,
    account    INTEGER NOT NULL,                    -- HD account index (BIP44: 0)
    chain      INTEGER NOT NULL CHECK (chain IN (0, 1)), -- 0 external / 1 internal (change)
    xpub       TEXT    NOT NULL,                    -- RTM base58 extended public key
    label      TEXT,
    created_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
    UNIQUE (account, chain)
);

CREATE TABLE addresses (
    id               INTEGER PRIMARY KEY,
    account          INTEGER NOT NULL,
    chain            INTEGER NOT NULL CHECK (chain IN (0, 1)),
    derivation_index INTEGER NOT NULL,
    address          TEXT    NOT NULL,              -- RTM base58 address
    last_seen_height INTEGER,
    created_at       TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
    UNIQUE (address)
);
CREATE INDEX idx_addresses_account ON addresses (account, chain, derivation_index);

CREATE TABLE address_book (
    address    TEXT PRIMARY KEY,
    label      TEXT NOT NULL,
    note       TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);

CREATE TABLE transactions (
    txid           BLOB    NOT NULL PRIMARY KEY CHECK (length(txid) = 32), -- raw txid, stored order
    raw            BLOB,                              -- raw tx bytes as transmitted
    status         TEXT    NOT NULL,                  -- Unverified|Pending|Instant|Confirmed|Final|Conflicted|Dropped (PLAN §6.3)
    height         INTEGER,                          -- confirming block height (NULL until in block)
    block_hash     BLOB    CHECK (block_hash IS NULL OR length(block_hash) = 32),
    time           INTEGER NOT NULL,                 -- unix seconds (block time or lock_time)
    amount_in_sat  INTEGER NOT NULL DEFAULT 0,
    amount_out_sat INTEGER NOT NULL DEFAULT 0,
    fee_sat        INTEGER NOT NULL DEFAULT 0,
    memo           TEXT,
    created_at     TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
CREATE INDEX idx_transactions_time ON transactions (time);
CREATE INDEX idx_transactions_height ON transactions (height);

CREATE TABLE utxos (
    txid       BLOB    NOT NULL CHECK (length(txid) = 32),
    vout       INTEGER NOT NULL,
    address    TEXT    NOT NULL,
    amount_sat INTEGER NOT NULL,
    height     INTEGER,                              -- block containing the tx
    status     TEXT    NOT NULL DEFAULT 'Confirmed',
    -- coin flags, independent of tx state (PLAN §6.3):
    --   bit0 = 1 Immature (coinbase < 100 conf)
    --   bit1 = 2 FutureLocked
    --   bit2 = 4 Asset
    --   bit3 = 8 Frozen
    flags      INTEGER NOT NULL DEFAULT 0,
    asset_id   TEXT,
    created_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
    PRIMARY KEY (txid, vout)
);
CREATE INDEX idx_utxos_address ON utxos (address);

CREATE TABLE settings (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);

CREATE TABLE vault (
    id         INTEGER PRIMARY KEY CHECK (id = 1),   -- exactly one row
    nonce      BLOB    NOT NULL CHECK (length(nonce) = 24), -- fresh 24-byte nonce per write
    blob       BLOB    NOT NULL,                      -- [u8 ver][16B salt][ciphertext], see src/vault
    updated_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
"#;

fn up(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(DDL)
}
