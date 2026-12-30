# Changelog

Notable changes per release, newest first. A released section is
headed `## <version> - <yyyymmdd>` and is also the release's notes on
GitHub. Changes to the C ABI and to the wire protocol or export format
are called out in the entries that make them.

## 0.7.0 - 20261230

- The crate is now `rusty-vessel`, imported as `rusty_vessel`. It was
  `vsl-rs` and `vsl_rs`. `vsl_record!` is now `rusty_vessel_record!`,
  and `vsl_counters!` is `rusty_vessel_counters!`. No old name is kept.
- The C library is renamed in full too, and its ABI major is now 3:
  `librusty_vessel_api.so.3`. `RUSTY_VESSEL_` replaces `VSL_RS_` on
  every function, type, constant and macro, the ones a `--log-include`
  or legacy header defines for generated code among them. Signatures
  and layouts are those of 0.6.1. No old name is kept. The compiler
  does not point out a `--log-include` header that still defines
  `VSL_RS_LOG_ENABLED` or the `VSL_RS_LOG_HOOK_` macros: generated code
  then uses its defaults, which log every record and call no hook.
- The C headers are `<rusty-vessel/rusty-vessel.h>` and
  `<rusty-vessel/rusty-vessel-net.h>`, and pkg-config's name for the
  library is `rusty-vessel`. The generator is `rusty-vessel-codegen`,
  and its `--legacy-include` defaults to `rusty-vessel-legacy.h`.
- What the generator writes is named the same way:
  `RUSTY_VESSEL_log_<module>_<record>` was `VSL_log_<module>_<record>`,
  and so for the `register`, `unbind`, `enum`, `ID` and `ENUM` names.
  The files are `rusty-vessel-<module>.c` and `.h`, which were
  `vsl-<module>.c` and `.h`, unless `--basename` names them.
- The generator refuses a basename whose header would clash with one of
  the library's, as the default one does for a module called `net`, or
  with the `--legacy-include` header.
- This repository no longer builds deb and rpm packages. `make install`
  installs the library, the headers, the pkg-config file, the generator,
  the crate's source and the demos. The crate's source goes under
  `share/rusty-vessel/`, and the generator under
  `libexec/rusty-vessel/`. `BUILDINFO` no longer has the `build-id` and
  `kind` lines, which described the package.
- Protocol version 3.0, up from 0.6.1's 2.5: a greeting starts with
  `RUSTY-VESSEL`. Clients and servers upgrade together: a peer from an
  earlier release is refused at the handshake.
- Export format version 7.0: a file starts with `RUSTY-VESSEL`. A file
  from an earlier release is refused as `ImportError::BadMagic`.
- What the library names itself follows: the default server name is
  `rusty-vessel-server`, the server's counter set `rusty_vessel`, and
  its shared memory `rusty-vessel`. The line a client prints when a
  tripwire aborts it starts with `rusty-vessel: tripwire: `.
- `RstOptions::default()`, and with it codegen's `--docs`, labels each
  record `rusty-vessel-record-<name>`. A manual that refers to the
  `vsl-record-` labels has to follow.
- Rusty Vessel is open source, licensed under either of the MIT license
  or the Apache License 2.0, at your option. The crate carries both
  license texts.
- A message that declares a string or byte vector longer than any
  message can carry is refused. It made the receiver allocate the
  declared length, so a client could abort the server's process with
  one short message.
- The limit of 64 nested parentheses and `not` operators in a query is
  enforced; it never was. An expression joined from several sources may
  nest 128 levels in all; one deeper than 256 ends the connection. A
  deep enough query overflowed the stack of the server's thread or of
  the thread that ended a transaction.
- A long chain of `and` or `or` takes no stack to evaluate, and
  `describe_query` lists its operands under one `AND` or `OR`.
- A regex may take at most 200 KiB compiled, down from the 10 MiB
  default of the `regex` crate, and a larger one is a compile error.
  Matching runs on the thread that ends a transaction, where a large
  one could take milliseconds per record. Large counted repetitions of
  Unicode classes are what this refuses: `^\w{1,255}$` is too large,
  `^[0-9A-Za-z_]{1,255}$` is not.
- `CompiledQuery::evaluate` takes no `EvalCtx`.
- No longer public: `bounds_check!` and the empty `macros` module.
- No longer public: the `query::compiled` and `query::matcher`
  modules (`CompiledQuery`, `CompiledQueryDisplay` and `TxnCtx` stay
  in `query`), `EvalCtx`, `StepOutcome`, `EvalSet`, `QueryRef`,
  `MAX_LEAVES_PER_QUERY`, `MAX_QUERIES_PER_BATCH`, `CompiledQuery`'s
  `begin`, `step` and `finish`, and `TxnCtx`'s fields.
- Builds with tokio-util 0.7.20, which a host's lock file may choose.

## 0.6.1 - 20261204

- A query's expression is evaluated only on a record that decides
  part of it, not after every record.
- `CompiledQuery::step` expects the same `txn` for every record of a
  walk, and a step after `Decided` returns `Continue` unless the
  record decides a leaf.

## 0.6.0 - 20261202

- The shared library's ABI major is now 2: `libvsl_rs_api.so.2`, and
  the library packages are `libvsl-rs2` and `vsl-rs-libs2`. The C ABI
  changes since 0.5.0 are marked as such below.
- Protocol version 2.5, up from 0.5.0's 2.2. Clients and servers
  upgrade together: a peer on another version is refused at the
  handshake.
