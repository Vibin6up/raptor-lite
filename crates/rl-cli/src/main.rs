#![forbid(unsafe_code)]
//! raptor-lite-cli binary entry point (thin — logic lives in `rl_cli`).
//! Every feature scriptable with `--json` (PLAN §4.2); exit codes are
//! documented in the `--help` epilogue.
fn main() -> std::process::ExitCode {
    rl_cli::run()
}
