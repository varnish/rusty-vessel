// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! TOML schema loading for the codegen tool.
//!
//! The schema types and `build_format` are imported from `rusty-vessel`'s
//! shared spec core; this module adds the codegen-specific orchestration
//! (multi-file merge, version and duplicate-name checks, and a
//! `parse_format` cross-check) on top of them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use thiserror::Error;

pub use rusty_vessel::registry::{RecordEntry, Schema, build_format};

#[derive(Debug, Error)]
pub enum SchemaError {
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse {path}: {msg}")]
    Parse { path: PathBuf, msg: String },
    #[error(
        "{path}: schema version {got} does not match codegen's FORMAT_VERSION {want} \
         (regenerate against a matching rusty-vessel)"
    )]
    VersionMismatch { path: PathBuf, got: u32, want: u32 },
    #[error("duplicate record name {name:?}: first defined in {first}, redefined in {second}")]
    DuplicateName {
        name: String,
        first: PathBuf,
        second: PathBuf,
    },
    #[error(
        "record {name:?} in {second} and record {other:?} in {first} both map to the C \
         symbol fragment {symbol:?}"
    )]
    SymbolCollision {
        name: String,
        other: String,
        symbol: String,
        first: PathBuf,
        second: PathBuf,
    },
    #[error("invalid record {name:?} from {path}: {msg}")]
    InvalidRecord {
        path: PathBuf,
        name: String,
        msg: String,
    },
}

/// One input file's contribution to the module, in file order. The
/// grouping feeds the per-source record tables; everything else
/// consumes the flattened concatenation.
#[derive(Debug)]
pub struct SourceRecords {
    pub path: PathBuf,
    pub records: Vec<RecordEntry>,
}

/// Load all TOML schema files in CLI order, validate that every file
/// declares the required `version`, and reject duplicate record names
/// (case-insensitively) across files. Returns one group per input file,
/// in CLI order.
pub fn load(paths: &[PathBuf], required_version: u32) -> Result<Vec<SourceRecords>, SchemaError> {
    let mut sources: Vec<SourceRecords> = Vec::new();
    let mut seen: HashMap<String, PathBuf> = HashMap::new();
    let mut symbols: HashMap<String, (String, PathBuf)> = HashMap::new();

    for path in paths {
        let mut records: Vec<RecordEntry> = Vec::new();
        load_one(
            path,
            required_version,
            &mut records,
            &mut seen,
            &mut symbols,
        )?;
        sources.push(SourceRecords {
            path: path.clone(),
            records,
        });
    }

    Ok(sources)
}

/// Flatten loaded groups into the merged record list in load order.
pub fn flatten(sources: Vec<SourceRecords>) -> Vec<RecordEntry> {
    sources.into_iter().flat_map(|s| s.records).collect()
}

