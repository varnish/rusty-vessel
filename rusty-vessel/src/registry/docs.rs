// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Human-readable schema renderings.
//!
//! Where [`dump`] serialises a schema for a machine, these render one for a
//! person. [`to_text`] is the record listing a command-line tool prints to
//! help someone write a query; [`to_rst`] is the reference a documentation
//! build includes.
//!
//! [`dump`]: super::dump

use std::fmt::Write as _;

use crate::query::MetaField;

use super::spec::{FieldEntry, RecordEntry, Schema, VariantEntry};

/// Layout for [`to_text`].
#[derive(Debug, Clone, Copy)]
pub struct TextOptions {
    /// Column to wrap prose at. Not a hard limit: a long field name or a
    /// variant list is emitted intact rather than broken mid-token.
    pub width: usize,
}

impl Default for TextOptions {
    fn default() -> Self {
        Self { width: 80 }
    }
}

/// Render a schema as a plain-text listing for a terminal.
///
/// Emits no escape sequences and does not consult the environment: a caller
/// that knows it is writing to a terminal owns the decisions about width and
/// colour.
pub fn to_text(schema: &Schema, opts: &TextOptions) -> String {
    let mut out = String::new();
    text_records(&mut out, schema, opts);
    text_meta_fields(&mut out, opts);
    out
}

/// Every record with its fields.
fn text_records(out: &mut String, schema: &Schema, opts: &TextOptions) {
    out.push_str("Record types\n");
    if schema.records.is_empty() {
        out.push_str("\n  none registered\n");
        return;
    }
    let cols = FieldColumns::of(schema);
    for record in sorted_records(schema) {
        out.push('\n');
        let _ = writeln!(out, "  {}", record.name);
        if let Some(doc) = &record.doc {
            write_block(out, 6, doc, opts.width);
        }
        // Labelled because a doc and a flag are both prose at this indent, and
        // one flag per line because a record may come to carry several.
        let notes = record_notes(record);
        if !notes.is_empty() {
            let _ = writeln!(out, "      Flags:");
            for note in notes {
                write_block(out, ITEM_INDENT, note, opts.width);
            }
        }
        // `none` inline rather than under a label: it closes the subject rather
        // than introducing a list.
        if record.fields.is_empty() {
            let _ = writeln!(out, "      Fields: none");
            continue;
        }
        let _ = writeln!(out, "      Fields:");
        text_fields(out, record, cols, opts);
    }
}

/// Indent of anything listed under a `Flags:` or `Fields:` label. Shared with
/// the field column arithmetic, which has to agree with it.
const ITEM_INDENT: usize = 8;

/// Widest the name column may grow, past which a name takes a line of its own.
const MAX_NAME_COL: usize = 12;

/// Column widths for the field lines, measured once over the whole schema.
///
/// Per record they would be tighter, but every record's fields have the same
/// structure and a reader tracks that structure down the page: one table's
/// columns landing where the last one's did not is the noise. The note column
/// collapses entirely when nothing in the schema is a prefix or optional.
#[derive(Debug, Clone, Copy, Default)]
struct FieldColumns {
    name: usize,
    ty: usize,
    note: usize,
}

impl FieldColumns {
    fn of(schema: &Schema) -> Self {
        let fields = || schema.records.iter().flat_map(|r| r.fields.iter());
        Self {
            name: fields()
                .map(|f| f.name.len())
                .max()
                .unwrap_or(0)
                .min(MAX_NAME_COL),
            ty: fields().map(|f| type_name(&f.ty).len()).max().unwrap_or(0),
            note: fields()
                .map(|f| field_notes(f).join(", ").len())
                .max()
                .unwrap_or(0),
        }
    }
}

