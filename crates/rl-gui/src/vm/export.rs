//! P6-V46 (the owner, 11-24): Tools → "Export transactions" — the wallet's
//! transactions in a date range, written to a CSV file the user names and
//! places with the system's Save dialog ([`super::file_dialog`], P6-V48).
//!
//! - **The range** ([`ExportVm`], the `ToolsExport` global): "From" is the
//!   first transaction and "To" is today until the user picks a day with the
//!   kit's rolling date picker (P6-V45); each side's ✕ goes back to the
//!   default. A start after the end turns Export off and a line says why.
//!   The days are whole days in the effective time zone: From = 00:00:00,
//!   To = 23:59:59, as inclusive Unix seconds. P6-X23: "Today" is today's
//!   23:59:59 too (not an open end), so the count, the file's rows and its
//!   name agree; the range is counted again when the local day rolls over.
//! - **The count line** asks the source again on every range change; a
//!   stale answer (an older range) is dropped. Export waits for it (the
//!   file name's default From is the first counted transaction's day).
//! - **Export**: the Save dialog opens on
//!   `raptor-lite-transactions-<from>-to-<to>.csv` (local dates) with the
//!   `.csv` filter; the zone and the range are captured there, once per
//!   save (P6-X23), so a zone change or midnight while the dialog is open
//!   changes neither the rows nor what the name said. Cancel writes nothing
//!   and says nothing. A chosen file: the source reads the range in full
//!   (fee, address, asset), [`csv_text`] builds the file and
//!   [`write_file_atomic`] writes it off the UI thread (a temporary file in
//!   the target folder, owner-only on Unix, then one rename — or, for the
//!   `.csv` name the app added, a hard link that never replaces a file).
//!   The toast names the file and the row count, never the folder; an
//!   error is a typed toast and a log line without a path.
//! - **One save at a time** (P6-X23): a dialog or a write outlives its
//!   sheet (leaving Tools closes the sheet, the write finishes). Opening
//!   the sheet again keeps that save's state: its dialog answer stays
//!   dropped, its file name stays for the toast, Export stays off until it
//!   lands, and its result closes only the sheet that started it.
//! - **A row** ([`detail_row`]): one row per transaction, 13 cells. The
//!   asset cells hold each asset whose amount this wallet's coins changed
//!   (both sides: Core names a spent asset coin's transfer on its input),
//!   in order of first appearance, joined by `"; "` when there are several;
//!   a unique asset names the ids that moved (`NAME #5`, `#5-7`). The
//!   direction and the address follow one sign: the RTM net, else the
//!   first asset's.
//! - **Locked**: the card's button is off while the wallet is locked, a lock
//!   closes the sheet, and a dialog answer that lands after the lock writes
//!   nothing. A write that lands behind the lock screen has finished, but
//!   its toast (the row count and the file's name) waits for the unlock
//!   (P6-X23-R, delta a5 Gemini NW F1).
//!
//! **The zone seam** ([`ExportZone`]): everything that depends on the time
//! zone — a local day to Unix seconds, the `date_local` cell with its
//! abbreviation, today's local day, the sheet's zone line — goes through one
//! trait object. P6-V46b: the app reads [`effective_zone`] at each use, P6-V44's
//! effective zone ([`format::time_settings`]: the manual zone while Settings →
//! Time's switch is on, else the detected one) as a [`TzdbZone`], so the
//! range, the rows, the file name, `KitToday` and the zone line follow a
//! setting change at once (the 200 ms tick re-reads it while the sheet is
//! open). The CSV keeps 24-hour `YYYY-MM-DD HH:MM:SS` local times whatever
//! the 12/24-hour setting: the file is for machines (the owner told 11-25).
//! The tests pin fixed zones and a scripted daylight-saving zone
//! ([`AppVm::set_export_zone`]).
//!
//! **The zone line** (the owner, 11-24): "Time zone: <the zone as Settings →
//! Time's drop-down names it>" with an info button whose note
//! ([`ZONE_NOTE`]) says how to change it.
//!
//! **The source seam** ([`ExportSource`]): Core's `history_all` +
//! `tx_detail` through the [`CoreHandle`] (off the UI thread, the way
//! Activity reads it — never the wallet DB) in the app; made-up rows in the
//! tests ([`FixedSource`]).

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::api::{Core, CoreError, TxDetail, TxStatus, TxSummary};
use rl_core::{AssetTransfer, Chain};
use slint::ComponentHandle;
use tokio::runtime::Runtime;

use super::date_pick::{GENESIS_DAY, Ymd};
use super::file_dialog::{FileFilter, IN_DATA_FOLDER, NO_DIALOG, in_data_folder};
use super::format;
use super::router::Screen;
use super::tx_detail::params_for;
use super::{AppVm, Toast, ToastKind, VmResult, with_vm};
use crate::core_handle::CoreHandle;
use crate::{App, KitToday, ToolsExport as ExportGlobal};

/// The Save dialog's file type.
pub const CSV_FILTER: FileFilter = FileFilter {
    name: "CSV file",
    extensions: &["csv"],
};

/// The CSV's columns, in order (the brief's list).
pub const CSV_HEADER: [&str; 13] = [
    "date_local",
    "date_utc",
    "txid",
    "direction",
    "amount_rtm",
    "fee_rtm",
    "status",
    "confirmations",
    "block_height",
    "label",
    "address",
    "asset",
    "asset_amount",
];

/// "From" before a day is picked.
pub const FIRST_TRANSACTION: &str = "First transaction";
/// "To" before a day is picked.
pub const TODAY: &str = "Today";
/// The line under the range when the start is after the end.
pub const START_AFTER_END: &str = "The start date is after the end date.";
/// The count line while the source answers.
pub const COUNTING: &str = "Counting…";
/// The count line for an empty range (Export is off).
pub const NO_TRANSACTIONS: &str = "No transactions in this range";
/// The count line when the source failed.
pub const COUNT_FAILED: &str = "Couldn't count the transactions.";
/// The sheet's privacy line (the brief's words).
pub const PRIVACY_LINE: &str = "The file holds your transaction history in plain text.";
/// The zone line's start (P6-V46b): "Time zone: America/New_York (EST,
/// UTC-5)".
pub const ZONE_PREFIX: &str = "Time zone: ";
/// The zone line's info note (P6-V46b, the owner, 11-24): Settings → Time's
/// own section and control names.
pub const ZONE_NOTE: &str = "Dates in the file use this time zone. To change it, open \
     Settings → Time, turn on Manually adjust time zone, and pick a zone.";

/// Seconds in a day.
const DAY_SECS: i64 = 86_400;
/// The picker's month names, January first.
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

// ---- the zone seam ----------------------------------------------------------

/// The effective time zone, as the export needs it: the ONE seam for every
/// zone-dependent value (the range's Unix seconds, the `date_local` cell,
/// today's local day). Send + Sync: the CSV is built off the UI thread.
pub trait ExportZone: Send + Sync {
    /// Unix seconds of 00:00:00 local time on `day` (the From bound).
    fn day_start(&self, day: Ymd) -> i64;
    /// Unix seconds of 23:59:59 local time on `day` (the To bound).
    fn day_end(&self, day: Ymd) -> i64;
    /// The `date_local` cell of a Unix time: date, time and the zone's
    /// abbreviation, in the effective format.
    fn local_text(&self, unix: i64) -> String;
    /// The local calendar day of a Unix time ("today" for the pickers, the
    /// file name's dates).
    fn local_day(&self, unix: i64) -> Ymd;
    /// The zone as the sheet's zone line names it at `now` (P6-V46b): the
    /// line Settings → Time's drop-down shows (`"America/New_York (EST,
    /// UTC-5)"`).
    fn describe(&self, now: i64) -> String;
}

/// A zone with one fixed offset from UTC and no daylight saving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixedZone {
    /// Seconds east of UTC (UTC−5 = −18 000).
    pub offset_secs: i32,
    /// The abbreviation in `date_local` ("UTC", "EST").
    pub abbrev: &'static str,
}

impl FixedZone {
    /// Coordinated Universal Time.
    pub const UTC: Self = Self {
        offset_secs: 0,
        abbrev: "UTC",
    };
}

impl ExportZone for FixedZone {
    fn day_start(&self, day: Ymd) -> i64 {
        day.unix_start() - i64::from(self.offset_secs)
    }

    fn day_end(&self, day: Ymd) -> i64 {
        self.day_start(day) + DAY_SECS - 1
    }

    fn local_text(&self, unix: i64) -> String {
        civil_text(unix, self.offset_secs, self.abbrev)
    }

    fn local_day(&self, unix: i64) -> Ymd {
        Ymd::from_unix_secs(unix.saturating_add(i64::from(self.offset_secs)))
    }

    fn describe(&self, _now: i64) -> String {
        let off = format::utc_offset_label(self.offset_secs);
        if self.abbrev == off {
            off
        } else {
            format!("{} ({off})", self.abbrev)
        }
    }
}

/// A tzdb zone (P6-V46b): each instant gets the zone's own offset and
/// abbreviation then (EST in January, EDT in July), through
/// [`mod@format`]'s zone functions (P6-V30c/d) — so a `date_local` cell
/// carries the label every other time text in the app shows.
#[derive(Clone, Debug)]
pub struct TzdbZone(pub format::TimeZone);

impl TzdbZone {
    /// The first instant of `day` on this zone's wall clock: its midnight,
    /// or the end of a gap that skips midnight (jiff's compatible rule);
    /// `None` outside jiff's range (the years −9999 to 9999).
    fn first_instant(&self, day: Ymd) -> Option<i64> {
        let date = jiff::civil::Date::new(
            i16::try_from(day.year).ok()?,
            i8::try_from(day.month).ok()?,
            i8::try_from(day.day).ok()?,
        )
        .ok()?;
        let at = date.to_zoned_datetime(self.0.clone()).ok()?;
        Some(at.timestamp().as_second())
    }

    /// The UTC offset (seconds east) at `unix`; UTC outside jiff's range.
    fn offset(&self, unix: i64) -> i32 {
        format::offset_at(unix, &self.0).unwrap_or(0)
    }
}

impl ExportZone for TzdbZone {
    fn day_start(&self, day: Ymd) -> i64 {
        self.first_instant(day).unwrap_or_else(|| {
            let utc = day.unix_start();
            utc - i64::from(self.offset(utc))
        })
    }

    /// The second before the next day's first instant: a 23- or 25-hour
    /// day (a daylight-saving change) is whole.
    fn day_end(&self, day: Ymd) -> i64 {
        let next = Ymd::from_unix_secs(day.unix_start() + DAY_SECS);
        self.day_start(next) - 1
    }

    fn local_text(&self, unix: i64) -> String {
        let offset = self.offset(unix);
        civil_text(unix, offset, &format::zone_label(unix, offset, &self.0))
    }

    fn local_day(&self, unix: i64) -> Ymd {
        Ymd::from_unix_secs(unix.saturating_add(i64::from(self.offset(unix))))
    }

    fn describe(&self, now: i64) -> String {
        format::describe_zone(&self.0, now)
    }
}

/// `YYYY-MM-DD HH:MM:SS <abbrev>` of `unix` shifted by `offset_secs` (the
/// 24-hour form).
#[must_use]
pub fn civil_text(unix: i64, offset_secs: i32, abbrev: &str) -> String {
    let local = unix.saturating_add(i64::from(offset_secs));
    format!("{} {abbrev}", civil_parts(local, " "))
}

/// The `date_utc` cell: ISO 8601 in UTC, `2026-11-24T19:30:00Z`.
#[must_use]
pub fn utc_text(unix: i64) -> String {
    format!("{}Z", civil_parts(unix, "T"))
}

