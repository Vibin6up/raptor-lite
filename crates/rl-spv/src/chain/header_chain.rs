//! [`HeaderChain`]: linkage validation, chainwork accumulation, most-work
//! fork choice, and the ChainLock **pin** primitive (PLAN §5.4).
//!
//! Nodes connect by hash. A header whose parent is not (yet) known is kept
//! *unlinked*; when its parent later connects — or a matching checkpoint
//! seeds — it (and everything above it) becomes *anchored* and gains
//! `(height, work)`. Only anchored nodes count for fork choice, and a branch
//! that reaches [`MINIMUM_CHAIN_WORK_HEIGHT`] with less than
//! [`MINIMUM_CHAIN_WORK`] is rejected with a typed [`ChainError`] — never a
//! panic (rule 5).
//!
//! `pin(hash)` records a ChainLock anchor: fork choice then refuses to
//! switch the best chain to a tip that would orphan a pinned block ("never
//! reorg below a pinned block"). ChainLock *validation* itself is P3-A2 —
//! this card supplies the primitive, exercised here without CLs.

use std::collections::{HashMap, HashSet};

use rl_primitives::block::{BlockHash, BlockHeader};

use crate::chain::work::block_work;
use crate::store::checkpoints::{
    Checkpoint, CheckpointTable, GENESIS, MAINNET, MINIMUM_CHAIN_WORK, MINIMUM_CHAIN_WORK_HEIGHT,
};
use crate::store::error::U256;

/// Errors returned by [`HeaderChain`] operations (typed, never a panic).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChainError {
    /// The branch of `hash` never reaches a seeded checkpoint (walk-up
    /// stopped at `stuck_hash`).
    #[error(
        "branch {hash} is not anchored to any checkpoint (walk-up stopped at {stuck_hash}, height {stuck_height:?})"
    )]
    NotAnchored {
        hash: BlockHash,
        stuck_hash: BlockHash,
        stuck_height: Option<u64>,
    },

    /// A more-work tip would orphan a pinned (ChainLocked) block.
    #[error("fork choice refused: switching to {new_tip} would orphan pinned block {pin}")]
    ReorgBelowPin { pin: BlockHash, new_tip: BlockHash },

    /// A branch reached the nMinimumChainWork height with less work than
    /// the floor.
    #[error("chainwork {have} at height {height} is below the minimum {minimum}")]
    BelowMinimumChainWork {
        height: u64,
        have: U256,
        minimum: U256,
    },

    /// A node resolved to the height of a seeded checkpoint but carries a
    /// different hash (finding 048): it and its descendants stay unanchored.
    #[error("header {hash} at height {height} conflicts with checkpoint {checkpoint}")]
    ConflictsWithCheckpoint {
        height: u64,
        hash: BlockHash,
        checkpoint: BlockHash,
    },

    /// No such node in the chain.
    #[error("unknown node {hash}")]
    UnknownNode { hash: BlockHash },
}

/// One in-memory chain node.
#[derive(Debug, Clone)]
pub struct Node {
    /// The connected header (seeded trust roots exist without one until the
    /// header itself arrives).
    pub header: Option<BlockHeader>,
    /// Parent hash (`None` for a root without a parent, e.g. a seeded
    /// checkpoint seen before its header).
    pub parent: Option<BlockHash>,
    /// Height / cumulative chain work — `Some` once the branch is anchored
    /// to a seeded checkpoint (or the genesis anchor).
    pub height: Option<u64>,
    pub work: Option<U256>,
}

impl Node {
    /// True once the branch reaches a seeded checkpoint.
    pub fn is_anchored(&self) -> bool {
        self.work.is_some()
    }
}

/// How a node resolved its (height, work).
#[derive(Clone, Copy)]
enum Resolution {
    /// From a known parent: `(parent_height, parent_work)` — this node's own
    /// block work is added on top.
    Parent(u64, U256),
    /// The node itself is a seeded trust point: `(height, work)` already
    /// include this block (trust-point invariant).
    Self_(u64, U256),
}

