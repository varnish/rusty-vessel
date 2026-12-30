// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Live connection to a Rusty Vessel server.
//!
//! [`Connection`] carries everything a live client needs short of the
//! event-loop machinery: the wire-level message stream, the client-side
//! remote store with the shared memory it maps, the tripwire fd, and
//! the handshake-derived metadata. The poller and the session-level
//! buffering live above this layer, in
//! [`LiveSession`](crate::client::LiveSession).

use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

use nix::sys::socket::{UnixAddr, connect};

use crate::channel::reader::ChannelReader;
use crate::channel::{ChannelCategory, ChannelName, ChannelPattern, list_categories};
use crate::client::channel::{
    ChannelHandle, ChannelPublications, ChannelSnapshot, PublishedChannel,
};
use crate::client::error::{ClientError, DisconnectInfo, Result};
use crate::client::io::{MessageStream, send_all};
use crate::client::tripwire;
use crate::format::{ConnectionSlot, DisconnectReason, DisconnectStatus};
use crate::node::remote::{RefEvent, RefEventSender, RemoteStore};
use crate::protocol::{
    self, HANDSHAKE_HELLO, Handshake, HandshakeError, MAX_HANDSHAKE_LINE_LENGTH, ServerId,
    WelcomePackage,
};
use crate::util::{OwnedSharedMap, OwnedSharedMapMode};

/// Determine why the connection ended by reading shared memory.
///
/// Both loads are pure reads, so any holder of valid pointers can call this;
/// the control [`Connection`] and per-query readers use it to turn a bare
/// socket EOF into a [`DisconnectInfo`]. Precedence:
///
/// 1. A specific per-connection reason (the slot matches this connection and
///    is not `NotSet`) is the most actionable answer and wins outright.
/// 2. Otherwise the server-wide status flag is the fallback: a cheap shutdown
///    flips it instead of writing every connection's slot, so a set flag means
///    the server stopped intentionally ([`DisconnectReason::Shutdown`]).
/// 3. Otherwise the connection ended unexplained: `NotSet` if the slot still
///    matches (server killed or crashed), or `Unknown` if it was reused.
pub(crate) fn read_disconnect_slot(
    status_slot: NonNull<ConnectionSlot>,
    connection_id: u64,
    server_status: NonNull<ConnectionSlot>,
) -> DisconnectInfo {
    let slot = unsafe { status_slot.as_ref() };
    let slot_matches = slot.connection_id == connection_id;

    if slot_matches && let Some(info) = decode_disconnect(&slot.disconnect) {
        return info;
    }

    // No per-connection reason: fall back to the server-wide status slot.
    let global = unsafe { server_status.as_ref() };
    if let Some(info) = decode_disconnect(&global.disconnect) {
        return info;
    }

    let reason = if slot_matches {
        DisconnectReason::NotSet
    } else {
        DisconnectReason::Unknown
    };
    DisconnectInfo {
        reason,
        message: None,
    }
}

/// What [`Connection::probe_control`] found on the idle control socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ControlProbe {
    /// Nothing pending: the server is there and quiet.
    Alive,
    /// End-of-file: the server has closed the session.
    Closed,
    /// A frame is pending although no request is outstanding.
    Unsolicited,
}

/// Decode a shared-memory [`DisconnectStatus`] into an owned [`DisconnectInfo`],
/// or `None` if no reason has been recorded (`NotSet`).
fn decode_disconnect(status: &DisconnectStatus) -> Option<DisconnectInfo> {
    let raw = status.reason.load(Ordering::Acquire);
    let reason = DisconnectReason::try_from(raw).unwrap_or(DisconnectReason::Unknown);
    if reason == DisconnectReason::NotSet {
        return None;
    }

    let buf = &status.message;
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let message = if len > 0 {
        std::str::from_utf8(&buf[..len]).ok().map(String::from)
    } else {
        None
    };

    Some(DisconnectInfo { reason, message })
}

/// A live connection to a Rusty Vessel server. Holds the wire-level
/// transport state, the client-side remote store for adopting server
/// refs (which owns the shared memory mapping), the tripwire fd, and
/// handshake-derived metadata.
///
/// Built by [`Connection::connect`] or a
/// [`Connector`](crate::client::Connector); a
/// [`Session`](crate::client::Session) reads the log over one, see
/// [`Session::from_connection`](crate::client::Session::from_connection).
pub struct Connection {
    // Wire-level transport.
    stream: MessageStream,
    ref_events: mpsc::Receiver<RefEvent>,
    connection_id: u64,
    server_id: ServerId,
    /// Where the server listened, and the name the client gave it.
    path: PathBuf,
    client_name: String,
    status_slot: NonNull<ConnectionSlot>,
    server_status: NonNull<ConnectionSlot>,
    cached_disconnect: Option<DisconnectInfo>,

    /// Tripwire file descriptor - server closes this to signal shutdown.
    tripwire: OwnedFd,

    /// Index into the global tripwire registry, set by `install_tripwire()`.
    tripwire_index: Option<usize>,

    /// Client-side node store for adopting refs from the server. Held as
    /// an `Rc` so it can be shared with spawned `QueryReader`s that need
    /// the store for metadata-enriched chain iteration over batched
    /// matches. It owns the shared memory mapping, which `status_slot`
    /// and `server_status` point into.
    client_store: Rc<RemoteStore>,

    /// What the server said in its greeting.
    server_info: Rc<ServerInfo>,
}

/// What a server said of itself in its greeting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    pub protocol_major: u32,
    pub protocol_minor: u32,
    pub format_version: u32,
    pub library_version: String,
    pub name: String,
    pub info: Option<String>,
}

impl ServerInfo {
    /// What a server said in `handshake`.
    pub(crate) fn from_handshake(handshake: Handshake) -> Self {
        ServerInfo {
            protocol_major: handshake.version_major,
            protocol_minor: handshake.version_minor,
            format_version: handshake.format_version,
            library_version: handshake.library_version,
            name: handshake.name,
            info: handshake.info,
        }
    }

    /// What a server of this library named `test-server` says, with no
    /// info.
    #[cfg(test)]
    pub(crate) fn test_server() -> Self {
        Self::from_handshake(Handshake::new("test-server", None))
    }
}

impl Connection {
    // ----- Wire-level helpers (private) -----

    /// Drain pending ref events and send them over the wire.
    fn flush_ref_events(&mut self) -> Result<()> {
        while let Ok(event) = self.ref_events.try_recv() {
            let message = match event {
                RefEvent::Release(idx, kind) => protocol::Message::Release { idx, kind },
                RefEvent::Transfer {
                    from,
                    to,
                    kind,
                    release,
                } => protocol::Message::Transfer {
                    from,
                    to,
                    kind,
                    release,
                },
            };
            self.send_message(message)?;
        }
        Ok(())
    }

    /// Send a request and receive the response. Flushes pending releases first.
    fn request(&mut self, request: protocol::Request) -> Result<protocol::Response> {
        self.flush_ref_events()?;
        let frame = protocol::ClientFrame::Request(request);
        self.stream
            .send_message(&frame)
            .map_err(|e| self.remap_io_error(e))?;
        match self
            .stream
            .recv_message::<protocol::ServerFrame>()
            .map_err(|e| self.remap_io_error(e))?
        {
            protocol::ServerFrame::Response(response) => Ok(response),
        }
    }

    /// Send a fire-and-forget message (no response expected).
    fn send_message(&mut self, message: protocol::Message) -> Result<()> {
        let frame = protocol::ClientFrame::Message(message);
        self.stream
            .send_message(&frame)
            .map_err(|e| self.remap_io_error(e))?;
        Ok(())
    }

    /// Replace an IO error with a `Disconnected` by sampling the shared-memory
    /// disconnect slot; other error types pass through unchanged.
    fn remap_io_error(&mut self, error: ClientError) -> ClientError {
        match error {
            ClientError::Io(_) => {
                let info = self.sample_disconnect().clone();
                ClientError::Disconnected(info)
            }
            other => other,
        }
    }

    /// Sample the disconnect info from shared memory. Called once on the
    /// first evidence that the server is gone, be it an IO error or the
    /// control socket closing; subsequent calls return the cached value.
    pub(crate) fn sample_disconnect(&mut self) -> &DisconnectInfo {
        if self.cached_disconnect.is_none() {
            self.cached_disconnect = Some(read_disconnect_slot(
                self.status_slot,
                self.connection_id,
                self.server_status,
            ));
        }

        self.cached_disconnect.as_ref().unwrap()
    }

    /// Send a `Claim` request and return success/failure.
    fn claim(
        &mut self,
        idx: crate::format::NodeIdx,
        xid: crate::format::Xid,
        kind: protocol::RefKind,
    ) -> Result<()> {
        match self.request(protocol::Request::Claim { idx, xid, kind })? {
            protocol::Response::Claimed => Ok(()),
            protocol::Response::ClaimError { reason } => Err(ClientError::Claim(reason)),
            protocol::Response::Error { message } => Err(ClientError::Server(message)),
            other => Err(ClientError::Protocol(
                protocol::ProtocolError::DecodingError(format!(
                    "unexpected response to Claim: {:?}",
                    other
                )),
            )),
        }
    }

    // ----- Public API -----

    /// Connect to a Rusty Vessel server and perform the handshake.
    /// `timeout` bounds each read and write of the handshake, and the
    /// wait for room in the server's listen queue.
    ///
    /// On success the returned [`Connection`] owns the wire stream, the
    /// client-side remote store with the shared memory it maps, the
    /// tripwire fd, and the handshake metadata.
    pub fn connect(path: &Path, client_name: &str, timeout: Duration) -> Result<Self> {
        let addr = UnixAddr::new(path).map_err(io::Error::from)?;
        let stream = UnixStream::from(crate::util::unix_stream_socket().map_err(io::Error::from)?);
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        connect(stream.as_raw_fd(), &addr).map_err(io::Error::from)?;
        Self::handshake(stream, path, client_name)
    }

