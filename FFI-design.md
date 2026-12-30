# C FFI Design (Preliminary)

This document captures the design decisions made for the C-side surface
of Rusty Vessel, focused on how a C consumer (primarily varnishd) will
register and emit log records. It is **preliminary** — committed
answers are recorded here, open questions are listed explicitly.

## Architecture

The end-state target is a build-time codegen tool that bridges C-side
record definitions to Rusty Vessel's runtime FFI. The intended pipeline:

```
  C-side source tree                      Rusty Vessel workspace
  ┌──────────────────┐                    ┌──────────────────────┐
  │ records/*.toml   │  ← schema source   │ rusty-vessel-codegen │
  └────────┬─────────┘                    │   (Rust binary)      │
           │                              └─────────┬────────────┘
           │  consumer's build invokes              │
           └─────────────►─────────────►────────────┘
                                                    │
                       generated/rusty-vessel-<m>.{c,h}
                                    ▼
                       linked into the C application
                                    │
                                    ▼
                       runtime calls into Rusty Vessel's FFI
                       (already partly exposed; see api/)
```

The C consumer (varnishd or another embedder) is the authority on what
records it logs. The generated `.c`/`.h` produce typed, compile-time-
specialized functions for emitting each record, and a registration
entry point invoked once at startup.

The codegen tool ships from this workspace and is versioned in lockstep
with the runtime — both depend on the wire format, so they evolve
together.

It reaches a consumer with `make install-dev`, next to the header it
generates code against, so the two cannot differ in version. It is not
published to crates.io; of this workspace only the `rusty-vessel` crate
is. It is installed in the libexec directory, out of `$PATH`, and the
pkg-config file gives its path in the `codegen` variable, which is how a
consumer's build system finds it:
`pkg-config --variable=codegen rusty-vessel`. A build tree offers the same
through `rusty-vessel-uninstalled.pc`.

## Wire-format ownership

The Rust side has exclusive authority over the wire format and the
publication atomics. C code never touches slot boundaries, sentinel
bytes, atomic ordering, or node-rollover logic. The FFI surface is
designed so the C side cannot accidentally violate those invariants.

## The two-FFI-calls-per-record model

For every record emit, the C side performs:

1. **`reserve(handle, record_id, min_bytes, &out_buf, &out_avail)`** —
   Rust writes a writable, aligned pointer through `out_buf` and
   returns `RUSTY_VESSEL_E_OK`. The Rust side pre-writes any wire-format
   header (type id, length prefix); the returned pointer addresses the
   **payload only**. A NULL `out_avail` reserves exactly `min_bytes`;
   a non-NULL one reserves every byte the tail node can give and
   reports the amount, for callers that cannot know a record's final
   size until they have written it (see the field-length constraint
   below).
2. **Field writes (pure C, no FFI)** — the generated code writes each
   field at its codegen-known offset. This is where the compile-time-
   typing payoff lives: the C compiler sees through every record into
   a small inlinable sequence of `memcpy`s and stores.
3. **`commit(handle, actual)`** — Rust publishes the record
   (release-store). `actual` is the bytes actually written
   (`<= n_bytes` from the matching `reserve` call).

