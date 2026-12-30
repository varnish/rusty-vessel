// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Query API: open-query handle, batch types, and the multi-reader poller.
//!
//! [`QueryHandle`] is the public handle to an open query, returned by
//! `Connection::open_query`. Two paths consume it:
//!
//! - [`QueryHandle::recv`] blocks for one batch directly. Use for
//!   single-query, single-consumer flows.
//! - [`QueryPoller::register_query`] places the handle under readiness
//!   multiplexing for multi-query loops.
//!
//! Either way, each batch arrives as a [`QueryMatchSet`] that yields
//! one or more [`Match`] handles identifying the matching transaction
//! and (for context queries) its surrounding tree.
//!
//! [`QueryPoller`] multiplexes a set of `QueryHandle`s. Each call to
//! [`QueryPoller::poll`] does a single wait on the poller (with optional
//! timeout) and returns the [`QueryId`]s whose readers are now
//! readable. Channel subscriptions are explicitly out of scope:
//! channels lack fd readiness and are drained by separate machinery
//! in the session layer.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use polling::{Event as PollEvent, Events, PollMode, Poller};

use crate::client::connection::read_disconnect_slot;
use crate::client::error::{ClientError, Result};
use crate::client::io::MessageStream;
use crate::format::{ConnectionSlot, NodeIdx, Xid};
use crate::node::remote::RemoteStore;
use crate::node::{Chain, NodeView, RecordIter, StoreView, Tree, VisitItem, walk_tree};
use crate::protocol::QueryMatch as ProtocolMatch;
use crate::protocol::{self, RefKind};
use crate::query::QueryExpr;

// ---------------------------------------------------------------------------
// Match - owned match handle
// ---------------------------------------------------------------------------

/// A single matched transaction. Owned (no lifetime parameter) so it
/// can be yielded one-at-a-time from a session's event stream and
/// outlive the `QueryMatchSet` it came from.
///
/// Carries an `Rc`-cloned handle to its backing store; for live-source
/// matches it also holds an `AckGuard` keepalive that delays the
/// server ack until every Match in the batch drops. Offline-source
/// matches (e.g., an import session reading frames from a file) have
/// no ack to fire and rely on the store Rc alone to keep the backing
/// data alive for the match's lifetime.
#[derive(Clone)]
pub struct Match {
    store: Rc<dyn StoreView>,
    xid: Xid,
    matched_idx: NodeIdx,
    context_root_idx: Option<NodeIdx>,
    /// Live-source keepalive: delays the server ack until this match
    /// and all its siblings drop. `None` on offline-source matches.
    _ack: Option<Rc<AckGuard>>,
}

impl Match {
    fn new(
        store: Rc<dyn StoreView>,
        ack: Rc<AckGuard>,
        xid: Xid,
        matched_idx: NodeIdx,
        context_root_idx: Option<NodeIdx>,
    ) -> Self {
        Self {
            store,
            xid,
            matched_idx,
            context_root_idx,
            _ack: Some(ack),
        }
    }

    /// Build an offline-source match. Used by source impls (e.g., an
    /// import session reading frames from a file) where there is no
    /// server-side ack to fire; the `store` Rc alone keeps the backing
    /// frame data alive for the match's lifetime.
    pub(crate) fn new_owned(
        store: Rc<dyn StoreView>,
        xid: Xid,
        matched_idx: NodeIdx,
        context_root_idx: Option<NodeIdx>,
    ) -> Self {
        Self {
            store,
            xid,
            matched_idx,
            context_root_idx,
            _ack: None,
        }
    }

    /// Xid of the transaction that satisfied the predicate.
    pub fn xid(&self) -> Xid {
        self.xid
    }

    /// Idx of the transaction that satisfied the predicate.
    pub fn idx(&self) -> NodeIdx {
        self.matched_idx
    }

    /// Hierarchical level of the transaction that satisfied the predicate.
    pub fn level(&self) -> u8 {
        self.as_view().level()
    }

    /// Whether this match carries a surrounding tree.
    pub fn has_context(&self) -> bool {
        self.context_root_idx.is_some()
    }

    /// Project the matched transaction as a [`NodeView`].
    pub fn as_view(&self) -> NodeView<'_, dyn StoreView, Chain> {
        // SAFETY: the keepalive guarantees the store outlives this
        // borrow; matched_idx points at a live node within it.
        unsafe { NodeView::new(&*self.store, self.matched_idx) }
    }

    /// Tree root for context. `Some` only for matches from queries
    /// opened with `with_context: true`; otherwise `None`.
    pub fn context(&self) -> Option<NodeView<'_, dyn StoreView, Tree>> {
        let idx = self.context_root_idx?;
        // SAFETY: as above; context_root_idx points at a live tree
        // root within the same store.
        Some(unsafe { NodeView::new(&*self.store, idx) })
    }

    /// Iterate the records of the matched transaction.
    pub fn records(&self) -> RecordIter<'_, dyn StoreView, Chain> {
        self.as_view().records()
    }

    /// Walk this match's renderable visits. For queries without context, yields
    /// exactly one [`VisitItem`] with `matched = true`. For context matches,
    /// yields a pre-order walk of the context tree with
    /// `matched = true` only on the visit whose xid is the focal one.
    pub fn visits(&self) -> MatchVisits<'_> {
        if let Some(root) = self.context() {
            MatchVisits::Tree(walk_tree(0, root, Some(self.xid())))
        } else {
            let level = self.store.node_level(self.matched_idx);
            let visit = VisitItem::new(&*self.store, self.matched_idx, 0, level, self.xid(), true);
            MatchVisits::Single(Some(visit))
        }
    }
}

/// Iterator returned by [`Match::visits`].
pub enum MatchVisits<'a> {
    Single(Option<VisitItem<'a>>),
    Tree(crate::node::TreeWalk<'a>),
}

impl<'a> Iterator for MatchVisits<'a> {
    type Item = VisitItem<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(slot) => slot.take(),
            Self::Tree(it) => it.next(),
        }
    }
}

// ---------------------------------------------------------------------------
// QueryReader - private per-query transport state
// ---------------------------------------------------------------------------

