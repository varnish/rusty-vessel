// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Snapshot-tested regression harness for parse-error *quality*. Each test
//! runs a deliberately-broken query through the parser and snapshots the
//! plain-text ariadne report. If a `.labelled(...)` name, help text, or
//! diagnostic span changes unintentionally, the snapshot diff surfaces it in
//! review.

use insta::assert_snapshot;

use super::test_parse;

fn render(src: &str) -> String {
    match test_parse(src) {
        Ok(_) => panic!("expected parse failure for {src:?}"),
        Err(e) => e.render_plain(),
    }
}

#[test]
fn single_equals_instead_of_double() {
    assert_snapshot!(render(r#"ReqURL = "/foo""#));
}

#[test]
fn unterminated_double_quote() {
    assert_snapshot!(render(r#"ReqURL eq "/foo"#));
}

#[test]
fn unterminated_single_quote() {
    assert_snapshot!(render("ReqURL eq '/foo"));
}

#[test]
fn invalid_escape_in_string() {
    assert_snapshot!(render(r#"ReqURL eq "bad \z escape""#));
}

#[test]
fn missing_operand_after_op() {
    assert_snapshot!(render("ReqURL eq"));
}

#[test]
fn missing_rhs_after_and() {
    assert_snapshot!(render("vxid == 0 and"));
}

#[test]
fn missing_rhs_after_or() {
    assert_snapshot!(render("vxid == 0 or"));
}

#[test]
fn double_star_collapses() {
    // Runs of stars mean one star, so this is a glob, not an error.
    let expr = test_parse("Req**").unwrap();
    let super::Expression::MatchTag(m) = &expr else {
        panic!("expected MatchTag");
    };
    assert!(matches!(&m.patterns[0], super::TagPattern::Glob { value, .. } if value == "Req*"));
}

#[test]
fn empty_field_selector() {
    assert_snapshot!(render("ReqAcct[] > 10"));
}

#[test]
fn unclosed_paren() {
    assert_snapshot!(render("(ReqURL eq \"/foo\""));
}

#[test]
fn unclosed_brace_in_level() {
    assert_snapshot!(render("{2 ReqURL"));
}

#[test]
fn unclosed_bracket_in_field() {
    assert_snapshot!(render("Timestamp:Process[2 > 0.5"));
}

#[test]
fn unknown_operator_keyword() {
    assert_snapshot!(render("tag is val"));
}

#[test]
fn level_number_too_large() {
    assert_snapshot!(render("{1234567890123}tag eq val"));
}

#[test]
fn level_with_inner_whitespace() {
    assert_snapshot!(render("{2 -}tag eq val"));
}

#[test]
fn field_index_non_numeric_mixed() {
    assert_snapshot!(render("tag[1f]"));
}

#[test]
fn xid_split_keyword() {
    assert_snapshot!(render("v xid == 123"));
}

#[test]
fn prefix_whitespace_after_colon() {
    assert_snapshot!(render("tag: asdf eq val"));
}

#[test]
fn xid_number_overflow() {
    assert_snapshot!(render(
        "vxid == 12392834982374928734982374982374982374298374298374 "
    ));
}

#[test]
fn digit_glued_to_and_keyword() {
    assert_snapshot!(render("vxid == 1234and requrl[2] == 3"));
}

#[test]
fn symbolic_and_needs_no_whitespace() {
    // Parity check: `&&` is self-delimiting so gluing is fine.
    // Should succeed - verify it doesn't fail.
    super::test_parse("vxid == 1234&&requrl[2] == 3").expect("&& should not require whitespace");
}

#[test]
fn keyword_eq_needs_whitespace() {
    assert_snapshot!(render("tageq val"));
}

#[test]
fn symbolic_eq_without_whitespace() {
    // Parity check: `==` is self-delimiting.
    super::test_parse("tag==val").expect("== should not require whitespace");
}

// ---------------------------------------------------------------------------
// Compile-error snapshots. Uses a small synthetic record registry so the
// structured compile diagnostics can be exercised end-to-end: parse ->
// compile -> render_plain(). Keeps the same snapshot convention as the parse
// tests above; regressions in span accuracy, help wording, or message
// headlines surface as snapshot diffs.
// ---------------------------------------------------------------------------

use crate::registry::{RecordSpec, RecordTypeRegistry};

fn make_store() -> RecordTypeRegistry {
    let store = crate::node::local::LocalStore::new(65536, 4096);
    let registry = RecordTypeRegistry::new(store).unwrap();
    // Multi-field record (Str + numeric) - covers field selectors and type
    // coercion. `name` is the prefix field, so `:prefix` queries compile
    // against it.
    registry
        .register(
            RecordSpec::new("reqheader")
                .format("%s:name %s:value")
                .field_prefix("name"),
        )
        .unwrap();
    // Record with a single numeric field - ambiguity/no-fields paths.
    registry
        .register(RecordSpec::new("reqstatus").format("%u32:code"))
        .unwrap();
    // Multi-field record for ambiguity triggering.
    registry
        .register(RecordSpec::new("reqtwo").format("%u32:a %u32:b"))
        .unwrap();
    // Text record - subfield-by-name rejection.
    registry
        .register(RecordSpec::new("reqtext").format("%t:f0"))
        .unwrap();
    // Enum field - enum-specific operand/operator paths.
    registry
        .register(RecordSpec::new("reqmethod").format("%enum(get,post,put):method"))
        .unwrap();
    // IP address field - for IP-specific errors.
    registry
        .register(RecordSpec::new("reqclient").format("%ip:addr"))
        .unwrap();
    // Enum whose display texts are sentences, one containing a comma: the
    // inline label lists identifiers only, so the separator stays
    // unambiguous, and the texts move to the help note.
    registry
        .register(
            RecordSpec::new("reqerror")
                .format("%enum(EOF,Reset):kind")
                .field_variant_text("kind", "EOF", "Reached end-of-file")
                .field_variant_text("kind", "Reset", "Connection reset, peer gone"),
        )
        .unwrap();
    // Enum prefix field - a query token outside the closed variant list is
    // an error, unlike an open-ended str prefix.
    registry
        .register(
            RecordSpec::new("reqroute")
                .format("%enum(Inbound,Outbound):dir %s:url")
                .field_prefix("dir")
                .field_variant_text("dir", "Inbound", "in")
                .field_variant_text("dir", "Outbound", "out"),
        )
        .unwrap();
    // Unlisted record - out of reach of narrower globs and of near-miss
    // suggestions, reachable by exact name.
    registry
        .register(RecordSpec::new("reqdebug").format("%u32:code").unlisted())
        .unwrap();
    registry
}

fn render_compile(src: &str) -> String {
    match super::compile(src, &make_store()) {
        Ok(_) => panic!("expected compile diagnostics for {src:?}, got none"),
        Err(e) => e.render_plain(),
    }
}

#[test]
fn unknown_tag_single() {
    assert_snapshot!(render_compile("nosuchtag"));
}

#[test]
fn unknown_tag_multi() {
    assert_snapshot!(render_compile("foo,bar,baz"));
}

#[test]
fn unknown_tag_near_miss_suggests() {
    // One edit from `reqheader`, so the help offers it in place of the
    // generic advice.
    assert_snapshot!(render_compile("reqheder"));
}

#[test]
fn unknown_tag_near_miss_suggests_per_pattern() {
    // Every exact pattern with a near miss gets its own line.
    assert_snapshot!(render_compile("reqheder,reqstatis"));
}

#[test]
fn glob_matching_only_unlisted_records() {
    // `reqdebug` is unlisted, so the glob selects nothing - but saying no
    // record matched would be false, so the help names it and points at the
    // exact-name route.
    assert_snapshot!(render_compile("reqdeb* == 1"));
}

#[test]
fn unknown_field_by_name() {
    // Nothing near `nosuch`: the help lists the fields without a guess.
    assert_snapshot!(render_compile("reqheader[nosuch] eq val"));
}

#[test]
fn unknown_field_near_miss_suggests_the_field() {
    // One edit from `value`: the help leads with the suggestion.
    assert_snapshot!(render_compile("reqheader[vlue] eq val"));
}

#[test]
fn numeric_field_selector_rejected() {
    // Numeric selectors are reserved for text records; on any other record the
    // help lists the named fields to use instead.
    assert_snapshot!(render_compile("reqtwo[1] == 1"));
}

#[test]
fn numeric_field_selector_with_prefix_rejected() {
    // The prefix-offset numeric path is rejected the same way.
    assert_snapshot!(render_compile("reqheader:foo[1] eq val"));
}

#[test]
fn invalid_enum_variant_with_sentence_texts() {
    // A text containing a comma would make a comma-joined token list
    // unreadable; identifiers in the label, quoted texts in the help.
    assert_snapshot!(render_compile("reqerror[kind] eq nosuch"));
}

#[test]
fn enum_prefix_unknown_variant_rejected() {
    // The label lists every accepted spelling: identifier and display text.
    assert_snapshot!(render_compile("reqroute:sideways eq val"));
}

#[test]
fn ambiguous_field_without_selector() {
    assert_snapshot!(render_compile("reqtwo == 1"));
}

#[test]
fn text_field_by_name_on_text_record() {
    assert_snapshot!(render_compile("reqtext[header] eq val"));
}

#[test]
fn backslash_in_unquoted_operand() {
    // The operand grammar stops at `\`, which the parser then reads as a
    // line continuation missing its newline; the message must say so
    // rather than "expected something else".
    assert_snapshot!(render_compile("reqheader[name] ~ ^10\\."));
}

#[test]
fn backslash_at_end_of_input() {
    assert_snapshot!(render_compile("reqheader[name] eq foo\\"));
}

#[test]
fn invalid_regex() {
    assert_snapshot!(render_compile("reqheader[name] ~ '['"));
}

#[test]
fn incompatible_ordering_on_enum() {
    assert_snapshot!(render_compile("reqmethod[method] > 'get'"));
}

#[test]
fn invalid_operand_for_int() {
    assert_snapshot!(render_compile("reqstatus[code] == notanumber"));
}

#[test]
fn invalid_enum_variant() {
    assert_snapshot!(render_compile("reqmethod[method] eq patch"));
}

#[test]
fn incompatible_operator_on_ip() {
    assert_snapshot!(render_compile("reqclient[addr] > '1.2.3.4'"));
}

#[test]
fn invalid_cidr_prefix_on_ip() {
    assert_snapshot!(render_compile("reqclient[addr] == 10.0.0.0/33"));
}

#[test]
fn string_operator_on_ip() {
    assert_snapshot!(render_compile("reqclient[addr] eq '1.2.3.4'"));
}

#[test]
fn unknown_tag_across_two_sources() {
    // Two separately-named sources composed with AND. Both leaves reference
    // unknown tags; the rendered diagnostic must show distinct per-source
    // headers (`--query` and `--verbose`) rather than pointing into a
    // composed frankenstring.
    use crate::query::QueryExpr;
    let expr = QueryExpr::And(
        Box::new(QueryExpr::leaf("--query", "foo")),
        Box::new(QueryExpr::leaf("--verbose", "bar")),
    );
    let err = super::compile(expr, &make_store()).expect_err("expected compile diagnostics");
    assert_snapshot!(err.render_plain());
}

#[test]
fn describe_roundtrip_prints_pretty_compiled_form() {
    // compose + pretty-print round-trip. We aren't exercising the wire here;
    // this just confirms the CompiledQueryDisplay output is non-empty and
    // references a known record.
    use crate::query::QueryExpr;
    let store = make_store();
    let expr = QueryExpr::leaf("--query", "reqstatus[code] == 200");
    let compiled = super::compile(expr, &store).expect("expected clean compile");
    let pretty = compiled.display(&store).to_string();
    assert!(
        pretty.contains("reqstatus"),
        "expected pretty form to name the record; got:\n{pretty}"
    );
}

// Regression: this query used to panic with `Option::unwrap() on None` in
// compile_tag_match because the guard for the no-expression path only fired
// when `field` was also absent. `reqheader[name]` now compiles as a
// presence test; the bare-field path keeps the same field-is-some guard.
#[test]
fn field_without_comparison_does_not_panic() {
    let result = super::compile(r#"reqheader[name] and reqstatus eq "a""#, &make_store());
    assert!(result.is_err());
}
