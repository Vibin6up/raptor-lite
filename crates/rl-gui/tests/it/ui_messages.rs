//! P6-V29a (finding 044): users read plain sentences, not library errors.
//!
//! Through the real controls (finding 010: type into the field, click the
//! enabled button):
//! - the Send form's Address field: `x` and a wrong-network address;
//! - the Amount field: a bad amount says what to type, without echoing it;
//! - a bad payment link pasted into Address;
//! - an onboarding create into a folder that already holds a wallet (a real
//!   Core, node-less: Core's own "already exists" error is mapped by kind).
//!
//! And the raw-error rule as a source scan: no file outside
//! `vm/messages.rs` builds a shown string from another layer's error
//! (`{e}`, `{other}`, `e.to_string()`), except V29c's pending sites.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use i_slint_backend_testing::init_no_event_loop;
use rl_core::Chain;
use rl_core::api::{CoreError, CreateWallet, SecretString, WalletInfo};
use rl_core::driver::LiveDriver;
use rl_gui::core_handle::CoreHandle;
use rl_gui::vm::router::Screen;
use rl_gui::vm::send::{self, SendVm};
use rl_gui::vm::{self, AppVm};
use rl_gui::{App, SendForm};
use slint::ComponentHandle;

use crate::support::input::{click, type_into};
use crate::support::{fill_id_fields, find, regtest_cfg, temp_dir};

/// A valid mainnet address (the vm/send.rs fixture): the wrong network for
/// a regtest wallet.
const MAINNET_ADDR: &str = "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu";

/// The test wallets' password (12+ characters, the P6-V09 rule; never
/// printed: the assertion messages below never repeat it).
const PASSWORD: &str = "Kp4!zW9#mQ2x";

/// One layout pass.
fn flush() {
    slint::platform::update_timers_and_animations();
}

/// The app on the Send screen (route 9), wired to a fresh regtest VM (the
/// ui_send_form setup).
fn send_form() -> (Rc<App>, Arc<Mutex<SendVm>>) {
    init_no_event_loop();
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    for _ in 0..10 {
        flush();
    }
    app.global::<rl_gui::Router>().set_route(9);
    for _ in 0..3 {
        flush();
    }
    let vm = Arc::new(Mutex::new(SendVm::new(Chain::Regtest)));
    send::wire(&app, &vm);
    (app, vm)
}

#[test]
fn address_x_shows_the_plain_sentence() {
    let (app, _vm) = send_form();
    let addr = find(&app, "Address");

    type_into(app.as_ref(), &addr, "x");
    let shown = app.global::<SendForm>().get_address_error();
    assert_eq!(
        shown.as_str(),
        "That isn't a Raptoreum address. Check it and try again"
    );

    // A valid address of the other network gets its own sentence.
    type_into(app.as_ref(), &addr, MAINNET_ADDR);
    let shown = app.global::<SendForm>().get_address_error();
    assert_eq!(
        shown.as_str(),
        "That address is for a different Raptoreum network. Check it and try again"
    );
    assert!(!shown.contains(MAINNET_ADDR), "the input is not echoed");
}

#[test]
fn bad_amount_says_enter_a_number_without_echoing_it() {
    let (app, _vm) = send_form();
    let amount = find(&app, "Amount (RTM)");

    type_into(app.as_ref(), &amount, "1,5");
    let shown = app.global::<SendForm>().get_amount_error();
    assert_eq!(shown.as_str(), "Enter a number like 1.5");
    assert!(!shown.contains("1,5"), "the input is not echoed: {shown}");
}

#[test]
fn bad_payment_link_shows_the_link_sentence() {
    let (app, _vm) = send_form();
    let addr = find(&app, "Address");

    type_into(app.as_ref(), &addr, "raptoreum:notanaddress?amount=1");
    let shown = app.global::<SendForm>().get_address_error();
    assert_eq!(shown.as_str(), "This payment link has an invalid address");
}

