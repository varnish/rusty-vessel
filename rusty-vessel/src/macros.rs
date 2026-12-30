// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

// Matchers that only need to recognise an enum type - not read its
// variants - slurp the argument list as `enum($($variants:tt)*)` so growing
// the per-variant grammar does not touch them. The three that do consume
// variants (`__rusty_vessel_field_specifier`,
// `__rusty_vessel_maybe_enum_def`, `__rusty_vessel_apply_variant_meta`)
// spell the grammar out, and validity still rests entirely on them: the
// format string they build is checked by `parse_format`, and the
// identifiers they emit are checked by rustc.

/// Map a field type to its `(size, alignment)` pair for const offset computation.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_field_layout {
    (u8) => {
        (1, 1)
    };
    (u16) => {
        (2, 2)
    };
    (u32) => {
        (4, 4)
    };
    (u64) => {
        (8, 8)
    };
    (i8) => {
        (1, 1)
    };
    (i16) => {
        (2, 2)
    };
    (i32) => {
        (4, 4)
    };
    (i64) => {
        (8, 8)
    };
    (f32) => {
        (4, 4)
    };
    (f64) => {
        (8, 8)
    };
    (str) => {
        (2, 2)
    };
    (ip) => {
        (16, 1)
    };
    (ts) => {
        (8, 8)
    };
    (enum($($variants:tt)*)) => {
        (1, 1)
    };
    // Optional fields keep their mandatory layout; only the presence
    // bitmap differs.
    (enum($($variants:tt)*) ?) => {
        (1, 1)
    };
    // A text field is the entire record payload, which
    // `__rusty_vessel_record_impl` handles in its own arm. Reaching the
    // packing path means `t` was mixed with other fields; catching it here
    // turns what would be a runtime registration failure into a compile
    // error.
    (t) => {
        compile_error!("%t (text) must be a record's only field")
    };
    (t ?) => {
        compile_error!("%t (text) may not be optional")
    };
    ($ty:ident ?) => {
        $crate::__rusty_vessel_field_layout!($ty)
    };
}

/// Map a field type to its format specifier string.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_field_specifier {
    (u8) => { "u8" };
    (u16) => { "u16" };
    (u32) => { "u32" };
    (u64) => { "u64" };
    (i8) => { "i8" };
    (i16) => { "i16" };
    (i32) => { "i32" };
    (i64) => { "i64" };
    (f32) => { "f32" };
    (f64) => { "f64" };
    (str) => { "s" };
    (ip) => { "ip" };
    (ts) => { "ts" };
    (t) => { "t" };
    // Enum: builds "enum(Variant1,Variant2,...)" from the variant
    // identifiers - case preserved as written, per-variant `=> "text"`
    // display overrides ignored here (they travel the cosmetic channel).
    // The trailing comma is harmless - the parser filters empty variants.
    (enum($($(#[doc = $vd:literal])? $v:ident $(=> $t:literal)?),+ $(,)?)) => {
        concat!("enum(", $(stringify!($v), ",", )+ ")")
    };
    (enum($($(#[doc = $vd:literal])? $v:ident $(=> $t:literal)?),+ $(,)?) ?) => {
        concat!($crate::__rusty_vessel_field_specifier!(enum($($v),+)), "?")
    };
    ($ty:ident ?) => {
        concat!($crate::__rusty_vessel_field_specifier!($ty), "?")
    };
}

/// Map a field type to `1usize` if optional, `0usize` otherwise.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_field_is_optional {
    (enum($($variants:tt)*) ?) => {
        1usize
    };
    ($ty:ident ?) => {
        1usize
    };
    ($($mandatory:tt)+) => {
        0usize
    };
}

/// Map a field type to `1usize` if it is variable-length (and so
/// carries a truncation bit), `0usize` otherwise.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_field_is_var {
    (str) => {
        1usize
    };
    (str ?) => {
        1usize
    };
    ($($fixed:tt)+) => {
        0usize
    };
}

/// Internal: normalize field types by wrapping each in `[...]` for uniform handling.
/// Also collects `#[doc = "..."]` attributes on fields into a parallel doc accumulator.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_normalize_fields {
    // Base case: all fields processed
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]) => {
        $crate::__rusty_vessel_record_impl!($struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($docs)*] $($acc)*);
    };

    // --- With doc comment ---

    // Doc + optional enum, trailing comma
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     #[doc = $fdoc:literal] $field:ident : enum $args:tt ?, $($rest:tt)*) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [enum $args ?],]
            [$($docs)* (stringify!($field), $fdoc),]
            $($rest)*
        );
    };
    // Doc + optional enum (last)
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     #[doc = $fdoc:literal] $field:ident : enum $args:tt ?) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [enum $args ?]]
            [$($docs)* (stringify!($field), $fdoc)]
        );
    };
    // Doc + enum, trailing comma
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     #[doc = $fdoc:literal] $field:ident : enum $args:tt, $($rest:tt)*) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [enum $args],]
            [$($docs)* (stringify!($field), $fdoc),]
            $($rest)*
        );
    };
    // Doc + enum (last)
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     #[doc = $fdoc:literal] $field:ident : enum $args:tt) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [enum $args]]
            [$($docs)* (stringify!($field), $fdoc)]
        );
    };
    // Doc + optional simple type, trailing comma
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     #[doc = $fdoc:literal] $field:ident : $ty:ident ?, $($rest:tt)*) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [$ty ?],]
            [$($docs)* (stringify!($field), $fdoc),]
            $($rest)*
        );
    };
    // Doc + optional simple type (last)
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     #[doc = $fdoc:literal] $field:ident : $ty:ident ?) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [$ty ?]]
            [$($docs)* (stringify!($field), $fdoc)]
        );
    };
    // Doc + simple type, trailing comma
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     #[doc = $fdoc:literal] $field:ident : $ty:ident, $($rest:tt)*) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [$ty],]
            [$($docs)* (stringify!($field), $fdoc),]
            $($rest)*
        );
    };
    // Doc + simple type (last)
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     #[doc = $fdoc:literal] $field:ident : $ty:ident) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [$ty]]
            [$($docs)* (stringify!($field), $fdoc)]
        );
    };

    // --- Without doc comment ---

    // Optional enum, trailing comma
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     $field:ident : enum $args:tt ?, $($rest:tt)*) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [enum $args ?],]
            [$($docs)*]
            $($rest)*
        );
    };
    // Optional enum (last)
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     $field:ident : enum $args:tt ?) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [enum $args ?]]
            [$($docs)*]
        );
    };
    // Enum, trailing comma
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     $field:ident : enum $args:tt, $($rest:tt)*) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [enum $args],]
            [$($docs)*]
            $($rest)*
        );
    };
    // Enum (last)
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     $field:ident : enum $args:tt) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [enum $args]]
            [$($docs)*]
        );
    };
    // Optional simple type, trailing comma
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     $field:ident : $ty:ident ?, $($rest:tt)*) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [$ty ?],]
            [$($docs)*]
            $($rest)*
        );
    };
    // Optional simple type (last)
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     $field:ident : $ty:ident ?) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [$ty ?]]
            [$($docs)*]
        );
    };
    // Simple type, trailing comma
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     $field:ident : $ty:ident, $($rest:tt)*) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [$ty],]
            [$($docs)*]
            $($rest)*
        );
    };
    // Simple type (last)
    ($struct_name:ident, $reg_name:literal, [$($doc:tt)*] [$($display:tt)*] [$($flags:tt)*] [$($prefix:tt)*]
     [$($acc:tt)*] [$($docs:tt)*]
     $field:ident : $ty:ident) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name, [$($doc)*] [$($display)*] [$($flags)*] [$($prefix)*]
            [$($acc)* $field : [$ty]]
            [$($docs)*]
        );
    };
}

