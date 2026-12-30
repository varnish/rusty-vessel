// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

mod docs;
mod dump;
mod spec;

pub use docs::{RstOptions, TextOptions, to_rst, to_text};
pub use dump::{DumpError, DumpOptions, dump_schema, to_json, to_toml};
pub use spec::{
    DirReport, FieldEntry, LoadFailure, LoadedRecord, RecordEntry, Schema, SpecError, VariantEntry,
    build_format, parse_toml,
};

use std::collections::HashMap;
use std::sync::Mutex;

use thiserror::Error;

use crate::channel::{Channel, ChannelCore};
use crate::format::{RECORD_REGISTRY_ID, RecordId};
use crate::node::local::{LocalStoreHandle, NodeError};
use crate::node::record::{
    default_display_segments, field_position, is_record_name, parse_display_format,
};
use crate::node::{Chain, FieldDescriptor, FieldType, RecordMeta};
use crate::protocol::RecordSchema;

/// Errors that can occur when registering a record type.
#[derive(Error, Debug)]
pub enum RegistrationError {
    #[error("record name is not valid: {0:?} (must match [a-zA-Z_][a-zA-Z0-9_.]*)")]
    InvalidName(String),
    #[error("record {0:?} is already registered with a different binary contract")]
    SpecMismatch(String),
    #[error("record type IDs exhausted")]
    IdsExhausted,
    #[error("node allocation failed")]
    Node(#[from] NodeError),
    #[error("invalid format string: {0}")]
    InvalidFormat(String),
    #[error("invalid display format: {0}")]
    InvalidDisplayFormat(String),
    #[error("invalid field display specifier: {0}")]
    InvalidDefaultFormat(String),
    #[error("prefix field {0:?} is not a field of this record")]
    UnknownPrefixField(String),
    #[error("prefix field {0:?} is not a string or enum field (only %s and %enum may be a prefix)")]
    InvalidPrefixField(String),
    #[error(
        "field {0:?}: enum variant text {1:?} collides with another variant's text, or \
         case-insensitively with a variant identifier"
    )]
    DuplicateVariantText(String, String),
    #[error("serialization failed: {0}")]
    Serialization(String),
}

/// Outcome of a successful `register()` call.
///
/// Registration is idempotent: re-registering an already-known name with
/// an equivalent contract (format string, once flag, prefix field)
/// succeeds and returns the existing meta wrapped in `AlreadyExists`.
#[derive(Copy, Clone, Debug)]
pub enum Registered<'a> {
    /// Spec was new; the registry assigned an ID and wrote a schema
    /// entry to the registry channel.
    Created(&'a RecordMeta),
    /// Spec matched an already-registered record; no new ID was
    /// assigned and the registry channel was not touched.
    AlreadyExists(&'a RecordMeta),
}

impl<'a> Registered<'a> {
    /// The meta, regardless of which variant.
    pub fn meta(&self) -> &'a RecordMeta {
        match *self {
            Registered::Created(m) | Registered::AlreadyExists(m) => m,
        }
    }
}

impl<'a> std::ops::Deref for Registered<'a> {
    type Target = RecordMeta;
    fn deref(&self) -> &RecordMeta {
        self.meta()
    }
}