/// A decoded query-socket frame, before batch assembly.
enum RecvFrame {
    /// A batch's entries plus the dropped count.
    Batch(Vec<ProtocolMatch>, u64),
    /// The end-of-past marker, carrying the timestamp of the oldest
    /// replayed transaction.
    EndOfPast(Option<SystemTime>),
}

/// Per-query transport state. Owns the dedicated query socket and the
/// `Rc` to the remote store needed to resolve refs in delivered batches.
///
/// `QueryReader` is the implementation detail behind [`QueryHandle`];
/// outside callers never name it. The handle holds the reader inside
/// an `Rc<RefCell<>>` so [`QueryMatchSet`]s the reader produces can
/// share ownership and ack on drop without blocking the next dispatch.
struct QueryReader {
    stream: MessageStream,
    store: Rc<RemoteStore>,
    settings: protocol::QuerySettings,
    status_slot: NonNull<ConnectionSlot>,
    connection_id: u64,
    server_status: NonNull<ConnectionSlot>,
}

impl QueryReader {
    fn new(
        fd: OwnedFd,
        store: Rc<RemoteStore>,
        settings: protocol::QuerySettings,
        status_slot: NonNull<ConnectionSlot>,
        connection_id: u64,
        server_status: NonNull<ConnectionSlot>,
    ) -> std::io::Result<Self> {
        let socket = UnixStream::from(fd);
        let mut stream =
            MessageStream::with_max_message_size(socket, protocol::MAX_SERVER_MESSAGE_SIZE)?;
        // Tell the server the fd has landed; it holds a reference to our
        // end of the socket until it hears this.
        stream
            .send_message(&protocol::QueryClientFrame::Hello)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(QueryReader {
            stream,
            store,
            settings,
            status_slot,
            connection_id,
            server_status,
        })
    }

    /// Replace an IO error with a [`ClientError::Disconnected`] carrying the reason the server recorded in shared memory; other errors pass through unchanged.
    fn remap_io_error(&self, error: ClientError) -> ClientError {
        match error {
            ClientError::Io(_) => ClientError::Disconnected(read_disconnect_slot(
                self.status_slot,
                self.connection_id,
                self.server_status,
            )),
            other => other,
        }
    }

    fn raw_fd(&self) -> RawFd {
        self.stream.get_ref().as_raw_fd()
    }

    /// Block until the next frame arrives on the query socket. Batch
    /// frames return their entries plus the dropped count; callers
    /// assemble these into a [`QueryMatchSet`] together with a shared
    /// reader handle used for the eventual ack-on-drop. The
    /// end-of-past marker maps to [`RecvFrame::EndOfPast`].
    fn recv_frame(&mut self) -> Result<RecvFrame> {
        let frame: protocol::QueryStreamFrame = self
            .stream
            .recv_message()
            .map_err(|e| self.remap_io_error(e))?;
        let batch = match frame {
            protocol::QueryStreamFrame::Batch(batch) => batch,
            protocol::QueryStreamFrame::EndOfPast { oldest_ms } => {
                let oldest = oldest_ms.map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms));
                return Ok(RecvFrame::EndOfPast(oldest));
            }
        };
        for entry in &batch.matches {
            debug_assert_eq!(
                entry.matched.kind,
                RefKind::Chain,
                "server sent matched offer of kind {:?}, expected Chain",
                entry.matched.kind
            );
            if self.settings.with_context {
                match &entry.context {
                    Some(c) => debug_assert_eq!(
                        c.kind,
                        RefKind::Tree,
                        "server sent context of kind {:?}, expected Tree",
                        c.kind
                    ),
                    None => {
                        debug_assert!(false, "query with context received match without context")
                    }
                }
            } else {
                debug_assert!(
                    entry.context.is_none(),
                    "query without context received match with context kind {:?}",
                    entry.context.as_ref().map(|c| c.kind),
                );
            }
        }
        Ok(RecvFrame::Batch(batch.matches, batch.dropped))
    }

    /// Send an [`Ack`](protocol::QueryClientFrame::Ack) to the server.
    /// Called by [`QueryMatchSet::drop`] via the shared reader handle
    /// when a batch is released.
    fn send_ack(&mut self) -> Result<()> {
        self.stream.send_message(&protocol::QueryClientFrame::Ack)?;
        Ok(())
    }

    /// Build a [`QueryMatchSet`] from a recv'd batch plus the shared
    /// reader handle.
    fn new_match_set(
        handle: Rc<RefCell<QueryReader>>,
        entries: Vec<ProtocolMatch>,
        dropped: u64,
    ) -> QueryMatchSet {
        let store: Rc<dyn StoreView> = handle.borrow().store.clone();
        let has_context = handle.borrow().settings.with_context;
        let ack = Rc::new(AckGuard::new(handle));
        QueryMatchSet {
            store,
            has_context,
            entries,
            cursor: 0,
            dropped,
            ack,
        }
    }
}

// ---------------------------------------------------------------------------
// QueryHandle - public handle to an open query
// ---------------------------------------------------------------------------

/// One frame received from an open query, as surfaced by
/// [`QueryHandle::recv`] and the session's poll loop.
pub enum QueryRecv {
    /// A batch of matched transactions.
    Batch(QueryMatchSet),
    /// The server finished replaying the retained past. Only produced
    /// for queries opened with a past
    /// [`ReplayMode`](crate::protocol::ReplayMode); `oldest` is the
    /// wall-clock timestamp of the oldest transaction actually
    /// replayed, `None` when the replay set was empty. For `PastOnly`
    /// queries this is the final frame: the server closes the query
    /// socket once outstanding batches are acked.
    PastComplete { oldest: Option<SystemTime> },
}

impl QueryRecv {
    /// The contained batch, or `None` for other frames. Convenience
    /// for consumers of `Live` queries, where every frame is a batch.
    pub fn into_batch(self) -> Option<QueryMatchSet> {
        match self {
            QueryRecv::Batch(set) => Some(set),
            QueryRecv::PastComplete { .. } => None,
        }
    }
}