/// One aligned line per field, with a continuation line for a variant list or
/// a doc too wide to sit in its column.
fn text_fields(out: &mut String, record: &RecordEntry, cols: FieldColumns, opts: &TextOptions) {
    let (name_col, type_col, note_col) = (cols.name, cols.ty, cols.note);
    for field in &record.fields {
        // A name past the cap takes a line of its own and the row continues
        // beneath it, so the type, note and description columns hold for every
        // field. Letting it overrun in place would displace the rest of its row
        // and undo the alignment this layout exists for.
        let name = if field.name.len() > name_col {
            let _ = writeln!(out, "{:ITEM_INDENT$}{}", "", field.name);
            ""
        } else {
            field.name.as_str()
        };
        let ty = type_name(&field.ty);
        let mut line = format!("{:ITEM_INDENT$}{name:name_col$}  {ty:type_col$}", "");
        if note_col > 0 {
            let _ = write!(line, "  {:note_col$}", field_notes(field).join(", "));
        }
        let doc_indent = line.chars().count();
        // The last column takes the doc, then an enum's variants. An
        // undocumented field leaves it free for the variants, which is the
        // common case and saves a line indented under nothing. The list is
        // labelled either way: below a doc, a bare list would read as a
        // continuation of the prose.
        let avail = opts.width.saturating_sub(doc_indent + 2);
        let mut lines: Vec<String> = Vec::new();
        if let Some(doc) = field.doc.as_deref() {
            lines.extend(wrap(doc, avail));
        }
        let items = variant_items(field);
        if !items.is_empty() {
            lines.extend(wrap_pieces(&value_pieces(&items), avail));
        }
        let mut wrapped = lines.into_iter();
        if let Some(first) = wrapped.next() {
            let _ = write!(line, "  {first}");
        }
        let _ = writeln!(out, "{}", line.trim_end());
        for rest in wrapped {
            let _ = writeln!(out, "{:width$}{rest}", "", width = doc_indent + 2);
        }
    }
}

/// The `[@name]` selectors, generated from the compiler's own set.
fn text_meta_fields(out: &mut String, opts: &TextOptions) {
    out.push_str("\nMeta-fields\n\n");
    let intro = "Address record metadata rather than payload, in the \
                 field-selector position, as in end[@delta]. Valid on any \
                 record type. A comparison is required.";
    write_block(out, 2, intro, opts.width);
    out.push('\n');
    let name_col = MetaField::ALL
        .iter()
        .map(|f| f.name().len() + 4)
        .max()
        .unwrap_or(0);
    let indent = 2 + name_col + 2;
    for f in MetaField::ALL {
        let selector = format!("[@{}]", f.name());
        write_labelled(out, &selector, name_col, f.summary(), opts.width);
        write_block(out, indent, &format!("expects {}", f.operand()), opts.width);
        if f.needs_context() {
            write_block(out, indent, "requires transaction context", opts.width);
        }
        if let Some(note) = f.operand_note() {
            write_block(out, indent, note, opts.width);
        }
    }
}

/// Emit `text` at `indent`, wrapped to `width`. A blank `text` emits nothing.
fn write_block(out: &mut String, indent: usize, text: &str, width: usize) {
    for line in wrap(text, width.saturating_sub(indent)) {
        let _ = writeln!(out, "{:indent$}{line}", "");
    }
}

/// Emit `  label  text` with `text` wrapped under itself. A blank `text`
/// leaves the label on a line of its own rather than trailing whitespace.
fn write_labelled(out: &mut String, label: &str, label_col: usize, text: &str, width: usize) {
    let indent = 2 + label_col + 2;
    let mut lines = wrap(text, width.saturating_sub(indent)).into_iter();
    match lines.next() {
        Some(first) => {
            let _ = writeln!(out, "  {label:label_col$}  {first}");
        }
        None => {
            let _ = writeln!(out, "  {label}");
        }
    }
    for rest in lines {
        let _ = writeln!(out, "{:indent$}{rest}", "");
    }
}

// ---------------------------------------------------------------------------
// reStructuredText
// ---------------------------------------------------------------------------

/// Layout for [`to_rst`].
#[derive(Debug, Clone)]
pub struct RstOptions {
    /// Document title. `None` emits a title-less fragment, for a host
    /// document to `.. include::` beneath a heading of its own.
    pub title: Option<String>,
    /// Underline character for `title`.
    pub title_char: char,
    /// Underline character for each record's section. RST takes its heading
    /// hierarchy from the order characters are first used rather than from
    /// the characters themselves, so an included fragment has to be told
    /// which level it sits at.
    pub record_char: char,
    /// Prefix for the `.. _label:` target before each record, letting a host
    /// document `:ref:` one. `None` emits no targets, which is what a project
    /// documenting two schemas in one manual wants for at least one of them.
    pub label_prefix: Option<String>,
}