- Export format version 6.0. A 5.x file is refused.
- The crates need Rust 1.98 and declare it as `rust-version`.
- Codegen emits `VSL_log_<module>_<record>_strands_split_ts` for each
  text record. It concatenates the parts as `_strands_ts` does, and
  splits the text at the first given separator as `_fmt_split_ts`
  does. The legacy one passes the parts whole to
  `VSL_RS_LEGACY_LOG_STRANDS` and ignores the separator.
- `Connection::connect`'s `timeout` and `VSL_RS_Session_connect`'s
  `timeout_ms` also bound the wait for room in the server's listen
  queue, which used to have no end.
- `RenderOptions::record_time` set to `RecordTime::Absolute` gives each
  record line its absolute time in place of its delta from its
  transaction's start. The C `RenderOptions` keeps deltas.
- `RenderOptions::record_identity` names the transaction on each of its
  record lines as `#xid`, after the time, as its header does;
  `render::TxnLine` gains `xid`. The C `RenderOptions` leaves it off.
- `NodeView::parent_xid` gives a transaction's parent from any node of
  its chain, not only from its first.
- `Renderer::render_visits` renders visits of a match as one tree, for a
  client rendering some of them.
- `RenderOptions::format` set to `RenderFormat::Json` renders events as
  JSON lines, as `render::json` describes. The C `RenderOptions` keeps
  rendering text.
- `RenderOptions::sources`, on by default, names the source an event
  came from as `source=N`, on a header and at the start of a notice
  about a source. The C `RenderOptions` keeps it on.
- `Renderer::render_visit` renders one visit of a match as
  `Event::QueryReady` renders each, with the past flag and the query it
  is given.
- `ClientError::Import` reports an import's file that is no export, is
  cut short or is malformed, with the `ImportError` as its source, where
  `ClientError::Io` did. A file that ends within its header is the new
  `ImportError::HeaderTruncated`, not an I/O error, and `BadMagic` says
  the file is not a vsl-rs export.
- Errors no longer repeat their source's message. `ClientError`'s
  `Handshake`, `Protocol`, `Io` and `Export`, `ConnectionError`'s
  `Handshake`, `Protocol` and `Io`, `RegistryError::Node`,
  `RegistrationError::Node` and `SpecError::Io` say what failed and
  give the wrapped error as their source. `VSL_RS_last_error`, a
  rendered `QueryError` and the server's logs carry the whole chain.
- A rendered transaction's `*` and `-` markers nest by its level less
  the rendered root's, so a transaction at its parent's level renders
  at its parent's depth. Past three, a marker shows the number, as
  `*4*` and `-4-`. `VisitItem::root_level` is the walk root's level.
- A transaction's level is the writer's to give: `TransactionMut::new_root`
  and `spawn_child`, `Channel::new_linked` and `LocalStore::new_node`
  take it, and a child is no longer one deeper than its parent unless
  given so. A standalone channel is at level 0. `TransactionMut::level`
  returns a `u8`. C ABI change: `VSL_RS_Log_open_root` and
  `VSL_RS_Log_open_child` take the level, and the new
  `VSL_RS_Log_level` reads a log's.
- `vsl_rs::VERSION` is the version of the vsl-rs crate.
- `QueryOptions::caseless` and `CompileOptions::caseless` compare `eq`
  and `ne` ignoring ASCII case and match `~` and `!~` ignoring Unicode
  case. `Session::compile_query` takes the `CompileOptions` to compile
  under.
- A `vsl_record!` text record has `write_fmt` and `write_fmt_split`,
  and their `_ts` forms, which render `format_args!` straight into the
  record as codegen's `_fmt_ts` and `_fmt_split_ts` do. The new
  `format::text_split` is the split both make.
- Codegen emits `VSL_log_<module>_<record>_fmt_split_ts` and
  `_vfmt_split_ts` for each text record. They format the whole text,
  as `_fmt_ts` does with an empty prefix and delimiter, and split it at
  the first given separator: the prefix is the 1 to 255 bytes before
  it, the delimiter the separator and the spaces and tabs after it. The
  legacy ones format the text whole and ignore the separator.
- A query's `[N]` on a text record counts words over the full text,
  prefix and delimiter included, unless the query gives a `:prefix`:
  `ReqHeader[1]` on `Host: example.com` is `Host:`, as in legacy VSL
  queries. With a `:prefix` it counts over the value, as before.
- The dev packages, `libvsl-rs-dev` and `vsl-rs-devel`, install the
  source of the vsl-rs crate, in the directory
  `pkg-config --variable=crate vsl-rs` names.
- `make build` writes the build tree's pkg-config file, now
  `vsl-rs-uninstalled.pc`, into the build directory. The `pc-local`
  targets are gone.
- `Render::render` takes a compiled query, or `None`, and renders only
  the records the query matches, each tested with
  `CompiledQuery::matches_record`.
- `TxnCtx::of_chain` gives the context a chain's records are evaluated
  in: the transaction's xid, level and start time.
- In C, `VSL_RS_Session_server_info` reads the server's info, as
  `VSL_RS_Session_server_name` reads its name.
- In C, the `Txt` `VSL_RS_Session_server_name` returns is valid until
  the next `VSL_RS_Session_poll` rather than until the session is
  closed.
- In C, `VSL_RS_Session_expect_server_name` is
  `Session::expect_server_name`. The new `VSL_RS_E_WRONG_SERVER_NAME`
  is what it returns for a server of another name, and what
  `VSL_RS_Session_poll` returns when the session ends at one.
- `VSL_RS_E_WRONG_SERVER` is now `VSL_RS_E_WRONG_INSTANCE`, its value
  unchanged: a record id from another server instance than the one
  written to.
