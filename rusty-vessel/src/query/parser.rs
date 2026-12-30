// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Chumsky-based parser for the query language.
//!
//! Errors are collected as structured [`Diagnostic`]s with targeted `help:`
//! notes for common mistakes.

use chumsky::error::{RichPattern, RichReason};
use chumsky::input::Emitter;
use chumsky::prelude::*;

use super::diagnostic::{CompileError, Diagnostic, SourceEntry, SourceId, Span};
use super::{
    Expression, TagExpression, TagField, TagLevel, TagLevelScope, TagMatch, TagOperand,
    TagOperator, TagPattern, XidMatch, XidOperator,
};

type ChumskySpan = chumsky::span::SimpleSpan;
type Rich<'a> = chumsky::error::Rich<'a, char, ChumskySpan>;
type Extra<'a> = extra::Full<Rich<'a>, extra::SimpleState<SourceId>, ()>;
type MapExtra<'a, 'b> = chumsky::input::MapExtra<'a, 'b, &'a str, Extra<'a>>;

/// Construct a `Span` in the parser's source, reading the SourceId from
/// chumsky's state.
fn tagged_span(e: &mut MapExtra<'_, '_>) -> Span {
    let chars = e.span();
    Span::in_source(chars.start, chars.end, **e.state())
}

/// Tunable parser limits.
#[derive(Debug, Clone)]
pub struct ParserOptions {
    /// Maximum depth of nested parentheses + `not` operators before the parser
    /// rejects the input. Text only: what an expression built from several
    /// fragments nests to is bounded when it compiles.
    pub max_depth: u32,
}

impl Default for ParserOptions {
    fn default() -> Self {
        Self { max_depth: 64 }
    }
}

/// Parse a query source into an [`Expression`]. All spans in the
/// returned AST, and in any parse-failure diagnostics, are tagged with
/// `source_id`.
pub(crate) fn parse(
    input: &str,
    source_id: SourceId,
    opts: ParserOptions,
) -> Result<Expression, CompileError> {
    if is_effectively_empty(input) {
        return Ok(Expression::MatchAll);
    }

    let parser = top_parser(opts.max_depth);
    let mut state = extra::SimpleState(source_id);
    let (out, errs) = parser
        .parse_with_state(input, &mut state)
        .into_output_errors();

    if !errs.is_empty() || out.is_none() {
        let diagnostics = errs
            .into_iter()
            .map(|e| rich_to_diagnostic(&e, input, source_id))
            .collect::<Vec<_>>();
        let diagnostics = if diagnostics.is_empty() {
            vec![Diagnostic::new(
                Span::in_source(0, input.len(), source_id),
                "could not parse query",
                "parse failed",
            )]
        } else {
            diagnostics
        };
        let sources = vec![SourceEntry::new("<unknown>", input)];
        return Err(CompileError::new(sources, diagnostics));
    }

    Ok(out.expect("checked above"))
}

/// Treat input as matching all when it contains only whitespace and/or
/// `#`-comments.
fn is_effectively_empty(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_str: Option<u8> = None;
    while i < bytes.len() {
        let c = bytes[i];
        match in_str {
            Some(q) => {
                if c == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if c == q {
                    in_str = None;
                }
                i += 1;
            }
            None => {
                if c == b'"' || c == b'\'' {
                    in_str = Some(c);
                    i += 1;
                } else if c == b'#' {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                } else if c.is_ascii_whitespace() {
                    i += 1;
                } else {
                    return false;
                }
            }
        }
    }
    true
}

// -----------------------------------------------------------------------------
// Whitespace and lexical helpers
// -----------------------------------------------------------------------------

/// A single unit of inline whitespace: space, tab, CR, a `\\\n` line
/// continuation, or a `#` comment consumed up to (but not including) `\n`.
fn inline_ws_unit<'a>() -> impl Parser<'a, &'a str, (), Extra<'a>> + Clone {
    let space = one_of(" \t\r").ignored();
    let line_cont = just("\\\n").ignored();
    let comment = just('#')
        .then(any().and_is(just('\n').not()).repeated())
        .ignored();
    choice((space, line_cont, comment))
}

/// Zero-or-more inline whitespace. Appropriate around symbolic tokens that
/// self-delimit (`==`, `!=`, `&&`, `(`, ...).
fn inline_ws<'a>() -> impl Parser<'a, &'a str, (), Extra<'a>> + Clone {
    inline_ws_unit().repeated().ignored()
}

