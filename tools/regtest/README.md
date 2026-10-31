# tools/regtest/

Regtest harness for E2E: `rl_env.py` (node lifecycle, RPC wrapper,
fund/mine/mocktime helpers) driven by `cargo xtask regtest …`.

Environment: 3 `raptoreumd` nodes from Raptoreum Core develop `458a069`
(node0 = controller + faucet, holds the regtest spork key), `-regtest
-mocktime=0`, sporks 2/3/17/19 active at `up`. Secrets (RPC creds) live in
`tools/regtest/regtest-env.json` (gitignored) — never printed (AGENTS.md rule 8).

## Verbs

    cargo xtask regtest up                 # build once, start nodes, wait ready,
                                           # mine 100 blocks, fund faucet (~50k RTM)
    cargo xtask regtest status             # JSON: nodes, tip (+chainlock), quorums,
                                           # faucet balance, live sporks_enabled
    cargo xtask regtest mine N             # mine N blocks on node0
    cargo xtask regtest fund ADDR AMT      # faucet pays AMT RTM to ADDR (reports IS lock)
    cargo xtask regtest mocktime SECS      # advance chain time SECS from the tip on all
                                           # nodes (0 = real time); sets the env json clock
    cargo xtask regtest spork NAME|ID on|off
                                           # toggle on node0: SPORK_2_INSTANTSEND_ENABLED
                                           # (10001) / SPORK_19_CHAINLOCKS_ENABLED (10018);
                                           # on=0 (always active), off=4070908800 (2100);
                                           # waits until every node's `spork show` agrees
                                           # (fail after 60 s)
    cargo xtask regtest mode mainnet|full  # mainnet: sporks 2+19 off (mainnet today);
                                           # full: both on (the default at `up`)
    cargo xtask regtest invalidate HASH    # invalidateblock on node0, then wait until
                                           # every node agrees on the tip (fail after 60 s)
    cargo xtask regtest reconsider HASH    # reconsiderblock on node0, same wait
    cargo xtask regtest rpc IDX METHOD [JSON...]
                                           # print one node's JSON RPC result; read-mostly:
                                           # stop / spork / invalidateblock / reconsiderblock
                                           # are refused here (use the dedicated verbs)
    cargo xtask regtest create-asset NAME [--decimals N] [--cap N] [--minout N] [--rootaddr A]
    cargo xtask regtest mint-asset NAME AMT
    cargo xtask regtest send-asset NAME AMT --to A
    cargo xtask regtest e2e                # self-test: IS-locked RTM tx, create/mint/send
                                           # asset, read back balances
    cargo xtask regtest down               # stop all nodes, clear env json

Notes:
- `spork`/`mode`/`invalidate`/`reconsider` converge the whole mesh before
  returning: Core's signed spork broadcast and block relay take a few seconds
  to reach every peer, so the harness polls `spork show` / `getbestblockhash`
  on all nodes until they agree.
- Under `mocktime SECS`, Core's `IsSporkActive` compares the spork value
  against the mocked clock; `status` and the env json both use that rule
  (value < adjusted time ⇒ active).
- `status` reports the LIVE spork state from node0 (not the `up`-time
  snapshot), so it reflects `spork`/`mode` changes.

## Tests

- `python3 tools/regtest/test_rl_env_review.py --parse` — no node needed;
  parser + `rpc`-refusal suite (run by the G0 gate via `.cards/P3-T1.accept`).
- `python3 tools/regtest/test_rl_env_review.py` — live suite (P0-05-R F1..F4,
  P0-05-F2 e2e); needs `regtest up` first.
