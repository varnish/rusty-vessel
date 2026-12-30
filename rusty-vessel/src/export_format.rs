// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Shared on-disk format constants for the streaming binary export.
//!
//! Used by both the exporter ([`Session::export`]) and the importer
//! ([`Session::import`]).
//!
//! [`Session::export`]: crate::client::Session::export
//! [`Session::import`]: crate::client::Session::import
//!
//! ## File layout
//!
//! All multi-byte integers are written in **native** byte order, matching
//! the records embedded inside each transaction. The fixed
//! `ENDIANNESS_SENTINEL` in the header is the canary that lets an importer
//! detect a mismatched-arch file at open time.
//!
//! ```text
//! [ MAGIC (16) | MAJOR (2) | MINOR (2) | SENTINEL (4) |
//!   clean (1) | reserved (7) | start_ms (8) | first_frame_offset (8) |
//!   first_channel_offset (8) | source_id (u16 len + bytes) |
//!   generation (2) |
//!   channel_count (4) |
//!   channels (each: id u32 + xid u64 + level u8 + channel name) |
//!   body (starts at first_frame_offset): parts ... | END frame ]
//!
//! part: TAG_CONNECTED frame | frames ... |
//!       [TAG_DISCONNECTED frame | frames between the parts ...]
//! ```
//!
//! A file holds a part for each server the exporting session read, in
//! turn: `TAG_CONNECTED` starts a part, `TAG_DISCONNECTED` ends it, and
//! the last part may end without one. The body starts with
//! `TAG_CONNECTED`, and every later one follows a `TAG_DISCONNECTED`.
//! Record ids resolve against the current part's registry tables.
//! Between a `TAG_DISCONNECTED` and the next `TAG_CONNECTED` or `END`
//! come only frames that need no part's tables: the capture's notes,
//! `TAG_WAITING` and `TAG_CHANNEL`.
//!
//! The generation is 1 for an export of a live session, and one more
//! than the imported file's for an export of an import.
//!
//! ## Channels
//!
//! The file declares each of its channels once, under the id its
//! `TAG_CHANNEL_RECORD` frames carry: the header lists the ones the
//! exporting session held when the export started, and a `TAG_CHANNEL`
//! frame declares each later one ahead of its first record. A
//! declaration holds in every part, and a file never reuses a channel
//! id. A declaration gives the channel's xid, level and name. A channel
//! name is its category and its label, each `u16 len +
//! bytes`, the label empty for none. The `TAG_CHANNEL` frames form a
//! forward chain rooted at the header's `first_channel_offset`, which
//! is 0 until the first is written, then patched; each frame's
//! `next_channel_offset` links the next the same way, strictly forward
//! and across the parts. A pointer past the end of a file cut short
//! ends the chain. The file records no channel joining or leaving.
//!
//! `TAG_CAPTURE_SOURCE` and `TAG_CAPTURE_ENDED` frames record the
//! capture's sources, the queries, channel subscriptions and named
//! channel views of the exporting session and of earlier captures, each
//! by the generation that recorded it and the capturing session's id,
//! and `TAG_DROPPED` frames the matches the server dropped for a query.
//!
//! `first_frame_offset` is computed at header-write time and points at the
//! first body frame; readers can use it to skip past header fields they
//! don't recognise (forward compatibility).
//!
//! Each body frame is `tag (1) | length (4) | payload (length)`. Unknown
//! tags are skipped via `length`.
//!
//! ## Registry tables
//!
//! Record-schema lookups are served by a forward-linked chain of
//! `TAG_REGISTRY_TABLE` frames for each part. Each frame batches the
//! schemas emitted during a single sync (no reserved headroom). The
//! chain is rooted at the part's `TAG_CONNECTED`, whose
//! `first_table_offset` is 0 until the part's first registry table is
//! emitted, and patched then; each table's payload starts with its
//! `next_table_offset` field, followed by a packed slot array:
//!
//! ```text
//! TAG_REGISTRY_TABLE payload:
//!   next_table_offset: u64        // 0 = end of chain
//!   slots[]: { id: u16, offset: u64 }   // 10 bytes each
//! ```
//!
//! Slot count is derived from the frame payload length: `(len - 8) / 10`.
//! Each `offset` points at the payload of the corresponding
//! `TAG_SCHEMA_BODY` frame. Chain pointers are strictly forward
//! (monotonically increasing offsets); readers reject violations, and
//! take a pointer past the end of a file cut short as the chain's end.

