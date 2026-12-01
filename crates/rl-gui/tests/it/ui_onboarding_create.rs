//! Onboarding create screen UI test (P5-A2-1 decisions 1, 3, 4): the full
//! flow — mismatched passwords (blocked, error line) → create → words
//! (validated against the BIP39 list + checksum) → a wrong verify word
//! (which position is flagged, retry allowed) → the words re-shown ONCE →
//! right words → services screen (P5-FX-002a item 5) — plus the post-verify redaction: the words field is
//! empty and a `Debug` of the VM state contains none of the created words.
//!
//! A real `Core` on a fresh regtest data dir, node-less (the live side never
//! starts — `create_wallet` is a vault operation, same shape as
//! tests/ui_lock.rs). ONE test: a process handles one `Core` (the runtime
//! slot is global).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::core_guard::StopOnDrop;
use crate::support::input::{click, press_key, type_into, type_keys_focused};
use crate::ui_focus;
use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use rl_core::Chain;
use rl_core::api::{CoreConfig, WalletInfo};
use rl_core::driver::LiveDriver;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::onboarding_create::Step;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::Model;
use slint::platform::{Key, PointerEventButton, WindowEvent};

/// The vault password for this test's wallet (a test constant, never printed
/// — closed lane: the assertion messages below never repeat it either).
const PASSWORD: &str = "Gu7$hYp2!kMz";

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!("rl-gui-{tag}-{}-{nanos}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&p) {
        panic!("test temp dir: {e}");
    }
    p
}

fn regtest_cfg(data_dir: PathBuf) -> CoreConfig {
    CoreConfig {
        data_dir,
        network: Chain::Regtest,
        peer_limit: 4,
        socks5: None,
        electrum_enabled: false,
        electrum_servers: Vec::new(),
        paranoid: false,
    }
}

