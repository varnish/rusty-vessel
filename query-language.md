# Rusty Vessel Query Language Reference

The Rusty Vessel query language selects transactions (and, in per-record
mode, individual records) from the log stream. A query is a boolean
expression over *record matches*, *transaction-ID matches*, and logical
connectives. Queries are compiled against the record-type registry before
use; every error in a query is reported at compile time with a source span
and, where possible, a help note.

Record types are declared by the host, so the names available depend on
what is being queried. Unless noted otherwise, the examples here use
records declared by `varnishd`.

Example:

```
# Slow backend fetches with a 5xx response
BerespStatus >= 500 and Timestamp:Beresp[since_last] > 1.0

# Any transaction that took 2 seconds or more
end[@delta] >= 2.0
```

## 1. Lexical structure

- **Whitespace** — spaces, tabs, and carriage returns separate tokens. A
  backslash at end of line (`\` + newline) continues the line.
- **Comments** — `#` starts a comment running to end of line. A `#`
  inside a quoted string is literal.
- **Newlines** — separate top-level queries. Multiple queries in one
  source are implicitly combined with `or`.
- **Empty input** — a query containing only whitespace and comments
  matches everything.
- **Identifiers** — `[A-Za-z_][A-Za-z0-9_]*`. Used for field names and
  meta-field names.
- **Record names** — `[A-Za-z_][A-Za-z0-9_.]*`: an identifier that may
  also contain dots after its first character. The dot is a naming
  convention for grouping related records (`http.req`, `http.resp`,
  `resp.2xx`); the query engine treats the whole name as one tag and
  attaches no meaning to the dot beyond what the glob forms give:
  `http.*` selects every record starting with `http.`, `*.error` every
  record ending in `.error`.
- **Keywords** — `and`, `or`, `not`, `eq`, `ne`, `xid`, `vxid`. All
  keywords are case-insensitive (`EQ`, `Eq`, and `eq` are equivalent).
  `xid` and `vxid` are reserved: a record type with either name cannot
  be addressed in the record-name position.

Case sensitivity at a glance:

| Element | Sensitivity |
|---|---|
| Keywords (`and`, `eq`, ...) | insensitive |
| Record names and glob patterns | insensitive |
| Field names (`[status]`) | insensitive |
| Meta-field names (`[@time]`) | insensitive |
| Enum variant identifiers | insensitive |
| Enum variant display texts | exact match preferred, else insensitive |
| Record prefix (`:host`) | ASCII-insensitive |
| String comparison values (`eq`/`ne`) | **sensitive** (byte-exact) |
| Regex patterns (`~`/`!~`) | sensitive unless the pattern says otherwise (`(?i)`) |

## 2. Boolean expressions

```
expr  :=  expr ( "or"  | "||" ) expr
       |  expr ( "and" | "&&" ) expr
       |  ( "not" | "!" ) expr
       |  "(" expr ")"
       |  record-match
       |  xid-match
```

Precedence, tightest first: `not`, then `and`, then `or`. Both operators
are left-associative. Parentheses group.

The keyword forms (`and`, `or`, `not`) require whitespace before them so
they cannot glue onto a preceding token; the symbolic forms (`&&`, `||`,
`!`) self-delimit and need none.

Nesting of parentheses and `not` is limited to a depth of 64 by default
(tunable via `ParserOptions::max_depth`); exceeding it is a parse error.

## 3. Record matches

The general form, with every part after the record-name list optional:

```
[{level}] taglist [:prefix] [ [field] ] [operator operand]
```

Examples:

```
reqheader                          # a ReqHeader record exists
{2+}berespstatus == 503            # on a transaction nested 2+ levels deep
reqheader:host ~ "example\\.com"   # header record with prefix "host"
vcl_log:took[1] > 0.5              # first word of a text record's value
timestamp:resp[since_start] > 0.5  # named field, record chosen by prefix
begin[type] eq bereq               # named field of a structured record
*[@delta] > 5.0                    # any record 5s after transaction start
```

### 3.1 Record-name patterns (taglist)

The record-name position accepts a comma-separated list of patterns.
Each pattern is one of:

| Pattern | Meaning | Unlisted types |
|---|---|---|
| `ReqURL` | exact name (case-insensitive) | selected |
| `Beresp*`, `*Error`, `http.*.header` | glob: `*` stands for any run of characters, anywhere and any number of times | not selected |
| `*` | any record (see below) | not selected when it expands |

A bare `*` is not a selection of record types at all: it is true of any
record, exactly as an empty query is.

A comma-separated list (`reqheader,respheader:host`) applies the entire
rest of the match — prefix, field selector, and comparison — to every
listed pattern.

Patterns are resolved against the record-type registry when the query is
compiled. A pattern that matches no registered type is a compile error.
Pattern expansion is frozen at compile time, with one exception: a `*`
used alone or with a meta-field selector keeps its meaning of "any
record", including types registered after the query was compiled. Once
`*` is combined with a field comparison it expands against each matched
type's schema and is frozen like any other pattern.

How strictly the rest of the match is checked depends on how a type was
selected. A type named exactly is held to everything that follows: an
unknown field, a selector of the wrong kind, a prefix it cannot take, or
an operator or operand its field type rejects is a compile error. A type
selected only by a glob is a question rather than a claim: when the
selector, prefix or comparison does not apply to it, it drops out of the
expansion and the query compiles against the types it does fit, so
`http.*[status] > 300` compares the types whose `status` is numeric and
never matches a type whose `status` is a string or which has no `status`
at all. A type matched by both an exact name and a glob is checked
strictly. If every type a glob matched drops out, the query is an error
naming each type and why, so a misspelled field or a wrong operator over
a uniform group is still caught. Two things stay errors under a glob
regardless, since no choice of type can cure them: automatic field
selection that is ambiguous for a matched type (§3.5), and an invalid
regular expression. The types a glob dropped are reported with the
compiled query, each with the pattern that matched it and whether it
lacked what the match names or has it in a shape the match does not
apply to, for the client to present as it sees fit. A query opened
with the `strict_globs` option is instead held to every type its globs
select, as if each were named exactly.

A schema may mark a record type **unlisted**, placing it outside the
documented surface. An exact name still selects it, since naming a type
is deliberate.

### 3.2 Level filter

`{N}`, `{N+}`, or `{N-}` before the record name restricts the match to
transactions at a given level. A transaction's level is the one its
writer opened it at: by convention 1 for a top-level transaction and one
more for each transaction nested in it (e.g. ESI subrequests). Records
outside any transaction are at level 0.

| Form | Matches transactions... |
|---|---|
| `{2}` | at exactly level 2 |
| `{2+}` | at level 2 or deeper |
| `{2-}` | at level 2 or shallower |

Whitespace is allowed inside the braces (`{ 2+ }`) but not between the
number and its `+`/`-` marker.

### 3.3 Record prefix

`:prefix` after the record name filters on the record's prefix. The
prefix value is either an unquoted run of `[A-Za-z0-9+_.*-]` or a
quoted string, and must follow the `:` with no intervening whitespace.
Prefix matching is ASCII case-insensitive, except on an `enum` prefix
field, which resolves the token exact-first like any enum operand.

The prefix applies to two kinds of records:

- **Text records** (a single free-text payload, stored as
  `prefix + delimiter + value`, e.g. a header record holding
  `Host: example.com`): the query prefix is compared against the stored
  prefix. Any comparison then applies to the *value* portion only.
- **Structured records that declare a prefix field**: the schema marks one
  `str` or `enum` field as the record's prefix, and the query prefix is
  matched against that field. Any comparison with no field selector then
  auto-selects the one field the prefix did not consume; a `[field]`
  selector addresses fields by name as usual, the prefix field included.

On an `enum` prefix field the query token names a variant by identifier or
by display text, exactly as an enum operand does elsewhere. The value space
is closed, so a token naming no variant is a **compile error** — unlike a
`str` prefix, whose value space is open and where an unmatched token is a
legitimate query that matches nothing. The error lists the variant
identifiers inline and pairs each declared display text with its identifier
in the help note, so a text that is itself a sentence cannot run into the
list. Every token names at most one variant: a schema whose variants
collide is rejected at registration — identifiers against each other and
texts against identifiers compared case-insensitively, texts against each
other byte-exactly (see §4.2 for why the two differ).

Using `:prefix` on any other record type is a compile error, as is
combining it with a meta-field selector. A structured record is eligible
only because its schema says so — a leading string field is not enough on
its own.

Declaring a prefix field changes nothing for a query that supplies no
prefix: every field stays an auto-selection candidate, so on a two-field
record a bare comparison is still ambiguous and needs a selector.

Because the prefix field is a normal named field, `header:somename` and
`header[name] eq "somename"` address the same bytes — but not with the
same matching. A prefix match is ASCII case-insensitive, while `eq` on a
string field is byte-exact, so `header:Host` matches a record carrying
`host` and `header[name] eq "Host"` does not. On an `enum` prefix field the
two forms *are* equivalent, because both resolve the token against the same
identifier-and-text lookup: `route:in` and `route[dir] eq in` select the
same records, and so do `route:U` and `route[dir] eq 'U'`.

Without a comparison, `tag:prefix` is a presence test: it matches a
transaction containing a record with that prefix.

A record whose only field is its prefix has nothing left to compare, so
`tag:prefix eq value` on it is an error while the presence test
`tag:prefix` still works.

### 3.4 Field selectors

`[...]` after the record name (and optional prefix) selects what the
comparison applies to. Whitespace is allowed inside the brackets.

| Selector | Applies to | Meaning |
|---|---|---|
| `[name]` | structured records | the field with that name (case-insensitive) |
| `[N]` | text records | the Nth whitespace-separated word, counting from 1 (section 5) |
| `[@name]` | any record | record metadata (see section 6) |

Numeric selectors are only valid on text records; structured records
must be addressed by field name, and text records cannot be addressed by
name. Selecting a field that a named record does not have is a compile
error; a type selected only by a glob is skipped instead (§3.1).

Without a comparison, a field selector is a **presence test**:
`begin[subreq_level]` matches if the field is present (relevant for
optional fields — mandatory fields are trivially present), and `vcl_log[3]`
matches if the text has at least 3 words.

### 3.5 Automatic field selection

When a comparison is given without a field selector, the target is
chosen automatically:

- **Text record** — the comparison applies to the full text
  (`prefix + delimiter + value`), or to the value alone when a `:prefix`
  is given.
- **Structured record with exactly one field** — that field.
- **Structured record with a `:prefix` and exactly one field besides the
  prefix field** — that remaining field, wherever it sits in the
  declaration order.
- **Anything else** — compile error (`ambiguous field`); add a `[field]`
  selector.

## 4. Comparisons

### 4.1 Operators

| Operator | Class | Meaning |
|---|---|---|
| `==` `!=` `<` `<=` `>` `>=` | numeric | numeric comparison |
| `eq` `ne` | string | byte-exact string (in)equality, case-sensitive |
| `~` `!~` | regex | regular-expression (non-)match |

`=` alone is not an operator; the compiler suggests `==` or `eq`.
Regular expressions use Rust `regex` crate syntax; invalid patterns are
compile errors.

A query opened with the `caseless` option compares `eq` and `ne`
ignoring ASCII case, and matches `~` and `!~` ignoring Unicode case.
The other operators are unaffected.

### 4.2 Operands

An operand is either a quoted string or an unquoted literal.

- **Quoted** — `"..."` or `'...'`. Supported escapes: `\\` `\"` `\'`
  `\n` `\t` `\r` `\f`. A raw newline inside a string, an unterminated
  string, or an unknown escape is a parse error.
- **Unquoted** — everything up to the next whitespace or one of
  `# \ & | ( ) " '`. Those are the only characters that can follow an
  operand (a connective, a closing parenthesis, a comment, a line
  continuation) plus the quotes, so IP addresses (`::1`, `10.0.0.0/8`),
  `host:port`, media types, ISO-8601 timestamps and URL paths can all be
  written bare. A value containing whitespace, `&` (a second URL query
  parameter, say) or a regex with `(`, `|` or `\` requires quoting.

The unquoted *prefix* (section 3.3) is stricter than the unquoted
operand because it is followed by a selector or an operator, so `[`,
`=`, `<` and the like would be ambiguous there.

Every operand is additionally interpreted as an integer (`i128`) and as a
float (`f64`) when the text parses as one. Which interpretation is used
depends on the field type being compared (next section). The integer
width is `i128` so that one representation spans every field type
exactly: a `u64` above `i64::MAX` and a negative `i64` both fit, and the
compiler narrows to the field's own range when it compiles the
comparison.

An integer operand may carry a base prefix — `0x`, `0o` or `0b`,
case-insensitive, with an optional sign: `0xff`, `0XFF`, `-0x10`,
`0o377`, `0b11111111`. These are the bases a field can be *displayed*
in, so a field rendered as hex can be queried as hex, and
`0xffffffffffffffff` addresses the top of a `u64` without counting
digits. Bare hex digits are not enough (`ff` is a string, not 255) and
the prefix belongs to the integer interpretation alone: a string field
compared with `eq 0xff` still matches those four characters.

### 4.3 Typing rules

The compiler knows each field's type from the registry and rejects
operator/operand combinations that don't apply — at compile time, not
silently at match time.

| Field type | `==` `!=` `<` ... | `eq` `ne` | `~` `!~` |
|---|---|---|---|
| integer (`u8`–`u64`, `i8`–`i64`) | yes (int or float operand) | rejected | against the rendered decimal value |
| float (`f32`, `f64`) | yes (int operand promoted) | rejected | against the rendered value |
| string | rejected¹ | byte equality | against the string value |
| enum | `==`/`!=` only² | variant name or display text³ | against variant names/texts⁴ |
| IP address | `==`/`!=` only, address or CIDR block⁵ | rejected⁵ | against the rendered address |
| text record | numeric if both sides parse, else lexicographic⁶ | byte equality | against the selected text |

1. Numeric comparison of a string field would silently canonicalise
   values like `"0200"` and `"200"`; use `eq` or a regex instead.
2. Ordering operators (`<` etc.) are rejected on enums — neither
   alphabetical nor storage-index order is well-defined intent. With an
   integer operand, `==`/`!=` compare the raw stored value; with a
   non-numeric operand they behave like `eq`/`ne`.
3. The operand must name an existing variant, by identifier or by its
   declared display text; an unknown name is a compile error listing the
   valid tokens. See **Enum tokens match exact-first** below for how case
   is handled.
4. The pattern is matched against variant identifiers and display texts
   when the query is compiled, producing a value set. A pattern matching
   zero variants is allowed (forward-compatible queries).
5. The operand is an IPv4 or IPv6 address, or a CIDR block such as
   `10.0.0.0/8` or `2001:db8::/32`, which matches every address with
   that prefix; host bits set in the operand are ignored. The
   comparison is on the parsed address, not its text, so like a
   timestamp field it takes only the numeric operators: `1.2.3.4` and
   `::ffff:1.2.3.4` compare equal, which is not the byte-exact equality
   `eq` promises. Ordering operators are rejected. `::ffff:0:0/96` is
   every IPv4 address. An absent optional field never matches, even
   against `::/0`.
6. See section 5.

**An integral operand must fit the field.** `70000` on a `u16`, `-1` on
any unsigned field, or a literal too wide even for `i128` is a compile
error, not a comparison that can never match. An enum accepts any value a
byte can hold, including an index the schema has yet to declare, on the
same forward-compatibility grounds as note 4. A *fractional* operand is
not covered by this rule: `> 1.5` on an integer field still compares as a
float, since it says something no integral operand can.

**Enum tokens match exact-first.** A token names the variant whose
identifier or display text it *equals*; failing that, the one it equals
ignoring ASCII case. Both ways of arriving at a token are served: a
display text copied off a rendered line means the variant it was copied
from, and an identifier typed from memory in the wrong case still
resolves.

The order matters only where two texts differ solely in case, which
registration permits so that letter case can itself carry meaning — a
single-character display has little else to work with:

```toml
{ name = "decompress",      text = "U" }   # output kept
{ name = "decompress_test", text = "u" }   # output discarded
```

`eq 'U'` and `eq 'u'` then select different records, while `eq decompress`
and `eq DECOMPRESS` both select the first — identifiers can never differ
only by case, so nothing is lost by folding them.

If a token equals no text but folds onto *several* (texts `Ab` and `aB`,
token `AB`), it is reported as an unknown variant rather than resolved to
a guess; the help note lists each variant beside its text so the
available spellings are visible.

**Absent values never match.** If an optional field is absent (or a
value cannot be read), the comparison is false regardless of operator —
including the negated forms `!=`, `ne`, and `!~`. To reason about
absence, use the bare presence form (`tag[field]`) or `not`.

## 5. Text records

A text record carries a single free-text payload with an optional
`prefix + delimiter` head (the legacy VSL record shape, e.g.
`Host: example.com`). Queries address it as follows:

- **No selector** — the comparison target is the full text including
  prefix and delimiter. With a `:prefix`, the target narrows to the
  value after the delimiter.
- **`[N]` selector** — the target is the Nth whitespace-separated word,
  counting from 1, of the full text, or of the value with a `:prefix`.
  A missing word fails the match (and the bare form `tag[N]` tests that
  the word exists).

Comparison semantics on the selected text:

- `eq` / `ne` — byte-exact equality.
- `~` / `!~` — regex over the text. A value that is not valid UTF-8
  cannot be matched and fails both `~` and `!~`.
- `==` `!=` `<` `<=` `>` `>=` — if the operand is numeric and the
  target text parses as a number, the comparison is numeric; otherwise
  it falls back to byte-lexicographic ordering against the operand text.

```
vcl_log:took[1] > 0.5        # word 1 after "took: ", numerically
reqheader:host eq "example.com"
vcl_log ~ "^took: "          # full text, prefix and delimiter included
```

## 6. Meta-fields

Meta-fields address record *metadata* rather than payload, via the `@`
sigil in the field-selector position. The `@` namespace is disjoint from
schema field names, so meta-fields can never collide with a record's own
fields. Names are case-insensitive.

| Meta-field | Meaning | Operand |
|---|---|---|
| `[@time]` | the record's absolute wall-clock timestamp | epoch seconds (int/float) or an ISO-8601 stamp |
| `[@delta]` | seconds from transaction start to the record | seconds as int or float |

```
*[@time] >= "2026-07-23T10:15:00Z"   # anything logged after this instant
beresp*[@delta] > 2.0                # a Beresp-ish record over 2s in
end[@delta] >= 2.0                   # transaction duration >= 2s
```

Rules:

- Only the numeric operators apply (`==` `!=` `<` `<=` `>` `>=`).
- A comparison is required: bare `tag[@time]` is a compile error, since
  every record carries the metadata and the test would always match.
- `:prefix` does not combine with meta-fields (prefix filters payload).
- ISO-8601 stamps without a UTC offset are read as UTC, matching the
  rendered output timestamps. Resolution is milliseconds; finer
  distinctions do not exist in storage and operands are rounded.
- Meta-fields compose with everything else: taglists, globs, levels,
  `not`, and the connectives.

`[@delta]` is measured from the transaction anchor (the transaction's
start time). In contexts with no transaction — channel records, or
per-record matching without an anchor — `[@delta]` comparisons are
unsatisfiable, mirroring how `xid` comparisons behave without a
transaction ID. `[@time]` needs no context and works everywhere.

**Duration idiom.** The `End` record is written once, last, in every
completed transaction, so `end[@delta]` reads as "transaction duration":
`end[@delta] >= 2.0` matches transactions that took at least 2 seconds.
Phrase duration queries positively: `not end[@delta] >= 2.0` also
matches transactions that never completed (no `End` record leaves the
inner term unsatisfied, and `not` flips it to true).

## 7. Transaction-ID matches

```
xid  <op> N
vxid <op> N
```

`xid` and `vxid` are synonyms. `N` is an unsigned decimal integer and
`<op>` one of the numeric operators (`==` `!=` `<` `<=` `>` `>=`). The
comparison is against the transaction's ID; records evaluated without a
transaction context (e.g. channel records) never satisfy any `xid`
comparison, not even `!=`.

## 8. Evaluation model

A query is normally evaluated against one transaction at a time, walking
its records in order.

- **Record-match terms are existential.** `requrl ~ "^/api/"` is true if
  *some* record of the transaction satisfies it. Two terms joined with
  `and` may be satisfied by two different records.
- **Early decision.** Terms resolve to true the moment a satisfying
  record is seen; the engine short-circuits the walk as soon as the
  whole expression is decided.
- **End of walk.** Terms still unresolved when the transaction ends
  count as false. `not requrl` is therefore true exactly when no record
  satisfied `requrl`.
- **`once` records.** Record types declared as at-most-once-per-
  transaction decide their term immediately: if the one occurrence fails
  the comparison, the term is false without waiting for the walk to end.
  The outcome is the same as end-of-walk resolution, just earlier.

**Per-record matching.** The same compiled query can be applied to a
single record paired with a caller-supplied transaction context (ID,
level, anchor). This evaluates the query as if the record were a
one-record transaction: terms naming other record types resolve to
false, and `xid`/`[@delta]` terms depend on the supplied context.

## 9. Errors and limits

Compilation validates the query against the registry and reports every
problem with a source span, a message, and usually a help note. All of
the following are compile errors, never silent no-matches:

- syntax errors, unterminated strings, invalid escapes;
- record patterns matching no registered type — with a near-miss
  suggestion when one registered name is close enough, unlisted types
  excluded from the candidates;
- globs whose matches are all unlisted types (the error names them, an
  exact name being the way to reach one);
- unknown field names, numeric selectors on structured records, named
  selectors on text records;
- operators or operands incompatible with the field type (including
  unknown enum variant names, unparseable IP or time literals);
- invalid regular expressions;
- ambiguous automatic field selection;
- `:prefix` on records that are neither a text payload nor declare a
  prefix field, or combined with a meta-field;
- a `:prefix` token naming no variant of an `enum` prefix field;
- bare meta-field selectors without a comparison.

These rules apply per matched record type. A type named exactly reports
every one of them. A type selected only by a glob is skipped rather than
reported for the schema-dependent ones (unknown field, selector kind,
prefix, operator or operand against the field type), and the pattern is
an error only when no type survives; ambiguous automatic field selection
and invalid regular expressions are reported regardless (§3.1).

Structural limits:

- Parenthesis/`not` nesting: 64 (default, tunable). An expression a
  client joins from several sources may nest 128 levels in all.
- A regex may take at most 200 KiB compiled. Counted repetitions
  multiply its size, and `\w`, `\d` and `.` cover all of Unicode, so
  `^\w{1,255}$` is too large where `^[0-9A-Za-z_]{1,255}$` is not.
- Each query may use at most 64 *leaves* (compiled record-match slots).
  Name-only matches and meta-field comparisons share a single leaf no
  matter how many types a pattern expands to, so they never press
  against the cap. Field comparisons need one leaf per matched record
  type (each type has its own schema), so a wide glob combined with a
  field comparison can exceed the cap; the fix is to narrow the pattern
  or split the query.

## 10. Grammar summary

```
query        :=  expr ( NEWLINE expr )*          # newline-joined = OR
expr         :=  or-expr
or-expr      :=  and-expr ( ("or" | "||") and-expr )*
and-expr     :=  not-expr ( ("and" | "&&") not-expr )*
not-expr     :=  ("not" | "!") not-expr | primary
primary      :=  "(" expr ")" | xid-match | record-match

xid-match    :=  ("xid" | "vxid") num-op integer
record-match :=  [ level ] taglist [ prefix ] [ selector ] [ comparison ]

level        :=  "{" integer [ "+" | "-" ] "}"
taglist      :=  tag-pattern ( "," tag-pattern )*
tag-pattern  :=  record-name | glob | "*"
record-name  :=  [A-Za-z_][A-Za-z0-9_.]*
glob         :=  [A-Za-z_*][A-Za-z0-9_.*]*      # at least one "*"; runs of "*" collapse
prefix       :=  ":" ( unquoted-prefix | string )
selector     :=  "[" ( integer | ident | "@" ident ) "]"
comparison   :=  operator operand

operator     :=  num-op | "eq" | "ne" | "~" | "!~"
num-op       :=  "==" | "!=" | "<" | "<=" | ">" | ">="
operand      :=  unquoted-operand | string
unquoted-prefix  :=  [A-Za-z0-9+_.*-]+
unquoted-operand :=  [^ \t\r\n#\\&|()"']+
string       :=  '"' ... '"' | "'" ... "'"       # escapes: \\ \" \' \n \t \r \f
ident        :=  [A-Za-z_][A-Za-z0-9_]*
```

Keywords and identifiers are case-insensitive throughout; comments run
from `#` to end of line; `\` at end of line continues the line.
