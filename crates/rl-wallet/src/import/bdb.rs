//! Reading Core's `wallet.dat`: the Berkeley DB 4.8 file (P7-W1a).
//!
//! Raptoreum Core (Berkeley DB 4.8) opens `wallet.dat` as an environment
//! whose one btree sub-database is `main`. This module is a read-only
//! reader: it verifies the meta page, resolves `main` in the outer root
//! page to the sub-database's meta page, walks the sub-database tree and
//! returns every live record as a `(key, value)` pair. Values are held in
//! [`Zeroizing`] because they carry key material; the struct never prints
//! them.
//!
//! The file is untrusted input: every index is a checked slice, every sum
//! is checked arithmetic, and malformed, truncated or looping input yields
//! a typed [`BdbError`] — never a panic.
//!
//! Page layout (BDB 4.8, cross-checked against three Core-produced
//! wallets):
//! - Meta page (type 9): lsn (8 bytes) @0, pgno u32 @8, magic u32 @12
//!   (`0x00053162`; if it reads `0x62310500` the whole file was written
//!   byte-swapped), version u32 @16 (9), pagesize u32 @20 (power of two,
//!   512..=65536), encrypt u8 @24 (must be 0), type u8 @25 (9),
//!   last_pgno u32 @32, flags u32 @48, root u32 @88.
//! - Any other page: 26-byte header — lsn (8) @0, pgno u32 @8, prev u32
//!   @12, next u32 @16, entries u16 @20, hf_offset u16 @22, level u8 @24,
//!   type u8 @25.
//! - Leaf page (type 5): `entries` u16 offsets at [26, 26+2·entries) form
//!   the item table; item index 2i is record i's key, 2i+1 its value.
//!   Item: len u16, type u8, then the bytes; item size `ceil4(3 + len)`.
//!   Items fill [hf_offset, pagesize) exactly.
//! - Internal pages (types 2 and 3, both observed as internal pages in
//!   Core files): same item table; item: len u16, type u8, unused u8,
//!   child pgno u32, nrecs u32, then `len` key bytes; item size
//!   `12 + ceil4(len)`.
//! - Overflow page (type 7): `hf_offset` is the number of data bytes
//!   starting at offset 26; `next` chains to the next page (0 = last). An
//!   overflow reference is a fixed 12-byte item in the leaf: unused u16,
//!   type u8 (& 0x7f == 3), unused u8, first pgno u32, total length u32;
//!   it may sit in the key slot or the value slot.
//! - A deleted pair carries bit 0x80 in its item type; the pair is
//!   skipped.
//! - The outer root page holds the pair `main` -> 4-byte big-endian page
//!   number of the sub-database's meta page.
//!
//! Bounds: file ≤ 4 GB, ≤ 2,000,000 records kept, one key or value kept
//! ≤ 1 MB, sum of all keys and of all values kept ≤ file size, tree depth
//! ≤ 32, a page visited at most once. A record the caller doesn't want (the
//! transactions, nearly all of a big wallet) costs nothing but its key: its
//! value is neither copied nor followed into its overflow pages.
//!
//! `flushed` reports whether every page we read — the two meta pages and
//! every tree page — carried the LSN Core writes when it closes or makes
//! a backup (0, 1); a copy taken while Core runs may miss records —
//! reported, not refused.

//! Staged module: `read_main` is consumed by the next wallet-import card;
//! keep `dead_code` quiet until then.
#![allow(dead_code)]

use std::collections::HashMap;
use std::collections::HashSet;

use thiserror::Error;
use zeroize::Zeroizing;

/// `0x00053162` — the Berkeley DB 4.8 magic, little-endian on disk.
const MAGIC: u32 = 0x00053162;
/// The same magic when the file was written by an opposite-endian host.
const SWAPPED_MAGIC: u32 = 0x62310500;
const META_VERSION: u32 = 9;
const META_TYPE: u8 = 9;
const TYPE_INTERNAL: u8 = 2;
const TYPE_INTERNAL_ROOT: u8 = 3;
const TYPE_LEAF: u8 = 5;
const TYPE_OVERFLOW: u8 = 7;
const B_OVERFLOW: u8 = 3;
const DELETED: u8 = 0x80;
const MIN_PAGESIZE: u32 = 512;
const MAX_PAGESIZE: u32 = 65_536;
/// The file is at most 4 GB (a wallet with millions of transactions).
pub(crate) const MAX_FILE: u64 = 4 * 1024 * 1024 * 1024;
/// At most 2,000,000 records are kept.
const MAX_RECORDS: u64 = 2_000_000;
/// One key or value is at most 1 MB.
const MAX_ITEM: u32 = 1024 * 1024;
/// Tree depth at most 32.
const MAX_DEPTH: u32 = 32;
/// LSN Core stamps on every page at close/backup (`lsn_reset`).
const FLUSHED_LSN: (u32, u32) = (0, 1);
/// Every page header is 26 bytes; items and item tables start after it.
const HEADER: usize = 26;
/// A meta page needs at least up through the `root` field.
const META_MIN: usize = 92;

/// One record: its key and its value (wiped when dropped).
type Record = (Vec<u8>, Zeroizing<Vec<u8>>);

/// A Berkeley DB 4.8 `wallet.dat` read in full.
pub(crate) struct BdbFile {
    /// Every live record of the `main` sub-database the caller wanted, sorted
    /// by key.
    pub records: Vec<Record>,
    /// True when every page read — the two meta pages included — carried
    /// the close/backup LSN (0, 1).
    pub flushed: bool,
}

/// Everything [`read_main`] can refuse with. No message carries file content.
#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum BdbError {
    #[error("not a Berkeley DB 4.8 btree environment (magic, version, encryption or meta type)")]
    NotBdb,
    #[error("truncated file, or a page or item runs past the end")]
    Truncated,
    #[error("malformed page: header, item table or item layout disagree")]
    BadPage,
    #[error("the outer database has no `main` entry")]
    NoMainDatabase,
    #[error("the `main` entry is not a 4-byte page number")]
    BadMainEntry,
    #[error("a page was visited twice, an overflow chain looped, or the tree is deeper than 32")]
    PageCycle,
    #[error("an overflow chain is broken or shorter than its declared total length")]
    BrokenOverflow,
    #[error("record count, key/value size or total value bytes exceed the bounds")]
    Bounds,
}