/// File magic, padded with NULs to a 16-byte width.
pub const MAGIC: [u8; 16] = *b"RUSTY-VESSEL\0\0\0\0";

/// Major export file format version. Bumped on incompatible layout changes.
pub const MAJOR_VERSION: u16 = 7;

/// Minor export file format version. Bumped on backwards-compatible additions.
pub const MINOR_VERSION: u16 = 0;

/// Byte-order sentinel. Importers compare the on-disk value (read as a
/// native-endian `u32`) against this constant to detect cross-arch files.
pub const ENDIANNESS_SENTINEL: u32 = 0x01020304;

/// Body frame tag: bincode-encoded `RecordSchema`.
pub const TAG_SCHEMA_BODY: u8 = 0x01;

/// Body frame tag: one transaction tree (`txn_count` then per-entry header
/// + record region).
pub const TAG_TXN_TREE: u8 = 0x02;

/// Body frame tag: one channel record. Payload is `channel_id (u32) |
/// record id (u16) | timestamp_ms (u64) | data_len (u32) | data`.
pub const TAG_CHANNEL_RECORD: u8 = 0x03;

/// Body frame tag: one registry table in the schema-lookup chain.
/// Payload is `next_table_offset (u64)` followed by packed
/// `(id u16, offset u64)` slots.
pub const TAG_REGISTRY_TABLE: u8 = 0x04;

/// Body frame tag: a channel of the file. Payload is
/// `next_channel_offset (u64) | channel_id (u32) | xid (u64) | level (u8)
/// | category (u16 len + bytes) | label (u16 len + bytes)`: the next
/// declaration's offset, 0 until it is written, the id the file's records
/// name the channel by, its xid and level, and its name, the label empty
/// for none.
pub const TAG_CHANNEL: u8 = 0x05;

/// Body frame tag: a source joins the capture. Payload is
/// `timestamp_ms (u64) | generation (u16) | id (u64) | kind (u8) | text
/// (u16 len + bytes)`: when, the generation that recorded it, the
/// capturing session's id for it, one of the `SOURCE_*` values, and the
/// query's expression, the subscription's pattern or the view's channel
/// name as [`capture_text`] makes it.
pub const TAG_CAPTURE_SOURCE: u8 = 0x09;

/// Body frame tag: a source leaves the capture. Payload is
/// `timestamp_ms (u64) | generation (u16) | id (u64)`, naming a source an
/// earlier `TAG_CAPTURE_SOURCE` declared.
pub const TAG_CAPTURE_ENDED: u8 = 0x0A;

/// Body frame tag: the server dropped matches of a query of the
/// capture. Payload is `timestamp_ms (u64) | generation (u16) | id (u64)
/// | count (u64)`, naming a query an earlier `TAG_CAPTURE_SOURCE`
/// declared.
pub const TAG_DROPPED: u8 = 0x0B;

/// `TAG_CAPTURE_SOURCE` kind: a query.
pub const SOURCE_QUERY: u8 = 0;

/// `TAG_CAPTURE_SOURCE` kind: a query with context.
pub const SOURCE_CONTEXT_QUERY: u8 = 1;

/// `TAG_CAPTURE_SOURCE` kind: a channel subscription.
pub const SOURCE_SUBSCRIPTION: u8 = 2;

