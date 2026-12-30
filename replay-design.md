# Past-transaction replay (varnishlog `-d`)

Design summary, 2026-07-14. Gives queries what channels already
have: a bounded retained past, replayed to a new consumer before (or
instead of) the live stream.

Traditional varnishlog `-d` starts at the oldest end of the VSM buffer
and the retention window is implicit (whatever still fits in shared
memory). This design replaces that with an explicit, server-owned
retention window holding refcounted references to finished
transactions.

> **Amendment 2026-07-15.** The retention structure was originally a
> pair of bucketed timer wheels; it is now a pair of flat deques
> ("lanes") with per-entry tick stamps. Where older sections below say
> "wheel(s)", read "lane(s)" - the semantics (shared clock, window =
> tick × depth, lockstep expiry, best-effort eviction) are unchanged.
> What motivated the flattening:
> - **Allocation equilibrium.** Per-tick bucket `Vec`s regrew from
>   empty every tick (drop-outside-lock and allocation reuse proved
>   mutually exclusive with one `Vec`), putting realloc+copy on the
>   finalize hot path under the lock. Flat deques reach a high-water
>   capacity and stay there; equilibrium inserts are allocation-free,
>   and eviction pops into persistent scratch buffers whose refs drop
>   outside the lock.
> - **Bounded replay pinning.** Buckets are unbounded under bursts;
>   replay cloned a whole bucket at a time. The cursor now clones
>   fixed-size chunks by sequence range - pinning is capped at the
>   chunk size regardless of traffic shape.
> - **Entry-granular pressure release.** `release_oldest(max)` pops
>   the oldest entries (across both lanes, oldest stamp first) in
>   small slabs, so a NoSpace event sheds the minimum history rather
>   than a whole bucket.

## Architecture overview

A new `History` component, owned by the server alongside
`QueryRegistry`, holds two retention lanes sharing one clock:

- **Single lane**: one `LocalChainRef` per finalized transaction
  (children of trees included), inserted by
  `push_finalized_transaction`.
- **Tree lane**: one `LocalTreeRef` per completed tree, inserted by
  `push_completed_tree`.

Each lane is a flat `VecDeque<(TickId, Ref)>` in insertion order,
each entry stamped with the tick current at insertion and implicitly
numbered by a monotonic insertion sequence. A tick advances the
shared clock and releases entries once it has moved `depth` past
their stamp. Window = tick × depth.

A query opened with a past mode replays the lane matching its
`with_context` flag (tree lane for context queries, single lane
otherwise), oldest entry first in bounded chunks, then joins the live
stream (or terminates).

## A. Retention policy

- **A1 — Always-on by default.** Retention must exist before the query
  arrives, so it cannot be lazily enabled. Server config owns the
  window; depth 0 disables. Clients cannot negotiate the window upward
  (server-owned resource policy).
- **A2 — Best-effort window.** "Up to N seconds, less under memory
  pressure." Emitters are never blocked or failed to preserve history:
  live traffic always wins over the past.
- **A3 — Replay mirrors live dispatch exactly.** Every finalized
  transaction (children included) enters the single wheel; every
  completed tree enters the tree wheel. Double bookkeeping across
  wheels is refcount-correct (chain and tree counts are separate
  `NodeHeader` fields), not double memory. Replay must be
  indistinguishable from "the query had been open the whole time."
- **A4 — One clock.** Both wheels share tick and depth; ticks (normal
  and pressure-driven) advance both in lockstep.

## B. Wheel mechanics

- **B1 — Placement.** `History` lives next to `QueryRegistry`; its
  tick is *not* coupled to `SLOT_COOLDOWN` (coincidence of constants,
  not a shared concern).
- **B2 — Config.** Both tick duration and depth are configurable
  library settings. Whether/how to expose them as operator settings is
  the embedder's (varnishd's) decision.
- **B3 — Insertion cost.** Wheel insert is one refcount increment plus
  a `Mutex`-guarded `Vec::push` on the finalize path. Accepted as a
  known serialization point for v1 (comment it); no
  sharding/lock-free until a profile demands it.
