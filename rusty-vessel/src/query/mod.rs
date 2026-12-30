// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

mod compiled;
pub mod diagnostic;
mod matcher;
pub mod parser;

#[cfg(test)]
mod tests_errors;

pub use compiled::{CompiledQuery, CompiledQueryDisplay, TxnCtx};
pub use diagnostic::{CompileError, Diagnostic, LabelInfo, SourceEntry, SourceId, Span};

/// Why a record type a glob matched dropped out of the expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipKind {
    /// The type has nothing to apply the match to: no such field, no
    /// prefix field, a text record under a named selector.
    Absent,
    /// The type has the field, but the operator, operand or prefix
    /// token does not apply to it.
    Unfit,
}

/// A record type a glob matched but the match does not fit, dropped
/// from the expansion when the query was compiled. The query still
/// compiled against the types the match does fit; this records what it
/// will never match, for the client to present as it sees fit.
#[derive(Debug, Clone)]
pub struct SkippedType {
    /// The pattern that matched the type.
    pub pattern: Span,
    pub id: crate::format::RecordId,
    pub name: String,
    pub kind: SkipKind,
    /// One line saying why, in the compiler's words.
    pub detail: String,
}
#[cfg(test)]
pub(crate) use matcher::MAX_QUERIES_PER_BATCH;
pub(crate) use matcher::{EvalSet, QueryRef};
pub use parser::ParserOptions;

use std::sync::Arc;

use std::cell::Cell;

use serde::{Deserialize, Serialize};

use crate::registry::SchemaRegistry;

/// Composable query expression. A `Leaf` is a raw source fragment tagged
/// with a human-readable `source_name` used for diagnostic labels; the
/// other variants compose fragments with logical operators. Build via
/// [`QueryExpr::leaf`] (see for usage examples).
///
/// This is the input to [`compile`] and the wire-protocol query payload.
/// Its identity sits in this module - the `protocol` module just
/// envelopes it for transport.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum QueryExpr {
    Leaf {
        source_name: String,
        text: String,
    },
    And(
        #[serde(deserialize_with = "deserialize_operand")] Box<QueryExpr>,
        #[serde(deserialize_with = "deserialize_operand")] Box<QueryExpr>,
    ),
    Or(
        #[serde(deserialize_with = "deserialize_operand")] Box<QueryExpr>,
        #[serde(deserialize_with = "deserialize_operand")] Box<QueryExpr>,
    ),
    Not(#[serde(deserialize_with = "deserialize_operand")] Box<QueryExpr>),
}

/// Maximum levels of operators in a received [`QueryExpr`]. Decoding one
/// recurses, so a bound applied to the decoded expression comes too
/// late to protect the stack. Above what [`compile`] accepts, so that
/// an expression somewhat too deep gets the compiler's diagnostic.
const MAX_RECEIVED_DEPTH: u32 = 256;

fn deserialize_operand<'de, D>(deserializer: D) -> Result<Box<QueryExpr>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    thread_local! {
        static DEPTH: Cell<u32> = const { Cell::new(0) };
    }
    struct Level;
    impl Drop for Level {
        fn drop(&mut self) {
            DEPTH.set(DEPTH.get() - 1);
        }
    }

    DEPTH.set(DEPTH.get() + 1);
    let _level = Level;
    if DEPTH.get() > MAX_RECEIVED_DEPTH {
        return Err(serde::de::Error::custom(format_args!(
            "query expression nests more than {MAX_RECEIVED_DEPTH} levels deep"
        )));
    }
    Box::deserialize(deserializer)
}

