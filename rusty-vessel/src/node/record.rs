// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::collections::HashSet;
use std::fmt;

use thiserror::Error;

use crate::format::{RecordId, TEXT_HEADER_OFFSET, TEXT_HEADER_SIZE};
use crate::protocol::{
    DisplaySegment, FieldDescriptor, FieldType, GroupCond, PayloadBit, RecordSchema, Specifier,
};

// ---------------------------------------------------------------------------
// FieldError - errors from typed field read accessors
// ---------------------------------------------------------------------------

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FieldError {
    #[error("field type mismatch")]
    TypeMismatch,
    #[error("record data too short")]
    DataTooShort,
    #[error("field is absent")]
    Absent,
}

macro_rules! read_accessor {
    ($method:ident, $variant:ident, $ty:ty) => {
        pub fn $method(&self, data: &[u8]) -> Result<$ty, FieldError> {
            if self.field_type != FieldType::$variant {
                return Err(FieldError::TypeMismatch);
            }
            if !self.is_present(data)? {
                return Err(FieldError::Absent);
            }
            let size = size_of::<$ty>();
            let offset = self.offset as usize;
            if data.len() < offset + size {
                return Err(FieldError::DataTooShort);
            }
            let bytes: [u8; size_of::<$ty>()] = data[offset..offset + size].try_into().unwrap();
            Ok(<$ty>::from_le_bytes(bytes))
        }
    };
}

impl FieldDescriptor {
    /// Check the presence bit of an optional field; mandatory fields are
    /// always present.
    pub fn is_present(&self, data: &[u8]) -> Result<bool, FieldError> {
        let Some(bit) = self.presence else {
            return Ok(true);
        };
        let byte = bit.byte_offset as usize;
        if data.len() < byte + 1 {
            return Err(FieldError::DataTooShort);
        }
        Ok(data[byte] & bit.mask != 0)
    }

    /// Check the truncation bit of a variable-length field: whether the
    /// writer had to cut this value short. A field that cannot truncate
    /// is never truncated.
    pub fn is_truncated(&self, data: &[u8]) -> Result<bool, FieldError> {
        let Some(bit) = self.truncation else {
            return Ok(false);
        };
        let byte = bit.byte_offset as usize;
        if data.len() < byte + 1 {
            return Err(FieldError::DataTooShort);
        }
        Ok(data[byte] & bit.mask != 0)
    }

    /// Read a `u8` value. Also accepts `Enum` fields (which are stored as u8).
    pub fn read_u8(&self, data: &[u8]) -> Result<u8, FieldError> {
        if self.field_type != FieldType::U8 && !matches!(self.field_type, FieldType::Enum(_)) {
            return Err(FieldError::TypeMismatch);
        }
        if !self.is_present(data)? {
            return Err(FieldError::Absent);
        }
        let offset = self.offset as usize;
        if data.len() < offset + 1 {
            return Err(FieldError::DataTooShort);
        }
        Ok(data[offset])
    }

    read_accessor!(read_u16, U16, u16);
    read_accessor!(read_u32, U32, u32);
    read_accessor!(read_u64, U64, u64);
    read_accessor!(read_i8, I8, i8);
    read_accessor!(read_i16, I16, i16);
    read_accessor!(read_i32, I32, i32);
    read_accessor!(read_i64, I64, i64);
    read_accessor!(read_f32, F32, f32);
    read_accessor!(read_f64, F64, f64);
    // Timestamp fields hold epoch microseconds.
    read_accessor!(read_ts, Timestamp, i64);

    /// Read the variable-length string field as raw bytes.
    ///
    /// The field's offset points to a `u16` in the fixed area that holds the
    /// byte offset to the string's `[u16 len][bytes]` block in the variable
    /// area.
    pub fn read_str<'a>(&self, data: &'a [u8]) -> Result<&'a [u8], FieldError> {
        if self.field_type != FieldType::Str {
            return Err(FieldError::TypeMismatch);
        }
        if !self.is_present(data)? {
            return Err(FieldError::Absent);
        }
        let slot = self.offset as usize;
        if data.len() < slot + 2 {
            return Err(FieldError::DataTooShort);
        }
        let str_offset = u16::from_le_bytes([data[slot], data[slot + 1]]) as usize;
        if data.len() < str_offset + 2 {
            return Err(FieldError::DataTooShort);
        }
        let str_len = u16::from_le_bytes([data[str_offset], data[str_offset + 1]]) as usize;
        if data.len() < str_offset + 2 + str_len {
            return Err(FieldError::DataTooShort);
        }
        Ok(&data[str_offset + 2..str_offset + 2 + str_len])
    }

    /// Read an enum field, returning the variant's display text (the
    /// per-variant text override if declared, else the identifier) or
    /// `"<unknown>"` for out-of-range values.
    pub fn read_enum<'a>(&'a self, data: &[u8]) -> Result<&'a str, FieldError> {
        let FieldType::Enum(ref variants) = self.field_type else {
            return Err(FieldError::TypeMismatch);
        };
        let raw = self.read_u8(data)? as usize;
        if let Some(Some(text)) = self.variant_texts.get(raw) {
            return Ok(text);
        }
        match variants.get(raw) {
            Some(name) => Ok(name),
            None => Ok("<unknown>"),
        }
    }

    /// Look up the u8 value for a variant by name, matching against both the
    /// variant identifier and its display text under
    /// [`enum_variants_named`]'s exact-first rule - so a name that selects a
    /// variant here selects the same one in a query.
    ///
    /// Returns `None` if this is not an enum field, nothing matches, or the
    /// name is ambiguous.
    pub fn enum_value(&self, name: &str) -> Option<u8> {
        let FieldType::Enum(ref variants) = self.field_type else {
            return None;
        };
        match enum_variants_named(variants, &self.variant_texts, name).as_slice() {
            [only] => Some(*only),
            _ => None,
        }
    }

    /// Read an IP address field, returning a `std::net::IpAddr`.
    /// Stored as 16 bytes (IPv6), with IPv4 mapped as `::ffff:x.x.x.x`.
    pub fn read_ip(&self, data: &[u8]) -> Result<std::net::IpAddr, FieldError> {
        if self.field_type != FieldType::IpAddr {
            return Err(FieldError::TypeMismatch);
        }
        if !self.is_present(data)? {
            return Err(FieldError::Absent);
        }
        let offset = self.offset as usize;
        if data.len() < offset + 16 {
            return Err(FieldError::DataTooShort);
        }
        let bytes: [u8; 16] = data[offset..offset + 16].try_into().unwrap();
        let v6 = std::net::Ipv6Addr::from(bytes);
        // Detect IPv4-mapped address and return as IPv4
        match v6.to_ipv4_mapped() {
            Some(v4) => Ok(std::net::IpAddr::V4(v4)),
            None => Ok(std::net::IpAddr::V6(v6)),
        }
    }

    // --- Text field accessors ---

    /// Validate the text header and return `(prefix_len, delim_len)`
    /// plus the offset the prefix bytes start at. The header sits at the
    /// field's own offset, past the leading truncation byte.
    fn check_text(&self, data: &[u8]) -> Result<(u8, u8, usize), FieldError> {
        if self.field_type != FieldType::Text {
            return Err(FieldError::TypeMismatch);
        }
        let header = self.offset as usize;
        if data.len() < header + TEXT_HEADER_SIZE {
            return Err(FieldError::DataTooShort);
        }
        Ok((data[header], data[header + 1], header + TEXT_HEADER_SIZE))
    }

    /// Read the prefix portion of a text field.
    pub fn read_text_prefix<'a>(&self, data: &'a [u8]) -> Result<&'a [u8], FieldError> {
        let (prefix_len, _, body) = self.check_text(data)?;
        let end = body + prefix_len as usize;
        if data.len() < end {
            return Err(FieldError::DataTooShort);
        }
        Ok(&data[body..end])
    }

    /// Read the delimiter portion of a text field.
    pub fn read_text_delimiter<'a>(&self, data: &'a [u8]) -> Result<&'a [u8], FieldError> {
        let (prefix_len, delim_len, body) = self.check_text(data)?;
        let start = body + prefix_len as usize;
        let end = start + delim_len as usize;
        if data.len() < end {
            return Err(FieldError::DataTooShort);
        }
        Ok(&data[start..end])
    }

    /// Read the value portion of a text field (after prefix and delimiter).
    pub fn read_text_value<'a>(&self, data: &'a [u8]) -> Result<&'a [u8], FieldError> {
        let (prefix_len, delim_len, body) = self.check_text(data)?;
        let start = body + prefix_len as usize + delim_len as usize;
        if data.len() < start {
            return Err(FieldError::DataTooShort);
        }
        Ok(&data[start..])
    }

    /// Read the full text content (prefix + delimiter + value).
    pub fn read_text_full<'a>(&self, data: &'a [u8]) -> Result<&'a [u8], FieldError> {
        let (_, _, body) = self.check_text(data)?;
        Ok(&data[body..])
    }

    /// Read the Nth whitespace-separated subfield (1-based) from the value
    /// portion. Returns `None` if N exceeds the number of words.
    pub fn read_text_subfield<'a>(
        &self,
        data: &'a [u8],
        n: usize,
    ) -> Result<Option<&'a str>, FieldError> {
        Ok(text_word(self.read_text_value(data)?, n))
    }

    /// Render this field of `data` under `spec`, as a record's display
    /// does. A bare `{field}` reference in a display renders under
    /// [`default_spec`](Self::default_spec) when set, and
    /// [`Specifier::Default`] otherwise.
    pub fn display<'a>(&'a self, data: &'a [u8], spec: &'a Specifier) -> FieldDisplay<'a> {
        FieldDisplay {
            field: self,
            data,
            spec,
        }
    }

    /// Append this field of `data`, rendered under `spec`, to `out`: the
    /// bytes [`display`](Self::display) writes.
    pub fn render_into(&self, data: &[u8], spec: &Specifier, out: &mut Vec<u8>) {
        // Writing to a ByteSink cannot fail, and the renderer reports bad
        // data as text rather than as an error.
        let _ = render_field(self, spec, data, &mut ByteSink(out));
    }
}

/// The Nth whitespace-separated word (1-based) of a text field's bytes,
/// or `None` if N exceeds the number of words. Bytes that are not UTF-8
/// have no words.
pub(crate) fn text_word(text: &[u8], n: usize) -> Option<&str> {
    let s = std::str::from_utf8(text).unwrap_or("");
    s.split_whitespace().nth(n.saturating_sub(1))
}

// ---------------------------------------------------------------------------
// RecordMeta - runtime metadata with parsed field descriptors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RecordMeta {
    pub schema: RecordSchema,
    /// Cached [`truncation_bitmap_region`] of `schema.fields`, resolved
    /// once here because the rollup asking for it runs per record.
    truncation: Option<(usize, usize)>,
}

impl RecordMeta {
    /// Construct a `RecordMeta` from a `RecordSchema`.
    pub fn from_schema(schema: RecordSchema) -> Self {
        let truncation = truncation_bitmap_region(&schema.fields);
        RecordMeta { schema, truncation }
    }

    /// Whether any field in `data` was truncated when the record was
    /// written. Scans the cached bitmap region rather than walking
    /// fields, so the cost is one pass over at most a couple of bytes.
    pub fn any_truncated(&self, data: &[u8]) -> bool {
        let Some((offset, len)) = self.truncation else {
            return false;
        };
        data.get(offset..offset + len)
            .is_some_and(|bytes| bytes.iter().any(|&b| b != 0))
    }

    pub fn id(&self) -> RecordId {
        self.schema.id
    }

    pub fn name(&self) -> &str {
        &self.schema.name
    }

    pub fn doc(&self) -> Option<&str> {
        self.schema.doc.as_deref()
    }

    pub fn format(&self) -> Option<&str> {
        self.schema.format.as_deref()
    }

    /// The declared display format string, if the schema set one. This is the
    /// source form; `display_segments` is what rendering uses.
    pub fn display(&self) -> Option<&str> {
        self.schema.display.as_deref()
    }

    pub fn fields(&self) -> &[FieldDescriptor] {
        &self.schema.fields
    }

    /// The field named `name`, compared ASCII case-insensitively, as a
    /// query names a field.
    pub fn field(&self, name: &str) -> Option<&FieldDescriptor> {
        field_position(self.fields(), name).map(|i| &self.fields()[i])
    }

    pub fn once(&self) -> bool {
        self.schema.once
    }

    /// Whether this record type is omitted from the default schema
    /// enumeration.
    pub fn unlisted(&self) -> bool {
        self.schema.unlisted
    }

    /// Index of the field flagged as this record's prefix, if any.
    ///
    /// Registration rejects a second flagged field, so this resolves the
    /// first one to stay deterministic on schemas arriving over the wire.
    pub fn prefix_field(&self) -> Option<usize> {
        self.schema.fields.iter().position(|f| f.prefix)
    }

    /// True if this meta is a phantom synthesized for an unknown record id.
    /// Phantoms are installed by client-side stores when a record arrives
    /// with an id whose real metadata could not be resolved even after a
    /// registry-channel drain; see [`make_phantom`]. Phantoms are
    /// internal.
    pub fn is_phantom(&self) -> bool {
        self.is_internal() && self.schema.name.starts_with(PHANTOM_NAME_PREFIX)
    }

    /// True if this meta is library plumbing rather than a record type
    /// the caller registered: the registry's own record type, phantoms,
    /// and the record types the library registers as internal, such as
    /// the channel publications'.
    pub fn is_internal(&self) -> bool {
        self.schema.internal
    }
}

// ---------------------------------------------------------------------------
// Phantom meta - synthesized placeholder for unresolvable record ids
// ---------------------------------------------------------------------------

/// Name prefix used to identify phantom metas.
pub const PHANTOM_NAME_PREFIX: &str = "_unknown_record_";

/// Build a phantom `RecordMeta` for `id`. The phantom has no fields, a
/// name of `_unknown_record_<id>`, and a display string of
/// `<UnknownRecord:<id>>`. Client-side stores install one of these into
/// their registry slot when a record arrives whose real metadata could
/// not be resolved.
pub fn make_phantom(id: RecordId) -> RecordMeta {
    let n = id.get();
    let display = format!("<UnknownRecord:{n}>");
    RecordMeta::from_schema(RecordSchema {
        id,
        name: format!("{PHANTOM_NAME_PREFIX}{n}"),
        doc: None,
        format: None,
        fields: Vec::new(),
        display: Some(display.clone()),
        display_segments: vec![DisplaySegment::Literal(display)],
        once: false,
        unlisted: false,
        internal: true,
    })
}

// ---------------------------------------------------------------------------
// Const offset computation - used by rusty_vessel_record! macro
// ---------------------------------------------------------------------------

/// Compute the byte offset of a field in the packed layout at compile time.
///
/// Takes a slice of `(size, alignment)` pairs (one per field, in declaration
/// order) and a field index. Returns the byte offset for that field after
/// descending-alignment packing.
///
/// `Str` fields take part like any other with size 2 and alignment 2: the
/// slot holds a `u16` offset to the string's block in the variable area.
pub const fn const_field_offset(fields: &[(usize, usize)], field_index: usize) -> usize {
    // Compute layout by iterating alignment classes 8,4,2,1 in descending
    // order.
    let align_classes: [usize; 4] = [8, 4, 2, 1];
    let mut offsets = [0usize; 64]; // support up to 64 fields
    assert!(fields.len() <= 64, "too many fields for const_field_offset");

    let mut offset: usize = 0;
    let mut ac = 0;
    while ac < align_classes.len() {
        let align = align_classes[ac];
        let mut i = 0;
        while i < fields.len() {
            let (size, field_align) = fields[i];
            if field_align == align {
                offset = (offset + align - 1) & !(align - 1);
                offsets[i] = offset;
                offset += size;
            }
            i += 1;
        }
        ac += 1;
    }

    offsets[field_index]
}

/// Compute the total fixed-size portion of the packed layout.
pub const fn const_fixed_size(fields: &[(usize, usize)]) -> usize {
    let align_classes: [usize; 4] = [8, 4, 2, 1];
    let mut offset: usize = 0;
    let mut ac = 0;
    while ac < align_classes.len() {
        let align = align_classes[ac];
        let mut i = 0;
        while i < fields.len() {
            let (size, field_align) = fields[i];
            if field_align == align {
                offset = (offset + align - 1) & !(align - 1);
                offset += size;
            }
            i += 1;
        }
        ac += 1;
    }
    offset
}

// ---------------------------------------------------------------------------
// parse_format - parse a format string into field descriptors
// ---------------------------------------------------------------------------

