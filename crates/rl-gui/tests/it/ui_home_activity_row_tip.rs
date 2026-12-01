//! P6-X111-f1: the pointer on a row's badge (Home and Activity) shows the
//! badge's long sentence beside it. Node-less: the rows and the locks arrive
//! through the VM's own paths, the pointer, the wheel and the keys through the
//! window.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, ElementRoot, init_no_event_loop, mock_elapsed_time,
};
use rl_core::api::{FutureDirection, FutureLock, RewardTag, TxStatus, TxSummary};
use rl_core::{BlockHash, Txid};
use rl_gui::events::{TipInfo, UiFlush};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalPosition};

use crate::support::input::{click, press_key};
use crate::support::route_to;

type Vm = Rc<Mutex<AppVm>>;

const TIP: u32 = 1_000;
const SIZES: [(f32, f32); 2] = [(1024.0, 700.0), (480.0, 360.0)];
const SCREENS: [Screen; 2] = [Screen::Home, Screen::Activity];
/// The rows' sentences, top to bottom (see [`rows`]).
const WANT: [&str; 5] = [
    "unlocks in ~9 blocks (~18 min)",
    "Spendable",
    "A mining reward.",
    "A mining reward and a smartnode reward.",
    "A smartnode reward.",
];

fn app_on(screen: Screen) -> (Rc<rl_gui::App>, Vm) {
    thread_local! {
        static PLATFORM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if !PLATFORM.with(|p| p.replace(true)) {
        init_no_event_loop();
    }
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        screen,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    (app, vm)
}

fn tx(id: u8, timestamp: i64, reward: Option<RewardTag>) -> TxSummary {
    TxSummary {
        txid: Txid::of(&[id]),
        height: Some(TIP),
        timestamp,
        status: TxStatus::Confirmed,
        net_sats: 2_000_000_000,
        label: None,
        instant_locked: false,
        consolidation: false,
        reward,
        issue: None,
        kind: Default::default(),
    }
}

fn lock(id: u8, spendable: bool) -> FutureLock {
    FutureLock {
        txid: Txid::of(&[id]),
        amount_sats: 2_000_000_000,
        maturity: Some(10),
        lock_time: None,
        confirmed_height: Some(TIP),
        confirmed_time: Some(1_700_000_000),
        spendable,
        direction: FutureDirection::Incoming,
        recipient: None,
    }
}

/// A locked future, an unlocked one, then one of each reward, newest first.
fn rows() -> Vec<TxSummary> {
    vec![
        tx(1, 900, None),
        tx(2, 800, None),
        tx(3, 700, Some(RewardTag::Mined)),
        tx(4, 600, Some(RewardTag::MinedAndNode)),
        tx(5, 500, Some(RewardTag::Node)),
    ]
}

fn locks() -> Vec<FutureLock> {
    vec![lock(1, false), lock(2, true)]
}

fn flush(vm: &Vm, height: u32, txs: Vec<TxSummary>) {
    vm.lock().expect("vm lock").handle_flush(&UiFlush {
        tip: Some(TipInfo {
            height,
            hash: BlockHash::of(&[9]),
            chainlocked: true,
        }),
        txs,
        ..Default::default()
    });
    settle(20);
}

/// `screen` with [`rows`] plus `more` older normal payments under them.
fn seeded(screen: Screen, (w, h): (f32, f32), more: u8) -> (Rc<rl_gui::App>, Vm) {
    let (app, vm) = app_on(screen);
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: w,
            height: h,
        }));
    let mut all = rows();
    all.extend((0..more).map(|i| tx(50 + i, 400 - i64::from(i), None)));
    if screen == Screen::Activity {
        flush(&vm, TIP, vec![]);
        let mut v = vm.lock().expect("vm lock");
        v.apply_activity_page(None, &all);
        v.apply_aux(locks(), vec![]);
    } else {
        all.truncate(5);
        flush(&vm, TIP, all);
        vm.lock().expect("vm lock").apply_future_badges(locks());
    }
    settle(100);
    (app, vm)
}

fn settle(ms: u64) {
    for _ in 0..ms.div_ceil(10) {
        mock_elapsed_time(Duration::from_millis(10));
    }
}

/// A scroll ends with its 180 ms animation.
fn wheel(app: &rl_gui::App, at: LogicalPosition, delta_y: f32) {
    app.window().dispatch_event(WindowEvent::PointerScrolled {
        position: at,
        delta_x: 0.0,
        delta_y,
    });
}

fn centre(e: &ElementHandle) -> LogicalPosition {
    let (p, s) = (e.absolute_position(), e.size());
    LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0)
}

