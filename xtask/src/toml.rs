//! Minimal TOML subset parser — just enough to read this repo's Cargo.toml
//! files and deps-allowlist.toml: `[a.b.c]` headers, `key = value` where value
//! is a string, bool, bare number, (multi-line) array, or inline table, and
//! `#` comments. No multi-line strings, no dotted keys, no `[[array-of-tables]]`
//! — if a file ever needs those, extend this parser in a card that owns xtask/.

use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub enum Val {
    Str(String),
    Bool(bool),
    // Bare numbers (e.g. `rust-version = 193`): parsed and preserved; no
    // consumer yet in P0-01 — later cards read it.
    #[allow(dead_code)]
    Num(String),
    Arr(Vec<Val>),
    Tab(BTreeMap<String, Val>),
}

pub type Doc = BTreeMap<String, Val>;

impl Val {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Val::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_tab(&self) -> Option<&BTreeMap<String, Val>> {
        match self {
            Val::Tab(t) => Some(t),
            _ => None,
        }
    }
    pub fn as_arr(&self) -> Option<&[Val]> {
        match self {
            Val::Arr(a) => Some(a),
            _ => None,
        }
    }
    /// Array of strings (members, features).
    pub fn as_str_arr(&self) -> Option<Vec<String>> {
        self.as_arr().map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
    }
    /// Raw numeric literal (e.g. `rust-version`, bare versions).
    #[allow(dead_code)]
    pub fn as_num(&self) -> Option<&str> {
        match self {
            Val::Num(n) => Some(n),
            _ => None,
        }
    }
}

