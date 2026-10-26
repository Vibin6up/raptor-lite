//! Network parameters per spec 01-networks (frozen in P0-06, amended in
//! P0-06-F: review findings F1–F3).
//!
//! Covers every spec-01 network constant: chain IDs, address/WIF prefixes,
//! message magic, genesis hash and merkle root, P2P port, block spacing,
//! subsidy and money caps, BIP44 coin types, BIP32 extended-key prefixes,
//! ChainLock/InstantSend LLMQ types, spork address and DNS seeds. This is
//! the single source of truth in code that both lanes consume — lanes A and
//! B must not hardcode their own copies (ADR-0001 exists to prevent that
//! collision).
//!
//! Values follow spec 01-networks and Core develop@458a069; when they
//! disagree, Core wins (AGENTS.md rule 11) and the difference is recorded in
//! `docs/spec/ERRATA.md`.

use std::fmt;

use crate::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};
use crate::hash::Hash256;

/// A Bitcoin-family chain the wallet can operate on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Chain {
    /// Raptoreum mainnet (`raptoreum`, chain id 0, P2PKH prefix 60).
    Mainnet,
    /// Raptoreum regtest (`regtest`, chain id 1, P2PKH prefix 140).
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
    /// Mainnet: P2PKH 60, P2SH 16, WIF 128, HRP `rtm` (Core `base58Prefixes`).
    pub const MAINNET: Self = Self {
        p2pkh: 60,
        p2sh: 16,
        wif: 128,
        bech32: "rtm",
    };

    /// Regtest: P2PKH 140, P2SH 19, WIF 239, HRP `bcrt`.
    pub const REGTEST: Self = Self {
        p2pkh: 140,
        p2sh: 19,
        wif: 239,
        bech32: "bcrt",
    };
}

/// Port allocation for a chain (spec 01-networks §4).
///
/// Only the default P2P port (`Core nDefaultPort`) is a per-chain constant.
/// Core defines no per-chain JSON-RPC port: the daemon runs on an operator-
/// chosen `-rpcport` (the regtest harness allocates its own per-node ports),
/// so there is nothing chain-specific to freeze here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ports {
    /// Default inbound/outbound P2P port (Core `nDefaultPort`).
    pub p2p: u16,
}

/// Consensus parameters for one chain (spec 01-networks).
///
/// Every field is a spec-01 / Core develop@458a069 constant; see the
/// per-field docs for the exact Core source location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    /// Which chain this is.
    pub chain: Chain,
    /// Address/WIF/bech32 prefixes.
    pub address: AddressPrefix,
    /// Message magic `pchMessageStart` in on-the-wire order.
    pub magic: [u8; 4],
    /// Genesis block hash (display form = Core RPC / spec 01 table).
    pub genesis_hash: Hash256,
    /// Genesis merkle root; identical on all Raptoreum chains.
    pub genesis_merkle_root: Hash256,
    /// P2P port allocation.
    pub ports: Ports,
    /// Target block time in seconds (Core `consensus.nPowTargetSpacing`;
    /// mainnet: 120 s, regtest: 120 s).
    pub block_time_secs: u32,
    /// Coin supply cap in satoshi (Core `MAX_MONEY` = `21000000000 * COIN`;
    /// 21 billion coins × 1e8 — the Core literal, not Bitcoin's 21 million).
    pub max_money_satoshi: u64,
    /// Halving period in blocks (mainnet: 210 240, regtest: 150; Core
    /// `consensus.nSubsidyHalvingInterval`).
    pub halving_interval: u32,
    /// Block subsidy in the first interval, in satoshi (5000 coins; Core
    /// genesis `CreateGenesisBlock(…, 5000 * COIN)`).
    pub initial_subsidy_satoshi: u64,
    /// BIP44 coin type for the HD path `m/44'/<coin_type>'/0'/…` (Core
    /// `nExtCoinType`: 200 mainnet, 1 regtest).
    pub bip44_coin_type: u32,
    /// BIP32 extended-public-key 4-byte version prefix (Core
    /// `base58Prefixes[EXT_PUBLIC_KEY]`; mainnet `xpub`, regtest `tpub`).
    pub xpub_prefix: [u8; 4],
    /// BIP32 extended-private-key 4-byte version prefix (Core
    /// `base58Prefixes[EXT_SECRET_KEY]`; mainnet `xprv`, regtest `tprv`).
    pub xprv_prefix: [u8; 4],
    /// LLMQ type producing ChainLock signatures (Core
    /// `consensus.llmqTypeChainLocks`; mainnet `LLMQ_400_60` = 2, regtest
    /// test quorum `LLMQ_5_60` = 100).
    pub llmq_chainlock_type: u8,
    /// LLMQ type for InstantSend (Core `consensus.llmqTypeInstantSend`;
    /// mainnet `LLMQ_50_60` = 1, regtest `LLMQ_5_60` = 100).
    pub llmq_instantsend_type: u8,
    /// The address allowed to sign sporks (Core `vSporkAddresses[0]`).
    pub spork_address: &'static str,
    /// DNS seeds (Core `vSeeds`); regtest has none.
    pub dns_seeds: &'static [&'static str],
}

