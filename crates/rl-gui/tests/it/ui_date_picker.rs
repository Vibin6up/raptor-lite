//! P6-V45 (the owner, 11-24): the kit's rolling date picker, `KitDatePicker`
//! (`ui/components/date-picker.slint`), on its test host `DatePickerHost` — a
//! page at the minimum window (480x360) with the page padding.
//!
//! Real input only (finding 010): mouse-wheel events and pointer presses,
//! moves and releases through the window, clicks on the wheels, keys into the
//! focused wheel, and the wheels' accessible actions (the screen reader's
//! path). The date is read back through the host's mirrors; only the two
//! VM-write tests set the date, the way the app does (P6-V45-R: a VM write is
//! clamped and never fires `changed`). The test sets "today" through the host's
//! `today-*`, which alias the `KitToday` global the VM writes (the picker's
//! default upper bound).
//!
//! Time is mocked: `settle` steps past the picker's settle wait (no move for
//! `Theme.m-normal`, polled every `Theme.m-fast`) and the 200 ms snap.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::support::input::{click, press_key};
use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_gui::vm::date_pick::{GENESIS_DAY, Ymd};
use rl_gui::{DatePickerHost, KitToday};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize};
use std::time::Duration;

/// One wheel row (`Theme.s6`).
const ROW: f32 = 32.0;
/// The page padding (`Theme.s4`).
const PAD: f32 = 16.0;

/// The host at 480x360 with `KitToday` = `today`, shown and at rest.
fn host(today: Ymd) -> DatePickerHost {
    init_no_event_loop();
    let h = DatePickerHost::new().expect("new");
    h.window().set_size(LogicalSize::new(480.0, 360.0));
    // The host's `today-*` alias the `KitToday` global (the VM's write).
    h.set_today_year(today.year);
    h.set_today_month(today.month);
    h.set_today_day(today.day);
    assert_eq!(
        h.global::<KitToday>().get_day(),
        today.day,
        "today-* alias KitToday"
    );
    h.show().expect("show");
    settle();
    h
}

/// Let the picker come to rest: past the settle wait and the snap.
fn settle() {
    for _ in 0..8 {
        mock_elapsed_time(Duration::from_millis(100));
    }
}

fn date(h: &DatePickerHost) -> (i32, i32, i32) {
    (h.get_year(), h.get_month(), h.get_day())
}

/// The wheel named `label` (role spinbox).
fn wheel(h: &DatePickerHost, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(h, label)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Spinbox))
        .unwrap_or_else(|| panic!("no spinbox named {label:?}"))
}

/// The centre of a wheel (its selection band).
fn centre(el: &ElementHandle) -> (f32, f32) {
    let p = el.absolute_position();
    let s = el.size();
    (p.x + s.width / 2.0, p.y + s.height / 2.0)
}

/// One mouse-wheel event over the wheel `label` (negative `dy` = scroll down).
fn scroll(h: &DatePickerHost, label: &str, dy: f32) {
    let (x, y) = centre(&wheel(h, label));
    let position = LogicalPosition::new(x, y);
    h.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    h.window().dispatch_event(WindowEvent::PointerScrolled {
        position,
        delta_x: 0.0,
        delta_y: dy,
    });
}

/// A pointer click at a window point (a row of a wheel is not an element).
fn click_at(h: &DatePickerHost, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    h.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    h.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    h.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
}

/// Press at the centre of the wheel `label`, then one pointer move per `steps`
/// entry (px, negative = up) `frame_ms` apart; returns where the pointer is.
fn press_and_move(h: &DatePickerHost, label: &str, steps: &[f32], frame_ms: u64) -> (f32, f32) {
    let (x, mut y) = centre(&wheel(h, label));
    h.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
    h.window().dispatch_event(WindowEvent::PointerPressed {
        position: LogicalPosition::new(x, y),
        button: PointerEventButton::Left,
    });
    for dy in steps {
        mock_elapsed_time(Duration::from_millis(frame_ms));
        y += dy;
        h.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y),
        });
    }
    (x, y)
}

fn release_at(h: &DatePickerHost, (x, y): (f32, f32)) {
    h.window().dispatch_event(WindowEvent::PointerReleased {
        position: LogicalPosition::new(x, y),
        button: PointerEventButton::Left,
    });
}

