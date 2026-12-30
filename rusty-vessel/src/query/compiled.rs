// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::collections::HashMap;
use std::time::SystemTime;

use crate::format::{RecordId, Xid};
use crate::node::record::{field_position, text_word};
use crate::node::{Chain, NodeView, Record, RecordMeta, StoreView, enum_variants_named};
use crate::protocol::FieldType;
use crate::registry::SchemaRegistry;

use super::diagnostic::{Diagnostic, Span};
use super::{
    CompileOptions, Expression, MetaField, SkipKind, SkippedType, TagExpression, TagField,
    TagLevel, TagLevelScope, TagMatch, TagOperand, TagOperator, TagPattern, XidOperator,
};

/// Render a non-Str field value into a stack-allocated buffer for regex matching.
/// Returns the number of bytes written, or 0 on failure. Truncates if the
/// value doesn't fit (unlikely - numeric/IP values are short).
fn render_field_to_buf(
    field: &crate::protocol::FieldDescriptor,
    data: &[u8],
    buf: &mut [u8],
) -> usize {
    use std::io::Write;
    let mut cursor = std::io::Cursor::new(buf);
    let ok = match &field.field_type {
        FieldType::U8 | FieldType::Enum(_) => field
            .read_u8(data)
            .ok()
            .and_then(|v| write!(cursor, "{v}").ok()),
        FieldType::U16 => field
            .read_u16(data)
            .ok()
            .and_then(|v| write!(cursor, "{v}").ok()),
        FieldType::U32 => field
            .read_u32(data)
            .ok()
            .and_then(|v| write!(cursor, "{v}").ok()),
        FieldType::U64 => field
            .read_u64(data)
            .ok()
            .and_then(|v| write!(cursor, "{v}").ok()),
        FieldType::I8 => field
            .read_i8(data)
            .ok()
            .and_then(|v| write!(cursor, "{v}").ok()),
        FieldType::I16 => field
            .read_i16(data)
            .ok()
            .and_then(|v| write!(cursor, "{v}").ok()),
        FieldType::I32 => field
            .read_i32(data)
            .ok()
            .and_then(|v| write!(cursor, "{v}").ok()),
        FieldType::I64 => field
            .read_i64(data)
            .ok()
            .and_then(|v| write!(cursor, "{v}").ok()),
        FieldType::F32 => field
            .read_f32(data)
            .ok()
            .and_then(|v| write!(cursor, "{v}").ok()),
        FieldType::F64 => field
            .read_f64(data)
            .ok()
            .and_then(|v| write!(cursor, "{v}").ok()),
        FieldType::IpAddr => field
            .read_ip(data)
            .ok()
            .and_then(|v| write!(cursor, "{v}").ok()),
        // Regex matches see the default rendering: ISO 8601 UTC.
        FieldType::Timestamp => field
            .read_ts(data)
            .ok()
            .and_then(|v| write!(cursor, "{}", crate::render::time::AbsoluteMicros(v)).ok()),
        FieldType::Str | FieldType::Text => return 0, // handled separately
    };
    if ok.is_some() {
        cursor.position() as usize
    } else {
        0
    }
}

// Diagnostic builders for each kind of compile-time error. Grouped here so the
// emit sites downstream stay compact and consistent.

/// Edit distance between two ASCII-lowercased names, used only to rank
/// near-miss record and field names for a suggestion.
fn levenshtein(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.is_empty() {
        return b.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The candidate name closest to `token`, or `None` when nothing is near
/// enough to be worth offering. The tolerance scales with the token's length,
/// so a short name admits one edit and a long one up to three, and an
/// unrelated token gets no suggestion rather than a nonsensical one. Ties
/// break on the name so the suggestion does not depend on store slot order.
fn nearest_name<'a>(token: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let token = token.to_ascii_lowercase();
    let limit = token.len().max(3) / 3;
    candidates
        .iter()
        .map(|name| (levenshtein(&token, &name.to_ascii_lowercase()), *name))
        .filter(|(distance, _)| *distance <= limit)
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)))
        .map(|(_, name)| name)
}

fn diag_unknown_tag(patterns: &[TagPattern], types: &[&RecordMeta]) -> Diagnostic {
    let mut iter = patterns.iter();
    let first = iter.next().expect("unknown_tag requires >= 1 pattern");
    let mut d = Diagnostic::new(first.span(), "no matching record", "unknown record tag");
    for p in iter {
        d = d.with_primary(p.span(), "no matching record");
    }
    // Names the query author could plausibly have meant. Unlisted records are
    // left out: they compile when named exactly, so omitting them here only
    // declines to advertise a type outside the documented surface.
    let candidates: Vec<&str> = types
        .iter()
        .filter(|m| !m.unlisted())
        .map(|m| m.name())
        .collect();
    // Only exact patterns can be a misspelling of one name; a glob that
    // matched nothing is a pattern that selected an empty set, not a typo.
    let suggestions: Vec<(&str, &str)> = patterns
        .iter()
        .filter_map(|p| match p {
            TagPattern::Exact { value, .. } => {
                nearest_name(value, &candidates).map(|name| (value.as_str(), name))
            }
            _ => None,
        })
        .collect();
    d.with_help(match suggestions.as_slice() {
        [] => "check the registered record types against the query".to_string(),
        [(_, name)] => format!("did you mean `{name}`?"),
        many => {
            let width = many.iter().map(|(typed, _)| typed.len()).max().unwrap_or(0);
            let mut out = String::from("did you mean:");
            for (typed, name) in many {
                out.push_str(&format!("\n  {typed:<width$} -> `{name}`"));
            }
            out
        }
    })
}

/// A glob whose only matches were unlisted record types. Reporting no match
/// would be false, so the names are given: the pattern already targeted them,
/// and an exact tag is the way to query one.
/// The one-line reason a skipped type gives: the diagnostic's primary
/// label, which names the type and what did not fit.
fn skip_detail(d: &Diagnostic) -> String {
    d.primaries
        .first()
        .map(|l| l.message.as_str())
        .unwrap_or(d.message.as_str())
        .to_string()
}

/// Every type a glob expanded to was skipped, so the match selects
/// nothing. The help summarises the first reason per type.
fn diag_glob_no_survivors(
    span: Span,
    skipped: &[(&RecordMeta, Vec<(SkipKind, Diagnostic)>)],
) -> Diagnostic {
    let reasons: Vec<String> = skipped
        .iter()
        .map(|(meta, reasons)| format!("`{}`: {}", meta.name(), skip_detail(&reasons[0].1)))
        .collect();
    Diagnostic::new(
        span,
        "every record type this pattern matched was skipped",
        "no matched record type accepts this match",
    )
    .with_help(format!("skipped {}", reasons.join("; ")))
}

fn diag_only_unlisted_matched(patterns: &[TagPattern], unlisted: &[&str]) -> Diagnostic {
    let mut iter = patterns.iter();
    let first = iter.next().expect("only_unlisted requires >= 1 pattern");
    let mut d = Diagnostic::new(
        first.span(),
        "matches only unlisted records",
        "no listed record matched",
    );
    for p in iter {
        d = d.with_primary(p.span(), "matches only unlisted records");
    }
    let names: Vec<String> = unlisted.iter().map(|n| format!("`{n}`")).collect();
    d.with_help(format!(
        "globs select only listed record types; name one exactly to query it: {}",
        names.join(", ")
    ))
}

fn diag_incompatible_prefix(
    prefix_span: Option<Span>,
    tag_list_span: Span,
    tag_name: &str,
) -> Diagnostic {
    let primary = prefix_span.unwrap_or(tag_list_span);
    let mut d = Diagnostic::new(
        primary,
        format!("record `{tag_name}` declares no prefix field"),
        "prefix not supported on this record",
    )
    .with_help("prefix queries apply to text records and to records whose schema marks a string or enum field as the prefix");
    if prefix_span.is_some() {
        d = d.with_label(tag_list_span, "from this taglist");
    }
    d
}

/// A prefix token that named no variant of an `enum` prefix field. Unlike a
/// `%s` prefix, whose value space is open, an enum's is closed - so a token
/// outside it is a mistake the compiler can name, and the label spells out
/// the identifiers while the help note pairs them with their texts.
fn diag_unknown_prefix_variant(
    prefix_span: Option<Span>,
    tag_list_span: Span,
    tag_name: &str,
    field_name: &str,
    token: &str,
    variants: &[String],
    variant_texts: &[Option<String>],
) -> Diagnostic {
    let primary = prefix_span.unwrap_or(tag_list_span);
    let mut d = Diagnostic::new(
        primary,
        format!(
            "expected one of: {}, got `{token}`",
            enum_identifier_list(variants)
        ),
        format!("invalid prefix for `{tag_name}.{field_name}`"),
    );
    if let Some(help) = enum_text_table(variants, variant_texts) {
        d = d.with_help(help);
    }
    d
}

fn diag_no_fields(m: &TagMatch, tag_name: &str) -> Diagnostic {
    let primary = m
        .field
        .as_ref()
        .map(|f| f.span())
        .unwrap_or(m.tag_list_span);
    Diagnostic::new(
        primary,
        format!("record `{tag_name}` has no fields to match"),
        "no fields on this record",
    )
}

fn diag_ambiguous_field(m: &TagMatch, tag_name: &str, field_count: usize) -> Diagnostic {
    Diagnostic::new(
        m.tag_list_span,
        format!("record `{tag_name}` has {field_count} fields"),
        "ambiguous field",
    )
    .with_help("disambiguate with a `[field]` selector")
}

fn diag_text_field_by_name(field_span: Span, tag_name: &str, field_name: &str) -> Diagnostic {
    Diagnostic::new(
        field_span,
        format!("text record `{tag_name}` has no named field `{field_name}`"),
        "named field not supported on text records",
    )
    .with_help("text records expose subfields only by numeric index")
}

fn diag_regex_too_large(operand_span: Span, pattern: &str) -> Diagnostic {
    Diagnostic::new(
        operand_span,
        format!("the compiled regex exceeds {MAX_REGEX_SIZE} bytes"),
        format!("regex `{pattern}` is too large"),
    )
    .with_help(
        "lower the counts in repetitions such as `{0,100}`; `\\w`, `\\d` and `.` match all of \
         Unicode, and an ASCII class such as `[0-9A-Za-z_]` is much smaller",
    )
}

fn diag_invalid_regex(operand_span: Span, pattern: &str, error: &str) -> Diagnostic {
    Diagnostic::new(
        operand_span,
        format!("invalid regex: {error}"),
        format!("bad regex `{pattern}`"),
    )
}

fn diag_incompatible_operator(
    operator_span: Span,
    operator: &TagOperator,
    tag_name: &str,
    field_name: &str,
    field_type: &str,
) -> Diagnostic {
    Diagnostic::new(
        operator_span,
        format!(
            "operator `{}` does not apply to {field_type} fields",
            fmt_operator(operator)
        ),
        format!("incompatible operator on `{tag_name}.{field_name}`"),
    )
}

fn diag_invalid_operand(
    operand_span: Span,
    expected: &str,
    operand: &str,
    tag_name: &str,
    field_name: &str,
) -> Diagnostic {
    Diagnostic::new(
        operand_span,
        format!("expected {expected}, got `{operand}`"),
        format!("invalid operand for `{tag_name}.{field_name}`"),
    )
}

/// An integral operand outside what the field's storage can hold. No
/// stored value can satisfy it, so it is a compile error rather than a
/// comparison that silently never matches - and rather than a float
/// comparison, which would round the operand and match its neighbours.
fn diag_operand_out_of_range(
    operand_span: Span,
    operand: &str,
    lo: i128,
    hi: i128,
    tag_name: &str,
    field_name: &str,
) -> Diagnostic {
    Diagnostic::new(
        operand_span,
        format!("operand `{operand}` is outside the range of `{tag_name}.{field_name}`"),
        "operand out of range",
    )
    .with_help(format!("the field holds {lo}..={hi}"))
}

/// The record's field selectors as diagnostic prose, so a selector error
/// names every field the author could have written.
fn field_list(fields: &[crate::protocol::FieldDescriptor]) -> String {
    fields
        .iter()
        .map(|f| format!("`[{}]`", f.name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A field name the record does not have. The help lists the fields, led by
/// a near-miss suggestion when one name is close enough to be a typo.
fn diag_unknown_field(
    field_span: Span,
    tag_name: &str,
    field_name: &str,
    fields: &[crate::protocol::FieldDescriptor],
) -> Diagnostic {
    let candidates: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    let help = match nearest_name(field_name, &candidates) {
        Some(name) => format!(
            "did you mean `{name}`? valid fields: {}",
            field_list(fields)
        ),
        None => format!("valid fields: {}", field_list(fields)),
    };
    Diagnostic::new(
        field_span,
        format!("record `{tag_name}` has no field `{field_name}`"),
        "unknown field",
    )
    .with_help(help)
}

/// Numeric field selectors are only accepted on text records; every other
/// record must be addressed by field name, which the help lists. A record with
/// no fields at all never reaches here - `diag_no_fields` catches it first.
fn diag_numeric_field_not_allowed(
    field_span: Span,
    fields: &[crate::protocol::FieldDescriptor],
) -> Diagnostic {
    Diagnostic::new(
        field_span,
        "numeric field selectors are only supported on text records",
        "numeric field selector not allowed",
    )
    .with_help(format!("select a field by name: {}", field_list(fields)))
}

fn diag_unknown_meta(field_span: Span, name: &str) -> Diagnostic {
    Diagnostic::new(
        field_span,
        format!("no meta-field named `@{name}`"),
        "unknown meta-field",
    )
    .with_help(format!("valid meta-fields: {}", meta_field_list()))
}

/// The meta-field set as diagnostic prose, enumerated from [`MetaField::ALL`]
/// so a new selector needs no edit here.
fn meta_field_list() -> String {
    MetaField::ALL
        .iter()
        .map(|f| format!("`[@{}]` ({})", f.name(), f.summary()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn diag_meta_requires_comparison(field_span: Span) -> Diagnostic {
    Diagnostic::new(
        field_span,
        "meta-field selectors require a comparison",
        "missing comparison",
    )
    .with_help("every record carries this metadata, so a bare presence test would always match")
}

fn diag_meta_with_prefix(prefix_span: Option<Span>, field_span: Span) -> Diagnostic {
    let primary = prefix_span.unwrap_or(field_span);
    let mut d = Diagnostic::new(
        primary,
        "prefix does not combine with meta-field selectors",
        "prefix not supported here",
    )
    .with_help("a `:prefix` filters record payload; meta-fields address record metadata");
    if prefix_span.is_some() {
        d = d.with_label(field_span, "meta-field selector here");
    }
    d
}

fn diag_meta_operator(operator_span: Span) -> Diagnostic {
    Diagnostic::new(
        operator_span,
        "operator does not apply to meta-field values",
        "incompatible operator",
    )
    .with_help("meta-field comparisons are numeric: ==, !=, <, <=, >, >=")
}

fn diag_meta_operand(operand_span: Span, expected: &str, operand: &str) -> Diagnostic {
    Diagnostic::new(
        operand_span,
        format!("expected {expected}, got `{operand}`"),
        "invalid operand for meta-field",
    )
}

/// The match at `span` needs `needed` leaves and the query cannot fit
/// them.
fn diag_too_many_leaves(span: Span, needed: usize) -> Diagnostic {
    let label = if needed == 1 {
        "this match needs one more leaf".to_string()
    } else {
        format!("this pattern expands to {needed} record types, one leaf each")
    };
    Diagnostic::new(span, label, "leaf cap exceeded").with_help(format!(
        "a query may hold {MAX_LEAVES_PER_QUERY} leaves; split it into several queries or \
         narrow the pattern to match fewer record types"
    ))
}

fn diag_too_deep() -> Diagnostic {
    Diagnostic::new(
        Span::in_source(0, 0, 0),
        format!("the query nests more than {MAX_PREDICATE_HEIGHT} levels deep"),
        "query nests too deeply",
    )
    .with_help("simplify the query, or split it into several queries")
}

/// A compiled comparison operation with pre-resolved field index.
enum CompiledComparison {
    /// Constant result - used for error-recovery paths.
    Const(bool),
    /// Presence test for a bare field selector (`tag[field]`).
    /// Mandatory fields are trivially present.
    FieldPresent { field_index: usize },
    /// Enum field optimized to a set of matching u8 values.
    EnumSet {
        field_index: usize,
        values: Vec<u8>,
        negate: bool,
    },
    /// Pre-compiled regex match. `caseless` says the regex was compiled
    /// case-insensitively, for display.
    Regex {
        field_index: usize,
        regex: regex::Regex,
        negate: bool,
        caseless: bool,
    },
    /// Integer field with pre-coerced operand - no FieldValue wrapping.
    /// The operand is `i128` so a `u64` field compares against its whole
    /// range without the sign wrap an `i64` would impose; compilation has
    /// already checked it against the field's own range, so the compare
    /// is exact.
    IntCompare {
        field_index: usize,
        operator: TagOperator,
        operand: i128,
    },
    /// Float field with pre-coerced operand - no FieldValue wrapping.
    FloatCompare {
        field_index: usize,
        operator: TagOperator,
        operand: f64,
    },
    /// Record wall-clock timestamp (`[@time]`) against epoch millis.
    TimeCompare {
        operator: TagOperator,
        operand_ms: i64,
    },
    /// Record offset from the transaction anchor (`[@delta]`) against
    /// millis. Unsatisfiable without an anchor in the eval context.
    DeltaCompare {
        operator: TagOperator,
        operand_ms: i64,
    },
    /// Timestamp field (`%ts`) with the operand pre-coerced to epoch
    /// micros.
    TsCompare {
        field_index: usize,
        operator: TagOperator,
        operand_us: i64,
    },
    /// IP address field against an address or CIDR block. The operand is
    /// pre-parsed into the store's 16-byte IPv6-mapped form and masked to
    /// its prefix at compile time, so evaluation is one masked compare
    /// of the raw slot. A plain address is the full-length prefix.
    IpCompare {
        field_index: usize,
        /// The 16 bytes as one big-endian integer, already masked.
        operand: u128,
        /// Top `prefix_len` bits set; `u128::MAX` for a plain address.
        mask: u128,
        /// Prefix length over the 16-byte form (an IPv4 `/n` is `96+n`).
        /// Kept for display; the compare uses `mask`.
        prefix_len: u8,
        negate: bool,
    },
    /// String field with pre-computed bytes for eq/ne - avoids UTF-8
    /// conversion. `caseless` folds ASCII case.
    StrCompare {
        field_index: usize,
        operand_bytes: Vec<u8>,
        negate: bool,
        caseless: bool,
    },
    /// Varnishlog-compatible text comparison with optional prefix and subfield.
    TextCompare {
        /// Query prefix to match (pre-lowercased). None = no prefix filter.
        prefix: Option<String>,
        /// 1-based whitespace subfield index. None = full text.
        subfield: Option<usize>,
        /// None = name/prefix-only match (no value comparison).
        comparison: Option<TextCompareExpr>,
    },
    /// Prefix match on a non-text record that declares a prefix field.
    /// Case-insensitive match on that field, then delegate to inner comparison.
    WithPrefix {
        /// Index of the schema's prefix field, resolved at compile time so
        /// evaluation neither rescans the descriptors nor rechecks the shape.
        field_index: usize,
        /// What the query prefix resolved to for this field's type.
        target: PrefixTarget,
        /// Inner comparison on the remaining fields. None = prefix-only match.
        inner: Option<Box<CompiledComparison>>,
    },
}

/// What a query `:prefix` resolved to, per the prefix field's type.
///
/// Resolution happens once at compile time, so evaluation never parses the
/// query token or inspects the field's type again.
#[derive(Debug)]
enum PrefixTarget {
    /// `%s` prefix field: the token pre-lowercased, compared
    /// case-insensitively against the stored bytes. The value space is open,
    /// so any token is legitimate and may simply match nothing.
    Text(String),
    /// `enum` prefix field: the variant indices the token named. The value
    /// space is closed, so a token naming none of them is a compile error
    /// and never reaches here.
    Variants(Vec<u8>),
}

/// Pre-compiled expression for TextCompare value matching.
struct TextCompareExpr {
    operator: TagOperator,
    operand: TagOperand,
    /// Pre-compiled regex if operator is ~/!~.
    regex: Option<regex::Regex>,
    /// eq/ne fold ASCII case, and the regex was compiled
    /// case-insensitively.
    caseless: bool,
}

impl std::fmt::Debug for CompiledComparison {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Const(b) => f.debug_tuple("Const").field(b).finish(),
            Self::FieldPresent { field_index } => f
                .debug_struct("FieldPresent")
                .field("field_index", field_index)
                .finish(),
            Self::EnumSet {
                field_index,
                values,
                negate,
            } => f
                .debug_struct("EnumSet")
                .field("field_index", field_index)
                .field("values", values)
                .field("negate", negate)
                .finish(),
            Self::Regex {
                field_index,
                regex,
                negate,
                caseless,
            } => f
                .debug_struct("Regex")
                .field("field_index", field_index)
                .field("pattern", &regex.as_str())
                .field("negate", negate)
                .field("caseless", caseless)
                .finish(),
            Self::IntCompare {
                field_index,
                operator,
                operand,
            } => f
                .debug_struct("IntCompare")
                .field("field_index", field_index)
                .field("operator", operator)
                .field("operand", operand)
                .finish(),
            Self::FloatCompare {
                field_index,
                operator,
                operand,
            } => f
                .debug_struct("FloatCompare")
                .field("field_index", field_index)
                .field("operator", operator)
                .field("operand", operand)
                .finish(),
            Self::TimeCompare {
                operator,
                operand_ms,
            } => f
                .debug_struct("TimeCompare")
                .field("operator", operator)
                .field("operand_ms", operand_ms)
                .finish(),
            Self::DeltaCompare {
                operator,
                operand_ms,
            } => f
                .debug_struct("DeltaCompare")
                .field("operator", operator)
                .field("operand_ms", operand_ms)
                .finish(),
            Self::TsCompare {
                field_index,
                operator,
                operand_us,
            } => f
                .debug_struct("TsCompare")
                .field("field_index", field_index)
                .field("operator", operator)
                .field("operand_us", operand_us)
                .finish(),
            Self::IpCompare {
                field_index,
                operand,
                mask: _,
                prefix_len,
                negate,
            } => f
                .debug_struct("IpCompare")
                .field("field_index", field_index)
                .field("operand", &std::net::Ipv6Addr::from(*operand))
                .field("prefix_len", prefix_len)
                .field("negate", negate)
                .finish(),
            Self::StrCompare {
                field_index,
                operand_bytes,
                negate,
                caseless,
            } => f
                .debug_struct("StrCompare")
                .field("field_index", field_index)
                .field("operand_bytes", operand_bytes)
                .field("negate", negate)
                .field("caseless", caseless)
                .finish(),
            Self::TextCompare {
                prefix,
                subfield,
                comparison,
            } => {
                let mut s = f.debug_struct("TextCompare");
                s.field("prefix", prefix);
                s.field("subfield", subfield);
                if let Some(cmp) = comparison {
                    s.field("operator", &cmp.operator);
                    s.field("operand", &cmp.operand);
                    if let Some(re) = &cmp.regex {
                        s.field("regex", &re.as_str());
                    }
                    s.field("caseless", &cmp.caseless);
                }
                s.finish()
            }
            Self::WithPrefix {
                field_index,
                target,
                inner,
            } => f
                .debug_struct("WithPrefix")
                .field("field_index", field_index)
                .field("target", target)
                .field("inner", inner)
                .finish(),
        }
    }
}

// ---------------------------------------------------------------------------
// Compiled match plan
// ---------------------------------------------------------------------------

/// Maximum number of leaves a single compiled query may have. Enforced at
/// compile time; queries that exceed this limit fail with `diag_too_many_leaves`.
/// The cap exists so the matcher can size its per-query evaluation state
/// against a known upper bound.
pub const MAX_LEAVES_PER_QUERY: usize = 64;

/// Maximum levels in a compiled query. Evaluation recurses once per
/// level, on the thread that ends the transaction, whose stack is the
/// host's and may be small. The parser bounds what one source nests to;
/// this also bounds the expression the sources are joined by.
const MAX_PREDICATE_HEIGHT: usize = 128;

/// Largest compiled size of a regex, in bytes. The match runs on the
/// thread that ends the transaction, and what it costs per byte of text
/// in the worst case grows with this size. Chosen by measurement: it
/// admits a handful of Unicode classes (`\w+@\w+\.\w+`) or a hundred
/// alternatives, and refuses the large counted repetitions that take
/// milliseconds on a short record.
const MAX_REGEX_SIZE: usize = 200 * 1024;

type LeafIdx = u8;

// Ensure the cap fits the index type used in dispatch and Predicate::Leaf.
const _: () = assert!(MAX_LEAVES_PER_QUERY <= LeafIdx::MAX as usize + 1);

// Bitset state in EvalCtx packs exactly one u64 per query.
const _: () = assert!(MAX_LEAVES_PER_QUERY <= u64::BITS as usize);

/// What a leaf dispatches against. Schema-dependent comparisons need one
/// leaf per record type (the compiled field index differs per schema), so
/// glob expansion produces `Ids` singletons for them. Schema-independent
/// predicates (name-only matches, record metadata) share one leaf across
/// every targeted type: `Ids` with many entries for name patterns,
/// `All` for a leaf that applies to every record regardless of id.
#[derive(Debug)]
enum LeafTarget {
    Ids(Vec<RecordId>),
    All,
}

/// One leaf in the compiled match plan.
#[derive(Debug)]
struct Leaf {
    target: LeafTarget,
    level: Option<TagLevel>,
    comparison: Option<CompiledComparison>,
    once: bool,
}

/// A `build_record_or` closure's verdict on a single matched record type.
/// Used to drive glob expansion: the closure runs per matched record and
/// returns one of these to tell `build_record_or` what to do with it.
enum LeafChoice {
    /// Include this record with a value-level comparison filter.
    WithComparison(CompiledComparison),
    /// Skip this record (typically after pushing a diagnostic).
    Skip,
}

/// The compiled predicate: Kleene-3-valued logic over per-record leaves
/// and transaction-level atoms (`Xid`, `Any`). Leaves are referenced by
/// index into the plan's `leaves` vector; record-id dispatch is handled
/// via the plan's `dispatch` table during evaluation.
#[derive(Debug)]
enum Predicate {
    Const(bool),
    Leaf(LeafIdx),
    /// Transaction-id predicate. Evaluated against the chain's xid; not
    /// dispatched per-record.
    Xid {
        operator: XidOperator,
        value: u64,
    },
    /// Pure wildcard with optional level filter (`*` alone). Becomes True
    /// after any record is observed, provided the chain's level satisfies
    /// the filter (if any).
    Any {
        level: Option<TagLevel>,
    },
    Not(Box<Predicate>),
    /// Two or more operands, none of them an `And`: a chain of `and` is
    /// one node, so its length costs no recursion depth.
    And(Vec<Predicate>),
    /// Like `And`, for `or`.
    Or(Vec<Predicate>),
}

impl Predicate {
    fn and(a: Predicate, b: Predicate) -> Predicate {
        let mut operands = Vec::new();
        for p in [a, b] {
            match p {
                Predicate::And(inner) if operands.is_empty() => operands = inner,
                Predicate::And(inner) => operands.extend(inner),
                other => operands.push(other),
            }
        }
        Predicate::And(operands)
    }

    fn or(a: Predicate, b: Predicate) -> Predicate {
        let mut operands = Vec::new();
        for p in [a, b] {
            match p {
                Predicate::Or(inner) if operands.is_empty() => operands = inner,
                Predicate::Or(inner) => operands.extend(inner),
                other => operands.push(other),
            }
        }
        Predicate::Or(operands)
    }

    /// Levels of nodes in the tree, and so of recursion to evaluate it.
    fn height(&self) -> usize {
        1 + match self {
            Predicate::Not(inner) => inner.height(),
            Predicate::And(operands) | Predicate::Or(operands) => {
                operands.iter().map(Predicate::height).max().unwrap_or(0)
            }
            _ => 0,
        }
    }
}

/// Per-leaf tristate. `Undecided` is the initial state; `True` and `False`
/// are absorbing. `False` is only entered for `once`-flagged leaves whose
/// observed comparison did not satisfy.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Tristate {
    Undecided,
    True,
    False,
}

/// Outcome of feeding one record to a query via `CompiledQuery::step`.
/// `Decided` means the query has resolved and won't change with more
/// records; the caller should drop it from the active set. `Continue`
/// means more records may yet decide it.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum StepOutcome {
    Decided(bool),
    Continue,
}

/// Caller-supplied transaction context for one evaluation walk. These
/// are match context, not intrinsic properties of the records being
/// stepped: the caller pairs each walk with the transaction identity it
/// wants tested. `xid` and `{N}` level terms in the query resolve
/// against exactly these values; an absent `xid` leaves every `xid`
/// comparison unsatisfied while the rest of the predicate still applies.
///
/// `anchor` is the transaction's wall-clock start time (the head node's
/// base timestamp), which `[@delta]` terms measure from; an absent
/// `anchor` leaves every `[@delta]` comparison unsatisfied.
#[derive(Debug, Clone, Copy)]
pub struct TxnCtx {
    xid: Option<Xid>,
    level: u8,
    anchor: Option<SystemTime>,
}

impl TxnCtx {
    /// Build a context from the transaction identity; no anchor.
    pub fn new(xid: impl Into<Option<Xid>>, level: u8) -> Self {
        Self {
            xid: xid.into(),
            level,
            anchor: None,
        }
    }

    /// Attach the transaction's wall-clock start time.
    pub fn anchor(mut self, anchor: SystemTime) -> Self {
        self.anchor = Some(anchor);
        self
    }

    /// The context of the transaction `chain` views: its xid, level and
    /// start time.
    pub fn of_chain<S: ?Sized + StoreView>(chain: NodeView<'_, S, Chain>) -> Self {
        Self::new(chain.xid(), chain.level()).anchor(chain.timestamp())
    }
}

/// Mutable evaluation context: per-leaf state plus the "any record
/// observed" flag used by `Predicate::Any`. Per-leaf state packs into two
/// `u64` bitsets: `decided` flags whether each leaf has resolved, and
/// `value` carries the resolved boolean for leaves where `decided` is
/// set. Bit `i` corresponds to leaf index `i`.
pub struct EvalCtx {
    decided: u64,
    value: u64,
    any_seen: bool,
}

impl EvalCtx {
    pub fn new() -> Self {
        Self {
            decided: 0,
            value: 0,
            any_seen: false,
        }
    }

    /// Clear all per-leaf state.
    fn reset(&mut self) {
        self.decided = 0;
        self.value = 0;
        self.any_seen = false;
    }
}

impl Default for EvalCtx {
    fn default() -> Self {
        Self::new()
    }
}

/// Mutable accumulator threaded through compilation. Records-types
/// referenced anywhere in the source expression contribute leaves here;
/// the resulting `Predicate` references those leaves by index.
struct CompileCtx<'a> {
    leaves: Vec<Leaf>,
    dispatch: HashMap<RecordId, u64>,
    catch_all: u64,
    diagnostics: &'a mut Vec<Diagnostic>,
    /// Glob-matched types the match did not fit, in expansion order.
    skipped: Vec<SkippedType>,
    options: CompileOptions,
}

/// Where a resolver reports what does not fit the record type it is
/// resolving against.
enum Reporter<'a> {
    /// The type was named exactly: every report is an error.
    Claim(&'a mut Vec<Diagnostic>),
    /// The type was selected only by a glob: a report about the type is
    /// a reason to skip it, and only a report about the query itself is
    /// an error.
    Probe {
        errors: &'a mut Vec<Diagnostic>,
        reasons: Vec<(SkipKind, Diagnostic)>,
    },
}

impl Reporter<'_> {
    /// The type being resolved does not fit the match: an error under
    /// a claim, a reason to skip the type under a probe. `kind` says
    /// whether the type lacks what the match names or has it in a shape
    /// the match does not apply to.
    fn misfit(&mut self, kind: SkipKind, diag: Diagnostic) {
        match self {
            Reporter::Claim(errors) => errors.push(diag),
            Reporter::Probe { reasons, .. } => reasons.push((kind, diag)),
        }
    }

    /// The query itself is wrong, which no choice of record type can
    /// cure: an error under either.
    fn error(&mut self, diag: Diagnostic) {
        match self {
            Reporter::Claim(errors) | Reporter::Probe { errors, .. } => errors.push(diag),
        }
    }
}

