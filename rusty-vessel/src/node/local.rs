// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::mem::{MaybeUninit, offset_of};
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{self, AtomicPtr, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use thiserror::Error;

use crate::format::{Link, Marker, NodeHeader, NodeIdx, RecordId, RecordMarker, Xid, bounds_check};
use crate::node::RecordMeta;
use crate::util::{OwnedSharedMap, monotonic_nanos};

use super::{NodeView, Ref, RefKindMarker, StoreBase, StoreOp, StoreTransfer};

use super::{ChainRef, TreeRef};

/// Number of slots in the record metadata array. Covers all possible
/// `RecordId` values (1..=65535), indexed by `(id.get() - 1)`.
const META_SLOTS: usize = u16::MAX as usize;

// ---------------------------------------------------------------------------
// Backing - the memory the nodes live in, owned by the store
// ---------------------------------------------------------------------------

/// The block of memory a store carves into nodes. The store owns it, so
/// the block lives exactly as long as the store does, and the store
/// lives as long as its last handle: a node reference reached through
/// a store handle can never outlive the memory it points into.
enum Backing {
    /// A heap allocation, for stores that are not shared with clients.
    Heap(Box<[u8]>),
    /// A shared memory mapping, unmapped when the store is dropped.
    Mapped(OwnedSharedMap),
}

impl Backing {
    fn base(&mut self) -> NonNull<u8> {
        match self {
            Backing::Heap(buf) => NonNull::new(buf.as_mut_ptr()).unwrap(),
            Backing::Mapped(map) => map.addr.cast(),
        }
    }

    fn len(&self) -> usize {
        match self {
            Backing::Heap(buf) => buf.len(),
            Backing::Mapped(map) => map.length,
        }
    }
}

// ---------------------------------------------------------------------------
// FreeList
// ---------------------------------------------------------------------------

struct FreeList {
    range: std::ops::Range<u32>,
    reuse: Vec<u32>,
}

impl FreeList {
    fn new(range: std::ops::Range<u32>) -> Self {
        Self {
            range,
            reuse: Vec::new(),
        }
    }

    fn get(&mut self) -> Option<u32> {
        self.reuse.pop().or_else(|| self.range.next())
    }

    fn put(&mut self, idx: u32) {
        self.reuse.push(idx);
    }
}

// ---------------------------------------------------------------------------
// LocalStore
// ---------------------------------------------------------------------------

/// Local node store. Immutable geometry fields (base, node_size) are
/// accessible without locking. Only the free list requires synchronization.
pub struct LocalStore {
    base: NonNull<u8>,
    node_size: usize,
    /// Largest valid `max_size` for a record reservation: the bytes
    /// available for a single record's payload after the node's own
    /// header, the terminator marker, and the record's own marker have
    /// all been accounted for, and never above `u16::MAX` - a record's
    /// committed length is published through [`Marker::length`].
    max_record_payload: usize,
    /// Largest node space a record written through a channel is allowed
    /// to consume - its payload plus its marker plus the rounding to 8 -
    /// being the configured maximum clamped down to what one node has.
    max_record_size: usize,
    /// The payload that fits within a `max_record_size` footprint,
    /// bounded by `max_record_payload` through that.
    record_payload_budget: usize,
    capacity: u32,
    free_list: Mutex<FreeList>,
    nodes_in_use: AtomicU32,
    meta: Box<[AtomicPtr<RecordMeta>]>,
    /// Highest record id with metadata in `meta`; `record_types` scans
    /// no further.
    meta_high: AtomicU16,
    /// Last-resort reclaim hook consulted when the free list runs dry;
    /// returning `true` means "something was released, retry".
    pressure_handler: std::sync::OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
    /// Receives each retiring node's record tally, so record statistics
    /// cost one call per node rather than one atomic per record.
    record_stats_sink: std::sync::OnceLock<Arc<dyn RecordStatsSink>>,
    /// Held only to be dropped, and declared last so that happens after
    /// every other field: `base` and the node headers point into it.
    _backing: Backing,
}

/// Records committed to one node; bounded by the node's `u32` front.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordStats {
    pub records: u32,
    /// Payload bytes, excluding markers and padding.
    pub bytes: u32,
}

impl RecordStats {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Receiver of record statistics, named after the triggering events.
pub trait RecordStatsSink: Send + Sync {
    /// A node retired carrying this tally.
    fn node_retired(&self, stats: RecordStats);

    /// A record was refused as larger than the record size limit.
    fn record_oversized(&self) {}

    /// A record was written with at least one variable-length field cut
    /// to fit the record size limit.
    fn record_truncated(&self) {}
}

unsafe impl Send for LocalStore {}
unsafe impl Sync for LocalStore {}

impl Drop for LocalStore {
    fn drop(&mut self) {
        for slot in self.meta.iter() {
            let ptr = slot.load(Ordering::Relaxed);
            if !ptr.is_null() {
                // SAFETY: Each non-null pointer was created via Box::into_raw.
                unsafe { drop(Box::from_raw(ptr)) };
            }
        }
    }
}

pub type LocalStoreHandle = Arc<LocalStore>;

impl LocalStore {
    /// Create a store over `block_size` bytes of freshly allocated heap
    /// memory.
    pub fn new(block_size: usize, node_size: usize) -> LocalStoreHandle {
        Self::new_with_limit(block_size, node_size, usize::MAX)
    }

    /// As [`Self::new`], but bounds the node space a single record
    /// written through a channel may consume. The bound is clamped down
    /// to what the node geometry allows, so a caller can only ever ask
    /// for less.
    pub fn new_with_limit(
        block_size: usize,
        node_size: usize,
        max_record_size: usize,
    ) -> LocalStoreHandle {
        let buf = vec![0u8; block_size].into_boxed_slice();
        Self::from_backing(Backing::Heap(buf), node_size, max_record_size)
    }

    /// Create a store over a shared memory mapping, which the store
    /// takes ownership of. The mapping is unmapped when the last handle
    /// to the store is dropped, and no earlier, so nothing reached
    /// through a store handle can point into unmapped memory.
    ///
    /// The mapping must be writable and start zeroed, and nothing else
    /// may write to it while the store exists.
    pub fn new_mapped(
        map: OwnedSharedMap,
        node_size: usize,
        max_record_size: usize,
    ) -> LocalStoreHandle {
        Self::from_backing(Backing::Mapped(map), node_size, max_record_size)
    }

    fn from_backing(
        mut backing: Backing,
        node_size: usize,
        max_record_size: usize,
    ) -> LocalStoreHandle {
        let node_size = node_size.next_multiple_of(8);
        let capacity = (backing.len() / node_size) as u32;
        assert!(capacity > 0);
        assert!(node_size >= NodeHeader::minimum_size());

        let base = backing.base();

        let meta: Box<[AtomicPtr<RecordMeta>]> = (0..META_SLOTS)
            .map(|_| AtomicPtr::new(std::ptr::null_mut()))
            .collect();

        // Pre-populate the reserved RecordId(1) entry.
        let registry_meta = Box::new(RecordMeta::from_schema(crate::protocol::RecordSchema {
            id: crate::format::RECORD_REGISTRY_ID,
            name: "_record_registry".to_string(),
            doc: None,
            format: None,
            fields: Vec::new(),
            display: None,
            display_segments: vec![crate::protocol::DisplaySegment::RawHex],
            once: false,
            unlisted: false,
            internal: true,
        }));
        meta[0].store(Box::into_raw(registry_meta), Ordering::Release);

        // A committed record publishes its length through the u16 in
        // `Marker`, so no node geometry can offer more than that however
        // large the nodes are.
        let max_record_payload = NodeHeader::initial_space(node_size)
            .saturating_sub(size_of::<RecordMarker>())
            .min(u16::MAX as usize);

        // The largest footprint one node can hold is that of the largest
        // payload it can hold. Rounding the limit down to a whole
        // footprint is the storage's own rounding surfacing, not a
        // separate rule.
        let max_record_size = max_record_size.min(max_record_payload + size_of::<RecordMarker>());
        let record_payload_budget = NodeHeader::max_body_within(max_record_size);

        Arc::new(Self {
            base,
            node_size,
            max_record_payload,
            max_record_size,
            record_payload_budget,
            capacity,
            free_list: Mutex::new(FreeList::new(1..capacity)),
            nodes_in_use: AtomicU32::new(0),
            pressure_handler: std::sync::OnceLock::new(),
            record_stats_sink: std::sync::OnceLock::new(),
            meta,
            meta_high: AtomicU16::new(crate::format::RECORD_REGISTRY_ID.get()),
            _backing: backing,
        })
    }

    /// Look up record metadata by `RecordId`. Lock-free.
    #[inline]
    pub fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        let ptr = self.meta[(id.get() - 1) as usize].load(Ordering::Acquire);
        if ptr.is_null() {
            None
        } else {
            // SAFETY: Non-null pointers in the meta array were placed there via
            // Box::into_raw and are never modified or freed while the store is alive.
            Some(unsafe { &*ptr })
        }
    }

    /// Whether `id` has record metadata. Only the slot's nullness is
    /// read, so the load is `Relaxed`: a writer holding a registered id
    /// obtained it after its metadata was stored.
    #[inline]
    fn has_record_meta(&self, id: RecordId) -> bool {
        !self.meta[(id.get() - 1) as usize]
            .load(Ordering::Relaxed)
            .is_null()
    }

    /// The highest record id with metadata.
    pub(crate) fn highest_record_id(&self) -> u16 {
        self.meta_high.load(Ordering::Acquire)
    }

    /// Return all registered record type metadata. Library plumbing
    /// (the registry's own record type) is left out; see
    /// [`RecordMeta::is_internal`]. It still resolves through
    /// `record_meta`.
    pub fn record_types(&self) -> Vec<&RecordMeta> {
        let high = self.meta_high.load(Ordering::Acquire) as usize;
        let mut result = Vec::new();
        for slot in &self.meta[..high] {
            let ptr = slot.load(Ordering::Acquire);
            if !ptr.is_null() {
                let meta = unsafe { &*ptr };
                if !meta.is_internal() {
                    result.push(meta);
                }
            }
        }
        result
    }

    /// Store a `RecordMeta` entry. The caller must ensure uniqueness of `id`.
    /// Returns a reference to the stored metadata.
    ///
    /// # Safety
    /// The slot for `id` must not have been previously populated.
    pub(crate) unsafe fn store_record_meta(&self, meta: Box<RecordMeta>) -> &RecordMeta {
        let id = meta.id();
        let idx = (id.get() - 1) as usize;
        let ptr = Box::into_raw(meta);
        let prev = self.meta[idx].swap(ptr, Ordering::Release);
        debug_assert!(prev.is_null(), "record meta slot {id} was already occupied");
        self.meta_high.fetch_max(id.get(), Ordering::Release);
        unsafe { &*ptr }
    }

    #[inline]
    fn header(&self, idx: NodeIdx) -> NonNull<NodeHeader> {
        assert!(idx.get() < self.capacity);
        unsafe {
            NonNull::new_unchecked(
                self.base
                    .as_ptr()
                    .add((idx.get() as usize - 1) * self.node_size)
                    as *mut NodeHeader,
            )
        }
    }

