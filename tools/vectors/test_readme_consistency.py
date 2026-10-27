#!/usr/bin/env python3
"""README <-> corpus consistency test (P0-07-R findings F1-F3).

Regression guard added by the P0-07-R review: every file name referenced in
backticks in the reviewed READMEs must resolve to a real file (in that README's
folder or at the repo root). Placeholder/pattern references like
`incremental_base<H>_tip.json` or `isdlock_<txid>.json` are matched as globs and
must have at least one match.

Scope: the three READMEs the P0-07-R review found stale (mnlistdiff, ghostrider,
clsig). Future vector cards may extend README_DIRS.

Run:  python3 tools/vectors/test_readme_consistency.py   (exit 1 on drift)
"""
import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent.parent
VECTORS = REPO / "test-vectors"

README_DIRS = ["mnlistdiff", "ghostrider", "clsig"]
EXTS = (".json", ".jsonl", ".py")
TOKEN_RE = re.compile(r"^[A-Za-z0-9_.*<>/-]+$")


def backticked_tokens(readme: Path):
    """Inline `tokens` outside fenced code blocks."""
    in_fence = False
    for line in readme.read_text(encoding="utf-8").splitlines():
        if line.lstrip().startswith("```"):
            in_fence = not in_fence
            continue
        if in_fence:
            continue
        yield from re.findall(r"`([^`\n]+)`", line)


def main() -> int:
    failures = []
    for d in README_DIRS:
        readme = VECTORS / d / "README.md"
        if not readme.is_file():
            failures.append("%s: README.md missing" % d)
            continue
        folder = VECTORS / d
        for tok in backticked_tokens(readme):
            tok = tok.strip()
            if not tok.endswith(EXTS) or not TOKEN_RE.match(tok):
                continue
            if "<" in tok:
                pattern = re.sub(r"<[^>]*>", "*", tok)
                hits = [p for base in (folder, REPO)
                        for p in base.glob(pattern) if p.is_file()]
                if not hits:
                    failures.append(
                        "%s: README pattern `%s` matches no file" % (d, tok))
            else:
                if not (folder / tok).is_file() and not (REPO / tok).is_file():
                    failures.append(
                        "%s: README references `%s` (not found in %s/ or repo root)"
                        % (d, tok, d))
    if failures:
        print("FAIL: %d README reference(s) do not resolve:" % len(failures))
        for f in failures:
            print("  - " + f)
        return 1
    print("PASS: README file references in %s all resolve" % ", ".join(README_DIRS))
    return 0


if __name__ == "__main__":
    sys.exit(main())
