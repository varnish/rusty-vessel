// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

pub mod local;
pub mod record;
pub mod remote;

pub use crate::protocol::{
    DisplaySegment, FieldDescriptor, FieldType, GroupCond, PayloadBit, Specifier,
};
pub use record::{
    FieldDisplay, FieldError, RecordMeta, check_variant_texts, const_field_offset,
    const_fixed_size, default_display_segments, default_separator, enum_variants_named,
    fixed_area_size, group_condition_met, is_record_name, make_phantom, parse_display_format,
    parse_format, parse_specifier, presence_bitmap_region, truncation_bitmap_region,
};

use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use crate::format::{NodeHeader, NodeIdx, RecordId, RecordMarker, Xid, bounds_check};

// ---------------------------------------------------------------------------
// Store traits - layered abstraction for backing storage and ref lifecycle
// ---------------------------------------------------------------------------

/// Read-only access to a store: just enough to satisfy [`StoreView`].
/// Separated from [`StoreOp`] so types that don't participate in refcount
/// manipulation (e.g. the bare `RemoteStore`, which only reads through
/// pre-adopted refs) can supply this surface without implementing the
/// refcount methods.
///
/// # Safety
///
/// Implementations must return live node headers for every `idx` that the
/// caller holds a ref on.
pub unsafe trait StoreBase {
    /// Size in bytes of each node in the store. Fixed for the store's
    /// lifetime; must equal the value used to lay out headers, markers, and
    /// link entries.
    fn node_size(&self) -> usize;

    /// Resolve a [`NodeIdx`] to a live [`NodeHeader`] pointer.
    ///
    /// # Safety
    /// The caller must hold a ref (node or tree) on `idx`; otherwise the
    /// backing memory may have been freed or reused.
    unsafe fn node_header(&self, idx: NodeIdx) -> NonNull<NodeHeader>;

    /// Look up record metadata by `RecordId`. Returns `None` if no metadata
    /// has been registered for this id yet. Inspection-oriented; iteration
    /// paths should use [`resolve_meta`](Self::resolve_meta).
    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta>;

    /// Resolve metadata for a record about to be yielded by an iterator.
    /// Unlike [`record_meta`](Self::record_meta), this always returns a
    /// reference: if the registry has no entry for `id`, implementations
    /// perform a one-shot recovery (e.g. drain the registry channel) and,
    /// if that still doesn't resolve the id, install a phantom meta into
    /// the registry slot under `id` and return it. Once a phantom is
    /// installed for an id, it persists for the store's lifetime.
    fn resolve_meta(&self, id: RecordId) -> &RecordMeta;
}

/// Blanket impls so `&T`, `Rc<T>`, and `Arc<T>` automatically satisfy
/// [`StoreBase`] whenever the inner `T` does. Allows callers to hold a
/// shared wrapper of a store without each wrapper-type needing its own
/// explicit impl.
unsafe impl<T: StoreBase> StoreBase for &T {
    fn node_size(&self) -> usize {
        (**self).node_size()
    }
    unsafe fn node_header(&self, idx: NodeIdx) -> NonNull<NodeHeader> {
        unsafe { (**self).node_header(idx) }
    }
    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        (**self).record_meta(id)
    }
    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        (**self).resolve_meta(id)
    }
}

unsafe impl<T: StoreBase> StoreBase for std::rc::Rc<T> {
    fn node_size(&self) -> usize {
        (**self).node_size()
    }
    unsafe fn node_header(&self, idx: NodeIdx) -> NonNull<NodeHeader> {
        unsafe { (**self).node_header(idx) }
    }
    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        (**self).record_meta(id)
    }
    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        (**self).resolve_meta(id)
    }
}

unsafe impl<T: StoreBase> StoreBase for std::sync::Arc<T> {
    fn node_size(&self) -> usize {
        (**self).node_size()
    }
    unsafe fn node_header(&self, idx: NodeIdx) -> NonNull<NodeHeader> {
        unsafe { (**self).node_header(idx) }
    }
    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        (**self).record_meta(id)
    }
    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        (**self).resolve_meta(id)
    }
}

/// Refcount maintenance on top of [`StoreBase`]. Backs [`Ref<S, K>`],
/// [`ChainCursor<S>`], and `ChannelReader<S>` so they work uniformly
/// across server and client lifecycles.
///
/// # Implementation strategies
///
/// Two strategies are supported. An implementation must commit to exactly
/// one and uphold its invariants:
///
/// - **Counting** - per-node atomic counters track live refs. `inc_*` /
///   `dec_*` increment and decrement those counters; when a counter reaches
///   zero, the implementation frees the node and releases any implicit refs
///   it held (on `next`, on linked children). `Arc<LocalStore>` uses this
///   strategy server-side.
///
/// - **Tracking** - an external owner (typically an `Arc` handle) manages
///   the lifecycle. `inc_*` / `dec_*` are no-ops or side-channel
///   notifications; actual cleanup runs when the external owner is dropped.
///   `RemoteHandle` uses this strategy client-side: ref lifecycle is bound
///   to an `Arc<Adoption>` that emits `RefEvent::Release` /
///   `RefEvent::Transfer` over an `mpsc` channel.
///
/// The bare `Rc<RemoteStore>` impl supplies no-op inc/dec because
/// refcount management for live views lives in an outer
/// `RemoteHandle`/adoption.
///
/// # Safety
///
/// Implementations are `unsafe` because they commit to one of the
/// strategies above *and* must uphold the per-method invariants. The
/// overarching rule: every successful acquire (`inc_*` call, or ref handed
/// out by a constructor) must be balanced by exactly one release (`dec_*`),
/// and every acquire must observe a live ref at the time of the call.
pub unsafe trait StoreOp: StoreBase + Clone {
    /// Acquire a node ref on `idx`.
    ///
    /// # Safety
    /// **Caller obligation**: must already own (or be constructing) a ref
    /// on `idx`.
    /// **Implementor obligation**: counting impls must require a positive
    /// counter at entry; tracking impls may be no-ops, but the external
    /// owner must already be bound.
    unsafe fn inc_chain(&self, idx: NodeIdx);

    /// Release a node ref on `idx`.
    ///
    /// # Safety
    /// **Caller obligation**: must own a matching acquire.
    /// **Implementor obligation**: counting impls must not underflow and
    /// must cascade cleanup to `next` when the counter reaches zero;
    /// tracking impls may be no-ops or event emissions - real cleanup
    /// happens when the owner drops.
    unsafe fn dec_chain(&self, idx: NodeIdx);

    /// Acquire a tree ref on `idx`. Same obligations as [`inc_chain`](Self::inc_chain),
    /// applied to the tree counter.
    ///
    /// # Safety
    /// See [`inc_chain`](Self::inc_chain).
    unsafe fn inc_tree(&self, idx: NodeIdx);

    /// Release a tree ref on `idx`.
    ///
    /// # Safety
    /// Same obligations as [`dec_chain`](Self::dec_chain), applied to the tree counter. The
    /// counting strategy additionally releases implicit tree refs on `next`
    /// and on linked children when the counter reaches zero.
    unsafe fn dec_tree(&self, idx: NodeIdx);
}