/// `TAG_CAPTURE_SOURCE` kind: a channel view.
pub const SOURCE_VIEW: u8 = 3;

/// `text` as a capture note holds it: printable ASCII and spaces only,
/// each run of whitespace one space and any other character `?`, cut to
/// 65535 bytes.
pub fn capture_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(u16::MAX as usize));
    let mut in_space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
            continue;
        }
        in_space = false;
        out.push(if c.is_ascii_graphic() { c } else { '?' });
    }
    out.truncate(u16::MAX as usize);
    out
}

/// Body frame tag: a part starts, the session connected to a server.
/// Payload is `timestamp_ms (u64) | server_id (u32) |
/// first_table_offset (u64) | protocol_major (u32) | protocol_minor
/// (u32) | format_version (u32) | library_version | name | info`, each
/// string `u16 len + bytes`: when the part starts, which is the
/// reconnect's time or, in the first part, the export's start; the
/// server instance; the part's first registry table, 0 for none; and
/// what the server said in its greeting, `info` empty for none. A
/// reader ignores bytes after `info`.
pub const TAG_CONNECTED: u8 = 0x07;

/// Byte offset of `first_table_offset` in a `TAG_CONNECTED` payload.
pub const CONNECTED_FIRST_TABLE_OFFSET: u64 = 8 + 4;

/// Body frame tag: a part ends, the connection to its server ended.
/// Payload is `timestamp_ms (u64) | reason (u8) | message (u16 len +
/// bytes)`: when the session found the connection ended, the
/// `DisconnectReason` byte, and the message, empty for none.
pub const TAG_DISCONNECTED: u8 = 0x08;

/// Body frame tag: the session waits for the next server, between the
/// parts. Payload is `timestamp_ms (u64) | state (u8)`: when the
/// connector's state changed, and one of the `WAITING_*` values.
pub const TAG_WAITING: u8 = 0x0C;

/// `TAG_WAITING` state: no socket at the path.
pub const WAITING_NO_SOCKET: u8 = 1;

/// `TAG_WAITING` state: a socket at the path that nothing listens on.
pub const WAITING_NOT_LISTENING: u8 = 2;

/// `TAG_WAITING` state: the server's listen queue is full.
pub const WAITING_QUEUE_FULL: u8 = 3;

/// `TAG_WAITING` state: in the listen queue, waiting for the server to
/// accept.
pub const WAITING_QUEUED: u8 = 4;

/// `TAG_WAITING` state: the server closed the connection before the
/// handshake completed.
pub const WAITING_CLOSED: u8 = 5;

/// Body frame tag: end-of-stream marker. Empty payload.
pub const TAG_END: u8 = 0xFF;

/// Bytes prefixing every body frame: tag (1) + length (4).
pub const FRAME_HEADER_LEN: u64 = 5;

/// Byte width of one packed registry-table slot: `(id u16, offset u64)`.
pub const REGISTRY_SLOT_SIZE: u64 = 10;

/// Flag bit: the entry's records start at its chain's first node.
pub const FLAG_STARTS_CHAIN: u32 = 1 << 0;

/// Flag bit: the entry's chain had ended when it was exported, so its
/// records are all the chain's records.
pub const FLAG_ENDS_CHAIN: u32 = 1 << 1;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_text_keeps_one_line_of_printable_ascii() {
        assert_eq!(capture_text("ReqURL ~ \"/api\""), "ReqURL ~ \"/api\"");
        assert_eq!(capture_text("a and\n\t  b\r\n"), "a and b ");
        assert_eq!(capture_text("caf\u{e9} \u{0}x"), "caf? ?x");
        let long = capture_text(&"x".repeat(70_000));
        assert_eq!(long.len(), u16::MAX as usize);
        // Mapping its own output changes nothing.
        let mapped = capture_text("a\n\u{e9}b");
        assert_eq!(capture_text(&mapped), mapped);
    }
}
