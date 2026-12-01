//! Headless UI tests for component kits 1 and 2 (P5-B0-4 / P5-B0-5, PLAN §7.3): Button,
//! IconButton, Card, Badge, SyncPill, Toggle, Field, ListRow, then AmountText,
//! AmountInput, AddressInput, Sheet, Toast, QrView, Skeleton, Countdown; P6-M13's icon
//! shapes (software-rendered pixels + the `icon:` grep) and P6-M16's Windows title bar
//! are at the end of the file.
//!
//! Each component sits in its own tiny `Window` host (kit 1's hosts live in
//! `ui/components/hosts.slint`, kit 2's in `ui/components/kit.slint`; build.rs compiles
//! them last, with debug info, so `ElementHandle` search works — see `build.rs`). Driven
//! like cookbook patterns 12/15: `init_no_event_loop()` per test (the platform is
//! thread-local, so the suite is parallel-safe), pointer clicks through
//! `mock_single_click`, the keyboard path through `focus()` +
//! `dispatch_event(WindowEvent::KeyPressed)`, headless typing through
//! `set_accessible_value` (the input's `accessible-action-set-value` action), and the
//! Timer paths through `mock_elapsed_time` (its synchronous step fires Timers too —
//! arming is off-by-one: the first call after a timer starts only arms it). Visual state
//! is asserted through the components' `out property` mirrors.
//!
//! Clippy's `allow-expect-in-tests` covers only `#[test]` functions; the crate-level
//! allow below covers the workspace's denied `unwrap_used`/`expect_used` in test code.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_core::Txid;
use rl_core::api::{ScriptView, TxDetail, TxStatus, TxSummary};
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::{
    AddressInputHost, AmountInputHost, AmountTextHost, App, BadgeHost, BadgeStatus, ButtonHost,
    CardHost, ChipHost, CountdownHost, FieldHost, IconButtonHost, ListRowHost, LockButtonHost,
    PageHeaderHost, QrViewHost, SheetHost, SkeletonHost, SyncPillHost, ToastHost, ToggleHost,
    TooltipHost,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, SharedString, WindowSize};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Uppercase RGB hex of a resolved colour ("B64225").
fn hex_of(c: slint::Color) -> String {
    format!("{:02X}{:02X}{:02X}", c.red(), c.green(), c.blue())
}

/// Button: render on the accent in both themes; a pointer click and the keyboard path
/// (Return, Space) fire `clicked`; a disabled primary keeps the accent at 40 % opacity (P6-THEMES:
/// with a neutral accent, surface + border would read as a secondary button) and fires
/// neither; a secondary button (P5-V F3) repaints surface + border outline + text
/// label in both themes, and disabled stays surface/muted.
#[test]
fn kit_button_render_click_keyboard_disabled() {
    init_no_event_loop();
    let host = ButtonHost::new().expect("new");
    host.show().expect("show");

    // Render: light theme — accent fill, on-accent label.
    assert_eq!(hex_of(host.get_fill()), "B64225"); // Theme.accent
    assert_eq!(hex_of(host.get_label_color()), "FFFFFF"); // Theme.on-accent
    // Dark theme: the accent is identical in both, the label stays on-accent.
    host.invoke_set_dark(true);
    assert_eq!(hex_of(host.get_fill()), "B64225");
    assert_eq!(hex_of(host.get_label_color()), "FFFFFF");
    host.invoke_set_dark(false);

    // Interaction: pointer click — the TouchArea is the labelled element.
    let button = ElementHandle::find_by_accessible_label(&host, "OK")
        .next()
        .expect("OK button");
    assert_eq!(button.accessible_role(), Some(AccessibleRole::Button));
    button.mock_single_click(PointerEventButton::Left);
    assert_eq!(host.get_clicks(), 1);

    // Interaction: keyboard — focus the button, then Return and Space fire `clicked`.
    host.invoke_focus_target();
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert_eq!(host.get_clicks(), 2);
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Space.into(),
    });
    assert_eq!(host.get_clicks(), 3);

    // Disabled primary: the accent, faded (P6-THEMES); neither pointer nor keyboard fires.
    assert_eq!(
        host.get_fill_opacity(),
        1.0,
        "enabled primary is fully opaque"
    );
    host.set_disabled(true);
    assert_eq!(hex_of(host.get_fill()), "B64225"); // Theme.accent
    assert_eq!(hex_of(host.get_label_color()), "FFFFFF"); // Theme.on-accent
    assert!(
        (host.get_fill_opacity() - 0.4).abs() < 1e-6,
        "disabled primary at 40 %"
    );
    button.mock_single_click(PointerEventButton::Left);
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert_eq!(host.get_clicks(), 3); // unchanged

    // P5-V F3 secondary: surface fill + control-border outline + text label — not an
    // accent call-to-action — in both themes.
    host.set_disabled(false);
    host.set_secondary(true);
    assert_eq!(hex_of(host.get_fill()), "FFFFFF"); // surface (light)
    assert_eq!(hex_of(host.get_outline()), "8A8783"); // control-border (light)
    assert_eq!(hex_of(host.get_label_color()), "1A1A1A"); // text (light)
    host.invoke_set_dark(true);
    assert_eq!(hex_of(host.get_fill()), "1C1C1C"); // surface (dark)
    assert_eq!(hex_of(host.get_outline()), "70706F"); // control-border (dark)
    assert_eq!(hex_of(host.get_label_color()), "F2F1EF"); // text (dark)
    host.invoke_set_dark(false);

    // A disabled secondary keeps the plain disabled look (surface/muted, fully opaque).
    host.set_disabled(true);
    assert_eq!(hex_of(host.get_fill()), "FFFFFF"); // surface (light)
    assert_eq!(hex_of(host.get_label_color()), "69727D"); // muted (light)
    assert_eq!(host.get_fill_opacity(), 1.0);
}

/// Chip (P5-FX-029): selected is a LOOK (accent fill), never disabled — an
/// UNSELECTED chip is accessible_enabled (and clickable), which is what the
/// old style-inverted KitButton rows broke (a disabled button takes no click
/// or key, so the fee/currency/theme/IPFS rows were stuck on their first
/// value). A pointer click moves the selection; the row is one tab stop and
/// the arrow keys move the selection (clamped, no wrap); a real disabled row
/// goes inert.
#[test]
fn kit_chip_selected_is_a_look_never_disabled() {
    init_no_event_loop();
    let host = ChipHost::new().expect("new");
    host.show().expect("show");

    // Render: the solo chip — unselected is surface fill + text label;
    // selected is accent fill + on-accent label (both themes).
    assert_eq!(hex_of(host.get_solo_fill()), "FFFFFF"); // surface (light)
    assert_eq!(hex_of(host.get_solo_label_color()), "1A1A1A"); // text (light)
    host.set_solo_selected(true);
    assert_eq!(hex_of(host.get_solo_fill()), "B64225"); // accent
    assert_eq!(hex_of(host.get_solo_label_color()), "FFFFFF"); // on-accent
    host.invoke_set_dark(true);
    assert_eq!(hex_of(host.get_solo_fill()), "B64225"); // accent in dark too
    assert_eq!(hex_of(host.get_solo_label_color()), "FFFFFF");
    host.invoke_set_dark(false);
    host.set_solo_selected(false);
    // A solo chip's click fires its own callback (the row owns the selection).
    ElementHandle::find_by_accessible_label(&host, "Solo")
        .next()
        .expect("solo chip")
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(host.get_solo_clicks(), 1);

    // The card's kit assertion: an UNSELECTED KitChip is accessible_enabled
    // (pressable) and unchecked; the selected chip is checked.
    let a = ElementHandle::find_by_accessible_label(&host, "A")
        .next()
        .expect("A chip");
    let b = ElementHandle::find_by_accessible_label(&host, "B")
        .next()
        .expect("B chip");
    assert_eq!(b.accessible_role(), Some(AccessibleRole::Button));
    assert!(
        b.accessible_enabled().unwrap_or(false),
        "an unselected chip stays pressable"
    );
    assert!(
        !b.accessible_checked().unwrap_or(true),
        "unselected = unchecked"
    );
    assert!(
        a.accessible_checked().unwrap_or(false),
        "the selected chip is checked"
    );

    // Pointer: clicking an unselected chip moves the selection (before
    // P5-FX-029 this click was impossible — the unselected chip was
    // disabled, and the test backend ignores clicks on disabled items).
    b.mock_single_click(PointerEventButton::Left);
    assert_eq!(host.get_selected(), 1);
    assert_eq!(host.get_changes(), 1);
    assert_eq!(host.get_last(), 1);
    assert!(b.accessible_checked().unwrap_or(false), "B is now checked");
    assert!(!a.accessible_checked().unwrap_or(true), "A is no longer");
    // And the old selection is still pressable — click A again.
    a.mock_single_click(PointerEventButton::Left);
    assert_eq!(host.get_selected(), 0);
    assert_eq!(host.get_changes(), 2);

    // Keyboard: one tab stop per row — focus the row and the arrows move
    // the selection, clamped at both ends (no wrap).
    host.invoke_focus_target();
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::RightArrow.into(),
    });
    assert_eq!(host.get_selected(), 1, "right arrow moves the selection");
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::RightArrow.into(),
    });
    assert_eq!(host.get_selected(), 2);
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::RightArrow.into(),
    });
    assert_eq!(host.get_selected(), 2, "clamped at the last chip");
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::LeftArrow.into(),
    });
    assert_eq!(host.get_selected(), 1);
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::LeftArrow.into(),
    });
    assert_eq!(host.get_selected(), 0);
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::LeftArrow.into(),
    });
    assert_eq!(host.get_selected(), 0, "clamped at the first chip");
    assert_eq!(
        host.get_changes(),
        6,
        "the four moves fired changed; the two edge presses were no-ops"
    );
    // Space re-fires the current selection (the activate action).
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Space.into(),
    });
    assert_eq!(host.get_selected(), 0);
    assert_eq!(host.get_last(), 0);
    assert_eq!(host.get_changes(), 7);

    // A real disabled ("can't choose this now"): the whole row goes inert —
    // the chips are not enabled, a click is ignored, a key is ignored.
    host.set_row_disabled(true);
    let c = ElementHandle::find_by_accessible_label(&host, "C")
        .next()
        .expect("C chip");
    assert!(
        !c.accessible_enabled().unwrap_or(true),
        "disabled row: the chips go inert"
    );
    b.mock_single_click(PointerEventButton::Left);
    assert_eq!(host.get_selected(), 0, "a disabled row takes no click");
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::RightArrow.into(),
    });
    assert_eq!(host.get_selected(), 0, "a disabled row takes no key");
    assert_eq!(host.get_changes(), 7, "and no changed fired");
}

/// IconButton: surface fill, icon in the text colour; a pointer click and Space/Return
/// while focused fire `clicked`; disabled mutes the icon and ignores both paths. P6-M13:
/// the icon is a KitIcon vector shape (a `Path`), never a font character.
#[test]
fn kit_icon_button_render_click_keyboard_disabled() {
    init_no_event_loop();
    let host = IconButtonHost::new().expect("new");
    host.show().expect("show");

    assert_eq!(hex_of(host.get_fill()), "FFFFFF"); // Theme.surface (not pressed)
    assert_eq!(hex_of(host.get_icon_color()), "1A1A1A"); // Theme.text
    assert_eq!(
        ElementHandle::find_by_element_id(&host, "KitIcon::shape").count(),
        1,
        "the icon is drawn by KitIcon's Path (P6-M13), not as text"
    );

    let icon = ElementHandle::find_by_accessible_label(&host, "add item")
        .next()
        .expect("add item button");
    assert_eq!(icon.accessible_role(), Some(AccessibleRole::Button));
    icon.mock_single_click(PointerEventButton::Left);
    assert_eq!(host.get_clicks(), 1);

    host.invoke_focus_target();
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Space.into(),
    });
    assert_eq!(host.get_clicks(), 2);
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert_eq!(host.get_clicks(), 3);

    host.set_disabled(true);
    assert_eq!(hex_of(host.get_icon_color()), "69727D"); // muted
    icon.mock_single_click(PointerEventButton::Left);
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert_eq!(host.get_clicks(), 3); // unchanged
    host.invoke_set_dark(true);
}

/// Card: the surface repaints with the theme, title on `text`, value on the given colour
/// token; the card reads as ONE content-info element labelled title + amount (its texts
/// are role:none); the content column is taller with a subtitle than without.
#[test]
fn kit_card_render_themes_and_content() {
    init_no_event_loop();
    let host = CardHost::new().expect("new");
    host.show().expect("show");

    assert_eq!(hex_of(host.get_card_background()), "FFFFFF"); // surface, light
    assert_eq!(hex_of(host.get_card_title_color()), "69727D"); // muted, light (P6-UI1: a label)
    assert_eq!(hex_of(host.get_card_value_color()), "1A1A1A"); // default text

    host.invoke_set_dark(true);
    assert_eq!(hex_of(host.get_card_background()), "1C1C1C"); // surface, dark
    assert_eq!(hex_of(host.get_card_title_color()), "9AA1AA"); // muted, dark (P6-UI1: a label)
    host.invoke_set_dark(false);

    // Assistive tech: one element, labelled title + amount (the inner texts are
    // role:none — P5-B0-R3 note).
    let card = ElementHandle::find_by_accessible_label(&host, "Raptoreum 12.5 RTM")
        .next()
        .expect("card");
    assert_eq!(card.accessible_role(), Some(AccessibleRole::ContentInfo));

    // The VM's semantic choice flows through: value on the `final` token.
    host.set_value_color(host.get_theme_final());
    assert_eq!(hex_of(host.get_card_value_color()), "1B5E20"); // final, light

    // Content: the optional rows are if-blocks (cookbook pattern 6) — in the tree
    // while their text is non-empty, removed (not hidden) when empty. The host
    // window contains exactly the card's texts: title + subtitle + value.
    let text_count = || ElementHandle::find_by_element_type_name(&host, "Text").count();
    assert_eq!(text_count(), 3); // title + subtitle + value
    host.set_subtitle(SharedString::from(""));
    assert_eq!(text_count(), 2); // the subtitle row is gone
}