fn point_at(app: &rl_gui::App, e: &ElementHandle) {
    app.window().dispatch_event(WindowEvent::PointerMoved {
        position: centre(e),
    });
}

fn pointer_away(app: &rl_gui::App) {
    app.window().dispatch_event(WindowEvent::PointerExited);
    settle(10);
}

/// The badges whose centre a pointer reaches (inside the window and, on Home,
/// under the top strip), with their place among [`WANT`], top to bottom.
fn badges(app: &rl_gui::App) -> Vec<(usize, ElementHandle)> {
    let h = app
        .window()
        .size()
        .to_logical(app.window().scale_factor())
        .height;
    let mut all: Vec<ElementHandle> =
        ElementHandle::find_by_element_id(app, "KitHistoryRow::row-badge").collect();
    all.sort_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y));
    all.into_iter()
        .enumerate()
        .filter(|(_, e)| (60.0..h - 12.0).contains(&centre(e).y))
        .collect()
}

fn tip(app: &rl_gui::App) -> Option<ElementHandle> {
    ["HomeScreen::row-tip", "ActivityScreen::row-tip"]
        .into_iter()
        .find_map(|id| ElementHandle::find_by_element_id(app, id).next())
}

fn tip_text(app: &rl_gui::App) -> Option<String> {
    tip(app).map(|t| t.accessible_label().unwrap_or_default().to_string())
}

/// The pointer on badge `e`, the kit's 300 ms gone: the tip says `want`.
fn hover(app: &rl_gui::App, e: &ElementHandle, want: &str, at: &str) {
    point_at(app, e);
    settle(310);
    assert_eq!(tip_text(app).as_deref(), Some(want), "{at}");
}

fn boxed(e: &ElementHandle) -> (f32, f32, f32, f32) {
    let (p, s) = (e.absolute_position(), e.size());
    (p.x, p.y, s.width, s.height)
}

/// The visible focus rings (x, y, width, height).
fn rings(app: &rl_gui::App) -> Vec<(f32, f32, f32, f32)> {
    ElementHandle::find_by_element_type_name(app, "KitFocusRing")
        .map(|e| boxed(&e))
        .filter(|r| r.2 > 0.0 && r.3 > 0.0)
        .collect()
}

/// Home at the smallest window starts with its rows under the fold: scroll
/// them up as a user does.
fn rows_in_view(app: &rl_gui::App, h: f32) {
    for _ in 0..40 {
        if badges(app).len() >= 2 {
            return;
        }
        wheel(
            app,
            LogicalPosition::new(app.window().size().to_logical(1.0).width / 2.0, h - 40.0),
            -20.0,
        );
        settle(300);
    }
    panic!("no two badges come into view");
}

#[test]
fn the_badge_under_the_pointer_shows_its_sentence() {
    for screen in SCREENS {
        for (w, h) in SIZES {
            let (app, _vm) = seeded(screen, (w, h), 0);
            rows_in_view(&app, h);
            let seen = badges(&app);
            let at = format!("{screen:?} at {w}x{h}");
            if h > 500.0 {
                assert_eq!(seen.len(), WANT.len(), "{at}: every badge is in view");
            }
            // Row 1 and the last visible row, then every one of them.
            pointer_away(&app);
            assert!(tip(&app).is_none(), "{at}: no tip at rest");
            for (i, e) in &seen {
                let at = format!("{at}, row {i}");
                point_at(&app, e);
                settle(10);
                assert!(tip(&app).is_none(), "{at}: the kit's 300 ms first");
                settle(310);
                assert_eq!(tip_text(&app).as_deref(), Some(WANT[*i]), "{at}");
                if w < 560.0 {
                    assert!(e.size().width < 40.0, "{at}: a narrow row shows the icon");
                }
                let t = tip(&app).expect("the tip");
                let (tp, ts) = (t.absolute_position(), t.size());
                let (bp, bs) = (e.absolute_position(), e.size());
                assert!(
                    tp.x >= 0.0 && tp.y >= 0.0 && tp.x + ts.width <= w && tp.y + ts.height <= h,
                    "{at}: the tip ({tp:?} {ts:?}) is inside the window"
                );
                // Beside the badge: 8 px under or over it, on its left edge or
                // as far left as the window needs.
                assert!(
                    (tp.y - (bp.y + bs.height + 8.0)).abs() < 1.0
                        || (tp.y + ts.height + 8.0 - bp.y).abs() < 1.0,
                    "{at}: 8 px from the badge ({tp:?} {ts:?}, badge {bp:?} {bs:?})"
                );
                let want_x = bp.x.min(w - 8.0 - ts.width);
                assert!(
                    (tp.x - want_x).abs() < 1.0,
                    "{at}: x {} (want {want_x})",
                    tp.x
                );
            }
            // Off the badge, on the same row: gone at once.
            let (_, last) = seen.last().expect("a badge");
            let mut off = centre(last);
            off.x = last.absolute_position().x - 12.0;
            app.window()
                .dispatch_event(WindowEvent::PointerMoved { position: off });
            settle(10);
            assert!(tip(&app).is_none(), "{at}: gone beside the badge");
        }
    }
}