impl Params {
    /// Raptoreum mainnet parameters (Core `CMainParams`, `chainparams.cpp`).
    pub const MAINNET: Self = Self {
        chain: Chain::Mainnet,
        address: AddressPrefix::MAINNET,
        magic: [0x72, 0x74, 0x6d, 0x2e], // "rtm."
        genesis_hash: Hash256::from_stored([
            0xa0, 0xee, 0xca, 0x41, 0x6f, 0x68, 0x53, 0x30, 0xd9, 0x3d, 0xda, 0x38, 0xdc, 0x86,
            0xf5, 0xd3, 0xa9, 0xbf, 0xff, 0x55, 0xc6, 0x8f, 0xda, 0x7a, 0x56, 0xb9, 0x78, 0x72,
            0xf0, 0x5d, 0x9e, 0xb7,
        ]),
        genesis_merkle_root: Hash256::from_stored([
            0x53, 0x94, 0x26, 0x4c, 0xa7, 0x17, 0x57, 0x92, 0xac, 0xc6, 0x51, 0x2b, 0xc1, 0xdd,
            0xbc, 0x5b, 0x6a, 0x08, 0x7c, 0xab, 0x0a, 0x54, 0xee, 0x72, 0xdd, 0xac, 0x68, 0x24,
            0xc2, 0x8b, 0xa4, 0x87,
        ]),
        ports: Ports { p2p: 10226 },
        block_time_secs: 120,
        max_money_satoshi: 21_000_000_000 * 100_000_000,
        halving_interval: 210_240,
        initial_subsidy_satoshi: 5000 * 100_000_000,
        bip44_coin_type: 200,
        xpub_prefix: [0x04, 0x88, 0xb2, 0x1e],
        xprv_prefix: [0x04, 0x88, 0xad, 0xe4],
        llmq_chainlock_type: 2,
        llmq_instantsend_type: 1,
        spork_address: "RWGvGpd3yJdnfh9ziyHNDEoHMJBvnZ23zK",
        dns_seeds: &["lbdn.raptoreum.com", "51.89.21.112"],
    };

    /// Raptoreum regtest parameters (Core `CRegTestParams`, `chainparams.cpp`).
    pub const REGTEST: Self = Self {
        chain: Chain::Regtest,
        address: AddressPrefix::REGTEST,
        magic: [0xfc, 0xc1, 0xb7, 0xdc],
        genesis_hash: Hash256::from_stored([
            0x44, 0xb0, 0xd8, 0xa2, 0xc2, 0x94, 0x6c, 0xda, 0xe2, 0x45, 0x89, 0xf5, 0x0b, 0xbd,
            0x8c, 0xf9, 0xa9, 0xcd, 0xc1, 0x0f, 0xf7, 0x38, 0xdd, 0x23, 0xac, 0xc8, 0x03, 0x8e,
            0x46, 0x91, 0x54, 0x48,
        ]),
        genesis_merkle_root: Params::MAINNET.genesis_merkle_root,
        ports: Ports { p2p: 19899 },
        block_time_secs: 120,
        max_money_satoshi: 21_000_000_000 * 100_000_000,
        halving_interval: 150,
        initial_subsidy_satoshi: 5000 * 100_000_000,
        bip44_coin_type: 1,
        xpub_prefix: [0x04, 0x35, 0x87, 0xcf],
        xprv_prefix: [0x04, 0x35, 0x83, 0x94],
        llmq_chainlock_type: 100,
        llmq_instantsend_type: 100,
        spork_address: "yaackz5YDLnFuuX6gGzEs9EMRQGfqmNYjc",
        dns_seeds: &[],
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
        assert_eq!(p.address.p2pkh, 60);
        assert_eq!(p.address.p2sh, 16);
        assert_eq!(p.address.wif, 128);
        assert_eq!(p.address.bech32, "rtm");
        assert_eq!(p.chain, Chain::Mainnet);
        assert_eq!(p.chain.to_string(), "raptoreum");
    }