/// One-or-more inline whitespace, used where a keyword follows an
/// ident-continuing token. Without this gap, `1234and` and similar would
/// silently parse as if the user had written `1234 and`.
fn word_break<'a>() -> impl Parser<'a, &'a str, (), Extra<'a>> + Clone {
    inline_ws_unit().repeated().at_least(1).ignored()
}

/// Case-insensitive keyword match with an ident-boundary check. Reads a full
/// ASCII identifier (one or more `[A-Za-z0-9_]`) starting at the current
/// position, then requires it to equal `kw` case-insensitively. The whole-ident
/// read is what provides the word boundary: `anderson` never matches `and`
/// because the ident parser greedily consumed the full word.
fn keyword_ci<'a>(kw: &'static str) -> impl Parser<'a, &'a str, (), Extra<'a>> + Clone {
    any()
        .filter(|c: &char| c.is_ascii_alphanumeric() || *c == '_')
        .repeated()
        .at_least(1)
        .to_slice()
        .try_map(move |s: &str, span: ChumskySpan| {
            if s.eq_ignore_ascii_case(kw) {
                Ok(())
            } else {
                Err(Rich::custom(span, format!("expected keyword \"{kw}\"")))
            }
        })
        .labelled(kw)
}

/// Identifier
fn ident<'a>() -> impl Parser<'a, &'a str, String, Extra<'a>> + Clone {
    let head = any().filter(|c: &char| c.is_ascii_alphabetic() || *c == '_');
    let tail = any()
        .filter(|c: &char| c.is_ascii_alphanumeric() || *c == '_')
        .repeated();
    head.then(tail.to_slice()).map(|(h, t): (char, &str)| {
        let mut s = String::with_capacity(1 + t.len());
        s.push(h);
        s.push_str(t);
        s
    })
}

// -----------------------------------------------------------------------------
// Top-level: newline-separated queries combined with implicit OR
// -----------------------------------------------------------------------------

fn top_parser<'a>(max_depth: u32) -> impl Parser<'a, &'a str, Expression, Extra<'a>> {
    let expr = expression(max_depth).map(|nested| nested.expr);

    let sep = inline_ws()
        .then(just('\n'))
        .then(inline_ws().then(just('\n')).repeated())
        .then(inline_ws())
        .ignored();

    let all_ws = choice((
        one_of(" \t\r\n").ignored(),
        just("\\\n").ignored(),
        just('#')
            .then(any().and_is(just('\n').not()).repeated())
            .ignored(),
    ))
    .repeated()
    .ignored();

    expr.separated_by(sep)
        .at_least(1)
        .collect::<Vec<_>>()
        .padded_by(all_ws)
        .then_ignore(end())
        .map(|exprs: Vec<Expression>| {
            exprs
                .into_iter()
                .reduce(|a, b| Expression::Or(Box::new(a), Box::new(b)))
                .expect("at_least(1) above")
        })
}

// -----------------------------------------------------------------------------
// Expression: or > and > not > primary
// -----------------------------------------------------------------------------

/// An expression and how many parentheses and `not` operators nest in
/// it at the deepest point. Parentheses leave no node in the tree, so
/// the count is carried next to it.
struct Nested {
    expr: Expression,
    depth: u32,
}

impl Nested {
    fn flat(expr: Expression) -> Self {
        Self { expr, depth: 0 }
    }

    /// Put one more parenthesis or `not` around the expression, which
    /// `wrap` builds. The first one beyond `max_depth` is reported, not
    /// failed on: the parser would backtrack out of a failure and
    /// report what it then expected instead. From there on nothing is
    /// built, as the parse is an error already.
    fn nest(
        self,
        span: ChumskySpan,
        emitter: &mut Emitter<Rich<'_>>,
        max_depth: u32,
        wrap: impl FnOnce(Expression) -> Expression,
    ) -> Self {
        if self.depth < max_depth {
            return Self {
                expr: wrap(self.expr),
                depth: self.depth + 1,
            };
        }
        if self.depth == max_depth {
            emitter.emit(Rich::custom(
                span,
                format!("query nesting exceeds max depth of {max_depth}"),
            ));
        }
        Self {
            expr: Expression::MatchAll,
            depth: max_depth + 1,
        }
    }

    fn join(
        self,
        rhs: Self,
        op: impl FnOnce(Box<Expression>, Box<Expression>) -> Expression,
    ) -> Self {
        Self {
            depth: self.depth.max(rhs.depth),
            expr: op(Box::new(self.expr), Box::new(rhs.expr)),
        }
    }
}