/// Drain the VM's pending `Core` results until `pred` holds (or the deadline).
fn pump_until(vm: &Rc<Mutex<AppVm>>, pred: impl Fn(&AppVm) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mut v = vm.lock().expect("vm lock");
        let done = pred(&v);
        let _ = v.pump_results();
        drop(v);
        if done {
            return;
        }
        if Instant::now() >= deadline {
            panic!("pump_until: the expected state was not reached within 60 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn key(app: &Rc<rl_gui::App>, k: Key) {
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
}

/// Press Tab until the name field holds focus (the testing backend has no
/// initial window focus landing — same recipe as ui_lock's tab_to_lock_field).
fn tab_to_name_field(app: &Rc<rl_gui::App>) {
    for _ in 0..16 {
        if app.get_onboarding_name_focused() {
            return;
        }
        key(app, Key::Tab);
    }
}

/// A colour as a RRGGBB hex string (the kit_button test's `hex_of`, same
/// shape).
fn color_hex(c: slint::Color) -> String {
    format!("{:02X}{:02X}{:02X}", c.red(), c.green(), c.blue())
}

#[test]
fn create_wallet_flow_words_verify_redaction() {
    init_no_event_loop();

    // 1. A real Core on a fresh regtest dir, node-less (fake endpoint:
    //    regtest has no embedded seeds — nothing dials it).
    let dir = temp_dir("ui-onboard");
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18446)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    // P6-G32: a panic anywhere below must still free the process-wide
    // Core slot — the guard stops the Core on the unwind path (the
    // explicit `handle.stop()` at the end stays; the guard no-ops after
    // it).
    let _stop_guard = StopOnDrop::new(&handle);

    // 2. The app + VM start ON the create screen (the route a wallet-less
    //    install lands on). Auto-lock effectively off for the test.
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::OnboardingCreate,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingCreate.discriminant()
    );
    assert_eq!(app.global::<rl_gui::Onboarding>().get_step(), 0);

    // 3. Keyboard path with the screen VISIBLE: Tab lands in the name field
    //    and its Return binding fires Create — an empty form yields
    //    validation errors, not a Core call.
    tab_to_name_field(&app);
    assert!(
        app.get_onboarding_name_focused(),
        "Tab lands in the name field"
    );
    key(&app, Key::Return);
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_step(),
        0,
        "an empty form does not leave step 0"
    );
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_name_error().as_str(),
        "Choose a wallet name"
    );
    assert_eq!(
        app.global::<rl_gui::Onboarding>()
            .get_password_error()
            .as_str(),
        "Choose a password"
    );

    // 4. Mismatched passwords: Create is blocked, the confirm field flags
    //    "Passwords do not match", nothing leaves step 0, no Core call.
    let name = ElementHandle::find_by_accessible_label(app.as_ref(), "Wallet name")
        .next()
        .expect("the name field");
    name.set_accessible_value("ui-create");
    let pw = ElementHandle::find_by_accessible_label(app.as_ref(), "Vault password")
        .next()
        .expect("the password field");
    pw.set_accessible_value(PASSWORD);
    let cf = ElementHandle::find_by_accessible_label(app.as_ref(), "Repeat the password")
        .next()
        .expect("the confirm field");
    cf.set_accessible_value("something-else-9");
    // P6-V20: the checklist's `changed value` handlers run on the next pass
    // (Create is enabled only once Core's rule passes).
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    let create = ElementHandle::find_by_accessible_label(app.as_ref(), "Create wallet")
        .next()
        .expect("the Create button");
    create.mock_single_click(PointerEventButton::Left);

    assert_eq!(
        app.global::<rl_gui::Onboarding>()
            .get_confirm_error()
            .as_str(),
        "Passwords do not match"
    );
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_step(),
        0,
        "a mismatched pair does not leave step 0"
    );
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_password().as_str(),
        PASSWORD,
        "a failed validation keeps the typed values (no Core call was made)"
    );

    // 5. Fix the confirm field: the stale mismatch line clears as the user
    //    types (the live `changed value` callback). `set_accessible_value`
    //    updates the bound value synchronously, but the `in changed value`
    //    handler runs on the next evaluation pass — a window event or
    //    `mock_elapsed_time`'s synchronous step — so flush before asserting.
    cf.set_accessible_value(PASSWORD);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    assert_eq!(
        app.global::<rl_gui::Onboarding>()
            .get_confirm_error()
            .as_str(),
        ""
    );
    // P6-V20: the live checklist tracks the password field: Core's rule
    // passes for this password, so Create is enabled.
    assert!(
        app.global::<rl_gui::Onboarding>().get_checks().ok,
        "the checklist passes for the test password"
    );

    // 6. Create again: the call is in flight, the typed password/confirm
    //    clear from the fields (decision 2), and the result lands on the
    //    words step.
    create.mock_single_click(PointerEventButton::Left);
    assert!(app.global::<rl_gui::Onboarding>().get_create_in_flight());
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_password().as_str(),
        "",
        "the typed password clears when the call is in flight"
    );
    pump_until(&vm, |v| !v.onboarding_create().create_in_flight());
    {
        let v = vm.lock().expect("vm lock");
        assert_eq!(v.onboarding_create().step(), Step::Words);
        assert!(v.onboarding_create().created());
    }
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_step(),
        1,
        "the words step shows after create"
    );
    // The words validate as a BIP39 mnemonic (word list + checksum) — the
    // closed lane checks Core gave a real mnemonic.
    let created_words: Vec<String> = {
        let v = vm.lock().expect("vm lock");
        v.onboarding_create().words()
    };
    assert!(
        created_words.len() == 12 || created_words.len() == 24,
        "a BIP39 mnemonic has 12 or 24 words, got {}",
        created_words.len()
    );
    bip39::Mnemonic::parse_normalized(&created_words.join(" "))
        .expect("the created words parse as a BIP39 mnemonic");

    // 7. A wrong verify word: WHICH position is named (decision 3), the step
    //    stays for a retry, and the flagged field carries the error line.
    //    First advance to the verify step ("I wrote them down").
    let wrote_first = ElementHandle::find_by_accessible_label(app.as_ref(), "I wrote them down")
        .next()
        .expect("the wrote-down button");
    wrote_first.mock_single_click(PointerEventButton::Left);
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_step(),
        2,
        "the verify step shows after the words"
    );
    let (labels, positions) = {
        let v = vm.lock().expect("vm lock");
        (
            v.onboarding_create().verify_labels().to_vec(),
            v.onboarding_create().verify_positions(),
        )
    };
    let wrong_word = if positions[1] != 0 {
        created_words[0].clone()
    } else {
        created_words[1].clone()
    };
    let answers = [
        created_words[positions[0]].clone(),
        wrong_word.clone(),
        created_words[positions[2]].clone(),
    ];
    let (v0, v1, v2) = (
        ElementHandle::find_by_accessible_label(app.as_ref(), &labels[0])
            .next()
            .expect("the first verify field"),
        ElementHandle::find_by_accessible_label(app.as_ref(), &labels[1])
            .next()
            .expect("the second verify field"),
        ElementHandle::find_by_accessible_label(app.as_ref(), &labels[2])
            .next()
            .expect("the third verify field"),
    );
    v0.set_accessible_value(&answers[0]);
    v1.set_accessible_value(&answers[1]);
    v2.set_accessible_value(&answers[2]);
    let verify = ElementHandle::find_by_accessible_label(app.as_ref(), "Verify")
        .next()
        .expect("the Verify button");
    verify.mock_single_click(PointerEventButton::Left);

    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_step(),
        2,
        "a wrong word keeps the verify step (retry)"
    );
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_wrong_slot(),
        1,
        "the wrong slot is flagged"
    );
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_error().as_str(),
        format!("Word {} is wrong — check your notes", positions[1] + 1),
        "the error names which position is wrong"
    );

    // 8. "Show the words again" works ONCE (decision 3): back to the grid,
    //    then the button disables; the retry path re-enters the verify step.
    let again = ElementHandle::find_by_accessible_label(app.as_ref(), "Show the words again")
        .next()
        .expect("the show-again button");
    again.mock_single_click(PointerEventButton::Left);
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_step(),
        1,
        "the words are re-shown once"
    );
    assert!(
        !app.global::<rl_gui::Onboarding>().get_words_show_left(),
        "the re-show is spent"
    );
    let wrote = ElementHandle::find_by_accessible_label(app.as_ref(), "I wrote them down")
        .next()
        .expect("the wrote-down button");
    wrote.mock_single_click(PointerEventButton::Left);
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_step(),
        2,
        "back to the verify step"
    );
    // The (now disabled) button swallows a second click — still verify.
    again.mock_single_click(PointerEventButton::Left);
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_step(),
        2,
        "the spent re-show button is disabled"
    );

    // 9. Right words: Done → the services screen (P5-FX-002a item 5 —
    //    create ends on services, as import does; before it went Home),
    //    the wallet counts as unlocked, and the flow's secrets are gone
    //    (decision 2/4).
    let right = [
        created_words[positions[0]].clone(),
        created_words[positions[1]].clone(),
        created_words[positions[2]].clone(),
    ];
    v0.set_accessible_value(&right[0]);
    v1.set_accessible_value(&right[1]);
    v2.set_accessible_value(&right[2]);
    verify.mock_single_click(PointerEventButton::Left);
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingServices.discriminant(),
        "a correct verify lands on the services screen (P5-FX-002a item 5)"
    );
    pump_until(&vm, |_| true); // drain any pending results
    {
        let v = vm.lock().expect("vm lock");
        assert!(
            v.onboarding_create().words().is_empty(),
            "the words field is empty after verify"
        );
        // Whole-token check, not substring: the redacted Debug carries fixed
        // labels, and sixteen of the 2048 BIP39 words are substrings of
        // them ("name", "step", "true", "false", "word", "wrong", …) — a
        // plain `contains` false-fails on roughly 1 in 6 random mnemonics.
        // A leaked word appears as a VALUE (a bare or quoted token), which
        // can never equal a label. The label set mirrors the manual Debug
        // impl in src/vm/onboarding_create.rs — keep them together.
        let dbg = format!("{:?}", v.onboarding_create());
        let labels: std::collections::BTreeSet<&str> = [
            "OnboardingCreateVm",
            "step",
            "NamePassword",
            "Words",
            "Verify",
            "Done",
            "name",
            "created",
            "create_in_flight",
            "word_count",
            "words_shown_again",
            "leave_ask",
            "wrong_slot",
            "true",
            "false",
            "None",
        ]
        .into_iter()
        .collect();
        // Tokens are trimmed of bracket/comma punctuation so a word leaked in
        // a container (Debug prints `["w", "x"]`) is still seen as a value.
        let tokens: Vec<&str> = dbg
            .split_whitespace()
            .map(|t| t.trim_end_matches(':'))
            .map(|t| t.trim_matches(|c| matches!(c, '[' | ']' | ',')))
            .collect();
        for (i, w) in created_words.iter().enumerate() {
            let quoted = format!("\"{w}\"");
            let leaked = tokens
                .iter()
                .any(|t| !labels.contains(t) && (*t == w.as_str() || *t == quoted.as_str()));
            assert!(!leaked, "the VM Debug leaked a word at index {i}");
        }
        assert!(v.is_unlocked(), "the created wallet counts as unlocked");
    }
    assert_eq!(
        app.global::<rl_gui::Onboarding>().get_password().as_str(),
        "",
        "no password left in the fields"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fable 031 (B6): the words step renders all 24 words as a numbered grid —
/// every word visible at once, no scroll box. This is a LAYOUT measurement
/// (V-F2 shape): the words are injected straight into the VM (the ui_lock.rs
/// node-less recipe), then the 24 word cells are measured at BOTH supported
/// window sizes and must sit fully inside the window. No `Core` involved.
// The repo's allowlisted BIP39 fixture: test-vectors/keys/bip39.json vectors[6] (24 words).
const W24: &str = "letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic bless";

fn app_on_words_step() -> Rc<rl_gui::App> {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        Screen::OnboardingCreate,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    {
        let mut v = vm.lock().expect("vm lock");
        let _ = v.onboarding_create_mut().apply_create(Ok(WalletInfo {
            name: "words-grid".into(),
            created_at: 0,
            words: Some(W24.split_whitespace().map(str::to_string).collect()),
            xpub: Some("xprv-test".into()),
            warnings: Vec::new(),
        }));
        v.start();
    }
    drop(vm);
    app
}

/// All 24 word cells present, each fully inside the `window_h` px window.
fn assert_24_words_fit(window_h: f32, app: &Rc<rl_gui::App>) {
    let model = app.global::<rl_gui::Onboarding>().get_words();
    assert_eq!(model.row_count(), 24, "the words model holds all 24");
    for n in 0..24usize {
        let label = format!("word {}", n + 1);
        let e = ElementHandle::find_by_accessible_label(app.as_ref(), &label)
            .next()
            .unwrap_or_else(|| panic!("the '{label}' cell is absent from the layout"));
        let pos = e.absolute_position();
        let h = e.size().height;
        assert!(
            pos.y >= -0.5,
            "the '{label}' cell top {:.1} px is above the window",
            pos.y
        );
        assert!(
            pos.y + h <= window_h + 0.5,
            "the '{label}' cell bottom {:.1} px exceeds the {window_h} px window",
            pos.y + h
        );
    }
}

#[test]
fn words_grid_shows_all_24_at_the_default_window() {
    let app = app_on_words_step();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 700.0,
        }));
    slint::platform::update_timers_and_animations();
    assert_24_words_fit(700.0, &app);
}

