//! Gate checks: deps-check, unsafe-check, owned-check, ignore/todo drift,
//! vectors lock/check (PLAN §9.5–§9.6, §9.2).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::str::SplitWhitespace;

use crate::glob;
use crate::paths;
use crate::sha256;
use crate::toml;

const VECTORS_DIR: &str = "test-vectors";
const VECTORS_LOCK: &str = "test-vectors/LOCK.sha256";

/// The single path at which the P0-05 regtest harness writes its env file
/// whenever a cluster is up (`tools/regtest/rl_env.py:58`). It exists in any
/// worktree where a card runs a cluster, so `owned_check` must not fail a card
/// on a file it never wrote (P2-GATE-F; P2-GATE-F2 moved the exemption out of
/// `changed_files()` after GATE-F-R F1 — see `regtest_env_excluded`, where the
/// skip now lives).
const REGTEST_ENV_FILE: &str = "tools/regtest/regtest-env.json";

// ---------------------------------------------------------------------------
// changed files

pub fn repo_root_alias() -> Result<std::path::PathBuf, String> {
    paths::repo_root()
}

pub fn owns_patterns_pub(card: &str) -> Result<Vec<String>, String> {
    let root = paths::repo_root()?;
    owns_patterns(&root, card)
}

/// The commit the current branch diverged from `main`. Every "vs main"
/// baseline uses this instead of the main tip (P0-01-R F6): a branch that is
/// behind main must not be made to own main-only files (clean HEAD used to
/// fail `owned-check` on `docs/PROGRESS.md`). Falls back to `main` when there
/// is no usable merge base (keeps the old behavior for such repos).
pub fn merge_base(root: &Path) -> String {
    paths::git(root, &["merge-base", "main", "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "main".to_string())
}

/// Everything that differs from the merge base with `main`: tracked
/// modifications/deletions plus new untracked files (what the card has
/// actually produced) — INCLUDING files that match .gitignore, so secrets
/// (`*.env`, `*.pem`, `*.key`, `regtest-env.json`) cannot be created anywhere
/// outside the card's globs unseen (P0-01-R F5). Only the REPO-ROOT `target/`
/// build directory is excluded: the repo's `/target/` gitignore is root-
/// anchored, so a nested `…/src/target/` directory is NOT build output — it is
/// source space where a marker file could hide (P1-GATE-HARDEN R3:
/// `crates/<crate>/src/target/*.inc` + `include!` used to sail through a fully
/// green G0). A nested git repository in the changed set is an error: it
/// collapses to a single entry and hides every file inside it from all gate
/// checks (P1-GATE-HARDEN R4).
pub fn changed_files(root: &Path) -> Result<BTreeSet<String>, String> {
    let mut set = BTreeSet::new();
    let base = merge_base(root);
    let out = paths::git(root, &["diff", "--name-only", &base])?;
    for line in out.lines() {
        let l = line.trim();
        if !l.is_empty() {
            let l = l.replace('\\', "/");
            if is_root_build_dir(&l) {
                continue; // cargo build output
            }
            set.insert(l);
        }
    }
    // Tracked gitlinks (mode 160000) point at a nested repo: their content is
    // invisible to every check of this repo. Flag any that this branch
    // introduced or moved (P1-GATE-HARDEN R4).
    let index = paths::git(root, &["ls-files", "-s"])?;
    for line in index.lines() {
        if line.len() < 6 || &line[..6] != "160000" {
            continue; // not a gitlink
        }
        let Some(p) = line.split('\t').nth(1) else {
            continue;
        };
        let p = p.trim().replace('\\', "/");
        if !set.contains(&p) {
            continue; // pre-existing, not introduced/moved by this branch
        }
        return Err(format!(
            "tracked gitlink (nested repo pointer) at `{p}` — a nested repository is opaque to every gate check (P1-GATE-HARDEN R4); vendor the files directly instead"
        ));
    }
    // `--exclude-standard` alone hides gitignored files; `--ignored` alone
    // hides non-ignored ones — enumerate both. The second flag marks the
    // ignored listing: nested-repo detection applies to the non-ignored one
    // only, so declared tooling noise (gitignored `.worktrees/` etc.) stays
    // out like root `target/` does.
    let listings: [(&[&str], bool); 2] = [
        (&["ls-files", "--others", "--exclude-standard"], false),
        (
            &["ls-files", "--others", "--ignored", "--exclude-standard"],
            true,
        ),
    ];
    for (args, ignored) in listings {
        let out = paths::git(root, args)?;
        for line in out.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with(".git/") {
                continue;
            }
            let l = l.replace('\\', "/");
            if is_root_build_dir(&l) {
                continue; // build output (repo root only — see R3 above)
            }
            if !ignored {
                let p = root.join(&l);
                if p.is_dir() && p.join(".git").exists() {
                    return Err(format!(
                        "nested git repository at `{l}` — a nested repo collapses to a single changed-file entry and its contents are invisible to every gate check (P1-GATE-HARDEN R4); vendor the files directly instead of a nested .git"
                    ));
                }
            }
            set.insert(l);
        }
    }
    Ok(set)
}

/// True only for the repo-ROOT cargo build dir (`target/…`). A `target`
/// segment anywhere deeper is a normal directory name — scoping the exclusion
/// to any segment was the P1-GATE-HARDEN R3 bypass.
fn is_root_build_dir(rel: &str) -> bool {
    rel.split('/').next() == Some("target")
}

// ---------------------------------------------------------------------------
// workspace members

pub fn workspace_members() -> Result<Vec<String>, String> {
    let root = paths::repo_root()?;
    let text = read(&root.join("Cargo.toml"))?;
    let doc = toml::parse(&text).map_err(|e| format!("root Cargo.toml: {e}"))?;
    let ws = doc
        .get("workspace")
        .and_then(|v| v.as_tab())
        .ok_or("root Cargo.toml: missing [workspace] table".to_string())?;
    ws.get("members")
        .and_then(|v| v.as_str_arr())
        .ok_or("root Cargo.toml: missing workspace.members".to_string())
}

/// Crate name = last path segment of the member directory.
pub fn crate_name(member: &str) -> String {
    member.rsplit('/').next().unwrap_or(member).to_string()
}

fn read(p: &Path) -> Result<String, String> {
    std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))
}

// ---------------------------------------------------------------------------
// owned-check

/// The P2-GATE-F exemption, scoped to `owned_check` only (P2-GATE-F2, after
/// GATE-F-R F1): the P0-05 regtest harness writes its env file at
/// `REGTEST_ENV_FILE` in every worktree where a cluster is up
/// (`tools/regtest/rl_env.py:58`), so a card that runs a cluster must not
/// fail owned-check on a file it never wrote. The exemption moved OUT of
/// `changed_files()` because that set also feeds `ignore_diff` (the P0-01-R
/// F4 include!-smuggling drift scan) and the gate's owned_files — skipping
/// there hid the file from the drift scan too. Narrow on purpose: the entry
/// is skipped only when the path equals `REGTEST_ENV_FILE` AND git confirms
/// it is untracked AND ignored — one call settles both, since
/// `git ls-files --others --ignored --exclude-standard -- <path>` lists the
/// path only in that case (a force-added copy is tracked, an un-ignored copy
/// is not in the ignored listing; both stay violations, as does the same
/// name at any other path).
fn regtest_env_excluded(root: &Path, f: &str) -> bool {
    if f != REGTEST_ENV_FILE {
        return false;
    }
    let out = match paths::git(
        root,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--",
            REGTEST_ENV_FILE,
        ],
    ) {
        Ok(out) => out,
        // Fail closed: if git cannot answer, the file counts as a violation
        // rather than being exempted.
        Err(_) => return false,
    };
    out.lines().any(|l| l.trim() == REGTEST_ENV_FILE)
}

fn owns_patterns(root: &Path, card: &str) -> Result<Vec<String>, String> {
    let p = root.join(".cards").join(format!("{card}.owns"));
    let text = read(&p).map_err(|_| {
        format!(
            ".cards/{card}.owns not found — every card must declare its owned globs before its gate runs"
        )
    })?;
    let pats: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect();
    if pats.is_empty() {
        return Err(format!(".cards/{card}.owns lists no globs"));
    }
    Ok(pats)
}