fn expression<'a>(max_depth: u32) -> impl Parser<'a, &'a str, Nested, Extra<'a>> + Clone {
    recursive(move |or| {
        let not = recursive(move |not| {
            let primary = primary_expr(or.clone(), max_depth);

            let not_kw = choice((keyword_ci("not"), just('!').ignored())).then_ignore(inline_ws());

            let neg = not_kw
                .ignore_then(not.clone())
                .validate(move |inner: Nested, e, emitter| {
                    inner.nest(e.span(), emitter, max_depth, |e| {
                        Expression::Not(Box::new(e))
                    })
                });

            // Label the whole expression atom so that when every branch fails
            // non-consuming (e.g. at EOF after a trailing infix operator), the
            // error collapses to a single "expected an expression" summary
            // instead of listing every possible expression-starter token.
            choice((neg, primary)).labelled("an expression").boxed()
        });

        // Symbolic connectives (`&&`, `||`) self-delimit and accept zero
        // whitespace before them; keyword connectives (`and`, `or`) require a
        // word break so things like `1234and B` don't silently parse as
        // `1234 and B`.
        let and_kw = choice((
            inline_ws().ignore_then(just("&&").ignored().labelled("&&")),
            word_break().ignore_then(keyword_ci("and")),
        ));
        let or_kw = choice((
            inline_ws().ignore_then(just("||").ignored().labelled("||")),
            word_break().ignore_then(keyword_ci("or")),
        ));

        let and_expr = not
            .clone()
            .foldl(
                and_kw.then_ignore(inline_ws()).ignore_then(not).repeated(),
                |lhs: Nested, rhs| lhs.join(rhs, Expression::And),
            )
            .boxed();

        and_expr
            .clone()
            .foldl(
                or_kw
                    .then_ignore(inline_ws())
                    .ignore_then(and_expr)
                    .repeated(),
                |lhs: Nested, rhs| lhs.join(rhs, Expression::Or),
            )
            .boxed()
    })
}

fn primary_expr<'a, P>(or: P, max_depth: u32) -> impl Parser<'a, &'a str, Nested, Extra<'a>> + Clone
where
    P: Parser<'a, &'a str, Nested, Extra<'a>> + Clone + 'a,
{
    let group = just('(')
        .then_ignore(inline_ws())
        .ignore_then(or)
        .then_ignore(inline_ws())
        .then_ignore(just(')').labelled("closing ')'"))
        .validate(move |inner: Nested, e, emitter| inner.nest(e.span(), emitter, max_depth, |e| e));

    // xid / vxid comparison - must be tried before the generic record form so
    // the `xid` / `vxid` identifier isn't consumed as a record tag.
    let xid = xid_match().map(|m| Nested::flat(Expression::MatchXid(m)));

    // Fall-through: record-based match (`taglist`, optional level/prefix/field,
    // optional comparison).
    let tag = tag_match().map(|m| Nested::flat(Expression::MatchTag(Box::new(m))));

    choice((group, xid, tag)).boxed()
}

// -----------------------------------------------------------------------------
// Record match: [level] taglist [:prefix] [[field]] [op operand]
// -----------------------------------------------------------------------------

fn tag_match<'a>() -> impl Parser<'a, &'a str, TagMatch, Extra<'a>> + Clone {
    tag_selection().then(tag_expression_tail().or_not()).map(
        |(mut tm, expr): (TagMatch, Option<TagExpression>)| {
            tm.expression = expr;
            tm
        },
    )
}

fn tag_selection<'a>() -> impl Parser<'a, &'a str, TagMatch, Extra<'a>> + Clone {
    level()
        .or_not()
        .then(taglist())
        .then(record_prefix().or_not())
        .then(field_index().or_not())
        .map(|(((level, patterns), prefix), field)| {
            let first = patterns
                .first()
                .expect("taglist requires at least one pattern")
                .span();
            let last = patterns
                .last()
                .expect("taglist requires at least one pattern")
                .span();
            let tag_list_span = first.join(last);
            let (prefix, prefix_span) = match prefix {
                Some((s, sp)) => (Some(s), Some(sp)),
                None => (None, None),
            };
            TagMatch {
                level,
                patterns,
                prefix,
                field,
                expression: None,
                tag_list_span,
                prefix_span,
            }
        })
}