impl QueryExpr {
    /// Build a single-leaf expression. The `source_name` is a
    /// human-readable label (e.g. a CLI flag like `"--query"`) that
    /// appears as a header in rendered diagnostics; `text` is the raw
    /// query source.
    ///
    /// # Building queries
    ///
    /// ```ignore
    /// use rusty_vessel::client::QueryExpr;
    ///
    /// // Single query, single source - `&str` / `String` convert via
    /// // `Into<QueryExpr>` with `source_name = "<input>"`.
    /// let expr: QueryExpr = "tag eq val".into();
    ///
    /// // Two named sources combined with AND.
    /// let expr = QueryExpr::leaf("--query", "tag eq val")
    ///     .and(QueryExpr::leaf("--filter", "x > 5"));
    ///
    /// // Negate.
    /// let expr = QueryExpr::leaf("--query", "tag eq val").not();
    /// ```
    ///
    /// For multi-leaf expressions, supply a distinct `source_name` per
    /// leaf so diagnostic headers identify each fragment unambiguously.
    pub fn leaf(source_name: impl Into<String>, text: impl Into<String>) -> Self {
        Self::Leaf {
            source_name: source_name.into(),
            text: text.into(),
        }
    }

    /// Combine self with another expression using logical AND.
    pub fn and(self, other: impl Into<QueryExpr>) -> Self {
        Self::And(Box::new(self), Box::new(other.into()))
    }

    /// Combine self with another expression using logical OR.
    pub fn or(self, other: impl Into<QueryExpr>) -> Self {
        Self::Or(Box::new(self), Box::new(other.into()))
    }

    /// Negate this expression.
    #[allow(clippy::should_implement_trait)]
    pub fn not(self) -> Self {
        Self::Not(Box::new(self))
    }

    /// The expression as text: its leaves' text joined by `and`, `or`
    /// and `not`, with parentheses, and without the leaves' source
    /// names.
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Leaf { text, .. } => text.clone(),
            Self::And(a, b) => format!("({}) and ({})", a.text(), b.text()),
            Self::Or(a, b) => format!("({}) or ({})", a.text(), b.text()),
            Self::Not(a) => format!("not ({})", a.text()),
        }
    }
}

impl From<&str> for QueryExpr {
    fn from(s: &str) -> Self {
        Self::leaf("<input>", s)
    }
}

impl From<String> for QueryExpr {
    fn from(s: String) -> Self {
        Self::leaf("<input>", s)
    }
}

/// A query expression that can be evaluated against log entries.
///
/// Expressions are built from matches (tag or xid), combined with logical operators.
/// Multiple expressions separated by whitespace are implicitly joined with OR.
#[derive(Debug, Clone)]
pub enum Expression {
    /// Matches all log entries (default for empty queries).
    MatchAll,
    /// Matches log entries based on tag criteria.
    MatchTag(Box<TagMatch>),
    /// Matches log entries based on transaction ID (xid) criteria.
    MatchXid(XidMatch),
    /// Negates the result of the inner expression.
    Not(Box<Expression>),
    /// Both expressions must match (logical AND).
    And(Box<Expression>, Box<Expression>),
    /// Either expression must match (logical OR).
    Or(Box<Expression>, Box<Expression>),
}

#[derive(Debug, Clone)]
pub struct TagExpression {
    /// Comparison operator to use.
    pub operator: TagOperator,
    /// Value to compare against.
    pub operand: TagOperand,
    /// Source span covering just the operator token.
    pub operator_span: Span,
}

/// A pattern for matching tag (record type) names.
#[derive(Debug, Clone)]
pub enum TagPattern {
    /// Exact name match (case-insensitive).
    Exact { value: String, span: Span },
    /// Glob: name characters with `*` standing for any run of
    /// characters, anywhere and any number of times (`Beresp*`,
    /// `*Error`, `http.*.header`). Holds at least one `*` and at least
    /// one other character; runs of `*` are collapsed by the parser.
    Glob { value: String, span: Span },
    /// Wildcard: `"*"` matches all names.
    Wildcard { span: Span },
}

impl TagPattern {
    /// Test if a record type name matches this pattern (case-insensitive).
    pub fn matches(&self, name: &str) -> bool {
        match self {
            TagPattern::Exact { value, .. } => value.eq_ignore_ascii_case(name),
            TagPattern::Glob { value, .. } => crate::glob::matches(value, name),
            TagPattern::Wildcard { .. } => true,
        }
    }

