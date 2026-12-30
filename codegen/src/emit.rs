// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! C/H emission for record-type registration and emit functions.
//!
//! Produces the `<basename>.c`/`<basename>.h` pair that consumers
//! compile and link against. `basename` controls only the file names,
//! the `#include` in the source file, and the include guard; all
//! emitted symbols use the `module` prefix. The header carries
//! `extern RUSTY_VESSEL_RecordId`
//! declarations for the mangled ID slots plus `#define`s mapping
//! clean names to mangled ones, the exposed `RUSTY_VESSEL_register_<module>`
//! prototype, and per-record
//! `RUSTY_VESSEL_log_<module>_<name>(RUSTY_VESSEL_Log *_log, ...)`
//! prototypes for the typed log functions. The source
//! defines the slots (initialized to 0), a per-record
//! `static RUSTY_VESSEL_RecordId register_<name>(...)` helper that uses
//! `__atomic_load_n` / `__atomic_store_n` to publish the assigned ID
//! (or `-1` on failure), the exposed `RUSTY_VESSEL_register_<module>` that
//! chains them, the matching `RUSTY_VESSEL_log_<module>_<name>` wrappers,
//! and per-record `static inline` `_validate` / `_fill` helpers the
//! wrapper delegates to. The log wrappers auto-register on a zero slot,
//! return `RUSTY_VESSEL_E_NOT_REGISTERED` on a negative one, and otherwise
//! reserve, fill, commit, and return `RUSTY_VESSEL_E_OK`. Validation and
//! reservation failures return `RUSTY_VESSEL_E_INVALID_ARG` /
//! `RUSTY_VESSEL_E_NO_SPACE` respectively. Slot states: `0` = untried,
//! `> 0` = registered id, `< 0` = registration attempted and failed.
//!
//! The generated `register_<name>` helper scrubs `RUSTY_VESSEL_E_GENERAL`
//! returns from the underlying FFI: it clears `RUSTY_VESSEL_last_error` and
//! rewrites the slot value to `RUSTY_VESSEL_E_OTHER` so downstream emit
//! callers never face the General contract (which would oblige them
//! to read or clear the TLS detail).
//!
//! A `%t` record additionally gets `_fmt_ts` / `_vfmt_ts` emitters
//! whose value is rendered by `vsnprintf` straight into the
//! reservation, with no intermediate buffer, and `_fmt_split_ts` /
//! `_vfmt_split_ts` emitters that render the whole text so and split
//! it at a separator into prefix, delimiter and value; see
//! [`emit_text_fmt_function`]. Its `_strands_ts` and
//! `_strands_split_ts` emitters take the value, or the whole text to
//! split, as an array of C strings; see [`emit_text_strands_function`].

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write;

use rusty_vessel::format::TEXT_HEADER_SIZE;
use rusty_vessel::node::{DisplaySegment, FieldDescriptor, FieldType, GroupCond, Specifier};

use crate::schema::RecordEntry;

/// Per-record data the emitter needs: source spec, the constructed
/// format string (or None if the record has no fields), the
/// pre-computed canonical hash, and the field descriptors with
/// offsets assigned by the runtime parser. `total_size` is the
/// number of bytes a reservation needs (max of `offset + size`
/// across all fields, or 0 for empty records).
#[derive(Debug)]
pub struct EmitRecord<'a> {
    pub entry: &'a RecordEntry,
    /// The C symbol fragment for this record: `entry.name` with each
    /// dot replaced by an underscore (`schema::record_symbol`). Every
    /// generated identifier is built from this; the dotted name
    /// itself reaches the C source only as a string literal.
    pub symbol: String,
    pub format: Option<String>,
    pub hash: String,
    pub fields: Vec<FieldDescriptor>,
    pub total_size: usize,
}

/// How a field's value is passed across the C ABI and copied into
/// the reserved buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgForm {
    /// Pass-by-value: emit `memcpy(_p + off, &arg, size);`. The
    /// struct layout of any aggregate carried this way must match
    /// the on-wire byte image (see `RUSTY_VESSEL_Ip`, a `#[repr(C)]`
    /// `[u8; 16]` whose in-memory bytes are exactly the wire form).
    Value,
    /// Variable-length byte slice carried as a `RUSTY_VESSEL_Txt`
    /// begin/end pointer pair. Layout in the reserved buffer is
    /// shape-specific (str vs text) and handled by the body
    /// emitter, not by a per-field memcpy.
    Txt,
}

/// Map a record field to the C argument type and the memcpy form.
/// Optional fields are passed by pointer (`NULL` = absent), except
/// `Str` whose `RUSTY_VESSEL_Txt` already encodes absence as `.b == NULL`.
/// Both `Str` and `Text` map to `RUSTY_VESSEL_Txt`; the body emitter
/// distinguishes them by record shape.
pub fn c_type_for_field(field: &FieldDescriptor) -> (&'static str, ArgForm) {
    use ArgForm::*;
    if field.is_optional() {
        return match &field.field_type {
            FieldType::U8 => ("const uint8_t *", Value),
            FieldType::U16 => ("const uint16_t *", Value),
            FieldType::U32 => ("const uint32_t *", Value),
            FieldType::U64 => ("const uint64_t *", Value),
            FieldType::I8 => ("const int8_t *", Value),
            FieldType::I16 => ("const int16_t *", Value),
            FieldType::I32 => ("const int32_t *", Value),
            FieldType::I64 => ("const int64_t *", Value),
            FieldType::F32 => ("const float *", Value),
            FieldType::F64 => ("const double *", Value),
            FieldType::Enum(_) => ("const uint8_t *", Value),
            FieldType::IpAddr => ("const RUSTY_VESSEL_Ip *", Value),
            FieldType::Timestamp => ("const int64_t *", Value),
            FieldType::Str => ("RUSTY_VESSEL_Txt", Txt),
            FieldType::Text => unreachable!("parse_format rejects optional %t"),
        };
    }
    match &field.field_type {
        FieldType::U8 => ("uint8_t", Value),
        FieldType::U16 => ("uint16_t", Value),
        FieldType::U32 => ("uint32_t", Value),
        FieldType::U64 => ("uint64_t", Value),
        FieldType::I8 => ("int8_t", Value),
        FieldType::I16 => ("int16_t", Value),
        FieldType::I32 => ("int32_t", Value),
        FieldType::I64 => ("int64_t", Value),
        FieldType::F32 => ("float", Value),
        FieldType::F64 => ("double", Value),
        FieldType::Enum(_) => ("uint8_t", Value),
        FieldType::IpAddr => ("RUSTY_VESSEL_Ip", Value),
        FieldType::Timestamp => ("int64_t", Value),
        FieldType::Str | FieldType::Text => ("RUSTY_VESSEL_Txt", Txt),
    }
}

/// Render a C parameter, gluing pointer types to the name
/// (`const uint16_t *status`).
fn render_arg(c_type: &str, name: &str) -> String {
    if c_type.ends_with('*') {
        format!("{c_type}{name}")
    } else {
        format!("{c_type} {name}")
    }
}

/// Classify a record's emit body shape. The three shapes have
/// distinct wire-format requirements that drive both the parameter
/// list and the body of the generated emit function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordShape {
    /// All fields are fixed-width: total size is known at codegen
    /// time, body is plain memcpy + commit.
    Fixed,
    /// At least one `%s` field, possibly mixed with fixed-width
    /// fields. Total size is computed at call time from the
    /// `RUSTY_VESSEL_Txt` arguments.
    HasStr,
    /// Sole-field `%t` record. Parameter list expands to three
    /// `RUSTY_VESSEL_Txt` slices (prefix, delimiter, value); the schema
    /// field's own name is unused in the prototype.
    Text,
}

pub fn record_shape(r: &EmitRecord<'_>) -> RecordShape {
    if r.fields.len() == 1 && r.fields[0].field_type == FieldType::Text {
        RecordShape::Text
    } else if r.fields.iter().any(|f| f.field_type == FieldType::Str) {
        RecordShape::HasStr
    } else {
        RecordShape::Fixed
    }
}

impl<'a> EmitRecord<'a> {
    /// `RUSTY_VESSEL_ID_<MODULE_U>_<REC_U>` - the macro name consumers type.
    fn clean_id(&self, module_upper: &str) -> String {
        format!(
            "RUSTY_VESSEL_ID_{}_{}",
            module_upper,
            self.symbol.to_ascii_uppercase()
        )
    }

    /// `RUSTY_VESSEL_ID_<MODULE_U>_<REC_U>_<hash>` - the actual link symbol.
    fn mangled_id(&self, module_upper: &str) -> String {
        format!("{}_{}", self.clean_id(module_upper), self.hash)
    }
}

/// `RUSTY_VESSEL_MAX_PAYLOAD_<MODULE_U>` - the module's cached copy of the
/// payload its bound server's record size limit buys.
fn max_record_global(module_upper: &str) -> String {
    format!("RUSTY_VESSEL_MAX_PAYLOAD_{module_upper}")
}

/// `RUSTY_VESSEL_ENUM_<MODULE_U>_<REC_U>_<FIELD_U>` - the shared prefix of
/// an enum field's selector constants. Each variant becomes
/// `<prefix>_<VARIANT_U>` and the count sentinel `<prefix>__MAX`. Module,
/// record, field, and variant names are all C identifiers, so the
/// tail is a plain uppercase of the variant identifier.
fn enum_const_prefix(module_upper: &str, record: &str, field: &str) -> String {
    format!(
        "RUSTY_VESSEL_ENUM_{module_upper}_{}_{}",
        record.to_ascii_uppercase(),
        field.to_ascii_uppercase(),
    )
}

/// Emit an anonymous `enum` block of named variant selectors for each
/// enum field of the record, with a trailing `__MAX` sentinel whose value
/// is the variant count. Consumers pass these in place of the raw index
/// the `uint8_t` argument otherwise demands, so reordering the schema's
/// variant list can no longer silently repoint a call site. The selectors
/// are built from the variant identifiers (the contract), not their
/// display text.
fn emit_enum_constants(out: &mut String, module_upper: &str, r: &EmitRecord<'_>) {
    for field in &r.fields {
        let FieldType::Enum(variants) = &field.field_type else {
            continue;
        };
        let name = field.name.as_str();
        let prefix = enum_const_prefix(module_upper, &r.symbol, name);
        writeln!(out, "/* variant selectors for {}.{name} */", r.entry.name).unwrap();
        writeln!(out, "enum {{").unwrap();
        for (i, v) in variants.iter().enumerate() {
            // A declared doc says what the variant means; a display text
            // says what a consumer will see rendered. Both are worth
            // having, so emit each on its own comment line - the text only
            // when it differs from the identifier, the same condition the
            // query diagnostics use to decide a text is worth mentioning.
            if let Some(Some(doc)) = field.variant_docs.get(i) {
                write_comment(out, "\t", doc);
            }
            if let Some(Some(text)) = field.variant_texts.get(i)
                && !text.eq_ignore_ascii_case(v)
            {
                write_comment(out, "\t", &format!("renders as \"{text}\""));
            }
            writeln!(out, "\t{prefix}_{} = {i},", v.to_ascii_uppercase()).unwrap();
        }
        writeln!(out, "\t{prefix}__MAX = {}", variants.len()).unwrap();
        writeln!(out, "}};").unwrap();
    }
}

/// The include guard of the header generated as `<basename>.h`.
pub fn include_guard(basename: &str) -> String {
    format!("{}_H", basename.to_ascii_uppercase().replace('-', "_"))
}

pub fn header(
    module: &str,
    basename: &str,
    format_version: u32,
    records: &[EmitRecord<'_>],
    log_include: Option<&str>,
) -> String {
    let module_upper = module.to_ascii_uppercase();
    let guard = include_guard(basename);
    let mut out = String::new();

    writeln!(
        out,
        "/* Generated by rusty-vessel-codegen. DO NOT EDIT. */\n\
         #ifndef {guard}\n\
         #define {guard}\n\
         \n\
         #include <rusty-vessel/rusty-vessel.h>\n\
         \n\
         _Static_assert(RUSTY_VESSEL_FORMAT_VERSION == {format_version},\n\
             \"rusty-vessel.h FORMAT_VERSION does not match the value this header was generated against; \"\n\
             \"regenerate with rusty-vessel-codegen against the current rusty-vessel headers\");\n\
         "
    )
    .unwrap();

    // The emit functions take a consumer-overridable log argument type
    // (`RUSTY_VESSEL_LOGARG`) and convert it to a runtime
    // `RUSTY_VESSEL_Log *` via `RUSTY_VESSEL_LOG_HANDLE()`. An optional
    // consumer header may `#define` either macro; the `#ifndef` defaults
    // below make the unconfigured case the direct `RUSTY_VESSEL_Log *` path
    // with an identity conversion.
    if let Some(inc) = log_include {
        writeln!(out, "#include \"{inc}\"\n").unwrap();
    }
    writeln!(out, "#include <stdarg.h>\n").unwrap();
    emit_printf_attr_ifndef_default(&mut out);
    emit_log_macro_ifndef_defaults(&mut out);
    emit_logtime_typedef(&mut out);

    for r in records {
        if let Some(doc) = &r.entry.doc {
            write_comment(&mut out, "", doc);
        }
        emit_enum_constants(&mut out, &module_upper, r);
        writeln!(
            out,
            "extern RUSTY_VESSEL_RecordId {};",
            r.mangled_id(&module_upper)
        )
        .unwrap();
        writeln!(
            out,
            "#define {} {}",
            r.clean_id(&module_upper),
            r.mangled_id(&module_upper),
        )
        .unwrap();
        write_field_docs(&mut out, r);
        emit_prototype(&mut out, module, r, LOG_PARAM);
        emit_enum_accessor_prototypes(&mut out, module, r);
        writeln!(out).unwrap();
    }

    writeln!(
        out,
        "int RUSTY_VESSEL_register_{module}(RUSTY_VESSEL_Server *server);"
    )
    .unwrap();
    writeln!(
        out,
        "\n/* Release this module's server binding and clear all cached record-type ids. */"
    )
    .unwrap();
    writeln!(
        out,
        "/* Caller must serialize against concurrent module calls. */"
    )
    .unwrap();
    writeln!(out, "void RUSTY_VESSEL_unbind_{module}(void);").unwrap();
    writeln!(out, "\n#endif /* {guard} */").unwrap();
    out
}

/// Emit the `#ifndef` defaults for the consumer-overridable log macros:
/// the argument type and its handle resolver, the per-record enable gate,
/// plus the critical-section hooks bracketing the reservation window. The
/// unconfigured case is the direct `RUSTY_VESSEL_Log *` path with an
/// identity conversion, every record enabled, and no-op hooks; a consumer
/// header may `#define` any macro first to win. Shared by the binary and
/// legacy headers so both emit an identical signature.
fn emit_log_macro_ifndef_defaults(out: &mut String) {
    writeln!(
        out,
        "#ifndef RUSTY_VESSEL_LOGARG\n\
         #define RUSTY_VESSEL_LOGARG RUSTY_VESSEL_Log *\n\
         #endif\n\
         #ifndef RUSTY_VESSEL_LOG_HANDLE\n\
         #define RUSTY_VESSEL_LOG_HANDLE(h) (h)\n\
         #endif\n\
         #ifndef RUSTY_VESSEL_LOG_ENABLED\n\
         #define RUSTY_VESSEL_LOG_ENABLED(h, name) 1\n\
         #endif\n\
         #ifndef RUSTY_VESSEL_LOG_HOOK_ENTER\n\
         #define RUSTY_VESSEL_LOG_HOOK_ENTER(h) ((void)0)\n\
         #endif\n\
         #ifndef RUSTY_VESSEL_LOG_HOOK_LEAVE\n\
         #define RUSTY_VESSEL_LOG_HOOK_LEAVE(h) ((void)0)\n\
         #endif\n"
    )
    .unwrap();
}

/// Emit the opaque per-emit timestamp-cell type. A caller declares a
/// `RUSTY_VESSEL_LogTime` initialised to `RUSTY_VESSEL_LOGTIME_UNSET` and
/// passes its address to the `_ts` emitters to share one timestamp across a
/// burst. Self-guarded so multiple generated headers can coexist in one TU.
fn emit_logtime_typedef(out: &mut String) {
    writeln!(
        out,
        "#ifndef RUSTY_VESSEL_LOGTIME_DEFINED\n\
         #define RUSTY_VESSEL_LOGTIME_DEFINED\n\
         #include <stdint.h>\n\
         typedef uint64_t RUSTY_VESSEL_LogTime;\n\
         #define RUSTY_VESSEL_LOGTIME_UNSET 0\n\
         #endif\n"
    )
    .unwrap();
}

/// First-parameter spelling for every emit function, binary and legacy
/// alike: a consumer-overridable log argument (`RUSTY_VESSEL_LOGARG`),
/// converted to a runtime `RUSTY_VESSEL_Log *` by the function prelude.
const LOG_PARAM: &str = "RUSTY_VESSEL_LOGARG _logarg";

/// Emit the consumer's per-record enable gate, passing the record name
/// as a bare token so a consumer macro can paste it onto its own tag
/// constants. A disabled record is dropped as a successful no-op before
/// any argument work. Shared by the binary and legacy preludes.
fn emit_enabled_gate(out: &mut String, name: &str) {
    writeln!(
        out,
        "\tif (!RUSTY_VESSEL_LOG_ENABLED(_logarg, {name})) return RUSTY_VESSEL_E_OK;"
    )
    .unwrap();
}

/// Which emit-function variant a signature spells.
///
/// `Plain` takes the payload ready-made, `Fmt` and `VFmt` render a `%t`
/// record's value from a printf format instead, `FmtSplit` and
/// `VFmtSplit` render its whole text and split it, `Strands` takes the
/// value as an array of fragments to concatenate, and `StrandsSplit`
/// the whole text so, then splits it. None but `Plain`
/// has a cell-less form, because passing `NULL` for the cell is already
/// that call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SigKind {
    /// One parameter per schema field, or a `%t` record's three
    /// prefix/delimiter/value slices. `with_ts` adds the timestamp cell.
    Plain { with_ts: bool },
    /// `_fmt_ts`: the value comes from a variadic printf format.
    Fmt,
    /// `_vfmt_ts`: the value comes from a `va_list` printf format.
    VFmt,
    /// `_fmt_split_ts`: the text comes from a variadic printf format,
    /// split at a separator.
    FmtSplit,
    /// `_vfmt_split_ts`: the text comes from a `va_list` printf format,
    /// split at a separator.
    VFmtSplit,
    /// `_strands_ts`: the value is the concatenation of `n` C strings.
    Strands,
    /// `_strands_split_ts`: the text is the concatenation of `n` C
    /// strings, split at a separator.
    StrandsSplit,
}

impl SigKind {
    fn suffix(self) -> &'static str {
        match self {
            SigKind::Plain { with_ts: false } => "",
            SigKind::Plain { with_ts: true } => "_ts",
            SigKind::Fmt => "_fmt_ts",
            SigKind::VFmt => "_vfmt_ts",
            SigKind::FmtSplit => "_fmt_split_ts",
            SigKind::VFmtSplit => "_vfmt_split_ts",
            SigKind::Strands => "_strands_ts",
            SigKind::StrandsSplit => "_strands_split_ts",
        }
    }

    fn has_ts(self) -> bool {
        !matches!(self, SigKind::Plain { with_ts: false })
    }
}

/// One-based index of the `fmt` parameter in the formatted signatures,
/// for the `format(printf, ...)` attribute: the log argument, the
/// timestamp cell, then prefix and delimiter precede it. Holds even when
/// a consumer overrides `RUSTY_VESSEL_LOGARG`, which is still one parameter.
const FMT_ARG_POS: usize = 5;

/// [`FMT_ARG_POS`] for the splitting signatures, where the one separator
/// stands in for prefix and delimiter.
const SPLIT_FMT_ARG_POS: usize = 4;

/// Render the wrapper function's signature. Used by both
/// `emit_prototype` (header, `;`-terminated) and `emit_function`
/// (source, `{`-opened). `first_param` is the verbatim first-parameter
/// declaration, uniform across the binary and legacy paths.
fn render_signature(module: &str, r: &EmitRecord<'_>, first_param: &str, kind: SigKind) -> String {
    let mut sig = format!(
        "RUSTY_VESSEL_Error RUSTY_VESSEL_log_{module}_{}{}({first_param}",
        r.symbol,
        kind.suffix(),
    );
    // The timestamp cell sits with the log handle as framing, ahead of
    // the record's payload arguments.
    if kind.has_ts() {
        sig.push_str(", RUSTY_VESSEL_LogTime *_now");
    }
    match kind {
        SigKind::Fmt | SigKind::VFmt | SigKind::FmtSplit | SigKind::VFmtSplit => {
            assert_eq!(
                record_shape(r),
                RecordShape::Text,
                "formatted signatures are Text-shape only",
            );
            sig.push_str(if matches!(kind, SigKind::FmtSplit | SigKind::VFmtSplit) {
                ", char sep, const char *fmt"
            } else {
                ", RUSTY_VESSEL_Txt prefix, RUSTY_VESSEL_Txt delimiter, const char *fmt"
            });
            sig.push_str(if matches!(kind, SigKind::Fmt | SigKind::FmtSplit) {
                ", ..."
            } else {
                ", va_list ap"
            });
        }
        SigKind::Strands | SigKind::StrandsSplit => {
            assert_eq!(
                record_shape(r),
                RecordShape::Text,
                "strands signatures are Text-shape only",
            );
            // `n` is `int` rather than `size_t` because the array comes
            // from callers that count their fragments as one, and a
            // negative count is rejected rather than converted.
            sig.push_str(if kind == SigKind::StrandsSplit {
                ", char sep, const char *const *text, int n"
            } else {
                ", RUSTY_VESSEL_Txt prefix, RUSTY_VESSEL_Txt delimiter, const char *const *value, int n"
            });
        }
        SigKind::Plain { .. } if record_shape(r) == RecordShape::Text => {
            sig.push_str(
                ", RUSTY_VESSEL_Txt prefix, RUSTY_VESSEL_Txt delimiter, RUSTY_VESSEL_Txt value",
            );
        }
        SigKind::Plain { .. } => {
            for field in &r.fields {
                let (c_type, _) = c_type_for_field(field);
                let name = field.name.as_str();
                write!(sig, ", {}", render_arg(c_type, name)).unwrap();
            }
        }
    }
    sig.push(')');
    sig
}

/// The bare argument names (excluding the leading log handle) the plain
/// wrapper forwards to its `_ts` sibling, in signature order.
fn forward_arg_names(r: &EmitRecord<'_>) -> Vec<String> {
    if record_shape(r) == RecordShape::Text {
        vec!["prefix".into(), "delimiter".into(), "value".into()]
    } else {
        r.fields
            .iter()
            .map(|f| f.name.as_str().to_string())
            .collect()
    }
}

/// Emit the plain wrapper as a header-only `static inline` forwarder to
/// the `_ts` variant (timestamp cell `NULL`). Keeping it inline makes the
/// plain call zero-cost and leaves the `.c` with only the real `_ts` body.
fn emit_inline_forwarder(out: &mut String, module: &str, r: &EmitRecord<'_>) {
    writeln!(
        out,
        "static inline {} {{",
        render_signature(module, r, LOG_PARAM, SigKind::Plain { with_ts: false })
    )
    .unwrap();
    write!(
        out,
        "\treturn RUSTY_VESSEL_log_{module}_{}_ts(_logarg, NULL",
        r.symbol
    )
    .unwrap();
    for arg in forward_arg_names(r) {
        write!(out, ", {arg}").unwrap();
    }
    writeln!(out, ");").unwrap();
    writeln!(out, "}}").unwrap();
}

/// Emit a text record's formatted surface: the extern `_vfmt_ts`
/// prototype and the variadic `_fmt_ts` as a `static inline` that opens
/// a `va_list` over its own arguments and delegates, or with `split` the
/// `_vfmt_split_ts` / `_fmt_split_ts` pair. Varargs cannot be forwarded
/// directly, which is why the `va_list` form is the one with an
/// out-of-line body. Both carry the printf format attribute so consumers
/// get `-Wformat` checking on their call sites.
fn emit_fmt_prototypes(
    out: &mut String,
    module: &str,
    r: &EmitRecord<'_>,
    first_param: &str,
    split: bool,
) {
    let name = r.symbol.as_str();
    let (vkind, kind, pos, args) = if split {
        writeln!(
            out,
            "/* Formatted payload, split at the first sep: prefix before it, delimiter \
             sep and the blanks after it, value the rest. */"
        )
        .unwrap();
        (
            SigKind::VFmtSplit,
            SigKind::FmtSplit,
            SPLIT_FMT_ARG_POS,
            "sep",
        )
    } else {
        writeln!(
            out,
            "/* Formatted payload: prefix and delimiter as given, value rendered from fmt. */"
        )
        .unwrap();
        (
            SigKind::VFmt,
            SigKind::Fmt,
            FMT_ARG_POS,
            "prefix, delimiter",
        )
    };
    writeln!(
        out,
        "{} RUSTY_VESSEL_PRINTF_FMT({pos}, 0);",
        render_signature(module, r, first_param, vkind),
    )
    .unwrap();
    let fmt_sig = render_signature(module, r, LOG_PARAM, kind);
    writeln!(
        out,
        "static inline {fmt_sig} RUSTY_VESSEL_PRINTF_FMT({pos}, {});",
        pos + 1,
    )
    .unwrap();
    writeln!(out, "static inline {fmt_sig} {{").unwrap();
    writeln!(out, "\tva_list _ap;").unwrap();
    writeln!(out, "\tva_start(_ap, fmt);").unwrap();
    writeln!(
        out,
        "\tRUSTY_VESSEL_Error _e = RUSTY_VESSEL_log_{module}_{name}{}(_logarg, _now, {args}, fmt, _ap);",
        vkind.suffix(),
    )
    .unwrap();
    writeln!(out, "\tva_end(_ap);").unwrap();
    writeln!(out, "\treturn _e;").unwrap();
    writeln!(out, "}}").unwrap();
}

/// Emit a text record's strands prototype, or with `split` its
/// `_strands_split_ts` one. There is no `static inline` sibling and no
/// cell-less form: the array is passed through verbatim, so there is
/// nothing for a wrapper to do that passing `NULL` for the cell does not
/// already do.
fn emit_strands_prototype(
    out: &mut String,
    module: &str,
    r: &EmitRecord<'_>,
    first_param: &str,
    split: bool,
) {
    let kind = if split {
        writeln!(
            out,
            "/* Fragmented payload, split at the first sep: the text is the \
             concatenation of the n parts, NULL parts skipped, split as by \
             the _fmt_split_ts form. */"
        )
        .unwrap();
        SigKind::StrandsSplit
    } else {
        writeln!(
            out,
            "/* Fragmented payload: the value is the concatenation of the n parts, \
             NULL parts skipped. */"
        )
        .unwrap();
        SigKind::Strands
    };
    writeln!(out, "{};", render_signature(module, r, first_param, kind)).unwrap();
}

/// Emit a record's header surface: the extern `_ts` prototype plus the
/// plain wrapper as a `static inline` forwarder. The plain wrapper has no
/// out-of-line definition; callers get it from the header. Text records
/// additionally get the two formatted pairs and the two strands entry
/// points.
fn emit_prototype(out: &mut String, module: &str, r: &EmitRecord<'_>, first_param: &str) {
    writeln!(
        out,
        "{};",
        render_signature(module, r, first_param, SigKind::Plain { with_ts: true })
    )
    .unwrap();
    emit_inline_forwarder(out, module, r);
    if record_shape(r) == RecordShape::Text {
        emit_fmt_prototypes(out, module, r, first_param, false);
        emit_fmt_prototypes(out, module, r, first_param, true);
        emit_strands_prototype(out, module, r, first_param, false);
        emit_strands_prototype(out, module, r, first_param, true);
    }
}

/// Emit the `#ifndef` default for the printf format attribute used by
/// the formatted text emitters. Self-guarded so several generated
/// headers can share a translation unit, and empty on compilers without
/// the GNU attribute syntax.
fn emit_printf_attr_ifndef_default(out: &mut String) {
    writeln!(
        out,
        "#ifndef RUSTY_VESSEL_PRINTF_FMT\n\
         #if defined(__GNUC__) || defined(__clang__)\n\
         #define RUSTY_VESSEL_PRINTF_FMT(f, a) __attribute__((format(printf, f, a)))\n\
         #else\n\
         #define RUSTY_VESSEL_PRINTF_FMT(f, a)\n\
         #endif\n\
         #endif\n"
    )
    .unwrap();
}

