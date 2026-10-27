//! Contract-review failing tests — card P0-06-R (review t_4ee6e4f5).
//!
//! Asserts `rl_primitives::network` values against:
//!   - `docs/spec/01-networks.md` (verbatim PLAN §3.1), and
//!   - Raptoreum Core `develop@458a069`, `src/chainparams.cpp` / `src/amount.h`
//!     (authoritative per AGENTS.md rule 11).
//!
//! Every test below FAILS against commit c5a71c01 (the P0-06 freeze). The
//! frozen `network` module currently carries Bitcoin-default prefixes and
//! ports instead of the Raptoreum values from spec 01 / Core. Details and
//! the exact repro (`cargo test -p rl-primitives --test spec01_network_values`)
//! are in the review comment on task t_4ee6e4f5.
//!
//! (F2 scope note retired by P0-06-F: spec and Core agree on 120 s for
//! mainnet AND regtest — `CMainParams` :198 and `CRegTestParams` :698 both set
//! `2 * 60`; the 60 s value belongs to `CTestNetParams` (:362). Resolution
//! recorded in docs/spec/ERRATA.md (card P0-06-F); spec 01 footer updated.
//! Regtest spacing is asserted below; mainnet spacing equals the same Core
//! constant and rides along with the fix.)

use rl_primitives::network::{Chain, Params};

// --- address prefixes (spec 01 rows "P2PKH version" / "P2SH version" / "WIF version") ---

#[test]
fn mainnet_address_prefixes_per_spec_01() {
    let p = Params::MAINNET;
    assert_eq!(
        p.address.p2pkh, 60,
        "spec 01: mainnet P2PKH version is 60 (R…)"
    );
    assert_eq!(
        p.address.p2sh, 16,
        "spec 01: mainnet P2SH version is 16 (7…)"
    );
    assert_eq!(p.address.wif, 128, "spec 01: mainnet WIF version is 128");
}

#[test]
fn regtest_address_prefixes_per_spec_01() {
    let p = Params::REGTEST;
    assert_eq!(
        p.address.p2pkh, 140,
        "spec 01: regtest P2PKH version is 140 (y…)"
    );
    assert_eq!(p.address.p2sh, 19, "spec 01: regtest P2SH version is 19");
    assert_eq!(p.address.wif, 239, "spec 01: regtest WIF version is 239");
}

// --- P2P ports (spec 01 row "P2P port"; Core nDefaultPort) ---

#[test]
fn mainnet_p2p_port_per_spec_01() {
    // spec 01: 10226 — Core CMainParams: nDefaultPort = 10226
    assert_eq!(Params::MAINNET.ports.p2p, 10226);
}

#[test]
fn regtest_p2p_port_per_spec_01() {
    // spec 01: 19899 — Core CRegTestParams: nDefaultPort = 19899
    assert_eq!(Params::REGTEST.ports.p2p, 19899);
}

// --- block spacing (Core consensus.nPowTargetSpacing) ---

#[test]
fn regtest_block_spacing_per_core() {
    // spec 01 footer: "Block time 120 s." — Core CRegTestParams:
    // consensus.nPowTargetSpacing = 2 * 60 (120 s).
    assert_eq!(Params::REGTEST.block_time_secs, 120);
}

// --- subsidy / money (Core consensus params + src/amount.h) ---

#[test]
fn mainnet_halving_interval_per_core() {
    // Core CMainParams: consensus.nSubsidyHalvingInterval = 210240
    assert_eq!(Params::MAINNET.halving_interval, 210_240);
}

#[test]
fn regtest_halving_interval_per_core() {
    // Core CRegTestParams: consensus.nSubsidyHalvingInterval = 150
    assert_eq!(Params::REGTEST.halving_interval, 150);
}

#[test]
fn initial_subsidy_per_core_genesis() {
    // Core CMainParams: genesis = CreateGenesisBlock(1614369600, 1130, 0x20001fff, 4, 5000 * COIN)
    assert_eq!(
        Params::MAINNET.initial_subsidy_satoshi,
        5000 * 100_000_000,
        "Core's genesis block subsidy is 5000 RTM, not 50"
    );
}

#[test]
fn max_money_per_core() {
    // Core src/amount.h: static const CAmount MAX_MONEY = 21000000000 * COIN;
    assert_eq!(
        Params::MAINNET.max_money_satoshi,
        21_000_000_000 * 100_000_000,
        "Core MAX_MONEY is 21 000 000 RTM"
    );
}

// --- chain name (P0-06-R2 F4, re-review t_f6ef02eb) ---

#[test]
fn mainnet_chain_name_per_core() {
    // Core's canonical `-chain` value for mainnet is "main":
    //   src/chainparamsbase.cpp:15  const std::string CBaseChainParams::MAIN = "main";
    //   src/chainparamsbase.cpp:63-74 CreateBaseChainParams accepts only
    //   main/test/devnet/regtest and throws "Unknown chain" for anything else.
    // "raptoreum" appears in Core only as an RPC module category (rpc/*.cpp)
    // and a BIP39 word — never as a chain name. The frozen Chain::name()
    // doc claims "canonical name as used in Core config (-chain)" and
    // returned "raptoreum" for mainnet: a lane spawning a node from this
    // value would fail with "Unknown chain raptoreum". Rule 11: Core wins.
    assert_eq!(
        Chain::Mainnet.name(),
        "main",
        "Core CBaseChainParams::MAIN (chainparamsbase.cpp:15)"
    );
    assert_eq!(
        Chain::Regtest.name(),
        "regtest",
        "Core CBaseChainParams::REGTEST (chainparamsbase.cpp:18)"
    );
}