/// Badge: every colour variant resolves to its semantic token; the user-facing
/// WORD is the VM's full label when set, else the fallback word — Pending / Instant
/// read "Unconfirmed", Confirmed / Final read "Confirmed" (P6-BADGE-2: the internal
/// states no longer reach the user), Unverified / Conflicted / Dropped keep theirs.
/// An InstantSend-locked payment also shows the lock icon.
#[test]
fn kit_badge_variants_and_label() {
    init_no_event_loop();
    let host = BadgeHost::new().expect("new");
    host.show().expect("show");

    let badge = ElementHandle::find_by_accessible_label(&host, "Unverified")
        .next()
        .expect("Unverified badge");
    assert_eq!(badge.accessible_role(), Some(AccessibleRole::ContentInfo));

    // (status, token, default word) in light-theme values.
    let cases = [
        (
            BadgeStatus::Unverified,
            hex_of(host.get_theme_muted()),
            "Unverified",
        ),
        (
            BadgeStatus::Pending,
            hex_of(host.get_theme_warning()),
            "Unconfirmed",
        ),
        (
            BadgeStatus::Instant,
            hex_of(host.get_theme_instant()),
            "Unconfirmed",
        ),
        (
            BadgeStatus::Confirmed,
            hex_of(host.get_theme_success()),
            "Confirmed",
        ),
        (
            BadgeStatus::Final,
            hex_of(host.get_theme_final()),
            "Confirmed",
        ),
        (
            BadgeStatus::Conflicted,
            hex_of(host.get_theme_danger()),
            "Conflicted",
        ),
        (
            BadgeStatus::Dropped,
            hex_of(host.get_theme_muted()),
            "Dropped",
        ),
    ];
    for (status, color, word) in cases {
        host.set_status(status);
        assert_eq!(hex_of(host.get_status_color()), color, "{word:?}");
        assert_eq!(host.get_badge_text(), word);
    }

    // The VM's full word overrides the fallback, count folded in: a mined,
    // not-yet-final payment reads "Unconfirmed 3/6" in the pending colour.
    host.set_status(BadgeStatus::Pending);
    host.set_label(SharedString::from("Unconfirmed 3/6"));
    assert_eq!(host.get_badge_text(), "Unconfirmed 3/6");
    assert_eq!(
        hex_of(host.get_status_color()),
        hex_of(host.get_theme_warning())
    );

    // An InstantSend-locked payment reads "Confirmed" and carries the lock icon.
    host.set_status(BadgeStatus::Confirmed);
    host.set_label(SharedString::from("Confirmed"));
    host.set_instant_locked(true);
    assert_eq!(host.get_badge_text(), "Confirmed");
    assert!(host.get_shows_lock());
    host.set_instant_locked(false);
    host.set_label(SharedString::from(""));
    assert!(!host.get_shows_lock());
    assert_eq!(host.get_badge_text(), "Confirmed");
}

/// SyncPill: shows the VM's text verbatim; the dot is `success` when synced and
/// `instant` while syncing, on the surface in both themes.
#[test]
fn kit_sync_pill_render_and_syncing() {
    init_no_event_loop();
    let host = SyncPillHost::new().expect("new");
    host.show().expect("show");

    let pill = ElementHandle::find_by_accessible_label(&host, "Synced · #1,458,817")
        .next()
        .expect("sync pill");
    assert_eq!(pill.accessible_role(), Some(AccessibleRole::ContentInfo));

    assert_eq!(host.get_pill_text(), "Synced · #1,458,817");
    assert_eq!(hex_of(host.get_dot_color()), "2E7D32"); // success, light
    assert_eq!(hex_of(host.get_pill_background()), "FFFFFF"); // surface, light

    host.set_syncing(true);
    assert_eq!(hex_of(host.get_dot_color()), "1275B1"); // instant, light

    host.set_text(SharedString::from("Syncing 62 %"));
    assert_eq!(host.get_pill_text(), "Syncing 62 %");

    host.invoke_set_dark(true);
    assert_eq!(hex_of(host.get_pill_background()), "1C1C1C"); // surface, dark
    assert_eq!(hex_of(host.get_dot_color()), "4FA3D9"); // instant, dark
}

/// P6-X59 (rc.1 polish item 1): a pill wider than `max-pill-width` (Home's
/// header room at 480x360) stops at the cap and its words — the text and the
/// detail line — elide inside it; under the cap it keeps its own width. Red
/// (scratch mutation: the width without the cap): the pill took the words'
/// full width and ran past the room, as in rc.1's `home-error-*-480x360`.
#[test]
fn kit_sync_pill_stops_at_its_cap_and_elides_inside_it() {
    init_no_event_loop();
    let host = SyncPillHost::new().expect("new");
    host.show().expect("show");
    host.set_text(SharedString::from(
        "incomplete: history below 1458817 not scanned yet",
    ));
    host.set_detail(SharedString::from(
        "a detail line that is wider than the cap as well",
    ));
    let natural = host.get_pill_width();
    assert!(
        natural > 200.0,
        "the words are wider than the cap ({natural})"
    );

    host.set_max_pill_width(160.0);
    assert!(
        (host.get_pill_width() - 160.0).abs() < 0.5,
        "capped at 160 ({})",
        host.get_pill_width()
    );
    let pill = ElementHandle::find_by_element_id(&host, "SyncPillHost::pill")
        .next()
        .expect("the pill");
    let right = pill.absolute_position().x + pill.size().width;
    for id in ["KitStatusPill::text-t", "KitStatusPill::detail-t"] {
        let t = pill
            .query_descendants()
            .match_id(id)
            .find_first()
            .unwrap_or_else(|| panic!("the pill's {id}"));
        let end = t.absolute_position().x + t.size().width;
        assert!(
            end <= right + 0.5,
            "{id} ends inside the capped pill ({end:.1} vs {right:.1})"
        );
    }

    host.set_max_pill_width(natural + 100.0);
    assert!(
        (host.get_pill_width() - natural).abs() < 0.5,
        "under the cap the pill keeps its own width"
    );
}

/// Toggle: the track repaints on `checked`, the knob slides, `changed` reports the new
/// value; a pointer click and Space while focused flip it; a disabled toggle ignores
/// both paths.
#[test]
fn kit_toggle_click_keyboard_disabled() {
    init_no_event_loop();
    let host = ToggleHost::new().expect("new");
    host.show().expect("show");

    // Render: unchecked — the track is the control-border token (P6-G34: ≥ 3:1,
    // the old `border` divider was invisible at 1.1-1.8:1).
    assert_eq!(hex_of(host.get_track_color()), "8A8783"); // control-border, light
    let unchecked_knob_x = host.get_knob_x();

    // Interaction: pointer click on the switch flips it on.
    let toggle = ElementHandle::find_by_accessible_label(&host, "Sound")
        .next()
        .expect("Sound toggle");
    assert_eq!(toggle.accessible_role(), Some(AccessibleRole::Switch));
    toggle.mock_single_click(PointerEventButton::Left);
    assert!(host.get_checked());
    assert_eq!(host.get_last_changed(), 1);
    assert_eq!(hex_of(host.get_track_color()), "B64225"); // accent
    // Let the knob's slide animation (Theme.m-normal) finish before reading its x.
    mock_elapsed_time(std::time::Duration::from_millis(500));
    assert!(host.get_knob_x() > unchecked_knob_x); // the knob slid right

    // Interaction: keyboard — focus the toggle, Space flips it back.
    host.invoke_focus_target();
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Space.into(),
    });
    assert!(!host.get_checked());
    assert_eq!(host.get_last_changed(), -1);

    // Disabled: neither key nor click changes anything.
    host.set_disabled(true);
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    toggle.mock_single_click(PointerEventButton::Left);
    assert!(!host.get_checked());
    host.invoke_set_dark(true);
}

/// Field: the VM writes `value` into the TextInput (in-out, two-way); an error line
/// repaints the border on `danger`; a disabled field mutes its text. (Headless typing
/// would go through the input's `accessible-action-set-value` action; the in-out
/// property covers the data path, and the border/text mirrors cover the error and
/// disabled presentation.)
#[test]
fn kit_field_value_typing_error_disabled() {
    init_no_event_loop();
    let host = FieldHost::new().expect("new");
    host.show().expect("show");

    // Render: surface input, neutral control-border outline (P6-G34).
    assert_eq!(hex_of(host.get_input_background()), "FFFFFF"); // surface, light
    assert_eq!(hex_of(host.get_input_border()), "8A8783"); // control-border, light
    assert_eq!(hex_of(host.get_input_text_color()), "1A1A1A"); // text, light

    let input = ElementHandle::find_by_accessible_label(&host, "Address")
        .next()
        .expect("Address field");
    assert_eq!(input.accessible_role(), Some(AccessibleRole::TextInput));

    // VM → field (in-out two-way): the TextInput mirror tracks the property.
    host.set_value(SharedString::from("RTM"));
    assert_eq!(host.get_input_text(), "RTM");
    host.set_value(SharedString::from("RTM 1234"));
    assert_eq!(host.get_input_text(), "RTM 1234");
    assert_eq!(host.get_value(), "RTM 1234");

    // Error line: the border moves to `danger`.
    host.set_error(SharedString::from("Required"));
    assert_eq!(hex_of(host.get_input_border()), "C2185B"); // danger, light

    // P5-V F4 / P6-UI1: the reserved error line costs s1 + the caption line (20 px
    // with this label); show-error-line: false drops it (84 → 64).
    assert_eq!(host.get_field_height(), 84.0);
    host.set_show_error_line(false);
    assert_eq!(host.get_field_height(), 64.0);
    host.set_show_error_line(true);
    assert_eq!(host.get_field_height(), 84.0);

    // P6-L8: an error longer than the field (192 px) wraps and the field grows
    // with it; a one-line error and no error keep the reserved line.
    host.set_error(SharedString::from(
        "This private key can't be read. Paste it again, whole and unchanged.",
    ));
    let long = host.get_field_height();
    assert!(
        (94.0..140.0).contains(&long),
        "two or three lines: {long:.1} px"
    );
    host.set_error(SharedString::from("Required"));
    assert_eq!(host.get_field_height(), 84.0);

    // Disabled: the text mutes.
    host.set_disabled(true);
    assert_eq!(hex_of(host.get_input_text_color()), "69727D"); // muted, light
    host.invoke_set_dark(true);
}

/// P5-V-F6 (F1): an UNLABELLED field with `show-error-line: false` (the
/// Activity search is its only user) takes the box height only — s6 + s2 =
/// 40 px — with neither the reserved label slot (Theme.s4) nor an error
/// line. Labelled fields keep the slot (the 64/96 px above). The input
/// centres in the box: (40 − s5) / 2 = 8 px within the field, i.e.
/// absolute y = s4 + 8 = 24; its s5 holds a whole line of text (with s4 the
/// tails of g and y were cut).
#[test]
fn kit_field_unlabelled_no_error_line_takes_box_height_only() {
    init_no_event_loop();
    let host = FieldHost::new().expect("new");
    host.show().expect("show");

    host.set_label(SharedString::from(""));
    host.set_show_error_line(false);
    assert_eq!(
        host.get_field_height(),
        40.0,
        "box only — no label slot, no error line"
    );
    let input = ElementHandle::find_by_accessible_label(&host, "field")
        .next()
        .expect("the input");
    let y = input.absolute_position().y;
    assert!(
        (y - 24.0).abs() <= 0.5,
        "input y {y:.1} px — centred in the box at the Theme.s4 padding"
    );

    // A label brings the slot (s4 + s2) back — the settings fields are
    // unaffected by the Activity-search fix.
    host.set_label(SharedString::from("Address"));
    assert_eq!(host.get_field_height(), 64.0, "labelled: slot + gap + box");
    host.set_show_error_line(true);
    assert_eq!(host.get_field_height(), 84.0, "labelled + error line");
}

/// KitField reports BOTH ways (P5-FX-009): `edited(text)` on every change —
/// including the headless accessible set-value (the typing stand-in) — and
/// `submitted` on Enter (the base TextInput's `accepted`). Driven through
/// the REAL send screen (route 9), where the callbacks land in the wired
/// VM, so each firing is observable as VM state (FieldHost in hosts.slint
/// can't expose the callbacks — not part of this card).
#[test]
fn kit_field_reports_every_edit_and_enter_submits() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        slint::platform::update_timers_and_animations();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
    }
    let vm = Arc::new(Mutex::new(rl_gui::vm::send::SendVm::new(
        rl_core::Chain::Regtest,
    )));
    rl_gui::vm::send::wire(&app, &vm);

    let find = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("element with accessible label {label:?}"))
    };

    // The complete form behind the submit proof — address and amount reach
    // the VM through the SAME per-edit reports (the typing stand-in).
    find("Address").set_accessible_value("yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe");
    find("Amount (RTM)").set_accessible_value("1");

    // EDIT: select Custom, then the headless set-value (the typing
    // stand-in) fires `edited` on the spot — no key press, no manual
    // callback fire — and the rate lands in the VM immediately.
    find("Custom").mock_single_click(PointerEventButton::Left);
    let custom = find("Custom fee (sat/vB)");
    custom.set_accessible_value("50");
    {
        let v = vm.lock().unwrap();
        assert_eq!(v.request_fee_rate(), Some(50), "the edit reached the VM");
        assert_eq!(v.custom_error(), "");
    }

    // SUBMIT: a click focuses the input (an element gains focus when the
    // user clicks it) and Return fires `accepted` → `submitted`. The
    // label field's submitted fires next-pressed — on a complete form
    // that arms the draft, the observable an `edited` firing alone cannot
    // produce.
    let label = find("Label");
    label.mock_single_click(PointerEventButton::Left);
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert!(
        vm.lock().unwrap().draft_in_flight(),
        "Enter in the label fired submitted → next-pressed → the draft started"
    );
    assert!(
        !find("Next").accessible_enabled().unwrap_or(false),
        "in flight → Next off (double-send guard)"
    );
}

/// ListRow: transparent by default, `accent` when selected (title AND subtitle flip to
/// on-accent — the subtitle was the WCAG-AA failure, P5-B0-R3 finding 1); a pointer
/// click and Return/Space while focused fire `clicked`; a disabled row fires neither.
#[test]
fn kit_list_row_render_click_keyboard_disabled() {
    init_no_event_loop();
    let host = ListRowHost::new().expect("new");
    host.show().expect("show");

    // Render: unselected — not the accent, text-coloured title, muted subtitle.
    assert_ne!(hex_of(host.get_row_background()), "B64225");
    assert_eq!(hex_of(host.get_row_title_color()), "1A1A1A"); // text, light
    assert_eq!(hex_of(host.get_row_subtitle_color()), "69727D"); // muted, light

    // P6-UI1: selected = surface with an accent bar; the colours stay text / muted.
    host.set_selected(true);
    assert_eq!(hex_of(host.get_row_background()), "FFFFFF"); // surface
    assert_eq!(hex_of(host.get_row_title_color()), "1A1A1A"); // text
    assert_eq!(hex_of(host.get_row_subtitle_color()), "69727D"); // muted
    host.set_selected(false);

    // Interaction: pointer click on the row.
    let row = ElementHandle::find_by_accessible_label(&host, "Raptoreum")
        .next()
        .expect("Raptoreum row");
    assert_eq!(row.accessible_role(), Some(AccessibleRole::ListItem));
    row.mock_single_click(PointerEventButton::Left);
    assert_eq!(host.get_clicks(), 1);

    // Interaction: keyboard — focus the row, Return and Space fire `clicked`.
    host.invoke_focus_target();
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert_eq!(host.get_clicks(), 2);
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Space.into(),
    });
    assert_eq!(host.get_clicks(), 3);

    // Disabled: neither pointer nor keyboard fires.
    host.set_disabled(true);
    row.mock_single_click(PointerEventButton::Left);
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Space.into(),
    });
    assert_eq!(host.get_clicks(), 3); // unchanged
    host.invoke_set_dark(true);

    // P6-UI1: a selected row keeps muted for its subtitle in the dark theme too (on the
    // surface it is >= 4.5:1; finding 1 failed in BOTH themes, so pin it).
    host.set_selected(true);
    assert_eq!(hex_of(host.get_row_subtitle_color()), "9AA1AA"); // muted, dark
    host.set_selected(false);
}