- `Session::expect_server_name` has the session read only a server of
  a given name. It fails with the new `ClientError::WrongServer` when
  the server being read has another, and the session ends at a later
  server of another name, `Session::poll` failing with it; an import
  ends so at a part of another name.
- The new `ServerInfo` is what a server said in its greeting: protocol
  and format versions, library version, name and info.
  `Session::server_info` gives the server being read's, on an import
  the current part's, `Event::Reconnected` carries the new server's,
  and `Connection::server_info` gives it in place of the handshake.
  An export records it with each part.
- A server may send its info after its name in the handshake, free
  text the library does not interpret: `ServerSettings::info`, set in
  C with `VSL_RS_ServerSettings_set_info`. It is one to 256 printable
  ASCII characters or spaces, neither the first nor the last a space,
  as `ServerSettings::is_valid_info` tells.
- A server's name says which application's log it carries, and is one
  to 64 printable ASCII characters, no space, as
  `ServerSettings::is_valid_name` tells. `Server::new` and
  `Server::new_from_socket` refuse another, which used to fail every
  client's handshake, and `VSL_RS_ServerSettings_set_name` returns
  `VSL_RS_E_INVALID_ARG` for it.
- A reconnect whose handshake fails, as with a server of another
  protocol or format version, ends the session: `Session::poll` fails
  with `ClientError::Handshake`, and the session is exhausted. Each
  `poll` used to try again.
- `Server::registry` is now `Server::channel_registry`.
- `Connection::refresh_registry` and `RemoteStore::refresh_registry`
  are now `refresh_schema`, as `VSL_RS_Session_refresh_schema` is in C.
- `SchemaRegistry::generation`, `RemoteStore::generation` and
  `RecordTypeRegistry::generation` are gone. The new
  `SchemaRegistry::highest_record_id` and
  `RecordTypeRegistry::highest_record_id` give the highest record id:
  record ids are given out ascending, so the record types grow only by
  raising it.
- The new `Event::SchemaChanged` tells the record types the server
  registered after the session reached it, ahead of the first record
  of each, so a client binds them there. A session refreshes its
  schema as it opens, at each pass of `poll` and before each batch of
  matches. Only a live session delivers it, and an export skips it.
  In C, `VSL_RS_EVENT_SCHEMA_CHANGED` is new.
- C ABI change: `VSL_RS_Session_refresh_registry` is now
  `VSL_RS_Session_refresh_schema` and returns nothing, as the session
  refreshes its schema itself too. A later `VSL_RS_Session_poll`
  announces what a refresh found as `VSL_RS_EVENT_SCHEMA_CHANGED`.
- `Session::poll` returns `Ok(None)`, and `VSL_RS_Session_poll` writes
  `NULL`, only once the timeout has passed or the session is
  exhausted. A wake-up with nothing to deliver, such as the end of a
  reconnect's catch-up, used to end the call early.
- In C, the new `VSL_RS_Event_time_ms` reads when an event happened,
  for the kinds that carry a time.
- `ChannelRecord::level` gives the level of the channel a record came
  off. C ABI change: `VSL_RS_Record` gains `level`, the level of the
  record's source, the channel's or the matched transaction's.
- A session goes through its sources in id order: an import delivers a
  transaction's matches in the order of its queries' ids, which used
  to vary between runs. `QueryId` and `ChannelId` are ordered by
  number.
- A C program hosting a server no longer dies of `SIGPIPE` when a
  client closes a query while the server is writing a batch to it. The
  server thread blocks `SIGPIPE`.
- `FieldDescriptor::display` renders one field of a record under a
  specifier, as the record's display does.
- `VisitItem::as_view` gives a visit's chain as a `NodeView`.
- A record written under an id with no registered record type is
  refused with `NodeError::NotRegistered`, `VSL_RS_E_NOT_REGISTERED`
  from `VSL_RS_Log_reserve`. It used to be accepted, and panicked the
  server once a query read it.
- `NodeView::raw_records_chain` iterates a chain's records without
  resolving their metadata.
- `query::RecordStore` and `client::SchemaRegistry` are merged into
  `registry::SchemaRegistry`, whose `record_metas` is now
  `record_types`.
- `SchemaRegistry::record_type_by_id` and `record_type_by_name` look
  a record type up, the name ASCII case-insensitively as a query does.
- `RecordMeta::field` looks a field up by name, ASCII
  case-insensitively as a query does.
- `FieldDescriptor::render_into` appends a rendered field to a byte
  buffer: the bytes `FieldDescriptor::display` writes.
- `Server::new_from_socket` and `VSL_RS_Server_new_from_socket` take a
  socket the caller has called `listen` on and keep its listen queue
  length; a socket not listening is refused, except on macOS, which
  cannot tell. They used to call `listen` themselves with a queue of
  10.
- `Server::new` and `VSL_RS_Server_new` listen with the longest queue
  the system allows instead of 10.
- `client::Connector` connects to the server at a path, waiting while
  there is none or it has not accepted yet; `Connector::state` says
  what it waits for, as text through `Display`. `Connector::connect`
  waits up to a timeout, calling a closure with the state every 100 ms
  that can end the wait.
- `DisconnectInfo::server_stopped` tells a server that stopped from one
  that ended this connection and runs on.