    /// Perform the handshake on `stream`, a blocking socket connected to
    /// the server at `path`, its read and write timeouts set before it
    /// connected: macOS refuses socket options on a socket whose peer
    /// has closed. The server closing the connection before its replies
    /// is an [`UnexpectedEof`](std::io::ErrorKind::UnexpectedEof) I/O
    /// error.
    pub(crate) fn handshake(stream: UnixStream, path: &Path, client_name: &str) -> Result<Self> {
        // Wrap in buffered reader for line-based handshake
        let stream = BufReader::new(stream);

        // Read server handshake line
        let mut stream = stream.take(MAX_HANDSHAKE_LINE_LENGTH as u64);
        let mut server_line = String::new();
        if stream.read_line(&mut server_line)? == 0 {
            return Err(ClientError::Io(std::io::ErrorKind::UnexpectedEof.into()));
        }
        let stream = stream.into_inner();
        let server_handshake = server_line.trim().parse::<Handshake>()?;

        // Send client handshake line in one write
        let client_handshake = Handshake::new(client_name, None);
        let line = format!("{client_handshake}\n");
        send_all(stream.get_ref(), line.as_bytes())?;

        // Read server handshake response
        let mut stream = stream.take(MAX_HANDSHAKE_LINE_LENGTH as u64);
        let mut response = String::new();
        if stream.read_line(&mut response)? == 0 {
            return Err(ClientError::Io(std::io::ErrorKind::UnexpectedEof.into()));
        }
        let stream = stream.into_inner();
        Handshake::parse_ack(response.trim())?;

        // Send acknowledgment
        let line = format!("{HANDSHAKE_HELLO}\n");
        send_all(stream.get_ref(), line.as_bytes())?;

        // Handshake complete, switch to binary protocol. The server should not
        // send any more data until after receiving our ACK, so there should
        // be no buffered data. If there is, the protocol was violated.
        if !stream.buffer().is_empty() {
            return Err(ClientError::Handshake(HandshakeError::InvalidHandshake));
        }

        let mut stream = MessageStream::new(stream.into_inner())?;

        let package: WelcomePackage<OwnedFd, OwnedFd> = stream.recv_message()?;

        let tripwire = package.tripwire.into_inner();
        let shared_fd = package.shared_fd.into_inner();
        let shared_length = package.shared_length;
        let node_size = package.node_size;
        let status_offset = package.status_offset;
        let server_status_offset = package.server_status_offset;
        let connection_id = package.connection_id;
        let server_id = package.server_id;

        // Map shared memory region (read-only)
        let shared_memory =
            OwnedSharedMap::new(&shared_fd, 0, shared_length, OwnedSharedMapMode::Read)
                .map_err(|e| ClientError::SharedMemory(e.to_string()))?;

        // Create event channel and remote store, which takes the mapping
        let (event_tx, ref_events) = mpsc::channel::<RefEvent>();
        let base = std::ptr::NonNull::new(shared_memory.addr.as_ptr() as *mut u8).unwrap();
        let client_store = unsafe {
            RemoteStore::new(
                shared_memory,
                node_size,
                RefEventSender::new(event_tx),
                package.registry_channel,
            )
        };

        // Consume existing registry entries
        client_store.refresh_schema();
        let client_store = Rc::new(client_store);

        let status_slot = unsafe {
            NonNull::new_unchecked(base.as_ptr().add(status_offset) as *mut ConnectionSlot)
        };
        let server_status = unsafe {
            NonNull::new_unchecked(base.as_ptr().add(server_status_offset) as *mut ConnectionSlot)
        };

        Ok(Self {
            stream,
            ref_events,
            connection_id,
            server_id,
            path: path.to_path_buf(),
            client_name: client_name.to_string(),
            status_slot,
            server_status,
            cached_disconnect: None,
            tripwire,
            tripwire_index: None,
            client_store,
            server_info: Rc::new(ServerInfo::from_handshake(server_handshake)),
        })
    }

    /// The client-side record store used to adopt refs and resolve
    /// record metadata.
    pub fn record_store(&self) -> &RemoteStore {
        &self.client_store
    }

    /// Shared-ownership handle to the record store, used by long-lived
    /// consumers (e.g. the exporter) that need to outlive a `&self`
    /// borrow of the connection.
    pub fn record_store_rc(&self) -> Rc<RemoteStore> {
        Rc::clone(&self.client_store)
    }

    /// Round-trip a ping with optional payload.
    pub fn ping(&mut self, payload: Option<Vec<u8>>) -> Result<Option<Vec<u8>>> {
        match self.request(protocol::Request::Ping { payload })? {
            protocol::Response::Pong { payload } => Ok(payload),
            protocol::Response::Error { message } => Err(ClientError::Server(message)),
            other => Err(ClientError::Protocol(
                protocol::ProtocolError::DecodingError(format!(
                    "unexpected response to Ping: {:?}",
                    other
                )),
            )),
        }
    }

    /// List the channels registered on the server by category.
    pub fn list_channels(&mut self) -> Result<Vec<ChannelCategory>> {
        match self.request(protocol::Request::ListChannels)? {
            protocol::Response::ChannelList { channels } => {
                let names = channels
                    .iter()
                    .map(|(category, label)| sent_name(category, label.as_deref()))
                    .collect::<Result<Vec<_>>>()?;
                Ok(list_categories(&names))
            }
            protocol::Response::Error { message } => Err(ClientError::Server(message)),
            other => Err(ClientError::Protocol(
                protocol::ProtocolError::DecodingError(format!(
                    "unexpected response to ListChannels: {:?}",
                    other
                )),
            )),
        }
    }

    /// Parse + compile a query against the server's record registry and
    /// return the pretty-printed compiled form without opening a reader.
    /// Intended for debugging queries.
    pub fn describe_query(
        &mut self,
        query: impl Into<crate::query::QueryExpr>,
        options: protocol::QueryOptions,
    ) -> Result<String> {
        let expr = query.into();
        match self.request(protocol::Request::DescribeQuery { expr, options })? {
            protocol::Response::QueryDescription { pretty } => Ok(pretty),
            protocol::Response::QueryDiagnostics {
                sources,
                diagnostics,
            } => {
                let (sources, diagnostics) =
                    crate::query::diagnostic::from_wire(sources, diagnostics);
                Err(ClientError::Compile(crate::query::CompileError::new(
                    sources,
                    diagnostics,
                )))
            }
            protocol::Response::QueryError { message } => Err(ClientError::Server(message)),
            protocol::Response::Error { message } => Err(ClientError::Server(message)),
            other => Err(ClientError::Protocol(
                protocol::ProtocolError::DecodingError(format!(
                    "unexpected response to DescribeQuery: {:?}",
                    other
                )),
            )),
        }
    }

    /// Open a query. Each finalized transaction is evaluated against
    /// the predicate; matches are delivered to the returned reader.
    ///
    /// When `options.with_context` is `false` (the default), matches
    /// are reported as soon as a transaction finalizes, one at a time
    /// each carrying a [`Chain`](crate::node::Chain)-kind ref to the
    /// transaction whose record chain satisfied the predicate.
    ///
    /// When `options.with_context` is `true`, delivery is deferred
    /// until every transaction in the surrounding tree has finalized;
    /// each match additionally carries a [`Tree`](crate::node::Tree)-
    /// kind ref to the tree's root, enabling recursive traversal.
    ///
    /// The query runs on the server and sends matching transactions via
    /// a dedicated socketpair. The returned `QueryHandle` blocks on
    /// `recv()` until the next batch of matches arrives.
    pub fn open_query(
        &mut self,
        query: impl Into<crate::query::QueryExpr>,
        options: protocol::QueryOptions,
    ) -> Result<crate::client::query::QueryHandle> {
        let expr: crate::query::QueryExpr = query.into();
        let spec = crate::client::query::QuerySpec {
            expr: expr.clone(),
            options: options.clone(),
        };
        let (fd, settings, skipped) =
            match self.request(protocol::Request::OpenQuery { expr, options })? {
                protocol::Response::QueryOpened {
                    query_fd,
                    settings,
                    skipped,
                } => (query_fd.into_inner(), settings, skipped),
                protocol::Response::QueryError { message } => {
                    return Err(ClientError::Server(message));
                }
                protocol::Response::QueryDiagnostics {
                    sources,
                    diagnostics,
                } => {
                    let (sources, diagnostics) =
                        crate::query::diagnostic::from_wire(sources, diagnostics);
                    return Err(ClientError::Compile(crate::query::CompileError::new(
                        sources,
                        diagnostics,
                    )));
                }
                protocol::Response::Error { message } => {
                    return Err(ClientError::Server(message));
                }
                other => {
                    return Err(ClientError::Protocol(
                        protocol::ProtocolError::DecodingError(format!(
                            "unexpected response to OpenQuery: {:?}",
                            other
                        )),
                    ));
                }
            };

        crate::client::query::QueryHandle::new(
            fd,
            Rc::clone(&self.client_store),
            spec,
            settings,
            skipped,
            self.status_slot,
            self.connection_id,
            self.server_status,
            self.server_id,
        )
        .map_err(ClientError::Io)
    }

    /// Take the channels `pattern` matches, in publication order. Each
    /// handle is named as its channel was registered, and reads from the
    /// channel's head. Matching nothing is not an error.
    pub fn subscribe(&mut self, pattern: &ChannelPattern) -> Result<ChannelSnapshot> {
        let (channels, published_through) = match self.request(protocol::Request::Subscribe {
            category: pattern.category().to_string(),
            globs: pattern.globs().to_vec(),
        })? {
            protocol::Response::Subscribed {
                channels,
                published_through,
            } => (channels, published_through),
            protocol::Response::SubscribeError { message } => {
                return Err(ClientError::Server(message));
            }
            protocol::Response::Error { message } => {
                return Err(ClientError::Server(message));
            }
            other => {
                return Err(ClientError::Protocol(
                    protocol::ProtocolError::DecodingError(format!(
                        "unexpected response to Subscribe: {:?}",
                        other
                    )),
                ));
            }
        };

        let channels = channels
            .into_iter()
            .map(|channel| {
                let name = sent_name(&channel.category, channel.label.as_deref())?;
                Ok(match channel.offer.kind {
                    // Safety: the server incremented the refcount before
                    // sending this AdoptionOffer in the Subscribe response.
                    protocol::RefKind::Chain => PublishedChannel {
                        publication: channel.publication,
                        handle: unsafe {
                            adopt_chain_channel(
                                &self.client_store,
                                self.server_id,
                                channel.offer,
                                Some(name),
                            )
                        },
                    },
                    protocol::RefKind::Tree => todo!("tree subscription not yet implemented"),
                })
            })
            .collect::<Result<_>>()?;
        Ok(ChannelSnapshot {
            channels,
            published_through,
        })
    }

