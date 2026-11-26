//! `gui.toml` loading (P5-A1-1 decision 4): a missing file or a missing key
//! means the default; a malformed file or an invalid value is an error.
//! No node, no network — plain file I/O.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rl_core::Chain;
use rl_gui::config::{
    ConfigError, GuiConfig, Theme, bad_config_mentions_proxy, quarantine_bad_config,
};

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
    // P6-V15: Tor's address prefilled, the switch off.
    assert_eq!(cfg.socks5.as_deref(), Some("socks5://127.0.0.1:9050"));
    assert!(!cfg.socks5_enabled);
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
    assert_eq!(cfg.socks5.as_deref(), Some("socks5://127.0.0.1:9050"));
    assert!(!cfg.socks5_enabled);
    assert!(!cfg.electrum_enabled);
    assert_eq!(
        cfg.electrum_servers,
        curated(),
        "P6-V15: the curated prefill"
    );
    assert_eq!(cfg.theme, Theme::Light);
    assert_eq!(cfg.auto_lock_minutes, 10);
    assert!(cfg.explorer_links, "finding 019: explorer links default on");
    assert!(
        cfg.show_peers_on_home,
        "P6-W27: the peers pill is on when the key is absent"
    );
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

    // P6-V19a: a negative auto-lock clamps to 1 now
    // (`auto_lock_minutes_clamp_to_1_through_60`); a non-integer is still
    // an error.
    std::fs::write(dir.join("gui.toml"), "auto_lock_minutes = \"ten\"\n").expect("write");
    let e = GuiConfig::load(&dir).expect_err("minutes that are not an integer");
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
         show_peers_on_home = false\n\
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
    cfg.socks5_enabled = false;
    cfg.electrum_enabled = false;
    cfg.electrum_servers = Vec::new();
    cfg.theme = Theme::Dark;
    cfg.auto_lock_minutes = 45;
    cfg.explorer_links = false;
    cfg.show_peers_on_home = true;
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
    assert!(loaded.show_peers_on_home);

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
    // P6-V15: an older file with `socks5` and no `socks5_enabled` loads as on.
    c.socks5_enabled = true;
    c.electrum_enabled = true;
    c.electrum_servers = vec!["tcp://127.0.0.1:50001".to_string()];
    c.theme = Theme::System;
    c.auto_lock_minutes = 25;
    c.explorer_links = true;
    c.show_peers_on_home = false;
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

