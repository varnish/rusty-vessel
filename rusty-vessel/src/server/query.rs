// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use futures::future::{Fuse, FusedFuture, FutureExt};
use futures::{SinkExt, StreamExt};
use log::debug;
use thiserror::Error;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::bytes::Bytes;
use tokio_util::codec::{FramedRead, FramedWrite, LengthDelimitedCodec};
use tokio_util::sync::CancellationToken;

use crate::format::{DisconnectReason, NodeIdx, Xid};
use crate::node::local::{LocalChainRef, LocalStore, LocalTreeRef};
use crate::node::{Chain, NodeView, StoreOp, Tree};
use crate::protocol::{self, AdoptionOffer, RefKind};
use crate::query::{CompiledQuery, EvalSet, QueryRef};
use crate::registry::RecordTypeRegistry;
use crate::server::ServerCounters;
use crate::server::connection::ConnectionFault;
use crate::server::history::{History, Watermark};
use crate::server::io::AsyncFdStream;

/// A match result buffered server-side until delivered to a query's
/// async delivery task.
///
/// `matched_idx` identifies the transaction whose records satisfied
/// the predicate; for queries opened with `with_context` this can be
/// the root, a child, or any descendant of the containing tree.
/// `context_idx`, when present, identifies the surrounding tree's
/// root.
///
/// Stored as raw indices with implicit refcount.
pub struct BufferedMatch {
    pub matched_xid: Xid,
    pub matched_idx: NodeIdx,
    pub context: Option<(Xid, NodeIdx)>,
}

/// Owned batch of matches that carries its own per-node refcount
/// release.
pub(crate) struct BufferedBatch {
    pub matches: Vec<BufferedMatch>,
    store: Arc<LocalStore>,
}

impl std::ops::Deref for BufferedBatch {
    type Target = [BufferedMatch];

    fn deref(&self) -> &[BufferedMatch] {
        &self.matches
    }
}

impl Drop for BufferedBatch {
    fn drop(&mut self) {
        for m in &self.matches {
            // SAFETY: each BufferedMatch corresponds to one inc on the
            // backing per-node counter, performed by ActiveQuery::push_match.
            unsafe {
                self.store.dec_chain(m.matched_idx);
                if let Some((_, idx)) = m.context {
                    self.store.dec_tree(idx);
                }
            }
        }
    }
}

/// Batches the client may hold unacked at once: one on the wire and one
/// as its active set.
const MAX_UNACKED_BATCHES: usize = 2;

/// A batch on its way to or held by the client, keeping its unacked-batch
/// permit until the client acks it.
struct SentBatch {
    _batch: BufferedBatch,
    _permit: OwnedSemaphorePermit,
}

/// A fault in a query's delivery, which closes the client's connection.
#[derive(Debug, Error)]
enum DeliveryError {
    #[error("encode error: {0}")]
    Encode(bincode::error::EncodeError),

    #[error("socket error: {0}")]
    Socket(std::io::Error),

    #[error("malformed ack")]
    MalformedAck,

    #[error("ack before hello")]
    AckBeforeHello,

    #[error("repeated hello")]
    RepeatedHello,

    #[error("no hello within {}s", .0.as_secs_f64())]
    HelloTimeout(Duration),

    #[error("reader task panicked: {0}")]
    ReaderPanicked(tokio::task::JoinError),
}

impl From<&DeliveryError> for DisconnectReason {
    fn from(e: &DeliveryError) -> Self {
        match e {
            DeliveryError::MalformedAck
            | DeliveryError::AckBeforeHello
            | DeliveryError::RepeatedHello
            | DeliveryError::HelloTimeout(_) => DisconnectReason::ProtocolViolation,
            _ => DisconnectReason::InternalError,
        }
    }
}

/// Why a delivery stopped. Only a fault closes the connection; the other
/// two are the normal ends of a query.
enum End {
    /// The connection is going down or the server is shutting down.
    Cancelled,
    /// The client closed its end of the query socket.
    PeerGone,
    Fault(DeliveryError),
}

impl From<DeliveryError> for End {
    fn from(e: DeliveryError) -> Self {
        End::Fault(e)
    }
}

/// Whether an IO error on the query socket means the client closed its end.
fn peer_gone(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
    )
}

/// The path from a finished batch to the client, shared by live delivery
/// and past replay: the unacked permits, the in-flight queue and the
/// socket's write half.
struct Shipping {
    writer: FramedWrite<WriteHalf<AsyncFdStream>, LengthDelimitedCodec>,
    in_flight: Arc<Mutex<VecDeque<SentBatch>>>,
    unacked: Arc<Semaphore>,
    cancel: CancellationToken,
}

impl Shipping {
    /// Wait for an unacked-batch permit.
    async fn take_permit(&self) -> Result<OwnedSemaphorePermit, End> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(End::Cancelled),
            permit = Arc::clone(&self.unacked).acquire_owned() => {
                Ok(permit.expect("the unacked semaphore is never closed"))
            }
        }
    }

    /// Encode a batch, track it with its permit, and write it to the
    /// client.
    async fn ship(
        &mut self,
        batch: BufferedBatch,
        dropped: u64,
        permit: OwnedSemaphorePermit,
    ) -> Result<(), End> {
        let encoded = encode_batch(&batch.matches, dropped).map_err(DeliveryError::Encode)?;
        // Track before sending - the reader may pop the entry as soon as
        // the client acks it. Dropping the entry releases its per-node
        // counters and its permit.
        self.in_flight.lock().unwrap().push_back(SentBatch {
            _batch: batch,
            _permit: permit,
        });
        self.send(encoded).await
    }

    /// Write an encoded frame to the client.
    async fn send(&mut self, encoded: Vec<u8>) -> Result<(), End> {
        let result = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(End::Cancelled),
            result = self.writer.send(Bytes::from(encoded)) => result,
        };
        result.map_err(|e| {
            if peer_gone(&e) {
                End::PeerGone
            } else {
                DeliveryError::Socket(e).into()
            }
        })
    }
}

/// Accumulation buffer for a single active query. Wraps a
/// [`BufferedBatch`] (whose `Drop` handles per-node refcount release
/// for any matches that never get drained) plus the dropped-count
/// and capacity bookkeeping. Protected by a Mutex; accessed by sync
/// matching threads and the async delivery task.
struct AccumulationBuffer {
    batch: BufferedBatch,
    dropped: u64,
    capacity: usize,
}

pub(crate) use protocol::QuerySettings;

/// An active query registered in the query registry.
/// Sync matching threads push results into the buffer; the async delivery task
/// drains the buffer when the previous batch has been acknowledged.
pub(crate) struct ActiveQuery {
    pub id: u64,
    /// When true, matches are delivered together with the surrounding
    /// transaction tree's root as context. Eligibility for the two
    /// trigger events (per-transaction finalize vs per-tree complete)
    /// switches on this flag.
    pub with_context: bool,
    /// The replay mode this query runs under. Drives the delivery
    /// task's replay phase; `PastOnly` queries never join live
    /// dispatch.
    pub replay: protocol::ReplayMode,
    /// The compiled query predicate. Frozen at open time - record types
    /// registered after open won't contribute to matches.
    compiled: CompiledQuery,
    buffer: Mutex<AccumulationBuffer>,
    /// Notifies the async delivery task that new matches are available.
    pub notify: tokio::sync::Notify,
    /// Set to true when the async task is shutting down.
    closed: std::sync::atomic::AtomicBool,
    counters: Arc<ServerCounters>,
}

