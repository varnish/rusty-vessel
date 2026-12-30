// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

/// Bounds checking macro that is active in debug builds or when the
/// `strict-bounds` feature is enabled.
#[cfg(any(debug_assertions, feature = "strict-bounds"))]
macro_rules! bounds_check {
    ($cond:expr, $msg:literal $(, $($arg:tt)*)?) => {
        assert!($cond, $msg $(, $($arg)*)?);
    };
}

/// Bounds checking macro that is a no-op in release builds without
/// the `strict-bounds` feature.
#[cfg(not(any(debug_assertions, feature = "strict-bounds")))]
macro_rules! bounds_check {
    ($cond:expr, $msg:literal $(, $($arg:tt)*)?) => {
        // No-op in release builds without strict-bounds feature
    };
}

pub(crate) use bounds_check;

use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// Binary record-format version. Bumped whenever the wire format
/// changes in a backward-incompatible way. Independent of semver:
/// semver tracks marketing/source compatibility, while this tracks
/// the binary record-format contract between codegen-emitted C and
/// the runtime. Codegen embeds the value it generated against, and
/// the runtime asserts a match on each record-type registration.
pub const FORMAT_VERSION: u32 = 6;

/// Offset of a `%t` record's `[u8 prefix_len][u8 delimiter_len]`
/// header. The one-byte truncation bitmap leads the payload, so the
/// header - and with it the text field's own descriptor offset - starts
/// one byte in.
pub const TEXT_HEADER_OFFSET: usize = 1;

/// Size of that header, after which the prefix, delimiter and value
/// bytes follow back to back.
pub const TEXT_HEADER_SIZE: usize = 2;

/// Split a text record's `text` at its first `sep`, returning the prefix
/// and delimiter lengths. The prefix is the 1 to 255 bytes before `sep`;
/// the delimiter is `sep` and the spaces and tabs after it, at most 255
/// bytes; the value is the rest. Both lengths are zero when `sep` is
/// absent, first, or more than 255 bytes in.
///
/// The codegen-emitted `rusty_vessel_text_split` is this in C, and the two
/// must stay identical.
pub fn text_split(text: &[u8], sep: u8) -> (u8, u8) {
    let Some(p) = text.iter().position(|&b| b == sep) else {
        return (0, 0);
    };
    if p == 0 || p > u8::MAX as usize {
        return (0, 0);
    }
    let blanks = text[p + 1..]
        .iter()
        .take(u8::MAX as usize - 1)
        .take_while(|&&b| b == b' ' || b == b'\t')
        .count();
    (p as u8, (1 + blanks) as u8)
}

// # Memory Layout
//
// Each node is a fixed-size block with the following layout:
//
// ```text
// ┌─────────────────────────────────────────────────────────────┐
// │                        NodeHeader                           │
// │  - refs, tree_refs (refcounting)                            │
// │  - xid, timestamp, next, prev, parent                       │
// │  - front (offset to next record position)                   │
// │  - links (count of child links)                             │
// │  - flags (starts_chain, ends_chain)                         │
// ├─────────────────────────────────────────────────────────────┤
// │                      Payload Region                         │
// │                                                             │
// │  ┌─── Records grow FORWARD ────▶                            │
// │  │                                                          │
// │  │ RecordMarker 0 (marker, timestamp_delta)                 │
// │  │ Record 0 data (variable length, 8-byte aligned)          │
// │  │ RecordMarker 1                                           │
// │  │ Record 1 data                                            │
// │  │ ...                                                      │
// │  │                                                          │
// │  │           ◀─── Available Space ───▶                      │
// │  │                                                          │
// │  │                                             ◀─── Links   │
// │  │                                    grow BACKWARD ───┐    │
// │  │                                                     │    │
// │  │                                        Link 2       │    │
// │  │                                        Link 1       │    │
// │  │                                        Link 0       │    │
// └─────────────────────────────────────────────────────────────┘
//                                                       node_size
// ```
//
// ## Invariants
//
// 1. **Alignment**: All structures are 8-byte aligned
// 2. **Non-overlapping**: Records and Links regions must not overlap
// 3. **Bounds**:
//    - front offset + sizeof(RecordMarker) <= node_size - sizeof(NodeHeader) - (links * sizeof(Link))
// 4. **Space formula**:
//    available = node_size - sizeof(NodeHeader) - front - sizeof(RecordMarker) - (links * sizeof(Link))
// 5. **Atomicity**:
//    - Record visible when marker is non-None (Release ordering)
//    - Link accessible when links count includes it (Release ordering)

