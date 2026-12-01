//! P6-BRAND (the owner, 11-22): the feather-in-hexagon mark and the 6up Labs credit.
//!
//! The art (ui/assets/brand/, packaging/) is the owner's own. The mark has two variants —
//! white-and-green for dark backgrounds, ink-and-deep-green for light ones — and so does
//! the 6up Labs logo; the screens pick by `Theme.dark`. These tests render the App on the
//! software renderer (real pixels, a thread of its own: Slint's platform is thread-local)
//! and look for each variant's own ink inside the element's box: near-white on the dark
//! themes, the near-black art ink (#0E1116) on the light ones. The wrong variant draws
//! none of that ink (white art on a light page, or ink art on a dark one), so a screen
//! that ignores the theme fails. The theme reaches the App the way the product applies
//! it — the app VM syncs the loaded gui.toml on the Settings screen — and About is
//! reached by a pointer click on Settings' About row.
//!
//! The file checks also run here: every brand file a .slint names exists, every file in
//! ui/assets/brand/ is used, and the launcher icons carry the pack's sizes.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use rl_gui::App;
use rl_gui::config::{GuiConfig, Scheme, Theme};
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use rl_gui::window::{ResizeEdge, WindowMover};
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

/// The art's ink on light backgrounds (the pack's "Ink", #0E1116).
const INK: (u8, u8, u8) = (0x0E, 0x11, 0x16);
/// The art's ink on dark backgrounds (white).
const WHITE: (u8, u8, u8) = (0xFF, 0xFF, 0xFF);
/// How close (Manhattan RGB) a pixel must be to an ink to count as that ink: a fully
/// covered art pixel; anti-aliased edges and every theme's page and bar fills fall outside
/// (the nearest, a dark bar fill against white, is hundreds away).
const INK_TOLERANCE: u32 = 60;

/// The window the App renders into (logical = physical: scale factor 1). The design size
/// plus the 32 px title bar (`Theme.design-width/-height`, `chrome-h`).
const SHOT_W: u32 = 1024;
const SHOT_H: u32 = 732;

/// What a render case starts from.
#[derive(Clone, Copy, Debug)]
enum Start {
    /// The welcome screen (a fresh data dir's first screen), light theme.
    Welcome,
    /// Settings, with the theme applied, then a click on its About row.
    About,
}

/// One render: where it starts, the theme, the colour scheme (0 Classic, 1 Blue, 2 Ink).
#[derive(Clone, Copy, Debug)]
struct Case {
    start: Start,
    dark: bool,
    scheme: i32,
}

/// The title bar's move/resize seam, unused here (nothing is dragged).
struct StillMover;

impl WindowMover for StillMover {
    fn drag(&self, _window: &slint::Window) {}
    fn resize(&self, _window: &slint::Window, _edge: ResizeEdge) {}
}

/// The software platform for the pixel checks: one `MinimalSoftwareWindow`.
struct BrandPlatform(Rc<MinimalSoftwareWindow>);

