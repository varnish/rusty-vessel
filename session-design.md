# Reading the log from a server or a file

Design draft, 2026-11-03. One session type that reads the log live
from a server or from an export file, and carries a client across
servers going away, with the same calls and the same events either
way.

A client reads through a `LiveSession` or an `ImportSession`, held
behind the `Session` trait. `Session::reconnect` takes a `Connection`,
which an import cannot have. The server going away is an error from
`poll`, which an import cannot reproduce. An export file holds one
server's records, so a client exporting cannot reconnect. The client
hands each event to the exporter, and the file is whole only if it
hands over every one.

The requirements:

- **R1 — Import ≡ live.** The same calls, the same events in the same
  order, and so the same client loop, whether the log comes from a
  server or from a file. Channels joining and leaving a subscription,
  and the schema growing, are the exceptions: they are the live
  session's. A file holds only the channels' records (D5), and an
  import has each part's whole schema from the part's start (B13).
- **R2 — The client rebinds.** A client may bind expressions of its
  own to the schema, by record id. At each new server it must bind
  them again before that server's records arrive: at `Reconnected`,
  which comes ahead of them (B3). As the schema grows, it binds the
  types gained before their records arrive: at `SchemaChanged`, which
  comes ahead of them (B13).
- **R3 — Policy stays with the client:** whether to reconnect, how long
  to wait, what to do while waiting. The library never waits on its
  own, only inside `connect` and `poll`, up to their timeout.
- **R4 — One file across reconnects.** An export holds every server
  the session read, and an import replays them as the live session
  delivered them.
- **R5 — Fail early.** A schema not to the client's taste, or a query
  that does not compile, shows before the first event.
- **R6 — The file does not depend on the client.** An export is whole
  whatever the client does with the events.

This supersedes `reconnect-design.md` A1, A5 and E3, the disconnect as
an error in A2, and the exception in D3; the rest carries over
(section C below).

Amended 2026-11-06: the session reconnects by itself, in `poll`,
unless the client turns that off (C). This supersedes
`reconnect-design.md` A2, and its B4 for a query that does not
compile on the new server, which ends on its own instead of failing
the reconnect.

Amended 2026-11-09: a file records what the session delivers between
`Disconnected` and `Reconnected`, `Waiting` among it, between its
parts (E4), and an import replays it as it reads on; a source
unregistered while disconnected ends at once (B11); and `poll` on a
session exhausted after `Disconnected` returns `Ok(None)` rather than
failing, `disconnect_info` giving why (B1, C2).

Amended 2026-11-10: a file declares each channel once and records no
channel joining or leaving (E6); an import's subscriptions take the
file's channels by their names, and it delivers no `ChannelJoined` or
`ChannelLeft` (D5). This supersedes `channel-subscription-design.md`
E1–E3, and narrows R1.

Amended 2026-11-13: a write failing ends the export, and `poll`
returns the error and puts the event back at the front of the
backend's queue, an event not yet delivered like any other there (E3).
An export started then starts on what the session delivered (E5), and
unregistering a source drops its events from the queue, whatever put
them there (B11). C turns reconnecting on and off as Rust does, with
`RUSTY_VESSEL_Session_set_reconnect` (G). A file declares a channel with its
level, and an import reports it (D5, E4, E6); a record gives its
source's level, in C too (G). C reads a `ChannelReady` event's channel
off the event as it does a `ChannelJoined`'s, and every event's time
(G).

Amended 2026-11-16: `poll` returns `Ok(None)` only once its timeout
has passed or the session is exhausted (A7). The schema growing within
one server shows as `SchemaChanged`, ahead of the first record of a
type it gained; only a live session delivers it. C gets it as an event
kind, and `RUSTY_VESSEL_Session_refresh_registry` becomes
`RUSTY_VESSEL_Session_refresh_schema`, returning nothing (R1, R2, B4, B13,
F, G).

Amended 2026-11-17: a server may send free text, its info, after its
name. A session gives what the server it reads said of itself in its
greeting, and a file records it with each part. A client may have the
session read only a server of a given name; the session then ends at
a server of another, as at the same instance (A4, C4, E4, I), in C
too (G). A reconnect whose handshake fails ends the session too,
rather than trying again (C4).

## A. Shape

- **A1 — One concrete `Session`.** A public struct around a private
  trait object, one implementation for a live server and one for a
  file:

  ```rust
  pub struct Session(Box<dyn Backend>);

  trait Backend {
      fn poll(&mut self, timeout: Option<Duration>) -> Result<Option<Event>>;
      fn schema(&self) -> Rc<dyn SchemaRegistry>;
      fn set_reconnect(&mut self, reconnect: bool);
      // ...
  }
  ```

  The two implementations stay separate types with their own state,
  dispatched through the vtable from one client loop. The wrapper
  gives what a trait object cannot: a plain type name, constructors,
  and generic conveniences (`impl Into<QueryExpr>`, `impl FnMut`) that
  convert before the call. The trait is private, so the set of kinds
  is the library's. The public `Session` trait goes.
- **A2 — The session owns its connection.** A live session holds its
  socket and a `Connector` of its own, to the path and under the
  client name its connection was made with; a file session holds the
  file. Reconnecting moves that connection to the next server: the
  one the connector reaches next, or the file's next. No connection
  crosses the API, so none can be of the wrong kind.