pub type Xid = NonZeroU64;
pub type NodeIdx = NonZeroU32;
pub type RefCount = AtomicI32;
pub type RecordId = NonZeroU16;

/// Reserved `RecordId` used by the record-type registry channel.
/// User-assigned record types start at 2.
pub const RECORD_REGISTRY_ID: RecordId = NonZeroU16::new(1).unwrap();

/// Atomic version of `Option<Xid>` with same size as `AtomicU64`.
/// Uses 0 internally to represent None, nonzero values for Some(Xid).
#[repr(transparent)]
#[derive(Debug)]
pub struct AtomicXid(AtomicU64);
impl AtomicXid {
    #[inline]
    pub fn new(val: Option<Xid>) -> Self {
        Self(AtomicU64::new(val.map_or(0, |v| v.get())))
    }
    #[inline]
    pub fn load(&self, order: Ordering) -> Option<Xid> {
        NonZeroU64::new(self.0.load(order))
    }
    #[inline]
    pub fn store(&self, val: Option<Xid>, order: Ordering) {
        self.0.store(val.map_or(0, |v| v.get()), order)
    }
    #[inline]
    pub fn swap(&self, val: Option<Xid>, order: Ordering) -> Option<Xid> {
        NonZeroU64::new(self.0.swap(val.map_or(0, |v| v.get()), order))
    }
    #[inline]
    pub fn compare_exchange(
        &self,
        current: Option<Xid>,
        new: Option<Xid>,
        success: Ordering,
        failure: Ordering,
    ) -> Result<Option<Xid>, Option<Xid>> {
        self.0
            .compare_exchange(
                current.map_or(0, |v| v.get()),
                new.map_or(0, |v| v.get()),
                success,
                failure,
            )
            .map(NonZeroU64::new)
            .map_err(NonZeroU64::new)
    }
}

/// Atomic version of `Option<NodeIdx>` with same size as `AtomicU32`.
/// Uses 0 internally to represent None, nonzero values for Some(NodeIdx).
#[repr(transparent)]
#[derive(Debug)]
pub struct AtomicNodeIdx(AtomicU32);
impl AtomicNodeIdx {
    #[inline]
    pub fn new(val: Option<NodeIdx>) -> Self {
        Self(AtomicU32::new(val.map_or(0, |v| v.get())))
    }
    #[inline]
    pub fn load(&self, order: Ordering) -> Option<NodeIdx> {
        NonZeroU32::new(self.0.load(order))
    }
    #[inline]
    pub fn store(&self, val: Option<NodeIdx>, order: Ordering) {
        self.0.store(val.map_or(0, |v| v.get()), order)
    }
    #[inline]
    pub fn swap(&self, val: Option<NodeIdx>, order: Ordering) -> Option<NodeIdx> {
        NonZeroU32::new(self.0.swap(val.map_or(0, |v| v.get()), order))
    }
    #[inline]
    pub fn compare_exchange(
        &self,
        current: Option<NodeIdx>,
        new: Option<NodeIdx>,
        success: Ordering,
        failure: Ordering,
    ) -> Result<Option<NodeIdx>, Option<NodeIdx>> {
        self.0
            .compare_exchange(
                current.map_or(0, |v| v.get()),
                new.map_or(0, |v| v.get()),
                success,
                failure,
            )
            .map(NonZeroU32::new)
            .map_err(NonZeroU32::new)
    }
}

/// A log record marker
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Marker {
    pub id: RecordId,
    pub length: u16,
}
impl Marker {
    #[inline]
    fn to_u32(self) -> u32 {
        (self.id.get() as u32) | ((self.length as u32) << 16)
    }
    #[inline]
    fn from_u32(value: u32) -> Option<Self> {
        if value == 0 {
            return None;
        }
        let id = RecordId::new((value & 0xFFFF) as u16).unwrap();
        let length = (value >> 16) as u16;
        Some(Self { id, length })
    }
}