/// Parse a record format string into a list of field descriptors.
///
/// Format: space-separated tokens, each starting with `%`. Syntax:
/// `%type` or `%type:name`. Valid types: `u8 u16 u32 u64 i8 i16 i32 i64
/// f32 f64 s`. `%s` (variable-length bytes) may appear any number of
/// times at any position; each one occupies a `u16` offset slot in the
/// fixed area pointing into the variable area. Field names must be
/// identifiers (`[a-zA-Z_][a-zA-Z0-9_]*`) and unique (case-insensitive).
///
/// A `?` suffix on the type marks the field optional (`%u32?:status`);
/// any type except `%t` may be optional. Optional fields keep their
/// fixed-area slot and get a presence bit in a bitmap appended after
/// the packed fixed area.
///
/// Fields are packed for minimal padding: fixed-size fields are laid out
/// in descending alignment order, with `%s` always last. The returned
/// descriptors preserve the original declaration order - only the byte
/// offsets reflect the optimized layout.
///
/// The layout this computes is part of the binary contract, so a change
/// here needs a [`FORMAT_VERSION`](crate::format::FORMAT_VERSION) bump
/// like one in `format.rs` would.
pub fn parse_format(format: &str) -> Result<Vec<FieldDescriptor>, String> {
    if format.is_empty() {
        return Err("empty format string".to_string());
    }
    if let Some(pos) = format
        .bytes()
        .position(|b| b.is_ascii_whitespace() && b != b' ')
    {
        return Err(format!(
            "non-canonical whitespace at byte {pos}: only a single ASCII space (0x20) is permitted between fields"
        ));
    }
    let tokens: Vec<&str> = format.split(' ').collect();
    if let Some(idx) = tokens.iter().position(|t| t.is_empty()) {
        return Err(format!(
            "non-canonical whitespace: leading, trailing, or repeated space (empty token at index {idx})"
        ));
    }

    // First pass: validate and collect parsed fields (without offsets).
    let mut parsed: Vec<(usize, FieldType, String, bool)> = Vec::with_capacity(tokens.len());
    let mut seen_names: HashSet<String> = HashSet::new();

    for (i, token) in tokens.iter().enumerate() {
        let token = token
            .strip_prefix('%')
            .ok_or_else(|| format!("field {i}: expected '%' prefix, got {token:?}"))?;

        let (type_str, name) = match token.split_once(':') {
            Some((t, n)) => (t, Some(n)),
            None => (token, None),
        };

        let (type_str, optional) = match type_str.strip_suffix('?') {
            Some(t) => (t, true),
            None => (type_str, false),
        };

        let field_type = if let Some(inner) = type_str
            .strip_prefix("enum(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let variants: Vec<String> = inner
                .split(',')
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .collect();
            if variants.is_empty() {
                return Err(format!("field {i}: enum must have at least one variant"));
            }
            // Variant identifiers are query tokens, matched
            // case-insensitively, so a case-insensitive collision would
            // resolve to both variants and silently widen every query
            // naming it.
            let mut seen_variants: HashSet<String> = HashSet::new();
            for v in &variants {
                if !seen_variants.insert(v.to_ascii_lowercase()) {
                    return Err(format!(
                        "field {i}: duplicate enum variant {v:?} (case-insensitive)"
                    ));
                }
            }
            FieldType::Enum(variants)
        } else {
            FieldType::from_specifier(type_str)
                .ok_or_else(|| format!("field {i}: unknown type specifier {type_str:?}"))?
        };

        if optional && field_type == FieldType::Text {
            return Err(format!("field {i}: %t (text) may not be optional"));
        }

        let Some(name) = name else {
            return Err(format!(
                "field {i}: missing field name (expected %<type>:<name>)"
            ));
        };
        if !is_identifier(name) {
            return Err(format!(
                "field {i}: invalid field name {name:?} (must be an identifier)"
            ));
        }
        let key = name.to_ascii_lowercase();
        if !seen_names.insert(key) {
            return Err(format!(
                "field {i}: duplicate field name {name:?} (case-insensitive)"
            ));
        }

        parsed.push((i, field_type, name.to_string(), optional));
    }

    // Validate %t constraint: if present, must be the sole field.
    let has_text = parsed.iter().any(|(_, ft, _, _)| *ft == FieldType::Text);
    if has_text && parsed.len() > 1 {
        return Err("%t (text) must be the only field in the format".to_string());
    }

    // For %t, return a single descriptor with no packing. Its one-byte
    // truncation bitmap leads the payload, so the text header starts at
    // offset 1.
    if has_text {
        let (_, field_type, name, _) = parsed.into_iter().next().unwrap();
        return Ok(vec![FieldDescriptor {
            offset: TEXT_HEADER_OFFSET as u16,
            field_type,
            name,
            doc: None,
            presence: None,
            truncation: Some(PayloadBit {
                byte_offset: 0,
                mask: 1,
            }),
            default_spec: None,
            variant_texts: Vec::new(),
            variant_docs: Vec::new(),
            prefix: false,
        }]);
    }

    // Second pass: assign offsets using optimal packing.
    // Sort fixed-size fields by descending alignment (largest first) to
    // minimise padding. %s (if present) is always placed last.
    let mut layout_order: Vec<usize> = (0..parsed.len()).collect();
    layout_order.sort_by(|&a, &b| {
        let (_, ta, _, _) = &parsed[a];
        let (_, tb, _, _) = &parsed[b];
        tb.alignment().cmp(&ta.alignment())
    });

    let mut offsets = vec![0u16; parsed.len()];
    let mut offset: usize = 0;

    for &idx in &layout_order {
        let (_, field_type, _, _) = &parsed[idx];
        let align = field_type.alignment();
        let pre_align = offset;
        offset = (offset + align - 1) & !(align - 1);
        // No-gap invariant: the descending-alignment sort must
        // pack fields with no internal padding, because writers
        // (both the Rust rusty_vessel_record! macro and the C-emit codegen's
        // Shape::Fixed / HasStr paths) issue one memcpy per field
        // at its parsed offset and rely on every byte in the
        // fixed area being covered by some field. A padding
        // insertion here means a future FieldType has
        // `size % alignment != 0` -- such a type would silently
        // leak prior slab residue into the gap bytes of every
        // emitted record. Hard assert (not debug_assert): cheap
        // (one comparison per field, runs once at type
        // registration) and we want this to fire in production
        // too, not just in CI.
        assert_eq!(
            pre_align, offset,
            "parse_format: padding inserted before field {idx} ({field_type:?}); \
             alignment-descending packing requires each FieldType to satisfy \
             size % alignment == 0",
        );
        offsets[idx] =
            u16::try_from(offset).map_err(|_| format!("field {idx}: offset exceeds u16::MAX"))?;
        offset += field_type.size();
    }

    // Presence bitmap for optional fields, appended after the packed
    // fixed area (align-1, so the no-gap invariant is unaffected).
    let n_optional = parsed.iter().filter(|(_, _, _, opt)| *opt).count();
    let bitmap_offset = offset;
    if n_optional > 0 {
        let bitmap_end = bitmap_offset + n_optional.div_ceil(8);
        u16::try_from(bitmap_end - 1)
            .map_err(|_| "presence bitmap offset exceeds u16::MAX".to_string())?;
    }

    // Truncation bitmap for variable-length fields, appended after the
    // presence bitmap on the same terms.
    let n_var = parsed
        .iter()
        .filter(|(_, ft, _, _)| *ft == FieldType::Str)
        .count();
    let trunc_offset = bitmap_offset + n_optional.div_ceil(8);
    if n_var > 0 {
        let trunc_end = trunc_offset + n_var.div_ceil(8);
        u16::try_from(trunc_end - 1)
            .map_err(|_| "truncation bitmap offset exceeds u16::MAX".to_string())?;
    }

    // Build descriptors in original declaration order; optional and
    // variable-length fields take consecutive bits in their respective
    // bitmaps, in declaration order.
    let mut opt_pos: usize = 0;
    let mut var_pos: usize = 0;
    let fields = parsed
        .into_iter()
        .enumerate()
        .map(|(i, (_, field_type, name, optional))| {
            let presence = optional.then(|| {
                let bit = PayloadBit {
                    byte_offset: (bitmap_offset + opt_pos / 8) as u16,
                    mask: 1 << (opt_pos % 8),
                };
                opt_pos += 1;
                bit
            });
            let truncation = (field_type == FieldType::Str).then(|| {
                let bit = PayloadBit {
                    byte_offset: (trunc_offset + var_pos / 8) as u16,
                    mask: 1 << (var_pos % 8),
                };
                var_pos += 1;
                bit
            });
            FieldDescriptor {
                offset: offsets[i],
                field_type,
                name,
                doc: None,
                presence,
                truncation,
                default_spec: None,
                variant_texts: Vec::new(),
                variant_docs: Vec::new(),
                prefix: false,
            }
        })
        .collect();

    Ok(fields)
}

/// Byte range `(offset, len)` of the presence bitmap, or `None` when the
/// record has no optional fields.
pub fn presence_bitmap_region(fields: &[FieldDescriptor]) -> Option<(usize, usize)> {
    let offset = fields
        .iter()
        .filter_map(|f| f.presence)
        .map(|bit| bit.byte_offset as usize)
        .min()?;
    let n_optional = fields.iter().filter(|f| f.is_optional()).count();
    Some((offset, n_optional.div_ceil(8)))
}

/// Byte range `(offset, len)` of the truncation bitmap, or `None` when
/// the record has no variable-length fields. The region the write side
/// zeroes and the read side scans for a whole-record verdict; the
/// per-field question goes through
/// [`FieldDescriptor::is_truncated`] instead.
pub fn truncation_bitmap_region(fields: &[FieldDescriptor]) -> Option<(usize, usize)> {
    let offset = fields
        .iter()
        .filter_map(|f| f.truncation)
        .map(|bit| bit.byte_offset as usize)
        .min()?;
    let n_var = fields.iter().filter(|f| f.can_truncate()).count();
    Some((offset, n_var.div_ceil(8)))
}

/// Total fixed-area size in bytes, including both bitmaps. The bitmaps
/// are appended in turn after the packed fields, so the last region
/// present ends the area.
pub fn fixed_area_size(fields: &[FieldDescriptor]) -> usize {
    let region_end = truncation_bitmap_region(fields)
        .or_else(|| presence_bitmap_region(fields))
        .map(|(offset, len)| offset + len);
    match region_end {
        Some(end) => end,
        None => fields
            .iter()
            .map(|f| f.offset as usize + f.field_type.size())
            .max()
            .unwrap_or(0),
    }
}

/// A record's remaining room for variable-length field content, walked
/// once per field in declaration order.
///
/// This is the whole truncation policy, and the C emitter reproduces it
/// verbatim - a change here is a change to what generated writers do.
///
/// Every present variable-length field is owed its two-byte length
/// prefix up front, an empty string block costing exactly that, so a
/// field only ever competes for the surplus above that floor. Grants are
/// first come, first served: a long early field may starve later ones
/// down to empty, which is cheaper than a fair split and no less
/// arbitrary.
pub struct VarBudget {
    room: usize,
}

impl VarBudget {
    /// The room left for content once `fixed` bytes of fixed area and a
    /// length prefix for each of `present` variable-length fields are
    /// paid for.
    ///
    /// `None` when `budget` cannot cover even that: a record no amount
    /// of truncation could fit, and so one to reject rather than write.
    pub fn new(budget: usize, fixed: usize, present: usize) -> Option<Self> {
        let floor = fixed.checked_add(present.checked_mul(2)?)?;
        Some(VarBudget {
            room: budget.checked_sub(floor)?,
        })
    }

    /// Grant one field's content, returning the length it may write and
    /// whether that cut it short.
    ///
    /// Grants stay even so that every block - two bytes of length prefix
    /// plus the grant - stays even too, which is what keeps the variable
    /// area's own padding rule intact.
    pub fn grant(&mut self, len: usize) -> (usize, bool) {
        let want = (len + 1) & !1;
        let granted = want.min(self.room & !1);
        self.room -= granted;
        (len.min(granted), len > granted)
    }

    /// Room left for further grants.
    pub fn remaining(&self) -> usize {
        self.room
    }
}

/// Reject a per-variant display text that collides with another variant's
/// text byte-exactly, or with any variant's identifier case-insensitively.
///
/// The two namespaces get the collision rule their own matching rule
/// implies. Identifiers are query tokens matched case-insensitively, so a
/// text that case-folds onto one is genuinely ambiguous. Texts are what a
/// reader sees rendered and copies back into a query, matched exact-first
/// by the query compiler, so two texts differing only in case name
/// distinct variants and are allowed. That lets letter case itself carry
/// meaning, which a single-character display has little else to work with:
/// `U` for a decompression whose output is kept against `u` for one whose
/// output is discarded.
///
/// A byte-exact text collision stays rejected on both counts: the token
/// would match several variants, and `read_enum` returns the text, so two
/// distinct stored discriminants would become one indistinguishable string
/// in output while the wire still separates them.
///
/// This asymmetry also keeps the exact-first tie-break confined to the text
/// namespace. A token can fold onto at most one identifier (`parse_format`
/// rejects case-insensitive identifier duplicates) and cannot fold onto an
/// identifier and a text at once, so the two namespaces never compete.
///
/// A text equal to *its own* identifier is not a collision - it declares
/// nothing new, and the query and diagnostic paths already treat it as
/// "no distinct text".
///
/// `variant_texts` is index-aligned with `variants`; a shorter or absent
/// entry means no text was declared. Returns the offending text on failure.
/// Called at registration for every producer path, and by codegen at load
/// time so a bad schema fails the build that produced it.
/// Collect the indices of variants whose identifier OR display text names
/// `name`: byte-exactly if any does, otherwise ASCII case-insensitively.
///
/// The two passes serve the two ways a reader arrives at a token. A display
/// text is copied off a rendered line, so it must mean the variant it was
/// copied from even when another variant's text differs only in case -
/// which is why the exact pass runs first. A token typed from memory with
/// the wrong case has no exact match and folds, so `gzip` and `GZIP` still
/// name the same variant.
///
/// Ambiguity is not resolved: when several texts fold onto `name` and none
/// equals it (texts `Ab` and `aB`, token `AB`), the fold pass is discarded
/// and the result is empty, leaving the caller to report an unrecognised
/// token rather than guess.
///
/// [`check_variant_texts`] keeps the exact pass to at most one index; the
/// result stays a `Vec` because the query compiler feeds it into a value
/// set that its regex path genuinely fills with several.
///
/// The counterpart to `check_variant_texts`: that decides which texts a
/// schema may declare, this decides which variant a token names, and the
/// two only agree because they sit together.
pub fn enum_variants_named(
    variants: &[String],
    variant_texts: &[Option<String>],
    name: &str,
) -> Vec<u8> {
    let text_of = |i: usize| variant_texts.get(i).and_then(|o| o.as_deref());
    let matching = |eq: &dyn Fn(&str) -> bool| -> Vec<u8> {
        variants
            .iter()
            .enumerate()
            .filter(|(i, v)| eq(v) || text_of(*i).is_some_and(eq))
            .map(|(i, _)| i as u8)
            .collect()
    };

    let exact = matching(&|s: &str| s == name);
    if !exact.is_empty() {
        return exact;
    }
    let folded = matching(&|s: &str| s.eq_ignore_ascii_case(name));
    if folded.len() == 1 {
        folded
    } else {
        Vec::new()
    }
}

pub fn check_variant_texts(
    variants: &[String],
    variant_texts: &[Option<String>],
) -> Result<(), String> {
    let identifiers: HashSet<String> = variants.iter().map(|v| v.to_ascii_lowercase()).collect();
    let mut texts: HashSet<&str> = HashSet::new();
    for (i, variant) in variants.iter().enumerate() {
        let Some(text) = variant_texts.get(i).and_then(|o| o.as_deref()) else {
            continue;
        };
        if text.eq_ignore_ascii_case(variant) {
            continue;
        }
        if identifiers.contains(&text.to_ascii_lowercase()) || !texts.insert(text) {
            return Err(text.to_string());
        }
    }
    Ok(())
}

/// Check if a string is a valid identifier: `[a-zA-Z_][a-zA-Z0-9_]*`.
/// Used for field names in `parse_format`; record names take the wider
/// `is_record_name`. The invariant is "register only what the query
/// grammar can parse".
pub(crate) fn is_identifier(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut chars = s.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Check if a string is a valid record name: `[a-zA-Z_][a-zA-Z0-9_.]*`,
/// an identifier that may also contain dots after its first character.
///
/// The dot is purely a naming convention for grouping related records
/// (`http.req`, `http.resp`, `resp.2xx`); the registry treats the whole
/// string as the name and nothing interprets the hierarchy. It is
/// excluded from the first position only so that a name never reads as
/// a glob suffix (`*.error`). This is the rule the query grammar's tag
/// pattern accepts; codegen derives its C symbols from the name by
/// replacing each dot with an underscore.
pub fn is_record_name(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

// ---------------------------------------------------------------------------
// Display format - parsing, defaults, and rendering
// ---------------------------------------------------------------------------

/// Generate default display segments for a record type.
/// Fields -> space-separated with default formatting; no fields -> raw hex.
/// Records with optional fields use `DefaultFields` so absent fields are
/// omitted together with their separator.
pub fn default_display_segments(fields: &[FieldDescriptor]) -> Vec<DisplaySegment> {
    if fields.is_empty() {
        return vec![DisplaySegment::RawHex];
    }
    if fields.iter().any(|f| f.is_optional()) {
        return vec![DisplaySegment::DefaultFields];
    }
    let mut segments = Vec::with_capacity(fields.len() * 2);
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            segments.push(DisplaySegment::Literal(default_separator(&fields[i - 1])));
        }
        let spec = field.default_spec.clone().unwrap_or(Specifier::Default);
        segments.push(DisplaySegment::Field(i, spec));
    }
    segments
}

/// The separator the default display writes between `prev` and whatever
/// field follows it. A prefix field is followed by `": "` so the record
/// reads `Host: example.com`; every other field by a plain space.
///
/// Keeping the colon in the separator rather than in the prefix field's
/// own rendering means a trailing prefix field grows no dangling colon,
/// an absent optional drops its colon along with the field, and an
/// explicit `{field}` reference in a custom display stays untouched.
pub fn default_separator(prev: &FieldDescriptor) -> String {
    if prev.prefix { ": " } else { " " }.to_string()
}

/// Parse a display format string into compiled segments.
///
/// Syntax: literal text with `{ref}` or `{ref:spec}` field references.
/// `ref` is a field index (0-based) or field name. `{{` and `}}` produce
/// literal braces.
///
/// `{? ... ?}` is a conditional group, rendered only while the optional
/// fields referenced at its own level are all present, so the literal
/// text inside it disappears together with them: `"{host}{? via
/// {proxy}?}"`. `{?name: ... ?}` conditions on one named optional field
/// instead of the inferred set, and `{!name: ... !}` on that field being
/// absent. Groups nest, and a nested group's references belong to its own
/// condition rather than the parent's.
///
/// A group's terminator mirrors its opener, so the sigil pairs read as
/// two-character delimiters and `}}` keeps escaping a literal brace at
/// any depth. Any other `?`/`!` inside a group is literal text; only the
/// group's own sigil immediately before a `}` closes it. A group
/// therefore cannot hold its own terminator sequence, the one literal
/// with no single-group spelling; two groups on the same condition render
/// it, as in `"{?f: x??}{?f:}}?}"`.
pub fn parse_display_format(
    format: &str,
    fields: &[FieldDescriptor],
) -> Result<Vec<DisplaySegment>, String> {
    let mut chars = format.chars().peekable();
    parse_segments(&mut chars, fields, None)
}

/// Parse segments until the format string ends or, inside a conditional
/// group, until the mirrored terminator named by `close` (`Some('?')` for
/// a `{?` group, `Some('!')` for a `{!` one).
fn parse_segments(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    fields: &[FieldDescriptor],
    close: Option<char>,
) -> Result<Vec<DisplaySegment>, String> {
    let mut segments = Vec::new();
    let mut literal = String::new();
    fn flush(literal: &mut String, segments: &mut Vec<DisplaySegment>) {
        if !literal.is_empty() {
            segments.push(DisplaySegment::Literal(std::mem::take(literal)));
        }
    }

    while let Some(ch) = chars.next() {
        match ch {
            '{' => match chars.peek() {
                Some('{') => {
                    chars.next();
                    literal.push('{');
                }
                Some(&sigil @ ('?' | '!')) => {
                    chars.next();
                    flush(&mut literal, &mut segments);
                    segments.push(parse_group(chars, fields, sigil == '!')?);
                }
                _ => {
                    flush(&mut literal, &mut segments);
                    // Collect until '}'
                    let mut ref_str = String::new();
                    loop {
                        match chars.next() {
                            Some('}') => break,
                            Some(c) => ref_str.push(c),
                            None => return Err("unclosed '{' in display format".to_string()),
                        }
                    }
                    let segment = parse_field_ref(&ref_str, fields)?;
                    segments.push(segment);
                }
            },
            // The group's own sigil right before a '}' closes it. Every
            // other '?'/'!' falls through to literal text.
            ch if Some(ch) == close && chars.peek() == Some(&'}') => {
                chars.next();
                flush(&mut literal, &mut segments);
                return Ok(segments);
            }
            '}' => {
                if chars.peek() == Some(&'}') {
                    chars.next();
                    literal.push('}');
                } else if let Some(sigil) = close {
                    return Err(format!(
                        "unmatched '}}' in display format: close the conditional group \
                         with '{sigil}}}'"
                    ));
                } else {
                    return Err("unmatched '}' in display format".to_string());
                }
            }
            _ => literal.push(ch),
        }
    }

    if let Some(sigil) = close {
        return Err(format!(
            "unclosed conditional group in display format: expected '{sigil}}}'"
        ));
    }
    flush(&mut literal, &mut segments);
    Ok(segments)
}

/// Parse a conditional group, the `{?`/`{!` sigil already consumed. An
/// identifier immediately after the sigil names the condition field and
/// is terminated by `:`; the inferred form runs straight into its body,
/// which is why that body may not start with a bare identifier. The body
/// runs to the terminator mirroring the opening sigil.
fn parse_group(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    fields: &[FieldDescriptor],
    negate: bool,
) -> Result<DisplaySegment, String> {
    let mut name = String::new();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_alphanumeric() || c == '_' {
            name.push(c);
            chars.next();
        } else {
            break;
        }
    }

    let sigil = if negate { '!' } else { '?' };
    let named = if name.is_empty() {
        if negate {
            return Err("'{!' needs a condition field name, as in \"{!field: text!}\"".to_string());
        }
        None
    } else {
        if chars.next() != Some(':') {
            return Err(format!(
                "expected ':' after the condition field name {name:?}: an inferred \
                 group's body may not start with an identifier"
            ));
        }
        let idx = resolve_field_ref(&name, fields)?;
        if !fields[idx].is_optional() {
            return Err(format!(
                "condition field {name:?} is not optional, so the group would never vary"
            ));
        }
        Some(idx)
    };

    let segments = parse_segments(chars, fields, Some(sigil))?;
    if segments.is_empty() {
        return Err("empty conditional group in display format".to_string());
    }

    let cond = match named {
        Some(idx) if negate => GroupCond::Absent(idx),
        Some(idx) => GroupCond::All(vec![idx]),
        None => {
            let refs = group_condition_refs(&segments, fields);
            if refs.is_empty() {
                return Err(
                    "conditional group references no optional field: name the condition \
                     field as in \"{?field: text?}\""
                        .to_string(),
                );
            }
            GroupCond::All(refs)
        }
    };
    Ok(DisplaySegment::Group(cond, segments))
}