/// A handle to an open query. Returned by
/// [`Connection::open_query`](crate::client::Connection::open_query).
///
/// Two consumption patterns:
///
/// - Call [`QueryHandle::recv`] directly for a single-query,
///   single-consumer loop. Each call blocks until the next batch arrives.
/// - Hand the handle to [`LiveSession::register_query`](crate::client::LiveSession::register_query)
///   to put it under poller multiplexing alongside other queries.
///
/// The handle is move-only. Once you pass it to the poller you can't
/// also call [`QueryHandle::recv`] on it.
///
/// Internally the handle keeps the underlying reader in
/// `Rc<RefCell<>>` so the `QueryMatchSet`s it produces can share
/// ownership and ack on drop without blocking the next dispatch.
/// That sharing is private; consumers see only `QueryHandle`.
pub struct QueryHandle {
    inner: Rc<RefCell<QueryReader>>,
    spec: QuerySpec,
    settings: protocol::QuerySettings,
    skipped: u32,
    /// The server the query was opened on.
    server: protocol::ServerId,
}

/// What a query was opened from: its expression and the options the
/// client asked for.
#[derive(Clone, Debug)]
pub(crate) struct QuerySpec {
    pub(crate) expr: QueryExpr,
    pub(crate) options: protocol::QueryOptions,
}

impl QueryHandle {
    /// Construct a new handle around a fresh query socket. Called from
    /// `Connection::open_query` after the server hands back the socket
    /// fd plus its resolved [`QuerySettings`]; `server` is the server
    /// it was opened on.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        fd: OwnedFd,
        store: Rc<RemoteStore>,
        spec: QuerySpec,
        settings: protocol::QuerySettings,
        skipped: u32,
        status_slot: NonNull<ConnectionSlot>,
        connection_id: u64,
        server_status: NonNull<ConnectionSlot>,
        server: protocol::ServerId,
    ) -> std::io::Result<Self> {
        let reader = QueryReader::new(
            fd,
            store,
            settings,
            status_slot,
            connection_id,
            server_status,
        )?;
        Ok(Self {
            inner: Rc::new(RefCell::new(reader)),
            spec,
            settings,
            skipped,
            server,
        })
    }

    /// The expression and options the query was opened with.
    pub(crate) fn spec(&self) -> &QuerySpec {
        &self.spec
    }

    /// The server the query was opened on.
    pub(crate) fn server(&self) -> protocol::ServerId {
        self.server
    }

    /// The server's resolved `QuerySettings` for this query.
    pub fn settings(&self) -> &protocol::QuerySettings {
        &self.settings
    }

    /// How many record types a glob in the query matched but the match
    /// does not fit, as the server counted them when it opened the
    /// query.
    pub fn skipped_count(&self) -> u32 {
        self.skipped
    }

    /// Whether matches delivered through this handle carry their
    /// surrounding transaction tree as context. Forwards to
    /// `self.settings().with_context`.
    pub fn has_context(&self) -> bool {
        self.settings.with_context
    }

    /// Per-query buffer capacity, in matches. The server's clamped
    /// resolution of [`QueryOptions::buffer_capacity`](crate::client::QueryOptions). Forwards to
    /// `self.settings().buffer_capacity`.
    pub fn buffer_capacity(&self) -> u32 {
        self.settings.buffer_capacity
    }

    /// Block until the next frame arrives, returning a batch of
    /// matched transactions or the end-of-past marker. A batch shares
    /// ownership of the underlying reader with this handle so its drop
    /// can ack to the server. After [`QueryRecv::PastComplete`] on a
    /// `PastOnly` query, the next recv reports the server's close as
    /// an error; the marker is the clean end of the stream.
    pub fn recv(&self) -> Result<QueryRecv> {
        let frame = self.inner.borrow_mut().recv_frame()?;
        Ok(match frame {
            RecvFrame::Batch(entries, dropped) => QueryRecv::Batch(QueryReader::new_match_set(
                Rc::clone(&self.inner),
                entries,
                dropped,
            )),
            RecvFrame::EndOfPast(oldest) => QueryRecv::PastComplete { oldest },
        })
    }

    /// Raw fd of the underlying query socket. Used by [`QueryPoller`]
    /// to register the handle for readiness polling.
    fn raw_fd(&self) -> RawFd {
        self.inner.borrow().raw_fd()
    }
}

// ---------------------------------------------------------------------------
// AckGuard - keepalive that fires the batch ack on last drop
// ---------------------------------------------------------------------------

/// Holds the shared reader handle for one delivered batch and sends
/// the [`Ack`](protocol::QueryClientFrame::Ack) to the server when the last
/// reference drops. Wrapped in `Rc` so the originating
/// [`QueryMatchSet`] and every [`Match`] yielded from it can co-own
/// the guard; the ack is delayed until all of them are gone, which
/// is the same as saying "the server may now reclaim the batch's
/// transactions because no client-side reference still points at
/// them."
struct AckGuard {
    handle: Rc<RefCell<QueryReader>>,
}

impl AckGuard {
    fn new(handle: Rc<RefCell<QueryReader>>) -> Self {
        Self { handle }
    }
}

impl Drop for AckGuard {
    fn drop(&mut self) {
        // Best-effort ack - if the socket is broken there is nothing
        // to do. `try_borrow_mut` defends against the (currently
        // impossible) case where a borrow is somehow live during drop.
        if let Ok(mut r) = self.handle.try_borrow_mut() {
            let _ = r.send_ack();
        }
    }
}

// ---------------------------------------------------------------------------
// QueryMatchSet
// ---------------------------------------------------------------------------

/// A batch of matched transactions. Carries an [`AckGuard`] keepalive
/// shared with every [`Match`] yielded from it; the ack fires when
/// the last of those references drops, which lets matches outlive the
/// set without prematurely releasing the server-side refs they point
/// at.
///
/// Iterate via [`Self::transactions`], which yields one [`Match`]
/// per matched transaction. Each handle exposes the matching
/// transaction's records via [`Match::records`] and, for queries
/// opened with `with_context`, the surrounding tree via
/// [`Match::context`].
pub struct QueryMatchSet {
    store: Rc<dyn StoreView>,
    has_context: bool,
    entries: Vec<ProtocolMatch>,
    /// Index of the next match to yield from [`Self::next_match`].
    /// Independent of the [`Self::transactions`] iterator, which
    /// always walks from index 0.
    cursor: usize,
    dropped: u64,
    ack: Rc<AckGuard>,
}