/// A drag released at once (at speed: a flick when the moves were fast).
fn drag(h: &DatePickerHost, label: &str, steps: &[f32], frame_ms: u64) {
    let at = press_and_move(h, label, steps, frame_ms);
    release_at(h, at);
}

/// Mouse wheel, click, drag and flick each move the wheels by whole rows and
/// come to rest ON a row; `changed` fires once per settled change — not per
/// notch of a spin, not during a drag, and once for a whole flick.
#[test]
fn date_picker_wheel_click_drag_and_flick_settle_on_rows_and_fire_changed_once() {
    let h = host(Ymd::new(2026, 11, 24));
    assert_eq!(date(&h), (2021, 2, 26), "the default: the genesis day");

    // Mouse wheel: a notch down = the next row, a notch up = back.
    scroll(&h, "Month", -60.0);
    assert_eq!(h.get_month(), 3, "a notch down moves one row");
    assert_eq!(h.get_changed_count(), 0, "changed waits until it settles");
    settle();
    assert_eq!(h.get_changed_count(), 1);
    assert_eq!(h.get_month_pos(), 2.0, "at rest on the March row");
    scroll(&h, "Month", 60.0);
    settle();
    assert_eq!(h.get_month(), 2, "a notch up moves back one row");
    assert_eq!(h.get_changed_count(), 2);

    // A quick spin of three notches: three rows, ONE changed once it rests.
    for _ in 0..3 {
        scroll(&h, "Month", -60.0);
        mock_elapsed_time(Duration::from_millis(30));
    }
    assert_eq!(h.get_month(), 5);
    settle();
    assert_eq!(h.get_changed_count(), 3, "one changed for the whole spin");
    assert_eq!(h.get_month_pos(), 4.0);

    // A click on the row under the band (Year) selects it.
    let (yx, yy) = centre(&wheel(&h, "Year"));
    click_at(&h, yx, yy + ROW);
    settle();
    assert_eq!(h.get_year(), 2022, "the clicked row");
    assert_eq!(h.get_year_pos(), 1.0);
    assert_eq!(h.get_changed_count(), 4);

    // A slow drag down by two rows (a pause before the release: no glide)
    // brings the earlier days in: 26 → 24. Nothing changes during the drag.
    let at = press_and_move(&h, "Day", &[16.0, 16.0, 16.0, 16.0], 16);
    mock_elapsed_time(Duration::from_millis(200));
    assert_eq!(h.get_day(), 26, "the date waits for the release");
    assert_eq!(
        h.get_day_pos(),
        23.0,
        "the wheel follows the pointer: two rows"
    );
    release_at(&h, at);
    settle();
    assert_eq!(h.get_day(), 24, "dragged two rows");
    assert_eq!(h.get_day_pos(), 23.0, "snapped on the row");
    assert_eq!(h.get_changed_count(), 5);

    // A flick: one row dragged up at 0.5 px/ms, released at speed — the wheel
    // glides on past the dragged row, snaps ON a row, and fires changed ONCE.
    drag(&h, "Day", &[-8.0, -8.0, -8.0, -8.0], 16);
    assert_eq!(h.get_changed_count(), 5, "no changed while it glides");
    mock_elapsed_time(Duration::from_millis(50));
    let rolling = h.get_day_pos();
    assert!(
        rolling > 23.0 && rolling < (h.get_day() - 1) as f32,
        "mid-glide the wheel is between rows: {rolling} (target day {})",
        h.get_day()
    );
    settle();
    let day = h.get_day();
    assert!(
        day > 25,
        "the flick glides past the one row dragged: day {day}"
    );
    assert!(day < 31, "and stops before the end of May: day {day}");
    assert_eq!(h.get_day_pos(), (day - 1) as f32, "at rest ON a row");
    assert_eq!(h.get_changed_count(), 6, "one changed for the whole flick");
    settle();
    assert_eq!(h.get_changed_count(), 6, "and no more after it");
}

