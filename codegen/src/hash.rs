// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Per-record canonical hashing.
//!
//! Reduces a record's binary contract - FORMAT_VERSION, name, once
//! flag, and the format string (verbatim) - to a 24-bit SHA-256
//! truncation rendered as 6 lowercase hex characters.
//!
//! The exact byte sequence hashed is the contract: any change to the
//! canonical-form layout invalidates every previously-generated
//! header.

use std::fmt::Write;

use sha2::{Digest, Sha256};

use crate::schema::RecordEntry;

/// 6 lowercase hex chars (24 bits of SHA-256) over the canonical
/// per-record byte sequence.
pub fn record_hash(format_version: u32, record: &RecordEntry, format: Option<&str>) -> String {
    let mut h = Sha256::new();
    h.update(format_version.to_le_bytes());
    h.update(record.name.as_bytes());
    h.update([0u8]);
    h.update([u8::from(record.once)]);
    h.update(format.unwrap_or("").as_bytes());
    h.update([0u8]);
    let digest = h.finalize();
    let mut out = String::with_capacity(6);
    for b in &digest[..3] {
        write!(out, "{b:02x}").unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn hash_is_6_hex_chars() {
        let h = record_hash(1, &rec("temperature"), Some("%f32:value"));
        assert_eq!(h.len(), 6);
        assert!(
            h.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase())
        );
    }

    #[test]
    fn golden_locks_algorithm() {
        // Locks in the exact canonicalization & truncation. Any change
        // here means existing generated headers are now stale, so
        // changing this test is intentional and breaking.
        assert_eq!(
            record_hash(1, &rec("temperature"), Some("%f32:value %u8:unit")),
            "c4ce53",
        );
        assert_eq!(record_hash(1, &rec("temperature"), None), "7b51b2");
    }

    #[test]
    fn name_change_changes_hash() {
        let a = record_hash(1, &rec("temperature"), Some("%f32:v"));
        let b = record_hash(1, &rec("pressure"), Some("%f32:v"));
        assert_ne!(a, b);
    }

    #[test]
    fn format_change_changes_hash() {
        let a = record_hash(1, &rec("r"), Some("%f32:v"));
        let b = record_hash(1, &rec("r"), Some("%f64:v"));
        assert_ne!(a, b);
    }

    #[test]
    fn once_change_changes_hash() {
        let mut r = rec("r");
        let a = record_hash(1, &r, Some("%f32:v"));
        r.once = true;
        let b = record_hash(1, &r, Some("%f32:v"));
        assert_ne!(a, b);
    }

    #[test]
    fn format_version_change_changes_hash() {
        let r = rec("r");
        assert_ne!(
            record_hash(1, &r, Some("%f32:v")),
            record_hash(2, &r, Some("%f32:v")),
        );
    }

    #[test]
    fn doc_change_does_not_change_hash() {
        let mut r = rec("r");
        let a = record_hash(1, &r, Some("%f32:v"));
        r.doc = Some("anything".into());
        r.display = Some("{v}".into());
        let b = record_hash(1, &r, Some("%f32:v"));
        assert_eq!(a, b);
    }

    #[test]
    fn unlisted_change_does_not_change_hash() {
        let mut r = rec("r");
        let a = record_hash(1, &r, Some("%f32:v"));
        r.unlisted = true;
        let b = record_hash(1, &r, Some("%f32:v"));
        assert_eq!(
            a, b,
            "unlisted is a documentation-surface property, so flipping it \
             must not invalidate a producer's generated header"
        );
    }

    // Field-level docs aren't tested here: `record_hash` doesn't see
    // `RecordEntry.fields` at all (it takes the constructed format
    // string instead), so they're excluded by the signature.
}