#[test]
fn words_grid_shows_all_24_at_the_minimum_window() {
    let app = app_on_words_step();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    slint::platform::update_timers_and_animations();
    assert_24_words_fit(360.0, &app);
}

/// P6-X59 (rc.1 polish item 2, `onboarding-create/restore/import-*-480x360`):
/// the Vault password box's placeholder ends before its "Show" toggle at the
/// 480x360 minimum — rc.1 drew "Choose a strong password" under "Show". The
/// fix is in the shared KitField, so the three screens that open on the box
/// are checked. Red before: the placeholder had no width, and its right edge
/// passed the toggle's left edge.
fn assert_vault_placeholder_clears_show(screen: Screen) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        screen,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);
    for _ in 0..6 {
        slint::platform::update_timers_and_animations();
    }
    assert_eq!(app.get_route_mirror(), screen.discriminant());
    let rect = |e: &ElementHandle| {
        let (p, s) = (e.absolute_position(), e.size());
        (p.x, p.y, s.width, s.height)
    };
    let show = ElementHandle::find_by_accessible_label(app.as_ref(), "Show password")
        .next()
        .expect("the Vault password box's Show toggle");
    let (sx, sy, _, sh) = rect(&show);
    // The placeholder on the toggle's row, left of it: the Vault password's.
    let beside: Vec<_> = ElementHandle::find_by_element_id(app.as_ref(), "KitField::placeholder-t")
        .map(|p| rect(&p))
        .filter(|&(x, y, _, h)| x < sx && y < sy + sh && y + h > sy)
        .collect();
    assert_eq!(
        beside.len(),
        1,
        "{screen:?}: one placeholder beside Show ({beside:?})"
    );
    let (x, _, w, _) = beside[0];
    assert!(
        x + w <= sx + 0.5,
        "{screen:?}: the placeholder ends at {:.1}, past Show's left edge {sx:.1}",
        x + w
    );
}

