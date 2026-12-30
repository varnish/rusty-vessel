# Query meta-fields (record timestamps)

Design summary, 2026-07-24. Extends the query language with
comparisons against record *metadata* — initially the per-record
timestamp — via a sigil-namespaced selector, plus the compile-strategy
changes needed to make wildcard forms work on large registries.

Every record already carries a wall-clock timestamp (node base millis
+ per-record `timestamp_delta_millis`), resolved to
`Record.timestamp: SystemTime` and available inside `evaluate_leaf`.
The render layer establishes the user-facing convention: absolute
ISO-8601 on transaction headers, `+N.NNN` seconds-since-transaction-
start on in-transaction record lines. The query language exposes both
readings.

## A. Syntax

- **A1 — `@`-sigil meta-fields in the field-selector position.**
  `tag[@delta] > 1.5`, `*[@time] >= "2026-07-23T10:15:00Z"`. A `@`
  cannot start an identifier, so meta-names can never collide with
  user schema-field names or record names — deliberately avoiding a
  repeat of the `xid`/`vxid` reserved-word wart (a record named `xid`
  is unqueryable today). No new bare keywords, ever, for metadata.
- **A2 — Two distinct names, no operand-type dispatch.**
  - `[@time]` — the record's absolute wall-clock timestamp.
  - `[@delta]` — seconds from the transaction anchor (head-node base
    timestamp) to the record, matching the rendered `+N.NNN` column.
  A float is a valid literal for both interpretations, so overloading
  one name on operand type would make `[@time] > 5` silently mean
  epoch-1970. Separate names keep both readings explicit.
- **A3 — Composes with the existing grammar for free.** Taglists,
  globs, `{level}` filters, negation, and combinators all apply
  unchanged: `not beresp[@delta] > 1.5` = "no late beresp in this
  transaction". Prefix (`:prefix`) does not combine with meta-fields
  (prefix targets payload, meta targets metadata; reject with a
  diagnostic if both appear).
- **A4 — Namespace is extensible.** `[@id]`, `[@len]` are future
  candidates; nothing in this design precludes them. Meta-names match
  case-insensitively, like tags.
- **A5 — Bare presence form is rejected.** `tag[@time]` with no
  comparison is meaningless (every record has a timestamp); compile
  error with a help note, not a vacuous always-true.

## B. Operands and typing

- **B1 — `[@delta]`: numeric seconds.** Int or float, unquoted,
  through the existing `TagOperand` dual-parse. Converted to millis at
  compile time.
- **B2 — `[@time]`: ISO-8601 or epoch.** ISO-8601 string, quoted or
  bare, or epoch seconds as unquoted int/float. ISO stamps require an
  explicit offset or `Z`; naive stamps default to UTC. Rationale: the
  rendered output users copy timestamps from is UTC, and server-local
  interpretation of a query compiled server-side is a silent trap.
- **B3 — Numeric operators only.** `== != < <= > >=`. `eq`/`ne`/`~`/
  `!~` get the existing `diag_incompatible_operator` treatment;
  unparseable time literals get `diag_invalid_operand` at the operand
  span.
- **B4 — Millisecond resolution.** Storage is millis; operands are
  compiled to millis and sub-ms distinctions do not exist. Documented,
  not warned.

## C. Evaluation semantics

- **C1 — Ordinary leaves, existential over the chain.** A meta
  comparison is a `CompiledComparison` variant like any other
  (`TimeCompare { operator, operand_ms }`, `DeltaCompare { .. }`).
  The Kleene three-valued machinery is untouched: the leaf decides
  `True` on the first satisfying record, `Undecided` collapses to
  `False` at `finish()`. Timestamps are monotonically non-decreasing
  within a chain, so `[@delta] > T` can short-circuit mid-chain.
- **C2 — Anchor as caller-supplied context; `TxnCtx` bundle.**
  `[@delta]` needs the transaction anchor at eval time. This is the
  third caller-supplied context value after `xid` and `level`, so the
  `step()`/`finish()`/`matches_record`/`evaluate` signatures fold them
  into one struct: `TxnCtx { xid: Option<Xid>, level: u8, anchor:
  Option<SystemTime> }`. `anchor: None` (channel records, context-less
  per-record matching) makes `[@delta]` comparisons unsatisfiable —
  exactly mirroring the established `xid: None` semantics. `[@time]`
  needs no context and works everywhere, including channel records.
  The matcher already holds the anchor (`NodeView::timestamp()` on the
  chain head).
- **C3 — Transaction duration is `end[@delta]`, not a `@dur` atom.**
  The End record (always issued last, `once`-flagged) is the
  materialized end-of-walk marker, in-band: `end[@delta] >= 2.0` is
  exact duration ≥ 2s, `end[@delta] < 2.0` exact completion under 2s,
  `end[@time]` the completion wall-clock stamp. A dedicated duration
  atom would need new `EvalCtx` state and end-of-walk semantics for
  zero added expressiveness; it is not built.