impl slint::platform::Platform for BrandPlatform {
    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

/// A rendered frame, row-major, `SHOT_W` wide.
struct Pixels(Vec<PremultipliedRgbaColor>);

/// A logical rectangle as whole pixels: (x0, y0, x1, y1), end-exclusive, clamped to the
/// frame.
type PxRect = (u32, u32, u32, u32);

impl Pixels {
    /// How many pixels inside `r` are within `INK_TOLERANCE` of `ink`.
    fn ink_in(&self, r: PxRect, ink: (u8, u8, u8)) -> usize {
        let (x0, y0, x1, y1) = r;
        let mut n = 0;
        for y in y0..y1 {
            for x in x0..x1 {
                let p = &self.0[(y * SHOT_W + x) as usize];
                let d = u32::from(p.red.abs_diff(ink.0))
                    + u32::from(p.green.abs_diff(ink.1))
                    + u32::from(p.blue.abs_diff(ink.2));
                n += usize::from(d <= INK_TOLERANCE);
            }
        }
        n
    }
}

fn px_rect(el: &ElementHandle) -> PxRect {
    let pos = el.absolute_position();
    let size = el.size();
    let x0 = pos.x.max(0.0).round() as u32;
    let y0 = pos.y.max(0.0).round() as u32;
    (
        x0.min(SHOT_W),
        y0.min(SHOT_H),
        ((pos.x + size.width).round().max(0.0) as u32).min(SHOT_W),
        ((pos.y + size.height).round().max(0.0) as u32).min(SHOT_H),
    )
}

/// The one element with this debug id (`Component::id`).
fn by_id(app: &App, id: &str) -> ElementHandle {
    ElementHandle::find_by_element_id(app, id)
        .next()
        .unwrap_or_else(|| panic!("element {id:?}"))
}

/// The element labelled `label` with `role`.
fn by_label(app: &App, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(app, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled {label:?}"))
}

/// The element with this debug id, checked to carry `label`.
fn labelled(app: &App, id: &str, label: &str) -> ElementHandle {
    let el = by_id(app, id);
    assert_eq!(el.accessible_label().as_deref(), Some(label), "{id}");
    el
}

/// Run the platform's timers and the queued change handlers.
fn settle() {
    for _ in 0..4 {
        slint::platform::update_timers_and_animations();
    }
}

/// A primary-button click at the centre of `el`, through the window (as a user's).
fn click(app: &App, el: &ElementHandle) {
    let pos = el.absolute_position();
    let size = el.size();
    let at = LogicalPosition::new(pos.x + size.width / 2.0, pos.y + size.height / 2.0);
    let w = app.window();
    w.dispatch_event(WindowEvent::PointerMoved { position: at });
    w.dispatch_event(WindowEvent::PointerPressed {
        position: at,
        button: PointerEventButton::Left,
    });
    w.dispatch_event(WindowEvent::PointerReleased {
        position: at,
        button: PointerEventButton::Left,
    });
    settle();
}

/// A temp data dir for the case's gui.toml (nothing is saved: the config is only loaded).
fn temp_dir(case: &Case) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rl-gui-ui-brand-{:?}-{}-{}-{}",
        case.start,
        case.dark,
        case.scheme,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Build the App with the title bar on (as on Windows), bring it to the case's screen in
/// the case's theme, render one frame and hand the App and the frame to `probe` (all on a
/// fresh thread with the software platform).
fn shoot<T: Send + 'static>(case: Case, probe: fn(&App, &Pixels) -> T) -> T {
    std::thread::spawn(move || {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(BrandPlatform(window.clone())))
            .expect("software platform on a fresh thread");
        let app = Rc::new(App::new().expect("app builds"));
        rl_gui::window::setup(&app, true, Rc::new(StillMover));
        app.show().expect("app shows");
        window.set_size(PhysicalSize::new(SHOT_W, SHOT_H));

        let dir = temp_dir(&case);
        let mut cfg = GuiConfig::defaults(dir.clone());
        cfg.theme = if case.dark { Theme::Dark } else { Theme::Light };
        cfg.scheme = Scheme::from_index(case.scheme);
        let first = match case.start {
            Start::Welcome => Screen::OnboardingWelcome,
            Start::About => Screen::Settings,
        };
        let vm = Rc::new(Mutex::new(AppVm::new(
            app.clone(),
            None,
            Duration::ZERO,
            first,
        )));
        {
            let mut v = vm.lock().expect("vm lock");
            v.start();
            v.apply_gui_config(cfg);
        }
        vm::wire(&app, &vm);
        settle();
        if let Start::About = case.start {
            let row = by_label(&app, "About", AccessibleRole::ListItem);
            click(&app, &row);
            assert_eq!(
                app.get_route_mirror(),
                Screen::About.discriminant(),
                "the About row opens About"
            );
            assert_eq!(
                app.global::<rl_gui::Theme>().get_dark(),
                case.dark,
                "the loaded theme reached the App"
            );
        }

        app.window().request_redraw();
        settle();
        let mut buf = vec![PremultipliedRgbaColor::default(); (SHOT_W * SHOT_H) as usize];
        assert!(
            window.draw_if_needed(|r| {
                let _ = r.render(&mut buf, SHOT_W as usize);
            }),
            "the software window repaints after a forced redraw"
        );
        let out = probe(&app, &Pixels(buf));
        let _ = std::fs::remove_dir_all(&dir);
        out
    })
    .join()
    .expect("the render thread")
}