    /// Install the last-resort memory-pressure hook. Called (outside
    /// the free-list lock) whenever an allocation finds the pool
    /// exhausted; a `true` return means the handler released something
    /// and the allocation should retry. Panics on double installation.
    pub fn set_pressure_handler(&self, handler: Box<dyn Fn() -> bool + Send + Sync>) {
        if self.pressure_handler.set(handler).is_err() {
            panic!("pressure handler already installed");
        }
    }

    /// Install the record statistics sink. Panics on double installation.
    pub fn set_record_stats_sink(&self, sink: Arc<dyn RecordStatsSink>) {
        if self.record_stats_sink.set(sink).is_err() {
            panic!("record stats sink already installed");
        }
    }

    /// Hand a retiring node's tally to the sink, if one is installed and
    /// there is anything to report.
    pub fn report_node_retired(&self, stats: RecordStats) {
        if stats.is_empty() {
            return;
        }
        if let Some(sink) = self.record_stats_sink.get() {
            sink.node_retired(stats);
        }
    }

    /// Tell the sink, if any, that a record was refused as oversized.
    pub fn report_record_oversized(&self) {
        if let Some(sink) = self.record_stats_sink.get() {
            sink.record_oversized();
        }
    }

    /// Tell the sink, if any, that a record was written truncated.
    pub fn report_record_truncated(&self) {
        if let Some(sink) = self.record_stats_sink.get() {
            sink.record_truncated();
        }
    }

    fn alloc(&self, xid: Xid) -> Option<NodeIdx> {
        let raw = loop {
            if let Some(raw) = self.free_list.lock().unwrap().get() {
                break raw;
            }
            // Exhausted: give the pressure handler a chance to release
            // nodes and retry. Each round either frees a retention
            // bucket or reports there is nothing left to release, so
            // the loop terminates.
            match self.pressure_handler.get() {
                Some(handler) if handler() => continue,
                _ => return None,
            }
        };
        self.nodes_in_use.fetch_add(1, Ordering::Relaxed);
        let idx = NodeIdx::new(raw).unwrap();
        let header = self.header(idx);

        unsafe {
            let h = &*header.as_ptr();
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;

            h.xid.store(Some(xid), Ordering::Relaxed);
            h.timestamp.store(timestamp, Ordering::Relaxed);

            // Initial refcounts via fetch_add - safe against concurrent
            // lookups that may briefly bump the refcount.
            h.refs.fetch_add(1, Ordering::Release);
            h.tree_refs.fetch_add(1, Ordering::Release);
        }

        Some(idx)
    }

    /// Return a node to the free list.
    ///
    /// # Safety
    /// The node must have no remaining references.
    unsafe fn free(&self, idx: NodeIdx) {
        self.nodes_in_use.fetch_sub(1, Ordering::Relaxed);
        let header = self.header(idx);
        // Clear all fields after the refcounts. We must not touch refs/tree_refs
        // as they may be involved in concurrent lookups (try_update).
        unsafe {
            let clear_start = header.cast::<u8>().add(offset_of!(NodeHeader, xid));
            let clear_len = size_of::<NodeHeader>() - offset_of!(NodeHeader, xid);
            clear_start.write_bytes(0, clear_len);
        }
        self.free_list.lock().unwrap().put(idx.get());
    }

    pub fn nodes_in_use(&self) -> u32 {
        self.nodes_in_use.load(Ordering::Relaxed)
    }

    pub fn capacity(&self) -> usize {
        self.capacity as usize
    }

    pub fn node_size_bytes(&self) -> usize {
        self.node_size
    }

    /// Largest `max_size` argument any record reservation on this
    /// store can succeed with.
    pub fn max_record_payload(&self) -> usize {
        self.max_record_payload
    }

    /// Largest node space a record written through a channel on this
    /// store may consume, payload and marker and rounding together.
    /// Never above what one node can hold.
    pub fn max_record_size(&self) -> usize {
        self.max_record_size
    }

    /// Largest payload that fits within [`Self::max_record_size`]. A
    /// writer with variable-length fields truncates them to this.
    pub fn record_payload_budget(&self) -> usize {
        self.record_payload_budget
    }

    pub fn block_ptr(&self) -> NonNull<u8> {
        self.base
    }

    pub fn block_size_bytes(&self) -> usize {
        self.node_size * self.capacity as usize
    }
}

// ---------------------------------------------------------------------------
// StoreOp for Arc<LocalStore>
// ---------------------------------------------------------------------------

unsafe impl StoreBase for LocalStore {
    fn node_size(&self) -> usize {
        self.node_size
    }

    unsafe fn node_header(&self, idx: NodeIdx) -> NonNull<NodeHeader> {
        self.header(idx)
    }

    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        LocalStore::record_meta(self, id)
    }

    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        LocalStore::record_meta(self, id).unwrap_or_else(|| {
            panic!(
                "UnknownRecord on server-side LocalStore is impossible \
                 (NodeMut::reserve_record rejects unregistered ids): id={id}"
            )
        })
    }
}

unsafe impl StoreOp for Arc<LocalStore> {
    unsafe fn inc_chain(&self, idx: NodeIdx) {
        let h = unsafe { &*self.header(idx).as_ptr() };
        let old = h.refs.fetch_add(1, Ordering::Relaxed);
        assert!(old > 0, "inc_chain: refs must be > 0");
    }

    unsafe fn dec_chain(&self, idx: NodeIdx) {
        let mut current = idx;
        loop {
            let h = unsafe { &*self.header(current).as_ptr() };
            let old = h.refs.fetch_sub(1, Ordering::Release);
            assert!(old > 0, "dec_chain: refs underflow");

            if old != 1 {
                return; // not last reference
            }

            atomic::fence(Ordering::Acquire);
            let next = h.next.load(Ordering::Relaxed);

            unsafe { self.free(current) };

            match next {
                Some(nxt) => {
                    // The successor has no predecessor now. It still
                    // does not start the chain: the chain's start is gone.
                    let next_h = unsafe { &*self.header(nxt).as_ptr() };
                    next_h.prev.store(None, Ordering::Relaxed);
                    current = nxt;
                }
                None => return,
            }
        }
    }

    unsafe fn inc_tree(&self, idx: NodeIdx) {
        let h = unsafe { &*self.header(idx).as_ptr() };
        let old = h.tree_refs.fetch_add(1, Ordering::Relaxed);
        assert!(old > 0, "inc_tree: tree_refs must be > 0");
    }

    unsafe fn dec_tree(&self, idx: NodeIdx) {
        let mut stack: Vec<NodeIdx> = vec![idx];

        while let Some(current) = stack.pop() {
            let header = self.header(current);
            let h = unsafe { &*header.as_ptr() };
            let old = h.tree_refs.fetch_sub(1, Ordering::Release);
            assert!(old > 0, "dec_tree: tree_refs underflow");

            if old != 1 {
                continue; // not last tree ref
            }

            atomic::fence(Ordering::Acquire);

            // Release implicit tree ref on next
            if let Some(next) = h.next.load(Ordering::Relaxed) {
                stack.push(next);
            }

            // Release implicit tree refs on linked children
            let link_count = h.links.load(Ordering::Relaxed) as usize;
            for i in 0..link_count {
                let link = unsafe { NodeHeader::link(header, self.node_size, i).read() };
                stack.push(link.idx);
            }

            // Release the implicit node ref
            unsafe { self.dec_chain(current) };
        }
    }
}

unsafe impl StoreTransfer for Arc<LocalStore> {
    // Counting-strategy transfer: inc(to) must precede dec(from) because
    // dec_chain cascades forward along `next`.
    unsafe fn transfer_chain(&mut self, from: NodeIdx, to: NodeIdx) {
        unsafe {
            self.inc_chain(to);
            self.dec_chain(from);
        }
    }
}

// ---------------------------------------------------------------------------
// Type aliases
// ---------------------------------------------------------------------------

pub type LocalChainRef = ChainRef<Arc<LocalStore>>;
pub type LocalTreeRef = TreeRef<Arc<LocalStore>>;

// ---------------------------------------------------------------------------
// View -> owned upgrade
// ---------------------------------------------------------------------------

impl<K: RefKindMarker> NodeView<'_, Arc<LocalStore>, K> {
    /// Upgrade this view into an independent owned [`Ref`]. Bumps the
    /// `K`-kind refcount on the LocalStore counting strategy and clones
    /// the store handle. The result has its own lifecycle and may
    /// outlive the scope this view was borrowed from.
    ///
    /// Restricted to `Arc<LocalStore>` because the analogous operation
    /// on `RemoteHandle` requires a server roundtrip ([`Connection::upgrade_view`])
    /// to allocate an independent server-side refcount.
    ///
    /// [`Connection::upgrade_view`]: crate::client::Connection::upgrade_view
    pub fn upgrade(&self) -> Ref<Arc<LocalStore>, K> {
        let store = self.store().clone();
        let idx = self.idx();
        // SAFETY: counting strategy: bumping K::inc on a live view
        // (lifetime guarantees its refcount is currently positive) yields
        // an independent counter increment. The constructed Ref releases
        // that increment on drop.
        unsafe { K::inc(&store, idx) };
        unsafe { Ref::new_unchecked(idx, store) }
    }
}

// ---------------------------------------------------------------------------
// Lookup by index + xid
// ---------------------------------------------------------------------------

const LOOKUP_MAX_RETRIES: usize = 20;

pub fn lookup_node(
    store: &LocalStoreHandle,
    idx: NodeIdx,
    expected_xid: Xid,
) -> Result<LocalChainRef, NodeLookupError> {
    if idx.get() >= store.capacity {
        return Err(NodeLookupError::InvalidIndex);
    }
    let h = unsafe { &*store.header(idx).as_ptr() };

    if h.xid.load(Ordering::Relaxed) != Some(expected_xid) {
        return Err(NodeLookupError::XidMismatch);
    }

    let mut attempts = LOOKUP_MAX_RETRIES;
    h.refs
        .try_update(Ordering::Acquire, Ordering::Relaxed, |refs| {
            if refs == 0 {
                None
            } else if attempts > 0 {
                attempts -= 1;
                Some(refs + 1)
            } else {
                None
            }
        })
        .or(Err(NodeLookupError::Contention))?;

    // Construct the handle so it will be cleaned up if the xid check fails
    let node = unsafe { Ref::new_unchecked(idx, store.clone()) };

    if h.xid.load(Ordering::Relaxed) != Some(expected_xid) {
        return Err(NodeLookupError::XidMismatch);
    }

    Ok(node)
}

