//! Headless UI tests for the twelve cookbook patterns (P5-B0-2).
//!
//! Each scenario is its own `#[test]` on its own thread and initializes
//! `i-slint-backend-testing` per thread via `init_no_event_loop`: the platform is
//! thread-local in Slint 1.18.1, so the scenarios run in parallel and share no globals.
//! Time is mocked, so pattern 9 advances it with `mock_elapsed_time`.
//!
//! Clippy's `allow-expect-in-tests` covers only `#[test]` functions; the helpers below
//! need the crate-level allow for the workspace's denied `unwrap_used`/`expect_used`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, LayoutKind, init_no_event_loop, mock_elapsed_time,
};
use rl_gui::{
    AccessibleExample, CallbackExample, ConditionalExample, Direction, ForModelExample,
    GlobalExample, LayoutExample, ListViewExample, Player, PropsExample, StatesExample, Status,
    StructEnumExample, Theme, ThemeSwitchExample, TwoWayExample,
};
use slint::platform::PointerEventButton;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

/// Uppercase RGB hex of a resolved colour ("F7F6F4").
fn hex_of(c: slint::Color) -> String {
    format!("{:02X}{:02X}{:02X}", c.red(), c.green(), c.blue())
}

/// Pattern 1: set an `in` property from Rust, read the computed `out` property back.
#[test]
fn p01_component_props() {
    init_no_event_loop();
    let app = PropsExample::new().expect("new");
    app.show().expect("show");
    assert_eq!(app.get_start(), 0);
    assert_eq!(app.get_doubled(), 0);
    app.set_start(21);
    assert_eq!(app.get_doubled(), 42);
    app.set_start(-4);
    assert_eq!(app.get_doubled(), -8);
}

/// Pattern 2: the linked pair starts from the right-hand side; either side writes the other.
#[test]
fn p02_two_way_binding() {
    init_no_event_loop();
    let app = TwoWayExample::new().expect("new");
    app.show().expect("show");
    assert_eq!(app.get_greeting(), "hello");
    app.set_greeting(SharedString::from("hallo RTM"));
    assert_eq!(app.get_greeting(), "hallo RTM");
    let hello = ElementHandle::find_by_element_id(&app, "TwoWayExample::hello")
        .next()
        .expect("hello element");
    assert_eq!(hello.type_name().as_deref(), Some("Text"));
}

/// Pattern 3: a Slint callback implemented in Rust; the testing backend drives the click.
#[test]
fn p03_callback_to_rust() {
    init_no_event_loop();
    let app = CallbackExample::new().expect("new");
    app.show().expect("show");
    let weak = app.as_weak();
    app.on_pressed(move || {
        let Some(app) = weak.upgrade() else { return };
        app.set_presses(app.get_presses() + 1);
    });
    let touch = ElementHandle::find_by_accessible_label(&app, "tap area")
        .next()
        .expect("tap area");
    assert_eq!(app.get_presses(), 0);
    touch.mock_single_click(PointerEventButton::Left);
    assert_eq!(app.get_presses(), 1);
    touch.mock_single_click(PointerEventButton::Left);
    assert_eq!(app.get_presses(), 2);
}

/// Pattern 4: a global reached through the component instance; bindings re-evaluate on set.
#[test]
fn p04_global_from_rust() {
    init_no_event_loop();
    let app = GlobalExample::new().expect("new");
    app.show().expect("show");
    assert_eq!(app.get_shown_state(), "idle");
    assert_eq!(app.get_shown_count(), 0);
    let status = app.global::<Status>();
    status.set_state(SharedString::from("syncing"));
    status.set_count(7);
    assert_eq!(app.get_shown_state(), "syncing");
    assert_eq!(app.get_shown_count(), 7);
}

/// Pattern 5: structs and enums shared with Rust, field defaults included.
#[test]
fn p05_struct_and_enum() {
    init_no_event_loop();
    let app = StructEnumExample::new().expect("new");
    app.show().expect("show");
    assert_eq!(
        Player::default(),
        Player {
            name: SharedString::from("unknown"),
            score: 100
        }
    );
    assert_eq!(app.get_player().name, "Ada");
    assert_eq!(app.get_score(), 0);
    app.set_player(Player {
        name: SharedString::from("Bob"),
        score: 42,
    });
    assert_eq!(app.get_score(), 42);
    assert_eq!(app.get_heading(), Direction::Up);
    assert!(app.get_heading_up());
    assert_eq!(app.get_heading_text(), "up");
    app.set_heading(Direction::Left);
    assert!(!app.get_heading_up());
    assert_eq!(app.get_heading_text(), "left");
}

/// Pattern 6: the `if` element exists only while the condition holds.
#[test]
fn p06_conditional_element() {
    init_no_event_loop();
    let app = ConditionalExample::new().expect("new");
    app.show().expect("show");
    let badge = |only_valid: bool| {
        ElementHandle::find_by_element_id(&app, "ConditionalExample::badge")
            .find(|e| !only_valid || e.is_valid())
    };
    assert!(badge(true).is_none());
    app.set_show_badge(true);
    let shown = badge(true).expect("badge appears");
    assert_eq!(shown.size().height, 24.0);
    app.set_urgent(true);
    app.set_show_badge(false);
    assert!(badge(true).is_none());
}

