# Slint cookbook — patterns verified against Slint 1.18.1

This is the pattern library PLAN §7.5 point 1 promises the GUI work: every snippet below is
**exactly the file that compiles** in `crates/rl-gui`, and each one is driven by a `#[test]`
in `crates/rl-gui/tests/ui_cookbook.rs` against the pinned 1.18.1. Later cards copy patterns
from here instead of re-deriving them; when a card needs a pattern that is missing, it adds
it here (example + test, same card).

## How the examples are wired

* One file per pattern: `crates/rl-gui/ui/cookbook/NN-*.slint`, quoted verbatim below.
* `crates/rl-gui/ui/cookbook/all.slint` re-exports the app shell, `Theme` and all twenty-five
  components in one module; `build.rs` compiles `ui/app.slint` and then `all.slint`, and
  `slint::include_modules!()` picks up the last one.
* Tests run headless on the `i-slint-backend-testing` backend with mocked time
  (`init_no_event_loop` per test thread — the platform is thread-local, so the tests run
  in parallel). Patterns 17/19/23/24 need the event loop (timers, `invoke_from_event_loop`),
  so they live in a second binary that initializes `init_integration_test_with_mock_time`
  once per process.
* Verify with `cargo test -p rl-gui --test it ui_cookbook` and `--test ui_cookbook_event_loop`
  (green as of P5-B0-3).

Every pattern's window binds `Theme.min-width/-height`, `Theme.bg` and theme tokens only —
never literal colours, sizes or durations (PLAN §7).

**Screens build from the component kit, not std-widgets.** The patterns below use std-widgets
(`Button`, `LineEdit`, `ListView`, `VerticalBox`, …) to keep each example short. Screen cards
copy a pattern's wiring (properties, callbacks, models, timers, accessible labels) but render
with `ui/components/kit.slint` (`KitButton`, `KitField`, `KitListRow`, `KitSheet`, `KitToast`,
…), base elements and `Theme` tokens: std-widgets don't follow `Theme.dark` and stretch to fill
their layout. Use `VerticalLayout`/`HorizontalLayout` with `Theme` spacing in place of
`VerticalBox`/`HorizontalBox`, and `Flickable` + `for` over `KitListRow` for scrolling lists.
**One exception (P5-B1-F2):** Activity's history list stays the std-widget `ListView` — a
smartnode operator's wallet can hold tens of thousands of rows, which a `for` loop would instantiate eagerly — and its scrollbar is made to follow dark mode by assigning `Palette.color-scheme` from `Theme.dark` in `ui/app.slint` (1.18.1 has no binding-to-global syntax, so a mirrored `in` property plus a `changed` callback does the assignment); every other screen stays kit-only.
Look at both the light and the dark shot of every screen.

---
## Pattern 1 — component with `in`/`out` properties

Use when a reusable child needs configuration and a computed result: `Counter` takes `start` (`in`) and reports `doubled` (`out`); the `Window` root forwards both so native code only talks to the root.
When to use: any custom control in `src/` or `ui/`. **Pitfalls:** an `out` property is read-only from Rust — `set_presses` does not exist for one (make it `in-out` when Rust writes it, see pattern 3). A `Rectangle`/item child has no layout: position it with explicit `x`/`y`.
1.18.1 surprise: none — the simplest pattern; every other one builds on it.

```
// Cookbook pattern 1 — component with in/out properties (P5-B0-2).
//
// A child component (`Counter`) takes an `in` property and reports through an `out`
// property; the Window root forwards both to native code. Set `start` from Rust, read
// `doubled` back: `app.set_start(21); app.get_doubled() == 42`.

import { Theme } from "../theme.slint";

component Counter inherits Rectangle {
    in property<int> start: 0;
    out property<int> doubled: start * 2;
    height: Theme.s5;
    min-width: Theme.s5;
    background: Theme.surface;
    border-radius: Theme.r-md;
    Text {
        x: Theme.s3;
        y: Theme.s1;
        text: "start = " + root.start + "   doubled = " + root.doubled;
        color: Theme.text;
        font-size: Theme.t-body;
    }
}

export component PropsExample inherits Window {
    title: "01 — component properties";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in property<int> start: 0;
    out property<int> doubled: counter.doubled;

    VerticalLayout {
        padding: Theme.s4;
        Text {
            text: "Counter";
            color: Theme.muted;
            font-size: Theme.t-caption;
        }
        counter := Counter { start: root.start; }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p01_component_props`.

## Pattern 2 — two-way binding (`<=>`)