- **B4 — Mechanism in the library, policy outside it.**
  - *B4a — Time.* The wheel owns no clock; it advances only via
    `tick()`. The server optionally runs an internal interval task
    (batteries-included default); configured off, the embedder drives
    ticks itself. `tick()` is exported over FFI regardless.
    Deterministic tests fall out for free.
  - *B4b — Pressure.* No watermark policy in the library. Exported:
    `tick()` / `advance(n)` plus observability (`nodes_in_use`,
    `capacity`, per-wheel entry counts). The proactive-watermark loop
    becomes sample/varnishd code.
  - *B4c — NoSpace emergency release.* The one built-in: on
    `NodeError::NoSpace`, the allocating emitter synchronously
    releases a slab of the oldest retained entries (across both
    lanes, oldest stamp first) and retries; the retry loop calls again
    if a slab didn't free enough, so each pressure event sheds the
    minimum history. The slab size is embedder-configurable
    (default 16). Default-on, config-disableable. Rationale: only
    the alloc site has the right timing, the work is productive
    latency (it frees exactly what the allocator needs), and it
    enforces the invariant "never fail a live write while the lanes
    hold releasable nodes" (A2).
- **B5 — Eviction is a release, not a free.** The wheel cannot force
  reclamation from other holders (replay cursors, unacked batches,
  client claims). By design. Misbehaving-consumer enforcement (client
  bookkeeping, active kicking) is a future, uniform layer — not
  special-cased here.
- **B6 — Minimum retention floor** *(added 2026-07-15)*. Traditional
  varnishlog retention is space-bound: the quieter the server, the
  deeper the past. A pure time window inverts that, bottoming out at
  nothing exactly when looking backwards matters most. Config
  `history_min_retain` (default 1024; 0 = pure time window) is a
  per-lane floor that tick expiry never shrinks a lane below — age
  expires
  nothing when there is nothing newer. Only the time path (`tick` /
  `advance`) respects the floor; the NoSpace pressure path ignores it,
  per A2's "live traffic always wins". Per-lane because each query
  reads exactly one lane.

## C. Replay semantics

- **C1 — Exact boundary, no new lock.** Wheel insertion joins the
  existing dispatch critical section (registry `RwLock` read lock held
  by `push_finalized_transaction` / `push_completed_tree`).
  Registration and boundary capture happen under the write lock. Every
  finalize is therefore wholly-before registration (in the wheel,
  visible to replay) or wholly-after (live-pushed). No duplicates, no
  gaps.
- **C2 — Watermark, not snapshot.** At registration, capture each
  lane's insertion sequence number — a position, pinning nothing.
  Sequence numbers are monotonic and never reused, so a cursor whose
  range has been evicted reads unambiguously as "that past is gone"
  instead of aliasing to fresh data; contiguity keeps lookup O(1)
  (`slot = seq - front_seq`). The replay cursor pages through
  `[cursor, watermark)` in bounded chunks: lock, clone up to
  chunk-size refs, unlock, evaluate. Entries evicted ahead of the
  cursor are simply gone (best-effort, A2). Fast-forward can starve
  an in-flight replay — correct, live wins. Replay pinning is capped
  at the chunk size regardless of traffic shape.
- **C3 — Replay runs in the delivery task.** `query_delivery_task`
  evaluates the compiled query over each cloned chunk and ships
  matches through the existing batch/ack flow before draining the live
  buffer. Live pushes during replay accumulate in the existing bounded
  buffer (overflow increments `dropped`, as today). Chronological
  order holds by construction. Yield between chunks.