/// The ink each variant draws in: white art on the dark themes, ink art on the light.
fn ink_for(dark: bool) -> (u8, u8, u8) {
    if dark { WHITE } else { INK }
}

/// Fewest fully covered ink pixels the 16 px title-bar mark draws (the feather's body:
/// 8 to 10 in every theme; the wrong variant draws none).
const MIN_BAR_MARK_INK: usize = 5;
/// Fewest a 48 px or larger mark draws (About's 48 px mark draws about 300).
const MIN_MARK_INK: usize = 100;
/// Fewest the 64 px tall 6up Labs logo draws (its outlines, nodes and the "up" letters:
/// about 340).
const MIN_LOGO_INK: usize = 150;

/// Every theme case: light and dark in each scheme.
fn theme_cases(start: Start) -> Vec<Case> {
    let mut v = Vec::new();
    for dark in [false, true] {
        for scheme in 0..=2 {
            v.push(Case {
                start,
                dark,
                scheme,
            });
        }
    }
    v
}

/// The Windows title bar shows the mark — the white art on the dark themes, the ink art on
/// the light ones — in every scheme, in its 16 px box left of the app name.
#[test]
fn title_bar_mark_follows_dark_and_light() {
    for case in theme_cases(Start::About) {
        let (ink, rect, title_x) = shoot(case, |app, px| {
            let logo = by_id(app, "KitTitleBar::logo");
            let title = by_id(app, "KitTitleBar::title-text");
            let dark = app.global::<rl_gui::Theme>().get_dark();
            (
                px.ink_in(px_rect(&logo), ink_for(dark)),
                px_rect(&logo),
                title.absolute_position().x,
            )
        });
        assert_eq!(
            (rect.2 - rect.0, rect.3 - rect.1),
            (16, 16),
            "{case:?}: 16 px box"
        );
        assert!(
            (rect.2 as f32) <= title_x,
            "{case:?}: the mark sits left of the name"
        );
        assert!(
            ink >= MIN_BAR_MARK_INK,
            "{case:?}: the bar's mark draws {ink} pixels of its theme's ink \
             (want >= {MIN_BAR_MARK_INK}: the variant for this background)"
        );
    }
}

