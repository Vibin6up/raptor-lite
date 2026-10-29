//! Curated seed list (PLAN §3.14).
//!
//! The committed `seeds/mainnet.json` — produced by
//! `cargo xtask gen-seeds` — is embedded in every binary via
//! [`EMBEDDED_MAINNET`] (`include_str!`), so the wallet needs no fetch path
//! at runtime. The DNS seeds from spec 01 are enumerated in [`DNS_SEEDS`];
//! the gen-seeds bin resolves them into the file.
//!
//! A seed host may be an IP literal or a hostname; `Endpoint` accepts both,
//! and the transport resolves hostnames at connect time.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::transport::Endpoint;

/// One seed entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedEntry {
    /// Hostname or IP literal.
    pub host: String,
    /// TCP port (mainnet: 10226 — a peer-port rule, not a firewall).
    pub port: u16,
}

impl From<SeedEntry> for Endpoint {
    fn from(s: SeedEntry) -> Self {
        Endpoint {
            host: s.host,
            port: s.port,
        }
    }
}

/// The committed seed document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SeedFile {
    /// Chain name (e.g. "mainnet").
    pub chain: String,
    /// The network port all seeds use by default.
    pub port: u16,
    /// ISO-8601 UTC timestamp of the last gen-seeds regeneration.
    pub generated_at: String,
    /// Entry counts per source ("progress_md", "rpc_getpeerinfo", "dns").
    pub sources: BTreeMap<String, u64>,
    /// The deduplicated seed list.
    pub seeds: Vec<SeedEntry>,
}

/// Error parsing a seed document.
#[derive(Debug, Error)]
pub enum SeedFileError {
    /// The JSON is malformed.
    #[error("invalid seed file: {0}")]
    Invalid(#[from] serde_json::Error),
}

/// Parse a seed document from JSON.
pub fn parse_seed_file(json: &str) -> Result<SeedFile, SeedFileError> {
    Ok(serde_json::from_str(json)?)
}

/// DNS seeds (spec 01, enumerated per spec 14): the LB DNS name and the
/// static IP fallback.
pub const DNS_SEEDS: &[&str] = &["lbdn.raptoreum.com", "51.89.21.112"];

/// The committed mainnet seed file, embedded at compile time.
pub const EMBEDDED_MAINNET: &str = include_str!("../../seeds/mainnet.json");

/// Parse the embedded mainnet seed list.
pub fn embedded_mainnet_seeds() -> Result<Vec<SeedEntry>, SeedFileError> {
    Ok(parse_seed_file(EMBEDDED_MAINNET)?.seeds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_mainnet_parses_and_is_deduped() {
        let file = parse_seed_file(EMBEDDED_MAINNET).expect("embedded seed file parses");
        assert_eq!(file.chain, "mainnet");
        assert_eq!(file.port, 10226);
        assert!(!file.seeds.is_empty(), "embedded list is non-empty");
        let mut seen = std::collections::BTreeSet::new();
        for s in &file.seeds {
            let k = format!("{}:{}", s.host, s.port);
            assert!(seen.insert(k.clone()), "duplicate seed {k}");
        }
        // Every entry must resolve to an endpoint (host non-empty, port set).
        for s in &file.seeds {
            assert!(!s.host.is_empty());
            let ep: Endpoint = s.clone().into();
            assert!(!ep.host.is_empty());
        }
    }

    #[test]
    fn round_trip_serde() {
        let file = SeedFile {
            chain: "mainnet".into(),
            port: 10226,
            generated_at: "2026-01-01T00:00:00Z".into(),
            sources: BTreeMap::from([("dns".to_string(), 2u64)]),
            seeds: vec![
                SeedEntry {
                    host: "192.0.2.7".into(),
                    port: 10226,
                },
                SeedEntry {
                    host: "lbdn.raptoreum.com".into(),
                    port: 10226,
                },
            ],
        };
        let json = serde_json::to_string_pretty(&file).unwrap();
        let back: SeedFile = serde_json::from_str(&json).unwrap();
        assert_eq!(back, file);
    }

    #[test]
    fn rejects_bad_json() {
        assert!(parse_seed_file("not json").is_err());
        assert!(parse_seed_file("{\"chain\": 3}").is_err());
    }
}