/// Feb 2024 has 29 days and Feb 2025 has 28; Jan 31 → Feb clamps to the
/// month's last day; the day wheel's rows follow the month.
#[test]
fn date_picker_days_follow_the_month_and_leap_years() {
    let h = host(Ymd::new(2026, 11, 24));
    let (month, day, year) = (wheel(&h, "Month"), wheel(&h, "Day"), wheel(&h, "Year"));

    // Year: three rows down → 2024 (Feb 26 stays).
    click(&h, &year);
    for _ in 0..3 {
        press_key(&h, Key::DownArrow);
    }
    assert_eq!(date(&h), (2024, 2, 26));
    assert_eq!(h.get_day_count(), 29, "Feb 2024 has 29 day rows");
    assert_eq!(wheel(&h, "Day").accessible_value_maximum(), Some(29.0));
    click(&h, &day);
    press_key(&h, Key::End);
    assert_eq!(h.get_day(), 29, "End: the last day of Feb 2024");

    // Jan 31 2024.
    click(&h, &month);
    press_key(&h, Key::UpArrow);
    assert_eq!(h.get_day_count(), 31, "January has 31 day rows");
    click(&h, &day);
    press_key(&h, Key::End);
    assert_eq!(date(&h), (2024, 1, 31));

    // Jan 31 → Feb: the day clamps to Feb 29 (leap year).
    click(&h, &month);
    press_key(&h, Key::DownArrow);
    assert_eq!(
        date(&h),
        (2024, 2, 29),
        "Jan 31 → Feb 2024 clamps to the 29th"
    );
    assert_eq!(h.get_day_count(), 29);

    // 2025: Feb 29 does not exist → the 28th; 28 rows.
    click(&h, &year);
    press_key(&h, Key::DownArrow);
    assert_eq!(date(&h), (2025, 2, 28), "Feb 2025 has no 29th");
    assert_eq!(h.get_day_count(), 28, "Feb 2025 has 28 day rows");
    assert_eq!(wheel(&h, "Day").accessible_value_maximum(), Some(28.0));

    // Jan 31 2025 → Feb clamps to the 28th.
    click(&h, &month);
    press_key(&h, Key::UpArrow);
    click(&h, &day);
    press_key(&h, Key::End);
    assert_eq!(date(&h), (2025, 1, 31));
    click(&h, &month);
    press_key(&h, Key::DownArrow);
    assert_eq!(
        date(&h),
        (2025, 2, 28),
        "Jan 31 → Feb 2025 clamps to the 28th"
    );
    settle();
    assert_eq!(h.get_day_pos(), 27.0, "the day wheel rests on the 28th");
}

/// The bounds: the default lower bound is the genesis day (2021-02-26) and the
/// upper bound is today (`KitToday`, the VM's write). No row outside them can
/// be selected — by key, wheel, click or flick — and the keyboard stops there.
#[test]
fn date_picker_bounds_stop_every_input_at_genesis_and_today() {
    let h = host(Ymd::new(2025, 6, 15));
    let (month, day, year) = (wheel(&h, "Month"), wheel(&h, "Day"), wheel(&h, "Year"));
    assert_eq!(
        date(&h),
        (GENESIS_DAY.year, GENESIS_DAY.month, GENESIS_DAY.day)
    );
    // The default minimum is date_pick::GENESIS_DAY.
    assert_eq!(day.accessible_value_minimum(), Some(GENESIS_DAY.day as f32));
    assert_eq!(
        month.accessible_value_minimum(),
        Some(GENESIS_DAY.month as f32)
    );
    assert_eq!(
        year.accessible_value_minimum(),
        Some(GENESIS_DAY.year as f32)
    );
    assert_eq!(
        year.accessible_value_maximum(),
        Some(2025.0),
        "today's year"
    );

    // Before genesis: the keys stop at the 26th…
    click(&h, &day);
    for k in [Key::UpArrow, Key::PageUp, Key::Home] {
        press_key(&h, k);
        assert_eq!(h.get_day(), 26, "the keys stop at Feb 26 2021");
    }
    // …the mouse wheel and a click on the (muted) 25th row too…
    scroll(&h, "Day", 60.0);
    let (dx, dy) = centre(&day);
    click_at(&h, dx, dy - ROW);
    assert_eq!(h.get_day(), 26, "the 25th is not selectable");
    // …and January 2021 (before genesis): by key and by a hard flick down.
    click(&h, &month);
    press_key(&h, Key::UpArrow);
    assert_eq!(h.get_month(), 2, "January 2021 is not selectable");
    drag(&h, "Month", &[40.0, 40.0, 40.0], 8);
    settle();
    assert_eq!(date(&h), (2021, 2, 26), "a flick stops at the bound");
    assert_eq!(h.get_month_pos(), 1.0, "and snaps back onto February");

    // After today (2025-06-15): the year stops at 2025…
    click(&h, &year);
    press_key(&h, Key::End);
    assert_eq!(date(&h), (2025, 2, 26));
    press_key(&h, Key::DownArrow);
    assert_eq!(h.get_year(), 2025, "no year after today's");
    // …the month at June (the day clamps to the 15th)…
    click(&h, &month);
    press_key(&h, Key::End);
    assert_eq!(
        date(&h),
        (2025, 6, 15),
        "End: June, the 26th clamps to today"
    );
    assert_eq!(wheel(&h, "Month").accessible_value_maximum(), Some(6.0));
    for k in [Key::DownArrow, Key::PageDown, Key::End] {
        press_key(&h, k);
        assert_eq!(h.get_month(), 6, "the keys stop at June 2025");
    }
    // …and the day at the 15th: keys, wheel, a click on the 16th, a flick up.
    click(&h, &day);
    for k in [Key::DownArrow, Key::PageDown, Key::End] {
        press_key(&h, k);
        assert_eq!(h.get_day(), 15, "the keys stop at June 15");
    }
    scroll(&h, "Day", -60.0);
    let (dx, dy) = centre(&wheel(&h, "Day"));
    click_at(&h, dx, dy + ROW);
    assert_eq!(h.get_day(), 15, "the 16th is not selectable");
    drag(&h, "Day", &[-40.0, -40.0, -40.0], 8);
    settle();
    assert_eq!(date(&h), (2025, 6, 15), "a flick stops at today");
    assert_eq!(h.get_day_pos(), 14.0, "and snaps back onto the 15th");

    // A year inside the bounds offers every month again.
    click(&h, &year);
    press_key(&h, Key::UpArrow);
    assert_eq!(date(&h), (2024, 6, 15));
    assert_eq!(wheel(&h, "Month").accessible_value_maximum(), Some(12.0));
    assert_eq!(wheel(&h, "Month").accessible_value_minimum(), Some(1.0));
}