- `Session::subscribe_channel` returns one `ChannelId` for the channels
  under the name: their `ChannelReady` events carry it, and
  `channel_fast_forward` and `LiveSession::unregister_channel` act on
  them all. `channel_info` moves from `LiveSession` to `Session` and
  returns the `(xid, level)` of each channel an id covers; an import
  gives the level the file declares. C ABI change:
  `VSL_RS_Session_subscribe_channel` writes the one id,
  `VSL_RS_Session_channel_info` takes the index of the channel to read,
  and `VSL_RS_U64List` is gone.
- `Connection::server_id` names the server instance a connection
  reached, the `ServerId` that `Server::server_id` returns.
- `Connection::connect` reports the server closing the connection
  during the handshake as an `UnexpectedEof` I/O error instead of
  `HandshakeError::InvalidHandshake`.
- The schema registry, channel handles, records and matches of a live
  session can be used after the session is dropped; they used to read
  unmapped memory and crash. What they read is current only while the
  connection is open; see `client::Event`.
- A closed connection's client-side record store is freed once nothing
  taken from it remains; it used to leak.
- A server accepts connections only from `Server::start_accepting` or
  `VSL_RS_Server_start_accepting` on; clients that connect earlier
  wait in the listen queue. Record types and channels registered
  before the call are there for a client's first request; later
  registrations reach clients as before.
- A connection ended by `Server::shutdown_connection` or
  `VSL_RS_Server_shutdown_connection` reports
  `DisconnectReason::ConnectionShutdown`; `Shutdown` now means the
  server shut down.
- A live session delivers its connection ending as the new
  `Event::Disconnected`, with the disconnect and when it found it,
  from `Session::poll`, and in C as a `VSL_RS_EVENT_DISCONNECTED`
  event from `VSL_RS_Session_poll`, after which the session reconnects
  or is exhausted, and `poll` then returns `Ok(None)`, in C `NULL`,
  where it used to fail with the disconnect; the new
  `Session::disconnect_info` gives it until a reconnect. Ahead of the
  event, a subscription's channels leave it and a view opened at a
  node ends with the new `Event::ChannelEnded`, both for
  `ChannelEndReason::Disconnected`, and a `PastOnly` query cut short
  ends with a `QueryError`; the other queries the disconnect closed
  no longer report one. A `PastThenLive` query cut short gets its
  `Event::PastComplete` there, with the new `cut_short` set, read in
  C with `VSL_RS_Event_past_cut_short`. C ABI change.
- After `Event::Disconnected`, `Session::poll` carries a live
  session's queries and channel subscriptions over to the next server
  instance at the path its connection was made to, unless turned off
  with `Session::set_reconnect`. It waits up to its timeout, the
  session's connector keeping its attempt for the next `poll`, and
  delivers the new `Event::Waiting` each time the connector's state
  changes. The new `Event::Reconnected`, with the server's id and
  schema and when it was reached, comes ahead of anything from it.
  Queries and subscriptions keep their ids, and queries catch up on
  the new server's retained past, reporting no `Event::PastComplete`;
  a query the new schema does not compile ends right after
  `Event::Reconnected`, with its `QueryError` and `SourceEnded`. A
  session that does not reconnect, with reconnecting off, nothing
  left to carry over, or a server that ended the connection and runs
  on, is exhausted after `Event::Disconnected`. Reaching the same
  server instance again fails `poll` with the new
  `ClientError::Expelled`. In C, `VSL_RS_EVENT_RECONNECTED` and
  `VSL_RS_EVENT_WAITING` are new, and `VSL_RS_Session_set_reconnect`
  turns reconnecting off.
- In C, `VSL_RS_Session_disconnect_message` tells the current
  connection's disconnect, and the `Txt` it returns is valid until the
  next call rather than until the session is closed.
- The C `VSL_RS_EventKind` gains `VSL_RS_EVENT_CHANNEL_ENDED`.
- `NodeView::is_first` is now `starts_chain`, true only for the first
  node a chain ever had, so a node found by index and xid tells whether
  its reference reaches every record of the chain. It used to be true
  for every node. `StoreView::is_first` and the `NodeHeader` field are
  renamed with it.
- `NodeView::is_tail`, `StoreView::is_tail`, the `NodeHeader` field
  and the export format's `FLAG_IS_TAIL_COMPLETE` are gone: nothing
  ever set them. The node header in shared memory changes with it.
- A transaction is closed before queries receive it, so the last node
  of a matched transaction's chain has `NodeView::ends_chain` set. It
  used to be set just after.
- `NodeView::is_last` is now `ends_chain`: true for the node a chain
  ends at once its writer has retired it. `StoreView::is_last` and
  the `NodeHeader` field are renamed with it.
- `ChannelHandle::is_ended` tells that the channel's writer closed it
  and every record has been read.
- The queries of a connection ended by `Server::shutdown_connection`
  report `ConnectionShutdown`. Their sockets could close before the
  reason was recorded, and they reported `NotSet`.
- A view opened at a node, with `LiveSession::add_channel_view`,
  ends with `Event::ChannelEnded` and the new
  `ChannelEndReason::Closed` once its writer closes it and every
  record has been delivered; in C, `VSL_RS_Session_add_channel_view`
  views end with `VSL_RS_EVENT_CHANNEL_ENDED`.
- `export_format::FLAG_IS_FIRST` and `FLAG_IS_LAST` are now
  `FLAG_STARTS_CHAIN` and `FLAG_ENDS_CHAIN`. An exported transaction's
  `FLAG_ENDS_CHAIN` is taken from its chain's last node; it was taken
  from the first, so a transaction spanning several nodes never had it.