impl QueryMatchSet {
    /// Whether matches in this batch carry their surrounding transaction
    /// tree as context.
    pub fn has_context(&self) -> bool {
        self.has_context
    }

    /// Number of transactions in this batch.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the batch is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of transactions dropped by the server because the client
    /// was too slow to ack the previous batch.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Iterate the batch's matches. Each yielded [`Match`]
    /// identifies the transaction that satisfied the predicate and,
    /// for queries opened with `with_context`, exposes the
    /// surrounding tree via [`Match::context`].
    pub fn transactions(&self) -> QueryMatchIter<'_> {
        QueryMatchIter {
            store: self.store.clone(),
            ack: self.ack.clone(),
            iter: self.entries.iter(),
        }
    }

    /// Pop the next [`Match`] from this batch, advancing the internal
    /// cursor. Returns `None` once the batch is exhausted. Independent
    /// of [`Self::transactions`].
    pub fn next_match(&mut self) -> Option<Match> {
        let entry = self.entries.get(self.cursor)?;
        self.cursor += 1;
        Some(Match::new(
            self.store.clone(),
            self.ack.clone(),
            entry.matched.xid,
            entry.matched.idx,
            entry.context.as_ref().map(|c| c.idx),
        ))
    }

    /// Whether this batch still has matches to drain via
    /// [`Self::next_match`].
    pub fn has_remaining(&self) -> bool {
        self.cursor < self.entries.len()
    }
}

/// Iterator returned by [`QueryMatchSet::transactions`]. Yields
/// owned [`Match`] values; each gets `Rc`-cloned access to the
/// backing store and the batch's [`AckGuard`].
pub struct QueryMatchIter<'a> {
    store: Rc<dyn StoreView>,
    ack: Rc<AckGuard>,
    iter: std::slice::Iter<'a, ProtocolMatch>,
}

impl<'a> Iterator for QueryMatchIter<'a> {
    type Item = Match;

    fn next(&mut self) -> Option<Self::Item> {
        let entry = self.iter.next()?;
        Some(Match::new(
            self.store.clone(),
            self.ack.clone(),
            entry.matched.xid,
            entry.matched.idx,
            entry.context.as_ref().map(|c| c.idx),
        ))
    }
}

// ---------------------------------------------------------------------------
// QueryId / QueryPoller - multi-reader readiness multiplexer
// ---------------------------------------------------------------------------

/// Identifier for a registered query handle. Opaque to consumers; the
/// poller uses it to route readiness back to the right handle. A
/// session numbers its queries, channel subscriptions and channel views
/// from one counter and never reuses a number, so no two of them share
/// one. Ordered by number.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct QueryId {
    pub(crate) id: u64,
}

impl QueryId {
    pub fn id(&self) -> u64 {
        self.id
    }
}

/// Poller key reserved for the connection's control socket. Query ids
/// start at 1, so it never collides with a registered handle.
const CONTROL_KEY: usize = 0;

/// What one [`QueryPoller::poll`] found ready.
#[derive(Debug, Default)]
pub struct Readiness {
    /// Query handles with a frame (or a close) pending, one entry each.
    pub queries: Vec<QueryId>,
    /// The watched control socket became readable while no request was
    /// outstanding, which means the server has closed the session.
    /// Reported once; see [`QueryPoller::rearm_control`].
    pub control_readable: bool,
}

/// A query-only multi-source poller. Owns the registered
/// [`QueryHandle`]s and the underlying [`Poller`] (epoll on Linux,
/// kqueue on FreeBSD and macOS), and optionally watches the
/// connection's control socket so a session-level disconnect wakes the
/// same wait.
///
/// Query sockets are registered level-triggered for compatibility with
/// kqueue, which reports a re-armed oneshot knote without re-checking it.
pub struct QueryPoller {
    poller: Poller,
    events: Events,
    queries: HashMap<u64, QueryHandle>,
    control: Option<RawFd>,
}

impl QueryPoller {
    /// Create an empty poller backed by a fresh [`Poller`].
    pub fn new() -> io::Result<Self> {
        Ok(QueryPoller {
            poller: Poller::new()?,
            events: Events::new(),
            queries: HashMap::new(),
            control: None,
        })
    }

    /// Watch the control socket alongside the query sockets. Its
    /// readability is reported as [`Readiness::control_readable`] on
    /// the poll that observes it. The fd stays owned by the caller and
    /// must outlive this poller.
    pub(crate) fn watch_control(&mut self, fd: RawFd) -> io::Result<()> {
        debug_assert!(self.control.is_none(), "control socket already watched");
        let bfd = unsafe { BorrowedFd::borrow_raw(fd) };
        // Safety: the caller guarantees the fd outlives the poller.
        unsafe {
            self.poller
                .add(&bfd, PollEvent::readable(CONTROL_KEY).with_interrupt())?;
        }
        self.control = Some(fd);
        Ok(())
    }

    /// Re-arm the control socket watch after a readiness the caller
    /// chose not to act on, so the next wait can observe it again.
    pub(crate) fn rearm_control(&mut self) -> io::Result<()> {
        let Some(fd) = self.control else {
            return Ok(());
        };
        let bfd = unsafe { BorrowedFd::borrow_raw(fd) };
        self.poller
            .modify(bfd, PollEvent::readable(CONTROL_KEY).with_interrupt())
    }

    /// Register a query handle under `id`, which the caller assigns and
    /// no registered handle holds.
    pub fn register_query(&mut self, id: QueryId, handle: QueryHandle) -> io::Result<()> {
        debug_assert!(!self.queries.contains_key(&id.id));
        self.register_fd(id.id, handle.raw_fd())?;
        self.queries.insert(id.id, handle);
        Ok(())
    }