/// The row is the keyboard's stop, so its accessible description says the
/// sentence.
#[test]
fn the_row_says_the_sentence_to_a_reader() {
    for screen in SCREENS {
        let (app, _vm) = seeded(screen, SIZES[0], 1);
        for want in WANT {
            let found = app
                .root_element()
                .query_descendants()
                .match_predicate(move |e| {
                    e.accessible_role() == Some(AccessibleRole::ContentInfo)
                        && e.accessible_description().as_deref() == Some(want)
                        && e.size().height == 48.0
                })
                .find_all();
            assert_eq!(found.len(), 1, "{screen:?}: one row says {want:?}");
        }
    }
}

#[test]
fn scrolling_takes_the_tip_away() {
    for screen in SCREENS {
        for (w, h) in [(1024.0, 400.0), (480.0, 360.0)] {
            let at = format!("{screen:?} at {w}x{h}");
            let (app, _vm) = seeded(screen, (w, h), 30);
            rows_in_view(&app, h);
            let (i, badge) = badges(&app).pop().expect("a badge");
            hover(&app, &badge, WANT[i], &at);
            // The wheel over the badge, down or (at the end) up, half a row:
            // the list scrolls, no badge is under the pointer, the tip goes.
            let y = badge.absolute_position().y;
            let moved = || !badge.is_valid() || badge.absolute_position().y != y;
            wheel(&app, centre(&badge), -30.0);
            settle(250);
            if !moved() {
                wheel(&app, centre(&badge), 30.0);
                settle(250);
            }
            assert!(moved(), "{at}: the wheel over a badge scrolls the list");
            assert!(tip(&app).is_none(), "{at}: the wheel hides it");
            settle(700);
            assert!(tip(&app).is_none(), "{at}: and it stays away");
            // The next pointer move over a badge shows it again (the last one:
            // the first may be scrolled half under the header).
            let (i, badge) = badges(&app).pop().expect("a badge");
            hover(&app, &badge, WANT[i], &at);
        }
    }
}

/// No pointer event at all: the Down key scrolls the list under the pointer.
#[test]
fn a_key_that_scrolls_the_list_takes_the_tip_away() {
    for screen in SCREENS {
        let at = format!("{screen:?}");
        // Low enough that the rows do not fit: Home's five, and Activity's
        // list under its filter row (which leaves no row at 300).
        let h = if screen == Screen::Activity {
            360.0
        } else {
            300.0
        };
        let (app, _vm) = seeded(screen, (480.0, h), 30);
        // The focus ring lies on a row.
        let on_row = || {
            let at = rings(&app);
            ElementHandle::find_by_accessible_label(app.as_ref(), "Open transaction details")
                .map(|e| boxed(&e))
                .any(|row| at.contains(&row))
        };
        let mut tabs = 0;
        while !on_row() {
            tabs += 1;
            assert!(tabs < 40, "{at}: Tab reaches the list");
            press_key(app.as_ref(), Key::Tab);
            settle(50);
        }
        let (i, badge) = badges(&app).remove(0);
        hover(&app, &badge, WANT[i], &at);
        let y = badge.absolute_position().y;
        let mut keys = 0;
        while badge.is_valid() && badge.absolute_position().y == y {
            assert_eq!(tip_text(&app).as_deref(), Some(WANT[i]), "{at}: not moved");
            keys += 1;
            assert!(keys < 20, "{at}: Down scrolls the list");
            press_key(app.as_ref(), Key::DownArrow);
        }
        settle(400);
        assert!(tip(&app).is_none(), "{at}: hidden with the scroll");
    }
}

#[test]
fn a_click_on_the_badge_opens_the_row_and_hides_the_tip() {
    for screen in SCREENS {
        for (w, h) in SIZES {
            let at = format!("{screen:?} at {w}x{h}");
            let (app, vm) = seeded(screen, (w, h), 0);
            rows_in_view(&app, h);
            let (i, badge) = badges(&app).pop().expect("a badge");
            hover(&app, &badge, WANT[i], &at);
            click(app.as_ref(), &badge);
            settle(50);
            assert_eq!(
                app.get_route_mirror(),
                Screen::TxDetail.discriminant(),
                "{at}: the click opens the transaction"
            );
            assert!(tip(&app).is_none(), "{at}: no tip over the transaction");
            // Back, the pointer still: it needs a new hover.
            route_to(&vm, screen);
            settle(400);
            assert!(tip(&app).is_none(), "{at}: none after coming back");
            let (i, badge) = badges(&app).pop().expect("a badge");
            hover(&app, &badge, WANT[i], &at);
        }
    }
}