/// Transfer a chain ref from one node to another. Lives in its own trait
/// because not every store that supplies refcount maintenance also
/// supports transfer - e.g. `Rc<RemoteStore>` supplies no-op refcount
/// methods (refs live in an outer adoption) but has no sensible
/// implementation of transfer at all. Consumers that actually perform
/// transfers ([`ChainCursor::checkpoint`]) bound on `StoreTransfer`
/// rather than `StoreOp`.
///
/// # Safety
///
/// Implementations must uphold the per-method Safety obligations and
/// follow the strategy their [`StoreOp`] impl committed to, so the
/// transferred-to node always holds a live ref before the
/// transferred-from node releases its own.
pub unsafe trait StoreTransfer: StoreOp {
    /// Transfer a node ref from `from` to `to`, where `to` is reachable
    /// from `from` via `next` pointers.
    ///
    /// Every implementation must define this explicitly - there is
    /// deliberately no default body, because the correct behaviour depends
    /// on the strategy (see [`StoreOp`]'s trait-level docs):
    ///
    /// - **Counting**: call `inc_chain(to)` *before* `dec_chain(from)`. The
    ///   ordering is mandatory - `dec_chain` cascades along `next`, so
    ///   failing to inc `to` first can free `to` before the transfer
    ///   completes.
    /// - **Tracking**: rebind the internal owner to `to` and notify the
    ///   external lifecycle manager that the handle has moved. The `&mut
    ///   self` receiver exists to support this strategy; the counting
    ///   strategy does not require mutation.
    ///
    /// # Safety
    /// Both `from` and `to` must have a positive node ref at the time of
    /// the call, and `to` must be reachable from `from` by following `next`
    /// pointers.
    unsafe fn transfer_chain(&mut self, from: NodeIdx, to: NodeIdx);
}

// ---------------------------------------------------------------------------
// RefKindMarker - compile-time marker selecting which refcount a Ref manages
// ---------------------------------------------------------------------------

/// # Safety
///
/// Implementations must correctly delegate to the matching StoreOp methods.
pub unsafe trait RefKindMarker {
    const KIND: crate::protocol::RefKind;

    /// Acquire a ref of this kind on `idx`.
    ///
    /// # Safety
    /// Same obligations as the underlying [`StoreOp`] inc method this
    /// delegates to (`inc_chain` for `Chain`, `inc_tree` for `Tree`).
    unsafe fn inc<S: StoreOp>(store: &S, idx: NodeIdx);

    /// Release a ref of this kind on `idx`.
    ///
    /// # Safety
    /// Same obligations as the underlying [`StoreOp`] dec method this
    /// delegates to (`dec_chain` for `Chain`, `dec_tree` for `Tree`).
    unsafe fn dec<S: StoreOp>(store: &S, idx: NodeIdx);

    /// Traverse to the next node and acquire a ref of this kind on it.
    ///
    /// # Safety
    /// `idx` must have a live ref of this kind at the time of the call so
    /// that its `next` pointer is stable.
    unsafe fn ref_next<S: StoreOp>(store: &S, idx: NodeIdx) -> Option<NodeIdx> {
        let h = unsafe { store.node_header(idx).as_ref() };
        let next_idx = h.next.load(Ordering::Acquire)?;
        unsafe { Self::inc(store, next_idx) };
        Some(next_idx)
    }
}

/// Marker type for chain-refcounted handles.
pub struct Chain;

/// Marker type for tree-refcounted handles.
pub struct Tree;

unsafe impl RefKindMarker for Chain {
    const KIND: crate::protocol::RefKind = crate::protocol::RefKind::Chain;

    #[inline]
    unsafe fn inc<S: StoreOp>(store: &S, idx: NodeIdx) {
        unsafe { store.inc_chain(idx) }
    }
    #[inline]
    unsafe fn dec<S: StoreOp>(store: &S, idx: NodeIdx) {
        unsafe { store.dec_chain(idx) }
    }
}

unsafe impl RefKindMarker for Tree {
    const KIND: crate::protocol::RefKind = crate::protocol::RefKind::Tree;

    #[inline]
    unsafe fn inc<S: StoreOp>(store: &S, idx: NodeIdx) {
        unsafe { store.inc_tree(idx) }
    }
    #[inline]
    unsafe fn dec<S: StoreOp>(store: &S, idx: NodeIdx) {
        unsafe { store.dec_tree(idx) }
    }
}

impl Tree {
    /// Traverse to a linked child and acquire a tree ref on it.
    unsafe fn ref_linked<S: StoreOp>(store: &S, idx: NodeIdx, link: usize) -> Option<NodeIdx> {
        let header = unsafe { store.node_header(idx) };
        let h = unsafe { header.as_ref() };
        let links = h.links.load(Ordering::Acquire) as usize;
        if link >= links {
            return None;
        }
        let link_data = unsafe { NodeHeader::link(header, store.node_size(), link).read() };
        unsafe { Self::inc(store, link_data.idx) };
        Some(link_data.idx)
    }
}

// ---------------------------------------------------------------------------
// Ref<S, K> - generic owned refcount handle
// ---------------------------------------------------------------------------

pub struct Ref<S: StoreOp, K: RefKindMarker> {
    store: S,
    idx: NodeIdx,
    _kind: PhantomData<K>,
}

impl<S: StoreOp, K: RefKindMarker> Ref<S, K> {
    /// Create a handle from a store and index where the caller has already
    /// incremented the appropriate refcount.
    ///
    /// # Safety
    /// The refcount matching `K` must have been incremented for this handle.
    pub(crate) unsafe fn new_unchecked(idx: NodeIdx, store: S) -> Self {
        Self {
            store,
            idx,
            _kind: PhantomData,
        }
    }

    pub fn idx(&self) -> NodeIdx {
        self.idx
    }

    pub fn xid(&self) -> Xid {
        self.as_view().xid()
    }

    /// Hierarchical level stamped at node creation.
    pub fn level(&self) -> u8 {
        self.header().level.load(Ordering::Relaxed)
    }

    pub(crate) fn header(&self) -> &NodeHeader {
        unsafe { self.store.node_header(self.idx).as_ref() }
    }

    pub fn raw_records(&self) -> RawRecordIter<'_> {
        self.as_view().raw_records()
    }

    /// Raw bytes of this node's live records region. The marker-and-payload
    /// stream from `first_marker` up to (but not including) the terminator
    /// marker that sits at `first_marker + front`.
    pub fn record_region(&self) -> &[u8] {
        self.as_view().record_region()
    }

    /// The backing store.
    pub fn store_ref(&self) -> &S {
        &self.store
    }

    /// Project this owned handle into a [`NodeView`] tied to the
    /// borrow's lifetime. The owning handle's refcount keeps the
    /// underlying node alive for the duration of the borrow, so the
    /// view is sound without performing any refcount operations itself.
    pub fn as_view(&self) -> NodeView<'_, S, K> {
        unsafe { NodeView::new(&self.store, self.idx) }
    }

    pub fn next_node(&self) -> Option<Ref<S, K>> {
        let next_idx = unsafe { K::ref_next(&self.store, self.idx)? };
        Some(Ref {
            store: self.store.clone(),
            idx: next_idx,
            _kind: PhantomData,
        })
    }
}

impl<S: StoreOp, K: RefKindMarker> Clone for Ref<S, K> {
    fn clone(&self) -> Self {
        unsafe { K::inc(&self.store, self.idx) };
        Ref {
            store: self.store.clone(),
            idx: self.idx,
            _kind: PhantomData,
        }
    }
}

impl<S: StoreOp, K: RefKindMarker> Drop for Ref<S, K> {
    fn drop(&mut self) {
        unsafe { K::dec(&self.store, self.idx) };
    }
}

impl<S: StoreOp, K: RefKindMarker> std::fmt::Debug for Ref<S, K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ref").field("idx", &self.idx).finish()
    }
}

// ---------------------------------------------------------------------------
// Chain-specific methods
// ---------------------------------------------------------------------------

impl<S: StoreOp> Ref<S, Chain> {
    pub fn into_cursor(self) -> ChainCursor<S> {
        let idx = self.idx;
        let store = unsafe { std::ptr::read(&self.store) };
        std::mem::forget(self);
        // SAFETY: the ptr::read + forget above transferred the chain
        // refcount owned by `self` into `store`; that ref satisfies
        // ChainCursor::new's precondition.
        unsafe { ChainCursor::new(store, idx) }
    }
}

