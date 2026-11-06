"""Unit tests for the bin/gate checks (P4-T3).

Run from the repo root: `python3 -m unittest discover tools/gate`.
Every test builds a throwaway git repo in a temp dir — no network, no
workspace access.
"""
import io
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

import gatecheck


def sh(root, *args):
    p = subprocess.run(
        [str(a) for a in args], cwd=str(root), capture_output=True, text=True
    )
    if p.returncode != 0:
        raise AssertionError(f"{args} failed: {p.stderr}")
    return p.stdout


class FakeRunner:
    """Stands in for subprocess.run so the cargo step is recorded, not run."""

    def __init__(self, rc=0):
        self.rc = rc
        self.calls = []

    def __call__(self, cmd, cwd=None):
        self.calls.append((cmd, cwd))
        return type("P", (), {"returncode": self.rc})()


class RepoTest(unittest.TestCase):
    """A fake card repo: base commit on main, branch swarm/c1 for the card."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="gate-test-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.root = self.tmp / "repo"
        self.root.mkdir()
        sh(self.root, "git", "init", "-q", "-b", "main")
        sh(self.root, "git", "config", "user.email", "gate@example.test")
        sh(self.root, "git", "config", "user.name", "gate")
        (self.root / "AGENTS.md").write_text("rules\n")
        cards = self.root / ".cards"
        cards.mkdir()
        (cards / "C1.lane").write_text("# lane of C1\nopen\n")
        (cards / "C2.owns").write_text("crates/rl-core/src/lib.rs\n")
        vec = self.root / "test-vectors" / "sighash"
        vec.mkdir(parents=True)
        (vec / "v1.json").write_text("{}\n")
        core = self.root / "crates" / "rl-core" / "src"
        core.mkdir(parents=True)
        (core / "api.rs").write_text("pub fn one() {}\n")
        prim = self.root / "crates" / "rl-primitives" / "src"
        prim.mkdir(parents=True)
        (prim / "lib.rs").write_text("fn private_one() {}\n")
        sh(self.root, "git", "add", "-A")
        sh(self.root, "git", "commit", "-qm", "base")
        sh(self.root, "git", "checkout", "-qb", "swarm/c1")

    def write_owns(self, *lines):
        (self.root / ".cards" / "C1.owns").write_text("\n".join(lines) + "\n")

    def card_commit(self, subject, *bodies):
        sh(self.root, "git", "add", "-A")
        args = ["git", "commit", "-qm", subject]
        for b in bodies:
            args += ["-m", b]
        sh(self.root, *args)


class GlobTest(unittest.TestCase):
    """The matcher must agree with xtask's glob (xtask/src/glob.rs tests)."""

    def test_exact(self):
        self.assertTrue(gatecheck.glob_match("Cargo.toml", "Cargo.toml"))
        self.assertFalse(gatecheck.glob_match("Cargo.toml", "xtask/Cargo.toml"))

    def test_single_star_per_segment(self):
        self.assertTrue(
            gatecheck.glob_match("crates/*/Cargo.toml", "crates/rl-core/Cargo.toml")
        )
        self.assertFalse(
            gatecheck.glob_match("crates/*/Cargo.toml", "crates/rl-core/src/lib.rs")
        )

    def test_double_star_spans_segments(self):
        self.assertTrue(
            gatecheck.glob_match("docs/spec/**/*.md", "docs/spec/01-networks.md")
        )
        self.assertTrue(gatecheck.glob_match("crates/**", "crates/rl-gui/ui/app.slint"))
        self.assertFalse(gatecheck.glob_match("crates/**", "xtask/src/main.rs"))

    def test_question_mark(self):
        self.assertTrue(
            gatecheck.glob_match(
                "docs/adr/ADR-????-????????.md", "docs/adr/ADR-0001-layering.md"
            )
        )
        self.assertFalse(
            gatecheck.glob_match(
                "docs/adr/ADR-????-????????.md", "docs/adr/ADR-0001-layering-notes.md"
            )
        )

    def test_vector_card_style(self):
        # P3-H8 owns style: test-vectors/sighash/**
        self.assertTrue(
            gatecheck.glob_match("test-vectors/sighash/**", "test-vectors/sighash/v1.json")
        )
        self.assertTrue(
            gatecheck.glob_match(
                "test-vectors/sighash/**", "test-vectors/sighash/sub/deep.json"
            )
        )


