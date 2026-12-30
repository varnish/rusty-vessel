// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! C codegen for Rusty Vessel record-type registration.
//!
//! Reads one or more TOML schema files describing record types and
//! emits a `<basename>.c`/`<basename>.h` pair: globals carrying the
//! assigned record-type IDs and a single `RUSTY_VESSEL_register_<module>`
//! function that wires them up via the `RUSTY_VESSEL_*` FFI surface. The
//! basename defaults to `rusty-vessel-<module>` and controls only the
//! on-disk file names and the include guard; the emitted symbols carry
//! the module name, as in `RUSTY_VESSEL_log_<module>_<record>` and
//! `RUSTY_VESSEL_ID_<MODULE>_<RECORD>`.
//!
//! Alongside the pair it writes X-macro record tables for incorporating
//! code to expand: `<basename>-tbl.h` spanning the whole module, and one
//! `<basename>-tbl-<stem>.h` per input file for consumers that need to
//! know which schema file defined a record.
//!
//! It also describes that schema rather than generating from it, on
//! stdout: `--dump-schema` for tooling, `--records` for a human reading
//! along while editing the TOML, and `--docs` for a documentation build.
//! These see the *merged, validated* schema across every input file,
//! which is what the generated code was built from - as opposed to a
//! consumer's view, which is what a running source actually published and
//! so includes anything registered at runtime.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Parser;
use rusty_vessel::registry::{RecordEntry, RstOptions, Schema, TextOptions};

mod emit;
mod hash;
mod schema;

#[derive(Parser, Debug)]
#[command(
    name = "rusty-vessel-codegen",
    about = "Generate C registration code from a Rusty Vessel TOML schema"
)]
struct Args {
    /// Module name. Part of every emitted symbol
    /// (`RUSTY_VESSEL_register_<module>`, `RUSTY_VESSEL_ID_<MODULE>_*`).
    /// Must be a valid C identifier. Not needed by the schema-describing
    /// modes, which emit no symbols.
    #[arg(
        short = 'm',
        long = "module",
        required_unless_present_any = ["dump_schema", "records", "docs"]
    )]
    module: Option<String>,

    /// Override the file basename (default: `rusty-vessel-<module>`). The
    /// generated `<basename>.c`/`<basename>.h`, the `#include` in the
    /// source file, and the include guard all track this name. Must
    /// start with an ASCII letter or underscore; later characters may
    /// also include `-`, but no trailing or consecutive `-`. The
    /// include guard uppercases the basename and maps `-` to `_`.
    /// Does not affect any emitted symbols.
    #[arg(short = 'b', long = "basename")]
    basename: Option<String>,

    /// Output directory for the generated files.
    #[arg(short = 'o', long = "out-dir", default_value = ".")]
    out_dir: PathBuf,

    /// Emit legacy printf-style shim functions (forwarding to the
    /// consumer's RUSTY_VESSEL_LEGACY_LOG macro)
    /// instead of the binary record-emit functions. The generated
    /// files compile without the Rusty Vessel runtime and are meant to be
    /// committed into the consumer's tree.
    #[arg(long = "legacy")]
    legacy: bool,

    /// (legacy mode) Header the generated files include in place of
    /// `<rusty-vessel/rusty-vessel.h>`. Must supply the `RUSTY_VESSEL_*` type
    /// shims and the `RUSTY_VESSEL_LEGACY_LOG` macro.
    #[arg(long = "legacy-include", default_value = "rusty-vessel-legacy.h")]
    legacy_include: String,

    /// (legacy mode) Prefix prepended to each record name to form the
    /// legacy tag enumerator passed to the log macro (e.g. `SLT_`
    /// yields `SLT_Debug`).
    #[arg(long = "legacy-tag-prefix", default_value = "")]
    legacy_tag_prefix: String,

    /// Header to `#include` in the generated `.h`, emitted before the
    /// `RUSTY_VESSEL_LOGARG` / `RUSTY_VESSEL_LOG_HANDLE` `#ifndef` defaults.
    /// Lets a consumer `#define` the emit functions' log-argument type and
    /// its conversion to a runtime `RUSTY_VESSEL_Log *`. Left unset, the emit
    /// functions take `RUSTY_VESSEL_Log *` directly (identity conversion).
    /// Not compatible with `--legacy`.
    #[arg(long = "log-include")]
    log_include: Option<String>,

    /// Print the merged schema in machine-readable form and exit,
    /// generating nothing. Bare `--dump-schema` emits JSON;
    /// `--dump-schema=toml` emits one canonical file for the whole input
    /// set, which re-imports to the same record hashes. Add `--unlisted`
    /// for a dump that regenerates the *whole* input: without it the
    /// unlisted types are absent, as they are from any enumeration.
    #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "json",
          require_equals = true, conflicts_with_all = GENERATE_ONLY)]
    dump_schema: Option<DumpFormat>,

    /// Print the merged schema as a record listing and exit, generating
    /// nothing. The same listing a consumer tool shows its users, so a doc
    /// string reads here, while the TOML is being edited, as it will there.
    #[arg(long, conflicts_with_all = GENERATE_ONLY)]
    records: bool,

    /// Print a reStructuredText reference for the merged schema and exit,
    /// generating nothing. A title-less fragment, for a Sphinx document to
    /// `.. include::` under a heading of its own.
    #[arg(long, conflicts_with_all = GENERATE_ONLY)]
    docs: bool,

    /// Include record types marked `unlisted` in the schema-describing
    /// output. Without this they are excluded, as they are from every
    /// other enumeration.
    #[arg(long)]
    unlisted: bool,

    /// One or more TOML schema files; all records across all files
    /// register under the single module.
    #[arg(required = true)]
    schemas: Vec<PathBuf>,
}

