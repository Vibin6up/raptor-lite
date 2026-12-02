//! P6-L0: languages — the mechanism on the Welcome and Settings screens.
//!
//! The interface language is process-wide (`i18n::select` holds the current
//! table and points Slint at the matching bundled `.po`), so these tests run
//! in the gate's serial pass of this binary and each puts English back when
//! it ends (`ResetLang`). No Core: the apps are node-less, seeded from a
//! temporary `gui.toml`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{
    AccessibleRole, ElementHandle, init_no_event_loop, mock_elapsed_time,
};
use rl_gui::config::{GuiConfig, Language};
use rl_gui::i18n;
use rl_gui::vm::router::Screen;
use rl_gui::vm::{self, AppVm};
use slint::ComponentHandle;
use slint::platform::PointerEventButton;

// ── fixtures ────────────────────────────────────────────────────────────────

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rl-gui-ui-lang-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Puts the process-wide interface language back to English when a test ends
/// (pass or fail) — the next test starts what English costs: nothing.
struct ResetLang;

impl Drop for ResetLang {
    fn drop(&mut self) {
        i18n::select("en");
    }
}

/// The app on `initial`, node-less, with `cfg` seeded and the VM wired; tall
/// enough for the whole Settings form (the test backend skips clipped
/// elements).
fn app_on(initial: Screen, cfg: GuiConfig) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    app_at(initial, cfg, 1024.0, 1600.0)
}

/// Same as [`app_on`] at a chosen window size (the rail breakpoint is 720 px
/// wide — a 480 px window hides the rail and shows the top strip's Menu).
fn app_at(
    initial: Screen,
    cfg: GuiConfig,
    width: f32,
    height: f32,
) -> (Rc<rl_gui::App>, Rc<Mutex<AppVm>>) {
    init_no_event_loop();
    let app = Rc::new(rl_gui::App::new().expect("app builds"));
    // P6-L0: a language chosen before this first component existed (the
    // reload test) only took effect on the Slint side once the table
    // registered with this instance — re-apply it here.
    i18n::sync_with_slint();
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width,
            height,
        }));
    for _ in 0..8 {
        slint::platform::update_timers_and_animations();
    }
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::ZERO,
        initial,
    )));
    {
        let mut v = vm.lock().expect("vm lock");
        v.start();
        v.apply_gui_config(cfg);
    }
    vm::wire(&app, &vm);
    assert_eq!(app.get_route_mirror(), initial.discriminant());
    (app, vm)
}

/// The element labelled `label` with role `role`.
fn by_label(app: &impl ComponentHandle, label: &str, role: AccessibleRole) -> ElementHandle {
    find(app, label, role).unwrap_or_else(|| panic!("no {role:?} labelled \"{label}\" renders"))
}

fn find(app: &impl ComponentHandle, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(app, label).find(|e| e.accessible_role() == Some(role))
}

fn click(app: &impl ComponentHandle, label: &str, role: AccessibleRole) {
    by_label(app, label, role).mock_single_click(PointerEventButton::Left);
    pump();
}

/// One event-loop pass, so queued `changed` handlers run (1.18.1).
fn pump() {
    mock_elapsed_time(Duration::from_millis(10));
}

/// Pick `name` in the language picker (the shared `KitLanguage` control): the
/// list shows a few rows at a time, so its search line narrows it first.
fn pick_language(app: &rl_gui::App, label: &str, name: &str) {
    click(app, label, AccessibleRole::Combobox);
    let search = format!("{}{label}", rl_gui::i18n::tr("Search "));
    by_label(app, &search, AccessibleRole::TextInput).set_accessible_value(name);
    pump();
    click(app, name, AccessibleRole::RadioButton);
}