/// A comparison prepared once per tag match, ahead of the per-type
/// expansion: the parsed expression plus its compiled regex, when the
/// operator is one. `caseless` is set for a string or regex operator
/// under [`CompileOptions::caseless`], and the regex compiled to match.
struct PreparedComparison<'a> {
    expr: &'a TagExpression,
    regex: Option<regex::Regex>,
    caseless: bool,
}

impl<'a> PreparedComparison<'a> {
    /// `None` after reporting when the pattern does not compile.
    fn new(expr: &'a TagExpression, ctx: &mut CompileCtx) -> Option<Self> {
        let caseless = ctx.options.caseless
            && matches!(
                expr.operator,
                TagOperator::StringEqual
                    | TagOperator::StringNotEqual
                    | TagOperator::RegExMatch
                    | TagOperator::RegExNotMatch
            );
        let regex = match expr.operator {
            TagOperator::RegExMatch | TagOperator::RegExNotMatch => {
                match regex::RegexBuilder::new(&expr.operand.string)
                    .case_insensitive(caseless)
                    .size_limit(MAX_REGEX_SIZE)
                    .build()
                {
                    Ok(re) => Some(re),
                    Err(regex::Error::CompiledTooBig(_)) => {
                        ctx.push_diagnostic(diag_regex_too_large(
                            expr.operand.span,
                            &expr.operand.string,
                        ));
                        return None;
                    }
                    Err(e) => {
                        ctx.push_diagnostic(diag_invalid_regex(
                            expr.operand.span,
                            &expr.operand.string,
                            &e.to_string(),
                        ));
                        return None;
                    }
                }
            }
            _ => None,
        };
        Some(Self {
            expr,
            regex,
            caseless,
        })
    }

    /// The compiled pattern, for a resolver that has established the
    /// operator is a regex one. The clone shares the compiled program.
    fn regex(&self) -> regex::Regex {
        self.regex
            .clone()
            .expect("a regex operator's pattern is compiled in PreparedComparison::new")
    }
}

impl<'a> CompileCtx<'a> {
    fn new(diagnostics: &'a mut Vec<Diagnostic>, options: CompileOptions) -> Self {
        Self {
            leaves: Vec::new(),
            dispatch: HashMap::new(),
            catch_all: 0,
            diagnostics,
            skipped: Vec::new(),
            options,
        }
    }

    fn push_diagnostic(&mut self, diag: Diagnostic) {
        self.diagnostics.push(diag);
    }

    fn reporter(&mut self) -> Reporter<'_> {
        Reporter::Claim(self.diagnostics)
    }

    /// Append a leaf and register it for dispatch: an `Ids` target gets
    /// one dispatch-table entry per id, an `All` target a bit in the
    /// catch-all bitset. Returns `None` if the new leaf would exceed
    /// `MAX_LEAVES_PER_QUERY`; the caller reports that, since it knows
    /// the match and how many leaves it wanted.
    fn push_leaf(&mut self, leaf: Leaf) -> Option<LeafIdx> {
        let idx = self.leaves.len();
        if idx >= MAX_LEAVES_PER_QUERY {
            return None;
        }
        let bit = 1u64 << idx;
        match &leaf.target {
            LeafTarget::Ids(ids) => {
                for id in ids {
                    *self.dispatch.entry(*id).or_insert(0) |= bit;
                }
            }
            LeafTarget::All => self.catch_all |= bit,
        }
        self.leaves.push(leaf);
        Some(idx as LeafIdx)
    }
}

// ---------------------------------------------------------------------------
// Compilation: Expression -> Predicate (+ accumulated leaves and dispatch)
// ---------------------------------------------------------------------------

fn compile_expr(expr: &Expression, store: &dyn SchemaRegistry, ctx: &mut CompileCtx) -> Predicate {
    match expr {
        Expression::MatchAll => Predicate::Const(true),
        Expression::MatchXid(m) => Predicate::Xid {
            operator: m.operator.clone(),
            value: m.integer,
        },
        Expression::MatchTag(m) => compile_tag_match(m, store, ctx),
        Expression::Not(e) => {
            let inner = compile_expr(e, store, ctx);
            match inner {
                Predicate::Const(b) => Predicate::Const(!b),
                other => Predicate::Not(Box::new(other)),
            }
        }
        Expression::And(a, b) => {
            let ca = compile_expr(a, store, ctx);
            let cb = compile_expr(b, store, ctx);
            match (&ca, &cb) {
                (Predicate::Const(false), _) | (_, Predicate::Const(false)) => {
                    Predicate::Const(false)
                }
                (Predicate::Const(true), _) => cb,
                (_, Predicate::Const(true)) => ca,
                _ => Predicate::and(ca, cb),
            }
        }
        Expression::Or(a, b) => {
            let ca = compile_expr(a, store, ctx);
            let cb = compile_expr(b, store, ctx);
            match (&ca, &cb) {
                (Predicate::Const(true), _) | (_, Predicate::Const(true)) => Predicate::Const(true),
                (Predicate::Const(false), _) => cb,
                (_, Predicate::Const(false)) => ca,
                _ => Predicate::or(ca, cb),
            }
        }
    }
}

/// Whether a taglist selects `meta`, deciding per pattern kind whether an
/// unlisted record is a candidate.
///
/// An exact name always selects: naming a record is not enumerating them, and
/// it is the one way to reach an unlisted type. A bare `*` selects everything,
/// no exceptions - it and `*[@meta]` are schema-independent, so an unlisted
/// record joining the set changes nothing about whether the query is
/// meaningful. A narrower glob selects only listed types, because it is
/// schema-dependent: it compiles precisely because the records it matched
/// share the structure the query names, and that knowledge came from reading
/// the listed surface. Since glob expansion is strict, an unlisted record
/// joining the set can turn a valid query into a compile error naming a
/// record the author has no way to see or act on.
/// A record type a taglist selected, and how. Naming a type exactly is
/// a claim the compiler holds it to: whatever follows the taglist must
/// apply to it. A glob is a question answered from the listed types, so
/// a type it matched that the selector, prefix or comparison does not
/// fit simply drops out of the answer. A type matched both ways is held
/// to the claim. A bare `*` never gets here: alone or with a meta-field
/// selector it is true of any record, and only with a selector, prefix
/// or comparison does it expand, as a glob.
#[derive(Clone, Copy)]
struct Selected<'a> {
    meta: &'a RecordMeta,
    /// Matched by an exact pattern, possibly alongside a glob.
    strict: bool,
}

fn taglist_selects<'a>(patterns: &[TagPattern], meta: &'a RecordMeta) -> Option<Selected<'a>> {
    let mut by_glob = false;
    for p in patterns {
        match p {
            TagPattern::Exact { .. } => {
                if p.matches(meta.name()) {
                    return Some(Selected { meta, strict: true });
                }
            }
            TagPattern::Wildcard { .. } => {
                if !meta.unlisted() {
                    by_glob = true;
                }
            }
            TagPattern::Glob { .. } => {
                if p.matches(meta.name()) && !meta.unlisted() {
                    by_glob = true;
                }
            }
        }
    }
    by_glob.then_some(Selected {
        meta,
        strict: false,
    })
}

fn compile_tag_match(m: &TagMatch, store: &dyn SchemaRegistry, ctx: &mut CompileCtx) -> Predicate {
    // Expand taglist patterns against all known record types
    let types = store.record_types();
    // Under strict globs every selected type is held to the match as
    // a named one would be.
    let matched: Vec<Selected<'_>> = types
        .iter()
        .filter_map(|meta| taglist_selects(&m.patterns, meta))
        .map(|s| Selected {
            strict: s.strict || ctx.options.strict_globs,
            ..s
        })
        .collect();
    let metas: Vec<&RecordMeta> = matched.iter().map(|s| s.meta).collect();

    let has_wildcard = m
        .patterns
        .iter()
        .any(|p| matches!(p, TagPattern::Wildcard { .. }));

    // A bare `*`, alone or with a meta-field selector, compiles to a
    // schema-independent predicate that matches types registered later,
    // so it is valid against an empty schema too. Every other form,
    // `*` included once a prefix, field or comparison is attached,
    // expands against the schema and needs something to expand to.
    let schema_independent = has_wildcard
        && (matches!(m.field, Some(TagField::Meta { .. }))
            || (m.expression.is_none() && m.field.is_none() && m.prefix.is_none()));

    if matched.is_empty() && !schema_independent {
        // Distinguish "nothing by that name" from "only unlisted types by that
        // name": the latter did match something, so reporting no match would
        // be false.
        let mut unlisted: Vec<&str> = types
            .iter()
            .filter(|meta| meta.unlisted() && m.patterns.iter().any(|p| p.matches(meta.name())))
            .map(|meta| meta.name())
            .collect();
        unlisted.sort_unstable();
        ctx.push_diagnostic(if unlisted.is_empty() {
            diag_unknown_tag(&m.patterns, &types)
        } else {
            diag_only_unlisted_matched(&m.patterns, &unlisted)
        });
        return Predicate::Const(false);
    }

    // Helper: check if a record type is a Text record (single Text field at index 0).
    let is_text_record = |meta: &RecordMeta| -> bool {
        let fields = meta.fields();
        fields.len() == 1 && fields[0].field_type == FieldType::Text
    };

    // Meta-field selector: schema-independent, routed to its own compile
    // path (one shared or catch-all leaf) before any per-schema
    // resolution below.
    if let Some(TagField::Meta { value, span }) = &m.field {
        return compile_meta_match(m, value, *span, &metas, has_wildcard, ctx);
    }

    // No expression -> name-only match
    if m.expression.is_none() && m.field.is_none() {
        if let Some(token) = m.prefix.as_deref() {
            let lowered = token.to_ascii_lowercase();
            return build_record_or(&matched, m.tag_list_span, &m.level, ctx, |meta, rep| {
                if is_text_record(meta) {
                    LeafChoice::WithComparison(CompiledComparison::TextCompare {
                        prefix: Some(lowered.clone()),
                        subfield: None,
                        comparison: None,
                    })
                } else {
                    // Non-Text records: prefix on the declared prefix field
                    match resolve_prefix_target(meta, m, token, rep) {
                        Some((field_index, target)) => {
                            LeafChoice::WithComparison(CompiledComparison::WithPrefix {
                                field_index,
                                target,
                                inner: None,
                            })
                        }
                        None => LeafChoice::Skip,
                    }
                }
            });
        }
        if has_wildcard {
            return Predicate::Any {
                level: m.level.clone(),
            };
        }
        return build_name_match(&metas, m.tag_list_span, &m.level, ctx);
    }

    // The text-record path compares the prefix case-insensitively against
    // stored bytes and so wants it pre-lowercased; the structured path hands
    // the token as written to `resolve_prefix_target`, which lowercases or
    // resolves it per the prefix field's type and reports it verbatim on
    // failure.
    let prefix = m.prefix.as_ref().map(|p| p.to_ascii_lowercase());
    let token = m.prefix.as_deref();

    // Field selector with no comparison (e.g. `bereq[method]`) is a
    // presence test: true iff the field is present in the record.
    if m.expression.is_none() {
        let field = m.field.as_ref().expect("field-less case handled above");
        return build_record_or(&matched, m.tag_list_span, &m.level, ctx, |meta, rep| {
            if is_text_record(meta) {
                // Text records: bare `tag[N]` requires subfield N to exist.
                let subfield = match field {
                    TagField::Number { index, .. } => Some(*index as usize),
                    TagField::Name { value: name, span } => {
                        rep.misfit(
                            SkipKind::Absent,
                            diag_text_field_by_name(*span, meta.name(), name),
                        );
                        return LeafChoice::Skip;
                    }
                    TagField::Meta { .. } => {
                        unreachable!("meta selectors are intercepted by compile_meta_match")
                    }
                };
                return LeafChoice::WithComparison(CompiledComparison::TextCompare {
                    prefix: prefix.clone(),
                    subfield,
                    comparison: None,
                });
            }
            // Non-Text records with prefix: the prefix filters the declared
            // prefix field; the selector still addresses fields by name.
            if let Some(token) = token {
                let Some((field_index, target)) = resolve_prefix_target(meta, m, token, rep) else {
                    return LeafChoice::Skip;
                };
                return match resolve_field_index(meta, field, rep) {
                    Some(idx) => LeafChoice::WithComparison(CompiledComparison::WithPrefix {
                        field_index,
                        target,
                        inner: Some(Box::new(CompiledComparison::FieldPresent {
                            field_index: idx,
                        })),
                    }),
                    None => LeafChoice::Skip,
                };
            }
            match resolve_field_index(meta, field, rep) {
                Some(idx) => LeafChoice::WithComparison(CompiledComparison::FieldPresent {
                    field_index: idx,
                }),
                None => LeafChoice::Skip,
            }
        });
    }

    let expr = m.expression.as_ref().unwrap();
    let Some(prepared) = PreparedComparison::new(expr, ctx) else {
        return Predicate::Const(false);
    };
    let cmp = &prepared;

    if m.field.is_none() {
        // No field selector with expression - auto-select for single-field types
        return build_record_or(&matched, m.tag_list_span, &m.level, ctx, |meta, rep| {
            let fields = meta.fields();
            let count = fields.len();
            if count == 0 {
                rep.misfit(SkipKind::Absent, diag_no_fields(m, meta.name()));
                return LeafChoice::Skip;
            }
            // Text record: always use TextCompare
            if is_text_record(meta) {
                return LeafChoice::WithComparison(make_text_comparison(prefix.clone(), None, cmp));
            }
            // Non-Text records with prefix: the prefix consumes its own
            // field, so auto-selection considers only the others.
            if let Some(token) = token {
                let Some((field_index, target)) = resolve_prefix_target(meta, m, token, rep) else {
                    return LeafChoice::Skip;
                };
                let candidates: Vec<usize> = (0..count).filter(|&i| i != field_index).collect();
                if candidates.is_empty() {
                    rep.misfit(SkipKind::Absent, diag_no_fields(m, meta.name()));
                    return LeafChoice::Skip;
                }
                if candidates.len() >= 2 {
                    rep.error(diag_ambiguous_field(m, meta.name(), candidates.len()));
                    return LeafChoice::Skip;
                }
                return LeafChoice::WithComparison(CompiledComparison::WithPrefix {
                    field_index,
                    target,
                    inner: Some(Box::new(make_comparison(
                        meta.name(),
                        fields,
                        candidates[0],
                        cmp,
                        rep,
                    ))),
                });
            }
            if count >= 2 {
                rep.error(diag_ambiguous_field(m, meta.name(), count));
                return LeafChoice::Skip;
            }
            // Exactly one field - auto-select field 0
            LeafChoice::WithComparison(make_comparison(meta.name(), fields, 0, cmp, rep))
        });
    }

    let field = m
        .field
        .as_ref()
        .expect("None handled by the is_none() branch above");

    build_record_or(&matched, m.tag_list_span, &m.level, ctx, |meta, rep| {
        if is_text_record(meta) {
            // Text records: field selector becomes subfield index
            let subfield = match field {
                TagField::Number { index, .. } => Some(*index as usize),
                TagField::Name { value: name, span } => {
                    rep.misfit(
                        SkipKind::Absent,
                        diag_text_field_by_name(*span, meta.name(), name),
                    );
                    return LeafChoice::Skip;
                }
                TagField::Meta { .. } => {
                    unreachable!("meta selectors are intercepted by compile_meta_match")
                }
            };
            return LeafChoice::WithComparison(make_text_comparison(prefix.clone(), subfield, cmp));
        }
        // Non-Text records: the prefix filters the declared prefix field,
        // the selector resolves by name over all of them.
        if let Some(token) = token {
            let Some((field_index, target)) = resolve_prefix_target(meta, m, token, rep) else {
                return LeafChoice::Skip;
            };
            return match resolve_field(meta, field, cmp, rep) {
                Some(cmp) => LeafChoice::WithComparison(CompiledComparison::WithPrefix {
                    field_index,
                    target,
                    inner: Some(Box::new(cmp)),
                }),
                None => LeafChoice::Skip,
            };
        }
        match resolve_field(meta, field, cmp, rep) {
            Some(cmp) => LeafChoice::WithComparison(cmp),
            None => LeafChoice::Skip,
        }
    })
}

/// Create a TextCompare for a Text record field with optional prefix and subfield.
fn make_text_comparison(
    prefix: Option<String>,
    subfield: Option<usize>,
    cmp: &PreparedComparison<'_>,
) -> CompiledComparison {
    let expr = cmp.expr;
    let operator = &expr.operator;
    let operand = &expr.operand;
    let regex = cmp.regex.clone();
    CompiledComparison::TextCompare {
        prefix,
        subfield,
        comparison: Some(TextCompareExpr {
            operator: operator.clone(),
            operand: operand.clone(),
            regex,
            caseless: cmp.caseless,
        }),
    }
}

/// Parse an IP operand, `addr` or `addr/len`, into the store's 16-byte
/// IPv6-mapped form as one big-endian `u128`, masked to its prefix, plus
/// the mask and the prefix length over that form. An IPv4 `/n` is a
/// `/(96+n)` over the mapped bytes, so one masked compare serves both
/// families. Host bits below the prefix are cleared, as iptables and
/// nftables do, rather than rejected. `None` if the address or the length
/// does not parse, or the length exceeds the family's width.
fn parse_ip_operand(text: &str) -> Option<(u128, u128, u8)> {
    let (addr_text, len_text) = match text.split_once('/') {
        Some((a, l)) => (a, Some(l)),
        None => (text, None),
    };
    let addr: std::net::IpAddr = addr_text.parse().ok()?;
    let (v6, width, base) = match addr {
        std::net::IpAddr::V4(v4) => (v4.to_ipv6_mapped(), 32u8, 96u8),
        std::net::IpAddr::V6(v6) => (v6, 128u8, 0u8),
    };
    let prefix_len = match len_text {
        // A bare `/` or a sign, space or `+` in the length is not a CIDR.
        Some(l) => {
            if l.is_empty() || !l.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let n: u8 = l.parse().ok()?;
            if n > width {
                return None;
            }
            base + n
        }
        None => base + width,
    };
    let mask = ip_prefix_mask(prefix_len);
    Some((u128::from(v6) & mask, mask, prefix_len))
}

/// The 128-bit mask with the top `prefix_len` bits set.
fn ip_prefix_mask(prefix_len: u8) -> u128 {
    match prefix_len {
        0 => 0,
        n if n >= 128 => u128::MAX,
        n => u128::MAX << (128 - n),
    }
}

/// Create a CompiledComparison for a field, optimizing enum+string/regex to EnumSet,
/// and pre-compiling regex patterns.
fn make_comparison(
    tag_name: &str,
    fields: &[crate::protocol::FieldDescriptor],
    field_index: usize,
    cmp: &PreparedComparison<'_>,
    rep: &mut Reporter<'_>,
) -> CompiledComparison {
    let expr = cmp.expr;
    let operator = &expr.operator;
    let operand = &expr.operand;
    let operator_span = expr.operator_span;
    let ft = &fields[field_index].field_type;
    let field_name = fields[field_index].name.clone();

    let is_numeric_op = matches!(
        operator,
        TagOperator::Equal
            | TagOperator::NotEqual
            | TagOperator::LessThan
            | TagOperator::LessThanOrEqual
            | TagOperator::GreaterThan
            | TagOperator::GreaterThanOrEqual
    );
    let is_string_op = matches!(
        operator,
        TagOperator::StringEqual | TagOperator::StringNotEqual
    );
    let is_regex_op = matches!(
        operator,
        TagOperator::RegExMatch | TagOperator::RegExNotMatch
    );

    let is_int = matches!(
        ft,
        FieldType::U8
            | FieldType::U16
            | FieldType::U32
            | FieldType::U64
            | FieldType::I8
            | FieldType::I16
            | FieldType::I32
            | FieldType::I64
            | FieldType::Enum(_)
    );
    let is_float = matches!(ft, FieldType::F32 | FieldType::F64);

    // Enum: the compiler is opinionated because the schema enumerates every
    // valid variant. Handles `==` / `!=` / `eq` / `ne` / `~` / `!~` here;
    // rejects ordering operators with a type-specific error; surfaces unknown
    // variant names as InvalidOperand rather than silent no-match.
    if let FieldType::Enum(ref variants) = fields[field_index].field_type
        && let Some(cmp) = try_enum_set(
            variants,
            &fields[field_index].variant_texts,
            tag_name,
            &field_name,
            field_index,
            cmp,
            rep,
        )
    {
        return cmp;
    }

    // Regex, any field type.
    if is_regex_op {
        return CompiledComparison::Regex {
            field_index,
            regex: cmp.regex(),
            negate: matches!(operator, TagOperator::RegExNotMatch),
            caseless: cmp.caseless,
        };
    }

    // IP address field: `==`/`!=` against an address or a CIDR block. The
    // comparison is on the parsed address, not its text, so it is numeric
    // class like `%ts`: `eq`/`ne` would not be the byte-exact equality
    // they promise (`1.2.3.4` equals `::ffff:1.2.3.4`) and are rejected
    // with a pointer at the right spelling. Ordering has no defined
    // meaning and is rejected too.
    if matches!(ft, FieldType::IpAddr) {
        let negate = match operator {
            TagOperator::Equal => false,
            TagOperator::NotEqual => true,
            TagOperator::StringEqual | TagOperator::StringNotEqual => {
                let fix = if matches!(operator, TagOperator::StringEqual) {
                    "=="
                } else {
                    "!="
                };
                rep.misfit(
                    SkipKind::Unfit,
                    diag_incompatible_operator(
                        operator_span,
                        operator,
                        tag_name,
                        &field_name,
                        "ip",
                    )
                    .with_help(format!(
                        "ip fields compare the parsed address, not its text; use `{fix}`"
                    )),
                );
                return CompiledComparison::Const(false);
            }
            _ => {
                rep.misfit(
                    SkipKind::Unfit,
                    diag_incompatible_operator(
                        operator_span,
                        operator,
                        tag_name,
                        &field_name,
                        "ip",
                    ),
                );
                return CompiledComparison::Const(false);
            }
        };
        return match parse_ip_operand(&operand.string) {
            Some((operand, mask, prefix_len)) => CompiledComparison::IpCompare {
                field_index,
                operand,
                mask,
                prefix_len,
                negate,
            },
            None => {
                rep.misfit(
                    SkipKind::Unfit,
                    diag_invalid_operand(
                        operand.span,
                        "ip address or CIDR block",
                        &operand.string,
                        tag_name,
                        &field_name,
                    ),
                );
                CompiledComparison::Const(false)
            }
        };
    }

    // Numeric operators
    if is_numeric_op {
        if is_int {
            match int_operand_for_field(ft, operand) {
                IntOperand::Exact(v) => {
                    return CompiledComparison::IntCompare {
                        field_index,
                        operator: operator.clone(),
                        operand: v,
                    };
                }
                IntOperand::OutOfRange { lo, hi } => {
                    rep.misfit(
                        SkipKind::Unfit,
                        diag_operand_out_of_range(
                            operand.span,
                            &operand.string,
                            lo,
                            hi,
                            tag_name,
                            &field_name,
                        ),
                    );
                    return CompiledComparison::Const(false);
                }
                // A fractional operand still compares as a float: `> 1.5`
                // on an integer field is meaningful, unlike an integral
                // operand the field cannot hold.
                IntOperand::NotInteger => {}
            }
            if let Some(v) = operand.float {
                return CompiledComparison::FloatCompare {
                    field_index,
                    operator: operator.clone(),
                    operand: v,
                };
            }
            // Operand is not numeric - error
            rep.misfit(
                SkipKind::Unfit,
                diag_invalid_operand(
                    operand.span,
                    "number",
                    &operand.string,
                    tag_name,
                    &field_name,
                ),
            );
            return CompiledComparison::Const(false);
        }
        if is_float {
            if let Some(v) = operand.float {
                return CompiledComparison::FloatCompare {
                    field_index,
                    operator: operator.clone(),
                    operand: v,
                };
            }
            if let Some(v) = operand.integer {
                return CompiledComparison::FloatCompare {
                    field_index,
                    operator: operator.clone(),
                    operand: v as f64,
                };
            }
            // Operand is not numeric - error
            rep.misfit(
                SkipKind::Unfit,
                diag_invalid_operand(
                    operand.span,
                    "number",
                    &operand.string,
                    tag_name,
                    &field_name,
                ),
            );
            return CompiledComparison::Const(false);
        }
        // Timestamp fields take the `[@time]` operand rules: quoted
        // ISO-8601 or epoch seconds, pre-coerced to micros.
        if matches!(ft, FieldType::Timestamp) {
            return match operand_time_to_micros(operand) {
                Some(operand_us) => CompiledComparison::TsCompare {
                    field_index,
                    operator: operator.clone(),
                    operand_us,
                },
                None => {
                    rep.misfit(SkipKind::Unfit, diag_invalid_operand(
                            operand.span,
                            "an ISO-8601 timestamp or epoch seconds",
                            &operand.string,
                            tag_name,
                            &field_name,
                        )
                        .with_help(
                            "e.g. \"2026-07-23T10:15:00Z\"; stamps without an offset are read as UTC",
                        ),
                    );
                    CompiledComparison::Const(false)
                }
            };
        }
        // Numeric operators on a Str field are rejected. The schema says this
        // field holds a string; numeric comparison would silently canonicalise
        // values like "0200" and "200" to the same integer.
        if matches!(ft, FieldType::Str) {
            rep.misfit(SkipKind::Unfit, diag_incompatible_operator(
                    operator_span,
                    operator,
                    tag_name,
                    &field_name,
                    "str",
                )
                .with_help(
                    "string fields support `eq`/`ne` for byte-equality and `~`/`!~` for regex match",
                ),
            );
            return CompiledComparison::Const(false);
        }
    }

    // String eq/ne operators
    if is_string_op {
        if matches!(ft, FieldType::Str) {
            return CompiledComparison::StrCompare {
                field_index,
                operand_bytes: operand.string.as_bytes().to_vec(),
                negate: matches!(operator, TagOperator::StringNotEqual),
                caseless: cmp.caseless,
            };
        }
        // String eq/ne on numeric (Int/Float/Timestamp) fields - incompatible
        if is_int || is_float || matches!(ft, FieldType::Timestamp) {
            rep.misfit(
                SkipKind::Unfit,
                diag_incompatible_operator(
                    operator_span,
                    operator,
                    tag_name,
                    &field_name,
                    ft.specifier(),
                ),
            );
            return CompiledComparison::Const(false);
        }
    }

    unreachable!("unhandled operator/field combination: operator={operator:?}, field_type={ft:?}");
}