    /// Source span covering this pattern token.
    pub fn span(&self) -> Span {
        match self {
            TagPattern::Exact { span, .. }
            | TagPattern::Glob { span, .. }
            | TagPattern::Wildcard { span } => *span,
        }
    }
}

/// A match expression that filters log entries by tag and value.
#[derive(Debug, Clone)]
pub struct TagMatch {
    /// Optional hierarchical level filter.
    pub level: Option<TagLevel>,
    /// Tag patterns to match against (comma-separated taglist with globs).
    pub patterns: Vec<TagPattern>,
    /// Optional prefix/namespace for the tag.
    pub prefix: Option<String>,
    /// Optional tag field selector
    pub field: Option<TagField>,
    /// Optional match expression to apply to the selected tag.
    pub expression: Option<TagExpression>,
    /// Source span covering the comma-separated taglist.
    pub tag_list_span: Span,
    /// Source span covering the `:prefix` region, if any.
    pub prefix_span: Option<Span>,
}

/// Hierarchical level specification for filtering log entries.
#[derive(Debug, Clone)]
pub struct TagLevel {
    /// The hierarchical level number.
    pub level: u32,
    /// Whether to match exactly, or include higher/lower levels.
    pub scope: TagLevelScope,
    /// Source span covering the `{N[+-]}` region.
    pub span: Span,
}

/// Scope specification for hierarchical level filtering.
#[derive(Debug, Clone)]
pub enum TagLevelScope {
    /// Match only the exact level specified (e.g., `{2}`).
    Exact,
    /// Match the specified level or higher (e.g., `{2+}`).
    OrHigher,
    /// Match the specified level or lower (e.g., `{2-}`).
    OrLower,
}

#[derive(Debug, Clone)]
pub enum TagField {
    Number {
        index: u32,
        span: Span,
    },
    Name {
        value: String,
        span: Span,
    },
    /// `@`-sigil record-metadata selector (`[@time]`, `[@delta]`). The
    /// name resolves against the fixed meta-field set at compile time.
    Meta {
        value: String,
        span: Span,
    },
}

impl TagField {
    /// Source span covering the `[...]` selector region.
    pub fn span(&self) -> Span {
        match self {
            TagField::Number { span, .. }
            | TagField::Name { span, .. }
            | TagField::Meta { span, .. } => *span,
        }
    }
}

/// The fixed set of record-metadata selectors a [`TagField::Meta`] resolves
/// against.
///
/// The descriptive accessors carry the wording every consumer needs, so the
/// set is written down once. The compiler's unknown-selector diagnostic and
/// the schema help text both enumerate [`MetaField::ALL`], which means a
/// meta-field added here reaches both without either being edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaField {
    /// Absolute wall-clock record timestamp.
    Time,
    /// Record offset from the transaction anchor.
    Delta,
}

impl MetaField {
    /// Every meta-field, in the order a listing should present them.
    pub const ALL: &'static [MetaField] = &[MetaField::Time, MetaField::Delta];

    /// Resolve a selector name, given without the `@` sigil.
    pub fn resolve(name: &str) -> Option<MetaField> {
        Self::ALL
            .iter()
            .copied()
            .find(|f| f.name().eq_ignore_ascii_case(name))
    }

    /// The selector name, without the `@` sigil.
    pub fn name(&self) -> &'static str {
        match self {
            MetaField::Time => "time",
            MetaField::Delta => "delta",
        }
    }

    /// One-line summary of the metadata addressed.
    pub fn summary(&self) -> &'static str {
        match self {
            MetaField::Time => "wall-clock record timestamp",
            MetaField::Delta => "offset from transaction start",
        }
    }

    /// What an operand may be, phrased to follow "expected".
    pub fn operand(&self) -> &'static str {
        match self {
            MetaField::Time => "an ISO-8601 timestamp or epoch seconds",
            MetaField::Delta => "seconds as an integer or float",
        }
    }

    /// A caveat about the operand form worth stating alongside it.
    pub fn operand_note(&self) -> Option<&'static str> {
        match self {
            MetaField::Time => {
                Some("e.g. \"2026-07-23T10:15:00Z\"; stamps without an offset are read as UTC")
            }
            MetaField::Delta => None,
        }
    }

    /// Whether a comparison needs transaction context to be meaningful.
    /// Without one, `[@delta]` has no anchor to measure from.
    pub fn needs_context(&self) -> bool {
        match self {
            MetaField::Time => false,
            MetaField::Delta => true,
        }
    }
}

