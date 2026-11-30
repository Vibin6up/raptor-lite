//! P7-SN03: smartnode reward tagging (spec `SMARTNODE-CORE-SPEC.md` F4,
//! `SMARTNODE-SPEC.md` §1.4-1.5). Pure functions, not wired yet.
//!
//! A coinbase (tx type 5) pays the miner first, then the smartnode
//! payment(s), then the founder payment (Core `miner.cpp:244-247`,
//! `smartnode-payments.cpp:248-254` @458a069). The pure functions here
//! decide, for ONE coinbase output of a block we hold, which of the three
//! it is:
//!
//! 1. its script is the payout (or operator payout) script of one of our
//!    known nodes, using the script **in force at the paying block's
//!    height** (the node's update history, never today's record) →
//!    [`RewardKind::Smartnode`] (certain);
//! 2. no known node, but the amount is at least the 20 % smartnode share
//!    of the block subsidy at that height and clearly under the miner's
//!    share → [`RewardKind::SmartnodeLikely`] (a hint, spec §1.4 rule 2);
//! 3. otherwise → [`RewardKind::Mining`].
//!
//! A wrong tag is a wrong label only — never money: every function is
//! pure over its inputs (no panic, no allocation from outside input), and
//! consensus only checks that the expected outputs *exist somewhere* in
//! the coinbase (`smartnode-payments.cpp:341-342`), so "output index > 0"
//! is a hint, not a rule.

use rl_primitives::amount::COIN;
use rl_primitives::hash::Hash256;
use rl_primitives::network::{Chain, Params};

/// The kind of coinbase output a tagged output is (spec §1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewardKind {
    /// Certain: the output pays the payout (or operator payout) script of
    /// one of the caller's known nodes at the paying height.
    Smartnode { node: NodeMatch },
    /// Hint: no known node matches, but the amount sits in the smartnode
    /// window (at least the 20 % share of the subsidy at that height,
    /// clearly under the miner's share).
    SmartnodeLikely,
    /// The miner's own output (or anything else).
    Mining,
}

/// Which of the caller's nodes was paid (spec §1.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeMatch {
    /// Exactly one known node's payout (or operator payout) script
    /// matches; the hash is its `proTxHash`.
    Exact(Hash256),
    /// Several known nodes share one payout address; the coinbase carries
    /// only a script and an amount, so the tx alone can't say which node
    /// was paid ("one of your N nodes"). Holds the number of matching
    /// nodes (≥ 2).
    OneOf(u32),
}

/// One smartnode as recorded by the wallet: its `proTxHash` and its
/// payout-script history (spec F2/F4).
#[derive(Clone, Debug)]
pub struct Node {
    /// The node's `proTxHash`.
    pub pro_tx_hash: Hash256,
    /// Payout-script history, oldest first. Each entry is
    /// `(from_height, owner payout script, optional operator payout
    /// script)`: from `from_height` on, the owner's payout script is the
    /// second element and the operator's (if any) the third.
    pub payout_history: Vec<(u32, Vec<u8>, Option<Vec<u8>>)>,
}

/// The caller's known smartnodes — plain data, no network, no store.
#[derive(Clone, Debug, Default)]
pub struct NodeSet {
    /// One entry per known node.
    pub nodes: Vec<Node>,
}

impl Node {
    /// This node's payout scripts in force AT `height` (spec §1.5 / F4:
    /// "the payout script in force at `height` comes from the node's
    /// update history, not from today's record"): the entry with the
    /// greatest `from_height` at or below `height`. `None` when the
    /// node's first entry is above `height` (not registered yet at that
    /// block — it could not have been paid there). On duplicate
    /// `from_height`s the later entry wins.
    #[must_use]
    pub fn payout_scripts_at(&self, height: u32) -> Option<(&[u8], Option<&[u8]>)> {
        self.payout_history
            .iter()
            .filter(|(from, _, _)| *from <= height)
            .max_by_key(|(from, _, _)| *from)
            .map(|(_, owner, operator)| (owner.as_slice(), operator.as_deref()))
    }
}

/// Blocks between subsidy steps within a ramp phase (Core's `owlings`,
/// `validation.cpp:1111`).
const OWLINGS: u64 = 21_262;

/// Genesis literal `5000 * COIN` (Core `CreateGenesisBlock(..., 5000 *
/// COIN)`, `chainparams.cpp:238` mainnet / `:738` regtest).
const GENESIS_SUBSIDY_SAT: u64 = 5_000 * COIN;

