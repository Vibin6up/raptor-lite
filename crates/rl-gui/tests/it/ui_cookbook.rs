//! Headless UI tests for the twenty-six cookbook patterns (part 1: P5-B0-2; part 2: P5-B0-3; pattern 26: P5-A4-1b).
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
use rl_gui::clipboard::Clipboard;
use rl_gui::{
    AccessibleExample, AnimationExample, CallbackExample, ConditionalExample, CopyClipboardExample,
    Direction, ForModelExample, GlobalExample, KeyNavExample, LayoutExample, ListViewExample,
    LongTextExample, ModelFilterSortExample, PixelBufferExample, Player, PropsExample,
    SheetExample, SkeletonExample, StatesExample, Status, StructEnumExample, Theme,
    ThemeSwitchExample, TwoWayExample, ValidationExample, WeakExample,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, FilterModel, Model, ModelRc, SharedString, SortModel, VecModel};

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

/// Pattern 13: a `PopupWindow` anchored to the bottom edge reads as a sheet; the
/// `is-open` state is observed through the `sheet-shown` mirror — properties of
/// elements INSIDE the popup cannot be read from outside (#4438).
#[test]
fn p13_popup_bottom_sheet() {
    init_no_event_loop();
    let app = SheetExample::new().expect("new");
    app.show().expect("show");
    assert!(!app.get_sheet_shown());
    app.invoke_open_sheet();
    assert!(app.get_sheet_shown());
    app.invoke_close_sheet();
    assert!(!app.get_sheet_shown());
    // The button drives the same native entry point.
    let button = ElementHandle::find_by_accessible_label(&app, "open sheet")
        .next()
        .expect("open sheet button");
    button.mock_single_click(PointerEventButton::Left);
    assert!(app.get_sheet_shown());
}

/// Pattern 14: every edit reaches the Rust side through `text-edited`; the view model
/// validates and publishes `error-text`, and the error line follows it.
#[test]
fn p14_textinput_validation() {
    init_no_event_loop();
    let app = ValidationExample::new().expect("new");
    app.show().expect("show");
    let weak = app.as_weak();
    app.on_text_edited(move |new_text: SharedString| {
        let Some(app) = weak.upgrade() else { return };
        // The validation rule (here: non-empty) lives in the view model, not in .slint.
        app.set_error_text(if new_text.is_empty() {
            SharedString::from("enter something")
        } else {
            SharedString::from("")
        });
    });
    let input = ElementHandle::find_by_accessible_label(&app, "label input")
        .next()
        .expect("label input");
    assert_eq!(app.get_error_text(), "");
    assert!(!app.get_error_visible());
    input.set_accessible_value("RTM");
    assert_eq!(app.get_input_text(), "RTM");
    assert_eq!(app.get_error_text(), "");
    assert!(!app.get_error_visible());
    // Error path: an empty entry turns the error line on.
    input.set_accessible_value("");
    assert_eq!(app.get_input_text(), "");
    assert_eq!(app.get_error_text(), "enter something");
    assert!(app.get_error_visible());
}

/// Pattern 15: `forward-focus` hands the scope the initial focus; Tab walks the
/// focusable children (and wraps); the scope's `KeyBinding`s fire for Escape/Return;
/// whole-key events come through the public `window().dispatch_event`.
#[test]
fn p15_keyboard_navigation() {
    init_no_event_loop();
    let app = KeyNavExample::new().expect("new");
    app.show().expect("show");
    assert!(app.get_scope_focused());
    // While the scope holds focus, its KeyBindings fire.
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    assert_eq!(app.get_status(), "return");
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    assert_eq!(app.get_status(), "escape");
    // Tab walks the focusable children in declaration order…
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Tab.into(),
    });
    assert!(app.get_first_focused());
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Tab.into(),
    });
    assert!(app.get_second_focused());
    // …and Escape reaches the scope's KeyBinding even with the LineEdit focused.
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    assert_eq!(app.get_status(), "escape");
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Tab.into(),
    });
    assert!(app.get_third_focused());
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Tab.into(),
    });
    assert!(app.get_first_focused()); // wraps at the end
    // Clicks still work from focus.
    let done = ElementHandle::find_by_accessible_label(&app, "third step")
        .next()
        .expect("third step");
    done.mock_single_click(PointerEventButton::Left);
    assert_eq!(app.get_status(), "third-click");
}

/// Pattern 16: the tween samples start → end across mocked time, and a click pressed
/// MID-TWEEN is dispatched normally — the animation never sits on the event path.
#[test]
fn p16_nonblocking_animation() {
    init_no_event_loop();
    let app = AnimationExample::new().expect("new");
    app.show().expect("show");
    let theme = app.global::<Theme>();
    assert_eq!(app.get_clicks(), 0);
    assert_eq!(app.get_tile_color(), theme.get_surface());

    let toggle = ElementHandle::find_by_accessible_label(&app, "toggle tile")
        .next()
        .expect("toggle tile");
    toggle.mock_single_click(PointerEventButton::Left);
    assert_eq!(app.get_clicks(), 1);
    // The `in` transition starts at the current value…
    assert_eq!(app.get_tile_color(), theme.get_surface());
    // …and a click pressed MID-TWEEN still lands (non-blocking).
    toggle.mock_single_click(PointerEventButton::Left);
    assert_eq!(app.get_clicks(), 2);

    // One more toggle and a full motion-token duration bring the tween to its end.
    toggle.mock_single_click(PointerEventButton::Left);
    assert_eq!(app.get_clicks(), 3);
    mock_elapsed_time(std::time::Duration::from_millis(theme.get_m_normal() as u64));
    assert_eq!(app.get_tile_color(), theme.get_accent());
}