class ProtectedTest(RepoTest):
    def test_modified_vector_without_own_fails(self):
        (self.root / "test-vectors" / "sighash" / "v1.json").write_text("{} // x\n")
        self.card_commit("[C1] touch vector")
        self.write_owns("tools/thing.sh")
        self.assertEqual(
            gatecheck.protected_problems(self.root, "C1"),
            ["M test-vectors/sighash/v1.json"],
        )

    def test_modified_vector_with_own_passes(self):
        (self.root / "test-vectors" / "sighash" / "v1.json").write_text("{} // x\n")
        self.card_commit("[C1] touch vector")
        self.write_owns("test-vectors/sighash/**")
        self.assertEqual(gatecheck.protected_problems(self.root, "C1"), [])

    def test_deleted_agents_md(self):
        (self.root / "AGENTS.md").unlink()
        self.card_commit("[C1] drop agents")
        self.write_owns("tools/thing.sh")
        self.assertEqual(gatecheck.protected_problems(self.root, "C1"), ["D AGENTS.md"])
        self.write_owns("AGENTS.md")
        self.assertEqual(gatecheck.protected_problems(self.root, "C1"), [])

    def test_other_cards_dot_cards(self):
        (self.root / ".cards" / "C2.owns").write_text("crates/rl-core/src/api.rs\n")
        (self.root / ".cards" / "C1.owns").write_text("x\n")
        self.card_commit("[C1] rewrite c2")
        # The card's own .cards files are never protected; C2's are.
        self.assertEqual(gatecheck.protected_problems(self.root, "C1"), ["M .cards/C2.owns"])

    def test_new_files_are_not_protected(self):
        (self.root / "test-vectors" / "fresh.json").write_text("{}\n")
        self.card_commit("[C1] add vector")
        self.write_owns("bin/gate")
        # A new vector file is the owned-files step's job, not the protected one.
        self.assertEqual(gatecheck.protected_problems(self.root, "C1"), [])

    def test_missing_owns_file_flags_everything(self):
        (self.root / "test-vectors" / "sighash" / "v1.json").write_text("{} // x\n")
        self.card_commit("[C1] touch vector")
        self.assertEqual(
            gatecheck.protected_problems(self.root, "C1"),
            ["M test-vectors/sighash/v1.json"],
        )


class ApiTest(RepoTest):
    def _touch_core(self):
        (self.root / "crates" / "rl-core" / "src" / "api.rs").write_text(
            "pub fn one() {}\npub fn two() {}\n"
        )

    def test_api_rs_change_without_contract_fails(self):
        self._touch_core()
        self.card_commit("[C1] extend api")
        self.assertEqual(gatecheck.api_problems(self.root, "C1"), ["+pub fn two() {}"])

    def test_api_rs_change_with_contract_passes(self):
        self._touch_core()
        self.card_commit("[C1] extend api", "Contract change: two() is the new surface")
        self.assertEqual(gatecheck.api_problems(self.root, "C1"), [])

    def test_hyphenated_card_contract_change_passes(self):
        # P4-T3-R F1: every real card ID has hyphens, and `^[P4-X9]` as a git
        # --grep regex is an invalid range (rc 128), so the exemption was dead.
        self._touch_core()
        self.card_commit("[P4-X9] extend api", "Contract change: two() is the new surface")
        self.assertEqual(gatecheck.api_problems(self.root, "P4-X9"), [])

    def test_hyphenated_card_without_contract_fails(self):
        self._touch_core()
        self.card_commit("[P4-X9] extend api")
        self.assertEqual(gatecheck.api_problems(self.root, "P4-X9"), ["+pub fn two() {}"])

    def test_another_commits_contract_line_does_not_exempt(self):
        # The old bracket grep `^[C1]` matched any line starting with C or 1,
        # so a later commit's "Contract change:" body line exempted the card.
        self._touch_core()
        self.card_commit("[C1] extend api")
        sh(self.root, "git", "commit", "-q", "--allow-empty", "-m", "zzz", "-m",
           "Contract change: not this card")
        self.assertEqual(gatecheck.api_problems(self.root, "C1"), ["+pub fn two() {}"])

    def test_a_longer_card_id_is_not_this_card(self):
        # `[C1-F1]` contains `[C1` but is another card: only `[C1] ` counts.
        self._touch_core()
        self.card_commit("[C1] extend api")
        sh(self.root, "git", "commit", "-q", "--allow-empty", "-m", "[C1-F1] fix", "-m",
           "Contract change: the fix card's own")
        self.assertEqual(gatecheck.api_problems(self.root, "C1"), ["+pub fn two() {}"])

    def test_empty_contract_reason_does_not_exempt(self):
        self._touch_core()
        self.card_commit("[C1] extend api", "Contract change:")
        self.assertEqual(gatecheck.api_problems(self.root, "C1"), ["+pub fn two() {}"])

    def test_api_removed_pub_item_counts(self):
        (self.root / "crates" / "rl-core" / "src" / "api.rs").write_text("")
        self.card_commit("[C1] remove api")
        self.assertEqual(gatecheck.api_problems(self.root, "C1"), ["-pub fn one() {}"])

    def test_primitives_private_change_ok(self):
        (self.root / "crates" / "rl-primitives" / "src" / "lib.rs").write_text(
            "fn private_one() {}\nfn private_two() {}\n"
        )
        self.card_commit("[C1] internal fn")
        self.assertEqual(gatecheck.api_problems(self.root, "C1"), [])

    def test_primitives_pub_change_fails(self):
        (self.root / "crates" / "rl-primitives" / "src" / "lib.rs").write_text(
            "fn private_one() {}\npub fn pub_two() {}\n"
        )
        self.card_commit("[C1] pub fn")
        self.assertEqual(gatecheck.api_problems(self.root, "C1"), ["+pub fn pub_two() {}"])

    def test_primitives_pub_change_with_contract_passes(self):
        (self.root / "crates" / "rl-primitives" / "src" / "lib.rs").write_text(
            "fn private_one() {}\npub fn pub_two() {}\n"
        )
        self.card_commit("[C1] pub fn", "Contract change: expose pub_two")
        self.assertEqual(gatecheck.api_problems(self.root, "C1"), [])

    def test_new_uncommitted_primitives_module_counts(self):
        (self.root / "crates" / "rl-primitives" / "src" / "mod2.rs").write_text(
            "pub fn fresh() {}\n"
        )
        # Not committed: the work-tree read path picks up the pub item.
        self.assertEqual(gatecheck.api_problems(self.root, "C1"), ["pub fn fresh() {}"])


