# Slint cookbook — patterns verified against Slint 1.18.1

This is the pattern library PLAN §7.5 point 1 promises the GUI work: every snippet below is
**exactly the file that compiles** in `crates/rl-gui`, and each one is driven by a `#[test]`
in `crates/rl-gui/tests/ui_cookbook.rs` against the pinned 1.18.1. Later cards copy patterns
from here instead of re-deriving them; when a card needs a pattern that is missing, it adds
it here (example + test, same card).

## How the examples are wired

* One file per pattern: `crates/rl-gui/ui/cookbook/NN-*.slint`, quoted verbatim below.
* `crates/rl-gui/ui/cookbook/all.slint` re-exports the app shell, `Theme` and all twelve
  components in one module; `build.rs` compiles `ui/app.slint` and then `all.slint`, and
  `slint::include_modules!()` picks up the last one.
* Tests run headless on the `i-slint-backend-testing` backend with mocked time
  (`init_no_event_loop` per test thread — the platform is thread-local, so the tests run
  in parallel).
* Verify with `cargo test -p rl-gui --test ui_cookbook` (green as of P5-B0-2).

Every pattern's window binds `Theme.min-width/-height`, `Theme.bg` and theme tokens only —
never literal colours, sizes or durations (PLAN §7).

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

*Part 1 (patterns 1–12) landed in P5-B0-2; later P5-B0 cards extend the list.*
