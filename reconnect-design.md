# Reconnecting a live session

Design summary, 2026-10-29. Lets a client carry its queries and
channel subscriptions over to a new server after the old one went
away, without keeping its own record of what it registered.

A server can go away and a new one take its place, for instance when
an embedder restarts the process that runs it. A client already waits
through that with a `Connector` and learns of it from
`Session::poll` as `ClientError::Disconnected`, with
`DisconnectInfo::server_stopped()` telling a server that stopped from
one that ended the connection and runs on. What it lacked was a way to
continue: it had to remember every query and channel it registered and
register them again on a new session, and the demo client could only
do that because its list came from the command line.

The client keeps the policy: whether to reconnect, how long to wait,
what to log. The session does the part only it can do well:
remembering what was registered and restoring it.

## A. API shape

- **A1 — `reconnect` on the `Session` trait, in place.**
  `fn reconnect(&mut self, connection: Connection) -> Result<()>`. The
  session keeps its identity, so it works wherever a client stores it,
  including behind `Box<dyn Session>`: import and live sessions stay
  interchangeable, which a client reading either a file or a live
  server relies on. A
  consuming `reconnect(self, ..) -> Result<LiveSession>` was rejected:
  it loses everything on failure, fights `&mut` storage, and fits a
  trait object only as `self: Box<Self>`.
- **A2 — Only after a reported disconnect.** `reconnect` succeeds only
  once `poll` has returned `Disconnected`; on a session still
  connected it fails with `ClientError::InvalidState`. By then the old
  session has delivered everything it could. A dead session that is
  not reconnected keeps its documented behaviour: `poll` returns
  `Disconnected` on every call.
- **A3 — All-or-nothing.** The new state is built from the recorded
  registrations on the new connection first, and replaces the old
  only on success. On failure the session is unchanged, still dead,
  and the client may try again with another connection.
- **A4 — Only to a new server instance.** The catch-up (D2) is free of
  duplicates only on a server the client has not seen, so `reconnect`
  refuses in two cases, with `ClientError::Expelled`:
  - the recorded disconnect says the server ended this connection
    while running (`server_stopped()` is false: an operator's
    `ConnectionShutdown`, a protocol or refcount violation, a trip,
    ...), checked before using the new connection;
  - the new connection reached the same server instance as the old
    one, checked on the instance id the welcome package carries (D4).
    This catches a `NotSet` disconnect, which only means no reason was
    recorded, while the server is in fact still running.

  Refusing is all-or-nothing (A3): the new connection is dropped and
  the session stays as it was. The error is distinct so a client stops
  instead of reconnecting to the same server again and again. A client
  that wants a new connection to a server still running builds a new
  session, without catch-up. A client calls `reconnect` only when
  `info.server_stopped()` says so, as the demo does, so in practice
  it meets the error only from the instance check.
- **A5 — Import refuses.** `ImportSession::reconnect` fails with
  `InvalidState`. A correct client never calls it: an import never
  reports `Disconnected`, and reconnecting answers exactly that.

A client loop over either kind of session:

```rust
match session.poll(Some(TICK)) {
    Ok(Some(event)) => handle(event),
    Ok(None) => {}
    Err(ClientError::Disconnected(info)) if info.server_stopped() => {
        let Some(connection) = connector.connect(None, wait)? else { break };
        session.reconnect(connection)?;
    }
    Err(e) => return Err(e.into()),
}
```

## B. What carries over

- **B1 — Registrations made from a description are replayed.** The
  session records how each was made and repeats it on the new
  connection:
  - `add_query(expr, options)`, and `register_query(handle)`:
    `QueryHandle` keeps the expression and options `open_query` opened
    it with, so a handle registered for inspection replays too.
  - `subscribe_channel(pattern)`, replayed by pattern: its channels
    leave with `ChannelLeft { reason: ServerWentAway }` and the new
    server's join (`channel-subscription-design.md` D4).
  - Unregistering a query or channel removes its record.
- **B2 — Views end.** A view opened with `add_channel_view(idx, xid)`,
  or a handle registered with `register_channel_view`, watches a chain
  of the old server, typically a transaction being built; that chain is
  gone. It is not replayed and ends with
  `Event::ChannelEnded { id, reason: ChannelEndReason::ServerWentAway }`
  (E1).
- **B3 — `PastOnly` queries.** One that finished before the disconnect
  is retired already and nothing replays it. One still replaying has
  lost its past with the server: it is not replayed and ends with a
  `QueryError` carrying the disconnect, one query failing while the
  session carries on, as `QueryError` means.