    /// Wait at most `timeout` for any registered query handle, or the
    /// watched control socket, to become ready. `None` blocks until a
    /// readiness event arrives. A [`Readiness`] with no queries and
    /// `control_readable == false` signals "timeout fired with nothing
    /// ready".
    pub fn poll(&mut self, timeout: Option<Duration>) -> io::Result<Readiness> {
        self.events.clear();
        self.poller.wait(&mut self.events, timeout)?;

        let raw: Vec<(usize, bool, bool)> = self
            .events
            .iter()
            .map(|ev| (ev.key, ev.readable, ev.is_interrupt()))
            .collect();

        let mut out = Readiness::default();
        out.queries.reserve(raw.len());
        for (key, readable, interrupt) in raw {
            if !readable && !interrupt {
                continue;
            }
            if key == CONTROL_KEY {
                // Level-triggered end-of-file under oneshot registration:
                // left un-armed so it is reported exactly once.
                out.control_readable = true;
                continue;
            }
            let id = key as u64;
            if !self.queries.contains_key(&id) {
                continue; // stale event for an already-removed handle
            }
            out.queries.push(QueryId { id });
        }
        Ok(out)
    }

    /// Consume the next frame from `token`'s handle.
    ///
    /// * `Ok(Some(QueryRecv::Batch(_)))` is the happy path. The
    ///   returned [`QueryMatchSet`] shares ownership of the underlying
    ///   reader with the poller's stored handle and can be held past
    ///   the dispatch call; its drop sends the ack.
    /// * `Ok(Some(QueryRecv::PastComplete { .. }))` reports the end of
    ///   the replay phase. For a `PastOnly` query the poller has
    ///   already deregistered and dropped its handle - the marker is
    ///   the stream's clean end.
    /// * `Ok(None)` if the token is unknown (already deregistered).
    /// * `Err(_)` if the handle produced a transport error. The
    ///   registry entry has already been removed and the failed
    ///   handle dropped (closing the socket) before the error returns.
    pub fn dispatch_query(&mut self, token: QueryId) -> Result<Option<QueryRecv>> {
        let Some(handle) = self.queries.get(&token.id) else {
            return Ok(None);
        };
        let inner = Rc::clone(&handle.inner);
        let past_only = handle.settings.replay == protocol::ReplayMode::PastOnly;
        // Bind the recv to its own let so the RefCell borrow is
        // released before the retire arms reach back through the
        // handle for raw_fd().
        let recv = inner.borrow_mut().recv_frame();
        match recv {
            Ok(RecvFrame::Batch(entries, dropped)) => Ok(Some(QueryRecv::Batch(
                QueryReader::new_match_set(inner, entries, dropped),
            ))),
            Ok(RecvFrame::EndOfPast(oldest)) => {
                if past_only {
                    // The marker completes a past-only query; retire
                    // the handle so the stream ends cleanly instead of
                    // surfacing the server's close as an error.
                    if let Some(done) = self.queries.remove(&token.id) {
                        let _ = self.delete_fd(done.raw_fd());
                    }
                }
                Ok(Some(QueryRecv::PastComplete { oldest }))
            }
            Err(e) => {
                if let Some(dead) = self.queries.remove(&token.id) {
                    let _ = self.delete_fd(dead.raw_fd());
                }
                Err(e)
            }
        }
    }

    /// Deregister a query handle and hand it back. Removes the
    /// underlying socket fd from the poller.
    ///
    /// Returns `None` only if `token` is unknown. Outstanding
    /// [`QueryMatchSet`]s do *not* block the takeback: they hold an
    /// `Rc` of the underlying reader independently of the
    /// [`QueryHandle`], so the returned handle and any outstanding
    /// batches continue to coexist correctly. Any ack queued by an
    /// outstanding [`AckGuard`] fires through the reader's still-open
    /// socket as usual when the last reference drops.
    pub fn take_query(&mut self, token: QueryId) -> Option<QueryHandle> {
        let handle = self.queries.remove(&token.id)?;
        let _ = self.delete_fd(handle.raw_fd());
        Some(handle)
    }

    /// Whether no handles are registered.
    pub fn is_empty(&self) -> bool {
        self.queries.is_empty()
    }

    fn register_fd(&self, id: u64, fd: RawFd) -> io::Result<()> {
        let bfd = unsafe { BorrowedFd::borrow_raw(fd) };
        // Safety: the fd is owned by the QueryHandle inserted into the
        // registry below; it stays valid until the handle is removed
        // (which also removes it from the poller).
        unsafe {
            self.poller.add_with_mode(
                &bfd,
                PollEvent::readable(id as usize).with_interrupt(),
                PollMode::Level,
            )?;
        }
        Ok(())
    }

    fn delete_fd(&self, fd: RawFd) -> io::Result<()> {
        let bfd = unsafe { BorrowedFd::borrow_raw(fd) };
        self.poller.delete(bfd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::connection::Connection;
    use crate::client::error::ClientError;
    use crate::format::Xid;
    use crate::protocol::QueryOptions;
    use crate::registry::RecordSpec;
    use crate::server::{Server, ServerSettings};
    use crate::transaction::TransactionMut;
    use std::time::Instant;
    use tempfile::tempdir;

    fn boot() -> (tempfile::TempDir, Server, Connection) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let client = Connection::connect(&path, "test-poller", Duration::from_secs(5)).unwrap();
        (dir, server, client)
    }

    #[test]
    fn open_query_carries_skipped_count() {
        // The server compiles the query and reports in QueryOpened how
        // many types its globs skipped; the handle keeps the count and
        // the details are a describe away, from the same registry.
        let (_dir, server, mut client) = boot();
        let registry = server.record_registry();
        registry
            .register(RecordSpec::new("http.req").format("%u16:status"))
            .unwrap();
        registry
            .register(RecordSpec::new("http.note").format("%u32:text"))
            .unwrap();
        let query = "http.*[status] > 300";
        let handle = client.open_query(query, QueryOptions::default()).unwrap();
        assert_eq!(handle.skipped_count(), 1);
        let plan = client
            .describe_query(query, QueryOptions::default())
            .unwrap();
        assert!(plan.contains("skipped `http.note` (absent)"), "{plan}");
        assert!(!plan.contains("`http.req`"), "{plan}");
        // An exact name reports nothing.
        let handle = client
            .open_query("http.req[status] > 300", QueryOptions::default())
            .unwrap();
        assert_eq!(handle.skipped_count(), 0);
        // Under strict globs the skip is a compile error, on open and
        // on describe alike.
        let strict = QueryOptions {
            strict_globs: true,
            ..Default::default()
        };
        let Err(err) = client.open_query(query, strict.clone()) else {
            panic!("strict open should fail");
        };
        assert!(matches!(err, ClientError::Compile(_)), "{err:?}");
        let err = client.describe_query(query, strict).unwrap_err();
        assert!(matches!(err, ClientError::Compile(_)), "{err:?}");
    }

    #[test]
    fn describe_query_carries_caseless() {
        // The server compiles under the caseless option the client sent.
        let (_dir, server, mut client) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("named").format("%s:name"))
            .unwrap();
        let caseless = QueryOptions {
            caseless: true,
            ..Default::default()
        };
        let plan = client.describe_query("named eq 'x'", caseless).unwrap();
        assert!(plan.contains("(caseless str bytes)"), "{plan}");
        let plan = client
            .describe_query("named eq 'x'", QueryOptions::default())
            .unwrap();
        assert!(!plan.contains("caseless"), "{plan}");
    }