// ---------------------------------------------------------------------------
// Tree-specific methods
// ---------------------------------------------------------------------------

impl<S: StoreOp> Ref<S, Tree> {
    pub fn link_count(&self) -> usize {
        self.as_view().link_count()
    }

    pub fn link(&self, idx: usize) -> Option<Ref<S, Tree>> {
        let linked_idx = unsafe { Tree::ref_linked(&self.store, self.idx, idx)? };
        Some(Ref {
            store: self.store.clone(),
            idx: linked_idx,
            _kind: PhantomData,
        })
    }

    /// Get a ref of a different kind from this tree ref.
    pub fn as_kind<K2: RefKindMarker>(&self) -> Ref<S, K2> {
        unsafe { K2::inc(&self.store, self.idx) };
        Ref {
            store: self.store.clone(),
            idx: self.idx,
            _kind: PhantomData,
        }
    }

    /// Get an explicit chain reference from this tree reference.
    pub fn as_chain(&self) -> Ref<S, Chain> {
        self.as_kind::<Chain>()
    }
}

// ---------------------------------------------------------------------------
// Backward-compatible type aliases
// ---------------------------------------------------------------------------

pub type ChainRef<S> = Ref<S, Chain>;
pub type TreeRef<S> = Ref<S, Tree>;

// ---------------------------------------------------------------------------
// ChainCursor - owned chain handle with mutable cursor position
// ---------------------------------------------------------------------------

/// Owns a chain-ref anchor and a cursor advancing through a chain of
/// nodes. Self-iterating: call [`ChainCursor::next_record`] repeatedly
/// to pull records; the cursor and intra-node position persist across
/// calls, supporting polling patterns where new records are appended
/// to the chain while iteration is in progress.
///
/// Records yielded by `next_record` borrow from `&mut self`, so only
/// one record can be held alive at a time. Callers that need
/// source-agnostic record iteration through stdlib `Iterator` combinators
/// should go through [`as_view`](Ref::as_view) on a borrowed [`Ref`] instead.
///
/// ```compile_fail
/// # use rusty_vessel::node::{ChainCursor, Record, StoreOp};
/// fn escape<S: StoreOp>(chain: &mut ChainCursor<S>) -> Record<'static> {
///     chain.next_record().unwrap()    // ERROR: Record borrows from chain
/// }
/// ```
pub struct ChainCursor<S: StoreOp> {
    /// Held by value (not `&S`); the backing shared memory stays mapped
    /// for the cursor's lifetime, and the anchor chain-ref keeps the
    /// chain alive. Together those justify the raw-pointer marker walk
    /// in `record_iter_state` without any lifetime laundering.
    store: S,
    anchor_idx: NodeIdx,
    cursor_idx: NodeIdx,
    record_iter_state: RawRecordIterState,
    /// Where the cursor's past ends: a record before it is past.
    mark: Option<ChainMark>,
    /// Reading stops at the mark: no record past it is yielded.
    stops_at_mark: bool,
    /// The cursor has a mark and had not reached it when it last
    /// yielded a record.
    in_past: bool,
}

/// A position in a chain: a node, and a committed byte offset in its
/// record region. The chain's live edge is one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChainMark {
    idx: NodeIdx,
    front: u32,
}

impl<S: StoreOp> ChainCursor<S> {
    /// Construct a cursor anchored at `idx`.
    ///
    /// # Safety
    /// `store` must own a live chain refcount on `idx`. The constructed
    /// cursor inherits that refcount and releases it on drop.
    unsafe fn new(store: S, idx: NodeIdx) -> Self {
        // SAFETY: caller's precondition (chain ref on idx) makes
        // node_header return a valid pointer, and store.node_size()
        // matches the store's configured geometry by construction.
        let record_iter_state =
            unsafe { RawRecordIterState::from_node(store.node_header(idx), store.node_size()) };
        Self {
            store,
            anchor_idx: idx,
            cursor_idx: idx,
            record_iter_state,
            mark: None,
            stops_at_mark: false,
            in_past: false,
        }
    }

    /// Advance the chain. Returns `None` when the chain is exhausted;
    /// otherwise yields the next record with its resolved metadata.
    pub fn next_record(&mut self) -> Option<Record<'_>> {
        let p = self.next_pieces()?;
        let meta = self.store.resolve_meta(p.id);
        // SAFETY: the pieces point into shared memory protected by
        // `self.store` plus the anchor chain-ref; valid for `&mut
        // self`'s borrow.
        let data = unsafe { std::slice::from_raw_parts(p.data_ptr, p.data_len) };
        Some(Record {
            id: p.id,
            length: p.length,
            timestamp: p.timestamp,
            data,
            meta,
        })
    }

    /// Where the cursor reads next: the marker of the record after the
    /// last one it yielded, `None` at the end of its node, and the header
    /// of its node, whose `next` links the node after it.
    pub(crate) fn position(&self) -> (Option<NonNull<RecordMarker>>, NonNull<NodeHeader>) {
        // SAFETY: the anchor keeps the chain alive from `cursor_idx` on.
        let header = unsafe { self.store.node_header(self.cursor_idx) };
        (self.record_iter_state.next_marker(), header)
    }

    pub(crate) fn next_raw(&mut self) -> Option<RawRecord<'_>> {
        let p = self.next_pieces()?;
        // SAFETY: same argument as next_record.
        let data = unsafe { std::slice::from_raw_parts(p.data_ptr, p.data_len) };
        Some(RawRecord {
            id: p.id,
            length: p.length,
            timestamp: p.timestamp,
            data,
        })
    }

    /// Advance the cursor to the chain's live edge, one hop per node:
    /// walk the `next` links to the last node, then jump the iterator
    /// straight to that node's committed front (`first_marker + front`)
    /// rather than stepping record by record. O(nodes), materialising
    /// nothing and resolving no metadata. A cursor that stops at its
    /// mark goes to its mark instead. Either way it leaves its past.
    pub(crate) fn skip_to_end(&mut self) {
        let to = match self.mark {
            Some(mark) if self.stops_at_mark => mark,
            _ => self.live_edge(),
        };
        self.cursor_idx = to.idx;
        // SAFETY: the anchor chain-ref keeps the chain alive from
        // `cursor_idx` on, `to` included, `to.front` is a front the node
        // had, and `node_size` matches the store's configured geometry.
        self.record_iter_state = unsafe {
            RawRecordIterState::from_node_at(
                self.store.node_header(to.idx),
                self.store.node_size(),
                to.front as usize,
            )
        };
        self.in_past = false;
    }

    /// Mark the chain's live edge now, where [`skip_to_end`] would put
    /// the cursor: a record committed before it is past.
    ///
    /// [`skip_to_end`]: Self::skip_to_end
    pub(crate) fn mark_live_edge(&mut self) {
        self.mark = Some(self.live_edge());
        self.in_past = !self.at_mark();
    }

    /// Mark the chain's live edge now and stop reading there: a record
    /// committed after it is not yielded.
    pub(crate) fn stop_at_live_edge(&mut self) {
        self.mark_live_edge();
        self.stops_at_mark = true;
    }

    /// The chain's live edge now: its last node and that node's
    /// committed front.
    fn live_edge(&self) -> ChainMark {
        let mut idx = self.cursor_idx;
        loop {
            // SAFETY: the anchor chain-ref keeps the chain alive from
            // `cursor_idx` on, so each node reached by `next` is live.
            let header = unsafe { self.store.node_header(idx) };
            match unsafe { (*header.as_ptr()).next.load(Ordering::Acquire) } {
                Some(next_idx) => idx = next_idx,
                None => {
                    let front = unsafe { (*header.as_ptr()).front.load(Ordering::Acquire) };
                    return ChainMark { idx, front };
                }
            }
        }
    }

    /// Whether the cursor stops at its mark and has read up to it.
    pub(crate) fn is_stopped(&self) -> bool {
        self.stops_at_mark && self.at_mark()
    }

    /// Whether the record last yielded lies before the mark.
    pub(crate) fn is_past(&self) -> bool {
        self.in_past
    }

    /// Whether the cursor stands at its mark.
    fn at_mark(&self) -> bool {
        self.mark.is_some_and(|mark| {
            self.cursor_idx == mark.idx && self.node_offset() >= mark.front as usize
        })
    }

    /// The cursor's byte offset in its node's record region.
    fn node_offset(&self) -> usize {
        // SAFETY: the anchor chain-ref keeps `cursor_idx` live.
        let header = unsafe { self.store.node_header(self.cursor_idx) };
        self.record_iter_state.marker.as_ptr() as usize
            - NodeHeader::first_marker(header).as_ptr() as usize
    }

    /// Whether the chain has ended and the cursor has read all of it:
    /// the cursor's node ends the chain and holds no record past the
    /// cursor. A record the writer published before ending the chain
    /// is read first.
    pub fn is_ended(&self) -> bool {
        self.store.ends_chain(self.cursor_idx) && !self.record_iter_state.has_next()
    }

    /// Hierarchical level of the cursor's anchor node. Every node in a
    /// chain shares its anchoring transaction's level, so for a channel
    /// this is the channel's (static) level.
    pub(crate) fn anchor_level(&self) -> u8 {
        self.store.node_level(self.anchor_idx)
    }

    /// Advance the iterator state, walking onto the next chain node if
    /// the current node is exhausted. Returns lifetime-less pieces so
    /// each public entry point can materialise the slice at its own
    /// boundary.
    fn next_pieces(&mut self) -> Option<RawRecordPieces> {
        loop {
            if self.in_past && self.at_mark() {
                self.in_past = false;
            }
            if self.is_stopped() {
                return None;
            }
            if let Some(p) = self.record_iter_state.next_pieces() {
                return Some(p);
            }
            let header = unsafe { self.store.node_header(self.cursor_idx) };
            let next_idx = unsafe { (*header.as_ptr()).next.load(Ordering::Acquire)? };
            // The writer committed the node's last records before linking
            // the next node; once the link is loaded, they are visible.
            if let Some(p) = self.record_iter_state.next_pieces() {
                return Some(p);
            }
            self.cursor_idx = next_idx;
            // SAFETY: the cursor anchor (held by `self`) keeps the chain
            // alive past `cursor_idx`'s `next` pointer; node_header on
            // next_idx returns a valid header, and node_size matches.
            self.record_iter_state = unsafe {
                RawRecordIterState::from_node(
                    self.store.node_header(next_idx),
                    self.store.node_size(),
                )
            };
        }
    }
}