/// Specification for a record type to register.
pub struct RecordSpec<'a> {
    name: &'a str,
    format: Option<&'a str>,
    display: Option<&'a str>,
    doc: Option<&'a str>,
    field_docs: Vec<(&'a str, &'a str)>,
    field_displays: Vec<(&'a str, &'a str)>,
    field_variant_texts: Vec<(&'a str, &'a str, &'a str)>,
    field_variant_docs: Vec<(&'a str, &'a str, &'a str)>,
    field_prefix: Option<&'a str>,
    once: bool,
    unlisted: bool,
    internal: bool,
}

impl<'a> RecordSpec<'a> {
    pub fn new(name: &'a str) -> Self {
        RecordSpec {
            name,
            format: None,
            display: None,
            doc: None,
            field_docs: Vec::new(),
            field_displays: Vec::new(),
            field_variant_texts: Vec::new(),
            field_variant_docs: Vec::new(),
            field_prefix: None,
            once: false,
            unlisted: false,
            internal: false,
        }
    }

    /// Set the binary field format (e.g., `"%f32:temp %u8:flags %s:msg"`).
    pub fn format(mut self, f: &'a str) -> Self {
        self.format = Some(f);
        self
    }

    /// Set the display format string (e.g., `"{temp:.2}C flags={flags:x}"`).
    /// A `{? ... ?}` group renders only while the optional fields it
    /// references are present, so the text inside goes away with them:
    /// `"{host}{? via {proxy}?}"`. `{?name: ... ?}` and `{!name: ... !}`
    /// condition on one named field being present or absent.
    pub fn display(mut self, d: &'a str) -> Self {
        self.display = Some(d);
        self
    }

    /// Set the documentation string for this record type.
    pub fn doc(mut self, d: &'a str) -> Self {
        self.doc = Some(d);
        self
    }

    /// Set the documentation string for a named field (case-insensitive match).
    pub fn field_doc(mut self, field: &'a str, doc: &'a str) -> Self {
        self.field_docs.push((field, doc));
        self
    }

    /// Set the default render specifier for a named field (the `spec`
    /// body of a `{field:spec}` display reference, e.g. `".2"` or `"x"`).
    /// Applied wherever the display defers to the field. Case-insensitive
    /// match.
    pub fn field_display(mut self, field: &'a str, spec: &'a str) -> Self {
        self.field_displays.push((field, spec));
        self
    }

    /// Set the cosmetic display text for one variant of a named enum field
    /// (both case-insensitive). The variant's identifier stays the contract
    /// in the format string; this only overrides the rendered text and the
    /// extra token queries may match it by. Unknown field/variant names are
    /// ignored at registration, matching `field_doc`/`field_display`.
    ///
    /// A text that collides case-insensitively with another variant's text,
    /// or with any variant's identifier, is a registration error - it would
    /// make one token name two variants and render both alike. A text equal
    /// to its own variant's identifier is a no-op, not a collision.
    pub fn field_variant_text(mut self, field: &'a str, variant: &'a str, text: &'a str) -> Self {
        self.field_variant_texts.push((field, variant, text));
        self
    }

    /// Set the documentation string for one variant of a named enum field
    /// (both case-insensitive). Unknown field/variant names are ignored at
    /// registration, matching `field_variant_text`.
    ///
    /// Travels to consumers on the wire with the schema, and codegen emits
    /// it as a comment above the variant's C selector constant. Content is
    /// unconstrained; each output format escapes it as that format
    /// requires.
    pub fn field_variant_doc(mut self, field: &'a str, variant: &'a str, doc: &'a str) -> Self {
        self.field_variant_docs.push((field, variant, doc));
        self
    }

    /// Declare a named `%s` or `%enum` field as this record's prefix
    /// (case-insensitive match): the field a query `:prefix` matches
    /// against, rendered with a trailing `:` by the default display. On an
    /// `%enum` the query token names a variant by identifier or display
    /// text, and one naming neither is a query-compile error.
    ///
    /// A record has at most one, so a second call replaces the first.
    /// Unlike `field_doc`/`field_display`, an unknown field name or one of
    /// an ineligible type is a registration error rather than silently
    /// ignored - a query written against a prefix that never took effect
    /// fails in a way the query author cannot diagnose.
    pub fn field_prefix(mut self, field: &'a str) -> Self {
        self.field_prefix = Some(field);
        self
    }

    /// Declare this record type as emitted at most once per transaction.
    ///
    /// The query engine uses this contract to short-circuit match
    /// evaluation: once a `once`-flagged record has been observed and its
    /// leaf comparison decided, the leaf state becomes permanent (True if
    /// satisfied, False otherwise), allowing AND/OR/NOT branches to fold
    /// to a final answer without scanning the rest of the record chain.
    /// The driving use case is a transaction-kind discriminator at the
    /// head of every transaction (e.g. a `Start` record carrying a
    /// client/backend enum) that nearly every query gates on.
    ///
    /// **This contract is not enforced at write time.** The channel will
    /// happily accept multiple records of the same `once`-flagged type in
    /// one transaction; doing so is a producer bug. The consequence is
    /// that the matcher may return inaccurate results for queries
    /// touching that type - the first observation decides the leaf state
    /// permanently, and subsequent records' values never influence it.
    /// Server-side enforcement (hard reject, debug-assert, or
    /// log-and-degrade) is deliberately deferred until concrete usage
    /// tells us the right policy.
    pub fn once(mut self) -> Self {
        self.once = true;
        self
    }

    /// Omit this record type from the default schema enumeration, for
    /// records that exist but are not part of the documented surface -
    /// debug-only types being the motivating case.
    ///
    /// A documentation-surface property: an unlisted record is written
    /// and rendered exactly as any other, and a consumer enumerating
    /// schemas can still ask for it explicitly. A query selects it by its
    /// exact name; a glob does not.
    pub fn unlisted(mut self) -> Self {
        self.unlisted = true;
        self
    }

    /// Mark this record type as library plumbing: it resolves by id, but
    /// is left out of every enumeration of record types.
    pub(crate) fn internal(mut self) -> Self {
        self.internal = true;
        self
    }
}

/// Resolve a (field name, variant name) pair, both case-insensitive, to the
/// field descriptor plus the variant's index and the variant count.
///
/// `None` when the field is unknown, is not an enum, or has no such
/// variant - the cosmetic channels skip silently in those cases, matching
/// `field_doc` / `field_display`. The variant count comes back because the
/// parallel per-variant vectors are grown lazily to it.
fn resolve_variant_slot<'f>(
    fields: &'f mut [FieldDescriptor],
    field_name: &str,
    variant: &str,
) -> Option<(&'f mut FieldDescriptor, usize, usize)> {
    let field = &mut fields[field_position(fields, field_name)?];
    let FieldType::Enum(ref variants) = field.field_type else {
        return None;
    };
    let vlower = variant.to_ascii_lowercase();
    let idx = variants
        .iter()
        .position(|v| v.to_ascii_lowercase() == vlower)?;
    let n = variants.len();
    Some((field, idx, n))
}

/// Resolve a declared prefix field name to its index in `fields`.
///
/// `None` in, `None` out. A name that matches no field, or matches a field
/// of a type that cannot carry a prefix, is rejected: the prefix decides
/// whether `:prefix` queries against this record compile, so silently
/// dropping it would surface later as an unexplainable query error.
///
/// `%s` and `%enum` may carry one. They differ in how a query token
/// resolves - open value space matched case-insensitively against the
/// stored bytes, versus a closed variant list resolved at query-compile
/// time - but not in whether the declaration is legal.
fn resolve_prefix_field(
    name: Option<&str>,
    fields: &[FieldDescriptor],
) -> Result<Option<usize>, RegistrationError> {
    let Some(name) = name else {
        return Ok(None);
    };
    let idx = field_position(fields, name)
        .ok_or_else(|| RegistrationError::UnknownPrefixField(name.to_string()))?;
    if !matches!(fields[idx].field_type, FieldType::Str | FieldType::Enum(_)) {
        return Err(RegistrationError::InvalidPrefixField(name.to_string()));
    }
    Ok(Some(idx))
}