/// Arguments that only mean something when generating code. Naming them on
/// each describing mode makes clap reject the combination rather than
/// leaving a caller to wonder why `-o` had no effect.
const GENERATE_ONLY: [&str; 4] = ["module", "basename", "out_dir", "legacy"];

/// Encoding for `--dump-schema`. These become `json` and `toml`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
enum DumpFormat {
    /// JSON, for consumption by tooling.
    #[default]
    Json,
    /// TOML, the form the importer accepts.
    Toml,
}

/// Which rendering a schema-describing run asked for.
#[derive(Copy, Clone, Debug)]
enum SchemaMode {
    Dump(DumpFormat),
    Listing,
    Reference,
}

impl Args {
    /// The describing mode this run selected, if any. The three are
    /// mutually exclusive at the clap layer.
    fn schema_mode(&self) -> Option<SchemaMode> {
        match (self.dump_schema, self.records, self.docs) {
            (Some(format), _, _) => Some(SchemaMode::Dump(format)),
            (_, true, _) => Some(SchemaMode::Listing),
            (_, _, true) => Some(SchemaMode::Reference),
            _ => None,
        }
    }
}

/// Render the merged schema for a describing mode.
///
/// The runtime dump also drops phantom metas and the registry's own record
/// type; neither can arise from a TOML file, so `unlisted` is the only filter
/// that applies here. It stays a filter on the input rather than an option on
/// the renderers, which render whatever they are handed.
fn render_schema(
    mode: SchemaMode,
    mut records: Vec<RecordEntry>,
    version: u32,
    unlisted: bool,
) -> Result<String> {
    if !unlisted {
        records.retain(|r| !r.unlisted);
    }
    let schema = Schema { version, records };
    let text = match mode {
        SchemaMode::Dump(DumpFormat::Json) => rusty_vessel::registry::to_json(&schema)
            .map_err(|e| anyhow::anyhow!("render schema dump: {e}"))?,
        SchemaMode::Dump(DumpFormat::Toml) => rusty_vessel::registry::to_toml(&schema)
            .map_err(|e| anyhow::anyhow!("render schema dump: {e}"))?,
        SchemaMode::Listing => rusty_vessel::registry::to_text(&schema, &TextOptions::default()),
        SchemaMode::Reference => rusty_vessel::registry::to_rst(&schema, &RstOptions::default()),
    };
    Ok(text)
}

