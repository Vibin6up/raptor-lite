//! Appendix D upstream watchlist (`cargo xtask upstream-watch`, PLAN
//! §9.5 / Appendix D): diff Raptoreum Core `develop` against the pinned
//! `458a069` commit over the 22 consensus-relevant paths and flag any
//! change in the phase report ("Any change → the phase report flags it").
//!
//! Pure std: shells out to `git`. The upstream is mirrored once per cache
//! as a bare, blobless clone into
//! `${RAPTOR_LITE_CACHE:-$HOME/.cache/raptor-lite}/upstream-watch.git`,
//! then `develop` is fetched on every run with `GIT_TERMINAL_PROMPT=0`.
//! The mirror never touches `raptoreum-src/` or any other repo. Fail
//! closed: any git or network error, a missing pin, or an empty tip is an
//! `Err`. Unit tests use a temp `file://` upstream — no network.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The pinned Raptoreum Core develop commit (protocol 70220). Must equal
/// `COMMIT` in `tools/regtest/build-raptoreumd.sh` and `PINNED_COMMIT` in
/// `tools/regtest/rl_env.py` — a unit test pins that down.
pub(crate) const PIN: &str = "458a069327298fa10e4d5058369f935624e9ff6f";

/// The Raptoreum Core upstream (PLAN Appendix E).
const UPSTREAM_URL: &str = "https://github.com/Raptor3um/raptoreum.git";

/// The bare mirror's name under the cache dir.
const MIRROR_NAME: &str = "upstream-watch.git";

/// The 22 Appendix D pathspecs, verbatim — the upstream paths the
/// wallet's behaviour depends on. A unit test checks them against the
/// Appendix D section of `docs/PLAN.md`.
pub(crate) const WATCHLIST: &[&str] = &[
    "src/chainparams.cpp",
    "src/primitives/",
    "src/pow.cpp",
    "src/hash_selection.*",
    "src/hash.h",
    "src/cryptonote/",
    "src/crypto/sph_*",
    "src/evo/",
    "src/llmq/",
    "src/assets/",
    "src/future/",
    "src/consensus/tx_verify.cpp",
    "src/consensus/tx_check.cpp",
    "src/script/interpreter.cpp",
    "src/script/script.*",
    "src/bloom.cpp",
    "src/protocol.*",
    "src/version.h",
    "src/spork.*",
    "src/net_processing.cpp",
    "src/wallet/rpcdump.cpp",
    "src/hdchain.cpp",
];

/// `cargo xtask upstream-watch`: resolve the mirror location from
/// `RAPTOR_LITE_CACHE` / `HOME`, run the watch against [`PIN`], print the
/// verdict, and return the phase-report row (Ok on both PASS and FLAG —
/// the gate goes on; the report carries the FLAG).
pub fn run() -> Result<String, String> {
    let cache = match std::env::var_os("RAPTOR_LITE_CACHE") {
        Some(dir) => PathBuf::from(dir),
        None => std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".cache").join("raptor-lite"))
            .ok_or("upstream-watch: neither RAPTOR_LITE_CACHE nor HOME is set (fail closed)")?,
    };
    watch(UPSTREAM_URL, &cache, PIN)
}

/// The verdict text and report row for one pin-vs-tip diff (pure; unit
/// tested on fixed text).
pub(crate) struct Verdict {
    /// Everything to print: the PASS/FLAG line, indented diff and log
    /// lines on a FLAG, plus a WARN line when the pin is not an ancestor
    /// of the tip.
    pub block: String,
    /// The phase-report row — `PASS (...)` in both cases, with the FLAG
    /// annotated so the report flags it.
    pub row: String,
}