    /// Take the channel published as `publication` in `category`, read
    /// from its current head, or `None` if it is no longer registered.
    /// The handle is named as the channel was registered.
    pub fn acquire(&mut self, category: &str, publication: u64) -> Result<Option<ChannelHandle>> {
        let channel = match self.request(protocol::Request::Acquire {
            category: category.to_string(),
            publication,
        })? {
            protocol::Response::Acquired { channel } => channel,
            protocol::Response::Error { message } => {
                return Err(ClientError::Server(message));
            }
            other => {
                return Err(ClientError::Protocol(
                    protocol::ProtocolError::DecodingError(format!(
                        "unexpected response to Acquire: {:?}",
                        other
                    )),
                ));
            }
        };
        let Some(channel) = channel else {
            return Ok(None);
        };
        let name = sent_name(&channel.category, channel.label.as_deref())?;
        Ok(Some(match channel.offer.kind {
            // Safety: the server incremented the refcount before sending
            // this AdoptionOffer in the Acquire response.
            protocol::RefKind::Chain => unsafe {
                adopt_chain_channel(
                    &self.client_store,
                    self.server_id,
                    channel.offer,
                    Some(name),
                )
            },
            protocol::RefKind::Tree => todo!("tree subscription not yet implemented"),
        }))
    }

    /// Open the server's channel publications, read from the oldest
    /// publication the server retains, whether or not its channel has
    /// closed since. The returned [`ChannelPublications`] holds every
    /// node of them from where it has read on, until it reads past them.
    /// Opened before a [`subscribe`](Self::subscribe), it reads every
    /// publication above that snapshot's `published_through`.
    pub fn open_channel_publications(&mut self) -> Result<ChannelPublications> {
        let offer = match self.request(protocol::Request::OpenChannelPublications)? {
            protocol::Response::ChannelPublications { offer } => offer,
            protocol::Response::Error { message } => {
                return Err(ClientError::Server(message));
            }
            other => {
                return Err(ClientError::Protocol(
                    protocol::ProtocolError::DecodingError(format!(
                        "unexpected response to OpenChannelPublications: {:?}",
                        other
                    )),
                ));
            }
        };
        // Safety: the server incremented the refcount before sending
        // this AdoptionOffer in the ChannelPublications response.
        let handle =
            unsafe { adopt_chain_channel(&self.client_store, self.server_id, offer, None) };
        Ok(ChannelPublications::new(handle, &self.client_store))
    }

    /// Open a real-time channel view over an existing node identified by
    /// `(idx, xid)`, given prior (out-of-band) knowledge of them.
    ///
    /// Sends a `Claim` for a Chain ref: the server atomically validates the
    /// xid against the slot and increments the refcount, so a stale or
    /// recycled `(idx, xid)` is rejected with
    /// [`ClaimErrorReason::XidMismatch`] rather than yielding a view of the
    /// wrong content. On success the returned [`ChannelHandle`] observes
    /// records as they are appended to the node, exactly like a
    /// name-subscribed channel, but carries no channel name.
    ///
    /// [`ClaimErrorReason::XidMismatch`]: crate::protocol::ClaimErrorReason::XidMismatch
    pub fn open_channel_view(
        &mut self,
        idx: crate::format::NodeIdx,
        xid: crate::format::Xid,
    ) -> Result<ChannelHandle> {
        self.claim(idx, xid, protocol::RefKind::Chain)?;
        let offer = crate::protocol::AdoptionOffer {
            xid,
            idx,
            kind: protocol::RefKind::Chain,
        };
        // Safety: claim returned Ok, so the server incremented the Chain
        // refcount for `idx` - the adopt_node precondition.
        Ok(unsafe { adopt_chain_channel(&self.client_store, self.server_id, offer, None) })
    }

    /// Promote a (batch-bound) view into an owned ref that outlives the
    /// batch.
    ///
    /// Sends a synchronous `Claim` request to the server, which atomically
    /// increments the appropriate refcount. On success, the returned
    /// [`crate::node::Ref`] is independent of the originating `QueryMatchSet` and will
    /// release its refcount on drop via the usual `RefEvent::Release` path.
    ///
    /// Fails with a `Server` error if the slot's refcount has already
    /// reached zero (batch released under us), the xid mismatches (slot
    /// recycled), or the server sees excessive contention. The view is
    /// unaffected on failure - it remains valid for the rest of the
    /// batch's lifetime and the caller may retry or abandon.
    pub fn upgrade_view<S: ?Sized + crate::node::StoreView, K: crate::node::RefKindMarker>(
        &mut self,
        view: crate::node::NodeView<'_, S, K>,
    ) -> Result<crate::node::Ref<crate::node::remote::RemoteHandle, K>> {
        self.claim(view.idx(), view.xid(), K::KIND)?;
        let offer = crate::protocol::AdoptionOffer {
            xid: view.xid(),
            idx: view.idx(),
            kind: K::KIND,
        };
        // Safety: claim returned Ok, so the server has incremented the
        // K::KIND refcount for this idx - exactly the precondition
        // documented on RemoteStore::adopt.
        Ok(unsafe { self.client_store.adopt::<K>(offer) })
    }

    /// Consume any new record-type entries from the registry channel and
    /// take them into the schema. Useful for proactively pulling in new
    /// registrations.
    ///
    /// Returns the number of new entries added.
    pub fn refresh_schema(&self) -> usize {
        self.client_store.refresh_schema()
    }

    /// Flush any pending release messages to the server.
    pub fn flush(&mut self) -> Result<()> {
        self.flush_ref_events()
    }

    /// What the server said of itself in its greeting.
    pub fn server_info(&self) -> &ServerInfo {
        &self.server_info
    }

    /// As [`server_info`](Self::server_info), shared.
    pub(crate) fn server_info_rc(&self) -> Rc<ServerInfo> {
        Rc::clone(&self.server_info)
    }

    /// Return the cached disconnect info, if a disconnect has been
    /// observed on this connection. Never probes the server; use
    /// [`check_disconnect`](Self::check_disconnect) for that.
    pub fn disconnect_info(&self) -> Option<&DisconnectInfo> {
        self.cached_disconnect.as_ref()
    }

    /// Take `info` as the disconnect this connection observed, for a test
    /// to stage one the server does not record.
    #[cfg(test)]
    pub(crate) fn stage_disconnect(&mut self, info: DisconnectInfo) {
        self.cached_disconnect = Some(info);
    }

    /// Ask whether the server has torn down this session, without
    /// blocking. Probes the control socket, which the server closes on
    /// any teardown of the connection or of itself, and on end-of-file
    /// samples the disconnect slot and caches it. Returns `None` while
    /// the server is still there, so callers can distinguish "no reason
    /// recorded" from "not disconnected at all".
    pub fn check_disconnect(&mut self) -> Option<&DisconnectInfo> {
        if self.cached_disconnect.is_none() && self.probe_control() != ControlProbe::Closed {
            return None;
        }
        Some(self.sample_disconnect())
    }

