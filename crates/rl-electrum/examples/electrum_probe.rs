//! Live read-only probe for the Electrum 1.4 client (card P4-A1-1 check;
//! PLAN §5.11).
//!
//! Dials `x1.raptoreum.com` on both the plain-TCP port (50001) and the TLS
//! port (50002) and, per transport:
//!
//! * `server.version` (banner + provenance; the TLS leaf-cert fingerprint
//!   must be recorded),
//! * `scripthash.get_history` / `listunspent` for the all-zero scripthash
//!   (a fresh address — must come back empty; read-only, no wallet data),
//! * `blockchain.block.header(0, 0)` — the degenerate proof form: the
//!   server returns only the raw genesis header, so we verify it IS the
//!   documented genesis block by hashing it (`sha256d(header)`, the
//!   single-leaf Merkle root) against docs/spec/01-networks.md,
//! * `blockchain.block.header(5145, 5145)` — the object proof form
//!   (header + branch + root): the root at this past height is fixed and
//!   was live-verified in ERRATA 2026-10-30 (P2-A5-2).
//!
//! Exits non-zero on any mismatch or error. No writes, no broadcasts.

use std::env;

use rl_electrum::{ElectrumClient, ElectrumError, Endpoint};
use rl_primitives::Hash256;

/// Mainnet genesis hash, display order (docs/spec/01-networks.md).
const GENESIS_MAINNET_DISPLAY: &str =
    "b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0";

/// Header-merkle root over `0..=5145` (cp convention, ERRATA 2026-10-30
/// P2-A5-2), display order. Height 5145 is in the past, so this value can
/// never change.
const ROOT_5145_DISPLAY: &str = "42e6d160171e360e7bf10c1384b7310a13ff1f679dc388206fcf0a6187a73413";

/// Decode lowercase/uppercase hex (even length) into bytes.
fn hex_to_bytes(s: &str) -> Result<Vec<u8>, ElectrumError> {
    if !s.len().is_multiple_of(2) {
        return Err(ElectrumError::Malformed(format!(
            "odd hex length: {}",
            s.len()
        )));
    }
    (0..s.len() / 2)
        .map(|i| {
            u8::from_str_radix(&s[2 * i..2 * i + 2], 16)
                .map_err(|e| ElectrumError::Malformed(format!("bad hex: {e}")))
        })
        .collect()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), ElectrumError> {
    let host = env::args()
        .nth(1)
        .unwrap_or_else(|| "x1.raptoreum.com".to_string());
    for endpoint in [Endpoint::tcp(&host, 50001), Endpoint::tls(&host, 50002)] {
        let mut client = ElectrumClient::connect(&endpoint).await?;
        let banner = client.server_version().await?;
        println!("{} — {banner}", client.server());
        let info = client.server_info().clone();
        println!(
            "  transport={:?} fingerprint={}",
            info.transport,
            info.cert_fingerprint.as_deref().unwrap_or("-")
        );
        if info.transport.is_tls() && info.cert_fingerprint.is_none() {
            return Err(ElectrumError::Malformed(
                "TLS endpoint without a leaf-certificate fingerprint".into(),
            ));
        }

        let sh = "0".repeat(64);
        let history = client.scripthash_get_history(&sh).await?;
        let unspent = client.scripthash_list_unspent(&sh).await?;
        println!(
            "  history(entries)={len} listunspent={n}",
            len = history.len(),
            n = unspent.len()
        );
        if !history.is_empty() || !unspent.is_empty() {
            return Err(ElectrumError::Malformed(
                "the all-zero scripthash must have no history and no unspent outputs".into(),
            ));
        }

        // Degenerate form (cp_height == 0): the bare genesis header. No
        // root or branch may be reported.
        let proof = client.block_header_proof(0, 0).await?;
        if proof.root.is_some() || !proof.branch.is_empty() {
            return Err(ElectrumError::Malformed(
                "cp_height == 0 must carry no root and no branch".into(),
            ));
        }
        let header_hex = proof
            .header_hex
            .ok_or_else(|| ElectrumError::Malformed("genesis proof without a header".into()))?;
        let header = hex_to_bytes(&header_hex)?;
        let genesis_hash = Hash256::of(&header); // natural sha256d (rule 7)
        println!(
            "  genesis proof: {} bytes, sha256d={hash}",
            header.len(),
            hash = genesis_hash.to_display_hex()
        );
        if genesis_hash.to_display_hex() != GENESIS_MAINNET_DISPLAY {
            return Err(ElectrumError::Malformed(format!(
                "genesis header mismatch: got {}, expected {GENESIS_MAINNET_DISPLAY}",
                genesis_hash.to_display_hex()
            )));
        }

        // Object form (cp_height > 0): header + branch + root; the root at
        // the past height 5145 must equal the ERRATA-verified value.
        let proof5k = client.block_header_proof(5145, 5145).await?;
        let root = proof5k
            .root
            .as_deref()
            .ok_or_else(|| ElectrumError::Malformed("height-5145 proof without a root".into()))?;
        let branch_len = proof5k.branch.len();
        println!("  proof@5145: root={root} branch(len)={branch_len}");
        if root != ROOT_5145_DISPLAY {
            return Err(ElectrumError::Malformed(format!(
                "root mismatch at 5145: got {root}, expected {ROOT_5145_DISPLAY}"
            )));
        }
        if branch_len == 0 {
            return Err(ElectrumError::Malformed(
                "height-5145 proof without a branch".into(),
            ));
        }
    }
    println!("electrum_probe OK");
    Ok(())
}
