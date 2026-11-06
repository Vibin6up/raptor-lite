"""The card gate's extra checks for bin/gate (P4-T3). Python 3 stdlib only.

`bin/gate <CARD> [--crate <c>]...` runs `cargo xtask gate card` for each named
crate (without `--crate`: the tools-only gate), then adds three checks:

  protected  existing files under `test-vectors/`, `AGENTS.md` and other cards'
             `.cards/*` change or get deleted only when the card's
             `.cards/<CARD>.owns` lists them. New files are fine: the
             owned-files step inside the cargo gate already requires every new
             file to match an owns line.
  api        any change to `crates/rl-core/src/api.rs`, or a `pub` item change
             in `crates/rl-primitives/src/`, prints the diff and fails unless
             the card's commit body has a `Contract change: <reason>` line.
  lane       reports the one word in `.cards/<CARD>.lane` (written by the
             card). A report only — it never fails the gate.

"Changed" means what xtask's owned-check sees (`changed_files` in
xtask/src/checks.rs): everything that differs from `merge-base(main, HEAD)`,
plus untracked files, with the repo-root `target/` build dir excluded.

The logic adapts Claude's report-only prototype (bench/gate.py, improvement
plan item 14): the commit discovery and the pub-item regex carry over from it;
the diff baseline moves from a single commit to the branch diff so the gate
works on a live branch, WIP commits and all.
"""

import argparse
import os
import re
import subprocess
import sys
from pathlib import Path

ENV = dict(os.environ, GIT_OPTIONAL_LOCKS="0")
API_CORE = "crates/rl-core/src/api.rs"
API_PRIM_PREFIX = "crates/rl-primitives/src/"
# A changed `pub` item (bench/gate.py API_LINE, minus the diff marker).
PUB_ITEM = re.compile(
    r"^\s*pub\s+(async\s+)?(fn|struct|enum|trait|type|const|static|mod|use)\b"
)
# The exemption line, with a non-empty reason after the colon.
CONTRACT_LINE = re.compile(r"^Contract change:\s*\S", re.M)
MAX_PROBLEMS_PER_STEP = 8


def read_text(path):
    try:
        return path.read_text()
    except OSError:
        return None


def git(root, *args):
    p = subprocess.run(
        ["git", "-C", str(root), *args],
        capture_output=True,
        text=True,
        errors="replace",
        env=ENV,
    )
    return p.returncode, p.stdout


def glob_match(pattern, path):
    """Port of the xtask glob (xtask/src/glob.rs): `/`-separated segments; a
    whole `**` segment matches any number of segments including zero; within a
    segment `*` is any run and `?` is one character."""
    pats = pattern.split("/")
    parts = path.split("/")

    def seg(pat, s):
        if not pat:
            return not s
        c = pat[0]
        if c == "*":
            return seg(pat[1:], s) or (bool(s) and seg(pat, s[1:]))
        if c == "?":
            return bool(s) and seg(pat[1:], s[1:])
        return bool(s) and c == s[0] and seg(pat[1:], s[1:])

    def rec(pi, fi):
        if pi == len(pats):
            return fi == len(parts)
        if pats[pi] == "**":
            for skip in range(len(parts) - fi + 1):
                if rec(pi + 1, fi + skip):
                    return True
            return False
        if fi == len(parts):
            return False
        return seg(pats[pi], parts[fi]) and rec(pi + 1, fi + 1)

    return rec(0, 0)


def base_commit(root):
    """The commit the branch diverged from `main` (xtask `merge_base`);
    `HEAD` when no merge base is available."""
    rc, out = git(root, "merge-base", "main", "HEAD")
    if rc == 0 and out.strip():
        return out.strip()
    return "HEAD"


def changed(root):
    """`[(status, path)]`: tracked changes vs the merge base (`--no-renames`)
    plus untracked files as `("A", path)`; the repo-root `target/` excluded."""
    rows = []
    _, out = git(root, "diff", "--name-status", "--no-renames", base_commit(root))
    for line in out.splitlines():
        parts = line.split("\t")
        if len(parts) < 2 or not parts[1]:
            continue
        p = parts[1].replace("\\", "/")
        if p.startswith("target/"):
            continue
        rows.append((parts[0][0], p))
    _, out = git(root, "ls-files", "--others", "--exclude-standard")
    for line in out.splitlines():
        p = line.strip().replace("\\", "/")
        if not p or p.startswith(("target/", ".git/")):
            continue
        rows.append(("A", p))
    return rows


def owns_lines(root, card):
    """The card's owns globs (.cards/<CARD>.owns), comments and blanks stripped."""
    text = read_text(Path(root) / ".cards" / f"{card}.owns")
    if text is None:
        return []
    return [
        ln.strip()
        for ln in text.splitlines()
        if ln.strip() and not ln.strip().startswith("#")
    ]


def is_protected(path, card):
    """`test-vectors/*`, `AGENTS.md`, and `.cards` files that are not this
    card's own."""
    if path == "AGENTS.md" or path.startswith("test-vectors/"):
        return True
    if path.startswith(".cards/"):
        name = path[len(".cards/"):]
        return bool(name) and not name.startswith(card + ".")
    return False