#[test]
fn socks5_not_a_string_is_an_error() {
    // Finding 046: `socks5 = 9050` used to read as "no proxy" and a Tor user
    // silently started direct. A present key with the wrong type is an
    // error, never a default (P6-G05).
    let dir = temp_dir("socks-type");
    for bad in ["socks5 = 9050", "socks5 = true"] {
        std::fs::write(dir.join("gui.toml"), format!("{bad}\n")).expect("write");
        let e = GuiConfig::load(&dir).expect_err(&format!("{bad} must be an error"));
        assert!(
            matches!(e, rl_gui::config::ConfigError::InvalidValue(_)),
            "{bad}: got {e:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn socks5_empty_string_is_an_explicit_no_proxy() {
    // `socks5 = ""` is the explicit "no proxy" form (P6-G05); it loads as
    // `None`, same as an absent key — but only because it is a string.
    let dir = temp_dir("socks-empty");
    std::fs::write(dir.join("gui.toml"), "socks5 = \"\"\n").expect("write");
    let cfg = GuiConfig::load(&dir).expect("an empty socks5 loads");
    assert!(
        cfg.socks5.is_none(),
        "an empty string means no proxy (explicit)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wrong_typed_keys_are_errors_not_defaults() {
    // Finding 046: a PRESENT key with the wrong type fails loudly instead
    // of falling back to the default (P6-G05).
    let dir = temp_dir("wrong-types");
    for bad in [
        "explorer_links = \"yes\"",
        "peer_limit = \"8\"",
        "network = 3",
        "connect = \"127.0.0.1:18445\"",
        "electrum = { enabled = 1 }",
    ] {
        std::fs::write(dir.join("gui.toml"), format!("{bad}\n")).expect("write");
        let e = GuiConfig::load(&dir).expect_err(&format!("{bad} must be an error"));
        assert!(
            matches!(e, rl_gui::config::ConfigError::InvalidValue(_)),
            "{bad}: got {e:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn auto_lock_minutes_above_60_loads_as_60() {
    // P6-G05: more than an hour of inactivity caps at 60 (the setting can't
    // switch itself off; 0 loads as 1 — `auto_lock_minutes_clamp_to_1_through_60`).
    let dir = temp_dir("autolock-cap");
    std::fs::write(dir.join("gui.toml"), "auto_lock_minutes = 100000\n").expect("write");
    let cfg = GuiConfig::load(&dir).expect("a large auto-lock loads capped");
    assert_eq!(cfg.auto_lock_minutes, 60);
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-V19a (finding 011, lock-2fa spec §5 V19): a hand-edited auto-lock
/// clamps to 1–60 at load — 0 or a negative loads as 1 (auto-lock can never
/// be switched off by editing the file), more than 60 as 60.
#[test]
fn auto_lock_minutes_clamp_to_1_through_60() {
    let dir = temp_dir("autolock-clamp");
    for (raw, want) in [
        ("0", 1),
        ("-3", 1),
        ("1", 1),
        ("10", 10),
        ("60", 60),
        ("61", 60),
        ("99", 60),
    ] {
        std::fs::write(dir.join("gui.toml"), format!("auto_lock_minutes = {raw}\n"))
            .expect("write");
        let cfg = GuiConfig::load(&dir).unwrap_or_else(|e| panic!("{raw} loads: {e:?}"));
        assert_eq!(cfg.auto_lock_minutes, want, "auto_lock_minutes = {raw}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_file_loads_the_last_saved_backup() {
    // Finding 046: a crash mid-save can no longer leave an empty gui.toml
    // (the save is atomic), but an empty file that exists anyway recovers
    // the last saved copy from gui.toml.bak instead of starting on
    // defaults (P6-G05).
    let dir = temp_dir("empty-bak");
    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.network = Chain::Regtest;
    cfg.peer_limit = 5;
    cfg.socks5 = Some("socks5://127.0.0.1:9050".to_string());
    cfg.theme = Theme::Dark;
    cfg.save().expect("save the values");

    std::fs::write(dir.join("gui.toml"), "").expect("truncate gui.toml");
    let loaded = GuiConfig::load(&dir).expect("an empty file with a backup loads the backup");
    assert_eq!(loaded.network, Chain::Regtest);
    assert_eq!(loaded.peer_limit, 5);
    assert_eq!(loaded.socks5.as_deref(), Some("socks5://127.0.0.1:9050"));
    assert_eq!(loaded.theme, Theme::Dark);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_damaged_backup_is_an_error() {
    // P6-G05: the backup is recovered by parsing it, so a non-empty backup
    // that is not valid TOML is a Parse error — never silent defaults.
    let dir = temp_dir("bad-bak");
    std::fs::write(dir.join("gui.toml"), "").expect("write an empty gui.toml");
    std::fs::write(dir.join("gui.toml.bak"), "network = \n").expect("write a damaged backup");
    let e = GuiConfig::load(&dir).expect_err("a damaged backup must be an error");
    assert!(
        matches!(e, rl_gui::config::ConfigError::Parse(_)),
        "got {e:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_with_a_blocked_tmp_errors_and_keeps_the_file() {
    // Finding 046: the save writes gui.toml.tmp first and renames over
    // gui.toml, so a tmp path that cannot be created is an Io error and the
    // live gui.toml stays byte-identical to before (a mid-write crash can
    // never truncate it) (P6-G05).
    let dir = temp_dir("tmp-dir");
    let mut cfg = GuiConfig::defaults(dir.clone());
    cfg.socks5 = Some("socks5://127.0.0.1:9050".to_string());
    cfg.save().expect("first save");
    let before = std::fs::read(dir.join("gui.toml")).expect("read gui.toml");

    std::fs::create_dir(dir.join("gui.toml.tmp")).expect("block the tmp path");
    cfg.save()
        .expect_err("the blocked tmp path must be an Io error");

    assert_eq!(
        std::fs::read(dir.join("gui.toml")).expect("read back"),
        before,
        "gui.toml must be byte-identical when the tmp write fails"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── P6-V15 (findings 022 + 023): the proxy switch and the curated servers ──────────

/// Tor's standard local SOCKS5 port: the box's prefill (finding 022).
const TOR_DEFAULT: &str = "socks5://127.0.0.1:9050";

fn curated() -> Vec<String> {
    rl_core::CURATED_ELECTRUM_SERVERS
        .iter()
        .map(|s| s.to_string())
        .collect()
}

#[test]
fn fresh_config_prefills_the_proxy_off_and_the_curated_servers() {
    // A fresh file (missing, or a save of the defaults) shows Tor's default
    // address with the proxy OFF, and the curated Electrum list with Electrum
    // OFF: neither reaches Core.
    let dir = temp_dir("v15-fresh");
    for cfg in [
        GuiConfig::defaults(dir.clone()),
        GuiConfig::load(&dir).expect("missing file"),
    ] {
        assert_eq!(cfg.socks5.as_deref(), Some(TOR_DEFAULT), "prefilled");
        assert_eq!(cfg.electrum_servers, curated(), "the curated list");
        assert!(!cfg.electrum_enabled, "Electrum stays off by default");
        let core = cfg.to_core_config();
        assert_eq!(core.socks5, None, "the proxy is off by default");
        assert!(!core.electrum_enabled);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn electrum_on_with_an_empty_list_uses_the_curated_servers() {
    // Finding 023: enabled with nothing in the box used to start Electrum
    // with NO server; an empty list now means the curated one.
    let dir = temp_dir("v15-empty-electrum");
    std::fs::write(
        dir.join("gui.toml"),
        "electrum = { enabled = true, servers = [] }\n",
    )
    .expect("write");
    let core = GuiConfig::load(&dir).expect("loads").to_core_config();
    assert!(core.electrum_enabled);
    assert_eq!(core.electrum_servers, curated());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn proxy_switched_off_never_reaches_core_and_keeps_its_address() {
    // A new file with the switch off: Core connects without the proxy (the
    // user's explicit choice), and the address survives a save/load trip.
    let dir = temp_dir("v15-off");
    std::fs::write(
        dir.join("gui.toml"),
        "socks5 = \"socks5://10.0.0.5:1080\"\nsocks5_enabled = false\n",
    )
    .expect("write");
    let cfg = GuiConfig::load(&dir).expect("loads");
    assert_eq!(cfg.to_core_config().socks5, None, "off ⇒ None");
    cfg.save().expect("save");
    let again = GuiConfig::load(&dir).expect("reload");
    assert_eq!(again.socks5.as_deref(), Some("socks5://10.0.0.5:1080"));
    assert_eq!(again.to_core_config().socks5, None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_old_file_with_only_socks5_keeps_the_proxy_on() {
    // THE migration (finding 022): a `socks5` address and no
    // `socks5_enabled` is today's active proxy — after the update it must
    // stay on, never silently direct. A save writes the switch explicitly.
    let dir = temp_dir("v15-migrate");
    std::fs::write(
        dir.join("gui.toml"),
        "socks5 = \"socks5://127.0.0.1:9150\"\n",
    )
    .expect("write");
    let cfg = GuiConfig::load(&dir).expect("loads");
    assert_eq!(
        cfg.to_core_config().socks5.as_deref(),
        Some("socks5://127.0.0.1:9150"),
        "an old proxy stays on"
    );
    cfg.save().expect("save");
    let raw = std::fs::read_to_string(dir.join("gui.toml")).expect("read");
    assert!(
        raw.contains("socks5_enabled = true"),
        "saved explicitly:\n{raw}"
    );
    assert_eq!(
        GuiConfig::load(&dir)
            .expect("reload")
            .to_core_config()
            .socks5
            .as_deref(),
        Some("socks5://127.0.0.1:9150")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn proxy_on_without_an_address_fails_closed() {
    // The switch on with an empty or wrong-typed setting must never mean a
    // direct connection: the load fails (the start-failure window shows it).
    let dir = temp_dir("v15-closed");
    for bad in [
        "socks5 = \"\"\nsocks5_enabled = true\n",
        "socks5_enabled = \"yes\"\n",
    ] {
        std::fs::write(dir.join("gui.toml"), bad).expect("write");
        let e = GuiConfig::load(&dir).expect_err(&format!("{bad:?} must fail closed"));
        assert!(
            matches!(e, rl_gui::config::ConfigError::InvalidValue(_)),
            "{bad:?}: got {e:?}"
        );
    }
    // The switch on with a malformed address reaches Core as that address
    // (Core refuses it at start: never None, never direct).
    std::fs::write(
        dir.join("gui.toml"),
        "socks5 = \"socks5://not-a-proxy\"\nsocks5_enabled = true\n",
    )
    .expect("write");
    let core = GuiConfig::load(&dir).expect("loads").to_core_config();
    let proxy = core.socks5.expect("on ⇒ Some, never a direct fallback");
    assert!(
        rl_core::validate_socks5_url(&proxy).is_err(),
        "Core refuses it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reset_network_settings_clears_both_proxy_keys() {
    // The start-failure window's "Reset network settings" (Fable 005 item 4)
    // turns the proxy off AND clears its address; Electrum goes off.
    let dir = temp_dir("v15-reset");
    std::fs::write(
        dir.join("gui.toml"),
        "socks5 = \"socks5://127.0.0.1:9150\"\nelectrum = { enabled = true, servers = [\"a.example:50002\"] }\n",
    )
    .expect("write");
    let mut cfg = GuiConfig::load(&dir).expect("loads");
    rl_gui::bootstrap::reset_network_settings(&mut cfg);
    cfg.save().expect("save");
    let raw = std::fs::read_to_string(dir.join("gui.toml")).expect("read");
    assert!(raw.contains("socks5_enabled = false"), "switch off:\n{raw}");
    assert!(!raw.contains("9150"), "the address is cleared:\n{raw}");
    let core = GuiConfig::load(&dir).expect("reload").to_core_config();
    assert_eq!(core.socks5, None);
    assert!(!core.electrum_enabled);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Finding 052: a TRUNCATED gui.toml that mentions a proxy is a load error,
/// and the raw bytes still say `socks5` — the start-failure window tells
/// the user whose damaged file set a proxy (the check works on text that
/// does not parse; a missing file is "no proxy").
#[test]
fn a_truncated_file_with_a_proxy_is_an_error_and_mentions_the_proxy() {
    let dir = temp_dir("trunc-proxy");
    std::fs::write(
        dir.join("gui.toml"),
        "network = \"mainnet\"\nsocks5 = \"socks5://127.0.0.1:90",
    )
    .expect("write the truncated file");

    assert!(
        matches!(GuiConfig::load(&dir), Err(ConfigError::Parse(_))),
        "an unterminated string must not load"
    );
    assert!(
        bad_config_mentions_proxy(&dir),
        "the raw bytes mention socks5 even though the file does not parse"
    );
    // Case-insensitive: an upper-case key is still a proxy mention.
    let upper = temp_dir("trunc-upper");
    std::fs::write(
        upper.join("gui.toml"),
        "SOCKS5 = \"socks5://127.0.0.1:9050\"",
    )
    .expect("write the upper-case file");
    assert!(bad_config_mentions_proxy(&upper));
    let empty = temp_dir("trunc-none");
    assert!(
        !bad_config_mentions_proxy(&empty),
        "no file → no proxy mention"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&upper);
}

/// P6-G16-F1 (fail closed): a gui.toml that exists but will not READ (here a
/// directory in its place — any error but NotFound) counts as a proxy
/// mention, so the window makes Quit the default instead of guessing "no
/// proxy".
#[test]
fn an_unreadable_gui_toml_counts_as_a_proxy() {
    let dir = temp_dir("unreadable");
    std::fs::create_dir(dir.join("gui.toml")).expect("a directory in gui.toml's place");
    assert!(
        GuiConfig::load(&dir).is_err(),
        "an unreadable gui.toml must not load"
    );
    assert!(
        bad_config_mentions_proxy(&dir),
        "a read error other than NotFound fails closed (proxy)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-G16-F1: an EMPTY gui.toml loads its backup, so a damaged
/// gui.toml.bak is where the parse error comes from — the proxy check reads
/// the backup too, not only gui.toml.
#[test]
fn an_empty_file_with_a_damaged_backup_mentions_the_backups_proxy() {
    let dir = temp_dir("bak-proxy");
    std::fs::write(dir.join("gui.toml"), "").expect("write an empty gui.toml");
    std::fs::write(
        dir.join("gui.toml.bak"),
        "socks5 = \"socks5://127.0.0.1:9050\"\nnetwork = \n",
    )
    .expect("write a damaged backup with a proxy");
    assert!(
        matches!(GuiConfig::load(&dir), Err(ConfigError::Parse(_))),
        "the damaged backup is the load error"
    );
    assert!(
        bad_config_mentions_proxy(&dir),
        "the backup the error came from set a proxy"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Finding 052: "Start with default settings" QUARANTINES the damaged
/// gui.toml — renamed to `gui.toml.bad-YYYYMMDD-HHMMSS` (UTC), never
/// deleted, never overwritten — and the next load finds no file (the
/// default, no proxy).
#[test]
fn quarantine_renames_byte_identical_and_the_next_load_is_the_default() {
    let dir = temp_dir("quarantine");
    let damaged = b"network = \"mainnet\"\nsocks5 = \"socks5://127.0.0.1:90";
    std::fs::write(dir.join("gui.toml"), damaged).expect("write the damaged file");

    // 1_700_000_000 = 2023-11-14 22:13:20 UTC (a fixed clock: the name is
    // deterministic, so the format is pinned).
    let moved = quarantine_bad_config(&dir, 1_700_000_000).expect("quarantine");
    assert_eq!(
        moved.file_name().and_then(|n| n.to_str()),
        Some("gui.toml.bad-20231114-221320"),
        "the quarantined name is gui.toml.bad-YYYYMMDD-HHMMSS in UTC"
    );
    assert!(!dir.join("gui.toml").exists(), "gui.toml is gone");
    assert_eq!(
        std::fs::read(&moved).expect("read the quarantined file"),
        damaged.as_slice(),
        "the quarantined file is byte-identical (never rewritten)"
    );
    let cfg = GuiConfig::load(&dir).expect("no file → the default");
    assert_eq!(cfg.network, Chain::Mainnet);
    // P6-V15: the default prefills Tor's address but the switch is off, so
    // no proxy reaches Core.
    assert!(!cfg.socks5_enabled, "no file → the proxy switch is off");
    assert_eq!(cfg.to_core_config().socks5, None, "no file → no proxy");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Finding 052: two quarantines in the SAME second keep BOTH files — the
/// second gets `-2`, it never overwrites the first.
#[test]
fn two_quarantines_in_one_second_keep_both_files() {
    let dir = temp_dir("quarantine-two");
    let t = 1_700_000_000i64;

    let first = b"socks5 = \"socks5://127.0.0.1:90\"";
    std::fs::write(dir.join("gui.toml"), first).expect("first damaged file");
    let p1 = quarantine_bad_config(&dir, t).expect("first quarantine");

    let second = b"network = \"regtest\"";
    std::fs::write(dir.join("gui.toml"), second).expect("second damaged file");
    let p2 = quarantine_bad_config(&dir, t).expect("second quarantine");

    assert_eq!(
        p1.file_name().and_then(|n| n.to_str()),
        Some("gui.toml.bad-20231114-221320")
    );
    assert_eq!(
        p2.file_name().and_then(|n| n.to_str()),
        Some("gui.toml.bad-20231114-221320-2"),
        "the taken name gets -2 (never overwritten)"
    );
    assert_eq!(std::fs::read(&p1).expect("first kept"), first);
    assert_eq!(std::fs::read(&p2).expect("second kept"), second);
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6-X37: `rtm_decimals` (Settings > Decimal places) loads 0-8 as saved;
/// a missing, out-of-range or wrongly typed value loads as the default 2
/// (a display choice never stops the app from starting), and a save writes
/// it beside the other keys.
#[test]
fn rtm_decimals_loads_0_to_8_and_anything_else_as_2() {
    let dir = temp_dir("decimals");
    assert_eq!(GuiConfig::load(&dir).expect("no file").rtm_decimals, 2);
    for (raw, want) in [
        ("0", 0),
        ("4", 4),
        ("8", 8),
        ("9", 2),
        ("-1", 2),
        ("300", 2),
        ("\"four\"", 2),
        ("2.5", 2),
    ] {
        std::fs::write(dir.join("gui.toml"), format!("rtm_decimals = {raw}\n")).expect("write");
        let cfg = GuiConfig::load(&dir).unwrap_or_else(|e| panic!("{raw} loads: {e:?}"));
        assert_eq!(cfg.rtm_decimals, want, "rtm_decimals = {raw}");
    }
    std::fs::write(dir.join("gui.toml"), "theme = \"dark\"\n").expect("write");
    let mut cfg = GuiConfig::load(&dir).expect("loads");
    assert_eq!(cfg.rtm_decimals, 2, "missing is 2");
    cfg.rtm_decimals = 6;
    cfg.save().expect("save");
    let text = std::fs::read_to_string(dir.join("gui.toml")).expect("read");
    assert!(text.contains("rtm_decimals = 6"), "{text}");
    let back = GuiConfig::load(&dir).expect("reload");
    assert_eq!(back.rtm_decimals, 6);
    assert_eq!(back.theme, Theme::Dark, "the other keys stay");
    let _ = std::fs::remove_dir_all(&dir);
}