pub fn source(module: &str, basename: &str, records: &[EmitRecord<'_>]) -> String {
    let module_upper = module.to_ascii_uppercase();
    let mut out = String::new();

    // `<stdio.h>` is `vsnprintf` for the formatted text emitters; the
    // `va_list` they take comes in with the generated header.
    writeln!(
        out,
        "/* Generated by rusty-vessel-codegen. DO NOT EDIT. */\n\
         #include <stddef.h>\n\
         #include <stdio.h>\n\
         #include <string.h>\n\
         #include \"{basename}.h\"\n"
    )
    .unwrap();

    // The Txt-length helper is only needed when at least one
    // record uses %s or %t. Omit it otherwise to keep the
    // generated source minimal for fixed-only schemas.
    let needs_txt_helper = records
        .iter()
        .any(|r| record_shape(r) != RecordShape::Fixed);
    if needs_txt_helper {
        out.push_str(TXT_LEN_HELPER);
        out.push('\n');
        out.push_str(VAR_GRANT_HELPER);
        out.push('\n');
        out.push_str(PAYLOAD_BUDGET_HELPER);
        out.push('\n');
    }
    if records.iter().any(|r| record_shape(r) == RecordShape::Text) {
        out.push_str(TEXT_SPLIT_HELPER);
        out.push('\n');
    }

    // Module-level marriage: each codegen module binds to the first
    // server it sees on register; subsequent calls from a different
    // server fail with RUSTY_VESSEL_E_WRONG_INSTANCE.
    writeln!(
        out,
        "static RUSTY_VESSEL_ServerId RUSTY_VESSEL_BOUND_SERVER_{module_upper} = 0;"
    )
    .unwrap();
    // The payload the bound server's record size limit buys, cached
    // because the limit is fixed for that server's lifetime and every
    // variable-length write needs the figure. Zero means "not yet
    // known", so a writer that beats its own register call falls back to
    // asking once.
    if needs_txt_helper {
        writeln!(
            out,
            "static size_t {} = 0;",
            max_record_global(&module_upper)
        )
        .unwrap();
    }
    for r in records {
        writeln!(
            out,
            "RUSTY_VESSEL_RecordId {} = 0;",
            r.mangled_id(&module_upper)
        )
        .unwrap();
    }
    writeln!(out).unwrap();

    for r in records {
        emit_register_function(&mut out, &module_upper, r, needs_txt_helper);
    }

    writeln!(
        out,
        "int RUSTY_VESSEL_register_{module}(RUSTY_VESSEL_Server *server) {{"
    )
    .unwrap();
    for r in records {
        writeln!(out, "\tif (register_{}(server) < 0) return -1;", r.symbol,).unwrap();
    }
    writeln!(out, "\treturn 0;").unwrap();
    writeln!(out, "}}\n").unwrap();

    // Unbind: release the module's server binding and zero every
    // cached slot. The atomic stores guarantee a consistent observer
    // view; the caller is responsible for serialising against
    // concurrent calls.
    writeln!(out, "void RUSTY_VESSEL_unbind_{module}(void) {{").unwrap();
    writeln!(
        out,
        "\t__atomic_store_n(&RUSTY_VESSEL_BOUND_SERVER_{module_upper}, 0, __ATOMIC_RELAXED);"
    )
    .unwrap();
    for r in records {
        writeln!(
            out,
            "\t__atomic_store_n(&{}, 0, __ATOMIC_RELAXED);",
            r.mangled_id(&module_upper)
        )
        .unwrap();
    }
    // The cached limit goes with the binding: the next server may have
    // a different one, and a stale budget would truncate to it.
    if needs_txt_helper {
        writeln!(
            out,
            "\t__atomic_store_n(&{}, 0, __ATOMIC_RELAXED);",
            max_record_global(&module_upper)
        )
        .unwrap();
    }
    writeln!(out, "}}\n").unwrap();

    // Per record: the static helpers first, then the wrapper.
    for r in records {
        emit_record_helpers(&mut out, module, r);
        emit_function(&mut out, &module_upper, module, r);
        if record_shape(r) == RecordShape::Text {
            emit_text_fmt_function(&mut out, &module_upper, module, r, false);
            emit_text_fmt_function(&mut out, &module_upper, module, r, true);
            emit_text_strands_function(&mut out, &module_upper, module, r, false);
            emit_text_strands_function(&mut out, &module_upper, module, r, true);
        }
    }

    // Enum string accessors.
    for r in records {
        emit_enum_string_tables(&mut out, module, r);
        emit_enum_accessors(&mut out, module, r);
    }

    out
}

/// Static-inline helper for validating a `RUSTY_VESSEL_Txt` argument and
/// extracting its length. Returns `RUSTY_VESSEL_E_OK` and writes
/// `*out_len` on success; returns `RUSTY_VESSEL_E_INVALID_ARG` on any
/// invalid input (NULL/end pointer asymmetry, negative span, length
/// over `max_len`). Callers propagate the returned `RUSTY_VESSEL_Error`
/// directly.
const TXT_LEN_HELPER: &str = "\
static inline RUSTY_VESSEL_Error
rusty_vessel_txt_len(RUSTY_VESSEL_Txt t, size_t max_len, size_t *out_len) {
\tif ((t.b == NULL) != (t.e == NULL)) return RUSTY_VESSEL_E_INVALID_ARG;
\tif (t.b == NULL) { *out_len = 0; return RUSTY_VESSEL_E_OK; }
\tif (t.e < t.b) return RUSTY_VESSEL_E_INVALID_ARG;
\tsize_t n = (size_t)(t.e - t.b);
\tif (n > max_len) return RUSTY_VESSEL_E_INVALID_ARG;
\t*out_len = n;
\treturn RUSTY_VESSEL_E_OK;
}
";

/// Static-inline helper turning a record size limit into the payload it
/// buys. This is `NodeHeader::max_body_within` in C: the limit covers a
/// record's marker and the rounding to 8 alongside its payload, so a
/// limit falling between two whole records buys the lower one.
const PAYLOAD_BUDGET_HELPER: &str = "\
static inline size_t
rusty_vessel_payload_budget(size_t limit) {
\tsize_t whole = limit & ~(size_t)(RUSTY_VESSEL_RECORD_ALIGN - 1);
\treturn whole < RUSTY_VESSEL_RECORD_OVERHEAD ? 0 : whole - RUSTY_VESSEL_RECORD_OVERHEAD;
}
";

/// Static-inline helper splitting the `len` bytes of text at `t` at the
/// first `sep`, for the `_vfmt_split_ts` emitters. This is
/// `rusty_vessel::format::text_split` in C, and the two must stay identical:
/// the prefix is the 1 to 255 bytes before `sep`, the delimiter `sep`
/// and the spaces and tabs after it, at most 255 bytes, and both lengths
/// are zero when there is no such split.
const TEXT_SPLIT_HELPER: &str = "\
static inline void
rusty_vessel_text_split(const uint8_t *t, size_t len, char sep,
    size_t *prefix_len, size_t *delim_len) {
\tconst uint8_t *c = memchr(t, sep, len);
\tsize_t p, d = 1;

\t*prefix_len = 0;
\t*delim_len = 0;
\tif (c == NULL || c == t || (size_t)(c - t) > 255)
\t\treturn;
\tp = (size_t)(c - t);
\twhile (p + d < len && d < 255 && (c[d] == ' ' || c[d] == '\\t'))
\t\td++;
\t*prefix_len = p;
\t*delim_len = d;
}
";

/// Static-inline helper granting one variable-length field its share of
/// a record's remaining room. This is `VarBudget::grant` in C, and the
/// two must stay identical - see `rusty_vessel::node::record::VarBudget` for
/// why the arithmetic is what it is.
const VAR_GRANT_HELPER: &str = "\
static inline size_t
rusty_vessel_var_grant(size_t len, size_t *room, int *cut) {
\tsize_t want = (len + 1) & ~(size_t)1;
\tsize_t even = *room & ~(size_t)1;
\tsize_t granted = want < even ? want : even;
\t*room -= granted;
\t*cut = len > granted;
\treturn len < granted ? len : granted;
}
";

fn emit_register_function(
    out: &mut String,
    module_upper: &str,
    r: &EmitRecord<'_>,
    cache_budget: bool,
) {
    let global = r.mangled_id(module_upper);

    writeln!(
        out,
        "static RUSTY_VESSEL_RecordId register_{}(RUSTY_VESSEL_Server *server) {{",
        r.symbol,
    )
    .unwrap();
    // Marriage check: bind the module to this server on first call;
    // reject any later call targeting a different server.
    writeln!(
        out,
        "\tRUSTY_VESSEL_ServerId sid = RUSTY_VESSEL_Server_get_id(server);"
    )
    .unwrap();
    writeln!(
        out,
        "\tRUSTY_VESSEL_ServerId bound = __atomic_load_n(&RUSTY_VESSEL_BOUND_SERVER_{module_upper}, __ATOMIC_RELAXED);"
    )
    .unwrap();
    writeln!(out, "\tif (bound == 0) {{").unwrap();
    writeln!(out, "\t\tRUSTY_VESSEL_ServerId expected = 0;").unwrap();
    writeln!(
        out,
        "\t\tif (__atomic_compare_exchange_n(&RUSTY_VESSEL_BOUND_SERVER_{module_upper}, &expected, sid, 0, __ATOMIC_RELAXED, __ATOMIC_RELAXED)) {{"
    )
    .unwrap();
    writeln!(out, "\t\t\tbound = sid;").unwrap();
    writeln!(out, "\t\t}} else {{").unwrap();
    writeln!(out, "\t\t\tbound = expected;").unwrap();
    writeln!(out, "\t\t}}").unwrap();
    writeln!(out, "\t}}").unwrap();
    writeln!(out, "\tif (bound != sid) {{").unwrap();
    writeln!(out, "\t\treturn RUSTY_VESSEL_E_WRONG_INSTANCE;").unwrap();
    writeln!(out, "\t}}\n").unwrap();

    // Now that the server is known and ours, cache the payload its
    // record size limit leaves for one record. Fixed for its lifetime,
    // so every later write reads it instead of asking and converting.
    if cache_budget {
        writeln!(
            out,
            "\t__atomic_store_n(&{}, \
             rusty_vessel_payload_budget(RUSTY_VESSEL_Server_max_record_size(server)), \
             __ATOMIC_RELAXED);\n",
            max_record_global(module_upper)
        )
        .unwrap();
    }

    writeln!(
        out,
        "\tRUSTY_VESSEL_RecordId cur = __atomic_load_n(&{global}, __ATOMIC_RELAXED);"
    )
    .unwrap();
    writeln!(out, "\tif (cur > 0) return cur;\n").unwrap();

    writeln!(
        out,
        "\tRUSTY_VESSEL_RecordSpec *spec = RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, \"{}\");",
        c_escape(&r.entry.name),
    )
    .unwrap();
    writeln!(out, "\tRUSTY_VESSEL_RecordId result = -1;").unwrap();
    writeln!(out, "\tif (spec != NULL) {{").unwrap();

    if let Some(fmt) = &r.format {
        writeln!(
            out,
            "\t\tRUSTY_VESSEL_RecordSpec_set_format(spec, \"{}\");",
            c_escape(fmt),
        )
        .unwrap();
    }
    if let Some(disp) = &r.entry.display {
        writeln!(
            out,
            "\t\tRUSTY_VESSEL_RecordSpec_set_display(spec, \"{}\");",
            c_escape(disp),
        )
        .unwrap();
    }
    if let Some(doc) = &r.entry.doc {
        writeln!(
            out,
            "\t\tRUSTY_VESSEL_RecordSpec_set_doc(spec, \"{}\");",
            c_escape(doc),
        )
        .unwrap();
    }
    if r.entry.once {
        writeln!(out, "\t\tRUSTY_VESSEL_RecordSpec_set_once(spec, true);").unwrap();
    }
    if r.entry.unlisted {
        writeln!(out, "\t\tRUSTY_VESSEL_RecordSpec_set_unlisted(spec, true);").unwrap();
    }
    for field in &r.entry.fields {
        if let Some(doc) = &field.doc {
            writeln!(
                out,
                "\t\tRUSTY_VESSEL_RecordSpec_add_field_doc(spec, \"{}\", \"{}\");",
                c_escape(&field.name),
                c_escape(doc),
            )
            .unwrap();
        }
        if let Some(disp) = &field.display {
            writeln!(
                out,
                "\t\tRUSTY_VESSEL_RecordSpec_add_field_display(spec, \"{}\", \"{}\");",
                c_escape(&field.name),
                c_escape(disp),
            )
            .unwrap();
        }
        if field.prefix {
            writeln!(
                out,
                "\t\tRUSTY_VESSEL_RecordSpec_set_field_prefix(spec, \"{}\");",
                c_escape(&field.name),
            )
            .unwrap();
        }
        for variant in &field.variants {
            if let Some(text) = variant.text() {
                writeln!(
                    out,
                    "\t\tRUSTY_VESSEL_RecordSpec_add_field_variant_text(spec, \"{}\", \"{}\", \"{}\");",
                    c_escape(&field.name),
                    c_escape(variant.name()),
                    c_escape(text),
                )
                .unwrap();
            }
            if let Some(doc) = variant.doc() {
                writeln!(
                    out,
                    "\t\tRUSTY_VESSEL_RecordSpec_add_field_variant_doc(spec, \"{}\", \"{}\", \"{}\");",
                    c_escape(&field.name),
                    c_escape(variant.name()),
                    c_escape(doc),
                )
                .unwrap();
            }
        }
    }

    writeln!(
        out,
        "\t\tresult = RUSTY_VESSEL_Server_register_record_type(server, spec);"
    )
    .unwrap();
    writeln!(out, "\t\tRUSTY_VESSEL_RecordSpec_destroy(&spec);").unwrap();
    // Scrub last_error: the codegen wrapper hides the General
    // contract from its downstream consumers, so it clears the TLS
    // detail and rewrites the slot to Other (an equally-failed
    // sentinel that carries no string obligation).
    writeln!(out, "\t\tif (result == RUSTY_VESSEL_E_GENERAL) {{").unwrap();
    writeln!(out, "\t\t\tRUSTY_VESSEL_last_error_clear();").unwrap();
    writeln!(out, "\t\t\tresult = RUSTY_VESSEL_E_OTHER;").unwrap();
    writeln!(out, "\t\t}}").unwrap();
    writeln!(out, "\t}}").unwrap();
    writeln!(
        out,
        "\t__atomic_store_n(&{global}, result, __ATOMIC_RELAXED);"
    )
    .unwrap();
    writeln!(out, "\treturn result;").unwrap();
    writeln!(out, "}}\n").unwrap();
}

/// Emit the per-record `static inline` helpers (`_validate` for
/// shapes that need it, `_fill` for shapes that have any bytes to
/// write). The helpers are shared between the channel-side and
/// transaction-side wrappers and contain all of the per-field
/// validation and memcpy logic.
fn emit_record_helpers(out: &mut String, module: &str, r: &EmitRecord<'_>) {
    match record_shape(r) {
        RecordShape::Fixed => {
            if r.total_size == 0 {
                return;
            }
            emit_fixed_fill_helper(out, module, r);
            writeln!(out).unwrap();
        }
        RecordShape::HasStr => {
            emit_has_str_validate_helper(out, module, r);
            writeln!(out).unwrap();
            emit_has_str_fill_helper(out, module, r);
            writeln!(out).unwrap();
        }
        RecordShape::Text => {
            emit_text_validate_helper(out, module, r);
            writeln!(out).unwrap();
            emit_text_fill_helper(out, module, r);
            writeln!(out).unwrap();
        }
    }
}

fn fill_helper_name(module: &str, name: &str) -> String {
    format!("rusty_vessel_fill_{module}_{name}")
}

fn validate_helper_name(module: &str, name: &str) -> String {
    format!("rusty_vessel_validate_{module}_{name}")
}

/// Fill helper for Fixed-shape records: one memcpy per field at its
/// codegen-known offset. No validation is needed; the total size is
/// a compile-time constant baked into the wrapper. Records with
/// optional fields zero the fixed area first so absent slots and the
/// presence bitmap start cleared, then set a presence bit per
/// present field.
fn emit_fixed_fill_helper(out: &mut String, module: &str, r: &EmitRecord<'_>) {
    let helper = fill_helper_name(module, &r.symbol);
    write!(out, "static inline void\n{helper}(uint8_t *_p").unwrap();
    for field in &r.fields {
        let (c_type, _) = c_type_for_field(field);
        let name = field.name.as_str();
        write!(out, ", {}", render_arg(c_type, name)).unwrap();
    }
    writeln!(out, ") {{").unwrap();
    if r.fields.iter().any(|f| f.is_optional()) {
        writeln!(out, "\tmemset(_p, 0, {});", r.total_size).unwrap();
    }
    for field in &r.fields {
        emit_fixed_field_memcpy(out, field);
    }
    writeln!(out, "}}").unwrap();
}

/// memcpy for one fixed-width field. All currently-supported
/// fixed-width fields use the pass-by-value form; the IP type
/// (`RUSTY_VESSEL_Ip`) is a `[u8; 16]` aggregate whose in-memory layout
/// matches the wire form, so taking `&arg` and copying `size` bytes
/// is correct for primitives, enums, and IPs alike. Optional fields
/// arrive by pointer: present writes value + presence bit, absent
/// leaves the pre-zeroed slot and bit untouched.
fn emit_fixed_field_memcpy(out: &mut String, field: &FieldDescriptor) {
    let (_, form) = c_type_for_field(field);
    let name = field.name.as_str();
    let offset = field.offset;
    let size = field.field_type.size();
    match form {
        ArgForm::Value => match field.presence {
            Some(bit) => {
                writeln!(out, "\tif ({name} != NULL) {{").unwrap();
                writeln!(out, "\t\tmemcpy(_p + {offset}, {name}, {size});").unwrap();
                writeln!(out, "\t\t_p[{}] |= {:#x};", bit.byte_offset, bit.mask).unwrap();
                writeln!(out, "\t}}").unwrap();
            }
            None => {
                writeln!(out, "\tmemcpy(_p + {offset}, &{name}, {size});").unwrap();
            }
        },
        ArgForm::Txt => {
            unreachable!("emit_fixed_field_memcpy called on Txt-form field");
        }
    }
}

/// Validate helper for HasStr-shape records. Validates each `%s`
/// argument via `rusty_vessel_txt_len`, writes each length through its
/// out-parameter, then fits the record to `_budget` before computing
/// the variable-area total and adding it to the codegen-known fixed
/// area size to produce `*_total`. Returns `RUSTY_VESSEL_E_OK` on success,
/// the error forwarded from `rusty_vessel_txt_len` (currently always
/// `RUSTY_VESSEL_E_INVALID_ARG`) on the first invalid argument, or
/// `RUSTY_VESSEL_E_OVERSIZED` when not even the fixed area and one length
/// prefix per present string will fit.
///
/// Each string's length is rewritten to what it was granted, so the
/// fill helper sees the record as it will be written; `*_<name>_cut`
/// says whether that cut it short.
fn emit_has_str_validate_helper(out: &mut String, module: &str, r: &EmitRecord<'_>) {
    let helper = validate_helper_name(module, &r.symbol);
    let fixed_size = r.total_size;
    write!(
        out,
        "static inline RUSTY_VESSEL_Error\n{helper}(size_t _budget"
    )
    .unwrap();
    for field in r.fields.iter().filter(|f| f.field_type == FieldType::Str) {
        let name = field.name.as_str();
        write!(out, ", RUSTY_VESSEL_Txt {name}").unwrap();
    }
    for field in r.fields.iter().filter(|f| f.field_type == FieldType::Str) {
        let name = field.name.as_str();
        write!(out, ", size_t *_{name}_len, int *_{name}_cut").unwrap();
    }
    writeln!(out, ", size_t *_total) {{").unwrap();
    let mut first_probe = true;
    for field in r.fields.iter().filter(|f| f.field_type == FieldType::Str) {
        let name = field.name.as_str();
        // NULL means absent: rejected on mandatory fields, while
        // rusty_vessel_txt_len already passes it through for optional ones.
        if !field.is_optional() {
            writeln!(
                out,
                "\tif ({name}.b == NULL) return RUSTY_VESSEL_E_INVALID_ARG;"
            )
            .unwrap();
        }
        let lhs = if first_probe {
            "RUSTY_VESSEL_Error _e ="
        } else {
            "_e ="
        };
        first_probe = false;
        writeln!(
            out,
            "\t{lhs} rusty_vessel_txt_len({name}, UINT16_MAX, _{name}_len);"
        )
        .unwrap();
        writeln!(out, "\tif (_e != RUSTY_VESSEL_E_OK) return _e;").unwrap();
    }
    // Every present string is owed its two-byte length prefix before
    // any of them competes for the rest; a budget short of that floor
    // describes a record no amount of cutting could fit.
    let floor_expr = r
        .fields
        .iter()
        .filter(|f| f.field_type == FieldType::Str)
        .map(|f| {
            let name = f.name.as_str();
            if f.is_optional() {
                format!("({name}.b != NULL ? 2 : 0)")
            } else {
                "2".to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" + ");
    writeln!(out, "\tsize_t _floor = {fixed_size} + ({floor_expr});").unwrap();
    writeln!(
        out,
        "\tif (_floor > _budget) return RUSTY_VESSEL_E_OVERSIZED;"
    )
    .unwrap();
    writeln!(out, "\tsize_t _room = _budget - _floor;").unwrap();
    for field in r.fields.iter().filter(|f| f.field_type == FieldType::Str) {
        let name = field.name.as_str();
        let grant =
            format!("*_{name}_len = rusty_vessel_var_grant(*_{name}_len, &_room, _{name}_cut);");
        if field.is_optional() {
            writeln!(out, "\tif ({name}.b != NULL) {grant}").unwrap();
            writeln!(out, "\telse *_{name}_cut = 0;").unwrap();
        } else {
            writeln!(out, "\t{grant}").unwrap();
        }
    }

    let var_total_expr = r
        .fields
        .iter()
        .filter(|f| f.field_type == FieldType::Str)
        .map(|f| {
            let name = f.name.as_str();
            if f.is_optional() {
                format!("({name}.b != NULL ? ((2 + *_{name}_len + 1) & ~(size_t)1) : 0)")
            } else {
                format!("((2 + *_{name}_len + 1) & ~(size_t)1)")
            }
        })
        .collect::<Vec<_>>()
        .join(" + ");
    writeln!(out, "\t*_total = {fixed_size} + ({var_total_expr});").unwrap();
    writeln!(out, "\treturn RUSTY_VESSEL_E_OK;").unwrap();
    writeln!(out, "}}").unwrap();
}

/// Fill helper for HasStr-shape records. Writes the fixed-area
/// memcpys for non-str fields at their codegen-known offsets, then
/// writes each str field's u16 offset slot at its fixed-area slot
/// and the u16 length + bytes + odd-byte pad at the running var
/// cursor.
///
/// The fixed area is zeroed unconditionally, unlike the Fixed-shape
/// helper's optionals-only clear: a `%s` field brings a truncation
/// bitmap with it, and a reused node hands over whatever the previous
/// record left in those bytes.
fn emit_has_str_fill_helper(out: &mut String, module: &str, r: &EmitRecord<'_>) {
    let helper = fill_helper_name(module, &r.symbol);
    let fixed_size = r.total_size;
    write!(out, "static inline void\n{helper}(uint8_t *_p").unwrap();
    for field in &r.fields {
        let (c_type, _) = c_type_for_field(field);
        let name = field.name.as_str();
        write!(out, ", {}", render_arg(c_type, name)).unwrap();
        if field.field_type == FieldType::Str {
            write!(out, ", size_t _{name}_len, int _{name}_cut").unwrap();
        }
    }
    writeln!(out, ") {{").unwrap();

    writeln!(out, "\tmemset(_p, 0, {fixed_size});").unwrap();
    for field in r.fields.iter().filter(|f| f.field_type != FieldType::Str) {
        emit_fixed_field_memcpy(out, field);
    }

    writeln!(out, "\tsize_t _var_off = {fixed_size};").unwrap();
    for field in r.fields.iter().filter(|f| f.field_type == FieldType::Str) {
        let name = field.name.as_str();
        let slot_off = field.offset;
        let (open, indent) = match field.presence {
            Some(_) => (format!("\tif ({name}.b != NULL) {{"), "\t\t"),
            None => ("\t{".to_string(), "\t\t"),
        };
        writeln!(out, "{open}").unwrap();
        writeln!(out, "{indent}uint16_t _off = (uint16_t)_var_off;").unwrap();
        writeln!(out, "{indent}memcpy(_p + {slot_off}, &_off, 2);").unwrap();
        writeln!(out, "{indent}uint16_t _l = (uint16_t)_{name}_len;").unwrap();
        writeln!(out, "{indent}memcpy(_p + _var_off, &_l, 2);").unwrap();
        writeln!(
            out,
            "{indent}if (_{name}_len > 0) memcpy(_p + _var_off + 2, {name}.b, _{name}_len);"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}if (_{name}_len & 1) _p[_var_off + 2 + _{name}_len] = 0;"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}_var_off += (2 + _{name}_len + 1) & ~(size_t)1;"
        )
        .unwrap();
        if let Some(bit) = field.presence {
            writeln!(out, "{indent}_p[{}] |= {:#x};", bit.byte_offset, bit.mask).unwrap();
        }
        writeln!(out, "\t}}").unwrap();
        // Outside the presence block: an absent field is never cut, so
        // the flag is already 0 and the shape stays the same either way.
        if let Some(bit) = field.truncation {
            writeln!(
                out,
                "\tif (_{name}_cut) _p[{}] |= {:#x};",
                bit.byte_offset, bit.mask
            )
            .unwrap();
        }
    }
    writeln!(out, "}}").unwrap();
}

/// Validate helper for Text-shape records. Validates the three
/// `RUSTY_VESSEL_Txt` slices (prefix and delimiter capped at 255 by the
/// u8 length fields; value uncapped) and computes `*_total` as the
/// header size plus the three slice lengths. Returns `RUSTY_VESSEL_E_OK`
/// on success, or the error forwarded from `rusty_vessel_txt_len`
/// (currently always `RUSTY_VESSEL_E_INVALID_ARG`) on the first invalid
/// slice.
fn emit_text_validate_helper(out: &mut String, module: &str, r: &EmitRecord<'_>) {
    let helper = validate_helper_name(module, &r.symbol);
    let body = r.total_size + TEXT_HEADER_SIZE;
    writeln!(
        out,
        "static inline RUSTY_VESSEL_Error\n{helper}(size_t _budget, RUSTY_VESSEL_Txt prefix, RUSTY_VESSEL_Txt delimiter, \
         RUSTY_VESSEL_Txt value, size_t *_prefix_len, size_t *_delim_len, size_t *_value_len, \
         int *_value_cut, size_t *_total) {{"
    )
    .unwrap();
    writeln!(
        out,
        "\tRUSTY_VESSEL_Error _e = rusty_vessel_txt_len(prefix, 255, _prefix_len);"
    )
    .unwrap();
    writeln!(out, "\tif (_e != RUSTY_VESSEL_E_OK) return _e;").unwrap();
    writeln!(
        out,
        "\t_e = rusty_vessel_txt_len(delimiter, 255, _delim_len);"
    )
    .unwrap();
    writeln!(out, "\tif (_e != RUSTY_VESSEL_E_OK) return _e;").unwrap();
    writeln!(
        out,
        "\t_e = rusty_vessel_txt_len(value, SIZE_MAX, _value_len);"
    )
    .unwrap();
    writeln!(out, "\tif (_e != RUSTY_VESSEL_E_OK) return _e;").unwrap();
    // Prefix and delimiter are structure, not content: cutting them
    // would leave a record whose own header lies about where the value
    // starts. Only the value gives way. It carries no length prefix of
    // its own, running to the end of the record, so it takes the room
    // that is left whole rather than rounded.
    writeln!(
        out,
        "\tsize_t _floor = {body} + *_prefix_len + *_delim_len;"
    )
    .unwrap();
    writeln!(
        out,
        "\tif (_floor > _budget) return RUSTY_VESSEL_E_OVERSIZED;"
    )
    .unwrap();
    writeln!(out, "\t*_value_cut = *_value_len > _budget - _floor;").unwrap();
    writeln!(out, "\tif (*_value_cut) *_value_len = _budget - _floor;").unwrap();
    writeln!(out, "\t*_total = _floor + *_value_len;").unwrap();
    writeln!(out, "\treturn RUSTY_VESSEL_E_OK;").unwrap();
    writeln!(out, "}}").unwrap();
}

/// Fill helper for Text-shape records. Writes the `[truncation bitmap]
/// [u8 _prefix_len][u8 _delim_len][prefix bytes][delim bytes]
/// [value bytes]` layout.
fn emit_text_fill_helper(out: &mut String, module: &str, r: &EmitRecord<'_>) {
    let helper = fill_helper_name(module, &r.symbol);
    let hdr = r.total_size;
    let body = hdr + TEXT_HEADER_SIZE;
    writeln!(
        out,
        "static inline void\n{helper}(uint8_t *_p, RUSTY_VESSEL_Txt prefix, size_t _prefix_len, \
         RUSTY_VESSEL_Txt delimiter, size_t _delim_len, RUSTY_VESSEL_Txt value, size_t _value_len, \
         int _value_cut) {{"
    )
    .unwrap();
    writeln!(out, "\tmemset(_p, 0, {hdr});").unwrap();
    if let Some(bit) = r.fields[0].truncation {
        writeln!(
            out,
            "\tif (_value_cut) _p[{}] |= {:#x};",
            bit.byte_offset, bit.mask
        )
        .unwrap();
    }
    writeln!(out, "\t_p[{hdr}] = (uint8_t)_prefix_len;").unwrap();
    writeln!(out, "\t_p[{}] = (uint8_t)_delim_len;", hdr + 1).unwrap();
    writeln!(
        out,
        "\tif (_prefix_len > 0) memcpy(_p + {body}, prefix.b, _prefix_len);"
    )
    .unwrap();
    writeln!(
        out,
        "\tif (_delim_len > 0) memcpy(_p + {body} + _prefix_len, delimiter.b, _delim_len);"
    )
    .unwrap();
    writeln!(
        out,
        "\tif (_value_len > 0) memcpy(_p + {body} + _prefix_len + _delim_len, value.b, _value_len);"
    )
    .unwrap();
    writeln!(out, "}}").unwrap();
}

/// Emit the wrapper function for a record. The wrapper handles the
/// id-resolution dance and then delegates to the per-record
/// `_validate` / `_fill` helpers between the reserve and commit
/// calls.
fn emit_function(out: &mut String, module_upper: &str, module: &str, r: &EmitRecord<'_>) {
    writeln!(
        out,
        "{} {{",
        render_signature(module, r, LOG_PARAM, SigKind::Plain { with_ts: true })
    )
    .unwrap();
    emit_id_prelude(out, module_upper, r);

    match record_shape(r) {
        // A Fixed record's size is a compile-time constant and cannot
        // truncate, so it never reads the budget: reserve already
        // refuses what the limit forbids.
        RecordShape::Fixed => emit_fixed_wrapper_body(out, module, r),
        RecordShape::HasStr => emit_has_str_wrapper_body(out, module_upper, module, r),
        RecordShape::Text => emit_text_wrapper_body(out, module_upper, module, &r.symbol),
    }

    writeln!(out, "}}\n").unwrap();
}

/// Emit the opening of every binary wrapper body: resolve the log
/// handle, consult the consumer's per-record enable gate, then the
/// record id, auto-registering on a zero slot and bailing on a negative
/// one. Shared by the slice-taking wrapper and the formatted one. A
/// disabled record is a successful no-op that pays for nothing past the
/// gate, registration included.
fn emit_id_prelude(out: &mut String, module_upper: &str, r: &EmitRecord<'_>) {
    let global = r.mangled_id(module_upper);
    writeln!(
        out,
        "\tRUSTY_VESSEL_Log *_log = RUSTY_VESSEL_LOG_HANDLE(_logarg);"
    )
    .unwrap();
    writeln!(
        out,
        "\tif (_log == NULL) return RUSTY_VESSEL_E_INVALID_ARG;"
    )
    .unwrap();
    emit_enabled_gate(out, &r.symbol);
    writeln!(
        out,
        "\tRUSTY_VESSEL_RecordId _id = __atomic_load_n(&{global}, __ATOMIC_RELAXED);"
    )
    .unwrap();
    writeln!(out, "\tif (_id == 0) {{").unwrap();
    writeln!(
        out,
        "\t\t_id = register_{}(RUSTY_VESSEL_Log_server(_log));",
        r.symbol,
    )
    .unwrap();
    writeln!(out, "\t}}").unwrap();
    writeln!(out, "\tif (_id <= 0) return RUSTY_VESSEL_E_NOT_REGISTERED;").unwrap();
}

/// Emit the read of the module's cached record size limit into
/// `_budget`. Placed before the validate call, and so before the
/// consumer's critical section: the value is immutable for the bound
/// server's lifetime, and a record too large to write should be refused
/// without ever entering the hook.
///
/// The zero sentinel covers a writer that reaches here before its own
/// `register_` call has stored the limit, which costs that thread one
/// call and nothing after.
fn emit_budget_fetch(out: &mut String, module_upper: &str) {
    let global = max_record_global(module_upper);
    writeln!(
        out,
        "\tsize_t _budget = __atomic_load_n(&{global}, __ATOMIC_RELAXED);"
    )
    .unwrap();
    writeln!(
        out,
        "\tif (_budget == 0) _budget = \
         rusty_vessel_payload_budget(RUSTY_VESSEL_Server_max_record_size(RUSTY_VESSEL_Log_server(_log)));"
    )
    .unwrap();
}

/// Emit the `_vfmt_ts` function for a text record: the record's value is
/// rendered by `vsnprintf` straight into the reservation, with no
/// intermediate buffer.
///
/// The reservation asks for `_min` - the record with an empty value,
/// which is also the offset the value starts at - and passes `&_avail`,
/// so the tail hands over every byte it has left up to the record size
/// limit. `vsnprintf`'s return then says what the value wanted, and
/// `_len` settles what it gets: its exact length when that is under the
/// budget, one byte less than the budget when it is not, since the NUL
/// `vsnprintf` insists on writing occupies room the record cannot
/// commit.
///
/// The value is formatted a second time only when the reservation in
/// hand is too small for `_len`, so neither of the two common cases
/// pays for it: a value that fits the surplus is committed where it
/// lies, and a value cut against a roomy tail was already formatted
/// into exactly the span that survives, because the tail granted the
/// whole budget up front. Both passes `va_copy` the caller's list,
/// which is indeterminate after use.
///
/// The whole sequence sits in one consumer critical section: the retry
/// re-reserves inside it rather than leaving and re-entering, since the
/// hooks are the consumer's and a doubled critical section on a path
/// they cannot predict is the greater surprise.
///
/// With `split`, this is `_vfmt_split_ts` instead: the prefix and
/// delimiter are empty, so the whole text is formatted where the prefix
/// starts, and `rusty_vessel_text_split` then sets the two length bytes over
/// the text as it will be committed.
fn emit_text_fmt_function(
    out: &mut String,
    module_upper: &str,
    module: &str,
    r: &EmitRecord<'_>,
    split: bool,
) {
    let name = r.symbol.as_str();
    let kind = if split {
        SigKind::VFmtSplit
    } else {
        SigKind::VFmt
    };
    writeln!(out, "{} {{", render_signature(module, r, LOG_PARAM, kind)).unwrap();
    emit_id_prelude(out, module_upper, r);

    // An empty value Txt turns the existing validate helper into a
    // prefix/delimiter check that yields the empty-value size, and the
    // existing fill helper into one that writes the two length bytes
    // plus prefix and delimiter, leaving the formatted value in place.
    writeln!(out, "\tRUSTY_VESSEL_Txt _empty;").unwrap();
    writeln!(out, "\t_empty.b = NULL;").unwrap();
    writeln!(out, "\t_empty.e = NULL;").unwrap();
    writeln!(
        out,
        "\tsize_t _prefix_len, _delim_len, _value_len, _min, _avail, _len;"
    )
    .unwrap();
    writeln!(out, "\tuint8_t *_p;").unwrap();
    writeln!(out, "\tva_list _ap;").unwrap();
    writeln!(out, "\tint _n;").unwrap();
    writeln!(out, "\tint _value_cut = 0;").unwrap();
    emit_budget_fetch(out, module_upper);
    let validate = validate_helper_name(module, name);
    let (prefix, delimiter) = if split {
        ("_empty", "_empty")
    } else {
        ("prefix", "delimiter")
    };
    writeln!(
        out,
        "\tRUSTY_VESSEL_Error _e = {validate}(_budget, {prefix}, {delimiter}, _empty, &_prefix_len, &_delim_len, &_value_len, &_value_cut, &_min);"
    )
    .unwrap();
    writeln!(out, "\tif (_e != RUSTY_VESSEL_E_OK) return _e;").unwrap();

    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);").unwrap();
    writeln!(
        out,
        "\t_e = RUSTY_VESSEL_Log_reserve(_log, _id, _min, &_p, &_avail);"
    )
    .unwrap();
    writeln!(
        out,
        "\tif (_e != RUSTY_VESSEL_E_OK) {{ RUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg); return _e; }}"
    )
    .unwrap();
    writeln!(out, "\tva_copy(_ap, ap);").unwrap();
    writeln!(
        out,
        "\t_n = vsnprintf((char *)_p + _min, _avail - _min, fmt, _ap);"
    )
    .unwrap();
    writeln!(out, "\tva_end(_ap);").unwrap();
    // A negative return is an encoding error in the caller's format.
    writeln!(out, "\tif (_n < 0) {{").unwrap();
    writeln!(out, "\t\tRUSTY_VESSEL_Log_abandon(_log);").unwrap();
    writeln!(out, "\t\tRUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);").unwrap();
    writeln!(out, "\t\treturn RUSTY_VESSEL_E_INVALID_ARG;").unwrap();
    writeln!(out, "\t}}").unwrap();
    // What the record would like to be, then what the budget allows.
    // One byte of the room goes to the NUL vsnprintf insists on writing
    // and which never enters the record, so a value cut to fit keeps one
    // less than the room there is - and a budget with no room at all
    // leaves the value empty rather than eating into the delimiter.
    writeln!(out, "\t_len = _min + (size_t)_n;").unwrap();
    writeln!(out, "\tif (_n > 0 && _len >= _budget) {{").unwrap();
    writeln!(out, "\t\t_value_cut = 1;").unwrap();
    writeln!(out, "\t\t_len = _budget > _min + 1 ? _budget - 1 : _min;").unwrap();
    writeln!(out, "\t}}").unwrap();
    // Re-format only when the reservation in hand is too small for what
    // is going to be committed. A roomy tail granted the budget up
    // front, so the truncating case usually needs no second pass: the
    // first `vsnprintf` already filled exactly the span that survives.
    writeln!(out, "\tif (_n > 0 && _len > _min && _len + 1 > _avail) {{").unwrap();
    writeln!(out, "\t\tRUSTY_VESSEL_Log_abandon(_log);").unwrap();
    writeln!(
        out,
        "\t\t_e = RUSTY_VESSEL_Log_reserve(_log, _id, _len + 1, &_p, NULL);"
    )
    .unwrap();
    writeln!(
        out,
        "\t\tif (_e != RUSTY_VESSEL_E_OK) {{ RUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg); return _e; }}"
    )
    .unwrap();
    writeln!(out, "\t\tva_copy(_ap, ap);").unwrap();
    writeln!(
        out,
        "\t\t(void)vsnprintf((char *)_p + _min, _len - _min + 1, fmt, _ap);"
    )
    .unwrap();
    writeln!(out, "\t\tva_end(_ap);").unwrap();
    writeln!(out, "\t}}").unwrap();

    let fill = fill_helper_name(module, name);
    if split {
        // The prefix and delimiter are already in place in the text, so
        // the fill writes zero lengths and copies nothing, and the split
        // lengths are stored over them.
        let hdr = r.total_size;
        writeln!(
            out,
            "\trusty_vessel_text_split(_p + _min, _len - _min, sep, &_prefix_len, &_delim_len);"
        )
        .unwrap();
        writeln!(
            out,
            "\t{fill}(_p, _empty, 0, _empty, 0, _empty, 0, _value_cut);"
        )
        .unwrap();
        writeln!(out, "\t_p[{hdr}] = (uint8_t)_prefix_len;").unwrap();
        writeln!(out, "\t_p[{}] = (uint8_t)_delim_len;", hdr + 1).unwrap();
    } else {
        writeln!(
            out,
            "\t{fill}(_p, prefix, _prefix_len, delimiter, _delim_len, _empty, 0, _value_cut);"
        )
        .unwrap();
    }
    emit_note_truncated(out, Some("_value_cut"));
    writeln!(out, "\tRUSTY_VESSEL_Log_commit(_log, _len, _now);").unwrap();
    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);").unwrap();
    writeln!(out, "\treturn RUSTY_VESSEL_E_OK;").unwrap();
    writeln!(out, "}}\n").unwrap();
}