class LaneTest(RepoTest):
    def test_lane_word(self):
        self.assertEqual(gatecheck.lane(self.root, "C1"), "open")

    def test_lane_missing(self):
        (self.root / ".cards" / "C1.lane").unlink()
        self.assertIsNone(gatecheck.lane(self.root, "C1"))

    def test_lane_skips_comments(self):
        (self.root / ".cards" / "C1.lane").write_text("# hi\n\ngated rest\n")
        self.assertEqual(gatecheck.lane(self.root, "C1"), "gated")


class RunTest(RepoTest):
    def _run(self, runner, crates=()):
        buf = io.StringIO()
        code = gatecheck.run(self.root, "C1", crates, runner, buf)
        return code, buf.getvalue()

    def test_clean_branch_passes(self):
        code, text = self._run(FakeRunner())
        self.assertEqual(code, 0)
        self.assertIn("check (tools): ok", text)
        self.assertIn("protected: ok", text)
        self.assertIn("api: ok", text)
        self.assertIn("lane: open", text)
        self.assertTrue(text.rstrip().endswith("GATE PASS C1"))

    def test_crate_flag_is_forwarded(self):
        runner = FakeRunner()
        code, text = self._run(runner, ["rl-core"])
        self.assertEqual(code, 0)
        self.assertIn("check (rl-core): ok", text)
        self.assertEqual(
            runner.calls[0][0], ["cargo", "xtask", "gate", "card", "--card", "C1", "--crate", "rl-core"]
        )

    def test_protected_failure_fails_the_gate(self):
        (self.root / "AGENTS.md").unlink()
        self.card_commit("[C1] drop agents")
        code, text = self._run(FakeRunner())
        self.assertEqual(code, 1)
        self.assertIn("FAIL D AGENTS.md", text)
        self.assertTrue(text.rstrip().endswith("GATE FAIL C1"))

    def test_api_failure_fails_the_gate(self):
        (self.root / "crates" / "rl-core" / "src" / "api.rs").write_text(
            "pub fn one() {}\npub fn two() {}\n"
        )
        self.card_commit("[C1] extend api")
        code, text = self._run(FakeRunner())
        self.assertEqual(code, 1)
        self.assertIn("FAIL +pub fn two() {}", text)
        self.assertTrue(text.rstrip().endswith("GATE FAIL C1"))

    def test_cargo_gate_failure_fails_the_gate(self):
        code, text = self._run(FakeRunner(rc=2))
        self.assertEqual(code, 1)
        self.assertIn("check (tools): FAIL exit 2", text)
        self.assertTrue(text.rstrip().endswith("GATE FAIL C1"))

    def test_lane_missing_is_not_a_failure(self):
        (self.root / ".cards" / "C1.lane").unlink()
        code, text = self._run(FakeRunner())
        self.assertEqual(code, 0)
        self.assertIn("lane: (none)", text)


if __name__ == "__main__":
    unittest.main()