- A channel registers in a category, with or without a label, a
  `channel::ChannelName`, and displays as `category(label)` or
  `category`; the `channel` module doc has the rules.
  `Channel::register` takes the category and an optional label and
  refuses invalid ones with `RegistryError::InvalidName`, and an xid
  already registered, in any category, with
  `RegistryError::DuplicateXid`. C ABI change:
  `VSL_RS_Log_register_name` is now `VSL_RS_Log_register_channel`,
  taking the category and a label or NULL, and refuses invalid ones with
  `VSL_RS_E_INVALID_ARG`.
- Channel categories and labels are ASCII case-insensitive, in
  registering, subscribing and importing.
- `list_channels`, on `Session` and `Connection`,
  lists the channels by category, as `channel::ChannelCategory`s, each
  category with its labels, each label once.
  `ChannelRegistry::list_names` is now `ChannelRegistry::list_channels`,
  listing likewise.
  `VSL_RS_Session_list_channels` lists the texts the channels display
  as, by category.
- `ChannelRegistry::for_each` is gone.
- `Channel::register` refuses a second name for a channel with
  `RegistryError::AlreadyRegistered`, and `VSL_RS_Log_register_channel`
  with `VSL_RS_E_ALREADY_EXISTS`. A second name used to be taken, and
  the first then kept the channel's records from being freed and
  outlived the channel.
- A record schema carries `internal`, which `RecordMeta::is_internal`
  reads. The registry's own record type and phantoms have it set.
- Each registration of a channel under a name gets a publication
  number, increasing per server, and a record on the server's channel
  publications, a built-in channel.
  `Connection::open_channel_publications` opens them as a
  `ChannelPublications`, whose `next_publication` reads them.
- `Connection::subscribe` takes a `channel::ChannelPattern`. It
  returns a `ChannelSnapshot`: the matching channels in publication
  order with their publication numbers, and the highest publication
  number assigned. Matching nothing is not an error.
  `Connection::acquire` takes a published channel by category and
  publication number.
- `Channel::register` fails with `RegistryError::Node`, and
  `VSL_RS_Log_register_channel` with `VSL_RS_E_NO_SPACE`, when the
  store has no room for the channel's publication record; the channel
  is not registered.
- `ChannelRegistry::new` takes the `RecordTypeRegistry` whose store it
  uses and returns a `Result`, failing when the store's nodes cannot
  hold the channel publication record of a category and a label of 255
  characters each.
  `ChannelRegistry` no longer implements `Default`.
- A server registers the internal record type `_channel_publication`
  before any other, so the first record type a producer registers gets
  id 3.
- A channel's records, and its `ChannelHandle`, are named as the
  channel was registered, on a live session and an import alike:
  `ChannelRecord::name` and `ChannelHandle::name` return a
  `channel::ChannelName`, which `Event::ChannelJoined` and
  `Event::ChannelLeft` carry too.
- A chain's reader no longer skips the records a writer committed to a
  node just before linking the next one. It did when it found the node
  drained right before the writer filled it: a channel's records, the
  client's record-type registry and the channel publications were read
  this way.
- `LiveSession::subscribe_channel_at` is now `add_channel_view`, and
  `Connection::open_channel_at` is `open_channel_view`. C ABI change:
  `VSL_RS_Session_subscribe_channel_at` is now
  `VSL_RS_Session_add_channel_view`.
- `Session::subscribe_channel` takes a `channel::ChannelPattern`, and
  the subscription follows it: each channel registered under a matching
  name, the ones registered at subscribing included, joins it with the
  new `Event::ChannelJoined`, and leaves it with the new
  `Event::ChannelLeft` after its last record, each with when the
  session saw it. Matching nothing is not an error. In C,
  `VSL_RS_Session_subscribe_channel` takes the pattern's text and
  refuses an invalid one with `VSL_RS_E_INVALID_ARG`, and the event kinds
  `VSL_RS_EVENT_CHANNEL_JOINED` and `VSL_RS_EVENT_CHANNEL_LEFT` are new.
- A reconnect subscribes each subscription's pattern on the new
  server. It no longer fails on a name the new server lacks.
- `ImportError::UnknownChannel` is gone.
- `LiveSession::register_channel` is now `register_channel_view` and
  registers a channel view, which ends with `Event::ChannelEnded`.
- An export file declares each channel it holds once, with its level:
  its header lists the channels the session holds as the export
  starts, and the new
  `export_format::TAG_CHANNEL` declares each later one ahead of its
  first record, chained from the header's new `first_channel_offset`.
  A declaration holds in every server's part. The file records no
  channel joining or leaving: an import delivers no `ChannelJoined` or
  `ChannelLeft`, and its subscription takes each channel the file
  declares whose name its pattern matches. Its `list_channels` lists
  every channel the file declares, from the header and the chain it
  reads on opening, a file cut short included.
  `ImportStore::channel_names` is gone.
- `ChannelRecord::xid` returns an `Xid` instead of an `Option<Xid>`.
- In C, `VSL_RS_Event_xid` also reads the xid of a `ChannelReady`,
  `ChannelJoined` or `ChannelLeft` event,
  `VSL_RS_Event_channel_category` and `VSL_RS_Event_channel_label` its
  channel's category and label, `VSL_RS_Event_level` a `ChannelReady`
  event's channel's level, and `VSL_RS_Event_end_reason` the reason of
  a `ChannelLeft` or `ChannelEnded` event.
- C ABI change: `VSL_RS_Record`'s `channel` is replaced by
  `channel_category` and `channel_label`, the category and label of the
  channel the record came off, and its `meta` is now `internal_meta`,
  next to the new `internal_channel`. Both are library internal.
