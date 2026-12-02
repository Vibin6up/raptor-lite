//! Import surface (P2-B3, PLAN §6.9, spec 13): restore a wallet from a
//! Core `dumpwallet` file or a standalone WIF.
//!
//! - [`dumpwallet`] — the dump parser (every line type; malformed lines are
//!   typed errors with their line number, never panics) plus [`dumpwallet::import_dump`],
//!   which decodes every WIF for a network, verifies each line's `# addr=`,
//!   cross-checks the HD lines, ingests imported keys into B2's pseudo-
//!   account and assembles the [`dumpwallet::ImportResult`] that B4-1
//!   persists (labels / scan ranges / birthday + HD material).
//! - [`wallet_dat`] — a Core `wallet.dat` file (Berkeley DB, read by the
//!   private `bdb` reader): every record classified, a plain wallet's
//!   keys / HD chain / scripts parsed into the same `DumpFile`, and an
//!   encrypted wallet's `ckey`/`chdchain` records decrypted with the
//!   password (P7-W1b; P7-W1c) — then the shared ingest half
//!   (`dumpwallet::import_file`) runs unchanged.
//! - [`wif`] — standalone WIF import: decode → B2's imported pseudo-account;
//!   the birthday is user-given or full history — never "now".
//! - [`birthday`] — earliest key-creation time − 1 day, plus Core's
//!   `YYYY-MM-DDTHH:MM:SSZ` timestamp parse/format.
//! - [`errors`] — the one typed error type every importer returns
//!   (AGENTS rule 5); no secret material ever appears in a message (rule 8).
//!
//! B3 never opens the sqlite store: labels and scan ranges ride in the
//! result struct, and B4-1 writes them through B1's store API at restore
//! time.

mod bdb;
pub mod birthday;
pub mod dumpwallet;
pub mod errors;
mod wallet_crypt;
pub mod wallet_dat;
pub mod wif;

pub use birthday::{
    DAY_SECONDS, birthday_from_times, days_in_month, format_iso8601, parse_iso8601,
};
pub use dumpwallet::{
    AddressLabel, DumpCounters, DumpFile, DumpHeader, DumpKey, DumpScript, HdSection, ImportResult,
    KeyMarker, LineCounts, LineKind, import_dump, parse_dump, parse_dumpwallet,
};
pub use errors::ImportError;
pub use wallet_dat::{
    COPIED_WHILE_OPEN, import_wallet_dat, parse_wallet_dat, wallet_dat_is_encrypted,
};
pub use wif::{WifImport, decode_wif, import_wif, import_wif_on_date};
