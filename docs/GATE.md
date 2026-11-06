# bin/gate — the card gate

`bin/gate <CARD> [--crate <c>]...` gates one card's branch: it runs
`cargo xtask gate card` for each named crate (without `--crate`: the
tools-only gate), then adds three checks. One line per step; exit 0 only
when every step passes, ending `GATE PASS <CARD>` or `GATE FAIL`.

Steps:
1. `check (<crate>|tools)` — the card gate for that crate.
2. `protected` — existing files under `test-vectors/`, `AGENTS.md`, and
   other cards' `.cards/*` change or are deleted only when the card's
   `.cards/<CARD>.owns` lists them. New files are fine: the owned-files
   step already requires every new file to match an owns line.
3. `api` — any change to `crates/rl-core/src/api.rs`, or a `pub` item change
   in `crates/rl-primitives/src/`, prints the diff and fails unless the
   card's commit body has a `Contract change: <reason>` line.
4. `lane` — the one word in `.cards/<CARD>.lane` (written by the card);
   a report only, it never fails the gate.

"Changed" means what xtask's owned-check sees (xtask/src/checks.rs
`changed_files`): the diff from `merge-base(main, HEAD)` plus untracked
files, repo-root `target/` excluded.

Python 3 stdlib only: the checks live in `tools/gate/gatecheck.py`, tested
by `tools/gate/test_gate.py` (`python3 -m unittest discover tools/gate`).

Cards keep using `cargo xtask gate card` until the coordinator switches
the template; this card switches nothing.
