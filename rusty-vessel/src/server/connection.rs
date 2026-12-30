// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::collections::HashMap;
use std::io::{PipeWriter, pipe};
use std::os::fd::AsFd;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use log::warn;

use tokio::net::UnixStream;
use tokio::time::{Duration, Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use tokio_util::codec::{Framed, LinesCodec, LinesCodecError};

use futures::{SinkExt, StreamExt};

use thiserror::Error;

use crate::channel::{ChannelCategory, ChannelPattern, Published};
use crate::format::{ConnectionSlot, DisconnectReason, NodeIdx};
use crate::node::local::LocalStoreHandle;
use crate::node::{Chain, Ref, RefKindMarker, StoreBase, StoreOp};
use crate::protocol::*;
use crate::transfer_fd::TransferFd;

use super::ServerContext;
use super::io::{AsyncFdStream, AsyncMessageStream};

// ---------------------------------------------------------------------------
// RefTracker - tracks refs handed to a remote client
// ---------------------------------------------------------------------------

struct RefTracker {
    store: LocalStoreHandle,
    refs: HashMap<(NodeIdx, RefKind), u32>,
    connection_id: u64,
}

impl RefTracker {
    fn new(store: LocalStoreHandle, connection_id: u64) -> Self {
        Self {
            store,
            refs: HashMap::new(),
            connection_id,
        }
    }

    /// Consume a ref and track it. Returns an AdoptionOffer for the client.
    /// The ref's existing refcount is transferred into the tracker - no
    /// additional inc/dec.
    fn track<S: StoreOp, K: RefKindMarker>(&mut self, r: Ref<S, K>) -> AdoptionOffer {
        let xid = r.xid();
        let idx = r.idx();
        let kind = K::KIND;
        std::mem::forget(r);
        *self.refs.entry((idx, kind)).or_insert(0) += 1;
        AdoptionOffer { xid, idx, kind }
    }

    fn release(&mut self, idx: NodeIdx, kind: RefKind) -> Result<(), ConnectionError> {
        let key = (idx, kind);
        let Some(count) = self.refs.get_mut(&key) else {
            warn!(
                "connection {}: release of untracked ref {:?}",
                self.connection_id, key
            );
            return Err(ConnectionError::RefCountViolation);
        };

        match kind {
            RefKind::Chain => unsafe { self.store.dec_chain(idx) },
            RefKind::Tree => unsafe { self.store.dec_tree(idx) },
        }

        *count -= 1;
        if *count == 0 {
            self.refs.remove(&key);
        }
        Ok(())
    }

    fn transfer(
        &mut self,
        from: NodeIdx,
        to: NodeIdx,
        kind: RefKind,
        release: bool,
    ) -> Result<(), ConnectionError> {
        let from_key = (from, kind);

        if !self.refs.contains_key(&from_key) {
            warn!(
                "connection {}: transfer from untracked ref {:?}",
                self.connection_id, from_key
            );
            return Err(ConnectionError::RefCountViolation);
        }

        // Walk the chain from `from` to verify `to` is reachable
        let mut cursor = from;
        let reachable = loop {
            if cursor == to {
                break true;
            }
            let header = unsafe { self.store.node_header(cursor).as_ref() };
            match header.next.load(std::sync::atomic::Ordering::Acquire) {
                Some(next) => cursor = next,
                None => break false,
            }
        };

        if !reachable {
            warn!(
                "connection {}: transfer target {:?} not reachable from {:?}",
                self.connection_id, to, from
            );
            return Err(ConnectionError::RefCountViolation);
        }

        // Perform the refcount operations
        match kind {
            RefKind::Chain => unsafe { self.store.inc_chain(to) },
            RefKind::Tree => unsafe { self.store.inc_tree(to) },
        }
        if release {
            match kind {
                RefKind::Chain => unsafe { self.store.dec_chain(from) },
                RefKind::Tree => unsafe { self.store.dec_tree(from) },
            }
        }

        // Update tracking
        let to_key = (to, kind);
        *self.refs.entry(to_key).or_insert(0) += 1;
        if release {
            let count = self.refs.get_mut(&from_key).unwrap();
            *count -= 1;
            if *count == 0 {
                self.refs.remove(&from_key);
            }
        }

        Ok(())
    }
}

impl Drop for RefTracker {
    fn drop(&mut self) {
        for ((idx, kind), count) in self.refs.drain() {
            for _ in 0..count {
                match kind {
                    RefKind::Chain => unsafe { self.store.dec_chain(idx) },
                    RefKind::Tree => unsafe { self.store.dec_tree(idx) },
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tripwire - server-initiated client kill
// ---------------------------------------------------------------------------

/// Handle for tripping a client connection.
///
/// When [`trip()`](Self::trip) is called, the `Tripwire` disconnect reason and
/// an optional message are written to the connection's shared-memory slot, and
/// the pipe writer is closed. If the client has armed its tripwire, this
/// delivers SIGIO and causes the client process to abort.
///
/// Owned by `ConnectionInfo` and must not outlive the connection - the slot
/// pointer becomes invalid once the connection's slot is freed.
pub struct Tripwire {
    slot: NonNull<ConnectionSlot>,
    pipe: Option<PipeWriter>,
}

// Safety: slot points into shared memory that remains mapped for the lifetime
// of the ServerContext. The Tripwire must not outlive the connection (enforced
// by ConnectionInfo's lifetime in the connections map). Sync is required
// because ConnectionInfo is stored behind a RwLock; trip() takes &mut self
// so concurrent access is prevented by the write lock.
unsafe impl Send for Tripwire {}
unsafe impl Sync for Tripwire {}

impl Tripwire {
    fn new(slot: NonNull<ConnectionSlot>, pipe: PipeWriter) -> Self {
        Self {
            slot,
            pipe: Some(pipe),
        }
    }

    /// Trip the connection: write `Tripwire` to the disconnect slot and close
    /// the pipe. No-op if already tripped.
    pub fn trip(&mut self, message: Option<&str>) {
        if self.pipe.is_none() {
            return;
        }

        let slot = unsafe { self.slot.as_ref() };
        slot.disconnect.publish(DisconnectReason::Tripwire, message);

        self.pipe.take(); // drop closes the pipe writer
    }
}

// ---------------------------------------------------------------------------
// ConnectionFault
// ---------------------------------------------------------------------------

/// A fault raised by one of a connection's tasks, closing the whole
/// connection with the raised reason. The connection loop picks it up,
/// writes the reason to the disconnect slot, and only then cancels its
/// tasks, so every socket the client holds closes after the reason is
/// readable. The first fault raised wins.
pub(crate) struct ConnectionFault {
    raised: Mutex<Option<(DisconnectReason, String)>>,
    notify: tokio::sync::Notify,
}

impl ConnectionFault {
    fn new() -> Self {
        Self {
            raised: Mutex::new(None),
            notify: tokio::sync::Notify::new(),
        }
    }

    /// Raise a fault; later raises on the same connection are ignored.
    pub(crate) fn raise(&self, reason: DisconnectReason, message: String) {
        let mut raised = self.raised.lock().unwrap();
        if raised.is_none() {
            *raised = Some((reason, message));
        }
        self.notify.notify_one();
    }

    /// Resolve once a fault has been raised.
    async fn raised(&self) {
        self.notify.notified().await
    }

    /// The raised fault, if any.
    fn reason(&self) -> Option<(DisconnectReason, String)> {
        self.raised.lock().unwrap().clone()
    }
}

// ---------------------------------------------------------------------------
// Connection
// ---------------------------------------------------------------------------

pub struct Connection {
    ctx: Arc<ServerContext>,
    stream: AsyncMessageStream,
    connection_id: u64,
    handshake: Arc<Handshake>,
    tracker: RefTracker,
    cancel: CancellationToken,
    /// Parent of the connection's query tasks, cancelled once the
    /// connection has recorded its disconnect reason.
    task_cancel: CancellationToken,
    fault: Arc<ConnectionFault>,
    status_slot: NonNull<ConnectionSlot>,
    status_offset: usize, // for returning to the pool on drop
}

// Safety: status_slot points into shared memory owned by ctx (Arc<ServerContext>).
unsafe impl Send for Connection {}

impl Connection {
    pub async fn new(
        ctx: Arc<ServerContext>,
        stream: UnixStream,
        connection_id: u64,
        cancel: CancellationToken,
        task_cancel: CancellationToken,
    ) -> Result<(Connection, Tripwire), ConnectionError> {
        // Protocol starts out newline delimited
        let mut framed = Framed::new(
            AsyncFdStream::new(stream)?,
            LinesCodec::new_with_max_length(ctx.settings.handshake_max_length),
        );

        // Execute the handshake
        let handshake_deadline =
            Instant::now() + Duration::from_secs_f64(ctx.settings.handshake_timeout);
        let handshake = timeout_at(handshake_deadline, async {
            // Send our handshake line
            framed.send(&ctx.handshake).await?;

            // Get client handshake line
            let line = framed.next().await.ok_or(ConnectionError::Io(
                std::io::ErrorKind::UnexpectedEof.into(),
            ))??;
            let result = line.parse::<Handshake>();

            // Send our handshake reply
            let reply = if let Err(error) = &result {
                format!("{} {}", crate::protocol::HANDSHAKE_ERROR, error)
            } else {
                crate::protocol::HANDSHAKE_HELLO.to_string()
            };
            framed.send(reply).await?;

            let handshake = result?;

            // Check the peer's acknowledgment
            let line = framed.next().await.ok_or(ConnectionError::Io(
                std::io::ErrorKind::UnexpectedEof.into(),
            ))??;
            Handshake::parse_ack(&line)?;

            Ok::<Handshake, ConnectionError>(handshake)
        })
        .await??;

        // Switching to binary protocol - extract AsyncFdStream from framed wrapper
        let fd_stream = framed.into_inner();

        // Wrap in AsyncMessageStream for message-oriented communication
        let mut stream = AsyncMessageStream::from_fd_stream(fd_stream);

        // Allocate a per-connection status slot
        let status_offset = ctx
            .slots
            .lock()
            .unwrap()
            .allocate(connection_id)
            .map_err(|e| ConnectionError::Io(std::io::Error::other(e)))?;

        // Create ref tracker early so we can track the registry channel
        let mut tracker = RefTracker::new(ctx.store.clone(), connection_id);

        // Track the record-type registry channel head for the welcome package
        let registry_head = ctx.record_registry.channel_head();
        let registry_offer = tracker.track(registry_head);

        // Prepare welcome package
        let (tripwire_peer, tripwire) = pipe()?;
        let package = WelcomePackage {
            tripwire: TransferFd::new(tripwire_peer),
            shared_fd: TransferFd::new(ctx.shared_fd.as_fd()),
            shared_length: ctx.shared_length,
            node_size: ctx.store.node_size_bytes(),
            status_offset,
            server_status_offset: ctx.server_status_offset,
            connection_id,
            server_id: ctx.server_id,
            registry_channel: registry_offer,
        };

        // Send welcome package using high-level message API
        timeout_at(handshake_deadline, stream.send_message(&package)).await??;
        let status_slot = unsafe {
            NonNull::new_unchecked(
                ctx.store.block_ptr().as_ptr().add(status_offset) as *mut ConnectionSlot
            )
        };

        let tripwire = Tripwire::new(status_slot, tripwire);

        Ok((
            Connection {
                ctx,
                stream,
                connection_id,
                handshake: Arc::new(handshake),
                tracker,
                cancel,
                task_cancel,
                fault: Arc::new(ConnectionFault::new()),
                status_slot,
                status_offset,
            },
            tripwire,
        ))
    }

    pub fn get_handshake(&self) -> Arc<Handshake> {
        self.handshake.clone()
    }

    /// Trip this connection: write `Tripwire` to the disconnect slot, close the
    /// pipe (delivering SIGIO if the client opted in), and cancel the
    /// connection task.
    // Note: This is currently unused
    #[expect(dead_code)]
    pub fn trip(&self, message: Option<&str>) {
        if let Some(info) = self
            .ctx
            .connections
            .write()
            .unwrap()
            .get_mut(&self.connection_id)
        {
            info.tripwire.trip(message);
            info.cancel.cancel();
        }
    }

    fn handle_request(&mut self, request: Request) -> Result<Response, ConnectionError> {
        match request {
            Request::Ping { payload } => Ok(Response::Pong { payload }),
            Request::Subscribe { category, globs } => Ok(self.handle_subscribe(&category, &globs)),
            Request::Acquire {
                category,
                publication,
            } => Ok(self.handle_acquire(&category, publication)),
            Request::OpenChannelPublications => Ok(self.handle_open_channel_publications()),
            Request::OpenQuery { expr, options } => self.handle_open_query(expr, options),
            Request::DescribeQuery { expr, options } => {
                Ok(self.handle_describe_query(expr, options))
            }
            Request::Claim { idx, xid, kind } => Ok(self.handle_claim(idx, xid, kind)),
            Request::ListChannels => Ok(self.handle_list_channels()),
        }
    }

    fn handle_claim(&mut self, idx: NodeIdx, xid: crate::format::Xid, kind: RefKind) -> Response {
        let store = self.tracker.store.clone();
        let result = match kind {
            RefKind::Chain => crate::node::local::lookup_node(&store, idx, xid)
                .map(|handle| self.tracker.track(handle)),
            RefKind::Tree => crate::node::local::lookup_tree(&store, idx, xid)
                .map(|handle| self.tracker.track(handle)),
        };
        match result {
            Ok(_offer) => Response::Claimed,
            Err(crate::node::local::NodeLookupError::InvalidIndex) => Response::ClaimError {
                reason: ClaimErrorReason::InvalidIndex,
            },
            Err(crate::node::local::NodeLookupError::XidMismatch) => Response::ClaimError {
                reason: ClaimErrorReason::XidMismatch,
            },
            Err(crate::node::local::NodeLookupError::Contention) => Response::ClaimError {
                reason: ClaimErrorReason::Contention,
            },
        }
    }

    fn handle_open_query(
        &mut self,
        expr: crate::query::QueryExpr,
        options: QueryOptions,
    ) -> Result<Response, ConnectionError> {
        let compiled = match crate::query::compile_with(
            expr,
            self.ctx.record_registry.as_ref(),
            crate::query::CompileOptions::from(&options),
        ) {
            Ok(cq) => cq,
            Err(err) => {
                let (sources, diagnostics) =
                    crate::query::diagnostic::to_wire(&err.diagnostics, &err.sources);
                return Ok(Response::QueryDiagnostics {
                    sources,
                    diagnostics,
                });
            }
        };

        let skipped = compiled.skipped().len() as u32;
        match self.ctx.query_registry.open_query(
            &options,
            compiled,
            self.task_cancel.child_token(),
            Arc::clone(&self.fault),
            Duration::from_secs_f64(self.ctx.settings.handshake_timeout),
        ) {
            Ok((client_fd, settings)) => Ok(Response::QueryOpened {
                query_fd: TransferFd::new(client_fd),
                settings,
                skipped,
            }),
            Err(e) => Ok(Response::QueryError {
                message: format!("failed to open query: {e}"),
            }),
        }
    }

    fn handle_describe_query(
        &mut self,
        expr: crate::query::QueryExpr,
        options: QueryOptions,
    ) -> Response {
        let compiled = match crate::query::compile_with(
            expr,
            self.ctx.record_registry.as_ref(),
            crate::query::CompileOptions::from(&options),
        ) {
            Ok(cq) => cq,
            Err(err) => {
                let (sources, diagnostics) =
                    crate::query::diagnostic::to_wire(&err.diagnostics, &err.sources);
                return Response::QueryDiagnostics {
                    sources,
                    diagnostics,
                };
            }
        };
        let pretty = compiled
            .display(self.ctx.record_registry.as_ref())
            .to_string();
        Response::QueryDescription { pretty }
    }

    fn handle_list_channels(&mut self) -> Response {
        let channels = self
            .ctx
            .channel_registry
            .list_channels()
            .iter()
            .flat_map(ChannelCategory::channel_names)
            .map(|name| {
                (
                    name.category().to_string(),
                    name.label().map(str::to_string),
                )
            })
            .collect();
        Response::ChannelList { channels }
    }

    fn handle_subscribe(&mut self, category: &str, globs: &[String]) -> Response {
        let Some(pattern) = ChannelPattern::from_parts(category, globs) else {
            return Response::SubscribeError {
                message: format!("invalid channel pattern: {category}({})", globs.join(",")),
            };
        };
        let (published, published_through) = self.ctx.channel_registry.snapshot(&pattern);
        let channels = published.into_iter().map(|p| self.subscribed(p)).collect();
        Response::Subscribed {
            channels,
            published_through,
        }
    }

    fn handle_acquire(&mut self, category: &str, publication: u64) -> Response {
        let channel = self
            .ctx
            .channel_registry
            .acquire(category, publication)
            .map(|p| self.subscribed(p));
        Response::Acquired { channel }
    }

    /// Offer `published` to the client.
    fn subscribed(&mut self, published: Published<Chain>) -> SubscribedChannel {
        SubscribedChannel {
            publication: published.publication,
            category: published.name.category().to_string(),
            label: published.name.label().map(str::to_string),
            offer: self.tracker.track(published.head),
        }
    }

    fn handle_open_channel_publications(&mut self) -> Response {
        let offer = self
            .tracker
            .track(self.ctx.channel_registry.publications_head());
        Response::ChannelPublications { offer }
    }

    fn handle_message(&mut self, message: Message) -> Result<(), ConnectionError> {
        match message {
            Message::Release { idx, kind } => self.tracker.release(idx, kind),
            Message::Transfer {
                from,
                to,
                kind,
                release,
            } => self.tracker.transfer(from, to, kind, release),
        }
    }

    pub async fn handle(&mut self) -> Result<DisconnectReason, ConnectionError> {
        loop {
            tokio::select! {
                biased;

                _ = self.cancel.cancelled() => {
                    return Ok(if self.ctx.shutdown.is_cancelled() {
                        DisconnectReason::Shutdown
                    } else {
                        DisconnectReason::ConnectionShutdown
                    });
                },

                _ = self.fault.raised() => {
                    let (reason, message) =
                        self.fault.reason().expect("raised fault carries a reason");
                    return Err(ConnectionError::TaskFault { reason, message });
                },

                result = self.stream.recv_message::<ClientFrame>() => {
                    match result {
                        Some(Ok(ClientFrame::Request(request))) => {
                            let response = self.handle_request(request)?;
                            self.stream.send_message(&ServerFrame::Response(response)).await?;
                        },
                        Some(Ok(ClientFrame::Message(message))) => {
                            self.handle_message(message)?;
                        },
                        Some(Err(e)) => {
                            return Err(e);
                        },
                        None => {
                            return Ok(DisconnectReason::ClientDisconnect);
                        }
                    };
                },

            }
        }
    }

    fn status_slot(&self) -> &ConnectionSlot {
        unsafe { self.status_slot.as_ref() }
    }

    /// Write the disconnect reason and optional message into the status slot.
    ///
    /// Latching: only writes if the slot still contains the default
    /// (`NotSet`). Once any reason has been set, subsequent calls are
    /// no-ops. This prevents a later `Shutdown` from overwriting an earlier
    /// `Tripwire`, for example.
    ///
    /// The message (if provided) is written first, then the reason is stored
    /// with `Release` ordering so that the client's `Acquire` load on the
    /// reason byte publishes the message bytes.
    pub(crate) fn set_disconnect(&self, reason: DisconnectReason, message: Option<&str>) {
        let slot = self.status_slot();

        // Latch: only write if still at the default (NotSet = 0).
        if slot.disconnect.reason.load(Ordering::Relaxed) != DisconnectReason::NotSet as u8 {
            return;
        }

        slot.disconnect.publish(reason, message);
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.ctx.slots.lock().unwrap().free(self.status_offset);
    }
}

#[derive(Error, Debug)]
pub enum ConnectionError {
    #[error("Handshake error")]
    Handshake(#[from] crate::protocol::HandshakeError),

    #[error("Protocol error")]
    Protocol(#[from] crate::protocol::ProtocolError),

    #[error("Protocol violation")]
    ProtocolViolation,

    #[error("Refcount violation")]
    RefCountViolation,

    #[error("Timeout")]
    Timeout(#[from] tokio::time::error::Elapsed),

    #[error("IO error")]
    Io(#[from] std::io::Error),

    /// A per-connection task raised a fault carrying its own reason.
    #[error("{message}")]
    TaskFault {
        reason: DisconnectReason,
        message: String,
    },
}

impl From<&ConnectionError> for DisconnectReason {
    fn from(e: &ConnectionError) -> Self {
        match e {
            ConnectionError::ProtocolViolation => DisconnectReason::ProtocolViolation,
            ConnectionError::RefCountViolation => DisconnectReason::RefCountViolation,
            ConnectionError::TaskFault { reason, .. } => *reason,
            _ => DisconnectReason::InternalError,
        }
    }
}

impl From<tokio_util::codec::LinesCodecError> for ConnectionError {
    fn from(err: LinesCodecError) -> Self {
        match err {
            LinesCodecError::MaxLineLengthExceeded => {
                ConnectionError::Handshake(HandshakeError::LineTooLong)
            }
            LinesCodecError::Io(io_err) => io_err.into(),
        }
    }
}
