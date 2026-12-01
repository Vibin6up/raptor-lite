//! One integration-test binary per crate (P6-E1b): every non-live rl-gui
//! test file lives here as a module, so the crate's dependency graph is
//! linked once instead of once per file.
//!
//! The files that stay separate at the `tests/` root need their own
//! process: the live-harness family (`ui_assets_live`, `ui_onboarding_live`,
//! `ui_send_live`, and `bootstrap`, which drives its harness through xtask
//! child processes) runs a regtest node; `ui_cookbook_event_loop` and
//! `ui_theme` each set the Slint platform once per process; and
//! `ui_settings` needs a Core slot that no earlier test may hold — the
//! slot is process-wide (one `Core` per process) and the merged
//! `ui_security` tests leave theirs running until process exit, so the
//! next Core-starting test in this binary panics with "core is already
//! started".

// P6-V01 (Fable 010): the shared real-input helpers (`type_into`, `click`,
// …) live in `tests/support`; the live-harness helpers there stay unused
// in this binary, hence the module-scoped allow (and the test-code
// expect/unwrap allow every `it` module carries at its own root).
#[path = "../support/mod.rs"]
#[allow(dead_code, clippy::expect_used, clippy::unwrap_used)]
mod support;

mod amount_format_props;
mod config;
mod core_guard;
mod core_handle;
mod docs_labels;
mod format;
mod journeys;
mod ui_a11y_names;
mod ui_about;
mod ui_activity;
mod ui_activity_scroll;
mod ui_address_book;
mod ui_asset_create;
mod ui_assets;
mod ui_assets_mint; // P6-AS10
mod ui_backup;
mod ui_brand;
mod ui_collateral;
mod ui_components;
mod ui_cookbook;
mod ui_date_picker;
mod ui_decimals;
mod ui_dirty_flags;
mod ui_export;
mod ui_focus;
mod ui_futures;
mod ui_home;
mod ui_home_activity_row_tip; // P6-X111-f1
mod ui_home_price;
mod ui_lang;
mod ui_lock;
mod ui_lock_forgot;
mod ui_messages;
mod ui_nav;
mod ui_onboarding_create;
mod ui_onboarding_import;
mod ui_onboarding_restore;
mod ui_password_checklist;
mod ui_pop_pos;
mod ui_receive;
mod ui_router;
mod ui_row_menu; // P6-X132
mod ui_scrollbars_main;
mod ui_scrollbars_settings;
mod ui_second_factor;
mod ui_second_factor_reset;
mod ui_security;
mod ui_security_window;
mod ui_send_form;
mod ui_send_review;
mod ui_send_window;
mod ui_start_error;
mod ui_time_settings;
mod ui_tools;
mod ui_tx_detail;
mod uri;
