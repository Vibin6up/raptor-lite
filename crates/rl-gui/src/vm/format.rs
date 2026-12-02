//! Home screen formatting (P5-B1-1 decisions 1, 2 and 4): RTM amounts, signed
//! nets, fiat lines, heights, sync percents and relative times.
//!
//! Pure functions, unit-tested in `tests/format.rs` (decision 4: 0, 1 sat,
//! 1 RTM, 21 M RTM, negative nets, percent rounding, height grouping). No
//! state, no I/O — the view-models (src/vm/home.rs) call them and write the
//! strings to the `Home` global (ui/screens/home.slint).

use rl_core::api::{
    COINBASE_CONFIRMATIONS, FINALITY_DEPTH, FiatPrice, FutureLock, IssueKind, PeerSummary,
    SyncPhase, SyncProgress, TxStatus, TxSummary,
};

use crate::{BadgeStatus, StatusTone};

/// Satoshis per whole RTM (8 decimals, PLAN §6.1): `rl_core::amount::COIN`.
pub const SATS_PER_RTM: u64 = rl_core::amount::COIN;

/// Core's finality depth — six confirmations (PLAN §5.13 / §6.3; re-export of
/// `rl_core::api::FINALITY_DEPTH`). "Confirmed" means six blocks (or one block
/// for an InstantSend-locked payment), so this is the number in "n/6".
pub const FINAL_DEPTH: u64 = FINALITY_DEPTH;

/// The status word + badge the user reads (P6-BADGE-2 item 1). The ledger's
/// internal states (Pending/Instant/Final) are gone from what the user sees:
/// they read "Unconfirmed n/6" until six blocks, then "Confirmed"; an
/// InstantSend-locked payment carries a lock icon and is "Confirmed" from its
/// first block. `Unverified` / `Conflicted` / `Dropped` keep their words.
#[derive(Clone, Debug, PartialEq)]
pub struct StatusBadge {
    /// The KitBadge colour variant (`badge-status`).
    pub badge: BadgeStatus,
    /// The full badge text ("Unconfirmed 0/6", "Unconfirmed 3/6", "Confirmed",
    /// "Unverified", "Conflicted", "Dropped"); empty → the status word.
    pub label: String,
    /// A verified InstantSend lock: show the lock icon beside the badge.
    pub instant_locked: bool,
}

/// The ONE status → user-word mapping (P6-BADGE-2 item 1), shared by the
/// Activity, Home and tx-detail view models. `tip` is the last seen tip height
/// (the confirmation-count reference); when it is unknown for a mined row the
/// count cannot be computed, so the row reads "Unconfirmed" with no count.
/// `coinbase` (P6-X170, the owner, 12-02): the row is a coinbase (a mining or
/// smartnode reward, an operator fee; the row's reward tag): it can be spent
/// after [`COINBASE_CONFIRMATIONS`] (101), the Maturing balance's rule, so it
/// reads "Unconfirmed n/101" until then and only then "Confirmed" (no
/// ChainLock or InstantSend shortcut).
#[must_use]
pub fn status_badge(
    status: TxStatus,
    height: Option<u32>,
    tip: Option<u32>,
    instant_locked: bool,
    coinbase: bool,
) -> StatusBadge {
    // An InstantSend-locked payment: the ledger's `instant_locked` fact, or the
    // ledger's `Instant` state (IS-locked while unmined) — the two agree, so
    // either signals the lock.
    let locked = instant_locked || status == TxStatus::Instant;
    // The contract-change states keep their words untouched (item 1).
    match status {
        TxStatus::Unverified => {
            return StatusBadge {
                badge: BadgeStatus::Unverified,
                label: String::new(),
                instant_locked: false,
            };
        }
        TxStatus::Conflicted => {
            return StatusBadge {
                badge: BadgeStatus::Conflicted,
                label: String::new(),
                instant_locked: false,
            };
        }
        TxStatus::Dropped => {
            return StatusBadge {
                badge: BadgeStatus::Dropped,
                label: String::new(),
                instant_locked: false,
            };
        }
        // Unconfirmed / Instant / Confirmed / Final → "Unconfirmed n/6" or "Confirmed".
        _ => {}
    }
    let confs: Option<u64> = match (height, tip) {
        (Some(h), Some(t)) if t >= h => Some((t - h + 1) as u64),
        _ => None,
    };
    let in_block = height.is_some();
    // "Confirmed": six or more confirmations, the ledger's Final (ChainLock),
    // or an InstantSend-locked payment once it is in a block.
    // P6-X170: a coinbase counts to 101 and nothing shortens it.
    let need = if coinbase {
        COINBASE_CONFIRMATIONS
    } else {
        FINAL_DEPTH
    };
    let confirmed = if coinbase {
        confs.is_some_and(|c| c >= need)
    } else {
        status == TxStatus::Final || confs.is_some_and(|c| c >= FINAL_DEPTH) || (locked && in_block)
    };
    if confirmed {
        return StatusBadge {
            badge: BadgeStatus::Confirmed,
            // The VM owns the word (the badge renders the label, falling back
            // to the status word only when it is empty).
            label: crate::i18n::tr("Confirmed").into_owned(),
            instant_locked: locked,
        };
    }
    // Not yet confirmed: "0/6" while unmined, "n/6" while mined under six, or
    // just "Unconfirmed" when the count cannot be computed (no tip yet).
    let label = match (in_block, confs) {
        (false, _) => crate::i18n::tr_args("Unconfirmed 0/{}", &[&need.to_string()]),
        (true, Some(c)) => {
            crate::i18n::tr_args("Unconfirmed {}/{}", &[&c.to_string(), &need.to_string()])
        }
        (true, None) => crate::i18n::tr("Unconfirmed").into_owned(),
    };
    StatusBadge {
        badge: BadgeStatus::Pending,
        label,
        instant_locked: locked,
    }
}

/// Thousands-separate a non-negative integer: `1458817` → `"1,458,817"`
/// (P6-V30: the one copy in `rl_core::amount`).
pub use rl_core::amount::group_digits;

/// Format whole satoshi as an RTM amount (decision 1): 8 decimals, trailing
/// zeros trimmed, thousands separators.
///
/// Returns `(large, unit)` so the screen can show the number big and the unit
/// small (the KitAmountText shape): `0` → `("0", "RTM")`, `1` sat →
/// `("0.00000001", "RTM")`, `1` RTM → `("1", "RTM")`, 21 M RTM →
/// `("21,000,000", "RTM")`.
#[must_use]
pub fn rtm_amount(sats: u64) -> (String, &'static str) {
    (rl_core::amount::format_grouped(sats), "RTM")
}

/// The one-string form of [`rtm_amount`] (`"12.5 RTM"`): the small balance
/// rows and the activity trailing show amount + unit as one text.
#[must_use]
pub fn amount_string(sats: u64) -> String {
    let (large, small) = rtm_amount(sats);
    debug_assert_eq!(small, "RTM");
    crate::i18n::tr_args("{} RTM", &[large.as_str()])
}

/// The signed net for an activity row (decision 3): `+1.5 RTM` received,
/// `-0.4 RTM` spent, `0 RTM` neutral.
#[must_use]
pub fn net_amount(net_sats: i64) -> String {
    let body = amount_string(net_sats.unsigned_abs());
    if net_sats > 0 {
        format!("+{body}")
    } else if net_sats < 0 {
        format!("-{body}")
    } else {
        body
    }
}

// ── P6-X37 (the owner, 11-26): RTM decimal places, display only ─────────────
//
// Settings > Decimal places picks how many decimals the amounts you BROWSE
// show: Home's balances, Recent activity, Activity, the Futures list, the
// address list's totals and the consolidation summary. 0 to 8, default 2;
// cut toward zero, so a balance is never overstated; always exactly that
// many digits, so a column of amounts lines up; a non-zero amount that would
// show as zero reads "< 0.01 RTM" (never 0). What you confirm stays exact:
// review sheets, fees, the tx detail, the amount box, the send toasts, the
// CSV and rl-cli keep [`amount_string`] / `send::amount_display`.

/// The decimals a browsed amount shows by default (P6-X37): 2.
pub const DEFAULT_RTM_DECIMALS: u8 = 2;

/// The most decimals: 8, the exact amount.
pub const MAX_RTM_DECIMALS: u8 = rl_core::amount::DECIMALS;

/// The decimals in force (the settings VM writes them from `gui.toml` and
/// from each Settings change; every browsed amount reads them).
static RTM_DECIMALS: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(DEFAULT_RTM_DECIMALS);

/// `n` when it is 0..=8, else the default 2 (a `gui.toml` value out of
/// range, or a choice the screen should never send).
#[must_use]
pub fn valid_rtm_decimals(n: i64) -> u8 {
    u8::try_from(n)
        .ok()
        .filter(|d| *d <= MAX_RTM_DECIMALS)
        .unwrap_or(DEFAULT_RTM_DECIMALS)
}

