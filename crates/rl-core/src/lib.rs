#![forbid(unsafe_code)]
//! `rl-core` — the API boundary for CLI/GUI (PLAN §4.2, frozen in P0-06).
//!
//! Owns the tokio runtime, wires `rl-spv` ↔ `rl-wallet`, and emits
//! [`api::Event`]s. The public surface is the §4.7 contract in
//! [`api`]; after P0-06 it changes only through a contract-change card
//! reviewed by both lanes.

pub mod api;
mod asset_issue;
pub mod asset_meta;
pub mod asset_names;
// The encrypted wallet-file backup and its restore (P6-V23, finding 065 A).
mod backup;
pub mod broadcast;
// The smartnode collateral lock (P6-X88).
mod collateral;
// Input consolidation, plan + confirm (P6-V24a, finding 039).
mod consolidate;
mod core;
pub mod data_dir;
pub mod driver;
// Electrum TLS pin store, trust on first use per server (P6-V31, the owner
// 11-22): `<data_dir>/electrum-pins.txt`. Additive.
pub mod electrum_pins;
pub mod events;
pub mod hidden_heights;
pub mod live;
mod lock_state;
#[cfg(test)]
mod lock_tests;
// The new-password rule (finding 064, P6-V09): `password_rule::check` is
// the one judge the Core enforces and the GUI checklist shows. Additive.
pub mod password_rule;
mod queries;
// P6-X78: a retry of a send the network refused spends a coin of it.
pub mod password_reset;
mod refused_sends;
mod second_factor;
mod send;
pub mod spv;
pub mod totp;
mod wallet_runtime;

/// Wire the broadcaster [`api::Core::confirm`] broadcasts through (PLAN
/// §5.9; api.rs row 567, P3-B3-2) — e.g.
/// [`broadcast::P2pBroadcaster`] after `start`.
pub use crate::core::set_broadcaster;

/// Whether a file written to a path would land inside the data folder, or
/// the wallets / chain folder, also when linked elsewhere (P6-X13's Save
/// guard, kept in Core since P6-X29: `backup_wallet` refuses such a
/// target, and the app's Save dialogs and the CLI's `backup` check it
/// first; one helper for all since P6-X51).
pub use crate::backup::in_data_folder;

/// The live side shared by `rl-cli` and `rl-gui` (P5-A0, Fable 036):
/// the broadcaster + SPV-side wiring beside a started [`api::Core`],
/// with the PLAN §5.2 startup sequence and the steady-state pump on
/// plain threads. Contract addition (PLAN §4.7, the owner, 11-07).
pub use crate::driver::LiveDriver;

/// A failed [`crate::driver::LiveDriver::restart`] (P5-FX-005): the
/// transactional-restart error carrying the surviving pair (if any) —
/// `Kept` (rejected before teardown), `Restored` (old config restarted
/// after the new start failed) or `Lost` (no pair survives).
pub use crate::driver::RestartError;

/// Broadcaster decorator that records each successful own broadcast into
/// the SPV runtime (ledger `OwnBroadcast` + rebroadcast registry, P3-B4-9).
/// The CLI wraps the p2p broadcaster in it so offline commands (`send`)
/// still persist the cross-process record.
pub use crate::spv::RecordingBroadcaster;

/// Wire the SPV side (the `rl-spv` startup sequence, PLAN §5.2; P3-B4-2)
/// after `start` — the same seam as [`set_broadcaster`].
pub use crate::spv::set_spv_side;

/// Wire the production SPV side ([`live::LiveSide`] over
/// [`rl_spv::live::LiveNet`], headers → SML → sporks → ChainLock; P3-B4-6)
/// after `start` — the same seam as [`set_broadcaster`]. An empty
/// endpoint list means the embedded mainnet seeds.
pub use crate::live::wire_live_side;

/// A `socks5://host:port` URL (`CoreConfig.socks5`, P4F-8 CLI shape) as a
/// resolved proxy address for the P2P side (P4F-12). The CLI resolves
/// `--socks5` once at start and hands the address to the broadcaster
/// (`P2pBroadcaster::with_socks5`); `wire_live_side` re-reads it from the
/// runtime for the live side.
pub use crate::live::socks5_addr;