    fn write_status_txn(server: &Server, xid: u64, code: u16) {
        let record_id = server.record_id("status");
        let mut tx = TransactionMut::new_root(
            Xid::new(xid).unwrap(),
            0,
            server.store().clone(),
            server.query_registry().clone(),
        )
        .unwrap();
        tx.channel_mut()
            .write(record_id, &code.to_le_bytes())
            .unwrap();
    }

    #[test]
    fn poll_empty_registry_honours_timeout() {
        let mut poller = QueryPoller::new().unwrap();
        let started = Instant::now();
        let events = poller
            .poll(Some(Duration::from_millis(50)))
            .unwrap()
            .queries;
        let elapsed = started.elapsed();
        assert!(events.is_empty(), "no readers => no events");
        assert!(
            elapsed >= Duration::from_millis(40),
            "should honour the timeout, slept only {:?}",
            elapsed
        );
        assert!(
            elapsed <= Duration::from_millis(500),
            "should not over-sleep, slept {:?}",
            elapsed
        );
    }

    #[test]
    fn poll_returns_ready_on_match() {
        let (_dir, server, mut client) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        let handle = client.open_query("*", QueryOptions::default()).unwrap();
        let mut poller = QueryPoller::new().unwrap();
        let token = QueryId { id: 1 };
        poller.register_query(token, handle).unwrap();

        write_status_txn(&server, 100, 200);

        let events = poller.poll(Some(Duration::from_secs(2))).unwrap().queries;
        assert_eq!(events.len(), 1, "expected one ready event");
        assert_eq!(events[0], token);

        let batch = poller
            .dispatch_query(token)
            .expect("dispatch ok")
            .expect("token must dispatch")
            .into_batch()
            .expect("live query frames are batches");
        assert!(!batch.has_context());
        assert_eq!(batch.len(), 1);
        let tx = batch.transactions().next().unwrap();
        assert_eq!(tx.xid().get(), 100);
    }

    #[test]
    fn poll_with_two_query_shapes_concurrent() {
        let (_dir, server, mut client) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        let plain = client.open_query("*", QueryOptions::default()).unwrap();
        let context = client
            .open_query(
                "*",
                QueryOptions {
                    with_context: true,
                    ..Default::default()
                },
            )
            .unwrap();

        let mut poller = QueryPoller::new().unwrap();
        let (t_plain, t_context) = (QueryId { id: 1 }, QueryId { id: 2 });
        poller.register_query(t_plain, plain).unwrap();
        poller.register_query(t_context, context).unwrap();
        assert_ne!(t_plain, t_context, "tokens must be distinct");

        write_status_txn(&server, 200, 200);

        // Drain both shapes. We may need multiple poll() calls because
        // the server delivers each on its own socket and they aren't
        // strictly simultaneous on the wire.
        let mut saw_plain = false;
        let mut saw_context = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while (!saw_plain || !saw_context) && Instant::now() < deadline {
            let events = poller
                .poll(Some(Duration::from_millis(100)))
                .unwrap()
                .queries;
            for token in events {
                let batch = poller
                    .dispatch_query(token)
                    .unwrap()
                    .unwrap()
                    .into_batch()
                    .unwrap();
                assert_eq!(batch.len(), 1);
                if batch.has_context() {
                    saw_context = true;
                } else {
                    saw_plain = true;
                }
            }
        }
        assert!(
            saw_plain,
            "did not observe Ready event from query without context"
        );
        assert!(
            saw_context,
            "did not observe Ready event from query with context"
        );
    }

    #[test]
    fn server_eof_recv_error_auto_removes() {
        let (_dir, server, mut client) = boot();

        let handle = client.open_query("*", QueryOptions::default()).unwrap();
        let mut poller = QueryPoller::new().unwrap();
        let token = QueryId { id: 1 };
        poller.register_query(token, handle).unwrap();

        // Drop the server: closes its half of the listening + query sockets.
        drop(server);

        // Pump until poll() observes the wakeup.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got_token = false;
        while !got_token && Instant::now() < deadline {
            let events = poller
                .poll(Some(Duration::from_millis(100)))
                .unwrap()
                .queries;
            if events.contains(&token) {
                got_token = true;
            }
        }
        assert!(got_token, "expected a wakeup on the dead handle's fd");

        // Dispatch errors and removes the entry in the same call;
        // the registry is empty before the error returns to the caller.
        let err = poller
            .dispatch_query(token)
            .err()
            .expect("dispatch should error at EOF");
        assert!(
            matches!(err, ClientError::Io(_) | ClientError::Disconnected(_)),
            "unexpected error variant on EOF: {err:?}"
        );
        assert!(poller.is_empty(), "auto-remove should fire eagerly on Err");

        // Subsequent dispatch with the now-stale token reports unknown.
        assert!(matches!(poller.dispatch_query(token), Ok(None)));
        assert!(
            poller.take_query(token).is_none(),
            "explicit takeback should now report not-present"
        );
    }

