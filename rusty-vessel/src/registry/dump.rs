// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Machine-readable schema dump.
//!
//! Renders registered record types into the *source* shape - the same
//! [`Schema`]/[`RecordEntry`] tree the TOML importer consumes.
//!
//! One shape does not survive the round trip. A record registered from a
//! hand-written format string with nameless fields (`"%u32 %u32"`) has no name
//! to emit and dumps with an empty one. Neither TOML nor
//! `rusty_vessel_record!` can declare such a field, so it arises only from
//! [`RecordSpec::format`], and a re-import rejects it at identifier
//! validation rather than inventing a name.
//!
//! [`RecordSpec::format`]: super::RecordSpec::format

use thiserror::Error;

use crate::format::FORMAT_VERSION;
use crate::node::{FieldDescriptor, RecordMeta};
use crate::protocol::{FieldType, Specifier};

use super::spec::{FieldEntry, RecordEntry, Schema, VariantEntry};

/// What a dump includes.
#[derive(Debug, Clone, Copy, Default)]
pub struct DumpOptions {
    /// Include record types marked `unlisted`. Off by default: a dump is the
    /// schema's default enumeration, which is exactly what the flag excludes a
    /// record from.
    pub include_unlisted: bool,
}

#[derive(Error, Debug)]
pub enum DumpError {
    #[error("JSON serialization failed: {0}")]
    Json(String),
    #[error("TOML serialization failed: {0}")]
    Toml(String),
}

/// Dump the schema
///
/// `metas` is what a store's `record_types()` returns, which already
/// leaves out library plumbing - phantoms and the registry's own record
/// type - so nothing here needs to; see `RecordMeta::is_internal`.
pub fn dump_schema(metas: &[&RecordMeta], opts: DumpOptions) -> Schema {
    let records = metas
        .iter()
        .filter(|meta| opts.include_unlisted || !meta.unlisted())
        .map(|meta| record_entry(meta))
        .collect();
    Schema {
        version: FORMAT_VERSION,
        records,
    }
}

/// Serialize a dump as JSON.
pub fn to_json(schema: &Schema) -> Result<String, DumpError> {
    serde_json::to_string_pretty(schema).map_err(|e| DumpError::Json(e.to_string()))
}

/// Serialize a dump as TOML, in the form the importer accepts.
pub fn to_toml(schema: &Schema) -> Result<String, DumpError> {
    toml::to_string_pretty(schema).map_err(|e| DumpError::Toml(e.to_string()))
}

fn record_entry(meta: &RecordMeta) -> RecordEntry {
    let prefix = meta.prefix_field();
    let fields = meta
        .fields()
        .iter()
        .enumerate()
        .map(|(i, fd)| FieldEntry {
            name: fd.name.clone(),
            ty: type_name(&fd.field_type).to_string(),
            doc: fd.doc.clone(),
            variants: variant_entries(fd),
            optional: fd.presence.is_some(),
            display: fd.default_spec.as_ref().and_then(specifier_token),
            prefix: prefix == Some(i),
        })
        .collect();
    RecordEntry {
        name: meta.name().to_string(),
        doc: meta.doc().map(str::to_string),
        display: meta.display().map(str::to_string),
        once: meta.once(),
        unlisted: meta.unlisted(),
        fields,
    }
}

/// Variant list for an `enum` field, empty for every other type. A variant
/// with neither a display text nor a doc uses the bare-string shorthand, so a
/// dump reads like a hand-written schema.
fn variant_entries(fd: &FieldDescriptor) -> Vec<VariantEntry> {
    let FieldType::Enum(variants) = &fd.field_type else {
        return Vec::new();
    };
    variants
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let text = fd.variant_texts.get(i).cloned().flatten();
            let doc = fd.variant_docs.get(i).cloned().flatten();
            if text.is_none() && doc.is_none() {
                VariantEntry::Name(name.clone())
            } else {
                VariantEntry::Named {
                    name: name.clone(),
                    text,
                    doc,
                }
            }
        })
        .collect()
}