/// Resolve a record's prefix field and what the query's prefix token means
/// for it, or push the reason it cannot be resolved and return `None`.
///
/// Both failure modes are per-record-type, so a taglist covering several
/// schemas reports each one that cannot serve the prefix.
fn resolve_prefix_target(
    meta: &RecordMeta,
    m: &TagMatch,
    token: &str,
    rep: &mut Reporter<'_>,
) -> Option<(usize, PrefixTarget)> {
    let Some(field_index) = meta.prefix_field() else {
        rep.misfit(
            SkipKind::Absent,
            diag_incompatible_prefix(m.prefix_span, m.tag_list_span, meta.name()),
        );
        return None;
    };
    let field = &meta.fields()[field_index];
    if let FieldType::Enum(variants) = &field.field_type {
        let values = enum_variants_named(variants, &field.variant_texts, token);
        if values.is_empty() {
            rep.misfit(
                SkipKind::Unfit,
                diag_unknown_prefix_variant(
                    m.prefix_span,
                    m.tag_list_span,
                    meta.name(),
                    field.name.as_str(),
                    token,
                    variants,
                    &field.variant_texts,
                ),
            );
            return None;
        }
        return Some((field_index, PrefixTarget::Variants(values)));
    }
    // `Str`: the value space is open, so any token stands and may match
    // nothing. Any other type is a wire schema claiming a prefix that
    // registration would have refused - resolving it as text leaves
    // evaluation's `read_str` to reject it, so it matches nothing.
    Some((field_index, PrefixTarget::Text(token.to_ascii_lowercase())))
}

/// The variant identifiers, comma-joined, for the inline label listing what
/// a token could have been.
///
/// Identifiers only: they are C identifiers, so the list cannot be
/// misread, whereas a display text may be a whole sentence - commas
/// included - and would make the separator ambiguous. The texts are
/// equally matchable, so [`enum_text_table`] offers them in the help note
/// where line structure is free.
fn enum_identifier_list(variants: &[String]) -> String {
    variants.join(", ")
}

/// A `help:` note pairing each variant that declares a display text with
/// that text, one per line and column-aligned, or `None` when none do - in
/// which case the identifier list already said everything.
///
/// Only variants with a text are listed, since the identifiers are all in
/// the label already; "these variants" signals the deliberately partial
/// listing. Texts are quoted because one may be a whole sentence, and the
/// quotes are what bound it.
fn enum_text_table(variants: &[String], variant_texts: &[Option<String>]) -> Option<String> {
    let listed: Vec<(&str, &str)> = variants
        .iter()
        .enumerate()
        .filter_map(|(i, v)| {
            variant_texts
                .get(i)
                .and_then(|o| o.as_deref())
                .filter(|t| !t.eq_ignore_ascii_case(v))
                .map(|t| (v.as_str(), t))
        })
        .collect();
    if listed.is_empty() {
        return None;
    }
    let width = listed.iter().map(|(v, _)| v.len()).max().unwrap_or(0);
    let mut out = String::from("these variants also match by their display text:");
    for (v, t) in listed {
        out.push_str(&format!("\n  {v:<width$} -> \"{t}\""));
    }
    Some(out)
}

/// Try to optimize an enum comparison to an EnumSet.
fn try_enum_set(
    variants: &[String],
    variant_texts: &[Option<String>],
    tag_name: &str,
    field_name: &str,
    field_index: usize,
    cmp: &PreparedComparison<'_>,
    rep: &mut Reporter<'_>,
) -> Option<CompiledComparison> {
    let expr = cmp.expr;
    let operator = &expr.operator;
    let operand = &expr.operand;
    let operator_span = expr.operator_span;
    // Per-variant display text, when one was declared.
    let text_of = |i: usize| variant_texts.get(i).and_then(|o| o.as_deref());
    let match_name = |name: &str| enum_variants_named(variants, variant_texts, name);

    // Helper: push an InvalidOperand error listing the variant identifiers,
    // with the display texts offered in the help note.
    let push_unknown_variant = |rep: &mut Reporter<'_>| {
        let mut d = diag_invalid_operand(
            operand.span,
            &format!("one of: {}", enum_identifier_list(variants)),
            &operand.string,
            tag_name,
            field_name,
        );
        if let Some(help) = enum_text_table(variants, variant_texts) {
            d = d.with_help(help);
        }
        rep.misfit(SkipKind::Unfit, d);
    };

    match operator {
        // Numeric equality on an enum field: if the operand parsed as an
        // integer the user meant raw-u8 comparison - let the numeric path
        // handle it. Otherwise treat the operand as a variant-name reference,
        // same as `eq`/`ne`, with a hard error on unknown names.
        TagOperator::Equal | TagOperator::NotEqual => {
            if operand.integer.is_some() {
                return None;
            }
            let values = match_name(&operand.string);
            if values.is_empty() {
                push_unknown_variant(rep);
                return Some(CompiledComparison::Const(false));
            }
            Some(CompiledComparison::EnumSet {
                field_index,
                values,
                negate: matches!(operator, TagOperator::NotEqual),
            })
        }
        // String equality: the structured compiler can verify the variant
        // exists, so an unknown name is a hard error (flip from the previous
        // permissive silent-no-match behaviour).
        TagOperator::StringEqual | TagOperator::StringNotEqual => {
            let values = match_name(&operand.string);
            if values.is_empty() {
                push_unknown_variant(rep);
                return Some(CompiledComparison::Const(false));
            }
            Some(CompiledComparison::EnumSet {
                field_index,
                values,
                negate: matches!(operator, TagOperator::StringNotEqual),
            })
        }
        // Regex stays permissive: it's a pattern over possible names, not a
        // reference to a specific one. A pattern matching zero current
        // variants is a legitimate user intent (e.g. forward-compatible
        // queries over schemas that will gain variants later).
        TagOperator::RegExMatch | TagOperator::RegExNotMatch => {
            let re = cmp.regex();
            let values: Vec<u8> = variants
                .iter()
                .enumerate()
                .filter(|(i, v)| re.is_match(v) || text_of(*i).is_some_and(|t| re.is_match(t)))
                .map(|(i, _)| i as u8)
                .collect();
            Some(CompiledComparison::EnumSet {
                field_index,
                values,
                negate: matches!(operator, TagOperator::RegExNotMatch),
            })
        }
        // Ordering operators are semantically undefined on enums: neither
        // alphabetical nor u8-index ordering is a well-formed user intent.
        // Reject with a type-specific error rather than letting it fall
        // through to the numeric path's generic "expected number" message.
        TagOperator::LessThan
        | TagOperator::LessThanOrEqual
        | TagOperator::GreaterThan
        | TagOperator::GreaterThanOrEqual => {
            rep.misfit(
                SkipKind::Unfit,
                diag_incompatible_operator(operator_span, operator, tag_name, field_name, "enum"),
            );
            Some(CompiledComparison::Const(false))
        }
    }
}

/// Resolve a field selector to a CompiledComparison for a specific record type.
/// Returns `None` if the field doesn't exist (in which case a diagnostic
/// has been pushed and the caller should skip the type).
fn resolve_field(
    meta: &RecordMeta,
    field: &TagField,
    cmp: &PreparedComparison<'_>,
    rep: &mut Reporter<'_>,
) -> Option<CompiledComparison> {
    let idx = resolve_field_index(meta, field, rep)?;
    Some(make_comparison(meta.name(), meta.fields(), idx, cmp, rep))
}

/// Resolve a field selector to a field index, pushing a diagnostic on failure.
/// Only non-text records reach this path, and on them fields must be addressed
/// by name; numeric selectors are reserved for text-record subfields and are
/// rejected here.
fn resolve_field_index(
    meta: &RecordMeta,
    field: &TagField,
    rep: &mut Reporter<'_>,
) -> Option<usize> {
    let fields = meta.fields();
    match field {
        TagField::Number {
            span: field_span, ..
        } => {
            rep.misfit(
                SkipKind::Absent,
                diag_numeric_field_not_allowed(*field_span, fields),
            );
            None
        }
        TagField::Name {
            value: name,
            span: field_span,
        } => {
            let idx = field_position(fields, name);
            match idx {
                Some(idx) => Some(idx),
                None => {
                    rep.misfit(
                        SkipKind::Absent,
                        diag_unknown_field(*field_span, meta.name(), name, fields),
                    );
                    None
                }
            }
        }
        TagField::Meta { .. } => {
            unreachable!("meta selectors are intercepted by compile_meta_match")
        }
    }
}