#[test]
fn another_page_or_the_lock_screen_takes_the_tip_away() {
    for screen in SCREENS {
        for to in [Screen::Lock, Screen::Receive] {
            let at = format!("{screen:?} to {to:?}");
            let (app, vm) = seeded(screen, SIZES[0], 0);
            let (i, badge) = badges(&app).remove(0);
            hover(&app, &badge, WANT[i], &at);
            route_to(&vm, to);
            settle(50);
            assert!(tip(&app).is_none(), "{at}");
            route_to(&vm, screen);
            settle(400);
            assert!(tip(&app).is_none(), "{at} and back: the pointer is still");
        }
    }
}

/// The legend card (opened by the keyboard, the pointer still on a badge).
#[test]
fn the_legend_covers_the_tip() {
    let (app, _vm) = seeded(Screen::Activity, SIZES[0], 0);
    let (i, badge) = badges(&app).remove(0);
    hover(&app, &badge, WANT[i], "Activity");
    let info = centre(&crate::support::find(&app, "What the statuses mean"));
    let on_info = |&(x, y, w, h): &(f32, f32, f32, f32)| {
        (x + w / 2.0 - info.x).abs() < 1.0 && (y + h / 2.0 - info.y).abs() < 1.0
    };
    let mut tabs = 0;
    while !rings(&app).iter().any(on_info) {
        tabs += 1;
        assert!(tabs < 40, "Tab reaches the info button");
        press_key(app.as_ref(), Key::Tab);
        settle(50);
    }
    assert_eq!(tip_text(&app).as_deref(), Some(WANT[i]), "still shown");
    press_key(app.as_ref(), Key::Space);
    settle(50);
    assert!(
        app.global::<rl_gui::Activity>().get_legend_open(),
        "Space opens the legend"
    );
    assert!(tip(&app).is_none());
}

/// A new block moves the count: the tip stays and says the new one. A new row
/// on top: the place under the pointer is another row's, so the tip goes, and
/// the pointer leaving that row leaves nothing behind.
#[test]
fn new_data_keeps_the_tip_on_its_row_only() {
    for screen in SCREENS {
        let at = format!("{screen:?}");
        let (app, vm) = seeded(screen, SIZES[0], 0);
        let (i, badge) = badges(&app).remove(0);
        hover(&app, &badge, WANT[i], &at);
        flush(&vm, TIP + 1, vec![]);
        assert_eq!(
            tip_text(&app).as_deref(),
            Some("unlocks in ~8 blocks (~16 min)"),
            "{at}: the words follow, the hover holds"
        );
        // A new payment on top.
        flush(&vm, TIP + 1, vec![tx(99, 2_000, None)]);
        settle(400);
        assert!(tip(&app).is_none(), "{at}: another row's place now");
        pointer_away(&app);
        settle(400);
        assert!(tip(&app).is_none(), "{at}: nothing left behind");
    }
}

/// One tab stop per list, badges or not.
#[test]
fn the_badges_add_no_focus_stop() {
    // The length of the Tab cycle (two stops may share a ring's place).
    let stops = |app: &rl_gui::App| {
        let seen: Vec<_> = (0..90)
            .map(|_| {
                press_key(app, Key::Tab);
                settle(20);
                rings(app).first().copied()
            })
            .collect();
        (4..30)
            .find(|n| seen[..60] == seen[*n..60 + *n])
            .expect("Tab comes round")
    };
    for screen in SCREENS {
        let (app, _vm) = seeded(screen, SIZES[0], 0);
        assert_eq!(badges(&app).len(), 5, "{screen:?}");
        let with = stops(&app);
        let (app, vm) = app_on(screen);
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: SIZES[0].0,
                height: SIZES[0].1,
            }));
        let plain: Vec<TxSummary> = (1..=5).map(|i| tx(i, 900 - i64::from(i), None)).collect();
        if screen == Screen::Activity {
            let mut vm = vm.lock().expect("vm lock");
            vm.apply_activity_page(None, &plain);
            // It had futures too: Activity shows its switches.
            vm.apply_aux(locks(), vec![]);
            vm.apply_aux(vec![], vec![]);
        } else {
            flush(&vm, TIP, plain);
        }
        settle(100);
        assert_eq!(badges(&app).len(), 0, "{screen:?}");
        let without = stops(&app);
        assert_eq!(with, without, "{screen:?}: the same Tab stops");
    }
}