    /// Peek at the control socket without blocking or consuming. The
    /// client protocol is strictly request and response, so while no
    /// request is outstanding the socket can only hold end-of-file or
    /// a frame the server had no business sending.
    pub(crate) fn probe_control(&self) -> ControlProbe {
        let mut byte = 0u8;
        // Safety: a one-byte buffer of matching length on an fd this
        // connection owns.
        let n = unsafe {
            libc::recv(
                self.control_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        match n {
            0 => ControlProbe::Closed,
            1.. => ControlProbe::Unsolicited,
            _ => match std::io::Error::last_os_error().kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted => {
                    ControlProbe::Alive
                }
                // Any other failure means the socket is unusable, which
                // for the session is the same as the server being gone.
                _ => ControlProbe::Closed,
            },
        }
    }

    /// Raw fd of the control socket, for a poller to watch alongside
    /// the query sockets. Readable while no request is outstanding
    /// means the server has closed the session; see
    /// [`probe_control`](Self::probe_control).
    pub(crate) fn control_fd(&self) -> RawFd {
        self.stream.get_ref().as_raw_fd()
    }

    /// The connection id assigned by the server.
    pub fn connection_id(&self) -> u64 {
        self.connection_id
    }

    /// The identity of the server instance this connection reached.
    pub fn server_id(&self) -> ServerId {
        self.server_id
    }

    /// The path of the socket the server listened on.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The name the client identified as to the server.
    pub(crate) fn client_name(&self) -> &str {
        &self.client_name
    }

    /// Arm the tripwire so that the server can forcefully kill this client.
    ///
    /// Sets `O_ASYNC` on the tripwire fd and registers it for SIGIO delivery.
    /// When the server closes its end of the pipe, the signal handler reads the
    /// disconnect reason from shared memory. If the reason indicates a
    /// tripwire (the server's explicit signal of session loss), the process
    /// aborts immediately. All other reasons are ignored.
    ///
    /// Requires [`tripwire::install_sigio_handler()`] to have been called first.
    /// Idempotent - calling again after arming is a no-op.
    pub fn install_tripwire(&mut self) -> Result<()> {
        if self.tripwire_index.is_some() {
            return Ok(());
        }

        let raw_fd = self.tripwire.as_raw_fd();

        // Set ourselves as the recipient of SIGIO for this fd.
        let rc = unsafe { libc::fcntl(raw_fd, libc::F_SETOWN, libc::getpid()) };
        if rc == -1 {
            return Err(std::io::Error::last_os_error().into());
        }

        // Set O_ASYNC, preserving existing flags.
        let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
        if flags == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        let rc = unsafe { libc::fcntl(raw_fd, libc::F_SETFL, flags | libc::O_ASYNC) };
        if rc == -1 {
            return Err(std::io::Error::last_os_error().into());
        }

        let idx = tripwire::register(raw_fd, self.status_slot)?;
        self.tripwire_index = Some(idx);

        Ok(())
    }
}

/// The channel name the server sent as `category` and `label`.
fn sent_name(category: &str, label: Option<&str>) -> Result<ChannelName> {
    ChannelName::new(category, label).ok_or_else(|| {
        ClientError::Protocol(protocol::ProtocolError::DecodingError(format!(
            "invalid channel name: {category:?} {label:?}"
        )))
    })
}

/// Adopt a Chain [`AdoptionOffer`] from `server` into a [`ChannelHandle`]
/// named `name`.
///
/// # Safety
/// The server must already have incremented the Chain refcount for
/// `offer.idx` (via a completed `Subscribe`, `Acquire`,
/// `OpenChannelPublications` or `Claim`), matching the precondition of
/// [`crate::node::remote::RemoteStore::adopt_node`].
unsafe fn adopt_chain_channel(
    store: &Rc<RemoteStore>,
    server: ServerId,
    offer: protocol::AdoptionOffer,
    name: Option<ChannelName>,
) -> ChannelHandle {
    debug_assert_eq!(offer.kind, protocol::RefKind::Chain);
    let xid = offer.xid;
    let node = unsafe { store.adopt_node(offer) };
    let resolver: Rc<dyn crate::node::MetaResolver> = store.clone();
    ChannelHandle::new(ChannelReader::new(xid, node), resolver, name, server)
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Unregister from the tripwire registry before the fd is closed.
        if let Some(idx) = self.tripwire_index.take() {
            tripwire::unregister(idx);
        }

        // Flush pending releases so the server can clean up.
        // Ignore errors - the connection may already be closed.
        let _ = self.flush_ref_events();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::Channel;
    use crate::client::channel::Publication;
    use crate::format::RecordId;
    use crate::registry::RecordSpec;
    use crate::server::{Server, ServerSettings};
    use tempfile::tempdir;

    fn pattern(pattern: &str) -> ChannelPattern {
        ChannelPattern::new(pattern).unwrap()
    }

    fn handles(snapshot: ChannelSnapshot) -> Vec<ChannelHandle> {
        snapshot.channels.into_iter().map(|c| c.handle).collect()
    }

    /// A connect to a socket whose listen queue is full gives up when
    /// its timeout passes.
    #[cfg(target_os = "linux")]
    #[test]
    fn connect_gives_up_on_a_full_listen_queue() {
        use nix::sys::socket::{Backlog, bind, listen};
        use std::time::Instant;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let sock = crate::util::unix_stream_socket().unwrap();
        bind(sock.as_raw_fd(), &UnixAddr::new(&path).unwrap()).unwrap();
        listen(&sock, Backlog::new(0).unwrap()).unwrap();
        let _queued = UnixStream::connect(&path).unwrap();

        let start = Instant::now();
        let Err(error) = Connection::connect(&path, "test-client", Duration::from_millis(100))
        else {
            panic!("a connect to a full listen queue should fail");
        };
        assert!(
            matches!(&error, ClientError::Io(e) if e.kind() == io::ErrorKind::WouldBlock),
            "{error:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    /// A client that takes the query fd but never says hello is faulted
    /// after the handshake timeout. The wait for the hello is the one
    /// place the server cannot see the client go away, since it holds
    /// the client end itself, so without the timeout such a query would
    /// live until the connection closed.
    #[test]
    fn missing_query_hello_times_out() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(
            &path,
            None,
            ServerSettings {
                handshake_timeout: 0.2,
                ..Default::default()
            },
        )
        .unwrap();
        server.start_accepting();
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();

        // Open a query by hand and keep the fd without opening the socket.
        let response = client
            .request(protocol::Request::OpenQuery {
                expr: "*".into(),
                options: protocol::QueryOptions::default(),
            })
            .unwrap();
        let protocol::Response::QueryOpened { query_fd, .. } = response else {
            panic!("expected QueryOpened, got {response:?}");
        };
        let _fd = query_fd.into_inner();

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let info = loop {
            if let Some(info) = client.check_disconnect() {
                break info.clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the server should have faulted the connection"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(info.reason, DisconnectReason::ProtocolViolation);
        let message = info.message.as_deref().unwrap_or("");
        assert!(
            message.contains("query") && message.contains("no hello within"),
            "reason should name the query and the timeout, got {message:?}"
        );
    }

    #[test]
    fn connect_to_server() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        assert_eq!(client.server_info().name, "rusty-vessel-server");

        // Ping without payload
        let resp = client.ping(None).unwrap();
        assert_eq!(resp, None);

        // Ping with payload
        let resp = client.ping(Some(b"hello".to_vec())).unwrap();
        assert_eq!(resp, Some(b"hello".to_vec()));
    }

    #[test]
    fn connections_tell_server_instances_apart() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let connect = || Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();

        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let (first, second) = (connect(), connect());
        assert_eq!(first.server_id(), server.server_id());
        assert_eq!(second.server_id(), server.server_id());
        let old_id = server.server_id();
        drop((first, second, server));

        // A new instance on the same path draws its own random id; the
        // two coincide once in 2^32.
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let third = connect();
        assert_eq!(third.server_id(), server.server_id());
        assert_ne!(third.server_id(), old_id);
    }

    #[test]
    fn subscribe_by_name() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        // Create a channel on the server side and write some records
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        ch.write(id, b"hello").unwrap();
        ch.write(id, b"world").unwrap();

        // Register it
        ch.register(server.channel_registry().clone(), "test-channel", None)
            .unwrap();

        // Client connects and subscribes
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let mut readers = handles(client.subscribe(&pattern("test-channel")).unwrap());
        assert_eq!(readers.len(), 1);

        // Read records via the channel handle.
        let reader = &mut readers[0];
        let r1 = reader.next_record().unwrap();
        assert_eq!(r1.data(), b"hello");
        let r2 = reader.next_record().unwrap();
        assert_eq!(r2.data(), b"world");
        assert!(reader.next_record().is_none());
    }

    #[test]
    fn subscribed_channel_ends_when_its_writer_closes_it() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        ch.write(RecordId::new(1).unwrap(), b"hello").unwrap();
        ch.register(server.channel_registry().clone(), "test-channel", None)
            .unwrap();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let mut readers = handles(client.subscribe(&pattern("test-channel")).unwrap());
        let reader = &mut readers[0];
        assert_eq!(reader.next_record().unwrap().data(), b"hello");
        assert!(reader.next_record().is_none());
        assert!(!reader.is_ended());

        drop(ch);
        assert!(reader.is_ended());
    }

    #[test]
    fn channel_handle_outlives_its_connection() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        ch.write(RecordId::new(1).unwrap(), b"hello").unwrap();
        ch.register(server.channel_registry().clone(), "test-channel", None)
            .unwrap();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let mut readers = handles(client.subscribe(&pattern("test-channel")).unwrap());
        drop(client);

