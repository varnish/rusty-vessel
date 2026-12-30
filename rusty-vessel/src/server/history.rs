// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Bounded retention of finished transactions for past-replay.
//!
//! Two flat deques ("lanes") share one clock: the single lane holds a
//! chain ref for every finalized transaction, the tree lane a tree
//! ref for every completed tree. Each entry is stamped with the tick
//! current at insertion; advancing the clock releases entries once
//! the clock has moved `depth` past their stamp, so the retention
//! window is `depth` ticks.
//!
//! Each lane numbers its entries with a monotonic insertion sequence.
//! The replay boundary is a plain sequence number - never reused, so
//! a replay cursor reads an evicted prefix as "that past is gone"
//! instead of aliasing fresh data - and replay reads clone bounded
//! chunks by sequence range, capping pinning at the chunk size.
//!
//! The deques find their high-water capacity and stay there: inserts
//! at equilibrium are allocation-free on the finalize hot path, and
//! evictions pop into reusable scratch buffers whose refs drop
//! outside the lock.
//!
//! The component owns no clock: time advances only through
//! [`History::tick`] / [`History::advance`], driven by the server's
//! interval task or by external policy. Retention is best-effort by
//! design - eviction releases the lane's refs, but nodes stay alive
//! while other holders remain.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::node::local::{LocalChainRef, LocalStore, LocalTreeRef};
use crate::node::{Chain, Ref, RefKindMarker, Tree};

/// Clock stamp on a retained entry; the entry expires once the clock
/// has advanced `depth` past it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TickId(u64);

/// Replay boundary captured at query registration: each lane's
/// insertion sequence number at that instant (the count of entries
/// ever inserted). A position only - pins nothing, never reused.
#[derive(Clone, Copy, Debug)]
pub struct Watermark {
    pub singles: u64,
    pub trees: u64,
}

/// One lane of retained entries: a flat ring of `(stamp, ref)` pairs
/// in insertion order. The front entry's sequence number is
/// `next_seq - entries.len()`.
struct Lane<K: RefKindMarker> {
    entries: VecDeque<(TickId, Ref<Arc<LocalStore>, K>)>,
    next_seq: u64,
    /// Warm eviction buffer, returned empty after every purge so
    /// steady-state evictions stay allocation-free.
    scratch: Vec<Ref<Arc<LocalStore>, K>>,
}

impl<K: RefKindMarker> Lane<K> {
    fn new() -> Self {
        Lane {
            entries: VecDeque::new(),
            next_seq: 0,
            scratch: Vec::new(),
        }
    }

    fn front_seq(&self) -> u64 {
        self.next_seq - self.entries.len() as u64
    }

    fn insert(&mut self, now: TickId, entry: Ref<Arc<LocalStore>, K>) {
        self.entries.push_back((now, entry));
        self.next_seq += 1;
    }

    /// Pop every entry stamped at or before `cutoff` into `out`,
    /// never shrinking the lane below `min` entries (the retention
    /// floor: age expires nothing when there is nothing newer).
    fn purge(&mut self, cutoff: TickId, min: usize, out: &mut Vec<Ref<Arc<LocalStore>, K>>) {
        while self.entries.len() > min {
            let Some((stamp, _)) = self.entries.front() else {
                break;
            };
            if *stamp > cutoff {
                break;
            }
            out.push(self.entries.pop_front().unwrap().1);
        }
    }

