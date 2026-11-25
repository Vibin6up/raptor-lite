//! Home screen formatting (P5-B1-1 decisions 1, 2 and 4): RTM amounts, signed
//! nets, fiat lines, heights, sync percents and relative times.
//!
//! Pure functions, unit-tested in `tests/format.rs` (decision 4: 0, 1 sat,
//! 1 RTM, 21 M RTM, negative nets, percent rounding, height grouping). No
//! state, no I/O — the view-models (src/vm/home.rs) call them and write the
//! strings to the `Home` global (ui/screens/home.slint).

use rl_core::api::{
    FINALITY_DEPTH, FiatPrice, FutureLock, PeerSummary, SyncPhase, TxStatus, TxSummary,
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
#[must_use]
pub fn status_badge(
    status: TxStatus,
    height: Option<u32>,
    tip: Option<u32>,
    instant_locked: bool,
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
    let confirmed = status == TxStatus::Final
        || confs.is_some_and(|c| c >= FINAL_DEPTH)
        || (locked && in_block);
    if confirmed {
        return StatusBadge {
            badge: BadgeStatus::Confirmed,
            // The VM owns the word (the badge renders the label, falling back
            // to the status word only when it is empty).
            label: "Confirmed".to_string(),
            instant_locked: locked,
        };
    }
    // Not yet confirmed: "0/6" while unmined, "n/6" while mined under six, or
    // just "Unconfirmed" when the count cannot be computed (no tip yet).
    let label = match (in_block, confs) {
        (false, _) => format!("Unconfirmed 0/{FINAL_DEPTH}"),
        (true, Some(c)) => format!("Unconfirmed {c}/{FINAL_DEPTH}"),
        (true, None) => "Unconfirmed".to_string(),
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
    format!("{large} {small}")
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
) -> (String, bool) {
    if let Some(base) = uncovered_below {
        // One line, the CLI's exact wording — the history below `base`
        // has not been scanned yet, so the wallet is not synced.
        return (
            format!("incomplete: history below {base} not scanned yet"),
            true,
        );
    }
    match phase {
        SyncPhase::SteadyState => (
            format!("Synced · #{}", group_digits(u64::from(height))),
            false,
        ),
        SyncPhase::Idle | SyncPhase::Headers | SyncPhase::Scanning => {
            (format!("Syncing {} %", sync_percent(height, target)), true)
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
///   `"Retrying in N s"`, dot instant, `last_error` in the detail line.
/// - `uncovered_below` set (Fable 016 D3): the one-line incomplete message
///   — nothing reports synced while it is set.
/// - otherwise the phase text from [`sync_text`] (`"Synced · #h"` /
///   `"Syncing 62 %"`, the real percentage from height / target).
///
/// P6-F014b (finding 014 item 5): `step` is the runtime's honest step
/// (read from `rl_core::spv::spv_sync_step`) — while the hidden
/// catch-up or the withheld-resolution full-block fetch runs, the pill
/// shows WHAT IS HAPPENING (`"Verifying the last 720 blocks"`,
/// `"Checking 1,720 withheld transactions"`) instead of a
/// finished-looking percentage (`"Syncing 100 %"` while the blocks are
/// still being fetched). It beats the plain phase text but never the
/// paused / retry states (no work runs in those).
///
/// P6-M15 (Michael 11-21, FINDINGS.md M15): `steady_seen` = the wallet has
/// reached a settled steady state this session (`HomeVm` latches it). From
/// then on a [`routine_round`] — the per-block check at the tip — keeps the
/// pill green on `"Synced · #h"` (the height moving as blocks land): no
/// step and no percentage, so a new block every ~2 minutes never flips it
/// to a purple "Syncing 100 %". "Syncing n %" (or the step) is only for a
/// wallet that is really behind, or has not settled yet this session. Two
/// states only — no third word (decided with Michael). Pause and retry
/// still win; an uncovered range is never a routine round.
#[must_use]
#[allow(clippy::too_many_arguments)] // P6-F014b step (8th), P6-M15 latch (9th)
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
) -> (String, bool, String) {
    if scan_paused {
        // Paused wins: nothing is progressing — a retry countdown cannot
        // elapse while the scan is stopped, and an uncovered range stays
        // uncovered for exactly that reason. The incomplete fact (if any)
        // is kept in the detail line.
        let detail = uncovered_below
            .map(|base| format!("incomplete: history below {base} not scanned yet"))
            .unwrap_or_default();
        return ("Scan paused".to_owned(), false, detail);
    }
    if let Some(secs) = next_retry_secs {
        // A failing phase is backing off: the countdown beats the plain
        // percentage, and the user-safe error rides the detail line.
        return (
            format!("Retrying in {secs} s"),
            true,
            last_error.unwrap_or_default().to_owned(),
        );
    }
    if steady_seen && routine_round(phase, height, target, uncovered_below, last_error) {
        // P6-M15: a routine round at the tip — still synced.
        return (
            format!("Synced · #{}", group_digits(u64::from(height))),
            false,
            String::new(),
        );
    }
    if let Some(step) = step {
        // Work is running: name it (the leading letter capitalized —
        // the slot's wording is sentence-style for the CLI line).
        let mut chars = step.chars();
        let text = match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => String::new(),
        };
        return (text, true, String::new());
    }
    let (text, syncing) = sync_text(phase, height, target, uncovered_below);
    (text, syncing, String::new())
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
/// - Otherwise `"8 peers · 5 groups"` (singulars for 1). The tone comes from
///   the share of the limit, so a different `peer_limit` still colours
///   sensibly: ≥ 75 % `good`, ≥ 37 % `warn`, more than 0 `bad` — with the
///   limit 8 that is 6-8 / 3-5 / 1-2 (Michael's bands).
///
/// Not colour alone: the words carry the count, and `label` is the
/// accessible sentence ("8 of 8 peers connected, 5 network groups").
#[must_use]
pub fn peers_pill(peers: Option<PeerSummary>) -> (String, StatusTone, String) {
    let Some(p) = peers else {
        return (
            "Connecting…".to_owned(),
            StatusTone::Off,
            "Connecting to peers".to_owned(),
        );
    };
    if p.connected == 0 {
        return (
            "No peers".to_owned(),
            StatusTone::Off,
            "No peers connected".to_owned(),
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
    let peer_word = if p.connected == 1 { "peer" } else { "peers" };
    let group_word = if p.distinct_subnets == 1 {
        "group"
    } else {
        "groups"
    };
    let net_word = if p.distinct_subnets == 1 {
        "network group"
    } else {
        "network groups"
    };
    (
        format!(
            "{} {peer_word} · {} {group_word}",
            p.connected, p.distinct_subnets
        ),
        tone,
        format!(
            "{} of {} peers connected, {} {net_word}",
            p.connected, p.limit, p.distinct_subnets
        ),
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
/// `now`'s) — the LOCAL day (P6-V30b, [`local_offset_at`]). Future
/// timestamps clamp to `"just now"`; non-positive ones (no mined time, no
/// first-seen time) show `"—"`.
///
/// P6-V44: "local" is the effective display zone ([`time_settings`]: the
/// manual zone while Settings > Time turns it on, else the detected one).
#[must_use]
pub fn relative_time(timestamp: i64, now: i64) -> String {
    time_settings().relative_time(timestamp, now)
}

/// [`relative_time`] with the zone as a parameter (the test seam, as
/// [`absolute_time_in`]): the `"Mon D"` fallback names each instant's day
/// on the wall clock `zone` gives at that instant.
#[must_use]
pub fn relative_time_in(timestamp: i64, now: i64, zone: impl Fn(i64) -> Option<i32>) -> String {
    if timestamp <= 0 {
        return "—".to_owned();
    }
    if timestamp > now {
        return "just now".to_owned();
    }
    let dt = now - timestamp;
    if dt < 60 {
        return "just now".to_owned();
    }
    if dt < 3600 {
        return format!("{} min ago", dt / 60);
    }
    if dt < 86_400 {
        return format!("{} h ago", dt / 3600);
    }
    if dt < 604_800 {
        return format!("{} d ago", dt / 86_400);
    }
    let (y, m, d) = civil_from_days(local_days(timestamp, &zone));
    let (ny, _, _) = civil_from_days(local_days(now, &zone));
    let mon = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(m - 1) as usize];
    if y == ny {
        format!("{mon} {d}")
    } else {
        format!("{mon} {d}, {y}")
    }
}

/// Absolute time for the tx detail's timestamp (P5-B1-3): `Jan 12, 2026,
/// 14:30` on the user's clock (the mined time / first-seen time, Unix
/// seconds). The day part reuses `civil_from_days`; non-positive timestamps
/// (no mined time) show `"—"`.
///
/// P6-V30b: local time, at the offset [`local_offset_at`] finds for THAT
/// instant (a July tx read in November shows summer time). When the zone
/// can't be read the time is UTC and says so (`"Jan 12, 2026, 14:30 UTC"`).
///
/// P6-V30c (Michael 11-24: times near a date rollover or a DST change may go
/// into a tax record): the time carries its zone, named for THAT instant —
/// `"Jul 4, 2026, 12:00 EDT"`, `"Dec 15, 2026, 09:00 EST"` — by
/// [`zone_label`] from the machine's zone ID ([`system_zone_id`]). The offset
/// stays [`local_offset_at`]'s: the name only labels it.
///
/// P6-V44: in the effective display zone and hour format
/// ([`time_settings`]) — 12-hour by default (`"Nov 24, 2026, 2:30 PM EST"`),
/// `"Nov 24, 2026, 14:30 EST"` with the 24-hour setting.
#[must_use]
pub fn absolute_time(timestamp: i64) -> String {
    time_settings().absolute_time(timestamp)
}

/// [`absolute_time`] with the zone as parameters (the test seam): `zone`
/// maps an instant to the UTC offset in force then (seconds east), `None`
/// when unknown; `zone_id` is the IANA zone ID the label is named from
/// (`"America/New_York"`), `None` when it can't be read.
///
/// The offset is read once and drives both the wall time and the label, so
/// the two can't disagree: [`zone_label`] shows letters only when the zone's
/// rule puts that same offset at that instant.
///
/// P6-V44: the 24-hour text (the V30b/V30c tests' format); the screens go
/// through [`absolute_time_with`] and the hour setting.
#[must_use]
pub fn absolute_time_in(
    timestamp: i64,
    zone: impl Fn(i64) -> Option<i32>,
    zone_id: Option<&str>,
) -> String {
    absolute_time_with(timestamp, zone, zone_id, true)
}

/// [`absolute_time_in`] with the hour format (P6-V44): `hour24` false is
/// the 12-hour text (`"Nov 24, 2026, 2:30 PM EST"`), true the 24-hour one
/// (`"Nov 24, 2026, 14:30 EST"`).
#[must_use]
pub fn absolute_time_with(
    timestamp: i64,
    zone: impl Fn(i64) -> Option<i32>,
    zone_id: Option<&str>,
    hour24: bool,
) -> String {
    if timestamp <= 0 {
        return "—".to_owned();
    }
    match zone(timestamp) {
        Some(offset) => format!(
            "{} {}",
            wall_time(timestamp, offset, hour24),
            zone_label(timestamp, offset, zone_id)
        ),
        None => format!("{} UTC", wall_time(timestamp, 0, hour24)),
    }
}

/// The zone label after a time shown at `offset` (seconds east) for the
/// instant `timestamp` (P6-V30c): the tzdb abbreviation `zone_id` has AT
/// THAT INSTANT (`"EDT"` in July, `"EST"` in December) when it is letters
/// and the zone's rule gives the same offset then; otherwise the offset
/// itself, [`utc_offset_label`] (`"UTC+4"`, `"UTC-3:30"`). So a numeric
/// tzdb abbreviation (`"+04"`), an unread or unknown zone ID, or a rule
/// that disagrees with the clock (an OS with DST adjustment off, a `TZ`
/// unlike the system zone) never shows letters: a letter label always names
/// the offset the time was shown at.
#[must_use]
pub fn zone_label(timestamp: i64, offset: i32, zone_id: Option<&str>) -> String {
    zone_id
        .and_then(|id| zone_abbreviation(timestamp, offset, id))
        .unwrap_or_else(|| utc_offset_label(offset))
}

/// `zone_id`'s tzdb abbreviation at `timestamp`, if it is letters and the
/// zone's offset then is `offset`. chrono-tz's lookup is a table search
/// that never panics (every instant falls in exactly one span).
fn zone_abbreviation(timestamp: i64, offset: i32, zone_id: &str) -> Option<String> {
    use chrono::{DateTime, Offset as _, TimeZone as _};
    use chrono_tz::{OffsetName as _, Tz};
    let tz: Tz = zone_id.parse().ok()?;
    let utc = DateTime::from_timestamp(timestamp, 0)?.naive_utc();
    let at = tz.offset_from_utc_datetime(&utc);
    if at.fix().local_minus_utc() != offset {
        return None;
    }
    let abbr = at.abbreviation()?;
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
        (0, 0) => format!("UTC{sign}{h}"),
        (_, 0) => format!("UTC{sign}{h}:{m:02}"),
        _ => format!("UTC{sign}{h}:{m:02}:{s:02}"),
    }
}

/// The machine's IANA zone ID (`"America/New_York"`), the source of zone
/// NAMES (P6-V30c), or `None` when it can't be read. On Unix a set `TZ`
/// wins, as it does for chrono's `Local` (the offset source), so the name
/// and the offset come from the same zone; otherwise iana-time-zone asks
/// the OS (`/etc/localtime`, the Windows zone). A `TZ` the tzdb doesn't
/// name (a POSIX rule, a file path) gets no letters: [`zone_label`] falls
/// back to the offset.
#[must_use]
pub fn system_zone_id() -> Option<String> {
    #[cfg(unix)]
    {
        if let Ok(tz) = std::env::var("TZ") {
            return Some(tz.strip_prefix(':').unwrap_or(&tz).to_owned());
        }
    }
    iana_time_zone::get_timezone().ok()
}

/// The machine's UTC offset (seconds east) in force AT `timestamp` — the
/// zone's rule for that instant, so past dates get their own DST — or
/// `None` when the zone can't say (an out-of-range instant, a failed OS
/// lookup). P6-V30b: the one zone source for every absolute time and date
/// the GUI shows.
///
/// chrono's UTC→local call unwraps its OS lookup (a panic on Windows when
/// that fails), so this asks the non-panicking local→offset direction: the
/// offsets in force near `timestamp` are candidates, and the one whose
/// local wall time maps back to `timestamp` wins.
#[must_use]
pub fn local_offset_at(timestamp: i64) -> Option<i32> {
    use chrono::{DateTime, Local, TimeDelta, TimeZone as _};
    let utc = DateTime::from_timestamp(timestamp, 0)?.naive_utc();
    let day = TimeDelta::try_days(1)?;
    // The UTC wall time read as local time, and a day either side: an
    // offset change between them still leaves a probe on each side.
    let probes = [
        Some(utc),
        utc.checked_sub_signed(day),
        utc.checked_add_signed(day),
    ];
    for probe in probes.into_iter().flatten() {
        let near = Local.offset_from_local_datetime(&probe);
        for cand in [near.earliest(), near.latest()].into_iter().flatten() {
            let secs = cand.local_minus_utc();
            let Some(wall) =
                TimeDelta::try_seconds(i64::from(secs)).and_then(|d| utc.checked_add_signed(d))
            else {
                continue;
            };
            let back = Local.offset_from_local_datetime(&wall);
            if back.earliest() == Some(cand) || back.latest() == Some(cand) {
                return Some(secs);
            }
        }
    }
    None
}

/// `timestamp`'s calendar day (days since 1970-01-01) on the wall clock
/// `zone` gives AT that instant; UTC when it has none.
pub(crate) fn local_days(timestamp: i64, zone: &impl Fn(i64) -> Option<i32>) -> i64 {
    timestamp
        .saturating_add(i64::from(zone(timestamp).unwrap_or(0)))
        .div_euclid(86_400)
}

// ── P6-V44: the time settings (12/24-hour, a manual zone) ─────────────────
//
// Settings > Time (Michael 11-24): 12-hour times by default, a 24-hour
// choice, and a "Manually adjust time zone" switch with a zone picked from
// the tzdb list. ONE effective zone feeds every time and date the GUI shows
// (tx detail, Home/Activity "Mon D", futures "about <date>", the backup
// file name): the manual zone while the switch is on, else the detected
// one. The time crate stays inside this module (P6-V30d swaps it): the rest
// of the GUI sees [`ZoneId`], [`DisplayZone`] and [`TimeSettings`].

/// A tzdb zone the time crate knows (P6-V44) — built only by
/// [`zone_by_id`] and [`all_zones`], so it always names a real zone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZoneId(chrono_tz::Tz);

impl ZoneId {
    /// The IANA name (`"Asia/Tokyo"`).
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.0.name()
    }

    /// The zone's UTC offset (seconds east) at `timestamp`, `None` out of
    /// the time crate's range. A table search: never panics.
    #[must_use]
    pub fn offset_at(&self, timestamp: i64) -> Option<i32> {
        use chrono::{DateTime, Offset as _, TimeZone as _};
        let utc = DateTime::from_timestamp(timestamp, 0)?.naive_utc();
        Some(
            self.0
                .offset_from_utc_datetime(&utc)
                .fix()
                .local_minus_utc(),
        )
    }
}

/// The zone named `id` (an exact IANA name, `"America/New_York"`), or
/// `None` when the tzdb has no such zone (P6-V44: `gui.toml`'s `time_zone`
/// must pass this).
#[must_use]
pub fn zone_by_id(id: &str) -> Option<ZoneId> {
    id.parse::<chrono_tz::Tz>().ok().map(ZoneId)
}

/// Every zone the tzdb ships, sorted by name (P6-V44: the drop-down's list
/// — Michael: "use the list of options we already have").
#[must_use]
pub fn all_zones() -> Vec<ZoneId> {
    let mut zones: Vec<ZoneId> = chrono_tz::TZ_VARIANTS.iter().copied().map(ZoneId).collect();
    zones.sort_by(|a, b| a.name().cmp(b.name()));
    zones
}

/// Where the GUI reads its times (P6-V44).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayZone {
    /// The machine's zone: [`local_offset_at`]'s offsets, named by
    /// [`system_zone_id`] (V30b/V30c).
    System,
    /// A tzdb zone: the manual pick, or a test's injected "detected" zone.
    Named(ZoneId),
}

impl DisplayZone {
    /// The UTC offset (seconds east) in force at `timestamp`; `None` when
    /// the zone can't say (the times then show UTC, labelled).
    #[must_use]
    pub fn offset_at(&self, timestamp: i64) -> Option<i32> {
        match self {
            DisplayZone::System => local_offset_at(timestamp),
            DisplayZone::Named(z) => z.offset_at(timestamp),
        }
    }

    /// The IANA name the labels come from (`None`: the OS gave none).
    #[must_use]
    pub fn id(&self) -> Option<String> {
        match self {
            DisplayZone::System => system_zone_id(),
            DisplayZone::Named(z) => Some(z.name().to_owned()),
        }
    }

    /// The tzdb zone this is, when the tzdb knows it (the machine's zone ID
    /// may be a POSIX rule or unreadable): the switch preselects it.
    #[must_use]
    pub fn known_zone(&self) -> Option<ZoneId> {
        match self {
            DisplayZone::System => system_zone_id().and_then(|id| zone_by_id(&id)),
            DisplayZone::Named(z) => Some(z.clone()),
        }
    }

    /// The zone as one line for the Settings drop-down, read at `now`:
    /// `"Asia/Tokyo (JST, UTC+9)"`; `"Asia/Dubai (UTC+4)"` when the tzdb
    /// abbreviation is a number; the machine's zone with no readable name is
    /// `"System time zone (UTC-5)"`.
    #[must_use]
    pub fn describe(&self, now: i64) -> String {
        let id = self.id();
        let offset = self.offset_at(now).unwrap_or(0);
        let off = utc_offset_label(offset);
        let name = id.as_deref().unwrap_or("System time zone");
        match id
            .as_deref()
            .and_then(|i| zone_abbreviation(now, offset, i))
        {
            Some(abbr) if abbr != off => format!("{name} ({abbr}, {off})"),
            _ => format!("{name} ({off})"),
        }
    }
}

/// The time settings the screens format with (P6-V44): the hour format and
/// the effective zone. [`time_settings`] reads the current ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimeSettings {
    /// 24-hour times (`gui.toml` `time_format = "24h"`); false = 12-hour
    /// am/pm, the default.
    pub hour24: bool,
    /// The effective zone: the manual one while the switch is on and a zone
    /// is saved, else the detected one.
    pub zone: DisplayZone,
}

impl TimeSettings {
    /// The effective zone's UTC offset (seconds east) at `timestamp`.
    #[must_use]
    pub fn offset_at(&self, timestamp: i64) -> Option<i32> {
        self.zone.offset_at(timestamp)
    }

    /// The effective zone's IANA name, if any.
    #[must_use]
    pub fn zone_id(&self) -> Option<String> {
        self.zone.id()
    }

    /// The zone label for a time shown at `timestamp` (`"EST"`, `"UTC+4"`;
    /// `"UTC"` when the zone can't say) — [`zone_label`] at this zone's
    /// offset then.
    #[must_use]
    pub fn zone_label_at(&self, timestamp: i64) -> String {
        match self.offset_at(timestamp) {
            Some(offset) => zone_label(timestamp, offset, self.zone_id().as_deref()),
            None => "UTC".to_owned(),
        }
    }

    /// The full time text the tx detail shows (`"Nov 24, 2026, 2:30 PM
    /// EST"`, or `"… 14:30 EST"` with 24-hour times); `"—"` for no time.
    #[must_use]
    pub fn absolute_time(&self, timestamp: i64) -> String {
        absolute_time_with(
            timestamp,
            |t| self.offset_at(t),
            self.zone_id().as_deref(),
            self.hour24,
        )
    }

    /// [`relative_time`] in this zone (the `"Mon D"` day).
    #[must_use]
    pub fn relative_time(&self, timestamp: i64, now: i64) -> String {
        relative_time_in(timestamp, now, |t| self.offset_at(t))
    }
}

/// The process-wide time settings (P6-V44). The app VM writes them from
/// `gui.toml` and from each Settings change; every time text reads them.
struct TimeState {
    hour24: bool,
    manual: Option<ZoneId>,
    /// A test's stand-in for the machine's zone (never set in production).
    detected: Option<ZoneId>,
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
    read_time_state(|s| TimeSettings {
        hour24: s.hour24,
        zone: match (&s.manual, &s.detected) {
            (Some(z), _) | (None, Some(z)) => DisplayZone::Named(z.clone()),
            (None, None) => DisplayZone::System,
        },
    })
}

/// The effective zone's UTC offset at `timestamp` — [`time_settings`]'s,
/// as a plain `fn` for the `zone` parameters (`about_date`, the backup
/// file name).
#[must_use]
pub fn display_offset_at(timestamp: i64) -> Option<i32> {
    time_settings().offset_at(timestamp)
}

/// Set the hour format and the manual zone (P6-V44: the settings VM calls
/// this on load and on every change; `None` = use the detected zone).
pub fn set_time_settings(hour24: bool, manual: Option<ZoneId>) {
    write_time_state(|s| {
        s.hour24 = hour24;
        s.manual = manual;
    });
}

/// The detected zone: the machine's, or a test's stand-in.
#[must_use]
pub fn detected_zone() -> DisplayZone {
    read_time_state(|s| match &s.detected {
        Some(z) => DisplayZone::Named(z.clone()),
        None => DisplayZone::System,
    })
}

/// The test seam (P6-V44): treat `zone` as the machine's zone (`None` =
/// the real one again). UI tests inject one so the drop-down and the times
/// never depend on the machine running them.
pub fn set_detected_zone(zone: Option<ZoneId>) {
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
    if hour24 {
        format!("{} {d}, {y}, {h:02}:{min:02}", month_name(m))
    } else {
        let h12 = (h + 11) % 12 + 1;
        let half = if h < 12 { "AM" } else { "PM" };
        format!("{} {d}, {y}, {h12}:{min:02} {half}", month_name(m))
    }
}

/// One-line month name (`"Jan"`, … `"Dec"`) for a 1..=12 month number.
fn month_name(m: u32) -> &'static str {
    [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(m - 1) as usize]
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
            format!("in {h} h {m} min")
        };
    }
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3600;
    if h == 0 {
        format!("in {d} d")
    } else {
        format!("in {d} d {h} h")
    }
}