impl Default for RstOptions {
    fn default() -> Self {
        Self {
            title: None,
            title_char: '=',
            record_char: '-',
            label_prefix: Some("rusty-vessel-record-".to_string()),
        }
    }
}

/// Render a schema as reStructuredText for a Sphinx documentation build.
///
/// Both emitters name every enum variant; only this one carries what each
/// variant's doc string says, because a manual is read to understand a record
/// rather than to compose a query.
///
/// Doc strings pass through as RST. An author who writes ``literal`` or a
/// bullet list in one gets it rendered; the price is that malformed markup in
/// a doc string reaches the documentation build, which is the same trade every
/// docstring-driven generator makes.
pub fn to_rst(schema: &Schema, opts: &RstOptions) -> String {
    let mut out = String::new();
    if let Some(title) = &opts.title {
        rst_heading(&mut out, title, opts.title_char);
        let _ = writeln!(out, ":Schema format version: {}\n", schema.version);
    }
    if schema.records.is_empty() {
        out.push_str("No record types are defined.\n");
        return out;
    }
    for record in sorted_records(schema) {
        if let Some(prefix) = &opts.label_prefix {
            let _ = writeln!(out, ".. _{prefix}{}:\n", record.name);
        }
        rst_heading(&mut out, &record.name, opts.record_char);
        if let Some(doc) = &record.doc {
            let _ = writeln!(out, "{doc}\n");
        }
        rst_flags(&mut out, record);
        if record.fields.is_empty() {
            out.push_str("This record type carries no fields.\n\n");
            continue;
        }
        for field in &record.fields {
            rst_field(&mut out, field);
        }
    }
    out
}

/// A title with an underline of the right length. Counted in characters, since
/// a short underline is an RST error and a doc string may be non-ASCII.
fn rst_heading(out: &mut String, title: &str, underline: char) {
    let _ = writeln!(out, "{title}");
    let _ = writeln!(
        out,
        "{}\n",
        underline.to_string().repeat(title.chars().count())
    );
}

/// The record's flags as a field list, which is RST's idiom for a metadata
/// block and reads correctly with the lower-case phrasing the shared content
/// model provides.
fn rst_flags(out: &mut String, record: &RecordEntry) {
    let notes = record_notes(record);
    if !notes.is_empty() {
        let _ = writeln!(out, ":Flags: {}\n", notes.join("; "));
    }
}

/// One field as a definition list item: its type and notes ride on the term,
/// its documentation and variants sit in the definition.
///
/// Deliberately not a table. groff cannot carry a boxed table across a page
/// break - it leaks the rules down the rest of the page - and docutils' man
/// writer boxes every table with no way to ask it not to, so a reference long
/// enough to paginate breaks in `rst2man` output. A definition list also fits
/// the content better than a grid: two thirds of a real schema's records have
/// a single field to put in one.
fn rst_field(out: &mut String, field: &FieldEntry) {
    let mut spec = vec![rst_code(type_name(&field.ty))];
    spec.extend(field_notes(field).into_iter().map(str::to_string));
    let term = format!("{} ({})", rst_code(&field.name), spec.join(", "));
    let mut body = String::new();
    if let Some(doc) = &field.doc {
        let _ = writeln!(body, "{doc}\n");
    }
    rst_variants(&mut body, field);
    rst_definition(out, &term, &body);
}

/// An enum field's variants, within the field's own definition. A set where no
/// variant declares a display text or a doc is a sentence; anything richer earns
/// a nested definition list.
fn rst_variants(out: &mut String, field: &FieldEntry) {
    if field.variants.is_empty() {
        return;
    }
    let displays = field.variants.iter().any(|v| variant_display(v).is_some());
    let docs = field.variants.iter().any(|v| v.doc().is_some());
    if !displays && !docs {
        let list = field
            .variants
            .iter()
            .map(|v| rst_code(v.name()))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "Values: {list}.\n");
        return;
    }
    for v in &field.variants {
        // The display text is a literal because a query accepts it in place of
        // the identifier, unlike a field's notes, which are prose about it.
        let mut term = rst_code(v.name());
        if let Some(text) = variant_display(v) {
            let _ = write!(term, " ({})", rst_code(text));
        }
        rst_definition(out, &term, v.doc().unwrap_or_default());
    }
}