/// Schema-level type name, the inverse of the `field_specifier` mapping the
/// importer applies.
fn type_name(ft: &FieldType) -> &'static str {
    match ft {
        FieldType::U8 => "u8",
        FieldType::U16 => "u16",
        FieldType::U32 => "u32",
        FieldType::U64 => "u64",
        FieldType::I8 => "i8",
        FieldType::I16 => "i16",
        FieldType::I32 => "i32",
        FieldType::I64 => "i64",
        FieldType::F32 => "f32",
        FieldType::F64 => "f64",
        FieldType::Str => "str",
        FieldType::Enum(_) => "enum",
        FieldType::IpAddr => "ip",
        FieldType::Text => "t",
        FieldType::Timestamp => "ts",
    }
}

/// Inverse of the display-specifier parser. `Default` yields `None` because it
/// is the absence of a specifier; `Unknown` yields `None` because it stands
/// for a token this build could not interpret, which it therefore cannot
/// reproduce.
fn specifier_token(spec: &Specifier) -> Option<String> {
    Some(match spec {
        Specifier::Default | Specifier::Unknown => return None,
        Specifier::Decimal => "d".to_string(),
        Specifier::Hex => "x".to_string(),
        Specifier::HexUpper => "X".to_string(),
        Specifier::Octal => "o".to_string(),
        Specifier::Binary => "b".to_string(),
        Specifier::Identifier => "i".to_string(),
        Specifier::Ascii => "a".to_string(),
        Specifier::Utf8 => "s".to_string(),
        Specifier::Precision(n) => format!(".{n}"),
    })
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    use super::*;
    use crate::node::local::LocalStore;
    use crate::registry::{RecordSpec, RecordTypeRegistry};

    fn create_registry() -> RecordTypeRegistry {
        let store = LocalStore::new(65536, 4096);
        RecordTypeRegistry::new(store).unwrap()
    }

    /// One record per schema feature the dump has to carry across.
    fn register_all(reg: &RecordTypeRegistry) {
        reg.register(
            RecordSpec::new("header")
                .format("%s:name %s?:value")
                .doc("One request header")
                .field_prefix("name")
                .field_doc("name", "Header name"),
        )
        .unwrap();
        reg.register(
            RecordSpec::new("temp")
                .format("%f32:celsius")
                .field_display("celsius", ".2"),
        )
        .unwrap();
        reg.register(
            RecordSpec::new("start")
                .format("%enum(Client,Backend):side %ts:at")
                .once()
                .display("{side} at {at}")
                .field_variant_text("side", "Client", "client-side")
                .field_variant_doc("side", "Client", "Arrived from a client"),
        )
        .unwrap();
        reg.register(RecordSpec::new("dbg").format("%u32:code").unlisted())
            .unwrap();
    }

    #[test]
    fn unlisted_excluded_by_default_and_included_on_request() {
        let reg = create_registry();
        register_all(&reg);
        let metas = reg.record_types();

        let default = dump_schema(&metas, DumpOptions::default());
        assert!(
            !default.records.iter().any(|r| r.name == "dbg"),
            "unlisted record present in a default dump"
        );

        let full = dump_schema(
            &metas,
            DumpOptions {
                include_unlisted: true,
            },
        );
        let dbg = full
            .records
            .iter()
            .find(|r| r.name == "dbg")
            .expect("unlisted record missing when requested");
        assert!(dbg.unlisted);
    }

    #[test]
    fn plumbing_is_never_dumped() {
        // The registry's own record type sits in slot 1 of every store,
        // but the store's enumeration hides it, so a full dump holds
        // exactly the caller's records and re-imports without colliding.
        let reg = create_registry();
        register_all(&reg);
        let schema = dump_schema(
            &reg.record_types(),
            DumpOptions {
                include_unlisted: true,
            },
        );
        assert!(!schema.records.iter().any(|r| r.name.starts_with('_')));
        assert_eq!(schema.records.len(), 4);
    }

    #[test]
    fn toml_round_trip_preserves_the_hashed_contract() {
        // `record_hash` is a function of FORMAT_VERSION, the record name, the
        // `once` flag and the format string verbatim. Equal values for those
        // across a dump/re-import cycle therefore mean equal hashes, which is
        // what makes a dumped schema safe to hand to codegen. The cosmetic
        // channels are checked too, since losing one would be silent.
        let source = create_registry();
        register_all(&source);
        let before = source.record_types();
        let text = to_toml(&dump_schema(
            &before,
            DumpOptions {
                include_unlisted: true,
            },
        ))
        .unwrap();

        let target = create_registry();
        target.register_from_toml_str(&text).unwrap();
        let after = target.record_types();

        assert_eq!(before.len(), after.len());
        for (b, a) in before.iter().zip(after.iter()) {
            assert_eq!(b.name(), a.name());
            assert_eq!(b.once(), a.once(), "{}", b.name());
            assert_eq!(b.format(), a.format(), "{}", b.name());
            assert_eq!(b.unlisted(), a.unlisted(), "{}", b.name());
            assert_eq!(b.doc(), a.doc(), "{}", b.name());
            assert_eq!(b.display(), a.display(), "{}", b.name());
            assert_eq!(b.prefix_field(), a.prefix_field(), "{}", b.name());
            assert_eq!(b.fields().len(), a.fields().len(), "{}", b.name());
            for (fb, fa) in b.fields().iter().zip(a.fields()) {
                assert_eq!(fb.name, fa.name);
                assert_eq!(fb.field_type, fa.field_type);
                assert_eq!(fb.doc, fa.doc);
                assert_eq!(fb.presence.is_some(), fa.presence.is_some());
                assert_eq!(fb.variant_texts, fa.variant_texts);
                assert_eq!(fb.variant_docs, fa.variant_docs);
                assert_eq!(
                    fb.default_spec.as_ref().and_then(specifier_token),
                    fa.default_spec.as_ref().and_then(specifier_token),
                );
            }
        }
    }

    #[test]
    fn json_round_trip_matches_the_toml_one() {
        // Both encoders serialize the same tree, so a JSON dump re-imports to
        // the same schema a TOML dump does.
        let source = create_registry();
        register_all(&source);
        let schema = dump_schema(
            &source.record_types(),
            DumpOptions {
                include_unlisted: true,
            },
        );
        let json = to_json(&schema).unwrap();
        let parsed: Schema = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.version, FORMAT_VERSION);
        assert_eq!(
            to_toml(&parsed).unwrap(),
            to_toml(&schema).unwrap(),
            "JSON and TOML encodings disagree about the tree"
        );
    }

    #[test]
    fn plain_variants_use_the_shorthand() {
        // A variant with no text and no doc dumps as a bare string, so output
        // reads like a hand-written schema rather than a table per variant.
        let reg = create_registry();
        reg.register(
            RecordSpec::new("kind")
                .format("%enum(Alpha,Beta):k")
                .field_variant_text("k", "Beta", "beta-ish"),
        )
        .unwrap();
        let schema = dump_schema(&reg.record_types(), DumpOptions::default());
        let variants = &schema.records[0].fields[0].variants;
        assert!(matches!(variants[0], VariantEntry::Name(ref n) if n == "Alpha"));
        assert!(matches!(
            variants[1],
            VariantEntry::Named {
                text: Some(ref t), ..
            } if t == "beta-ish"
        ));
    }

    #[test]
    fn every_dumped_field_is_named() {
        // The dump is total because a nameless field cannot be registered at
        // all; nothing it can encounter lacks a name to emit.
        let reg = create_registry();
        assert!(
            reg.register(RecordSpec::new("anon").format("%u32 %u32"))
                .is_err(),
            "a nameless field must be rejected at registration"
        );
        register_all(&reg);
        let schema = dump_schema(
            &reg.record_types(),
            DumpOptions {
                include_unlisted: true,
            },
        );
        for record in &schema.records {
            for field in &record.fields {
                assert!(!field.name.is_empty(), "unnamed field in {}", record.name);
            }
        }
    }

    #[test]
    fn json_dump_shape() {
        let reg = create_registry();
        register_all(&reg);
        assert_snapshot!(
            to_json(&dump_schema(
                &reg.record_types(),
                DumpOptions {
                    include_unlisted: true
                }
            ))
            .unwrap()
        );
    }

    #[test]
    fn toml_dump_shape() {
        let reg = create_registry();
        register_all(&reg);
        assert_snapshot!(
            to_toml(&dump_schema(
                &reg.record_types(),
                DumpOptions {
                    include_unlisted: true
                }
            ))
            .unwrap()
        );
    }
}
