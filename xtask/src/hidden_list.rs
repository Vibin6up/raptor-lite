//! `cargo xtask hidden-list <blocks dir> <list end height>` (P6-X123): the
//! mainnet heights whose blocks hold a transaction Core never puts into a
//! filtered block (a future or an asset transaction: v3, types 7..=10).
//!
//! Reads Core's `blk*.dat` files, one file at a time and read-only, so it
//! runs beside a running node. A block's height comes from its type-5
//! coinbase payload; the blocks before those existed get theirs from the
//! previous-block hash, counted from the genesis block (or from a parent whose
//! height is known). The run fails when any height `0..=list end` is missing.
//! A stale block's height may land in the list: that only costs one more
//! block read. Output: `crates/rl-core/src/hidden_heights_mainnet.bin`,
//! LEB128 deltas from height 0.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crate::sha256::{hex, sha256};

/// Mainnet message magic in front of every block on disk (`"rtm."`).
const MAGIC: [u8; 4] = [0x72, 0x74, 0x6d, 0x2e];

/// Where the list is written, below the repo root.
const OUT: &str = "crates/rl-core/src/hidden_heights_mainnet.bin";

/// Past this a number is no block height (it bounds the memory a broken
/// coinbase can ask for).
const MAX_HEIGHT: u64 = 100_000_000;

/// A block whose coinbase names no height.
struct Nameless {
    id: [u8; 32],
    hidden: bool,
}

/// A block as the list needs it.
struct Block {
    prev: [u8; 32],
    /// The type-5 coinbase payload's height.
    height: Option<u64>,
    hidden: bool,
}

/// What the block files hold.
#[derive(Default)]
struct Found {
    blocks: u64,
    /// The heights there is a block for.
    heights: Vec<bool>,
    hits: BTreeSet<u64>,
    /// Blocks without a type-5 coinbase, by the block they build on.
    nameless: HashMap<[u8; 32], Vec<Nameless>>,
    nameless_count: u64,
    /// The blocks whose coinbase names the height (a nameless block may build
    /// on one).
    ids: HashMap<[u8; 32], u64>,
}

impl Found {
    fn seen(&mut self, height: u64) -> Result<(), String> {
        let i = usize::try_from(height)
            .ok()
            .filter(|_| height <= MAX_HEIGHT)
            .ok_or_else(|| format!("height {height}: out of range"))?;
        if i >= self.heights.len() {
            self.heights.resize(i + 1, false);
        }
        if let Some(h) = self.heights.get_mut(i) {
            *h = true;
        }
        Ok(())
    }

    fn add(&mut self, raw: &[u8]) -> Result<(), String> {
        let block = parse(raw).ok_or("a block that does not parse")?;
        self.blocks += 1;
        let id = sha256(&sha256(raw.get(..80).unwrap_or_default()));
        match block.height {
            Some(h) => {
                self.seen(h)?;
                self.ids.insert(id, h);
                if block.hidden {
                    self.hits.insert(h);
                }
            }
            None => {
                self.nameless_count += 1;
                self.nameless.entry(block.prev).or_default().push(Nameless {
                    id,
                    hidden: block.hidden,
                });
            }
        }
        Ok(())
    }

    /// Give the blocks without a type-5 coinbase their heights: from the
    /// genesis block up, and from every parent whose height is known. Returns
    /// how many got one.
    fn name_the_rest(&mut self) -> Result<u64, String> {
        let mut next: Vec<([u8; 32], u64)> = vec![([0u8; 32], 0)];
        let known: Vec<([u8; 32], u64)> = self
            .nameless
            .keys()
            .filter_map(|prev| self.ids.get(prev).map(|h| (*prev, h + 1)))
            .collect();
        next.extend(known);
        let mut named = 0u64;
        while let Some((prev, height)) = next.pop() {
            for b in self.nameless.remove(&prev).unwrap_or_default() {
                self.seen(height)?;
                if b.hidden {
                    self.hits.insert(height);
                }
                named += 1;
                next.push((b.id, height + 1));
            }
        }
        Ok(named)
    }
}

/// A byte cursor; every read is checked.
struct Cur<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let s = self.b.get(self.at..end)?;
        self.at = end;
        Some(s)
    }

    fn le(&mut self, n: usize) -> Option<u64> {
        Some(
            self.take(n)?
                .iter()
                .rev()
                .fold(0u64, |v, b| (v << 8) | u64::from(*b)),
        )
    }

    /// A CompactSize.
    fn size(&mut self) -> Option<u64> {
        match self.le(1)? {
            253 => self.le(2),
            254 => self.le(4),
            255 => self.le(8),
            n => Some(n),
        }
    }

    /// A length-prefixed byte string.
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = usize::try_from(self.size()?).ok()?;
        self.take(n)
    }
}