fn level<'a>() -> impl Parser<'a, &'a str, TagLevel, Extra<'a>> + Clone {
    // Allow optional inline whitespace immediately after `{` and before `}`,
    // but NOT between the number and the `+`/`-` scope marker - those two
    // together form one semantic unit (the level spec) and splitting them
    // with whitespace would be surprising.
    just('{')
        .ignore_then(inline_ws())
        .ignore_then(text::int(10).labelled("level number"))
        .then(one_of("+-").or_not())
        .then_ignore(inline_ws())
        .then_ignore(just('}').labelled("closing '}'"))
        .try_map_with(|(num, suffix): (&str, Option<char>), e| {
            let level = num
                .parse::<u32>()
                .map_err(|_| Rich::custom(e.span(), "level number is not a valid integer"))?;
            let scope = match suffix {
                None => TagLevelScope::Exact,
                Some('+') => TagLevelScope::OrHigher,
                Some('-') => TagLevelScope::OrLower,
                _ => unreachable!(),
            };
            Ok(TagLevel {
                level,
                scope,
                span: tagged_span(e),
            })
        })
        .labelled("level specifier like {N}, {N+}, {N-}")
}

fn taglist<'a>() -> impl Parser<'a, &'a str, Vec<TagPattern>, Extra<'a>> + Clone {
    tag_pattern()
        .separated_by(just(','))
        .at_least(1)
        .collect::<Vec<_>>()
        .labelled("tag or comma-separated tag list")
}

fn tag_pattern<'a>() -> impl Parser<'a, &'a str, TagPattern, Extra<'a>> + Clone {
    // One token of record-name characters and stars. A name cannot start
    // with a dot, so neither can a pattern, but `*.error` is fine since
    // the star comes first. Nothing that can follow a taglist starts with
    // a name character or a star, so the run is unambiguous.
    let head = any().filter(|c: &char| c.is_ascii_alphabetic() || *c == '_' || *c == '*');
    let tail = any()
        .filter(|c: &char| c.is_ascii_alphanumeric() || matches!(*c, '_' | '.' | '*'))
        .repeated();
    head.then(tail.to_slice())
        .map_with(|(h, t): (char, &str), e| {
            let span: Span = tagged_span(e);
            // Runs of stars mean what one star means.
            let mut value = String::with_capacity(1 + t.len());
            for c in std::iter::once(h).chain(t.chars()) {
                if c == '*' && value.ends_with('*') {
                    continue;
                }
                value.push(c);
            }
            if value == "*" {
                TagPattern::Wildcard { span }
            } else if value.contains('*') {
                TagPattern::Glob { value, span }
            } else {
                TagPattern::Exact { value, span }
            }
        })
        .labelled("tag pattern (e.g. ReqURL, http.req, Req*, *Error, http.*.header, *)")
}

fn record_prefix<'a>() -> impl Parser<'a, &'a str, (String, Span), Extra<'a>> + Clone {
    just(':')
        .ignore_then(choice((
            quoted_string_value(),
            unquoted_prefix_text().labelled("unquoted record prefix after ':'"),
        )))
        .map_with(|value, e| (value, tagged_span(e)))
}

fn field_index<'a>() -> impl Parser<'a, &'a str, TagField, Extra<'a>> + Clone {
    let numeric = text::int(10).try_map_with(|s: &str, e| {
        let span = tagged_span(e);
        s.parse::<u32>()
            .map(|index| TagField::Number { index, span })
            .map_err(|_| Rich::custom(e.span(), "field index is not a valid integer"))
    });
    let named = ident().map_with(|value, e| TagField::Name {
        value,
        span: tagged_span(e),
    });
    // Record-metadata selector: `@` followed by a meta-field name. The
    // sigil keeps the namespace disjoint from schema field names.
    let meta = just('@')
        .ignore_then(ident().labelled("meta-field name after '@'"))
        .map_with(|value, e| TagField::Meta {
            value,
            span: tagged_span(e),
        });
    // Allow optional inline whitespace immediately after `[` and before `]`.
    just('[')
        .ignore_then(inline_ws())
        .ignore_then(choice((meta, numeric, named)).labelled("field name, index or @meta-field"))
        .then_ignore(inline_ws())
        .then_ignore(just(']').labelled("closing ']'"))
}

// -----------------------------------------------------------------------------
// Comparison: op operand
// -----------------------------------------------------------------------------

