//! About screen link UI tests (P6-X89): the 6up Labs logo and the
//! `6uplabs.com` line each open the makers' site (`MAKER_SITE_URL`), the
//! credits' source line opens the GitHub source-and-releases page
//! (`SOURCE_URL`) — all through the REAL About screen with a recording
//! browser opener (the explorer-link seam; no browser starts).
//!
//! Node-less: the update check is never fired, so the screen shows only
//! its static content (version line, brand block, credits). The opener is
//! the SAME seam the tx-detail explorer links use (`tx_detail::spawn_browser`
//! in production, a recorder here), so these tests pin both the wiring and
//! the exact URL each element opens.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_gui::vm::about::{MAKER_SITE_URL, PROBLEMS_URL, SOURCE_URL};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton};

use crate::support::key;
use crate::ui_focus::{Bx, rings};

/// The recorded browser launches (the opener seam — no browser starts).
type Launches = Rc<RefCell<Vec<rl_gui::vm::tx_detail::BrowserCommand>>>;

/// The app on Home with a recording About-screen browser opener, a 1024x700
/// window (the whole About column fits — nothing scrolls), then navigated to
/// About the way a rail pick does.
fn about_app() -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>, Launches) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::Home,
    )));
    let launches: Launches = Rc::default();
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        let sink = launches.clone();
        v.set_about_opener(Box::new(move |c| {
            sink.borrow_mut().push(c.clone());
            Ok(())
        }));
        v.nav_to(Screen::About);
    }
    vm::wire(&app, &vm);
    (app, vm, launches)
}

/// One event-loop pass: focus moves and rings land here.
fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

/// The recorded launch URLs (the last argument of each command).
fn launched_urls(l: &Launches) -> Vec<String> {
    l.borrow()
        .iter()
        .map(|c| c.args.last().cloned().unwrap_or_default())
        .collect()
}

/// The About-screen element by its instance-scoped id (unique per screen).
fn by_id(app: &Rc<rl_gui::App>, id: &str) -> ElementHandle {
    ElementHandle::find_by_element_id(app.as_ref(), id)
        .next()
        .unwrap_or_else(|| panic!("no element with id {id:?} renders"))
}

/// All three link elements render at the 1024x700 test window: each carries
/// its accessible label with the button role (1.18.1's testing backend has
/// no Link role — buttons are the interactive role the kit uses), and the
/// mark's image keeps its own accessible name.
#[test]
fn all_links_render_at_1024x700() {
    let (app, _vm, launches) = about_app();

    let maker =
        ElementHandle::find_by_accessible_label(app.as_ref(), "Open 6uplabs.com in your browser")
            .count();
    assert_eq!(maker, 2, "the logo button and the site line both render");
    let source = ElementHandle::find_by_accessible_label(
        app.as_ref(),
        "Open the Raptor Lite source and releases on GitHub",
    )
    .count();
    assert_eq!(source, 1, "the source line renders");

    for id in [
        "AboutScreen::maker-link",
        "AboutScreen::site-link",
        "AboutScreen::source-link",
        "AboutScreen::problem-link",
    ] {
        assert_eq!(
            by_id(&app, id).accessible_role(),
            Some(AccessibleRole::Button),
            "{id} is a button"
        );
    }

    // The mark's image keeps its own accessible name (the P6-BRAND test).
    let logo = ElementHandle::find_by_accessible_label(app.as_ref(), "6up Labs")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Image))
        .expect("the mark's image keeps its label");
    assert!(
        logo.size().width > 0.0 && logo.size().height > 0.0,
        "the logo draws"
    );

    assert!(launches.borrow().is_empty(), "rendering opens nothing");
}

/// Both maker elements (the logo, the site line) call the opener exactly
/// once each — with `MAKER_SITE_URL`, nothing else.
#[test]
fn the_logo_and_site_line_open_the_maker_site() {
    let (app, _vm, launches) = about_app();

    by_id(&app, "AboutScreen::maker-link").mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(launched_urls(&launches), [MAKER_SITE_URL.to_owned()]);

    by_id(&app, "AboutScreen::site-link").mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(
        launched_urls(&launches),
        vec![MAKER_SITE_URL.to_owned(); 2],
        "the site line opens the same URL, nothing more"
    );
}

/// The credits' source line opens the GitHub source-and-releases page
/// (`SOURCE_URL`) — once per click, exactly that URL.
#[test]
fn the_source_line_opens_the_github_page() {
    let (app, _vm, launches) = about_app();

    let source = by_id(&app, "AboutScreen::source-link");
    source.mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(launched_urls(&launches), [SOURCE_URL.to_owned()]);

    // A second click launches again (no notice, no gate — fixed constants).
    source.mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(launched_urls(&launches), vec![SOURCE_URL.to_owned(); 2]);
}

/// "Report a problem" opens the issues page, by a click and by a key.
#[test]
fn report_a_problem_opens_the_issues_page() {
    let (app, _vm, launches) = about_app();
    let link = by_id(&app, "AboutScreen::problem-link");
    assert_eq!(
        link.accessible_label().as_deref(),
        Some("Report a problem on GitHub")
    );
    link.mock_single_click(PointerEventButton::Left);
    pump();
    assert_eq!(launched_urls(&launches), [PROBLEMS_URL.to_owned()]);
    // Tab until the focus ring marks it, then Return.
    let at = Bx::of(&link);
    for _ in 0..24 {
        key(&app, Key::Tab);
        pump();
        if rings(app.as_ref()).iter().any(|r| r.marks(&at)) {
            break;
        }
    }
    key(&app, Key::Return);
    pump();
    assert_eq!(launched_urls(&launches), vec![PROBLEMS_URL.to_owned(); 2]);
}

/// Keyboard activation of the logo: Tab reaches it (the focus ring marks it),
/// Return and Space each open the maker's site; an unrelated key does not.
#[test]
fn the_logo_opens_by_return_and_space() {
    let (app, _vm, launches) = about_app();
    let logo_box = Bx::of(&by_id(&app, "AboutScreen::maker-link"));

    // Tab until the focus ring marks the logo (a route change put the focus
    // on the root scope; the kit controls sit before it).
    for _ in 0..16 {
        key(&app, Key::Tab);
        pump();
        if rings(app.as_ref()).iter().any(|r| r.marks(&logo_box)) {
            break;
        }
    }
    assert!(
        rings(app.as_ref()).iter().any(|r| r.marks(&logo_box)),
        "Tab reaches the logo with the ring on it"
    );

    key(&app, Key::Return);
    pump();
    assert_eq!(launched_urls(&launches), [MAKER_SITE_URL.to_owned()]);

    key(&app, Key::Space);
    pump();
    assert_eq!(
        launched_urls(&launches),
        vec![MAKER_SITE_URL.to_owned(); 2],
        "Space opens it too"
    );

    // An unrelated key: nothing opens.
    key(&app, Key::LeftArrow);
    pump();
    assert_eq!(launched_urls(&launches).len(), 2, "LeftArrow must not open");
}
