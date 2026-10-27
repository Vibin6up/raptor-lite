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
/// outside the card's globs unseen (P0-01-R F5). Build output under any
/// `target/` directory is excluded.
pub fn changed_files(root: &Path) -> Result<BTreeSet<String>, String> {
    let mut set = BTreeSet::new();
    let base = merge_base(root);
    let out = paths::git(root, &["diff", "--name-only", &base])?;
    for line in out.lines() {
        let l = line.trim();
        if !l.is_empty() {
            set.insert(l.replace('\\', "/"));
        }
    }
    // `--exclude-standard` alone hides gitignored files; `--ignored` alone
    // hides non-ignored ones — enumerate both.
    let listings: [&[&str]; 2] = [
        &["ls-files", "--others", "--exclude-standard"],
        &["ls-files", "--others", "--ignored", "--exclude-standard"],
    ];
    for args in listings {
        let out = paths::git(root, args)?;
        for line in out.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with(".git/") {
                continue;
            }
            let l = l.replace('\\', "/");
            if l.split('/').any(|seg| seg == "target") {
                continue; // build output
            }
            set.insert(l);
        }
    }
    Ok(set)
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
/// egg); every other file must match a declared glob.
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

/// No NEW ignored tests / todo markers vs the merge base with `main`
/// (PLAN §9.5 G0). Counted in EVERY changed text file — not just `*.rs` —
/// so a card cannot smuggle markers into a compiled crate via `include!()`
/// of a non-.rs file it self-globs (P0-01-R F4). For card P0-06 only, NEW
/// `unimplemented!()` markers are allowed: that card is the single
/// authorized exception to the no-`unimplemented!()` rule (AGENTS.md
/// rule 2), every body is tracked in `docs/spec/P1-CHECKLIST.md`, and once
/// P0-06 merges to `main` the stubs are the baseline for all later diffs —
/// so no downstream card needs the exception. The ignore and todo markers
/// stay hard-banned for every card. Tokens are assembled from split
/// literals so this file never contains the raw markers (it would trip its
/// own check).
pub fn ignore_diff(root: &Path, card: Option<&str>) -> Result<(), String> {
    let tokens: [(&str, String); 3] = [
        ("ignore", format!("{}{}", "#[", "ignore]")),
        ("todo", format!("{}{}", "todo", "!(")),
        ("unimp", format!("{}{}", "unimplemented", "!(")),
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
        for (name, tok) in &tokens {
            if *name == "unimp" && card == Some("P0-06") {
                continue;
            }
            let c = cur.matches(tok.as_str()).count();
            let bc = b.matches(tok.as_str()).count();
            if c > bc {
                bad.push(format!("{f}: `{tok}` added ({bc} → {c})"));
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

fn collect_rs(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<(), String> {
    for e in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        let p = e.path();
        let ft = e.file_type().map_err(|e| e.to_string())?;
        if ft.is_dir() {
            collect_rs(&p, out)?;
        } else if p.extension().map(|x| x == "rs").unwrap_or(false) {
            out.push(p);
        }
    }
    Ok(())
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
        let mut rs = Vec::new();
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
            rs.push(build_rs);
        }
        rs.sort();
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
                let cleaned = line.replace("forbid(unsafe_code)", "");
                if cleaned.contains("unsafe") {
                    return Err(format!(
                        "{rel}:{}: `unsafe` token outside crates/rl-ghostrider/src/ffi.rs (PLAN §9.6): {}",
                        i + 1,
                        line.trim()
                    ));
                }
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
                if !text.contains("forbid(unsafe_code)") {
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