fn main() -> Result<()> {
    let args = Args::parse();

    for path in &args.schemas {
        if !path.is_file() {
            bail!("schema file not found: {}", path.display());
        }
    }

    let format_version = rusty_vessel::FORMAT_VERSION;
    // Loading validates: version, duplicate names, every format string. So a
    // describing mode reports on a schema that would have generated, not
    // merely on one that parsed.
    let sources = schema::load(&args.schemas, format_version).context("loading TOML schemas")?;

    // A describing mode stops here. It emits no symbols, so it needs no
    // module name, and it writes no files, so it needs no output directory.
    if let Some(mode) = args.schema_mode() {
        print!(
            "{}",
            render_schema(
                mode,
                schema::flatten(sources),
                format_version,
                args.unlisted
            )?
        );
        return Ok(());
    }
    if args.unlisted {
        bail!("--unlisted applies to --dump-schema, --records and --docs; none is set");
    }

    let module = args
        .module
        .as_deref()
        .expect("clap requires --module unless a describing mode is set");
    validate_module(module).with_context(|| format!("invalid --module {module:?}"))?;
    let default_basename = format!("rusty-vessel-{module}");
    let basename = args.basename.as_deref().unwrap_or(&default_basename);
    validate_basename(basename).with_context(|| format!("invalid --basename {:?}", basename))?;
    let legacy_include = args.legacy.then_some(args.legacy_include.as_str());
    check_header_clash(basename, legacy_include)?;

    // One record table per source file plus the union across all of them.
    // The per-source names are strictly longer than the union's, so only
    // the stems can collide, checked case-insensitively for the sake of
    // case-folding filesystems the generated files get committed to.
    let mut seen_stems: HashMap<String, PathBuf> = HashMap::new();
    let mut source_tables: Vec<(String, String)> = Vec::new();
    for src in &sources {
        let stem = table_stem(&src.path)?;
        if let Some(first) = seen_stems.insert(stem.to_ascii_lowercase(), src.path.clone()) {
            bail!(
                "schema files {} and {} would share the record table name {basename}-tbl-{stem}.h",
                first.display(),
                src.path.display()
            );
        }
        let file = src
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&stem);
        source_tables.push((
            format!("{basename}-tbl-{stem}.h"),
            emit::table(module, Some(file), &src.records),
        ));
    }
    let records = schema::flatten(sources);

    let prepared = emit::prepare(format_version, &records)
        .map_err(|e| anyhow::anyhow!("emit codegen: {e}"))?;
    if let Some(inc) = &args.log_include {
        validate_log_include(inc, args.legacy)?;
    }

    let (header_text, source_text) = if args.legacy {
        validate_tag_prefix(&args.legacy_tag_prefix)
            .with_context(|| format!("invalid --legacy-tag-prefix {:?}", args.legacy_tag_prefix))?;
        let opts = emit::LegacyOpts {
            include: &args.legacy_include,
            tag_prefix: &args.legacy_tag_prefix,
        };
        let source_text = emit::source_legacy(module, basename, &prepared, &opts)
            .map_err(|e| anyhow::anyhow!("legacy codegen: {e}"))?;
        let header_text = emit::header_legacy(module, basename, &prepared, &opts);
        (header_text, source_text)
    } else {
        let header_text = emit::header(
            module,
            basename,
            format_version,
            &prepared,
            args.log_include.as_deref(),
        );
        let source_text = emit::source(module, basename, &prepared);
        (header_text, source_text)
    };

    std::fs::create_dir_all(&args.out_dir)
        .with_context(|| format!("creating output directory {}", args.out_dir.display()))?;
    let h_path = args.out_dir.join(format!("{basename}.h"));
    let c_path = args.out_dir.join(format!("{basename}.c"));
    std::fs::write(&h_path, &header_text)
        .with_context(|| format!("writing {}", h_path.display()))?;
    std::fs::write(&c_path, &source_text)
        .with_context(|| format!("writing {}", c_path.display()))?;
    let union_path = args.out_dir.join(format!("{basename}-tbl.h"));
    std::fs::write(&union_path, emit::table(module, None, &records))
        .with_context(|| format!("writing {}", union_path.display()))?;
    for (name, text) in &source_tables {
        let path = args.out_dir.join(name);
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    }

    eprintln!(
        "rusty-vessel-codegen: wrote {} and {} plus {} record tables ({} records, FORMAT_VERSION={})",
        h_path.display(),
        c_path.display(),
        source_tables.len() + 1,
        records.len(),
        format_version,
    );

    Ok(())
}