fn tag_expression_tail<'a>() -> impl Parser<'a, &'a str, TagExpression, Extra<'a>> + Clone {
    // Symbolic operators (self-delimiting) accept zero-or-more whitespace before.
    // Keyword operators (`eq`, `ne`) require a word break so they can't glue
    // onto the preceding token.
    let symbolic =
        inline_ws().ignore_then(symbolic_tag_op().map_with(|op, e| (op, tagged_span(e))));
    let keyword = word_break().ignore_then(keyword_tag_op().map_with(|op, e| (op, tagged_span(e))));
    // No outer `.labelled(...)` here - each operator variant carries its own
    // label so the summarizer classifies them individually. An outer label
    // would double-count (both "an operator" and "comparison operator (...)"
    // appearing in the same error list).
    choice((symbolic, keyword))
        .then_ignore(inline_ws())
        .then(operand())
        .map(|((operator, operator_span), operand)| TagExpression {
            operator,
            operand,
            operator_span,
        })
}

fn symbolic_tag_op<'a>() -> impl Parser<'a, &'a str, TagOperator, Extra<'a>> + Clone {
    // Two-char operators must be tried before single-char prefixes. Labels on
    // each branch surface the full operator text in error messages rather than
    // chumsky's default (individual first-character tokens like `'='`).
    choice((
        just("==").to(TagOperator::Equal).labelled("=="),
        just("!=").to(TagOperator::NotEqual).labelled("!="),
        just("<=").to(TagOperator::LessThanOrEqual).labelled("<="),
        just(">=")
            .to(TagOperator::GreaterThanOrEqual)
            .labelled(">="),
        just("!~").to(TagOperator::RegExNotMatch).labelled("!~"),
        just("<").to(TagOperator::LessThan).labelled("<"),
        just(">").to(TagOperator::GreaterThan).labelled(">"),
        just("~").to(TagOperator::RegExMatch).labelled("~"),
    ))
}

fn keyword_tag_op<'a>() -> impl Parser<'a, &'a str, TagOperator, Extra<'a>> + Clone {
    choice((
        keyword_ci("eq").to(TagOperator::StringEqual),
        keyword_ci("ne").to(TagOperator::StringNotEqual),
    ))
}

fn operand<'a>() -> impl Parser<'a, &'a str, TagOperand, Extra<'a>> + Clone {
    let quoted = quoted_string_value();
    let unquoted = unquoted_operand_text();
    choice((quoted, unquoted))
        .map_with(|raw, e| {
            let integer = parse_integer_literal(&raw);
            let float = raw.parse::<f64>().ok();
            TagOperand {
                string: raw,
                integer,
                float,
                span: tagged_span(e),
            }
        })
        .labelled("operand (quoted string or unquoted literal)")
}