/// Read the `main` sub-database of a Berkeley DB 4.8 `wallet.dat`.
///
/// `bytes` is the whole file, untrusted: any shape is refused with a
/// [`BdbError`], never a panic. `skip` sees every live record's key and says
/// which records to leave out. On success the records are sorted by key and
/// each value is [`Zeroizing`].
pub(crate) fn read_main(bytes: &[u8], skip: fn(&[u8]) -> bool) -> Result<BdbFile, BdbError> {
    if bytes.len() < META_MIN {
        return Err(BdbError::Truncated);
    }
    if bytes.len() as u64 > MAX_FILE {
        return Err(BdbError::Bounds);
    }

    // Meta page (page 0). The magic decides the file's byte order; every
    // other multi-byte field follows it.
    let magic = get32(bytes, 12, false).ok_or(BdbError::Truncated)?;
    let be = match magic {
        MAGIC => false,
        SWAPPED_MAGIC => true,
        _ => return Err(BdbError::NotBdb),
    };
    let mut r = Reader {
        bytes,
        be,
        pgsz: 0,
        n_pages: 0,
        seen: HashSet::new(),
        skip: |_| false,
        flushed: true,
        records: 0,
        total_keys: 0,
        total_values: 0,
    };
    r.pgsz = parse_meta(bytes, be, 0)? as usize;
    if !bytes.len().is_multiple_of(r.pgsz) {
        return Err(BdbError::Truncated);
    }
    r.n_pages = (bytes.len() / r.pgsz) as u32;

    // The meta pages count toward `flushed` too: a closed or backed-up
    // file carries the reset LSN on every page.
    let lsn0 = (
        get32(bytes, 0, be).ok_or(BdbError::Truncated)?,
        get32(bytes, 4, be).ok_or(BdbError::Truncated)?,
    );
    if lsn0 != FLUSHED_LSN {
        r.flushed = false;
    }

    let root = get32(bytes, 88, be).ok_or(BdbError::Truncated)?;

    // Outer tree: find `main` -> 4-byte big-endian page number of the
    // sub-database's meta page. The values are zeroed like the
    // sub-database's, even though `main` is not itself secret.
    let mut outer: Vec<Record> = Vec::new();
    r.walk(root, &mut outer)?;
    let main_value = outer
        .iter()
        .find(|(key, _)| key.as_slice() == b"main")
        .map(|(_, value)| value.clone())
        .ok_or(BdbError::NoMainDatabase)?;
    if main_value.len() != 4 {
        return Err(BdbError::BadMainEntry);
    }
    let submeta = u32::from_be_bytes(main_value.as_slice().try_into().unwrap_or([0, 0, 0, 0]));
    if submeta >= r.n_pages {
        return Err(BdbError::Truncated);
    }

    // Sub-database meta page, same layout, same byte order.
    let sm = r
        .bytes
        .get(submeta as usize * r.pgsz..(submeta as usize + 1) * r.pgsz)
        .ok_or(BdbError::Truncated)?;
    let sm_magic = get32(sm, 12, false).ok_or(BdbError::Truncated)?;
    if sm_magic != magic {
        return Err(BdbError::NotBdb);
    }
    let sm_pgsz = parse_meta(sm, be, submeta)?;
    if sm_pgsz as usize != r.pgsz {
        return Err(BdbError::NotBdb);
    }
    // The sub-meta page counts toward `flushed` like the first.
    let lsn1 = (
        get32(sm, 0, be).ok_or(BdbError::Truncated)?,
        get32(sm, 4, be).ok_or(BdbError::Truncated)?,
    );
    if lsn1 != FLUSHED_LSN {
        r.flushed = false;
    }
    let subroot = get32(sm, 88, be).ok_or(BdbError::Truncated)?;

    // The wallet records themselves.
    let mut records: Vec<Record> = Vec::new();
    r.skip = skip;
    r.walk(subroot, &mut records)?;
    records.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(BdbFile {
        records,
        flushed: r.flushed,
    })
}

/// Verify one meta page (layout in the module docs) and return its
/// pagesize. `expected_pgno` must be the page's own number.
fn parse_meta(page: &[u8], be: bool, expected_pgno: u32) -> Result<u32, BdbError> {
    if page.len() < META_MIN {
        return Err(BdbError::Truncated);
    }
    if get32(page, 16, be) != Some(META_VERSION) {
        return Err(BdbError::NotBdb);
    }
    let pagesize = get32(page, 20, be).ok_or(BdbError::Truncated)?;
    if !pagesize.is_power_of_two() || !(MIN_PAGESIZE..=MAX_PAGESIZE).contains(&pagesize) {
        return Err(BdbError::NotBdb);
    }
    if page.get(24) != Some(&0) {
        return Err(BdbError::NotBdb);
    }
    if page.get(25) != Some(&META_TYPE) {
        return Err(BdbError::NotBdb);
    }
    if get32(page, 8, be) != Some(expected_pgno) {
        return Err(BdbError::BadPage);
    }
    Ok(pagesize)
}

fn get16(b: &[u8], off: usize, be: bool) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(if be {
        u16::from_be_bytes([s[0], s[1]])
    } else {
        u16::from_le_bytes([s[0], s[1]])
    })
}

fn get32(b: &[u8], off: usize, be: bool) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(if be {
        u32::from_be_bytes([s[0], s[1], s[2], s[3]])
    } else {
        u32::from_le_bytes([s[0], s[1], s[2], s[3]])
    })
}

/// One page's header fields plus the page bytes.
struct Page<'a> {
    data: &'a [u8],
    next: u32,
    entries: u16,
    hoff: u16,
    ty: u8,
}

/// One parsed item.
struct Item {
    ty: u8,
    overflow: bool,
    len: u32,
    /// Overflow reference only: first chain page / total length.
    ovf_pgno: u32,
    ovf_tlen: u32,
}

/// Walk state: bounds counters, the visited-page set and the flushed flag.
struct Reader<'a> {
    bytes: &'a [u8],
    /// True when the file is byte-swapped (all multi-byte fields big-endian).
    be: bool,
    pgsz: usize,
    n_pages: u32,
    seen: HashSet<u32>,
    /// The records to leave out, by key (none in the outer database).
    skip: fn(&[u8]) -> bool,
    flushed: bool,
    records: u64,
    total_keys: u64,
    total_values: u64,
}