/// The optional fields an inferred group's condition rests on: those
/// referenced at the group's own level. A nested group carries its own
/// condition, so its references stay out of the parent's.
fn group_condition_refs(segments: &[DisplaySegment], fields: &[FieldDescriptor]) -> Vec<usize> {
    let mut refs = Vec::new();
    for segment in segments {
        if let DisplaySegment::Field(idx, _) = segment
            && fields[*idx].is_optional()
            && !refs.contains(idx)
        {
            refs.push(*idx);
        }
    }
    refs
}

/// Evaluate a group's condition against a presence predicate. Shared by
/// the runtime renderer, which reads the record's presence bitmap, and
/// the legacy C emitter, which enumerates presence combinations at build
/// time.
pub fn group_condition_met(cond: &GroupCond, present: impl Fn(usize) -> bool) -> bool {
    match cond {
        GroupCond::All(idxs) => idxs.iter().all(|&idx| present(idx)),
        GroupCond::Absent(idx) => !present(*idx),
    }
}

/// Index of the field named `name` in `fields`, compared ASCII
/// case-insensitively, as a query names a field. [`parse_format`]
/// rejects names that differ only in case, so at most one matches.
pub(crate) fn field_position(fields: &[FieldDescriptor], name: &str) -> Option<usize> {
    fields
        .iter()
        .position(|f| f.name.eq_ignore_ascii_case(name))
}

/// Resolve a field reference - a 0-based index or a case-insensitive
/// field name - to its index.
fn resolve_field_ref(ref_part: &str, fields: &[FieldDescriptor]) -> Result<usize, String> {
    if let Ok(i) = ref_part.parse::<usize>() {
        if i >= fields.len() {
            return Err(format!(
                "field index {i} out of range (0..{})",
                fields.len()
            ));
        }
        return Ok(i);
    }
    field_position(fields, ref_part).ok_or_else(|| format!("unknown field name {ref_part:?}"))
}

fn parse_field_ref(s: &str, fields: &[FieldDescriptor]) -> Result<DisplaySegment, String> {
    let (ref_part, spec_part) = match s.split_once(':') {
        Some((r, s)) => (r, Some(s)),
        None => (s, None),
    };

    let idx = resolve_field_ref(ref_part, fields)?;
    let field_type = &fields[idx].field_type;
    // No colon: defer to the field's declared default. Colon with an
    // empty body (`{f:}`): force the plain type default, overriding the
    // field default. Otherwise: the explicit specifier wins.
    let specifier = match spec_part {
        None => fields[idx]
            .default_spec
            .clone()
            .unwrap_or(Specifier::Default),
        Some("") => Specifier::Default,
        Some(spec) => parse_specifier(spec, field_type)?,
    };

    Ok(DisplaySegment::Field(idx, specifier))
}

pub fn parse_specifier(spec: &str, field_type: &FieldType) -> Result<Specifier, String> {
    let is_int = matches!(
        field_type,
        FieldType::U8
            | FieldType::U16
            | FieldType::U32
            | FieldType::U64
            | FieldType::I8
            | FieldType::I16
            | FieldType::I32
            | FieldType::I64
    );
    let is_enum = matches!(field_type, FieldType::Enum(_));
    let is_float = matches!(field_type, FieldType::F32 | FieldType::F64);
    // The two byte-payload types take the same specifiers: both hold bytes
    // whose encoding the schema never promised, so both want the same
    // questions asked of them.
    let is_bytes = matches!(field_type, FieldType::Str | FieldType::Text);
    let is_ip = *field_type == FieldType::IpAddr;
    let is_ts = *field_type == FieldType::Timestamp;

    match spec {
        "d" if is_int || is_enum => Ok(Specifier::Decimal),
        "x" if is_int || is_bytes || is_enum || is_ip => Ok(Specifier::Hex),
        "X" if is_int || is_bytes || is_enum => Ok(Specifier::HexUpper),
        "o" if is_int || is_enum => Ok(Specifier::Octal),
        "b" if is_int || is_enum => Ok(Specifier::Binary),
        "i" if is_enum => Ok(Specifier::Identifier),
        "a" if is_bytes => Ok(Specifier::Ascii),
        "s" if is_bytes => Ok(Specifier::Utf8),
        s if s.starts_with('.') && (is_float || is_ts) => {
            let digits = &s[1..];
            let n: u8 = digits
                .parse()
                .map_err(|_| format!("invalid precision {s:?}"))?;
            Ok(Specifier::Precision(n))
        }
        _ => Err(format!(
            "invalid specifier {spec:?} for field type {field_type:?}"
        )),
    }
}

/// Render a record's data using compiled display segments.
pub fn render_display<W: fmt::Write + ?Sized>(
    segments: &[DisplaySegment],
    data: &[u8],
    fields: &[FieldDescriptor],
    f: &mut W,
) -> fmt::Result {
    for segment in segments {
        match segment {
            DisplaySegment::Literal(s) => f.write_str(s)?,
            DisplaySegment::RawHex => {
                // Space-separated, so it cannot share write_hex - but it
                // renders a whole payload and wants the same nibble table.
                for (i, &byte) in data.iter().enumerate() {
                    if i > 0 {
                        f.write_str(" ")?;
                    }
                    write_hex_byte(byte, f)?;
                }
            }
            DisplaySegment::Field(idx, spec) => {
                render_field(&fields[*idx], spec, data, f)?;
            }
            DisplaySegment::DefaultFields => {
                // Separator is chosen by the field just written, so an
                // absent optional carries its own separator away with it.
                let mut prev: Option<&FieldDescriptor> = None;
                for field in fields {
                    // Treat presence-check failures as present so the
                    // field renderer reports `<error>`.
                    if !field.is_present(data).unwrap_or(true) {
                        continue;
                    }
                    if let Some(prev) = prev {
                        f.write_str(&default_separator(prev))?;
                    }
                    prev = Some(field);
                    let spec = field.default_spec.as_ref().unwrap_or(&Specifier::Default);
                    render_field(field, spec, data, f)?;
                }
            }
            DisplaySegment::Group(cond, inner) => {
                // Presence-check failures count as present, like
                // DefaultFields, so the field renderer reports `<error>`
                // rather than the group vanishing on corrupt data.
                let present = |idx: usize| fields[idx].is_present(data).unwrap_or(true);
                if group_condition_met(cond, present) {
                    render_display(inner, data, fields, f)?;
                }
            }
        }
    }
    Ok(())
}

/// One field of a record rendered under a specifier. Made by
/// [`FieldDescriptor::display`].
pub struct FieldDisplay<'a> {
    field: &'a FieldDescriptor,
    data: &'a [u8],
    spec: &'a Specifier,
}

impl fmt::Display for FieldDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        render_field(self.field, self.spec, self.data, f)
    }
}

/// [`fmt::Write`] onto the end of a byte buffer. Made by
/// [`FieldDescriptor::render_into`].
struct ByteSink<'a>(&'a mut Vec<u8>);

impl fmt::Write for ByteSink<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

fn render_field<W: fmt::Write + ?Sized>(
    field: &FieldDescriptor,
    spec: &Specifier,
    data: &[u8],
    f: &mut W,
) -> fmt::Result {
    match &field.field_type {
        FieldType::U8 => render_int(field.read_u8(data), spec, f),
        FieldType::U16 => render_int(field.read_u16(data), spec, f),
        FieldType::U32 => render_int(field.read_u32(data), spec, f),
        FieldType::U64 => render_int(field.read_u64(data), spec, f),
        FieldType::I8 => render_int(field.read_i8(data), spec, f),
        FieldType::I16 => render_int(field.read_i16(data), spec, f),
        FieldType::I32 => render_int(field.read_i32(data), spec, f),
        FieldType::I64 => render_int(field.read_i64(data), spec, f),
        FieldType::F32 => render_float(field.read_f32(data), spec, f),
        FieldType::F64 => render_float(field.read_f64(data), spec, f),
        FieldType::Str => {
            render_str(field.read_str(data), spec, f)?;
            render_truncation_mark(field, data, f)
        }
        FieldType::Enum(variants) => render_enum(field, variants, spec, data, f),
        FieldType::IpAddr => render_ip(field, spec, data, f),
        FieldType::Timestamp => render_ts(field, spec, data, f),
        FieldType::Text => {
            // The truncation and prefix/delimiter header bytes are
            // structure, so specifiers act on the content after them.
            match field.read_text_full(data) {
                Ok(bytes) => render_bytes(bytes, spec, f)?,
                Err(_) => return f.write_str("<error>"),
            }
            render_truncation_mark(field, data, f)
        }
    }
}

/// Marker appended to a value the writer had to cut short. Payload bytes
/// are escaped on the way out, so no record content can render as this
/// character and be mistaken for it.
pub const TRUNCATION_MARK: &str = "\u{2026}";

/// Append [`TRUNCATION_MARK`] when this field's value was cut short. The
/// mark follows what survived rather than standing in for what was lost,
/// which is why it appends instead of replacing.
fn render_truncation_mark<W: fmt::Write + ?Sized>(
    field: &FieldDescriptor,
    data: &[u8],
    f: &mut W,
) -> fmt::Result {
    if matches!(field.is_truncated(data), Ok(true)) {
        f.write_str(TRUNCATION_MARK)?;
    }
    Ok(())
}

fn render_ip<W: fmt::Write + ?Sized>(
    field: &FieldDescriptor,
    spec: &Specifier,
    data: &[u8],
    f: &mut W,
) -> fmt::Result {
    match spec {
        Specifier::Hex => {
            // Raw hex bytes; bypasses read_ip so it must check presence
            // itself.
            match field.is_present(data) {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(_) => return f.write_str("<error>"),
            }
            let offset = field.offset as usize;
            if data.len() < offset + 16 {
                return f.write_str("<error>");
            }
            write_hex(&data[offset..offset + 16], f)
        }
        _ => {
            // Default: render as human-readable IP
            match field.read_ip(data) {
                Ok(std::net::IpAddr::V4(v4)) => write_ipv4(v4, f),
                Ok(std::net::IpAddr::V6(v6)) => write_ipv6(v6, f),
                Err(FieldError::Absent) => Ok(()),
                Err(_) => f.write_str("<error>"),
            }
        }
    }
}

/// Write `addr` as [`std::net::Ipv4Addr`]'s `Display` does.
fn write_ipv4<W: fmt::Write + ?Sized>(addr: std::net::Ipv4Addr, f: &mut W) -> fmt::Result {
    let [a, b, c, d] = addr.octets();
    a.write_decimal(f)?;
    for octet in [b, c, d] {
        f.write_str(".")?;
        octet.write_decimal(f)?;
    }
    Ok(())
}

/// Write `addr` as [`std::net::Ipv6Addr`]'s `Display` does: groups in
/// lowercase hex without leading zeros, the first longest run of two or
/// more zero groups as `::`, and an IPv4-mapped address as
/// `::ffff:a.b.c.d`.
fn write_ipv6<W: fmt::Write + ?Sized>(addr: std::net::Ipv6Addr, f: &mut W) -> fmt::Result {
    if let Some(v4) = addr.to_ipv4_mapped() {
        f.write_str("::ffff:")?;
        return write_ipv4(v4, f);
    }
    let groups = addr.segments();
    let (mut run_start, mut run_len, mut start) = (0, 0, 0);
    for (i, &group) in groups.iter().enumerate() {
        if group != 0 {
            start = i + 1;
        } else if i + 1 - start > run_len {
            (run_start, run_len) = (start, i + 1 - start);
        }
    }
    let compressed = if run_len > 1 {
        run_start..run_start + run_len
    } else {
        0..0
    };

    // Eight groups of four digits and seven colons.
    let mut buf = [0u8; 39];
    let mut len = 0;
    let mut push = |bytes: &[u8]| {
        buf[len..len + bytes.len()].copy_from_slice(bytes);
        len += bytes.len();
    };
    for (i, &group) in groups.iter().enumerate() {
        if compressed.contains(&i) {
            if i == compressed.start {
                push(b"::");
            }
            continue;
        }
        if i > 0 && i != compressed.end {
            push(b":");
        }
        let [hi, lo] = group.to_be_bytes();
        let (hi, lo) = (hex_pair(hi).as_bytes(), hex_pair(lo).as_bytes());
        let digits = [hi[0], hi[1], lo[0], lo[1]];
        let lead = match group {
            0x1000.. => 0,
            0x100.. => 1,
            0x10.. => 2,
            _ => 3,
        };
        push(&digits[lead..]);
    }
    // SAFETY: `buf[..len]` holds only hex digits from HEX_PAIRS and
    // colons, all ASCII, so it is valid UTF-8.
    f.write_str(unsafe { str::from_utf8_unchecked(&buf[..len]) })
}

fn render_ts<W: fmt::Write + ?Sized>(
    field: &FieldDescriptor,
    spec: &Specifier,
    data: &[u8],
    f: &mut W,
) -> fmt::Result {
    let us = match field.read_ts(data) {
        Ok(us) => us,
        Err(FieldError::Absent) => return Ok(()),
        Err(_) => return f.write_str("<error>"),
    };
    match spec {
        Specifier::Precision(n) => render_ts_seconds(us, *n, f),
        // Default / Unknown -> ISO 8601 UTC at full resolution
        _ => write!(f, "{}", crate::render::time::AbsoluteMicros(us)),
    }
}

/// Render epoch microseconds as epoch seconds with `n` fraction digits,
/// in integer arithmetic (round half away from zero) so the output is
/// exact at storage resolution.
fn render_ts_seconds<W: fmt::Write + ?Sized>(us: i64, n: u8, f: &mut W) -> fmt::Result {
    if us < 0 {
        f.write_str("-")?;
    }
    let abs = us.unsigned_abs();
    if n == 0 {
        return ((abs + 500_000) / 1_000_000).write_decimal(f);
    }
    if u32::from(n) >= 6 {
        (abs / 1_000_000).write_decimal(f)?;
        f.write_str(".")?;
        write_zero_padded(abs % 1_000_000, 6, f)?;
        for _ in 6..n {
            f.write_str("0")?;
        }
        return Ok(());
    }
    let scale = 10u64.pow(6 - u32::from(n));
    let total = (abs + scale / 2) / scale;
    let digits = 10u64.pow(u32::from(n));
    (total / digits).write_decimal(f)?;
    f.write_str(".")?;
    write_zero_padded(total % digits, usize::from(n), f)
}

/// Write `v` in decimal, left-padded with zeros to `width` digits.
fn write_zero_padded<W: fmt::Write + ?Sized>(v: u64, width: usize, f: &mut W) -> fmt::Result {
    let mut buf = core::fmt::NumBuffer::new();
    let digits = v.format_into(&mut buf);
    for _ in digits.len()..width {
        f.write_str("0")?;
    }
    f.write_str(digits)
}

/// An integer the field renderer writes in decimal: formatted into a
/// stack buffer by [`core::fmt::NumBuffer`] and written with one `write_str`,
/// the same digits `{}` gives.
trait Decimal: Copy {
    fn write_decimal<W: fmt::Write + ?Sized>(self, f: &mut W) -> fmt::Result;
}

macro_rules! impl_decimal {
    ($($t:ty),*) => {$(
        impl Decimal for $t {
            fn write_decimal<W: fmt::Write + ?Sized>(self, f: &mut W) -> fmt::Result {
                f.write_str(self.format_into(&mut core::fmt::NumBuffer::new()))
            }
        }
    )*};
}

impl_decimal!(u8, u16, u32, u64, i8, i16, i32, i64);

fn render_int<
    T: Decimal + fmt::LowerHex + fmt::UpperHex + fmt::Octal + fmt::Binary,
    W: fmt::Write + ?Sized,
>(
    value: Result<T, FieldError>,
    spec: &Specifier,
    f: &mut W,
) -> fmt::Result {
    let v = match value {
        Ok(v) => v,
        Err(FieldError::Absent) => return Ok(()),
        Err(_) => return f.write_str("<error>"),
    };
    match spec {
        Specifier::Hex => write!(f, "{v:x}"),
        Specifier::HexUpper => write!(f, "{v:X}"),
        Specifier::Octal => write!(f, "{v:o}"),
        Specifier::Binary => write!(f, "{v:b}"),
        _ => v.write_decimal(f),
    }
}

fn render_float<T: fmt::Display, W: fmt::Write + ?Sized>(
    value: Result<T, FieldError>,
    spec: &Specifier,
    f: &mut W,
) -> fmt::Result {
    let v = match value {
        Ok(v) => v,
        Err(FieldError::Absent) => return Ok(()),
        Err(_) => return f.write_str("<error>"),
    };
    match spec {
        Specifier::Precision(n) => write!(f, "{v:.prec$}", prec = *n as usize),
        _ => write!(f, "{v}"),
    }
}

/// Every byte's two lowercase hex digits, concatenated: byte `n` is the
/// two characters at `2n`.
///
/// Table checked by [`hex_pairs_table_is_correct`].
const HEX_PAIRS: &str = "\
000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\
202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f\
404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f\
606162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f\
808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f\
a0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebf\
c0c1c2c3c4c5c6c7c8c9cacbcccdcecfd0d1d2d3d4d5d6d7d8d9dadbdcdddedf\
e0e1e2e3e4e5e6e7e8e9eaebecedeeeff0f1f2f3f4f5f6f7f8f9fafbfcfdfeff";

/// [`HEX_PAIRS`] in uppercase. A second table rather than case-converting the
/// first, which would need a stack buffer and put back the `from_utf8` call
/// the table exists to avoid.
///
/// Table checked by [`hex_pairs_table_is_correct`].
const HEX_PAIRS_UPPER: &str = "\
000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F\
202122232425262728292A2B2C2D2E2F303132333435363738393A3B3C3D3E3F\
404142434445464748494A4B4C4D4E4F505152535455565758595A5B5C5D5E5F\
606162636465666768696A6B6C6D6E6F707172737475767778797A7B7C7D7E7F\
808182838485868788898A8B8C8D8E8F909192939495969798999A9B9C9D9E9F\
A0A1A2A3A4A5A6A7A8A9AAABACADAEAFB0B1B2B3B4B5B6B7B8B9BABBBCBDBEBF\
C0C1C2C3C4C5C6C7C8C9CACBCCCDCECFD0D1D2D3D4D5D6D7D8D9DADBDCDDDEDF\
E0E1E2E3E4E5E6E7E8E9EAEBECEDEEEFF0F1F2F3F4F5F6F7F8F9FAFBFCFDFEFF";

const _: () = assert!(HEX_PAIRS.len() == 512, "one pair per byte value");
const _: () = assert!(HEX_PAIRS_UPPER.len() == 512, "one pair per byte value");

/// The two lowercase hex digits for one byte.
fn hex_pair(byte: u8) -> &'static str {
    let i = byte as usize * 2;
    &HEX_PAIRS[i..i + 2]
}

/// Write two hex digits for one byte.
fn write_hex_byte<W: fmt::Write + ?Sized>(byte: u8, f: &mut W) -> fmt::Result {
    f.write_str(hex_pair(byte))
}

/// Write `bytes` as concatenated hex, no separator.
fn write_hex<W: fmt::Write + ?Sized>(bytes: &[u8], f: &mut W) -> fmt::Result {
    for &byte in bytes {
        write_hex_byte(byte, f)?;
    }
    Ok(())
}

/// Write `bytes` as concatenated uppercase hex, no separator.
fn write_hex_upper<W: fmt::Write + ?Sized>(bytes: &[u8], f: &mut W) -> fmt::Result {
    for &byte in bytes {
        let i = byte as usize * 2;
        f.write_str(&HEX_PAIRS_UPPER[i..i + 2])?;
    }
    Ok(())
}

/// Write the escape standing in for one byte that must not appear literally.
fn write_byte_escape<W: fmt::Write + ?Sized>(byte: u8, f: &mut W) -> fmt::Result {
    match byte {
        b'\\' => f.write_str(r"\\"),
        b'\n' => f.write_str("\\n"),
        b'\t' => f.write_str("\\t"),
        b'\r' => f.write_str("\\r"),
        _ => {
            f.write_str("\\x")?;
            write_hex_byte(byte, f)
        }
    }
}