/// `YYYY-MM-DD<sep>HH:MM:SS` of a (shifted) Unix time.
fn civil_parts(secs: i64, sep: &str) -> String {
    let d = Ymd::from_unix_secs(secs);
    let s = secs.rem_euclid(DAY_SECS);
    format!(
        "{:04}-{:02}-{:02}{sep}{:02}:{:02}:{:02}",
        d.year,
        d.month,
        d.day,
        s / 3600,
        s % 3600 / 60,
        s % 60
    )
}

/// The zone the app exports in now (P6-V46b): P6-V44's effective zone —
/// the manual zone while Settings → Time's switch is on, else the detected
/// one ([`format::display_zone`]). The 12/24-hour setting does not apply:
/// `date_local` is always 24-hour.
#[must_use]
pub fn effective_zone() -> Arc<dyn ExportZone> {
    Arc::new(TzdbZone(format::display_zone()))
}

/// `YYYY-MM-DD` (the file name's dates).
#[must_use]
pub fn iso_day(d: Ymd) -> String {
    format!("{:04}-{:02}-{:02}", d.year, d.month, d.day)
}

/// "Feb 26, 2021" (a side's picked day).
#[must_use]
pub fn day_text(d: Ymd) -> String {
    let m = usize::try_from(d.month - 1).unwrap_or(0).min(11);
    let month = crate::i18n::tr(MONTHS[m]).into_owned();
    let day = d.day.to_string();
    let year = d.year.to_string();
    crate::i18n::tr_args("{} {}, {}", &[&month, &day, &year])
}

// ---- the CSV ----------------------------------------------------------------

/// An asset a transaction moved and this wallet's net change in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportAsset {
    /// The asset's name (its metadata name; the asset id when unknown;
    /// for a unique asset the ids that moved follow: `#5`, `#5-7`).
    pub name: String,
    /// This wallet's net change in base units (10⁻⁸ of a unit; + in, − out).
    pub net_units: i64,
}

/// One transaction of the export: Core's row plus what the file adds.
#[derive(Clone, Debug, PartialEq)]
pub struct ExportTx {
    /// Core's history row (time, txid, status, net RTM, label).
    pub summary: TxSummary,
    /// The fee this wallet paid (miner + special), when it funded the
    /// transaction and the fee is known.
    pub fee_sats: Option<u64>,
    /// The address shown for the row: the payee of a send, our receiving
    /// address of a receive (by [`row_sign`]), in display form.
    pub address: Option<String>,
    /// The assets it moved for this wallet, in order of first appearance
    /// (P6-X23: every one, not the first; empty = none).
    pub assets: Vec<ExportAsset>,
}

impl ExportTx {
    /// A row with Core's summary only (the count line needs no more).
    #[must_use]
    pub fn of(summary: TxSummary) -> Self {
        Self {
            summary,
            fee_sats: None,
            address: None,
            assets: Vec::new(),
        }
    }
}

/// What the source read for a range.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExportData {
    /// The transactions (any order; the file is oldest first).
    pub txs: Vec<ExportTx>,
    /// The chain tip height (the confirmations column), when known.
    pub tip: Option<u32>,
}

/// A text cell a spreadsheet would run as a formula: it starts with `=`,
/// `+`, `-`, `@`, a tab or a carriage return.
#[must_use]
pub fn needs_guard(value: &str) -> bool {
    value.starts_with(['=', '+', '-', '@', '\t', '\r'])
}

/// One RFC 4180 cell. A `text` cell (label, address, asset) that
/// [`needs_guard`] gets a leading `'`; the app's own values (dates, amounts,
/// heights) are never altered. Then a cell with a comma, a quote or a line
/// break is quoted, its quotes doubled.
#[must_use]
pub fn csv_cell(value: &str, text: bool) -> String {
    let guarded = if text && needs_guard(value) {
        format!("'{value}")
    } else {
        value.to_owned()
    };
    if guarded.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

/// A signed amount with 8 decimals and no grouping: `-12.50000000`,
/// `0.00000001` (a minus sign only: a leading `+` reads as a formula).
#[must_use]
pub fn signed_amount(units: i64) -> String {
    let sign = if units < 0 { "-" } else { "" };
    format!(
        "{sign}{}",
        rl_core::amount::format_fixed(units.unsigned_abs(), rl_core::amount::DECIMALS)
    )
}

/// P6-X23: the row's one sign — the RTM net's, else the first asset's
/// with a net. The direction word and the address both follow it.
#[must_use]
pub fn row_sign(net_sats: i64, assets: &[ExportAsset]) -> i64 {
    if net_sats != 0 {
        return net_sats.signum();
    }
    assets
        .iter()
        .map(|a| a.net_units.signum())
        .find(|s| *s != 0)
        .unwrap_or(0)
}

/// The direction word, by [`row_sign`].
fn direction_word(tx: &ExportTx) -> &'static str {
    match row_sign(tx.summary.net_sats, &tx.assets) {
        1 => "Received",
        -1 => "Sent",
        _ => "Internal",
    }
}

/// The status word (Activity's words without the n/6 count, which has its
/// own column).
fn status_word(s: &TxSummary, tip: Option<u32>) -> &'static str {
    match s.status {
        TxStatus::Unverified => "Unverified",
        TxStatus::Conflicted => "Conflicted",
        TxStatus::Dropped => "Dropped",
        _ => {
            // By the badge, not its words: the file is English in every language.
            if format::status_badge(s.status, s.height, tip, s.instant_locked).badge
                == crate::BadgeStatus::Confirmed
            {
                "Confirmed"
            } else {
                "Unconfirmed"
            }
        }
    }
}

/// Confirmations: 0 while unmined, tip − height + 1 once mined, "" when the
/// tip is not known.
fn confirmations(s: &TxSummary, tip: Option<u32>) -> String {
    match (s.height, tip) {
        (None, _) => "0".to_owned(),
        (Some(h), Some(t)) if t >= h => (u64::from(t - h) + 1).to_string(),
        _ => String::new(),
    }
}

/// One row's cells, in [`CSV_HEADER`] order (`true` = a text cell).
fn row_cells(tx: &ExportTx, tip: Option<u32>, zone: &dyn ExportZone) -> [(String, bool); 13] {
    let s = &tx.summary;
    [
        (zone.local_text(s.timestamp), false),
        (utc_text(s.timestamp), false),
        (s.txid.to_display_hex(), false),
        (direction_word(tx).to_owned(), false),
        (signed_amount(s.net_sats), false),
        (
            tx.fee_sats
                .map(|f| signed_amount(i64::try_from(f).unwrap_or(i64::MAX)))
                .unwrap_or_default(),
            false,
        ),
        (status_word(s, tip).to_owned(), false),
        (confirmations(s, tip), false),
        (s.height.map(|h| h.to_string()).unwrap_or_default(), false),
        (s.label.clone().unwrap_or_default(), true),
        (tx.address.clone().unwrap_or_default(), true),
        // P6-X23: several assets share the two cells, in the same order
        // (the joined amounts are text then: no number, guarded like one).
        (
            tx.assets
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join("; "),
            true,
        ),
        (
            tx.assets
                .iter()
                .map(|a| signed_amount(a.net_units))
                .collect::<Vec<_>>()
                .join("; "),
            tx.assets.len() > 1,
        ),
    ]
}

/// One CRLF-ended line of cells.
fn push_line<'a>(out: &mut String, cells: impl Iterator<Item = (&'a str, bool)>) {
    for (i, (v, text)) in cells.enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&csv_cell(v, text));
    }
    out.push_str("\r\n");
}

/// The whole file (RFC 4180, UTF-8, CRLF): the header row, then one row per
/// transaction, oldest first (time, then txid).
#[must_use]
pub fn csv_text(data: &ExportData, zone: &dyn ExportZone) -> String {
    let mut rows: Vec<&ExportTx> = data.txs.iter().collect();
    rows.sort_by(|a, b| {
        (a.summary.timestamp, a.summary.txid).cmp(&(b.summary.timestamp, b.summary.txid))
    });
    let mut out = String::with_capacity(160 * (rows.len() + 1));
    push_line(&mut out, CSV_HEADER.iter().map(|h| (*h, false)));
    for tx in rows {
        let cells = row_cells(tx, data.tip, zone);
        push_line(&mut out, cells.iter().map(|(v, t)| (v.as_str(), *t)));
    }
    out
}

// ---- the file -----------------------------------------------------------------

/// Why the export failed (the toast's words; no path anywhere).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportError {
    /// The wallet's transactions could not be read.
    Read,
    /// The chosen path has no file name.
    NoName,
    /// A file is at a name the dialog never asked about (the `.csv` the app
    /// added).
    Exists,
    /// The file could not be written (no folder, no permission, disk full).
    Write(std::io::ErrorKind),
    /// P6-X13: the chosen file is inside the app's data folder (refused
    /// before anything is written).
    DataFolder,
}

impl ExportError {
    /// The toast's text.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::Read => "Couldn't read the wallet's transactions. Try again.",
            Self::NoName => "Enter a file name for the export.",
            Self::Exists => "A file with that name is already there. Pick another name.",
            Self::Write(_) => "Couldn't save the file there. Check the folder and try again.",
            Self::DataFolder => IN_DATA_FOLDER,
        }
    }
}

/// Where the CSV of a chosen file goes, and whether a file there may be
/// replaced. The dialog's own path may: the system's Save dialog asks
/// before it returns the name of a file that is there. A name without an
/// extension gets `.csv`, which was never asked about, so it is written
/// only when free. This is not the backup's rule any more (`backup_target`
/// since P6-X29 replaces only a file that was there when the dialog
/// answered): here a file that appears at a free name between the
/// dialog's answer and the write is replaced as well. The CSV holds no
/// secret; the stricter rule is recorded for after v1 (P6-X43, fix-check
/// a3 F2).
#[must_use]
pub fn csv_target(chosen: PathBuf) -> (PathBuf, bool) {
    if chosen.extension().is_some() {
        (chosen, true)
    } else {
        let mut p = chosen.into_os_string();
        p.push(".csv");
        (PathBuf::from(p), false)
    }
}

/// A temporary name beside the target, never reused in this process.
fn temp_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!(".rl-export-{}-{nanos:x}-{n}.tmp", std::process::id())
}

/// A new file only the owner may read (0600 on Unix from creation).
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// Write `bytes` to `dest`: a new owner-only temporary file in the same
/// folder, flushed, then `place` puts it at `dest`. `replace = false`
/// keeps anything already at `dest`. On any error nothing stays behind and
/// a file at `dest` is as it was. The error carries no path.
///
/// # Errors
/// [`ExportError::NoName`], [`ExportError::Exists`] or
/// [`ExportError::Write`].
pub fn write_file_atomic(dest: &Path, replace: bool, bytes: &[u8]) -> Result<(), ExportError> {
    if dest.file_name().is_none() {
        return Err(ExportError::NoName);
    }
    let dir = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let temp = dir.join(temp_name());
    let mut f = create_private(&temp).map_err(|e| ExportError::Write(e.kind()))?;
    let written = f.write_all(bytes).and_then(|()| f.sync_all());
    drop(f);
    let placed = written
        .map_err(|e| ExportError::Write(e.kind()))
        .and_then(|()| place(&temp, dest, replace));
    // A hard link leaves the temporary name behind too.
    let _ = std::fs::remove_file(&temp);
    placed?;
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        // The rename itself reaches the disk (best effort, as the backup's).
        let _ = d.sync_all();
    }
    Ok(())
}