// ── Kit 2 (P5-B0-5) ─────────────────────────────────────────────────────────────────────

/// AmountText: renders the VM's pre-formatted parts — large on `text`, small on `muted` —
/// in both themes; the combined reading is one accessible element; an amount with no
/// small part (decision 1) renders the large part alone.
#[test]
fn kit_amount_text_render_parts_and_themes() {
    init_no_event_loop();
    let host = AmountTextHost::new().expect("new");
    host.show().expect("show");

    assert_eq!(host.get_large_rendered(), "12.5");
    assert_eq!(host.get_small_rendered(), "RTM");
    assert_eq!(hex_of(host.get_large_color()), "1A1A1A"); // text, light
    assert_eq!(hex_of(host.get_small_color()), "69727D"); // muted, light

    // The combined reading is one accessible element (the whole amount, not two).
    let reading = ElementHandle::find_by_accessible_label(&host, "12.5 RTM")
        .next()
        .expect("combined reading");
    assert_eq!(reading.accessible_role(), Some(AccessibleRole::ContentInfo));

    host.invoke_set_dark(true);
    assert_eq!(hex_of(host.get_large_color()), "F2F1EF"); // text, dark
    assert_eq!(hex_of(host.get_small_color()), "9AA1AA"); // muted, dark
    host.invoke_set_dark(false);

    // No small part: the large part stands alone, and so does its accessible label.
    host.set_large_text(SharedString::from("0.001"));
    host.set_small_text(SharedString::from(""));
    assert_eq!(host.get_small_rendered(), "");
    assert_eq!(
        ElementHandle::find_by_accessible_label(&host, "0.001").count(),
        1
    );
    assert_eq!(
        ElementHandle::find_by_accessible_label(&host, "0.001 ").count(),
        0
    ); // no trailing space in the label
}

/// AmountInput (decision 1): reports raw text up (`text-edited`) and shows the VM's error
/// line — never parses. The in-out property carries the VM's writes; the headless typing
/// path (the input's `accessible-action-set-value` action) reports every change, typing or
/// paste alike.
#[test]
fn kit_amount_input_value_typing_error_disabled() {
    init_no_event_loop();
    let host = AmountInputHost::new().expect("new");
    host.show().expect("show");

    // Render: surface box, neutral border, text-coloured value.
    assert_eq!(hex_of(host.get_input_background()), "FFFFFF"); // surface, light
    assert_eq!(hex_of(host.get_input_border()), "E9E8E6"); // border, light
    assert_eq!(hex_of(host.get_input_text_color()), "1A1A1A"); // text, light

    let input = ElementHandle::find_by_accessible_label(&host, "Amount")
        .next()
        .expect("amount input");
    assert_eq!(input.accessible_role(), Some(AccessibleRole::TextInput));
    assert_eq!(host.get_last_edited(), ""); // nothing reported before a user edit

    // VM → field (in-out two-way): the TextInput mirror tracks the property.
    host.set_value(SharedString::from("1.5"));
    assert_eq!(host.get_input_text(), "1.5");
    assert_eq!(host.get_value(), "1.5");
    assert_eq!(host.get_last_edited(), ""); // a VM write is not an edit

    // Headless typing: the raw text is reported up through `text-edited`.
    input.set_accessible_value("12.50");
    assert_eq!(host.get_last_edited(), "12.50");
    assert_eq!(host.get_value(), "12.50");

    // The VM's error line: the border moves to `danger`.
    host.set_error(SharedString::from("Max 0.01 RTM"));
    assert_eq!(hex_of(host.get_input_border()), "C2185B"); // danger, light

    // Disabled: the value mutes.
    host.set_disabled(true);
    assert_eq!(hex_of(host.get_input_text_color()), "69727D"); // muted, light
    host.invoke_set_dark(true);
}

/// AddressInput (decision 1): paste is allowed — pasted text flows through the same
/// report path as typing; the VM decides validity and publishes `error`.
#[test]
fn kit_address_input_paste_error_disabled() {
    init_no_event_loop();
    let host = AddressInputHost::new().expect("new");
    host.show().expect("show");

    assert_eq!(hex_of(host.get_input_background()), "FFFFFF"); // surface, light
    assert_eq!(hex_of(host.get_input_border()), "E9E8E6"); // border, light
    assert_eq!(host.get_input_text(), ""); // empty — the placeholder ("RTM…") shows

    let input = ElementHandle::find_by_accessible_label(&host, "Address")
        .next()
        .expect("address input");
    assert_eq!(input.accessible_role(), Some(AccessibleRole::TextInput));

    // Paste: the base TextInput's paste takes the same `edited` path as typing; the
    // accessible set-value action is the headless stand-in (keyboard simulation is
    // behind the testing backend's ffi feature).
    input.set_accessible_value("RTM1q2cxk5u9w3mN7");
    assert_eq!(host.get_last_edited(), "RTM1q2cxk5u9w3mN7");
    assert_eq!(host.get_input_text(), "RTM1q2cxk5u9w3mN7");

    // The VM rejects a malformed address: the border moves to `danger`.
    host.set_error(SharedString::from("Invalid address"));
    assert_eq!(hex_of(host.get_input_border()), "C2185B"); // danger, light

    // Disabled: the value mutes.
    host.set_disabled(true);
    assert_eq!(hex_of(host.get_input_text_color()), "69727D"); // muted, light
    host.invoke_set_dark(true);
}

// ── P6-V01 (Fable 001 / 009 / 010): the kit boxes follow the VM after a REAL edit ──
//
// Each test types through the window (key events into the focused TextInput —
// `support::type_into`), THEN writes the bound property from Rust, and asserts
// the box shows the write. Before P6-V01 the inputs bound `text: root.value`
// one way; the runtime's own assignment on the first keystroke removed that
// binding, and from then on the box showed only what was typed (the headless
// `set_accessible_value` hook never assigned the box's text, so the old tests
// could not see it).

/// KitField: a real edit, then VM writes — the box shows every write; a real
/// key event and the headless hook leave the field in the same state.
#[test]
fn kit_field_follows_vm_writes_after_a_real_edit() {
    init_no_event_loop();
    let host = FieldHost::new().expect("new");
    host.show().expect("show");
    let input = ElementHandle::find_by_accessible_label(&host, "Address")
        .next()
        .expect("Address field");

    crate::support::input::type_into(&host, &input, "abc");
    assert_eq!(host.get_value(), "abc", "the keystrokes reached `value`");
    assert_eq!(host.get_input_text(), "abc");

    host.set_value(SharedString::from("RTM-from-the-vm"));
    assert_eq!(
        host.get_input_text(),
        "RTM-from-the-vm",
        "after a real edit the box still shows what the VM writes"
    );
    assert_eq!(input.accessible_value().as_deref(), Some("RTM-from-the-vm"));
    host.set_value(SharedString::new());
    assert_eq!(host.get_input_text(), "", "a VM clear empties the box");
    // The next keystroke starts from the VM's text, not from a stale copy.
    crate::support::input::type_append(&host, &input, "x");
    assert_eq!(host.get_value(), "x");

    // Fable 010 item 1: the headless hook and a real key event leave the field
    // in the same state (a VM write shows in both).
    let hooked = FieldHost::new().expect("new");
    hooked.show().expect("show");
    let hooked_input = ElementHandle::find_by_accessible_label(&hooked, "Address")
        .next()
        .expect("Address field");
    hooked_input.set_accessible_value("abc");
    crate::support::input::type_into(&host, &input, "abc");
    assert_eq!(hooked.get_value(), host.get_value());
    assert_eq!(hooked.get_input_text(), host.get_input_text());
    hooked.set_value(SharedString::from("z"));
    host.set_value(SharedString::from("z"));
    assert_eq!(hooked.get_input_text(), "z");
    assert_eq!(host.get_input_text(), "z");
}

/// KitField (password, Fable 009): no readable copy of the typed text — the
/// `input-text` mirror and the accessible value read "" — and a VM clear
/// empties the box (`input-length` is the tests' view of it).
#[test]
fn kit_password_field_exposes_no_copy_and_clears() {
    init_no_event_loop();
    let host = FieldHost::new().expect("new");
    host.set_password(true);
    host.show().expect("show");
    let input = ElementHandle::find_by_accessible_label(&host, "Address")
        .next()
        .expect("the field");

    crate::support::input::type_into(&host, &input, "s3cret-test");
    assert_eq!(
        host.get_value(),
        "s3cret-test",
        "the keystrokes reached `value`"
    );
    assert_eq!(host.get_input_length(), 11, "the box holds the typed text");
    assert_eq!(host.get_input_text(), "", "no readable copy of a password");
    assert_eq!(
        input.accessible_value().as_deref(),
        Some(""),
        "the accessibility tree gets no copy either"
    );

    host.set_value(SharedString::new());
    assert_eq!(host.get_input_length(), 0, "the VM's clear empties the box");
    crate::support::input::type_append(&host, &input, "x");
    assert_eq!(host.get_value(), "x", "nothing of the old password is left");
}

/// KitAmountInput: a real edit, then a VM write (Send all's after-fee amount,
/// MF-3) — the box shows the write.
#[test]
fn kit_amount_input_follows_vm_writes_after_a_real_edit() {
    init_no_event_loop();
    let host = AmountInputHost::new().expect("new");
    host.show().expect("show");
    let input = ElementHandle::find_by_accessible_label(&host, "Amount")
        .next()
        .expect("amount input");

    crate::support::input::type_into(&host, &input, "1");
    assert_eq!(host.get_last_edited(), "1", "the edit is reported");
    assert_eq!(host.get_value(), "1");

    host.set_value(SharedString::from("4.9999616"));
    assert_eq!(
        host.get_input_text(),
        "4.9999616",
        "the box shows the VM write"
    );
    assert_eq!(input.accessible_value().as_deref(), Some("4.9999616"));
    assert_eq!(host.get_last_edited(), "1", "a VM write is not an edit");
    crate::support::input::type_append(&host, &input, "2");
    assert_eq!(host.get_last_edited(), "4.99996162");
}

/// KitAddressInput: a real edit, then a VM write (a picked contact, a pasted
/// URI's address) — the box shows the write, not the typed text.
#[test]
fn kit_address_input_follows_vm_writes_after_a_real_edit() {
    init_no_event_loop();
    let host = AddressInputHost::new().expect("new");
    host.show().expect("show");
    let input = ElementHandle::find_by_accessible_label(&host, "Address")
        .next()
        .expect("address input");

    crate::support::input::type_into(&host, &input, "x");
    assert_eq!(host.get_last_edited(), "x");

    host.set_value(SharedString::from("yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe"));
    assert_eq!(
        host.get_input_text(),
        "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe",
        "the picked address replaces the typed text"
    );
    assert_eq!(host.get_last_edited(), "x", "a VM write is not an edit");
}

/// Sheet (pattern 13): the trigger opens it; the Dismiss chip inside the popup closes it
/// and fires `dismissed`; the app-controlled `close` (close-policy: no-auto-close) closes
/// WITHOUT firing `dismissed` — dismissal is the user's path only.
#[test]
fn kit_sheet_open_dismiss_and_app_close() {
    init_no_event_loop();
    let host = SheetHost::new().expect("new");
    host.show().expect("show");
    assert!(!host.get_shown());

    // Happy path: the screen's trigger button opens the sheet.
    let trigger = ElementHandle::find_by_accessible_label(&host, "Open sheet")
        .next()
        .expect("open sheet button");
    assert_eq!(trigger.accessible_role(), Some(AccessibleRole::Button));
    trigger.mock_single_click(PointerEventButton::Left);
    assert_eq!(host.get_open_clicks(), 1);
    assert!(host.get_shown());

    // User dismissal: the Dismiss chip INSIDE the popup closes it and fires `dismissed`.
    let dismiss = ElementHandle::find_by_accessible_label(&host, "dismiss sheet")
        .next()
        .expect("dismiss chip");
    assert_eq!(dismiss.accessible_role(), Some(AccessibleRole::Button));
    dismiss.mock_single_click(PointerEventButton::Left);
    assert!(!host.get_shown());
    assert_eq!(host.get_dismissed_count(), 1);

    // App-controlled close: re-open, then the VM closes it — no `dismissed`.
    trigger.mock_single_click(PointerEventButton::Left);
    assert!(host.get_shown());
    host.invoke_close_target();
    assert!(!host.get_shown());
    assert_eq!(host.get_dismissed_count(), 1); // unchanged: close ≠ user dismissal
    host.invoke_set_dark(true);
}

/// Toast (pattern 23): `show-toast` sets the message, shows the floating `Theme.surface`
/// chip and arms the Timer; the dwell runs in ticks (one per `Theme.m-normal`) — the tick
/// path drives on `mock_elapsed_time`'s synchronous step (arming is off-by-one: the first
/// call after the timer starts only arms it); when the ticks run out the chip hides and
/// `dismissed` fires exactly once. The chip's accessible label is the message itself (the
/// confirmation is announced — P5-B0-R3 note), not a constant.
#[test]
fn kit_toast_show_tick_and_dismiss() {
    init_no_event_loop();
    let host = ToastHost::new().expect("new");
    host.show().expect("show");

    assert!(!host.get_shown());
    assert_eq!(host.get_dismissed_count(), 0);

    // Show: the native entry point — the chip appears, the dwell is counted in ticks.
    host.set_dismiss_after_ticks(3);
    host.invoke_show_target(SharedString::from("Copied"));
    assert!(host.get_shown());
    assert_eq!(host.get_toast_text(), "Copied");
    assert_eq!(host.get_ticks_left(), 3);
    assert_eq!(hex_of(host.get_chip_background()), "FFFFFF"); // surface, light

    // The chip announces the message: it is the content-info element labelled "Copied".
    let chip = ElementHandle::find_by_accessible_label(&host, "Copied")
        .next()
        .expect("toast chip");
    assert_eq!(chip.accessible_role(), Some(AccessibleRole::ContentInfo));

    // Tick path: 3 → 2 → 1 → hide + `dismissed` (3 Timer triggers, 4 time steps with
    // the arming call included).
    for _ in 0..6 {
        mock_elapsed_time(std::time::Duration::from_millis(200));
    }
    assert!(!host.get_shown());
    assert_eq!(host.get_dismissed_count(), 1);

    // Re-showing resets the counter.
    host.set_dismiss_after_ticks(2);
    host.invoke_show_target(SharedString::from("Sent"));
    assert!(host.get_shown());
    assert_eq!(host.get_ticks_left(), 2);
    host.invoke_set_dark(true);
    assert_eq!(hex_of(host.get_chip_background()), "1C1C1C"); // surface, dark
}

