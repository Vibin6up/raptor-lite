//! Glob matching for `.cards/<ID>.owns` patterns.
//!
//! Path segments match exactly, or via `*` (any run of characters within one
//! segment), `?` (one character), or a whole `**` segment (any number of
//! segments, including zero). Paths use `/` separators.

pub fn match_(pattern: &str, path: &str) -> bool {
    let p: Vec<&str> = pattern.split('/').collect();
    let f: Vec<&str> = path.split('/').collect();
    rec(&p, 0, &f, 0)
}

fn rec(p: &[&str], pi: usize, f: &[&str], fi: usize) -> bool {
    if pi == p.len() {
        return fi == f.len();
    }
    if p[pi] == "**" {
        for skip in 0..=(f.len() - fi) {
            if rec(p, pi + 1, f, fi + skip) {
                return true;
            }
        }
        return false;
    }
    if fi == f.len() {
        return false;
    }
    seg_match(p[pi], f[fi]) && rec(p, pi + 1, f, fi + 1)
}

fn seg_match(pat: &str, seg: &str) -> bool {
    smatch(pat.as_bytes(), seg.as_bytes())
}

/// Classic glob: `*` matches any run, `?` matches one character.
fn smatch(p: &[u8], s: &[u8]) -> bool {
    if p.is_empty() {
        return s.is_empty();
    }
    match p[0] {
        b'*' => smatch(&p[1..], s) || (!s.is_empty() && smatch(p, &s[1..])),
        b'?' => !s.is_empty() && smatch(&p[1..], &s[1..]),
        c => !s.is_empty() && c == s[0] && smatch(&p[1..], &s[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::match_;

    #[test]
    fn exact() {
        assert!(match_("Cargo.toml", "Cargo.toml"));
        assert!(!match_("Cargo.toml", "xtask/Cargo.toml"));
    }

    #[test]
    fn single_star_per_segment() {
        assert!(match_("crates/*/Cargo.toml", "crates/rl-core/Cargo.toml"));
        assert!(!match_("crates/*/Cargo.toml", "crates/rl-core/src/lib.rs"));
        assert!(match_(
            "crates/rl-spv/src/bin/*.rs",
            "crates/rl-spv/src/bin/gen_checkpoints.rs"
        ));
    }

    #[test]
    fn double_star_spans_segments() {
        assert!(match_("docs/spec/**/*.md", "docs/spec/01-networks.md"));
        assert!(match_("crates/**", "crates/rl-gui/ui/app.slint"));
        assert!(!match_("crates/**", "xtask/src/main.rs"));
    }

    #[test]
    fn question_mark() {
        assert!(match_(
            "docs/adr/ADR-????-????????.md",
            "docs/adr/ADR-0001-layering.md"
        ));
        assert!(!match_(
            "docs/adr/ADR-????-????????.md",
            "docs/adr/ADR-0100-x.md"
        ));
    }
}