/// About, in the owner's order (11-30), top to bottom: the version, the "Check for updates"
/// button, the block (the 6up Labs mark, and beside it, exactly as tall, "Raptor Lite",
/// "Brought to you by:" and the 6up Labs wordmark with its tagline; its label kept; on-dark art in dark mode,
/// on-light in light mode), the licenses, the Slint badge, the source line, the problem link,
/// the site line and the copyright,
/// all at the column's left edge. The gaps follow the spacing rule: 8 from a label to its
/// control, 16 inside a group, 24 between groups.
#[test]
fn about_credits_6up_labs_with_the_theme_variant_of_its_logo() {
    for case in theme_cases(Start::About) {
        let (ink, mark_ink, layout, slint_logo_x) = shoot(case, |app, px| {
            let dark = app.global::<rl_gui::Theme>().get_dark();
            let version = labelled(app, "AboutScreen::version-t", "version");
            let button = by_id(app, "AboutScreen::check-btn");
            let mark = by_id(app, "AboutScreen::mark");
            let name = labelled(app, "AboutScreen::name-t", "Raptor Lite");
            let maker = labelled(app, "AboutScreen::maker-t", "Brought to you by:");
            let copyright = labelled(app, "AboutScreen::copyright-t", "copyright");
            let logo = by_label(app, "6up Labs", AccessibleRole::Image);
            let since = by_id(app, "AboutScreen::since-logo");
            let licenses = labelled(app, "AboutScreen::licenses-t", "licenses");
            let badge = by_id(app, "AboutScreen::slint-badge");
            let source = by_id(app, "AboutScreen::source-link");
            let problem = by_id(app, "AboutScreen::problem-link");
            let site = by_id(app, "AboutScreen::site-link");
            let slint_logo = by_label(app, "#MadeWithSlint", AccessibleRole::Image);
            (
                px.ink_in(px_rect(&logo), ink_for(dark)),
                px.ink_in(px_rect(&mark), ink_for(dark)),
                [
                    px_rect(&version),
                    px_rect(&button),
                    px_rect(&mark),
                    px_rect(&name),
                    px_rect(&maker),
                    px_rect(&logo),
                    px_rect(&since),
                    px_rect(&licenses),
                    px_rect(&badge),
                    px_rect(&source),
                    px_rect(&problem),
                    px_rect(&site),
                    px_rect(&copyright),
                ],
                slint_logo.absolute_position().x,
            )
        });
        let [
            version,
            button,
            mark,
            name,
            maker,
            logo,
            since,
            licenses,
            badge,
            source,
            problem,
            site,
            copyright,
        ] = layout;
        assert!(
            ink >= MIN_LOGO_INK,
            "{case:?}: the 6up Labs logo draws {ink} pixels of its theme's ink \
             (want >= {MIN_LOGO_INK}: the on-{} art)",
            if case.dark { "dark" } else { "light" }
        );
        assert!(
            mark_ink >= MIN_MARK_INK,
            "{case:?}: About's mark draws {mark_ink} pixels of its theme's ink"
        );

        // The order, each one wholly above the next, with the rule's gaps.
        let steps = [
            ("version -> button", version.3, button.1, 8),
            ("button -> Raptor Lite block", button.3, mark.1, 24),
            ("6up Labs wordmark -> tagline", logo.3, since.1, 2),
            ("tagline -> licenses", since.3, licenses.1, 24),
            ("licenses -> Slint badge", licenses.3, badge.1, 16),
            ("Slint badge -> source line", badge.3, source.1, 16),
            ("source line -> problem link", source.3, problem.1, 16),
            ("problem link -> site line", problem.3, site.1, 16),
            ("site line -> copyright", site.3, copyright.1, 16),
        ];
        for (what, above_bottom, below_top, gap) in steps {
            assert!(
                below_top >= above_bottom && (below_top - above_bottom).abs_diff(gap) <= 1,
                "{case:?}: {what}: {above_bottom} then {below_top} (want a {gap} px gap)"
            );
        }
        assert!(
            mark.2 <= name.0 && name.0 == maker.0 && name.0 == logo.0 && name.0 == since.0,
            "{case:?}: the name, the line and the logo share an edge beside the mark"
        );
        assert!(
            name.3 <= maker.1 && maker.3 <= logo.1,
            "{case:?}: the name, the line, the logo, top to bottom"
        );
        assert!(
            licenses.2 - licenses.0 >= 600,
            "{case:?}: the licenses line has the column's width: {licenses:?}"
        );
        assert!(
            (24..40).contains(&(licenses.3 - licenses.1)),
            "{case:?}: two lines: {licenses:?}"
        );
        assert!(
            logo.2 - logo.0 >= 145 && mark.2 - mark.0 >= 100,
            "{case:?}: mark and wordmark are big: {mark:?} {logo:?}"
        );
        assert!(
            mark.1.abs_diff(name.1) <= 1 && mark.3.abs_diff(since.3) <= 1,
            "{case:?}: the mark is as tall as the lines beside it: {mark:?} {name:?} {since:?}"
        );

        // Everything starts at the column's left edge — the Slint badge too.
        let left = version.0;
        for (what, x) in [
            ("button", button.0),
            ("mark", mark.0),
            ("licenses", licenses.0),
            ("Slint badge", badge.0),
            ("source line", source.0),
            ("site line", site.0),
            ("copyright", copyright.0),
        ] {
            assert_eq!(
                x, left,
                "{case:?}: the {what} starts at the column's left edge"
            );
        }
        assert!(
            (slint_logo_x - left as f32).abs() <= 1.0,
            "{case:?}: the #MadeWithSlint logo starts at the column's left edge \
             ({slint_logo_x} vs {left})"
        );
    }
}

/// The welcome screen shows the mark, centred above its title, and the mark draws.
#[test]
fn welcome_mark_draws_above_the_title() {
    let case = Case {
        start: Start::Welcome,
        dark: false,
        scheme: 0,
    };
    let (ink, mark, title) = shoot(case, |app, px| {
        let mark = by_id(app, "OnboardingWelcomeScreen::mark");
        let title = labelled(
            app,
            "OnboardingWelcomeScreen::title-t",
            "Welcome to Raptor Lite",
        );
        (
            px.ink_in(px_rect(&mark), INK),
            px_rect(&mark),
            px_rect(&title),
        )
    });
    assert!(
        ink >= MIN_MARK_INK,
        "the welcome mark draws {ink} ink pixels (want >= {MIN_MARK_INK})"
    );
    assert!(
        mark.3 <= title.1,
        "the mark ({mark:?}) is above the title ({title:?})"
    );
    let (mark_mid, title_mid) = ((mark.0 + mark.2) / 2, (title.0 + title.2) / 2);
    assert!(
        mark_mid.abs_diff(title_mid) <= 2,
        "the mark is centred over the title ({mark_mid} vs {title_mid})"
    );
}