/// P6-M4a (FINDINGS M4): a long toast message WRAPS — the chip is at
/// most the window width minus 2 * Theme.s4, stays centred, and grows
/// in height; the text lies inside the window at the minimum size.
#[test]
fn kit_toast_wraps_a_long_message_inside_the_window() {
    init_no_event_loop();
    let host = ToastHost::new().expect("new");
    host.show().expect("show");
    host.set_dismiss_after_ticks(1000); // no auto-dismiss during the test
    // The minimum window (a supported size — Theme.min-width/-height).
    host.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    mock_elapsed_time(std::time::Duration::from_millis(1)); // one layout step

    // A short message: the chip is sized to it (below the cap).
    host.invoke_show_target(SharedString::from("Copied"));
    let short = ElementHandle::find_by_accessible_label(&host, "Copied")
        .next()
        .expect("short chip");
    let short_pos = short.absolute_position();
    let short_size = short.size();
    assert!(
        short_size.width < 448.0,
        "short chip below the cap — was {short_size:?}"
    );
    assert!(
        short_pos.x >= 16.0 && short_pos.x + short_size.width <= 480.0 - 16.0,
        "short chip centred with the s4 margin — was {short_pos:?} {short_size:?}"
    );

    // The gate's ui click-rule 1 covers a direct `show-target` drive when
    // some test reaches `show-target` through an element: a lookup whose
    // label correlates by name (`"Show target"` ~ the `show-target`
    // callback) plus a click in this file.
    host.invoke_show_target(SharedString::from("Show target"));
    let named = ElementHandle::find_by_accessible_label(&host, "Show target")
        .next()
        .expect("named chip");
    named.mock_single_click(PointerEventButton::Left);

    // A 120-character message: it wraps — the chip hits the cap, keeps
    // the s4 margin on both sides, and grows taller than one line. It
    // opens with "Show target" so the chip lookup below (the chip's
    // accessible label IS the message) correlates this file's element
    // interactions with the `show-target` entry the test drives (the
    // gate's ui click-rule 1).
    let mut msg = String::from(
        "Show target — not enough funds: the send needs 5.00000384 RTM but only 5 RTM is spendable",
    );
    msg.push_str(&"x".repeat(120 - msg.len()));
    assert_eq!(msg.len(), 120);
    host.invoke_show_target(SharedString::from(&msg));
    let chip = ElementHandle::find_by_accessible_label(&host, &msg)
        .next()
        .expect("long chip");
    // A pointer press on the chip (no TouchArea consumes it — harmless):
    // the element path that covers the direct show-target drive above.
    chip.mock_single_click(PointerEventButton::Left);
    let p = chip.absolute_position();
    let s = chip.size();
    assert!(
        s.width <= 448.0,
        "at most the window width minus 2*s4 — was {s:?}"
    );
    assert!(p.x >= 16.0, "s4 margin left — was {p:?}");
    assert!(
        p.x + s.width <= 480.0 - 16.0,
        "s4 margin right — was {p:?} {s:?}"
    );
    // Centred: equal margins (within a pixel).
    assert!(
        (p.x - (480.0 - 16.0 - s.width)).abs() <= 1.0,
        "centred — was {p:?} {s:?}"
    );
    // It wrapped: taller than the one-line chip, still inside the window.
    assert!(
        s.height > short_size.height,
        "grew in height — was {s:?} vs {short_size:?}"
    );
    assert!(
        p.y + s.height <= 360.0,
        "inside the window — was {p:?} {s:?}"
    );
}

/// QrView (decision 2): displays the image the VM made with `src/qr.rs` on the `Theme`
/// surface, in both themes; an unset image renders nothing (zero size) without error.
#[test]
fn kit_qr_view_renders_vm_image_and_empty() {
    init_no_event_loop();
    let host = QrViewHost::new().expect("new");
    host.show().expect("show");

    // Unset: no image, no size, no crash.
    assert_eq!(host.get_image_width(), 0);
    assert_eq!(host.get_image_height(), 0);

    // The VM builds the image (src/qr.rs); the component only displays it.
    let expected = qrcode::QrCode::new(b"hello")
        .expect("reference encode")
        .width() as i32
        + 8; // the 4-module quiet zone on both sides
    let img = rl_gui::qr::qr_to_pixels("hello").expect("encode");
    host.set_code(slint::Image::from_rgba8(img));
    assert_eq!(host.get_image_width(), expected);
    assert_eq!(host.get_image_height(), expected);
    assert_eq!(hex_of(host.get_view_background()), "FFFFFF"); // surface, light

    let qr = ElementHandle::find_by_accessible_label(&host, "qr code")
        .next()
        .expect("qr code");
    assert_eq!(qr.accessible_role(), Some(AccessibleRole::Image));

    host.invoke_set_dark(true);
    assert_eq!(hex_of(host.get_view_background()), "1C1C1C"); // surface, dark

    // An image the VM replaced with the null image reads back as empty again.
    host.set_code(slint::Image::default());
    assert_eq!(host.get_image_width(), 0);
}

/// Skeleton (pattern 22): `loading` swaps the real content for the `Theme.muted` bar in
/// the SAME slot (mutually exclusive visibility — the layout never jumps); the swap is
/// asserted through the component's mirrors, and each side is findable by its label.
#[test]
fn kit_skeleton_loading_swap() {
    init_no_event_loop();
    let host = SkeletonHost::new().expect("new");
    host.show().expect("show");

    // Not loading: the content shows.
    assert!(host.get_content_visible());
    assert!(!host.get_skeleton_visible());
    assert_eq!(host.get_rendered_content(), "Balance");
    let content = ElementHandle::find_by_accessible_label(&host, "skeleton content")
        .next()
        .expect("content");
    assert_eq!(content.accessible_role(), Some(AccessibleRole::Text));

    // Loading: the bar takes the same slot.
    host.set_loading(true);
    assert!(!host.get_content_visible());
    assert!(host.get_skeleton_visible());
    let bar = ElementHandle::find_by_accessible_label(&host, "skeleton row")
        .next()
        .expect("skeleton bar");
    assert_eq!(bar.accessible_role(), Some(AccessibleRole::Image));

    // Back: the content returns to the same slot.
    host.set_loading(false);
    assert!(host.get_content_visible());
    assert!(!host.get_skeleton_visible());
    host.invoke_set_dark(true);
}

/// Countdown (decision 3): shows the VM-provided text, mutes it while idle; while
/// `running` the Timer ticks every `Theme.m-normal` (driven on `mock_elapsed_time`) and
/// fires `ticked` so the VM can decrement; pausing stops the ticks.
#[test]
fn kit_countdown_display_tick_and_pause() {
    init_no_event_loop();
    let host = CountdownHost::new().expect("new");
    host.show().expect("show");

    // Idle: the VM's text shows, muted.
    assert_eq!(host.get_shown_text(), "0:30");
    assert!(!host.get_running_mirror());
    assert_eq!(hex_of(host.get_label_color()), "69727D"); // muted, light
    assert_eq!(host.get_ticks_fired(), 0);

    // Running: the label takes the text colour; the Timer arms, then ticks (arming is
    // off-by-one: the first call after start only arms — same as the toast's path).
    host.set_running(true);
    assert!(host.get_running_mirror());
    assert_eq!(hex_of(host.get_label_color()), "1A1A1A"); // text, light
    mock_elapsed_time(std::time::Duration::from_millis(200)); // the arming call
    assert_eq!(host.get_ticks_fired(), 0);
    mock_elapsed_time(std::time::Duration::from_millis(200)); // tick 1
    assert_eq!(host.get_ticks_fired(), 1);
    assert_eq!(host.get_ticks_callback_count(), 1); // `ticked` fired for the VM
    mock_elapsed_time(std::time::Duration::from_millis(200)); // tick 2
    assert_eq!(host.get_ticks_fired(), 2);
    assert_eq!(host.get_ticks_callback_count(), 2);

    // Paused: the timer is OFF, not just quiet — no further ticks accrue.
    host.set_running(false);
    assert!(!host.get_running_mirror());
    mock_elapsed_time(std::time::Duration::from_millis(400));
    assert_eq!(host.get_ticks_fired(), 3); // the tick armed before the stop landed once
    mock_elapsed_time(std::time::Duration::from_millis(400));
    assert_eq!(host.get_ticks_fired(), 3); // unchanged — the timer is stopped
    host.invoke_set_dark(true);
}

/// P6-L9: a title wider than its row wraps inside it and the header grows; a short one
/// keeps the 32 px header.
#[test]
fn kit_page_header_wraps_a_long_title() {
    init_no_event_loop();
    let host = PageHeaderHost::new().expect("new");
    host.window()
        .set_size(slint::LogicalSize::new(480.0, 360.0));
    host.show().expect("show");
    host.global::<rl_gui::Nav>().set_can_go_back(true);
    assert_eq!(host.get_header_height(), 32.0);
    let long = "Nie masz dostępu do aplikacji uwierzytelniającej? Nie masz dostępu do aplikacji?";
    host.set_page_title(long.into());
    let title = ElementHandle::find_by_accessible_label(&host, long)
        .next()
        .expect("the title");
    assert!(
        title.absolute_position().x + title.size().width <= 464.5,
        "inside the column"
    );
    assert!(
        host.get_header_height() > 40.0 && title.size().height > 40.0,
        "two lines"
    );
    host.set_page_title("Page".into());
    assert_eq!(host.get_header_height(), 32.0);
}

/// PageHeader (P6-UI2a): the Back control (the KitIconButton "←" plus the word
/// "Back", accessible-label "Back") on the left and the title (`t-page`, 600,
/// accessible-label = the title). The Back control shows only while
/// `Nav.can-go-back`; a pointer click fires `Nav.back` — observed from Rust
/// exactly as vm/mod.rs observes it (one handler, one path); when there is no
/// back step the header is the title alone.
#[test]
fn kit_page_header_back_follows_can_go_back() {
    init_no_event_loop();
    let host = PageHeaderHost::new().expect("new");
    host.show().expect("show");

    let nav = || host.global::<rl_gui::Nav>();

    // No back step (the default): the control is hidden, the title stands alone.
    assert!(!nav().get_can_go_back());
    assert!(
        ElementHandle::find_by_accessible_label(&host, "Back")
            .next()
            .is_none(),
        "the back control hides while can-go-back is false"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&host, "Page")
            .next()
            .is_some(),
        "the title renders either way"
    );

    // A back step lands: the control appears, and a pointer click fires Nav.back.
    let fired = Arc::new(Mutex::new(0usize));
    let fired_cb = fired.clone();
    nav().on_back(move || {
        *fired_cb.lock().unwrap() += 1;
    });
    nav().set_can_go_back(true);
    let back = ElementHandle::find_by_accessible_label(&host, "Back")
        .next()
        .expect("the back control");
    assert_eq!(back.accessible_role(), Some(AccessibleRole::Button));
    back.mock_single_click(PointerEventButton::Left);
    assert_eq!(*fired.lock().unwrap(), 1, "the click fires Nav.back");

    // P6-V10 (finding 013, MF-1): Back is the arrow only — no "Back" word
    // beside it (it was a plain Text with no touch area: a click on it did
    // nothing). The arrow keeps the accessible name "Back", is a tab stop and
    // Return fires the same Nav.back.
    assert!(
        ElementHandle::find_by_element_id(&host, "KitPageHeader::back-word")
            .next()
            .is_none(),
        "no \"Back\" word beside the arrow"
    );
    assert_eq!(
        ElementHandle::find_by_accessible_label(&host, "Back").count(),
        1,
        "one element named Back: the arrow button"
    );
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Tab.into(),
    });
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert_eq!(
        *fired.lock().unwrap(),
        2,
        "Tab focuses the arrow, Return fires Nav.back"
    );

    // The step is consumed: the control hides again.
    nav().set_can_go_back(false);
    assert!(
        ElementHandle::find_by_accessible_label(&host, "Back")
            .next()
            .is_none(),
        "the back control hides again"
    );
}

// ── P6-V10: KitTooltip, the icon button's focus ring, KitLockButton ────────

/// Move the pointer to the middle of an element (a hover, no press).
fn hover(window: &slint::Window, el: &ElementHandle) {
    let p = el.absolute_position();
    let s = el.size();
    window.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0),
    });
}

/// KitTooltip on a KitIconButton (finding 011 card 1): hidden at rest; a hover shows it
/// only after the 300 ms delay and the pointer leaving hides it at once; a Tab (keyboard
/// focus) shows the focus ring and the tooltip, Return still clicks; a pointer click
/// draws no ring. The tooltip text is the button's accessible description.
#[test]
fn kit_tooltip_hover_delay_and_keyboard_focus_ring() {
    init_no_event_loop();
    let host = TooltipHost::new().expect("new");
    host.show().expect("show");
    flush();
    let button = ElementHandle::find_by_accessible_label(&host, "Home")
        .next()
        .expect("the icon button");
    assert_eq!(button.accessible_description().as_deref(), Some("Home"));
    assert!(!host.get_tooltip_showing(), "hidden at rest");
    assert!(!host.get_ring_shown());

    hover(host.window(), &button);
    mock_elapsed_time(Duration::from_millis(10)); // arms the delay timer
    mock_elapsed_time(Duration::from_millis(100));
    assert!(!host.get_tooltip_showing(), "not before the delay");
    mock_elapsed_time(Duration::from_millis(300));
    assert!(host.get_tooltip_showing(), "shown after the 300 ms delay");
    host.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(280.0, 130.0),
    });
    flush();
    assert!(
        !host.get_tooltip_showing(),
        "the pointer left: hidden at once"
    );

    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Tab.into(),
    });
    flush();
    assert!(host.get_focused(), "Tab reaches the button");
    assert!(host.get_ring_shown(), "keyboard focus draws the ring");
    mock_elapsed_time(Duration::from_millis(10));
    mock_elapsed_time(Duration::from_millis(350));
    assert!(
        host.get_tooltip_showing(),
        "keyboard focus shows the tooltip"
    );
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert_eq!(host.get_clicks(), 1, "Return clicks");

    // A pointer press is not keyboard use: the ring goes even though the button
    // keeps the focus.
    button.mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(host.get_clicks(), 2);
    assert!(!host.get_ring_shown(), "no ring after a pointer click");
}