**Failure handling**: `reserve` is a categorical `RUSTY_VESSEL_Error`-
returner. The non-`OK` codes form a small enumerable set
(`INVALID_ARG`, `WRONG_INSTANCE`, `NO_SPACE`, `OVERSIZED`); none of
them populate `RUSTY_VESSEL_last_error`, so callers do not have to clear
or read thread-local state per record. Generated functions
propagate the error code directly (`return e;`) so the categorical
signal reaches the caller without being scrubbed. `NO_SPACE` is the
transient backpressure signal (pool saturated; retrying may
succeed); `OVERSIZED` is permanent (the request is too large for
any node on this store, the caller must shrink the record or grow
the server's node-size configuration).

**Fail-fast on oversized**: an oversized reserve returns
`RUSTY_VESSEL_E_OVERSIZED` without mutating any chain state — no fresh
node is allocated, and no backlog eviction occurs under a bounded
backlog depth. Doomed requests cannot cause data loss on previously
published records.

**Field-length constraint**: all field lengths must be known before
`reserve` is called. There is no post-write length patching;
under-committing is allowed but never repositions earlier fields.

**The surplus form**: one shape escapes that constraint — a trailing
payload whose length is only discovered by writing it, which is what a
`%t` record's formatted emitters do with `vsnprintf`. Those reserve the
record's empty-value size as `min_bytes`, pass `&out_avail`, and render
into the surplus. The surplus is whatever the tail happens to have left:
a non-NULL `out_avail` never advances to a fresh node that `min_bytes`
alone would not have required, and never changes which requests fail, so
rolling early can never evict backlog to buy formatting room. When the
surplus turns out too small, the caller learns the needed size from
`vsnprintf`, calls `RUSTY_VESSEL_Log_abandon`, and retakes an exact
reservation. Nothing is published until `commit`, so an abandoned
reservation leaves no trace.

A larger-than-requested reservation is otherwise unobservable: `commit`
derives both the trailing zero-fill and the node advance from `actual`,
never from the reserved size, which exists only as the bound `commit`
asserts against. That bound is why the surplus is opt-in rather than
always granted — a caller who never learns the extra room keeps the
tight assert that catches committing more than it reserved.

## Codegen output shape

For every record `<name>` in module `<m>`, codegen emits **one**
typed wrapper function taking the unified writer handle:

```c
RUSTY_VESSEL_Error RUSTY_VESSEL_log_<m>_<name>(RUSTY_VESSEL_Log *log, ...);
```

A `RUSTY_VESSEL_Log` is either channel-kind or transaction-kind (see the
conceptual model below); the wrapper is kind-blind and the runtime
dispatches internally. There is no per-kind function family at the
C ABI boundary.

The wrapper delegates to per-record `static inline` helpers carrying
the bulk of the work — argument validation, total-size computation,
and field memcpys. The C compiler inlines through the wrapper, so
each emit path collapses to a `reserve` + `memcpy`s + `commit`
sequence:

```c
/* Helper, emitted once per record. */
static inline void
rusty_vessel_fill_<m>_RespStatus(uint8_t *p, uint16_t status) {
    memcpy(p + 0, &status, 2);
}

RUSTY_VESSEL_Error
RUSTY_VESSEL_log_<m>_RespStatus(RUSTY_VESSEL_Log *log, uint16_t status) {
    RUSTY_VESSEL_RecordId id = /* atomic load of cached id */;
    if (id == 0) id = register_RespStatus(RUSTY_VESSEL_Log_server(log));
    if (id <= 0) return RUSTY_VESSEL_E_NOT_REGISTERED;
    uint8_t *p;
    RUSTY_VESSEL_Error e = RUSTY_VESSEL_Log_reserve(log, id, 2, &p, NULL);
    if (e != RUSTY_VESSEL_E_OK) return e;
    rusty_vessel_fill_<m>_RespStatus(p, status);
    RUSTY_VESSEL_Log_commit(log, 2);
    return RUSTY_VESSEL_E_OK;
}
```

Records that carry variable-length fields (`%s`, `%t`) gain a
second per-record helper, `rusty_vessel_validate_<m>_<name>(...)`, that
length-checks each `RUSTY_VESSEL_Txt` argument and writes the runtime
`total` for the reservation through an out-param. The wrapper
calls validate first (returning `RUSTY_VESSEL_E_INVALID_ARG` on length
violation), then reserves `total` bytes, then calls fill.

Record ids reach the wrappers through a per-record cached
`RUSTY_VESSEL_RecordId` slot loaded with `__atomic_load_n`. A `0` slot
triggers a lazy registration attempt against
`RUSTY_VESSEL_Log_server(log)`; successful registration publishes the
packed id, failure stores a negative sentinel so subsequent emits
short-circuit without re-attempting.

## Conceptual model: transactions vs channels

The runtime exposes two distinct destinations for records. Both are
presented through the single opaque `RUSTY_VESSEL_Log` writer handle: the
kind is chosen by the constructor (`_new_channel` vs `_open_root` /
`_open_child`), the record-writing surface is kind-blind, and the
few kind-specific operations abort when called on a handle of the
wrong kind.

### Transactions

A *transaction* is the unit of work corresponding to a single
varnishd-style log context — e.g. the records produced by one worker
thread while handling one request.

- Lifecycle: explicit `open` and `close` brackets.
- Hierarchy: transactions form trees (e.g. session → request → backend
  fetch). Child transactions are linked to parents at open time.
- Use: the unit against which client queries are matched, and the unit
  returned to log clients viewing the transaction log.
- Concurrency: **single-writer per transaction**. The handle is
  explicit (no thread-local fallback). Sharing a handle across
  threads requires external synchronization; see the concurrency
  contract under the FFI surface.
- Always non-empty.

### Channels

A *channel* is a non-request log stream — for events that aren't
scoped to a single request (e.g. varnish-internal backend events).

- Lifecycle: registered once at startup. Each emit is standalone.
- Use: subscribers (log clients) attach by pattern and receive any record
  that lands on the channel.
- No tree structure; records on a channel are independent of each
  other and of any transaction.

### Shared registry

The record-type registry is common to both transactions and
channels. Any registered record type may be emitted into either
destination. Codegen therefore emits typed entry points for both
target kinds where the schema allows it.

## Record-type registration

Record types are registered one-by-one from C through a builder-style
API that mirrors the existing Rust `RecordSpec`. Generated code emits
a sequence of these calls — one per record type — to be invoked once
at startup from a generated `RUSTY_VESSEL_register_<module>(server)`
function.

### Format-version checking

The library exposes a single integer that is bumped whenever the
binary record format changes:

```c
/* In the cbindgen-emitted header */
#define RUSTY_VESSEL_FORMAT_VERSION 1
```

This is independent of semver. Semver tracks marketing/source
compatibility; `RUSTY_VESSEL_FORMAT_VERSION` tracks binary record-format
compatibility, which may stay stable across many semver bumps or
break in one.

Codegen reads this constant at codegen time and embeds the value it
generated against as a literal in the generated header:

```c
/* Generated by rusty-vessel-codegen 0.1.0 for format version 1 */
#define RUSTY_VESSEL_GENERATED_FORMAT_VERSION 1
```

Every record-spec construction passes that literal back to the
runtime, which compares it against its own `RUSTY_VESSEL_FORMAT_VERSION`.
Mismatch (e.g. swapping the `.so` for one with a different format
version) is caught on the first registration call, before any
records are written. The check is one `u32` compare per record type
at startup — negligible cost, robust to per-object-file build
inconsistencies.

### FFI surface

```c
/* Opaque handle, same pattern as RUSTY_VESSEL_ServerSettings */
RUSTY_VESSEL_RecordSpec *RUSTY_VESSEL_RecordSpec_new(uint32_t format_version,
                                                     const char *name);
void RUSTY_VESSEL_RecordSpec_destroy(RUSTY_VESSEL_RecordSpec **p_spec);

/* All optional, can be called in any order */
bool RUSTY_VESSEL_RecordSpec_set_format(RUSTY_VESSEL_RecordSpec *spec,
                                        const char *format);
bool RUSTY_VESSEL_RecordSpec_set_display(RUSTY_VESSEL_RecordSpec *spec,
                                         const char *display);
bool RUSTY_VESSEL_RecordSpec_set_doc(RUSTY_VESSEL_RecordSpec *spec,
                                     const char *doc);
bool RUSTY_VESSEL_RecordSpec_set_once(RUSTY_VESSEL_RecordSpec *spec, bool once);
bool RUSTY_VESSEL_RecordSpec_add_field_doc(RUSTY_VESSEL_RecordSpec *spec,
                                           const char *field_name,
                                           const char *doc);

/* Returns 0 (invalid RecordId) on failure; last_error populated. */
uint16_t
RUSTY_VESSEL_Server_register_record_type(RUSTY_VESSEL_Server *server,
                                         RUSTY_VESSEL_RecordSpec *spec);
```

### Semantics

- `RUSTY_VESSEL_RecordSpec_new` validates `format_version` against the
  library's `RUSTY_VESSEL_FORMAT_VERSION` immediately. Mismatch returns
  NULL with `RUSTY_VESSEL_last_error` populated. The version travels with
  the spec from creation through registration; downstream calls do
  not re-check it.
- Setters return `false` on input-validation failure (NULL pointer,
  non-UTF-8 string). Other spec fields remain untouched.
- `RUSTY_VESSEL_Server_register_record_type` returns 0 on failure
  (duplicate name, format-parse error, registry full) with
  `last_error` populated; non-zero is the assigned `RecordId`. The
  caller-owned spec is unaffected and may be destroyed normally
  regardless of registration outcome.
- Field docs are accumulated in the spec and applied at registration
  time, matching the existing Rust `RecordSpec::field_doc(...)`
  builder.

## FFI surface

The record-type-registration family above is settled. The unified
log-writer family below is settled and implemented.

### Log writers (settled)

```c
/* Lifecycle */
RUSTY_VESSEL_Error RUSTY_VESSEL_Log_new_channel(RUSTY_VESSEL_Server *server,
                                                uint64_t xid,
                                                uint32_t backlog_depth,
                                                uint32_t flags,
                                                RUSTY_VESSEL_Log **out);
RUSTY_VESSEL_Error RUSTY_VESSEL_Log_open_root(RUSTY_VESSEL_Server *server,
                                              uint64_t xid,
                                              RUSTY_VESSEL_Log **out);
RUSTY_VESSEL_Error RUSTY_VESSEL_Log_open_child(RUSTY_VESSEL_Log *parent,
                                               uint64_t xid,
                                               RUSTY_VESSEL_Log **out);
void               RUSTY_VESSEL_Log_close(RUSTY_VESSEL_Log **p_log);

/* Channel-kind naming */
RUSTY_VESSEL_Error RUSTY_VESSEL_Log_register_channel(RUSTY_VESSEL_Log *log,
                                                     const char *category,
                                                     const char *name);

/* Record emit (two-step, implicit reservation state) */
RUSTY_VESSEL_Error RUSTY_VESSEL_Log_reserve(RUSTY_VESSEL_Log *log,
                                            int64_t packed_id,
                                            size_t min_bytes,
                                            uint8_t **out_buf,
                                            size_t *out_avail);
void               RUSTY_VESSEL_Log_commit(RUSTY_VESSEL_Log *log,
                                           size_t actual);
void               RUSTY_VESSEL_Log_abandon(RUSTY_VESSEL_Log *log);

/* Introspection */
RUSTY_VESSEL_Server  *RUSTY_VESSEL_Log_server(RUSTY_VESSEL_Log *log);
uint64_t              RUSTY_VESSEL_Log_xid(RUSTY_VESSEL_Log *log);
RUSTY_VESSEL_LogKind  RUSTY_VESSEL_Log_kind(RUSTY_VESSEL_Log *log);

#define RUSTY_VESSEL_BACKLOG_UNBOUNDED  UINT32_MAX
```

Resolved semantics:

- **One handle, two kinds**: every constructor yields a
  `RUSTY_VESSEL_Log`; the kind (channel or transaction) is fixed at
  construction. `_reserve`, `_commit`, `_server`, `_xid`, and
  `_close` are kind-blind. `_register_channel` requires channel-kind
  and `_open_child`'s parent must be transaction-kind; calling
  either on the wrong kind panics (programming error, same policy
  as the other misuse cases below).
- **Categorical `Error` + out-param everywhere**: all three
  constructors return a categorical `RUSTY_VESSEL_Error` and write the
  handle through `out` on success (`*out` left untouched on
  failure). None populate `RUSTY_VESSEL_last_error`. `INVALID_ARG`
  covers `xid == 0`, `backlog_depth == 0`, and unknown `flags`
  bits; `NO_SPACE` is the transient node-pool-saturated signal.
- **Caller-supplied non-zero xid**: matches Varnish's worker-thread
  xid model. Server-wide uniqueness is the caller's responsibility.
- **Creation and naming are separate** (channel-kind):
  `_new_channel` builds the channel with an `xid` and a
  `backlog_depth`; `_register_channel` optionally registers it in a
  category, with or without a label, so subscribers can find it. Both are
  independent — an unregistered channel is valid.
- **`backlog_depth` encoding** (channel-kind):
  `RUSTY_VESSEL_BACKLOG_UNBOUNDED` (== `UINT32_MAX`) for no cap; `>= 1`
  caps chain length to that many nodes (oldest evicted on tail
  rollover); `0` is rejected with `INVALID_ARG`. `UINT32_MAX` as
  the unbounded sentinel means an uninitialised C local reads as
  "cap at 0" — caught by the input validation — rather than
  silently meaning "unbounded".
- **`flags`**: reserved bitfield; no bits are currently defined and
  any set bit is rejected with `INVALID_ARG`. Carried in the
  signature so a future capability only the library can provide
  internally (e.g. a lock-free multi-writer reservation path) does
  not break the ABI again. Conveniences a consumer can compose on
  the public surface (such as a mutex-wrapped handle) deliberately
  stay out of the API.
- **Two distinct transaction openers, not nullable-parent**:
  `_open_root` takes a `RUSTY_VESSEL_Server *`; `_open_child` takes a
  parent `RUSTY_VESSEL_Log *` whose server is implicitly inherited. The
  two-function split makes "root with parent" and "child without
  parent" unrepresentable at the call site.
- **Implicit reservation**: the log handle internally tracks at
  most one in-flight reservation. `_reserve` returns a categorical
  `RUSTY_VESSEL_Error` and writes the buffer pointer through `out_buf` on
  success (left untouched on failure); `_commit` takes the actual
  bytes-written (`<= ` the reserved size). There is no opaque
  `Reservation` handle on the C side. `_reserve` is on the hot path
  and is deliberately a categorical Error-returner — it never
  populates `RUSTY_VESSEL_last_error`, so callers do not have to clear
  thread-local state per record.
- **`_abandon` as the third emit call**: `_abandon` drops the
  in-flight reservation without publishing, for callers that discover
  only after reserving that they cannot fill the buffer. It is void —
  the reservation state is known to be there, and the underlying
  operation cannot fail — and aborts when nothing is in flight, the
  same contract as `_commit`.
- **Reserve failure taxonomy**: `INVALID_ARG` for a malformed
  `packed_id`; `WRONG_INSTANCE` when the `packed_id` belongs to
  another server instance than the log writes to; `NO_SPACE` when the
  node pool is currently saturated (transient — retry may succeed);
  `OVERSIZED` when `min_bytes` exceeds the per-node payload capacity
  of this store (permanent — retry with the same `min_bytes` will not
  succeed). `OVERSIZED` is gated up-front and never mutates chain
  state, so a doomed reserve cannot evict already-published backlog
  under a bounded `backlog_depth`. Every code is keyed to `min_bytes`,
  so asking for the surplus never changes which requests fail.
- **`actual` at commit**: callers may write fewer bytes than they
  reserved and commit `actual <= ` the reserved size. `actual == 0` is
  permitted (wire-legal record-id-only emit).
- **Close is void and unconditional**: for a transaction-kind log,
  dropping the handle reports finalization to the server's query
  registry; if this is the last transaction in the tree to close,
  tree-completion matches are also pushed. Children may outlive
  parents and vice versa — the shared `Arc<TransactionGroup>` keeps
  the group alive until every spawned transaction has been closed.
- **Panic-on-misuse policy**: close with an in-flight reservation,
  `_open_child` while the parent has an in-flight reservation,
  double-reserve (calling `_reserve` with a reservation already in
  flight), commit- or abandon-without-reserve, `actual >` the
  reserved size, and kind-specific calls on the wrong kind all panic. These are
  programming errors on the C side; the FFI surfaces them loudly
  rather than silently misbehaving.
- **Drop semantics**: a reservation that is never committed is
  silently discarded — the reserved bytes never reach readers. The
  log's `_close` enforces no-in-flight-reservation explicitly so
  this only applies inside the lifetime of a single log.
- **No `backlog_depth` or `flags` on transaction openers**:
  transaction chains are always unbounded so the query registry can
  see every record between open and close. Exposing a knob would
  invite callers to truncate records before finalization could
  match against them.
- **Introspection**: `_server(log)` is required by the codegen
  `register_<name>` bootstrap path. `_xid(log)` works for both
  kinds and is provided for diagnostic use. `_kind(log)` returns
  `RUSTY_VESSEL_LOG_KIND_CHANNEL` or `RUSTY_VESSEL_LOG_KIND_TXN` so a
  caller handed a handle of unknown origin can check before invoking a
  kind-specific operation that would otherwise abort. There is no
  `_level` accessor until level is wired through the wider
  codebase.

### Concurrency (settled)

`RUSTY_VESSEL_Log` handles are **not thread-safe**, regardless of kind.
Racing calls on the same handle from multiple threads is undefined
behavior. A handle may move between threads; concurrent use requires
external synchronization owned by the consumer:

```c
struct my_log {
    pthread_mutex_t mtx;
    RUSTY_VESSEL_Log *log;
};
```

The lock must bracket each reserve-through-commit pair (every
generated `RUSTY_VESSEL_log_<m>_<rec>` call is one such pair) and may
bracket several emits to publish a contiguous group of records.

Internal synchronization was considered and deliberately rejected:
an opt-in flag makes thread-safety an invisible per-handle property
whose misuse is a silent data race; binding it to the handle kind
bakes one threading model into a general-purpose library; and a
library-supplied lock-and-borrow wrapper adds nothing a consumer
cannot build on the public surface, while taking away the choice of
locking primitive.

## Statistics counters

The server keeps a fixed set of VSC-style counters, declared once in
`rusty-vessel/src/server/counters.rs` with `rusty_vessel_counters!`.
Three calls let an embedder publish them the way varnishd publishes any
counter set:

```c
size_t json_len, size = RUSTY_VESSEL_Counters_size();
const unsigned char *json = RUSTY_VESSEL_Counters_json(&json_len);
void *area = VRT_VSC_Alloc(NULL, &seg, "RUSTY_VESSEL", size, json, json_len,
                           "");
RUSTY_VESSEL_ServerSettings_set_counter_area(settings, area, size);
server = RUSTY_VESSEL_Server_new(path, NULL, settings);
/* ... */
RUSTY_VESSEL_Server_destroy(&server);
VRT_VSC_Destroy("RUSTY_VESSEL", seg);
```

The JSON follows `vsctool.py`'s layout, lives at one address for the
process lifetime (varnishd keys the documentation segment on it), and
its reported length includes the NUL. The table is a flat array of
`uint64_t` at the indexes the JSON states; attaching is
construction-time only, zeroes the table, and requires 8-byte alignment
and the full size. Without an area the server keeps a private table,
readable from Rust via `Server::counters()`.

## Open questions

These remain unresolved:

- **Schema-file vocabulary**: field-type names in the TOML schema
  and how they map to C argument shapes (e.g. `str` → `RUSTY_VESSEL_Txt`).
  Field-type names mirror the existing `rusty_vessel_record!` macro
  vocabulary (`u8`, `i32`, `f64`, `str`, `ip`, `enum`).

## Out of scope (for now)

- Detailed TOML schema syntax beyond the field-type vocabulary above.
- Specific generated-code templates.
- Workspace layout for `rusty-vessel-codegen`.
- Build-system integration details for varnishd.
- Performance benchmarks against current VSL.