/// Drain the VM's pending `Core` results until `pred` holds (60 s bound).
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
        assert!(
            Instant::now() < deadline,
            "pump_until: the expected state was not reached within 60 s"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn create_into_a_used_folder_says_a_wallet_exists() {
    init_no_event_loop();

    // A real Core on a fresh regtest folder, node-less (a fake endpoint:
    // regtest has no embedded seeds, nothing dials it).
    let dir = temp_dir("messages", "used-folder");
    let (core, driver) = LiveDriver::start(
        regtest_cfg(dir),
        Some(vec![("127.0.0.1".to_string(), 18446)]),
    )
    .expect("LiveDriver starts without a node");
    let handle = CoreHandle::new(core, driver).expect("handle builds");

    // The folder already holds a wallet: set up through Core, because the
    // flow under test is the SECOND create.
    let (tx, rx) = mpsc::channel::<Result<Result<WalletInfo, CoreError>, CoreError>>();
    handle.call(
        move |core, rt| {
            rt.block_on(core.create_wallet(CreateWallet {
                name: "first".to_owned(),
                password: SecretString::from(PASSWORD.to_owned()),
                passphrase: None,
            }))
        },
        move |res| {
            let _ = tx.send(res);
        },
    );
    let first = rx
        .recv_timeout(Duration::from_secs(120))
        .expect("the first create returns");
    assert!(matches!(first, Ok(Ok(_))), "the first wallet is created");

    // The create screen, as a wallet-less install shows it.
    let app = Rc::new(App::new().expect("app builds"));
    app.show().expect("app shows");
    app.window()
        .set_size(slint::WindowSize::Logical(slint::LogicalSize {
            width: 1024.0,
            height: 900.0,
        }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        Some(handle.clone()),
        Duration::from_secs(3600),
        Screen::OnboardingCreate,
    )));
    vm.lock().expect("vm lock").start();
    vm::wire(&app, &vm);

    fill_id_fields(&app, "second", PASSWORD);
    // The password checklist's `changed value` handlers run on the next
    // pass (Create is enabled once Core's rule passes).
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    click(app.as_ref(), &find(&app, "Create wallet"));
    assert!(
        vm.lock()
            .expect("vm lock")
            .onboarding_create()
            .create_in_flight(),
        "Create reached Core"
    );
    pump_until(&vm, |v| !v.onboarding_create().create_in_flight());

    let shown = app.global::<rl_gui::Onboarding>().get_error();
    assert_eq!(
        shown.as_str(),
        "A wallet already exists in this folder. Restart Raptor Lite to open it"
    );
    assert!(!shown.contains(PASSWORD), "the password is never shown");
    handle.stop();
}

// ---------------------------------------------------------------------------
// the raw-error rule (a source scan; not xtask: checks.rs is in flight)

/// Placeholders that put another layer's error text into a string.
const RAW_PLACEHOLDERS: [&str; 8] = [
    "{e}", "{e:?}", "{e:#}", "{err}", "{err:?}", "{error}", "{other}", "{source}",
];
/// Calls that do the same.
const RAW_CALLS: [&str; 4] = [
    "e.to_string()",
    "err.to_string()",
    "error.to_string()",
    "other.to_string()",
];
/// Macros whose text goes to the log (stderr feeds the log file) or a
/// panic, never to a shown field.
const LOG_MACROS: [&str; 8] = [
    "tracing::trace!(",
    "tracing::debug!(",
    "tracing::info!(",
    "tracing::warn!(",
    "tracing::error!(",
    "eprintln!(",
    "panic!(",
    "unreachable!(",
];

/// V29c's sites (finding 044's remaining half, after their branches
/// merge): V29c words them and removes these entries. `None` = the whole
/// file; `Some(text)` = only lines containing `text`.
const V29C_PENDING: [(&str, Option<&str>); 6] = [
    // The start-error window ("start failed: …", "slint: …").
    ("bootstrap.rs", None),
    // "Unlock failed: …", "The wallet runtime is not available" (P6-V19a).
    ("lock.rs", None),
    // The other toasts (explorer, auto-lock, reconnect, clipboard, Core
    // warnings) and the VmResult Debug impls (a Debug line is not shown: an
    // allow entry with that reason replaces this one).
    ("mod.rs", None),
    // Settings toasts ("cannot save settings: …"; P6-V15).
    ("settings.rs", None),
    // `confirm_error_message` and the draft-failure path (P6-V40b).
    (
        "send.rs",
        Some("\"Send failed: {}\", &[&other.to_string()]"),
    ),
    // The explorer opener's error, which mod.rs's toast shows.
    ("tx_detail.rs", Some("e.to_string()")),
];

/// The scanner's state across lines: inside a log macro's arguments (paren
/// depth) and inside a string literal that wraps onto the next line.
#[derive(Default)]
struct LogScan {
    depth: i32,
    in_str: bool,
    esc: bool,
}

impl LogScan {
    /// Feed `s` (the macro's text from its name on, or a whole following
    /// line): parens outside string literals change the depth.
    fn feed(&mut self, s: &str) {
        for c in s.chars() {
            if self.in_str {
                if self.esc {
                    self.esc = false;
                } else if c == '\\' {
                    self.esc = true;
                } else if c == '"' {
                    self.in_str = false;
                }
                continue;
            }
            match c {
                '"' => self.in_str = true,
                '(' => self.depth += 1,
                ')' => self.depth -= 1,
                _ => {}
            }
        }
        // A `\` at the end of a line escapes the newline, not the next char.
        self.esc = false;
        if self.depth <= 0 {
            *self = LogScan::default();
        }
    }