/// P6-L8: every language is in the list, English first, and the search line
/// takes a language's own name or its English one.
#[test]
fn the_list_has_every_language_and_is_searched_in_english_too() {
    let mut vm = rl_gui::vm::settings::SettingsVm::default();
    let all = vm.language_options();
    assert_eq!(all.len(), 26);
    assert_eq!(all[0], Language::English);
    for l in Language::ALL {
        for word in [l.label(), l.english_name(), l.as_str()] {
            vm.set_language_search(word);
            assert!(vm.language_options().contains(&l), "{word}");
        }
    }
    vm.set_language_search("japan");
    assert_eq!(vm.language_options(), [Language::Japanese]);
}

// ── the GUI test the card names ────────────────────────────────────────────

/// Choose Deutsch in Settings through the real control; a Settings label goes
/// German at once; back to English; the choice lands in `gui.toml` and a
/// reload reads it back.
/// P6-L8: the restore screen's month list is kept between passes; a language
/// change builds it again.
#[test]
fn the_month_list_follows_the_language() {
    let _reset = ResetLang;
    let dir = temp_dir("months");
    let (app, vm) = app_on(Screen::OnboardingRestore, GuiConfig::defaults(dir));
    let first = || {
        use slint::Model;
        app.global::<rl_gui::OnboardingRestore>()
            .get_months()
            .row_data(0)
            .expect("a row")
    };
    assert_eq!(first(), "I don't know");
    let german = Language::ALL
        .iter()
        .position(|l| *l == Language::German)
        .expect("German");
    vm.lock()
        .unwrap()
        .on_language_picked(i32::try_from(german).expect("index"));
    assert_ne!(first(), "I don't know");
    assert_eq!(first(), i18n::tr("I don't know").as_ref());
}

#[test]
fn settings_language_row_switches_to_german_and_back() {
    let _lang = ResetLang;
    let dir = temp_dir("settings-row");
    let cfg = GuiConfig::defaults(dir.clone());
    cfg.save().expect("seed gui.toml");

    let (app, vm) = app_on(Screen::Settings, cfg.clone());

    // English first: the row's combobox carries the English label and the
    // screen title is the English one.
    by_label(&*app, "Language", AccessibleRole::Combobox);
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Settings")
            .next()
            .is_some(),
        "the English title renders"
    );

    // Through the real control: open the picker, tap Deutsch.
    pick_language(&app, "Language", "Deutsch");

    // At once, no restart: the combobox re-labels itself German and the
    // screen title switches with it.
    by_label(&*app, "Sprache", AccessibleRole::Combobox);
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Einstellungen")
            .next()
            .is_some(),
        "a Settings label is German after the pick"
    );
    assert_eq!(
        vm.lock().expect("vm lock").settings().language(),
        Language::German
    );

    // And the choice is in gui.toml, where a reload finds it.
    let raw = std::fs::read_to_string(dir.join("gui.toml")).expect("read gui.toml");
    assert!(raw.contains("language = \"de\""), "the file:\n{raw}");
    assert_eq!(
        GuiConfig::load(&dir).expect("reload").language,
        Language::German
    );

    // Back to English through the same control.
    pick_language(&app, "Sprache", "English");
    by_label(&*app, "Language", AccessibleRole::Combobox);
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Settings")
            .next()
            .is_some(),
        "the English title is back"
    );
    assert_eq!(
        vm.lock().expect("vm lock").settings().language(),
        Language::English
    );
    assert_eq!(
        GuiConfig::load(&dir)
            .expect("reload after switching back")
            .language,
        Language::English
    );

    let _ = app.hide();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The Welcome screen's small picker uses the same component: picking Русский
