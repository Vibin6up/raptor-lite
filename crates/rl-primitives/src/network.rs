//! Network parameters per spec 01-networks (frozen in P0-06).
//!
//! Covers chain IDs, address/WIF prefixes, port allocation, block spacing and
//! the consensus constants both lanes need before their first compile.
//! Values here are the single source of truth in code; the spec chapter is
//! prose. If they ever disagree, Core (develop@458a069) wins — see AGENTS.md
//! rule 11.

use std::fmt;

use crate::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};

/// A Bitcoin-family chain the wallet can operate on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Chain {
    /// Raptoreum mainnet (`raptoreum`, chain id 0, base58 prefix 84).
    Mainnet,
    /// Raptoreum regtest (`regtest`, chain id 1, base58 prefix 111).
    Regtest,
}

impl Chain {
    /// All chains in stable order (mainnet first).
    pub const ALL: [Chain; 2] = [Chain::Mainnet, Chain::Regtest];

    /// Canonical name as used in Core config (`-chain`).
    pub fn name(&self) -> &'static str {
        match self {
            Chain::Mainnet => "raptoreum",
            Chain::Regtest => "regtest",
        }
    }

    /// RPC API version to request (both are v2 today).
    pub const fn rpc_version(&self) -> u8 {
        2
    }
}

impl fmt::Display for Chain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl Encodable for Chain {
    /// Chain id: 0 = mainnet, 1 = regtest (1 byte).
    fn encode(&self, e: &mut Encoder) -> Result<(), crate::encoding::EncodeError> {
        e.u8(match self {
            Chain::Mainnet => 0,
            Chain::Regtest => 1,
        });
        Ok(())
    }
}

impl Decodable for Chain {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        match d.u8()? {
            0 => Ok(Chain::Mainnet),
            1 => Ok(Chain::Regtest),
            other => Err(DecodeError::Invalid(format!(
                "unknown chain id {other} (expected 0 or 1)"
            ))),
        }
    }
}

/// Base58 prefixes for an address family on one chain (spec 01-networks §2).
///
/// `p2pkh`/`p2sh` are the classic pay-to-* script prefixes; `bech32` is the
/// witness-human-readable part. WIF private keys use `wif`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressPrefix {
    /// P2PKH (pay-to-public-key-hash) prefix.
    pub p2pkh: u8,
    /// P2SH (pay-to-script-hash) prefix.
    pub p2sh: u8,
    /// WIF private-key prefix.
    pub wif: u8,
    /// Bech32 HRP (witness addresses, BIP-173).
    pub bech32: &'static str,
}

impl AddressPrefix {
    /// Mainnet: `R` (P2PKH 0x54 = 84), P2SH 0x7A (122), WIF 0x80, HRP `rtm`.
    pub const MAINNET: Self = Self {
        p2pkh: 0x54,
        p2sh: 0x7A,
        wif: 0x80,
        bech32: "rtm",
    };

    /// Regtest: P2PKH 0x6F (111), P2SH 0xC4 (196), WIF 0xEF, HRP `bcrt`.
    pub const REGTEST: Self = Self {
        p2pkh: 0x6F,
        p2sh: 0xC4,
        wif: 0xEF,
        bech32: "bcrt",
    };
}

/// Port allocation for a chain (spec 01-networks §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ports {
    /// Inbound/outbound P2P.
    pub p2p: u16,
    /// JSON-RPC endpoint.
    pub rpc: u16,
}

/// Consensus parameters for one chain (spec 01-networks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    /// Which chain this is.
    pub chain: Chain,
    /// Address/WIP/bech32 prefixes.
    pub address: AddressPrefix,
    /// P2P + RPC ports.
    pub ports: Ports,
    /// Target block time in seconds (mainnet: 60 s, regtest: 1 s).
    pub block_time_secs: u32,
    /// Coin supply cap in satoshi (100 million coins × 1e8).
    pub max_money_satoshi: u64,
    /// Halving period in blocks (mainnet: 210 000, regtest: 100).
    pub halving_interval: u32,
    /// Block subsidy in the first interval, in satoshi (50 coins).
    pub initial_subsidy_satoshi: u64,
}