/// Validate (without resolving) a `socks5://host:port` proxy URL — the
/// one validator the GUI's SOCKS5 field calls instead of its own copy
/// (P5-FX-005, the owner's D4): the same parser `socks5_addr` uses at
/// start, with `socks5h://` accepted as an alias of `socks5://`.
pub use crate::live::validate_socks5_url;

/// The curated Electrum servers (PLAN §5.11, P6-V15 finding 023): Raptoreum's
/// two ElectrumX hosts on the TLS port. ONE list for both front ends — the
/// CLI's `restore --fast` / `--electrum-server` default and the GUI's
/// prefilled "Electrum servers" box (an empty box with Electrum on means
/// this list). Electrum stays off by default either way.
pub const CURATED_ELECTRUM_SERVERS: &[&str] = &["x1.raptoreum.com:50002", "x2.raptoreum.com:50002"];

/// The shipped TLS key pins of [`CURATED_ELECTRUM_SERVERS`] (P6-V31; several
/// per server since P6-X08, the owner, 11-24 "Build multi-pin + I ask ops"):
/// one `(server, leaf SubjectPublicKeyInfo SHA-256 in lowercase hex)` line
/// per accepted key. A server may have several lines (its current key and a
/// next or backup key); any of them passes, and a shipped key passes even
/// over a key the user trusted later in Settings → Network
/// ([`electrum_pins`]). A key outside every line (and outside the user's
/// trusted one) is refused.
///
/// **To add a key, add one line below** (data only, no code change); the
/// `electrum_pins` unit test `shipped_fingerprints_are_well_formed` checks
/// it (64 lowercase hex, a curated server, the lower-case host spelling, no
/// repeat).
///
/// Fetched 2026-11-24 with `openssl s_client -connect <server> | openssl
/// x509 -pubkey -noout | openssl pkey -pubin -outform der | sha256sum`; both
/// servers answered (Let's Encrypt ECDSA leaves, expiring 2027-01-13 and
/// 2027-01-10), so there is no gap. A renewal that keeps the key still
/// matches; one with a new key is refused until trusted or until a release
/// adds its line (the restore falls back meanwhile). Whether the operators'
/// renewals keep the key, and a second-channel confirmation of both
/// fingerprints, is the owner's open question to them (11-24). Capture a next
/// key with `openssl s_client -connect <server> -servername <host>
/// -verify_return_error -verify_hostname <host>` so the chain and the host
/// name are checked.
#[rustfmt::skip]
pub const CURATED_ELECTRUM_PINS: &[(&str, &str)] = &[
    ("x1.raptoreum.com:50002", "f6876f9d12796b97f99cf2a45f9a4b460d8b3811757886496d2217d1c5f3bae8"),
    ("x2.raptoreum.com:50002", "e1401f4bdb269695a14a94e2a7f9f8b3b32e3c1ab9c027529dd0e72750d5b3de"),
];

/// Built-in seed endpoints for `chain` (mainnet: the committed
/// `seeds/mainnet.json`, 10226 entries only; other chains: none) — the
/// same list [`wire_live_side`] dials when given an empty list. The CLI
/// builds its default broadcaster from these on mainnet (P3-G-F2).
pub use rl_spv::live::embedded_seeds;

/// The address-book API (P4-T2 decision 2): the sqlite `SqliteAddressStore`
/// over the `peers` table in `chain.sqlite`, plus the `rl-p2p` `PeerRecord`
/// / `Endpoint` shapes and the store's `load` seam, re-exported so the CLI's
/// broadcaster fallback reads them through the §4.3 boundary (rl-cli →
/// rl-core → rl-spv; rl-cli may not depend on rl-p2p directly). Additive
/// only: no new functions, no signature change.
pub use rl_spv::peers::{AddressStore, Endpoint, PeerRecord, SqliteAddressStore};