/// The filename component a schema file contributes to its per-source
/// record table: the file stem, held to the basename rules so
/// `<basename>-tbl-<stem>.h` stays a well-formed generated header name.
fn table_stem(path: &std::path::Path) -> Result<String> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .with_context(|| format!("schema file {} has no UTF-8 stem", path.display()))?;
    validate_basename(stem)
        .with_context(|| format!("schema file stem {stem:?} cannot name a record table"))?;
    Ok(stem.to_string())
}

fn validate_c_identifier(name: &str, role: &str) -> Result<()> {
    if name.is_empty() {
        bail!("{role} must not be empty");
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_') {
        bail!("{role} must start with an ASCII letter or underscore");
    }
    for c in chars {
        if !(c.is_ascii_alphanumeric() || c == '_') {
            bail!("{role} contains invalid character {c:?}");
        }
    }
    Ok(())
}

fn validate_module(name: &str) -> Result<()> {
    validate_c_identifier(name, "module name")
}

fn validate_basename(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("basename must not be empty");
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_') {
        bail!("basename must start with an ASCII letter or underscore");
    }
    let mut prev_hyphen = false;
    for c in chars {
        if c == '-' {
            if prev_hyphen {
                bail!("basename must not contain consecutive '-'");
            }
            prev_hyphen = true;
        } else if c.is_ascii_alphanumeric() || c == '_' {
            prev_hyphen = false;
        } else {
            bail!("basename contains invalid character {c:?}");
        }
    }
    if name.ends_with('-') {
        bail!("basename must not end with '-'");
    }
    Ok(())
}

/// The include guards of the library's headers, `rusty-vessel.h` and
/// `rusty-vessel-net.h`.
const LIBRARY_GUARDS: [&str; 2] = ["RUSTY_VESSEL_H", "RUSTY_VESSEL_NET_H"];

/// Refuse a basename whose header would stand in for another one. Sharing
/// an include guard with a library header, as the default name does for a
/// module called `net`, makes the compiler skip whichever of the two comes
/// second. Sharing the name of the `--legacy-include` header, as it does
/// for a module called `legacy`, overwrites that header or includes itself.
fn check_header_clash(basename: &str, legacy_include: Option<&str>) -> Result<()> {
    let header = format!("{basename}.h");
    let guard = emit::include_guard(basename);
    if LIBRARY_GUARDS.contains(&guard.as_str()) {
        bail!(
            "{header} would share the include guard {guard} with a header of the library; \
             pass another --basename"
        );
    }
    if legacy_include == Some(header.as_str()) {
        bail!("{header} is also the --legacy-include header; pass another --basename");
    }
    Ok(())
}

/// `--log-include` names a header `#include`d verbatim into the
/// generated `.h`, so it must not embed a double quote, and it is
/// meaningless alongside `--legacy` (which has its own include and
/// first-parameter contract).
fn validate_log_include(inc: &str, legacy: bool) -> Result<()> {
    if legacy {
        bail!("--log-include is not compatible with --legacy");
    }
    if inc.contains('"') {
        bail!("--log-include must not contain a double quote");
    }
    Ok(())
}

