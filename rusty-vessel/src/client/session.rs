// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Session layer: a [`Session`] reads the log live from a server, through
//! a [`LiveSession`], or from an export file, through an
//! [`ImportSession`].

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{Seek, Write};
use std::ops::ControlFlow;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use crate::channel::{ChannelCategory, ChannelName, ChannelPattern};
use crate::client::channel::{ChannelHandle, ChannelId, ChannelPublications, ChannelRecord};
use crate::client::connection::{Connection, ControlProbe, ServerInfo};
use crate::client::connector::{Connector, ConnectorState};
use crate::client::error::{ClientError, DisconnectInfo, Result};
use crate::client::export::{Export, ExportStats, Exporter, WriteSeek};
use crate::client::import::ImportSession;
use crate::client::query::{
    Match, QueryHandle, QueryId, QueryMatchSet, QueryPoller, QueryRecv, QuerySpec,
};
use crate::export_format::capture_text;
use crate::format::{RecordId, Xid};
use crate::protocol::{ProtocolError, QueryOptions, ReplayMode, ServerId};
use crate::query::{CompileError, CompileOptions, CompiledQuery, QueryExpr};
use crate::registry::SchemaRegistry;

/// One event yielded by [`Session::poll`]. Carries owned data: the
/// happy variants yield one matched transaction (query) or one
/// record (channel) tagged with the source's id. The query-error and
/// channel-ended variants signal that a registered source has been
/// retired.
///
/// From a live session, the records an event reaches are the server's:
/// once the connection has closed, the server may reuse them. Reading
/// them then stays safe but can show other data, so read an event
/// while its connection is open.
pub enum Event {
    /// A registered query yielded a matched transaction. `id`
    /// matches the value returned by [`Session::add_query`] /
    /// [`LiveSession::register_query`]. `past` is set while a query
    /// opened with a past [`ReplayMode`](crate::protocol::ReplayMode)
    /// has not reported its [`Event::PastComplete`], and on every match
    /// an import delivers.
    QueryReady { id: QueryId, m: Match, past: bool },

    /// The server dropped `count` matched transactions for query `id`
    /// because the client was too slow to ack a previous batch. Emitted
    /// once per affected batch, after that batch's matches, where the
    /// lost ones were: the server drops only while the query's buffer
    /// is full. `time` is when the session read the batch. Never
    /// produced by offline sources.
    Dropped {
        id: QueryId,
        count: u64,
        time: SystemTime,
    },

    /// Query `id` failed with `error`, and the session retired it: its
    /// [`Event::SourceEnded`] follows.
    QueryError { id: QueryId, error: ClientError },

    /// A registered query finished replaying the retained past. Only
    /// produced for queries opened with a past
    /// [`ReplayMode`](crate::protocol::ReplayMode); every match
    /// delivered before this event predates every one after it.
    /// `oldest` is the wall-clock timestamp of the oldest transaction
    /// actually replayed, `None` when the replay was empty. For
    /// `PastOnly` queries this is the query's final event - the poller
    /// has already retired its handle, like `QueryError` does.
    /// `cut_short` is set on the one a `PastThenLive` query whose
    /// replay the connection ending cut short gets ahead of
    /// [`Event::Disconnected`], whose `oldest` is `None`. Never
    /// produced by an import session, nor for a catch-up after
    /// [`Event::Reconnected`].
    PastComplete {
        id: QueryId,
        oldest: Option<std::time::SystemTime>,
        cut_short: bool,
    },

    /// A subscribed channel produced a record. `id` is the one
    /// [`Session::subscribe_channel`], [`LiveSession::add_channel_view`]
    /// or [`LiveSession::register_channel_view`] returned. `past` is set
    /// on a record that was already in its channel when
    /// [`Session::subscribe_channel`] found it, and on every record an
    /// import delivers.
    ChannelReady {
        id: ChannelId,
        record: ChannelRecord,
        past: bool,
    },

    /// A channel view delivers nothing more; the session has retired
    /// it. Produced once its writer closed it and every record has been
    /// delivered, and ahead of [`Event::Disconnected`].
    ChannelEnded {
        id: ChannelId,
        reason: ChannelEndReason,
    },

    /// A channel joined subscription `id`: it is registered under
    /// `name`, which the subscription's pattern matches. Its records
    /// follow as [`Event::ChannelReady`]. `time` is when the
    /// subscription found it, at subscribing or at a later poll. Only a
    /// live session produces it.
    ChannelJoined {
        id: ChannelId,
        name: ChannelName,
        xid: Xid,
        time: SystemTime,
    },

    /// A channel left subscription `id`, after its last record. `time`
    /// is when the session found it read to the end, or the
    /// disconnect's time when the connection ending made it leave. Only
    /// a live session produces it.
    ChannelLeft {
        id: ChannelId,
        name: ChannelName,
        xid: Xid,
        reason: ChannelEndReason,
        time: SystemTime,
    },

    /// The connection to the server ended; nothing more comes from it.
    /// The session then reconnects, as [`Event::Reconnected`] tells, or
    /// is exhausted (see [`Session::set_reconnect`]). Ahead of it, each
    /// subscription's channels
    /// leave it with [`Event::ChannelLeft`] and each channel view ends
    /// with [`Event::ChannelEnded`], both for
    /// [`ChannelEndReason::Disconnected`], each `PastOnly` query
    /// still replaying ends with an [`Event::QueryError`] carrying
    /// `info`, each view and each `PastOnly` query and subscription ends
    /// with [`Event::SourceEnded`], and each `PastThenLive` query gets its
    /// [`Event::PastComplete`] cut short. `time` is when the session
    /// found the connection ended.
    /// An import delivers each disconnect its file recorded, at its
    /// recorded time.
    Disconnected {
        info: DisconnectInfo,
        time: SystemTime,
    },

    /// The session reached `server`, a new server instance, which said
    /// `server_info` in its greeting and whose schema is `schema`, at
    /// `time`, and carried its sources over to it. Delivered ahead of
    /// anything from it, so a client binding its own expressions to the
    /// schema binds them again here. An import delivers it as it reaches
    /// the file's next server, at its recorded time.
    Reconnected {
        server: ServerId,
        server_info: Rc<ServerInfo>,
        schema: Rc<dyn SchemaRegistry>,
        time: SystemTime,
    },

    /// The session reconnecting has no server yet, and its connector is
    /// in `state` since `time`: delivered each time the state changes.
    /// An import delivers it where the file has it, at its recorded
    /// time.
    Waiting {
        state: ConnectorState,
        time: SystemTime,
    },

    /// The server registered record types after the session reached it,
    /// and the session's schema gained them: `added`, ascending, each
    /// one `schema.record_type_by_id` gives. Library plumbing is left
    /// out, and a growth that gains nothing else makes no event.
    /// `schema` is the one [`Session::schema`] returns, grown in place,
    /// and `time` is when the session found the growth. Delivered ahead
    /// of every record of a type in `added`, so a client binding its own
    /// expressions to the schema binds the new types here. Only a live
    /// session delivers it: an import has each server's whole schema
    /// from the start.
    SchemaChanged {
        added: Vec<RecordId>,
        schema: Rc<dyn SchemaRegistry>,
        time: SystemTime,
    },

    /// `source`, a query, channel subscription or channel view, joined
    /// the session at `time`. It comes ahead of every other event naming
    /// the source.
    SourceAdded { source: Source, time: SystemTime },

    /// `source` left the session at `time`, unregistered or retired: the
    /// last event naming it. The session retires a query after the
    /// [`Event::QueryError`] that closes it or a `PastOnly` query's
    /// [`Event::PastComplete`], a `PastOnly` subscription after its last
    /// [`Event::ChannelLeft`], and a channel view after its
    /// [`Event::ChannelEnded`]. A source unregistered while disconnected
    /// ends at once, after [`Event::Disconnected`].
    SourceEnded { source: Source, time: SystemTime },

    /// What the file an import reads recorded of the capture it holds:
    /// the sources of the session that exported it, and of the earlier
    /// captures it came from. It tells about the capture, not about
    /// this session's sources, which come as [`Event::SourceAdded`] and
    /// [`Event::SourceEnded`]. `generation` is the capture's: 1 for the
    /// one from a server, one more for each export of an import. `time`
    /// is when it happened. Only an import produces it.
    CaptureNote {
        generation: u16,
        time: SystemTime,
        note: CaptureNote,
    },
}

/// How [`Session::subscribe_channel`] reads the channels it takes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChannelOptions {
    /// Where each channel starts, and whether the subscription ends.
    pub replay: ReplayMode,
}

/// Why a channel ended or left; see [`Event::ChannelEnded`] and
/// [`Event::ChannelLeft`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelEndReason {
    /// The connection to the server holding the channel ended.
    Disconnected,
    /// The channel's writer closed it, and every record was delivered.
    Closed,
    /// A past-only subscription read the channel up to where it stood
    /// at subscribing.
    PastComplete,
}

impl fmt::Display for ChannelEndReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChannelEndReason::Disconnected => f.write_str("disconnected"),
            ChannelEndReason::Closed => f.write_str("closed"),
            ChannelEndReason::PastComplete => f.write_str("past complete"),
        }
    }
}

/// A query, channel subscription or channel view of the session; see
/// [`Event::SourceAdded`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Query {
        id: QueryId,
        /// The query's expression, as text: printable ASCII and spaces
        /// only.
        text: Rc<str>,
        with_context: bool,
    },
    Subscription {
        id: ChannelId,
        /// The subscription's pattern, as text.
        text: Rc<str>,
    },
    /// The view's channel, by name and xid.
    View {
        id: ChannelId,
        /// `None` for a view opened at a node.
        name: Option<ChannelName>,
        xid: Xid,
    },
}

impl Source {
    /// The source's number, which no other source of the session
    /// shares.
    pub fn id(&self) -> u64 {
        match self {
            Source::Query { id, .. } => id.id(),
            Source::Subscription { id, .. } | Source::View { id, .. } => id.id(),
        }
    }

    fn kind(&self) -> SourceKind {
        match self {
            Source::Query { with_context, .. } => SourceKind::Query {
                with_context: *with_context,
            },
            Source::Subscription { .. } => SourceKind::Subscription,
            Source::View { .. } => SourceKind::View,
        }
    }

    /// The source as an export records it; `None` for a view opened at
    /// a node, which no export records.
    pub(crate) fn capture(&self) -> Option<CaptureSource> {
        let text = match self {
            Source::Query { text, .. } | Source::Subscription { text, .. } => Rc::clone(text),
            Source::View {
                name: Some(name), ..
            } => name.to_string().into(),
            Source::View { name: None, .. } => return None,
        };
        Some(CaptureSource {
            kind: self.kind(),
            id: self.id(),
            text,
        })
    }
}

impl fmt::Display for Source {
    /// What the source reads: `query "<text>"`, with ` (context)` for a
    /// query with context, `subscription "<text>"`, or `view
    /// "<channel>"`, the channel `#<xid>` for a view opened at a node.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Query { text, .. } | Source::Subscription { text, .. } => {
                write_source(f, self.kind(), text)
            }
            Source::View {
                name: Some(name), ..
            } => write_source(f, self.kind(), name),
            Source::View {
                name: None, xid, ..
            } => write_source(f, self.kind(), format_args!("#{}", xid.get())),
        }
    }
}

/// What a file recorded of its capture; see [`Event::CaptureNote`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureNote {
    /// The source joined the capture: added, or there as the export
    /// started.
    SourceAdded(CaptureSource),
    /// The source left the capture: unregistered or retired.
    SourceEnded(CaptureSource),
    /// The server dropped `count` matches of `query`, so the capture
    /// misses them; see [`Event::Dropped`].
    Dropped { query: CaptureSource, count: u64 },
}

/// A query, channel subscription or channel view of a session that
/// captured a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureSource {
    pub kind: SourceKind,
    /// The capturing session's id for it: a plain number, not a
    /// [`QueryId`] or [`ChannelId`] of the session that reads the file.
    pub id: u64,
    /// The query's expression, the subscription's pattern or the view's
    /// channel name, as text: printable ASCII and spaces only.
    pub text: Rc<str>,
}

/// What kind of source a [`CaptureSource`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Query { with_context: bool },
    Subscription,
    View,
}

impl fmt::Display for CaptureSource {
    /// What the source read, as [`Source`]'s.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_source(f, self.kind, &self.text)
    }
}

/// `query "<text>"`, with ` (context)` for a query with context,
/// `subscription "<text>"` or `view "<text>"`.
fn write_source(
    f: &mut fmt::Formatter<'_>,
    kind: SourceKind,
    text: impl fmt::Display,
) -> fmt::Result {
    match kind {
        SourceKind::Query { with_context } => {
            write!(f, "query \"{text}\"")?;
            if with_context {
                f.write_str(" (context)")?;
            }
            Ok(())
        }
        SourceKind::Subscription => write!(f, "subscription \"{text}\""),
        SourceKind::View => write!(f, "view \"{text}\""),
    }
}

/// The source a query `id` of `expr` under `options` is.
pub(crate) fn query_source(id: QueryId, expr: &QueryExpr, options: &QueryOptions) -> Source {
    Source::Query {
        id,
        text: capture_text(&expr.text()).into(),
        with_context: options.with_context,
    }
}

/// The source a subscription `id` to `pattern` is.
pub(crate) fn subscription_source(id: ChannelId, pattern: &ChannelPattern) -> Source {
    Source::Subscription {
        id,
        text: capture_text(&pattern.to_string()).into(),
    }
}

/// The source a channel view `id` of `handle`'s channel is.
fn view_source(id: ChannelId, handle: &ChannelHandle) -> Source {
    Source::View {
        id,
        name: handle.name().cloned(),
        xid: handle.xid(),
    }
}

/// Whether `event` names the source numbered `id`, other than as its
/// [`Event::SourceAdded`] or [`Event::SourceEnded`]: the events a
/// backend drops from its queue when the source is unregistered.
pub(crate) fn names_source(event: &Event, id: u64) -> bool {
    match event {
        Event::QueryReady { id: of, .. }
        | Event::Dropped { id: of, .. }
        | Event::QueryError { id: of, .. }
        | Event::PastComplete { id: of, .. } => of.id() == id,
        Event::ChannelReady { id: of, .. }
        | Event::ChannelEnded { id: of, .. }
        | Event::ChannelJoined { id: of, .. }
        | Event::ChannelLeft { id: of, .. } => of.id() == id,
        Event::SourceAdded { .. }
        | Event::SourceEnded { .. }
        | Event::Disconnected { .. }
        | Event::Reconnected { .. }
        | Event::Waiting { .. }
        | Event::SchemaChanged { .. }
        | Event::CaptureNote { .. } => false,
    }
}

/// Queue the reconnect at `time` to `server`, which said `server_info`
/// in its greeting and whose schema is `schema`, on `pending`, which
/// holds nothing from the new server yet; right
/// after it the ends of the queries the new schema does not compile,
/// `uncompiled`, each its [`Event::QueryError`] with the compile error
/// and its [`Event::SourceEnded`].
pub(crate) fn queue_reconnected(
    pending: &mut VecDeque<Event>,
    uncompiled: Vec<(QueryId, CompileError, Source)>,
    server: ServerId,
    server_info: Rc<ServerInfo>,
    schema: Rc<dyn SchemaRegistry>,
    time: SystemTime,
) {
    pending.push_back(Event::Reconnected {
        server,
        server_info,
        schema,
        time,
    });
    for (id, error, source) in uncompiled {
        pending.push_back(Event::QueryError {
            id,
            error: ClientError::Compile(error),
        });
        pending.push_back(Event::SourceEnded { source, time });
    }
}

/// A client's log: queries and channel subscriptions registered with
/// one event loop, which yields one [`Event`] at a time. Read live from
/// a server or from an export file, with the same calls and the same
/// events either way.
pub struct Session {
    backend: Box<dyn Backend>,
    /// What [`poll`](Self::poll) writes the events it delivers to.
    export: Option<Exporter<Box<dyn WriteSeek>>>,
    /// The disconnect [`poll`](Self::poll) delivered, with its time,
    /// until it delivers [`Event::Reconnected`].
    disconnect: Option<(DisconnectInfo, SystemTime)>,
    /// The session's sources open in what [`poll`](Self::poll) has
    /// delivered, by id, with when each was added.
    open_sources: BTreeMap<u64, (SystemTime, CaptureSource)>,
    /// The earlier captures' sources open in what [`poll`](Self::poll)
    /// has delivered, by generation and id, with when each was added.
    open_capture: BTreeMap<(u16, u64), (SystemTime, CaptureSource)>,
}

impl Session {
    fn new(backend: Box<dyn Backend>) -> Session {
        Session {
            backend,
            export: None,
            disconnect: None,
            open_sources: BTreeMap::new(),
            open_capture: BTreeMap::new(),
        }
    }

    // ----- opening -----

    /// Connect through `connector` as [`Connector::connect`] does,
    /// waiting up to `timeout` (forever on `None`) and calling `wait`
    /// with its state every 100 ms while there is no server. `Ok(None)`
    /// if `wait` breaks; [`ClientError::Timeout`] if `timeout` passes
    /// first. The session has the server's schema: at least the record
    /// types registered before it started accepting.
    pub fn connect(
        connector: &mut Connector,
        timeout: Option<Duration>,
        wait: impl FnMut(ConnectorState) -> ControlFlow<()>,
    ) -> Result<Option<Session>> {
        match connector.connect(timeout, wait)? {
            Some(connection) => Session::from_connection(connection).map(Some),
            None => Ok(None),
        }
    }

    /// A session over `connection`, made already.
    pub fn from_connection(connection: Connection) -> Result<Session> {
        Ok(Session::new(Box::new(LiveSession::new(connection)?)))
    }

    /// Open the export file at `path`. The session has the schema of
    /// the server the file was exported from.
    pub fn import(path: impl AsRef<Path>) -> Result<Session> {
        Ok(Session::new(Box::new(ImportSession::open(path)?)))
    }

    // ----- one kind -----

    /// The live session, for what only a server offers: its
    /// [`Connection`], channel views at a node, and registering a
    /// [`QueryHandle`]. `None` on an import.
    pub fn live(&self) -> Option<&LiveSession> {
        self.backend.live()
    }

    /// As [`live`](Self::live), mutably.
    pub fn live_mut(&mut self) -> Option<&mut LiveSession> {
        self.backend.live_mut()
    }

    /// The import, for what only a file records: its source id, whether
    /// it ended clean or truncated, and its generation. `None` on a
    /// live session.
    pub fn file(&self) -> Option<&ImportSession> {
        self.backend.file()
    }

    // ----- queries -----

    /// Compile `query` and register it with the event loop in one
    /// step. Returns the id assigned to the query, which subsequent
    /// [`Event`]s carry to identify the source, starting with
    /// [`Event::SourceAdded`]. Fails with [`ClientError::Disconnected`]
    /// from when the session found the connection ended, at the latest
    /// [`Event::Disconnected`], until [`Event::Reconnected`], and for
    /// good once the session is exhausted.
    pub fn add_query(
        &mut self,
        query: impl Into<QueryExpr>,
        options: QueryOptions,
    ) -> Result<QueryId> {
        self.backend.add_query(query.into(), options)
    }

    /// Unregister query `id`; a reconnect no longer opens it, and no
    /// further event names it but its
    /// [`Event::SourceEnded`]. `false` if no query `id` is registered:
    /// never added, unregistered, or retired (see [`Event::QueryError`]
    /// and [`Event::PastComplete`]).
    pub fn unregister_query(&mut self, id: QueryId) -> bool {
        self.backend.unregister_query(id)
    }

    /// Compile a query and return its pretty-printed compiled form
    /// without registering a reader. Fails as
    /// [`add_query`](Self::add_query) does while disconnected.
    pub fn describe_query(
        &mut self,
        query: impl Into<QueryExpr>,
        options: QueryOptions,
    ) -> Result<String> {
        self.backend.describe_query(query.into(), options)
    }

    /// Compile `query` under `options` against the session's schema into
    /// an owned, reusable predicate for per-record matching
    /// ([`CompiledQuery::matches_record`]).
    pub fn compile_query(
        &self,
        query: impl Into<QueryExpr>,
        options: CompileOptions,
    ) -> Result<CompiledQuery> {
        self.backend.compile_query(query.into(), options)
    }

    // ----- channels -----

    /// Subscribe to the channels `pattern` matches, under one id, read
    /// as `options.replay` says. Matching nothing is not an error.
    ///
    /// Each channel the subscription takes joins it with
    /// [`Event::ChannelJoined`], the ones registered now included, and
    /// leaves it with [`Event::ChannelLeft`] after its last record.
    /// Under [`ReplayMode::Live`] the channels registered now start at
    /// their live edge, and the ones registered later are read from
    /// their oldest retained record; under [`ReplayMode::PastThenLive`]
    /// every channel is read from its oldest retained record. Both
    /// follow the pattern for as long as the subscription is
    /// registered. Under [`ReplayMode::PastOnly`] the subscription takes
    /// only the channels registered now, each up to its live edge at
    /// subscribing, where it leaves with
    /// [`ChannelEndReason::PastComplete`]; once the last has left, or at
    /// once if none matched, the session retires the subscription, as
    /// it does a `PastOnly` query. An import ignores the replay mode and
    /// announces no channel joining or leaving: the subscription takes
    /// each channel the file declares whose name its pattern matches.
    /// [`Event::SourceAdded`] comes ahead of the joins. Fails as
    /// [`add_query`](Self::add_query) does while disconnected.
    pub fn subscribe_channel(
        &mut self,
        pattern: &ChannelPattern,
        options: ChannelOptions,
    ) -> Result<ChannelId> {
        self.backend.subscribe_channel(pattern, options)
    }

    /// Unregister the subscription or channel view `id`; no further
    /// event names it but its [`Event::SourceEnded`].
    /// `false` if `id` is unknown.
    pub fn unregister_channel(&mut self, id: ChannelId) -> bool {
        self.backend.unregister_channel(id)
    }

    /// Advance every channel registered under `id` to its current live
    /// edge, discarding any currently-buffered records without
    /// delivering them (see [`ChannelHandle::fast_forward`]); a
    /// `PastOnly` subscription's channels advance to where their past
    /// ends. Returns `false` if `id` names no registered channel. On an import there
    /// is no live edge to skip to, so this is a no-op that merely
    /// reports whether the id is known.
    pub fn channel_fast_forward(&self, id: ChannelId) -> bool {
        self.backend.channel_fast_forward(id)
    }

    /// Static context of each channel registered under `id` now: its
    /// transaction `xid` and hierarchical `level`, both fixed at the
    /// channel's creation (a channel opened at a transaction carries that
    /// transaction's xid and level). Empty if `id` names no registered
    /// channel or no channel is in its subscription. An import reports
    /// the level the file declares.
    pub fn channel_info(&self, id: ChannelId) -> Vec<(Xid, u8)> {
        self.backend.channel_info(id)
    }

    /// List the channels visible to the session by category: on an
    /// import, every channel the file declares. Does not
    /// register anything. Fails as [`add_query`](Self::add_query) does
    /// while disconnected.
    pub fn list_channels(&mut self) -> Result<Vec<ChannelCategory>> {
        self.backend.list_channels()
    }

    // ----- pull-loop -----

    /// Yield the next event from the session's stream, blocking up
    /// to `timeout` (or indefinitely on `None`) for a wake-up if
    /// nothing is already buffered. `Ok(None)` means nothing to yield:
    /// the timeout elapsed, or the session is exhausted. `poll` does not
    /// tell the end: a client's loop polls while
    /// [`is_exhausted`](Self::is_exhausted) is `false`, and a loop on
    /// `poll` alone never ends. Per-query recv errors
    /// arrive in-band as [`Event::QueryError`], and the connection
    /// ending as [`Event::Disconnected`], once whatever can still be
    /// delivered has been. Session-level transport failures surface
    /// through the outer `Err`. An import never waits.
    ///
    /// After [`Event::Disconnected`], `poll` reconnects (see
    /// [`set_reconnect`](Self::set_reconnect)): it waits up to `timeout`
    /// for the next server, the next server instance at the path the
    /// connection was made to or an import's next server in the file,
    /// delivering [`Event::Waiting`] as the connector's state changes,
    /// and carries the queries and channel subscriptions over to it, with
    /// [`Event::Reconnected`] ahead of anything from it. The connector
    /// keeps its attempt from one call to the next. Queries keep their
    /// ids, compiled against the new server's schema, and on a live
    /// session catch up on its retained past before going live (see
    /// [`Event::PastComplete`]); a query the new schema does not compile
    /// ends right after [`Event::Reconnected`], with an
    /// [`Event::QueryError`] and its [`Event::SourceEnded`]. Channel
    /// subscriptions keep their ids, and each pattern is subscribed
    /// again on the new server. Channel views end with the connection.
    /// It fails with [`ClientError::Expelled`] once it reaches the same
    /// server instance, with [`ClientError::WrongServer`] once it
    /// reaches a server of another name than
    /// [`expect_server_name`](Self::expect_server_name) expects, and
    /// with [`ClientError::Handshake`] once the handshake with the next
    /// server fails; each leaves the session exhausted, and an import
    /// fails so at a part of another name than expected. It fails with
    /// the error of a request to the new
    /// server, after which the next call tries again. A session that
    /// does not reconnect is exhausted, and `poll` returns `Ok(None)`
    /// without waiting;
    /// [`disconnect_info`](Self::disconnect_info) says why.
    ///
    /// While exporting, `poll` writes each event before returning it,
    /// through a buffer. A write failing ends the export, losing the
    /// frames still buffered: `poll` returns the error, as
    /// [`ClientError::Export`], and the next call returns the event.
    pub fn poll(&mut self, timeout: Option<Duration>) -> Result<Option<Event>> {
        let Some(event) = self.backend.poll(timeout)? else {
            return Ok(None);
        };
        if let Some(exporter) = &mut self.export
            && let Err(error) = event.export(exporter)
        {
            self.export = None;
            self.backend.put_back(event);
            return Err(error.into());
        }
        self.follow(&event);
        Ok(Some(event))
    }

    /// Keep the open sources and the disconnect up to date with `event`,
    /// delivered.
    fn follow(&mut self, event: &Event) {
        match event {
            Event::Disconnected { info, time } => self.disconnect = Some((info.clone(), *time)),
            Event::Reconnected { .. } => self.disconnect = None,
            Event::SourceAdded { source, time } => {
                if let Some(capture) = source.capture() {
                    self.open_sources.insert(source.id(), (*time, capture));
                }
            }
            Event::SourceEnded { source, .. } => {
                self.open_sources.remove(&source.id());
            }
            Event::CaptureNote {
                generation,
                time,
                note: CaptureNote::SourceAdded(source),
            } => {
                self.open_capture
                    .insert((*generation, source.id), (*time, source.clone()));
            }
            Event::CaptureNote {
                generation,
                note: CaptureNote::SourceEnded(source),
                ..
            } => {
                self.open_capture.remove(&(*generation, source.id));
            }
            _ => {}
        }
    }