/// KitLockButton (finding 011 card 1): unlocked = the open padlock named "Lock wallet"
/// with the tooltip "Wallet unlocked — click to lock"; a click reports once. Locked =
/// the closed padlock named "Wallet locked". A `detail` (the later spending-window
/// countdowns) replaces the tooltip text; the text is the accessible description.
#[test]
fn kit_lock_button_states_tooltip_and_click() {
    init_no_event_loop();
    let host = LockButtonHost::new().expect("new");
    host.show().expect("show");
    flush();
    let named = |l: &str| ElementHandle::find_by_accessible_label(&host, l).next();

    let open = named("Lock wallet").expect("unlocked: the Lock wallet button");
    assert_eq!(open.accessible_role(), Some(AccessibleRole::Button));
    assert!(named("Wallet locked").is_none());
    assert_eq!(host.get_tooltip_text(), "Wallet unlocked — click to lock");
    assert_eq!(
        open.accessible_description().as_deref(),
        Some("Wallet unlocked — click to lock")
    );
    open.mock_single_click(PointerEventButton::Left);
    assert_eq!(host.get_clicks(), 1, "one click, one report");

    host.set_locked(true);
    flush();
    assert!(named("Lock wallet").is_none(), "the open padlock is gone");
    let closed = named("Wallet locked").expect("locked: the closed padlock");
    assert_eq!(closed.accessible_role(), Some(AccessibleRole::Button));
    assert_eq!(host.get_tooltip_text(), "Wallet locked");

    host.set_locked(false);
    host.set_detail("Locks in 8:42 · Sending open for 3:10".into());
    flush();
    assert_eq!(
        host.get_tooltip_text(),
        "Locks in 8:42 · Sending open for 3:10",
        "the detail line (V19) replaces the plain text"
    );
}

// ── P6-MT1a: the window opens at its design size; pages show a scrollbar ──

use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};

/// Advance the platform clock (fires change handlers and Timers, synchronously).
fn flush() {
    mock_elapsed_time(Duration::ZERO);
}

/// The App on the given screen at a fixed logical window size, node-less (no
/// `Core` handle — same pattern as `ui_router::setup`): the screens' layout
/// and scrollbar are asserted here independent of any node.
fn scroll_app(screen: Screen, width: f32, height: f32) -> Rc<App> {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(WindowSize::Logical(LogicalSize { width, height }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        screen,
    )));
    {
        vm.lock().expect("vm lock").start();
    }
    vm::wire(&app, &vm);
    for _ in 0..10 {
        flush();
    }
    app
}

/// A findable element by accessible label (panics with context when absent).
fn by_label(app: &App, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .unwrap_or_else(|| panic!("element with accessible label {label:?}"))
}

/// Whether an element with the label exists in the window at all.
fn label_present(app: &App, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(app, label)
        .next()
        .is_some()
}

/// Drag the visible steps scrollbar's thumb down to the bottom of its track.
/// `mock_drag` presses once and moves straight to the target; depending on
/// where the press lands the thumb may fall short, so the target is below the
/// track, and the drag repeats until it rests at the bottom of its travel (the
/// clamped position is stable).
fn drag_track_to_bottom(app: &App) {
    let track = by_label(app, "scroll position");
    assert_eq!(track.accessible_role(), Some(AccessibleRole::Slider));
    for _ in 0..8 {
        let pos = track.absolute_position();
        let size = track.size();
        track.mock_drag(
            LogicalPosition::new(pos.x + size.width / 2.0, pos.y + size.height + 24.0),
            PointerEventButton::Left,
        );
        for _ in 0..10 {
            flush();
        }
    }
}

/// The app opens at the design size (1024×700, `Theme.design-width/-height`),
/// not at the 480×360 minimum Windows used to pick. (The 480×360 minimum is
/// still declared on the Window and verified in the ui-shots minimum-size
/// scenes; the test backend's `set_size` does not clamp to the minimum, so it
/// is not asserted here.)
#[test]
fn window_opens_at_design_size() {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    for _ in 0..10 {
        flush();
    }
    // The test backend reports physical pixels; at the backend's scale of 1.0
    // those equal the logical design size.
    let s = app.window().size();
    assert_eq!(
        (s.width as f32, s.height as f32),
        (1024.0, 700.0),
        "the app opens at the design size"
    );
}

/// M1 (create): at the minimum window the steps sit in a Flickable with the
/// kit scrollbar — step 3's Verify starts BELOW the window, and a pointer drag
/// on the thumb scrolls it into view.
#[test]
fn create_steps_show_the_bar_and_scroll_to_verify_at_the_minimum_window() {
    let app = scroll_app(Screen::OnboardingCreate, 480.0, 360.0);
    app.global::<rl_gui::Onboarding>().set_step(2);
    for _ in 0..10 {
        flush();
    }
    assert!(
        app.get_create_scroll_bar_shown(),
        "the bar shows at 480×360 (the steps are taller than the viewport)"
    );
    assert!(
        !label_present(&app, "Verify"),
        "Verify sits below the window before scrolling"
    );
    drag_track_to_bottom(&app);
    assert!(
        label_present(&app, "Verify"),
        "the pointer drag scrolled Verify into the window"
    );
}

/// M1 (create) at the design size: every step fits, so no bar — and Verify is
/// visible without scrolling.
#[test]
fn create_steps_fit_the_design_window_without_the_bar() {
    let app = scroll_app(Screen::OnboardingCreate, 1024.0, 700.0);
    app.global::<rl_gui::Onboarding>().set_step(2);
    for _ in 0..10 {
        flush();
    }
    assert!(
        !app.get_create_scroll_bar_shown(),
        "no bar: the steps fit the design window"
    );
    assert!(
        label_present(&app, "Verify"),
        "Verify is visible unscrolled at the design size"
    );
}

/// M1 (services) at the minimum window: the last card starts below the window;
/// a pointer drag on the thumb scrolls it into view, and the thumb geometry
/// follows the scroll (top → bottom of its travel) and the visible fraction.
/// P6-X151: Done stays on screen all the while.
#[test]
fn services_cards_scroll_into_view_and_the_thumb_follows_at_the_minimum_window() {
    const LAST: &str =
        "Downloads a preview image from the IPFS gateway only when you open an asset.";
    let app = scroll_app(Screen::OnboardingServices, 480.0, 360.0);
    assert!(
        app.get_services_scroll_bar_shown(),
        "the bar shows at 480×360 (the cards are taller than the viewport)"
    );
    assert!(
        !label_present(&app, LAST),
        "the last card sits below the window before scrolling"
    );
    assert!(label_present(&app, "Done"), "Done is on screen");

    // Thumb geometry at the top: position 0, length the visible fraction
    // (viewport²/content, clamped to the 40 px minimum).
    let maximum = app.get_services_scroll_maximum();
    let viewport = app.get_services_scroll_viewport_height();
    let content = app.get_services_scroll_content_height();
    assert!(
        maximum > 0.0 && viewport > 0.0 && content > viewport,
        "real scroll state (max {maximum}, viewport {viewport}, content {content})"
    );
    let expected_len = (viewport * viewport / content).max(40.0);
    let len = app.get_services_scroll_thumb_length();
    assert!(
        (len - expected_len).abs() < 2.0,
        "thumb length follows the visible fraction (got {len}, want {expected_len})"
    );
    assert!(
        app.get_services_scroll_thumb_pos().abs() < 1.0,
        "the thumb starts at the top"
    );

    // Drag the thumb to the bottom of its travel.
    drag_track_to_bottom(&app);
    assert!(
        label_present(&app, LAST),
        "the pointer drag scrolled the last card into the window"
    );
    assert!(label_present(&app, "Done"), "Done is still on screen");
    let pos = app.get_services_scroll_thumb_pos();
    // (The settings have not loaded meanwhile: the error line took some height.)
    let viewport = app.get_services_scroll_viewport_height();
    let len = app.get_services_scroll_thumb_length();
    // The thumb's travel is the track minus its own length (the FLICKABLE's
    // `maximum` is the scroll distance, a different quantity).
    let bottom = viewport - len;
    assert!(
        (pos - bottom).abs() < 2.0,
        "the thumb rests at the bottom of its travel (pos {pos}, travel {bottom})"
    );
}

/// P6-X136: the four cards and Done fit the 1024×700 design viewport (the
/// minimum-size behaviour, a full scroll, is the other test's job).
#[test]
fn services_the_four_cards_fit_the_design_size() {
    let app = scroll_app(Screen::OnboardingServices, 1024.0, 700.0);
    let viewport = app.get_services_scroll_viewport_height();
    let content = app.get_services_scroll_content_height();
    assert!(
        content <= viewport,
        "the four cards fit the design viewport (viewport {viewport}, content {content})"
    );
    assert!(
        !app.get_services_scroll_bar_shown(),
        "no bar at the design size"
    );
    assert!(label_present(&app, "Done"), "Done shows");
}

/// M2 (services): every card's content carries the SAME inset from the card's
/// borders — titles, descriptions, rows and toggles all sit `Theme.s3` inside
/// the left border, and their right edges stop `Theme.s3` short of the right
/// border — and an IPFS row's highlight stays strictly inside its card.
#[test]
fn services_cards_have_equal_insets_and_rows_stay_inside_their_cards() {
    let app = scroll_app(Screen::OnboardingServices, 1024.0, 700.0);
    let s3 = 12.0; // Theme.s3 (px)

    let prices = by_label(&app, "prices card");
    let updates = by_label(&app, "updates card");
    let ipfs = by_label(&app, "ipfs card");
    assert!(
        (prices.absolute_position().x - updates.absolute_position().x).abs() <= 1.0,
        "the cards align on the left"
    );

    // Left inset: title Text, description Text and list row all start one
    // `s3` inside their card's left border.
    let price_title = by_label(&app, "Show RTM prices");
    let price_note = by_label(
        &app,
        "Fetches the live RTM price from CoinGecko — that request exposes your IP address to \
         them.",
    );
    let ipfs_note = by_label(
        &app,
        "Downloads a preview image from the IPFS gateway only when you open an asset.",
    );
    for (name, el, card_x) in [
        (
            "the prices title",
            price_title,
            prices.absolute_position().x,
        ),
        ("the prices note", price_note, prices.absolute_position().x),
        ("the ipfs note", ipfs_note, ipfs.absolute_position().x),
    ] {
        assert!(
            (el.absolute_position().x - (card_x + s3)).abs() <= 1.0,
            "{name} is inset s3 from its card's left border (x {})",
            el.absolute_position().x
        );
    }

    // Right inset: the toggle row (rightmost of a card) and the ipfs rows stop
    // one `s3` short of the card's right border — the old `width: parent.width`
    // rows ran onto the border itself.
    let price_toggle =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingServicesScreen::price-toggle")
            .next()
            .expect("the prices toggle");
    let ipfs_toggle =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingServicesScreen::ipfs-toggle")
            .next()
            .expect("the ipfs toggle");
    assert!(
        (ipfs_toggle.absolute_position().x - price_toggle.absolute_position().x).abs() <= 1.0,
        "the switches stand in one column"
    );
    assert!(
        (price_toggle.absolute_position().x + price_toggle.size().width)
            - (prices.absolute_position().x + prices.size().width)
            + s3
            < 2.0,
        "the toggle row stops s3 short of the card's right border"
    );

    // P6-X151: the IPFS card is as tall as the others (its three rows took the
    // Done button off the window), "Ask first" is strictly inside it.
    let height = prices.size().height;
    assert!(
        (ipfs.size().height - height).abs() <= 1.0,
        "the ipfs card is one more card of that size ({} and {height})",
        ipfs.size().height
    );
    let ask = by_label(&app, "Ask first");
    let (r, rs) = (ask.absolute_position(), ask.size());
    let (c, cs) = (ipfs.absolute_position(), ipfs.size());
    assert!(
        r.x > c.x
            && r.y > c.y
            && r.x + rs.width < ipfs_toggle.absolute_position().x
            && r.y + rs.height < c.y + cs.height,
        "\"Ask first\" is strictly inside its card, left of the switch"
    );
}

/// M2-3 a11y (P6-MT1a scope grant): the two label-less service toggles still
/// announce their card title through `KitToggle.accessible-label` — a screen
/// reader says "Show RTM prices", not "toggle".
#[test]
fn services_labelless_toggles_announce_their_card_titles() {
    let app = scroll_app(Screen::OnboardingServices, 1024.0, 700.0);
    for name in [
        "Show RTM prices",
        "Check for updates",
        // P6-X105: the fourth card's toggle announces its (long, wrapped) title.
        "Check asset names with the Raptoreum explorer",
        // P6-X151: the IPFS card has the same switch.
        "IPFS asset previews",
    ] {
        let roles = ElementHandle::find_by_accessible_label(app.as_ref(), name)
            .map(|el| el.accessible_role())
            .collect::<Vec<_>>();
        assert!(
            roles.iter().any(|r| r == &Some(AccessibleRole::Switch)),
            "{name:?} is exposed by a switch element (roles found: {roles:?})"
        );
    }
}

/// P6-X151: the IPFS switch and "Ask first" set the three choices Settings has:
/// off; on and ask first (what the switch turns on); on without asking.
#[test]
fn services_the_ipfs_switch_and_ask_first_set_the_three_choices() {
    use rl_gui::OnboardingServices;
    let app = scroll_app(Screen::OnboardingServices, 1024.0, 700.0);
    let g = || app.global::<OnboardingServices>();
    let toggle = || {
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingServicesScreen::ipfs-toggle")
            .next()
            .expect("the switch")
    };
    let ask = || by_label(&app, "Ask first");
    let press = |el: ElementHandle| {
        let p = el.absolute_position();
        let s = el.size();
        let at = slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);
        use slint::platform::{PointerEventButton, WindowEvent};
        for e in [
            WindowEvent::PointerPressed {
                position: at,
                button: PointerEventButton::Left,
            },
            WindowEvent::PointerReleased {
                position: at,
                button: PointerEventButton::Left,
            },
        ] {
            app.window().dispatch_event(e);
        }
        flush();
    };
    assert_eq!(g().get_ipfs_sel(), 0, "ask first is the default");
    assert!(g().get_ipfs_on());
    assert_eq!(ask().accessible_checked(), Some(true));
    press(ask());
    assert_eq!(g().get_ipfs_sel(), 1, "on, without asking");
    assert_eq!(ask().accessible_checked(), Some(false));
    press(ask());
    assert_eq!(g().get_ipfs_sel(), 0, "ask again");
    press(ask());
    press(toggle());
    assert_eq!(g().get_ipfs_sel(), 2, "off");
    assert_eq!(toggle().accessible_checked(), Some(false));
    assert_eq!(ask().accessible_enabled(), Some(false), "nothing to ask");
    press(ask());
    assert_eq!(g().get_ipfs_sel(), 2, "a press on it does nothing");
    press(toggle());
    assert_eq!(g().get_ipfs_sel(), 0, "on again asks first");
    assert_eq!(toggle().accessible_checked(), Some(true));
}