/// Pattern 18: a PNG decoded off-thread into a `SharedPixelBuffer` drives the `image`
/// property; the out properties read the buffer's dimensions (no `source-size-*` in
/// 1.18.1). Garbage bytes report a typed error, never a panic.
#[test]
fn p18_shared_pixel_buffer() {
    init_no_event_loop();
    let app = PixelBufferExample::new().expect("new");
    app.show().expect("show");
    assert_eq!(app.get_image_width(), 0);

    // Build a 2×2 PNG with the same `image` crate the decode path uses.
    let mut img: image::RgbaImage = image::ImageBuffer::new(2, 2);
    img.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
    img.put_pixel(1, 0, image::Rgba([0, 255, 0, 255]));
    img.put_pixel(0, 1, image::Rgba([0, 0, 255, 255]));
    img.put_pixel(1, 1, image::Rgba([255, 255, 255, 255]));
    let png_bytes = {
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .expect("encode png");
        buf.into_inner()
    };

    // Error path: garbage bytes are a typed error.
    assert!(rl_gui::pixels::png_to_pixels(b"definitely not a png").is_err());

    let pixels = rl_gui::pixels::png_to_pixels(&png_bytes).expect("decode png");
    app.set_pixels(slint::Image::from_rgba8(pixels));
    assert_eq!(app.get_image_width(), 2);
    assert_eq!(app.get_image_height(), 2);
}

/// Pattern 20: the callback closure captures the component through `Weak`; while it
/// is alive every fire lands, after the drop `upgrade` is `None` and the closure is
/// a no-op — no resurrection, no leak.
#[test]
fn p20_weak_handles() {
    init_no_event_loop();
    let app = WeakExample::new().expect("new");
    app.show().expect("show");
    let weak = app.as_weak();
    let weak_final = weak.clone();
    let fire = move || {
        if let Some(app) = weak.upgrade() {
            app.set_notes(app.get_notes() + 1);
        }
    };
    let fire_after_drop = fire.clone();
    app.on_note(fire);
    assert_eq!(app.get_notes(), 0);
    app.invoke_call_note();
    assert_eq!(app.get_notes(), 1);
    app.invoke_call_note();
    assert_eq!(app.get_notes(), 2);
    // `hide()` drops the strong reference `show()` held; only the `Weak`s remain.
    let _ = app.hide();
    drop(app);
    assert!(weak_final.upgrade().is_none());
    fire_after_drop(); // no panic, no resurrection
}

/// Pattern 21: a base `VecModel` wrapped in `FilterModel` + `SortModel`; a `push_row`
/// on the base re-filters and re-sorts by itself (both wrappers attach to the source
/// model's tracker).
#[test]
fn p21_filter_and_sort_models() {
    init_no_event_loop();
    let app = ModelFilterSortExample::new().expect("new");
    app.show().expect("show");

    let base = std::rc::Rc::new(VecModel::from(vec![
        SharedString::from("banana"),
        SharedString::from("apple"),
        SharedString::from("cherry"),
    ]));
    let filtered = FilterModel::new(base.clone(), |row: &SharedString| {
        row.starts_with('a') || row.starts_with('b')
    });
    let sorted = SortModel::new(filtered, |a: &SharedString, b: &SharedString| a.cmp(b));
    app.set_rows(ModelRc::new(sorted));

    // cherry is filtered out; the rest arrive sorted.
    assert_eq!(app.get_visible_count(), 2);
    assert_eq!(
        app.get_rows().row_data(0),
        Some(SharedString::from("apple"))
    );
    assert_eq!(
        app.get_rows().row_data(1),
        Some(SharedString::from("banana"))
    );

    // A row pushed to the BASE model appears filtered + sorted, without touching
    // the wrappers ("apple" < "apricot" < "banana").
    base.push_row(SharedString::from("apricot"))
        .expect("push_row");
    assert_eq!(app.get_visible_count(), 3);
    assert_eq!(
        app.get_rows().row_data(0),
        Some(SharedString::from("apple"))
    );
    assert_eq!(
        app.get_rows().row_data(1),
        Some(SharedString::from("apricot"))
    );
    assert_eq!(
        app.get_rows().row_data(2),
        Some(SharedString::from("banana"))
    );
}