/// Emit the `_strands_ts` function for a text record: the value is the
/// concatenation of `n` C strings, copied straight into the reservation.
///
/// With `split`, this is `_strands_split_ts` instead: the prefix and
/// delimiter are empty, so the whole text is copied where the prefix
/// starts, and `rusty_vessel_text_split` then sets the two length bytes over
/// the text as it will be committed, as in `_vfmt_split_ts`.
fn emit_text_strands_function(
    out: &mut String,
    module_upper: &str,
    module: &str,
    r: &EmitRecord<'_>,
    split: bool,
) {
    let name = r.symbol.as_str();
    let (kind, parts, prefix, delimiter) = if split {
        (SigKind::StrandsSplit, "text", "_empty", "_empty")
    } else {
        (SigKind::Strands, "value", "prefix", "delimiter")
    };
    writeln!(out, "{} {{", render_signature(module, r, LOG_PARAM, kind)).unwrap();
    emit_id_prelude(out, module_upper, r);

    writeln!(out, "\tRUSTY_VESSEL_Txt _empty;").unwrap();
    writeln!(out, "\t_empty.b = NULL;").unwrap();
    writeln!(out, "\t_empty.e = NULL;").unwrap();
    writeln!(
        out,
        "\tsize_t _prefix_len, _delim_len, _value_len, _min, _room, _len, _ll;"
    )
    .unwrap();
    writeln!(out, "\tuint8_t *_p, *_d;").unwrap();
    writeln!(out, "\tint _i;").unwrap();
    writeln!(out, "\tint _value_cut = 0;").unwrap();
    // The array is caller data like the slices are, so a malformed one
    // is refused rather than asserted on. An empty strands passes: no
    // parts is an empty value, which a %t field can always hold.
    writeln!(
        out,
        "\tif (n < 0 || (n > 0 && {parts} == NULL)) return RUSTY_VESSEL_E_INVALID_ARG;"
    )
    .unwrap();
    emit_budget_fetch(out, module_upper);

    // The empty value turns the validate helper into a prefix/delimiter
    // check yielding `_min`, which is both the empty-value size and the
    // offset the value starts at.
    let validate = validate_helper_name(module, name);
    writeln!(
        out,
        "\tRUSTY_VESSEL_Error _e = {validate}(_budget, {prefix}, {delimiter}, _empty, &_prefix_len, &_delim_len, &_value_len, &_value_cut, &_min);"
    )
    .unwrap();
    writeln!(out, "\tif (_e != RUSTY_VESSEL_E_OK) return _e;").unwrap();

    writeln!(out, "\t_room = _budget - _min;").unwrap();
    writeln!(
        out,
        "\tfor (_i = 0, _len = 0; _i < n && _len < _room; _i++)"
    )
    .unwrap();
    writeln!(
        out,
        "\t\tif ({parts}[_i] != NULL) _len += strlen({parts}[_i]);"
    )
    .unwrap();
    writeln!(out, "\tif (_len > _room) {{").unwrap();
    writeln!(out, "\t\t_len = _room;").unwrap();
    writeln!(out, "\t\t_value_cut = 1;").unwrap();
    writeln!(out, "\t}}").unwrap();

    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);").unwrap();
    writeln!(
        out,
        "\t_e = RUSTY_VESSEL_Log_reserve(_log, _id, _min + _len, &_p, NULL);"
    )
    .unwrap();
    writeln!(
        out,
        "\tif (_e != RUSTY_VESSEL_E_OK) {{ RUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg); return _e; }}"
    )
    .unwrap();
    let fill = fill_helper_name(module, name);
    writeln!(
        out,
        "\t{fill}(_p, {prefix}, _prefix_len, {delimiter}, _delim_len, _empty, 0, _value_cut);"
    )
    .unwrap();
    writeln!(out, "\t_d = _p + _min;").unwrap();
    writeln!(out, "\t_room = _len;").unwrap();
    writeln!(out, "\tfor (_i = 0; _i < n && _room > 0; _i++) {{").unwrap();
    writeln!(out, "\t\tif ({parts}[_i] == NULL) continue;").unwrap();
    writeln!(out, "\t\t_ll = strlen({parts}[_i]);").unwrap();
    writeln!(out, "\t\tif (_ll > _room) _ll = _room;").unwrap();
    writeln!(out, "\t\tmemcpy(_d, {parts}[_i], _ll);").unwrap();
    writeln!(out, "\t\t_d += _ll;").unwrap();
    writeln!(out, "\t\t_room -= _ll;").unwrap();
    writeln!(out, "\t}}").unwrap();
    if split {
        // The fill wrote zero lengths, and the text now lies where the
        // prefix starts, so the split lengths are stored over them.
        let hdr = r.total_size;
        writeln!(
            out,
            "\trusty_vessel_text_split(_p + _min, _len, sep, &_prefix_len, &_delim_len);"
        )
        .unwrap();
        writeln!(out, "\t_p[{hdr}] = (uint8_t)_prefix_len;").unwrap();
        writeln!(out, "\t_p[{}] = (uint8_t)_delim_len;", hdr + 1).unwrap();
    }
    emit_note_truncated(out, Some("_value_cut"));
    writeln!(out, "\tRUSTY_VESSEL_Log_commit(_log, _min + _len, _now);").unwrap();
    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);").unwrap();
    writeln!(out, "\treturn RUSTY_VESSEL_E_OK;").unwrap();
    writeln!(out, "}}\n").unwrap();
}

/// Emit the reservation window shared by every binary body shape:
/// reserve `size` bytes, run `emit_fill`, commit. The window is bracketed
/// by the consumer critical-section hooks so a concurrently-written
/// channel can serialize it, and the sole failure path (a failed reserve)
/// leaves the hook before returning. `e_in_scope` is true when `_e` was
/// already declared by a preceding validate call. `truncated`, when
/// given, is a C expression that is nonzero if any field was cut, and
/// is reported to the runtime before the commit.
fn emit_reserve_commit(
    out: &mut String,
    size: &str,
    e_in_scope: bool,
    truncated: Option<&str>,
    emit_fill: impl FnOnce(&mut String),
) {
    let decl = if e_in_scope {
        ""
    } else {
        "RUSTY_VESSEL_Error "
    };
    writeln!(out, "\tuint8_t *_p;").unwrap();
    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);").unwrap();
    writeln!(
        out,
        "\t{decl}_e = RUSTY_VESSEL_Log_reserve(_log, _id, {size}, &_p, NULL);"
    )
    .unwrap();
    writeln!(
        out,
        "\tif (_e != RUSTY_VESSEL_E_OK) {{ RUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg); return _e; }}"
    )
    .unwrap();
    emit_fill(out);
    emit_note_truncated(out, truncated);
    writeln!(out, "\tRUSTY_VESSEL_Log_commit(_log, {size}, _now);").unwrap();
    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);").unwrap();
    writeln!(out, "\treturn RUSTY_VESSEL_E_OK;").unwrap();
}

/// Report a truncated record to the runtime, once, when `truncated`
/// names a C expression that is nonzero for it.
fn emit_note_truncated(out: &mut String, truncated: Option<&str>) {
    if let Some(expr) = truncated {
        writeln!(out, "\tif ({expr}) RUSTY_VESSEL_Log_note_truncated(_log);").unwrap();
    }
}

/// Wrapper body for Fixed records: reserve the codegen-known size,
/// call the fill helper (omitted when the record has no fields),
/// commit.
fn emit_fixed_wrapper_body(out: &mut String, module: &str, r: &EmitRecord<'_>) {
    let total = r.total_size;
    emit_reserve_commit(out, &total.to_string(), false, None, |out| {
        if total > 0 {
            let helper = fill_helper_name(module, &r.symbol);
            write!(out, "\t{helper}(_p").unwrap();
            for field in &r.fields {
                let name = field.name.as_str();
                write!(out, ", {name}").unwrap();
            }
            writeln!(out, ");").unwrap();
        }
    });
}

/// Wrapper body for HasStr records: declare per-str-field length
/// locals plus `total`, call the validate helper (forwarding its
/// `RUSTY_VESSEL_Error` directly on failure), reserve `total` bytes, call
/// the fill helper, commit.
fn emit_has_str_wrapper_body(
    out: &mut String,
    module_upper: &str,
    module: &str,
    r: &EmitRecord<'_>,
) {
    for field in r.fields.iter().filter(|f| f.field_type == FieldType::Str) {
        let name = field.name.as_str();
        writeln!(out, "\tsize_t _{name}_len;").unwrap();
        writeln!(out, "\tint _{name}_cut;").unwrap();
    }
    writeln!(out, "\tsize_t _total;").unwrap();
    emit_budget_fetch(out, module_upper);

    let validate = validate_helper_name(module, &r.symbol);
    write!(out, "\tRUSTY_VESSEL_Error _e = {validate}(_budget").unwrap();
    for field in r.fields.iter().filter(|f| f.field_type == FieldType::Str) {
        let name = field.name.as_str();
        write!(out, ", {name}").unwrap();
    }
    for field in r.fields.iter().filter(|f| f.field_type == FieldType::Str) {
        let name = field.name.as_str();
        write!(out, ", &_{name}_len, &_{name}_cut").unwrap();
    }
    writeln!(out, ", &_total);").unwrap();
    writeln!(out, "\tif (_e != RUSTY_VESSEL_E_OK) return _e;").unwrap();

    let any_cut = r
        .fields
        .iter()
        .filter(|f| f.field_type == FieldType::Str)
        .map(|f| format!("_{}_cut", f.name))
        .collect::<Vec<_>>()
        .join(" || ");
    emit_reserve_commit(out, "_total", true, Some(&any_cut), |out| {
        let fill = fill_helper_name(module, &r.symbol);
        write!(out, "\t{fill}(_p").unwrap();
        for field in &r.fields {
            let name = field.name.as_str();
            write!(out, ", {name}").unwrap();
            if field.field_type == FieldType::Str {
                write!(out, ", _{name}_len, _{name}_cut").unwrap();
            }
        }
        writeln!(out, ");").unwrap();
    });
}

/// Wrapper body for Text records: declare the three length locals
/// plus `total`, call the validate helper (forwarding its
/// `RUSTY_VESSEL_Error` directly on failure), reserve `total` bytes, call
/// the fill helper, commit.
fn emit_text_wrapper_body(out: &mut String, module_upper: &str, module: &str, name: &str) {
    writeln!(out, "\tsize_t _prefix_len, _delim_len, _value_len, _total;").unwrap();
    writeln!(out, "\tint _value_cut;").unwrap();
    emit_budget_fetch(out, module_upper);
    let validate = validate_helper_name(module, name);
    writeln!(
        out,
        "\tRUSTY_VESSEL_Error _e = {validate}(_budget, prefix, delimiter, value, &_prefix_len, &_delim_len, &_value_len, &_value_cut, &_total);"
    )
    .unwrap();
    writeln!(out, "\tif (_e != RUSTY_VESSEL_E_OK) return _e;").unwrap();
    emit_reserve_commit(out, "_total", true, Some("_value_cut"), |out| {
        let fill = fill_helper_name(module, name);
        writeln!(
            out,
            "\t{fill}(_p, prefix, _prefix_len, delimiter, _delim_len, value, _value_len, _value_cut);"
        )
        .unwrap();
    });
}

/// Render schema-supplied text as `/* ... */` comment lines.
///
/// Docs are free-form by design, so nothing upstream stops one containing
/// `*/`, which would close the comment early and hand whatever follows to
/// the C compiler as code. `*/` becomes `* /` and `/*` becomes `/ *` - the
/// latter only to avoid `-Wcomment` warnings in consumers built with
/// `-Wall`, since a nested `/*` is not an escape. Control characters are
/// dropped rather than escaped: a comment is not a string literal, so
/// `\n`-style escapes would render literally. One comment per input line,
/// with blank lines preserved so paragraph breaks survive.
fn c_comment_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| {
            let stripped: String = line
                .chars()
                .filter(|c| !c.is_control() || *c == '\t')
                .collect();
            stripped.replace("*/", "* /").replace("/*", "/ *")
        })
        .collect()
}

/// Write `text` as one `/* ... */` line per input line, sanitized by
/// [`c_comment_lines`], each prefixed with `indent`.
fn write_comment(out: &mut String, indent: &str, text: &str) {
    for line in c_comment_lines(text) {
        writeln!(out, "{indent}/* {line} */").unwrap();
    }
}

/// Write each documented field of `r` as one `/* name: doc */` comment,
/// for placement directly above the prototype whose parameters they name.
///
/// A field's doc has no anchor of its own the way a variant's has its
/// selector constant - the prototype is a single line carrying every field
/// as a parameter - so the field name leads the comment to bind the two.
/// Continuation lines of a multi-line doc are indented to the width of that
/// lead-in, keeping the association visible.
fn write_field_docs(out: &mut String, r: &EmitRecord<'_>) {
    for field in &r.fields {
        let Some(doc) = field.doc.as_deref() else {
            continue;
        };
        let name = field.name.as_str();
        let lead = format!("{name}: ");
        let pad = " ".repeat(lead.len());
        for (i, line) in c_comment_lines(doc).into_iter().enumerate() {
            let prefix = if i == 0 { lead.as_str() } else { pad.as_str() };
            writeln!(out, "/* {prefix}{line} */").unwrap();
        }
    }
}

/// Minimal C string-literal escape: handles backslash, double-quote,
/// and the common control characters likely to appear in `doc` /
/// `display` text. Other bytes pass through.
pub fn c_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

/// Render one X-macro record table: a row per record invoking the
/// consumer's `RUSTY_VESSEL_RECORD(sym, SYM, name, doc)` with the record's C
/// symbol fragment, its uppercase spelling, the record name as declared
/// (a string literal, dotted where the schema is), and the doc string.
/// The macro is required. `source` names the input file a per-source table spans;
/// `None` renders the union table across every source.
pub fn table(module: &str, source: Option<&str>, records: &[RecordEntry]) -> String {
    let mut out = String::new();
    let span = match source {
        Some(file) => format!("the records defined in {file}"),
        None => "all records across every source file".to_string(),
    };
    writeln!(
        out,
        "/* Generated by rusty-vessel-codegen. DO NOT EDIT. */\n\
         /*\n\
          * Record table for module {module}: {span}.\n\
          * Define RUSTY_VESSEL_RECORD(sym, SYM, name, doc) before including; the\n\
          * macro is undefined again at the end of this file.\n\
          */\n\
         #ifndef RUSTY_VESSEL_RECORD\n\
         #error \"define RUSTY_VESSEL_RECORD(sym, SYM, name, doc) before including this table\"\n\
         #endif\n"
    )
    .unwrap();
    for r in records {
        let symbol = crate::schema::record_symbol(&r.name);
        writeln!(
            out,
            "RUSTY_VESSEL_RECORD({}, {}, \"{}\", \"{}\")",
            symbol,
            symbol.to_ascii_uppercase(),
            c_escape(&r.name),
            c_escape(r.doc.as_deref().unwrap_or("")),
        )
        .unwrap();
    }
    writeln!(out, "\n#undef RUSTY_VESSEL_RECORD").unwrap();
    out
}