/// Build the verdict from fixed text: `diff` is the
/// `git diff --no-renames --name-status <pin> <tip> -- <watchlist>`
/// output, `log` the first 30 `git log --oneline <pin>..<tip> -- <watchlist>`
/// lines (only the commits that touched watched paths), `n_commits` the
/// `git rev-list --count` of the whole range.
pub(crate) fn verdict(
    pin: &str,
    tip: &str,
    n_commits: usize,
    is_ancestor: bool,
    diff: &str,
    log: &[&str],
) -> Verdict {
    let pin7 = &pin[..pin.len().min(7)];
    let tip12 = &tip[..tip.len().min(12)];
    let changed: Vec<&str> = diff
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let k = changed.len();
    let row = if k == 0 {
        format!("PASS (0 watched files changed since {pin7})")
    } else {
        format!("PASS (FLAG: {k} watched file(s) changed since {pin7})")
    };
    let mut block = if k == 0 {
        format!(
            "upstream-watch: PASS — develop @ {tip12} vs pinned {pin7}: \
             no watched file changed ({n_commits} commit(s) since)"
        )
    } else {
        let mut b = format!(
            "upstream-watch: FLAG — {k} watched file(s) changed on develop @ {tip12} since {pin7}"
        );
        for l in &changed {
            b.push_str("\n    ");
            b.push_str(l);
        }
        for l in log {
            b.push_str("\n    ");
            b.push_str(l);
        }
        b
    };
    if !is_ancestor {
        block.push_str(&format!(
            "\nupstream-watch: WARN — pin {pin7} is not an ancestor of develop @ {tip12}"
        ));
    }
    Verdict { block, row }
}

/// Watch the upstream: `url` and `cache` are parameters (the unit tests
/// point them at a temp `file://` upstream), so this never reads the env.
/// Clone-or-fetch the mirror, diff `develop`'s fetched tip against `pin`
/// over the Appendix D watchlist, print the verdict, and return the
/// report row. Any git error, missing pin, or empty tip fails closed.
pub(crate) fn watch(url: &str, cache: &Path, pin: &str) -> Result<String, String> {
    let (block, row) = observe(url, cache, pin)?;
    println!("{block}");
    Ok(row)
}

/// The git work behind [`watch`]: mirror (clone once, fetch every run),
/// then pin-vs-tip diff over the watchlist — the FLAG's log is scoped to
/// the same pathspecs. Returns the print block and the report row.
fn observe(url: &str, cache: &Path, pin: &str) -> Result<(String, String), String> {
    let mirror = cache.join(MIRROR_NAME);
    if !mirror.is_dir() {
        std::fs::create_dir_all(cache).map_err(|e| format!("upstream-watch: {cache:?}: {e}"))?;
        git_clone(url, &mirror)?;
    }
    let _ = git(&mirror, &["fetch", "origin", "develop"])?;
    let tip = git(&mirror, &["rev-parse", "FETCH_HEAD"])?
        .trim()
        .to_string();
    if tip.len() < 12 {
        return Err(format!(
            "upstream-watch: empty tip after fetch (`{tip}`) — fail closed"
        ));
    }
    let pin_ref = format!("{pin}^{{commit}}");
    git(&mirror, &["cat-file", "-e", &pin_ref]).map_err(|e| {
        format!(
            "upstream-watch: missing pin {} in the mirror — fail closed: {e}",
            &pin[..pin.len().min(7)]
        )
    })?;
    let is_ancestor = git_status_ok(&mirror, &["merge-base", "--is-ancestor", pin, &tip]);
    let range = format!("{pin}..{tip}");
    let count = git(&mirror, &["rev-list", "--count", &range])?
        .trim()
        .to_string();
    let n_commits: usize = count
        .parse()
        .map_err(|e| format!("upstream-watch: rev-list count `{count}`: {e}"))?;
    let mut diff_args: Vec<&str> = vec!["diff", "--no-renames", "--name-status", pin, &tip, "--"];
    diff_args.extend(WATCHLIST);
    let diff = git(&mirror, &diff_args)?;
    let mut log_args: Vec<&str> = vec!["log", "--oneline", &range, "--"];
    log_args.extend(WATCHLIST);
    let log = git(&mirror, &log_args)?;
    let log_lines: Vec<&str> = log.lines().take(30).collect();
    let v = verdict(pin, &tip, n_commits, is_ancestor, &diff, &log_lines);
    Ok((v.block, v.row))
}