/// Put the finished temporary file `temp` at `dest` (the caller removes
/// the temporary name afterwards; after a rename it is already gone).
/// `replace`: one rename over whatever is there (a path the Save dialog
/// asked about). Otherwise never replace anything (P6-X23, delta a5 GPT
/// F3): a hard link fails when `dest` exists — a file, a folder, a
/// dangling link — atomically, with no check-then-rename window (rl-core's
/// backup `place_new` rule). A folder whose file system has no hard links
/// (FAT, exFAT, some network shares) first claims the name as atomically,
/// with a new empty owner-only file (`create_new` fails when anything has
/// the name), then renames over its own claim; a failed rename takes the
/// claim away again (P6-X84, delta a1/a5 T7).
fn place(temp: &Path, dest: &Path, replace: bool) -> Result<(), ExportError> {
    place_with(
        temp,
        dest,
        replace,
        |from, to| std::fs::hard_link(from, to),
        || {},
    )
}

/// [`place`] with its hard link, and the moment its fallback starts
/// (before the claim), as parameters for the tests.
fn place_with(
    temp: &Path,
    dest: &Path,
    replace: bool,
    link: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
    fallback: impl FnOnce(),
) -> Result<(), ExportError> {
    let write = |e: std::io::Error| ExportError::Write(e.kind());
    if replace {
        return std::fs::rename(temp, dest).map_err(write);
    }
    match link(temp, dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(ExportError::Exists),
        Err(_) => {
            fallback();
            match create_private(dest) {
                Ok(claim) => drop(claim),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(ExportError::Exists);
                }
                Err(e) => return Err(write(e)),
            }
            std::fs::rename(temp, dest).map_err(|e| {
                let _ = std::fs::remove_file(dest);
                write(e)
            })
        }
    }
}

/// A path's file name for the toast (never its folder).
fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// ---- the source seam ------------------------------------------------------------

/// An inclusive range of Unix seconds (`None` = open on that side).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TsRange {
    /// The first second (From's 00:00:00).
    pub from: Option<i64>,
    /// The last second (To's 23:59:59).
    pub to: Option<i64>,
}

impl TsRange {
    /// `t` is inside the range.
    #[must_use]
    pub fn contains(self, t: i64) -> bool {
        self.from.is_none_or(|f| t >= f) && self.to.is_none_or(|e| t <= e)
    }
}

/// The source's answer, delivered once (maybe on another thread).
pub type ExportDone = Box<dyn FnOnce(Result<ExportData, CoreError>) + Send + 'static>;

/// Where the export's transactions come from.
pub trait ExportSource {
    /// Read the wallet's transactions with times in `range`; `full` adds
    /// each one's fee, address and asset (the file) — without it only the
    /// summaries (the count line). Addresses display for `network`.
    fn fetch(
        &self,
        handle: Option<&CoreHandle>,
        range: TsRange,
        network: Chain,
        full: bool,
        done: ExportDone,
    );
}

/// The app's source: Core's `history_all` (P6-X23, delta a5 Fable F1: every
/// wallet transaction in the range in one read — the old base view plus
/// one view per *held* asset lost an RTM-neutral asset receive once the
/// asset was gone, and read the range once per held asset) and, for the
/// file, `tx_detail` per row — on a Core lane. A ledger error is the
/// answer's error (the count line's "Couldn't count", the file's
/// [`ExportError::Read`]).
pub struct CoreSource;

impl ExportSource for CoreSource {
    fn fetch(
        &self,
        handle: Option<&CoreHandle>,
        range: TsRange,
        network: Chain,
        full: bool,
        done: ExportDone,
    ) {
        let Some(h) = handle else {
            done(Err(CoreError::NotStarted));
            return;
        };
        h.call(
            move |core, rt| collect(core, rt, range, network, full),
            move |res| done(res.and_then(|r| r)),
        );
    }
}

/// Read the range from Core (see [`CoreSource`]).
fn collect(
    core: &Core,
    rt: &Runtime,
    range: TsRange,
    network: Chain,
    full: bool,
) -> Result<ExportData, CoreError> {
    let mut summaries = rt.block_on(core.history_all(range.from, range.to))?;
    let mut seen = HashSet::new();
    summaries.retain(|s| seen.insert(s.txid));
    let tip = Some(core.snapshot().tip_height).filter(|h| *h > 0);
    if !full {
        let txs = summaries.into_iter().map(ExportTx::of).collect();
        return Ok(ExportData { txs, tip });
    }
    let names: HashMap<String, String> = rt
        .block_on(core.assets())
        .iter()
        .filter_map(|b| {
            let name = b.meta.as_ref().map(|m| m.name.clone())?;
            (!name.is_empty()).then(|| (b.asset_id.to_ascii_lowercase(), name))
        })
        .collect();
    let txs = summaries
        .into_iter()
        .map(|s| {
            // P6-X24: a ledger error fails the export (typed), never a panic.
            let d = rt.block_on(core.tx_detail(s.txid))?;
            Ok(detail_row(s, d.as_ref(), network, &names))
        })
        .collect::<Result<Vec<_>, CoreError>>()?;
    Ok(ExportData { txs, tip })
}

/// One asset's movement through this wallet's coins in a transaction.
struct Leg {
    /// The asset id, lowercase.
    id: String,
    /// The net in base units (+ our new coins, − our spent coins).
    net: i64,
    /// Unique ids `[start, end)` on our spent coins.
    ins: Vec<(u64, u64)>,
    /// Unique ids `[start, end)` on our new coins.
    outs: Vec<(u64, u64)>,
}

/// The unique ids `[start, end)` an asset coin holds: `amount / COIN` ids
/// from `unique_id` (spec 06, rl-core's `assets` rule); `None` for a
/// fungible asset.
fn unique_ids(t: &AssetTransfer) -> Option<(u64, u64)> {
    let start = t.unique_id?;
    let len = u64::try_from(t.amount / rl_core::amount::COIN_I64).unwrap_or(0);
    Some((start, start.saturating_add(len)))
}

/// `[start, end)` ranges sorted, with overlapping or adjacent ones merged
/// and empty ones dropped.
fn merged(rs: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut v: Vec<(u64, u64)> = rs.iter().copied().filter(|(s, e)| s < e).collect();
    v.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
    for (s, e) in v {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// The ids in `a` that are not in `b`, as merged ranges.
fn ids_minus(a: &[(u64, u64)], b: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let b = merged(b);
    let mut out = Vec::new();
    for (s, e) in merged(a) {
        let mut cur = s;
        for &(bs, be) in &b {
            if be <= cur {
                continue;
            }
            if bs >= e {
                break;
            }
            if bs > cur {
                out.push((cur, bs));
            }
            cur = be;
            if cur >= e {
                break;
            }
        }
        if cur < e {
            out.push((cur, e));
        }
    }
    out
}

/// A leg's name: `names`' name (lowercase id → name) or the id; for a
/// unique asset, the ids that moved — out for a negative net, in for a
/// positive one, ours after it for none.
fn leg_name(leg: &Leg, names: &HashMap<String, String>) -> String {
    let base = names
        .get(&leg.id)
        .cloned()
        .unwrap_or_else(|| leg.id.clone());
    let ids = match leg.net.signum() {
        -1 => ids_minus(&leg.ins, &leg.outs),
        1 => ids_minus(&leg.outs, &leg.ins),
        _ if leg.outs.is_empty() => merged(&leg.ins),
        _ => merged(&leg.outs),
    };
    if ids.is_empty() {
        return base;
    }
    let ids: Vec<String> = ids
        .iter()
        .map(|&(s, e)| {
            if e - s == 1 {
                format!("#{s}")
            } else {
                format!("#{s}-{}", e - 1)
            }
        })
        .collect();
    format!("{base} {}", ids.join(", "))
}

/// A file row from Core's summary and detail: the fee when this wallet
/// funded the transaction; the assets this wallet's coins moved (P6-X23,
/// delta a5 GPT F4: grouped by asset id from both sides — our spent coins
/// out, our new coins in — each with its own net and, for a unique asset,
/// the ids that moved; every asset with a net, else the first one our
/// coins carried, else none); the address by [`row_sign`] (a send's payee,
/// a receive's own output, as the tx detail's), named from `names`
/// (lowercase id → name) or by its id.
#[must_use]
pub fn detail_row(
    summary: TxSummary,
    detail: Option<&TxDetail>,
    network: Chain,
    names: &HashMap<String, String>,
) -> ExportTx {
    let Some(d) = detail else {
        return ExportTx::of(summary);
    };
    let funded = d.inputs.iter().any(|i| i.is_ours);
    let fee_sats = match (funded, d.miner_fee_sats, d.special_fee_sats) {
        (false, _, _) | (true, None, None) => None,
        (true, m, s) => Some(m.unwrap_or(0).saturating_add(s.unwrap_or(0))),
    };
    let mut legs: Vec<Leg> = Vec::new();
    let sides = d
        .outputs
        .iter()
        .map(|v| (v, 1i64))
        .chain(d.inputs.iter().map(|v| (v, -1i64)));
    for (v, sign) in sides {
        let Some(t) = v.asset.as_ref().filter(|_| v.is_ours) else {
            continue;
        };
        let id = t.asset_id.to_ascii_lowercase();
        let i = if let Some(i) = legs.iter().position(|l| l.id == id) {
            i
        } else {
            legs.push(Leg {
                id,
                net: 0,
                ins: Vec::new(),
                outs: Vec::new(),
            });
            legs.len() - 1
        };
        let leg = &mut legs[i];
        leg.net = leg.net.saturating_add(sign.saturating_mul(t.amount));
        if let Some(r) = unique_ids(t) {
            if sign < 0 {
                leg.ins.push(r);
            } else {
                leg.outs.push(r);
            }
        }
    }
    // Only our coins make a leg, so the first leg is one our coins carried.
    let mut shown: Vec<&Leg> = legs.iter().filter(|l| l.net != 0).collect();
    if shown.is_empty() {
        shown.extend(legs.first());
    }
    let assets: Vec<ExportAsset> = shown
        .into_iter()
        .map(|l| ExportAsset {
            name: leg_name(l, names),
            net_units: l.net,
        })
        .collect();
    let params = params_for(network);
    let payee = d
        .outputs
        .iter()
        .filter(|v| !v.is_ours)
        .find_map(|v| v.address.as_ref());
    let ours = d
        .outputs
        .iter()
        .filter(|v| v.is_ours)
        .find_map(|v| v.address.as_ref());
    let address = if row_sign(summary.net_sats, &assets) < 0 {
        payee.or(ours)
    } else {
        ours.or(payee)
    }
    .map(|a| a.display(params));
    ExportTx {
        summary,
        fee_sats,
        address,
        assets,
    }
}

/// Made-up rows (the tests' and the shots' source): `fetch` answers at once
/// with the rows inside the range. The app never uses it.
#[derive(Clone, Debug, Default)]
pub struct FixedSource {
    /// Every transaction of the made-up wallet.
    pub txs: Vec<ExportTx>,
    /// The tip height it reports.
    pub tip: Option<u32>,
}

impl ExportSource for FixedSource {
    fn fetch(
        &self,
        _: Option<&CoreHandle>,
        range: TsRange,
        _: Chain,
        full: bool,
        done: ExportDone,
    ) {
        let txs = self
            .txs
            .iter()
            .filter(|t| range.contains(t.summary.timestamp))
            .map(|t| {
                if full {
                    t.clone()
                } else {
                    ExportTx::of(t.summary.clone())
                }
            })
            .collect();
        done(Ok(ExportData { txs, tip: self.tip }));
    }
}

// ---- the sheet's state -------------------------------------------------------------

/// A side of the range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// "From".
    From,
    /// "To".
    To,
}

impl Side {
    /// The screen's number (1 = From, 2 = To).
    #[must_use]
    pub const fn ui(self) -> i32 {
        match self {
            Self::From => 1,
            Self::To => 2,
        }
    }

    /// The side a screen number names.
    #[must_use]
    pub const fn from_ui(n: i32) -> Option<Self> {
        match n {
            1 => Some(Self::From),
            2 => Some(Self::To),
            _ => None,
        }
    }
}

/// The count line's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    /// No range to count (the start is after the end).
    Idle,
    /// The source is answering.
    Counting,
    /// The range holds this many transactions.
    Done(usize),
    /// The source failed.
    Failed,
}