/// Changed files ⊆ `.cards/<card>.owns` globs.
/// `.cards/<card>.owns` itself is exempt — it cannot list itself (chicken and
/// egg). The regtest harness's env file (`REGTEST_ENV_FILE`) is exempt too,
/// narrowly — see `regtest_env_excluded`. Every other file must match a
/// declared glob.
pub fn owned_check(card: &str) -> Result<(), String> {
    let root = paths::repo_root()?;
    let pats = owns_patterns(&root, card)?;
    let changed = changed_files(&root)?;
    let exempt = format!(".cards/{card}.owns");
    let mut violations = Vec::new();
    for f in &changed {
        if f == &exempt {
            continue;
        }
        if regtest_env_excluded(&root, f) {
            // P2-GATE-F (scoped here by P2-GATE-F2): the regtest harness's
            // own env file — see `regtest_env_excluded`.
            continue;
        }
        if !pats.iter().any(|p| glob::match_(p, f)) {
            violations.push(f.clone());
        }
    }
    if !violations.is_empty() {
        return Err(format!(
            "{} changed file(s) outside .cards/{card}.owns:\n  {}",
            violations.len(),
            violations.join("\n  ")
        ));
    }
    println!(
        "{} changed file(s), all within the card's globs",
        changed.len()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// ignore / todo drift

/// Count marker occurrences, tolerantly: the fragments must appear in order
/// with only whitespace between them (P1-GATE-HARDEN R1: marker spellings
/// padded with whitespace — a space between the attribute brackets and their
/// name, or between a macro name and its invocation — are valid Rust and an
/// exact-match count misses them). The match is left-to-right,
/// non-overlapping.
fn count_pattern(hay: &str, frags: &[&str]) -> usize {
    let mut count = 0;
    let mut from = 0usize;
    while let Some(off) = hay[from..].find(frags[0]) {
        let mut p = from + off + frags[0].len();
        let mut matched = true;
        for fr in &frags[1..] {
            let rest = &hay[p..];
            let ws = rest.len() - rest.trim_start().len();
            if rest[ws..].starts_with(fr) {
                p += ws + fr.len();
            } else {
                matched = false;
                break;
            }
        }
        if matched {
            count += 1;
            from = p;
        } else {
            from += off + 1;
        }
    }
    count
}

/// The markers `ignore_diff` counts, by name. P6-W24: an ignored test with
/// a reason is a marker too. The bare spelling ends in `]`, the reason
/// spelling in `=`, so the two never count the same attribute twice.
const DRIFT_MARKERS: [(&str, &[&str]); 4] = [
    ("ignore", &["#[", "ignore", "]"]),
    ("ignore =", &["#[", "ignore", "="]),
    ("todo", &["todo", "!", "("]),
    ("unimp", &["unimplemented", "!", "("]),
];

/// No NEW ignored tests / todo markers vs the merge base with `main`
/// (PLAN §9.5 G0). Counted in EVERY changed text file — not just `*.rs` —
/// so a card cannot smuggle markers into a compiled crate via `include!()`
/// of a non-.rs file it self-globs (P0-01-R F4). For card P0-06 only, NEW
/// `unimplemented!()` markers are allowed: that card is the single
/// authorized exception to the no-`unimplemented!()` rule (AGENTS.md
/// rule 2), every body is tracked in `docs/spec/P1-CHECKLIST.md`, and once
/// P0-06 merges to `main` the stubs are the baseline for all later diffs —
/// so no downstream card needs the exception. The ignore and todo markers
/// stay hard-banned for every card. Matching is whitespace-tolerant between
/// fragments (P1-GATE-HARDEN R1: a whitespace-padded marker spelling is
/// still a marker). Tokens are
/// assembled from split literals so this file never contains the raw
/// markers (it would trip its own check).
pub fn ignore_diff(root: &Path, card: Option<&str>) -> Result<(), String> {
    let tokens = DRIFT_MARKERS;
    let changed = changed_files(root)?;
    let base = merge_base(root);
    let mut bad = Vec::new();
    for f in &changed {
        // Non-UTF-8 (binary) files are skipped: their bytes cannot be
        // tokenized via include!(), so no marker can compile out of them.
        let Ok(cur) = std::fs::read_to_string(root.join(f)) else {
            continue; // deleted on disk or binary
        };
        let base_ref = format!("{base}:{f}");
        let b = paths::git(root, &["show", &base_ref]).unwrap_or_default();
        for (name, frags) in &tokens {
            if *name == "unimp" && card == Some("P0-06") {
                continue;
            }
            let c = count_pattern(&cur, frags);
            let bc = count_pattern(&b, frags);
            if c > bc {
                bad.push(format!("{f}: `{name}` marker added ({bc} → {c})"));
            }
        }
    }
    if !bad.is_empty() {
        return Err(format!(
            "ignore/todo drift vs main (PLAN §9.5):\n  {}",
            bad.join("\n  ")
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// deps-check

/// PLAN §4.3 layering: which workspace crate each crate may depend on.
/// `rl-wallet` never touches `rl-p2p`/`rl-spv`; `rl-cli`/`rl-gui` depend only
/// on `rl-core` (+ slint/clap externals); `rl-primitives` sits under everyone.
fn layering() -> BTreeMap<&'static str, &'static [&'static str]> {
    let mut m: BTreeMap<&'static str, &'static [&'static str]> = BTreeMap::new();
    m.insert("rl-primitives", &[]);
    m.insert("rl-ghostrider", &["rl-primitives"]);
    m.insert("rl-bls", &["rl-primitives"]);
    m.insert("rl-p2p", &["rl-primitives", "rl-ghostrider", "rl-bls"]);
    m.insert(
        "rl-spv",
        &["rl-primitives", "rl-ghostrider", "rl-bls", "rl-p2p"],
    );
    m.insert(
        "rl-electrum",
        &[
            "rl-primitives",
            "rl-ghostrider",
            "rl-bls",
            "rl-p2p",
            "rl-spv",
        ],
    );
    m.insert("rl-store", &["rl-primitives"]);
    m.insert("rl-wallet", &["rl-primitives", "rl-store"]);
    m.insert("rl-services", &["rl-primitives"]);
    m.insert(
        "rl-core",
        &[
            "rl-primitives",
            "rl-spv",
            "rl-wallet",
            "rl-electrum",
            "rl-services",
            "rl-store",
        ],
    );
    m.insert("rl-cli", &["rl-core"]);
    m.insert("rl-gui", &["rl-core"]);
    m.insert("xtask", &[]);
    m
}

fn dep_spec(v: &toml::Val) -> Result<(String, Vec<String>), String> {
    match v {
        toml::Val::Str(s) => Ok((s.clone(), Vec::new())),
        toml::Val::Tab(t) => {
            let ver = t
                .get("version")
                .and_then(|x| x.as_str())
                .ok_or("dependency inline table missing `version`")?
                .to_string();
            let feats = t
                .get("features")
                .and_then(|x| x.as_str_arr())
                .unwrap_or_default();
            Ok((ver, feats))
        }
        other => Err(format!("unsupported dependency form: {other:?}")),
    }
}

fn external_spec(
    crate_name: &str,
    v: &toml::Val,
    ws_deps: &BTreeMap<String, toml::Val>,
) -> Result<(String, Vec<String>, bool), String> {
    match v {
        toml::Val::Str(s) => Ok((s.clone(), Vec::new(), false)),
        toml::Val::Tab(t) => {
            let via_ws = t
                .get("workspace")
                .map(|x| matches!(x, toml::Val::Bool(true)))
                .unwrap_or(false);
            if via_ws {
                match ws_deps.get(crate_name) {
                    Some(wv) => {
                        let (ver, feats) = dep_spec(wv)?;
                        Ok((ver, feats, true))
                    }
                    None => Err(format!(
                        "{crate_name}: marked `workspace = true` but absent from [workspace.dependencies]"
                    )),
                }
            } else {
                let (ver, feats) = dep_spec(v)?;
                Ok((ver, feats, false))
            }
        }
        other => Err(format!("unsupported dependency form: {other:?}")),
    }
}

fn check_pin(
    dep: &str,
    ver: &str,
    feats: &[String],
    pin: &(String, Vec<String>),
) -> Result<(), String> {
    if ver != pin.0 {
        return Err(format!(
            "`{dep}` declared as version `{ver}` but deps-allowlist.toml pins `{}`",
            pin.0
        ));
    }
    for f in feats {
        if !pin.1.iter().any(|p| p == f) {
            return Err(format!(
                "`{dep}` requests feature `{f}` which is not in the allowlist (allowed: {:?})",
                pin.1
            ));
        }
    }
    Ok(())
}

/// Dependency allowlist + layering (PLAN §4.4, §4.3):
///  1. every external direct dep of every member is allowlisted with an
///     exactly matching version string and a feature subset,
///  2. `[workspace.dependencies]` never drifts from the allowlist,
///  3. inter-crate deps follow the §4.3 layering.
pub fn deps_check() -> Result<(), String> {
    let root = paths::repo_root()?;
    let root_doc = toml::parse(&read(&root.join("Cargo.toml"))?)
        .map_err(|e| format!("root Cargo.toml: {e}"))?;
    let ws = root_doc
        .get("workspace")
        .and_then(|v| v.as_tab())
        .ok_or("root Cargo.toml: missing [workspace] table".to_string())?;
    let members = ws
        .get("members")
        .and_then(|v| v.as_str_arr())
        .ok_or("root Cargo.toml: missing workspace.members".to_string())?;
    let member_names: BTreeSet<String> = members.iter().map(|m| crate_name(m)).collect();
    let ws_deps = ws
        .get("dependencies")
        .and_then(|v| v.as_tab())
        .cloned()
        .unwrap_or_default();

    let allow_doc = toml::parse(&read(&root.join("deps-allowlist.toml"))?)
        .map_err(|e| format!("deps-allowlist.toml: {e}"))?;
    let allow = allow_doc
        .get("allow")
        .and_then(|v| v.as_tab())
        .cloned()
        .unwrap_or_default();
    if allow.is_empty() {
        return Err("deps-allowlist.toml: empty [allow] table".into());
    }
    let mut allow_pins: BTreeMap<&str, (String, Vec<String>)> = BTreeMap::new();
    for (name, v) in &allow {
        let t = v
            .as_tab()
            .ok_or_else(|| format!("allowlist entry `{name}` must be an inline table"))?;
        let ver = t
            .get("version")
            .and_then(|x| x.as_str())
            .ok_or_else(|| format!("allowlist entry `{name}` missing version"))?
            .to_string();
        let feats = t
            .get("features")
            .and_then(|x| x.as_str_arr())
            .unwrap_or_default();
        allow_pins.insert(name, (ver, feats));
    }

    // 1. [workspace.dependencies] must mirror the allowlist exactly.
    for (name, v) in &ws_deps {
        let pin = allow_pins.get(name.as_str()).ok_or_else(|| {
            format!("workspace.dependencies: `{name}` is not in deps-allowlist.toml")
        })?;
        let (ver, feats) = dep_spec(v)?;
        check_pin(name, &ver, &feats, pin)?;
    }

    // 2. Every member's direct dependencies — root sections AND the
    //    target-scoped `[target.'cfg(...)'.<section>]` tables, which used to
    //    hide unpinned/unlisted deps past both deps-check and cargo-deny
    //    (P0-01-R F2).
    let layers = layering();
    let sections = ["dependencies", "dev-dependencies", "build-dependencies"];
    for m in &members {
        let name = crate_name(m);
        let doc = toml::parse(&read(&root.join(m).join("Cargo.toml"))?)
            .map_err(|e| format!("{m}: {e}"))?;
        let mut dep_tables: Vec<&BTreeMap<String, toml::Val>> = Vec::new();
        for section in sections {
            if let Some(deps) = doc.get(section).and_then(|v| v.as_tab()) {
                dep_tables.push(deps);
            }
        }
        if let Some(target) = doc.get("target").and_then(|v| v.as_tab()) {
            for cfg_tab in target.values() {
                let Some(cfg_tab) = cfg_tab.as_tab() else {
                    continue;
                };
                for section in sections {
                    if let Some(deps) = cfg_tab.get(section).and_then(|v| v.as_tab()) {
                        dep_tables.push(deps);
                    }
                }
            }
        }
        for deps in dep_tables {
            for (dep, v) in deps {
                if dep == &name {
                    return Err(format!("{m}: depends on itself"));
                }
                if member_names.contains(dep) {
                    let allowed = layers.get(name.as_str()).copied().unwrap_or(&[]);
                    if !allowed.iter().any(|a| a == dep) {
                        return Err(format!(
                            "{m}: `{name}` may not depend on `{dep}` (PLAN §4.3 layering)"
                        ));
                    }
                    continue;
                }
                let (ver, feats, _via_ws) = external_spec(dep, v, &ws_deps)?;
                let pin = allow_pins.get(dep.as_str()).ok_or_else(|| {
                    format!(
                        "{m}: dependency `{dep}` is not in deps-allowlist.toml — add it in a card that edits this file"
                    )
                })?;
                check_pin(dep, &ver, &feats, pin)?;
            }
        }
    }
    println!(
        "{} members checked against {} allowlist entries",
        members.len(),
        allow_pins.len()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// unsafe-check

fn collect_rs(dir: &Path, out: &mut BTreeSet<std::path::PathBuf>) -> Result<(), String> {
    for e in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        let p = e.path();
        let ft = e.file_type().map_err(|e| e.to_string())?;
        if ft.is_dir() {
            collect_rs(&p, out)?;
        } else if p.extension().map(|x| x == "rs").unwrap_or(false) {
            out.insert(p);
        }
    }
    Ok(())
}

/// Every compilation-target path a manifest declares EXPLICITLY: `[lib]
/// path`, `[[bin]] path`, `[[example]] path`, `[[bench]] path`, `[[test]]
/// path` and `[package] build`. Targets at their default locations need no
/// declaration — the hardcoded roots cover them (P1-GATE-HARDEN R2b: a
/// custom-path target such as `[[bin]] path = "elsewhere/hacker.rs"` used to
/// escape the scan entirely; it was masked while the parser rejected
/// `[[...]]` headers, so this fix lands with that one, R2a).
fn declared_target_paths(doc: &toml::Doc) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    if let Some(p) = doc
        .get("lib")
        .and_then(|v| v.as_tab())
        .and_then(|t| t.get("path"))
        .and_then(|v| v.as_str())
    {
        out.push(p.to_string());
    }
    for aot in ["bin", "example", "bench", "test"] {
        if let Some(arr) = doc.get(aot).and_then(|v| v.as_arr()) {
            for e in arr {
                if let Some(p) = e
                    .as_tab()
                    .and_then(|t| t.get("path"))
                    .and_then(|v| v.as_str())
                {
                    out.push(p.to_string());
                }
            }
        }
    }
    // `[package] build` is the ONE manifest target field Cargo accepts in
    // array form (`build = ["a.rs", "b.rs"]`); `lib.path` and every
    // `bin/example/bench/test[].path` are string-only per Cargo. Accept string
    // OR array-of-strings and fail closed on a non-string element
    // (P1-GATE-HARDEN F1): reading a `Val::Arr` via `as_str()` yielded nothing,
    // so a custom-path build script was silently skipped — exactly the
    // manifest-declared-target class the R2b fix exists to cover.
    if let Some(b) = doc
        .get("package")
        .and_then(|v| v.as_tab())
        .and_then(|t| t.get("build"))
    {
        match b {
            toml::Val::Str(s) => out.push(s.clone()),
            toml::Val::Arr(elems) => {
                for el in elems {
                    let s = el
                        .as_str()
                        .ok_or_else(|| {
                            format!(
                                "[package] build: array element `{el:?}` is not a string — fail closed"
                            )
                        })?
                        .to_string();
                    out.push(s);
                }
            }
            other => {
                return Err(format!(
                    "[package] build is neither a string nor an array of strings (`{other:?}`) — fail closed"
                ));
            }
        }
    }
    Ok(out)
}

/// rl-gui's lib.rs and the one attribute line it may carry instead of
/// `forbid` (PLAN §9.6; the owner, 11-09, S0b): Slint's generated code opts out
/// for its own glue, which `forbid` refuses (E0453).
const RL_GUI_LIB: &str = "crates/rl-gui/src/lib.rs";
const RL_GUI_DENY: &str = "#![deny(unsafe_code)]";
/// What rl-gui's build.rs may not do (comments stripped, spaces removed):
/// touch files, run programs, read the environment, or splice code. It may
/// only call `slint_build`.
const RL_GUI_BUILD_BANNED: &[&str] = &[
    "std::fs",
    "fs::",
    "File::",
    "OpenOptions",
    "write!",
    "writeln!",
    ".write",
    "Command",
    "std::process",
    "include!",
    "include_str!",
    "include_bytes!",
    "env!",
    "env::",
    "OUT_DIR",
    "concat!",
];

/// PLAN §9.6's one exception (the owner, 11-22, P6-BRAND): for a Windows target,
/// rl-gui's build.rs embeds packaging/windows/raptor-lite.ico with mingw
/// windres. The banned tokens are allowed only between the two marker lines,
/// and only when the code there is exactly this block (comments and
/// whitespace aside): a second block, a changed line inside it, or a banned
/// token anywhere else still fails.
const RL_GUI_ICON_BEGIN: &str = "// BEGIN windows-icon (PLAN §9.6 exception";
const RL_GUI_ICON_END: &str = "// END windows-icon";
const RL_GUI_ICON_BLOCK: &str = r#"
fn windows_icon() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }
    let ico = std::fs::canonicalize("../../packaging/windows/raptor-lite.ico")?;
    println!("cargo:rerun-if-changed={}", ico.display());
    println!("cargo:rerun-if-env-changed=WINDRES");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR")?);
    let rc = out.join("raptor-lite-icon.rc");
    let obj = out.join("raptor-lite-icon.o");
    let major = std::env::var("CARGO_PKG_VERSION_MAJOR")?;
    let minor = std::env::var("CARGO_PKG_VERSION_MINOR")?;
    let patch = std::env::var("CARGO_PKG_VERSION_PATCH")?;
    let version = std::env::var("CARGO_PKG_VERSION")?;
    let publisher = std::env::var("CARGO_PKG_AUTHORS")?;
    std::fs::write(
        &rc,
        format!(
            "1 ICON \"{}\"\n\
             1 VERSIONINFO\n\
             FILEVERSION {major},{minor},{patch},0\n\
             PRODUCTVERSION {major},{minor},{patch},0\n\
             BEGIN\n\
             BLOCK \"StringFileInfo\"\n\
             BEGIN\n\
             BLOCK \"040904E4\"\n\
             BEGIN\n\
             VALUE \"CompanyName\", \"{publisher}\"\n\
             VALUE \"FileVersion\", \"{version}\"\n\
             VALUE \"LegalCopyright\", \"Copyright (C) 2026 {publisher}\"\n\
             VALUE \"ProductName\", \"Raptor Lite\"\n\
             VALUE \"ProductVersion\", \"{version}\"\n\
             END\n\
             END\n\
             BLOCK \"VarFileInfo\"\n\
             BEGIN\n\
             VALUE \"Translation\", 0x409, 1252\n\
             END\n\
             END\n",
            ico.display()
        ),
    )?;
    let windres =
        std::env::var("WINDRES").unwrap_or_else(|_| "x86_64-w64-mingw32-windres".to_string());
    let status = std::process::Command::new(&windres)
        .arg("--input")
        .arg(&rc)
        .arg("--output-format=coff")
        .arg("--output")
        .arg(&obj)
        .status();
    match status {
        Ok(s) if s.success() => println!("cargo:rustc-link-arg-bins={}", obj.display()),
        Ok(s) => {
            println!("cargo:warning={windres} failed ({s}): no icon or version info in the exe")
        }
        Err(e) => {
            println!(
                "cargo:warning={windres} did not run ({e}): no icon or version info in the exe"
            )
        }
    }
    Ok(())
}
"#;

/// The code of `text` with comments and all whitespace gone (line breaks
/// too), so rustfmt's wrapping never changes the comparison.
fn rl_gui_code_only(text: &str) -> String {
    text.lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// The 0-based line range (markers included) of build.rs's Windows icon
/// block when it is exactly `RL_GUI_ICON_BLOCK`; `Ok(None)` when there is no
/// block; a violation message when the block is malformed or differs.
fn rl_gui_icon_block(lines: &[&str]) -> Result<Option<(usize, usize)>, String> {
    let begins: Vec<usize> = (0..lines.len())
        .filter(|&i| lines[i].trim_start().starts_with(RL_GUI_ICON_BEGIN))
        .collect();
    let Some(&begin) = begins.first() else {
        return Ok(None);
    };
    if begins.len() > 1 {
        return Err(format!(
            "crates/rl-gui/build.rs:{}: a second Windows icon block (PLAN §9.6 allows one)",
            begins[1] + 1
        ));
    }
    let end = (begin + 1..lines.len())
        .find(|&i| lines[i].trim() == RL_GUI_ICON_END)
        .ok_or_else(|| {
            format!(
                "crates/rl-gui/build.rs:{}: the Windows icon block has no `{RL_GUI_ICON_END}` line",
                begin + 1
            )
        })?;
    if rl_gui_code_only(&lines[begin + 1..end].join("\n")) != rl_gui_code_only(RL_GUI_ICON_BLOCK) {
        return Err(format!(
            "crates/rl-gui/build.rs:{}: the Windows icon block differs from the one PLAN §9.6 \
             allows (xtask checks.rs RL_GUI_ICON_BLOCK)",
            begin + 1
        ));
    }
    Ok(Some((begin, end)))
}

/// The rules that come with rl-gui's `deny` attribute (S0b): its build.rs
/// calls `slint_build::compile` and does nothing else on the side (but the
/// exact Windows icon block, `RL_GUI_ICON_BLOCK`), and no hand-written rl-gui
/// file pulls code in with `include!()` (Slint's own `include_modules!()` is
/// the one way generated code enters the crate). Returns one message per
/// violation.
pub(crate) fn rl_gui_violations(build_rs: Option<&str>, files: &[(String, String)]) -> Vec<String> {
    let code = |l: &str| -> String { l.split("//").next().unwrap_or("").replace(' ', "") };
    let mut out = Vec::new();
    if let Some(b) = build_rs {
        let lines: Vec<&str> = b.lines().collect();
        let body: Vec<String> = lines.iter().map(|l| code(l)).collect();
        if !body.iter().any(|l| l.contains("slint_build::compile")) {
            out.push(
                "crates/rl-gui/build.rs: must call slint_build::compile (PLAN §9.6, S0b)"
                    .to_string(),
            );
        }
        let icon = match rl_gui_icon_block(&lines) {
            Ok(range) => range,
            Err(e) => {
                out.push(e);
                None
            }
        };
        for (i, l) in body.iter().enumerate() {
            if icon.is_some_and(|(begin, end)| (begin..=end).contains(&i)) {
                continue;
            }
            for t in RL_GUI_BUILD_BANNED {
                if l.contains(t) {
                    out.push(format!(
                        "crates/rl-gui/build.rs:{}: `{t}` is not allowed: build.rs may only call slint_build \
                         (PLAN §9.6, S0b)",
                        i + 1
                    ));
                }
            }
        }
    }
    for (rel, text) in files {
        for (i, l) in text.lines().enumerate() {
            if code(l).contains("include!(") {
                out.push(format!(
                    "{rel}:{}: include!() is not allowed in rl-gui (PLAN §9.6, S0b)",
                    i + 1
                ));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// P6-W6c — the rl-gui click-rule (Fable 030 patterns 1–2)
//
// UI tests must drive the UI through elements. The G0 step for `--crate
// rl-gui` scans every `crates/rl-gui/tests/**/*.rs` and fails on two
// bypasses:
//
//   1. A direct callback call — `invoke_<x>(` — is allowed only if some test
//      in the tree reaches callback `<x>` through an element: a
//      `find_by_accessible_label` / `find_by_element_id` lookup plus a click,
//      key or accessible action in the same file. The label correlates by
//      name — the "Save" button fires `save-clicked`, so the trailing verb of
//      the callback is dropped before comparing. (Name collisions across
//      components count as coverage; the allowlist remains the escape valve.)
//   2. `vm.navigate(` and direct writes to Slint globals — a `set_*` on a
//      handle obtained from `global::<…>()`, bound or inline — are allowed
//      only inside the helper modules named in the allowlist.
//
// Today's violations are frozen in `xtask/rl-gui-click-rule.allowlist`, each
// entry naming the card that removes it: the gate passes now and any NEW
// violation fails. A listed entry whose violation is already gone prints a
// warning (so the list does not rot) but does not fail the gate.

/// What the click-rule scans: the rl-gui test tree.
const RL_GUI_TESTS_DIR: &str = "crates/rl-gui/tests";
/// The frozen allowlist (P6-W6c).
const RL_GUI_CLICK_ALLOWLIST: &str = "xtask/rl-gui-click-rule.allowlist";

/// The element paths a test may take to reach a callback through the UI:
/// a click, a key, an accessible action.
const CLICK_RULE_INTERACTIONS: &[&str] = &[
    "mock_single_click",
    "WindowEvent::KeyPressed",
    "set_accessible_value",
];

/// The element lookups an interaction can be aimed at (accessible label or
/// element id).
const CLICK_RULE_LOOKUPS: &[&str] = &["find_by_accessible_label", "find_by_element_id"];

/// Trailing verb tokens that separate a callback name from the label of the
/// element that fires it (`save-clicked` ← "Save", `next-pressed` ← "Next").
const CLICK_RULE_VERBS: &[&str] = &[
    "accepted",
    "changed",
    "clicked",
    "closed",
    "declined",
    "edited",
    "fired",
    "opened",
    "pressed",
    "requested",
    "selected",
    "submitted",
    "toggled",
];

/// One side of the click-rule allowlist.
#[derive(Default, Debug)]
pub(crate) struct ClickRuleAllow {
    /// `(file, fn, callback)`: direct-call sites the list still allows.
    pub invoke: HashSet<(String, String, String)>,
    /// File: a helper module allowed to call `vm.navigate` / write globals.
    pub modules: BTreeSet<String>,
}

/// Parse the allowlist. Blank lines and `#` comments are skipped; every
/// other line must be one of
///
/// ```text
/// invoke <file> <fn> <callback> removed-by <card>
/// module <file> removed-by <card>
/// ```
pub(crate) fn parse_click_rule_allowlist(text: &str) -> Result<ClickRuleAllow, String> {
    let mut allow = ClickRuleAllow::default();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let kind = parts.next().unwrap_or_default();
        match kind {
            "invoke" => {
                let file = next_allow_field(&mut parts, i, "a file")?;
                let fn_name = next_allow_field(&mut parts, i, "a function name")?;
                let callback = next_allow_field(&mut parts, i, "a callback name")?;
                removed_by(&mut parts, i)?;
                allow.invoke.insert((file, fn_name, callback));
            }
            "module" => {
                let file = next_allow_field(&mut parts, i, "a file")?;
                removed_by(&mut parts, i)?;
                allow.modules.insert(file);
            }
            other => {
                return Err(allow_error(
                    i,
                    format!("unknown entry kind `{other}` (expect `invoke` or `module`)"),
                ));
            }
        }
    }
    Ok(allow)
}

fn next_allow_field(
    parts: &mut SplitWhitespace<'_>,
    line: usize,
    what: &str,
) -> Result<String, String> {
    parts
        .next()
        .map(str::to_string)
        .ok_or_else(|| allow_error(line, format!("entry needs {what}")))
}

/// The `removed-by <card>` tail every entry carries.
fn removed_by(parts: &mut SplitWhitespace<'_>, line: usize) -> Result<(), String> {
    if parts.next() != Some("removed-by") {
        return Err(allow_error(
            line,
            "entry must name its removal card (`removed-by <card>`)",
        ));
    }
    parts
        .next()
        .map(|_| ())
        .ok_or_else(|| allow_error(line, "`removed-by` needs a card id"))
}

fn allow_error(line: usize, msg: impl Into<String>) -> String {
    format!("{RL_GUI_CLICK_ALLOWLIST}:{}: {}", line + 1, msg.into())
}

/// Scan `(rel path, text)` pairs against the allowlist. Pure over the given
/// files so the unit tests do not need a repo. Returns (violations, stale
/// allowlist entries): only the first side fails the gate.
pub(crate) fn click_rule_scan(
    tests: &[(String, String)],
    allow: &ClickRuleAllow,
) -> (Vec<String>, Vec<String>) {
    let mut out = Vec::new();

    // Per file: the element labels looked up and whether an element
    // interaction is present (rule-1 coverage evidence), plus every
    // callback name invoked anywhere.
    let mut files: Vec<(String, Vec<String>, bool)> = Vec::new();
    let mut callbacks: BTreeSet<String> = BTreeSet::new();
    for (rel, text) in tests {
        let body = strip_comments(text);
        let mut labels = Vec::new();
        for marker in CLICK_RULE_LOOKUPS {
            labels.extend(lookup_strings(&body, marker));
        }
        let has_interaction = CLICK_RULE_INTERACTIONS
            .iter()
            .any(|m| body.lines().any(|l| l.contains(m)));
        for line in body.lines() {
            for cb in invoke_names(line) {
                callbacks.insert(cb);
            }
        }
        files.push((rel.clone(), labels, has_interaction));
    }

    // Rule 1: a callback is covered when some file that interacts with an
    // element looks one up whose label correlates with the callback name.
    let covered: HashSet<String> = callbacks
        .iter()
        .filter(|cb| {
            files.iter().any(|(_rel, labels, has)| {
                *has && labels.iter().any(|l| click_rule_correlates(l, cb))
            })
        })
        .cloned()
        .collect();

    let mut seen_allow_entries: HashSet<(String, String, String)> = HashSet::new();
    for (rel, text) in tests {
        let body = strip_comments(text);
        let mut cur_fn = "<top>".to_string();
        for line in body.lines() {
            if let Some(name) = fn_name_of(line) {
                cur_fn = name;
            }
            for cb in invoke_names(line) {
                if covered.contains(&cb) {
                    continue;
                }
                let key = (rel.clone(), cur_fn.clone(), cb.clone());
                seen_allow_entries.insert(key.clone());
                if !allow.invoke.contains(&key) {
                    out.push(format!(
                        "{rel}: fn {cur_fn}: `invoke_{cb}(` is not reached through an element by any test (click-rule 1) — click the element, or list the site with its removal card"
                    ));
                }
            }
        }
    }

    // Rule 2: vm.navigate and direct global writes, only in allowlisted
    // helper modules.
    let mut suppressed_modules: BTreeSet<String> = BTreeSet::new();
    for (rel, text) in tests {
        let body = strip_comments(text);
        let mut bindings: HashSet<String> = HashSet::new();
        let mut nav_lines: Vec<usize> = Vec::new();
        let mut write_lines: Vec<usize> = Vec::new();
        for (i, line) in body.lines().enumerate() {
            if fn_name_of(line).is_some() {
                bindings.clear();
            }
            if let Some(ident) = global_binding(line) {
                bindings.insert(ident);
            }
            if line.contains(".navigate(") {
                nav_lines.push(i);
            }
            if inline_global_write(line) || bindings.iter().any(|b| receiver_set_call(line, b)) {
                write_lines.push(i);
            }
        }
        if nav_lines.is_empty() && write_lines.is_empty() {
            continue;
        }
        if allow.modules.contains(rel) {
            suppressed_modules.insert(rel.clone());
            continue;
        }
        for i in nav_lines {
            out.push(format!(
                "{rel}:{}: `vm.navigate` outside an allowlisted helper module (click-rule 2)",
                i + 1
            ));
        }
        for i in write_lines {
            out.push(format!(
                "{rel}:{}: direct write to a Slint global outside an allowlisted helper module (click-rule 2)",
                i + 1
            ));
        }
    }

    // Stale entries: listed, but the violation is gone.
    let mut stale = Vec::new();
    for (file, fn_name, cb) in &allow.invoke {
        if !seen_allow_entries.contains(&(file.clone(), fn_name.clone(), cb.clone())) {
            stale.push(format!(
                "{file}: fn {fn_name}: `invoke_{cb}(` no longer a violation"
            ));
        }
    }
    for m in &allow.modules {
        if !suppressed_modules.contains(m) {
            stale.push(format!("{m}: no click-rule 2 violation to suppress"));
        }
    }
    (out, stale)
}

/// G0 step (P6-W6c): scan the rl-gui test tree against the click-rule and
/// fail on every violation the allowlist does not carry.
/// P6-V34 (finding 063): the UI tree the auto-lock rule scans.
const RL_GUI_UI_DIR: &str = "crates/rl-gui/ui";
/// The idle-signal call the rule polices.
const AUTOLOCK_CALL: &str = "AutoLock.activity(";
/// The Slint handlers that only real user input fires: keys, pointer and
/// wheel events, the user's edits (TextInput `edited` fires for typing and
/// paste, never for a binding write; the accessible set-value action is the
/// headless stand-in for the same edit), and a scroll area's `flicked` /
/// `scrolled` (a wheel or drag by the user, never a programmatic viewport
/// write).
const AUTOLOCK_INPUT_HANDLERS: &[&str] = &[
    "capture-key-pressed",
    "key-pressed",
    "pointer-event",
    "scroll-event",
    "clicked",
    "edited",
    "accessible-action-set-value",
    "flicked",
    "scrolled",
];

/// P6-V34 (finding 063): `AutoLock.activity()` appears only in input
/// handlers — never in a `changed <property>` block (those also fire on app
/// writes: Send all's amount after a balance flush kept the wallet unlocked)
/// and never in any other callback (a Timer's `triggered`, a VM-driven
/// callback).
///
/// P6-V34b: and every scroll area of the app (a Flickable, ScrollView or
/// ListView outside the `cookbook` examples) reports the user's scrolling:
/// its own `flicked` / `scrolled` handler calls `AutoLock.activity()`, so a
/// new scroll area without the hook fails here.
pub fn rl_gui_autolock_rule(root: &Path) -> Result<(), String> {
    let ui = root.join(RL_GUI_UI_DIR);
    let mut files = Vec::new();
    collect_slint(&ui, &mut files)?;
    files.sort();
    let mut calls = 0;
    let mut areas = 0;
    let mut bad = Vec::new();
    for f in &files {
        let text = read(f)?;
        let rel = f.strip_prefix(root).unwrap_or(f).display().to_string();
        let (n, v) = autolock_violations(&text);
        calls += n;
        bad.extend(v.into_iter().map(|m| format!("{rel}: {m}")));
        // The cookbook holds standalone examples, not the app (the
        // docs_labels test skips it too); they never import AutoLock. Only a
        // `cookbook` folder inside the UI dir counts, not one above the
        // checkout (delta a6, GPT F9).
        let in_ui = f.strip_prefix(&ui).unwrap_or(f);
        if !in_ui.components().any(|c| c.as_os_str() == "cookbook") {
            let (n, v) = scroll_hook_violations(&text);
            areas += n;
            bad.extend(v.into_iter().map(|m| format!("{rel}: {m}")));
        }
    }
    if bad.is_empty() {
        println!(
            "auto-lock rule: {calls} AutoLock.activity() calls in {} .slint files, all in input handlers; \
             {areas} scroll areas, each hooked",
            files.len()
        );
        return Ok(());
    }
    Err(bad.join("\n"))
}

/// P6-V34b: the scroll elements whose user scrolling must count, each with
/// the handler that reports it (`flicked` for a Flickable, `scrolled` for the
/// std-widgets ScrollView and ListView; neither fires for a programmatic
/// viewport write).
const AUTOLOCK_SCROLL_AREAS: &[(&str, &str)] = &[
    ("Flickable", "flicked"),
    ("ScrollView", "scrolled"),
    ("ListView", "scrolled"),
];

/// A Slint identifier byte (identifiers may hold `-`).
fn slint_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

/// The byte of the `}` that closes the `{` at `open`.
fn closing_brace(code: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in code.bytes().enumerate().skip(open) {
        match c {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Does this element body (the text between its braces) hold, at its own
/// level, a `<handler> => { … }` (or `<handler>() => { … }`) whose block
/// calls `AutoLock.activity()`?
fn body_has_hook(body: &str, handler: &str) -> bool {
    let b = body.as_bytes();
    let mut from = 0;
    while let Some(off) = body[from..].find(handler) {
        let at = from + off;
        from = at + handler.len();
        let whole = (at == 0 || !slint_ident_byte(b[at - 1]))
            && (from >= b.len() || !slint_ident_byte(b[from]));
        let own_level = body[..at].matches('{').count() == body[..at].matches('}').count();
        if !whole || !own_level {
            continue;
        }
        let mut rest = body[from..].trim_start();
        if let Some(r) = rest.strip_prefix('(') {
            match r.find(')') {
                Some(p) => rest = r[p + 1..].trim_start(),
                None => continue,
            }
        }
        let Some(r) = rest.strip_prefix("=>") else {
            continue;
        };
        let r = r.trim_start();
        if !r.starts_with('{') {
            continue;
        }
        let open = body.len() - r.len();
        if closing_brace(body, open).is_some_and(|close| body[open..close].contains(AUTOLOCK_CALL))
        {
            return true;
        }
    }
    false
}

/// P6-V34b: (scroll areas, violations) for one .slint file's text — every
/// `Flickable {` / `ScrollView {` / `ListView {` element (with or without an
/// `id :=`, or as an `inherits` base) whose body lacks its hooked handler.
fn scroll_hook_violations(text: &str) -> (usize, Vec<String>) {
    let code = blank_slint_comments(text);
    let b = code.as_bytes();
    let mut areas = 0;
    let mut out = Vec::new();
    for &(elem, handler) in AUTOLOCK_SCROLL_AREAS {
        let mut from = 0;
        while let Some(off) = code[from..].find(elem) {
            let at = from + off;
            from = at + elem.len();
            if (at > 0 && slint_ident_byte(b[at - 1]))
                || (from < b.len() && slint_ident_byte(b[from]))
            {
                continue;
            }
            // An element opens a block; `import { ListView } from …` does not.
            let rest = code[from..].trim_start();
            if !rest.starts_with('{') {
                continue;
            }
            let open = code.len() - rest.len();
            let line = code[..at].matches('\n').count() + 1;
            areas += 1;
            let Some(close) = closing_brace(&code, open) else {
                out.push(format!("line {line}: a {elem} block that never closes"));
                continue;
            };
            if !body_has_hook(&code[open + 1..close], handler) {
                out.push(format!(
                    "line {line}: a {elem} without `{handler} => {{ AutoLock.activity(); }}` — \
                     the user's wheel or drag scroll there would not count as input (P6-V34b)"
                ));
            }
        }
    }
    (areas, out)
}

fn collect_slint(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    for entry in entries {
        let p = entry
            .map_err(|e| format!("read_dir {}: {e}", dir.display()))?
            .path();
        if p.is_dir() {
            collect_slint(&p, out)?;
        } else if p.extension().is_some_and(|x| x == "slint") {
            out.push(p);
        }
    }
    Ok(())
}

/// The .slint text with comments and string contents blanked to spaces
/// (newlines kept), so byte offsets and line numbers stay and no brace or
/// call inside a comment or string is seen.
fn blank_slint_comments(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    let step = if b[i] == b'\\' { 2 } else { 1 };
                    for k in i..(i + step).min(b.len()) {
                        if b[k] != b'\n' {
                            out[k] = b' ';
                        }
                    }
                    i += step;
                }
                i += 1;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                    if b[i] != b'\n' {
                        out[i] = b' ';
                    }
                    i += 1;
                }
                let end = (i + 2).min(b.len());
                out[i.min(end)..end].fill(b' ');
                i += 2;
            }
            _ => i += 1,
        }
    }
    // Only whole comment / string bytes were replaced (by ASCII spaces), so
    // the result is valid UTF-8; fall back to the raw text otherwise.
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// The statement text just before byte `end`: after the last `;`, `{` or `}`.
fn statement_before(code: &str, end: usize) -> &str {
    let head = &code[..end];
    let start = head.rfind([';', '{', '}']).map_or(0, |p| p + 1);
    head[start..].trim()
}

/// The handler whose body holds byte `at`: walks out through `if` / `else`
/// blocks to the first block opened by `<head> => {`, and returns the head
/// with its argument list dropped and whitespace squashed (`pointer-event`,
/// `changed send-amount-mirror`). `None` = not inside a handler.
fn enclosing_handler(code: &str, at: usize) -> Option<String> {
    let b = code.as_bytes();
    let mut depth = 0usize;
    let mut i = at;
    while i > 0 {
        i -= 1;
        match b[i] {
            b'}' => depth += 1,
            b'{' if depth > 0 => depth -= 1,
            b'{' => {
                let stmt = statement_before(code, i);
                if let Some(h) = stmt.strip_suffix("=>") {
                    let name = h.split('(').next().unwrap_or("");
                    return Some(name.split_whitespace().collect::<Vec<_>>().join(" "));
                }
                if stmt.starts_with("if") || stmt.starts_with("else") {
                    continue;
                }
                return None;
            }
            _ => {}
        }
    }
    None
}

/// (calls, violations) for one .slint file's text.
fn autolock_violations(text: &str) -> (usize, Vec<String>) {
    let code = blank_slint_comments(text);
    let mut calls = 0;
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(off) = code[from..].find(AUTOLOCK_CALL) {
        let at = from + off;
        from = at + AUTOLOCK_CALL.len();
        calls += 1;
        let line = code[..at].matches('\n').count() + 1;
        match enclosing_handler(&code, at) {
            Some(h) if h == "changed" || h.starts_with("changed ") => out.push(format!(
                "line {line}: AutoLock.activity() in a `{h}` block — a change handler also \
                 fires on app writes; count real input in an input handler (finding 063)"
            )),
            Some(h) if AUTOLOCK_INPUT_HANDLERS.contains(&h.as_str()) => {}
            Some(h) => out.push(format!(
                "line {line}: AutoLock.activity() in `{h}`, which is not an input handler \
                 (allowed: {})",
                AUTOLOCK_INPUT_HANDLERS.join(", ")
            )),
            None => out.push(format!(
                "line {line}: AutoLock.activity() outside a handler"
            )),
        }
    }
    (calls, out)
}

pub fn rl_gui_click_rule(root: &Path) -> Result<(), String> {
    let dir = root.join(RL_GUI_TESTS_DIR);
    let mut files: Vec<(String, String)> = Vec::new();
    collect_test_files(root, &dir, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let allow_text = match read(&root.join(RL_GUI_CLICK_ALLOWLIST)) {
        Ok(t) => t,
        Err(_) => {
            println!(
                "warning: {RL_GUI_CLICK_ALLOWLIST} not found — treating the allowlist as empty"
            );
            String::new()
        }
    };
    let allow = parse_click_rule_allowlist(&allow_text)?;
    let (violations, stale) = click_rule_scan(&files, &allow);
    for s in &stale {
        println!("warning: stale click-rule allowlist entry: {s}");
    }
    if violations.is_empty() {
        println!(
            "no click-rule violations ({} test files; allowlist {} invoke + {} module entries)",
            files.len(),
            allow.invoke.len(),
            allow.modules.len()
        );
        return Ok(());
    }
    Err(violations.join("\n"))
}

// P6-V02 — the rl-gui invoke rule (Fable 010 item 2)
//
// A flow test reaches a screen's view model through an element: a click, a
// key event, an accessible action. An `invoke_<callback>(` on a screen
// global skips the element: it supplies a wire the screen may not have
// (finding 006: `invoke_days_edited` after "typing" into a box that never
// reported it) or presses a button no user can press (a disabled Build
// through `invoke_build_future_pressed`). Click-rule 1 allows such a call
// once ANY test reaches the callback through an element; this rule is
// stricter: every call on a screen global needs its own allowlist line, with
// the reason the test may skip the element.
//
// A call is on a screen global when its receiver is
//   * an inline `global::<…>()` in the same statement (a `.invoke_…` on the
//     next line continues the chain), or
//   * a name the current fn bound from one: `let g = app.global::<…>();`,
//     or `let g = || app.global::<…>();` called as `g()`, or
//   * a call to (or a name bound from) a file's accessor fn, one whose return
//     type is the global its body fetches (`fn tx_detail(app) ->
//     rl_gui::TxDetail<'_> { app.global::<rl_gui::TxDetail>() }`).
// Kit test hosts (`host.invoke_set_dark`), the cookbook's own components,
// an element's `invoke_accessible_*` actions and `invoke_from_event_loop`
// are not screen globals: they stay allowed.

/// The invoke-rule allowlist (P6-V02).
const RL_GUI_INVOKE_ALLOWLIST: &str = "xtask/rl-gui-invoke-rule.allowlist";

/// The allowed `(file, fn, callback)` sites. Blank lines and `#` comments
/// are skipped; every other line must be
///
/// ```text
/// invoke <file> <fn> <callback> reason <why the test may skip the element>
/// ```
pub(crate) fn parse_invoke_rule_allowlist(
    text: &str,
) -> Result<HashSet<(String, String, String)>, String> {
    let err = |i: usize, msg: &str| format!("{RL_GUI_INVOKE_ALLOWLIST}:{}: {msg}", i + 1);
    let mut allow = HashSet::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        if parts.next() != Some("invoke") {
            return Err(err(i, "unknown entry kind (expect `invoke`)"));
        }
        let mut field = |what: &str| {
            parts
                .next()
                .map(str::to_string)
                .ok_or_else(|| err(i, &format!("entry needs {what}")))
        };
        let file = field("a file")?;
        let fn_name = field("a function name")?;
        let callback = field("a callback name")?;
        if parts.next() != Some("reason") || parts.next().is_none() {
            return Err(err(
                i,
                "entry must say why the test skips the element (`reason <text>`)",
            ));
        }
        allow.insert((file, fn_name, callback));
    }
    Ok(allow)
}

/// Every `invoke_<callback>(` on a screen global in `body` (comments
/// stripped), as `(fn, callback)` in order.
fn global_invokes(body: &str) -> Vec<(String, String)> {
    // Join a chain continued on the next line (`app.global::<X>()` /
    // `    .invoke_y(…)`) into one statement.
    let mut stmts: Vec<String> = Vec::new();
    for line in body.lines() {
        match stmts.last_mut() {
            Some(prev) if line.trim_start().starts_with('.') => prev.push_str(line.trim_start()),
            _ => stmts.push(line.to_string()),
        }
    }
    let accessors = global_accessors(&stmts);
    let mut out = Vec::new();
    let mut cur_fn = "<top>".to_string();
    let mut bindings: HashSet<String> = HashSet::new();
    for stmt in &stmts {
        if let Some(name) = fn_name_of(stmt) {
            cur_fn = name;
            bindings.clear();
        }
        if let Some(ident) = global_binding(stmt) {
            bindings.insert(ident);
        } else if let Some(rest) = stmt.trim_start().strip_prefix("let ") {
            // `let g = tx_detail(&app);` — bound from an accessor fn.
            let ident: String = rest.chars().take_while(|c| is_ident_char(*c)).collect();
            let rhs = rest
                .split_once('=')
                .map(|(_, r)| r.trim_start())
                .unwrap_or("");
            let callee: String = rhs.chars().take_while(|c| is_ident_char(*c)).collect();
            if !ident.is_empty() && accessors.contains(&callee) {
                bindings.insert(ident);
            }
        }
        let mut start = 0usize;
        while let Some(pos) = stmt[start..].find(".invoke_") {
            let dot = start + pos;
            let after = &stmt[dot + ".invoke_".len()..];
            let name: String = after.chars().take_while(|c| is_ident_char(*c)).collect();
            start = dot + ".invoke_".len() + name.len();
            // No `accessible_*` name exemption (P6-X14b): an element's own
            // accessible actions never count here, since the receiver check
            // below skips elements, and on a screen global (no ElementHandle)
            // the name is a callback: `accessible-save` -> `invoke_accessible_save`.
            if name.is_empty() || !after[name.len()..].starts_with('(') || name == "from_event_loop"
            {
                continue;
            }
            let recv = stmt[..dot].trim_end();
            let on_global = recv.contains("global::<")
                || if recv.ends_with(')') {
                    // `g()` (a bound closure) or `tx_detail(&app)` (an accessor).
                    callee_ident(recv)
                        .is_some_and(|c| bindings.contains(&c) || accessors.contains(&c))
                } else {
                    trailing_ident(recv).is_some_and(|i| bindings.contains(&i))
                };
            if on_global {
                out.push((cur_fn.clone(), name));
            }
        }
    }
    out
}

/// The fns in a file that hand out a screen global: a return type whose last
/// path segment is the `global::<…>` type in the fn's body
/// (`fn tx_detail(app: &App) -> rl_gui::TxDetail<'_> { app.global::<rl_gui::TxDetail>() }`).
fn global_accessors(stmts: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut cur: Option<(String, String)> = None; // (fn, return type)
    for stmt in stmts {
        if let Some(name) = fn_name_of(stmt) {
            cur = stmt.split_once("->").and_then(|(_, ret)| {
                let ret = ret.trim().trim_end_matches('{').trim();
                let ret = ret.split('<').next().unwrap_or(ret);
                trailing_ident(ret).map(|t| (name, t))
            });
        }
        if let (Some((name, ret)), Some(start)) = (&cur, stmt.find("global::<")) {
            let generic = &stmt[start + "global::<".len()..];
            let ty = generic.split('>').next().unwrap_or("");
            if trailing_ident(ty).as_deref() == Some(ret.as_str()) {
                out.insert(name.clone());
            }
        }
    }
    out
}

/// The identifier `s` ends with, if any.
fn trailing_ident(s: &str) -> Option<String> {
    let s = s.trim_end();
    let n = s.chars().rev().take_while(|c| is_ident_char(*c)).count();
    let ident = &s[s.len() - n..];
    (!ident.is_empty() && !s[..s.len() - n].ends_with('.')).then(|| ident.to_string())
}

/// The callee of a call expression `s` that ends in `)`: the identifier in
/// front of its matching `(` (`g()` → `g`, `tx_detail(&app)` → `tx_detail`).
fn callee_ident(s: &str) -> Option<String> {
    let mut depth = 0i32;
    for (i, c) in s.char_indices().rev() {
        match c {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    return trailing_ident(&s[..i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Scan `(rel path, text)` pairs against the invoke-rule allowlist. Pure, so
/// the unit tests need no repo. Returns (violations, stale entries, the
/// number of `invoke_*` calls on screen globals in the tree).
pub(crate) fn invoke_rule_scan(
    tests: &[(String, String)],
    allow: &HashSet<(String, String, String)>,
) -> (Vec<String>, Vec<String>, usize) {
    let mut out = Vec::new();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    let mut calls = 0usize;
    for (rel, text) in tests {
        for (fn_name, cb) in global_invokes(&strip_comments(text)) {
            calls += 1;
            let key = (rel.clone(), fn_name.clone(), cb.clone());
            if !allow.contains(&key) && !seen.contains(&key) {
                out.push(format!(
                    "{rel}: fn {fn_name}: `invoke_{cb}(` on a screen global (invoke rule) — type into or click the element that fires it, or list the site in {RL_GUI_INVOKE_ALLOWLIST} with its reason"
                ));
            }
            seen.insert(key);
        }
    }
    let mut stale: Vec<String> = allow
        .iter()
        .filter(|k| !seen.contains(*k))
        .map(|(f, n, cb)| format!("{f}: fn {n}: `invoke_{cb}(` is gone"))
        .collect();
    stale.sort();
    (out, stale, calls)
}

/// G0 step (P6-V02): fail on every `invoke_*` call on a screen global in the
/// rl-gui test tree that the invoke-rule allowlist does not carry.
pub fn rl_gui_invoke_rule(root: &Path) -> Result<(), String> {
    let mut files: Vec<(String, String)> = Vec::new();
    collect_test_files(root, &root.join(RL_GUI_TESTS_DIR), &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let allow = parse_invoke_rule_allowlist(&read(&root.join(RL_GUI_INVOKE_ALLOWLIST))?)?;
    let (violations, stale, calls) = invoke_rule_scan(&files, &allow);
    for s in &stale {
        println!("warning: stale invoke-rule allowlist entry: {s}");
    }
    if violations.is_empty() {
        println!(
            "no invoke-rule violations ({calls} invoke_* calls on screen globals in {} test files; allowlist {} entries)",
            files.len(),
            allow.len()
        );
        return Ok(());
    }
    Err(violations.join("\n"))
}

fn collect_test_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut entries = rd.filter_map(Result::ok).collect::<Vec<_>>();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let path = e.path();
        if path.is_dir() {
            collect_test_files(root, &path, out)?;
            continue;
        }
        if !e.file_name().to_string_lossy().ends_with(".rs") {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.display().to_string());
        out.push((rel, read(&path)?));
    }
    Ok(())
}

/// Strip `//` line comments and `/* … */` block comments; string literals
/// are kept verbatim (raw strings in the test tree are python scripts with
/// no comment markers inside).
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_block = false;
    for line in text.lines() {
        let mut chars = line.chars().peekable();
        let mut kept = String::new();
        let mut in_str = false;
        while let Some(c) = chars.next() {
            if in_block {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    in_block = false;
                }
                continue;
            }
            if in_str {
                kept.push(c);
                if c == '\\' {
                    if let Some(n) = chars.next() {
                        kept.push(n);
                    }
                } else if c == '"' {
                    in_str = false;
                }
                continue;
            }
            match c {
                '"' => {
                    in_str = true;
                    kept.push(c);
                }
                '/' if chars.peek() == Some(&'/') => break,
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    in_block = true;
                }
                _ => kept.push(c),
            }
        }
        out.push_str(&kept);
        out.push('\n');
    }
    out
}

/// The `fn` name a line opens, if any (a `fn <name>` header; the test tree
/// has no nested fns).
fn fn_name_of(line: &str) -> Option<String> {
    let t = line.trim_start();
    let t = t.strip_prefix("pub ").unwrap_or(t);
    let rest = t.strip_prefix("fn ")?;
    let name: String = rest.chars().take_while(|c| is_ident_char(*c)).collect();
    if name.is_empty() { None } else { Some(name) }
}

/// The identifier a `let x = …global::<…>` line binds, if any.
fn global_binding(line: &str) -> Option<String> {
    if !line.contains("global::<") {
        return None;
    }
    let rest = line.trim_start().strip_prefix("let ")?;
    let name: String = rest.chars().take_while(|c| is_ident_char(*c)).collect();
    if name.is_empty() { None } else { Some(name) }
}

/// A `global::<…>` on the line with a `.set_` call after its generic close.
fn inline_global_write(line: &str) -> bool {
    let Some(start) = line.find("global::<") else {
        return false;
    };
    let Some(close) = line[start..].find('>') else {
        return false;
    };
    line[start + close + 1..].contains(".set_")
}

/// `ident.set_x(` or `ident().set_x(` — a write through a bound global.
fn receiver_set_call(line: &str, ident: &str) -> bool {
    let mut start = 0usize;
    while let Some(pos) = line[start..].find(ident) {
        let abs = start + pos;
        let preceded = line[..abs].chars().next_back().is_some_and(is_ident_char);
        let rest = line[abs + ident.len()..].trim_start();
        if !preceded && (rest.starts_with("().set_") || rest.starts_with(".set_")) {
            return true;
        }
        start = abs + ident.len();
    }
    false
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Slint 1.18.1's own accessible actions on an `ElementHandle`
/// (i-slint-backend-testing `search_api.rs`), without the `invoke_` prefix.
const SLINT_ACCESSIBLE_ACTIONS: [&str; 4] = [
    "accessible_default_action",
    "accessible_increment_action",
    "accessible_decrement_action",
    "accessible_expand_action",
];

/// Every `invoke_<name>(` on the line, in order.
fn invoke_names(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while let Some(pos) = line[start..].find("invoke_") {
        let abs = start + pos;
        let preceded = line[..abs].chars().next_back().is_some_and(is_ident_char);
        let after = &line[abs + "invoke_".len()..];
        let name: String = after.chars().take_while(|c| is_ident_char(*c)).collect();
        if !preceded && !name.is_empty() && after[name.len()..].starts_with('(') {
            start = abs + "invoke_".len() + name.len();
            // P6-V45: an element's own accessible action is rule 1's element
            // path ("a click, key or accessible action"), not a callback call.
            // Exactly Slint's four (P6-V45-R): Slint doesn't reserve the
            // prefix, so a component callback `accessible-save` would also
            // generate `invoke_accessible_save`, and that is a callback call.
            if !SLINT_ACCESSIBLE_ACTIONS.contains(&name.as_str()) {
                out.push(name);
            }
        } else {
            start = abs + "invoke_".len();
        }
    }
    out
}

/// The quoted string argument of each `marker(…)` call in `body`, in order
/// (a bounded window after the marker, so a variable argument does not drag
/// in the next quote).
fn lookup_strings(body: &str, marker: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while let Some(pos) = body[start..].find(marker) {
        let abs = start + pos + marker.len();
        let end_bound = (abs + 120).min(body.len());
        let window = &body[abs..end_bound];
        let q = match window.find('"') {
            Some(q) => q,
            None => {
                start = abs;
                continue;
            }
        };
        if let Some(end) = window[q + 1..].find('"') {
            out.push(window[q + 1..q + 1 + end].to_string());
        }
        start = abs;
    }
    out
}

/// Does element label `label` correlate with callback `cb`? Normalise both
/// (lowercase, tokens), drop the trailing verbs from the callback name, and
/// require one token list to prefix the other at a word boundary ("Save"
/// covers `save-clicked`; "add item" covers `add-requested`).
fn click_rule_correlates(label: &str, cb: &str) -> bool {
    let lt = norm_tokens(label);
    let mut ct = norm_tokens(cb);
    while ct.len() > 1 {
        let last = ct.last().map(String::as_str).unwrap_or("");
        if !CLICK_RULE_VERBS.contains(&last) {
            break;
        }
        ct.pop();
    }
    if lt.is_empty() || ct.is_empty() {
        return false;
    }
    prefixes(&lt, &ct) || prefixes(&ct, &lt)
}

fn prefixes(a: &[String], b: &[String]) -> bool {
    a.len() <= b.len() && b.iter().zip(a.iter()).all(|(x, y)| x == y)
}

fn norm_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// FFI lives only in `crates/rl-ghostrider/src/ffi.rs`: no `unsafe` token may
/// appear anywhere else in a crate's compiled code — `src/`, `examples/`,
/// `benches/`, `tests/` and `build.rs` (comments included — just don't write
/// the word). The example/bench/test/build roots matter: they are separate
/// compilation targets that do NOT inherit lib.rs's `#![forbid(unsafe_code)]`,
/// and no clippy lint forbids unsafe there (P0-01-R F3). Every crate's lib.rs
/// (and main.rs when present) must still carry `#![forbid(unsafe_code)]`
/// except rl-ghostrider (PLAN §9.6).
pub fn unsafe_check() -> Result<(), String> {
    let root = paths::repo_root()?;
    let crates_dir = root.join("crates");
    let mut dirs = Vec::new();
    for e in std::fs::read_dir(&crates_dir).map_err(|e| format!("crates/: {e}"))? {
        let e = e.map_err(|e| e.to_string())?;
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            dirs.push(e.file_name().to_string_lossy().into_owned());
        }
    }
    dirs.sort();
    if dirs.is_empty() {
        return Err("crates/ has no entries".into());
    }
    for d in &dirs {
        let crate_dir = crates_dir.join(d);
        let src = crate_dir.join("src");
        if !src.is_dir() {
            return Err(format!("crates/{d}: missing src/"));
        }
        // The manifest must parse (fail closed, like deps-check): it can
        // declare target paths outside the hardcoded roots (R2b).
        let manifest =
            read(&crate_dir.join("Cargo.toml")).map_err(|e| format!("crates/{d}: {e}"))?;
        let doc = toml::parse(&manifest).map_err(|e| format!("crates/{d}/Cargo.toml: {e}"))?;
        let mut rs = BTreeSet::new();
        collect_rs(&src, &mut rs)?;
        // Separate compilation targets that don't inherit lib.rs's
        // #![forbid(unsafe_code)] (P0-01-R F3).
        for sub in ["examples", "benches", "tests"] {
            let dir = crate_dir.join(sub);
            if dir.is_dir() {
                collect_rs(&dir, &mut rs)?;
            }
        }
        let build_rs = crate_dir.join("build.rs");
        if build_rs.is_file() {
            rs.insert(build_rs);
        }
        // Manifest-declared target paths outside the default roots (R2b);
        // the set dedupes them when they land inside an already-scanned root.
        // A malformed `build` entry fails closed here (F1): it is a
        // manifest-declared target that would otherwise escape the scan.
        let declared =
            declared_target_paths(&doc).map_err(|e| format!("crates/{d}/Cargo.toml: {e}"))?;
        for p in declared {
            let full = crate_dir.join(&p);
            if full.is_file() {
                rs.insert(full);
            }
        }
        for f in &rs {
            let rel = f
                .strip_prefix(&root)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let rel = rel.replace('\\', "/");
            if rel == "crates/rl-ghostrider/src/ffi.rs" {
                continue; // the only FFI file in the workspace
            }
            let text = std::fs::read_to_string(f).map_err(|e| format!("{rel}: {e}"))?;
            for (i, line) in text.lines().enumerate() {
                let mut cleaned = line.replace("forbid(unsafe_code)", "");
                // rl-gui's lib.rs carries the `deny` attribute instead (PLAN §9.6,
                // S0b): only that exact line is exempt from the token scan.
                if rel == RL_GUI_LIB && line.trim() == RL_GUI_DENY {
                    cleaned.clear();
                }
                if cleaned.contains("unsafe") {
                    return Err(format!(
                        "{rel}:{}: `unsafe` token outside crates/rl-ghostrider/src/ffi.rs (PLAN §9.6): {}",
                        i + 1,
                        line.trim()
                    ));
                }
            }
        }
        if d == "rl-gui" {
            let mut files = Vec::new();
            for f in &rs {
                let rel = f
                    .strip_prefix(&root)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                files.push((rel, std::fs::read_to_string(f).map_err(|e| e.to_string())?));
            }
            let build = std::fs::read_to_string(crate_dir.join("build.rs")).ok();
            if let Some(v) = rl_gui_violations(build.as_deref(), &files)
                .into_iter()
                .next()
            {
                return Err(v);
            }
        }
        let lib = src.join("lib.rs");
        if !lib.is_file() {
            return Err(format!("crates/{d}: missing src/lib.rs"));
        }
        if d != "rl-ghostrider" {
            for bin in [lib, src.join("main.rs")] {
                if !bin.is_file() {
                    continue;
                }
                let text = std::fs::read_to_string(&bin).map_err(|e| e.to_string())?;
                let has = if d == "rl-gui" && bin.ends_with("lib.rs") {
                    text.lines()
                        .any(|l| l.trim() == RL_GUI_DENY || l.trim() == "#![forbid(unsafe_code)]")
                } else {
                    text.contains("forbid(unsafe_code)")
                };
                if !has {
                    return Err(format!(
                        "crates/{d}/src/{}: missing #![forbid(unsafe_code)]",
                        bin.file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    ));
                }
            }
        }
    }
    println!(
        "{} crates checked (FFI confined to rl-ghostrider/src/ffi.rs)",
        dirs.len()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// amount-literals (P6-V30, finding 068 "Test")

/// The one module that may write the coin unit and the P2PKH dust value as
/// number literals; everything else names its constants.
const AMOUNT_CONSTANTS_MODULE: &str = "crates/rl-primitives/src/amount.rs";

/// The guarded values, as digits: `100_000_000` (`COIN`) and `546` (dust).
const AMOUNT_LITERALS: [&str; 2] = ["100000000", "546"];

/// P6-V30 (finding 068): outside tests, `100_000_000` and `546` appear as
/// number literals only in [`AMOUNT_CONSTANTS_MODULE`]. Product code is every
/// `crates/*/src` file; `tests/`, comments, strings, `#[cfg(test)]` items and
/// the module files a `#[cfg(test)] mod x;` names don't count. Any spelling
/// counts (`1_0000_0000`, `100_000_000u64`, `546.0`).
pub fn amount_literals_check() -> Result<(), String> {
    let root = paths::repo_root()?;
    let hits = amount_literal_hits_in(&root)?;
    if hits.is_empty() {
        println!("amount literals only in {AMOUNT_CONSTANTS_MODULE}");
        return Ok(());
    }
    Err(format!(
        "{} amount literal(s) outside {AMOUNT_CONSTANTS_MODULE} (name rl_core::amount::COIN or the dust constant instead):\n  {}",
        hits.len(),
        hits.join("\n  ")
    ))
}

/// Every guarded literal in the product code under `root`, as
/// `path:line: literal`.
fn amount_literal_hits_in(root: &Path) -> Result<Vec<String>, String> {
    let crates_dir = root.join("crates");
    let mut files = BTreeSet::new();
    for e in std::fs::read_dir(&crates_dir).map_err(|e| format!("crates/: {e}"))? {
        let src = e.map_err(|e| e.to_string())?.path().join("src");
        if src.is_dir() {
            collect_rs(&src, &mut files)?;
        }
    }
    let mut texts = Vec::with_capacity(files.len());
    let mut test_mods: Vec<std::path::PathBuf> = Vec::new();
    for f in &files {
        let code = rust_code_only(&read(f)?);
        for name in cfg_test_mod_decls(&code) {
            test_mods.extend(module_paths(f, &name));
        }
        texts.push((f, code));
    }
    let mut hits = Vec::new();
    for (f, code) in texts {
        let in_test_mod = test_mods
            .iter()
            .any(|m| f == m || (m.extension().is_none() && f.starts_with(m)));
        let rel = f
            .strip_prefix(root)
            .unwrap_or(f)
            .to_string_lossy()
            .replace('\\', "/");
        if in_test_mod || rel == AMOUNT_CONSTANTS_MODULE {
            continue;
        }
        for (line, lit) in amount_literal_hits(&code) {
            hits.push(format!("{rel}:{line}: {lit}"));
        }
    }
    Ok(hits)
}

/// The guarded literals in `code` (already through [`rust_code_only`]) that
/// sit outside `#[cfg(test)]` items, as (1-based line, literal).
fn amount_literal_hits(code: &str) -> Vec<(usize, String)> {
    let code = blank_cfg_test_items(code);
    let b = code.as_bytes();
    let mut hits = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let starts_number = b[i].is_ascii_digit()
            && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'));
        if !starts_number {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
            i += 1;
        }
        let digits: String = code[start..i].chars().filter(|c| *c != '_').collect();
        // A float's fraction (`546.0`) and a type suffix (`546u64`) belong
        // to the same literal.
        if i + 1 < b.len() && b[i] == b'.' && b[i + 1].is_ascii_digit() {
            i += 1;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
                i += 1;
            }
        }
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        if AMOUNT_LITERALS.contains(&digits.as_str()) {
            let line = code[..start].matches('\n').count() + 1;
            hits.push((line, code[start..i].to_owned()));
        }
    }
    hits
}

/// `text` with comments and the contents of string and char literals
/// replaced by spaces (newlines kept, so line numbers hold).
fn rust_code_only(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let blank = |c: char| if c == '\n' { '\n' } else { ' ' };
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    out.push(blank(chars[i]));
                    i += 1;
                }
            }
            continue;
        }
        // Raw string: r"…", r#"…"# (also br"…").
        if c == 'r'
            && (i == 0
                || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_')
                || chars[i - 1] == 'b')
            && matches!(next, Some('"' | '#'))
        {
            let mut j = i + 1;
            let mut hashes = 0;
            while chars.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if chars.get(j) == Some(&'"') {
                out.extend(std::iter::repeat_n(' ', j + 1 - i));
                i = j + 1;
                while i < chars.len() {
                    if chars[i] == '"' && (1..=hashes).all(|k| chars.get(i + k) == Some(&'#')) {
                        out.extend(std::iter::repeat_n(' ', hashes + 1));
                        i += hashes + 1;
                        break;
                    }
                    out.push(blank(chars[i]));
                    i += 1;
                }
                continue;
            }
        }
        if c == '"' {
            out.push(' ');
            i += 1;
            while i < chars.len() {
                let d = chars[i];
                if d == '\\' {
                    out.push(' ');
                    if let Some(&e) = chars.get(i + 1) {
                        out.push(blank(e));
                    }
                    i += 2;
                    continue;
                }
                out.push(blank(d));
                i += 1;
                if d == '"' {
                    break;
                }
            }
            continue;
        }
        // Char literal ('x', '\n', '\u{..}'); a lifetime ('a) has no
        // closing quote right after one char.
        if c == '\'' {
            let close = if next == Some('\\') {
                // The escaped char sits at i + 2 (it may be a quote: '\'').
                (i + 3..chars.len().min(i + 12)).find(|&k| chars[k] == '\'')
            } else if chars.get(i + 2) == Some(&'\'') {
                Some(i + 2)
            } else {
                None
            };
            if let Some(end) = close {
                out.extend(std::iter::repeat_n(' ', end + 1 - i));
                i = end + 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// True when the attribute text (between `#[` and `]`) gates an item on
/// tests: `cfg(test)`, `cfg(all(test, …))`, `cfg(any(test, …))`.
fn is_cfg_test_attr(attr: &str) -> bool {
    let a: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
    a == "cfg(test)" || a.starts_with("cfg(all(test,") || a.starts_with("cfg(any(test,")
}

/// `code` with every `#[cfg(test)]`-gated item blanked: the attribute, any
/// further attributes, and the item up to its `;` or its closing `}`.
fn blank_cfg_test_items(code: &str) -> String {
    let mut out: Vec<u8> = code.as_bytes().to_vec();
    let b = code.as_bytes();
    let mut i = 0;
    while let Some(off) = code[i..].find("#[") {
        let at = i + off;
        let Some(close) = code[at..].find(']').map(|c| at + c) else {
            break;
        };
        if !is_cfg_test_attr(&code[at + 2..close]) {
            i = at + 2;
            continue;
        }
        // Skip whitespace and any further attributes.
        let mut j = close + 1;
        loop {
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if code[j..].starts_with("#[") {
                match code[j..].find(']') {
                    Some(c) => j += c + 1,
                    None => break,
                }
            } else {
                break;
            }
        }
        // The item ends at the first `;` outside ()/[] or at the `}` that
        // closes its first `{`.
        let mut depth = 0i32;
        let mut end = b.len();
        while j < b.len() {
            match b[j] {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b';' if depth == 0 => {
                    end = j + 1;
                    break;
                }
                b'{' => {
                    let mut braces = 0i32;
                    while j < b.len() {
                        match b[j] {
                            b'{' => braces += 1,
                            b'}' => {
                                braces -= 1;
                                if braces == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    end = (j + 1).min(b.len());
                    break;
                }
                _ => {}
            }
            j += 1;
        }
        for byte in &mut out[at..end] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
        i = end.max(at + 2);
        if i >= code.len() {
            break;
        }
    }
    // Only ASCII bytes were replaced (by spaces), so this stays UTF-8.
    String::from_utf8(out).unwrap_or_default()
}

/// The names of the `#[cfg(test)] mod name;` declarations in `code`.
fn cfg_test_mod_decls(code: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = code;
    while let Some(off) = rest.find("#[") {
        let after = &rest[off + 2..];
        let Some(close) = after.find(']') else {
            break;
        };
        let tail = after[close + 1..].trim_start();
        if is_cfg_test_attr(&after[..close])
            && let Some(decl) = tail
                .strip_prefix("mod ")
                .or_else(|| tail.strip_prefix("pub mod "))
            && let Some((name, _)) = decl.split_once(';')
            && name.trim().chars().all(|c| c.is_alphanumeric() || c == '_')
        {
            names.push(name.trim().to_owned());
        }
        rest = &after[close + 1..];
    }
    names
}

/// Where module `name`, declared in `file`, lives: `dir/name.rs` and the
/// directory `dir/name` (for `lib.rs`, `main.rs` and `mod.rs`), else under
/// `dir/<file stem>/`.
fn module_paths(file: &Path, name: &str) -> Vec<std::path::PathBuf> {
    let dir = file.parent().unwrap_or(Path::new(""));
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let base = if matches!(stem, "lib" | "main" | "mod") {
        dir.to_path_buf()
    } else {
        dir.join(stem)
    };
    vec![base.join(format!("{name}.rs")), base.join(name)]
}

#[cfg(test)]
mod amount_literal_tests {
    use super::{amount_literal_hits, amount_literal_hits_in, cfg_test_mod_decls, rust_code_only};

    fn hits(text: &str) -> Vec<(usize, String)> {
        amount_literal_hits(&rust_code_only(text))
    }

    #[test]
    fn every_spelling_of_the_two_values_is_found() {
        let text = "const A: u64 = 546;\nlet b = 100_000_000;\nlet c = 1_0000_0000u64;\n\
                    let d = x * 100_000_000.0;\nlet e = 546_i64;\nfor i in 0..546 {}\n";
        let lines: Vec<usize> = hits(text).into_iter().map(|(l, _)| l).collect();
        assert_eq!(lines, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(hits("let c = 1_0000_0000u64;")[0].1, "1_0000_0000u64");
    }

    #[test]
    fn other_numbers_comments_strings_and_names_are_not() {
        let text = "// 546 sat\n/* 100_000_000 /* nested 546 */ 546 */\nlet s = \"546 sat\";\n\
                    let r = r#\"546\"#;\nlet q = '\"'; let n = 5460 + 0x546 + 1546 + 54_6_0;\n\
                    let id = x546; fn f<'a>(v: &'a u8) {}\nlet t = 10_000_000 + 1_000_000_000;\n\
                    let e = '\\''; let u = '\\u{546}'; let k = 7;\n";
        assert_eq!(hits(text), Vec::<(usize, String)>::new());
    }

    #[test]
    fn cfg_test_items_and_modules_are_skipped() {
        let text = "fn live() {}\n#[cfg(test)]\nmod tests {\n    const COIN: u64 = 100_000_000;\n    \
                    fn f() { let x = [0u8; 546]; }\n}\n#[cfg(test)]\n#[allow(dead_code)]\n\
                    const T: u64 = 546;\nconst LIVE: u64 = 546;\n";
        assert_eq!(hits(text), vec![(10, "546".to_owned())]);
        let decls = cfg_test_mod_decls(&rust_code_only(
            "#[cfg(test)]\nmod lock_tests;\n#[cfg(test)] mod inline {}\nmod live;\n",
        ));
        assert_eq!(decls, vec!["lock_tests".to_owned()]);
    }

    /// The tree itself holds the rule (the gate runs the same check).
    #[test]
    fn this_tree_writes_the_values_only_in_the_amount_module() {
        let root = crate::paths::repo_root().unwrap_or_else(|e| panic!("{e}"));
        let found = amount_literal_hits_in(&root).unwrap_or_else(|e| panic!("{e}"));
        assert!(found.is_empty(), "{found:#?}");
    }
}

// ---------------------------------------------------------------------------
// vectors lock / check

/// All files under test-vectors/ except the lock file itself.
fn vectors_files(root: &Path) -> Result<BTreeSet<String>, String> {
    let dir = root.join(VECTORS_DIR);
    let mut set = BTreeSet::new();
    if dir.is_dir() {
        let mut stack = vec![dir.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).map_err(|e| format!("{}: {e}", d.display()))? {
                let e = e.map_err(|e| e.to_string())?;
                let p = e.path();
                let ft = e.file_type().map_err(|e| e.to_string())?;
                if ft.is_dir() {
                    // P4F-17-F1 (F2): the tools gate's Python syntax step
                    // used to write gitignored __pycache__ bytecode here
                    // (py_compile). A stray cache must never fail the LOCK.
                    if e.file_name() == "__pycache__" {
                        continue;
                    }
                    stack.push(p);
                } else {
                    let rel = p
                        .strip_prefix(root)
                        .map(|x| x.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let rel = rel.replace('\\', "/");
                    if rel != VECTORS_LOCK {
                        set.insert(rel);
                    }
                }
            }
        }
    }
    Ok(set)
}

pub fn vectors_lock() -> Result<(), String> {
    let root = paths::repo_root()?;
    let files = vectors_files(&root)?;
    std::fs::create_dir_all(root.join(VECTORS_DIR)).map_err(|e| e.to_string())?;
    let mut out = String::from(
        "# test-vectors/LOCK.sha256 — sha256 of every file under test-vectors/\n\
         # (except this file). Regenerate only from a vector card: `cargo xtask vectors lock`\n\
         # (PLAN §9.2 — changing a vector requires a vector card that states provenance).\n",
    );
    for rel in &files {
        let data = std::fs::read(root.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
        let digest = sha256::sha256(&data);
        out.push_str(&format!("{}  {}\n", sha256::hex(&digest), rel));
    }
    std::fs::write(root.join(VECTORS_LOCK), out).map_err(|e| e.to_string())?;
    println!("locked {} vector file(s)", files.len());
    Ok(())
}

pub fn vectors_check() -> Result<(), String> {
    let root = paths::repo_root()?;
    let lock_path = root.join(VECTORS_LOCK);
    let text = std::fs::read_to_string(&lock_path).map_err(|_| {
        "test-vectors/LOCK.sha256 missing — run `cargo xtask vectors lock` from a vector card"
            .to_string()
    })?;
    let mut lock: BTreeMap<String, String> = BTreeMap::new();
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let Some((hash, path)) = l.split_once("  ") else {
            return Err(format!(
                "LOCK.sha256: malformed line `{l}` (expected `<sha256>  <path>`)"
            ));
        };
        lock.insert(path.trim().to_string(), hash.trim().to_string());
    }
    let actual = vectors_files(&root)?;
    let mut bad = Vec::new();
    for (path, want) in &lock {
        if !actual.contains(path) {
            bad.push(format!("{path}: in LOCK but missing on disk"));
            continue;
        }
        let data = std::fs::read(root.join(path)).map_err(|e| e.to_string())?;
        let got = sha256::hex(&sha256::sha256(&data));
        if got != *want {
            bad.push(format!("{path}: hash mismatch (LOCK {want}, actual {got})"));
        }
    }
    for path in &actual {
        if !lock.contains_key(path) {
            bad.push(format!("{path}: on disk but not in LOCK"));
        }
    }
    if !bad.is_empty() {
        return Err(format!("vector LOCK check failed:\n  {}", bad.join("\n  ")));
    }
    println!("{} vector file(s) verified against LOCK", actual.len());
    Ok(())
}

/// G0: the vector LOCK must match `main` unless the card owns test-vectors/**
/// (vector cards). An owned-but-changed LOCK must still self-check. A LOCK
/// file that cannot be read, or a base copy `git show` cannot read, is an
/// error (P6-V38, finding 070 item 2): two empty strings used to pass.
pub fn lock_unchanged(root: &Path, card: &str) -> Result<(), String> {
    let current = std::fs::read(root.join(VECTORS_LOCK))
        .map_err(|e| format!("{VECTORS_LOCK}: cannot read it ({e})"))?;
    // Merge base, not the main tip (P0-01-R F6): a branch behind main must not
    // be accused of changing the LOCK via main-only commits.
    let base = merge_base(root);
    let baseline = paths::git(root, &["show", &format!("{base}:{VECTORS_LOCK}")]).map_err(|e| {
        format!("{VECTORS_LOCK}: cannot read the base copy at {base} (shallow clone or wrong base?): {e}")
    })?;
    if current == baseline.as_bytes() {
        return Ok(());
    }
    let pats = owns_patterns(root, card).map_err(|_| {
        "test-vectors/LOCK.sha256 differs from main and the card has no .cards/<ID>.owns"
            .to_string()
    })?;
    let owns_vectors = pats
        .iter()
        .any(|p| glob::match_(p, VECTORS_LOCK) || glob::match_(p, "test-vectors/probe"));
    if !owns_vectors {
        return Err(
            "test-vectors/LOCK.sha256 differs from main — only a vector card owning test-vectors/** may change it (PLAN §9.2)"
                .into(),
        );
    }
    vectors_check()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ClickRuleAllow, DRIFT_MARKERS, RL_GUI_CLICK_ALLOWLIST, RL_GUI_ICON_BEGIN,
        RL_GUI_ICON_BLOCK, RL_GUI_ICON_END, RL_GUI_INVOKE_ALLOWLIST, RL_GUI_TESTS_DIR,
        click_rule_scan, collect_test_files, count_pattern, declared_target_paths,
        invoke_rule_scan, parse_click_rule_allowlist, parse_invoke_rule_allowlist, read,
        rl_gui_violations, vectors_files,
    };
    use crate::toml;
    use std::collections::HashSet;

    /// Marker tokens are assembled at runtime from fragments so this file
    /// stays marker-free (it is a changed *.rs file and must not trip its
    /// own ignore/todo drift check — same convention as the token table in
    /// `ignore_diff` above).
    fn joined(frags: &[&str]) -> String {
        frags.concat()
    }

    /// P6-W24: every spelling of an ignored test counts as exactly one
    /// marker, the reason form included (it slipped past the check before).
    fn drift_markers_in(hay: &str) -> usize {
        DRIFT_MARKERS
            .iter()
            .map(|(_, frags)| count_pattern(hay, frags))
            .sum()
    }

    #[test]
    fn an_ignored_test_with_a_reason_is_a_drift_marker() {
        let word = "ignore";
        assert_eq!(drift_markers_in(&format!("#[{word}]")), 1);
        assert_eq!(drift_markers_in(&format!("#[{word} = \"slow\"]")), 1);
        assert_eq!(
            drift_markers_in(&format!(
                "#[ {word}
= \"slow\" ]"
            )),
            1
        );
        assert_eq!(drift_markers_in(&format!("#[cfg({word})]")), 0);
        let both = format!(
            "#[{word}]
fn a() {{}}
#[{word} = \"x\"]
fn b() {{}}"
        );
        assert_eq!(drift_markers_in(&both), 2);
    }

    #[test]
    fn pattern_counting_is_whitespace_tolerant() {
        let ignore: [&str; 3] = ["#[", "ignore", "]"];
        let todo: [&str; 3] = ["todo", "!", "("];
        let unimp: [&str; 3] = ["unimplemented", "!", "("];

        assert_eq!(count_pattern("", &ignore), 0);
        assert_eq!(count_pattern("clean code here", &ignore), 0);

        // exact spellings
        assert_eq!(count_pattern(&joined(&ignore), &ignore), 1);
        assert_eq!(count_pattern(&joined(&todo), &todo), 1);
        assert_eq!(count_pattern(&joined(&unimp), &unimp), 1);

        // whitespace-padded spellings (R1) — valid Rust, still markers
        assert_eq!(count_pattern(&format!("#[ {} ]", "ignore"), &ignore), 1);
        assert_eq!(count_pattern(&format!("#[\t{}\n]", "ignore"), &ignore), 1);
        assert_eq!(
            count_pattern(&format!("{} {} {}", "todo", "!", "()"), &todo),
            1
        );
        assert_eq!(
            count_pattern(&format!("{} {} {}", "unimplemented", "!", "()"), &unimp),
            1
        );

        // near-misses that are NOT markers
        assert_eq!(count_pattern("#[cfg(ignore)]", &ignore), 0);
        assert_eq!(count_pattern("todo_list!", &todo), 0);
        assert_eq!(count_pattern("unimplemented()", &unimp), 0);

        // several markers in one string
        let twice = format!("{} {}", joined(&todo), joined(&todo));
        assert_eq!(count_pattern(&twice, &todo), 2);
    }

    /// `[package] build` is the only array-tolerant manifest target field
    /// (P1-GATE-HARDEN F1). It must accept BOTH the documented array form and
    /// the string form, and fail closed (not panic, not silently skip) when an
    /// array element is not a string.
    #[test]
    fn declared_target_paths_build_string_and_array() {
        // array form: build = ["a.rs", "b.rs"] -> both elements, in order
        let doc = toml::parse(
            r#"[package]
name = "probe"
build = ["a.rs", "b.rs"]
"#,
        )
        .unwrap();
        assert_eq!(
            declared_target_paths(&doc).unwrap(),
            vec!["a.rs".to_string(), "b.rs".to_string()]
        );

        // string form: build = "a.rs" -> single element (unchanged behaviour)
        let doc = toml::parse(
            r#"[package]
name = "probe"
build = "a.rs"
"#,
        )
        .unwrap();
        assert_eq!(declared_target_paths(&doc).unwrap(), vec!["a.rs"]);

        // non-string array element -> fail closed: the path collected before
        // the bad element must NOT leak out as a silent partial result.
        let doc = toml::parse(
            r#"[package]
name = "probe"
build = ["a.rs", 42]
"#,
        )
        .unwrap();
        let res = declared_target_paths(&doc);
        assert!(
            res.is_err(),
            "a non-string [package] build element must fail closed, got: {res:?}"
        );

        // a build entry that is neither a string nor an array also fails closed
        let doc = toml::parse(
            r#"[package]
name = "probe"
build = { path = "a.rs" }
"#,
        )
        .unwrap();
        assert!(
            declared_target_paths(&doc).is_err(),
            "a [package] build inline table must fail closed"
        );
    }

    /// P4F-17-F1 (F2): a stray __pycache__ directory under test-vectors/
    /// (the tools gate's old py_compile step wrote them next to the
    /// capture scripts) must not reach the vectors LOCK walk — only real
    /// vector files do.
    #[test]
    fn vectors_walk_skips_pycache_dirs() {
        let root = std::env::temp_dir().join(format!("xtask_vectors_files_{}", std::process::id()));
        let tv = root.join("test-vectors");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(tv.join("electrum/__pycache__")).unwrap();
        std::fs::create_dir_all(tv.join("block")).unwrap();
        std::fs::write(tv.join("block/real.json"), b"{}").unwrap();
        std::fs::write(tv.join("electrum/capture.py"), b"x = 1\n").unwrap();
        std::fs::write(
            tv.join("electrum/__pycache__/capture.cpython-314.pyc"),
            b"\x00\x01\x02",
        )
        .unwrap();

        let files = vectors_files(&root).unwrap();
        assert_eq!(
            files,
            [
                "test-vectors/block/real.json".to_string(),
                "test-vectors/electrum/capture.py".to_string(),
            ]
            .into()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rl_gui_build_rs_may_only_call_slint_build() {
        let fine = "//! a comment may mention std::fs\nfn main() -> Result<(), Box<dyn std::error::Error>> {\n    \
                    slint_build::compile(\"ui/app.slint\")?;\n    Ok(())\n}\n";
        assert!(rl_gui_violations(Some(fine), &[]).is_empty());
        let writes = "fn main() {\n    slint_build::compile(\"ui/app.slint\").ok();\n    \
                      std::fs::write(\"x.rs\", \"\").ok();\n}\n";
        let v = rl_gui_violations(Some(writes), &[]);
        assert!(v.iter().any(|m| m.contains("build.rs:3")), "{v:?}");
        let env = "fn main() {\n    slint_build::compile(\"ui/app.slint\").ok();\n    \
                   let _o = std::env::var(\"OUT_DIR\");\n}\n";
        assert!(!rl_gui_violations(Some(env), &[]).is_empty());
        let nothing = "fn main() {}\n";
        let v = rl_gui_violations(Some(nothing), &[]);
        assert!(
            v.iter().any(|m| m.contains("must call slint_build")),
            "{v:?}"
        );
    }

    /// PLAN §9.6's exception (the owner, 11-22): the exact Windows icon block passes —
    /// the live build.rs included — and nothing else gets through with it: another
    /// Command outside the block, a changed line inside it, a second block, or a
    /// block without its end marker.
    #[test]
    fn rl_gui_build_rs_allows_only_the_exact_windows_icon_block() {
        let head = "fn main() -> Result<(), Box<dyn std::error::Error>> {\n    \
                    slint_build::compile(\"ui/app.slint\")?;\n    windows_icon()\n}\n";
        let block = |code: &str| {
            format!("{RL_GUI_ICON_BEGIN}, the owner, 11-22)\n{code}{RL_GUI_ICON_END}\n")
        };
        let with_icon = format!("{head}{}", block(RL_GUI_ICON_BLOCK));
        assert!(rl_gui_violations(Some(&with_icon), &[]).is_empty());

        let live = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/rl-gui/build.rs"),
        )
        .expect("rl-gui build.rs");
        assert!(
            rl_gui_violations(Some(&live), &[]).is_empty(),
            "the live build.rs passes"
        );

        // A different Command use, outside the block, still fails.
        let other = format!(
            "{}{}fn more() {{\n    let _ = std::process::Command::new(\"sh\").status();\n}}\n",
            head,
            block(RL_GUI_ICON_BLOCK)
        );
        let v = rl_gui_violations(Some(&other), &[]);
        assert!(
            v.iter().any(|m| m.contains("`Command` is not allowed")),
            "{v:?}"
        );

        // Inside the markers, any change to the block fails.
        let changed = format!(
            "{head}{}",
            block(&RL_GUI_ICON_BLOCK.replace("x86_64-w64-mingw32-windres", "sh"))
        );
        let v = rl_gui_violations(Some(&changed), &[]);
        assert!(v.iter().any(|m| m.contains("differs")), "{v:?}");
        let extra = format!(
            "{head}{}",
            block(&format!(
                "{RL_GUI_ICON_BLOCK}fn x() {{ let _ = std::fs::read(\"y\"); }}\n"
            ))
        );
        assert!(
            rl_gui_violations(Some(&extra), &[])
                .iter()
                .any(|m| m.contains("differs"))
        );

        // Two blocks, or a block that never ends, fail too.
        let twice = format!("{with_icon}{}", block(RL_GUI_ICON_BLOCK));
        let v = rl_gui_violations(Some(&twice), &[]);
        assert!(
            v.iter().any(|m| m.contains("second Windows icon block")),
            "{v:?}"
        );
        let open = format!("{head}{RL_GUI_ICON_BEGIN}, the owner, 11-22)\n{RL_GUI_ICON_BLOCK}");
        let v = rl_gui_violations(Some(&open), &[]);
        assert!(
            v.iter()
                .any(|m| m.contains("no `// END windows-icon` line")),
            "{v:?}"
        );
        assert!(
            v.iter().any(|m| m.contains("`Command` is not allowed")),
            "{v:?}"
        );
    }

    #[test]
    fn rl_gui_include_is_refused_but_slint_include_modules_is_fine() {
        let files = |t: &str| vec![("crates/rl-gui/src/lib.rs".to_string(), t.to_string())];
        assert!(rl_gui_violations(None, &files("slint::include_modules!();\n")).is_empty());
        assert!(rl_gui_violations(None, &files("// include!(\"x.rs\") in a comment\n")).is_empty());
        let spliced = "include!(concat!(env!(\"OUT_DIR\"), \"/x.rs\"));\n";
        assert_eq!(rl_gui_violations(None, &files(spliced)).len(), 1);
        assert_eq!(
            rl_gui_violations(None, &files("std::include! (\"x.rs\");\n")).len(),
            1
        );
    }

    // P6-W6c — the click-rule scanner (allowed / violation / allowlisted).

    /// A direct `invoke_save_clicked(` is allowed when another test reaches
    /// `save-clicked` through an element (a "Save" click).
    #[test]
    fn click_rule_allows_a_callback_reached_through_an_element() {
        let click = "\
fn save_through_the_button() {
    let btn = ElementHandle::find_by_accessible_label(app.as_ref(), \"Save\").next().expect(\"Save\");
    btn.mock_single_click(PointerEventButton::Left);
}
";
        let direct = "\
fn save_via_the_vm() {
    book().invoke_save_clicked();
}
";
        let files = vec![
            (
                "crates/rl-gui/tests/it/ui_address_book.rs".to_string(),
                click.to_string(),
            ),
            (
                "crates/rl-gui/tests/it/ui_send_form.rs".to_string(),
                direct.to_string(),
            ),
        ];
        let (v, stale) = click_rule_scan(&files, &ClickRuleAllow::default());
        assert!(v.is_empty(), "{v:?}");
        assert!(stale.is_empty(), "{stale:?}");
    }

    /// P6-V45: an element's own accessible action (`invoke_accessible_*`)
    /// is rule 1's element path, not a direct callback call; a real direct
    /// call beside it still fails.
    #[test]
    fn click_rule_allows_an_elements_accessible_actions() {
        let files = vec![(
            "crates/rl-gui/tests/it/ui_x.rs".to_string(),
            "fn t() {
    month.invoke_accessible_increment_action();
    month.invoke_accessible_decrement_action();
    book().invoke_save_clicked();
    book().invoke_accessible_save();
}
"
            .to_string(),
        )];
        let (v, _) = click_rule_scan(&files, &ClickRuleAllow::default());
        // P6-V45-R: a component callback named `accessible-save` is still a
        // direct callback call; only Slint's own four accessible actions pass.
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(v.iter().any(|m| m.contains("invoke_save_clicked")), "{v:?}");
        assert!(
            v.iter().any(|m| m.contains("invoke_accessible_save")),
            "{v:?}"
        );
    }

    /// A direct callback call with no element path anywhere is a violation.
    #[test]
    fn click_rule_flags_a_direct_callback_call() {
        let files = vec![(
            "crates/rl-gui/tests/it/ui_x.rs".to_string(),
            "fn t() {\n    book().invoke_save_clicked();\n}\n".to_string(),
        )];
        let (v, _) = click_rule_scan(&files, &ClickRuleAllow::default());
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("invoke_save_clicked"), "{v:?}");
    }

    /// An allowlisted (file, fn, callback) suppresses that site only — the
    /// same invoke in another fn still fails, and a stale entry warns.
    #[test]
    fn click_rule_allowlist_suppresses_listed_sites_only() {
        let allow = parse_click_rule_allowlist(
            "invoke crates/rl-gui/tests/it/ui_x.rs save_a save_clicked removed-by P6-W6d\n",
        )
        .expect("parses");
        let files = vec![(
            "crates/rl-gui/tests/it/ui_x.rs".to_string(),
            "fn save_a() {\n    book().invoke_save_clicked();\n}\nfn save_b() {\n    book().invoke_save_clicked();\n}\n"
                .to_string(),
        )];
        let (v, stale) = click_rule_scan(&files, &allow);
        assert_eq!(v.len(), 1, "only the unlisted fn fails: {v:?}");
        assert!(v[0].contains("save_b"), "{v:?}");
        assert!(stale.is_empty(), "{stale:?}");

        // the entry is stale once the listed fn is gone
        let gone = vec![(
            "crates/rl-gui/tests/it/ui_x.rs".to_string(),
            "fn save_b() {\n    book().invoke_save_clicked();\n}\n".to_string(),
        )];
        let (v, stale) = click_rule_scan(&gone, &allow);
        assert_eq!(v.len(), 1);
        assert_eq!(stale.len(), 1, "{stale:?}");
    }

    /// `vm.navigate` is allowed only inside an allowlisted helper module.
    #[test]
    fn click_rule_limits_navigate_to_helper_modules() {
        let nav = "fn enter_screen() {\n    vm.lock().expect(\"vm lock\").navigate(Screen::AddressBook);\n}\n";
        let files = vec![(
            "crates/rl-gui/tests/it/ui_y.rs".to_string(),
            nav.to_string(),
        )];

        let (v, _) = click_rule_scan(&files, &ClickRuleAllow::default());
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("vm.navigate"), "{v:?}");

        let allow =
            parse_click_rule_allowlist("module crates/rl-gui/tests/it/ui_y.rs removed-by P6-W6d\n")
                .expect("parses");
        let (v, stale) = click_rule_scan(&files, &allow);
        assert!(v.is_empty(), "{v:?}");
        assert!(stale.is_empty(), "{stale:?}");
    }

    /// Direct writes to Slint globals (bound or inline) are flagged; reads
    /// are not.
    #[test]
    fn click_rule_flags_direct_global_writes() {
        let body = "\
fn theme_switch() {
    let theme = app.global::<rl_gui::Theme>();
    theme.set_dark(true);
    let _ = theme.get_dark();
    app.global::<rl_gui::Router>().set_route(9);
}
";
        let files = vec![(
            "crates/rl-gui/tests/it/ui_z.rs".to_string(),
            body.to_string(),
        )];
        let (v, _) = click_rule_scan(&files, &ClickRuleAllow::default());
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(v.iter().all(|m| m.contains("Slint global")), "{v:?}");
    }

    /// The allowlist grammar: valid lines plus fail-closed on malformed
    /// ones.
    #[test]
    fn click_rule_allowlist_parsing() {
        let ok = "\
# header comment
invoke crates/rl-gui/tests/a.rs fn_a cb_a removed-by P6-W6d
module crates/rl-gui/tests/support/mod.rs removed-by P6-W6d
";
        let allow = parse_click_rule_allowlist(ok).expect("parses");
        assert_eq!(allow.invoke.len(), 1);
        assert_eq!(allow.modules.len(), 1);
        assert!(
            parse_click_rule_allowlist("invoke a.rs removed-by P6-W6d\n").is_err(),
            "missing fields must fail"
        );
        assert!(
            parse_click_rule_allowlist("invoke a.rs f cb\n").is_err(),
            "missing removed-by must fail"
        );
        assert!(
            parse_click_rule_allowlist("frobnicate a.rs removed-by P6-W6d\n").is_err(),
            "unknown kind must fail"
        );
    }

    #[test]
    fn click_rule_allowlist_covers_every_current_violation() {
        // The frozen allowlist must exactly match the tree: every current
        // violation is listed (so the gate passes) and no entry is stale
        // (removing a violation must remove its entry in the same change).
        let root = super::repo_root_alias().expect("repo root");
        let mut files: Vec<(String, String)> = Vec::new();
        collect_test_files(&root, &root.join(RL_GUI_TESTS_DIR), &mut files).expect("collect");
        files.sort_by(|a, b| a.0.cmp(&b.0));
        assert!(
            !files.is_empty(),
            "no rl-gui test files under {RL_GUI_TESTS_DIR}"
        );
        let allow_text =
            read(&root.join(RL_GUI_CLICK_ALLOWLIST)).expect("read click-rule allowlist");
        let allow = parse_click_rule_allowlist(&allow_text).expect("parse allowlist");
        let (violations, stale) = click_rule_scan(&files, &allow);
        assert!(
            violations.is_empty(),
            "unlisted click-rule violations (list them in {RL_GUI_CLICK_ALLOWLIST} with a removal \
             card, or click the element):\n{}",
            violations.join("\n")
        );
        assert!(
            stale.is_empty(),
            "stale click-rule allowlist entries (remove the entry with the violation):\n{}",
            stale.join("\n")
        );
    }

    // P6-V02 — the invoke rule (Fable 010 item 2).

    /// Every receiver shape a screen global takes is a violation when the
    /// site is not listed: inline, a chain continued on the next line, a
    /// bound handle, a bound closure.
    #[test]
    fn invoke_rule_flags_calls_on_screen_globals() {
        let text = "\
fn inline() {
    app.global::<SendReview>().invoke_build_future_pressed();
}
fn chained() {
    app.global::<SendReview>()
        .invoke_blocks_edited(\"262801\".into());
}
fn bound() {
    let g = app.global::<rl_gui::TxDetail>();
    g.invoke_save_label_clicked();
}
fn closure() {
    let sec = || app.global::<rl_gui::Security>();
    sec().invoke_change_requested();
}
fn tx_detail(app: &rl_gui::App) -> rl_gui::TxDetail<'_> {
    app.global::<rl_gui::TxDetail>()
}
fn accessor() {
    let g = tx_detail(&app);
    g.invoke_set_label_text(\"Alice\".into());
    tx_detail(&app).invoke_save_label_clicked();
}
fn accessible_named() {
    app.global::<rl_gui::SendForm>().invoke_accessible_save();
    let g = app.global::<rl_gui::SendForm>();
    g.invoke_accessible_default_action();
}
";
        let files = vec![(
            "crates/rl-gui/tests/it/ui_x.rs".to_string(),
            text.to_string(),
        )];
        let (v, stale, calls) = invoke_rule_scan(&files, &HashSet::new());
        assert_eq!(calls, 8, "{v:?}");
        assert_eq!(v.len(), 8, "{v:?}");
        for (f, cb) in [
            ("inline", "build_future_pressed"),
            ("chained", "blocks_edited"),
            ("bound", "save_label_clicked"),
            ("closure", "change_requested"),
            ("accessor", "set_label_text"),
            ("accessor", "save_label_clicked"),
            // P6-X14b (Gemini a6 F1): a screen global is no ElementHandle, so
            // an `accessible_*` name on one is a callback (`accessible-save`),
            // even one spelled like Slint's element actions.
            ("accessible_named", "accessible_save"),
            ("accessible_named", "accessible_default_action"),
        ] {
            assert!(
                v.iter()
                    .any(|m| m.contains(&format!("fn {f}: `invoke_{cb}(`"))),
                "{f}/{cb} not flagged: {v:?}"
            );
        }
        assert!(stale.is_empty());
    }

    /// Element actions, kit hosts, `invoke_from_event_loop` and a binding
    /// from another fn are not screen-global calls; a listed site passes,
    /// and a listed site that is gone is reported stale.
    #[test]
    fn invoke_rule_allows_elements_hosts_and_listed_sites() {
        let text = "\
fn host_and_element() {
    host.invoke_set_dark(true);
    btn.invoke_accessible_default_action();
    slint::invoke_from_event_loop(move || {});
    // app.global::<X>().invoke_y(); a comment is not a call
}
fn binds() {
    let g = app.global::<rl_gui::SendForm>();
    g.invoke_next_pressed();
}
fn other_fn_same_name() {
    g.invoke_next_pressed();
}
fn element_beside_a_global() {
    let form = app.global::<rl_gui::SendForm>();
    let month = ElementHandle::find_by_accessible_label(app.as_ref(), \"Month\").next().unwrap();
    month.invoke_accessible_increment_action();
    month.invoke_accessible_default_action();
}
fn detail(app: &rl_gui::App) -> (bool, String) {
    let g = app.global::<rl_gui::AssetDetail>();
    (g.get_has_asset(), g.get_name().into())
}
fn not_an_accessor() {
    let d = detail(&app);
    d.invoke_x();
}
";
        let files = vec![(
            "crates/rl-gui/tests/it/ui_x.rs".to_string(),
            text.to_string(),
        )];
        let allow = parse_invoke_rule_allowlist(
            "# comment\n\
             invoke crates/rl-gui/tests/it/ui_x.rs binds next_pressed reason the sheet is the subject\n\
             invoke crates/rl-gui/tests/it/ui_x.rs gone days_edited reason removed since\n",
        )
        .expect("parse");
        let (v, stale, calls) = invoke_rule_scan(&files, &allow);
        assert!(v.is_empty(), "{v:?}");
        assert_eq!(calls, 1);
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert!(stale[0].contains("fn gone"), "{stale:?}");
    }

    /// Every entry says why its test may skip the element.
    #[test]
    fn invoke_rule_allowlist_needs_a_reason() {
        for bad in [
            "invoke a.rs f cb",
            "invoke a.rs f cb reason",
            "invoke a.rs f cb removed-by P6-X",
            "module a.rs reason x",
        ] {
            assert!(parse_invoke_rule_allowlist(bad).is_err(), "{bad}");
        }
        assert!(parse_invoke_rule_allowlist("invoke a.rs f cb reason a unit test").is_ok());
    }

    /// The allowlist matches the tree exactly: every call on a screen
    /// global is listed (so the gate passes) and no entry is stale.
    #[test]
    fn invoke_rule_allowlist_matches_the_tree() {
        let root = super::repo_root_alias().expect("repo root");
        let mut files: Vec<(String, String)> = Vec::new();
        collect_test_files(&root, &root.join(RL_GUI_TESTS_DIR), &mut files).expect("collect");
        let allow = parse_invoke_rule_allowlist(
            &read(&root.join(RL_GUI_INVOKE_ALLOWLIST)).expect("read invoke-rule allowlist"),
        )
        .expect("parse");
        let (violations, stale, calls) = invoke_rule_scan(&files, &allow);
        println!("{calls} invoke_* calls on screen globals in the rl-gui tests");
        assert!(
            violations.is_empty(),
            "unlisted invoke-rule sites:\n{}",
            violations.join("\n")
        );
        assert!(
            stale.is_empty(),
            "stale invoke-rule entries (remove the entry with the call):\n{}",
            stale.join("\n")
        );
    }

    /// P6-V34 (finding 063): a planted `changed` block fails the auto-lock
    /// rule (the two Send-form mirrors were exactly this shape).
    #[test]
    fn autolock_rule_fails_a_changed_block() {
        let text = "export component App inherits Window {\n\
                    \x20   in property<string> send-amount-mirror: SendForm.amount-value;\n\
                    \x20   changed send-amount-mirror => {\n\
                    \x20       AutoLock.activity();\n\
                    \x20   }\n\
                    }\n";
        let (calls, v) = super::autolock_violations(text);
        assert_eq!(calls, 1);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].starts_with("line 4:"), "{v:?}");
        assert!(v[0].contains("`changed send-amount-mirror`"), "{v:?}");
    }

    /// The input handlers pass, through nested `if` / `else` blocks; a call
    /// named only in a comment or a string is not a call; a Timer's
    /// `triggered` is not input.
    #[test]
    fn autolock_rule_allows_input_handlers_only() {
        let ok = "T := TouchArea {\n\
                  \x20   pointer-event(p) => {\n\
                  \x20       if (p.kind == PointerEventKind.down) {\n\
                  \x20           AutoLock.activity();\n\
                  \x20       } else if p.kind == PointerEventKind.up {\n\
                  \x20           AutoLock.activity();\n\
                  \x20       }\n\
                  \x20   }\n\
                  \x20   scroll-event(e) => { AutoLock.activity(); reject }\n\
                  }\n\
                  F := Flickable { flicked => { AutoLock.activity(); } }\n\
                  L := ListView { scrolled() => { AutoLock.activity(); } }\n\
                  I := TextInput {\n\
                  \x20   edited => { AutoLock.activity(); }\n\
                  \x20   accessible-action-set-value(v) => { AutoLock.activity(); }\n\
                  }\n\
                  // changed x => { AutoLock.activity(); }\n\
                  Text { text: \"changed y => { AutoLock.activity(); }\"; }\n";
        let (calls, v) = super::autolock_violations(ok);
        assert_eq!(calls, 7);
        assert!(v.is_empty(), "{v:?}");

        let timer = "Timer { triggered => { AutoLock.activity(); } }\n";
        let (_, v) = super::autolock_violations(timer);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("`triggered`"), "{v:?}");
    }

    /// P6-V34b: a scroll area without its hook fails the rule — a bare
    /// Flickable, a Flickable whose `flicked` does something else, a hook
    /// only in a child element, a ListView without `scrolled`; the hooked
    /// shapes pass, and an import or a comment is not an element.
    #[test]
    fn scroll_rule_fails_a_scroll_area_without_the_hook() {
        let bad = "import { ListView } from \"std-widgets.slint\";\n\
                   export component S inherits Rectangle {\n\
                   \x20   a := Flickable {\n\
                   \x20       width: 10px;\n\
                   \x20   }\n\
                   \x20   b := Flickable { flicked => { root.moved(); } }\n\
                   \x20   Flickable {\n\
                   \x20       TouchArea { flicked => { AutoLock.activity(); } }\n\
                   \x20   }\n\
                   \x20   d := ListView { for r in rows: Text { text: r; } }\n\
                   \x20   e := ScrollView { }\n\
                   }\n";
        let (areas, v) = super::scroll_hook_violations(bad);
        assert_eq!(areas, 5, "{v:?}");
        assert_eq!(v.len(), 5, "{v:?}");
        for (msg, line) in v.iter().zip(["line 3:", "line 6:", "line 7:"]) {
            assert!(
                msg.starts_with(line) && msg.contains("a Flickable without"),
                "{v:?}"
            );
        }
        assert!(
            v[3].starts_with("line 11:") && v[3].contains("ScrollView"),
            "{v:?}"
        );
        assert!(
            v[4].starts_with("line 10:") && v[4].contains("`scrolled"),
            "{v:?}"
        );

        let ok = "import { ListView } from \"std-widgets.slint\";\n\
                  // a := Flickable { }\n\
                  Text { text: \"Flickable { }\"; }\n\
                  a := Flickable {\n\
                  \x20   // P6-V34b: a user scroll is input\n\
                  \x20   flicked => { AutoLock.activity(); }\n\
                  \x20   Rectangle { }\n\
                  }\n\
                  Flickable { flicked => { AutoLock.activity(); } }\n\
                  l := ListView {\n\
                  \x20   scrolled() => {\n\
                  \x20       AutoLock.activity();\n\
                  \x20       if self.near-end { Activity.load-more-requested(); }\n\
                  \x20   }\n\
                  }\n\
                  component C inherits Flickable { flicked => { AutoLock.activity(); } }\n";
        let (areas, v) = super::scroll_hook_violations(ok);
        assert_eq!(areas, 4, "{v:?}");
        assert!(v.is_empty(), "{v:?}");
    }

    /// The rule holds on the real UI tree (red before P6-V34: the two
    /// Send-form mirrors in app.slint; red before P6-V34b: the scroll areas
    /// P6-V34 left without the hook).
    #[test]
    fn autolock_rule_passes_on_the_ui_tree() {
        let root = super::repo_root_alias().expect("repo root");
        super::rl_gui_autolock_rule(&root).expect("AutoLock.activity() only in input handlers");
    }

    /// Delta a6, GPT F9: the cookbook exemption covers only the UI dir's own
    /// `cookbook` folder. A checkout under a folder named `cookbook` still
    /// has its scroll areas checked, and the UI's cookbook stays exempt.
    #[test]
    fn scroll_rule_exempts_only_the_ui_cookbook() {
        let base = std::env::temp_dir().join(format!("rl-checks-cookbook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("cookbook").join("raptor-lite");
        let ui = root.join(super::RL_GUI_UI_DIR);
        std::fs::create_dir_all(ui.join("cookbook")).expect("mkdir ui/cookbook");
        let bare = "export component S inherits Rectangle {\n    a := Flickable { }\n}\n";
        std::fs::write(ui.join("cookbook").join("example.slint"), bare).expect("write example");
        super::rl_gui_autolock_rule(&root).expect("the UI's own cookbook stays exempt");
        std::fs::write(ui.join("app.slint"), bare).expect("write app");
        let e = super::rl_gui_autolock_rule(&root)
            .expect_err("an unhooked Flickable in the app fails under a `cookbook` parent");
        assert!(e.contains("app.slint") && e.contains("Flickable"), "{e}");
        assert!(!e.contains("example.slint"), "{e}");
        let _ = std::fs::remove_dir_all(&base);
    }
}

// ---------------------------------------------------------------------------
// i18n table (P6-X163)
//
// The Rust-side texts are embedded ONCE: `crates/rl-gui/lang/rust-table.bin`
// holds every Rust-side msgid a single time, then one translation per
// language. The 25 `.po` files stay the source of truth — Slint still
// bundles them (`build.rs`, untouched) and the table is DERIVED from them.
// This check fails when the table and the `.po` files disagree, so a drift
// fails the gate; `cargo xtask i18n-table write` regenerates the table (the
// in-repo half of the `.po` tooling — `fillpo.py` itself is a hand-off
// script, not tracked here).
//
// Format (`RLGTR1`):
//   6-byte magic `RLGTR1`
//   u32le n_langs, then per language: u8 code_len + code bytes (ASCII)
//   u32le n_entries (the union of every column's msgids)
//   per entry, msgids sorted by bytes:
//     u32le msgid_len + msgid bytes (UTF-8)
//     n_langs × (u32le len + len bytes) — len 0 = no translation
//
// A msgid is RUST-SIDE when Rust code can hand it to `i18n::tr` /
// `i18n::tr_args` / `i18n::tr_dyn`:
//   * it is a string literal in any crate's Rust code (`src`, `tests`,
//     `examples`, `benches`) — a `tr` argument, or a const that holds one —
//     compared raw and with named placeholders normalized to `{}` (the `.po`
//     tool does the same for the rl-core sources, where a template's holes
//     are named);
//   * or it stands in `I18N_EXTRA`: core sentences the Rust side looks up
//     whole that never stand as one contiguous literal in the sources — the
//     list `fillpo.py` reads from `extra-core.txt`.
// A `.po` entry that is only a `.slint` string (Slint translates it through
// its bundled table) is NOT Rust-side and gets no column space here.
//
/// The 25 non-English languages in `Language::ALL` order (English costs no
/// column: its texts ARE the msgids).
const I18N_LANGS: [&str; 25] = [
    "id", "ms", "cs", "da", "de", "es", "fil", "fr", "it", "hu", "nl", "nb", "pl", "pt", "ro",
    "fi", "sv", "vi", "tr", "el", "ru", "uk", "zh", "ja", "ko",
];

/// The table's magic.
const I18N_TABLE_MAGIC: &[u8; 6] = b"RLGTR1";

/// One language's column: msgid → its text for that language.
type LangColumn = HashMap<String, String>;

/// P6-X163: the templates the Rust side looks up whole (`tr_dyn`) that never
/// stand as one contiguous literal in the sources. Copied verbatim from
/// `fillpo.py`'s `extra-core.txt`.
const I18N_EXTRA: [&str; 20] = [
    "this future costs {} RTM in network fees on top of the miner fee",
    "sub-dust change {} sats absorbed into the fee",
    "sub-dust RTM change {} sats absorbed into the fee",
    "looking for fast peers",
    "checking earlier blocks for newly covered addresses",
    "checking {} withheld transactions",
    "reading {} blocks for futures and assets",
    "reading 1 block for futures and assets",
    "subnet",
    "subnets",
    "The certificate of {} changed, so the wallet doesn't use this server: the server may have a new key, or someone may be intercepting the connection",
    "The certificate of {} can't be checked because the saved certificates file ({} in the data folder) is damaged, so the wallet doesn't use this server: move that file aside to start over",
    "The certificate of {} can't be recorded because the saved certificates file ({} in the data folder) can't be written, so the wallet doesn't use this server: check that data folder is writable and not full",
    "electrum fast restore: completeness not cross-checked (no second server reachable) — the restore is kept",
    "RTM surplus {} sats absorbed into the fee (no-change shape)",
    "the name is empty",
    "the name is longer than 64 characters",
    "the name contains a control character",
    "Use only one of the two wallets from now on: coins that Raptoreum Core receives on new keys are not seen here.",
    "Raptoreum Core had this file open when it was copied, so its newest keys can be missing. Close Raptoreum Core and import the file again to be sure.",
];

/// A `.po` escape of `s` (the form a literal takes inside a quoted source).
fn po_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}

/// Named placeholders → positional: `{asset}` and `{count:>5}` both become
/// `{}`, so a template's source form matches its `.po` msgid.
fn normalize_holes(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '{'
            && i + 1 < chars.len()
            && (chars[i + 1].is_ascii_alphabetic() || chars[i + 1] == '_')
        {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != '}' {
                j += 1;
            }
            if j < chars.len() {
                out.push_str("{}");
                i = j + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// A backslash-newline source continuation and the whitespace after it are
/// gone (a literal may ride over a line break; the `.po` msgid is one line).
fn strip_line_continuations(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '\n' {
            i += 2;
            while i < chars.len() && matches!(chars[i], ' ' | '\t' | '\r' | '\n') {
                i += 1;
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Every string literal in a Rust source, unescaped; comments (line and
/// nested block) are skipped, and a `"//x"` inside a string is a string, not
/// a comment.
fn rust_string_literals(src: &str) -> Vec<String> {
    let ch: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < ch.len() {
        let c = ch[i];
        if c == '/' && i + 1 < ch.len() && ch[i + 1] == '/' {
            while i < ch.len() && ch[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < ch.len() && ch[i + 1] == '*' {
            let mut depth = 1;
            i += 2;
            while i < ch.len() && depth > 0 {
                if ch[i] == '/' && i + 1 < ch.len() && ch[i + 1] == '*' {
                    depth += 1;
                    i += 2;
                } else if ch[i] == '*' && i + 1 < ch.len() && ch[i + 1] == '/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if c == 'r' && i + 1 < ch.len() && (ch[i + 1] == '"' || ch[i + 1] == '#') {
            let mut k = i + 1;
            let mut hashes = 0;
            while k < ch.len() && ch[k] == '#' {
                hashes += 1;
                k += 1;
            }
            if k < ch.len() && ch[k] == '"' {
                let start = k + 1;
                let mut j = start;
                loop {
                    if j >= ch.len() {
                        i = j;
                        break; // unterminated: take what there is
                    }
                    if ch[j] == '"' {
                        let mut h2 = 0;
                        let mut t = j + 1;
                        while h2 < hashes && t < ch.len() && ch[t] == '#' {
                            h2 += 1;
                            t += 1;
                        }
                        if h2 == hashes {
                            out.push(strip_line_continuations(
                                &ch[start..j].iter().collect::<String>(),
                            ));
                            i = t;
                            break;
                        }
                    }
                    j += 1;
                }
                continue;
            }
        }
        if c == '"' {
            let start = i + 1;
            let mut j = start;
            let mut broke = false;
            while j < ch.len() {
                match ch[j] {
                    '\\' => {
                        if j + 1 < ch.len() && ch[j + 1] == '\n' {
                            j += 2; // a line continuation; skip its indent too
                            while j < ch.len() && matches!(ch[j], ' ' | '\t' | '\r' | '\n') {
                                j += 1;
                            }
                            continue;
                        }
                        j += 2;
                        continue;
                    }
                    '"' => break,
                    '\n' => {
                        broke = true;
                        break;
                    }
                    _ => {
                        j += 1;
                    }
                }
            }
            if !broke {
                out.push(unescape_rust(&ch[start..j].iter().collect::<String>()));
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// The text a quoted source literal holds (`\\n`, `\\t`, … read; a backslash
/// before a newline drops it and the line's leading whitespace, as in Rust;
/// an unknown escape keeps its character).
fn unescape_rust(inner: &str) -> String {
    let chars: Vec<char> = inner.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                'n' => {
                    out.push('\n');
                    i += 2;
                }
                't' => {
                    out.push('\t');
                    i += 2;
                }
                'r' => {
                    out.push('\r');
                    i += 2;
                }
                '0' => {
                    out.push('\0');
                    i += 2;
                }
                '\n' | '\r' => {
                    let mut j = i + 2;
                    while j < chars.len() && matches!(chars[j], ' ' | '\t' | '\n' | '\r') {
                        j += 1;
                    }
                    i = j;
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Parse a `.po` file into `(msgid, msgstr)` pairs — the same rules the
/// product's own parser (`rl_gui::i18n::parse_po`) applies: fuzzy entries,
/// entries with a context, an empty msgid (the header) and an empty msgstr
/// are skipped; a quoted line continues the text before it; no input can
/// panic this.
#[must_use]
pub(crate) fn parse_po(src: &str) -> HashMap<String, String> {
    #[derive(Clone, Copy, PartialEq)]
    enum At {
        Nothing,
        Id,
        Str,
    }
    fn unquote(s: &str) -> String {
        let Some(start) = s.find('"') else {
            return String::new();
        };
        let chars: Vec<char> = s[start + 1..].chars().collect();
        let mut out = String::new();
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '"' => break,
                '\\' if i + 1 < chars.len() => {
                    i += 1;
                    match chars[i] {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
            i += 1;
        }
        out
    }
    fn keep(out: &mut HashMap<String, String>, id: &str, text: &str, fuzzy: bool) {
        if !fuzzy && !id.is_empty() && !text.is_empty() {
            out.insert(id.to_owned(), text.to_owned());
        }
    }
    let mut out = HashMap::new();
    let (mut id, mut text) = (String::new(), String::new());
    let (mut at, mut fuzzy, mut next_fuzzy) = (At::Nothing, false, false);
    for raw in src.lines() {
        let line = raw.trim();
        if line.starts_with('#') {
            next_fuzzy |= line.starts_with("#,") && line.contains("fuzzy");
        } else if line.starts_with("msgctxt ") {
            next_fuzzy = true;
        } else if let Some(rest) = line.strip_prefix("msgid ") {
            keep(&mut out, &id, &text, fuzzy);
            id = unquote(rest);
            text.clear();
            at = At::Id;
            (fuzzy, next_fuzzy) = (next_fuzzy, false);
        } else if let Some(rest) = line.strip_prefix("msgstr ") {
            text = unquote(rest);
            at = At::Str;
        } else if line.starts_with('"') {
            match at {
                At::Id => id.push_str(&unquote(line)),
                At::Str => text.push_str(&unquote(line)),
                At::Nothing => {}
            }
        }
    }
    keep(&mut out, &id, &text, fuzzy);
    out
}

/// Read one little-endian u32 at `*off` (advancing it).
fn read_u32(b: &[u8], off: &mut usize) -> Result<u32, String> {
    if b.len() < *off + 4 {
        return Err("truncated table (u32)".into());
    }
    let v = u32::from_le_bytes([b[*off], b[*off + 1], b[*off + 2], b[*off + 3]]);
    *off += 4;
    Ok(v)
}

/// Parse `rust-table.bin` into one map per language (code → msgid → text).
pub(crate) fn parse_table(data: &[u8]) -> Result<Vec<(String, LangColumn)>, String> {
    if data.len() < 6 || &data[..6] != I18N_TABLE_MAGIC {
        return Err("not a rust-table (bad magic)".into());
    }
    let mut off = 6;
    let n_langs = read_u32(data, &mut off)? as usize;
    let mut codes = Vec::with_capacity(n_langs);
    for _ in 0..n_langs {
        if data.len() < off + 1 {
            return Err("truncated table (language code)".into());
        }
        let clen = data[off] as usize;
        off += 1;
        if clen == 0 || data.len() < off + clen {
            return Err("truncated table (language code)".into());
        }
        let c = data[off..off + clen]
            .iter()
            .map(|b| *b as char)
            .collect::<String>();
        off += clen;
        codes.push(c);
    }
    if codes.len() != codes.iter().collect::<BTreeSet<_>>().len() {
        return Err("duplicate language codes".into());
    }
    let n_entries = read_u32(data, &mut off)? as usize;
    let mut cols: Vec<HashMap<String, String>> = (0..n_langs).map(|_| HashMap::new()).collect();
    for _ in 0..n_entries {
        let len = read_u32(data, &mut off)? as usize;
        if data.len() < off + len {
            return Err("truncated table (msgid)".into());
        }
        let msgid = std::str::from_utf8(&data[off..off + len])
            .map_err(|_| "msgid is not UTF-8".to_string())?
            .to_owned();
        off += len;
        for col in &mut cols {
            let tlen = read_u32(data, &mut off)? as usize;
            if data.len() < off + tlen {
                return Err("truncated table (translation)".into());
            }
            if tlen > 0 {
                let t = std::str::from_utf8(&data[off..off + tlen])
                    .map_err(|_| "translation is not UTF-8".to_string())?;
                col.insert(msgid.clone(), t.to_owned());
            }
            off += tlen;
        }
    }
    Ok(codes.into_iter().zip(cols).collect())
}

/// Serialize the columns (any order) into the table's bytes: entries sorted
/// by msgid so a regeneration is byte-stable.
fn serialize_table(cols: &[(String, LangColumn)]) -> Vec<u8> {
    let mut entries: BTreeSet<String> = BTreeSet::new();
    for (_, m) in cols {
        entries.extend(m.keys().cloned());
    }
    let mut b = Vec::with_capacity(6 + 4 + cols.len() * 3 + 4);
    b.extend_from_slice(I18N_TABLE_MAGIC);
    b.extend_from_slice(&(cols.len() as u32).to_le_bytes());
    for (code, _) in cols {
        let cb = code.as_bytes();
        b.push(cb.len() as u8); // codes are variable-length ("fil" is 3 bytes)
        b.extend_from_slice(cb);
    }
    b.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for m in &entries {
        b.extend_from_slice(&(m.len() as u32).to_le_bytes());
        b.extend_from_slice(m.as_bytes());
        for (_, map) in cols {
            let t = map.get(m).map(String::as_str).unwrap_or("");
            b.extend_from_slice(&(t.len() as u32).to_le_bytes());
            b.extend_from_slice(t.as_bytes());
        }
    }
    b
}

/// Every string literal of every crate's `src`, plus the concatenation of
/// those sources with continuations and named holes normalized (the text the
/// `.po` tool searches when a template's holes are named in the source).
fn i18n_source_texts(root: &Path) -> Result<(Vec<String>, String), String> {
    let crates_dir = root.join("crates");
    let mut files = BTreeSet::new();
    for e in std::fs::read_dir(&crates_dir).map_err(|e| format!("crates/: {e}"))? {
        let crate_dir = e.map_err(|e| e.to_string())?.path();
        for sub in ["src", "tests", "examples", "benches"] {
            let dir = crate_dir.join(sub);
            if dir.is_dir() {
                collect_rs(&dir, &mut files)?;
            }
        }
    }
    let mut lits = Vec::new();
    let mut hay = String::new();
    for f in &files {
        let code = read(f)?;
        hay.push_str(&code);
        hay.push('\n');
        lits.extend(rust_string_literals(&code));
    }
    Ok((lits, normalize_holes(&strip_line_continuations(&hay))))
}

/// Is this `.po` msgid one the RUST side can look up (see the section
/// header)? The cheap tests come first: the haystack scan runs only for a
/// msgid no literal carries, so it stays few (the sources are large). A
/// superset by design: a msgid that stands in the sources but is never
/// actually handed to `tr` costs its translations in the table only — which
/// is exactly what today's per-language tables already carry.
fn is_rust_side(m: &str, lits: &BTreeSet<String>, hay: &str) -> bool {
    if lits.contains(m) {
        return true;
    }
    let n = normalize_holes(m);
    if n != m && lits.contains(&n) {
        return true;
    }
    if I18N_EXTRA.contains(&m) {
        return true;
    }
    let e = po_escape(m);
    if hay.contains(&format!("\"{e}\"")) {
        return true;
    }
    if n != m && hay.contains(&format!("\"{}\"", po_escape(&n))) {
        return true;
    }
    false
}

/// The table as the `.po` files say it should be: one column per language,
/// each holding that file's (Rust-side) msgid → msgstr.
fn i18n_expected_columns(root: &Path) -> Result<Vec<(String, LangColumn)>, String> {
    let gui = root.join("crates").join("rl-gui");
    let (lits, hay) = i18n_source_texts(root)?;
    let lits: BTreeSet<String> = lits.into_iter().collect();
    let mut parsed: Vec<(String, HashMap<String, String>)> = Vec::with_capacity(I18N_LANGS.len());
    let mut union = BTreeSet::new();
    for l in I18N_LANGS {
        let p = gui
            .join("lang")
            .join(l)
            .join("LC_MESSAGES")
            .join("rl-gui.po");
        let src = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        let map = parse_po(&src);
        union.extend(map.keys().cloned());
        parsed.push((l.to_owned(), map));
    }
    // The Rust-side set is computed ONCE over the union: the haystack scan
    // is the expensive part, and the 25 files share one msgid set.
    let rust_side: BTreeSet<String> = union
        .into_iter()
        .filter(|m| is_rust_side(m, &lits, &hay))
        .collect();
    Ok(parsed
        .into_iter()
        .map(|(l, map)| {
            let mut m = HashMap::with_capacity(map.len());
            for (k, v) in map {
                if rust_side.contains(&k) {
                    m.insert(k, v);
                }
            }
            (l, m)
        })
        .collect())
}

/// `cargo xtask i18n-table check`: the embedded table and the `.po` files
/// agree on every Rust-side msgid in every language.
pub fn i18n_table_check() -> Result<(), String> {
    let root = paths::repo_root()?;
    i18n_table_check_at(&root)
}

/// The check against an explicit repo root (the tests run it on fixtures).
pub(crate) fn i18n_table_check_at(root: &Path) -> Result<(), String> {
    let lang = root.join("crates").join("rl-gui").join("lang");
    if !lang.is_dir() {
        // No GUI crate in this tree (a test probe workspace) — nothing to
        // agree with the `.po` files.
        return Ok(());
    }
    let p = lang.join("rust-table.bin");
    let data = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    let actual = parse_table(&data)?;
    let expected = i18n_expected_columns(root)?;
    let mut errs: Vec<String> = Vec::new();
    let act_codes: BTreeSet<&str> = actual.iter().map(|(c, _)| c.as_str()).collect();
    let exp_codes: BTreeSet<&str> = expected.iter().map(|(c, _)| c.as_str()).collect();
    for c in exp_codes.difference(&act_codes) {
        errs.push(format!("missing column for language `{c}`"));
    }
    for c in act_codes.difference(&exp_codes) {
        errs.push(format!("unexpected column for language `{c}`"));
    }
    for (code, exp) in &expected {
        let Some(act) = actual.iter().find(|(c, _)| c == code) else {
            continue;
        };
        let (mut n_missing, mut n_extra, mut n_diff) = (0usize, 0usize, 0usize);
        let (mut ex_missing, mut ex_extra, mut ex_diff) = (None, None, None);
        for (m, t) in exp {
            match act.1.get(m) {
                None => {
                    n_missing += 1;
                    if ex_missing.is_none() {
                        ex_missing = Some(m.clone());
                    }
                }
                Some(a) if a != t => {
                    n_diff += 1;
                    if ex_diff.is_none() {
                        ex_diff = Some(m.clone());
                    }
                }
                Some(_) => {}
            }
        }
        for m in act.1.keys() {
            if !exp.contains_key(m) {
                n_extra += 1;
                if ex_extra.is_none() {
                    ex_extra = Some(m.clone());
                }
            }
        }
        if n_missing | n_extra | n_diff > 0 {
            let mut ex = String::new();
            if let Some(m) = ex_missing {
                ex.push_str(&format!("\n  missing {m:?}"));
            }
            if let Some(m) = ex_extra {
                ex.push_str(&format!("\n  extra {m:?}"));
            }
            if let Some(m) = ex_diff {
                ex.push_str(&format!("\n  differs on {m:?}"));
            }
            errs.push(format!(
                "language `{code}`: {n_missing} missing, {n_extra} extra, {n_diff} differing{ex}"
            ));
        }
    }
    if errs.is_empty() {
        let entries = expected.iter().fold(BTreeSet::new(), |acc, (_, m)| {
            acc.into_iter().chain(m.keys().cloned()).collect()
        });
        println!(
            "rust-table.bin agrees with the 25 .po files ({} Rust-side msgids)",
            entries.len()
        );
        return Ok(());
    }
    Err(format!(
        "rust-table.bin drifts from the .po files ({} language(s) affected) — regenerate with `cargo xtask i18n-table write`:\n  {}",
        errs.len(),
        errs.join("\n  ")
    ))
}

/// `cargo xtask i18n-table write`: rebuild `rust-table.bin` from the `.po`
/// files and the sources.
pub fn i18n_table_write() -> Result<(), String> {
    let root = paths::repo_root()?;
    i18n_table_write_at(&root)
}

/// `write` against an explicit repo root (the tests run it on fixtures).
pub(crate) fn i18n_table_write_at(root: &Path) -> Result<(), String> {
    let cols = i18n_expected_columns(root)?;
    let bytes = serialize_table(&cols);
    let p = root
        .join("crates")
        .join("rl-gui")
        .join("lang")
        .join("rust-table.bin");
    std::fs::write(&p, &bytes).map_err(|e| format!("{}: {e}", p.display()))?;
    let entries = cols.iter().fold(BTreeSet::new(), |acc, (_, m)| {
        acc.into_iter().chain(m.keys().cloned()).collect()
    });
    println!(
        "rust-table.bin: {} Rust-side msgids × {} languages, {} bytes",
        entries.len(),
        cols.len(),
        bytes.len()
    );
    Ok(())
}

#[cfg(test)]
mod i18n_table_tests {
    use super::*;
    use std::path::PathBuf;

    /// A scratch repo root: an rl-gui with its 25 tiny `.po` files and one
    /// other crate whose source carries a core template.
    fn fixture(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d =
            std::env::temp_dir().join(format!("xtask-i18n-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(d.join("crates").join("rl-gui").join("src")).unwrap();
        std::fs::create_dir_all(d.join("crates").join("demo").join("src")).unwrap();
        std::fs::write(
            d.join("crates").join("rl-gui").join("src").join("lib.rs"),
            "pub const T: &str = \"Hello there\";\npub fn f() -> &'static str { T }\n",
        )
        .unwrap();
        std::fs::write(
            d.join("crates").join("demo").join("src").join("lib.rs"),
            "pub const C: &str = \"A core sentence {} went here\";\npub fn g() -> &'static str { C }\n",
        )
        .unwrap();
        for l in I18N_LANGS {
            let dir = d
                .join("crates")
                .join("rl-gui")
                .join("lang")
                .join(l)
                .join("LC_MESSAGES");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("rl-gui.po"),
                format!(
                    "# fixture, {l}\nmsgid \"\"\nmsgstr \"\"\n\"Language: {l}\\n\"\n\n#, fuzzy\nmsgid \"fuzzy text\"\nmsgstr \"skip me\"\n\nmsgctxt \"window\"\nmsgid \"Contexted\"\nmsgstr \"skip me too\"\n\nmsgid \"Slint only text\"\nmsgstr \"slint-only-{l}\"\n\nmsgid \"Hello there\"\nmsgstr \"hello-{l}\"\n\nmsgid \"A core sentence {{}} went here\"\nmsgstr \"core-{l}\"\n",
                ),
            )
            .unwrap();
        }
        d
    }

    /// The card's test of the check itself: a deliberately changed table
    /// entry must fail it.
    #[test]
    fn a_changed_table_entry_fails_the_check() {
        let d = fixture("changed");
        i18n_table_write_at(&d).expect("the fresh table passes");
        i18n_table_check_at(&d).expect("a freshly written table agrees with its .po files");
        let p = d
            .join("crates")
            .join("rl-gui")
            .join("lang")
            .join("rust-table.bin");
        let mut data = std::fs::read(&p).unwrap();
        let needle = b"hello-de";
        let pos = data
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("the de translation stands in the table");
        data[pos..pos + needle.len()].copy_from_slice(b"CHANGED-");
        std::fs::write(&p, &data).unwrap();
        let err = i18n_table_check_at(&d).expect_err("a changed table entry must fail the check");
        assert!(err.contains("differing"), "{err}");
        assert!(err.contains("de"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A `.po` file that drifts from the table (a changed translation, a new
    /// Rust-side entry) fails the check; `write` fixes both.
    #[test]
    fn a_po_drift_is_found_then_written_back() {
        let d = fixture("drift");
        i18n_table_write_at(&d).expect("a fresh table writes");
        i18n_table_check_at(&d).expect("a fresh table agrees with its .po files");
        // 1: a changed .po translation is drift
        let po = d
            .join("crates")
            .join("rl-gui")
            .join("lang")
            .join("it")
            .join("LC_MESSAGES")
            .join("rl-gui.po");
        let mut t = std::fs::read_to_string(&po).unwrap();
        t = t.replace("hello-it", "HELLO-IT-CHANGED");
        std::fs::write(&po, t).unwrap();
        let err =
            i18n_table_check_at(&d).expect_err("a changed .po translation must fail the check");
        assert!(err.contains("differing"), "{err}");
        // 2: a new .po entry the Rust side CAN look up (a source literal) is
        // missing from the table until it is regenerated
        let lib = d.join("crates").join("rl-gui").join("src").join("lib.rs");
        let mut src = std::fs::read_to_string(&lib).unwrap();
        src.push_str("pub const N: &str = \"New gui text\";\n");
        std::fs::write(&lib, src).unwrap();
        let mut t = std::fs::read_to_string(&po).unwrap();
        t.push_str("\nmsgid \"New gui text\"\nmsgstr \"testo-nuovo\"\n");
        std::fs::write(&po, t).unwrap();
        let err = i18n_table_check_at(&d)
            .expect_err("a new Rust-side msgid missing from the table must fail the check");
        assert!(err.contains("missing"), "{err}");
        i18n_table_write_at(&d).expect("write fixes the drift");
        i18n_table_check_at(&d).expect("the regenerated table agrees");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An entry a language LACKS stays absent in its column (a missing
    /// translation is an English fallback, not drift).
    #[test]
    fn a_missing_translation_is_not_drift() {
        let d = fixture("absent");
        i18n_table_write_at(&d).unwrap();
        let po = d
            .join("crates")
            .join("rl-gui")
            .join("lang")
            .join("ja")
            .join("LC_MESSAGES")
            .join("rl-gui.po");
        let mut t = std::fs::read_to_string(&po).unwrap();
        t = t.replace("msgstr \"core-ja\"", "msgstr \"\"");
        std::fs::write(&po, t).unwrap();
        i18n_table_check_at(&d)
            .expect_err("the table still carries core-ja; the .po no longer does");
        i18n_table_write_at(&d).unwrap();
        i18n_table_check_at(&d).expect("an empty msgstr is dropped from the table, not an error");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_fresh_table_round_trips() {
        let d = fixture("round");
        i18n_table_write_at(&d).unwrap();
        let p = d
            .join("crates")
            .join("rl-gui")
            .join("lang")
            .join("rust-table.bin");
        let data = std::fs::read(&p).unwrap();
        let cols = parse_table(&data).expect("the fresh table parses");
        assert_eq!(cols.len(), I18N_LANGS.len());
        let de = cols.iter().find(|(c, _)| c == "de").expect("de column");
        assert_eq!(
            de.1.get("Hello there").map(String::as_str),
            Some("hello-de")
        );
        assert_eq!(
            de.1.get("A core sentence {} went here").map(String::as_str),
            Some("core-de")
        );
        // the Slint-only msgid has no Rust-side space in the table
        assert!(!de.1.contains_key("Slint only text"));
        // byte-stable: a second write gives identical bytes
        let again = serialize_table(&cols);
        assert_eq!(again, data);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_bad_magic_or_truncation_fails() {
        assert!(parse_table(b"NOTATABLE").is_err());
        let good = serialize_table(&[(
            "de".to_owned(),
            [("x".to_owned(), "y".to_owned())].into_iter().collect(),
        )]);
        assert!(parse_table(&good[..good.len() - 1]).is_err(), "truncated");
        assert!(parse_table(&good[1..]).is_err(), "bad magic");
    }

    #[test]
    fn the_po_parser_skips_fuzzy_context_and_empty() {
        let t = parse_po(
            "#,\n#, fuzzy\nmsgid \"fuzzy\"\nmsgstr \"x\"\n\nmsgctxt \"c\"\nmsgid \"ctx\"\nmsgstr \"y\"\n\nmsgid \"\"\nmsgstr \"header\"\n\nmsgid \"ok\"\nmsgstr \"\"\n\nmsgid \"good\"\nmsgstr \"gut\"\n",
        );
        assert_eq!(t.len(), 1);
        assert_eq!(t.get("good").map(String::as_str), Some("gut"));
    }

    #[test]
    fn literals_skip_comments_and_keep_quotes() {
        let src = r##"
            // a comment with "quotes" and a fake r#
            /* block with "more" and
               nested /* inner */ text */
            const A: &str = "real \"escaped\" and \n newline";
            const B: &str = r#"raw # "with" quotes"#;
            const C: &str = "url https://x // not a comment";
            const D: &str = "first \
                second";
        "##;
        let lits = rust_string_literals(src);
        let set: BTreeSet<&str> = lits.iter().map(String::as_str).collect();
        assert!(set.contains("real \"escaped\" and \n newline"), "{set:?}");
        assert!(set.contains("raw # \"with\" quotes"), "{set:?}");
        assert!(set.contains("url https://x // not a comment"), "{set:?}");
        assert!(set.contains("first second"), "{set:?}");
        assert!(!set.contains("quotes"), "{set:?}");
    }

    #[test]
    fn holes_normalize_like_the_po_tool() {
        assert_eq!(
            normalize_holes("All mints of {asset} are used"),
            "All mints of {} are used"
        );
        assert_eq!(normalize_holes("{a.b} and {n:>5}"), "{} and {}");
        assert_eq!(
            normalize_holes("positional {} stays"),
            "positional {} stays"
        );
        assert_eq!(normalize_holes("unbalanced {name"), "unbalanced {name");
    }
}

#[cfg(test)]
mod lock_tests {
    use super::{VECTORS_LOCK, lock_unchanged};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let st = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "lock-test")
            .env("GIT_AUTHOR_EMAIL", "lock@test")
            .env("GIT_COMMITTER_NAME", "lock-test")
            .env("GIT_COMMITTER_EMAIL", "lock@test")
            .status()
            .expect("git runs");
        assert!(st.success(), "git {args:?} failed in {}", dir.display());
    }

    /// A scratch repo on `main` whose one commit holds no LOCK file.
    fn repo(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d =
            std::env::temp_dir().join(format!("xtask-lock-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("README"), "x\n").unwrap();
        git(&d, &["init", "-q", "-b", "main"]);
        git(&d, &["add", "-A"]);
        git(&d, &["commit", "-q", "-m", "base"]);
        d
    }

    fn write_lock(d: &Path, text: &str) {
        std::fs::create_dir_all(d.join("test-vectors")).unwrap();
        std::fs::write(d.join(VECTORS_LOCK), text).unwrap();
    }

    /// P6-V38 (finding 070 item 2): no LOCK file is an error, not an empty
    /// value that equals an empty base.
    #[test]
    fn a_missing_lock_file_is_an_error() {
        let d = repo("missing");
        let err = lock_unchanged(&d, "P6-X").expect_err("a missing LOCK must fail");
        assert!(err.contains(VECTORS_LOCK), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// P6-V38 (finding 070 item 2): a base copy `git show` cannot read
    /// (shallow clone, wrong base) is an error too; an empty LOCK on disk
    /// used to equal the failed show's empty string.
    #[test]
    fn a_failed_git_show_of_the_base_lock_is_an_error() {
        let d = repo("noshow");
        write_lock(&d, "");
        let err = lock_unchanged(&d, "P6-X").expect_err("a failed git show must fail");
        assert!(err.contains("base copy"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The ordinary card: the LOCK on disk equals its base copy and passes.
    #[test]
    fn an_unchanged_lock_passes() {
        let d = repo("same");
        write_lock(&d, "00  test-vectors/x\n");
        git(&d, &["add", "-A"]);
        git(&d, &["commit", "-q", "-m", "lock"]);
        assert_eq!(lock_unchanged(&d, "P6-X"), Ok(()));
        let _ = std::fs::remove_dir_all(&d);
    }
}