/// Split an integer literal into its digits and radix, honouring an
/// optional sign and a `0x`/`0o`/`0b` prefix in either case. The bases
/// mirror the display specifiers a field can be rendered with, so a field
/// shown in hex can be queried in hex. `None` when the text is not shaped
/// like an integer literal.
fn split_integer_literal(s: &str) -> Option<(bool, &str, u32)> {
    let (negative, body) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (digits, radix) = match body.get(..2) {
        Some(p) if p.eq_ignore_ascii_case("0x") => (&body[2..], 16),
        Some(p) if p.eq_ignore_ascii_case("0o") => (&body[2..], 8),
        Some(p) if p.eq_ignore_ascii_case("0b") => (&body[2..], 2),
        _ => (body, 10),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    Some((negative, digits, radix))
}

/// True when the text is shaped like an integer literal, whether or not
/// its value fits `i128`. The compiler uses this to tell an operand that
/// is out of range for a field from one that is not an integer at all,
/// which is why it lives beside the value parser: the two must agree on
/// what an integer literal looks like.
pub(super) fn is_integer_literal(s: &str) -> bool {
    split_integer_literal(s).is_some()
}

/// An operand's integer interpretation. `None` when the text is not an
/// integer literal, or when its magnitude exceeds `i128` - the caller
/// treats that as out of range for any field rather than as a non-integer.
pub(super) fn parse_integer_literal(s: &str) -> Option<i128> {
    let (negative, digits, radix) = split_integer_literal(s)?;
    let magnitude = i128::from_str_radix(digits, radix).ok()?;
    if negative {
        magnitude.checked_neg()
    } else {
        Some(magnitude)
    }
}

/// Unquoted record prefix: a run of `[A-Za-z0-9+_.*-]`.
///
/// This is exactly the bareword class of legacy VSLQ, so any prefix
/// varnishlog accepts unquoted is accepted here unchanged. The run is
/// greedy with no lookahead, and a prefix is followed by the `[field]`
/// selector or by an operator, so `[`, `=`, `!`, `<`, `>` and `~` must all
/// stay out of the class. It is kept this narrow on purpose: this is the
/// one position where a future operator or selector form would need a
/// free character, and real prefixes (header names, timestamp labels,
/// enum tokens) are plain words anyway. The operand grammar below is the
/// complement of its delimiters instead, a strict superset of the legacy
/// rule.
fn unquoted_prefix_text<'a>() -> impl Parser<'a, &'a str, String, Extra<'a>> + Clone {
    any()
        .filter(|c: &char| c.is_ascii_alphanumeric() || matches!(*c, '+' | '-' | '_' | '.' | '*'))
        .repeated()
        .at_least(1)
        .collect::<String>()
}

/// Unquoted operand: everything up to the next whitespace or delimiter.
///
/// Nothing but a connective (`&&`, `||`), a closing `)`, a `#` comment, a
/// `\` line continuation, whitespace or end of input can follow an
/// operand, so those are the only characters excluded on structural
/// grounds. The quotes are excluded too: a stray quote inside a bare
/// operand is a typo far more often than a value, and the parse error is
/// the more useful outcome. Whitespace is the grammar's ASCII set, not
/// Unicode whitespace, so the two definitions cannot drift apart.
fn unquoted_operand_text<'a>() -> impl Parser<'a, &'a str, String, Extra<'a>> + Clone {
    any()
        .filter(|c: &char| {
            !matches!(
                *c,
                ' ' | '\t' | '\r' | '\n' | '#' | '\\' | '&' | '|' | '(' | ')' | '"' | '\''
            )
        })
        .repeated()
        .at_least(1)
        .collect::<String>()
}

/// Quoted string parser. Supports `"..."` and `'...'` with escapes
/// `\\ \" \' \n \t \r \f`. Unterminated strings and invalid escape sequences
/// emit targeted diagnostics pointing at the exact offending characters.
fn quoted_string_value<'a>() -> impl Parser<'a, &'a str, String, Extra<'a>> + Clone {
    let make = |q: char| {
        let escape = just('\\')
            .ignore_then(any())
            .validate(move |c: char, e, emitter| match c {
                '\\' => '\\',
                '"' => '"',
                '\'' => '\'',
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                'f' => '\x0C',
                other => {
                    emitter.emit(Rich::custom(
                        e.span(),
                        format!(
                            "invalid escape sequence '\\{other}'; supported: \\\\ \\\" \\' \\n \\t \\r \\f"
                        ),
                    ));
                    other
                }
            });
        let body = choice((
            escape,
            any().filter(move |c: &char| *c != q && *c != '\\' && *c != '\n'),
        ))
        .repeated()
        .collect::<String>();

        just(q).ignore_then(body).then(just(q).or_not()).try_map(
            move |(s, close), span: ChumskySpan| match close {
                Some(_) => Ok(s),
                None => Err(Rich::custom(
                    span,
                    format!("unterminated string literal (missing closing {q})"),
                )),
            },
        )
    };

    choice((make('"'), make('\'')))
}

// -----------------------------------------------------------------------------
// xid / vxid
// -----------------------------------------------------------------------------

fn xid_match<'a>() -> impl Parser<'a, &'a str, XidMatch, Extra<'a>> + Clone {
    let op_spanned = xid_op()
        .labelled("numerical operator (==, !=, <, <=, >, >=)")
        .map_with(|op, e| (op, tagged_span(e)));
    let int_spanned = text::int(10)
        .labelled("xid number")
        .validate(|s: &str, e, emitter| match s.parse::<u64>() {
            Ok(v) => v,
            Err(_) => {
                emitter.emit(Rich::custom(e.span(), "xid number is not a valid integer"));
                0
            }
        })
        .map_with(|v, e| (v, tagged_span(e)));

    choice((keyword_ci("vxid"), keyword_ci("xid")))
        .then_ignore(inline_ws())
        .ignore_then(op_spanned)
        .then_ignore(inline_ws())
        .then(int_spanned)
        .map(
            |((operator, operator_span), (integer, operand_span))| XidMatch {
                operator,
                integer,
                operator_span,
                operand_span,
            },
        )
}

fn xid_op<'a>() -> impl Parser<'a, &'a str, XidOperator, Extra<'a>> + Clone {
    choice((
        just("==").to(XidOperator::Equal).labelled("=="),
        just("!=").to(XidOperator::NotEqual).labelled("!="),
        just("<=").to(XidOperator::LessThanOrEqual).labelled("<="),
        just(">=")
            .to(XidOperator::GreaterThanOrEqual)
            .labelled(">="),
        just("<").to(XidOperator::LessThan).labelled("<"),
        just(">").to(XidOperator::GreaterThan).labelled(">"),
    ))
}

// -----------------------------------------------------------------------------
// Rich -> Diagnostic conversion with targeted help notes
// -----------------------------------------------------------------------------

fn rich_to_diagnostic(e: &Rich<'_>, src: &str, source_id: SourceId) -> Diagnostic {
    let ch = *e.span();
    let span = Span::in_source(ch.start, ch.end, source_id);
    let (headline, primary_msg, help) = explain(e, span, src);
    let mut d = Diagnostic::new(span, primary_msg, headline);
    if let Some(h) = help {
        d = d.with_help(h);
    }
    for (ctx, ctx_span) in e.contexts() {
        d = d.with_label(
            Span::in_source(ctx_span.start, ctx_span.end, source_id),
            format!("while parsing this {ctx}"),
        );
    }
    d
}

fn explain(e: &Rich<'_>, span: Span, src: &str) -> (String, String, Option<String>) {
    match e.reason() {
        RichReason::Custom(msg) => {
            let help = custom_help(msg);
            (msg.clone(), "here".to_string(), help)
        }
        RichReason::ExpectedFound { expected, found } => {
            let mut summary = summarize_expected(expected);
            // A bare `\` may only continue a line, and the newline it wants
            // is filtered as noise, which would leave "something else".
            if follows_bare_backslash(span, src) {
                summary.headline = "a newline after `\\`".to_string();
            }
            let found_desc = match found {
                Some(tok) => format!("found {:?}", tok.into_inner()),
                None => "reached end of input".to_string(),
            };
            let headline = format!("expected {}, but {}", summary.headline, found_desc);
            let primary_msg = format!("expected {}", summary.headline);
            let help = combine_helps(summary.detail, expected_help(expected, span, src));
            (headline, primary_msg, help)
        }
    }
}

struct ExpectedSummary {
    /// Short form for the error headline and primary caret label.
    headline: String,
    /// Optional detail for the Help line, listing specific tokens when the
    /// headline collapses them into a category.
    detail: Option<String>,
}

fn summarize_expected(expected: &[RichPattern<'_, char>]) -> ExpectedSummary {
    if expected.is_empty() {
        return ExpectedSummary {
            headline: "something else".to_string(),
            detail: None,
        };
    }
    // Partition the expected patterns:
    //   * `operators`  - symbolic single-word tokens like `==`, `&&`, `<`.
    //   * `keywords`   - alphanumeric single-word tokens (backtick-wrapped
    //                    so they stand out from English connectives).
    //   * `phrases`    - descriptive multi-word labels and "end of input".
    let mut operators: Vec<String> = Vec::new();
    let mut keywords: Vec<String> = Vec::new();
    let mut phrases: Vec<String> = Vec::new();
    for p in expected {
        match p {
            RichPattern::Label(_) | RichPattern::Identifier(_) | RichPattern::EndOfInput => {
                let raw = format!("{p}");
                classify_expected(&raw, &mut operators, &mut keywords, &mut phrases);
            }
            RichPattern::Any | RichPattern::SomethingElse => {}
            RichPattern::Token(_) => {
                let s = format!("{p}");
                if is_noise_token(&s) {
                    continue;
                }
                classify_expected(&s, &mut operators, &mut keywords, &mut phrases);
            }
            _ => {}
        }
    }
    for v in [&mut operators, &mut keywords, &mut phrases] {
        v.sort();
        v.dedup();
    }

    // Collapse long same-kind lists into a single category phrase and move
    // the specifics to a help-line detail. Four is the threshold at which
    // inline listing starts to visually crowd the headline.
    const COLLAPSE_THRESHOLD: usize = 4;
    let mut headline_parts: Vec<String> = Vec::new();
    let mut detail_parts: Vec<String> = Vec::new();

    if operators.len() >= COLLAPSE_THRESHOLD {
        headline_parts.push("an operator".to_string());
        detail_parts.push(format!("valid operators here: {}", operators.join(", ")));
    } else {
        headline_parts.extend(operators);
    }
    if keywords.len() >= COLLAPSE_THRESHOLD {
        headline_parts.push("a keyword".to_string());
        detail_parts.push(format!("valid keywords here: {}", keywords.join(", ")));
    } else {
        headline_parts.extend(keywords);
    }
    headline_parts.extend(phrases);

    let headline = if headline_parts.is_empty() {
        "something else".to_string()
    } else {
        join_with_or(&headline_parts)
    };
    let detail = if detail_parts.is_empty() {
        None
    } else {
        Some(detail_parts.join("; "))
    };
    ExpectedSummary { headline, detail }
}

/// Classify an expected-token string into operator / keyword / phrase buckets.
fn classify_expected(
    raw: &str,
    operators: &mut Vec<String>,
    keywords: &mut Vec<String>,
    phrases: &mut Vec<String>,
) {
    if raw.is_empty() {
        return;
    }
    if raw.contains(' ') {
        phrases.push(raw.to_string());
    } else if raw.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        keywords.push(format!("`{raw}`"));
    } else {
        operators.push(raw.to_string());
    }
}

fn join_with_or(parts: &[String]) -> String {
    use std::fmt::Write as _;
    match parts.len() {
        0 => "something else".to_string(),
        1 => parts[0].clone(),
        2 => format!("{} or {}", parts[0], parts[1]),
        _ => {
            let (last, head) = parts.split_last().unwrap();
            let mut s = head.join(", ");
            write!(s, ", or {last}").ok();
            s
        }
    }
}

fn combine_helps(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
        (Some(s), None) | (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

fn is_noise_token(s: &str) -> bool {
    // Whitespace and the leading chars of comments / line-continuations - these
    // come from `inline_ws`/`word_break` and never help the user understand
    // what to type next.
    matches!(s, "'\t'" | "' '" | "'\n'" | "'\r'" | "'#'" | "'\\'")
}

fn custom_help(msg: &str) -> Option<String> {
    if msg.contains("unterminated string literal") {
        return Some(
            "close the string with a matching quote; to include a quote inside, escape it with a backslash (e.g. \"he said \\\"hi\\\"\")"
                .to_string(),
        );
    }
    if msg.contains("invalid escape sequence") {
        return Some(
            "supported escape sequences are: \\\\ (backslash), \\\" \\' (quotes), \\n \\t \\r \\f (control)"
                .to_string(),
        );
    }
    if msg.contains("query nesting exceeds max depth") {
        return Some(
            "deeply nested expressions are usually a sign of a malformed query; consider simplifying or using parentheses to break the expression into smaller pieces"
                .to_string(),
        );
    }
    None
}

/// True when the error sits right after a `\` outside quotes. The only
/// thing that may follow one is a newline (line continuation); a `\`
/// inside a quoted string never reaches here because string errors are
/// custom, and one before a newline is consumed as whitespace before any
/// later error can arise.
fn follows_bare_backslash(span: Span, src: &str) -> bool {
    span.start > 0 && src.as_bytes().get(span.start - 1) == Some(&b'\\')
}

fn expected_help(expected: &[RichPattern<'_, char>], span: Span, src: &str) -> Option<String> {
    if follows_bare_backslash(span, src) {
        return Some(
            "outside quotes `\\` only continues the query onto the next line; to put a backslash in a value, quote the value and write `\\\\` (e.g. '^10\\\\.')"
                .to_string(),
        );
    }
    // Lone `=` suggest `==` / `eq`.
    let snippet = src.get(span.start..span.end.min(src.len())).unwrap_or("");
    let prev_is_lone_eq = span.start > 0
        && src.as_bytes()[span.start - 1] == b'='
        && (span.start < 2
            || !matches!(&src[span.start - 2..span.start], "==" | "!=" | "<=" | ">="));
    let expects_equals = expected.iter().any(|p| format!("{p}") == "'='");
    if snippet == "=" || (prev_is_lone_eq && expects_equals) {
        return Some(
            "`=` alone is not an operator; did you mean `==` (numerical equality) or `eq` (string equality)?"
                .to_string(),
        );
    }
    if expected
        .iter()
        .any(|p| matches!(p, RichPattern::Label(l) if l.contains("operand")))
    {
        return Some(
            "append a value: an integer, float, quoted string, or an unquoted literal (anything up to whitespace or one of # \\ & | ( ) \" ')"
                .to_string(),
        );
    }
    None
}