/// Run the PLAN §5.2 startup sequence (headers → SML → sporks → ChainLock
/// → scan → mempool → steady state).
pub use crate::spv::spv_startup;

/// One steady-state pump (new tips, txs, locks).
pub use crate::spv::spv_pump;

/// The 48 h drop sweep (PLAN §5.9); returns the dropped txids.
pub use crate::spv::spv_tick;

/// Mark an address used: extend the gap window + grow the watch set
/// (spec 13). Returns the added elements.
pub use crate::spv::spv_mark_address_used;

/// Fable 013 (P6-W4): how many `SpvRuntime`s this process built — test support
/// for "one runtime identity while the driver has it checked out".
pub use crate::spv::spv_build_count;

/// Fable 013 (P6-W4): whether the stored runtime's own registry tracks `txid`
/// — test support for a confirm during a checked-out runtime.
pub use crate::spv::spv_own_tracked;

/// The `rl-primitives` types the [`api`] surface names (plus `Params`,
/// needed for `Address::display`), re-exported so consumers depend only
/// on `rl-core` (PLAN §4.3) — contract decision 2026-10-29 (card P2-B4-2).
///
/// Additive only: no new functions or types, no signature change.
pub use rl_primitives::address::Address;
pub use rl_primitives::block::BlockHash;
pub use rl_primitives::network::{Chain, Params};
/// P6-X88 (contract change): the outpoint type of
/// [`api::CoreError::CollateralLocked`] and [`api::CollateralCoin`].
pub use rl_primitives::tx::OutPoint;
pub use rl_primitives::tx::{AssetMeta, AssetTransfer, Txid};

/// P6-V30 (finding 068 item 1, 055 item 2): the one amount module (`COIN`,
/// the decimal parser, the formatters) and the one `raptoreum:` link
/// parser, re-exported so the GUI and the CLI depend only on `rl-core`.
pub use rl_primitives::address::{PaymentUri, PaymentUriError};
pub use rl_primitives::amount;

/// The asset metadata source (P4-A3, PLAN §6.8): which ladder rung —
/// the proven NewAsset payload (`Verified`), an explorer reply
/// (`Unverified`) or nothing (`Raw`) — produced a cached row.
pub use crate::asset_meta::MetaSource;

/// v0 xpub read (the `rl-cli xpub` path): one additive free function outside
/// the frozen `Core` impl — it finds the wallet in `data_dir`, opens it
/// through B1's WAL-aware store (a corrupt store fails closed, P2-B4-R F1)
/// and returns the stored account xpub (`Ok(None)` for WIF-only wallets,
/// `Err` for a missing or unreadable store). v0 — superseded by the P3-B4
/// snapshot (contract change, card P2-B4-F; see ERRATA).
pub use crate::wallet_runtime::stored_account_xpub;

/// The single file-name-safe wallet-name validator, shared by Core and the GUI
/// (Fable 015): `wallet_name_error` returns the first violated rule, or `None`
/// when the name is safe to use as `<name>.sqlite`; `MAX_WALLET_NAME_CHARS` /
/// `MAX_WALLET_NAME_BYTES` are the two length limits (characters, then bytes).
pub use crate::wallet_runtime::{
    MAX_WALLET_NAME_BYTES, MAX_WALLET_NAME_CHARS, WalletNameError, wallet_name_error,
};

/// The single default-data-dir resolver shared by `rl-cli` and `rl-gui`
/// (PLAN §4.6, Fable 021 item 3): a non-empty `$RL_DATA_DIR` wins, then
/// `%APPDATA%\RaptorLite` on Windows and `$XDG_DATA_HOME/raptorlite` or
/// `~/.local/share/raptorlite` elsewhere.
pub use crate::data_dir::{DataDirError, Platform, resolve_data_dir, resolve_data_dir_with};

/// P6-V04-F1 (finding 012 item 4): read a wallet without the data folder's
/// lock — SQLite read-only — beside a running GUI or `sync --follow`.
/// Additive, beside the frozen `Core` API.
pub mod read_only;