- `channel::ChannelPattern` is a channel pattern, `category(glob,...)`,
  checked when made; its `matches` matches a `channel::ChannelName`
  against it, and `ChannelPattern::parse_list` parses a pattern list
  into its patterns, failing with its first part that is not one.
- An import session ignores a query's replay mode and reports no
  `Event::PastComplete`. It used to report one at the end of the file
  for each query opened with a past mode.
- `Session` is a struct over a live server or an export file, and the
  `Session` trait is gone. `Session::connect` connects through a
  `Connector`, `Session::from_connection` takes a connection made
  already, and `Session::import` opens a file; `LiveSession::new`,
  `ImportSession::open` and `ImportStore` are internal.
  `Session::live`, `live_mut` and `file` reach what only one kind has:
  `ImportSession` keeps `source_id`, `is_clean` and `was_truncated`,
  and the rest is reached through `Session`.
  `unregister_query` and `unregister_channel` are on `Session`, for an
  import too, and `schema_registry` is `schema`.
- `Session::export` writes what `Session::poll` delivers to an export
  file, until `Session::end_export` or the session is dropped; an
  import session exports what it yields. A write failing ends the
  export: `poll` returns it as the new `ClientError::Export` and keeps
  the event for the next call. The records of a channel view opened at
  a node are left out of the file; exporting one used to fail.
  `Exporter`, the `Export` trait, `ExportResult`, `SubscribedChannels`
  and `Session::subscribed_channels` are internal, and
  `ExportError::Client` is gone.
- An export file holds a part for each server the session read, so a
  session exporting reconnects too. `export_format::TAG_CONNECTED`
  starts a part, with its time, the server's id, and the root of the
  part's own registry tables, which the header no longer holds;
  `TAG_DISCONNECTED` ends one, with the disconnect and its time, and
  what the session delivers until the next part is written between
  the two, `Event::Waiting` as the new `TAG_WAITING` with its state
  and time. An import delivers the recorded `Event::Disconnected` and
  `Event::Reconnected`, at their times, and what came between them,
  reconnecting as a live session does by reading on to the file's
  next server and compiling the queries against its schema, and is
  exhausted at the file's end.
- `Session::subscribe_channel` takes the new `ChannelOptions`, whose
  `replay` mode works for channels as for queries. Under `Live`, the
  default, the channels registered at subscribing start at their live
  edge, and the ones registered later are read whole; under
  `PastThenLive`, every channel is read from its oldest retained
  record, as a subscription used to be. Under `PastOnly` the
  subscription takes the channels registered at subscribing, each up
  to where it stood then, where it leaves with the new
  `ChannelEndReason::PastComplete`, and the session retires it once
  the last has left, or at a disconnect. A subscription carried over a
  reconnect reads the new server's channels whole. C ABI change:
  `VSL_RS_Session_subscribe_channel` takes a `VSL_RS_ReplayMode`, and
  `VSL_RS_CHANNEL_END_PAST_COMPLETE` is new.
- `Event::QueryReady` and `Event::ChannelReady` carry `past`, set on
  what comes from the past the client asked for: a match delivered
  before its query's `Event::PastComplete`, a record already in its
  channel when `Session::subscribe_channel` found it, and everything
  an import delivers. In C, `VSL_RS_Event_past` reads it. The renderer
  shows it as `P` on a match's headers and a channel record's line, in
  a flag field now two columns wide, ahead of `T`; `render::TxnHeader`
  and `render::RecordLine` gain `past`, and the layout constants
  `FLAG_W`, `COL_TIME`, `TS_W` and `TXN_NAME_W` change, in C too.
- `Event::Dropped` comes after the matches of the batch that reported
  it, where the lost matches were, and carries the `time` the session
  read that batch, which its notice shows. It used to come ahead of
  the batch.
- A session numbers its queries, channel subscriptions and channel
  views from one counter, so no two of them share an id; queries used
  to be numbered apart from channels.
- The new `Event::SourceAdded` and `Event::SourceEnded` tell a
  session's queries, channel subscriptions and channel views joining
  and leaving it, as a `Source` with its id and what it reads: the
  first event naming the source and the last, once it is unregistered
  or retired, a view's after its `Event::ChannelEnded`. Unregistering
  a query stops the batch being drained for it, and a source
  unregistered while disconnected ends at once, after
  `Event::Disconnected`. A session is exhausted once it delivered its
  last source's end, an import too, which used to read on to the end
  of its file. In C, `VSL_RS_EVENT_SOURCE_ADDED` and
  `VSL_RS_EVENT_SOURCE_ENDED`, whose id `VSL_RS_Event_source_id`
  reads.
- Adding a query, channel subscription or channel view,
  `describe_query` and `list_channels` fail with
  `ClientError::Disconnected` from when the session found the
  connection ended, at the latest `Event::Disconnected`, until a
  reconnect, on an import too. Registering a query or channel handle
  opened on an earlier server fails with `ClientError::InvalidState`.
- Every notice the renderer shows about a source starts
  `source=<id>`, which used to be `query #<id>` or `channel #<id>`,
  a channel view's end reads `closed:`, and a channel joining or
  leaving shows its xid as `#<xid>`. A match rendered as its
  `Event::QueryReady` names its query on each header line, as
  `source=<id>` after `level=`; `render::TxnHeader` gains `source`.