struct RegistrationState {
    next_id: u16,
    names: HashMap<String, RecordId>,
    channel: Channel,
}

/// Server-side record type registry.
///
/// Owns the registry channel and the registration state. The `AtomicPtr`
/// lookup array lives on `LocalStore` so that `StoreOp::record_meta` can
/// read it lock-free.
pub struct RecordTypeRegistry {
    store: LocalStoreHandle,
    state: Mutex<RegistrationState>,
}

impl RecordTypeRegistry {
    /// Create a new registry backed by the given store.
    ///
    /// Allocates the registry channel (infinite, no backlog limit, `RecordId(1)` records).
    pub fn new(store: LocalStoreHandle) -> Result<Self, NodeError> {
        // Exempt from the configured record size limit. What a schema
        // record costs follows from its docs and variant texts, not from
        // anything an operator capping log records meant to bound, and a
        // schema that will not fit is a registration failure rather than
        // something truncation could rescue.
        let limit = crate::format::NodeHeader::record_size(store.max_record_payload());
        let channel =
            ChannelCore::<Chain>::new_with_limit(rand::random(), store.clone(), None, limit)?;
        Ok(Self {
            store,
            state: Mutex::new(RegistrationState {
                next_id: 2, // 1 is reserved for the registry itself
                names: HashMap::new(),
                channel,
            }),
        })
    }

    /// The backing store handle.
    pub(crate) fn store(&self) -> &LocalStoreHandle {
        &self.store
    }

    /// The highest record id registered.
    pub fn highest_record_id(&self) -> u16 {
        self.store.highest_record_id()
    }

    /// Return all registered record type metadata.
    pub fn record_types(&self) -> Vec<&RecordMeta> {
        self.store.record_types()
    }

    /// Return a chain-ref to the registry channel's head (first node).
    /// Used to construct the `AdoptionOffer` in the `WelcomePackage`.
    pub fn channel_head(
        &self,
    ) -> crate::node::ChainRef<std::sync::Arc<crate::node::local::LocalStore>> {
        let state = self.state.lock().unwrap();
        state.channel.head()
    }

    /// Register a record type, or recognise it as one already
    /// registered with an equivalent binary contract.
    ///
    /// Registration is idempotent: two registrations of the same name
    /// match iff their `format` strings (verbatim), `once` flags, prefix
    /// fields and internal marks are identical. `doc`, `display`, and
    /// `field_doc` differences are ignored, with the first
    /// registration's values retained; the prefix field is not among
    /// them because it decides whether a `:prefix` query compiles. A
    /// matching re-registration returns `Registered::AlreadyExists`
    /// without touching the registry channel or giving out an id.
    ///
    /// # Errors
    /// - `InvalidName` if the name is not a valid record name
    ///   (`[a-zA-Z_][a-zA-Z0-9_.]*`) - the query grammar cannot parse
    ///   anything else
    /// - `SpecMismatch` if a record under this name already exists but
    ///   its contract differs
    /// - `IdsExhausted` if all 65534 user record IDs are taken
    /// - `Node` if node allocation for the registry channel fails
    /// - `UnknownPrefixField` / `InvalidPrefixField` if `field_prefix`
    ///   names something other than a `%s` field of this record
    pub fn register(&self, spec: RecordSpec<'_>) -> Result<Registered<'_>, RegistrationError> {
        if !is_record_name(spec.name) {
            return Err(RegistrationError::InvalidName(spec.name.to_string()));
        }

        let fields = match spec.format {
            Some(fmt) => {
                crate::node::parse_format(fmt).map_err(RegistrationError::InvalidFormat)?
            }
            None => Vec::new(),
        };
        let prefix_index = resolve_prefix_field(spec.field_prefix, &fields)?;

        let mut state = self.state.lock().unwrap();

        let key = spec.name.to_ascii_lowercase();
        if let Some(&existing_id) = state.names.get(&key) {
            let existing = self
                .store
                .record_meta(existing_id)
                .expect("name registered implies meta in store");
            // The prefix field joins format and `once` in the identity
            // check: unlike doc/display it decides whether a `:prefix`
            // query compiles, so two producers disagreeing about it under
            // one name is a contract conflict, not a cosmetic one. The
            // internal mark joins them, so no producer's spec matches a
            // record type of the library's own.
            let matches = existing.schema.format.as_deref() == spec.format
                && existing.schema.once == spec.once
                && existing.prefix_field() == prefix_index
                && existing.schema.internal == spec.internal;
            return if matches {
                Ok(Registered::AlreadyExists(existing))
            } else {
                Err(RegistrationError::SpecMismatch(spec.name.to_string()))
            };
        }

        let raw_id = state.next_id;
        let id = RecordId::new(raw_id).ok_or(RegistrationError::IdsExhausted)?;

        // Apply the prefix flag before building the display segments, so
        // the default layout can put its `:` in.
        let mut fields = fields;
        if let Some(idx) = prefix_index {
            fields[idx].prefix = true;
        }

        // Apply per-field default render specifiers before building the
        // display segments, so a deferred reference resolves to them.
        for (name, spec_str) in &spec.field_displays {
            if let Some(i) = field_position(&fields, name) {
                let field = &mut fields[i];
                field.default_spec = Some(
                    crate::node::parse_specifier(spec_str, &field.field_type)
                        .map_err(RegistrationError::InvalidDefaultFormat)?,
                );
            }
        }

        let display_segments = match spec.display {
            Some(fmt) => parse_display_format(fmt, &fields)
                .map_err(RegistrationError::InvalidDisplayFormat)?,
            None => default_display_segments(&fields),
        };

        // Apply field-level documentation before building the schema.
        for (name, doc) in &spec.field_docs {
            if let Some(i) = field_position(&fields, name) {
                fields[i].doc = Some(doc.trim().to_string());
            }
        }

        // Apply cosmetic per-variant display text and documentation onto
        // enum fields. The variant identifier in FieldType::Enum stays the
        // contract; these only set the parallel slots. Unknown
        // field/variant names are skipped, like field_doc/field_display
        // above.
        for (field_name, variant, text) in &spec.field_variant_texts {
            if let Some((field, idx, n)) = resolve_variant_slot(&mut fields, field_name, variant) {
                if field.variant_texts.len() < n {
                    field.variant_texts.resize(n, None);
                }
                field.variant_texts[idx] = Some(text.to_string());
            }
        }
        for (field_name, variant, doc) in &spec.field_variant_docs {
            if let Some((field, idx, n)) = resolve_variant_slot(&mut fields, field_name, variant) {
                if field.variant_docs.len() < n {
                    field.variant_docs.resize(n, None);
                }
                field.variant_docs[idx] = Some(doc.trim().to_string());
            }
        }

        // Texts are validated only once every one of them has been applied:
        // a collision is a property of the whole set, not of any single
        // call, and the texts arrive through the cosmetic channel rather
        // than the format string, so this is the one point where all
        // producer paths have them in hand.
        for field in &fields {
            let crate::node::FieldType::Enum(ref variants) = field.field_type else {
                continue;
            };
            if let Err(text) = crate::node::check_variant_texts(variants, &field.variant_texts) {
                return Err(RegistrationError::DuplicateVariantText(
                    field.name.clone(),
                    text,
                ));
            }
        }

        let schema = RecordSchema {
            id,
            name: spec.name.to_string(),
            doc: spec.doc.map(|d| d.trim().to_string()),
            format: spec.format.map(|f| f.to_string()),
            fields,
            display: spec.display.map(|d| d.to_string()),
            display_segments,
            once: spec.once,
            unlisted: spec.unlisted,
            internal: spec.internal,
        };

        // Serialize the schema (not full meta) and write to the registry channel.
        let encoded = bincode::serde::encode_to_vec(&schema, bincode::config::standard())
            .map_err(|e| RegistrationError::Serialization(e.to_string()))?;
        state.channel.write(RECORD_REGISTRY_ID, &encoded)?;

        state.next_id = raw_id.checked_add(1).unwrap_or(0);

        let meta = Box::new(RecordMeta::from_schema(schema));

        // Store in the lock-free lookup array on LocalStore.
        // SAFETY: We hold the registration mutex and next_id is monotonically
        // increasing, so this slot has never been written before.
        let meta_ref = unsafe { self.store.store_record_meta(meta) };

        state.names.insert(key, id);

        Ok(Registered::Created(meta_ref))
    }
}

/// The record types of a registry: the server's [`RecordTypeRegistry`],
/// a client's copy of it in a [`RemoteStore`], or the schemas of an
/// export file. The query compiler resolves names against it, and the
/// exporter enumerates it.
///
/// [`RemoteStore`]: crate::node::remote::RemoteStore
pub trait SchemaRegistry {
    /// Pick up record types registered since the last refresh. A client
    /// drains the registry channel; elsewhere the record types are always
    /// current and this does nothing.
    fn refresh(&self);

