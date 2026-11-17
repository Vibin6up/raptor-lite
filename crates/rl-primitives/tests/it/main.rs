//! One integration-test binary for rl-primitives (P6-A1b).
//!
//! P6-A1b adds property tests for the input-handling codecs that already had
//! unit tests but no properties: the `Address`/WIF encode→decode round trip
//! (per chain) and the `raptoreum:` [`PaymentUri`] render→parse round trip.
//! Every module lives here so the crate's dependency graph links once
//! (the `tests/spec01_network_values.rs` binary stays separate — it is a
//! directed spec-01 vector check, not a property suite).
//!
//! Run: `cargo test -p rl-primitives --test it`.
//! Pick one property by name, e.g.
//! `cargo test -p rl-primitives --test it wif_round_trip`.

mod address_wif_props;
mod payment_uri_props;
