// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Declarative record-type specifications and the loaders that register
//! them.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::{RecordSpec, RecordTypeRegistry, Registered, RegistrationError};
use crate::format::{FORMAT_VERSION, RecordId};
use crate::node::RecordMeta;

/// File extensions a directory scan will attempt to load.
const KNOWN_EXTENSIONS: &[&str] = &["toml"];

#[derive(Debug, Error)]
pub enum SpecError {
    #[error("parse error: {0}")]
    Parse(String),
    #[error("invalid spec for record {record:?}: {msg}")]
    InvalidSpec { record: String, msg: String },
    #[error(transparent)]
    Registration(#[from] RegistrationError),
    #[error("schema version {got} does not match supported FORMAT_VERSION {want}")]
    VersionMismatch { got: u32, want: u32 },
    #[error("I/O error")]
    Io(#[from] std::io::Error),
}

/// `skip_serializing_if` predicate: keep a dump free of `= false` noise.
fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schema {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<RecordEntry>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordEntry {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub once: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub unlisted: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<FieldEntry>,
}

/// One enum variant. Either a bare identifier string (shorthand: the
/// display text equals the identifier) or a `{ name, text }` table giving a
/// distinct display text. The identifier is the binary contract (it appears
/// in the format string); the text is cosmetic.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VariantEntry {
    Name(String),
    Named {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doc: Option<String>,
    },
}

impl VariantEntry {
    /// The variant identifier (the contract name).
    pub fn name(&self) -> &str {
        match self {
            VariantEntry::Name(s) => s,
            VariantEntry::Named { name, .. } => name,
        }
    }

    /// The explicit display text, if one was declared.
    pub fn text(&self) -> Option<&str> {
        match self {
            VariantEntry::Name(_) => None,
            VariantEntry::Named { text, .. } => text.as_deref(),
        }
    }

    /// The documentation string, if one was declared.
    pub fn doc(&self) -> Option<&str> {
        match self {
            VariantEntry::Name(_) => None,
            VariantEntry::Named { doc, .. } => doc.as_deref(),
        }
    }
}

impl From<&str> for VariantEntry {
    fn from(s: &str) -> Self {
        VariantEntry::Name(s.to_string())
    }
}

impl From<String> for VariantEntry {
    fn from(s: String) -> Self {
        VariantEntry::Name(s)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldEntry {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<VariantEntry>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
    /// Default render specifier for this field: the `spec` body of a
    /// `{field:spec}` display reference (e.g. `".2"`, `"x"`). Applied
    /// wherever the display defers to the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    /// Declares this `str` or `enum` field as the record's prefix: what a
    /// query `:prefix` matches against, rendered with a trailing `:` by the
    /// default display. At most one field per record.
    #[serde(default, skip_serializing_if = "is_false")]
    pub prefix: bool,
}

/// Translate a field's schema-level type into the format-string
/// specifier the parser consumes (e.g. `str` -> `s`, `enum` ->
/// `enum(A,B,C)`).
fn field_specifier(field: &FieldEntry) -> Result<String, String> {
    match field.ty.as_str() {
        "u8" | "u16" | "u32" | "u64" | "i8" | "i16" | "i32" | "i64" | "f32" | "f64" | "ip"
        | "t" | "ts" => Ok(field.ty.clone()),
        "str" => Ok("s".to_string()),
        "enum" => {
            if field.variants.is_empty() {
                return Err("enum requires non-empty `variants` list".to_string());
            }
            // Variant identifiers are the contract and become C/Rust
            // symbols, so they must be identifiers (reject); free-form
            // display goes in the variant's `text`.
            let mut names = Vec::with_capacity(field.variants.len());
            for v in &field.variants {
                if !crate::node::record::is_identifier(v.name()) {
                    return Err(format!(
                        "enum variant name {:?} must be a valid identifier; \
                         use {{ name = \"Ident\", text = {:?} }} for free-form display text",
                        v.name(),
                        v.name(),
                    ));
                }
                names.push(v.name());
            }
            Ok(format!("enum({})", names.join(",")))
        }
        other => Err(format!("unknown field type {other:?}")),
    }
}

/// Build the binary field-format string for a record, or `None` when the
/// record declares no fields.
///
/// Also the home for per-record constraints a declarative schema can
/// express but the builder API cannot: a field list may name two prefix
/// fields, where `RecordSpec::field_prefix` can only hold one. Shared with
/// codegen so both the runtime loader and the build-time generator apply
/// them.
pub fn build_format(record: &RecordEntry) -> Result<Option<String>, String> {
    if record.fields.is_empty() {
        return Ok(None);
    }
    let prefixed: Vec<&str> = record
        .fields
        .iter()
        .filter(|f| f.prefix)
        .map(|f| f.name.as_str())
        .collect();
    if prefixed.len() > 1 {
        return Err(format!(
            "fields {} all declare `prefix`; a record has at most one prefix field",
            prefixed
                .iter()
                .map(|n| format!("{n:?}"))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    let mut parts = Vec::with_capacity(record.fields.len());
    for field in &record.fields {
        if field.optional && field.ty == "t" {
            return Err("type \"t\" may not be optional".to_string());
        }
        if field.prefix && field.ty != "str" && field.ty != "enum" {
            return Err(format!(
                "field {:?} declares `prefix` but has type {:?}; only \"str\" and \"enum\" may be a prefix field",
                field.name, field.ty,
            ));
        }
        let marker = if field.optional { "?" } else { "" };
        parts.push(format!(
            "%{}{}:{}",
            field_specifier(field)?,
            marker,
            field.name
        ));
    }
    Ok(Some(parts.join(" ")))
}

/// Parse a TOML spec document.
pub fn parse_toml(input: &str) -> Result<Schema, SpecError> {
    toml::from_str(input).map_err(|e| SpecError::Parse(e.to_string()))
}

/// Read and parse a spec file, dispatching on its extension.
fn parse_file(path: &Path) -> Result<Schema, SpecError> {
    let text = std::fs::read_to_string(path)?;
    match path.extension().and_then(|e| e.to_str()) {
        Some("toml") => parse_toml(&text),
        other => Err(SpecError::Parse(format!(
            "unsupported spec file extension {:?} for {}",
            other.unwrap_or(""),
            path.display()
        ))),
    }
}

/// A record successfully registered during a directory load.
#[derive(Debug)]
pub struct LoadedRecord {
    pub name: String,
    pub id: RecordId,
    /// `true` if this load created the type, `false` if it matched a type
    /// already registered (an idempotent re-register).
    pub created: bool,
}

/// A spec that could not be loaded, attributed to its source file and -
/// for per-record failures - the offending record name.
#[derive(Debug)]
pub struct LoadFailure {
    pub path: PathBuf,
    pub record: Option<String>,
    pub error: SpecError,
}

/// Owned summary of a directory load. Owned rather than borrowed so a
/// multi-file report does not pin the registry lock.
#[derive(Debug, Default)]
pub struct DirReport {
    pub loaded: Vec<LoadedRecord>,
    pub failures: Vec<LoadFailure>,
}

fn check_version(got: u32) -> Result<(), SpecError> {
    if got != FORMAT_VERSION {
        return Err(SpecError::VersionMismatch {
            got,
            want: FORMAT_VERSION,
        });
    }
    Ok(())
}

/// Assemble a `RecordSpec` from a parsed entry and its pre-built format
/// string. Both borrows must outlive the returned spec.
fn build_spec<'a>(record: &'a RecordEntry, format: &'a Option<String>) -> RecordSpec<'a> {
    let mut spec = RecordSpec::new(&record.name);
    if let Some(f) = format {
        spec = spec.format(f);
    }
    if let Some(d) = &record.display {
        spec = spec.display(d);
    }
    if let Some(d) = &record.doc {
        spec = spec.doc(d);
    }
    if record.once {
        spec = spec.once();
    }
    if record.unlisted {
        spec = spec.unlisted();
    }
    for field in &record.fields {
        if let Some(d) = &field.doc {
            spec = spec.field_doc(&field.name, d);
        }
        if let Some(d) = &field.display {
            spec = spec.field_display(&field.name, d);
        }
        if field.prefix {
            spec = spec.field_prefix(&field.name);
        }
        for variant in &field.variants {
            if let Some(text) = variant.text() {
                spec = spec.field_variant_text(&field.name, variant.name(), text);
            }
            if let Some(doc) = variant.doc() {
                spec = spec.field_variant_doc(&field.name, variant.name(), doc);
            }
        }
    }
    spec
}

impl RecordTypeRegistry {
    /// Register every record declared in a parsed schema, fail-fast.
    fn register_schema(&self, schema: Schema) -> Result<Vec<&RecordMeta>, SpecError> {
        check_version(schema.version)?;

        // Pre-build all format strings so they outlive the per-iteration
        // `RecordSpec` borrows.
        let mut formats: Vec<Option<String>> = Vec::with_capacity(schema.records.len());
        for record in &schema.records {
            let f = build_format(record).map_err(|msg| SpecError::InvalidSpec {
                record: record.name.clone(),
                msg,
            })?;
            formats.push(f);
        }

        let mut out = Vec::with_capacity(schema.records.len());
        for (record, format) in schema.records.iter().zip(formats.iter()) {
            out.push(self.register(build_spec(record, format))?.meta());
        }
        Ok(out)
    }

    /// Register all record types declared in a TOML string. The caller
    /// asserts the format; returns metas in document order.
    pub fn register_from_toml_str(&self, input: &str) -> Result<Vec<&RecordMeta>, SpecError> {
        let schema = parse_toml(input)?;
        self.register_schema(schema)
    }

    /// Register all record types declared in a spec file, dispatching on
    /// its extension.
    pub fn register_from_file(&self, path: &Path) -> Result<Vec<&RecordMeta>, SpecError> {
        let schema = parse_file(path)?;
        self.register_schema(schema)
    }

    /// Scan a directory and mass-register every record type found in its
    /// spec files.
    ///
    /// Best-effort: a file that cannot be read, parsed, or whose version
    /// is unsupported fails wholesale; within a parseable file each record
    /// registers independently, so one conflicting record does not block
    /// its siblings. All failures are collected into the returned report.
    /// The outer `Err` is reserved for failing to *list* the directory.
    ///
    /// Files are scanned in filename order so record-id assignment is
    /// deterministic. Only files with a known extension
    /// (`KNOWN_EXTENSIONS`) are considered.
    pub fn register_from_dir(&self, dir: &Path) -> Result<DirReport, std::io::Error> {
        let mut paths: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if !path.is_file() {
                continue;
            }
            let known = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| KNOWN_EXTENSIONS.contains(&e))
                .unwrap_or(false);
            if known {
                paths.push(path);
            }
        }
        paths.sort();

        let mut report = DirReport::default();
        for path in paths {
            let schema = match parse_file(&path) {
                Ok(s) => s,
                Err(error) => {
                    report.failures.push(LoadFailure {
                        path,
                        record: None,
                        error,
                    });
                    continue;
                }
            };
            if schema.version != FORMAT_VERSION {
                report.failures.push(LoadFailure {
                    path,
                    record: None,
                    error: SpecError::VersionMismatch {
                        got: schema.version,
                        want: FORMAT_VERSION,
                    },
                });
                continue;
            }
            for record in &schema.records {
                let format = match build_format(record) {
                    Ok(f) => f,
                    Err(msg) => {
                        report.failures.push(LoadFailure {
                            path: path.clone(),
                            record: Some(record.name.clone()),
                            error: SpecError::InvalidSpec {
                                record: record.name.clone(),
                                msg,
                            },
                        });
                        continue;
                    }
                };
                match self.register(build_spec(record, &format)) {
                    Ok(reg) => {
                        let created = matches!(reg, Registered::Created(_));
                        let meta = reg.meta();
                        report.loaded.push(LoadedRecord {
                            name: meta.name().to_string(),
                            id: meta.id(),
                            created,
                        });
                    }
                    Err(e) => report.failures.push(LoadFailure {
                        path: path.clone(),
                        record: Some(record.name.clone()),
                        error: e.into(),
                    }),
                }
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::local::LocalStore;
    use tempfile::TempDir;

    fn create_registry() -> RecordTypeRegistry {
        let store = LocalStore::new(65536, 4096);
        RecordTypeRegistry::new(store).unwrap()
    }

    fn rec(name: &str, fields: Vec<FieldEntry>) -> RecordEntry {
        RecordEntry {
            name: name.to_string(),
            doc: None,
            display: None,
            once: false,
            fields,
            ..Default::default()
        }
    }

    fn field(name: &str, ty: &str) -> FieldEntry {
        FieldEntry {
            name: name.to_string(),
            ty: ty.to_string(),
            doc: None,
            variants: Vec::new(),
            optional: false,
            display: None,
            prefix: false,
        }
    }

    // ---- build_format (canonical home for these assertions) ----

    #[test]
    fn build_format_basic() {
        let r = rec(
            "temperature",
            vec![field("value", "f32"), field("unit", "u8")],
        );
        assert_eq!(
            build_format(&r).unwrap().as_deref(),
            Some("%f32:value %u8:unit"),
        );
    }

    #[test]
    fn build_format_str_maps_to_s() {
        let r = rec("logentry", vec![field("body", "str")]);
        assert_eq!(build_format(&r).unwrap().as_deref(), Some("%s:body"));
    }

    #[test]
    fn build_format_ts_passes_through() {
        let r = rec("checkpoint", vec![field("when", "ts")]);
        assert_eq!(build_format(&r).unwrap().as_deref(), Some("%ts:when"));
    }

    #[test]
    fn build_format_enum() {
        let mut f = field("kind", "enum");
        f.variants = vec!["client".into(), "backend".into()];
        let r = rec("start", vec![f]);
        assert_eq!(
            build_format(&r).unwrap().as_deref(),
            Some("%enum(client,backend):kind"),
        );
    }

    #[test]
    fn build_format_optional_marker() {
        let mut status = field("status", "u16");
        status.optional = true;
        let mut detail = field("detail", "str");
        detail.optional = true;
        let r = rec("conn", vec![field("code", "u32"), status, detail]);
        assert_eq!(
            build_format(&r).unwrap().as_deref(),
            Some("%u32:code %u16?:status %s?:detail"),
        );
    }

    #[test]
    fn build_format_optional_text_errors() {
        let mut line = field("line", "t");
        line.optional = true;
        let err = build_format(&rec("bad", vec![line])).unwrap_err();
        assert!(err.contains("may not be optional"), "got: {err}");
    }

    #[test]
    fn build_format_two_prefix_fields_errors() {
        // A field list can express what the builder cannot: two prefix
        // fields. Rejected here, since `field_prefix` would silently keep
        // only the last one.
        let mut a = field("a", "str");
        a.prefix = true;
        let mut b = field("b", "str");
        b.prefix = true;
        let err = build_format(&rec("header", vec![a, b])).unwrap_err();
        assert!(err.contains("at most one prefix field"), "got: {err}");
    }

    #[test]
    fn build_format_prefix_on_unsupported_type_errors() {
        let mut code = field("code", "u32");
        code.prefix = true;
        let err = build_format(&rec("sensor", vec![code])).unwrap_err();
        assert!(
            err.contains("only \"str\" and \"enum\" may be a prefix"),
            "got: {err}"
        );
    }

    #[test]
    fn build_format_enum_prefix_allowed() {
        let mut dir = field("dir", "enum");
        dir.variants = vec!["Inbound".into(), "Outbound".into()];
        dir.prefix = true;
        assert_eq!(
            build_format(&rec("route", vec![dir, field("url", "str")]))
                .unwrap()
                .as_deref(),
            Some("%enum(Inbound,Outbound):dir %s:url"),
        );
    }

    #[test]
    fn build_format_empty_fields_is_none() {
        assert!(build_format(&rec("bare", vec![])).unwrap().is_none());
    }

    #[test]
    fn build_format_unknown_type_errors() {
        let err = build_format(&rec("bad", vec![field("x", "nope")])).unwrap_err();
        assert!(err.contains("unknown field type"), "got: {err}");
    }

    #[test]
    fn build_format_enum_without_variants_errors() {
        let err = build_format(&rec("bad", vec![field("x", "enum")])).unwrap_err();
        assert!(err.contains("variants"), "got: {err}");
    }

    // ---- register_from_toml_str ----

    #[test]
    fn register_basic_record() {
        let registry = create_registry();
        let toml = r#"
            version = 6
            [[records]]
            name = "temperature"
            fields = [
                { name = "value", type = "f32" },
                { name = "unit",  type = "u8"  },
            ]
        "#;
        let metas = registry.register_from_toml_str(toml).unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].name(), "temperature");
        assert_eq!(metas[0].fields().len(), 2);
        assert!(!metas[0].once());
        assert!(metas[0].doc().is_none());
    }

    #[test]
    fn register_variant_doc_from_toml() {
        let registry = create_registry();
        let toml = r#"
            version = 6
            [[records]]
            name = "route"
            fields = [
                { name = "dir", type = "enum", variants = [
                    { name = "Inbound",  text = "in", doc = "Traffic entering" },
                    { name = "Outbound" },
                ] },
            ]
        "#;
        let metas = registry.register_from_toml_str(toml).unwrap();
        let f = &metas[0].fields()[0];
        assert_eq!(
            f.variant_docs,
            vec![Some("Traffic entering".to_string()), None]
        );
        assert_eq!(f.variant_texts, vec![Some("in".to_string()), None]);
    }

    #[test]
    fn register_prefix_field_from_toml() {
        let registry = create_registry();
        let toml = r#"
            version = 6
            [[records]]
            name = "header"
            fields = [
                { name = "name",  type = "str", prefix = true },
                { name = "value", type = "str" },
            ]
        "#;
        let metas = registry.register_from_toml_str(toml).unwrap();
        assert_eq!(metas[0].prefix_field(), Some(0));
    }

    #[test]
    fn register_two_prefix_fields_rejected() {
        let registry = create_registry();
        let toml = r#"
            version = 6
            [[records]]
            name = "header"
            fields = [
                { name = "name",  type = "str", prefix = true },
                { name = "value", type = "str", prefix = true },
            ]
        "#;
        match registry.register_from_toml_str(toml).unwrap_err() {
            SpecError::InvalidSpec { msg, .. } => {
                assert!(msg.contains("at most one prefix field"), "got: {msg}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn register_doc_display_once() {
        let registry = create_registry();
        let toml = r#"
            version = 6
            [[records]]
            name = "Start"
            doc = "Transaction-kind discriminator"
            display = "{kind}"
            once = true
            fields = [
                { name = "kind", type = "enum",
                  variants = ["client", "backend"],
                  doc = "Source kind" },
            ]
        "#;
        let metas = registry.register_from_toml_str(toml).unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].name(), "Start");
        assert!(metas[0].once());
        assert_eq!(metas[0].doc(), Some("Transaction-kind discriminator"));
    }

    #[test]
    fn register_unlisted() {
        let registry = create_registry();
        let toml = r#"
            version = 6
            [[records]]
            name = "DebugOnly"
            unlisted = true
            fields = [
                { name = "detail", type = "str" },
            ]
            [[records]]
            name = "Listed"
            fields = [
                { name = "detail", type = "str" },
            ]
        "#;
        let metas = registry.register_from_toml_str(toml).unwrap();
        assert_eq!(metas.len(), 2);
        assert!(metas[0].unlisted());
        assert!(!metas[1].unlisted());
    }

    #[test]
    fn register_multiple_records() {
        let registry = create_registry();
        let toml = r#"
            version = 6
            [[records]]
            name = "first"
            fields = [{ name = "x", type = "u32" }]
            [[records]]
            name = "second"
            fields = [{ name = "y", type = "str" }]
        "#;
        let metas = registry.register_from_toml_str(toml).unwrap();
        assert_eq!(metas.len(), 2);
        assert_eq!(metas[0].name(), "first");
        assert_eq!(metas[1].name(), "second");
    }

    #[test]
    fn error_unknown_type() {
        let registry = create_registry();
        let toml = r#"
            version = 6
            [[records]]
            name = "bad"
            fields = [{ name = "x", type = "nope" }]
        "#;
        let err = registry.register_from_toml_str(toml).unwrap_err();
        match err {
            SpecError::InvalidSpec { record, msg } => {
                assert_eq!(record, "bad");
                assert!(msg.contains("unknown field type"), "got: {msg}");
            }
            other => panic!("expected InvalidSpec, got {other:?}"),
        }
    }

    #[test]
    fn error_text_with_siblings_caught_by_register() {
        // %t-must-be-sole is enforced by the format parser; verify the
        // loader surfaces it as a Registration error.
        let registry = create_registry();
        let toml = r#"
            version = 6
            [[records]]
            name = "bad"
            fields = [
                { name = "x", type = "t"   },
                { name = "y", type = "u32" },
            ]
        "#;
        let err = registry.register_from_toml_str(toml).unwrap_err();
        assert!(matches!(err, SpecError::Registration(_)));
    }

    #[test]
    fn error_malformed_toml() {
        let registry = create_registry();
        let err = registry
            .register_from_toml_str("this is not toml = [[[ \n")
            .unwrap_err();
        assert!(matches!(err, SpecError::Parse(_)));
    }

    #[test]
    fn error_unknown_top_level_key() {
        let registry = create_registry();
        let toml = r#"
            version = 6
            unexpected = "field"
            [[records]]
            name = "x"
            fields = [{ name = "a", type = "u8" }]
        "#;
        let err = registry.register_from_toml_str(toml).unwrap_err();
        assert!(matches!(err, SpecError::Parse(_)));
    }

    #[test]
    fn missing_version_is_parse_error() {
        let registry = create_registry();
        let toml = r#"
            [[records]]
            name = "x"
            fields = [{ name = "a", type = "u8" }]
        "#;
        let err = registry.register_from_toml_str(toml).unwrap_err();
        assert!(matches!(err, SpecError::Parse(_)));
    }

    #[test]
    fn str_version_mismatch_is_error() {
        let registry = create_registry();
        let toml = r#"
            version = 999
            [[records]]
            name = "x"
            fields = [{ name = "a", type = "u8" }]
        "#;
        let err = registry.register_from_toml_str(toml).unwrap_err();
        assert!(matches!(err, SpecError::VersionMismatch { got: 999, .. }));
    }

    // ---- register_from_file ----

    #[test]
    fn register_from_file_roundtrip() {
        let registry = create_registry();
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("loaded.toml");
        std::fs::write(
            &path,
            r#"
            version = 6
            [[records]]
            name = "loaded_from_file"
            fields = [{ name = "x", type = "u16" }]
            "#,
        )
        .unwrap();
        let metas = registry.register_from_file(&path).unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].name(), "loaded_from_file");
    }

    #[test]
    fn register_from_file_unsupported_extension() {
        let registry = create_registry();
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("spec.yaml");
        std::fs::write(&path, "version: 1\n").unwrap();
        let err = registry.register_from_file(&path).unwrap_err();
        assert!(matches!(err, SpecError::Parse(_)));
    }

    // ---- register_from_dir ----

    fn write_dir(files: &[(&str, &str)]) -> TempDir {
        let dir = TempDir::new().unwrap();
        for (name, body) in files {
            std::fs::write(dir.path().join(name), body).unwrap();
        }
        dir
    }

    #[test]
    fn dir_happy_path() {
        let registry = create_registry();
        let dir = write_dir(&[
            (
                "a.toml",
                "version = 6\n[[records]]\nname = \"alpha\"\nfields = [{ name = \"x\", type = \"u32\" }]\n",
            ),
            (
                "b.toml",
                "version = 6\n[[records]]\nname = \"bravo\"\nfields = [{ name = \"y\", type = \"str\" }]\n",
            ),
        ]);
        let report = registry.register_from_dir(dir.path()).unwrap();
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        let names: Vec<&str> = report.loaded.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["alpha", "bravo"]);
    }

    #[test]
    fn dir_registration_order_is_sorted_by_filename() {
        let registry = create_registry();
        // Filename order (a before b) must drive id order regardless of
        // record content.
        let dir = write_dir(&[
            ("b.toml", "version = 6\n[[records]]\nname = \"bravo\"\n"),
            ("a.toml", "version = 6\n[[records]]\nname = \"alpha\"\n"),
        ]);
        let report = registry.register_from_dir(dir.path()).unwrap();
        assert_eq!(report.loaded.len(), 2);
        assert_eq!(report.loaded[0].name, "alpha");
        assert_eq!(report.loaded[1].name, "bravo");
        assert!(report.loaded[0].id < report.loaded[1].id);
    }

    #[test]
    fn dir_best_effort_on_malformed_file() {
        let registry = create_registry();
        let dir = write_dir(&[
            ("good.toml", "version = 6\n[[records]]\nname = \"good\"\n"),
            ("bad.toml", "this is not = [[[ toml\n"),
        ]);
        let report = registry.register_from_dir(dir.path()).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert_eq!(report.loaded[0].name, "good");
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].path.ends_with("bad.toml"));
        assert!(matches!(report.failures[0].error, SpecError::Parse(_)));
    }

    #[test]
    fn dir_version_mismatch_is_per_file_failure() {
        let registry = create_registry();
        let dir = write_dir(&[
            ("ok.toml", "version = 6\n[[records]]\nname = \"ok\"\n"),
            ("old.toml", "version = 999\n[[records]]\nname = \"old\"\n"),
        ]);
        let report = registry.register_from_dir(dir.path()).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert_eq!(report.loaded[0].name, "ok");
        assert_eq!(report.failures.len(), 1);
        assert!(matches!(
            report.failures[0].error,
            SpecError::VersionMismatch { got: 999, .. }
        ));
    }

    #[test]
    fn dir_per_record_conflict_does_not_block_siblings() {
        let registry = create_registry();
        // Pre-register "x" with one contract.
        registry
            .register_from_toml_str(
                "version = 6\n[[records]]\nname = \"x\"\nfields = [{ name = \"a\", type = \"u32\" }]\n",
            )
            .unwrap();
        // File redefines "x" with a conflicting contract, plus a fresh "y".
        let dir = write_dir(&[(
            "vmod.toml",
            "version = 6\n[[records]]\nname = \"x\"\nfields = [{ name = \"a\", type = \"u8\" }]\n\
             [[records]]\nname = \"y\"\nfields = [{ name = \"b\", type = \"u32\" }]\n",
        )]);
        let report = registry.register_from_dir(dir.path()).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert_eq!(report.loaded[0].name, "y");
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].record.as_deref(), Some("x"));
        assert!(matches!(
            report.failures[0].error,
            SpecError::Registration(RegistrationError::SpecMismatch(_))
        ));
    }