- **A3 — Opening is connecting.**

  ```rust
  impl Session {
      /// Connect through `connector`, waiting up to `timeout` (forever
      /// on `None`) and calling `wait` every 100 ms while there is no
      /// server. `Ok(None)` if `wait` breaks, `ClientError::Timeout` if
      /// `timeout` passes first; either way `connector` keeps its
      /// attempt for the next call.
      pub fn connect(
          connector: &mut Connector,
          timeout: Option<Duration>,
          wait: impl FnMut(ConnectorState) -> ControlFlow<()>,
      ) -> Result<Option<Session>>;

      /// A session over `connection`, made already.
      pub fn from_connection(connection: Connection) -> Result<Session>;

      /// Open the export file at `path`.
      pub fn import(path: impl AsRef<Path>) -> Result<Session>;
  }
  ```

  A session returned is connected and has its server's schema: a live
  one at least the record types registered before `start_accepting`,
  a file its first server's. Queries compile in `add_query`. A client
  binds its own expressions before its loop and fails there (R5).
- **A4 — The rest of the API is as today, on both kinds:** `add_query`,
  `subscribe_channel`, unregistering, `describe_query`,
  `compile_query`, `list_channels`, `channel_info`,
  `channel_fast_forward`, `poll`, `is_exhausted`, and `schema` (today
  `schema_registry`), the schema of the server being read. New are
  `disconnect_info` (B1), and `server_info` and `expect_server_name`
  (I).
- **A5 — Kind-specific extras stay off `Session`.** What only a live
  server offers (channel views at a node, registering a `QueryHandle`,
  the `Connection`) and what only a file records (its source id,
  whether it is clean or truncated, its generation, H1) stay on the
  two implementation types. `Session::live`, `Session::live_mut` and
  `Session::file` return them for a session of that kind, `None` for
  the other.
- **A6 — One id space.** A session's sources are its queries, channel
  subscriptions and channel views. It numbers them from one counter,
  from 1, and never reuses an id, across reconnects too. `QueryId` and
  `ChannelId` stay distinct types, but no two sources share a number.
  An import numbers the same calls the same way.
- **A7 — `poll`'s timeout.** `poll` returns `Ok(None)` only once its
  timeout has passed, or at once on a session exhausted after
  `Disconnected`. A pass that
  finds nothing to deliver before then, after a spurious wake-up or a
  reconnect's catch-up ending, starts again, draining the channels
  before it waits.

## B. Events

- **B1 — `Event::Disconnected { info: DisconnectInfo, time:
  SystemTime }`.** The connection to the server ended, and nothing
  more comes from it. The event marks the point in the stream, for
  sinks and for a file to record. After it the session reconnects
  (C), or is exhausted, and `poll` returns `Ok(None)` (C2). Until
  `Reconnected`, `disconnect_info` gives it, and a call that needs the
  server fails with `ClientError::Disconnected` (C6).
- **B2 — Endings come before `Disconnected`.** When the connection ends
  the session delivers what it ends, then `Disconnected`:
  `ChannelLeft { reason: Disconnected }` for each channel of a
  subscription, `ChannelEnded { reason: Disconnected }` for each
  view, and on a live session `QueryError` for each `PastOnly` query
  that had not completed, `SourceEnded` (B11) for each view and each
  `PastOnly` query and subscription, and `PastComplete` cut short (B8)
  for each `PastThenLive` query that had not. Every join gets a leave,
  and on a live session every `PastThenLive` query one `PastComplete`,
  whether or not the session reconnects. `ChannelEndReason::ServerWentAway` is
  `Disconnected`, since a server that ended the connection may still
  be running.
- **B3 — `Event::Reconnected { server: ServerId, server_info:
  Rc<ServerInfo>, schema: Rc<dyn SchemaRegistry>, time: SystemTime
  }`.** The session reached a new server and carried its sources over
  (C). It comes ahead of anything from the new server, so a client
  rebinds there, to `schema` (R2). `server_info` is what the server
  said in its greeting (I3). The first server has no such event:
  opening the session connected it (A3).
- **B4 — What a client sees, per server:**

  ```
  (opening the session, or Reconnected)
    QueryError / SourceEnded                            a query the new schema does not compile
    ... the server's events ...
    SchemaChanged                                       among them, ahead of a late type's first record
    ChannelLeft / ChannelEnded /                        what its going away ends
    QueryError(PastOnly) / SourceEnded(view, PastOnly) /
    PastComplete(cut short)
  Disconnected
    Waiting                                             while there is no next server
    SourceEnded                                         unregistered while disconnected
  ```

  After `Disconnected` the session reconnects or is exhausted (C).
- **B5 — `Event` stays exhaustive** (`reconnect-design.md` E2); a
  client's `match` names each new variant.
- **B6 — Times.** `Disconnected` carries when the session found the
  connection ended, `Reconnected` when the reconnect succeeded. A file
  records them (E4), so an import delivers the times the live session
  did, and the renderer shows them.