/// The futures-row countdown text (PLAN §6.7, P5-B1-2 decision 2): from the
/// confirming block, unlock height = confirmed + maturity, unlock time =
/// confirmed + lockTime, **whichever comes first**, blocks estimated at 120 s.
/// `"Spendable"` is Core's flag, never recomputed; before confirmation the row
/// shows `"waiting for confirmation"`; both triggers disabled shows `"Locked"`.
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
        return "Spendable".to_owned();
    }
    let Some(confirmed_height) = lock.confirmed_height else {
        return "waiting for confirmation".to_owned();
    };
    // The maturity trigger counts blocks from the confirming block.
    let mut best_blocks: Option<i64> = None;
    if let Some(maturity) = lock.maturity.filter(|m| *m >= 0)
        && let Some(tip) = tip_height
    {
        best_blocks = Some(clamp_zero(
            i64::from(maturity) - (i64::from(tip) - i64::from(confirmed_height)),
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
    // Whichever comes first: the time trigger converted at 120 s per block.
    match (best_blocks, best_secs) {
        (Some(b), Some(s)) => {
            if s.div_euclid(120) < b {
                humanize_secs(s)
            } else {
                format!("in {}", blocks_word(b))
            }
        }
        (Some(b), None) => format!("in {}", blocks_word(b)),
        (None, Some(s)) => humanize_secs(s),
        (None, None) if time_waiting => "waiting for confirmation time".to_owned(),
        (None, None) => "Locked".to_owned(),
    }
}

/// The plural block unit (P5-A3-F1 decision 5): `"1 block"` / `"N blocks"` —
/// the one helper the countdown and the unlock rule share (both used to
/// format their own count and say `"1 blocks"`).
#[must_use]
pub fn blocks_word(n: i64) -> String {
    if n == 1 {
        "1 block".to_owned()
    } else {
        format!("{n} blocks")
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
pub fn direction_title(net_sats: i64) -> &'static str {
    if net_sats > 0 {
        "Received"
    } else if net_sats < 0 {
        "Sent"
    } else {
        "Raptoreum"
    }
}

/// The title of an input consolidation's history row (P6-V27, finding 039):
/// the Tools section's own name, so a row of "−0.0015 RTM" says what it was.
pub const CONSOLIDATION_TITLE: &str = "Input consolidation";

/// A history row's title (Fable 031 B4): an input consolidation reads
/// [`CONSOLIDATION_TITLE`] and wins over the label (P6-V27, consolidation
/// spec §3.4); otherwise the user label wins; otherwise the asset name
/// (asset lists); otherwise the direction word from [`direction_title`] —
/// the unlabeled rows were all titled "Raptoreum" before, so a send read
/// exactly like a receive.
#[must_use]
pub fn row_title(tx: &TxSummary, asset: Option<&str>) -> String {
    if tx.consolidation {
        return CONSOLIDATION_TITLE.to_owned();
    }
    if let Some(l) = &tx.label {
        return l.clone();
    }
    if let Some(a) = asset {
        return a.to_owned();
    }
    direction_title(tx.net_sats).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P6-V30: the wall time follows the injected zone, across a day line
    /// both ways; offset 0 is the UTC text (P6-V30b: `absolute_time` is
    /// local now, so the UTC check goes through the seam).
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
        // P6-V30c: offset 0 with no zone name is labelled "UTC".
        assert_eq!(
            absolute_time_in(ts, |_| Some(0), None),
            "Nov 22, 2026, 15:20 UTC"
        );
        assert_eq!(absolute_time_at(0, 3600), "—");
    }

    /// New York's 2026 rule, written out by hand (P6-V30b's test zone): EDT
    /// (UTC−4) from Mar 8 07:00 UTC to Nov 1 06:00 UTC, else EST (UTC−5).
    /// The P6-V30c tests pair it with chrono-tz's `America/New_York`, so a
    /// letter label also proves the two agree on the offset.
    fn new_york_2026(t: i64) -> Option<i32> {
        Some(if (1_772_953_200..1_793_512_800).contains(&t) {
            -14_400
        } else {
            -18_000
        })
    }

    /// The injected zone ID for [`new_york_2026`] — never the machine's.
    const NY: Option<&str> = Some("America/New_York");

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
        let t = day + 19 * 3600 + 1800;
        assert_eq!(
            absolute_time_with(t, new_york_2026, NY, false),
            "Nov 24, 2026, 2:30 PM EST"
        );
        assert_eq!(
            absolute_time_with(t, new_york_2026, NY, true),
            "Nov 24, 2026, 14:30 EST"
        );
    }

    /// P6-V44: a named zone's own offsets and label — Tokyo across the UTC
    /// midnight, New York's DST from the tzdb (EDT in July, EST in
    /// December) — and the settings' 12/24-hour switch.
    #[test]
    fn time_settings_format_in_their_zone() {
        let tokyo = TimeSettings {
            hour24: false,
            zone: DisplayZone::Named(zone_by_id("Asia/Tokyo").expect("tzdb zone")),
        };
        let t = 1_794_346_200; // Nov 10, 2026, 21:30 UTC
        assert_eq!(tokyo.absolute_time(t), "Nov 11, 2026, 6:30 AM JST");
        assert_eq!(tokyo.relative_time(t, t + 30 * 86_400), "Nov 11");
        assert_eq!(tokyo.zone_label_at(t), "JST");
        let ny = TimeSettings {
            hour24: true,
            zone: DisplayZone::Named(zone_by_id("America/New_York").expect("tzdb zone")),
        };
        assert_eq!(ny.absolute_time(t), "Nov 10, 2026, 16:30 EST");
        assert_eq!(ny.relative_time(t, t + 30 * 86_400), "Nov 10");
        let july = 1_783_180_800; // Jul 4, 2026, 16:00 UTC
        assert_eq!(ny.absolute_time(july), "Jul 4, 2026, 12:00 EDT");
        assert_eq!(ny.offset_at(july), Some(-14_400));
        assert_eq!(ny.absolute_time(0), "—");
        assert_eq!(ny.offset_at(i64::MAX), None, "out of range: no zone");
    }

    /// P6-V44: the drop-down's list is every tzdb zone, sorted by name and
    /// found again by name; a name the tzdb lacks is refused.
    #[test]
    fn the_zone_list_is_the_sorted_tzdb() {
        let zones = all_zones();
        assert!(zones.len() > 400, "the whole tzdb ({} zones)", zones.len());
        assert!(
            zones.windows(2).all(|w| w[0].name() < w[1].name()),
            "sorted"
        );
        for z in &zones {
            assert_eq!(zone_by_id(z.name()).as_ref(), Some(z), "{}", z.name());
        }
        assert!(zones.iter().any(|z| z.name() == "Asia/Tokyo"));
        for bad in [
            "",
            "asia/tokyo",
            "Mars/Olympus_Mons",
            "EST5EDT,M3.2.0,M11.1.0",
        ] {
            assert!(zone_by_id(bad).is_none(), "{bad:?}");
        }
    }

    /// P6-V44: one drop-down line per zone — the name, the abbreviation now
    /// and the offset; a numeric abbreviation shows the offset once.
    #[test]
    fn a_zone_describes_itself_for_the_drop_down() {
        let nov = 1_795_478_400; // Nov 24, 2026
        let named = |id: &str| DisplayZone::Named(zone_by_id(id).expect("tzdb zone"));
        assert_eq!(named("Asia/Tokyo").describe(nov), "Asia/Tokyo (JST, UTC+9)");
        assert_eq!(
            named("America/New_York").describe(nov),
            "America/New_York (EST, UTC-5)"
        );
        assert_eq!(
            named("America/New_York").describe(1_783_180_800),
            "America/New_York (EDT, UTC-4)"
        );
        assert_eq!(named("Asia/Dubai").describe(nov), "Asia/Dubai (UTC+4)");
        assert_eq!(
            named("Asia/Kolkata").describe(nov),
            "Asia/Kolkata (IST, UTC+5:30)"
        );
        assert_eq!(named("UTC").describe(nov), "UTC (UTC)");
        assert_eq!(
            named("Asia/Tokyo").known_zone().map(|z| z.name()),
            Some("Asia/Tokyo")
        );
    }

    /// P6-V30b: the local path asks the zone about the tx's OWN instant, so
    /// a July tx shows summer time whatever today's offset is; no zone →
    /// UTC, labelled. The zone is New York's 2026 rule, injected — no TZ
    /// variable. P6-V30c: the label is named for that instant too.
    #[test]
    fn absolute_time_reads_the_zone_at_the_given_instant() {
        use std::cell::Cell;
        let asked = Cell::new(0i64);
        let new_york = |t: i64| {
            asked.set(t);
            new_york_2026(t)
        };
        let july = 1_783_180_800; // Jul 4, 2026, 16:00 UTC
        assert_eq!(
            absolute_time_in(july, new_york, NY),
            "Jul 4, 2026, 12:00 EDT"
        );
        assert_eq!(
            asked.get(),
            july,
            "the zone is asked about the tx's instant"
        );
        let nov = 1_795_360_800; // Nov 22, 2026, 15:20 UTC (after the change back)
        assert_eq!(
            absolute_time_in(nov, new_york, NY),
            "Nov 22, 2026, 10:20 EST"
        );
        assert_eq!(
            absolute_time_in(nov, |_| None, NY),
            "Nov 22, 2026, 15:20 UTC"
        );
        assert_eq!(absolute_time_in(0, new_york, NY), "—");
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
        for (t, want) in cases {
            assert_eq!(absolute_time_in(t, new_york_2026, NY), want, "t = {t}");
        }
    }

    /// P6-V30c: one source of truth — every half hour of 2026 the shown
    /// text is V30b's wall time at the offset, plus the name chrono-tz
    /// gives New York then, and that name matches the offset (EDT ⇔ UTC−4).
    /// A tzdb rule that disagreed with the offset would show "UTC-4"/"UTC-5"
    /// here instead of a letter name, and fail.
    #[test]
    fn the_zone_name_agrees_with_the_offset_all_year() {
        let start = 1_767_225_600; // Jan 1, 2026, 00:00 UTC
        for t in (start..start + 365 * 86_400).step_by(1800) {
            let offset = new_york_2026(t).unwrap_or_default();
            let name = if offset == -14_400 { "EDT" } else { "EST" };
            let want = format!("{} {name}", absolute_time_at(t, offset));
            assert_eq!(absolute_time_in(t, new_york_2026, NY), want, "t = {t}");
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
            assert_eq!(
                absolute_time_in(ts, |_| Some(offset), Some(id)),
                want,
                "{id}"
            );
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

    /// P6-V30c: a zone ID that can't be read, or that chrono-tz doesn't
    /// know, falls back to V30b's offset ("UTC-5"); with no offset either,
    /// V30b's UTC text stays.
    #[test]
    fn an_unknown_zone_id_falls_back_to_the_offset() {
        let ts = 1_795_360_800; // Nov 22, 2026, 15:20 UTC
        let ids = [
            None,
            Some(""),
            Some("Mars/Olympus_Mons"),
            Some("EST5EDT,M3.2.0,M11.1.0"),
            Some("/usr/share/zoneinfo/America/New_York"),
        ];
        for id in ids {
            assert_eq!(
                absolute_time_in(ts, |_| Some(-18_000), id),
                "Nov 22, 2026, 10:20 UTC-5",
                "zone id {id:?}"
            );
        }
        assert_eq!(
            absolute_time_in(ts, |_| None, NY),
            "Nov 22, 2026, 15:20 UTC"
        );
        assert_eq!(
            absolute_time_in(ts, |_| None, None),
            "Nov 22, 2026, 15:20 UTC"
        );
    }

    /// P6-V30c: never a wrong letter name — when the zone ID's rule puts a
    /// different offset at the instant than the clock does (DST adjustment
    /// off in the OS; a `TZ` unlike the system zone), the label is the
    /// clock's offset, not the ID's abbreviation.
    #[test]
    fn a_zone_rule_that_disagrees_with_the_clock_shows_the_offset() {
        let july = 1_783_180_800; // Jul 4, 2026, 16:00 UTC (New York: EDT)
        assert_eq!(
            absolute_time_in(july, |_| Some(-18_000), NY),
            "Jul 4, 2026, 11:00 UTC-5"
        );
        assert_eq!(
            absolute_time_in(july, |_| Some(3_600), NY),
            "Jul 4, 2026, 17:00 UTC+1"
        );
        // Out of chrono's range: no lookup, no panic, the offset.
        assert_eq!(zone_label(i64::MAX, -18_000, NY), "UTC-5");
        assert_eq!(zone_label(i64::MIN, 0, NY), "UTC");
    }

    /// P6-V30b: the panic-free lookup (local→offset, checked back) agrees
    /// with chrono's own UTC→local conversion every half hour through 2026
    /// — both DST changes on a machine whose zone has them (this box:
    /// America/New_York). Reads the machine zone; sets nothing.
    #[test]
    fn local_offset_matches_chronos_utc_conversion() {
        use chrono::{Local, TimeZone as _};
        let start = 1_767_225_600; // Jan 1, 2026, 00:00 UTC
        for t in (start..start + 366 * 86_400).step_by(1800) {
            let want = Local
                .timestamp_opt(t, 0)
                .single()
                .map(|d| d.offset().local_minus_utc());
            assert_eq!(local_offset_at(t), want, "t = {t}");
        }
        assert_eq!(local_offset_at(i64::MAX), None, "out of range: no zone");
    }

    /// P6-V30b: the activity/home `"Mon D"` fallback names the local day,
    /// and the year test compares local years.
    #[test]
    fn relative_time_names_the_local_day() {
        let ts = 1_794_798_000; // Nov 16, 2026, 03:00 UTC
        let now = ts + 30 * 86_400;
        assert_eq!(relative_time_in(ts, now, |_| Some(0)), "Nov 16");
        assert_eq!(relative_time_in(ts, now, |_| Some(-18_000)), "Nov 15");
        assert_eq!(relative_time_in(ts, now, |_| None), "Nov 16");
        let new_year = 1_798_772_400; // Jan 1, 2027, 03:00 UTC
        let later = new_year + 30 * 86_400;
        assert_eq!(relative_time_in(new_year, later, |_| Some(0)), "Jan 1");
        assert_eq!(
            relative_time_in(new_year, later, |_| Some(-18_000)),
            "Dec 31, 2026"
        );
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
            let got = status_badge(*status, *height, *tip, *instant_locked);
            assert_eq!(got.badge, *badge, "{status:?} h={height:?}: badge");
            assert_eq!(&got.label, word, "{status:?} h={height:?}: word");
            assert_eq!(got.instant_locked, *lock, "{status:?} h={height:?}: lock");
        }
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
        }
    }

    #[test]
    fn row_title_prefers_label_then_asset_then_direction() {
        assert_eq!(
            row_title(&row(Some("alice"), -5, false), Some("RTM")),
            "alice",
            "the label wins"
        );
        assert_eq!(
            row_title(&row(None, 100, false), Some("TOK")),
            "TOK",
            "an asset row keeps its asset name"
        );
        assert_eq!(
            row_title(&row(None, 150_000_000, false), None),
            "Received",
            "a net gain reads Received"
        );
        assert_eq!(
            row_title(&row(None, -50_000_000, false), None),
            "Sent",
            "a net loss reads Sent"
        );
        assert_eq!(
            row_title(&row(None, 0, false), None),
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
            row_title(&row(None, -148_088, true), None),
            "Input consolidation"
        );
        assert_eq!(
            row_title(&row(Some("Savings"), -148_088, true), None),
            "Input consolidation",
            "the title wins over the destination's label"
        );
        assert_eq!(
            row_title(&row(None, -296, false), None),
            "Sent",
            "a self-send that is not a consolidation keeps its title"
        );
        assert_eq!(
            row_title(&row(Some("Savings"), -296, false), None),
            "Savings"
        );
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
                false
            ),
            ("Scan paused".to_owned(), false, String::new()),
        );
        // A backoff counts down, the error on the detail line.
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
            ),
            (
                "Retrying in 42 s".to_owned(),
                true,
                "peers unreachable".to_owned(),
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
                false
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
                false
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
                false
            ),
            ("Synced · #500".to_owned(), false, String::new()),
        );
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
                Some("verifying the last 720 blocks"),
                false
            ),
            (
                "Verifying the last 720 blocks".to_owned(),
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
                false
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
                Some("verifying the last 720 blocks"),
                false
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
                Some("verifying the last 720 blocks"),
                false
            ),
            (
                "Retrying in 7 s".to_owned(),
                true,
                "peers unreachable".to_owned(),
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
                false
            ),
            ("Syncing 60 %".to_owned(), true, String::new()),
        );
    }

    /// P6-M15 (Michael 11-21, FINDINGS.md M15): once the wallet has settled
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
            )
        };
        let synced = |h: &str| (format!("Synced · #{h}"), false, String::new());
        // A fresh start, behind: Syncing with the real percentage.
        assert_eq!(
            pill(SyncPhase::Scanning, 624, 1_000, None, false),
            ("Syncing 62 %".to_owned(), true, String::new()),
        );
        // Near the tip but not settled yet this session: still Syncing
        // (999 of 1000 rounds to the "Syncing 100 %" Michael saw).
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
                Some("verifying the last 720 blocks"),
                true
            ),
            (
                "Verifying the last 720 blocks".to_owned(),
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
                true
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
                true
            ),
            (
                "Retrying in 42 s".to_owned(),
                true,
                "peers unreachable".to_owned()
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
                true
            ),
            (
                "incomplete: history below 1458000 not scanned yet".to_owned(),
                true,
                String::new()
            ),
        );
    }
}