/// The block subsidy for the block AT `height`, in satoshi — Core
/// `GetBlockSubsidy` (`src/validation.cpp:1105-1144` @458a069), integer
/// arithmetic exactly as Core's.
///
/// Core takes `nPrevHeight`; the block at height H pays
/// `GetBlockSubsidy(H - 1)` (`miner.cpp:208`, `rpc/blockchain.cpp:2377`),
/// so this function takes the block's own height and evaluates Core's
/// `nPrevHeight = height - 1`. Height 0 (genesis) pays the literal
/// `5000 * COIN`.
///
/// The formula's per-height values are whole RTM amounts; the tail phase's
/// `0.001 RTM` (`:1140-1141`) is 100 000 satoshi, still integral, so
/// integer arithmetic is exact.
///
/// Mainnet and regtest share one curve: Core's only `Params()` check maps
/// TESTNET to 20 000 RTM for `nPrevHeight < 720` and everything else —
/// mainnet *and* regtest — to 4 RTM (`:1114-1115`). `params` is kept in
/// the signature so a future testnet chain cannot silently reuse the
/// curve; the match below is exhaustive over [`Chain`], so a new chain
/// fails to compile until handled.
#[must_use]
pub fn block_subsidy(params: &Params, height: u32) -> u64 {
    // Exhaustive over the chains; both share the curve today (see docs).
    match params.chain {
        Chain::Mainnet | Chain::Regtest => {}
    }
    if height == 0 {
        return GENESIS_SUBSIDY_SAT;
    }
    prev_height_subsidy(u64::from(height) - 1)
}

/// The smartnode share of a block subsidy: 20 %, Core's rounding.
///
/// Core `GetSmartnodePayment` (`validation.cpp:1146-1153`): `blockValue *
/// percentage / 100` with integer (truncating) division and `percentage =
/// 20` (mainnet `chainparams.cpp:276-277` `{INT_MAX, 20}`, active at/after
/// height 5761; regtest `:723-724` `{240, 0} {INT_MAX, 20}`).
///
/// Core adds the special-tx fee part on top (`specialTxFees *
/// nFutureRewardShare.smartnode`, 20 %, `:1152` and `chainparams.cpp:280`)
/// — so a real payment can be LARGER than this; [`classify_reward`]'s
/// lower bound is "at least", never "equal".
///
/// Saturates instead of panicking on unbounded input; identical to Core's
/// result for every reachable subsidy (max 5 000 RTM ≪ the overflow
/// threshold).
#[must_use]
pub fn smartnode_share(subsidy: u64) -> u64 {
    subsidy.saturating_mul(SMARTNODE_SHARE_PERCENT) / 100
}

/// The smartnode's percentage of the block subsidy (Core
/// `chainparams.cpp:276-277` mainnet `{INT_MAX, 20}`, `:723-724` regtest
/// `{INT_MAX, 20}`). Lower bound of the "likely" window: a payment of at
/// least this share of the subsidy at that height is a smartnode payment
/// (the special-tx fee part pushes it above, never below).
pub const SMARTNODE_SHARE_PERCENT: u64 = 20;

/// The miner's percentage of the block subsidy — the upper bound of the
/// "likely" window. Arithmetic: 100 − 20 (smartnode, above) − 5 (founder/
/// dev fee, `chainparams.cpp:266` `{{INT_MAX, 5}}`). A coinbase output of
/// at least this much is the miner's own, never a smartnode reward, so
/// the window stops just below it. (Regtest has no founder payment, so
/// its miner's share is 80 %; 75 % stays the conservative bound — it can
/// only cost a "likely" label, never mislabel a mining output as a
/// smartnode one.)
pub const MINER_SHARE_PERCENT: u64 = 75;

