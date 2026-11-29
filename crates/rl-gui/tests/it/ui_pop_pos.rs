// P6-X109 (the owner, 11-29, item 2): the popup-position unit test the card
// asks for — PopPos is the one shared placement every help popup uses (the
// balance tips, the icon buttons' tooltips, the fiat line's tip, the
// asset-create info box), so the rule is pinned here as a pure function:
// item rect + popup size + window (area) → x, y. The cases the card names:
// inside, right edge, bottom edge, tiny window.
//
// The rule (components/pop-pos.slint): 8 px (Theme.s2) below the item, left
// edges aligned; slid left only as far as needed to stay inside the area
// (8 px margins); above the item (8 px over its top) when there is no room
// below. A size of 0 on an axis means no constraint on that axis (the plain
// beside placement).

use i_slint_backend_testing::init_no_event_loop;
use slint::ComponentHandle;

fn x(app: &rl_gui::App, item_x: f32, pop_w: f32, area_x: f32, area_w: f32) -> f32 {
    app.global::<rl_gui::PopPos>()
        .invoke_x(item_x, pop_w, area_x, area_w)
}

fn y(app: &rl_gui::App, item_y: f32, item_h: f32, pop_h: f32, area_y: f32, area_h: f32) -> f32 {
    app.global::<rl_gui::PopPos>()
        .invoke_y(item_y, item_h, pop_h, area_y, area_h)
}

/// Inside the window: left edges aligned, 8 px below the item (the rc.2 report's
/// fix — the Available tip used to centre on the full-width zone and land over
/// the Maturing column).
#[test]
fn pop_pos_inside() {
    init_no_event_loop();
    let app = rl_gui::App::new().unwrap();
    assert_eq!(
        x(&app, 100.0, 120.0, 0.0, 480.0),
        100.0,
        "x: the item's left edge"
    );
    assert_eq!(
        y(&app, 100.0, 30.0, 40.0, 0.0, 360.0),
        138.0,
        "y: 8 px below the item"
    );
    // An item at the top of the window still opens below.
    assert_eq!(
        y(&app, 0.0, 30.0, 40.0, 0.0, 360.0),
        38.0,
        "y: below at the top edge"
    );
}

/// At the right edge: the box slides left just enough to keep its 8 px margin
/// (nothing more — a shorter box does not move).
#[test]
fn pop_pos_right_edge() {
    init_no_event_loop();
    let app = rl_gui::App::new().unwrap();
    assert_eq!(
        x(&app, 400.0, 120.0, 0.0, 480.0),
        352.0,
        "x: 480 − 8 margin − 120 box"
    );
    assert_eq!(
        x(&app, 350.0, 120.0, 0.0, 480.0),
        350.0,
        "x: no move while it fits"
    );
    // The same with an offset area (a screen inside the window, rail 100).
    assert_eq!(
        x(&app, 380.0, 300.0, 100.0, 400.0),
        192.0,
        "x: the area's own margin"
    );
    assert_eq!(
        x(&app, 110.0, 300.0, 100.0, 400.0),
        110.0,
        "x: inside the offset area"
    );
}

/// At the bottom edge: no room below → above the item (8 px over its top),
/// still inside the window.
#[test]
fn pop_pos_bottom_edge() {
    init_no_event_loop();
    let app = rl_gui::App::new().unwrap();
    assert_eq!(
        y(&app, 330.0, 30.0, 40.0, 0.0, 360.0),
        282.0,
        "y: 330 − 8 − 40, the top edge clears the item"
    );
    assert_eq!(
        y(&app, 270.0, 30.0, 40.0, 0.0, 360.0),
        308.0,
        "y: 308 + 40 ≤ 360 − 8 still fits below — no flip"
    );
}

/// A tiny window: the clamp keeps the box inside (the left margin wins over a
/// negative right edge; the top margin wins over a box taller than the room).
#[test]
fn pop_pos_tiny_window() {
    init_no_event_loop();
    let app = rl_gui::App::new().unwrap();
    assert_eq!(
        x(&app, 30.0, 200.0, 0.0, 100.0),
        8.0,
        "x: the margin beats the negative edge"
    );
    assert_eq!(
        y(&app, 20.0, 30.0, 200.0, 0.0, 100.0),
        8.0,
        "y: the top margin beats a taller box"
    );
}

/// No area (0 on an axis): the plain beside placement, unclamped — the old
/// call sites that pass no area keep their position.
#[test]
fn pop_pos_no_area() {
    init_no_event_loop();
    let app = rl_gui::App::new().unwrap();
    assert_eq!(
        x(&app, 57.0, 100.0, 0.0, 0.0),
        57.0,
        "x: the item's edge alone"
    );
    assert_eq!(
        y(&app, 7.0, 3.0, 9.0, 0.0, 0.0),
        18.0,
        "y: below, unclamped"
    );
}