impl<S: StoreTransfer> ChainCursor<S> {
    /// Advance the anchor to the cursor's current position, releasing
    /// the old anchor. Frees any chain nodes between the old and new
    /// anchor that are kept alive only by this cursor.
    /// No-op if cursor == anchor.
    pub fn checkpoint(&mut self) {
        if self.cursor_idx != self.anchor_idx {
            unsafe { self.store.transfer_chain(self.anchor_idx, self.cursor_idx) };
            self.anchor_idx = self.cursor_idx;
        }
    }
}

impl<S: StoreOp> Drop for ChainCursor<S> {
    fn drop(&mut self) {
        unsafe { self.store.dec_chain(self.anchor_idx) };
    }
}

// ---------------------------------------------------------------------------
// RawRecordIter - iterator over records in a node's payload
// ---------------------------------------------------------------------------

/// A record enriched with type metadata. Yielded by `ChainCursor` and
/// `ChannelReader`.
#[derive(Debug)]
pub struct Record<'a> {
    pub id: RecordId,
    pub length: u16,
    pub timestamp: SystemTime,
    pub data: &'a [u8],
    pub meta: &'a RecordMeta,
}

impl<'a> Record<'a> {
    /// Whether any of this record's fields lost data to truncation. The
    /// per-field question goes through
    /// [`FieldDescriptor::is_truncated`].
    pub fn truncated(&self) -> bool {
        self.meta.any_truncated(self.data)
    }
}

/// One transaction-chain visit produced by a tree walk: depth, the walk
/// root's level, xid, matched flag, the chain's head node, and the head
/// node's base timestamp (the per-visit delta anchor for record
/// rendering). The records iterator is produced on demand via
/// [`VisitItem::records`].
pub struct VisitItem<'a> {
    store: &'a dyn StoreView,
    head_idx: NodeIdx,
    depth: usize,
    root_level: u8,
    xid: Xid,
    matched: bool,
    anchor: SystemTime,
}

impl<'a> VisitItem<'a> {
    pub(crate) fn new(
        store: &'a dyn StoreView,
        head_idx: NodeIdx,
        depth: usize,
        root_level: u8,
        xid: Xid,
        matched: bool,
    ) -> Self {
        let anchor = store.node_timestamp(head_idx);
        Self {
            store,
            head_idx,
            depth,
            root_level,
            xid,
            matched,
            anchor,
        }
    }

    /// Depth of this visit in the surrounding tree (0 for the root).
    pub fn depth(&self) -> usize {
        self.depth
    }

    /// Level of the surrounding walk's root: this visit's own when it
    /// is the root, or visited alone.
    pub fn root_level(&self) -> u8 {
        self.root_level
    }

    /// Hierarchical level stamped at the chain's creation. Unlike
    /// [`depth`](Self::depth), this is absolute - independent of where
    /// the surrounding walk started.
    pub fn level(&self) -> u8 {
        self.store.node_level(self.head_idx)
    }

    /// Transaction id of this chain.
    pub fn xid(&self) -> Xid {
        self.xid
    }

    /// Whether this visit's xid was the focal match for its query.
    pub fn matched(&self) -> bool {
        self.matched
    }

    /// Head-node base timestamp: the anchor for per-record delta rendering.
    pub fn anchor(&self) -> SystemTime {
        self.anchor
    }

    /// Idx of the chain's head node in the backing store.
    pub fn head_idx(&self) -> NodeIdx {
        self.head_idx
    }

    /// View of this chain's head node.
    pub fn as_view(&self) -> NodeView<'a, dyn StoreView + 'a, Chain> {
        // SAFETY: the visit holds a StoreView reference for 'a; head_idx
        // names a live node within it for the same duration.
        unsafe { NodeView::new(self.store, self.head_idx) }
    }

    /// Construct a fresh records iterator over this chain. Each call
    /// re-walks the chain from its head node.
    pub fn records(&self) -> RecordIter<'a, dyn StoreView + 'a, Chain> {
        self.as_view().records()
    }
}

impl<'a> std::fmt::Display for Record<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        record::render_display(
            &self.meta.schema.display_segments,
            self.data,
            self.meta.fields(),
            f,
        )
    }
}

/// A raw record without type metadata. Yielded by `RawRecordIter` (node-level).
#[derive(Debug)]
pub struct RawRecord<'a> {
    pub id: RecordId,
    pub length: u16,
    pub timestamp: SystemTime,
    pub data: &'a [u8],
}