/// In-memory chain state over stored headers (PLAN §5.4).
#[derive(Debug)]
pub struct HeaderChain {
    nodes: HashMap<BlockHash, Node>,
    children: HashMap<BlockHash, Vec<BlockHash>>,
    /// Seeded trust points: `(height, hash) -> cumulative chainwork there`.
    anchors: HashMap<(u64, BlockHash), U256>,
    /// Heights that carry a seeded trust point (index over `anchors`, so the
    /// per-header checkpoint check is one set lookup).
    anchor_heights: HashSet<u64>,
    best: Option<BlockHash>,
    /// ChainLock pin set: fork choice never orphans these (PLAN §5.4).
    pinned: HashSet<BlockHash>,
    /// Heights at/below which the work floor applies.
    min_height: u64,
    min_work: U256,
}

impl Default for HeaderChain {
    fn default() -> Self {
        Self::new()
    }
}

impl HeaderChain {
    /// Mainnet chain state: enforces `nMinimumChainWork` at 1352257.
    pub fn new() -> Self {
        Self::with_minimum(MINIMUM_CHAIN_WORK_HEIGHT, MINIMUM_CHAIN_WORK)
    }

    /// A chain with an explicit work floor (regtest / tests): no floor at
    /// 0.
    pub fn with_minimum(min_height: u64, min_work: U256) -> Self {
        Self {
            nodes: HashMap::new(),
            children: HashMap::new(),
            anchors: HashMap::new(),
            anchor_heights: HashSet::new(),
            best: None,
            pinned: HashSet::new(),
            min_height,
            min_work,
        }
    }

    /// Seed the genesis anchor plus every row of `table` as trust points.
    pub fn seed_table(&mut self, table: &CheckpointTable) -> Result<(), ChainError> {
        self.seed_genesis()?;
        for cp in table.as_slice().iter().copied() {
            if cp.height == 0 {
                continue; // the GENESIS anchor already covers it
            }
            self.seed_checkpoint(cp)?;
        }
        Ok(())
    }

    /// Mainnet state with all embedded checkpoints seeded (including the
    /// genesis anchor), ready to receive headers. The embedded table is a
    /// compile-time constant validated by `checkpoints::tests`.
    pub fn from_mainnet() -> Result<Self, ChainError> {
        let mut c = Self::new();
        c.seed_genesis()?;
        for cp in MAINNET.iter().copied() {
            c.seed_checkpoint(cp)?;
        }
        Ok(c)
    }

    /// Seed the genesis anchor (window [0..=0]; work 0x800, node-captured).
    pub fn seed_genesis(&mut self) -> Result<(), ChainError> {
        self.seed_anchor(GENESIS.height, GENESIS.hash, GENESIS.chainwork)
    }

    /// Seed one checkpoint as a trust point.
    pub fn seed_checkpoint(&mut self, cp: Checkpoint) -> Result<(), ChainError> {
        self.seed_anchor(cp.height, cp.hash, cp.chainwork)
    }