/// Atomic version of `Option<Marker>` with same size as `AtomicU32`.
/// Uses 0 internally to represent None (both fields zero), nonzero values for Some(Record).
#[repr(transparent)]
#[derive(Debug)]
pub struct AtomicMarker(AtomicU32);
impl AtomicMarker {
    #[inline]
    pub fn new(val: Option<Marker>) -> Self {
        Self(AtomicU32::new(val.map_or(0, |v| v.to_u32())))
    }
    #[inline]
    pub fn load(&self, order: Ordering) -> Option<Marker> {
        Marker::from_u32(self.0.load(order))
    }
    #[inline]
    pub fn store(&self, val: Option<Marker>, order: Ordering) {
        self.0.store(val.map_or(0, |v| v.to_u32()), order)
    }
    #[inline]
    pub fn swap(&self, val: Option<Marker>, order: Ordering) -> Option<Marker> {
        Marker::from_u32(self.0.swap(val.map_or(0, |v| v.to_u32()), order))
    }
    #[inline]
    pub fn compare_exchange(
        &self,
        current: Option<Marker>,
        new: Option<Marker>,
        success: Ordering,
        failure: Ordering,
    ) -> Result<Option<Marker>, Option<Marker>> {
        self.0
            .compare_exchange(
                current.map_or(0, |v| v.to_u32()),
                new.map_or(0, |v| v.to_u32()),
                success,
                failure,
            )
            .map(Marker::from_u32)
            .map_err(Marker::from_u32)
    }
}

/// A log record header/marker
#[derive(Debug)]
#[repr(C, align(8))]
pub struct RecordMarker {
    pub marker: AtomicMarker,
    pub timestamp_delta_millis: AtomicU32,
}

#[derive(Debug)]
#[repr(C)]
pub struct Link {
    pub xid: Xid,
    pub idx: NodeIdx,
}

#[repr(C)]
#[derive(Debug)]
pub struct NodeHeader {
    // The reference counts must come first
    pub refs: RefCount,
    pub tree_refs: RefCount,

    pub xid: AtomicXid, // Note: Used as offset_of target
    pub timestamp: AtomicU64,
    pub next: AtomicNodeIdx,
    pub prev: AtomicNodeIdx,
    pub parent_xid: AtomicXid,
    pub parent: AtomicNodeIdx,
    pub front: AtomicU32,
    pub starts_chain: AtomicBool,
    pub ends_chain: AtomicBool,
    pub links: AtomicU8,
    pub level: AtomicU8,
}
impl NodeHeader {
    #[inline]
    pub const fn minimum_size() -> usize {
        size_of::<NodeHeader>() + size_of::<RecordMarker>()
    }

    #[inline]
    pub const fn record_size(len: usize) -> usize {
        (len + size_of::<RecordMarker>()).next_multiple_of(8)
    }

    /// Largest record body that fits in `space` bytes - the inverse of
    /// [`Self::record_size`]. Node space is invariantly 8-aligned, so
    /// `record_size(max_body(space)) == space` with no slack left over.
    #[inline]
    pub const fn max_body(space: usize) -> usize {
        space.saturating_sub(size_of::<RecordMarker>())
    }

    /// [`Self::max_body`] for a budget not known to be 8-aligned: the
    /// budget buys whole records, so one falling between two multiples
    /// of 8 buys the lower. Records round that way in storage anyway.
    #[inline]
    pub const fn max_body_within(limit: usize) -> usize {
        Self::max_body(Self::normal_size(limit))
    }

    #[inline]
    pub const fn normal_size(node_size: usize) -> usize {
        node_size & !(8 - 1)
    }

    #[inline]
    pub const fn initial_space(node_size: usize) -> usize {
        Self::normal_size(node_size)
            .saturating_sub(size_of::<NodeHeader>() + size_of::<RecordMarker>())
    }

    #[inline]
    pub const fn first_marker(header: NonNull<Self>) -> NonNull<RecordMarker> {
        const {
            assert!(align_of::<NodeHeader>() == 8);
            assert!(align_of::<RecordMarker>() == 8);
        }
        unsafe { header.add(1).cast() }
    }

    #[inline]
    pub const fn next_marker(
        marker: NonNull<RecordMarker>,
        record_len: usize,
    ) -> NonNull<RecordMarker> {
        unsafe { marker.byte_add(Self::record_size(record_len)) }
    }

    #[inline]
    pub const fn link(header: NonNull<Self>, node_size: usize, link: usize) -> NonNull<Link> {
        const {
            assert!(align_of::<Link>() == 8);
        }

        unsafe {
            header
                .cast::<Link>()
                .byte_add(Self::normal_size(node_size))
                .sub(link + 1)
        }
    }

    /// Slice the live records region of a node: bytes from `first_marker`
    /// up to (but not including) the terminator marker that sits at
    /// `first_marker + front`.
    ///
    /// # Safety
    /// `header` must point to a live `NodeHeader`. The caller must
    /// constrain the returned slice's lifetime so it does not outlive
    /// the underlying allocation.
    #[inline]
    pub unsafe fn record_region<'a>(header: NonNull<Self>) -> &'a [u8] {
        let front = unsafe { header.as_ref() }.front.load(Ordering::Acquire) as usize;
        let first = Self::first_marker(header);
        unsafe { std::slice::from_raw_parts(first.as_ptr().cast::<u8>(), front) }
    }
}