pub fn lookup_tree(
    store: &LocalStoreHandle,
    idx: NodeIdx,
    expected_xid: Xid,
) -> Result<LocalTreeRef, NodeLookupError> {
    if idx.get() >= store.capacity {
        return Err(NodeLookupError::InvalidIndex);
    }
    let h = unsafe { &*store.header(idx).as_ptr() };

    if h.xid.load(Ordering::Relaxed) != Some(expected_xid) {
        return Err(NodeLookupError::XidMismatch);
    }

    let mut attempts = LOOKUP_MAX_RETRIES;
    h.tree_refs
        .try_update(Ordering::Acquire, Ordering::Relaxed, |tree_refs| {
            if tree_refs == 0 {
                None
            } else if attempts > 0 {
                attempts -= 1;
                Some(tree_refs + 1)
            } else {
                None
            }
        })
        .or(Err(NodeLookupError::Contention))?;

    // At least one refs must exist since there is a non-zero tree_refs
    debug_assert!(h.refs.load(Ordering::Relaxed) > 0);

    let node = unsafe { Ref::new_unchecked(idx, store.clone()) };

    if h.xid.load(Ordering::Relaxed) != Some(expected_xid) {
        return Err(NodeLookupError::XidMismatch);
    }

    Ok(node)
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Error, Debug)]
pub enum NodeError {
    /// No room for the request at this time - every node in the pool
    /// is in use. The same request may succeed later; this is the
    /// transient backpressure signal. See [`NodeError::Oversized`]
    /// for size-based failures that cannot be retried.
    #[error("no space available")]
    NoSpace,
    #[error("node is not the last in the chain")]
    NotLast,
    /// Record size exceeds the per-node capacity; this size will not
    /// fit regardless of channel state. Retrying with the same size
    /// will not succeed; reduce the request or reconfigure the
    /// underlying node size. See [`NodeError::NoSpace`] for transient
    /// capacity exhaustion.
    #[error("record exceeds per-node capacity")]
    Oversized,
    /// The record id has no metadata in the store: no record type was
    /// registered under it. Retrying with the same id will not succeed.
    #[error("record id is not registered")]
    NotRegistered,
}

#[derive(Error, Debug)]
pub enum NodeLookupError {
    #[error("Invalid node index")]
    InvalidIndex,
    #[error("XID mismatch")]
    XidMismatch,
    #[error("Lookup contention")]
    Contention,
}

/// Opaque monotonic timestamp cell for amortising the clock read across
/// a burst of record emits.
///
/// A caller declares one cell, initialised to [`LogTime::unset`], and
/// passes `Some(&mut cell)` to a series of commits. The first commit
/// reads the monotonic clock, stores it in the cell, and stamps its
/// record with it; subsequent commits reuse the stored reading, so the
/// whole burst shares one coherent timestamp. Passing `None` reads the
/// clock fresh for every record, the default per-record behaviour.
///
/// The stored value is an absolute monotonic-clock reading, so `0` is a
/// safe "unset" sentinel: the clock is astronomically far from zero
/// after boot and can never collide with a real reading.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogTime(u64);

impl LogTime {
    /// An unset cell; the next commit that sees it reads the clock and
    /// fills it in.
    pub const fn unset() -> Self {
        Self(0)
    }

    fn is_unset(self) -> bool {
        self.0 == 0
    }
}

// ---------------------------------------------------------------------------
// NodeMut - mutable view of a node for writing records and building trees
// ---------------------------------------------------------------------------

/// A mutable view of a node in the store. Holds a tree reference on the
/// underlying node. Supports appending records, chaining nodes, and
/// creating linked children.
pub struct NodeMut {
    tree_node: LocalTreeRef,
    space: usize,
    instant_nanos: u64,
    /// Records committed to this node, reported to the store when the
    /// node retires.
    stats: RecordStats,
}

impl Deref for NodeMut {
    type Target = LocalTreeRef;
    fn deref(&self) -> &Self::Target {
        &self.tree_node
    }
}

impl NodeMut {
    /// Remaining space available for records and links in this node.
    pub fn space(&self) -> usize {
        self.space
    }

    /// Records committed to this node so far.
    pub fn stats(&self) -> RecordStats {
        self.stats
    }

    /// Finalize into an immutable tree reference.
    pub fn into_tree_node(self) -> LocalTreeRef {
        let h = self.header();
        if h.next.load(Ordering::Relaxed).is_none() {
            // Release: a reader that sees the mark sees every record.
            h.ends_chain.store(true, Ordering::Release);
        }
        self.tree_node.store.report_node_retired(self.stats);

        // Move the tree_node out without running NodeMut's Drop
        let tree_node = unsafe { std::ptr::read(&self.tree_node) };
        std::mem::forget(self);
        tree_node
    }

    /// Append a record to this node by copying from a byte slice.
    pub fn add_record(&mut self, id: RecordId, data: &[u8]) -> Result<(), NodeError> {
        // SAFETY: The closure initializes exactly data.len() bytes by copying
        // from the source slice, and returns that count.
        unsafe {
            self.add_record_with(id, data.len(), None, |buf| {
                buf.as_mut_ptr()
                    .cast::<u8>()
                    .copy_from_nonoverlapping(data.as_ptr(), data.len());
                data.len()
            })
        }
    }

    /// Append a record to this node, writing data via a closure.
    ///
    /// The closure receives a `MaybeUninit` buffer of `max_size` bytes and
    /// must return the number of bytes actually initialized. The record is
    /// published with that actual length. Padding bytes between the actual
    /// length and the 8-byte-aligned record boundary are zeroed.
    ///
    /// `now` optionally amortises the emit-time clock read across a
    /// burst; see [`LogTime`].
    ///
    /// # Safety
    /// The closure must initialize at least as many bytes as it returns.
    pub unsafe fn add_record_with<F>(
        &mut self,
        id: RecordId,
        max_size: usize,
        now: Option<&mut LogTime>,
        f: F,
    ) -> Result<(), NodeError>
    where
        F: FnOnce(&mut [MaybeUninit<u8>]) -> usize,
    {
        let mut r = self.reserve_record(id, max_size)?;
        let actual = f(r.buffer());
        // SAFETY: caller's closure obligation upgrades to commit's contract.
        unsafe { r.commit(actual, now) };
        Ok(())
    }

    /// Reserve space for a record without publishing it. Returns a
    /// `RecordReservation` exposing a writable buffer; the record only
    /// becomes visible to readers after `commit()` is called.
    ///
    /// Designed for the FFI two-step pattern: C consumers can take a
    /// raw pointer to the buffer, fill it with their native layout, and
    /// commit when done. Dropping the reservation without committing
    /// silently discards the work. The next `reserve_record` call will
    /// hand out the same region, since `header.front` is only advanced
    /// inside `commit`.
    ///
    /// Every record write reaches the node through here. An `id` with
    /// no metadata in the store fails with [`NodeError::NotRegistered`].
    pub fn reserve_record(
        &mut self,
        id: RecordId,
        max_size: usize,
    ) -> Result<RecordReservation<'_>, NodeError> {
        if !self.tree_node.store.has_record_meta(id) {
            return Err(NodeError::NotRegistered);
        }
        let reserved = NodeHeader::record_size(max_size);
        if reserved > self.space {
            return Err(NodeError::Oversized);
        }

        let header_ptr = unsafe { self.tree_node.store.node_header(self.tree_node.idx) };
        let header = unsafe { header_ptr.as_ref() };
        let front_offset = header.front.load(Ordering::Relaxed) as usize;

        let front = unsafe {
            NodeHeader::first_marker(header_ptr)
                .byte_add(front_offset)
                .as_ref()
        };

        bounds_check!(
            unsafe {
                NonNull::from(front).byte_add(reserved).cast::<u8>()
                    <= header_ptr
                        .byte_add(self.tree_node.store.node_size())
                        .cast::<u8>()
            },
            "record would exceed node bounds"
        );

        let dest = unsafe { NonNull::from(front).add(1).cast::<MaybeUninit<u8>>() };

        Ok(RecordReservation {
            node: self,
            marker: NonNull::from(front),
            buffer: dest,
            id,
            max_size,
        })
    }

    /// Commit a previously-reserved record by raw-fields snapshot.
    ///
    /// Used by FFI consumers that need to span the reserve/commit pair
    /// across a borrow boundary the `RecordReservation<'a>` value would
    /// not allow. The safe Rust API path is `RecordReservation::commit`,
    /// which thin-wraps this.
    ///
    /// `now` optionally amortises the emit-time clock read across a burst;
    /// see [`LogTime`].
    ///
    /// # Safety
    /// - `marker`, `buffer`, `id`, and `max_size` must come from a prior
    ///   `reserve_record` on this node whose reservation has not yet
    ///   been committed.
    /// - At least `actual` bytes of the buffer at `buffer` must be
    ///   initialized.
    /// - `actual <= max_size`.
    pub unsafe fn commit_reservation(
        &mut self,
        marker: NonNull<crate::format::RecordMarker>,
        buffer: NonNull<MaybeUninit<u8>>,
        id: RecordId,
        max_size: usize,
        actual: usize,
        now: Option<&mut LogTime>,
    ) {
        assert!(
            actual <= max_size,
            "commit actual {actual} exceeds reservation max_size {max_size}",
        );

        let record_size = NodeHeader::record_size(actual);

        // Zero padding and the next-marker slot. Pre-publish, no
        // reader can see this region since header.front still points
        // before it, but zeroing now means the next reserve_record
        // sees a clean "None" marker without a separate clear step.
        unsafe {
            buffer
                .cast::<u8>()
                .add(actual)
                .write_bytes(0, record_size - actual);
        }

        // Resolve the effective emit time. `None` reads the clock fresh;
        // an unset cell is filled with a fresh reading and reused; a set
        // cell is honoured verbatim so a burst shares one timestamp.
        let now_nanos = match now {
            None => monotonic_nanos(),
            Some(cell) if cell.is_unset() => {
                let n = monotonic_nanos();
                *cell = LogTime(n);
                n
            }
            Some(cell) => cell.0,
        };
        // Clamp both rails silently: a cached instant older than this node
        // (a burst that spilled into a node created after it) floors at the
        // node's own anchor, and an over-range delta saturates rather than
        // wrapping the `u32` field.
        let delta_millis =
            (now_nanos.saturating_sub(self.instant_nanos) / 1_000_000).min(u32::MAX as u64) as u32;

        let marker_ref = unsafe { marker.as_ref() };
        marker_ref
            .timestamp_delta_millis
            .store(delta_millis, Ordering::Relaxed);
        marker_ref.marker.store(
            Some(Marker {
                id,
                length: actual as u16,
            }),
            Ordering::Release,
        );

        let header_ptr = unsafe { self.tree_node.store.node_header(self.tree_node.idx) };
        let header = unsafe { header_ptr.as_ref() };
        header
            .front
            .fetch_add(record_size as u32, Ordering::Release);

        self.space -= record_size;
        self.stats.records += 1;
        self.stats.bytes += actual as u32;
    }

    /// Append a new node in the chain (same xid).
    pub fn append_node(&mut self) -> Result<NodeMut, NodeError> {
        let header = self.header();

        if header.next.load(Ordering::Relaxed).is_some() {
            return Err(NodeError::NotLast);
        }

        let xid = header.xid.load(Ordering::Relaxed).unwrap();
        let next = self.tree_node.store.init_node(xid)?;
        let next_idx = next.idx();
        let next_header = next.header();

        debug_assert_eq!(next_header.prev.load(Ordering::Relaxed), None);
        next_header.prev.store(Some(self.idx()), Ordering::Relaxed);

        // Nodes in a chain share the transaction's level and parent
        // pointers.
        next_header
            .level
            .store(header.level.load(Ordering::Relaxed), Ordering::Relaxed);
        next_header
            .parent
            .store(header.parent.load(Ordering::Relaxed), Ordering::Relaxed);
        next_header
            .parent_xid
            .store(header.parent_xid.load(Ordering::Relaxed), Ordering::Relaxed);

        // The next pointer holds implicit refs on the next node
        let old_refs = next_header.refs.fetch_add(1, Ordering::Relaxed);
        assert!(old_refs > 0);
        let old_tree = next_header.tree_refs.fetch_add(1, Ordering::Relaxed);
        assert!(old_tree > 0);

        header.next.store(Some(next_idx), Ordering::Release);

        Ok(next)
    }

    /// Create a linked child with a new xid, at `level`.
    pub fn new_linked(&mut self, xid: Xid, level: u8) -> Result<NodeMut, NodeError> {
        if self.space < size_of::<Link>() {
            return Err(NodeError::Oversized);
        }

        let header = self.header();
        let links = header.links.load(Ordering::Relaxed);
        if links == u8::MAX {
            return Err(NodeError::Oversized);
        }

        let linked = self.tree_node.store.new_node(xid, level)?;
        let linked_header = linked.header();

        // Set parent pointers on the child
        debug_assert_eq!(linked_header.parent.load(Ordering::Relaxed), None);
        linked_header
            .parent
            .store(Some(self.idx()), Ordering::Relaxed);
        linked_header.parent_xid.store(
            Some(header.xid.load(Ordering::Relaxed).unwrap()),
            Ordering::Relaxed,
        );

        // Write link entry
        let header_ptr = unsafe { self.tree_node.store.node_header(self.tree_node.idx) };
        let link_ptr =
            NodeHeader::link(header_ptr, self.tree_node.store.node_size(), links as usize);
        bounds_check!(
            link_ptr.cast::<u8>() >= header_ptr.cast(),
            "link pointer falls outside node"
        );
        bounds_check!(
            unsafe {
                link_ptr.add(1).cast::<u8>()
                    <= header_ptr.byte_add(self.tree_node.store.node_size()).cast()
            },
            "link pointer falls outside node"
        );
        unsafe {
            link_ptr.write(Link {
                xid,
                idx: linked.idx(),
            });
        }

        // The link holds an implicit tree_refs on the linked node
        let old_tree = linked_header.tree_refs.fetch_add(1, Ordering::Relaxed);
        assert!(old_tree > 0);

        // Increment link count
        let old_links = header.links.fetch_add(1, Ordering::Release);
        assert!(old_links == links);

        self.space -= size_of::<Link>();

        Ok(linked)
    }
}