    fn active(&self) -> bool {
        self.depth > 0
    }
}

/// True when `line` builds text from a raw error.
fn is_raw(line: &str) -> bool {
    RAW_PLACEHOLDERS.iter().any(|p| line.contains(p))
        || RAW_CALLS.iter().any(|c| {
            line.match_indices(c).any(|(i, _)| {
                line[..i]
                    .chars()
                    .next_back()
                    .is_none_or(|b| !(b.is_alphanumeric() || b == '_' || b == '.'))
            })
        })
}

/// The first line of the file's test module (`#[cfg(test)]` followed by a
/// `mod` within three lines), if any.
fn test_module_start(lines: &[&str]) -> Option<usize> {
    (0..lines.len()).find(|&i| {
        lines[i].trim() == "#[cfg(test)]"
            && lines[i + 1..]
                .iter()
                .take(3)
                .any(|n| n.trim_start().starts_with("mod "))
    })
}

/// The lines of `src` that build a string from a raw error, outside the
/// test module, `//` comments and log macros: (1-based line, trimmed text).
fn raw_error_lines(src: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = src.lines().collect();
    let end = test_module_start(&lines).unwrap_or(lines.len());
    let mut log = LogScan::default();
    let mut hits = Vec::new();
    for (i, line) in lines[..end].iter().enumerate() {
        if log.active() {
            log.feed(line);
            continue;
        }
        if line.trim_start().starts_with("//") {
            continue;
        }
        let code = match LOG_MACROS.iter().filter_map(|m| line.find(m)).min() {
            Some(at) => {
                log.feed(&line[at..]);
                &line[..at]
            }
            None => line,
        };
        if is_raw(code) {
            hits.push((i + 1, line.trim().to_owned()));
        }
    }
    hits
}

#[test]
fn the_raw_error_scan_finds_what_it_should() {
    let src = r#"
fn shown(e: E) -> String {
    format!("Invalid address: {e}")
}
fn shown2(e: E) -> String {
    e.to_string()
}
fn logged(e: E) {
    tracing::warn!(
        "a long log line (with a paren \
         that wraps: {e}"
    );
    tracing::debug!(error = %e, "x {e}");
}
fn fine(line: &str) -> String {
    // format!("{e}") in a comment
    let s = line.to_string();
    s
}
fn after_the_log(e: E) -> String {
    format!("still shown: {other}")
}
#[cfg(test)]
mod tests {
    fn t(e: E) -> String { format!("{e}") }
}
"#;
    let hits: Vec<usize> = raw_error_lines(src).into_iter().map(|(l, _)| l).collect();
    assert_eq!(hits, vec![3, 6, 21]);
}

#[test]
fn no_shown_string_is_built_from_a_raw_error() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src = manifest.join("src");
    let mut files: Vec<PathBuf> = fs::read_dir(src.join("vm"))
        .expect("src/vm")
        .map(|e| e.expect("dir entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .collect();
    files.push(src.join("bootstrap.rs"));
    files.sort();

    let mut scanned: Vec<String> = Vec::new();
    let mut bad: Vec<String> = Vec::new();
    for path in &files {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .expect("a UTF-8 file name")
            .to_owned();
        if name == "messages.rs" {
            continue; // the one place that words a raw error (and logs it)
        }
        let text = fs::read_to_string(path).expect("read the source");
        let shown = path
            .strip_prefix(manifest)
            .unwrap_or(path)
            .display()
            .to_string();
        for (line, code) in raw_error_lines(&text) {
            let pending = V29C_PENDING
                .iter()
                .any(|(f, needle)| *f == name && needle.is_none_or(|n| code.contains(n)));
            if !pending {
                bad.push(format!("{shown}:{line}: {code}"));
            }
        }
        scanned.push(name);
    }
    for f in [
        "send.rs",
        "assets.rs",
        "onboarding_create.rs",
        "onboarding_restore.rs",
        "onboarding_import.rs",
        "onboarding_services.rs",
        "uri.rs",
    ] {
        assert!(scanned.iter().any(|s| s == f), "the scan covers {f}");
    }
    assert!(
        bad.is_empty(),
        "a shown string is built from another layer's error: word it in vm/messages.rs \
         (one sentence per error kind, the raw error to the log):\n{}",
        bad.join("\n")
    );
}