/// `git -C <repo> <args>` with `GIT_TERMINAL_PROMPT=0`: stdout on success,
/// an error with stderr otherwise.
fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|e| format!("upstream-watch: git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "upstream-watch: git {} failed ({}): {}",
            args.join(" "),
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Like [`git`], but a non-zero exit is data, not an error (used for
/// `merge-base --is-ancestor`).
fn git_status_ok(repo: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .map(|st| st.success())
        .unwrap_or(false)
}

/// One-time mirror setup: `git clone --bare --filter=blob:none`.
fn git_clone(url: &str, mirror: &Path) -> Result<(), String> {
    let out = Command::new("git")
        .args(["clone", "--bare", "--filter=blob:none"])
        .arg(url)
        .arg(mirror)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|e| format!("upstream-watch: git clone: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "upstream-watch: git clone of {url} failed ({}): {}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)] // test helpers panic on failure
mod tests {
    use super::*;

    /// The pin must equal the regtest harness's pins — the watchlist
    /// diffs against what the wallet actually builds.
    #[test]
    fn pin_matches_the_regtest_pins() {
        let root = crate::paths::repo_root().unwrap();
        let sh = std::fs::read_to_string(root.join("tools/regtest/build-raptoreumd.sh")).unwrap();
        let commit = sh
            .lines()
            .find_map(|l| l.strip_prefix("COMMIT="))
            .expect("COMMIT= line in build-raptoreumd.sh");
        assert_eq!(commit.trim().split('"').nth(1).unwrap(), PIN);
        let py = std::fs::read_to_string(root.join("tools/regtest/rl_env.py")).unwrap();
        let pinned = py
            .lines()
            .find_map(|l| l.strip_prefix("PINNED_COMMIT"))
            .expect("PINNED_COMMIT line in rl_env.py");
        assert_eq!(pinned.split('"').nth(1).unwrap(), PIN);
    }

    /// The watchlist must be Appendix D's 22 entries, verbatim and in
    /// order, as written in docs/PLAN.md.
    #[test]
    fn watchlist_matches_plan_appendix_d() {
        let root = crate::paths::repo_root().unwrap();
        let plan = std::fs::read_to_string(root.join("docs/PLAN.md")).unwrap();
        let start = plan.find("## Appendix D").expect("Appendix D section");
        let section = plan[start..].split("\n## ").next().unwrap();
        let mut found: Vec<String> = Vec::new();
        let mut cur: Option<String> = None;
        for ch in section.chars() {
            if ch == '`' {
                if let Some(s) = cur.take()
                    && s.starts_with("src/")
                {
                    found.push(s);
                }
            } else {
                cur.get_or_insert_with(String::new).push(ch);
            }
        }
        let want: Vec<String> = WATCHLIST.iter().map(|s| s.to_string()).collect();
        assert_eq!(found, want);
    }

    /// Empty diff → the PASS line and the 0-file row.
    #[test]
    fn verdict_empty_diff_is_pass() {
        let tip = "abcdef1234567890abcdef1234567890";
        let v = verdict(PIN, tip, 5, true, "", &[]);
        assert_eq!(v.row, "PASS (0 watched files changed since 458a069)");
        assert_eq!(
            v.block,
            "upstream-watch: PASS — develop @ abcdef123456 vs pinned 458a069: \
             no watched file changed (5 commit(s) since)"
        );
    }

    /// Two changed files → FLAG with k=2, diff and log lines indented.
    #[test]
    fn verdict_two_changed_files_flag_k2() {
        let tip = "fedcba0987654321fedcba0987654321";
        let diff = "M\tsrc/pow.cpp\nA\tsrc/spork.h\n";
        let log = vec!["aa11bb2 some commit", "cc33dd another"];
        let v = verdict(PIN, tip, 2, true, diff, &log);
        assert_eq!(
            v.row,
            "PASS (FLAG: 2 watched file(s) changed since 458a069)"
        );
        assert!(v.block.starts_with(
            "upstream-watch: FLAG — 2 watched file(s) changed on develop @ fedcba098765 since 458a069"
        ));
        assert!(v.block.contains("\n    M\tsrc/pow.cpp"));
        assert!(v.block.contains("\n    A\tsrc/spork.h"));
        assert!(v.block.contains("\n    aa11bb2 some commit"));
        assert!(v.block.contains("\n    cc33dd another"));
    }

    /// A pin that is not an ancestor of the tip is reported (WARN line),
    /// and the row keeps its pass/flag shape.
    #[test]
    fn verdict_non_ancestor_pin_is_reported() {
        let tip = "abcdef1234567890abcdef1234567890";
        let v = verdict(PIN, tip, 3, false, "", &[]);
        assert_eq!(v.row, "PASS (0 watched files changed since 458a069)");
        assert!(v.block.contains(
            "upstream-watch: WARN — pin 458a069 is not an ancestor of develop @ abcdef123456"
        ));
    }

    /// A temp `file://` upstream with three commits (the base adds
    /// `src/pow.cpp` and `README`, then one commit changes each) and a
    /// temp cache: pin = base → FLAG listing only `src/pow.cpp`, with the
    /// log listing the `pow change` commit and not the `docs change` one;
    /// pin = tip → PASS (and the second run exercises the fetch path).
    #[test]
    fn temp_file_upstream_base_flags_pow_only_tip_passes() {
        let upstream = temp_dir("upstream");
        let cache = temp_dir("cache");
        struct Cleanup(Vec<PathBuf>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for d in &self.0 {
                    let _ = std::fs::remove_dir_all(d);
                }
            }
        }
        let _cleanup = Cleanup(vec![upstream.clone(), cache.clone()]);

        let out = Command::new("git")
            .args(["init", "-b", "develop"])
            .arg(&upstream)
            .output()
            .unwrap();
        assert!(out.status.success());
        let g = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&upstream)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        g(&["config", "user.email", "t@raptor.test"]);
        g(&["config", "user.name", "Upstream Test"]);
        write(&upstream.join("src/pow.cpp"), "pow v1\n");
        write(&upstream.join("README"), "raptoreum\n");
        g(&["add", "."]);
        g(&["commit", "-m", "base"]);
        let base = g(&["rev-parse", "HEAD"]).trim().to_string();
        write(&upstream.join("src/pow.cpp"), "pow v2\n");
        g(&["add", "."]);
        g(&["commit", "-m", "pow change"]);
        write(&upstream.join("README"), "raptoreum rtm\n");
        g(&["add", "."]);
        g(&["commit", "-m", "docs change"]);
        let tip = g(&["rev-parse", "HEAD"]).trim().to_string();

        let (block, row) =
            observe(&format!("file://{}", upstream.display()), &cache, &base).unwrap();
        assert_eq!(
            row,
            format!(
                "PASS (FLAG: 1 watched file(s) changed since {})",
                &base[..7]
            )
        );
        assert!(block.contains("M\tsrc/pow.cpp"));
        assert!(!block.contains("README")); // the README change is not watched
        assert!(block.contains("pow change")); // the FLAG log lists the watched-file commit
        assert!(!block.contains("docs change")); // ...and not the docs-only commit
        let (block, row) =
            observe(&format!("file://{}", upstream.display()), &cache, &tip).unwrap();
        assert_eq!(
            row,
            format!("PASS (0 watched files changed since {})", &tip[..7])
        );
        assert!(block.contains("no watched file changed (0 commit(s) since)"));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "rl-upstream-watch-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}