/// there translates the Welcome texts at once, and the picker rows stay
/// endonyms (each language listed by its own name, in any language).
#[test]
fn welcome_picker_translates_the_welcome() {
    let _lang = ResetLang;
    let dir = temp_dir("welcome-picker");
    let cfg = GuiConfig::defaults(dir.clone());
    cfg.save().expect("seed gui.toml");

    let (app, vm) = app_on(Screen::OnboardingWelcome, cfg);

    by_label(&*app, "Language", AccessibleRole::Combobox);
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Welcome to Raptor Lite")
            .next()
            .is_some(),
        "the English title renders"
    );

    pick_language(&app, "Language", "Русский");

    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Добро пожаловать в Raptor Lite")
            .next()
            .is_some(),
        "the Welcome title is Russian after the pick"
    );
    assert_eq!(
        app.global::<rl_gui::Settings>().get_language_text(),
        "Русский",
        "the closed list names the picked language"
    );
    // The row labels never translate: Deutsch is still named Deutsch.
    by_label(&*app, "Язык", AccessibleRole::Combobox);
    pick_language(&app, "Язык", "Deutsch");
    assert_eq!(
        vm.lock().expect("vm lock").settings().language(),
        Language::German
    );

    // A line the VM wrote at the start follows too. P6-X165: Welcome's
    // import button opens the chooser; its backup row opens the page.
    click(
        &*app,
        "Schlüssel oder Wallet importieren",
        AccessibleRole::Button,
    );
    click(
        &*app,
        "Raptor-Lite-Sicherungsdatei",
        AccessibleRole::ListItem,
    );
    assert_eq!(
        app.global::<rl_gui::OnboardingRestoreBackup>()
            .get_file_text(),
        "Noch keine Datei ausgewählt."
    );

    let _ = app.hide();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-L3: a Tools label follows the process-wide language switch (the picker
/// lives on Settings and Welcome; the switch itself is the same `i18n::select`
/// they run) and comes back — English stays letter for letter.
#[test]
fn tools_labels_follow_the_language_and_back() {
    let _lang = ResetLang;
    let dir = temp_dir("tools-lang");
    let cfg = GuiConfig::defaults(dir.clone());
    cfg.save().expect("seed gui.toml");

    let (app, _vm) = app_on(Screen::Tools, cfg);

    // English first: the screen title and a section label render exactly as
    // written.
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Tools")
            .next()
            .is_some(),
        "the English title renders"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Export transactions")
            .next()
            .is_some(),
        "the English export label renders"
    );

    // The switch: the same elements go German at once, no restart.
    assert!(i18n::select("de"), "the .po parses");
    i18n::sync_with_slint();
    pump();

    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Werkzeuge")
            .next()
            .is_some(),
        "the title is German after the switch"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Transaktionen exportieren")
            .next()
            .is_some(),
        "the export label is German after the switch"
    );

    // Back to English: the original wording returns, letter for letter.
    i18n::select("en");
    i18n::sync_with_slint();
    pump();
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Tools")
            .next()
            .is_some(),
        "the English title is back"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Export transactions")
            .next()
            .is_some(),
        "the English export label is back"
    );

    let _ = app.hide();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A saved choice survives the next start: a fresh app, built from the reloaded