/// Lifetime-less record pieces. The unit of yield from
/// [`RawRecordIterState::next_pieces`]. Carries a raw pointer + length
/// so the caller can materialise the data slice with whatever lifetime
/// it can soundly assert. Wrappers ([`RawRecordIter`], [`ChainCursor`])
/// do this materialisation at their own boundary.
#[derive(Clone, Copy)]
struct RawRecordPieces {
    id: RecordId,
    length: u16,
    timestamp: SystemTime,
    data_ptr: *const u8,
    data_len: usize,
}

/// Lifetime-less marker-walk state. Holds the iteration cursor plus
/// the node's base timestamp. Pointer validity is the responsibility
/// of an outer owner - either a [`ChainCursor`] that keeps the backing
/// memory alive by value, or a [`RawRecordIter<'a>`] wrapper that
/// carries a caller-supplied lifetime contract.
pub(crate) struct RawRecordIterState {
    marker: NonNull<RecordMarker>,
    node_end: NonNull<u8>,
    base_timestamp: SystemTime,
}

impl RawRecordIterState {
    /// # Safety
    /// `marker` must point to a valid `RecordMarker`, or be a
    /// dangling-but-aligned pointer that equals `node_end` (the empty
    /// case). `node_end` must point at or past `marker` within a
    /// region of memory that remains valid for as long as this state
    /// is read from. `next_pieces` dereferences `marker` whenever the
    /// cursor has not reached `node_end`.
    unsafe fn from_raw(
        marker: NonNull<RecordMarker>,
        node_end: NonNull<u8>,
        base_timestamp: SystemTime,
    ) -> Self {
        Self {
            marker,
            node_end,
            base_timestamp,
        }
    }

    /// Build a state positioned at the first marker of a live
    /// shared-memory node. `node_size` bounds the safe walk extent.
    ///
    /// # Safety
    /// `header` must point to a valid `NodeHeader` whose backing store
    /// uses `node_size` as its configured node size. The node must
    /// remain valid for as long as this state is read from.
    unsafe fn from_node(header: NonNull<NodeHeader>, node_size: usize) -> Self {
        let h = unsafe { &*header.as_ptr() };
        let base_timestamp =
            SystemTime::UNIX_EPOCH + Duration::from_millis(h.timestamp.load(Ordering::Acquire));
        let node_end = unsafe { header.cast::<u8>().add(node_size) };
        // SAFETY: caller's `header` validity argument gives us a valid
        // first-marker pointer; `node_end` is one node_size past the
        // header inside the same memory region.
        unsafe { Self::from_raw(NodeHeader::first_marker(header), node_end, base_timestamp) }
    }

    /// Build a state positioned `front` bytes into a node's record
    /// region.
    ///
    /// # Safety
    /// Same as [`Self::from_node`], and `front` must be a committed
    /// front the node had.
    unsafe fn from_node_at(header: NonNull<NodeHeader>, node_size: usize, front: usize) -> Self {
        let mut state = unsafe { Self::from_node(header, node_size) };
        // SAFETY: `front` is a committed byte length of the record
        // region; `first_marker + front` is an aligned marker slot within
        // the node (see the doc comment), so the resulting pointer is
        // valid for `next_pieces`'s bounds-checked read.
        state.marker = unsafe { NodeHeader::first_marker(header).byte_add(front) };
        state
    }

    /// Whether a record is published at the current position, without
    /// advancing.
    fn has_next(&self) -> bool {
        self.marker.cast::<u8>().as_ptr() < self.node_end.as_ptr()
            && unsafe { self.marker.as_ref() }
                .marker
                .load(Ordering::Acquire)
                .is_some()
    }

    /// The marker [`Self::next_pieces`] reads next, `None` at the end of
    /// the node.
    fn next_marker(&self) -> Option<NonNull<RecordMarker>> {
        (self.marker.cast::<u8>().as_ptr() < self.node_end.as_ptr()).then_some(self.marker)
    }

    /// Advance the marker walk, yielding the next record's pieces.
    /// Stops cleanly when the marker reaches `node_end` (region exactly
    /// sized to its records) or hits a null-marker terminator. The
    /// terminator path does not advance the cursor, so a producer that
    /// subsequently writes into that slot becomes visible on the next
    /// call.
    fn next_pieces(&mut self) -> Option<RawRecordPieces> {
        // Stop cleanly when the marker has reached (or passed) the region
        // end, in case the region is exactly sized to its records and has
        // no trailing null-marker terminator.
        if self.marker.cast::<u8>().as_ptr() >= self.node_end.as_ptr() {
            return None;
        }
        let rm = unsafe { self.marker.as_ref() };
        let marker = rm.marker.load(Ordering::Acquire)?;

        let delta = rm.timestamp_delta_millis.load(Ordering::Relaxed);
        let timestamp = self.base_timestamp + Duration::from_millis(delta as u64);

        let data_ptr = unsafe { self.marker.as_ptr().add(1) } as *const u8;
        let data_len = marker.length as usize;

        let next_marker = NodeHeader::next_marker(self.marker, data_len);

        // `next_marker` may point exactly at `node_end` when the region is
        // sized to its records with no trailing terminator (the
        // `from_snapshot` case). The early-stop at the top of the next
        // call will return `None` without dereferencing.
        bounds_check!(
            next_marker.cast::<u8>() <= self.node_end,
            "iterator advanced past node boundary"
        );

        self.marker = next_marker;

        Some(RawRecordPieces {
            id: marker.id,
            length: marker.length,
            timestamp,
            data_ptr,
            data_len,
        })
    }
}

pub struct RawRecordIter<'a> {
    state: RawRecordIterState,
    _lifetime: PhantomData<&'a ()>,
}

impl<'a> RawRecordIter<'a> {
    /// Construct an iterator over a live shared-memory node. The iterator
    /// observes the marker chain as it stands and as it grows: returning
    /// `None` on the terminator does not advance the cursor, so a producer
    /// that subsequently writes a record in the terminator's slot becomes
    /// visible on the next call to [`Iterator::next`]. `node_size` bounds
    /// the safe walk extent (the iterator never crosses the node's tail
    /// link array).
    ///
    /// # Safety
    /// `header` must point to a valid `NodeHeader` whose backing store
    /// uses `node_size` as its configured node size. The node must
    /// remain alive for the iterator's lifetime `'a`.
    pub(crate) unsafe fn from_node(header: NonNull<NodeHeader>, node_size: usize) -> Self {
        Self {
            // SAFETY: forwarded from this fn's own contract.
            state: unsafe { RawRecordIterState::from_node(header, node_size) },
            _lifetime: PhantomData,
        }
    }

    /// Construct an iterator over a frozen, marker-prefixed byte snapshot
    /// that has no surrounding `NodeHeader`. The slice must be aligned for
    /// `RecordMarker`; the iterator stops at the end of the slice (or on
    /// an embedded null-marker terminator, whichever comes first) and,
    /// unlike [`from_node`], does not observe any post-construction
    /// mutation of the source bytes.
    pub(crate) fn from_snapshot(region: &'a [u8], base_timestamp: SystemTime) -> Self {
        assert_eq!(
            region
                .as_ptr()
                .align_offset(std::mem::align_of::<RecordMarker>()),
            0,
            "record snapshot must be RecordMarker-aligned"
        );
        let start = region.as_ptr() as *mut RecordMarker;
        let end = unsafe { region.as_ptr().add(region.len()) as *mut u8 };
        // Use a dangling-but-aligned pointer for empty snapshots so we
        // still construct a well-formed `NonNull` without dereferencing.
        let marker = NonNull::new(start).unwrap_or(NonNull::<RecordMarker>::dangling());
        let node_end =
            NonNull::new(end).unwrap_or(NonNull::<RecordMarker>::dangling().cast::<u8>());
        Self {
            // SAFETY: `marker` points within `region` (or is dangling
            // when region is empty, with marker == node_end so next_pieces
            // returns None without dereferencing); `node_end` points at
            // the end of `region`. Both remain valid for `'a` - the
            // input slice's lifetime.
            state: unsafe { RawRecordIterState::from_raw(marker, node_end, base_timestamp) },
            _lifetime: PhantomData,
        }
    }
}