impl ActiveQuery {
    fn new(
        id: u64,
        settings: QuerySettings,
        compiled: CompiledQuery,
        store: Arc<LocalStore>,
        counters: Arc<ServerCounters>,
    ) -> Self {
        ActiveQuery {
            id,
            with_context: settings.with_context,
            replay: settings.replay,
            compiled,
            buffer: Mutex::new(AccumulationBuffer {
                batch: BufferedBatch {
                    matches: Vec::new(),
                    store,
                },
                dropped: 0,
                capacity: settings.buffer_capacity as usize,
            }),
            notify: tokio::sync::Notify::new(),
            closed: std::sync::atomic::AtomicBool::new(false),
            counters,
        }
    }

    /// Push a match into the accumulation buffer. Bumps the per-node
    /// `Chain`-counter on `matched.idx()` and the per-node `Tree`-counter
    /// on `context.idx()` (if present). The counters are released by
    /// [`BufferedBatch::drop`].
    ///
    /// If the buffer is at capacity, increments the dropped count
    /// instead.
    ///
    /// # Safety contract
    ///
    /// Both view inputs prove their respective counters are live at
    /// call time. They must reference the same backing `LocalStore`
    /// the buffer was constructed against.
    pub(crate) fn push_match(
        &self,
        matched: NodeView<'_, Arc<LocalStore>, Chain>,
        context: Option<NodeView<'_, Arc<LocalStore>, Tree>>,
    ) {
        let mut buf = self.buffer.lock().unwrap();
        if buf.batch.matches.len() >= buf.capacity {
            buf.dropped += 1;
            self.counters.c_query_match_dropped().inc();
            return;
        }
        let matched_xid = matched.xid();
        let matched_idx = matched.idx();
        let context = context.map(|c| (c.xid(), c.idx()));
        // SAFETY: the view inputs prove the Chain- and Tree-counters
        // on these idxs are live at this moment. Bumping via the
        // buffer's store hits the same per-node counters (same
        // backing LocalStore) and the bump is balanced by the
        // matching dec in BufferedBatch::drop.
        unsafe { buf.batch.store.inc_chain(matched_idx) };
        if let Some((_, idx)) = context {
            unsafe { buf.batch.store.inc_tree(idx) };
        }
        buf.batch.matches.push(BufferedMatch {
            matched_xid,
            matched_idx,
            context,
        });
        drop(buf);
        self.notify.notify_one();
    }

    /// Drain the accumulation buffer into a [`BufferedBatch`] alongside
    /// the count of dropped matches since the last drain. Returns
    /// `None` when no matches are buffered (the dropped counter is
    /// held over until the next batch with matches).
    pub(crate) fn drain(&self) -> Option<(BufferedBatch, u64)> {
        let mut buf = self.buffer.lock().unwrap();
        if buf.batch.matches.is_empty() {
            return None;
        }
        let matches = std::mem::take(&mut buf.batch.matches);
        let store = Arc::clone(&buf.batch.store);
        let dropped = buf.dropped;
        buf.dropped = 0;
        drop(buf);
        Some((BufferedBatch { matches, store }, dropped))
    }

    /// Per-query buffer capacity; doubles as the replay batch chunk size.
    fn capacity(&self) -> usize {
        self.buffer.lock().unwrap().capacity
    }