    /// Whether the session has nothing left to do: no registered
    /// sources, and on a live session no sign of the connection ending;
    /// on an import, the end of the file reached and delivered; or a
    /// delivered [`Event::Disconnected`] the session does not reconnect
    /// after: with reconnecting off, the server running on after ending
    /// this connection, nothing left to carry over, or the same server
    /// instance reached again. [`poll`](Self::poll) does not tell the
    /// end: a client's loop polls until this returns `true`.
    pub fn is_exhausted(&self) -> bool {
        self.backend.is_exhausted()
    }

    /// The disconnect [`poll`](Self::poll) delivered as
    /// [`Event::Disconnected`], until it delivers [`Event::Reconnected`]:
    /// on a session exhausted after it, why the session ended.
    pub fn disconnect_info(&self) -> Option<&DisconnectInfo> {
        self.disconnect.as_ref().map(|(info, _)| info)
    }

    /// The schema of the server being read. Consumers look record types
    /// up in it.
    pub fn schema(&self) -> Rc<dyn SchemaRegistry> {
        self.backend.schema()
    }

    /// What the server being read said of itself in its greeting: the
    /// last server's while disconnected, and on an import the current
    /// part's.
    pub fn server_info(&self) -> Rc<ServerInfo> {
        self.backend.server_info()
    }

    /// Set the server name the session expects to `name`. Fails with
    /// [`ClientError::WrongServer`], and sets nothing, when the server
    /// being read has another name; the session ends at a later server
    /// of another name, as [`poll`](Self::poll) says.
    pub fn expect_server_name(&mut self, name: &str) -> Result<()> {
        let server_info = self.backend.server_info();
        if server_info.name != name {
            return Err(ClientError::WrongServer {
                name: server_info.name.clone(),
                expected: name.to_string(),
            });
        }
        self.backend.expect_server_name(name);
        Ok(())
    }

    // ----- exporting -----

    /// Write what [`poll`](Self::poll) delivers from here on to `writer`
    /// as an export file, which starts with the channels the session
    /// holds, its schema, and the capture's sources open in what `poll`
    /// has delivered: the session's queries and channel subscriptions,
    /// and on an import the earlier captures'. The file records the
    /// queries' matches, the channels' records, each channel declared
    /// once, and the sources joining and leaving, which an import
    /// delivers as [`Event::CaptureNote`], but not a channel view opened
    /// at a node, which has no name. [`ClientError::InvalidState`] while
    /// exporting already.
    ///
    /// Dropping the session ends the export as
    /// [`end_export`](Self::end_export) does, ignoring a failure; the
    /// file is marked clean last, so one that failed to end reads as
    /// truncated.
    pub fn export(&mut self, writer: impl Write + Seek + 'static, source_id: &str) -> Result<()> {
        if self.export.is_some() {
            return Err(ClientError::InvalidState(
                "the session is exporting already".into(),
            ));
        }
        let writer: Box<dyn WriteSeek> = Box::new(writer);
        let disconnect = self.disconnect.clone();
        let generation = self.backend.capture_generation();
        let earlier = self
            .open_capture
            .iter()
            .map(|(&(of, _), (time, source))| (of, *time, source.clone()));
        let own = self
            .open_sources
            .values()
            .map(|(time, source)| (generation, *time, source.clone()));
        let capture = CaptureStart {
            generation,
            sources: earlier.chain(own).collect(),
        };
        self.export = Some(Exporter::new(
            writer,
            source_id,
            self.backend.schema(),
            self.backend.subscribed_channels(),
            self.backend.server(),
            &self.backend.server_info(),
            disconnect,
            capture,
        )?);
        Ok(())
    }

    /// Write the export's end, mark it clean, and return its stats.
    /// [`ClientError::InvalidState`] without an export: never started,
    /// ended, or ended by a write failing.
    pub fn end_export(&mut self) -> Result<ExportStats> {
        let exporter = self
            .export
            .take()
            .ok_or_else(|| ClientError::InvalidState("the session is not exporting".into()))?;
        Ok(exporter.finish()?)
    }

    // ----- reconnecting -----

    /// Whether the session reconnects after [`Event::Disconnected`], as
    /// [`poll`](Self::poll) says; on until turned off. `poll` reads it
    /// at each call, so a client stops at a disconnect by turning it
    /// off, at the latest at [`Event::Disconnected`]: the session is
    /// then exhausted.
    pub fn set_reconnect(&mut self, reconnect: bool) {
        self.backend.set_reconnect(reconnect);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(exporter) = self.export.take() {
            let _ = exporter.finish();
        }
    }
}

/// What a [`Session`] reads from: a live server or a file. Each method
/// does what the [`Session`] method of the same name says;
/// `subscribed_channels` gives what an export's header records, and
/// `server` the server being read.
pub(crate) trait Backend {
    fn add_query(&mut self, query: QueryExpr, options: QueryOptions) -> Result<QueryId>;
    fn unregister_query(&mut self, id: QueryId) -> bool;
    fn describe_query(&mut self, query: QueryExpr, options: QueryOptions) -> Result<String>;
    fn compile_query(&self, query: QueryExpr, options: CompileOptions) -> Result<CompiledQuery>;
    fn subscribe_channel(
        &mut self,
        pattern: &ChannelPattern,
        options: ChannelOptions,
    ) -> Result<ChannelId>;
    fn unregister_channel(&mut self, id: ChannelId) -> bool;
    fn channel_fast_forward(&self, id: ChannelId) -> bool;
    fn channel_info(&self, id: ChannelId) -> Vec<(Xid, u8)>;
    fn list_channels(&mut self) -> Result<Vec<ChannelCategory>>;
    fn poll(&mut self, timeout: Option<Duration>) -> Result<Option<Event>>;
    fn is_exhausted(&self) -> bool;
    fn schema(&self) -> Rc<dyn SchemaRegistry>;
    fn subscribed_channels(&self) -> SubscribedChannels;
    /// The generation an export of the session records: 1 for a live
    /// session, one more than its file's for an import.
    fn capture_generation(&self) -> u16;
    fn server(&self) -> ServerId;
    fn server_info(&self) -> Rc<ServerInfo>;
    /// Refuse a later server not named `name`.
    fn expect_server_name(&mut self, name: &str);
    fn set_reconnect(&mut self, reconnect: bool);
    /// Put `event`, which [`poll`](Self::poll) returned but the session
    /// did not deliver, back at the front of the queue.
    fn put_back(&mut self, event: Event);

    fn live(&self) -> Option<&LiveSession> {
        None
    }

    fn live_mut(&mut self) -> Option<&mut LiveSession> {
        None
    }

    fn file(&self) -> Option<&ImportSession> {
        None
    }
}

/// The registered channels a session holds now: what an export's
/// header records as the file's channels at its start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscribedChannels {
    /// The `(name, xid, level)` of each registered channel, sorted.
    pub channels: Vec<(ChannelName, Xid, u8)>,
}

/// What an export records of its capture as it starts: its generation,
/// and the sources there then, each with the generation and time it is
/// recorded with.
pub(crate) struct CaptureStart {
    pub(crate) generation: u16,
    pub(crate) sources: Vec<(u16, SystemTime, CaptureSource)>,
}

#[cfg(test)]
impl CaptureStart {
    /// A live session's start with no sources.
    pub(crate) fn empty() -> Self {
        Self {
            generation: 1,
            sources: Vec::new(),
        }
    }
}

/// Resumable state machine driving [`LiveSession::poll`]. Each call
/// advances the machine until it can yield an [`Event`] or until the
/// cycle reaches `Idle` (nothing to deliver right now). The next call
/// resumes from where the previous one left off, so events stream
/// out one at a time in canonical order.
enum PollState {
    /// Cycle complete. Next entry starts a fresh channel-drain pass.
    Idle,
    /// Walking `channel_queue`; current channel is the front element.
    /// Yields one [`Event::ChannelReady`] per pop, advancing when the
    /// current channel returns `None` (drained).
    DrainChannels,
    /// Next pass drives `QueryPoller::poll`; this is the only blocking
    /// call in the cycle, so it waits up to what is left of `poll`'s
    /// timeout.
    PollWait,
    /// Walking `ready_queue`; next pop dispatches one query.
    DispatchReady,
    /// Draining one batch match-by-match, then reporting what it says
    /// was dropped. The batch is the one piece of state-data that
    /// doesn't benefit from capacity reuse, so it rides along in the
    /// variant rather than on the struct, with when it was read.
    DrainBatch {
        id: QueryId,
        set: QueryMatchSet,
        read: SystemTime,
    },
}

/// Where the live session stands with respect to the server. Driven by
/// the connection's control socket, which the poller watches alongside
/// the query sockets: it is silent while idle, so readability means the
/// server has closed the session. A query's socket closing with the
/// connection says the same, since the server ends a connection whole.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Liveness {
    /// No evidence of teardown yet.
    Alive,
    /// The control socket, or a query's socket, closed with the
    /// connection. Buffered query frames and channel records are still
    /// being drained; the disconnect is reported once the drain finds
    /// nothing more.
    Closed,
    /// [`Event::Disconnected`] and the endings ahead of it are queued;
    /// once they are delivered, `poll` reconnects, or has nothing more.
    Gone,
}

/// A registered query, as a reconnect opens it again.
#[derive(Clone)]
struct RegisteredQuery {
    spec: QuerySpec,
    /// The query asked for a past and has not reported its
    /// [`Event::PastComplete`].
    past_complete_due: bool,
}

impl RegisteredQuery {
    fn new(spec: QuerySpec) -> Self {
        let past_complete_due = spec.options.replay != ReplayMode::Live;
        Self {
            spec,
            past_complete_due,
        }
    }
}

/// What one [`ChannelId`] stands for.
enum Subscription {
    /// The channels a pattern matches.
    Pattern {
        pattern: ChannelPattern,
        /// A `PastOnly` subscription takes no later channel, and retires
        /// once its members have left.
        replay: ReplayMode,
        /// The highest publication number the subscription's snapshot
        /// covered; later publications join it.
        published_through: u64,
        /// In the order they joined.
        members: Vec<ChannelHandle>,
    },
    /// One channel, followed until it ends.
    View(ChannelHandle),
}

impl Subscription {
    /// Whether channels published later join it.
    fn grows(&self) -> bool {
        matches!(self, Subscription::Pattern { replay, .. } if *replay != ReplayMode::PastOnly)
    }

    fn len(&self) -> usize {
        match self {
            Subscription::Pattern { members, .. } => members.len(),
            Subscription::View(_) => 1,
        }
    }

    fn handle_mut(&mut self, index: usize) -> Option<&mut ChannelHandle> {
        match self {
            Subscription::Pattern { members, .. } => members.get_mut(index),
            Subscription::View(handle) => (index == 0).then_some(handle),
        }
    }

    fn handles(&self) -> Box<dyn Iterator<Item = &ChannelHandle> + '_> {
        match self {
            Subscription::Pattern { members, .. } => Box::new(members.iter()),
            Subscription::View(handle) => Box::new(std::iter::once(handle)),
        }
    }

    fn into_handles(self) -> Vec<ChannelHandle> {
        match self {
            Subscription::Pattern { members, .. } => members,
            Subscription::View(handle) => vec![handle],
        }
    }
}

/// The name of `member`, a subscription's member.
fn member_name(member: &ChannelHandle) -> ChannelName {
    member
        .name()
        .cloned()
        .expect("a subscription's members are taken by name")
}

/// Make `handle` a member of subscription `id`, queueing its
/// [`Event::ChannelJoined`] on `events`.
fn join(id: ChannelId, handle: ChannelHandle, events: &mut VecDeque<Event>) -> ChannelHandle {
    events.push_back(Event::ChannelJoined {
        id,
        name: member_name(&handle),
        xid: handle.xid(),
        time: SystemTime::now(),
    });
    handle
}

/// The [`Event::ChannelLeft`] of `member` leaving subscription `id` at
/// `time`.
fn leave(
    id: ChannelId,
    member: &ChannelHandle,
    reason: ChannelEndReason,
    time: SystemTime,
) -> Event {
    Event::ChannelLeft {
        id,
        name: member_name(member),
        xid: member.xid(),
        reason,
        time,
    }
}

/// A [`Session`] live from a server. Owns a [`Connection`], a
/// crate-private `QueryPoller` for multiplexed queries, a channel
/// registry, and the resumable state machine driving [`Session::poll`].
pub struct LiveSession {
    /// Declared before `connection` so it drops first: it watches the
    /// connection's control socket and must let go before it closes.
    query_poller: QueryPoller,
    connection: Connection,
    /// Reaches the next server at the connection's path, for a
    /// reconnect.
    connector: Connector,
    /// Whether the session reconnects after its disconnect.
    reconnect: bool,
    /// The connector's state the session last delivered as
    /// [`Event::Waiting`].
    waiting: Option<ConnectorState>,
    /// The name a later server must have, if any.
    expected_name: Option<String>,
    /// Whether the session refused the server a reconnect reached: the
    /// same server instance, one of another name than expected, or one
    /// whose handshake failed. The session does not reconnect.
    refused: bool,
    liveness: Liveness,
    /// The schema's highest record id as the session last took it in:
    /// at opening or a reconnect, then at each check that found it
    /// raised, by plumbing alone too. The schema grows only by raising
    /// it, as record ids are given out ascending.
    announced_high: u16,
    /// Every registered query, including those the connection ending
    /// closed, keyed like the poller's handles.
    queries: BTreeMap<QueryId, RegisteredQuery>,
    /// Registered channels keyed by their session-scoped id. Lookups
    /// happen at pull-time so a mid-cycle `unregister_channel` takes
    /// effect on the next poll without invalidating the snapshot in
    /// [`Self::channel_queue`] (skip-on-miss).
    channels: BTreeMap<ChannelId, Subscription>,
    /// The id the next query, channel subscription or channel view
    /// takes: one counter for all three, never reused.
    next_source_id: u64,
    /// The server's channel publications, opened by the first pattern
    /// subscription and let go of when the last is unregistered.
    publications: Option<ChannelPublications>,

    /// Drain-pass snapshot of (id, index into its channels). Cleared and
    /// refilled at each `Idle -> DrainChannels` transition so the backing
    /// storage is reused across cycles; once warm, no allocations per
    /// cycle.
    channel_queue: VecDeque<(ChannelId, usize)>,
    /// Ready ids from the latest `QueryPoller::poll`, drained one at
    /// a time by `DispatchReady`. Refilled in place at each
    /// `PollWait -> DispatchReady` transition.
    ready_queue: VecDeque<QueryId>,
    state: PollState,
    /// Events `poll` delivers before anything else: sources added and
    /// ended, channels joining and leaving, the disconnect with the
    /// endings ahead of it, a reconnect, a `ChannelReady` behind its
    /// `SchemaChanged`, and an event an export failed to write.
    pending_events: VecDeque<Event>,
}

impl LiveSession {
    /// Promote a connected [`Connection`] to a [`LiveSession`].
    pub(crate) fn new(connection: Connection) -> Result<Self> {
        let mut query_poller = QueryPoller::new()?;
        query_poller.watch_control(connection.control_fd())?;
        let connector = Connector::new(connection.path(), connection.client_name());
        // The session opens with the schema as it stands now.
        connection.refresh_schema();
        let announced_high = connection.record_store().highest_record_id();
        Ok(Self {
            query_poller,
            connection,
            connector,
            reconnect: true,
            waiting: None,
            expected_name: None,
            refused: false,
            liveness: Liveness::Alive,
            announced_high,
            queries: BTreeMap::new(),
            channels: BTreeMap::new(),
            next_source_id: 1,
            publications: None,
            channel_queue: VecDeque::new(),
            ready_queue: VecDeque::new(),
            state: PollState::Idle,
            pending_events: VecDeque::new(),
        })
    }

    /// [`ClientError::Disconnected`] once the session found the
    /// connection ended, until a reconnect.
    fn refuse_disconnected(&mut self) -> Result<()> {
        match self.liveness {
            Liveness::Alive => Ok(()),
            Liveness::Closed | Liveness::Gone => Err(ClientError::Disconnected(
                self.connection.sample_disconnect().clone(),
            )),
        }
    }

    /// [`ClientError::InvalidState`] for a handle opened on `server`, an
    /// earlier server than the session's.
    fn refuse_earlier_server(&self, server: ServerId) -> Result<()> {
        if server == self.connection.server_id() {
            Ok(())
        } else {
            Err(ClientError::InvalidState(
                "a handle from an earlier server".into(),
            ))
        }
    }

    /// Whether the session, disconnected, reconnects: reconnecting is
    /// on, the server stopped rather than ending this connection, the
    /// session refused no server a reconnect reached, and sources are
    /// left to carry over.
    fn reconnects(&self) -> bool {
        self.reconnect
            && !self.refused
            && self
                .connection
                .disconnect_info()
                .is_some_and(DisconnectInfo::server_stopped)
            && !(self.queries.is_empty() && self.channels.is_empty())
    }

    /// Once the disconnect is delivered: wait up to `timeout` for the
    /// next server, delivering [`Event::Waiting`] as the connector's
    /// state changes, and carry the sources over to it, delivering
    /// [`Event::Reconnected`]. `Ok(None)` at once when the session does
    /// not reconnect.
    fn poll_next_server(&mut self, timeout: Option<Duration>) -> Result<Option<Event>> {
        if !self.reconnects() {
            return Ok(None);
        }
        let delivered = self.waiting;
        let mut changed = None;
        let connected = self.connector.connect(timeout, |state| {
            if delivered == Some(state) {
                ControlFlow::Continue(())
            } else {
                changed = Some(state);
                ControlFlow::Break(())
            }
        });
        let connection = match connected {
            Ok(Some(connection)) => connection,
            Ok(None) => {
                self.waiting = changed;
                return Ok(changed.map(|state| Event::Waiting {
                    state,
                    time: SystemTime::now(),
                }));
            }
            Err(ClientError::Timeout) => return Ok(None),
            Err(error @ ClientError::Handshake(_)) => {
                self.refused = true;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        // The server instance that ended the connection runs on.
        if connection.server_id() == self.connection.server_id() {
            self.refused = true;
            let disconnect = self.connection.sample_disconnect().clone();
            return Err(ClientError::Expelled(disconnect));
        }
        if let Some(expected) = &self.expected_name
            && connection.server_info().name != *expected
        {
            self.refused = true;
            return Err(ClientError::WrongServer {
                name: connection.server_info().name.clone(),
                expected: expected.clone(),
            });
        }
        self.carry_over(connection)?;
        Ok(self.pending_events.pop_front())
    }

    /// Carry the queries and subscriptions over to `connection`, a new
    /// server instance's, and queue [`Event::Reconnected`] ahead of
    /// anything from it: queries keep their ids and catch up on its
    /// retained past, one its schema does not compile ending at the
    /// reconnect, and each subscription's pattern is subscribed again.
    /// On failure the session is unchanged.
    fn carry_over(&mut self, connection: Connection) -> Result<()> {
        let mut next = LiveSession::new(connection)?;
        next.next_source_id = self.next_source_id;
        next.reconnect = self.reconnect;
        next.expected_name = self.expected_name.clone();

        let mut uncompiled = Vec::new();
        for (&id, query) in &self.queries {
            let options = QueryOptions {
                replay: ReplayMode::PastThenLive,
                ..query.spec.options.clone()
            };
            match next.connection.open_query(query.spec.expr.clone(), options) {
                Ok(handle) => {
                    next.query_poller.register_query(id, handle)?;
                    next.queries.insert(id, query.clone());
                }
                Err(ClientError::Compile(error)) => uncompiled.push((
                    id,
                    error,
                    query_source(id, &query.spec.expr, &query.spec.options),
                )),
                Err(error) => return Err(error),
            }
        }

        let server = next.connection.server_id();
        let server_info = next.connection.server_info_rc();
        let schema = next.schema();
        queue_reconnected(
            &mut next.pending_events,
            uncompiled,
            server,
            server_info,
            schema,
            SystemTime::now(),
        );

        for (&id, subscription) in &self.channels {
            if let Subscription::Pattern {
                pattern, replay, ..
            } = subscription
            {
                // The catch-up on the new server, whatever the mode.
                let subscription = next.subscribe_pattern(id, pattern.clone(), *replay, true)?;
                next.channels.insert(id, subscription);
            }
        }
        *self = next;
        Ok(())
    }

    /// [`Event::SchemaChanged`] for the record types the schema gained
    /// since the session last announced it, if any.
    fn schema_changed(&mut self) -> Option<Event> {
        let store = self.connection.record_store();
        let high = store.highest_record_id();
        if high == self.announced_high {
            return None;
        }
        let added: Vec<RecordId> = (self.announced_high..high)
            .filter_map(|id| RecordId::new(id + 1))
            .filter(|&id| SchemaRegistry::record_type_by_id(store, id).is_some())
            .collect();
        self.announced_high = high;
        (!added.is_empty()).then(|| Event::SchemaChanged {
            added,
            schema: self.schema(),
            time: SystemTime::now(),
        })
    }

    /// Refresh the schema, then [`Self::schema_changed`].
    fn refresh_schema(&mut self) -> Option<Event> {
        self.connection.refresh_schema();
        self.schema_changed()
    }

    /// Queue the end of `source`, unregistered now, behind what is
    /// queued.
    fn queue_end(&mut self, source: Source) {
        self.pending_events.push_back(Event::SourceEnded {
            source,
            time: SystemTime::now(),
        });
    }

    /// Borrow the underlying connection.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Mutably borrow the underlying connection.
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }

    /// Let go of the channels whose writer closed them and that are read
    /// to the end: they leave their subscription, which stays, and a
    /// view ends.
    fn retire_ended_channels(&mut self) {
        let events = &mut self.pending_events;
        let time = SystemTime::now();
        self.channels
            .retain(|&id, subscription| match subscription {
                Subscription::Pattern {
                    pattern,
                    members,
                    replay,
                    ..
                } => {
                    members.retain(|member| {
                        let reason = if member.is_stopped() {
                            ChannelEndReason::PastComplete
                        } else if member.is_ended() {
                            ChannelEndReason::Closed
                        } else {
                            return true;
                        };
                        events.push_back(leave(id, member, reason, time));
                        false
                    });
                    let retired = *replay == ReplayMode::PastOnly && members.is_empty();
                    if retired {
                        events.push_back(Event::SourceEnded {
                            source: subscription_source(id, pattern),
                            time,
                        });
                    }
                    !retired
                }
                Subscription::View(handle) => {
                    if !handle.is_ended() {
                        return true;
                    }
                    events.push_back(Event::ChannelEnded {
                        id,
                        reason: ChannelEndReason::Closed,
                    });
                    events.push_back(Event::SourceEnded {
                        source: view_source(id, handle),
                        time,
                    });
                    false
                }
            });
        self.release_unused_publications();
    }

    /// Let go of the channel publications once no subscription grows.
    fn release_unused_publications(&mut self) {
        if !self.channels.values().any(Subscription::grows) {
            self.publications = None;
        }
    }

    /// Join the channels the server published since the last call to the
    /// subscriptions whose pattern matches their name and whose snapshot
    /// they postdate. A channel closed before it is acquired joins none.
    fn join_published_channels(&mut self) -> Result<()> {
        let Some(publications) = &mut self.publications else {
            return Ok(());
        };
        while let Some(publication) = publications.next_publication() {
            let ids: Vec<ChannelId> = self
                .channels
                .iter()
                .filter(|(_, subscription)| match subscription {
                    Subscription::Pattern {
                        pattern,
                        published_through,
                        ..
                    } => {
                        subscription.grows()
                            && publication.publication > *published_through
                            && pattern.matches(&publication.name)
                    }
                    Subscription::View(_) => false,
                })
                .map(|(&id, _)| id)
                .collect();
            for id in ids {
                let Some(handle) = self
                    .connection
                    .acquire(publication.name.category(), publication.publication)?
                else {
                    break;
                };
                let member = join(id, handle, &mut self.pending_events);
                if let Some(Subscription::Pattern { members, .. }) = self.channels.get_mut(&id) {
                    members.push(member);
                }
            }
        }
        Ok(())
    }

    /// Take the channels `pattern` matches as subscription `id`, read
    /// as `replay` says, queueing their [`Event::ChannelJoined`]. They
    /// start and are marked as `replay` says, or, for the `catch_up` on
    /// a new server, read from their oldest retained record unmarked.
    /// Opens the channel publications first if the session has not and
    /// the subscription grows.
    fn subscribe_pattern(
        &mut self,
        id: ChannelId,
        pattern: ChannelPattern,
        replay: ReplayMode,
        catch_up: bool,
    ) -> Result<Subscription> {
        if replay != ReplayMode::PastOnly && self.publications.is_none() {
            self.publications = Some(self.connection.open_channel_publications()?);
        }
        let snapshot = self.connection.subscribe(&pattern)?;
        let members = snapshot
            .channels
            .into_iter()
            .map(|channel| {
                match replay {
                    _ if catch_up => {}
                    ReplayMode::Live => channel.handle.fast_forward(),
                    ReplayMode::PastThenLive => channel.handle.mark_live_edge(),
                    ReplayMode::PastOnly => channel.handle.stop_at_live_edge(),
                }
                join(id, channel.handle, &mut self.pending_events)
            })
            .collect();
        Ok(Subscription::Pattern {
            pattern,
            replay,
            published_through: snapshot.published_through,
            members,
        })
    }

    /// Queue what the connection ending ends, then
    /// [`Event::Disconnected`] with the reason the server recorded in
    /// shared memory, sampled and cached on the connection so
    /// [`Connection::disconnect_info`] agrees with it. Subscriptions stay,
    /// for a reconnect.
    fn queue_disconnect(&mut self) {
        let info = self.connection.sample_disconnect().clone();
        let time = SystemTime::now();
        let events = &mut self.pending_events;
        self.channels
            .retain(|&id, subscription| match subscription {
                Subscription::Pattern {
                    pattern,
                    members,
                    replay,
                    ..
                } => {
                    events.extend(
                        members
                            .drain(..)
                            .map(|member| leave(id, &member, ChannelEndReason::Disconnected, time)),
                    );
                    let past_only = *replay == ReplayMode::PastOnly;
                    if past_only {
                        // Its past went with the server.
                        events.push_back(Event::SourceEnded {
                            source: subscription_source(id, pattern),
                            time,
                        });
                    }
                    !past_only
                }
                Subscription::View(handle) => {
                    events.push_back(Event::ChannelEnded {
                        id,
                        reason: ChannelEndReason::Disconnected,
                    });
                    events.push_back(Event::SourceEnded {
                        source: view_source(id, handle),
                        time,
                    });
                    false
                }
            });
        let poller = &mut self.query_poller;
        self.queries.retain(|&id, query| {
            if query.spec.options.replay != ReplayMode::PastOnly {
                return true;
            }
            // Its past went with the server.
            poller.take_query(id);
            events.push_back(Event::QueryError {
                id,
                error: ClientError::Disconnected(info.clone()),
            });
            events.push_back(Event::SourceEnded {
                source: query_source(id, &query.spec.expr, &query.spec.options),
                time,
            });
            false
        });
        for (&id, query) in &mut self.queries {
            if query.past_complete_due {
                query.past_complete_due = false;
                events.push_back(Event::PastComplete {
                    id,
                    oldest: None,
                    cut_short: true,
                });
            }
        }
        events.push_back(Event::Disconnected { info, time });
    }

    /// Register a pre-built [`QueryHandle`] (from
    /// [`Connection::open_query`]) with the event loop. Use this when
    /// the caller wants to inspect or configure the handle before
    /// committing it to the poller; otherwise prefer
    /// [`Session::add_query`]. Fails as [`Session::add_query`] does while
    /// disconnected, and with [`ClientError::InvalidState`] for a handle
    /// opened on an earlier server.
    pub fn register_query(&mut self, handle: QueryHandle) -> Result<QueryId> {
        self.refuse_disconnected()?;
        self.refuse_earlier_server(handle.server())?;
        let query = RegisteredQuery::new(handle.spec().clone());
        let id = QueryId {
            id: self.next_source_id(),
        };
        self.query_poller.register_query(id, handle)?;
        let source = query_source(id, &query.spec.expr, &query.spec.options);
        self.queries.insert(id, query);
        self.pending_events.push_back(Event::SourceAdded {
            source,
            time: SystemTime::now(),
        });
        Ok(id)
    }

    /// Reclaim a registered query handle; a reconnect no longer opens
    /// the query. Returns `None` if the session holds no
    /// handle for `id`: never registered, retired, or closed by the
    /// connection ending.
    pub fn unregister_query(&mut self, id: QueryId) -> Option<QueryHandle> {
        if matches!(&self.state, PollState::DrainBatch { id: of, .. } if *of == id) {
            self.state = PollState::DispatchReady;
        }
        if let Some(query) = self.queries.remove(&id) {
            self.pending_events
                .retain(|event| !names_source(event, id.id()));
            self.queue_end(query_source(id, &query.spec.expr, &query.spec.options));
        }
        self.query_poller.take_query(id)
    }

    /// Register a [`ChannelHandle`] the caller holds, from
    /// [`Connection::open_channel_view`], [`Connection::subscribe`] or
    /// [`Connection::acquire`], as a channel view: it follows that one
    /// channel until it ends with [`Event::ChannelEnded`], between its
    /// [`Event::SourceAdded`] and [`Event::SourceEnded`]. Fails as
    /// [`register_query`](Self::register_query) does.
    pub fn register_channel_view(&mut self, handle: ChannelHandle) -> Result<ChannelId> {
        self.refuse_disconnected()?;
        self.refuse_earlier_server(handle.server())?;
        let id = ChannelId {
            id: self.next_source_id(),
        };
        self.pending_events.push_back(Event::SourceAdded {
            source: view_source(id, &handle),
            time: SystemTime::now(),
        });
        self.channels.insert(id, Subscription::View(handle));
        Ok(id)
    }

    fn next_source_id(&mut self) -> u64 {
        let id = self.next_source_id;
        self.next_source_id += 1;
        id
    }

    /// Reclaim the channel handles registered under `id`; no further
    /// event names it but its [`Event::SourceEnded`]. Returns `None` if
    /// `id` is unknown.
    pub fn unregister_channel(&mut self, id: ChannelId) -> Option<Vec<ChannelHandle>> {
        let subscription = self.channels.remove(&id)?;
        self.release_unused_publications();
        self.pending_events
            .retain(|event| !names_source(event, id.id()));
        let source = match &subscription {
            Subscription::Pattern { pattern, .. } => subscription_source(id, pattern),
            Subscription::View(handle) => view_source(id, handle),
        };
        self.queue_end(source);
        Some(subscription.into_handles())
    }

    /// Open a real-time channel view over a node identified by `(idx, xid)`
    /// and register it with the event loop, so appended records surface
    /// through [`Session::poll`] as [`Event::ChannelReady`]. Unlike
    /// [`Session::subscribe_channel`], the node is named by the caller's
    /// prior knowledge of `(idx, xid)` rather than by a server-registered
    /// channel name; a stale pair is rejected with
    /// [`ClientError::Claim`](crate::client::ClientError::Claim). The view
    /// ends with [`Event::ChannelEnded`] once the node's writer closes it.
    /// Live-only: there is no counterpart on an import session. Fails as
    /// [`Session::add_query`] does while disconnected.
    pub fn add_channel_view(
        &mut self,
        idx: crate::format::NodeIdx,
        xid: crate::format::Xid,
    ) -> Result<ChannelId> {
        self.refuse_disconnected()?;
        let handle = self.connection.open_channel_view(idx, xid)?;
        self.register_channel_view(handle)
    }
}

impl Backend for LiveSession {
    fn add_query(&mut self, query: QueryExpr, options: QueryOptions) -> Result<QueryId> {
        self.refuse_disconnected()?;
        let handle = self.connection.open_query(query, options)?;
        self.register_query(handle)
    }