/// Each wheel is a spinbox named "Month", "Day" or "Year" with its value as
/// the accessible value; the increment / decrement actions move one row and
/// stop at the bounds. Tab moves between the wheels; the focus ring shows for
/// keyboard focus only.
#[test]
fn date_picker_accessible_names_values_increment_and_tab() {
    let h = host(Ymd::new(2026, 11, 24));
    for (label, value) in [("Month", "February"), ("Day", "26"), ("Year", "2021")] {
        let w = wheel(&h, label);
        assert_eq!(w.accessible_label().as_deref(), Some(label));
        assert_eq!(w.accessible_value().as_deref(), Some(value), "{label}");
    }

    let month = wheel(&h, "Month");
    month.invoke_accessible_increment_action();
    assert_eq!(month.accessible_value().as_deref(), Some("March"));
    assert_eq!(h.get_month(), 3);
    month.invoke_accessible_decrement_action();
    month.invoke_accessible_decrement_action();
    assert_eq!(
        month.accessible_value().as_deref(),
        Some("February"),
        "decrement stops at the genesis month"
    );
    let year = wheel(&h, "Year");
    assert_eq!(year.accessible_value_maximum(), Some(2026.0));
    year.invoke_accessible_increment_action();
    assert_eq!(year.accessible_value().as_deref(), Some("2022"));
    let day = wheel(&h, "Day");
    day.invoke_accessible_increment_action();
    assert_eq!(day.accessible_value().as_deref(), Some("27"));
    assert_eq!(date(&h), (2022, 2, 27));
    settle();
    assert_eq!(h.get_changed_count(), 1, "one settled change");

    // Tab: Month → Day → Year → out of the picker; the ring follows.
    assert_eq!(h.get_focused_wheel(), 0);
    for expect in [1, 2, 3] {
        press_key(&h, Key::Tab);
        assert_eq!(h.get_focused_wheel(), expect, "Tab reaches wheel {expect}");
        assert!(h.get_ring_shown(), "keyboard focus draws the ring");
    }
    press_key(&h, Key::Tab);
    assert_eq!(h.get_focused_wheel(), 0, "Tab leaves the picker");
    assert!(!h.get_ring_shown());

    // A pointer click focuses without a ring; a key brings it back.
    click(&h, &wheel(&h, "Month"));
    assert_eq!(h.get_focused_wheel(), 1);
    assert!(!h.get_ring_shown(), "a pointer click draws no ring");
    press_key(&h, Key::DownArrow);
    assert!(h.get_ring_shown(), "a key on the wheel shows the ring");
    assert_eq!(h.get_month(), 3);
}