- **B7 — Channel times.** `ChannelJoined { .., time }` carries when
  the subscription found the channel, at subscribing or at a later
  poll. `ChannelLeft { .., time }` carries when the session found the
  channel read to the end, or, when the connection ending made it
  leave, the disconnect's time. A file records neither (E6), and an
  import delivers neither (D5).
- **B8 — A past cut short.** `Event::PastComplete { id, oldest,
  cut_short }`. `cut_short` is `true` on the one the session delivers
  at a disconnect (B2), whose `oldest` is `None`, and `false` on one
  that ends a replay the server finished. The renderer shows it.
- **B9 — The past.** `Event::QueryReady { id, m, past }` and
  `Event::ChannelReady { id, record, past }` say whether what they
  deliver comes from the past the client asked for. A query opened
  with a past mode delivers its matches as past until its
  `PastComplete` (B8), and a `Live` query none; a catch-up comes after
  the `PastComplete` (B2) and is not past. A channel record is past when
  it lies before its member's mark (`channel-subscription-design.md`
  H5). An import delivers every match and record as past, and the file
  records nothing for it. The renderer shows a past event as `P` in a
  gutter column of its own, beside the truncation flag `T`, on a
  match's header lines and on a channel record's line.
- **B10 — A drop's place and time.** `Event::Dropped { id, count,
  time }` comes after the matches of the batch that reported it,
  where the lost matches were: the server drops only while the
  query's buffer is full. `time` is when the session read the batch.
- **B11 — The session's sources.** `Event::SourceAdded { source:
  Source, time: SystemTime }` and `Event::SourceEnded { source: Source,
  time: SystemTime }` tell a source (A6) joining and leaving the
  session.

  ```rust
  pub enum Source {
      Query { id: QueryId, text: Rc<str>, with_context: bool },
      Subscription { id: ChannelId, text: Rc<str> },
      View { id: ChannelId, name: Option<ChannelName>, xid: Xid },
  }
  ```

  `text` is a query's expression or a subscription's pattern (H6); a
  view names its channel, `name` `None` for one opened at a node, which
  no export records (H2). `SourceAdded` comes ahead of every other
  event naming the source, and `SourceEnded` is the last, when the
  client unregisters the source or the session retires it: after the
  `QueryError` that closes a query, after a `PastOnly` query's
  `PastComplete`, after a `PastOnly` subscription's last leave, at its
  past's end or at a disconnect (B2), and after a view's
  `ChannelEnded`. Unregistering a source drops every event naming it
  that the session has not delivered but its `SourceAdded`, and
  unregistering a query stops the batch being drained for it. `time`
  is when the source was added, unregistered or retired. A source
  unregistered while disconnected (B1) ends at once: its `SourceEnded`
  comes after `Disconnected`, behind what is queued, and a file
  records it between the parts (E4). A session is exhausted once its
  last source's end is delivered. An import tells its own sources the
  same way.

  The renderer shows them as notices at their time: `source=N added:
  query "<text>"`, with `(context)` after a context query's text,
  `source=N added: subscription "<pattern>"`, `source=N added: view
  "<channel>"`, and each as `ended`. Every notice about a source starts
  `source=N`: a query's `closed: <error>`, `end of past …` and
  `dropped <count> transaction(s)`, a subscription's `joined: …` and
  `left: …`, and a channel view's end, `closed: <reason>`. A match
  rendered as its `QueryReady` names its query on each of its header
  lines, as `source=N` after `level=`:
  `<< level=1 source=1 MATCHED >>`. A `Match` rendered on its own does
  not, as it shows no `P` (B9). `render::TxnHeader` gains `source`.
- **B12 — `Event::Waiting { state: ConnectorState, time: SystemTime
  }`.** A live session reconnecting has no server yet, and its
  connector is in `state`, never `Idle`. `poll` delivers one each time
  the state changes, as soon as it does (C3). It names no source, so a
  file records it as it is (E4), and an import delivers it where the
  file has it, at its recorded time. The renderer shows it as a
  notice, `waiting: <state>`.
- **B13 — `Event::SchemaChanged { added: Vec<RecordId>, schema:
  Rc<dyn SchemaRegistry>, time: SystemTime }`.** The server registered
  record types after the session reached it, and the session's schema
  gained them. `added` lists them, ascending, each one
  `schema.record_type_by_id` gives: the library's internal types and
  phantoms, ids met in a record before their registration, are left
  out, and a growth that gains no other type makes no event. `schema`
  is the one `Session::schema` returns, grown in place. `time` is when
  the session found the growth.

  It comes ahead of every record of a type in `added`, a channel's or
  a match's, so a client binds the new types there (R2). A type's
  registration is in the registry channel before any record of it is
  logged, and the session checks:

  - after reading each channel record, which resolves its type and
    drains the registry channel on a miss, ahead of its
    `ChannelReady`;
  - before a batch's first `QueryReady`, refreshing the schema: a
    match's records resolve their types only as the client reads them;
  - at the start of each pass of `poll`, refreshing the schema, so a
    growth shows within `poll`'s timeout though no record of the new
    types comes.

  A check compares the schema's highest record id with the one the
  session last took in, the one it opened with or `Reconnected`
  carried, then the last check's, and announces the types above it.
  Record ids are given out ascending, so the schema grows only by
  raising it. A refresh elsewhere, the exporter's, `dump_schema`'s or
  the client's own, shows at the next check. The session announces
  nothing between `Disconnected` and `Reconnected`, which carries the
  new server's schema whole.

  Only a live session delivers it. An import loads each part's schema
  whole at the part's start (D4), so a part's schema never grows; the
  exporter skips the event, and a file records nothing for it. The
  renderer shows it as a notice, `schema: added <name>, <name>`.

## C. Reconnecting

```rust
impl Session {
    /// Whether the session reconnects after `Event::Disconnected`; on
    /// until turned off.
    pub fn set_reconnect(&mut self, reconnect: bool);
}
```

- **C1 — The session reconnects in `poll`.** Once it delivered
  `Disconnected`, each `poll` works towards the next server, and
  delivers `Reconnected` once the session carried its sources over to
  it. The session reads the setting at each `poll`, so a client turns
  it off at `Disconnected` to stop there.
- **C2 — When it does not.** A session that does not reconnect is
  exhausted after `Disconnected`, and its `poll` returns `Ok(None)`
  without waiting; the client's loop ends on `is_exhausted`, and
  `disconnect_info` says why (F). It does not reconnect with
  reconnecting off; when the disconnect says the server ended this
  connection and runs on (`server_stopped()` false), on a file the
  disconnect it recorded; and when nothing is left to carry over, no
  queries and no subscriptions. A client with only `PastOnly` queries
  has nothing left on a live session once they ended (B2), so it
  needs no case of its own; a file ignores the replay mode (D2) and
  reads on.
- **C3 — Waiting.** A live session waits through its connector up to
  `poll`'s `timeout`, as it waits for data: `Ok(None)` if the timeout
  passes, and the connector keeps its attempt for the next `poll`, so
  a short timeout tries once per pass of the client's loop. `poll`
  delivers `Waiting` (B12) as the connector's state changes. A file
  never waits: it reads on, through what it recorded between the
  parts, to the next server's part.
- **C4 — Rebuilding** (`reconnect-design.md` A3). The session reaches
  the new server and refuses it if it is the same instance (A4
  there), or, expecting a server name, if it has another (I4): `poll`
  fails with `ClientError::Expelled` or `ClientError::WrongServer`,
  and the session is exhausted. A handshake the session cannot
  complete, `ClientError::Handshake`, a server of another protocol or
  format version among them, ends it the same way. Otherwise it opens
  every query against
  the new schema and subscribes every pattern, and only then replaces
  the old state and queues `Reconnected`. A query that does not
  compile against the new schema does not carry over: right after
  `Reconnected` come its `QueryError`, with the compile error, and its
  `SourceEnded`. Any
  other failure leaves the session as it was, still disconnected:
  `poll` returns the error, and the next `poll` tries again. A
  `QueryHandle` or `ChannelHandle` records the server it was opened
  on, and `register_query` and `register_channel_view` refuse one from
  an earlier server with `ClientError::InvalidState`.
- **C5 — What carries over**, as `reconnect-design.md` B, C and D:
  queries keep their ids and, live, catch up on the new server's
  retained past, with no `PastComplete` (B2); subscriptions keep their
  ids and follow their patterns; views do not carry over; ids are
  never reused.
- **C6 — Calls while disconnected.** From when the session found the
  connection ended, at the latest `Disconnected`, until `Reconnected`,
  and for good once it is exhausted:
  - a call that needs the server fails with
    `ClientError::Disconnected`, on both kinds: `add_query`,
    `subscribe_channel`, `describe_query` and `list_channels`, and on
    a live session `register_query`, `register_channel_view` and
    `add_channel_view`. The session checks, without reaching the
    socket, and an import refuses them as a live session does;
  - a call on the session's own state answers from it:
    `unregister_query` and `unregister_channel` (B11), `channel_info`,
    `channel_fast_forward`, `is_exhausted`, `disconnect_info`,
    `export` and `end_export` (E5);
  - `schema` and `compile_query` answer with the last server's
    schema; a client rebinds at `Reconnected` (R2).

## D. A file

- **D1 — The file replays the stream.** It records each `Disconnected`
  and `Reconnected` where the live session delivered them, and what it
  delivered between them; the import yields them at the same points,
  and reconnecting moves it to the next server's part: that server's
  schema, the queries compiled against it.
- **D2 — The replay mode has no effect on a file** (`replay-design.md`
  E5, amended 2026-11-03): a query sees the file from where it was
  added, and every query carries over a reconnect.
- **D3 — The end of a file.** One whose live run stopped after a
  disconnect ends with `Disconnected` and what came after it: the
  import, reconnecting, reads on to the file's end, where it is
  exhausted, as the live session was. One whose run stopped while
  connected is exhausted at its end.
- **D4 — Reading a part** (E4). At `TAG_CONNECTED` the import loads that
  part's tables, and at `TAG_DISCONNECTED` delivers `Disconnected`.
  Reconnecting reads on, delivering what the file recorded between
  the parts. At the next `TAG_CONNECTED` it loads that part, compiles
  the queries against it, ending one that does not compile (C4),
  keeps the subscriptions and the channels they took (D5), and
  delivers `Reconnected`. The import keeps each query's expression for
  this.
- **D5 — Channels in a file** (E6). An import's subscription takes
  each channel the file declares whose name its pattern matches: the
  declarations the import has when it subscribes, and each later one
  as the import reads it. The match is made once per channel and
  subscription; a record goes by its channel id to the subscriptions
  that took the channel, as `ChannelReady`. An import delivers no
  `ChannelJoined` or `ChannelLeft`. It reads the header's channels and
  walks the chain of later declarations when it opens the file, and
  takes a declaration the chain does not reach, in a file cut short,
  as it reads it. `list_channels` lists
  every channel the file declares, `channel_info` a subscription's
  channels at their declared levels, and `channel_fast_forward` does
  nothing. A record gives its channel's declared level, as a live
  one gives its channel's (`ChannelRecord::level`).

## E. Export

- **E1 — The session writes the export.**

  ```rust
  impl Session {
      /// Write what `poll` delivers from here on to `writer` as an
      /// export file.
      pub fn export(
          &mut self,
          writer: impl Write + Seek + 'static,
          source_id: &str,
      ) -> Result<()>;

      /// Write the export's end, mark it clean, and return its stats.
      pub fn end_export(&mut self) -> Result<ExportStats>;
  }
  ```

  `poll` writes each event before returning it, whatever the client
  does with it. The file's start comes from the session: its sources
  (H2), the channels it holds, and the server it reads with that
  server's schema (E4). One export at a time, else
  `ClientError::InvalidState`, as for `end_export` without one.
  `Session` writes it around the backend's `poll`, so on both kinds:
  an import exports what it yields. A channel view opened at a node
  has no name, and its records are left out. `Exporter`, the `Export`
  trait and `Session::subscribed_channels` become internal.
- **E2 — Server parts.** `Disconnected` is written as
  `TAG_DISCONNECTED`, ending the server's part of the file;
  `Reconnected` as `TAG_CONNECTED`, starting the next with registry
  tables of its own, so record ids resolve per part. What the session
  delivers between the two is written between the parts. A channel's
  declaration holds in every part (E6). The other events are written
  or skipped as today.
- **E3 — Ending.** The exporter writes through a buffer, so frames
  reach the file in batches. A write failing ends the export, losing
  the frames buffered since the last batch that reached the file,
  which reads as truncated from there. `poll` returns the error, as
  `ClientError::Export`, and puts the event back at the front of the
  backend's queue: the next `poll` delivers it, writing it to a new
  export if the client started one. Dropping the session ends the
  export as `end_export` does, ignoring a failure; the file is marked
  clean last, so one that failed to end reads as truncated.
- **E4 — Format.** A file is a sequence of server parts.

  ```text
  header:  MAGIC | MAJOR | MINOR | SENTINEL | clean | reserved | start_ms |
           first_frame_offset | first_channel_offset | source_id |
           generation | channels
  body:    part+ END
  part:    TAG_CONNECTED  frames...
           [TAG_DISCONNECTED  (notes | TAG_WAITING | TAG_CHANNEL)...]
  ```

  - `TAG_CONNECTED` (0x07): `timestamp_ms (u64) | server_id (u32) |
    first_table_offset (u64) | protocol_major (u32) | protocol_minor
    (u32) | format_version (u32) | library_version | name | info`, each
    string `u16 len + bytes`, `info` empty for none. Starts a part
    and roots its chain of registry tables: `first_table_offset` is 0
    until the part's first table is written, then patched. The
    header's `first_table_offset` moves here. `timestamp_ms` is when
    the part starts: the reconnect's time, or the export's start in
    the first part. The fields after `first_table_offset` are the
    server's `ServerInfo` (I3); a reader ignores bytes after `info`.
  - `TAG_DISCONNECTED` (0x08): `timestamp_ms (u64) | reason (u8) |
    message (u16 len + bytes, empty for none)`. Ends a part with the
    `DisconnectInfo`, its `DisconnectReason` as the byte; a byte the
    reader does not know reads as `DisconnectReason::Unknown`. The
    last part may end with one (D3).
  - Record ids in `TAG_TXN_TREE` and `TAG_CHANNEL_RECORD` frames
    resolve against the current part's tables. A part's chain points
    strictly forward, within the part. A link past the end of a file
    cut short ends its chain, a part's tables' or the channel
    declarations'.
  - The body starts with `TAG_CONNECTED`, and a later one follows a
    `TAG_DISCONNECTED`. Between a `TAG_DISCONNECTED` and the next
    `TAG_CONNECTED` or `END` come only frames that need no part's
    tables: the capture's notes, `TAG_WAITING` and `TAG_CHANNEL`. A
    frame there that needs a part, a record, a schema, a registry table
    or a `TAG_DISCONNECTED`, is an invalid frame; a tag the reader does
    not know is skipped by its length, there as anywhere.
  - `TAG_WAITING` (0x0C): `timestamp_ms (u64) | state (u8)`, B12's
    event, `state` 1 for `NoSocket`, 2 for `NotListening`, 3 for
    `QueueFull`, 4 for `Queued` and 5 for `Closed`; any other byte is
    an invalid frame. It comes only between parts.
  - The header's `channels` list the channels the session holds when
    the export starts, each `channel_id (u32) | xid (u64) | level (u8)
    | category | label`, after a `u32` count.
  - `TAG_CHANNEL` (0x05): `next_channel_offset (u64) | channel_id
    (u32) | xid (u64) | level (u8) | category | label`, E6's
    declaration of a later channel, the label empty for none. The header's
    `first_channel_offset` roots the file's chain of them, and each
    one's `next_channel_offset` links the next: 0 until that is
    written, then patched, strictly forward and across the parts. A
    `TAG_CHANNEL_RECORD` names a channel the file declares; one naming
    none is an invalid frame. `TAG_CHANNEL_JOINED`, `TAG_CHANNEL_LEFT`
    (0x06) and its `LEFT_*` reasons go.
  - The header's `generation (u16)` (H1) takes the place of the
    subscriptions' patterns, which are sources now (H2).
  - The capture's notes (H): `TAG_CAPTURE_SOURCE` (0x09):
    `timestamp_ms (u64) | generation (u16) | id (u64) | kind (u8) |
    text (u16 len + bytes)`, `kind` 0 for a query, 1 for a query with
    context, 2 for a subscription, 3 for a channel view;
    `TAG_CAPTURE_ENDED` (0x0A): `timestamp_ms | generation | id`;
    `TAG_DROPPED` (0x0B): `timestamp_ms | generation | id | count
    (u64)`. `(generation, id)` names the source an earlier
    `TAG_CAPTURE_SOURCE` declared, in any part, and a drop's a query; a
    frame naming none is an invalid frame.
  - The frame header, `TAG_SCHEMA_BODY`, `TAG_REGISTRY_TABLE`,
    `TAG_TXN_TREE`, `TAG_CHANNEL_RECORD`, `TAG_END` and the clean flag
    are as before.
- **E5 — Where an export starts.** An export may start anywhere in the
  session's stream, so the exporter keeps the rules of E4: started
  while the session is disconnected, `Disconnected` delivered, it ends
  the first part at once with `TAG_DISCONNECTED`, so every later part
  follows a disconnect. It takes the backend's current server and the
  disconnect the session delivered, which a live session and an
  import alike can tell. A `Reconnected` always finds the file's part
  ended: one the session had not delivered when the export started,
  put back by a failed write, follows the disconnect it had.
- **E6 — Channels, once.** The file declares each channel it holds,
  by name and xid, with its level, under a file id its records carry:
  in the header the ones the session holds through its subscriptions
  and named views when the export starts, and each later one before
  its first record. Channels are keyed by `(name, xid)`, and a
  declaration holds in every part: a later server's channel of the
  same name and xid has the same one. The file records no channel
  joining or leaving a subscription: the exporter skips
  `ChannelJoined`, `ChannelLeft` and `ChannelEnded`, so how the
  exporting session's sources share a channel leaves no trace but the
  records (`channel-subscription-design.md` E4).

## F. A client loop

```rust
let mut session = match &args.import {
    Some(path) => Session::import(path)?,
    None => Session::connect(&mut Connector::new(&socket, NAME), args.timeout, &mut waiting)?
        .context("stopped while waiting for the log")?,
};
let mut plan = Plan::bind(&spec, &*session.schema())?;
session.add_query(query, options)?;
if let Some(path) = &args.export {
    session.export(File::create(path)?, SOURCE_ID)?;
}