/// P6-X23: what Export captured when it opened the Save dialog.
struct SaveSpec {
    /// The sheet that asked.
    sheet: u64,
    /// The zone of the rows' local times and of the range.
    zone: Arc<dyn ExportZone>,
    /// The range the suggested name describes, both ends set when the name
    /// has dates: the default From ("First transaction") is captured as
    /// the first transaction's day, the default To as today (P6-X54, a5
    /// GPT1 F5). Only a wallet with no transaction yet keeps an open From.
    range: TsRange,
}

/// P6-X23: the write in flight.
struct Writing {
    /// The sheet that started it (only that one closes when it lands).
    sheet: u64,
    /// The file's name, for the toast.
    name: String,
}

/// The Tools export section's state.
pub struct ExportVm {
    open: bool,
    from: Option<Ymd>,
    to: Option<Ymd>,
    picking: Option<Side>,
    count: Count,
    /// The oldest time in the counted range (the file name's default From).
    first_ts: Option<i64>,
    /// Bumped by every count request: an older answer is dropped.
    generation: u64,
    /// P6-X23: bumped by every open — which sheet a save belongs to.
    sheet: u64,
    /// The Save dialog is open (kept when the sheet opens again).
    dialog_open: bool,
    /// The sheet closed (or the wallet locked) while the dialog was open:
    /// its answer is dropped (kept when the sheet opens again).
    dialog_dropped: bool,
    /// P6-X23: what Export captured for the open dialog — its sheet, the
    /// zone and the range — so the file is the range the name said.
    pending: Option<SaveSpec>,
    /// The write in flight: its sheet and file name (kept when the sheet
    /// opens again).
    writing: Option<Writing>,
    /// P6-X23-R (delta a5 Gemini NW F1): a save's toast that landed while
    /// the lock screen was up — it names the file and the row count — held
    /// for the unlock (as a send's "Sent …" is).
    held_toast: Option<Toast>,
    /// The day `KitToday` holds (the tick rolls it at midnight).
    today: Option<Ymd>,
    network: Chain,
    /// P6-V46b: the zone line ("Time zone: …"), as last shown.
    zone_line: String,
    /// P6-V46b: the zone line's info note is open.
    note_open: bool,
}

impl Default for ExportVm {
    fn default() -> Self {
        Self {
            open: false,
            from: None,
            to: None,
            picking: None,
            count: Count::Idle,
            first_ts: None,
            generation: 0,
            sheet: 0,
            dialog_open: false,
            dialog_dropped: false,
            pending: None,
            writing: None,
            held_toast: None,
            today: None,
            network: Chain::Mainnet,
            zone_line: String::new(),
            note_open: false,
        }
    }
}

impl ExportVm {
    /// The sheet is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The picked start and end days (`None` = the default).
    #[must_use]
    pub fn range_days(&self) -> (Option<Ymd>, Option<Ymd>) {
        (self.from, self.to)
    }

    /// The count line's state.
    #[must_use]
    pub fn count(&self) -> Count {
        self.count
    }

    /// The Save dialog is open (its answer has not come back yet).
    #[must_use]
    pub fn save_dialog_open(&self) -> bool {
        self.dialog_open
    }

    /// The Save dialog is open or the file is being written (this sheet's
    /// save or an earlier one's: one save at a time).
    #[must_use]
    pub fn busy(&self) -> bool {
        self.dialog_open || self.writing.is_some()
    }

    /// P6-X23: the save in flight is this sheet's (its controls wait for
    /// it; an earlier sheet's save only keeps Export off).
    fn sheet_busy(&self) -> bool {
        let mine = |sheet: u64| sheet == self.sheet;
        (self.dialog_open && self.pending.as_ref().is_some_and(|p| mine(p.sheet)))
            || self.writing.as_ref().is_some_and(|w| mine(w.sheet))
    }

    /// The start is not after the end.
    #[must_use]
    pub fn range_ok(&self) -> bool {
        !matches!((self.from, self.to), (Some(f), Some(t)) if f > t)
    }

    /// Export is on: unlocked, the sheet open on its range view, a valid
    /// range counted and not empty (P6-X23: the count has landed — the
    /// name's default From is its first transaction), nothing in flight.
    #[must_use]
    pub fn export_enabled(&self, unlocked: bool) -> bool {
        unlocked
            && self.open
            && self.picking.is_none()
            && self.range_ok()
            && matches!(self.count, Count::Done(n) if n > 0)
            && !self.busy()
    }

    /// The count line.
    #[must_use]
    pub fn count_text(&self) -> String {
        match self.count {
            Count::Idle => String::new(),
            Count::Counting => crate::i18n::tr(COUNTING).into_owned(),
            Count::Done(0) => crate::i18n::tr(NO_TRANSACTIONS).into_owned(),
            Count::Done(1) => crate::i18n::tr("1 transaction").into_owned(),
            Count::Done(n) => crate::i18n::tr_args(
                "{} transactions",
                &[&format::group_digits(u64::try_from(n).unwrap_or(u64::MAX))],
            ),
            Count::Failed => crate::i18n::tr(COUNT_FAILED).into_owned(),
        }
    }

    /// The zone line ("Time zone: Asia/Tokyo (JST, UTC+9)"; "" before the
    /// sheet opens).
    #[must_use]
    pub fn zone_line(&self) -> &str {
        &self.zone_line
    }

    /// The zone line's info note is open.
    #[must_use]
    pub fn note_open(&self) -> bool {
        self.note_open
    }

    /// The line that says why Export is off ("" = none).
    #[must_use]
    pub fn reason_text(&self) -> String {
        if self.range_ok() {
            String::new()
        } else {
            crate::i18n::tr(START_AFTER_END).into_owned()
        }
    }

    /// A side's text: its day, or its default.
    #[must_use]
    pub fn side_text(&self, side: Side) -> String {
        match side {
            Side::From => self
                .from
                .map_or_else(|| crate::i18n::tr(FIRST_TRANSACTION).into_owned(), day_text),
            Side::To => self
                .to
                .map_or_else(|| crate::i18n::tr(TODAY).into_owned(), day_text),
        }
    }

    /// The range as inclusive Unix seconds in `zone`: From's 00:00:00 (the
    /// default: open — nothing is older than the first transaction), To's
    /// 23:59:59, the default To being `today` (P6-X23, delta a5 GPT F7:
    /// "Today" is a day, not an open end).
    #[must_use]
    pub fn ts_range(&self, zone: &dyn ExportZone, today: Ymd) -> TsRange {
        TsRange {
            from: self.from.map(|d| zone.day_start(d)),
            to: Some(zone.day_end(self.to.unwrap_or(today))),
        }
    }

    /// The Save dialog's name: `raptor-lite-transactions-<from>-to-<to>.csv`
    /// in local dates (the default From is the first transaction's day,
    /// the default To `today`, the day [`Self::ts_range`] ends on).
    #[must_use]
    pub fn suggested_name(&self, zone: &dyn ExportZone, today: Ymd) -> String {
        let from = self
            .from
            .or_else(|| self.first_ts.map(|t| zone.local_day(t)))
            .unwrap_or(today);
        let to = self.to.unwrap_or(today);
        format!(
            "raptor-lite-transactions-{}-to-{}.csv",
            iso_day(from),
            iso_day(to)
        )
    }

    /// The day the picker opens on for `side`: its day, or its default (the
    /// first transaction's day, else genesis; today).
    fn pick_start(&self, side: Side, zone: &dyn ExportZone, today: Ymd) -> Ymd {
        let day = match side {
            Side::From => self
                .from
                .or_else(|| self.first_ts.map(|t| zone.local_day(t)))
                .unwrap_or(GENESIS_DAY),
            Side::To => self.to.unwrap_or(today),
        };
        day.clamp_to(GENESIS_DAY, today.max(GENESIS_DAY))
    }

    /// Close the sheet (Cancel, Escape, leaving Tools, the lock): an open
    /// dialog's answer will be dropped.
    fn close(&mut self) {
        self.open = false;
        self.picking = None;
        self.note_open = false;
        self.dialog_dropped = self.dialog_open;
    }
}

/// A Core or dialog answer for the export (through [`VmResult::Export`]).
pub enum ExportResult {
    /// The count line's answer: how many, and the oldest time.
    Counted {
        /// The request it answers.
        generation: u64,
        /// `(count, oldest time)`, or the source's error.
        result: Result<(usize, Option<i64>), CoreError>,
    },
    /// The Save dialog's answer: the file, or `None` (cancelled).
    SaveChosen(Option<PathBuf>),
    /// The file was written (its row count), or why not.
    Written(Result<usize, ExportError>),
}

impl std::fmt::Debug for ExportResult {
    // Redacted: a result never prints a path.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Counted { generation, result } => {
                write!(f, "Counted(gen {generation}, ok: {})", result.is_ok())
            }
            Self::SaveChosen(p) => write!(f, "SaveChosen(chosen: {})", p.is_some()),
            Self::Written(r) => write!(f, "Written({r:?})"),
        }
    }
}