        let record = readers[0].next_record().unwrap();
        assert_eq!(record.data(), b"hello");
    }

    #[test]
    fn subscribe_matching_nothing_is_empty() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let snapshot = client.subscribe(&pattern("nonexistent")).unwrap();
        assert!(snapshot.channels.is_empty());
        assert_eq!(snapshot.published_through, 0);
    }

    #[test]
    fn subscribe_ignores_case() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        ch.register(server.channel_registry().clone(), "Test-Channel", None)
            .unwrap();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        assert_eq!(
            handles(client.subscribe(&pattern("TEST-channel")).unwrap()).len(),
            1
        );
        let listed = client.list_channels().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].category(), "Test-Channel");
        assert_eq!(listed[0].labels(), [None]);
    }

    #[test]
    fn publications_carry_each_registration() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let mut before = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        before
            .register(server.channel_registry().clone(), "Before", None)
            .unwrap();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let mut publications = client.open_channel_publications().unwrap();
        let mut after = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        after
            .register(server.channel_registry().clone(), "after-1", None)
            .unwrap();

        let read: Vec<Publication> =
            std::iter::from_fn(|| publications.next_publication()).collect();
        assert_eq!(
            read,
            [
                Publication {
                    publication: 1,
                    name: ChannelName::new("Before", None).unwrap(),
                    xid: before.xid(),
                    idx: before.head().idx(),
                },
                Publication {
                    publication: 2,
                    name: ChannelName::new("after-1", None).unwrap(),
                    xid: after.xid(),
                    idx: after.head().idx(),
                },
            ]
        );
    }

    #[test]
    fn only_opened_channel_publications_hold_their_nodes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let publish = || {
            for i in 0..1000 {
                let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
                ch.register(
                    server.channel_registry().clone(),
                    "c",
                    Some(&format!("{i:04}")),
                )
                .unwrap();
            }
        };

        publish();
        let unheld = server.store().nodes_in_use();
        publish();
        assert_eq!(server.store().nodes_in_use(), unheld);

        let _publications = client.open_channel_publications().unwrap();
        publish();
        assert!(server.store().nodes_in_use() > unheld);
    }

    #[test]
    fn publication_record_type_is_internal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();

        let store = client.record_store();
        assert!(store.internal_record_type("_channel_publication").is_some());
        assert!(store.record_types().is_empty());
        assert!(
            client
                .describe_query("_channel_publication", protocol::QueryOptions::default())
                .is_err()
        );
    }

    #[test]
    fn subscribe_takes_a_pattern() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let mut channels = Vec::new();
        for (category, label) in [("a", "One"), ("A", "two"), ("b", "one")] {
            let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
            ch.register(server.channel_registry().clone(), category, Some(label))
                .unwrap();
            channels.push(ch);
        }

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let snapshot = client.subscribe(&pattern("A")).unwrap();
        assert_eq!(snapshot.published_through, 3);
        let found: Vec<(u64, String)> = snapshot
            .channels
            .iter()
            .map(|c| (c.publication, c.handle.name().unwrap().to_string()))
            .collect();
        assert_eq!(found, [(1, "a(One)".into()), (2, "A(two)".into())]);
        assert_eq!(
            client.subscribe(&pattern("a(T*)")).unwrap().channels.len(),
            1
        );
        for (category, globs) in [("a*", vec!["*"]), ("a", vec![]), ("a", vec!["b c"])] {
            assert!(matches!(
                client.request(protocol::Request::Subscribe {
                    category: category.into(),
                    globs: globs.into_iter().map(String::from).collect(),
                }),
                Ok(protocol::Response::SubscribeError { .. })
            ));
        }
    }

    #[test]
    fn acquire_takes_a_published_channel() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let mut publications = client.open_channel_publications().unwrap();

        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        ch.write(RecordId::new(1).unwrap(), b"hello").unwrap();
        ch.register(server.channel_registry().clone(), "Events", None)
            .unwrap();
        let publication = publications.next_publication().unwrap();
        let mut handle = client
            .acquire("EVENTS", publication.publication)
            .unwrap()
            .unwrap();
        assert_eq!(handle.name().unwrap().to_string(), "Events");
        assert_eq!(handle.next_record().unwrap().data(), b"hello");

        drop(ch);
        assert!(
            client
                .acquire(publication.name.category(), publication.publication)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn subscribe_and_release() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        // Create and register a channel
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        ch.write(id, b"data").unwrap();
        ch.register(server.channel_registry().clone(), "release-test", None)
            .unwrap();

        // Client subscribes - server increments a refcount
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let initial_nodes = server.store().nodes_in_use();
        let readers = handles(client.subscribe(&pattern("release-test")).unwrap());
        assert_eq!(readers.len(), 1);

        // Drop the client-side readers - triggers the release callback
        drop(readers);

        // Flush the pending release to the server
        client.flush().unwrap();

        // Give the server a moment to process
        std::thread::sleep(Duration::from_millis(100));

        // Server's refcount should be back to where it was
        assert_eq!(server.store().nodes_in_use(), initial_nodes);
    }

    #[test]
    fn subscribe_multi_node_chain() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        // Create a channel and write enough data to span multiple nodes
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        let data = vec![0xABu8; 2000];
        for _ in 0..10 {
            ch.write(id, &data).unwrap();
        }
        assert!(ch.chain_length() > 1, "test requires multi-node chain");

        ch.register(server.channel_registry().clone(), "multi-node", None)
            .unwrap();

        // Client subscribes and reads all records across node boundaries
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let mut readers = handles(client.subscribe(&pattern("multi-node")).unwrap());
        assert_eq!(readers.len(), 1);

        let reader = &mut readers[0];
        let mut count = 0;
        while reader.next_record().is_some() {
            count += 1;
        }
        assert_eq!(count, 10);
    }

    #[test]
    fn subscribe_checkpoint_frees_earlier_nodes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        // Create a channel spanning multiple nodes
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        let data = vec![0xCDu8; 2000];
        for _ in 0..10 {
            ch.write(id, &data).unwrap();
        }
        let chain_len = ch.chain_length();
        assert!(chain_len > 1);

        ch.register(server.channel_registry().clone(), "checkpoint-test", None)
            .unwrap();

        // Client subscribes
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let mut readers = handles(client.subscribe(&pattern("checkpoint-test")).unwrap());

        // Drop the channel so only the client's subscription keeps nodes alive
        drop(ch);

        let nodes_before = server.store().nodes_in_use();

        // Read all records. Each iteration's record drops at the end
        // of the if-let test, decrementing record_count to zero, which
        // fires reader.checkpoint() inside ChannelRecord::drop. By the
        // end of the loop the cursor's anchor has been advanced across
        // every read node.
        let reader = &mut readers[0];
        while reader.next_record().is_some() {}

        // Flush the transfer message to the server
        client.flush().unwrap();

        // Give the server time to process
        std::thread::sleep(Duration::from_millis(100));

        // Server should have freed earlier nodes, keeping only the last
        let nodes_after = server.store().nodes_in_use();
        assert!(
            nodes_after < nodes_before,
            "checkpoint should free earlier nodes: before={}, after={}",
            nodes_before,
            nodes_after
        );
    }

    use rusty_fork::rusty_fork_test;

    rusty_fork_test! {
        /// End-to-end test of the tripwire mechanism.
        ///
        /// The test body runs inside a rusty-fork subprocess so the inner
        /// `libc::fork()` can't inherit FDs from sibling tests. The parent
        /// process runs the server; the forked child connects as a client,
        /// arms the tripwire, and sleeps. The parent trips the connection
        /// via `Server::trip_connection()` and verifies the child was
        /// killed by SIGABRT.
        #[test]
        fn trip_connection_aborts_client() {
            use crate::client::tripwire;
            use std::io::{Read, Write};

            let dir = tempdir().unwrap();
            let path = dir.path().join("listen");
            let server = Server::new(&path, None, ServerSettings::default()).unwrap();
            server.start_accepting();

            // Sync pipe: child writes a byte once the tripwire is armed.
            let (sync_reader, sync_writer) = std::io::pipe().unwrap();

            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");

            if pid == 0 {
                // === CHILD PROCESS (client) ===
                drop(sync_reader);

                // Forget the server - its background thread doesn't exist in
                // the child (fork only copies the calling thread), so Drop
                // would hang on join().
                std::mem::forget(server);

                tripwire::install_sigio_handler().unwrap();

                let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
                client.install_tripwire().unwrap();

                let mut w = sync_writer;
                let _ = w.write_all(&[0x01]);
                drop(w);

                std::thread::sleep(Duration::from_secs(10));
                std::process::exit(42);
            }

            // === PARENT PROCESS (server) ===
            drop(sync_writer);

            let mut r = sync_reader;
            let mut buf = [0u8; 1];
            r.read_exact(&mut buf).unwrap();

            // The server lists a connection once its handshake is done
            // on its side, which can be after the client's side is.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let connections = loop {
                let connections = server.connections();
                if !connections.is_empty() {
                    break connections;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the server should have listed the connection"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(connections.len(), 1);
            let connection_id = connections[0].connection_id;
            assert!(server.trip_connection(connection_id, Some("test kill")));

            let mut status: libc::c_int = 0;
            let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
            assert_eq!(rc, pid, "waitpid failed");

            assert!(
                libc::WIFSIGNALED(status),
                "child was not killed by a signal (status=0x{:x})",
                status
            );
            assert_eq!(
                libc::WTERMSIG(status),
                libc::SIGABRT,
                "child was killed by signal {}, expected SIGABRT",
                libc::WTERMSIG(status),
            );
        }

        /// End-to-end test of the cheap shutdown path.
        ///
        /// The child runs the server, and on request flags a shutdown and
        /// exits the process without any graceful per-connection teardown --
        /// so each connection slot stays `NotSet` and only the server-wide
        /// flag is set. The parent connects, opens a query, triggers the
        /// shutdown, and verifies its blocked `recv()` reports the server-wide
        /// `Shutdown` reason and message rather than an unexplained `NotSet`.
        #[test]
        fn cheap_shutdown_reports_shutdown_with_message() {
            use crate::protocol::QueryOptions;
            use std::io::{Read, Write};

            let dir = tempdir().unwrap();
            let path = dir.path().join("listen");

            // Server -> client: "listening". Client -> server: "shut down now".
            let (ready_reader, ready_writer) = std::io::pipe().unwrap();
            let (go_reader, go_writer) = std::io::pipe().unwrap();

            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");

            if pid == 0 {
                // === CHILD PROCESS (server) ===
                drop(ready_reader);
                drop(go_writer);

                let server = Server::new(&path, None, ServerSettings::default()).unwrap();
                server.start_accepting();

                let mut ready = ready_writer;
                ready.write_all(&[0x01]).unwrap();
                drop(ready);

                let mut go = go_reader;
                let mut buf = [0u8; 1];
                let _ = go.read_exact(&mut buf);

                // Cheap shutdown: flag it, then exit without running Drop, so
                // no connection slot is touched.
                server.flag_shutdown(Some("maintenance"));
                std::process::exit(0);
            }

            // === PARENT PROCESS (client) ===
            drop(ready_writer);
            drop(go_reader);

            let mut ready = ready_reader;
            let mut buf = [0u8; 1];
            ready.read_exact(&mut buf).unwrap();

            let mut client =
                Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
            let query = client.open_query("*", QueryOptions::default()).unwrap();

            // Release the server to shut down, then block for the disconnect.
            let mut go = go_writer;
            go.write_all(&[0x01]).unwrap();
            drop(go);

            let err = match query.recv() {
                Ok(_) => panic!("recv should fail once the server shuts down"),
                Err(e) => e,
            };
            let ClientError::Disconnected(info) = &err else {
                panic!("expected Disconnected, got {err:?}");
            };
            assert_eq!(info.reason, DisconnectReason::Shutdown);
            assert_eq!(info.message.as_deref(), Some("maintenance"));

            let mut status: libc::c_int = 0;
            unsafe { libc::waitpid(pid, &mut status, 0) };
        }
    }

    #[test]
    fn record_meta_available_after_connect() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        // Register record types before client connects
        let m1 = server
            .record_registry()
            .register(RecordSpec::new("temperature"))
            .unwrap();
        let m2 = server
            .record_registry()
            .register(RecordSpec::new("pressure"))
            .unwrap();

        // Write records using the registered IDs
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        ch.write(m1.id(), b"25.0").unwrap();
        ch.write(m2.id(), b"1013.25").unwrap();
        ch.register(server.channel_registry().clone(), "sensors", None)
            .unwrap();

        // Client connects - refresh_schema is called automatically
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let mut readers = handles(client.subscribe(&pattern("sensors")).unwrap());
        assert_eq!(readers.len(), 1);

        let reader = &mut readers[0];
        let r1 = reader.next_record().unwrap();
        assert_eq!(r1.data(), b"25.0");
        assert_eq!(r1.meta().name(), "temperature");
        assert_eq!(r1.meta().id(), m1.id());

        let r2 = reader.next_record().unwrap();
        assert_eq!(r2.data(), b"1013.25");
        assert_eq!(r2.meta().name(), "pressure");
        assert_eq!(r2.meta().id(), m2.id());

        assert!(reader.next_record().is_none());
    }

    /// A past-only query's stream is: end-of-past marker, then the
    /// server's clean close (surfaced as an error on the next recv).
    #[test]
    fn past_only_recv_yields_marker_then_close() {
        use crate::client::query::QueryRecv;
        use crate::protocol::{QueryOptions, ReplayMode};

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let query = client
            .open_query(
                "*",
                QueryOptions {
                    replay: ReplayMode::PastOnly,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            query.settings().replay,
            ReplayMode::PastOnly,
            "replay mode is binding and echoed 1:1"
        );
        assert_eq!(
            query.settings().history_window,
            Some(Duration::from_secs(60)),
            "default settings advertise depth * tick as the nominal window"
        );

        match query.recv() {
            Ok(QueryRecv::PastComplete { oldest }) => {
                assert!(oldest.is_none(), "empty replay carries no oldest timestamp")
            }
            Ok(QueryRecv::Batch(_)) => panic!("empty past must not produce a batch"),
            Err(e) => panic!("marker recv failed: {e:?}"),
        }
        assert!(
            query.recv().is_err(),
            "after the marker the server closes the past-only query socket"
        );
    }

    /// Regression: when the server goes away while a query is open, the
    /// blocked `recv()` must surface a `Disconnected` carrying the
    /// server's recorded reason, not leak the raw `read_exact` IO error
    /// ("failed to fill whole buffer"). The query socket EOFs once the
    /// server drops; the reason is sampled from the shared-memory slot.
    #[test]
    fn query_recv_reports_disconnect_when_server_goes_away() {
        use crate::protocol::QueryOptions;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let query = client.open_query("*", QueryOptions::default()).unwrap();

        // No records are written, so recv() blocks until the server's
        // teardown closes the query socket.
        drop(server);

        let err = match query.recv() {
            Ok(_) => panic!("recv should fail once the server has gone away"),
            Err(e) => e,
        };
        let ClientError::Disconnected(info) = &err else {
            panic!("query recv should report Disconnected, not a raw IO error; got {err:?}");
        };
        assert!(
            matches!(
                info.reason,
                DisconnectReason::Shutdown | DisconnectReason::NotSet
            ),
            "unexpected disconnect reason: {:?}",
            info.reason
        );
    }

    /// The precedence in `read_disconnect_slot`: a specific per-connection
    /// reason wins; otherwise the server-wide flag is the fallback; otherwise
    /// the ending is unexplained (`NotSet` if the slot matches, else `Unknown`).
    #[test]
    fn read_disconnect_slot_precedence() {
        use crate::format::{ConnectionSlot, DISCONNECT_MESSAGE_MAX, DisconnectStatus};
        use std::sync::atomic::AtomicU8;

        // Build a status slot carrying `reason` and `msg`. Used both for the
        // per-connection slot and the server-wide one (sentinel id).
        fn slot(connection_id: u64, reason: DisconnectReason, msg: &str) -> ConnectionSlot {
            let mut message = [0u8; DISCONNECT_MESSAGE_MAX];
            message[..msg.len()].copy_from_slice(msg.as_bytes());
            ConnectionSlot {
                connection_id,
                disconnect: DisconnectStatus {
                    reason: AtomicU8::new(reason as u8),
                    message,
                },
            }
        }
        fn call(s: &mut ConnectionSlot, global: &mut ConnectionSlot, id: u64) -> DisconnectInfo {
            read_disconnect_slot(NonNull::from(s), id, NonNull::from(global))
        }

        let running = || slot(u64::MAX, DisconnectReason::NotSet, "");
        let shutting_down = |msg| slot(u64::MAX, DisconnectReason::Shutdown, msg);

        // NotSet + flag set -> Shutdown, carrying the server-wide message.
        let info = call(
            &mut slot(7, DisconnectReason::NotSet, ""),
            &mut shutting_down("maint"),
            7,
        );
        assert_eq!(info.reason, DisconnectReason::Shutdown);
        assert_eq!(info.message.as_deref(), Some("maint"));

        // A specific per-connection reason wins over the flag.
        let info = call(
            &mut slot(7, DisconnectReason::Tripwire, ""),
            &mut shutting_down("maint"),
            7,
        );
        assert_eq!(info.reason, DisconnectReason::Tripwire);

        // NotSet + flag clear -> NotSet (genuine crash or kill).
        let info = call(
            &mut slot(7, DisconnectReason::NotSet, ""),
            &mut running(),
            7,
        );
        assert_eq!(info.reason, DisconnectReason::NotSet);

        // Slot reused (id mismatch) + flag set -> Shutdown overrides Unknown.
        let info = call(
            &mut slot(7, DisconnectReason::NotSet, ""),
            &mut shutting_down("bye"),
            999,
        );
        assert_eq!(info.reason, DisconnectReason::Shutdown);
        assert_eq!(info.message.as_deref(), Some("bye"));

        // Slot reused + flag clear -> Unknown.
        let info = call(
            &mut slot(7, DisconnectReason::NotSet, ""),
            &mut running(),
            999,
        );
        assert_eq!(info.reason, DisconnectReason::Unknown);
    }

    #[test]
    fn record_meta_refresh_after_connect() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        // Register one type before connection
        let m1 = server
            .record_registry()
            .register(RecordSpec::new("known"))
            .unwrap();

        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        ch.write(m1.id(), b"first").unwrap();
        ch.register(server.channel_registry().clone(), "data", None)
            .unwrap();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();

        // Register a new type AFTER the client connected
        let m2 = server
            .record_registry()
            .register(RecordSpec::new("late"))
            .unwrap();
        ch.write(m2.id(), b"second").unwrap();

        let mut readers = handles(client.subscribe(&pattern("data")).unwrap());
        let reader = &mut readers[0];

        // First record has known metadata - cache hit
        let r1 = reader.next_record().unwrap();
        assert_eq!(r1.meta().name(), "known");

        // Second record's metadata is on the server's registry channel but
        // not yet in the client's array. Auto-refresh inside next_record
        // drains the channel transparently; the lookup succeeds.
        let r2 = reader.next_record().unwrap();
        assert_eq!(r2.data(), b"second");
        assert_eq!(r2.meta().name(), "late");
        assert_eq!(r2.meta().id(), m2.id());

        // The auto-refresh that resolved m2 took it in.
        assert_eq!(client.record_store().highest_record_id(), m2.id().get());

        // Explicit refresh now finds nothing new.
        assert_eq!(client.refresh_schema(), 0);

        assert!(reader.next_record().is_none());
    }

    /// A refresh finds each registration, through the registry channel's
    /// nodes, and nothing when there is none.
    #[test]
    fn refresh_finds_each_registration_through_the_registry_nodes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        for i in 0..300 {
            assert_eq!(client.refresh_schema(), 0, "before registration {i}");
            server
                .record_registry()
                .register(RecordSpec::new(&format!("late_{i}")).format("%u16:code"))
                .unwrap();
            assert_eq!(client.refresh_schema(), 1, "registration {i}");
        }
    }

    #[test]
    fn unknown_record_renders_as_phantom_on_client() {
        use crate::node::RecordMeta;
        use crate::protocol::{DisplaySegment, RecordSchema};

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        // One genuinely registered record type
        let m1 = server
            .record_registry()
            .register(RecordSpec::new("known"))
            .unwrap();

        // A second type whose metadata is in the server's store but never
        // went through RecordTypeRegistry::register, so the server accepts
        // its records and the registry channel carries no entry for it.
        let unpublished_id = RecordId::new(50_000).unwrap();
        let meta = RecordMeta::from_schema(RecordSchema {
            id: unpublished_id,
            name: "unpublished".into(),
            doc: None,
            format: None,
            fields: Vec::new(),
            display: None,
            display_segments: vec![DisplaySegment::RawHex],
            once: false,
            unlisted: false,
            internal: false,
        });
        // SAFETY: the registry has assigned one id, far below this slot.
        unsafe { server.store().store_record_meta(Box::new(meta)) };

        // Write a registered record, then an unpublished one.
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        ch.write(m1.id(), b"first").unwrap();
        ch.write(unpublished_id, b"unpublished").unwrap();
        ch.register(server.channel_registry().clone(), "data", None)
            .unwrap();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let mut readers = handles(client.subscribe(&pattern("data")).unwrap());
        let reader = &mut readers[0];

        // First record resolves cleanly.
        let r1 = reader.next_record().unwrap();
        assert_eq!(r1.meta().name(), "known");

        // Second record's id never reached the registry channel, so the auto-
        // refresh drain finds nothing and the store installs a phantom
        // meta. The iterator yields a record pointing at the phantom.
        let r2 = reader.next_record().unwrap();
        assert_eq!(r2.id(), unpublished_id);
        assert_eq!(r2.meta().id(), unpublished_id);
        assert!(r2.meta().is_phantom());
        assert_eq!(r2.meta().name(), "_unknown_record_50000");
        assert_eq!(format!("{}", r2), "<UnknownRecord:50000>");

        // Cursor advanced; next call yields None.
        assert!(reader.next_record().is_none());
        drop(readers);

        // The phantom resolved by id, but it is plumbing like the
        // registry's own record type: enumeration shows only `known`, so
        // a `*` glob or a schema dump on this client never meets either.
        let names: Vec<&str> = client
            .record_store()
            .record_types()
            .iter()
            .map(|m| m.name())
            .collect();
        assert_eq!(names, ["known"]);
    }

    #[test]
    fn end_to_end_typed_records() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        // Declare a typed record with the macro
        crate::rusty_vessel_record!(Weather {
            name: "weather",
            display: "{city} {temperature:.1}C {status}",
            fields: {
                temperature: f32,
                humidity: u8,
                status: enum(Clear, Cloudy, Rain, Snow),
                city: str,
            }
        });

        // Register and write records on the server side
        let weather = Weather::register(server.record_registry()).unwrap();

        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        weather
            .write(&mut ch, 22.5f32, 65u8, WeatherStatus::Clear, "Oslo")
            .unwrap();
        weather
            .write(&mut ch, -3.0f32, 90u8, WeatherStatus::Snow, "Tromsø")
            .unwrap();

        ch.register(server.channel_registry().clone(), "weather", None)
            .unwrap();

        // Client connects via Unix socket and subscribes
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let mut readers = handles(client.subscribe(&pattern("weather")).unwrap());
        assert_eq!(readers.len(), 1);

        let reader = &mut readers[0];

        // Read first record - verify typed field access
        {
            let r1 = reader.next_record().unwrap();
            assert_eq!(r1.meta().name(), "weather");
            let fields = r1.meta().fields();
            assert_eq!(fields.len(), 4);
            assert_eq!(fields[0].read_f32(r1.data()).unwrap(), 22.5f32);
            assert_eq!(fields[1].read_u8(r1.data()).unwrap(), 65u8);
            assert_eq!(fields[2].read_enum(r1.data()).unwrap(), "Clear");
            assert_eq!(fields[2].read_u8(r1.data()).unwrap(), 0); // Clear = 0
            assert_eq!(fields[3].read_str(r1.data()).unwrap(), b"Oslo");

            // Verify enum reverse lookup
            assert_eq!(fields[2].enum_value("Snow"), Some(3));
            assert_eq!(fields[2].enum_value("snow"), Some(3)); // case-insensitive

            // Verify Display formatting
            assert_eq!(format!("{}", r1), "Oslo 22.5C Clear");
        }

        // Read second record
        {
            let r2 = reader.next_record().unwrap();
            let fields = r2.meta().fields();
            assert_eq!(fields[0].read_f32(r2.data()).unwrap(), -3.0f32);
            assert_eq!(fields[2].read_enum(r2.data()).unwrap(), "Snow");
            assert_eq!(format!("{}", r2), "Tromsø -3.0C Snow");
        }

        assert!(reader.next_record().is_none());
    }

    #[test]
    fn query_receives_finalized_transaction() {
        use crate::format::Xid;
        use crate::protocol::QueryOptions;
        use crate::transaction::TransactionMut;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        // Register a record type
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        let record_id = server.record_id("status");

        // Connect client and open a query
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let query_reader = client.open_query("*", QueryOptions::default()).unwrap();

        // Create a transaction on the server, write a record, and finalize (drop)
        {
            let xid = Xid::new(100).unwrap();
            let mut tx = TransactionMut::new_root(
                xid,
                0,
                server.store().clone(),
                server.query_registry().clone(),
            )
            .unwrap();
            tx.channel_mut()
                .write(record_id, &42u16.to_le_bytes())
                .unwrap();
        }

        // Give the async delivery task a moment to send the batch
        std::thread::sleep(Duration::from_millis(100));

        // Client receives the batch
        let batch = query_reader.recv().unwrap().into_batch().unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.dropped(), 0);

        // Iterate the matched transaction and read its records
        let m = batch.transactions().next().unwrap();
        assert_eq!(m.xid(), Xid::new(100).unwrap());
        assert!(
            m.context().is_none(),
            "match without context must not carry context"
        );

        let mut chain = m.records();
        let record = chain.next_record().unwrap();
        assert_eq!(record.id, record_id);
        assert_eq!(record.data, &42u16.to_le_bytes());

        // Drop batch sends ack
        drop(batch);
    }

    #[test]
    fn query_match_walker_formats_tree() {
        use crate::format::Xid;
        use crate::node::{NodeView, StoreView, Tree};
        use crate::protocol::QueryOptions;
        use crate::transaction::TransactionMut;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        // Register two record types so records carry metadata.
        let status = server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        let note = server
            .record_registry()
            .register(RecordSpec::new("note"))
            .unwrap();

        // Open a query with context.
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let query_reader = client
            .open_query(
                "*",
                QueryOptions {
                    with_context: true,
                    ..Default::default()
                },
            )
            .unwrap();

        // Build a transaction with one linked child; write records on both.
        {
            let mut root = TransactionMut::new_root(
                Xid::new(100).unwrap(),
                0,
                server.store().clone(),
                server.query_registry().clone(),
            )
            .unwrap();
            root.channel_mut()
                .write(status.id(), &200u16.to_le_bytes())
                .unwrap();
            root.channel_mut().write(note.id(), b"hello").unwrap();

            let mut child = root
                .spawn_child(Xid::new(101).unwrap(), root.level() + 1)
                .unwrap();
            child
                .channel_mut()
                .write(status.id(), &404u16.to_le_bytes())
                .unwrap();
            child.channel_mut().write(note.id(), b"world").unwrap();
            // Drops finalize: child first, then root.
        }

        // Let the delivery task send the batch.
        std::thread::sleep(Duration::from_millis(100));

        let batch = query_reader.recv().unwrap().into_batch().unwrap();
        assert_eq!(batch.len(), 1, "expected one matched transaction");
        let m = batch.transactions().next().unwrap();
        let tx = m.context().expect("context match must carry context");
        assert_eq!(tx.xid(), Xid::new(100).unwrap());
        assert_eq!(tx.link_count(), 1, "root should have one linked child");

        // Recursive walker: mirrors what a varnishlog-style printer would do.
        // Each line is prefixed with indentation reflecting tree depth.
        fn walk<'a, S: ?Sized + StoreView>(
            node: NodeView<'a, S, Tree>,
            depth: usize,
            out: &mut Vec<String>,
        ) {
            let indent = "  ".repeat(depth);
            out.push(format!("{indent}tx xid={}", node.xid().get()));
            let mut chain = node.records();
            while let Some(rec) = chain.next_record() {
                out.push(format!("{indent}  {}={}", rec.meta.name(), rec));
            }
            for i in 0..node.link_count() {
                walk(node.link(i).unwrap(), depth + 1, out);
            }
        }

        let mut out = Vec::new();
        walk(tx, 0, &mut out);

        // Expect: root xid line + 2 records, then child xid + 2 records = 6 lines.
        assert_eq!(out.len(), 6, "unexpected output:\n{}", out.join("\n"));
        assert!(out[0].starts_with("tx xid=100"));
        assert!(out[1].contains("status="));
        assert!(out[2].contains("note="));
        assert!(out[3].starts_with("  tx xid=101"));
        assert!(out[4].contains("status="));
        assert!(out[5].contains("note="));

        // Sanity-check enrichment: records carry meta references.
        let m_again = batch.transactions().next().unwrap();
        let tx_again = m_again.context().expect("context match must carry context");
        let mut chain = tx_again.records();
        let first = chain.next_record().unwrap();
        assert_eq!(first.meta.name(), "status");
        assert_eq!(first.data, &200u16.to_le_bytes());

        drop(batch);
    }

    #[test]
    fn upgrade_view_query_outlives_batch() {
        use crate::format::Xid;
        use crate::protocol::QueryOptions;
        use crate::transaction::TransactionMut;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        let record_id = server.record_id("status");

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let query_reader = client.open_query("*", QueryOptions::default()).unwrap();

        {
            let xid = Xid::new(200).unwrap();
            let mut tx = TransactionMut::new_root(
                xid,
                0,
                server.store().clone(),
                server.query_registry().clone(),
            )
            .unwrap();
            tx.channel_mut()
                .write(record_id, &123u16.to_le_bytes())
                .unwrap();
        }

        std::thread::sleep(Duration::from_millis(100));

        let owned = {
            let batch = query_reader.recv().unwrap().into_batch().unwrap();
            assert_eq!(batch.len(), 1);
            let m = batch.transactions().next().unwrap();
            let owned = client.upgrade_view(m.as_view()).unwrap();
            // Drop batch and m so the AckGuard fires; the claim ref
            // keeps `owned` alive across the ack.
            drop((batch, m));
            owned
        };

        // Read records via the owned ref after the batch has been acked.
        assert_eq!(owned.xid(), Xid::new(200).unwrap());
        let mut records = owned.raw_records();
        let record = records.next().unwrap();
        assert_eq!(record.id, record_id);
        assert_eq!(record.data, &123u16.to_le_bytes());
    }

    #[test]
    fn open_channel_view_reads_records_by_idx_xid() {
        use crate::format::Xid;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let record_id = server
            .record_registry()
            .register(RecordSpec::new("value"))
            .unwrap()
            .id();

        // A server-side node the reader "knows" out-of-band by (idx, xid).
        let xid = Xid::new(200).unwrap();
        let mut ch = Channel::new(xid, server.store().clone(), None).unwrap();
        ch.write(record_id, &123u16.to_le_bytes()).unwrap();
        let idx = ch.head().idx();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();

        // Open a channel view purely from the raw (idx, xid); no name.
        let mut handle = client.open_channel_view(idx, xid).unwrap();
        assert_eq!(handle.name(), None, "a node-view carries no channel name");

        let rec = handle
            .next_record()
            .expect("record written before open is visible");
        assert_eq!(rec.id(), record_id);
        assert_eq!(rec.data(), &123u16.to_le_bytes());

        // Real-time: a record appended after opening is observed too.
        ch.write(record_id, &456u16.to_le_bytes()).unwrap();
        let rec2 = handle
            .next_record()
            .expect("record appended after open is observed live");
        assert_eq!(rec2.data(), &456u16.to_le_bytes());
    }

    #[test]
    fn open_channel_view_rejects_stale_xid() {
        use crate::format::Xid;
        use crate::protocol::ClaimErrorReason;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        // Keep `ch` alive so the slot keeps xid 200 and a nonzero refcount.
        let xid = Xid::new(200).unwrap();
        let ch = Channel::new(xid, server.store().clone(), None).unwrap();
        let idx = ch.head().idx();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();

        // A different xid at the same slot: the reuse-race guard rejects it
        // rather than handing back a view of whatever now occupies the slot.
        // (matches! avoids requiring ChannelHandle: Debug for the Ok arm.)
        let stale = Xid::new(201).unwrap();
        let result = client.open_channel_view(idx, stale);
        assert!(
            matches!(
                result,
                Err(ClientError::Claim(ClaimErrorReason::XidMismatch))
            ),
            "expected XidMismatch on a recycled/stale (idx, xid)"
        );
    }

    #[test]
    fn upgrade_view_context_query_outlives_batch() {
        use crate::format::Xid;
        use crate::protocol::QueryOptions;
        use crate::transaction::TransactionMut;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        let status = server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let query_reader = client
            .open_query(
                "*",
                QueryOptions {
                    with_context: true,
                    ..Default::default()
                },
            )
            .unwrap();

        {
            let mut root = TransactionMut::new_root(
                Xid::new(300).unwrap(),
                0,
                server.store().clone(),
                server.query_registry().clone(),
            )
            .unwrap();
            root.channel_mut()
                .write(status.id(), &200u16.to_le_bytes())
                .unwrap();

            let mut child = root
                .spawn_child(Xid::new(301).unwrap(), root.level() + 1)
                .unwrap();
            child
                .channel_mut()
                .write(status.id(), &404u16.to_le_bytes())
                .unwrap();
        }

        std::thread::sleep(Duration::from_millis(100));

        let owned = {
            let batch = query_reader.recv().unwrap().into_batch().unwrap();
            assert_eq!(batch.len(), 1);
            let m = batch.transactions().next().unwrap();
            let view = m.context().expect("context match must carry context");
            let owned = client.upgrade_view(view).unwrap();
            // Drop batch and m so the AckGuard fires; the claim ref
            // keeps `owned` alive across the ack.
            drop((batch, m));
            owned
        };

        // Walk root -> child via the owned tree ref after batch ack.
        assert_eq!(owned.xid(), Xid::new(300).unwrap());
        assert_eq!(owned.link_count(), 1);
        let child_owned = owned.link(0).unwrap();
        assert_eq!(child_owned.xid(), Xid::new(301).unwrap());
    }

    #[test]
    fn query_delivers_only_matching_transactions() {
        use crate::format::Xid;
        use crate::protocol::QueryOptions;
        use crate::transaction::TransactionMut;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        let status = server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        let marker = server
            .record_registry()
            .register(RecordSpec::new("marker").format("%u8:flag"))
            .unwrap();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let query_reader = client
            .open_query("status", QueryOptions::default())
            .unwrap();

        // Transaction 1: only contains marker - should not match.
        {
            let mut tx = TransactionMut::new_root(
                Xid::new(10).unwrap(),
                0,
                server.store().clone(),
                server.query_registry().clone(),
            )
            .unwrap();
            tx.channel_mut().write(marker.id(), &[1u8]).unwrap();
        }

        // Transaction 2: contains status - should match.
        {
            let mut tx = TransactionMut::new_root(
                Xid::new(11).unwrap(),
                0,
                server.store().clone(),
                server.query_registry().clone(),
            )
            .unwrap();
            tx.channel_mut()
                .write(status.id(), &200u16.to_le_bytes())
                .unwrap();
        }

        std::thread::sleep(Duration::from_millis(100));

        let batch = query_reader.recv().unwrap().into_batch().unwrap();
        let offers: Vec<_> = batch.transactions().collect();
        assert_eq!(offers.len(), 1, "only the status-carrying tx should match");
        assert_eq!(offers[0].xid(), Xid::new(11).unwrap());
    }

    #[test]
    fn query_without_context_yields_no_context() {
        use crate::format::Xid;
        use crate::protocol::QueryOptions;
        use crate::transaction::TransactionMut;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let status = server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let query_reader = client
            .open_query("status", QueryOptions::default())
            .unwrap();

        {
            let mut tx = TransactionMut::new_root(
                Xid::new(20).unwrap(),
                0,
                server.store().clone(),
                server.query_registry().clone(),
            )
            .unwrap();
            tx.channel_mut()
                .write(status.id(), &201u16.to_le_bytes())
                .unwrap();
        }

        std::thread::sleep(Duration::from_millis(100));

        let batch = query_reader.recv().unwrap().into_batch().unwrap();
        let m = batch.transactions().next().unwrap();
        assert_eq!(m.xid(), Xid::new(20).unwrap());
        assert!(
            m.context().is_none(),
            "match without context must not surface a context tree"
        );
    }

    #[test]
    fn context_match_identifies_matched_transaction() {
        use crate::format::Xid;
        use crate::protocol::QueryOptions;
        use crate::transaction::TransactionMut;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let status = server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
        let query_reader = client
            .open_query(
                "status",
                QueryOptions {
                    with_context: true,
                    ..Default::default()
                },
            )
            .unwrap();

        // Build a tree where only the *child* writes a record matching the
        // predicate; the root writes nothing of interest. The match should
        // identify the child, not the root.
        let root_xid = Xid::new(50).unwrap();
        let child_xid = Xid::new(51).unwrap();
        {
            let mut root = TransactionMut::new_root(
                root_xid,
                0,
                server.store().clone(),
                server.query_registry().clone(),
            )
            .unwrap();
            let mut child = root.spawn_child(child_xid, root.level() + 1).unwrap();
            child
                .channel_mut()
                .write(status.id(), &500u16.to_le_bytes())
                .unwrap();
        }

        std::thread::sleep(Duration::from_millis(100));

        let batch = query_reader.recv().unwrap().into_batch().unwrap();
        assert_eq!(batch.len(), 1);
        let m = batch.transactions().next().unwrap();
        assert_eq!(
            m.xid(),
            child_xid,
            "match xid should identify the child that satisfied the predicate"
        );
        let ctx = m
            .context()
            .expect("context match must surface a context tree");
        assert_eq!(ctx.xid(), root_xid, "context should point at the tree root");
    }

    #[test]
    fn open_query_with_unknown_tag_returns_error() {
        use crate::protocol::QueryOptions;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();

        // "nosuchthing" is not registered - compile should fail.
        let Err(err) = client.open_query("nosuchthing", QueryOptions::default()) else {
            panic!("query with unknown tag should have failed");
        };
        let msg = err.to_string();
        assert!(
            msg.contains("unknown record tag") && msg.contains("nosuchthing"),
            "error message did not identify the problem: {msg}"
        );
    }

    #[test]
    fn server_clamps_buffer_capacity_observably() {
        use crate::protocol::QueryOptions;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        // Server's max is 1024 (ServerSettings::default().query_buffer_capacity).
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();

        // Hint above the server's max should be clamped down.
        let reader = client
            .open_query(
                "*",
                QueryOptions {
                    buffer_capacity: Some(8192),
                    with_context: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            reader.buffer_capacity(),
            1024,
            "server should clamp the hint down to its configured max"
        );
        assert!(
            reader.has_context(),
            "with_context is binding; server respects it 1:1"
        );

        // Hint below the max is honored as-is.
        let reader = client
            .open_query(
                "*",
                QueryOptions {
                    buffer_capacity: Some(64),
                    with_context: false,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(reader.buffer_capacity(), 64);
        assert!(!reader.has_context());

        // No hint => server's default (== max).
        let reader = client.open_query("*", QueryOptions::default()).unwrap();
        assert_eq!(reader.buffer_capacity(), 1024);
    }

    /// `check_disconnect` is the on-demand answer to "is the server
    /// still there?": `None` while it is, the recorded reason once the
    /// control socket has closed, cached so `disconnect_info` agrees.
    #[test]
    fn check_disconnect_probes_the_control_socket() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();

        assert!(
            client.check_disconnect().is_none(),
            "live server => no disconnect"
        );
        assert!(
            client.disconnect_info().is_none(),
            "the probe caches nothing while live"
        );

        drop(server);

        // The server has closed its end by the time drop returns, but a
        // subprocess being spawned by another test holds a copy of this
        // process's fd table from clone until its exec completes, and the
        // socket does not read as closed until that copy is gone. Poll.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let info = loop {
            if let Some(info) = client.check_disconnect() {
                break info.clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "closed control socket => disconnect"
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(
            matches!(
                info.reason,
                DisconnectReason::Shutdown | DisconnectReason::NotSet
            ),
            "unexpected disconnect reason: {:?}",
            info.reason
        );
        assert_eq!(
            client.disconnect_info().map(|i| i.reason),
            Some(info.reason),
            "the sample is cached"
        );
    }

    #[test]
    fn shutdown_connection_reports_connection_shutdown() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let mut client = Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();

        // The server lists a connection only after sending its welcome.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !server.shutdown_connection(client.connection_id()) {
            assert!(
                std::time::Instant::now() < deadline,
                "connection never listed"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        // Polled: the close shows once no spawning process holds a copy.
        let info = loop {
            if let Some(info) = client.check_disconnect() {
                break info.clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "shut down connection => disconnect"
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(info.reason, DisconnectReason::ConnectionShutdown);
    }

    /// A query's socket closes with its connection; by then the reason is
    /// readable. Repeated, since closing first lost the race only now and
    /// then.
    #[test]
    fn shutdown_connection_records_the_reason_before_closing_queries() {
        for _ in 0..50 {
            let dir = tempdir().unwrap();
            let path = dir.path().join("listen");
            let server = Server::new(&path, None, ServerSettings::default()).unwrap();
            server.start_accepting();
            let mut client =
                Connection::connect(&path, "test-client", Duration::from_secs(5)).unwrap();
            let query = client
                .open_query("*", crate::protocol::QueryOptions::default())
                .unwrap();

            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !server.shutdown_connection(client.connection_id()) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "connection never listed"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            match query.recv() {
                Err(ClientError::Disconnected(info)) => {
                    assert_eq!(info.reason, DisconnectReason::ConnectionShutdown)
                }
                Err(e) => panic!("expected Disconnected, got {e}"),
                Ok(_) => panic!("expected the query to close"),
            }
        }
    }
}