impl Params {
    /// Raptoreum mainnet parameters.
    pub const MAINNET: Self = Self {
        chain: Chain::Mainnet,
        address: AddressPrefix::MAINNET,
        ports: Ports {
            p2p: 11547,
            rpc: 11548,
        },
        block_time_secs: 60,
        max_money_satoshi: 100_000_000 * 100_000_000,
        halving_interval: 210_000,
        initial_subsidy_satoshi: 50 * 100_000_000,
    };

    /// Raptoreum regtest parameters.
    pub const REGTEST: Self = Self {
        chain: Chain::Regtest,
        address: AddressPrefix::REGTEST,
        ports: Ports {
            p2p: 18444,
            rpc: 18443,
        },
        block_time_secs: 1,
        max_money_satoshi: 100_000_000 * 100_000_000,
        halving_interval: 100,
        initial_subsidy_satoshi: 50 * 100_000_000,
    };

    /// Look up params by chain.
    pub const fn for_chain(chain: Chain) -> Self {
        match chain {
            Chain::Mainnet => Self::MAINNET,
            Chain::Regtest => Self::REGTEST,
        }
    }

    /// Block subsidy in satoshi at height `height` (halving-aware, floor 0).
    pub fn subsidy(&self, height: u64) -> u64 {
        let halvings = height / self.halving_interval as u64;
        if halvings >= 64 {
            return 0;
        }
        self.initial_subsidy_satoshi >> halvings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mainnet_prefixes_per_spec() {
        let p = Params::MAINNET;
        assert_eq!(p.address.p2pkh, 0x54);
        assert_eq!(p.address.p2sh, 0x7A);
        assert_eq!(p.address.wif, 0x80);
        assert_eq!(p.address.bech32, "rtm");
        assert_eq!(p.chain, Chain::Mainnet);
        assert_eq!(p.chain.to_string(), "raptoreum");
    }

    #[test]
    fn regtest_prefixes_per_spec() {
        let p = Params::REGTEST;
        assert_eq!(p.address.p2pkh, 0x6F);
        assert_eq!(p.address.p2sh, 0xC4);
        assert_eq!(p.address.wif, 0xEF);
        assert_eq!(p.address.bech32, "bcrt");
        assert_eq!(p.chain, Chain::Regtest);
        assert_eq!(p.ports.p2p, 18444);
        assert_eq!(p.ports.rpc, 18443);
    }

    #[test]
    fn chain_roundtrip_and_reject_unknown() {
        let mut e = Encoder::new();
        Chain::Mainnet.encode(&mut e).unwrap();
        Chain::Regtest.encode(&mut e).unwrap();
        let bytes = e.finish();
        let mut d = Decoder::new(&bytes);
        assert_eq!(Chain::decode(&mut d).unwrap(), Chain::Mainnet);
        assert_eq!(Chain::decode(&mut d).unwrap(), Chain::Regtest);
        let mut d = Decoder::new(&[0x02]);
        assert!(matches!(
            Chain::decode(&mut d),
            Err(DecodeError::Invalid(_))
        ));
    }

    #[test]
    fn halving_schedule() {
        let p = Params::MAINNET;
        assert_eq!(p.subsidy(0), 5_000_000_000);
        assert_eq!(p.subsidy(209_999), 5_000_000_000);
        assert_eq!(p.subsidy(210_000), 2_500_000_000);
        assert_eq!(p.subsidy(420_000), 1_250_000_000);
        // After the 64th halving the subsidy is zero.
        assert_eq!(p.subsidy(64 * 210_000), 0);
        assert_eq!(p.subsidy(u64::MAX), 0);
    }

    #[test]
    fn regtest_halving_interval() {
        let p = Params::REGTEST;
        assert_eq!(p.subsidy(0), 5_000_000_000);
        assert_eq!(p.subsidy(100), 2_500_000_000);
        assert_eq!(p.block_time_secs, 1);
    }

    #[test]
    fn for_chain_dispatch() {
        assert_eq!(Params::for_chain(Chain::Mainnet), Params::MAINNET);
        assert_eq!(Params::for_chain(Chain::Regtest), Params::REGTEST);
    }
}