/// Comparison operators for matching tag values.
#[derive(Debug, Clone)]
pub enum TagOperator {
    /// Numeric equality (`==`).
    Equal,
    /// Numeric inequality (`!=`).
    NotEqual,
    /// Numeric less than (`<`).
    LessThan,
    /// Numeric less than or equal (`<=`).
    LessThanOrEqual,
    /// Numeric greater than (`>`).
    GreaterThan,
    /// Numeric greater than or equal (`>=`).
    GreaterThanOrEqual,
    /// String equality (case-sensitive, `eq` or `EQ`).
    StringEqual,
    /// String inequality (case-sensitive, `ne` or `NE`).
    StringNotEqual,
    /// Regular expression match (`~`).
    RegExMatch,
    /// Regular expression non-match (`!~`).
    RegExNotMatch,
}

/// A value operand that can be compared against tag values.
///
/// Operands are always parsed as strings, but may also be interpreted as
/// integers or floats if the string can be successfully parsed as such.
/// This allows operators to perform type-appropriate comparisons.
#[derive(Debug, Clone)]
pub struct TagOperand {
    /// The raw string value.
    pub string: String,
    /// Parsed integer value if the string represents a valid i128. The
    /// width is `i128` rather than `i64` so one type spans every integer
    /// field: a `u64` above `i64::MAX` and a negative `i64` both land in
    /// it exactly, and the compiler narrows per field type.
    pub integer: Option<i128>,
    /// Parsed floating-point value if the string represents a valid f64.
    pub float: Option<f64>,
    /// Source span covering the operand literal.
    pub span: Span,
}

/// A match expression that filters log entries by transaction ID (xid).
#[derive(Debug, Clone)]
pub struct XidMatch {
    /// Comparison operator to use.
    pub operator: XidOperator,
    /// Transaction ID value to compare against.
    pub integer: u64,
    /// Source span covering the operator token.
    pub operator_span: Span,
    /// Source span covering the operand integer literal.
    pub operand_span: Span,
}

/// Comparison operators for matching XID values.
#[derive(Debug, Clone)]
pub enum XidOperator {
    /// Numeric equality (`==`).
    Equal,
    /// Numeric inequality (`!=`).
    NotEqual,
    /// Numeric less than (`<`).
    LessThan,
    /// Numeric less than or equal (`<=`).
    LessThanOrEqual,
    /// Numeric greater than (`>`).
    GreaterThan,
    /// Numeric greater than or equal (`>=`).
    GreaterThanOrEqual,
}

/// Parse every leaf of `expr`, tag each leaf's spans with a per-leaf
/// `source_id`, and compile against `store`. Returns `Ok(CompiledQuery)`
/// on success, or `Err(CompileError)` carrying the source list and every
/// parse- or compile-time diagnostic that surfaced.
///
/// Each `Leaf` is parsed in its own source context (source_id assigned in
/// traversal order) so error diagnostics reference exactly the fragment
/// the user wrote, not a composed concatenation the user never saw.
/// Parse failures across different leaves are accumulated so the client
/// sees every broken fragment in one round-trip.
///
/// Accepts anything convertible into `QueryExpr`, including bare `&str` /
/// `String` which wrap into `QueryExpr::Leaf { source_name: "<input>",
/// text }` - that lets test and single-source callers write
/// `compile("tag eq val", &store)` without any tree-building ceremony.
pub fn compile(
    expr: impl Into<QueryExpr>,
    store: &dyn SchemaRegistry,
) -> Result<CompiledQuery, CompileError> {
    compile_with(expr, store, CompileOptions::default())
}