    #[test]
    fn take_query_returns_handle() {
        let (_dir, _server, mut client) = boot();
        let handle = client.open_query("*", QueryOptions::default()).unwrap();
        let mut poller = QueryPoller::new().unwrap();
        let token = QueryId { id: 1 };
        poller.register_query(token, handle).unwrap();
        assert!(!poller.is_empty());

        let returned = poller.take_query(token);
        assert!(returned.is_some(), "take should hand back the handle");
        assert!(poller.is_empty());
    }

    /// A malformed ack is a protocol violation, and like one on the
    /// control channel it closes the whole connection with the reason
    /// in the slot; the query reader and the control connection both
    /// see it.
    #[test]
    fn ack_frame_violation_closes_the_connection() {
        use crate::format::DisconnectReason;

        let (_dir, _server, mut client) = boot();
        let handle = client.open_query("*", QueryOptions::default()).unwrap();

        // A length prefix far above the cap on the ack direction.
        let bogus = u32::MAX.to_be_bytes();
        let written =
            unsafe { libc::write(handle.raw_fd(), bogus.as_ptr() as *const _, bogus.len()) };
        assert_eq!(written, bogus.len() as isize);

        let err = handle
            .recv()
            .err()
            .expect("the server closes the query socket");
        let ClientError::Disconnected(info) = &err else {
            panic!("expected Disconnected, got {err:?}");
        };
        assert_eq!(info.reason, DisconnectReason::ProtocolViolation);
        let message = info.message.as_deref().unwrap_or("");
        assert!(
            message.contains("query") && message.contains("malformed ack"),
            "reason should name the query and the fault, got {message:?}"
        );

        // The control connection went down with it.
        assert!(client.ping(None).is_err());
    }

    /// The reader sends the hello itself when it takes the fd, so a
    /// second one from the application side is out of order and closes
    /// the connection like any other query-socket violation.
    #[test]
    fn repeated_hello_closes_the_connection() {
        use crate::format::DisconnectReason;
        use crate::protocol::{BINCODE_CONFIG, QueryClientFrame};

        let (_dir, _server, mut client) = boot();
        let handle = client.open_query("*", QueryOptions::default()).unwrap();

        let body = bincode::serde::encode_to_vec(&QueryClientFrame::Hello, BINCODE_CONFIG).unwrap();
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend(body);
        let written =
            unsafe { libc::write(handle.raw_fd(), frame.as_ptr() as *const _, frame.len()) };
        assert_eq!(written, frame.len() as isize);

        let err = handle
            .recv()
            .err()
            .expect("the server closes the query socket");
        let ClientError::Disconnected(info) = &err else {
            panic!("expected Disconnected, got {err:?}");
        };
        assert_eq!(info.reason, DisconnectReason::ProtocolViolation);
        let message = info.message.as_deref().unwrap_or("");
        assert!(
            message.contains("query") && message.contains("repeated hello"),
            "reason should name the query and the fault, got {message:?}"
        );
        assert!(client.ping(None).is_err());
    }