/// config the way the bootstrap applies it, opens already in German.
#[test]
fn choice_survives_a_reload() {
    let _lang = ResetLang;
    let dir = temp_dir("reload");
    let cfg = GuiConfig::defaults(dir.clone());
    cfg.save().expect("seed gui.toml");

    // First start, English: set German through the control.
    let (app, _vm) = app_on(Screen::Settings, cfg.clone());
    pick_language(&app, "Language", "Deutsch");
    let _ = app.hide();

    // "The next start": read the file back and apply it as the bootstrap does.
    let loaded = GuiConfig::load(&dir).expect("reload after the first start");
    assert_eq!(loaded.language, Language::German);
    assert!(
        i18n::select(loaded.language.as_str()),
        "the .po parses at start"
    );

    // The very first frame is German — no interaction needed. (Its own thread:
    // the test platform is set once per thread.)
    std::thread::spawn(move || {
        let (app2, _vm2) = app_on(Screen::Settings, loaded);
        by_label(&*app2, "Sprache", AccessibleRole::Combobox);
        assert!(
            ElementHandle::find_by_accessible_label(&*app2, "Einstellungen")
                .next()
                .is_some(),
            "the reloaded app opens in German"
        );
        let _ = app2.hide();
    })
    .join()
    .expect("the second start");

    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-L1: a label of a marked screen changes with the language and back —
/// the send form's "Fee" caption (send.slint) reads "Gebühr" under Deutsch
/// and "Fee" again under Englisch (the other labels of the card's screens
/// ride the same table; this one is representative).
#[test]
fn send_label_switches_to_german_and_back() {
    let _lang = ResetLang;
    let dir = temp_dir("send-label");
    let cfg = GuiConfig::defaults(dir.clone());
    cfg.save().expect("seed gui.toml");

    let (app, _vm) = app_on(Screen::Send, cfg);

    // English first: the fee caption carries the English label.
    by_label(&*app, "Fee", AccessibleRole::Text);

    // Deutsch: the same element reads German (the bundled .po), the English
    // label is gone.
    assert!(i18n::select("de"), "the German table loads");
    i18n::sync_with_slint();
    pump();
    by_label(&*app, "Gebühr", AccessibleRole::Text);
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Fee")
            .next()
            .is_none(),
        "the English label is gone"
    );

    // Back to Englisch: the English label comes back and the German one is
    // gone.
    assert!(i18n::select("en"));
    i18n::sync_with_slint();
    pump();
    by_label(&*app, "Fee", AccessibleRole::Text);
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Gebühr")
            .next()
            .is_none(),
        "the German label is gone"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── P6-L2: the asset screens ────────────────────────────────────────────────

/// P6-L2: the Assets screen's labels go German at once and back — the Slint
/// texts through the bundled table, the Rust side's words through `i18n::tr`
/// (the row's "Unverified asset" name).
#[test]
fn assets_labels_switch_to_german_and_back() {
    let _lang = ResetLang;
    let dir = temp_dir("assets-german");
    let cfg = GuiConfig::defaults(dir.clone());
    cfg.save().expect("seed gui.toml");

    let (app, _vm) = app_on(Screen::Assets, cfg);

    // English: the title, the create button and the empty state.
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Assets")
            .next()
            .is_some(),
        "the English title renders"
    );
    by_label(&*app, "Create asset", AccessibleRole::Button);
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "No assets yet")
            .next()
            .is_some(),
        "the English empty state renders"
    );

    // The pick: the Slint texts switch at once…
    assert!(i18n::select("de"), "the German table loads");
    pump();
    by_label(&*app, "Asset erstellen", AccessibleRole::Button);
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Noch keine Assets")
            .next()
            .is_some(),
        "the empty state is German after the pick"
    );
    // …and the Rust side's words with them.
    assert_eq!(i18n::tr("Unverified asset"), "Nicht verifiziertes Asset");

    // And back to English.
    assert!(i18n::select("en"), "back to English");
    pump();
    by_label(&*app, "Create asset", AccessibleRole::Button);
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "No assets yet")
            .next()
            .is_some(),
        "the English empty state is back"
    );
    assert_eq!(i18n::tr("Unverified asset"), "Unverified asset");

    let _ = app.hide();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-L4: a label on the lock screen (this card's file) changes with the
/// language and changes back: the first frame is German when the table is,
/// and English again when it is back. (Each start runs on its own thread —
/// the test platform is set once per thread.)
#[test]
fn lock_title_switches_to_german_and_back() {
    let _lang = ResetLang;
    let dir = temp_dir("lock-screen");
    let cfg = GuiConfig::defaults(dir.clone());
    cfg.save().expect("seed gui.toml");

    // English first: the lock screen's title renders in English.
    let (app, _vm) = app_on(Screen::Lock, cfg.clone());
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Wallet locked")
            .next()
            .is_some(),
        "the English title renders"
    );
    let _ = app.hide();

    // German: a fresh start reads the table the way the bootstrap does, and
    // the very first frame carries the German title.
    assert!(i18n::select("de"), "the .po parses at start");
    let german_cfg = cfg.clone();
    std::thread::spawn(move || {
        let (app2, _vm2) = app_on(Screen::Lock, german_cfg);
        assert!(
            ElementHandle::find_by_accessible_label(&*app2, "Wallet gesperrt")
                .next()
                .is_some(),
            "the lock title is German"
        );
        let _ = app2.hide();
    })
    .join()
    .expect("the German start");

    // And back: a further fresh start is English again.
    i18n::select("en");
    std::thread::spawn(move || {
        let (app3, _vm3) = app_on(Screen::Lock, cfg);
        assert!(
            ElementHandle::find_by_accessible_label(&*app3, "Wallet locked")
                .next()
                .is_some(),
            "the English title is back"
        );
        let _ = app3.hide();
    })
    .join()
    .expect("the English start");

    let _ = std::fs::remove_dir_all(&dir);
}