/// Seconds since the Unix epoch of a clock reading.
fn unix_of(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

impl AppVm {
    /// The export section's state (a read-only test hook).
    #[must_use]
    pub fn export(&self) -> &ExportVm {
        &self.export
    }

    /// Install the export's transaction source ([`CoreSource`] by default;
    /// the tests a [`FixedSource`]).
    pub fn set_export_source(&mut self, source: Box<dyn ExportSource>) {
        self.export_source = source;
    }

    /// Pin the export's time zone (the tests: a fixed or scripted zone).
    /// Unpinned — the app — it is [`effective_zone`], read at each use.
    pub fn set_export_zone(&mut self, zone: Arc<dyn ExportZone>) {
        self.export_zone = Some(zone);
        self.export_zone_changed();
    }

    /// The zone the export uses now: the pinned one, else the effective
    /// zone (P6-V46b: Settings → Time's, read again at each call).
    fn export_zone(&self) -> Arc<dyn ExportZone> {
        self.export_zone.clone().unwrap_or_else(effective_zone)
    }

    /// The time settings changed (P6-V46b: `after_time_setting`, a pin):
    /// `KitToday` and an open sheet's zone line follow at once, not at the
    /// next tick.
    pub(super) fn export_zone_changed(&mut self) {
        self.export.today = None;
        self.export_tick(SystemTime::now());
    }

    /// The chain the addresses display for (from `set_gui_settings`).
    pub(super) fn set_export_network(&mut self, network: Chain) {
        self.export.network = network;
    }

    /// Push the export's state into the `ToolsExport` global.
    pub(super) fn sync_export(&self) {
        let g = self.app.global::<ExportGlobal>();
        let e = &self.export;
        let unlocked = self.lock.is_unlocked();
        g.set_unlocked(unlocked);
        g.set_open(e.open);
        g.set_from_text(e.side_text(Side::From).into());
        g.set_to_text(e.side_text(Side::To).into());
        g.set_from_set(e.from.is_some());
        g.set_to_set(e.to.is_some());
        g.set_count_text(e.count_text().into());
        g.set_reason(e.reason_text().into());
        g.set_export_enabled(e.export_enabled(unlocked));
        g.set_busy(e.sheet_busy());
        g.set_picking(e.picking.map_or(0, Side::ui));
        g.set_zone_text(e.zone_line.as_str().into());
        g.set_zone_note(crate::i18n::tr(ZONE_NOTE).into_owned().into());
        g.set_zone_note_open(e.note_open);
    }

    /// The 200 ms tick: `KitToday` follows the local day (it rolls at
    /// midnight; the pickers' default upper bound) in the zone in force
    /// now, and so does an open sheet's zone line (P6-V46b).
    pub(super) fn export_tick(&mut self, now: SystemTime) {
        // P6-X23-R: a save's toast held behind the lock screen shows once
        // the unlock has taken it away.
        if !self.lock_screen_up()
            && let Some(t) = self.export.held_toast.take()
        {
            self.push_toast(t);
        }
        let zone = self.export_zone();
        let unix = unix_of(now);
        let today = zone.local_day(unix);
        let before = self.export.today;
        if before != Some(today) {
            self.export.today = Some(today);
            let k = self.app.global::<KitToday>();
            k.set_year(today.year);
            k.set_month(today.month);
            k.set_day(today.day);
        }
        if self.export.open {
            let counted = self.export_zone_line(&*zone, unix);
            // P6-X23: a new local day moves the default end ("Today").
            let rolled = before.is_some_and(|b| b != today);
            if rolled && !counted && self.export.to.is_none() {
                self.request_export_count();
                self.sync_export();
            }
        }
    }

    /// The zone line in `zone` at `now` (P6-V46b). When it moved (the
    /// setting, the machine's zone, a daylight-saving change) the sheet
    /// shows the new line, and a picked day's bounds may have moved, so the
    /// range is counted again.
    fn export_zone_line(&mut self, zone: &dyn ExportZone, now: i64) -> bool {
        let line = format!("{}{}", crate::i18n::tr(ZONE_PREFIX), zone.describe(now));
        if line == self.export.zone_line {
            return false;
        }
        let first = self.export.zone_line.is_empty();
        self.export.zone_line = line;
        // P6-X23: the default end (today's 23:59:59) is in the zone too, so
        // every range counts again, not only a picked one.
        if !first {
            self.request_export_count();
        }
        self.sync_export();
        !first
    }

    /// Today's local day (as `KitToday` holds it).
    fn export_today(&mut self) -> Ymd {
        self.export_tick(SystemTime::now());
        self.export
            .today
            .unwrap_or_else(|| self.export_zone().local_day(unix_of(SystemTime::now())))
    }

    /// Leaving Tools or the lock: the sheet closes; an open Save dialog's
    /// answer will be dropped. A file being written finishes.
    pub(super) fn export_on_leave(&mut self) {
        self.export.close();
        self.sync_export();
    }

    /// Escape: the picker view goes back to the range, an open zone note
    /// closes (P6-V46b; the screen gives the focus back to its info
    /// button), the range view closes the sheet (not while the dialog or the
    /// write runs). `true` = handled.
    pub(super) fn export_escape(&mut self) -> bool {
        if self.router.current() != Screen::Tools || !self.export.open {
            return false;
        }
        if self.export.picking.is_some() {
            self.export.picking = None;
        } else if self.export.note_open {
            self.export.note_open = false;
        } else if !self.export.sheet_busy() {
            self.export.close();
        }
        self.sync_export();
        true
    }

    /// Ask the source how many transactions the range holds.
    fn request_export_count(&mut self) {
        self.export.generation += 1;
        if !self.export.range_ok() {
            self.export.count = Count::Idle;
            return;
        }
        self.export.count = Count::Counting;
        let generation = self.export.generation;
        let zone = self.export_zone();
        let today = self
            .export
            .today
            .unwrap_or_else(|| zone.local_day(unix_of(SystemTime::now())));
        let range = self.export.ts_range(&*zone, today);
        let tx = self.results_tx.clone();
        self.export_source.fetch(
            self.handle.as_ref(),
            range,
            self.export.network,
            false,
            Box::new(move |res| {
                let result = res.map(|d| {
                    let oldest = d.txs.iter().map(|t| t.summary.timestamp).min();
                    (d.txs.len(), oldest)
                });
                let _ = tx.send(VmResult::Export(ExportResult::Counted {
                    generation,
                    result,
                }));
            }),
        );
    }

    /// "Export transactions…": the sheet opens on the default range (all
    /// time) and counts it. Off while locked, and while the consolidation
    /// review sheet covers the page (P6-X54, a5 GPT F7: a stale key or an
    /// assistive default action never opens Export over the review).
    fn export_open_pressed(&mut self) {
        self.note_activity();
        if !self.lock.is_unlocked() || self.export.open || self.tools.review_open() {
            return;
        }
        // P6-X23 (delta a5 Fable F6 / GPT F1): a save an earlier sheet
        // started (its dialog, its write) keeps its state: its answer stays
        // dropped, its name stays for the toast, and Export stays off until
        // it lands.
        let e = std::mem::take(&mut self.export);
        self.export = ExportVm {
            open: true,
            network: e.network,
            today: e.today,
            generation: e.generation,
            sheet: e.sheet.wrapping_add(1),
            dialog_open: e.dialog_open,
            dialog_dropped: e.dialog_dropped,
            pending: e.pending,
            writing: e.writing,
            held_toast: e.held_toast,
            ..ExportVm::default()
        };
        let _ = self.export_today();
        self.request_export_count();
        self.sync_export();
    }

    /// The zone line's info button (P6-V46b): its note opens or closes.
    fn export_zone_info_pressed(&mut self) {
        self.note_activity();
        if !self.export.open {
            return;
        }
        self.export.note_open = !self.export.note_open;
        self.sync_export();
    }

    /// Cancel on the range view.
    fn export_cancel_pressed(&mut self) {
        self.note_activity();
        if self.export.sheet_busy() {
            return;
        }
        self.export.close();
        self.sync_export();
    }

    /// A side's day button: the picker view opens on its day (or default).
    fn export_pick_pressed(&mut self, side: i32) {
        self.note_activity();
        let Some(side) = Side::from_ui(side) else {
            return;
        };
        if !self.export.open || self.export.sheet_busy() {
            return;
        }
        let today = self.export_today();
        let start = self.export.pick_start(side, &*self.export_zone(), today);
        let g = self.app.global::<ExportGlobal>();
        g.set_pick_year(start.year);
        g.set_pick_month(start.month);
        g.set_pick_day(start.day);
        self.export.picking = Some(side);
        self.sync_export();
    }

    /// Done on the picker view: the wheels' day becomes the side's day
    /// (clamped by the picker's own rule) and the range is counted again.
    fn export_pick_done(&mut self) {
        self.note_activity();
        let Some(side) = self.export.picking.take() else {
            return;
        };
        let g = self.app.global::<ExportGlobal>();
        let picked = Ymd::new(g.get_pick_year(), g.get_pick_month(), g.get_pick_day());
        let today = self.export_today();
        let day = picked.clamp_to(GENESIS_DAY, today.max(GENESIS_DAY));
        match side {
            Side::From => self.export.from = Some(day),
            Side::To => self.export.to = Some(day),
        }
        self.request_export_count();
        self.sync_export();
    }

    /// Cancel on the picker view: back to the range, nothing changed.
    fn export_pick_cancelled(&mut self) {
        self.note_activity();
        self.export.picking = None;
        self.sync_export();
    }

    /// A side's ✕: back to its default; the range is counted again.
    fn export_clear_pressed(&mut self, side: i32) {
        self.note_activity();
        if self.export.sheet_busy() {
            return;
        }
        match Side::from_ui(side) {
            Some(Side::From) => self.export.from = None,
            Some(Side::To) => self.export.to = None,
            None => return,
        }
        self.request_export_count();
        self.sync_export();
    }

    /// Export: the system's Save dialog opens on the suggested name.
    /// P6-X23 (delta a5 GPT F7): the zone and the range (its end is today's
    /// 23:59:59 by default) are captured here, once per save, so the file
    /// holds the range its name says.
    fn export_pressed(&mut self) {
        self.note_activity();
        // A new local day counts again first (Export waits for it).
        let today = self.export_today();
        if !self.export.export_enabled(self.lock.is_unlocked()) {
            return;
        }
        let zone = self.export_zone();
        let name = self.export.suggested_name(&*zone, today);
        let mut range = self.export.ts_range(&*zone, today);
        // P6-X54 (a5 GPT1 F5, T7): "First transaction" starts on the day the
        // name prints, captured here too: an older transaction found while
        // the dialog is open goes into the next export, not into a file
        // whose name starts later.
        if range.from.is_none()
            && let Some(first) = self.export.first_ts
        {
            range.from = Some(zone.day_start(zone.local_day(first)));
        }
        self.export.pending = Some(SaveSpec {
            sheet: self.export.sheet,
            zone,
            range,
        });
        self.export.dialog_open = true;
        self.sync_export();
        let tx = self.results_tx.clone();
        self.file_dialog.save_file(
            self.app.window(),
            &name,
            CSV_FILTER,
            Box::new(move |chosen| {
                let _ = tx.send(VmResult::Export(ExportResult::SaveChosen(chosen)));
            }),
        );
    }

    /// The Save dialog answered. Cancel (or an answer after the sheet
    /// closed or the wallet locked) writes nothing and says nothing (P6-X13:
    /// a cancel because no dialog could open says [`NO_DIALOG`]); a file:
    /// read the range in full, build the CSV and write it off the UI thread
    /// — never into the data folder, or the wallets / chain folder, also
    /// when linked elsewhere (P6-X13, P6-X51, [`in_data_folder`]).
    fn export_file_chosen(&mut self, chosen: Option<PathBuf>) {
        self.export.dialog_open = false;
        let dropped = std::mem::take(&mut self.export.dialog_dropped);
        // P6-X23: only the open sheet that asked writes, with what it
        // captured at Export.
        let sheet = self.export.sheet;
        let spec = self.export.pending.take().filter(|p| p.sheet == sheet);
        let go = !dropped
            && spec.is_some()
            && self.export.open
            && self.lock.is_unlocked()
            && self.export.range_ok();
        if go && chosen.is_none() && !self.file_dialog.available() {
            self.push_toast(Toast {
                kind: ToastKind::Error,
                message: crate::i18n::tr(NO_DIALOG).into_owned(),
                sticky: false,
            });
        }
        let (Some(chosen), Some(SaveSpec { zone, range, .. }), true) = (chosen, spec, go) else {
            self.sync_export();
            return;
        };
        let (dest, replace) = csv_target(chosen);
        self.export.writing = Some(Writing {
            sheet,
            name: file_name_of(&dest),
        });
        self.sync_export();
        let tx = self.results_tx.clone();
        let data_dir = self.save_guard_dir();
        let network = self.export.network;
        self.export_source.fetch(
            self.handle.as_ref(),
            range,
            network,
            true,
            Box::new(move |res| {
                let out = res.map_err(|_| ExportError::Read).and_then(|data| {
                    // P6-X13 item 1: checked right before the write. P6-X51
                    // (X43-R C1): the wallets / chain folder count wherever
                    // a link puts them, so a Replace never renames the CSV
                    // over a linked wallet file.
                    if in_data_folder(&dest, data_dir.as_deref()) {
                        return Err(ExportError::DataFolder);
                    }
                    let csv = csv_text(&data, &*zone);
                    write_file_atomic(&dest, replace, csv.as_bytes()).map(|()| data.txs.len())
                });
                let _ = tx.send(VmResult::Export(ExportResult::Written(out)));
            }),
        );
    }

    /// A source or dialog answer (from `pump_results`).
    pub(super) fn apply_export_result(&mut self, r: ExportResult) {
        match r {
            ExportResult::Counted { generation, result } => {
                if generation != self.export.generation {
                    return; // an older range's answer
                }
                match result {
                    Ok((n, oldest)) => {
                        self.export.count = Count::Done(n);
                        self.export.first_ts = oldest.or(self.export.first_ts);
                    }
                    Err(_) => self.export.count = Count::Failed,
                }
                self.sync_export();
            }
            ExportResult::SaveChosen(chosen) => self.export_file_chosen(chosen),
            ExportResult::Written(res) => {
                let (sheet, name) = self
                    .export
                    .writing
                    .take()
                    .map_or((None, String::new()), |w| (Some(w.sheet), w.name));
                let toast = match res {
                    Ok(n) => {
                        // P6-X23: only the sheet that started the write
                        // closes; one opened since stays as it is.
                        if sheet == Some(self.export.sheet) {
                            self.export.close();
                        }
                        let rows = if n == 1 {
                            crate::i18n::tr("1 transaction").into_owned()
                        } else {
                            crate::i18n::tr_args(
                                "{} transactions",
                                &[&format::group_digits(u64::try_from(n).unwrap_or(u64::MAX))],
                            )
                        };
                        Toast {
                            kind: ToastKind::Success,
                            message: crate::i18n::tr_args("Exported {} to {}", &[&rows, &name]),
                            sticky: false,
                        }
                    }
                    Err(e) => {
                        // No path in the log: the error kind only.
                        tracing::warn!("transaction export failed: {e:?}");
                        Toast {
                            kind: ToastKind::Error,
                            message: crate::i18n::tr(e.message()).into_owned(),
                            sticky: false,
                        }
                    }
                };
                // P6-X23-R (delta a5 Gemini NW F1): the file is written, but
                // a locked wallet shows nothing about it (the count, the
                // name) until the unlock (`export_tick` shows it then).
                if self.lock_screen_up() {
                    self.export.held_toast = Some(toast);
                } else {
                    self.push_toast(toast);
                }
                self.sync_export();
            }
        }
    }
}

/// Wire the Tools export section and its sheet to the app VM.
pub fn wire_export(app: &Rc<App>, vm: &Rc<Mutex<AppVm>>) {
    let g = app.global::<ExportGlobal>();
    let v = vm.clone();
    g.on_open_pressed(move || with_vm(&v, AppVm::export_open_pressed));
    let v = vm.clone();
    g.on_cancel_pressed(move || with_vm(&v, AppVm::export_cancel_pressed));
    let v = vm.clone();
    g.on_pick_pressed(move |side| with_vm(&v, |vm| vm.export_pick_pressed(side)));
    let v = vm.clone();
    g.on_clear_pressed(move |side| with_vm(&v, |vm| vm.export_clear_pressed(side)));
    let v = vm.clone();
    g.on_pick_done(move || with_vm(&v, AppVm::export_pick_done));
    let v = vm.clone();
    g.on_pick_cancelled(move || with_vm(&v, AppVm::export_pick_cancelled));
    let v = vm.clone();
    g.on_export_pressed(move || with_vm(&v, AppVm::export_pressed));
    let v = vm.clone();
    g.on_zone_info_pressed(move || with_vm(&v, AppVm::export_zone_info_pressed));
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::Txid;

    /// UTC−5 without daylight saving.
    const EST: FixedZone = FixedZone {
        offset_secs: -5 * 3600,
        abbrev: "EST",
    };
    /// UTC+5:30 (India).
    const IST: FixedZone = FixedZone {
        offset_secs: 5 * 3600 + 1800,
        abbrev: "IST",
    };

    /// New York in 2026 around the spring change (2026-03-08 07:00:00 UTC:
    /// 02:00 EST becomes 03:00 EDT) — a scripted zone with two offsets.
    struct NewYork2026;
    const SPRING_2026: i64 = 1_772_953_200;
    impl NewYork2026 {
        fn zone_at(unix: i64) -> FixedZone {
            if unix < SPRING_2026 {
                FixedZone {
                    offset_secs: -5 * 3600,
                    abbrev: "EST",
                }
            } else {
                FixedZone {
                    offset_secs: -4 * 3600,
                    abbrev: "EDT",
                }
            }
        }
    }
    impl ExportZone for NewYork2026 {
        fn day_start(&self, day: Ymd) -> i64 {
            Self::zone_at(day.unix_start()).day_start(day)
        }
        fn day_end(&self, day: Ymd) -> i64 {
            Self::zone_at(day.unix_start() + DAY_SECS).day_end(day)
        }
        fn local_text(&self, unix: i64) -> String {
            Self::zone_at(unix).local_text(unix)
        }
        fn local_day(&self, unix: i64) -> Ymd {
            Self::zone_at(unix).local_day(unix)
        }
        fn describe(&self, now: i64) -> String {
            Self::zone_at(now).describe(now)
        }
    }

    fn txid(n: u8) -> Txid {
        let mut b = [0u8; 32];
        b[0] = n;
        Txid::from_stored(b)
    }

    fn summary(n: u8, timestamp: i64, net_sats: i64) -> TxSummary {
        TxSummary {
            txid: txid(n),
            height: Some(100),
            timestamp,
            status: TxStatus::Confirmed,
            net_sats,
            label: None,
            instant_locked: false,
            consolidation: false,
            reward: None,
            issue: None,
        }
    }

    /// Lines of a file (CRLF ends).
    fn lines(csv: &str) -> Vec<&str> {
        assert!(csv.ends_with("\r\n"), "the last line ends with CRLF");
        csv.trim_end_matches("\r\n").split("\r\n").collect()
    }

    #[test]
    fn cells_are_quoted_when_they_hold_a_comma_a_quote_or_a_line_break() {
        assert_eq!(csv_cell("plain", true), "plain");
        assert_eq!(csv_cell("rent, May", true), "\"rent, May\"");
        assert_eq!(csv_cell("the \"big\" one", true), "\"the \"\"big\"\" one\"");
        assert_eq!(csv_cell("two\nlines", true), "\"two\nlines\"");
        assert_eq!(csv_cell("cr\rhere", true), "\"cr\rhere\"");
        assert_eq!(csv_cell("", true), "");
        assert_eq!(csv_cell("Zoë · 東京", true), "Zoë · 東京", "UTF-8 as is");
    }

    #[test]
    fn a_text_cell_that_starts_like_a_formula_gets_a_quote_mark() {
        assert_eq!(
            csv_cell("=HYPERLINK(\"x\")", true),
            "\"'=HYPERLINK(\"\"x\"\")\""
        );
        assert_eq!(csv_cell("+1 555", true), "'+1 555");
        assert_eq!(csv_cell("-2+3", true), "'-2+3");
        assert_eq!(csv_cell("@SUM(A1)", true), "'@SUM(A1)");
        assert_eq!(csv_cell("\tcmd", true), "'\tcmd");
        assert_eq!(csv_cell("\rcmd", true), "\"'\rcmd\"");
        assert_eq!(csv_cell("a=b", true), "a=b", "only a leading sign counts");
        // The app's own values are never altered.
        assert_eq!(csv_cell("-12.50000000", false), "-12.50000000");
        // Through a whole row: the label, address and asset are guarded,
        // the amount column is not.
        let mut tx = ExportTx::of(TxSummary {
            label: Some("=cmd|' /C calc'!A0".to_owned()),
            ..summary(1, 1_795_478_400, -1_250_000_000)
        });
        tx.address = Some("@evil".to_owned());
        tx.assets = vec![ExportAsset {
            name: "+ASSET".to_owned(),
            net_units: -5,
        }];
        let cells = row_cells(&tx, Some(100), &FixedZone::UTC);
        let line: Vec<String> = cells.iter().map(|(v, t)| csv_cell(v, *t)).collect();
        assert_eq!(line[4], "-12.50000000");
        assert_eq!(line[9], "'=cmd|' /C calc'!A0");
        assert_eq!(line[10], "'@evil");
        assert_eq!(line[11], "'+ASSET");
        assert_eq!(line[12], "-0.00000005");
    }

    #[test]
    fn amounts_have_eight_places_a_minus_sign_and_no_grouping() {
        assert_eq!(signed_amount(-1_250_000_000), "-12.50000000");
        assert_eq!(signed_amount(1), "0.00000001");
        assert_eq!(signed_amount(0), "0.00000000");
        assert_eq!(signed_amount(2_100_000_000_000_000), "21000000.00000000");
        assert_eq!(signed_amount(i64::MIN), "-92233720368.54775808");
    }

    #[test]
    fn the_utc_and_local_columns_follow_the_zone_across_a_dst_change() {
        let data = ExportData {
            txs: vec![
                ExportTx::of(summary(2, SPRING_2026, 100)),
                ExportTx::of(summary(1, SPRING_2026 - 1, 100)),
            ],
            tip: Some(100),
        };
        let csv = csv_text(&data, &NewYork2026);
        let l = lines(&csv);
        assert!(
            l[1].starts_with("2026-03-08 01:59:59 EST,2026-03-08T06:59:59Z,"),
            "{}",
            l[1]
        );
        assert!(
            l[2].starts_with("2026-03-08 03:00:00 EDT,2026-03-08T07:00:00Z,"),
            "{}",
            l[2]
        );
        // The range of the change day: 00:00 EST to 23:59:59 EDT (23 hours).
        let day = Ymd::new(2026, 3, 8);
        assert_eq!(NewYork2026.day_start(day), 1_772_946_000); // 05:00Z
        assert_eq!(NewYork2026.day_end(day), 1_773_028_799); // 03:59:59Z on the 9th
    }

    #[test]
    fn the_range_is_local_midnight_to_one_second_before_the_next() {
        let day = Ymd::new(2026, 11, 24);
        // 2026-11-24T00:00:00Z = 1_795_478_400.
        assert_eq!(FixedZone::UTC.day_start(day), 1_795_478_400);
        assert_eq!(FixedZone::UTC.day_end(day), 1_795_564_799);
        // EST: 05:00:00Z to 04:59:59Z the next day.
        assert_eq!(EST.day_start(day), 1_795_478_400 + 5 * 3600);
        assert_eq!(EST.day_end(day), 1_795_564_799 + 5 * 3600);
        // IST: 18:30:00Z the day before.
        assert_eq!(IST.day_start(day), 1_795_478_400 - 5 * 3600 - 1800);
        // Through the sheet's state: From and To are whole local days.
        let vm = ExportVm {
            from: Some(Ymd::new(2026, 1, 10)),
            to: Some(day),
            ..ExportVm::default()
        };
        let r = vm.ts_range(&EST, day);
        assert_eq!(r.from, Some(Ymd::new(2026, 1, 10).unix_start() + 5 * 3600));
        assert_eq!(r.to, Some(1_795_564_799 + 5 * 3600));
        assert_eq!(
            EST.local_text(r.from.unwrap_or(0)),
            "2026-01-10 00:00:00 EST"
        );
        assert_eq!(EST.local_text(r.to.unwrap_or(0)), "2026-11-24 23:59:59 EST");
        // P6-X23: all time ends at today's last second ("Today").
        assert_eq!(
            ExportVm::default().ts_range(&EST, day),
            TsRange {
                from: None,
                to: Some(1_795_564_799 + 5 * 3600),
            },
            "all time, to the end of today"
        );
    }

    #[test]
    fn a_start_after_the_end_turns_export_off_with_a_reason() {
        let mut vm = ExportVm {
            open: true,
            count: Count::Done(3),
            from: Some(Ymd::new(2026, 5, 2)),
            to: Some(Ymd::new(2026, 5, 1)),
            ..ExportVm::default()
        };
        assert!(!vm.range_ok());
        assert!(!vm.export_enabled(true));
        assert_eq!(vm.reason_text(), START_AFTER_END);
        vm.to = Some(Ymd::new(2026, 5, 2));
        assert!(vm.export_enabled(true), "the same day is a valid range");
        assert_eq!(vm.reason_text(), "");
        assert!(!vm.export_enabled(false), "locked");
        vm.count = Count::Done(0);
        assert!(!vm.export_enabled(true), "an empty range");
    }

    /// The sample in the card's report: a header and three made-up rows.
    #[test]
    fn the_file_is_a_header_and_rows_oldest_first() {
        let mut received = ExportTx::of(TxSummary {
            label: Some("Pay, May \"rent\"".to_owned()),
            ..summary(1, 1_795_478_400, 1_250_000_000)
        });
        received.address = Some("RAddrReceive1".to_owned());
        let mut sent = ExportTx::of(TxSummary {
            height: None,
            status: TxStatus::Unconfirmed,
            ..summary(2, 1_795_564_800, -50_022_600)
        });
        sent.fee_sats = Some(22_600);
        sent.address = Some("RAddrPayee2".to_owned());
        let mut asset = ExportTx::of(TxSummary {
            height: None,
            status: TxStatus::Conflicted,
            ..summary(3, 1_795_500_000, 0)
        });
        asset.assets = vec![ExportAsset {
            name: "=GOLD".to_owned(),
            net_units: 300_000_000,
        }];
        // Given out of order: the file is oldest first.
        let data = ExportData {
            txs: vec![sent, received, asset],
            tip: Some(105),
        };
        let csv = csv_text(&data, &EST);
        let l = lines(&csv);
        assert_eq!(l.len(), 4);
        assert_eq!(l[0], CSV_HEADER.join(","));
        assert_eq!(
            l[1],
            format!(
                "2026-11-23 19:00:00 EST,2026-11-24T00:00:00Z,{},Received,12.50000000,,Confirmed,6,100,\"Pay, May \"\"rent\"\"\",RAddrReceive1,,",
                txid(1).to_display_hex()
            )
        );
        assert_eq!(
            l[2],
            format!(
                "2026-11-24 01:00:00 EST,2026-11-24T06:00:00Z,{},Received,0.00000000,,Conflicted,0,,,,'=GOLD,3.00000000",
                txid(3).to_display_hex()
            )
        );
        assert_eq!(
            l[3],
            format!(
                "2026-11-24 19:00:00 EST,2026-11-25T00:00:00Z,{},Sent,-0.50022600,0.00022600,Unconfirmed,0,,,RAddrPayee2,,",
                txid(2).to_display_hex()
            )
        );
    }

    #[test]
    fn the_suggested_name_uses_local_dates() {
        let vm = ExportVm {
            from: Some(Ymd::new(2026, 1, 10)),
            to: Some(Ymd::new(2026, 6, 30)),
            ..ExportVm::default()
        };
        assert_eq!(
            vm.suggested_name(&EST, Ymd::new(2026, 11, 24)),
            "raptor-lite-transactions-2026-01-10-to-2026-06-30.csv"
        );
        // Defaults: the first transaction's local day, today's local day.
        let vm = ExportVm {
            first_ts: Some(1_795_478_400), // 2026-11-23 19:00 EST
            ..ExportVm::default()
        };
        assert_eq!(
            vm.suggested_name(&EST, EST.local_day(1_795_478_400 + DAY_SECS)),
            "raptor-lite-transactions-2026-11-23-to-2026-11-24.csv"
        );
    }

    #[test]
    fn a_chosen_name_without_an_extension_gets_csv_and_keeps_a_file_there() {
        assert_eq!(
            csv_target(PathBuf::from("/x/out.csv")),
            (PathBuf::from("/x/out.csv"), true)
        );
        assert_eq!(
            csv_target(PathBuf::from("/x/out")),
            (PathBuf::from("/x/out.csv"), false)
        );
        let dir = std::env::temp_dir().join(format!(
            "rl-export-unit-{}-{}",
            std::process::id(),
            temp_name()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let dest = dir.join("out.csv");
        write_file_atomic(&dest, true, b"one").expect("first write");
        assert_eq!(std::fs::read(&dest).expect("read"), b"one");
        write_file_atomic(&dest, true, b"two").expect("the dialog asked: replace");
        assert_eq!(std::fs::read(&dest).expect("read"), b"two");
        assert_eq!(
            write_file_atomic(&dest, false, b"three"),
            Err(ExportError::Exists)
        );
        assert_eq!(std::fs::read(&dest).expect("read"), b"two", "kept");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dest).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "owner-only");
        }
        let names: Vec<String> = std::fs::read_dir(&dir)
            .expect("ls")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["out.csv".to_owned()], "no temporary file stays");
        assert!(matches!(
            write_file_atomic(&dir.join("no-such-dir").join("x.csv"), true, b"x"),
            Err(ExportError::Write(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_count_line_and_the_side_texts() {
        let mut vm = ExportVm::default();
        assert_eq!(vm.side_text(Side::From), FIRST_TRANSACTION);
        assert_eq!(vm.side_text(Side::To), TODAY);
        vm.from = Some(Ymd::new(2021, 2, 26));
        assert_eq!(vm.side_text(Side::From), "Feb 26, 2021");
        for (c, t) in [
            (Count::Idle, ""),
            (Count::Counting, COUNTING),
            (Count::Done(0), NO_TRANSACTIONS),
            (Count::Done(1), "1 transaction"),
            (Count::Done(1214), "1,214 transactions"),
            (Count::Failed, COUNT_FAILED),
        ] {
            vm.count = c;
            assert_eq!(vm.count_text(), t);
        }
    }

    // ---- P6-X23: asset rows, placement, today ----

    const GOLD: &str = "aa00000000000000000000000000000000000000000000000000000000000001";
    const SILVER: &str = "aa00000000000000000000000000000000000000000000000000000000000002";
    const BADGE: &str = "aa00000000000000000000000000000000000000000000000000000000000003";
    const COIN: i64 = rl_core::amount::COIN_I64;

    /// Regtest addresses: one of this wallet's, one of somebody else's.
    const OURS: &str = "yLxbzpcXn5vgD1rupyVWM2bn5SW39PF4ns";
    const THEIRS: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";

    fn view(ours: bool, value: u64, asset: Option<AssetTransfer>) -> rl_core::api::ScriptView {
        let a = if ours { OURS } else { THEIRS };
        rl_core::api::ScriptView {
            script: Vec::new(),
            address: Some(rl_core::Address::parse(a, params_for(Chain::Regtest)).expect("regtest")),
            value_sats: Some(value),
            is_ours: ours,
            asset,
        }
    }

    fn fungible(id: &str, amount: i64) -> Option<AssetTransfer> {
        Some(AssetTransfer {
            asset_id: id.to_owned(),
            is_unique: false,
            unique_id: None,
            amount,
        })
    }

    /// A unique asset coin holding `n` ids from `first`.
    fn unique(id: &str, first: u64, n: i64) -> Option<AssetTransfer> {
        Some(AssetTransfer {
            asset_id: id.to_owned(),
            is_unique: true,
            unique_id: Some(first),
            amount: n * COIN,
        })
    }

    /// The row for a transaction with these sides and RTM net.
    fn row_of(
        net_sats: i64,
        inputs: Vec<rl_core::api::ScriptView>,
        outputs: Vec<rl_core::api::ScriptView>,
    ) -> ExportTx {
        let s = summary(7, 1_795_478_400, net_sats);
        let d = TxDetail {
            summary: s.clone(),
            inputs,
            outputs,
            miner_fee_sats: Some(1_000),
            special_fee_sats: None,
        };
        let names = HashMap::from([(GOLD.to_owned(), "GOLD".to_owned())]);
        detail_row(s, Some(&d), Chain::Regtest, &names)
    }

    fn asset(name: &str, net_units: i64) -> ExportAsset {
        ExportAsset {
            name: name.to_owned(),
            net_units,
        }
    }

    /// P6-X23 (delta a5 GPT F4): an asset row's identity, quantity,
    /// direction and address follow one rule — this wallet's coins on both
    /// sides, per asset id. Red (base rule): an asset send that pays no RTM
    /// of its own showed this wallet's change address; a unique asset was
    /// named by the first coin seen (#3, the change), not the id that left
    /// (#5); an asset only foreign coins carried filled the cells with a
    /// zero.
    #[test]
    fn an_asset_row_takes_identity_quantity_direction_and_address_from_one_rule() {
        // A plain send of 100 GOLD: the fee is the RTM net.
        let send = row_of(
            -1_000,
            vec![
                view(true, 0, fungible(GOLD, 100 * COIN)),
                view(true, 100_000, None),
            ],
            vec![
                view(false, 0, fungible(GOLD, 100 * COIN)),
                view(true, 99_000, None),
            ],
        );
        assert_eq!(send.assets, vec![asset("GOLD", -100 * COIN)]);
        assert_eq!(direction_word(&send), "Sent");
        assert_eq!(send.address, Some(THEIRS.to_owned()), "the payee");
        // 60 GOLD out with 40 back as change, the fee paid by coins this
        // wallet does not hold: no RTM net, so the asset's sign leads.
        let neutral = row_of(
            0,
            vec![
                view(true, 0, fungible(GOLD, 100 * COIN)),
                view(false, 50_000, None),
            ],
            vec![
                view(true, 0, fungible(GOLD, 40 * COIN)),
                view(false, 0, fungible(GOLD, 60 * COIN)),
                view(false, 49_000, None),
            ],
        );
        assert_eq!(neutral.assets, vec![asset("GOLD", -60 * COIN)]);
        assert_eq!(direction_word(&neutral), "Sent");
        assert_eq!(
            neutral.address,
            Some(THEIRS.to_owned()),
            "the payee, not our change"
        );
        // A unique asset: ids 3-5 in, #5 out, 3-4 back as change.
        let badge = row_of(
            -1_000,
            vec![
                view(true, 0, unique(BADGE, 3, 3)),
                view(true, 100_000, None),
            ],
            vec![
                view(true, 0, unique(BADGE, 3, 2)),
                view(false, 0, unique(BADGE, 5, 1)),
                view(true, 99_000, None),
            ],
        );
        assert_eq!(badge.assets, vec![asset(&format!("{BADGE} #5"), -COIN)]);
        // Received ids name the ids that came in.
        let got = row_of(
            0,
            vec![view(false, 0, unique(BADGE, 10, 3))],
            vec![view(true, 0, unique(BADGE, 10, 3))],
        );
        assert_eq!(
            got.assets,
            vec![asset(&format!("{BADGE} #10-12"), 3 * COIN)]
        );
        assert_eq!(direction_word(&got), "Received");
        assert_eq!(got.address, Some(OURS.to_owned()), "our receiving address");
        // Assets only foreign coins carry are not this wallet's: no cells.
        let rtm_only = row_of(
            5_000,
            vec![view(false, 60_000, fungible(GOLD, COIN))],
            vec![
                view(false, 0, fungible(GOLD, COIN)),
                view(true, 5_000, None),
            ],
        );
        assert!(rtm_only.assets.is_empty(), "{:?}", rtm_only.assets);
        let cells = row_cells(&rtm_only, Some(100), &FixedZone::UTC);
        assert_eq!((cells[11].0.as_str(), cells[12].0.as_str()), ("", ""));
    }

    /// P6-X23 (delta a5 GPT F4): a transaction moving several assets shows
    /// each with a net in the same two cells, "; "-joined in the same order;
    /// the row keeps 13 cells, and the joined amounts are a guarded text
    /// cell (no single number).
    #[test]
    fn a_transaction_moving_two_assets_lists_both_in_the_same_cells() {
        let two = row_of(
            -1_000,
            vec![
                view(true, 0, fungible(GOLD, 100 * COIN)),
                view(true, 0, fungible(SILVER, 5 * COIN)),
                view(true, 100_000, None),
            ],
            vec![
                view(false, 0, fungible(GOLD, 100 * COIN)),
                view(false, 0, fungible(SILVER, 5 * COIN)),
                view(true, 99_000, None),
            ],
        );
        assert_eq!(
            two.assets,
            vec![asset("GOLD", -100 * COIN), asset(SILVER, -5 * COIN)]
        );
        let cells = row_cells(&two, Some(100), &FixedZone::UTC);
        assert_eq!(cells.len(), CSV_HEADER.len());
        let line: Vec<String> = cells.iter().map(|(v, t)| csv_cell(v, *t)).collect();
        assert_eq!(line[11], format!("GOLD; {SILVER}"));
        assert_eq!(line[12], "'-100.00000000; -5.00000000");
        // One asset keeps its plain number.
        let one = row_of(
            -1_000,
            vec![view(true, 0, fungible(GOLD, 100 * COIN))],
            vec![view(false, 0, fungible(GOLD, 100 * COIN))],
        );
        let line: Vec<String> = row_cells(&one, Some(100), &FixedZone::UTC)
            .iter()
            .map(|(v, t)| csv_cell(v, *t))
            .collect();
        assert_eq!(line[12], "-100.00000000");
    }

    /// P6-X23 (delta a5 GPT F3): a new file is placed without replacing
    /// anything at its path — a file that appeared there, or a link (even a
    /// dangling one, which `exists()` reports as absent) — while a path the
    /// dialog authorized is still replaced. Red (base: `exists()` then
    /// `rename`): the dangling link was replaced by the file.
    #[test]
    fn a_new_file_never_replaces_what_appears_at_its_path() {
        let dir = std::env::temp_dir().join(format!(
            "rl-export-place-{}-{}",
            std::process::id(),
            temp_name()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let dest = dir.join("theirs.csv");
        std::fs::write(&dest, b"theirs").expect("their file");
        let temp = dir.join("ours.tmp");
        std::fs::write(&temp, b"ours").expect("temp");
        assert_eq!(place(&temp, &dest, false), Err(ExportError::Exists));
        assert_eq!(std::fs::read(&dest).expect("read"), b"theirs", "kept");
        assert_eq!(place(&temp, &dest, true), Ok(()), "the dialog asked");
        assert_eq!(std::fs::read(&dest).expect("read"), b"ours");
        #[cfg(unix)]
        {
            let link = dir.join("link.csv");
            let target = dir.join("nowhere.csv");
            std::os::unix::fs::symlink(&target, &link).expect("link");
            assert!(!link.exists(), "a dangling link");
            assert_eq!(
                write_file_atomic(&link, false, b"x"),
                Err(ExportError::Exists)
            );
            let meta = std::fs::symlink_metadata(&link).expect("still there");
            assert!(meta.file_type().is_symlink(), "the link is kept");
            assert!(!target.exists(), "nothing written through it");
        }
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .expect("ls")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let expect: &[&str] = if cfg!(unix) {
            &["link.csv", "theirs.csv"]
        } else {
            &["theirs.csv"]
        };
        assert_eq!(names, expect, "no temporary file stays");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X84 (delta a1/a5 T7): on a file system without hard links a new
    /// file claims its name before the rename, so a file that appears at
    /// its path once the fallback starts is kept: `Exists`, its bytes as
    /// they were. With nothing there the file is placed and no claim stays
    /// behind; a rename that fails takes its claim away. Red (the X23
    /// fallback: check, then rename, the file appearing between): "theirs"
    /// is replaced and the call answers `Ok`.
    #[test]
    fn without_hard_links_a_file_that_appears_at_its_path_is_kept() {
        let dir = std::env::temp_dir().join(format!(
            "rl-export-nolinks-{}-{}",
            std::process::id(),
            temp_name()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let no_links = |_: &Path, _: &Path| -> std::io::Result<()> {
            Err(std::io::ErrorKind::Unsupported.into())
        };
        let temp = dir.join("ours.tmp");
        let dest = dir.join("theirs.csv");
        std::fs::write(&temp, b"ours").expect("temp");
        let raced = place_with(&temp, &dest, false, no_links, || {
            std::fs::write(&dest, b"theirs").expect("their file");
        });
        assert_eq!(raced, Err(ExportError::Exists));
        assert_eq!(std::fs::read(&dest).expect("read"), b"theirs", "kept");

        let free = dir.join("ours.csv");
        assert_eq!(place_with(&temp, &free, false, no_links, || {}), Ok(()));
        assert_eq!(std::fs::read(&free).expect("read"), b"ours");

        let lost = place_with(
            &dir.join("gone.tmp"),
            &dir.join("x.csv"),
            false,
            no_links,
            || {},
        );
        assert!(matches!(lost, Err(ExportError::Write(_))), "{lost:?}");
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .expect("ls")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["ours.csv", "theirs.csv"],
            "no claim or temporary file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-X23 (delta a5 GPT F7): "Today" is today's last second in the
    /// zone, for the range and the name alike; Export waits for the count
    /// (the name's default From is the first row it finds).
    #[test]
    fn today_ends_the_default_range_and_the_name_alike() {
        let today = Ymd::new(2026, 11, 24);
        let mut vm = ExportVm {
            open: true,
            first_ts: Some(1_795_478_400 - 30 * DAY_SECS),
            ..ExportVm::default()
        };
        let r = vm.ts_range(&EST, today);
        assert_eq!(r.from, None);
        assert_eq!(EST.local_text(r.to.unwrap_or(0)), "2026-11-24 23:59:59 EST");
        assert!(r.contains(EST.day_end(today)));
        assert!(!r.contains(EST.day_end(today) + 1), "tomorrow is out");
        assert_eq!(
            vm.suggested_name(&EST, today),
            "raptor-lite-transactions-2026-10-24-to-2026-11-24.csv"
        );
        for c in [Count::Idle, Count::Counting, Count::Failed, Count::Done(0)] {
            vm.count = c;
            assert!(!vm.export_enabled(true), "{c:?}");
        }
        vm.count = Count::Done(2);
        assert!(vm.export_enabled(true));
    }

    // ---- P6-V46b: the tzdb zone ----

    /// A POSIX rule zone (no tzdb needed: the test holds on any machine).
    fn posix(rule: &str) -> TzdbZone {
        TzdbZone(format::TimeZone::posix(rule).expect("a POSIX rule"))
    }

    /// The day after `d`.
    fn next(d: Ymd) -> Ymd {
        Ymd::from_unix_secs(d.unix_start() + DAY_SECS)
    }

    /// P6-V46b: New York's rule (EST5EDT since 2007) gives each day its own
    /// bounds — 24 hours in January, 23 on the spring change (Mar 8, 2026),
    /// 25 on the fall change (Nov 1, 2026) — and each instant its own
    /// offset and label in `date_local` (24-hour). Red before P6-V46b: no
    /// tzdb zone; a fixed-length day (`day_start + 86 399`) fails the
    /// change days.
    #[test]
    fn a_tzdb_zone_gives_each_day_its_own_bounds_and_each_instant_its_label() {
        let ny = posix("EST5EDT,M3.2.0,M11.1.0");
        let jan5 = Ymd::new(2026, 1, 5);
        assert_eq!(ny.day_start(jan5), jan5.unix_start() + 5 * 3600);
        assert_eq!(ny.day_end(jan5), next(jan5).unix_start() + 5 * 3600 - 1);
        let spring = Ymd::new(2026, 3, 8);
        assert_eq!(ny.day_start(spring), spring.unix_start() + 5 * 3600);
        assert_eq!(
            ny.day_end(spring) + 1 - ny.day_start(spring),
            23 * 3600,
            "the spring day has 23 hours"
        );
        let fall = Ymd::new(2026, 11, 1);
        assert_eq!(ny.day_start(fall), fall.unix_start() + 4 * 3600);
        assert_eq!(
            ny.day_end(fall) + 1 - ny.day_start(fall),
            25 * 3600,
            "the fall day has 25 hours"
        );
        assert_eq!(ny.local_text(SPRING_2026 - 1), "2026-03-08 01:59:59 EST");
        assert_eq!(ny.local_text(SPRING_2026), "2026-03-08 03:00:00 EDT");
        // 2026-01-06 02:00 UTC is still Jan 5 in New York.
        let late = Ymd::new(2026, 1, 6).unix_start() + 2 * 3600;
        assert_eq!(ny.local_day(late), jan5);
        assert_eq!(ny.local_text(late), "2026-01-05 21:00:00 EST");
    }

    /// P6-V46b: in every zone, a day's From bound is its first local second
    /// and its To bound its last — including a zone whose clocks skip
    /// midnight (spring) and one whose clocks repeat the hour before it
    /// (fall), and a half-hour offset.
    #[test]
    fn day_bounds_are_the_first_and_last_local_second_in_every_zone() {
        let zones = [
            posix("EST5EDT,M3.2.0,M11.1.0"),
            // Spring: 00:00 XST → 01:00 XDT (no midnight on Mar 8, 2026).
            posix("XST5XDT,M3.2.0/0,M11.1.0/1"),
            // Fall: 00:00 XDT → 23:00 XST (Oct 31 repeats its last hour).
            posix("XST5XDT,M3.2.0,M11.1.0/0"),
            posix("<+0530>-5:30"),
            posix("<+14>-14"),
        ];
        let days = [
            Ymd::new(2026, 1, 5),
            Ymd::new(2026, 3, 7),
            Ymd::new(2026, 3, 8),
            Ymd::new(2026, 10, 31),
            Ymd::new(2026, 11, 1),
            Ymd::new(2026, 12, 31),
        ];
        for (i, z) in zones.iter().enumerate() {
            for d in days {
                let (s, e) = (z.day_start(d), z.day_end(d));
                assert_eq!(
                    z.local_day(s),
                    d,
                    "zone {i} {d:?}: the From bound is on the day"
                );
                assert_ne!(
                    z.local_day(s - 1),
                    d,
                    "zone {i} {d:?}: a second earlier is not"
                );
                assert_eq!(
                    z.local_day(e),
                    d,
                    "zone {i} {d:?}: the To bound is on the day"
                );
                assert_eq!(
                    z.local_day(e + 1),
                    next(d),
                    "zone {i} {d:?}: a second later is the next"
                );
            }
        }
        let gap = &zones[1];
        let mar8 = Ymd::new(2026, 3, 8);
        assert_eq!(
            gap.local_text(gap.day_start(mar8)),
            "2026-03-08 01:00:00 XDT",
            "a day without a midnight starts after the gap"
        );
    }

    /// P6-V46b: the zone line names the zone as Settings → Time's drop-down
    /// does; a fixed zone (the tests') says its label and offset.
    #[test]
    fn the_zone_line_names_the_zone_as_the_settings_drop_down_does() {
        let phoenix = format::zone_by_id("America/Phoenix").expect("tzdb");
        assert_eq!(
            TzdbZone(phoenix.clone()).describe(SPRING_2026),
            format::describe_zone(&phoenix, SPRING_2026)
        );
        assert_eq!(
            TzdbZone(phoenix).describe(SPRING_2026),
            "America/Phoenix (MST, UTC-7)"
        );
        assert_eq!(EST.describe(0), "EST (UTC-5)");
        assert_eq!(IST.describe(0), "IST (UTC+5:30)");
        assert_eq!(FixedZone::UTC.describe(0), "UTC");
    }
}