/// Pattern 7: replacing the array model from Rust repeats the rows one per entry.
#[test]
fn p07_for_over_vectormodel() {
    init_no_event_loop();
    let app = ForModelExample::new().expect("new");
    app.show().expect("show");
    assert_eq!(app.get_item_count(), 0);
    app.set_items(ModelRc::new(VecModel::from(vec![
        SharedString::from("alpha"),
        SharedString::from("beta"),
        SharedString::from("gamma"),
    ])));
    assert_eq!(app.get_item_count(), 3);
    assert_eq!(
        ElementHandle::find_by_element_type_name(&app, "Text").count(),
        3
    );
}

/// Pattern 8: Rust keeps the model handle and mutates rows in place under a ListView.
#[test]
fn p08_listview_row_updates() {
    init_no_event_loop();
    let app = ListViewExample::new().expect("new");
    app.show().expect("show");
    app.set_rows(ModelRc::new(VecModel::from(vec![
        SharedString::from("one"),
        SharedString::from("two"),
    ])));
    assert_eq!(app.get_row_count(), 2);
    let rows = app.get_rows();
    rows.push_row(SharedString::from("three"))
        .expect("push_row");
    assert_eq!(app.get_row_count(), 3);
    rows.remove_row(1).expect("remove_row");
    assert_eq!(app.get_row_count(), 2);
    assert_eq!(
        rows.row_data(1).expect("row 1"),
        SharedString::from("three")
    );
}

/// Pattern 9: first matching state wins; transitions run over mocked time.
#[test]
fn p09_states_and_transitions() {
    init_no_event_loop();
    let app = StatesExample::new().expect("new");
    app.show().expect("show");
    let theme = app.global::<Theme>();
    assert_eq!(app.get_tint(), theme.get_muted());
    assert_eq!(app.get_bar_width(), 24.0);

    app.set_hot(true);
    // The `in` transition starts at the current value…
    assert_eq!(app.get_tint(), theme.get_muted());
    // …and ends at the warning tint after the motion token's duration. `mock_elapsed_time`
    // takes a std Duration; the token getter returns milliseconds as i64.
    mock_elapsed_time(std::time::Duration::from_millis(theme.get_m_normal() as u64));
    assert_eq!(app.get_tint(), theme.get_warning());

    // Both `when`s hold: the first-listed state wins.
    app.set_alarm(true);
    assert_eq!(app.get_tint(), theme.get_warning());

    app.set_hot(false);
    mock_elapsed_time(std::time::Duration::from_millis(theme.get_m_fast() as u64));
    assert_eq!(app.get_tint(), theme.get_danger());
    assert_eq!(app.get_bar_width(), 40.0);

    app.set_alarm(false);
    assert_eq!(app.get_tint(), theme.get_muted());
    assert_eq!(app.get_bar_width(), 24.0);
}

/// Pattern 10: VerticalBox/GridLayout kinds are queryable; min sizes hold.
#[test]
fn p10_layouts_with_min_sizes() {
    init_no_event_loop();
    let app = LayoutExample::new().expect("new");
    app.show().expect("show");
    let vbox = ElementHandle::find_by_element_id(&app, "LayoutExample::vbox")
        .next()
        .expect("vbox");
    assert_eq!(vbox.layout_kind(), Some(LayoutKind::VerticalLayout));
    let grid = ElementHandle::find_by_element_id(&app, "LayoutExample::grid")
        .next()
        .expect("grid");
    assert_eq!(grid.layout_kind(), Some(LayoutKind::GridLayout));
    let chip = ElementHandle::find_by_element_id(&app, "LayoutExample::chip")
        .next()
        .expect("chip");
    let chip_size = chip.size();
    assert!(chip_size.width >= 48.0 && chip_size.height >= 16.0);
}

/// Pattern 11: flipping `Theme.dark` re-resolves every token the screen binds to.
#[test]
fn p11_dark_light_through_theme() {
    init_no_event_loop();
    let app = ThemeSwitchExample::new().expect("new");
    app.show().expect("show");
    let theme = app.global::<Theme>();
    assert!(!theme.get_dark());
    assert_eq!(hex_of(app.get_bg()), "F7F6F4");
    assert_eq!(hex_of(app.get_surface_color()), "FFFFFF");
    theme.set_dark(true);
    assert_eq!(hex_of(app.get_bg()), "0F0F0F");
    assert_eq!(hex_of(app.get_surface_color()), "1C1C1C");
    theme.set_dark(false);
    assert_eq!(hex_of(app.get_bg()), "F7F6F4");
}

/// Pattern 12: find by accessible-label, click, type through accessible-action-set-value.
#[test]
fn p12_accessible_label_testing_backend() {
    init_no_event_loop();
    let app = AccessibleExample::new().expect("new");
    app.show().expect("show");

    let input = ElementHandle::find_by_accessible_label(&app, "name input")
        .next()
        .expect("name input");
    assert_eq!(input.accessible_label().as_deref(), Some("name input"));
    assert_eq!(input.accessible_role(), Some(AccessibleRole::TextInput));
    let button = ElementHandle::find_by_accessible_label(&app, "launch button")
        .next()
        .expect("launch button");
    assert_eq!(button.accessible_role(), Some(AccessibleRole::Button));

    button.mock_single_click(PointerEventButton::Left);
    assert_eq!(app.get_launches(), 1);

    input.set_accessible_value("RTM");
    assert_eq!(app.get_name(), "RTM");
}