fn load_one(
    path: &Path,
    required_version: u32,
    records: &mut Vec<RecordEntry>,
    seen: &mut HashMap<String, PathBuf>,
    symbols: &mut HashMap<String, (String, PathBuf)>,
) -> Result<(), SchemaError> {
    let text = std::fs::read_to_string(path).map_err(|source| SchemaError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let schema: Schema =
        rusty_vessel::registry::parse_toml(&text).map_err(|e| SchemaError::Parse {
            path: path.to_path_buf(),
            msg: e.to_string(),
        })?;

    if schema.version != required_version {
        return Err(SchemaError::VersionMismatch {
            path: path.to_path_buf(),
            got: schema.version,
            want: required_version,
        });
    }

    for entry in schema.records {
        if !rusty_vessel::node::is_record_name(&entry.name) {
            return Err(SchemaError::InvalidRecord {
                path: path.to_path_buf(),
                name: entry.name.clone(),
                msg: "record name must match [a-zA-Z_][a-zA-Z0-9_.]*".to_string(),
            });
        }
        let key = entry.name.to_ascii_lowercase();
        if let Some(first) = seen.get(&key) {
            return Err(SchemaError::DuplicateName {
                name: entry.name,
                first: first.clone(),
                second: path.to_path_buf(),
            });
        }
        // The registry tells `http.req` and `http_req` apart, but both
        // derive the same C symbol fragment, and the uppercase forms
        // (`RUSTY_VESSEL_ID_<MOD>_<REC>`) fold case as well. Catch the clash
        // here rather than as a redefinition error from the C compiler.
        let symbol = record_symbol(&entry.name);
        if let Some((other, first)) = symbols.get(&symbol.to_ascii_lowercase()) {
            return Err(SchemaError::SymbolCollision {
                name: entry.name,
                other: other.clone(),
                symbol,
                first: first.clone(),
                second: path.to_path_buf(),
            });
        }
        // Codegen prefixes every generated plumbing identifier (the log
        // argument, the handle, length locals, scratch vars) with `_`, so
        // it owns the leading-underscore namespace; a field starting with
        // `_` could collide with one of those.
        for fe in &entry.fields {
            if fe.name.starts_with('_') {
                return Err(SchemaError::InvalidRecord {
                    path: path.to_path_buf(),
                    name: entry.name.clone(),
                    msg: format!(
                        "field name {:?} must not begin with '_' (reserved for generated identifiers)",
                        fe.name
                    ),
                });
            }
        }
        // Surface field-type errors at load time so emission downstream
        // can trust the structures it sees.
        let fmt = build_format(&entry).map_err(|msg| SchemaError::InvalidRecord {
            path: path.to_path_buf(),
            name: entry.name.clone(),
            msg,
        })?;
        // Cross-check that the constructed format passes the runtime's
        // strict canonical-form parser; catches drift between the two
        // `build_format` mirrors before emission rather than at
        // registration time.
        let descriptors = match &fmt {
            Some(f) => {
                rusty_vessel::node::parse_format(f).map_err(|msg| SchemaError::InvalidRecord {
                    path: path.to_path_buf(),
                    name: entry.name.clone(),
                    msg: format!("constructed format rejected by runtime parser: {msg}"),
                })?
            }
            None => Vec::new(),
        };
        // A variant's display text is a query token alongside its
        // identifier, so a case-insensitive collision would widen queries
        // and collapse two discriminants into one rendered string.
        // Registration rejects it too; catching it here fails the build that
        // produced the schema rather than the deployment that loads it.
        for fe in &entry.fields {
            if fe.variants.is_empty() {
                continue;
            }
            let names: Vec<String> = fe.variants.iter().map(|v| v.name().to_string()).collect();
            let texts: Vec<Option<String>> = fe
                .variants
                .iter()
                .map(|v| v.text().map(str::to_string))
                .collect();
            rusty_vessel::node::check_variant_texts(&names, &texts).map_err(|text| {
                SchemaError::InvalidRecord {
                    path: path.to_path_buf(),
                    name: entry.name.clone(),
                    msg: format!(
                        "field {:?}: enum variant text {text:?} collides with another \
                         variant's text, or case-insensitively with a variant identifier",
                        fe.name
                    ),
                }
            })?;
        }
        // Validate each field's default display specifier against its
        // resolved type, so emission can trust it.
        for fe in &entry.fields {
            let Some(disp) = &fe.display else { continue };
            let name_lower = fe.name.to_ascii_lowercase();
            if let Some(fd) = descriptors
                .iter()
                .find(|d| d.name.to_ascii_lowercase() == name_lower)
            {
                rusty_vessel::node::parse_specifier(disp, &fd.field_type).map_err(|msg| {
                    SchemaError::InvalidRecord {
                        path: path.to_path_buf(),
                        name: entry.name.clone(),
                        msg: format!("field {:?} display specifier rejected: {msg}", fe.name),
                    }
                })?;
            }
        }
        // Enum variants double as legacy display text and are not
        // constrained to C identifiers, but codegen turns each into a
        // selector constant
        // `RUSTY_VESSEL_ENUM_<MOD>_<REC>_<FIELD>_<VARIANT>` plus a
        // `<FIELD>__MAX` count sentinel. The `_` separators are ambiguous
        // with `_` inside field and variant names, and the variant sanitizer
        // is many-to-one, so distinct (field, variant) pairs can mint the
        // same C identifier. Check every selector and sentinel for
        // uniqueness across the whole record, so a clash surfaces here
        // rather than as a "redeclaration of enumerator" C compile error.
        let mut selectors: HashMap<String, String> = HashMap::new();
        for fe in &entry.fields {
            if fe.ty != "enum" {
                continue;
            }
            let field_upper = fe.name.to_ascii_uppercase();
            claim_selector(
                &mut selectors,
                format!("{field_upper}__MAX"),
                format!("the __MAX sentinel of field {:?}", fe.name),
                path,
                &entry.name,
            )?;
            for v in &fe.variants {
                let vname = v.name();
                claim_selector(
                    &mut selectors,
                    format!("{field_upper}_{}", vname.to_ascii_uppercase()),
                    format!("variant {vname:?} of field {:?}", fe.name),
                    path,
                    &entry.name,
                )?;
            }
        }
        // Validate the record-level display format. The legacy emitter
        // renders directly from these segments and has no runtime to
        // reject a bad format at registration, so catch it here.
        if let Some(disp) = &entry.display {
            rusty_vessel::node::parse_display_format(disp, &descriptors).map_err(|msg| {
                SchemaError::InvalidRecord {
                    path: path.to_path_buf(),
                    name: entry.name.clone(),
                    msg: format!("display format rejected: {msg}"),
                }
            })?;
        }
        seen.insert(key, path.to_path_buf());
        symbols.insert(
            symbol.to_ascii_lowercase(),
            (entry.name.clone(), path.to_path_buf()),
        );
        records.push(entry);
    }
    Ok(())
}

/// The C symbol fragment a record name contributes to every generated
/// identifier (`RUSTY_VESSEL_log_<module>_<symbol>`,
/// `RUSTY_VESSEL_ID_<MODULE>_<SYMBOL>`, the X-macro table's token argument,
/// the legacy tag enumerator).
///
/// A record name is an identifier that may contain dots
/// (`rusty_vessel::node::is_record_name`); each dot becomes an underscore, so
/// `http.req` logs through `RUSTY_VESSEL_log_<module>_http_req`. The mapping
/// is many-to-one, which is why `load` rejects two records whose fragments
/// coincide. The registered name, and the string form the X-macro table
/// carries, stay dotted.
pub fn record_symbol(name: &str) -> String {
    name.replace('.', "_")
}

/// Record one enum selector or `__MAX` suffix in `selectors`, keyed by the
/// C-identifier tail it produces and valued by a human description of its
/// origin. Returns `InvalidRecord` if some earlier selector already
/// claimed the same tail, naming both sources.
fn claim_selector(
    selectors: &mut HashMap<String, String>,
    suffix: String,
    source: String,
    path: &Path,
    name: &str,
) -> Result<(), SchemaError> {
    if let Some(first) = selectors.insert(suffix.clone(), source.clone()) {
        return Err(SchemaError::InvalidRecord {
            path: path.to_path_buf(),
            name: name.to_string(),
            msg: format!(
                "enum selector collision: {source} and {first} both map to \
                 the C identifier tail {suffix:?}",
            ),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_tmp(name: &str, body: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rusty-vessel-codegen-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn load_single_record() {
        let p = write_tmp(
            "one.toml",
            r#"
            version = 1
            [[records]]
            name = "temperature"
            fields = [
                { name = "value", type = "f32" },
                { name = "unit",  type = "u8"  },
            ]
            "#,
        );
        let recs = flatten(load(&[p], 1).unwrap());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].name, "temperature");
        assert_eq!(recs[0].fields.len(), 2);
        assert_eq!(
            build_format(&recs[0]).unwrap().as_deref(),
            Some("%f32:value %u8:unit"),
        );
    }

    #[test]
    fn load_groups_records_by_source_file() {
        let a = write_tmp(
            "group-a.toml",
            r#"version = 1
            [[records]]
            name = "alpha"
            [[records]]
            name = "beta"
            "#,
        );
        let b = write_tmp(
            "group-b.toml",
            r#"version = 1
            [[records]]
            name = "gamma"
            "#,
        );
        let sources = load(&[a.clone(), b.clone()], 1).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].path, a);
        assert_eq!(sources[1].path, b);
        let names: Vec<Vec<&str>> = sources
            .iter()
            .map(|s| s.records.iter().map(|r| r.name.as_str()).collect())
            .collect();
        assert_eq!(names, [vec!["alpha", "beta"], vec!["gamma"]]);
        // Flattening preserves CLI order across the groups.
        let flat: Vec<String> = flatten(sources).into_iter().map(|r| r.name).collect();
        assert_eq!(flat, ["alpha", "beta", "gamma"]);
    }

    #[test]
    fn version_mismatch_rejected() {
        let p = write_tmp("v2.toml", "version = 2\n");
        let err = load(&[p], 1).unwrap_err();
        assert!(matches!(err, SchemaError::VersionMismatch { .. }));
    }

    #[test]
    fn duplicate_across_files_rejected() {
        let a = write_tmp(
            "a.toml",
            r#"version = 1
            [[records]]
            name = "Temperature"
            "#,
        );
        let b = write_tmp(
            "b.toml",
            r#"version = 1
            [[records]]
            name = "temperature"
            "#,
        );
        let err = load(&[a, b], 1).unwrap_err();
        match err {
            SchemaError::DuplicateName { name, .. } => assert_eq!(name, "temperature"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn invalid_record_name_rejected() {
        let p = write_tmp(
            "badname.toml",
            r#"version = 1
            [[records]]
            name = "has-dash"
            "#,
        );
        let err = load(&[p], 1).unwrap_err();
        match err {
            SchemaError::InvalidRecord { name, msg, .. } => {
                assert_eq!(name, "has-dash");
                assert!(msg.contains("[a-zA-Z_]"), "got {msg:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn dotted_record_name_accepted() {
        let p = write_tmp(
            "dotted.toml",
            r#"version = 1
            [[records]]
            name = "http.req.header"
            fields = [{ name = "line", type = "t" }]
            "#,
        );
        let recs = flatten(load(&[p], 1).unwrap());
        assert_eq!(recs[0].name, "http.req.header");
        assert_eq!(record_symbol(&recs[0].name), "http_req_header");
    }

    #[test]
    fn leading_dot_record_name_rejected() {
        for bad in [".req", "."] {
            let p = write_tmp(
                "baddot.toml",
                &format!(
                    r#"version = 1
                    [[records]]
                    name = "{bad}"
                    "#
                ),
            );
            let err = load(&[p], 1).unwrap_err();
            assert!(
                matches!(err, SchemaError::InvalidRecord { ref name, .. } if name == bad),
                "{bad:?}: got {err:?}"
            );
        }
    }

    #[test]
    fn colliding_symbol_fragments_rejected() {
        // Distinct registry names, same C symbol once dots become
        // underscores and case folds in the uppercase identifiers.
        let a = write_tmp(
            "symb_a.toml",
            r#"version = 1
            [[records]]
            name = "http.req"
            "#,
        );
        let b = write_tmp(
            "symb_b.toml",
            r#"version = 1
            [[records]]
            name = "HTTP_REQ"
            "#,
        );
        let err = load(&[a, b], 1).unwrap_err();
        match err {
            SchemaError::SymbolCollision {
                name,
                other,
                symbol,
                ..
            } => {
                assert_eq!(name, "HTTP_REQ");
                assert_eq!(other, "http.req");
                assert_eq!(symbol, "HTTP_REQ");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn unknown_field_type_rejected() {
        let p = write_tmp(
            "bad.toml",
            r#"version = 1
            [[records]]
            name = "r"
            fields = [{ name = "x", type = "bogus" }]
            "#,
        );
        let err = load(&[p], 1).unwrap_err();
        assert!(matches!(err, SchemaError::InvalidRecord { .. }));
    }

    #[test]
    fn underscore_prefixed_field_name_rejected() {
        // Codegen owns the leading-underscore namespace for its generated
        // plumbing identifiers, so a field may not start with `_`.
        for fname in ["_logarg", "_log", "_p", "_total", "_status_len"] {
            let p = write_tmp(
                &format!("reserved-{fname}.toml"),
                &format!(
                    "version = 1\n\
                     [[records]]\n\
                     name = \"r\"\n\
                     fields = [{{ name = \"{fname}\", type = \"u8\" }}]\n"
                ),
            );
            match load(&[p], 1).unwrap_err() {
                SchemaError::InvalidRecord { msg, .. } => {
                    assert!(msg.contains("must not begin with '_'"), "got {msg:?}");
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
    }

    #[test]
    fn two_prefix_fields_rejected() {
        let p = write_tmp(
            "two-prefix.toml",
            r#"
            version = 1
            [[records]]
            name = "header"
            fields = [
                { name = "a", type = "str", prefix = true },
                { name = "b", type = "str", prefix = true },
            ]
            "#,
        );
        match load(&[p], 1).unwrap_err() {
            SchemaError::InvalidRecord { msg, .. } => {
                assert!(msg.contains("at most one prefix field"), "got {msg:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn duplicate_variant_text_rejected_at_load() {
        let p = write_tmp(
            "dup-text.toml",
            r#"
            version = 1
            [[records]]
            name = "err"
            fields = [
                { name = "kind", type = "enum", variants = [
                    { name = "EOF",   text = "gone" },
                    { name = "Reset", text = "gone" },
                ] },
            ]
            "#,
        );
        match load(&[p], 1).unwrap_err() {
            SchemaError::InvalidRecord { msg, .. } => {
                assert!(msg.contains("collides with another"), "got {msg:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn variant_texts_differing_only_in_case_load() {
        // Letter case carries the distinction: `U` keeps the decompressed
        // output, `u` discards it. The identifiers carry the meaning, so the
        // generated selectors stay distinct without relying on that case.
        let p = write_tmp(
            "case-text.toml",
            r#"
            version = 1
            [[records]]
            name = "Gzip"
            fields = [
                { name = "operation", type = "enum", variants = [
                    { name = "gzip",        text = "G" },
                    { name = "gunzip",      text = "U" },
                    { name = "test_gunzip", text = "u" },
                ] },
            ]
            "#,
        );
        let records = flatten(load(&[p], 1).unwrap());
        assert_eq!(records.len(), 1);
        let texts: Vec<_> = records[0].fields[0]
            .variants
            .iter()
            .map(|v| v.text())
            .collect();
        assert_eq!(texts, vec![Some("G"), Some("U"), Some("u")]);
    }

    #[test]
    fn variant_text_matching_other_identifier_rejected_at_load() {
        let p = write_tmp(
            "cross-text.toml",
            r#"
            version = 1
            [[records]]
            name = "route"
            fields = [
                { name = "dir", type = "enum", variants = [
                    { name = "Inbound", text = "outbound" },
                    { name = "Outbound" },
                ] },
            ]
            "#,
        );
        match load(&[p], 1).unwrap_err() {
            SchemaError::InvalidRecord { msg, .. } => {
                assert!(msg.contains("collides with another"), "got {msg:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn prefix_field_of_unsupported_type_rejected() {
        let p = write_tmp(
            "bad-prefix.toml",
            r#"
            version = 1
            [[records]]
            name = "sensor"
            fields = [
                { name = "code", type = "u32", prefix = true },
            ]
            "#,
        );
        match load(&[p], 1).unwrap_err() {
            SchemaError::InvalidRecord { msg, .. } => {
                assert!(
                    msg.contains("only \"str\" and \"enum\" may be a prefix"),
                    "got {msg:?}"
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn ordinary_field_names_once_reserved_now_allowed() {
        // `log`, `total`, `id` are ordinary names again now that
        // collisions are avoided by prefixing generated identifiers.
        let p = write_tmp(
            "formerly-reserved.toml",
            "version = 1\n\
             [[records]]\n\
             name = \"r\"\n\
             fields = [{ name = \"log\", type = \"u8\" }, { name = \"total\", type = \"u8\" }]\n",
        );
        assert!(load(&[p], 1).is_ok());
    }

    #[test]
    fn whitespace_in_field_name_caught_by_parse_format_cross_check() {
        // build_format would emit "%u8:with space" verbatim from a
        // whitespace-bearing field name; the runtime's strict parser
        // rejects this, and codegen surfaces it at load time.
        let p = write_tmp(
            "ws.toml",
            r#"version = 1
            [[records]]
            name = "r"
            fields = [{ name = "with space", type = "u8" }]
            "#,
        );
        let err = load(&[p], 1).unwrap_err();
        match err {
            SchemaError::InvalidRecord { name, msg, .. } => {
                assert_eq!(name, "r");
                assert!(msg.contains("rejected by runtime parser"), "got {msg:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn enum_variants_colliding_by_case_rejected() {
        // Two identifiers differing only in case collide as query tokens,
        // which the format parser now rejects before codegen's C-selector
        // check gets to see them as a duplicate enumerator tail.
        let p = write_tmp(
            "enumcollide.toml",
            r#"version = 1
            [[records]]
            name = "r"
            fields = [
                { name = "k", type = "enum", variants = ["BackEnd", "backend"] },
            ]
            "#,
        );
        let err = load(&[p], 1).unwrap_err();
        match err {
            SchemaError::InvalidRecord { name, msg, .. } => {
                assert_eq!(name, "r");
                assert!(msg.contains("duplicate enum variant"), "got {msg:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn enum_selector_collision_across_fields_rejected() {
        // The selector check earns its keep on collisions the format parser
        // cannot see: `_` in a field name is ambiguous with `_` in a variant
        // name, so two distinct (field, variant) pairs mint one C tail.
        let p = write_tmp(
            "enumcollide-fields.toml",
            r#"version = 1
            [[records]]
            name = "r"
            fields = [
                { name = "a_b", type = "enum", variants = ["C"] },
                { name = "a",   type = "enum", variants = ["B_C"] },
            ]
            "#,
        );
        let err = load(&[p], 1).unwrap_err();
        match err {
            SchemaError::InvalidRecord { name, msg, .. } => {
                assert_eq!(name, "r");
                assert!(msg.contains("selector collision"), "got {msg:?}");
                assert!(msg.contains("A_B_C"), "got {msg:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn enum_non_identifier_variant_rejected() {
        // A bare non-identifier variant string is rejected with a pointer to
        // the { name, text } form; build_format enforces this.
        let p = write_tmp(
            "enumbadname.toml",
            r#"version = 1
            [[records]]
            name = "r"
            fields = [
                { name = "k", type = "enum", variants = ["back-end"] },
            ]
            "#,
        );
        let err = load(&[p], 1).unwrap_err();
        match err {
            SchemaError::InvalidRecord { msg, .. } => {
                assert!(msg.contains("must be a valid identifier"), "got {msg:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn enum_cross_field_selector_collision_rejected() {
        // field "kind" + variant "sub_x" and field "kind_sub" + variant
        // "x" both yield the tail KIND_SUB_X; the `_` separator can't tell
        // them apart. Caught here rather than as a C "redeclaration of
        // enumerator" error.
        let p = write_tmp(
            "enumxfield.toml",
            r#"version = 1
            [[records]]
            name = "r"
            fields = [
                { name = "kind",     type = "enum", variants = ["sub_x"] },
                { name = "kind_sub", type = "enum", variants = ["x"] },
            ]
            "#,
        );
        let err = load(&[p], 1).unwrap_err();
        match err {
            SchemaError::InvalidRecord { msg, .. } => {
                assert!(msg.contains("selector collision"), "got {msg:?}");
                assert!(msg.contains("KIND_SUB_X"), "got {msg:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn enum_variant_colliding_with_max_sentinel_rejected() {
        let p = write_tmp(
            "enummax.toml",
            r#"version = 1
            [[records]]
            name = "r"
            fields = [
                { name = "k", type = "enum", variants = ["ok", "_max"] },
            ]
            "#,
        );
        let err = load(&[p], 1).unwrap_err();
        match err {
            SchemaError::InvalidRecord { msg, .. } => {
                assert!(msg.contains("__MAX"), "got {msg:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn enum_format_built() {
        let p = write_tmp(
            "enum.toml",
            r#"version = 1
            [[records]]
            name = "Start"
            fields = [
                { name = "kind", type = "enum", variants = ["client","backend"] },
            ]
            "#,
        );
        let recs = flatten(load(&[p], 1).unwrap());
        assert_eq!(
            build_format(&recs[0]).unwrap().as_deref(),
            Some("%enum(client,backend):kind"),
        );
    }
}