    /// Check if the async delivery task has marked this query as closed.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Mark this query as closed (called by the async delivery task on shutdown).
    pub(crate) fn mark_closed(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

/// Compute the effective per-query buffer capacity from an optional client hint
/// and the server's configured max, clamping down but never up.
fn effective_capacity(hint: Option<u32>, server_max: u32) -> u32 {
    hint.map(|h| h.min(server_max)).unwrap_or(server_max)
}

impl QueryRef for ActiveQuery {
    fn query(&self) -> &CompiledQuery {
        &self.compiled
    }
}

/// Registry of active queries. Shared between sync matching threads (read lock)
/// and the async runtime (write lock for add/remove).
///
/// # Performance note
///
/// The RwLock is taken as a read lock on every transaction finalization (sync side)
/// and as a write lock only when queries are opened or closed (rare). If profiling
/// shows contention under high transaction throughput, consider replacing with
/// arc_swap or a lock-free snapshot mechanism for the query list.
pub struct QueryRegistry {
    next_id: AtomicU64,
    queries: RwLock<Vec<std::sync::Arc<ActiveQuery>>>,
    max_buffer_capacity: u32,
    /// Record-type registry for resolving record metadata during match
    /// evaluation. Shared with the server for consistency with the store
    /// that the CompiledQuery was compiled against.
    record_registry: Arc<RecordTypeRegistry>,
    /// Retention lanes for past-replay. Disabled (depth 0) unless the
    /// server installs an enabled one via [`Self::set_history`].
    history: Arc<History>,
    /// Nominal retention window advertised in `QuerySettings`. `None`
    /// when retention is disabled or externally ticked.
    history_window: Option<std::time::Duration>,
    /// Statistics counters; a private table unless the server installs
    /// its own via [`Self::set_counters`].
    counters: Arc<ServerCounters>,
}

impl QueryRegistry {
    pub fn new(max_buffer_capacity: u32, record_registry: Arc<RecordTypeRegistry>) -> Self {
        QueryRegistry {
            next_id: AtomicU64::new(1),
            queries: RwLock::new(Vec::new()),
            max_buffer_capacity,
            record_registry,
            history: Arc::new(History::new(0, 0)),
            history_window: None,
            counters: Arc::new(ServerCounters::new_local()),
        }
    }

    /// Install the server's counter table. Called by the server before
    /// the registry is shared.
    pub fn set_counters(&mut self, counters: Arc<ServerCounters>) {
        self.counters = counters;
    }

    /// The counter table queries report into.
    pub fn counters(&self) -> &Arc<ServerCounters> {
        &self.counters
    }

    /// Install the retention lanes and the nominal window to
    /// advertise. Called by the server before the registry is shared.
    pub fn set_history(&mut self, history: Arc<History>, window: Option<std::time::Duration>) {
        self.history = history;
        self.history_window = window;
    }

    /// The retention lanes backing past-replay.
    pub fn history(&self) -> &Arc<History> {
        &self.history
    }

    /// Record registry used for match-time metadata resolution.
    pub(crate) fn record_registry(&self) -> &Arc<RecordTypeRegistry> {
        &self.record_registry
    }

    /// Create an active query without attaching it to live dispatch.
    fn new_query(
        &self,
        settings: QuerySettings,
        compiled: CompiledQuery,
    ) -> std::sync::Arc<ActiveQuery> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let store = self.record_registry.store().clone();
        self.counters.c_query().inc();
        self.counters.g_query().inc();
        std::sync::Arc::new(ActiveQuery::new(
            id,
            settings,
            compiled,
            store,
            Arc::clone(&self.counters),
        ))
    }

    /// Register a new active query with the given settings and
    /// compiled predicate.
    pub(crate) fn register(
        &self,
        settings: QuerySettings,
        compiled: CompiledQuery,
    ) -> std::sync::Arc<ActiveQuery> {
        let query = self.new_query(settings, compiled);
        self.queries.write().unwrap().push(query.clone());
        query
    }

    /// Register a replaying query and capture its replay boundary
    /// atomically: the write lock excludes in-flight dispatches (which
    /// insert into the lanes and dispatch under the read lock), so
    /// every finalize is wholly before the watermark (replayed) or
    /// wholly after registration (live-pushed) - never both, never
    /// neither.
    pub(crate) fn register_replay(
        &self,
        settings: QuerySettings,
        compiled: CompiledQuery,
    ) -> (std::sync::Arc<ActiveQuery>, Option<Watermark>) {
        let query = self.new_query(settings, compiled);
        let mut queries = self.queries.write().unwrap();
        let watermark = self.history.watermark();
        queries.push(query.clone());
        (query, watermark)
    }

    /// Remove a query by ID. Called by the async delivery task when the query
    /// socket is closed.
    pub(crate) fn remove(&self, id: u64) {
        let mut queries = self.queries.write().unwrap();
        let before = queries.len();
        queries.retain(|q| q.id != id);
        if queries.len() < before {
            self.counters.g_query().dec();
        }
    }

    /// Push the per-trigger match dispatch loop. Filters active queries
    /// by `want_context`, batches them up to `MAX_QUERIES_PER_BATCH`,
    /// and lets the caller-supplied `evaluate` closure run the matcher
    /// over the populated set. Repeats until every eligible query has
    /// been admitted to a batch and evaluated.
    ///
    /// Holds a read lock for the duration of the push; match evaluation
    /// runs under the lock, which is acceptable because write contention
    /// (register/remove) is rare. `retain` inserts into the retention
    /// lane inside the same critical section, making lane content
    /// and dispatch atomic against `register_replay`'s boundary capture.
    fn push_eval<E>(&self, want_context: bool, retain: impl FnOnce(), mut evaluate: E)
    where
        E: FnMut(&mut EvalSet<'_, ActiveQuery>),
    {
        let queries = self.queries.read().unwrap();
        retain();
        let mut set = EvalSet::new();

        let mut idx = 0;
        loop {
            set.reset();
            while idx < queries.len() {
                let q = &queries[idx];
                if q.is_closed() || q.with_context != want_context {
                    idx += 1;
                    continue;
                }
                if !set.try_push(q.as_ref()) {
                    break;
                }
                idx += 1;
            }
            if set.is_empty() {
                break;
            }

            evaluate(&mut set);
        }
    }

    /// Per-transaction trigger: invoked once each transaction finalizes.
    /// Dispatches to all active queries opened without context whose
    /// compiled predicate matches `node`, then walks the record chain
    /// once per batch of up to `MAX_QUERIES_PER_BATCH` queries.
    pub(crate) fn push_finalized_transaction(&self, node: &LocalChainRef) {
        self.push_eval(
            false,
            || self.history.insert_single(node),
            |set| {
                set.evaluate_transaction(node.as_view(), |q, head| {
                    q.push_match(head, None);
                });
            },
        );
    }

    /// Per-tree trigger: invoked once every transaction in the tree has
    /// finalized. Dispatches to all active queries opened with context
    /// whose compiled predicate matches any transaction in the tree;
    /// each match carries a Tree-kind ref to the surrounding tree's
    /// root as context.
    pub(crate) fn push_completed_tree(&self, tree: &LocalTreeRef) {
        let tree_view = tree.as_view();
        self.push_eval(
            true,
            || self.history.insert_tree(tree),
            |set| {
                let mut on_hit = |q: &ActiveQuery, head: NodeView<'_, _, _>| {
                    q.push_match(head, Some(tree_view));
                };
                set.evaluate_tree(tree_view, &mut on_hit);
            },
        );
    }

    /// Open a new query: creates a socketpair, registers the query, and spawns
    /// an async delivery task. The cancel token ties the query's lifetime to
    /// the connection - when the connection closes, the token fires and the
    /// delivery task shuts down. The client has `hello_timeout` to open the
    /// query socket with its hello before the connection is faulted.
    pub(crate) fn open_query(
        self: &Arc<Self>,
        options: &protocol::QueryOptions,
        compiled: CompiledQuery,
        cancel: tokio_util::sync::CancellationToken,
        fault: Arc<ConnectionFault>,
        hello_timeout: Duration,
    ) -> Result<(OwnedFd, QuerySettings), std::io::Error> {
        let (server_stream, client_stream) = UnixStream::pair()?;

        let settings = QuerySettings {
            with_context: options.with_context,
            buffer_capacity: effective_capacity(options.buffer_capacity, self.max_buffer_capacity),
            replay: options.replay,
            history_window: self.history_window,
        };
        let (query, watermark) = match settings.replay {
            protocol::ReplayMode::Live => (self.register(settings, compiled), None),
            protocol::ReplayMode::PastThenLive => self.register_replay(settings, compiled),
            // Past-only queries replay and end; they never join live
            // dispatch, so their boundary needs no registration lock.
            protocol::ReplayMode::PastOnly => {
                (self.new_query(settings, compiled), self.history.watermark())
            }
        };
        let registry = Arc::clone(self);

        // The connection closes its copy of the client end as soon as
        // `QueryOpened` is sent; the delivery task holds this one until
        // the client's hello.
        let socket = QuerySocket {
            server_stream,
            client_fd: client_stream.try_clone()?.into(),
        };

        tokio::spawn(async move {
            query_delivery_task(
                query,
                registry,
                watermark,
                socket,
                hello_timeout,
                cancel,
                fault,
            )
            .await;
        });

        Ok((client_stream.into(), settings))
    }
}

/// Serialize a set of query matches into a wire-format batch frame.
fn encode_batch(
    matches: &[BufferedMatch],
    dropped: u64,
) -> Result<Vec<u8>, bincode::error::EncodeError> {
    let offers = matches
        .iter()
        .map(|m| protocol::QueryMatch {
            matched: AdoptionOffer {
                xid: m.matched_xid,
                idx: m.matched_idx,
                kind: RefKind::Chain,
            },
            context: m.context.map(|(xid, idx)| AdoptionOffer {
                xid,
                idx,
                kind: RefKind::Tree,
            }),
        })
        .collect();
    let frame = protocol::QueryStreamFrame::Batch(protocol::QueryMatchBatch {
        matches: offers,
        dropped,
    });
    bincode::serde::encode_to_vec(&frame, protocol::BINCODE_CONFIG)
}

/// Serialize the end-of-past marker frame.
fn encode_end_of_past(oldest_ms: Option<u64>) -> Result<Vec<u8>, bincode::error::EncodeError> {
    bincode::serde::encode_to_vec(
        &protocol::QueryStreamFrame::EndOfPast { oldest_ms },
        protocol::BINCODE_CONFIG,
    )
}

/// Millis-since-epoch timestamp of a node, matching the wire encoding
/// of `EndOfPast::oldest_ms`.
fn node_timestamp_ms<K: crate::node::RefKindMarker>(
    node: &crate::node::Ref<Arc<LocalStore>, K>,
) -> u64 {
    node.as_view()
        .timestamp()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Walk the retention lane from its oldest surviving entry to
/// `watermark`, evaluating the query against every retained entry and
/// shipping matches through the normal batch/ack flow. The cursor
/// clones one bounded chunk of refs at a time, so replay pinning is
/// capped at the chunk size regardless of traffic shape; an entry
/// evicted ahead of the cursor is simply gone (best-effort past).
/// Replay batches are never dropped - they are backpressured by the
/// ack flow instead.
///
/// Returns the wall-clock timestamp of the oldest replayed transaction
/// (`None` when the replay set was empty).
async fn replay_past(
    query: &Arc<ActiveQuery>,
    registry: &Arc<QueryRegistry>,
    watermark: Option<Watermark>,
    ship: &mut Shipping,
) -> Result<Option<u64>, End> {
    let Some(watermark) = watermark else {
        return Ok(None);
    };
    let history = registry.history();
    let store = registry.record_registry().store().clone();
    let chunk_size = query.capacity().max(1);
    let until = if query.with_context {
        watermark.trees
    } else {
        watermark.singles
    };
    let mut oldest_ms = None;
    let mut set = EvalSet::new();
    let mut cursor = 0u64;

    loop {
        // The chunk is the next batch, so it waits for its permit before
        // it is built.
        let permit = ship.take_permit().await?;

        // Collect this chunk's matches, mirroring the live dispatch
        // machinery so replay is indistinguishable from having been
        // subscribed all along. The chunk clones drop at the end of
        // the iteration; matched entries hold their own counters.
        let mut matches: Vec<BufferedMatch> = Vec::new();
        if query.with_context {
            let (next, chunk) = history.trees_chunk(cursor, until, chunk_size);
            if chunk.is_empty() {
                break;
            }
            if oldest_ms.is_none() {
                oldest_ms = chunk.first().map(node_timestamp_ms);
            }
            for tree in &chunk {
                set.reset();
                set.try_push(query.as_ref());
                let (root_xid, root_idx) = (tree.xid(), tree.idx());
                let mut on_hit = |_q: &ActiveQuery, head: NodeView<'_, _, Chain>| {
                    // SAFETY: the chunk clone pins the tree, proving
                    // both counters live; the incs are balanced by
                    // BufferedBatch::drop.
                    unsafe {
                        store.inc_chain(head.idx());
                        store.inc_tree(root_idx);
                    }
                    matches.push(BufferedMatch {
                        matched_xid: head.xid(),
                        matched_idx: head.idx(),
                        context: Some((root_xid, root_idx)),
                    });
                };
                set.evaluate_tree(tree.as_view(), &mut on_hit);
            }
            cursor = next;
        } else {
            let (next, chunk) = history.singles_chunk(cursor, until, chunk_size);
            if chunk.is_empty() {
                break;
            }
            if oldest_ms.is_none() {
                oldest_ms = chunk.first().map(node_timestamp_ms);
            }
            for node in &chunk {
                set.reset();
                set.try_push(query.as_ref());
                set.evaluate_transaction(node.as_view(), |_q, head| {
                    // SAFETY: the chunk clone pins the chain; the inc
                    // is balanced by BufferedBatch::drop.
                    unsafe { store.inc_chain(head.idx()) };
                    matches.push(BufferedMatch {
                        matched_xid: head.xid(),
                        matched_idx: head.idx(),
                        context: None,
                    });
                });
            }
            cursor = next;
        }

        // Ship the chunk's matches (at most chunk_size, one batch)
        // through the same in-flight/ack accounting as live batches.
        if !matches.is_empty() {
            let batch = BufferedBatch {
                matches,
                store: store.clone(),
            };
            ship.ship(batch, 0, permit).await?;
        }

        // Don't hog the runtime across a long replay.
        tokio::task::yield_now().await;
    }
    Ok(oldest_ms)
}

/// Feed the client: replay the past, then stream live matches until the
/// query ends, or for a past-only query return once the end-of-past
/// marker is written.
async fn produce(
    query: &Arc<ActiveQuery>,
    registry: &Arc<QueryRegistry>,
    watermark: Option<Watermark>,
    ship: &mut Shipping,
) -> Result<(), End> {
    if query.replay != protocol::ReplayMode::Live {
        let oldest_ms = replay_past(query, registry, watermark, ship).await?;
        let marker = encode_end_of_past(oldest_ms).map_err(DeliveryError::Encode)?;
        ship.send(marker).await?;
        if query.replay == protocol::ReplayMode::PastOnly {
            return Ok(());
        }
    }

    loop {
        // Hold the next batch's permit before draining, so a stalled
        // client leaves matches accumulating (and dropping) in the
        // buffer rather than in a fourth set held here.
        let permit = ship.take_permit().await?;

        // Drain matches from the accumulation buffer
        let (batch, dropped) = loop {
            if let Some(b) = query.drain() {
                break b;
            }
            // Nothing available - wait for notification or cancellation
            tokio::select! {
                biased;
                _ = ship.cancel.cancelled() => return Err(End::Cancelled),
                _ = query.notify.notified() => {}
            }
        };

        ship.ship(batch, dropped, permit).await?;
    }
}

/// The read half of the query socket, framed.
type ClientReader = FramedRead<ReadHalf<AsyncFdStream>, LengthDelimitedCodec>;

/// Read and decode the client's next frame, or why there is none.
async fn next_client_frame(
    reader: &mut ClientReader,
    cancel: &CancellationToken,
) -> Result<protocol::QueryClientFrame, End> {
    let frame = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(End::Cancelled),
        frame = reader.next() => frame,
    };
    let data = match frame {
        Some(Ok(data)) => data,
        Some(Err(e)) if peer_gone(&e) => return Err(End::PeerGone),
        // The codec rejected the client's frame, such as an oversize
        // length.
        Some(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
            return Err(DeliveryError::MalformedAck.into());
        }
        Some(Err(e)) => return Err(DeliveryError::Socket(e).into()),
        None => return Err(End::PeerGone),
    };
    bincode::serde::decode_from_slice(&data, protocol::CLIENT_MESSAGE_CONFIG)
        .map(|(frame, _)| frame)
        .map_err(|_| DeliveryError::MalformedAck.into())
}