while !session.is_exhausted() && !stopped() {
    run_tasks();
    let Some(event) = session.poll(Some(TICK))? else {
        continue;
    };
    match event {
        Event::Disconnected { info, .. } => note!("lost the log: {info}"),
        Event::Waiting { state, .. } => note!("waiting: {state}"),
        Event::Reconnected { schema, .. } => plan = Plan::bind(&spec, &*schema)?,
        Event::SchemaChanged { schema, .. } => plan = Plan::bind(&spec, &*schema)?,
        Event::QueryReady { m, .. } => log(&plan, &m),
        // ...
    }
}
if let Some(info) = session.disconnect_info()
    && !info.server_stopped()
{
    bail!("the server ended the connection: {info}");
}
```

`waiting` is the client's, for opening only: it reports the connector
state, does what the client does between attempts, and breaks on a
stop signal. The loop runs `run_tasks` on every pass, disconnected
too: each `poll` waits for data or for the next server for up to
`TICK`, and the loop checks its stop signal between passes. It
rebinds at `Reconnected`, ahead of the new server's records, and at
`SchemaChanged`, ahead of the new types' records (R2). A
client that stops at a disconnect calls `set_reconnect(false)`. The
loop reads a file the same way; there nothing waits. The loop is the
same exporting or not. `poll` does not tell the end, so the loop
tests `is_exhausted`; after it, `disconnect_info` tells a run that
ended at a disconnect, and why.

## G. C

- `RUSTY_VESSEL_Session` wraps a `Session`.
- `RUSTY_VESSEL_Session_poll` reports the connection ending as a
  `RUSTY_VESSEL_EVENT_DISCONNECTED` event, then reconnects as `poll` does
  (C), or once the session is exhausted writes no event;
  `RUSTY_VESSEL_Session_disconnect_message` says why. C ABI change.
- `RUSTY_VESSEL_EVENT_RECONNECTED` and `RUSTY_VESSEL_EVENT_WAITING` are
  B3's and B12's events, and `RUSTY_VESSEL_Event_render` shows them.
- `RUSTY_VESSEL_Session_set_reconnect` is `Session::set_reconnect` (C1, C2):

  ```c
  void RUSTY_VESSEL_Session_set_reconnect(RUSTY_VESSEL_Session *session,
                                          bool reconnect);
  ```

  Reconnecting is on until turned off, and `RUSTY_VESSEL_Session_poll` reads
  the setting at each call. A C client stops at a disconnect by
  turning it off, at the latest at `RUSTY_VESSEL_EVENT_DISCONNECTED`: the
  session is then exhausted, and `RUSTY_VESSEL_Session_poll` writes no
  event. A deadline is
  the client's (R3): it times the wait from the disconnect, and turns
  reconnecting off when it passes. A new symbol, not an ABI change.
- `RUSTY_VESSEL_Session_expect_server_name` is `Session::expect_server_name`
  (I4):

  ```c
  RUSTY_VESSEL_Error
  RUSTY_VESSEL_Session_expect_server_name(RUSTY_VESSEL_Session *session,
                                          const char *name);
  ```

  It returns `RUSTY_VESSEL_E_INVALID_ARG` for a `NULL` or non-UTF-8 `name`,
  and `RUSTY_VESSEL_E_WRONG_SERVER_NAME` when the server being read has
  another name; `RUSTY_VESSEL_Session_poll` returns
  `RUSTY_VESSEL_E_WRONG_SERVER_NAME` when the session ends at a server of
  another name. Neither populates `RUSTY_VESSEL_last_error`. A new symbol
  and error code, not an ABI change.
- `RUSTY_VESSEL_Session_server_info` reads the info of the server being read
  (I2, I3), as `RUSTY_VESSEL_Session_server_name` reads its name, the empty
  `Txt` for none. The `Txt` either returns is valid until the next
  `RUSTY_VESSEL_Session_poll`, which may reconnect, or until the session is
  closed. A new symbol, not an ABI change.
- `RUSTY_VESSEL_Record` gains `level (uint8_t)` after `xid`: the level of
  the record's source, the channel's for a channel record and the
  transaction's for a match's. C ABI change.
- `RUSTY_VESSEL_Event_xid`, `RUSTY_VESSEL_Event_channel_category`,
  `RUSTY_VESSEL_Event_channel_label` and `RUSTY_VESSEL_Event_level` read a
  `ChannelReady` event's channel, from its record, as the first three
  do a `ChannelJoined`'s or a `ChannelLeft`'s. A channel view's record
  has no name, so the category and label are empty.
- `RUSTY_VESSEL_Event_time_ms` reads an event's `time`, milliseconds since
  the Unix epoch, and is `0` for a kind without one:

  ```c
  uint64_t RUSTY_VESSEL_Event_time_ms(RUSTY_VESSEL_Event *event);
  ```

  A `QueryReady`'s or `ChannelReady`'s records carry their own
  timestamps. A new symbol, not an ABI change.
- `RUSTY_VESSEL_Event_past_cut_short` reads B8's `cut_short`, as
  `RUSTY_VESSEL_Event_past_oldest` reads `oldest`.
- `RUSTY_VESSEL_Event_past` reads B9's `past` for `QueryReady` and
  `ChannelReady`, and is `false` for every other kind.
- `RUSTY_VESSEL_EVENT_SOURCE_ADDED` and
  `RUSTY_VESSEL_EVENT_SOURCE_ENDED` are B11's events;
  `RUSTY_VESSEL_Event_source_id` reads the source's id, and
  `RUSTY_VESSEL_Event_render` shows them.
- `RUSTY_VESSEL_EVENT_CAPTURE_NOTE` is H4's event.
  `RUSTY_VESSEL_Event_render` shows it, and
  `RUSTY_VESSEL_Event_dropped_count` reads a drop note's count, as a
  `Dropped`'s.
- `RUSTY_VESSEL_EVENT_SCHEMA_CHANGED` is B13's event;
  `RUSTY_VESSEL_Event_render` shows it, and `RUSTY_VESSEL_Event_time_ms`
  reads its time. C reads a record's type by its name
  (`RUSTY_VESSEL_Record_name`), so it has nothing to rebind; a C client
  adds there a query that failed for naming a type not registered yet.
- `RUSTY_VESSEL_Session_refresh_registry` becomes
  `RUSTY_VESSEL_Session_refresh_schema`, which returns nothing:

  ```c
  void RUSTY_VESSEL_Session_refresh_schema(RUSTY_VESSEL_Session *session);
  ```

  It refreshes the session's schema, as `session.schema().refresh()`
  does: `RUSTY_VESSEL_Session_compile_query` after it knows every type the
  server registered by then, and a later `RUSTY_VESSEL_Session_poll`
  announces the ones it found, ahead of any record of them (B13). It returns no count, as a poll
  takes types in too. C ABI change.

## H. The capture

An export records what captured it, and an import tells it as notes:
about the capture, not about the importing session.

- **H1 — Generations.** A file's generation is 1 when a live session
  exported it, and G+1 when an import of a generation-G file did. The
  header records it, and `ImportSession::generation` reads it. Each
  note carries the generation that recorded it, so generation 1 is
  always the capture from a server.
- **H2 — Sources.** The exporting session's sources (A6) are the
  capture's, except a channel view opened at a node, which has no name
  and whose records the file leaves out (E1). An export starts with
  the sources open in what `poll` has delivered, added and not yet
  ended: the session's own, and on an import the earlier generations'
  too. After that it records each `SourceAdded` and `SourceEnded`,
  with the file's generation, and each `CaptureNote`, with the note's,
  as `poll` delivers it.
- **H3 — Drops.** The file records each `Dropped` (B10) against its
  query. Only generation 1 has drops: an import drops nothing.
- **H4 — `Event::CaptureNote { generation: u16, time: SystemTime,
  note: CaptureNote }`.** An import delivers one for each note in the
  file, at its place; a live session never does, and an import
  delivers no `Dropped`.

  ```rust
  pub enum CaptureNote {
      SourceAdded(CaptureSource),
      SourceEnded(CaptureSource),
      Dropped { query: CaptureSource, count: u64 },
  }

  pub struct CaptureSource {
      pub kind: SourceKind, // Query { with_context }, Subscription or View
      pub id: u64,          // the capturing session's id
      pub text: Rc<str>,    // the expression, pattern or channel
  }
  ```

  `id` is a plain number: it names the capturing session's source, not
  a `QueryId` or `ChannelId` of the importing one.
- **H5 — Rendering.** A note renders as a notice at its time, B11's
  for the same event prefixed `capture G: `: `capture G: source=N
  added: query "<text>"`, `capture G: source=N dropped <count>
  transaction(s)`.
- **H6 — Text.** A query's text is its leaves' text joined by `and`,
  `or` and `not`, with parentheses, and without the leaves' source
  names; a subscription's is its pattern; a view's is its channel's
  name, or `#<xid>` for one opened at a node, as its records show it.
  Each holds printable ASCII and spaces only: each run of whitespace
  becomes one space, any other character `?`, and it is cut to 65535
  bytes. An import maps a file's text the same way.