impl<'a> Iterator for RawRecordIter<'a> {
    type Item = RawRecord<'a>;

    fn next(&mut self) -> Option<RawRecord<'a>> {
        let p = self.state.next_pieces()?;
        // SAFETY: lifetime 'a is the wrapper's contract. For from_snapshot
        // it ties to the input slice. For from_node the caller (always
        // a pub(crate) site - StoreView::raw_records / NodeView) keeps
        // the backing node alive for 'a.
        let data = unsafe { std::slice::from_raw_parts(p.data_ptr, p.data_len) };
        Some(RawRecord {
            id: p.id,
            length: p.length,
            timestamp: p.timestamp,
            data,
        })
    }
}

// ---------------------------------------------------------------------------
// StoreView - read-only surface used by the matcher and walkers
// ---------------------------------------------------------------------------

/// Read-only node-level access used by the matcher, tree walkers, and
/// chain iteration. The narrower counterpart of [`StoreOp`]: it carries the
/// data a query evaluator needs to look at a transaction (xid, children,
/// records, metadata) without the unsafe shared-memory contract that
/// [`StoreOp`] adds (refcounts, raw header pointers, node-size geometry).
///
/// Every [`StoreOp`] impl satisfies `StoreView` automatically via
/// a blanket impl below. Standalone implementors - such as an offline
/// import store backed by file-resident bytes - implement this trait
/// directly without ever touching `NodeHeader` or `RecordMarker` layout.
///
/// Callers reach this surface through [`NodeView`]; like that handle,
/// the lifetime safety contract is "the node at `idx` must remain live for
/// the duration of the call." For [`StoreOp`]-backed implementations that
/// means a live ref (`Chain` or `Tree`). For storage-owning implementations
/// it means the store outlives the borrow.
pub trait StoreView {
    fn xid(&self, idx: NodeIdx) -> Xid;
    fn parent_xid(&self, idx: NodeIdx) -> Option<Xid>;
    fn node_timestamp(&self, idx: NodeIdx) -> SystemTime;
    fn node_level(&self, idx: NodeIdx) -> u8;
    fn starts_chain(&self, idx: NodeIdx) -> bool;
    fn ends_chain(&self, idx: NodeIdx) -> bool;
    fn next_chain(&self, idx: NodeIdx) -> Option<NodeIdx>;
    fn link_count(&self, idx: NodeIdx) -> usize;
    fn link(&self, idx: NodeIdx, i: usize) -> Option<NodeIdx>;
    fn raw_records(&self, idx: NodeIdx) -> RawRecordIter<'_>;
    fn record_region(&self, idx: NodeIdx) -> &[u8];
    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta>;
    fn resolve_meta(&self, id: RecordId) -> &RecordMeta;
}

impl<S: StoreBase> StoreView for S {
    fn xid(&self, idx: NodeIdx) -> Xid {
        let h = unsafe { self.node_header(idx).as_ref() };
        h.xid.load(Ordering::Relaxed).expect("node has no xid")
    }

    fn parent_xid(&self, idx: NodeIdx) -> Option<Xid> {
        let h = unsafe { self.node_header(idx).as_ref() };
        h.parent_xid.load(Ordering::Relaxed)
    }

    fn node_timestamp(&self, idx: NodeIdx) -> SystemTime {
        let h = unsafe { self.node_header(idx).as_ref() };
        SystemTime::UNIX_EPOCH + Duration::from_millis(h.timestamp.load(Ordering::Acquire))
    }

    fn node_level(&self, idx: NodeIdx) -> u8 {
        let h = unsafe { self.node_header(idx).as_ref() };
        h.level.load(Ordering::Relaxed)
    }

    fn starts_chain(&self, idx: NodeIdx) -> bool {
        let h = unsafe { self.node_header(idx).as_ref() };
        h.starts_chain.load(Ordering::Relaxed)
    }

    fn ends_chain(&self, idx: NodeIdx) -> bool {
        let h = unsafe { self.node_header(idx).as_ref() };
        h.ends_chain.load(Ordering::Acquire)
    }

    fn next_chain(&self, idx: NodeIdx) -> Option<NodeIdx> {
        let h = unsafe { self.node_header(idx).as_ref() };
        h.next.load(Ordering::Acquire)
    }

    fn link_count(&self, idx: NodeIdx) -> usize {
        let h = unsafe { self.node_header(idx).as_ref() };
        h.links.load(Ordering::Acquire) as usize
    }

    fn link(&self, idx: NodeIdx, i: usize) -> Option<NodeIdx> {
        let header = unsafe { self.node_header(idx) };
        let links = unsafe { header.as_ref() }.links.load(Ordering::Acquire) as usize;
        if i >= links {
            return None;
        }
        let link_data = unsafe { NodeHeader::link(header, self.node_size(), i).read() };
        Some(link_data.idx)
    }

    fn raw_records(&self, idx: NodeIdx) -> RawRecordIter<'_> {
        // SAFETY: callers of StoreView::raw_records hold a ref on idx
        // for the iterator's lifetime; node_header returns a valid
        // header kept alive by that ref, and node_size matches the
        // store's configured geometry.
        unsafe { RawRecordIter::from_node(self.node_header(idx), self.node_size()) }
    }

    fn record_region(&self, idx: NodeIdx) -> &[u8] {
        let header = unsafe { self.node_header(idx) };
        unsafe { NodeHeader::record_region(header) }
    }

    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        StoreBase::record_meta(self, id)
    }

    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        StoreBase::resolve_meta(self, id)
    }
}

/// Resolve record-type metadata without depending on a node graph.
/// Strict subset of [`StoreView`] - exposes only the meta-lookup
/// methods. Used by types that yield records out of a transaction
/// graph (e.g., channel records) and therefore would never call the
/// node-graph half of [`StoreView`].
///
/// Every [`StoreView`] is automatically a [`MetaResolver`] via the
/// blanket impl below, so anything that already serves the wider
/// trait can be passed where the narrower one is required without an
/// explicit adapter.
pub trait MetaResolver {
    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta>;
    fn resolve_meta(&self, id: RecordId) -> &RecordMeta;
}

impl<T: ?Sized + StoreView> MetaResolver for T {
    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        StoreView::record_meta(self, id)
    }
    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        StoreView::resolve_meta(self, id)
    }
}

// ---------------------------------------------------------------------------
// NodeView - lightweight, non-refcounted node access
// ---------------------------------------------------------------------------

/// A lightweight view of a node in shared memory.
///
/// Unlike [`Ref`], this type performs no refcount operations - the caller
/// is responsible for ensuring the underlying node stays alive for the
/// lifetime `'a`. This is used by the query delivery system where the
/// server holds refs alive for the duration of a batch.
///
/// Parametrized by a [`RefKindMarker`] `K` that reflects which refcount
/// kind protects the anchor. Methods available on any kind (`.next_node()`,
/// `.raw_records()`, `.records()`) read data that is protected by both Chain
/// and Tree refs. Methods that dereference linked children (`.link()`,
/// `.links()`, `.link_count()`) are gated on `K = Tree`, because only
/// a tree ref keeps linked subtrees alive.
///
/// `NodeView` is `Copy` - since it performs no refcount operations,
/// there is nothing to clone-track. Copying it is as cheap as copying a
/// pointer and a few small integers.
pub struct NodeView<'a, S: ?Sized + StoreView, K: RefKindMarker> {
    store: &'a S,
    idx: NodeIdx,
    _kind: PhantomData<fn() -> K>,
}