- **C4 — Negation caveat, documented.** A chain without an End record
  leaves the leaf `Undecided` → `False`: `end[@delta] < 2.0`
  correctly does not match a transaction that never completed
  (presence of End is an implicit conjunct). But
  `not end[@delta] >= 2.0` matches End-less chains vacuously. Duration
  queries should be phrased positively; one doc sentence.

## D. Compile strategy (large registries)

Registries are expected to routinely exceed 128 record types, so the
current expand-every-glob-into-per-type-leaves approach
(`MAX_LEAVES_PER_QUERY = 64`) is unworkable for wildcard forms — this
section is load-bearing, not an optimization. The cap was never a
limit on query breadth; it bounds the number of *distinct predicates*
the two-`u64` `EvalCtx` bitsets track. Glob expansion conflated the
two by minting one leaf per type even when every leaf tests the same
predicate.

Three tiers, chosen per `TagMatch` at compile time:

- **D1 — Catch-all bitset: bare `*` + meta-only comparison.**
  One leaf, no dispatch entries. `CompiledQuery` grows a
  `catch_all: u64` bitset using the engine's universal bit ↔ leaf
  correspondence (bit `i` ↔ `leaves[i]`, as in the dispatch-table
  values and `EvalCtx.decided`/`value`): bit `i` set means leaf `i`
  targets every record regardless of record id. `step()` becomes
  `pending = (dispatch_lookup(id) | catch_all) & !ctx.decided` — the
  leaves to evaluate are (those targeting this record id) ∪ (those
  targeting all records), minus those already decided; the existing
  bit-walk loop consumes the union unchanged. Each wildcard meta term
  occupies one leaf slot, so the cap bounds terms the user wrote, not
  registry size. E.g. `end[@delta] >= 2.0 or *[@delta] > 5.0` compiles
  to `dispatch[end_id] = 0b01`, `catch_all = 0b10`. No registry-
  generation freeze — types registered after query open match
  automatically, preserving `*`'s meaning of "any record, including
  future ones". Level filters ride on the leaf as usual; `once` never
  applies (it is per-record-type metadata).
- **D2 — Shared-dispatch leaf: globs + schema-independent
  comparisons, and name-only globs.** The dispatch table
  (`Vec<(RecordId, u64)>`) already permits many record ids pointing at
  one leaf bit; nothing forces 1:1. `Beresp*[@delta] > 2.0` and plain
  name-only `Beresp*` (today's biggest cap victim — it fails at >64
  matching types right now, timestamps aside) compile to *one* leaf
  registered under every matching id. Cap-free at any registry size;
  frozen at open time like today's globs, now a semantic footnote
  instead of a hard failure.
- **D3 — Per-type leaves: schema-dependent comparisons.**
  `*[status] == 200` still needs a per-type field index and stays
  cap-bound. Acceptable residual: a named-field comparison fanned
  across hundreds of heterogeneous types is semantically dubious, and
  strict glob errors (incompatible glob matches become `CompileError`
  instead of silent exclusion) surface that before the cap becomes the
  user-visible error.
- **D4 — Exact tags are unaffected.** `end[@delta] >= 2.0` is a
  single leaf with a single dispatch entry — duration queries stay in
  the cheapest tier regardless of registry size.

## E. Out of scope

- **E1 — No "now"-relative operands** (`[@age] < 5m`, `now-5m`). For
  a live query "now" is either frozen at open (misleading within a
  minute) or sliding (non-deterministic matching). "The last five
  minutes" is the past-replay window's job (`ReplayMode` + retention,
  replay-design.md) — a query option, not a predicate.
- **E2 — No record-to-record durations** ("time between records A and
  B"). Needs binary joins across leaves — a different evaluation
  model. `[@delta]` plus two clauses approximates most uses.
- **E3 — No auto-close on impossible time windows.** A live query
  `*[@time] < X` after X has passed evaluates forever without
  matching. Harmless; a server-side impossibility detector is a
  possible future optimization, not part of this design.

## F. FFI ripple

- **F1 — Per-record match API gains the anchor.** The logexpect-style
  per-record matching surface on `RUSTY_VESSEL_Log` passes
  `(xid, level)` today; the anchor becomes a third optional context
  value (0 = absent), same optional-context pattern as xid.
- **F2 — Query text is the wire payload; no protocol change.**
  Compilation stays server-side against the registry at open time.

## Known gaps / deferred

- Glob dispatch entries frozen at open time (D2) — a registry-
  generation recompile mechanism would lift it uniformly for all glob
  queries; orthogonal to this design.
- Schema-dependent wildcard comparisons remain cap-bound (D3);
  revisit only if strict-glob errors prove insufficient in practice.
- `[@id]` / `[@len]` meta-fields — namespace reserved, not built.
- Server-side impossibility detection for dead time windows (E3).