## I. The server's greeting

A server greets each client with its handshake line: the protocol and
record format versions, its library's version, its name and its info.
A client written against one application's schema reads the log of
that application only.

- **I1 — A server's name says which application's log it carries.**
  It is `ServerSettings::name`, sent in the handshake: one to 64
  printable ASCII characters, no space. A server given another fails
  to start, and `RUSTY_VESSEL_ServerSettings_set_name` refuses it with
  `RUSTY_VESSEL_E_INVALID_ARG`. The default, `rusty-vessel-server`, names no
  application.
- **I2 — A server's info** is `ServerSettings::info`, free text it
  sends after its name, none by default, which the library does not
  interpret: one to 256 printable ASCII characters or spaces, neither
  the first nor the last a space. A server given another fails to
  start, and `RUSTY_VESSEL_ServerSettings_set_info` refuses it with
  `RUSTY_VESSEL_E_INVALID_ARG`; `NULL` sets none. The caps keep a greeting
  within the 1024 bytes a client reads of it.
- **I3 — `ServerInfo`** is what a server said in its greeting:

  ```rust
  pub struct ServerInfo {
      pub protocol_major: u32,
      pub protocol_minor: u32,
      pub format_version: u32,
      pub library_version: String,
      pub name: String,
      pub info: Option<String>,
  }
  ```

  `Session::server_info` gives the one of the server the session
  reads: live, its connection's, and the last server's while
  disconnected (C6); on an import, the current part's, which its
  `TAG_CONNECTED` records (E4). At `Reconnected` it is the new
  server's, which the event carries (B3). `Connection::server_info`
  gives it too, in place of the crate's handshake type.
