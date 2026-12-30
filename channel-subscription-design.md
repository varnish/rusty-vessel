# Channel subscriptions

Design summary, 2026-10-30. Makes a channel subscription follow
a name pattern for as long as it exists, instead of holding the
channels that were registered when it was made.

A subscription took the channels registered under a name at the
moment of subscribing, and nothing after. Two cases failed:

- After a restart, a client reconnects as soon as the new server
  accepts, and the channels it subscribed to may not be registered
  yet. `reconnect` failed on the missing name.
- A channel registered under a name the client already subscribed to
  went unnoticed.

The design adds a built-in channel on which the server publishes every
registered channel. A subscription is the channels a snapshot found, plus
the publications that match it, minus the channels that ended.

This supersedes, for channel subscriptions, B4 of
`reconnect-design.md`. Views opened at a node are unchanged.

## A. Channel publications

- **A1 — A built-in channel.** The server writes the channel
  publications on a built-in channel; a client opens it with
  `OpenChannelPublications`, which offers its head. It is not
  registered under a name, so no pattern reaches it.
- **A2 — Publications.** Each registration of a channel under a name
  gets a publication number, increasing per server instance. Under the
  registry's write lock the server inserts the channel into the
  registry and appends the record `{ publication, name, xid, idx }`.
  `name` is spelled as registered. `idx` is the channel's head at
  publication: a value for debugging, not an address to acquire, since
  the head moves on.
- **A3 — Retention.** The channel has a bounded backlog. A client that
  opened it pins only what it has not read. A session holds it from its
  first pattern subscription until its last is unregistered, and reads
  it every poll cycle.
- **A4 — No unpublishing.** A channel's end is the end of its chain
  (`ends_chain`); nothing is published for it.
- **A5 — The record type.** Publication records are of the record type
  `_channel_publication`, registered like any other, so its schema
  reaches clients on the registry channel. It is internal: queries,
  globs, schema listings and exports never see it. A client resolves
  its fields when it opens the channel.

## B. Subscriptions

- **B1 — A subscription is a name pattern** (C3). It holds the channels
  registered under names it matches, while they are registered.
- **B2 — The snapshot.** `Subscribe { pattern }` returns the matching
  channels, each with its publication number and an adoption offer for
  its current head, and `published_through`, the highest publication
  number assigned. Both are taken under the registry's lock.
- **B3 — Growth.** A subscription acts on publications whose name it
  matches and whose publication number is above its
  `published_through`. Each is acquired with `Acquire { name,
  publication }`, which returns the channel's current head, or nothing
  when the channel has been closed since. Records at or below the mark
  are in the snapshot or were closed before it, so no record is acted
  on twice. Channel publications opened before the `Subscribe` include
  every record above the mark, so the session's one cursor on them
  needs no positioning.
- **B4 — Culling.** A member whose chain ended and that has been read to
  the end leaves the subscription, at the end of a drain pass.
- **B5 — The contract.** A member is read from the oldest record its
  channel retains when acquired. A channel closed before the session
  acquires it is not delivered. Records a bounded backlog let go of
  before acquisition are lost to a late client, as to any reader that
  starts then.
- **B6 — Lifetime.** Matching nothing is not an error, on a live
  session or an import. A subscription never ends by itself; the
  client unregisters it.
- **B7 — Identity.** Members are keyed by publication number. A channel
  registered again with a closed channel's name and xid is a new
  member.
- **B8 — Views are unchanged.** A view opened at a node follows that
  chain and ends with `ChannelEnded`.

## C. Names and patterns

- **C1 — Characters.** A channel name matches `[A-Za-z_][A-Za-z0-9_.-]*`
  and is at most 255 characters long, checked at registration:
  `InvalidName` in Rust, `RUSTY_VESSEL_E_INVALID_ARG` from
  `RUSTY_VESSEL_Log_register_name`. A name with `-` does not parse in
  the query grammar.
- **C2 — Case.** Identity and matching are ASCII case-insensitive. The
  registry keys on the lowercased name.
- **C3 — Patterns.** The query's glob syntax: `*` anywhere, any number
  of times, runs collapsed; a bare `*` matches every channel. One
  pattern per subscription. The matcher moves out of `query/` into a
  module that queries, the server's snapshot and the session's
  publication filter share. The public `channel::ChannelPattern` checks
  a pattern and matches names with it; `Connection::subscribe` and
  `Session::subscribe_channel` take one.

## D. Events

- **D1 — Membership events.** `Event::ChannelJoined { id, name, xid }`
  and `Event::ChannelLeft { id, name, xid, reason: ChannelEndReason }`.
  `id` is the subscription's; `name` and `xid` tell its members apart.
- **D2 — Order.** For each member: `ChannelJoined`, its `ChannelReady`
  records, `ChannelLeft`. Each `ChannelJoined` is matched by one
  `ChannelLeft`, unless the client unregisters the subscription.
- **D3 — The starting set** is announced with `ChannelJoined` on the
  polls after subscribing.