def protected_problems(root, card):
    """Existing protected files changed or deleted with no owns line naming
    them. New (untracked) files are skipped: the cargo gate's owned-files step
    already requires them to match an owns line (prototype: "New test files
    are fine")."""
    owns = owns_lines(root, card)
    probs = []
    for status, path in changed(root):
        if status not in ("M", "D"):
            continue
        if not is_protected(path, card):
            continue
        if any(glob_match(pat, path) for pat in owns):
            continue
        probs.append(f"{status} {path}")
    return probs


def card_commit_message(root, card):
    """The card's commit message (subject `[<CARD>] …`, newest first): the
    current branch, then every ref (bench/gate.py `commit_of`). Empty when no
    such commit exists yet. git's --grep is a regex, where `[P4-T3]` is a
    bracket expression (an invalid range for every hyphenated ID, and a
    one-character class for the rest; P4-T3-R F1), so git only pre-filters
    with the fixed string and the subject prefix is matched here."""
    subject = re.compile(r"\[" + re.escape(card) + r"\](\s|$)")
    for scope in ((), ("--all",)):
        rc, out = git(
            root, "log", "--format=%B%x00", "--fixed-strings", f"--grep=[{card}]", *scope
        )
        if rc != 0:
            continue
        for msg in out.split("\0"):
            msg = msg.lstrip("\n")
            if subject.match(msg):
                return msg
    return ""


def api_diff_lines(root, path):
    """Diff lines (marker kept) for one file: tracked files against the merge
    base via `git diff`; a file the branch added but did not commit is read
    from the work tree."""
    _, out = git(root, "diff", "--unified=0", base_commit(root), "--", path)
    lines = [
        ln
        for ln in out.splitlines()
        if ln[0] in "+-" and not ln.startswith(("+++", "---"))
    ]
    if lines:
        return lines
    text = read_text(Path(root) / path)
    if text is None:
        return []
    return text.splitlines()


def api_problems(root, card):
    """Changed lines of the frozen API surface, empty when the card's commit
    declares a contract change."""
    if CONTRACT_LINE.search(card_commit_message(root, card)):
        return []
    seen = []
    for _status, path in changed(root):
        if path != API_CORE and not path.startswith(API_PRIM_PREFIX):
            continue
        for line in api_diff_lines(root, path):
            if path != API_CORE and not PUB_ITEM.match(line.lstrip("-+")):
                continue
            trimmed = line.strip()[:90]
            if trimmed and trimmed not in seen:
                seen.append(trimmed)
    return seen


def lane(root, card):
    """The one word in .cards/<CARD>.lane (comments and blanks skipped), or
    None when the file is missing or empty."""
    text = read_text(Path(root) / ".cards" / f"{card}.lane")
    if text is None:
        return None
    for line in text.splitlines():
        s = line.strip()
        if s and not s.startswith("#"):
            return s.split()[0]
    return None


def run_card_gate(root, card, crate, runner=subprocess.run):
    """`cargo xtask gate card --card <card> [--crate c]`, streamed live."""
    cmd = ["cargo", "xtask", "gate", "card", "--card", card]
    if crate:
        cmd += ["--crate", crate]
    return runner(cmd, cwd=str(root)).returncode


def run(root, card, crates=(), runner=subprocess.run, out=None):
    """Run every step, one line each; 0 only when all pass."""
    say = out.write if out is not None else print
    ok = True
    for c in list(crates) or [None]:
        rc = run_card_gate(root, card, c, runner)
        say(f"check ({c or 'tools'}): {'ok' if rc == 0 else f'FAIL exit {rc}'}\n")
        ok = ok and rc == 0
    protected = protected_problems(root, card)
    say(
        "protected: "
        + ("ok" if not protected else "FAIL " + "; ".join(protected[:MAX_PROBLEMS_PER_STEP]))
        + "\n"
    )
    ok = ok and not protected
    api = api_problems(root, card)
    say(
        "api: "
        + ("ok" if not api else "FAIL " + "; ".join(api[:MAX_PROBLEMS_PER_STEP]))
        + "\n"
    )
    ok = ok and not api
    lane_word = lane(root, card)
    say(f"lane: {lane_word if lane_word else '(none)'}\n")
    say(f"GATE {'PASS' if ok else 'FAIL'} {card}\n")
    return 0 if ok else 1


def repo_root():
    """The worktree containing this file (tools/gate/gatecheck.py → <root>)."""
    candidate = Path(__file__).resolve().parents[2]
    rc, out = git(candidate, "rev-parse", "--show-toplevel")
    if rc == 0 and out.strip():
        return Path(out.strip())
    return candidate


def cli(argv=None):
    ap = argparse.ArgumentParser(
        prog="bin/gate",
        description=(
            "card gate: `cargo xtask gate card` per crate plus protected "
            "paths, the API diff and the lane report (docs/GATE.md)"
        ),
    )
    ap.add_argument("card", help="card id, e.g. P4-T3")
    ap.add_argument(
        "--crate",
        action="append",
        default=[],
        metavar="CRATE",
        help="gate this crate; repeatable; none means the tools-only gate",
    )
    a = ap.parse_args(argv)
    return run(repo_root(), a.card, a.crate)


if __name__ == "__main__":
    sys.exit(cli())