- **B4 — What the new server lacks fails the reconnect.** A replayed
  query that does not compile there (say, a record type it never
  registered) fails `reconnect`, all-or-nothing (A3). With
  `start_accepting()` after the embedder's core registration, that is
  configuration, not timing. A subscription matching nothing there is
  not an error: it follows its pattern.

The rule behind B2-B4: what lost its meaning with the old server ends
with an event; what should exist on the new server but does not is an
error.

## C. Ids

- **C1 — Queries keep their ids.** A replayed query is registered
  under its old `QueryId`, so events after a reconnect match up with
  what the client kept.
- **C2 — One id per channel subscription.**
  `subscribe_channel(pattern)` returns one `ChannelId` standing for the
  channels its pattern matches, kept across reconnects; it no longer
  returns one id per channel, since a new server can have a different
  number of channels matching it, always with new xids. `ChannelReady` carries the subscription's
  id; a record's own `name()` and `xid()` tell its channel apart.
  `channel_fast_forward(id)` and unregistering apply to the whole
  subscription. An anchored view keeps one id of its own.
- **C3 — Ids are never reused.** The query and channel counters carry
  over a reconnect instead of starting again, so a retired id (an
  ended anchored view, a failed `PastOnly` query) never names another
  source. A client that misses an end event is left with a dead key,
  never one that now means something else.
- **C4 — `channel_info(id)` returns every channel the id covers,** as
  `(xid, level)` pairs: one for an anchored view, one per channel for
  a subscription. `RUSTY_VESSEL_Session_channel_info` gains an index
  parameter and returns `NOT_FOUND` past the end.

## D. The gap

- **D1 — What can be recovered.** Records the old server logged but
  had not delivered when it went away are lost with it. Records the
  new server logged before the client registered again are in its
  retained past (by default 12 ticks of 5 s, at least 1024 per lane).
  A client waiting for the new server connects as soon as it accepts
  and registers again within milliseconds, so this part is usually small,
  but a server that logs before it starts accepting or a slow
  reconnect makes it real.
- **D2 — Catch up by default.** Replayed queries open with past
  replay, and re-subscribed channels are not fast-forwarded, so the
  client receives what the new server retained, then live data. A4
  makes sure a reconnect reaches a new server instance, whose past the
  client has not seen, so this cannot duplicate. Everything from the
  new server is newer than what the old one delivered, and the
  catch-up arrives in time order ahead of live data.
- **D3 — The catch-up reports no `PastComplete`.** The session drops
  the end-of-past marker of a replayed query: to the client the
  catch-up is live data arriving late, and a `Live` query never asked
  for a past. The one exception keeps each `PastThenLive` query at
  exactly one `PastComplete`: a query whose replay had not reached its
  marker when the server went away gets it at the end of the catch-up,
  with `oldest` from the new server.
- **D4 — The instance check.** Each server already has a random
  per-instance id (`ServerId`). The welcome package carries it to the
  client (a protocol minor version bump), the connection keeps it, and
  `reconnect` compares the old connection's with the new one's. The
  disconnect reason is the old server's account and is absent after a
  crash; the instance id is the new server's own, so the premise of D2
  is checked rather than assumed.

## E. Events

- **E1 — `Event::ChannelEnded { id, reason: ChannelEndReason }`.** A
  channel will deliver nothing more; the session has retired it.
  Reconnecting ends a view with `ChannelEndReason::ServerWentAway`. It
  carries no `DisconnectInfo`: the client received that from `poll`
  just before calling `reconnect`. A view whose writer closed its
  chain ends with `Closed` as soon as it is read to the end, and is
  not ended again.
- **E2 — `Event` stays exhaustive.** The crate marks no type
  `#[non_exhaustive]`. A new variant breaks clients' `match`es, and
  the compiler points them, the C mapping included, at each one to
  extend.
- **E3 — Delivery order.** The `ChannelEnded` and `QueryError` events
  a reconnect produces are queued by `reconnect` and delivered by the
  next `poll` calls, ahead of anything from the new connection. A
  failed `reconnect` queues nothing.
- **E4 — Import and C.** `ImportSession` never produces `ChannelEnded`.
  The C `EventKind` gets a matching value so the mapping stays total;
  C clients see it only once reconnecting is exposed there (deferred).

## Known gaps / deferred

- C `RUSTY_VESSEL_Session_reconnect`: the client side of the C API stays
  minimal until a C client needs it.
- A session that reconnects by itself, built on `reconnect`, if
  clients turn out to want no reconnect code at all.