    fn unregister_query(&mut self, id: QueryId) -> bool {
        let registered = self.queries.contains_key(&id);
        LiveSession::unregister_query(self, id);
        registered
    }

    fn describe_query(&mut self, query: QueryExpr, options: QueryOptions) -> Result<String> {
        self.refuse_disconnected()?;
        self.connection.describe_query(query, options)
    }

    fn compile_query(&self, query: QueryExpr, options: CompileOptions) -> Result<CompiledQuery> {
        crate::query::compile_with(query, self.connection.record_store(), options)
            .map_err(ClientError::Compile)
    }

    fn subscribe_channel(
        &mut self,
        pattern: &ChannelPattern,
        options: ChannelOptions,
    ) -> Result<ChannelId> {
        self.refuse_disconnected()?;
        let id = ChannelId {
            id: self.next_source_id,
        };
        let time = SystemTime::now();
        let joins = self.pending_events.len();
        let subscription = self.subscribe_pattern(id, pattern.clone(), options.replay, false)?;
        self.next_source_id += 1;
        self.channels.insert(id, subscription);
        self.pending_events.insert(
            joins,
            Event::SourceAdded {
                source: subscription_source(id, pattern),
                time,
            },
        );
        Ok(id)
    }

    fn unregister_channel(&mut self, id: ChannelId) -> bool {
        LiveSession::unregister_channel(self, id).is_some()
    }

    fn channel_fast_forward(&self, id: ChannelId) -> bool {
        match self.channels.get(&id) {
            Some(subscription) => {
                subscription.handles().for_each(ChannelHandle::fast_forward);
                true
            }
            None => false,
        }
    }

    fn channel_info(&self, id: ChannelId) -> Vec<(Xid, u8)> {
        self.channels
            .get(&id)
            .map(|subscription| {
                subscription
                    .handles()
                    .map(|h| (h.xid(), h.level()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn list_channels(&mut self) -> Result<Vec<ChannelCategory>> {
        self.refuse_disconnected()?;
        self.connection.list_channels()
    }

    fn poll(&mut self, timeout: Option<Duration>) -> Result<Option<Event>> {
        if let Some(event) = self.pending_events.pop_front() {
            return Ok(Some(event));
        }
        if self.liveness == Liveness::Gone {
            return self.poll_next_server(timeout);
        }
        // No deadline, for no timeout or one past what an `Instant`
        // holds: the call waits forever.
        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        loop {
            let cur = std::mem::replace(&mut self.state, PollState::Idle);
            match cur {
                PollState::Idle => {
                    if let Some(changed) = self.refresh_schema() {
                        return Ok(Some(changed));
                    }
                    if self.liveness == Liveness::Alive {
                        match self.join_published_channels() {
                            Ok(()) => {}
                            // The connection ended: the session reports it
                            // once the drain finds nothing more.
                            Err(ClientError::Disconnected(_)) => self.liveness = Liveness::Closed,
                            Err(error) => return Err(error),
                        }
                    }
                    // Snapshot (id, index) pairs only; lookup at
                    // pull-time so mid-cycle unregisters take effect on
                    // the next pull (skip-on-miss in DrainChannels).
                    self.channel_queue.clear();
                    for (&id, subscription) in &self.channels {
                        self.channel_queue
                            .extend((0..subscription.len()).map(|i| (id, i)));
                    }
                    self.state = PollState::DrainChannels;
                    if let Some(event) = self.pending_events.pop_front() {
                        return Ok(Some(event));
                    }
                }
                PollState::DrainChannels => {
                    let Some(&(id, index)) = self.channel_queue.front() else {
                        // The drain pass is over, so no snapshotted index
                        // is pending.
                        self.retire_ended_channels();
                        self.state = PollState::PollWait;
                        if let Some(event) = self.pending_events.pop_front() {
                            return Ok(Some(event));
                        }
                        continue;
                    };
                    let handle = self
                        .channels
                        .get_mut(&id)
                        .and_then(|subscription| subscription.handle_mut(index));
                    let pull = match handle {
                        Some(handle) => handle
                            .next_record()
                            .map(|record| (record, handle.is_past())),
                        None => {
                            // Unregistered between calls; silent skip.
                            self.channel_queue.pop_front();
                            self.state = PollState::DrainChannels;
                            continue;
                        }
                    };
                    match pull {
                        Some((record, past)) => {
                            self.state = PollState::DrainChannels;
                            let ready = Event::ChannelReady { id, record, past };
                            // Reading the record resolved its type.
                            if let Some(changed) = self.schema_changed() {
                                self.pending_events.push_front(ready);
                                return Ok(Some(changed));
                            }
                            return Ok(Some(ready));
                        }
                        None => {
                            // Current channel drained; advance.
                            self.channel_queue.pop_front();
                            self.state = PollState::DrainChannels;
                        }
                    }
                }
                PollState::PollWait => {
                    // Once the server has closed there is nothing to
                    // wait for: only frames it managed to write before
                    // it went are left, and they are ready or absent.
                    let wait = match self.liveness {
                        Liveness::Alive => deadline
                            .map(|deadline| deadline.saturating_duration_since(Instant::now())),
                        Liveness::Closed | Liveness::Gone => Some(Duration::ZERO),
                    };
                    let ready = self.query_poller.poll(wait)?;
                    if ready.control_readable {
                        match self.connection.probe_control() {
                            ControlProbe::Closed => self.liveness = Liveness::Closed,
                            ControlProbe::Alive => {
                                // Spurious wake-up; watch again.
                                self.query_poller.rearm_control()?;
                            }
                            ControlProbe::Unsolicited => {
                                // The frame stays queued, so every poll
                                // keeps reporting it until the session
                                // is torn down.
                                self.query_poller.rearm_control()?;
                                self.state = PollState::Idle;
                                return Err(ProtocolError::UnsolicitedMessage.into());
                            }
                        }
                    } else if self.liveness != Liveness::Alive && ready.queries.is_empty() {
                        // The drain pass found nothing more on either
                        // the channels or the query sockets.
                        self.liveness = Liveness::Gone;
                        self.state = PollState::Idle;
                        self.queue_disconnect();
                        return Ok(self.pending_events.pop_front());
                    }
                    self.ready_queue.clear();
                    self.ready_queue.extend(ready.queries);
                    self.state = PollState::DispatchReady;
                }
                PollState::DispatchReady => {
                    let Some(id) = self.ready_queue.pop_front() else {
                        self.state = PollState::Idle;
                        if self.liveness != Liveness::Alive {
                            // Keep draining instead of reporting an idle
                            // tick; the next PollWait ends the session.
                            continue;
                        }
                        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                            return Ok(None);
                        }
                        // A pass that found nothing before the deadline,
                        // after a spurious wake-up or a catch-up's end:
                        // the next drains the channels and waits again.
                        continue;
                    };
                    match self.query_poller.dispatch_query(id) {
                        Ok(Some(QueryRecv::Batch(set))) => {
                            // Drain the matches on subsequent poll
                            // cycles, then any server-side drop.
                            self.state = PollState::DrainBatch {
                                id,
                                set,
                                read: SystemTime::now(),
                            };
                            // A match's records resolve their types only
                            // as the client reads them.
                            if let Some(changed) = self.refresh_schema() {
                                return Ok(Some(changed));
                            }
                        }
                        Ok(Some(QueryRecv::PastComplete { oldest })) => {
                            self.state = PollState::DispatchReady;
                            let Some(query) = self
                                .queries
                                .get_mut(&id)
                                .filter(|query| query.past_complete_due)
                            else {
                                // The end of a reconnect's catch-up.
                                continue;
                            };
                            if query.spec.options.replay == ReplayMode::PastOnly {
                                // The poller has already retired the
                                // handle.
                                let source =
                                    query_source(id, &query.spec.expr, &query.spec.options);
                                self.queries.remove(&id);
                                self.pending_events.push_back(Event::SourceEnded {
                                    source,
                                    time: SystemTime::now(),
                                });
                            } else {
                                query.past_complete_due = false;
                            }
                            return Ok(Some(Event::PastComplete {
                                id,
                                oldest,
                                cut_short: false,
                            }));
                        }
                        Ok(None) => {
                            // Unregistered between calls; silent skip.
                            self.state = PollState::DispatchReady;
                        }
                        // dispatch_query removed the entry before
                        // returning, so there's nothing to reclaim here.
                        Err(ClientError::Disconnected(_)) => {
                            // The connection ended: the session reports it
                            // once the drain finds nothing more.
                            if self.liveness == Liveness::Alive {
                                self.liveness = Liveness::Closed;
                            }
                            self.state = PollState::DispatchReady;
                        }
                        Err(error) => {
                            if let Some(query) = self.queries.remove(&id) {
                                self.pending_events.push_back(Event::SourceEnded {
                                    source: query_source(id, &query.spec.expr, &query.spec.options),
                                    time: SystemTime::now(),
                                });
                            }
                            self.state = PollState::DispatchReady;
                            return Ok(Some(Event::QueryError { id, error }));
                        }
                    }
                }
                PollState::DrainBatch { id, mut set, read } => {
                    if let Some(m) = set.next_match() {
                        self.state = PollState::DrainBatch { id, set, read };
                        let past = self
                            .queries
                            .get(&id)
                            .is_some_and(|query| query.past_complete_due);
                        return Ok(Some(Event::QueryReady { id, m, past }));
                    }
                    // Batch exhausted; dropping `set` releases its
                    // AckGuard Rc, firing the ack if no outstanding
                    // Match keeps the guard alive.
                    self.state = PollState::DispatchReady;
                    let count = set.dropped();
                    if count > 0 {
                        return Ok(Some(Event::Dropped {
                            id,
                            count,
                            time: read,
                        }));
                    }
                }
            }
        }
    }

    fn is_exhausted(&self) -> bool {
        match self.liveness {
            Liveness::Alive => {
                self.pending_events.is_empty()
                    && self.query_poller.is_empty()
                    && self.channels.is_empty()
            }
            // Even with every source retired, poll has the disconnect to
            // report.
            Liveness::Closed => false,
            Liveness::Gone => self.pending_events.is_empty() && !self.reconnects(),
        }
    }

    fn schema(&self) -> Rc<dyn SchemaRegistry> {
        self.connection.record_store_rc()
    }

    fn subscribed_channels(&self) -> SubscribedChannels {
        // A view opened at a node has no name.
        let mut channels: Vec<(ChannelName, Xid, u8)> = self
            .channels
            .values()
            .flat_map(Subscription::handles)
            .filter_map(|h| h.name().map(|n| (n.clone(), h.xid(), h.level())))
            .collect();
        channels.sort();
        channels.dedup();
        SubscribedChannels { channels }
    }

    fn capture_generation(&self) -> u16 {
        1
    }

    fn server(&self) -> ServerId {
        self.connection.server_id()
    }

    fn server_info(&self) -> Rc<ServerInfo> {
        self.connection.server_info_rc()
    }

    fn expect_server_name(&mut self, name: &str) {
        self.expected_name = Some(name.to_string());
    }

    fn set_reconnect(&mut self, reconnect: bool) {
        self.reconnect = reconnect;
    }

    fn put_back(&mut self, event: Event) {
        self.pending_events.push_front(event);
    }

    fn live(&self) -> Option<&LiveSession> {
        Some(self)
    }

    fn live_mut(&mut self) -> Option<&mut LiveSession> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::{Channel, ChannelName};
    use crate::client::connection::Connection;
    use crate::format::{RecordId, Xid};
    use crate::registry::RecordSpec;
    use crate::server::{Server, ServerSettings};
    use crate::transaction::TransactionMut;
    use std::collections::HashMap;
    use std::time::Instant;
    use tempfile::tempdir;

    fn boot_with(settings: ServerSettings) -> (tempfile::TempDir, Server, Connection) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, settings).unwrap();
        server.start_accepting();
        let client = Connection::connect(&path, "test-session", Duration::from_secs(5)).unwrap();
        (dir, server, client)
    }

    fn boot() -> (tempfile::TempDir, Server, Connection) {
        boot_with(ServerSettings::default())
    }

    /// A new server instance at the socket in `dir`, where
    /// [`boot_with`] made the one before it.
    fn restart_with(dir: &tempfile::TempDir, settings: ServerSettings) -> Server {
        let server = Server::new(&dir.path().join("listen"), None, settings).unwrap();
        server.start_accepting();
        server
    }

    fn restart(dir: &tempfile::TempDir) -> Server {
        restart_with(dir, ServerSettings::default())
    }

    /// The first event after the disconnect, past the connector's
    /// states: [`Event::Reconnected`] for the server the session now
    /// reads, within 5 s.
    fn assert_reconnected(session: &mut LiveSession) {
        let deadline = Instant::now() + Duration::from_secs(5);
        match next_event(session, deadline) {
            Event::Reconnected { server, .. } => {
                assert_eq!(server, session.connection().server_id())
            }
            _ => panic!("expected Reconnected first"),
        }
    }

    fn pattern(pattern: &str) -> ChannelPattern {
        ChannelPattern::new(pattern).unwrap()
    }

    /// Reads each channel from its oldest retained record, then follows it.
    const PAST_THEN_LIVE: ChannelOptions = ChannelOptions {
        replay: ReplayMode::PastThenLive,
    };

    /// Settings with an externally driven retention clock, so wheel
    /// content is deterministic under test.
    fn external_clock_settings() -> ServerSettings {
        ServerSettings {
            history_tick_interval: None,
            ..Default::default()
        }
    }

    /// Whether `event` tells about sources: the session's own joining or
    /// leaving it, or a capture note.
    fn about_sources(event: &Event) -> bool {
        matches!(
            event,
            Event::SourceAdded { .. } | Event::SourceEnded { .. } | Event::CaptureNote { .. }
        )
    }

    /// The events of `session`'s sources joining and leaving it, as
    /// `added <id>` and `ended <id>`, until it idles; it delivers no
    /// other.
    fn source_events(session: &mut LiveSession) -> Vec<String> {
        let mut seen = Vec::new();
        while let Some(event) = session.poll(Some(Duration::ZERO)).unwrap() {
            seen.push(match event {
                Event::SourceAdded { source, .. } => format!("added {}", source.id()),
                Event::SourceEnded { source, .. } => format!("ended {}", source.id()),
                _ => panic!("expected only source events"),
            });
        }
        seen
    }

    /// Pump the session until it yields an event neither
    /// [`about_sources`] nor [`Event::Waiting`], or the deadline hits.
    fn next_event(session: &mut LiveSession, deadline: Instant) -> Event {
        loop {
            assert!(Instant::now() < deadline, "timed out waiting for an event");
            match session.poll(Some(Duration::from_millis(200))).unwrap() {
                Some(Event::Waiting { .. }) => {}
                Some(e) if !about_sources(&e) => return e,
                _ => {}
            }
        }
    }

    /// Pump the session until it yields a channel record, past the
    /// channels joining ahead of it.
    fn next_channel_record(
        session: &mut LiveSession,
        deadline: Instant,
    ) -> (ChannelId, ChannelRecord) {
        loop {
            match next_event(session, deadline) {
                Event::ChannelReady { id, record, .. } => return (id, record),
                Event::ChannelJoined { .. } => {}
                _ => panic!("expected Event::ChannelReady"),
            }
        }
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
    fn poll_empty_session_returns_none_after_timeout() {
        let (_dir, _server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        let started = Instant::now();
        let result = session.poll(Some(Duration::from_millis(50))).unwrap();
        let elapsed = started.elapsed();
        assert!(result.is_none(), "no sources => no event");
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
        assert!(session.is_exhausted(), "no sources => exhausted");
    }

    #[test]
    fn register_and_unregister_query_round_trip() {
        let (_dir, _server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        assert!(session.is_exhausted());

        let handle = session
            .connection_mut()
            .open_query("*", QueryOptions::default())
            .unwrap();
        let token = session.register_query(handle).unwrap();
        assert!(
            !session.is_exhausted(),
            "registered query must make the session non-exhausted"
        );

        let returned = session.unregister_query(token);
        assert!(
            returned.is_some(),
            "unregister must hand back the handle when the token is known"
        );
        assert!(!session.is_exhausted(), "its source events are due");
        assert_eq!(source_events(&mut session), ["added 1", "ended 1"]);
        assert!(session.is_exhausted());
        assert!(
            session.unregister_query(token).is_none(),
            "second unregister of the same id returns None"
        );
    }

    #[test]
    fn poll_yields_query_ready_for_matched_transaction() {
        let (_dir, server, connection) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        let mut session = LiveSession::new(connection).unwrap();
        let handle = session
            .connection_mut()
            .open_query("*", QueryOptions::default())
            .unwrap();
        let token = session.register_query(handle).unwrap();

        write_status_txn(&server, 100, 200);

        assert!(matches!(
            session.poll(Some(Duration::ZERO)).unwrap(),
            Some(Event::SourceAdded {
                source: Source::Query { id, .. },
                ..
            }) if id == token
        ));
        // Pump until the state machine reaches DrainBatch and yields
        // the QueryReady event for the produced match.
        let deadline = Instant::now() + Duration::from_secs(2);
        let event = loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Event::QueryReady"
            );
            if let Some(e) = session.poll(Some(Duration::from_millis(200))).unwrap() {
                break e;
            }
        };

        match event {
            Event::QueryReady { id, m, past: false } => {
                assert_eq!(id, token, "event id must match the registered token");
                assert_eq!(m.xid().get(), 100);
            }
            _ => panic!("expected Event::QueryReady"),
        }

        // Next poll cycle has nothing pending: DrainBatch exhausts
        // (set drops, ack fires) and DispatchReady -> Idle returns None.
        let follow_up = session.poll(Some(Duration::from_millis(50))).unwrap();
        assert!(
            follow_up.is_none(),
            "second poll has no pending event from this match"
        );
    }

    #[test]
    fn subscribe_channel_takes_a_pattern() {
        let (_dir, server, connection) = boot();
        let ch = named_channel(&server, "test-channel", b"first");

        let mut session = LiveSession::new(connection).unwrap();
        let missing = session
            .subscribe_channel(&pattern("missing"), PAST_THEN_LIVE)
            .unwrap();
        let matching = session
            .subscribe_channel(&pattern("TEST-channel()"), PAST_THEN_LIVE)
            .unwrap();
        match poll_until_idle(&mut session).as_slice() {
            [
                Event::ChannelJoined { id, name, xid, .. },
                Event::ChannelReady { id: of, record, .. },
            ] => {
                assert_eq!(
                    (*id, name.to_string().as_str(), *xid),
                    (matching, "test-channel", ch.xid())
                );
                assert_eq!(*of, matching);
                assert_eq!(record.data(), b"first");
            }
            _ => panic!("expected the channel to join, then its record"),
        }
        assert!(session.channel_info(missing).is_empty());
    }

    #[test]
    fn subscribe_then_unregister_channel_round_trip() {
        let (_dir, server, connection) = boot();

        // Register an empty channel server-side so subscribe finds it.
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        ch.register(server.channel_registry().clone(), "test-channel", None)
            .unwrap();

        let mut session = LiveSession::new(connection).unwrap();
        assert!(session.is_exhausted());

        let channel = session
            .subscribe_channel(&pattern("test-channel"), PAST_THEN_LIVE)
            .unwrap();
        assert!(
            !session.is_exhausted(),
            "registered channel must make the session non-exhausted"
        );

        let returned = session.unregister_channel(channel);
        assert!(
            returned.is_some(),
            "unregister must hand back the handle when the id is known"
        );
        assert!(!session.is_exhausted(), "its source events are due");
        assert_eq!(source_events(&mut session), ["added 1", "ended 1"]);
        assert!(session.is_exhausted());
        assert!(
            session.unregister_channel(channel).is_none(),
            "second unregister of the same id returns None"
        );
    }

    #[test]
    fn session_holds_the_publications_while_it_has_a_pattern_subscription() {
        let (_dir, server, connection) = boot();
        let ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        let mut session = LiveSession::new(connection).unwrap();
        session.add_channel_view(ch.head().idx(), ch.xid()).unwrap();
        assert!(session.publications.is_none());

        let first = session
            .subscribe_channel(&pattern("a"), PAST_THEN_LIVE)
            .unwrap();
        let second = session
            .subscribe_channel(&pattern("b"), PAST_THEN_LIVE)
            .unwrap();
        assert!(session.publications.is_some());
        session.unregister_channel(first).unwrap();
        assert!(session.publications.is_some());
        session.unregister_channel(second).unwrap();
        assert!(session.publications.is_none());
    }

    #[test]
    fn subscription_covers_every_channel_under_its_name() {
        let (_dir, server, connection) = boot();
        let record_id = RecordId::new(1).unwrap();
        let mut channels = Vec::new();
        for payload in [b"first", b"other"] {
            let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
            ch.write(record_id, payload).unwrap();
            ch.register(server.channel_registry().clone(), "shared", None)
                .unwrap();
            channels.push(ch);
        }

        let mut session = LiveSession::new(connection).unwrap();
        let channel = session
            .subscribe_channel(&pattern("shared"), PAST_THEN_LIVE)
            .unwrap();
        assert_eq!(session.channel_info(channel).len(), 2);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut payloads = Vec::new();
        while payloads.len() < 2 {
            let (id, record) = next_channel_record(&mut session, deadline);
            assert_eq!(id, channel);
            payloads.push(record.data().to_vec());
        }
        payloads.sort();
        assert_eq!(payloads, [b"first".to_vec(), b"other".to_vec()]);

        assert!(session.channel_fast_forward(channel));
        let handles = session.unregister_channel(channel).unwrap();
        assert_eq!(handles.len(), 2);
        assert_eq!(source_events(&mut session), ["ended 1"]);
        assert!(session.is_exhausted());
    }

    #[test]
    fn poll_yields_channel_ready_for_subscribed_channel() {
        let (_dir, server, connection) = boot();

        // Write a record into a server-side channel and register it.
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        let record_id = RecordId::new(1).unwrap();
        ch.write(record_id, b"hello").unwrap();
        ch.register(server.channel_registry().clone(), "test-channel", None)
            .unwrap();

        let mut session = LiveSession::new(connection).unwrap();
        let channel = session
            .subscribe_channel(&pattern("test-channel"), PAST_THEN_LIVE)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        match next_event(&mut session, deadline) {
            Event::ChannelJoined { id, name, xid, .. } => {
                assert_eq!(
                    (id, name.to_string().as_str(), xid),
                    (channel, "test-channel", ch.xid())
                );
            }
            _ => panic!("expected Event::ChannelJoined"),
        }
        match next_event(&mut session, deadline) {
            Event::ChannelReady { id, record, .. } => {
                assert_eq!(id, channel, "event id must match the registered channel id");
                assert_eq!(
                    record.name().map(ToString::to_string).as_deref(),
                    Some("test-channel")
                );
                assert_eq!(record.data(), b"hello");
            }
            _ => panic!("expected Event::ChannelReady"),
        }
    }

    #[test]
    fn add_channel_view_yields_channel_ready_by_idx_xid() {
        use crate::format::Xid;

        let (_dir, server, connection) = boot();

        // A server-side node named only by its (idx, xid) - no registration.
        let xid = Xid::new(200).unwrap();
        let mut ch = Channel::new(xid, server.store().clone(), None).unwrap();
        let record_id = RecordId::new(1).unwrap();
        ch.write(record_id, b"hello").unwrap();
        let idx = ch.head().idx();

        let mut session = LiveSession::new(connection).unwrap();
        let id = session.add_channel_view(idx, xid).unwrap();

        match session.poll(Some(Duration::ZERO)).unwrap() {
            Some(Event::SourceAdded { source, .. }) => {
                assert_eq!(
                    source,
                    Source::View {
                        id,
                        name: None,
                        xid
                    }
                );
                assert_eq!(source.to_string(), r##"view "#200""##);
            }
            _ => panic!("expected the view's Event::SourceAdded first"),
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let event = loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Event::ChannelReady"
            );
            if let Some(e) = session.poll(Some(Duration::from_millis(200))).unwrap() {
                break e;
            }
        };

        match event {
            Event::ChannelReady {
                id: got, record, ..
            } => {
                assert_eq!(got, id);
                assert_eq!(record.name(), None, "a node-view carries no channel name");
                assert_eq!(record.data(), b"hello");
            }
            _ => panic!("expected Event::ChannelReady"),
        }
    }

    #[test]
    fn add_channel_view_checkpoints_across_nodes_releasing_earlier() {
        use crate::format::Xid;

        let (_dir, server, connection) = boot();
        let store = server.store().clone();
        let initial_in_use = store.nodes_in_use();

        // Build a producer chain that genuinely spans several nodes and
        // pin the whole chain (backlog None) so nothing is reclaimed
        // before the client reads it. Each record takes a large fraction
        // of a node so a handful of writes forces multiple chain nodes.
        let xid = Xid::new(300).unwrap();
        let mut ch = Channel::new(xid, store.clone(), None).unwrap();
        let record_id = RecordId::new(1).unwrap();
        let data = vec![0xEEu8; store.max_record_payload() / 2 + 1];
        let written = 8;
        for _ in 0..written {
            ch.write(record_id, &data).unwrap();
        }
        let chain_len = ch.chain_length();
        assert!(chain_len > 1, "test requires a multi-node chain");
        let head_idx = ch.head().idx();

        // Open a real-time view at the chain head by (idx, xid).
        let mut session = LiveSession::new(connection).unwrap();
        let id = session.add_channel_view(head_idx, xid).unwrap();

        // Drain every record. Dropping each ChannelReady event releases
        // the owned record; when the last outstanding record drops, the
        // reader auto-checkpoints, exchanging its held head-anchor for
        // one further down the chain.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut count = 0;
        while count < written {
            assert!(
                Instant::now() < deadline,
                "timed out draining view (got {count})"
            );
            if let Some(event) = session.poll(Some(Duration::from_millis(200))).unwrap() {
                match event {
                    Event::ChannelReady {
                        id: got, record, ..
                    } => {
                        assert_eq!(got, id);
                        assert_eq!(record.data().len(), data.len());
                        count += 1;
                        // event/record dropped here: the reader may
                        // checkpoint its cursor forward.
                    }
                    Event::SourceAdded { .. } => {}
                    _ => panic!("expected Event::ChannelReady"),
                }
            }
        }
        assert_eq!(count, written);

        // Push the queued checkpoint Transfer(s) and force a round-trip so
        // the server has applied them before we drop the producer and
        // inspect refcounts. The Transfer and the request share one
        // ordered stream, so a completed request implies applied Transfers.
        session.connection_mut().flush().unwrap();
        let _ = session.list_channels().unwrap();

        // The producer lets go of the whole chain. The client's cursor has
        // checkpointed forward to the tail, so it pins only that one node;
        // every earlier node is now unreferenced and reclaimed. Had the
        // cursor stayed anchored at the head, dec_chain's forward cascade
        // would keep all `chain_len` nodes alive and this would be
        // `initial_in_use + chain_len` instead.
        drop(ch);
        let in_use = store.nodes_in_use();
        assert_eq!(
            in_use,
            initial_in_use + 1,
            "view must pin only the tail after draining; earlier nodes of \
             the {chain_len}-node chain must be released"
        );
    }

    #[test]
    fn add_query_compiles_registers_and_returns_id() {
        let (_dir, _server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        assert!(session.is_exhausted());

        let id = session
            .add_query("*".into(), QueryOptions::default())
            .unwrap();
        assert!(
            !session.is_exhausted(),
            "add_query must register the handle, making session non-exhausted"
        );

        let returned = session.unregister_query(id);
        assert!(
            returned.is_some(),
            "handle round-trips via add_query + unregister_query"
        );
        assert_eq!(source_events(&mut session), ["added 1", "ended 1"]);
        assert!(session.is_exhausted());
    }

    #[test]
    fn poll_drains_multiple_records_from_subscribed_channel() {
        let (_dir, server, connection) = boot();

        // Pre-load two records into the channel before subscribing.
        // A single subscribe must surface both as successive
        // ChannelReady events under the same channel id.
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        let record_id = RecordId::new(1).unwrap();
        ch.write(record_id, &7u32.to_le_bytes()).unwrap();
        ch.write(record_id, &11u32.to_le_bytes()).unwrap();
        ch.register(server.channel_registry().clone(), "test-channel", None)
            .unwrap();

        let mut session = LiveSession::new(connection).unwrap();
        let channel = session
            .subscribe_channel(&pattern("test-channel"), PAST_THEN_LIVE)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        while payloads.len() < 2 {
            let (id, record) = next_channel_record(&mut session, deadline);
            assert_eq!(id, channel);
            assert_eq!(
                record.name().map(ToString::to_string).as_deref(),
                Some("test-channel")
            );
            payloads.push(record.data().to_vec());
        }
        assert!(payloads.contains(&7u32.to_le_bytes().to_vec()));
        assert!(payloads.contains(&11u32.to_le_bytes().to_vec()));
    }

    #[test]
    fn channel_fast_forward_skips_backlog_keeps_live() {
        // Backs the demo-client's `--replay live` channel behavior:
        // fast-forwarding right after subscribe discards the retained
        // backlog, so only records written afterwards are delivered.
        let (_dir, server, connection) = boot();

        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        let record_id = RecordId::new(1).unwrap();
        // Two records precede the subscription: the backlog.
        ch.write(record_id, &7u32.to_le_bytes()).unwrap();
        ch.write(record_id, &11u32.to_le_bytes()).unwrap();
        ch.register(server.channel_registry().clone(), "test-channel", None)
            .unwrap();

        let mut session = LiveSession::new(connection).unwrap();
        let channel = session
            .subscribe_channel(&pattern("test-channel"), PAST_THEN_LIVE)
            .unwrap();

        // Jump past the backlog, then append a fresh record.
        assert!(session.channel_fast_forward(channel));
        ch.write(record_id, &42u32.to_le_bytes()).unwrap();

        // The first (and only expected) delivery is the post-fast-forward
        // record; a leaked backlog record would fail the value check.
        let deadline = Instant::now() + Duration::from_secs(2);
        let payload = loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the live record"
            );
            match session.poll(Some(Duration::from_millis(200))).unwrap() {
                Some(Event::ChannelReady { id, record, .. }) => {
                    assert_eq!(id, channel);
                    break record.data().to_vec();
                }
                Some(Event::SourceAdded { .. } | Event::ChannelJoined { .. }) => {}
                Some(_) => panic!("expected Event::ChannelReady"),
                None => {}
            }
        };
        assert_eq!(
            payload,
            42u32.to_le_bytes(),
            "backlog must be skipped; only the live record survives"
        );
    }

    #[test]
    fn past_then_live_emits_past_complete_then_streams_live() {
        use crate::protocol::ReplayMode;

        let (_dir, server, connection) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        let mut session = LiveSession::new(connection).unwrap();
        let token = session
            .add_query(
                "*".into(),
                QueryOptions {
                    replay: ReplayMode::PastThenLive,
                    ..Default::default()
                },
            )
            .unwrap();

        // Nothing was logged before the query opened, so the replay is
        // empty and the marker is the first event past the source's.
        let deadline = Instant::now() + Duration::from_secs(2);
        match next_event(&mut session, deadline) {
            Event::PastComplete {
                id,
                oldest,
                cut_short: false,
            } => {
                assert_eq!(id, token);
                assert!(oldest.is_none(), "empty replay carries no oldest timestamp");
            }
            _ => panic!("expected Event::PastComplete as the first event"),
        }
        assert!(
            !session.is_exhausted(),
            "past-then-live continues onto the live stream"
        );

        // Live matches flow after the marker.
        write_status_txn(&server, 100, 200);
        let event = loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Event::QueryReady"
            );
            if let Some(e) = session.poll(Some(Duration::from_millis(200))).unwrap() {
                break e;
            }
        };
        match event {
            Event::QueryReady { id, m, past: false } => {
                assert_eq!(id, token);
                assert_eq!(m.xid().get(), 100);
            }
            _ => panic!("expected Event::QueryReady after the marker"),
        }
    }