    /// The server drops its reference to the client's end of the query
    /// socket on the hello, so once the client closes a query the server
    /// sees EOF and retires it. A leaked reference would keep the query
    /// alive here.
    #[test]
    fn server_notices_a_closed_query() {
        let (_dir, server, mut client) = boot();
        let handle = client.open_query("*", QueryOptions::default()).unwrap();
        let g_query = server.counters().g_query();
        assert_eq!(g_query.get(), 1);

        drop(handle);
        let deadline = Instant::now() + Duration::from_secs(2);
        while g_query.get() != 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            g_query.get(),
            0,
            "the server should retire the closed query"
        );
    }

    /// A client closing one query is the normal end of that stream, not a
    /// fault: the connection and its other queries carry on.
    #[test]
    fn closing_a_query_leaves_the_connection_intact() {
        let (_dir, server, mut client) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        let closed = client.open_query("*", QueryOptions::default()).unwrap();
        let kept = client.open_query("*", QueryOptions::default()).unwrap();

        drop(closed);
        // Give the server a moment to observe the closed socket.
        std::thread::sleep(Duration::from_millis(100));

        write_status_txn(&server, 7, 200);
        let batch = kept.recv().unwrap().into_batch().unwrap();
        assert_eq!(batch.transactions().next().unwrap().xid().get(), 7);
        assert!(client.ping(None).is_ok());
    }

    #[test]
    fn server_withholds_the_third_unacked_batch() {
        let (_dir, server, mut client) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        // Capacity one: the accumulation buffer holds a single match.
        let handle = client
            .open_query(
                "*",
                QueryOptions {
                    buffer_capacity: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut poller = QueryPoller::new().unwrap();
        let token = QueryId { id: 1 };
        poller.register_query(token, handle).unwrap();

        let recv_batch = |poller: &mut QueryPoller| -> Option<QueryMatchSet> {
            let events = poller.poll(Some(Duration::from_secs(2))).unwrap().queries;
            if events.is_empty() {
                return None;
            }
            poller
                .dispatch_query(token)
                .expect("dispatch ok")
                .expect("token must dispatch")
                .into_batch()
        };

        // Two batches go out unacked: one on the wire, one as the
        // client's active set.
        write_status_txn(&server, 1, 200);
        let first = recv_batch(&mut poller).expect("first batch");
        write_status_txn(&server, 2, 200);
        let second = recv_batch(&mut poller).expect("second batch");

        // With both permits held the third match sits in the buffer and
        // the ones after it are dropped; nothing more reaches the client.
        write_status_txn(&server, 3, 200);
        write_status_txn(&server, 4, 200);
        write_status_txn(&server, 5, 200);
        let events = poller
            .poll(Some(Duration::from_millis(300)))
            .unwrap()
            .queries;
        assert!(events.is_empty(), "no third batch before an ack");

        // Acking the first batch frees a permit; the buffered match
        // arrives carrying the count of what was dropped behind it.
        drop(first);
        let third = recv_batch(&mut poller).expect("third batch after the ack");
        assert_eq!(third.len(), 1);
        assert_eq!(third.transactions().next().unwrap().xid().get(), 3);
        assert_eq!(third.dropped(), 2);

        drop(second);
        drop(third);
    }

    #[test]
    fn take_query_succeeds_with_outstanding_batch() {
        let (_dir, server, mut client) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        let handle = client.open_query("*", QueryOptions::default()).unwrap();
        let mut poller = QueryPoller::new().unwrap();
        let token = QueryId { id: 1 };
        poller.register_query(token, handle).unwrap();

        write_status_txn(&server, 100, 200);

        let events = poller.poll(Some(Duration::from_secs(2))).unwrap().queries;
        assert_eq!(events.len(), 1);
        let batch = poller
            .dispatch_query(token)
            .expect("dispatch ok")
            .expect("token must dispatch")
            .into_batch()
            .expect("live query frames are batches");

        // Hold the batch; take_query must still succeed because the
        // batch's AckGuard holds its own Rc on the reader.
        let returned = poller.take_query(token);
        assert!(
            returned.is_some(),
            "take should succeed even with an outstanding batch"
        );
        assert!(poller.is_empty());

        // The outstanding batch is still functional after the take.
        assert_eq!(batch.len(), 1);
        let m = batch.transactions().next().unwrap();
        assert_eq!(m.xid().get(), 100);
    }

    #[test]
    fn drop_poller_cleans_up() {
        let (_dir, server, mut client) = boot();
        let handle = client.open_query("*", QueryOptions::default()).unwrap();
        let initial = server.store().nodes_in_use();
        {
            let mut poller = QueryPoller::new().unwrap();
            let _token = QueryId { id: 1 };
            poller.register_query(_token, handle).unwrap();
            // poller and the handle it owns drop at end of scope
        }
        client.flush().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            server.store().nodes_in_use(),
            initial,
            "dropping the poller must release reader-held refs"
        );
    }

    /// Complete the handshake on a raw socket and leave it in the binary
    /// protocol, for sending what a well-behaved client would not.
    fn raw_client(path: &std::path::Path) -> std::os::unix::net::UnixStream {
        use std::io::{BufRead, BufReader, Write};
        let mut stream = std::os::unix::net::UnixStream::connect(path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let handshake = crate::protocol::Handshake::new("raw", None);
        writeln!(stream, "{handshake}").unwrap();
        reader.read_line(&mut line).unwrap();
        writeln!(stream, "{}", crate::protocol::HANDSHAKE_HELLO).unwrap();
        stream
    }

    #[test]
    fn oversized_declared_length_costs_the_client_its_connection() {
        use std::io::{Read, Write};
        let (dir, _server, mut client) = boot();
        let mut raw = raw_client(&dir.path().join("listen"));
        let mut length = [0; 4];
        raw.read_exact(&mut length).unwrap();
        let mut welcome = vec![0; u32::from_be_bytes(length) as usize];
        raw.read_exact(&mut welcome).unwrap();
        // Request::Subscribe, its category declared 2^62 bytes long.
        raw.write_all(&[0, 0, 0, 11, 0, 1, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0x40])
            .unwrap();
        let mut sink = Vec::new();
        match raw.read_to_end(&mut sink) {
            Ok(_) => {}
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::ConnectionReset),
        }
        client.ping(None).unwrap();
    }

    /// Evaluate `expr` on a producer thread with a stack as small as a
    /// host may give its workers.
    fn evaluate_on_small_stack(expr: crate::query::QueryExpr) {
        let (_dir, server, mut client) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        let handle = client.open_query(expr, QueryOptions::default()).unwrap();
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .stack_size(SMALL_STACK)
                .spawn_scoped(s, || write_status_txn(&server, 1, 200))
                .unwrap();
        });
        assert!(handle.recv().is_ok());
    }

    #[cfg(debug_assertions)]
    const SMALL_STACK: usize = 128 * 1024;
    #[cfg(not(debug_assertions))]
    const SMALL_STACK: usize = 48 * 1024;

    #[test]
    fn deepest_query_evaluates_on_a_small_stack() {
        // 64 levels in the text and 62 around it, an even number.
        let text = format!("{}*", "!".repeat(64));
        evaluate_on_small_stack((0..62).fold(text.into(), |e: crate::query::QueryExpr, _| e.not()));
    }

    #[test]
    fn longest_chain_evaluates_on_a_small_stack() {
        evaluate_on_small_stack(vec!["*"; 1000].join("&&").as_str().into());
    }

    #[test]
    fn deeper_queries_are_refused_and_the_server_survives() {
        // Building and encoding the expressions recurses too; the stack
        // under test is the server's.
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(open_too_deep_queries)
            .unwrap()
            .join()
            .unwrap();
    }

    fn open_too_deep_queries() {
        use crate::query::QueryExpr;
        let (dir, _server, mut client) = boot();
        let nots = |n: usize| (0..n).fold(QueryExpr::from("*"), |e, _| e.not());
        // These decode and do not compile.
        let text = format!("{}*", "!".repeat(1000));
        for expr in [QueryExpr::from(text), nots(200)] {
            match client.open_query(expr, QueryOptions::default()) {
                Err(ClientError::Compile(_)) => {}
                Err(e) => panic!("{e:?}"),
                Ok(_) => panic!("accepted"),
            }
        }
        client.ping(None).unwrap();

        // These, as deep as a message has room for, do not decode, which
        // ends the connection.
        let alternating = (0..450).fold(QueryExpr::leaf("", "*"), |e, _| {
            e.and(QueryExpr::leaf("", "*")).or(QueryExpr::leaf("", "*"))
        });
        for expr in [nots(4000), alternating] {
            let path = dir.path().join("listen");
            let mut client = Connection::connect(&path, "deep", Duration::from_secs(5)).unwrap();
            assert!(client.open_query(expr, QueryOptions::default()).is_err());
        }
        client.ping(None).unwrap();
    }
}
