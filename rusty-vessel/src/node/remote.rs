// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::ptr;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, AtomicU16, Ordering};
use std::sync::mpsc;

use crate::format::{NodeHeader, NodeIdx, RecordId, RecordMarker};
use crate::node::{ChainCursor, RecordMeta, make_phantom};
use crate::protocol::{AdoptionOffer, RefKind};
use crate::util::OwnedSharedMap;

use super::{StoreBase, StoreOp, StoreTransfer};

use super::{ChainRef, Ref, RefKindMarker, TreeRef};

/// Number of slots in the record metadata array. Covers all possible
/// `RecordId` values (1..=65535), indexed by `(id.get() - 1)`.
const META_SLOTS: usize = u16::MAX as usize;

// ---------------------------------------------------------------------------
// Ref lifecycle events
// ---------------------------------------------------------------------------

/// A ref lifecycle event emitted when adoptions are released or transferred.
#[derive(Debug)]
pub enum RefEvent {
    /// The last holder of an adoption dropped. The remote side should dec the ref.
    Release(NodeIdx, RefKind),
    /// A ref was moved or derived from `from` to `to`.
    /// If `release` is true, `from` is consumed. If false, `from` is kept.
    Transfer {
        from: NodeIdx,
        to: NodeIdx,
        kind: RefKind,
        release: bool,
    },
}

/// Sender for ref lifecycle events. Passed to `RemoteStore::new`.
pub struct RefEventSender {
    tx: mpsc::Sender<RefEvent>,
}

impl RefEventSender {
    pub(crate) fn new(tx: mpsc::Sender<RefEvent>) -> Self {
        Self { tx }
    }

    fn release(&self, idx: NodeIdx, kind: RefKind) {
        let _ = self.tx.send(RefEvent::Release(idx, kind));
    }

    fn transfer(&self, from: NodeIdx, to: NodeIdx, kind: RefKind, release: bool) {
        let _ = self.tx.send(RefEvent::Transfer {
            from,
            to,
            kind,
            release,
        });
    }
}

// ---------------------------------------------------------------------------
// Adoption tracking
// ---------------------------------------------------------------------------

struct Adoption {
    idx: NodeIdx,
    kind: RefKind,
    store: Arc<RemoteStoreInner>,
}

impl Adoption {
    fn from_offer(offer: &AdoptionOffer, store: Arc<RemoteStoreInner>) -> Arc<Self> {
        assert!(offer.idx.get() < store.max_nodes);
        Arc::new(Adoption {
            idx: offer.idx,
            kind: offer.kind,
            store,
        })
    }
}

impl Drop for Adoption {
    fn drop(&mut self) {
        self.store.events.release(self.idx, self.kind);
    }
}

// ---------------------------------------------------------------------------
// RemoteSchema - the record types a client knows
// ---------------------------------------------------------------------------

/// The record types a client knows, by id, and the reader of the
/// server's registry channel that keeps them current. Lookups take no
/// lock; reading the channel takes the reader's.
struct RemoteSchema {
    /// One slot per record id, at `id - 1`: the type's metadata, or a
    /// phantom for an id met in a record and not registered when the
    /// channel was read then. Each set slot holds a box freed on drop.
    slots: Box<[AtomicPtr<RecordMeta>]>,
    /// Highest record id with real metadata in `slots`; `record_types`
    /// scans no further. Phantoms do not raise it.
    high: AtomicU16,
    /// The registry channel's reader, from `open` to `close`. Held in
    /// the store, not on `RemoteStore`, so a node reference resolving a
    /// record type drains it; its own node reference holds the store.
    reader: Mutex<Option<ChainCursor<RemoteHandle>>>,
    /// Where `reader` reads next, as the last drain left it, for telling
    /// without its lock that nothing was registered since: the next
    /// record's marker, null at the end of its node, and the node's
    /// header, null while there is no reader. Both point into the
    /// mapping of the store holding the schema.
    next_marker: AtomicPtr<RecordMarker>,
    node: AtomicPtr<NodeHeader>,
}