- An export file records what captured it. Its header holds its
  generation, which `ImportSession::generation` reads: 1 for an export
  of a live session, one more than the imported file's for an export
  of an import. The new `export_format::TAG_CAPTURE_SOURCE` and
  `TAG_CAPTURE_ENDED` frames record the capture's sources, all but a
  channel view opened at a node: those open in what the session
  delivered as the export starts, then each `SourceAdded` and
  `SourceEnded` it delivers, and on an import the earlier captures'
  too. The new `TAG_DROPPED` frame records each `Event::Dropped`
  against its query, which used to be left out. An import delivers
  them as the new `Event::CaptureNote`, about the capture rather than
  its own sources, which renders as a notice, a drop as
  `CaptureNote::Dropped` and never as `Event::Dropped`; in C, as
  `VSL_RS_EVENT_CAPTURE_NOTE`, whose drop count
  `VSL_RS_Event_dropped_count` reads.

## 0.5.0 - 20261001

- Protocol 2.2. Clients and servers must be upgraded together: a 0.4.0
  peer, on protocol 2.0, is refused at the handshake.
- The shared library's ABI major is now 1: `libvsl_rs_api.so.1`, and
  the library packages are `libvsl-rs1` and `vsl-rs-libs1`. The
  client-side `VSL_RS_Session_add_query` and
  `VSL_RS_Session_describe_query` changed signature; the producer-side
  symbols are unchanged. The ABI major is independent of the release
  version: the real file is `libvsl_rs_api.so.<major>.<version>`, and
  pkg-config exposes the major as the `somajor` variable while
  `Version` stays the release version.
- `QueryOptions::strict_globs` holds every record type a glob selects
  to the match as if it were named exactly, so a type the match does
  not fit fails the compile instead of being skipped. `compile_with`
  takes it as `CompileOptions`.
- The C API gets `VSL_RS_QueryOptions`, an opaque handle with setters
  for `with_context`, `buffer_capacity`, `replay` and `strict_globs`.
  `VSL_RS_Session_add_query` and `VSL_RS_Session_describe_query` take
  it by pointer, NULL meaning the defaults, in place of their
  positional option arguments.
- `DescribeQuery` takes the same `QueryOptions` as `OpenQuery`.
  `Session::describe_query` and `Connection::describe_query` gain the
  parameter.
- A query reports the record types its globs matched but the match
  does not fit. `CompiledQuery::skipped` lists them with the pattern,
  the type, whether it was absent (no such field, no prefix field, a
  text record under a named selector) or unfit (the field is there but
  the operator, operand or prefix token does not apply), and a
  one-line reason; the compiled-query display prints them after the
  predicate, so `DescribeQuery` returns them. `QueryOpened` carries
  the count, kept on the client's query handle as `skipped_count`.
- A record-name glob may put `*` anywhere, any number of times:
  `http.*.header`, `*req*`, `a*b*c`. Runs of stars collapse to one, so
  `Req**` is `Req*`. The leading and trailing forms are unchanged.
- `*` with a `:prefix`, a field selector or a comparison expands over
  the listed record types only, as every other glob does; an unlisted
  type is reached by its exact name. A bare `*`, alone or with a
  meta-field selector, is unchanged: it is true of any record, as an
  empty query is.
- A glob in the record-name position skips record types the rest of
  the match does not fit, instead of failing on them:
  `http.*[status] > 300` compares the types whose `status` is numeric
  and never matches the rest. A record named exactly is still checked in
  full, and a glob that fits no type at all is an error naming each type
  and why. See §3.1 of `query-language.md` for the rules.
- A store's `record_types()` no longer returns library plumbing: the
  registry's own `_record_registry` type and the `_unknown_record_N`
  phantoms a client installs for ids it has no schema for. Both still
  resolve by id, so their records render as before. The query compiler
  used to expand `*` over the raw list, so `*[status] > 200` failed on
  `_record_registry` having no field `status` no matter what the caller
  had registered; the dump and export paths each carried their own copy
  of the exclusion, now removed. A bare `*`, alone or with a meta-field
  selector, now compiles against an empty registry, as its documented
  open-ended semantics imply; it used to depend on the plumbing type
  being there to match.
- Record names may contain dots: a name now matches
  `[A-Za-z_][A-Za-z0-9_.]*` (`http.req`, `backend.error`, `resp.2xx`), in
  `vsl_record!`, in TOML schemas and through `VSL_RS_RecordSpec_new`.
  The dot is an ordinary character with no grouping semantics. The query grammar
  accepts the dotted form in the tag position, so `http.req[status]`,
  `http.*` and `*.error` work as expected; field names are unchanged.
  Codegen derives its C symbols by replacing each dot with an
  underscore (`VSL_log_<module>_http_req`, `VSL_ID_<MODULE>_HTTP_REQ`)
  and rejects a schema where two records map to the same symbol. The
  generated X-macro record tables now invoke
  `VSL_RS_RECORD(sym, SYM, name, doc)`: the pasteable symbol columns
  come first and the record name follows as a string literal, so
  consumers that stringized the first argument should read the third
  instead.
- A `Channel` or `TransactionMut` built on `Server::store()` no longer
  segfaults when dropped after the `Server`. The node store now owns
  the shared segment's mapping, so the segment stays mapped for as
  long as any store handle, and therefore any node reference, exists.
  `LocalStore::new` and `new_with_limit` no longer take a borrowed
  block; `LocalStore::new_mapped` takes a mapping by value instead.
- An unquoted query operand now runs to the next whitespace or one of
  `# \ & | ( ) " '` instead of being limited to `[A-Za-z0-9+_.*-]`, so
  IPv6 addresses (`addr == ::1`), CIDR notation, `host:port` values,
  media types, URL paths and ISO-8601 timestamps
  (`[@time] > 2026-09-25T10:00:00Z`) can be written bare. Unquoted
  record prefixes are unchanged.