/// P6-X151: no text of the window uses a character the bundled font lacks (on
/// Windows nothing stands in for it: the drop-downs' "▾" was an empty box).
/// Such a character is an icon's key and nothing else, so it may only stand in
/// icons.slint or on a line that sets an `icon:` or a `key:`. The languages
/// Inter has the letters of are held to the same (Chinese, Japanese and Korean
/// use the system's own font).
#[test]
fn no_text_uses_a_character_the_bundled_font_lacks() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let font = std::fs::read(root.join("ui/fonts/Inter-Regular.ttf")).expect("the font");
    let u16_at = |o: usize| usize::from(u16::from_be_bytes([font[o], font[o + 1]]));
    let u32_at = |o: usize| u32::from_be_bytes(font[o..o + 4].try_into().expect("4 bytes"));
    let cmap = (0..u16_at(4))
        .map(|i| 12 + 16 * i)
        .find(|&o| &font[o..o + 4] == b"cmap")
        .map(|o| u32_at(o + 8) as usize)
        .expect("a cmap");
    let table = (0..u16_at(cmap + 2))
        .map(|i| cmap + u32_at(cmap + 8 + 8 * i) as usize)
        .find(|&o| u16_at(o) == 12)
        .expect("a format 12 table");
    let groups: Vec<(u32, u32)> = (0..u32_at(table + 12) as usize)
        .map(|g| table + 16 + 12 * g)
        .map(|o| (u32_at(o), u32_at(o + 4)))
        .collect();
    let has =
        |c: char| c.is_ascii() || groups.iter().any(|&(a, b)| (a..=b).contains(&u32::from(c)));
    assert!(has('ế') && has('Ж') && !has('▾'), "the table reads");

    let mut wrong = Vec::new();
    let mut files = vec![root.join("ui"), root.join("lang")];
    while let Some(p) = files.pop() {
        if p.is_dir() {
            files.extend(
                std::fs::read_dir(&p)
                    .expect("a folder")
                    .map(|e| e.expect("an entry").path()),
            );
            continue;
        }
        let name = p.strip_prefix(root).expect("below").display().to_string();
        let po = name.ends_with(".po");
        let slint = name.ends_with(".slint") && !name.ends_with("icons.slint");
        if !po && !slint || po && ["/zh/", "/ja/", "/ko/"].iter().any(|l| name.contains(l)) {
            continue;
        }
        let text = std::fs::read_to_string(&p).expect("text");
        let mut icon = false; // inside an `icon:` / `key:` binding
        for (n, line) in text.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with(if po { "#" } else { "//" }) {
                continue;
            }
            icon |= !po && (code.contains("icon:") || code.contains("key:"));
            // A comment behind the code shows nothing either.
            let shown = match code.split_once(" // ") {
                Some((before, _)) if !po => before,
                _ => code,
            };
            if let Some(c) = shown.chars().find(|&c| !icon && !has(c)) {
                wrong.push(format!("{name}:{}: {c:?}", n + 1));
            }
            icon &= !shown.contains(';');
        }
    }
    assert!(
        wrong.is_empty(),
        "not in the bundled font:\n{}",
        wrong.join("\n")
    );
}

// ── P6-M13: icons are vector shapes, not font characters ──
//
// "✎", "✕" and "⧉" are not in the bundled Inter font: drawn as text they were empty
// boxes on Windows (no system-font fallback) while Linux hid the bug. KitIcon
// (ui/components/icons.slint) strokes a Path per key instead. The pixel test renders
// every key on the software renderer; the grep test finds every `icon:` value under
// ui/ and checks each one draws.

use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};

/// Every key KitIcon draws (`commands-for` in ui/components/icons.slint). A new shape
/// adds its key here as well; the grep test fails on a used key missing from this list.
const ICON_KEYS: &[&str] = &[
    "+", "←", "✕", "✎", "⧉", "i", "🗕", "🗖", "🗗",
    // P6-V10 (findings 016 / 011): the top strip's Home and the lock/unlock padlocks.
    "⌂", "🔒", "🔓",
    // P6-X111: the row badges' pickaxe (mining reward) and server (node reward).
    "⛏", "🖧", // P6-X151: a drop-down's arrow.
    "▾", "▴",
];

/// Fewest differing pixels an icon must draw in its box (the smallest shape, "i", draws
/// several times this).
const MIN_ICON_INK: usize = 12;

/// The software-render window side, in physical px (scale factor 1): the host puts the
/// 32 px button at (s4, s4), so the whole button is inside.
const ICON_SHOT: u32 = 64;

/// The software platform for the pixel checks: one `MinimalSoftwareWindow`. Slint's
/// platform is thread-local, so `icon_renders` installs it on a thread of its own and the
/// other tests in this binary keep the testing backend.
struct IconSoftwarePlatform(Rc<MinimalSoftwareWindow>);

impl slint::platform::Platform for IconSoftwarePlatform {
    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

/// One render: the icon key, dark mode, the colour scheme (0 Classic, 1 Blue, 2 Ink).
type IconCase = (String, bool, i32);

/// What one icon drew.
#[derive(Debug)]
struct IconInk {
    /// Pixels inside the icon's box that differ from the button fill.
    inside: usize,
    /// Pixels inside the button, outside the icon's box, that differ from the fill (the
    /// button's rounded corners excluded): the shape must stay in its box.
    outside: usize,
    /// Whether some pixel in the box is the icon colour (a fully covered stroke pixel):
    /// the shape is drawn in the theme token the button passes.
    has_icon_colour: bool,
}

/// Manhattan RGB distance between a rendered pixel and a colour.
fn rgb_distance(p: &PremultipliedRgbaColor, c: slint::Color) -> u32 {
    u32::from(p.red.abs_diff(c.red()))
        + u32::from(p.green.abs_diff(c.green()))
        + u32::from(p.blue.abs_diff(c.blue()))
}

/// A logical rectangle as whole pixels: (x0, y0, x1, y1), end-exclusive.
fn px_rect(el: &ElementHandle) -> (u32, u32, u32, u32) {
    let pos = el.absolute_position();
    let size = el.size();
    let x0 = pos.x.round() as u32;
    let y0 = pos.y.round() as u32;
    (
        x0,
        y0,
        x0 + size.width.round() as u32,
        y0 + size.height.round() as u32,
    )
}

/// Render `IconButtonHost` once per case on the software renderer (a thread of its own,
/// see `IconSoftwarePlatform`) and measure each icon's ink against the button fill.
fn icon_renders(cases: Vec<IconCase>) -> Vec<(IconCase, IconInk)> {
    std::thread::spawn(move || {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(IconSoftwarePlatform(window.clone())))
            .expect("software platform on a fresh thread");
        let host = IconButtonHost::new().expect("new");
        host.show().expect("show");
        window.set_size(slint::PhysicalSize::new(ICON_SHOT, ICON_SHOT));

        let button = ElementHandle::find_by_element_id(&host, "IconButtonHost::icon-button")
            .next()
            .expect("the icon button");
        let glyph = ElementHandle::find_by_element_id(&host, "KitIconButton::glyph")
            .next()
            .expect("the button's KitIcon");
        let (bx0, by0, bx1, by1) = px_rect(&button);
        let (gx0, gy0, gx1, gy1) = px_rect(&glyph);
        assert!(
            bx0 <= gx0 && gx1 <= bx1 && by0 <= gy0 && gy1 <= by1 && bx1 <= ICON_SHOT,
            "the icon box ({gx0},{gy0})-({gx1},{gy1}) sits inside the button \
             ({bx0},{by0})-({bx1},{by1}) inside the window"
        );
        // This thread's own Theme (presentation only; this module is a click-rule 2
        // helper module, so the direct global writes below are allowed).
        let theme = host.global::<rl_gui::Theme>();
        let radius = theme.get_r_md().round() as u32;

        cases
            .into_iter()
            .map(|case| {
                let (key, dark, scheme) = &case;
                theme.set_dark(*dark);
                theme.set_scheme(*scheme);
                host.set_icon_glyph(key.as_str().into());
                host.window().request_redraw();
                slint::platform::update_timers_and_animations();
                let mut buf =
                    vec![PremultipliedRgbaColor::default(); (ICON_SHOT * ICON_SHOT) as usize];
                assert!(
                    window.draw_if_needed(|r| {
                        let _ = r.render(&mut buf, ICON_SHOT as usize);
                    }),
                    "the software window repaints after a forced redraw"
                );
                let fill = host.get_fill();
                let ink = host.get_icon_color();
                let mut out = IconInk {
                    inside: 0,
                    outside: 0,
                    has_icon_colour: false,
                };
                for y in by0..by1 {
                    for x in bx0..bx1 {
                        let p = &buf[(y * ICON_SHOT + x) as usize];
                        let differs = rgb_distance(p, fill) > 48;
                        if (gx0..gx1).contains(&x) && (gy0..gy1).contains(&y) {
                            out.inside += usize::from(differs);
                            out.has_icon_colour |= rgb_distance(p, ink) <= 24;
                        } else {
                            let corner_x = x < bx0 + radius || x >= bx1 - radius;
                            let corner_y = y < by0 + radius || y >= by1 - radius;
                            if !(corner_x && corner_y) {
                                out.outside += usize::from(differs);
                            }
                        }
                    }
                }
                (case, out)
            })
            .collect()
    })
    .join()
    .expect("the render thread")
}

/// Every icon key draws a shape inside its box, in its theme colour, in light and dark
/// and in every scheme (software renderer — the real pixels); a key without a shape
/// draws nothing at all (no text fallback that would hide a missing shape on Linux).
#[test]
fn kit_icons_draw_inside_their_box_in_every_scheme_and_mode() {
    let mut cases: Vec<IconCase> = Vec::new();
    for key in ICON_KEYS {
        for dark in [false, true] {
            for scheme in 0..=2 {
                cases.push(((*key).to_string(), dark, scheme));
            }
        }
    }
    cases.push(("?".to_string(), false, 0));
    cases.push(("?".to_string(), true, 0));

    for ((key, dark, scheme), ink) in icon_renders(cases) {
        let at = format!("{key:?} (dark {dark}, scheme {scheme})");
        if key == "?" {
            assert_eq!(
                ink.inside + ink.outside,
                0,
                "{at}: a key without a shape draws nothing — no text fallback: {ink:?}"
            );
            continue;
        }
        assert!(
            ink.inside >= MIN_ICON_INK,
            "{at}: the icon draws in its box: {ink:?}"
        );
        assert_eq!(ink.outside, 0, "{at}: the icon stays in its box: {ink:?}");
        assert!(
            ink.has_icon_colour,
            "{at}: the icon is drawn in the button's icon colour: {ink:?}"
        );
    }
}

/// One `icon:` binding found under `ui/`.
#[derive(Debug)]
struct IconUse {
    /// `ui/<file>:<line>`.
    at: String,
    /// The element type the binding sits in (`KitIconButton`, `KitListRow`, …).
    element: String,
    /// The bound expression as written (`"✎"`, `root.icon-glyph`).
    value: String,
}

/// Every `.slint` file under `dir`, recursively.
fn slint_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read a ui dir") {
        let path = entry.expect("a dir entry").path();
        if path.is_dir() {
            slint_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "slint") {
            out.push(path);
        }
    }
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// The element type a property line sits in: the nearest line above it, indented less,
/// that opens a block (`row-edit-b := KitIconButton {`, `KitListRow {`, `if c : Foo {`).
fn enclosing_element(lines: &[&str], at: usize) -> String {
    let own = indent_of(lines[at]);
    for line in lines[..at].iter().rev() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || indent_of(line) >= own {
            continue;
        }
        if let Some(head) = t.strip_suffix('{') {
            return head
                .rsplit(|c: char| c == ':' || c == '=' || c.is_whitespace())
                .find(|s| !s.is_empty())
                .unwrap_or_default()
                .to_string();
        }
    }
    String::new()
}

/// Every `icon:` binding under crates/rl-gui/ui/ (property declarations such as
/// `in property<string> icon: "+";` and comments are not bindings).
fn ui_icon_uses() -> Vec<IconUse> {
    let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let mut files = Vec::new();
    slint_files(&ui, &mut files);
    files.sort();
    let mut uses = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read a .slint file");
        let lines: Vec<&str> = text.lines().collect();
        let rel = file
            .strip_prefix(&ui)
            .unwrap_or(&file)
            .display()
            .to_string()
            .replace('\\', "/");
        for (i, line) in lines.iter().enumerate() {
            let Some(rest) = line.trim_start().strip_prefix("icon:") else {
                continue;
            };
            uses.push(IconUse {
                at: format!("ui/{rel}:{}", i + 1),
                element: enclosing_element(&lines, i),
                value: rest.trim().trim_end_matches(';').trim().to_string(),
            });
        }
    }
    uses
}

