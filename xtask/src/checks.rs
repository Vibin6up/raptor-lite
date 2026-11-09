//! Gate checks: deps-check, unsafe-check, owned-check, ignore/todo drift,
//! vectors lock/check (PLAN §9.5–§9.6, §9.2).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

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
    let tokens: [(&str, &[&str]); 3] = [
        ("ignore", &["#[", "ignore", "]"]),
        ("todo", &["todo", "!", "("]),
        ("unimp", &["unimplemented", "!", "("]),
    ];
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
/// `forbid` (PLAN §9.6; Michael 11-09, S0b): Slint's generated code opts out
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

/// The rules that come with rl-gui's `deny` attribute (S0b): its build.rs
/// calls `slint_build::compile` and does nothing else on the side, and no
/// hand-written rl-gui file pulls code in with `include!()` (Slint's own
/// `include_modules!()` is the one way generated code enters the crate).
/// Returns one message per violation.
pub(crate) fn rl_gui_violations(build_rs: Option<&str>, files: &[(String, String)]) -> Vec<String> {
    let code = |l: &str| -> String { l.split("//").next().unwrap_or("").replace(' ', "") };
    let mut out = Vec::new();
    if let Some(b) = build_rs {
        let body: Vec<String> = b.lines().map(code).collect();
        if !body.iter().any(|l| l.contains("slint_build::compile")) {
            out.push(
                "crates/rl-gui/build.rs: must call slint_build::compile (PLAN §9.6, S0b)"
                    .to_string(),
            );
        }
        for (i, l) in body.iter().enumerate() {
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
/// (vector cards). An owned-but-changed LOCK must still self-check.
pub fn lock_unchanged(root: &Path, card: &str) -> Result<(), String> {
    let current = std::fs::read(root.join(VECTORS_LOCK)).unwrap_or_default();
    // Merge base, not the main tip (P0-01-R F6): a branch behind main must not
    // be accused of changing the LOCK via main-only commits.
    let base = merge_base(root);
    let baseline = paths::git(root, &["show", &format!("{base}:test-vectors/LOCK.sha256")])
        .unwrap_or_default();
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
    use super::{count_pattern, declared_target_paths, rl_gui_violations, vectors_files};
    use crate::toml;

    /// Marker tokens are assembled at runtime from fragments so this file
    /// stays marker-free (it is a changed *.rs file and must not trip its
    /// own ignore/todo drift check — same convention as the token table in
    /// `ignore_diff` above).
    fn joined(frags: &[&str]) -> String {
        frags.concat()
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
}