/// Pair each loaded record with its constructed format, canonical
/// hash, parsed field descriptors, and total reserved size so the
/// header and source emitters share the same view. `total_size` is
/// the *fixed-area* size; records with `%s` add a runtime-computed
/// variable area on top of it, records with `%t` ignore it entirely.
pub fn prepare<'a>(
    format_version: u32,
    records: &'a [RecordEntry],
) -> Result<Vec<EmitRecord<'a>>, String> {
    let mut prepared = Vec::with_capacity(records.len());
    for entry in records {
        let format = crate::schema::build_format(entry).expect("validated at load");
        let mut fields = match &format {
            Some(f) => rusty_vessel::node::parse_format(f).expect("validated at load"),
            None => Vec::new(),
        };
        // Apply each field's default render specifier from the schema
        // (validated at load), so the legacy emitter matches the runtime
        // default render.
        for field in &mut fields {
            let name = field.name.clone();
            let name_lower = name.to_ascii_lowercase();
            if let Some(fe) = entry
                .fields
                .iter()
                .find(|f| f.name.to_ascii_lowercase() == name_lower)
            {
                if let Some(disp) = &fe.display {
                    field.default_spec = Some(
                        rusty_vessel::node::parse_specifier(disp, &field.field_type)
                            .expect("validated at load"),
                    );
                }
                // The header comments the prototype's parameters with these.
                field.doc = fe.doc.clone();
                // Mirror the runtime: the prefix flag is what puts the `:`
                // into the default display, so the legacy renderer needs it
                // on the descriptor too.
                field.prefix = fe.prefix;
                // Mirror the runtime: carry per-variant display text onto
                // the descriptor (index-aligned with the Enum variant list)
                // so the legacy emitter renders text, not the identifier.
                if matches!(field.field_type, rusty_vessel::node::FieldType::Enum(_)) {
                    if fe.variants.iter().any(|v| v.text().is_some()) {
                        field.variant_texts = fe
                            .variants
                            .iter()
                            .map(|v| v.text().map(str::to_string))
                            .collect();
                    }
                    // Per-variant docs reach the header as comments above
                    // each selector constant.
                    if fe.variants.iter().any(|v| v.doc().is_some()) {
                        field.variant_docs = fe
                            .variants
                            .iter()
                            .map(|v| v.doc().map(str::to_string))
                            .collect();
                    }
                }
            }
        }
        let total_size = rusty_vessel::node::fixed_area_size(&fields);
        let hash = crate::hash::record_hash(format_version, entry, format.as_deref());
        prepared.push(EmitRecord {
            entry,
            symbol: crate::schema::record_symbol(&entry.name),
            format,
            hash,
            fields,
            total_size,
        });
    }
    Ok(prepared)
}

// --- Legacy (VSLb/VSL) emission -------------------------------------
//
// The legacy emitter produces the same public symbols and prototypes
// as the binary emitter (so call sites and the dispatch include are
// byte-for-byte unchanged), but the bodies forward to the consumer's
// printf-style logging primitives instead of reserving and packing a
// binary record. It depends on no Rusty Vessel runtime: the generated header
// includes a consumer-provided shim (`opts.include`) in place of
// `<rusty-vessel/rusty-vessel.h>`, and every record routes through the
// `RUSTY_VESSEL_LEGACY_LOG` macro that shim defines.
// Registration becomes a no-op (printf logging needs no record id).

/// Knobs for legacy emission, supplied from the CLI.
pub struct LegacyOpts<'a> {
    /// Header the generated `.c`/`.h` include in place of
    /// `<rusty-vessel/rusty-vessel.h>`. It must supply the `RUSTY_VESSEL_*`
    /// type shims and the `RUSTY_VESSEL_LEGACY_LOG` macro.
    pub include: &'a str,
    /// Prefix prepended to each record name to form the legacy tag
    /// enumerator passed to the log macro (e.g. `"SLT_"` yields
    /// `SLT_Debug`). Empty by default.
    pub tag_prefix: &'a str,
}

/// `rusty_vessel_variants_<module>_<record>_<field>` - the file-scope table
/// of variant display strings (per-variant text where declared, else the
/// identifier), backing both the legacy render path and the `_str`
/// accessor.
fn enum_display_table_name(module: &str, record: &str, field: &str) -> String {
    format!("rusty_vessel_variants_{module}_{record}_{field}")
}

/// `rusty_vessel_idents_<module>_<record>_<field>` - the file-scope table of
/// pure variant identifier strings, backing the `i` (Identifier) render path
/// and the `_ident` accessor.
fn enum_idents_table_name(module: &str, record: &str, field: &str) -> String {
    format!("rusty_vessel_idents_{module}_{record}_{field}")
}

/// `RUSTY_VESSEL_enum_<module>_<record>_<field>` - the public accessor base
/// name; the `_str` / `_ident` suffixes complete each function.
fn enum_accessor_base(module: &str, record: &str, field: &str) -> String {
    format!("RUSTY_VESSEL_enum_{module}_{record}_{field}")
}

/// Emit the two `static const char *const`[] tables for each enum field:
/// the display table (per-variant text, else identifier) and the
/// identifier table. When no text is declared the two tables hold the same
/// strings.
fn emit_enum_string_tables(out: &mut String, module: &str, r: &EmitRecord<'_>) {
    for field in &r.fields {
        let FieldType::Enum(variants) = &field.field_type else {
            continue;
        };
        let name = field.name.as_str();

        let display = enum_display_table_name(module, &r.symbol, name);
        write!(out, "static const char *const {display}[] = {{").unwrap();
        for (i, v) in variants.iter().enumerate() {
            if i > 0 {
                write!(out, ", ").unwrap();
            }
            let text = field
                .variant_texts
                .get(i)
                .and_then(|o| o.as_deref())
                .unwrap_or(v);
            write!(out, "\"{}\"", c_escape(text)).unwrap();
        }
        writeln!(out, "}};").unwrap();

        let idents = enum_idents_table_name(module, &r.symbol, name);
        write!(out, "static const char *const {idents}[] = {{").unwrap();
        for (i, v) in variants.iter().enumerate() {
            if i > 0 {
                write!(out, ", ").unwrap();
            }
            write!(out, "\"{}\"", c_escape(v)).unwrap();
        }
        writeln!(out, "}};").unwrap();
    }
}

/// Emit the `;`-terminated prototypes for the per-enum-field string
/// accessors into the header. Each enum field gets a `_str` (display
/// text, else identifier) and an `_ident` (identifier) accessor mapping a
/// stored value to its string, or `NULL` when out of range.
fn emit_enum_accessor_prototypes(out: &mut String, module: &str, r: &EmitRecord<'_>) {
    for field in &r.fields {
        if !matches!(field.field_type, FieldType::Enum(_)) {
            continue;
        }
        let name = field.name.as_str();
        let base = enum_accessor_base(module, &r.symbol, name);
        writeln!(
            out,
            "/* {name} variant -> display string / identifier, NULL if out of range */"
        )
        .unwrap();
        writeln!(out, "const char *{base}_str(unsigned value);").unwrap();
        writeln!(out, "const char *{base}_ident(unsigned value);").unwrap();
    }
}

/// Emit the definitions of the per-enum-field string accessors: `_str`
/// indexes the display table, `_ident` the identifier table. Both return
/// `NULL` for an out-of-range value.
fn emit_enum_accessors(out: &mut String, module: &str, r: &EmitRecord<'_>) {
    for field in &r.fields {
        let FieldType::Enum(variants) = &field.field_type else {
            continue;
        };
        let name = field.name.as_str();
        let base = enum_accessor_base(module, &r.symbol, name);
        let n = variants.len();
        let display = enum_display_table_name(module, &r.symbol, name);
        let idents = enum_idents_table_name(module, &r.symbol, name);
        writeln!(
            out,
            "const char *{base}_str(unsigned value) {{\n\
             \treturn value < {n} ? {display}[value] : NULL;\n\
             }}"
        )
        .unwrap();
        writeln!(
            out,
            "const char *{base}_ident(unsigned value) {{\n\
             \treturn value < {n} ? {idents}[value] : NULL;\n\
             }}"
        )
        .unwrap();
    }
}

/// Maximum optional fields per record in `--legacy` mode. Each record
/// enumerates one printf call per presence combination, so generated
/// code size is `2^n` in this count.
pub const LEGACY_MAX_OPTIONALS: usize = 6;

/// Reject `%t` text fields that are not the record's sole field: the
/// legacy renderer has no way to express them. `ip` fields and
/// unrepresentable specifiers are caught per-field during emission,
/// and only when the display actually renders them.
fn legacy_check_fields(r: &EmitRecord<'_>) -> Result<(), String> {
    for field in &r.fields {
        if matches!(field.field_type, FieldType::Text) && record_shape(r) != RecordShape::Text {
            let name = field.name.as_str();
            return Err(format!(
                "record {:?} field {name:?}: a text field must be the record's sole field",
                r.entry.name,
            ));
        }
    }
    Ok(())
}

/// The compiled display segments the legacy emitter renders, matching
/// the runtime: a custom `display` parses to literals plus ordered
/// field references with resolved specifiers; without one, the default
/// layout (which space-joins fields, eliding absent optionals).
fn legacy_segments(r: &EmitRecord<'_>) -> Vec<DisplaySegment> {
    match &r.entry.display {
        Some(d) => {
            rusty_vessel::node::parse_display_format(d, &r.fields).expect("validated at load")
        }
        None => rusty_vessel::node::default_display_segments(&r.fields),
    }
}

/// Field indices the display actually renders. `DefaultFields`
/// references every field; explicit `Field` segments reference only
/// those named, inside conditional groups as well as out.
fn legacy_referenced(segments: &[DisplaySegment], field_count: usize) -> BTreeSet<usize> {
    let mut set = BTreeSet::new();
    for seg in segments {
        match seg {
            DisplaySegment::Field(i, _) => {
                set.insert(*i);
            }
            DisplaySegment::DefaultFields => set.extend(0..field_count),
            DisplaySegment::Group(_, inner) => {
                set.extend(legacy_referenced(inner, field_count));
            }
            _ => {}
        }
    }
    set
}

/// Field indices a conditional group tests. They earn a presence bit and
/// count as used parameters like a rendered field, but never a printf
/// conversion: a `{!field: ... }` condition names a field the display
/// may render nowhere.
fn legacy_conditioned(segments: &[DisplaySegment]) -> BTreeSet<usize> {
    let mut set = BTreeSet::new();
    for seg in segments {
        if let DisplaySegment::Group(cond, inner) = seg {
            match cond {
                GroupCond::All(idxs) => set.extend(idxs.iter().copied()),
                GroupCond::Absent(idx) => {
                    set.insert(*idx);
                }
            }
            set.extend(legacy_conditioned(inner));
        }
    }
    set
}

/// printf conversion + argument expression for one rendered field under
/// `spec`. Optional scalars and enums arrive by pointer, hence the
/// `*{name}` form; a str's `RUSTY_VESSEL_Txt` is by-value either way. Errors
/// when the type+specifier pair has no faithful printf form.
fn legacy_conv_and_arg(
    module: &str,
    r: &EmitRecord<'_>,
    field: &FieldDescriptor,
    spec: &Specifier,
) -> Result<(String, String), String> {
    let name = field.name.as_str();
    let deref = if field.is_optional() { "*" } else { "" };
    let reject = |what: String| -> Result<(String, String), String> {
        Err(format!(
            "record {:?} field {name:?}: {what} is not supported in --legacy mode",
            r.entry.name,
        ))
    };
    // Integer base specifiers map to their exact printf equivalents.
    // Hex/octal on a *signed* field would need width control to match
    // the runtime's fixed-width two's complement, so reject those.
    //
    // A byte payload goes in untouched whatever its specifier says: the
    // bytes are the same either way, and legacy decides how to show them at
    // render time from the tag's binary flag.
    match &field.field_type {
        FieldType::U8 | FieldType::U16 | FieldType::U32 => {
            let conv = match spec {
                Specifier::Default | Specifier::Decimal => "u",
                Specifier::Hex => "x",
                Specifier::HexUpper => "X",
                Specifier::Octal => "o",
                other => return reject(format!("specifier {other:?}")),
            };
            Ok((format!("%{conv}"), format!("(unsigned){deref}{name}")))
        }
        FieldType::U64 => {
            let conv = match spec {
                Specifier::Default | Specifier::Decimal => "ju",
                Specifier::Hex => "jx",
                Specifier::HexUpper => "jX",
                Specifier::Octal => "jo",
                other => return reject(format!("specifier {other:?}")),
            };
            Ok((format!("%{conv}"), format!("(uintmax_t){deref}{name}")))
        }
        FieldType::I8 | FieldType::I16 | FieldType::I32 => match spec {
            Specifier::Default | Specifier::Decimal => {
                Ok(("%d".to_string(), format!("(int){deref}{name}")))
            }
            other => reject(format!("specifier {other:?} on a signed field")),
        },
        FieldType::I64 => match spec {
            Specifier::Default | Specifier::Decimal => {
                Ok(("%jd".to_string(), format!("(intmax_t){deref}{name}")))
            }
            other => reject(format!("specifier {other:?} on a signed field")),
        },
        FieldType::F32 | FieldType::F64 => {
            let conv = match spec {
                Specifier::Default => "%f".to_string(),
                Specifier::Precision(p) => format!("%.{p}f"),
                other => return reject(format!("specifier {other:?}")),
            };
            Ok((conv, format!("(double){deref}{name}")))
        }
        FieldType::Str => Ok(("%.*s".to_string(), format!("RUSTY_VESSEL_TXT_ARG({name})"))),
        FieldType::Enum(variants) => match spec {
            Specifier::Default => {
                let table = enum_display_table_name(module, &r.symbol, name);
                let n = variants.len();
                Ok((
                    "%s".to_string(),
                    format!("({deref}{name} < {n} ? {table}[{deref}{name}] : \"?\")"),
                ))
            }
            // Identifier renders the variant identifier, ignoring any text
            // override, by indexing the idents table.
            Specifier::Identifier => {
                let table = enum_idents_table_name(module, &r.symbol, name);
                let n = variants.len();
                Ok((
                    "%s".to_string(),
                    format!("({deref}{name} < {n} ? {table}[{deref}{name}] : \"?\")"),
                ))
            }
            // Decimal renders the raw enumerator, matching the runtime.
            Specifier::Decimal => Ok(("%u".to_string(), format!("(unsigned){deref}{name}"))),
            other => reject(format!("specifier {other:?} on an enum field")),
        },
        FieldType::IpAddr => match spec {
            // The consumer's shim formats the 16 ip bytes into a
            // caller-owned scratch buffer (declared by the emitter) and
            // returns it for the `%s`.
            Specifier::Default => {
                let accessor = if field.is_optional() {
                    format!("{name}->bytes")
                } else {
                    format!("{name}.bytes")
                };
                Ok((
                    "%s".to_string(),
                    format!(
                        "RUSTY_VESSEL_LEGACY_IP(_ipbuf_{name}, sizeof _ipbuf_{name}, {accessor})"
                    ),
                ))
            }
            // Raw-hex of the 16 bytes has no single printf form.
            other => reject(format!("specifier {other:?} on an ip field")),
        },
        // Legacy cannot printf ISO-8601, so the default substitutes
        // varnishlog's six-decimal epoch-seconds convention.
        FieldType::Timestamp => {
            let conv = match spec {
                Specifier::Default => "%.6f".to_string(),
                Specifier::Precision(p) => format!("%.{p}f"),
                other => return reject(format!("specifier {other:?} on a timestamp field")),
            };
            Ok((conv, format!("((double){deref}{name} / 1e6)")))
        }
        FieldType::Text => unreachable!("text handled as RecordShape::Text"),
    }
}

/// Push a display literal into the printf format string: escape it for
/// the C string literal, then double `%` so printf treats it as text.
fn push_legacy_literal(fmt: &mut String, s: &str) {
    fmt.push_str(&c_escape(s).replace('%', "%%"));
}

/// Format string + argument expressions for one presence combination,
/// rendered by walking the display segments. A combination printing
/// nothing uses `"%s", ""`.
fn legacy_combination(
    module: &str,
    r: &EmitRecord<'_>,
    segments: &[DisplaySegment],
    opt_bit: &HashMap<usize, u32>,
    mask: u32,
) -> Result<(String, Vec<String>), String> {
    let (mut fmt, mut args) = legacy_walk(module, r, segments, opt_bit, mask)?;
    if fmt.is_empty() {
        fmt.push_str("%s");
        args.push("\"\"".to_string());
    }
    Ok((fmt, args))
}

/// Walk display segments for one presence combination. Literals are
/// emitted verbatim; a referenced field is emitted only when present in
/// `mask` (mandatory fields are always present); `DefaultFields`
/// space-joins present fields, eliding the separator of absent ones. A
/// conditional group resolves against the same mask, so its literals are
/// kept or dropped at build time and the C code carries no test of its
/// own.
fn legacy_walk(
    module: &str,
    r: &EmitRecord<'_>,
    segments: &[DisplaySegment],
    opt_bit: &HashMap<usize, u32>,
    mask: u32,
) -> Result<(String, Vec<String>), String> {
    let mut fmt = String::new();
    let mut args: Vec<String> = Vec::new();
    let present =
        |idx: usize| -> bool { opt_bit.get(&idx).is_none_or(|bit| mask & (1 << bit) != 0) };

    for seg in segments {
        match seg {
            DisplaySegment::Literal(s) => push_legacy_literal(&mut fmt, s),
            DisplaySegment::Field(idx, spec) => {
                if !present(*idx) {
                    continue;
                }
                let (conv, arg) = legacy_conv_and_arg(module, r, &r.fields[*idx], spec)?;
                fmt.push_str(&conv);
                args.push(arg);
            }
            DisplaySegment::DefaultFields => {
                let mut prev: Option<&FieldDescriptor> = None;
                for (idx, field) in r.fields.iter().enumerate() {
                    if !present(idx) {
                        continue;
                    }
                    if let Some(prev) = prev {
                        push_legacy_literal(&mut fmt, &rusty_vessel::node::default_separator(prev));
                    }
                    prev = Some(field);
                    let spec = field.default_spec.clone().unwrap_or(Specifier::Default);
                    let (conv, arg) = legacy_conv_and_arg(module, r, field, &spec)?;
                    fmt.push_str(&conv);
                    args.push(arg);
                }
            }
            DisplaySegment::Group(cond, inner) => {
                if !rusty_vessel::node::group_condition_met(cond, present) {
                    continue;
                }
                let (sub_fmt, sub_args) = legacy_walk(module, r, inner, opt_bit, mask)?;
                fmt.push_str(&sub_fmt);
                args.extend(sub_args);
            }
            // Only arises for field-less records (no data): renders empty.
            DisplaySegment::RawHex => {}
        }
    }
    Ok((fmt, args))
}

/// Emit one legacy wrapper. The body renders the record's display
/// (custom or default) via printf. Fields the display never references
/// get a `(void)` cast to silence unused-parameter warnings, since the
/// signature is fixed to match the binary emitter. Records that render
/// optional fields compute a presence bitmask (one bit per optional the
/// display *renders or tests*, in declaration order) and switch to the
/// printf call specialized for that combination.
/// This emits the extern `_ts` variant; the plain wrapper is a header
/// `static inline` forwarder. The `_ts` body ignores its timestamp cell
/// (`(void)_now`) — the VSLb/VSL path stamps time itself — but accepts it
/// for symbol parity with the binary backend.
fn emit_legacy_function(
    out: &mut String,
    module: &str,
    r: &EmitRecord<'_>,
    opts: &LegacyOpts<'_>,
) -> Result<(), String> {
    legacy_check_fields(r)?;
    let tag = format!("{}{}", opts.tag_prefix, r.symbol);
    // The VSLb call expression, without the surrounding return/assignment
    // so the caller can bracket it with the critical-section hooks.
    let legacy_call = |fmt: &str, args: &[String]| -> String {
        let mut call = format!("RUSTY_VESSEL_LEGACY_LOG(_log, {tag}, \"{fmt}\"");
        for a in args {
            write!(call, ", {a}").unwrap();
        }
        call.push(')');
        call
    };
    // Bracket a single VSLb call: enter the hook, capture the result,
    // leave, return. Shared by the Text and no-optionals shapes.
    let emit_bracketed = |out: &mut String, call: &str| {
        writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);").unwrap();
        writeln!(out, "\tRUSTY_VESSEL_Error _e = {call};").unwrap();
        writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);").unwrap();
        writeln!(out, "\treturn _e;").unwrap();
    };

    writeln!(
        out,
        "{} {{",
        render_signature(module, r, LOG_PARAM, SigKind::Plain { with_ts: true })
    )
    .unwrap();
    writeln!(
        out,
        "\tRUSTY_VESSEL_Log *_log = RUSTY_VESSEL_LOG_HANDLE(_logarg);"
    )
    .unwrap();
    writeln!(
        out,
        "\tif (_log == NULL) return RUSTY_VESSEL_E_INVALID_ARG;"
    )
    .unwrap();
    emit_enabled_gate(out, &r.symbol);
    // The legacy backend has no per-record timestamp cell; VSLb stamps
    // its own time. Accept the argument for symbol parity, then discard it.
    writeln!(out, "\t(void)_now;").unwrap();

    // A text record's three parts go in verbatim, and any display specifier
    // on the field is deliberately not consulted.
    if record_shape(r) == RecordShape::Text {
        let args: Vec<String> = ["prefix", "delimiter", "value"]
            .iter()
            .map(|s| format!("RUSTY_VESSEL_TXT_ARG({s})"))
            .collect();
        emit_bracketed(out, &legacy_call("%.*s%.*s%.*s", &args));
        writeln!(out, "}}\n").unwrap();
        emit_legacy_fmt_function(out, module, r, &tag, false);
        emit_legacy_fmt_function(out, module, r, &tag, true);
        emit_legacy_strands_function(out, module, r, &tag, false);
        emit_legacy_strands_function(out, module, r, &tag, true);
        return Ok(());
    }

    let segments = legacy_segments(r);
    let rendered = legacy_referenced(&segments, r.fields.len());
    // A conditional group may test a field it never renders, which still
    // needs a presence bit and still counts as a used parameter.
    let used: BTreeSet<usize> = rendered
        .union(&legacy_conditioned(&segments))
        .copied()
        .collect();

    // Rendered and tested optionals each take one presence bit, in
    // declaration order; the 2^k switch is bounded on this count, not the
    // record's total optionals.
    let ref_optionals: Vec<usize> = r
        .fields
        .iter()
        .enumerate()
        .filter(|(i, f)| f.is_optional() && used.contains(i))
        .map(|(i, _)| i)
        .collect();
    if ref_optionals.len() > LEGACY_MAX_OPTIONALS {
        return Err(format!(
            "record {:?}: {} rendered optional fields exceed the --legacy maximum of \
             {LEGACY_MAX_OPTIONALS} (one printf variant is generated per presence combination)",
            r.entry.name,
            ref_optionals.len(),
        ));
    }
    let opt_bit: HashMap<usize, u32> = ref_optionals
        .iter()
        .enumerate()
        .map(|(bit, &idx)| (idx, bit as u32))
        .collect();

    // A rendered ip field needs a caller-owned scratch buffer the
    // consumer's RUSTY_VESSEL_LEGACY_IP macro formats into; declare one per
    // referenced ip field before any statement.
    for (i, field) in r.fields.iter().enumerate() {
        if rendered.contains(&i) && matches!(field.field_type, FieldType::IpAddr) {
            let name = field.name.as_str();
            writeln!(out, "\tchar _ipbuf_{name}[RUSTY_VESSEL_LEGACY_IP_BUFSZ];").unwrap();
        }
    }

    // Fields the display neither renders nor tests are unused parameters.
    for (i, field) in r.fields.iter().enumerate() {
        if !used.contains(&i) {
            let name = field.name.as_str();
            writeln!(out, "\t(void){name};").unwrap();
        }
    }

    if ref_optionals.is_empty() {
        let (fmt, args) = legacy_combination(module, r, &segments, &opt_bit, 0)?;
        emit_bracketed(out, &legacy_call(&fmt, &args));
        writeln!(out, "}}\n").unwrap();
        return Ok(());
    }

    let terms: Vec<String> = ref_optionals
        .iter()
        .enumerate()
        .map(|(bit, &idx)| {
            let field = &r.fields[idx];
            let name = field.name.as_str();
            let test = if field.field_type == FieldType::Str {
                format!("{name}.b != NULL")
            } else {
                format!("{name} != NULL")
            };
            format!("({test} ? {}u : 0u)", 1u32 << bit)
        })
        .collect();
    writeln!(out, "\tunsigned _present = {};", terms.join(" | ")).unwrap();

    // The whole switch is bracketed once so the consumer hook wraps the
    // single VSLb call regardless of which presence combination fires.
    let full = (1u32 << ref_optionals.len()) - 1;
    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);").unwrap();
    writeln!(out, "\tRUSTY_VESSEL_Error _e;").unwrap();
    writeln!(out, "\tswitch (_present) {{").unwrap();
    for mask in 0..=full {
        let (fmt, args) = legacy_combination(module, r, &segments, &opt_bit, mask)?;
        // The all-present combination doubles as `default` so the switch
        // is exhaustive and `_e` is always assigned before use.
        if mask == full {
            write!(out, "\tdefault: ").unwrap();
        } else {
            write!(out, "\tcase {mask}: ").unwrap();
        }
        writeln!(out, "_e = {}; break;", legacy_call(&fmt, &args)).unwrap();
    }
    writeln!(out, "\t}}").unwrap();
    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);").unwrap();
    writeln!(out, "\treturn _e;").unwrap();
    writeln!(out, "}}\n").unwrap();
    Ok(())
}

/// Emit the legacy `_vfmt_ts` body for a text record. The consumer's
/// `RUSTY_VESSEL_LEGACY_LOG_VFMT` receives the prefix and delimiter
/// alongside the format and argument list, because only the consumer knows
/// what buffer its logging primitive can render into - the same division
/// that already leaves IP rendering to `RUSTY_VESSEL_LEGACY_IP`. The macro
/// is required rather than defaulted: a missing one is a build error in the
/// consumer's tree, where a default would silently truncate at a size
/// codegen picked for them.
///
/// With `split`, this is `_vfmt_split_ts` instead, which passes an empty
/// prefix and delimiter and ignores `sep`: the legacy log stores the
/// text whole, so a split would not change what it writes.
fn emit_legacy_fmt_function(
    out: &mut String,
    module: &str,
    r: &EmitRecord<'_>,
    tag: &str,
    split: bool,
) {
    let kind = if split {
        SigKind::VFmtSplit
    } else {
        SigKind::VFmt
    };
    writeln!(out, "{} {{", render_signature(module, r, LOG_PARAM, kind)).unwrap();
    writeln!(
        out,
        "\tRUSTY_VESSEL_Log *_log = RUSTY_VESSEL_LOG_HANDLE(_logarg);"
    )
    .unwrap();
    writeln!(
        out,
        "\tif (_log == NULL) return RUSTY_VESSEL_E_INVALID_ARG;"
    )
    .unwrap();
    emit_enabled_gate(out, &r.symbol);
    writeln!(out, "\t(void)_now;").unwrap();
    let (prefix, delimiter) = if split {
        writeln!(out, "\t(void)sep;").unwrap();
        writeln!(out, "\tRUSTY_VESSEL_Txt _empty;").unwrap();
        writeln!(out, "\t_empty.b = NULL;").unwrap();
        writeln!(out, "\t_empty.e = NULL;").unwrap();
        ("_empty", "_empty")
    } else {
        ("prefix", "delimiter")
    };
    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);").unwrap();
    writeln!(
        out,
        "\tRUSTY_VESSEL_Error _e = RUSTY_VESSEL_LEGACY_LOG_VFMT(_log, {tag}, {prefix}, {delimiter}, fmt, ap);"
    )
    .unwrap();
    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);").unwrap();
    writeln!(out, "\treturn _e;").unwrap();
    writeln!(out, "}}\n").unwrap();
}