/// A definition list item, or a bare paragraph where there is nothing to
/// define. RST has no empty definition, and a field or variant carrying only
/// its name has nothing to put in one; the term then stands alone, which
/// splits the list around it in HTML and reads the same either way in a
/// terminal.
fn rst_definition(out: &mut String, term: &str, body: &str) {
    let _ = writeln!(out, "{term}");
    if body.trim().is_empty() {
        out.push('\n');
        return;
    }
    for line in body.trim_end().lines() {
        if line.trim().is_empty() {
            out.push('\n');
        } else {
            let _ = writeln!(out, "   {line}");
        }
    }
    out.push('\n');
}

/// An identifier as RST inline literal. Single backticks would be interpreted
/// text under the default role, which renders an identifier as a title
/// reference without any warning to say so.
fn rst_code(s: &str) -> String {
    format!("``{s}``")
}

// ---------------------------------------------------------------------------
// Shared content model
//
// The wording lives here rather than in either emitter, so a listing and a
// generated manual cannot describe the same schema differently. Only layout
// is an emitter's own business.
// ---------------------------------------------------------------------------

/// Records in the order a reader looks one up, rather than the order the schema
/// declares them in. ASCII-case-insensitive, matching how a query resolves a
/// record name; names are unique under that same folding, so the order is total.
pub(super) fn sorted_records(schema: &Schema) -> Vec<&RecordEntry> {
    let mut records: Vec<&RecordEntry> = schema.records.iter().collect();
    records.sort_by(|a, b| {
        let key = |s: &str| {
            s.chars()
                .map(|c| c.to_ascii_lowercase())
                .collect::<Vec<_>>()
        };
        key(&a.name).cmp(&key(&b.name))
    });
    records
}

/// Record-level flags: the name the schema declares, then what it means.
pub(super) fn record_notes(record: &RecordEntry) -> Vec<&'static str> {
    let mut notes = Vec::new();
    if record.once {
        notes.push("once (at most once per transaction)");
    }
    if record.unlisted {
        notes.push("unlisted (excluded from enumeration and from glob expansion)");
    }
    notes
}

/// A field's type as a reader should see it, from the token the schema declares.
///
/// Only the two nobody can guess are spelled out; `str`, `ip`, `enum` and the
/// numerics say what they are. A token this build does not know passes through,
/// since the raw name beats nothing.
pub(super) fn type_name(ty: &str) -> &str {
    match ty {
        "t" => "text",
        "ts" => "timestamp",
        other => other,
    }
}

/// Field-level notes, terse enough for a column or a parenthetical.
pub(super) fn field_notes(field: &FieldEntry) -> Vec<&'static str> {
    let mut notes = Vec::new();
    if field.prefix {
        notes.push("prefix");
    }
    if field.optional {
        notes.push("optional");
    }
    notes
}

/// An enum field's variants, empty for every other type. A variant with a
/// distinct display text shows both, since a query may compare against either.
pub(super) fn variant_items(field: &FieldEntry) -> Vec<String> {
    field
        .variants
        .iter()
        .map(|v| match variant_display(v) {
            Some(text) => format!("{} ({text})", v.name()),
            None => v.name().to_string(),
        })
        .collect()
}

/// The variant's display text where it says something the identifier does not.
pub(super) fn variant_display(v: &VariantEntry) -> Option<&str> {
    v.text().filter(|t| *t != v.name())
}

/// Greedy word wrap. A word longer than `width` occupies its own line intact
/// rather than being split, since the long tokens here are identifiers and a
/// broken one is worse than an over-long line.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let words: Vec<String> = text.split_whitespace().map(str::to_string).collect();
    wrap_pieces(&words, width)
}

/// The variant list as pieces for [`wrap_pieces`], each separator riding on the
/// variant it follows so no line can open with one.
fn value_pieces(items: &[String]) -> Vec<String> {
    let mut pieces = vec!["values:".to_string()];
    for (i, item) in items.iter().enumerate() {
        pieces.push(if i + 1 == items.len() {
            item.clone()
        } else {
            format!("{item} |")
        });
    }
    pieces
}