    /// A drop comes after the matches of the batch that reported it:
    /// the server drops only while the query's buffer is full, so what
    /// it lost came after them.
    #[test]
    fn a_drop_follows_the_batch_that_reported_it() {
        let (_dir, server, connection) = boot();
        register_status(&server);
        let mut session = LiveSession::new(connection).unwrap();
        let query = session
            .add_query("status".into(), past_options(ReplayMode::Live, Some(1)))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // Holding a match holds back its batch's ack: two batches out
        // unacked, and the server sends no more.
        let mut held = Vec::new();
        for xid in 1..=2 {
            write_status_txn(&server, xid, 200);
            held.push(next_event(&mut session, deadline));
        }
        // Matching runs as each transaction finalizes: 3 fills the
        // buffer, and 4 and 5 are dropped.
        for xid in 3..=5 {
            write_status_txn(&server, xid, 200);
        }
        let released = SystemTime::now();
        drop(held);

        match next_event(&mut session, deadline) {
            Event::QueryReady { id, m, .. } => assert_eq!((id, m.xid().get()), (query, 3)),
            _ => panic!("expected the buffered match"),
        }
        match next_event(&mut session, deadline) {
            Event::Dropped { id, count, time } => {
                assert_eq!((id, count), (query, 2));
                assert!(time >= released);
            }
            _ => panic!("expected the drop after the batch's match"),
        }
        write_status_txn(&server, 6, 200);
        match next_event(&mut session, deadline) {
            Event::QueryReady { m, .. } => assert_eq!(m.xid().get(), 6),
            _ => panic!("expected the next match"),
        }
    }

    /// The renderer flags a replayed match's header, and not its record
    /// lines.
    #[test]
    fn a_past_match_renders_with_its_header_flagged() {
        use crate::render::{Render, Renderer, layout};

        let (_dir, server, connection) = boot_with(external_clock_settings());
        register_status(&server);
        write_status_txn(&server, 1, 200);
        let mut session = LiveSession::new(connection).unwrap();
        session
            .add_query(
                "status".into(),
                past_options(ReplayMode::PastThenLive, None),
            )
            .unwrap();
        let event = next_event(&mut session, Instant::now() + Duration::from_secs(5));
        assert!(matches!(event, Event::QueryReady { past: true, .. }));

        let mut buf: Vec<u8> = Vec::new();
        event
            .render(&mut Renderer::new(&mut buf, None), None)
            .unwrap();
        let buf = String::from_utf8(buf).unwrap();
        let flags: Vec<&str> = buf
            .lines()
            .map(|line| &line[layout::MARKER_W + 1..layout::COL_TIME - 1])
            .collect();
        assert_eq!(flags[0], "P ");
        assert!(flags.len() > 1);
        assert!(flags[1..].iter().all(|flags| *flags == "  "));
    }

    /// A match rendered as its event names its query on each of its
    /// headers; rendered on its own, on none.
    #[test]
    fn a_match_names_its_query_on_each_header() {
        use crate::render::{Render, Renderer};

        let (_dir, server, connection) = boot_with(external_clock_settings());
        register_status(&server);
        let record_id = server.record_id("status");
        {
            let mut root = TransactionMut::new_root(
                Xid::new(10).unwrap(),
                0,
                server.store().clone(),
                server.query_registry().clone(),
            )
            .unwrap();
            root.channel_mut()
                .write(record_id, &200u16.to_le_bytes())
                .unwrap();
            let mut child = root
                .spawn_child(Xid::new(11).unwrap(), root.level() + 1)
                .unwrap();
            child
                .channel_mut()
                .write(record_id, &404u16.to_le_bytes())
                .unwrap();
        }
        let mut session = LiveSession::new(connection).unwrap();
        session
            .add_query(
                "*".into(),
                QueryOptions {
                    with_context: true,
                    replay: ReplayMode::PastOnly,
                    ..Default::default()
                },
            )
            .unwrap();
        let event = next_event(&mut session, Instant::now() + Duration::from_secs(5));
        let Event::QueryReady { m, .. } = &event else {
            panic!("expected a match");
        };

        let headers = |render: &dyn Fn(&mut Renderer<'_, Vec<u8>>)| {
            let mut buf: Vec<u8> = Vec::new();
            render(&mut Renderer::new(&mut buf, Some("MATCHED".into())));
            String::from_utf8(buf)
                .unwrap()
                .lines()
                .filter(|line| line.starts_with('*'))
                .map(|line| line[line.find("<<").unwrap()..].to_string())
                .collect::<Vec<_>>()
        };
        let as_event = headers(&|r| event.render(r, None).unwrap());
        assert!(as_event.len() > 1, "{as_event:?}");
        assert!(
            as_event
                .iter()
                .all(|header| header.starts_with("<< level=") && header.contains(" source=1")),
            "{as_event:?}"
        );
        let labelled = as_event
            .iter()
            .filter(|header| header.ends_with(" source=1 MATCHED >>"));
        assert_eq!(labelled.count(), 1, "{as_event:?}");
        let alone = headers(&|r| m.render(r, None).unwrap());
        assert_eq!(alone.len(), as_event.len());
        assert!(alone.iter().all(|header| !header.contains("source=")));
    }

    #[test]
    fn past_only_completes_and_retires_cleanly() {
        use crate::protocol::ReplayMode;

        let (_dir, _server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        let token = session
            .add_query(
                "*".into(),
                QueryOptions {
                    replay: ReplayMode::PastOnly,
                    ..Default::default()
                },
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        match next_event(&mut session, deadline) {
            Event::PastComplete {
                id,
                oldest,
                cut_short: false,
            } => {
                assert_eq!(id, token);
                assert!(oldest.is_none());
            }
            _ => panic!("expected Event::PastComplete"),
        }

        // The marker is the query's clean end: the poller has retired
        // the handle, and the source ends, with no QueryError.
        assert!(!session.is_exhausted(), "the source's end is due");
        assert_eq!(source_events(&mut session), ["ended 1"]);
        assert!(
            session.is_exhausted(),
            "past-only query must retire at the marker"
        );
        let follow_up = session.poll(Some(Duration::from_millis(50))).unwrap();
        assert!(follow_up.is_none(), "no further events after retirement");
    }

    #[test]
    fn past_then_live_replays_retained_transactions_in_order() {
        use crate::protocol::ReplayMode;

        let (_dir, server, connection) = boot_with(external_clock_settings());
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        // These finalize (and enter the wheel) before the query opens.
        write_status_txn(&server, 1, 200);
        write_status_txn(&server, 2, 404);

        let mut session = LiveSession::new(connection).unwrap();
        let token = session
            .add_query(
                "*".into(),
                QueryOptions {
                    replay: ReplayMode::PastThenLive,
                    ..Default::default()
                },
            )
            .unwrap();
        // Wholly after registration: live-delivered, never replayed.
        write_status_txn(&server, 3, 500);

        let deadline = Instant::now() + Duration::from_secs(2);
        let events: Vec<Event> = (0..4).map(|_| next_event(&mut session, deadline)).collect();

        match &events[0] {
            Event::QueryReady { id, m, past: true } => {
                assert_eq!(*id, token);
                assert_eq!(m.xid().get(), 1, "replay preserves finalize order");
            }
            _ => panic!("expected replayed QueryReady first"),
        }
        match &events[1] {
            Event::QueryReady { m, past: true, .. } => assert_eq!(m.xid().get(), 2),
            _ => panic!("expected second replayed QueryReady"),
        }
        match &events[2] {
            Event::PastComplete {
                id,
                oldest,
                cut_short: false,
            } => {
                assert_eq!(*id, token);
                assert!(oldest.is_some(), "a non-empty replay reports its oldest");
            }
            _ => panic!("expected PastComplete after the replayed matches"),
        }
        match &events[3] {
            Event::QueryReady { m, past: false, .. } => {
                assert_eq!(m.xid().get(), 3, "live match follows the marker")
            }
            _ => panic!("expected live QueryReady after the marker"),
        }
    }

    #[test]
    fn past_only_replay_chunks_by_capacity_and_completes() {
        use crate::protocol::ReplayMode;

        let (_dir, server, connection) = boot_with(external_clock_settings());
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        write_status_txn(&server, 1, 200);
        write_status_txn(&server, 2, 404);
        write_status_txn(&server, 3, 500);

        let mut session = LiveSession::new(connection).unwrap();
        let token = session
            .add_query(
                "*".into(),
                QueryOptions {
                    replay: ReplayMode::PastOnly,
                    // One match per batch: forces the replay through
                    // multiple ack rounds before the marker.
                    buffer_capacity: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut xids = Vec::new();
        loop {
            match next_event(&mut session, deadline) {
                Event::QueryReady { id, m, past: true } => {
                    assert_eq!(id, token);
                    xids.push(m.xid().get());
                }
                Event::PastComplete {
                    id,
                    oldest,
                    cut_short: false,
                } => {
                    assert_eq!(id, token);
                    assert!(oldest.is_some());
                    break;
                }
                _ => panic!("unexpected event"),
            }
        }
        assert_eq!(xids, vec![1, 2, 3], "replay is lossless and ordered");
        assert_eq!(source_events(&mut session), ["ended 1"]);
        assert!(
            session.is_exhausted(),
            "past-only query retires after the marker"
        );
    }

    #[test]
    fn past_only_replay_delivers_a_full_batch_in_one_frame() {
        use crate::protocol::ReplayMode;

        let (_dir, server, connection) = boot_with(external_clock_settings());
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        // Enough retained transactions that one replay chunk at the
        // default capacity encodes far past the control-channel cap.
        const RETAINED: u64 = 700;
        for xid in 1..=RETAINED {
            write_status_txn(&server, xid, 200);
        }

        let mut session = LiveSession::new(connection).unwrap();
        let token = session
            .add_query(
                "*".into(),
                QueryOptions {
                    replay: ReplayMode::PastOnly,
                    ..Default::default()
                },
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut xids = Vec::new();
        loop {
            match next_event(&mut session, deadline) {
                Event::QueryReady { id, m, past: true } => {
                    assert_eq!(id, token);
                    xids.push(m.xid().get());
                }
                Event::PastComplete { id, .. } => {
                    assert_eq!(id, token);
                    break;
                }
                Event::QueryError { error, .. } => panic!("query stream failed: {error}"),
                _ => panic!("unexpected event"),
            }
        }
        let expected: Vec<u64> = (1..=RETAINED).collect();
        assert_eq!(
            xids, expected,
            "every retained transaction replays in order"
        );
        assert_eq!(source_events(&mut session), ["ended 1"]);
        assert!(session.is_exhausted());
    }

    #[test]
    fn past_replay_delivers_tree_context() {
        use crate::protocol::ReplayMode;
        use crate::transaction::TransactionMut;

        let (_dir, server, connection) = boot_with(external_clock_settings());
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        // A completed tree (root + child) retained on the tree wheel.
        let record_id = server.record_id("status");
        {
            let mut root = TransactionMut::new_root(
                Xid::new(10).unwrap(),
                0,
                server.store().clone(),
                server.query_registry().clone(),
            )
            .unwrap();
            root.channel_mut()
                .write(record_id, &200u16.to_le_bytes())
                .unwrap();
            let mut child = root
                .spawn_child(Xid::new(11).unwrap(), root.level() + 1)
                .unwrap();
            child
                .channel_mut()
                .write(record_id, &404u16.to_le_bytes())
                .unwrap();
        }

        let mut session = LiveSession::new(connection).unwrap();
        let token = session
            .add_query(
                "*".into(),
                QueryOptions {
                    with_context: true,
                    replay: ReplayMode::PastOnly,
                    ..Default::default()
                },
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        match next_event(&mut session, deadline) {
            Event::QueryReady { id, m, past: true } => {
                assert_eq!(id, token);
                let context = m.context().expect("context query match carries its tree");
                assert_eq!(context.xid().get(), 10, "context is the tree root");
            }
            _ => panic!("expected the replayed tree match first"),
        }
        match next_event(&mut session, deadline) {
            Event::PastComplete { .. } => {}
            _ => panic!("expected PastComplete after the tree match"),
        }
        assert_eq!(source_events(&mut session), ["ended 1"]);
        assert!(session.is_exhausted());
    }

    #[test]
    fn min_retain_keeps_a_quiet_servers_past_replayable() {
        use crate::protocol::ReplayMode;

        let settings = ServerSettings {
            history_depth: 2,
            history_min_retain: 1,
            ..external_clock_settings()
        };
        let (_dir, server, connection) = boot_with(settings);
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        write_status_txn(&server, 1, 200);

        // Way past the window on a quiet server: the floor keeps the
        // newest transaction replayable.
        assert_eq!(server.history().advance(10), 0);

        let mut session = LiveSession::new(connection).unwrap();
        let token = session
            .add_query(
                "*".into(),
                QueryOptions {
                    replay: ReplayMode::PastOnly,
                    ..Default::default()
                },
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        match next_event(&mut session, deadline) {
            Event::QueryReady { id, m, past: true } => {
                assert_eq!(id, token);
                assert_eq!(m.xid().get(), 1);
            }
            _ => panic!("expected the floored transaction to replay"),
        }
        match next_event(&mut session, deadline) {
            Event::PastComplete { oldest, .. } => assert!(oldest.is_some()),
            _ => panic!("expected PastComplete after the replay"),
        }
    }

    #[test]
    fn advanced_wheel_forgets_the_past() {
        use crate::protocol::ReplayMode;

        let settings = ServerSettings {
            history_depth: 2,
            // No floor: this test wants pure time-based expiry.
            history_min_retain: 0,
            ..external_clock_settings()
        };
        let (_dir, server, connection) = boot_with(settings);
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        write_status_txn(&server, 1, 200);

        // Fast-forward past the depth: the retained past is released.
        let released = server.history().advance(2);
        assert!(released > 0, "advance must release the retained entries");

        let mut session = LiveSession::new(connection).unwrap();
        session
            .add_query(
                "*".into(),
                QueryOptions {
                    replay: ReplayMode::PastOnly,
                    ..Default::default()
                },
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        match next_event(&mut session, deadline) {
            Event::PastComplete { oldest, .. } => {
                assert!(oldest.is_none(), "the evicted past is gone");
            }
            _ => panic!("expected an empty-past marker"),
        }
    }

    #[test]
    fn describe_query_returns_pretty_printed_form() {
        let (_dir, _server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();

        let pretty = session
            .describe_query("*".into(), QueryOptions::default())
            .unwrap();
        assert!(
            !pretty.is_empty(),
            "compiled query must pretty-print to a non-empty string"
        );

        // describe_query is read-only; the session has no registered
        // sources after the call.
        assert!(session.is_exhausted());
    }

    /// Pump the session until it delivers [`Event::Disconnected`],
    /// collecting the events it yields ahead of it. Panics if the
    /// deadline passes first.
    fn events_until_disconnected(
        session: &mut LiveSession,
        deadline: Instant,
    ) -> (Vec<Event>, DisconnectInfo) {
        let mut events = Vec::new();
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the disconnect"
            );
            match session.poll(Some(Duration::from_millis(200))).unwrap() {
                Some(Event::Disconnected { info, .. }) => return (events, info),
                Some(e) if !about_sources(&e) => events.push(e),
                _ => {}
            }
        }
    }

    fn assert_server_disconnect(info: &DisconnectInfo) {
        assert!(
            matches!(
                info.reason,
                crate::format::DisconnectReason::Shutdown | crate::format::DisconnectReason::NotSet
            ),
            "unexpected disconnect reason: {:?}",
            info.reason
        );
    }

    /// The session delivered [`Event::Disconnected`] for `info`: it is
    /// not exhausted, waiting for the next server; turned off
    /// reconnecting, it is, and `poll` has nothing, at once.
    fn assert_disconnected(session: &mut LiveSession, info: &DisconnectInfo) {
        assert!(
            !session.is_exhausted(),
            "a session reconnecting is not exhausted"
        );
        match session.poll(Some(Duration::ZERO)) {
            Ok(None | Some(Event::Waiting { .. })) => {}
            result => panic!(
                "expected the wait for a server, got {:?}",
                result.map(|event| event.is_some())
            ),
        }
        session.set_reconnect(false);
        assert_ended(session, info);
    }

    /// `session` does not reconnect after the disconnect `info`: it is
    /// exhausted, and `poll` has nothing, at once.
    fn assert_ended(session: &mut LiveSession, info: &DisconnectInfo) {
        assert!(session.is_exhausted(), "a session that does not reconnect");
        let delivered = session.connection().disconnect_info().expect("delivered");
        assert_eq!(delivered.reason, info.reason);
        let started = Instant::now();
        assert!(matches!(session.poll(None), Ok(None)));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "must not block once gone"
        );
    }

    /// A session holding only channel subscriptions has no query socket
    /// that can fail, so the control socket closing is its only way to
    /// learn that the server is gone. Before it was watched the session
    /// polled forever.
    #[test]
    fn channel_only_session_reports_disconnect_when_server_goes_away() {
        let (_dir, server, connection) = boot();
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        ch.register(server.channel_registry().clone(), "test-channel", None)
            .unwrap();

        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("test-channel"), PAST_THEN_LIVE)
            .unwrap();
        assert!(!session.is_exhausted());
        assert!(matches!(
            session.poll(Some(Duration::ZERO)).unwrap(),
            Some(Event::SourceAdded { .. })
        ));
        assert!(matches!(
            session.poll(Some(Duration::ZERO)).unwrap(),
            Some(Event::ChannelJoined { .. })
        ));

        // While the server is up an idle poll is just a timeout, and the
        // on-demand probe agrees that nothing has happened.
        assert!(
            session
                .poll(Some(Duration::from_millis(50)))
                .unwrap()
                .is_none(),
            "idle poll on a live server yields nothing"
        );
        assert!(session.connection_mut().check_disconnect().is_none());
        assert!(session.connection().disconnect_info().is_none());

        // The server-side channel handle points into the server's
        // mapping, so it must go before the server does.
        drop(ch);
        drop(server);

        let (events, info) =
            events_until_disconnected(&mut session, Instant::now() + Duration::from_secs(5));
        assert!(
            matches!(
                events.as_slice(),
                [Event::ChannelLeft {
                    reason: ChannelEndReason::Disconnected,
                    ..
                }]
            ),
            "the channel leaves ahead of the disconnect"
        );
        assert_server_disconnect(&info);
        assert!(
            session.connection().disconnect_info().is_some(),
            "the session's sample is cached on the connection"
        );
        assert_disconnected(&mut session, &info);
    }

    /// A dying server closes the query sockets and the control socket
    /// in no particular order. Either way the session delivers
    /// `Event::Disconnected` with no `QueryError` ahead of it, and is
    /// never exhausted.
    #[test]
    fn disconnect_is_reported_by_the_session_alone() {
        let (_dir, server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        let handle = session
            .connection_mut()
            .open_query("*", QueryOptions::default())
            .unwrap();
        session.register_query(handle).unwrap();

        drop(server);

        let deadline = Instant::now() + Duration::from_secs(5);
        let info = loop {
            assert!(!session.is_exhausted(), "exhausted while disconnecting");
            match session.poll(Some(Duration::from_millis(200))).unwrap() {
                None => assert!(Instant::now() < deadline, "no disconnect within 5s"),
                Some(Event::QueryError { error, .. }) => {
                    panic!("QueryError ahead of the disconnect: {error}")
                }
                Some(Event::Disconnected { info, .. }) => break info,
                Some(Event::SourceAdded { .. }) => {}
                Some(_) => panic!("an event ahead of the disconnect"),
            }
        };
        assert_server_disconnect(&info);
        assert_disconnected(&mut session, &info);
    }

    /// `connect` leaves the connector's attempt in place when `wait`
    /// breaks, and a later call continues it to a live session with the
    /// record types registered before the server started accepting.
    #[test]
    fn connect_continues_the_connectors_attempt() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        let mut connector = Connector::new(&path, "test-session");
        let session = Session::connect(&mut connector, None, |_| ControlFlow::Break(())).unwrap();
        assert!(session.is_none());
        assert_eq!(connector.state(), ConnectorState::Queued);

        register_status(&server);
        server.start_accepting();
        let session = Session::connect(&mut connector, Some(Duration::from_secs(5)), |_| {
            ControlFlow::Continue(())
        })
        .unwrap()
        .expect("connected");
        assert!(session.live().is_some());
        assert!(session.file().is_none());
        let schema = session.schema();
        assert!(
            schema
                .record_types()
                .iter()
                .any(|meta| meta.name() == "status")
        );
    }

    #[test]
    fn a_session_over_a_connection_is_live() {
        let (_dir, _server, connection) = boot();
        let connection_id = connection.connection_id();
        let mut session = Session::from_connection(connection).unwrap();
        assert!(session.file().is_none());
        assert_eq!(
            session.live().map(|live| live.connection().connection_id()),
            Some(connection_id)
        );
        assert!(session.live_mut().is_some());
    }

    #[test]
    fn schema_outlives_its_session() {
        let (_dir, server, connection) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        let session = LiveSession::new(connection).unwrap();
        let registry = session.schema();
        drop(session);

        registry.refresh();
        assert!(
            registry
                .record_types()
                .iter()
                .any(|meta| meta.name() == "status")
        );
    }

    /// Poll `session` until it has yielded a match and a channel record.
    fn until_matched_and_recorded(session: &mut Session) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut matched, mut recorded) = (false, false);
        while !(matched && recorded) {
            assert!(Instant::now() < deadline, "timed out waiting for events");
            match session.poll(Some(Duration::from_millis(200))).unwrap() {
                Some(Event::QueryReady { .. }) => matched = true,
                Some(Event::ChannelReady { .. }) => recorded = true,
                _ => {}
            }
        }
    }

    #[test]
    fn a_session_exports_what_poll_delivers() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let _ch = named_channel(&server, "events", b"first");
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "session-test")
            .unwrap();
        write_status_txn(&server, 7, 200);
        until_matched_and_recorded(&mut session);
        let stats = session.end_export().unwrap();
        assert_eq!((stats.txn_trees, stats.channel_records), (1, 1));

        let mut import = Session::import(&path).unwrap();
        let file = import.file().unwrap();
        assert_eq!(file.source_id(), "session-test");
        assert!(file.is_clean());
        assert_eq!(file.generation(), 1);
        import.add_query("status", QueryOptions::default()).unwrap();
        import
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        until_matched_and_recorded(&mut import);
    }

    /// Ending the export and starting another between polls puts each
    /// event in one file, and each file stands alone, with the channels
    /// held at its start.
    #[test]
    fn a_session_rotates_its_export() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut ch = named_channel(&server, "events", b"first");
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();

        let first = dir.path().join("first.bin");
        session
            .export(std::fs::File::create(&first).unwrap(), "rotating")
            .unwrap();
        write_status_txn(&server, 7, 200);
        until_matched_and_recorded(&mut session);
        let stats = session.end_export().unwrap();
        assert_eq!((stats.txn_trees, stats.channel_records), (1, 1));

        let second = dir.path().join("second.bin");
        session
            .export(std::fs::File::create(&second).unwrap(), "rotating")
            .unwrap();
        write_status_txn(&server, 8, 200);
        ch.write(RecordId::new(1).unwrap(), b"second").unwrap();
        until_matched_and_recorded(&mut session);
        let stats = session.end_export().unwrap();
        assert_eq!((stats.txn_trees, stats.channel_records), (1, 1));

        for (path, xid, payload) in [(&first, 7, b"first".as_slice()), (&second, 8, b"second")] {
            let mut import = Session::import(path).unwrap();
            assert!(import.file().unwrap().is_clean());
            import.add_query("status", QueryOptions::default()).unwrap();
            let id = import
                .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
                .unwrap();
            assert_eq!(
                import.channel_info(id).len(),
                1,
                "the file declares the channel"
            );
            let (mut xids, mut records) = (Vec::new(), Vec::new());
            while !import.is_exhausted() {
                match import.poll(None).unwrap() {
                    Some(Event::QueryReady { m, .. }) => xids.push(m.xid().get()),
                    Some(Event::ChannelReady { record, .. }) => {
                        records.push(record.data().to_vec())
                    }
                    Some(event) if about_sources(&event) => {}
                    Some(_) => panic!("unexpected event in {}", path.display()),
                    None => {}
                }
            }
            assert_eq!((xids, records), (vec![xid], vec![payload.to_vec()]));
        }
    }