// ── P6-L6: the app chrome's menu scrim label ────────────────────────────────

/// P6-L6: the menu scrim's label (app.slint's "Close menu") goes German with
/// the language and back — the label of a screen this card marked.
#[test]
fn menu_scrim_label_switches_to_german_and_back() {
    let _lang = ResetLang;
    let dir = temp_dir("menu-scrim");
    let cfg = GuiConfig::defaults(dir.clone());
    cfg.save().expect("seed gui.toml");

    // Narrow (below the 720 px rail breakpoint): the top strip's Menu button
    // shows and the panel opens over the scrim.
    let (app, _vm) = app_at(Screen::Settings, cfg, 480.0, 360.0);

    // Open the panel through the real button; the scrim comes with it.
    by_label(&*app, "Menu", AccessibleRole::Button).mock_single_click(PointerEventButton::Left);
    pump();
    assert!(app.global::<rl_gui::Nav>().get_open(), "the panel opened");
    by_label(&*app, "Close menu", AccessibleRole::Button);

    // Deutsch: the scrim's label re-reads the bundled .po; the English
    // label is gone.
    assert!(i18n::select("de"), "the German table loads");
    i18n::sync_with_slint();
    pump();
    by_label(&*app, "Menü schließen", AccessibleRole::Button);
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Close menu")
            .next()
            .is_none(),
        "the English label is gone"
    );

    // Back to English: the English label returns, the German one is gone.
    assert!(i18n::select("en"));
    i18n::sync_with_slint();
    pump();
    by_label(&*app, "Close menu", AccessibleRole::Button);
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Menü schließen")
            .next()
            .is_none(),
        "the German label is gone"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── P6-L7: the setup screens ───────────────────────────────────────────────

/// P6-L7: a label of a setup screen changes with the language and back —
/// the restore-from-backup screen's title and file caption (slint) read
/// German under Deutsch and English again under Englisch, and the Rust
/// side's words ride the same table through `i18n::tr`.
#[test]
fn restore_backup_labels_switch_to_german_and_back() {
    let _lang = ResetLang;
    let dir = temp_dir("restore-backup-lang");
    let cfg = GuiConfig::defaults(dir.clone());
    cfg.save().expect("seed gui.toml");

    let (app, _vm) = app_on(Screen::OnboardingRestoreBackup, cfg);

    // English: the screen title and the file caption carry the English
    // wording, letter for letter.
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Restore from a backup file")
            .next()
            .is_some(),
        "the English title renders"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Backup file")
            .next()
            .is_some(),
        "the English file caption renders"
    );

    // The switch: the Slint texts go German at once…
    assert!(i18n::select("de"), "the German table loads");
    pump();
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Aus Sicherungsdatei wiederherstellen")
            .next()
            .is_some(),
        "the title is German after the switch"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Sicherungsdatei")
            .next()
            .is_some(),
        "the file caption is German after the switch"
    );
    // …and the Rust side's words with them.
    assert_eq!(i18n::tr("Choose a password"), "Passwort festlegen");

    // And back to English: the original wording returns.
    assert!(i18n::select("en"), "back to English");
    pump();
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Restore from a backup file")
            .next()
            .is_some(),
        "the English title is back"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&*app, "Backup file")
            .next()
            .is_some(),
        "the English file caption is back"
    );
    assert_eq!(i18n::tr("Choose a password"), "Choose a password");

    let _ = app.hide();
    let _ = std::fs::remove_dir_all(&dir);
}
