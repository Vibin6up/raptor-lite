//! Headless UI tests for the app shell and theme tokens (P5-B0-1, PLAN §7.3/§7.4).
//!
//! The crate's Cargo.toml is owned elsewhere and does not list `i-slint-backend-testing`, so
//! these tests run on Slint's own software renderer (the S0 spike approach): render into a
//! pixel buffer and assert on the resolved `Theme` properties plus the rendered pixels.
//!
//! The platform is process-global and the window handle is an `Rc` (not Send+Sync), so all
//! scenarios run sequentially in one `#[test]` entry point on the test thread; each
//! scenario constructs its own `App`, so `Theme` globals are fresh per scenario (a global is
//! per component instance, not per process).
//!
//! Clippy's `allow-expect-in-tests` covers only `#[test]` functions; the helper and
//! scenario functions below need their own crate-level allow for the workspace's denied
//! `unwrap_used`/`expect_used` (PLAN §9.6 relaxes panics in test code via clippy.toml).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use rl_gui::{App, Theme};
use slint::ComponentHandle;
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, WindowAdapter};
use std::rc::Rc;

struct SoftwarePlatform(Rc<MinimalSoftwareWindow>);

impl Platform for SoftwarePlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

/// Show the app at logical (width, height), force a repaint and return the pixel buffer.
fn render(
    window: &MinimalSoftwareWindow,
    app: &App,
    width: u32,
    height: u32,
) -> Vec<PremultipliedRgbaColor> {
    app.show().expect("show app");
    window.set_size(slint::PhysicalSize::new(width, height));
    app.window().request_redraw();
    slint::platform::update_timers_and_animations();
    let mut buf = vec![PremultipliedRgbaColor::default(); (width * height) as usize];
    assert!(
        window.draw_if_needed(|r| {
            let _ = r.render(&mut buf, width as usize);
        }),
        "window must repaint after resize"
    );
    buf
}

fn pixel(buf: &[PremultipliedRgbaColor], width: u32, x: u32, y: u32) -> (u8, u8, u8) {
    let p = &buf[(y * width + x) as usize];
    (p.red, p.green, p.blue)
}

fn hex_of(c: slint::Color) -> String {
    format!("{:02X}{:02X}{:02X}", c.red(), c.green(), c.blue())
}

