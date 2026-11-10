//! Headless UI tests for component kit 1 (P5-B0-4, PLAN §7.3): Button, IconButton, Card,
//! Badge, SyncPill, Toggle, Field, ListRow.
//!
//! Each component sits in its own tiny `Window` host defined in `ui/components/hosts.slint`
//! (build.rs compiles it last, with debug info, so `ElementHandle` search works — see
//! `build.rs`). Driven like cookbook patterns 12/15: `init_no_event_loop()` per test (the
//! platform is thread-local, so the suite is parallel-safe), pointer clicks through
//! `mock_single_click`, and the keyboard path (the card's named interaction: Space/Return
//! while focused) through `focus()` + `dispatch_event(WindowEvent::KeyPressed)`. Visual
//! state is asserted through the components' `out property` mirrors.
//!
//! Clippy's `allow-expect-in-tests` covers only `#[test]` functions; the crate-level
//! allow below covers the workspace's denied `unwrap_used`/`expect_used` in test code.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_gui::{
    BadgeHost, BadgeStatus, ButtonHost, CardHost, FieldHost, IconButtonHost, ListRowHost,
    SyncPillHost, ToggleHost,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, SharedString};

/// Uppercase RGB hex of a resolved colour ("B64225").
fn hex_of(c: slint::Color) -> String {
    format!("{:02X}{:02X}{:02X}", c.red(), c.green(), c.blue())
}

/// Button: render on the accent in both themes; a pointer click and the keyboard path
/// (Return, Space) fire `clicked`; a disabled button repaints surface/muted and fires
/// neither.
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

    // Disabled: repaints surface/muted; neither pointer nor keyboard fires.
    host.set_disabled(true);
    assert_eq!(hex_of(host.get_fill()), "FFFFFF"); // Theme.surface (light)
    assert_eq!(hex_of(host.get_label_color()), "69727D"); // Theme.muted (light)
    button.mock_single_click(PointerEventButton::Left);
    host.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert_eq!(host.get_clicks(), 3); // unchanged
}

/// IconButton: surface fill, glyph in the text colour; a pointer click and Space/Return
/// while focused fire `clicked`; disabled mutes the glyph and ignores both paths.
#[test]
fn kit_icon_button_render_click_keyboard_disabled() {
    init_no_event_loop();
    let host = IconButtonHost::new().expect("new");
    host.show().expect("show");

    assert_eq!(hex_of(host.get_fill()), "FFFFFF"); // Theme.surface (not pressed)
    assert_eq!(hex_of(host.get_icon_color()), "1A1A1A"); // Theme.text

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
/// token; the content column is taller with a subtitle than without.
#[test]
fn kit_card_render_themes_and_content() {
    init_no_event_loop();
    let host = CardHost::new().expect("new");
    host.show().expect("show");

    assert_eq!(hex_of(host.get_card_background()), "FFFFFF"); // surface, light
    assert_eq!(hex_of(host.get_card_title_color()), "1A1A1A"); // text, light
    assert_eq!(hex_of(host.get_card_value_color()), "1A1A1A"); // default text

    host.invoke_set_dark(true);
    assert_eq!(hex_of(host.get_card_background()), "1C1C1C"); // surface, dark
    assert_eq!(hex_of(host.get_card_title_color()), "F2F1EF"); // text, dark
    host.invoke_set_dark(false);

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

/// Badge: every variant resolves to its semantic token and its word; `label` overrides
/// the word (a confirmed tx with 3 confirmations reads "3"); the badge reads as a
/// content-info element.
#[test]
fn kit_badge_variants_and_label() {
    init_no_event_loop();
    let host = BadgeHost::new().expect("new");
    host.show().expect("show");

    let badge = ElementHandle::find_by_accessible_label(&host, "Unverified")
        .next()
        .expect("Unverified badge");
    assert_eq!(badge.accessible_role(), Some(AccessibleRole::ContentInfo));

    // (status, token, word) in light-theme values.
    let cases = [
        (
            BadgeStatus::Unverified,
            hex_of(host.get_theme_muted()),
            "Unverified",
        ),
        (
            BadgeStatus::Pending,
            hex_of(host.get_theme_warning()),
            "Pending",
        ),
        (
            BadgeStatus::Instant,
            hex_of(host.get_theme_instant()),
            "Instant",
        ),
        (
            BadgeStatus::Confirmed,
            hex_of(host.get_theme_success()),
            "Confirmed",
        ),
        (BadgeStatus::Final, hex_of(host.get_theme_final()), "Final"),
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

    // Decision 1: Confirmed carries the confirmation count as its label.
    host.set_status(BadgeStatus::Confirmed);
    host.set_label(SharedString::from("3"));
    assert_eq!(host.get_badge_text(), "3");
    assert_eq!(
        hex_of(host.get_status_color()),
        hex_of(host.get_theme_success())
    );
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

/// Toggle: the track repaints on `checked`, the knob slides, `changed` reports the new
/// value; a pointer click and Space while focused flip it; a disabled toggle ignores
/// both paths.
#[test]
fn kit_toggle_click_keyboard_disabled() {
    init_no_event_loop();
    let host = ToggleHost::new().expect("new");
    host.show().expect("show");

    // Render: unchecked — the track is the border token.
    assert_eq!(hex_of(host.get_track_color()), "E9E8E6"); // border, light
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

    // Render: surface input, neutral border.
    assert_eq!(hex_of(host.get_input_background()), "FFFFFF"); // surface, light
    assert_eq!(hex_of(host.get_input_border()), "E9E8E6"); // border, light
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

    // Disabled: the text mutes.
    host.set_disabled(true);
    assert_eq!(hex_of(host.get_input_text_color()), "69727D"); // muted, light
    host.invoke_set_dark(true);
}

/// ListRow: transparent by default, `accent` when selected (title flips to on-accent);
/// a pointer click and Return/Space while focused fire `clicked`; a disabled row fires
/// neither.
#[test]
fn kit_list_row_render_click_keyboard_disabled() {
    init_no_event_loop();
    let host = ListRowHost::new().expect("new");
    host.show().expect("show");

    // Render: unselected — not the accent, text-coloured title.
    assert_ne!(hex_of(host.get_row_background()), "B64225");
    assert_eq!(hex_of(host.get_row_title_color()), "1A1A1A"); // text, light

    host.set_selected(true);
    assert_eq!(hex_of(host.get_row_background()), "B64225"); // accent
    assert_eq!(hex_of(host.get_row_title_color()), "FFFFFF"); // on-accent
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
}
