//! Settings > Time (P6-V44, the owner, 11-24): the hour format (12-hour am/pm
//! by default, or 24-hour) and the "Manually adjust time zone" switch with
//! its zone drop-down.
//!
//! The state lives here; the settings VM owns it (`SettingsVm::time`) and
//! hands it the loaded `gui.toml` for each save, the "Show peers on Home"
//! pattern (P6-V15): a change persists at once, the in-memory value moves
//! only on a successful write, and nothing restarts. Every change is pushed
//! to [`format::set_time_settings`], the one effective zone and hour format
//! every time text reads ([`format::time_settings`]).
//!
//! The drop-down lists every tzdb zone ([`format::zone_ids`], sorted by
//! ID), each with its abbreviation and offset now; the search line filters
//! it. While the switch is off the drop-down is disabled and shows the
//! detected zone; turning it on with no zone saved preselects the detected
//! one, and turning it off keeps the saved zone (but stops using it).
//!
//! No time crate here: zones are IANA IDs, and [`mod@format`]'s functions
//! (P6-V30d) look them up, describe them and hold the effective one.

use std::cell::Cell;

use crate::config::{GuiConfig, TimeFormat};
use crate::vm::format::{self, TimeZone};
use crate::vm::settings::SettingsSaveError;

/// The zone a fresh manual switch falls back to when the detected zone has
/// no tzdb name (an unreadable or POSIX-rule system zone).
const FALLBACK_ZONE: &str = "UTC";

/// One drop-down row: the zone's IANA ID and its line.
#[derive(Clone, Debug)]
struct ZoneRow {
    name: String,
    label: String,
}

/// The Time section's state.
#[derive(Debug)]
pub struct TimeSettingsVm {
    format: TimeFormat,
    manual: bool,
    /// The saved manual zone (kept while the switch is off).
    zone: Option<String>,
    /// The search line's text.
    search: String,
    /// Every zone with its line (built when the switch turns on — the
    /// drop-down is disabled before that, so a default start pays nothing).
    rows: Vec<ZoneRow>,
    /// Indexes into `rows` that match `search`, in name order.
    filtered: Vec<usize>,
    /// Bumped whenever `filtered` or the lines change; the global's list is
    /// rewritten only when it moved (`pushed`).
    generation: u64,
    pushed: Cell<Option<u64>>,
}

impl Default for TimeSettingsVm {
    fn default() -> Self {
        Self {
            format: TimeFormat::H12,
            manual: false,
            zone: None,
            search: String::new(),
            rows: Vec::new(),
            filtered: Vec::new(),
            generation: 0,
            pushed: Cell::new(None),
        }
    }
}

/// `text` folded for the search: lower case, `_` as a space (so "new york"
/// finds "America/New_York").
fn fold(text: &str) -> String {
    text.trim().to_lowercase().replace('_', " ")
}

impl TimeSettingsVm {
    /// The defaults: 12-hour, the detected zone.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed from the loaded `gui.toml` and push the effective settings.
    pub fn apply_gui_config(&mut self, cfg: &GuiConfig, now: i64) {
        self.format = cfg.time_format;
        self.manual = cfg.time_zone_manual;
        self.zone = cfg.time_zone.clone();
        self.search.clear();
        if self.manual {
            self.build_rows(now);
        }
        self.push();
    }

    /// The hour format.
    #[must_use]
    pub fn format(&self) -> TimeFormat {
        self.format
    }

    /// The switch.
    #[must_use]
    pub fn manual(&self) -> bool {
        self.manual
    }

    /// The saved manual zone (`None`: none picked yet).
    #[must_use]
    pub fn zone(&self) -> Option<&str> {
        self.zone.as_deref()
    }

    /// The manual zone in use: the saved one while the switch is on.
    fn manual_zone(&self) -> Option<TimeZone> {
        if self.manual {
            self.zone.as_deref().and_then(format::zone_by_id)
        } else {
            None
        }
    }

    /// Hand the effective settings to every time text.
    fn push(&self) {
        format::set_time_settings(self.format.is_24h(), self.manual_zone());
    }

    /// Persist `edit` to `gui.toml`: the change is made on the loaded
    /// config and saved; a failed write puts the config back and returns
    /// the error (the screen toasts it; the control reverts on the sync).
    fn persist(
        gui: Option<&mut GuiConfig>,
        edit: impl FnOnce(&mut GuiConfig),
    ) -> Result<GuiConfig, SettingsSaveError> {
        let Some(gui) = gui else {
            return Err(SettingsSaveError::Invalid("no gui.toml loaded".to_owned()));
        };
        let prev = gui.clone();
        edit(gui);
        if let Err(e) = gui.save() {
            *gui = prev;
            return Err(e.into());
        }
        Ok(gui.clone())
    }

    /// A Time format chip (12-hour / 24-hour).
    pub fn set_format(
        &mut self,
        gui: Option<&mut GuiConfig>,
        format: TimeFormat,
    ) -> Result<(), SettingsSaveError> {
        let saved = Self::persist(gui, |g| g.time_format = format)?;
        self.format = saved.time_format;
        self.push();
        Ok(())
    }