- IP address fields match CIDR blocks: `client[addr] == 10.0.0.0/8` or
  `!= 2001:db8::/32` compares the stored address under the prefix mask,
  at the same cost as an exact match.
- IP address fields take `==` and `!=` and no longer accept `eq` and
  `ne`. The comparison is on the parsed address, so `1.2.3.4` matched
  `::ffff:1.2.3.4` under `eq`, which is not the byte-exact equality `eq`
  means everywhere else. Ordering operators remain rejected.
- `VSL_RS_last_error` after a failed `VSL_RS_Server_new` or
  `VSL_RS_Server_new_from_socket` now carries the whole cause chain,
  such as the path and errno behind "Failed to open lock file", where
  before it held only the outermost context.
- FreeBSD and macOS are supported as development platforms and run in
  CI for pull requests. Linux remains the only shipping platform; other
  targets fail to compile. Two bugs surfaced on the way: the session
  poller could hang on kqueue after consuming a frame, and socket sends
  on macOS could raise `SIGPIPE` in a C host when a client hung up.
- Clients receive a read-only descriptor to the shared segment on every
  platform. On Linux the reopen goes through `/proc/self/fd`, so the
  server now refuses to start without `/proc` mounted.
- The client's first frame on a query socket is now a hello, sent as
  soon as it holds the socket's fd, with acks following as before. The
  server keeps a reference to the client end of the socketpair until
  the hello arrives, and writes nothing on the socket before it. The
  fd reaches the client as `SCM_RIGHTS` ancillary data on the control
  connection, and on some kernels (XNU among them) closing the
  sender's last reference while the fd is still in flight can tear the
  socket down and drop what the server had already queued on it, which
  surfaced as a spurious disconnect on a fresh query. An ack before
  the hello, or a second hello, is a protocol violation and closes the
  connection.
- A session now notices that the server is gone even when it holds
  only channel subscriptions. Channels read shared memory and have no
  socket to fail, so a consumer that had retired all its queries kept
  polling a dead server indefinitely. The session poller now watches
  the connection's control socket, which is silent while idle and so
  only becomes readable when the server closes the session, drains the
  frames and records the server managed to write, and then fails
  `poll` with `Disconnected` and the recorded reason; `is_exhausted`
  turns true once that has been reported.
- `Connection::check_disconnect` probes the control socket on demand,
  so a consumer can ask whether the server is still there after any
  error.
  `VSL_RS_Session_disconnect_message` uses it and so answers after a
  query-level failure too, where before it only knew about failures on
  the control channel.

## 0.4.0 - 20260908

- Diagnostics callback: `VSL_RS_set_diag_callback` routes the library's
  log output to an embedder-supplied function at a chosen severity.
  Without it the library is silent, which is how a query stream the
  server had to tear down went unreported. The delivery task now logs
  its own faults as warnings, reports a panicked subtask as an error,
  and the accept loop logs a failed accept instead of dropping it.
- Query stream frames are no longer capped at the control channel's
  4 KiB. A batch at the default capacity could exceed that under load,
  which killed the delivery task: live queries saw the socket close as
  a spurious "server exited", past-replay queries hung. The query
  socket now carries frames up to 8 MiB from the server, while acks
  from the client stay under 4 KiB.
- Query delivery is now correctly bound by the client's acks: the server
  holds at most two unacked batches per query, one on the wire and one
  as the client's active set, and drains the next only when one is
  acked. A client that stops acking pins those two batches plus one
  accumulation buffer, where matches beyond the capacity are dropped,
  instead of everything the kernel socket buffer would take.
- A fault in a query's delivery closes the client's connection with the
  reason in the disconnect slot, as a protocol violation on the control
  channel already did: a malformed ack reads as `ProtocolViolation`, a
  server-side failure as `InternalError`, each naming the query. The
  client no longer reports such a close as the server having exited. A
  client closing its own query is not a fault and leaves the connection
  untouched.

## 0.3.0 - 20260903

- Server statistics counters in the VSC style: a fixed set declared in
  the Rust sources, described by vsctool-compatible JSON from
  `VSL_RS_Counters_json`, sized by `VSL_RS_Counters_size`, and placed in
  caller memory via `VSL_RS_ServerSettings_set_counter_area` so varnishd
  can publish them from a `VRT_VSC_Alloc` segment.
- Record counters: records and payload bytes logged, tallied per node
  and added when it retires; oversized rejections; and truncated records,
  reported by the writer that cut them (`VSL_RS_Log_note_truncated` for
  codegen-emitted C).
- A generic read side for counter sets: the `CounterSet` trait with
  by-name lookup, iteration and `Snapshot`, whose `since` separates
  counter growth from gauge levels and which renders as a text table or
  serializes as the description with values. `Server::counter_set()`
  hands out the server's set behind the trait.

## 0.2.2 - 20260901

- The rpm library package is named vsl-rs-libs0, carrying the library
  ABI major the way the deb package name already does, so an ABI break
  becomes a new, co-installable package on both formats.

## 0.2.1 - 20260901

- The deb library package carries a shlibs entry and the rpm library
  package provides its soname, so downstream package builds linking
  libvsl_rs_api resolve their generated dependencies.

## 0.2.0 - 20260901

- Packages are signed, and the rpm signatures are verified as part of
  the build.

## 0.1.0 - 20260830

- First release of the library, tools and C API, with deb and rpm
  packages for x86_64 and aarch64.