/// Wait for the client's hello, which must be its first frame; see
/// [`protocol::QueryClientFrame::Hello`].
async fn await_hello(reader: &mut ClientReader, cancel: &CancellationToken) -> Result<(), End> {
    match next_client_frame(reader, cancel).await? {
        protocol::QueryClientFrame::Hello => Ok(()),
        protocol::QueryClientFrame::Ack => Err(DeliveryError::AckBeforeHello.into()),
    }
}

/// Read acks from the client, releasing the oldest in-flight batch on
/// each; resolves to why no more acks are coming.
async fn read_acks(
    mut reader: ClientReader,
    in_flight: Arc<Mutex<VecDeque<SentBatch>>>,
    ack_notify: Arc<Notify>,
    cancel: CancellationToken,
) -> End {
    loop {
        match next_client_frame(&mut reader, &cancel).await {
            Ok(protocol::QueryClientFrame::Ack) => {
                // Release the oldest batch's refs
                in_flight.lock().unwrap().pop_front();
                ack_notify.notify_one();
            }
            Ok(protocol::QueryClientFrame::Hello) => return DeliveryError::RepeatedHello.into(),
            Err(end) => return end,
        }
    }
}

/// The reader task's end, with a panic as a fault.
fn reader_end(joined: Result<End, tokio::task::JoinError>) -> End {
    joined.unwrap_or_else(|e| {
        if e.is_panic() {
            DeliveryError::ReaderPanicked(e).into()
        } else {
            End::Cancelled
        }
    })
}

/// Run a query's delivery to its end: production here, acks on the
/// reader task, and whichever stops first decides. Once production
/// completes, the socket stays open until the client has released
/// every in-flight batch, since the server's hold on their nodes is
/// the only one there is.
async fn deliver(
    query: &Arc<ActiveQuery>,
    registry: &Arc<QueryRegistry>,
    watermark: Option<Watermark>,
    ship: &mut Shipping,
    reader_task: &mut Fuse<JoinHandle<End>>,
    ack_notify: &Notify,
) -> Result<(), End> {
    tokio::select! {
        biased;
        joined = &mut *reader_task => return Err(reader_end(joined)),
        result = produce(query, registry, watermark, ship) => result?,
    }

    loop {
        let notified = ack_notify.notified();
        if ship.in_flight.lock().unwrap().is_empty() {
            return Ok(());
        }
        tokio::select! {
            biased;
            _ = ship.cancel.cancelled() => return Err(End::Cancelled),
            joined = &mut *reader_task => return Err(reader_end(joined)),
            _ = notified => {}
        }
    }
}