#[test]
fn vault_placeholder_clears_show_at_the_minimum_window_on_create() {
    assert_vault_placeholder_clears_show(Screen::OnboardingCreate);
}

#[test]
fn vault_placeholder_clears_show_at_the_minimum_window_on_restore() {
    assert_vault_placeholder_clears_show(Screen::OnboardingRestore);
}

#[test]
fn vault_placeholder_clears_show_at_the_minimum_window_on_import() {
    assert_vault_placeholder_clears_show(Screen::OnboardingImport);
}
/// P6-UI2f: "Show the words again" is a SECONDARY action — surface fill (not
/// the accent) and a text (not on-accent) label — so it reads as "no" next to
/// the Verify primary. The screen pushes the button's rendered colours into
/// the Onboarding global on init and on change (the app.slint theme-dark-sync
/// pattern), so this test reads them there. The global's defaults are black,
/// so the light values below can only come from the button's own render (the
/// default theme is light). No theme flip: a test may not write a Slint
/// global (click-rule 2).
#[test]
fn words_again_button_is_secondary() {
    let app = app_on_words_step();
    slint::platform::update_timers_and_animations();

    let ob = || app.global::<rl_gui::Onboarding>();
    // The init push carries the button's light render; a missed push leaves
    // the black defaults and fails here.
    assert_eq!(
        color_hex(ob().get_words_again_fill()),
        "FFFFFF",
        "the re-show button carries the secondary surface fill (light), not the accent"
    );
    assert_eq!(
        color_hex(ob().get_words_again_label_color()),
        "1A1A1A",
        "the re-show button carries the text (not on-accent) label (light)"
    );
}