- **I4 — Expecting a name.**

  ```rust
  impl Session {
      /// Set the server name the session expects to `name`.
      pub fn expect_server_name(&mut self, name: &str) -> Result<()>;
  }
  ```

  It fails with `ClientError::WrongServer { name, expected }`, and
  sets nothing, when the server the session reads has another name.
  From then on the session ends at a server of another name as it
  does at the same instance (C4): `poll` fails with `WrongServer`, no
  `Reconnected` comes, and the session is exhausted. An import ends
  so at a part of another name. A client calls it right after
  opening, before adding a source, on either kind.

## Known gaps / deferred

- Nothing wakes a `poll` waiting on the server when a type is
  registered (B13): a client polling without a timeout hears of the
  schema growing only with the next data. The protocol has no message
  for it.
- C accessors for a source's kind and text, for a capture note's
  fields past a drop's count, for a `Waiting` event's connector
  state, for a disconnect's reason and for a reconnect's server, which
  C reads only as the rendered notice.
- A channel record's line names its channel, not its subscription:
  two subscriptions sharing a channel deliver its records as lines
  alike.
- A record two of the exporting session's sources deliver is written
  twice, as is a match two of its queries share; an import delivers
  each as often as the file has it.
- An import cannot tell which of the exporting session's sources held
  a channel, nor when the channel joined or left one; the capture's
  notes name the sources (H2).