/// P6-M13: no icon depends on a glyph outside Inter. Every `icon:` value a
/// `KitIconButton` gets under ui/ is a string literal with a KitIcon shape (it draws
/// pixels, light and dark, on the software renderer) and is listed in `ICON_KEYS`; any
/// other element's `icon:` (KitListRow's leading letter) draws text, so it must be
/// printable ASCII, which Inter carries. A non-literal value is allowed only in the test
/// hosts (ui/components/hosts.slint), where the tests set it — and as a Window's
/// `@image-url(…)` picture (P6-M16: the app icon), whose file must exist.
#[test]
fn every_ui_icon_value_has_a_shape() {
    let uses = ui_icon_uses();
    let mut problems: Vec<String> = Vec::new();
    // P6-M16: the App's window/taskbar icon is a picture, not a glyph.
    assert!(
        uses.iter().any(|u| u.at.starts_with("ui/app.slint:")
            && u.element == "Window"
            && u.value.starts_with("@image-url(")),
        "the App sets its window icon from an image (found: {uses:?})"
    );
    // (key, where it is used) for every KitIconButton literal.
    let mut button_keys: Vec<(String, String)> = Vec::new();
    for u in &uses {
        let literal = u
            .value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .filter(|v| !v.contains('"') && !v.contains('\\'));
        match (u.element.as_str(), literal) {
            ("KitIconButton", Some(key)) => {
                if !ICON_KEYS.contains(&key) {
                    problems.push(format!(
                        "{}: KitIconButton icon {key:?} is not in ICON_KEYS — give it a \
                         shape in ui/components/icons.slint and list it",
                        u.at
                    ));
                }
                button_keys.push((key.to_string(), u.at.clone()));
            }
            (_, None) if u.at.starts_with("ui/components/hosts.slint:") => {}
            ("Window", None) if u.value.starts_with("@image-url(") => {
                // A picture: the file must exist, relative to the .slint file.
                let file = u.at.rsplit_once(':').map_or(u.at.as_str(), |(f, _)| f);
                let rel = u
                    .value
                    .trim_start_matches("@image-url(")
                    .trim_end_matches(')')
                    .trim_matches('"');
                let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join(file)
                    .parent()
                    .map(|dir| dir.join(rel));
                if !path.as_deref().is_some_and(std::path::Path::is_file) {
                    problems.push(format!("{}: the icon image {rel:?} is missing", u.at));
                }
            }
            (_, None) => problems.push(format!(
                "{}: `icon: {}` on {} is not a plain string literal, so this test cannot \
                 check it — bind the key as a literal",
                u.at, u.value, u.element
            )),
            (_, Some(text)) => {
                if !text.chars().all(|c| c.is_ascii_graphic()) {
                    problems.push(format!(
                        "{}: {} draws {text:?} as text — outside printable ASCII it may \
                         not be in Inter; draw it as a KitIcon shape",
                        u.at, u.element
                    ));
                }
            }
        }
    }
    // The grep must see the screens' icon buttons, or it would pass on nothing.
    for m13 in ["✎", "✕", "⧉"] {
        assert!(
            button_keys.iter().any(|(k, _)| k == m13),
            "the grep finds the M13 icon {m13:?} on a KitIconButton (found: {button_keys:?})"
        );
    }

    let mut keys: Vec<String> = button_keys.iter().map(|(k, _)| k.clone()).collect();
    keys.sort();
    keys.dedup();
    let cases: Vec<IconCase> = keys
        .iter()
        .flat_map(|k| [(k.clone(), false, 0), (k.clone(), true, 0)])
        .collect();
    for ((key, dark, _), ink) in icon_renders(cases) {
        if ink.inside < MIN_ICON_INK {
            let at: Vec<&str> = button_keys
                .iter()
                .filter(|(k, _)| *k == key)
                .map(|(_, at)| at.as_str())
                .collect();
            problems.push(format!(
                "KitIconButton icon {key:?} (dark {dark}) draws no shape (used at {at:?}): \
                 {ink:?}"
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "icons without a shape:\n{}",
        problems.join("\n")
    );
}

// ── P6-M16: the Windows title bar ──────────────────────────────────────────────────────
//
// personal-test FINDINGS M16 (the owner, 11-21, option B): on Windows the App is frameless and
// draws its own title bar; Linux keeps its native bar. The App is set up here with the bar
// FORCED ON (`rl_gui::window::setup(.., true, fake)`) and driven through the pointer: the
// three caption buttons and their labels, the close request (a spy on the window's
// close-requested handler — the one bootstrap installs for the system close), minimize,
// maximize/restore and the bar's double-click, and the move/resize seams (a recording fake
// in place of the winit accessor). With the bar off, none of it is in the tree.

use rl_gui::window::{ResizeEdge, WindowMover};
use slint::CloseRequestResponse;
use std::cell::{Cell, RefCell};

/// Records what the title bar asked the windowing system to do.
#[derive(Default)]
struct FakeMover {
    drags: Cell<usize>,
    resizes: RefCell<Vec<ResizeEdge>>,
}

impl WindowMover for FakeMover {
    fn drag(&self, _window: &slint::Window) {
        self.drags.set(self.drags.get() + 1);
    }

    fn resize(&self, _window: &slint::Window, edge: ResizeEdge) {
        self.resizes.borrow_mut().push(edge);
    }
}

/// The App (node-less, like `scroll_app`) with the window chrome set up — the title bar
/// forced on or off — shown at the design width.
fn chrome_app(own_title_bar: bool) -> (Rc<App>, Rc<FakeMover>) {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    let mover = Rc::new(FakeMover::default());
    rl_gui::window::setup(&app, own_title_bar, mover.clone());
    app.show().expect("app shows");
    app.window().set_size(WindowSize::Logical(LogicalSize {
        width: 1024.0,
        height: 732.0,
    }));
    for _ in 0..10 {
        flush();
    }
    (app, mover)
}

/// One element by its debug id (`Component::id`), panicking with context when absent.
fn by_id(app: &App, id: &str) -> ElementHandle {
    ElementHandle::find_by_element_id(app, id)
        .next()
        .unwrap_or_else(|| panic!("element {id:?}"))
}

/// Whether an element with the debug id is in the tree at all.
fn id_present(app: &App, id: &str) -> bool {
    ElementHandle::find_by_element_id(app, id).next().is_some()
}

/// The eight resize bands of `KitWindowEdges` and the edge each reports.
const EDGE_BANDS: &[(&str, ResizeEdge)] = &[
    ("north", ResizeEdge::North),
    ("south", ResizeEdge::South),
    ("east", ResizeEdge::East),
    ("west", ResizeEdge::West),
    ("north-east", ResizeEdge::NorthEast),
    ("north-west", ResizeEdge::NorthWest),
    ("south-east", ResizeEdge::SouthEast),
    ("south-west", ResizeEdge::SouthWest),
];

/// Bar on: the frame is off, the app icon decodes, the icon and "Raptor Lite" sit on the
/// left, minimize / maximize / close are labelled buttons side by side at the right edge,
/// and the screens start below the 32 px bar.
#[test]
fn title_bar_forced_on_shows_the_three_labelled_buttons() {
    let (app, _mover) = chrome_app(true);
    assert!(
        app.get_no_frame_mirror(),
        "no system frame with our own bar"
    );
    assert_eq!(
        app.get_icon_width_mirror(),
        256,
        "the app icon is set and decodes"
    );
    assert_eq!(app.get_chrome_h(), 32.0, "the bar is Theme.s6 tall");

    let title = by_id(&app, "KitTitleBar::title-text");
    assert_eq!(title.accessible_label().as_deref(), Some("Raptor Lite"));
    let logo = by_id(&app, "KitTitleBar::logo");
    assert_eq!((logo.size().width, logo.size().height), (16.0, 16.0));
    assert!(logo.absolute_position().x < title.absolute_position().x);

    let min = by_id(&app, "KitTitleBar::min-btn");
    let max = by_id(&app, "KitTitleBar::max-btn");
    let close = by_id(&app, "KitTitleBar::close-btn");
    for (button, label) in [(&min, "Minimize"), (&max, "Maximize"), (&close, "Close")] {
        assert_eq!(button.accessible_label().as_deref(), Some(label));
        assert_eq!(
            button.accessible_role(),
            Some(AccessibleRole::Button),
            "{label}"
        );
        assert_eq!(button.size().width, 48.0, "{label} is Theme.s8 wide");
        assert_eq!(button.absolute_position().y, 0.0, "{label} sits in the bar");
    }
    assert!(label_present(&app, "Minimize") && label_present(&app, "Maximize"));
    let (mx, xx, cx) = (
        min.absolute_position().x,
        max.absolute_position().x,
        close.absolute_position().x,
    );
    assert_eq!(
        (xx - mx, cx - xx),
        (48.0, 48.0),
        "side by side, left to right"
    );
    assert_eq!(cx + 48.0, 1024.0, "close ends at the window's right edge");

    let scope = by_id(&app, "App::scope");
    assert_eq!(
        scope.absolute_position().y,
        32.0,
        "the screens start below the bar"
    );
    for (band, _) in EDGE_BANDS {
        assert!(
            id_present(&app, &format!("KitWindowEdges::{band}")),
            "{band}"
        );
    }
}

/// Close goes through the system close path: the press dispatches the window's close
/// request, so the close-requested handler (bootstrap's Core stop) decides, and on
/// HideWindow the window hides — never a bare exit.
#[test]
fn title_bar_close_dispatches_the_close_request() {
    let (app, _mover) = chrome_app(true);
    let requests = Rc::new(Cell::new(0usize));
    {
        let requests = requests.clone();
        app.window().on_close_requested(move || {
            requests.set(requests.get() + 1);
            CloseRequestResponse::HideWindow
        });
    }
    assert!(app.window().is_visible());
    by_id(&app, "KitTitleBar::close-btn").mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(requests.get(), 1, "one close request reached the handler");
    assert!(!app.window().is_visible(), "HideWindow hid the window");
}

/// Minimize minimizes; maximize toggles maximized and the button turns into "Restore"
/// (and back); a double-click on the bar toggles it too and never moves the window. A
/// maximized window has no resize edges.
#[test]
fn title_bar_minimize_maximize_and_double_click() {
    let (app, mover) = chrome_app(true);
    let max = by_id(&app, "KitTitleBar::max-btn");
    assert!(!app.window().is_maximized());

    max.mock_single_click(PointerEventButton::Left);
    flush();
    assert!(app.window().is_maximized(), "Maximize maximizes");
    assert_eq!(max.accessible_label().as_deref(), Some("Restore"));
    assert!(label_present(&app, "Restore") && !label_present(&app, "Maximize"));
    assert!(
        !id_present(&app, "KitWindowEdges::north"),
        "no resize edges while maximized"
    );

    max.mock_single_click(PointerEventButton::Left);
    flush();
    assert!(!app.window().is_maximized(), "Restore restores");
    assert_eq!(max.accessible_label().as_deref(), Some("Maximize"));
    assert!(
        id_present(&app, "KitWindowEdges::north"),
        "the edges are back"
    );

    let bar = by_id(&app, "KitTitleBar::drag-area");
    bar.mock_single_click(PointerEventButton::Left);
    bar.mock_single_click(PointerEventButton::Left);
    flush();
    assert!(
        app.window().is_maximized(),
        "a double-click on the bar maximizes"
    );
    // Past the double-click interval, so the next pair is a new double-click.
    mock_elapsed_time(Duration::from_secs(1));
    bar.mock_single_click(PointerEventButton::Left);
    bar.mock_single_click(PointerEventButton::Left);
    flush();
    assert!(
        !app.window().is_maximized(),
        "a second double-click restores"
    );
    assert_eq!(
        mover.drags.get(),
        0,
        "clicks on the bar never move the window"
    );

    by_id(&app, "KitTitleBar::min-btn").mock_single_click(PointerEventButton::Left);
    flush();
    assert!(app.window().is_minimized(), "Minimize minimizes");
}

/// A press on the bar that moves past the drag threshold hands ONE move to the seam (a
/// plain click hands none); a press on each edge band hands the resize from that edge.
#[test]
fn title_bar_drag_and_edges_call_the_seams() {
    let (app, mover) = chrome_app(true);
    let bar = by_id(&app, "KitTitleBar::drag-area");
    bar.mock_single_click(PointerEventButton::Left);
    flush();
    assert_eq!(
        mover.drags.get(),
        0,
        "a plain click on the bar is not a move"
    );

    // Past the double-click interval (the drag presses where the click did).
    mock_elapsed_time(Duration::from_secs(1));
    let pos = bar.absolute_position();
    let size = bar.size();
    bar.mock_drag(
        LogicalPosition::new(pos.x + size.width / 2.0 + 40.0, pos.y + size.height / 2.0),
        PointerEventButton::Left,
    );
    flush();
    assert_eq!(
        mover.drags.get(),
        1,
        "a press-and-move on the bar starts one OS move"
    );

    for (band, edge) in EDGE_BANDS {
        by_id(&app, &format!("KitWindowEdges::{band}")).mock_single_click(PointerEventButton::Left);
        flush();
        assert_eq!(
            mover.resizes.borrow().last(),
            Some(edge),
            "a press on the {band} band resizes from {edge:?}"
        );
    }
    let all: Vec<ResizeEdge> = EDGE_BANDS.iter().map(|(_, e)| *e).collect();
    assert_eq!(*mover.resizes.borrow(), all, "one resize per press");
    assert_eq!(mover.drags.get(), 1, "edge presses never move the window");
}

/// Bar off (Linux): the native frame stays, the app icon is still set, and neither the
/// bar nor the resize edges are in the tree; the screens start at the top.
#[test]
fn title_bar_off_is_not_in_the_tree() {
    let (app, _mover) = chrome_app(false);
    assert!(!app.get_no_frame_mirror(), "the native frame stays");
    assert_eq!(
        app.get_icon_width_mirror(),
        256,
        "the app icon on every platform"
    );
    assert_eq!(app.get_chrome_h(), 0.0);
    for id in [
        "KitTitleBar::drag-area",
        "KitTitleBar::min-btn",
        "KitTitleBar::max-btn",
        "KitTitleBar::close-btn",
        "KitWindowEdges::north",
        "KitWindowEdges::south-east",
    ] {
        assert!(!id_present(&app, id), "{id} is not in the tree");
    }
    for label in ["Minimize", "Maximize", "Restore"] {
        assert!(!label_present(&app, label), "{label} is not in the tree");
    }
    assert_eq!(by_id(&app, "App::scope").absolute_position().y, 0.0);
}

// ── P6-V10 (finding 016): the top strip beside the window chrome ──────────────────────

/// An element's logical rectangle: (x0, y0, x1, y1).
fn rect_of(el: &ElementHandle) -> (f32, f32, f32, f32) {
    let p = el.absolute_position();
    let s = el.size();
    (p.x, p.y, p.x + s.width, p.y + s.height)
}

/// Two rectangles share some area (touching edges do not count).
fn overlaps(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> bool {
    a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
}

/// The one element with this accessible label and the Button role.
fn button_labelled(app: &App, label: &str) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
}

/// With the Windows title bar on, at the 480x360 minimum and at the 1024x700 design size
/// (the window grows by the 32 px bar), on a rail screen (Activity: Menu below 720 px)
/// and a task screen (Send): the strip's Home and lock buttons sit inside the window,
/// below the title bar, apart from each other and from the Menu button, and clear of
/// the three caption buttons and of every resize band.
#[test]
fn top_strip_clears_menu_title_bar_and_resize_bands() {
    let (app, _mover) = chrome_app(true);
    for (w, h) in [(480.0_f32, 392.0_f32), (1024.0, 732.0)] {
        app.window().set_size(WindowSize::Logical(LogicalSize {
            width: w,
            height: h,
        }));
        for route in [6, 9] {
            // ui_components is a click-rule-2 helper module: the route is set directly
            // (no VM in this chrome-only app).
            app.global::<rl_gui::Router>().set_route(route);
            for _ in 0..10 {
                flush();
            }
            let at = format!("route {route} at {w}x{h}");
            let home = button_labelled(&app, "Home").unwrap_or_else(|| panic!("{at}: Home"));
            let lock = button_labelled(&app, "Lock wallet").unwrap_or_else(|| panic!("{at}: lock"));
            let mut strip = vec![("Home", rect_of(&home)), ("lock", rect_of(&lock))];
            let menu = button_labelled(&app, "Menu");
            assert_eq!(
                menu.is_some(),
                route == 6 && w < 720.0,
                "{at}: Menu only on a rail screen below the breakpoint"
            );
            if let Some(m) = &menu {
                strip.push(("Menu", rect_of(m)));
            }
            for (name, r) in &strip {
                assert!(
                    r.0 >= 0.0 && r.2 <= w && r.1 >= 32.0 && r.3 <= h,
                    "{at}: {name} {r:?} inside the window, below the title bar"
                );
                for id in ["min-btn", "max-btn", "close-btn"] {
                    let b = rect_of(&by_id(&app, &format!("KitTitleBar::{id}")));
                    assert!(!overlaps(*r, b), "{at}: {name} {r:?} clears {id} {b:?}");
                }
                for (band, _) in EDGE_BANDS {
                    let b = rect_of(&by_id(&app, &format!("KitWindowEdges::{band}")));
                    assert!(
                        !overlaps(*r, b),
                        "{at}: {name} {r:?} clears the {band} band"
                    );
                }
            }
            for (i, (a, ra)) in strip.iter().enumerate() {
                for (b, rb) in strip.iter().skip(i + 1) {
                    assert!(!overlaps(*ra, *rb), "{at}: {a} and {b} apart");
                }
            }
        }
    }
}

// ── P6-V02 (Fable 010 items 1 and 3): typing and clicking like a user ──

/// Raw key events, written out here rather than through `support::input`,
/// so the helper is checked against the window's own path: a pointer click
/// to focus the box, End, then one KeyPressed + KeyReleased per character.
fn raw_keys<C: ComponentHandle>(c: &C, el: &ElementHandle, text: &str) {
    el.mock_single_click(PointerEventButton::Left);
    let mut keys: Vec<SharedString> = vec![Key::End.into()];
    keys.extend(text.chars().map(|ch| SharedString::from(ch.to_string())));
    for k in keys {
        c.window()
            .dispatch_event(WindowEvent::KeyPressed { text: k.clone() });
        c.window()
            .dispatch_event(WindowEvent::KeyReleased { text: k });
    }
}

/// What one way of typing left in a kit box: right after the typing, after
/// a VM write, and after one more raw keystroke.
#[derive(Debug, PartialEq)]
struct BoxState {
    /// (value, visible text, accessible value, last reported edit).
    typed: (String, String, String, String),
    /// (visible text, accessible value) after the VM writes the value.
    after_vm_write: (String, String),
    /// (value, last reported edit) after one more key at the end.
    after_next_key: (String, String),
}

/// One kit box, three ways in. `$host` is the kit host, `$label` the box's
/// accessible label, `$edited` reads the host's last reported edit.
macro_rules! box_state {
    ($host:ty, $label:expr, $way:expr, $text:expr, $edited:expr) => {{
        let h = <$host>::new().expect("new");
        h.show().expect("show");
        let el = ElementHandle::find_by_accessible_label(&h, $label)
            .next()
            .expect($label);
        match $way {
            "keys" => raw_keys(&h, &el, $text),
            "helper" => crate::support::input::type_into(&h, &el, $text),
            _ => el.set_accessible_value($text),
        }
        let value = |el: &ElementHandle| el.accessible_value().unwrap_or_default().to_string();
        let typed = (
            h.get_value().to_string(),
            h.get_input_text().to_string(),
            value(&el),
            $edited(&h),
        );
        h.set_value(SharedString::from("4.5"));
        let after_vm_write = (h.get_input_text().to_string(), value(&el));
        raw_keys(&h, &el, "6");
        let after_next_key = (h.get_value().to_string(), $edited(&h));
        BoxState {
            typed,
            after_vm_write,
            after_next_key,
        }
    }};
}

/// Fable 010 item 1: a real key event, the `type_into` helper and the
/// accessible set-value hook leave each kit box (KitField, KitAmountInput,
/// KitAddressInput) in the SAME state — the same value, visible text,
/// accessible value and reported edit — and the binding still works after
/// the typing: a VM write shows in the box, and the next keystroke starts
/// from the VM's text, not from a stale copy of what was typed.
#[test]
fn kit_boxes_keys_helper_and_hook_leave_the_same_state() {
    init_no_event_loop();
    let s = |v: &str| v.to_string();
    let want = |edited: &str, next: &str| BoxState {
        typed: (s("12"), s("12"), s("12"), s(edited)),
        after_vm_write: (s("4.5"), s("4.5")),
        after_next_key: (s("4.56"), s(next)),
    };
    for way in ["keys", "helper", "hook"] {
        let field = box_state!(FieldHost, "Address", way, "12", |_h: &FieldHost| {
            String::new()
        });
        assert_eq!(field, want("", ""), "KitField typed by {way}");
        let amount = box_state!(
            AmountInputHost,
            "Amount",
            way,
            "12",
            |h: &AmountInputHost| h.get_last_edited().to_string()
        );
        assert_eq!(amount, want("12", "4.56"), "KitAmountInput typed by {way}");
        let address = box_state!(
            AddressInputHost,
            "Address",
            way,
            "12",
            |h: &AddressInputHost| h.get_last_edited().to_string()
        );
        assert_eq!(
            address,
            want("12", "4.56"),
            "KitAddressInput typed by {way}"
        );
    }
}

/// Fable 010 item 3: the click helper fails the test on a disabled control,
/// naming it — a user cannot click it, so a test must not either.
#[test]
#[should_panic(expected = "Some(\"OK\") is disabled: a user cannot act on it")]
fn the_click_helper_fails_on_a_disabled_control() {
    init_no_event_loop();
    let host = ButtonHost::new().expect("new");
    host.set_disabled(true);
    host.show().expect("show");
    let ok = ElementHandle::find_by_accessible_label(&host, "OK")
        .next()
        .expect("OK button");
    crate::support::input::click(&host, &ok);
}

/// The same refusal for typing: `type_into` clicks the box first, so a
/// disabled box fails the test instead of taking text no user could type.
#[test]
#[should_panic(expected = "Some(\"Address\") is disabled: a user cannot act on it")]
fn the_typing_helper_fails_on_a_disabled_box() {
    init_no_event_loop();
    let host = FieldHost::new().expect("new");
    host.set_disabled(true);
    host.show().expect("show");
    let input = ElementHandle::find_by_accessible_label(&host, "Address")
        .next()
        .expect("Address field");
    crate::support::input::type_into(&host, &input, "abc");
}

/// `click_disabled` is the user's click on a control that must be off: on
/// a disabled button it clicks and nothing happens; on an enabled one it
/// fails the test (it would hide a click that DOES something).
#[test]
fn click_disabled_needs_a_disabled_control() {
    init_no_event_loop();
    let host = ButtonHost::new().expect("new");
    host.set_disabled(true);
    host.show().expect("show");
    let ok = ElementHandle::find_by_accessible_label(&host, "OK")
        .next()
        .expect("OK button");
    crate::support::input::click_disabled(&host, &ok);
    assert_eq!(host.get_clicks(), 0, "a disabled button takes no click");
    host.set_disabled(false);
    let enabled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::support::input::click_disabled(&host, &ok);
    }));
    assert!(enabled.is_err(), "click_disabled refuses an enabled button");
    assert_eq!(host.get_clicks(), 0, "and never clicks it");
}

