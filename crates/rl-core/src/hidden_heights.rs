//! P6-X123: the mainnet blocks a private import must read in full.
//!
//! Core never puts a future or an asset transaction (v3, types 7..=10) into a
//! filtered block, so the scan cannot see one. Few blocks hold any: this is
//! their list up to [`LIST_END`], built from Core's block files by
//! `cargo xtask hidden-list` (docs/RELEASE.md). Every block above its end is
//! read in full, so an old list only costs more reads and misses nothing, and
//! a listed block that holds none only costs one read.

use std::sync::{Arc, OnceLock};

/// The list is complete up to this height.
pub const LIST_END: u64 = 1_484_000;

/// The heights as LEB128 deltas, the first from 0.
static MAINNET: &[u8] = include_bytes!("hidden_heights_mainnet.bin");

/// The blocks up to `end` that hold a hidden transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HiddenList {
    /// Strictly ascending, none above `end`.
    heights: Vec<u64>,
    end: u64,
}

impl HiddenList {
    /// Mainnet's list. One that does not decode (a build fault; pinned by the
    /// test below) counts as none: every block is read in full then.
    pub fn mainnet() -> Arc<Self> {
        static LIST: OnceLock<Arc<HiddenList>> = OnceLock::new();
        LIST.get_or_init(|| {
            Arc::new(
                decode(MAINNET, LIST_END)
                    .map(|heights| Self {
                        heights,
                        end: LIST_END,
                    })
                    .unwrap_or_default(),
            )
        })
        .clone()
    }

    /// A list of one's own, for tests.
    pub fn from_heights(mut heights: Vec<u64>, end: u64) -> Self {
        heights.retain(|h| *h <= end);
        heights.sort_unstable();
        heights.dedup();
        Self { heights, end }
    }

    /// The list says nothing about the blocks above this height.
    pub fn end(&self) -> u64 {
        self.end
    }

    /// How many heights are listed.
    pub fn len(&self) -> usize {
        self.heights.len()
    }

    /// Is no height listed?
    pub fn is_empty(&self) -> bool {
        self.heights.is_empty()
    }

    /// The listed heights in `(after, up_to]`.
    pub fn listed(&self, after: u64, up_to: u64) -> &[u64] {
        let from = self.heights.partition_point(|h| *h <= after);
        let to = self.heights.partition_point(|h| *h <= up_to);
        self.heights.get(from..to).unwrap_or_default()
    }
}

/// The heights of `bytes`; `None` unless they ascend strictly, stay at or
/// below `end`, and the last delta is whole.
fn decode(bytes: &[u8], end: u64) -> Option<Vec<u64>> {
    let mut heights: Vec<u64> = Vec::new();
    let mut delta = 0u64;
    let mut shift = 0u32;
    for b in bytes {
        let low = u64::from(b & 0x7f);
        // Four bytes hold any height a block can have.
        if shift > 21 {
            return None;
        }
        delta |= low << shift;
        shift += 7;
        if b & 0x80 != 0 {
            continue;
        }
        let height = match heights.last() {
            Some(_) if delta == 0 => return None,
            Some(last) => last.checked_add(delta)?,
            None => delta,
        };
        if height > end {
            return None;
        }
        heights.push(height);
        (delta, shift) = (0, 0);
    }
    (shift == 0).then_some(heights)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo xtask hidden-list` prints these four numbers.
    #[test]
    fn the_mainnet_list_decodes() {
        let heights = decode(MAINNET, LIST_END).unwrap();
        assert_eq!(heights.len(), 2_638);
        assert_eq!(heights.first(), Some(&420_421));
        assert_eq!(heights.last(), Some(&1_482_008));
        assert!(heights.windows(2).all(|w| w[0] < w[1]));
        let sha: String = rl_primitives::hash::sha256(MAINNET)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            sha,
            "630530efc4ec959584e1171d6a15caf01d98590194e2ffe963db40b133392743"
        );
        let list = HiddenList::mainnet();
        assert_eq!((list.len(), list.end()), (2_638, LIST_END));
        assert_eq!(list.listed(0, LIST_END), heights);
    }

    #[test]
    fn a_range_is_open_below_and_closed_above() {
        let list = HiddenList::from_heights(vec![30, 10, 20, 20, 41], 40);
        assert_eq!(list.listed(0, 100), [10, 20, 30]);
        assert_eq!(list.listed(10, 30), [20, 30]);
        assert_eq!(list.listed(10, 29), [20]);
        assert_eq!(list.listed(30, 30), [0u64; 0]);
        assert_eq!(list.listed(50, 20), [0u64; 0]);
        assert!(HiddenList::default().is_empty());
    }

    #[test]
    fn broken_bytes_are_no_list() {
        assert_eq!(
            decode(&[5, 127, 1, 155, 155, 1], 20_000).unwrap()[3],
            20_000
        );
        assert_eq!(decode(&[], 10), Some(Vec::new()));
        // Above the end; the same height twice; cut; a delta no height has.
        assert_eq!(decode(&[5, 127, 1, 155, 155, 1], 19_999), None);
        assert_eq!(decode(&[5, 0], 10), None);
        assert_eq!(decode(&[5, 0x80], 10), None);
        assert_eq!(decode(&[0xff; 12], u64::MAX), None);
        assert_eq!(decode(&[0x80, 0x80, 0x80, 0x80, 1], u64::MAX), None);
    }
}