/// A whole block; `None` unless it parses to its last byte.
fn parse(raw: &[u8]) -> Option<Block> {
    let mut c = Cur { b: raw, at: 0 };
    c.take(4)?;
    let prev: [u8; 32] = c.take(32)?.try_into().ok()?;
    c.take(44)?;
    let mut height = None;
    let mut hidden = false;
    for t in 0..c.size()? {
        let version = c.le(2)?;
        let kind = c.le(2)?;
        for _ in 0..c.size()? {
            c.take(36)?;
            c.bytes()?;
            c.take(4)?;
        }
        for _ in 0..c.size()? {
            c.take(8)?;
            c.bytes()?;
        }
        c.take(4)?;
        if version == 3 && kind != 0 {
            let payload = c.bytes()?;
            if t == 0 && kind == 5 {
                let mut p = Cur { b: payload, at: 2 };
                height = Some(p.le(4)?);
            }
            hidden |= (7..=10).contains(&kind);
        }
    }
    (c.at == raw.len()).then_some(Block {
        prev,
        height,
        hidden,
    })
}

/// Every block of one file. Core preallocates its files with zeros, and a
/// running node may be half way through a write at the end of the last one:
/// `last` takes such an end, any other file must hold whole blocks.
fn read_file(path: &Path, last: bool, found: &mut Found) -> Result<(), String> {
    let name = path.display();
    let b = fs::read(path).map_err(|e| format!("{name}: {e}"))?;
    let mut at = 0usize;
    while let Some(head) = b.get(at..at + 8) {
        if head.starts_with(&[0]) {
            at += 1;
            continue;
        }
        let mut c = Cur { b: head, at: 4 };
        let size = c.le(4).and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
        let raw = b.get(at + 8..at.saturating_add(8).saturating_add(size));
        let read = match raw {
            Some(raw) if head.starts_with(&MAGIC) && size >= 80 => found.add(raw),
            _ => Err("no block".to_string()),
        };
        match read {
            Ok(()) => at += 8 + size,
            Err(_) if last => return Ok(()),
            Err(e) => return Err(format!("{name}: {e} at byte {at}")),
        }
    }
    Ok(())
}

/// The heights as LEB128 deltas, the first from 0. `heights` ascends.
fn encode(heights: &[u64]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev = 0u64;
    for h in heights {
        let mut d = h - prev;
        prev = *h;
        while d > 0x7f {
            out.push((d & 0x7f) as u8 | 0x80);
            d >>= 7;
        }
        out.push(d as u8);
    }
    out
}

/// The `blk*.dat` files of `dir`, in order.
fn block_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for e in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = e.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        if name.is_some_and(|n| n.starts_with("blk") && n.ends_with(".dat")) {
            files.push(path);
        }
    }
    files.sort();
    if files.is_empty() {
        return Err(format!("{}: no blk*.dat files", dir.display()));
    }
    Ok(files)
}

/// The files' listed heights `<= end`, after the checks of the module doc,
/// with a line for the log.
fn list(dir: &Path, end: u64) -> Result<(Vec<u64>, String), String> {
    let files = block_files(dir)?;
    let mut found = Found::default();
    for (i, f) in files.iter().enumerate() {
        read_file(f, i + 1 == files.len(), &mut found)?;
    }
    let named = found.name_the_rest()?;
    let seen = |h: &u64| {
        usize::try_from(*h)
            .ok()
            .and_then(|i| found.heights.get(i).copied())
            .unwrap_or(false)
    };
    let mut missing = (0..=end).filter(|h| !seen(h));
    if let Some(first) = missing.next() {
        return Err(format!(
            "{} of the heights 0..={end} are not in the files, the first is {first}",
            missing.count() + 1
        ));
    }
    let heights: Vec<u64> = found.hits.range(..=end).copied().collect();
    let line = format!(
        "{} files, {} blocks; {} without a type-5 coinbase, {named} of them placed by the block \
         before, {} not placed",
        files.len(),
        found.blocks,
        found.nameless_count,
        found.nameless_count - named
    );
    Ok((heights, line))
}