// ── the files ──────────────────────────────────────────────────────────────────────────

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn slint_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read ui dir").flatten() {
        let p = entry.path();
        if p.is_dir() {
            slint_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "slint") {
            out.push(p);
        }
    }
}

/// Every `@image-url("…")` path in a .slint file that points into assets/brand/, resolved
/// against the file's folder: (the .slint file, the resolved path).
fn brand_urls() -> Vec<(PathBuf, PathBuf)> {
    let mut files = Vec::new();
    slint_files(&crate_dir().join("ui"), &mut files);
    files.sort();
    let mut out = Vec::new();
    for f in files {
        let text = std::fs::read_to_string(&f).expect("read .slint");
        for chunk in text.split("@image-url(\"").skip(1) {
            let Some(rel) = chunk.split('"').next() else {
                continue;
            };
            if rel.contains("assets/brand/") {
                let dir = f.parent().expect("parent");
                out.push((f.clone(), dir.join(rel)));
            }
        }
    }
    out
}

/// Every brand file a .slint names exists (and the pieces of art are each named),
/// and nothing in ui/assets/brand/ goes unused.
#[test]
fn every_brand_file_the_slint_names_exists() {
    let urls = brand_urls();
    for (from, path) in &urls {
        assert!(
            path.is_file(),
            "{} names a missing file: {}",
            from.display(),
            path.display()
        );
    }
    let named: Vec<String> = urls
        .iter()
        .filter_map(|(_, p)| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    let dir = crate_dir().join("ui/assets/brand");
    let mut shipped: Vec<String> = std::fs::read_dir(&dir)
        .expect("ui/assets/brand")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    shipped.sort();
    assert_eq!(
        shipped,
        [
            "6up-labs-mark-on-dark.svg",
            "6up-labs-mark-on-light.svg",
            "6up-labs-since-on-dark.svg",
            "6up-labs-since-on-light.svg",
            "6up-labs-word-on-dark.svg",
            "6up-labs-word-on-light.svg",
            "raptor-lite-app-icon-256.png",
            "raptor-lite-mark-on-dark.svg",
            "raptor-lite-mark-on-light.svg",
        ],
        "the brand art the app ships"
    );
    for f in &shipped {
        assert!(
            named.contains(f),
            "{f} is in ui/assets/brand/ but no .slint uses it"
        );
    }
}

/// The launcher icons are the pack's: the .ico carries 16 to 256 px (the NSIS installer,
/// its shortcuts and the uninstaller use it) and the AppImage's PNG is 512 px with alpha
/// (the old art was an opaque square with black corners).
#[test]
fn launcher_icons_carry_the_pack_sizes() {
    let root = crate_dir().join("../..");
    let ico = std::fs::read(root.join("packaging/windows/raptor-lite.ico")).expect("ico");
    assert_eq!(&ico[0..4], &[0, 0, 1, 0], "an icon resource");
    let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
    let mut sizes: Vec<u32> = (0..count)
        .map(|i| {
            let w = ico[6 + 16 * i];
            if w == 0 { 256 } else { u32::from(w) }
        })
        .collect();
    sizes.sort_unstable();
    for want in [16, 24, 32, 48, 256] {
        assert!(
            sizes.contains(&want),
            "the .ico has {want} px (it has {sizes:?})"
        );
    }

    let png = std::fs::read(root.join("packaging/linux/raptor-lite.png")).expect("png");
    assert_eq!(&png[1..4], b"PNG");
    assert_eq!(&png[12..16], b"IHDR");
    let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    assert_eq!((w, h), (512, 512), "the AppImage icon is 512 px");
    assert_eq!(png[25], 6, "RGBA: transparent corners");
}