// ---------------------------------------------------------------------------
// Connection slot - per-connection shared memory
// ---------------------------------------------------------------------------

/// Reason for disconnect, written by the server into a per-connection shared
/// memory slot. The default (zero) value is `NotSet`. If the server crashes
/// without writing a specific reason, the client sees `NotSet` and can
/// infer that the server died unexpectedly.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, num_enum::TryFromPrimitive)]
pub enum DisconnectReason {
    /// No reason has been written yet (default/zero-initialized value).
    NotSet = 0,
    /// Server shut down cleanly.
    Shutdown = 1,
    /// Client violated the protocol.
    ProtocolViolation = 2,
    /// Client disconnected cleanly.
    ClientDisconnect = 3,
    /// An internal error occurred (IO failure, unexpected state, etc.).
    InternalError = 4,
    /// Client sent a refcount operation that violated tracking invariants.
    RefCountViolation = 5,
    /// Disconnect reason could not be determined (slot reused or unrecognized
    /// reason byte). Only constructed client-side, never written by the server.
    Unknown = 6,
    /// Server explicitly tripped this connection. The client should abort.
    Tripwire = 7,
    /// Server ended this connection, and keeps running.
    ConnectionShutdown = 8,
}

/// Maximum length of the disconnect message buffer including the null
/// terminator: 128 usable characters + 1 byte for '\0'.
pub const DISCONNECT_MESSAGE_MAX: usize = 129;

/// Why a connection ended, plus an optional human-readable message, held in
/// shared memory. The raw counterpart of the client-side `DisconnectInfo`.
///
/// The `reason` byte is stored with `Release` ordering by the server. The
/// client reads it with `Acquire`, which ensures the `message` bytes written
/// before the store are visible.
#[repr(C)]
pub struct DisconnectStatus {
    pub reason: AtomicU8,
    pub message: [u8; DISCONNECT_MESSAGE_MAX],
}

impl DisconnectStatus {
    /// Publish a reason and optional message. Writes the message first, then
    /// stores the reason with `Release` so a client's `Acquire` load of the
    /// reason byte also publishes the message bytes.
    pub(crate) fn publish(&self, reason: DisconnectReason, message: Option<&str>) {
        if let Some(msg) = message {
            let buf = self.message.as_ptr() as *mut u8;
            let msg_bytes = msg.as_bytes();
            let len = msg_bytes.len().min(DISCONNECT_MESSAGE_MAX - 1);

            // Safety: written before the Release store below, which is what the
            // client's Acquire load of `reason` synchronizes with.
            unsafe {
                std::ptr::copy_nonoverlapping(msg_bytes.as_ptr(), buf, len);
                buf.add(len).write(0);
            }
        }
        self.reason.store(reason as u8, Ordering::Release);
    }
}

/// A status slot in shared memory. One per connection, plus one server-wide
/// slot (allocated with a sentinel `connection_id`) that clients consult as a
/// fallback: a cheap shutdown flags `Shutdown` there instead of writing every
/// connection's slot.
#[repr(C, align(8))]
pub struct ConnectionSlot {
    pub connection_id: u64,
    pub disconnect: DisconnectStatus,
}

#[cfg(test)]
mod tests {
    use super::text_split;

    #[test]
    fn text_split_cases() {
        let k255 = format!("{}: v", "k".repeat(255));
        let k256 = format!("{}: v", "k".repeat(256));
        let blanks = format!("k:{}v", " ".repeat(300));
        let cases: &[(&[u8], u8, (u8, u8))] = &[
            (b"key: v", b':', (3, 2)),
            (b"key:v", b':', (3, 1)),
            (b"key:  \tv", b':', (3, 4)),
            (b"a: b: c", b':', (1, 2)),
            (b"word1 word2: word3", b':', (11, 2)),
            (b"key:", b':', (3, 1)),
            (b"key:   ", b':', (3, 4)),
            (b"no separator", b':', (0, 0)),
            (b":leading", b':', (0, 0)),
            (b"", b':', (0, 0)),
            (k255.as_bytes(), b':', (255, 2)),
            (k256.as_bytes(), b':', (0, 0)),
            (blanks.as_bytes(), b':', (1, 255)),
            (b"a=b: c", b'=', (1, 1)),
        ];
        for &(text, sep, want) in cases {
            assert_eq!(
                text_split(text, sep),
                want,
                "{:?}",
                String::from_utf8_lossy(text)
            );
        }
    }
}