impl<'a> Reader<'a> {
    /// Read one page's header; `pgno` must equal the header's own number.
    fn page(&mut self, pgno: u32) -> Result<Page<'a>, BdbError> {
        if pgno >= self.n_pages {
            return Err(BdbError::Truncated);
        }
        let start = pgno as usize * self.pgsz;
        let data = self
            .bytes
            .get(start..start + self.pgsz)
            .ok_or(BdbError::Truncated)?;
        let lsn_file = get32(data, 0, self.be).ok_or(BdbError::Truncated)?;
        let lsn_offset = get32(data, 4, self.be).ok_or(BdbError::Truncated)?;
        if (lsn_file, lsn_offset) != FLUSHED_LSN {
            self.flushed = false;
        }
        let own = get32(data, 8, self.be).ok_or(BdbError::Truncated)?;
        if own != pgno {
            return Err(BdbError::BadPage);
        }
        let next = get32(data, 16, self.be).ok_or(BdbError::Truncated)?;
        let entries = get16(data, 20, self.be).ok_or(BdbError::Truncated)?;
        let hoff = get16(data, 22, self.be).ok_or(BdbError::Truncated)?;
        let ty = *data.get(25).ok_or(BdbError::Truncated)?;
        Ok(Page {
            data,
            next,
            entries,
            hoff,
            ty,
        })
    }

    /// Read the overflow chain starting at `first`; exactly `tlen` bytes.
    fn chain(&mut self, first: u32, tlen: u32) -> Result<Vec<u8>, BdbError> {
        if tlen == 0 {
            return Ok(Vec::new());
        }
        if tlen > MAX_ITEM {
            return Err(BdbError::Bounds);
        }
        // Wiped when the chain turns out to be broken.
        let mut out: Zeroizing<Vec<u8>> = Zeroizing::new(Vec::with_capacity(tlen as usize));
        let mut cur = first;
        while (out.len() as u32) < tlen {
            if !self.seen.insert(cur) {
                return Err(BdbError::PageCycle);
            }
            let p = self.page(cur)?;
            if p.ty != TYPE_OVERFLOW {
                return Err(BdbError::BrokenOverflow);
            }
            // On an overflow page hf_offset is the data-byte count; the
            // data runs [26, 26 + hf_offset). It must stay inside the
            // page or the slice below runs past it (a crafted file used
            // to panic here).
            if p.hoff as usize > self.pgsz - HEADER {
                return Err(BdbError::BadPage);
            }
            let avail = p.hoff as usize;
            let take = avail.min(tlen as usize - out.len());
            out.extend_from_slice(&p.data[HEADER..HEADER + take]);
            if out.len() == tlen as usize {
                break;
            }
            if p.next == 0 {
                return Err(BdbError::BrokenOverflow);
            }
            cur = p.next;
        }
        Ok(std::mem::take(&mut *out))
    }

    /// A leaf page: every live pair (deleted ones skipped, overflow
    /// references resolved) appended to `out`.
    fn leaf(&mut self, p: &Page<'a>, out: &mut Vec<Record>) -> Result<(), BdbError> {
        let page = p.data;
        let ent = p.entries as usize;
        if !ent.is_multiple_of(2) {
            return Err(BdbError::BadPage);
        }
        if HEADER + ent * 2 > self.pgsz {
            return Err(BdbError::Truncated);
        }
        // Item table: entries u16 offsets.
        let mut table: Vec<usize> = Vec::with_capacity(ent);
        for i in 0..ent {
            table.push(get16(page, HEADER + 2 * i, self.be).ok_or(BdbError::BadPage)? as usize);
        }
        // Items fill [hoff, pagesize) exactly, back to front.
        let mut items: HashMap<usize, Item> = HashMap::new();
        let mut off = p.hoff as usize;
        while off < self.pgsz {
            let len = get16(page, off, self.be).ok_or(BdbError::BadPage)? as u32;
            let ty = *page.get(off + 2).ok_or(BdbError::Truncated)?;
            let overflow = ty & 0x7f == B_OVERFLOW;
            let size = if overflow {
                12
            } else {
                (3 + len as usize + 3) & !3
            };
            if off + size > self.pgsz {
                return Err(BdbError::Truncated);
            }
            let mut ovf_pgno = 0u32;
            let mut ovf_tlen = 0u32;
            if overflow {
                ovf_pgno = get32(page, off + 4, self.be).ok_or(BdbError::Truncated)?;
                ovf_tlen = get32(page, off + 8, self.be).ok_or(BdbError::Truncated)?;
            }
            items.insert(
                off,
                Item {
                    ty,
                    overflow,
                    len,
                    ovf_pgno,
                    ovf_tlen,
                },
            );
            off += size;
        }
        // Pairs: even index is the key, odd the value.
        for i in (0..ent).step_by(2) {
            let ko = table[i];
            let vo = table[i + 1];
            if ko < HEADER || ko >= self.pgsz || vo < HEADER || vo >= self.pgsz {
                return Err(BdbError::BadPage);
            }
            let k = items.get(&ko).ok_or(BdbError::BadPage)?;
            let v = items.get(&vo).ok_or(BdbError::BadPage)?;
            if k.ty & DELETED != 0 || v.ty & DELETED != 0 {
                continue;
            }
            let key = self.item_bytes(page, ko, k)?;
            // Counted also when skipped: a crafted table can name one item
            // thousands of times.
            self.total_keys = self.bounded(self.total_keys, &key)?;
            if (self.skip)(&key) {
                continue;
            }
            let value = Zeroizing::new(self.item_bytes(page, vo, v)?);
            self.total_values = self.bounded(self.total_values, &value)?;
            self.records += 1;
            if self.records > MAX_RECORDS {
                return Err(BdbError::Bounds);
            }
            out.push((key, value));
        }
        Ok(())
    }

    /// Item content: on-page bytes, or the overflow chain when the item is
    /// a reference.
    fn item_bytes(&mut self, page: &[u8], off: usize, it: &Item) -> Result<Vec<u8>, BdbError> {
        if it.overflow {
            return self.chain(it.ovf_pgno, it.ovf_tlen);
        }
        let len = it.len as usize;
        if off + 3 + len > self.pgsz {
            return Err(BdbError::Truncated);
        }
        Ok(page[off + 3..off + 3 + len].to_vec())
    }

    /// `total` with one more key or value, inside the bounds.
    fn bounded(&self, total: u64, item: &[u8]) -> Result<u64, BdbError> {
        let total = total
            .checked_add(item.len() as u64)
            .ok_or(BdbError::Bounds)?;
        if item.len() > MAX_ITEM as usize || total > self.bytes.len() as u64 {
            return Err(BdbError::Bounds);
        }
        Ok(total)
    }

    /// Depth-first walk of a btree from `start`, appending every leaf
    /// record. A page is visited at most once; depth is capped.
    fn walk(&mut self, start: u32, out: &mut Vec<Record>) -> Result<(), BdbError> {
        let mut stack: Vec<(u32, u32)> = vec![(start, 0)];
        while let Some((pgno, depth)) = stack.pop() {
            if depth > MAX_DEPTH {
                return Err(BdbError::PageCycle);
            }
            if !self.seen.insert(pgno) {
                return Err(BdbError::PageCycle);
            }
            let p = self.page(pgno)?;
            match p.ty {
                TYPE_LEAF => self.leaf(&p, out)?,
                TYPE_INTERNAL | TYPE_INTERNAL_ROOT => {
                    let page = p.data;
                    let mut off = p.hoff as usize;
                    while off < self.pgsz {
                        let len = get16(page, off, self.be).ok_or(BdbError::BadPage)?;
                        let size = 12 + ((len as usize + 3) & !3);
                        if off + size > self.pgsz {
                            return Err(BdbError::Truncated);
                        }
                        let child = get32(page, off + 4, self.be).ok_or(BdbError::Truncated)?;
                        stack.push((child, depth + 1));
                        off += size;
                    }
                }
                _ => return Err(BdbError::BadPage),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Every record (the tests' shorthand).
    fn read_all(bytes: &[u8]) -> Result<BdbFile, BdbError> {
        read_main(bytes, |_| false)
    }
    use proptest::prelude::*;

    // ------------------------------------------------------------------
    // Small page writer: builds BDB 4.8 files byte-for-byte.
    // ------------------------------------------------------------------

    /// A slot of one record: inline bytes or an overflow chain.
    enum Slot {
        Inline(Vec<u8>),
        Overflow(Vec<u8>),
    }

    /// One record: (key slot, value slot, deleted?).
    type Rec = (Slot, Slot, bool);

    struct Writer {
        be: bool,
        pgsz: u32,
        pages: Vec<Vec<u8>>,
    }

    impl Writer {
        fn new(pgsz: u32, be: bool, npages: usize) -> Self {
            Writer {
                be,
                pgsz,
                pages: (0..npages).map(|_| vec![0u8; pgsz as usize]).collect(),
            }
        }

        fn put(&mut self, pg: u32, off: u32, data: &[u8]) {
            self.pages[pg as usize][off as usize..off as usize + data.len()].copy_from_slice(data);
        }

        fn put16(&mut self, pg: u32, off: u32, v: u16) {
            let b = if self.be {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            };
            self.put(pg, off, &b);
        }

        fn put32(&mut self, pg: u32, off: u32, v: u32) {
            let b = if self.be {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            };
            self.put(pg, off, &b);
        }

        fn meta(&mut self, pg: u32, last: u32, root: u32) {
            // A closed (or backed-up) file carries the reset LSN on every
            // page, the meta pages included.
            self.put32(pg, 0, FLUSHED_LSN.0);
            self.put32(pg, 4, FLUSHED_LSN.1);
            self.put32(pg, 8, pg);
            self.put32(pg, 12, MAGIC);
            self.put32(pg, 16, META_VERSION);
            self.put32(pg, 20, self.pgsz);
            self.pages[pg as usize][24] = 0;
            self.pages[pg as usize][25] = META_TYPE;
            self.put32(pg, 32, last);
            self.put32(pg, 88, root);
        }

        #[allow(clippy::too_many_arguments)] // one field per header byte group
        fn header(&mut self, pg: u32, prev: u32, next: u32, ent: u16, hoff: u16, lvl: u8, ty: u8) {
            self.put32(pg, 0, FLUSHED_LSN.0);
            self.put32(pg, 4, FLUSHED_LSN.1);
            self.put32(pg, 8, pg);
            self.put32(pg, 12, prev);
            self.put32(pg, 16, next);
            self.put16(pg, 20, ent);
            self.put16(pg, 22, hoff);
            self.pages[pg as usize][24] = lvl;
            self.pages[pg as usize][25] = ty;
        }

        fn leaf_header(&mut self, pg: u32, ent: u16, hoff: u16) {
            self.header(pg, 0, 0, ent, hoff, 1, TYPE_LEAF);
        }

        fn ovf_page(&mut self, pg: u32, data: &[u8], next: u32) {
            // On an overflow page hf_offset is the data-byte count.
            self.header(pg, 0, next, 1, data.len() as u16, 0, TYPE_OVERFLOW);
            self.put(pg, HEADER as u32, data);
        }

        /// One record's item sizes (overflow items are fixed 12 bytes).
        fn slot_size(slot: &Slot) -> u32 {
            match slot {
                Slot::Inline(b) => (3 + b.len() as u32 + 3) & !3,
                Slot::Overflow(_) => 12,
            }
        }

        /// Write one item at `off`. Overflow items are the fixed 12-byte
        /// reference (unused u16, type 3, unused u8, first pgno, tlen);
        /// `ovf_first` is the first chain page for overflow slots.
        fn write_slot(
            &mut self,
            slot: &Slot,
            pg: u32,
            off: usize,
            deleted: bool,
            ovf_first: Option<u32>,
        ) {
            match slot {
                Slot::Inline(b) => {
                    let ty: u8 = if deleted { 1 | DELETED } else { 1 };
                    self.put16(pg, off as u32, b.len() as u16);
                    self.pages[pg as usize][off + 2] = ty;
                    self.put(pg, (off + 3) as u32, b);
                }
                Slot::Overflow(b) => {
                    let ty: u8 = B_OVERFLOW | if deleted { DELETED } else { 0 };
                    self.put16(pg, off as u32, 0);
                    self.pages[pg as usize][off + 2] = ty;
                    self.pages[pg as usize][off + 3] = 0;
                    self.put32(pg, (off + 4) as u32, ovf_first.expect("overflow slot"));
                    self.put32(pg, (off + 8) as u32, b.len() as u32);
                }
            }
        }

        /// Write a leaf page (level 1) holding `recs`, packed back-to-front
        /// from the page end, with the item table at 26. Overflow slots
        /// allocate consecutive chain pages starting at `ovf_base`.
        fn leaf(&mut self, pg: u32, recs: &[Rec], ovf_base: u32) {
            // First pass: lay out the overflow chains, remembering each
            // slot's first chain page (in slot order).
            let mut ovf_firsts: Vec<Option<u32>> = Vec::new();
            let mut ovf = ovf_base;
            let mut total = 0u32;
            for (k, v, _) in recs {
                for s in [k, v] {
                    total += Self::slot_size(s);
                    if let Slot::Overflow(b) = s {
                        let mut rest = b.as_slice();
                        ovf_firsts.push(Some(ovf));
                        loop {
                            let cap = self.pgsz - HEADER as u32;
                            let take = (rest.len() as u32).min(cap);
                            let chunk = &rest[..take as usize];
                            rest = &rest[take as usize..];
                            let last = rest.is_empty();
                            let nxt = if last { 0 } else { ovf + 1 };
                            self.ovf_page(ovf, chunk, nxt);
                            if last {
                                break;
                            }
                            ovf += 1;
                        }
                    } else {
                        ovf_firsts.push(None);
                    }
                }
            }
            // Second pass: the items themselves, key then value per record.
            let hoff = (self.pgsz - total) as u16;
            let mut off = hoff as u32;
            let mut table: Vec<u32> = Vec::new();
            let mut si = 0usize;
            for (k, v, del) in recs {
                table.push(off);
                self.write_slot(k, pg, off as usize, *del, ovf_firsts[si]);
                si += 1;
                off += Self::slot_size(k);
                table.push(off);
                self.write_slot(v, pg, off as usize, *del, ovf_firsts[si]);
                si += 1;
                off += Self::slot_size(v);
            }
            debug_assert_eq!(off as usize, self.pgsz as usize);
            for (i, t) in table.iter().enumerate() {
                self.put16(pg, (HEADER + 2 * i) as u32, *t as u16);
            }
            self.leaf_header(pg, recs.len() as u16 * 2, hoff);
        }

        fn internal(&mut self, pg: u32, children: &[(u32, Vec<u8>)]) {
            let mut total = 0u32;
            for (_, key) in children {
                total += 12 + ((key.len() as u32 + 3) & !3);
            }
            let hoff = (self.pgsz - total) as u16;
            let mut off = hoff as u32;
            for (i, (child, key)) in children.iter().enumerate() {
                let len = key.len() as u16;
                self.put16(pg, off, len);
                self.pages[pg as usize][off as usize + 2] = 1;
                self.pages[pg as usize][off as usize + 3] = 0;
                self.put32(pg, off + 4, *child);
                self.put32(pg, off + 8, 0);
                self.put(pg, off + 10, key);
                self.put16(pg, (HEADER + 2 * i) as u32, off as u16);
                off += 12 + ((key.len() as u32 + 3) & !3);
            }
            debug_assert_eq!(off as usize, self.pgsz as usize);
            self.header(pg, 0, 0, children.len() as u16, hoff, 2, TYPE_INTERNAL);
        }

        fn finish(self) -> Vec<u8> {
            let mut out = Vec::with_capacity(self.pages.len() * self.pgsz as usize);
            for p in self.pages {
                out.extend_from_slice(&p);
            }
            out
        }
    }

    /// Outer scaffolding shared by the scenario builders: meta (root 1),
    /// outer root leaf (page 1) with one pair, sub-meta (page `submeta`)
    /// pointing at `subroot`. Returns the writer with page 1 and the
    /// sub-meta done.
    fn scaffold(pgsz: u32, be: bool, submeta: u32, subroot: u32, npages: usize) -> Writer {
        let mut w = Writer::new(pgsz, be, npages);
        w.meta(0, (npages - 1) as u32, 1);
        // Outer root: pair ("main" -> 4-byte big-endian submeta pgno).
        {
            let key = b"main".to_vec();
            let val = submeta.to_be_bytes().to_vec();
            let ksize = (3 + key.len() as u32 + 3) & !3;
            let vsize = (3 + val.len() as u32 + 3) & !3;
            let hoff = (pgsz - ksize - vsize) as u16;
            let koff = pgsz - ksize;
            let voff = pgsz - ksize - vsize;
            w.put16(1, koff, key.len() as u16);
            w.pages[1][(koff as usize) + 2] = 1;
            w.put(1, koff + 3, &key);
            w.put16(1, voff, val.len() as u16);
            w.pages[1][(voff as usize) + 2] = 1;
            w.put(1, voff + 3, &val);
            w.put16(1, HEADER as u32, koff as u16);
            w.put16(1, HEADER as u32 + 2, voff as u16);
            w.leaf_header(1, 2, hoff);
        }
        w.meta(submeta, (npages - 1) as u32, subroot);
        w
    }

    /// The simplest good file: one leaf (page 3) with three records.
    pub(in crate::import) fn basic_file(pgsz: u32, be: bool) -> Vec<u8> {
        let mut w = scaffold(pgsz, be, 2, 3, 4);
        let recs: Vec<Rec> = vec![
            (
                Slot::Inline(b"one".to_vec()),
                Slot::Inline(b"first value".to_vec()),
                false,
            ),
            (
                Slot::Inline(b"three".to_vec()),
                Slot::Inline(vec![0u8; 37]),
                false,
            ),
            (
                Slot::Inline(b"two".to_vec()),
                Slot::Inline(b"second".to_vec()),
                false,
            ),
        ];
        w.leaf(3, &recs, 4);
        w.finish()
    }

    // ------------------------------------------------------------------
    // 1. The small page writer builds files that read back correctly.
    // ------------------------------------------------------------------

    #[test]
    fn one_leaf_roundtrip() {
        let f = read_all(&basic_file(4096, false)).expect("basic file reads");
        assert!(f.flushed);
        assert_eq!(f.records.len(), 3);
        let keys: Vec<&[u8]> = f.records.iter().map(|(k, _)| k.as_slice()).collect();
        assert_eq!(keys, vec![&b"one"[..], &b"three"[..], &b"two"[..]]);
        let v: Vec<&[u8]> = f.records.iter().map(|(_, v)| v.as_slice()).collect();
        assert_eq!(v[0], b"first value");
        assert_eq!(v[1].len(), 37);
        assert_eq!(v[2], b"second");
    }

    #[test]
    fn internal_with_three_leaves() {
        let mut w = scaffold(4096, false, 2, 3, 7);
        let recs_a: Vec<Rec> = vec![
            (
                Slot::Inline(b"c".to_vec()),
                Slot::Inline(b"va1".to_vec()),
                false,
            ),
            (
                Slot::Inline(b"d".to_vec()),
                Slot::Inline(b"va2".to_vec()),
                false,
            ),
        ];
        let recs_b: Vec<Rec> = vec![
            (
                Slot::Inline(b"a".to_vec()),
                Slot::Inline(b"vb1".to_vec()),
                false,
            ),
            (
                Slot::Inline(b"b".to_vec()),
                Slot::Inline(b"vb2".to_vec()),
                false,
            ),
        ];
        let recs_c: Vec<Rec> = vec![
            (
                Slot::Inline(b"e".to_vec()),
                Slot::Inline(b"vc1".to_vec()),
                false,
            ),
            (
                Slot::Inline(b"f".to_vec()),
                Slot::Inline(b"vc2".to_vec()),
                false,
            ),
        ];
        w.leaf(4, &recs_a, 7);
        w.leaf(5, &recs_b, 7);
        w.leaf(6, &recs_c, 7);
        // Three children -> three items; the last separator is zero-length.
        w.internal(
            3,
            &[(4, b"x".to_vec()), (5, b"y".to_vec()), (6, Vec::new())],
        );
        let f = read_all(&w.finish()).expect("internal tree reads");
        assert!(f.flushed);
        let keys: Vec<&[u8]> = f.records.iter().map(|(k, _)| k.as_slice()).collect();
        assert_eq!(keys, vec![b"a", b"b", b"c", b"d", b"e", b"f"]);
        assert_eq!(f.records.len(), 6);
    }

    #[test]
    fn overflow_value_over_three_pages() {
        let big: Vec<u8> = (0..(4070 * 2 + 100)).map(|i| (i % 251) as u8).collect();
        assert_eq!(big.len(), 8240);
        let mut w = scaffold(4096, false, 2, 3, 10);
        let recs: Vec<Rec> = vec![
            (
                Slot::Inline(b"big".to_vec()),
                Slot::Overflow(big.clone()),
                false,
            ),
            (
                Slot::Inline(b"small".to_vec()),
                Slot::Inline(b"hi".to_vec()),
                false,
            ),
        ];
        w.leaf(3, &recs, 4);
        let f = read_all(&w.finish()).expect("overflow file reads");
        assert!(f.flushed);
        assert_eq!(f.records.len(), 2);
        assert_eq!(f.records[0].0, b"big");
        assert_eq!(f.records[0].1.as_slice(), big.as_slice());
        assert_eq!(f.records[1].0, b"small");
        assert_eq!(f.records[1].1.as_slice(), b"hi");
    }

    #[test]
    fn overflow_key_slot() {
        // A huge key in the key slot (observed in Core wallets: imported
        // scripts are stored as the key).
        let bigk: Vec<u8> = (0..(4070 + 100)).map(|i| (i % 199) as u8).collect();
        let mut w = scaffold(4096, false, 2, 3, 7);
        let recs: Vec<Rec> = vec![
            (
                Slot::Overflow(bigk.clone()),
                Slot::Inline(b"1".to_vec()),
                false,
            ),
            (
                Slot::Inline(b"plain".to_vec()),
                Slot::Inline(b"v".to_vec()),
                false,
            ),
        ];
        w.leaf(3, &recs, 4);
        let f = read_all(&w.finish()).expect("overflow-key file reads");
        assert_eq!(f.records.len(), 2);
        assert_eq!(f.records[0].0, bigk);
        assert_eq!(f.records[0].1.as_slice(), b"1");
    }

    #[test]
    fn deleted_pair_is_skipped() {
        let mut w = scaffold(4096, false, 2, 3, 4);
        let recs: Vec<Rec> = vec![
            (
                Slot::Inline(b"live".to_vec()),
                Slot::Inline(b"v1".to_vec()),
                false,
            ),
            (
                Slot::Inline(b"gone".to_vec()),
                Slot::Inline(b"v2".to_vec()),
                true,
            ),
        ];
        w.leaf(3, &recs, 4);
        let f = read_all(&w.finish()).expect("deleted-pair file reads");
        assert_eq!(f.records.len(), 1);
        assert_eq!(f.records[0].0, b"live");
    }

    /// P6-X148 (closing review F6): a crafted item table that names one key
    /// again and again costs the file's own size at most, also when every
    /// record is left out.
    #[test]
    fn x148_one_key_item_named_many_times_is_refused() {
        let file = |names: u16| {
            let mut w = scaffold(4096, false, 2, 3, 4);
            w.leaf(
                3,
                &[(
                    Slot::Inline(vec![7u8; 3000]),
                    Slot::Inline(b"v".to_vec()),
                    false,
                )],
                4,
            );
            let koff = 4096 - 4 - 3004;
            for i in 0..names {
                w.put16(3, HEADER as u32 + 4 * u32::from(i), koff as u16);
                w.put16(3, HEADER as u32 + 4 * u32::from(i) + 2, 4096 - 4);
            }
            w.put16(3, 20, names * 2);
            w.finish()
        };
        assert!(read_main(&file(1), |_| true).is_ok());
        assert!(read_main(&file(5), |_| true).is_ok(), "5 x 3000 < 16384");
        assert_bdb_err(read_main(&file(6), |_| true), BdbError::Bounds);
        assert_bdb_err(read_main(&file(6), |_| false), BdbError::Bounds);
    }

    #[test]
    fn byte_swapped_file() {
        let f = read_all(&basic_file(4096, true)).expect("swapped file reads");
        assert!(f.flushed);
        assert_eq!(f.records.len(), 3);
        let keys: Vec<&[u8]> = f.records.iter().map(|(k, _)| k.as_slice()).collect();
        assert_eq!(keys, vec![&b"one"[..], &b"three"[..], &b"two"[..]]);
    }

    #[test]
    fn pagesize_512_and_65536() {
        for pgsz in [512u32, 65_536] {
            let f = read_all(&basic_file(pgsz, false)).expect("reads at this pagesize");
            assert_eq!(f.records.len(), 3);
            assert!(f.flushed);
        }
    }

    /// Assert `res` is `Err(expected)`; `BdbFile` has no `Debug` (its
    /// values are key material), so `assert_eq!` cannot be used here.
    fn assert_bdb_err(res: Result<BdbFile, BdbError>, expected: BdbError) {
        match res {
            Err(e) => assert!(e == expected, "wrong error: {e:?}"),
            Ok(_) => panic!("expected {expected:?}, but read_main succeeded"),
        }
    }

    // ------------------------------------------------------------------
    // 2. Refusals: the right error, never a panic.
    // ------------------------------------------------------------------

    #[test]
    fn empty_file() {
        assert_bdb_err(read_all(b""), BdbError::Truncated);
        assert_bdb_err(read_all(&[0u8; 40]), BdbError::Truncated);
    }

    #[test]
    fn every_sixteenth_truncation_is_refused() {
        let base = basic_file(4096, false);
        assert_eq!(base.len(), 16 * 1024);
        for k in 1..16 {
            let cut = &base[..base.len() * k / 16];
            assert_bdb_err(read_all(cut), BdbError::Truncated);
        }
    }

    #[test]
    fn wrong_magic() {
        let mut b = basic_file(4096, false);
        b[12] ^= 0xFF;
        assert_bdb_err(read_all(&b), BdbError::NotBdb);
    }

    #[test]
    fn version_eight() {
        let mut b = basic_file(4096, false);
        b[16] = 8;
        assert_bdb_err(read_all(&b), BdbError::NotBdb);
    }

    #[test]
    fn encrypted_flag() {
        let mut b = basic_file(4096, false);
        b[24] = 1;
        assert_bdb_err(read_all(&b), BdbError::NotBdb);
    }

    #[test]
    fn no_main_entry() {
        let mut w = Writer::new(4096, false, 4);
        w.meta(0, 3, 1);
        // Outer root with the key "other" instead of "main".
        {
            let key = b"other".to_vec();
            let val: Vec<u8> = 2u32.to_be_bytes().to_vec();
            let ksize = (3 + 5 + 3) & !3;
            let vsize = (3 + 4 + 3) & !3;
            let koff = 4096 - ksize;
            let voff = 4096 - ksize - vsize;
            w.put16(1, koff, key.len() as u16);
            w.pages[1][(koff as usize) + 2] = 1;
            w.put(1, koff + 3, &key);
            w.put16(1, voff, val.len() as u16);
            w.pages[1][(voff as usize) + 2] = 1;
            w.put(1, voff + 3, &val);
            w.put16(1, HEADER as u32, koff as u16);
            w.put16(1, HEADER as u32 + 2, voff as u16);
            w.leaf_header(1, 2, (4096 - ksize - vsize) as u16);
        }
        w.meta(2, 3, 3);
        let recs: Vec<Rec> = vec![(
            Slot::Inline(b"k".to_vec()),
            Slot::Inline(b"v".to_vec()),
            false,
        )];
        w.leaf(3, &recs, 4);
        assert_bdb_err(read_all(&w.finish()), BdbError::NoMainDatabase);
    }

    #[test]
    fn main_entry_not_four_bytes() {
        let mut w = Writer::new(4096, false, 4);
        w.meta(0, 3, 1);
        {
            let key = b"main".to_vec();
            let val: Vec<u8> = (5u32).to_be_bytes().to_vec();
            // Value slot 5 bytes: item size ceil4(3+5)=8.
            let ksize = (3 + 4 + 3) & !3;
            let vsize = (3 + 5 + 3) & !3;
            let koff = 4096 - ksize;
            let voff = 4096 - ksize - vsize;
            w.put16(1, koff, 4);
            w.pages[1][(koff as usize) + 2] = 1;
            w.put(1, koff + 3, &key);
            w.put16(1, voff, 5);
            w.pages[1][(voff as usize) + 2] = 1;
            w.put(1, voff + 3, &val);
            w.put16(1, HEADER as u32, koff as u16);
            w.put16(1, HEADER as u32 + 2, voff as u16);
            w.leaf_header(1, 2, (4096 - ksize - vsize) as u16);
        }
        w.meta(2, 3, 3);
        let recs: Vec<Rec> = vec![(
            Slot::Inline(b"k".to_vec()),
            Slot::Inline(b"v".to_vec()),
            false,
        )];
        w.leaf(3, &recs, 4);
        assert_bdb_err(read_all(&w.finish()), BdbError::BadMainEntry);
    }

    #[test]
    fn page_pointing_at_itself() {
        // Internal page 3 lists itself as its only child.
        let mut w = scaffold(4096, false, 2, 3, 4);
        w.internal(3, &[(3, b"s".to_vec())]);
        assert_bdb_err(read_all(&w.finish()), BdbError::PageCycle);
    }

    #[test]
    fn overflow_loop() {
        // Two overflow pages chained into a loop; tlen needs more than the
        // loop can serve.
        let tlen = 3u32 * (4096 - HEADER as u32);
        let mut w = scaffold(4096, false, 2, 3, 8);
        let recs: Vec<Rec> = vec![(
            Slot::Inline(b"k".to_vec()),
            Slot::Overflow(vec![7u8; tlen as usize]),
            false,
        )];
        w.leaf(3, &recs, 4);
        // The writer laid out pages 4, 5, 6 correctly; force a loop:
        // page 5 -> 4 (back), page 6 -> 5, so the chain revisits page 4.
        w.pages[5_usize][16..20].copy_from_slice(&4u32.to_le_bytes());
        w.pages[6_usize][16..20].copy_from_slice(&5u32.to_le_bytes());
        assert_bdb_err(read_all(&w.finish()), BdbError::PageCycle);
    }

    #[test]
    fn item_table_offset_beyond_page() {
        let mut b = basic_file(4096, false);
        // Corrupt page 3's item table: point entry 0 past the page.
        let pg3 = 3 * 4096;
        b[pg3 + HEADER..pg3 + HEADER + 2].copy_from_slice(&(4096u16).to_le_bytes());
        assert_bdb_err(read_all(&b), BdbError::BadPage);
    }

    #[test]
    fn item_length_beyond_page() {
        // A leaf item whose length runs off the page end.
        let mut w = Writer::new(4096, false, 4);
        w.meta(0, 3, 1);
        {
            let key = b"main".to_vec();
            let val: Vec<u8> = 2u32.to_be_bytes().to_vec();
            let ksize = (3 + 4 + 3) & !3;
            let vsize = (3 + 4 + 3) & !3;
            let koff = 4096 - ksize;
            let voff = 4096 - ksize - vsize;
            w.put16(1, koff, 4);
            w.pages[1][(koff as usize) + 2] = 1;
            w.put(1, koff + 3, &key);
            w.put16(1, voff, 4);
            w.pages[1][(voff as usize) + 2] = 1;
            w.put(1, voff + 3, &val);
            w.put16(1, HEADER as u32, koff as u16);
            w.put16(1, HEADER as u32 + 2, voff as u16);
            w.leaf_header(1, 2, (4096 - ksize - vsize) as u16);
        }
        w.meta(2, 3, 3);
        // Item at 4080: len 1 (fits). Item at 4084: len 4096 -> its end
        // runs past the page; the walk must stop with Truncated.
        w.put16(3, 4080, 1);
        w.pages[3][4082] = 1;
        w.pages[3][4083] = 7;
        w.put16(3, 4084, 4096);
        w.pages[3][4086] = 1;
        w.put16(3, HEADER as u32, 4080);
        w.put16(3, HEADER as u32 + 2, 4084);
        w.leaf_header(3, 2, 4080);
        assert_bdb_err(read_all(&w.finish()), BdbError::Truncated);
    }

    #[test]
    fn overflow_page_hoff_past_page_is_refused() {
        // Five 512-byte pages: 0 and 2 valid metas (root 1, sub-root 3),
        // 1 a leaf with ('k', overflow item: type 3, pgno 4, tlen 1 MB),
        // 3 a leaf with the same kind of pair, 4 an overflow page (type
        // 7, own 4, next 5, hoff 65535). The chain must refuse the
        // oversized hoff as BadPage instead of slicing past the page.
        let mut w = Writer::new(512, false, 5);
        w.meta(0, 4, 1);
        w.meta(2, 4, 3);
        for pg in [1u32, 3] {
            // Item layout: key 'k' (4B) then the 12B overflow reference.
            let koff: u16 = (512 - 4) as u16;
            let voff: u16 = koff - 12;
            w.put16(pg, u32::from(koff), 1);
            w.pages[pg as usize][koff as usize + 2] = 1;
            w.pages[pg as usize][koff as usize + 3] = b'k';
            w.put16(pg, u32::from(voff), 0);
            w.pages[pg as usize][voff as usize + 2] = B_OVERFLOW;
            w.pages[pg as usize][voff as usize + 3] = 0;
            w.put32(pg, u32::from(voff) + 4, 4); // first chain page
            w.put32(pg, u32::from(voff) + 8, 1024 * 1024); // tlen 1 MB (= MAX_ITEM)
            w.put16(pg, HEADER as u32, koff);
            w.put16(pg, HEADER as u32 + 2, voff);
            w.leaf_header(pg, 2, voff);
        }
        w.header(4, 0, 5, 1, 65_535, 0, TYPE_OVERFLOW);
        assert_bdb_err(read_all(&w.finish()), BdbError::BadPage);
    }

    #[test]
    fn overflow_chain_ends_before_tlen() {
        // The chain's last page stops short of the requested tlen: the
        // writer allocated three full pages (tlen 8240), but the middle
        // page's `next` is zeroed, so only 8140 bytes are served.
        let v: Vec<u8> = (0..8240).map(|i| (i % 251) as u8).collect();
        let mut w = scaffold(4096, false, 2, 3, 7);
        let recs: Vec<Rec> = vec![(Slot::Inline(b"k".to_vec()), Slot::Overflow(v), false)];
        w.leaf(3, &recs, 4);
        // Page 5 is the second chain page; break its `next` (16..20).
        w.pages[5_usize][16..20].copy_from_slice(&0u32.to_le_bytes());
        assert_bdb_err(read_all(&w.finish()), BdbError::BrokenOverflow);
    }

    #[test]
    fn two_items_sharing_one_overflow_page() {
        // Two overflow items whose first chain pages are both page 4:
        // the chain keeps `seen`, so the second item's first fetch
        // revisits a page already consumed by the first item's chain.
        let a: Vec<u8> = (0..4000).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..4000).map(|i| ((i * 7) % 251) as u8).collect();
        let mut w = scaffold(4096, false, 2, 3, 6);
        let recs: Vec<Rec> = vec![
            (Slot::Inline(b"a".to_vec()), Slot::Overflow(a), false),
            (Slot::Inline(b"b".to_vec()), Slot::Overflow(b), false),
        ];
        w.leaf(3, &recs, 4);
        // Writer layout at hoff 4064: key a @4064, ref a @4068 (pgno 4),
        // key b @4080, ref b @4084 (pgno 5). Force ref b back to page 4.
        w.put32(3, 4088, 4);
        assert_bdb_err(read_all(&w.finish()), BdbError::PageCycle);
    }

    #[test]
    fn chain_deeper_than_thirty_two() {
        // Outer tree: leaf 1 holds "main"; the sub-tree is a chain of
        // 33 internal pages (3..=35) above one leaf (36), pushing the
        // leaf at depth 33 > MAX_DEPTH.
        let npages = 37;
        let mut w = scaffold(4096, false, 2, 3, npages);
        for pg in 3..=35u32 {
            w.internal(pg, &[(pg + 1, b"x".to_vec())]);
        }
        let recs: Vec<Rec> = vec![(
            Slot::Inline(b"k".to_vec()),
            Slot::Inline(b"v".to_vec()),
            false,
        )];
        w.leaf(36, &recs, npages as u32);
        assert_bdb_err(read_all(&w.finish()), BdbError::PageCycle);
    }

    // ------------------------------------------------------------------
    // 3. proptest: random flips and cuts never panic, never pass bounds.
    // ------------------------------------------------------------------

    // Every read result, success or not: no panic reached this far, and a
    // success stays inside the declared bounds. Shared by the fuzzer
    // cases below.
    fn check_result(res: Result<BdbFile, BdbError>, file_len: usize) {
        let Ok(f) = res else {
            return;
        };
        assert!(f.records.len() <= MAX_RECORDS as usize);
        for (k, v) in &f.records {
            assert!((k.len() as u32) <= MAX_ITEM);
            assert!((v.len() as u32) <= MAX_ITEM);
        }
        let total: usize = f.records.iter().map(|(_, v)| v.len()).sum();
        assert!(total <= file_len);
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 2000,
            max_shrink_iters: 20,
            ..ProptestConfig::default()
        })]
        #[test]
        fn fuzz_never_panics(
            op in any::<u8>(),
            pos in any::<u32>(),
            len in any::<u32>(),
        ) {
            let base = basic_file(4096, false);
            let mut b = base.clone();
            let n = b.len() as u32;
            let p = (pos % n) as usize;
            match op % 4 {
                0 => {
                    *b.get_mut(p).unwrap() ^= 0x5A;
                }
                1 => {
                    *b.get_mut(p).unwrap() ^= 0x5A;
                    *b.get_mut((p + 1) % n as usize).unwrap() ^= 0xA5;
                }
                2 => b.truncate((len % n) as usize),
                _ => b.truncate(((len % n) / 2) as usize),
            }
            check_result(read_all(&b), b.len());
        }

        #[test]
        fn fuzz_header_u16_never_panics(
            page in any::<u32>(),
            slot in 0..=15u32,
            val in any::<u16>(),
        ) {
            // A random u16 written at a random even offset inside the
            // first 32 bytes of a random page: the header fields (LSN,
            // pgno, prev, next, entries, hf_offset, level) in both byte
            // orders.
            let base = basic_file(4096, false);
            let n_pages = base.len() / 4096;
            let mut b = base.clone();
            let off = (page % n_pages as u32) as usize * 4096 + (slot * 2) as usize;
            b[off..off + 2].copy_from_slice(&val.to_le_bytes());
            check_result(read_all(&b), b.len());
        }

        #[test]
        fn fuzz_page_type_never_panics(page in any::<u32>(), ty in 1u8..=13) {
            // A random page's type byte set to 1..=13: the internal,
            // leaf and overflow types Core uses, plus the unobserved
            // ones in between.
            let base = basic_file(4096, false);
            let n_pages = base.len() / 4096;
            let mut b = base.clone();
            b[(page % n_pages as u32) as usize * 4096 + 25] = ty;
            check_result(read_all(&b), b.len());
        }
    }

    // ------------------------------------------------------------------
    // 4. One real Core-produced regtest wallet.
    // ------------------------------------------------------------------

    #[test]
    fn real_regtest_wallet_reads() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/wallet-regtest-plain.dat"
        );
        let bytes = std::fs::read(path).expect("fixture wallet present");
        let f = read_all(&bytes).expect("real wallet reads");
        assert!(f.flushed, "a cleanly stopped Core wallet is flushed");
        assert!(!f.records.is_empty());
        // -keypool=5, 2 new addresses, 1 label (see the card). Core writes
        // the record name as a `std::string` (compact-size length + bytes,
        // src/wallet/walletdb.cpp `HDPUBKEY{...}` & co.), so the prefix is
        // varint(len) ++ name.
        let count = |s: &[u8]| {
            let mut pre = Vec::with_capacity(s.len() + 1);
            pre.push(s.len() as u8); // compact size: one byte for < 0xfd
            pre.extend_from_slice(s);
            f.records
                .iter()
                .filter(|(k, _)| k.starts_with(&pre))
                .count()
        };
        // Counts recorded from the fixture generated by the card's node
        // command line (fresh wallet, -keypool=5, 2 getnewaddress, 1
        // setlabel): 6 key records, no hdpubkey record, 2 name records.
        assert_eq!(count(b"key"), 6);
        assert_eq!(count(b"hdpubkey"), 0);
        assert_eq!(count(b"name"), 2);
    }
}