Use when a property must mirror a widget's state and both sides may write it: `greeting <=> hello.text` keeps the root property and the `Text` in lockstep, written from Rust or from Slint.
**Pitfalls:** the linked pair takes its initial value from the RIGHT-hand side (here the `Text`'s `text: "hello"`), not from the left-side default. String setters take a `SharedString`: `app.set_greeting(SharedString::from(".."))` — a bare `&str` does not compile.
1.18.1 surprise: string properties do not auto-convert `&str` at the Rust boundary.

```
// Cookbook pattern 2 — two-way binding `<=>` (P5-B0-2).
//
// `in-out property<string> greeting <=> hello.text` links the root property to the
// Text's `text` so both always hold the same value. The linked pair starts from the
// right-hand side ("hello"); writing either side from Rust or Slint updates the other.

import { Theme } from "../theme.slint";

export component TwoWayExample inherits Window {
    title: "02 — two-way binding";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<string> greeting <=> hello.text;

    VerticalLayout {
        padding: Theme.s4;
        hello := Text {
            text: "hello";
            color: Theme.text;
            font-size: Theme.t-title;
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p02_two_way_binding`.

## Pattern 3 — a callback handled in Rust

Use for Slint → Rust events: `callback pressed <=> touch.clicked` aliases the `TouchArea`'s `clicked` onto a root callback; Rust implements it with `app.on_pressed(...)` using an `as_weak()` handle (a strong handle in the closure would form a reference cycle).
**Pitfalls (1.18.1):** `TouchArea` is a pure gesture item — it has NO `background` and no `border-radius` (the compiler rejects both). Give it a `Rectangle` parent, bind the rectangle's `background` to `touch.pressed`, and size the area with `width: parent.width; height: parent.height;`.
1.18.1 surprise: on a raw (non std-widget) item, `accessible-label` is only accepted together with an explicit `accessible-role`.

```
// Cookbook pattern 3 — callback handled in Rust (P5-B0-2).
//
// `callback pressed <=> touch.clicked` aliases the TouchArea's `clicked` onto a root
// callback, which native code implements: `app.on_pressed(...)` with an `as_weak()`
// handle (a strong handle in the closure would form a reference cycle).

import { Theme } from "../theme.slint";

export component CallbackExample inherits Window {
    title: "03 — callback to Rust";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<int> presses: 0;
    callback pressed <=> touch.clicked;

    VerticalLayout {
        padding: Theme.s4;
        Text {
            text: "tap the area";
            color: Theme.muted;
            font-size: Theme.t-body;
        }
        touch-wrap := Rectangle {
            height: Theme.s6;
            border-radius: Theme.r-md;
            background: touch.pressed ? Theme.accent : Theme.surface;
            touch := TouchArea {
                accessible-label: "tap area";
                accessible-role: button;
                width: parent.width;
                height: parent.height;
            }
        }
        Text {
            text: "presses: " + root.presses;
            color: Theme.text;
            font-size: Theme.t-body;
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p03_callback_to_rust`.

## Pattern 4 — a global set from Rust

Use for app-wide state (connection state, settings): `export global Status` is a singleton per component tree, reached through the component as `app.global::<Status>().set_state(..)`. Every binding reading `Status.*` re-evaluates on change.
**Pitfalls:** each component tree gets its own global instance, so a test that creates a fresh component starts from the declared defaults — no cross-test leakage (this is also why the UI tests here run in parallel). String setters take a `SharedString`.
1.18.1 surprise: none — `app.global::<T>()` is stable API.

```
// Cookbook pattern 4 — a global set from Rust (P5-B0-2).
//
// `export global Status` is a singleton per component tree; native code reaches it
// through the component: `app.global::<Status>().set_state("syncing")`. Every binding
// reading `Status.*` re-evaluates on change.

import { Theme } from "../theme.slint";

export global Status {
    in-out property<string> state: "idle";
    in-out property<int> count: 0;
}

export component GlobalExample inherits Window {
    title: "04 — global from Rust";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    out property<string> shown-state: Status.state;
    out property<int> shown-count: Status.count;

    VerticalLayout {
        padding: Theme.s4;
        Text {
            text: Status.state;
            color: Theme.text;
            font-size: Theme.t-title;
        }
        Text {
            text: "count: " + Status.count;
            color: Theme.muted;
            font-size: Theme.t-body;
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p04_global_from_rust`.

## Pattern 5 — a Rust struct/enum in Slint

Use when a named type is shared by the Rust view-models and the screen: `export struct Player` / `export enum Direction` generate real Rust types; Slint reads fields (`player.score`), compares values (`heading == up`) and calls pure functions.
Field defaults (`name: string = "unknown"`) apply on the Rust side too: `Player::default()`.
1.18.1 surprise: a property and a function must NOT share a name — on a collision the property's generated getter silently disappears (this file therefore keeps the function `heading-name` and names the property `heading-text`).

```
// Cookbook pattern 5 — struct and enum shared with Rust (P5-B0-2).
//
// A top-level `export struct` / `export enum` declares named types both sides use: Rust
// builds them (`Player { name, score }`, `Direction::Left`) and sets them on properties;
// Slint reads fields and compares values. Field defaults (`= "unknown"`, `= 100`) apply
// on the Rust side too: `Player::default()`.

import { Theme } from "../theme.slint";

export struct Player {
    name: string = "unknown",
    score: int = 100,
}

export enum Direction { up, down, left, right }

export component StructEnumExample inherits Window {
    title: "05 — struct and enum";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<Player> player: { name: "Ada", score: 0 };
    in-out property<Direction> heading: Direction.up;
    out property<bool> heading-up: heading == up;
    out property<int> score: player.score;
    // Property and function must not share a name (1.18.1 silently drops the property's
    // generated getter on a collision): the function keeps `heading-name`, the
    // property becomes `heading-text`.
    out property<string> heading-text: heading-name(heading);
    pure function heading-name(d: Direction) -> string {
        return d == up ? "up" : d == down ? "down" : d == left ? "left" : "right";
    }

    VerticalLayout {
        padding: Theme.s4;
        Text {
            text: player.name + " · " + player.score;
            color: Theme.text;
            font-size: Theme.t-title;
        }
        Text {
            text: "heading: " + heading-name(heading);
            color: Theme.muted;
            font-size: Theme.t-body;
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p05_struct_and_enum`.

## Pattern 6 — `if` conditional elements

Use when an element must exist only while a condition holds — it is REMOVED, not hidden (layout collapses around it). The test asserts existence via `is_valid()` after the flip.
**Pitfalls:** element ids are qualified `Component::id` (`"ConditionalExample::badge"`); a removed element still matches the id query but fails `is_valid()`, which is what the assertion relies on.
1.18.1 surprise: none.

```
// Cookbook pattern 6 — `if` conditional element (P5-B0-2).
//
// `if condition : id := Element { }` instantiates the element only while the condition
// holds; when it turns false the element is removed, not hidden. Tests find it by
// element id — a removed element fails `is_valid()`.

import { Theme } from "../theme.slint";

export component ConditionalExample inherits Window {
    title: "06 — conditional element";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<bool> show-badge: false;
    in-out property<bool> urgent: false;

    VerticalLayout {
        padding: Theme.s4;
        Text {
            text: show-badge ? "badge visible" : "badge hidden";
            color: Theme.muted;
            font-size: Theme.t-body;
        }
        if root.show-badge : badge := Rectangle {
            height: Theme.s5;
            min-width: Theme.s5;
            border-radius: Theme.r-sm;
            background: root.urgent ? Theme.danger : Theme.success;
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p06_conditional_element`.

## Pattern 7 — `for` over a `VecModel`

Use to repeat one element per entry of an array property: `for item[index] in items` (`item` is the entry, `index` the position). Rust replaces the whole model with `app.set_items(ModelRc::new(VecModel::from(vec![..])))`.
**Pitfalls (1.18.1):** there is NO `%` binary operator in expressions — use `Math.mod(index, 2)` (the parser error says so). Alternating row styling is the usual reason you want it.
1.18.1 surprise: `index % 2` is a hard parse error.

```
// Cookbook pattern 7 — `for` over a VecModel (P5-B0-2).
//
// `for item[index] in items` repeats one element per model entry; `items` is an array
// property whose model Rust replaces with `app.set_items(ModelRc::new(VecModel::from(..)))`.
// `index` is the zero-based position (type int) and `item` the entry (type string).

import { Theme } from "../theme.slint";

export component ForModelExample inherits Window {
    title: "07 — for over VecModel";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<[string]> items: [];
    out property<int> item-count: items.length;

    VerticalLayout {
        padding: Theme.s4;
        for item[index] in items : row := Rectangle {
            height: Theme.s4;
            min-width: Theme.s4;
            border-radius: Theme.r-sm;
            background: Math.mod(index, 2) == 0 ? Theme.surface : Theme.border;
            Text {
                x: Theme.s2;
                text: "[" + index + "] " + item;
                color: Theme.text;
                font-size: Theme.t-body;
            }
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p07_for_over_vectormodel`.

## Pattern 8 — `ListView` with row updates from Rust

Use for long lists: a `ListView` instantiates rows lazily for its single `for` child. Rust keeps a handle to the model (`let rows = app.get_rows();`) and mutates it IN PLACE — `rows.push_row(..)`, `rows.remove_row(i)`, `rows.set_row_data(i, ..)` — and the list view updates without a full rebuild. `get_rows()` returns the same model the property holds.
**Pitfalls:** import the widget first (`import { ListView } from "std-widgets.slint";`). For short, static-ish lists prefer pattern 7's `for` — no scroll viewport needed.
1.18.1 surprise: none — the `Model` trait methods (`push_row`, `remove_row`, `row_data`) work directly on the `ModelRc`.

```
// Cookbook pattern 8 — ListView with row updates from Rust (P5-B0-2).
//
// A `ListView` instantiates rows lazily for however many entries its single `for` child
// has. Rust keeps a handle to the model — `let rows = app.get_rows();` — and mutates it
// in place: `rows.push_row(..)`, `rows.remove_row(i)`, `rows.set_row_data(i, ..)`.
// `row-count` mirrors `rows.length` so tests can observe every mutation.

import { ListView } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component ListViewExample inherits Window {
    title: "08 — ListView row updates";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<[string]> rows: [];
    out property<int> row-count: rows.length;

    ListView {
        for row in rows : cell := Rectangle {
            height: Theme.s5;
            background: Theme.surface;
            Text {
                x: Theme.s3;
                text: row;
                color: Theme.text;
                font-size: Theme.t-body;
            }
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p08_listview_row_updates`.

## Pattern 9 — states and transitions

Use for boolean-driven visual modes: the first `when` that holds wins (`warning` before `danger` here); state bodies override the element's own bindings while active. `in { animate indicator.background { duration: Theme.m-normal; } }` animates on entry.
**Pitfalls (1.18.1):** `mock_elapsed_time` takes a `std::time::Duration`; motion-token getters return milliseconds as `i64` — wrap: `Duration::from_millis(theme.get_m_normal() as u64)`. Assert the transition START (old value) before advancing time, then the end value after.
1.18.1 surprise: a transition is invisible in a test until you advance mocked time.

```
// Cookbook pattern 9 — states and transitions (P5-B0-2).
//
// A `states` block on the root picks the first whose `when` holds; the state body's
// property changes override the element's own bindings while active. `in { animate ... }`
// transitions animate the listed properties over `Theme.m-*` durations on entry. Tests
// advance mocked time with `mock_elapsed_time(..)` to run the animation.

import { Theme } from "../theme.slint";

export component StatesExample inherits Window {
    title: "09 — states and transitions";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<bool> hot: false;
    in-out property<bool> alarm: false;
    out property<color> tint: indicator.background;
    out property<length> bar-width: indicator.width;

    VerticalLayout {
        padding: Theme.s4;
        indicator := Rectangle {
            width: Theme.s5;
            height: Theme.s5;
            border-radius: Theme.r-md;
            background: Theme.muted;
        }
    }

    states [
        warning when root.hot: {
            indicator.background: Theme.warning;
            in {
                animate indicator.background { duration: Theme.m-normal; }
            }
        }
        danger when root.alarm: {
            indicator.background: Theme.danger;
            indicator.width: Theme.s7;
            in {
                animate indicator.background { duration: Theme.m-fast; }
            }
        }
    ]
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p09_states_and_transitions`.

## Pattern 10 — layouts with min sizes (`VerticalBox`, `GridLayout`)

Use `VerticalBox`/`HorizontalBox` (std-widgets) for stacks — they inherit the layout's theme-default `spacing`/`padding`, which you override per instance. `GridLayout` flows children into rows; `row: n; col: m` pins a cell. `min-width`/`min-height` on every cell keep the geometry intact at any window size (the window itself stays ≥ `Theme.min-width/-height`).
**Pitfalls:** a bare `VerticalLayout` has no theme defaults — use the `VerticalBox` variant. Tests can assert structure: `ElementHandle::layout_kind()` returns `Some(LayoutKind::VerticalLayout)` / `GridLayout`.
1.18.1 surprise: none.

```
// Cookbook pattern 10 — layouts with min sizes (P5-B0-2).
//
// `VerticalBox` (std-widgets) inherits `VerticalLayout` with theme-appropriate spacing and
// padding defaults — override them per instance. `GridLayout` flows children into rows;
// each cell's `min-width`/`min-height` hold at any window size, and `row`/`col` pin a
// cell to an exact position.

import { VerticalBox } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component LayoutExample inherits Window {
    title: "10 — layouts with min sizes";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    vbox := VerticalBox {
        spacing: Theme.s3;
        padding: Theme.s4;
        min-width: Theme.min-width;
        min-height: Theme.min-height;
        chip := Rectangle {
            border-radius: Theme.r-sm;
            background: Theme.accent;
            min-width: Theme.s6;
            min-height: Theme.s4;
        }
        grid := GridLayout {
            spacing: Theme.s2;
            min-width: Theme.s8;
            min-height: Theme.s5;
            Rectangle {
                background: Theme.success;
                min-width: Theme.s4;
                min-height: Theme.s4;
            }
            Rectangle {
                background: Theme.instant;
                min-width: Theme.s4;
                min-height: Theme.s4;
            }
            Rectangle {
                background: Theme.warning;
                min-width: Theme.s4;
                min-height: Theme.s4;
            }
            Rectangle {
                background: Theme.final;
                min-width: Theme.s4;
                min-height: Theme.s4;
                row: 1;
                col: 1;
            }
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p10_layouts_with_min_sizes`.

## Pattern 11 — dark/light switching through `Theme`

Use this for every screen: colours come from `Theme` tokens, never literals (PLAN §7). Rust flips the switch with `app.global::<Theme>().set_dark(true)`; every token — and every binding built from one — re-resolves, so a screen with zero per-theme code switches itself.
**Pitfalls:** assert resolved colours (hex) on an `out property<color>` mirror — comparing a token to itself proves nothing. The same `Theme` global instance serves the whole component tree.
1.18.1 surprise: none.

```
// Cookbook pattern 11 — dark/light switching through Theme (P5-B0-2).
//
// Screens bind to `Theme` tokens, never literal colours (PLAN §7). Rust flips the switch
// with `app.global::<Theme>().set_dark(true)`; every token — and every binding built from
// one — re-resolves. `bg`/`surface-color` mirror the resolved tokens so tests can assert
// the switch end to end.

import { Theme } from "../theme.slint";

export component ThemeSwitchExample inherits Window {
    title: "11 — dark/light through Theme";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    out property<color> bg: Theme.bg;
    out property<color> surface-color: panel.background;

    VerticalLayout {
        padding: Theme.s4;
        Text {
            text: "Raptor Lite";
            color: Theme.text;
            font-size: Theme.t-title;
        }
        Text {
            text: Theme.dark ? "dark mode" : "light mode";
            color: Theme.muted;
            font-size: Theme.t-body;
        }
        panel := Rectangle {
            height: Theme.s6;
            min-width: Theme.s6;
            border-radius: Theme.r-lg;
            background: Theme.surface;
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p11_dark_light_through_theme`.

## Pattern 12 — `accessible-label` + the testing backend

The testability pattern behind every screen (PLAN §7: every interactive or asserted element gets an `accessible-label`). Find with `ElementHandle::find_by_accessible_label`, click with `mock_single_click(PointerEventButton::Left)`, read roles with `accessible_role()` (`TextInput`, `Button` auto-applied for std-widgets).
**Typing (1.18.1):** the backend's keyboard simulation (`send_keyboard_string_sequence`) is behind its `ffi` feature — with default features you drive a `LineEdit` through the `accessible-action-set-value` callback declared in the .slint (`set_accessible_value("RTM")`).
**What the hook does not cover (P6-V02, Fable 010):** `set_accessible_value` runs the element's own `accessible-action-set-value` handler and nothing else: the handler sets the bound property and (in the kit boxes) fires `edited` once with the whole text. A keyboard does more, and the hook skips all of it: focus moving into the box (and the `has-focus` / `left-field` handlers of the box it leaves), the `TextInput` assigning its own `text` (which drops a one-way `text: root.value` binding, finding 001), one `edited` per key with every partial text in between, selection, Enter (`accepted`), paste, and any check that the box is visible and enabled. So a test that types through the hook can pass on a box no user can type into, or one whose wiring the first keystroke breaks. The app's flow tests therefore type with `support::input::type_into` (a click on the box, which must be visible and enabled, then real `WindowEvent::KeyPressed` / `KeyReleased` events per character through `Window::dispatch_event`), paste a `raptoreum:` URI with `paste_into`, and click with `support::input::click`, which fails on a hidden or disabled control (`click_disabled` is a user's click on a control that must be off). `kit_boxes_keys_helper_and_hook_leave_the_same_state` pins that the kit boxes end in the same state either way, and `cargo xtask` refuses an `invoke_<callback>(` on a screen global outside `xtask/rl-gui-invoke-rule.allowlist`.
1.18.1 surprises: (1) `accessible-label` requires `accessible-role` on raw items; (2) element searches need compiler debug info — `build.rs` always passes `with_debug_info(true)` (build.rs may only call slint_build, PLAN §9.6), and WITHOUT it every `find_by_*` silently yields nothing (no error, no warning in the test); (3) the platform is thread-local, so `init_no_event_loop()` per test makes the suite parallel-safe.

```
// Cookbook pattern 12 — accessible-label + the testing backend (P5-B0-2).
//
// Every interactive or asserted element carries an `accessible-label`; tests find it with
// `ElementHandle::find_by_accessible_label`, click it with `mock_single_click`, and
// "type" into the LineEdit through the `accessible-action-set-value` callback declared
// right here — the 1.18.1 testing backend's keyboard simulation
// (`send_keyboard_string_sequence`) is behind its `ffi` feature, so this is the
// default-features way to drive text input headless.

import { Button, LineEdit } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component AccessibleExample inherits Window {
    title: "12 — accessible-label and testing";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<string> name: "";
    out property<int> launches: 0;

    VerticalLayout {
        spacing: Theme.s3;
        padding: Theme.s4;
        name-input := LineEdit {
            text <=> root.name;
            placeholder-text: "Name";
            accessible-label: "name input";
            accessible-role: text-input;
            accessible-action-set-value(value) => { root.name = value; }
        }
        launch := Button {
            text: "Launch";
            accessible-label: "launch button";
            clicked => { root.launches += 1; }
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p12_accessible_label_testing_backend`.

---

## Pattern 13 — `PopupWindow` as a bottom sheet

Use when a sheet must rise from the bottom edge of a screen (account details, a send form) without covering what is behind: bind the popup's `width` to the root width, pin its `y` to the bottom edge, and set `close-policy: no-auto-close` so the sheet's own Dismiss button is the only exit (`open-sheet()`/`close-sheet()` are the native entry points).
**Pitfalls:** elements inside a `PopupWindow` live in a separate window — properties inside cannot be read from outside (#4438), so observe `sheet.is-open` through the `sheet-shown` mirror. Functions are private by default in 1.18.1; both entry points carry `public` to be callable from Rust.
1.18.1 surprises: none beyond #4438.

```
// Cookbook pattern 13 — PopupWindow as a bottom sheet (P5-B0-3).
//
// `PopupWindow` is a real top-level window anchored to the parent window: bind its
// `width` to the root width and its `y` to the bottom edge and it reads as a sheet.
// `close-policy: no-auto-close` makes closing app-controlled — the sheet's own
// "Dismiss" button calls `root.close-sheet()`; `open-sheet()`/`close-sheet()` are
// the native entry points (functions are PRIVATE by default in 1.18.1, so both
// carry `public` to be callable from Rust). `sheet-shown` mirrors `sheet.is-open` —
// properties of elements INSIDE the popup cannot be read from outside (#4438), so
// `is-open` is the only observation surface.

import { Button, HorizontalBox, VerticalBox } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component SheetExample inherits Window {
    title: "13 — popup bottom sheet";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in property<length> sheet-height: Theme.s7;
    out property<bool> sheet-shown: sheet.is-open;

    public function open-sheet() { sheet.show(); }
    public function close-sheet() { sheet.close(); }

    VerticalBox {
        padding: Theme.s4;
        Button {
            text: "Open sheet";
            accessible-label: "open sheet";
            clicked => { root.open-sheet(); }
        }
        Text {
            text: root.sheet-shown ? "sheet is open" : "sheet is closed";
            color: Theme.text;
            font-size: Theme.t-body;
        }
    }

    sheet := PopupWindow {
        close-policy: no-auto-close;
        width: root.width;
        height: root.sheet-height;
        x: 0;
        y: root.height - root.sheet-height;

        Rectangle {
            width: 100%;
            height: 100%;
            background: Theme.surface;
            accessible-role: image;
            accessible-label: "bottom sheet";

            HorizontalBox {
                padding: Theme.s4;
                cross-axis-alignment: center;
                Text {
                    text: "Sheet content";
                    color: Theme.text;
                    font-size: Theme.t-title;
                    horizontal-stretch: 1;
                }
                Button {
                    text: "Dismiss";
                    accessible-label: "dismiss sheet";
                    clicked => { root.close-sheet(); }
                }
            }
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p13_popup_bottom_sheet`.*

## Pattern 14 — `LineEdit` with validation and an error line

Use for any input with a validation error line. The `edited(text)` callback forwards every change to the root's `text-edited`; the view model validates and publishes `error-text` (empty = valid), and the error line's `visible` binds to `error-text != ""`, coloured `Theme.danger`.
**Pitfalls:** validation logic lives in the view model (PLAN §7), never in .slint; string setters take `SharedString`; headless tests drive input through `set_accessible_value`, which dispatches the set-value accessible action — the material `LineEdit` declares no handler of its own, so the `accessible-action-set-value` hook below (pattern 12's trick) is how the test "types".
1.18.1 surprises: the set-value hook is required for headless input.

```
// Cookbook pattern 14 — LineEdit with validation and an error line (P5-B0-3).
//
// The `edited(text)` callback (from the LineEdit interface) fires on every change and
// forwards the new text to the root's `text-edited` callback; headless tests drive it
// with `set_accessible_value(..)` through the `accessible-action-set-value` hook below
// (pattern 12 — the material LineEdit declares no set-value handler of its own). The
// Rust side validates and publishes
// `error-text` (empty = valid). The error line is a `Text` whose `visible` binds
// to `root.error-text != ""`, coloured `Theme.danger`. Validation logic lives in
// the view model (PLAN §7 — no business logic in .slint); this file only wires
// input to error line.

import { LineEdit, VerticalBox } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component ValidationExample inherits Window {
    title: "14 — input validation";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<string> input-text: "";
    in-out property<string> error-text: "";
    out property<bool> error-visible: root.error-text != "";

    callback text-edited(new-text: string);

    VerticalBox {
        padding: Theme.s4;
        Text {
            text: "Label";
            color: Theme.muted;
            font-size: Theme.t-caption;
        }
        LineEdit {
            text <=> root.input-text;
            placeholder-text: "e.g. a valid entry";
            accessible-label: "label input";
            edited(new-text) => { root.text-edited(new-text); }
            // Headless input hook (pattern 12): `set_accessible_value` dispatches the
            // set-value accessible action; set the text and fire the same callback a
            // real edit would.
            accessible-action-set-value(value) => {
                root.input-text = value;
                root.text-edited(value);
            }
        }
        Text {
            visible: root.error-visible;
            text: root.error-text;
            color: Theme.danger;
            font-size: Theme.t-caption;
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p14_textinput_validation`.*

## Pattern 15 — focus order and keyboard navigation (Tab, Enter, Escape)

Use when a screen needs keyboard navigation. `forward-focus: scope` hands the `FocusScope` the initial focus; Tab walks the focusable children in declaration order and wraps at the end; `KeyBinding` children of the scope fire `activated` for the matching LOGICAL key (`@keys(Return)`, `@keys(Escape)` — not physical positions, so layouts don't matter).
**Pitfalls:** the key is `Key::Return`, not `Key::Enter`; whole-key events come through the public `window().dispatch_event(WindowEvent::KeyPressed { .. })` — pattern 12's keyboard limitation is about typing CHARACTERS, not keys. A KeyBinding fires whenever the focus is inside its scope, so Escape works even with the LineEdit focused.
1.18.1 surprises: none — `Key` and `WindowEvent` are public `slint::platform` API.

```
// Cookbook pattern 15 — focus order and keyboard navigation: Tab, Enter, Escape (P5-B0-3).
//
// `forward-focus: scope` hands the FocusScope the initial focus when the window
// shows; `Tab` then walks the focusable children in declaration order (Button,
// LineEdit, Button) and wraps at the end. `KeyBinding` children of the scope fire
// their `activated` callback when the scope receives a matching key; the `keys`
// value is built with the `@keys(..)` macro (LOGICAL keys — `Return`, `Escape` —
// not physical positions, so layouts don't matter). Each step exposes a
// `has-focus` mirror so tests can observe the traversal. Rust injects real key
// events through the PUBLIC platform API — `window.dispatch_event(
// WindowEvent::KeyPressed { text: Key::Tab.into() })` — no testing-backend
// `internal`/`ffi` feature needed (pattern 12's keyboard limitation is about
// typing characters; whole-key events are first-class).

import { Button, LineEdit, VerticalBox } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component KeyNavExample inherits Window {
    title: "15 — keyboard navigation";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;
    forward-focus: scope;

    out property<string> status: "";
    out property<bool> scope-focused: scope.has-focus;
    out property<bool> first-focused: first.has-focus;
    out property<bool> second-focused: second.has-focus;
    out property<bool> third-focused: third.has-focus;

    scope := FocusScope {
        width: 100%;
        height: 100%;
        // The scope keeps the INITIAL focus (via `forward-focus`) but is not a
        // TAB stop: with this off, Tab wraps third → first directly instead of
        // landing back on the scope.
        focus-on-tab-navigation: false;

        KeyBinding {
            keys: @keys(Escape);
            activated => { root.status = "escape"; }
        }
        KeyBinding {
            keys: @keys(Return);
            activated => { root.status = "return"; }
        }

        VerticalBox {
            padding: Theme.s4;
            first := Button {
                text: "First";
                accessible-label: "first step";
                clicked => { root.status = "first-click"; }
            }
            second := LineEdit {
                placeholder-text: "type here";
                accessible-label: "second step";
            }
            third := Button {
                text: "Done";
                accessible-label: "third step";
                clicked => { root.status = "third-click"; }
            }
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p15_keyboard_navigation`.*

## Pattern 16 — a 150–200 ms animation that never blocks input

Use when a short tween (`Theme.m-fast`/`Theme.m-normal`) highlights a change. The state transition animates `tile.background` over the motion token in the render pass, so a click pressed MID-TWEEN is dispatched normally — the `clicks` counter proves every press lands.
**Pitfalls:** sample start → end with `mock_elapsed_time` (pattern 9's technique); declare only an `in` transition when the exit should snap back to the base value; a plain `Box` with a `width: parent.width` child is a binding loop (deprecated in 1.18.1) — fill the slot with a layout and `horizontal-stretch` instead.
1.18.1 surprises: none.

```
// Cookbook pattern 16 — a 150-200 ms animation that never blocks input (P5-B0-3).
//
// The state transition tweens `tile.background` over `Theme.m-normal`; the tween
// runs in the render pass and never sits on the event path, so clicks pressed
// MID-TWEEN are dispatched normally — `clicks` proves every press lands. `tile-color`
// mirrors the animated brush so a test can sample start / mid / end values while
// advancing mocked time (pattern 9's technique).

import { Button } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component AnimationExample inherits Window {
    title: "16 — non-blocking animation";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<bool> lit: false;
    out property<int> clicks: 0;
    out property<color> tile-color: tile.background;

    VerticalLayout {
        padding: Theme.s4;
        tile := Rectangle {
            horizontal-stretch: 1;
            height: Theme.s8;
            border-radius: Theme.r-md;
            background: Theme.surface;
            accessible-role: image;
            accessible-label: "animated tile";
        }
        Button {
            text: "Toggle tile";
            accessible-label: "toggle tile";
            clicked => { root.lit = !root.lit; root.clicks += 1; }
        }
    }

    states [
        lit-state when root.lit: {
            tile.background: Theme.accent;
            in {
                animate tile.background { duration: Theme.m-normal; }
            }
        }
    ]
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p16_nonblocking_animation`.*

## Pattern 17 — a `Timer` countdown

Use when something must count down (a dwell, a retry, pattern 23's toast). The countdown is integral TICKS — `ticks-left` is the source of truth, one decrement per `Theme.m-normal`; `expired` flips at zero and the timer turns OFF (`running: root.started && !root.expired`) because a running Timer burns CPU even between ticks.
**Pitfalls:** literal durations are banned in .slint — express dwell as ticks; `Timer`s do not fire under `init_no_event_loop`, so this test lives in the event-loop binary (pattern 19's file).
1.18.1 surprises: the no-event-loop timer limitation (documented on `init_no_event_loop`).

```
// Cookbook pattern 17 — a Timer countdown (P5-B0-3).
//
// `Timer` is the declarative clock: `interval: Theme.m-normal` (only theme tokens
// are legal durations in .slint), `running` gates it. Each `triggered` fires one
// tick; the countdown is integral TICKS (one per motion token), so `ticks-left`
// is the source of truth and `expired` flips when it reaches zero. `running` is
// bound to `root.started && !root.expired` — an idle or finished timer is OFF,
// because a running Timer burns CPU even between ticks (documented in Slint).
// A real screen renders seconds from ticks (`ticks * interval`); the integral
// form keeps this file free of duration arithmetic.

import { VerticalBox } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component CountdownExample inherits Window {
    title: "17 — timer countdown";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<int> ticks-total: 5;
    in-out property<bool> started: false;
    in-out property<int> ticks-left: root.ticks-total;
    out property<bool> expired: false;
    out property<length> progress: Theme.s6 * root.ticks-left / root.ticks-total;

    VerticalBox {
        padding: Theme.s4;
        Text {
            text: "ticks left: " + root.ticks-left + (root.expired ? "  — expired" : "");
            color: root.expired ? Theme.warning : Theme.text;
            font-size: Theme.t-body;
        }
        bar := Rectangle {
            width: root.progress;
            height: Theme.s2;
            border-radius: Theme.r-sm;
            background: Theme.accent;
            accessible-role: image;
            accessible-label: "countdown progress";
        }
    }

    Timer {
        interval: Theme.m-normal;
        running: root.started && !root.expired;
        triggered => {
            if root.ticks-left > 0 { root.ticks-left -= 1; }
            if root.ticks-left == 0 { root.expired = true; }
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook_event_loop.rs` — `event_loop_patterns`.*

## Pattern 18 — an image from Rust: `SharedPixelBuffer`

Use when an image comes from Rust (QrView's QR codes, avatars). An `image`-typed property carries a `slint::Image` built with `Image::from_rgba8` out of a `SharedPixelBuffer<Rgba8Pixel>`; `image-width/-height` read the buffer dimensions straight off the `image` value.
**Pitfalls:** in 1.18.1 there is no `source-size-*` on the Image element — the `image` value's own `.width/.height` are the source of truth; decode OFF the UI thread (`rl_gui::pixels::png_to_pixels`, `image` crate, S0) and post the result back with `invoke_from_event_loop` (pattern 19).
1.18.1 surprises: the vanished `source-size-*`.

```
// Cookbook pattern 18 — an image from Rust: SharedPixelBuffer (P5-B0-3).
//
// An `image`-typed property carries a `slint::Image` that Rust builds with
// `slint::Image::from_rgba8(buffer)` out of a `SharedPixelBuffer<Rgba8Pixel>` —
// this is exactly what QrView will do for QR codes. `image-width/-height` read
// the buffer dimensions straight off the `image` value (`pixels.width/height` —
// in 1.18.1 there is no more `source-size-*` on the Image element), so tests
// verify the decoded geometry. In production the PNG decode itself runs OFF the
// UI thread (`rl_gui::pixels::png_to_pixels`, `image` crate, S0) and the result
// is posted back with `slint::invoke_from_event_loop` (pattern 19).

import { Theme } from "../theme.slint";

export component PixelBufferExample inherits Window {
    title: "18 — shared pixel buffer";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<image> pixels;
    out property<int> image-width: root.pixels.width;
    out property<int> image-height: root.pixels.height;

    VerticalLayout {
        padding: Theme.s4;
        qr := Image {
            source: root.pixels;
            horizontal-stretch: 1;
            height: Theme.s8;
            image-fit: contain;
            accessible-role: image;
            accessible-label: "decoded image";
        }
        Text {
            text: "decoded: " + root.image-width + " x " + root.image-height + " px";
            color: Theme.muted;
            font-size: Theme.t-caption;
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p18_shared_pixel_buffer`.*

## Pattern 19 — `invoke_from_event_loop` from a worker thread

Use when a worker (a tokio task in the app) must update the UI. The UI thread owns every component; the worker never touches one directly — it posts a closure with `slint::invoke_from_event_loop`, which the event loop executes ON the UI thread.
**Pitfalls:** the closure captures the component only through a `slint::Weak` handle (pattern 20), so a slow worker can never resurrect a dropped screen; the test needs the threading mode (`init_integration_test_with_mock_time` — once per process, so its own binary with a single `#[test]`).
1.18.1 surprises: none.

```
// Cookbook pattern 19 — invoke_from_event_loop from a worker thread (P5-B0-3).
//
// The UI thread owns every component; a worker (a tokio task in the app — a
// std::thread in the test, same mechanics) never touches one directly. It posts
// a closure with `slint::invoke_from_event_loop`, which the event loop executes
// ON the UI thread; `slint::quit_event_loop` inside it ends the test's loop.
// The closure captures the component only through a `slint::Weak` handle
// (pattern 20) so a slow worker can never resurrect a dropped screen.
// `increment-requested` is how a screen triggers such work.

import { Button, VerticalBox } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component InvokeExample inherits Window {
    title: "19 — invoke from event loop";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<int> applied: 0;

    callback increment-requested();

    VerticalBox {
        padding: Theme.s4;
        Button {
            text: "Request increment";
            accessible-label: "request increment";
            clicked => { root.increment-requested(); }
        }
        Text {
            text: "applied: " + root.applied;
            color: Theme.text;
            font-size: Theme.t-body;
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook_event_loop.rs` — `event_loop_patterns`.*

## Pattern 20 — `Weak` handles from callbacks

Use in every long-lived closure that captures a component. Holding a strong `Rc` in such a closure pins the component forever (a leak by design); capture `slint::Weak::new(&app)` instead and `upgrade()` on every fire — the upgrade is `None` once the component is dropped, so a slow callback becomes a no-op rather than resurrecting a dead screen.
**Pitfalls:** the whole pattern lives in the Rust wiring — the .slint side is just a callback + counter.
1.18.1 surprises: none.

```
// Cookbook pattern 20 — Weak handles from callbacks (P5-B0-3).
//
// Callback closures registered from Rust capture the component; holding a strong
// `Rc` in a long-lived closure pins the component forever (a leak by design).
// Capture `slint::Weak::new(&app)` instead and `upgrade()` on every fire: the
// upgrade is `None` once the component is dropped, so a slow callback becomes
// a no-op rather than resurrecting a dead screen. The `.slint` side is a user action
// (`call-note`) firing a callback + counter — the whole pattern lives in the Rust
// wiring the test shows.

import { Theme } from "../theme.slint";

export component WeakExample inherits Window {
    title: "20 — weak handles";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<int> notes: 0;

    callback note();
    // The user action that fires it (e.g. a long-press); the test drives it from Rust.
    public function call-note() { root.note(); }

    Text {
        x: Theme.s4;
        y: Theme.s4;
        text: "notes: " + root.notes;
        color: Theme.text;
        font-size: Theme.t-body;
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p20_weak_handles`.*

## Pattern 21 — filtered and sorted models (`FilterModel` / `SortModel`)

Use when a list is filtered and/or sorted from a base model. The model is assembled on the Rust side (the VM-side equivalent): a base `VecModel` wrapped in a `FilterModel` (keeps rows the closure accepts) and a `SortModel` (live re-sort) — BOTH wrappers attach to the source model's tracker, so a `push_row` on the base re-filters and re-sorts by itself. The component just binds a `ListView` to the `[string]` property.
**Pitfalls:** keep the `Rc` to the base model to mutate it; hand the wrapped chain to the component with `ModelRc::new(wrapped)`.
1.18.1 surprises: none.

```
// Cookbook pattern 21 — filtered and sorted models (P5-B0-3).
//
// The model is assembled on the RUST side (the VM-side equivalent the card
// allows): a base `VecModel` wrapped in a `FilterModel` (keeps rows the closure
// accepts) and a `SortModel` (live re-sort — BOTH wrappers attach to the source
// model's tracker, so `push_row` on the base re-filters and re-sorts by itself).
// The component just binds a `ListView` to the `[string]` property; the test
// pushes the wrapped model in with `app.set_rows(ModelRc::new(sorted))`.
// `visible-count` mirrors `rows.length` so tests observe the outcome.

import { ListView } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component ModelFilterSortExample inherits Window {
    title: "21 — filter and sort models";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<[string]> rows: [];
    out property<int> visible-count: rows.length;

    ListView {
        for row in rows : cell := Rectangle {
            height: Theme.s5;
            background: Theme.surface;
            Text {
                x: Theme.s3;
                text: row;
                color: Theme.text;
                font-size: Theme.t-body;
            }
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p21_filter_and_sort_models`.*

## Pattern 22 — a skeleton / loading state

Use when data is loading and the slot must not jump. `loading` swaps the real content for a skeleton row in the SAME slot — mutually exclusive `visible` bindings, no z-stacking — and the `content-visible`/`skeleton-visible` mirrors let tests assert the swap directly.
**Pitfalls:** keep the skeleton deliberately static (it costs nothing while a long decode runs); layer pattern 17's Timer on top for a "breathing" pulse.
1.18.1 surprises: none.

```
// Cookbook pattern 22 — a skeleton / loading state (P5-B0-3).
//
// `loading` swaps the real content for a skeleton row — a `Theme.muted` bar in
// the same slot (mutually exclusive `visible` bindings, no z-stacking) — so the
// layout never jumps when data arrives. A screen that wants a "breathing" pulse
// layers on pattern 17's Timer; the skeleton itself is deliberately static so it
// costs nothing while a long decode is running. Visibility mirrors are `out`
// properties so tests assert the swap directly.

import { VerticalBox } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component SkeletonExample inherits Window {
    title: "22 — skeleton loading";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<bool> loading: false;
    in-out property<string> content: "RTM balance";

    out property<bool> content-visible: !root.loading;
    out property<bool> skeleton-visible: root.loading;

    VerticalBox {
        padding: Theme.s4;
        Text {
            visible: root.content-visible;
            text: root.content;
            color: Theme.text;
            font-size: Theme.t-title;
            accessible-role: text;
            accessible-label: "content";
        }
        Rectangle {
            visible: root.skeleton-visible;
            width: Theme.s6;
            height: Theme.s3;
            border-radius: Theme.r-sm;
            background: Theme.muted;
            accessible-role: image;
            accessible-label: "skeleton row";
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p22_skeleton_loading`.*

## Pattern 23 — a toast that auto-dismisses

Use for transient confirmations ("copied", "sent"). The toast is a `Theme.surface` chip pinned to the top edge; `show-toast(message)` (the native entry point) sets the text, shows it and resets `ticks-left` to `dismiss-after-ticks`; a `Timer` (one tick per `Theme.m-normal`, `running: root.toast-shown`) counts down and flips `toast-shown` off — the dismissal is purely declarative. Re-showing while visible simply resets the counter.
**Pitfalls:** a literal dwell is banned in .slint — express it in TICKS (`dismiss-after-ticks: 5` ≈ 1 s at m-normal); this test runs in the event-loop binary.
1.18.1 surprises: none.

```
// Cookbook pattern 23 — a toast that auto-dismisses (P5-B0-3).
//
// The toast is a `Theme.surface` chip pinned to the top edge. Showing it
// (`show-toast`, the native entry point) starts a `Timer` at one tick per
// `Theme.m-normal`; `ticks-left` counts down and `toast-shown` flips off when it
// runs out, so the dismissal is purely declarative. Re-showing while visible
// simply resets the counter. Literal durations are banned in .slint, so the
// dwell is expressed in TICKS (`dismiss-after-ticks: 5` ≈ 1 s at m-normal).

import { Theme } from "../theme.slint";

export component ToastExample inherits Window {
    title: "23 — auto-dismiss toast";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<string> toast-text: "";
    in-out property<bool> toast-shown: false;
    in-out property<int> dismiss-after-ticks: 5;
    in-out property<int> ticks-left: 0;

    public function show-toast(message: string) {
        root.toast-text = message;
        root.toast-shown = true;
        root.ticks-left = root.dismiss-after-ticks;
    }

    Rectangle {
        visible: root.toast-shown;
        x: 0;
        y: 0;
        width: 100%;
        height: Theme.s5;
        background: Theme.surface;
        accessible-role: image;
        accessible-label: "toast";

        Text {
            x: Theme.s3;
            y: Theme.s1;
            text: root.toast-text;
            color: Theme.text;
            font-size: Theme.t-body;
        }
    }

    Timer {
        interval: Theme.m-normal;
        running: root.toast-shown;
        triggered => {
            if root.ticks-left > 1 { root.ticks-left -= 1; }
            else { root.toast-shown = false; }
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook_event_loop.rs` — `event_loop_patterns`.*

## Pattern 24 — a disabled/busy button during async work

Use for a send button during async work — the double-send guard. The click flips `busy`: the material `Button` takes an `enabled` property (there is NO `disabled` property), so the button greys and its clicks are SWALLOWED — `processed` only advances on live clicks. A `Spinner` appears while busy, and a `Timer` (one tick per `Theme.m-normal`) stands in for the async work: when it fires, `busy` clears and `finished` records the result.
**Pitfalls:** `accessible-enabled` follows `enabled`, so tests assert the a11y state too; this test runs in the event-loop binary.
1.18.1 surprises: no `disabled` property on `Button`.

```
// Cookbook pattern 24 — a disabled/busy button during async work (P5-B0-3).
//
// The click flips `busy`: the material `Button` takes an `enabled` property (there
// is NO `disabled` property), so the button is greyed and its clicks SWALLOWED —
// `processed` only advances on live clicks, which is exactly the double-send
// guard. A `Spinner` appears while busy, and a `Timer` (one tick per
// `Theme.m-normal`) stands in for the async work: when it fires, `busy` clears
// and `finished` records the result. `accessible-enabled` follows `enabled`, so
// tests assert the a11y state too.

import { Button, HorizontalBox, Spinner } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component BusyButtonExample inherits Window {
    title: "24 — busy button";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in-out property<bool> busy: false;
    out property<bool> finished: false;
    out property<int> processed: 0;

    HorizontalBox {
        padding: Theme.s4;
        Button {
            text: "Send";
            enabled: !root.busy;
            accessible-label: "send";
            clicked => {
                root.processed += 1;
                root.busy = true;
                root.finished = false;
            }
        }
        Spinner {
            visible: root.busy;
        }
        Text {
            text: root.finished ? "done" : (root.busy ? "working" : "idle");
            color: Theme.muted;
            font-size: Theme.t-body;
        }
    }

    Timer {
        interval: Theme.m-normal;
        running: root.busy;
        triggered => {
            root.busy = false;
            root.finished = true;
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook_event_loop.rs` — `event_loop_patterns`.*

## Pattern 25 — copying text to the clipboard behind a `Clipboard` trait

Use when the user copies an address or a hash — always an explicit user action (PLAN §7 closed lane). The button's `clicked` fires `copy-requested`; the view-model side calls `rl_gui::clipboard::Clipboard::copy_text` on the production `ArboardClipboard` (arboard, S0 sign-off, Michael 11-07) or on a FAKE in tests. The outcome lands in `copy-status` — "" is neutral, "copied" renders in `Theme.success`, "copy failed" in `Theme.danger`.
**Pitfalls:** `ArboardClipboard::new` fails in headless environments (no X11/Wayland session) — the caller decides what that means (a "copy failed" status, never a panic); nothing in this crate writes to the clipboard without an explicit user action.
1.18.1 surprises: none.

```
// Cookbook pattern 25 — copying text to the clipboard behind a Clipboard trait (P5-B0-3).
//
// The screen never names `arboard`: the button's `clicked` fires
// `copy-requested`, and the view-model side calls `rl_gui::clipboard::Clipboard`
// on the production `ArboardClipboard` (S0, Michael 11-07) or a FAKE in tests.
// The outcome lands in `copy-status` — "" is neutral, "copied" renders in
// `Theme.success`, "copy failed" in `Theme.danger`. Copying is always an
// explicit user action (PLAN §7 closed-lane rule: nothing reaches the clipboard
// without one).

import { Button, HorizontalBox } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component CopyClipboardExample inherits Window {
    title: "25 — copy to clipboard";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    in property<string> address: "";
    in-out property<string> copy-status: "";

    callback copy-requested();

    HorizontalBox {
        padding: Theme.s4;
        Text {
            text: root.address;
            color: Theme.text;
            font-size: Theme.t-body;
            accessible-role: text;
            accessible-label: "address";
        }
        Button {
            text: "Copy";
            accessible-label: "copy address";
            clicked => { root.copy-requested(); }
        }
        Text {
            text: root.copy-status;
            color: root.copy-status == "copy failed" ? Theme.danger : Theme.success;
            font-size: Theme.t-caption;
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p25_clipboard_copy`.*

---

## Pattern 26 — a long unbreakable id at the minimum width (`char-wrap`)

Use when a screen shows an asset id, a txid or an address in full: one word with no spaces. At `Theme.min-width` (480x360, a SUPPORTED size) `wrap: word-wrap` cannot break that word — the glyphs clip mid-character at the window edge (the asset-detail shot caught it: the 64-char id run on past the right edge). `wrap: char-wrap` breaks anywhere, so the id wraps to a second line and the full string stays readable; wrap the column in a Flickable (pattern 10) so the extra line grows the scroll height instead of squeezing the rows below. `ellipsize` does not exist on the base `Text` item in 1.18.1 — wrapping is the only way to keep all of the text.
**Pitfalls:** `word-wrap` silently clips unbreakable words (no error, no ellipsis) — verify id/hash rows in the 480x360 shot. A bare `VerticalBox` as the Window's direct child stretches its `Text` children to fill the window height — measure a Text's wrap inside the real screen shape (a `Flickable` column) or the test reads the stretch, not the wrap.

```
// Cookbook pattern 26 — a long unbreakable id at the minimum width (P5-A4-1b).
import { VerticalBox } from "std-widgets.slint";
import { Theme } from "../theme.slint";

export component LongTextExample inherits Window {
    title: "26 — long text wrap";
    min-width: Theme.min-width;
    min-height: Theme.min-height;
    background: Theme.bg;

    // "char" or "word": which TextWrap mode the id row uses.
    in property<string> wrap-mode: "char";
    in property<string> long-id: "";
    in property<string> short-line: "";

    flick := Flickable {
        width: parent.width;
        height: parent.height;
        column := VerticalLayout {
            width: parent.width;
            alignment: start;
            cross-axis-alignment: stretch;
            padding: Theme.s4;
            spacing: Theme.s3;

            long-id-t := Text {
                text: root.long-id;
                wrap: root.wrap-mode == "char" ? char-wrap : word-wrap;
                color: Theme.muted;
                font-size: Theme.t-caption;
                accessible-role: text;
                accessible-label: "long id";
            }
            Text {
                text: root.short-line;
                color: Theme.text;
                font-size: Theme.t-caption;
                accessible-role: text;
                accessible-label: "short line";
            }
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_cookbook.rs` — `p26_long_text_wrap`.*

---

## Pattern 27 — a choice chip row: selection is a look, never `disabled`

Use for every one-of-N picker: the send fee preset (Minimum/Priority/Custom, P6-V06), the settings currency (10 chips), the theme (Light/Dark/System) and the IPFS preview policy (Ask first/Always on/Off). The anti-pattern this replaces: showing "selected" by making the other `KitButton`s `disabled` — a disabled button takes no click or key, so only the selected chip was pressable and every row was stuck on its first value (fee on Normal, currency on USD, theme on Light, IPFS on Ask first). Here **selected is a look** (accent fill + on-accent label); an unselected chip is fully enabled, clickable and focus-reachable.

**The two components** (`ui/components/chip.slint`, exported from `kit.slint`):

- `KitChip { text, selected, disabled, clicked }` — one chip: a `Rectangle` + `Text` + `TouchArea`. It deliberately has **no** `FocusScope` — the row is the tab stop, not each chip. The `Text` carries `accessible-role: none` so an accessible-label search hits the gesture item, not the label. The `TouchArea` exposes `accessible-role: button`, `accessible-label: text`, `accessible-checkable: true`, `accessible-checked: selected` and `accessible-enabled: !disabled` — enabled follows `disabled` **only**, never `selected` (that is the whole fix; the test asserts an unselected chip is `accessible_enabled`).
- `KitChipRow { options: [string], selected-index, disabled, changed(index) }` — a `FocusScope` over a `HorizontalLayout` with a `for opt[idx] in root.options : KitChip` loop (1.18.1 takes an array property as the for-source directly). One tab stop per row. While focused: `Key.LeftArrow`/`Key.RightArrow` move the selection (clamped — the material TabWidget focus-scope pattern; a press at the edge is a no-op), `Key.Space`/`Key.Return` re-fire the current selection. A real `disabled` ("can't choose this now") keeps its meaning: the whole row goes inert — surface/muted chips, the TouchAreas `enabled: false`, and `key-pressed` returns `reject`.
- `selected-index` is `in` (one-way): the screen's global / view model stays authoritative — the row renders the index and reports new choices through `changed(idx)`, which the screen applies to the global and then fires its callback. The row never writes the index itself.

```
// The fee preset row (ui/screens/send.slint) — the VM stays untouched:
// `SendForm.preset-changed(idx)` is the same callback the old buttons fired.
fee-row := KitChipRow {
    options: ["Minimum", "Priority", "Custom"];
    selected-index: SendForm.preset-index;
    spacing: Theme.s2;
    changed(idx) => {
        SendForm.preset-changed(idx);
    }
}
```

**Pitfalls:**
- Do NOT give each chip a `FocusScope` (a `FocusScope` is a tab stop by default — four chips would mean four tab stops for one logical row) and do NOT express selection through `disabled` (the bug).
- A `Text` next to/below a control that reuses the same string makes `find_by_accessible_label(…).next()` hit the inert `Text` (declared first in traversal) — keep the chip's label `Text` at `accessible-role: none` and address the chip by its TouchArea label.
- In a headless test the arrow keys are dispatched at the window (`window().dispatch_event(WindowEvent::KeyPressed { text: Key::RightArrow.into() })`) after focusing the row (the host's `focus-target()` → `row.focus()`); the test backend delivers pointer clicks on the chips because they are enabled.

*Driven by: `crates/rl-gui/tests/ui_components.rs` — `kit_chip_selected_is_a_look_never_disabled` (solo chip render in both themes, the unselected-chip-is-enabled assertion, click moves the selection, arrow-key navigation clamped, a disabled row inert), exercised in the real screens by `tests/ui_send_form.rs` (click Priority → preset 1 + rate line, Minimum → preset 0; click Custom → the field appears) and `tests/ui_settings.rs` (click CAD/Dark/System/IPFS Off). The example window is `ChipHost` in `ui/components/hosts.slint`.*

---

## Pattern 28 — the nav rail: one component, in-flow column and narrow-window panel

Use for the six main destinations (Home, Activity, Assets, Futures, Address book, Settings and its pages). At window widths of 720 px and up it renders as a fixed left column and the screens are offset by its width; below that, the top bar's menu button opens the same rail as an overlay panel above a scrim. It is NOT shown on onboarding, the lock screen or the review sheets — `app.slint`'s `rail-screen` route list decides (routes 5, 6, 8, 12, 15 and 16..=19); the component file only draws what it is told.

**The parts** (`ui/components/nav-rail.slint`, exported from `kit.slint`; the VM reaches the `Nav` global through `hosts.slint`, which re-exports it — build.rs compiles hosts.slint last, so its exports define the generated module):

- `Nav` global — the shared state: `in-out open` (the narrow panel; display state — a pick or a scrim tap closes it right away), `callback item-selected(route: int)` (the `Screen` discriminant from `src/vm/router.rs`). The selection highlight is NOT a property here: `NavRail.selected-route` is a plain `in` input that app.slint binds to `Router.route`, so the lit row always follows the router with no view-model mirror — and the shot scenes (which set `Router.route` but run no view-models) show it too. The row whose destination is shown carries the accent fill; the settings pages 17..=19 keep the Settings row lit.
- `NavRow inherits FocusScope` — one destination: a 40 px row (s6+s2), the KitListRow selection look (accent fill + on-accent label) when `selected`, the label `Text` at `accessible-role: none` and the TouchArea carrying `accessible-role: list-item`, `accessible-checkable/checked` and `accessible-label: label`. Space/Return fire the pick while the row holds focus (the button.slint key-pressed pattern); click and key both close the panel first (`Nav.open = false`) then fire.
- `NavRail inherits Rectangle` — the width s8*3 (144 px — the widest label, "Address book", fits at t-body + s4 margins), surface background, 1 px right hairline, the brand line + the six rows (discriminants Home 5 / Activity 6 / Assets 12 / Futures 8 / Address book 15 / Settings 16).
- `KitMenuButton` — 32×32, three bars, a TouchArea (role button, label "Menu"); it sits in app.slint's top bar below the breakpoint and toggles `Nav.open`.

```
// app.slint — owns the breakpoint (theme.slint has no width tokens):
in property<length> rail-min-width: 720px;
in property<bool> rail-screen:
    Router.route == 5 || Router.route == 6 || Router.route == 8 ||
    Router.route == 12 || Router.route == 15 ||
    (Router.route >= 16 && Router.route <= 19);
in property<bool> rail-shown: root.rail-screen && self.width >= root.rail-min-width;
in property<length> rail-w: root.rail-shown ? Theme.s8 * 3 : 0px;
// P6-V10: the top strip is permanent (KitTopStrip, components/top-strip.slint) on every
// route but the lock screen and onboarding; Menu shows in it only on a rail screen below
// the breakpoint, Home + the lock icon always (Home not on Home itself).
in property<bool> strip-shown: Router.route >= 5 && Router.route <= 19;
in property<length> topbar-h: root.strip-shown ? Theme.s7 : 0px;

// Every screen (all 21) gets the same four lines:
home-screen := HomeScreen { visible: Router.route == 5; x: root.rail-w; y: root.topbar-h;
                            width: parent.width - root.rail-w; height: parent.height - root.topbar-h; }

// The strip's Menu renders only below the breakpoint; the scrim and the rail
// instance are declared LAST in the FocusScope, so the open panel covers it.
```

**Pitfalls:**
- A rail pick is a **stack reset, not a push**: the VM's `nav_to` goes through `RouterVm::reset_to_home_then`, so the stack becomes `[Home]` or `[Home, X]` and Escape always returns Home (PLAN §7.2). A rail pick must never call `navigate` (which pushes) — then Escape would pop to whatever deeper screen the user came from.
- The screens live inside `scope := FocusScope`, so a binding in a screen declaration reads the App's properties with `root.` — `parent.` resolves to the FocusScope, which has no `rail-w` (a "no such property" compile error is usually exactly this mix-up).
- The panel and the in-flow rail are ONE `NavRail` instance (declared once, drawn last; `visible: rail-screen && (rail-shown || Nav.open)`). Two instances would double the accessible rows.

*Driven by: `crates/rl-gui/tests/ui_nav.rs` — six node-less tests through accessible clicks and window key events only (no `vm.navigate`): from Home every main screen is reachable and Escape returns; a rail pick never leaves a deeper stack; Home's "See all" opens Activity; the welcome screen opens Create/Restore/Import; the Settings root links to Network/Security/About; at 480×360 the menu button opens the same list (a pick closes the panel, the scrim closes it too).*

## Pattern 29 — an absolutely-positioned tile grid (no layout, no `ListView`)

Use when a fixed set of small items must ALL be visible at once — never scrolling — in a grid whose column count depends on the window width (the onboarding words screen: 24 seed words as a numbered 4×6 grid, 3×8 at the minimum window). A layout (`GridLayout`/`VerticalLayout`) or a `ListView` both fight this: a lazy `ListView` only instantiates visible rows (words 23/24 are absent until scrolled, so a "all 24 fit" geometry test can't see them), and a layout adds a solver pass for a placement that is a pure function of the index. The tile positions are computed straight from the loop index the way the Slint tutorial places multiple tiles: `x = mod(i, cols) * (cell-w + gap)` and `y = floor(i / cols) * (cell-h + gap)`, so the grid's height is the row sum and nothing is measured.

**Pitfalls:**
- 1.18.1 arithmetic: `/` between integers yields a float; there is NO `%` operator — `Math.mod(i, cols)` (int in, int out); `Math.floor`/`Math.ceil` take floats and return ints (`rows: Math.ceil(length / cols)`).
- The column-count breakpoint is a literal pixel width with a comment deriving it (like the badge-column constants in home.slint/activity.slint) — theme.slint has no width tokens, and the cell size is `self.cols == 4 ? Theme.s5 : Theme.t-body * 1.25` (at the minimum window the cells pack to the measured Inter body-line height ≈ t-body × 1.25 so eight rows fit the 360 px window).
- Each tile carries its own `accessible-label` ("word \{i + 1}") — the grid Rectangle is `content-info` per tile, not one blob.
- The geometry test must read every tile's window position at BOTH the default and the minimum size and assert each is inside the window (the `ListView`'s lazy rows made the pre-fix test vacuously green for the last two words).

```
// onboarding-create.slint — the 24-word grid (Fable 031 B6).
import { Theme } from "../theme.slint";

export component WordsGridExample inherits Rectangle {
    width: parent.width;

    // 4 columns when a cell can hold number + gap + word (s3*2 + s4 + s2 +
    // 72 px budget = 120 px each, + three s1 gaps = 492 px — measured);
    // below that (the minimum window) the decision's 3 × 8.
    out property<int> cols: self.width >= 492px ? 4 : 3;
    out property<length> cell-w: (self.width - (self.cols - 1) * Theme.s1) / self.cols;
    out property<length> cell-h: self.cols == 4 ? Theme.s5 : Theme.t-body * 1.25;
    out property<int> rows: Math.ceil(Onboarding.words.length / self.cols);

    height: self.rows * self.cell-h + (self.rows - 1) * Theme.s1;

    for w[i] in Onboarding.words : cell := Rectangle {
        x: Math.mod(i, words-grid.cols) * (words-grid.cell-w + Theme.s1);
        y: Math.floor(i / words-grid.cols) * (words-grid.cell-h + Theme.s1);
        width: words-grid.cell-w;
        height: words-grid.cell-h;
        background: Theme.surface;
        border-radius: Theme.r-sm;
        accessible-role: AccessibleRole.content-info;
        accessible-label: "word \{i + 1}";
        HorizontalLayout {
            width: parent.width;
            height: parent.height;
            spacing: Theme.s2;
            padding-left: Theme.s3;
            cross-axis-alignment: center;
            Text { text: "\{i + 1}"; color: Theme.muted; font-size: Theme.t-caption; width: Theme.s4; }
            Text { text: w; color: Theme.text; font-size: Theme.t-body; font-weight: 500; }
        }
    }
}
```
*Driven by: `crates/rl-gui/tests/ui_onboarding_create.rs` — the two node-less geometry tests assert all 24 word tiles sit inside the window at 1024×700 and at 480×360 (4×6 vs 3×8).*

---

## Pattern 30 — a kit scrollbar bound to a Flickable (P6-MT1a)

The std-widget `ScrollView` draws a platform-style bar (hover buttons, 14 px, scheme-blind
colours). For a theme-token bar, give the bare `Flickable` a `KitScrollbar`
(`ui/components/scrollbar.slint`) and bind the three inputs to the Flickable:

```slint
import { KitScrollbar } from "./components/kit.slint";

// The Flickable must sit in a RECTANGLE that stretches (a plain layout child
// with vertical-stretch works too — the Rectangle gives a deterministic box).
steps-box := Rectangle {
    horizontal-stretch: 1;
    vertical-stretch: 1;

    steps-scroll := Flickable {
        width: parent.width;
        height: parent.height;

        VerticalLayout {
            width: parent.width;
            height: self.preferred-height;   // the content's natural height
            // ...rows...
        }
    }

    // Self-sized: the 8 px theme track, as tall as the viewport. Only the
    // position and the three bindings are the caller's job.
    steps-bar := KitScrollbar {
        x: parent.width - self.width;
        viewport-y <=> steps-scroll.content-y;   // two-way: thumb drag scrolls
        viewport-height: steps-scroll.height;
        content-height: steps-scroll.content-height;
    }
}
```

The component computes everything else: `maximum = content-height - viewport-height`,
`shown` (visible only while the content is taller than the viewport — the bar
disappears at 1024×700 on its own), thumb length = the visible fraction of the
track clamped to `Theme.scrollbar-min-thumb` (40 px), thumb position = the scroll
fraction. Dragging: the whole 8 px track is the touch target (role `slider`,
label `"scroll position"`); on down the press point is saved, on move the thumb
shifts by the pointer delta (clamped to the track) and the thumb position maps
back to `content-y` — the same math as Slint's fluent `ScrollView`
(`widgets/fluent/scrollview.slint`), minus the buttons.

Pitfalls:
- `viewport-y <=> flick.content-y` is the ONLY way the bar drives the Flickable
  (the Flickable clamps `content-y` to `[-maximum, 0]` itself, so the thumb stays
  in travel on its own).
- A child with an explicit `width: parent.width` inside a padded layout bypasses
  the padding (fixed at the full layout width, centred — it sits on the border);
  let children stretch instead (M2 root cause).
- In the test backend, elements below the fold are not findable — scroll first,
  then look (see Pattern 12).
- `mock_drag` presses once and moves straight to the target; depending on where
  the press lands the thumb may still fall short of the bottom — the test
  repeats the drag (loop of 8) until it rests at the bottom of its travel.

*Driven by: `crates/rl-gui/tests/it/ui_components.rs` — `window_opens_at_design_size`,
`create_steps_show_the_bar_and_scroll_to_verify_at_the_minimum_window`,
`create_steps_fit_the_design_window_without_the_bar`,
`services_done_scrolls_into_view_and_the_thumb_follows_at_the_minimum_window`,
`services_fit_the_design_window_without_the_bar`,
`services_cards_have_equal_insets_and_rows_stay_inside_their_cards`. The kit-1 gallery
shows the bar (`demo-flick` / `demo-bar`).*

---

## Pattern 31 — icons are vector shapes, never font characters (P6-M13)

**Rule: no icon depends on a glyph outside Inter.** The app bundles Inter only. A
character Inter lacks ("✎", "✕", "⧉" — the address book's edit/delete and tx-detail's
copy buttons) renders on Linux through a system fallback font and as an empty box on
Windows, which has no fallback (personal-test FINDINGS M13). Arrows, "≈" and ASCII are
in Inter; anything else that is an icon is a shape.

`KitIcon` (`ui/components/icons.slint`, exported from `kit.slint`) strokes one `Path`
per key: `commands-for(key)` returns SVG path data in a 24 × 24 view box, drawn as a
2 px (`Theme.s1 / 2`) round-capped stroke in the colour the caller passes (a Theme
token). The key is the glyph the button used to draw, so screens keep
`icon: "✎"` and nothing else changes. `KitIconButton` draws a `KitIcon` instead of a
`Text`; an unknown key draws **nothing** (no text fallback — on Linux a fallback would
hide the missing shape again).

```slint
// icons.slint — one branch per icon (keep the strokes inside 3..21 so they stay in the box):
pure function commands-for(k: string) -> string {
    if (k == "✕") {
        return "M 6 6 L 18 18 M 18 6 L 6 18";       // delete / close
    }
    if (k == "⧉") {
        return "M 9 9 L 19 9 L 19 19 L 9 19 Z M 15 9 L 15 5 L 5 5 L 5 15 L 9 15"; // copy
    }
    // …
    return "";
}

shape := Path {
    width: parent.width;
    height: parent.height;
    viewbox-width: 24;
    viewbox-height: 24;
    commands: root.commands-for(root.key);   // a bound string is parsed at run time
    fill: transparent;
    stroke: root.color;
    stroke-width: Theme.s1 / 2;
    stroke-line-cap: round;
    stroke-line-join: round;
}

// A screen — unchanged:
row-edit-b := KitIconButton { icon: "✎"; accessible-text: "Edit " + item.label; }
// A bare icon (e.g. a title-bar control inside your own TouchArea):
KitIcon { key: "✕"; color: Theme.muted; }
```

**Adding an icon** (P6-M16's minimize/maximize/close come this way): one branch in
`commands-for`, the key in `ICON_KEYS` in `tests/it/ui_components.rs`, then use it.

**Pitfalls:**
- Do not draw an icon with `Text`, and do not add an icon font: a font is a new asset
  and still fails for the next glyph someone picks.
- `stroke-width` is a logical length and does not scale with the view box; the shapes
  are drawn 1:1 (24 px box, 24-unit view box).
- Bind `icon:` to a string **literal** on screens: the grep test cannot check an
  expression (only the test hosts in `hosts.slint` may bind one).
- `KitListRow`'s `icon` is a different thing — a leading letter drawn as text — so it
  must stay printable ASCII (the grep test checks that too).

*Driven by: `crates/rl-gui/tests/it/ui_components.rs` —
`kit_icons_draw_inside_their_box_in_every_scheme_and_mode` (every key on the software
renderer, light and dark, Classic/Blue/Ink: ink inside the 24 px box, none outside it,
some pixels in the icon colour; an unknown key draws nothing),
`every_ui_icon_value_has_a_shape` (greps every `icon:` under `ui/`: each KitIconButton
literal must draw and be in `ICON_KEYS`; other elements' values printable ASCII; no
non-literal outside `hosts.slint`), and `kit_icon_button_render_click_keyboard_disabled`
(the button's icon is `KitIcon::shape`, not text).*

---

*Part 1 (patterns 1–12) landed in P5-B0-2; part 2 (patterns 13–25) landed in P5-B0-3; pattern 26 landed in P5-A4-1b; pattern 27 landed in P5-FX-029; pattern 28 landed in P5-FX-002a; pattern 29 landed in P5-FX-031b; pattern 30 landed in P6-MT1a; pattern 31 landed in P6-M13.*