impl RemoteSchema {
    /// A schema knowing only the registry channel's own record type,
    /// with no reader yet.
    fn new() -> Self {
        let slots: Box<[AtomicPtr<RecordMeta>]> = (0..META_SLOTS)
            .map(|_| AtomicPtr::new(std::ptr::null_mut()))
            .collect();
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
        slots[0].store(Box::into_raw(registry_meta), Ordering::Release);
        Self {
            slots,
            high: AtomicU16::new(crate::format::RECORD_REGISTRY_ID.get()),
            reader: Mutex::new(None),
            next_marker: AtomicPtr::new(ptr::null_mut()),
            node: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// Read the registry channel through `reader` from here on.
    fn open(&self, reader: ChainCursor<RemoteHandle>) {
        *self.reader.lock().unwrap() = Some(reader);
    }

    /// Stop reading the registry channel, letting go of the reader and
    /// its hold on the store.
    fn close(&self) {
        let mut reader = self.reader.lock().unwrap();
        *reader = None;
        self.node.store(ptr::null_mut(), Ordering::Release);
    }

    /// Look up record metadata by `RecordId`. Lock-free.
    #[inline]
    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        let ptr = self.slots[(id.get() - 1) as usize].load(Ordering::Acquire);
        if ptr.is_null() {
            None
        } else {
            // SAFETY: Non-null pointers were placed via Box::into_raw and are
            // never modified or freed while the schema is alive.
            Some(unsafe { &*ptr })
        }
    }

    /// Store `meta` in its id's slot, unless the slot is set: a phantom
    /// there stays, "once unknown, forever unknown". Uses
    /// `compare_exchange`, as [`Self::install_phantom`] does, so a phantom
    /// installed after the caller found the slot empty wins. Whether
    /// `meta` was stored.
    fn store_record_meta(&self, meta: Box<RecordMeta>) -> bool {
        let id = meta.id();
        let ptr = Box::into_raw(meta);
        match self.slots[(id.get() - 1) as usize].compare_exchange(
            std::ptr::null_mut(),
            ptr,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                self.high.fetch_max(id.get(), Ordering::Release);
                true
            }
            Err(existing) => {
                // SAFETY: `ptr` was never published; we are the sole owner.
                drop(unsafe { Box::from_raw(ptr) });
                // SAFETY: as for `record_meta`.
                debug_assert!(
                    unsafe { &*existing }.is_phantom(),
                    "duplicate registration for record id {id}"
                );
                false
            }
        }
    }