/// The decimals browsed amounts show now.
#[must_use]
pub fn rtm_decimals() -> u8 {
    RTM_DECIMALS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set the decimals browsed amounts show (out of range = the default).
pub fn set_rtm_decimals(places: u8) {
    RTM_DECIMALS.store(
        valid_rtm_decimals(i64::from(places)),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Back to the default 2 (the app VM's start, so each UI test starts
/// clean).
pub fn reset_rtm_decimals() {
    set_rtm_decimals(DEFAULT_RTM_DECIMALS);
}

/// A browsed amount's number at `places` decimals, no unit: thousands
/// grouped, the fraction cut (never rounded up) to exactly `places` digits
/// (`912.00`, not `912`), and no dot at 0. A non-zero amount that would
/// show as zero is `"< 0.01"` (`"< 1"` at 0, `"< 0.0001"` at 4).
#[must_use]
pub fn browse_number_with(sats: u64, places: u8) -> String {
    let places = valid_rtm_decimals(i64::from(places));
    let whole = sats / SATS_PER_RTM;
    let kept = (sats % SATS_PER_RTM) / 10u64.pow(u32::from(MAX_RTM_DECIMALS - places));
    if sats > 0 && whole == 0 && kept == 0 {
        // The smallest step this many decimals can show.
        return match places {
            0 => "< 1".to_owned(),
            p => format!("< 0.{}1", "0".repeat(usize::from(p) - 1)),
        };
    }
    let mut out = group_digits(whole);
    if places > 0 {
        out.push_str(&format!(".{kept:0width$}", width = usize::from(places)));
    }
    out
}

/// [`browse_number_with`] plus the unit: `"1,234.56 RTM"`, `"< 0.01 RTM"`.
#[must_use]
pub fn browse_amount_with(sats: u64, places: u8) -> String {
    format!("{} RTM", browse_number_with(sats, places))
}

/// A browsed signed net (an activity row): [`browse_amount_with`] on the
/// magnitude, with [`net_amount`]'s sign in front — `"+1.50 RTM"`,
/// `"-0.40 RTM"`, `"0.00 RTM"`; a tiny one is `"+< 0.01 RTM"` /
/// `"-< 0.01 RTM"` (the sign first, so the row's colour still reads it).
#[must_use]
pub fn browse_net_with(net_sats: i64, places: u8) -> String {
    let body = browse_amount_with(net_sats.unsigned_abs(), places);
    match net_sats.signum() {
        1 => format!("+{body}"),
        -1 => format!("-{body}"),
        _ => body,
    }
}

/// [`browse_number_with`] at the decimals in force.
#[must_use]
pub fn browse_number(sats: u64) -> String {
    browse_number_with(sats, rtm_decimals())
}

/// [`browse_amount_with`] at the decimals in force: **the one call** for an
/// RTM amount you browse (Home's four balances, Maturing included, the
/// Futures list and Receive's address totals). The consolidation summary
/// shows only its fee, which stays exact (P6-X44).
#[must_use]
pub fn browse_amount(sats: u64) -> String {
    browse_amount_with(sats, rtm_decimals())
}

/// [`browse_net_with`] at the decimals in force (Recent activity, Activity).
#[must_use]
pub fn browse_net(net_sats: i64) -> String {
    browse_net_with(net_sats, rtm_decimals())
}

/// The amount Settings > Decimal places shows as its live example:
/// 1,234.56789012 RTM.
pub const DECIMALS_EXAMPLE_SATS: u64 = 123_456_789_012;

/// The live example under the Decimal places chips: `"Amounts always rounded down:
/// 1,234.56789012 RTM shows as 1,234.56 RTM."`; at 8 the amount in full.
#[must_use]
pub fn decimals_example(places: u8) -> String {
    let exact = amount_string(DECIMALS_EXAMPLE_SATS);
    if valid_rtm_decimals(i64::from(places)) == MAX_RTM_DECIMALS {
        crate::i18n::tr_args("Amounts show in full: {}.", &[exact.as_str()])
    } else {
        crate::i18n::tr_args(
            "Amounts always rounded down: {} shows as {}.",
            &[
                exact.as_str(),
                browse_amount_with(DECIMALS_EXAMPLE_SATS, places).as_str(),
            ],
        )
    }
}

/// The sync percent (decision 2): `height` over `target`, rounded half-up
/// (`62.5 %` → `63`). With no known target (`target == 0`) the pill cannot
/// be a percentage: `100` once any height is known, else `0`.
#[must_use]
pub fn sync_percent(height: u32, target: u32) -> u8 {
    if target == 0 {
        // No known target: not a real percentage — full once any height is
        // known, else empty (the pill still shows "Syncing 100 %" / "0 %").
        return if height > 0 { 100 } else { 0 };
    }
    let h = u64::from(height);
    let t = u64::from(target);
    // Tenths of a percent, rounded half-up: `(x + 5) / 10` where x = h*1000/t.
    let tenths = h * 1000 / t;
    let pct = (tenths + 5) / 10;
    u8::try_from(pct.min(100)).unwrap_or(100)
}

/// The sync pill's text and dot state (decision 2): `"Synced · #1,458,817"`
/// ONLY in `SteadyState` (the dot turns `success`); every other phase shows
/// `"Syncing 62 %"` (the dot stays `instant`).
///
/// Fable 016 (D3): while a scan start sits below the header store's base
/// (`uncovered_below` set) NOTHING reports synced — even a `SteadyState`
/// phase left over from an earlier startup — and the pill shows the
/// one-line incomplete message (same wording as the CLI line).
#[must_use]
pub fn sync_text(
    phase: SyncPhase,
    height: u32,
    target: u32,
    uncovered_below: Option<u64>,
    percent: Option<u8>,
) -> (String, bool) {
    if let Some(base) = uncovered_below {
        // One line, the CLI's exact wording — the history below `base`
        // has not been scanned yet, so the wallet is not synced.
        return (
            crate::i18n::tr_args(
                "incomplete: history below {} not scanned yet",
                &[&base.to_string()],
            ),
            true,
        );
    }
    match phase {
        SyncPhase::SteadyState => (
            crate::i18n::tr_args("Synced · #{}", &[group_digits(u64::from(height)).as_str()]),
            false,
        ),
        SyncPhase::Idle | SyncPhase::Headers | SyncPhase::Scanning => {
            // P6-X110: the sync bar's number (the restore screen's weighted
            // total); `None` between rounds: the plain height / target.
            let pct = percent.unwrap_or_else(|| sync_percent(height, target));
            (
                crate::i18n::tr_args("Syncing {} %", &[&u64::from(pct).to_string()]),
                true,
            )
        }
    }
}

/// The sync pill's REAL state (Fable 020 item 4): `(text, dot, detail)` —
/// the pill shows what the wallet's sync is actually doing, not just its
/// phase:
///
/// - `scan_paused` (a scan stopped by the cancel token — P5-FX-004a: a
///   paused scan exits to `SteadyState`, so the plain phase text would read
///   "Synced" for a paused wallet): `"Scan paused"`, dot idle; an
///   `uncovered_below` fact, if also set, rides in the detail line so it is
///   not hidden.
/// - a phase failing on a backoff (`next_retry_secs` set, P5-FX-017c):
///   `"Retrying in N s"`, dot instant, `last_error` in user words in the
///   detail line ([`sync_error_detail`], P6-X59 — never the raw text).
/// - `uncovered_below` set (Fable 016 D3): the one-line incomplete message
///   — nothing reports synced while it is set.
/// - otherwise the phase text from [`sync_text`] (`"Synced · #h"` /
///   `"Syncing 62 %"`, the real percentage from height / target).
///
/// P6-F014b (finding 014 item 5): `step` is the runtime's honest step
/// (read from `rl_core::spv::spv_sync_step`) — while the hidden
/// catch-up or the withheld-resolution full-block fetch runs, the pill
/// shows WHAT IS HAPPENING (`"Reading 2,638 blocks for futures and assets"`,
/// `"Checking 1,720 withheld transactions"`) instead of a
/// finished-looking percentage (`"Syncing 100 %"` while the blocks are
/// still being fetched). It beats the plain phase text but never the
/// paused / retry states (no work runs in those).
///
/// P6-M15 (the owner, 11-21, FINDINGS.md M15): `steady_seen` = the wallet has
/// reached a settled steady state this session (`HomeVm` latches it). From
/// then on a [`routine_round`] — the per-block check at the tip — keeps the
/// pill green on `"Synced · #h"` (the height moving as blocks land): no
/// step and no percentage, so a new block every ~2 minutes never flips it
/// to a purple "Syncing 100 %". "Syncing n %" (or the step) is only for a
/// wallet that is really behind, or has not settled yet this session. Two
/// states only — no third word (decided with the owner). Pause and retry
/// still win; an uncovered range is never a routine round.
#[must_use]
#[allow(clippy::too_many_arguments)] // P6-F014b step (8th), P6-M15 latch (9th), P6-X110 percent (10th)
pub fn sync_pill(
    phase: SyncPhase,
    height: u32,
    target: u32,
    uncovered_below: Option<u64>,
    last_error: Option<&str>,
    next_retry_secs: Option<u64>,
    scan_paused: bool,
    step: Option<&str>,
    steady_seen: bool,
    percent: Option<u8>,
) -> (String, bool, String) {
    if scan_paused {
        // Paused wins: nothing is progressing — a retry countdown cannot
        // elapse while the scan is stopped, and an uncovered range stays
        // uncovered for exactly that reason. The incomplete fact (if any)
        // is kept in the detail line.
        let detail = uncovered_below
            .map(|base| {
                crate::i18n::tr_args(
                    "incomplete: history below {} not scanned yet",
                    &[&base.to_string()],
                )
            })
            .unwrap_or_default();
        return (crate::i18n::tr("Scan paused").into_owned(), false, detail);
    }
    if let Some(secs) = next_retry_secs {
        // A failing phase is backing off: the countdown beats the plain
        // percentage, and the error rides the detail line in user words.
        return (
            crate::i18n::tr_args("Retrying in {} s", &[&secs.to_string()]),
            true,
            last_error.map(sync_error_detail).unwrap_or_default(),
        );
    }
    if steady_seen && routine_round(phase, height, target, uncovered_below, last_error) {
        // P6-M15: a routine round at the tip — still synced.
        return (
            crate::i18n::tr_args("Synced · #{}", &[group_digits(u64::from(height)).as_str()]),
            false,
            String::new(),
        );
    }
    if let Some(step) = step {
        // Work is running: name it (the leading letter capitalized —
        // the slot's wording is sentence-style for the CLI line).
        let text = super::sync_bar::capitalize_first(&crate::i18n::tr_dyn(step));
        return (text, true, String::new());
    }
    let (text, syncing) = sync_text(phase, height, target, uncovered_below, percent);
    (text, syncing, String::new())
}

/// P6-X59 (rc.1 polish item 1): the backoff's detail line in user words.
/// Core's `last_error` is a diagnostic — the failing phase and the error
/// chain (rc.1 showed "headers: spv phase \`headers\` failed: no peer
/// completed a handshake"; the finality retry's is "finality (sml): …") —
/// so the pill never shows it; the
/// raw text goes to the log only (`HomeVm::apply_flush`). Each kind maps to
/// existing wording:
///
/// - no peer to sync from (a handshake, dial or endpoint failure — the
///   offline wallet): `"No peers connected"`, the peers pill's sentence;
/// - anything else: no detail — `"Retrying in N s"` alone says it.
#[must_use]
pub fn sync_error_detail(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if ["peer", "handshake", "endpoint", "connect"]
        .iter()
        .any(|kind| lower.contains(kind))
    {
        crate::i18n::tr("No peers connected").into_owned()
    } else {
        String::new()
    }
}

/// P6-M15: how many blocks the scanned height may trail the best known
/// target in a [`routine_round`] — one block lands every ~2 minutes, and a
/// second may arrive while the round for the first is still running.
pub const ROUTINE_ROUND_BLOCKS: u32 = 2;

/// P6-M15: a round the wallet runs at the tip, not a catch-up — any phase
/// but `Idle`, the scanned height at most [`ROUTINE_ROUND_BLOCKS`] behind
/// the target, no failing phase and no uncovered range. ([`sync_pill`]
/// checks pause and retry before it; `HomeVm` latches the first settled
/// steady state that makes these rounds count.)
#[must_use]
pub fn routine_round(
    phase: SyncPhase,
    height: u32,
    target: u32,
    uncovered_below: Option<u64>,
    last_error: Option<&str>,
) -> bool {
    phase != SyncPhase::Idle
        && target.saturating_sub(height) <= ROUTINE_ROUND_BLOCKS
        && uncovered_below.is_none()
        && last_error.is_none()
}

/// Home's optional peers pill (P6-V15, finding 024): `(text, tone, label)`.
///
/// - `None` (no peer report yet, the wallet is starting): `"Connecting…"` in
///   the `off` tone — never a red "0 peers" before the first pass.
/// - 0 connected: `"No peers"`, `off` (the pill greys its text too).
/// - Otherwise [`peers_text`], `"8/8 Peers - 5 Subnets"`. The tone comes from
///   the share of the limit, so a different `peer_limit` still colours
///   sensibly: ≥ 75 % `good`, ≥ 37 % `warn`, more than 0 `bad` — with the
///   limit 8 that is 6-8 / 3-5 / 1-2 (the owner's bands).
///
/// Not colour alone: the words carry the count, and `label` is the
/// accessible sentence ("8 of 8 peers connected, 5 subnets"; "1 subnet").
#[must_use]
pub fn peers_pill(
    peers: Option<PeerSummary>,
    sync: Option<SyncProgress>,
) -> (String, StatusTone, String) {
    let Some(p) = peers else {
        return (
            crate::i18n::tr("Connecting…").into_owned(),
            StatusTone::Off,
            crate::i18n::tr("Connecting to peers").into_owned(),
        );
    };
    if p.connected == 0 {
        // P6-X136 item 5: a zero count in the connect (Idle) or header (Headers)
        // step means "not there yet" — the count is published later, so the chip
        // says "Connecting…". A step that is failing (backoff) is offline, and a
        // wallet past those steps simply has no peers: "No peers" for both.
        let active = sync.is_some_and(|s| {
            matches!(s.phase, SyncPhase::Idle | SyncPhase::Headers) && s.last_error.is_none()
        });
        if active {
            return (
                crate::i18n::tr("Connecting…").into_owned(),
                StatusTone::Off,
                crate::i18n::tr("Connecting to peers").into_owned(),
            );
        }
        return (
            crate::i18n::tr("No peers").into_owned(),
            StatusTone::Off,
            crate::i18n::tr("No peers connected").into_owned(),
        );
    }
    let (c, limit) = (u64::from(p.connected), u64::from(p.limit));
    let tone = if limit == 0 || c * 100 >= limit * 75 {
        StatusTone::Good
    } else if c * 100 >= limit * 37 {
        StatusTone::Warn
    } else {
        StatusTone::Bad
    };
    let subnet_word = crate::i18n::tr(if p.distinct_subnets == 1 {
        "subnet"
    } else {
        "subnets"
    })
    .into_owned();
    (
        peers_text(p),
        tone,
        crate::i18n::tr_args(
            "{} of {} peers connected, {} {}",
            &[
                &p.connected.to_string(),
                &p.limit.to_string(),
                &p.distinct_subnets.to_string(),
                subnet_word.as_str(),
            ],
        ),
    )
}

/// P6-X39: the fiat line's placeholder while no price is available (the
/// lookup failed, the server is unreachable, or a lookup is still on its way
/// after a currency change): the line keeps its place under Available.
pub const FIAT_PLACEHOLDER: &str = "≈ —";

/// P6-X39: the placeholder's hover tip (and its accessible description). One
/// short line: the tooltip does not wrap, and it must fit the 480 px window.
/// The app looks again on its own (`vm::PRICE_RETRY`).
pub const FIAT_UNAVAILABLE_TIP: &str =
    "Price not available right now. Trying again in a few minutes.";

/// The peers line Home's pill and Settings → Network show (P6-X38, the owner
/// 11-26): `"8/8 Peers - 8 Subnets"`. "Peers" stays plural ("1/8 Peers");
/// one subnet is "1 Subnet". A subnet is a /16 address range (§5.3 diversity).
#[must_use]
pub fn peers_text(p: PeerSummary) -> String {
    let subnet_word = crate::i18n::tr(if p.distinct_subnets == 1 {
        "Subnet"
    } else {
        "Subnets"
    })
    .into_owned();
    crate::i18n::tr_args(
        "{}/{} Peers - {} {}",
        &[
            &p.connected.to_string(),
            &p.limit.to_string(),
            &p.distinct_subnets.to_string(),
            subnet_word.as_str(),
        ],
    )
}

/// The fiat line under Available (decision 1): `"≈ $12.34"` for the whole
/// balance at the given price. The currency symbol is looked up from the ISO
/// code; an unknown code falls back to the upper-cased code prefix
/// (`"USD 12.34"`). Prices under 0.01 show four decimals (`"$0.0042"`).
#[must_use]
pub fn fiat_line(amount_sats: u64, price: &FiatPrice) -> String {
    let amount = (amount_sats as f64) / SATS_PER_RTM as f64;
    let v = amount * price.price;
    let value_s = if v < 0.01 && v > 0.0 {
        format!("{v:.4}")
    } else {
        format!("{v:.2}")
    };
    let code = price.currency.to_lowercase();
    let prefix = match code.as_str() {
        "usd" | "aud" => "$",
        "eur" => "€",
        "gbp" => "£",
        "jpy" | "cny" => "¥",
        "cad" => "C$",
        _ => "",
    };
    if prefix.is_empty() {
        format!("≈ {} {value_s}", price.currency.to_uppercase())
    } else {
        format!("≈ {prefix}{value_s}")
    }
}

/// Relative time against a fixed `now` (Unix seconds — the caller pins it,
/// tests do): `< 60 s` → `"just now"`, minutes/hours/days while the count is
/// small, then `"Mon D"` (`"Dec 18, 2022"` when the year differs from
/// `now`'s) — the LOCAL day (P6-V30b; the machine's zone, [`system_zone`]).
/// Future timestamps clamp to `"just now"`; non-positive ones (no mined
/// time, no first-seen time) show `"—"`.
///
/// P6-V44: "local" is the effective display zone ([`time_settings`]: the
/// manual zone while Settings > Time turns it on, else the detected one).
#[must_use]
pub fn relative_time(timestamp: i64, now: i64) -> String {
    time_settings().relative_time(timestamp, now)
}

/// [`relative_time`] in the zone `zone` (the test seam, as
/// [`absolute_time_in`]): the `"Mon D"` fallback names each instant's day
/// on `zone`'s wall clock at that instant.
#[must_use]
pub fn relative_time_in(timestamp: i64, now: i64, zone: &TimeZone) -> String {
    if timestamp <= 0 {
        return "—".to_owned();
    }
    if timestamp > now {
        return crate::i18n::tr("just now").into_owned();
    }
    let dt = now - timestamp;
    if dt < 60 {
        return crate::i18n::tr("just now").into_owned();
    }
    if dt < 3600 {
        return crate::i18n::tr_args("{} min ago", &[&(dt / 60).to_string()]);
    }
    if dt < 86_400 {
        return crate::i18n::tr_args("{} h ago", &[&(dt / 3600).to_string()]);
    }
    if dt < 604_800 {
        return crate::i18n::tr_args("{} d ago", &[&(dt / 86_400).to_string()]);
    }
    let (y, m, d) = civil_from_days(local_days(timestamp, zone));
    let (ny, _, _) = civil_from_days(local_days(now, zone));
    date_text((y != ny).then_some(y), m, d)
}

/// A history row's time on Home's Recent activity and in Activity (P6-X37
/// item 7, the owner, 11-26: clear local times instead of "34 min ago"): the
/// local day, `" - "`, then the clock in the hour format —
/// `"Today - 3:42 PM"`, `"Yesterday - 3:42 PM"`, `"Nov 10 - 3:42 PM"` (this
/// year), `"Nov 10, 2025 - 3:42 PM"` (an earlier year, so the year is never
/// ambiguous); with 24-hour times `"Today - 15:42"`. "Today" and
/// "Yesterday" are `now`'s local calendar day in `zone` and the one before
/// (a day ahead of today, from a clock ahead of ours, shows its date).
/// The offset is `zone`'s at the row's own instant, so a time across a DST
/// change reads right. A non-positive timestamp (no time) shows `"—"`.
#[must_use]
pub fn row_time_with(timestamp: i64, now: i64, zone: &TimeZone, hour24: bool) -> String {
    if timestamp <= 0 {
        return "—".to_owned();
    }
    let local = timestamp.saturating_add(i64::from(offset_at(timestamp, zone).unwrap_or(0)));
    let day = local.div_euclid(86_400);
    let today = local_days(now, zone);
    let secs = local.rem_euclid(86_400);
    let (h, min) = (secs / 3600, secs % 3600 / 60);
    let clock = if hour24 {
        format!("{h:02}:{min:02}")
    } else {
        let half = if h < 12 { "AM" } else { "PM" };
        format!("{}:{min:02} {half}", (h + 11) % 12 + 1)
    };
    let date = if day == today {
        crate::i18n::tr("Today").into_owned()
    } else if day + 1 == today {
        crate::i18n::tr("Yesterday").into_owned()
    } else {
        let (y, m, d) = civil_from_days(day);
        date_text((y != civil_from_days(today).0).then_some(y), m, d)
    };
    format!("{date} - {clock}")
}

/// P6-X80: Home's question when a restored backup holds own unconfirmed
/// sends older than 48 h (`Core::held_sends`): how many, and the local day
/// of the oldest — `"Nov 10"` this year, `"Nov 10, 2025"` an earlier one.
/// One send reads in the singular.
#[must_use]
pub fn held_sends_question(count: u32, since: i64, now: i64, zone: &TimeZone) -> String {
    let (y, m, d) = civil_from_days(local_days(since, zone));
    let this_year = civil_from_days(local_days(now, zone)).0;
    let date = date_text((y != this_year).then_some(y), m, d);
    if count == 1 {
        crate::i18n::tr_args(
            "This backup has 1 unconfirmed payment from {}. It may have been dropped \
             already, and you may have paid again since. Send it again?",
            &[date.as_str()],
        )
    } else {
        crate::i18n::tr_args(
            "This backup has {} unconfirmed payments from {}. They may have been \
             dropped already, and you may have paid again since. Send them again?",
            &[&count.to_string(), date.as_str()],
        )
    }
}

/// Absolute time for the tx detail's timestamp (P5-B1-3): `Jan 12, 2026,
/// 14:30` on the user's clock (the mined time / first-seen time, Unix
/// seconds). The day part reuses `civil_from_days`; non-positive timestamps
/// (no mined time) show `"—"`.
///
/// P6-V30b: local time, at the offset the zone has at THAT instant
/// ([`offset_at`]: a July tx read in November shows summer time). When the
/// zone can't be read the time is UTC and says so (`"Jan 12, 2026, 14:30
/// UTC"`).
///
/// P6-V30c (the owner, 11-24: times near a date rollover or a DST change may go
/// into a tax record): the time carries its zone, named for THAT instant —
/// `"Jul 4, 2026, 12:00 EDT"`, `"Dec 15, 2026, 09:00 EST"` — by
/// [`zone_label`].
///
/// P6-V30d: the machine's zone ([`system_zone`]) gives both the offset and
/// the name.
///
/// P6-V44: in the effective display zone and hour format
/// ([`time_settings`]) — 12-hour by default (`"Nov 24, 2026, 2:30 PM EST"`),
/// `"Nov 24, 2026, 14:30 EST"` with the 24-hour setting.
#[must_use]
pub fn absolute_time(timestamp: i64) -> String {
    time_settings().absolute_time(timestamp)
}

/// [`absolute_time`] in the zone `zone` (the test seam; a zone the user
/// picks, [`zone_by_id`]). The offset `zone` has at `timestamp` gives the
/// wall time, and [`zone_label`] names it from the same zone at the same
/// instant. An instant outside the tzdb's range (past the year 9999) has no
/// offset: UTC, labelled.
///
/// P6-V44: the 24-hour text (the V30b-V30d tests' format); the screens go
/// through [`absolute_time_with`] and the hour setting.
#[must_use]
pub fn absolute_time_in(timestamp: i64, zone: &TimeZone) -> String {
    absolute_time_with(timestamp, zone, true)
}

/// [`absolute_time_in`] with the hour format (P6-V44): `hour24` false is
/// the 12-hour text (`"Nov 24, 2026, 2:30 PM EST"`), true the 24-hour one
/// (`"Nov 24, 2026, 14:30 EST"`).
#[must_use]
pub fn absolute_time_with(timestamp: i64, zone: &TimeZone, hour24: bool) -> String {
    if timestamp <= 0 {
        return "—".to_owned();
    }
    match offset_at(timestamp, zone) {
        Some(offset) => format!(
            "{} {}",
            wall_time(timestamp, offset, hour24),
            zone_label(timestamp, offset, zone)
        ),
        None => crate::i18n::tr_args("{} UTC", &[wall_time(timestamp, 0, hour24).as_str()]),
    }
}

/// The zone label after a time shown at `offset` (seconds east) for the
/// instant `timestamp` (P6-V30c): the tzdb abbreviation `zone` has AT
/// THAT INSTANT (`"EDT"` in July, `"EST"` in December) when it is letters
/// and the zone's rule gives the same offset then; otherwise the offset
/// itself, [`utc_offset_label`] (`"UTC+4"`, `"UTC-3:30"`). So a numeric
/// tzdb abbreviation (`"+04"`), a fixed-offset zone (jiff names it
/// `"-05:00"`), or an offset from anywhere but `zone`'s rule never shows
/// letters: a letter label always names the offset the time was shown at.
#[must_use]
pub fn zone_label(timestamp: i64, offset: i32, zone: &TimeZone) -> String {
    zone_abbreviation(timestamp, offset, zone).unwrap_or_else(|| utc_offset_label(offset))
}

/// `zone`'s tzdb abbreviation at `timestamp`, if it is letters and the
/// zone's offset then is `offset`. jiff's lookup is a table search with no
/// OS call that never panics; an instant outside its range has no name.
fn zone_abbreviation(timestamp: i64, offset: i32, zone: &TimeZone) -> Option<String> {
    let at = zone.to_offset_info(jiff::Timestamp::from_second(timestamp).ok()?);
    if at.offset().seconds() != offset {
        return None;
    }
    let abbr = at.abbreviation();
    (!abbr.is_empty() && abbr.bytes().all(|b| b.is_ascii_alphabetic())).then(|| abbr.to_owned())
}

/// A UTC offset (seconds east) as a label: `"UTC+4"`, `"UTC-5"`,
/// `"UTC-3:30"`, `"UTC+5:45"`; offset 0 is `"UTC"` (P6-V30c).
#[must_use]
pub fn utc_offset_label(offset: i32) -> String {
    if offset == 0 {
        return "UTC".to_owned();
    }
    let sign = if offset < 0 { '-' } else { '+' };
    let secs = offset.unsigned_abs();
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    match (m, s) {
        (0, 0) => crate::i18n::tr_args("UTC{}{}", &[&sign.to_string(), &h.to_string()]),
        (_, 0) => crate::i18n::tr_args(
            "UTC{}{}:{}",
            &[&sign.to_string(), &h.to_string(), &format!("{m:02}")],
        ),
        _ => crate::i18n::tr_args(
            "UTC{}{}:{}:{}",
            &[
                &sign.to_string(),
                &h.to_string(),
                &format!("{m:02}"),
                &format!("{s:02}"),
            ],
        ),
    }
}

/// The time zone every time text is shown in (P6-V30d): jiff's zone — the
/// tzdb rule (each instant's offset and abbreviation) of the machine's zone
/// ([`system_zone`]) or of one looked up by IANA ID ([`zone_by_id`]).
/// Every time-text function here takes one.
pub use jiff::tz::TimeZone;

/// The machine's zone (P6-V30d), or UTC when it can't be read — the time
/// then shows as UTC, labelled `"UTC"` (P6-V30b's fallback). jiff reads it
/// alike on every platform: a set `TZ` wins (an IANA ID, a TZif path, a
/// POSIX rule); else `/etc/localtime` on Unix, and on Windows the system
/// zone mapped to its IANA ID (CLDR) in the bundled tzdb. jiff caches it
/// for 5 minutes.
#[must_use]
pub fn system_zone() -> TimeZone {
    TimeZone::try_system().unwrap_or(TimeZone::UTC)
}

/// The zone with the IANA ID `id` (`"America/New_York"`; jiff matches it
/// ignoring ASCII case), or `None` when the tzdb doesn't have it: an empty
/// or made-up ID, a POSIX rule, a file path, `"Etc/Unknown"` (P6-V30d).
#[must_use]
pub fn zone_by_id(id: &str) -> Option<TimeZone> {
    jiff::tz::db().get(id).ok().filter(|tz| !tz.is_unknown())
}

/// Every zone ID the tzdb has, sorted, each once (P6-V30d): the system's
/// `/usr/share/zoneinfo` on Linux, the bundled copy on Windows; empty when
/// there is no tzdb. Each one is found again by [`zone_by_id`]. Three files
/// that aren't places are left out: `localtime` (a link to the machine's
/// zone), `posixrules` (the POSIX default rule) and `Factory` (no zone,
/// `"-00"`).
#[must_use]
pub fn zone_ids() -> Vec<String> {
    const NOT_ZONES: [&str; 3] = ["Factory", "localtime", "posixrules"];
    let mut ids: Vec<String> = jiff::tz::db()
        .available()
        .map(|name| name.as_str().to_owned())
        .filter(|id| !NOT_ZONES.contains(&id.as_str()))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// The UTC offset (seconds east) `zone` has AT `timestamp` — the zone's
/// rule for that instant, so past dates get their own DST — or `None` for
/// an instant outside jiff's range (the years −9999 to 9999). P6-V30b's one
/// offset source for every absolute time and date the GUI shows; on jiff
/// (P6-V30d) a table lookup with no OS call that never panics.
#[must_use]
pub fn offset_at(timestamp: i64, zone: &TimeZone) -> Option<i32> {
    let at = jiff::Timestamp::from_second(timestamp).ok()?;
    Some(zone.to_offset(at).seconds())
}

/// `timestamp`'s calendar day (days since 1970-01-01) on `zone`'s wall
/// clock AT that instant; UTC when it has no offset.
pub(crate) fn local_days(timestamp: i64, zone: &TimeZone) -> i64 {
    timestamp
        .saturating_add(i64::from(offset_at(timestamp, zone).unwrap_or(0)))
        .div_euclid(86_400)
}

// ── P6-V44: the effective time settings ───────────────────────────────────
//
// Settings > Time (the owner, 11-24) picks the hour format and, with "Manually
// adjust time zone" on, a zone. One effective zone feeds every time text
// (tx detail, Home/Activity "Mon D", futures "about <date>", the backup
// file name, the two-step reset date): the manual zone while the switch is
// on, else the detected one. The zones are this module's [`TimeZone`]
// (P6-V30d); the rest of the GUI names them by IANA ID.

/// `zone`'s IANA ID (`"Asia/Tokyo"`), or `None` for a zone without one (a
/// fixed offset, a POSIX `TZ` rule) — P6-V44.
#[must_use]
pub fn zone_name(zone: &TimeZone) -> Option<String> {
    zone.iana_name().map(str::to_owned)
}

/// The tzdb's own spelling of the zone ID `id` ([`zone_by_id`] matches
/// ignoring ASCII case: `"asia/tokyo"` → `"Asia/Tokyo"`), or `None` when
/// the tzdb has no such zone (P6-V44: `gui.toml`'s `time_zone`).
#[must_use]
pub fn canonical_zone_id(id: &str) -> Option<String> {
    let zone = zone_by_id(id)?;
    Some(zone_name(&zone).unwrap_or_else(|| id.to_owned()))
}

/// `zone` as one line for the Settings drop-down, read at `now` (P6-V44):
/// `"Asia/Tokyo (JST, UTC+9)"`; `"Asia/Dubai (UTC+4)"` when the tzdb
/// abbreviation is a number; a zone with no ID is `"System time zone
/// (UTC-5)"`.
#[must_use]
pub fn describe_zone(zone: &TimeZone, now: i64) -> String {
    let id = zone_name(zone);
    let offset = offset_at(now, zone).unwrap_or(0);
    let off = utc_offset_label(offset);
    let fallback = crate::i18n::tr("System time zone").into_owned();
    let name = id.as_deref().unwrap_or(&fallback);
    match zone_abbreviation(now, offset, zone) {
        Some(abbr) if abbr != off => format!("{name} ({abbr}, {off})"),
        _ => format!("{name} ({off})"),
    }
}

/// The time settings the screens format with (P6-V44): the hour format and
/// the effective zone. [`time_settings`] reads the current ones.
#[derive(Clone, Debug)]
pub struct TimeSettings {
    /// 24-hour times (`gui.toml` `time_format = "24h"`); false = 12-hour
    /// am/pm, the default.
    pub hour24: bool,
    /// The effective zone: the manual one while the switch is on and a zone
    /// is saved, else the detected one.
    pub zone: TimeZone,
}

impl TimeSettings {
    /// The effective zone's UTC offset (seconds east) at `timestamp`.
    #[must_use]
    pub fn offset_at(&self, timestamp: i64) -> Option<i32> {
        offset_at(timestamp, &self.zone)
    }

    /// The effective zone's IANA ID, if it has one.
    #[must_use]
    pub fn zone_id(&self) -> Option<String> {
        zone_name(&self.zone)
    }

    /// The zone label for a time shown at `timestamp` (`"EST"`, `"UTC+4"`;
    /// `"UTC"` when the zone can't say) — [`zone_label`] at this zone's
    /// offset then.
    #[must_use]
    pub fn zone_label_at(&self, timestamp: i64) -> String {
        match self.offset_at(timestamp) {
            Some(offset) => zone_label(timestamp, offset, &self.zone),
            None => "UTC".to_owned(),
        }
    }

    /// The full time text the tx detail shows (`"Nov 24, 2026, 2:30 PM
    /// EST"`, or `"… 14:30 EST"` with 24-hour times); `"—"` for no time.
    #[must_use]
    pub fn absolute_time(&self, timestamp: i64) -> String {
        absolute_time_with(timestamp, &self.zone, self.hour24)
    }

    /// [`relative_time`] in this zone (the `"Mon D"` day).
    #[must_use]
    pub fn relative_time(&self, timestamp: i64, now: i64) -> String {
        relative_time_in(timestamp, now, &self.zone)
    }

    /// A history row's time in this zone and hour format ([`row_time_with`],
    /// P6-X37 item 7): `"Today - 3:42 PM"`.
    #[must_use]
    pub fn row_time(&self, timestamp: i64, now: i64) -> String {
        row_time_with(timestamp, now, &self.zone, self.hour24)
    }
}

/// The process-wide time settings (P6-V44). The app VM writes them from
/// `gui.toml` and from each Settings change; every time text reads them.
struct TimeState {
    hour24: bool,
    manual: Option<TimeZone>,
    /// A test's stand-in for the machine's zone (never set in production).
    detected: Option<TimeZone>,
}

static TIME_STATE: std::sync::RwLock<TimeState> = std::sync::RwLock::new(TimeState {
    hour24: false,
    manual: None,
    detected: None,
});

fn read_time_state<R>(f: impl FnOnce(&TimeState) -> R) -> R {
    // A poisoned lock still holds plain data: read it, never panic.
    let g = TIME_STATE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&g)
}

fn write_time_state(f: impl FnOnce(&mut TimeState)) {
    let mut g = TIME_STATE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&mut g);
}

/// The current time settings: **the one function to call** for a time the
/// user reads (P6-V44; the CSV export, P6-V46, uses it too). Its
/// [`TimeSettings::absolute_time`] is the tx detail's text, and
/// [`TimeSettings::offset_at`] / [`TimeSettings::zone_label_at`] /
/// [`TimeSettings::hour24`] build any other layout in the same zone.
#[must_use]
pub fn time_settings() -> TimeSettings {
    let (hour24, zone) =
        read_time_state(|s| (s.hour24, s.manual.clone().or_else(|| s.detected.clone())));
    TimeSettings {
        hour24,
        zone: zone.unwrap_or_else(system_zone),
    }
}

/// The effective zone alone — [`time_settings`]'s, for the callers that
/// take a zone (`about_date`, the backup file name, a list refresh that
/// reads it once for all its rows).
#[must_use]
pub fn display_zone() -> TimeZone {
    time_settings().zone
}

/// Set the hour format and the manual zone (P6-V44: the settings VM calls
/// this on load and on every change; `None` = use the detected zone).
pub fn set_time_settings(hour24: bool, manual: Option<TimeZone>) {
    write_time_state(|s| {
        s.hour24 = hour24;
        s.manual = manual;
    });
}

/// The detected zone: the machine's ([`system_zone`]), or a test's
/// stand-in.
#[must_use]
pub fn detected_zone() -> TimeZone {
    read_time_state(|s| s.detected.clone()).unwrap_or_else(system_zone)
}

/// The test seam (P6-V44): treat `zone` as the machine's zone (`None` =
/// the real one again). UI tests inject one so the drop-down and the times
/// never depend on the machine running them.
pub fn set_detected_zone(zone: Option<TimeZone>) {
    write_time_state(|s| s.detected = zone);
}

/// Back to the defaults: 12-hour, the detected zone, no test stand-in (the
/// app VM's start, so each UI test starts clean).
pub fn reset_time_settings() {
    write_time_state(|s| {
        s.hour24 = false;
        s.manual = None;
        s.detected = None;
    });
}

/// [`absolute_time`] at a fixed UTC offset (seconds east of UTC; `-18_000`
/// = UTC−5). The zone is a parameter so the shown wall time is testable
/// without the machine's zone.
#[must_use]
pub fn absolute_time_at(timestamp: i64, utc_offset_secs: i32) -> String {
    wall_time(timestamp, utc_offset_secs, true)
}

/// The wall time of `timestamp` at `utc_offset_secs`, no zone label
/// (P6-V44): `"Nov 24, 2026, 14:30"` with `hour24`, else
/// `"Nov 24, 2026, 2:30 PM"` (midnight is `12:00 AM`, noon `12:00 PM`);
/// `"—"` for a non-positive timestamp.
#[must_use]
pub fn wall_time(timestamp: i64, utc_offset_secs: i32, hour24: bool) -> String {
    if timestamp <= 0 {
        return "—".to_owned();
    }
    let local = timestamp.saturating_add(i64::from(utc_offset_secs));
    let days = local.div_euclid(86_400);
    let secs_of_day = local.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let (h, min) = (secs_of_day / 3600, (secs_of_day % 3600) / 60);
    let date = date_text(Some(y), m, d);
    if hour24 {
        format!("{date}, {h:02}:{min:02}")
    } else {
        let h12 = (h + 11) % 12 + 1;
        let half = if h < 12 { "AM" } else { "PM" };
        format!("{date}, {h12}:{min:02} {half}")
    }
}

/// A date in the interface language's own form (P6-L8): English `"Feb 26, 2021"`,
/// German `"26.02.2021"`, Chinese `"2021年2月26日"` …; without a year for this year's
/// dates (`"Feb 26"`).
#[must_use]
pub fn date_text(year: Option<i64>, m: u32, d: u32) -> String {
    date_in(crate::i18n::current_code(), year, m, d)
}

/// [`date_text`] in the language `code`.
fn date_in(code: &str, year: Option<i64>, m: u32, d: u32) -> String {
    let y = year.map_or_else(String::new, |y| y.to_string());
    let with = |sep: &str| {
        if y.is_empty() {
            format!("{d:02}{sep}{m:02}")
        } else {
            format!("{d:02}{sep}{m:02}{sep}{y}")
        }
    };
    match code {
        "da" | "de" | "fi" | "nb" | "pl" | "ro" | "ru" | "tr" | "uk" => with("."),
        "cs" => format!("{d}. {m}. {y}").trim_end().to_owned(),
        "el" | "es" | "fr" | "id" | "it" | "ms" | "pt" | "vi" => with("/"),
        "nl" => with("-"),
        "sv" if y.is_empty() => format!("{d}/{m}"),
        "sv" => format!("{y}-{m:02}-{d:02}"),
        "hu" if y.is_empty() => format!("{m:02}. {d:02}."),
        "hu" => format!("{y}. {m:02}. {d:02}."),
        "ja" | "zh" if y.is_empty() => format!("{m}月{d}日"),
        "ja" | "zh" => format!("{y}年{m}月{d}日"),
        "ko" if y.is_empty() => format!("{m}월 {d}일"),
        "ko" => format!("{y}년 {m}월 {d}일"),
        _ if y.is_empty() => format!("{} {d}", month_name(m)),
        _ => format!("{} {d}, {y}", month_name(m)),
    }
}

/// One-line month name (`"Jan"`, … `"Dec"`) for a 1..=12 month number.
fn month_name(m: u32) -> String {
    crate::i18n::tr(match m {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        _ => "Dec",
    })
    .into_owned()
}

/// One trigger's remaining seconds clamped at zero (`0` = already elapsed but
/// not flagged spendable yet — a tip lag, not a negative countdown).
fn clamp_zero(n: i64) -> i64 {
    if n < 0 { 0 } else { n }
}

/// Humanise a non-negative second count for a countdown: `in 45 s`, `in 12 min`,
/// `in 3 h 20 min`, `in 2 d 4 h` (empty sub-units are dropped).
#[must_use]
pub fn humanize_secs(secs: i64) -> String {
    let secs = clamp_zero(secs);
    if secs < 60 {
        return format!("in {secs} s");
    }
    if secs < 3600 {
        return format!("in {} min", secs / 60);
    }
    if secs < 86_400 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        return if m == 0 {
            format!("in {h} h")
        } else {
            crate::i18n::tr_args("in {} h {} min", &[&h.to_string(), &m.to_string()])
        };
    }
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3600;
    if h == 0 {
        format!("in {d} d")
    } else {
        crate::i18n::tr_args("in {} d {} h", &[&d.to_string(), &h.to_string()])
    }
}

/// P6-X110 (owner decision 11-29): the sync bar's "About ... left" duration:
/// `"24 min"` up to 90 minutes, `"2 h 40 min"` above, to the nearest minute.
#[must_use]
pub fn duration_phrase(secs: u64) -> String {
    let mins = secs.saturating_add(30) / 60;
    match (mins / 60, mins % 60) {
        _ if mins <= 90 => crate::i18n::tr_args("{} min", &[&mins.to_string()]),
        (h, 0) => format!("{h} h"),
        (h, m) => crate::i18n::tr_args("{} h {} min", &[&h.to_string(), &m.to_string()]),
    }
}

/// P6-X110: the sync bar's ready time, in the app's time format: `"around 3:08
/// PM"` today, `"tomorrow around 2:10 AM"` the next local day, `"around Jun 6,
/// 2:10 AM"` later.
/// (`ready_unix` is never before `now_unix`; if it were, the bare clock.)
#[must_use]
pub fn ready_clock(ready_unix: i64, now_unix: i64, zone: &TimeZone, hour24: bool) -> String {
    let off = offset_at(ready_unix, zone).unwrap_or(0);
    let local = ready_unix.saturating_add(i64::from(off));
    let days = local.div_euclid(86_400);
    let secs_of_day = local.rem_euclid(86_400);
    let (_, m, d) = civil_from_days(days);
    let (h, min) = (secs_of_day / 3600, (secs_of_day % 3600) / 60);
    let clock = if hour24 {
        format!("{h:02}:{min:02}")
    } else {
        let h12 = (h + 11) % 12 + 1;
        let half = if h < 12 { "AM" } else { "PM" };
        format!("{h12}:{min:02} {half}")
    };
    match days - local_days(now_unix, zone) {
        ..=0 => crate::i18n::tr_args("around {}", &[clock.as_str()]),
        1 => crate::i18n::tr_args("tomorrow around {}", &[clock.as_str()]),
        _ => crate::i18n::tr_args(
            "around {} {}, {}",
            &[month_name(m).as_str(), &d.to_string(), clock.as_str()],
        ),
    }
}

/// The futures-row countdown text (PLAN §6.7, P5-B1-2 decision 2): from the
/// confirming block, unlock height = confirmed + maturity, unlock time =
/// confirmed + lockTime, **whichever comes first**, blocks estimated at 120 s.
/// `"Spendable"` is Core's flag, never recomputed; before confirmation the row
/// shows `"waiting for confirmation"`; both triggers disabled shows `"Locked"`.
///
/// The block count is `maturity - (tip + 1 - confirmed_height)`: the spend
/// lands in the NEXT block (the ledger's `future_mature` gate — review C3;
/// `futures::left` runs the same count for the badges). A count at zero
/// while the lock still holds (a stale lock list, or a clock behind the
/// newest header) reads as the smallest step — "in 1 block" — never
/// "in 0 blocks".
///
/// The time trigger mirrors the ledger's `future_mature`
/// (rl-wallet/src/ledger/mod.rs): it fires only while `confirmed_time` is
/// known — when it is `None` (the header time and the stored time may both be
/// absent) the trigger stays OFF and the row shows the block countdown (if
/// it has one) or `"waiting for confirmation time"`, never a countdown
/// computed against the epoch (`"in 0 s"` for a lock the ledger keeps locked).
#[must_use]
pub fn countdown(lock: &FutureLock, tip_height: Option<u32>, now: i64) -> String {
    if lock.spendable {
        return crate::i18n::tr("Spendable").into_owned();
    }
    let Some(confirmed_height) = lock.confirmed_height else {
        return crate::i18n::tr("waiting for confirmation").into_owned();
    };
    // The maturity trigger counts blocks from the confirming block (the
    // spend lands in the NEXT block — review C3).
    let mut best_blocks: Option<i64> = None;
    if let Some(maturity) = lock.maturity.filter(|m| *m >= 0)
        && let Some(tip) = tip_height
    {
        best_blocks = Some(clamp_zero(
            i64::from(maturity) - (i64::from(tip).saturating_add(1) - i64::from(confirmed_height)),
        ));
    }
    // The lock-time trigger counts seconds from the confirming block's time —
    // only when that time is known (see the doc: it mirrors `future_mature`).
    let mut best_secs: Option<i64> = None;
    let time_waiting = lock.lock_time.is_some_and(|t| t >= 0) && lock.confirmed_time.is_none();
    if let Some(lock_time) = lock.lock_time.filter(|l| *l >= 0)
        && let Some(confirmed_time) = lock.confirmed_time
    {
        let since = now.saturating_sub(confirmed_time.max(0));
        best_secs = Some(clamp_zero(i64::from(lock_time) - since));
    }
    // Whichever comes first: the time trigger converted at 120 s per block
    // (the choice compares the RAW counts — a zero count cannot flip the
    // winner; the display floors the block count at one block below).
    match (best_blocks, best_secs) {
        (Some(b), Some(s)) => {
            if s.div_euclid(120) < b {
                humanize_secs(s)
            } else {
                format!("in {}", blocks_word(b.max(1)))
            }
        }
        (Some(b), None) => format!("in {}", blocks_word(b.max(1))),
        (None, Some(s)) => humanize_secs(s),
        (None, None) if time_waiting => {
            crate::i18n::tr("waiting for confirmation time").into_owned()
        }
        (None, None) => crate::i18n::tr("Locked").into_owned(),
    }
}

/// The plural block unit (P5-A3-F1 decision 5): `"1 block"` / `"N blocks"` —
/// the one helper the countdown and the unlock rule share (both used to
/// format their own count and say `"1 blocks"`).
#[must_use]
pub fn blocks_word(n: i64) -> String {
    if n == 1 {
        crate::i18n::tr("1 block").into_owned()
    } else {
        crate::i18n::tr_args("{} blocks", &[&n.to_string()])
    }
}

/// Unix days → `(year, month 1..=12, day)` (the civil-from-days algorithm).
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The direction word for an unlabelled history row (Fable 031 B4): a net
/// gain reads "Received", a net loss "Sent"; a zero-net row (a coinbase, a
/// transfer back to self) keeps the neutral network name.
#[must_use]
pub fn direction_title(net_sats: i64) -> String {
    if net_sats > 0 {
        crate::i18n::tr("Received").into_owned()
    } else if net_sats < 0 {
        crate::i18n::tr("Sent").into_owned()
    } else {
        "Raptoreum".to_owned()
    }
}

/// The title of an input consolidation's history row (P6-V27, finding 039):
/// the Tools section's own name, so a row of "−0.0015 RTM" says what it was.
pub const CONSOLIDATION_TITLE: &str = "Input consolidation";

/// P6-AS8 (asset-create spec §4): the words of an issue transaction —
/// "Created asset {name}" for a create (the name is in the payload), and
/// for a mint "Minted {amount} {name}" with the amount formatted at the
/// asset's decimals (omitted when the row has no asset transfer) — or
/// "Minted asset" when the name is unknown. "" for a non-issue row. The
/// Activity rows and the detail page's kind line share these words.
#[must_use]
pub fn issue_kind_words(
    issue: &Option<IssueKind>,
    name: Option<&str>,
    amount: Option<&str>,
) -> String {
    match issue {
        Some(IssueKind::Created { name }) => {
            crate::i18n::tr_args("Created asset {}", &[name.as_str()])
        }
        Some(IssueKind::Minted { .. }) => match name {
            Some(n) => match amount {
                Some(a) => crate::i18n::tr_args("Minted {} {}", &[a, n]),
                None => crate::i18n::tr_args("Minted {}", &[n]),
            },
            None => crate::i18n::tr("Minted asset").into_owned(),
        },
        None => String::new(),
    }
}

/// The wallet's own label for an asset's owner address starts with this
/// (rl-core's create writes it).
const OWNER_LABEL: &str = "Owner of ";

/// A history row's title (Fable 031 B4): an input consolidation reads
/// [`CONSOLIDATION_TITLE`] and wins over the label (P6-V27, consolidation
/// spec §3.4); otherwise the user label wins (but not the wallet's own owner
/// label over a mint that pays the owner); otherwise the issue kind
/// ([`issue_kind_words`], P6-AS8) — the name/amount the caller resolved for
/// the row's asset (its asset context or the held assets); otherwise the
/// asset name (asset lists); otherwise the direction word from
/// [`direction_title`] — the unlabeled rows were all titled "Raptoreum"
/// before, so a send read exactly like a receive.
#[must_use]
pub fn row_title(tx: &TxSummary, asset: Option<&str>, amount: Option<&str>) -> String {
    if tx.consolidation {
        return crate::i18n::tr(CONSOLIDATION_TITLE).into_owned();
    }
    if let Some(l) = &tx.label
        && !(tx.issue.is_some() && l.starts_with(OWNER_LABEL))
    {
        return l.clone();
    }
    // P6-AS8: an asset create/mint reads as what it is (before: a plain
    // send to self — the asset row's name only).
    if tx.issue.is_some() {
        return issue_kind_words(&tx.issue, asset, amount);
    }
    if let Some(a) = asset {
        return a.to_owned();
    }
    direction_title(tx.net_sats)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P6-V30: the wall time follows the injected zone, across a day line
    /// both ways; offset 0 is the UTC text (P6-V30b: `absolute_time` is
    /// local now, so the UTC check goes through the seam).
    /// P6-L8: every language has a date form of its own; English keeps its words.
    #[test]
    fn dates_take_the_languages_own_form() {
        for (code, full, short) in [
            ("en", "Feb 6, 2021", "Feb 6"),
            ("de", "06.02.2021", "06.02"),
            ("cs", "6. 2. 2021", "6. 2."),
            ("fr", "06/02/2021", "06/02"),
            ("nl", "06-02-2021", "06-02"),
            ("sv", "2021-02-06", "6/2"),
            ("hu", "2021. 02. 06.", "02. 06."),
            ("zh", "2021年2月6日", "2月6日"),
            ("ko", "2021년 2월 6일", "2월 6일"),
        ] {
            assert_eq!(date_in(code, Some(2021), 2, 6), full, "{code}");
            assert_eq!(date_in(code, None, 2, 6), short, "{code}");
        }
        // Filipino writes the month as a word, like English.
        for l in crate::config::Language::ALL {
            let word = date_in(l.as_str(), Some(2021), 2, 6).contains(", 2021");
            assert_eq!(word, matches!(l.as_str(), "en" | "fil"), "{}", l.as_str());
        }
    }

    #[test]
    fn absolute_time_follows_the_injected_zone() {
        let ts = 1_795_360_800; // Nov 22, 2026, 15:20 UTC
        let cases = [
            (0, "Nov 22, 2026, 15:20"),
            (-18_000, "Nov 22, 2026, 10:20"),
            (19_800, "Nov 22, 2026, 20:50"),
            (32_400, "Nov 23, 2026, 00:20"),
            (-57_600, "Nov 21, 2026, 23:20"),
        ];
        for (offset, want) in cases {
            assert_eq!(absolute_time_at(ts, offset), want, "offset {offset}");
        }
        // P6-V30c: offset 0 with no zone name is labelled "UTC" (P6-V30d:
        // the UTC zone, also what an unreadable machine zone falls back to).
        assert_eq!(
            absolute_time_in(ts, &TimeZone::UTC),
            "Nov 22, 2026, 15:20 UTC"
        );
        assert_eq!(
            absolute_time_in(ts, &zone("UTC")),
            "Nov 22, 2026, 15:20 UTC"
        );
        assert_eq!(absolute_time_at(0, 3600), "—");
    }

    /// The zone with IANA ID `id`, through the app's own lookup
    /// ([`zone_by_id`]) — never the machine's zone (P6-V30d).
    fn zone(id: &str) -> TimeZone {
        zone_by_id(id).unwrap_or_else(|| panic!("the tzdb has no {id}"))
    }

    /// New York's 2026 rule, written out by hand (P6-V30b's test zone): EDT
    /// (UTC−4) from Mar 8 07:00 UTC to Nov 1 06:00 UTC, else EST (UTC−5).
    /// P6-V30d: the fixed expected offsets for the tzdb's `America/New_York`
    /// ([`ny`]).
    fn new_york_2026(t: i64) -> Option<i32> {
        Some(if (1_772_953_200..1_793_512_800).contains(&t) {
            -14_400
        } else {
            -18_000
        })
    }

    /// The injected New York zone, looked up by ID — never the machine's.
    fn ny() -> TimeZone {
        zone("America/New_York")
    }

    /// P6-V30b: the local path asks the zone about the tx's OWN instant, so
    /// a July tx shows summer time whatever today's offset is (and a
    /// December one winter time, in any season the test runs); no zone →
    /// UTC, labelled. The zone is New York's, injected — no TZ variable.
    /// P6-V30c: the label is named for that instant too.
    #[test]
    fn absolute_time_reads_the_zone_at_the_given_instant() {
        let new_york = ny();
        let july = 1_783_180_800; // Jul 4, 2026, 16:00 UTC
        assert_eq!(absolute_time_in(july, &new_york), "Jul 4, 2026, 12:00 EDT");
        assert_eq!(offset_at(july, &new_york), Some(-14_400));
        let nov = 1_795_360_800; // Nov 22, 2026, 15:20 UTC (after the change back)
        assert_eq!(absolute_time_in(nov, &new_york), "Nov 22, 2026, 10:20 EST");
        let dec = 1_797_343_200; // Dec 15, 2026, 14:00 UTC
        assert_eq!(offset_at(dec, &new_york), Some(-18_000));
        assert_eq!(
            absolute_time_in(nov, &TimeZone::UTC),
            "Nov 22, 2026, 15:20 UTC"
        );
        assert_eq!(absolute_time_in(0, &new_york), "—");
    }

    /// P6-V30c: New York's zone is named for the tx's instant — EDT in
    /// July, EST in December — and right across both 2026 changes: Mar 8
    /// jumps from 01:59 EST to 03:00 EDT, and on Nov 1 the hour 01:00–01:59
    /// runs twice, EDT then EST (the label tells the two apart). The wall
    /// time is V30b's: `absolute_time_at` at the injected offset.
    #[test]
    fn absolute_time_names_new_york_est_or_edt_at_the_instant() {
        let cases = [
            (1_783_180_800, "Jul 4, 2026, 12:00 EDT"), // Jul 4, 16:00 UTC
            (1_797_343_200, "Dec 15, 2026, 09:00 EST"), // Dec 15, 14:00 UTC
            (1_772_949_600, "Mar 8, 2026, 01:00 EST"), // Mar 8, 06:00 UTC
            (1_772_953_140, "Mar 8, 2026, 01:59 EST"), // 06:59 UTC
            (1_772_953_200, "Mar 8, 2026, 03:00 EDT"), // 07:00 UTC: the change
            (1_772_956_800, "Mar 8, 2026, 04:00 EDT"), // 08:00 UTC
            (1_793_509_200, "Nov 1, 2026, 01:00 EDT"), // Nov 1, 05:00 UTC
            (1_793_512_740, "Nov 1, 2026, 01:59 EDT"), // 05:59 UTC
            (1_793_512_800, "Nov 1, 2026, 01:00 EST"), // 06:00 UTC: the change
            (1_793_516_340, "Nov 1, 2026, 01:59 EST"), // 06:59 UTC
            (1_793_516_400, "Nov 1, 2026, 02:00 EST"), // 07:00 UTC
        ];
        let new_york = ny();
        for (t, want) in cases {
            assert_eq!(absolute_time_in(t, &new_york), want, "t = {t}");
        }
    }

    /// P6-V30c: one source of truth — every half hour of 2026 the shown
    /// text is V30b's wall time at the hand-written offset, plus the name
    /// the tzdb gives New York then, and that name matches the offset (EDT
    /// ⇔ UTC−4). A wrong offset or name would show here, and fail.
    #[test]
    fn the_zone_name_agrees_with_the_offset_all_year() {
        let new_york = ny();
        for t in half_hours_of_2026() {
            let offset = new_york_2026(t).unwrap_or_default();
            let name = if offset == -14_400 { "EDT" } else { "EST" };
            let want = format!("{} {name}", absolute_time_at(t, offset));
            assert_eq!(absolute_time_in(t, &new_york), want, "t = {t}");
        }
    }

    /// P6-V30c: a zone whose tzdb abbreviation is a number ("+04",
    /// "+0330", "+0545", "-03") shows the offset as "UTC+4" and so on; a
    /// letter abbreviation at a half-hour offset stays letters.
    #[test]
    fn a_numeric_tzdb_abbreviation_shows_the_utc_offset() {
        let ts = 1_795_360_800; // Nov 22, 2026, 15:20 UTC
        let cases = [
            (14_400, "Asia/Dubai", "Nov 22, 2026, 19:20 UTC+4"),
            (12_600, "Asia/Tehran", "Nov 22, 2026, 18:50 UTC+3:30"),
            (20_700, "Asia/Kathmandu", "Nov 22, 2026, 21:05 UTC+5:45"),
            (-10_800, "America/Sao_Paulo", "Nov 22, 2026, 12:20 UTC-3"),
            (37_800, "Australia/Adelaide", "Nov 23, 2026, 01:50 ACDT"),
            (0, "Europe/London", "Nov 22, 2026, 15:20 GMT"),
        ];
        for (offset, id, want) in cases {
            let z = zone(id);
            assert_eq!(offset_at(ts, &z), Some(offset), "{id}");
            assert_eq!(absolute_time_in(ts, &z), want, "{id}");
        }
    }

    /// P6-V30c: the label for a bare offset — hours, then minutes when
    /// there are any (seconds only for a pre-1900 local mean time).
    #[test]
    fn utc_offset_label_spells_the_offset() {
        let cases = [
            (0, "UTC"),
            (14_400, "UTC+4"),
            (-18_000, "UTC-5"),
            (-12_600, "UTC-3:30"),
            (19_800, "UTC+5:30"),
            (20_700, "UTC+5:45"),
            (-36_000, "UTC-10"),
            (50_400, "UTC+14"),
            (-17_762, "UTC-4:56:02"),
        ];
        for (offset, want) in cases {
            assert_eq!(utc_offset_label(offset), want, "offset {offset}");
        }
    }

    /// P6-V30c: a zone ID the tzdb doesn't know is no zone (P6-V30d:
    /// [`zone_by_id`] gives `None`); a zone with an offset but no letter
    /// name (a fixed offset, an `Etc/GMT+5`) shows V30b's offset ("UTC-5");
    /// with no zone at all (UTC, the unreadable-machine fallback), V30b's
    /// UTC text stays.
    #[test]
    fn an_unknown_zone_id_falls_back_to_the_offset() {
        let ts = 1_795_360_800; // Nov 22, 2026, 15:20 UTC
        let ids = [
            "",
            "Mars/Olympus_Mons",
            "EST5EDT,M3.2.0,M11.1.0",
            "/usr/share/zoneinfo/America/New_York",
            "Etc/Unknown",
        ];
        for id in ids {
            assert!(zone_by_id(id).is_none(), "zone id {id:?}");
        }
        let fixed = TimeZone::fixed(jiff::tz::Offset::from_seconds(-18_000).expect("in range"));
        for z in [fixed, zone("Etc/GMT+5")] {
            assert_eq!(absolute_time_in(ts, &z), "Nov 22, 2026, 10:20 UTC-5");
        }
        assert_eq!(
            absolute_time_in(ts, &TimeZone::UTC),
            "Nov 22, 2026, 15:20 UTC"
        );
    }

    /// P6-V30d: [`zone_by_id`] finds an IANA ID (ignoring case) and names
    /// it; [`zone_ids`] — P6-V44's drop-down — is sorted, each ID once, and
    /// every ID in it looks up again.
    #[test]
    fn zone_ids_are_sorted_and_each_one_looks_up() {
        let name = |id: &str| zone_by_id(id).and_then(|z| z.iana_name().map(str::to_owned));
        assert_eq!(
            name("America/New_York").as_deref(),
            Some("America/New_York")
        );
        assert_eq!(
            name("america/new_york").as_deref(),
            Some("America/New_York")
        );
        let ids = zone_ids();
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "sorted, each once");
        for id in [
            "America/New_York",
            "Asia/Dubai",
            "Australia/Adelaide",
            "Europe/London",
            "UTC",
        ] {
            assert!(ids.iter().any(|i| i == id), "{id} listed");
        }
        for id in ["Factory", "localtime", "posixrules"] {
            assert!(!ids.iter().any(|i| i == id), "{id} is not a place");
        }
        for id in &ids {
            assert!(zone_by_id(id).is_some(), "{id} looks up");
        }
    }

    /// P6-V30c: never a wrong letter name — when the offset a time is shown
    /// at differs from the one the zone's rule puts at that instant, the
    /// label is the shown offset, not the zone's abbreviation. P6-V30d: the
    /// app reads both from one zone, so this guards [`zone_label`]'s own
    /// callers.
    #[test]
    fn a_zone_rule_that_disagrees_with_the_clock_shows_the_offset() {
        let july = 1_783_180_800; // Jul 4, 2026, 16:00 UTC (New York: EDT)
        let new_york = ny();
        let shown = |offset| {
            format!(
                "{} {}",
                absolute_time_at(july, offset),
                zone_label(july, offset, &new_york)
            )
        };
        assert_eq!(shown(-14_400), "Jul 4, 2026, 12:00 EDT");
        assert_eq!(shown(-18_000), "Jul 4, 2026, 11:00 UTC-5");
        assert_eq!(shown(3_600), "Jul 4, 2026, 17:00 UTC+1");
        // Out of the tzdb's range: no lookup, no panic, the offset.
        assert_eq!(zone_label(i64::MAX, -18_000, &new_york), "UTC-5");
        assert_eq!(zone_label(i64::MIN, 0, &new_york), "UTC");
    }

    /// P6-V30b: the offset at each instant is the zone's rule for THAT
    /// instant, every half hour through 2026 — both DST changes. P6-V30d:
    /// against the hand-written rule (fixed values), the zone looked up by
    /// ID; the machine's zone is never read.
    #[test]
    fn the_offset_follows_new_yorks_rule_every_half_hour() {
        let new_york = ny();
        for t in half_hours_of_2026() {
            assert_eq!(offset_at(t, &new_york), new_york_2026(t), "t = {t}");
        }
        assert_eq!(
            offset_at(i64::MAX, &new_york),
            None,
            "out of range: no zone"
        );
    }

    /// Jan 1, 2026 and Jan 1, 2027, 00:00 UTC.
    const START_2026: i64 = 1_767_225_600;
    const START_2027: i64 = 1_798_761_600;

    /// Every half hour of 2026 (UTC seconds), the two all-year tests'
    /// samples: P6-X24 (delta a1G F8) ends them at Jan 1, 2027, exclusive
    /// (the offset test ran 366 days, one day into 2027).
    fn half_hours_of_2026() -> impl Iterator<Item = i64> {
        (START_2026..START_2027).step_by(1800)
    }

    /// P6-X24: the samples are 2026's and only 2026's: 365 × 48 of them,
    /// the last at Dec 31, 23:30 UTC. Red with the old 366-day end: 17,568.
    #[test]
    fn the_all_year_samples_cover_2026_and_nothing_more() {
        let all: Vec<i64> = half_hours_of_2026().collect();
        assert_eq!(all.len(), 365 * 48);
        assert_eq!(all.first(), Some(&START_2026));
        let last = *all.last().expect("samples");
        assert_eq!(civil_from_days(last.div_euclid(86_400)), (2026, 12, 31));
        assert_eq!(last.rem_euclid(86_400), 23 * 3_600 + 30 * 60, "23:30 UTC");
    }

    /// P6-X24 (delta a5N2 F1, judged): an instant past the tzdb's range
    /// (jiff stops at year 9999), such as the "about <date>" of a Future of
    /// i32::MAX blocks, falls back to the UTC day: no panic, never
    /// Jan 1, 1970.
    #[test]
    fn local_days_past_the_tzdbs_range_is_the_utc_day() {
        let far = 1_795_000_000 + i64::from(i32::MAX) * 120;
        assert_eq!(offset_at(far, &ny()), None, "past jiff's range");
        assert_eq!(local_days(far, &ny()), far.div_euclid(86_400));
        let (year, _, _) = civil_from_days(local_days(far, &ny()));
        assert!(year > 9_999, "year {year}");
    }

    /// P6-V30b: the activity/home `"Mon D"` fallback names the local day,
    /// and the year test compares local years.
    #[test]
    fn relative_time_names_the_local_day() {
        let (utc, new_york) = (TimeZone::UTC, ny());
        let ts = 1_794_798_000; // Nov 16, 2026, 03:00 UTC
        let now = ts + 30 * 86_400;
        assert_eq!(relative_time_in(ts, now, &utc), "Nov 16");
        assert_eq!(relative_time_in(ts, now, &new_york), "Nov 15");
        let new_year = 1_798_772_400; // Jan 1, 2027, 03:00 UTC
        let later = new_year + 30 * 86_400;
        assert_eq!(relative_time_in(new_year, later, &utc), "Jan 1");
        assert_eq!(relative_time_in(new_year, later, &new_york), "Dec 31, 2026");
    }

    /// P6-BADGE-2 item 1: the ONE status → user-word mapping, across every
    /// state and the locked/unlocked split. A row at height `h` under `tip`
    /// has `tip − h + 1` confirmations.
    #[test]
    fn status_badge_maps_every_state() {
        // (status, height, tip, instant_locked, word, badge, lock)
        let cases = [
            // Not in a block → "0/6" (the user's word for the unconfirmed).
            (
                TxStatus::Unconfirmed,
                None,
                Some(1_000),
                false,
                "Unconfirmed 0/6",
                BadgeStatus::Pending,
                false,
            ),
            // In a block, under six → "n/6" (5 confs: 1000−996+1).
            (
                TxStatus::Confirmed,
                Some(996),
                Some(1_000),
                false,
                "Unconfirmed 5/6",
                BadgeStatus::Pending,
                false,
            ),
            (
                TxStatus::Confirmed,
                Some(998),
                Some(1_000),
                false,
                "Unconfirmed 3/6",
                BadgeStatus::Pending,
                false,
            ),
            // Six or more → "Confirmed", no count (6 confs: 1000−995+1).
            (
                TxStatus::Confirmed,
                Some(995),
                Some(1_000),
                false,
                "Confirmed",
                BadgeStatus::Confirmed,
                false,
            ),
            // Past six (7 confs: 1000−994+1) is still "Confirmed".
            (
                TxStatus::Confirmed,
                Some(994),
                Some(1_000),
                false,
                "Confirmed",
                BadgeStatus::Confirmed,
                false,
            ),
            // The ledger's Final (ChainLock) → "Confirmed", no count.
            (
                TxStatus::Final,
                Some(996),
                Some(1_000),
                false,
                "Confirmed",
                BadgeStatus::Confirmed,
                false,
            ),
            // InstantSend-locked: unmined → "0/6" WITH the lock icon.
            (
                TxStatus::Instant,
                None,
                Some(1_000),
                false,
                "Unconfirmed 0/6",
                BadgeStatus::Pending,
                true,
            ),
            // Mined, one block deep, NOT locked: still counting —
            // "Unconfirmed 1/6" (six blocks for an unlocked payment; the
            // ledger's `Confirmed` state only says "mined").
            (
                TxStatus::Confirmed,
                Some(1_000),
                Some(1_000),
                false,
                "Unconfirmed 1/6",
                BadgeStatus::Pending,
                false,
            ),
            // Locked once in a block (1 conf: 1000−1000+1) → "Confirmed" WITH the lock.
            (
                TxStatus::Confirmed,
                Some(1_000),
                Some(1_000),
                true,
                "Confirmed",
                BadgeStatus::Confirmed,
                true,
            ),
            // Locked but still under six once mined → still "Confirmed" (the
            // lock means one block is enough — item 1).
            (
                TxStatus::Confirmed,
                Some(998),
                Some(1_000),
                true,
                "Confirmed",
                BadgeStatus::Confirmed,
                true,
            ),
            // The contract-change states keep their words untouched.
            (
                TxStatus::Unverified,
                None,
                Some(1_000),
                false,
                "",
                BadgeStatus::Unverified,
                false,
            ),
            (
                TxStatus::Conflicted,
                None,
                Some(1_000),
                false,
                "",
                BadgeStatus::Conflicted,
                false,
            ),
            (
                TxStatus::Dropped,
                None,
                Some(1_000),
                false,
                "",
                BadgeStatus::Dropped,
                false,
            ),
            // A mined row with no tip cannot count → "Unconfirmed" (no count).
            (
                TxStatus::Confirmed,
                Some(998),
                None,
                false,
                "Unconfirmed",
                BadgeStatus::Pending,
                false,
            ),
        ];
        for (status, height, tip, instant_locked, word, badge, lock) in cases.iter() {
            let got = status_badge(*status, *height, *tip, *instant_locked, false);
            assert_eq!(got.badge, *badge, "{status:?} h={height:?}: badge");
            assert_eq!(&got.label, word, "{status:?} h={height:?}: word");
            assert_eq!(got.instant_locked, *lock, "{status:?} h={height:?}: lock");
        }
    }

    /// P6-X170 (the owner, 12-02): a coinbase row (mining or smartnode
    /// reward, operator fee) counts to 101 — the Maturing balance's spend
    /// rule — and reads "Confirmed" only at 101; a ChainLock (Final) does
    /// not shorten it. A plain payment keeps n/6.
    #[test]
    fn coinbase_rows_count_to_101() {
        let label = |status, tip, coinbase| {
            let b = status_badge(status, Some(1000), Some(tip), false, coinbase);
            (b.label, b.badge)
        };
        assert_eq!(
            label(TxStatus::Confirmed, 1001, true),
            ("Unconfirmed 2/101".to_owned(), BadgeStatus::Pending)
        );
        assert_eq!(
            label(TxStatus::Confirmed, 1005, true),
            ("Unconfirmed 6/101".to_owned(), BadgeStatus::Pending),
            "six blocks do not confirm a reward"
        );
        assert_eq!(
            label(TxStatus::Final, 1001, true),
            ("Unconfirmed 2/101".to_owned(), BadgeStatus::Pending),
            "a ChainLock does not shorten it"
        );
        assert_eq!(
            label(TxStatus::Confirmed, 1099, true),
            ("Unconfirmed 100/101".to_owned(), BadgeStatus::Pending)
        );
        assert_eq!(
            label(TxStatus::Confirmed, 1100, true),
            ("Confirmed".to_owned(), BadgeStatus::Confirmed),
            "101 confirmations: spendable, Confirmed"
        );
        assert_eq!(
            label(TxStatus::Confirmed, 1001, false),
            ("Unconfirmed 2/6".to_owned(), BadgeStatus::Pending),
            "a plain payment keeps n/6"
        );
        assert_eq!(COINBASE_CONFIRMATIONS, 101);
    }

    #[test]
    fn direction_titles_by_sign() {
        assert_eq!(direction_title(1), "Received");
        assert_eq!(direction_title(-1), "Sent");
        assert_eq!(direction_title(0), "Raptoreum");
    }

    /// A history row with `label`, `net_sats` and the consolidation flag.
    fn row(label: Option<&str>, net_sats: i64, consolidation: bool) -> TxSummary {
        TxSummary {
            txid: rl_core::Txid::ZERO,
            height: Some(10),
            timestamp: 0,
            status: TxStatus::Confirmed,
            net_sats,
            label: label.map(str::to_owned),
            instant_locked: false,
            consolidation,
            issue: None,
            reward: None,
            kind: Default::default(),
        }
    }

    #[test]
    fn row_title_prefers_label_then_asset_then_direction() {
        assert_eq!(
            row_title(&row(Some("alice"), -5, false), Some("RTM"), None),
            "alice",
            "the label wins"
        );
        assert_eq!(
            row_title(&row(None, 100, false), Some("TOK"), None),
            "TOK",
            "an asset row keeps its asset name"
        );
        assert_eq!(
            row_title(&row(None, 150_000_000, false), None, None),
            "Received",
            "a net gain reads Received"
        );
        assert_eq!(
            row_title(&row(None, -50_000_000, false), None, None),
            "Sent",
            "a net loss reads Sent"
        );
        assert_eq!(
            row_title(&row(None, 0, false), None, None),
            "Raptoreum",
            "a zero-net row keeps the network name"
        );
    }

    /// P6-V27 (finding 039 "Afterwards", consolidation spec §3.4): a
    /// consolidation row reads "Input consolidation", over its label too;
    /// a row without the flag (a 1-input self-send, a normal send) keeps
    /// the old title.
    #[test]
    fn a_consolidation_row_is_titled_input_consolidation() {
        assert_eq!(
            row_title(&row(None, -148_088, true), None, None),
            "Input consolidation"
        );
        assert_eq!(
            row_title(&row(Some("Savings"), -148_088, true), None, None),
            "Input consolidation",
            "the title wins over the destination's label"
        );
        assert_eq!(
            row_title(&row(None, -296, false), None, None),
            "Sent",
            "a self-send that is not a consolidation keeps its title"
        );
        assert_eq!(
            row_title(&row(Some("Savings"), -296, false), None, None),
            "Savings"
        );
    }

    /// P6-AS8 (asset-create spec §4): the issue rows read as what they are —
    /// "Created asset {name}" for a create, "Minted {name}" for a mint (the
    /// name the caller resolved for the row's asset), "Minted asset" when
    /// the name is unknown, and a user label still wins over both.
    #[test]
    fn row_title_issue_kinds() {
        let created = IssueKind::Created {
            name: "RLAS1.B4DA".to_string(),
        };
        let minted = IssueKind::Minted {
            asset_id: "591e02521b822d4ad2ae71679f8eb40de5e423b2627f084b0774a8ccd7442edb"
                .to_string(),
            amount: None,
        };
        // The create names its asset from the payload.
        assert_eq!(
            row_title(
                &row_with_issue(None, -100_000_000, Some(created.clone())),
                None,
                None
            ),
            "Created asset RLAS1.B4DA"
        );
        // A mint with the resolved name + the transfer's amount.
        assert_eq!(
            row_title(
                &row_with_issue(None, -100_000_000, Some(minted.clone())),
                Some("RLAS1.B4DA"),
                Some("1000")
            ),
            "Minted 1000 RLAS1.B4DA"
        );
        // A mint with the name but no transfer on the row.
        assert_eq!(
            row_title(
                &row_with_issue(None, -100_000_000, Some(minted.clone())),
                Some("RLAS1.B4DA"),
                None
            ),
            "Minted RLAS1.B4DA"
        );
        // The wallet's own label of the owner address hides no mint; on any
        // other row it stays.
        assert_eq!(
            row_title(
                &row_with_issue(
                    Some("Owner of RLAS1.B4DA"),
                    -100_000_000,
                    Some(minted.clone())
                ),
                Some("RLAS1.B4DA"),
                Some("1000")
            ),
            "Minted 1000 RLAS1.B4DA"
        );
        assert_eq!(
            row_title(
                &row_with_issue(Some("Owner of RLAS1.B4DA"), 5, None),
                None,
                None
            ),
            "Owner of RLAS1.B4DA"
        );
        // A mint without a known name.
        assert_eq!(
            row_title(
                &row_with_issue(None, -100_000_000, Some(minted)),
                None,
                Some("1000")
            ),
            "Minted asset"
        );
        // A user label still wins over the issue title.
        assert_eq!(
            row_title(
                &row_with_issue(Some("my mint"), -100_000_000, Some(created)),
                Some("RLAS1.B4DA"),
                Some("1000")
            ),
            "my mint"
        );
    }

    /// A history row with an issue kind (P6-AS8).
    fn row_with_issue(label: Option<&str>, net_sats: i64, issue: Option<IssueKind>) -> TxSummary {
        let mut t = row(label, net_sats, false);
        t.issue = issue;
        t
    }

    /// Fable 020 item 4 (card test): the pill's four states — "Scan paused"
    /// (with the incomplete fact demoted to the detail line), the retry
    /// countdown (error on the detail line), the incomplete range, and the
    /// plain phase text. P6-F014b adds the fifth: the honest step while a
    /// full-block pass runs.
    #[test]
    fn sync_pill_states() {
        // Paused wins over everything else…
        assert_eq!(
            sync_pill(
                SyncPhase::SteadyState,
                500,
                500,
                Some(1_458_000),
                Some("peers unreachable"),
                Some(42),
                true,
                None,
                false,
                None,
            ),
            (
                "Scan paused".to_owned(),
                false,
                "incomplete: history below 1458000 not scanned yet".to_owned(),
            ),
            "the pause beats the countdown; the fact rides the detail line"
        );
        // …and over a steady-state phase (a paused scan exits to
        // SteadyState — the pill must not read "Synced").
        assert_eq!(
            sync_pill(
                SyncPhase::SteadyState,
                500,
                500,
                None,
                None,
                None,
                true,
                None,
                false,
                None,
            ),
            ("Scan paused".to_owned(), false, String::new()),
        );
        // A backoff counts down, the error on the detail line (in user
        // words, P6-X59).
        assert_eq!(
            sync_pill(
                SyncPhase::Scanning,
                300,
                1_000,
                None,
                Some("peers unreachable"),
                Some(42),
                false,
                None,
                false,
                None,
            ),
            (
                "Retrying in 42 s".to_owned(),
                true,
                "No peers connected".to_owned(),
            ),
        );
        // While uncovered_below is set the range is reported (even in a
        // leftover SteadyState) — the plain percent never wins.
        assert_eq!(
            sync_pill(
                SyncPhase::SteadyState,
                900,
                900,
                Some(1_458_000),
                None,
                None,
                false,
                None,
                false,
                None,
            ),
            (
                "incomplete: history below 1458000 not scanned yet".to_owned(),
                true,
                String::new(),
            ),
        );
        // Otherwise the phase text, no detail.
        assert_eq!(
            sync_pill(
                SyncPhase::Scanning,
                624,
                1_000,
                None,
                None,
                None,
                false,
                None,
                false,
                None,
            ),
            ("Syncing 62 %".to_owned(), true, String::new()),
            "624 of 1000 is a real 62 %"
        );
        assert_eq!(
            sync_pill(
                SyncPhase::SteadyState,
                500,
                500,
                None,
                None,
                None,
                false,
                None,
                false,
                None,
            ),
            ("Synced · #500".to_owned(), false, String::new()),
        );
    }

    /// P6-X59 (rc.1 polish item 1, `home-error-*`): the backoff's detail
    /// line is user words, never Core's raw error. Every kind the pill can
    /// get — a startup phase (`"<phase>: <SpvError>"`, driver.rs) or the
    /// steady finality retry (`"finality (<phase>): <error>"`, spv.rs) —
    /// maps to existing wording: a no-peer failure to the peers pill's "No
    /// peers connected", anything else to no detail. Red before: the detail
    /// was the raw text, backticks and all.
    #[test]
    fn sync_pill_retry_detail_is_user_words() {
        let detail = |raw: &str| {
            sync_pill(
                SyncPhase::Headers,
                0,
                0,
                None,
                Some(raw),
                Some(8),
                false,
                None,
                false,
                None,
            )
        };
        for raw in [
            // rc.1's home-error shot (the offline world's dead endpoint).
            "headers: spv phase `headers` failed: no peer completed a handshake",
            "headers: spv phase `headers` failed: no usable endpoints: none resolved",
            "scanning: spv phase `scan` failed: scan: connect timed out",
            "finality (sml): spv phase `sml` failed: no peer completed a handshake",
        ] {
            assert_eq!(
                detail(raw),
                (
                    "Retrying in 8 s".to_owned(),
                    true,
                    "No peers connected".to_owned()
                ),
                "{raw:?}"
            );
        }
        for raw in [
            "scanning: wallet watch: store: database is locked",
            "finality (sporks): spv phase `sporks` failed: sporks: bad signature",
            "headers: spv phase `headers` failed: store: disk full",
        ] {
            assert_eq!(
                detail(raw),
                ("Retrying in 8 s".to_owned(), true, String::new()),
                "{raw:?}: no raw text, no detail"
            );
        }
    }

    /// P6-F014b (finding 014 item 5): while the full-block pass runs, the
    /// pill names what is happening instead of the finished-looking
    /// percentage — even at 100 % (the scan line read `scanning N/N eta
    /// 0s` while the blocks were still being fetched). The step beats the
    /// phase text but never the paused / retry states (no work runs in
    /// those), and it capitalizes the slot's sentence-style wording.
    #[test]
    fn sync_pill_shows_the_running_step() {
        assert_eq!(
            sync_pill(
                SyncPhase::Scanning,
                800,
                800,
                None,
                None,
                None,
                false,
                Some("reading 2,638 blocks for futures and assets"),
                false,
                None,
            ),
            (
                "Reading 2,638 blocks for futures and assets".to_owned(),
                true,
                String::new(),
            ),
            "100 % while the blocks are still fetched shows the step"
        );
        assert_eq!(
            sync_pill(
                SyncPhase::Scanning,
                1200,
                2000,
                None,
                None,
                None,
                false,
                Some("checking 1,720 withheld transactions"),
                false,
                None,
            ),
            (
                "Checking 1,720 withheld transactions".to_owned(),
                true,
                String::new(),
            ),
            "the withheld-resolution step names the count, grouped"
        );
        // The pause still wins over a step (nothing runs while paused).
        assert_eq!(
            sync_pill(
                SyncPhase::Scanning,
                1200,
                2000,
                None,
                None,
                None,
                true,
                Some("reading 2,638 blocks for futures and assets"),
                false,
                None,
            ),
            ("Scan paused".to_owned(), false, String::new()),
        );
        // …and the backoff countdown does.
        assert_eq!(
            sync_pill(
                SyncPhase::Scanning,
                1200,
                2000,
                None,
                Some("peers unreachable"),
                Some(7),
                false,
                Some("reading 2,638 blocks for futures and assets"),
                false,
                None,
            ),
            (
                "Retrying in 7 s".to_owned(),
                true,
                "No peers connected".to_owned(),
            ),
        );
        // No step: the plain phase text as before.
        assert_eq!(
            sync_pill(
                SyncPhase::Scanning,
                1200,
                2000,
                None,
                None,
                None,
                false,
                None,
                false,
                None,
            ),
            ("Syncing 60 %".to_owned(), true, String::new()),
        );
    }

    /// P6-M15 (the owner, 11-21, FINDINGS.md M15): once the wallet has settled
    /// this session, the per-block round at the tip keeps the pill green on
    /// "Synced · #h" (the height moving with the blocks); "Syncing" only
    /// when it is really behind or has not settled yet.
    #[test]
    fn sync_pill_stays_synced_through_a_routine_round() {
        let pill = |phase, height, target, step, steady_seen| {
            sync_pill(
                phase,
                height,
                target,
                None,
                None,
                None,
                false,
                step,
                steady_seen,
                None,
            )
        };
        let synced = |h: &str| (format!("Synced · #{h}"), false, String::new());
        // A fresh start, behind: Syncing with the real percentage.
        assert_eq!(
            pill(SyncPhase::Scanning, 624, 1_000, None, false),
            ("Syncing 62 %".to_owned(), true, String::new()),
        );
        // Near the tip but not settled yet this session: still Syncing
        // (999 of 1000 rounds to the "Syncing 100 %" the owner saw).
        assert_eq!(
            pill(SyncPhase::Scanning, 999, 1_000, None, false),
            ("Syncing 100 %".to_owned(), true, String::new()),
        );
        // Settled, then one new block: the header round and the scan round
        // both read Synced, the height following the scan.
        assert_eq!(
            pill(SyncPhase::Headers, 1_458_817, 1_458_818, None, true),
            synced("1,458,817"),
        );
        assert_eq!(
            pill(SyncPhase::Scanning, 1_458_818, 1_458_818, None, true),
            synced("1,458,818"),
        );
        // Exactly ROUTINE_ROUND_BLOCKS behind is still routine…
        assert_eq!(
            pill(SyncPhase::Scanning, 998, 1_000, None, true),
            synced("998"),
        );
        // …one more is behind: Syncing again (after sleep, offline).
        assert_eq!(
            pill(SyncPhase::Scanning, 997, 1_000, None, true),
            ("Syncing 100 %".to_owned(), true, String::new()),
        );
        assert_eq!(
            pill(SyncPhase::Scanning, 900, 1_000, None, true),
            ("Syncing 90 %".to_owned(), true, String::new()),
        );
        // A step at the tip (a full-block check of the new block) stays
        // Synced; behind, the step still names the work.
        assert_eq!(
            pill(
                SyncPhase::Scanning,
                800,
                800,
                Some("checking 3 withheld transactions"),
                true
            ),
            synced("800"),
        );
        assert_eq!(
            pill(
                SyncPhase::Scanning,
                1_200,
                2_000,
                Some("reading 2,638 blocks for futures and assets"),
                true
            ),
            (
                "Reading 2,638 blocks for futures and assets".to_owned(),
                true,
                String::new()
            ),
        );
        // Idle is never a routine round.
        assert_eq!(
            pill(SyncPhase::Idle, 0, 0, None, true),
            ("Syncing 0 %".to_owned(), true, String::new()),
        );
    }

    /// P6-M15: pause, retry and the incomplete range still win over a
    /// routine round (the restore page reuses these words unchanged).
    #[test]
    fn sync_pill_routine_round_never_hides_pause_retry_or_incomplete() {
        assert_eq!(
            sync_pill(
                SyncPhase::Scanning,
                500,
                500,
                None,
                None,
                None,
                true,
                None,
                true,
                None,
            ),
            ("Scan paused".to_owned(), false, String::new()),
        );
        assert_eq!(
            sync_pill(
                SyncPhase::Scanning,
                500,
                501,
                None,
                Some("peers unreachable"),
                Some(42),
                false,
                None,
                true,
                None,
            ),
            (
                "Retrying in 42 s".to_owned(),
                true,
                "No peers connected".to_owned()
            ),
        );
        assert_eq!(
            sync_pill(
                SyncPhase::SteadyState,
                900,
                900,
                Some(1_458_000),
                None,
                None,
                false,
                None,
                true,
                None,
            ),
            (
                "incomplete: history below 1458000 not scanned yet".to_owned(),
                true,
                String::new()
            ),
        );
    }

    /// P6-V44: the 12-hour text (the default) and the 24-hour one — no
    /// leading zero on the 12-hour hour, midnight 12 AM, noon 12 PM.
    #[test]
    fn wall_time_has_a_12_and_a_24_hour_form() {
        let day = 1_795_478_400; // Nov 24, 2026, 00:00 UTC
        let cases = [
            (0, "Nov 24, 2026, 12:00 AM", "Nov 24, 2026, 00:00"),
            (5 * 60, "Nov 24, 2026, 12:05 AM", "Nov 24, 2026, 00:05"),
            (9 * 3600, "Nov 24, 2026, 9:00 AM", "Nov 24, 2026, 09:00"),
            (12 * 3600, "Nov 24, 2026, 12:00 PM", "Nov 24, 2026, 12:00"),
            (
                14 * 3600 + 1800,
                "Nov 24, 2026, 2:30 PM",
                "Nov 24, 2026, 14:30",
            ),
            (
                23 * 3600 + 59 * 60,
                "Nov 24, 2026, 11:59 PM",
                "Nov 24, 2026, 23:59",
            ),
        ];
        for (secs, h12, h24) in cases {
            assert_eq!(wall_time(day + secs, 0, false), h12, "+{secs} s");
            assert_eq!(wall_time(day + secs, 0, true), h24, "+{secs} s");
        }
        assert_eq!(wall_time(0, 0, false), "—");
        // The brief's sample: 19:30 UTC is 2:30 PM EST.
        let ny = zone_by_id("America/New_York").expect("tzdb");
        let t = day + 19 * 3600 + 1800;
        assert_eq!(
            absolute_time_with(t, &ny, false),
            "Nov 24, 2026, 2:30 PM EST"
        );
        assert_eq!(absolute_time_with(t, &ny, true), "Nov 24, 2026, 14:30 EST");
    }

    /// P6-V44: a named zone's own offsets and label — Tokyo across the UTC
    /// midnight, New York's DST from the tzdb (EDT in July, EST in
    /// November) — and the settings' 12/24-hour switch.
    #[test]
    fn time_settings_format_in_their_zone() {
        let tokyo = TimeSettings {
            hour24: false,
            zone: zone_by_id("Asia/Tokyo").expect("tzdb"),
        };
        let t = 1_794_346_200; // Nov 10, 2026, 21:30 UTC
        assert_eq!(tokyo.absolute_time(t), "Nov 11, 2026, 6:30 AM JST");
        assert_eq!(tokyo.relative_time(t, t + 30 * 86_400), "Nov 11");
        assert_eq!(tokyo.zone_label_at(t), "JST");
        assert_eq!(tokyo.zone_id().as_deref(), Some("Asia/Tokyo"));
        let ny = TimeSettings {
            hour24: true,
            zone: zone_by_id("America/New_York").expect("tzdb"),
        };
        assert_eq!(ny.absolute_time(t), "Nov 10, 2026, 16:30 EST");
        assert_eq!(ny.relative_time(t, t + 30 * 86_400), "Nov 10");
        let july = 1_783_180_800; // Jul 4, 2026, 16:00 UTC
        assert_eq!(ny.absolute_time(july), "Jul 4, 2026, 12:00 EDT");
        assert_eq!(ny.offset_at(july), Some(-14_400));
        assert_eq!(ny.absolute_time(0), "—");
    }

    /// P6-V44: one drop-down line per zone — the ID, the abbreviation now
    /// and the offset; a numeric abbreviation shows the offset once. A
    /// zone ID in any case is saved in the tzdb's spelling.
    #[test]
    fn a_zone_describes_itself_for_the_drop_down() {
        let nov = 1_795_478_400; // Nov 24, 2026
        let line = |id: &str| describe_zone(&zone_by_id(id).expect("tzdb"), nov);
        assert_eq!(line("Asia/Tokyo"), "Asia/Tokyo (JST, UTC+9)");
        assert_eq!(line("America/New_York"), "America/New_York (EST, UTC-5)");
        assert_eq!(
            describe_zone(
                &zone_by_id("America/New_York").expect("tzdb"),
                1_783_180_800
            ),
            "America/New_York (EDT, UTC-4)"
        );
        assert_eq!(line("Asia/Dubai"), "Asia/Dubai (UTC+4)");
        assert_eq!(line("Asia/Kolkata"), "Asia/Kolkata (IST, UTC+5:30)");
        assert_eq!(line("UTC"), "UTC (UTC)");
        assert_eq!(
            canonical_zone_id("asia/tokyo").as_deref(),
            Some("Asia/Tokyo")
        );
        assert_eq!(canonical_zone_id("Mars/Olympus_Mons"), None);
    }
}

/// P6-X37 (the owner, 11-26): the browsed-amount formatter and the history
/// rows' local times. Pure functions at fixed decimals and zones — no
/// process-wide state is read or written here (the UI tests own that).
#[cfg(test)]
mod x37_tests {
    use super::*;

    const EXAMPLE: u64 = 123_456_789_012; // 1,234.56789012 RTM

    /// 0..8 places: cut, never rounded up, always exactly that many digits.
    #[test]
    fn browse_number_cuts_to_exactly_n_decimals() {
        let want = [
            "1,234",
            "1,234.5",
            "1,234.56",
            "1,234.567",
            "1,234.5678",
            "1,234.56789",
            "1,234.567890",
            "1,234.5678901",
            "1,234.56789012",
        ];
        for (places, w) in (0u8..=8).zip(want) {
            assert_eq!(browse_number_with(EXAMPLE, places), w, "{places} places");
        }
        // Fixed width: whole RTM still shows its zeros.
        assert_eq!(browse_number_with(91_200_000_000, 2), "912.00");
        assert_eq!(browse_number_with(91_200_000_000, 0), "912");
        assert_eq!(browse_number_with(91_200_000_000, 8), "912.00000000");
        // The owner's edge: the next digit is a 6, still cut.
        assert_eq!(browse_number_with(45_640_000_623_425, 2), "456,400.00");
        assert_eq!(browse_number_with(99_999_999, 2), "0.99", "never 1.00");
        assert_eq!(browse_number_with(199_999_999, 0), "1", "never 2");
    }

    /// A non-zero amount that would show as zero says so, at every width;
    /// exact zero is zero.
    #[test]
    fn a_tiny_amount_is_never_shown_as_zero() {
        assert_eq!(browse_number_with(900_000, 2), "< 0.01"); // 0.009 RTM
        assert_eq!(browse_number_with(900_000, 3), "0.009");
        assert_eq!(browse_number_with(900_000, 4), "0.0090");
        assert_eq!(browse_number_with(1, 0), "< 1");
        assert_eq!(browse_number_with(50_000_000, 0), "< 1"); // 0.5 RTM
        assert_eq!(browse_number_with(1, 1), "< 0.1");
        assert_eq!(browse_number_with(1, 2), "< 0.01");
        assert_eq!(browse_number_with(1, 4), "< 0.0001");
        assert_eq!(browse_number_with(1, 7), "< 0.0000001");
        assert_eq!(browse_number_with(1, 8), "0.00000001");
        assert_eq!(browse_number_with(0, 0), "0");
        assert_eq!(browse_number_with(0, 2), "0.00");
        assert_eq!(browse_number_with(0, 8), "0.00000000");
        assert_eq!(browse_amount_with(0, 2), "0.00 RTM");
        assert_eq!(browse_amount_with(900_000, 2), "< 0.01 RTM");
        // One whole RTM plus dust is "1.00", not "< …" (only a zero shows so).
        assert_eq!(browse_number_with(100_000_001, 2), "1.00");
    }

    /// The signed row form: the sign first (the row colours "+"), the
    /// magnitude cut the same way for a send.
    #[test]
    fn browse_net_keeps_the_sign_and_cuts_the_magnitude() {
        assert_eq!(browse_net_with(150_000_000, 2), "+1.50 RTM");
        assert_eq!(browse_net_with(-40_000_000, 2), "-0.40 RTM");
        assert_eq!(
            browse_net_with(-123_456_789_012, 2),
            "-1,234.56 RTM",
            "a send is cut toward zero, never -1,234.57"
        );
        assert_eq!(browse_net_with(0, 2), "0.00 RTM");
        assert_eq!(browse_net_with(900_000, 2), "+< 0.01 RTM");
        assert_eq!(browse_net_with(-900_000, 2), "-< 0.01 RTM");
        assert_eq!(browse_net_with(-1, 0), "-< 1 RTM");
        assert_eq!(browse_net_with(-123_456_789_012, 8), "-1,234.56789012 RTM");
    }

    /// Large numbers group like today; the extremes neither panic nor wrap.
    #[test]
    fn large_amounts_group_and_the_extremes_hold() {
        assert_eq!(
            browse_amount_with(2_100_000_000_000_000, 2),
            "21,000,000.00 RTM"
        );
        assert_eq!(browse_amount_with(u64::MAX, 2), "184,467,440,737.09 RTM");
        assert_eq!(browse_net_with(i64::MIN, 2), "-92,233,720,368.54 RTM");
        assert_eq!(browse_net_with(i64::MAX, 0), "+92,233,720,368 RTM");
    }

    /// A missing or out-of-range choice means 2.
    #[test]
    fn out_of_range_decimals_mean_two() {
        for (n, want) in [
            (0, 0),
            (2, 2),
            (8, 8),
            (9, 2),
            (-1, 2),
            (255, 2),
            (i64::MAX, 2),
        ] {
            assert_eq!(valid_rtm_decimals(n), want, "{n}");
        }
        assert_eq!(browse_number_with(EXAMPLE, 9), "1,234.56");
        assert_eq!(browse_number_with(EXAMPLE, u8::MAX), "1,234.56");
    }

    /// Never overstated, never a whole step under: across a spread of
    /// amounts and every width, the shown number is at most the amount and
    /// the gap is below one shown step ("< x" shows only for 0 < amount <
    /// one step), with exactly `places` fraction digits.
    #[test]
    fn the_shown_number_is_never_more_than_the_amount() {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..2_000 {
            // A 64-bit LCG (Knuth's MMIX constants), shifted to vary sizes.
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let sats = x >> (x % 50);
            for places in 0u8..=8 {
                let step = 10u64.pow(u32::from(8 - places));
                let shown = browse_number_with(sats, places);
                if let Some(rest) = shown.strip_prefix("< ") {
                    assert!(sats > 0 && sats < step, "{sats} at {places}: {shown}");
                    assert_eq!(rest, browse_number_with(step, places));
                    continue;
                }
                let digits: String = shown.chars().filter(char::is_ascii_digit).collect();
                let back = digits.parse::<u128>().unwrap_or(u128::MAX) * u128::from(step);
                assert!(back <= u128::from(sats), "{sats} at {places}: {shown}");
                assert!(
                    u128::from(sats) - back < u128::from(step),
                    "{sats}: {shown}"
                );
                let frac = shown.split('.').nth(1).map_or(0, str::len);
                assert_eq!(frac, usize::from(places), "{shown}: exactly {places}");
            }
        }
    }

    /// The live example under the chips follows the pick.
    #[test]
    fn the_settings_example_follows_the_pick() {
        assert_eq!(
            decimals_example(2),
            "Amounts always rounded down: 1,234.56789012 RTM shows as 1,234.56 RTM."
        );
        assert_eq!(
            decimals_example(0),
            "Amounts always rounded down: 1,234.56789012 RTM shows as 1,234 RTM."
        );
        assert_eq!(
            decimals_example(4),
            "Amounts always rounded down: 1,234.56789012 RTM shows as 1,234.5678 RTM."
        );
        assert_eq!(
            decimals_example(8),
            "Amounts show in full: 1,234.56789012 RTM."
        );
    }

    fn zone(id: &str) -> TimeZone {
        zone_by_id(id).unwrap_or_else(|| panic!("the tzdb has no {id}"))
    }

    /// Nov 26, 2026, 00:00 UTC.
    const NOV26: i64 = 1_795_651_200;

    /// Today / Yesterday flip at local midnight; older days show the date;
    /// 12-hour times are upper-case AM/PM, as in the tx detail (the owner
    /// 11-26), and 24-hour times keep the shape.
    #[test]
    fn row_time_rolls_over_at_local_midnight() {
        let utc = TimeZone::UTC;
        let t = |ts, now, h24| row_time_with(ts, now, &utc, h24);
        let late = NOV26 - 1; // Nov 25, 23:59:59
        assert_eq!(t(late, late, false), "Today - 11:59 PM");
        assert_eq!(t(late, NOV26, false), "Yesterday - 11:59 PM");
        assert_eq!(t(late, NOV26, true), "Yesterday - 23:59");
        assert_eq!(t(NOV26, NOV26 + 30, false), "Today - 12:00 AM");
        assert_eq!(t(NOV26, NOV26 + 30, true), "Today - 00:00");
        assert_eq!(t(NOV26 + 43_500, NOV26 + 50_000, false), "Today - 12:05 PM");
        assert_eq!(t(NOV26 + 33_900, NOV26 + 50_000, true), "Today - 09:25");
        // Two days back: the date (this year).
        let nov24 = NOV26 - 2 * 86_400 + 15 * 3600 + 42 * 60;
        assert_eq!(t(nov24, NOV26, false), "Nov 24 - 3:42 PM");
        assert_eq!(t(nov24, NOV26, true), "Nov 24 - 15:42");
        // Yesterday becomes a date at the next midnight.
        assert_eq!(t(late, NOV26 + 86_400, false), "Nov 25 - 11:59 PM");
        // No time; and a clock ahead of ours (tomorrow) shows its date.
        assert_eq!(t(0, NOV26, false), "—");
        assert_eq!(t(NOV26 + 86_400 + 60, NOV26, false), "Nov 27 - 12:01 AM");
    }

    /// The year shows only for an earlier year, so it is never ambiguous;
    /// "Yesterday" still wins across New Year.
    /// P6-X80: the old-backup question, singular and plural, with the
    /// oldest send's local day (the year only when it is not this year's).
    #[test]
    fn held_sends_question_names_the_count_and_the_day() {
        let utc = TimeZone::UTC;
        // 2026-11-10 12:00 UTC, asked on 2026-11-27.
        let since = 1_794_312_000;
        let now = 1_795_780_800;
        assert_eq!(
            held_sends_question(2, since, now, &utc),
            "This backup has 2 unconfirmed payments from Nov 10. They may have been dropped \
             already, and you may have paid again since. Send them again?"
        );
        assert_eq!(
            held_sends_question(1, since, now, &utc),
            "This backup has 1 unconfirmed payment from Nov 10. It may have been dropped \
             already, and you may have paid again since. Send it again?"
        );
        // An earlier year names it.
        assert_eq!(
            held_sends_question(3, since - 365 * 86_400, now, &utc),
            "This backup has 3 unconfirmed payments from Nov 10, 2025. They may have been \
             dropped already, and you may have paid again since. Send them again?"
        );
    }

    #[test]
    fn row_time_names_an_earlier_year() {
        let utc = TimeZone::UTC;
        let jan1 = 1_798_761_600; // Jan 1, 2027, 00:00 UTC
        let now = jan1 + 600;
        let dec30 = jan1 - 2 * 86_400 + 56_520; // Dec 30, 2026, 15:42 UTC
        assert_eq!(
            row_time_with(jan1 - 600, now, &utc, false),
            "Yesterday - 11:50 PM"
        );
        assert_eq!(
            row_time_with(dec30, now, &utc, false),
            "Dec 30, 2026 - 3:42 PM"
        );
        assert_eq!(
            row_time_with(dec30, now, &utc, true),
            "Dec 30, 2026 - 15:42"
        );
        // From Nov 26, 2026: Nov 10 this year, and Nov 10 last year.
        let nov10 = 1_794_268_800 + 56_520; // Nov 10, 2026, 15:42 UTC
        assert_eq!(row_time_with(nov10, NOV26, &utc, false), "Nov 10 - 3:42 PM");
        let nov10_2025 = nov10 - 365 * 86_400;
        assert_eq!(
            row_time_with(nov10_2025, NOV26, &utc, false),
            "Nov 10, 2025 - 3:42 PM"
        );
    }

    /// Across New York's Nov 1 change (EDT to EST at 06:00 UTC) each row
    /// takes its OWN instant's offset, and "Today" is the local day.
    #[test]
    fn row_time_reads_each_rows_offset_across_the_dst_change() {
        let ny = zone("America/New_York");
        let noon = 1_793_552_400; // Nov 1, 2026, 12:00 EST (17:00 UTC)
        let t = |ts, h24| row_time_with(ts, noon, &ny, h24);
        assert_eq!(t(1_793_509_200, false), "Today - 1:00 AM"); // 05:00 UTC, EDT
        assert_eq!(t(1_793_512_800, false), "Today - 1:00 AM"); // 06:00 UTC, EST
        assert_eq!(t(1_793_516_400, false), "Today - 2:00 AM"); // 07:00 UTC, EST
        assert_eq!(t(1_793_516_400, true), "Today - 02:00");
        // Oct 31, 23:30 EDT (Nov 1, 03:30 UTC): yesterday in New York,
        // though it is Nov 1 in UTC.
        assert_eq!(t(1_793_503_800, false), "Yesterday - 11:30 PM");
        assert_eq!(
            row_time_with(1_793_503_800, noon, &TimeZone::UTC, false),
            "Today - 3:30 AM"
        );
    }

    /// The same instant in two zones: Tokyo's day and clock, or New York's
    /// (the manual-zone case; the UI test drives the real switch).
    #[test]
    fn row_time_follows_the_zone_it_is_given() {
        let ts = 1_794_346_200; // Nov 10, 2026, 21:30 UTC
        let (tokyo, ny) = (zone("Asia/Tokyo"), zone("America/New_York"));
        let early = 1_794_366_000; // Nov 11, 03:00 UTC: Tokyo noon, NY 22:00 on the 10th
        assert_eq!(row_time_with(ts, early, &tokyo, false), "Today - 6:30 AM");
        assert_eq!(row_time_with(ts, early, &ny, false), "Today - 4:30 PM");
        let later = early + 17 * 3600; // Nov 11, 20:00 UTC: Tokyo the 12th, NY the 11th
        assert_eq!(
            row_time_with(ts, later, &tokyo, false),
            "Yesterday - 6:30 AM"
        );
        assert_eq!(row_time_with(ts, later, &ny, true), "Yesterday - 16:30");
        // The settings' own form reads the same function.
        let s = TimeSettings {
            hour24: false,
            zone: tokyo,
        };
        assert_eq!(s.row_time(ts, early), "Today - 6:30 AM");
    }
}