impl Drop for NodeMut {
    fn drop(&mut self) {
        let h = self.header();
        if h.next.load(Ordering::Relaxed).is_none() {
            // Release: a reader that sees the mark sees every record.
            h.ends_chain.store(true, Ordering::Release);
        }
        self.tree_node.store.report_node_retired(self.stats);
    }
}

// ---------------------------------------------------------------------------
// RecordReservation - two-step record write (reserve / commit)
// ---------------------------------------------------------------------------

/// Outstanding reservation for an in-progress record write. The buffer
/// is held but the record is not visible to readers until `commit` is
/// called. Dropping without commit silently discards the reservation;
/// the next `reserve_record` returns the same region.
#[must_use = "drop without commit() discards the reservation; the reserved bytes never reach readers"]
pub struct RecordReservation<'a> {
    node: &'a mut NodeMut,
    marker: NonNull<crate::format::RecordMarker>,
    buffer: NonNull<MaybeUninit<u8>>,
    id: RecordId,
    max_size: usize,
}

impl<'a> RecordReservation<'a> {
    /// Writable buffer of `max_size` bytes for the record body.
    ///
    /// The bytes are uninitialized; the caller is responsible for
    /// initializing them before `commit`.
    pub fn buffer(&mut self) -> &mut [MaybeUninit<u8>] {
        unsafe { std::slice::from_raw_parts_mut(self.buffer.as_ptr(), self.max_size) }
    }

    /// `max_size` as reserved.
    pub fn max_size(&self) -> usize {
        self.max_size
    }

    /// The `RecordId` this reservation was made for.
    pub fn id(&self) -> RecordId {
        self.id
    }

    /// Decompose into the raw fields needed by
    /// `NodeMut::commit_reservation`. Consumes the reservation,
    /// releasing the borrow on the underlying node so callers that
    /// stash the snapshot (e.g. the FFI Channel handle) can still drive
    /// other operations on the node before committing.
    pub fn into_parts(
        self,
    ) -> (
        NonNull<crate::format::RecordMarker>,
        NonNull<MaybeUninit<u8>>,
        RecordId,
        usize,
    ) {
        (self.marker, self.buffer, self.id, self.max_size)
    }