    /// What `event` is, with its times in milliseconds, for comparing a
    /// live session's stream with an import's.
    fn describe(event: &Event) -> String {
        let ms = |time: &SystemTime| {
            time.duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        };
        match event {
            Event::QueryReady { m, .. } => format!("match {}", m.xid().get()),
            Event::ChannelReady { record, .. } => {
                format!("record {}", String::from_utf8_lossy(record.data()))
            }
            Event::ChannelJoined { name, time, .. } => format!("joined {name} {}", ms(time)),
            Event::ChannelLeft {
                name, reason, time, ..
            } => format!("left {name} {reason} {}", ms(time)),
            Event::Disconnected { info, time } => format!("disconnected {info} {}", ms(time)),
            Event::Reconnected {
                server,
                server_info,
                time,
                ..
            } => format!("reconnected {} {server_info:?} {}", server.get(), ms(time)),
            Event::Waiting { state, time } => format!("waiting {state} {}", ms(time)),
            _ => "other".into(),
        }
    }

    /// Poll `session` into `seen`, but the events [`about_sources`],
    /// until it has seen an event starting with each of `lines`.
    fn record_until(session: &mut Session, seen: &mut Vec<String>, lines: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lines
            .iter()
            .all(|line| seen.iter().any(|s| s.starts_with(line)))
        {
            assert!(
                Instant::now() < deadline,
                "waited for {lines:?}, saw {seen:?}"
            );
            match session.poll(Some(Duration::from_millis(200))).unwrap() {
                Some(event) if !about_sources(&event) => seen.push(describe(&event)),
                _ => {}
            }
        }
    }

    /// What an import of an export delivers of `live`, the lines
    /// [`describe`] made of a live session's events: all but the channels
    /// joining and leaving a subscription, which a file does not record.
    fn as_imported(mut live: Vec<String>) -> Vec<String> {
        live.retain(|line| !line.starts_with("joined ") && !line.starts_with("left "));
        live
    }

    /// Everything but the events [`about_sources`] an import of `path`
    /// delivers, subscribed to `events` and querying `status`,
    /// reconnecting through the file at each disconnect; whether the file
    /// ends connected.
    fn import_all(path: &std::path::Path) -> (Vec<String>, bool) {
        let mut import = Session::import(path).unwrap();
        import.add_query("status", QueryOptions::default()).unwrap();
        import
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let mut seen = Vec::new();
        let mut connected = true;
        while !import.is_exhausted() {
            match import.poll(None).unwrap() {
                Some(event) if !about_sources(&event) => {
                    match event {
                        Event::Disconnected { .. } => connected = false,
                        Event::Reconnected { .. } => connected = true,
                        _ => {}
                    }
                    seen.push(describe(&event));
                }
                _ => {}
            }
        }
        (seen, connected)
    }

    /// Poll `session` until it delivers the disconnect, into `seen`.
    fn record_the_disconnect(session: &mut Session, seen: &mut Vec<String>) {
        record_until(session, seen, &["disconnected"]);
    }

    /// An export spans a reconnect, and an import of it delivers what the
    /// live session did, with the disconnect and the reconnect at their
    /// times, each server's records read against its own schema.
    #[test]
    fn an_export_spans_a_reconnect() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let old_status = server.record_id("status");
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "spanning")
            .unwrap();

        let mut live = Vec::new();
        let ch = named_channel(&server, "events", b"first");
        write_status_txn(&server, 1, 200);
        record_until(&mut session, &mut live, &["match 1", "record first"]);
        // As a crash would: the writer never closes the channel.
        std::mem::forget(ch);
        drop(server);
        record_the_disconnect(&mut session, &mut live);

        // The new server numbers its record types differently.
        let new_server = restart(&dir);
        new_server
            .record_registry()
            .register(RecordSpec::new("other").format("%u16:x"))
            .unwrap();
        register_status(&new_server);
        assert_ne!(new_server.record_id("status"), old_status);
        let _ch = named_channel(&new_server, "events", b"second");
        write_status_txn(&new_server, 2, 200);
        record_until(
            &mut session,
            &mut live,
            &["reconnected", "match 2", "record second"],
        );
        session.end_export().unwrap();