    /// Resolve metadata for `id`, installing a phantom meta if real
    /// metadata cannot be obtained even after a registry-channel drain.
    /// Drives the iterator-facing `StoreOp::resolve_meta` impls.
    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        if let Some(meta) = self.record_meta(id) {
            return meta;
        }
        self.drain();
        if let Some(meta) = self.record_meta(id) {
            return meta;
        }
        self.install_phantom(id)
    }

    /// Install a phantom meta at slot `id` if not already populated. Uses
    /// `compare_exchange` so concurrent installers on the same id agree on
    /// a single winning pointer; the loser drops its box and returns the
    /// winner's pointer.
    fn install_phantom(&self, id: RecordId) -> &RecordMeta {
        let idx = (id.get() - 1) as usize;
        let phantom = Box::into_raw(Box::new(make_phantom(id)));
        match self.slots[idx].compare_exchange(
            std::ptr::null_mut(),
            phantom,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                // SAFETY: we just stored `phantom`, no other thread can free it
                // until the schema is dropped (see `Drop for RemoteSchema`).
                unsafe { &*phantom }
            }
            Err(existing) => {
                // SAFETY: phantom was never published; we are the sole owner.
                drop(unsafe { Box::from_raw(phantom) });
                // SAFETY: `existing` was loaded by `compare_exchange` from a
                // slot that is only ever populated with `Box::into_raw` pointers
                // that live for the schema's lifetime.
                unsafe { &*existing }
            }
        }
    }

    /// Every registered record type. Library plumbing is left out; see
    /// [`RecordMeta::is_internal`].
    fn record_types(&self) -> Vec<&RecordMeta> {
        let high = self.high.load(Ordering::Acquire) as usize;
        let mut result = Vec::new();
        for slot in &self.slots[..high] {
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

    /// The internal record type named `name`, compared ASCII
    /// case-insensitively.
    fn internal_record_type(&self, name: &str) -> Option<&RecordMeta> {
        let high = self.high.load(Ordering::Acquire) as usize;
        self.slots[..high].iter().find_map(|slot| {
            let ptr = slot.load(Ordering::Acquire);
            if ptr.is_null() {
                return None;
            }
            let meta = unsafe { &*ptr };
            (meta.is_internal() && meta.name().eq_ignore_ascii_case(name)).then_some(meta)
        })
    }

    /// The highest record id with metadata, a phantom's aside.
    fn highest_record_id(&self) -> u16 {
        self.high.load(Ordering::Acquire)
    }

    /// Drain the registry channel and populate the slots. Returns the
    /// number of new entries added.
    ///
    /// If the slot for an incoming registration is occupied by a phantom
    /// (installed by a `resolve_meta` miss for the same id, before the
    /// drain or while it runs), the registration is **skipped**: "once
    /// unknown, forever unknown" for this schema's lifetime.
    fn drain(&self) -> usize {
        if self.is_drained() {
            return 0;
        }
        let mut guard = self.reader.lock().unwrap();
        let Some(reader) = guard.as_mut() else {
            return 0;
        };
        let mut count = 0;
        while let Some(raw) = reader.next_raw() {
            let schema: crate::protocol::RecordSchema =
                bincode::serde::decode_from_slice(raw.data, bincode::config::standard())
                    .expect("valid record schema encoding")
                    .0;
            if self.store_record_meta(Box::new(RecordMeta::from_schema(schema))) {
                count += 1;
            }
        }
        let (marker, node) = reader.position();
        self.next_marker.store(
            marker.map_or(ptr::null_mut(), NonNull::as_ptr),
            Ordering::Release,
        );
        self.node.store(node.as_ptr(), Ordering::Release);
        count
    }

    /// Whether the registry channel holds nothing past where the last
    /// drain left the reader: no record after it in its node, and no
    /// node after that. Takes no lock. A position a drain has moved on
    /// from since has its marker set or its node linked, and answers
    /// `false`.
    fn is_drained(&self) -> bool {
        let node = self.node.load(Ordering::Acquire);
        if node.is_null() {
            return false;
        }
        let marker = self.next_marker.load(Ordering::Acquire);
        // SAFETY: both point into the store's mapping, mapped for as
        // long as the store holding the schema lives.
        unsafe {
            (marker.is_null() || (*marker).marker.load(Ordering::Acquire).is_none())
                && (*node).next.load(Ordering::Acquire).is_none()
        }
    }
}

impl Drop for RemoteSchema {
    fn drop(&mut self) {
        for slot in self.slots.iter() {
            let ptr = slot.load(Ordering::Relaxed);
            if !ptr.is_null() {
                unsafe { drop(Box::from_raw(ptr)) };
            }
        }
    }
}

// ---------------------------------------------------------------------------
// RemoteStoreInner - shared geometry (immutable after creation)
// ---------------------------------------------------------------------------

struct RemoteStoreInner {
    /// The server's segment, which every node lives in. Unmapped when
    /// the last store handle or node reference is dropped.
    map: OwnedSharedMap,
    node_size: usize,
    max_nodes: u32,
    events: RefEventSender,
    schema: RemoteSchema,
}

unsafe impl Send for RemoteStoreInner {}
unsafe impl Sync for RemoteStoreInner {}

impl RemoteStoreInner {
    #[inline]
    fn header(&self, idx: NodeIdx) -> NonNull<NodeHeader> {
        assert!(idx.get() < self.max_nodes);
        unsafe {
            NonNull::new_unchecked(
                self.map
                    .addr
                    .cast::<u8>()
                    .as_ptr()
                    .add((idx.get() as usize - 1) * self.node_size)
                    as *mut NodeHeader,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// RemoteHandle - the StoreOp type (newtype around Arc<Adoption>)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct RemoteHandle(Arc<Adoption>);

impl RemoteHandle {
    #[inline]
    fn store(&self) -> &RemoteStoreInner {
        &self.0.store
    }
}

// ---------------------------------------------------------------------------
// RemoteStore - public factory for adopting refs
// ---------------------------------------------------------------------------

pub struct RemoteStore {
    store: Arc<RemoteStoreInner>,
}

impl Drop for RemoteStore {
    fn drop(&mut self) {
        // The schema's reader of the registry channel holds the inner
        // store by its node reference; closing the schema leaves the
        // inner store to the node references.
        self.store.schema.close();
    }
}

impl RemoteStore {
    /// Create a remote store over `map`, which the store takes ownership
    /// of. The mapping is unmapped when the last store handle or node
    /// reference is dropped.
    ///
    /// # Safety
    /// `map` must map the server's segment, and the server must have
    /// incremented the appropriate refcount for the registry channel's
    /// head node (the `AdoptionOffer` from the `WelcomePackage`).
    pub(crate) unsafe fn new(
        map: OwnedSharedMap,
        node_size: usize,
        events: RefEventSender,
        registry_offer: AdoptionOffer,
    ) -> Self {
        assert!(node_size >= NodeHeader::minimum_size());
        let capacity = map.length / node_size;
        assert!(capacity > 0);

        let store = Arc::new(RemoteStoreInner {
            map,
            node_size,
            max_nodes: capacity as u32,
            events,
            schema: RemoteSchema::new(),
        });

        // Adopt the registry channel's head and read the channel from it.
        let handle = RemoteHandle(Adoption::from_offer(&registry_offer, store.clone()));
        let registry_node = unsafe { ChainRef::new_unchecked(registry_offer.idx, handle) };
        store.schema.open(registry_node.into_cursor());

        Self { store }
    }

    /// Consume any new records from the registry channel and take their
    /// record types into the schema. Returns the number of new entries
    /// added. Equivalent
    /// to the auto-recovery driven by `ChainCursor::next_record` on a meta
    /// cache miss; available here for callers that want to drain
    /// preemptively.
    pub fn refresh_schema(&self) -> usize {
        self.store.schema.drain()
    }

    /// The highest record id with metadata, a phantom's aside.
    pub(crate) fn highest_record_id(&self) -> u16 {
        self.store.schema.highest_record_id()
    }

    /// Return all registered record type metadata.
    pub fn record_types(&self) -> Vec<&RecordMeta> {
        self.store.schema.record_types()
    }

    /// Return the internal record type named `name`, compared ASCII
    /// case-insensitively. [`Self::record_types`] leaves these out.
    pub(crate) fn internal_record_type(&self, name: &str) -> Option<&RecordMeta> {
        self.store.schema.internal_record_type(name)
    }

    /// Adopt a node reference from an `AdoptionOffer`.
    ///
    /// # Safety
    /// The server must have incremented the node refcount for this offer.
    pub unsafe fn adopt_node(&self, offer: AdoptionOffer) -> ChainRef<RemoteHandle> {
        assert_eq!(offer.kind, RefKind::Chain);
        let handle = RemoteHandle(Adoption::from_offer(&offer, self.store.clone()));
        unsafe { ChainRef::new_unchecked(offer.idx, handle) }
    }

    /// Adopt a tree reference from an `AdoptionOffer`.
    ///
    /// # Safety
    /// The server must have incremented the tree refcount for this offer.
    pub unsafe fn adopt_tree(&self, offer: AdoptionOffer) -> TreeRef<RemoteHandle> {
        assert_eq!(offer.kind, RefKind::Tree);
        let handle = RemoteHandle(Adoption::from_offer(&offer, self.store.clone()));
        unsafe { TreeRef::new_unchecked(offer.idx, handle) }
    }

    /// Kind-generic adoption. Dispatches on the compile-time marker `K`
    /// instead of the runtime `offer.kind`, letting callers in generic
    /// contexts (e.g. `Connection::upgrade_view`) build a ref of the right
    /// kind without a match on `RefKind`.
    ///
    /// # Safety
    /// The server must have incremented the `K::KIND` refcount for this offer.
    pub unsafe fn adopt<K: RefKindMarker>(&self, offer: AdoptionOffer) -> Ref<RemoteHandle, K> {
        assert_eq!(offer.kind, K::KIND);
        let handle = RemoteHandle(Adoption::from_offer(&offer, self.store.clone()));
        unsafe { Ref::new_unchecked(offer.idx, handle) }
    }
}

// ---------------------------------------------------------------------------
// StoreOp for RemoteHandle
// ---------------------------------------------------------------------------

unsafe impl StoreBase for RemoteHandle {
    fn node_size(&self) -> usize {
        self.store().node_size
    }

    unsafe fn node_header(&self, idx: NodeIdx) -> NonNull<NodeHeader> {
        self.store().header(idx)
    }

    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        self.store().schema.record_meta(id)
    }

    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        self.store().schema.resolve_meta(id)
    }
}

unsafe impl StoreOp for RemoteHandle {
    // No-ops: adoption Arc refcounting handles everything
    unsafe fn inc_chain(&self, _idx: NodeIdx) {}
    unsafe fn dec_chain(&self, _idx: NodeIdx) {}
    unsafe fn inc_tree(&self, _idx: NodeIdx) {}
    unsafe fn dec_tree(&self, _idx: NodeIdx) {}
}

unsafe impl StoreTransfer for RemoteHandle {
    unsafe fn transfer_chain(&mut self, from: NodeIdx, to: NodeIdx) {
        let store = self.0.store.clone();
        let kind = self.0.kind;
        let new_adoption = Arc::new(Adoption {
            idx: to,
            kind,
            store: store.clone(),
        });
        let old = std::mem::replace(&mut self.0, new_adoption);

        match Arc::try_unwrap(old) {
            Ok(inner) => {
                // Sole holder - transfer: local store inc_<kind>(to) + dec_<kind>(from)
                std::mem::forget(inner); // don't fire Drop's on_release
                store.events.transfer(from, to, kind, true);
            }
            Err(_arc) => {
                // Others still hold refs - derive a new ref on `to` from `from`.
                // _arc drops here, decrementing old adoption (others will
                // eventually release it, firing on_release(from)).
                store.events.transfer(from, to, kind, false);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// StoreBase for RemoteStore - read-only access for chain iteration over
// views whose lifetime is pinned by an outer adoption ref. The bare
// store doesn't participate in refcount manipulation, so it implements
// StoreBase only; the `Rc<RemoteStore> -> Rc<dyn StoreView>` coercion
// uses the StoreView impl that the blanket gives us from StoreBase.
// `Rc<RemoteStore>` and `&RemoteStore` reach StoreBase methods through
// autoderef.
// ---------------------------------------------------------------------------

/// `Rc<RemoteStore>: StoreOp` with no-op refcount methods. Live-side
/// `Ref`s adopt refcounts through an outer `RemoteHandle`/adoption,
/// not through the bare store.
unsafe impl StoreOp for Rc<RemoteStore> {
    unsafe fn inc_chain(&self, _idx: NodeIdx) {}
    unsafe fn dec_chain(&self, _idx: NodeIdx) {}
    unsafe fn inc_tree(&self, _idx: NodeIdx) {}
    unsafe fn dec_tree(&self, _idx: NodeIdx) {}
}

unsafe impl StoreBase for RemoteStore {
    #[inline]
    fn node_size(&self) -> usize {
        self.store.node_size
    }
    #[inline]
    unsafe fn node_header(&self, idx: NodeIdx) -> NonNull<NodeHeader> {
        self.store.header(idx)
    }
    #[inline]
    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        self.store.schema.record_meta(id)
    }
    #[inline]
    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        self.store.schema.resolve_meta(id)
    }
}

// ---------------------------------------------------------------------------
// Type aliases
// ---------------------------------------------------------------------------

pub type RemoteChainRef = ChainRef<RemoteHandle>;
pub type RemoteTreeRef = TreeRef<RemoteHandle>;

/// A local store over a zeroed temporary file, and a remote store over
/// a read-only mapping of the same file, built from the registry
/// channel offer a server would send. The receiver gets the remote
/// store's ref events.
#[cfg(test)]
pub(crate) fn test_stores(
    block_size: usize,
    node_size: usize,
) -> (
    crate::node::local::LocalStoreHandle,
    RemoteStore,
    mpsc::Receiver<RefEvent>,
) {
    use crate::format::Xid;
    use crate::node::local::LocalStore;
    use crate::util::OwnedSharedMapMode;

    let file = tempfile::tempfile().unwrap();
    file.set_len(block_size as u64).unwrap();
    let server = LocalStore::new_mapped(
        OwnedSharedMap::new(&file, 0, block_size, OwnedSharedMapMode::ReadWrite).unwrap(),
        node_size,
        usize::MAX,
    );
    let registry_node = server.new_node(Xid::new(u64::MAX).unwrap(), 0).unwrap();
    let registry_idx = registry_node.idx();
    unsafe { server.inc_chain(registry_idx) };
    let registry_offer = AdoptionOffer {
        xid: registry_node.xid(),
        idx: registry_idx,
        kind: RefKind::Chain,
    };
    let (tx, rx) = mpsc::channel();
    let client = unsafe {
        RemoteStore::new(
            OwnedSharedMap::new(&file, 0, block_size, OwnedSharedMapMode::Read).unwrap(),
            server.node_size_bytes(),
            RefEventSender::new(tx),
            registry_offer,
        )
    };
    (server, client, rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::Xid;
    use crate::node::local::LocalStoreHandle;
    use std::sync::Mutex;

    struct TestEvents {
        releases: Mutex<Vec<(NodeIdx, RefKind)>>,
        transfers: Mutex<Vec<(NodeIdx, NodeIdx, RefKind)>>,
        acquires: Mutex<Vec<(NodeIdx, RefKind)>>,
    }

    impl TestEvents {
        fn new() -> Self {
            Self {
                releases: Mutex::new(Vec::new()),
                transfers: Mutex::new(Vec::new()),
                acquires: Mutex::new(Vec::new()),
            }
        }

        fn process(&self, rx: &mpsc::Receiver<RefEvent>) {
            while let Ok(event) = rx.try_recv() {
                match event {
                    RefEvent::Release(idx, kind) => {
                        self.releases.lock().unwrap().push((idx, kind));
                    }
                    RefEvent::Transfer {
                        from,
                        to,
                        kind,
                        release,
                    } => {
                        self.transfers.lock().unwrap().push((from, to, kind));
                        if !release {
                            self.acquires.lock().unwrap().push((to, kind));
                        }
                    }
                }
            }
        }
    }

    fn setup() -> (
        LocalStoreHandle,
        RemoteStore,
        TestEvents,
        mpsc::Receiver<RefEvent>,
    ) {
        let (server, client, rx) = test_stores(32768, 4096);
        (server, client, TestEvents::new(), rx)
    }

    /// Metadata for an id whose slot holds a phantom leaves the phantom
    /// in place: once unknown, forever unknown.
    #[test]
    fn metadata_leaves_a_phantom_in_place() {
        let schema = RemoteSchema::new();
        let id = RecordId::new(7).unwrap();
        let phantom: *const RecordMeta = schema.install_phantom(id);
        let meta = RecordMeta::from_schema(crate::protocol::RecordSchema {
            id,
            name: "late".to_string(),
            doc: None,
            format: None,
            fields: Vec::new(),
            display: None,
            display_segments: Vec::new(),
            once: false,
            unlisted: false,
            internal: false,
        });
        assert!(!schema.store_record_meta(Box::new(meta)));
        assert!(std::ptr::eq(schema.record_meta(id).unwrap(), phantom));
        assert_eq!(
            schema.highest_record_id(),
            crate::format::RECORD_REGISTRY_ID.get()
        );
    }

    /// The inner store, which owns the mapping, goes with the last of
    /// the store and the node references taken from it.
    #[test]
    fn inner_store_goes_with_its_last_holder() {
        let (server, client, _events, _rx) = setup();
        let inner = Arc::downgrade(&client.store);
        let node = server.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let idx = node.idx();
        unsafe { server.inc_chain(idx) };
        let adopted = unsafe {
            client.adopt_node(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx,
                kind: RefKind::Chain,
            })
        };

        drop(client);
        assert!(inner.upgrade().is_some());
        assert_eq!(adopted.xid(), Xid::new(1).unwrap());

        drop(adopted);
        assert!(inner.upgrade().is_none());
    }

    #[test]
    fn test_adopt_node_release() {
        let (server, client, events, rx) = setup();
        let node = server.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let idx = node.idx();

        unsafe { server.inc_chain(idx) };
        let adopted = unsafe {
            client.adopt_node(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx,
                kind: RefKind::Chain,
            })
        };

        drop(adopted);
        events.process(&rx);
        let releases = events.releases.lock().unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0], (idx, RefKind::Chain));
    }

    #[test]
    fn test_adopt_tree_release() {
        let (server, client, events, rx) = setup();
        let node = server.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let idx = node.idx();

        unsafe { server.inc_tree(idx) };
        let adopted = unsafe {
            client.adopt_tree(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx,
                kind: RefKind::Tree,
            })
        };

        drop(adopted);
        events.process(&rx);
        let releases = events.releases.lock().unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0], (idx, RefKind::Tree));
    }

    #[test]
    fn test_adopt_clone_single_release() {
        let (server, client, events, rx) = setup();
        let node = server.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let idx = node.idx();

        unsafe { server.inc_chain(idx) };
        let adopted = unsafe {
            client.adopt_node(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx,
                kind: RefKind::Chain,
            })
        };
        let cloned = adopted.clone();

        drop(adopted);
        events.process(&rx);
        assert!(events.releases.lock().unwrap().is_empty(), "no event yet");

        drop(cloned);
        events.process(&rx);
        let releases = events.releases.lock().unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0], (idx, RefKind::Chain));
    }

    #[test]
    fn test_multiple_adopts_same_idx() {
        let (server, client, events, rx) = setup();
        let node = server.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let idx = node.idx();

        // Each adopt creates a separate adoption Arc - each fires independently
        unsafe { server.inc_chain(idx) };
        unsafe { server.inc_chain(idx) };
        let a1 = unsafe {
            client.adopt_node(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx,
                kind: RefKind::Chain,
            })
        };
        let a2 = unsafe {
            client.adopt_node(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx,
                kind: RefKind::Chain,
            })
        };

        drop(a1);
        events.process(&rx);
        let releases = events.releases.lock().unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0], (idx, RefKind::Chain));
        drop(releases);

        drop(a2);
        events.process(&rx);
        let releases = events.releases.lock().unwrap();
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[1], (idx, RefKind::Chain));
    }

    #[test]
    fn test_traversal_no_event() {
        let (server, client, events, rx) = setup();
        let mut n1 = server.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let n2 = n1.append_node().unwrap();
        let n1_idx = n1.idx();
        let n2_idx = n2.idx();

        let _tree1 = n1.into_tree_node();
        drop(n2);

        unsafe { server.inc_chain(n1_idx) };
        let adopted = unsafe {
            client.adopt_node(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx: n1_idx,
                kind: RefKind::Chain,
            })
        };

        let traversed = adopted.next_node().expect("should have next");
        assert_eq!(traversed.idx(), n2_idx);

        // Drop traversed - should NOT trigger event (shared adoption)
        drop(traversed);
        events.process(&rx);
        assert!(events.releases.lock().unwrap().is_empty());

        // Drop adopted - triggers event for n1
        drop(adopted);
        events.process(&rx);
        let releases = events.releases.lock().unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0], (n1_idx, RefKind::Chain));
    }

    #[test]
    fn test_adopt_tree_traverse_linked() {
        let (server, client, events, rx) = setup();
        let mut parent = server.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let child = parent
            .new_linked(Xid::new(2).unwrap(), parent.level() + 1)
            .unwrap();
        let parent_idx = parent.idx();

        let _parent_tree = parent.into_tree_node();
        drop(child);

        unsafe { server.inc_tree(parent_idx) };
        let adopted = unsafe {
            client.adopt_tree(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx: parent_idx,
                kind: RefKind::Tree,
            })
        };

        let linked = adopted.link(0).expect("should have child");

        // Drop child - should NOT trigger event
        drop(linked);
        events.process(&rx);
        assert!(events.releases.lock().unwrap().is_empty());

        // Drop adopted - triggers event
        drop(adopted);
        events.process(&rx);
        let releases = events.releases.lock().unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0], (parent_idx, RefKind::Tree));
    }

    #[test]
    fn test_as_chain_no_extra_event() {
        let (server, client, events, rx) = setup();
        let node = server.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let idx = node.idx();

        unsafe { server.inc_chain(idx) };
        unsafe { server.inc_tree(idx) };
        let adopted_node = unsafe {
            client.adopt_node(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx,
                kind: RefKind::Chain,
            })
        };
        let adopted_tree = unsafe {
            client.adopt_tree(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx,
                kind: RefKind::Tree,
            })
        };

        // as_chain() clones the store (bumps adoption Arc)
        let as_chain = adopted_tree.as_chain();

        // Drop the tree-derived node ref - no event (still shared adoption)
        drop(as_chain);
        events.process(&rx);
        assert!(events.releases.lock().unwrap().is_empty());

        // Drop tree - triggers tree event
        drop(adopted_tree);
        events.process(&rx);
        assert_eq!(events.releases.lock().unwrap().len(), 1);

        // Drop adopted node - triggers node event
        drop(adopted_node);
        events.process(&rx);
        let releases = events.releases.lock().unwrap();
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0], (idx, RefKind::Tree));
        assert_eq!(releases[1], (idx, RefKind::Chain));
    }

    #[test]
    fn test_tree_adoption_outlives_chain_cursor() {
        let (server, client, events, rx) = setup();
        let mut n1 = server.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let _n2 = n1.append_node().unwrap();
        let n1_idx = n1.idx();

        let _tree1 = n1.into_tree_node();
        drop(_n2);

        unsafe { server.inc_tree(n1_idx) };
        let adopted = unsafe {
            client.adopt_tree(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx: n1_idx,
                kind: RefKind::Tree,
            })
        };
        // Build a ChainCursor that clones the adoption handle. Both
        // `adopted` and the cursor's internal handle keep the
        // adoption Arc alive.
        let chain = adopted.as_chain().into_cursor();

        // No events yet - adoption still alive via both handles
        events.process(&rx);
        assert!(events.releases.lock().unwrap().is_empty());

        // Drop chain - its handle clone goes away, but `adopted` still
        // holds the adoption Arc, so no release event fires yet.
        drop(chain);
        events.process(&rx);
        assert!(events.releases.lock().unwrap().is_empty());

        // Drop the tree ref - last adoption Arc drops, fires release
        // with the original Tree kind.
        drop(adopted);
        events.process(&rx);
        let releases = events.releases.lock().unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0], (n1_idx, RefKind::Tree));
    }

    #[test]
    fn test_checkpoint_sole_holder_transfers() {
        let (server, client, events, rx) = setup();
        let mut n1 = server.new_node(Xid::new(1).unwrap(), 0).unwrap();
        let n2 = n1.append_node().unwrap();
        let n1_idx = n1.idx();
        let n2_idx = n2.idx();

        let _tree1 = n1.into_tree_node();
        drop(n2);

        unsafe { server.inc_chain(n1_idx) };
        let adopted = unsafe {
            client.adopt_node(AdoptionOffer {
                xid: Xid::new(1).unwrap(),
                idx: n1_idx,
                kind: RefKind::Chain,
            })
        };
        let mut chain = adopted.into_cursor();

        // Consume records to advance cursor
        while chain.next_record().is_some() {}

        chain.checkpoint();

        // If cursor advanced to n2, we should see a transfer
        events.process(&rx);
        let transfers = events.transfers.lock().unwrap();
        if !transfers.is_empty() {
            assert_eq!(transfers[0], (n1_idx, n2_idx, RefKind::Chain));
        }

        drop(transfers);
        drop(chain);
    }
}
