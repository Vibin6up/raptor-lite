#![deny(unsafe_code)]
//! raptor-lite GUI: Slint views + Rust view-models (PLAN §4.2, §7).
//!
//! `deny`, not `forbid`: Slint's generated code opts out for its own glue, which `forbid`
//! refuses (E0453). Hand-written code here still may not use it: xtask's token scan
//! bans the word in every rl-gui file, build.rs may only call `slint_build`, and `include!()`
//! is not allowed (PLAN §9.6, S0b, Michael 11-09).