/// Cut a trailing `# comment` that is outside a string.
fn strip_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut esc = false;
    for (i, ch) in line.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match ch {
            '"' => in_str = !in_str,
            '\\' if in_str => esc = true,
            '#' if !in_str => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Net bracket/brace depth change outside strings.
fn bracket_delta(s: &str) -> i32 {
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for ch in s.chars() {
        if esc {
            esc = false;
            continue;
        }
        match ch {
            '"' => in_str = !in_str,
            '\\' if in_str => esc = true,
            '[' | '{' if !in_str => depth += 1,
            ']' | '}' if !in_str => depth -= 1,
            _ => {}
        }
    }
    depth
}

fn parse_string(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    if b.len() < 2 || b.first() != Some(&b'"') || b.last() != Some(&b'"') {
        return Err(format!("bad string literal: {s}"));
    }
    let inner = &s[1..s.len() - 1];
    let mut out = String::new();
    let mut esc = false;
    for ch in inner.chars() {
        if esc {
            out.push(ch);
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else {
            out.push(ch);
        }
    }
    if esc {
        return Err(format!("dangling escape in string: {s}"));
    }
    Ok(out)
}

/// Split on `sep` at top level (outside strings and brackets).
fn split_top_level(s: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for ch in s.chars() {
        if esc {
            esc = false;
            cur.push(ch);
            continue;
        }
        match ch {
            '"' => {
                in_str = !in_str;
                cur.push(ch);
            }
            '\\' if in_str => {
                esc = true;
                cur.push(ch);
            }
            '[' | '{' if !in_str => {
                depth += 1;
                cur.push(ch);
            }
            ']' | '}' if !in_str => {
                depth -= 1;
                cur.push(ch);
            }
            c if c == sep && depth == 0 && !in_str => {
                let t = cur.trim().to_string();
                if !t.is_empty() {
                    out.push(t);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let t = cur.trim().to_string();
    if !t.is_empty() {
        out.push(t);
    }
    out
}

pub fn parse_value(s: &str) -> Result<Val, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty value".into());
    }
    match s.as_bytes()[0] {
        b'"' => Ok(Val::Str(parse_string(s)?)),
        b'[' => {
            let inner = s
                .strip_prefix('[')
                .and_then(|x| x.strip_suffix(']'))
                .ok_or_else(|| format!("unbalanced array: {s}"))?;
            let items = split_top_level(inner, ',');
            items
                .into_iter()
                .map(|item| parse_value(&item))
                .collect::<Result<Vec<Val>, String>>()
                .map(Val::Arr)
        }
        b'{' => {
            let inner = s
                .strip_prefix('{')
                .and_then(|x| x.strip_suffix('}'))
                .ok_or_else(|| format!("unbalanced inline table: {s}"))?;
            let mut tab = BTreeMap::new();
            for item in split_top_level(inner, ',') {
                let Some(eq) = item.find('=') else {
                    return Err(format!("inline table entry without `=`: {item}"));
                };
                let key = item[..eq].trim().to_string();
                tab.insert(key, parse_value(&item[eq + 1..])?);
            }
            Ok(Val::Tab(tab))
        }
        _ => {
            if s == "true" {
                Ok(Val::Bool(true))
            } else if s == "false" {
                Ok(Val::Bool(false))
            } else {
                Ok(Val::Num(s.to_string()))
            }
        }
    }
}

fn insert_at(doc: &mut Doc, path: &[String], key: &str, val: Val) -> Result<(), String> {
    let mut t = doc;
    for seg in path {
        let entry = t
            .get_mut(seg)
            .ok_or_else(|| format!("TOML: missing section `{seg}`"))?;
        let tab = entry
            .as_tab_mut_inner()
            .ok_or_else(|| format!("TOML: `{seg}` is not a table"))?;
        t = tab;
    }
    t.insert(key.to_string(), val);
    Ok(())
}

impl Val {
    /// Interior access used by the parser (not part of the public shape).
    pub fn as_tab_mut_inner(&mut self) -> Option<&mut BTreeMap<String, Val>> {
        match self {
            Val::Tab(t) => Some(t),
            _ => None,
        }
    }
}

pub fn parse(text: &str) -> Result<Doc, String> {
    let mut doc: Doc = BTreeMap::new();
    let mut path: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut depth = 0i32;

    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if depth == 0 && line.is_empty() {
            continue;
        }
        buf.push_str(line);
        buf.push(' ');
        depth += bracket_delta(line);
        if depth > 0 {
            continue; // array/inline table continues on the next line(s)
        }
        if depth < 0 {
            return Err(format!("unbalanced closing bracket near: {line}"));
        }
        let logical = buf.trim().to_string();
        buf.clear();
        if logical.is_empty() {
            continue;
        }
        if let Some(section) = logical.strip_prefix('[') {
            if section.starts_with('[') {
                return Err("array-of-tables [[...]] is not supported by this parser".into());
            }
            let name = section.trim_end_matches(']').trim().to_string();
            path = name.split('.').map(str::trim).map(String::from).collect();
            let mut t = &mut doc;
            for seg in &path {
                if !t.contains_key(seg) {
                    t.insert(seg.clone(), Val::Tab(BTreeMap::new()));
                }
                let entry = t
                    .get_mut(seg)
                    .ok_or_else(|| format!("TOML: missing section {seg}"))?;
                let tab = entry
                    .as_tab_mut_inner()
                    .ok_or_else(|| format!("TOML: `{seg}` is not a table"))?;
                t = tab;
            }
        } else {
            let Some(eq) = logical.find('=') else {
                return Err(format!("expected `key = value`, got: {logical}"));
            };
            let key = logical[..eq].trim().to_string();
            if key.is_empty() {
                return Err(format!("empty key in: {logical}"));
            }
            let val = parse_value(&logical[eq + 1..])?;
            insert_at(&mut doc, &path, &key, val)?;
        }
    }
    if depth != 0 {
        return Err("unbalanced opening bracket at end of file".into());
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_and_values() {
        let doc = parse(
            r#"
# comment
[workspace]
members = [
    "crates/rl-core",
    "xtask",
]

[workspace.dependencies]
tokio = "1.54"
bitcoin = { version = "0.32", features = ["bip32", "hashes"] }
dash-pkc = { version = "=0.2.0-beta", features = ["bls", "portable"] }
plain = true
num = 2024
"#,
        )
        .unwrap();
        let ws = doc.get("workspace").and_then(|v| v.as_tab()).unwrap();
        let members = ws.get("members").and_then(|v| v.as_str_arr()).unwrap();
        assert_eq!(members, vec!["crates/rl-core", "xtask"]);
        let deps = ws.get("dependencies").and_then(|v| v.as_tab()).unwrap();
        assert_eq!(deps.get("tokio").and_then(|v| v.as_str()), Some("1.54"));
        let btc = deps.get("bitcoin").and_then(|v| v.as_tab()).unwrap();
        assert_eq!(btc.get("version").and_then(|v| v.as_str()), Some("0.32"));
        assert_eq!(
            btc.get("features").and_then(|v| v.as_str_arr()).unwrap(),
            vec!["bip32", "hashes"]
        );
        let pkc = deps.get("dash-pkc").and_then(|v| v.as_tab()).unwrap();
        assert_eq!(
            pkc.get("version").and_then(|v| v.as_str()),
            Some("=0.2.0-beta")
        );
        assert_eq!(deps.get("num").and_then(|v| v.as_num()), Some("2024"));
    }

    #[test]
    fn hash_inside_string_survives() {
        let doc = parse(r#"v = "abc # not a comment""#).unwrap();
        assert_eq!(
            doc.get("v").and_then(|v| v.as_str()),
            Some("abc # not a comment")
        );
    }
}