/// Emit the legacy `_strands_ts` body for a text record. The parts go
/// to the consumer's `RUSTY_VESSEL_LEGACY_LOG_STRANDS` unconcatenated,
/// alongside the prefix and delimiter, for the same reason the format
/// does: joining them needs a buffer, and only the consumer knows which
/// one its logging primitive can use. Required rather than defaulted,
/// so a consumer that never wanted the entry point learns it at build
/// time instead of losing bytes to a size codegen picked.
///
/// With `split`, this is `_strands_split_ts` instead, which passes an
/// empty prefix and delimiter and ignores `sep`, as the legacy
/// `_vfmt_split_ts` does.
fn emit_legacy_strands_function(
    out: &mut String,
    module: &str,
    r: &EmitRecord<'_>,
    tag: &str,
    split: bool,
) {
    let kind = if split {
        SigKind::StrandsSplit
    } else {
        SigKind::Strands
    };
    writeln!(out, "{} {{", render_signature(module, r, LOG_PARAM, kind)).unwrap();
    writeln!(
        out,
        "\tRUSTY_VESSEL_Log *_log = RUSTY_VESSEL_LOG_HANDLE(_logarg);"
    )
    .unwrap();
    writeln!(
        out,
        "\tif (_log == NULL) return RUSTY_VESSEL_E_INVALID_ARG;"
    )
    .unwrap();
    emit_enabled_gate(out, &r.symbol);
    writeln!(out, "\t(void)_now;").unwrap();
    let (parts, prefix, delimiter) = if split {
        writeln!(out, "\t(void)sep;").unwrap();
        writeln!(out, "\tRUSTY_VESSEL_Txt _empty;").unwrap();
        writeln!(out, "\t_empty.b = NULL;").unwrap();
        writeln!(out, "\t_empty.e = NULL;").unwrap();
        ("text", "_empty", "_empty")
    } else {
        ("value", "prefix", "delimiter")
    };
    writeln!(
        out,
        "\tif (n < 0 || (n > 0 && {parts} == NULL)) return RUSTY_VESSEL_E_INVALID_ARG;"
    )
    .unwrap();
    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);").unwrap();
    writeln!(
        out,
        "\tRUSTY_VESSEL_Error _e = RUSTY_VESSEL_LEGACY_LOG_STRANDS(_log, {tag}, {prefix}, {delimiter}, {parts}, n);"
    )
    .unwrap();
    writeln!(out, "\tRUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);").unwrap();
    writeln!(out, "\treturn _e;").unwrap();
    writeln!(out, "}}\n").unwrap();
}