/// `cargo xtask hidden-list <blocks dir> <list end height>`.
pub fn run(rest: &[String]) -> Result<(), String> {
    let (Some(dir), Some(end), None) = (rest.first(), rest.get(1), rest.get(2)) else {
        return Err("usage: cargo xtask hidden-list <blocks dir> <list end height>".into());
    };
    let end: u64 = end
        .parse()
        .map_err(|_| format!("list end height `{end}` is not a number"))?;
    let (heights, line) = list(Path::new(dir), end)?;
    let (Some(first), Some(last)) = (heights.first(), heights.last()) else {
        return Err("no block with a future or an asset transaction".into());
    };
    let bytes = encode(&heights);
    let out = crate::paths::repo_root()?.join(OUT);
    fs::write(&out, &bytes).map_err(|e| format!("{}: {e}", out.display()))?;
    println!("hidden-list: {line}");
    println!("hidden-list: {OUT}: {} bytes", bytes.len());
    println!("  LIST_END {end}");
    println!("  count    {}", heights.len());
    println!("  first    {first}");
    println!("  last     {last}");
    println!("  sha256   {}", hex(&sha256(&bytes)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tx(version: u16, kind: u16, payload: &[u8]) -> Vec<u8> {
        let mut t = Vec::new();
        t.extend_from_slice(&version.to_le_bytes());
        t.extend_from_slice(&kind.to_le_bytes());
        t.push(1);
        t.extend_from_slice(&[7u8; 36]);
        t.push(2);
        t.extend_from_slice(&[1, 1]);
        t.extend_from_slice(&[0xff; 4]);
        t.push(1);
        t.extend_from_slice(&[9u8; 8]);
        t.push(0);
        t.extend_from_slice(&[0u8; 4]);
        if version == 3 && kind != 0 {
            t.push(u8::try_from(payload.len()).unwrap());
            t.extend_from_slice(payload);
        }
        t
    }

    fn coinbase(height: Option<u32>) -> Vec<u8> {
        match height {
            Some(h) => {
                let mut p = vec![2, 0];
                p.extend_from_slice(&h.to_le_bytes());
                p.extend_from_slice(&[0u8; 32]);
                tx(3, 5, &p)
            }
            None => tx(2, 0, &[]),
        }
    }

    fn block(prev: [u8; 32], nonce: u8, txs: &[Vec<u8>]) -> (Vec<u8>, [u8; 32]) {
        let mut b = vec![4, 0, 0, 0];
        b.extend_from_slice(&prev);
        b.extend_from_slice(&[nonce; 44]);
        let id = sha256(&sha256(&b));
        b.push(u8::try_from(txs.len()).unwrap());
        for t in txs {
            b.extend_from_slice(t);
        }
        (b, id)
    }

    fn record(b: &[u8]) -> Vec<u8> {
        let mut r = MAGIC.to_vec();
        r.extend_from_slice(&u32::try_from(b.len()).unwrap().to_le_bytes());
        r.extend_from_slice(b);
        r
    }

    /// Heights 0 and 1 without a type-5 coinbase, 2..=6 with one; a future at
    /// 1 and 4, an asset transaction at 6, a v2 transaction with the future's
    /// number at 3. `skip` leaves one height out.
    fn write(dir: &Path, skip: Option<u32>) {
        let mut prev = [0u8; 32];
        let mut file = vec![0u8; 5];
        for h in 0u32..=6 {
            let mut txs = vec![coinbase((h >= 2).then_some(h))];
            match h {
                1 | 4 => txs.push(tx(3, 7, &[1, 2, 3])),
                3 => txs.push(tx(2, 7, &[])),
                6 => txs.push(tx(3, 10, &[5])),
                _ => txs.push(tx(3, 6, &[1])),
            }
            let (b, id) = block(prev, u8::try_from(h).unwrap(), &txs);
            prev = id;
            if skip != Some(h) {
                file.extend_from_slice(&record(&b));
            }
        }
        fs::write(dir.join("blk00000.dat"), &file).unwrap();
        // The node's open file: a preallocated, half-written end.
        let mut open = record(&[1u8; 20]);
        open.extend_from_slice(&[0u8; 40]);
        fs::write(dir.join("blk00001.dat"), &open).unwrap();
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rl_hidden_list_{tag}_{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn lists_the_blocks_and_needs_every_height() {
        let d = dir("ok");
        write(&d, None);
        let (heights, line) = list(&d, 5).unwrap();
        assert_eq!(heights, vec![1, 4], "{line}");
        assert!(line.contains("7 blocks; 2 without"), "{line}");
        assert!(line.contains("2 of them placed"), "{line}");
        assert_eq!(list(&d, 6).unwrap().0, vec![1, 4, 6]);
        // A height the files do not hold.
        assert!(list(&d, 7).unwrap_err().contains("the first is 7"));
        write(&d, Some(5));
        assert!(list(&d, 6).unwrap_err().contains("the first is 5"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_broken_file_in_the_middle_is_an_error() {
        let d = dir("broken");
        write(&d, None);
        fs::write(d.join("blk00002.dat"), record(&[1u8; 100])).unwrap();
        assert!(list(&d, 5).unwrap_err().contains("blk00001.dat"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_heights_are_leb128_deltas() {
        assert_eq!(encode(&[5, 132, 133, 20_000]), [5, 127, 1, 155, 155, 1]);
    }
}