- **D4 — Reconnect.** `reconnect` queues `ChannelLeft { reason:
  ServerWentAway }` for every member still held, delivered ahead of
  anything from the new connection, and subscribes each pattern on the
  new server; its members join as they are found. `reconnect` no
  longer fails on a name the new server lacks.
- **D5 — C.** `EventKind` gains `ChannelJoined` and `ChannelLeft`.
  `RUSTY_VESSEL_Event_xid`, `RUSTY_VESSEL_Event_channel_name` and
  `RUSTY_VESSEL_Event_end_reason` read their xid, name and reason.

## E. Export and import

E1–E3, and what G13, H8 and H9 say of joins and leaves in a file, are
superseded by `session-design.md` D5 and E6 (amended 2026-11-10): a
file declares each channel once and records no joining or leaving.

- **E1 — Frames.** `TAG_CHANNEL_JOINED { channel_id: u32, xid: u64,
  name }`: the channel is in the file under `channel_id` from here.
  `TAG_CHANNEL_LEFT { channel_id: u32, reason: u8 }`: it left.
  `TAG_CHANNEL_RECORD` carries a `u32` `channel_id`, widened from
  `u16`. A file never reuses a channel id.
- **E2 — Writing.** The header records the channels the exporting
  session holds at construction: the file's channels at its start.
  Its subscriptions are the capture's sources (`session-design.md`
  H2). After that, the exporter writes a join when it first sees a
  channel, on a `ChannelJoined` event or a record of a channel not in
  the file, and a leave on `ChannelLeft`. Channels are keyed by
  `(name, xid)`.
- **E3 — Reading.** Import replays the frames as `ChannelJoined`,
  `ChannelReady` and `ChannelLeft` for its subscriptions that match. A
  subscription's starting set, and `list_channels`, are the file's
  channels at the current read position: the header's at the start.
  The end of the file produces no `ChannelLeft`.
- **E4 — Overlap.** A channel held by two subscriptions of the
  exporting session is written twice, as each delivers its records.
- **E5 — Version 6.0.** A 5.x importer refuses the file, and a 6.0
  importer refuses a 5.x file.

## F. Protocol

- **F1** — `OpenChannelPublications` returns the channel publications'
  offer.
  `Subscribe` takes a pattern and returns publication numbers and
  `published_through`; `Acquire` is new. These go under protocol minor
  version 5.

## G. Categories

Added 2026-11-02. A channel is named by a category and, optionally, a
label. A pattern names one category exactly and matches labels within
it.
Supersedes C1, the pattern form of C3, and D5's name accessor.

- **G1 — Channel names.** A channel registers in a category, with or
  without a label, and displays as `category(label)`, or as `category`
  without one. In Rust a `ChannelName { category, label }` carries
  them, the label an `Option`. Neither is unique: channels under the
  same category and label differ by xid (B7).
- **G2 — Categories** match `[A-Za-z_][A-Za-z0-9_.-]*` and are at most
  255 characters long. They are free-form: a category exists while a
  channel is registered in it.
- **G3 — Labels** are ASCII from `!` to `~` other than `(`, `)`, `*`
  and `,`, may start with a digit, and are 1 to 255 characters long.
- **G4 — Case.** The registry and patterns ignore ASCII case in
  categories and labels (C2); a `ChannelName` compares as spelled.
- **G5 — Patterns.** `category(glob,...)` matches the channels in
  `category` whose label one of the globs (C3) matches. A channel
  without a label has the empty label: a glob of only `*` matches it,
  as does the empty glob, which matches nothing else. So `category()`
  matches the channels without a label, `category(*)` every channel in
  `category`, and a bare `category` is `category(*)`. A category takes
  no `*`, and nothing follows the closing parenthesis: `a(x),b` is
  invalid. `ChannelPattern` parses this form.
- **G6 — One category per subscription.** Every way to subscribe takes
  one pattern and makes one subscription, which follows one category.
  A subscription spanning categories cannot be made.
- **G7 — Pattern lists.** Patterns separated by the commas outside
  parentheses: `backend(a,b),expiry` is two patterns.
  `ChannelPattern::parse_list` parses one into separate patterns.
- **G8 — The registry** keys on the lowercased category; each
  registration keeps its category and label as registered. The
  snapshot looks up the pattern's category and matches the globs
  against its labels. An xid registers once, in any category: a second
  registration is refused with `DuplicateXid`.
- **G9 — Publications.** The record is `{ publication, category,
  label, xid, idx }`, `label` empty for none. The registry's fit check
  covers a category and a label of 255 characters each. `Acquire`
  takes the category and the publication number.
- **G10 — Events and handles.** `ChannelJoined`, `ChannelLeft`,
  `Publication`, `ChannelHandle::name` and `ChannelRecord::name` carry a
  `ChannelName`. In C, `RUSTY_VESSEL_Event_channel_category` and
  `RUSTY_VESSEL_Event_channel_label` read its parts.