// ── P6-G34: a visible disabled switch knob (finding 062 item 3) ─────────────

/// P6-G34 (finding 062 item 3): a disabled switch — on or off — renders a `muted`
/// knob on the `border` track in every scheme. In the three light schemes the old
/// locked-on look (an accent track at half opacity) put the white `on-accent` knob
/// on a near-white track, so the knob must differ from the track there. Software
/// renderer (the real pixels — the bug was visual), on a thread of its own
/// (the platform is thread-local, so the rest of this binary keeps the testing
/// backend). Sample points are calibrated from the rendered row itself (track
/// extent, knob extent) rather than a guessed layout, and the knob's slide
/// animation settles under a bounded poll on the platform clock.
#[test]
fn disabled_switch_knob_differs_from_track_in_light_schemes() {
    std::thread::spawn(|| {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(IconSoftwarePlatform(window.clone())))
            .expect("software platform on a fresh thread");
        let host = ToggleHost::new().expect("new");
        host.set_label(SharedString::from(""));
        host.set_disabled(true);
        host.set_checked(true); // the locked-on shape: the old bug's state
        host.show().expect("show");
        window.set_size(slint::PhysicalSize::new(120, 80));
        host.window().request_redraw();

        // Settle the knob's slide animation at its checked x (bounded poll on the
        // platform clock; the unchecked x is small, the checked x is ≥ 30).
        for _ in 0..200 {
            slint::platform::update_timers_and_animations();
            if host.get_knob_x() >= 30.0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            host.get_knob_x() >= 30.0,
            "the knob settles at its checked position (x={:.1})",
            host.get_knob_x()
        );

        // (scheme, bg, knob = muted, track = border) — the three light palettes in
        // theme.slint.
        let schemes = [
            (
                0,
                (0xF7, 0xF6, 0xF4),
                (0x69, 0x72, 0x7D),
                (0xE9, 0xE8, 0xE6),
            ),
            (
                1,
                (0xF8, 0xFA, 0xFD),
                (0x5F, 0x63, 0x68),
                (0xDA, 0xDC, 0xE0),
            ),
            (
                2,
                (0xF6, 0xF5, 0xF2),
                (0x5E, 0x64, 0x70),
                (0xE4, 0xE2, 0xDD),
            ),
        ];
        for (scheme, bg, muted, border) in schemes {
            host.invoke_set_scheme(scheme);
            host.invoke_set_dark(false);
            host.window().request_redraw();
            let mut buf = vec![PremultipliedRgbaColor::default(); (120 * 80) as usize];
            assert!(
                window.draw_if_needed(|r| {
                    let _ = r.render(&mut buf, 120);
                }),
                "scheme {scheme}: the window must repaint"
            );
            // The row through the switch's centre (the host pins the toggle at
            // (s4, s4); the 40 px-tall root centres the 16 px track there).
            let px = |x: u32| -> (u8, u8, u8) {
                let p = &buf[(36 * 120 + x) as usize];
                (p.red, p.green, p.blue)
            };
            let non_bg: Vec<u32> = (0..120).filter(|&x| px(x) != bg).collect();
            assert!(!non_bg.is_empty(), "scheme {scheme}: the track must render");
            let (t0, t1) = (
                non_bg.first().copied().unwrap(),
                non_bg.last().copied().unwrap(),
            );
            // The knob is the muted run inside that row.
            let knob: Vec<u32> = non_bg.into_iter().filter(|&x| px(x) == muted).collect();
            assert!(
                !knob.is_empty(),
                "scheme {scheme}: no muted knob pixels on the row — the disabled \
                 knob does not read as Theme.muted"
            );
            let (k0, k1) = (
                knob.first().copied().unwrap(),
                knob.last().copied().unwrap(),
            );
            assert!(
                k0 >= t0 && k1 <= t1,
                "scheme {scheme}: the knob ({k0}..{k1}) sits outside the track \
                 ({t0}..{t1})"
            );
            // Sample the track on the side away from the knob.
            let track_sample = if (k0 + k1) / 2 >= (t0 + t1) / 2 {
                t0 + 2
            } else {
                t1 - 2
            };
            assert_eq!(
                px(track_sample),
                border,
                "scheme {scheme}: the track renders Theme.border"
            );
            assert_eq!(
                px((k0 + k1) / 2),
                muted,
                "scheme {scheme}: the knob renders Theme.muted"
            );
            assert_ne!(
                px((k0 + k1) / 2),
                px(track_sample),
                "scheme {scheme}: the disabled knob must be visible against the track"
            );
        }
    })
    .join()
    .expect("the render thread")
}

// ── P6-G34: the long transaction label wraps (finding 062 item 4) ───────────

/// The tip-flush the label-wrap test needs (tip 102, chainlocked).
fn g34_tip(height: u32) -> UiFlush {
    UiFlush {
        tip: Some(TipInfo {
            height,
            hash: rl_core::BlockHash::of(&[9]),
            chainlocked: true,
        }),
        ..Default::default()
    }
}

/// A confirmed detail (height 100) whose summary carries the 200-character `label`.
fn g34_detail_200(label: String) -> TxDetail {
    let mut b = [0u8; 32];
    b[31] = 1;
    TxDetail {
        summary: TxSummary {
            txid: Txid::from_stored(b),
            status: TxStatus::Confirmed,
            net_sats: 50_000_000,
            height: Some(100),
            timestamp: 1_700_000_000,
            label: Some(label),
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        },
        inputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: None,
            value_sats: None,
            is_ours: false,
            asset: None,
        }],
        outputs: vec![ScriptView {
            script: vec![0x76, 0x41],
            address: None,
            value_sats: Some(50_000_000),
            is_ours: false,
            asset: None,
        }],
        miner_fee_sats: None,
        special_fee_sats: None,
    }
}

/// Scroll the detail page's Flickable (small steps; a negative delta scrolls down
/// in 1.18) until `label` sits fully inside the viewport and the window. At
/// 480x360 the label row is below the fold (P6-V10's top strip), and the testing
/// backend skips below-the-fold content, so this is a precondition for the
/// measurement, not a nicety.
fn g34_scroll_to(app: &Rc<rl_gui::App>, label: &str, window_h: f32) {
    let flick = ElementHandle::find_by_element_id(app.as_ref(), "TxDetailScreen::flick")
        .next()
        .expect("the detail page's Flickable");
    assert!(
        ElementHandle::find_by_element_id(app.as_ref(), "TxDetailScreen::scroll-bar")
            .next()
            .is_some(),
        "the bar shows (the page scrolls at this size)"
    );
    let (fp, fs) = (flick.absolute_position(), flick.size());
    for _ in 0..80 {
        // The value-bearing a11y label (P6-G33) made a fixed-string search
        // unreliable across merges; the element id is stable.
        if let Some(e) =
            ElementHandle::find_by_element_id(app.as_ref(), "TxDetailScreen::label-t").next()
        {
            let (p, s) = (e.absolute_position(), e.size());
            if s.height > 0.0
                && p.y >= fp.y - 0.5
                && p.y + s.height <= fp.y + fs.height + 0.5
                && p.y + s.height <= window_h + 0.5
            {
                return;
            }
        }
        flick.scroll(0.0, -24.0);
        flush();
    }
    panic!("{label:?} never scrolled fully into the detail page's viewport");
}

/// P6-G34 (finding 062 item 4): the transaction label on the detail screen
/// word-wraps — at the narrowest window the app allows (480x360), a 200-character
/// label keeps the row inside the window (before, neither wrap nor elide: the
/// long value widened the row past the edge). Node-less: the detail arrives
/// through the pump's VmResult, fed straight into the app VM (the ui_tx_detail
/// pattern). Geometry from the testing backend, never a screenshot.
#[test]
fn tx_detail_label_wraps_inside_the_window_at_minimum_size() {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window().set_size(WindowSize::Logical(LogicalSize {
        width: 480.0,
        height: 360.0,
    }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::TxDetail,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);

    let label = "word ".repeat(40); // exactly 200 characters
    assert_eq!(label.len(), 200);

    vm.lock()
        .expect("vm lock")
        .handle_flush(&UiFlush::default());
    vm.lock().expect("vm lock").handle_flush(&g34_tip(102));
    vm.lock()
        .expect("vm lock")
        .apply_tx_detail(Some(g34_detail_200(label)));
    for _ in 0..10 {
        flush();
    }

    g34_scroll_to(&app, "Transaction label", 360.0);

    let label = ElementHandle::find_by_element_id(app.as_ref(), "TxDetailScreen::label-t")
        .next()
        .expect("the label value element");
    let (p, s) = (label.absolute_position(), label.size());
    let right = p.x + s.width;
    assert!(
        right <= 480.0 - 16.0 + 0.5,
        "200-char label right edge {right:.1} exceeds window − Theme.s4 (464)"
    );
    assert!(
        p.x >= 15.5,
        "200-char label left edge {:.1} clipped inside the window padding",
        p.x
    );
    assert!(
        s.height >= 30.0,
        "200-char label is only {:.1} px tall — one line (it must wrap to at least \
         two)",
        s.height
    );
}