/// Compile a tag match with a schema-dependent comparison into an
/// OR-tree of single-target leaves; each record type needs its own leaf
/// because the compiled comparison (field index, operand coercion)
/// differs per schema. The closure runs per matched record type and
/// returns a `LeafChoice` describing what to do with it. `push_leaf`
/// will surface its own diagnostic when the query exceeds
/// `MAX_LEAVES_PER_QUERY` and return `None`, which we treat the same as
/// `LeafChoice::Skip`.
/// Expand a schema-dependent match over the selected types, one leaf per
/// type that takes it, OR-ed together. `make_entry` resolves the
/// selector, prefix and comparison against one type through the
/// `Reporter` it is given: a claim for an exactly named type, a probe
/// for a glob-selected one, which drops out on any report about it.
/// Should every type drop out that way, the pattern selected nothing
/// usable and that is an error naming each type and its reason.
fn build_record_or(
    matched: &[Selected<'_>],
    span: Span,
    level: &Option<TagLevel>,
    ctx: &mut CompileCtx,
    mut make_entry: impl FnMut(&RecordMeta, &mut Reporter<'_>) -> LeafChoice,
) -> Predicate {
    let errors_before = ctx.diagnostics.len();
    let mut indices: Vec<LeafIdx> = Vec::with_capacity(matched.len());
    let mut skipped: Vec<(&RecordMeta, Vec<(SkipKind, Diagnostic)>)> = Vec::new();
    // Types that take the match, whether or not a leaf was left for
    // them: the cap report counts what the pattern expands to.
    let mut survivors = 0usize;
    let mut over_cap = false;
    for sel in matched {
        let meta = sel.meta;
        let choice = if sel.strict {
            make_entry(meta, &mut Reporter::Claim(ctx.diagnostics))
        } else {
            let mut rep = Reporter::Probe {
                errors: ctx.diagnostics,
                reasons: Vec::new(),
            };
            let choice = make_entry(meta, &mut rep);
            let Reporter::Probe { reasons, .. } = rep else {
                unreachable!("a probe stays a probe");
            };
            if !reasons.is_empty() {
                skipped.push((meta, reasons));
                continue;
            }
            choice
        };
        let comparison = match choice {
            LeafChoice::WithComparison(c) => Some(c),
            LeafChoice::Skip => continue,
        };
        survivors += 1;
        if over_cap {
            continue;
        }
        match ctx.push_leaf(Leaf {
            target: LeafTarget::Ids(vec![meta.id()]),
            level: level.clone(),
            comparison,
            once: meta.once(),
        }) {
            Some(idx) => indices.push(idx),
            None => over_cap = true,
        }
    }

    if over_cap {
        ctx.push_diagnostic(diag_too_many_leaves(span, survivors));
        return Predicate::Const(false);
    }

    if indices.is_empty() {
        // Only glob-selected types were in play and every one dropped
        // out: say so, unless an error already explains the empty set.
        if !skipped.is_empty() && ctx.diagnostics.len() == errors_before {
            ctx.push_diagnostic(diag_glob_no_survivors(span, &skipped));
        }
        return Predicate::Const(false);
    }

    // The match compiled against the types it fits; record the ones it
    // never will, keyed by the first reason each gave.
    ctx.skipped
        .extend(skipped.into_iter().map(|(meta, reasons)| {
            let (kind, diag) = &reasons[0];
            SkippedType {
                pattern: span,
                id: meta.id(),
                name: meta.name().to_string(),
                kind: *kind,
                detail: skip_detail(diag),
            }
        }));
    if indices.len() == 1 {
        return Predicate::Leaf(indices[0]);
    }
    // Build a left-associated OR tree of leaves.
    let mut tree = Predicate::Leaf(indices[0]);
    for &idx in &indices[1..] {
        tree = Predicate::or(tree, Predicate::Leaf(idx));
    }
    tree
}

/// Compile a name-only tag match into one leaf shared by every matched
/// record type. The predicate is schema-independent, so the leaf count
/// stays at one no matter how many types a glob matches - registry size
/// never presses against `MAX_LEAVES_PER_QUERY`. `once` only applies to
/// a single-target leaf: an unsatisfied record of one type says nothing
/// about the others.
fn build_name_match(
    matched: &[&RecordMeta],
    span: Span,
    level: &Option<TagLevel>,
    ctx: &mut CompileCtx,
) -> Predicate {
    let once = matched.len() == 1 && matched[0].once();
    match ctx.push_leaf(Leaf {
        target: LeafTarget::Ids(matched.iter().map(|m| m.id()).collect()),
        level: level.clone(),
        comparison: None,
        once,
    }) {
        Some(idx) => Predicate::Leaf(idx),
        None => {
            ctx.push_diagnostic(diag_too_many_leaves(span, 1));
            Predicate::Const(false)
        }
    }
}

/// Convert a numeric seconds operand to millis, rounding to the storage
/// resolution. `None` if the operand is not numeric or out of range.
fn operand_seconds_to_millis(operand: &TagOperand) -> Option<i64> {
    if let Some(v) = operand.integer {
        // The operand is i128, so the multiply cannot overflow; the
        // narrowing to storage width is what has to be checked.
        return v.checked_mul(1000).and_then(|ms| i64::try_from(ms).ok());
    }
    let v = operand.float?;
    let ms = (v * 1000.0).round();
    if ms.is_finite() && (i64::MIN as f64..=i64::MAX as f64).contains(&ms) {
        Some(ms as i64)
    } else {
        None
    }
}

/// Convert a numeric seconds operand to micros, rounding to the `%ts`
/// storage resolution. `None` if the operand is not numeric or out of
/// range.
fn operand_seconds_to_micros(operand: &TagOperand) -> Option<i64> {
    if let Some(v) = operand.integer {
        return v
            .checked_mul(1_000_000)
            .and_then(|us| i64::try_from(us).ok());
    }
    let v = operand.float?;
    let us = (v * 1_000_000.0).round();
    if us.is_finite() && (i64::MIN as f64..=i64::MAX as f64).contains(&us) {
        Some(us as i64)
    } else {
        None
    }
}

/// Convert a `[@time]` operand to epoch millis: numeric operands are
/// epoch seconds, strings are ISO-8601 (naive stamps read as UTC).
fn operand_time_to_millis(operand: &TagOperand) -> Option<i64> {
    if operand.integer.is_some() || operand.float.is_some() {
        return operand_seconds_to_millis(operand);
    }
    parse_iso8601_millis(&operand.string)
}

/// Convert a `%ts` field operand to epoch micros under the same rules
/// as `[@time]`: numeric operands are epoch seconds, strings are
/// ISO-8601 (naive stamps read as UTC).
fn operand_time_to_micros(operand: &TagOperand) -> Option<i64> {
    if operand.integer.is_some() || operand.float.is_some() {
        return operand_seconds_to_micros(operand);
    }
    parse_iso8601_micros(&operand.string)
}

/// Parse an ISO-8601 timestamp into epoch nanos. Stamps without an
/// offset are read as UTC, matching the renderer's output format.
fn parse_iso8601_nanos(s: &str) -> Option<i128> {
    use time::format_description::well_known::Iso8601;
    let dt = time::OffsetDateTime::parse(s, &Iso8601::DEFAULT)
        .ok()
        .or_else(|| {
            time::PrimitiveDateTime::parse(s, &Iso8601::DEFAULT)
                .ok()
                .map(|p| p.assume_utc())
        })?;
    Some(dt.unix_timestamp_nanos())
}

/// Parse an ISO-8601 timestamp into epoch millis, truncating to the
/// envelope's storage resolution.
fn parse_iso8601_millis(s: &str) -> Option<i64> {
    Some((parse_iso8601_nanos(s)? / 1_000_000) as i64)
}

/// Parse an ISO-8601 timestamp into epoch micros, truncating to the
/// `%ts` storage resolution.
fn parse_iso8601_micros(s: &str) -> Option<i64> {
    Some((parse_iso8601_nanos(s)? / 1_000) as i64)
}

/// Compile a meta-field comparison. The predicate reads record metadata
/// only, never the schema, so callers share one leaf across every
/// targeted type.
fn make_meta_comparison(
    field: MetaField,
    expr: &TagExpression,
    rep: &mut Reporter<'_>,
) -> Option<CompiledComparison> {
    let is_numeric_op = matches!(
        expr.operator,
        TagOperator::Equal
            | TagOperator::NotEqual
            | TagOperator::LessThan
            | TagOperator::LessThanOrEqual
            | TagOperator::GreaterThan
            | TagOperator::GreaterThanOrEqual
    );
    if !is_numeric_op {
        rep.misfit(SkipKind::Unfit, diag_meta_operator(expr.operator_span));
        return None;
    }
    let parsed = match field {
        MetaField::Time => operand_time_to_millis(&expr.operand),
        MetaField::Delta => operand_seconds_to_millis(&expr.operand),
    };
    let Some(operand_ms) = parsed else {
        // The expected-operand wording and its caveat live on the meta-field,
        // so this one error path serves every selector.
        let mut d = diag_meta_operand(expr.operand.span, field.operand(), &expr.operand.string);
        if let Some(note) = field.operand_note() {
            d = d.with_help(note);
        }
        rep.misfit(SkipKind::Unfit, d);
        return None;
    };
    let operator = expr.operator.clone();
    Some(match field {
        MetaField::Time => CompiledComparison::TimeCompare {
            operator,
            operand_ms,
        },
        MetaField::Delta => CompiledComparison::DeltaCompare {
            operator,
            operand_ms,
        },
    })
}

/// Compile a tag match whose field selector is a meta-field. The
/// comparison is schema-independent, so tier selection follows the
/// targeting alone: a bare `*` compiles to a catch-all leaf covering
/// every record id including types registered after query open; named
/// patterns share one leaf across the matched ids.
fn compile_meta_match(
    m: &TagMatch,
    name: &str,
    field_span: Span,
    matched: &[&RecordMeta],
    has_wildcard: bool,
    ctx: &mut CompileCtx,
) -> Predicate {
    let Some(meta_field) = MetaField::resolve(name) else {
        ctx.push_diagnostic(diag_unknown_meta(field_span, name));
        return Predicate::Const(false);
    };
    if m.prefix.is_some() {
        ctx.push_diagnostic(diag_meta_with_prefix(m.prefix_span, field_span));
        return Predicate::Const(false);
    }
    let Some(expr) = &m.expression else {
        ctx.push_diagnostic(diag_meta_requires_comparison(field_span));
        return Predicate::Const(false);
    };
    let Some(comparison) = make_meta_comparison(meta_field, expr, &mut ctx.reporter()) else {
        return Predicate::Const(false);
    };
    let (target, once) = if has_wildcard {
        (LeafTarget::All, false)
    } else {
        (
            LeafTarget::Ids(matched.iter().map(|m| m.id()).collect()),
            matched.len() == 1 && matched[0].once(),
        )
    };
    match ctx.push_leaf(Leaf {
        target,
        level: m.level.clone(),
        comparison: Some(comparison),
        once,
    }) {
        Some(idx) => Predicate::Leaf(idx),
        None => {
            ctx.push_diagnostic(diag_too_many_leaves(m.tag_list_span, 1));
            Predicate::Const(false)
        }
    }
}

// ---------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------

/// Whether a chain at hierarchical `level` satisfies a `{N[+-]}` filter.
/// The comparison is on the raw stored level (0 = root); `OrHigher` is the
/// more-deeply-nested direction (larger number), matching `fmt_level`.
fn level_matches(filter: &TagLevel, level: u8) -> bool {
    let level = level as u32;
    match filter.scope {
        TagLevelScope::Exact => level == filter.level,
        TagLevelScope::OrHigher => level >= filter.level,
        TagLevelScope::OrLower => level <= filter.level,
    }
}

/// Evaluate the predicate against the current context and transaction xid.
/// Uses Kleene three-valued logic; returns `Undecided` when the truth value
/// is not yet decided. The matcher uses this to short-circuit walks early.
/// `level` is the evaluated chain's hierarchical level (for `*{N}` filters).
/// Evaluate an `xid <op> value` atom. An absent xid (a record with no
/// transaction context) cannot satisfy any xid comparison, so it is
/// uniformly false; `not` above it still negates that result.
fn xid_satisfies(xid: Option<Xid>, operator: &XidOperator, value: u64) -> bool {
    let Some(xid) = xid else { return false };
    let xid = xid.get();
    match operator {
        XidOperator::Equal => xid == value,
        XidOperator::NotEqual => xid != value,
        XidOperator::LessThan => xid < value,
        XidOperator::LessThanOrEqual => xid <= value,
        XidOperator::GreaterThan => xid > value,
        XidOperator::GreaterThanOrEqual => xid >= value,
    }
}

fn evaluate_predicate(predicate: &Predicate, ctx: &EvalCtx, txn: TxnCtx) -> Tristate {
    match predicate {
        Predicate::Const(b) => {
            if *b {
                Tristate::True
            } else {
                Tristate::False
            }
        }
        Predicate::Leaf(idx) => {
            let bit = 1u64 << *idx;
            if ctx.decided & bit == 0 {
                Tristate::Undecided
            } else if ctx.value & bit != 0 {
                Tristate::True
            } else {
                Tristate::False
            }
        }
        Predicate::Xid { operator, value } => {
            if xid_satisfies(txn.xid, operator, *value) {
                Tristate::True
            } else {
                Tristate::False
            }
        }
        Predicate::Any { level: filter } => {
            // A level filter on `*` is a per-chain constant: if it doesn't
            // match this chain's level the wildcard is False regardless of
            // records; otherwise it's True once any record is seen.
            if filter
                .as_ref()
                .is_some_and(|f| !level_matches(f, txn.level))
            {
                Tristate::False
            } else if ctx.any_seen {
                Tristate::True
            } else {
                Tristate::Undecided
            }
        }
        Predicate::Not(inner) => match evaluate_predicate(inner, ctx, txn) {
            Tristate::True => Tristate::False,
            Tristate::False => Tristate::True,
            Tristate::Undecided => Tristate::Undecided,
        },
        Predicate::And(operands) => {
            let mut result = Tristate::True;
            for p in operands {
                match evaluate_predicate(p, ctx, txn) {
                    Tristate::False => return Tristate::False,
                    Tristate::Undecided => result = Tristate::Undecided,
                    Tristate::True => {}
                }
            }
            result
        }
        Predicate::Or(operands) => {
            let mut result = Tristate::False;
            for p in operands {
                match evaluate_predicate(p, ctx, txn) {
                    Tristate::True => return Tristate::True,
                    Tristate::Undecided => result = Tristate::Undecided,
                    Tristate::False => {}
                }
            }
            result
        }
    }
}

/// End-of-walk predicate evaluation. Treats Undecided leaves as not
/// satisfied (False), giving the existential semantics: `Leaf(P)` is true
/// only if some record satisfied P. Composes through the predicate with
/// classical boolean logic.
fn finalize_predicate(predicate: &Predicate, ctx: &EvalCtx, txn: TxnCtx) -> bool {
    match predicate {
        Predicate::Const(b) => *b,
        Predicate::Leaf(idx) => ctx.value & (1u64 << *idx) != 0,
        Predicate::Xid { operator, value } => xid_satisfies(txn.xid, operator, *value),
        Predicate::Any { level: filter } => {
            filter.as_ref().is_none_or(|f| level_matches(f, txn.level)) && ctx.any_seen
        }
        Predicate::Not(inner) => !finalize_predicate(inner, ctx, txn),
        Predicate::And(operands) => operands.iter().all(|p| finalize_predicate(p, ctx, txn)),
        Predicate::Or(operands) => operands.iter().any(|p| finalize_predicate(p, ctx, txn)),
    }
}

/// Evaluate a single leaf against a record (already known to match by
/// dispatch). A `{N[+-]}` level filter is compared against the context's
/// level; a leaf with `comparison: None` is a name-only match.
fn evaluate_leaf(leaf: &Leaf, record: &Record<'_>, txn: TxnCtx) -> bool {
    if let Some(filter) = &leaf.level
        && !level_matches(filter, txn.level)
    {
        return false;
    }
    match &leaf.comparison {
        None => true,
        Some(cmp) => evaluate_comparison(cmp, record, txn),
    }
}

/// Signed epoch millis of a timestamp, the comparison domain for the
/// meta-field predicates.
fn system_time_ms(t: SystemTime) -> i64 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

/// `eq` on bytes: exact, or folding ASCII case when `caseless`.
fn bytes_equal(a: &[u8], b: &[u8], caseless: bool) -> bool {
    if caseless {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn evaluate_comparison(cmp: &CompiledComparison, record: &Record<'_>, txn: TxnCtx) -> bool {
    match cmp {
        CompiledComparison::TimeCompare {
            operator,
            operand_ms,
        } => compare_ord(system_time_ms(record.timestamp), *operand_ms, operator),
        CompiledComparison::DeltaCompare {
            operator,
            operand_ms,
        } => {
            // No anchor means no transaction context: unsatisfiable,
            // mirroring absent-xid semantics.
            let Some(anchor) = txn.anchor else {
                return false;
            };
            let delta_ms = system_time_ms(record.timestamp) - system_time_ms(anchor);
            compare_ord(delta_ms, *operand_ms, operator)
        }
        CompiledComparison::Const(b) => *b,
        CompiledComparison::FieldPresent { field_index } => {
            let fields = record.meta.fields();
            if *field_index >= fields.len() {
                return false;
            }
            fields[*field_index]
                .is_present(record.data)
                .unwrap_or(false)
        }
        CompiledComparison::EnumSet {
            field_index,
            values,
            negate,
        } => {
            let fields = record.meta.fields();
            if *field_index >= fields.len() {
                return false;
            }
            let Ok(raw) = fields[*field_index].read_u8(record.data) else {
                return false;
            };
            let found = values.contains(&raw);
            if *negate { !found } else { found }
        }
        CompiledComparison::Regex {
            field_index,
            regex,
            negate,
            caseless: _,
        } => {
            let fields = record.meta.fields();
            if *field_index >= fields.len() {
                return false;
            }
            let field = &fields[*field_index];
            // For Str fields, match directly against the bytes (no allocation).
            let matched = if field.field_type == FieldType::Str {
                let Ok(bytes) = field.read_str(record.data) else {
                    return false;
                };
                let s = std::str::from_utf8(bytes).unwrap_or("");
                regex.is_match(s)
            } else {
                // Non-string fields: render into stack buffer (no allocation).
                let mut buf = [0u8; 64];
                let len = render_field_to_buf(field, record.data, &mut buf);
                if len == 0 {
                    return false;
                }
                let s = std::str::from_utf8(&buf[..len]).unwrap_or("");
                regex.is_match(s)
            };
            if *negate { !matched } else { matched }
        }
        CompiledComparison::IntCompare {
            field_index,
            operator,
            operand,
        } => {
            let fields = record.meta.fields();
            if *field_index >= fields.len() {
                return false;
            }
            let field = &fields[*field_index];
            let Ok(val) = read_field_as_i128(field, record.data) else {
                return false;
            };
            compare_ord(val, *operand, operator)
        }
        CompiledComparison::TsCompare {
            field_index,
            operator,
            operand_us,
        } => {
            let fields = record.meta.fields();
            if *field_index >= fields.len() {
                return false;
            }
            let Ok(val) = fields[*field_index].read_ts(record.data) else {
                return false;
            };
            compare_ord(val, *operand_us, operator)
        }
        CompiledComparison::FloatCompare {
            field_index,
            operator,
            operand,
        } => {
            let fields = record.meta.fields();
            if *field_index >= fields.len() {
                return false;
            }
            let field = &fields[*field_index];
            let Ok(val) = read_field_as_f64(field, record.data) else {
                return false;
            };
            compare_f64_direct(val, *operand, operator)
        }
        CompiledComparison::IpCompare {
            field_index,
            operand,
            mask,
            prefix_len: _,
            negate,
        } => {
            let fields = record.meta.fields();
            if *field_index >= fields.len() {
                return false;
            }
            // Raw byte compare bypasses read_ip, so check presence here:
            // an absent field's zeroed slot must not equal operand `::`,
            // nor fall inside `::/0`.
            if !fields[*field_index]
                .is_present(record.data)
                .unwrap_or(false)
            {
                return false;
            }
            let offset = fields[*field_index].offset as usize;
            if record.data.len() < offset + 16 {
                return false;
            }
            let slot: [u8; 16] = record.data[offset..offset + 16]
                .try_into()
                .expect("length checked above");
            let equal = u128::from_be_bytes(slot) & *mask == *operand;
            if *negate { !equal } else { equal }
        }
        CompiledComparison::StrCompare {
            field_index,
            operand_bytes,
            negate,
            caseless,
        } => {
            let fields = record.meta.fields();
            if *field_index >= fields.len() {
                return false;
            }
            let Ok(data) = fields[*field_index].read_str(record.data) else {
                return false;
            };
            let equal = bytes_equal(data, operand_bytes, *caseless);
            if *negate { !equal } else { equal }
        }
        CompiledComparison::TextCompare {
            prefix,
            subfield,
            comparison,
        } => {
            let fields = record.meta.fields();
            if fields.is_empty() || fields[0].field_type != FieldType::Text {
                return false;
            }
            let field = &fields[0];

            // Prefix check
            if let Some(query_prefix) = prefix {
                let Ok(record_prefix) = field.read_text_prefix(record.data) else {
                    return false;
                };
                let prefix_str = std::str::from_utf8(record_prefix).unwrap_or("");
                if !prefix_str.eq_ignore_ascii_case(query_prefix) {
                    return false;
                }
            }

            // The text a subfield counts words in and a comparison reads:
            // the value after a query prefix, else the full text (prefix +
            // delimiter + value).
            let text = || {
                if prefix.is_some() {
                    field.read_text_value(record.data)
                } else {
                    field.read_text_full(record.data)
                }
            };

            // No comparison: prefix-only match, or - for a bare subfield
            // selector - a subfield presence test.
            let Some(cmp) = comparison else {
                return match subfield {
                    Some(n) => text().is_ok_and(|t| text_word(t, *n).is_some()),
                    None => true,
                };
            };

            // The comparison target as raw bytes: the text, or its Nth word
            // (1-based). Kept as bytes so the byte-native operators (eq/ne
            // and ordering) skip UTF-8 validation on this high-bandwidth
            // path - only regex and numeric parsing, which genuinely need
            // `&str`, validate, and only then. The values are untrusted
            // shared-memory bytes with no UTF-8 guarantee, so an unchecked
            // conversion would be unsound.
            let Ok(text) = text() else {
                return false;
            };
            let target: &[u8] = match subfield {
                Some(n) => match text_word(text, *n) {
                    Some(w) => w.as_bytes(),
                    None => return false,
                },
                None => text,
            };

            match cmp.operator {
                TagOperator::RegExMatch | TagOperator::RegExNotMatch => {
                    // Regex needs `&str`. A non-UTF-8 value cannot be
                    // evaluated against a text pattern, so - like an
                    // unreadable field elsewhere in this matcher - the
                    // comparison is false for both `~` and `!~`, rather than
                    // matching against a fabricated empty string.
                    let Ok(s) = std::str::from_utf8(target) else {
                        return false;
                    };
                    let matched = cmp.regex.as_ref().is_some_and(|re| re.is_match(s));
                    if matches!(cmp.operator, TagOperator::RegExNotMatch) {
                        !matched
                    } else {
                        matched
                    }
                }
                TagOperator::StringEqual => {
                    bytes_equal(target, cmp.operand.string.as_bytes(), cmp.caseless)
                }
                TagOperator::StringNotEqual => {
                    !bytes_equal(target, cmp.operand.string.as_bytes(), cmp.caseless)
                }
                TagOperator::Equal
                | TagOperator::NotEqual
                | TagOperator::LessThan
                | TagOperator::LessThanOrEqual
                | TagOperator::GreaterThan
                | TagOperator::GreaterThanOrEqual => {
                    // Numeric comparison needs `&str` to parse; validate only
                    // when the operand is itself numeric.
                    if (cmp.operand.integer.is_some() || cmp.operand.float.is_some())
                        && let Ok(s) = std::str::from_utf8(target)
                    {
                        // Parsed at the operand's width so a subfield
                        // wider than i64 compares numerically too.
                        if let Some(op_int) = cmp.operand.integer
                            && let Ok(val) = s.parse::<i128>()
                        {
                            return compare_ord(val, op_int, &cmp.operator);
                        }
                        if let Some(op_float) = cmp.operand.float
                            && let Ok(val) = s.parse::<f64>()
                        {
                            return compare_f64_direct(val, op_float, &cmp.operator);
                        }
                    }
                    // Non-numeric: lexicographic comparison. `str` ordering is
                    // byte-lexicographic, so comparing bytes is identical.
                    let cmp_result = target.cmp(cmp.operand.string.as_bytes());
                    match cmp.operator {
                        TagOperator::Equal => cmp_result == std::cmp::Ordering::Equal,
                        TagOperator::NotEqual => cmp_result != std::cmp::Ordering::Equal,
                        TagOperator::LessThan => cmp_result == std::cmp::Ordering::Less,
                        TagOperator::LessThanOrEqual => cmp_result != std::cmp::Ordering::Greater,
                        TagOperator::GreaterThan => cmp_result == std::cmp::Ordering::Greater,
                        TagOperator::GreaterThanOrEqual => cmp_result != std::cmp::Ordering::Less,
                        _ => false,
                    }
                }
            }
        }
        CompiledComparison::WithPrefix {
            field_index,
            target,
            inner,
        } => {
            let fields = record.meta.fields();
            let Some(field) = fields.get(*field_index) else {
                return false;
            };
            // Each accessor rejects a field of the wrong type, so the
            // compile-time type check needs no restating here.
            let hit = match target {
                PrefixTarget::Text(prefix) => field
                    .read_str(record.data)
                    .ok()
                    .and_then(|raw| std::str::from_utf8(raw).ok())
                    .is_some_and(|value| value.eq_ignore_ascii_case(prefix)),
                // The variant list was resolved at compile time, so this is
                // a set test on the stored discriminant. A stored value
                // outside the schema's range simply matches nothing.
                PrefixTarget::Variants(values) => field
                    .read_u8(record.data)
                    .is_ok_and(|raw| values.contains(&raw)),
            };
            if !hit {
                return false;
            }
            match inner {
                Some(cmp) => evaluate_comparison(cmp, record, txn),
                None => true,
            }
        }
    }
}

/// Read a field's value as i128 directly, without FieldValue wrapping.
/// Every integer type widens into `i128` losslessly, which is the point:
/// reading a `u64` as `i64` turned the top half of its range negative, so
/// `> 0` was false for values above `i64::MAX`.
fn read_field_as_i128(
    field: &crate::protocol::FieldDescriptor,
    data: &[u8],
) -> Result<i128, crate::node::FieldError> {
    match &field.field_type {
        FieldType::U8 | FieldType::Enum(_) => field.read_u8(data).map(|v| v as i128),
        FieldType::U16 => field.read_u16(data).map(|v| v as i128),
        FieldType::U32 => field.read_u32(data).map(|v| v as i128),
        FieldType::U64 => field.read_u64(data).map(|v| v as i128),
        FieldType::I8 => field.read_i8(data).map(|v| v as i128),
        FieldType::I16 => field.read_i16(data).map(|v| v as i128),
        FieldType::I32 => field.read_i32(data).map(|v| v as i128),
        FieldType::I64 => field.read_i64(data).map(|v| v as i128),
        _ => Err(crate::node::FieldError::TypeMismatch),
    }
}

/// The inclusive range a field type's storage can hold, as `i128` so
/// `u64` and `i64` are both expressible. `None` for non-integer types.
fn int_field_range(ft: &FieldType) -> Option<(i128, i128)> {
    let range = match ft {
        // An enum is stored as a u8; a query may name a variant index the
        // schema has not declared yet, but never one a byte cannot hold.
        FieldType::U8 | FieldType::Enum(_) => (0, u8::MAX as i128),
        FieldType::U16 => (0, u16::MAX as i128),
        FieldType::U32 => (0, u32::MAX as i128),
        FieldType::U64 => (0, u64::MAX as i128),
        FieldType::I8 => (i8::MIN as i128, i8::MAX as i128),
        FieldType::I16 => (i16::MIN as i128, i16::MAX as i128),
        FieldType::I32 => (i32::MIN as i128, i32::MAX as i128),
        FieldType::I64 => (i64::MIN as i128, i64::MAX as i128),
        _ => return None,
    };
    Some(range)
}

/// How an operand relates to an integer field's range.
enum IntOperand {
    /// Integral and storable: compare exactly.
    Exact(i128),
    /// Integral but outside the field's range, carrying that range for
    /// the diagnostic.
    OutOfRange { lo: i128, hi: i128 },
    /// Not an integer, so the caller may still try the float path.
    NotInteger,
}

/// Classify a numeric operand against an integer field. An integral
/// literal too wide even for `i128` counts as out of range rather than
/// falling through to the float path: promoting it to `f64` would round
/// it and match its neighbours, so `== 18446744073709551614` reported a
/// match on `u64::MAX`. Hex, octal and binary literals classify like
/// decimal ones - the radix is the operand's spelling, not its type.
fn int_operand_for_field(ft: &FieldType, operand: &TagOperand) -> IntOperand {
    let Some((lo, hi)) = int_field_range(ft) else {
        return IntOperand::NotInteger;
    };
    if let Some(v) = operand.integer {
        return if (lo..=hi).contains(&v) {
            IntOperand::Exact(v)
        } else {
            IntOperand::OutOfRange { lo, hi }
        };
    }
    if super::parser::is_integer_literal(&operand.string) {
        return IntOperand::OutOfRange { lo, hi };
    }
    IntOperand::NotInteger
}

/// Read a field's value as f64 directly, without FieldValue wrapping.
fn read_field_as_f64(
    field: &crate::protocol::FieldDescriptor,
    data: &[u8],
) -> Result<f64, crate::node::FieldError> {
    match &field.field_type {
        FieldType::F32 => field.read_f32(data).map(|v| v as f64),
        FieldType::F64 => field.read_f64(data),
        // Integer fields promoted to f64
        FieldType::U8 | FieldType::Enum(_) => field.read_u8(data).map(|v| v as f64),
        FieldType::U16 => field.read_u16(data).map(|v| v as f64),
        FieldType::U32 => field.read_u32(data).map(|v| v as f64),
        FieldType::U64 => field.read_u64(data).map(|v| v as f64),
        FieldType::I8 => field.read_i8(data).map(|v| v as f64),
        FieldType::I16 => field.read_i16(data).map(|v| v as f64),
        FieldType::I32 => field.read_i32(data).map(|v| v as f64),
        FieldType::I64 => field.read_i64(data).map(|v| v as f64),
        _ => Err(crate::node::FieldError::TypeMismatch),
    }
}

/// Ordering comparison shared by every pre-coerced integer operand: the
/// `i128` field compares and the `i64` millis/micros ones alike.
fn compare_ord<T: Ord>(a: T, b: T, op: &TagOperator) -> bool {
    match op {
        TagOperator::Equal => a == b,
        TagOperator::NotEqual => a != b,
        TagOperator::LessThan => a < b,
        TagOperator::LessThanOrEqual => a <= b,
        TagOperator::GreaterThan => a > b,
        TagOperator::GreaterThanOrEqual => a >= b,
        _ => false,
    }
}

fn compare_f64_direct(a: f64, b: f64, op: &TagOperator) -> bool {
    match op {
        TagOperator::Equal => a == b,
        TagOperator::NotEqual => a != b,
        TagOperator::LessThan => a < b,
        TagOperator::LessThanOrEqual => a <= b,
        TagOperator::GreaterThan => a > b,
        TagOperator::GreaterThanOrEqual => a >= b,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// CompiledQuery - public surface
// ---------------------------------------------------------------------------

/// A compiled query: parsed expression plus an executable match plan.
/// Constructed only via [`super::compile`], which returns
/// `Err(CompileError)` if any parse- or compile-time diagnostic surfaced.
///
/// The match plan is per-transaction: leaf state accumulates over a single
/// transaction's record chain.
#[derive(Debug)]
pub struct CompiledQuery {
    sources: Vec<super::diagnostic::SourceEntry>,
    leaves: Vec<Leaf>,
    /// Sorted by `RecordId` for binary-search lookup. The `u64` is a
    /// bitset of leaf indices that target the corresponding record id.
    dispatch: Vec<(RecordId, u64)>,
    /// Bitset of leaf indices (same bit <-> leaf correspondence as the
    /// dispatch values) whose leaves target every record regardless of
    /// id. Consulted on every step alongside the dispatch lookup.
    catch_all: u64,
    predicate: Predicate,
    skipped: Vec<SkippedType>,
}

impl CompiledQuery {
    pub(super) fn new(
        sources: Vec<super::diagnostic::SourceEntry>,
        expression: Expression,
        store: &dyn SchemaRegistry,
        options: CompileOptions,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Self {
        let mut ctx = CompileCtx::new(diagnostics, options);
        let predicate = compile_expr(&expression, store, &mut ctx);
        if predicate.height() > MAX_PREDICATE_HEIGHT {
            ctx.push_diagnostic(diag_too_deep());
        }
        let mut dispatch: Vec<(RecordId, u64)> = ctx.dispatch.into_iter().collect();
        dispatch.sort_by_key(|(id, _)| *id);
        Self {
            sources,
            leaves: ctx.leaves,
            dispatch,
            catch_all: ctx.catch_all,
            predicate,
            skipped: ctx.skipped,
        }
    }

    /// The record types a glob in the query matched but the match does
    /// not fit, in expansion order. Empty for a query without globs.
    pub fn skipped(&self) -> &[SkippedType] {
        &self.skipped
    }

    /// Return the bitset of leaf indices that target `id`, or 0 if none.
    fn dispatch_lookup(&self, id: RecordId) -> u64 {
        match self.dispatch.binary_search_by_key(&id, |&(rid, _)| rid) {
            Ok(idx) => self.dispatch[idx].1,
            Err(_) => 0,
        }
    }

    /// Reset the ctx for a fresh walk against this query.
    pub(crate) fn begin(&self, ctx: &mut EvalCtx) {
        ctx.reset();
    }

    /// Feed one record to a per-query walk. Updates `ctx` in place and
    /// returns whether the query has decided. `txn` is the transaction
    /// context to evaluate against, the same for every record of a walk;
    /// an absent `txn.xid` (a record with no transaction, e.g. a
    /// channel-sourced record) makes every `xid` comparison
    /// unsatisfiable. A walk ends at `Decided`: a step after it returns
    /// `Continue` unless the record decides a leaf.
    pub(crate) fn step(&self, ctx: &mut EvalCtx, record: &Record<'_>, txn: TxnCtx) -> StepOutcome {
        let first = !ctx.any_seen;
        ctx.any_seen = true;
        let decided = ctx.decided;
        // Visit each leaf that targets this record AND is still undecided.
        // Catch-all leaves target every record, so they join every visit.
        let mut pending = (self.dispatch_lookup(record.id) | self.catch_all) & !ctx.decided;
        while pending != 0 {
            let idx = pending.trailing_zeros() as LeafIdx;
            let bit = 1u64 << idx;
            // Clear the lowest set bit; subtracting 1 flips it and all
            // bits below, so the AND retains only bits above.
            pending &= pending - 1;
            let leaf = &self.leaves[idx as usize];
            if evaluate_leaf(leaf, record, txn) {
                ctx.decided |= bit;
                ctx.value |= bit;
            } else if leaf.once {
                ctx.decided |= bit;
            }
        }
        // The predicate depends on the decided leaves, `any_seen` and
        // `txn` only, so it is still undecided unless this record is
        // the first or decided a leaf.
        if !first && ctx.decided == decided {
            return StepOutcome::Continue;
        }
        match evaluate_predicate(&self.predicate, ctx, txn) {
            Tristate::True => StepOutcome::Decided(true),
            Tristate::False => StepOutcome::Decided(false),
            Tristate::Undecided => StepOutcome::Continue,
        }
    }

    /// End-of-walk: collapse remaining `Undecided` leaves to `False`
    /// and return the final boolean. `not foo` against a chain without
    /// a `foo` record correctly resolves to True under this rule.
    pub(crate) fn finish(&self, ctx: &EvalCtx, txn: TxnCtx) -> bool {
        finalize_predicate(&self.predicate, ctx, txn)
    }

    /// Evaluate this query as a predicate over a single record paired
    /// with the [`TxnCtx`] to assert it against. Equivalent to
    /// [`evaluate`](Self::evaluate) over the one-record transaction
    /// `[record]`.
    ///
    /// The context is caller-supplied, not intrinsic to the record: a
    /// validation state machine pairs each record with the transaction
    /// identity it wants tested (see [`TxnCtx`] for the absent-value
    /// semantics).
    ///
    /// Cross-record constructs (e.g. `foo and bar` naming two different
    /// record types) can never be satisfied by a single record and so
    /// resolve to `false`; this is a natural consequence of the shared
    /// evaluation logic, not a special case.
    pub fn matches_record(&self, record: &Record<'_>, txn: TxnCtx) -> bool {
        let mut ctx = EvalCtx::new();
        self.begin(&mut ctx);
        match self.step(&mut ctx, record, txn) {
            StepOutcome::Decided(b) => b,
            StepOutcome::Continue => self.finish(&ctx, txn),
        }
    }

    /// Evaluate the query against a single transaction's record chain.
    pub fn evaluate<'a, I>(&self, records: I, txn: TxnCtx) -> bool
    where
        I: IntoIterator<Item = Record<'a>>,
    {
        let mut ctx = EvalCtx::new();
        self.begin(&mut ctx);
        for record in records {
            match self.step(&mut ctx, &record, txn) {
                StepOutcome::Decided(b) => return b,
                StepOutcome::Continue => {}
            }
        }
        self.finish(&ctx, txn)
    }

    /// Test-only: evaluate the query against a single record at root level
    /// (0). A thin shim over the public [`matches_record`](Self::matches_record)
    /// so the tests exercise the real single-record path. The `ctx`
    /// parameter is vestigial (all call sites pass `None`); a fresh context
    /// is always used.
    #[cfg(test)]
    fn test_evaluate_record(
        &self,
        _ctx: Option<&mut EvalCtx>,
        record: &Record<'_>,
        xid: Xid,
    ) -> bool {
        self.matches_record(record, TxnCtx::new(xid, 0))
    }

    /// The query's sources, in source_id order.
    pub fn sources(&self) -> &[super::diagnostic::SourceEntry] {
        &self.sources
    }

    /// Return a Display wrapper that pretty-prints the compiled query,
    /// resolving record IDs and field indices to names via the store.
    pub fn display<'a>(&'a self, store: &'a dyn SchemaRegistry) -> CompiledQueryDisplay<'a> {
        CompiledQueryDisplay { query: self, store }
    }
}

/// A Display wrapper for pretty-printing a compiled query with resolved names.
pub struct CompiledQueryDisplay<'a> {
    query: &'a CompiledQuery,
    store: &'a dyn SchemaRegistry,
}

impl std::fmt::Display for CompiledQueryDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt_predicate(&self.query.predicate, &self.query.leaves, self.store, f, 0)?;
        // The predicate ends without a newline; each skipped line opens
        // with one so the block reads as its own paragraph and the
        // whole stays newline-free at the end like the predicate.
        for s in &self.query.skipped {
            let kind = match s.kind {
                SkipKind::Absent => "absent",
                SkipKind::Unfit => "unfit",
            };
            write!(f, "\nskipped `{}` ({kind}): {}", s.name, s.detail)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Display formatting
// ---------------------------------------------------------------------------

/// Format a field reference as `[name (idx=N)]` or `[idx=N]`.
fn fmt_field(
    field_index: usize,
    meta: Option<&RecordMeta>,
    f: &mut std::fmt::Formatter<'_>,
) -> std::fmt::Result {
    if let Some(meta) = meta {
        let fields = meta.fields();
        if let Some(fd) = fields.get(field_index) {
            return write!(f, "[{} (idx={})]", fd.name, field_index);
        }
    }
    write!(f, "[idx={}]", field_index)
}

/// Format a TagOperator as its query syntax symbol.
fn fmt_operator(op: &TagOperator) -> &'static str {
    match op {
        TagOperator::Equal => "==",
        TagOperator::NotEqual => "!=",
        TagOperator::LessThan => "<",
        TagOperator::LessThanOrEqual => "<=",
        TagOperator::GreaterThan => ">",
        TagOperator::GreaterThanOrEqual => ">=",
        TagOperator::StringEqual => "eq",
        TagOperator::StringNotEqual => "ne",
        TagOperator::RegExMatch => "~",
        TagOperator::RegExNotMatch => "!~",
    }
}

/// Format a record header as `name (id=N)`.
fn fmt_record_header(
    record_id: RecordId,
    meta: Option<&RecordMeta>,
    f: &mut std::fmt::Formatter<'_>,
) -> std::fmt::Result {
    if let Some(meta) = meta {
        write!(f, "{} (id={})", meta.name(), record_id)
    } else {
        write!(f, "<unknown> (id={})", record_id)
    }
}

/// Format indentation.
fn write_indent(f: &mut std::fmt::Formatter<'_>, indent: usize) -> std::fmt::Result {
    for _ in 0..indent {
        write!(f, "  ")?;
    }
    Ok(())
}

/// Format a level filter suffix.
fn fmt_level(level: &Option<TagLevel>, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    if let Some(lvl) = level {
        match lvl.scope {
            TagLevelScope::Exact => write!(f, " [level={}]", lvl.level),
            TagLevelScope::OrHigher => write!(f, " [level>={}]", lvl.level),
            TagLevelScope::OrLower => write!(f, " [level<={}]", lvl.level),
        }
    } else {
        Ok(())
    }
}

/// Resolve enum u8 values to variant names.
fn fmt_enum_values(
    values: &[u8],
    field_index: usize,
    meta: Option<&RecordMeta>,
    f: &mut std::fmt::Formatter<'_>,
) -> std::fmt::Result {
    write!(f, "{{")?;
    let variants = meta.and_then(|m| {
        let fields = m.fields();
        fields.get(field_index).and_then(|fd| {
            if let FieldType::Enum(ref v) = fd.field_type {
                Some(v)
            } else {
                None
            }
        })
    });
    for (i, val) in values.iter().enumerate() {
        if i > 0 {
            write!(f, ", ")?;
        }
        if let Some(variants) = variants {
            if let Some(name) = variants.get(*val as usize) {
                write!(f, "\"{}\"", name)?;
            } else {
                write!(f, "{}", val)?;
            }
        } else {
            write!(f, "{}", val)?;
        }
    }
    write!(f, "}}")
}

/// Format a single CompiledComparison.
fn fmt_comparison(
    cmp: &CompiledComparison,
    meta: Option<&RecordMeta>,
    f: &mut std::fmt::Formatter<'_>,
) -> std::fmt::Result {
    match cmp {
        CompiledComparison::Const(b) => write!(f, "const {}", b),
        CompiledComparison::FieldPresent { field_index } => {
            fmt_field(*field_index, meta, f)?;
            write!(f, " present")
        }
        CompiledComparison::TimeCompare {
            operator,
            operand_ms,
        } => {
            let ts = if *operand_ms >= 0 {
                SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(*operand_ms as u64)
            } else {
                SystemTime::UNIX_EPOCH - std::time::Duration::from_millis(operand_ms.unsigned_abs())
            };
            write!(
                f,
                "[@time] {} {} (time)",
                fmt_operator(operator),
                crate::render::time::Absolute(ts)
            )
        }
        CompiledComparison::DeltaCompare {
            operator,
            operand_ms,
        } => {
            let sign = if *operand_ms < 0 { "-" } else { "" };
            let abs = operand_ms.unsigned_abs();
            write!(
                f,
                "[@delta] {} {}{}.{:03} (delta)",
                fmt_operator(operator),
                sign,
                abs / 1000,
                abs % 1000
            )
        }
        CompiledComparison::EnumSet {
            field_index,
            values,
            negate,
        } => {
            fmt_field(*field_index, meta, f)?;
            if *negate {
                write!(f, " not in ")?;
            } else {
                write!(f, " in ")?;
            }
            fmt_enum_values(values, *field_index, meta, f)?;
            write!(f, "  (enum set)")
        }
        CompiledComparison::Regex {
            field_index,
            regex,
            negate,
            caseless,
        } => {
            fmt_field(*field_index, meta, f)?;
            let op = if *negate { "!~" } else { "~" };
            let kind = if *caseless { "caseless regex" } else { "regex" };
            write!(f, " {op} \"{}\"  ({kind})", regex.as_str())
        }
        CompiledComparison::IntCompare {
            field_index,
            operator,
            operand,
        } => {
            fmt_field(*field_index, meta, f)?;
            write!(f, " {} {}  (int)", fmt_operator(operator), operand)
        }
        CompiledComparison::FloatCompare {
            field_index,
            operator,
            operand,
        } => {
            fmt_field(*field_index, meta, f)?;
            write!(f, " {} {}  (float)", fmt_operator(operator), operand)
        }
        CompiledComparison::TsCompare {
            field_index,
            operator,
            operand_us,
        } => {
            fmt_field(*field_index, meta, f)?;
            write!(
                f,
                " {} {}  (ts)",
                fmt_operator(operator),
                crate::render::time::AbsoluteMicros(*operand_us)
            )
        }
        CompiledComparison::IpCompare {
            field_index,
            operand,
            mask: _,
            prefix_len,
            negate,
        } => {
            fmt_field(*field_index, meta, f)?;
            let addr = std::net::Ipv6Addr::from(*operand);
            // An IPv4-mapped operand shows in its own family with its
            // own prefix width; a full-length prefix is a plain address.
            let (display, len, width) = match addr.to_ipv4_mapped() {
                Some(v4) if *prefix_len >= 96 => (format!("{v4}"), prefix_len - 96, 32),
                _ => (format!("{addr}"), *prefix_len, 128),
            };
            let op = if *negate { "!=" } else { "==" };
            if len == width {
                write!(f, " {op} {display}  (ip)")
            } else {
                write!(f, " {op} {display}/{len}  (ip)")
            }
        }
        CompiledComparison::StrCompare {
            field_index,
            operand_bytes,
            negate,
            caseless,
        } => {
            fmt_field(*field_index, meta, f)?;
            let s = std::str::from_utf8(operand_bytes).unwrap_or("<non-utf8>");
            let op = if *negate { "ne" } else { "eq" };
            let kind = if *caseless {
                "caseless str bytes"
            } else {
                "str bytes"
            };
            write!(f, " {op} \"{s}\"  ({kind})")
        }
        CompiledComparison::TextCompare {
            prefix,
            subfield,
            comparison,
        } => {
            write!(f, "text")?;
            if let Some(pfx) = prefix {
                write!(f, ":{}", pfx)?;
            }
            if let Some(sf) = subfield {
                write!(f, "[{}]", sf)?;
            }
            if let Some(cmp) = comparison {
                write!(
                    f,
                    " {} \"{}\"",
                    fmt_operator(&cmp.operator),
                    cmp.operand.string
                )?;
                if cmp.caseless {
                    write!(f, "  (caseless)")?;
                }
            }
            Ok(())
        }
        CompiledComparison::WithPrefix {
            field_index,
            target,
            inner,
        } => {
            fmt_field(*field_index, meta, f)?;
            match target {
                PrefixTarget::Text(prefix) => write!(f, " :{prefix}")?,
                PrefixTarget::Variants(values) => {
                    write!(f, " :")?;
                    fmt_enum_values(values, *field_index, meta, f)?;
                }
            }
            if let Some(inner) = inner {
                write!(f, " -> ")?;
                fmt_comparison(inner, meta, f)?;
            }
            Ok(())
        }
    }
}

/// Format a leaf header: `name (id=N) [level=...] -> comparison` (or `-> match`).
/// A shared-target leaf lists every targeted record; a catch-all leaf
/// prints `any record`.
fn fmt_leaf(
    leaf: &Leaf,
    store: &dyn SchemaRegistry,
    f: &mut std::fmt::Formatter<'_>,
) -> std::fmt::Result {
    let meta = match &leaf.target {
        LeafTarget::Ids(ids) => {
            for (i, id) in ids.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                fmt_record_header(*id, store.record_type_by_id(*id), f)?;
            }
            ids.first().and_then(|id| store.record_type_by_id(*id))
        }
        LeafTarget::All => {
            write!(f, "any record")?;
            None
        }
    };
    if leaf.once {
        write!(f, " (once)")?;
    }
    fmt_level(&leaf.level, f)?;
    match &leaf.comparison {
        Some(cmp) => {
            write!(f, " -> ")?;
            fmt_comparison(cmp, meta, f)
        }
        None => write!(f, " -> match"),
    }
}

/// Recursively format a Predicate.
fn fmt_predicate(
    predicate: &Predicate,
    leaves: &[Leaf],
    store: &dyn SchemaRegistry,
    f: &mut std::fmt::Formatter<'_>,
    indent: usize,
) -> std::fmt::Result {
    match predicate {
        Predicate::Const(b) => {
            write_indent(f, indent)?;
            write!(f, "const {}", b)
        }
        Predicate::Leaf(idx) => {
            write_indent(f, indent)?;
            fmt_leaf(&leaves[*idx as usize], store, f)
        }
        Predicate::Xid { operator, value } => {
            write_indent(f, indent)?;
            write!(
                f,
                "xid {} {}",
                fmt_operator(&match operator {
                    XidOperator::Equal => TagOperator::Equal,
                    XidOperator::NotEqual => TagOperator::NotEqual,
                    XidOperator::LessThan => TagOperator::LessThan,
                    XidOperator::LessThanOrEqual => TagOperator::LessThanOrEqual,
                    XidOperator::GreaterThan => TagOperator::GreaterThan,
                    XidOperator::GreaterThanOrEqual => TagOperator::GreaterThanOrEqual,
                }),
                value
            )
        }
        Predicate::Any { level } => {
            write_indent(f, indent)?;
            write!(f, "match any record")?;
            fmt_level(level, f)
        }
        Predicate::Not(inner) => {
            write_indent(f, indent)?;
            writeln!(f, "NOT")?;
            fmt_predicate(inner, leaves, store, f, indent + 1)
        }
        Predicate::And(operands) | Predicate::Or(operands) => {
            write_indent(f, indent)?;
            let and = matches!(predicate, Predicate::And(_));
            write!(f, "{}", if and { "AND" } else { "OR" })?;
            for p in operands {
                writeln!(f)?;
                fmt_predicate(p, leaves, store, f, indent + 1)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_parse;
    use super::*;
    use crate::channel::Channel;
    use crate::format::Xid;
    use crate::node::ChainRef;
    use crate::node::local::LocalStore;
    use crate::registry::{RecordSpec, RecordTypeRegistry};
    use rand::random;
    use std::sync::Arc;

    /// Filler span for tests that exercise behaviour independent of source
    /// location.
    const DUMMY_SPAN: Span = Span {
        start: 0,
        end: 0,
        source_id: 0,
    };

    /// Compose a query expected to succeed. Panics with the rendered
    /// diagnostics if compose returns an error.
    fn compose_ok(query: &str, store: &dyn SchemaRegistry) -> CompiledQuery {
        super::super::compile(query, store)
            .unwrap_or_else(|e| panic!("compose failed for {query:?}:\n{}", e.render_plain()))
    }

    /// Compose a query expected to fail. Panics if compose succeeds.
    fn compose_err(
        query: &str,
        store: &dyn SchemaRegistry,
    ) -> super::super::diagnostic::CompileError {
        match super::super::compile(query, store) {
            Ok(_) => panic!("expected compile error for {query:?}, got Ok"),
            Err(e) => e,
        }
    }

    /// Compile an expression directly into a (Predicate, leaves, dispatch)
    /// triple, without going through CompiledQuery - handy for tests that
    /// inspect the compiled structure.
    fn test_compile(
        expr: &Expression,
        store: &dyn SchemaRegistry,
    ) -> (Predicate, Vec<Leaf>, Vec<Diagnostic>) {
        let mut diagnostics = Vec::new();
        let mut ctx = CompileCtx::new(&mut diagnostics, CompileOptions::default());
        let tree = compile_expr(expr, store, &mut ctx);
        (tree, ctx.leaves, diagnostics)
    }

    /// Helper: create a store, registry, and a channel with one record,
    /// returning the record context for eval testing.
    struct TestFixture {
        _store: crate::node::local::LocalStoreHandle,
        channel: Channel,
        xid: Xid,
    }

    impl TestFixture {
        fn new() -> (Self, RecordTypeRegistry) {
            let store = LocalStore::new(65536, 4096);
            let registry = RecordTypeRegistry::new(store.clone()).unwrap();
            let xid: Xid = random();
            let channel = Channel::new(xid, store.clone(), None).unwrap();
            (
                TestFixture {
                    _store: store,
                    channel,
                    xid,
                },
                registry,
            )
        }
    }

    /// Collect a chain's records via view iteration, so the resulting
    /// Vec can be passed to a query that consumes it. Records borrow
    /// from the head ref the caller passes in.
    fn collect_records<'a>(head: &'a ChainRef<Arc<LocalStore>>) -> Vec<Record<'a>> {
        head.as_view().records().collect()
    }

    #[test]
    fn compiled_query_resolves_name() {
        let (mut fix, registry) = TestFixture::new();

        crate::rusty_vessel_record!(Sensor {
            name: "sensor",
            fields: {
                temp: f32,
            }
        });
        let s = Sensor::register(&registry).unwrap();
        s.write(&mut fix.channel, 25.0f32).unwrap();

        let cq = compose_ok("sensor[temp] > 20.0", &registry);
        let head = fix.channel.head();
        let records = collect_records(&head);
        assert!(cq.evaluate(records, TxnCtx::new(fix.xid, 0)));
    }

    #[test]
    fn level_filter_on_wildcard_matches_exact_level() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Sensor {
            name: "sensor",
            fields: { temp: f32, }
        });
        let s = Sensor::register(&registry).unwrap();
        s.write(&mut fix.channel, 25.0f32).unwrap();
        let head = fix.channel.head();

        // `{1}*` matches only a level-1 chain.
        let cq = compose_ok("{1}*", &registry);
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 1)));
        assert!(!cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
        assert!(!cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 2)));
    }

    #[test]
    fn level_filter_or_higher_and_or_lower() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Sensor {
            name: "sensor",
            fields: { temp: f32, }
        });
        let s = Sensor::register(&registry).unwrap();
        s.write(&mut fix.channel, 25.0f32).unwrap();
        let head = fix.channel.head();

        // `{2+}`: level >= 2 (more deeply nested).
        let hi = compose_ok("{2+}sensor", &registry);
        assert!(!hi.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 1)));
        assert!(hi.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 2)));
        assert!(hi.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 5)));

        // `{1-}`: level <= 1.
        let lo = compose_ok("{1-}sensor", &registry);
        assert!(lo.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
        assert!(lo.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 1)));
        assert!(!lo.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 2)));
    }

    #[test]
    fn level_filter_composes_with_value_comparison() {
        // A leaf's level filter and value comparison must both hold.
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Sensor {
            name: "sensor",
            fields: { temp: f32, }
        });
        let s = Sensor::register(&registry).unwrap();
        s.write(&mut fix.channel, 25.0f32).unwrap();
        let head = fix.channel.head();

        let cq = compose_ok("{1}sensor[temp] > 20.0", &registry);
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 1)));
        // Right value, wrong level.
        assert!(!cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
    }

    #[test]
    fn compiled_query_unknown_name_is_false() {
        let (_fix, registry) = TestFixture::new();

        let expr = test_parse("nonexistent[field] == 1").unwrap();
        let (tree, _leaves, diagnostics) = test_compile(&expr, &registry);
        assert!(matches!(tree, Predicate::Const(false)));
        assert!(
            diagnostics
                .iter()
                .any(|e| e.message.contains("unknown record tag"))
        );
    }

    #[test]
    fn compiled_query_unknown_field_is_false() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("test").format("%u32:value"))
            .unwrap();

        let expr = test_parse("test[nonexistent] == 1").unwrap();
        let (tree, _leaves, diagnostics) = test_compile(&expr, &registry);
        assert!(matches!(tree, Predicate::Const(false)));
        assert!(
            diagnostics
                .iter()
                .any(|e| e.message.contains("unknown field"))
        );
    }

    #[test]
    fn compiled_query_constant_folding() {
        let (_fix, registry) = TestFixture::new();

        // unknown AND anything -> false
        let expr = test_parse("unknown == 1 and vxid == 1").unwrap();
        let (tree, _leaves, _) = test_compile(&expr, &registry);
        assert!(matches!(tree, Predicate::Const(false)));

        // anything OR unknown -> the anything part (xid)
        let expr = test_parse("vxid == 1 or unknown == 1").unwrap();
        let (tree, _leaves, _) = test_compile(&expr, &registry);
        assert!(matches!(tree, Predicate::Xid { .. }));

        // not (constant false) -> true
        let expr = test_parse("not unknown").unwrap();
        let (tree, _leaves, _) = test_compile(&expr, &registry);
        assert!(matches!(tree, Predicate::Const(true)));
    }

    // --- taglist/glob tests ---

    #[test]
    fn parse_taglist_single() {
        let expr = test_parse("weather").unwrap();
        if let Expression::MatchTag(m) = &expr {
            assert_eq!(m.patterns.len(), 1);
            assert!(matches!(&m.patterns[0], TagPattern::Exact { value: s, .. } if s == "weather"));
        } else {
            panic!("expected MatchTag");
        }
    }

    #[test]
    fn bare_wildcard_compiles_on_empty_schema() {
        // `*` alone and `*[@meta]` are schema-independent and match types
        // registered after compilation, so they must compile before any
        // type exists. The registry's own record type used to mask this
        // by being enumerated; it no longer is.
        let (_fix, registry) = TestFixture::new();
        assert!(registry.record_types().is_empty());
        let cq = compose_ok("*", &registry);
        assert!(matches!(cq.predicate, Predicate::Any { .. }));
        compose_ok("*[@delta] > 1", &registry);
        // Attaching anything schema-dependent needs types to expand to.
        for q in ["*:host", "*[status]", "*[status] > 200", "* == 1"] {
            let err = compose_err(q, &registry);
            assert!(
                err.render_plain().contains("unknown record tag"),
                "{q}: {}",
                err.render_plain()
            );
        }
    }

    #[test]
    fn parse_dotted_tag_names() {
        // A dotted record name is one tag; the dot never splits a taglist.
        let expr = test_parse("http.req.header").unwrap();
        let Expression::MatchTag(m) = &expr else {
            panic!("expected MatchTag");
        };
        assert_eq!(m.patterns.len(), 1);
        assert!(
            matches!(&m.patterns[0], TagPattern::Exact { value: s, .. } if s == "http.req.header")
        );

        // `http.*` is a prefix glob over the group, `*.error` a suffix
        // glob over the leaf, and a dotted name may take a field
        // selector and comparison like any other.
        let expr = test_parse("http.*,*.error").unwrap();
        let Expression::MatchTag(m) = &expr else {
            panic!("expected MatchTag");
        };
        assert_eq!(m.patterns.len(), 2);
        assert!(matches!(&m.patterns[0], TagPattern::Glob { value: s, .. } if s == "http.*"));
        assert!(matches!(&m.patterns[1], TagPattern::Glob { value: s, .. } if s == "*.error"));

        let expr = test_parse("http.resp[code] == 200").unwrap();
        let Expression::MatchTag(m) = &expr else {
            panic!("expected MatchTag");
        };
        assert!(matches!(&m.patterns[0], TagPattern::Exact { value: s, .. } if s == "http.resp"));
        assert!(m.field.is_some());
        assert!(m.expression.is_some());

        // The dot is an ordinary name character past the first
        // position, so digits and repeated dots are just part of the tag.
        for name in ["resp.2xx", "v1.2", "http..req", "trailing."] {
            let expr = test_parse(name).unwrap();
            let Expression::MatchTag(m) = &expr else {
                panic!("expected MatchTag for {name:?}");
            };
            assert!(
                matches!(&m.patterns[0], TagPattern::Exact { value: s, .. } if s == name),
                "{name:?}"
            );
        }
        // Only a leading dot is out, since that shape is the suffix glob.
        assert!(test_parse(".req").is_err());
    }

    #[test]
    fn parse_taglist_multiple() {
        let expr = test_parse("ReqHeader,RespHeader").unwrap();
        if let Expression::MatchTag(m) = &expr {
            assert_eq!(m.patterns.len(), 2);
            assert!(
                matches!(&m.patterns[0], TagPattern::Exact { value: s, .. } if s == "ReqHeader")
            );
            assert!(
                matches!(&m.patterns[1], TagPattern::Exact { value: s, .. } if s == "RespHeader")
            );
        } else {
            panic!("expected MatchTag");
        }
    }

    #[test]
    fn parse_taglist_prefix_glob() {
        let expr = test_parse("Beresp*").unwrap();
        if let Expression::MatchTag(m) = &expr {
            assert_eq!(m.patterns.len(), 1);
            assert!(matches!(&m.patterns[0], TagPattern::Glob { value: s, .. } if s == "Beresp*"));
        } else {
            panic!("expected MatchTag");
        }
    }

    #[test]
    fn parse_taglist_suffix_glob() {
        let expr = test_parse("*Error").unwrap();
        if let Expression::MatchTag(m) = &expr {
            assert_eq!(m.patterns.len(), 1);
            assert!(matches!(&m.patterns[0], TagPattern::Glob { value: s, .. } if s == "*Error"));
        } else {
            panic!("expected MatchTag");
        }
    }

    #[test]
    fn parse_taglist_general_glob() {
        // A star may sit anywhere, any number of times; runs collapse.
        for (src, want) in [
            ("http.*.header", "http.*.header"),
            ("*req*", "*req*"),
            ("a*b*c", "a*b*c"),
            ("Req**", "Req*"),
            ("**.error", "*.error"),
        ] {
            let expr = test_parse(src).unwrap();
            let Expression::MatchTag(m) = &expr else {
                panic!("expected MatchTag for {src:?}");
            };
            assert!(
                matches!(&m.patterns[0], TagPattern::Glob { value: s, .. } if s == want),
                "{src:?} parsed as {:?}",
                m.patterns[0]
            );
        }
        // Only stars is the wildcard, however many.
        let expr = test_parse("***").unwrap();
        let Expression::MatchTag(m) = &expr else {
            panic!("expected MatchTag");
        };
        assert!(matches!(&m.patterns[0], TagPattern::Wildcard { .. }));
    }

    #[test]
    fn parse_taglist_wildcard() {
        let expr = test_parse("*").unwrap();
        if let Expression::MatchTag(m) = &expr {
            assert_eq!(m.patterns.len(), 1);
            assert!(matches!(&m.patterns[0], TagPattern::Wildcard { .. }));
        } else {
            panic!("expected MatchTag");
        }
    }

    #[test]
    fn tag_pattern_matches() {
        assert!(
            TagPattern::Exact {
                value: "weather".into(),
                span: DUMMY_SPAN
            }
            .matches("weather")
        );
        assert!(
            TagPattern::Exact {
                value: "weather".into(),
                span: DUMMY_SPAN
            }
            .matches("Weather")
        );
        assert!(
            !TagPattern::Exact {
                value: "weather".into(),
                span: DUMMY_SPAN
            }
            .matches("sensor")
        );
        let glob = |value: &str| TagPattern::Glob {
            value: value.into(),
            span: DUMMY_SPAN,
        };
        // Leading and trailing stars, as before.
        assert!(glob("Beresp*").matches("BerespStatus"));
        assert!(glob("Beresp*").matches("BerespHeader"));
        assert!(!glob("Beresp*").matches("ReqStatus"));
        assert!(glob("*Error").matches("ReqError"));
        assert!(glob("*Error").matches("BerespError"));
        assert!(!glob("*Error").matches("ReqStatus"));
        // Stars anywhere: pieces must appear in order, ends anchored.
        assert!(glob("http.*.header").matches("http.req.header"));
        assert!(glob("http.*.header").matches("http.a.b.header"));
        assert!(!glob("http.*.header").matches("http.header"));
        assert!(!glob("http.*.header").matches("http.req.headers"));
        assert!(glob("*req*").matches("http.req.header"));
        assert!(glob("*req*").matches("req"));
        assert!(!glob("*req*").matches("http.resp"));
        assert!(glob("a*b*c").matches("abc"));
        assert!(glob("a*b*c").matches("a1b2c"));
        assert!(!glob("a*b*c").matches("acb"));
        // A piece is consumed once: `a*a` needs two a's.
        assert!(!glob("a*a").matches("a"));
        assert!(glob("a*a").matches("aa"));
        // Case-insensitive throughout.
        assert!(glob("HTTP.*.HEADER").matches("http.req.header"));
        assert!((TagPattern::Wildcard { span: DUMMY_SPAN }).matches("anything"));
    }

    #[test]
    fn compiled_glob_shares_one_name_leaf() {
        let (_fix, registry) = TestFixture::new();

        registry
            .register(RecordSpec::new("reqerror").format("%u32:code"))
            .unwrap();
        registry
            .register(RecordSpec::new("besperror").format("%u32:code"))
            .unwrap();
        registry
            .register(RecordSpec::new("reqstatus").format("%u32:status"))
            .unwrap();

        // A name-only glob is schema-independent: both matched types
        // share one leaf, dispatched under both record ids.
        let expr = test_parse("*error").unwrap();
        let (tree, leaves, _) = test_compile(&expr, &registry);
        assert_eq!(leaves.len(), 1, "expected 1 leaf, got {}", leaves.len());
        assert!(matches!(tree, Predicate::Leaf(0)));
        match &leaves[0].target {
            LeafTarget::Ids(ids) => assert_eq!(ids.len(), 2),
            other => panic!("expected Ids target, got {other:?}"),
        }
    }

    #[test]
    fn compiled_wildcard_no_expr_is_match_any() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("test").format("%u32:v"))
            .unwrap();

        let expr = test_parse("*").unwrap();
        let (tree, _leaves, _) = test_compile(&expr, &registry);
        assert!(matches!(tree, Predicate::Any { .. }));
    }

    #[test]
    fn eval_glob_matches_multiple_types() {
        let (mut fix, registry) = TestFixture::new();

        crate::rusty_vessel_record!(ReqErr {
            name: "reqerror",
            fields: { code: u32 }
        });
        crate::rusty_vessel_record!(BespErr {
            name: "besperror",
            fields: { code: u32 }
        });

        let req = ReqErr::register(&registry).unwrap();
        let besp = BespErr::register(&registry).unwrap();

        req.write(&mut fix.channel, 404u32).unwrap();
        besp.write(&mut fix.channel, 503u32).unwrap();

        let cq = compose_ok("*error[code] >= 500", &registry);
        // Walking the chain finds the besp record (503 >= 500) -> match.
        let head = fix.channel.head();
        let records = collect_records(&head);
        assert!(cq.evaluate(records, TxnCtx::new(fix.xid, 0)));
    }

    // --- compile error tests

    #[test]
    fn compile_error_no_field_auto_selects_single() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("status").format("%u32:code"))
            .unwrap();
        // Single field - auto-select succeeds.
        let cq = compose_ok("status == 404", &registry);
        assert_eq!(cq.leaves.len(), 1);
    }

    #[test]
    fn compile_error_ambiguous_field() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("info").format("%u32:a %u32:b"))
            .unwrap();
        let err = compose_err("info == 1", &registry);
        assert!(err.render_plain().contains("ambiguous field"));
    }

    #[test]
    fn compile_error_no_fields() {
        let (_fix, registry) = TestFixture::new();
        registry.register(RecordSpec::new("opaque")).unwrap();
        let err = compose_err("opaque == 1", &registry);
        assert!(err.render_plain().contains("no fields"));
    }

    #[test]
    fn compile_error_numeric_field_selector() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("rec").format("%u32:a"))
            .unwrap();
        // Numeric selectors are rejected on non-text records; the help points
        // at the named field.
        let err = compose_err("rec[1] == 1", &registry).render_plain();
        assert!(err.contains("numeric field selector"));
        assert!(err.contains("`[a]`"));
    }

    #[test]
    fn compile_field_by_name() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Rec {
            name: "rec",
            fields: { a: u32, b: u32 }
        });
        let r = Rec::register(&registry).unwrap();
        r.write(&mut fix.channel, 10u32, 20u32).unwrap();
        let cq = compose_ok("rec[a] == 10", &registry);
        let head = fix.channel.head();
        let records = collect_records(&head);
        assert!(cq.evaluate(records, TxnCtx::new(fix.xid, 0)));
    }

    #[test]
    fn compile_error_unknown_field_name() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("rec").format("%u32:a"))
            .unwrap();
        let err = compose_err("rec[nonsuch] == 1", &registry);
        assert!(err.render_plain().contains("unknown field"));
    }

    #[test]
    fn compile_error_unknown_tag_is_soft() {
        let (_fix, registry) = TestFixture::new();
        // No record types registered.
        let err = compose_err("missing == 1", &registry);
        assert!(err.render_plain().contains("unknown record tag"));
    }

    #[test]
    fn unknown_tag_suggests_nearest_record() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("reqheader").format("%u32:a"))
            .unwrap();
        let err = compose_err("reqheder == 1", &registry);
        assert!(
            err.render_plain().contains("did you mean `reqheader`?"),
            "expected a suggestion, got:\n{}",
            err.render_plain()
        );
    }

    #[test]
    fn unknown_tag_does_not_suggest_unlisted_record() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("debugonly").format("%u32:a").unlisted())
            .unwrap();
        // `debugonl` is one edit from `debugonly`, so it would be suggested
        // were the record listed. Being unlisted, the author gets the generic
        // help instead.
        let err = compose_err("debugonl == 1", &registry);
        let rendered = err.render_plain();
        assert!(
            !rendered.contains("did you mean"),
            "unlisted record was offered as a suggestion:\n{rendered}"
        );
        assert!(rendered.contains("check the registered record types"));
    }

    #[test]
    fn unlisted_record_still_compiles_when_named() {
        // Filtering suggestions must not filter matching: an unlisted record
        // named exactly compiles like any other.
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("debugonly").format("%u32:a").unlisted())
            .unwrap();
        let _ = compose_ok("debugonly[a] == 1", &registry);
    }

    #[test]
    fn exact_name_matches_unlisted_record() {
        // The escape hatch has to actually select the record, not merely
        // compile.
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(DebugOnly {
            name: "debugonly",
            flags: [unlisted],
            fields: { code: u32, }
        });
        let d = DebugOnly::register(&registry).unwrap();
        d.write(&mut fix.channel, 7u32).unwrap();
        let cq = compose_ok("debugonly[code] == 7", &registry);
        let head = fix.channel.head();
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
    }

    #[test]
    fn glob_excludes_unlisted_record() {
        // The motivating case. `bereqa`/`bereqb` share `url`, which is what
        // lets `bereq*[url]` compile; an unlisted `bereqdebug` without that
        // field would otherwise fail the query with a diagnostic naming a
        // record the author cannot see or act on.
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("bereqa").format("%s:url"))
            .unwrap();
        registry
            .register(RecordSpec::new("bereqb").format("%s:url"))
            .unwrap();
        registry
            .register(RecordSpec::new("bereqdebug").format("%u32:code").unlisted())
            .unwrap();
        let _ = compose_ok("bereq*[url] eq \"x\"", &registry);
    }

    #[test]
    fn bare_wildcard_includes_unlisted_record() {
        // A bare `*` is not a selection of types but a predicate true of
        // any record, as an empty query is, so an unlisted record
        // satisfies it.
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(HiddenRec {
            name: "hiddenrec",
            flags: [unlisted],
            fields: { code: u32, }
        });
        let h = HiddenRec::register(&registry).unwrap();
        h.write(&mut fix.channel, 7u32).unwrap();
        let cq = compose_ok("*", &registry);
        let head = fix.channel.head();
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
    }

    #[test]
    fn wildcard_expansion_excludes_unlisted_record() {
        // Once `*` carries a selector or comparison it expands like any
        // glob, from the listed types only; the bare and meta-field
        // forms stay true of any record.
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Seen {
            name: "seen",
            fields: { status: u32, }
        });
        crate::rusty_vessel_record!(Hidden {
            name: "hidden",
            flags: [unlisted],
            fields: { status: u32, }
        });
        let seen = Seen::register(&registry).unwrap();
        let hidden = Hidden::register(&registry).unwrap();
        hidden.write(&mut fix.channel, 7u32).unwrap();
        seen.write(&mut fix.channel, 7u32).unwrap();

        let cq = compose_ok("*[status] == 7", &registry);
        assert_eq!(cq.leaves.len(), 1);
        assert_eq!(
            eval_per_record(&fix, &registry, "*[status] == 7"),
            [false, true]
        );
        assert_eq!(eval_per_record(&fix, &registry, "*[status]"), [false, true]);
        assert_eq!(eval_per_record(&fix, &registry, "*"), [true, true]);
        assert_eq!(
            eval_per_record(&fix, &registry, "*[@time] > 1000000000"),
            [true, true]
        );
    }

    #[test]
    fn wildcard_expansion_over_only_unlisted_names_them() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("debugonly").format("%u32:a").unlisted())
            .unwrap();
        let rendered = compose_err("*[a] == 1", &registry).render_plain();
        assert!(
            rendered.contains("no listed record matched"),
            "got:\n{rendered}"
        );
        assert!(rendered.contains("`debugonly`"), "got:\n{rendered}");
        // The bare form is unaffected by what the registry holds.
        compose_ok("*", &registry);
    }

    #[test]
    fn glob_matching_only_unlisted_names_them() {
        // Reporting no match would be false, so the help names what matched
        // and how to reach it.
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("debugonly").format("%u32:a").unlisted())
            .unwrap();
        let rendered = compose_err("debug* == 1", &registry).render_plain();
        assert!(
            rendered.contains("no listed record matched"),
            "got:\n{rendered}"
        );
        assert!(rendered.contains("`debugonly`"), "got:\n{rendered}");
    }

    #[test]
    fn suffix_glob_matching_only_unlisted_names_them() {
        // Suffix patterns take the same arm as prefix ones.
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("debugonly").format("%u32:a").unlisted())
            .unwrap();
        let rendered = compose_err("*only == 1", &registry).render_plain();
        assert!(
            rendered.contains("no listed record matched"),
            "got:\n{rendered}"
        );
        assert!(rendered.contains("`debugonly`"), "got:\n{rendered}");
    }

    #[test]
    fn unknown_tag_unrelated_token_gets_no_suggestion() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("reqheader").format("%u32:a"))
            .unwrap();
        let rendered = compose_err("zzzzzzzz == 1", &registry).render_plain();
        assert!(
            !rendered.contains("did you mean"),
            "unrelated token drew a suggestion:\n{rendered}"
        );
    }

    #[test]
    fn unknown_glob_gets_no_suggestion() {
        // A glob that selected an empty set is not a misspelling of one name.
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("reqheader").format("%u32:a"))
            .unwrap();
        let rendered = compose_err("reqheder* == 1", &registry).render_plain();
        assert!(
            !rendered.contains("did you mean"),
            "glob drew a suggestion:\n{rendered}"
        );
    }

    #[test]
    fn unknown_tag_lists_a_suggestion_per_exact_pattern() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("alpha").format("%u32:a"))
            .unwrap();
        registry
            .register(RecordSpec::new("bravo").format("%u32:a"))
            .unwrap();
        let rendered = compose_err("alpna,bravi == 1", &registry).render_plain();
        assert!(rendered.contains("did you mean:"), "got:\n{rendered}");
        assert!(rendered.contains("`alpha`"), "got:\n{rendered}");
        assert!(rendered.contains("`bravo`"), "got:\n{rendered}");
    }

    #[test]
    fn glob_skips_types_the_match_does_not_fit() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("aaagood").format("%u32:value"))
            .unwrap();
        registry.register(RecordSpec::new("aaabad")).unwrap(); // no fields
        // The glob expands to both records; the no-fields one cannot take
        // the comparison and drops out, leaving one leaf for the other.
        let cq = compose_ok("aaa* == 1", &registry);
        assert_eq!(cq.leaves.len(), 1);
        // Named exactly, the same record is held to the comparison.
        let err = compose_err("aaabad == 1", &registry);
        assert!(err.render_plain().contains("no fields"));
        // Named exactly alongside the glob, likewise: the claim wins.
        let err = compose_err("aaabad,aaa* == 1", &registry);
        assert!(err.render_plain().contains("no fields"));
    }

    #[test]
    fn glob_with_no_surviving_type_is_an_error() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("http.req").format("%u16:status"))
            .unwrap();
        registry
            .register(RecordSpec::new("http.resp").format("%u16:status"))
            .unwrap();
        // Misspelled everywhere: the reasons name the field.
        let text = compose_err("http.*[staus] > 200", &registry).render_plain();
        assert!(
            text.contains("no matched record type accepts this match"),
            "{text}"
        );
        assert!(
            text.contains("`http.req`: record `http.req` has no field `staus`"),
            "{text}"
        );
        assert!(text.contains("`http.resp`:"), "{text}");
        // Wrong operator for a uniform group: `eq` is rejected on integers.
        let text = compose_err("http.*[status] eq 200", &registry).render_plain();
        assert!(
            text.contains("no matched record type accepts this match"),
            "{text}"
        );
        assert!(text.contains("`http.req`:"), "{text}");
    }

    #[test]
    fn eval_glob_over_mixed_field_types() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(HttpReq {
            name: "http.req",
            fields: { status: u16, }
        });
        crate::rusty_vessel_record!(HttpLegacy {
            name: "http.legacy",
            fields: { status: str, }
        });
        crate::rusty_vessel_record!(HttpNote {
            name: "http.note",
            fields: { text: u32, }
        });
        let req = HttpReq::register(&registry).unwrap();
        let legacy = HttpLegacy::register(&registry).unwrap();
        let note = HttpNote::register(&registry).unwrap();
        req.write(&mut fix.channel, 404u16).unwrap();
        req.write(&mut fix.channel, 200u16).unwrap();
        legacy.write(&mut fix.channel, b"404").unwrap();
        note.write(&mut fix.channel, 7u32).unwrap();

        // The string-typed and the field-less types drop out; the numeric
        // one is compared.
        assert_eq!(
            eval_per_record(&fix, &registry, "http.*[status] > 300"),
            [true, false, false, false]
        );
        // A skipped type is a non-match, so `not` is true for it.
        assert_eq!(
            eval_per_record(&fix, &registry, "not http.*[status] > 300"),
            [false, true, true, true]
        );
        // `eq` fits the string type only; the numeric one drops out.
        assert_eq!(
            eval_per_record(&fix, &registry, "http.*[status] eq 404"),
            [false, false, true, false]
        );
        // Regex compares rendered values, so it fits both typed fields.
        assert_eq!(
            eval_per_record(&fix, &registry, "http.*[status] ~ '^4'"),
            [true, false, true, false]
        );
        // A presence test skips types without the field.
        assert_eq!(
            eval_per_record(&fix, &registry, "http.*[status]"),
            [true, true, true, false]
        );
    }

    #[test]
    fn glob_reports_skipped_types() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("http.req").format("%u16:status"))
            .unwrap();
        registry
            .register(RecordSpec::new("http.legacy").format("%s:status"))
            .unwrap();
        registry
            .register(RecordSpec::new("http.note").format("%u32:text"))
            .unwrap();
        let query = "bereq or http.*[status] > 300";
        registry.register(RecordSpec::new("bereq")).unwrap();
        let cq = compose_ok(query, &registry);
        let skipped = cq.skipped();
        assert_eq!(skipped.len(), 2, "{skipped:?}");
        // Expansion order, each keyed by its first reason, all pointing
        // at the pattern that matched them.
        assert_eq!(skipped[0].name, "http.legacy");
        assert_eq!(skipped[0].kind, SkipKind::Unfit);
        assert!(skipped[0].detail.contains("str"), "{}", skipped[0].detail);
        assert_eq!(skipped[1].name, "http.note");
        assert_eq!(skipped[1].kind, SkipKind::Absent);
        assert!(
            skipped[1].detail.contains("no field `status`"),
            "{}",
            skipped[1].detail
        );
        for s in skipped {
            assert_eq!(&query[s.pattern.start..s.pattern.end], "http.*");
        }
        // The plan lists them after the predicate.
        let plan = cq.display(&registry).to_string();
        assert!(plan.contains("skipped `http.legacy` (unfit)"), "{plan}");
        assert!(plan.contains("skipped `http.note` (absent)"), "{plan}");
        // Exact names and bare globs that fit everything report nothing.
        assert!(
            compose_ok("http.req[status] > 300", &registry)
                .skipped()
                .is_empty()
        );
        assert!(compose_ok("http.*", &registry).skipped().is_empty());
    }

    #[test]
    fn strict_globs_hold_every_selected_type_to_the_match() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("http.req").format("%u16:status"))
            .unwrap();
        registry
            .register(RecordSpec::new("http.legacy").format("%s:status"))
            .unwrap();
        let strict = CompileOptions {
            strict_globs: true,
            ..Default::default()
        };
        // Unfit and absent alike are errors, as for a named type.
        let err = super::super::compile_with("http.*[status] > 300", &registry, strict)
            .unwrap_err()
            .render_plain();
        assert!(
            err.contains("incompatible operator on `http.legacy.status`"),
            "{err}"
        );
        let err = super::super::compile_with("http.*[url]", &registry, strict)
            .unwrap_err()
            .render_plain();
        assert!(
            err.contains("record `http.req` has no field `url`"),
            "{err}"
        );
        // Without the option the same query compiles and skips.
        let cq = compose_ok("http.*[status] > 300", &registry);
        assert_eq!(cq.skipped().len(), 1);
        // A glob that fits every type is unaffected either way.
        let cq = super::super::compile_with("http.*[status]", &registry, strict).unwrap();
        assert!(cq.skipped().is_empty());
    }

    #[test]
    fn glob_keeps_query_level_errors() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("aaaone").format("%u32:value"))
            .unwrap();
        registry
            .register(RecordSpec::new("aaatwo").format("%u32:a %u32:b"))
            .unwrap();
        // Ambiguous automatic selection is not a type that "does not
        // fit"; it needs a selector, glob or not.
        let text = compose_err("aaa* == 1", &registry).render_plain();
        assert!(text.contains("ambiguous"), "{text}");
        // An invalid regex is wrong for every type.
        let text = compose_err("aaa*[value] ~ '('", &registry).render_plain();
        assert!(text.contains("bad regex"), "{text}");
    }

    #[test]
    fn compile_error_too_many_leaves() {
        let (_fix, registry) = TestFixture::new();
        for i in 0..(MAX_LEAVES_PER_QUERY + 1) {
            registry
                .register(RecordSpec::new(&format!("rec{i:03}")).format("%u32:value"))
                .unwrap();
        }
        let err = compose_err("rec* == 1", &registry);
        // Reported once, not once per refused leaf, and it says how far
        // over the pattern went.
        assert_eq!(err.diagnostics.len(), 1, "{}", err.render_plain());
        let rendered = err.render_plain();
        assert!(rendered.contains("leaf cap exceeded"), "{rendered}");
        assert!(
            rendered.contains(&format!(
                "expands to {} record types",
                MAX_LEAVES_PER_QUERY + 1
            )),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!("may hold {MAX_LEAVES_PER_QUERY} leaves")),
            "{rendered}"
        );
    }

    #[test]
    fn leaf_cap_error_points_at_the_pattern() {
        let (_fix, registry) = TestFixture::new();
        for i in 0..(MAX_LEAVES_PER_QUERY + 6) {
            registry
                .register(RecordSpec::new(&format!("rec{i:03}")).format("%u32:value"))
                .unwrap();
        }
        // The first match takes one leaf; the glob is what does not fit,
        // and the marker sits under it, not at the start of the query.
        let query = "rec000 == 1 or rec*[value] == 1";
        let err = compose_err(query, &registry);
        assert_eq!(err.diagnostics.len(), 1, "{}", err.render_plain());
        let span = err.diagnostics[0].primaries[0].span;
        assert_eq!(&query[span.start..span.end], "rec*");
        let rendered = err.render_plain();
        assert!(
            rendered.contains(&format!(
                "expands to {} record types",
                MAX_LEAVES_PER_QUERY + 6
            )),
            "{rendered}"
        );
    }

    #[test]
    fn compile_at_leaf_cap_succeeds() {
        let (_fix, registry) = TestFixture::new();
        for i in 0..MAX_LEAVES_PER_QUERY {
            registry
                .register(RecordSpec::new(&format!("rec{i:03}")).format("%u32:value"))
                .unwrap();
        }
        // Glob expands to exactly MAX_LEAVES_PER_QUERY leaves: at the cap,
        // not over it. Compilation must succeed.
        let _ = compose_ok("rec* == 1", &registry);
    }

    // --- shared-dispatch / catch-all plan tests ---

    #[test]
    fn name_only_glob_cap_free_on_large_registry() {
        let (mut fix, registry) = TestFixture::new();
        let mut last = None;
        for i in 0..(3 * MAX_LEAVES_PER_QUERY + 8) {
            last = Some(
                registry
                    .register(RecordSpec::new(&format!("rec{i:03}")).format("%u32:value"))
                    .unwrap(),
            );
        }
        // A name-only glob is schema-independent: one shared leaf no
        // matter how far the registry outgrows the leaf cap.
        let cq = compose_ok("rec*", &registry);
        assert_eq!(cq.leaves.len(), 1);

        // A record of any matched type satisfies the shared leaf.
        let meta = last.unwrap();
        fix.channel
            .write(meta.schema.id, &1u32.to_ne_bytes())
            .unwrap();
        let head = fix.channel.head();
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
        // Negation still resolves per the usual finish() collapse.
        let none = compose_ok("not rec*", &registry);
        assert!(!none.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
    }

    #[test]
    fn name_only_taglist_shares_one_leaf() {
        let (mut fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("foo").format("%u8:a"))
            .unwrap();
        let bar = registry
            .register(RecordSpec::new("bar").format("%u8:b"))
            .unwrap();

        let cq = compose_ok("foo,bar", &registry);
        assert_eq!(cq.leaves.len(), 1);

        // A record of either listed type satisfies the shared leaf.
        fix.channel.write(bar.schema.id, &[1u8]).unwrap();
        let head = fix.channel.head();
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
    }

    #[test]
    fn catch_all_leaf_steps_on_every_record() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("anything").format("%u8:v"))
            .unwrap();
        fix.channel.write(m.schema.id, &[1u8]).unwrap();
        let head = fix.channel.head();

        // No source syntax targets `All` yet; build the plan by hand to
        // pin the dispatch-union machinery in `step`.
        let build = |comparison| CompiledQuery {
            sources: vec![],
            leaves: vec![Leaf {
                target: LeafTarget::All,
                level: None,
                comparison,
                once: false,
            }],
            dispatch: vec![],
            catch_all: 0b1,
            predicate: Predicate::Leaf(0),
            skipped: vec![],
        };

        // The record's id has no dispatch entry, yet the catch-all leaf
        // is stepped and satisfied.
        let hit = build(None);
        assert!(hit.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));

        // A stepped-but-unsatisfied catch-all leaf collapses at finish.
        let miss = build(Some(CompiledComparison::Const(false)));
        assert!(!miss.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
    }

    // --- meta-field tests ---

    /// Fixture with one `probe` record written; returns the compiled-side
    /// context plus the record's wall-clock timestamp.
    fn meta_fixture() -> (TestFixture, RecordTypeRegistry) {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("probe").format("%u8:v"))
            .unwrap();
        fix.channel.write(m.schema.id, &[1u8]).unwrap();
        (fix, registry)
    }

    #[test]
    fn iso8601_operand_parsing() {
        assert_eq!(parse_iso8601_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601_millis("1970-01-01T00:00:00.123Z"), Some(123));
        // Explicit offset.
        assert_eq!(parse_iso8601_millis("1970-01-01T02:00:00+02:00"), Some(0));
        // Naive stamps read as UTC.
        assert_eq!(parse_iso8601_millis("1970-01-01T00:00:00.123"), Some(123));
        // Sub-millisecond digits truncate to storage resolution.
        assert_eq!(
            parse_iso8601_millis("1970-01-01T00:00:00.123999Z"),
            Some(123)
        );
        assert_eq!(parse_iso8601_millis("not-a-date"), None);
        assert_eq!(parse_iso8601_millis("1970-01-01"), None);
    }

    #[test]
    fn meta_delta_compares_against_anchor() {
        let (fix, registry) = meta_fixture();
        let head = fix.channel.head();
        let records = collect_records(&head);
        // Anchor 5s before the record: its delta is exactly 5s.
        let anchor = records[0].timestamp - std::time::Duration::from_secs(5);
        let txn = TxnCtx::new(fix.xid, 0).anchor(anchor);

        let hit = compose_ok("probe[@delta] > 2.0", &registry);
        assert!(hit.evaluate(collect_records(&head), txn));
        let exact = compose_ok("probe[@delta] == 5", &registry);
        assert!(exact.evaluate(collect_records(&head), txn));
        let miss = compose_ok("probe[@delta] > 10", &registry);
        assert!(!miss.evaluate(collect_records(&head), txn));
        let inv = compose_ok("not probe[@delta] > 10", &registry);
        assert!(inv.evaluate(collect_records(&head), txn));
    }

    #[test]
    fn meta_delta_unsatisfiable_without_anchor() {
        let (fix, registry) = meta_fixture();
        let head = fix.channel.head();
        let txn = TxnCtx::new(fix.xid, 0);

        let cq = compose_ok("probe[@delta] >= 0", &registry);
        assert!(!cq.evaluate(collect_records(&head), txn));
        // Negation still applies over the unsatisfiable comparison.
        let inv = compose_ok("not probe[@delta] >= 0", &registry);
        assert!(inv.evaluate(collect_records(&head), txn));
    }

    #[test]
    fn meta_time_epoch_and_iso_operands() {
        let (fix, registry) = meta_fixture();
        let head = fix.channel.head();
        let records = collect_records(&head);
        let ts = records[0].timestamp;
        let ts_secs = ts.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        let txn = TxnCtx::new(fix.xid, 0);

        // Epoch-seconds operands bracket the record's timestamp.
        let after = compose_ok(&format!("probe[@time] > {}", ts_secs - 10), &registry);
        assert!(after.evaluate(collect_records(&head), txn));
        let before = compose_ok(&format!("probe[@time] > {}", ts_secs + 10), &registry);
        assert!(!before.evaluate(collect_records(&head), txn));

        // The renderer's ISO form round-trips to an exact match.
        let iso = format!("{}", crate::render::time::Absolute(ts));
        let exact = compose_ok(&format!("probe[@time] == \"{iso}\""), &registry);
        assert!(exact.evaluate(collect_records(&head), txn));

        // `[@time]` needs no anchor: matches_record with bare context.
        let cq = compose_ok(&format!("probe[@time] >= \"{iso}\""), &registry);
        assert!(cq.matches_record(&records[0], txn));

        // The ISO form is also a valid unquoted operand.
        let bare = compose_ok(&format!("probe[@time] == {iso}"), &registry);
        assert!(bare.evaluate(collect_records(&head), txn));
    }

    #[test]
    fn meta_wildcard_compiles_to_catch_all() {
        let (fix, registry) = meta_fixture();
        let cq = compose_ok("*[@delta] > 2.0", &registry);
        assert_eq!(cq.leaves.len(), 1);
        assert_eq!(cq.catch_all, 0b1);
        assert!(cq.dispatch.is_empty());
        assert!(matches!(cq.leaves[0].target, LeafTarget::All));

        // Behavioral: any record 5s past the anchor satisfies it.
        let head = fix.channel.head();
        let records = collect_records(&head);
        let anchor = records[0].timestamp - std::time::Duration::from_secs(5);
        assert!(cq.evaluate(
            collect_records(&head),
            TxnCtx::new(fix.xid, 0).anchor(anchor)
        ));
    }

    #[test]
    fn meta_wildcard_matches_types_registered_after_compile() {
        let (mut fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("early").format("%u8:v"))
            .unwrap();
        let cq = compose_ok("*[@delta] >= 0", &registry);

        // A type the compiled query has never seen still dispatches
        // through the catch-all bitset.
        let late = registry
            .register(RecordSpec::new("late").format("%u8:v"))
            .unwrap();
        fix.channel.write(late.schema.id, &[1u8]).unwrap();
        let head = fix.channel.head();
        let records = collect_records(&head);
        let anchor = records[0].timestamp;
        assert!(cq.evaluate(
            collect_records(&head),
            TxnCtx::new(fix.xid, 0).anchor(anchor)
        ));
    }

    #[test]
    fn meta_glob_shares_one_leaf_cap_free() {
        let (_fix, registry) = TestFixture::new();
        for i in 0..(2 * MAX_LEAVES_PER_QUERY) {
            registry
                .register(RecordSpec::new(&format!("rec{i:03}")).format("%u32:value"))
                .unwrap();
        }
        let cq = compose_ok("rec*[@delta] > 1.5", &registry);
        assert_eq!(cq.leaves.len(), 1);
        assert_eq!(cq.catch_all, 0);
        match &cq.leaves[0].target {
            LeafTarget::Ids(ids) => assert_eq!(ids.len(), 2 * MAX_LEAVES_PER_QUERY),
            other => panic!("expected Ids target, got {other:?}"),
        }
    }

    #[test]
    fn meta_exact_tag_keeps_once() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("end").format("%u8:v").once())
            .unwrap();
        let cq = compose_ok("end[@delta] >= 2.0", &registry);
        assert_eq!(cq.leaves.len(), 1);
        assert!(cq.leaves[0].once);
    }

    #[test]
    fn meta_level_filter_applies() {
        let (fix, registry) = meta_fixture();
        let head = fix.channel.head();
        let records = collect_records(&head);
        let anchor = records[0].timestamp - std::time::Duration::from_secs(5);

        let cq = compose_ok("{2}*[@delta] > 1", &registry);
        assert!(!cq.evaluate(
            collect_records(&head),
            TxnCtx::new(fix.xid, 0).anchor(anchor)
        ));
        assert!(cq.evaluate(
            collect_records(&head),
            TxnCtx::new(fix.xid, 2).anchor(anchor)
        ));
    }

    #[test]
    fn meta_compile_errors() {
        let (_fix, registry) = meta_fixture();

        let err = compose_err("probe[@bogus] > 1", &registry);
        let rendered = err.render_plain();
        assert!(rendered.contains("unknown meta-field"));
        // The help is built from `MetaField::ALL`, so a selector added there is
        // offered here without this diagnostic being touched.
        for f in MetaField::ALL {
            assert!(
                rendered.contains(&format!("[@{}]", f.name())),
                "help omits `[@{}]`: {rendered}",
                f.name()
            );
            assert!(
                rendered.contains(f.summary()),
                "help omits {:?}: {rendered}",
                f.summary()
            );
        }

        let err = compose_err("probe[@time]", &registry);
        assert!(err.render_plain().contains("require a comparison"));

        let err = compose_err("probe:pfx[@time] > 0", &registry);
        assert!(
            err.render_plain()
                .contains("prefix does not combine with meta-field")
        );

        let err = compose_err("probe[@time] ~ 'x'", &registry);
        assert!(
            err.render_plain()
                .contains("operator does not apply to meta-field")
        );
        let err = compose_err("probe[@delta] eq 1", &registry);
        assert!(
            err.render_plain()
                .contains("operator does not apply to meta-field")
        );

        let err = compose_err("probe[@delta] > abc", &registry);
        assert!(err.render_plain().contains("expected seconds"));

        let err = compose_err("probe[@time] > 'not-a-date'", &registry);
        let rendered = err.render_plain();
        assert!(rendered.contains("expected an ISO-8601"));
        assert!(rendered.contains("read as UTC"));
    }

    #[test]
    fn display_meta_comparisons() {
        let (_fix, registry) = meta_fixture();

        let cq = compose_ok("*[@delta] > 2.5", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.contains("any record"));
        assert!(output.contains("[@delta] > 2.500 (delta)"));

        let cq = compose_ok("probe[@time] >= \"1970-01-01T00:00:00.123Z\"", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.contains("probe (id="));
        assert!(output.contains("[@time] >= 1970-01-01T00:00:00.123Z (time)"));
    }

    // --- %ts field comparisons ---

    fn ts_fixture() -> (TestFixture, RecordTypeRegistry) {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("cp").format("%ts:when"))
            .unwrap();
        // 2023-11-14T22:13:20.789123Z
        fix.channel
            .write(m.schema.id, &1_700_000_000_789_123i64.to_le_bytes())
            .unwrap();
        (fix, registry)
    }

    #[test]
    fn ts_field_string_ops_rejected() {
        let (_fix, registry) = ts_fixture();
        let err = compose_err("cp[when] eq 'x'", &registry);
        assert!(err.render_plain().contains("does not apply to"));
    }

    #[test]
    fn ts_field_compares_iso_operand() {
        let (fix, registry) = ts_fixture();
        let head = fix.channel.head();
        let cq = compose_ok("cp[when] >= \"2023-11-14T22:13:20.789123Z\"", &registry);
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
        let cq = compose_ok("cp[when] > \"2023-11-14T22:13:20.789123Z\"", &registry);
        assert!(!cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
        let cq = compose_ok("cp[when] < \"2024-01-01T00:00:00Z\"", &registry);
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
        // Naive stamps read as UTC.
        let cq = compose_ok("cp[when] < \"2024-01-01T00:00:00\"", &registry);
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
    }

    #[test]
    fn ts_field_compares_epoch_operands() {
        let (fix, registry) = ts_fixture();
        let head = fix.channel.head();
        let cq = compose_ok("cp[when] < 1700000001", &registry);
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
        // Float seconds recover the exact micros: the f64 representation
        // error is well under half a microsecond at current epochs.
        let cq = compose_ok("cp[when] == 1700000000.789123", &registry);
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
        let cq = compose_ok("cp[when] != 1700000000.789123", &registry);
        assert!(!cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
    }

    #[test]
    fn ts_field_optional_absent_unsatisfied() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("cp2").format("%ts?:when"))
            .unwrap();
        // ts slot zeroed, presence bit clear: absent.
        fix.channel.write(m.schema.id, &[0u8; 9]).unwrap();
        let head = fix.channel.head();
        let cq = compose_ok("cp2[when] >= \"1970-01-01T00:00:00Z\"", &registry);
        assert!(!cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
    }

    #[test]
    fn ts_field_bad_operand_diagnostic() {
        let (_fix, registry) = ts_fixture();
        let err = compose_err("cp[when] > 'not-a-date'", &registry);
        let rendered = err.render_plain();
        assert!(rendered.contains("expected an ISO-8601"));
        assert!(rendered.contains("read as UTC"));
    }

    #[test]
    fn display_ts_comparison() {
        let (_fix, registry) = ts_fixture();
        let cq = compose_ok("cp[when] >= \"2023-11-14T22:13:20.789123Z\"", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(
            output.contains(">= 2023-11-14T22:13:20.789123Z  (ts)"),
            "got: {output}"
        );
    }

    #[test]
    fn iso8601_micros_parsing() {
        assert_eq!(parse_iso8601_micros("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601_micros("1970-01-01T00:00:00.000001Z"), Some(1));
        // Sub-micro digits truncate to storage resolution.
        assert_eq!(
            parse_iso8601_micros("1970-01-01T00:00:00.0000019Z"),
            Some(1)
        );
        // Explicit offsets normalize to UTC.
        assert_eq!(parse_iso8601_micros("1970-01-01T02:00:00+02:00"), Some(0));
    }

    #[test]
    fn ts_field_regex_matches_iso_rendering() {
        let (fix, registry) = ts_fixture();
        let head = fix.channel.head();
        let cq = compose_ok("cp[when] ~ '2023-11-14T'", &registry);
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
        let cq = compose_ok("cp[when] ~ '2024-'", &registry);
        assert!(!cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
    }

    #[test]
    fn ts_field_presence_test_compiles() {
        let (fix, registry) = ts_fixture();
        let head = fix.channel.head();
        let cq = compose_ok("cp[when]", &registry);
        assert!(cq.evaluate(collect_records(&head), TxnCtx::new(fix.xid, 0)));
    }

    // --- once-flag short-circuit ---

    #[test]
    fn once_leaf_flips_false_on_unsatisfied() {
        let (mut fix, registry) = TestFixture::new();
        let start_meta = registry
            .register(RecordSpec::new("start").format("%u8:kind").once())
            .unwrap();
        // Write a "kind=1" start record directly through the channel.
        fix.channel.write(start_meta.schema.id, &[1u8]).unwrap();

        // Query expects kind == 99, so the leaf goes False under `once`.
        let cq = compose_ok("start[kind] == 99", &registry);
        let head = fix.channel.head();
        let records = collect_records(&head);
        assert!(!cq.evaluate(records, TxnCtx::new(fix.xid, 0)));
        // Confirm the leaf carries `once: true`.
        assert_eq!(cq.leaves.len(), 1);
        assert!(cq.leaves[0].once);
    }

    #[test]
    fn once_does_not_apply_to_non_once_leaves() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("plain").format("%u8:v"))
            .unwrap();
        fix.channel.write(m.schema.id, &[1u8]).unwrap();

        let cq = compose_ok("plain[v] == 99", &registry);
        let head = fix.channel.head();
        let records = collect_records(&head);
        assert!(!cq.evaluate(records, TxnCtx::new(fix.xid, 0)));
        // Without `once`, the leaf stays Undecided on unsatisfied - no False
        // absorption. Field is still false at end-of-walk.
        assert!(!cq.leaves[0].once);
    }

    #[test]
    fn step_decides_on_the_record_that_decides_it() {
        let (mut fix, registry) = TestFixture::new();
        let start = registry
            .register(RecordSpec::new("start").format("%u8:kind").once())
            .unwrap();
        let val = registry
            .register(RecordSpec::new("val").format("%u8:v"))
            .unwrap();
        fix.channel.write(start.schema.id, &[1u8]).unwrap();
        for v in [1u8, 9, 2] {
            fix.channel.write(val.schema.id, &[v]).unwrap();
        }
        let head = fix.channel.head();
        let records = collect_records(&head);
        let txn = TxnCtx::new(Xid::new(100), 0);
        // The outcomes up to and including the first `Decided`.
        let steps = |query: &str| {
            let cq = compose_ok(query, &registry);
            let mut ctx = EvalCtx::new();
            cq.begin(&mut ctx);
            let mut outcomes = Vec::new();
            for r in &records {
                let outcome = cq.step(&mut ctx, r, txn);
                outcomes.push(outcome);
                if outcome != StepOutcome::Continue {
                    break;
                }
            }
            outcomes
        };
        use StepOutcome::{Continue, Decided};

        assert_eq!(
            steps("val[v] > 5 and start[kind] == 1"),
            [Continue, Continue, Decided(true)]
        );
        assert_eq!(
            steps("start[kind] == 1 and not val[v] == 9"),
            [Continue, Continue, Decided(false)]
        );
        assert_eq!(steps("val[v] > 5 and start[kind] == 2"), [Decided(false)]);
        assert_eq!(steps("val[v] > 50"), [Continue; 4]);
        assert_eq!(steps("*"), [Decided(true)]);
        assert_eq!(
            steps("vxid == 100 and val[v] > 5"),
            [Continue, Continue, Decided(true)]
        );
        assert_eq!(steps("vxid != 100"), [Decided(false)]);
    }

    // --- Enum optimization tests ---

    #[test]
    fn compiled_enum_eq_optimized_to_enum_set() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Event {
            name: "event",
            fields: {
                status: enum(Ok, Warn, Error, Critical),
                code: u32,
            }
        });
        let ev = Event::register(&registry).unwrap();
        ev.write(&mut fix.channel, EventStatus::Error, 500u32)
            .unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // String equality on enum -> optimized to EnumSet.
        assert!(
            compose_ok("event[status] eq 'Error'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("event[status] eq 'Ok'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("event[status] ne 'Error'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("event[status] ne 'Ok'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_enum_matches_by_variant_text_and_identifier() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Origin {
            name: "origin",
            fields: {
                side: enum(BackEnd => "back-end", Client),
            }
        });
        let o = Origin::register(&registry).unwrap();
        o.write(&mut fix.channel, OriginSide::BackEnd).unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // A variant with display text is matchable by BOTH its text...
        assert!(
            compose_ok("origin[side] eq 'back-end'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // ...and its identifier.
        assert!(
            compose_ok("origin[side] eq 'BackEnd'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // The other variant matches neither.
        assert!(
            !compose_ok("origin[side] eq 'Client'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // Regex applies over the display text too.
        assert!(
            compose_ok("origin[side] ~ '^back-'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_enum_case_distinct_texts_resolve_exactly() {
        let (mut fix, registry) = TestFixture::new();
        // Letter case carries the distinction: `U` keeps the decompressed
        // output, `u` discards it.
        crate::rusty_vessel_record!(Gz {
            name: "gz",
            fields: {
                operation: enum(Gunzip => "U", TestGunzip => "u"),
            }
        });
        let gz = Gz::register(&registry).unwrap();
        gz.write(&mut fix.channel, GzOperation::TestGunzip).unwrap();
        gz.write(&mut fix.channel, GzOperation::Gunzip).unwrap();
        let mut chain = fix.channel.head().into_cursor();

        // The text a reader copied off the line names the variant it was
        // copied from, not its case-twin.
        let test_gunzip = chain.next_record().unwrap();
        assert!(
            compose_ok("gz[operation] eq 'u'", &registry).test_evaluate_record(
                None,
                &test_gunzip,
                fix.xid
            )
        );
        assert!(
            !compose_ok("gz[operation] eq 'U'", &registry).test_evaluate_record(
                None,
                &test_gunzip,
                fix.xid
            )
        );

        let gunzip = chain.next_record().unwrap();
        assert!(
            compose_ok("gz[operation] eq 'U'", &registry)
                .test_evaluate_record(None, &gunzip, fix.xid)
        );
        assert!(
            !compose_ok("gz[operation] eq 'u'", &registry)
                .test_evaluate_record(None, &gunzip, fix.xid)
        );
        // Identifiers are unaffected: they never differ only by case, so
        // they keep folding.
        assert!(
            compose_ok("gz[operation] eq 'GUNZIP'", &registry)
                .test_evaluate_record(None, &gunzip, fix.xid)
        );
        assert!(
            !compose_ok("gz[operation] eq 'testgunzip'", &registry)
                .test_evaluate_record(None, &gunzip, fix.xid)
        );
    }

    #[test]
    fn compiled_enum_text_folds_when_unambiguous() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Gzp {
            name: "gzp",
            fields: {
                operation: enum(Gzip => "G", Gunzip => "U"),
            }
        });
        let gzp = Gzp::register(&registry).unwrap();
        gzp.write(&mut fix.channel, GzpOperation::Gzip).unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // No other text folds onto `g`, so a token typed from memory with
        // the wrong case still names the variant.
        assert!(
            compose_ok("gzp[operation] eq 'g'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("gzp[operation] eq 'G'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_enum_ambiguous_fold_is_diagnostic() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Amb {
            name: "amb",
            fields: {
                kind: enum(First => "Ab", Second => "aB"),
            }
        });
        let amb = Amb::register(&registry).unwrap();
        amb.write(&mut fix.channel, AmbKind::First).unwrap();

        // `AB` equals neither text and folds onto both. Rather than guess,
        // report it with the help note that lists each variant's text.
        let err = compose_err("amb[kind] eq 'AB'", &registry);
        let rendered = err.render_plain();
        assert!(rendered.contains("First, Second"), "got: {rendered}");
        assert!(rendered.contains("\"Ab\""), "got: {rendered}");
        assert!(rendered.contains("\"aB\""), "got: {rendered}");

        // Either exact spelling still resolves, to its own variant.
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();
        assert!(
            compose_ok("amb[kind] eq 'Ab'", &registry).test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("amb[kind] eq 'aB'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_enum_regex_optimized() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Evt {
            name: "evt",
            fields: {
                level: enum(Debug, Info, Warn, Error, Critical),
            }
        });
        let ev = Evt::register(&registry).unwrap();
        ev.write(&mut fix.channel, EvtLevel::Error).unwrap();
        ev.write(&mut fix.channel, EvtLevel::Debug).unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let cq = compose_ok("evt[level] ~ '^(Error|Critical)$'", &registry);
        // Records can't co-exist (lending iter); evaluate sequentially.
        let r1 = chain.next_record().unwrap();
        let r1_match = cq.test_evaluate_record(None, &r1, fix.xid);
        let r2 = chain.next_record().unwrap();
        let r2_match = cq.test_evaluate_record(None, &r2, fix.xid);
        assert!(r1_match); // Error matches
        assert!(!r2_match); // Debug does not
    }

    #[test]
    fn compiled_enum_numeric_eq_matches_by_variant_name() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Ev1 {
            name: "ev1",
            fields: {
                status: enum(Ok, Warn, Error),
            }
        });
        let ev = Ev1::register(&registry).unwrap();
        ev.write(&mut fix.channel, Ev1Status::Error).unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // `==` with a variant name behaves like `eq`.
        assert!(
            compose_ok("ev1[status] == 'Error'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("ev1[status] != 'Error'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // Case-insensitive.
        assert!(
            compose_ok("ev1[status] == 'error'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_enum_numeric_eq_with_integer_uses_u8_compare() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Ev2 {
            name: "ev2",
            fields: {
                status: enum(Ok, Warn, Error),
            }
        });
        let ev = Ev2::register(&registry).unwrap();
        ev.write(&mut fix.channel, Ev2Status::Error).unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // `== 2` hits the numeric path (raw u8 of the third variant).
        assert!(
            compose_ok("ev2[status] == 2", &registry).test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("ev2[status] == 0", &registry).test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_enum_unknown_variant_errors_on_equal_and_eq() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("thing2").format("%enum(ok,warn,error):status"))
            .unwrap();

        // Both `==` and `eq` error symmetrically on unknown variant names.
        for expr_src in [
            "thing2[status] == 'banana'",
            "thing2[status] != 'banana'",
            "thing2[status] eq 'banana'",
            "thing2[status] ne 'banana'",
        ] {
            let expr = test_parse(expr_src).unwrap();
            let (_tree, _leaves, diagnostics) = test_compile(&expr, &registry);
            assert!(
                diagnostics.iter().any(|d| {
                    d.message.contains("invalid operand")
                        && d.primaries
                            .first()
                            .map(|l| l.message.contains("one of") && l.message.contains("banana"))
                            .unwrap_or(false)
                }),
                "expected InvalidOperand for {expr_src}; got {diagnostics:?}"
            );
        }
    }

    #[test]
    fn compiled_enum_ordering_ops_are_incompatible() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("thing3").format("%enum(ok,warn,error):status"))
            .unwrap();

        for op in ["<", "<=", ">", ">="] {
            let src = format!("thing3[status] {op} 'error'");
            let expr = test_parse(&src).unwrap();
            let (_tree, _leaves, diagnostics) = test_compile(&expr, &registry);
            assert!(
                diagnostics.iter().any(|d| {
                    d.message.contains("incompatible operator")
                        && d.primaries
                            .first()
                            .map(|l| l.message.contains("enum"))
                            .unwrap_or(false)
                }),
                "expected IncompatibleOperator(enum) for {src}; got {diagnostics:?}"
            );
        }
    }

    #[test]
    fn compiled_enum_regex_stays_permissive_on_empty_match_set() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("thing4").format("%enum(ok,warn,error):status"))
            .unwrap();

        // A regex that matches zero current variants is legitimate user intent
        // (forward-compatible queries over schemas that may grow variants).
        let expr = test_parse("thing4[status] ~ '^Banana$'").unwrap();
        let (_tree, _leaves, diagnostics) = test_compile(&expr, &registry);
        assert!(
            diagnostics.is_empty(),
            "regex should stay permissive; got {diagnostics:?}"
        );
    }

    #[test]
    fn compiled_enum_nonexistent_variant_is_invalid_operand() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("thing").format("%enum(ok,warn,error):status"))
            .unwrap();

        // `eq` against an unknown variant must be a hard error rather than a
        // silent no-match - the structured compiler knows the variant list.
        let expr = test_parse("thing[status] eq 'nonexistent'").unwrap();
        let (_tree, _leaves, diagnostics) = test_compile(&expr, &registry);
        assert!(
            diagnostics.iter().any(|d| {
                d.message.contains("invalid operand")
                    && d.primaries
                        .first()
                        .map(|l| l.message.contains("`nonexistent`"))
                        .unwrap_or(false)
            }),
            "expected InvalidOperand for unknown variant; got {diagnostics:?}"
        );
    }

    // --- Type-specific compare tests ---

    #[test]
    fn compiled_int_compare_optimized() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Counter {
            name: "counter",
            fields: { value: u32 }
        });
        let c = Counter::register(&registry).unwrap();
        c.write(&mut fix.channel, 500u32).unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        assert!(
            compose_ok("counter[value] >= 500", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("counter[value] > 500", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    /// Three u64 values straddling `i64::MAX`: the range that read as
    /// negative while the compare path narrowed through `i64`.
    fn big_u64_fixture() -> (TestFixture, RecordTypeRegistry) {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Big {
            name: "big",
            fields: { v: u64 }
        });
        let big = Big::register(&registry).unwrap();
        big.write(&mut fix.channel, 1u64).unwrap();
        big.write(&mut fix.channel, 0x8000_0000_0000_0000u64)
            .unwrap();
        big.write(&mut fix.channel, u64::MAX).unwrap();
        (fix, registry)
    }

    #[test]
    fn eval_u64_above_i64_max_orders_correctly() {
        let (fix, registry) = big_u64_fixture();
        // Every value is positive; narrowing through i64 made the upper
        // two negative and answered `false` here.
        assert_eq!(
            eval_per_record(&fix, &registry, "big[v] > 0"),
            [true, true, true]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "big[v] > 9223372036854775808"),
            [false, false, true]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "big[v] == 18446744073709551615"),
            [false, false, true]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "big[v] < 2"),
            [true, false, false]
        );
    }

    #[test]
    fn eval_u64_equality_is_exact_not_rounded() {
        // These two operands share one f64 bucket with u64::MAX, so the
        // old float fallback reported a match for all three.
        let (fix, registry) = big_u64_fixture();
        assert_eq!(
            eval_per_record(&fix, &registry, "big[v] == 18446744073709551614"),
            [false, false, false]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "big[v] == 18446744073709551615"),
            [false, false, true]
        );
    }

    #[test]
    fn eval_hex_operand_spans_the_u64_range() {
        let (fix, registry) = big_u64_fixture();
        assert_eq!(
            eval_per_record(&fix, &registry, "big[v] == 0xffffffffffffffff"),
            [false, false, true]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "big[v] >= 0x8000000000000000"),
            [false, true, true]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "big[v] == 0x1"),
            [true, false, false]
        );
    }

    #[test]
    fn eval_radix_operands_name_the_same_value() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Flags {
            name: "flags",
            fields: { bits: u32 }
        });
        let f = Flags::register(&registry).unwrap();
        f.write(&mut fix.channel, 255u32).unwrap();
        for query in [
            "flags[bits] == 255",
            "flags[bits] == 0xff",
            "flags[bits] == 0XFF",
            "flags[bits] == 0o377",
            "flags[bits] == 0b11111111",
        ] {
            assert_eq!(eval_per_record(&fix, &registry, query), [true], "{query}");
        }
    }

    #[test]
    fn eval_negative_hex_operand_on_signed_field() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Delta {
            name: "delta",
            fields: { v: i32 }
        });
        let d = Delta::register(&registry).unwrap();
        d.write(&mut fix.channel, -16i32).unwrap();
        assert_eq!(
            eval_per_record(&fix, &registry, "delta[v] == -0x10"),
            [true]
        );
        assert_eq!(eval_per_record(&fix, &registry, "delta[v] < -0xf"), [true]);
    }

    #[test]
    fn eval_radix_operand_on_string_field_stays_textual() {
        // A prefix belongs to the integer interpretation only: a string
        // field compares the four characters as written.
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Note {
            name: "note",
            fields: { msg: str }
        });
        let n = Note::register(&registry).unwrap();
        n.write(&mut fix.channel, "0xff").unwrap();
        n.write(&mut fix.channel, "255").unwrap();
        assert_eq!(
            eval_per_record(&fix, &registry, "note[msg] eq 0xff"),
            [true, false]
        );
    }

    #[test]
    fn compiled_hex_operand_out_of_field_range_is_diagnostic() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("resp").format("%u16:code"))
            .unwrap();
        let err = compose_err("resp[code] == 0x10000", &registry);
        assert!(
            err.diagnostics
                .iter()
                .any(|e| e.message.contains("operand out of range")),
            "{}",
            err.render_plain()
        );
    }

    #[test]
    fn compiled_int_operand_out_of_field_range_is_diagnostic() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("resp").format("%u16:code %i32:delta %u64:big"))
            .unwrap();
        for query in [
            "resp[code] == 70000",
            "resp[code] == -1",
            "resp[delta] < -3000000000",
            // Integral yet wider than i128: out of range rather than a
            // float comparison that would round it.
            "resp[big] == 999999999999999999999999999999999999999999",
        ] {
            let err = compose_err(query, &registry);
            assert!(
                err.diagnostics
                    .iter()
                    .any(|e| e.message.contains("operand out of range")),
                "{query}: {}",
                err.render_plain()
            );
        }
    }

    #[test]
    fn compiled_enum_numeric_operand_beyond_u8_is_diagnostic() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("route").format("%enum(inbound,outbound):dir"))
            .unwrap();
        // An index the schema has not declared yet still compiles - a
        // query may outlive the variant list - but one no byte can hold
        // does not.
        compose_ok("route[dir] == 7", &registry);
        let err = compose_err("route[dir] == 300", &registry);
        assert!(
            err.diagnostics
                .iter()
                .any(|e| e.message.contains("operand out of range")),
            "{}",
            err.render_plain()
        );
    }

    #[test]
    fn compiled_fractional_operand_on_int_field_still_compares_as_float() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Counter {
            name: "counter",
            fields: { value: u32 }
        });
        let c = Counter::register(&registry).unwrap();
        c.write(&mut fix.channel, 2u32).unwrap();
        c.write(&mut fix.channel, 1u32).unwrap();
        assert_eq!(
            eval_per_record(&fix, &registry, "counter[value] > 1.5"),
            [true, false]
        );
    }

    #[test]
    fn compiled_float_compare_optimized() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Temp {
            name: "temp",
            fields: { value: f32 }
        });
        let t = Temp::register(&registry).unwrap();
        t.write(&mut fix.channel, 25.5f32).unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        assert!(
            compose_ok("temp[value] > 20.0", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("temp[value] < 20.0", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_ip_compare_optimized() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Conn {
            name: "conn",
            fields: {
                addr: ip,
                port: u16,
            }
        });
        let c = Conn::register(&registry).unwrap();
        c.write(
            &mut fix.channel,
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 1)),
            8080u16,
        )
        .unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // `==` on IP -> masked byte comparison via IpCompare.
        assert!(
            compose_ok("conn[addr] == '192.168.1.1'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("conn[addr] != '10.0.0.1'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // Address literals of either family need no quotes.
        assert!(
            compose_ok("conn[addr] == 192.168.1.1", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("conn[addr] != ::1", &registry).test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("conn[addr] == ::ffff:192.168.1.1", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_string_operator_on_ip_is_error_with_hint() {
        // IP is numeric class like `%ts`: the comparison is on the parsed
        // address, so `eq`/`ne` cannot be the byte-exact equality they
        // promise. The diagnostic names the spelling to use.
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("conn").format("%ip:addr"))
            .unwrap();
        for (q, fix) in [
            ("conn[addr] eq 192.168.1.1", "`==`"),
            ("conn[addr] ne 10.0.0.0/8", "`!=`"),
        ] {
            let err = compose_err(q, &registry);
            let rendered = err.render_plain();
            assert!(
                rendered.contains("incompatible operator"),
                "{q}: {rendered}"
            );
            assert!(rendered.contains(fix), "{q}: {rendered}");
        }
    }

    #[test]
    fn compiled_ip_cidr_match() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Conn {
            name: "conn",
            fields: { addr: ip }
        });
        let c = Conn::register(&registry).unwrap();
        // 10.1.2.3 sits in 10.0.0.0/8 and 10.1.0.0/20 but not 10.1.16.0/20.
        c.write(&mut fix.channel, IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3)))
            .unwrap();
        c.write(
            &mut fix.channel,
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0xabcd, 0, 0, 0, 0, 1)),
        )
        .unwrap();
        let per_record = |q: &str| -> Vec<bool> {
            let cq = compose_ok(q, &registry);
            let head = fix.channel.head();
            collect_records(&head)
                .into_iter()
                .map(|r| cq.evaluate(std::iter::once(r), TxnCtx::new(fix.xid, 0)))
                .collect()
        };
        // IPv4 prefixes, octet-aligned and not.
        assert_eq!(per_record("conn[addr] == 10.0.0.0/8"), [true, false]);
        assert_eq!(per_record("conn[addr] == 10.1.0.0/20"), [true, false]);
        assert_eq!(per_record("conn[addr] == 10.1.16.0/20"), [false, false]);
        assert_eq!(per_record("conn[addr] == 10.1.2.3/32"), [true, false]);
        assert_eq!(per_record("conn[addr] != 10.0.0.0/8"), [false, true]);
        assert_eq!(per_record("conn[addr] != 10.0.0.0/8"), [false, true]);
        // Host bits in the operand are masked off, not rejected.
        assert_eq!(per_record("conn[addr] == 10.200.200.200/8"), [true, false]);
        // IPv6 prefixes.
        assert_eq!(per_record("conn[addr] == 2001:db8::/32"), [false, true]);
        assert_eq!(
            per_record("conn[addr] == 2001:db8:abcd::/48"),
            [false, true]
        );
        assert_eq!(
            per_record("conn[addr] == 2001:db8:abce::/48"),
            [false, false]
        );
        assert_eq!(per_record("conn[addr] == 2001:db8::/32"), [false, true]);
        // The mapped range is every IPv4 address; `/0` in either family
        // is every address.
        assert_eq!(per_record("conn[addr] == ::ffff:0:0/96"), [true, false]);
        assert_eq!(per_record("conn[addr] == 0.0.0.0/0"), [true, false]);
        assert_eq!(per_record("conn[addr] == ::/0"), [true, true]);
    }

    #[test]
    fn ip_field_regex_matches_rendering() {
        // A regex sees the address as the renderer shows it: an IPv4
        // address as a dotted quad, never in its mapped form, and an IPv6
        // address in canonical compressed form.
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Conn {
            name: "conn",
            fields: { addr: ip }
        });
        let c = Conn::register(&registry).unwrap();
        c.write(&mut fix.channel, IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3)))
            .unwrap();
        c.write(
            &mut fix.channel,
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
        )
        .unwrap();
        let per_record = |q: &str| -> Vec<bool> {
            let cq = compose_ok(q, &registry);
            let head = fix.channel.head();
            collect_records(&head)
                .into_iter()
                .map(|r| cq.evaluate(std::iter::once(r), TxnCtx::new(fix.xid, 0)))
                .collect()
        };
        // A regex backslash is doubled inside the quotes, as section 4.2
        // of the query language requires.
        assert_eq!(per_record(r"conn[addr] ~ '^10\\.1\\.'"), [true, false]);
        assert_eq!(per_record("conn[addr] !~ '^10'"), [false, true]);
        assert_eq!(per_record("conn[addr] ~ '^2001:db8::1$'"), [false, true]);
        assert_eq!(per_record("conn[addr] ~ 'ffff'"), [false, false]);
        assert_eq!(per_record("conn[addr] ~ '2001:0db8'"), [false, false]);
    }

    #[test]
    fn compiled_ip_cidr_rejects_bad_prefix() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("conn").format("%ip:addr"))
            .unwrap();
        for q in [
            "conn[addr] == 10.0.0.0/33",
            "conn[addr] == 2001:db8::/129",
            "conn[addr] == 10.0.0.0/",
            "conn[addr] == 10.0.0.0/-1",
            "conn[addr] == 10.0.0.0/+8",
            "conn[addr] == 10.0.0.0/x",
            "conn[addr] == 10.0.0.0/8/8",
        ] {
            let err = compose_err(q, &registry);
            assert!(
                err.diagnostics
                    .iter()
                    .any(|e| e.message.contains("invalid operand")),
                "{q}: {}",
                err.render_plain()
            );
        }
    }

    #[test]
    fn ip_prefix_mask_bits() {
        assert_eq!(ip_prefix_mask(0), 0);
        assert_eq!(ip_prefix_mask(128), u128::MAX);
        let m = ip_prefix_mask(100).to_be_bytes();
        assert_eq!(&m[..12], &[0xffu8; 12]);
        assert_eq!(m[12], 0xf0);
        assert_eq!(&m[13..], &[0u8; 3]);
        // A parsed IPv4 /20 is a /116 over the mapped form, host bits
        // cleared, and the operand is already masked.
        let (operand, mask, len) = parse_ip_operand("10.1.2.3/20").unwrap();
        assert_eq!(len, 116);
        assert_eq!(mask, ip_prefix_mask(116));
        assert_eq!(&operand.to_be_bytes()[12..], &[10, 1, 0, 0]);
        assert_eq!(operand & mask, operand);
        let (operand, mask, len) = parse_ip_operand("10.1.2.3").unwrap();
        assert_eq!(len, 128);
        assert_eq!(mask, u128::MAX);
        assert_eq!(&operand.to_be_bytes()[12..], &[10, 1, 2, 3]);
    }

    #[test]
    fn compiled_str_compare_optimized() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Msg {
            name: "msg",
            fields: { text: str }
        });
        let m = Msg::register(&registry).unwrap();
        m.write(&mut fix.channel, "hello world").unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        assert!(
            compose_ok("msg[text] eq 'hello world'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("msg[text] ne 'goodbye'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_numeric_op_on_str_is_error() {
        let (_fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Status {
            name: "status",
            fields: { code: str }
        });
        Status::register(&registry).unwrap();

        for query in [
            "status[code] == \"/index.html\"",
            "status[code] == \"200\"",
            "status[code] == 200",
            "status[code] != 200",
            "status[code] < 200",
            "status[code] >= 200",
        ] {
            let err = compose_err(query, &registry);
            let diag = err
                .diagnostics
                .iter()
                .find(|e| e.message.contains("incompatible operator"))
                .unwrap_or_else(|| {
                    panic!(
                        "expected `incompatible operator` diagnostic for `{query}`, got {:?}",
                        err.diagnostics,
                    )
                });
            let help = diag.help.as_deref().unwrap_or("");
            assert!(
                help.contains("eq") && help.contains("~"),
                "expected help to mention `eq` and `~` for `{query}`, got {help:?}",
            );
        }
    }

    // --- Typed-error tests ---

    #[test]
    fn compiled_incompatible_numeric_on_ip() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("conn").format("%ip:addr"))
            .unwrap();
        let err = compose_err("conn[addr] > 100", &registry);
        assert!(
            err.diagnostics
                .iter()
                .any(|e| e.message.contains("incompatible operator"))
        );
    }

    #[test]
    fn compiled_invalid_ip_operand() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("conn").format("%ip:addr"))
            .unwrap();
        let err = compose_err("conn[addr] == 'not-an-ip'", &registry);
        assert!(err.diagnostics.iter().any(|e| {
            e.message.contains("invalid operand")
                && e.primaries
                    .first()
                    .map(|l| l.message.contains("ip address"))
                    .unwrap_or(false)
        }));
    }

    #[test]
    fn compiled_string_eq_on_numeric_field_is_error() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("sensor").format("%f32:temp"))
            .unwrap();
        let err = compose_err("sensor[temp] eq '25.5'", &registry);
        assert!(
            err.diagnostics
                .iter()
                .any(|e| e.message.contains("incompatible operator"))
        );
    }

    #[test]
    fn compiled_invalid_numeric_operand_on_int_field() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("counter").format("%u32:value"))
            .unwrap();
        let err = compose_err("counter[value] == 'abc'", &registry);
        assert!(
            err.diagnostics
                .iter()
                .any(|e| e.message.contains("invalid operand"))
        );
    }

    // --- Underscore field name (regression for grammar/resolver interaction) ---

    #[test]
    fn query_with_underscore_field_name_resolves_and_matches() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(ClientResp {
            name: "clientresp",
            fields: {
                status_code: u16,
                bytes_sent: u32,
            }
        });
        let cr = ClientResp::register(&registry).unwrap();
        cr.write(&mut fix.channel, 500u16, 1024u32).unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        assert!(
            compose_ok("clientresp[status_code] == 500", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("clientresp[status_code] >= 500", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("clientresp[bytes_sent] > 512", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("clientresp[status_code] == 200", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    // --- Text record tests ---

    /// Helper: write a text record with prefix/delimiter/value bytes.
    fn write_text_record(
        channel: &mut crate::channel::Channel,
        id: crate::format::RecordId,
        prefix: &[u8],
        delimiter: &[u8],
        value: &[u8],
    ) {
        // Leading truncation byte, then the two length bytes.
        let mut data = vec![0u8, prefix.len() as u8, delimiter.len() as u8];
        data.extend_from_slice(prefix);
        data.extend_from_slice(delimiter);
        data.extend_from_slice(value);
        channel.write(id, &data).unwrap();
    }

    #[test]
    fn compiled_text_name_only_match() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("reqheader").format("%t:f0"))
            .unwrap();
        write_text_record(
            &mut fix.channel,
            m.schema.id,
            b"Cookie",
            b": ",
            b"session=abc",
        );
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        assert!(compose_ok("reqheader", &registry).test_evaluate_record(None, &record, fix.xid));
    }

    #[test]
    fn compiled_text_prefix_match() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("reqheader").format("%t:f0"))
            .unwrap();
        write_text_record(
            &mut fix.channel,
            m.schema.id,
            b"Cookie",
            b": ",
            b"session=abc",
        );
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // Prefix match (case-insensitive).
        assert!(
            compose_ok("reqheader:cookie", &registry).test_evaluate_record(None, &record, fix.xid)
        );
        // Wrong prefix.
        assert!(
            !compose_ok("reqheader:host", &registry).test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_text_prefix_value_compare() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("reqheader").format("%t:f0"))
            .unwrap();
        // "Cookie: session=abc"
        write_text_record(
            &mut fix.channel,
            m.schema.id,
            b"Cookie",
            b": ",
            b"session=abc",
        );
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // With a prefix selector in effect, operators work on the value
        // alone - the prefix and delimiter are stripped from the target.
        assert!(
            compose_ok("reqheader:cookie eq 'session=abc'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // Regex likewise anchors against the value, not the full text.
        assert!(
            compose_ok("reqheader:cookie ~ '^session='", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // The full "prefix: value" text is NOT the comparison target.
        assert!(
            !compose_ok("reqheader:cookie eq 'Cookie: session=abc'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // The prefix still filters: a non-matching prefix excludes the
        // record regardless of the value comparison.
        assert!(
            !compose_ok("reqheader:host eq 'session=abc'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_text_prefix_subfield_compare() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("reqheader").format("%t:f0"))
            .unwrap();
        // "myhdr: foo asdf bar" - prefix "myhdr", value "foo asdf bar".
        write_text_record(
            &mut fix.channel,
            m.schema.id,
            b"myhdr",
            b": ",
            b"foo asdf bar",
        );
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // Prefix filters, `[n]` selects the Nth whitespace-separated word of
        // the value, and the operator compares that word.
        assert!(
            compose_ok("reqheader:myhdr[2] eq 'asdf'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("reqheader:myhdr[1] eq 'foo'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("reqheader:myhdr[3] eq 'bar'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // Right position, wrong word.
        assert!(
            !compose_ok("reqheader:myhdr[2] eq 'foo'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // The prefix still filters even with a subfield selector.
        assert!(
            !compose_ok("reqheader:other[2] eq 'asdf'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // A subfield past the last word never matches.
        assert!(
            !compose_ok("reqheader:myhdr[4] eq 'bar'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_text_non_utf8_value_compares_by_bytes() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("requrl").format("%t:f0"))
            .unwrap();
        // Log payload can be arbitrary bytes; this value is not valid UTF-8.
        write_text_record(&mut fix.channel, m.schema.id, b"", b"", b"\xff\xfe");
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // Comparison is byte-exact: a non-UTF-8 value is not silently
        // treated as the empty string, so it does not spuriously equal ''.
        assert!(
            !compose_ok("requrl eq ''", &registry).test_evaluate_record(None, &record, fix.xid)
        );
        assert!(compose_ok("requrl ne ''", &registry).test_evaluate_record(None, &record, fix.xid));

        // Regex cannot evaluate a non-UTF-8 value, so it is a negative match
        // for both `~` and `!~` (like an unreadable field), rather than
        // matching against a fabricated empty string.
        assert!(
            !compose_ok("requrl ~ '.'", &registry).test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("requrl !~ 'x'", &registry).test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_text_full_string_compare() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("requrl").format("%t:f0"))
            .unwrap();
        write_text_record(&mut fix.channel, m.schema.id, b"", b"", b"/index.html");
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        assert!(
            compose_ok("requrl eq '/index.html'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("requrl ne '/other'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_text_subfield_compare() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("timestamp").format("%t:f0"))
            .unwrap();
        // "Process: 0.000123 0.000100 0.000023"
        write_text_record(
            &mut fix.channel,
            m.schema.id,
            b"Process",
            b": ",
            b"0.000123 0.000100 0.000023",
        );
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        let eval = |q: &str| compose_ok(q, &registry).test_evaluate_record(None, &record, fix.xid);

        // Without a prefix, words count over the full text.
        assert!(eval("timestamp[1] eq 'Process:'"));
        assert!(eval("timestamp[2] eq '0.000123'"));
        assert!(eval("timestamp[4] < 0.00005"));
        assert!(eval("timestamp[4]"));
        assert!(!eval("timestamp[5]"));
        // With a prefix, over the value.
        assert!(eval("timestamp:process[1] eq '0.000123'"));
        assert!(eval("timestamp:process[3] < 0.00005"));
        assert!(eval("timestamp:process[3]"));
        assert!(!eval("timestamp:process[4]"));
    }

    #[test]
    fn compiled_text_regex_match() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("requrl").format("%t:f0"))
            .unwrap();
        write_text_record(&mut fix.channel, m.schema.id, b"", b"", b"/api/v2/users");
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        assert!(
            compose_ok("requrl ~ '^/api'", &registry).test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            compose_ok("requrl !~ '^/admin'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    // --- Caseless ---

    fn compose_caseless(query: &str, store: &dyn SchemaRegistry) -> CompiledQuery {
        let options = CompileOptions {
            caseless: true,
            ..Default::default()
        };
        super::super::compile_with(query, store, options)
            .unwrap_or_else(|e| panic!("compose failed for {query:?}:\n{}", e.render_plain()))
    }

    #[test]
    fn caseless_text_compare() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("reqheader").format("%t:f0"))
            .unwrap();
        write_text_record(
            &mut fix.channel,
            m.schema.id,
            b"Host",
            b": ",
            b"Example.COM",
        );
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // (query, matches as written, matches caseless)
        let cases = [
            ("reqheader:host eq 'example.com'", false, true),
            ("reqheader eq 'HOST: example.com'", false, true),
            ("reqheader[1] eq 'host:'", false, true),
            ("reqheader:host ne 'EXAMPLE.com'", true, false),
            ("reqheader:host ~ '^example.com$'", false, true),
            ("reqheader:host !~ 'example'", true, false),
            // Ordering stays byte-wise: 'E' sorts before 'a'.
            ("reqheader:host > 'a'", false, false),
        ];
        for (q, exact, caseless) in cases {
            assert_eq!(
                compose_ok(q, &registry).test_evaluate_record(None, &record, fix.xid),
                exact,
                "{q}"
            );
            assert_eq!(
                compose_caseless(q, &registry).test_evaluate_record(None, &record, fix.xid),
                caseless,
                "{q} caseless"
            );
        }
    }

    #[test]
    fn caseless_str_compare_folds_ascii_and_regex_folds_unicode() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Named {
            name: "named",
            fields: { name: str, }
        });
        let n = Named::register(&registry).unwrap();
        n.write(&mut fix.channel, "Ærø").unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // (query, matches as written, matches caseless)
        let cases = [
            ("named eq 'ÆRø'", false, true),
            ("named ne 'ÆRø'", true, false),
            // eq folds ASCII only, as strncasecmp does.
            ("named eq 'ærø'", false, false),
            // A regex folds Unicode.
            ("named ~ '^ærø$'", false, true),
            ("named !~ '^ærø$'", true, false),
        ];
        for (q, exact, caseless) in cases {
            assert_eq!(
                compose_ok(q, &registry).test_evaluate_record(None, &record, fix.xid),
                exact,
                "{q}"
            );
            assert_eq!(
                compose_caseless(q, &registry).test_evaluate_record(None, &record, fix.xid),
                caseless,
                "{q} caseless"
            );
        }
    }

    #[test]
    fn caseless_enum_regex() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Origin {
            name: "origin",
            fields: {
                side: enum(BackEnd => "back-end", Client),
            }
        });
        let o = Origin::register(&registry).unwrap();
        o.write(&mut fix.channel, OriginSide::BackEnd).unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        let q = "origin[side] ~ '^BACK-END$'";
        assert!(!compose_ok(q, &registry).test_evaluate_record(None, &record, fix.xid));
        assert!(compose_caseless(q, &registry).test_evaluate_record(None, &record, fix.xid));
    }

    #[test]
    fn caseless_display() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("reqheader").format("%t:f0"))
            .unwrap();
        crate::rusty_vessel_record!(Named {
            name: "named",
            fields: { name: str, }
        });
        Named::register(&registry).unwrap();

        let shown = |q: &str| format!("{}", compose_caseless(q, &registry).display(&registry));
        assert!(shown("reqheader:host eq 'x'").contains("eq \"x\"  (caseless)"));
        assert!(shown("named eq 'x'").contains("(caseless str bytes)"));
        assert!(shown("named ~ 'x'").contains("(caseless regex)"));
        // Ordering is not affected, so it is not marked.
        assert!(!shown("reqheader:host > 'x'").contains("caseless"));
        assert!(
            !format!(
                "{}",
                compose_ok("named eq 'x'", &registry).display(&registry)
            )
            .contains("caseless")
        );
    }

    #[test]
    fn compiled_text_prefix_on_non_text_is_error() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("sensor").format("%f32:temp"))
            .unwrap();
        let err = compose_err("sensor:prefix", &registry);
        assert!(err.diagnostics.iter().any(|e| {
            e.message.contains("prefix not supported")
                && e.primaries
                    .first()
                    .map(|l| l.message.contains("`sensor`"))
                    .unwrap_or(false)
        }));
    }

    // --- Str-prefix tests (records declaring a prefix field) ---

    #[test]
    fn compiled_str_prefix_only_match() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Header {
            name: "header",
            prefix: name,
            fields: { name: str, value: str }
        });
        let h = Header::register(&registry).unwrap();
        h.write(&mut fix.channel, "Host", "example.com").unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        assert!(compose_ok("header:host", &registry).test_evaluate_record(None, &record, fix.xid));
        assert!(compose_ok("header:HOST", &registry).test_evaluate_record(None, &record, fix.xid)); // case-insensitive
        assert!(
            !compose_ok("header:cookie", &registry).test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_str_prefix_with_expression_auto_select() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Header {
            name: "header",
            prefix: name,
            fields: { name: str, value: str }
        });
        let h = Header::register(&registry).unwrap();
        h.write(&mut fix.channel, "Host", "example.com").unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // Prefix + expression: auto-selects the single remaining field.
        assert!(
            compose_ok("header:host eq 'example.com'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("header:host eq 'other.com'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // Wrong prefix -> no match even though value would match.
        assert!(
            !compose_ok("header:cookie eq 'example.com'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_str_prefix_with_field_selector() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Entry {
            name: "entry",
            prefix: key,
            fields: { key: str, status: u16, size: u32 }
        });
        let e = Entry::register(&registry).unwrap();
        e.write(&mut fix.channel, "test-key", 200u16, 1024u32)
            .unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // Named selector past the prefix field resolves `status`.
        assert!(
            compose_ok("entry:test-key[status] == 200", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // ...and `size`.
        assert!(
            compose_ok("entry:test-key[size] == 1024", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_str_prefix_with_named_field() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Header {
            name: "header",
            prefix: name,
            fields: { name: str, value: str }
        });
        let h = Header::register(&registry).unwrap();
        h.write(&mut fix.channel, "Host", "example.com").unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // Named field [value] - no shift, resolves normally.
        assert!(
            compose_ok("header:host[value] eq 'example.com'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // Named field [name] - refers to the prefix field itself.
        assert!(
            compose_ok("header:host[name] eq 'Host'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    // --- Enum-prefix tests (prefix field of type enum) ---

    #[test]
    fn compiled_enum_prefix_matches_identifier_and_text() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Route {
            name: "route",
            prefix: dir,
            fields: {
                dir: enum(Inbound => "in", Outbound => "out"),
                url: str,
            }
        });
        let r = Route::register(&registry).unwrap();
        r.write(&mut fix.channel, RouteDir::Inbound, "/api")
            .unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // The prefix accepts either spelling of the variant, and - like the
        // str prefix - case-insensitively.
        for q in ["route:in", "route:Inbound", "route:INBOUND", "route:IN"] {
            assert!(
                compose_ok(q, &registry).test_evaluate_record(None, &record, fix.xid),
                "{q} should match"
            );
        }
        // The other variant matches neither of its spellings.
        for q in ["route:out", "route:Outbound"] {
            assert!(
                !compose_ok(q, &registry).test_evaluate_record(None, &record, fix.xid),
                "{q} should not match"
            );
        }
        // Auto-selection past the prefix reaches the payload field.
        assert!(
            compose_ok("route:in eq '/api'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("route:in eq '/other'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        // A prefix naming the wrong variant rejects regardless of payload.
        assert!(
            !compose_ok("route:out eq '/api'", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_enum_prefix_unknown_variant_is_error() {
        let (_fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Route2 {
            name: "route2",
            prefix: dir,
            fields: {
                dir: enum(Inbound => "in", Outbound => "out"),
                url: str,
            }
        });
        Route2::register(&registry).unwrap();

        // An enum's value space is closed, so a token naming no variant is a
        // compile error rather than a query that silently never matches. The
        // label lists identifiers only - a display text may be a sentence,
        // commas included, which would make a comma-joined list unreadable -
        // and the help note pairs each identifier with its text.
        let err = compose_err("route2:sideways", &registry);
        let d = err
            .diagnostics
            .iter()
            .find(|e| e.message.contains("invalid prefix for `route2.dir`"))
            .unwrap_or_else(|| panic!("got: {:?}", err.diagnostics));
        let label = &d.primaries.first().expect("primary label").message;
        assert_eq!(label, "expected one of: Inbound, Outbound, got `sideways`");
        let help = d.help.as_deref().expect("help note");
        assert!(help.contains("Inbound  -> \"in\""), "got: {help}");
        assert!(help.contains("Outbound -> \"out\""), "got: {help}");
    }

    #[test]
    fn compiled_enum_prefix_without_texts_has_no_help() {
        let (_fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Plain {
            name: "plainenum",
            prefix: kind,
            fields: {
                kind: enum(Alpha, Beta),
                url: str,
            }
        });
        Plain::register(&registry).unwrap();

        // With no texts declared the identifier list is the whole story, so
        // the help note is omitted rather than restating it.
        let err = compose_err("plainenum:gamma", &registry);
        let d = err
            .diagnostics
            .iter()
            .find(|e| e.message.contains("invalid prefix"))
            .unwrap_or_else(|| panic!("got: {:?}", err.diagnostics));
        assert_eq!(
            d.primaries.first().expect("primary label").message,
            "expected one of: Alpha, Beta, got `gamma`"
        );
        assert!(d.help.is_none(), "got: {:?}", d.help);
    }

    #[test]
    fn compiled_enum_prefix_token_selects_exactly_one_variant() {
        let (mut fix, registry) = TestFixture::new();
        // Registration rejects colliding identifiers and texts, so no legal
        // schema lets one token name two variants: every spelling of every
        // variant selects exactly that variant.
        crate::rusty_vessel_record!(Pair {
            name: "pair",
            prefix: kind,
            fields: {
                kind: enum(First => "one", Second => "two"),
                url: str,
            }
        });
        let p = Pair::register(&registry).unwrap();
        p.write(&mut fix.channel, PairKind::First, "/a").unwrap();
        p.write(&mut fix.channel, PairKind::Second, "/b").unwrap();

        let by_text = compose_ok("pair:one", &registry);
        let by_ident = compose_ok("pair:First", &registry);
        let mut chain = fix.channel.head().into_cursor();

        // Records are asserted before the cursor advances, so only one
        // borrow of the chain is live at a time.
        let first = chain.next_record().unwrap();
        assert!(by_text.test_evaluate_record(None, &first, fix.xid));
        assert!(by_ident.test_evaluate_record(None, &first, fix.xid));

        let second = chain.next_record().unwrap();
        assert!(!by_text.test_evaluate_record(None, &second, fix.xid));
        assert!(!by_ident.test_evaluate_record(None, &second, fix.xid));
    }

    #[test]
    fn compiled_str_prefix_ambiguous_remaining() {
        let (_fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Multi {
            name: "multi",
            prefix: key,
            fields: { key: str, a: u32, b: u32 }
        });
        Multi::register(&registry).unwrap();

        // Prefix + expression, no field selector, 2 remaining fields -> AmbiguousField.
        let err = compose_err("multi:key == 100", &registry);
        assert!(err.diagnostics.iter().any(|e| {
            e.message.contains("ambiguous field")
                && e.primaries
                    .first()
                    .map(|l| l.message.contains("2 fields"))
                    .unwrap_or(false)
        }));
    }

    #[test]
    fn compiled_str_prefix_no_remaining_fields() {
        let (_fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Solo {
            name: "solo",
            prefix: key,
            fields: { key: str }
        });
        Solo::register(&registry).unwrap();

        // Prefix + expression, no field selector, 0 remaining fields -> NoFields.
        let err = compose_err("solo:key == 'x'", &registry);
        assert!(
            err.diagnostics
                .iter()
                .any(|e| e.message.contains("no fields on this record"))
        );
    }

    #[test]
    fn compiled_str_prefix_on_unflagged_record_is_error() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("sensor").format("%s:label %u32:reading"))
            .unwrap();

        // A leading %s is not enough on its own: the schema has to say so.
        let err = compose_err("sensor:label", &registry);
        assert!(err.diagnostics.iter().any(|e| {
            e.message.contains("prefix not supported")
                && e.primaries
                    .first()
                    .map(|l| l.message.contains("declares no prefix field"))
                    .unwrap_or(false)
        }));
    }

    #[test]
    fn compiled_str_prefix_on_non_first_field() {
        let (mut fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Sensor {
            name: "sensor",
            prefix: label,
            fields: { reading: u32, label: str }
        });
        let s = Sensor::register(&registry).unwrap();
        s.write(&mut fix.channel, 42u32, "temp").unwrap();
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // The prefix field need not be first; auto-selection picks the one
        // field the prefix did not consume, whichever side of it that is.
        assert!(
            compose_ok("sensor:temp == 42", &registry).test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("sensor:temp == 43", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
        assert!(
            !compose_ok("sensor:humidity == 42", &registry)
                .test_evaluate_record(None, &record, fix.xid)
        );
    }

    #[test]
    fn compiled_bare_comparison_ignores_prefix_declaration() {
        let (_fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Header2 {
            name: "header2",
            prefix: name,
            fields: { name: str, value: str }
        });
        Header2::register(&registry).unwrap();

        // Declaring a prefix changes nothing for a query that supplies
        // none: both fields stay candidates, so this is still ambiguous.
        let err = compose_err("header2 eq 'x'", &registry);
        assert!(err.diagnostics.iter().any(|e| {
            e.message.contains("ambiguous field")
                && e.primaries
                    .first()
                    .map(|l| l.message.contains("2 fields"))
                    .unwrap_or(false)
        }));
    }

    // --- Display formatting tests ---

    #[test]
    fn display_simple_int_compare() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("counter").format("%u32:value"))
            .unwrap();
        let cq = compose_ok("counter[value] == 42", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.contains("counter (id="));
        assert!(output.contains("[value (idx=0)]"));
        assert!(output.contains("== 42"));
        assert!(output.contains("(int)"));
    }

    #[test]
    fn display_str_compare() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("msg").format("%s:text"))
            .unwrap();
        let cq = compose_ok("msg[text] eq 'hello'", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.contains("[text (idx=0)]"));
        assert!(output.contains("eq \"hello\""));
        assert!(output.contains("(str bytes)"));
    }

    #[test]
    fn display_name_only_match() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("marker").format("%u8:flag"))
            .unwrap();
        let cq = compose_ok("marker", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.contains("marker (id="));
        assert!(output.contains("-> match"));
    }

    #[test]
    fn display_match_any() {
        let (_fix, registry) = TestFixture::new();
        let cq = compose_ok("*", &registry);
        let output = format!("{}", cq.display(&registry));
        assert_eq!(output, "match any record");
    }

    #[test]
    fn display_and_tree() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("a").format("%u32:x"))
            .unwrap();
        registry
            .register(RecordSpec::new("b").format("%u32:y"))
            .unwrap();
        let cq = compose_ok("a[x] == 1 and b[y] == 2", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.starts_with("AND\n"));
        assert!(output.contains("a (id="));
        assert!(output.contains("b (id="));
        assert!(output.contains("== 1"));
        assert!(output.contains("== 2"));
    }

    #[test]
    fn display_with_prefix() {
        let (_fix, registry) = TestFixture::new();
        crate::rusty_vessel_record!(Header {
            name: "header",
            prefix: name,
            fields: { name: str, value: str }
        });
        Header::register(&registry).unwrap();
        let cq = compose_ok("header:host eq 'example.com'", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.contains("header (id="));
        assert!(output.contains(":host"));
        assert!(output.contains("eq \"example.com\""));
        assert!(output.contains("(str bytes)"));
    }

    #[test]
    fn display_text_prefix() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("reqheader").format("%t:f0"))
            .unwrap();
        let cq = compose_ok("reqheader:cookie eq 'session=abc'", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.contains("reqheader (id="));
        assert!(output.contains("text:cookie"));
        assert!(output.contains("eq \"session=abc\""));
    }

    #[test]
    fn display_regex() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("url").format("%s:path"))
            .unwrap();
        let cq = compose_ok("url[path] ~ '^/api'", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.contains("~ \"^/api\""));
        assert!(output.contains("(regex)"));
    }

    #[test]
    fn display_enum_set() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("req").format("%enum(GET,POST,PUT,DELETE):method %s:path"))
            .unwrap();
        let cq = compose_ok("req[method] eq 'GET'", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.contains("[method (idx=0)]"));
        assert!(output.contains("in {\"GET\"}"));
        assert!(output.contains("(enum set)"));
    }

    #[test]
    fn display_ip_compare() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("conn").format("%ip:addr"))
            .unwrap();
        let cq = compose_ok("conn[addr] == '192.168.1.1'", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.contains("[addr (idx=0)]"));
        assert!(output.contains("== 192.168.1.1  (ip)"), "{output}");
        // A CIDR block shows its prefix in its own family's width, with
        // the host bits already cleared.
        let output = format!(
            "{}",
            compose_ok("conn[addr] != 10.1.2.3/8", &registry).display(&registry)
        );
        assert!(output.contains("!= 10.0.0.0/8  (ip)"), "{output}");
        let output = format!(
            "{}",
            compose_ok("conn[addr] == 2001:db8::1/32", &registry).display(&registry)
        );
        assert!(output.contains("== 2001:db8::/32  (ip)"), "{output}");
        // The whole mapped range reads as the IPv4 default route.
        let output = format!(
            "{}",
            compose_ok("conn[addr] == ::ffff:0:0/96", &registry).display(&registry)
        );
        assert!(output.contains("== 0.0.0.0/0  (ip)"), "{output}");
        // A prefix cutting into the mapping stays in IPv6 form, with the
        // masked-off low bit of the `ffff` group gone.
        let output = format!(
            "{}",
            compose_ok("conn[addr] == ::ffff:0:0/95", &registry).display(&registry)
        );
        assert!(output.contains("== ::fffe:0:0/95  (ip)"), "{output}");
    }

    #[test]
    fn display_multi_record_glob() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("ReqStatus").format("%u16:code"))
            .unwrap();
        registry
            .register(RecordSpec::new("ReqSize").format("%u32:bytes"))
            .unwrap();
        let cq = compose_ok("Req*", &registry);
        let output = format!("{}", cq.display(&registry));
        // A name-only glob compiles to one shared leaf listing every
        // matched record type.
        assert!(!output.contains("OR"));
        assert!(output.contains("ReqStatus (id="));
        assert!(output.contains("ReqSize (id="));
        assert!(output.contains("-> match"));
    }

    // --- optional field tests ---

    /// Fixture writing two `conn` records: one with all optional fields
    /// present, one with all absent.
    fn optional_fixture() -> (TestFixture, RecordTypeRegistry) {
        let (mut fix, registry) = TestFixture::new();

        crate::rusty_vessel_record!(Conn {
            name: "conn",
            fields: {
                code: u32,
                status: u16?,
                peer: ip?,
                detail: str?,
            }
        });
        let conn = Conn::register(&registry).unwrap();
        let addr = std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 1));
        conn.write(
            &mut fix.channel,
            1u32,
            Some(200u16),
            Some(addr),
            Some(b"ok"),
        )
        .unwrap();
        conn.write(&mut fix.channel, 2u32, None, None, None)
            .unwrap();
        (fix, registry)
    }

    /// Evaluate a query against each record of the fixture chain
    /// individually, returning per-record match results.
    fn eval_per_record(fix: &TestFixture, registry: &RecordTypeRegistry, query: &str) -> Vec<bool> {
        let cq = compose_ok(query, registry);
        let head = fix.channel.head();
        let records = collect_records(&head);
        records
            .into_iter()
            .map(|r| cq.evaluate(std::iter::once(r), TxnCtx::new(fix.xid, 0)))
            .collect()
    }

    #[test]
    fn eval_comparison_on_absent_field_is_no_match() {
        let (fix, registry) = optional_fixture();
        assert_eq!(
            eval_per_record(&fix, &registry, "conn[status] == 200"),
            [true, false]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "conn[detail] eq 'ok'"),
            [true, false]
        );
    }

    #[test]
    fn eval_absent_ip_does_not_match_zero_address() {
        // IpCompare bypasses the accessors with a raw byte compare; an
        // absent field's zeroed slot must not equal `::`.
        let (fix, registry) = optional_fixture();
        assert_eq!(
            eval_per_record(&fix, &registry, "conn[peer] == '::'"),
            [false, false]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "conn[peer] == '192.168.1.1'"),
            [true, false]
        );
        // Nor fall inside a block that covers `::`, even the whole space.
        assert_eq!(
            eval_per_record(&fix, &registry, "conn[peer] == ::/0"),
            [true, false]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "conn[peer] != ::/0"),
            [false, false]
        );
    }

    #[test]
    fn eval_bare_field_is_presence_test() {
        let (fix, registry) = optional_fixture();
        assert_eq!(
            eval_per_record(&fix, &registry, "conn[status]"),
            [true, false]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "conn[detail]"),
            [true, false]
        );
        // Mandatory field: trivially present whenever the record is.
        assert_eq!(eval_per_record(&fix, &registry, "conn[code]"), [true, true]);
    }

    #[test]
    fn eval_bare_field_negated_finds_absent() {
        let (fix, registry) = optional_fixture();
        assert_eq!(
            eval_per_record(&fix, &registry, "not conn[status]"),
            [false, true]
        );
    }

    #[test]
    fn eval_bare_field_by_name() {
        let (fix, registry) = optional_fixture();
        assert_eq!(
            eval_per_record(&fix, &registry, "conn[status]"),
            [true, false]
        );
    }

    #[test]
    fn eval_dotted_record_names() {
        let (mut fix, registry) = TestFixture::new();

        crate::rusty_vessel_record!(HttpReq {
            name: "http.req",
            fields: { code: u32, }
        });
        crate::rusty_vessel_record!(HttpResp {
            name: "http.resp",
            fields: { code: u32, }
        });
        crate::rusty_vessel_record!(BackendError {
            name: "backend.error",
            fields: { code: u32, }
        });
        let req = HttpReq::register(&registry).unwrap();
        let resp = HttpResp::register(&registry).unwrap();
        let err = BackendError::register(&registry).unwrap();
        req.write(&mut fix.channel, 1u32).unwrap();
        resp.write(&mut fix.channel, 200u32).unwrap();
        err.write(&mut fix.channel, 503u32).unwrap();

        assert_eq!(
            eval_per_record(&fix, &registry, "http.req"),
            [true, false, false]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "http.*"),
            [true, true, false]
        );
        assert_eq!(
            eval_per_record(&fix, &registry, "*.error"),
            [false, false, true]
        );
        // Case-insensitive like any other record name.
        assert_eq!(
            eval_per_record(&fix, &registry, "HTTP.Resp[code] == 200"),
            [false, true, false]
        );
    }

    #[test]
    fn invalid_regex_reported_once_per_match() {
        // The pattern is compiled once per tag match, before expansion,
        // so a glob over several types yields one diagnostic, not one
        // per type; and a valid pattern compiles to one leaf per type.
        let (_fix, registry) = TestFixture::new();
        for n in ["aaa1", "aaa2", "aaa3"] {
            registry
                .register(RecordSpec::new(n).format("%u32:value"))
                .unwrap();
        }
        let err = compose_err("aaa*[value] ~ '('", &registry);
        assert_eq!(err.render_plain().matches("bad regex").count(), 1);
        let cq = compose_ok("aaa*[value] ~ '^1'", &registry);
        assert_eq!(cq.leaves.len(), 3);
    }

    #[test]
    fn bare_field_unknown_name_is_diagnostic() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("test").format("%u32:value"))
            .unwrap();
        let err = compose_err("test[nonexistent]", &registry);
        assert!(err.render_plain().contains("unknown field"));
    }

    #[test]
    fn bare_subfield_on_text_record_requires_subfield() {
        let (mut fix, registry) = TestFixture::new();

        crate::rusty_vessel_record!(ReqLine {
            name: "reqline",
            fields: { line: t, }
        });
        let line = ReqLine::register(&registry).unwrap();
        line.write(&mut fix.channel, "", "", "GET /index.html")
            .unwrap();
        line.write(&mut fix.channel, "", "", "GET").unwrap();

        assert_eq!(
            eval_per_record(&fix, &registry, "reqline[2]"),
            [true, false]
        );
    }

    #[test]
    fn display_bare_field_presence() {
        let (_fix, registry) = optional_fixture();
        let cq = compose_ok("conn[status]", &registry);
        let output = format!("{}", cq.display(&registry));
        assert!(output.contains("present"), "got:\n{output}");
    }

    // -----------------------------------------------------------------
    // matches_record: single-record predicate with caller-supplied context
    // -----------------------------------------------------------------

    #[test]
    fn matches_record_plain_leaf() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("requrl").format("%t:f0"))
            .unwrap();
        write_text_record(&mut fix.channel, m.schema.id, b"", b"", b"/index.html");
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        assert!(
            compose_ok("requrl eq '/index.html'", &registry)
                .matches_record(&record, TxnCtx::new(fix.xid, 0))
        );
        assert!(
            !compose_ok("requrl eq '/other'", &registry)
                .matches_record(&record, TxnCtx::new(fix.xid, 0))
        );
    }

    #[test]
    fn matches_record_vxid_resolves_against_context() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("requrl").format("%t:f0"))
            .unwrap();
        write_text_record(&mut fix.channel, m.schema.id, b"", b"", b"/x");
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        let cq = compose_ok("vxid == 100", &registry);
        // Present context that matches / does not match.
        assert!(cq.matches_record(&record, TxnCtx::new(Xid::new(100), 0)));
        assert!(!cq.matches_record(&record, TxnCtx::new(Xid::new(200), 0)));
        // Absent context: the vxid comparison cannot be satisfied.
        assert!(!cq.matches_record(&record, TxnCtx::new(None, 0)));
    }

    #[test]
    fn matches_record_absent_xid_only_affects_vxid_terms() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("requrl").format("%t:f0"))
            .unwrap();
        write_text_record(&mut fix.channel, m.schema.id, b"", b"", b"/x");
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // A query with no vxid term evaluates normally with no context.
        assert!(
            compose_ok("requrl eq '/x'", &registry).matches_record(&record, TxnCtx::new(None, 0))
        );
        // The vxid disjunct just contributes false; the leaf still decides.
        assert!(
            compose_ok("requrl eq '/x' or vxid == 100", &registry)
                .matches_record(&record, TxnCtx::new(None, 0))
        );
        assert!(
            !compose_ok("requrl eq '/nope' or vxid == 100", &registry)
                .matches_record(&record, TxnCtx::new(None, 0))
        );
    }

    #[test]
    fn matches_record_level_filter_uses_supplied_level() {
        let (mut fix, registry) = TestFixture::new();
        let m = registry
            .register(RecordSpec::new("requrl").format("%t:f0"))
            .unwrap();
        write_text_record(&mut fix.channel, m.schema.id, b"", b"", b"/x");
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // `{2+}` requires the supplied level to be >= 2.
        let cq = compose_ok("{2+}requrl", &registry);
        assert!(!cq.matches_record(&record, TxnCtx::new(fix.xid, 0)));
        assert!(!cq.matches_record(&record, TxnCtx::new(fix.xid, 1)));
        assert!(cq.matches_record(&record, TxnCtx::new(fix.xid, 2)));
        assert!(cq.matches_record(&record, TxnCtx::new(fix.xid, 3)));
    }

    #[test]
    fn matches_record_cross_record_and_is_unsatisfiable() {
        let (mut fix, registry) = TestFixture::new();
        let requrl = registry
            .register(RecordSpec::new("requrl").format("%t:f0"))
            .unwrap();
        registry
            .register(RecordSpec::new("resp").format("%t:f0"))
            .unwrap();
        write_text_record(&mut fix.channel, requrl.schema.id, b"", b"", b"/x");
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // `requrl and resp` names two record types; a single record can be
        // only one, so the conjunction can never hold.
        assert!(
            !compose_ok("requrl and resp", &registry)
                .matches_record(&record, TxnCtx::new(fix.xid, 0))
        );
        // The disjunction, by contrast, matches on the record's own type.
        assert!(
            compose_ok("requrl or resp", &registry)
                .matches_record(&record, TxnCtx::new(fix.xid, 0))
        );
    }

    #[test]
    fn matches_record_not_of_absent_type_is_true() {
        let (mut fix, registry) = TestFixture::new();
        let requrl = registry
            .register(RecordSpec::new("requrl").format("%t:f0"))
            .unwrap();
        registry
            .register(RecordSpec::new("resp").format("%t:f0"))
            .unwrap();
        write_text_record(&mut fix.channel, requrl.schema.id, b"", b"", b"/x");
        let mut chain = fix.channel.head().into_cursor();
        let record = chain.next_record().unwrap();

        // The record is a `requrl`, so it is not a `resp`.
        assert!(compose_ok("not resp", &registry).matches_record(&record, TxnCtx::new(fix.xid, 0)));
        assert!(
            !compose_ok("not requrl", &registry).matches_record(&record, TxnCtx::new(fix.xid, 0))
        );
    }

    #[test]
    fn regex_size_is_bounded() {
        let (_fix, registry) = TestFixture::new();
        registry
            .register(RecordSpec::new("txt").format("%s:s"))
            .unwrap();
        let alternatives = (0..100)
            .map(|i| format!("/section{i}/page{i}.html"))
            .collect::<Vec<_>>()
            .join("|");
        for pattern in [
            r"\\w+@\\w+\\.\\w+",
            r"^/api/v\\d+/users/\\d+$",
            "^[0-9A-Za-z_]{1,255}$",
            &alternatives,
        ] {
            compose_ok(&format!("txt[s] ~ '{pattern}'"), &registry);
        }
        for pattern in ["(?:[a-z]{0,100}){20}[0-9]", r"^\\w{1,255}$"] {
            let err = compose_err(&format!("txt[s] ~ '{pattern}'"), &registry).render_plain();
            assert!(err.contains("is too large"), "{err}");
        }
    }

    #[test]
    fn predicate_chains_are_flat() {
        let (_fix, registry) = TestFixture::new();
        for op in ["and", "or"] {
            let query = vec!["xid > 5"; 500].join(&format!(" {op} "));
            assert_eq!(compose_ok(&query, &registry).predicate.height(), 2);
        }
        let mixed = compose_ok("xid > 1 and (xid > 2 and xid > 3) or xid > 4", &registry);
        assert_eq!(mixed.predicate.height(), 3);
    }

    #[test]
    fn nesting_across_joined_sources_is_bounded() {
        use super::super::QueryExpr;
        let (_fix, registry) = TestFixture::new();
        // The leaf alone is as deep as the parser allows.
        let nested = |levels: usize| {
            (0..levels).fold(QueryExpr::from(format!("{}*", "!".repeat(64))), |e, _| {
                e.not()
            })
        };
        // 64 in the text, the `*` itself, and the rest around them.
        let fits = MAX_PREDICATE_HEIGHT - 65;
        assert!(super::super::compile(nested(fits), &registry).is_ok());
        let Err(err) = super::super::compile(nested(fits + 1), &registry) else {
            panic!("compiled");
        };
        let err = err.render_plain();
        assert!(err.contains("nests too deeply"), "{err}");
    }
}
