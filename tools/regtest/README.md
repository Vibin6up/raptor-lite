# tools/regtest/

Regtest harness for E2E: `rl_env.py` (node lifecycle, RPC wrapper,
SOCKS5-aware fund/mine helpers) driven by `cargo xtask regtest …`.

The subcommand skeleton exists in xtask (P0-01); the real wiring —
node build, `up|down|status|mine|fund|mocktime|create-asset|send-asset`,
and the E2E suite that `gate workspace` runs — lands in **P0-05** (PLAN §9.3).