    /// The "Manually adjust time zone" switch. On with no zone saved yet
    /// preselects the detected zone (UTC when the machine's has no tzdb
    /// name); off keeps the saved zone but stops using it.
    pub fn set_manual(
        &mut self,
        gui: Option<&mut GuiConfig>,
        on: bool,
        now: i64,
    ) -> Result<(), SettingsSaveError> {
        let saved = Self::persist(gui, |g| {
            g.time_zone_manual = on;
            if on && g.time_zone.is_none() {
                g.time_zone = Some(
                    format::zone_name(&format::detected_zone())
                        .and_then(|id| format::canonical_zone_id(&id))
                        .unwrap_or_else(|| FALLBACK_ZONE.to_owned()),
                );
            }
        })?;
        self.manual = saved.time_zone_manual;
        self.zone = saved.time_zone;
        self.search.clear();
        if self.manual {
            self.build_rows(now);
        }
        self.push();
        Ok(())
    }

    /// A row picked in the drop-down (`index` into the filtered list). Only
    /// while the switch is on (the drop-down is disabled otherwise); an
    /// index past the list is ignored.
    pub fn pick(
        &mut self,
        gui: Option<&mut GuiConfig>,
        index: i32,
    ) -> Result<(), SettingsSaveError> {
        let row = usize::try_from(index)
            .ok()
            .and_then(|i| self.filtered.get(i))
            .and_then(|&r| self.rows.get(r));
        let (Some(row), true) = (row, self.manual) else {
            return Ok(());
        };
        let name = row.name.clone();
        let saved = Self::persist(gui, |g| g.time_zone = Some(name))?;
        self.zone = saved.time_zone;
        // A pick closes the list: the next open shows every zone again.
        self.set_search("");
        self.push();
        Ok(())
    }

    /// The search line edited: filter the list.
    pub fn set_search(&mut self, text: &str) {
        if self.search == text {
            return;
        }
        text.clone_into(&mut self.search);
        self.refilter();
    }

    /// The search line's text.
    #[must_use]
    pub fn search(&self) -> &str {
        &self.search
    }

    fn build_rows(&mut self, now: i64) {
        self.rows = format::zone_ids()
            .into_iter()
            .filter_map(|id| {
                let label = format::describe_zone(&format::zone_by_id(&id)?, now);
                Some(ZoneRow { name: id, label })
            })
            .collect();
        self.refilter();
    }

    fn refilter(&mut self) {
        let q = fold(&self.search);
        self.filtered = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| q.is_empty() || fold(&r.label).contains(&q))
            .map(|(i, _)| i)
            .collect();
        self.generation = self.generation.wrapping_add(1);
    }

    /// The drop-down's lines (filtered; empty while the switch is off).
    #[must_use]
    pub fn options(&self) -> Vec<String> {
        if !self.manual {
            return Vec::new();
        }
        self.filtered
            .iter()
            .filter_map(|&i| self.rows.get(i))
            .map(|r| r.label.clone())
            .collect()
    }

    /// The saved zone's row in [`Self::options`], -1 when it is filtered
    /// out (or the switch is off).
    #[must_use]
    pub fn current_index(&self) -> i32 {
        let Some(zone) = self.zone.as_deref().filter(|_| self.manual) else {
            return -1;
        };
        self.filtered
            .iter()
            .position(|&i| self.rows.get(i).is_some_and(|r| r.name == zone))
            .and_then(|p| i32::try_from(p).ok())
            .unwrap_or(-1)
    }

    /// The drop-down button's text at `now`: the manual zone while the
    /// switch is on, else the detected zone
    /// (`"America/New_York (EST, UTC-5)"`).
    #[must_use]
    pub fn button_text(&self, now: i64) -> String {
        let zone = self.manual_zone().unwrap_or_else(format::detected_zone);
        format::describe_zone(&zone, now)
    }

    /// Whether the global's list must be rewritten (it moved since the last
    /// write); marks it written.
    pub(crate) fn take_options_dirty(&self) -> bool {
        // u64::MAX stands for "off" (the empty list).
        let generation = if self.manual {
            self.generation
        } else {
            u64::MAX
        };
        if self.pushed.get() == Some(generation) {
            return false;
        }
        self.pushed.set(Some(generation));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOV: i64 = 1_795_478_400; // Nov 24, 2026

    /// The search folds case and `_`; the saved zone's row is marked; the
    /// list is rewritten only when it moved. Pure state, no save and no
    /// push: the lib tests run in parallel and the effective settings are
    /// process-wide, so the picks and saves are the UI tests' (serial).
    #[test]
    fn the_search_filters_the_zone_list() {
        let mut vm = TimeSettingsVm::new();
        vm.manual = true;
        vm.zone = Some("America/New_York".to_owned());
        vm.build_rows(NOV);
        assert!(vm.options().len() > 400);
        assert!(vm.take_options_dirty());
        assert!(!vm.take_options_dirty(), "unchanged: no rewrite");
        vm.set_search("new york");
        assert!(vm.take_options_dirty());
        assert_eq!(vm.options(), ["America/New_York (EST, UTC-5)"]);
        assert_eq!(vm.current_index(), 0);
        vm.set_search("  TOKYO ");
        assert_eq!(vm.options(), ["Asia/Tokyo (JST, UTC+9)"]);
        assert_eq!(vm.current_index(), -1, "the saved zone is filtered out");
        vm.set_search("no such zone");
        assert!(vm.options().is_empty());
        vm.set_search("");
        assert!(vm.options().len() > 400, "the list is whole again");
    }

    /// Off: no list, no current row, picks ignored (before any save).
    #[test]
    fn the_switch_off_has_no_list() {
        let mut vm = TimeSettingsVm::new();
        vm.zone = Some("Asia/Tokyo".to_owned());
        vm.build_rows(NOV);
        assert!(vm.options().is_empty());
        assert_eq!(vm.current_index(), -1);
        vm.pick(None, 0).expect("ignored");
        assert_eq!(vm.zone(), Some("Asia/Tokyo"));
    }
}