// ── P6-X121 ────────────────────────────────────────────────────────────────

/// Item 1 on the create form.
#[test]
fn create_wrong_repeat_password_stays_in_view_at_480x360() {
    let (app, _vm) = ui_focus::app_at(Screen::OnboardingCreate, 480.0, 360.0);
    let screen = "OnboardingCreateScreen";
    ui_focus::wrong_repeat_case(&app, screen, "Create wallet", PASSWORD, |_| {});
}

/// The three word boxes are one Tab press apart, both ways; Return in a box
/// verifies, and the first wrong word's box gets the focus, in view.
#[test]
fn verify_word_boxes_are_one_tab_press_apart_and_a_wrong_word_takes_the_focus() {
    let app = app_on_words_step();
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 480.0,
            height: 360.0,
        }));
    ui_focus::pump();
    let scroll = "OnboardingCreateScreen::steps-scroll";
    click(
        &*app,
        &ui_focus::wheel_to(&app, scroll, "I wrote them down", -24.0),
    );
    ui_focus::pump();
    let labels: Vec<String> = app
        .global::<rl_gui::Onboarding>()
        .get_verify_labels()
        .iter()
        .map(|l| l.to_string())
        .collect();
    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    ui_focus::tab_walk(&app, &labels);

    // "Word 7": the first word is right, the second is wrong, the third empty.
    let nth: usize = labels[0].trim_start_matches("Word ").parse().expect("n");
    let right = W24.split_whitespace().nth(nth - 1).expect("the word");
    type_into(&*app, &ui_focus::control(&*app, labels[0]), right);
    press_key(&*app, Key::Tab);
    type_keys_focused(&*app, "wrong");
    press_key(&*app, Key::Tab);
    ui_focus::pump();
    assert_eq!(ui_focus::focused_box(&app).as_deref(), Some(labels[2]));
    press_key(&*app, Key::Return);
    ui_focus::pump();
    assert_eq!(ui_focus::focused_box(&app).as_deref(), Some(labels[1]));
    let error = ui_focus::control(&*app, labels[1]).accessible_description();
    assert!(error.unwrap_or_default().contains("is wrong"), "it says so");
    let view = ElementHandle::find_by_element_id(&*app, scroll)
        .next()
        .expect("form");
    let field = ElementHandle::find_by_element_id(&*app, "OnboardingCreateScreen::v1")
        .next()
        .expect("the box");
    assert!(
        ui_focus::Bx::of(&view).holds(&ui_focus::Bx::of(&field)),
        "in view"
    );
}

// ── P6-X136: the new-user run findings ─────────────────────────────────────