/// Classify one coinbase output (spec §1.4-1.5, F4).
///
/// The output pays `script` for `amount` satoshi in the block at
/// `height`, against the caller's `nodes`:
///
/// 1. the script in force at `height` (see [`Node::payout_scripts_at`])
///    equals an owner or operator payout script of exactly one node →
///    [`RewardKind::Smartnode`] with [`NodeMatch::Exact`]; shared by
///    several nodes → [`NodeMatch::OneOf`];
/// 2. no known node, but the amount sits in the window `lower <= amount <
///    upper`, where `lower = smartnode_share(block_subsidy(params,
///    height))` (the 20 % share — "at least", because special-tx fees
///    raise the real payment) and `upper = block_subsidy *
///    MINER_SHARE_PERCENT / 100` → [`RewardKind::SmartnodeLikely`];
/// 3. otherwise → [`RewardKind::Mining`].
///
/// `amount` is untrusted coinbase data: it only ever enters a comparison,
/// never an arithmetic operation, so no input can panic or overflow.
#[must_use]
pub fn classify_reward(
    params: &Params,
    script: &[u8],
    amount: u64,
    height: u32,
    nodes: &NodeSet,
) -> RewardKind {
    let mut match_count: u32 = 0;
    let mut first: Option<Hash256> = None;
    for node in &nodes.nodes {
        let Some((owner, operator)) = node.payout_scripts_at(height) else {
            continue; // not registered (yet) at this height: no script
        };
        if owner == script || operator.is_some_and(|op| op == script) {
            match_count += 1;
            if first.is_none() {
                first = Some(node.pro_tx_hash);
            }
        }
    }
    if let (Some(hash), 1) = (first, match_count) {
        return RewardKind::Smartnode {
            node: NodeMatch::Exact(hash),
        };
    }
    if match_count >= 2 {
        return RewardKind::Smartnode {
            node: NodeMatch::OneOf(match_count),
        };
    }
    let subsidy = block_subsidy(params, height);
    let lower = smartnode_share(subsidy);
    let upper = subsidy.saturating_mul(MINER_SHARE_PERCENT) / 100;
    if amount >= lower && amount < upper {
        RewardKind::SmartnodeLikely
    } else {
        RewardKind::Mining
    }
}