- **G11 — Producers.** `Channel::register` takes a category and an
  optional label. In C, `RUSTY_VESSEL_Log_register_name` becomes
  `RUSTY_VESSEL_Log_register_channel` and takes both, the label NULL for
  none.
  An invalid one is refused with `InvalidName`,
  `RUSTY_VESSEL_E_INVALID_ARG` in C.
- **G12 — Listing.** `list_channels` lists each category with the
  labels registered in it, each label once, as `ChannelCategory`s. In
  C, the list holds the texts the channels display as.
- **G13 — Export.** `TAG_CHANNEL_JOINED` and the header's channels
  carry the category and the label, empty for none; a subscription's
  pattern, as a source of the capture (`session-design.md` H2), is in
  the `category(glob,...)` form. The exporter finds a record's channel
  by its xid, then its name. Within export 6.0.
- **G14 — Protocol.** `Subscribe` carries the category and the globs.
  Within protocol minor version 5.

## H. Replay modes

Draft 2026-11-04. A subscription takes a replay mode, as a query does,
and the session carries it out: where each member starts reading, and
whether the subscription ends. A client then needs no rule of its own
for a past-only run; its loop ends when `is_exhausted` says so.
Supersedes B5's starting point, and B6's "never ends by itself" for a
past-only subscription.

- **H1 — Options.** `Session::subscribe_channel(&pattern,
  ChannelOptions { replay })`, `replay` a `ReplayMode` as in
  `QueryOptions`. `ChannelOptions::default()` is `Live`, as for a
  query.
- **H2 — `Live`.** The snapshot's members (B2) start at their live
  edge: the snapshot is where the subscription starts. A channel that
  joins later by growth (B3) is read from its oldest retained record,
  as a channel registered after subscribing is by expectation newer.
- **H3 — `PastThenLive`.** Each member is read from the oldest record
  its channel retains when acquired (B5), and the subscription follows
  its pattern.
- **H4 — `PastOnly`.** The subscription is its snapshot (B2), and does
  not grow. Each member is read from its oldest retained record up to
  its mark (H5), and leaves with `ChannelLeft { reason: PastComplete
  }` there, also if its chain has ended. Once the last member has
  left, the session retires the subscription, as it does a `PastOnly`
  query, and `is_exhausted` no longer counts it. A snapshot of no
  channels retires at once.
- **H5 — The mark.** A member's live edge when the session acquires it
  at subscribing: the tail node of its chain and that node's committed
  front, where `skip_to_end` would put a cursor then. Every member
  acquired at subscribing has one, whatever the mode; one that joins
  later (B3) or is acquired at a reconnect (H7) has none. A record
  before the mark is past (`session-design.md` B9). Under `PastOnly` a
  record after the mark is not delivered, so the boundary is exact,
  and fast-forwarding a member takes it to its mark.
- **H6 — Disconnect.** A `PastOnly` subscription's past goes with the
  server. Its members leave with `Disconnected`, as every member does
  (`session-design.md` B2), and the session retires it, as a
  `PastOnly` query ends; `reconnect` has it no more to carry over.
- **H7 — Reconnect.** A subscription carried over reads the new
  server's channels from their oldest retained record, `Live`
  included: the catch-up its queries get (`reconnect-design.md` D2).
  Members that join later start as H2 or H3 say.
- **H8 — Import.** The replay mode has no effect on an import
  (`session-design.md` D2): every subscription reads the file from
  where it subscribed and follows the file's later channels. A leave
  the file recorded, `PastComplete` included, replays as recorded;
  the import's own mode makes no member leave.
- **H9 — The reason.** `ChannelEndReason::PastComplete`, displayed as
  `past complete`; `LEFT_PAST_COMPLETE` (2) in `TAG_CHANNEL_LEFT`,
  within 6.0; `RUSTY_VESSEL_CHANNEL_END_PAST_COMPLETE` in C. Every join
  keeps its leave (D2).
- **H10 — C.** `RUSTY_VESSEL_Session_subscribe_channel` takes a
  `RUSTY_VESSEL_ReplayMode`, as a query's options carry one. C ABI
  change.
- **H11 — The demo client.** `--replay` and `-d` set every
  subscription's mode as they set every query's. Its loop counts no
  `PastComplete`, stops on no idle poll, fast-forwards no channel, and
  has no rule of its own on whether to reconnect: `reconnect` returns
  `false` when nothing is left.

## Known gaps / deferred

- Tree channels, still `todo!()` in `Connection::subscribe`.
- Channels do not wake the poller: publications and records reach a
  session at its next poll tick.
- A warning that an import's pattern can never match, from the
  capture's subscriptions (`session-design.md` H2).
- Declared categories, with doc text or an owner's handle.
- A subscription's own marker for the end of its past, as a query's
  `PastComplete`: each record says whether it is past
  (`session-design.md` B9), but nothing marks when a member's past
  ends, so a member that goes quiet after its past never shows it.