- **C4 — Three modes.** `Live` (default, today's behavior),
  `PastThenLive`, `PastOnly`. Past-only queries never register for
  live dispatch (no boundary problem exists for them). Orthogonal to
  `with_context`. An end-of-past marker is emitted in both past modes.

## D. Protocol

- **D1 — `ReplayMode` in `QueryOptions`, binding, never rejected.**
  Like `with_context`, not a clampable hint. A server with history
  disabled or an empty wheel honestly serves past modes: empty replay,
  immediate marker. No error path, no capability negotiation.
  "History disabled" and "history empty" are wire-indistinguishable
  except via the advertised window — deliberate: one client code path.
- **D2 — Query-socket frame enum.** The dedicated query socket is
  promoted from raw `QueryMatchBatch` framing to
  `QueryStreamFrame::Batch(..) | EndOfPast { oldest }`. Protocol minor
  version bump. `EndOfPast.oldest` is the wall-clock timestamp of the
  oldest transaction actually replayed (`None` if the replay set was
  empty) — the honest per-replay answer after any fast-forward
  shrinkage. Not ack-bearing (acks exist to release refs; it carries
  none). The frame enum's second future customer: dropped-data
  notifications on the main data stream.
- **D3 — `PastOnly` termination.** Send all replay batches → send
  `EndOfPast` → wait for final `QueryAck` → close the query socket.
  `EndOfPast` then EOF = clean completion; EOF without the marker =
  abnormal. Adopted refs survive (claims live on the control
  connection).
- **D4 — `QuerySettings` echo.** Echoes the mode (uniform with
  `with_context`) and advertises the server's configured history
  window. The window is nominal config, not a promise, and with a
  retention floor (B6) it is two-sided: actual retention can fall
  short under pressure or exceed it on a quiet server
  (`EndOfPast.oldest` is the per-replay truth). When the wheel is
  externally ticked (B4a), the server cannot know the effective
  window; it is advertised as unknown.
- **D5 — Loss asymmetry, documented.** Replay matches are lossless
  (generated at ack pace inside the delivery task); live matches
  during replay are droppable (bounded buffer). One doc sentence on
  `ReplayMode`; no protocol change.

## E. Client & FFI surface

- **E1 — One new `Event` variant.**
  `Event::PastComplete { id, oldest: Option<SystemTime> }`. No
  separate closed-event: in `PastOnly`, `PastComplete` already means
  the query is over (the mode said so at open time). EOF without a
  preceding marker remains `QueryError`.
- **E2 — `PastOnly` retirement at the marker.** The poller retires the
  handle as part of delivering `PastComplete` (same "already
  deregistered" contract as `QueryError`). The socket lives until the
  last `AckGuard` fires so the final ack reaches the server.
  Consumer-visible: after `PastComplete`, `is_exhausted()` goes true
  once other sources drain — a `-d`-only loop exits naturally.
- **E3 — FFI: flat enum arg.** `RUSTY_VESSEL_Session_add_query` gains a
  `RUSTY_VESSEL_ReplayMode` repr(C) enum parameter
  (`LIVE` / `PAST_THEN_LIVE` / `PAST_ONLY`). Threshold decision: at a
  fourth query option, migrate to an options struct.
- **E4 — FFI event accessor.** `EventKind::PastComplete`;
  `RUSTY_VESSEL_Event_past_oldest(event) -> u64` millis-since-epoch, `0`
  = empty replay (same pragmatism as `buffer_capacity = 0`).
- **E5 — Import parity.** On an import session, past modes deliver the
  whole file then `PastComplete` (`oldest` = first transaction's
  timestamp); `Live` behaves identically, with a doc note. One
  consumer idiom — "wait for `PastComplete`, then act" — works across
  live `PastThenLive`, live `PastOnly`, and file import.

  > **Amendment 2026-11-03.** Reversed: an import ignores the replay
  > mode and reports no `PastComplete`; `is_exhausted` marks the end
  > of the file. Everything in a file is past, and a file spanning
  > reconnects would hold one past per server, with no single end of
  > past to report.
- **E6 — Embedder-side FFI.** Settings:
  `RUSTY_VESSEL_ServerSettings_set_history_tick_interval_ms` (0 =
  externally driven), `..._set_history_depth` (0 = disabled),
  `..._set_history_emergency_release(bool)`,
  `..._set_history_release_slab(entries)`,
  `..._set_history_min_retain(entries)`. Operations:
  `RUSTY_VESSEL_Server_history_tick(server)`,
  `RUSTY_VESSEL_Server_history_advance(server, n)`; `tick()` returns the
  number of entries released so a policy loop can observe
  effectiveness. Observability: `nodes_in_use` / `capacity` plus
  per-wheel held-entry counts.

## Known gaps / deferred

- Slow-consumer enforcement (kicking clients that pin nodes) — future
  uniform layer covering replay cursors, unacked batches, and claims
  alike (B5).
- Wheel-insert mutex as a serialization point on the finalize path —
  revisit if profiling shows contention (B3).
- FFI options-struct migration at the fourth query option (E3).
- Runtime reconfiguration of tick/depth — out of scope; config is
  fixed at server construction.