// Hand-rolled rather than derived: derive would add a `K: Clone+Copy`
// bound (because of the PhantomData field), but the marker types
// `Chain`/`Tree` are deliberately *not* Clone+Copy.
impl<'a, S: ?Sized + StoreView, K: RefKindMarker> Clone for NodeView<'a, S, K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, S: ?Sized + StoreView, K: RefKindMarker> Copy for NodeView<'a, S, K> {}

impl<'a, S: ?Sized + StoreView, K: RefKindMarker> NodeView<'a, S, K> {
    /// Create a new node view.
    ///
    /// # Safety
    /// The node at `idx` must be valid in `store` and kept alive for
    /// the lifetime `'a` by a ref of kind `K` (or stronger).
    pub(crate) unsafe fn new(store: &'a S, idx: NodeIdx) -> Self {
        NodeView {
            store,
            idx,
            _kind: PhantomData,
        }
    }

    /// Transaction ID.
    pub fn xid(&self) -> Xid {
        self.store.xid(self.idx)
    }

    /// Parent transaction id, if any.
    pub fn parent_xid(&self) -> Option<Xid> {
        self.store.parent_xid(self.idx)
    }

    /// Wall-clock start time of this transaction.
    pub fn timestamp(&self) -> SystemTime {
        self.store.node_timestamp(self.idx)
    }

    /// Hierarchical level stamped at creation.
    pub fn level(&self) -> u8 {
        self.store.node_level(self.idx)
    }

    /// Whether this node started its chain: the first node the chain
    /// ever had. A reference to it reaches every record of the chain.
    pub fn starts_chain(&self) -> bool {
        self.store.starts_chain(self.idx)
    }

    /// Whether this node ended its chain: its writer retired it with no
    /// next node, so no node or record follows it. Once this reads true,
    /// every record of the node is visible.
    pub fn ends_chain(&self) -> bool {
        self.store.ends_chain(self.idx)
    }

    /// Node index in the backing store.
    pub fn idx(&self) -> NodeIdx {
        self.idx
    }

    /// The store this view reads from.
    pub fn store(&self) -> &'a S {
        self.store
    }

    /// Iterate the raw records (no metadata) in this node. The returned
    /// iterator's data lifetime is `'a`, the same as this handle, since
    /// the backing memory is guaranteed valid for that long.
    pub fn raw_records(&self) -> RawRecordIter<'a> {
        self.store.raw_records(self.idx)
    }

    /// Raw bytes of this node's live records region. The marker-and-payload
    /// stream from `first_marker` up to (but not including) the terminator
    /// marker that sits at `first_marker + front`.
    pub fn record_region(&self) -> &'a [u8] {
        self.store.record_region(self.idx)
    }

    /// Follow the chain to the next node (same transaction). Available for
    /// both Chain and Tree kinds - chain traversal is protected by either.
    pub fn next_node(&self) -> Option<NodeView<'a, S, K>> {
        let next_idx = self.store.next_chain(self.idx)?;
        Some(NodeView {
            store: self.store,
            idx: next_idx,
            _kind: PhantomData,
        })
    }

    /// Iterate the records of this node's chain, enriching raw records
    /// with [`RecordMeta`] from this handle's store. Yields [`Record<'a>`]
    /// values that can be formatted via `Display`.
    pub fn records(self) -> RecordIter<'a, S, K> {
        RecordIter::new(self)
    }

    /// Iterate the raw records (no metadata) of this node's chain.
    pub fn raw_records_chain(self) -> RawChainIter<'a, S, K> {
        RawChainIter::new(self)
    }
}

impl<'a, S: StoreView + 'a, K: RefKindMarker> NodeView<'a, S, K> {
    /// Re-borrow this view with a dyn-erased store reference.
    /// Lets tree walkers and renderers operate against a single
    /// `dyn StoreView` shape regardless of the underlying concrete store.
    pub fn as_dyn(self) -> NodeView<'a, dyn StoreView + 'a, K> {
        let store: &'a (dyn StoreView + 'a) = self.store;
        // SAFETY: dyn-erasure preserves the original view's idx-validity
        // invariant; the borrow lifetime is unchanged.
        unsafe { NodeView::new(store, self.idx) }
    }
}

/// Tree-only operations: linked-child access. A Tree ref protects linked
/// subtrees; a Chain ref does not, so these methods are compile-time gated.
///
/// ```compile_fail
/// use rusty_vessel::node::{Chain, NodeView, local::LocalStore};
/// use std::sync::Arc;
/// fn gate<'a>(n: NodeView<'a, Arc<LocalStore>, Chain>) {
///     let _ = n.link(0); // ERROR: .link() is gated on `Tree`
/// }
/// ```
impl<'a, S: ?Sized + StoreView> NodeView<'a, S, Tree> {
    /// Number of linked children on this node.
    pub fn link_count(&self) -> usize {
        self.store.link_count(self.idx)
    }

    /// Access the `i`-th link. Returns `None` if `i >= self.link_count()`.
    ///
    /// Like other `NodeView` operations, this performs no refcount
    /// operations - the linked subtree is kept alive by the tree ref that
    /// backs this handle (in practice, the batch-level server-side refs).
    pub fn link(&self, i: usize) -> Option<NodeView<'a, S, Tree>> {
        let linked_idx = self.store.link(self.idx, i)?;
        Some(NodeView {
            store: self.store,
            idx: linked_idx,
            _kind: PhantomData,
        })
    }

    /// Downgrade to a `Chain`-kind view. Always safe: tree rights are
    /// a superset of node rights.
    pub fn as_chain(self) -> NodeView<'a, S, Chain> {
        NodeView {
            store: self.store,
            idx: self.idx,
            _kind: PhantomData,
        }
    }

    /// Iterate every linked child across this node's chain. Yields
    /// children in chain-node order, then in link-index order within
    /// each node.
    pub fn links(self) -> LinkIter<'a, S> {
        LinkIter {
            current: Some(self),
            next_idx: 0,
        }
    }
}

// ---------------------------------------------------------------------------
// RawChainIter - raw chain iteration over NodeView
// ---------------------------------------------------------------------------

/// Iterates a node chain starting at a [`NodeView`], yielding
/// [`RawRecord`]s. Resolves no metadata, so a record id the store has
/// no metadata for is yielded like any other.
pub struct RawChainIter<'a, S: ?Sized + StoreView, K: RefKindMarker> {
    current: NodeView<'a, S, K>,
    record_iter: RawRecordIter<'a>,
}

impl<'a, S: ?Sized + StoreView, K: RefKindMarker> RawChainIter<'a, S, K> {
    fn new(current: NodeView<'a, S, K>) -> Self {
        let record_iter = current.raw_records();
        Self {
            current,
            record_iter,
        }
    }

    /// Transaction ID of the chain being iterated.
    pub fn xid(&self) -> Xid {
        self.current.xid()
    }
}

impl<'a, S: ?Sized + StoreView, K: RefKindMarker> Iterator for RawChainIter<'a, S, K> {
    type Item = RawRecord<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(record) = self.record_iter.next() {
                return Some(record);
            }
            let next_node = self.current.next_node()?;
            self.current = next_node;
            self.record_iter = next_node.raw_records();
        }
    }
}

// ---------------------------------------------------------------------------
// RecordIter - enriched chain iteration over NodeView
// ---------------------------------------------------------------------------