/// The options that shape how a query compiles: the subset of a
/// `QueryOptions` the compiler reads, as opposed to the ones that shape
/// delivery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompileOptions {
    /// Hold every record type a glob selects to the match as if it were
    /// named exactly: a type the match does not fit is an error rather
    /// than a skip.
    pub strict_globs: bool,
    /// Compare strings and match regexes case-insensitively: `eq` and
    /// `ne` fold ASCII case, `~` and `!~` fold Unicode case.
    pub caseless: bool,
}

impl From<&crate::protocol::QueryOptions> for CompileOptions {
    fn from(o: &crate::protocol::QueryOptions) -> Self {
        Self {
            strict_globs: o.strict_globs,
            caseless: o.caseless,
        }
    }
}

/// [`compile`] under `options`.
pub fn compile_with(
    expr: impl Into<QueryExpr>,
    store: &dyn SchemaRegistry,
    options: CompileOptions,
) -> Result<CompiledQuery, CompileError> {
    let mut sources: Vec<SourceEntry> = Vec::new();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();

    let parsed = walk(expr.into(), &mut sources, &mut diagnostics);
    if !diagnostics.is_empty() {
        return Err(CompileError::new(sources, diagnostics));
    }

    let expression = parsed.expect("no diagnostics implies parse succeeded");
    let compiled = CompiledQuery::new(
        sources.clone(),
        expression,
        store,
        options,
        &mut diagnostics,
    );

    if !diagnostics.is_empty() {
        return Err(CompileError::new(sources, diagnostics));
    }

    Ok(compiled)
}