    /// Record `(height, hash)` as a trust point carrying `work` of
    /// cumulative chain work, and resolve any already-connected subtree this
    /// completes.
    ///
    /// A trust point whose chain work violates the work floor is rejected
    /// with a typed error (the anchor is not recorded).
    pub fn seed_anchor(
        &mut self,
        height: u64,
        hash: BlockHash,
        work: U256,
    ) -> Result<(), ChainError> {
        if height >= self.min_height && work < self.min_work {
            return Err(ChainError::BelowMinimumChainWork {
                height,
                have: work,
                minimum: self.min_work,
            });
        }
        self.anchors.insert((height, hash), work);
        self.anchor_heights.insert(height);
        let mut first_err: Option<ChainError> = None;
        // (a) the anchored block itself may already be connected, unlinked.
        if self.nodes.get(&hash).is_some_and(|n| !n.is_anchored())
            && let Err(e) = self.anchor_node(hash, height, work)
        {
            first_err.get_or_insert(e);
        }
        // (b) children waiting on this parent. A refused child does not stop
        // its siblings from anchoring.
        if let Some(kids) = self.children.get(&hash) {
            let kids = kids.clone();
            for k in kids {
                if let Err(e) = self.resolve_child(k, height, work) {
                    first_err.get_or_insert(e);
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Why a node resolving to `(height, work)` must not be anchored, if it
    /// must not (finding 048): its height carries a seeded checkpoint with a
    /// different hash, or it crosses the work floor with too little work.
    /// Applied on every anchoring path, so arrival order cannot change the
    /// answer. Regtest (no checkpoints above genesis, floor 0) never hits it.
    fn refusal(&self, hash: BlockHash, height: u64, work: U256) -> Option<ChainError> {
        if self.anchor_heights.contains(&height)
            && !self.anchors.contains_key(&(height, hash))
            && let Some(&(_, checkpoint)) = self.anchors.keys().find(|(ah, _)| *ah == height)
        {
            return Some(ChainError::ConflictsWithCheckpoint {
                height,
                hash,
                checkpoint,
            });
        }
        if height >= self.min_height && work < self.min_work {
            return Some(ChainError::BelowMinimumChainWork {
                height,
                have: work,
                minimum: self.min_work,
            });
        }
        None
    }

    fn resolve_child(
        &mut self,
        k: BlockHash,
        parent_height: u64,
        parent_work: U256,
    ) -> Result<(), ChainError> {
        let bits = self
            .nodes
            .get(&k)
            .and_then(|n| n.header.as_ref())
            .map(|hd| hd.bits)
            .unwrap_or(0);
        self.anchor_node(k, parent_height + 1, parent_work + block_work(bits))
    }

    /// Set `(height, work)` on `h` (if still unanchored) and propagate to
    /// all unanchored descendants; update the best tip as it goes.
    ///
    /// A node that [`Self::refusal`] rejects stays unanchored and its
    /// descendants are not visited (so none of them can become best); the
    /// first such error is returned after the rest of the subtree is done.
    fn anchor_node(&mut self, h: BlockHash, height: u64, work: U256) -> Result<(), ChainError> {
        if self.nodes.get(&h).is_none_or(|n| n.is_anchored()) {
            return Ok(());
        }
        let mut stack = vec![(h, height, work)];
        let mut first_err: Option<ChainError> = None;
        while let Some((cur, ch, cw)) = stack.pop() {
            if self.nodes.get(&cur).is_none_or(|n| n.is_anchored()) {
                continue;
            }
            if let Some(e) = self.refusal(cur, ch, cw) {
                first_err.get_or_insert(e);
                continue;
            }
            // Anchor only nodes that exist and are still unanchored.
            let anchored_now = match self.nodes.get_mut(&cur).filter(|n| n.work.is_none()) {
                Some(n) => {
                    n.height = Some(ch);
                    n.work = Some(cw);
                    true
                }
                None => false,
            };
            if !anchored_now {
                continue; // already anchored by another path
            }
            if let Some(kids) = self.children.get(&cur) {
                let kids = kids.clone();
                for k in kids {
                    if let Some(kn) = self.nodes.get(&k) {
                        if kn.is_anchored() {
                            continue;
                        }
                        let bits = kn.header.map(|hd| hd.bits).unwrap_or(0);
                        stack.push((k, ch + 1, cw + block_work(bits)));
                    }
                }
            }
            if first_err.is_none()
                && let Err(e) = self.consider_best(cur)
            {
                first_err = Some(e);
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Connect a header: link it to its parent, resolve its `(height, work)`
    /// if the parent (or the node's own hash as a trust point) is known,
    /// propagate to descendants, and update the best tip if warranted.
    ///
    /// A header whose parent is unknown is stored *unlinked* — it anchors
    /// automatically when its parent later connects or the matching
    /// checkpoint seeds (out-of-order arrival is normal during sync).
    ///
    /// Typed errors: a branch that hits the work floor fails with
    /// [`ChainError::BelowMinimumChainWork`] (the node is still recorded,
    /// unlinked); so does a header at a seeded checkpoint's height whose hash
    /// differs ([`ChainError::ConflictsWithCheckpoint`]). Both refusals also
    /// apply when the header anchors later through a parent that arrived
    /// after it, and nothing above a refused header is anchored. A new best
    /// tip that would orphan a pinned block fails with
    /// [`ChainError::ReorgBelowPin`].
    pub fn connect(&mut self, header: &BlockHeader) -> Result<BlockHash, ChainError> {
        let h = header.hash();
        if self.nodes.contains_key(&h) {
            return Ok(h);
        }
        // `prev_block` (and every other hash in this module) holds Core's
        // stored (wire) bytes — AGENTS.md rule 7 — so the parent lookup
        // compares stored-order hashes directly; no display-order
        // normalisation is performed here (F30: an earlier comment claimed
        // one that the code never did).
        let prev = header.prev_block;
        let resolution = if prev == BlockHash::ZERO {
            // Null parent: only the genesis anchor may complete it.
            self.anchors.get(&(0, h)).map(|w| Resolution::Self_(0, *w))
        } else if let Some(pn) = self.nodes.get(&prev) {
            pn.work
                .and_then(|w| pn.height.map(|ph| Resolution::Parent(ph, w)))
        } else {
            self.anchors
                .iter()
                .find(|((_, ah), _)| *ah == prev)
                .map(|((ph, _), w)| Resolution::Parent(*ph, *w))
        };
        let resolution = resolution.or_else(|| {
            self.anchors
                .iter()
                .find(|((_, ah), _)| *ah == h)
                .map(|((ah, _), w)| Resolution::Self_(*ah, *w))
        });
        let (height, work) = match resolution {
            Some(Resolution::Parent(ph, pw)) => {
                let hh = ph + 1;
                let ww = pw + block_work(header.bits);
                if let Some(e) = self.refusal(h, hh, ww) {
                    self.store_unlinked(header, prev);
                    return Err(e);
                }
                (Some(hh), Some(ww))
            }
            Some(Resolution::Self_(ah, aw)) => {
                if ah >= self.min_height && aw < self.min_work {
                    self.store_unlinked(header, prev);
                    return Err(ChainError::BelowMinimumChainWork {
                        height: ah,
                        have: aw,
                        minimum: self.min_work,
                    });
                }
                (Some(ah), Some(aw))
            }
            None => (None, None),
        };
        self.nodes.insert(
            h,
            Node {
                header: Some(*header),
                parent: Some(prev),
                height,
                work,
            },
        );
        self.children.entry(prev).or_default().push(h);
        if let (Some(hh), Some(ww)) = (height, work) {
            // A refused child (checkpoint conflict, work floor) neither stops
            // its siblings from anchoring nor keeps `h` out of fork choice.
            let mut first_err: Option<ChainError> = None;
            if let Some(kids) = self.children.get(&h) {
                let kids = kids.clone();
                for k in kids {
                    if let Err(e) = self.resolve_child(k, hh, ww) {
                        first_err.get_or_insert(e);
                    }
                }
            }
            if let Err(e) = self.consider_best(h) {
                first_err.get_or_insert(e);
            }
            if let Some(e) = first_err {
                return Err(e);
            }
        }
        Ok(h)
    }

    fn store_unlinked(&mut self, header: &BlockHeader, prev: BlockHash) {
        self.nodes.insert(
            header.hash(),
            Node {
                header: Some(*header),
                parent: Some(prev),
                height: None,
                work: None,
            },
        );
    }

    /// Update the best tip if `h` (already anchored) carries more work than
    /// the current best — unless the switch would orphan a pinned block
    /// (PLAN §5.4), which fails with [`ChainError::ReorgBelowPin`].
    fn consider_best(&mut self, h: BlockHash) -> Result<(), ChainError> {
        let work = match self.nodes.get(&h).and_then(|n| n.work) {
            Some(w) => w,
            None => return Ok(()),
        };
        let Some(best) = self.best else {
            self.best = Some(h);
            return Ok(());
        };
        let best_work = self
            .nodes
            .get(&best)
            .and_then(|n| n.work)
            .unwrap_or(U256::ZERO);
        if work <= best_work {
            return Ok(());
        }
        for p in self.pinned.iter() {
            if *p == h {
                continue;
            }
            if self.is_ancestor(*p, best) && !self.is_ancestor(*p, h) {
                return Err(ChainError::ReorgBelowPin {
                    pin: *p,
                    new_tip: h,
                });
            }
        }
        self.best = Some(h);
        Ok(())
    }

    /// Record a ChainLock anchor: fork choice will never switch the best
    /// chain to a tip that orphans `hash` (PLAN §5.4).
    ///
    /// `hash` is in display byte order — the value [`BlockHeader::hash`]
    /// returns (see `crate::chain::hashes`).
    ///
    /// The node must exist ([`ChainError::UnknownNode`] otherwise).
    /// ChainLock *validation* is P3-A2.
    pub fn pin(&mut self, hash: BlockHash) -> Result<(), ChainError> {
        if !self.nodes.contains_key(&hash) {
            return Err(ChainError::UnknownNode { hash });
        }
        self.pinned.insert(hash);
        Ok(())
    }

    /// Whether `hash` is currently pinned.
    pub fn is_pinned(&self, hash: BlockHash) -> bool {
        self.pinned.contains(&hash)
    }

    /// True if `a` is an ancestor of (or equal to) `b` — walk-up from `b`
    /// following parents; stops at a root or an unknown parent.
    pub fn is_ancestor(&self, a: BlockHash, b: BlockHash) -> bool {
        let mut cur = Some(b);
        while let Some(c) = cur {
            if c == a {
                return true;
            }
            cur = self.nodes.get(&c).and_then(|n| n.parent);
        }
        false
    }

    /// Verify that `hash`'s branch reaches a seeded checkpoint (or the
    /// genesis anchor). Already-anchored nodes pass immediately; an unlinked
    /// branch fails with [`ChainError::NotAnchored`] carrying the walk-up
    /// stop point.
    pub fn verify(&self, hash: BlockHash) -> Result<(), ChainError> {
        let Some(n) = self.nodes.get(&hash) else {
            return Err(ChainError::UnknownNode { hash });
        };
        if n.is_anchored() {
            return Ok(());
        }
        let mut cur = hash;
        let mut seen = 0usize;
        loop {
            if seen > self.nodes.len() {
                return Err(ChainError::NotAnchored {
                    hash,
                    stuck_hash: cur,
                    stuck_height: None,
                });
            }
            seen += 1;
            let n = match self.nodes.get(&cur) {
                Some(n) => n,
                None => {
                    return Err(ChainError::NotAnchored {
                        hash,
                        stuck_hash: cur,
                        stuck_height: None,
                    });
                }
            };
            match n.parent {
                Some(p) => {
                    if self.anchors.keys().any(|&(_, ah)| ah == p) {
                        return Ok(());
                    }
                    if !self.nodes.contains_key(&p) {
                        return Err(ChainError::NotAnchored {
                            hash,
                            stuck_hash: p,
                            stuck_height: n.height,
                        });
                    }
                    cur = p;
                }
                None => {
                    if self.anchors.keys().any(|&(_, ah)| ah == cur) {
                        return Ok(());
                    }
                    return Err(ChainError::NotAnchored {
                        hash,
                        stuck_hash: cur,
                        stuck_height: n.height,
                    });
                }
            }
        }
    }

    /// Look up a node by hash.
    pub fn node(&self, hash: BlockHash) -> Option<&Node> {
        self.nodes.get(&hash)
    }

    /// Look up a connected header by hash.
    pub fn header(&self, hash: BlockHash) -> Option<&BlockHeader> {
        self.node(hash).and_then(|n| n.header.as_ref())
    }

    /// The best (most-work, pin-safe) node.
    pub fn best(&self) -> Option<&Node> {
        self.best.and_then(|b| self.nodes.get(&b))
    }

    /// The best (most-work, pin-safe) tip hash.
    pub fn best_hash(&self) -> Option<BlockHash> {
        self.best
    }

    /// Number of connected nodes (linked or unlinked).
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether no nodes are connected.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The best chain, tip first, down to its root (a seeded root or the
    /// earliest stored node).
    pub fn best_chain(&self) -> Vec<BlockHash> {
        let mut out = Vec::new();
        let Some(start) = self.best else {
            return out;
        };
        let mut cur = start;
        loop {
            out.push(cur);
            cur = match self.nodes.get(&cur).and_then(|n| n.parent) {
                Some(p) if self.nodes.contains_key(&p) => p,
                _ => return out,
            };
        }
    }
}
