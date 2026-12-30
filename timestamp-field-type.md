# Timestamp field type (`%ts`)

Design summary, drafted 2026-07-24. Generalizes the timestamp concept
from record *metadata* (the `[@time]`/`[@delta]` meta-fields,
query-meta-fields.md) into a payload *field type*: records can declare
wall-clock instants as typed fields and get ISO-8601 query operands,
correct comparison semantics, and time-aware rendering — the same
treatment `%enum` and `%ip` give their domains.

The envelope timestamp answers "when was this record emitted"; a `%ts`
field answers time-valued questions about the *data* — an Expires
deadline, a retry-after instant, a Varnish-Timestamp-style checkpoint.
Today's workaround is `%f64` epoch seconds: queryable only by raw
epoch numbers, rendered as a bare float.

## A. Type and wire representation

- **A1 — Specifier `%ts`, variant `FieldType::Timestamp`.** Epoch
  microseconds in an `i64`: 8-byte slot, natural alignment 8, fitting
  the fixed-field area like any scalar. (`%t` is taken by text; `ts`
  is the specifier.) Signed covers pre-1970 instants; the range is
  ±292,000 years — no time-horizon problem (contrast i64 *nano*
  seconds, which run out in 2262).
- **A2 — Microsecond resolution: chosen over f64 seconds and u64
  millis.** Varnish represents wall clock as a double
  (`VTIM_real()`), whose ULP at today's epoch is ~0.24 µs — i64
  micros captures everything such a double meaningfully carries, so
  the varnishd emit boundary loses only noise (u64 millis would
  visibly truncate varnishlog's six-decimal Timestamp values). A raw
  f64 field would keep bit-fidelity but import float warts into the
  wire format permanently: `==` hits only on bit-identical doubles —
  on the one type where users paste a stamp and expect equality — no
  decimal rendering round-trips exactly, and NaN/Inf become
  representable garbage. Integer micros keep comparisons exact at the
  stated resolution and the C2 round-trip exact.
- **A3 — The envelope stays milliseconds.** The envelope answers
  stream position, not data fidelity, and its per-record delta is a
  `u32` of millis (~49.7-day node window) — the same `u32` in micros
  caps at ~71.6 minutes, so envelope-µs would be a node-layout, wire,
  and FFI change, not a unit swap. The split is coherent because the
  query language has no cross-field comparisons: resolution is a
  per-comparison-site property, `[@time]`/`[@delta]` operands keep
  compiling to millis, `%ts` operands compile to micros, and the two
  never meet in an expression. Stated seam, decided not accidental:
  `[@delta]` measures emission offset at ms; arithmetic between
  rendered `%ts` values carries µs.
- **A4 — Absolute, not envelope-relative.** No delta-to-envelope
  storage compression: payload instants can sit arbitrarily far from
  emission time (an Expires a year out), and tying payload encoding to
  the envelope couples two things the meta-field design deliberately
  kept separate.
- **A5 — No in-band absence sentinel.** Zero is the (odd but valid)
  1970 epoch instant, not "absent". Absence is the optional-field
  bitmap's job: `%ts?` composes like any fixed-size scalar. The 0 =
  absent convention applies to FFI *context* parameters only, never to
  payload.
- **A6 — Registry wire note.** `FieldType` travels serialized on the
  registry channel; a new variant is a wire-visible addition that
  pre-`%ts` consumers cannot deserialize. Same class of change as any
  future type addition — noted, not solved here.

## B. Query semantics

- **B1 — Operand rules identical to `[@time]`.** ISO-8601 string,
  quoted or bare (explicit offset or `Z`; naive stamps read as UTC) or epoch
  seconds as unquoted int/float, compiled to micros. One rule to
  learn: time-valued things take ISO strings or epoch numbers, whether
  envelope meta-field or payload field. The `operand_time_to_millis` /
  `parse_iso8601_millis` pair generalizes to a µs-granularity variant
  (the ISO parser already holds nanos); diagnostics and help text are
  shared.
- **B2 — Numeric operators only.** `== != < <= > >=`; `eq`/`ne`/`~`/
  `!~` get `diag_incompatible_operator`, unparseable time literals get
  `diag_invalid_operand` — all existing paths.
- **B3 — Compiled form mirrors `TimeCompare` with a field index.**
  `TsCompare { field_index, operator, operand_us }`: eval reads the
  `i64`, compares via `compare_i64`. Evaluation-wise this is
  `IntCompare` after operand coercion; a distinct arm exists so the
  compiled-query `Display` renders the operand as ISO-8601 rather than
  raw micros.
- **B4 — Existing field semantics apply unchanged.** Bare
  `tag[when]` is a presence test (`FieldPresent`) — meaningful for
  `%ts?`, trivially true for mandatory fields, exactly like every
  other type (contrast `[@time]`, where bare presence is rejected).
  `:prefix` and subfield indexing stay text-only. Wildcard forms
  (`*[when] >= …`) are schema-dependent comparisons: tier D3 of the
  meta-field design, per-type leaves, cap-bound — a `%ts` field
  changes nothing about compile strategy.

## C. Rendering

- **C1 — Default: absolute ISO-8601 UTC** via the
  `render::time::Absolute` machinery, widened to six fraction digits
  for this type's full resolution. The absolute-on-headers /
  delta-in-transaction convention governs the envelope *column*;
  a payload timestamp is data, and relative rendering of an Expires
  instant against the transaction start would be noise.
- **C2 — One human-facing unit: epoch seconds (or ISO).** Rendered
  output must round-trip into the query language, whose numeric time
  operands read as epoch seconds (B1) — a raw-count rendering (micros
  or millis) would paste back orders of magnitude off, silently. So
  raw counts never appear in rendered output; they exist only in
  storage and on the FFI, which are machine surfaces. Specifiers,
  gated per type in `parse_specifier`: default (none) = ISO-8601; the
  float-style precision form `.N` = epoch seconds with N fraction
  digits (`.6` shows full storage resolution). No decimal-count form,
  no `d`. Both renderings are valid query operands as-is. Later
  additions (e.g. a delta-to-anchor form) ride the display-spec
  mechanism without wire or query changes.
- **C3 — Legacy substitutes `.6` for the ISO default.** The legacy
  emitter is printf-based and cannot format ISO-8601, so where the
  default rendering applies it emits `%.6f` epoch seconds
  (`(double)v / 1e6`) — exactly varnishlog's six-decimal Timestamp
  convention — rather than an ip-style rejection. This is a different
  *notation* of the same seconds value, not a different unit. The
  through-double conversion is exact while the µs count fits a
  double's 53-bit mantissa, i.e. until ~2255 — and past that it is
  varnish's own representation that degrades identically. An explicit
  `.N` in a `display` spec renders identically on both paths; the
  only binary/legacy asymmetry is the default's ISO vs seconds-float
  appearance, inherent to printf, and both forms round-trip into
  queries.

## D. Emitter and FFI

- **D1 — Emit signature: `int64_t` micros by value.** Follows the
  scalar convention (pointer when optional) in both binary and legacy
  generated headers; a varnishd producer converts its VTIM double
  once at the call site. The producer supplies the instant; codegen
  does not default it to "now" — a library must not guess which
  instant a timestamp field means.
- **D2 — Consumer-side structured access.** The client C API's
  per-type reader family (`RUSTY_VESSEL_Record_read_u64`, `read_ip`, …)
  gains `RUSTY_VESSEL_Record_read_ts` returning `int64_t` epoch micros.
  The C surface thus carries the A3 split deliberately: envelope
  context is millis (`anchor_ms`, the descriptor's `timestamp_ms`),
  payload is micros. `RUSTY_VESSEL_Record_field_type` reports the new
  discriminant.

## E. Out of scope

- **E1 — No `%dur` duration type.** Durations are plain seconds and
  `%f64` queries them fine today; a dedicated type would add only
  units-aware rendering. Deferred until rendering demand shows up.
- **E2 — No timezone-aware rendering options.** Output is UTC,
  matching the envelope convention and the operand default.
- **E3 — No envelope widening to micros** (A3): stream position has
  no fidelity case, and the `u32` millis delta would become a
  node-layout, wire, and FFI change for a ~71.6-minute window.

## Known gaps / deferred

- `%dur` (E1).
- Registry-channel `FieldType` versioning for old consumers (A6) —
  a general new-variant problem, not specific to `%ts`.