fn walk(
    expr: QueryExpr,
    sources: &mut Vec<SourceEntry>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Expression> {
    match expr {
        QueryExpr::Leaf { source_name, text } => {
            let source_id = sources.len() as SourceId;
            sources.push(SourceEntry {
                text: Arc::from(text.as_str()),
                display_name: source_name,
            });
            match parser::parse(&text, source_id, Default::default()) {
                Ok(parsed) => Some(parsed),
                Err(err) => {
                    diagnostics.extend(err.diagnostics);
                    None
                }
            }
        }
        QueryExpr::And(l, r) => {
            // Walk both sides even if one fails, so diagnostics from each
            // leaf surface together.
            let le = walk(*l, sources, diagnostics);
            let re = walk(*r, sources, diagnostics);
            match (le, re) {
                (Some(a), Some(b)) => Some(Expression::And(Box::new(a), Box::new(b))),
                _ => None,
            }
        }
        QueryExpr::Or(l, r) => {
            let le = walk(*l, sources, diagnostics);
            let re = walk(*r, sources, diagnostics);
            match (le, re) {
                (Some(a), Some(b)) => Some(Expression::Or(Box::new(a), Box::new(b))),
                _ => None,
            }
        }
        QueryExpr::Not(inner) => {
            let ie = walk(*inner, sources, diagnostics);
            ie.map(|e| Expression::Not(Box::new(e)))
        }
    }
}

/// Parse a query string into an expression tree. Helper function used by
/// tests that need the raw AST.
#[cfg(test)]
pub(crate) fn test_parse(input: &str) -> Result<Expression, CompileError> {
    parser::parse(input, 0, ParserOptions::default())
}

#[cfg(test)]
mod tests {

    use super::*;
    use insta::assert_debug_snapshot;

    fn parse_ok(input: &str) {
        test_parse(input).unwrap_or_else(|e| panic!("Parse failure for '{input}': {e}"));
    }

    fn parse_err(input: &str) {
        if test_parse(input).is_ok() {
            panic!("Parse succeeded for '{input}' but expected error");
        }
    }

    #[test]
    fn nesting_is_limited_to_max_depth() {
        let parens = |n: usize| format!("{}*{}", "(".repeat(n), ")".repeat(n));
        let nots = |n: usize| format!("{}*", "!".repeat(n));
        let mixed = |n: usize| format!("{}*{}", "!(".repeat(n / 2), ")".repeat(n / 2));
        for deep in [&parens as &dyn Fn(usize) -> String, &nots, &mixed] {
            parse_ok(&deep(64));
            for n in [66, 1000] {
                let err = test_parse(&deep(n)).unwrap_err().render_plain();
                assert!(err.contains("exceeds max depth of 64"), "{err}");
            }
        }
        parse_err(&parens(65));
        parse_err(&nots(65));
        // Only what nests counts, not how much of it there is.
        parse_ok(&vec![parens(64); 5].join(" and "));
        parse_ok(&vec![nots(64); 5].join("\n"));
    }

    #[test]
    fn operand_integer_literals_carry_a_radix() {
        use parser::parse_integer_literal as p;
        // The same value in every accepted spelling.
        assert_eq!(p("255"), Some(255));
        assert_eq!(p("0xff"), Some(255));
        assert_eq!(p("0XFF"), Some(255));
        assert_eq!(p("0o377"), Some(255));
        assert_eq!(p("0b11111111"), Some(255));
        assert_eq!(p("-0x10"), Some(-16));
        assert_eq!(p("+0x10"), Some(16));
        // The u64 range hex exists to express.
        assert_eq!(p("0xffffffffffffffff"), Some(u64::MAX as i128));
    }

    #[test]
    fn operand_non_integer_literals_are_rejected() {
        use parser::parse_integer_literal as p;
        assert_eq!(p("0x"), None, "prefix with no digits");
        assert_eq!(p("0xg"), None, "not a hex digit");
        assert_eq!(p("0b12"), None, "not a binary digit");
        assert_eq!(p("0o8"), None, "not an octal digit");
        assert_eq!(p("ff"), None, "bare hex digits need the prefix");
        assert_eq!(p("1.5"), None);
        assert_eq!(p(""), None);
    }

    #[test]
    fn operand_shape_check_outlives_the_value_parse() {
        // A literal too wide for i128 is still shaped like an integer:
        // that is how the compiler tells "out of range for this field"
        // from "not a number", instead of rounding it into a float.
        let wide = "0xffffffffffffffffffffffffffffffffff";
        assert!(parser::is_integer_literal(wide));
        assert_eq!(parser::parse_integer_literal(wide), None);
        assert!(!parser::is_integer_literal("1.5"));
    }

    #[test]
    fn meta_field_names_resolve_and_are_unique() {
        for f in MetaField::ALL {
            assert_eq!(MetaField::resolve(f.name()), Some(*f), "{}", f.name());
            assert_eq!(
                MetaField::resolve(&f.name().to_uppercase()),
                Some(*f),
                "{} is case-sensitive",
                f.name()
            );
            assert!(!f.summary().is_empty() && !f.operand().is_empty());
        }
        assert_eq!(MetaField::resolve("bogus"), None);

        // `resolve` scans in order, so a duplicate name would silently shadow
        // the later field rather than being rejected anywhere.
        let mut names: Vec<&str> = MetaField::ALL.iter().map(|f| f.name()).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "two meta-fields share a name");
    }

    /// Parse a single tag match and return its `(prefix, operand)` pair.
    fn prefix_and_operand(input: &str) -> (Option<String>, String) {
        match test_parse(input) {
            Ok(Expression::MatchTag(tm)) => (
                tm.prefix,
                tm.expression
                    .map(|e| e.operand.string)
                    .unwrap_or_else(|| panic!("no comparison in '{input}'")),
            ),
            Ok(other) => panic!("expected a single tag match for '{input}', got {other:?}"),
            Err(e) => panic!("Parse failure for '{input}': {e}"),
        }
    }

    #[test]
    fn unquoted_operand_runs_to_a_delimiter() {
        // Anything short of whitespace or a structural character is operand
        // text: addresses, CIDR blocks, host:port, media types, ISO-8601
        // stamps, URL paths with a query string, glued comparison-looking
        // text and non-ASCII.
        for (input, want) in [
            ("addr eq ::1", "::1"),
            ("addr eq 2001:db8::1", "2001:db8::1"),
            ("addr eq 10.0.0.0/8", "10.0.0.0/8"),
            ("host eq example.com:8080", "example.com:8080"),
            ("ctype eq text/html", "text/html"),
            (
                "tag[@time] > 2026-09-25T10:00:00+02:00",
                "2026-09-25T10:00:00+02:00",
            ),
            ("url eq /index.html?a=1", "/index.html?a=1"),
            ("url ~ ^/api/.*$", "^/api/.*$"),
            ("tag eq foo==5", "foo==5"),
            ("tag eq caf\u{e9}", "caf\u{e9}"),
        ] {
            assert_eq!(prefix_and_operand(input).1, want, "{input}");
        }
    }

    #[test]
    fn unquoted_operand_stops_at_delimiters() {
        // The run is greedy with no lookahead, so the connectives, `)`,
        // comments and line continuations must keep splitting the query.
        for input in [
            "addr eq ::1&&tag eq x",
            "addr eq ::1&& tag eq x",
            "addr eq ::1||tag eq x",
            "(addr eq ::1)",
            "addr eq ::1#comment",
            "addr eq ::1\\\n&& tag eq x",
        ] {
            parse_ok(input);
        }
        assert!(matches!(
            test_parse("addr eq ::1&&tag eq x"),
            Ok(Expression::And(..))
        ));
        assert!(matches!(
            test_parse("addr eq ::1\\\n and tag eq x"),
            Ok(Expression::And(..))
        ));
        // A lone `&` or `|` is excluded as a character, not as a pair, so
        // the parser never needs lookahead; a stray quote is a typo.
        parse_err("url eq a&b");
        parse_err("url eq a|b");
        parse_err("url eq foo\"bar");
        parse_err("url eq foo'bar");
    }

    #[test]
    fn unquoted_prefix_keeps_an_allow_list() {
        // A prefix is followed by a selector or an operator, so it cannot
        // share the operand's complement grammar.
        assert_eq!(
            prefix_and_operand("resp:content-type eq text/html"),
            (Some("content-type".into()), "text/html".into())
        );
        assert_eq!(
            prefix_and_operand("resp:x-y.z*[name] eq x"),
            (Some("x-y.z*".into()), "x".into())
        );
        assert_eq!(
            prefix_and_operand("resp:pfx==5"),
            (Some("pfx".into()), "5".into())
        );
        assert_eq!(
            prefix_and_operand("resp:pfx~x"),
            (Some("pfx".into()), "x".into())
        );
        parse_err("resp:a?b eq x");
        parse_err("resp:a=b eq x");
        // `:` and `/` are operand characters only; nothing real needs them
        // in a prefix and they are the wiggle room for future syntax.
        parse_err("resp:a:b eq x");
        parse_err("resp:a/b eq x");
    }

    #[test]
    fn test_valid_expressions() {
        // Check the operators
        parse_ok("tag eq val");
        parse_ok("tag EQ val");
        parse_ok("tag eQ val");
        parse_ok("tag Eq val");
        parse_ok("tag ne val");
        parse_ok("tag == 0");
        parse_ok("tag != 0");
        parse_ok("tag > 0");
        parse_ok("tag >= 0");
        parse_ok("tag >= 0.");
        parse_ok("tag < 0");
        parse_ok("tag <= 0");

        // Check start or end of query whitespace
        parse_ok(" \t tag <= 0");
        parse_ok("tag <= 0 \t ");
        parse_ok(" \t tag <= 0 \t ");

        // Check quotes
        parse_ok(r#"tag eq "val""#);
        parse_ok(r#"tag eq 'val'"#);
        parse_ok(r#"tag eq "val\n\t\r\f\\\"""#);

        // Check level
        parse_ok("{2}tag eq val");
        parse_ok("{2+}tag eq val");
        parse_ok("{2-}tag eq val");
        // Optional inline whitespace inside the braces is allowed.
        parse_ok("{ 2}tag eq val");
        parse_ok("{2 }tag eq val");
        parse_ok("{ 2 }tag eq val");
        parse_ok("{ 2+ }tag eq val");

        // Check prefix
        parse_ok("tag:asdf eq val");
        parse_ok(r#"tag:"prefix fixpre" eq val"#);

        // Check field
        parse_ok("tag[0] eq val");
        parse_ok("tag[1] eq val");
        parse_ok("tag[fieldname] eq val");
        parse_ok("tag[f1] eq val");

        // Check meta-field selectors
        parse_ok("tag[@time] > 0");
        parse_ok("tag[@delta] > 1.5");
        parse_ok("tag[ @delta ] > 1");
        parse_ok("*[@delta] > 2.0");
        parse_ok(r#"tag[@time] >= "2026-07-23T10:15:00Z""#);
        // Optional inline whitespace inside the brackets is allowed.
        parse_ok("tag[ 0 ] eq val");
        parse_ok("tag[ fieldname ] eq val");
        // Underscores anywhere in a field name (the Rust-idiomatic form).
        parse_ok("tag[status_code] == 200");
        parse_ok("tag[bytes_sent] == 1024");
        parse_ok("tag[_private] eq val");
        parse_ok("tag[a_b_c_d] eq val");

        // Underscores in the taglist (record-name) position.
        parse_ok("http_request eq val");
        parse_ok("http_request[url] eq val");
        parse_ok("_record_registry eq val");
        parse_ok("foo_*");
        parse_ok("*_bar");

        // Check full tag
        parse_ok("{1+}RxHdr:TTL[2]");

        // Check empty query
        parse_ok("");
        parse_ok("          ");

        // Check combinators
        parse_ok("tag eq val or tag2 eq val");
        parse_ok("tag eq val and tag2 eq val");

        // Check xid match
        parse_ok("xid == 123");
        parse_ok("vxid == 123");
    }

    #[test]
    fn test_invalid_expressions() {
        // Check invalid operator
        parse_err("tag is val");

        // Check level error
        parse_err("{1234567890123}tag eq val");
        // Whitespace between the number and its scope marker is still forbidden
        // - they form a single semantic unit.
        parse_err("{2 -}tag eq val");

        // Check quote error
        parse_err(r#"tag eq "val'"#);
        parse_err(r#"tag eq "val\""#);

        // Check field error
        parse_err("tag[1234567890123456789012345678] eq val");
        parse_err("tag[ ] eq val");
        parse_err("tag[ ]");
        parse_err("tag[1f]");

        // Check meta-field errors
        parse_err("tag[@] > 0");
        parse_err("tag[@1] > 0");

        // Check prefix whitespace error
        parse_err("tag: asdf eq val");
        parse_err(r#"tag: "prefix fixpre" eq val"#);

        // Check xid error
        parse_err("v xid == 123");
    }

    #[test]
    fn test_structure() {
        // Check empty query
        assert_debug_snapshot!(test_parse("").unwrap());

        // Check combinators
        assert_debug_snapshot!(test_parse("vxid == 2 and tag eq val or tag2 eq val").unwrap());
        assert_debug_snapshot!(test_parse("tag1 eq a and tag2 eq b and tag3 eq c").unwrap());
        assert_debug_snapshot!(test_parse("tag1 eq a or tag2 eq b or tag3 eq c").unwrap());
        assert_debug_snapshot!(test_parse("tag1 eq a or tag2 eq b and tag3 eq c").unwrap());
        assert_debug_snapshot!(test_parse("a eq 1 and b eq 2 and c eq 3 and d eq 4").unwrap());

        // Check full tag
        assert_debug_snapshot!(test_parse("{1+}RxHdr:TTL[2]").unwrap());
        assert_debug_snapshot!(test_parse("{1+}RxHdr:TTL[field]").unwrap());
    }

    #[test]
    #[should_panic(expected = "Parse failure for 'invalid syntax here'")]
    fn test_error_message_formatting_ok() {
        // This test verifies that parse_ok properly formats error messages
        parse_ok("invalid syntax here");
    }

    #[test]
    #[should_panic(expected = "Parse succeeded for 'tag eq value' but expected error")]
    fn test_error_message_formatting_err() {
        // This test verifies that parse_err properly formats error messages
        parse_err("tag eq value");
    }
}