    /// The highest record id with metadata. Record ids are given out
    /// ascending, so the record types grow only by raising it.
    fn highest_record_id(&self) -> u16;

    /// Every registered record type. Library plumbing is left out; see
    /// [`RecordMeta::is_internal`].
    fn record_types(&self) -> Vec<&RecordMeta>;

    /// The record type registered under `id`, if
    /// [`record_types`](Self::record_types) lists it.
    fn record_type_by_id(&self, id: RecordId) -> Option<&RecordMeta>;

    /// The record type named `name` among
    /// [`record_types`](Self::record_types), compared ASCII
    /// case-insensitively, as a query names a record type.
    fn record_type_by_name(&self, name: &str) -> Option<&RecordMeta> {
        self.record_types()
            .into_iter()
            .find(|m| m.name().eq_ignore_ascii_case(name))
    }
}

impl SchemaRegistry for RecordTypeRegistry {
    fn refresh(&self) {}

    fn highest_record_id(&self) -> u16 {
        self.highest_record_id()
    }

    fn record_types(&self) -> Vec<&RecordMeta> {
        self.record_types()
    }

    fn record_type_by_id(&self, id: RecordId) -> Option<&RecordMeta> {
        self.store.record_meta(id).filter(|m| !m.is_internal())
    }
}

impl SchemaRegistry for crate::node::remote::RemoteStore {
    fn refresh(&self) {
        self.refresh_schema();
    }

    fn highest_record_id(&self) -> u16 {
        self.highest_record_id()
    }

    fn record_types(&self) -> Vec<&RecordMeta> {
        self.record_types()
    }