    /// Publish the record with `actual` initialized bytes.
    ///
    /// After this call, the record becomes visible to readers (via the
    /// `header.front` advance that follows the atomic marker store).
    ///
    /// `now` optionally amortises the emit-time clock read across a
    /// burst; see [`LogTime`].
    ///
    /// # Safety
    /// Caller must have initialized at least `actual` bytes of the
    /// buffer returned by `buffer()`. `actual` must be `<= max_size`.
    pub unsafe fn commit(self, actual: usize, now: Option<&mut LogTime>) {
        unsafe {
            self.node.commit_reservation(
                self.marker,
                self.buffer,
                self.id,
                self.max_size,
                actual,
                now,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// LocalStore::new_node - allocates a NodeMut
// ---------------------------------------------------------------------------

impl LocalStore {
    /// Allocate a node that starts a chain at `level`. The nodes the
    /// chain rolls over to take the same level.
    pub fn new_node(self: &LocalStoreHandle, xid: Xid, level: u8) -> Result<NodeMut, NodeError> {
        let node = self.init_node(xid)?;
        let header = node.header();
        header.starts_chain.store(true, Ordering::Relaxed);
        header.level.store(level, Ordering::Relaxed);
        Ok(node)
    }

    /// Allocate a node that does not start a chain.
    fn init_node(self: &LocalStoreHandle, xid: Xid) -> Result<NodeMut, NodeError> {
        let idx = self.alloc(xid).ok_or(NodeError::NoSpace)?;
        let header_ptr = self.header(idx);
        let header = unsafe { header_ptr.as_ref() };

        debug_assert_eq!(header.next.load(Ordering::Relaxed), None);
        debug_assert_eq!(header.links.load(Ordering::Relaxed), 0);
        debug_assert_eq!(header.front.load(Ordering::Relaxed), 0);
        debug_assert_eq!(header.level.load(Ordering::Relaxed), 0);

        // Clear the first record marker so iteration sees None
        unsafe { NodeHeader::first_marker(header_ptr).write_bytes(0, 1) };

        let space = NodeHeader::initial_space(self.node_size);
        debug_assert!(space > 0, "newly allocated node has no available space");

        let tree_node = unsafe { Ref::new_unchecked(idx, self.clone()) };

        Ok(NodeMut {
            tree_node,
            space,
            instant_nanos: monotonic_nanos(),
            stats: RecordStats::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{self, RecordId, Xid};
    use std::sync::atomic::Ordering;
    use std::time::SystemTime;

    #[test]
    fn max_record_payload_stops_at_the_marker_length_width() {
        // A node with room for far more than a u16 can describe. The
        // committed length rides in `Marker`, so the geometry cannot
        // offer what the marker could not report.
        let node_size = 128 * 1024;
        let store = LocalStore::new(2 * node_size, node_size);
        assert!(format::NodeHeader::initial_space(node_size) > u16::MAX as usize);
        assert_eq!(store.max_record_payload(), u16::MAX as usize);
        // The limit is a footprint, and the payload it buys stays under
        // what the marker's length field can describe.
        assert!(store.record_payload_budget() <= u16::MAX as usize);
        assert_eq!(
            store.record_payload_budget(),
            format::NodeHeader::max_body_within(store.max_record_size())
        );
    }

    #[test]
    fn alloc_exhaustion_consults_pressure_handler() {
        let store = LocalStore::new(4 * 4096, 4096);

        // Fill the pool to genuine exhaustion with no handler in play.
        let mut held_refs = Vec::new();
        let mut xid = 1u64;
        while let Ok(node) = store.new_node(Xid::new(xid).unwrap(), 0) {
            held_refs.push(node.into_tree_node());
            xid += 1;
        }
        let full = held_refs.len();
        assert!(full > 0);

        // Stand-in for the retention wheels: held refs the handler can
        // release one per round.
        let held = Arc::new(Mutex::new(held_refs));
        let handler_held = Arc::clone(&held);
        store.set_pressure_handler(Box::new(move || {
            handler_held.lock().unwrap().pop().is_some()
        }));

        // Pool exhausted: the allocation must succeed by pressuring a
        // held ref out rather than failing with NoSpace.
        let mut fresh_nodes = Vec::new();
        let node = store
            .new_node(Xid::new(100).unwrap(), 0)
            .expect("pressure handler frees room");
        fresh_nodes.push(node.into_tree_node());
        assert_eq!(held.lock().unwrap().len(), full - 1);

        // Drain the remaining held refs the same way, then the
        // transient NoSpace surfaces once nothing is left to release.
        for i in 0..full - 1 {
            let node = store
                .new_node(Xid::new(200 + i as u64).unwrap(), 0)
                .expect("handler still has refs to release");
            fresh_nodes.push(node.into_tree_node());
        }
        assert!(held.lock().unwrap().is_empty());
        assert!(matches!(
            store.new_node(Xid::new(999).unwrap(), 0),
            Err(NodeError::NoSpace)
        ));
    }

    fn create_test_store() -> LocalStoreHandle {
        let store = LocalStore::new(32768, 4096);
        // Pre-register RecordIds 2..=255 so tests can use them freely.
        for i in 2u16..=255 {
            let id = RecordId::new(i).unwrap();
            let meta = Box::new(super::super::RecordMeta::from_schema(
                crate::protocol::RecordSchema {
                    id,
                    name: format!("test_record_{i}"),
                    doc: None,
                    format: None,
                    fields: Vec::new(),
                    display: None,
                    display_segments: vec![crate::protocol::DisplaySegment::RawHex],
                    once: false,
                    unlisted: false,
                    internal: false,
                },
            ));
            // SAFETY: each slot is written once.
            unsafe { store.store_record_meta(meta) };
        }
        store
    }

    fn create_test_node(store: &LocalStoreHandle, xid: u64) -> NodeMut {
        store
            .new_node(Xid::new(xid).unwrap(), 0)
            .expect("create node")
    }

    /// Sink that records every retirement report in order.
    #[derive(Default)]
    struct Tally(Mutex<Vec<RecordStats>>);

    impl RecordStatsSink for Tally {
        fn node_retired(&self, stats: RecordStats) {
            self.0.lock().unwrap().push(stats);
        }
    }

    fn install_tally(store: &LocalStoreHandle) -> Arc<Tally> {
        let tally = Arc::new(Tally::default());
        store.set_record_stats_sink(Arc::clone(&tally) as Arc<dyn RecordStatsSink>);
        tally
    }

    #[test]
    fn record_stats_reported_when_node_retires() {
        let store = create_test_store();
        let tally = install_tally(&store);

        let mut node = create_test_node(&store, 1);
        add_string_record(&mut node, 1, "hello").unwrap();
        add_string_record(&mut node, 2, "world!").unwrap();
        assert_eq!(
            node.stats(),
            RecordStats {
                records: 2,
                bytes: 11
            }
        );
        // Nothing leaves the node until it retires.
        assert!(tally.0.lock().unwrap().is_empty());

        let _tree = node.into_tree_node();
        assert_eq!(
            tally.0.lock().unwrap().as_slice(),
            &[RecordStats {
                records: 2,
                bytes: 11
            }]
        );

        // Drop is the other retirement path; an empty tally is not reported.
        let mut node = create_test_node(&store, 2);
        add_string_record(&mut node, 1, "x").unwrap();
        drop(node);
        drop(create_test_node(&store, 3));
        let reports = tally.0.lock().unwrap();
        assert_eq!(reports.len(), 2);
        assert_eq!(
            reports[1],
            RecordStats {
                records: 1,
                bytes: 1
            }
        );
    }

    #[test]
    fn record_stats_without_sink_is_a_no_op() {
        let store = LocalStore::new(65536, 4096);
        let mut node = create_test_node(&store, 1);
        add_string_record(&mut node, 1, "hello").unwrap();
        drop(node);
        store.report_record_oversized();
    }

    fn add_string_record(node: &mut NodeMut, id: u16, data: &str) -> Result<(), NodeError> {
        node.add_record(RecordId::new(id).unwrap(), data.as_bytes())
    }

    fn verify_pattern_data(data: &[u8], expected: u8) {
        for (i, &byte) in data.iter().enumerate() {
            assert_eq!(byte, expected, "pattern mismatch at byte {}", i);
        }
    }

    // --- Refcount management ---

    #[test]
    fn test_node_basic() {
        let store = create_test_store();
        let node = create_test_node(&store, 1).into_tree_node();
        let cloned = node.clone();
        drop(node);
        assert_eq!(store.nodes_in_use(), 1);
        drop(cloned);
        assert_eq!(store.nodes_in_use(), 0);
    }

    #[test]
    fn test_multiple_nodes() {
        let store = create_test_store();
        let n1 = create_test_node(&store, 1);
        let n2 = create_test_node(&store, 2);
        assert_eq!(store.nodes_in_use(), 2);
        drop(n1);
        assert_eq!(store.nodes_in_use(), 1);
        drop(n2);
        assert_eq!(store.nodes_in_use(), 0);
    }

    #[test]
    fn test_tree_clone() {
        let store = create_test_store();
        let node = create_test_node(&store, 1).into_tree_node();
        let clones: Vec<_> = (0..5).map(|_| node.clone()).collect();
        drop(node);
        assert_eq!(store.nodes_in_use(), 1);
        drop(clones);
        assert_eq!(store.nodes_in_use(), 0);
    }

    #[test]
    fn test_as_chain() {
        let store = create_test_store();
        let tree = create_test_node(&store, 1).into_tree_node();
        let node = tree.as_chain();
        drop(tree);
        assert_eq!(store.nodes_in_use(), 1);
        drop(node);
        assert_eq!(store.nodes_in_use(), 0);
    }

    // --- Chaining ---

    #[test]
    fn test_node_chaining() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        let mut n2 = n1.append_node().expect("append n2");
        let n3 = n2.append_node().expect("append n3");
        assert_eq!(store.nodes_in_use(), 3);

        let tree1 = n1.into_tree_node();
        drop(n2);
        drop(n3);

        // Traverse chain
        let mut count = 1;
        let mut cur = tree1.clone();
        while let Some(next) = cur.next_node() {
            cur = next;
            count += 1;
        }
        assert_eq!(count, 3);

        assert_eq!(store.nodes_in_use(), 3);
        drop(cur);
        drop(tree1);
        assert_eq!(store.nodes_in_use(), 0);
    }

    #[test]
    fn test_append_to_non_last_fails() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        let _n2 = n1.append_node().unwrap();
        let result = n1.append_node();
        assert!(matches!(result, Err(NodeError::NotLast)));
    }

    // --- Linked children ---

    #[test]
    fn test_linked_child_creation() {
        let store = create_test_store();
        let mut parent = create_test_node(&store, 1);
        let child = parent
            .new_linked(Xid::new(2).unwrap(), parent.level() + 1)
            .unwrap();

        assert_eq!(parent.link_count(), 1);
        let child_h = child.header();
        assert_eq!(
            child_h.xid.load(Ordering::Relaxed),
            Some(Xid::new(2).unwrap())
        );
        assert_eq!(
            child_h.parent_xid.load(Ordering::Relaxed),
            Some(Xid::new(1).unwrap())
        );
        assert_eq!(store.nodes_in_use(), 2);
    }

    #[test]
    fn test_level_stamped_at_creation() {
        let store = create_test_store();
        let level = |n: &NodeMut| n.header().level.load(Ordering::Relaxed);

        // A chain starts at the level it is given.
        let mut root = store.new_node(Xid::new(1).unwrap(), 1).unwrap();
        assert_eq!(level(&root), 1);

        // Chain rollover keeps the same level.
        let root_next = root.append_node().unwrap();
        assert_eq!(level(&root_next), 1);

        // A linked child takes the level it is given: deeper, the same as
        // its parent's, or any other.
        let mut child = root.new_linked(Xid::new(2).unwrap(), 2).unwrap();
        assert_eq!(level(&child), 2);
        let sibling_level = root.new_linked(Xid::new(3).unwrap(), 1).unwrap();
        assert_eq!(level(&sibling_level), 1);
        let jump = root.new_linked(Xid::new(4).unwrap(), 9).unwrap();
        assert_eq!(level(&jump), 9);

        // The child's own chain rollover stays at the child's level.
        let child_next = child.append_node().unwrap();
        assert_eq!(level(&child_next), 2);
    }

    #[test]
    fn test_chain_rollover_keeps_parent_pointers() {
        let store = create_test_store();
        let parent = |n: &NodeMut| {
            let h = n.header();
            (
                h.parent.load(Ordering::Relaxed),
                h.parent_xid.load(Ordering::Relaxed),
            )
        };

        // No node of a root's chain has a parent.
        let mut root = create_test_node(&store, 1);
        let root_next = root.append_node().unwrap();
        assert_eq!(parent(&root_next), (None, None));

        // Every node of a linked child's chain has the child's parent.
        let mut child = root.new_linked(Xid::new(2).unwrap(), 1).unwrap();
        let expected = (Some(root.idx()), Some(Xid::new(1).unwrap()));
        assert_eq!(parent(&child), expected);
        let mut child_next = child.append_node().unwrap();
        assert_eq!(parent(&child_next), expected);
        let child_last = child_next.append_node().unwrap();
        assert_eq!(parent(&child_last), expected);
    }

    #[test]
    fn test_linked_traversal() {
        let store = create_test_store();
        let mut parent = create_test_node(&store, 100);
        let mut c1 = parent
            .new_linked(Xid::new(101).unwrap(), parent.level() + 1)
            .unwrap();
        let mut c2 = parent
            .new_linked(Xid::new(102).unwrap(), parent.level() + 1)
            .unwrap();
        let mut c3 = parent
            .new_linked(Xid::new(103).unwrap(), parent.level() + 1)
            .unwrap();

        add_string_record(&mut c1, 1, "c1").unwrap();
        add_string_record(&mut c2, 2, "c2").unwrap();
        add_string_record(&mut c3, 3, "c3").unwrap();

        let tree = parent.into_tree_node();
        drop(c1);
        drop(c2);
        drop(c3);

        assert_eq!(tree.link_count(), 3);
        for i in 0..3 {
            let child = tree.link(i).expect("child");
            let xid = child.header().xid.load(Ordering::Relaxed).unwrap();
            assert_eq!(xid.get(), 101 + i as u64);
            let recs: Vec<_> = child.raw_records().collect();
            assert_eq!(recs.len(), 1);
        }
        assert!(tree.link(3).is_none());

        drop(tree);
        assert_eq!(store.nodes_in_use(), 0);
    }

    #[test]
    fn test_linked_refcounts() {
        let store = create_test_store();
        let mut parent = create_test_node(&store, 1);
        let c1 = parent
            .new_linked(Xid::new(2).unwrap(), parent.level() + 1)
            .unwrap();
        let c2 = parent
            .new_linked(Xid::new(3).unwrap(), parent.level() + 1)
            .unwrap();

        let parent_tree = parent.into_tree_node();
        drop(c1);
        drop(c2);
        assert_eq!(store.nodes_in_use(), 3);

        let linked0 = parent_tree.link(0).unwrap();
        drop(parent_tree);
        // parent freed, child1 still held, child2 freed
        assert_eq!(store.nodes_in_use(), 1);

        drop(linked0);
        assert_eq!(store.nodes_in_use(), 0);
    }

    #[test]
    fn test_linked_and_chained() {
        let store = create_test_store();
        let mut parent = create_test_node(&store, 1);
        let c1 = parent
            .new_linked(Xid::new(10).unwrap(), parent.level() + 1)
            .unwrap();
        let mut next = parent.append_node().unwrap();
        let c2 = next
            .new_linked(Xid::new(11).unwrap(), next.level() + 1)
            .unwrap();

        assert_eq!(store.nodes_in_use(), 4);

        let tree = parent.into_tree_node();
        drop(c1);
        drop(next);
        drop(c2);

        assert_eq!(tree.link_count(), 1);
        let next_tree = tree.next_node().unwrap();
        assert_eq!(next_tree.link_count(), 1);

        drop(tree);
        assert_eq!(store.nodes_in_use(), 2);
        drop(next_tree);
        assert_eq!(store.nodes_in_use(), 0);
    }

    // --- Records ---

    #[test]
    fn test_add_single_record() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let initial = node.space();

        add_string_record(&mut node, 1, "hello").unwrap();
        assert_eq!(node.space(), initial - format::NodeHeader::record_size(5));

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id.get(), 1);
        assert_eq!(recs[0].data, b"hello");

        let elapsed = SystemTime::now().duration_since(recs[0].timestamp).unwrap();
        assert!(elapsed.as_secs() < 1);
    }

    #[test]
    fn test_add_multiple_records() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);

        add_string_record(&mut node, 1, "first").unwrap();
        add_string_record(&mut node, 2, "second").unwrap();
        add_string_record(&mut node, 3, "third").unwrap();

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0].data, b"first");
        assert_eq!(recs[1].data, b"second");
        assert_eq!(recs[2].data, b"third");
    }

    #[test]
    fn test_iterate_empty_node() {
        let store = create_test_store();
        let node = create_test_node(&store, 1);
        let tree = node.into_tree_node();
        assert_eq!(tree.raw_records().count(), 0);
    }

    #[test]
    fn test_add_empty_record() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let initial = node.space();

        node.add_record(RecordId::new(42).unwrap(), &[]).unwrap();
        assert_eq!(node.space(), initial - format::NodeHeader::record_size(0));

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id.get(), 42);
        assert_eq!(recs[0].length, 0);
    }

    #[test]
    fn test_alignment_edge_cases() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let sizes = [1, 7, 8, 9, 15, 16, 17];

        for &size in &sizes {
            let data: Vec<u8> = (0..size).map(|i| (i as u8) + 100).collect();
            node.add_record(RecordId::new(size as u16).unwrap(), &data)
                .unwrap();
        }

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        assert_eq!(recs.len(), sizes.len());
        for (i, &size) in sizes.iter().enumerate() {
            assert_eq!(recs[i].length as usize, size);
            let expected: Vec<u8> = (0..size).map(|j| (j as u8) + 100).collect();
            assert_eq!(recs[i].data, &expected[..]);
        }
    }

    #[test]
    fn test_record_ordering_preserved() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);

        for i in 1..=20u16 {
            let data = format!("record_{}", i);
            add_string_record(&mut node, i, &data).unwrap();
        }

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        assert_eq!(recs.len(), 20);
        for (i, rec) in recs.iter().enumerate() {
            assert_eq!(rec.id.get(), (i + 1) as u16);
            assert_eq!(rec.data, format!("record_{}", i + 1).as_bytes());
        }
    }

    #[test]
    fn test_records_with_same_id() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);

        add_string_record(&mut node, 1, "first").unwrap();
        add_string_record(&mut node, 1, "second").unwrap();
        add_string_record(&mut node, 1, "third").unwrap();

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        assert_eq!(recs.len(), 3);
        assert!(recs.iter().all(|r| r.id.get() == 1));
        assert_eq!(recs[0].data, b"first");
        assert_eq!(recs[1].data, b"second");
        assert_eq!(recs[2].data, b"third");
    }

    #[test]
    fn test_iterate_multiple_times() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        add_string_record(&mut node, 1, "a").unwrap();
        add_string_record(&mut node, 2, "b").unwrap();

        let tree = node.into_tree_node();
        let r1: Vec<_> = tree.raw_records().collect();
        let r2: Vec<_> = tree.raw_records().collect();
        assert_eq!(r1.len(), r2.len());
        for (a, b) in r1.iter().zip(r2.iter()) {
            assert_eq!(a.id, b.id);
            assert_eq!(a.data, b.data);
        }
    }

    // --- Error handling ---

    #[test]
    fn test_oversized_error() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let big = vec![0xAA; 500];
        let mut count = 0u16;
        while node
            .add_record(RecordId::new(count + 1).unwrap(), &big)
            .is_ok()
        {
            count += 1;
        }
        assert!(matches!(
            node.add_record(RecordId::new(count + 1).unwrap(), &big),
            Err(NodeError::Oversized)
        ));

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        assert_eq!(recs.len(), count as usize);
        for r in &recs {
            verify_pattern_data(r.data, 0xAA);
        }
    }

    #[test]
    fn test_out_of_nodes() {
        // capacity = 32768/4096 = 8, free list 1..8 = 7 nodes
        let store = create_test_store();
        let mut nodes = Vec::new();
        for i in 1..=7u64 {
            nodes.push(create_test_node(&store, i));
        }
        assert_eq!(store.nodes_in_use(), 7);
        let result = store.new_node(Xid::new(99).unwrap(), 0);
        assert!(matches!(result, Err(NodeError::NoSpace)));
    }

    // --- Data integrity ---

    #[test]
    fn test_space_tracking() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let initial = node.space();
        let items = [("hello", 5), ("1234567890", 10), ("abc", 3)];
        let mut expected = initial;
        for (data, _) in &items {
            add_string_record(&mut node, 1, data).unwrap();
            expected -= format::NodeHeader::record_size(data.len());
            assert_eq!(node.space(), expected);
        }
    }

    #[test]
    fn test_record_data_isolation() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let patterns: [u8; 4] = [0x00, 0xFF, 0xAA, 0x55];
        for (i, &p) in patterns.iter().enumerate() {
            node.add_record(RecordId::new((i + 1) as u16).unwrap(), &[p; 50])
                .unwrap();
        }

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        for (i, &p) in patterns.iter().enumerate() {
            verify_pattern_data(recs[i].data, p);
        }
    }

    #[test]
    fn test_large_records() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let patterns: [u8; 4] = [0x11, 0x22, 0x33, 0x44];
        for (i, &p) in patterns.iter().enumerate() {
            node.add_record(RecordId::new((i + 1) as u16).unwrap(), &vec![p; 800])
                .unwrap();
        }

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        assert_eq!(recs.len(), 4);
        for (i, &p) in patterns.iter().enumerate() {
            assert_eq!(recs[i].data.len(), 800);
            verify_pattern_data(recs[i].data, p);
        }
    }

    #[test]
    fn test_max_size_record() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let max_data = node
            .space()
            .saturating_sub(format::NodeHeader::record_size(0));
        let data = vec![0x42; max_data];
        node.add_record(RecordId::new(1).unwrap(), &data).unwrap();

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].data.len(), max_data);
        verify_pattern_data(recs[0].data, 0x42);
    }

    #[test]
    fn test_mixed_record_sizes() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let sizes = [1usize, 10, 100, 1000];
        for (i, &size) in sizes.iter().enumerate() {
            let data = vec![(i as u8) + 65; size];
            node.add_record(RecordId::new((i + 1) as u16).unwrap(), &data)
                .unwrap();
        }

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        assert_eq!(recs.len(), sizes.len());
        for (i, &size) in sizes.iter().enumerate() {
            assert_eq!(recs[i].length as usize, size);
            verify_pattern_data(recs[i].data, (i as u8) + 65);
        }
    }

    #[test]
    fn test_timestamp_increases() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        for i in 0..5u16 {
            add_string_record(&mut node, i + 1, "test").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.raw_records().collect();
        let mut prev = SystemTime::UNIX_EPOCH;
        for r in &recs {
            assert!(r.timestamp >= prev);
            prev = r.timestamp;
        }
    }

    // --- Lookup ---

    #[test]
    fn test_lookup_node() {
        let store = create_test_store();
        let node = create_test_node(&store, 42);
        let idx = node.idx();
        let xid = Xid::new(42).unwrap();

        let found = lookup_node(&store, idx, xid).expect("lookup should succeed");
        assert_eq!(found.idx(), idx);

        let bad = lookup_node(&store, idx, Xid::new(999).unwrap());
        assert!(matches!(bad, Err(NodeLookupError::XidMismatch)));
    }

    #[test]
    fn only_a_node_starting_a_chain_is_marked() {
        let store = create_test_store();
        let mut head = create_test_node(&store, 1);
        let mut appended = head.append_node().unwrap();
        let child = appended
            .new_linked(Xid::new(2).unwrap(), appended.level() + 1)
            .unwrap();

        assert!(head.header().starts_chain.load(Ordering::Relaxed));
        assert!(!appended.header().starts_chain.load(Ordering::Relaxed));
        assert!(
            child.header().starts_chain.load(Ordering::Relaxed),
            "a linked child starts a chain of its own"
        );
    }

    #[test]
    fn lookup_tells_whether_it_reached_the_chains_start() {
        let store = create_test_store();
        let mut head = create_test_node(&store, 42);
        let appended = head.append_node().unwrap();
        let xid = Xid::new(42).unwrap();

        let found = lookup_node(&store, head.idx(), xid).unwrap();
        assert!(found.as_view().starts_chain());
        // Every node of the chain carries its xid.
        let found = lookup_node(&store, appended.idx(), xid).unwrap();
        assert!(!found.as_view().starts_chain());
    }

    #[test]
    fn test_lookup_tree() {
        let store = create_test_store();
        let node = create_test_node(&store, 42);
        let idx = node.idx();
        let xid = Xid::new(42).unwrap();

        let found = lookup_tree(&store, idx, xid).expect("lookup should succeed");
        assert_eq!(found.idx(), idx);

        let bad = lookup_tree(&store, idx, Xid::new(999).unwrap());
        assert!(matches!(bad, Err(NodeLookupError::XidMismatch)));
    }

    #[test]
    fn test_lookup_invalid_index() {
        let store = create_test_store();
        let bad_idx = NodeIdx::new(999).unwrap();
        let xid = Xid::new(1).unwrap();

        assert!(matches!(
            lookup_node(&store, bad_idx, xid),
            Err(NodeLookupError::InvalidIndex)
        ));
        assert!(matches!(
            lookup_tree(&store, bad_idx, xid),
            Err(NodeLookupError::InvalidIndex)
        ));
    }

    // --- Chain cleanup ---

    #[test]
    fn test_dec_chain_updates_successor() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        let n2 = n1.append_node().unwrap();

        let tree1 = n1.into_tree_node();
        let tree2 = n2.into_tree_node();

        // n2 has prev pointing to n1
        assert!(tree2.header().prev.load(Ordering::Relaxed).is_some());
        assert!(!tree2.header().starts_chain.load(Ordering::Relaxed));

        // Drop tree1. dec_chain clears n2's prev; n2 still does not
        // start the chain, the chain's start is gone.
        drop(tree1);
        assert_eq!(tree2.header().prev.load(Ordering::Relaxed), None);
        assert!(!tree2.header().starts_chain.load(Ordering::Relaxed));

        drop(tree2);
        assert_eq!(store.nodes_in_use(), 0);
    }

    // --- ChainCursor ---

    #[test]
    fn test_chain_iter_single_node() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        add_string_record(&mut node, 1, "a").unwrap();
        add_string_record(&mut node, 2, "b").unwrap();

        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.as_view().records().collect();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].data, b"a");
        assert_eq!(recs[1].data, b"b");
    }

    #[test]
    fn test_chain_iter_three_nodes() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        add_string_record(&mut n1, 1, "a").unwrap();
        add_string_record(&mut n1, 2, "b").unwrap();
        let mut n2 = n1.append_node().unwrap();
        add_string_record(&mut n2, 3, "c").unwrap();
        let mut n3 = n2.append_node().unwrap();
        add_string_record(&mut n3, 4, "d").unwrap();
        add_string_record(&mut n3, 5, "e").unwrap();

        let tree = n1.into_tree_node();
        drop(n2);
        drop(n3);

        let recs: Vec<_> = tree.as_view().records().collect();
        assert_eq!(recs.len(), 5);
        assert_eq!(recs[0].data, b"a");
        assert_eq!(recs[1].data, b"b");
        assert_eq!(recs[2].data, b"c");
        assert_eq!(recs[3].data, b"d");
        assert_eq!(recs[4].data, b"e");
    }

    #[test]
    fn test_chain_iter_empty() {
        let store = create_test_store();
        let node = create_test_node(&store, 1);
        let tree = node.into_tree_node();
        let recs: Vec<_> = tree.as_view().records().collect();
        assert_eq!(recs.len(), 0);
    }

    #[test]
    fn test_chain_iter_tree_ref() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        add_string_record(&mut n1, 1, "x").unwrap();
        let mut n2 = n1.append_node().unwrap();
        add_string_record(&mut n2, 2, "y").unwrap();

        let tree = n1.into_tree_node();
        drop(n2);

        let recs: Vec<_> = tree.as_view().records().collect();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].data, b"x");
        assert_eq!(recs[1].data, b"y");
    }

    #[test]
    fn test_chain_iter_count() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        for i in 1..=3u16 {
            add_string_record(&mut n1, i, "rec").unwrap();
        }
        let mut n2 = n1.append_node().unwrap();
        for i in 4..=6u16 {
            add_string_record(&mut n2, i, "rec").unwrap();
        }

        let tree = n1.into_tree_node();
        drop(n2);

        let count = tree.as_view().records().count();
        assert_eq!(count, 6);
    }

    #[test]
    fn test_chain_iter_cleanup() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        add_string_record(&mut n1, 1, "a").unwrap();
        let mut n2 = n1.append_node().unwrap();
        add_string_record(&mut n2, 2, "b").unwrap();
        let n3 = n2.append_node().unwrap();

        let tree = n1.into_tree_node();
        drop(n2);
        drop(n3);

        assert_eq!(store.nodes_in_use(), 3);
        let mut chain = tree.as_chain().into_cursor();
        drop(tree);
        // Consume the chain. The cursor advances to the last node.
        let mut count = 0;
        while chain.next_record().is_some() {
            count += 1;
        }
        assert_eq!(count, 2);
        // Drop the chain - releases the anchor and cascades to free all nodes.
        drop(chain);
        assert_eq!(store.nodes_in_use(), 0);
    }

    #[test]
    fn test_chain_iter_live_same_node() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        add_string_record(&mut n1, 1, "first").unwrap();

        let tree = n1.into_tree_node();
        let node = tree.as_chain();
        let mut chain = node.into_cursor();

        // Read the first record
        assert_eq!(chain.next_record().unwrap().data, b"first");
        // Caught up
        assert!(chain.next_record().is_none());

        // Add a record to the same node via NodeMut (we need the store to write directly)
        // We'll use the header to write directly since we have the tree ref
        // Actually, we need a NodeMut. Let's use a different approach:
        // The tree still holds a reference, so we can write through the store.
        // For the test, we use the fact that RecordIter picks up new records.
        let header_ptr = unsafe { store.node_header(tree.idx()) };
        let header = unsafe { header_ptr.as_ref() };
        let front_offset = header.front.load(Ordering::Relaxed) as usize;
        let marker_ptr = unsafe { NodeHeader::first_marker(header_ptr).byte_add(front_offset) };

        // Write a simple record manually
        let data = b"second";
        unsafe {
            let dest = marker_ptr.add(1).cast::<u8>();
            dest.copy_from_nonoverlapping(NonNull::from(data.as_slice()).cast(), data.len());
            // Clear padding + next marker
            let record_size = NodeHeader::record_size(data.len());
            dest.add(data.len())
                .write_bytes(0, record_size - data.len());
            marker_ptr
                .as_ref()
                .timestamp_delta_millis
                .store(0, Ordering::Relaxed);
            marker_ptr.as_ref().marker.store(
                Some(Marker {
                    id: RecordId::new(2).unwrap(),
                    length: data.len() as u16,
                }),
                Ordering::Release,
            );
            header
                .front
                .fetch_add(record_size as u32, Ordering::Release);
        }

        // Poll again. Should yield the new record.
        assert_eq!(chain.next_record().unwrap().data, b"second");
        assert!(chain.next_record().is_none());

        drop(chain);
        drop(tree);
    }

    #[test]
    fn test_chain_iter_live_new_node() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        add_string_record(&mut n1, 1, "first").unwrap();
        let tree = n1.into_tree_node();
        let node = tree.as_chain();

        let mut chain = node.into_cursor();
        assert_eq!(chain.next_record().unwrap().data, b"first");
        assert!(chain.next_record().is_none());

        // Append a new node to the chain
        // We need to manually set up the next pointer on tree's node
        let n2 = store.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let n2_idx = n2.idx();
        let n2_header = n2.header();
        n2_header.prev.store(Some(tree.idx()), Ordering::Relaxed);
        // Add implicit refs for the next pointer
        let old_refs = n2_header.refs.fetch_add(1, Ordering::Relaxed);
        assert!(old_refs > 0);
        let old_tree = n2_header.tree_refs.fetch_add(1, Ordering::Relaxed);
        assert!(old_tree > 0);

        // Write a record to n2
        let header_ptr = unsafe { store.node_header(n2_idx) };
        let header = unsafe { header_ptr.as_ref() };
        let marker_ptr = NodeHeader::first_marker(header_ptr);
        let data = b"from_new_node";
        unsafe {
            let dest = marker_ptr.add(1).cast::<u8>();
            dest.copy_from_nonoverlapping(NonNull::from(data.as_slice()).cast(), data.len());
            let record_size = NodeHeader::record_size(data.len());
            dest.add(data.len())
                .write_bytes(0, record_size - data.len());
            marker_ptr
                .as_ref()
                .timestamp_delta_millis
                .store(0, Ordering::Relaxed);
            marker_ptr.as_ref().marker.store(
                Some(Marker {
                    id: RecordId::new(2).unwrap(),
                    length: data.len() as u16,
                }),
                Ordering::Release,
            );
            header
                .front
                .fetch_add(record_size as u32, Ordering::Release);
        }

        // Link n1 -> n2
        tree.header().next.store(Some(n2_idx), Ordering::Release);

        // Poll again. Should traverse to new node.
        assert_eq!(chain.next_record().unwrap().data, b"from_new_node");
        assert!(chain.next_record().is_none());

        drop(chain);
        drop(n2);
        drop(tree);
    }

    #[test]
    fn test_chain_iter_collect_via_iterator_trait() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        add_string_record(&mut n1, 1, "alpha").unwrap();
        add_string_record(&mut n1, 2, "beta").unwrap();
        let mut n2 = n1.append_node().unwrap();
        add_string_record(&mut n2, 3, "gamma").unwrap();

        let tree = n1.into_tree_node();
        drop(n2);

        let recs: Vec<_> = tree
            .as_view()
            .records()
            .filter(|r| r.id.get() != 2)
            .collect();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].data, b"alpha");
        assert_eq!(recs[1].data, b"gamma");
    }

    #[test]
    fn test_chain_iter_checkpoint_frees_earlier_nodes() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        add_string_record(&mut n1, 1, "a").unwrap();
        let mut n2 = n1.append_node().unwrap();
        add_string_record(&mut n2, 2, "b").unwrap();
        let mut n3 = n2.append_node().unwrap();
        add_string_record(&mut n3, 3, "c").unwrap();

        let tree = n1.into_tree_node();
        drop(n2);
        drop(n3);

        assert_eq!(store.nodes_in_use(), 3);

        // Explicitly downgrade Tree -> Chain and drop the tree ref so the
        // ChainCursor is the sole anchor on the chain.
        let mut chain = tree.as_chain().into_cursor();
        drop(tree);

        // Consume all 3 records. Cursor advances to n3.
        assert_eq!(chain.next_record().unwrap().data, b"a");
        assert_eq!(chain.next_record().unwrap().data, b"b");
        assert_eq!(chain.next_record().unwrap().data, b"c");
        assert!(chain.next_record().is_none());

        // All 3 nodes still alive (anchor is on n1)
        assert_eq!(store.nodes_in_use(), 3);

        // Reborrow: transfer anchor from n1 to n3, freeing n1 and n2
        chain.checkpoint();
        assert_eq!(store.nodes_in_use(), 1); // only n3 remains

        drop(chain);
        assert_eq!(store.nodes_in_use(), 0);
    }

    #[test]
    fn test_chain_iter_checkpoint_noop_same_node() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        add_string_record(&mut n1, 1, "a").unwrap();
        let mut n2 = n1.append_node().unwrap();
        add_string_record(&mut n2, 2, "b").unwrap();

        let tree = n1.into_tree_node();
        drop(n2);

        let node = tree.as_chain();
        let mut chain = node.into_cursor();

        // Read first record only. Cursor still on n1.
        assert_eq!(chain.next_record().unwrap().data, b"a");

        assert_eq!(store.nodes_in_use(), 2);

        // Reborrow is a no-op when cursor == anchor
        chain.checkpoint();
        assert_eq!(store.nodes_in_use(), 2); // nothing freed

        drop(chain);
        drop(tree);
        assert_eq!(store.nodes_in_use(), 0);
    }

    #[test]
    fn test_chain_iter_checkpoint_live() {
        let store = create_test_store();
        let mut n1 = create_test_node(&store, 1);
        add_string_record(&mut n1, 1, "a").unwrap();
        let mut n2 = n1.append_node().unwrap();
        add_string_record(&mut n2, 2, "b").unwrap();
        let n2_idx = n2.idx();

        let tree = n1.into_tree_node();
        drop(n2);

        // Explicitly downgrade Tree -> Chain and drop the tree ref so the
        // ChainCursor is the sole anchor on the node chain.
        let mut chain = tree.as_chain().into_cursor();
        drop(tree);

        // Read both records
        assert_eq!(chain.next_record().unwrap().data, b"a");
        assert_eq!(chain.next_record().unwrap().data, b"b");
        assert!(chain.next_record().is_none());

        // Reborrow at n2
        chain.checkpoint();
        assert_eq!(store.nodes_in_use(), 1); // n1 freed

        // Append n3 to n2. Only add an implicit node ref (not tree ref)
        // because the chain is now owned solely by ChainCursor (node refs).
        let n3 = store.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let n3_idx = n3.idx();
        let n3_header = n3.header();
        n3_header.prev.store(Some(n2_idx), Ordering::Relaxed);
        let old_refs = n3_header.refs.fetch_add(1, Ordering::Relaxed);
        assert!(old_refs > 0);

        // Write a record to n3
        let header_ptr = unsafe { store.node_header(n3_idx) };
        let header = unsafe { header_ptr.as_ref() };
        let marker_ptr = NodeHeader::first_marker(header_ptr);
        let data = b"c";
        unsafe {
            let dest = marker_ptr.add(1).cast::<u8>();
            dest.copy_from_nonoverlapping(NonNull::from(data.as_slice()).cast(), data.len());
            let record_size = NodeHeader::record_size(data.len());
            dest.add(data.len())
                .write_bytes(0, record_size - data.len());
            marker_ptr
                .as_ref()
                .timestamp_delta_millis
                .store(0, Ordering::Relaxed);
            marker_ptr.as_ref().marker.store(
                Some(Marker {
                    id: RecordId::new(3).unwrap(),
                    length: data.len() as u16,
                }),
                Ordering::Release,
            );
            header
                .front
                .fetch_add(record_size as u32, Ordering::Release);
        }

        // Link n2 -> n3
        let n2_header = unsafe { store.node_header(n2_idx) };
        unsafe { n2_header.as_ref() }
            .next
            .store(Some(n3_idx), Ordering::Release);

        // Continue polling. Should pick up the new record.
        assert_eq!(chain.next_record().unwrap().data, b"c");
        assert!(chain.next_record().is_none());

        drop(chain);
        drop(n3);
        assert_eq!(store.nodes_in_use(), 0);
    }

    // --- TreeWalk tests ---

    #[test]
    fn test_tree_walk_finds_children_on_non_root_chain_nodes() {
        // A child can be linked from any node in a transaction's chain;
        // walk_tree must enumerate links across the whole chain, not
        // just the head. This builds a 2-node chain with one child on
        // each node and asserts both surface in the visit stream.
        let store = create_test_store();
        let root_xid = Xid::new(200).unwrap();
        let head_child_xid = Xid::new(201).unwrap();
        let tail_child_xid = Xid::new(202).unwrap();

        let mut head = store.new_node(root_xid, 0).unwrap();
        let head_child = head.new_linked(head_child_xid, head.level() + 1).unwrap();
        let mut tail = head.append_node().unwrap();
        let tail_child = tail.new_linked(tail_child_xid, tail.level() + 1).unwrap();

        let tree = head.into_tree_node();
        drop(tail);
        drop(head_child);
        drop(tail_child);

        let visits: Vec<_> = crate::node::walk_tree(0, tree.as_view().as_dyn(), None)
            .map(|v| (v.depth(), v.xid()))
            .collect();

        assert_eq!(
            visits.len(),
            3,
            "expected root + 2 children, got {visits:?}"
        );
        assert_eq!(visits[0], (0, root_xid));
        assert_eq!(visits[1], (1, head_child_xid));
        assert_eq!(visits[2], (1, tail_child_xid));
    }

    // --- add_record_with tests ---

    #[test]
    fn test_add_record_with_exact_size() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(1).unwrap();

        unsafe {
            node.add_record_with(id, 5, None, |buf| {
                buf.as_mut_ptr()
                    .cast::<u8>()
                    .copy_from_nonoverlapping(b"hello".as_ptr(), 5);
                5
            })
            .unwrap();
        }

        let recs: Vec<_> = node.raw_records().collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].data, b"hello");
    }

    #[test]
    fn test_add_record_with_less_than_max() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(1).unwrap();

        // Reserve 100 bytes but only write 3
        unsafe {
            node.add_record_with(id, 100, None, |buf| {
                buf[0].write(b'a');
                buf[1].write(b'b');
                buf[2].write(b'c');
                3
            })
            .unwrap();
        }

        let recs: Vec<_> = node.raw_records().collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].data, b"abc");
        assert_eq!(recs[0].length, 3);
    }

    #[test]
    fn test_add_record_with_oversized() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(1).unwrap();

        let result = unsafe { node.add_record_with(id, 1_000_000, None, |_| 0) };
        assert!(matches!(result, Err(NodeError::Oversized)));
    }

    #[test]
    #[should_panic(expected = "commit actual 11 exceeds reservation max_size 10")]
    fn test_add_record_with_overwrite_panics() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(1).unwrap();

        unsafe {
            let _ = node.add_record_with(id, 10, None, |_| 11);
        }
    }

    // --- reserve_record / commit tests ---

    #[test]
    fn reserve_commit_basic_publishes_record() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(1).unwrap();

        let mut r = node.reserve_record(id, 5).unwrap();
        r.buffer()[0].write(b'h');
        r.buffer()[1].write(b'e');
        r.buffer()[2].write(b'l');
        r.buffer()[3].write(b'l');
        r.buffer()[4].write(b'o');
        // SAFETY: 5 bytes initialised above.
        unsafe { r.commit(5, None) };

        let recs: Vec<_> = node.raw_records().collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].data, b"hello");
    }

    #[test]
    fn reserve_drop_without_commit_leaves_node_clean() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(1).unwrap();
        let space_before = node.space();

        {
            let mut r = node.reserve_record(id, 64).unwrap();
            r.buffer()[0].write(b'x');
            // r drops here without commit
        }

        // No record was published.
        let recs: Vec<_> = node.raw_records().collect();
        assert_eq!(recs.len(), 0);
        // Space is unchanged: front never advanced, self.space never decremented.
        assert_eq!(node.space(), space_before);

        // A subsequent reserve_record gets the same region back.
        let mut r2 = node.reserve_record(id, 3).unwrap();
        r2.buffer()[0].write(b'o');
        r2.buffer()[1].write(b'k');
        r2.buffer()[2].write(b'!');
        unsafe { r2.commit(3, None) };
        let recs: Vec<_> = node.raw_records().collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].data, b"ok!");
    }

    #[test]
    fn reserve_commit_partial_uses_actual_length() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(1).unwrap();

        // Reserve 100 bytes but only commit 3.
        let mut r = node.reserve_record(id, 100).unwrap();
        r.buffer()[0].write(b'a');
        r.buffer()[1].write(b'b');
        r.buffer()[2].write(b'c');
        unsafe { r.commit(3, None) };

        let recs: Vec<_> = node.raw_records().collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].data, b"abc");
        assert_eq!(recs[0].length, 3);
    }

    #[test]
    fn reserve_oversized_returns_error() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(1).unwrap();
        match node.reserve_record(id, 1_000_000) {
            Err(NodeError::Oversized) => (),
            Err(e) => panic!("unexpected error variant: {e:?}"),
            Ok(_) => panic!("expected Oversized, got Ok"),
        }
    }

    #[test]
    #[should_panic(expected = "commit actual 11 exceeds reservation max_size 10")]
    fn commit_actual_exceeds_max_size_panics() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(1).unwrap();

        let r = node.reserve_record(id, 10).unwrap();
        // SAFETY: This is the panic path; no bytes were initialized,
        // but the panic fires before commit reads them.
        unsafe { r.commit(11, None) };
    }

    #[test]
    fn reserve_commit_zero_length_record() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(1).unwrap();

        let r = node.reserve_record(id, 0).unwrap();
        unsafe { r.commit(0, None) };
        let recs: Vec<_> = node.raw_records().collect();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].length, 0);
    }

    // --- LogTime cell / timestamp-delta tests ---

    /// Reserve+commit a zero-length record with `now` and return the
    /// `timestamp_delta_millis` the commit stamped on it.
    fn commit_delta(
        store: &LocalStoreHandle,
        node: &mut NodeMut,
        id: RecordId,
        now: Option<&mut LogTime>,
    ) -> u32 {
        let header_ptr = unsafe { store.node_header(node.idx()) };
        let front_offset = unsafe { header_ptr.as_ref() }.front.load(Ordering::Relaxed) as usize;
        let marker_ptr = unsafe { NodeHeader::first_marker(header_ptr).byte_add(front_offset) };
        let r = node.reserve_record(id, 0).unwrap();
        unsafe { r.commit(0, now) };
        unsafe {
            marker_ptr
                .as_ref()
                .timestamp_delta_millis
                .load(Ordering::Relaxed)
        }
    }

    #[test]
    fn logtime_unset_fills_and_reuses() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(2).unwrap();

        let mut cell = LogTime::unset();
        let d1 = commit_delta(&store, &mut node, id, Some(&mut cell));
        assert!(!cell.is_unset(), "first commit fills the cell");

        // A second commit reuses the stored reading verbatim, so the
        // whole burst shares one timestamp.
        let filled = cell;
        let d2 = commit_delta(&store, &mut node, id, Some(&mut cell));
        assert_eq!(cell, filled, "cell is untouched on reuse");
        assert_eq!(d1, d2, "reused cell yields an identical delta");
    }

    #[test]
    fn logtime_set_is_honored() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(2).unwrap();

        // A set cell 5ms past the node anchor stamps a 5ms delta verbatim.
        let mut cell = LogTime(node.instant_nanos + 5_000_000);
        let d = commit_delta(&store, &mut node, id, Some(&mut cell));
        assert_eq!(d, 5);
    }

    #[test]
    fn logtime_clamps_low_to_zero() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(2).unwrap();

        // A cached instant older than this node (e.g. a burst that spilled
        // into a node created after it) floors at the node's own anchor.
        let mut cell = LogTime(1);
        let d = commit_delta(&store, &mut node, id, Some(&mut cell));
        assert_eq!(d, 0);
    }

    #[test]
    fn logtime_clamps_high_to_u32_max() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let id = RecordId::new(2).unwrap();

        // An over-range delta saturates instead of wrapping the u32 field.
        let mut cell = LogTime(u64::MAX);
        let d = commit_delta(&store, &mut node, id, Some(&mut cell));
        assert_eq!(d, u32::MAX);
    }

    #[test]
    fn record_types_enumerates_up_to_the_highest_id() {
        let store = LocalStore::new(32768, 4096);
        for id in [3, u16::MAX] {
            let meta = Box::new(super::super::RecordMeta::from_schema(
                crate::protocol::RecordSchema {
                    id: RecordId::new(id).unwrap(),
                    name: format!("t{id}"),
                    doc: None,
                    format: None,
                    fields: Vec::new(),
                    display: None,
                    display_segments: vec![crate::protocol::DisplaySegment::RawHex],
                    once: false,
                    unlisted: false,
                    internal: false,
                },
            ));
            // SAFETY: each slot is written once.
            unsafe { store.store_record_meta(meta) };
        }
        let ids: Vec<u16> = store.record_types().iter().map(|m| m.id().get()).collect();
        assert_eq!(ids, [3, u16::MAX]);
    }

    #[test]
    fn record_types_leaves_out_internal_types() {
        let store = LocalStore::new(32768, 4096);
        for (id, internal) in [(2, true), (3, false)] {
            let meta = Box::new(super::super::RecordMeta::from_schema(
                crate::protocol::RecordSchema {
                    id: RecordId::new(id).unwrap(),
                    name: format!("t{id}"),
                    doc: None,
                    format: None,
                    fields: Vec::new(),
                    display: None,
                    display_segments: vec![crate::protocol::DisplaySegment::RawHex],
                    once: false,
                    unlisted: false,
                    internal,
                },
            ));
            // SAFETY: each slot is written once.
            unsafe { store.store_record_meta(meta) };
        }
        let ids: Vec<u16> = store.record_types().iter().map(|m| m.id().get()).collect();
        assert_eq!(ids, [3]);
        assert!(store.record_meta(RecordId::new(2).unwrap()).is_some());
        assert!(
            store
                .record_meta(crate::format::RECORD_REGISTRY_ID)
                .unwrap()
                .is_internal()
        );
    }

    #[test]
    fn reserve_rejects_unregistered_id() {
        let store = create_test_store();
        let mut node = create_test_node(&store, 1);
        let unregistered_id = RecordId::new(1000).unwrap();
        assert!(matches!(
            node.add_record(unregistered_id, b"x"),
            Err(NodeError::NotRegistered)
        ));
        assert_eq!(node.stats(), RecordStats::default());

        let tree = node.into_tree_node();
        assert_eq!(tree.raw_records().count(), 0);
    }
}