/// Every semantic colour of every colour scheme, in declaration order: (token, light value,
/// dark value). Index = the `Theme.scheme` value. Raptoreum Classic is the raptoreum.com
/// palette (P5-B0-1, the owner, 11-07); Blue and Ink are Fable P6's palette A and B (P6-THEMES,
/// The owner, 11-19). The getter calls in `assert_palette` must stay in this same order.
type Palette = [(&'static str, &'static str, &'static str); 14];
const PALETTES: [(&str, Palette); 3] = [
    (
        "classic",
        [
            ("bg", "F7F6F4", "0F0F0F"),
            ("surface", "FFFFFF", "1C1C1C"),
            ("border", "E9E8E6", "353534"),
            ("control-border", "8A8783", "70706F"),
            ("text", "1A1A1A", "F2F1EF"),
            ("muted", "69727D", "9AA1AA"),
            ("accent", "B64225", "B64225"),
            ("accent-text", "B64225", "E2734F"),
            ("on-accent", "FFFFFF", "FFFFFF"),
            ("success", "2E7D32", "66BB6A"),
            ("final", "1B5E20", "81C784"),
            ("instant", "1275B1", "4FA3D9"),
            ("warning", "9A5B00", "FFB74D"),
            ("danger", "C2185B", "F06292"),
        ],
    ),
    (
        "blue",
        [
            ("bg", "F8FAFD", "131314"),
            ("surface", "FFFFFF", "1E1F20"),
            ("border", "DADCE0", "3C4043"),
            ("control-border", "80868D", "70767E"),
            ("text", "1F1F1F", "E3E3E3"),
            ("muted", "5F6368", "9AA0A6"),
            ("accent", "0B57D0", "A8C7FA"),
            ("accent-text", "0B57D0", "A8C7FA"),
            ("on-accent", "FFFFFF", "062E6F"),
            ("success", "188038", "5BB974"),
            ("final", "0D652D", "A8DAB5"),
            ("instant", "6B2FB3", "C58AF9"),
            ("warning", "9A5B00", "FDD663"),
            ("danger", "B3261E", "F28B82"),
        ],
    ),
    (
        "ink",
        [
            ("bg", "F6F5F2", "0E0F11"),
            ("surface", "FFFFFF", "1A1B1E"),
            ("border", "E4E2DD", "33353A"),
            ("control-border", "8A8782", "727170"),
            ("text", "17181A", "F1F0ED"),
            ("muted", "5E6470", "9BA1AC"),
            ("accent", "1F2328", "ECEAE6"),
            ("accent-text", "A2391B", "F0906C"),
            ("on-accent", "FFFFFF", "17181A"),
            ("success", "1F7A3A", "6CC788"),
            ("final", "14532D", "A6E3B8"),
            ("instant", "1D5FA8", "7DB3F2"),
            ("warning", "8A5200", "F2B84B"),
            ("danger", "C2185B", "F07A9F"),
        ],
    ),
];
/// An sRGB pixel.
type Rgb = (u8, u8, u8);
/// The light and dark page background of each scheme (the bg pixel checks).
const BG: [(Rgb, Rgb); 3] = [
    ((0xF7, 0xF6, 0xF4), (0x0F, 0x0F, 0x0F)),
    ((0xF8, 0xFA, 0xFD), (0x13, 0x13, 0x14)),
    ((0xF6, 0xF5, 0xF2), (0x0E, 0x0F, 0x11)),
];

fn assert_palette(theme: &Theme, scheme: &str, palette: &Palette, dark: bool) {
    let got = [
        hex_of(theme.get_bg()),
        hex_of(theme.get_surface()),
        hex_of(theme.get_border()),
        hex_of(theme.get_control_border()),
        hex_of(theme.get_text()),
        hex_of(theme.get_muted()),
        hex_of(theme.get_accent()),
        hex_of(theme.get_accent_text()),
        hex_of(theme.get_on_accent()),
        hex_of(theme.get_success()),
        hex_of(theme.get_final()),
        hex_of(theme.get_instant()),
        hex_of(theme.get_warning()),
        hex_of(theme.get_danger()),
    ];
    for (i, (name, light, dk)) in palette.iter().enumerate() {
        let want = if dark { *dk } else { *light };
        assert_eq!(
            got[i].as_str(),
            want,
            "{scheme}: {name} must be #{want} in {dark:?} mode"
        );
    }
}

// ── scenarios (run sequentially by `ui_theme`) ───────────────────────────────────────────

/// The window builds headless and renders the light theme background end to end.
fn window_builds_headless_light(window: &MinimalSoftwareWindow) {
    let app = App::new().expect("new App");
    let theme = app.global::<Theme>();
    assert!(!theme.get_dark(), "theme defaults to light");

    let buf = render(window, &app, 640, 480);
    // Whole window is the (transparent) content area over the window background: Theme.bg.
    for (x, y) in [(0, 0), (1, 1), (320, 240), (639, 479)] {
        assert_eq!(
            pixel(&buf, 640, x, y),
            (0xF7, 0xF6, 0xF4),
            "bg pixel at ({x},{y})"
        );
    }
    assert_eq!(
        app.window().size(),
        slint::PhysicalSize::new(640, 480),
        "window reports its size"
    );
}

/// For every colour scheme, toggling `Theme.dark` switches every semantic colour between its
/// light and dark value, and the rendered background follows (P6-THEMES).
fn theme_dark_toggles_colours(window: &MinimalSoftwareWindow) {
    let app = App::new().expect("new App");
    let theme = app.global::<Theme>();
    assert_eq!(
        theme.get_scheme(),
        0,
        "Raptoreum Classic is the default scheme"
    );

    for (i, (scheme, palette)) in PALETTES.iter().enumerate() {
        let (light_bg, dark_bg) = BG[i];
        theme.set_scheme(i as i32);
        theme.set_dark(false);
        assert_palette(&theme, scheme, palette, false);
        let light = render(window, &app, 640, 480);
        assert_eq!(
            pixel(&light, 640, 320, 240),
            light_bg,
            "{scheme}: light bg renders"
        );

        theme.set_dark(true);
        assert_palette(&theme, scheme, palette, true);
        let dark = render(window, &app, 640, 480);
        assert_eq!(
            pixel(&dark, 640, 320, 240),
            dark_bg,
            "{scheme}: dark bg renders"
        );

        theme.set_dark(false);
        assert_palette(&theme, scheme, palette, false);
        let back = render(window, &app, 640, 480);
        assert_eq!(
            pixel(&back, 640, 320, 240),
            light_bg,
            "{scheme}: toggle back renders"
        );
    }
    // An out-of-range index falls back to Raptoreum Classic.
    theme.set_scheme(9);
    assert_palette(&theme, "fallback", &PALETTES[0].1, false);
}

/// The window minimum size comes from the theme tokens: 480x360, and the shell renders
/// correctly at exactly that size. (Real backends clamp resizing below it; the software
/// window has no OS constraints, so the test pins the token values and the at-min render.)
fn minimum_size_holds(window: &MinimalSoftwareWindow) {
    let app = App::new().expect("new App");
    let theme = app.global::<Theme>();

    assert_eq!(theme.get_min_width(), 480.0, "min-width token");
    assert_eq!(theme.get_min_height(), 360.0, "min-height token");

    let buf = render(window, &app, 480, 360);
    assert_eq!(app.window().size(), slint::PhysicalSize::new(480, 360));
    // Content area covers the whole window at the minimum size.
    assert_eq!(pixel(&buf, 480, 0, 0), (0xF7, 0xF6, 0xF4));
    assert_eq!(pixel(&buf, 480, 479, 359), (0xF7, 0xF6, 0xF4));
}

/// Spacing, radii, type scale, motion and min-size tokens carry their declared values.
fn non_color_tokens() {
    let app = App::new().expect("new App");
    let t = app.global::<Theme>();

    for (name, got, want) in [
        ("s1", t.get_s1(), 4.0),
        ("s2", t.get_s2(), 8.0),
        ("s3", t.get_s3(), 12.0),
        ("s4", t.get_s4(), 16.0),
        ("s5", t.get_s5(), 24.0),
        ("s6", t.get_s6(), 32.0),
        ("s7", t.get_s7(), 40.0),
        ("s8", t.get_s8(), 48.0),
        ("r-sm", t.get_r_sm(), 4.0),
        ("r-md", t.get_r_md(), 8.0),
        ("r-lg", t.get_r_lg(), 12.0),
        ("t-caption", t.get_t_caption(), 12.0),
        ("t-body", t.get_t_body(), 14.0),
        ("t-title", t.get_t_title(), 20.0),
        ("t-amount", t.get_t_amount(), 32.0),
        ("t-page", t.get_t_page(), 24.0),
        ("t-label", t.get_t_label(), 13.0),
        ("t-subtitle", t.get_t_subtitle(), 16.0),
        ("t-amount-sm", t.get_t_amount_sm(), 20.0),
        ("control-h", t.get_control_h(), 36.0),
        ("control-min-w", t.get_control_min_w(), 72.0),
        ("content-max-sheet", t.get_content_max_sheet(), 560.0),
    ] {
        assert_eq!(got, want, "{name} token");
    }
    assert_eq!(t.get_m_fast(), 150, "m-fast is 150 ms");
    assert_eq!(t.get_m_normal(), 200, "m-normal is 200 ms");
}

// ── WCAG AA contrast (PLAN §7.3: "every text token is ≥ 4.5:1 on its background") ───────

/// sRGB relative luminance (WCAG 2.x).
fn luminance(rgb: (u8, u8, u8)) -> f64 {
    let lin = |c: u8| {
        let c = c as f64 / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(rgb.0) + 0.7152 * lin(rgb.1) + 0.0722 * lin(rgb.2)
}

fn contrast(fg: slint::Color, bg: slint::Color) -> f64 {
    let lfg = luminance((fg.red(), fg.green(), fg.blue()));
    let lb = luminance((bg.red(), bg.green(), bg.blue()));
    let (hi, lo) = (lfg.max(lb), lfg.min(lb));
    (hi + 0.05) / (lo + 0.05)
}

/// In every colour scheme, every text token is ≥ 4.5:1 against `bg` and `surface` in both
/// modes; `on-accent` is ≥ 4.5:1 against `accent`.
fn theme_contrast_meets_wcag_aa() {
    let app = App::new().expect("new App");
    let theme = app.global::<Theme>();

    for (i, (scheme, _)) in PALETTES.iter().enumerate() {
        theme.set_scheme(i as i32);
        for dark in [false, true] {
            theme.set_dark(dark);
            let bases = [("bg", theme.get_bg()), ("surface", theme.get_surface())];
            let text_tokens: [(&str, slint::Color); 8] = [
                ("text", theme.get_text()),
                ("muted", theme.get_muted()),
                ("accent-text", theme.get_accent_text()),
                ("success", theme.get_success()),
                ("final", theme.get_final()),
                ("instant", theme.get_instant()),
                ("warning", theme.get_warning()),
                ("danger", theme.get_danger()),
            ];
            for (name, fg) in text_tokens {
                for (base_name, bg) in bases {
                    let ratio = contrast(fg, bg);
                    assert!(
                        ratio >= 4.5,
                        "{scheme}: {name} on {base_name} in {} mode: {:.2}:1 < 4.5:1",
                        if dark { "dark" } else { "light" },
                        ratio
                    );
                }
            }
            let ratio = contrast(theme.get_on_accent(), theme.get_accent());
            assert!(
                ratio >= 4.5,
                "{scheme}: on-accent on accent in {} mode: {:.2}:1 < 4.5:1",
                if dark { "dark" } else { "light" },
                ratio
            );
        }
    }
}

/// P6-G34 (finding 062 item 2): the control boundary of a control needs 3:1 (WCAG 1.4.11,
/// non-text contrast). `control-border` is that token — it is ≥ 3.0:1 against both `bg` and
/// `surface` in every palette, in both modes. (The old `border` token sat at 1.13-1.77:1,
/// so text fields, secondary buttons, unselected chips and the off switch track read as
/// invisible boundaries.)
fn control_border_contrast_meets_wcag_1_4_11() {
    let app = App::new().expect("new App");
    let theme = app.global::<Theme>();

    for (i, (scheme, _)) in PALETTES.iter().enumerate() {
        theme.set_scheme(i as i32);
        for dark in [false, true] {
            theme.set_dark(dark);
            let bases = [("bg", theme.get_bg()), ("surface", theme.get_surface())];
            for (base_name, base) in bases {
                let ratio = contrast(theme.get_control_border(), base);
                assert!(
                    ratio >= 3.0,
                    "{scheme}: control-border on {base_name} in {} mode: {:.2}:1 < 3.0:1",
                    if dark { "dark" } else { "light" },
                    ratio
                );
            }
        }
    }
}

// ── entry point ──────────────────────────────────────────────────────────────────────────

/// One sequential pass over every app-shell UI behaviour: the platform is set exactly once
/// for the process, and each scenario builds its own `App` on the shared software window.
#[test]
fn ui_theme() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(SoftwarePlatform(window.clone())))
        .expect("set software platform");

    window_builds_headless_light(&window);
    theme_dark_toggles_colours(&window);
    minimum_size_holds(&window);
    non_color_tokens();
    theme_contrast_meets_wcag_aa();
    control_border_contrast_meets_wcag_1_4_11();
}