/// Write `bytes` as printable ASCII, escaping everything else.
///
/// Runs of printable bytes are written whole, so a field with nothing to
/// escape costs one `write_str`.
fn write_escaped_ascii<W: fmt::Write + ?Sized>(bytes: &[u8], f: &mut W) -> fmt::Result {
    let mut run = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        // A backslash is printable but still breaks the run: it introduces
        // every escape, so it has to be escaped itself.
        if (byte.is_ascii_graphic() || byte == b' ') && byte != b'\\' {
            continue;
        }
        write_ascii_run(&bytes[run..i], f)?;
        run = i + 1;
        write_byte_escape(byte, f)?;
    }
    write_ascii_run(&bytes[run..], f)
}

/// Write `bytes` as text, escaping only what cannot be shown literally: any
/// byte below 0x20, DEL, a backslash, and any byte that is not valid UTF-8.
///
/// The default for byte-payload fields rather than a specifier to opt into,
/// because a schema author cannot promise what a producer will put in a
/// field at runtime.
///
/// Valid text survives intact, which is what separates this from
/// [`Specifier::Ascii`].
fn write_escaped_utf8<W: fmt::Write + ?Sized>(bytes: &[u8], f: &mut W) -> fmt::Result {
    let mut rest = bytes;
    while !rest.is_empty() {
        let (valid, invalid) = match str::from_utf8(rest) {
            Ok(_) => (rest.len(), 0),
            Err(e) => (
                e.valid_up_to(),
                // No length means truncated at the end: the remainder is
                // not going to become valid, so escape all of it.
                e.error_len().unwrap_or(rest.len() - e.valid_up_to()),
            ),
        };
        write_escaped_valid(&rest[..valid], f)?;
        for &byte in &rest[valid..valid + invalid] {
            // Shown as its own byte rather than U+FFFD, which would say
            // only that something was wrong and not what.
            write_byte_escape(byte, f)?;
        }
        rest = &rest[valid + invalid..];
    }
    Ok(())
}

/// Write a slice [`write_escaped_utf8`] has established is valid UTF-8,
/// escaping the ASCII bytes that must not appear literally.
fn write_escaped_valid<W: fmt::Write + ?Sized>(valid: &[u8], f: &mut W) -> fmt::Result {
    let mut run = 0;
    for (i, &byte) in valid.iter().enumerate() {
        if byte >= 0x20 && byte != 0x7f && byte != b'\\' {
            continue;
        }
        write_valid_run(&valid[run..i], f)?;
        run = i + 1;
        write_byte_escape(byte, f)?;
    }
    write_valid_run(&valid[run..], f)
}

/// Write a sub-run of an already-validated UTF-8 slice.
fn write_valid_run<W: fmt::Write + ?Sized>(run: &[u8], f: &mut W) -> fmt::Result {
    if run.is_empty() {
        return Ok(());
    }
    // SAFETY: write_escaped_utf8 validated the enclosing slice, and
    // write_escaped_valid cuts it only at bytes below 0x80, which are always
    // char boundaries - so every sub-run is itself valid UTF-8. Those two are
    // the only callers.
    f.write_str(unsafe { str::from_utf8_unchecked(run) })
}

/// Write a run of bytes that [`write_escaped_ascii`] has already tested is
/// printable ASCII.
///
/// Kept as its own function precisely so the invariant has one place to be
/// stated and one caller to check it against.
fn write_ascii_run<W: fmt::Write + ?Sized>(run: &[u8], f: &mut W) -> fmt::Result {
    if run.is_empty() {
        return Ok(());
    }
    // SAFETY: every byte satisfied `is_ascii_graphic() || b' '` in
    // write_escaped_ascii's loop (backslash additionally excluded, which
    // only narrows the set), so all are below 0x80 and the run is valid
    // UTF-8. This is the only caller.
    f.write_str(unsafe { str::from_utf8_unchecked(run) })
}

/// Render a byte payload under a specifier, shared by `%s` and `%t` so the
/// two byte-payload types cannot answer the same specifier differently.
fn render_bytes<W: fmt::Write + ?Sized>(bytes: &[u8], spec: &Specifier, f: &mut W) -> fmt::Result {
    match spec {
        Specifier::Ascii => write_escaped_ascii(bytes, f),
        Specifier::Hex => write_hex(bytes, f),
        Specifier::HexUpper => write_hex_upper(bytes, f),
        // Default / Utf8 / Unknown. `Utf8` resolves here too rather than
        // keeping a raw path: nothing may select unescaped output, or the
        // floor is only a suggestion.
        _ => write_escaped_utf8(bytes, f),
    }
}

fn render_str<W: fmt::Write + ?Sized>(
    value: Result<&[u8], FieldError>,
    spec: &Specifier,
    f: &mut W,
) -> fmt::Result {
    match value {
        Ok(bytes) => render_bytes(bytes, spec, f),
        Err(FieldError::Absent) => Ok(()),
        Err(_) => f.write_str("<error>"),
    }
}