/// Greedy wrap over pieces that must not be split, joined with one space.
fn wrap_pieces(pieces: &[String], width: usize) -> Vec<String> {
    let width = width.max(20);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in pieces {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    use super::*;
    use crate::node::local::LocalStore;
    use crate::registry::{DumpOptions, RecordSpec, RecordTypeRegistry, dump_schema};

    fn schema_fixture(include_unlisted: bool) -> Schema {
        let store = LocalStore::new(65536, 4096);
        let reg = RecordTypeRegistry::new(store).unwrap();
        reg.register(
            RecordSpec::new("header")
                .format("%s:name %s?:value")
                .doc("One request header, as received")
                .field_prefix("name")
                .field_doc("name", "Header name")
                .field_doc("value", "Header value, absent for a bodiless header"),
        )
        .unwrap();
        reg.register(
            RecordSpec::new("start")
                .format("%enum(Client,Backend):side %ts:at")
                .once()
                .display("{side} at {at}")
                .field_variant_text("side", "Client", "client-side")
                .field_variant_doc("side", "Client", "Arrived from a client")
                .field_doc("side", "Which end opened the transaction"),
        )
        .unwrap();
        reg.register(
            RecordSpec::new("temp")
                .format("%f32:celsius")
                .field_display("celsius", ".2"),
        )
        .unwrap();
        // A `%t` record, whose type token is the one nobody can guess.
        reg.register(
            RecordSpec::new("log")
                .format("%t:line")
                .doc("One free-form log line"),
        )
        .unwrap();
        reg.register(RecordSpec::new("dbg").format("%u32:code").unlisted())
            .unwrap();
        dump_schema(&reg.record_types(), DumpOptions { include_unlisted })
    }

    #[test]
    fn listing() {
        assert_snapshot!(to_text(&schema_fixture(false), &TextOptions::default()));
    }

    #[test]
    fn listing_with_unlisted() {
        assert_snapshot!(to_text(&schema_fixture(true), &TextOptions::default()));
    }

    #[test]
    fn empty_schema_still_documents_meta_fields() {
        // A consumer that has not yet drained the registry channel sees no
        // record types, and saying so beats an empty page. The meta-fields are
        // schema-independent, so they are still worth printing.
        let schema = Schema {
            version: crate::format::FORMAT_VERSION,
            records: Vec::new(),
        };
        let text = to_text(&schema, &TextOptions::default());
        assert!(text.contains("none registered"));
        assert!(text.contains("[@time]"));
    }

    #[test]
    fn every_meta_field_appears() {
        // Generated from `MetaField::ALL`, so a selector added to the query
        // layer reaches this listing without an edit here.
        let text = to_text(&schema_fixture(false), &TextOptions::default());
        for f in MetaField::ALL {
            assert!(text.contains(&format!("[@{}]", f.name())), "{}", f.name());
            assert!(text.contains(f.summary()), "{}", f.summary());
            assert!(text.contains(f.operand()), "{}", f.operand());
        }
    }

    #[test]
    fn declaration_syntax_is_omitted_from_both() {
        // The wire format, the display template and a field's render spec are
        // all things whoever writes the schema states, in a syntax only they
        // read. A reader of either document is downstream of that: the fields
        // already say the order, types and optionality the wire format encodes,
        // and how a value is formatted for output is the output format's
        // business rather than the schema's.
        //
        // `temp.celsius` carries a `.2` render default and `start` a
        // `{side} at {at}` display template, so the fixture would show all
        // three if any emitter let them through.
        for (kind, out) in [
            (
                "text",
                to_text(&schema_fixture(true), &TextOptions::default()),
            ),
            ("rst", to_rst(&schema_fixture(true), &RstOptions::default())),
        ] {
            assert!(!out.contains("%s:name"), "wire format in {kind}: {out}");
            assert!(!out.contains(".2"), "render spec in {kind}: {out}");
            assert!(!out.contains("{side}"), "display template in {kind}: {out}");
        }
    }

    #[test]
    fn unlisted_is_marked_when_the_caller_asked_for_it() {
        // Filtering belongs to `DumpOptions`; a record that arrives here
        // despite the flag was requested, and dropping it silently would make
        // the opt-in useless. Saying nothing would be worse still, since the
        // flag changes which globs reach the record.
        let text = to_text(&schema_fixture(true), &TextOptions::default());
        assert!(text.contains("dbg"));
        assert!(text.contains("unlisted"));

        let without = to_text(&schema_fixture(false), &TextOptions::default());
        assert!(!without.contains("dbg"));
        assert!(!without.contains("unlisted"));
    }

    #[test]
    fn records_are_listed_in_case_insensitive_name_order() {
        // A schema declares records in whatever order suits its author
        // but a reader of either document is looking one up by name.
        let schema = Schema {
            version: crate::format::FORMAT_VERSION,
            records: ["zeta", "Alpha", "beta", "GAMMA"]
                .iter()
                .map(|n| RecordEntry {
                    name: n.to_string(),
                    ..Default::default()
                })
                .collect(),
        };
        let expected = ["Alpha", "beta", "GAMMA", "zeta"];

        let text = to_text(&schema, &TextOptions::default());
        let records = text.split("\nMeta-fields").next().expect("records section");
        let listed: Vec<&str> = records
            .lines()
            .filter_map(|l| l.strip_prefix("  "))
            .filter(|l| !l.starts_with(' '))
            .collect();
        assert_eq!(listed, expected, "{text}");

        let rst = to_rst(&schema, &RstOptions::default());
        let labelled: Vec<&str> = rst
            .lines()
            .filter_map(|l| l.strip_prefix(".. _rusty-vessel-record-"))
            .filter_map(|l| l.strip_suffix(':'))
            .collect();
        assert_eq!(labelled, expected, "{rst}");
    }

    #[test]
    fn opaque_type_tokens_are_spelled_out_in_both() {
        // `t` and `ts` are the two a reader cannot guess, and since the wire
        // format left the reference the type column is the only thing that
        // says what a field holds. The schema's own token stays in `ty` for the
        // round trip, so this is a rendering rather than a rename.
        assert_eq!(type_name("t"), "text");
        assert_eq!(type_name("ts"), "timestamp");
        for self_evident in ["str", "enum", "ip", "u8", "i64", "f32"] {
            assert_eq!(type_name(self_evident), self_evident);
        }
        // A token from a newer schema version: the raw name beats nothing.
        assert_eq!(type_name("quaternion"), "quaternion");

        // Asserted as whole cells. Substring checks would not do: the text
        // listing says "requires transaction context", so `contains("text")`
        // holds whether or not `%t` was expanded.
        let field = |name: &str, ty: &str| FieldEntry {
            name: name.to_string(),
            ty: ty.to_string(),
            ..Default::default()
        };
        let record = |name: &str, f: FieldEntry| RecordEntry {
            name: name.to_string(),
            fields: vec![f],
            ..Default::default()
        };
        let schema = Schema {
            version: crate::format::FORMAT_VERSION,
            records: vec![
                record("l", field("line", "t")),
                record("s", field("at", "ts")),
            ],
        };

        // Compared cell by cell rather than as a substring, so column padding
        // is not part of the claim.
        let cells = |out: &str, name: &str| -> Vec<String> {
            out.lines()
                .find(|l| l.split_whitespace().next() == Some(name))
                .map(|l| l.split_whitespace().map(str::to_string).collect())
                .unwrap_or_default()
        };
        let text = to_text(&schema, &TextOptions::default());
        assert_eq!(cells(&text, "line"), ["line", "text"], "{text}");
        assert_eq!(cells(&text, "at"), ["at", "timestamp"], "{text}");

        let rst = to_rst(&schema, &RstOptions::default());
        assert!(rst.contains("``text``"), "{rst}");
        assert!(rst.contains("``timestamp``"), "{rst}");
        assert!(!rst.contains("``t``"), "raw token in {rst}");
    }

    #[test]
    fn a_wrapped_variant_list_never_opens_a_line_with_a_separator() {
        // To a word wrapper ` | ` is a token of its own, so where it lands is
        // luck; the separator rides on the variant it follows instead.
        use crate::registry::VariantEntry;
        let schema = Schema {
            version: crate::format::FORMAT_VERSION,
            records: vec![RecordEntry {
                name: "r".to_string(),
                fields: vec![FieldEntry {
                    name: "k".to_string(),
                    ty: "enum".to_string(),
                    variants: ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"]
                        .iter()
                        .map(|n| VariantEntry::Name(n.to_string()))
                        .collect(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        // Width 48 is chosen: with the separator as a token of its own the
        // break lands right before one, which is the case being ruled out.
        let text = to_text(&schema, &TextOptions { width: 48 });
        let carrying: Vec<&str> = text.lines().filter(|l| l.contains("alpha")).collect();
        assert_eq!(carrying.len(), 1);
        assert!(
            text.lines().filter(|l| l.contains('|')).count() > 1,
            "list did not wrap, so the test proves nothing: {text}"
        );
        for line in text.lines() {
            assert!(
                !line.trim_start().starts_with('|'),
                "line opens with a separator: {text}"
            );
        }
        assert!(
            !text.trim_end().ends_with('|'),
            "list ends with a dangling separator: {text}"
        );
    }

    #[test]
    fn variant_texts_are_shown_because_a_query_accepts_either() {
        let text = to_text(&schema_fixture(false), &TextOptions::default());
        assert!(text.contains("Client (client-side) | Backend"));
    }

    fn variant_rst(spec: RecordSpec) -> String {
        let store = LocalStore::new(65536, 4096);
        let reg = RecordTypeRegistry::new(store).unwrap();
        reg.register(spec).unwrap();
        let schema = dump_schema(
            &reg.record_types(),
            DumpOptions {
                include_unlisted: false,
            },
        );
        to_rst(&schema, &RstOptions::default())
    }

    #[test]
    fn a_variant_says_only_what_it_declares() {
        // A doc alone leaves the term bare, and a display text alone leaves the
        // definition empty. Neither gets a placeholder for what the schema did
        // not say.
        let documented = variant_rst(
            RecordSpec::new("r")
                .format("%enum(a,b):k")
                .field_variant_doc("k", "a", "The first one"),
        );
        assert!(
            documented.contains("   ``a``\n      The first one\n"),
            "{documented}"
        );
        assert!(documented.contains("   ``b``\n\n"), "{documented}");

        let renamed = variant_rst(
            RecordSpec::new("r")
                .format("%enum(a,b):k")
                .field_variant_text("k", "a", "the-first-one"),
        );
        assert!(
            renamed.contains("   ``a`` (``the-first-one``)\n\n"),
            "{renamed}"
        );
    }

    #[test]
    fn a_display_text_equal_to_the_identifier_earns_no_list() {
        // It is the shorthand spelled out, so it says nothing the sentence form
        // does not, and a list of bare terms would say even less.
        let rst = variant_rst(
            RecordSpec::new("r")
                .format("%enum(a,b):k")
                .field_variant_text("k", "a", "a"),
        );
        assert!(rst.contains("   Values: ``a``, ``b``.\n"), "{rst}");
    }

    #[test]
    fn long_docs_wrap_to_the_requested_width() {
        let schema = Schema {
            version: crate::format::FORMAT_VERSION,
            records: vec![RecordEntry {
                name: "verbose".to_string(),
                doc: Some(
                    "A doc string long enough that it cannot possibly sit on one \
                     line of a narrow terminal, so the renderer has to break it."
                        .to_string(),
                ),
                ..Default::default()
            }],
        };
        let text = to_text(&schema, &TextOptions { width: 40 });
        let overlong: Vec<&str> = text.lines().filter(|l| l.chars().count() > 40).collect();
        assert!(overlong.is_empty(), "lines exceed width 40: {overlong:?}");
        assert!(text.lines().filter(|l| l.contains("terminal")).count() == 1);
    }

    #[test]
    fn rst_reference() {
        assert_snapshot!(to_rst(
            &schema_fixture(true),
            &RstOptions {
                title: Some("Record types".to_string()),
                ..RstOptions::default()
            }
        ));
    }

    #[test]
    fn rst_fragment_has_no_title_and_no_labels() {
        // What a host document `.. include::`s under a heading of its own: no
        // title to compete with the host's, and no labels when the host would
        // rather own its cross-reference namespace.
        let rst = to_rst(
            &schema_fixture(false),
            &RstOptions {
                label_prefix: None,
                ..RstOptions::default()
            },
        );
        assert!(!rst.contains(".. _"), "label emitted: {rst}");
        assert!(!rst.contains("Schema format version"));
        assert!(rst.starts_with("header\n------"));
    }

    #[test]
    fn rst_section_underlines_match_their_titles() {
        // A short underline is an RST error, not a cosmetic slip, and the
        // titles here are record names of differing length.
        let rst = to_rst(
            &schema_fixture(true),
            &RstOptions {
                title: Some("Records".to_string()),
                ..RstOptions::default()
            },
        );
        let lines: Vec<&str> = rst.lines().collect();
        let mut checked = 0;
        for pair in lines.windows(2) {
            let (title, rule) = (pair[0], pair[1]);
            if !rule.is_empty() && rule.chars().all(|c| c == '=' || c == '-') {
                assert_eq!(
                    rule.chars().count(),
                    title.chars().count(),
                    "underline length differs from {title:?}"
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 6, "expected a title plus five records");
    }

    #[test]
    fn rst_identifiers_use_inline_literals() {
        // Single backticks are interpreted text under RST's default role, so
        // an identifier written that way renders as a title reference with no
        // warning. Every identifier this emitter writes is double-backticked.
        let rst = to_rst(&schema_fixture(true), &RstOptions::default());
        let singles = rst.replace("``", "").chars().filter(|c| *c == '`').count();
        assert_eq!(singles, 0, "un-paired backtick in: {rst}");
        assert!(rst.contains("``name``"));
        assert!(rst.contains("``str``"));
    }

    #[test]
    fn the_emitters_differ_only_at_their_edges() {
        // What each carries that the other does not, now that neither states
        // declaration syntax. Both name every variant; only a reference carries
        // what a variant's doc says, which a terminal listing would bury under
        // the field it belongs to. A listing names the `[@meta]` selectors,
        // which a reference leaves to the hand-written query-language reference.
        let schema = schema_fixture(true);
        let rst = to_rst(&schema, &RstOptions::default());
        let text = to_text(&schema, &TextOptions::default());

        assert!(rst.contains("Arrived from a client"), "{rst}");
        assert!(!text.contains("Arrived from a client"), "{text}");

        assert!(text.contains("[@delta]"), "{text}");
        assert!(!rst.contains("[@delta]"), "{rst}");
    }

    #[test]
    fn rst_omits_the_query_language() {
        // The schema does not define the query language, and a generated file
        // describing it would compete with the hand-written reference.
        let rst = to_rst(&schema_fixture(true), &RstOptions::default());
        // Matched on the selector syntax rather than the bare name, which a
        // schema is free to use as a field name without anything leaking.
        for f in MetaField::ALL {
            let selector = format!("[@{}]", f.name());
            assert!(!rst.contains(&selector), "{selector} leaked");
        }
    }

    #[test]
    fn rst_multiline_doc_stays_inside_its_definition() {
        // Every line of a doc string has to be indented under the term; one
        // left flush would end the definition and read as the next field.
        let mut schema = schema_fixture(false);
        schema.records[0].fields[0].doc = Some("First line.\n\nSecond paragraph.".to_string());
        let rst = to_rst(&schema, &RstOptions::default());
        assert!(
            rst.contains("   First line.\n\n   Second paragraph.\n"),
            "{rst}"
        );
    }

    #[test]
    fn a_word_wider_than_the_column_is_left_intact() {
        // Identifiers are the long tokens here, and a hyphenated or truncated
        // record name is worse than an over-long line.
        let long = "a_very_long_single_token_that_exceeds_any_sane_column_width";
        let schema = Schema {
            version: crate::format::FORMAT_VERSION,
            records: vec![RecordEntry {
                name: "r".to_string(),
                doc: Some(long.to_string()),
                ..Default::default()
            }],
        };
        let text = to_text(&schema, &TextOptions::default());
        assert!(text.contains(long));
    }
}
