//! `gui.toml` loading (P5-A1-1 decision 4): a missing file or a missing key
//! means the default; a malformed file or an invalid value is an error.
//! No node, no network — plain file I/O.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::Chain;
use rl_gui::config::{GuiConfig, Theme};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let p = std::env::temp_dir().join(format!("rl-gui-cfg-{tag}-{}-{nanos}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&p) {
        panic!("test temp dir: {e}");
    }
    p
}

#[test]
fn missing_file_is_the_default() {
    let dir = temp_dir("missing");
    let cfg = GuiConfig::load(&dir).expect("a missing file is not an error");
    let want = GuiConfig::defaults(dir.clone());
    assert_eq!(cfg, want);
    assert_eq!(cfg.network, Chain::Mainnet);
    assert_eq!(cfg.peer_limit, 8);
    assert!(cfg.socks5.is_none());
    assert!(!cfg.electrum_enabled);
    assert_eq!(cfg.theme, Theme::Light);
    assert_eq!(cfg.auto_lock_minutes, 10);
    assert!(cfg.explorer_links, "finding 019: explorer links default on");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_key_round_trips() {
    let dir = temp_dir("full");
    std::fs::write(
        dir.join("gui.toml"),
        "network = \"regtest\"\npeer_limit = 12\nsocks5 = \"socks5://127.0.0.1:9050\"\nelectrum = { enabled = true, servers = [\"tcp://127.0.0.1:50001\", \"ssl://127.0.0.1:50002\"] }\ntheme = \"dark\"\nauto_lock_minutes = 30\nexplorer_links = true\nconnect = [\"127.0.0.1:18445\", \"127.0.0.1:18446\"]"
    )
    .expect("write gui.toml");

    let cfg = GuiConfig::load(&dir).expect("valid file loads");
    assert_eq!(cfg.network, Chain::Regtest);
    assert_eq!(cfg.peer_limit, 12);
    assert_eq!(cfg.socks5.as_deref(), Some("socks5://127.0.0.1:9050"));
    assert!(cfg.electrum_enabled);
    assert_eq!(
        cfg.electrum_servers,
        vec!["tcp://127.0.0.1:50001", "ssl://127.0.0.1:50002"]
    );
    assert_eq!(cfg.theme, Theme::Dark);
    assert_eq!(cfg.auto_lock_minutes, 30);
    assert!(cfg.explorer_links);
    assert_eq!(
        cfg.connect,
        vec![
            ("127.0.0.1".to_string(), 18445),
            ("127.0.0.1".to_string(), 18446)
        ]
    );
    // The `LiveDriver::start` hand-off: a non-empty list passes through.
    assert_eq!(
        cfg.connect_list(),
        Some(vec![
            ("127.0.0.1".to_string(), 18445),
            ("127.0.0.1".to_string(), 18446)
        ])
    );
    assert_eq!(cfg.data_dir, dir);

    // The CoreConfig hand-off: everything except `paranoid` (PLAN §5.5: off,
    // not a GUI setting).
    let core = cfg.to_core_config();
    assert_eq!(core.data_dir, dir);
    assert_eq!(core.network, Chain::Regtest);
    assert_eq!(core.peer_limit, 12);
    assert_eq!(core.socks5.as_deref(), Some("socks5://127.0.0.1:9050"));
    assert!(core.electrum_enabled);
    assert!(!core.paranoid);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_keys_fall_back_to_defaults() {
    let dir = temp_dir("partial");
    std::fs::write(dir.join("gui.toml"), "network = \"regtest\"\n").expect("write");
    let cfg = GuiConfig::load(&dir).expect("partial file loads");
    assert_eq!(cfg.network, Chain::Regtest);
    assert_eq!(cfg.peer_limit, 8, "absent peer_limit defaults");
    assert!(cfg.socks5.is_none());
    assert!(!cfg.electrum_enabled);
    assert!(cfg.electrum_servers.is_empty());
    assert_eq!(cfg.theme, Theme::Light);
    assert_eq!(cfg.auto_lock_minutes, 10);
    assert!(cfg.explorer_links, "finding 019: explorer links default on");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn main_alias_maps_to_mainnet() {
    let dir = temp_dir("alias");
    std::fs::write(dir.join("gui.toml"), "network = \"main\"\n").expect("write");
    let cfg = GuiConfig::load(&dir).expect("partial file loads");
    assert_eq!(cfg.network, Chain::Mainnet);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_values_are_errors() {
    let dir = temp_dir("invalid");
    std::fs::write(dir.join("gui.toml"), "network = \"testnet\"\n").expect("write");
    let e = GuiConfig::load(&dir).expect_err("unknown network");
    assert!(matches!(e, rl_gui::config::ConfigError::UnknownNetwork(n) if n == "testnet"));

    std::fs::write(dir.join("gui.toml"), "peer_limit = 0\n").expect("write");
    let e = GuiConfig::load(&dir).expect_err("peer_limit 0");
    assert!(matches!(e, rl_gui::config::ConfigError::InvalidValue(_)));

    std::fs::write(dir.join("gui.toml"), "auto_lock_minutes = -3\n").expect("write");
    let e = GuiConfig::load(&dir).expect_err("negative minutes");
    assert!(matches!(e, rl_gui::config::ConfigError::InvalidValue(_)));

    std::fs::write(dir.join("gui.toml"), "theme = \"neon\"\n").expect("write");
    let e = GuiConfig::load(&dir).expect_err("bad theme");
    assert!(matches!(e, rl_gui::config::ConfigError::InvalidValue(_)));

    // connect: each malformed shape is a typed InvalidValue (never silent).
    for bad in [
        "127.0.0.1",
        ":18445",
        "127.0.0.1:notaport",
        "127.0.0.1:999999",
    ] {
        std::fs::write(dir.join("gui.toml"), format!("connect = [\"{bad}\"]\n")).expect("write");
        let e = GuiConfig::load(&dir).expect_err(&format!("connect = [{bad:?}] must be an error"));
        assert!(
            matches!(e, rl_gui::config::ConfigError::InvalidValue(_)),
            "connect = [{bad:?}]: got {e:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unparseable_file_is_an_error() {
    let dir = temp_dir("broken");
    std::fs::write(dir.join("gui.toml"), "network = \n").expect("write");
    let e = GuiConfig::load(&dir).expect_err("not valid TOML");
    assert!(matches!(e, rl_gui::config::ConfigError::Parse(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn empty_file_is_the_default() {
    let dir = temp_dir("empty");
    std::fs::write(dir.join("gui.toml"), "").expect("write");
    let cfg = GuiConfig::load(&dir).expect("empty file loads");
    assert_eq!(cfg, GuiConfig::defaults(dir.clone()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn data_dir_resolution_never_errors_on_a_real_host() {
    // No env mutation: edition 2024 puts `set_var` behind a safety boundary,
    // and AGENTS rule 4 bars crossing it in this crate. So we assert the
    // resolver succeeds under whatever
    // `$RL_DATA_DIR`/`$XDG_DATA_HOME`/`$HOME` this host carries, and that the
    // result is non-empty. The precedence itself is exercised by the CLI's
    // own data-dir tests (P5-A0-2).
    let resolved = rl_gui::config::resolve_data_dir().expect("resolves on a real host");
    assert!(!resolved.as_os_str().is_empty());
}

#[test]
fn save_keeps_connect_and_unknown_keys() {
    // Fable 006: a pre-existing file with a `connect` the GUI doesn't own, an
    // unknown key, and every GUI field at a NON-default value. The GUI then
    // changes its own fields and saves; `connect` and the unknown key must
    // survive while the GUI fields take the new values.
    let dir = temp_dir("save-preserve");
    std::fs::write(
        dir.join("gui.toml"),
        "network = \"regtest\"\n\
         peer_limit = 16\n\
         socks5 = \"socks5://127.0.0.1:7050\"\n\
         electrum = { enabled = true, servers = [\"tcp://127.0.0.1:50001\"] }\n\
         theme = \"system\"\n\
         auto_lock_minutes = 25\n\
         explorer_links = true\n\
         connect = [\"127.0.0.1:19899\"]\n\
         some_future_key = 42\n",
    )
    .expect("write gui.toml");

    let mut cfg = GuiConfig::defaults(dir.clone());
    assert_eq!(
        GuiConfig::load(&dir).expect("pre-save load"),
        cfg_with(dir.clone())
    );
    // The GUI edits its own fields to new values (and clears socks5).
    cfg.network = Chain::Mainnet;
    cfg.peer_limit = 3;
    cfg.socks5 = None;
    cfg.electrum_enabled = false;
    cfg.electrum_servers = Vec::new();
    cfg.theme = Theme::Dark;
    cfg.auto_lock_minutes = 45;
    cfg.explorer_links = false;
    cfg.save().expect("save onto the existing file");

    let loaded = GuiConfig::load(&dir).expect("reload after save");
    // connect and the GUI-owned fields both land where expected.
    assert_eq!(loaded.connect, vec![("127.0.0.1".to_string(), 19899)]);
    assert_eq!(loaded.network, Chain::Mainnet);
    assert_eq!(loaded.peer_limit, 3);
    assert!(loaded.socks5.is_none(), "cleared socks5 must not stick");
    assert!(!loaded.electrum_enabled);
    assert!(loaded.electrum_servers.is_empty());
    assert_eq!(loaded.theme, Theme::Dark);
    assert_eq!(loaded.auto_lock_minutes, 45);
    assert!(!loaded.explorer_links);

    // The unknown key is still literally present in the file (GuiConfig does
    // not model it, so check the raw text).
    let raw = std::fs::read_to_string(dir.join("gui.toml")).expect("read back");
    assert!(
        raw.contains("some_future_key = 42"),
        "unknown key was dropped by save:\n{raw}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The non-default configuration the "save preserves" test starts from, so the
/// pre-save state is asserted rather than assumed.
fn cfg_with(dir: PathBuf) -> GuiConfig {
    let mut c = GuiConfig::defaults(dir);
    c.network = Chain::Regtest;
    c.peer_limit = 16;
    c.socks5 = Some("socks5://127.0.0.1:7050".to_string());
    c.electrum_enabled = true;
    c.electrum_servers = vec!["tcp://127.0.0.1:50001".to_string()];
    c.theme = Theme::System;
    c.auto_lock_minutes = 25;
    c.explorer_links = true;
    c.connect = vec![("127.0.0.1".to_string(), 19899)];
    c
}

#[test]
fn save_on_malformed_file_errors_and_leaves_it_untouched() {
    // A file that exists but is not valid TOML: save must error and NOT
    // overwrite it (the user wrote that file, so failing loudly beats
    // silently dropping their connect).
    let dir = temp_dir("save-malformed");
    let original = "network = \n";
    std::fs::write(dir.join("gui.toml"), original).expect("write gui.toml");

    let cfg = GuiConfig::defaults(dir.clone());
    cfg.save().expect_err("a malformed file must be an error");

    let after = std::fs::read_to_string(dir.join("gui.toml")).expect("read back");
    assert_eq!(
        after, original,
        "the malformed file must not be overwritten"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_with_no_file_writes_a_fresh_one() {
    // No existing file → a fresh one with every GUI key, no connect.
    let dir = temp_dir("save-fresh");
    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.theme = Theme::Dark;
    cfg.save().expect("save with no file succeeds");

    let loaded = GuiConfig::load(&dir).expect("reload the fresh file");
    assert_eq!(loaded.theme, Theme::Dark);
    assert_eq!(loaded.network, Chain::Mainnet);
    assert_eq!(loaded.peer_limit, 8);
    assert!(loaded.connect.is_empty(), "a fresh file has no connect");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Finding 019: a fresh `gui.toml` (no keys) has explorer links on and the
/// one-time notice unseen; both keys round trip through `save`.
#[test]
fn explorer_keys_default_and_round_trip() {
    let dir = temp_dir("explorer-keys");
    std::fs::write(dir.join("gui.toml"), "theme = \"light\"\n").expect("write");
    let mut cfg = GuiConfig::load(&dir).expect("loads");
    assert!(cfg.explorer_links, "links on without the key");
    assert!(!cfg.explorer_notice_seen, "the notice not yet seen");
    cfg.explorer_links = false;
    cfg.explorer_notice_seen = true;
    cfg.save().expect("save");
    let back = GuiConfig::load(&dir).expect("reload");
    assert!(!back.explorer_links);
    assert!(back.explorer_notice_seen);
    let _ = std::fs::remove_dir_all(&dir);
}