/// Step 0's `Cancel` button leaves the wizard exactly like Escape does —
/// back to Welcome — and the typed fields are cleared with it.
#[test]
fn create_step_zero_cancel_returns_to_welcome_and_clears_the_fields() {
    let (app, _vm) = ui_focus::app_at(Screen::OnboardingCreate, 1024.0, 700.0);
    let field = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
    };
    field("Wallet name").set_accessible_value("main");
    field("Vault password").set_accessible_value(PASSWORD);
    field("Repeat the password").set_accessible_value(PASSWORD);
    ui_focus::pump();
    let cancel =
        ElementHandle::find_by_element_id(app.as_ref(), "OnboardingCreateScreen::cancel-btn")
            .next()
            .expect("the Cancel button");
    cancel.mock_single_click(PointerEventButton::Left);
    ui_focus::pump();
    assert_eq!(
        app.get_route_mirror(),
        Screen::OnboardingWelcome.discriminant(),
        "Cancel left the wizard"
    );
    let g = app.global::<rl_gui::Onboarding>();
    assert_eq!(g.get_name().as_str(), "", "the name field is cleared");
    assert_eq!(g.get_password().as_str(), "", "the password is cleared");
    assert_eq!(
        g.get_confirm_password().as_str(),
        "",
        "the confirm field is cleared"
    );
}

/// Step 3 (verify) opens with its FIRST word field focused: the three words
/// are asked in ascending grid order, so the first ask is the first box.
#[test]
fn create_verify_step_opens_with_the_first_word_focused() {
    init_no_event_loop();
    let dir = temp_dir("ui-onboard-x136");
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir.clone()),
        Some(vec![("127.0.0.1".to_string(), 18446)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");
    let _stop_guard = StopOnDrop::new(&handle);
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    app.show().expect("app shows");
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::OnboardingCreate,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
    }
    vm::wire(&app, &vm);
    let g = || app.global::<rl_gui::Onboarding>();
    let field = |label: &str| {
        ElementHandle::find_by_accessible_label(app.as_ref(), label)
            .next()
            .unwrap_or_else(|| panic!("no element labelled {label:?}"))
    };
    field("Wallet name").set_accessible_value("x136-focus");
    field("Vault password").set_accessible_value(PASSWORD);
    field("Repeat the password").set_accessible_value(PASSWORD);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    field("Create wallet").mock_single_click(PointerEventButton::Left);
    pump_until(&vm, |v| v.onboarding_create().step() == Step::Words);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    let wrote = ElementHandle::find_by_accessible_label(app.as_ref(), "I wrote them down")
        .next()
        .expect("the wrote-down button");
    wrote.mock_single_click(PointerEventButton::Left);
    ui_focus::pump();
    assert_eq!(g().get_step(), 2, "the verify step is showing");
    let labels: Vec<String> = g()
        .get_verify_labels()
        .iter()
        .map(|l| l.to_string())
        .collect();
    assert_eq!(
        ui_focus::focused_box(&app),
        Some(labels[0].clone()),
        "the first word field has the focus when the step opens"
    );
    handle.stop();
}

/// P6-X151: the Outbound services screen's `Done` button is on screen at every
/// size, below the cards' scroll viewport, with and without an import's lines
/// (the owner's test: below the default window's edge, behind a scroll).
#[test]
fn outbound_services_done_button_is_on_screen_at_every_size() {
    let (app, _vm) = ui_focus::app_at(Screen::OnboardingServices, 1024.0, 700.0);
    for (w, h) in [(1024.0, 700.0), (809.0, 700.0), (480.0, 360.0)] {
        app.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize {
                width: w,
                height: h,
            }));
        for lines in [0, 6] {
            let g = app.global::<rl_gui::OnboardingServices>();
            let text = "Use only one of the two wallets from now on.";
            let rows: Vec<slint::SharedString> = (0..lines).map(|_| text.into()).collect();
            g.set_has_import_warnings(lines > 0);
            g.set_import_warnings(slint::ModelRc::new(slint::VecModel::from(rows)));
            for _ in 0..8 {
                ui_focus::pump();
            }
            let find = |id: &str| {
                let id = format!("OnboardingServicesScreen::{id}");
                let el = ElementHandle::find_by_element_id(app.as_ref(), &id)
                    .next()
                    .unwrap_or_else(|| panic!("{id}"));
                ui_focus::Bx::of(&el)
            };
            let (view, done) = (find("steps-scroll"), find("done-btn"));
            assert!(
                done.y >= view.y + view.h && done.y + done.h <= h && done.x + done.w <= w,
                "{w}x{h}, {lines} lines: Done below the cards (view {view:?}, done {done:?})"
            );
            assert!(view.h >= 100.0, "{w}x{h}: room for the cards ({view:?})");
        }
    }
}