/// Legacy counterpart to [`header`]: same guard, prototypes, and
/// register/unbind surface, but it pulls in the consumer shim instead
/// of `<rusty-vessel/rusty-vessel.h>` and emits no record-id machinery or
/// FORMAT_VERSION assertion.
pub fn header_legacy(
    module: &str,
    basename: &str,
    records: &[EmitRecord<'_>],
    opts: &LegacyOpts<'_>,
) -> String {
    let module_upper = module.to_ascii_uppercase();
    let guard = include_guard(basename);
    let mut out = String::new();

    writeln!(
        out,
        "/* Generated by rusty-vessel-codegen --legacy. DO NOT EDIT. */\n\
         #ifndef {guard}\n\
         #define {guard}\n\
         \n\
         #include \"{}\"\n",
        opts.include,
    )
    .unwrap();
    writeln!(out, "#include <stdarg.h>\n").unwrap();
    emit_printf_attr_ifndef_default(&mut out);
    emit_log_macro_ifndef_defaults(&mut out);
    emit_logtime_typedef(&mut out);

    for r in records {
        if let Some(doc) = &r.entry.doc {
            write_comment(&mut out, "", doc);
        }
        emit_enum_constants(&mut out, &module_upper, r);
        write_field_docs(&mut out, r);
        emit_prototype(&mut out, module, r, LOG_PARAM);
        emit_enum_accessor_prototypes(&mut out, module, r);
        writeln!(out).unwrap();
    }

    writeln!(
        out,
        "int RUSTY_VESSEL_register_{module}(RUSTY_VESSEL_Server *server);"
    )
    .unwrap();
    writeln!(out, "void RUSTY_VESSEL_unbind_{module}(void);").unwrap();
    writeln!(out, "\n#endif /* {guard} */").unwrap();
    out
}

/// Legacy counterpart to [`source`]: no-op register/unbind plus the
/// printf-forwarding wrappers. Returns an error for any record the
/// legacy renderer cannot express (`ip` fields, or more than
/// [`LEGACY_MAX_OPTIONALS`] optional fields).
pub fn source_legacy(
    module: &str,
    basename: &str,
    records: &[EmitRecord<'_>],
    opts: &LegacyOpts<'_>,
) -> Result<String, String> {
    let mut out = String::new();

    writeln!(
        out,
        "/* Generated by rusty-vessel-codegen --legacy. DO NOT EDIT. */\n\
         #include <inttypes.h>\n\
         #include \"{basename}.h\"\n"
    )
    .unwrap();

    // Registration is a no-op: printf-style logging needs no per-record
    // id and binds to no server. The prototypes are kept so startup
    // code compiles identically in both modes.
    writeln!(
        out,
        "int RUSTY_VESSEL_register_{module}(RUSTY_VESSEL_Server *server) {{"
    )
    .unwrap();
    writeln!(out, "\t(void)server;").unwrap();
    writeln!(out, "\treturn 0;").unwrap();
    writeln!(out, "}}\n").unwrap();
    writeln!(out, "void RUSTY_VESSEL_unbind_{module}(void) {{").unwrap();
    writeln!(out, "}}\n").unwrap();

    for r in records {
        emit_enum_string_tables(&mut out, module, r);
        emit_enum_accessors(&mut out, module, r);
        emit_legacy_function(&mut out, module, r, opts)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_vessel::registry::{FieldEntry, VariantEntry};

    fn rec(name: &str) -> RecordEntry {
        RecordEntry {
            name: name.into(),
            doc: None,
            display: None,
            once: false,
            fields: Vec::new(),
            ..Default::default()
        }
    }

    /// Build an `EmitRecord` for tests: parses the format (if any)
    /// via the runtime parser to get field offsets, matching the
    /// shape `prepare()` produces in production.
    fn er<'a>(entry: &'a RecordEntry, format: Option<&str>, hash: &str) -> EmitRecord<'a> {
        let fields = match format {
            Some(f) => rusty_vessel::node::parse_format(f).expect("test format must parse"),
            None => Vec::new(),
        };
        let total_size = rusty_vessel::node::fixed_area_size(&fields);
        EmitRecord {
            entry,
            symbol: crate::schema::record_symbol(&entry.name),
            format: format.map(String::from),
            hash: hash.into(),
            fields,
            total_size,
        }
    }

    #[test]
    fn c_escape_basics() {
        assert_eq!(c_escape("hello"), "hello");
        assert_eq!(c_escape("\"quote\""), "\\\"quote\\\"");
        assert_eq!(c_escape("back\\slash"), "back\\\\slash");
        assert_eq!(c_escape("line\nbreak"), "line\\nbreak");
    }

    #[test]
    fn table_renders_rows_and_contract() {
        let mut a = rec("VCL_trace");
        a.doc = Some("One \"quoted\"\nline".to_string());
        let b = rec("pressure");
        let c = rec("http.req");
        let t = table("m", None, &[a, b, c]);
        // The union table's comment says it spans every source.
        assert!(t.contains("Record table for module m: all records across every source file."));
        // A row carries the symbol fragment, its uppercase spelling, the
        // name as declared, and the doc as an escaped string literal
        // (empty when absent). A dotted name keeps its dots only in the
        // string form.
        assert!(t.contains(
            "RUSTY_VESSEL_RECORD(VCL_trace, VCL_TRACE, \"VCL_trace\", \"One \\\"quoted\\\"\\nline\")"
        ));
        assert!(t.contains("RUSTY_VESSEL_RECORD(pressure, PRESSURE, \"pressure\", \"\")"));
        assert!(t.contains("RUSTY_VESSEL_RECORD(http_req, HTTP_REQ, \"http.req\", \"\")"));
        assert!(t.find("VCL_trace").unwrap() < t.find("pressure").unwrap());
        // The consumer macro is hard-required and consumed by the include.
        assert!(t.contains(
            "#ifndef RUSTY_VESSEL_RECORD\n\
             #error \"define RUSTY_VESSEL_RECORD(sym, SYM, name, doc) before including this table\"\n\
             #endif"
        ));
        assert!(t.ends_with("#undef RUSTY_VESSEL_RECORD\n"));
        // No include guard and no defaults: a table defines nothing itself.
        assert!(!t.contains("#define"));
    }

    #[test]
    fn table_names_its_source_file() {
        let t = table("m", Some("varnishd-rs.toml"), &[rec("event")]);
        assert!(t.contains("Record table for module m: the records defined in varnishd-rs.toml."));
        assert!(t.contains("RUSTY_VESSEL_RECORD(event, EVENT, \"event\", \"\")"));
    }

    #[test]
    fn header_contains_guard_and_static_assert() {
        let r = rec("temperature");
        let h = header(
            "varnishd",
            "varnishd",
            1,
            &[er(&r, Some("%f32:value"), "deadbeefcafe1234")],
            None,
        );
        assert!(h.contains("#ifndef VARNISHD_H"));
        assert!(h.contains("#define VARNISHD_H"));
        assert!(h.contains("_Static_assert(RUSTY_VESSEL_FORMAT_VERSION == 1"));
        assert!(h.contains(
            "extern RUSTY_VESSEL_RecordId RUSTY_VESSEL_ID_VARNISHD_TEMPERATURE_deadbeefcafe1234;"
        ));
        assert!(h.contains(
            "#define RUSTY_VESSEL_ID_VARNISHD_TEMPERATURE RUSTY_VESSEL_ID_VARNISHD_TEMPERATURE_deadbeefcafe1234"
        ));
        assert!(h.contains("int RUSTY_VESSEL_register_varnishd(RUSTY_VESSEL_Server *server);"));
        assert!(h.contains("void RUSTY_VESSEL_unbind_varnishd(void);"));
        assert!(h.contains("Release this module's server binding"));
        assert!(h.contains("Caller must serialize against concurrent"));
    }

    #[test]
    fn header_guard_follows_basename_not_module() {
        let r = rec("temperature");
        let h = header(
            "varnishd",
            "log_types",
            1,
            &[er(&r, Some("%f32:value"), "deadbeefcafe1234")],
            None,
        );
        assert!(h.contains("#ifndef LOG_TYPES_H"));
        assert!(h.contains("#define LOG_TYPES_H"));
        assert!(h.contains("#endif /* LOG_TYPES_H */"));
        assert!(!h.contains("VARNISHD_H"));
        assert!(h.contains("int RUSTY_VESSEL_register_varnishd(RUSTY_VESSEL_Server *server);"));
        assert!(h.contains("RUSTY_VESSEL_ID_VARNISHD_TEMPERATURE"));
    }

    #[test]
    fn header_guard_maps_basename_hyphens_to_underscores() {
        let r = rec("ping");
        let h = header(
            "cgtest",
            "rusty-vessel-cgtest",
            1,
            &[er(&r, None, "00ff00")],
            None,
        );
        assert!(h.contains("#ifndef RUSTY_VESSEL_CGTEST_H"));
        assert!(h.contains("#define RUSTY_VESSEL_CGTEST_H"));
        assert!(h.contains("#endif /* RUSTY_VESSEL_CGTEST_H */"));
        assert!(!h.contains("RUSTY-VESSEL-CGTEST"));
    }

    #[test]
    fn source_include_preserves_basename_hyphens() {
        let r = rec("ping");
        let c = source("cgtest", "rusty-vessel-cgtest", &[er(&r, None, "00ff00")]);
        assert!(c.contains("#include \"rusty-vessel-cgtest.h\""));
    }

    #[test]
    fn source_include_follows_basename_not_module() {
        let r = rec("ping");
        let c = source("varnishd", "log_types", &[er(&r, None, "0000ff")]);
        assert!(c.contains("#include \"log_types.h\""));
        assert!(!c.contains("#include \"varnishd.h\""));
        assert!(c.contains("int RUSTY_VESSEL_register_varnishd(RUSTY_VESSEL_Server *server) {"));
        assert!(c.contains("RUSTY_VESSEL_BOUND_SERVER_VARNISHD"));
    }

    #[test]
    fn source_emits_register_block_with_setters() {
        let r = RecordEntry {
            name: "Start".into(),
            doc: Some("kicks off".into()),
            display: Some("{kind}".into()),
            once: true,
            fields: vec![FieldEntry {
                name: "kind".into(),
                ty: "enum".into(),
                doc: Some("source kind".into()),
                variants: vec!["client".into(), "backend".into()],
                optional: false,
                display: Some("x".into()),
                prefix: false,
            }],
            ..Default::default()
        };
        let c = source(
            "mymod",
            "mymod",
            &[er(
                &r,
                Some("%enum(client,backend):kind"),
                "aaaaaaaaaaaaaaaa",
            )],
        );
        assert!(c.contains("#include \"mymod.h\""));
        assert!(c.contains("static RUSTY_VESSEL_ServerId RUSTY_VESSEL_BOUND_SERVER_MYMOD = 0;"));
        assert!(
            c.contains("RUSTY_VESSEL_RecordId RUSTY_VESSEL_ID_MYMOD_START_aaaaaaaaaaaaaaaa = 0;")
        );
        assert!(c.contains(
            "static RUSTY_VESSEL_RecordId register_Start(RUSTY_VESSEL_Server *server) {"
        ));
        assert!(c.contains("RUSTY_VESSEL_ServerId sid = RUSTY_VESSEL_Server_get_id(server);"));
        assert!(c.contains(
            "RUSTY_VESSEL_ServerId bound = __atomic_load_n(&RUSTY_VESSEL_BOUND_SERVER_MYMOD, __ATOMIC_RELAXED);"
        ));
        assert!(c.contains("if (bound == 0) {"));
        assert!(c.contains(
            "if (__atomic_compare_exchange_n(&RUSTY_VESSEL_BOUND_SERVER_MYMOD, &expected, sid, 0, __ATOMIC_RELAXED, __ATOMIC_RELAXED)) {"
        ));
        assert!(c.contains("bound = sid;"));
        assert!(c.contains("bound = expected;"));
        assert!(c.contains("if (bound != sid) {"));
        assert!(c.contains("return RUSTY_VESSEL_E_WRONG_INSTANCE;"));
        assert!(c.contains(
            "RUSTY_VESSEL_RecordId cur = __atomic_load_n(&RUSTY_VESSEL_ID_MYMOD_START_aaaaaaaaaaaaaaaa, __ATOMIC_RELAXED);"
        ));
        assert!(c.contains("if (cur > 0) return cur;"));
        assert!(c.contains("RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, \"Start\")"));
        assert!(
            c.contains("RUSTY_VESSEL_RecordSpec_set_format(spec, \"%enum(client,backend):kind\")")
        );
        assert!(c.contains("RUSTY_VESSEL_RecordSpec_set_display(spec, \"{kind}\")"));
        assert!(c.contains("RUSTY_VESSEL_RecordSpec_set_doc(spec, \"kicks off\")"));
        assert!(c.contains("RUSTY_VESSEL_RecordSpec_set_once(spec, true)"));
        assert!(
            c.contains("RUSTY_VESSEL_RecordSpec_add_field_doc(spec, \"kind\", \"source kind\")")
        );
        assert!(c.contains("RUSTY_VESSEL_RecordSpec_add_field_display(spec, \"kind\", \"x\")"));
        assert!(c.contains("result = RUSTY_VESSEL_Server_register_record_type(server, spec);"));
        assert!(c.contains("RUSTY_VESSEL_RecordSpec_destroy(&spec);"));
        assert!(c.contains("if (result == RUSTY_VESSEL_E_GENERAL) {"));
        assert!(c.contains("RUSTY_VESSEL_last_error_clear();"));
        assert!(c.contains("result = RUSTY_VESSEL_E_OTHER;"));
        assert!(c.contains(
            "__atomic_store_n(&RUSTY_VESSEL_ID_MYMOD_START_aaaaaaaaaaaaaaaa, result, __ATOMIC_RELAXED);"
        ));
        assert!(c.contains("int RUSTY_VESSEL_register_mymod(RUSTY_VESSEL_Server *server) {"));
        assert!(c.contains("if (register_Start(server) < 0) return -1;"));
        assert!(c.contains("void RUSTY_VESSEL_unbind_mymod(void) {"));
        assert!(
            c.contains("__atomic_store_n(&RUSTY_VESSEL_BOUND_SERVER_MYMOD, 0, __ATOMIC_RELAXED);")
        );
        assert!(c.contains(
            "__atomic_store_n(&RUSTY_VESSEL_ID_MYMOD_START_aaaaaaaaaaaaaaaa, 0, __ATOMIC_RELAXED);"
        ));
    }

    #[test]
    fn source_emits_field_prefix_setter() {
        let r = RecordEntry {
            name: "Header".into(),
            fields: vec![
                FieldEntry {
                    name: "name".into(),
                    ty: "str".into(),
                    prefix: true,
                    ..Default::default()
                },
                FieldEntry {
                    name: "value".into(),
                    ty: "str".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let c = source("m", "m", &[er(&r, Some("%s:name %s:value"), "abcdef")]);
        assert!(c.contains("RUSTY_VESSEL_RecordSpec_set_field_prefix(spec, \"name\")"));
        // Only the flagged field claims it.
        assert!(!c.contains("set_field_prefix(spec, \"value\")"));
    }

    #[test]
    fn source_emits_one_static_function_per_record() {
        let a = rec("alpha");
        let b = rec("beta");
        let recs = [
            er(&a, Some("%u8:n"), "111111"),
            er(&b, Some("%u8:n"), "222222"),
        ];
        let c = source("m", "m", &recs);
        assert!(c.contains(
            "static RUSTY_VESSEL_RecordId register_alpha(RUSTY_VESSEL_Server *server) {"
        ));
        assert!(
            c.contains("static RUSTY_VESSEL_RecordId register_beta(RUSTY_VESSEL_Server *server) {")
        );
        let body_start = c
            .find("int RUSTY_VESSEL_register_m(RUSTY_VESSEL_Server *server) {")
            .unwrap();
        let body = &c[body_start..];
        let a_pos = body
            .find("if (register_alpha(server) < 0) return -1;")
            .unwrap();
        let b_pos = body
            .find("if (register_beta(server) < 0) return -1;")
            .unwrap();
        assert!(a_pos < b_pos, "alpha must be called before beta");
    }

    #[test]
    fn source_omits_unset_setters() {
        let r = rec("plain");
        let c = source("m", "m", &[er(&r, None, "0123456789abcdef")]);
        assert!(!c.contains("set_format"));
        assert!(!c.contains("set_display"));
        assert!(!c.contains("set_doc"));
        assert!(!c.contains("set_once"));
        assert!(!c.contains("set_unlisted"));
        assert!(!c.contains("add_field_doc"));
        assert!(!c.contains("add_field_display"));
        assert!(!c.contains("set_field_prefix"));
    }

    #[test]
    fn source_emits_set_unlisted() {
        let mut r = rec("hidden");
        r.unlisted = true;
        let c = source("m", "m", &[er(&r, None, "0123456789abcdef")]);
        assert!(c.contains("RUSTY_VESSEL_RecordSpec_set_unlisted(spec, true)"));
    }

    fn fd(field_type: FieldType, optional: bool) -> FieldDescriptor {
        use rusty_vessel::node::PayloadBit;
        FieldDescriptor {
            offset: 0,
            field_type,
            name: "f".to_string(),
            doc: None,
            presence: optional.then_some(PayloadBit {
                byte_offset: 0,
                mask: 1,
            }),
            truncation: None,
            default_spec: None,
            variant_texts: Vec::new(),
            variant_docs: Vec::new(),
            prefix: false,
        }
    }

    #[test]
    fn c_type_for_field_supported_primitives() {
        use FieldType::*;
        assert_eq!(
            c_type_for_field(&fd(U8, false)),
            ("uint8_t", ArgForm::Value)
        );
        assert_eq!(
            c_type_for_field(&fd(I32, false)),
            ("int32_t", ArgForm::Value)
        );
        assert_eq!(c_type_for_field(&fd(F32, false)), ("float", ArgForm::Value));
        assert_eq!(
            c_type_for_field(&fd(F64, false)),
            ("double", ArgForm::Value)
        );
        assert_eq!(
            c_type_for_field(&fd(Enum(vec!["a".into()]), false)),
            ("uint8_t", ArgForm::Value),
        );
        assert_eq!(
            c_type_for_field(&fd(IpAddr, false)),
            ("RUSTY_VESSEL_Ip", ArgForm::Value)
        );
        assert_eq!(
            c_type_for_field(&fd(Timestamp, false)),
            ("int64_t", ArgForm::Value)
        );
    }

    #[test]
    fn c_type_for_field_optional_maps_to_pointer() {
        use FieldType::*;
        assert_eq!(
            c_type_for_field(&fd(U16, true)),
            ("const uint16_t *", ArgForm::Value)
        );
        assert_eq!(
            c_type_for_field(&fd(F64, true)),
            ("const double *", ArgForm::Value)
        );
        assert_eq!(
            c_type_for_field(&fd(Enum(vec!["a".into()]), true)),
            ("const uint8_t *", ArgForm::Value),
        );
        assert_eq!(
            c_type_for_field(&fd(IpAddr, true)),
            ("const RUSTY_VESSEL_Ip *", ArgForm::Value)
        );
        assert_eq!(
            c_type_for_field(&fd(Timestamp, true)),
            ("const int64_t *", ArgForm::Value)
        );
        assert_eq!(
            c_type_for_field(&fd(Str, true)),
            ("RUSTY_VESSEL_Txt", ArgForm::Txt)
        );
    }

    #[test]
    fn c_type_for_field_varlen_maps_to_txt() {
        assert_eq!(
            c_type_for_field(&fd(FieldType::Str, false)),
            ("RUSTY_VESSEL_Txt", ArgForm::Txt),
        );
        assert_eq!(
            c_type_for_field(&fd(FieldType::Text, false)),
            ("RUSTY_VESSEL_Txt", ArgForm::Txt),
        );
    }

    #[test]
    fn header_emits_log_prototype() {
        let r = RecordEntry {
            name: "event".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![
                FieldEntry {
                    name: "value".into(),
                    ty: "f32".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
                FieldEntry {
                    name: "unit".into(),
                    ty: "u8".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
            ],
            ..Default::default()
        };
        let h = header(
            "m",
            "m",
            1,
            &[er(&r, Some("%f32:value %u8:unit"), "abcdef")],
            None,
        );
        // The extern `_ts` variant is the prototype; the plain wrapper is a
        // header-only static inline forwarder to it, plus the opaque cell type.
        assert!(h.contains(
            "RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_event_ts(RUSTY_VESSEL_LOGARG _logarg, RUSTY_VESSEL_LogTime *_now, float value, uint8_t unit);",
        ));
        assert!(h.contains(
            "static inline RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_event(RUSTY_VESSEL_LOGARG _logarg, float value, uint8_t unit) {",
        ));
        assert!(h.contains("return RUSTY_VESSEL_log_m_event_ts(_logarg, NULL, value, unit);"));
        assert!(h.contains("typedef uint64_t RUSTY_VESSEL_LogTime;"));
        assert!(h.contains("#define RUSTY_VESSEL_LOGTIME_UNSET 0"));
        assert!(!h.contains("_emit_"));
    }

    #[test]
    fn source_emits_log_function_body() {
        let r = RecordEntry {
            name: "event".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![
                FieldEntry {
                    name: "value".into(),
                    ty: "f32".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
                FieldEntry {
                    name: "unit".into(),
                    ty: "u8".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
            ],
            ..Default::default()
        };
        let c = source("m", "m", &[er(&r, Some("%f32:value %u8:unit"), "abcdef")]);
        assert!(c.contains("#include <string.h>"));
        // Fill helper carries the memcpy lines.
        assert!(c.contains("static inline void"));
        assert!(c.contains("rusty_vessel_fill_m_event(uint8_t *_p, float value, uint8_t unit) {"));
        assert!(c.contains("memcpy(_p + 0, &value, 4);"));
        assert!(c.contains("memcpy(_p + 4, &unit, 1);"));
        // Wrapper body (id resolution + reserve + helper + commit) lives
        // in the extern `_ts` variant.
        assert!(c.contains(
            "RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_event_ts(RUSTY_VESSEL_LOGARG _logarg, RUSTY_VESSEL_LogTime *_now, float value, uint8_t unit) {",
        ));
        assert!(c.contains(
            "RUSTY_VESSEL_RecordId _id = __atomic_load_n(&RUSTY_VESSEL_ID_M_EVENT_abcdef, __ATOMIC_RELAXED);"
        ));
        // The prelude resolves the consumer-overridable argument to a
        // runtime handle and drops a null one before any registration.
        assert!(c.contains("RUSTY_VESSEL_Log *_log = RUSTY_VESSEL_LOG_HANDLE(_logarg);"));
        assert!(c.contains("if (_log == NULL) return RUSTY_VESSEL_E_INVALID_ARG;"));
        // The enable gate sits between the handle check and the id load,
        // so a disabled record skips even auto-registration.
        assert!(c.contains(
            "if (_log == NULL) return RUSTY_VESSEL_E_INVALID_ARG;\n\
             \tif (!RUSTY_VESSEL_LOG_ENABLED(_logarg, event)) return RUSTY_VESSEL_E_OK;\n\
             \tRUSTY_VESSEL_RecordId _id"
        ));
        assert!(c.contains("if (_id == 0) {"));
        assert!(c.contains("_id = register_event(RUSTY_VESSEL_Log_server(_log));"));
        assert!(c.contains("if (_id <= 0) return RUSTY_VESSEL_E_NOT_REGISTERED;"));
        // The reservation window is bracketed by the consumer hooks, and
        // the sole failure path (reserve) leaves the hook before returning.
        assert!(c.contains("RUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);"));
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_Log_reserve(_log, _id, 5, &_p, NULL);"
        ));
        assert!(c.contains(
            "if (_e != RUSTY_VESSEL_E_OK) { RUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg); return _e; }"
        ));
        assert!(c.contains("rusty_vessel_fill_m_event(_p, value, unit);"));
        assert!(c.contains("RUSTY_VESSEL_Log_commit(_log, 5, _now);"));
        // Nothing in a fixed record can be cut, so nothing is reported.
        assert!(!c.contains("RUSTY_VESSEL_Log_note_truncated"));
        assert!(c.contains("RUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);\n\treturn RUSTY_VESSEL_E_OK;"));
        // The plain wrapper is a header-only static inline forwarder: no
        // out-of-line definition and no NULL-forwarding call in the source.
        assert!(!c.contains(
            "RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_event(RUSTY_VESSEL_LOGARG _logarg, float value, uint8_t unit) {"
        ));
        assert!(!c.contains("RUSTY_VESSEL_log_m_event_ts(_logarg, NULL"));
    }

    #[test]
    fn source_emits_log_function_for_empty_record() {
        let r = rec("ping");
        let c = source("m", "m", &[er(&r, None, "0000ff")]);
        // A field-less record's body lives in the extern `_ts` variant.
        assert!(c.contains(
            "RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_ping_ts(RUSTY_VESSEL_LOGARG _logarg, RUSTY_VESSEL_LogTime *_now) {"
        ));
        // Empty records still go through the bracketed reserve/commit pair
        // and skip the fill helper entirely (no helper is emitted).
        assert!(c.contains("RUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);"));
        assert!(c.contains("RUSTY_VESSEL_Log_reserve(_log, _id, 0, &_p, NULL);"));
        assert!(c.contains("RUSTY_VESSEL_Log_commit(_log, 0, _now);"));
        assert!(c.contains("RUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);"));
        assert!(!c.contains("memcpy"));
        assert!(!c.contains("_fill"));
        // The plain wrapper is a header-only static inline forwarder.
        assert!(
            !c.contains(
                "RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_ping(RUSTY_VESSEL_LOGARG _logarg) {"
            )
        );
        assert!(!c.contains("return RUSTY_VESSEL_log_m_ping_ts(_logarg, NULL);"));
    }

    #[test]
    fn header_emits_logarg_ifndef_defaults() {
        let r = rec("event");
        let h = header("m", "m", 1, &[er(&r, Some("%f32:value"), "abcdef")], None);
        assert!(h.contains(
            "#ifndef RUSTY_VESSEL_LOGARG\n\
             #define RUSTY_VESSEL_LOGARG RUSTY_VESSEL_Log *\n\
             #endif"
        ));
        assert!(h.contains(
            "#ifndef RUSTY_VESSEL_LOG_HANDLE\n\
             #define RUSTY_VESSEL_LOG_HANDLE(h) (h)\n\
             #endif"
        ));
        // The per-record enable gate defaults to always-on.
        assert!(h.contains(
            "#ifndef RUSTY_VESSEL_LOG_ENABLED\n\
             #define RUSTY_VESSEL_LOG_ENABLED(h, name) 1\n\
             #endif"
        ));
        // The critical-section hooks default to no-ops.
        assert!(h.contains(
            "#ifndef RUSTY_VESSEL_LOG_HOOK_ENTER\n\
             #define RUSTY_VESSEL_LOG_HOOK_ENTER(h) ((void)0)\n\
             #endif"
        ));
        assert!(h.contains(
            "#ifndef RUSTY_VESSEL_LOG_HOOK_LEAVE\n\
             #define RUSTY_VESSEL_LOG_HOOK_LEAVE(h) ((void)0)\n\
             #endif"
        ));
        // The defaults follow the runtime header so RUSTY_VESSEL_Log is in
        // scope.
        let runtime = h.find("#include <rusty-vessel/rusty-vessel.h>").unwrap();
        let defaults = h.find("#ifndef RUSTY_VESSEL_LOGARG").unwrap();
        assert!(runtime < defaults);
    }

    #[test]
    fn header_log_include_precedes_ifndef_defaults() {
        let r = rec("event");
        let h = header(
            "m",
            "m",
            1,
            &[er(&r, Some("%f32:value"), "abcdef")],
            Some("cache/cache_log_handle.h"),
        );
        assert!(h.contains("#include \"cache/cache_log_handle.h\""));
        // The consumer header must precede the defaults so its #defines win.
        let inc = h.find("#include \"cache/cache_log_handle.h\"").unwrap();
        let defaults = h.find("#ifndef RUSTY_VESSEL_LOGARG").unwrap();
        assert!(inc < defaults);
    }

    #[test]
    fn legacy_header_uses_logarg_like_binary() {
        let r = rec("event");
        let prepared = [er(&r, Some("%f32:value"), "abcdef")];
        let h = header_legacy("m", "rusty-vessel-m", &prepared, &legacy_opts());
        // Legacy now mirrors the binary signature: the consumer-overridable
        // log argument, resolved to a handle in the body.
        assert!(h.contains("RUSTY_VESSEL_log_m_event(RUSTY_VESSEL_LOGARG _logarg"));
        // ...and carries the same #ifndef defaults, so the unconfigured
        // legacy header still compiles.
        assert!(h.contains(
            "#ifndef RUSTY_VESSEL_LOGARG\n\
             #define RUSTY_VESSEL_LOGARG RUSTY_VESSEL_Log *\n\
             #endif"
        ));
        assert!(h.contains(
            "#ifndef RUSTY_VESSEL_LOG_HANDLE\n\
             #define RUSTY_VESSEL_LOG_HANDLE(h) (h)\n\
             #endif"
        ));
        // ...including the no-op critical-section hooks, so a legacy
        // consumer can serialize a shared channel the same way as binary.
        assert!(h.contains("#ifndef RUSTY_VESSEL_LOG_HOOK_ENTER"));
        assert!(h.contains("#ifndef RUSTY_VESSEL_LOG_HOOK_LEAVE"));
        // ...and the always-on enable gate, keeping the two backends'
        // consumer macro surface identical.
        assert!(h.contains("#ifndef RUSTY_VESSEL_LOG_ENABLED"));
    }

    #[test]
    fn legacy_header_compat_include_precedes_ifndef_defaults() {
        let r = rec("event");
        let prepared = [er(&r, Some("%f32:value"), "abcdef")];
        let h = header_legacy("m", "rusty-vessel-m", &prepared, &legacy_opts());
        // The consumer shim must precede the defaults so its #defines win.
        let inc = h.find("#include \"rusty-vessel-legacy.h\"").unwrap();
        let defaults = h.find("#ifndef RUSTY_VESSEL_LOGARG").unwrap();
        assert!(inc < defaults);
    }

    #[test]
    fn source_emits_log_function_with_ip_uses_value_memcpy() {
        let r = RecordEntry {
            name: "conn".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![FieldEntry {
                name: "peer".into(),
                ty: "ip".into(),
                doc: None,
                variants: Vec::new(),
                optional: false,
                display: None,
                prefix: false,
            }],
            ..Default::default()
        };
        let c = source("m", "m", &[er(&r, Some("%ip:peer"), "112233")]);
        assert!(c.contains(
            "RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_conn_ts(RUSTY_VESSEL_LOGARG _logarg, RUSTY_VESSEL_LogTime *_now, RUSTY_VESSEL_Ip peer) {"
        ));
        // The IP-by-value memcpy now lives in the fill helper.
        assert!(c.contains("rusty_vessel_fill_m_conn(uint8_t *_p, RUSTY_VESSEL_Ip peer) {"));
        assert!(c.contains("memcpy(_p + 0, &peer, 16);"));
    }

    #[test]
    fn header_emits_ip_prototype_with_value_type() {
        let r = RecordEntry {
            name: "conn".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![FieldEntry {
                name: "peer".into(),
                ty: "ip".into(),
                doc: None,
                variants: Vec::new(),
                optional: false,
                display: None,
                prefix: false,
            }],
            ..Default::default()
        };
        let h = header("m", "m", 1, &[er(&r, Some("%ip:peer"), "112233")], None);
        assert!(
            h.contains(
                "static inline RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_conn(RUSTY_VESSEL_LOGARG _logarg, RUSTY_VESSEL_Ip peer) {"
            ),
            "header missing IP-by-value prototype: {h}",
        );
        assert!(!h.contains("const uint8_t *peer"));
    }

    #[test]
    fn header_emits_str_prototype_with_txt() {
        let r = RecordEntry {
            name: "logentry".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![
                FieldEntry {
                    name: "code".into(),
                    ty: "u32".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
                FieldEntry {
                    name: "body".into(),
                    ty: "str".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
            ],
            ..Default::default()
        };
        let h = header(
            "m",
            "m",
            1,
            &[er(&r, Some("%u32:code %s:body"), "112233")],
            None,
        );
        assert!(h.contains(
            "static inline RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_logentry(RUSTY_VESSEL_LOGARG _logarg, uint32_t code, RUSTY_VESSEL_Txt body) {"
        ));
    }

    #[test]
    fn header_emits_text_prototype_with_three_slices() {
        let r = RecordEntry {
            name: "reqheader".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![FieldEntry {
                name: "line".into(),
                ty: "t".into(),
                doc: None,
                variants: Vec::new(),
                optional: false,
                display: None,
                prefix: false,
            }],
            ..Default::default()
        };
        let h = header("m", "m", 1, &[er(&r, Some("%t:line"), "deadbe")], None);
        assert!(h.contains(
            "static inline RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_reqheader(RUSTY_VESSEL_LOGARG _logarg, \
             RUSTY_VESSEL_Txt prefix, RUSTY_VESSEL_Txt delimiter, RUSTY_VESSEL_Txt value) {"
        ));
        assert!(!h.contains("RUSTY_VESSEL_Txt line"));
    }

    #[test]
    fn source_emits_has_str_helpers_and_wrapper() {
        let r = RecordEntry {
            name: "logentry".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![
                FieldEntry {
                    name: "code".into(),
                    ty: "u32".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
                FieldEntry {
                    name: "body".into(),
                    ty: "str".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
            ],
            ..Default::default()
        };
        let c = source("m", "m", &[er(&r, Some("%u32:code %s:body"), "112233")]);
        // Bottom-level helper returns RUSTY_VESSEL_Error directly.
        assert!(c.contains("static inline RUSTY_VESSEL_Error\nrusty_vessel_txt_len("));

        // Validate helper signature + Error-propagating probe pattern.
        // parse_format packs u32 first (4 bytes), then the str u16 slot at
        // offset 4, then the one-byte truncation bitmap: fixed area is 7.
        assert!(c.contains(
            "rusty_vessel_validate_m_logentry(size_t _budget, RUSTY_VESSEL_Txt body, size_t *_body_len, \
             int *_body_cut, size_t *_total) {"
        ));
        assert!(c.contains("static inline RUSTY_VESSEL_Error\nrusty_vessel_validate_m_logentry"));
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = rusty_vessel_txt_len(body, UINT16_MAX, _body_len);"
        ));
        assert!(c.contains("if (_e != RUSTY_VESSEL_E_OK) return _e;"));
        assert!(c.contains("*_total = 7 + (((2 + *_body_len + 1) & ~(size_t)1));"));
        assert!(c.contains("return RUSTY_VESSEL_E_OK;"));

        // Budget: the floor is the fixed area plus one length prefix
        // per present string, and a record that cannot reach even that
        // is refused before anything is reserved.
        assert!(c.contains("size_t _floor = 7 + (2);"));
        assert!(c.contains("if (_floor > _budget) return RUSTY_VESSEL_E_OVERSIZED;"));
        assert!(c.contains("size_t _room = _budget - _floor;"));
        assert!(c.contains("*_body_len = rusty_vessel_var_grant(*_body_len, &_room, _body_cut);"));

        // Fill helper takes all field args + per-str lens by value.
        assert!(c.contains(
            "rusty_vessel_fill_m_logentry(uint8_t *_p, uint32_t code, RUSTY_VESSEL_Txt body, size_t _body_len, \
             int _body_cut) {"
        ));
        assert!(c.contains("memcpy(_p + 0, &code, 4);"));
        assert!(c.contains("size_t _var_off = 7;"));
        assert!(c.contains("memcpy(_p + 4, &_off, 2);"));
        assert!(c.contains("if (_body_len > 0) memcpy(_p + _var_off + 2, body.b, _body_len);"));
        assert!(c.contains("if (_body_len & 1) _p[_var_off + 2 + _body_len] = 0;"));
        // Truncation bit, in the byte after the str slot.
        assert!(c.contains("if (_body_cut) _p[6] |= 0x1;"));

        // Wrapper: local size_t + call validate (Error returned) +
        // reserve + fill + commit. The same `e` carries the error code from
        // validate into the reserve call.
        assert!(c.contains("size_t _body_len;"));
        assert!(c.contains("int _body_cut;"));
        assert!(c.contains("size_t _total;"));
        // The budget is read from the module cache, before the hook. It
        // is a payload, converted once from the server's limit.
        assert!(c.contains("static size_t RUSTY_VESSEL_MAX_PAYLOAD_M = 0;"));
        assert!(c.contains(
            "__atomic_store_n(&RUSTY_VESSEL_MAX_PAYLOAD_M, \
             rusty_vessel_payload_budget(RUSTY_VESSEL_Server_max_record_size(server)), __ATOMIC_RELAXED);"
        ));
        assert!(c.contains(
            "size_t _budget = __atomic_load_n(&RUSTY_VESSEL_MAX_PAYLOAD_M, __ATOMIC_RELAXED);"
        ));
        assert!(c.contains(
            "if (_budget == 0) _budget = \
             rusty_vessel_payload_budget(RUSTY_VESSEL_Server_max_record_size(RUSTY_VESSEL_Log_server(_log)));"
        ));
        assert!(
            c.contains(
                "RUSTY_VESSEL_Error _e = rusty_vessel_validate_m_logentry(_budget, body, &_body_len, &_body_cut, &_total);"
            )
        );
        assert!(c.contains("_e = RUSTY_VESSEL_Log_reserve(_log, _id, _total, &_p, NULL);"));
        assert!(c.contains("rusty_vessel_fill_m_logentry(_p, code, body, _body_len, _body_cut);"));
        assert!(c.contains("RUSTY_VESSEL_Log_commit(_log, _total, _now);"));
        assert!(c.contains("RUSTY_VESSEL_Log_note_truncated(_log);"));
    }

    #[test]
    fn source_emits_multiple_str_in_declaration_order() {
        let r = RecordEntry {
            name: "kv".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![
                FieldEntry {
                    name: "key".into(),
                    ty: "str".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
                FieldEntry {
                    name: "value".into(),
                    ty: "str".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
            ],
            ..Default::default()
        };
        let c = source("m", "m", &[er(&r, Some("%s:key %s:value"), "aabbcc")]);
        // Both str fields appear in declaration order in validate helper.
        // First probe declares `RUSTY_VESSEL_Error e`; subsequent probes
        // reuse it.
        let key_probe = c
            .find("RUSTY_VESSEL_Error _e = rusty_vessel_txt_len(key, UINT16_MAX, _key_len);")
            .expect("key probe present");
        let val_probe = c
            .find("_e = rusty_vessel_txt_len(value, UINT16_MAX, _value_len);")
            .expect("value probe present");
        assert!(key_probe < val_probe);
        assert!(c.contains(
            "*_total = 5 + (((2 + *_key_len + 1) & ~(size_t)1) + ((2 + *_value_len + 1) & ~(size_t)1));"
        ));
        // Variable-area writes appear in declaration order in fill helper.
        let key_write = c.find("if (_key_len > 0)").expect("key write present");
        let val_write = c.find("if (_value_len > 0)").expect("value write present");
        assert!(key_write < val_write);
    }

    #[test]
    fn source_emits_text_helpers_and_wrapper() {
        let r = RecordEntry {
            name: "reqheader".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![FieldEntry {
                name: "line".into(),
                ty: "t".into(),
                doc: None,
                variants: Vec::new(),
                optional: false,
                display: None,
                prefix: false,
            }],
            ..Default::default()
        };
        let c = source("m", "m", &[er(&r, Some("%t:line"), "deadbe")]);
        // Bottom-level helper returns RUSTY_VESSEL_Error directly.
        assert!(c.contains("static inline RUSTY_VESSEL_Error\nrusty_vessel_txt_len("));
        // Validate helper.
        assert!(c.contains("static inline RUSTY_VESSEL_Error\nrusty_vessel_validate_m_reqheader"));
        assert!(c.contains(
            "rusty_vessel_validate_m_reqheader(size_t _budget, RUSTY_VESSEL_Txt prefix, RUSTY_VESSEL_Txt delimiter, \
             RUSTY_VESSEL_Txt value, size_t *_prefix_len, size_t *_delim_len, size_t *_value_len, \
             int *_value_cut, size_t *_total) {"
        ));
        // First probe declares `e`; the others reuse it.
        assert!(
            c.contains("RUSTY_VESSEL_Error _e = rusty_vessel_txt_len(prefix, 255, _prefix_len);")
        );
        assert!(c.contains("_e = rusty_vessel_txt_len(delimiter, 255, _delim_len);"));
        assert!(c.contains("_e = rusty_vessel_txt_len(value, SIZE_MAX, _value_len);"));
        assert!(c.contains("if (_e != RUSTY_VESSEL_E_OK) return _e;"));
        // The value takes what is left whole: it has no length prefix
        // and runs to the end of the record, so nothing rounds.
        assert!(c.contains("size_t _floor = 3 + *_prefix_len + *_delim_len;"));
        assert!(c.contains("if (_floor > _budget) return RUSTY_VESSEL_E_OVERSIZED;"));
        assert!(c.contains("*_value_cut = *_value_len > _budget - _floor;"));
        assert!(c.contains("if (*_value_cut) *_value_len = _budget - _floor;"));
        assert!(c.contains("*_total = _floor + *_value_len;"));
        // Fill helper.
        assert!(c.contains(
            "rusty_vessel_fill_m_reqheader(uint8_t *_p, RUSTY_VESSEL_Txt prefix, size_t _prefix_len, \
             RUSTY_VESSEL_Txt delimiter, size_t _delim_len, RUSTY_VESSEL_Txt value, size_t _value_len, \
             int _value_cut) {"
        ));
        // The truncation bitmap leads, so the header sits at 1 and the
        // prefix/delimiter/value bytes start at 3.
        assert!(c.contains("memset(_p, 0, 1);"));
        assert!(c.contains("if (_value_cut) _p[0] |= 0x1;"));
        assert!(c.contains("_p[1] = (uint8_t)_prefix_len;"));
        assert!(c.contains("_p[2] = (uint8_t)_delim_len;"));
        assert!(c.contains("if (_prefix_len > 0) memcpy(_p + 3, prefix.b, _prefix_len);"));
        assert!(c.contains(
            "if (_delim_len > 0) memcpy(_p + 3 + _prefix_len, delimiter.b, _delim_len);"
        ));
        assert!(c.contains(
            "if (_value_len > 0) memcpy(_p + 3 + _prefix_len + _delim_len, value.b, _value_len);"
        ));
        // Wrapper calls validate (Error returned) + fill, reusing `e`
        // for the reserve call.
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = rusty_vessel_validate_m_reqheader(_budget, prefix, delimiter, value, &_prefix_len, &_delim_len, &_value_len, &_value_cut, &_total);"
        ));
        assert!(c.contains(
            "rusty_vessel_fill_m_reqheader(_p, prefix, _prefix_len, delimiter, _delim_len, value, _value_len, _value_cut);"
        ));
        assert!(c.contains("_e = RUSTY_VESSEL_Log_reserve(_log, _id, _total, &_p, NULL);"));
        assert!(c.contains("RUSTY_VESSEL_Log_commit(_log, _total, _now);"));
        assert!(c.contains("RUSTY_VESSEL_Log_note_truncated(_log);"));
    }

    #[test]
    fn source_omits_txt_helper_when_no_varlen_record() {
        let r = rec("temperature");
        let c = source("m", "m", &[er(&r, Some("%f32:value"), "0000ff")]);
        assert!(!c.contains("rusty_vessel_txt_len"));
    }

    /// A sole-`%t` record, the only shape that gains formatted emitters.
    fn text_record() -> RecordEntry {
        RecordEntry {
            name: "reqheader".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![FieldEntry {
                name: "line".into(),
                ty: "t".into(),
                doc: None,
                variants: Vec::new(),
                optional: false,
                display: None,
                prefix: false,
            }],
            ..Default::default()
        }
    }

    /// The body of the emitted function whose signature starts with
    /// `sig`, up to its closing brace. Splitting on the signature alone
    /// runs to the end of the file and picks up whatever codegen emits
    /// next, so the counts below would drift with unrelated additions.
    fn fn_body<'a>(c: &'a str, sig: &str) -> &'a str {
        c.split(sig)
            .nth(1)
            .unwrap_or_else(|| panic!("{sig} present"))
            .split("\n}\n")
            .next()
            .expect("closing brace")
    }

    #[test]
    fn header_emits_text_fmt_pair() {
        let r = text_record();
        let h = header("m", "m", 1, &[er(&r, Some("%t:line"), "deadbe")], None);
        // The va_list form is the extern; the variadic one is a header
        // inline, since varargs cannot be forwarded directly.
        assert!(h.contains(
            "RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_reqheader_vfmt_ts(RUSTY_VESSEL_LOGARG _logarg, \
             RUSTY_VESSEL_LogTime *_now, RUSTY_VESSEL_Txt prefix, RUSTY_VESSEL_Txt delimiter, \
             const char *fmt, va_list ap) RUSTY_VESSEL_PRINTF_FMT(5, 0);"
        ));
        assert!(h.contains(
            "static inline RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_reqheader_fmt_ts(RUSTY_VESSEL_LOGARG _logarg, \
             RUSTY_VESSEL_LogTime *_now, RUSTY_VESSEL_Txt prefix, RUSTY_VESSEL_Txt delimiter, \
             const char *fmt, ...) RUSTY_VESSEL_PRINTF_FMT(5, 6);"
        ));
        assert!(h.contains("\tva_start(_ap, fmt);"));
        assert!(h.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_log_m_reqheader_vfmt_ts(_logarg, _now, prefix, delimiter, fmt, _ap);"
        ));
        // There is no cell-less formatted sibling: passing NULL is that
        // call, so the suffix stays on every formatted symbol.
        assert!(!h.contains("RUSTY_VESSEL_log_m_reqheader_fmt("));
        assert!(!h.contains("RUSTY_VESSEL_log_m_reqheader_vfmt("));
        // The dependencies the formatted surface brings with it.
        assert!(h.contains("#include <stdarg.h>"));
        assert!(h.contains(
            "#define RUSTY_VESSEL_PRINTF_FMT(f, a) __attribute__((format(printf, f, a)))"
        ));
    }

    #[test]
    fn only_a_text_record_gets_formatted_emitters() {
        // The preamble the formatted emitters need is unconditional -
        // every real schema has text records, and a self-guarded macro
        // plus two standard includes are not worth conditioning on. The
        // emitters themselves are still Text-shape only.
        let r = rec("temperature");
        let h = header("m", "m", 1, &[er(&r, Some("%f32:value"), "0000ff")], None);
        assert!(h.contains("#include <stdarg.h>"));
        assert!(h.contains("#ifndef RUSTY_VESSEL_PRINTF_FMT"));
        assert!(!h.contains("_vfmt_ts"));
        assert!(!h.contains("_fmt_ts"));
        assert!(!h.contains("_split_ts"));
        assert!(!h.contains("_strands_ts"));

        let c = source("m", "m", &[er(&r, Some("%f32:value"), "0000ff")]);
        assert!(c.contains("#include <stdio.h>"));
        assert!(!c.contains("vsnprintf"));
        assert!(!c.contains("_split_ts"));
        assert!(!c.contains("rusty_vessel_text_split"));
        assert!(!c.contains("_strands_ts"));
    }

    #[test]
    fn source_emits_text_fmt_body() {
        let r = text_record();
        let c = source("m", "m", &[er(&r, Some("%t:line"), "deadbe")]);
        assert!(c.contains("#include <stdio.h>"));

        // An empty value Txt turns the existing helpers into a
        // prefix/delimiter validator (yielding the empty-value size, which
        // is also the value's offset) and a header-only fill.
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = rusty_vessel_validate_m_reqheader(_budget, prefix, delimiter, _empty, \
             &_prefix_len, &_delim_len, &_value_len, &_value_cut, &_min);"
        ));
        assert!(c.contains(
            "rusty_vessel_fill_m_reqheader(_p, prefix, _prefix_len, delimiter, _delim_len, _empty, 0, _value_cut);"
        ));

        // Fast path: ask for the minimum, take the tail's surplus, format
        // into it, commit the exact length.
        assert!(c.contains("_e = RUSTY_VESSEL_Log_reserve(_log, _id, _min, &_p, &_avail);"));
        assert!(c.contains("_n = vsnprintf((char *)_p + _min, _avail - _min, fmt, _ap);"));
        assert!(c.contains("RUSTY_VESSEL_Log_commit(_log, _len, _now);"));
        assert!(c.contains("if (_value_cut) RUSTY_VESSEL_Log_note_truncated(_log);"));

        // What the value wanted, then what the budget allows. The NUL
        // takes a byte the record cannot commit, so a cut value keeps
        // one less than the room; no room at all leaves it empty rather
        // than eating into the delimiter.
        assert!(c.contains("_len = _min + (size_t)_n;"));
        assert!(c.contains("if (_n > 0 && _len >= _budget) {"));
        assert!(c.contains("\t\t_value_cut = 1;"));
        assert!(c.contains("\t\t_len = _budget > _min + 1 ? _budget - 1 : _min;"));

        // Retry: the reservation in hand is too small for what will be
        // committed, so abandon and retake an exact one. An empty value
        // never gets here, and neither does a cut one against a tail
        // that already granted the whole budget.
        assert!(c.contains("if (_n > 0 && _len > _min && _len + 1 > _avail) {"));
        assert!(c.contains("\t\tRUSTY_VESSEL_Log_abandon(_log);"));
        assert!(c.contains("_e = RUSTY_VESSEL_Log_reserve(_log, _id, _len + 1, &_p, NULL);"));
        assert!(c.contains("(void)vsnprintf((char *)_p + _min, _len - _min + 1, fmt, _ap);"));

        // The caller's list is indeterminate after use, so each pass
        // copies it: once on the fast path, twice when the retry runs.
        let body = fn_body(
            &c,
            "RUSTY_VESSEL_log_m_reqheader_vfmt_ts(RUSTY_VESSEL_LOGARG",
        );
        assert_eq!(body.matches("va_copy(_ap, ap);").count(), 2);

        // One critical section covers reserve, both formats and commit;
        // every exit path leaves it exactly once.
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_ENTER").count(), 1);
        assert_eq!(
            body.matches("RUSTY_VESSEL_LOG_HOOK_LEAVE").count(),
            4,
            "reserve failure, encoding failure, retry failure, success"
        );
    }

    #[test]
    fn legacy_emits_text_fmt_forwarder() {
        let r = text_record();
        let c = source_legacy(
            "m",
            "m",
            &[er(&r, Some("%t:line"), "deadbe")],
            &legacy_opts(),
        )
        .unwrap();
        // The consumer owns the buffer the value is rendered into, so the
        // prefix and delimiter ride along with the format and the list.
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_LEGACY_LOG_VFMT(_log, SLT_reqheader, \
             prefix, delimiter, fmt, ap);"
        ));
        // The legacy backend stamps its own time, as on the slice path.
        let body = fn_body(
            &c,
            "RUSTY_VESSEL_log_m_reqheader_vfmt_ts(RUSTY_VESSEL_LOGARG",
        );
        assert!(body.contains("(void)_now;"));
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_ENTER").count(), 1);
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_LEAVE").count(), 1);
        // No reservation machinery on this path.
        assert!(!body.contains("RUSTY_VESSEL_Log_reserve"));
    }

    #[test]
    fn header_emits_text_fmt_split_pair() {
        let r = text_record();
        let h = header("m", "m", 1, &[er(&r, Some("%t:line"), "deadbe")], None);
        // The separator takes the place of prefix and delimiter, so fmt
        // is the fourth parameter.
        assert!(h.contains(
            "RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_reqheader_vfmt_split_ts(RUSTY_VESSEL_LOGARG _logarg, \
             RUSTY_VESSEL_LogTime *_now, char sep, const char *fmt, va_list ap) \
             RUSTY_VESSEL_PRINTF_FMT(4, 0);"
        ));
        assert!(h.contains(
            "static inline RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_reqheader_fmt_split_ts(RUSTY_VESSEL_LOGARG _logarg, \
             RUSTY_VESSEL_LogTime *_now, char sep, const char *fmt, ...) RUSTY_VESSEL_PRINTF_FMT(4, 5);"
        ));
        assert!(h.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_log_m_reqheader_vfmt_split_ts(_logarg, _now, sep, fmt, _ap);"
        ));
        assert!(!h.contains("RUSTY_VESSEL_log_m_reqheader_fmt_split("));
        assert!(!h.contains("RUSTY_VESSEL_log_m_reqheader_vfmt_split("));
    }

    #[test]
    fn source_emits_text_fmt_split_body() {
        let r = text_record();
        let c = source("m", "m", &[er(&r, Some("%t:line"), "deadbe")]);
        let body = fn_body(
            &c,
            "RUSTY_VESSEL_log_m_reqheader_vfmt_split_ts(RUSTY_VESSEL_LOGARG",
        );

        // Empty prefix and delimiter: `_min` is where the prefix starts.
        assert!(body.contains(
            "RUSTY_VESSEL_Error _e = rusty_vessel_validate_m_reqheader(_budget, _empty, _empty, _empty, \
             &_prefix_len, &_delim_len, &_value_len, &_value_cut, &_min);"
        ));

        // The reservation, format, cut and retry are those of _vfmt_ts.
        let plain = fn_body(
            &c,
            "RUSTY_VESSEL_log_m_reqheader_vfmt_ts(RUSTY_VESSEL_LOGARG",
        );
        fn between<'a>(s: &'a str, end: &str) -> &'a str {
            let i = s
                .find("\tRUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);")
                .expect("hook present");
            let j = s.find(end).expect("end present");
            &s[i..j]
        }
        assert_eq!(
            between(body, "\trusty_vessel_text_split("),
            between(plain, "\trusty_vessel_fill_m_reqheader(")
        );

        // The split runs over the text as it will be committed, after the
        // last format and before the fill, the length bytes and the
        // commit.
        let split =
            "\trusty_vessel_text_split(_p + _min, _len - _min, sep, &_prefix_len, &_delim_len);";
        let fill =
            "\trusty_vessel_fill_m_reqheader(_p, _empty, 0, _empty, 0, _empty, 0, _value_cut);";
        let order = [
            "(void)vsnprintf((char *)_p + _min, _len - _min + 1, fmt, _ap);",
            split,
            fill,
            "\t_p[1] = (uint8_t)_prefix_len;",
            "\t_p[2] = (uint8_t)_delim_len;",
            "RUSTY_VESSEL_Log_commit(_log, _len, _now);",
        ];
        let at: Vec<usize> = order
            .iter()
            .map(|s| body.find(s).unwrap_or_else(|| panic!("{s:?} present")))
            .collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "{order:?} in order");

        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_ENTER").count(), 1);
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_LEAVE").count(), 4);
    }

    #[test]
    fn source_emits_text_split_helper_once() {
        let a = text_record();
        let mut b = text_record();
        b.name = "respheader".into();
        let c = source(
            "m",
            "m",
            &[
                er(&a, Some("%t:line"), "deadbe"),
                er(&b, Some("%t:line"), "beefed"),
            ],
        );
        assert_eq!(
            c.matches(
                "static inline void\nrusty_vessel_text_split(const uint8_t *t, size_t len, char sep,"
            )
            .count(),
            1
        );
        assert!(c.contains("RUSTY_VESSEL_log_m_reqheader_vfmt_split_ts(RUSTY_VESSEL_LOGARG"));
        assert!(c.contains("RUSTY_VESSEL_log_m_respheader_vfmt_split_ts(RUSTY_VESSEL_LOGARG"));
    }

    #[test]
    fn legacy_emits_text_fmt_split_forwarder() {
        let r = text_record();
        let c = source_legacy(
            "m",
            "m",
            &[er(&r, Some("%t:line"), "deadbe")],
            &legacy_opts(),
        )
        .unwrap();
        let body = fn_body(
            &c,
            "RUSTY_VESSEL_log_m_reqheader_vfmt_split_ts(RUSTY_VESSEL_LOGARG",
        );
        // The legacy log stores the text whole: sep is ignored and the
        // text goes out with an empty prefix and delimiter.
        assert!(body.contains("(void)sep;"));
        assert!(body.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_LEGACY_LOG_VFMT(_log, SLT_reqheader, \
             _empty, _empty, fmt, ap);"
        ));
        assert!(body.contains("(void)_now;"));
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_ENTER").count(), 1);
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_LEAVE").count(), 1);
        assert!(!body.contains("RUSTY_VESSEL_Log_reserve"));
        assert!(!c.contains("rusty_vessel_text_split"));
    }

    #[test]
    fn header_emits_strands_prototype() {
        let r = text_record();
        let h = header("m", "m", 1, &[er(&r, Some("%t:line"), "deadbe")], None);
        assert!(h.contains(
            "RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_reqheader_strands_ts(RUSTY_VESSEL_LOGARG _logarg, \
             RUSTY_VESSEL_LogTime *_now, RUSTY_VESSEL_Txt prefix, RUSTY_VESSEL_Txt delimiter, \
             const char *const *value, int n);"
        ));
        // The array is passed through verbatim, so there is nothing for
        // an inline sibling to do and no cell-less form to spell.
        assert!(
            !h.contains("static inline RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_reqheader_strands")
        );
        assert!(!h.contains("RUSTY_VESSEL_log_m_reqheader_strands("));
    }

    #[test]
    fn source_emits_strands_body() {
        let r = text_record();
        let c = source("m", "m", &[er(&r, Some("%t:line"), "deadbe")]);

        // A malformed array is caller data, refused like a malformed
        // slice; no parts with no array is the empty strands.
        assert!(
            c.contains("if (n < 0 || (n > 0 && value == NULL)) return RUSTY_VESSEL_E_INVALID_ARG;")
        );

        // The same empty-value trick the formatted path uses: validate
        // yields `_min`, fill writes the header and leaves the value.
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = rusty_vessel_validate_m_reqheader(_budget, prefix, delimiter, _empty, \
             &_prefix_len, &_delim_len, &_value_len, &_value_cut, &_min);"
        ));
        assert!(c.contains(
            "rusty_vessel_fill_m_reqheader(_p, prefix, _prefix_len, delimiter, _delim_len, _empty, 0, _value_cut);"
        ));

        // Pass one sizes the value and stops as soon as the budget is
        // covered; what is left over cannot reach the record anyway.
        assert!(c.contains("\t_room = _budget - _min;"));
        assert!(c.contains("\tfor (_i = 0, _len = 0; _i < n && _len < _room; _i++)"));
        assert!(c.contains("\t\tif (value[_i] != NULL) _len += strlen(value[_i]);"));
        assert!(c.contains("\tif (_len > _room) {\n\t\t_len = _room;\n\t\t_value_cut = 1;\n\t}"));

        // The length is known before anything is reserved, so the
        // reservation is exact: no surplus, no retry, no abandon.
        assert!(c.contains("_e = RUSTY_VESSEL_Log_reserve(_log, _id, _min + _len, &_p, NULL);"));
        assert!(c.contains("RUSTY_VESSEL_Log_commit(_log, _min + _len, _now);"));
        assert!(c.contains("if (_value_cut) RUSTY_VESSEL_Log_note_truncated(_log);"));

        // Pass two copies into the reservation, clamping each part to
        // the room that is left, so a cut lands mid-part cleanly.
        assert!(c.contains("\tfor (_i = 0; _i < n && _room > 0; _i++) {"));
        assert!(c.contains("\t\tif (value[_i] == NULL) continue;"));
        assert!(c.contains("\t\tif (_ll > _room) _ll = _room;"));
        assert!(c.contains("\t\tmemcpy(_d, value[_i], _ll);"));

        // One critical section covers the reservation and the copy;
        // both exits leave it exactly once.
        let body = fn_body(
            &c,
            "RUSTY_VESSEL_log_m_reqheader_strands_ts(RUSTY_VESSEL_LOGARG",
        );
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_ENTER").count(), 1);
        assert_eq!(
            body.matches("RUSTY_VESSEL_LOG_HOOK_LEAVE").count(),
            2,
            "reserve failure, success"
        );
        assert!(!body.contains("RUSTY_VESSEL_Log_abandon"));
    }

    #[test]
    fn legacy_emits_strands_forwarder() {
        let r = text_record();
        let c = source_legacy(
            "m",
            "m",
            &[er(&r, Some("%t:line"), "deadbe")],
            &legacy_opts(),
        )
        .unwrap();
        // Joining the parts needs a buffer the consumer owns, so they
        // ride along unconcatenated as the format does.
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_LEGACY_LOG_STRANDS(_log, SLT_reqheader, \
             prefix, delimiter, value, n);"
        ));
        let body = fn_body(
            &c,
            "RUSTY_VESSEL_log_m_reqheader_strands_ts(RUSTY_VESSEL_LOGARG",
        );
        assert!(body.contains("(void)_now;"));
        assert!(
            body.contains(
                "if (n < 0 || (n > 0 && value == NULL)) return RUSTY_VESSEL_E_INVALID_ARG;"
            )
        );
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_ENTER").count(), 1);
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_LEAVE").count(), 1);
        assert!(!body.contains("RUSTY_VESSEL_Log_reserve"));
    }

    #[test]
    fn header_emits_strands_split_prototype() {
        let r = text_record();
        let h = header("m", "m", 1, &[er(&r, Some("%t:line"), "deadbe")], None);
        assert!(h.contains(
            "RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_reqheader_strands_split_ts(RUSTY_VESSEL_LOGARG _logarg, \
             RUSTY_VESSEL_LogTime *_now, char sep, const char *const *text, int n);"
        ));
        assert!(!h.contains(
            "static inline RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_reqheader_strands_split"
        ));
        assert!(!h.contains("RUSTY_VESSEL_log_m_reqheader_strands_split("));
    }

    #[test]
    fn source_emits_strands_split_body() {
        let r = text_record();
        let c = source("m", "m", &[er(&r, Some("%t:line"), "deadbe")]);
        let body = fn_body(
            &c,
            "RUSTY_VESSEL_log_m_reqheader_strands_split_ts(RUSTY_VESSEL_LOGARG",
        );

        assert!(
            body.contains(
                "if (n < 0 || (n > 0 && text == NULL)) return RUSTY_VESSEL_E_INVALID_ARG;"
            )
        );
        // Empty prefix and delimiter: `_min` is where the prefix starts.
        assert!(body.contains(
            "RUSTY_VESSEL_Error _e = rusty_vessel_validate_m_reqheader(_budget, _empty, _empty, _empty, \
             &_prefix_len, &_delim_len, &_value_len, &_value_cut, &_min);"
        ));

        // The sizing, reservation and copy are those of _strands_ts.
        let plain = fn_body(
            &c,
            "RUSTY_VESSEL_log_m_reqheader_strands_ts(RUSTY_VESSEL_LOGARG",
        );
        fn between<'a>(s: &'a str, start: &str, end: &str) -> &'a str {
            let i = s.find(start).expect("start present");
            let j = s.find(end).expect("end present");
            &s[i..j]
        }
        assert_eq!(
            between(
                body,
                "\t_room = _budget - _min;",
                "\trusty_vessel_fill_m_reqheader("
            )
            .replace("text", "value"),
            between(
                plain,
                "\t_room = _budget - _min;",
                "\trusty_vessel_fill_m_reqheader("
            )
        );
        assert_eq!(
            between(body, "\t_d = _p + _min;", "\trusty_vessel_text_split(")
                .replace("text", "value"),
            between(plain, "\t_d = _p + _min;", "\tif (_value_cut)")
        );

        // The split runs over the text as it will be committed, after the
        // copy, and its lengths go over the zeros the fill wrote: the
        // validate of the empty parts left both lengths zero.
        let order = [
            "\trusty_vessel_fill_m_reqheader(_p, _empty, _prefix_len, _empty, _delim_len, _empty, 0, _value_cut);",
            "\t\tmemcpy(_d, text[_i], _ll);",
            "\trusty_vessel_text_split(_p + _min, _len, sep, &_prefix_len, &_delim_len);",
            "\t_p[1] = (uint8_t)_prefix_len;",
            "\t_p[2] = (uint8_t)_delim_len;",
            "RUSTY_VESSEL_Log_commit(_log, _min + _len, _now);",
        ];
        let at: Vec<usize> = order
            .iter()
            .map(|s| body.find(s).unwrap_or_else(|| panic!("{s:?} present")))
            .collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "{order:?} in order");

        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_ENTER").count(), 1);
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_LEAVE").count(), 2);
        assert!(!body.contains("RUSTY_VESSEL_Log_abandon"));
    }

    #[test]
    fn legacy_emits_strands_split_forwarder() {
        let r = text_record();
        let c = source_legacy(
            "m",
            "m",
            &[er(&r, Some("%t:line"), "deadbe")],
            &legacy_opts(),
        )
        .unwrap();
        let body = fn_body(
            &c,
            "RUSTY_VESSEL_log_m_reqheader_strands_split_ts(RUSTY_VESSEL_LOGARG",
        );
        // The legacy log stores the text whole: sep is ignored and the
        // parts go out with an empty prefix and delimiter.
        assert!(body.contains("(void)sep;"));
        assert!(body.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_LEGACY_LOG_STRANDS(_log, SLT_reqheader, \
             _empty, _empty, text, n);"
        ));
        assert!(body.contains("(void)_now;"));
        assert!(
            body.contains(
                "if (n < 0 || (n > 0 && text == NULL)) return RUSTY_VESSEL_E_INVALID_ARG;"
            )
        );
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_ENTER").count(), 1);
        assert_eq!(body.matches("RUSTY_VESSEL_LOG_HOOK_LEAVE").count(), 1);
        assert!(!body.contains("RUSTY_VESSEL_Log_reserve"));
    }

    #[test]
    fn doc_cannot_close_its_comment() {
        // A `*/` in a doc would end the comment and hand the remainder to
        // the compiler as code.
        let mut r = rec("r");
        r.doc = Some("early */ int injected(void) { return 1; } /* rest".into());
        let h = header("m", "m", 1, &[er(&r, None, "ffffffffffffffff")], None);
        assert!(
            h.contains("/* early * / int injected(void) { return 1; } / * rest */"),
            "got: {h}"
        );
        // Exactly one comment terminator on that line, at its end.
        let line = h
            .lines()
            .find(|l| l.contains("injected"))
            .expect("doc line");
        assert_eq!(line.matches("*/").count(), 1, "got: {line}");
        assert!(line.ends_with("*/"), "got: {line}");
    }

    #[test]
    fn doc_control_characters_are_dropped() {
        // A comment is not a string literal, so `\n`-style escapes would
        // render literally; the bytes are dropped instead. Tabs stay.
        let mut r = rec("r");
        r.doc = Some("bell\x07and\x00nul\tkept".into());
        let h = header("m", "m", 1, &[er(&r, None, "ffffffffffffffff")], None);
        assert!(h.contains("/* bellandnul\tkept */"), "got: {h}");
    }

    #[test]
    fn doc_with_newline_emits_one_line_per_comment() {
        let mut r = rec("r");
        r.doc = Some("first line\nsecond line".into());
        let h = header("m", "m", 1, &[er(&r, None, "ffffffffffffffff")], None);
        assert!(h.contains("/* first line */"));
        assert!(h.contains("/* second line */"));
    }

    // --- Legacy emitter tests --------------------------------------

    fn legacy_opts() -> LegacyOpts<'static> {
        LegacyOpts {
            include: "rusty-vessel-legacy.h",
            tag_prefix: "SLT_",
        }
    }

    #[test]
    fn legacy_float_precision_uses_dot_n_f() {
        let entry = RecordEntry {
            name: "sensor".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![FieldEntry {
                name: "value".into(),
                ty: "f32".into(),
                doc: None,
                variants: vec![],
                optional: false,
                display: Some(".2".into()),
                prefix: false,
            }],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(c.contains("\"%.2f\""), "got: {c}");
        assert!(!c.contains("\"%f\""));
    }

    /// A field entry helper for the custom-display legacy tests.
    fn fe(name: &str, ty: &str, optional: bool) -> FieldEntry {
        FieldEntry {
            name: name.into(),
            ty: ty.into(),
            doc: None,
            variants: vec![],
            optional,
            display: None,
            prefix: false,
        }
    }

    #[test]
    fn legacy_custom_display_reflects_literals_and_order() {
        // The custom display reorders the fields and adds literal text;
        // the legacy printf must mirror it, not the declaration-order
        // space-join.
        let entry = RecordEntry {
            name: "pair".into(),
            doc: None,
            display: Some("b={b} a={a}".into()),
            once: false,
            fields: vec![fe("a", "u32", false), fe("b", "u32", false)],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(
            c.contains("\"b=%u a=%u\", (unsigned)b, (unsigned)a"),
            "got: {c}"
        );
    }

    #[test]
    fn legacy_default_display_prefix_field_gets_colon() {
        // The prefix field's `:` rides on the separator, so the printf
        // format carries it only between the two fields - and the
        // value-absent combination drops it along with the field.
        let mut name = fe("name", "str", false);
        name.prefix = true;
        let entry = RecordEntry {
            name: "hdr".into(),
            fields: vec![name, fe("value", "str", true)],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(c.contains("\"%.*s: %.*s\""), "got: {c}");
        assert!(c.contains("\"%.*s\""), "got: {c}");
    }

    #[test]
    fn legacy_custom_display_hex_maps_to_x() {
        let entry = RecordEntry {
            name: "flags".into(),
            doc: None,
            display: Some("0x{bits:x}".into()),
            once: false,
            fields: vec![fe("bits", "u32", false)],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(c.contains("\"0x%x\", (unsigned)bits"), "got: {c}");
    }

    #[test]
    fn legacy_byte_specifiers_emit_the_bytes() {
        // A byte payload's produce-time form does not depend on the
        // specifier, so `a` and `x` build and emit `%.*s` rather than
        // failing the schema for legacy.
        for spec in ["a", "x", "X", "s"] {
            let entry = RecordEntry {
                name: "blob".into(),
                doc: None,
                display: Some(format!("{{payload:{spec}}}")),
                once: false,
                fields: vec![fe("payload", "str", false)],
                ..Default::default()
            };
            let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
            let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts())
                .unwrap_or_else(|e| panic!("specifier {spec:?} rejected: {e}"));
            assert!(
                c.contains("\"%.*s\", RUSTY_VESSEL_TXT_ARG(payload)"),
                "specifier {spec:?} got: {c}"
            );
        }
    }

    #[test]
    fn legacy_custom_display_omits_field_voids_arg() {
        // The display renders only `a`; `b` becomes an unused parameter.
        let entry = RecordEntry {
            name: "pair".into(),
            doc: None,
            display: Some("{a}".into()),
            once: false,
            fields: vec![fe("a", "u32", false), fe("b", "u32", false)],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(c.contains("(void)b;"), "got: {c}");
        assert!(!c.contains("(unsigned)b"), "got: {c}");
    }

    #[test]
    fn legacy_custom_display_enumerates_referenced_optionals_only() {
        // Two optionals exist but the display references only `status`,
        // so the switch is 2^1 (not 2^2) and `detail` is voided. Literals
        // around an absent referenced field are kept.
        let entry = RecordEntry {
            name: "ev".into(),
            doc: None,
            display: Some("s={status}".into()),
            once: false,
            fields: vec![
                fe("code", "u32", false),
                fe("status", "u16", true),
                fe("detail", "str", true),
            ],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(c.contains("(void)detail;"), "got: {c}");
        assert!(c.contains("(void)code;"), "got: {c}");
        // 2^1 = two combinations: case 0 (absent) and default (present).
        assert!(c.contains("case 0: "), "got: {c}");
        assert!(!c.contains("case 2: "), "got: {c}");
        // Absent keeps the literal; present adds the conversion.
        assert!(c.contains("\"s=\""), "got: {c}");
        assert!(c.contains("\"s=%u\", (unsigned)*status"), "got: {c}");
    }

    #[test]
    fn legacy_conditional_group_resolves_per_combination() {
        // The group's literal " via " is kept or dropped at build time,
        // one printf variant per presence combination, so the emitted C
        // carries no test of its own.
        let entry = RecordEntry {
            name: "conn".into(),
            display: Some("{host}{? via {proxy}?}".into()),
            fields: vec![fe("host", "str", false), fe("proxy", "str", true)],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(
            c.contains(
                "\tcase 0: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_conn, \"%.*s\", \
                 RUSTY_VESSEL_TXT_ARG(host)); break;"
            ),
            "got: {c}"
        );
        assert!(
            c.contains(
                "\tdefault: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_conn, \"%.*s via %.*s\", \
                 RUSTY_VESSEL_TXT_ARG(host), RUSTY_VESSEL_TXT_ARG(proxy)); break;"
            ),
            "got: {c}"
        );
    }

    #[test]
    fn legacy_absent_condition_group_renders_the_other_branch() {
        let entry = RecordEntry {
            name: "conn".into(),
            display: Some("{host}{? via {proxy}?}{!proxy: (direct)!}".into()),
            fields: vec![fe("host", "str", false), fe("proxy", "str", true)],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(
            c.contains("\"%.*s (direct)\", RUSTY_VESSEL_TXT_ARG(host)); break;"),
            "got: {c}"
        );
        assert!(
            c.contains("\"%.*s via %.*s\", RUSTY_VESSEL_TXT_ARG(host), RUSTY_VESSEL_TXT_ARG(proxy)); break;"),
            "got: {c}"
        );
    }

    #[test]
    fn legacy_condition_only_field_gets_a_presence_bit_not_a_void() {
        // `detail` is tested by the group but rendered nowhere: it still
        // needs a presence bit, and it is not an unused parameter.
        let entry = RecordEntry {
            name: "ev".into(),
            display: Some("{code}{!detail: (no detail)!}".into()),
            fields: vec![fe("code", "u32", false), fe("detail", "str", true)],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(
            c.contains("\tunsigned _present = (detail.b != NULL ? 1u : 0u);"),
            "got: {c}"
        );
        assert!(!c.contains("(void)detail;"), "got: {c}");
        // Tested but never rendered: no conversion for it in either arm.
        assert!(!c.contains("RUSTY_VESSEL_TXT_ARG(detail)"), "got: {c}");
        assert!(
            c.contains("\"%u (no detail)\", (unsigned)code); break;"),
            "got: {c}"
        );
        assert!(c.contains("\"%u\", (unsigned)code); break;"), "got: {c}");
    }

    #[test]
    fn legacy_condition_only_ip_field_declares_no_scratch_buffer() {
        // The ip scratch buffer follows what the display renders, not what
        // it tests, so a condition-only ip field leaves no unused local.
        let entry = RecordEntry {
            name: "ev".into(),
            display: Some("{code}{?peer: (peered)?}".into()),
            fields: vec![fe("code", "u32", false), fe("peer", "ip", true)],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(!c.contains("_ipbuf_peer"), "got: {c}");
        assert!(
            c.contains("\tunsigned _present = (peer != NULL ? 1u : 0u);"),
            "got: {c}"
        );
    }

    #[test]
    fn legacy_rejects_unrepresentable_specifier() {
        // Binary renders fine in the runtime but has no portable C printf
        // form, so legacy emission rejects it rather than diverge.
        let entry = RecordEntry {
            name: "flags".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![FieldEntry {
                name: "bits".into(),
                ty: "u32".into(),
                doc: None,
                variants: vec![],
                optional: false,
                display: Some("b".into()),
                prefix: false,
            }],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let err =
            source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap_err();
        assert!(err.contains("not supported in --legacy mode"), "got: {err}");
    }

    #[test]
    fn legacy_header_includes_compat_not_runtime_header() {
        let r = rec("Debug");
        let h = header_legacy(
            "varnishd",
            "rusty-vessel-varnishd-legacy",
            &[er(&r, Some("%t:msg"), "abc123")],
            &legacy_opts(),
        );
        assert!(h.contains("#ifndef RUSTY_VESSEL_VARNISHD_LEGACY_H"));
        assert!(h.contains("#include \"rusty-vessel-legacy.h\""));
        assert!(!h.contains("<rusty-vessel/rusty-vessel.h>"));
        assert!(!h.contains("_Static_assert"));
        // Prototypes are identical to the binary emitter's.
        assert!(h.contains(
            "static inline RUSTY_VESSEL_Error RUSTY_VESSEL_log_varnishd_Debug(RUSTY_VESSEL_LOGARG _logarg, \
             RUSTY_VESSEL_Txt prefix, RUSTY_VESSEL_Txt delimiter, RUSTY_VESSEL_Txt value) {"
        ));
        assert!(h.contains("int RUSTY_VESSEL_register_varnishd(RUSTY_VESSEL_Server *server);"));
        assert!(h.contains("void RUSTY_VESSEL_unbind_varnishd(void);"));
        // No record-id machinery in legacy headers.
        assert!(!h.contains("_ID"));
    }

    #[test]
    fn legacy_source_register_unbind_are_noops() {
        let r = rec("Debug");
        let c = source_legacy(
            "varnishd",
            "rusty-vessel-varnishd-legacy",
            &[er(&r, Some("%t:msg"), "abc123")],
            &legacy_opts(),
        )
        .unwrap();
        assert!(c.contains("#include <inttypes.h>"));
        assert!(c.contains("#include \"rusty-vessel-varnishd-legacy.h\""));
        assert!(c.contains("int RUSTY_VESSEL_register_varnishd(RUSTY_VESSEL_Server *server) {"));
        assert!(c.contains("(void)server;"));
        assert!(c.contains("return 0;"));
        assert!(c.contains("void RUSTY_VESSEL_unbind_varnishd(void) {"));
        // None of the binary machinery leaks into legacy output.
        assert!(!c.contains("reserve"));
        assert!(!c.contains("__atomic"));
        assert!(!c.contains("memcpy"));
    }

    #[test]
    fn legacy_text_record_concatenates_three_slices() {
        let r = rec("Debug");
        let c = source_legacy(
            "varnishd",
            "rusty-vessel-varnishd-legacy",
            &[er(&r, Some("%t:msg"), "abc123")],
            &legacy_opts(),
        )
        .unwrap();
        assert!(c.contains(
            "RUSTY_VESSEL_Error RUSTY_VESSEL_log_varnishd_Debug_ts(RUSTY_VESSEL_LOGARG _logarg, RUSTY_VESSEL_LogTime *_now, \
             RUSTY_VESSEL_Txt prefix, RUSTY_VESSEL_Txt delimiter, RUSTY_VESSEL_Txt value) {"
        ));
        // Legacy bodies share the binary prelude: resolve the handle and
        // reject a null argument before forwarding to VSLb.
        assert!(c.contains("RUSTY_VESSEL_Log *_log = RUSTY_VESSEL_LOG_HANDLE(_logarg);"));
        assert!(c.contains("if (_log == NULL) return RUSTY_VESSEL_E_INVALID_ARG;"));
        // The VSLb call runs inside the consumer critical-section hooks.
        assert!(c.contains("RUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);"));
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_Debug, \"%.*s%.*s%.*s\", \
             RUSTY_VESSEL_TXT_ARG(prefix), RUSTY_VESSEL_TXT_ARG(delimiter), RUSTY_VESSEL_TXT_ARG(value));"
        ));
        assert!(c.contains("RUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);\n\treturn _e;"));
        assert!(!c.contains("RUSTY_VESSEL_LEGACY_EMIT"));
    }

    #[test]
    fn legacy_mixed_scalar_and_str_body() {
        let r = RecordEntry {
            name: "logentry".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![
                FieldEntry {
                    name: "code".into(),
                    ty: "u32".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
                FieldEntry {
                    name: "body".into(),
                    ty: "str".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
            ],
            ..Default::default()
        };
        let c = source_legacy(
            "m",
            "m",
            &[er(&r, Some("%u32:code %s:body"), "112233")],
            &legacy_opts(),
        )
        .unwrap();
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_logentry, \"%u %.*s\", \
             (unsigned)code, RUSTY_VESSEL_TXT_ARG(body));"
        ));
    }

    #[test]
    fn legacy_u64_uses_ju_and_uintmax_cast() {
        let r = RecordEntry {
            name: "ev".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![FieldEntry {
                name: "n".into(),
                ty: "u64".into(),
                doc: None,
                variants: Vec::new(),
                optional: false,
                display: None,
                prefix: false,
            }],
            ..Default::default()
        };
        let opts = LegacyOpts {
            include: "rusty-vessel-legacy.h",
            tag_prefix: "",
        };
        let c = source_legacy("m", "m", &[er(&r, Some("%u64:n"), "445566")], &opts).unwrap();
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_LEGACY_LOG(_log, ev, \"%ju\", (uintmax_t)n);"
        ));
    }

    #[test]
    fn header_documents_fields_above_the_prototype() {
        let entry = RecordEntry {
            name: "Entry".into(),
            fields: vec![
                FieldEntry {
                    name: "code".into(),
                    ty: "u32".into(),
                    doc: Some("Response status".into()),
                    ..Default::default()
                },
                FieldEntry {
                    name: "body".into(),
                    ty: "str".into(),
                    doc: Some("First line\nsecond line".into()),
                    ..Default::default()
                },
                FieldEntry {
                    name: "undocumented".into(),
                    ty: "u8".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let h = header("m", "m", 3, &prepared, None);

        // The field name leads, and a continuation line is padded to its
        // width so the association survives.
        assert!(h.contains("/* code: Response status */\n"), "got: {h}");
        assert!(
            h.contains("/* body: First line */\n/*       second line */\n"),
            "got: {h}"
        );
        // An undocumented field contributes nothing.
        assert!(!h.contains("undocumented:"), "got: {h}");
        // The block sits directly above the prototype it annotates.
        let doc_at = h.find("/* code: Response status */").unwrap();
        let proto_at = h
            .find("RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_Entry_ts")
            .unwrap();
        assert!(doc_at < proto_at, "got: {h}");
        assert!(
            h[doc_at..proto_at].lines().all(|l| l.starts_with("/*")),
            "nothing but comments between: {:?}",
            &h[doc_at..proto_at]
        );
    }

    #[test]
    fn header_field_doc_cannot_close_its_comment() {
        let entry = RecordEntry {
            name: "R".into(),
            fields: vec![FieldEntry {
                name: "x".into(),
                ty: "u8".into(),
                doc: Some("bad */ int boom(void) { return 0; }".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let h = header("m", "m", 3, &prepared, None);
        let line = h.lines().find(|l| l.contains("boom")).expect("doc line");
        assert_eq!(line.matches("*/").count(), 1, "got: {line}");
        assert!(line.trim_end().ends_with("*/"), "got: {line}");
    }

    #[test]
    fn header_documents_enum_variants() {
        // Docs and texts are separate information - what the variant means
        // versus what a consumer sees rendered - so both are emitted, each
        // on its own comment line above the selector constant.
        let entry = RecordEntry {
            name: "Begin".into(),
            fields: vec![FieldEntry {
                name: "type".into(),
                ty: "enum".into(),
                variants: vec![
                    VariantEntry::Named {
                        name: "Sess".into(),
                        text: Some("session-start".into()),
                        doc: Some("Session start; no request parsed yet".into()),
                    },
                    VariantEntry::Named {
                        name: "Req".into(),
                        text: None,
                        doc: Some("Client request start".into()),
                    },
                    VariantEntry::Named {
                        name: "BeReq".into(),
                        text: Some("backend-req".into()),
                        doc: None,
                    },
                    // Text differing from the identifier only in case adds
                    // no token and gets no line.
                    VariantEntry::Named {
                        name: "Pipe".into(),
                        text: Some("pipe".into()),
                        doc: None,
                    },
                    VariantEntry::Name("Bare".into()),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let h = header("m", "m", 3, &prepared, None);

        // Doc then text, in that order, above the constant.
        assert!(
            h.contains(
                "\t/* Session start; no request parsed yet */\n\
                 \t/* renders as \"session-start\" */\n\
                 \tRUSTY_VESSEL_ENUM_M_BEGIN_TYPE_SESS = 0,"
            ),
            "got: {h}"
        );
        // Doc with no text: no "renders as" line.
        assert!(
            h.contains("\t/* Client request start */\n\tRUSTY_VESSEL_ENUM_M_BEGIN_TYPE_REQ = 1,"),
            "got: {h}"
        );
        // Text with no doc still documents itself.
        assert!(
            h.contains(
                "\t/* renders as \"backend-req\" */\n\tRUSTY_VESSEL_ENUM_M_BEGIN_TYPE_BEREQ = 2,"
            ),
            "got: {h}"
        );
        // A case-only text is not worth a line - the same rule the query
        // diagnostics use when listing a variant's spellings.
        assert!(
            h.contains("\tRUSTY_VESSEL_ENUM_M_BEGIN_TYPE_PIPE = 3,\n"),
            "got: {h}"
        );
        assert!(!h.contains("renders as \"pipe\""), "got: {h}");
        // Neither: the bare constant, and the sentinel is never commented.
        assert!(
            h.contains("\tRUSTY_VESSEL_ENUM_M_BEGIN_TYPE_BARE = 4,\n"),
            "got: {h}"
        );
        assert!(
            h.contains("\tRUSTY_VESSEL_ENUM_M_BEGIN_TYPE__MAX = 5\n"),
            "got: {h}"
        );
    }

    #[test]
    fn header_enum_variant_doc_cannot_close_its_comment() {
        let entry = RecordEntry {
            name: "R".into(),
            fields: vec![FieldEntry {
                name: "k".into(),
                ty: "enum".into(),
                variants: vec![VariantEntry::Named {
                    name: "A".into(),
                    text: None,
                    doc: Some("bad */ int x(void) { return 0; }".into()),
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let h = header("m", "m", 3, &prepared, None);
        let line = h.lines().find(|l| l.contains("int x(void)")).expect("doc");
        assert_eq!(line.matches("*/").count(), 1, "got: {line}");
        assert!(line.trim_end().ends_with("*/"), "got: {line}");
    }

    #[test]
    fn header_emits_enum_selector_constants() {
        let r = rec("Begin");
        let h = header(
            "varnishd",
            "varnishd",
            1,
            &[er(&r, Some("%enum(sess,req,bereq):type"), "abcdef")],
            None,
        );
        assert!(h.contains("/* variant selectors for Begin.type */"));
        assert!(h.contains("enum {"));
        assert!(h.contains("RUSTY_VESSEL_ENUM_VARNISHD_BEGIN_TYPE_SESS = 0,"));
        assert!(h.contains("RUSTY_VESSEL_ENUM_VARNISHD_BEGIN_TYPE_REQ = 1,"));
        assert!(h.contains("RUSTY_VESSEL_ENUM_VARNISHD_BEGIN_TYPE_BEREQ = 2,"));
        assert!(h.contains("RUSTY_VESSEL_ENUM_VARNISHD_BEGIN_TYPE__MAX = 3"));
        // The block precedes the prototype that consumes it.
        let block = h
            .find("RUSTY_VESSEL_ENUM_VARNISHD_BEGIN_TYPE_SESS")
            .unwrap();
        let proto = h
            .find("RUSTY_VESSEL_Error RUSTY_VESSEL_log_varnishd_Begin")
            .unwrap();
        assert!(block < proto);
    }

    #[test]
    fn header_optional_enum_still_emits_selectors() {
        // Optionality changes the C arg to a pointer but not the
        // variant-selector surface.
        let r = rec("Begin");
        let h = header(
            "m",
            "m",
            1,
            &[er(&r, Some("%enum(sess,req)?:type"), "abc")],
            None,
        );
        assert!(h.contains("RUSTY_VESSEL_ENUM_M_BEGIN_TYPE_SESS = 0,"));
        assert!(h.contains("RUSTY_VESSEL_ENUM_M_BEGIN_TYPE__MAX = 2"));
    }

    #[test]
    fn header_without_enum_emits_no_selector_block() {
        let r = rec("temperature");
        let h = header("m", "m", 1, &[er(&r, Some("%f32:value"), "abcdef")], None);
        assert!(!h.contains("RUSTY_VESSEL_ENUM_"));
        assert!(!h.contains("variant selectors"));
    }

    #[test]
    fn legacy_header_emits_enum_selector_constants() {
        // The selectors must exist in the legacy header too: the
        // prototypes are byte-identical, so call sites compile against
        // either header interchangeably.
        let r = rec("Begin");
        let h = header_legacy(
            "varnishd",
            "rusty-vessel-varnishd-legacy",
            &[er(&r, Some("%enum(sess,req,bereq):type"), "abcdef")],
            &legacy_opts(),
        );
        assert!(h.contains("/* variant selectors for Begin.type */"));
        assert!(h.contains("RUSTY_VESSEL_ENUM_VARNISHD_BEGIN_TYPE_REQ = 1,"));
        assert!(h.contains("RUSTY_VESSEL_ENUM_VARNISHD_BEGIN_TYPE__MAX = 3"));
    }

    #[test]
    fn legacy_enum_emits_table_and_indexed_arg() {
        let r = RecordEntry {
            name: "Begin".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![FieldEntry {
                name: "type".into(),
                ty: "enum".into(),
                doc: None,
                variants: vec!["sess".into(), "req".into(), "bereq".into()],
                optional: false,
                display: None,
                prefix: false,
            }],
            ..Default::default()
        };
        let c = source_legacy(
            "varnishd",
            "rusty-vessel-varnishd-legacy",
            &[er(&r, Some("%enum(sess,req,bereq):type"), "778899")],
            &legacy_opts(),
        )
        .unwrap();
        assert!(c.contains(
            "static const char *const rusty_vessel_variants_varnishd_Begin_type[] = \
             {\"sess\", \"req\", \"bereq\"};"
        ));
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_Begin, \"%s\", \
             (type < 3 ? rusty_vessel_variants_varnishd_Begin_type[type] : \"?\"));"
        ));
    }

    /// An enum field whose first variant carries an explicit display text;
    /// the second is a bare identifier (text defaults to the identifier).
    fn variant_text_record() -> RecordEntry {
        RecordEntry {
            name: "origin".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![FieldEntry {
                name: "side".into(),
                ty: "enum".into(),
                doc: None,
                variants: vec![
                    VariantEntry::Named {
                        name: "BackEnd".into(),
                        text: Some("back-end".into()),
                        doc: None,
                    },
                    "Client".into(),
                ],
                optional: false,
                display: None,
                prefix: false,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn legacy_enum_table_uses_variant_text() {
        let entry = variant_text_record();
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m", &prepared, &legacy_opts()).unwrap();
        // The render table holds the display text for BackEnd and the
        // identifier for the bare Client variant.
        assert!(
            c.contains("rusty_vessel_variants_m_origin_side[] = {\"back-end\", \"Client\"}"),
            "got: {c}"
        );
    }

    #[test]
    fn source_emits_variant_text_setter() {
        let entry = variant_text_record();
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source("m", "m", &prepared);
        // The binary register fn carries the cosmetic text over the FFI.
        assert!(c.contains(
            "RUSTY_VESSEL_RecordSpec_add_field_variant_text(spec, \"side\", \"BackEnd\", \"back-end\");"
        ));
        // The bare Client variant declares no text, so emits no setter.
        assert!(!c.contains("\"Client\", \"Client\""));
    }

    #[test]
    fn header_selectors_use_identifier_not_text() {
        let entry = variant_text_record();
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let h = header("m", "m", 3, &prepared, None);
        // Selector constants come from the identifier, uppercased - never
        // from the free-form display text.
        assert!(h.contains("RUSTY_VESSEL_ENUM_M_ORIGIN_SIDE_BACKEND = 0,"));
        assert!(h.contains("RUSTY_VESSEL_ENUM_M_ORIGIN_SIDE_CLIENT = 1,"));
        assert!(!h.contains("BACK_END"));
    }

    #[test]
    fn legacy_renders_field_as_identifier_and_text() {
        // An Error-style record: one enum field with display texts, rendered
        // twice as "(IDENT) text". The identifier reference needs the idents
        // table; the text reference the display table; both index the same
        // stored value in one printf call.
        let entry = RecordEntry {
            name: "err".into(),
            doc: None,
            display: Some("({kind:i}) {kind}".into()),
            once: false,
            fields: vec![FieldEntry {
                name: "kind".into(),
                ty: "enum".into(),
                doc: None,
                variants: vec![
                    VariantEntry::Named {
                        name: "EOF".into(),
                        text: Some("Reached end-of-file".into()),
                        doc: None,
                    },
                    VariantEntry::Named {
                        name: "Reset".into(),
                        text: Some("Connection reset".into()),
                        doc: None,
                    },
                ],
                optional: false,
                display: None,
                prefix: false,
            }],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m", &prepared, &legacy_opts()).unwrap();
        // Both tables exist: display text and pure identifiers.
        assert!(
            c.contains(
                "rusty_vessel_variants_m_err_kind[] = {\"Reached end-of-file\", \"Connection reset\"}"
            ),
            "got: {c}"
        );
        assert!(
            c.contains("rusty_vessel_idents_m_err_kind[] = {\"EOF\", \"Reset\"}"),
            "got: {c}"
        );
        // The single printf indexes the idents table for `{kind:i}` and the
        // display table for `{kind}`, around the literal parens.
        assert!(
            c.contains("rusty_vessel_idents_m_err_kind[kind]"),
            "got: {c}"
        );
        assert!(
            c.contains("rusty_vessel_variants_m_err_kind[kind]"),
            "got: {c}"
        );
    }

    #[test]
    fn enum_field_without_text_emits_both_identical_tables() {
        // Both tables are always emitted for a uniform per-field pair; with
        // no display text declared they hold the same strings. The `i`
        // render indexes the idents table.
        let entry = RecordEntry {
            name: "ev".into(),
            doc: None,
            display: Some("{kind:i}".into()),
            once: false,
            fields: vec![FieldEntry {
                name: "kind".into(),
                ty: "enum".into(),
                doc: None,
                variants: vec!["sess".into(), "req".into()],
                optional: false,
                display: None,
                prefix: false,
            }],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m", &prepared, &legacy_opts()).unwrap();
        assert!(
            c.contains("rusty_vessel_variants_m_ev_kind[] = {\"sess\", \"req\"}"),
            "got: {c}"
        );
        assert!(
            c.contains("rusty_vessel_idents_m_ev_kind[] = {\"sess\", \"req\"}"),
            "got: {c}"
        );
        assert!(
            c.contains("rusty_vessel_idents_m_ev_kind[kind]"),
            "got: {c}"
        );
    }

    #[test]
    fn binary_header_declares_enum_accessors() {
        let entry = variant_text_record();
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let h = header("m", "m", 3, &prepared, None);
        assert!(
            h.contains("const char *RUSTY_VESSEL_enum_m_origin_side_str(unsigned value);"),
            "got: {h}"
        );
        assert!(
            h.contains("const char *RUSTY_VESSEL_enum_m_origin_side_ident(unsigned value);"),
            "got: {h}"
        );
    }

    #[test]
    fn binary_source_defines_enum_accessors_and_tables() {
        // Binary mode renders server-side, but consumers still get the
        // value -> string accessors, backed by always-emitted tables.
        let entry = variant_text_record();
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source("m", "m", &prepared);
        assert!(
            c.contains("rusty_vessel_variants_m_origin_side[] = {\"back-end\", \"Client\"}"),
            "got: {c}"
        );
        assert!(
            c.contains("rusty_vessel_idents_m_origin_side[] = {\"BackEnd\", \"Client\"}"),
            "got: {c}"
        );
        assert!(
            c.contains("return value < 2 ? rusty_vessel_variants_m_origin_side[value] : NULL;"),
            "got: {c}"
        );
        assert!(
            c.contains("return value < 2 ? rusty_vessel_idents_m_origin_side[value] : NULL;"),
            "got: {c}"
        );
    }

    #[test]
    fn legacy_header_declares_enum_accessors() {
        let entry = variant_text_record();
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let h = header_legacy("m", "rusty-vessel-m", &prepared, &legacy_opts());
        assert!(
            h.contains("const char *RUSTY_VESSEL_enum_m_origin_side_str(unsigned value);"),
            "got: {h}"
        );
        assert!(
            h.contains("const char *RUSTY_VESSEL_enum_m_origin_side_ident(unsigned value);"),
            "got: {h}"
        );
    }

    #[test]
    fn legacy_source_defines_enum_accessors() {
        let entry = variant_text_record();
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m", &prepared, &legacy_opts()).unwrap();
        assert!(
            c.contains("return value < 2 ? rusty_vessel_variants_m_origin_side[value] : NULL;"),
            "got: {c}"
        );
        assert!(
            c.contains("return value < 2 ? rusty_vessel_idents_m_origin_side[value] : NULL;"),
            "got: {c}"
        );
    }

    #[test]
    fn legacy_fieldless_record_uses_empty_string_arg() {
        // A field-less record must not emit a zero-length format
        // literal (-Wformat-zero-length); it renders as `"%s", ""`.
        let r = rec("End");
        let c = source_legacy("m", "m", &[er(&r, None, "001122")], &legacy_opts()).unwrap();
        assert!(c.contains(
            "RUSTY_VESSEL_Error _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_End, \"%s\", \"\");"
        ));
        assert!(!c.contains("SLT_End, \"\")"));
    }

    #[test]
    fn legacy_ip_renders_via_shim_macro() {
        // A mandatory ip uses the by-value accessor; an optional ip uses
        // the pointer accessor. Both route through the consumer's
        // RUSTY_VESSEL_LEGACY_IP macro with an emitter-declared scratch
        // buffer.
        let r = RecordEntry {
            name: "conn".into(),
            doc: None,
            display: None,
            once: false,
            fields: vec![
                FieldEntry {
                    name: "src".into(),
                    ty: "ip".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: false,
                    display: None,
                    prefix: false,
                },
                FieldEntry {
                    name: "dst".into(),
                    ty: "ip".into(),
                    doc: None,
                    variants: Vec::new(),
                    optional: true,
                    display: None,
                    prefix: false,
                },
            ],
            ..Default::default()
        };
        let c = source_legacy(
            "m",
            "m",
            &[er(&r, Some("%ip:src %ip?:dst"), "aabbcc")],
            &legacy_opts(),
        )
        .unwrap();
        assert!(
            c.contains("char _ipbuf_src[RUSTY_VESSEL_LEGACY_IP_BUFSZ];"),
            "got: {c}"
        );
        assert!(
            c.contains("char _ipbuf_dst[RUSTY_VESSEL_LEGACY_IP_BUFSZ];"),
            "got: {c}"
        );
        assert!(
            c.contains("RUSTY_VESSEL_LEGACY_IP(_ipbuf_src, sizeof _ipbuf_src, src.bytes)"),
            "got: {c}"
        );
        assert!(
            c.contains("RUSTY_VESSEL_LEGACY_IP(_ipbuf_dst, sizeof _ipbuf_dst, dst->bytes)"),
            "got: {c}"
        );
    }

    #[test]
    fn legacy_rejects_hex_on_ip() {
        // Raw-hex of the 16 ip bytes has no single printf form.
        let r = RecordEntry {
            name: "conn".into(),
            doc: None,
            display: Some("{peer:x}".into()),
            once: false,
            fields: vec![FieldEntry {
                name: "peer".into(),
                ty: "ip".into(),
                doc: None,
                variants: Vec::new(),
                optional: false,
                display: None,
                prefix: false,
            }],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&r)).unwrap();
        let err = source_legacy("m", "m", &prepared, &legacy_opts()).unwrap_err();
        assert!(
            err.contains("ip field") && err.contains("not supported in --legacy mode"),
            "got {err:?}"
        );
    }

    // --- optional field tests ---

    #[test]
    fn header_optional_fields_use_pointer_args() {
        let r = rec("conn");
        let h = header(
            "m",
            "m",
            1,
            &[er(
                &r,
                Some("%u32:code %u16?:status %ip?:peer %s?:detail"),
                "0011223344556677",
            )],
            None,
        );
        assert!(h.contains(
            "static inline RUSTY_VESSEL_Error RUSTY_VESSEL_log_m_conn(RUSTY_VESSEL_LOGARG _logarg, uint32_t code, \
             const uint16_t *status, const RUSTY_VESSEL_Ip *peer, RUSTY_VESSEL_Txt detail) {"
        ));
    }

    #[test]
    fn source_fixed_optional_fill_and_bitmap() {
        let r = rec("optfixed");
        let c = source(
            "m",
            "m",
            &[er(&r, Some("%u8?:a %u64?:b"), "0011223344556677")],
        );
        // Layout: u64@0, u8@8, bitmap@9 -> reserve 10.
        assert!(c.contains(
            "rusty_vessel_fill_m_optfixed(uint8_t *_p, const uint8_t *a, const uint64_t *b) {"
        ));
        assert!(c.contains("\tmemset(_p, 0, 10);"));
        assert!(
            c.contains("\tif (a != NULL) {\n\t\tmemcpy(_p + 8, a, 1);\n\t\t_p[9] |= 0x1;\n\t}")
        );
        assert!(
            c.contains("\tif (b != NULL) {\n\t\tmemcpy(_p + 0, b, 8);\n\t\t_p[9] |= 0x2;\n\t}")
        );
        assert!(c.contains("RUSTY_VESSEL_Log_reserve(_log, _id, 10, &_p, NULL);"));
    }

    #[test]
    fn source_optional_str_validate_and_fill() {
        let r = rec("conn");
        let c = source(
            "m",
            "m",
            &[er(&r, Some("%u32:code %s?:detail"), "0011223344556677")],
        );
        // Layout: u32@0, slot@4, presence@6, truncation@7 -> fixed 8.
        assert!(!c.contains("if (detail.b == NULL) return RUSTY_VESSEL_E_INVALID_ARG;"));
        assert!(c.contains(
            "*_total = 8 + ((detail.b != NULL ? ((2 + *_detail_len + 1) & ~(size_t)1) : 0));"
        ));
        assert!(c.contains("\tif (detail.b != NULL) {"));
        assert!(c.contains("\t\t_p[6] |= 0x1;"));
        assert!(c.contains("\tmemset(_p, 0, 8);"));
    }

    #[test]
    fn source_mandatory_str_rejects_null() {
        let r = rec("logentry");
        let c = source(
            "m",
            "m",
            &[er(&r, Some("%u32:code %s:body"), "0011223344556677")],
        );
        assert!(c.contains("\tif (body.b == NULL) return RUSTY_VESSEL_E_INVALID_ARG;"));
    }

    #[test]
    fn source_str_fill_zeroes_truncation_bitmap_without_optionals() {
        let r = rec("logentry");
        let c = source(
            "m",
            "m",
            &[er(&r, Some("%u32:code %s:body"), "0011223344556677")],
        );
        // Layout: u32@0, slot@4, truncation@6 -> fixed 7. No optional
        // field means no presence bitmap, but the truncation byte still
        // has to start cleared or a reused node's residue reads as a
        // set flag.
        assert!(c.contains("rusty_vessel_fill_m_logentry(uint8_t *_p"));
        assert!(c.contains("\tmemset(_p, 0, 7);"));
    }

    #[test]
    fn legacy_optional_switches_on_presence_bitmask() {
        let r = rec("ev");
        let c = source_legacy(
            "m",
            "m",
            &[er(&r, Some("%u32:code %u16?:status"), "0011223344556677")],
            &legacy_opts(),
        )
        .unwrap();
        assert!(c.contains("\tunsigned _present = (status != NULL ? 1u : 0u);"));
        // The whole switch is bracketed once by the critical-section hooks;
        // each arm assigns _e and breaks, and the trailer returns it.
        assert!(c.contains(
            "\tRUSTY_VESSEL_LOG_HOOK_ENTER(_logarg);\n\tRUSTY_VESSEL_Error _e;\n\tswitch (_present) {"
        ));
        assert!(c.contains(
            "\tcase 0: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_ev, \"%u\", (unsigned)code); break;"
        ));
        assert!(c.contains(
            "\tdefault: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_ev, \"%u %u\", \
             (unsigned)code, (unsigned)*status); break;"
        ));
        assert!(c.contains("\t}\n\tRUSTY_VESSEL_LOG_HOOK_LEAVE(_logarg);\n\treturn _e;"));
        // The combination switch needs no snprintf buffers.
        assert!(!c.contains("#include <stdio.h>"));
        assert!(!c.contains("snprintf"));
    }

    #[test]
    fn legacy_optional_two_fields_enumerate_four_cases() {
        let r = rec("ev");
        let c = source_legacy(
            "m",
            "m",
            &[er(
                &r,
                Some("%u16?:a %f64?:b %u32:code"),
                "0011223344556677",
            )],
            &legacy_opts(),
        )
        .unwrap();
        assert!(c.contains("\tunsigned _present = (a != NULL ? 1u : 0u) | (b != NULL ? 2u : 0u);"));
        assert!(c.contains(
            "\tcase 0: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_ev, \"%u\", (unsigned)code); break;"
        ));
        assert!(c.contains(
            "\tcase 1: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_ev, \"%u %u\", \
             (unsigned)*a, (unsigned)code); break;"
        ));
        assert!(c.contains(
            "\tcase 2: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_ev, \"%f %u\", \
             (double)*b, (unsigned)code); break;"
        ));
        assert!(c.contains(
            "\tdefault: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_ev, \"%u %f %u\", \
             (unsigned)*a, (double)*b, (unsigned)code); break;"
        ));
    }

    #[test]
    fn legacy_optional_str_uses_native_conversion_per_case() {
        let r = rec("ev");
        let c = source_legacy(
            "m",
            "m",
            &[er(&r, Some("%u32:code %s?:detail"), "0011223344556677")],
            &legacy_opts(),
        )
        .unwrap();
        assert!(c.contains("\tunsigned _present = (detail.b != NULL ? 1u : 0u);"));
        assert!(c.contains(
            "\tdefault: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_ev, \"%u %.*s\", \
             (unsigned)code, RUSTY_VESSEL_TXT_ARG(detail)); break;"
        ));
    }

    #[test]
    fn legacy_optional_enum_derefs_pointer_in_cases() {
        let r = rec("Begin");
        let c = source_legacy(
            "m",
            "m",
            &[er(
                &r,
                Some("%u32:code %enum(sess,req)?:type"),
                "0011223344556677",
            )],
            &legacy_opts(),
        )
        .unwrap();
        let table = enum_display_table_name("m", "Begin", "type");
        assert!(c.contains(&format!(
            "\tdefault: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_Begin, \"%u %s\", \
             (unsigned)code, (*type < 2 ? {table}[*type] : \"?\")); break;"
        )));
    }

    #[test]
    fn legacy_all_optional_empty_case_uses_empty_string_idiom() {
        let r = rec("ev");
        let c = source_legacy(
            "m",
            "m",
            &[er(&r, Some("%u16?:a"), "0011223344556677")],
            &legacy_opts(),
        )
        .unwrap();
        assert!(c.contains(
            "\tcase 0: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_ev, \"%s\", \"\"); break;"
        ));
        assert!(c.contains(
            "\tdefault: _e = RUSTY_VESSEL_LEGACY_LOG(_log, SLT_ev, \"%u\", (unsigned)*a); break;"
        ));
    }

    #[test]
    fn legacy_rejects_too_many_optionals() {
        let r = rec("ev");
        let err = source_legacy(
            "m",
            "m",
            &[er(
                &r,
                Some("%u8?:a %u8?:b %u8?:c %u8?:d %u8?:e %u8?:f %u8?:g"),
                "0011223344556677",
            )],
            &legacy_opts(),
        )
        .unwrap_err();
        assert!(err.contains("optional fields exceed"), "got {err:?}");
        assert!(err.contains("6"), "got {err:?}");
    }

    #[test]
    fn legacy_at_optional_cap_succeeds() {
        let r = rec("ev");
        let c = source_legacy(
            "m",
            "m",
            &[er(
                &r,
                Some("%u8?:a %u8?:b %u8?:c %u8?:d %u8?:e %u8?:f"),
                "0011223344556677",
            )],
            &legacy_opts(),
        )
        .unwrap();
        // 2^6 combinations: cases 0..62 plus the all-present default.
        assert!(c.contains("\tcase 62: "));
        assert!(!c.contains("\tcase 63: "));
        assert!(c.contains("\tdefault: "));
    }

    #[test]
    fn binary_ts_field_takes_int64_micros() {
        let r = rec("checkpoint");
        let c = source("m", "m", &[er(&r, Some("%ts:when %u16:seq"), "0011")]);
        assert!(c.contains("int64_t when"), "got: {c}");
    }

    #[test]
    fn legacy_ts_default_renders_epoch_seconds() {
        let entry = RecordEntry {
            name: "checkpoint".into(),
            fields: vec![fe("when", "ts", false), fe("deadline", "ts", true)],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(c.contains("\"%.6f"), "got: {c}");
        assert!(c.contains("((double)when / 1e6)"), "got: {c}");
        assert!(c.contains("((double)*deadline / 1e6)"), "got: {c}");
    }

    #[test]
    fn legacy_ts_explicit_precision() {
        let entry = RecordEntry {
            name: "checkpoint".into(),
            display: Some("{when:.3}".into()),
            fields: vec![fe("when", "ts", false)],
            ..Default::default()
        };
        let prepared = prepare(3, std::slice::from_ref(&entry)).unwrap();
        let c = source_legacy("m", "rusty-vessel-m-legacy", &prepared, &legacy_opts()).unwrap();
        assert!(c.contains("\"%.3f\""), "got: {c}");
        assert!(!c.contains("%.6f"), "got: {c}");
    }

    #[test]
    fn legacy_ts_source_golden() {
        let r = rec("cp");
        let c = source_legacy(
            "m",
            "m",
            &[er(&r, Some("%ts:when %u32:code"), "8899aabbccddeeff")],
            &legacy_opts(),
        )
        .unwrap();
        insta::assert_snapshot!(c);
    }

    #[test]
    fn legacy_source_golden() {
        let r = rec("ev");
        let c = source_legacy(
            "m",
            "m",
            &[er(
                &r,
                Some("%u32:code %u16?:status %enum(sess,req)?:kind %s?:detail"),
                "0011223344556677",
            )],
            &legacy_opts(),
        )
        .unwrap();
        insta::assert_snapshot!(c);
    }
}
