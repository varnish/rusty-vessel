// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Stack-resident batch matcher for compiled queries.
//!
//! `EvalSet` evaluates up to `MAX_QUERIES_PER_BATCH` queries against a single
//! transaction or transaction tree in one chain walk. Storage is fixed-size
//! and lives entirely on the caller's stack; no heap allocation occurs in the
//! hot path.
//!
//! The matcher is store-generic (works with `LocalStore`, `RemoteHandle`, or
//! any other `StoreView` impl) and slot-identity-generic (works with
//! `&CompiledQuery` directly, or richer wrappers like the server's
//! `ActiveQuery` via the `QueryRef` trait).

use crate::node::{Chain, NodeView, StoreView, Tree};
use crate::query::compiled::{CompiledQuery, EvalCtx, StepOutcome, TxnCtx};

/// Maximum number of queries evaluated in one chain walk. Bounds the
/// stack-resident `EvalSet` size.
pub const MAX_QUERIES_PER_BATCH: usize = 16;

// Per-transaction in-play and matched bitmaps in `EvalSet::evaluate_transaction`
// pack one bit per slot into a `u16`.
const _: () = assert!(MAX_QUERIES_PER_BATCH <= u16::BITS as usize);

/// Slot identity for `EvalSet`. Implementors expose the compiled query the
/// matcher needs to drive evaluation; the `QueryRef` itself is what hit
/// callbacks receive, letting the caller carry whatever per-query state it
/// needs (server `ActiveQuery`, an index, a richer wrapper).
pub trait QueryRef {
    fn query(&self) -> &CompiledQuery;
}

impl QueryRef for CompiledQuery {
    fn query(&self) -> &CompiledQuery {
        self
    }
}

/// One slot in an `EvalSet`. Holds a borrowed query reference and the
/// associated per-walk evaluation state.
struct EvalSlot<'q, Q: QueryRef + ?Sized> {
    query: Option<&'q Q>,
    ctx: EvalCtx,
}

impl<'q, Q: QueryRef + ?Sized> Default for EvalSlot<'q, Q> {
    fn default() -> Self {
        Self {
            query: None,
            ctx: EvalCtx::new(),
        }
    }
}

/// Fixed-size stack-resident batch of in-flight per-query evaluations.
pub struct EvalSet<'q, Q: QueryRef + ?Sized> {
    slots: [EvalSlot<'q, Q>; MAX_QUERIES_PER_BATCH],
    alive_count: usize,
}

impl<'q, Q: QueryRef + ?Sized> Default for EvalSet<'q, Q> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'q, Q: QueryRef + ?Sized> EvalSet<'q, Q> {
    pub fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| EvalSlot::default()),
            alive_count: 0,
        }
    }

    /// Empty the alive set, preparing for a new batch.
    pub fn reset(&mut self) {
        for slot in self.slots[..self.alive_count].iter_mut() {
            slot.query = None;
            slot.ctx = EvalCtx::new();
        }
        self.alive_count = 0;
    }

    /// Admit a query. Returns `false` if the batch is full.
    pub fn try_push(&mut self, query: &'q Q) -> bool {
        if self.alive_count >= MAX_QUERIES_PER_BATCH {
            return false;
        }
        let slot = &mut self.slots[self.alive_count];
        slot.query = Some(query);
        query.query().begin(&mut slot.ctx);
        self.alive_count += 1;
        true
    }

    pub fn is_empty(&self) -> bool {
        self.alive_count == 0
    }

    fn swap_remove(&mut self, i: usize) {
        self.alive_count -= 1;
        if i != self.alive_count {
            self.slots.swap(i, self.alive_count);
        }
        let tail = &mut self.slots[self.alive_count];
        tail.query = None;
        tail.ctx = EvalCtx::new();
    }

    /// Run one transaction's record chain across all alive slots with
    /// per-transaction ctx state. Slots that match are reported via
    /// `on_hit` and removed from the set; slots that don't match remain
    /// for further transactions. Resets each alive slot's ctx on entry.
    ///
    /// `on_hit` receives the matching query plus a view of the matched
    /// transaction's head node. Callers that need an owned ref
    /// for the LocalStore case can upgrade via
    /// [`NodeView::upgrade`](crate::node::NodeView::upgrade).
    pub fn evaluate_transaction<S: StoreView>(
        &mut self,
        head: NodeView<'_, S, Chain>,
        mut on_hit: impl FnMut(&'q Q, NodeView<'_, S, Chain>),
    ) {
        if self.alive_count == 0 {
            return;
        }
        let txn = TxnCtx::of_chain(head);

        // Reset every alive slot for this transaction.
        for slot in self.slots[..self.alive_count].iter_mut() {
            slot.ctx = EvalCtx::new();
        }

        // Per-transaction tracking. `in_play` flags slots still being
        // stepped this transaction; `matched` flags slots that decided
        // True and need removal at end-of-transaction.
        let mut in_play: u16 = ((1u32 << self.alive_count) - 1) as u16;
        let mut matched: u16 = 0;

        for rec in head.records() {
            if in_play == 0 {
                break;
            }

            let mut bits = in_play;
            while bits != 0 {
                let i = bits.trailing_zeros() as usize;
                // Clear the lowest set bit; subtracting 1 flips it and
                // all bits below, so the AND retains only bits above.
                bits &= bits - 1;
                let slot_bit = 1u16 << i;
                let slot = &mut self.slots[i];
                let q = slot.query.expect("slot in alive prefix has a query");
                match q.query().step(&mut slot.ctx, &rec, txn) {
                    StepOutcome::Decided(true) => {
                        on_hit(q, head);
                        in_play &= !slot_bit;
                        matched |= slot_bit;
                    }
                    StepOutcome::Decided(false) => {
                        in_play &= !slot_bit;
                    }
                    StepOutcome::Continue => {}
                }
            }
        }

        // Finalize remaining in-play slots: collapse undecided to false.
        let mut bits = in_play;
        while bits != 0 {
            let i = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let slot = &self.slots[i];
            let q = slot.query.expect("slot in alive prefix has a query");
            if q.query().finish(&slot.ctx, txn) {
                on_hit(q, head);
                matched |= 1u16 << i;
            }
        }

        // Remove matched slots highest-index first so swap_remove
        // doesn't displace lower-indexed entries we haven't processed.
        while matched != 0 {
            let i = (u16::BITS - 1 - matched.leading_zeros()) as usize;
            matched &= !(1u16 << i);
            self.swap_remove(i);
        }
    }

    /// DFS over a transaction tree. Each transaction is evaluated via
    /// `evaluate_transaction`; matched slots are removed and reported
    /// the first time any transaction in the subtree matches them. The
    /// `on_hit` callback receives the matched query plus a view of the
    /// transaction inside the tree that triggered the match.
    pub fn evaluate_tree<S: StoreView>(
        &mut self,
        node: NodeView<'_, S, Tree>,
        on_hit: &mut dyn FnMut(&'q Q, NodeView<'_, S, Chain>),
    ) {
        if self.is_empty() {
            return;
        }
        self.evaluate_transaction(node.as_chain(), &mut *on_hit);
        if self.is_empty() {
            return;
        }
        // Linked children may hang off any node in this transaction's
        // chain, not just the head - `links()` walks the whole chain.
        for child in node.links() {
            self.evaluate_tree(child, &mut *on_hit);
            if self.is_empty() {
                return;
            }
        }
    }
}