    #[test]
    fn regtest_prefixes_per_spec() {
        let p = Params::REGTEST;
        assert_eq!(p.address.p2pkh, 140);
        assert_eq!(p.address.p2sh, 19);
        assert_eq!(p.address.wif, 239);
        assert_eq!(p.address.bech32, "bcrt");
        assert_eq!(p.chain, Chain::Regtest);
        assert_eq!(p.ports.p2p, 19899);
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
        // 5000 RTM initial subsidy, halving every 210 240 blocks.
        let p = Params::MAINNET;
        assert_eq!(p.subsidy(0), 500_000_000_000);
        assert_eq!(p.subsidy(210_239), 500_000_000_000);
        assert_eq!(p.subsidy(210_240), 250_000_000_000);
        assert_eq!(p.subsidy(420_480), 125_000_000_000);
        // After the 64th halving the subsidy is zero.
        assert_eq!(p.subsidy(64 * 210_240), 0);
        assert_eq!(p.subsidy(u64::MAX), 0);
    }

    #[test]
    fn regtest_halving_interval() {
        let p = Params::REGTEST;
        assert_eq!(p.subsidy(0), 500_000_000_000);
        assert_eq!(p.subsidy(150), 250_000_000_000);
        assert_eq!(p.block_time_secs, 120);
    }

    #[test]
    fn magic_bytes_per_core() {
        // Core pchMessageStart: mainnet "rtm." / regtest fc c1 b7 dc.
        assert_eq!(Params::MAINNET.magic, [0x72, 0x74, 0x6d, 0x2e]);
        assert_eq!(Params::REGTEST.magic, [0xfc, 0xc1, 0xb7, 0xdc]);
    }

    #[test]
    fn genesis_hashes_per_core_asserts() {
        // Exact hashes asserted in Core CMainParams / CRegTestParams
        // (chainparams.cpp, develop@458a069).
        let m = Params::MAINNET;
        assert_eq!(
            m.genesis_hash.to_string(),
            "b79e5df07278b9567ada8fc655ffbfa9d3f586dc38da3dd93053686f41caeea0"
        );
        assert_eq!(
            m.genesis_merkle_root.to_string(),
            "87a48bc22468acdd72ee540aab7c086a5bbcddc12b51c6ac925717a74c269453"
        );
        let r = Params::REGTEST;
        assert_eq!(
            r.genesis_hash.to_string(),
            "485491468e03c8ac23dd38f70fc1cda9f98cbd0bf58945e2da6c94c2a2d8b044"
        );
        // All Raptoreum chains share the same genesis merkle root.
        assert_eq!(r.genesis_merkle_root, m.genesis_merkle_root);
    }

    #[test]
    fn bip44_and_bip32_prefixes_per_core() {
        let m = Params::MAINNET;
        assert_eq!(m.bip44_coin_type, 200, "Core nExtCoinType mainnet default");
        assert_eq!(m.xpub_prefix, [0x04, 0x88, 0xb2, 0x1e], "xpub");
        assert_eq!(m.xprv_prefix, [0x04, 0x88, 0xad, 0xe4], "xprv");
        let r = Params::REGTEST;
        assert_eq!(r.bip44_coin_type, 1);
        assert_eq!(r.xpub_prefix, [0x04, 0x35, 0x87, 0xcf], "tpub");
        assert_eq!(r.xprv_prefix, [0x04, 0x35, 0x83, 0x94], "tprv");
    }

    #[test]
    fn llmq_types_per_core() {
        // quorums_parameters.h: LLMQ_50_60 = 1, LLMQ_400_60 = 2, LLMQ_5_60 = 100.
        let m = Params::MAINNET;
        assert_eq!(m.llmq_chainlock_type, 2, "LLMQ_400_60");
        assert_eq!(m.llmq_instantsend_type, 1, "LLMQ_50_60");
        let r = Params::REGTEST;
        assert_eq!(r.llmq_chainlock_type, 100, "LLMQ_5_60 test quorum");
        assert_eq!(r.llmq_instantsend_type, 100);
    }

    #[test]
    fn spork_and_seeds_per_core() {
        let m = Params::MAINNET;
        assert_eq!(m.spork_address, "RWGvGpd3yJdnfh9ziyHNDEoHMJBvnZ23zK");
        assert_eq!(m.dns_seeds, ["lbdn.raptoreum.com", "51.89.21.112"]);
        let r = Params::REGTEST;
        assert_eq!(r.spork_address, "yaackz5YDLnFuuX6gGzEs9EMRQGfqmNYjc");
        assert!(r.dns_seeds.is_empty(), "regtest has no DNS seeds");
    }

    #[test]
    fn for_chain_dispatch() {
        assert_eq!(Params::for_chain(Chain::Mainnet), Params::MAINNET);
        assert_eq!(Params::for_chain(Chain::Regtest), Params::REGTEST);
    }
}