/// Pattern 22: `loading` swaps the content for the skeleton in the same slot —
/// mutually exclusive `visible` bindings, so the layout never jumps.
#[test]
fn p22_skeleton_loading() {
    init_no_event_loop();
    let app = SkeletonExample::new().expect("new");
    app.show().expect("show");
    assert!(app.get_content_visible());
    assert!(!app.get_skeleton_visible());

    // Loading: the skeleton takes the slot, the content hides.
    app.set_loading(true);
    assert!(!app.get_content_visible());
    assert!(app.get_skeleton_visible());

    // Data arrives: the content is back with its value.
    app.set_loading(false);
    app.set_content(SharedString::from("12 RTM"));
    assert!(app.get_content_visible());
    assert!(!app.get_skeleton_visible());

    // A load that is still running keeps the skeleton up (the "slow load" path).
    app.set_loading(true);
    assert!(app.get_skeleton_visible());
}

/// Pattern 25: the button fires `copy-requested`; the view-model side copies through
/// the `Clipboard` trait — a fake here, arboard in production.
struct FakeClipboard {
    copied: Vec<String>,
    fail: bool,
}

impl rl_gui::clipboard::Clipboard for FakeClipboard {
    fn copy_text(&mut self, text: &str) -> Result<(), rl_gui::clipboard::ClipboardError> {
        if self.fail {
            return Err(rl_gui::clipboard::ClipboardError::new(
                "fake clipboard is down",
            ));
        }
        self.copied.push(text.to_string());
        Ok(())
    }
}

#[test]
fn p25_clipboard_copy() {
    init_no_event_loop();
    let app = CopyClipboardExample::new().expect("new");
    app.show().expect("show");
    app.set_address(SharedString::from("rTmTestAddress0000000000000000000000"));
    let weak = app.as_weak();
    let fake = std::cell::RefCell::new(FakeClipboard {
        copied: Vec::new(),
        fail: false,
    });
    app.on_copy_requested(move || {
        let Some(app) = weak.upgrade() else { return };
        let address = app.get_address();
        match fake.borrow_mut().copy_text(&address) {
            Ok(()) => app.set_copy_status(SharedString::from("copied")),
            Err(e) => app.set_copy_status(SharedString::from(format!("copy failed: {e}"))),
        }
    });
    let button = ElementHandle::find_by_accessible_label(&app, "copy address")
        .next()
        .expect("copy address");
    button.mock_single_click(PointerEventButton::Left);
    assert_eq!(app.get_copy_status(), "copied");

    // Error path: a failing clipboard reports "copy failed" — never a panic.
    let app2 = CopyClipboardExample::new().expect("new");
    app2.show().expect("show");
    app2.set_address(SharedString::from("rTmTestAddress0000000000000000000000"));
    let weak2 = app2.as_weak();
    let fake2 = std::cell::RefCell::new(FakeClipboard {
        copied: Vec::new(),
        fail: true,
    });
    app2.on_copy_requested(move || {
        let Some(app) = weak2.upgrade() else { return };
        let address = app.get_address();
        match fake2.borrow_mut().copy_text(&address) {
            Ok(()) => app.set_copy_status(SharedString::from("copied")),
            Err(e) => app.set_copy_status(SharedString::from(format!("copy failed: {e}"))),
        }
    });
    let button2 = ElementHandle::find_by_accessible_label(&app2, "copy address")
        .next()
        .expect("copy address");
    button2.mock_single_click(PointerEventButton::Left);
    assert!(app2.get_copy_status().starts_with("copy failed"));
}

/// Pattern 26: an unbreakable 64-char id at the minimum window (480x360) — `char-wrap`
/// wraps it to a second line (the full id stays readable); `word-wrap` keeps it on one
/// line, where it clips mid-glyph at the window edge (the asset-detail shot caught this).
#[test]
fn p26_long_text_wrap() {
    init_no_event_loop();
    let id = "e5f6a7b8c9d01234e5f6a7b8c9d01234e5f6a7b8c9d01234e5f6a7b8c9d01234";
    assert_eq!(id.len(), 64);

    let app = LongTextExample::new().expect("new");
    app.show().expect("show");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    app.set_short_line(SharedString::from("Decimals: 8"));
    app.set_long_id(SharedString::from(id));

    // Baseline: a short line at the same font size takes one line of height.
    let one_line = ElementHandle::find_by_accessible_label(&app, "short line")
        .next()
        .expect("short line")
        .size()
        .height;
    assert!(one_line > 0.0, "baseline line height measured");

    // word-wrap: the id is one unbreakable word, so it stays on a single
    // line — the mode that clipped the asset id in the shot.
    app.set_wrap_mode(SharedString::from("word"));
    let id_word = ElementHandle::find_by_accessible_label(&app, "long id")
        .next()
        .expect("long id");
    assert!(
        id_word.size().height <= one_line * 1.01,
        "word-wrap keeps the id on one line (it clips): {:.1}px vs one line {:.1}px",
        id_word.size().height,
        one_line
    );

    // char-wrap: the id wraps to a second line — the full string stays visible.
    app.set_wrap_mode(SharedString::from("char"));
    let id_char = ElementHandle::find_by_accessible_label(&app, "long id")
        .next()
        .expect("long id");
    assert!(
        id_char.size().height >= one_line * 1.9,
        "char-wrap wraps the id to a second line: {:.1}px vs one line {:.1}px",
        id_char.size().height,
        one_line
    );
}