/// Define a record type with compile-time offset computation and efficient
/// write methods.
///
/// After the mandatory `name:`, the optional keywords `doc:`, `display:`,
/// `flags:`, and `prefix:` may appear in any order before `fields:`.
///
/// # Example
/// ```ignore
/// rusty_vessel_record!(Temperature {
///     name: "temperature",
///     display: "{value:.1}C",
///     fields: {
///         value: f32,
///         unit: u8,
///         msg: str,
///     }
/// });
///
/// let temp = Temperature::register(&registry)?;
/// temp.write(&mut channel, 25.0f32, 1u8, b"sensor-1")?;
/// ```
///
/// # `flags:` list
///
/// Record-level boolean properties are declared as a list, which accepts a
/// trailing comma. An unrecognised name is a compile error.
///
/// | flag | meaning |
/// |------|---------|
/// | `once` | emitted at most once per transaction; the query engine uses the contract to short-circuit match evaluation on leaves gating on this record. See [`RecordSpec::once`](crate::registry::RecordSpec::once). |
/// | `unlisted` | omitted from the default schema enumeration, for records outside the documented surface. Writing, querying and rendering are unaffected. See [`RecordSpec::unlisted`](crate::registry::RecordSpec::unlisted). |
///
/// ```ignore
/// rusty_vessel_record!(Start {
///     name: "start",
///     flags: [once],
///     fields: {
///         kind: u8,
///     }
/// });
/// ```
///
/// An unrecognised flag names no property, so it is rejected rather than
/// silently ignored:
///
/// ```compile_fail
/// rusty_vessel::rusty_vessel_record!(BadFlag {
///     name: "bad_flag",
///     flags: [nonesuch],
///     fields: { kind: u8, }
/// });
/// ```
///
/// while a well-formed list, trailing comma and all, expands:
///
/// ```
/// rusty_vessel::rusty_vessel_record!(GoodFlag {
///     name: "good_flag",
///     flags: [once,],
///     fields: { kind: u8, }
/// });
/// ```
///
/// # Text records (`t`)
///
/// A record whose sole field is `t` is a varnishlog-compatible text record:
/// the payload is the whole field, laid out as
/// `[truncation bitmap][u8 prefix_len][u8 delimiter_len][text bytes]`.
/// Because there is nothing
/// to pack, the generated write API takes the parts instead of one value per
/// field:
///
/// - `write(channel, prefix, delimiter, content)` - assembled from parts
/// - `write_formatted(channel, data, prefix_len, delimiter_len)` - pre-formatted
/// - `write_fmt(channel, prefix, delimiter, format_args!(..))` - the content
///   rendered straight into the record
/// - `write_fmt_split(channel, sep, format_args!(..))` - the whole text
///   rendered straight into the record, then split at its first `sep` by
///   [`text_split`](crate::format::text_split)
///
/// Everything else is as for any other record: `doc:`, `display:` and
/// `flags:` all apply.
///
/// ```ignore
/// rusty_vessel_record!(ReqHeader {
///     name: "reqheader",
///     fields: { line: t }
/// });
///
/// let hdr = ReqHeader::register(&registry)?;
/// hdr.write(&mut channel, "Cookie", ": ", "session=abc")?;
/// ```
///
/// The field's name is part of the format string, so it must match whatever a
/// declarative schema for the same record declares. A `t` field cannot be
/// optional, and cannot share a record with other fields - both are compile
/// errors rather than registration failures:
///
/// ```compile_fail
/// rusty_vessel::rusty_vessel_record!(TextPlusMore {
///     name: "text_plus_more",
///     fields: { line: t, code: u32, }
/// });
/// ```
///
/// ```compile_fail
/// rusty_vessel::rusty_vessel_record!(OptionalText {
///     name: "optional_text",
///     fields: { line: t?, }
/// });
/// ```
///
/// # Enum variants
///
/// A variant may carry a display text (`=> "text"`) and documentation, in
/// either combination, and the list accepts a trailing comma so a
/// documented list can be formatted vertically. Doc comments work as
/// written - rustc desugars `///` to `#[doc = "..."]` before the macro sees
/// it:
///
/// ```ignore
/// rusty_vessel_record!(Begin {
///     name: "begin",
///     fields: {
///         kind: enum(
///             /// Session start; no request parsed yet
///             Sess => "sess",
///             /// Client request start
///             Req,
///             BeReq,
///         ),
///     }
/// });
/// ```
///
/// The doc becomes rustdoc on the generated `BeginKind` variant, travels to
/// the registry with the schema, and codegen emits it above the variant's C
/// selector constant.
///
/// # `prefix:` field
///
/// Name one `str` or `enum` field as the record's prefix to make it the
/// target of query `:prefix` matching; the default display then renders it
/// with a trailing `:`. A record has at most one, which the single keyword
/// enforces by construction. See
/// [`RecordSpec::field_prefix`](crate::registry::RecordSpec::field_prefix).
///
/// ```ignore
/// rusty_vessel_record!(Header {
///     name: "header",
///     prefix: name,
///     fields: {
///         name: str,
///         value: str,
///     }
/// });
/// // Renders as `Host: example.com`, matched by `header:host`.
/// ```
///
/// # Enum variant grammar
///
/// Only the internal macros that consume variants spell their grammar out;
/// the rest recognise `enum(..)` and ignore the contents. Validation is
/// unaffected, because those consuming arms are what build the format
/// string and the generated Rust enum. An empty variant list has no
/// matching rule:
///
/// ```compile_fail
/// rusty_vessel::rusty_vessel_record!(Bad {
///     name: "bad",
///     fields: { kind: enum(), }
/// });
/// ```
///
/// while a well-formed one expands:
///
/// ```
/// rusty_vessel::rusty_vessel_record!(Good {
///     name: "good",
///     fields: { kind: enum(Alpha, Beta => "beta"), }
/// });
/// ```
#[macro_export]
macro_rules! rusty_vessel_record {
    ($struct_name:ident {
        name: $reg_name:literal,
        $($body:tt)*
    }) => {
        $crate::__rusty_vessel_record_parse!($struct_name, $reg_name, [] [] [] [] $($body)*);
    };
}

/// Internal: tt-munch parser for the optional keywords (`doc:`, `display:`,
/// `flags:`, `prefix:`) that may appear in any order before the mandatory
/// `fields:`.
/// Each per-keyword arm requires its bucket to be empty, which makes
/// duplicate keywords a compile error at the macro level.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_record_parse {
    // Terminator: fields: { ... }
    ($struct_name:ident, $reg_name:literal,
     [$($doc:literal)?] [$($display:literal)?] [$($flags:tt)*] [$($prefix:ident)?]
     fields: { $($fields:tt)+ } $(,)?) => {
        $crate::__rusty_vessel_normalize_fields!(
            $struct_name, $reg_name,
            [$($doc)?] [$($display)?] [$($flags)*] [$($prefix)?]
            [] []
            $($fields)+
        );
    };

    // doc: $doc:literal,
    ($struct_name:ident, $reg_name:literal,
     [] [$($display:literal)?] [$($flags:tt)*] [$($prefix:ident)?]
     doc: $doc:literal, $($rest:tt)*) => {
        $crate::__rusty_vessel_record_parse!(
            $struct_name, $reg_name,
            [$doc] [$($display)?] [$($flags)*] [$($prefix)?]
            $($rest)*
        );
    };

    // display: $display:literal,
    ($struct_name:ident, $reg_name:literal,
     [$($doc:literal)?] [] [$($flags:tt)*] [$($prefix:ident)?]
     display: $display:literal, $($rest:tt)*) => {
        $crate::__rusty_vessel_record_parse!(
            $struct_name, $reg_name,
            [$($doc)?] [$display] [$($flags)*] [$($prefix)?]
            $($rest)*
        );
    };

    // flags: [$flag:ident, ...],
    //
    // The list is carried through as an opaque ident sequence and resolved
    // one flag at a time by `__rusty_vessel_apply_record_flag!`, so a new
    // flag costs a line there rather than an arm here.
    ($struct_name:ident, $reg_name:literal,
     [$($doc:literal)?] [$($display:literal)?] [] [$($prefix:ident)?]
     flags: [$($flag:ident),* $(,)?], $($rest:tt)*) => {
        $crate::__rusty_vessel_record_parse!(
            $struct_name, $reg_name,
            [$($doc)?] [$($display)?] [$($flag)*] [$($prefix)?]
            $($rest)*
        );
    };

    // prefix: $field:ident,
    ($struct_name:ident, $reg_name:literal,
     [$($doc:literal)?] [$($display:literal)?] [$($flags:tt)*] []
     prefix: $prefix:ident, $($rest:tt)*) => {
        $crate::__rusty_vessel_record_parse!(
            $struct_name, $reg_name,
            [$($doc)?] [$($display)?] [$($flags)*] [$prefix]
            $($rest)*
        );
    };
}