/// The legacy tag prefix forms the enumerator `<prefix><record>` passed
/// to `RUSTY_VESSEL_LEGACY_LOG`. Record names are already C identifiers, so
/// an empty prefix or any C-identifier prefix keeps the concatenation a
/// valid identifier; anything else would emit broken C.
fn validate_tag_prefix(prefix: &str) -> Result<()> {
    if prefix.is_empty() {
        return Ok(());
    }
    validate_c_identifier(prefix, "legacy tag prefix")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        DumpFormat, LIBRARY_GUARDS, SchemaMode, check_header_clash, emit, render_schema, schema,
        validate_basename, validate_log_include, validate_module, validate_tag_prefix,
    };

    fn write_tmp(name: &str, body: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rusty-vessel-codegen-main-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    /// The generated pair for a set of schema files.
    fn generate(paths: &[PathBuf], version: u32) -> (String, String) {
        let records = schema::flatten(schema::load(paths, version).expect("schema loads"));
        let prepared = emit::prepare(version, &records).expect("codegen prepares");
        (
            emit::header("m", "rusty-vessel-m", version, &prepared, None),
            emit::source("m", "rusty-vessel-m", &prepared),
        )
    }

    #[test]
    fn toml_dump_regenerates_identical_code() {
        // A TOML dump is a canonicaliser: several validated input files
        // reduced to one schema. Generating from that dump has to produce the
        // same C, or the dump reshaped something the generator depends on.
        //
        // This is the leg the library's own round-trip test cannot reach.
        // `registry::dump`'s covers TOML -> registry -> TOML, which never
        // touches codegen; the hashes in these symbol names are what a
        // consumer's committed headers link against, so a dump that perturbed
        // one would break a build rather than a rendering.
        let a = write_tmp(
            "merge-a.toml",
            r#"
            version = 6
            [[records]]
            name = "temperature"
            doc = "A reading"
            fields = [
                { name = "value", type = "f32", doc = "Celsius", display = ".2" },
                { name = "unit",  type = "u8" },
            ]

            [[records]]
            name = "hidden"
            unlisted = true
            fields = [{ name = "detail", type = "str" }]
            "#,
        );
        let b = write_tmp(
            "merge-b.toml",
            r#"
            version = 6
            [[records]]
            name = "start"
            once = true
            display = "{kind} for {host}"
            fields = [
                { name = "host", type = "str", prefix = true },
                { name = "code", type = "u16", optional = true },
                { name = "kind", type = "enum", variants = [
                    { name = "Client", text = "client-side", doc = "From a client" },
                    "Backend",
                ] },
            ]
            "#,
        );
        let version = rusty_vessel::FORMAT_VERSION;
        let inputs = vec![a, b];

        // `--unlisted`, because a dump meant to regenerate the whole input has
        // to carry the types an enumeration would leave out.
        let records = schema::flatten(schema::load(&inputs, version).expect("schema loads"));
        let dumped = render_schema(SchemaMode::Dump(DumpFormat::Toml), records, version, true)
            .expect("dump renders");
        let round = write_tmp("merge-round.toml", &dumped);

        assert_eq!(
            generate(&inputs, version),
            generate(&[round], version),
            "regenerating from a TOML dump changed the emitted code"
        );
    }

    #[test]
    fn dump_excludes_unlisted_by_default() {
        let p = write_tmp(
            "unlisted.toml",
            r#"
            version = 6
            [[records]]
            name = "shown"
            fields = [{ name = "a", type = "u8" }]

            [[records]]
            name = "hidden"
            unlisted = true
            fields = [{ name = "a", type = "u8" }]
            "#,
        );
        let version = rusty_vessel::FORMAT_VERSION;
        // Loaded twice because `RecordEntry` is not `Clone` and
        // `render_schema` consumes the records it filters.
        let load = || {
            schema::flatten(schema::load(std::slice::from_ref(&p), version).expect("schema loads"))
        };

        let default = render_schema(SchemaMode::Dump(DumpFormat::Json), load(), version, false)
            .expect("dump renders");
        assert!(default.contains("shown"));
        assert!(
            !default.contains("hidden"),
            "unlisted record in a default dump: {default}"
        );

        let all = render_schema(SchemaMode::Dump(DumpFormat::Json), load(), version, true)
            .expect("dump renders");
        assert!(all.contains("hidden"));
    }

    #[test]
    fn valid_identifiers_pass() {
        for s in ["my_module", "varnishd", "_mod", "M9", "a"] {
            assert!(validate_module(s).is_ok(), "{s} should be valid");
        }
    }

    #[test]
    fn empty_rejected() {
        assert!(validate_module("").is_err());
    }

    #[test]
    fn invalid_chars_rejected() {
        for s in ["rusty-vessel-varnishd", "1mod", "mod ule", "mod$", "mod.x"] {
            assert!(validate_module(s).is_err(), "{s} should be rejected");
        }
    }

    #[test]
    fn basename_accepts_c_identifier_rules() {
        for s in ["log_types", "varnishd", "_b", "B9", "rs"] {
            assert!(validate_basename(s).is_ok(), "{s} should be valid");
        }
    }

    #[test]
    fn basename_accepts_interior_hyphens() {
        for s in [
            "rusty-vessel-varnishd",
            "rusty-vessel-cgtest",
            "a-b-c",
            "_x-y",
        ] {
            assert!(validate_basename(s).is_ok(), "{s} should be valid");
        }
    }

    #[test]
    fn basename_rejects_non_identifier() {
        for s in ["", "1foo", "foo.h", "foo/bar"] {
            assert!(validate_basename(s).is_err(), "{s} should be rejected");
        }
    }

    #[test]
    fn basename_rejects_bad_hyphen_placement() {
        for s in ["-foo", "foo-", "foo--bar", "-"] {
            assert!(validate_basename(s).is_err(), "{s} should be rejected");
        }
    }

    #[test]
    fn basename_sharing_a_library_guard_rejected() {
        for s in ["rusty-vessel", "rusty-vessel-net", "Rusty_Vessel_Net"] {
            assert!(check_header_clash(s, None).is_err(), "{s} should clash");
        }
        for s in ["net", "rusty-vessel-network", "rusty-vessel-varnishd"] {
            assert!(check_header_clash(s, None).is_ok(), "{s} should be free");
        }
    }

    #[test]
    fn library_guards_are_those_of_the_headers() {
        let config = include_str!("../../api/cbindgen.toml");
        let net = include_str!("../../api/include/rusty-vessel-net.h");
        assert!(config.contains(&format!("include_guard = \"{}\"\n", LIBRARY_GUARDS[0])));
        assert!(net.contains(&format!("#ifndef {}\n", LIBRARY_GUARDS[1])));
    }

    #[test]
    fn basename_naming_the_legacy_include_rejected() {
        let s = "rusty-vessel-legacy";
        assert!(check_header_clash(s, Some("rusty-vessel-legacy.h")).is_err());
        assert!(check_header_clash(s, Some("cache/cache_log.h")).is_ok());
        assert!(check_header_clash(s, None).is_ok());
    }

    #[test]
    fn tag_prefix_accepts_empty_and_c_identifier_prefixes() {
        // Empty is the default; a C-identifier prefix keeps
        // `<prefix><record>` a valid identifier.
        for s in ["", "SLT_", "TAG_", "_p", "x9"] {
            assert!(validate_tag_prefix(s).is_ok(), "{s:?} should be valid");
        }
    }

    #[test]
    fn tag_prefix_rejects_non_identifier() {
        for s in ["9x", "SLT-", "S T", "s$", "a.b"] {
            assert!(validate_tag_prefix(s).is_err(), "{s:?} should be rejected");
        }
    }

    #[test]
    fn table_stem_accepts_basename_shaped_stems() {
        for s in ["varnishd.toml", "varnishd-rs.toml", "cgtest.toml"] {
            let stem = super::table_stem(&PathBuf::from(s)).unwrap();
            assert_eq!(format!("{stem}.toml"), s);
        }
    }

    #[test]
    fn table_stem_rejects_non_basename_stems() {
        // "a.b.toml" keeps ".b" in its stem; the rest break the leading
        // or interior character rules.
        for s in ["a.b.toml", "9lead.toml", "sp ace.toml", "trail-.toml"] {
            assert!(
                super::table_stem(&PathBuf::from(s)).is_err(),
                "{s} should be rejected"
            );
        }
    }

    #[test]
    fn log_include_rejects_legacy_combo() {
        assert!(validate_log_include("cache/foo.h", true).is_err());
    }

    #[test]
    fn log_include_rejects_embedded_quote() {
        assert!(validate_log_include("fo\"o.h", false).is_err());
    }

    #[test]
    fn log_include_accepts_plain_header() {
        assert!(validate_log_include("cache/cache_log_handle.h", false).is_ok());
    }
}