/// Core `GetBlockSubsidy` (`validation.cpp:1105-1143`) evaluated at
/// `nPrevHeight = prev`, in satoshi. Phase by phase, exactly Core's
/// integer values (all `prev - base` terms are non-negative by the
/// branch guards, and no subtraction reaches below zero in its phase —
/// the worst case lands on 5 RTM, see the unit tests).
fn prev_height_subsidy(prev: u64) -> u64 {
    if prev < 720 {
        // :1114-1115 — TESTNET would be 20000; mainnet and regtest are 4.
        return 4 * COIN;
    }
    let rtm: u64 = if prev <= 553_531 {
        5000 // the default nSubsidy (:1110)
    } else if prev < 2_105_657 {
        5000 - ((prev - 553_532) / OWLINGS * 10 + 10) // :1116-1119
    } else if prev < 5_273_695 {
        5000 - ((prev - 2_105_657) / OWLINGS * 20 + 750) // :1120-1123
    } else if prev < 7_378_633 {
        5000 - ((prev - 5_273_695) / OWLINGS * 10 + 3_720) // :1124-1127
    } else if prev < 8_399_209 {
        5000 - ((prev - 7_378_633) / OWLINGS * 5 + 4_705) // :1128-1131
    } else if prev < 14_735_285 {
        55 // :1132-1133
    } else if prev < 15_798_385 {
        5000 - ((prev - 14_735_285) / OWLINGS + 4946) // :1134-1137
    } else if prev < 25_844_304 {
        5 // :1138-1139
    } else {
        return 100_000; // :1140-1141 — 0.001 RTM * COIN
    };
    rtm * COIN
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const MAIN: Params = Params::MAINNET;
    const RT: Params = Params::REGTEST;

    /// A coinbase output at a 5000-RTM-subsidy height: 20 % = 100e9 sat,
    /// 75 % = 375e9 sat.
    const H5K: u32 = 1_000;

    fn script(tag: u8) -> Vec<u8> {
        // P2PKH-shaped but the exact bytes don't matter: one byte of tag.
        let mut s = vec![0x76, 0xa9, 0x14];
        s.extend(std::iter::repeat_n(tag, 20));
        s.push(0x88);
        s
    }

    fn node(hash_seed: &[u8], history: Vec<(u32, Vec<u8>, Option<Vec<u8>>)>) -> Node {
        Node {
            pro_tx_hash: Hash256::of(hash_seed),
            payout_history: history,
        }
    }

    // ------------------------------------------------------------------
    // block_subsidy
    // ------------------------------------------------------------------

    #[test]
    fn subsidy_matches_cores_unit_test_vectors() {
        // Vectors from Core's own unit test, `src/test/subsidy_tests.cpp`
        // @458a069 (`block_subsidy_test`), mainnet. Each entry is
        // (height, expected satoshi): the test's `nPrevHeight` + 1, since
        // Core evaluates `GetBlockSubsidy(nPrevHeight)` for the block
        // above it.
        let vectors: [(u32, u64); 8] = [
            (4_250, 500_000_000_000),     // prev 4249
            (553_536, 499_000_000_000),   // prev 553535 — first owlings step
            (2_105_681, 425_000_000_000), // prev 2105680
            (5_273_699, 128_000_000_000), // prev 5273698
            (7_378_636, 29_500_000_000),  // prev 7378635
            (8_399_220, 5_500_000_000),   // prev 8399219 — flat 55 RTM
            (14_735_289, 5_400_000_000),  // prev 14735288
            (15_798_387, 500_000_000),    // prev 15798386 — flat 5 RTM
        ];
        for (height, expect) in vectors {
            assert_eq!(
                block_subsidy(&MAIN, height),
                expect,
                "mainnet subsidy at {height}"
            );
        }
    }

    #[test]
    fn subsidy_at_schedule_boundaries_mainnet_computed() {
        // Mainnet values COMPUTED from the same formula (labelled
        // "computed": Core's unit test does not cover these heights),
        // at every change of the schedule.
        let computed: [(u32, u64); 19] = [
            (0, 500_000_000_000),         // genesis literal
            (1, 400_000_000),             // prev 0 < 720 -> 4 RTM
            (719, 400_000_000),           // prev 718 < 720 -> 4 RTM
            (720, 400_000_000),           // prev 719 < 720 -> 4 RTM (last)
            (721, 500_000_000_000),       // prev 720 -> first 5000 RTM block
            (553_532, 500_000_000_000),   // prev 553531 -> last 5000 RTM
            (553_533, 499_000_000_000),   // prev 553532 -> 5000-(0*10+10)
            (2_105_657, 427_000_000_000), // prev 2105656 -> phase end 4270
            (2_105_658, 425_000_000_000), // prev 2105657 -> 5000-750
            (5_273_695, 129_000_000_000), // prev 5273694 -> phase end 1290
            (5_273_696, 128_000_000_000), // prev 5273695 -> 5000-3720
            (7_378_633, 30_000_000_000),  // prev 7378632 -> phase end 300
            (7_378_634, 29_500_000_000),  // prev 7378633 -> 5000-4705
            (8_399_209, 6_000_000_000),   // prev 8399208 -> phase end 60
            (8_399_210, 5_500_000_000),   // prev 8399209 -> flat 55
            (14_735_285, 5_500_000_000),  // prev 14735284 -> last 55
            (14_735_286, 5_400_000_000),  // prev 14735285 -> 5000-4946
            (15_798_385, 500_000_000),    // prev 15798384 -> ramp lands on 5
            (25_844_305, 100_000),        // prev 25844304 -> 0.001 RTM
        ];
        for (height, expect) in computed {
            assert_eq!(
                block_subsidy(&MAIN, height),
                expect,
                "mainnet subsidy at {height}"
            );
        }
    }

    #[test]
    fn subsidy_regtest_shares_the_mainnet_curve() {
        // Regtest runs the SAME curve as mainnet: Core's one network
        // check (validation.cpp:1114-1115) special-cases TESTNET (20000
        // RTM) only; "regtest" falls through to 4. Values COMPUTED from
        // the formula, labelled as such.
        assert_eq!(block_subsidy(&RT, 1), 400_000_000); // < 720 -> 4 RTM
        assert_eq!(block_subsidy(&RT, 720), 400_000_000);
        assert_eq!(block_subsidy(&RT, 721), 500_000_000_000);
        // same values as mainnet's unit-test vectors:
        assert_eq!(block_subsidy(&RT, 4_250), 500_000_000_000);
        assert_eq!(block_subsidy(&RT, 553_536), 499_000_000_000);
        assert_eq!(block_subsidy(&RT, 15_798_387), 500_000_000);
        assert_eq!(block_subsidy(&RT, 25_844_305), 100_000);
        // genesis literal on regtest too (chainparams.cpp:738):
        assert_eq!(block_subsidy(&RT, 0), 500_000_000_000);
    }

    // ------------------------------------------------------------------
    // smartnode_share
    // ------------------------------------------------------------------

    #[test]
    fn share_is_20_percent_with_cores_truncation() {
        // (subsidy satoshi, expected share) — Core's `blockValue * 20 /
        // 100` with integer division (validation.cpp:1153).
        let cases: [(u64, u64); 6] = [
            (500_000_000_000, 100_000_000_000),
            (499_000_000_000, 99_800_000_000),
            (5_500_000_000, 1_100_000_000),
            (500_000_000, 100_000_000),
            (100_000, 20_000),         // tail phase
            (123_456_789, 24_691_357), // not divisible: truncated
        ];
        for (subsidy, expect) in cases {
            assert_eq!(smartnode_share(subsidy), expect, "share of {subsidy}");
        }
        assert_eq!(smartnode_share(0), 0);
        // unbounded input saturates instead of panicking:
        assert_eq!(smartnode_share(u64::MAX), u64::MAX / 100);
    }

    // ------------------------------------------------------------------
    // classify_reward
    // ------------------------------------------------------------------

    #[test]
    fn classify_exact_when_one_node_pays_the_script() {
        let a = node(b"node-a", vec![(100, script(1), None)]);
        let set = NodeSet { nodes: vec![a] };
        let s = script(1);
        assert_eq!(
            classify_reward(&MAIN, &s, 0, H5K, &set),
            RewardKind::Smartnode {
                node: NodeMatch::Exact(set.nodes[0].pro_tx_hash)
            }
        );
        // the amount is irrelevant once the script matches — a 0-sat
        // output to a known payout script is still a smartnode reward
        // (a wrong tag is a wrong label only, never money).
    }

    #[test]
    fn classify_operator_payout_output_is_the_same_node() {
        // Core splits the payment into owner + operator outputs when the
        // node has an operator reward (smartnode-payments.cpp:309-322);
        // both outputs tag to the same node.
        let n = node(b"node-op", vec![(100, script(1), Some(script(2)))]);
        let h = n.pro_tx_hash;
        let set = NodeSet { nodes: vec![n] };
        for s in [script(1), script(2)] {
            assert_eq!(
                classify_reward(&MAIN, &s, 0, H5K, &set),
                RewardKind::Smartnode {
                    node: NodeMatch::Exact(h)
                },
                "operator payout split output {s:?}"
            );
        }
    }

    #[test]
    fn classify_two_nodes_on_one_script_is_one_of() {
        let a = node(b"node-a", vec![(100, script(7), None)]);
        let b = node(b"node-b", vec![(100, script(7), None)]);
        let c = node(b"node-c", vec![(100, script(7), None)]);
        let set = NodeSet {
            nodes: vec![a.clone(), b.clone()],
        };
        assert_eq!(
            classify_reward(&MAIN, &script(7), 0, H5K, &set),
            RewardKind::Smartnode {
                node: NodeMatch::OneOf(2)
            }
        );
        // a third node on the same address raises the count:
        let set3 = NodeSet {
            nodes: vec![a, b, c],
        };
        assert_eq!(
            classify_reward(&MAIN, &script(7), 0, H5K, &set3),
            RewardKind::Smartnode {
                node: NodeMatch::OneOf(3)
            }
        );
    }

    #[test]
    fn classify_history_edges() {
        // one node, two payout scripts: X from 100, Y from 200.
        let n = node(
            b"node-hist",
            vec![(100, script(1), None), (200, script(2), None)],
        );
        let h = n.pro_tx_hash;
        let set = NodeSet { nodes: vec![n] };
        let x = script(1);
        let y = script(2);

        // before the first entry: not registered yet, no match.
        assert_eq!(classify_reward(&MAIN, &x, 0, 99, &set), RewardKind::Mining);
        // in force: matches at 100 and at 199.
        assert_eq!(
            classify_reward(&MAIN, &x, 0, 100, &set),
            RewardKind::Smartnode {
                node: NodeMatch::Exact(h)
            }
        );
        assert_eq!(
            classify_reward(&MAIN, &x, 0, 199, &set),
            RewardKind::Smartnode {
                node: NodeMatch::Exact(h)
            }
        );
        // exactly at the change: the NEW script counts, never the old one.
        assert_eq!(
            classify_reward(&MAIN, &y, 0, 200, &set),
            RewardKind::Smartnode {
                node: NodeMatch::Exact(h)
            }
        );
        assert_eq!(classify_reward(&MAIN, &x, 0, 200, &set), RewardKind::Mining);
        // after the change, at a height the subsidy table covers:
        assert_eq!(classify_reward(&MAIN, &x, 0, 300, &set), RewardKind::Mining);
    }

    #[test]
    fn classify_history_edge_switches_the_matcher() {
        // two nodes start on one script; A changes to another at 50.
        // Before 50 the shared script is OneOf(2); from 50 on only B is
        // on it -> Exact(B).
        let a = node(
            b"node-a",
            vec![(10, script(7), None), (50, script(8), None)],
        );
        let b = node(b"node-b", vec![(10, script(7), None)]);
        let set = NodeSet {
            nodes: vec![a.clone(), b.clone()],
        };
        assert_eq!(
            classify_reward(&MAIN, &script(7), 0, 40, &set),
            RewardKind::Smartnode {
                node: NodeMatch::OneOf(2)
            }
        );
        assert_eq!(
            classify_reward(&MAIN, &script(7), 0, 50, &set),
            RewardKind::Smartnode {
                node: NodeMatch::Exact(b.pro_tx_hash)
            }
        );
    }

    #[test]
    fn classify_zero_and_dust_amounts_are_mining() {
        let set = NodeSet::default();
        assert_eq!(
            classify_reward(&MAIN, &script(9), 0, H5K, &set),
            RewardKind::Mining
        );
        assert_eq!(
            classify_reward(&MAIN, &script(9), 1, H5K, &set),
            RewardKind::Mining
        );
        assert_eq!(
            classify_reward(&MAIN, &script(9), 10_000, H5K, &set),
            RewardKind::Mining
        );
    }

    #[test]
    fn classify_miners_own_output_is_mining() {
        // At H5K the subsidy is 5000 RTM; the miner keeps 100 - 20 - 5 =
        // 75 % (plus fees and the tail of any split). Amounts at or above
        // the 75 % bound are the miner's own output, never a smartnode
        // reward.
        let set = NodeSet::default();
        for amount in [
            375_000_000_000, // exactly 75 %
            380_000_000_000, // 76 %
            500_000_000_000, // 100 % of the subsidy
            600_000_000_000, // subsidy + fees, a real miner output
        ] {
            assert_eq!(
                classify_reward(&MAIN, &script(9), amount, H5K, &set),
                RewardKind::Mining,
                "amount {amount}"
            );
        }
    }

    #[test]
    fn classify_likely_window() {
        // 20 % <= amount < 75 % of the 5000-RTM subsidy at H5K.
        let set = NodeSet::default();
        assert_eq!(
            classify_reward(&MAIN, &script(9), 100_000_000_000, H5K, &set),
            RewardKind::SmartnodeLikely,
            "exactly 20 %"
        );
        assert_eq!(
            classify_reward(&MAIN, &script(9), 99_999_999_999, H5K, &set),
            RewardKind::Mining,
            "just under 20 %"
        );
        assert_eq!(
            classify_reward(&MAIN, &script(9), 250_000_000_000, H5K, &set),
            RewardKind::SmartnodeLikely,
            "50 %"
        );
        assert_eq!(
            classify_reward(&MAIN, &script(9), 374_999_999_999, H5K, &set),
            RewardKind::SmartnodeLikely,
            "just under 75 %"
        );
    }

    #[test]
    fn classify_special_tx_fees_raise_the_payment_above_20_percent() {
        // special-tx fees add 20 % of the fees ON TOP of the subsidy share
        // (validation.cpp:1152), so a real payment is at least — often
        // more than — 20 % of the subsidy. The lower bound must be "at
        // least", never "equal": 21 % is still a smartnode-like amount.
        let set = NodeSet::default();
        assert_eq!(
            classify_reward(&MAIN, &script(9), 105_000_000_000, H5K, &set),
            RewardKind::SmartnodeLikely,
            "21 %"
        );
        assert_eq!(
            classify_reward(&MAIN, &script(9), 300_000_000_000, H5K, &set),
            RewardKind::SmartnodeLikely,
            "60 %"
        );
    }

    #[test]
    fn classify_empty_node_set_uses_the_amount_hint() {
        let set = NodeSet::default();
        assert_eq!(
            classify_reward(&MAIN, &script(9), 100_000_000_000, H5K, &set),
            RewardKind::SmartnodeLikely
        );
        assert_eq!(
            classify_reward(&MAIN, &script(9), 10_000_000_000, H5K, &set),
            RewardKind::Mining
        );
    }

    #[test]
    fn classify_no_panic_on_absurd_amount() {
        // A coinbase value is untrusted; u64::MAX must classify as
        // Mining (at or above the miner's own share), not overflow.
        let set = NodeSet::default();
        assert_eq!(
            classify_reward(&MAIN, &script(9), u64::MAX, H5K, &set),
            RewardKind::Mining
        );
    }
}