/// A query's socketpair as handed to the delivery task: the server's
/// end, which it reads and writes, and a reference to the client's end,
/// held until the client's hello proves the passed fd has landed; see
/// [`protocol::QueryClientFrame::Hello`].
struct QuerySocket {
    server_stream: UnixStream,
    client_fd: OwnedFd,
}

/// Log or report a delivery's end. A fault is raised on the connection,
/// and then we wait to be cancelled so the socket stays open until the
/// connection has written the reason.
async fn report_end(
    query: &ActiveQuery,
    fault: &ConnectionFault,
    cancel: &CancellationToken,
    end: &Result<(), End>,
) {
    match end {
        Ok(()) | Err(End::Cancelled) => {}
        Err(End::PeerGone) => debug!("query {}: client went away", query.id),
        Err(End::Fault(e)) => {
            fault.raise(
                DisconnectReason::from(e),
                format!("query {}: {e}", query.id),
            );
            cancel.cancelled().await;
        }
    }
}

/// Async delivery task for a single query. Production runs on this task
/// and acks on a spawned reader, so a write blocked on a full socket
/// never stalls ack processing.
///
/// Delivery is triple-buffered: matches accumulate in the query's
/// buffer while at most `MAX_UNACKED_BATCHES` batches are out unacked,
/// one on the wire and one as the client's active set. The drainer
/// takes a permit before it drains, so a client that stops acking
/// leaves the server holding exactly those two batches plus one
/// accumulation buffer, and anything beyond that is dropped.
///
/// The client's hello comes before anything else: nothing is written and
/// no ack is read until the client has proven it holds the passed fd, and
/// our reference to the client's end is dropped the moment it has. The
/// wait is the one place the reader cannot see the peer go away, since we
/// hold the client end ourselves, so a client that never says hello is
/// faulted after `hello_timeout` rather than left as a live query until
/// its connection closes.
async fn query_delivery_task(
    query: Arc<ActiveQuery>,
    registry: Arc<QueryRegistry>,
    watermark: Option<Watermark>,
    socket: QuerySocket,
    hello_timeout: Duration,
    cancel: CancellationToken,
    fault: Arc<ConnectionFault>,
) {
    socket.server_stream.set_nonblocking(true).unwrap();
    // AsyncFdStream sends with NOSIGNAL_SEND_FLAGS, vectored writes too.
    let server_stream = tokio::net::UnixStream::from_std(socket.server_stream)
        .and_then(AsyncFdStream::new)
        .expect("the delivery task runs on the server's runtime");
    let (read_half, write_half) = tokio::io::split(server_stream);
    // Acks come from the client and stay under the control-channel cap;
    // batches go out under the server message cap.
    let mut reader = FramedRead::new(
        read_half,
        LengthDelimitedCodec::builder()
            .max_frame_length(protocol::MAX_MESSAGE_SIZE)
            .new_codec(),
    );
    let writer = FramedWrite::new(
        write_half,
        LengthDelimitedCodec::builder()
            .max_frame_length(protocol::MAX_SERVER_MESSAGE_SIZE)
            .new_codec(),
    );

    let hello = match tokio::time::timeout(hello_timeout, await_hello(&mut reader, &cancel)).await {
        Ok(hello) => hello,
        Err(_) => Err(DeliveryError::HelloTimeout(hello_timeout).into()),
    };
    drop(socket.client_fd);
    if let Err(end) = hello {
        report_end(&query, &fault, &cancel, &Err(end)).await;
        cancel.cancel();
        query.mark_closed();
        registry.remove(query.id);
        return;
    }

    // In-flight batches: shipping pushes, the reader pops on each ack.
    // Each entry keeps its matches' per-node counters alive and holds
    // its permit until the client acks that batch.
    let in_flight = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_UNACKED_BATCHES)));
    // Ack progress signal for the wait after production completes.
    let ack_notify = Arc::new(Notify::new());

    let mut reader_task = tokio::spawn(read_acks(
        reader,
        Arc::clone(&in_flight),
        Arc::clone(&ack_notify),
        cancel.clone(),
    ))
    .fuse();
    let mut ship = Shipping {
        writer,
        in_flight,
        unacked: Arc::new(Semaphore::new(MAX_UNACKED_BATCHES)),
        cancel: cancel.clone(),
    };

    let end = deliver(
        &query,
        &registry,
        watermark,
        &mut ship,
        &mut reader_task,
        &ack_notify,
    )
    .await;
    report_end(&query, &fault, &cancel, &end).await;

    // Teardown: cancel the reader and drop both halves of the socket.
    cancel.cancel();
    drop(ship);
    if !reader_task.is_terminated()
        && let End::Fault(e) = reader_end((&mut reader_task).await)
    {
        fault.raise(
            DisconnectReason::from(&e),
            format!("query {}: {e}", query.id),
        );
    }

    query.mark_closed();
    registry.remove(query.id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::local::LocalStore;
    use crate::query::MAX_QUERIES_PER_BATCH;

    fn test_registry() -> Arc<RecordTypeRegistry> {
        let store = LocalStore::new(65536, 4096);
        Arc::new(RecordTypeRegistry::new(store).unwrap())
    }

    fn match_all(store: &dyn crate::registry::SchemaRegistry) -> CompiledQuery {
        crate::query::compile("", store).expect("empty query compiles cleanly")
    }

    #[test]
    fn counters_follow_query_lifecycle() {
        let rr = test_registry();
        let registry = QueryRegistry::new(1024, Arc::clone(&rr));
        let counters = Arc::clone(registry.counters());

        let q1 = registry.register(QuerySettings::default(), match_all(&*rr));
        let (q2, _) = registry.register_replay(QuerySettings::default(), match_all(&*rr));
        assert_eq!(counters.c_query().get(), 2);
        assert_eq!(counters.g_query().get(), 2);

        registry.remove(q1.id);
        // Removing an unknown id is a no-op for the gauge.
        registry.remove(q1.id);
        assert_eq!(counters.g_query().get(), 1);
        registry.remove(q2.id);
        assert_eq!(counters.g_query().get(), 0);
        assert_eq!(counters.c_query().get(), 2);
    }

    #[test]
    fn register_and_remove() {
        let rr = test_registry();
        let registry = QueryRegistry::new(1024, Arc::clone(&rr));
        let q1 = registry.register(
            QuerySettings {
                with_context: false,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(rr.as_ref()),
        );
        let q2 = registry.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(rr.as_ref()),
        );

        assert_eq!(registry.queries.read().unwrap().len(), 2);

        registry.remove(q1.id);
        assert_eq!(registry.queries.read().unwrap().len(), 1);
        assert_eq!(registry.queries.read().unwrap()[0].id, q2.id);

        registry.remove(q2.id);
        assert_eq!(registry.queries.read().unwrap().len(), 0);
    }

    #[test]
    fn push_and_drain() {
        let rr = test_registry();
        let registry = QueryRegistry::new(1024, Arc::clone(&rr));
        let query = registry.register(
            QuerySettings {
                with_context: false,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(rr.as_ref()),
        );

        // No matches yet
        assert!(query.drain().is_none());
    }

    #[test]
    fn closed_query_skipped() {
        let rr = test_registry();
        let registry = QueryRegistry::new(1024, Arc::clone(&rr));
        let query = registry.register(
            QuerySettings {
                with_context: false,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(rr.as_ref()),
        );
        query.mark_closed();

        assert!(query.is_closed());
    }

    #[test]
    fn buffer_capacity_drops() {
        use crate::format::Xid;

        let store = LocalStore::new(32768, 4096);
        let rr = RecordTypeRegistry::new(store.clone()).unwrap();
        let query = ActiveQuery::new(
            1,
            QuerySettings {
                with_context: false,
                buffer_capacity: 2,
                ..Default::default()
            },
            match_all(&rr),
            store.clone(),
            Arc::new(ServerCounters::new_local()),
        );

        // Push 3 matches into a capacity-2 buffer. The third push must become a
        // dropped increment, not a buffer entry. Keep the test-side node refs
        // alive across the pushes so push_match's per-node bumps see live
        // refcounts.
        let nodes: Vec<_> = (1..=3u64)
            .map(|i| {
                store
                    .new_node(Xid::new(i).unwrap(), 0)
                    .unwrap()
                    .into_tree_node()
                    .as_chain()
            })
            .collect();
        for node in &nodes {
            query.push_match(node.as_view(), None);
        }

        let (matches, dropped) = query.drain().expect("matches");
        assert_eq!(matches.len(), 2, "buffer holds at most `capacity` items");
        assert_eq!(dropped, 1, "third push should have incremented dropped");
        assert_eq!(query.counters.c_query_match_dropped().get(), 1);
        drop(matches); // release the refs now so the next batch is observable

        // After drain the dropped counter resets and pushes resume normally.
        let node = store
            .new_node(Xid::new(100).unwrap(), 0)
            .unwrap()
            .into_tree_node()
            .as_chain();
        query.push_match(node.as_view(), None);
        let (matches, dropped) = query.drain().expect("matches");
        assert_eq!(matches.len(), 1);
        assert_eq!(dropped, 0, "drain must reset the dropped counter");
    }

    #[test]
    fn effective_capacity_clamps_hint() {
        assert_eq!(effective_capacity(Some(500), 100), 100);
        assert_eq!(effective_capacity(Some(50), 100), 50);
        assert_eq!(effective_capacity(None, 100), 100);
        assert_eq!(effective_capacity(Some(0), 100), 0);
        assert_eq!(effective_capacity(Some(u32::MAX), 1024), 1024);
    }

    #[test]
    fn encode_batch_preserves_dropped_count() {
        // Wire-level check: encode_batch surfaces the `dropped` field so that
        // clients can observe server-side buffer overflow in the subsequent
        // batch.
        let bytes = encode_batch(&[], 42).unwrap();
        let (frame, _): (protocol::QueryStreamFrame, _) =
            bincode::serde::decode_from_slice(&bytes, protocol::BINCODE_CONFIG).unwrap();
        let protocol::QueryStreamFrame::Batch(decoded) = frame else {
            panic!("expected a batch frame");
        };
        assert_eq!(decoded.dropped, 42);
        assert!(decoded.matches.is_empty());
    }

    #[test]
    fn register_replay_captures_the_boundary() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, _bar, _baz) = matcher_fixture();
        let mut qreg = QueryRegistry::new(1024, Arc::clone(&rr));
        qreg.set_history(Arc::new(History::new(4, 0)), None);
        let qreg = Arc::new(qreg);

        // Two finalized transactions enter the lanes before the query.
        for i in 1..=2u64 {
            let mut tx =
                TransactionMut::new_root(Xid::new(i).unwrap(), 0, store.clone(), qreg.clone())
                    .unwrap();
            tx.channel_mut().write(foo, b"a").unwrap();
        }

        let (_query, watermark) = qreg.register_replay(
            QuerySettings {
                with_context: false,
                buffer_capacity: 1024,
                ..Default::default()
            },
            compile("foo", &rr),
        );
        let w = watermark.expect("history is enabled");
        assert_eq!(w.singles, 2, "both transactions sit below the watermark");
        assert_eq!(w.trees, 2, "both roots completed their trees");

        // A transaction landing after the capture sits beyond it.
        {
            let mut tx =
                TransactionMut::new_root(Xid::new(3).unwrap(), 0, store.clone(), qreg.clone())
                    .unwrap();
            tx.channel_mut().write(foo, b"a").unwrap();
        }
        let now = qreg.history().watermark().unwrap();
        assert_eq!(now.singles, 3);
        assert_eq!(w.singles, 2, "the captured boundary must not move");
    }

    #[test]
    fn encode_end_of_past_roundtrips_oldest() {
        for oldest_ms in [None, Some(1_700_000_000_000u64)] {
            let bytes = encode_end_of_past(oldest_ms).unwrap();
            let (frame, _): (protocol::QueryStreamFrame, _) =
                bincode::serde::decode_from_slice(&bytes, protocol::BINCODE_CONFIG).unwrap();
            let protocol::QueryStreamFrame::EndOfPast { oldest_ms: got } = frame else {
                panic!("expected an end-of-past frame");
            };
            assert_eq!(got, oldest_ms);
        }
    }

    // --- Matcher tests -----------------------------------------------------

    fn compile(expr: &str, rr: &RecordTypeRegistry) -> CompiledQuery {
        crate::query::compile(expr, rr).unwrap_or_else(|e| {
            panic!(
                "test expression {expr:?} failed to compile:\n{}",
                e.render_plain()
            )
        })
    }

    /// Evaluate one compiled query against a finished transaction the way
    /// the registry does, through an `EvalSet`.
    fn matches(cq: &CompiledQuery, head: &LocalChainRef) -> bool {
        let mut set = EvalSet::new();
        assert!(set.try_push(cq));
        let mut hit = false;
        set.evaluate_transaction(head.as_view(), |_, _| hit = true);
        hit
    }

    /// Build a store + record registry + three registered tag ids: (foo, bar, baz).
    fn matcher_fixture() -> (
        crate::node::local::LocalStoreHandle,
        Arc<RecordTypeRegistry>,
        crate::format::RecordId,
        crate::format::RecordId,
        crate::format::RecordId,
    ) {
        use crate::registry::RecordSpec;
        let store = LocalStore::new(65536, 4096);
        let rr = Arc::new(RecordTypeRegistry::new(store.clone()).unwrap());
        let foo = rr.register(RecordSpec::new("foo")).unwrap().id();
        let bar = rr.register(RecordSpec::new("bar")).unwrap().id();
        let baz = rr.register(RecordSpec::new("baz")).unwrap().id();
        (store, rr, foo, bar, baz)
    }

    #[test]
    fn or_matches_a_later_record() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        let mut tx =
            TransactionMut::new_root(Xid::new(1).unwrap(), 0, store.clone(), qreg).unwrap();
        tx.channel_mut().write(foo, b"a").unwrap();
        tx.channel_mut().write(bar, b"b").unwrap();
        let head = tx.channel_mut().head();

        // "bar" appears as the second record - OR semantics should match.
        let cq = compile("bar", &rr);
        assert!(matches(&cq, &head));

        // "foo" appears as the first record - matches too.
        let cq = compile("foo", &rr);
        assert!(matches(&cq, &head));
    }

    #[test]
    fn absent_record_does_not_match() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        let mut tx =
            TransactionMut::new_root(Xid::new(1).unwrap(), 0, store.clone(), qreg).unwrap();
        tx.channel_mut().write(foo, b"a").unwrap();
        tx.channel_mut().write(bar, b"b").unwrap();
        let head = tx.channel_mut().head();

        // "baz" is registered but absent from the transaction.
        let cq = compile("baz", &rr);
        assert!(!matches(&cq, &head));
    }

    #[test]
    fn match_all_matches_empty_transaction() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, _foo, _bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        // Empty transaction: allocate a root but never write any records.
        let tx = TransactionMut::new_root(Xid::new(1).unwrap(), 0, store.clone(), qreg).unwrap();
        // head() borrows &mut Channel, so take it via a fresh clone of the head.
        // Using a trick: drop-on-return leaks the tx; we want to inspect its head
        // without dropping. Use a Box to keep it alive and grab the head.
        let mut tx = tx;
        let head = tx.channel_mut().head();

        let cq = compile("", &rr);
        assert!(
            matches(&cq, &head),
            "MatchAll must match an empty transaction"
        );
    }

    #[test]
    fn and_matches_across_records() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        let mut tx =
            TransactionMut::new_root(Xid::new(1).unwrap(), 0, store.clone(), qreg).unwrap();
        tx.channel_mut().write(foo, b"a").unwrap();
        tx.channel_mut().write(bar, b"b").unwrap();
        let head = tx.channel_mut().head();

        let cq = compile("foo and bar", &rr);
        assert!(matches(&cq, &head));
    }

    #[test]
    fn or_matches_when_either_is_present() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, _bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        let mut tx =
            TransactionMut::new_root(Xid::new(1).unwrap(), 0, store.clone(), qreg).unwrap();
        tx.channel_mut().write(foo, b"a").unwrap();
        let head = tx.channel_mut().head();

        // "baz or foo" matches because foo is present.
        let cq = compile("baz or foo", &rr);
        assert!(matches(&cq, &head));

        // "baz or bar" does not match - neither is present.
        let cq = compile("baz or bar", &rr);
        assert!(!matches(&cq, &head));
    }

    #[test]
    fn push_finalized_gates_on_matcher() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, _bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        // Two queries: one matches, one doesn't.
        let q_foo = qreg.register(
            QuerySettings {
                with_context: false,
                buffer_capacity: 1024,
                ..Default::default()
            },
            compile("foo", &rr),
        );
        let q_baz = qreg.register(
            QuerySettings {
                with_context: false,
                buffer_capacity: 1024,
                ..Default::default()
            },
            compile("baz", &rr),
        );

        {
            let mut tx =
                TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, qreg.clone()).unwrap();
            tx.channel_mut().write(foo, b"a").unwrap();
        }

        let (matches, _) = q_foo.drain().expect("matches");
        assert_eq!(matches.len(), 1, "q_foo should have matched");
        assert!(q_baz.drain().is_none(), "q_baz should not have matched");
    }

    #[test]
    fn push_finalized_handles_more_queries_than_one_batch() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, _bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        // Register MAX_QUERIES_PER_BATCH + 1 queries without context
        // that all match the same predicate, forcing two batch rounds
        // inside the chain walk. Every query must still observe the
        // match.
        let n = MAX_QUERIES_PER_BATCH + 1;
        let queries: Vec<_> = (0..n)
            .map(|_| {
                qreg.register(
                    QuerySettings {
                        with_context: false,
                        buffer_capacity: 1024,
                        ..Default::default()
                    },
                    compile("foo", &rr),
                )
            })
            .collect();

        {
            let mut tx =
                TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, qreg.clone()).unwrap();
            tx.channel_mut().write(foo, b"a").unwrap();
        }

        for (i, q) in queries.iter().enumerate() {
            let (matches, _) = q.drain().expect("matches");
            assert_eq!(matches.len(), 1, "query {i} should have matched once");
        }
    }

    #[test]
    fn push_completed_tree_carries_matched_transaction_identity() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        // Query with context that matches "bar" - written only in
        // the child.
        let q_bar = qreg.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            compile("bar", &rr),
        );

        let root_xid = Xid::new(10).unwrap();
        let child_xid = Xid::new(11).unwrap();
        {
            let mut root = TransactionMut::new_root(root_xid, 0, store, qreg.clone()).unwrap();
            root.channel_mut().write(foo, b"parent").unwrap();
            let mut child = root.spawn_child(child_xid, root.level() + 1).unwrap();
            child.channel_mut().write(bar, b"child").unwrap();
        }

        let (matches, _) = q_bar.drain().expect("matches");
        assert_eq!(matches.len(), 1, "tree should match once");
        let m = &matches[0];
        assert_eq!(
            m.matched_xid, child_xid,
            "matched xid should identify the child that satisfied the predicate, not the root"
        );
        let (context_xid, _context_idx) = m
            .context
            .expect("match with context must carry a context tree");
        assert_eq!(
            context_xid, root_xid,
            "context tree xid should be the root's"
        );
    }

    #[test]
    fn push_completed_tree_gates_on_matcher_across_subtree() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        // Queries with context: one matches a record written in the
        // child, the other never matches anything in the tree.
        let q_bar = qreg.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            compile("bar", &rr),
        );
        let q_baz = qreg.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            compile("baz", &rr),
        );

        {
            let mut root =
                TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, qreg.clone()).unwrap();
            root.channel_mut().write(foo, b"parent").unwrap();
            let mut child = root
                .spawn_child(Xid::new(2).unwrap(), root.level() + 1)
                .unwrap();
            child.channel_mut().write(bar, b"child").unwrap();
            // Drop order: root then child - both need to complete before the
            // tree push fires. Dropping in this scope order: child first (end
            // of scope), then root. Actually this scope drops in reverse
            // declaration: `child` drops first, then `root`.
        }

        let (matches, _) = q_bar.drain().expect("matches");
        assert_eq!(matches.len(), 1, "tree should match on child record");
        assert!(q_baz.drain().is_none(), "tree should not match absent tag");
    }

    #[test]
    fn push_completed_tree_handles_more_queries_than_one_batch() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        // Register MAX_QUERIES_PER_BATCH + 1 queries with context
        // that all match a record in the child transaction, forcing
        // two batch
        // rounds and exercising per-transaction ctx reset across the
        // DFS walk.
        let n = MAX_QUERIES_PER_BATCH + 1;
        let queries: Vec<_> = (0..n)
            .map(|_| {
                qreg.register(
                    QuerySettings {
                        with_context: true,
                        buffer_capacity: 1024,
                        ..Default::default()
                    },
                    compile("bar", &rr),
                )
            })
            .collect();

        {
            let mut root =
                TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, qreg.clone()).unwrap();
            root.channel_mut().write(foo, b"parent").unwrap();
            let mut child = root
                .spawn_child(Xid::new(2).unwrap(), root.level() + 1)
                .unwrap();
            child.channel_mut().write(bar, b"child").unwrap();
        }

        for (i, q) in queries.iter().enumerate() {
            let (matches, _) = q.drain().expect("matches");
            assert_eq!(
                matches.len(),
                1,
                "query with context #{i} should have matched once"
            );
        }
    }

    #[test]
    fn and_fails_with_one_operand_absent() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, _bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        // Transaction has only `foo` - `foo and bar` must be false because
        // `bar` is absent.
        let mut tx =
            TransactionMut::new_root(Xid::new(1).unwrap(), 0, store.clone(), qreg).unwrap();
        tx.channel_mut().write(foo, b"a").unwrap();
        let head = tx.channel_mut().head();

        let cq = compile("foo and bar", &rr);
        assert!(!matches(&cq, &head));
    }

    #[test]
    fn not_matches_an_absent_record() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, _foo, bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        // Transaction has only `bar` - `not foo` must be true because no
        // `foo` record was observed.
        let mut tx =
            TransactionMut::new_root(Xid::new(1).unwrap(), 0, store.clone(), qreg).unwrap();
        tx.channel_mut().write(bar, b"b").unwrap();
        let head = tx.channel_mut().head();

        let cq = compile("not foo", &rr);
        assert!(matches(&cq, &head));

        // Now write a `foo` and the same query becomes false.
        let (store2, rr2, foo2, _, _) = matcher_fixture();
        let qreg2 = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr2)));
        let mut tx2 = TransactionMut::new_root(Xid::new(2).unwrap(), 0, store2, qreg2).unwrap();
        tx2.channel_mut().write(foo2, b"a").unwrap();
        let head2 = tx2.channel_mut().head();
        let cq2 = compile("not foo", &rr2);
        assert!(!matches(&cq2, &head2));
    }

    #[test]
    fn tree_match_unit_is_per_transaction() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        // Tree where root has only `foo`, child has only `bar`.
        // Match unit is per-transaction: `foo and bar` requires *one*
        // transaction to contain both records, and neither does.
        let q = qreg.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            compile("foo and bar", &rr),
        );

        {
            let mut root =
                TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, qreg.clone()).unwrap();
            root.channel_mut().write(foo, b"parent").unwrap();
            let mut child = root
                .spawn_child(Xid::new(2).unwrap(), root.level() + 1)
                .unwrap();
            child.channel_mut().write(bar, b"child").unwrap();
        }

        assert!(
            q.drain().is_none(),
            "no transaction in the tree contains both `foo` and `bar`"
        );
    }

    #[test]
    fn tree_matches_when_any_transaction_matches() {
        use crate::format::Xid;
        use crate::transaction::TransactionMut;

        let (store, rr, foo, bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        // Tree where the child transaction satisfies `foo and bar` on its
        // own. The whole tree matches; the root contributes nothing.
        let q = qreg.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            compile("foo and bar", &rr),
        );

        {
            let mut root =
                TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, qreg.clone()).unwrap();
            // Root has neither.
            let mut child = root
                .spawn_child(Xid::new(2).unwrap(), root.level() + 1)
                .unwrap();
            child.channel_mut().write(foo, b"a").unwrap();
            child.channel_mut().write(bar, b"b").unwrap();
        }

        let (matches, _) = q.drain().expect("matches");
        assert_eq!(
            matches.len(),
            1,
            "child transaction satisfies the predicate"
        );
    }

    #[test]
    fn tree_walk_finds_children_on_non_head_chain_nodes() {
        // Linked children can hang off any node in a transaction's
        // chain, not just the head: NodeMut::new_linked attaches the
        // link to whichever node is the chain tip when it's called.
        // EvalSet::evaluate_tree must enumerate links across the whole chain.
        // Build a 2-node root chain where the matching child hangs
        // off the *tail*; without the chain-spanning link walk it
        // would never be inspected.
        use crate::format::Xid;

        let (store, rr, foo, _bar, _baz) = matcher_fixture();
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));

        let q = qreg.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            compile("foo", &rr),
        );

        let tree = {
            let mut head = store.new_node(Xid::new(1).unwrap(), 0).unwrap();
            let mut tail = head.append_node().unwrap();
            let mut tail_child = tail
                .new_linked(Xid::new(2).unwrap(), tail.level() + 1)
                .unwrap();
            tail_child.add_record(foo, b"x").unwrap();
            let _tail_child_tree = tail_child.into_tree_node();
            let tree = head.into_tree_node();
            drop(tail);
            tree
        };
        qreg.push_completed_tree(&tree);

        let (matches, _) = q.drain().expect("matches");
        assert_eq!(
            matches.len(),
            1,
            "child linked from a non-head chain node must be enumerated"
        );
    }

    #[test]
    fn once_does_not_break_tree_semantics() {
        use crate::format::Xid;
        use crate::registry::RecordSpec;
        use crate::transaction::TransactionMut;

        // Each transaction has its own `start` record (declared `once`).
        // A query gating on `start[kind] == 2` must still match the tree
        // when *some* transaction's start has kind=2, even if another
        // transaction's start fails the comparison.
        let store = crate::node::local::LocalStore::new(65536, 4096);
        let rr = Arc::new(RecordTypeRegistry::new(store.clone()).unwrap());
        let start_meta = rr
            .register(RecordSpec::new("start").format("%u8:kind").once())
            .unwrap();
        let start = start_meta.schema.id;
        let qreg = Arc::new(QueryRegistry::new(1024, Arc::clone(&rr)));
        let q = qreg.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            compile("start[kind] == 2", &rr),
        );

        {
            let mut root =
                TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, qreg.clone()).unwrap();
            // Root's start: kind=1 (does not satisfy)
            root.channel_mut().write(start, &[1u8]).unwrap();
            let mut child = root
                .spawn_child(Xid::new(2).unwrap(), root.level() + 1)
                .unwrap();
            // Child's start: kind=2 (satisfies)
            child.channel_mut().write(start, &[2u8]).unwrap();
        }

        let (matches, _) = q.drain().expect("matches");
        assert_eq!(
            matches.len(),
            1,
            "tree must match because the child transaction satisfies the once-leaf"
        );
    }

    // --- The client side of the query socket: hello, then acks. ---

    /// A framed client frame as the client would write it.
    fn client_frame(frame: &protocol::QueryClientFrame) -> Vec<u8> {
        let body = bincode::serde::encode_to_vec(frame, protocol::BINCODE_CONFIG).unwrap();
        let mut out = (body.len() as u32).to_be_bytes().to_vec();
        out.extend(body);
        out
    }

    /// A framed reader on the server end of a fresh socketpair, with the
    /// test's client end to write to.
    fn client_reader() -> (UnixStream, ClientReader) {
        let (server_end, client_end) = UnixStream::pair().unwrap();
        server_end.set_nonblocking(true).unwrap();
        let server_end = tokio::net::UnixStream::from_std(server_end)
            .and_then(AsyncFdStream::new)
            .unwrap();
        let (read_half, _write_half) = tokio::io::split(server_end);
        let reader = FramedRead::new(
            read_half,
            LengthDelimitedCodec::builder()
                .max_frame_length(protocol::MAX_MESSAGE_SIZE)
                .new_codec(),
        );
        (client_end, reader)
    }

    #[tokio::test]
    async fn hello_opens_the_query_socket() {
        use std::io::Write;
        let (mut client_end, mut reader) = client_reader();
        client_end
            .write_all(&client_frame(&protocol::QueryClientFrame::Hello))
            .unwrap();
        let hello = await_hello(&mut reader, &CancellationToken::new()).await;
        assert!(hello.is_ok());
    }

    #[tokio::test]
    async fn ack_before_hello_is_a_fault() {
        use std::io::Write;
        let (mut client_end, mut reader) = client_reader();
        client_end
            .write_all(&client_frame(&protocol::QueryClientFrame::Ack))
            .unwrap();
        let hello = await_hello(&mut reader, &CancellationToken::new()).await;
        assert!(matches!(
            hello,
            Err(End::Fault(DeliveryError::AckBeforeHello))
        ));
    }

    #[tokio::test]
    async fn repeated_hello_is_a_fault() {
        use std::io::Write;
        let (mut client_end, reader) = client_reader();
        client_end
            .write_all(&client_frame(&protocol::QueryClientFrame::Hello))
            .unwrap();
        let end = read_acks(
            reader,
            Arc::new(Mutex::new(VecDeque::new())),
            Arc::new(Notify::new()),
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(end, End::Fault(DeliveryError::RepeatedHello)));
    }
}