    fn record_type_by_id(&self, id: RecordId) -> Option<&RecordMeta> {
        crate::node::StoreBase::record_meta(self, id).filter(|m| !m.is_internal())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::local::LocalStore;

    use crate::protocol::{DisplaySegment, Specifier};

    fn create_registry() -> RecordTypeRegistry {
        let store = LocalStore::new(65536, 4096);
        RecordTypeRegistry::new(store).unwrap()
    }

    #[test]
    fn schema_registry_looks_up_by_id_and_name() {
        let registry = create_registry();
        let url = registry.register(RecordSpec::new("ReqURL")).unwrap().id();
        let debug = registry
            .register(RecordSpec::new("Debug").unlisted())
            .unwrap()
            .id();
        let reg: &dyn SchemaRegistry = &registry;

        assert_eq!(reg.record_type_by_id(url).unwrap().name(), "ReqURL");
        // The registry's own record type is plumbing, as in record_types().
        assert!(reg.record_type_by_id(RECORD_REGISTRY_ID).is_none());

        assert_eq!(reg.record_type_by_name("requrl").unwrap().id(), url);
        // An unlisted type is found by its exact name, as a query finds it.
        assert_eq!(reg.record_type_by_name("DEBUG").unwrap().id(), debug);
        assert!(reg.record_type_by_name("ReqURLx").is_none());
    }

    #[test]
    fn registration_ignores_the_configured_record_size_limit() {
        // Far too small for the serialized schema below, and small
        // enough that an unexempt registry channel would reject it.
        let store = LocalStore::new_with_limit(65536, 4096, 32);
        let reg = RecordTypeRegistry::new(store).unwrap();

        let doc = "x".repeat(400);
        let meta = reg
            .register(
                RecordSpec::new("wordy")
                    .format("%u32:code %s:body")
                    .doc(&doc)
                    .field_doc("body", &doc),
            )
            .unwrap();
        assert_eq!(meta.schema.name, "wordy");
    }

    #[test]
    fn a_rejected_registration_does_not_spend_an_id() {
        let reg = create_registry();
        let good = reg
            .register(RecordSpec::new("first").format("%u32:code"))
            .unwrap();

        // Two variants colliding on display text is refused after the
        // id has been picked but before the metadata write.
        let err = reg.register(
            RecordSpec::new("clash")
                .format("%enum(a,b):kind")
                .field_variant_text("kind", "a", "same")
                .field_variant_text("kind", "b", "same"),
        );
        assert!(matches!(
            err,
            Err(RegistrationError::DuplicateVariantText(_, _))
        ));

        let next = reg
            .register(RecordSpec::new("second").format("%u32:code"))
            .unwrap();
        assert_eq!(next.id().get(), good.id().get() + 1);
    }

    #[test]
    fn field_display_sets_default_spec_and_segments() {
        let reg = create_registry();
        let meta = reg
            .register(
                RecordSpec::new("sensor")
                    .format("%f32:temp %u8:flags")
                    .field_display("temp", ".2")
                    .field_display("flags", "x"),
            )
            .unwrap();
        let schema = &meta.schema;
        assert_eq!(schema.fields[0].default_spec, Some(Specifier::Precision(2)));
        assert_eq!(schema.fields[1].default_spec, Some(Specifier::Hex));
        // The default display segments inherit each field's default.
        assert!(matches!(
            &schema.display_segments[0],
            DisplaySegment::Field(0, Specifier::Precision(2))
        ));
        assert!(matches!(
            &schema.display_segments[2],
            DisplaySegment::Field(1, Specifier::Hex)
        ));
    }

    #[test]
    fn field_display_invalid_spec_rejected() {
        let reg = create_registry();
        // Precision is float-only; on a u8 it is rejected at registration.
        let err = reg
            .register(
                RecordSpec::new("bad")
                    .format("%u8:flags")
                    .field_display("flags", ".2"),
            )
            .unwrap_err();
        assert!(matches!(err, RegistrationError::InvalidDefaultFormat(_)));
    }

    #[test]
    fn field_prefix_sets_flag_and_display_colon() {
        let reg = create_registry();
        let meta = reg
            .register(
                RecordSpec::new("header")
                    .format("%s:name %s:value")
                    .field_prefix("NAME"),
            )
            .unwrap();
        let schema = &meta.schema;
        assert!(schema.fields[0].prefix);
        assert!(!schema.fields[1].prefix);
        assert_eq!(meta.prefix_field(), Some(0));
        // The separator following the prefix field carries the colon.
        assert!(matches!(
            &schema.display_segments[1],
            DisplaySegment::Literal(s) if s == ": "
        ));
    }

    #[test]
    fn field_prefix_unknown_field_rejected() {
        let reg = create_registry();
        let err = reg
            .register(
                RecordSpec::new("header")
                    .format("%s:name %s:value")
                    .field_prefix("nosuch"),
            )
            .unwrap_err();
        assert!(matches!(err, RegistrationError::UnknownPrefixField(_)));
    }

    #[test]
    fn field_prefix_unsupported_type_rejected() {
        let reg = create_registry();
        let err = reg
            .register(
                RecordSpec::new("sensor")
                    .format("%u32:code %s:label")
                    .field_prefix("code"),
            )
            .unwrap_err();
        assert!(matches!(err, RegistrationError::InvalidPrefixField(_)));
    }

    #[test]
    fn field_variant_doc_applies_and_is_independent_of_text() {
        let reg = create_registry();
        let meta = reg
            .register(
                RecordSpec::new("route")
                    .format("%enum(Inbound,Outbound):dir")
                    .field_variant_text("dir", "Inbound", "in")
                    .field_variant_doc("dir", "inbound", "  Traffic entering  ")
                    .field_variant_doc("dir", "Outbound", "Traffic leaving"),
            )
            .unwrap();
        let f = &meta.schema.fields[0];
        // Docs are trimmed, matched case-insensitively, and land in slots
        // independent of the text slots.
        assert_eq!(
            f.variant_docs,
            vec![
                Some("Traffic entering".to_string()),
                Some("Traffic leaving".to_string())
            ]
        );
        assert_eq!(f.variant_texts, vec![Some("in".to_string()), None]);
    }

    #[test]
    fn field_variant_doc_unknown_names_ignored() {
        let reg = create_registry();
        // Unknown field, unknown variant, and a non-enum field all skip
        // silently, matching field_variant_text.
        let meta = reg
            .register(
                RecordSpec::new("route2")
                    .format("%enum(Inbound):dir %u32:n")
                    .field_variant_doc("nosuch", "Inbound", "x")
                    .field_variant_doc("dir", "Nosuch", "y")
                    .field_variant_doc("n", "Inbound", "z"),
            )
            .unwrap();
        assert!(meta.schema.fields[0].variant_docs.is_empty());
    }

    #[test]
    fn duplicate_variant_text_rejected() {
        let reg = create_registry();
        let err = reg
            .register(
                RecordSpec::new("dup")
                    .format("%enum(First,Second):kind")
                    .field_variant_text("kind", "First", "same")
                    .field_variant_text("kind", "Second", "same"),
            )
            .unwrap_err();
        assert!(matches!(err, RegistrationError::DuplicateVariantText(..)));
    }

    #[test]
    fn variant_texts_differing_only_in_case_accepted() {
        let reg = create_registry();
        // Letter case carries the distinction: `U` keeps the decompressed
        // output, `u` discards it.
        let meta = reg
            .register(
                RecordSpec::new("gzip")
                    .format("%enum(gunzip,test_gunzip):operation")
                    .field_variant_text("operation", "gunzip", "U")
                    .field_variant_text("operation", "test_gunzip", "u"),
            )
            .unwrap();
        assert_eq!(
            meta.schema.fields[0].variant_texts,
            vec![Some("U".to_string()), Some("u".to_string())]
        );
    }

    #[test]
    fn variant_text_colliding_with_other_identifier_rejected() {
        let reg = create_registry();
        // `Beta` as Alpha's text would make the token `beta` name both.
        let err = reg
            .register(
                RecordSpec::new("cross")
                    .format("%enum(Alpha,Beta):kind")
                    .field_variant_text("kind", "Alpha", "beta"),
            )
            .unwrap_err();
        assert!(matches!(err, RegistrationError::DuplicateVariantText(..)));
    }

    #[test]
    fn variant_text_equal_to_own_identifier_accepted() {
        let reg = create_registry();
        // Declaring a text identical to the variant's own identifier adds
        // no new token, so it is not a collision.
        let meta = reg
            .register(
                RecordSpec::new("selfsame")
                    .format("%enum(EOF,Reset):kind")
                    .field_variant_text("kind", "EOF", "eof"),
            )
            .unwrap();
        assert_eq!(
            meta.schema.fields[0].variant_texts[0].as_deref(),
            Some("eof")
        );
    }

    #[test]
    fn duplicate_variant_identifier_rejected() {
        let reg = create_registry();
        // Identifiers live in the format string, so this is caught by the
        // format parser - case-insensitively, since matching is.
        let err = reg
            .register(RecordSpec::new("dupident").format("%enum(Alpha,alpha):kind"))
            .unwrap_err();
        assert!(matches!(err, RegistrationError::InvalidFormat(_)));
    }

    #[test]
    fn field_prefix_on_enum_accepted() {
        let reg = create_registry();
        let meta = reg
            .register(
                RecordSpec::new("route")
                    .format("%enum(Inbound,Outbound):dir %s:url")
                    .field_prefix("dir"),
            )
            .unwrap();
        assert_eq!(meta.prefix_field(), Some(0));
        // The colon separator is type-agnostic, so the enum's rendered
        // variant text gets it too.
        assert!(matches!(
            &meta.schema.display_segments[1],
            DisplaySegment::Literal(s) if s == ": "
        ));
    }

    #[test]
    fn field_prefix_disagreement_is_spec_mismatch() {
        let reg = create_registry();
        reg.register(
            RecordSpec::new("header")
                .format("%s:name %s:value")
                .field_prefix("name"),
        )
        .unwrap();
        // Same format, same `once`, different prefix field: unlike
        // doc/display this decides whether `:prefix` queries compile, so
        // the second registration conflicts rather than being absorbed.
        let err = reg
            .register(
                RecordSpec::new("header")
                    .format("%s:name %s:value")
                    .field_prefix("value"),
            )
            .unwrap_err();
        assert!(matches!(err, RegistrationError::SpecMismatch(_)));
        // Re-registering the identical spec still succeeds.
        assert!(matches!(
            reg.register(
                RecordSpec::new("header")
                    .format("%s:name %s:value")
                    .field_prefix("name"),
            ),
            Ok(Registered::AlreadyExists(_))
        ));
    }

    #[test]
    fn register_assigns_sequential_ids() {
        let reg = create_registry();
        let m1 = reg.register(RecordSpec::new("first")).unwrap();
        let m2 = reg.register(RecordSpec::new("second")).unwrap();
        let m3 = reg.register(RecordSpec::new("third")).unwrap();

        assert_eq!(m1.schema.id.get(), 2);
        assert_eq!(m2.schema.id.get(), 3);
        assert_eq!(m3.schema.id.get(), 4);
        assert_eq!(m1.schema.name, "first");
        assert_eq!(m2.schema.name, "second");
        assert_eq!(m3.schema.name, "third");
    }

    #[test]
    fn register_populates_store_lookup() {
        let reg = create_registry();
        let meta = reg.register(RecordSpec::new("my_record")).unwrap();

        // The store's record_meta should return the same data.
        let looked_up = reg.store.record_meta(meta.schema.id).unwrap();
        assert_eq!(looked_up.schema.id, meta.schema.id);
        assert_eq!(looked_up.schema.name, "my_record");
    }

    #[test]
    fn record_id_1_is_pre_populated() {
        let reg = create_registry();
        let meta = reg.store.record_meta(RECORD_REGISTRY_ID).unwrap();
        assert_eq!(meta.schema.id, RECORD_REGISTRY_ID);
        assert_eq!(meta.schema.name, "_record_registry");
        assert!(meta.is_internal());
    }

    #[test]
    fn record_types_hides_the_registry_type() {
        // Slot 1 resolves by id so the registry channel renders, but it is
        // plumbing, not a registered type: enumeration never returns it,
        // so no consumer (query compiler, dump, export) has to filter it.
        let reg = create_registry();
        assert!(reg.record_types().is_empty());
        reg.register(RecordSpec::new("user")).unwrap();
        let names: Vec<&str> = reg.record_types().iter().map(|m| m.name()).collect();
        assert_eq!(names, ["user"]);
    }

    #[test]
    fn re_registration_with_matching_spec_is_idempotent() {
        let reg = create_registry();
        let first = reg
            .register(RecordSpec::new("dup").format("%u32:v"))
            .unwrap();
        assert!(matches!(first, Registered::Created(_)));
        let first_id = first.meta().schema.id;

        let second = reg
            .register(RecordSpec::new("dup").format("%u32:v"))
            .unwrap();
        assert!(matches!(second, Registered::AlreadyExists(_)));
        assert_eq!(second.meta().schema.id, first_id);
    }

    #[test]
    fn re_registration_matches_case_insensitively() {
        let reg = create_registry();
        let first = reg.register(RecordSpec::new("MyRecord")).unwrap();
        let original_id = first.meta().schema.id;

        for variant in ["myrecord", "MYRECORD", "MyRecord"] {
            let outcome = reg.register(RecordSpec::new(variant)).unwrap();
            assert!(
                matches!(outcome, Registered::AlreadyExists(_)),
                "{variant} should be idempotent"
            );
            assert_eq!(outcome.meta().schema.id, original_id);
            // Original case is what's stored, regardless of how callers spelled it.
            assert_eq!(outcome.meta().schema.name, "MyRecord");
        }
    }

    #[test]
    fn re_registration_with_different_format_is_mismatch_error() {
        let reg = create_registry();
        reg.register(RecordSpec::new("rec").format("%u8:a"))
            .unwrap();
        let err = reg
            .register(RecordSpec::new("rec").format("%u16:a"))
            .unwrap_err();
        assert!(matches!(err, RegistrationError::SpecMismatch(ref n) if n == "rec"));
    }

    #[test]
    fn re_registration_with_different_once_is_mismatch_error() {
        let reg = create_registry();
        reg.register(RecordSpec::new("rec").format("%u8:a"))
            .unwrap();
        let err = reg
            .register(RecordSpec::new("rec").format("%u8:a").once())
            .unwrap_err();
        assert!(matches!(err, RegistrationError::SpecMismatch(_)));
    }

    #[test]
    fn re_registration_with_missing_format_is_mismatch_error() {
        // A spec carrying a format does NOT match a previously-registered
        // formatless record (or vice versa): adding fields after the fact
        // is a binary-contract change.
        let reg = create_registry();
        reg.register(RecordSpec::new("rec")).unwrap();
        let err = reg
            .register(RecordSpec::new("rec").format("%u8:a"))
            .unwrap_err();
        assert!(matches!(err, RegistrationError::SpecMismatch(_)));
    }

    #[test]
    fn re_registration_ignores_doc_differences() {
        let reg = create_registry();
        reg.register(RecordSpec::new("rec").format("%u8:a").doc("first"))
            .unwrap();
        let second = reg
            .register(RecordSpec::new("rec").format("%u8:a").doc("second"))
            .unwrap();
        assert!(matches!(second, Registered::AlreadyExists(_)));
        // First-registration doc wins.
        assert_eq!(second.meta().schema.doc.as_deref(), Some("first"));
    }

    #[test]
    fn re_registration_ignores_display_differences() {
        let reg = create_registry();
        reg.register(RecordSpec::new("rec").format("%u8:a").display("a={a}"))
            .unwrap();
        let second = reg
            .register(RecordSpec::new("rec").format("%u8:a").display("[{a}]"))
            .unwrap();
        assert!(matches!(second, Registered::AlreadyExists(_)));
        assert_eq!(second.meta().schema.display.as_deref(), Some("a={a}"));
    }

    #[test]
    fn unlisted_flag_reaches_the_schema() {
        let reg = create_registry();
        let plain = reg
            .register(RecordSpec::new("plain").format("%u8:a"))
            .unwrap();
        assert!(!plain.unlisted());
        let hidden = reg
            .register(RecordSpec::new("hidden").format("%u8:a").unlisted())
            .unwrap();
        assert!(hidden.unlisted());
    }

    #[test]
    fn re_registration_ignores_unlisted_differences() {
        // Unlike `once` and the prefix field, disagreeing about `unlisted`
        // leaves neither producer wrong: nothing they write, query or render
        // changes. It joins doc/display as first-wins rather than a mismatch.
        let reg = create_registry();
        reg.register(RecordSpec::new("rec").format("%u8:a").unlisted())
            .unwrap();
        let second = reg
            .register(RecordSpec::new("rec").format("%u8:a"))
            .unwrap();
        assert!(matches!(second, Registered::AlreadyExists(_)));
        assert!(second.meta().unlisted());
    }

    #[test]
    fn field_variant_text_applies_and_is_cosmetic() {
        let reg = create_registry();
        // The variant text lands on the descriptor, aligned to the variant
        // list, with unspecified variants left as None.
        let first = reg
            .register(
                RecordSpec::new("rec")
                    .format("%enum(BackEnd,Client):side")
                    .field_variant_text("side", "BackEnd", "back-end"),
            )
            .unwrap();
        let texts = &first.meta().schema.fields[0].variant_texts;
        assert_eq!(texts, &vec![Some("back-end".to_string()), None]);

        // Variant text is cosmetic: re-registering with different text (same
        // format) is AlreadyExists, and the first registration's text wins.
        let second = reg
            .register(
                RecordSpec::new("rec")
                    .format("%enum(BackEnd,Client):side")
                    .field_variant_text("side", "BackEnd", "different"),
            )
            .unwrap();
        assert!(matches!(second, Registered::AlreadyExists(_)));
        assert_eq!(
            second.meta().schema.fields[0].variant_texts,
            vec![Some("back-end".to_string()), None]
        );
    }

    #[test]
    fn idempotent_re_registration_gives_out_no_id() {
        let reg = create_registry();
        reg.register(RecordSpec::new("rec").format("%u8:a"))
            .unwrap();
        let high_after_first = reg.highest_record_id();
        reg.register(RecordSpec::new("rec").format("%u8:a"))
            .unwrap();
        assert_eq!(reg.highest_record_id(), high_after_first);
    }

    #[test]
    fn idempotent_re_registration_does_not_write_to_channel() {
        let reg = create_registry();
        reg.register(RecordSpec::new("alpha").format("%u8:a"))
            .unwrap();
        reg.register(RecordSpec::new("alpha").format("%u8:a"))
            .unwrap();

        let head = reg.channel_head();
        let mut chain = head.into_cursor();
        let r1 = chain.next_record().unwrap();
        let m1: RecordSchema =
            bincode::serde::decode_from_slice(r1.data, bincode::config::standard())
                .unwrap()
                .0;
        assert_eq!(m1.name, "alpha");
        // Exactly one schema entry - the re-registration was a no-op.
        assert!(chain.next_record().is_none());
    }

    #[test]
    fn original_case_preserved() {
        let reg = create_registry();
        let meta = reg.register(RecordSpec::new("CamelCase")).unwrap();
        assert_eq!(meta.schema.name, "CamelCase");
    }

    #[test]
    fn non_ascii_name_is_invalid() {
        let reg = create_registry();
        let err = reg.register(RecordSpec::new("héllo")).unwrap_err();
        assert!(matches!(err, RegistrationError::InvalidName(_)));
    }

    #[test]
    fn hyphen_in_name_is_invalid() {
        let reg = create_registry();
        let err = reg.register(RecordSpec::new("http-request")).unwrap_err();
        assert!(
            matches!(err, RegistrationError::InvalidName(ref n) if n == "http-request"),
            "got {err:?}"
        );
    }

    #[test]
    fn dotted_name_is_valid() {
        let reg = create_registry();
        let meta = reg.register(RecordSpec::new("http.req.header")).unwrap();
        assert_eq!(meta.schema.name, "http.req.header");
        // The dot is an ordinary character: no segment structure is
        // imposed, so digits after a dot and odd dot placements are fine.
        for name in ["resp.2xx", "v1.2", "trailing.", "double..dot"] {
            assert!(reg.register(RecordSpec::new(name)).is_ok(), "{name:?}");
        }
    }

    #[test]
    fn dotted_names_are_distinct_from_underscored() {
        // The registry keys on the whole name; `http.req` and `http_req`
        // are different records here even though codegen would mint the
        // same C symbol for both (which codegen rejects on its side).
        let reg = create_registry();
        let a = reg.register(RecordSpec::new("http.req")).unwrap().id();
        let b = reg.register(RecordSpec::new("http_req")).unwrap().id();
        assert_ne!(a, b);
    }

    #[test]
    fn leading_dot_in_name_is_invalid() {
        // A leading dot is the one placement kept out, so a name can
        // never be mistaken for a `*.suffix` glob.
        let reg = create_registry();
        for name in [".foo", ".", "foo.-bar"] {
            let err = reg.register(RecordSpec::new(name)).unwrap_err();
            assert!(
                matches!(err, RegistrationError::InvalidName(ref n) if n == name),
                "{name:?}: got {err:?}"
            );
        }
    }

    #[test]
    fn space_in_name_is_invalid() {
        let reg = create_registry();
        let err = reg.register(RecordSpec::new("has spaces")).unwrap_err();
        assert!(
            matches!(err, RegistrationError::InvalidName(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn empty_name_is_invalid() {
        let reg = create_registry();
        let err = reg.register(RecordSpec::new("")).unwrap_err();
        assert!(
            matches!(err, RegistrationError::InvalidName(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn underscore_in_name_is_valid() {
        let reg = create_registry();
        let meta = reg.register(RecordSpec::new("http_request")).unwrap();
        assert_eq!(meta.schema.name, "http_request");
    }

    #[test]
    fn leading_underscore_name_is_valid() {
        // Permitted so library-internal convention names like `_record_registry`
        // continue to work; signals "managed by the system" at a glance.
        let reg = create_registry();
        let meta = reg.register(RecordSpec::new("_private")).unwrap();
        assert_eq!(meta.schema.name, "_private");
    }

    #[test]
    fn metadata_written_to_channel() {
        let reg = create_registry();
        reg.register(RecordSpec::new("alpha")).unwrap();
        reg.register(RecordSpec::new("beta")).unwrap();

        // Read the registry channel and verify the serialized entries.
        let head = reg.channel_head();
        let mut chain = head.into_cursor();
        let r1 = chain.next_record().unwrap();
        assert_eq!(r1.id, RECORD_REGISTRY_ID);
        let m1: RecordSchema =
            bincode::serde::decode_from_slice(r1.data, bincode::config::standard())
                .unwrap()
                .0;
        assert_eq!(m1.name, "alpha");
        assert_eq!(m1.id.get(), 2);

        let r2 = chain.next_record().unwrap();
        let m2: RecordSchema =
            bincode::serde::decode_from_slice(r2.data, bincode::config::standard())
                .unwrap()
                .0;
        assert_eq!(m2.name, "beta");
        assert_eq!(m2.id.get(), 3);

        assert!(chain.next_record().is_none());
    }
}