    /// Clone up to `max` entries with sequence numbers in
    /// `[from, until)`, skipping any prefix already evicted. Returns
    /// the cursor for the next call and the clones; an empty Vec
    /// means the range is exhausted.
    fn chunk(&self, from: u64, until: u64, max: usize) -> (u64, Vec<Ref<Arc<LocalStore>, K>>) {
        let start = from.max(self.front_seq());
        let end = until
            .min(self.next_seq)
            .min(start.saturating_add(max as u64));
        if start >= end {
            return (start, Vec::new());
        }
        let lo = (start - self.front_seq()) as usize;
        let hi = (end - self.front_seq()) as usize;
        let cloned = self.entries.range(lo..hi).map(|(_, r)| r.clone()).collect();
        (end, cloned)
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// The retention component: both lanes behind one lock, sharing one
/// clock. Depth 0 disables retention entirely; inserts become no-ops
/// and [`History::watermark`] reports `None`.
pub struct History {
    depth: usize,
    min_retain: usize,
    inner: Mutex<Inner>,
}

struct Inner {
    now: TickId,
    singles: Lane<Chain>,
    trees: Lane<Tree>,
}

impl History {
    pub fn new(depth: usize, min_retain: usize) -> Self {
        History {
            depth,
            min_retain,
            inner: Mutex::new(Inner {
                now: TickId(0),
                singles: Lane::new(),
                trees: Lane::new(),
            }),
        }
    }

    /// Whether retention is enabled (configured depth is non-zero).
    pub fn enabled(&self) -> bool {
        self.depth > 0
    }

    /// Configured retention window depth in ticks.
    pub fn depth(&self) -> usize {
        self.depth
    }

    /// Per-lane floor that tick expiry never shrinks a lane below.
    /// Memory pressure ([`Self::release_oldest`]) ignores it: live
    /// traffic always wins over the past.
    pub fn min_retain(&self) -> usize {
        self.min_retain
    }

    /// Retain a finalized transaction on the single lane.
    pub fn insert_single(&self, node: &LocalChainRef) {
        if !self.enabled() {
            return;
        }
        let entry = node.clone();
        let mut inner = self.inner.lock().unwrap();
        let now = inner.now;
        inner.singles.insert(now, entry);
    }

    /// Retain a completed tree on the tree lane.
    pub fn insert_tree(&self, tree: &LocalTreeRef) {
        if !self.enabled() {
            return;
        }
        let entry = tree.clone();
        let mut inner = self.inner.lock().unwrap();
        let now = inner.now;
        inner.trees.insert(now, entry);
    }

    /// Return the (emptied) eviction buffers as warm scratch and
    /// report how many entries they released. The refs drop here,
    /// outside the lock - dec cascades can be long and must not stall
    /// finalize-path inserts.
    fn finish_release(
        &self,
        mut singles: Vec<LocalChainRef>,
        mut trees: Vec<LocalTreeRef>,
    ) -> usize {
        let released = singles.len() + trees.len();
        singles.clear();
        trees.clear();
        let mut inner = self.inner.lock().unwrap();
        inner.singles.scratch = singles;
        inner.trees.scratch = trees;
        released
    }

    /// Advance the shared clock one step. Returns the number of
    /// entries released.
    pub fn tick(&self) -> usize {
        self.advance(1)
    }

    /// Advance the shared clock `n` steps at once (pressure-driven
    /// fast-forward). Returns the number of entries released.
    pub fn advance(&self, n: usize) -> usize {
        if !self.enabled() || n == 0 {
            return 0;
        }
        let (singles_out, trees_out) = {
            let mut inner = self.inner.lock().unwrap();
            inner.now = TickId(inner.now.0 + n as u64);
            let mut singles_out = std::mem::take(&mut inner.singles.scratch);
            let mut trees_out = std::mem::take(&mut inner.trees.scratch);
            if let Some(cutoff) = inner.now.0.checked_sub(self.depth as u64) {
                let inner = &mut *inner;
                inner
                    .singles
                    .purge(TickId(cutoff), self.min_retain, &mut singles_out);
                inner
                    .trees
                    .purge(TickId(cutoff), self.min_retain, &mut trees_out);
            }
            (singles_out, trees_out)
        };
        self.finish_release(singles_out, trees_out)
    }

    /// Release up to `max` of the oldest retained entries, oldest
    /// stamp first across both lanes, without advancing the clock
    /// (the NoSpace emergency path). Returns the number released; 0
    /// when the lanes hold nothing.
    pub fn release_oldest(&self, max: usize) -> usize {
        if !self.enabled() || max == 0 {
            return 0;
        }
        let (singles_out, trees_out) = {
            let mut inner = self.inner.lock().unwrap();
            let mut singles_out = std::mem::take(&mut inner.singles.scratch);
            let mut trees_out = std::mem::take(&mut inner.trees.scratch);
            let inner = &mut *inner;
            for _ in 0..max {
                let single = inner.singles.entries.front().map(|(t, _)| *t);
                let tree = inner.trees.entries.front().map(|(t, _)| *t);
                match (single, tree) {
                    (None, None) => break,
                    (Some(_), None) => {
                        singles_out.push(inner.singles.entries.pop_front().unwrap().1)
                    }
                    (None, Some(_)) => trees_out.push(inner.trees.entries.pop_front().unwrap().1),
                    (Some(s), Some(t)) => {
                        if s <= t {
                            singles_out.push(inner.singles.entries.pop_front().unwrap().1)
                        } else {
                            trees_out.push(inner.trees.entries.pop_front().unwrap().1)
                        }
                    }
                }
            }
            (singles_out, trees_out)
        };
        self.finish_release(singles_out, trees_out)
    }

    /// The replay boundary as of now, or `None` when retention is
    /// disabled.
    pub fn watermark(&self) -> Option<Watermark> {
        if !self.enabled() {
            return None;
        }
        let inner = self.inner.lock().unwrap();
        Some(Watermark {
            singles: inner.singles.next_seq,
            trees: inner.trees.next_seq,
        })
    }

    /// Clone up to `max` single-lane entries with sequence numbers in
    /// `[from, until)`, skipping any prefix already evicted (that
    /// past is gone). Returns the cursor for the next call and the
    /// clones; an empty Vec means the range is exhausted.
    pub fn singles_chunk(&self, from: u64, until: u64, max: usize) -> (u64, Vec<LocalChainRef>) {
        if !self.enabled() {
            return (from, Vec::new());
        }
        self.inner.lock().unwrap().singles.chunk(from, until, max)
    }

    /// Clone up to `max` tree-lane entries with sequence numbers in
    /// `[from, until)`; see [`Self::singles_chunk`].
    pub fn trees_chunk(&self, from: u64, until: u64, max: usize) -> (u64, Vec<LocalTreeRef>) {
        if !self.enabled() {
            return (from, Vec::new());
        }
        self.inner.lock().unwrap().trees.chunk(from, until, max)
    }

    /// Entry counts currently retained: `(singles, trees)`.
    pub fn counts(&self) -> (usize, usize) {
        let inner = self.inner.lock().unwrap();
        (inner.singles.len(), inner.trees.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::Xid;
    use crate::node::local::LocalStoreHandle;

    fn test_store() -> LocalStoreHandle {
        LocalStore::new(65536, 4096)
    }

    fn make_chain(store: &LocalStoreHandle, xid: u64) -> LocalChainRef {
        store
            .new_node(Xid::new(xid).unwrap(), 0)
            .unwrap()
            .into_tree_node()
            .as_chain()
    }

    fn make_tree(store: &LocalStoreHandle, xid: u64) -> LocalTreeRef {
        store
            .new_node(Xid::new(xid).unwrap(), 0)
            .unwrap()
            .into_tree_node()
    }

    #[test]
    fn depth_zero_disables_retention() {
        let store = test_store();
        let baseline = store.nodes_in_use();
        let history = History::new(0, 0);

        assert!(!history.enabled());
        history.insert_single(&make_chain(&store, 1));
        history.insert_tree(&make_tree(&store, 2));
        assert_eq!(history.counts(), (0, 0));
        assert_eq!(
            store.nodes_in_use(),
            baseline,
            "disabled history must not retain nodes"
        );
        assert_eq!(history.tick(), 0);
        assert_eq!(history.release_oldest(16), 0);
        assert!(history.watermark().is_none());
        let (cursor, chunk) = history.singles_chunk(0, u64::MAX, usize::MAX);
        assert_eq!(cursor, 0);
        assert!(chunk.is_empty());
    }

    #[test]
    fn insert_retains_and_expiry_releases() {
        let store = test_store();
        let baseline = store.nodes_in_use();
        let history = History::new(2, 0);

        history.insert_single(&make_chain(&store, 1));
        assert_eq!(history.counts(), (1, 0));
        assert_eq!(
            store.nodes_in_use(),
            baseline + 1,
            "the lane's ref must keep the node alive"
        );

        // Depth 2: the entry survives the first tick and expires on
        // the second.
        assert_eq!(history.tick(), 0);
        assert_eq!(store.nodes_in_use(), baseline + 1);
        assert_eq!(history.tick(), 1, "second tick must release the entry");
        assert_eq!(history.counts(), (0, 0));
        assert_eq!(
            store.nodes_in_use(),
            baseline,
            "expiry must free the node once the lane was the last holder"
        );
    }

    #[test]
    fn lanes_expire_in_lockstep() {
        let store = test_store();
        let history = History::new(2, 0);

        history.insert_single(&make_chain(&store, 1));
        history.insert_tree(&make_tree(&store, 2));
        assert_eq!(history.counts(), (1, 1));

        assert_eq!(history.tick(), 0);
        assert_eq!(
            history.tick(),
            2,
            "both lanes' entries must expire on the same tick"
        );
        assert_eq!(history.counts(), (0, 0));
    }

    #[test]
    fn advance_fast_forwards_multiple_ticks() {
        let store = test_store();
        let history = History::new(4, 0);

        history.insert_single(&make_chain(&store, 1));
        history.tick();
        history.insert_single(&make_chain(&store, 2));
        history.insert_single(&make_chain(&store, 3));
        assert_eq!(history.counts(), (3, 0));

        assert_eq!(
            history.advance(5),
            3,
            "advancing past the depth must release everything"
        );
        assert_eq!(history.counts(), (0, 0));
        assert_eq!(history.advance(0), 0);
    }

    #[test]
    fn release_oldest_pops_oldest_first_across_lanes() {
        let store = test_store();
        let history = History::new(8, 0);

        history.insert_single(&make_chain(&store, 1));
        history.insert_tree(&make_tree(&store, 2));
        history.tick();
        history.insert_single(&make_chain(&store, 3));
        let before = history.watermark().unwrap();

        assert_eq!(
            history.release_oldest(2),
            2,
            "the two oldest-stamped entries go first, across both lanes"
        );
        assert_eq!(history.counts(), (1, 0), "the newer entry survives");
        assert_eq!(history.release_oldest(16), 1);
        assert_eq!(history.release_oldest(16), 0, "nothing left to release");

        let after = history.watermark().unwrap();
        assert_eq!(
            after.singles, before.singles,
            "release_oldest must not disturb the sequence numbering"
        );
        assert_eq!(after.trees, before.trees);
    }

    #[test]
    fn min_retain_floors_tick_expiry_per_lane() {
        let store = test_store();
        let history = History::new(2, 2);

        // Singles above the floor, trees below it.
        history.insert_single(&make_chain(&store, 1));
        history.insert_single(&make_chain(&store, 2));
        history.insert_single(&make_chain(&store, 3));
        history.insert_tree(&make_tree(&store, 4));
        assert_eq!(history.counts(), (3, 1));

        // Everything is stamped tick 0, so age alone would expire it
        // all; the floor keeps each lane's newest entries.
        assert_eq!(
            history.advance(5),
            1,
            "only the single lane's excess over the floor expires"
        );
        assert_eq!(history.counts(), (2, 1));

        // The survivors are the newest, not the oldest.
        let w = history.watermark().unwrap();
        let (_, kept) = history.singles_chunk(0, w.singles, usize::MAX);
        let xids: Vec<u64> = kept.iter().map(|r| r.xid().get()).collect();
        assert_eq!(xids, vec![2, 3]);

        // Further ticks release nothing more.
        assert_eq!(history.advance(5), 0, "the floor holds under pure age");
    }

    #[test]
    fn min_retain_yields_to_pressure_release() {
        let store = test_store();
        let history = History::new(2, 8);

        history.insert_single(&make_chain(&store, 1));
        history.insert_tree(&make_tree(&store, 2));
        assert_eq!(history.advance(5), 0, "the floor holds against age");

        // Live traffic wins: the NoSpace path ignores the floor.
        assert_eq!(
            history.release_oldest(16),
            2,
            "pressure release must drain below the floor"
        );
        assert_eq!(history.counts(), (0, 0));
    }

    #[test]
    fn watermark_caps_chunk() {
        let store = test_store();
        let history = History::new(4, 0);

        history.insert_single(&make_chain(&store, 1));
        history.insert_single(&make_chain(&store, 2));
        let w = history.watermark().unwrap();
        assert_eq!(w.singles, 2);

        // Entries landing after the capture sit past the watermark.
        history.insert_single(&make_chain(&store, 3));

        let (_, capped) = history.singles_chunk(0, w.singles, usize::MAX);
        assert_eq!(capped.len(), 2, "the chunk must stop at the watermark");
        let (_, full) = history.singles_chunk(0, u64::MAX, usize::MAX);
        assert_eq!(full.len(), 3);
    }

    #[test]
    fn evicted_prefix_reads_as_gone() {
        let store = test_store();
        let history = History::new(2, 0);

        history.insert_single(&make_chain(&store, 1));
        let w = history.watermark().unwrap();
        let (_, chunk) = history.singles_chunk(0, w.singles, usize::MAX);
        assert_eq!(chunk.len(), 1);

        history.advance(2);
        let (_, chunk) = history.singles_chunk(0, w.singles, usize::MAX);
        assert!(
            chunk.is_empty(),
            "an evicted prefix must not alias to fresh entries"
        );
    }

    #[test]
    fn chunk_skips_evicted_prefix_to_survivors() {
        let store = test_store();
        let history = History::new(1, 0);

        // seq 0 expires; seq 1 survives at the new now.
        history.insert_single(&make_chain(&store, 1));
        assert_eq!(history.tick(), 1);
        history.insert_single(&make_chain(&store, 2));
        let w = history.watermark().unwrap();
        assert_eq!(w.singles, 2);

        let (cursor, chunk) = history.singles_chunk(0, w.singles, usize::MAX);
        assert_eq!(chunk.len(), 1, "only the survivor is delivered");
        assert_eq!(chunk[0].xid().get(), 2);
        assert_eq!(cursor, 2);
    }

    #[test]
    fn chunk_walk_pages_in_insertion_order() {
        let store = test_store();
        let history = History::new(8, 0);

        // Spread inserts across three ticks, then page through the
        // retained range and collect every xid.
        history.insert_single(&make_chain(&store, 1));
        history.tick();
        history.insert_single(&make_chain(&store, 2));
        history.insert_single(&make_chain(&store, 3));
        history.tick();
        history.insert_single(&make_chain(&store, 4));
        history.insert_single(&make_chain(&store, 5));

        let w = history.watermark().unwrap();
        let mut xids = Vec::new();
        let mut cursor = 0;
        let mut pages = 0;
        loop {
            let (next, chunk) = history.singles_chunk(cursor, w.singles, 2);
            if chunk.is_empty() {
                break;
            }
            xids.extend(chunk.iter().map(|r| r.xid().get()));
            cursor = next;
            pages += 1;
        }
        assert_eq!(xids, vec![1, 2, 3, 4, 5], "walk preserves finalize order");
        assert_eq!(pages, 3, "chunk size bounds every page");
    }

    #[test]
    fn clones_pin_entries_across_expiry() {
        let store = test_store();
        let baseline = store.nodes_in_use();
        let history = History::new(2, 0);

        history.insert_single(&make_chain(&store, 1));
        let w = history.watermark().unwrap();
        let (_, cloned) = history.singles_chunk(0, w.singles, usize::MAX);
        assert_eq!(cloned.len(), 1);

        // Eviction is a release, not a free: the replay clone keeps
        // the node alive past lane expiry.
        history.advance(2);
        assert_eq!(history.counts(), (0, 0));
        assert_eq!(store.nodes_in_use(), baseline + 1);
        drop(cloned);
        assert_eq!(store.nodes_in_use(), baseline);
    }
}