/// At the minimum window (480x360) the three wheels sit side by side inside
/// the page padding, at full height, and the page goes on below them.
#[test]
fn date_picker_fits_at_480x360() {
    let h = host(Ymd::new(2026, 11, 24));
    let size = h.window().size().to_logical(h.window().scale_factor());
    assert_eq!((size.width, size.height), (480.0, 360.0));
    let mut right_of_last = PAD;
    for label in ["Month", "Day", "Year"] {
        let w = wheel(&h, label);
        let p = w.absolute_position();
        let s = w.size();
        assert!(s.width >= 48.0, "{label} is {}px wide", s.width);
        assert_eq!(s.height, 5.0 * ROW, "{label}: five rows tall");
        assert!(
            p.x >= right_of_last,
            "{label} starts after the one before it"
        );
        assert!(
            p.x + s.width <= size.width - PAD,
            "{label} ends inside the page padding: {} > {}",
            p.x + s.width,
            size.width - PAD
        );
        assert!(
            p.y >= PAD && p.y + s.height <= size.height,
            "{label} fits the height"
        );
        right_of_last = p.x + s.width;
    }
    let export = ElementHandle::find_by_accessible_label(&h, "Export")
        .next()
        .expect("the button after the picker");
    crate::support::input::assert_actionable(&h, &export);
}

/// A VM write (the app setting the date) is clamped into the bounds exactly as
/// `Ymd::clamp_to` does, the wheels follow it, and it never fires `changed`
/// (P6-V45-R; the reviewer's 14 dates, bad months and days included).
#[test]
fn date_picker_vm_writes_clamp_like_rust_and_never_fire_changed() {
    let today = Ymd::new(2026, 11, 24);
    let h = host(today);
    let samples = [
        Ymd::new(2020, 6, 1),
        Ymd::new(2020, 1, 15),
        Ymd::new(2021, 1, 31),
        Ymd::new(2021, 2, 3),
        Ymd::new(2024, 2, 31),
        Ymd::new(2025, 2, 29),
        Ymd::new(2025, 4, 31),
        Ymd::new(2023, 7, 14),
        Ymd::new(2026, 12, 5),
        Ymd::new(2026, 11, 30),
        Ymd::new(2027, 1, 1),
        Ymd::new(2027, 12, 31),
        Ymd::new(2024, 13, 0),
        Ymd::new(2022, 0, 40),
    ];
    for s in samples {
        h.set_year(s.year);
        h.set_month(s.month);
        h.set_day(s.day);
        settle();
        let want = s.clamp_to(GENESIS_DAY, today);
        assert_eq!(date(&h), (want.year, want.month, want.day), "write {s:?}");
        assert_eq!(h.get_day_pos(), (want.day - 1) as f32, "day wheel {s:?}");
        assert_eq!(
            h.get_month_pos(),
            (want.month - 1) as f32,
            "month wheel {s:?}"
        );
    }
    assert_eq!(h.get_changed_count(), 0, "a VM write never fires changed");
}

/// "Today" moving back (the VM's midnight roll, or a clock fix) clamps a picked
/// date silently: no `changed`, and the keys then stop at the new today.
#[test]
fn date_picker_today_moving_back_clamps_silently() {
    let h = host(Ymd::new(2026, 11, 24));
    for label in ["Year", "Month", "Day"] {
        click(&h, &wheel(&h, label));
        press_key(&h, Key::End);
    }
    settle();
    assert_eq!(date(&h), (2026, 11, 24));
    let n = h.get_changed_count();
    assert_eq!(n, 1, "three key picks, one settled change");
    h.set_today_year(2025);
    h.set_today_month(6);
    h.set_today_day(15);
    settle();
    assert_eq!(date(&h), (2025, 6, 15));
    assert_eq!(h.get_changed_count(), n, "a bounds change fires no changed");
    press_key(&h, Key::DownArrow);
    settle();
    assert_eq!(date(&h), (2025, 6, 15), "the keys stop at the new today");
}