    #[test]
    fn dir_reload_is_idempotent() {
        let registry = create_registry();
        let dir = write_dir(&[(
            "a.toml",
            "version = 6\n[[records]]\nname = \"alpha\"\nfields = [{ name = \"x\", type = \"u32\" }]\n",
        )]);
        let first = registry.register_from_dir(dir.path()).unwrap();
        assert_eq!(first.loaded.len(), 1);
        assert!(first.loaded[0].created);

        let second = registry.register_from_dir(dir.path()).unwrap();
        assert_eq!(second.loaded.len(), 1);
        assert!(!second.loaded[0].created);
        assert_eq!(first.loaded[0].id, second.loaded[0].id);
    }

    #[test]
    fn dir_ignores_unknown_extensions() {
        let registry = create_registry();
        let dir = write_dir(&[
            ("good.toml", "version = 6\n[[records]]\nname = \"good\"\n"),
            ("README.txt", "not a spec file at all\n"),
        ]);
        let report = registry.register_from_dir(dir.path()).unwrap();
        assert_eq!(report.loaded.len(), 1);
        assert_eq!(report.loaded[0].name, "good");
        assert!(report.failures.is_empty(), "{:?}", report.failures);
    }

    #[test]
    fn dir_listing_error_is_outer_err() {
        let registry = create_registry();
        let missing = Path::new("/nonexistent/rusty-vessel/spec/dir");
        assert!(registry.register_from_dir(missing).is_err());
    }
}