/// Internal: apply one record-level flag to the spec builder.
///
/// One arm per flag; the catch-all turns an unrecognised name into a clear
/// compile error rather than a "no rules expected this token" from the
/// caller's expansion.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_apply_record_flag {
    ($spec:ident, once) => {
        $spec = $spec.once();
    };
    ($spec:ident, unlisted) => {
        $spec = $spec.unlisted();
    };
    // Crate-only: `RecordSpec::internal` is not public.
    ($spec:ident, internal) => {
        $spec = $spec.internal();
    };
    ($spec:ident, $other:ident) => {
        compile_error!(concat!("unknown record flag: ", stringify!($other)))
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_record_impl {
    // A sole text field is the whole record payload, so writing takes
    // prefix/delimiter/content rather than one value per field. Matched ahead
    // of the general arm, which would otherwise try to pack it like a fixed
    // field. `parse_format` rejects `%t` alongside anything else, and
    // `__rusty_vessel_field_layout!` turns that into a compile error.
    ($struct_name:ident, $reg_name:literal,
     [$($doc:literal)?] [$($display:literal)?] [$($flag:ident)*] [$($prefix:ident)?] [$($fdoc_pair:tt)*]
     $field:ident : [t] $(,)?) => {
        #[allow(dead_code)]
        pub struct $struct_name {
            id: $crate::__macro_support::RecordId,
        }

        #[allow(dead_code)]
        impl $struct_name {
            // `%t:<name>` - the text payload is the whole record, so the
            // name is the field's only appearance in the contract.
            const FORMAT_STR: &str = concat!(
                "%", $crate::__rusty_vessel_field_specifier!(t), ":", stringify!($field)
            );

            pub fn register(
                registry: &$crate::registry::RecordTypeRegistry,
            ) -> std::result::Result<Self, $crate::registry::RegistrationError> {
                #[allow(unused_mut)]
                let mut spec = $crate::registry::RecordSpec::new($reg_name)
                    .format(Self::FORMAT_STR);
                $(spec = spec.doc($doc);)?
                $(spec = spec.display($display);)?
                $($crate::__rusty_vessel_apply_record_flag!(spec, $flag);)*
                $crate::__rusty_vessel_apply_field_docs!(spec, $($fdoc_pair)*);
                let meta = registry.register(spec)?;
                Ok(Self { id: meta.id() })
            }

            /// Write a text record from separate prefix, delimiter, and content parts.
            ///
            /// Zero-cost forwarder to [`write_ts`](Self::write_ts); `#[inline]`
            /// so the `None` forward collapses across codegen units and crates.
            #[inline]
            pub fn write(
                &self,
                channel: &mut $crate::channel::Channel,
                prefix: impl AsRef<[u8]>,
                delimiter: impl AsRef<[u8]>,
                content: impl AsRef<[u8]>,
            ) -> std::result::Result<(), $crate::node::local::NodeError> {
                self.write_ts(channel, None, prefix, delimiter, content)
            }

            /// As [`write`](Self::write), but `ts` optionally amortises the
            /// emit-time clock read across a burst; see
            /// [`LogTime`](crate::node::local::LogTime).
            pub fn write_ts(
                &self,
                channel: &mut $crate::channel::Channel,
                ts: std::option::Option<&mut $crate::node::local::LogTime>,
                prefix: impl AsRef<[u8]>,
                delimiter: impl AsRef<[u8]>,
                content: impl AsRef<[u8]>,
            ) -> std::result::Result<(), $crate::node::local::NodeError> {
                let p = prefix.as_ref();
                let d = delimiter.as_ref();
                let c = content.as_ref();
                let hdr = $crate::format::TEXT_HEADER_OFFSET;
                let body = hdr + $crate::format::TEXT_HEADER_SIZE;
                // The two lengths are one byte each in the record.
                if p.len() > u8::MAX as usize || d.len() > u8::MAX as usize {
                    return std::result::Result::Err(
                        $crate::node::local::NodeError::Oversized
                    );
                }
                // Prefix and delimiter are structure, not content:
                // cutting them would leave a record whose own header
                // lies about where the value starts. Only the content
                // gives way, and if it cannot the record is not written.
                let floor = body + p.len() + d.len();
                let room = match channel.record_payload_budget().checked_sub(floor) {
                    std::option::Option::Some(room) => room,
                    std::option::Option::None => {
                        return std::result::Result::Err(
                            $crate::node::local::NodeError::Oversized
                        );
                    }
                };
                let kept = c.len().min(room);
                let truncated = kept < c.len();
                let max_size = floor + kept;
                let written = unsafe {
                    channel.write_with(self.id, max_size, ts, |buf| {
                        let ptr = buf.as_mut_ptr().cast::<u8>();
                        ptr.write_bytes(0, hdr);
                        if truncated {
                            *ptr |= 1u8;
                        }
                        ptr.add(hdr).write(p.len() as u8);
                        ptr.add(hdr + 1).write(d.len() as u8);
                        ptr.add(body)
                            .copy_from_nonoverlapping(p.as_ptr(), p.len());
                        ptr.add(body + p.len())
                            .copy_from_nonoverlapping(d.as_ptr(), d.len());
                        ptr.add(body + p.len() + d.len())
                            .copy_from_nonoverlapping(c.as_ptr(), kept);
                        max_size
                    })
                };
                if truncated && written.is_ok() {
                    channel.note_truncated();
                }
                written
            }

            /// Write a text record from pre-formatted data with prefix/delimiter
            /// boundary annotations.
            ///
            /// Zero-cost forwarder to
            /// [`write_formatted_ts`](Self::write_formatted_ts); `#[inline]`
            /// so the `None` forward collapses across codegen units and crates.
            #[inline]
            pub fn write_formatted(
                &self,
                channel: &mut $crate::channel::Channel,
                data: impl AsRef<[u8]>,
                prefix_len: u8,
                delimiter_len: u8,
            ) -> std::result::Result<(), $crate::node::local::NodeError> {
                self.write_formatted_ts(channel, None, data, prefix_len, delimiter_len)
            }

            /// As [`write_formatted`](Self::write_formatted), but `ts`
            /// optionally amortises the emit-time clock read across a burst;
            /// see [`LogTime`](crate::node::local::LogTime).
            pub fn write_formatted_ts(
                &self,
                channel: &mut $crate::channel::Channel,
                ts: std::option::Option<&mut $crate::node::local::LogTime>,
                data: impl AsRef<[u8]>,
                prefix_len: u8,
                delimiter_len: u8,
            ) -> std::result::Result<(), $crate::node::local::NodeError> {
                let d = data.as_ref();
                assert!(
                    prefix_len as usize + delimiter_len as usize <= d.len(),
                    "prefix_len ({}) + delimiter_len ({}) exceeds data length ({})",
                    prefix_len, delimiter_len, d.len()
                );
                let hdr = $crate::format::TEXT_HEADER_OFFSET;
                let body = hdr + $crate::format::TEXT_HEADER_SIZE;
                // Prefix and delimiter lead `data`, so cutting its tail
                // only ever eats into the value - the same trade the
                // three-slice form makes, and the same refusal when the
                // two of them alone will not fit.
                let floor = body + prefix_len as usize + delimiter_len as usize;
                let room = match channel.record_payload_budget().checked_sub(floor) {
                    std::option::Option::Some(room) => room,
                    std::option::Option::None => {
                        return std::result::Result::Err(
                            $crate::node::local::NodeError::Oversized
                        );
                    }
                };
                let value_len = d.len() - prefix_len as usize - delimiter_len as usize;
                let kept = value_len.min(room);
                let truncated = kept < value_len;
                let written = prefix_len as usize + delimiter_len as usize + kept;
                let max_size = body + written;
                let result = unsafe {
                    channel.write_with(self.id, max_size, ts, |buf| {
                        let ptr = buf.as_mut_ptr().cast::<u8>();
                        ptr.write_bytes(0, hdr);
                        if truncated {
                            *ptr |= 1u8;
                        }
                        ptr.add(hdr).write(prefix_len);
                        ptr.add(hdr + 1).write(delimiter_len);
                        ptr.add(body)
                            .copy_from_nonoverlapping(d.as_ptr(), written);
                        max_size
                    })
                };
                if truncated && result.is_ok() {
                    channel.note_truncated();
                }
                result
            }

            /// Write a text record from separate prefix and delimiter
            /// parts, with the content rendered from `args` straight into
            /// the record.
            ///
            /// Zero-cost forwarder to [`write_fmt_ts`](Self::write_fmt_ts);
            /// `#[inline]` so the `None` forward collapses across codegen
            /// units and crates.
            #[inline]
            pub fn write_fmt(
                &self,
                channel: &mut $crate::channel::Channel,
                prefix: impl AsRef<[u8]>,
                delimiter: impl AsRef<[u8]>,
                args: std::fmt::Arguments<'_>,
            ) -> std::result::Result<(), $crate::node::local::NodeError> {
                self.write_fmt_ts(channel, None, prefix, delimiter, args)
            }

            /// As [`write_fmt`](Self::write_fmt), but `ts` optionally
            /// amortises the emit-time clock read across a burst; see
            /// [`LogTime`](crate::node::local::LogTime).
            pub fn write_fmt_ts(
                &self,
                channel: &mut $crate::channel::Channel,
                ts: std::option::Option<&mut $crate::node::local::LogTime>,
                prefix: impl AsRef<[u8]>,
                delimiter: impl AsRef<[u8]>,
                args: std::fmt::Arguments<'_>,
            ) -> std::result::Result<(), $crate::node::local::NodeError> {
                $crate::__macro_support::write_text_fmt(
                    channel,
                    self.id,
                    ts,
                    prefix.as_ref(),
                    delimiter.as_ref(),
                    args,
                )
            }

            /// Write a text record rendered whole from `args` straight
            /// into the record, then split at its first `sep` into prefix,
            /// delimiter and value as
            /// [`text_split`](crate::format::text_split) splits it.
            ///
            /// Zero-cost forwarder to
            /// [`write_fmt_split_ts`](Self::write_fmt_split_ts); `#[inline]`
            /// so the `None` forward collapses across codegen units and
            /// crates.
            #[inline]
            pub fn write_fmt_split(
                &self,
                channel: &mut $crate::channel::Channel,
                sep: u8,
                args: std::fmt::Arguments<'_>,
            ) -> std::result::Result<(), $crate::node::local::NodeError> {
                self.write_fmt_split_ts(channel, None, sep, args)
            }

            /// As [`write_fmt_split`](Self::write_fmt_split), but `ts`
            /// optionally amortises the emit-time clock read across a
            /// burst; see [`LogTime`](crate::node::local::LogTime).
            pub fn write_fmt_split_ts(
                &self,
                channel: &mut $crate::channel::Channel,
                ts: std::option::Option<&mut $crate::node::local::LogTime>,
                sep: u8,
                args: std::fmt::Arguments<'_>,
            ) -> std::result::Result<(), $crate::node::local::NodeError> {
                $crate::__macro_support::write_text_fmt_split(channel, self.id, ts, sep, args)
            }
        }
    };

    ($struct_name:ident, $reg_name:literal,
     [$($doc:literal)?] [$($display:literal)?] [$($flag:ident)*] [$($prefix:ident)?] [$($fdoc_pair:tt)*]
     $($field:ident : [$($ty:tt)+]),* $(,)?) => {
        // Generate #[repr(u8)] enums for any enum fields
        $($crate::__rusty_vessel_maybe_enum_def!($struct_name, $field, $($ty)+);)*

        #[allow(dead_code)]
        pub struct $struct_name {
            id: $crate::__macro_support::RecordId,
        }

        #[allow(dead_code)]
        impl $struct_name {
            // Field layout array for const offset computation
            const FIELD_LAYOUTS: &[(usize, usize)] = &[
                $($crate::__rusty_vessel_field_layout!($($ty)+)),*
            ];

            // Presence bitmap layout: appended after the packed fixed area,
            // one bit per optional field in declaration order.
            const N_OPTIONAL: usize = 0 $(+ $crate::__rusty_vessel_field_is_optional!($($ty)+))*;
            const BITMAP_OFFSET: usize =
                $crate::node::record::const_fixed_size(Self::FIELD_LAYOUTS);
            const BITMAP_LEN: usize = Self::N_OPTIONAL.div_ceil(8);

            // Truncation bitmap: one bit per variable-length field,
            // appended after the presence bitmap.
            const N_VAR: usize = 0 $(+ $crate::__rusty_vessel_field_is_var!($($ty)+))*;
            const TRUNC_OFFSET: usize = Self::BITMAP_OFFSET + Self::BITMAP_LEN;
            const TRUNC_LEN: usize = Self::N_VAR.div_ceil(8);
            const FIXED_SIZE: usize = Self::TRUNC_OFFSET + Self::TRUNC_LEN;

            // Build the format string at compile time
            const FORMAT_STR: &str = concat!(
                $("%", $crate::__rusty_vessel_field_specifier!($($ty)+), ":", stringify!($field), " "),*
            );

            pub fn register(
                registry: &$crate::registry::RecordTypeRegistry,
            ) -> std::result::Result<Self, $crate::registry::RegistrationError> {
                let format_str = Self::FORMAT_STR.trim();
                #[allow(unused_mut)]
                let mut spec = $crate::registry::RecordSpec::new($reg_name)
                    .format(format_str);
                $(spec = spec.doc($doc);)?
                $(spec = spec.display($display);)?
                $($crate::__rusty_vessel_apply_record_flag!(spec, $flag);)*
                // Name the prefix field. Registration rejects a name that
                // is not a `%s` field of this record.
                $(spec = spec.field_prefix(stringify!($prefix));)?
                // Apply field-level docs
                $crate::__rusty_vessel_apply_field_docs!(spec, $($fdoc_pair)*);
                // Apply per-variant display text and docs for enum fields.
                $($crate::__rusty_vessel_apply_variant_meta!(spec, stringify!($field), $($ty)+);)*
                let meta = registry.register(spec)?;
                Ok(Self { id: meta.id() })
            }

            /// Zero-cost forwarder to [`write_ts`](Self::write_ts) with no
            /// timestamp cell; `#[inline]` so the `None` forward collapses
            /// across codegen units and crates.
            #[inline]
            #[allow(clippy::too_many_arguments)]
            pub fn write(
                &self,
                channel: &mut $crate::channel::Channel,
                $($field: $crate::__rusty_vessel_param_type!($struct_name, $field, $($ty)+)),*
            ) -> std::result::Result<(), $crate::node::local::NodeError> {
                self.write_ts(channel, None $(, $field)*)
            }

            /// As [`write`](Self::write), but `ts` optionally amortises the
            /// emit-time clock read across a burst; see
            /// [`LogTime`](crate::node::local::LogTime).
            #[allow(unused_assignments, unused_variables, clippy::too_many_arguments)]
            pub fn write_ts(
                &self,
                channel: &mut $crate::channel::Channel,
                ts: std::option::Option<&mut $crate::node::local::LogTime>,
                $($field: $crate::__rusty_vessel_param_type!($struct_name, $field, $($ty)+)),*
            ) -> std::result::Result<(), $crate::node::local::NodeError> {
                let fixed_size = Self::FIXED_SIZE;
                // Fit the record to the channel's size limit before
                // reserving anything: strings are cut to what is left
                // after the fixed area and every present string's own
                // length prefix, and a record that cannot reach even
                // that is not written at all.
                let mut _present: usize = 0;
                $($crate::__rusty_vessel_count_var!($($ty)+, $field, _present);)*
                let mut _budget = match $crate::node::record::VarBudget::new(
                    channel.record_payload_budget(), fixed_size, _present
                ) {
                    std::option::Option::Some(b) => b,
                    std::option::Option::None => {
                        return std::result::Result::Err(
                            $crate::node::local::NodeError::Oversized
                        );
                    }
                };
                // Each variable-length field's granted length and
                // whether that cut it short, in declaration order. The
                // write pass indexes this by the same counter that
                // walks the truncation bitmap, so an absent optional
                // keeps its slot at the zero it starts with.
                let mut _grants = [(0usize, false); Self::N_VAR];
                let mut _gi: usize = 0;
                let mut _var_total: usize = 0;
                $($crate::__rusty_vessel_grant_var_len!(
                    $($ty)+, $field, _budget, _grants, _gi, _var_total
                );)*
                let max_size = fixed_size + _var_total;

                let written = unsafe {
                    channel.write_with(self.id, max_size, ts, |buf| {
                        let ptr = buf.as_mut_ptr().cast::<u8>();
                        // Zero the fixed-field area to clear alignment padding,
                        // absent optional slots, and both bitmaps.
                        ptr.write_bytes(0, fixed_size);
                        let mut _field_idx: usize = 0;
                        let mut _var_offset: usize = fixed_size;
                        let mut _opt_pos: usize = 0;
                        let mut _var_pos: usize = 0;
                        $(
                            $crate::__rusty_vessel_write_field!(
                                ptr, $($ty)+, $field, _field_idx,
                                $struct_name::FIELD_LAYOUTS, _var_offset,
                                $struct_name::BITMAP_OFFSET, _opt_pos,
                                _grants[_var_pos].0
                            );
                            $crate::__rusty_vessel_set_trunc_bit!(
                                $($ty)+, ptr, _grants[_var_pos].1,
                                $struct_name::TRUNC_OFFSET, _var_pos
                            );
                            _field_idx += 1;
                        )*
                        max_size
                    })
                };
                // One report per record, however many fields were cut.
                if written.is_ok() && _grants.iter().any(|g| g.1) {
                    channel.note_truncated();
                }
                written
            }
        }
    };
}

/// Generate a `#[repr(u8)]` enum for enum fields; no-op for other types.
/// Apply accumulated field doc pairs to a RecordSpec.
/// Pairs are `(stringify!(name), "doc"),` tokens.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_apply_field_docs {
    // Base case: no docs
    ($spec:ident,) => {};
    // Recursive: apply one pair and continue
    ($spec:ident, ($name:expr, $fdoc:literal), $($rest:tt)*) => {
        $spec = $spec.field_doc($name, $fdoc);
        $crate::__rusty_vessel_apply_field_docs!($spec, $($rest)*);
    };
    // No trailing comma variant
    ($spec:ident, ($name:expr, $fdoc:literal)) => {
        $spec = $spec.field_doc($name, $fdoc);
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_maybe_enum_def {
    ($struct_name:ident, $field:ident,
     enum($($(#[doc = $vd:literal])? $v:ident $(=> $t:literal)?),+ $(,)?) ?) => {
        $crate::__rusty_vessel_maybe_enum_def!($struct_name, $field,
            enum($($(#[doc = $vd])? $v $(=> $t)?),+));
    };
    ($struct_name:ident, $field:ident,
     enum($($(#[doc = $vd:literal])? $v:ident $(=> $t:literal)?),+ $(,)?)) => {
        $crate::__macro_support::paste! {
            #[repr(u8)]
            #[derive(Clone, Copy, Debug, PartialEq, Eq)]
            #[allow(dead_code)]
            pub enum [<$struct_name:camel $field:camel>] {
                // A declared variant doc becomes rustdoc on the generated
                // variant as well as travelling to the registry.
                $($(#[doc = $vd])? $v),+
            }
        }
    };
    ($struct_name:ident, $field:ident, $($other:tt)+) => {};
}

/// Emit `field_variant_text` / `field_variant_doc` calls for each enum
/// variant that declared an explicit `=> "text"` or `#[doc = "..."]`. A bare
/// variant produces nothing - its text defaults to the identifier and it has
/// no doc. No-op for non-enum fields.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_apply_variant_meta {
    ($spec:ident, $field:expr,
     enum($($(#[doc = $vd:literal])? $v:ident $(=> $t:literal)?),+ $(,)?) ?) => {
        $crate::__rusty_vessel_apply_variant_meta!($spec, $field,
            enum($($(#[doc = $vd])? $v $(=> $t)?),+));
    };
    ($spec:ident, $field:expr,
     enum($($(#[doc = $vd:literal])? $v:ident $(=> $t:literal)?),+ $(,)?)) => {
        $(
            $( $spec = $spec.field_variant_text($field, stringify!($v), $t); )?
            $( $spec = $spec.field_variant_doc($field, stringify!($v), $vd); )?
        )+
    };
    ($spec:ident, $field:expr, $($other:tt)+) => {};
}

/// Map a field type to its Rust parameter type.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_param_type {
    ($struct_name:ident, $field:ident, str) => { impl AsRef<[u8]> };
    ($struct_name:ident, $field:ident, ip) => { std::net::IpAddr };
    // Timestamp fields take epoch microseconds.
    ($struct_name:ident, $field:ident, ts) => { i64 };
    ($struct_name:ident, $field:ident, ts ?) => { std::option::Option<i64> };
    ($struct_name:ident, $field:ident, enum($($variants:tt)*)) => {
        $crate::__macro_support::paste! { [<$struct_name:camel $field:camel>] }
    };
    // Optional str is a concrete `Option<&[u8]>`: `Option<impl AsRef<[u8]>>`
    // is not legal Rust.
    ($struct_name:ident, $field:ident, str ?) => { std::option::Option<&[u8]> };
    ($struct_name:ident, $field:ident, ip ?) => { std::option::Option<std::net::IpAddr> };
    ($struct_name:ident, $field:ident, enum($($variants:tt)*) ?) => {
        std::option::Option<
            $crate::__macro_support::paste! { [<$struct_name:camel $field:camel>] }
        >
    };
    ($struct_name:ident, $field:ident, $ty:ident ?) => { std::option::Option<$ty> };
    ($struct_name:ident, $field:ident, $ty:ident) => { $ty };
}

/// Count the variable-length fields actually present, each of which is
/// owed a length prefix before any of them competes for content room.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_count_var {
    (str, $field:ident, $acc:ident) => {
        $acc += 1;
    };
    (str ?, $field:ident, $acc:ident) => {
        if $field.is_some() {
            $acc += 1;
        }
    };
    (enum($($variants:tt)*), $field:ident, $acc:ident) => {};
    (enum($($variants:tt)*) ?, $field:ident, $acc:ident) => {};
    ($ty:ident, $field:ident, $acc:ident) => {};
    ($ty:ident ?, $field:ident, $acc:ident) => {};
}

/// Take one variable-length field's grant from the record's budget,
/// record it at `$gi`, and add the block it will occupy - 2 bytes of
/// length prefix plus the grant, padded to 2-byte alignment - to `$acc`.
///
/// `$gi` advances for every variable-length field, present or not, so
/// that it doubles as the field's truncation bit position. An absent
/// optional takes nothing and occupies nothing, leaving its slot at the
/// zero it was initialised to.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_grant_var_len {
    (str, $field:ident, $budget:ident, $grants:ident, $gi:ident, $acc:ident) => {{
        $grants[$gi] = $budget.grant($field.as_ref().len());
        $acc += (2 + $grants[$gi].0 + 1) & !1;
        $gi += 1;
    }};
    (str ?, $field:ident, $budget:ident, $grants:ident, $gi:ident, $acc:ident) => {{
        if let std::option::Option::Some(bytes) = $field {
            $grants[$gi] = $budget.grant(bytes.len());
            $acc += (2 + $grants[$gi].0 + 1) & !1;
        }
        $gi += 1;
    }};
    (enum($($variants:tt)*), $field:ident, $budget:ident, $grants:ident, $gi:ident, $acc:ident) => {};
    (enum($($variants:tt)*) ?, $field:ident, $budget:ident, $grants:ident, $gi:ident, $acc:ident) => {};
    ($ty:ident, $field:ident, $budget:ident, $grants:ident, $gi:ident, $acc:ident) => {};
    ($ty:ident ?, $field:ident, $budget:ident, $grants:ident, $gi:ident, $acc:ident) => {};
}

/// Flag a field whose grant cut it short. `$var_pos` advances for every
/// variable-length field, present or not: the bit is positional in
/// declaration order, exactly as the presence bitmap is.
///
/// Assumes the caller is already in an `unsafe` block.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_set_trunc_bit {
    (str, $ptr:ident, $cut:expr, $trunc:expr, $var_pos:ident) => {{
        if $cut {
            *$ptr.add($trunc + $var_pos / 8) |= 1u8 << ($var_pos % 8);
        }
        $var_pos += 1;
    }};
    (str ?, $ptr:ident, $cut:expr, $trunc:expr, $var_pos:ident) => {{
        if $cut {
            *$ptr.add($trunc + $var_pos / 8) |= 1u8 << ($var_pos % 8);
        }
        $var_pos += 1;
    }};
    (enum($($variants:tt)*), $ptr:ident, $cut:expr, $trunc:expr, $var_pos:ident) => {};
    (enum($($variants:tt)*) ?, $ptr:ident, $cut:expr, $trunc:expr, $var_pos:ident) => {};
    ($ty:ident, $ptr:ident, $cut:expr, $trunc:expr, $var_pos:ident) => {};
    ($ty:ident ?, $ptr:ident, $cut:expr, $trunc:expr, $var_pos:ident) => {};
}

/// Write a single field value at its computed offset.
/// Assumes the caller is already in an `unsafe` block.
/// For str fields, `$var_offset` is the running cursor into the variable area
/// (mutated after each string write). `$bitmap` and `$opt_pos` locate the
/// presence bit of optional fields; mandatory arms ignore them. Absent
/// optional fields write nothing - their slot and bit are pre-zeroed.
#[doc(hidden)]
#[macro_export]
macro_rules! __rusty_vessel_write_field {
    ($ptr:ident, str, $field:ident, $idx:ident, $layouts:expr, $var_offset:ident,
     $bitmap:expr, $opt_pos:ident, $len:expr) => {{
        let bytes: &[u8] = $field.as_ref();
        // Only what the budget granted; the rest was cut, and
        // `__rusty_vessel_set_trunc_bit` flags it.
        let bytes = &bytes[..$len];
        let field_offset = $crate::node::record::const_field_offset($layouts, $idx);
        // Write the byte offset into the fixed-area u16 slot (little-endian)
        let offset_le = ($var_offset as u16).to_le_bytes();
        $ptr.add(field_offset)
            .copy_from_nonoverlapping(offset_le.as_ptr(), 2);
        // Write u16 length prefix at the variable area cursor (little-endian)
        let len_le = (bytes.len() as u16).to_le_bytes();
        $ptr.add($var_offset)
            .copy_from_nonoverlapping(len_le.as_ptr(), 2);
        // Write string bytes
        $ptr.add($var_offset + 2)
            .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        // Zero the alignment padding byte (if odd length)
        let block_len = 2 + bytes.len();
        let padded = (block_len + 1) & !1;
        if padded > block_len {
            $ptr.add($var_offset + block_len).write(0);
        }
        // Advance cursor
        $var_offset += padded;
    }};
    ($ptr:ident, str ?, $field:ident, $idx:ident, $layouts:expr, $var_offset:ident,
     $bitmap:expr, $opt_pos:ident, $len:expr) => {{
        if let Some(bytes) = $field {
            let bytes: &[u8] = &bytes[..$len];
            let field_offset = $crate::node::record::const_field_offset($layouts, $idx);
            let offset_le = ($var_offset as u16).to_le_bytes();
            $ptr.add(field_offset)
                .copy_from_nonoverlapping(offset_le.as_ptr(), 2);
            let len_le = (bytes.len() as u16).to_le_bytes();
            $ptr.add($var_offset)
                .copy_from_nonoverlapping(len_le.as_ptr(), 2);
            $ptr.add($var_offset + 2)
                .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
            let block_len = 2 + bytes.len();
            let padded = (block_len + 1) & !1;
            if padded > block_len {
                $ptr.add($var_offset + block_len).write(0);
            }
            $var_offset += padded;
            *$ptr.add($bitmap + $opt_pos / 8) |= 1u8 << ($opt_pos % 8);
        }
        $opt_pos += 1;
    }};
    ($ptr:ident, ip, $field:ident, $idx:ident, $layouts:expr, $var_offset:ident,
     $bitmap:expr, $opt_pos:ident, $len:expr) => {{
        let offset = $crate::node::record::const_field_offset($layouts, $idx);
        let octets: [u8; 16] = match $field {
            std::net::IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
            std::net::IpAddr::V6(v6) => v6.octets(),
        };
        $ptr.add(offset)
            .copy_from_nonoverlapping(octets.as_ptr(), 16);
    }};
    ($ptr:ident, ip ?, $field:ident, $idx:ident, $layouts:expr, $var_offset:ident,
     $bitmap:expr, $opt_pos:ident, $len:expr) => {{
        if let Some(addr) = $field {
            let offset = $crate::node::record::const_field_offset($layouts, $idx);
            let octets: [u8; 16] = match addr {
                std::net::IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
                std::net::IpAddr::V6(v6) => v6.octets(),
            };
            $ptr.add(offset)
                .copy_from_nonoverlapping(octets.as_ptr(), 16);
            *$ptr.add($bitmap + $opt_pos / 8) |= 1u8 << ($opt_pos % 8);
        }
        $opt_pos += 1;
    }};
    ($ptr:ident, enum($($variants:tt)*), $field:ident, $idx:ident, $layouts:expr, $var_offset:ident,
     $bitmap:expr, $opt_pos:ident, $len:expr) => {{
        let offset = $crate::node::record::const_field_offset($layouts, $idx);
        $ptr.add(offset).write($field as u8);
    }};
    ($ptr:ident, enum($($variants:tt)*) ?, $field:ident, $idx:ident, $layouts:expr, $var_offset:ident,
     $bitmap:expr, $opt_pos:ident, $len:expr) => {{
        if let Some(v) = $field {
            let offset = $crate::node::record::const_field_offset($layouts, $idx);
            $ptr.add(offset).write(v as u8);
            *$ptr.add($bitmap + $opt_pos / 8) |= 1u8 << ($opt_pos % 8);
        }
        $opt_pos += 1;
    }};
    ($ptr:ident, $ty:ident, $field:ident, $idx:ident, $layouts:expr, $var_offset:ident,
     $bitmap:expr, $opt_pos:ident, $len:expr) => {{
        let offset = $crate::node::record::const_field_offset($layouts, $idx);
        let le_bytes = $field.to_le_bytes();
        $ptr.add(offset)
            .copy_from_nonoverlapping(le_bytes.as_ptr(), le_bytes.len());
    }};
    ($ptr:ident, $ty:ident ?, $field:ident, $idx:ident, $layouts:expr, $var_offset:ident,
     $bitmap:expr, $opt_pos:ident, $len:expr) => {{
        if let Some(v) = $field {
            let offset = $crate::node::record::const_field_offset($layouts, $idx);
            let le_bytes = v.to_le_bytes();
            $ptr.add(offset)
                .copy_from_nonoverlapping(le_bytes.as_ptr(), le_bytes.len());
            *$ptr.add($bitmap + $opt_pos / 8) |= 1u8 << ($opt_pos % 8);
        }
        $opt_pos += 1;
    }};
}

#[cfg(test)]
mod tests {
    use crate::channel::Channel;
    use crate::channel::reader::ChannelReader;
    use crate::node::MetaResolver;
    use crate::node::local::LocalStore;
    use rand::random;
    use std::sync::Arc;

    fn create_store() -> crate::node::local::LocalStoreHandle {
        LocalStore::new(65536, 4096)
    }

    fn subscribe_reader(ch: &Channel) -> ChannelReader<Arc<LocalStore>> {
        ChannelReader::new(ch.xid(), ch.head())
    }

    #[test]
    fn test_rusty_vessel_record_macro_basic() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(SensorReading {
            name: "sensor_reading",
            fields: {
                temperature: f32,
                humidity: u8,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let sensor = SensorReading::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        sensor.write(&mut ch, 25.5f32, 80u8).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();

        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].read_f32(record.data()).unwrap(), 25.5f32);
        assert_eq!(fields[1].read_u8(record.data()).unwrap(), 80u8);
    }

    #[test]
    fn test_rusty_vessel_record_macro_with_str() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(LogEntry {
            name: "log_entry",
            fields: {
                level: u8,
                message: str,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let log = LogEntry::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        log.write(&mut ch, 3u8, "hello world").unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();

        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        assert_eq!(fields[0].read_u8(record.data()).unwrap(), 3u8);
        assert_eq!(fields[1].read_str(record.data()).unwrap(), b"hello world");
    }

    #[test]
    fn test_rusty_vessel_record_macro_with_display() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Measurement {
            name: "measurement",
            display: "{value} units",
            fields: {
                value: u32,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let m = Measurement::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        m.write(&mut ch, 42u32).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        let meta = store.resolve_meta(record.id());
        let display = crate::node::Record {
            id: record.id(),
            length: record.length(),
            timestamp: record.timestamp(),
            data: record.data(),
            meta,
        };
        assert_eq!(format!("{}", display), "42 units");
    }

    #[test]
    fn test_rusty_vessel_record_macro_offsets_match_parse() {
        use crate::node::record::parse_format;

        crate::rusty_vessel_record!(MixedRecord {
            name: "mixed",
            fields: {
                a: u8,
                b: f64,
                c: u32,
            }
        });

        let runtime_fields = parse_format("%u8:a %f64:b %u32:c").unwrap();
        let macro_layouts = MixedRecord::FIELD_LAYOUTS;

        for (i, rf) in runtime_fields.iter().enumerate() {
            let macro_offset = crate::node::record::const_field_offset(macro_layouts, i);
            assert_eq!(
                rf.offset as usize, macro_offset,
                "field {i} offset mismatch: runtime={} macro={}",
                rf.offset, macro_offset
            );
        }
    }

    #[test]
    fn test_rusty_vessel_record_macro_with_enum() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Event {
            name: "event",
            fields: {
                severity: enum(Ok, Warn, Error, Critical),
                code: u32,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let event = Event::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        event.write(&mut ch, EventSeverity::Error, 500u32).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();

        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        assert_eq!(fields[0].read_u8(record.data()).unwrap(), 2);
        assert_eq!(fields[0].read_enum(record.data()).unwrap(), "Error");
        assert_eq!(fields[1].read_u32(record.data()).unwrap(), 500);

        let display = crate::node::Record {
            id: record.id(),
            length: record.length(),
            timestamp: record.timestamp(),
            data: record.data(),
            meta,
        };
        assert!(format!("{}", display).contains("Error"));
    }

    #[test]
    fn test_rusty_vessel_record_macro_enum_variant_text() {
        use crate::registry::RecordTypeRegistry;

        // Mixed form: BackEnd carries display text "back-end"; Client is a
        // bare variant whose text defaults to its identifier.
        crate::rusty_vessel_record!(Origin {
            name: "origin",
            fields: {
                side: enum(BackEnd => "back-end", Client),
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let origin = Origin::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        // The generated enum type uses the identifiers verbatim.
        origin.write(&mut ch, OriginSide::BackEnd).unwrap();
        origin.write(&mut ch, OriginSide::Client).unwrap();

        let reader = subscribe_reader(&ch);
        let meta = store.resolve_meta(reader.next_record().map(|r| r.id()).unwrap());
        let fields = meta.fields();
        // read_enum returns the display text for BackEnd, the identifier for
        // the bare Client variant.
        assert_eq!(
            fields[0].variant_texts,
            vec![Some("back-end".to_string()), None]
        );

        // Both the identifier and the text resolve to the same index.
        assert_eq!(fields[0].enum_value("back-end"), Some(0));
        assert_eq!(fields[0].enum_value("BackEnd"), Some(0));
        assert_eq!(fields[0].enum_value("client"), Some(1));
    }

    #[test]
    fn test_rusty_vessel_record_macro_enum_variant_doc() {
        use crate::registry::RecordTypeRegistry;

        // All four combinations of the two optional per-variant items: doc
        // with text, doc alone, text alone, and neither. `///` is used for
        // one and `#[doc]` for another - they are the same thing by the time
        // the macro matches.
        crate::rusty_vessel_record!(Kind {
            name: "kind",
            fields: {
                k: enum(
                    /// both doc and text
                    Both => "both-text",
                    #[doc = "doc only"] DocOnly,
                    TextOnly => "text-only",
                    Bare,
                ),
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let meta = Kind::register(&registry).unwrap();
        let meta = store.resolve_meta(meta.id);
        let f = &meta.fields()[0];

        assert_eq!(
            f.variant_docs,
            vec![
                Some("both doc and text".to_string()),
                Some("doc only".to_string()),
                None,
                None,
            ]
        );
        // Docs do not disturb the text slots.
        assert_eq!(
            f.variant_texts,
            vec![
                Some("both-text".to_string()),
                None,
                Some("text-only".to_string()),
                None
            ]
        );
        // The macro-built format string carries its usual trailing comma,
        // which `parse_format` filters; docs leave it untouched, so the
        // hashed contract is unchanged by declaring them.
        assert_eq!(meta.format(), Some("%enum(Both,DocOnly,TextOnly,Bare,):k"));
        // The generated Rust enum still has one variant per identifier.
        let _ = (KindK::Both, KindK::DocOnly, KindK::TextOnly, KindK::Bare);
    }

    #[test]
    fn test_rusty_vessel_record_macro_with_ip() {
        use crate::registry::RecordTypeRegistry;
        use std::net::{IpAddr, Ipv4Addr};

        crate::rusty_vessel_record!(Connection {
            name: "connection",
            display: "{client} port {port}",
            fields: {
                client: ip,
                port: u16,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let conn = Connection::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let addr = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100));
        conn.write(&mut ch, addr, 8080u16).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();

        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        assert_eq!(
            fields[0].read_ip(record.data()).unwrap(),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100))
        );
        assert_eq!(fields[1].read_u16(record.data()).unwrap(), 8080);
        let display = crate::node::Record {
            id: record.id(),
            length: record.length(),
            timestamp: record.timestamp(),
            data: record.data(),
            meta,
        };
        assert_eq!(format!("{}", display), "192.168.1.100 port 8080");
    }

    #[test]
    fn test_rusty_vessel_record_macro_with_ts() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Checkpoint {
            name: "checkpoint",
            fields: {
                when: ts,
                seq: u16,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let cp = Checkpoint::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        cp.write(&mut ch, 1_700_000_000_789_123i64, 7u16).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();

        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        assert_eq!(fields[0].field_type, crate::node::FieldType::Timestamp);
        assert_eq!(
            fields[0].read_ts(record.data()).unwrap(),
            1_700_000_000_789_123
        );
        assert_eq!(fields[1].read_u16(record.data()).unwrap(), 7);
        let display = crate::node::Record {
            id: record.id(),
            length: record.length(),
            timestamp: record.timestamp(),
            data: record.data(),
            meta,
        };
        assert_eq!(format!("{}", display), "2023-11-14T22:13:20.789123Z 7");
    }

    #[test]
    fn test_record_spec_with_docs() {
        use crate::registry::{RecordSpec, RecordTypeRegistry};

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let meta = registry
            .register(
                RecordSpec::new("documented")
                    .doc("A well-documented record type")
                    .format("%f32:temp %u8:flags")
                    .field_doc("temp", "Temperature in Celsius")
                    .field_doc("flags", "Status flags"),
            )
            .unwrap();

        assert_eq!(meta.doc(), Some("A well-documented record type"));
        assert_eq!(
            meta.fields()[0].doc.as_deref(),
            Some("Temperature in Celsius")
        );
        assert_eq!(meta.fields()[1].doc.as_deref(), Some("Status flags"));
    }

    #[test]
    fn test_rusty_vessel_record_macro_with_docs() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(DocTest {
            name: "doc_test",
            doc: "A documented record",
            fields: {
                /// Temperature reading
                temp: f32,
                /// Status flags
                flags: u8,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let dt = DocTest::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        dt.write(&mut ch, 20.0f32, 1u8).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        let meta = store.resolve_meta(record.id());

        assert_eq!(meta.doc(), Some("A documented record"));
        assert_eq!(meta.fields()[0].doc.as_deref(), Some("Temperature reading"));
        assert_eq!(meta.fields()[1].doc.as_deref(), Some("Status flags"));
    }

    #[test]
    fn test_record_no_docs() {
        use crate::registry::{RecordSpec, RecordTypeRegistry};

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let meta = registry
            .register(RecordSpec::new("undocumented").format("%u32:value"))
            .unwrap();

        assert_eq!(meta.doc(), None);
        assert_eq!(meta.fields()[0].doc, None);
    }

    #[test]
    fn test_rusty_vessel_record_macro_with_once() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(OnceMarked {
            name: "once_marked",
            flags: [once],
            fields: {
                kind: u8,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let r = OnceMarked::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        r.write(&mut ch, 7u8).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        assert!(store.resolve_meta(record.id()).once());
    }

    #[test]
    fn test_rusty_vessel_record_macro_default_not_once() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(NotOnceMarked {
            name: "not_once_marked",
            fields: {
                kind: u8,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let r = NotOnceMarked::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        r.write(&mut ch, 7u8).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        assert!(!store.resolve_meta(record.id()).once());
    }

    #[test]
    fn test_rusty_vessel_record_macro_flag_list_trailing_comma() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(TrailingFlag {
            name: "trailing_flag",
            flags: [once,],
            fields: {
                kind: u8,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let r = TrailingFlag::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        r.write(&mut ch, 7u8).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        assert!(store.resolve_meta(record.id()).once());
    }

    #[test]
    fn test_rusty_vessel_record_macro_multiple_flags() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(TwoFlags {
            name: "two_flags",
            flags: [once, unlisted],
            fields: {
                kind: u8,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let r = TwoFlags::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        r.write(&mut ch, 7u8).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        let meta = store.resolve_meta(record.id());
        assert!(meta.once());
        assert!(meta.unlisted());
    }

    #[test]
    fn test_rusty_vessel_record_macro_empty_flag_list() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(EmptyFlags {
            name: "empty_flags",
            flags: [],
            fields: {
                kind: u8,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let r = EmptyFlags::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        r.write(&mut ch, 7u8).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        assert!(!store.resolve_meta(record.id()).once());
    }

    #[test]
    fn test_rusty_vessel_record_macro_keyword_order_free() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(OrderFree {
            name: "order_free",
            flags: [once],
            display: "{kind}",
            doc: "Order-free keyword test",
            fields: {
                kind: u8,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let r = OrderFree::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        r.write(&mut ch, 9u8).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        let meta = store.resolve_meta(record.id());
        assert!(meta.once());
        assert_eq!(meta.doc(), Some("Order-free keyword test"));
        let display = crate::node::Record {
            id: record.id(),
            length: record.length(),
            timestamp: record.timestamp(),
            data: record.data(),
            meta,
        };
        assert_eq!(format!("{}", display), "9");
    }

    // --- text record (sole `%t` field) macro tests ---

    #[test]
    fn text_record_format_matches_the_toml_path() {
        // The two declaration front-ends have to agree on the format string,
        // since it is the hashed contract. They previously did not: the macro
        // hardcoded `%t` while a TOML `{ name = "line", type = "t" }` produced
        // `%t:line`, so the same record from either path was a SpecMismatch.
        use crate::registry::{RecordSpec, RecordTypeRegistry};

        crate::rusty_vessel_record!(TextBoth {
            name: "textboth",
            fields: { line: t, }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        // Register the declarative path's shape first.
        let toml_side = registry
            .register(RecordSpec::new("textboth").format("%t:line"))
            .unwrap();
        assert_eq!(toml_side.format(), Some("%t:line"));
        // The macro now agrees, so this resolves to the same record instead of
        // colliding.
        let macro_side = TextBoth::register(&registry).unwrap();
        assert_eq!(macro_side.id, toml_side.id());
    }

    #[test]
    fn text_record_accepts_the_record_level_keywords() {
        // `display:`, `doc:` and `flags:` apply to a text record as they do
        // to any other.
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(TextFlags {
            name: "textflags",
            doc: "A once-per-transaction, unlisted text record",
            display: "url={line}",
            flags: [once, unlisted],
            fields: { line: t, }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let r = TextFlags::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        r.write(&mut ch, "", "", "/api").unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        let meta = store.resolve_meta(record.id());
        assert!(meta.once());
        assert!(meta.unlisted());
        assert_eq!(
            meta.doc(),
            Some("A once-per-transaction, unlisted text record")
        );
        assert_eq!(meta.display(), Some("url={line}"));
    }

    #[test]
    fn text_record_field_doc_applies() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(TextFieldDoc {
            name: "textfielddoc",
            fields: {
                /// The whole log line
                line: t,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let meta = TextFieldDoc::register(&registry).unwrap();
        let _ = meta;
        let resolved = registry
            .record_types()
            .into_iter()
            .find(|m| m.name() == "textfielddoc")
            .unwrap();
        assert_eq!(
            resolved.fields()[0].doc.as_deref(),
            Some("The whole log line")
        );
    }

    #[test]
    fn test_rusty_vessel_record_macro_text_write() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(ReqHeader {
            name: "reqheader",
            fields: { line: t, }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let hdr = ReqHeader::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        hdr.write(&mut ch, "Cookie", ": ", "session=abc").unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();

        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        assert_eq!(
            fields[0].read_text_prefix(record.data()).unwrap(),
            b"Cookie"
        );
        assert_eq!(fields[0].read_text_delimiter(record.data()).unwrap(), b": ");
        assert_eq!(
            fields[0].read_text_value(record.data()).unwrap(),
            b"session=abc"
        );
    }

    #[test]
    fn test_rusty_vessel_record_macro_text_write_formatted() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(ReqUrl {
            name: "requrl",
            fields: { line: t, }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let url = ReqUrl::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        url.write_formatted(&mut ch, "/index.html", 0, 0).unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();

        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        assert_eq!(fields[0].read_text_prefix(record.data()).unwrap(), b"");
        assert_eq!(
            fields[0].read_text_value(record.data()).unwrap(),
            b"/index.html"
        );
    }

    #[test]
    fn test_rusty_vessel_record_macro_text_write_formatted_with_prefix() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Timestamp {
            name: "timestamp",
            fields: { line: t, }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let ts = Timestamp::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        ts.write_formatted(&mut ch, "Process: 0.000123 0.000100", 7, 2)
            .unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();

        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        assert_eq!(
            fields[0].read_text_prefix(record.data()).unwrap(),
            b"Process"
        );
        assert_eq!(fields[0].read_text_delimiter(record.data()).unwrap(), b": ");
        assert_eq!(
            fields[0].read_text_subfield(record.data(), 1).unwrap(),
            Some("0.000123")
        );
        assert_eq!(
            fields[0].read_text_subfield(record.data(), 2).unwrap(),
            Some("0.000100")
        );
    }

    /// Prefix, delimiter, value and truncation of each text record on `ch`.
    type Text = (Vec<u8>, Vec<u8>, Vec<u8>, bool);

    fn read_texts(store: &crate::node::local::LocalStoreHandle, ch: &Channel) -> Vec<Text> {
        let reader = subscribe_reader(ch);
        let mut out = Vec::new();
        while let Some(record) = reader.next_record() {
            let meta = store.resolve_meta(record.id());
            let f = &meta.fields()[0];
            let d = record.data();
            out.push((
                f.read_text_prefix(d).unwrap().to_vec(),
                f.read_text_delimiter(d).unwrap().to_vec(),
                f.read_text_value(d).unwrap().to_vec(),
                f.is_truncated(d).unwrap(),
            ));
        }
        out
    }

    fn text(prefix: &str, delimiter: &str, value: &str, cut: bool) -> Text {
        (prefix.into(), delimiter.into(), value.into(), cut)
    }

    #[test]
    fn test_rusty_vessel_record_macro_text_write_fmt() {
        use crate::node::local::NodeError;
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(ReqHeader {
            name: "reqheader",
            fields: { line: t, }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let hdr = ReqHeader::register(&registry).unwrap();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();

        hdr.write_fmt(
            &mut ch,
            "Cookie",
            ": ",
            format_args!("session={}; n={}", "abc", 42),
        )
        .unwrap();
        hdr.write_fmt(&mut ch, "Empty", ": ", format_args!(""))
            .unwrap();
        // Two values that cannot share a 4096-byte node: the second does
        // not fit what is left of the tail, and is formatted again into a
        // reservation of its own size.
        let big = "x".repeat(2500);
        hdr.write_fmt(&mut ch, "Big", ": ", format_args!("{big}"))
            .unwrap();
        hdr.write_fmt_ts(&mut ch, None, "Big", ": ", format_args!("{big}"))
            .unwrap();
        assert!(matches!(
            hdr.write_fmt(&mut ch, "p".repeat(256), ": ", format_args!("v")),
            Err(NodeError::Oversized)
        ));

        assert_eq!(
            read_texts(&store, &ch),
            [
                text("Cookie", ": ", "session=abc; n=42", false),
                text("Empty", ": ", "", false),
                text("Big", ": ", &big, false),
                text("Big", ": ", &big, false),
            ]
        );
    }

    #[test]
    fn test_rusty_vessel_record_macro_text_write_fmt_split() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(VclLog {
            name: "vcl_log",
            fields: { line: t, }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let log = VclLog::register(&registry).unwrap();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();

        log.write_fmt_split(&mut ch, b':', format_args!("{}: {}", "key", "v"))
            .unwrap();
        log.write_fmt_split(&mut ch, b':', format_args!("word1 word2: word3"))
            .unwrap();
        log.write_fmt_split(&mut ch, b':', format_args!("no separator"))
            .unwrap();
        log.write_fmt_split(&mut ch, b'=', format_args!("a=b: c"))
            .unwrap();
        let big = "x".repeat(2500);
        log.write_fmt_split(&mut ch, b':', format_args!("big: {big}"))
            .unwrap();
        log.write_fmt_split_ts(&mut ch, None, b':', format_args!("big: {big}"))
            .unwrap();

        assert_eq!(
            read_texts(&store, &ch),
            [
                text("key", ": ", "v", false),
                text("word1 word2", ": ", "word3", false),
                text("", "", "no separator", false),
                text("a", "=", "b: c", false),
                text("big", ": ", &big, false),
                text("big", ": ", &big, false),
            ]
        );
    }

    #[test]
    fn test_rusty_vessel_record_macro_text_write_fmt_cut() {
        use crate::node::local::NodeError;
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(ReqHeader {
            name: "reqheader",
            fields: { line: t, }
        });

        // A 40-byte limit buys 32 bytes of payload, 3 of them the
        // truncation byte and the two lengths.
        let store = store_with_limit(40);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let hdr = ReqHeader::register(&registry).unwrap();
        let truncated = install_truncation_counter(&store);
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();

        let digits = "0123456789".repeat(4);
        hdr.write_fmt(&mut ch, "Key", ": ", format_args!("{digits}"))
            .unwrap();
        hdr.write_fmt_split(&mut ch, b':', format_args!("key: {digits}"))
            .unwrap();
        // Cut before the separator, so there is no split.
        hdr.write_fmt_split(&mut ch, b':', format_args!("{}: v", "k".repeat(40)))
            .unwrap();
        // Prefix and delimiter alone are over the budget.
        assert!(matches!(
            hdr.write_fmt(&mut ch, "p".repeat(30), ": ", format_args!("v")),
            Err(NodeError::Oversized)
        ));
        assert_eq!(truncated.load(std::sync::atomic::Ordering::Relaxed), 3);

        assert_eq!(
            read_texts(&store, &ch),
            [
                text("Key", ": ", &digits[..24], true),
                text("key", ": ", &digits[..24], true),
                text("", "", &"k".repeat(29), true),
            ]
        );
    }

    #[test]
    #[should_panic(expected = "returned an error when the underlying stream did not")]
    fn test_rusty_vessel_record_macro_text_write_fmt_display_error_panics() {
        use crate::registry::RecordTypeRegistry;

        struct Fails;
        impl std::fmt::Display for Fails {
            fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                Err(std::fmt::Error)
            }
        }

        crate::rusty_vessel_record!(ReqHeader {
            name: "reqheader",
            fields: { line: t, }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let hdr = ReqHeader::register(&registry).unwrap();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let _ = hdr.write_fmt(&mut ch, "Key", ": ", format_args!("{Fails}"));
    }

    #[test]
    fn test_rusty_vessel_record_macro_optional_roundtrip() {
        use crate::node::record::FieldError;
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Conn {
            name: "conn",
            fields: {
                code: u32,
                status: u16?,
                kind: enum(Client, Backend)?,
                detail: str?,
            }
        });

        assert_eq!(
            Conn::FORMAT_STR.trim(),
            "%u32:code %u16?:status %enum(Client,Backend,)?:kind %s?:detail"
        );

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let conn = Conn::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        conn.write(
            &mut ch,
            7u32,
            Some(200u16),
            Some(ConnKind::Backend),
            Some(b"ok"),
        )
        .unwrap();
        conn.write(&mut ch, 8u32, None, None, None).unwrap();

        let reader = subscribe_reader(&ch);
        let meta_first;
        {
            let record = reader.next_record().unwrap();
            let meta = store.resolve_meta(record.id());
            let fields = meta.fields();
            assert_eq!(fields[0].read_u32(record.data()).unwrap(), 7);
            assert_eq!(fields[1].read_u16(record.data()).unwrap(), 200);
            assert_eq!(fields[2].read_enum(record.data()).unwrap(), "Backend");
            assert_eq!(fields[3].read_str(record.data()).unwrap(), b"ok");
            meta_first = record.id();
        }
        {
            let record = reader.next_record().unwrap();
            assert_eq!(record.id(), meta_first);
            let meta = store.resolve_meta(record.id());
            let fields = meta.fields();
            assert_eq!(fields[0].read_u32(record.data()).unwrap(), 8);
            assert_eq!(fields[1].is_present(record.data()), Ok(false));
            assert_eq!(fields[1].read_u16(record.data()), Err(FieldError::Absent));
            assert_eq!(fields[2].read_enum(record.data()), Err(FieldError::Absent));
            assert_eq!(fields[3].read_str(record.data()), Err(FieldError::Absent));
        }
    }

    #[test]
    fn test_rusty_vessel_record_macro_optional_bitmap_offset_matches_parse() {
        use crate::node::record::{fixed_area_size, parse_format, presence_bitmap_region};

        crate::rusty_vessel_record!(OptMixed {
            name: "optmixed",
            fields: {
                a: u8?,
                b: f64,
                c: u32?,
            }
        });

        let runtime_fields = parse_format(OptMixed::FORMAT_STR.trim()).unwrap();
        let (bitmap_offset, bitmap_len) = presence_bitmap_region(&runtime_fields).unwrap();
        assert_eq!(OptMixed::N_OPTIONAL, 2);
        assert_eq!(OptMixed::BITMAP_OFFSET, bitmap_offset);
        assert_eq!(OptMixed::BITMAP_LEN, bitmap_len);
        assert_eq!(OptMixed::FIXED_SIZE, fixed_area_size(&runtime_fields));
    }

    #[test]
    fn test_rusty_vessel_record_macro_truncation_bitmap_offset_matches_parse() {
        use crate::node::record::{fixed_area_size, parse_format, truncation_bitmap_region};

        // Both bitmaps at once: the truncation one follows the presence
        // one, and only the `str` fields are counted into it.
        crate::rusty_vessel_record!(TruncMixed {
            name: "truncmixed",
            fields: {
                a: str,
                b: u32?,
                c: str?,
            }
        });

        let runtime_fields = parse_format(TruncMixed::FORMAT_STR.trim()).unwrap();
        let (trunc_offset, trunc_len) = truncation_bitmap_region(&runtime_fields).unwrap();
        assert_eq!(TruncMixed::N_VAR, 2);
        assert_eq!(TruncMixed::TRUNC_OFFSET, trunc_offset);
        assert_eq!(TruncMixed::TRUNC_LEN, trunc_len);
        assert_eq!(TruncMixed::FIXED_SIZE, fixed_area_size(&runtime_fields));
    }

    #[test]
    fn test_rusty_vessel_record_macro_optional_ip() {
        use crate::node::record::FieldError;
        use crate::registry::RecordTypeRegistry;
        use std::net::{IpAddr, Ipv4Addr};

        crate::rusty_vessel_record!(Peer {
            name: "peer",
            fields: {
                addr: ip?,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let peer = Peer::register(&registry).unwrap();

        let addr = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        peer.write(&mut ch, Some(addr)).unwrap();
        peer.write(&mut ch, None).unwrap();

        let reader = subscribe_reader(&ch);
        {
            let record = reader.next_record().unwrap();
            let meta = store.resolve_meta(record.id());
            assert_eq!(meta.fields()[0].read_ip(record.data()).unwrap(), addr);
        }
        {
            let record = reader.next_record().unwrap();
            let meta = store.resolve_meta(record.id());
            assert_eq!(
                meta.fields()[0].read_ip(record.data()),
                Err(FieldError::Absent)
            );
        }
    }

    fn store_with_limit(limit: usize) -> crate::node::local::LocalStoreHandle {
        LocalStore::new_with_limit(65536, 4096, limit)
    }

    /// Sink counting only truncation reports.
    fn install_truncation_counter(
        store: &crate::node::local::LocalStoreHandle,
    ) -> Arc<std::sync::atomic::AtomicUsize> {
        use crate::node::local::{RecordStats, RecordStatsSink};
        use std::sync::atomic::Ordering;
        struct Trunc(Arc<std::sync::atomic::AtomicUsize>);
        impl RecordStatsSink for Trunc {
            fn node_retired(&self, _: RecordStats) {}
            fn record_truncated(&self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        store.set_record_stats_sink(Arc::new(Trunc(Arc::clone(&count))));
        count
    }

    #[test]
    fn truncation_starves_later_fields_first_come_first_served() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Pair {
            name: "trunc_pair",
            fields: {
                key: str,
                value: str,
            }
        });

        // A 40-byte limit buys 32 bytes of payload. Layout: two u16
        // slots, one truncation byte -> fixed 5. Two present strings owe
        // 2 each, leaving 23 for content - of which only 22 are
        // spendable, since a grant stays even.
        let store = store_with_limit(40);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let pair = Pair::register(&registry).unwrap();

        let truncated = install_truncation_counter(&store);
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        pair.write(&mut ch, "0123456789012345678901234567890123456789", "v")
            .unwrap();
        // Two fields were cut, but it is one truncated record.
        assert_eq!(truncated.load(std::sync::atomic::Ordering::Relaxed), 1);

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();

        // The first field takes the whole pool, evenly.
        assert_eq!(
            fields[0].read_str(record.data()).unwrap(),
            b"0123456789012345678901"
        );
        assert!(fields[0].is_truncated(record.data()).unwrap());
        // The second keeps its slot but has nothing left to put in it.
        assert_eq!(fields[1].read_str(record.data()).unwrap(), b"");
        assert!(fields[1].is_truncated(record.data()).unwrap());
        assert!(meta.any_truncated(record.data()));
        assert!(record.data().len() <= 32);
    }

    #[test]
    fn a_field_that_fits_is_not_flagged() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Fits {
            name: "trunc_fits",
            fields: {
                key: str,
                value: str,
            }
        });

        let store = store_with_limit(64);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let rec = Fits::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        rec.write(&mut ch, "host", "example.com").unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        assert_eq!(fields[0].read_str(record.data()).unwrap(), b"host");
        assert_eq!(fields[1].read_str(record.data()).unwrap(), b"example.com");
        assert!(!meta.any_truncated(record.data()));
    }

    #[test]
    fn an_absent_optional_neither_competes_nor_flags() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Maybe {
            name: "trunc_maybe",
            fields: {
                first: str,
                second: str?,
            }
        });

        // Only `first` is present, so it is owed one prefix, not two.
        let store = store_with_limit(40);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let rec = Maybe::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        rec.write(&mut ch, "0123456789012345678901234567890123456789", None)
            .unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        // Fixed 6 (two slots, presence byte, truncation byte), one
        // prefix owed -> 24 for content.
        assert_eq!(
            fields[0].read_str(record.data()).unwrap(),
            b"012345678901234567890123"
        );
        assert!(fields[0].is_truncated(record.data()).unwrap());
        // The absent field's bit is positional and stays clear.
        assert!(!fields[1].is_truncated(record.data()).unwrap());
    }

    #[test]
    fn a_record_whose_prefixes_do_not_fit_is_not_written() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(TooBig {
            name: "trunc_toobig",
            fields: {
                code: u64,
                body: str,
            }
        });

        // u64 at 0, slot at 8, truncation at 10 -> fixed 11, plus the
        // one prefix owed. Nothing can be cut to reach 12.
        let store = store_with_limit(12);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let rec = TooBig::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        assert!(matches!(
            rec.write(&mut ch, 1u64, ""),
            Err(crate::node::local::NodeError::Oversized)
        ));

        let reader = subscribe_reader(&ch);
        assert!(reader.next_record().is_none());
    }

    #[test]
    fn text_content_is_cut_but_prefix_and_delimiter_are_not() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Header {
            name: "trunc_header",
            fields: {
                line: t,
            }
        });

        // 1 truncation byte + 2 length bytes + "Cookie" + ": " -> 11,
        // leaving 21 of the 32 for the value.
        let store = store_with_limit(40);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let hdr = Header::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        hdr.write(&mut ch, "Cookie", ": ", "session=abc123def456ghi789")
            .unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        assert_eq!(
            fields[0].read_text_value(record.data()).unwrap(),
            b"session=abc123def456g"
        );
        assert_eq!(
            fields[0].read_text_prefix(record.data()).unwrap(),
            b"Cookie"
        );
        assert!(fields[0].is_truncated(record.data()).unwrap());
    }

    #[test]
    fn a_text_record_with_no_room_for_its_delimiter_is_not_written() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Narrow {
            name: "trunc_narrow",
            fields: {
                line: t,
            }
        });

        let store = store_with_limit(8);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let rec = Narrow::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        assert!(matches!(
            rec.write(&mut ch, "a-long-prefix", ": ", ""),
            Err(crate::node::local::NodeError::Oversized)
        ));
        assert!(subscribe_reader(&ch).next_record().is_none());
    }

    #[test]
    fn a_prefix_too_long_for_its_length_byte_is_refused() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Wide {
            name: "trunc_wide",
            fields: {
                line: t,
            }
        });

        let store = create_store();
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let rec = Wide::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let long = "p".repeat(256);
        assert!(matches!(
            rec.write(&mut ch, &long, ": ", "v"),
            Err(crate::node::local::NodeError::Oversized)
        ));
    }

    #[test]
    fn preformatted_text_is_cut_only_past_its_delimiter() {
        use crate::registry::RecordTypeRegistry;

        crate::rusty_vessel_record!(Pre {
            name: "trunc_pre",
            fields: {
                line: t,
            }
        });

        // 3 header bytes + 6 prefix + 2 delimiter -> 11, leaving 21.
        let store = store_with_limit(40);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let rec = Pre::register(&registry).unwrap();

        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        rec.write_formatted(&mut ch, "Cookie: session=abc123def456ghi789", 6, 2)
            .unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        let meta = store.resolve_meta(record.id());
        let fields = meta.fields();
        assert_eq!(
            fields[0].read_text_prefix(record.data()).unwrap(),
            b"Cookie"
        );
        assert_eq!(
            fields[0].read_text_value(record.data()).unwrap(),
            b"session=abc123def456g"
        );
        assert!(fields[0].is_truncated(record.data()).unwrap());
    }
}