        assert_eq!(import_all(&path), (as_imported(live), true));
    }

    /// The `server_info` of the next `Reconnected` `session` delivers.
    fn next_reconnected(session: &mut Session) -> Rc<ServerInfo> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "no reconnect");
            if let Some(Event::Reconnected { server_info, .. }) =
                session.poll(Some(Duration::from_millis(200))).unwrap()
            {
                return server_info;
            }
        }
    }

    /// What each server said in its greeting reaches the session and its
    /// `Reconnected`, and goes through an export and a re-export: each
    /// import gives each part's as the live session did.
    #[test]
    fn each_servers_greeting_goes_through_an_export_and_a_reexport() {
        let (dir, server, connection) = boot_with(ServerSettings {
            name: "first".into(),
            info: Some("one".into()),
            ..ServerSettings::default()
        });
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "greeting")
            .unwrap();
        let first = session.server_info();
        assert_eq!(
            (first.name.as_str(), first.info.as_deref()),
            ("first", Some("one"))
        );

        drop(server);
        record_the_disconnect(&mut session, &mut Vec::new());
        let new_server = restart_with(
            &dir,
            ServerSettings {
                name: "second".into(),
                ..ServerSettings::default()
            },
        );
        register_status(&new_server);
        let second = next_reconnected(&mut session);
        assert_eq!(
            (second.name.as_str(), second.info.as_deref()),
            ("second", None)
        );
        assert_eq!(session.server_info(), second);
        session.end_export().unwrap();

        let reexported = dir.path().join("reexport.bin");
        for (path, reexport) in [(&path, Some(&reexported)), (&reexported, None)] {
            let mut import = Session::import(path).unwrap();
            import.add_query("status", QueryOptions::default()).unwrap();
            if let Some(reexport) = reexport {
                import
                    .export(std::fs::File::create(reexport).unwrap(), "again")
                    .unwrap();
            }
            assert_eq!(import.server_info(), first, "{}", path.display());
            assert_eq!(next_reconnected(&mut import), second);
            assert_eq!(import.server_info(), second);
            while !import.is_exhausted() {
                import.poll(None).unwrap();
            }
            if reexport.is_some() {
                import.end_export().unwrap();
            }
        }
    }

    /// Poll `session` until it fails, which it must before it delivers a
    /// `Reconnected` or comes to an end.
    fn poll_until_refused(session: &mut Session) -> ClientError {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "no refusal");
            match session.poll(Some(Duration::from_millis(200))) {
                Ok(Some(Event::Reconnected { .. })) => panic!("reconnected to the wrong server"),
                Ok(_) => assert!(!session.is_exhausted(), "ended without a refusal"),
                Err(error) => return error,
            }
        }
    }

    /// A live session expecting a server name refuses a server of another
    /// name at once, and ends at a reconnect to one: `poll` fails with
    /// `WrongServer`, no `Reconnected` comes, and the session is
    /// exhausted.
    #[test]
    fn a_session_expecting_a_name_ends_at_a_server_of_another() {
        let (dir, server, connection) = boot_with(ServerSettings {
            name: "first".into(),
            ..ServerSettings::default()
        });
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let error = session.expect_server_name("other").unwrap_err();
        assert!(
            matches!(&error, ClientError::WrongServer { name, expected }
                if name == "first" && expected == "other"),
            "{error}"
        );
        session.expect_server_name("first").unwrap();

        drop(server);
        record_the_disconnect(&mut session, &mut Vec::new());
        let _new_server = restart_with(
            &dir,
            ServerSettings {
                name: "second".into(),
                ..ServerSettings::default()
            },
        );
        let error = poll_until_refused(&mut session);
        assert!(
            matches!(&error, ClientError::WrongServer { name, expected }
                if name == "second" && expected == "first"),
            "{error}"
        );
        assert!(session.is_exhausted());
        assert!(matches!(session.poll(None), Ok(None)));
    }

    /// An import expecting its first part's server name ends at a part of
    /// another name as a live session does; one refused at once expects
    /// nothing and reads on into that part.
    #[test]
    fn an_import_expecting_a_name_ends_at_a_part_of_another() {
        let (dir, server, connection) = boot_with(ServerSettings {
            name: "first".into(),
            ..ServerSettings::default()
        });
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "two names")
            .unwrap();
        drop(server);
        record_the_disconnect(&mut session, &mut Vec::new());
        let new_server = restart_with(
            &dir,
            ServerSettings {
                name: "second".into(),
                ..ServerSettings::default()
            },
        );
        register_status(&new_server);
        next_reconnected(&mut session);
        session.end_export().unwrap();

        let mut import = Session::import(&path).unwrap();
        import.add_query("status", QueryOptions::default()).unwrap();
        assert!(matches!(
            import.expect_server_name("second"),
            Err(ClientError::WrongServer { .. })
        ));
        assert_eq!(next_reconnected(&mut import).name, "second");

        let mut import = Session::import(&path).unwrap();
        import.add_query("status", QueryOptions::default()).unwrap();
        import.expect_server_name("first").unwrap();
        let error = poll_until_refused(&mut import);
        assert!(
            matches!(&error, ClientError::WrongServer { name, expected }
                if name == "second" && expected == "first"),
            "{error}"
        );
        assert!(import.is_exhausted());
        assert!(matches!(import.poll(None), Ok(None)));
    }

    /// A channel the next server has under the same name and xid keeps
    /// its declaration in the file, and an import reads its records in
    /// both parts.
    #[test]
    fn a_channel_keeps_its_declaration_across_a_reconnect() {
        let xid = Xid::new(4242).unwrap();
        let channel = |server: &Server, payload: &[u8]| {
            let mut ch = Channel::new(xid, server.store().clone(), None).unwrap();
            ch.write(RecordId::new(1).unwrap(), payload).unwrap();
            ch.register(server.channel_registry().clone(), "view", None)
                .unwrap();
            ch
        };
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let ch = channel(&server, b"first");
        let live = session.live_mut().unwrap();
        let snapshot = live.connection_mut().subscribe(&pattern("view")).unwrap();
        live.register_channel_view(snapshot.channels.into_iter().next().unwrap().handle)
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "view")
            .unwrap();
        record_until(&mut session, &mut Vec::new(), &["record first"]);
        // As a crash would: the writer never closes the channel.
        std::mem::forget(ch);
        drop(server);
        record_the_disconnect(&mut session, &mut Vec::new());
        let new_server = restart(&dir);
        register_status(&new_server);
        let _ch = channel(&new_server, b"second");
        record_until(&mut session, &mut Vec::new(), &["reconnected"]);
        session
            .subscribe_channel(&pattern("view"), PAST_THEN_LIVE)
            .unwrap();
        record_until(&mut session, &mut Vec::new(), &["record second"]);
        session.end_export().unwrap();

        let mut import = Session::import(&path).unwrap();
        import.add_query("status", QueryOptions::default()).unwrap();
        import
            .subscribe_channel(&pattern("view"), PAST_THEN_LIVE)
            .unwrap();
        let mut seen = Vec::new();
        while !import.is_exhausted() {
            match import.poll(None).unwrap() {
                Some(Event::ChannelJoined { name, .. }) => seen.push(format!("joined {name}")),
                Some(Event::ChannelReady { record, .. }) => {
                    seen.push(format!("record {}", String::from_utf8_lossy(record.data())));
                }
                _ => {}
            }
        }
        assert_eq!(seen, ["record first", "record second"]);
    }

    /// An import delivers a transaction's matches in the order of the
    /// queries' ids.
    #[test]
    fn an_import_delivers_a_transactions_matches_in_query_order() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "order")
            .unwrap();
        write_status_txn(&server, 1, 200);
        record_until(&mut session, &mut Vec::new(), &["match 1"]);
        session.end_export().unwrap();

        let mut import = Session::import(&path).unwrap();
        let ids: Vec<QueryId> = (0..4)
            .map(|_| import.add_query("status", QueryOptions::default()).unwrap())
            .collect();
        let mut matched = Vec::new();
        while !import.is_exhausted() {
            if let Some(Event::QueryReady { id, .. }) = import.poll(None).unwrap() {
                matched.push(id);
            }
        }
        assert_eq!(matched, ids);
    }

    /// The connector's states while the session waits for the next server
    /// are in the file, between the parts, and an import delivers them as
    /// the live session did.
    #[test]
    fn an_export_records_the_waiting() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "waiting")
            .unwrap();
        let mut live = Vec::new();
        drop(server);
        record_the_disconnect(&mut session, &mut live);
        record_until(&mut session, &mut live, &["waiting"]);
        let new_server = restart(&dir);
        register_status(&new_server);
        record_until(&mut session, &mut live, &["reconnected"]);
        session.end_export().unwrap();

        assert!(live.iter().any(|line| line.starts_with("waiting")));
        assert_eq!(import_all(&path), (as_imported(live), true));
    }

    /// Export a session querying `status` and subscribed to `events`
    /// across a reconnect to a server with no `status`, into a file in
    /// `dir`.
    fn export_across_a_reconnect_losing_status(
        dir: &tempfile::TempDir,
        server: Server,
        connection: Connection,
    ) -> std::path::PathBuf {
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "losing")
            .unwrap();
        drop(server);
        record_the_disconnect(&mut session, &mut Vec::new());
        let _new_server = restart(dir);
        record_until(&mut session, &mut Vec::new(), &["reconnected"]);
        session.end_export().unwrap();
        path
    }

    /// An import reconnects as the live session did: a query the next
    /// part's schema does not compile ends right after the reconnect.
    #[test]
    fn a_query_the_next_part_does_not_compile_ends_on_an_import() {
        let (dir, server, connection) = boot();
        let path = export_across_a_reconnect_losing_status(&dir, server, connection);

        let mut import = Session::import(&path).unwrap();
        let query = import.add_query("status", QueryOptions::default()).unwrap();
        let mut seen = Vec::new();
        while !import.is_exhausted() {
            match import.poll(None).unwrap() {
                Some(Event::Reconnected { .. }) => seen.push("reconnected".to_string()),
                Some(Event::QueryError {
                    id,
                    error: ClientError::Compile(_),
                }) => seen.push(format!("compile error {}", id.id())),
                Some(Event::SourceEnded { source, .. }) => {
                    seen.push(format!("ended {}", source.id()))
                }
                _ => {}
            }
        }
        let id = query.id();
        assert_eq!(
            seen,
            [
                "reconnected".to_string(),
                format!("compile error {id}"),
                format!("ended {id}")
            ]
        );
    }

    /// An import is exhausted once its last source's end is delivered, as
    /// a live session is, though its file reads on.
    #[test]
    fn an_import_whose_last_source_ended_is_exhausted() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "sourceless")
            .unwrap();
        write_status_txn(&server, 1, 200);
        write_status_txn(&server, 2, 200);
        record_until(&mut session, &mut Vec::new(), &["match 1", "match 2"]);
        session.end_export().unwrap();

        let mut import = Session::import(&path).unwrap();
        let query = import.add_query("status", QueryOptions::default()).unwrap();
        while !matches!(import.poll(None).unwrap(), Some(Event::QueryReady { .. })) {}
        assert!(import.unregister_query(query));
        loop {
            assert!(!import.is_exhausted(), "exhausted ahead of the end");
            if let Some(Event::SourceEnded { .. }) = import.poll(None).unwrap() {
                break;
            }
        }
        assert!(import.is_exhausted());
    }

    /// An import with reconnecting off stops at the file's first
    /// disconnect, as a live session does.
    #[test]
    fn an_import_with_reconnecting_off_stops_at_the_disconnect() {
        let (dir, server, connection) = boot();
        let path = export_across_a_reconnect_losing_status(&dir, server, connection);

        let mut import = Session::import(&path).unwrap();
        import.add_query("*", QueryOptions::default()).unwrap();
        import.set_reconnect(false);
        let mut last = None;
        while !import.is_exhausted() {
            if let Some(event) = import.poll(None).unwrap()
                && !about_sources(&event)
            {
                last = Some(describe(&event));
            }
        }
        assert!(last.unwrap().starts_with("disconnected"));
        assert!(matches!(import.poll(None), Ok(None)));
    }

    /// Poll `session` until it idles.
    fn poll_until_quiet(session: &mut Session) {
        while session
            .poll(Some(Duration::from_millis(50)))
            .unwrap()
            .is_some()
        {}
    }

    /// The capture notes an import of `path` delivers, as their notices
    /// read without their time, reconnecting through the file at each
    /// disconnect.
    fn capture_notes(path: &std::path::Path) -> Vec<String> {
        let mut import = Session::import(path).unwrap();
        // Something to carry over a reconnect.
        import.add_query("*", QueryOptions::default()).unwrap();
        let mut notes = Vec::new();
        while !import.is_exhausted() {
            match import.poll(None) {
                Ok(Some(Event::CaptureNote {
                    generation, note, ..
                })) => notes.push(match note {
                    CaptureNote::SourceAdded(source) => {
                        format!("{generation}: source={} added: {source}", source.id)
                    }
                    CaptureNote::SourceEnded(source) => {
                        format!("{generation}: source={} ended: {source}", source.id)
                    }
                    CaptureNote::Dropped { query, count } => {
                        format!("{generation}: source={} dropped {count}", query.id)
                    }
                }),
                Ok(_) => {}
                Err(error) => panic!("{error}"),
            }
        }
        notes
    }

    /// A session tells its sources joining it ahead of anything naming
    /// them, and leaving it last.
    #[test]
    fn a_session_tells_its_sources_joining_and_leaving() {
        let (_dir, server, connection) = boot();
        register_status(&server);
        let _ch = named_channel(&server, "events", b"first");
        let mut session = Session::from_connection(connection).unwrap();
        let query = session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let subscription = session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let lines = |session: &mut Session| {
            let mut seen = Vec::new();
            while let Some(event) = session.poll(Some(Duration::from_millis(50))).unwrap() {
                seen.push(match event {
                    Event::SourceAdded { source, .. } => {
                        format!("#{} added: {source}", source.id())
                    }
                    Event::SourceEnded { source, .. } => {
                        format!("#{} ended: {source}", source.id())
                    }
                    Event::ChannelJoined { .. } => "joined".into(),
                    Event::ChannelReady { .. } => "record".into(),
                    _ => "other".into(),
                });
            }
            seen
        };
        assert_eq!(
            lines(&mut session),
            [
                r#"#1 added: query "status""#,
                r#"#2 added: subscription "events""#,
                "joined",
                "record",
            ]
        );
        assert!(session.unregister_query(query));
        assert!(session.unregister_channel(subscription));
        assert!(!session.is_exhausted());
        assert_eq!(
            lines(&mut session),
            [
                r#"#1 ended: query "status""#,
                r#"#2 ended: subscription "events""#,
            ]
        );
        assert!(session.is_exhausted());
    }

    /// Unregistering a query stops the batch being drained for it, so
    /// its end is the last event naming it.
    #[test]
    fn unregistering_a_query_stops_its_batch() {
        let (_dir, server, connection) = boot_with(external_clock_settings());
        register_status(&server);
        for xid in 1..=3 {
            write_status_txn(&server, xid, 200);
        }
        let mut session = LiveSession::new(connection).unwrap();
        let id = session
            .add_query("*".into(), past_options(ReplayMode::PastThenLive, None))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        assert!(matches!(
            next_event(&mut session, deadline),
            Event::QueryReady { .. }
        ));
        assert!(session.unregister_query(id).is_some());
        let mut rest = Vec::new();
        while let Some(event) = session.poll(Some(Duration::from_millis(50))).unwrap() {
            rest.push(event);
        }
        assert!(
            matches!(rest.as_slice(), [Event::SourceEnded { source, .. }] if source.id() == id.id())
        );
    }

    /// An import's query unregistered with a match of the same frame
    /// still queued delivers nothing more but its end.
    #[test]
    fn an_imports_unregistered_query_delivers_nothing_more() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "two")
            .unwrap();
        write_status_txn(&server, 1, 200);
        record_until(&mut session, &mut Vec::new(), &["match 1"]);
        session.end_export().unwrap();

        let mut import = Session::import(&path).unwrap();
        let a = import.add_query("*", QueryOptions::default()).unwrap();
        let b = import.add_query("*", QueryOptions::default()).unwrap();
        let first = loop {
            if let Some(Event::QueryReady { id, .. }) = import.poll(None).unwrap() {
                break id;
            }
        };
        let other = if first == a { b } else { a };
        assert!(import.unregister_query(other));
        let mut rest = Vec::new();
        while !import.is_exhausted() {
            match import.poll(None).unwrap() {
                Some(Event::QueryReady { id, .. }) => rest.push(format!("match {}", id.id())),
                Some(Event::SourceEnded { source, .. }) => {
                    rest.push(format!("ended {}", source.id()))
                }
                _ => {}
            }
        }
        assert_eq!(rest, [format!("ended {}", other.id())]);
    }

    /// The calls that need the server fail once the session delivered
    /// its disconnect, live and on an import.
    #[test]
    fn calls_that_need_the_server_fail_while_disconnected() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "disconnected")
            .unwrap();
        drop(server);
        record_the_disconnect(&mut session, &mut Vec::new());
        session.end_export().unwrap();

        let mut import = Session::import(&path).unwrap();
        import.add_query("*", QueryOptions::default()).unwrap();
        while !import.is_exhausted() {
            import.poll(None).unwrap();
        }
        for session in [&mut session, &mut import] {
            assert!(matches!(
                session.add_query("status", QueryOptions::default()),
                Err(ClientError::Disconnected(_))
            ));
            assert!(matches!(
                session.subscribe_channel(&pattern("events"), PAST_THEN_LIVE),
                Err(ClientError::Disconnected(_))
            ));
            assert!(matches!(
                session.describe_query("status", QueryOptions::default()),
                Err(ClientError::Disconnected(_))
            ));
            assert!(matches!(
                session.list_channels(),
                Err(ClientError::Disconnected(_))
            ));
        }
    }

    /// Registering a query or channel view handle opened before the
    /// disconnect, or opening a channel view, fails once the session
    /// delivered it.
    #[test]
    fn registering_a_source_fails_while_disconnected() {
        let (_dir, server, connection) = boot();
        let node = Channel::new(Xid::new(200).unwrap(), server.store().clone(), None).unwrap();
        let (idx, xid) = (node.head().idx(), node.xid());
        let mut session = LiveSession::new(connection).unwrap();
        let query = session
            .connection_mut()
            .open_query("*", QueryOptions::default())
            .unwrap();
        let view = session
            .connection_mut()
            .open_channel_view(node.head().idx(), node.xid())
            .unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        std::mem::forget(node);
        drop(server);
        until_server_stopped(&mut session);
        assert!(matches!(
            session.register_query(query),
            Err(ClientError::Disconnected(_))
        ));
        assert!(matches!(
            session.register_channel_view(view),
            Err(ClientError::Disconnected(_))
        ));
        assert!(matches!(
            session.add_channel_view(idx, xid),
            Err(ClientError::Disconnected(_))
        ));
    }

    /// After a reconnect, registering a query or channel view handle
    /// opened on the earlier server fails, and one opened on the new
    /// server registers.
    #[test]
    fn registering_a_handle_from_an_earlier_server_fails() {
        let (dir, server, connection) = boot();
        let node = Channel::new(Xid::new(200).unwrap(), server.store().clone(), None).unwrap();
        let mut session = LiveSession::new(connection).unwrap();
        let query = session
            .connection_mut()
            .open_query("*", QueryOptions::default())
            .unwrap();
        let view = session
            .connection_mut()
            .open_channel_view(node.head().idx(), node.xid())
            .unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        std::mem::forget(node);
        drop(server);
        until_server_stopped(&mut session);
        let _new_server = restart(&dir);
        assert_reconnected(&mut session);
        assert!(matches!(
            session.register_query(query),
            Err(ClientError::InvalidState(_))
        ));
        assert!(matches!(
            session.register_channel_view(view),
            Err(ClientError::InvalidState(_))
        ));
        let query = session
            .connection_mut()
            .open_query("*", QueryOptions::default())
            .unwrap();
        session.register_query(query).unwrap();
    }

    /// An export records a named channel view as a source of the
    /// capture, and leaves out a view opened at a node, as it does that
    /// view's records.
    #[test]
    fn an_export_records_a_named_view_as_a_source() {
        let (dir, server, connection) = boot();
        let _named = named_channel(&server, "events", b"first");
        let node = Channel::new(Xid::new(200).unwrap(), server.store().clone(), None).unwrap();
        let mut session = Session::from_connection(connection).unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "views")
            .unwrap();
        let live = session.live_mut().unwrap();
        let snapshot = live.connection_mut().subscribe(&pattern("events")).unwrap();
        let handle = snapshot.channels.into_iter().next().unwrap().handle;
        live.register_channel_view(handle).unwrap();
        live.add_channel_view(node.head().idx(), node.xid())
            .unwrap();
        poll_until_quiet(&mut session);
        session.end_export().unwrap();

        assert_eq!(
            capture_notes(&path),
            [r#"1: source=1 added: view "events""#]
        );
    }

    /// An export starts with the sources open in what the session
    /// delivered, then records each one added and each one ended as the
    /// session delivers it.
    #[test]
    fn an_import_tells_what_captured_the_file() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        let first = session
            .add_query("status", QueryOptions::default())
            .unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        poll_until_quiet(&mut session);
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "capture")
            .unwrap();
        let context = QueryOptions {
            with_context: true,
            ..Default::default()
        };
        let third = session.add_query("status", context).unwrap();
        assert!(session.unregister_query(first));
        poll_until_quiet(&mut session);
        // Not delivered, so not in the file.
        assert!(session.unregister_query(third));
        session.end_export().unwrap();

        assert_eq!(
            Session::import(&path).unwrap().file().unwrap().generation(),
            1
        );
        assert_eq!(
            capture_notes(&path),
            [
                r#"1: source=1 added: query "status""#,
                r#"1: source=2 added: subscription "events""#,
                r#"1: source=3 added: query "status" (context)"#,
                r#"1: source=1 ended: query "status""#,
            ]
        );
    }

    /// A past-only query that completes ends in the file.
    #[test]
    fn a_completed_past_only_query_ends_in_the_file() {
        let (dir, server, connection) = boot();
        register_status(&server);
        write_status_txn(&server, 1, 200);
        let mut session = Session::from_connection(connection).unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "past-only")
            .unwrap();
        session
            .add_query("status", past_options(ReplayMode::PastOnly, None))
            .unwrap();
        while !session.is_exhausted() {
            session.poll(Some(Duration::from_millis(50))).unwrap();
        }
        session.end_export().unwrap();

        assert_eq!(
            capture_notes(&path),
            [
                r#"1: source=1 added: query "status""#,
                r#"1: source=1 ended: query "status""#,
            ]
        );
    }

    /// A retired past-only subscription ends after its channels' leaves
    /// in the session, and the file records its end, with no leaves.
    #[test]
    fn a_retired_subscription_ends_after_its_leaves() {
        let (dir, server, connection) = boot();
        let _a = named_channel(&server, "events(a)", b"a");
        let _b = named_channel(&server, "events(b)", b"b");
        let mut session = Session::from_connection(connection).unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "past-only")
            .unwrap();
        session
            .subscribe_channel(&pattern("events"), replay(ReplayMode::PastOnly))
            .unwrap();
        let mut live = Vec::new();
        while !session.is_exhausted() {
            match session.poll(Some(Duration::from_millis(50))).unwrap() {
                Some(Event::ChannelLeft { .. }) => live.push("left".to_string()),
                Some(Event::SourceEnded { source, .. }) => live.push(format!("ended {source}")),
                _ => {}
            }
        }
        session.end_export().unwrap();
        let ended = r#"ended subscription "events""#;
        assert_eq!(live, ["left", "left", ended]);

        let mut import = Session::import(&path).unwrap();
        import
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let mut seen = Vec::new();
        while !import.is_exhausted() {
            match import.poll(None).unwrap() {
                Some(Event::ChannelLeft { .. }) => seen.push("left".to_string()),
                Some(Event::CaptureNote {
                    note: CaptureNote::SourceEnded(source),
                    ..
                }) => seen.push(format!("ended {source}")),
                _ => {}
            }
        }
        assert_eq!(seen, [ended]);
    }

    /// A source unregistered while disconnected ends at once, after the
    /// disconnect, in the session and between the parts of the file.
    #[test]
    fn a_source_unregistered_while_disconnected_ends_at_once() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let second = session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "between")
            .unwrap();
        drop(server);
        record_the_disconnect(&mut session, &mut Vec::new());
        let before = SystemTime::now();
        assert!(session.unregister_query(second));
        match session.poll(Some(Duration::ZERO)).unwrap() {
            Some(Event::SourceEnded { source, time }) => {
                assert_eq!(source.id(), second.id());
                assert!(before <= time && time <= SystemTime::now());
            }
            _ => panic!("expected the end at once"),
        }
        let new_server = restart(&dir);
        register_status(&new_server);
        record_until(&mut session, &mut Vec::new(), &["reconnected"]);
        session.end_export().unwrap();
        assert_eq!(
            parts_and_ends(&path),
            ["disconnected", "ended #2", "reconnected"]
        );
    }

    /// What an import of `path` delivers of the parts and of the earlier
    /// capture's sources ending.
    fn parts_and_ends(path: &Path) -> Vec<String> {
        let mut import = Session::import(path).unwrap();
        import.add_query("*", QueryOptions::default()).unwrap();
        let mut seen = Vec::new();
        while !import.is_exhausted() {
            match import.poll(None) {
                Ok(Some(Event::CaptureNote {
                    note: CaptureNote::SourceEnded(source),
                    ..
                })) => seen.push(format!("ended #{}", source.id)),
                Ok(Some(Event::Disconnected { .. })) => seen.push("disconnected".to_string()),
                Ok(Some(Event::Reconnected { .. })) => seen.push("reconnected".to_string()),
                Ok(_) => {}
                Err(error) => panic!("{error}"),
            }
        }
        seen
    }

    /// An export started once the session delivered the disconnect starts
    /// between the parts, with a source's end still to deliver too.
    #[test]
    fn an_export_started_after_the_disconnect_starts_between_the_parts() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let second = session
            .add_query("status", QueryOptions::default())
            .unwrap();
        drop(server);
        record_the_disconnect(&mut session, &mut Vec::new());
        assert!(session.unregister_query(second));
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "late")
            .unwrap();
        let new_server = restart(&dir);
        register_status(&new_server);
        record_until(&mut session, &mut Vec::new(), &["reconnected"]);
        session.end_export().unwrap();
        assert_eq!(
            parts_and_ends(&path),
            ["disconnected", "ended #2", "reconnected"]
        );
    }

    /// `disconnect_info` gives the disconnect from when `poll` delivered it
    /// until the reconnect, live and on an import.
    #[test]
    fn the_disconnect_is_known_until_the_reconnect() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "known")
            .unwrap();
        assert!(session.disconnect_info().is_none());
        drop(server);
        record_the_disconnect(&mut session, &mut Vec::new());
        assert!(
            session
                .disconnect_info()
                .is_some_and(DisconnectInfo::server_stopped)
        );
        let new_server = restart(&dir);
        register_status(&new_server);
        record_until(&mut session, &mut Vec::new(), &["reconnected"]);
        assert!(session.disconnect_info().is_none());
        session.end_export().unwrap();

        let mut import = Session::import(&path).unwrap();
        import.add_query("*", QueryOptions::default()).unwrap();
        assert!(import.disconnect_info().is_none());
        let mut known = Vec::new();
        while !import.is_exhausted() {
            if let Some(Event::Disconnected { .. } | Event::Reconnected { .. }) =
                import.poll(None).unwrap()
            {
                known.push(import.disconnect_info().is_some());
            }
        }
        assert_eq!(known, [true, false]);
    }

    /// A source unregistered after the last disconnect ends there, in the
    /// session and in the file.
    #[test]
    fn a_source_unregistered_after_the_last_disconnect_ends() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        let query = session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "after")
            .unwrap();
        drop(server);
        record_the_disconnect(&mut session, &mut Vec::new());
        assert!(session.unregister_query(query));
        assert!(!session.is_exhausted(), "its end is still to be delivered");
        assert!(matches!(
            session.poll(Some(Duration::ZERO)).unwrap(),
            Some(Event::SourceEnded { .. })
        ));
        assert!(session.is_exhausted(), "nothing left to carry over");
        assert!(matches!(session.poll(Some(Duration::ZERO)), Ok(None)));
        session.end_export().unwrap();

        assert_eq!(
            capture_notes(&path),
            [
                r#"1: source=1 added: query "status""#,
                r#"1: source=1 ended: query "status""#
            ]
        );
    }

    /// The file records a drop against its query, and an import tells it
    /// as a note, which an export of the import carries with its
    /// generation.
    #[test]
    fn a_drop_is_in_the_file() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", past_options(ReplayMode::Live, Some(1)))
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "drops")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let next = |session: &mut Session| loop {
            assert!(Instant::now() < deadline, "timed out waiting for an event");
            match session.poll(Some(Duration::from_millis(200))).unwrap() {
                Some(event) if !about_sources(&event) => break event,
                _ => {}
            }
        };
        // As a_drop_follows_the_batch_that_reported_it: two batches held
        // unacked, 3 fills the buffer, and 4 and 5 are dropped.
        let mut held = Vec::new();
        for xid in 1..=2 {
            write_status_txn(&server, xid, 200);
            held.push(next(&mut session));
        }
        for xid in 3..=5 {
            write_status_txn(&server, xid, 200);
        }
        drop(held);
        assert!(matches!(next(&mut session), Event::QueryReady { .. }));
        assert!(matches!(
            next(&mut session),
            Event::Dropped { count: 2, .. }
        ));
        session.end_export().unwrap();

        let added = r#"1: source=1 added: query "status""#;
        let dropped = "1: source=1 dropped 2";
        assert_eq!(capture_notes(&path), [added, dropped]);

        let mut import = Session::import(&path).unwrap();
        import.add_query("*", QueryOptions::default()).unwrap();
        let again = dir.path().join("again.bin");
        import
            .export(std::fs::File::create(&again).unwrap(), "again")
            .unwrap();
        while !import.is_exhausted() {
            import.poll(None).unwrap();
        }
        import.end_export().unwrap();
        assert_eq!(
            capture_notes(&again),
            [r#"2: source=1 added: query "*""#, added, dropped]
        );
    }

    /// Exporting an import makes the next generation: the file records
    /// the importing session's sources as it, and the earlier capture's
    /// as they were, open at the start or delivered after it.
    #[test]
    fn exporting_an_import_carries_the_earlier_capture() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let first = dir.path().join("first.bin");
        session
            .export(std::fs::File::create(&first).unwrap(), "first")
            .unwrap();
        poll_until_quiet(&mut session);
        session.end_export().unwrap();

        let reexport = |name: &str, after_first_note: bool| {
            let mut import = Session::import(&first).unwrap();
            if after_first_note {
                assert!(matches!(
                    import.poll(None).unwrap(),
                    Some(Event::CaptureNote { generation: 1, .. })
                ));
            }
            import
                .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
                .unwrap();
            let path = dir.path().join(name);
            import
                .export(std::fs::File::create(&path).unwrap(), name)
                .unwrap();
            while !import.is_exhausted() {
                import.poll(None).unwrap();
            }
            import.end_export().unwrap();
            assert_eq!(
                Session::import(&path).unwrap().file().unwrap().generation(),
                2
            );
            capture_notes(&path)
        };
        let earlier = r#"1: source=1 added: query "status""#;
        let own = r#"2: source=1 added: subscription "events""#;
        assert_eq!(reexport("open.bin", true), [earlier, own]);
        assert_eq!(reexport("delivered.bin", false), [own, earlier]);
    }

    /// A file whose live run stopped after a disconnect ends with it: the
    /// import's reconnect finds no next server.
    #[test]
    fn an_import_ends_with_the_recorded_disconnect() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "ending")
            .unwrap();
        write_status_txn(&server, 1, 200);
        let mut live = Vec::new();
        record_until(&mut session, &mut live, &["match 1"]);
        drop(server);
        record_the_disconnect(&mut session, &mut live);
        session.end_export().unwrap();

        assert_eq!(import_all(&path), (as_imported(live), false));
    }

    /// An export started while disconnected opens with the disconnect, at
    /// its time, so the import reconnects as the live session did.
    #[test]
    fn an_export_started_while_disconnected_opens_with_it() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        drop(server);
        let mut live = Vec::new();
        record_the_disconnect(&mut session, &mut live);

        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "late")
            .unwrap();
        let new_server = restart(&dir);
        register_status(&new_server);
        let _ch = named_channel(&new_server, "events", b"second");
        record_until(&mut session, &mut live, &["reconnected", "record second"]);
        session.end_export().unwrap();

        assert_eq!(import_all(&path), (as_imported(live), true));
    }

    /// A `Reconnected` put back as an earlier export failed to write it is
    /// not delivered yet, so an export started then starts between the
    /// parts, after the disconnect the session delivered.
    #[test]
    fn an_export_started_with_a_reconnect_put_back_starts_between_the_parts() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = Session::from_connection(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let fail = Rc::new(std::cell::Cell::new(false));
        let writer = FailingWriter {
            data: std::io::Cursor::new(Vec::new()),
            fail: Rc::clone(&fail),
        };
        session.export(writer, "failing").unwrap();
        drop(server);
        let mut live = Vec::new();
        record_the_disconnect(&mut session, &mut live);
        let new_server = restart(&dir);
        register_status(&new_server);
        fail.set(true);
        let deadline = Instant::now() + Duration::from_secs(5);
        let error = loop {
            assert!(Instant::now() < deadline, "no export failure");
            match session.poll(Some(Duration::from_millis(200))) {
                Err(error) => break error,
                Ok(None | Some(Event::Waiting { .. })) => {}
                Ok(Some(_)) => panic!("expected the reconnect's export to fail"),
            }
        };
        assert!(matches!(error, ClientError::Export(_)), "{error}");

        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "pending")
            .unwrap();
        let _ch = named_channel(&new_server, "events", b"second");
        record_until(&mut session, &mut live, &["reconnected", "record second"]);
        session.end_export().unwrap();

        assert_eq!(import_all(&path), (as_imported(live), true));
    }

    /// A channel the session held when the export started is declared
    /// though no record of it follows: an import lists it, and a
    /// subscription takes it.
    #[test]
    fn an_import_lists_a_channel_held_at_the_exports_start() {
        let (dir, server, connection) = boot();
        let _ch = named_channel(&server, "events", b"first");
        let mut session = Session::from_connection(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        record_until(&mut session, &mut Vec::new(), &["record first"]);

        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "held")
            .unwrap();
        session.end_export().unwrap();

        let mut import = Session::import(&path).unwrap();
        assert_eq!(import.list_channels().unwrap().len(), 1);
        let id = import
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        assert_eq!(import.channel_info(id).len(), 1);
        let mut seen = Vec::new();
        while !import.is_exhausted() {
            if let Some(event) = import.poll(None).unwrap()
                && !about_sources(&event)
            {
                seen.push(describe(&event));
            }
        }
        assert!(seen.is_empty(), "{seen:?}");
    }

    /// A channel's level goes into the file with it, for a channel held
    /// at the export's start and for one declared later, and an import
    /// reports it, as does an export of the import.
    #[test]
    fn a_channels_level_survives_an_export_and_a_re_export() {
        let (dir, server, connection) = boot();
        let mut parents = Vec::new();
        let _held = named_channel_at(&server, &mut parents, "events(held)", 1, b"first");
        let mut session = Session::from_connection(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        record_until(&mut session, &mut Vec::new(), &["record first"]);

        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "levels")
            .unwrap();
        let _later = named_channel_at(&server, &mut parents, "events(later)", 2, b"second");
        record_until(&mut session, &mut Vec::new(), &["record second"]);
        session.end_export().unwrap();

        let reexport = dir.path().join("reexport.bin");
        assert_eq!(import_levels(&path, Some(&reexport)), (vec![1, 2], vec![2]));
        assert_eq!(import_levels(&reexport, None), (vec![1, 2], vec![2]));
    }

    /// The levels an import of `path` subscribed to `events` reports,
    /// sorted, from `channel_info` and on each record, exporting to
    /// `export` if given.
    fn import_levels(
        path: &std::path::Path,
        export: Option<&std::path::Path>,
    ) -> (Vec<u8>, Vec<u8>) {
        let mut import = Session::import(path).unwrap();
        let id = import
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        if let Some(export) = export {
            import
                .export(std::fs::File::create(export).unwrap(), "re")
                .unwrap();
        }
        let mut declared: Vec<u8> = import
            .channel_info(id)
            .iter()
            .map(|&(_, level)| level)
            .collect();
        declared.sort();
        let mut records = Vec::new();
        while !import.is_exhausted() {
            if let Some(Event::ChannelReady { record, .. }) = import.poll(None).unwrap() {
                records.push(record.level());
            }
        }
        if export.is_some() {
            import.end_export().unwrap();
        }
        (declared, records)
    }

    #[test]
    fn a_session_exports_once_at_a_time() {
        let (dir, _server, connection) = boot();
        let mut session = Session::from_connection(connection).unwrap();
        assert!(matches!(
            session.end_export(),
            Err(ClientError::InvalidState(_))
        ));
        let file = || std::fs::File::create(dir.path().join("export.bin")).unwrap();
        session.export(file(), "first").unwrap();
        assert!(matches!(
            session.export(file(), "second"),
            Err(ClientError::InvalidState(_))
        ));
        session.end_export().unwrap();
        assert!(matches!(
            session.end_export(),
            Err(ClientError::InvalidState(_))
        ));
    }

    #[test]
    fn dropping_the_session_ends_its_export() {
        let (dir, _server, connection) = boot();
        let path = dir.path().join("export.bin");
        let mut session = Session::from_connection(connection).unwrap();
        session
            .export(std::fs::File::create(&path).unwrap(), "dropped")
            .unwrap();
        drop(session);
        assert!(Session::import(&path).unwrap().file().unwrap().is_clean());
    }

    /// Writes into memory until `fail` is set, then fails every write.
    struct FailingWriter {
        data: std::io::Cursor<Vec<u8>>,
        fail: Rc<std::cell::Cell<bool>>,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.fail.get() {
                return Err(std::io::Error::other("write refused"));
            }
            self.data.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.data.flush()
        }
    }

    impl Seek for FailingWriter {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.data.seek(pos)
        }
    }

    #[test]
    fn a_failed_write_ends_the_export_and_keeps_the_event() {
        let (_dir, server, connection) = boot();
        let mut session = Session::from_connection(connection).unwrap();
        session.add_query("*", QueryOptions::default()).unwrap();
        let fail = Rc::new(std::cell::Cell::new(false));
        let writer = FailingWriter {
            data: std::io::Cursor::new(Vec::new()),
            fail: Rc::clone(&fail),
        };
        session.export(writer, "failing").unwrap();
        fail.set(true);

        // The export writes the schema of a record type registered now,
        // which reaches the writer.
        register_status(&server);
        write_status_txn(&server, 7, 200);
        let deadline = Instant::now() + Duration::from_secs(5);
        let error = loop {
            assert!(Instant::now() < deadline, "no export failure");
            if let Err(error) = session.poll(Some(Duration::from_millis(200))) {
                break error;
            }
        };
        assert!(matches!(error, ClientError::Export(_)), "{error}");
        match session.poll(Some(Duration::ZERO)).unwrap() {
            Some(Event::QueryReady { m, .. }) => assert_eq!(m.xid().get(), 7),
            _ => panic!("expected the match whose export failed"),
        }
        assert!(matches!(
            session.end_export(),
            Err(ClientError::InvalidState(_))
        ));
    }

    /// An event an export failed to write is dropped when its source is
    /// unregistered: the source's end comes next.
    #[test]
    fn an_unregistered_source_loses_its_put_back_event() {
        let (_dir, server, connection) = boot();
        let mut session = Session::from_connection(connection).unwrap();
        let query = session.add_query("*", QueryOptions::default()).unwrap();
        let fail = Rc::new(std::cell::Cell::new(false));
        let writer = FailingWriter {
            data: std::io::Cursor::new(Vec::new()),
            fail: Rc::clone(&fail),
        };
        session.export(writer, "failing").unwrap();
        fail.set(true);

        // The export writes the schema of a record type registered now,
        // which reaches the writer.
        register_status(&server);
        write_status_txn(&server, 7, 200);
        let deadline = Instant::now() + Duration::from_secs(5);
        let error = loop {
            assert!(Instant::now() < deadline, "no export failure");
            if let Err(error) = session.poll(Some(Duration::from_millis(200))) {
                break error;
            }
        };
        assert!(matches!(error, ClientError::Export(_)), "{error}");
        assert!(session.unregister_query(query));
        loop {
            assert!(Instant::now() < deadline, "no end of the query");
            match session.poll(Some(Duration::from_millis(50))).unwrap() {
                Some(Event::SourceEnded { source, .. }) => {
                    assert_eq!(source.id(), query.id());
                    break;
                }
                Some(Event::QueryReady { .. }) => panic!("a match after unregistering"),
                _ => {}
            }
        }
    }

    fn register_status(server: &Server) {
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
    }

    /// A channel registered under the name `name` displays, holding one
    /// record `payload`.
    fn named_channel(server: &Server, name: &str, payload: &[u8]) -> Channel {
        let name = ChannelName::parse(name).unwrap();
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        ch.write(RecordId::new(1).unwrap(), payload).unwrap();
        ch.register(
            server.channel_registry().clone(),
            name.category(),
            name.label(),
        )
        .unwrap();
        ch
    }

    /// As [`named_channel`], at `level`: linked from unnamed channels
    /// down from level 0, which `parents` keeps.
    fn named_channel_at(
        server: &Server,
        parents: &mut Vec<Channel>,
        name: &str,
        level: u8,
        payload: &[u8],
    ) -> Channel {
        let name = ChannelName::parse(name).unwrap();
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        while ch.level() < level {
            let child = ch.new_linked(rand::random(), ch.level() + 1).unwrap();
            parents.push(std::mem::replace(&mut ch, child));
        }
        ch.write(RecordId::new(1).unwrap(), payload).unwrap();
        ch.register(
            server.channel_registry().clone(),
            name.category(),
            name.label(),
        )
        .unwrap();
        ch
    }

    /// Pump the session until it reports the server stopped.
    fn until_server_stopped(session: &mut LiveSession) -> Vec<Event> {
        let (events, info) =
            events_until_disconnected(session, Instant::now() + Duration::from_secs(5));
        assert!(info.server_stopped(), "unexpected disconnect: {info}");
        events
    }

    fn past_options(replay: ReplayMode, buffer_capacity: Option<u32>) -> QueryOptions {
        QueryOptions {
            replay,
            buffer_capacity,
            ..Default::default()
        }
    }

    /// Poll until `poll` has gone a whole cycle without an event,
    /// collecting any it yields on the way.
    /// The events `session` delivers until it idles, but those
    /// [`about_sources`].
    fn poll_until_idle(session: &mut LiveSession) -> Vec<Event> {
        let mut events = Vec::new();
        while let Some(event) = session.poll(Some(Duration::from_millis(50))).unwrap() {
            if !about_sources(&event) {
                events.push(event);
            }
        }
        events
    }

    fn replay(replay: ReplayMode) -> ChannelOptions {
        ChannelOptions { replay }
    }

    /// The data of each record in `events`, in order.
    fn records(events: &[Event]) -> Vec<Vec<u8>> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::ChannelReady { record, .. } => Some(record.data().to_vec()),
                _ => None,
            })
            .collect()
    }

    /// The `past` of each channel record among `events`.
    fn past_flags(events: &[Event]) -> Vec<bool> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::ChannelReady { past, .. } => Some(*past),
                _ => None,
            })
            .collect()
    }

    /// A record of the channel `events`, carrying `n`, one of many to
    /// span nodes.
    fn write_numbered(ch: &mut Channel, n: u32) {
        ch.write(
            RecordId::new(1).unwrap(),
            &[&n.to_le_bytes()[..], &[0; 60]].concat(),
        )
        .unwrap();
    }

    #[test]
    fn a_live_subscription_starts_its_snapshot_at_the_live_edge() {
        let (_dir, server, connection) = boot();
        let mut ch = named_channel(&server, "events(first)", b"before");
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), replay(ReplayMode::Live))
            .unwrap();
        let events = poll_until_idle(&mut session);
        assert!(matches!(events.as_slice(), [Event::ChannelJoined { .. }]));

        ch.write(RecordId::new(1).unwrap(), b"after").unwrap();
        // Registered after subscribing: read whole.
        let _late = named_channel(&server, "events(late)", b"early");
        let events = poll_until_idle(&mut session);
        let mut data = records(&events);
        data.sort();
        assert_eq!(data, [b"after".to_vec(), b"early".to_vec()]);
        assert_eq!(past_flags(&events), [false, false]);
    }

    /// Under `PastThenLive` a member's records are past up to its mark,
    /// across nodes, and the ones written after subscribing are not; a
    /// channel registered later has no past.
    #[test]
    fn a_past_then_live_subscription_flags_its_past() {
        let (_dir, server, connection) = boot();
        // Each write side spans nodes.
        assert!(300 * 64 > 2 * server.store().node_size_bytes());
        let mut ch = named_channel(&server, "events", b"0");
        for n in 1..300 {
            write_numbered(&mut ch, n);
        }
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        for n in 300..600 {
            write_numbered(&mut ch, n);
        }
        let flags = past_flags(&poll_until_idle(&mut session));
        assert_eq!(flags, [vec![true; 300], vec![false; 300]].concat());

        let _late = named_channel(&server, "events(late)", b"early");
        assert_eq!(past_flags(&poll_until_idle(&mut session)), [false]);
    }

    /// Fast-forwarding a `PastThenLive` member skips its past, however
    /// far the channel has moved on: what follows is not past.
    #[test]
    fn a_fast_forwarded_member_leaves_its_past() {
        let (_dir, server, connection) = boot();
        let mut ch = named_channel(&server, "events", b"before");
        let mut session = LiveSession::new(connection).unwrap();
        let id = session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        // Onto nodes the chain did not have at subscribing.
        assert!(300 * 64 > 2 * server.store().node_size_bytes());
        for n in 0..300 {
            write_numbered(&mut ch, n);
        }
        assert!(session.channel_fast_forward(id));
        ch.write(RecordId::new(1).unwrap(), b"after").unwrap();
        let events = poll_until_idle(&mut session);
        assert_eq!(records(&events), [b"after".to_vec()]);
        assert_eq!(past_flags(&events), [false]);
    }

    /// A past-only subscription reads the channels found at subscribing
    /// up to where each stood then, takes no later channel, and retires.
    #[test]
    fn a_past_only_subscription_reads_up_to_where_each_channel_stood() {
        let (_dir, server, connection) = boot();
        let mut ch = named_channel(&server, "events(first)", b"before");
        let mut session = LiveSession::new(connection).unwrap();
        let id = session
            .subscribe_channel(&pattern("events"), replay(ReplayMode::PastOnly))
            .unwrap();
        ch.write(RecordId::new(1).unwrap(), b"after").unwrap();
        let _late = named_channel(&server, "events(late)", b"early");

        let events = poll_until_idle(&mut session);
        match events.as_slice() {
            [
                Event::ChannelJoined { .. },
                Event::ChannelReady { record, .. },
                Event::ChannelLeft {
                    reason: ChannelEndReason::PastComplete,
                    ..
                },
            ] => assert_eq!(record.data(), b"before"),
            _ => panic!("expected the past, then the leave"),
        }
        assert!(session.channel_info(id).is_empty());
        assert!(session.unregister_channel(id).is_none(), "retired");
        assert!(session.is_exhausted());
    }

    /// The mark holds across nodes: records written after subscribing,
    /// in the tail node and in new ones, are not delivered.
    #[test]
    fn a_past_only_subscription_stops_at_its_mark_across_nodes() {
        let (_dir, server, connection) = boot();
        // Each write side spans nodes.
        assert!(300 * 64 > 2 * server.store().node_size_bytes());
        let mut ch = named_channel(&server, "events", b"0");
        for n in 1..300u32 {
            ch.write(
                RecordId::new(1).unwrap(),
                &[&n.to_le_bytes()[..], &[0; 60]].concat(),
            )
            .unwrap();
        }
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), replay(ReplayMode::PastOnly))
            .unwrap();
        for n in 300..600u32 {
            ch.write(
                RecordId::new(1).unwrap(),
                &[&n.to_le_bytes()[..], &[0; 60]].concat(),
            )
            .unwrap();
        }
        let events = poll_until_idle(&mut session);
        assert_eq!(records(&events).len(), 300);
        assert!(past_flags(&events).into_iter().all(|past| past));
        assert!(matches!(
            events.last(),
            Some(Event::ChannelLeft {
                reason: ChannelEndReason::PastComplete,
                ..
            })
        ));
    }

    /// Fast-forwarding a past-only subscription skips the rest of its
    /// past, however far the channel has moved on: its members leave,
    /// and it retires.
    #[test]
    fn a_past_only_subscription_fast_forwards_to_the_end_of_its_past() {
        let (_dir, server, connection) = boot();
        let mut ch = named_channel(&server, "events", b"before");
        let mut session = LiveSession::new(connection).unwrap();
        let id = session
            .subscribe_channel(&pattern("events"), replay(ReplayMode::PastOnly))
            .unwrap();
        // Onto nodes the chain did not have at subscribing.
        assert!(300 * 64 > 2 * server.store().node_size_bytes());
        for n in 0..300u32 {
            ch.write(
                RecordId::new(1).unwrap(),
                &[&n.to_le_bytes()[..], &[0; 60]].concat(),
            )
            .unwrap();
        }
        assert!(session.channel_fast_forward(id));
        match poll_until_idle(&mut session).as_slice() {
            [
                Event::ChannelJoined { .. },
                Event::ChannelLeft {
                    reason: ChannelEndReason::PastComplete,
                    ..
                },
            ] => {}
            _ => panic!("expected the channel to join and leave"),
        }
        assert!(session.is_exhausted());
    }

    /// A past-only member leaves with `PastComplete` at its mark, also
    /// when its channel closed after subscribing with no record past it.
    #[test]
    fn a_past_only_member_leaves_past_complete_when_its_channel_closes_later() {
        let (_dir, server, connection) = boot();
        let ch = named_channel(&server, "events", b"before");
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), replay(ReplayMode::PastOnly))
            .unwrap();
        drop(ch);
        match poll_until_idle(&mut session).as_slice() {
            [
                Event::ChannelJoined { .. },
                Event::ChannelReady { record, .. },
                Event::ChannelLeft {
                    reason: ChannelEndReason::PastComplete,
                    ..
                },
            ] => assert_eq!(record.data(), b"before"),
            _ => panic!("expected the past, then a PastComplete leave"),
        }
        assert!(session.is_exhausted());
    }

    #[test]
    fn a_past_only_subscription_matching_nothing_retires_at_once() {
        let (_dir, _server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        let id = session
            .subscribe_channel(&pattern("nope"), replay(ReplayMode::PastOnly))
            .unwrap();
        assert_eq!(source_events(&mut session), ["added 1", "ended 1"]);
        assert!(session.unregister_channel(id).is_none(), "retired");
        assert!(session.is_exhausted());
    }

    /// A past-only subscription ends with the connection: there is
    /// nothing to carry over, and the session does not reconnect.
    #[test]
    fn a_past_only_subscription_ends_at_the_disconnect() {
        let (dir, server, connection) = boot();
        let ch = named_channel(&server, "events", b"before");
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), replay(ReplayMode::PastOnly))
            .unwrap();
        // As a crash would: the writer never closes the channel.
        std::mem::forget(ch);
        drop(server);
        let (_, info) =
            events_until_disconnected(&mut session, Instant::now() + Duration::from_secs(5));

        let _new_server = restart(&dir);
        assert_ended(&mut session, &info);
    }

    /// A live subscription carried over a reconnect catches up on the
    /// new server's channels, as its queries do.
    #[test]
    fn a_live_subscription_catches_up_after_a_reconnect() {
        let (dir, server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), replay(ReplayMode::Live))
            .unwrap();
        drop(server);
        until_server_stopped(&mut session);

        let new_server = restart(&dir);
        let _ch = named_channel(&new_server, "events", b"again");
        assert_reconnected(&mut session);
        assert_eq!(records(&poll_until_idle(&mut session)), [b"again".to_vec()]);
    }

    /// Queries, subscriptions and views take their ids from one
    /// counter, which a reconnect carries over.
    #[test]
    fn sources_share_one_id_space() {
        let (dir, server, connection) = boot();
        let xid = Xid::new(200).unwrap();
        let mut ch = Channel::new(xid, server.store().clone(), None).unwrap();
        ch.write(RecordId::new(1).unwrap(), b"hello").unwrap();
        let mut session = LiveSession::new(connection).unwrap();
        let query = session
            .add_query("*".into(), QueryOptions::default())
            .unwrap();
        let subscription = session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let view = session.add_channel_view(ch.head().idx(), xid).unwrap();
        assert_eq!([query.id(), subscription.id(), view.id()], [1, 2, 3]);
        drop(ch);

        drop(server);
        until_server_stopped(&mut session);
        let _new_server = restart(&dir);
        assert_reconnected(&mut session);
        let after = session
            .add_query("*".into(), QueryOptions::default())
            .unwrap();
        assert_eq!(after.id(), 4);
    }

    /// An import numbers its sources from one counter, as a live
    /// session does.
    #[test]
    fn an_import_shares_one_id_space() {
        let (dir, _server, connection) = boot();
        let path = dir.path().join("export.bin");
        let mut session = Session::from_connection(connection).unwrap();
        session
            .export(std::fs::File::create(&path).unwrap(), "ids")
            .unwrap();
        session.end_export().unwrap();

        let mut import = Session::import(&path).unwrap();
        let query = import.add_query("*", QueryOptions::default()).unwrap();
        let subscription = import
            .subscribe_channel(&pattern("events"), ChannelOptions::default())
            .unwrap();
        assert_eq!([query.id(), subscription.id()], [1, 2]);
    }

    /// An import ignores the replay mode: its subscription takes the
    /// file's channel, and delivers its records as the file has them.
    #[test]
    fn an_import_ignores_the_replay_mode() {
        let (dir, server, connection) = boot();
        let _ch = named_channel(&server, "events", b"before");
        let mut session = Session::from_connection(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), replay(ReplayMode::PastOnly))
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "past-only")
            .unwrap();
        let mut live = Vec::new();
        record_until(&mut session, &mut live, &["left events past complete"]);
        session.end_export().unwrap();

        for mode in [ReplayMode::Live, ReplayMode::PastOnly] {
            let mut import = Session::import(&path).unwrap();
            import
                .subscribe_channel(&pattern("events"), replay(mode))
                .unwrap();
            let mut seen = Vec::new();
            while !import.is_exhausted() {
                match import.poll(None).unwrap() {
                    Some(event) if !about_sources(&event) => seen.push(describe(&event)),
                    _ => {}
                }
            }
            assert_eq!(seen, as_imported(live.clone()), "{mode:?}");
        }
    }

    /// An import delivers every match and record as past, whatever the
    /// live session delivered them as.
    #[test]
    fn an_import_delivers_everything_as_past() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut ch = named_channel(&server, "events", b"before");
        let mut session = Session::from_connection(connection).unwrap();
        session
            .add_query("status", QueryOptions::default())
            .unwrap();
        session
            .subscribe_channel(&pattern("events"), ChannelOptions::default())
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "live")
            .unwrap();
        write_status_txn(&server, 1, 200);
        ch.write(RecordId::new(1).unwrap(), b"after").unwrap();
        let flags = |session: &mut Session, timeout: Option<Duration>| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut flags = Vec::new();
            while flags.len() < 2 {
                assert!(Instant::now() < deadline, "timed out waiting for the data");
                if let Some(Event::QueryReady { past, .. } | Event::ChannelReady { past, .. }) =
                    session.poll(timeout).unwrap()
                {
                    flags.push(past);
                }
            }
            flags
        };
        assert_eq!(
            flags(&mut session, Some(Duration::from_millis(50))),
            [false; 2]
        );
        session.end_export().unwrap();

        let mut import = Session::import(&path).unwrap();
        import.add_query("status", QueryOptions::default()).unwrap();
        import
            .subscribe_channel(&pattern("events"), ChannelOptions::default())
            .unwrap();
        assert_eq!(flags(&mut import, None), [true; 2]);
    }

    #[test]
    fn a_subscription_grows_with_the_channels_registered_later() {
        let (_dir, server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        let metrics = session
            .subscribe_channel(&pattern("metrics"), PAST_THEN_LIVE)
            .unwrap();
        let cpu_only = session
            .subscribe_channel(&pattern("metrics(c*)"), PAST_THEN_LIVE)
            .unwrap();
        assert!(poll_until_idle(&mut session).is_empty());

        let cpu = named_channel(&server, "metrics(cpu)", b"busy");
        let disk = named_channel(&server, "metrics(disk)", b"full");
        let _other = named_channel(&server, "other(cpu)", b"quiet");
        let events = poll_until_idle(&mut session);
        let joined: Vec<(ChannelId, String)> = events
            .iter()
            .filter_map(|event| match event {
                Event::ChannelJoined { id, name, .. } => Some((*id, name.to_string())),
                _ => None,
            })
            .collect();
        assert_eq!(
            joined,
            [
                (metrics, "metrics(cpu)".into()),
                (cpu_only, "metrics(cpu)".into()),
                (metrics, "metrics(disk)".into())
            ]
        );
        let mut records: Vec<(u64, Vec<u8>)> = events
            .iter()
            .filter_map(|event| match event {
                Event::ChannelReady { id, record, .. } => Some((id.id(), record.data().to_vec())),
                _ => None,
            })
            .collect();
        records.sort();
        assert_eq!(
            records,
            [
                (metrics.id(), b"busy".to_vec()),
                (metrics.id(), b"full".to_vec()),
                (cpu_only.id(), b"busy".to_vec())
            ]
        );
        assert_eq!(
            session.channel_info(metrics),
            [(cpu.xid(), 0), (disk.xid(), 0)]
        );
        assert_eq!(session.channel_info(cpu_only), [(cpu.xid(), 0)]);
    }

    #[test]
    fn a_channel_closed_before_it_joins_is_not_delivered() {
        let (_dir, server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        let id = session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        drop(named_channel(&server, "events", b"gone"));
        assert!(poll_until_idle(&mut session).is_empty());
        assert!(session.channel_info(id).is_empty());
    }

    #[test]
    fn an_unregistered_subscription_reports_nothing_more() {
        let (_dir, server, connection) = boot();
        let _ch = named_channel(&server, "events", b"first");
        let mut session = LiveSession::new(connection).unwrap();
        let id = session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        assert_eq!(session.unregister_channel(id).map(|h| h.len()), Some(1));
        assert!(poll_until_idle(&mut session).is_empty());
        assert!(session.is_exhausted());
    }

    #[test]
    fn a_closed_channel_leaves_its_subscription() {
        let (_dir, server, connection) = boot();
        let first = named_channel(&server, "shared", b"first");
        let other = named_channel(&server, "shared", b"other");
        let (first_xid, other_xid) = (first.xid(), other.xid());

        let mut session = LiveSession::new(connection).unwrap();
        let id = session
            .subscribe_channel(&pattern("shared"), PAST_THEN_LIVE)
            .unwrap();
        assert_eq!(poll_until_idle(&mut session).len(), 4);
        let pinned = server.store().nodes_in_use();

        drop(first);
        match poll_until_idle(&mut session).as_slice() {
            [
                Event::ChannelLeft {
                    id: of,
                    name,
                    xid,
                    reason: ChannelEndReason::Closed,
                    ..
                },
            ] => assert_eq!(
                (*of, name.to_string().as_str(), *xid),
                (id, "shared", first_xid)
            ),
            _ => panic!("expected the closed channel to leave"),
        }
        assert_eq!(session.channel_info(id).len(), 1);
        // The released handle frees the closed channel's node.
        session.connection_mut().flush().unwrap();
        session.list_channels().unwrap();
        assert_eq!(server.store().nodes_in_use(), pinned - 1);

        drop(other);
        match poll_until_idle(&mut session).as_slice() {
            [Event::ChannelLeft { xid, .. }] => assert_eq!(*xid, other_xid),
            _ => panic!("expected the other channel to leave"),
        }
        assert!(session.channel_info(id).is_empty());
        assert!(!session.is_exhausted(), "the subscription stays");
        assert_eq!(session.unregister_channel(id).map(|h| h.len()), Some(0));
    }

    /// A view joins the session ahead of its records and leaves it last:
    /// after its end, at its writer closing it or at the disconnect, and
    /// when unregistered.
    #[test]
    fn a_view_joins_and_leaves_the_session() {
        let (_dir, server, connection) = boot();
        let store = server.store().clone();
        let closing = Channel::new(Xid::new(200).unwrap(), store.clone(), None).unwrap();
        let crashing = Channel::new(Xid::new(201).unwrap(), store.clone(), None).unwrap();
        let unregistered = Channel::new(Xid::new(202).unwrap(), store, None).unwrap();
        let mut session = LiveSession::new(connection).unwrap();
        for node in [&closing, &crashing, &unregistered] {
            session
                .add_channel_view(node.head().idx(), node.xid())
                .unwrap();
        }
        let line = |event: Event| match event {
            Event::SourceAdded { source, .. } => format!("#{} added", source.id()),
            Event::SourceEnded { source, .. } => format!("#{} ended", source.id()),
            Event::ChannelEnded { id, reason } => format!("#{} {reason}", id.id()),
            Event::Disconnected { .. } => "disconnected".into(),
            _ => "other".into(),
        };
        drop(closing);
        let mut seen = Vec::new();
        while let Some(event) = session.poll(Some(Duration::from_millis(50))).unwrap() {
            seen.push(line(event));
        }
        assert_eq!(
            seen,
            ["#1 added", "#2 added", "#3 added", "#1 closed", "#1 ended"]
        );
        assert!(session.unregister_channel(ChannelId { id: 3 }).is_some());
        assert_eq!(source_events(&mut session), ["ended 3"]);

        // As a crash would: the writer never closes the channel.
        std::mem::forget(crashing);
        drop(server);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = Vec::new();
        while seen.last().is_none_or(|last| last != "disconnected") {
            assert!(Instant::now() < deadline, "no disconnect within 5s");
            if let Some(event) = session.poll(Some(Duration::from_millis(200))).unwrap() {
                seen.push(line(event));
            }
        }
        assert_eq!(seen, ["#2 disconnected", "#2 ended", "disconnected"]);
    }

    #[test]
    fn view_ends_when_its_writer_closes_it() {
        let (_dir, server, connection) = boot();
        let xid = Xid::new(200).unwrap();
        let mut node = Channel::new(xid, server.store().clone(), None).unwrap();
        node.write(RecordId::new(1).unwrap(), b"first").unwrap();

        let mut session = LiveSession::new(connection).unwrap();
        let id = session.add_channel_view(node.head().idx(), xid).unwrap();
        assert_eq!(poll_until_idle(&mut session).len(), 1);

        node.write(RecordId::new(1).unwrap(), b"last").unwrap();
        drop(node);
        match poll_until_idle(&mut session).as_slice() {
            [
                Event::ChannelReady { record, .. },
                Event::ChannelEnded {
                    id: ended,
                    reason: ChannelEndReason::Closed,
                },
            ] => {
                assert_eq!(record.data(), b"last");
                assert_eq!(*ended, id);
            }
            _ => panic!("expected the last record, then the view's end"),
        }
        assert!(session.channel_info(id).is_empty());
        assert!(session.unregister_channel(id).is_none());
        assert!(session.is_exhausted());

        // Retired, so the disconnect does not end it again, and nothing
        // is left to carry over.
        drop(server);
        let (events, info) =
            events_until_disconnected(&mut session, Instant::now() + Duration::from_secs(5));
        assert!(events.is_empty());
        assert_ended(&mut session, &info);
    }

    #[test]
    fn view_of_a_transaction_ends_with_the_transaction() {
        let (_dir, server, connection) = boot();
        register_status(&server);
        let mut tx = TransactionMut::new_root(
            Xid::new(300).unwrap(),
            0,
            server.store().clone(),
            server.query_registry().clone(),
        )
        .unwrap();
        tx.channel_mut()
            .write(server.record_id("status"), &200u16.to_le_bytes())
            .unwrap();

        let mut session = LiveSession::new(connection).unwrap();
        let id = session.add_channel_view(tx.idx(), tx.xid()).unwrap();
        assert_eq!(poll_until_idle(&mut session).len(), 1);

        drop(tx);
        match poll_until_idle(&mut session).as_slice() {
            [Event::ChannelEnded { id: ended, reason }] => {
                assert_eq!(*ended, id);
                assert_eq!(*reason, ChannelEndReason::Closed);
            }
            _ => panic!("expected the view's end"),
        }
    }

    #[test]
    fn subscription_follows_its_pattern_onto_the_new_server() {
        let (dir, server, connection) = boot();
        let ch = named_channel(&server, "test-channel", b"first");

        let mut session = LiveSession::new(connection).unwrap();
        let id = session
            .subscribe_channel(&pattern("test-channel"), PAST_THEN_LIVE)
            .unwrap();
        assert_eq!(poll_until_idle(&mut session).len(), 2);
        drop(ch);
        poll_until_idle(&mut session);
        assert!(session.channel_info(id).is_empty());

        drop(server);
        until_server_stopped(&mut session);
        let new_server = restart(&dir);
        assert_reconnected(&mut session);
        assert!(
            poll_until_idle(&mut session).is_empty(),
            "nothing registered yet"
        );

        // Registered on the new server after the reconnect.
        let ch = named_channel(&new_server, "test-channel", b"again");
        let deadline = Instant::now() + Duration::from_secs(5);
        match next_event(&mut session, deadline) {
            Event::ChannelJoined { id: got, xid, .. } => assert_eq!((got, xid), (id, ch.xid())),
            _ => panic!("expected the new server's channel to join"),
        }
        let (got, record) = next_channel_record(&mut session, deadline);
        assert_eq!(got, id);
        assert_eq!(record.data(), b"again");
    }

    #[test]
    fn the_old_servers_channels_leave_ahead_of_the_disconnect() {
        let (dir, server, connection) = boot();
        let ch = named_channel(&server, "events", b"first");
        let old_xid = ch.xid();
        let mut session = LiveSession::new(connection).unwrap();
        let id = session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        assert_eq!(poll_until_idle(&mut session).len(), 2);

        // As a crash would: the writer never closes the channel.
        std::mem::forget(ch);
        drop(server);
        match until_server_stopped(&mut session).as_slice() {
            [
                Event::ChannelLeft {
                    id: left,
                    xid,
                    reason: ChannelEndReason::Disconnected,
                    ..
                },
            ] => assert_eq!((*left, *xid), (id, old_xid)),
            _ => panic!("expected the old channel to leave ahead of the disconnect"),
        }
        assert!(session.channel_info(id).is_empty());

        let new_server = restart(&dir);
        let new = named_channel(&new_server, "events", b"again");
        assert_reconnected(&mut session);
        match poll_until_idle(&mut session).as_slice() {
            [
                Event::ChannelJoined {
                    id: joined,
                    xid: new_xid,
                    ..
                },
                Event::ChannelReady { record, .. },
            ] => {
                assert_eq!((*joined, *new_xid), (id, new.xid()));
                assert_eq!(record.data(), b"again");
            }
            _ => panic!("expected the new channel to join"),
        }
    }

    /// The session reconnects only once it delivered the disconnect, with
    /// a new server waiting already.
    #[test]
    fn the_reconnect_comes_after_the_disconnect() {
        let (dir, server, connection) = boot();
        let ch = named_channel(&server, "events", b"first");
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        assert_eq!(poll_until_idle(&mut session).len(), 2);

        std::mem::forget(ch);
        drop(server);
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(matches!(
            next_event(&mut session, deadline),
            Event::ChannelLeft { .. }
        ));
        // The disconnect is queued, not yet delivered.
        let _new_server = restart(&dir);
        assert!(matches!(
            next_event(&mut session, deadline),
            Event::Disconnected { .. }
        ));
        assert_reconnected(&mut session);
    }

    #[test]
    fn reconnect_follows_patterns_on_the_new_server() {
        let (dir, server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        let id = session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();

        drop(server);
        until_server_stopped(&mut session);
        let new_server = restart(&dir);
        assert_reconnected(&mut session);
        let ch = named_channel(&new_server, "events", b"later");
        match poll_until_idle(&mut session).as_slice() {
            [
                Event::ChannelJoined {
                    id: joined, xid, ..
                },
                Event::ChannelReady { record, .. },
            ] => {
                assert_eq!((*joined, *xid), (id, ch.xid()));
                assert_eq!(record.data(), b"later");
            }
            _ => panic!("expected the channel registered after the reconnect to join"),
        }
    }

    #[test]
    fn the_disconnect_and_the_reconnect_carry_their_times() {
        let (dir, server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);

        let before = SystemTime::now();
        drop(server);
        let time = loop {
            if let Event::Disconnected { time, .. } = next_event(&mut session, deadline) {
                break time;
            }
        };
        assert!(before <= time && time <= SystemTime::now());

        let before = SystemTime::now();
        let _new_server = restart(&dir);
        match next_event(&mut session, deadline) {
            Event::Reconnected { time, .. } => {
                assert!(before <= time && time <= SystemTime::now())
            }
            _ => panic!("expected Reconnected"),
        }
    }

    /// A join carries when the subscription found the channel, a leave
    /// when the session found it closed, or the disconnect's time.
    #[test]
    fn channel_times_are_when_the_session_saw_the_change() {
        let (_dir, server, connection) = boot();
        let closing = named_channel(&server, "events(closing)", b"first");
        let crashing = named_channel(&server, "events(crashing)", b"first");
        let mut session = LiveSession::new(connection).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);

        let before = SystemTime::now();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let after = SystemTime::now();
        for event in poll_until_idle(&mut session) {
            if let Event::ChannelJoined { time, .. } = event {
                assert!(before <= time && time <= after);
            }
        }

        let before = SystemTime::now();
        drop(closing);
        let time = loop {
            if let Event::ChannelLeft { time, .. } = next_event(&mut session, deadline) {
                break time;
            }
        };
        assert!(before <= time && time <= SystemTime::now());

        // As a crash would: the writer never closes the channel.
        std::mem::forget(crashing);
        drop(server);
        let (left, disconnected) = loop {
            match next_event(&mut session, deadline) {
                Event::ChannelLeft { time, .. } => match next_event(&mut session, deadline) {
                    Event::Disconnected { time: at, .. } => break (time, at),
                    _ => panic!("expected the disconnect after the leave"),
                },
                _ => continue,
            }
        };
        assert_eq!(left, disconnected);
    }

    /// While there is no server, `poll` tells the connector's state once
    /// for each change, and the session stops there once reconnecting is
    /// turned off.
    #[test]
    fn poll_tells_the_wait_for_the_next_server() {
        let (_dir, server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        drop(server);
        let (_, info) =
            events_until_disconnected(&mut session, Instant::now() + Duration::from_secs(5));

        let state = match session.poll(Some(Duration::ZERO)).unwrap() {
            Some(Event::Waiting { state, .. }) => state,
            _ => panic!("expected the connector's state"),
        };
        assert_eq!(state, session.connector.state());
        assert!(
            session
                .poll(Some(Duration::from_millis(250)))
                .unwrap()
                .is_none(),
            "the state is told once"
        );
        assert!(!session.is_exhausted());
        session.set_reconnect(false);
        assert_ended(&mut session, &info);
    }

    /// A `poll` waiting for the next server leaves the connector's
    /// attempt in place at its timeout, and the next `poll` continues it.
    #[test]
    fn poll_keeps_the_connectors_attempt() {
        let (dir, server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        drop(server);
        until_server_stopped(&mut session);

        // Listening, not yet accepting.
        let new_server =
            Server::new(&dir.path().join("listen"), None, ServerSettings::default()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "never queued");
            match session.poll(Some(Duration::from_millis(200))).unwrap() {
                Some(Event::Waiting {
                    state: ConnectorState::Queued,
                    ..
                }) => break,
                None | Some(Event::Waiting { .. }) => {}
                Some(_) => panic!("expected the connector's state"),
            }
        }
        assert!(
            session
                .poll(Some(Duration::from_millis(200)))
                .unwrap()
                .is_none()
        );
        assert_eq!(session.connector.state(), ConnectorState::Queued);

        new_server.start_accepting();
        assert_reconnected(&mut session);
    }

    /// A session whose connection the server ended alone does not
    /// reconnect: it is exhausted at the disconnect.
    #[test]
    fn a_session_the_server_ended_alone_does_not_reconnect() {
        let (_dir, server, connection) = boot();
        let connection_id = connection.connection_id();
        let mut session = LiveSession::new(connection).unwrap();
        session
            .add_query("*".into(), QueryOptions::default())
            .unwrap();

        // The server lists a connection only after sending its welcome.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !server.shutdown_connection(connection_id) {
            assert!(Instant::now() < deadline, "connection never listed");
            std::thread::sleep(Duration::from_millis(1));
        }
        let (_, info) = events_until_disconnected(&mut session, deadline);
        assert_eq!(
            info.reason,
            crate::format::DisconnectReason::ConnectionShutdown
        );
        assert_ended(&mut session, &info);
    }

    #[test]
    fn reconnect_carries_queries_and_subscriptions_over() {
        let (dir, server, connection) = boot_with(external_clock_settings());
        register_status(&server);
        let ch = named_channel(&server, "test-channel", b"first");
        let xid = Xid::new(200).unwrap();
        let mut node = Channel::new(xid, server.store().clone(), None).unwrap();
        node.write(RecordId::new(1).unwrap(), b"node").unwrap();

        let mut session = LiveSession::new(connection).unwrap();
        let live = session
            .add_query("status".into(), QueryOptions::default())
            .unwrap();
        let past = session
            .add_query(
                "status".into(),
                past_options(ReplayMode::PastThenLive, None),
            )
            .unwrap();
        let subscription = session
            .subscribe_channel(&pattern("test-channel"), PAST_THEN_LIVE)
            .unwrap();
        let view = session.add_channel_view(node.head().idx(), xid).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = 0;
        while seen < 3 {
            match next_event(&mut session, deadline) {
                Event::PastComplete { id, .. } => assert_eq!(id, past),
                Event::ChannelReady { .. } => {}
                Event::ChannelJoined { .. } => continue,
                _ => panic!("unexpected event before the disconnect"),
            }
            seen += 1;
        }

        drop(ch);
        match next_event(&mut session, deadline) {
            Event::ChannelLeft {
                id,
                reason: ChannelEndReason::Closed,
                ..
            } => assert_eq!(id, subscription),
            _ => panic!("expected the closed channel to leave"),
        }
        // As a crash would: the view's writer never closes it.
        std::mem::forget(node);
        drop(server);
        match until_server_stopped(&mut session).as_slice() {
            [
                Event::ChannelEnded {
                    id,
                    reason: ChannelEndReason::Disconnected,
                },
            ] => assert_eq!(*id, view),
            _ => panic!("expected the view to end ahead of the disconnect"),
        }

        let new_server = restart_with(&dir, external_clock_settings());
        register_status(&new_server);
        let _ch = named_channel(&new_server, "test-channel", b"again");
        // Retained before the reconnect: delivered as the catch-up.
        write_status_txn(&new_server, 7, 200);
        assert_reconnected(&mut session);
        write_status_txn(&new_server, 8, 200);

        let mut xids: HashMap<QueryId, Vec<u64>> = HashMap::new();
        let mut records = Vec::new();
        let mut joined = false;
        while xids.values().map(Vec::len).sum::<usize>() < 4 || records.is_empty() {
            match next_event(&mut session, deadline) {
                Event::QueryReady { id, m, past: false } => {
                    xids.entry(id).or_default().push(m.xid().get())
                }
                Event::ChannelJoined { id, name, .. } => {
                    assert_eq!(
                        (id, name.to_string().as_str()),
                        (subscription, "test-channel")
                    );
                    joined = true;
                }
                Event::ChannelReady {
                    id,
                    record,
                    past: false,
                } => {
                    assert!(joined, "the channel joins ahead of its records");
                    assert_eq!(id, subscription);
                    records.push(record.data().to_vec());
                }
                Event::PastComplete { id, .. } => panic!("PastComplete for the catch-up of {id:?}"),
                _ => panic!("unexpected event after the reconnect"),
            }
        }
        assert_eq!(xids[&live], [7, 8]);
        assert_eq!(xids[&past], [7, 8]);
        assert_eq!(records, [b"again".to_vec()]);
        assert!(session.channel_info(view).is_empty());

        let query = session
            .add_query("status".into(), QueryOptions::default())
            .unwrap();
        assert!(query.id() > past.id(), "query ids are not reused");
        let channel = session
            .subscribe_channel(&pattern("test-channel"), PAST_THEN_LIVE)
            .unwrap();
        assert!(channel.id() > view.id(), "channel ids are not reused");
    }

    /// `poll` returns `Ok(None)` only once its timeout has passed: the
    /// end of a reconnect's catch-up, which delivers nothing, does not
    /// end the call.
    #[test]
    fn poll_waits_out_its_timeout_across_a_catch_ups_end() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = LiveSession::new(connection).unwrap();
        session
            .add_query("status".into(), QueryOptions::default())
            .unwrap();
        drop(server);
        until_server_stopped(&mut session);
        let new_server = restart(&dir);
        register_status(&new_server);
        assert_reconnected(&mut session);

        let timeout = Duration::from_millis(300);
        let started = Instant::now();
        assert!(session.poll(Some(timeout)).unwrap().is_none());
        let waited = started.elapsed();
        assert!(waited >= timeout, "returned after {waited:?}");
    }

    /// Register a record type `name` holding a `u16`, and return its id.
    fn register_type(server: &Server, name: &str) -> RecordId {
        server
            .record_registry()
            .register(RecordSpec::new(name).format("%u16:code"))
            .unwrap();
        server.record_id(name)
    }

    /// A record type registered while the session drains a channel comes
    /// as `SchemaChanged`, ahead of the channel's record of it.
    #[test]
    fn a_late_type_is_announced_ahead_of_its_channel_record() {
        let (_dir, server, connection) = boot();
        let mut ch = named_channel(&server, "events", b"first");
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // Stop mid-drain, after the channel's first record.
        while !matches!(
            next_event(&mut session, deadline),
            Event::ChannelReady { .. }
        ) {}

        let late = register_type(&server, "late");
        ch.write(late, &7u16.to_le_bytes()).unwrap();
        match next_event(&mut session, deadline) {
            Event::SchemaChanged { added, schema, .. } => {
                assert_eq!(added, [late]);
                assert_eq!(
                    schema.record_type_by_id(late).map(|meta| meta.name()),
                    Some("late")
                );
            }
            _ => panic!("expected SchemaChanged ahead of the record"),
        }
        match next_event(&mut session, deadline) {
            Event::ChannelReady { record, .. } => assert_eq!(record.id(), late),
            _ => panic!("expected the late type's record"),
        }
    }

    /// A record type the schema took in by a refresh elsewhere, between
    /// two channel records, comes as `SchemaChanged` ahead of the second,
    /// a record of it whose type resolves without a miss.
    #[test]
    fn a_refresh_between_channel_records_announces_ahead_of_the_next() {
        let (_dir, server, connection) = boot();
        let mut ch = named_channel(&server, "events", b"first");
        let mut session = LiveSession::new(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // Stop mid-drain, after the channel's first record.
        while !matches!(
            next_event(&mut session, deadline),
            Event::ChannelReady { .. }
        ) {}

        let late = register_type(&server, "late");
        ch.write(late, &7u16.to_le_bytes()).unwrap();
        assert_eq!(session.connection().refresh_schema(), 1);
        match next_event(&mut session, deadline) {
            Event::SchemaChanged { added, .. } => assert_eq!(added, [late]),
            _ => panic!("expected SchemaChanged ahead of the record"),
        }
        match next_event(&mut session, deadline) {
            Event::ChannelReady { record, .. } => assert_eq!(record.id(), late),
            _ => panic!("expected the late type's record"),
        }
    }

    /// An export through a `SchemaChanged` holds the late type's schema
    /// and records, and an import delivers the records and no
    /// `SchemaChanged`: it has the part's whole schema from the start.
    #[test]
    fn an_import_of_a_grown_schema_delivers_its_records_and_no_change() {
        let (dir, server, connection) = boot();
        let mut session = Session::from_connection(connection).unwrap();
        session
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let path = dir.path().join("export.bin");
        session
            .export(std::fs::File::create(&path).unwrap(), "grown")
            .unwrap();

        let late = register_type(&server, "late");
        let mut ch = Channel::new(rand::random(), server.store().clone(), None).unwrap();
        ch.write(late, &7u16.to_le_bytes()).unwrap();
        ch.register(server.channel_registry().clone(), "events", None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut changed = false;
        loop {
            assert!(Instant::now() < deadline, "no record of the late type");
            match session.poll(Some(Duration::from_millis(200))).unwrap() {
                Some(Event::SchemaChanged { added, .. }) => {
                    assert_eq!(added, [late]);
                    changed = true;
                }
                Some(Event::ChannelReady { record, .. }) => {
                    assert!(changed, "SchemaChanged comes ahead of the record");
                    assert_eq!(record.id(), late);
                    break;
                }
                _ => {}
            }
        }
        session.end_export().unwrap();

        let mut import = Session::import(&path).unwrap();
        import
            .subscribe_channel(&pattern("events"), PAST_THEN_LIVE)
            .unwrap();
        let mut names = Vec::new();
        while !import.is_exhausted() {
            match import.poll(None).unwrap() {
                Some(Event::SchemaChanged { .. }) => panic!("an import delivers no SchemaChanged"),
                Some(Event::ChannelReady { record, .. }) => {
                    names.push(record.meta().name().to_string())
                }
                _ => {}
            }
        }
        assert_eq!(names, ["late"]);
    }

    /// A record type registered while `poll` waits comes as
    /// `SchemaChanged`, ahead of the first match holding a record of it.
    #[test]
    fn a_late_type_is_announced_ahead_of_its_match() {
        let (_dir, server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        session
            .add_query("*".into(), QueryOptions::default())
            .unwrap();
        assert!(matches!(
            session.poll(Some(Duration::ZERO)).unwrap(),
            Some(Event::SourceAdded { .. })
        ));

        std::thread::scope(|scope| {
            let logged = scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                let late = register_type(&server, "late");
                let mut tx = TransactionMut::new_root(
                    Xid::new(9).unwrap(),
                    0,
                    server.store().clone(),
                    server.query_registry().clone(),
                )
                .unwrap();
                tx.channel_mut().write(late, &7u16.to_le_bytes()).unwrap();
                late
            });
            let changed = session.poll(Some(Duration::from_secs(5))).unwrap();
            let late = logged.join().unwrap();
            match changed {
                Some(Event::SchemaChanged { added, .. }) => assert_eq!(added, [late]),
                _ => panic!("expected SchemaChanged ahead of the match"),
            }
            match session.poll(Some(Duration::from_secs(5))).unwrap() {
                Some(Event::QueryReady { m, .. }) => {
                    assert!(m.records().any(|record| record.id == late))
                }
                _ => panic!("expected the match"),
            }
        });
    }

    /// A record type registered with no record of it comes within
    /// `poll`'s timeout; library plumbing is left out, and alone makes no
    /// event.
    #[test]
    fn a_late_type_is_announced_without_a_record_and_plumbing_is_not() {
        let (_dir, server, connection) = boot();
        let mut session = LiveSession::new(connection).unwrap();
        let plumbing = |name: &str| {
            server
                .record_registry()
                .register(RecordSpec::new(name).format("%u16:code").internal())
                .unwrap();
        };
        plumbing("plumbing_a");
        assert!(
            session
                .poll(Some(Duration::from_millis(100)))
                .unwrap()
                .is_none(),
            "plumbing alone makes no event"
        );

        plumbing("plumbing_b");
        let late = register_type(&server, "late");
        match session.poll(Some(Duration::from_secs(1))).unwrap() {
            Some(Event::SchemaChanged { added, .. }) => assert_eq!(added, [late]),
            _ => panic!("expected SchemaChanged"),
        }
    }

    /// A reconnect announces none of the new server's types:
    /// `Reconnected` carries its schema whole.
    #[test]
    fn a_reconnect_announces_none_of_the_new_servers_types() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = LiveSession::new(connection).unwrap();
        session
            .add_query("status".into(), QueryOptions::default())
            .unwrap();
        drop(server);
        until_server_stopped(&mut session);
        let new_server = restart(&dir);
        register_status(&new_server);
        register_type(&new_server, "late");
        assert_reconnected(&mut session);
        assert!(
            session
                .poll(Some(Duration::from_millis(300)))
                .unwrap()
                .is_none()
        );
    }

    /// A query the new server's schema does not compile ends right after
    /// the reconnect, with its compile error, and the rest carry over.
    #[test]
    fn a_query_the_new_schema_does_not_compile_ends_at_the_reconnect() {
        let (dir, server, connection) = boot();
        register_status(&server);
        let ch = named_channel(&server, "test-channel", b"first");

        let mut session = LiveSession::new(connection).unwrap();
        let query = session
            .add_query("status".into(), QueryOptions::default())
            .unwrap();
        let channel = session
            .subscribe_channel(&pattern("test-channel"), PAST_THEN_LIVE)
            .unwrap();

        drop(ch);
        drop(server);
        until_server_stopped(&mut session);

        // No record type for the query.
        let new_server = restart(&dir);
        let _ch = named_channel(&new_server, "test-channel", b"again");
        assert_reconnected(&mut session);
        match session.poll(Some(Duration::ZERO)).unwrap() {
            Some(Event::QueryError {
                id,
                error: ClientError::Compile(_),
            }) => assert_eq!(id, query),
            _ => panic!("expected the query's compile error right after the reconnect"),
        }
        match session.poll(Some(Duration::ZERO)).unwrap() {
            Some(Event::SourceEnded { source, .. }) => assert_eq!(source.id(), query.id()),
            _ => panic!("expected the query's end"),
        }
        assert!(session.unregister_query(query).is_none(), "ended");

        let deadline = Instant::now() + Duration::from_secs(5);
        let (_, record) = next_channel_record(&mut session, deadline);
        assert_eq!(record.data(), b"again");
        assert_eq!(session.channel_info(channel).len(), 1);
    }

    /// A query unregistered while its cut-short `PastComplete` is still to
    /// be delivered gets none: its `SourceEnded` is the last event naming
    /// it.
    #[test]
    fn a_query_unregistered_at_the_disconnect_gets_no_past_complete() {
        let (_dir, server, connection) = boot_with(external_clock_settings());
        register_status(&server);
        for xid in 1..=3 {
            write_status_txn(&server, xid, 200);
        }
        let mut session = LiveSession::new(connection).unwrap();
        // One match per batch: holding the batches a client may leave
        // unacked holds back the rest of each replay.
        let first = session
            .add_query(
                "status".into(),
                past_options(ReplayMode::PastThenLive, Some(1)),
            )
            .unwrap();
        let second = session
            .add_query(
                "status".into(),
                past_options(ReplayMode::PastThenLive, Some(1)),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let held: Vec<Event> = (0..4).map(|_| next_event(&mut session, deadline)).collect();

        drop(server);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "no past cut short");
            if let Some(Event::PastComplete { id, .. }) =
                session.poll(Some(Duration::from_millis(50))).unwrap()
            {
                assert_eq!(id, first);
                break;
            }
        }
        assert!(Backend::unregister_query(&mut session, second));
        let mut after = Vec::new();
        while !after.iter().any(|line: &String| line.starts_with("ended")) {
            assert!(Instant::now() < deadline, "saw {after:?}");
            match session.poll(Some(Duration::from_millis(50))).unwrap() {
                Some(Event::PastComplete { id, .. }) => {
                    after.push(format!("past complete #{}", id.id()));
                }
                Some(Event::Disconnected { .. }) => after.push("disconnected".into()),
                Some(Event::SourceEnded { source, .. }) => {
                    after.push(format!("ended #{}", source.id()));
                }
                _ => {}
            }
        }
        assert_eq!(
            after,
            [
                "disconnected".to_string(),
                format!("ended #{}", second.id())
            ]
        );
        drop(held);
    }

    /// A reconnect that reaches the server instance the session read
    /// before, as after a disconnect with no reason recorded from a server
    /// still running, fails `poll` with `ClientError::Expelled` and leaves
    /// the session exhausted.
    #[test]
    fn a_reconnect_to_the_same_instance_is_expelled() {
        use crate::format::DisconnectReason;

        let (_dir, server, connection) = boot();
        register_status(&server);
        let mut session = LiveSession::new(connection).unwrap();
        session
            .add_query("status".into(), QueryOptions::default())
            .unwrap();
        // As if the server lost the connection's slot while running.
        let unrecorded = DisconnectInfo {
            reason: DisconnectReason::NotSet,
            message: None,
        };
        session.connection_mut().stage_disconnect(unrecorded);
        assert!(server.shutdown_connection(session.connection().connection_id()));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "no disconnect");
            if let Some(Event::Disconnected { info, .. }) =
                session.poll(Some(Duration::from_millis(50))).unwrap()
            {
                assert_eq!(info.reason, DisconnectReason::NotSet);
                break;
            }
        }
        assert!(!session.is_exhausted(), "the session reconnects");

        let error = loop {
            assert!(Instant::now() < deadline, "no reconnect");
            match session.poll(Some(Duration::from_millis(200))) {
                Ok(None | Some(Event::Waiting { .. })) => {}
                Ok(Some(_)) => panic!("expected the reconnect to fail"),
                Err(error) => break error,
            }
        };
        assert!(
            matches!(&error, ClientError::Expelled(info) if info.reason == DisconnectReason::NotSet),
            "{error}"
        );
        assert!(session.is_exhausted());
        assert!(matches!(session.poll(None), Ok(None)));
    }

    /// A reconnect whose handshake fails, here with a server of another
    /// protocol minor version, fails `poll` with `ClientError::Handshake`
    /// and leaves the session exhausted.
    #[test]
    fn a_reconnect_whose_handshake_fails_ends_the_session() {
        use crate::protocol::{Handshake, HandshakeError, PROTOCOL_VERSION_MINOR};
        use std::os::unix::net::UnixListener;

        let (dir, server, connection) = boot();
        register_status(&server);
        let mut session = LiveSession::new(connection).unwrap();
        session
            .add_query("status".into(), QueryOptions::default())
            .unwrap();
        drop(server);
        until_server_stopped(&mut session);

        let listener = UnixListener::bind(dir.path().join("listen")).unwrap();
        let greeting = Handshake {
            version_minor: PROTOCOL_VERSION_MINOR + 1,
            ..Handshake::new("test-server", None)
        };
        let greeter = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            writeln!(stream, "{greeting}").unwrap();
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let error = loop {
            assert!(Instant::now() < deadline, "no reconnect");
            match session.poll(Some(Duration::from_millis(200))) {
                Ok(None | Some(Event::Waiting { .. })) => {}
                Ok(Some(_)) => panic!("expected the reconnect to fail"),
                Err(error) => break error,
            }
        };
        assert!(
            matches!(
                error,
                ClientError::Handshake(HandshakeError::IncompatibleVersion)
            ),
            "{error}"
        );
        assert!(session.is_exhausted());
        assert!(matches!(session.poll(None), Ok(None)));
        greeter.join().unwrap();
    }

    /// A query in the middle of its replay when the server goes away:
    /// ahead of the disconnect `PastOnly` ends and `PastThenLive` gets
    /// its `PastComplete` cut short, and the catch-up reports none.
    #[test]
    fn an_unfinished_past_ends_or_is_cut_short_at_the_disconnect() {
        let (dir, server, connection) = boot_with(external_clock_settings());
        register_status(&server);
        for xid in 1..=3 {
            write_status_txn(&server, xid, 200);
        }

        let mut session = LiveSession::new(connection).unwrap();
        // One match per batch: holding the two batches a client may
        // leave unacked holds back the rest of the replay.
        let past_only = session
            .add_query("status".into(), past_options(ReplayMode::PastOnly, Some(1)))
            .unwrap();
        let past_then_live = session
            .add_query(
                "status".into(),
                past_options(ReplayMode::PastThenLive, Some(1)),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let held: Vec<Event> = (0..4).map(|_| next_event(&mut session, deadline)).collect();
        assert!(
            held.iter()
                .all(|e| matches!(e, Event::QueryReady { m, .. } if m.xid().get() <= 2))
        );

        drop(server);
        match until_server_stopped(&mut session).as_slice() {
            [
                Event::QueryError {
                    id: ended,
                    error: ClientError::Disconnected(_),
                },
                Event::PastComplete {
                    id: cut,
                    oldest: None,
                    cut_short: true,
                },
            ] => assert_eq!((*ended, *cut), (past_only, past_then_live)),
            _ => panic!("expected the endings of both pasts ahead of the disconnect"),
        }
        drop(held);

        let new_server = restart_with(&dir, external_clock_settings());
        register_status(&new_server);
        write_status_txn(&new_server, 7, 200);
        assert_reconnected(&mut session);

        match next_event(&mut session, deadline) {
            Event::QueryReady { id, m, past: false } => {
                assert_eq!((id, m.xid().get()), (past_then_live, 7))
            }
            _ => panic!("expected the catch-up"),
        }
        // Live: the catch-up's end of past lies between the two.
        write_status_txn(&new_server, 8, 200);
        match next_event(&mut session, deadline) {
            Event::QueryReady { id, m, past: false } => {
                assert_eq!((id, m.xid().get()), (past_then_live, 8))
            }
            _ => panic!("expected the live match, with no PastComplete ahead of it"),
        }
        assert!(session.unregister_query(past_only).is_none());
        assert!(!session.is_exhausted());
    }
}