fn render_enum<W: fmt::Write + ?Sized>(
    field: &FieldDescriptor,
    variants: &[String],
    spec: &Specifier,
    data: &[u8],
    f: &mut W,
) -> fmt::Result {
    let raw = match field.read_u8(data) {
        Ok(raw) => raw,
        Err(FieldError::Absent) => return Ok(()),
        Err(_) => return f.write_str("<error>"),
    };
    match spec {
        Specifier::Default => {
            // Per-variant text override, else identifier, else decimal fallback.
            if let Some(Some(text)) = field.variant_texts.get(raw as usize) {
                f.write_str(text)
            } else {
                match variants.get(raw as usize) {
                    Some(name) => f.write_str(name),
                    None => raw.write_decimal(f),
                }
            }
        }
        // Identifier ignores any text override and shows the variant
        // identifier, falling back to the raw value when out of range.
        Specifier::Identifier => match variants.get(raw as usize) {
            Some(name) => f.write_str(name),
            None => raw.write_decimal(f),
        },
        // Numeric specifiers render the raw u8
        Specifier::Decimal => raw.write_decimal(f),
        Specifier::Hex => write!(f, "{raw:x}"),
        Specifier::HexUpper => write!(f, "{raw:X}"),
        Specifier::Octal => write!(f, "{raw:o}"),
        Specifier::Binary => write!(f, "{raw:b}"),
        _ => raw.write_decimal(f),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // --- parse_format tests ---

    #[test]
    fn parse_single_field() {
        let fields = parse_format("%u32:code").unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].field_type, FieldType::U32);
        assert_eq!(fields[0].offset, 0);
        assert_eq!(fields[0].name, "code");
    }

    #[test]
    fn parse_all_fixed_types() {
        let fields = parse_format(
            "%u8:f0 %u16:f1 %u32:f2 %u64:f3 %i8:f4 %i16:f5 %i32:f6 %i64:f7 %f32:f8 %f64:f9",
        )
        .unwrap();
        assert_eq!(fields.len(), 10);
        assert_eq!(fields[0].field_type, FieldType::U8);
        assert_eq!(fields[9].field_type, FieldType::F64);
    }

    #[test]
    fn parse_with_names() {
        let fields = parse_format("%f32:temperature %u8:flags").unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "temperature");
        assert_eq!(fields[1].name, "flags");
    }

    #[test]
    fn error_missing_field_name() {
        let err = parse_format("%u32:id %u16 %f64:value").unwrap_err();
        assert!(err.contains("field 1"), "{err}");
        assert!(err.contains("missing field name"), "{err}");
    }

    #[test]
    fn error_missing_field_name_sole_field() {
        let err = parse_format("%u32").unwrap_err();
        assert!(err.contains("missing field name"), "{err}");
    }

    #[test]
    fn error_missing_field_name_on_text() {
        // `%t` is not exempt: a text record's field name is what the
        // declarative and macro front-ends agree on.
        let err = parse_format("%t").unwrap_err();
        assert!(err.contains("missing field name"), "{err}");
    }

    #[test]
    fn parse_str_at_end() {
        let fields = parse_format("%u32:f0 %s:f1").unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[1].field_type, FieldType::Str);
    }

    #[test]
    fn parse_str_with_name() {
        let fields = parse_format("%u32:f0 %s:message").unwrap();
        assert_eq!(fields[1].name, "message");
    }

    #[test]
    fn parse_str_only() {
        let fields = parse_format("%s:f0").unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].field_type, FieldType::Str);
        assert_eq!(fields[0].offset, 0);
    }

    #[test]
    fn packing_u8_u32() {
        // Layout (descending alignment): u32@0, u8@4
        let fields = parse_format("%u8:f0 %u32:f1").unwrap();
        assert_eq!(fields[0].offset, 4); // u8 placed after u32
        assert_eq!(fields[1].offset, 0); // u32 at offset 0
    }

    #[test]
    fn packing_u8_u16_u32() {
        // Layout: u32@0, u16@4, u8@6
        let fields = parse_format("%u8:f0 %u16:f1 %u32:f2").unwrap();
        assert_eq!(fields[0].offset, 6); // u8 last among fixed
        assert_eq!(fields[1].offset, 4); // u16 after u32
        assert_eq!(fields[2].offset, 0); // u32 at front
    }

    #[test]
    fn packing_u8_u64() {
        // Layout: u64@0, u8@8
        let fields = parse_format("%u8:f0 %u64:f1").unwrap();
        assert_eq!(fields[0].offset, 8); // u8 after u64
        assert_eq!(fields[1].offset, 0); // u64 at front
    }

    #[test]
    fn packing_f32_u8_f64() {
        // Layout: f64@0, f32@8, u8@12
        let fields = parse_format("%f32:f0 %u8:f1 %f64:f2").unwrap();
        assert_eq!(fields[0].offset, 8); // f32 after f64
        assert_eq!(fields[1].offset, 12); // u8 last among fixed
        assert_eq!(fields[2].offset, 0); // f64 at front
    }

    #[test]
    fn packing_str_after_u8() {
        // Str has size=2, alignment=2; sorted descending: str(2) before u8(1)
        let fields = parse_format("%u8:f0 %s:f1").unwrap();
        assert_eq!(fields[0].offset, 2); // u8 after str slot
        assert_eq!(fields[1].offset, 0); // str u16 slot at front
    }

    #[test]
    fn packing_same_alignment_no_padding() {
        // f64@0, f64@8 - no reordering needed, zero waste
        let fields = parse_format("%f64:f0 %f64:f1").unwrap();
        assert_eq!(fields[0].offset, 0);
        assert_eq!(fields[1].offset, 8);
    }

    #[test]
    fn packing_descending_already_optimal() {
        // f64@0, u32@8, u8@12 - already in descending order
        let fields = parse_format("%f64:f0 %u32:f1 %u8:f2").unwrap();
        assert_eq!(fields[0].offset, 0);
        assert_eq!(fields[1].offset, 8);
        assert_eq!(fields[2].offset, 12);
    }

    #[test]
    fn packing_multiple_small_fields() {
        // %u8 %u8 %u32 -> layout: u32@0, u8@4, u8@5 - zero padding
        let fields = parse_format("%u8:f0 %u8:f1 %u32:f2").unwrap();
        assert_eq!(fields[2].offset, 0); // u32 at front
        // Both u8s packed after u32 with no gap
        assert!(fields[0].offset >= 4);
        assert!(fields[1].offset >= 4);
        assert_ne!(fields[0].offset, fields[1].offset);
    }

    #[test]
    fn packing_mixed_with_str() {
        // %u8:flags %f64:value %s:msg -> layout: f64@0, str u16@8, u8@10
        let fields = parse_format("%u8:flags %f64:value %s:msg").unwrap();
        assert_eq!(fields[0].offset, 10); // u8 after str slot
        assert_eq!(fields[1].offset, 0); // f64 at front
        assert_eq!(fields[2].offset, 8); // str u16 slot after f64
    }

    // --- error cases ---

    #[test]
    fn error_empty() {
        assert!(parse_format("").is_err());
    }

    #[test]
    fn error_missing_percent() {
        assert!(parse_format("u32").is_err());
    }

    #[test]
    fn error_unknown_type() {
        assert!(parse_format("%z32:f0").is_err());
    }

    #[test]
    fn error_duplicate_name() {
        assert!(parse_format("%u32:foo %u16:foo").is_err());
    }

    #[test]
    fn error_duplicate_name_case_insensitive() {
        assert!(parse_format("%u32:Foo %u16:foo").is_err());
    }

    #[test]
    fn error_invalid_name_starts_with_digit() {
        assert!(parse_format("%u32:1bad").is_err());
    }

    #[test]
    fn error_empty_specifier() {
        assert!(parse_format("%").is_err());
    }

    #[test]
    fn error_double_space_between_fields() {
        let err = parse_format("%u32:a  %u8:b").unwrap_err();
        assert!(err.contains("non-canonical"), "got {err:?}");
    }

    #[test]
    fn error_leading_space() {
        let err = parse_format(" %u32:a").unwrap_err();
        assert!(err.contains("non-canonical"), "got {err:?}");
    }

    #[test]
    fn error_trailing_space() {
        let err = parse_format("%u32:a ").unwrap_err();
        assert!(err.contains("non-canonical"), "got {err:?}");
    }

    #[test]
    fn error_tab_separator() {
        let err = parse_format("%u32:a\t%u8:b").unwrap_err();
        assert!(err.contains("non-canonical"), "got {err:?}");
    }

    #[test]
    fn error_newline_separator() {
        let err = parse_format("%u32:a\n%u8:b").unwrap_err();
        assert!(err.contains("non-canonical"), "got {err:?}");
    }

    #[test]
    fn canonical_single_space_accepted() {
        // Positive control: the canonical form is exactly one ASCII
        // space between adjacent fields with no padding.
        let fields = parse_format("%u32:a %u8:b %f64:c").unwrap();
        assert_eq!(fields.len(), 3);
    }

    // --- read accessor tests ---

    #[test]
    fn read_u32_value() {
        let fields = parse_format("%u32:f0").unwrap();
        let data = 42u32.to_le_bytes();
        assert_eq!(fields[0].read_u32(&data), Ok(42));
    }

    #[test]
    fn read_f32_value() {
        let fields = parse_format("%f32:f0").unwrap();
        let data = 1.5f32.to_le_bytes();
        assert_eq!(fields[0].read_f32(&data), Ok(1.5));
    }

    #[test]
    fn read_u8_u32_packed() {
        // Packing: u32@0, u8@4
        let fields = parse_format("%u8:f0 %u32:f1").unwrap();
        let mut data = [0u8; 8];
        data[0..4].copy_from_slice(&1234u32.to_le_bytes()); // u32 at offset 0
        data[4] = 0xFF; // u8 at offset 4
        assert_eq!(fields[0].read_u8(&data), Ok(0xFF));
        assert_eq!(fields[1].read_u32(&data), Ok(1234));
    }

    #[test]
    fn read_str_value() {
        // %u32 %s -> layout: u32(align=4)@0, str u16(align=2)@4, fixed_size=6
        let fields = parse_format("%u32:f0 %s:f1").unwrap();
        let u32_off = fields[0].offset as usize;
        let str_off = fields[1].offset as usize;
        // Fixed area: 6 bytes (u32 + u16 slot), variable area starts at 6
        let var_start: u16 = 6;
        let mut data = vec![0u8; var_start as usize];
        data[u32_off..u32_off + 4].copy_from_slice(&99u32.to_le_bytes());
        data[str_off..str_off + 2].copy_from_slice(&var_start.to_le_bytes());
        // Variable area: [u16 len][bytes]
        data.extend_from_slice(&5u16.to_le_bytes());
        data.extend_from_slice(b"hello");
        assert_eq!(fields[0].read_u32(&data), Ok(99));
        assert_eq!(fields[1].read_str(&data), Ok(b"hello".as_slice()));
    }

    #[test]
    fn read_type_mismatch() {
        let fields = parse_format("%u32:f0").unwrap();
        let data = [0u8; 4];
        assert_eq!(fields[0].read_f32(&data), Err(FieldError::TypeMismatch));
    }

    #[test]
    fn read_data_too_short() {
        let fields = parse_format("%u32:f0").unwrap();
        let data = [0u8; 2];
        assert_eq!(fields[0].read_u32(&data), Err(FieldError::DataTooShort));
    }

    #[test]
    fn read_str_type_mismatch() {
        let fields = parse_format("%u32:f0").unwrap();
        let data = [0u8; 4];
        assert_eq!(fields[0].read_str(&data), Err(FieldError::TypeMismatch));
    }

    // --- RecordMeta tests ---

    #[test]
    fn record_meta_from_schema_with_format() {
        let fields = parse_format("%f32:f0 %u8:f1").unwrap();
        let display_segments = default_display_segments(&fields);
        let schema = RecordSchema {
            id: RecordId::new(2).unwrap(),
            name: "test".to_string(),
            doc: None,
            format: Some("%f32 %u8".to_string()),
            fields,
            display: None,
            display_segments,
            once: false,
            unlisted: false,
            internal: false,
        };
        let meta = RecordMeta::from_schema(schema);
        assert_eq!(meta.id().get(), 2);
        assert_eq!(meta.name(), "test");
        assert_eq!(meta.format(), Some("%f32 %u8"));
        assert_eq!(meta.fields().len(), 2);
    }

    #[test]
    fn record_meta_field_by_name() {
        let fields = parse_format("%u16:Status %s:reason").unwrap();
        let display_segments = default_display_segments(&fields);
        let meta = RecordMeta::from_schema(RecordSchema {
            id: RecordId::new(2).unwrap(),
            name: "resp".to_string(),
            doc: None,
            format: None,
            fields,
            display: None,
            display_segments,
            once: false,
            unlisted: false,
            internal: false,
        });
        assert_eq!(meta.field("Status").unwrap().name, "Status");
        assert_eq!(meta.field("status").unwrap().name, "Status");
        assert_eq!(meta.field("REASON").unwrap().name, "reason");
        assert!(meta.field("missing").is_none());
    }

    #[test]
    fn record_meta_from_schema_without_format() {
        let schema = RecordSchema {
            id: RecordId::new(2).unwrap(),
            name: "opaque".to_string(),
            doc: None,
            format: None,
            fields: Vec::new(),
            display: None,
            display_segments: vec![],
            once: false,
            unlisted: false,
            internal: false,
        };
        let meta = RecordMeta::from_schema(schema);
        assert!(meta.fields().is_empty());
        assert_eq!(meta.format(), None);
    }

    #[test]
    fn record_rollup_reports_any_truncated_field() {
        let meta = meta_for("%s:a %s:b");
        let bit = meta.fields()[1].truncation.unwrap();

        fn record<'a>(meta: &'a RecordMeta, data: &'a [u8]) -> crate::node::Record<'a> {
            crate::node::Record {
                id: meta.id(),
                length: data.len() as u16,
                timestamp: std::time::SystemTime::UNIX_EPOCH,
                data,
                meta,
            }
        }

        let mut data = vec![0u8; fixed_area_size(meta.fields())];
        assert!(!record(&meta, &data).truncated());

        data[bit.byte_offset as usize] |= bit.mask;
        assert!(record(&meta, &data).truncated());
    }

    #[test]
    fn meta_rollup_agrees_with_the_parsed_region() {
        // The region is cached at construction, so every shape must agree
        // with what the parser would have computed.
        for format in ["%t:f0", "%u32:a %s:b %s:c", "%u32:a %u8?:b"] {
            let meta = meta_for(format);
            let mut data = vec![0u8; fixed_area_size(meta.fields())];
            assert!(!meta.any_truncated(&data), "{format}");
            match truncation_bitmap_region(meta.fields()) {
                Some((offset, len)) => {
                    for byte in offset..offset + len {
                        data[byte] = 1;
                        assert!(meta.any_truncated(&data), "{format} byte {byte}");
                        data[byte] = 0;
                    }
                }
                None => {
                    data.fill(0xff);
                    assert!(!meta.any_truncated(&data), "{format}");
                }
            }
        }
    }

    // --- display format parser tests ---

    fn test_fields() -> Vec<FieldDescriptor> {
        parse_format("%u32:id %f32:temperature %u8:flags %s:message").unwrap()
    }

    #[test]
    fn display_parse_literal_only() {
        let fields = test_fields();
        let segs = parse_display_format("hello world", &fields).unwrap();
        assert_eq!(segs.len(), 1);
        assert!(matches!(&segs[0], DisplaySegment::Literal(s) if s == "hello world"));
    }

    #[test]
    fn display_parse_field_by_index() {
        let fields = test_fields();
        let segs = parse_display_format("{0}", &fields).unwrap();
        assert_eq!(segs.len(), 1);
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(0, Specifier::Default)
        ));
    }

    #[test]
    fn display_parse_field_by_name() {
        let fields = test_fields();
        let segs = parse_display_format("{temperature}", &fields).unwrap();
        assert_eq!(segs.len(), 1);
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(1, Specifier::Default)
        ));
    }

    #[test]
    fn display_parse_field_name_case_insensitive() {
        let fields = test_fields();
        let segs = parse_display_format("{Temperature}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(1, Specifier::Default)
        ));
    }

    #[test]
    fn display_parse_mixed() {
        let fields = test_fields();
        let segs = parse_display_format("temp={temperature} flags={flags:x}", &fields).unwrap();
        assert_eq!(segs.len(), 4);
        assert!(matches!(&segs[0], DisplaySegment::Literal(s) if s == "temp="));
        assert!(matches!(
            &segs[1],
            DisplaySegment::Field(1, Specifier::Default)
        ));
        assert!(matches!(&segs[2], DisplaySegment::Literal(s) if s == " flags="));
        assert!(matches!(&segs[3], DisplaySegment::Field(2, Specifier::Hex)));
    }

    #[test]
    fn display_parse_escaped_braces() {
        let fields = test_fields();
        let segs = parse_display_format("{{literal}}", &fields).unwrap();
        assert_eq!(segs.len(), 1);
        assert!(matches!(&segs[0], DisplaySegment::Literal(s) if s == "{literal}"));
    }

    #[test]
    fn display_parse_specifier_hex_upper() {
        let fields = test_fields();
        let segs = parse_display_format("{id:X}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(0, Specifier::HexUpper)
        ));
    }

    #[test]
    fn display_parse_specifier_octal() {
        let fields = test_fields();
        let segs = parse_display_format("{flags:o}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(2, Specifier::Octal)
        ));
    }

    #[test]
    fn display_parse_specifier_binary() {
        let fields = test_fields();
        let segs = parse_display_format("{flags:b}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(2, Specifier::Binary)
        ));
    }

    #[test]
    fn display_parse_specifier_precision() {
        let fields = test_fields();
        let segs = parse_display_format("{temperature:.2}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(1, Specifier::Precision(2))
        ));
    }

    #[test]
    fn display_parse_specifier_str_ascii() {
        let fields = test_fields();
        let segs = parse_display_format("{message:a}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(3, Specifier::Ascii)
        ));
    }

    #[test]
    fn display_parse_specifier_str_hex() {
        let fields = test_fields();
        let segs = parse_display_format("{message:x}", &fields).unwrap();
        assert!(matches!(&segs[0], DisplaySegment::Field(3, Specifier::Hex)));
    }

    #[test]
    fn display_parse_specifier_str_utf8() {
        let fields = test_fields();
        let segs = parse_display_format("{message:s}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(3, Specifier::Utf8)
        ));
    }

    #[test]
    fn display_parse_error_unknown_name() {
        let fields = test_fields();
        assert!(parse_display_format("{nonexistent}", &fields).is_err());
    }

    #[test]
    fn display_parse_error_index_out_of_range() {
        let fields = test_fields();
        assert!(parse_display_format("{99}", &fields).is_err());
    }

    #[test]
    fn display_parse_error_incompatible_specifier() {
        let fields = test_fields();
        // .2 precision on an integer field
        assert!(parse_display_format("{id:.2}", &fields).is_err());
        // octal on a string field
        assert!(parse_display_format("{message:o}", &fields).is_err());
        // ascii on an integer field
        assert!(parse_display_format("{id:a}", &fields).is_err());
    }

    #[test]
    fn display_parse_error_unclosed_brace() {
        let fields = test_fields();
        assert!(parse_display_format("{id", &fields).is_err());
    }

    #[test]
    fn display_parse_error_unmatched_close() {
        let fields = test_fields();
        assert!(parse_display_format("hello}", &fields).is_err());
    }

    // --- default display segments ---

    #[test]
    fn default_segments_with_fields() {
        let fields = parse_format("%u32:f0 %f32:f1").unwrap();
        let segs = default_display_segments(&fields);
        assert_eq!(segs.len(), 3); // Field, Literal(" "), Field
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(0, Specifier::Default)
        ));
        assert!(matches!(&segs[1], DisplaySegment::Literal(s) if s == " "));
        assert!(matches!(
            &segs[2],
            DisplaySegment::Field(1, Specifier::Default)
        ));
    }

    #[test]
    fn default_segments_no_fields() {
        let segs = default_display_segments(&[]);
        assert_eq!(segs.len(), 1);
        assert!(matches!(&segs[0], DisplaySegment::RawHex));
    }

    // --- rendering tests ---

    #[test]
    fn render_integer_decimal() {
        let fields = parse_format("%u32:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        let data = 42u32.to_le_bytes();
        let result = format_segments(&segs, &data, &fields);
        assert_eq!(result, "42");
    }

    #[test]
    fn render_into_matches_display() {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next_byte = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        };
        // Intact, truncated and empty payloads, then arbitrary bytes, which
        // reach the absent, truncated and too-short paths of every type.
        let mut payloads = vec![
            str_record("caf\u{e9} \x1b\\ok".as_bytes()),
            text_data(true, 6, 2, b"Cookie: a\nb"),
            Vec::new(),
        ];
        for len in 0..48 {
            payloads.push((0..len).map(|_| next_byte()).collect());
        }
        let types = [
            "u8",
            "u16",
            "u32",
            "u64",
            "i8",
            "i16",
            "i32",
            "i64",
            "f32",
            "f64",
            "s",
            "enum(ok,warn,error)",
            "ip",
            "ts",
        ];
        let mut formats: Vec<String> = types.iter().map(|t| format!("%{t}:f")).collect();
        formats.extend(types.iter().map(|t| format!("%{t}?:f")));
        formats.push("%t:f".to_string());
        let spec_texts = [
            "d", "x", "X", "o", "b", "i", "a", "s", ".0", ".3", ".6", ".9",
        ];

        for format in &formats {
            let mut fields = parse_format(format).unwrap();
            fields[0].variant_texts = vec![None, Some("Warning".to_string())];
            let field = &fields[0];
            let mut specs = vec![Specifier::Default, Specifier::Unknown];
            specs.extend(
                spec_texts
                    .iter()
                    .filter_map(|s| parse_specifier(s, &field.field_type).ok()),
            );
            for spec in &specs {
                for data in &payloads {
                    let mut out = Vec::new();
                    field.render_into(data, spec, &mut out);
                    let shown = field.display(data, spec).to_string();
                    assert_eq!(out, shown.as_bytes(), "{format} {spec:?} {data:?}");
                }
            }
        }
    }

    #[test]
    fn write_decimal_matches_display() {
        fn check<T: Decimal + fmt::Display>(values: &[T]) {
            for &v in values {
                let mut out = String::new();
                v.write_decimal(&mut out).unwrap();
                assert_eq!(out, v.to_string());
            }
        }
        check(&[0u8, 9, 10, 99, 100, u8::MAX]);
        check(&[0u16, 9, 10, 9_999, 10_000, u16::MAX]);
        check(&[0u32, 9, 10, 999_999_999, u32::MAX]);
        check(&[0u64, 9, 10, 9_999_999_999, u64::MAX]);
        check(&[i8::MIN, -1, 0, 1, i8::MAX]);
        check(&[i16::MIN, -10, 0, 10, i16::MAX]);
        check(&[i32::MIN, -100, 0, 100, i32::MAX]);
        check(&[i64::MIN, -1_000, 0, 1_000, i64::MAX]);
    }

    #[test]
    fn write_ipv6_matches_display() {
        let check = |addr: std::net::Ipv6Addr| {
            let mut out = String::new();
            write_ipv6(addr, &mut out).unwrap();
            assert_eq!(out, addr.to_string(), "{:x?}", addr.segments());
        };
        for groups in [
            [0; 8],
            [0, 0, 0, 0, 0, 0, 0, 1],
            [1, 0, 0, 0, 0, 0, 0, 0],
            // The longest zero run is compressed, the first of two equal ones.
            [1, 0, 0, 2, 0, 0, 0, 3],
            [1, 0, 0, 2, 0, 0, 3, 4],
            // A lone zero group is not.
            [1, 0, 2, 3, 4, 5, 6, 7],
            // IPv4-compatible is plain hex; IPv4-mapped is dotted.
            [0, 0, 0, 0, 0, 0, 0x102, 0x304],
            [0, 0, 0, 0, 0, 0xffff, 0x102, 0x304],
            [0x2001, 0xdb8, 0, 0, 0x8a2e, 0x370, 0x7334, 0],
            [0xffff; 8],
        ] {
            check(groups.into());
        }

        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for n in 0..200_000 {
            let mut groups = [0u16; 8];
            for group in &mut groups {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                // Zero half the time, so runs of every length and position
                // occur; otherwise every digit count.
                *group = match state % 4 {
                    0 | 1 => 0,
                    2 => (state >> 8) as u16 & 0xff,
                    _ => (state >> 16) as u16,
                };
            }
            if n % 64 == 0 {
                groups[..6].copy_from_slice(&[0, 0, 0, 0, 0, 0xffff]);
            }
            check(groups.into());
        }
    }

    #[test]
    fn render_ts_seconds_matches_fmt_rendering() {
        // The rendering before the digits bypassed `write!`.
        fn reference(us: i64, n: u8) -> String {
            let sign = if us < 0 { "-" } else { "" };
            let abs = us.unsigned_abs();
            if n == 0 {
                return format!("{sign}{}", (abs + 500_000) / 1_000_000);
            }
            if n >= 6 {
                let tail = "0".repeat(usize::from(n) - 6);
                return format!("{sign}{}.{:06}{tail}", abs / 1_000_000, abs % 1_000_000);
            }
            let scale = 10u64.pow(6 - u32::from(n));
            let total = (abs + scale / 2) / scale;
            let digits = 10u64.pow(u32::from(n));
            format!(
                "{sign}{}.{:0width$}",
                total / digits,
                total % digits,
                width = usize::from(n)
            )
        }
        let values = [
            0,
            1,
            -1,
            499_999,
            500_000,
            -500_000,
            999_999,
            1_000_000,
            1_759_000_000_123_456,
            -1_759_000_000_123_456,
            i64::MAX,
            i64::MIN,
        ];
        for us in values {
            for n in 0..=9 {
                let mut out = String::new();
                render_ts_seconds(us, n, &mut out).unwrap();
                assert_eq!(out, reference(us, n), "us={us} n={n}");
            }
        }
    }

    #[test]
    fn render_integer_hex() {
        let fields = parse_format("%u32:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Hex)];
        let data = 255u32.to_le_bytes();
        let result = format_segments(&segs, &data, &fields);
        assert_eq!(result, "ff");
    }

    #[test]
    fn render_integer_hex_upper() {
        let fields = parse_format("%u32:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::HexUpper)];
        let data = 255u32.to_le_bytes();
        let result = format_segments(&segs, &data, &fields);
        assert_eq!(result, "FF");
    }

    #[test]
    fn render_integer_octal() {
        let fields = parse_format("%u32:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Octal)];
        let data = 8u32.to_le_bytes();
        let result = format_segments(&segs, &data, &fields);
        assert_eq!(result, "10");
    }

    #[test]
    fn render_integer_binary() {
        let fields = parse_format("%u8:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Binary)];
        let data = [0b10101010u8];
        let result = format_segments(&segs, &data, &fields);
        assert_eq!(result, "10101010");
    }

    #[test]
    fn render_float_default() {
        let fields = parse_format("%f32:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        let data = 1.5f32.to_le_bytes();
        let result = format_segments(&segs, &data, &fields);
        assert!(result.starts_with("1.5"));
    }

    #[test]
    fn render_float_precision() {
        let fields = parse_format("%f64:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Precision(2))];
        let data = std::f64::consts::PI.to_le_bytes();
        let result = format_segments(&segs, &data, &fields);
        assert_eq!(result, "3.14");
    }

    // --- per-field default specifier resolution ---

    #[test]
    fn display_bare_ref_inherits_field_default() {
        let mut fields = parse_format("%f32:temp").unwrap();
        fields[0].default_spec = Some(Specifier::Precision(2));
        let segs = parse_display_format("{temp}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(0, Specifier::Precision(2))
        ));
    }

    #[test]
    fn display_empty_spec_forces_plain() {
        let mut fields = parse_format("%f32:temp").unwrap();
        fields[0].default_spec = Some(Specifier::Precision(2));
        // `{temp:}` overrides the field default back to the plain type default.
        let segs = parse_display_format("{temp:}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(0, Specifier::Default)
        ));
    }

    #[test]
    fn display_explicit_spec_overrides_field_default() {
        let mut fields = parse_format("%f32:temp").unwrap();
        fields[0].default_spec = Some(Specifier::Precision(2));
        let segs = parse_display_format("{temp:.4}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(0, Specifier::Precision(4))
        ));
    }

    #[test]
    fn default_display_segments_use_field_default() {
        let mut fields = parse_format("%f32:temp %u8:flags").unwrap();
        fields[0].default_spec = Some(Specifier::Precision(1));
        fields[1].default_spec = Some(Specifier::Hex);
        let segs = default_display_segments(&fields);
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(0, Specifier::Precision(1))
        ));
        assert!(matches!(&segs[2], DisplaySegment::Field(1, Specifier::Hex)));
    }

    #[test]
    fn default_display_segments_prefix_field_gets_colon() {
        let mut fields = parse_format("%s:name %s:value").unwrap();
        fields[0].prefix = true;
        let segs = default_display_segments(&fields);
        assert!(matches!(&segs[1], DisplaySegment::Literal(s) if s == ": "));
    }

    #[test]
    fn default_display_segments_trailing_prefix_field_has_no_colon() {
        // The colon lives in the separator, so a prefix field with nothing
        // after it cannot grow a dangling one.
        let mut fields = parse_format("%u32:code %s:name").unwrap();
        fields[1].prefix = true;
        let segs = default_display_segments(&fields);
        assert!(matches!(&segs[1], DisplaySegment::Literal(s) if s == " "));
        assert_eq!(segs.len(), 3);
    }

    #[test]
    fn default_display_renders_enum_prefix_with_colon() {
        // enum@0 (1 byte), str@2 -> offset slot, var area from 4.
        let mut fields = parse_format("%enum(Inbound,Outbound):dir %s:url").unwrap();
        fields[0].prefix = true;
        fields[0].variant_texts = vec![Some("in".to_string()), Some("out".to_string())];
        let segs = default_display_segments(&fields);

        let mut data = vec![0u8; 4 + 2 + 4];
        data[fields[0].offset as usize] = 0; // Inbound
        let slot = fields[1].offset as usize;
        data[slot..slot + 2].copy_from_slice(&4u16.to_le_bytes());
        data[4..6].copy_from_slice(&4u16.to_le_bytes());
        data[6..10].copy_from_slice(b"/api");
        assert_eq!(format_segments(&segs, &data, &fields), "in: /api");
    }

    #[test]
    fn default_fields_render_prefix_colon_and_elision() {
        // %s:name @0, %s?:value @2, presence bitmap @4, var area from 5.
        let mut fields = parse_format("%s:name %s?:value").unwrap();
        fields[0].prefix = true;
        let segs = default_display_segments(&fields);
        assert!(matches!(&segs[0], DisplaySegment::DefaultFields));

        let mut data = vec![0u8; 24];
        data[0..2].copy_from_slice(&5u16.to_le_bytes());
        data[2..4].copy_from_slice(&11u16.to_le_bytes());
        data[4] = 0x01;
        data[5..7].copy_from_slice(&4u16.to_le_bytes());
        data[7..11].copy_from_slice(b"Host");
        data[11..13].copy_from_slice(&11u16.to_le_bytes());
        data[13..24].copy_from_slice(b"example.com");
        assert_eq!(format_segments(&segs, &data, &fields), "Host: example.com");

        // Absent value takes the colon with it.
        data[4] = 0x00;
        assert_eq!(format_segments(&segs, &data, &fields), "Host");
    }

    #[test]
    fn default_fields_render_honors_field_default() {
        let mut fields = parse_format("%f64:temp").unwrap();
        fields[0].default_spec = Some(Specifier::Precision(2));
        let segs = vec![DisplaySegment::DefaultFields];
        let data = std::f64::consts::PI.to_le_bytes();
        let result = format_segments(&segs, &data, &fields);
        assert_eq!(result, "3.14");
    }

    #[test]
    fn render_str_utf8() {
        let fields = parse_format("%s:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        let data = str_record(b"hello");
        let result = format_segments(&segs, &data, &fields);
        assert_eq!(result, "hello");
    }

    /// Helper: render a `%s` payload with the default specifier.
    fn render_default(payload: &[u8]) -> String {
        let fields = parse_format("%s:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        format_segments(&segs, &str_record(payload), &fields)
    }

    #[test]
    fn render_str_default_escapes_controls() {
        // A newline used to end the output line here, turning one record
        // into two that no consumer could tell apart from real ones.
        assert_eq!(render_default(b"a\nb"), "a\\nb");
        assert_eq!(render_default(b"a\nb").lines().count(), 1);
        assert_eq!(render_default(b"a\x00b\x1bc"), "a\\x00b\\x1bc");
        assert_eq!(render_default(b"a\x7fb"), "a\\x7fb");
        assert_eq!(render_default(br"C:\tmp"), r"C:\\tmp");
    }

    #[test]
    fn render_str_default_keeps_valid_utf8() {
        // What separates the default from the `a` specifier: legitimate text
        // is not mangled into escapes.
        assert_eq!(render_default("café".as_bytes()), "café");
        assert_eq!(render_default("→ ok".as_bytes()), "→ ok");
    }

    #[test]
    fn render_str_default_escapes_invalid_utf8_bytes() {
        // Was U+FFFD, which said something was wrong but not what.
        assert_eq!(render_default(&[b'a', 0xff, 0xfe, b'b']), "a\\xff\\xfeb");
        // Valid text either side of an invalid byte survives.
        let mut payload = "café".as_bytes().to_vec();
        payload.push(0x80);
        payload.extend_from_slice("ok".as_bytes());
        assert_eq!(render_default(&payload), "café\\x80ok");
    }

    #[test]
    fn render_str_default_escapes_truncated_utf8() {
        // A lead byte with its continuation cut off reports no error length,
        // so the tail is escaped rather than looped over forever.
        assert_eq!(render_default(&[b'a', 0xe2, 0x82]), "a\\xe2\\x82");
        assert_eq!(render_default(&[0xf0]), "\\xf0");
    }

    #[test]
    fn render_str_default_escapes_both_control_introducers() {
        // Neither spelling of an escape sequence reaches a terminal.
        assert_eq!(render_default(b"a\x1b[2J"), "a\\x1b[2J");
        assert_eq!(render_default(&[b'a', 0x9b, b'2', b'J']), "a\\x9b2J");
    }

    #[test]
    fn render_str_default_passes_valid_text_however_odd() {
        assert_eq!(render_default("a\u{9b}b".as_bytes()), "a\u{9b}b");
        assert_eq!(render_default("a\u{202e}b".as_bytes()), "a\u{202e}b");
        // The `a` specifier escapes the same text, being ASCII-only.
        let fields = parse_format("%s:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Ascii)];
        let data = str_record("a\u{9b}b".as_bytes());
        assert_eq!(format_segments(&segs, &data, &fields), "a\\xc2\\x9bb");
    }

    #[test]
    fn render_marks_a_truncated_str_field() {
        let fields = parse_format("%s:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        let bit = fields[0].truncation.unwrap();

        let mut data = str_record(b"session=abc");
        assert_eq!(format_segments(&segs, &data, &fields), "session=abc");

        // The mark follows what survived; nothing else about the value
        // changes.
        data[bit.byte_offset as usize] |= bit.mask;
        assert_eq!(
            format_segments(&segs, &data, &fields),
            "session=abc\u{2026}"
        );
    }

    #[test]
    fn render_marks_a_truncated_text_field() {
        let fields = parse_format("%t:body").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        let intact = text_data(false, 6, 2, b"Cookie: session=abc");
        let cut = text_data(true, 6, 2, b"Cookie: session=abc");

        assert_eq!(
            format_segments(&segs, &intact, &fields),
            "Cookie: session=abc"
        );
        assert_eq!(
            format_segments(&segs, &cut, &fields),
            "Cookie: session=abc\u{2026}"
        );
    }

    #[test]
    fn render_marks_truncation_under_every_specifier() {
        // The mark is about the value, not its encoding, so it survives a
        // specifier that reshapes the bytes.
        let fields = parse_format("%s:f0").unwrap();
        let bit = fields[0].truncation.unwrap();
        let mut data = str_record(b"AB");
        data[bit.byte_offset as usize] |= bit.mask;

        for spec in [Specifier::Hex, Specifier::Ascii, Specifier::Utf8] {
            let segs = vec![DisplaySegment::Field(0, spec)];
            let out = format_segments(&segs, &data, &fields);
            assert!(out.ends_with('\u{2026}'), "{out:?}");
        }
    }

    #[test]
    fn field_display_honours_specifier_and_truncation() {
        let fields = parse_format("%u32:f0").unwrap();
        let data = 255u32.to_le_bytes();
        assert_eq!(fields[0].display(&data, &Specifier::Hex).to_string(), "ff");
        assert_eq!(
            fields[0].display(&data, &Specifier::Octal).to_string(),
            "377"
        );

        let fields = parse_format("%s:f0").unwrap();
        let bit = fields[0].truncation.unwrap();
        let mut data = str_record(b"AB");
        data[bit.byte_offset as usize] |= bit.mask;
        assert_eq!(
            fields[0].display(&data, &Specifier::Default).to_string(),
            "AB\u{2026}"
        );
    }

    #[test]
    fn render_text_default_escapes_controls() {
        // The `%t` payload gets the same floor, past its header bytes.
        let fields = parse_format("%t:body").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        let data = text_data(false, 0, 0, b"Host: a\nb");
        assert_eq!(format_segments(&segs, &data, &fields), "Host: a\\nb");
    }

    /// Helper: render a `%t` payload under one specifier. The header
    /// declares no prefix or delimiter here.
    fn render_text(payload: &[u8], spec: Specifier) -> String {
        let fields = parse_format("%t:body").unwrap();
        let segs = vec![DisplaySegment::Field(0, spec)];
        let data = text_data(false, 0, 0, payload);
        format_segments(&segs, &data, &fields)
    }

    #[test]
    fn render_text_honours_byte_specifiers() {
        assert_eq!(
            render_text("café".as_bytes(), Specifier::Ascii),
            "caf\\xc3\\xa9"
        );
        assert_eq!(render_text("café".as_bytes(), Specifier::Utf8), "café");
        assert_eq!(render_text(b"AB", Specifier::Hex), "4142");
        assert_eq!(render_text("é".as_bytes(), Specifier::Hex), "c3a9");
        assert_eq!(render_text("é".as_bytes(), Specifier::HexUpper), "C3A9");
    }

    #[test]
    fn render_text_specifiers_act_past_the_header() {
        // The prefix and delimiter are content too, but the header bytes
        // that describe them are structure and never render.
        let fields = parse_format("%t:body").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Hex)];
        let data = text_data(false, 1, 1, b"A:B");
        assert_eq!(format_segments(&segs, &data, &fields), "413a42");
    }

    #[test]
    fn render_str_ascii_escapes() {
        let fields = parse_format("%s:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Ascii)];
        let payload = b"hi\x00\x01";
        let mut data = Vec::new();
        data.extend_from_slice(&2u16.to_le_bytes());
        data.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        data.extend_from_slice(payload);
        let result = format_segments(&segs, &data, &fields);
        assert_eq!(result, "hi\\x00\\x01");
    }

    #[test]
    fn hex_pairs_table_is_correct() {
        // The tables are hand-written, so check them against the formatting
        // they replace rather than against each other.
        for byte in 0..=u8::MAX {
            let i = byte as usize * 2;
            assert_eq!(hex_pair(byte), format!("{byte:02x}"), "byte {byte}");
            assert_eq!(
                &HEX_PAIRS_UPPER[i..i + 2],
                format!("{byte:02X}"),
                "byte {byte}"
            );
        }
    }

    /// Helper: wrap a `%s` payload in the fixed-slot + length indirection.
    fn str_record(payload: &[u8]) -> Vec<u8> {
        // The `u16` offset slot and the truncation bitmap make up the
        // fixed area; the variable area follows it.
        let fixed = fixed_area_size(&parse_format("%s:f0").unwrap());
        let mut data = vec![0u8; fixed];
        data[..2].copy_from_slice(&(fixed as u16).to_le_bytes());
        data.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        data.extend_from_slice(payload);
        data
    }

    #[test]
    fn render_str_ascii_spells_common_controls_readably() {
        // `\n` is quicker to read than `\x0a`; only bytes with no
        // conventional spelling fall back to hex.
        let fields = parse_format("%s:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Ascii)];
        let data = str_record(b"a\nb\tc\rd\x0be");
        assert_eq!(
            format_segments(&segs, &data, &fields),
            "a\\nb\\tc\\rd\\x0be"
        );
    }

    #[test]
    fn render_str_ascii_escapes_non_ascii_bytes() {
        // The `a` specifier is ASCII-only by design, so UTF-8 text is
        // escaped byte-wise rather than passed through.
        let fields = parse_format("%s:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Ascii)];
        let data = str_record("café".as_bytes());
        assert_eq!(format_segments(&segs, &data, &fields), "caf\\xc3\\xa9");
    }

    #[test]
    fn render_str_ascii_doubles_backslash() {
        let fields = parse_format("%s:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Ascii)];
        let data = str_record(br"C:\tmp");
        assert_eq!(format_segments(&segs, &data, &fields), r"C:\\tmp");
    }

    #[test]
    fn render_str_ascii_is_injective_over_backslash() {
        // The point of doubling: a path spelled `C:\new` must not render the
        // same as `C:` followed by a newline, since telling those apart is
        // the whole reason to escape.
        let fields = parse_format("%s:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Ascii)];
        let literal = format_segments(&segs, &str_record(br"C:\new"), &fields);
        let control = format_segments(&segs, &str_record(b"C:\new"), &fields);
        assert_eq!(literal, r"C:\\new");
        assert_eq!(control, r"C:\new");
        assert_ne!(literal, control);
    }

    #[test]
    fn render_str_ascii_all_printable_is_verbatim() {
        // The whole-run fast path must not alter clean text.
        let fields = parse_format("%s:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Ascii)];
        let data = str_record(b"GET /index.html HTTP/1.1");
        assert_eq!(
            format_segments(&segs, &data, &fields),
            "GET /index.html HTTP/1.1"
        );
    }

    #[test]
    fn render_str_hex() {
        let fields = parse_format("%s:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Hex)];
        let payload: &[u8] = &[0xab, 0xcd];
        let mut data = Vec::new();
        data.extend_from_slice(&2u16.to_le_bytes());
        data.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        data.extend_from_slice(payload);
        let result = format_segments(&segs, &data, &fields);
        assert_eq!(result, "abcd");
    }

    #[test]
    fn render_raw_hex() {
        let segs = vec![DisplaySegment::RawHex];
        let result = format_segments(&segs, &[0xde, 0xad, 0xbe, 0xef], &[]);
        assert_eq!(result, "de ad be ef");
    }

    #[test]
    fn render_error_placeholder() {
        let fields = parse_format("%u32:f0").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        // Data too short for u32
        let result = format_segments(&segs, &[0u8; 2], &fields);
        assert_eq!(result, "<error>");
    }

    #[test]
    fn render_literal() {
        let segs = vec![DisplaySegment::Literal("hello world".to_string())];
        let result = format_segments(&segs, &[], &[]);
        assert_eq!(result, "hello world");
    }

    /// Helper: render segments to a String.
    fn format_segments(segs: &[DisplaySegment], data: &[u8], fields: &[FieldDescriptor]) -> String {
        use std::fmt::Write;
        let mut buf = String::new();
        write!(buf, "{}", FormatHelper(segs, data, fields)).unwrap();
        buf
    }

    struct FormatHelper<'a>(&'a [DisplaySegment], &'a [u8], &'a [FieldDescriptor]);

    impl<'a> fmt::Display for FormatHelper<'a> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            render_display(self.0, self.1, self.2, f)
        }
    }

    // --- enum field tests ---

    #[test]
    fn parse_enum_field() {
        let fields = parse_format("%enum(ok,warn,error):severity").unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(
            fields[0].field_type,
            FieldType::Enum(vec!["ok".into(), "warn".into(), "error".into()])
        );
        assert_eq!(fields[0].name, "severity");
        assert_eq!(fields[0].offset, 0);
    }

    #[test]
    fn parse_enum_trailing_comma() {
        // The macro generates trailing commas; parser should handle it.
        let fields = parse_format("%enum(Ok,Warn,Error,):severity").unwrap();
        assert_eq!(fields.len(), 1);
        if let FieldType::Enum(ref variants) = fields[0].field_type {
            assert_eq!(variants.len(), 3);
        } else {
            panic!("expected Enum");
        }
    }

    #[test]
    fn parse_enum_duplicate_variant_rejected() {
        // Variants are query tokens matched case-insensitively, so a
        // case-only difference is still a collision.
        for fmt in ["%enum(Alpha,Alpha):k", "%enum(Alpha,alpha):k"] {
            let err = parse_format(fmt).unwrap_err();
            assert!(err.contains("duplicate enum variant"), "got: {err}");
        }
        // Distinct variants are unaffected.
        assert!(parse_format("%enum(Alpha,Beta):k").is_ok());
    }

    #[test]
    fn check_variant_texts_collisions() {
        let variants = vec!["Alpha".to_string(), "Beta".to_string()];
        let none: Vec<Option<String>> = vec![None, None];
        assert!(check_variant_texts(&variants, &none).is_ok());
        // A short or absent text vector means nothing was declared.
        assert!(check_variant_texts(&variants, &[]).is_ok());
        // Distinct texts are fine.
        let ok = vec![Some("a".to_string()), Some("b".to_string())];
        assert!(check_variant_texts(&variants, &ok).is_ok());
        // A text equal to its own identifier declares no new token.
        let selfsame = vec![Some("alpha".to_string()), None];
        assert!(check_variant_texts(&variants, &selfsame).is_ok());
        // Two texts differing only in case name distinct variants: the
        // query compiler matches a text exact-first, so each still
        // resolves to the variant it was copied from.
        let cased = vec![Some("U".to_string()), Some("u".to_string())];
        assert!(check_variant_texts(&variants, &cased).is_ok());
        // Byte-exact text duplicates stay rejected - one rendered string
        // for two discriminants, and one token naming both.
        let dup = vec![Some("same".to_string()), Some("same".to_string())];
        assert_eq!(
            check_variant_texts(&variants, &dup),
            Err("same".to_string())
        );
        // A text colliding with another variant's identifier, which is
        // matched case-insensitively, so the fold makes it ambiguous.
        let cross = vec![Some("beta".to_string()), None];
        assert_eq!(
            check_variant_texts(&variants, &cross),
            Err("beta".to_string())
        );
        // Same collision reached by case: identifiers fold, texts do not.
        let cross_cased = vec![Some("BETA".to_string()), None];
        assert_eq!(
            check_variant_texts(&variants, &cross_cased),
            Err("BETA".to_string())
        );
    }

    #[test]
    fn parse_enum_with_other_fields() {
        let fields = parse_format("%u32:code %enum(ok,warn,error):severity").unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].field_type, FieldType::U32);
        assert!(matches!(fields[1].field_type, FieldType::Enum(_)));
    }

    #[test]
    fn enum_size_and_alignment() {
        let fields = parse_format("%u64:big %enum(a,b):small").unwrap();
        // Enum is (1,1) like u8 - packed after u64
        assert_eq!(fields[0].offset, 0); // u64 at front
        assert_eq!(fields[1].offset, 8); // enum after u64
    }

    #[test]
    fn read_u8_on_enum_field() {
        let fields = parse_format("%enum(ok,warn,error):severity").unwrap();
        let data = [1u8];
        assert_eq!(fields[0].read_u8(&data), Ok(1));
    }

    #[test]
    fn read_enum_variant_name() {
        let fields = parse_format("%enum(ok,warn,error):severity").unwrap();
        let data = [0u8];
        assert_eq!(fields[0].read_enum(&data), Ok("ok"));
        let data = [2u8];
        assert_eq!(fields[0].read_enum(&data), Ok("error"));
    }

    #[test]
    fn read_enum_out_of_range() {
        let fields = parse_format("%enum(ok,warn,error):severity").unwrap();
        let data = [99u8];
        assert_eq!(fields[0].read_enum(&data), Ok("<unknown>"));
    }

    #[test]
    fn read_enum_type_mismatch() {
        let fields = parse_format("%u32:value").unwrap();
        let data = [0u8; 4];
        assert_eq!(fields[0].read_enum(&data), Err(FieldError::TypeMismatch));
    }

    #[test]
    fn enum_value_lookup() {
        let fields = parse_format("%enum(ok,warn,error):severity").unwrap();
        assert_eq!(fields[0].enum_value("ok"), Some(0));
        assert_eq!(fields[0].enum_value("error"), Some(2));
        assert_eq!(fields[0].enum_value("ERROR"), Some(2)); // case-insensitive
        assert_eq!(fields[0].enum_value("missing"), None);
    }

    #[test]
    fn enum_value_matches_identifier_and_text() {
        // An Error-style field queried by its short identifier (`EOF`) or by
        // its expanded text; both resolve to the same variant index.
        let mut fields = parse_format("%enum(EOF,Reset):err").unwrap();
        fields[0].variant_texts = vec![
            Some("Reached end-of-file".to_string()),
            Some("Connection reset".to_string()),
        ];
        assert_eq!(fields[0].enum_value("EOF"), Some(0));
        assert_eq!(fields[0].enum_value("eof"), Some(0)); // case-insensitive
        assert_eq!(fields[0].enum_value("Reached end-of-file"), Some(0));
        assert_eq!(fields[0].enum_value("Connection reset"), Some(1));
        assert_eq!(fields[0].enum_value("nope"), None);
    }

    #[test]
    fn enum_value_on_non_enum() {
        let fields = parse_format("%u32:value").unwrap();
        assert_eq!(fields[0].enum_value("anything"), None);
    }

    #[test]
    fn enum_value_resolves_case_distinct_texts_exactly() {
        // Letter case carries the distinction: `U` keeps the decompressed
        // output, `u` discards it.
        let mut fields = parse_format("%enum(gzip,gunzip,test_gunzip):op").unwrap();
        fields[0].variant_texts = vec![
            Some("G".to_string()),
            Some("U".to_string()),
            Some("u".to_string()),
        ];
        // An exact text hit wins over its case-twin.
        assert_eq!(fields[0].enum_value("U"), Some(1));
        assert_eq!(fields[0].enum_value("u"), Some(2));
        // With no case-twin to compete, a text still folds.
        assert_eq!(fields[0].enum_value("G"), Some(0));
        assert_eq!(fields[0].enum_value("g"), Some(0));
        // Identifiers never differ only by case, so they fold as before.
        assert_eq!(fields[0].enum_value("TEST_GUNZIP"), Some(2));
    }

    #[test]
    fn enum_value_ambiguous_fold_resolves_to_none() {
        // `AB` equals neither text and folds onto both, so it names no
        // variant rather than resolving to a guess.
        let mut fields = parse_format("%enum(First,Second):kind").unwrap();
        fields[0].variant_texts = vec![Some("Ab".to_string()), Some("aB".to_string())];
        assert_eq!(fields[0].enum_value("AB"), None);
        assert_eq!(fields[0].enum_value("Ab"), Some(0));
        assert_eq!(fields[0].enum_value("aB"), Some(1));
    }

    #[test]
    fn render_enum_default() {
        let fields = parse_format("%enum(ok,warn,error):severity").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        let data = [1u8]; // "warn"
        assert_eq!(format_segments(&segs, &data, &fields), "warn");
    }

    #[test]
    fn render_enum_out_of_range_fallback() {
        let fields = parse_format("%enum(ok,warn):severity").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        let data = [5u8];
        assert_eq!(format_segments(&segs, &data, &fields), "5");
    }

    #[test]
    fn render_enum_decimal_specifier() {
        let fields = parse_format("%enum(ok,warn,error):severity").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Decimal)];
        let data = [1u8];
        assert_eq!(format_segments(&segs, &data, &fields), "1");
    }

    #[test]
    fn render_enum_hex_specifier() {
        let fields = parse_format("%enum(ok,warn,error):severity").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Hex)];
        let data = [15u8];
        assert_eq!(format_segments(&segs, &data, &fields), "f");
    }

    #[test]
    fn render_enum_identifier_specifier() {
        // With a display text declared, `Default` shows the text while the
        // `i` specifier renders the underlying identifier instead.
        let mut fields = parse_format("%enum(EOF,Reset):err").unwrap();
        fields[0].variant_texts = vec![
            Some("Reached end-of-file".to_string()),
            Some("Connection reset".to_string()),
        ];
        let data = [0u8];
        let text = vec![DisplaySegment::Field(0, Specifier::Default)];
        assert_eq!(
            format_segments(&text, &data, &fields),
            "Reached end-of-file"
        );
        let ident = vec![DisplaySegment::Field(0, Specifier::Identifier)];
        assert_eq!(format_segments(&ident, &data, &fields), "EOF");
    }

    #[test]
    fn render_enum_identifier_without_text() {
        // No text override: `i` and `Default` coincide on the identifier.
        let fields = parse_format("%enum(ok,warn):sev").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Identifier)];
        let data = [1u8];
        assert_eq!(format_segments(&segs, &data, &fields), "warn");
    }

    #[test]
    fn render_enum_identifier_out_of_range_fallback() {
        let fields = parse_format("%enum(ok,warn):sev").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Identifier)];
        let data = [7u8];
        assert_eq!(format_segments(&segs, &data, &fields), "7");
    }

    #[test]
    fn render_enum_same_field_as_identifier_and_text() {
        // The motivating case: one enum field referenced twice in a single
        // display, rendered as "(IDENT) expanded text" so the operator sees
        // both the queryable symbol and its meaning.
        let mut fields = parse_format("%enum(EOF,Reset):err").unwrap();
        fields[0].variant_texts = vec![
            Some("Reached end-of-file".to_string()),
            Some("Connection reset".to_string()),
        ];
        let segs = parse_display_format("({err:i}) {err}", &fields).unwrap();
        let data = [0u8];
        assert_eq!(
            format_segments(&segs, &data, &fields),
            "(EOF) Reached end-of-file"
        );
        let data = [1u8];
        assert_eq!(
            format_segments(&segs, &data, &fields),
            "(Reset) Connection reset"
        );
    }

    #[test]
    fn display_parse_identifier_specifier() {
        let fields = parse_format("%enum(ok,warn):sev").unwrap();
        let segs = parse_display_format("{sev:i}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(0, Specifier::Identifier)
        ));
    }

    #[test]
    fn parse_specifier_identifier_rejected_on_non_enum() {
        let err = parse_specifier("i", &FieldType::U32).unwrap_err();
        assert!(err.contains("invalid specifier"), "{err}");
    }

    #[test]
    fn parse_specifier_byte_types_take_the_same_set() {
        // `%s` and `%t` both hold bytes of unpromised encoding, so both
        // answer the same questions about them.
        for ft in [FieldType::Str, FieldType::Text] {
            assert_eq!(parse_specifier("a", &ft).unwrap(), Specifier::Ascii);
            assert_eq!(parse_specifier("x", &ft).unwrap(), Specifier::Hex);
            assert_eq!(parse_specifier("X", &ft).unwrap(), Specifier::HexUpper);
            assert_eq!(parse_specifier("s", &ft).unwrap(), Specifier::Utf8);
            // Numeric specifiers stay rejected on both.
            for bad in ["d", "o", "b", "i", ".2"] {
                assert!(
                    parse_specifier(bad, &ft).is_err(),
                    "{bad:?} should not apply to {ft:?}"
                );
            }
        }
    }

    #[test]
    fn display_parse_decimal_specifier() {
        let fields = parse_format("%enum(ok,warn):sev").unwrap();
        let segs = parse_display_format("{sev:d}", &fields).unwrap();
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(0, Specifier::Decimal)
        ));
    }

    // --- multiple string field tests ---

    #[test]
    fn parse_multiple_str_fields() {
        let fields = parse_format("%s:first %s:second %s:third").unwrap();
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0].field_type, FieldType::Str);
        assert_eq!(fields[1].field_type, FieldType::Str);
        assert_eq!(fields[2].field_type, FieldType::Str);
    }

    #[test]
    fn parse_str_mixed_with_other_types() {
        let fields = parse_format("%s:name %u32:id %s:value").unwrap();
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0].field_type, FieldType::Str);
        assert_eq!(fields[1].field_type, FieldType::U32);
        assert_eq!(fields[2].field_type, FieldType::Str);
    }

    #[test]
    fn str_not_last_is_valid() {
        // Str can now appear at any position
        let fields = parse_format("%s:first %u32:value").unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].field_type, FieldType::Str);
        assert_eq!(fields[1].field_type, FieldType::U32);
    }

    /// Helper: build record data with string fields using proper indirection.
    /// `values` maps field names to byte content (for str fields only).
    fn build_str_record(fields: &[FieldDescriptor], values: &[(&str, &[u8])]) -> Vec<u8> {
        // Compute fixed size from field descriptors
        let fixed_size = fields
            .iter()
            .map(|f| f.offset as usize + f.field_type.size())
            .max()
            .unwrap_or(0);

        // Compute variable area total for all str fields
        let mut var_total = 0usize;
        for field in fields {
            if field.field_type != FieldType::Str {
                continue;
            }
            let name = field.name.as_str();
            let bytes = values.iter().find(|(n, _)| *n == name).unwrap().1;
            var_total += (2 + bytes.len() + 1) & !1; // u16 len + bytes + pad
        }
        let mut data = vec![0u8; fixed_size + var_total];

        // Write variable-length strings
        let mut var_offset = fixed_size;
        for field in fields {
            if field.field_type != FieldType::Str {
                continue;
            }
            let name = field.name.as_str();
            let bytes = values.iter().find(|(n, _)| *n == name).unwrap().1;
            // Write byte offset into fixed-area u16 slot
            data[field.offset as usize..field.offset as usize + 2]
                .copy_from_slice(&(var_offset as u16).to_le_bytes());
            // Write u16 length prefix
            data[var_offset..var_offset + 2].copy_from_slice(&(bytes.len() as u16).to_le_bytes());
            // Write string bytes
            data[var_offset + 2..var_offset + 2 + bytes.len()].copy_from_slice(bytes);
            var_offset += (2 + bytes.len() + 1) & !1;
        }
        data
    }

    #[test]
    fn read_multiple_str_fields() {
        let fields = parse_format("%s:first %s:second").unwrap();
        let data = build_str_record(&fields, &[("first", b"hello"), ("second", b"world")]);
        assert_eq!(fields[0].read_str(&data).unwrap(), b"hello");
        assert_eq!(fields[1].read_str(&data).unwrap(), b"world");
    }

    #[test]
    fn read_str_mixed_with_fixed() {
        let fields = parse_format("%u32:id %s:name %s:value").unwrap();
        let mut data = build_str_record(&fields, &[("name", b"key"), ("value", b"val")]);
        // Write the u32 at its offset
        let id_offset = fields[0].offset as usize;
        data[id_offset..id_offset + 4].copy_from_slice(&42u32.to_le_bytes());

        assert_eq!(fields[0].read_u32(&data).unwrap(), 42);
        assert_eq!(fields[1].read_str(&data).unwrap(), b"key");
        assert_eq!(fields[2].read_str(&data).unwrap(), b"val");
    }

    // --- IP address field tests ---

    #[test]
    fn parse_ip_field() {
        let fields = parse_format("%ip:addr").unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].field_type, FieldType::IpAddr);
        assert_eq!(fields[0].name, "addr");
    }

    #[test]
    fn ip_field_size_and_alignment() {
        assert_eq!(FieldType::IpAddr.size(), 16);
        assert_eq!(FieldType::IpAddr.alignment(), 1);
    }

    #[test]
    fn read_ip_v4() {
        use std::net::{IpAddr, Ipv4Addr};
        let fields = parse_format("%ip:addr").unwrap();
        let v4 = Ipv4Addr::new(192, 168, 1, 1);
        let bytes = v4.to_ipv6_mapped().octets();
        assert_eq!(fields[0].read_ip(&bytes).unwrap(), IpAddr::V4(v4));
    }

    #[test]
    fn read_ip_v6() {
        use std::net::{IpAddr, Ipv6Addr};
        let fields = parse_format("%ip:addr").unwrap();
        let v6 = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
        let bytes = v6.octets();
        assert_eq!(fields[0].read_ip(&bytes).unwrap(), IpAddr::V6(v6));
    }

    #[test]
    fn read_ip_type_mismatch() {
        let fields = parse_format("%u32:value").unwrap();
        let data = [0u8; 16];
        assert_eq!(fields[0].read_ip(&data), Err(FieldError::TypeMismatch));
    }

    #[test]
    fn read_ip_data_too_short() {
        let fields = parse_format("%ip:addr").unwrap();
        let data = [0u8; 8];
        assert_eq!(fields[0].read_ip(&data), Err(FieldError::DataTooShort));
    }

    #[test]
    fn render_ip_v4_default() {
        use std::net::Ipv4Addr;
        let fields = parse_format("%ip:addr").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        let v4 = Ipv4Addr::new(10, 0, 0, 1);
        let data = v4.to_ipv6_mapped().octets();
        assert_eq!(format_segments(&segs, &data, &fields), "10.0.0.1");
    }

    #[test]
    fn render_ip_v6_default() {
        use std::net::Ipv6Addr;
        let fields = parse_format("%ip:addr").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        let v6 = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
        let data = v6.octets();
        assert_eq!(format_segments(&segs, &data, &fields), "2001:db8::1");
    }

    #[test]
    fn render_ip_hex() {
        use std::net::Ipv4Addr;
        let fields = parse_format("%ip:addr").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Hex)];
        let v4 = Ipv4Addr::new(127, 0, 0, 1);
        let data = v4.to_ipv6_mapped().octets();
        let result = format_segments(&segs, &data, &fields);
        assert_eq!(result, "00000000000000000000ffff7f000001");
    }

    // --- %ts (Timestamp) field tests ---

    #[test]
    fn parse_ts_field() {
        let fields = parse_format("%ts:when").unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].field_type, FieldType::Timestamp);
        assert_eq!(fields[0].name, "when");
    }

    #[test]
    fn ts_field_size_and_alignment() {
        assert_eq!(FieldType::Timestamp.size(), 8);
        assert_eq!(FieldType::Timestamp.alignment(), 8);
    }

    #[test]
    fn ts_field_packing() {
        // Layout (descending alignment): ts@0, u8@8
        let fields = parse_format("%u8:flag %ts:when").unwrap();
        assert_eq!(fields[0].offset, 8);
        assert_eq!(fields[1].offset, 0);
    }

    #[test]
    fn read_ts_roundtrip() {
        let fields = parse_format("%ts:when").unwrap();
        let data = 1_700_000_000_789_123i64.to_le_bytes();
        assert_eq!(fields[0].read_ts(&data).unwrap(), 1_700_000_000_789_123);
    }

    #[test]
    fn read_ts_pre_epoch() {
        let fields = parse_format("%ts:when").unwrap();
        let data = (-500_000i64).to_le_bytes();
        assert_eq!(fields[0].read_ts(&data).unwrap(), -500_000);
    }

    #[test]
    fn read_ts_type_mismatch() {
        let ts = parse_format("%ts:when").unwrap();
        let ints = parse_format("%i64:v").unwrap();
        let data = [0u8; 8];
        assert_eq!(ts[0].read_i64(&data), Err(FieldError::TypeMismatch));
        assert_eq!(ints[0].read_ts(&data), Err(FieldError::TypeMismatch));
    }

    #[test]
    fn read_ts_data_too_short() {
        let fields = parse_format("%ts:when").unwrap();
        let data = [0u8; 4];
        assert_eq!(fields[0].read_ts(&data), Err(FieldError::DataTooShort));
    }

    #[test]
    fn ts_specifier_gating() {
        assert!(matches!(
            parse_specifier(".3", &FieldType::Timestamp),
            Ok(Specifier::Precision(3))
        ));
        assert!(parse_specifier("d", &FieldType::Timestamp).is_err());
        assert!(parse_specifier("x", &FieldType::Timestamp).is_err());
    }

    #[test]
    fn render_ts_default_iso() {
        let fields = parse_format("%ts:when").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Default)];
        let data = 1_700_000_000_789_123i64.to_le_bytes();
        assert_eq!(
            format_segments(&segs, &data, &fields),
            "2023-11-14T22:13:20.789123Z"
        );
    }

    #[test]
    fn render_ts_precision_full_resolution() {
        let fields = parse_format("%ts:when").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Precision(6))];
        let data = 1_700_000_000_789_123i64.to_le_bytes();
        assert_eq!(format_segments(&segs, &data, &fields), "1700000000.789123");
    }

    #[test]
    fn render_ts_precision_rounds() {
        let fields = parse_format("%ts:when").unwrap();
        let data = 1_700_000_000_789_500i64.to_le_bytes();
        let segs = vec![DisplaySegment::Field(0, Specifier::Precision(3))];
        assert_eq!(format_segments(&segs, &data, &fields), "1700000000.790");
        let data = 1_700_000_000_500_000i64.to_le_bytes();
        let segs = vec![DisplaySegment::Field(0, Specifier::Precision(0))];
        assert_eq!(format_segments(&segs, &data, &fields), "1700000001");
    }

    #[test]
    fn render_ts_precision_negative() {
        let fields = parse_format("%ts:when").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Precision(6))];
        let data = (-500_000i64).to_le_bytes();
        assert_eq!(format_segments(&segs, &data, &fields), "-0.500000");
    }

    #[test]
    fn render_ts_precision_pads_past_storage() {
        let fields = parse_format("%ts:when").unwrap();
        let segs = vec![DisplaySegment::Field(0, Specifier::Precision(8))];
        let data = 1_700_000_000_789_123i64.to_le_bytes();
        assert_eq!(
            format_segments(&segs, &data, &fields),
            "1700000000.78912300"
        );
    }

    #[test]
    fn render_ts_optional_presence() {
        // Layout: ts@0..8, presence bitmap@8
        let fields = parse_format("%ts?:when").unwrap();
        let segs = default_display_segments(&fields);
        let absent = [0u8; 9];
        assert_eq!(format_segments(&segs, &absent, &fields), "");
        let mut present = [0u8; 9];
        present[8] = 0x01;
        assert_eq!(
            format_segments(&segs, &present, &fields),
            "1970-01-01T00:00:00.000000Z"
        );
    }

    // --- %t (Text) field tests ---

    #[test]
    fn parse_text_field() {
        let fields = parse_format("%t:f0").unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].field_type, FieldType::Text);
        // The truncation byte leads, so the text header starts at 1.
        assert_eq!(fields[0].offset, TEXT_HEADER_OFFSET as u16);
        assert_eq!(truncation_bitmap_region(&fields), Some((0, 1)));
        assert_eq!(fixed_area_size(&fields), 1);
    }

    #[test]
    fn parse_text_with_name() {
        let fields = parse_format("%t:payload").unwrap();
        assert_eq!(fields[0].name, "payload");
    }

    #[test]
    fn parse_text_not_sole_field() {
        assert!(parse_format("%u32:f0 %t:f1").is_err());
        assert!(parse_format("%t:f0 %u32:f1").is_err());
        assert!(parse_format("%t:f0 %s:f1").is_err());
    }

    /// A `RecordMeta` over `format`, for tests that exercise the
    /// record-level rollup rather than bare descriptors.
    fn meta_for(format: &str) -> RecordMeta {
        let fields = parse_format(format).unwrap();
        let display_segments = default_display_segments(&fields);
        RecordMeta::from_schema(RecordSchema {
            id: RecordId::new(2).unwrap(),
            name: "test".to_string(),
            doc: None,
            format: Some(format.to_string()),
            fields,
            display: None,
            display_segments,
            once: false,
            unlisted: false,
            internal: false,
        })
    }

    /// A `%t` payload: the truncation byte, the two length bytes, then
    /// the text. `truncated` sets the sole field's truncation bit.
    fn text_data(truncated: bool, prefix_len: u8, delim_len: u8, text: &[u8]) -> Vec<u8> {
        let mut data = vec![u8::from(truncated), prefix_len, delim_len];
        data.extend_from_slice(text);
        data
    }

    #[test]
    fn text_accessors() {
        let fields = parse_format("%t:f0").unwrap();
        // prefix_len=6 ("Cookie"), delimiter_len=2 (": "), value="session=abc"
        let data = text_data(false, 6, 2, b"Cookie: session=abc");

        assert_eq!(fields[0].read_text_prefix(&data).unwrap(), b"Cookie");
        assert_eq!(fields[0].read_text_delimiter(&data).unwrap(), b": ");
        assert_eq!(fields[0].read_text_value(&data).unwrap(), b"session=abc");
        assert_eq!(
            fields[0].read_text_full(&data).unwrap(),
            b"Cookie: session=abc"
        );
    }

    #[test]
    fn text_no_prefix() {
        let fields = parse_format("%t:f0").unwrap();
        // prefix_len=0, delimiter_len=0, value="GET /index.html HTTP/1.1"
        let data = text_data(false, 0, 0, b"GET /index.html HTTP/1.1");

        assert_eq!(fields[0].read_text_prefix(&data).unwrap(), b"");
        assert_eq!(fields[0].read_text_delimiter(&data).unwrap(), b"");
        assert_eq!(
            fields[0].read_text_value(&data).unwrap(),
            b"GET /index.html HTTP/1.1"
        );
    }

    #[test]
    fn text_subfield_indexing() {
        let fields = parse_format("%t:f0").unwrap();
        let data = text_data(false, 0, 0, b"GET /index.html HTTP/1.1");

        assert_eq!(fields[0].read_text_subfield(&data, 1).unwrap(), Some("GET"));
        assert_eq!(
            fields[0].read_text_subfield(&data, 2).unwrap(),
            Some("/index.html")
        );
        assert_eq!(
            fields[0].read_text_subfield(&data, 3).unwrap(),
            Some("HTTP/1.1")
        );
        assert_eq!(fields[0].read_text_subfield(&data, 4).unwrap(), None);
    }

    #[test]
    fn text_subfield_with_prefix() {
        let fields = parse_format("%t:f0").unwrap();
        // prefix="Host", delimiter=": "
        let data = text_data(false, 4, 2, b"Host: example.com:8080");

        // Subfields operate on the value portion after prefix+delimiter
        assert_eq!(
            fields[0].read_text_subfield(&data, 1).unwrap(),
            Some("example.com:8080")
        );
    }

    #[test]
    fn text_read_str_type_mismatch() {
        let fields = parse_format("%t:f0").unwrap();
        let data = text_data(false, 0, 0, b"x");
        assert_eq!(fields[0].read_str(&data), Err(FieldError::TypeMismatch));
    }

    #[test]
    fn text_truncation_bit() {
        let meta = meta_for("%t:f0");
        let fields = meta.fields();
        let intact = text_data(false, 0, 0, b"whole");
        let cut = text_data(true, 0, 0, b"cut sh");

        assert!(!fields[0].is_truncated(&intact).unwrap());
        assert!(fields[0].is_truncated(&cut).unwrap());
        assert!(!meta.any_truncated(&intact));
        assert!(meta.any_truncated(&cut));
        // The bit is header, not content.
        assert_eq!(fields[0].read_text_value(&cut).unwrap(), b"cut sh");
    }

    #[test]
    fn truncation_bits_assigned_in_declaration_order() {
        // Only the `%s` fields get bits, numbered as declared even though
        // the fixed area is packed by alignment.
        let fields = parse_format("%s:a %u64:b %s:c").unwrap();
        assert!(!fields[1].can_truncate());
        let a = fields[0].truncation.unwrap();
        let c = fields[2].truncation.unwrap();
        assert_eq!(a.byte_offset, c.byte_offset);
        assert_eq!(a.mask, 1);
        assert_eq!(c.mask, 2);

        // Each bit reads back on its own field and no other.
        let mut data = vec![0u8; fixed_area_size(&fields)];
        data[c.byte_offset as usize] |= c.mask;
        assert!(!fields[0].is_truncated(&data).unwrap());
        assert!(!fields[1].is_truncated(&data).unwrap());
        assert!(fields[2].is_truncated(&data).unwrap());
    }

    #[test]
    fn truncation_bitmap_spans_two_bytes_past_eight_fields() {
        let format = (0..9)
            .map(|i| format!("%s:f{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let fields = parse_format(&format).unwrap();
        let (offset, len) = truncation_bitmap_region(&fields).unwrap();
        assert_eq!(len, 2);
        assert_eq!(
            fields[8].truncation.unwrap().byte_offset as usize,
            offset + 1
        );
        assert_eq!(fields[8].truncation.unwrap().mask, 1);
    }

    #[test]
    fn fixed_only_record_has_no_truncation_region() {
        let meta = meta_for("%u32:a %u8?:b");
        assert!(meta.fields().iter().all(|f| !f.can_truncate()));
        assert_eq!(truncation_bitmap_region(meta.fields()), None);
        // Even with every byte set, a record that cannot truncate never
        // reports truncation.
        assert!(!meta.any_truncated(&[0xff; 8]));
    }

    // --- optional field tests ---

    #[test]
    fn parse_optional_marker_all_types() {
        let fields = parse_format("%u32?:a %s?:b %enum(x,y)?:c %ip?:d %f64:e").unwrap();
        assert!(fields[0].is_optional());
        assert!(fields[1].is_optional());
        assert!(fields[2].is_optional());
        assert!(fields[3].is_optional());
        assert!(!fields[4].is_optional());
        assert_eq!(fields[0].field_type, FieldType::U32);
        assert_eq!(fields[1].field_type, FieldType::Str);
        assert_eq!(
            fields[2].field_type,
            FieldType::Enum(vec!["x".to_string(), "y".to_string()])
        );
        assert_eq!(fields[3].field_type, FieldType::IpAddr);
    }

    #[test]
    fn parse_optional_field() {
        let fields = parse_format("%u16?:status").unwrap();
        assert!(fields[0].is_optional());
        assert_eq!(fields[0].name, "status");
    }

    #[test]
    fn parse_optional_text_rejected() {
        let err = parse_format("%t?:line").unwrap_err();
        assert!(err.contains("may not be optional"), "got: {err}");
    }

    #[test]
    fn optional_layout_offsets_match_mandatory() {
        // Optional fields keep their slot; only the bitmap is added.
        let opt = parse_format("%u32:code %u16?:status %s?:detail").unwrap();
        let man = parse_format("%u32:code %u16:status %s:detail").unwrap();
        for (o, m) in opt.iter().zip(man.iter()) {
            assert_eq!(o.offset, m.offset);
        }
        // One `%s` means one truncation byte, which follows the presence
        // bitmap when there is one and the packed fields when there isn't.
        assert_eq!(truncation_bitmap_region(&man), Some((8, 1)));
        assert_eq!(fixed_area_size(&man), 9);
        assert_eq!(presence_bitmap_region(&opt), Some((8, 1)));
        assert_eq!(truncation_bitmap_region(&opt), Some((9, 1)));
        assert_eq!(fixed_area_size(&opt), 10);
    }

    #[test]
    fn optional_bits_assigned_in_declaration_order() {
        // Layout reorders by alignment, but bits follow declaration.
        let fields = parse_format("%u8?:a %u64?:b %u32:c").unwrap();
        let a = fields[0].presence.unwrap();
        let b = fields[1].presence.unwrap();
        assert_eq!(fields[2].presence, None);
        assert_eq!((a.byte_offset, a.mask), (13, 0b01));
        assert_eq!((b.byte_offset, b.mask), (13, 0b10));
    }

    #[test]
    fn optional_bitmap_spans_two_bytes() {
        let fields =
            parse_format("%u8?:a %u8?:b %u8?:c %u8?:d %u8?:e %u8?:f %u8?:g %u8?:h %u8?:i").unwrap();
        assert_eq!(presence_bitmap_region(&fields), Some((9, 2)));
        assert_eq!(fixed_area_size(&fields), 11);
        let h = fields[7].presence.unwrap();
        let i = fields[8].presence.unwrap();
        assert_eq!((h.byte_offset, h.mask), (9, 0x80));
        assert_eq!((i.byte_offset, i.mask), (10, 0x01));
    }

    #[test]
    fn read_optional_present_and_absent() {
        // Layout: u32@0, u16@4, bitmap@6
        let fields = parse_format("%u32:code %u16?:status").unwrap();
        let mut data = vec![0u8; 7];
        data[..4].copy_from_slice(&7u32.to_le_bytes());
        data[4..6].copy_from_slice(&200u16.to_le_bytes());
        data[6] = 0b1;
        assert_eq!(fields[1].is_present(&data), Ok(true));
        assert_eq!(fields[1].read_u16(&data), Ok(200));

        data[6] = 0;
        assert_eq!(fields[1].is_present(&data), Ok(false));
        assert_eq!(fields[1].read_u16(&data), Err(FieldError::Absent));
        // The mandatory field is unaffected.
        assert_eq!(fields[0].is_present(&data), Ok(true));
        assert_eq!(fields[0].read_u32(&data), Ok(7));
    }

    #[test]
    fn read_optional_str_absent() {
        // Layout: u32@0, str-slot@4, bitmap@6
        let fields = parse_format("%u32:code %s?:detail").unwrap();
        let data = vec![0u8; 7];
        assert_eq!(fields[1].read_str(&data), Err(FieldError::Absent));
    }

    #[test]
    fn read_optional_ip_absent() {
        let fields = parse_format("%ip?:peer").unwrap();
        let data = vec![0u8; 17];
        assert_eq!(fields[0].read_ip(&data), Err(FieldError::Absent));
    }

    #[test]
    fn presence_byte_out_of_bounds_is_data_too_short() {
        let fields = parse_format("%u16?:status").unwrap();
        // Data ends before the bitmap byte at offset 2.
        let data = vec![0u8; 2];
        assert_eq!(fields[0].is_present(&data), Err(FieldError::DataTooShort));
        assert_eq!(fields[0].read_u16(&data), Err(FieldError::DataTooShort));
    }

    #[test]
    fn default_segments_with_optional_field() {
        let fields = parse_format("%u32:code %u16?:status").unwrap();
        let segs = default_display_segments(&fields);
        assert_eq!(segs.len(), 1);
        assert!(matches!(&segs[0], DisplaySegment::DefaultFields));
    }

    #[test]
    fn render_default_fields_skips_absent() {
        // Layout: u32@0, u16@4, bitmap@6
        let fields = parse_format("%u32:code %u16?:status").unwrap();
        let segs = default_display_segments(&fields);
        let mut data = vec![0u8; 7];
        data[..4].copy_from_slice(&7u32.to_le_bytes());
        data[4..6].copy_from_slice(&200u16.to_le_bytes());
        data[6] = 0b1;
        assert_eq!(format_segments(&segs, &data, &fields), "7 200");

        data[6] = 0;
        assert_eq!(format_segments(&segs, &data, &fields), "7");
    }

    #[test]
    fn render_default_fields_leading_absent_has_no_separator() {
        // Declaration order: status (optional) before code; layout
        // u32@0, u16@4, bitmap@6.
        let fields = parse_format("%u16?:status %u32:code").unwrap();
        let segs = default_display_segments(&fields);
        let mut data = vec![0u8; 7];
        data[..4].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(format_segments(&segs, &data, &fields), "7");

        data[4..6].copy_from_slice(&200u16.to_le_bytes());
        data[6] = 0b1;
        assert_eq!(format_segments(&segs, &data, &fields), "200 7");
    }

    #[test]
    fn render_default_fields_all_absent_is_empty() {
        let fields = parse_format("%u16?:a %u8?:b").unwrap();
        let segs = default_display_segments(&fields);
        let data = vec![0u8; 4];
        assert_eq!(format_segments(&segs, &data, &fields), "");
    }

    #[test]
    fn render_template_absent_is_empty() {
        let fields = parse_format("%u32:code %u16?:status").unwrap();
        let segs = parse_display_format("code={code} status={status}", &fields).unwrap();
        let mut data = vec![0u8; 7];
        data[..4].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(format_segments(&segs, &data, &fields), "code=7 status=");

        data[4..6].copy_from_slice(&200u16.to_le_bytes());
        data[6] = 0b1;
        assert_eq!(format_segments(&segs, &data, &fields), "code=7 status=200");
    }

    #[test]
    fn render_absent_ip_hex_is_empty() {
        // The Hex specifier bypasses read_ip; it must still honor the
        // presence bit.
        let fields = parse_format("%ip?:peer").unwrap();
        let segs = parse_display_format("{peer:x}", &fields).unwrap();
        let data = vec![0u8; 17];
        assert_eq!(format_segments(&segs, &data, &fields), "");
    }

    #[test]
    fn render_absent_str_and_enum_are_empty() {
        let fields = parse_format("%s?:msg %enum(x,y)?:kind").unwrap();
        let segs = parse_display_format("[{msg}|{kind}]", &fields).unwrap();
        let data = vec![0u8; fixed_area_size(&fields)];
        assert_eq!(format_segments(&segs, &data, &fields), "[|]");
    }

    // --- conditional display group tests ---

    /// Two strings, the second optional: the shape a `{? ... }` group
    /// exists for. Layout: slot@0, slot@2, bitmap@4, variable area at 5.
    fn via_fields() -> Vec<FieldDescriptor> {
        parse_format("%s:host %s?:proxy").unwrap()
    }

    /// Pack `via_fields` data, `proxy` present only when given.
    fn via_data(host: &[u8], proxy: Option<&[u8]>) -> Vec<u8> {
        let fields = via_fields();
        let mut data = vec![0u8; fixed_area_size(&fields)];
        let host_at = data.len() as u16;
        data.extend_from_slice(&(host.len() as u16).to_le_bytes());
        data.extend_from_slice(host);
        data[0..2].copy_from_slice(&host_at.to_le_bytes());
        if let Some(proxy) = proxy {
            let proxy_at = data.len() as u16;
            data.extend_from_slice(&(proxy.len() as u16).to_le_bytes());
            data.extend_from_slice(proxy);
            data[2..4].copy_from_slice(&proxy_at.to_le_bytes());
            let bit = fields[1].presence.unwrap();
            data[bit.byte_offset as usize] |= bit.mask;
        }
        data
    }

    #[test]
    fn group_parse_infers_condition_from_own_refs() {
        let fields = via_fields();
        let segs = parse_display_format("{host}{? via {proxy}?}", &fields).unwrap();
        assert_eq!(segs.len(), 2);
        assert!(matches!(
            &segs[0],
            DisplaySegment::Field(0, Specifier::Default)
        ));
        let DisplaySegment::Group(cond, inner) = &segs[1] else {
            panic!("expected a group, got {:?}", segs[1]);
        };
        assert_eq!(cond, &GroupCond::All(vec![1]));
        assert!(matches!(&inner[0], DisplaySegment::Literal(s) if s == " via "));
        assert!(matches!(
            &inner[1],
            DisplaySegment::Field(1, Specifier::Default)
        ));
    }

    #[test]
    fn group_parse_named_condition() {
        let fields = via_fields();
        let segs = parse_display_format("{host}{?proxy: via {proxy}?}", &fields).unwrap();
        let DisplaySegment::Group(cond, _) = &segs[1] else {
            panic!("expected a group");
        };
        assert_eq!(cond, &GroupCond::All(vec![1]));
    }

    #[test]
    fn group_parse_named_condition_by_index() {
        let fields = via_fields();
        let segs = parse_display_format("{host}{?1: via {proxy}?}", &fields).unwrap();
        let DisplaySegment::Group(cond, _) = &segs[1] else {
            panic!("expected a group");
        };
        assert_eq!(cond, &GroupCond::All(vec![1]));
    }

    #[test]
    fn group_parse_absent_condition() {
        let fields = via_fields();
        let segs = parse_display_format("{host}{!proxy: (direct)!}", &fields).unwrap();
        let DisplaySegment::Group(cond, inner) = &segs[1] else {
            panic!("expected a group");
        };
        assert_eq!(cond, &GroupCond::Absent(1));
        assert!(matches!(&inner[0], DisplaySegment::Literal(s) if s == " (direct)"));
    }

    #[test]
    fn group_parse_condition_ignores_mandatory_and_repeated_refs() {
        let fields = via_fields();
        let segs = parse_display_format("{? {host} {proxy} {proxy}?}", &fields).unwrap();
        let DisplaySegment::Group(cond, _) = &segs[0] else {
            panic!("expected a group");
        };
        assert_eq!(cond, &GroupCond::All(vec![1]));
    }

    #[test]
    fn group_parse_nested_conditions_are_independent() {
        let fields = parse_format("%u32:code %u16?:status %u8?:retries").unwrap();
        let segs = parse_display_format("{code}{? {status}{? +{retries}?}?}", &fields).unwrap();
        let DisplaySegment::Group(outer, inner) = &segs[1] else {
            panic!("expected a group");
        };
        // The nested group's reference belongs to its own condition, not
        // the parent's.
        assert_eq!(outer, &GroupCond::All(vec![1]));
        let DisplaySegment::Group(nested, _) = &inner[2] else {
            panic!("expected a nested group, got {:?}", inner[2]);
        };
        assert_eq!(nested, &GroupCond::All(vec![2]));
    }

    #[test]
    fn group_parse_brace_escapes_work_inside_a_group() {
        // The mirrored terminator leaves `}` free to mean an escaped
        // brace at any depth, so a bracketed optional is expressible.
        let fields = via_fields();
        let segs = parse_display_format("{host}{? {{{proxy}}}?}", &fields).unwrap();
        assert_eq!(segs.len(), 2);
        let DisplaySegment::Group(_, inner) = &segs[1] else {
            panic!("expected a group");
        };
        assert_eq!(inner.len(), 3);
        assert!(matches!(&inner[0], DisplaySegment::Literal(s) if s == " {"));
        assert!(matches!(
            &inner[1],
            DisplaySegment::Field(1, Specifier::Default)
        ));
        assert!(matches!(&inner[2], DisplaySegment::Literal(s) if s == "}"));
    }

    #[test]
    fn group_parse_other_sigil_stays_literal_inside_a_group() {
        // Only the group's own sigil closes it, so `!}` is ordinary text
        // in a `{?` group - written `!}}`, the brace escaped as usual.
        let fields = via_fields();
        let segs = parse_display_format("{?proxy: x!}}?}", &fields).unwrap();
        assert_eq!(segs.len(), 1);
        let DisplaySegment::Group(_, inner) = &segs[0] else {
            panic!("expected a group");
        };
        assert_eq!(inner.len(), 1);
        assert!(matches!(&inner[0], DisplaySegment::Literal(s) if s == " x!}"));
    }

    #[test]
    fn group_parse_bare_brace_names_the_expected_terminator() {
        let fields = via_fields();
        let err = parse_display_format("{host}{? via {proxy}}", &fields).unwrap_err();
        assert!(err.contains("'?}'"), "got: {err}");
    }

    #[test]
    fn group_parse_inferred_body_may_not_start_with_identifier() {
        let fields = via_fields();
        let err = parse_display_format("{host}{?via {proxy}?}", &fields).unwrap_err();
        assert!(err.contains("expected ':'"), "got: {err}");
    }

    #[test]
    fn group_parse_named_form_body_may_start_with_an_identifier() {
        // The way around the rule above: a named condition ends at its
        // `:`, so the body begins right after it with no space of its own
        // and an opening word is expressible after all.
        let fields = via_fields();
        let segs = parse_display_format("{?proxy:and {proxy}?}", &fields).unwrap();
        assert_eq!(segs.len(), 1);
        let DisplaySegment::Group(cond, inner) = &segs[0] else {
            panic!("expected a group");
        };
        assert_eq!(cond, &GroupCond::All(vec![1]));
        assert!(matches!(&inner[0], DisplaySegment::Literal(s) if s == "and "));
    }

    #[test]
    fn group_parse_absent_condition_needs_a_field_name() {
        let fields = via_fields();
        let err = parse_display_format("{host}{! (direct)!}", &fields).unwrap_err();
        assert!(err.contains("condition field name"), "got: {err}");
    }

    #[test]
    fn group_parse_without_optional_ref_rejected() {
        let fields = via_fields();
        let err = parse_display_format("{? via {host}?}", &fields).unwrap_err();
        assert!(err.contains("no optional field"), "got: {err}");
    }

    #[test]
    fn group_parse_mandatory_condition_field_rejected() {
        let fields = via_fields();
        let err = parse_display_format("{?host: always?}", &fields).unwrap_err();
        assert!(err.contains("not optional"), "got: {err}");
    }

    #[test]
    fn group_parse_unknown_condition_field_rejected() {
        let fields = via_fields();
        let err = parse_display_format("{?nope: text?}", &fields).unwrap_err();
        assert!(err.contains("unknown field name"), "got: {err}");
    }

    #[test]
    fn group_parse_unclosed_rejected() {
        let fields = via_fields();
        let err = parse_display_format("{host}{? via {proxy}", &fields).unwrap_err();
        assert!(err.contains("unclosed conditional group"), "got: {err}");
    }

    #[test]
    fn group_parse_empty_body_rejected() {
        let fields = via_fields();
        let err = parse_display_format("{host}{?proxy:?}", &fields).unwrap_err();
        assert!(err.contains("empty conditional group"), "got: {err}");
    }

    #[test]
    fn render_group_takes_its_literals_with_it() {
        let fields = via_fields();
        let segs = parse_display_format("{host}{? via {proxy}?}", &fields).unwrap();
        let present = via_data(b"example.com", Some(b"proxy.example.com"));
        assert_eq!(
            format_segments(&segs, &present, &fields),
            "example.com via proxy.example.com"
        );
        let absent = via_data(b"example.com", None);
        assert_eq!(format_segments(&segs, &absent, &fields), "example.com");
    }

    #[test]
    fn render_group_absent_condition_is_the_other_branch() {
        let fields = via_fields();
        let segs =
            parse_display_format("{host}{? via {proxy}?}{!proxy: (direct)!}", &fields).unwrap();
        let present = via_data(b"example.com", Some(b"proxy.example.com"));
        assert_eq!(
            format_segments(&segs, &present, &fields),
            "example.com via proxy.example.com"
        );
        let absent = via_data(b"example.com", None);
        assert_eq!(
            format_segments(&segs, &absent, &fields),
            "example.com (direct)"
        );
    }

    #[test]
    fn render_group_terminator_sequence_via_two_groups() {
        // A group cannot hold its own terminator sequence as text, which
        // leaves `?}` the one literal a single `{?` group has no spelling
        // for. Two groups on the same condition do render it, so the
        // format language stays able to express every string: the first
        // ends with the literal `?`, the second carries the escaped brace.
        let fields = via_fields();
        let segs = parse_display_format("{host}{?proxy: x??}{?proxy:}}?}", &fields).unwrap();
        let present = via_data(b"example.com", Some(b"proxy.example.com"));
        assert_eq!(format_segments(&segs, &present, &fields), "example.com x?}");
        // Both halves are conditional, so the whole sequence still leaves
        // with the field.
        let absent = via_data(b"example.com", None);
        assert_eq!(format_segments(&segs, &absent, &fields), "example.com");
    }

    #[test]
    fn render_group_all_present_requires_every_ref() {
        // Layout: u32@0, u16@4, u8@6, bitmap@7.
        let fields = parse_format("%u32:code %u16?:status %u8?:retries").unwrap();
        let segs = parse_display_format("{code}{? {status}/{retries}?}", &fields).unwrap();
        let mut data = vec![0u8; 8];
        data[..4].copy_from_slice(&7u32.to_le_bytes());
        data[4..6].copy_from_slice(&200u16.to_le_bytes());
        data[6] = 3;

        data[7] = 0b11;
        assert_eq!(format_segments(&segs, &data, &fields), "7 200/3");
        // One absent takes the whole group, separator included.
        data[7] = 0b01;
        assert_eq!(format_segments(&segs, &data, &fields), "7");
    }

    #[test]
    fn render_group_nested_keeps_the_outer_text() {
        let fields = parse_format("%u32:code %u16?:status %u8?:retries").unwrap();
        let segs =
            parse_display_format("{code}{? {status}{? after {retries}?}?}", &fields).unwrap();
        let mut data = vec![0u8; 8];
        data[..4].copy_from_slice(&7u32.to_le_bytes());
        data[4..6].copy_from_slice(&200u16.to_le_bytes());
        data[6] = 3;

        data[7] = 0b11;
        assert_eq!(format_segments(&segs, &data, &fields), "7 200 after 3");
        // The inner group goes; the outer one stays.
        data[7] = 0b01;
        assert_eq!(format_segments(&segs, &data, &fields), "7 200");
    }

    #[test]
    fn render_group_on_short_data_reports_the_field_error() {
        // Data ends before the presence bitmap: the condition counts as
        // met so the field renderer surfaces `<error>`, matching how
        // DefaultFields treats an unreadable presence bit.
        let fields = parse_format("%u16?:status").unwrap();
        let segs = parse_display_format("{?status: s={status}?}", &fields).unwrap();
        let data = vec![0u8; 2];
        assert_eq!(format_segments(&segs, &data, &fields), " s=<error>");
    }

    #[test]
    fn var_budget_grants_in_order_until_it_runs_out() {
        // 10 bytes of fixed area, two present strings: each is owed a
        // 2-byte length prefix, leaving 6 for content.
        let mut b = VarBudget::new(20, 10, 2).unwrap();
        assert_eq!(b.remaining(), 6);

        // A greedy first field takes all of it and is cut.
        assert_eq!(b.grant(100), (6, true));
        assert_eq!(b.remaining(), 0);
        // The second still gets its prefix, so it writes an empty
        // string rather than losing its slot.
        assert_eq!(b.grant(4), (0, true));
    }

    #[test]
    fn var_budget_rounds_grants_up_but_never_over() {
        // An odd length asks for one byte more than it needs, so that
        // its block stays even; the extra is padding, not content.
        let mut b = VarBudget::new(100, 0, 1).unwrap();
        assert_eq!(b.grant(5), (5, false));
        assert_eq!(b.remaining(), 98 - 6);

        // An odd remainder cannot be spent to the last byte, or the
        // block would round past what is left.
        let mut b = VarBudget::new(7, 0, 1).unwrap();
        assert_eq!(b.remaining(), 5);
        assert_eq!(b.grant(9), (4, true));
    }

    #[test]
    fn var_budget_refuses_what_cannot_hold_the_prefixes() {
        // Fixed area alone overruns.
        assert!(VarBudget::new(8, 10, 0).is_none());
        // Fixed area fits, but not with a length prefix per field.
        assert!(VarBudget::new(11, 10, 1).is_none());
        assert!(VarBudget::new(12, 10, 1).is_some());
    }

    #[test]
    fn var_budget_with_nothing_variable_only_checks_the_fixed_area() {
        let b = VarBudget::new(10, 10, 0).unwrap();
        assert_eq!(b.remaining(), 0);
    }
}