/// Iterates a node chain starting at a [`NodeView`], yielding
/// [`Record`]s enriched with metadata via a borrowed store.
///
/// Mirror of [`ChainCursor`] over a [`NodeView`]:
/// - borrows the store (`&'a S`) rather than owning it - no refcount ops
/// - `'a` flows naturally from the [`NodeView`] all the way to yielded
///   [`Record`]s; nothing is held alive by the iterator itself
/// - no `checkpoint` - there is nothing to release, the batch lifetime is
///   externally enforced by whoever keeps the underlying refs alive
pub struct RecordIter<'a, S: ?Sized + StoreView, K: RefKindMarker> {
    raw: RawChainIter<'a, S, K>,
}

impl<'a, S: ?Sized + StoreView, K: RefKindMarker> RecordIter<'a, S, K> {
    fn new(current: NodeView<'a, S, K>) -> Self {
        Self {
            raw: RawChainIter::new(current),
        }
    }

    /// Transaction ID of the chain being iterated.
    pub fn xid(&self) -> Xid {
        self.raw.xid()
    }

    /// Advance the iterator. Returns `None` when the chain is exhausted;
    /// otherwise yields the next record with its resolved metadata.
    pub fn next_record(&mut self) -> Option<Record<'a>> {
        let raw = self.raw.next()?;
        let meta = self.raw.current.store().resolve_meta(raw.id);
        Some(Record {
            id: raw.id,
            length: raw.length,
            timestamp: raw.timestamp,
            data: raw.data,
            meta,
        })
    }
}

impl<'a, S: ?Sized + StoreView, K: RefKindMarker> Iterator for RecordIter<'a, S, K> {
    type Item = Record<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_record()
    }
}

// ---------------------------------------------------------------------------
// LinkIter - iterate linked children across a chain
// ---------------------------------------------------------------------------

/// Lazy iterator over every linked child across a transaction's
/// chain. Walks the chain via [`NodeView::next_node`] and yields each
/// linked child in chain-node order, then link-index order within
/// each node.
pub struct LinkIter<'a, S: ?Sized + StoreView> {
    current: Option<NodeView<'a, S, Tree>>,
    next_idx: usize,
}

impl<'a, S: ?Sized + StoreView> Iterator for LinkIter<'a, S> {
    type Item = NodeView<'a, S, Tree>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let node = self.current?;
            let total = node.link_count();
            if self.next_idx < total {
                let i = self.next_idx;
                self.next_idx += 1;
                if let Some(child) = node.link(i) {
                    return Some(child);
                }
                // links() and child(i) raced - skip and continue.
            } else {
                self.current = node.next_node();
                self.next_idx = 0;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// TreeWalk - pre-order tree traversal yielding VisitItems
// ---------------------------------------------------------------------------

/// Pre-order tree walker: yields one [`VisitItem`] per chain in the tree.
/// Operates against a dyn-erased store; callers with a concrete store
/// type pass [`NodeView::as_dyn`] of their root.
pub struct TreeWalk<'a> {
    stack: Vec<(usize, NodeView<'a, dyn StoreView + 'a, Tree>)>,
    root_level: u8,
    matched_xid: Option<Xid>,
}

impl<'a> Iterator for TreeWalk<'a> {
    type Item = VisitItem<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let (depth, root) = self.stack.pop()?;

        // Children may be linked from any node in the transaction's
        // chain. Push every child, then reverse the just-pushed range
        // in-place so chain-then-link order is preserved on LIFO pop.
        let pushed_at = self.stack.len();
        for child in root.links() {
            self.stack.push((depth + 1, child));
        }
        self.stack[pushed_at..].reverse();

        let xid = root.xid();
        let matched = self.matched_xid == Some(xid);
        let store: &'a (dyn StoreView + 'a) = root.store();
        Some(VisitItem::new(
            store,
            root.idx(),
            depth,
            self.root_level,
            xid,
            matched,
        ))
    }
}

/// Construct a pre-order [`TreeWalk`] starting at `root`,
/// marking the transaction whose `xid` matches `matched_xid` (if any).
pub fn walk_tree<'a>(
    depth: usize,
    root: NodeView<'a, dyn StoreView + 'a, Tree>,
    matched_xid: Option<Xid>,
) -> TreeWalk<'a> {
    TreeWalk {
        root_level: root.level(),
        stack: vec![(depth, root)],
        matched_xid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::RecordId;
    use crate::node::local::LocalStore;
    use crate::registry::{RecordSpec, RecordTypeRegistry};
    use crate::server::query::QueryRegistry;
    use std::sync::Arc;

    /// Drives the matcher's required surface through the blanket
    /// `StoreView` impl on a real `LocalStore`-backed transaction,
    /// confirming xid / timestamp / record iteration all read through
    /// equivalently to the previous direct-`StoreOp` path.
    #[test]
    fn store_view_blanket_reads_through_local_store() {
        let store = LocalStore::new(65536, 4096);
        let registry = Arc::new(RecordTypeRegistry::new(store.clone()).unwrap());
        registry
            .register(RecordSpec::new("marker").format("%u8:flag"))
            .unwrap();
        let query_registry = Arc::new(QueryRegistry::new(1024, Arc::clone(&registry)));

        let xid = Xid::new(7).unwrap();
        let id = RecordId::new(2).unwrap();
        let mut tx =
            crate::transaction::TransactionMut::new_root(xid, 0, store.clone(), query_registry)
                .unwrap();
        tx.channel_mut().write(id, &[42u8]).unwrap();

        // Drive the trait surface explicitly via a NodeView built
        // over the LocalStore. The blanket impl provides every method.
        let head_ref = tx.channel_mut().head();
        let idx = head_ref.idx();
        let view: NodeView<'_, _, Chain> = unsafe { NodeView::new(head_ref.store_ref(), idx) };

        assert_eq!(view.xid(), xid);
        assert_eq!(view.parent_xid(), None);
        assert!(view.starts_chain());
        let _ts = view.timestamp();

        let records: Vec<_> = view.records().collect();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, id);
        assert_eq!(records[0].data, &[42u8]);
        assert_eq!(records[0].meta.schema.name, "marker");
    }

    #[test]
    fn visit_item_view_reads_its_own_chain() {
        let store = LocalStore::new(32768, 4096);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let id = registry.register(RecordSpec::new("payload")).unwrap().id();
        let root_xid = Xid::new(100).unwrap();
        let child_xid = Xid::new(101).unwrap();

        let mut root = store.new_node(root_xid, 0).unwrap();
        root.add_record(id, b"root").unwrap();
        let mut child = root.new_linked(child_xid, root.level() + 1).unwrap();
        child.add_record(id, b"child").unwrap();
        let tree = root.into_tree_node();
        drop(child);

        let seen: Vec<(Xid, Vec<&[u8]>)> = walk_tree(0, tree.as_view().as_dyn(), None)
            .map(|visit| {
                let view = visit.as_view();
                (view.xid(), view.raw_records().map(|r| r.data).collect())
            })
            .collect();
        assert_eq!(
            seen,
            vec![
                (root_xid, vec![&b"root"[..]]),
                (child_xid, vec![&b"child"[..]]),
            ]
        );
    }

    #[test]
    fn raw_records_chain_spans_nodes() {
        let store = LocalStore::new(32768, 4096);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let id = registry.register(RecordSpec::new("payload")).unwrap().id();
        let xid = Xid::new(100).unwrap();

        let mut head = store.new_node(xid, 0).unwrap();
        head.add_record(id, b"one").unwrap();
        let mut next = head.append_node().unwrap();
        next.add_record(id, b"two").unwrap();
        let tree = head.into_tree_node();
        drop(next);

        let iter = tree.as_view().raw_records_chain();
        assert_eq!(iter.xid(), xid);
        let data: Vec<&[u8]> = iter.map(|r| r.data).collect();
        assert_eq!(data, vec![&b"one"[..], &b"two"[..]]);
    }
}
