// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

#![allow(non_camel_case_types)]
#![allow(clippy::missing_safety_doc)]

use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::mem::MaybeUninit;
use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::raw::{c_char, c_int, c_void};
use std::path::Path;
use std::ptr::{NonNull, null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::{Result, bail};

mod lib {
    pub use rusty_vessel::channel::{
        Channel as LibChannel, ChannelCategory as LibChannelCategory,
        ChannelName as LibChannelName, ChannelRegistry as LibChannelRegistry,
        RegistryError as ChannelRegistryError,
    };
    pub use rusty_vessel::client::{
        CaptureNote as LibCaptureNote, ChannelId as LibChannelId,
        ChannelOptions as LibChannelOptions, Connection as LibConnection, Event as LibEvent,
        LiveSession as LibLiveSession, QueryOptions as LibQueryOptions,
        ReplayMode as LibReplayMode, Session as LibSession,
    };
    pub use rusty_vessel::counters::CounterArea as LibCounterArea;
    pub use rusty_vessel::node::Chain;
    pub use rusty_vessel::node::local::{LogTime, NodeError};
    pub use rusty_vessel::node::{
        FieldDescriptor as LibFieldDescriptor, FieldError as LibFieldError,
        FieldType as LibFieldType, RecordMeta as LibRecordMeta,
    };
    pub use rusty_vessel::query::{CompiledQuery as LibCompiledQuery, QueryExpr};
    pub use rusty_vessel::registry::{
        DumpOptions, RecordSpec as LibRecordSpec, RegistrationError as RecordRegistrationError,
        dump_schema, to_json as schema_to_json, to_toml as schema_to_toml,
    };
    pub use rusty_vessel::render::{
        RecordLine as LibRecordLine, RecordPayload as LibRecordPayload, Render as LibRender,
        RenderOptions as LibRenderOptions, Renderer as LibRenderer,
    };
    pub use rusty_vessel::server::{
        ConnectionSnapshot, Server as LibServer, ServerCounters as LibServerCounters,
        ServerSettings as LibServerSettings,
    };
    pub use rusty_vessel::transaction::TransactionMut as LibTransactionMut;
}

/// Binary record-format version. Bumped whenever the wire format
/// changes in a backward-incompatible way. Codegen embeds the value
/// it generated against; the runtime asserts a match on each
/// record-type registration via `RUSTY_VESSEL_RecordSpec_new`.
// Duplicated as a literal here (rather than `rusty_vessel::FORMAT_VERSION`) so
// cbindgen can emit `#define RUSTY_VESSEL_FORMAT_VERSION <version>`; cbindgen
// does not follow cross-crate constant references. The static assertion
// below guarantees the two values stay in sync.
pub const FORMAT_VERSION: u32 = 6;
const _: () = assert!(FORMAT_VERSION == rusty_vessel::FORMAT_VERSION);

/// Sentinel value passed as `backlog_depth` to
/// `RUSTY_VESSEL_Log_new_channel` to request an unbounded chain (no
/// oldest-node eviction on tail rollover). Any other value caps the
/// chain to that many nodes.
pub const BACKLOG_UNBOUNDED: u32 = u32::MAX;

/// Sentinel value passed as `timeout_ms` to `RUSTY_VESSEL_Session_poll` to
/// block indefinitely until an event or wake-up arrives. Any other
/// value bounds the wait to that many milliseconds.
pub const POLL_INFINITE: u64 = u64::MAX;

// Column layout of the rendered line grid, mirrored from
// `rusty_vessel::render::layout` so a C consumer composing its own lines can
// align them to the same columns `RUSTY_VESSEL_Event_render` /
// `RUSTY_VESSEL_Record_render` produce. Every line is
// `marker · flag · timestamp · id · name · payload`, single-space separated; the
// `*_W` values are field widths (the tuning knobs) and the `COL_*` values
// are the derived 0-based column positions. Duplicated as literals here
// (cbindgen does not follow cross-crate constants); the static assertions
// below keep them in sync with the library, so tuning the grid there
// fails this crate's build until these are updated to match.

/// Width of the leading marker-glyph field (`*`/`-`/`!`/`=`).
pub const LAYOUT_MARKER_W: u32 = 3;
/// Width of the per-line flag field: `P` when the line opens an event
/// from the past, then `T` when the line's record lost data to
/// truncation.
pub const LAYOUT_FLAG_W: u32 = 2;
/// Column the timestamp field starts at, absolute or delta.
pub const LAYOUT_COL_TIME: u32 = 7;
/// Absolute-timestamp field width (a minimum the ISO stamp is padded to).
pub const LAYOUT_TS_W: u32 = 27;
/// Identity column width (`#{xid}` / `@{channel}`).
pub const LAYOUT_ID_W: u32 = 14;
/// Record-name column width on absolute-timestamp lines.
pub const LAYOUT_NAME_W: u32 = 14;
/// Delta-timestamp field width on the compact in-transaction line.
pub const LAYOUT_DELTA_W: u32 = 9;
/// Record-name field width on the compact in-transaction line.
pub const LAYOUT_TXN_NAME_W: u32 = 17;
/// First content column: identity on absolute-timestamp lines; the compact
/// in-transaction line's payload lands here too.
pub const LAYOUT_COL_ID: u32 = 35;
/// Name column on absolute-timestamp lines; also the header's `<< … >>`.
pub const LAYOUT_COL_NAME: u32 = 50;
/// Payload column on absolute-timestamp lines.
pub const LAYOUT_COL_PAYLOAD: u32 = 65;

// A record costs a node its payload plus a marker, rounded up to an
// alignment boundary. Codegen's `rusty_vessel_payload_budget` needs both
// figures to turn `RUSTY_VESSEL_Server_max_record_size` into the payload a
// writer may fill; the static assertion below ties that arithmetic to
// the library's own.

/// Bytes a record carries beyond its payload.
pub const RECORD_OVERHEAD: usize = 8;
/// Boundary a record's total size is rounded up to.
pub const RECORD_ALIGN: usize = 8;

const _: () = {
    use rusty_vessel::format::NodeHeader;
    assert!(RECORD_OVERHEAD == size_of::<rusty_vessel::format::RecordMarker>());
    // The generated `rusty_vessel_payload_budget` is this expression in C,
    // and has to agree with the library's own inverse of `record_size`. The
    // second value is off a boundary, which is what makes the mask
    // matter.
    assert!((64 & !(RECORD_ALIGN - 1)) - RECORD_OVERHEAD == NodeHeader::max_body_within(64));
    assert!((63 & !(RECORD_ALIGN - 1)) - RECORD_OVERHEAD == NodeHeader::max_body_within(63));
};

const _: () = {
    use rusty_vessel::render::layout as l;
    assert!(LAYOUT_MARKER_W as usize == l::MARKER_W);
    assert!(LAYOUT_FLAG_W as usize == l::FLAG_W);
    assert!(LAYOUT_COL_TIME as usize == l::COL_TIME);
    assert!(LAYOUT_TS_W as usize == l::TS_W);
    assert!(LAYOUT_ID_W as usize == l::ID_W);
    assert!(LAYOUT_NAME_W as usize == l::NAME_W);
    assert!(LAYOUT_DELTA_W as usize == l::DELTA_W);
    assert!(LAYOUT_TXN_NAME_W as usize == l::TXN_NAME_W);
    assert!(LAYOUT_COL_ID as usize == l::COL_ID);
    assert!(LAYOUT_COL_NAME as usize == l::COL_NAME);
    assert!(LAYOUT_COL_PAYLOAD as usize == l::COL_PAYLOAD);
};

/// Bit layout and (un)packing for `RUSTY_VESSEL_RecordId` (int64_t).
///
/// Packing concentrates here so the FFI is the only layer that sees
/// the wire form; library-side record ids stay as `NonZeroU16`.
///
/// Layout (high to low):
/// - bit 63: sign (0 = ok; negative values are `RUSTY_VESSEL_Error` codes)
/// - bits 62..48: 15 reserved bits (zero on emission, ignored on parse)
/// - bits 47..16: 32 bits of `server_id`
/// - bits 15..0: 16 bits of raw record id
mod packed_id {
    use std::num::{NonZeroU16, NonZeroU32};

    const SERVER_SHIFT: u32 = 16;
    const RAW_MASK: i64 = 0xFFFF;
    const SERVER_MASK: i64 = 0xFFFF_FFFF;

    /// Pack a `(server_id, raw_record_id)` pair into a
    /// `RUSTY_VESSEL_RecordId`. Both halves are non-zero by type, so the
    /// packed value is always positive and non-zero.
    pub(crate) fn pack(server_id: u32, raw: NonZeroU16) -> i64 {
        ((server_id as i64) << SERVER_SHIFT) | (raw.get() as i64)
    }

    /// Validate and split a packed value back into its halves. Returns
    /// `None` if the value is zero, negative, or has a zero half.
    pub(crate) fn from_raw(raw: i64) -> Option<(NonZeroU32, NonZeroU16)> {
        if raw <= 0 {
            return None;
        }
        let server = NonZeroU32::new(((raw >> SERVER_SHIFT) & SERVER_MASK) as u32)?;
        let record = NonZeroU16::new((raw & RAW_MASK) as u16)?;
        Some((server, record))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn sid(v: u32) -> u32 {
            v
        }
        fn rid(v: u16) -> NonZeroU16 {
            NonZeroU16::new(v).unwrap()
        }

        #[test]
        fn pack_roundtrip() {
            let packed = pack(sid(0xDEAD_BEEF), rid(0x1234));
            let (s, r) = from_raw(packed).unwrap();
            assert_eq!(s.get(), 0xDEAD_BEEF);
            assert_eq!(r.get(), 0x1234);
        }

        #[test]
        fn layout_matches_spec() {
            let packed = pack(sid(0x1234_5678), rid(0xABCD));
            assert_eq!(packed, 0x1234_5678_ABCD);
        }

        #[test]
        fn max_values_stay_positive() {
            let packed = pack(sid(u32::MAX), rid(u16::MAX));
            assert!(packed > 0);
            let (s, r) = from_raw(packed).unwrap();
            assert_eq!(s.get(), u32::MAX);
            assert_eq!(r.get(), u16::MAX);
        }

        #[test]
        fn from_raw_rejects_zero() {
            assert!(from_raw(0).is_none());
        }

        #[test]
        fn from_raw_rejects_negative() {
            assert!(from_raw(-1).is_none());
        }

        #[test]
        fn from_raw_rejects_zero_server_half() {
            // raw record id present, server_id zero
            assert!(from_raw(0x0001).is_none());
        }

        #[test]
        fn from_raw_rejects_zero_record_half() {
            // server_id present, raw record id zero
            assert!(from_raw(0x1_0000).is_none());
        }
    }
}

// Public-API handle contract.
//
// Opaque handle pointers (`RUSTY_VESSEL_Server *`, `RUSTY_VESSEL_Log *`,
// `RUSTY_VESSEL_RecordSpec *`, `RUSTY_VESSEL_ServerSettings *`,
// `RUSTY_VESSEL_ConnectionList *`) passed as inputs must be non-null, must
// have been obtained from the matching constructor, and must not
// have been passed to the matching destroy/close function. Destroy
// functions take `RUSTY_VESSEL_X **`; the outer pointer must be non-null
// and writable, and the inner handle is consumed and replaced with
// NULL. Violations abort the process.

/// Borrow an opaque handle as `&T` (`handle!(ptr, T)`) or `&mut T`
/// (`handle!(mut ptr, T)`). Asserts the pointer is non-null and that the
/// embedded `magic` field matches `T::MAGIC`.
macro_rules! handle {
    (mut $ptr:expr, $ty:ty) => {{
        assert!(!$ptr.is_null());
        let h = unsafe { &mut *$ptr };
        assert!(h.magic == <$ty>::MAGIC);
        h
    }};
    ($ptr:expr, $ty:ty) => {{
        assert!(!$ptr.is_null());
        let h = unsafe { &*$ptr };
        assert!(h.magic == <$ty>::MAGIC);
        h
    }};
}

/// Take ownership of an opaque handle held through a writable
/// pointer-to-pointer. Asserts the outer and inner pointers, checks
/// the magic, zeroes the magic, NULLs the caller's pointer, and
/// returns the `Box<T>`. Callers that just want to drop it bind the
/// result to `let _`; callers that need to inspect state before drop
/// keep it in scope.
macro_rules! take_handle {
    ($pp:expr, $ty:ty) => {{
        unsafe {
            assert!(!$pp.is_null());
            let p = *$pp;
            assert!(!p.is_null());
            *$pp = std::ptr::null_mut();
            assert!((*p).magic == <$ty>::MAGIC);
            (*p).magic = 0;
            Box::from_raw(p)
        }
    }};
}

thread_local!(
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
);

/// Return the most recent error message reported on this thread as
/// a NUL-terminated C string, or NULL if none.
///
/// The returned pointer is thread-local and is invalidated by the
/// next API call on the same thread.
#[unsafe(no_mangle)]
pub extern "C" fn RUSTY_VESSEL_last_error() -> *const c_char {
    LAST_ERROR.with_borrow(|last_error| {
        if let Some(last_error) = last_error {
            last_error.as_ptr()
        } else {
            std::ptr::null()
        }
    })
}

/// Clear the thread-local last-error string.
#[unsafe(no_mangle)]
pub extern "C" fn RUSTY_VESSEL_last_error_clear() {
    LAST_ERROR.with_borrow_mut(|last_error| last_error.take());
}

/// Displays an error followed by each of its sources, joined by `": "`,
/// so the text a C caller gets carries the whole chain.
struct ErrorChain<'a>(&'a (dyn std::error::Error + 'a));

impl std::fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(e) = source {
            write!(f, ": {e}")?;
            source = e.source();
        }
        Ok(())
    }
}

fn set_last_error(error: &str) {
    LAST_ERROR.with_borrow_mut(|last_error| {
        *last_error = Some(
            CString::new(error).unwrap_or(CString::new("[error contained null byte]").unwrap()),
        );
    });
}

// ===========================================================================
// Diagnostics - the library's log output, delivered to a caller callback
//
// The library reports faults it handles internally (an abnormal
// connection close, a query stream it had to tear down) through the
// Rust `log` facade. Without a sink those reports go nowhere, so an
// embedder that wants to see them registers a callback here.
// ===========================================================================

/// Severity of a diagnostic message, most severe first. The numeric
/// values match Rust's `log::Level`, so `Error < Warn < Info`.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DiagLevel {
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
    Trace = 5,
}

impl From<log::Level> for DiagLevel {
    fn from(level: log::Level) -> Self {
        match level {
            log::Level::Error => DiagLevel::Error,
            log::Level::Warn => DiagLevel::Warn,
            log::Level::Info => DiagLevel::Info,
            log::Level::Debug => DiagLevel::Debug,
            log::Level::Trace => DiagLevel::Trace,
        }
    }
}

impl From<DiagLevel> for log::LevelFilter {
    fn from(level: DiagLevel) -> Self {
        match level {
            DiagLevel::Error => log::LevelFilter::Error,
            DiagLevel::Warn => log::LevelFilter::Warn,
            DiagLevel::Info => log::LevelFilter::Info,
            DiagLevel::Debug => log::LevelFilter::Debug,
            DiagLevel::Trace => log::LevelFilter::Trace,
        }
    }
}

/// Callback receiving one diagnostic message. `target` names the
/// library module that emitted it and `msg` is the message text;
/// neither is NUL-terminated and both are valid only for the duration
/// of the call. The callback runs on whichever thread emitted the
/// message, possibly several at once, so it must be thread-safe.
type DiagCallback =
    unsafe extern "C" fn(level: DiagLevel, target: Txt, msg: Txt, priv_: *mut c_void);

struct DiagSink {
    cb: DiagCallback,
    priv_: *mut c_void,
}

// Safety: the callback contract requires the callback and its private
// pointer to be usable from any thread.
unsafe impl Send for DiagSink {}
unsafe impl Sync for DiagSink {}

static DIAG_SINK: RwLock<Option<DiagSink>> = RwLock::new(None);
static DIAG_LOGGER_INSTALLED: AtomicBool = AtomicBool::new(false);

struct DiagLogger;

impl log::Log for DiagLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let sink = DIAG_SINK.read().unwrap();
        let Some(sink) = sink.as_ref() else {
            return;
        };
        let msg = record.args().to_string();
        unsafe {
            (sink.cb)(
                record.level().into(),
                Txt::from(record.target()),
                Txt::from(msg.as_str()),
                sink.priv_,
            )
        };
    }

    fn flush(&self) {}
}

static DIAG_LOGGER: DiagLogger = DiagLogger;

/// Route the library's diagnostic messages to `cb`, passing `priv_`
/// through on every call, for messages at `max_level` and more severe.
/// Process-global; a later call replaces the earlier callback. A NULL
/// `cb` turns diagnostics off again. Until this is called the library
/// is silent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_set_diag_callback(
    cb: Option<unsafe extern "C" fn(level: DiagLevel, target: Txt, msg: Txt, priv_: *mut c_void)>,
    priv_: *mut c_void,
    max_level: DiagLevel,
) {
    let Some(cb) = cb else {
        log::set_max_level(log::LevelFilter::Off);
        *DIAG_SINK.write().unwrap() = None;
        return;
    };
    if !DIAG_LOGGER_INSTALLED.load(Ordering::Acquire) {
        // The library owns this process's Rust log slot; nothing else
        // in the binary is expected to claim it.
        assert!(log::set_logger(&DIAG_LOGGER).is_ok());
        DIAG_LOGGER_INSTALLED.store(true, Ordering::Release);
    }
    *DIAG_SINK.write().unwrap() = Some(DiagSink { cb, priv_ });
    log::set_max_level(max_level.into());
}

/// Result code returned by API calls. `Ok` is zero; failures are
/// negative so callers can test with `if (rc < 0)`. `Other` is the
/// catch-all for off-category failures with no caller-facing detail;
/// `General` is the catch-all for failures whose description matters,
/// and its contract is that `RUSTY_VESSEL_last_error` is populated.
#[repr(C)]
pub enum Error {
    /// Operation succeeded.
    Ok = 0,
    /// Argument failed validation (NULL, non-UTF-8, or out of range).
    InvalidArg = -1,
    /// Referenced item is not registered.
    NotRegistered = -2,
    /// Capacity exhausted.
    NoSpace = -3,
    /// Looked-up item does not exist.
    NotFound = -4,
    /// Name or ID collides with an existing item.
    AlreadyExists = -5,
    /// Unclassified failure with no caller-facing detail.
    Other = -6,
    /// Failure whose description is available via `RUSTY_VESSEL_last_error`.
    General = -7,
    /// Packed record id belongs to another server instance than the one
    /// operated on.
    WrongInstance = -8,
    /// Caller-supplied size exceeds the capacity available for this kind
    /// of resource (e.g. a record larger than this server's node size).
    /// Retrying with the same size will not succeed; reduce the request
    /// or reconfigure the underlying capacity. Distinct from `NoSpace`,
    /// which is a transient resource-exhaustion signal.
    Oversized = -9,
    /// The server a session reads, or reached, has another name than
    /// `RUSTY_VESSEL_Session_expect_server_name` expects.
    WrongServerName = -10,
}

/// Translate an error code to a static NUL-terminated string. For
/// `General`, returns a signpost; fetch the detail via
/// `RUSTY_VESSEL_last_error`.
#[unsafe(no_mangle)]
pub extern "C" fn RUSTY_VESSEL_Error_str(s: Error) -> *const c_char {
    let bytes: &'static [u8] = match s {
        Error::Ok => b"ok\0",
        Error::InvalidArg => b"invalid argument\0",
        Error::NotRegistered => b"not registered\0",
        Error::NoSpace => b"no space\0",
        Error::NotFound => b"not found\0",
        Error::AlreadyExists => b"already exists\0",
        Error::Other => b"other failure\0",
        Error::General => b"see RUSTY_VESSEL_last_error\0",
        Error::WrongInstance => b"wrong server instance\0",
        Error::Oversized => b"oversized\0",
        Error::WrongServerName => b"wrong server name\0",
    };
    bytes.as_ptr() as *const c_char
}

/// Borrowed byte range as a half-open `[b, e)` pointer pair. An
/// empty range is represented by `b == e`; both may be NULL.
/// `RUSTY_VESSEL_TXT_INIT` is a static initializer for the empty range.
#[repr(C)]
pub struct Txt {
    pub b: *const c_char,
    pub e: *const c_char,
}

impl From<&str> for Txt {
    fn from(string: &str) -> Self {
        let b = string.as_ptr() as *const c_char;
        let e = unsafe { b.add(string.len()) };
        Txt { b, e }
    }
}

/// Construct a `RUSTY_VESSEL_Txt` from a NUL-terminated C string. A NULL
/// `s` produces the canonical empty `Txt` (`b == e == NULL`), which
/// every codegen-emitted helper treats as a zero-length string.
///
/// The returned `Txt` borrows from `s`; the caller must keep the
/// backing storage alive for as long as the `Txt` is used.
// SAFETY: `s`, if non-null, must point to a NUL-terminated byte
// sequence.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Txt_from_str(s: *const c_char) -> Txt {
    if s.is_null() {
        return Txt {
            b: std::ptr::null(),
            e: std::ptr::null(),
        };
    }
    let len = unsafe { CStr::from_ptr(s).to_bytes().len() };
    Txt {
        b: s,
        e: unsafe { s.add(len) },
    }
}

/// Construct a `RUSTY_VESSEL_Txt` from an explicit pointer + length pair.
/// Use this when the byte sequence may contain embedded NULs or
/// when the length is already known. A NULL `p` produces an empty
/// `Txt` regardless of `n`.
///
/// The returned `Txt` borrows from `p`; the caller must keep the
/// backing storage alive for as long as the `Txt` is used.
// SAFETY: `p`, if non-null, must point to at least `n` readable
// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Txt_from_bytes(p: *const c_char, n: usize) -> Txt {
    if p.is_null() {
        return Txt {
            b: std::ptr::null(),
            e: std::ptr::null(),
        };
    }
    Txt {
        b: p,
        e: unsafe { p.add(n) },
    }
}

/// Packed 16-byte IPv6 representation of an IP address used as the
/// `%ip` field parameter in codegen-emitted record-emit functions.
/// IPv4 addresses are stored as `::ffff:a.b.c.d` so the wire layout
/// is always 16 bytes. Construct values with the
/// `RUSTY_VESSEL_Ip_from_*` helpers or, for a declaration that is filled
/// in later, the `RUSTY_VESSEL_IP_INIT` static initializer; the struct is
/// otherwise opaque.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ip {
    pub bytes: [u8; 16],
}

/// Construct a `RUSTY_VESSEL_Ip` from four IPv4 octets in human-readable
/// order. `from_v4_octets(192, 168, 1, 1)` produces
/// `::ffff:192.168.1.1`.
#[unsafe(no_mangle)]
pub extern "C" fn RUSTY_VESSEL_Ip_from_v4_octets(a: u8, b: u8, c: u8, d: u8) -> Ip {
    Ip {
        bytes: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, a, b, c, d],
    }
}

/// Construct a `RUSTY_VESSEL_Ip` from an IPv4 address held in a `uint32_t`
/// whose four bytes are arranged in network byte order in memory.
/// This is the form `struct in_addr.s_addr` already has, so the
/// typical call after `accept()` / `getpeername()` is
/// `RUSTY_VESSEL_Ip_from_v4_be(sin->sin_addr.s_addr)`. To build from a
/// host-order constant use `RUSTY_VESSEL_Ip_from_v4_be(htonl(...))` or
/// `RUSTY_VESSEL_Ip_from_v4_octets(...)` directly.
#[unsafe(no_mangle)]
pub extern "C" fn RUSTY_VESSEL_Ip_from_v4_be(addr_be: u32) -> Ip {
    // `to_ne_bytes` returns the in-memory byte image of `addr_be` on
    // this host, which is exactly the network-order octet layout the
    // contract promises.
    let octets = addr_be.to_ne_bytes();
    Ip {
        bytes: [
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, octets[0], octets[1], octets[2], octets[3],
        ],
    }
}

/// Construct a `RUSTY_VESSEL_Ip` from 16 raw IPv6 octets in network order.
/// This is the form `struct in6_addr.s6_addr` already has. `bytes`
/// must point to at least 16 readable bytes.
// SAFETY: `bytes` must be non-null and point to at least 16
// readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Ip_from_v6_bytes(bytes: *const u8) -> Ip {
    let mut out = [0u8; 16];
    unsafe {
        std::ptr::copy_nonoverlapping(bytes, out.as_mut_ptr(), 16);
    }
    Ip { bytes: out }
}

/// Construct a `RUSTY_VESSEL_Ip` by parsing `s` as either an IPv4 dotted
/// quad or an IPv6 address (RFC 4291). On success writes the
/// resulting `RUSTY_VESSEL_Ip` through `out` and returns `RUSTY_VESSEL_E_OK`.
///
/// Returns `RUSTY_VESSEL_E_INVALID_ARG` if `s` or `out` is NULL, if `s`
/// is not valid UTF-8, or if `s` does not parse as an IP address;
/// `*out` is left untouched on failure. The thread-local
/// `RUSTY_VESSEL_last_error` is not populated for this categorical
/// failure mode.
// SAFETY: `s`, if non-null, must point to a NUL-terminated byte
// sequence; `out`, if non-null, must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Ip_from_str(s: *const c_char, out: *mut Ip) -> Error {
    if s.is_null() || out.is_null() {
        return Error::InvalidArg;
    }
    let Ok(string) = (unsafe { CStr::from_ptr(s) }).to_str() else {
        return Error::InvalidArg;
    };
    let Ok(addr) = string.parse::<std::net::IpAddr>() else {
        return Error::InvalidArg;
    };
    let bytes = match addr {
        std::net::IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
        std::net::IpAddr::V6(v6) => v6.octets(),
    };
    unsafe {
        *out = Ip { bytes };
    }
    Error::Ok
}

/// Snapshot of one connected client. The `Txt` fields borrow from
/// the parent `RUSTY_VESSEL_ConnectionList` and remain valid until the
/// list is destroyed.
#[repr(C)]
pub struct ConnectionInfo {
    pub connection_id: u64,
    pub version_major: u32,
    pub version_minor: u32,
    pub library_version: Txt,
    pub peer_name: Txt,
    pub peer_info: Txt,
}

/// Snapshot of the connection set at the moment
/// `RUSTY_VESSEL_Server_get_connections` was called. Read entries with
/// `RUSTY_VESSEL_ConnectionList_get` and release with
/// `RUSTY_VESSEL_ConnectionList_destroy`.
pub struct ConnectionList {
    magic: u32,
    snapshots: Vec<lib::ConnectionSnapshot>,
}

impl ConnectionList {
    const MAGIC: u32 = 0xc011_115c;

    /// Read connection info at `index` into `*out_info`.
    ///
    /// Returns `false` if `index` is out of range. On `true`, the
    /// `Txt` fields in `out_info` borrow from `list` and are valid
    /// until the list is destroyed.
    // SAFETY: `out_info` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_ConnectionInfo`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ConnectionList_get(
        list: *mut ConnectionList,
        index: usize,
        out_info: *mut ConnectionInfo,
    ) -> bool {
        let list = handle!(list, ConnectionList);

        if index >= list.snapshots.len() {
            return false;
        }

        let snap = &list.snapshots[index];

        unsafe {
            (*out_info).connection_id = snap.connection_id;
            (*out_info).version_major = snap.version_major;
            (*out_info).version_minor = snap.version_minor;
            (*out_info).library_version = snap.library_version.as_str().into();
            (*out_info).peer_name = snap.peer_name.as_str().into();
            (*out_info).peer_info = snap.peer_info.as_deref().map(|s| s.into()).unwrap_or(Txt {
                b: std::ptr::null(),
                e: std::ptr::null(),
            });
        }

        true
    }

    /// Destroy a connection list; the caller's pointer is set to NULL.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ConnectionList_destroy(p_list: *mut *mut ConnectionList) {
        let _ = take_handle!(p_list, ConnectionList);
    }
}

/// Builder for a record type registration. Configure via the
/// `RUSTY_VESSEL_RecordSpec_set_*` setters, then register with
/// `RUSTY_VESSEL_Server_register_record_type`.
pub struct RecordSpec {
    magic: u32,
    name: String,
    format: Option<String>,
    display: Option<String>,
    doc: Option<String>,
    field_docs: Vec<(String, String)>,
    field_displays: Vec<(String, String)>,
    field_variant_texts: Vec<(String, String, String)>,
    field_variant_docs: Vec<(String, String, String)>,
    field_prefix: Option<String>,
    once: bool,
    unlisted: bool,
}

impl RecordSpec {
    const MAGIC: u32 = 0x7e50_ede7;

    /// Allocate a new record-spec builder named `name`.
    ///
    /// `format_version` must equal `RUSTY_VESSEL_FORMAT_VERSION`. Returns
    /// NULL on version mismatch or invalid `name`, with
    /// `RUSTY_VESSEL_last_error` populated.
    // SAFETY: `name` must be a non-null, NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_new(
        format_version: u32,
        name: *const c_char,
    ) -> *mut RecordSpec {
        if format_version != FORMAT_VERSION {
            set_last_error(&format!(
                "format version mismatch: generated code expects {format_version}, library is {FORMAT_VERSION}"
            ));
            return null_mut();
        }
        if name.is_null() {
            set_last_error("Missing required `name` argument");
            return null_mut();
        }
        let name = match unsafe { CStr::from_ptr(name) }.to_str() {
            Ok(s) => s.to_string(),
            Err(_) => {
                set_last_error("`name` is not valid UTF-8");
                return null_mut();
            }
        };
        Box::into_raw(Box::new(RecordSpec {
            magic: Self::MAGIC,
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
        }))
    }

    /// Destroy a record spec; the caller's pointer is set to NULL.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_destroy(p_spec: *mut *mut RecordSpec) {
        let _ = take_handle!(p_spec, RecordSpec);
    }

    /// Set the printf-style format used to render this record.
    ///
    /// Returns `RUSTY_VESSEL_E_INVALID_ARG` on NULL or non-UTF-8 `format`;
    /// the spec is unmodified on error.
    // SAFETY: `format`, if non-null, must be a NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_set_format(
        spec: *mut RecordSpec,
        format: *const c_char,
    ) -> Error {
        let spec = handle!(mut spec, RecordSpec);
        let s = match unsafe { copy_c_str(format) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        spec.format = Some(s);
        Error::Ok
    }

    /// Set the human-readable display name for this record type.
    ///
    /// Returns `RUSTY_VESSEL_E_INVALID_ARG` on NULL or non-UTF-8
    /// `display`; the spec is unmodified on error.
    // SAFETY: `display`, if non-null, must be a NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_set_display(
        spec: *mut RecordSpec,
        display: *const c_char,
    ) -> Error {
        let spec = handle!(mut spec, RecordSpec);
        let s = match unsafe { copy_c_str(display) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        spec.display = Some(s);
        Error::Ok
    }

    /// Set the documentation string for this record type.
    ///
    /// Returns `RUSTY_VESSEL_E_INVALID_ARG` on NULL or non-UTF-8 `doc`;
    /// the spec is unmodified on error.
    // SAFETY: `doc`, if non-null, must be a NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_set_doc(
        spec: *mut RecordSpec,
        doc: *const c_char,
    ) -> Error {
        let spec = handle!(mut spec, RecordSpec);
        let s = match unsafe { copy_c_str(doc) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        spec.doc = Some(s);
        Error::Ok
    }

    /// Mark whether this record may appear at most once per transaction.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_set_once(spec: *mut RecordSpec, once: bool) {
        handle!(mut spec, RecordSpec).once = once;
    }

    /// Mark whether this record is omitted from the default schema
    /// enumeration. Writing, querying and rendering are unaffected.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_set_unlisted(
        spec: *mut RecordSpec,
        unlisted: bool,
    ) {
        handle!(mut spec, RecordSpec).unlisted = unlisted;
    }

    /// Attach a documentation string to a named field of this record.
    ///
    /// Returns `RUSTY_VESSEL_E_INVALID_ARG` if either argument is NULL or
    /// non-UTF-8; the spec is unmodified on error.
    // SAFETY: `field_name` and `doc` must be non-null, NUL-terminated
    // C strings.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_add_field_doc(
        spec: *mut RecordSpec,
        field_name: *const c_char,
        doc: *const c_char,
    ) -> Error {
        let spec = handle!(mut spec, RecordSpec);
        let name = match unsafe { copy_c_str(field_name) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        let doc = match unsafe { copy_c_str(doc) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        spec.field_docs.push((name, doc));
        Error::Ok
    }

    /// Set the default render specifier for a named field of this record:
    /// the `spec` body of a `{field:spec}` display reference (e.g. `".2"`
    /// or `"x"`). Applied wherever the display defers to the field.
    ///
    /// Returns `RUSTY_VESSEL_E_INVALID_ARG` if either argument is NULL or
    /// non-UTF-8; the spec is unmodified on error. An unparseable
    /// specifier is reported later, at registration time.
    // SAFETY: `field_name` and `display` must be non-null, NUL-terminated
    // C strings.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_add_field_display(
        spec: *mut RecordSpec,
        field_name: *const c_char,
        display: *const c_char,
    ) -> Error {
        let spec = handle!(mut spec, RecordSpec);
        let name = match unsafe { copy_c_str(field_name) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        let display = match unsafe { copy_c_str(display) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        spec.field_displays.push((name, display));
        Error::Ok
    }

    /// Set the cosmetic display text for one variant of a named enum field
    /// (both matched case-insensitively at registration). The variant
    /// identifier stays the contract; this only overrides the rendered text
    /// and the token queries may match it by.
    ///
    /// Returns `RUSTY_VESSEL_E_INVALID_ARG` on NULL or non-UTF-8 arguments;
    /// the spec is unmodified on error.
    // SAFETY: each pointer must be a non-null, NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_add_field_variant_text(
        spec: *mut RecordSpec,
        field_name: *const c_char,
        variant_name: *const c_char,
        text: *const c_char,
    ) -> Error {
        let spec = handle!(mut spec, RecordSpec);
        let field = match unsafe { copy_c_str(field_name) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        let variant = match unsafe { copy_c_str(variant_name) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        let text = match unsafe { copy_c_str(text) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        spec.field_variant_texts.push((field, variant, text));
        Error::Ok
    }

    /// Attach a documentation string to one variant of a named enum field
    /// (both matched case-insensitively at registration).
    ///
    /// Ships to consumers with the schema, and codegen emits it as a
    /// comment above the variant's selector constant. Returns
    /// `RUSTY_VESSEL_E_INVALID_ARG` on NULL or non-UTF-8 arguments; the spec
    /// is unmodified on error.
    // SAFETY: each pointer must be a non-null, NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_add_field_variant_doc(
        spec: *mut RecordSpec,
        field_name: *const c_char,
        variant_name: *const c_char,
        doc: *const c_char,
    ) -> Error {
        let spec = handle!(mut spec, RecordSpec);
        let field = match unsafe { copy_c_str(field_name) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        let variant = match unsafe { copy_c_str(variant_name) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        let doc = match unsafe { copy_c_str(doc) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        spec.field_variant_docs.push((field, variant, doc));
        Error::Ok
    }

    /// Declare a named `%s` or `%enum` field as this record's prefix
    /// (matched case-insensitively at registration): the field a query
    /// `:prefix` matches against, rendered with a trailing `:` by the
    /// default display. A record has at most one, so a second call
    /// replaces the first.
    ///
    /// Returns `RUSTY_VESSEL_E_INVALID_ARG` on NULL or non-UTF-8
    /// `field_name`; the spec is unmodified on error. A name that
    /// matches no field, or matches a field whose type cannot carry a
    /// prefix, is reported later, at registration time.
    // SAFETY: `field_name` must be a non-null, NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordSpec_set_field_prefix(
        spec: *mut RecordSpec,
        field_name: *const c_char,
    ) -> Error {
        let spec = handle!(mut spec, RecordSpec);
        let name = match unsafe { copy_c_str(field_name) } {
            Some(s) => s,
            None => return Error::InvalidArg,
        };
        spec.field_prefix = Some(name);
        Error::Ok
    }
}

// Validate that `ptr` is a non-null pointer to a NUL-terminated UTF-8
// C string and return an owned copy, or `None` on NULL/non-UTF-8 input.
// Does not touch `RUSTY_VESSEL_last_error`.
//
// SAFETY: `ptr`, if non-null, must point to a NUL-terminated C string.
unsafe fn copy_c_str(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .ok()
        .map(str::to_string)
}

/// Builder for `RUSTY_VESSEL_Server` construction parameters. Allocate
/// with `RUSTY_VESSEL_ServerSettings_new`, configure via the
/// `RUSTY_VESSEL_ServerSettings_set_*` setters, and pass to
/// `RUSTY_VESSEL_Server_new` or `RUSTY_VESSEL_Server_new_from_socket`.
pub struct ServerSettings {
    magic: u32,
    inner: lib::LibServerSettings,
}

impl ServerSettings {
    const MAGIC: u32 = 0x5e1f_5e1f;

    /// Allocate a settings handle initialized to library defaults.
    #[unsafe(no_mangle)]
    pub extern "C" fn RUSTY_VESSEL_ServerSettings_new() -> *mut ServerSettings {
        Box::into_raw(Box::new(ServerSettings {
            magic: Self::MAGIC,
            inner: lib::LibServerSettings::default(),
        }))
    }

    /// Destroy a settings handle; the caller's pointer is set to NULL.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_destroy(
        p_settings: *mut *mut ServerSettings,
    ) {
        let _ = take_handle!(p_settings, ServerSettings);
    }

    /// Set the server's name, sent to clients in the handshake: which
    /// application's log the server carries.
    ///
    /// Returns `RUSTY_VESSEL_E_INVALID_ARG` on NULL `name`, or one that is
    /// empty, longer than 64 bytes, or holds a space or a character
    /// outside printable ASCII; settings are unmodified on error.
    // SAFETY: `name` must be a non-null, NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_name(
        settings: *mut ServerSettings,
        name: *const c_char,
    ) -> Error {
        let settings = handle!(mut settings, ServerSettings);
        let name = match unsafe { copy_c_str(name) } {
            Some(s) if lib::LibServerSettings::is_valid_name(&s) => s,
            _ => return Error::InvalidArg,
        };
        settings.inner.name = name;
        Error::Ok
    }

    /// Set the server's info, free text sent to clients after its name
    /// in the handshake, which the library does not interpret. NULL
    /// sets none, the default.
    ///
    /// Returns `RUSTY_VESSEL_E_INVALID_ARG` on an `info` that is empty,
    /// longer than 256 bytes, starts or ends with a space, or holds a
    /// character outside printable ASCII; settings are unmodified on
    /// error.
    // SAFETY: `info`, if non-null, must be a NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_info(
        settings: *mut ServerSettings,
        info: *const c_char,
    ) -> Error {
        let settings = handle!(mut settings, ServerSettings);
        if info.is_null() {
            settings.inner.info = None;
            return Error::Ok;
        }
        let info = match unsafe { copy_c_str(info) } {
            Some(s) if lib::LibServerSettings::is_valid_info(&s) => s,
            _ => return Error::InvalidArg,
        };
        settings.inner.info = Some(info);
        Error::Ok
    }

    /// Set the per-connection send buffer size in bytes.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_buffer_size(
        settings: *mut ServerSettings,
        buffer_size: usize,
    ) {
        handle!(mut settings, ServerSettings).inner.buffer_size = buffer_size;
    }

    /// Set the largest amount of a node a single record may consume, in
    /// bytes - its payload, its marker, and the rounding to 8 together.
    ///
    /// Clamped down to what the buffer size leaves for one record, so
    /// this can only ever lower the limit. A record with variable-length
    /// fields that would exceed it has them truncated and flagged; one
    /// without is rejected with `RUSTY_VESSEL_E_OVERSIZED`. Record type
    /// registration is exempt.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_max_record_size(
        settings: *mut ServerSettings,
        max_record_size: usize,
    ) {
        handle!(mut settings, ServerSettings).inner.max_record_size = max_record_size;
    }

    /// Set the size in bytes of the server's shared memory segment,
    /// which every client maps.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_map_size(
        settings: *mut ServerSettings,
        map_size: usize,
    ) {
        handle!(mut settings, ServerSettings).inner.map_size = map_size;
    }

    /// Set the handshake timeout in seconds.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_handshake_timeout(
        settings: *mut ServerSettings,
        seconds: f64,
    ) {
        handle!(mut settings, ServerSettings)
            .inner
            .handshake_timeout = seconds;
    }

    /// Set the maximum handshake message length in bytes.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_handshake_max_length(
        settings: *mut ServerSettings,
        max_length: usize,
    ) {
        handle!(mut settings, ServerSettings)
            .inner
            .handshake_max_length = max_length;
    }

    /// Set the per-connection capacity of the query buffer.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_query_buffer_capacity(
        settings: *mut ServerSettings,
        capacity: u32,
    ) {
        handle!(mut settings, ServerSettings)
            .inner
            .query_buffer_capacity = capacity;
    }

    /// Set the retention window depth in ticks for past-replay; `0`
    /// disables retention. The nominal window is `depth * tick`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_history_depth(
        settings: *mut ServerSettings,
        depth: u32,
    ) {
        handle!(mut settings, ServerSettings).inner.history_depth = depth;
    }

    /// Set the interval of the server's internal retention tick task
    /// in milliseconds. `0` disables the internal task: the embedder
    /// then drives the clock via `RUSTY_VESSEL_Server_history_tick` /
    /// `RUSTY_VESSEL_Server_history_advance`, and no nominal window is
    /// advertised to clients.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_history_tick_interval_ms(
        settings: *mut ServerSettings,
        interval_ms: u64,
    ) {
        handle!(mut settings, ServerSettings)
            .inner
            .history_tick_interval =
            (interval_ms != 0).then(|| std::time::Duration::from_millis(interval_ms));
    }

    /// Enable or disable the last-resort pressure hook: when node
    /// allocation finds the pool exhausted, release the oldest
    /// retained entries and retry, so a live write never fails while
    /// the retention lanes hold releasable nodes. Enabled by default.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_history_emergency_release(
        settings: *mut ServerSettings,
        enabled: bool,
    ) {
        handle!(mut settings, ServerSettings)
            .inner
            .history_emergency_release = enabled;
    }

    /// Set how many of the oldest retained entries each pressure
    /// round releases. The allocator retries while rounds keep
    /// releasing, so each NoSpace event sheds the minimum history;
    /// larger slabs trade lock round-trips for coarser shedding. `0`
    /// makes the hook a no-op - prefer
    /// `RUSTY_VESSEL_ServerSettings_set_history_emergency_release` to
    /// disable it.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_history_release_slab(
        settings: *mut ServerSettings,
        entries: u32,
    ) {
        handle!(mut settings, ServerSettings)
            .inner
            .history_release_slab = entries;
    }

    /// Set the per-lane retention floor: tick expiry never shrinks a
    /// lane below this many entries, so a quiet server keeps its
    /// newest transactions past the nominal window. Memory pressure
    /// ignores the floor - live traffic always wins over the past.
    /// `0` keeps the window purely time-based; the default is 1024.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_history_min_retain(
        settings: *mut ServerSettings,
        entries: u32,
    ) {
        handle!(mut settings, ServerSettings)
            .inner
            .history_min_retain = entries;
    }

    /// Place the server's statistics counters in caller-provided
    /// memory instead of a private table.
    ///
    /// `area` must hold at least `RUSTY_VESSEL_Counters_size()` bytes, be
    /// 8-byte aligned, and stay valid and unmoved until the server built
    /// from these settings has been destroyed. The table is zeroed when
    /// the server is created. Passing NULL with `len` 0 reverts to a
    /// private table.
    ///
    /// Returns `RUSTY_VESSEL_E_INVALID_ARG` for a NULL area with a non-zero
    /// length, a misaligned area, or one too small for the table.
    // SAFETY: `area`, when non-null, must point to `len` writable bytes
    // that outlive the server.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_ServerSettings_set_counter_area(
        settings: *mut ServerSettings,
        area: *mut c_void,
        len: usize,
    ) -> Error {
        let settings = handle!(mut settings, ServerSettings);
        let Some(ptr) = NonNull::new(area.cast::<u8>()) else {
            if len != 0 {
                return Error::InvalidArg;
            }
            settings.inner.counter_area = None;
            return Error::Ok;
        };
        if !ptr.cast::<u64>().is_aligned() || len < lib::LibServerCounters::SIZE {
            return Error::InvalidArg;
        }
        // SAFETY: validity beyond alignment and length is the caller's
        // contract, stated above.
        settings.inner.counter_area = Some(unsafe { lib::LibCounterArea::new(ptr, len) });
        Error::Ok
    }
}

/// The vsctool-compatible JSON description of the server's counter set,
/// NUL-terminated. `out_len`, if non-null, receives the length including
/// the terminating NUL.
///
/// The buffer lives at a fixed address for the life of the process.
// SAFETY: `out_len`, when non-null, must be a writable pointer to size_t.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Counters_json(out_len: *mut usize) -> *const u8 {
    let json = lib::LibServerCounters::json();
    if !out_len.is_null() {
        unsafe { *out_len = json.to_bytes_with_nul().len() };
    }
    json.as_ptr().cast::<u8>()
}

/// Bytes the server's counter table occupies: what to request from
/// `VRT_VSC_Alloc` and the minimum `len` for
/// `RUSTY_VESSEL_ServerSettings_set_counter_area`. Always a multiple of 8.
#[unsafe(no_mangle)]
pub extern "C" fn RUSTY_VESSEL_Counters_size() -> usize {
    lib::LibServerCounters::SIZE
}

/// Connection acceptor and owner of the shared resources (record
/// registry, channel registry, shared memory map) used by all
/// `RUSTY_VESSEL_Log`s opened against it.
pub struct Server {
    magic: u32,
    server: lib::LibServer,
}

/// Callback invoked once per spec that fails to load during
/// `RUSTY_VESSEL_Server_register_records_from_dir`.
///
/// `userdata` is passed through verbatim. `path` is the source file
/// (always non-null); `record` is the offending record name, or NULL
/// for a file-level failure (unreadable, unparseable, or wrong
/// version). `error` is a human-readable message (always non-null).
/// All strings valid only for the duration of the call.
pub type RecordLoadFailureFn = Option<
    unsafe extern "C" fn(
        userdata: *mut c_void,
        path: *const c_char,
        record: *const c_char,
        error: *const c_char,
    ),
>;

/// Build a `CString` that cannot fail by stripping any interior NULs.
fn cstr_lossy(s: &str) -> CString {
    match CString::new(s) {
        Ok(c) => c,
        Err(_) => CString::new(s.replace('\0', "")).unwrap_or_default(),
    }
}

impl Server {
    const MAGIC: u32 = 0xd0a8_db86;

    /// Construct a server listening on the Unix-domain socket at
    /// `listen_path`, with the longest listen queue the system allows.
    /// It accepts connections once `RUSTY_VESSEL_Server_start_accepting` is
    /// called.
    ///
    /// `lock_path`, if non-null, names a file used as an exclusive
    /// lock to prevent concurrent servers on the same listen path.
    /// `settings`, if non-null, is borrowed for the duration of this
    /// call; the caller retains ownership and must destroy it
    /// independently via `RUSTY_VESSEL_ServerSettings_destroy`.
    ///
    /// Returns NULL on failure with `RUSTY_VESSEL_last_error` populated.
    // SAFETY: `listen_path` must be a non-null, NUL-terminated C string;
    // `lock_path`, if non-null, must be a NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_new(
        listen_path: *const c_char,
        lock_path: *const c_char,
        settings: *const ServerSettings,
    ) -> *mut Server {
        let result: Result<_> = (|| {
            if listen_path.is_null() {
                bail!("Missing required `listen_path` argument");
            }
            let listen_path = unsafe { CStr::from_ptr(listen_path) }.to_string_lossy();

            let lock_path = if lock_path.is_null() {
                None
            } else {
                Some(unsafe { CStr::from_ptr(lock_path) }.to_string_lossy())
            };

            let settings = if settings.is_null() {
                lib::LibServerSettings::default()
            } else {
                handle!(settings, ServerSettings).inner.clone()
            };

            lib::LibServer::new(
                Path::new(&*listen_path),
                lock_path.as_deref().map(Path::new),
                settings,
            )
        })();

        match result {
            Ok(server) => Box::into_raw(Box::new(Server {
                magic: Self::MAGIC,
                server,
            })) as _,
            Err(e) => {
                // anyhow's alternate form joins the cause chain, so the
                // errno and each context reach the C caller.
                set_last_error(&format!("{e:#}"));
                null_mut() as _
            }
        }
    }

    /// Construct a server from a socket the caller has bound and
    /// called `listen` on. It accepts connections once
    /// `RUSTY_VESSEL_Server_start_accepting` is called.
    ///
    /// `fd` is taken regardless of return value: on success the
    /// returned `Server` owns it; on failure it is closed before
    /// this call returns. `settings`, if non-null, is borrowed for
    /// the duration of this call.
    ///
    /// Returns NULL on failure with `RUSTY_VESSEL_last_error` populated,
    /// including for a socket that is not listening, except on macOS,
    /// which cannot tell.
    // SAFETY: `fd`, if non-negative, must be a valid Unix-domain
    // stream socket file descriptor already bound to a path.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_new_from_socket(
        fd: c_int,
        settings: *const ServerSettings,
    ) -> *mut Server {
        if fd < 0 {
            set_last_error("`fd` must be a valid file descriptor");
            return null_mut();
        }
        let listen_sock = unsafe { OwnedFd::from_raw_fd(fd) };

        let result: Result<_> = {
            let settings = if settings.is_null() {
                lib::LibServerSettings::default()
            } else {
                handle!(settings, ServerSettings).inner.clone()
            };
            lib::LibServer::new_from_socket(listen_sock, settings)
        };

        match result {
            Ok(server) => Box::into_raw(Box::new(Server {
                magic: Self::MAGIC,
                server,
            })) as _,
            Err(e) => {
                // anyhow's alternate form joins the cause chain, so the
                // errno and each context reach the C caller.
                set_last_error(&format!("{e:#}"));
                null_mut() as _
            }
        }
    }

    /// Start accepting connections. Clients that connect before this
    /// wait in the listen queue. Record types and channels registered
    /// before this are there for every client's first request.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_start_accepting(server: *mut Server) {
        handle!(server, Server).server.start_accepting();
    }

    /// Return a borrowed greeting string identifying the server.
    /// The returned `Txt` borrows from `server` and is valid until
    /// the server is destroyed.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_ping(server: *mut Server) -> Txt {
        handle!(server, Server).server.ping().into()
    }

    /// Destroy a server; the caller's pointer is set to NULL.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_destroy(p_server: *mut *mut Server) {
        let _ = take_handle!(p_server, Server);
    }

    /// Return the server's random per-instance identifier.
    ///
    /// Embedded in every `RUSTY_VESSEL_RecordId` minted by this server's
    /// registry so emit calls can verify they were directed at the
    /// right server.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_get_id(server: *mut Server) -> u32 {
        handle!(server, Server).server.server_id().get()
    }

    /// Return the number of currently-connected clients.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_connection_count(server: *mut Server) -> usize {
        handle!(server, Server).server.connection_count()
    }

    /// Advance the past-replay retention clock one step, releasing
    /// entries older than the configured depth. For
    /// embedders driving the clock themselves
    /// (`RUSTY_VESSEL_ServerSettings_set_history_tick_interval_ms(_, 0)`).
    /// Returns the number of retained entries released.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_history_tick(server: *mut Server) -> u64 {
        handle!(server, Server).server.history_tick() as u64
    }

    /// Advance the retention clock `n` steps at once (pressure-driven
    /// fast-forward). Returns the number of retained entries released.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_history_advance(
        server: *mut Server,
        n: u64,
    ) -> u64 {
        handle!(server, Server).server.history_advance(n as usize) as u64
    }

    /// Current retention occupancy: entries held on the
    /// single-transaction lane and the tree lane. Either out pointer
    /// may be NULL to skip that counter.
    // SAFETY: `out_singles` and `out_trees`, when non-null, must be
    // writable pointers to u64.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_history_counts(
        server: *mut Server,
        out_singles: *mut u64,
        out_trees: *mut u64,
    ) {
        let (singles, trees) = handle!(server, Server).server.history().counts();
        if !out_singles.is_null() {
            unsafe { *out_singles = singles as u64 };
        }
        if !out_trees.is_null() {
            unsafe { *out_trees = trees as u64 };
        }
    }

    /// Number of nodes currently allocated from the server's store.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_nodes_in_use(server: *mut Server) -> u32 {
        handle!(server, Server).server.store().nodes_in_use()
    }

    /// Total node capacity of the server's store.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_node_capacity(server: *mut Server) -> usize {
        handle!(server, Server).server.store().capacity()
    }

    /// The record size limit in force on this server, in bytes: the
    /// configured `max_record_size` clamped down to what the node
    /// geometry allows.
    ///
    /// A record consuming more than this is truncated to fit if it has
    /// variable-length fields, and rejected with `RUSTY_VESSEL_E_OVERSIZED`
    /// if it has none. The figure counts a record's marker and its rounding
    /// to 8 alongside its payload. Fixed for the server's lifetime, so a
    /// caller may cache it.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_max_record_size(server: *mut Server) -> usize {
        handle!(server, Server).server.store().max_record_size()
    }

    /// Snapshot the current connection set into a new
    /// `RUSTY_VESSEL_ConnectionList`.
    ///
    /// Returns the number of connections. On return `*out_list`
    /// owns the list and must be released with
    /// `RUSTY_VESSEL_ConnectionList_destroy`.
    // SAFETY: `out_list` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_ConnectionList *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_get_connections(
        server: *mut Server,
        out_list: *mut *mut ConnectionList,
    ) -> usize {
        let server = handle!(server, Server);

        let snapshots = server.server.connections();
        let count = snapshots.len();

        let list = Box::new(ConnectionList {
            magic: ConnectionList::MAGIC,
            snapshots,
        });

        unsafe { *out_list = Box::into_raw(list) };
        count
    }

    /// Request graceful shutdown of the named connection. Its client
    /// sees `ConnectionShutdown` as the disconnect reason.
    ///
    /// Returns `RUSTY_VESSEL_E_OK` on success, or `RUSTY_VESSEL_E_NOT_FOUND`
    /// if no connection matches `connection_id`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_shutdown_connection(
        server: *mut Server,
        connection_id: u64,
    ) -> Error {
        if handle!(server, Server)
            .server
            .shutdown_connection(connection_id)
        {
            Error::Ok
        } else {
            Error::NotFound
        }
    }

    /// Trip the named connection's tripwire, signalling a hard
    /// fault to the client with an optional explanatory `message`.
    ///
    /// Returns `RUSTY_VESSEL_E_OK` on success, `RUSTY_VESSEL_E_NOT_FOUND` if
    /// no connection matches, or `RUSTY_VESSEL_E_INVALID_ARG` if `message`
    /// is non-UTF-8.
    // SAFETY: `message`, if non-null, must be a NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_trip_connection(
        server: *mut Server,
        connection_id: u64,
        message: *const c_char,
    ) -> Error {
        let server = handle!(server, Server);

        let message = if message.is_null() {
            None
        } else {
            match unsafe { CStr::from_ptr(message) }.to_str() {
                Ok(s) => Some(s),
                Err(_) => return Error::InvalidArg,
            }
        };

        if server.server.trip_connection(connection_id, message) {
            Error::Ok
        } else {
            Error::NotFound
        }
    }

    /// Publish a server-wide shutdown into shared memory, with an optional
    /// explanatory `message`. Connected clients learn the disconnect was
    /// intentional once their sockets close.
    ///
    /// This does no per-connection work; the caller is expected to exit the
    /// process afterwards. Returns `RUSTY_VESSEL_E_OK`, or
    /// `RUSTY_VESSEL_E_INVALID_ARG` if `message` is non-UTF-8.
    // SAFETY: `message`, if non-null, must be a NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_flag_shutdown(
        server: *mut Server,
        message: *const c_char,
    ) -> Error {
        let server = handle!(server, Server);

        let message = if message.is_null() {
            None
        } else {
            match unsafe { CStr::from_ptr(message) }.to_str() {
                Ok(s) => Some(s),
                Err(_) => return Error::InvalidArg,
            }
        };

        server.server.flag_shutdown(message);
        Error::Ok
    }

    /// Register `spec` with the server's record registry.
    ///
    /// Returns the assigned packed `RUSTY_VESSEL_RecordId` (`> 0`) on
    /// success, or a negative `RUSTY_VESSEL_Error` code on failure.
    /// `RUSTY_VESSEL_last_error` is populated only on
    /// `RUSTY_VESSEL_E_GENERAL`. The caller retains ownership of `spec`; the
    /// spec is unaffected by this call.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_register_record_type(
        server: *mut Server,
        spec: *mut RecordSpec,
    ) -> i64 {
        let server = handle!(server, Server);
        let spec = handle!(spec, RecordSpec);

        let mut lib_spec = lib::LibRecordSpec::new(&spec.name);
        if let Some(f) = &spec.format {
            lib_spec = lib_spec.format(f);
        }
        if let Some(d) = &spec.display {
            lib_spec = lib_spec.display(d);
        }
        if let Some(d) = &spec.doc {
            lib_spec = lib_spec.doc(d);
        }
        if spec.once {
            lib_spec = lib_spec.once();
        }
        if spec.unlisted {
            lib_spec = lib_spec.unlisted();
        }
        for (name, doc) in &spec.field_docs {
            lib_spec = lib_spec.field_doc(name, doc);
        }
        for (name, display) in &spec.field_displays {
            lib_spec = lib_spec.field_display(name, display);
        }
        for (field, variant, text) in &spec.field_variant_texts {
            lib_spec = lib_spec.field_variant_text(field, variant, text);
        }
        for (field, variant, doc) in &spec.field_variant_docs {
            lib_spec = lib_spec.field_variant_doc(field, variant, doc);
        }
        if let Some(field) = &spec.field_prefix {
            lib_spec = lib_spec.field_prefix(field);
        }

        match server.server.record_registry().register(lib_spec) {
            Ok(meta) => packed_id::pack(server.server.server_id().get(), meta.id()),
            Err(
                lib::RecordRegistrationError::InvalidName(_)
                | lib::RecordRegistrationError::InvalidFormat(_)
                | lib::RecordRegistrationError::InvalidDisplayFormat(_)
                | lib::RecordRegistrationError::InvalidDefaultFormat(_)
                | lib::RecordRegistrationError::UnknownPrefixField(_)
                | lib::RecordRegistrationError::InvalidPrefixField(_)
                | lib::RecordRegistrationError::DuplicateVariantText(_, _),
            ) => Error::InvalidArg as i64,
            Err(lib::RecordRegistrationError::SpecMismatch(_)) => Error::AlreadyExists as i64,
            Err(lib::RecordRegistrationError::IdsExhausted) => Error::NoSpace as i64,
            Err(
                e @ (lib::RecordRegistrationError::Node(_)
                | lib::RecordRegistrationError::Serialization(_)),
            ) => {
                set_last_error(&ErrorChain(&e).to_string());
                Error::General as i64
            }
        }
    }

    /// Scan `dir` and mass-register every record type declared in its
    /// spec files (`*.toml`), in filename order.
    ///
    /// Best-effort: a file that cannot be read, parsed, or whose version
    /// is unsupported is skipped, as is any single record whose contract
    /// conflicts with one already registered. Each such failure is passed
    /// to `on_failure` (if non-null) before the call returns; siblings
    /// still register. A later, identical registration of an
    /// already-loaded type is an idempotent no-op.
    ///
    /// Returns the number of records registered (`>= 0`), or a negative
    /// `RUSTY_VESSEL_Error`: `RUSTY_VESSEL_E_INVALID_ARG` if `dir` is NULL or
    /// non-UTF-8, or `RUSTY_VESSEL_E_GENERAL` (with
    /// `RUSTY_VESSEL_last_error`) if the directory itself cannot be listed.
    // SAFETY: `dir` must be a NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_register_records_from_dir(
        server: *mut Server,
        dir: *const c_char,
        on_failure: RecordLoadFailureFn,
        userdata: *mut c_void,
    ) -> i64 {
        let server = handle!(server, Server);

        if dir.is_null() {
            return Error::InvalidArg as i64;
        }
        let dir = match unsafe { CStr::from_ptr(dir) }.to_str() {
            Ok(s) => s,
            Err(_) => return Error::InvalidArg as i64,
        };

        let report = match server
            .server
            .record_registry()
            .register_from_dir(Path::new(dir))
        {
            Ok(report) => report,
            Err(e) => {
                set_last_error(&ErrorChain(&e).to_string());
                return Error::General as i64;
            }
        };

        if let Some(cb) = on_failure {
            for failure in &report.failures {
                let path = cstr_lossy(&failure.path.to_string_lossy());
                let error = cstr_lossy(&ErrorChain(&failure.error).to_string());
                let record = failure.record.as_deref().map(cstr_lossy);
                let record_ptr = record.as_ref().map_or(null(), |c| c.as_ptr());
                // SAFETY: `cb` is the caller's function pointer; the
                // strings outlive this synchronous call.
                unsafe { cb(userdata, path.as_ptr(), record_ptr, error.as_ptr()) };
            }
        }

        report.loaded.len() as i64
    }

    /// Render the record schema this server has registered, in `format`,
    /// through `out` as an owned `RUSTY_VESSEL_Text` the caller frees with
    /// `RUSTY_VESSEL_Text_destroy`.
    ///
    /// The producer-side counterpart to `RUSTY_VESSEL_Session_dump_schema`,
    /// for dumping a schema without a client: the server's registry is local
    /// and authoritative, so there is nothing to drain first and no listener
    /// is needed. The two views agree - a consumer replays the registry
    /// channel from its start - so this exists for the access path, not
    /// because it can report anything different.
    ///
    /// `include_unlisted` adds record types marked `unlisted`, which a default
    /// dump omits. Record IDs are absent: they describe a server run rather
    /// than a schema. Returns `General` on a serialization failure, with
    /// `RUSTY_VESSEL_last_error` set.
    // SAFETY: `server` must be a non-null, live `RUSTY_VESSEL_Server`; `out`
    // must be a non-null, writable pointer to a `RUSTY_VESSEL_Text *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Server_dump_schema(
        server: *mut Server,
        format: DumpFormat,
        include_unlisted: bool,
        out: *mut *mut Text,
    ) -> Error {
        let server = handle!(server, Server);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Server_dump_schema: `out` must not be NULL"
        );
        unsafe {
            write_schema_dump(
                &server.server.record_registry().record_types(),
                format,
                include_unlisted,
                out,
            )
        }
    }
}

/// Snapshot of an in-flight reservation. Held inside the `Log`
/// handle between its `_reserve` and `_commit` calls. The marker and
/// buffer pointers reference the underlying node owned by the
/// handle's core; the snapshot is valid as long as the handle exists
/// and the reservation has not been committed.
struct ReservationSnapshot {
    marker: NonNull<rusty_vessel::format::RecordMarker>,
    buffer: NonNull<MaybeUninit<u8>>,
    id: NonZeroU16,
    max_size: usize,
}

/// Kind of a `RUSTY_VESSEL_Log` writer handle, as returned by
/// `RUSTY_VESSEL_Log_kind`. Lets callers check a handle of unknown origin
/// before invoking a kind-specific operation that would abort on the
/// wrong kind.
#[repr(C)]
pub enum LogKind {
    /// Flat per-xid record stream, optionally registered under a
    /// name for subscribers.
    Channel = 0,
    /// Node in a hierarchical transaction tree with completion
    /// semantics.
    Txn = 1,
}

/// Writer-side record sink. A log is either channel-kind (a flat
/// per-xid record stream, optionally registered in a category for
/// subscribers) or transaction-kind (a node in a hierarchical
/// transaction tree with completion semantics). Records are produced
/// through paired `RUSTY_VESSEL_Log_reserve` / `RUSTY_VESSEL_Log_commit`
/// calls regardless of kind. A log must not outlive the server it was
/// opened against.
///
/// Logs are not thread-safe: a handle may move between threads, but
/// racing calls on the same handle is undefined behavior. Concurrent
/// use requires external synchronization bracketing each
/// reserve-through-commit pair.
pub struct Log {
    magic: u32,
    core: LogCore,
    /// Raw back-pointer to the originating server. Borrowed; the log
    /// must not outlive the server (FFI contract). Used by
    /// codegen-emitted log functions that need to call
    /// `register_<name>(server)` to lazily register a record type.
    server: *mut Server,
    reservation: Option<ReservationSnapshot>,
}

/// Kind discriminant for `Log`. Both kinds converge on a
/// `lib::LibChannel` for record writing; transaction-kind adds level
/// tracking and tree-completion semantics around it.
enum LogCore {
    Channel {
        core: lib::LibChannel,
        registry: Arc<lib::LibChannelRegistry<lib::Chain>>,
    },
    Txn(lib::LibTransactionMut),
}

impl LogCore {
    fn channel_mut(&mut self) -> &mut lib::LibChannel {
        match self {
            LogCore::Channel { core, .. } => core,
            LogCore::Txn(txn) => txn.channel_mut(),
        }
    }
}

impl Log {
    const MAGIC: u32 = 0x4c4f_4731;

    /// Open a new channel-kind log scoped to `xid` on the given
    /// server.
    ///
    /// `xid` must be non-zero. `backlog_depth` caps the number of
    /// nodes retained in the channel's chain: pass
    /// `RUSTY_VESSEL_BACKLOG_UNBOUNDED` for no cap, or a value `>= 1` to
    /// evict the oldest node on tail rollover once the cap is
    /// reached. No `flags` bits are currently defined; pass 0.
    ///
    /// On success writes the new log handle through `*out` and
    /// returns `RUSTY_VESSEL_E_OK`; `*out` is left untouched on failure.
    /// Failure modes are entirely categorical and never populate
    /// `RUSTY_VESSEL_last_error`:
    /// - `RUSTY_VESSEL_E_INVALID_ARG`: `xid == 0`, `backlog_depth == 0`,
    ///   or unknown `flags` bits.
    /// - `RUSTY_VESSEL_E_NO_SPACE`: the node pool is currently saturated.
    ///   Transient; the same call may succeed later.
    /// - `RUSTY_VESSEL_E_OVERSIZED`, `RUSTY_VESSEL_E_OTHER`: defensive
    ///   mappings of other node-allocation failures; not expected from this
    ///   call.
    ///
    /// Aborts if `out` is NULL.
    // SAFETY: `out`, if non-null, must be writable.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_new_channel(
        server: *mut Server,
        xid: u64,
        backlog_depth: u32,
        flags: u32,
        out: *mut *mut Log,
    ) -> Error {
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Log_new_channel: `out` must not be NULL"
        );
        let server_ptr = server;
        let server = handle!(server, Server);
        if flags != 0 {
            return Error::InvalidArg;
        }
        let Some(xid) = NonZeroU64::new(xid) else {
            return Error::InvalidArg;
        };
        let backlog_depth = if backlog_depth == BACKLOG_UNBOUNDED {
            None
        } else if backlog_depth == 0 {
            return Error::InvalidArg;
        } else {
            Some(backlog_depth)
        };

        match lib::LibChannel::new(xid, server.server.store().clone(), backlog_depth) {
            Ok(core) => {
                let registry = server.server.channel_registry().clone();
                let log = Box::new(Log {
                    magic: Self::MAGIC,
                    core: LogCore::Channel { core, registry },
                    server: server_ptr,
                    reservation: None,
                });
                unsafe { *out = Box::into_raw(log) };
                Error::Ok
            }
            Err(lib::NodeError::NoSpace) => Error::NoSpace,
            Err(lib::NodeError::Oversized) => Error::Oversized,
            Err(lib::NodeError::NotLast) => Error::Other,
            Err(lib::NodeError::NotRegistered) => Error::NotRegistered,
        }
    }

    /// Open a new transaction-kind log as the root of a transaction
    /// tree, scoped to `xid` on the given server, at `level`.
    ///
    /// `xid` must be non-zero. On success writes the new log handle
    /// through `*out` and returns `RUSTY_VESSEL_E_OK`; `*out` is left
    /// untouched on failure. Failure modes are entirely categorical
    /// and never populate `RUSTY_VESSEL_last_error`:
    /// - `RUSTY_VESSEL_E_INVALID_ARG`: `xid == 0`.
    /// - `RUSTY_VESSEL_E_NO_SPACE`: the node pool is currently saturated.
    ///   Transient; the same call may succeed later.
    /// - `RUSTY_VESSEL_E_OVERSIZED`, `RUSTY_VESSEL_E_OTHER`: defensive
    ///   mappings of other node-allocation failures; not expected from this
    ///   call.
    ///
    /// Aborts if `out` is NULL.
    // SAFETY: `out`, if non-null, must be writable.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_open_root(
        server: *mut Server,
        xid: u64,
        level: u8,
        out: *mut *mut Log,
    ) -> Error {
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Log_open_root: `out` must not be NULL"
        );
        let Some(xid) = NonZeroU64::new(xid) else {
            return Error::InvalidArg;
        };
        let server_ptr = server;
        let server_ref = handle!(server, Server);

        let store = server_ref.server.store().clone();
        let query_registry = server_ref.server.query_registry().clone();

        match lib::LibTransactionMut::new_root(xid, level, store, query_registry) {
            Ok(core) => {
                let log = Box::new(Log {
                    magic: Self::MAGIC,
                    core: LogCore::Txn(core),
                    server: server_ptr,
                    reservation: None,
                });
                unsafe { *out = Box::into_raw(log) };
                Error::Ok
            }
            Err(lib::NodeError::NoSpace) => Error::NoSpace,
            Err(lib::NodeError::Oversized) => Error::Oversized,
            Err(lib::NodeError::NotLast) => Error::Other,
            Err(lib::NodeError::NotRegistered) => Error::NotRegistered,
        }
    }

    /// Open a new transaction-kind log as a child spawned from
    /// `parent`, scoped to `xid`, at `level`. The child shares the
    /// parent's server and transaction group; tree completion fires only
    /// when every transaction in the group has been closed.
    ///
    /// `xid` must be non-zero. Aborts if `parent` is not a
    /// transaction-kind log or has an in-flight reservation.
    ///
    /// Failure modes are entirely categorical and never populate
    /// `RUSTY_VESSEL_last_error`:
    /// - `RUSTY_VESSEL_E_INVALID_ARG`: `xid == 0`.
    /// - `RUSTY_VESSEL_E_NO_SPACE`: the node pool is currently saturated.
    ///   Transient; the same call may succeed later.
    /// - `RUSTY_VESSEL_E_OVERSIZED`: the parent's tail node is full and a
    ///   link entry will not fit.
    // SAFETY: `out`, if non-null, must be writable.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_open_child(
        parent: *mut Log,
        xid: u64,
        level: u8,
        out: *mut *mut Log,
    ) -> Error {
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Log_open_child: `out` must not be NULL",
        );
        // Handle-misuse aborts come before argument validation so a
        // bad `xid` cannot mask them, matching
        // RUSTY_VESSEL_Log_register_channel.
        let parent_ref = handle!(mut parent, Log);
        assert!(
            parent_ref.reservation.is_none(),
            "RUSTY_VESSEL_Log_open_child: parent has an in-flight reservation; call RUSTY_VESSEL_Log_commit first",
        );
        let server = parent_ref.server;
        let LogCore::Txn(parent_core) = &mut parent_ref.core else {
            panic!("RUSTY_VESSEL_Log_open_child: parent is not a transaction-kind log");
        };
        let Some(xid) = NonZeroU64::new(xid) else {
            return Error::InvalidArg;
        };

        match parent_core.spawn_child(xid, level) {
            Ok(core) => {
                let log = Box::new(Log {
                    magic: Self::MAGIC,
                    core: LogCore::Txn(core),
                    server,
                    reservation: None,
                });
                unsafe { *out = Box::into_raw(log) };
                Error::Ok
            }
            Err(lib::NodeError::NoSpace) => Error::NoSpace,
            Err(lib::NodeError::Oversized) => Error::Oversized,
            Err(lib::NodeError::NotLast) => Error::Other,
            Err(lib::NodeError::NotRegistered) => Error::NotRegistered,
        }
    }

    /// Close a log; the caller's pointer is set to NULL.
    ///
    /// Aborts if a reservation is in flight; call `RUSTY_VESSEL_Log_commit`
    /// first. For a transaction-kind log, closing triggers
    /// finalization in the server's query registry; if this is the
    /// last transaction in its tree to close, tree completion matches
    /// are also pushed.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_close(p_log: *mut *mut Log) {
        let log = take_handle!(p_log, Log);
        assert!(
            log.reservation.is_none(),
            "RUSTY_VESSEL_Log_close: in-flight reservation; call RUSTY_VESSEL_Log_commit first",
        );
        // log drops here; a transaction-kind core fires
        // TransactionMut::Drop which reports finalization to the
        // query registry.
    }

    /// Return the borrowed server pointer that owns this log.
    /// Callers must not destroy the returned server; the log must
    /// not outlive it.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_server(log: *mut Log) -> *mut Server {
        handle!(log, Log).server
    }

    /// Return the log's xid.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_xid(log: *mut Log) -> u64 {
        match &handle!(log, Log).core {
            LogCore::Channel { core, .. } => core.xid().get(),
            LogCore::Txn(txn) => txn.xid().get(),
        }
    }

    /// Return the log's level: the one its transaction was opened at,
    /// or 0 for a channel-kind log.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_level(log: *mut Log) -> u8 {
        match &handle!(log, Log).core {
            LogCore::Channel { core, .. } => core.level(),
            LogCore::Txn(txn) => txn.level(),
        }
    }

    /// Return the node index (`idx`) of the log's chain head. Paired with
    /// `RUSTY_VESSEL_Log_xid`, this is the `(idx, xid)` a producer holding an
    /// open log hands to a reader (out-of-band) so it can open a live
    /// channel view via `RUSTY_VESSEL_Session_add_channel_view` and watch
    /// records as they are appended - including on an as-yet-unfinished
    /// transaction.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_idx(log: *mut Log) -> u32 {
        match &handle!(log, Log).core {
            LogCore::Channel { core, .. } => core.head().idx().get(),
            LogCore::Txn(txn) => txn.idx().get(),
        }
    }

    /// Return the log's kind: channel or transaction.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_kind(log: *mut Log) -> LogKind {
        match &handle!(log, Log).core {
            LogCore::Channel { .. } => LogKind::Channel,
            LogCore::Txn(_) => LogKind::Txn,
        }
    }

    /// Register a channel-kind log in `category`, labelled `label` unless
    /// it is NULL, so subscribers find it by them. A category matches
    /// `[A-Za-z_][A-Za-z0-9_.-]*`; a label is ASCII from `!` to `~` other
    /// than `(`, `)`, `*` and `,`. Each is 1 to 255 characters long and
    /// ASCII case-insensitive.
    ///
    /// Aborts if `log` is not channel-kind. Returns `RUSTY_VESSEL_E_OK` on
    /// success, `RUSTY_VESSEL_E_INVALID_ARG` on a NULL or invalid `category`
    /// or an invalid `label`, `RUSTY_VESSEL_E_ALREADY_EXISTS` if the log's
    /// xid is already registered or the log already has a name, or
    /// `RUSTY_VESSEL_E_NO_SPACE` if the node store has no room for the
    /// channel's record on the channel publications. The log is not
    /// registered on failure.
    // SAFETY: `category` must be a non-null, NUL-terminated C string;
    // `label`, if non-null, too.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_register_channel(
        log: *mut Log,
        category: *const c_char,
        label: *const c_char,
    ) -> Error {
        let log = handle!(mut log, Log);
        let LogCore::Channel { core, registry } = &mut log.core else {
            panic!("RUSTY_VESSEL_Log_register_channel: log is not channel-kind");
        };
        let Some(category) = (unsafe { copy_c_str(category) }) else {
            return Error::InvalidArg;
        };
        let label = if label.is_null() {
            None
        } else {
            match unsafe { copy_c_str(label) } {
                Some(label) => Some(label),
                None => return Error::InvalidArg,
            }
        };
        match core.register(registry.clone(), &category, label.as_deref()) {
            Ok(()) => Error::Ok,
            Err(lib::ChannelRegistryError::InvalidName(_)) => Error::InvalidArg,
            Err(lib::ChannelRegistryError::DuplicateXid(_)) => Error::AlreadyExists,
            Err(lib::ChannelRegistryError::AlreadyRegistered(_)) => Error::AlreadyExists,
            Err(lib::ChannelRegistryError::Node(lib::NodeError::NoSpace)) => Error::NoSpace,
            Err(lib::ChannelRegistryError::Node(_)) => Error::Other,
        }
    }

    /// Reserve at least `min_bytes` of writable space for a record of
    /// type `packed_id`, a `RUSTY_VESSEL_RecordId` previously returned by
    /// `RUSTY_VESSEL_Server_register_record_type` on this log's server.
    ///
    /// On success writes a pointer to the uninitialized bytes through
    /// `out_buf` and returns `RUSTY_VESSEL_E_OK`. The caller must initialize
    /// the bytes it commits before calling `RUSTY_VESSEL_Log_commit`.
    /// `*out_buf` is left untouched on failure.
    ///
    /// `out_avail` selects how much space is granted, for callers that
    /// do not know a record's final size until they have written it:
    /// - NULL: exactly `min_bytes` are reserved, and committing more
    ///   than that aborts.
    /// - non-NULL: every byte the tail node can give, up to
    ///   `RUSTY_VESSEL_Server_max_record_size`, is reserved, and the amount -
    ///   always at least `min_bytes` - is written through the pointer.
    ///   Committing up to that much is then permitted.
    ///
    /// The surplus is whatever the tail happens to have left over: a
    /// non-NULL `out_avail` never makes this call advance to a fresh
    /// node that `min_bytes` alone would not have required, and never
    /// changes which requests fail. Every failure mode below is keyed
    /// to `min_bytes` either way.
    ///
    /// Failure modes are entirely categorical and never populate
    /// `RUSTY_VESSEL_last_error`:
    /// - `RUSTY_VESSEL_E_INVALID_ARG`: `packed_id` is not a structurally
    ///   valid `RUSTY_VESSEL_RecordId`.
    /// - `RUSTY_VESSEL_E_WRONG_INSTANCE`: `packed_id` was minted by another
    ///   server instance than the one this log writes to.
    /// - `RUSTY_VESSEL_E_NOT_REGISTERED`: no record type is registered under
    ///   `packed_id` on this server.
    /// - `RUSTY_VESSEL_E_NO_SPACE`: the node pool is currently saturated.
    ///   Transient; the same call may succeed later.
    /// - `RUSTY_VESSEL_E_OVERSIZED`: the requested `min_bytes` exceeds
    ///   `RUSTY_VESSEL_Server_max_record_size`, whether because of the
    ///   configured record size limit or because no node is that large.
    ///   Retrying with the same size will not succeed; reduce the
    ///   request, raise the limit, or reconfigure the server's node
    ///   size.
    ///
    /// Aborts if `out_buf` is NULL or a reservation is already in
    /// flight on this log.
    // SAFETY: `out_buf`, and `out_avail` if non-null, must be writable.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_reserve(
        log: *mut Log,
        packed_id: i64,
        min_bytes: usize,
        out_buf: *mut *mut u8,
        out_avail: *mut usize,
    ) -> Error {
        assert!(
            !out_buf.is_null(),
            "RUSTY_VESSEL_Log_reserve: `out_buf` must not be NULL",
        );
        let log = handle!(mut log, Log);
        assert!(
            log.reservation.is_none(),
            "RUSTY_VESSEL_Log_reserve: reservation already in flight; call RUSTY_VESSEL_Log_commit first",
        );

        let Some((server_id, raw_id)) = packed_id::from_raw(packed_id) else {
            return Error::InvalidArg;
        };

        let server = handle!(log.server, Server);
        if server_id.get() != server.server.server_id().get() {
            return Error::WrongInstance;
        }

        let channel = log.core.channel_mut();
        let reserved = if out_avail.is_null() {
            channel.reserve_record(raw_id, min_bytes)
        } else {
            channel.reserve_record_atleast(raw_id, min_bytes)
        };
        match reserved {
            Ok(reservation) => {
                let (marker, buffer, id, max_size) = reservation.into_parts();
                let ptr = buffer.as_ptr().cast::<u8>();
                log.reservation = Some(ReservationSnapshot {
                    marker,
                    buffer,
                    id,
                    max_size,
                });
                unsafe { *out_buf = ptr };
                if !out_avail.is_null() {
                    unsafe { *out_avail = max_size };
                }
                Error::Ok
            }
            Err(lib::NodeError::NoSpace) => Error::NoSpace,
            Err(lib::NodeError::Oversized) => Error::Oversized,
            Err(lib::NodeError::NotLast) => Error::Other,
            Err(lib::NodeError::NotRegistered) => Error::NotRegistered,
        }
    }

    /// Commit the in-flight reservation, publishing `actual`
    /// initialized bytes from the buffer returned by the matching
    /// `RUSTY_VESSEL_Log_reserve`.
    ///
    /// `now` is an optional pointer to a caller-owned timestamp cell that
    /// amortises the emit-time clock read across a burst of commits:
    /// - `NULL`: read the monotonic clock fresh for this record.
    /// - points to `0` (unset): read the clock once, store it in the cell,
    ///   and reuse it so the whole burst shares one timestamp.
    /// - points to a non-zero value: use it verbatim.
    ///
    /// Aborts if no reservation is in flight, or if `actual`
    /// exceeds the size that was reserved.
    // SAFETY: `now`, if non-null, must point to a writable `uint64_t`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_commit(log: *mut Log, actual: usize, now: *mut u64) {
        let log = handle!(mut log, Log);
        let snapshot = log
            .reservation
            .take()
            .expect("RUSTY_VESSEL_Log_commit: no reservation in flight; call RUSTY_VESSEL_Log_reserve first");
        // `LogTime` is repr(transparent) over `u64`, so the cell pointer
        // reinterprets directly.
        let now = if now.is_null() {
            None
        } else {
            Some(unsafe { &mut *(now as *mut lib::LogTime) })
        };
        unsafe {
            log.core.channel_mut().tail_mut().commit_reservation(
                snapshot.marker,
                snapshot.buffer,
                snapshot.id,
                snapshot.max_size,
                actual,
                now,
            );
        }
    }

    /// Discard the in-flight reservation without publishing anything.
    ///
    /// The record never becomes visible to readers, and the space is
    /// handed back to the next reservation: nothing is published until
    /// `RUSTY_VESSEL_Log_commit` advances the node, so an abandoned
    /// reservation leaves no trace. Intended for callers that discover
    /// only after reserving that they cannot fill the buffer - among
    /// them a caller that reserved with `out_avail` and needs a larger
    /// reservation than the tail could give.
    ///
    /// Aborts if no reservation is in flight.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_abandon(log: *mut Log) {
        let log = handle!(mut log, Log);
        log.reservation
            .take()
            .expect("RUSTY_VESSEL_Log_abandon: no reservation in flight; call RUSTY_VESSEL_Log_reserve first");
    }

    /// Count the record being written as truncated.
    ///
    /// The writer alone knows it cut a field, and it already records
    /// that in the payload's truncation bitmap; this call is how the
    /// count reaches the server's statistics without the runtime
    /// re-reading the record. Codegen-emitted functions call it once
    /// per truncated record, before `RUSTY_VESSEL_Log_commit`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Log_note_truncated(log: *mut Log) {
        handle!(mut log, Log).core.channel_mut().note_truncated();
    }
}

// ===========================================================================
// Consumer-facing client API
//
// The handles below mirror the writer-side surface but face the other
// direction: a `RUSTY_VESSEL_Session` connects to a server, registers queries
// and channel subscriptions, and drives a poll loop that yields owned
// `RUSTY_VESSEL_Event` handles. Events render to text through the same
// `rusty_vessel::render` machinery the Rust demo client uses.
//
// Like `RUSTY_VESSEL_Log`, these handles are NOT thread-safe: the underlying
// session is single-writer single-reader (`Rc`-backed throughout).
// A handle may move between threads, but concurrent calls on one handle
// require external synchronization owned by the consumer.
// ===========================================================================

// Bring the `Render` trait's `render` method into scope for
// `RUSTY_VESSEL_Event_render`.
use lib::LibRender;

/// Kind of event yielded by `RUSTY_VESSEL_Session_poll`.
#[repr(C)]
pub enum EventKind {
    /// A registered query matched a finalized transaction. The matched
    /// transaction is reachable through the source query id and xid;
    /// whether it is from the past, via `RUSTY_VESSEL_Event_past`.
    QueryReady,
    /// The server dropped one or more matched transactions for a query
    /// because the client was too slow to ack. Read the count via
    /// `RUSTY_VESSEL_Event_dropped_count`; the source query id via
    /// `RUSTY_VESSEL_Event_source_id`.
    Dropped,
    /// A registered query was retired after a transport error; the
    /// poller has already dropped its reader. Inspect the detail via
    /// `RUSTY_VESSEL_Event_error_message`. Not produced for a query the
    /// connection ending closed; see `Disconnected`.
    QueryError,
    /// A subscribed channel produced a record; whether it is from the
    /// past, via `RUSTY_VESSEL_Event_past`.
    ChannelReady,
    /// A registered query finished replaying the retained past; every
    /// match delivered before this event predates every one after it.
    /// Read the oldest replayed timestamp via
    /// `RUSTY_VESSEL_Event_past_oldest`, whether the connection ending cut
    /// the replay short via `RUSTY_VESSEL_Event_past_cut_short`, and the
    /// source query id via `RUSTY_VESSEL_Event_source_id`. For a `PAST_ONLY`
    /// query this is the query's final event - the poller has already
    /// retired it, like `QueryError`.
    PastComplete,
    /// A channel view delivers nothing more; the session has retired
    /// it.
    ChannelEnded,
    /// A channel joined a subscription; its records follow as
    /// `ChannelReady`.
    ChannelJoined,
    /// A channel left a subscription, after its last record.
    ChannelLeft,
    /// The connection to the server ended; nothing more comes.
    /// `RUSTY_VESSEL_Session_disconnect_message` says why. Ahead of it, each
    /// subscription's channels leave it and each channel view ends,
    /// both for `RUSTY_VESSEL_CHANNEL_END_DISCONNECTED`, and each `PAST_ONLY`
    /// query still replaying ends with a `QueryError`.
    Disconnected,
    /// The session reconnected to a new server instance; what follows
    /// comes from it.
    Reconnected,
    /// A query or channel subscription joined the session, ahead of
    /// every other event naming it. Its id via
    /// `RUSTY_VESSEL_Event_source_id`; `RUSTY_VESSEL_Event_render` shows what
    /// it reads.
    SourceAdded,
    /// A query or channel subscription left the session, unregistered
    /// or retired: the last event naming it. Its id via
    /// `RUSTY_VESSEL_Event_source_id`.
    SourceEnded,
    /// What the file an import reads recorded of the capture it holds:
    /// a source of the session that exported it, or of an earlier
    /// capture, joining or leaving. It tells about the capture, not
    /// about this session's sources. `RUSTY_VESSEL_Event_render` shows it.
    CaptureNote,
    /// The session reconnecting has no server yet; delivered each time
    /// the connector's state changes, which `RUSTY_VESSEL_Event_render`
    /// shows.
    Waiting,
    /// The server registered record types after the session reached it,
    /// and the session's schema gained them; delivered ahead of every
    /// record of those types. `RUSTY_VESSEL_Event_render` names them. A query
    /// naming one compiles from here on. Only a live session delivers
    /// it.
    SchemaChanged,
}

/// Why a channel ended or left, as `RUSTY_VESSEL_Event_end_reason` reports
/// it.
#[repr(C)]
pub enum ChannelEndReason {
    /// The event is neither `ChannelEnded` nor `ChannelLeft`.
    None,
    /// The connection to the server holding the channel ended.
    Disconnected,
    /// The channel's writer closed it, and every record was delivered.
    Closed,
    /// A past-only subscription read the channel up to where it stood at
    /// subscribing.
    PastComplete,
}

/// Replay mode for `RUSTY_VESSEL_Session_add_query`: whether the query
/// starts from the server's retained past, and whether it continues
/// onto the live stream afterwards. `RUSTY_VESSEL_Session_subscribe_channel`
/// takes one too, for its channels. Binding: the server respects the
/// requested mode 1:1 and never rejects it - with no retained past,
/// the past modes deliver an empty replay and an immediate
/// `PastComplete`.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReplayMode {
    /// Deliver only transactions that finalize after the query opens.
    Live,
    /// Replay the retained past first, then continue onto the live
    /// stream.
    PastThenLive,
    /// Replay the retained past, then end the query. After the
    /// `PastComplete` event the query is retired; a session with no
    /// other sources becomes exhausted.
    PastOnly,
}

/// Encoding for `RUSTY_VESSEL_Session_dump_schema`.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DumpFormat {
    /// JSON, for consumption by tooling.
    Json,
    /// TOML, the form the schema importer accepts: a dump fed back to
    /// codegen reproduces the record hashes it was dumped from.
    Toml,
}

/// Shared tail of the two `dump_schema` entry points: reduce `metas` to the
/// source-shape tree, encode it, and hand the caller an owned `Text`. One place
/// so the producer and consumer views cannot drift on encoding or on error
/// reporting. Callers assert on `out` themselves, so the panic message names
/// the entry point the caller actually invoked.
///
/// # Safety
/// `out` must be a non-null, writable pointer to a `*mut Text`.
unsafe fn write_schema_dump(
    metas: &[&lib::LibRecordMeta],
    format: DumpFormat,
    include_unlisted: bool,
    out: *mut *mut Text,
) -> Error {
    let schema = lib::dump_schema(metas, lib::DumpOptions { include_unlisted });
    let rendered = match format {
        DumpFormat::Json => lib::schema_to_json(&schema),
        DumpFormat::Toml => lib::schema_to_toml(&schema),
    };
    match rendered {
        Ok(text) => {
            unsafe { *out = Text::into_handle(text.into_bytes()) };
            Error::Ok
        }
        Err(e) => {
            set_last_error(&e.to_string());
            Error::General
        }
    }
}

impl From<ReplayMode> for lib::LibReplayMode {
    fn from(mode: ReplayMode) -> Self {
        match mode {
            ReplayMode::Live => lib::LibReplayMode::Live,
            ReplayMode::PastThenLive => lib::LibReplayMode::PastThenLive,
            ReplayMode::PastOnly => lib::LibReplayMode::PastOnly,
        }
    }
}

// ---------------------------------------------------------------------------
// RUSTY_VESSEL_Text - owned, growable byte buffer returned by the library
// ---------------------------------------------------------------------------

/// An owned text buffer handed back by the library (e.g. a rendered
/// event or a pretty-printed query). Read the bytes with
/// `RUSTY_VESSEL_Text_bytes` and release with `RUSTY_VESSEL_Text_destroy`.
pub struct Text {
    magic: u32,
    bytes: Vec<u8>,
}

impl Text {
    const MAGIC: u32 = 0x57e8_9b04;

    fn into_handle(bytes: Vec<u8>) -> *mut Text {
        Box::into_raw(Box::new(Text {
            magic: Self::MAGIC,
            bytes,
        }))
    }

    /// Borrow the buffer's contents as a `RUSTY_VESSEL_Txt`. The range is
    /// valid until the text is destroyed. UTF-8 for rendered output,
    /// but treated as raw bytes here.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Text_bytes(text: *mut Text) -> Txt {
        let text = handle!(text, Text);
        Txt {
            b: text.bytes.as_ptr() as *const c_char,
            e: unsafe { (text.bytes.as_ptr() as *const c_char).add(text.bytes.len()) },
        }
    }

    /// Destroy a text buffer; the caller's pointer is set to NULL.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Text_destroy(p_text: *mut *mut Text) {
        let _ = take_handle!(p_text, Text);
    }
}

// ---------------------------------------------------------------------------
// RUSTY_VESSEL_StringList - snapshot of strings (e.g. channel names)
// ---------------------------------------------------------------------------

/// An ordered list of strings. Read entries with
/// `RUSTY_VESSEL_StringList_get` (the returned `Txt` borrows from the list)
/// and release with `RUSTY_VESSEL_StringList_destroy`.
pub struct StringList {
    magic: u32,
    items: Vec<String>,
}

impl StringList {
    const MAGIC: u32 = 0x8a39_23bd;

    fn into_handle(items: Vec<String>) -> *mut StringList {
        Box::into_raw(Box::new(StringList {
            magic: Self::MAGIC,
            items,
        }))
    }

    /// Number of entries in the list.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_StringList_count(list: *mut StringList) -> usize {
        handle!(list, StringList).items.len()
    }

    /// Read the entry at `index` into `*out`. Returns `false` if
    /// `index` is out of range, leaving `*out` untouched. On `true`,
    /// the `Txt` written through `out` borrows from `list` and is
    /// valid until the list is destroyed.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Txt`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_StringList_get(
        list: *mut StringList,
        index: usize,
        out: *mut Txt,
    ) -> bool {
        let list = handle!(list, StringList);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_StringList_get: `out` must not be NULL"
        );
        match list.items.get(index) {
            Some(s) => {
                unsafe { *out = s.as_str().into() };
                true
            }
            None => false,
        }
    }

    /// Destroy a string list; the caller's pointer is set to NULL.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_StringList_destroy(p_list: *mut *mut StringList) {
        let _ = take_handle!(p_list, StringList);
    }
}

/// Map a client-side error to its code. A server of another name than
/// expected is `WrongServerName`. The other client-side failures
/// (transport, disconnect, server-reported, query-compile) do not fall
/// into the categorical taxonomy, so they surface as `General`, their
/// description recorded in `RUSTY_VESSEL_last_error`.
fn client_error(error: &rusty_vessel::client::ClientError) -> Error {
    if let rusty_vessel::client::ClientError::WrongServer { .. } = error {
        return Error::WrongServerName;
    }
    set_last_error(&ErrorChain(error).to_string());
    Error::General
}

/// Map a `Claim` rejection to a categorical error. `XidMismatch` (the
/// slot no longer holds the requested xid - the `(idx, xid)` is stale or
/// the node was recycled) and `InvalidIndex` are expected categorical
/// outcomes that never populate `last_error`; `Contention` is a transient
/// the caller may retry, reported via `General` + `last_error`.
fn claim_error(reason: rusty_vessel::client::ClaimErrorReason) -> Error {
    use rusty_vessel::client::ClaimErrorReason;
    match reason {
        ClaimErrorReason::XidMismatch => Error::NotFound,
        ClaimErrorReason::InvalidIndex => Error::InvalidArg,
        ClaimErrorReason::Contention => {
            set_last_error("claim contended: node refcount too contended to acquire; retry");
            Error::General
        }
    }
}

// ---------------------------------------------------------------------------
// RUSTY_VESSEL_Event - one owned event yielded by the poll loop
// ---------------------------------------------------------------------------

/// One event produced by `RUSTY_VESSEL_Session_poll`. Owned: it outlives the
/// poll cycle that produced it and must be released with
/// `RUSTY_VESSEL_Event_destroy`.
///
/// Destroying an event is always safe, even after the session has been
/// closed. Reading an event's *contents*, however — rendering it
/// (`RUSTY_VESSEL_Event_render`) or extracting its records and fields
/// (`RUSTY_VESSEL_Event_records` / `RUSTY_VESSEL_Event_visits`) — reads from
/// the session's shared-memory mapping and is only valid while the session
/// is still open. Consume an event before closing the session.
pub struct Event {
    magic: u32,
    inner: lib::LibEvent,
    /// Lazily-formatted `QueryError` detail, kept alive so
    /// `RUSTY_VESSEL_Event_error_message` can hand back a borrowed `Txt`.
    err_cache: Option<String>,
}

/// Framing options for `RUSTY_VESSEL_Event_render` /
/// `RUSTY_VESSEL_Record_render`. Pass NULL for the defaults - both fields
/// `true`: the full aligned stream with markers. Set `markers` `false` to
/// drop the leading `*`/`-`/`!`/`=` glyph column; set `pad` `false` to
/// single-space the fields instead of aligning them to fixed columns.
#[repr(C)]
pub struct RenderOptions {
    pub markers: bool,
    pub pad: bool,
}

impl RenderOptions {
    /// Read an optional options pointer into the library options,
    /// defaulting when NULL.
    // SAFETY: `p`, if non-null, must point to a valid `RenderOptions`.
    unsafe fn read(p: *const RenderOptions) -> lib::LibRenderOptions {
        if p.is_null() {
            lib::LibRenderOptions::default()
        } else {
            let o = unsafe { &*p };
            lib::LibRenderOptions {
                markers: o.markers,
                pad: o.pad,
                ..lib::LibRenderOptions::default()
            }
        }
    }
}

impl Event {
    const MAGIC: u32 = 0xf275_66df;

    fn into_handle(inner: lib::LibEvent) -> *mut Event {
        Box::into_raw(Box::new(Event {
            magic: Self::MAGIC,
            inner,
            err_cache: None,
        }))
    }

    /// The kind of this event.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_kind(event: *mut Event) -> EventKind {
        match handle!(event, Event).inner {
            lib::LibEvent::QueryReady { .. } => EventKind::QueryReady,
            lib::LibEvent::Dropped { .. } => EventKind::Dropped,
            lib::LibEvent::QueryError { .. } => EventKind::QueryError,
            lib::LibEvent::ChannelReady { .. } => EventKind::ChannelReady,
            lib::LibEvent::PastComplete { .. } => EventKind::PastComplete,
            lib::LibEvent::ChannelEnded { .. } => EventKind::ChannelEnded,
            lib::LibEvent::ChannelJoined { .. } => EventKind::ChannelJoined,
            lib::LibEvent::ChannelLeft { .. } => EventKind::ChannelLeft,
            lib::LibEvent::Disconnected { .. } => EventKind::Disconnected,
            lib::LibEvent::Reconnected { .. } => EventKind::Reconnected,
            lib::LibEvent::Waiting { .. } => EventKind::Waiting,
            lib::LibEvent::SchemaChanged { .. } => EventKind::SchemaChanged,
            lib::LibEvent::SourceAdded { .. } => EventKind::SourceAdded,
            lib::LibEvent::SourceEnded { .. } => EventKind::SourceEnded,
            lib::LibEvent::CaptureNote { .. } => EventKind::CaptureNote,
        }
    }

    /// The id of the registered source that produced this event: the
    /// query id for `QueryReady`/`Dropped`/`QueryError`/`PastComplete`,
    /// the channel id for `ChannelReady`/`ChannelEnded`/`ChannelJoined`/
    /// `ChannelLeft`, either for `SourceAdded`/`SourceEnded`. Matches the
    /// value returned at registration; a session's queries and channels
    /// never share one. `0` for `Disconnected`, `Reconnected`,
    /// `Waiting`, `SchemaChanged` and `CaptureNote`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_source_id(event: *mut Event) -> u64 {
        match &handle!(event, Event).inner {
            lib::LibEvent::QueryReady { id, .. } => id.id(),
            lib::LibEvent::Dropped { id, .. } => id.id(),
            lib::LibEvent::QueryError { id, .. } => id.id(),
            lib::LibEvent::ChannelReady { id, .. } => id.id(),
            lib::LibEvent::PastComplete { id, .. } => id.id(),
            lib::LibEvent::ChannelEnded { id, .. } => id.id(),
            lib::LibEvent::ChannelJoined { id, .. } => id.id(),
            lib::LibEvent::ChannelLeft { id, .. } => id.id(),
            lib::LibEvent::SourceAdded { source, .. }
            | lib::LibEvent::SourceEnded { source, .. } => source.id(),
            lib::LibEvent::Disconnected { .. }
            | lib::LibEvent::Reconnected { .. }
            | lib::LibEvent::Waiting { .. }
            | lib::LibEvent::SchemaChanged { .. }
            | lib::LibEvent::CaptureNote { .. } => 0,
        }
    }

    /// For a `Dropped` event, the number of matched transactions the
    /// server discarded for this query because the client could not
    /// keep up, and for a `CaptureNote` of a drop, the number the
    /// capture misses. `0` for every other event.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_dropped_count(event: *mut Event) -> u64 {
        match &handle!(event, Event).inner {
            lib::LibEvent::Dropped { count, .. }
            | lib::LibEvent::CaptureNote {
                note: lib::LibCaptureNote::Dropped { count, .. },
                ..
            } => *count,
            _ => 0,
        }
    }

    /// For a `PastComplete` event, the wall-clock timestamp (millis
    /// since epoch) of the oldest transaction the replay reached - the
    /// honest window after any pressure-driven shrinkage. `0` when the
    /// replay was empty or cut short, and for every other kind.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_past_oldest(event: *mut Event) -> u64 {
        match &handle!(event, Event).inner {
            lib::LibEvent::PastComplete {
                oldest: Some(ts), ..
            } => ts
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            _ => 0,
        }
    }

    /// For a `QueryReady` or `ChannelReady` event, whether what it
    /// delivers comes from the past the client asked for: a match
    /// delivered before its query's `PastComplete`, or a record already
    /// in its channel when `RUSTY_VESSEL_Session_subscribe_channel` found it.
    /// Every one an import delivers is. `false` for every other kind.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_past(event: *mut Event) -> bool {
        match &handle!(event, Event).inner {
            lib::LibEvent::QueryReady { past, .. } | lib::LibEvent::ChannelReady { past, .. } => {
                *past
            }
            _ => false,
        }
    }

    /// For a `PastComplete` event, whether the connection ending cut
    /// the replay short: the session delivered it ahead of
    /// `RUSTY_VESSEL_EVENT_DISCONNECTED`. `false` for every other kind.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_past_cut_short(event: *mut Event) -> bool {
        matches!(
            &handle!(event, Event).inner,
            lib::LibEvent::PastComplete {
                cut_short: true,
                ..
            }
        )
    }

    /// The xid of the matched transaction for a `QueryReady` event, and
    /// of the channel for a `ChannelReady`, `ChannelJoined` or
    /// `ChannelLeft` event; `0` for every other kind.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_xid(event: *mut Event) -> u64 {
        match &handle!(event, Event).inner {
            lib::LibEvent::QueryReady { m, .. } => m.xid().get(),
            lib::LibEvent::ChannelReady { record, .. } => record.xid().get(),
            lib::LibEvent::ChannelJoined { xid, .. } | lib::LibEvent::ChannelLeft { xid, .. } => {
                xid.get()
            }
            _ => 0,
        }
    }

    /// The name of the channel a `ChannelReady`, `ChannelJoined` or
    /// `ChannelLeft` event is about; `None` for a channel view's record
    /// and for every other kind.
    fn channel_name(&self) -> Option<&lib::LibChannelName> {
        match &self.inner {
            lib::LibEvent::ChannelReady { record, .. } => record.name(),
            lib::LibEvent::ChannelJoined { name, .. } | lib::LibEvent::ChannelLeft { name, .. } => {
                Some(name)
            }
            _ => None,
        }
    }

    /// For a `ChannelReady`, `ChannelJoined` or `ChannelLeft` event, the
    /// channel's category as registered, as a `Txt` borrowing from the
    /// event (valid until the event is destroyed). The empty `Txt` for a
    /// channel view's record and for every other kind.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_channel_category(event: *mut Event) -> Txt {
        handle!(event, Event)
            .channel_name()
            .map_or_else(empty_txt, |name| name.category().into())
    }

    /// For a `ChannelReady`, `ChannelJoined` or `ChannelLeft` event, the
    /// channel's label as registered, as a `Txt` borrowing from the event
    /// (valid until the event is destroyed). The empty `Txt` for a
    /// channel without a label, for a channel view's record and for
    /// every other kind.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_channel_label(event: *mut Event) -> Txt {
        handle!(event, Event)
            .channel_name()
            .and_then(lib::LibChannelName::label)
            .map_or_else(empty_txt, Txt::from)
    }

    /// For a `ChannelEnded` or `ChannelLeft` event, why the channel ended
    /// or left; `RUSTY_VESSEL_CHANNEL_END_NONE` for every other kind.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_end_reason(event: *mut Event) -> ChannelEndReason {
        use rusty_vessel::client::ChannelEndReason as Reason;
        match &handle!(event, Event).inner {
            lib::LibEvent::ChannelEnded { reason, .. }
            | lib::LibEvent::ChannelLeft { reason, .. } => match reason {
                Reason::Disconnected => ChannelEndReason::Disconnected,
                Reason::Closed => ChannelEndReason::Closed,
                Reason::PastComplete => ChannelEndReason::PastComplete,
            },
            _ => ChannelEndReason::None,
        }
    }

    /// The node index (`idx`) of the matched transaction for a
    /// `QueryReady` event; `0` for every other kind.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_idx(event: *mut Event) -> u32 {
        match &handle!(event, Event).inner {
            lib::LibEvent::QueryReady { m, .. } => m.idx().get(),
            _ => 0,
        }
    }

    /// The hierarchical level of the matched transaction for a
    /// `QueryReady` event, and of the channel for a `ChannelReady` event;
    /// `0` for every other kind. A context match spanning transactions at
    /// different levels carries each transaction's own level on its
    /// `RUSTY_VESSEL_VisitInfo`; this reports only the focal one.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_level(event: *mut Event) -> u8 {
        match &handle!(event, Event).inner {
            lib::LibEvent::QueryReady { m, .. } => m.level(),
            lib::LibEvent::ChannelReady { record, .. } => record.level(),
            _ => 0,
        }
    }

    /// When the event happened, in milliseconds since the Unix epoch, for
    /// a `Dropped`, `ChannelJoined`, `ChannelLeft`, `Disconnected`,
    /// `Reconnected`, `Waiting`, `SchemaChanged`, `SourceAdded`,
    /// `SourceEnded` or `CaptureNote` event; `0` for every other kind.
    /// A `QueryReady`'s or `ChannelReady`'s records carry their own
    /// timestamps.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_time_ms(event: *mut Event) -> u64 {
        match &handle!(event, Event).inner {
            lib::LibEvent::Dropped { time, .. }
            | lib::LibEvent::ChannelJoined { time, .. }
            | lib::LibEvent::ChannelLeft { time, .. }
            | lib::LibEvent::Disconnected { time, .. }
            | lib::LibEvent::Reconnected { time, .. }
            | lib::LibEvent::Waiting { time, .. }
            | lib::LibEvent::SchemaChanged { time, .. }
            | lib::LibEvent::SourceAdded { time, .. }
            | lib::LibEvent::SourceEnded { time, .. }
            | lib::LibEvent::CaptureNote { time, .. } => system_time_ms(*time),
            lib::LibEvent::QueryReady { .. }
            | lib::LibEvent::QueryError { .. }
            | lib::LibEvent::PastComplete { .. }
            | lib::LibEvent::ChannelReady { .. }
            | lib::LibEvent::ChannelEnded { .. } => 0,
        }
    }

    /// For a `QueryError` event, the failure description as a `Txt`
    /// borrowing from the event (valid until the event is destroyed).
    /// The empty `Txt` for every other kind.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_error_message(event: *mut Event) -> Txt {
        let event = handle!(mut event, Event);
        let lib::LibEvent::QueryError { error, .. } = &event.inner else {
            return Txt {
                b: std::ptr::null(),
                e: std::ptr::null(),
            };
        };
        let msg = event
            .err_cache
            .get_or_insert_with(|| ErrorChain(error).to_string());
        msg.as_str().into()
    }

    /// Render this event to text in the same multi-line form the Rust
    /// demo client emits (a transaction header plus one line per
    /// record, a context tree, a channel `=` record line, or a `!` notice).
    /// Writes the owned buffer through `out` on success.
    ///
    /// `focus_label`, when non-NULL, is the marker suffixed to the
    /// header of the matched transaction (`<< label >>`); pass NULL for
    /// no marker. `options`, when non-NULL, sets the framing toggles; pass
    /// NULL for the defaults (markers on, columns aligned).
    ///
    /// Returns `INVALID_ARG` (leaving `*out` untouched) if `focus_label`
    /// is non-NULL but not valid UTF-8.
    // SAFETY: `focus_label`, if non-null, must be a NUL-terminated C
    // string; `options`, if non-null, must point to a valid
    // `RenderOptions`; `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Text *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_render(
        event: *mut Event,
        focus_label: *const c_char,
        options: *const RenderOptions,
        out: *mut *mut Text,
    ) -> Error {
        let event = handle!(event, Event);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Event_render: `out` must not be NULL"
        );
        let label = if focus_label.is_null() {
            None
        } else {
            match unsafe { copy_c_str(focus_label) } {
                Some(s) => Some(s),
                None => return Error::InvalidArg,
            }
        };
        let opts = unsafe { RenderOptions::read(options) };
        let mut buf: Vec<u8> = Vec::new();
        let mut renderer = lib::LibRenderer::new(&mut buf, label).with_options(opts);
        match event.inner.render(&mut renderer, None) {
            Ok(()) => {
                unsafe { *out = Text::into_handle(buf) };
                Error::Ok
            }
            Err(e) => {
                set_last_error(&format!("render failed: {e}"));
                Error::General
            }
        }
    }

    /// Destroy an event; the caller's pointer is set to NULL.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_destroy(p_event: *mut *mut Event) {
        let _ = take_handle!(p_event, Event);
    }
}

// ---------------------------------------------------------------------------
// RUSTY_VESSEL_Session - live connection + query/channel event loop
// ---------------------------------------------------------------------------

/// A live consumer session: a connection to a Rusty Vessel server plus the
/// query/channel event loop layered on top. Built with
/// `RUSTY_VESSEL_Session_connect`, driven with `RUSTY_VESSEL_Session_poll`,
/// and released with `RUSTY_VESSEL_Session_close`.
/// Per-query options for `RUSTY_VESSEL_Session_add_query` and
/// `RUSTY_VESSEL_Session_describe_query`. Allocate with
/// `RUSTY_VESSEL_QueryOptions_new`, which holds the library defaults,
/// configure via the `RUSTY_VESSEL_QueryOptions_set_*` setters, and pass by
/// pointer; the handle is read at the call and may be reused or
/// destroyed afterwards. A NULL handle means the defaults.
pub struct QueryOptions {
    magic: u32,
    inner: lib::LibQueryOptions,
}

impl QueryOptions {
    const MAGIC: u32 = 0x9b2d_71c5;

    /// The options behind `ptr`, or the defaults for NULL.
    fn resolve(ptr: *const QueryOptions) -> lib::LibQueryOptions {
        if ptr.is_null() {
            lib::LibQueryOptions::default()
        } else {
            handle!(ptr, QueryOptions).inner.clone()
        }
    }

    /// Allocate an options handle initialized to library defaults.
    #[unsafe(no_mangle)]
    pub extern "C" fn RUSTY_VESSEL_QueryOptions_new() -> *mut QueryOptions {
        Box::into_raw(Box::new(QueryOptions {
            magic: Self::MAGIC,
            inner: lib::LibQueryOptions::default(),
        }))
    }

    /// Destroy an options handle; the caller's pointer is set to NULL.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_QueryOptions_destroy(p_options: *mut *mut QueryOptions) {
        let _ = take_handle!(p_options, QueryOptions);
    }

    /// Deliver each match together with the surrounding transaction
    /// tree's root as context, deferring delivery until every
    /// transaction in the tree has finalized. Off by default.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_QueryOptions_set_with_context(
        options: *mut QueryOptions,
        with_context: bool,
    ) {
        handle!(mut options, QueryOptions).inner.with_context = with_context;
    }

    /// Per-query buffer capacity hint, clamped by the server; `0`, the
    /// default, requests the server default.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_QueryOptions_set_buffer_capacity(
        options: *mut QueryOptions,
        capacity: u32,
    ) {
        handle!(mut options, QueryOptions).inner.buffer_capacity =
            (capacity != 0).then_some(capacity);
    }

    /// Where the query starts: live by default, or replaying the
    /// server's retained past ahead of (or instead of) the live stream,
    /// closing the replay with a `PastComplete` event.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_QueryOptions_set_replay(
        options: *mut QueryOptions,
        replay: ReplayMode,
    ) {
        handle!(mut options, QueryOptions).inner.replay = replay.into();
    }

    /// Hold every record type a glob selects to the match as if it were
    /// named exactly, so a type the match does not fit fails the compile
    /// instead of being skipped. Off by default.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_QueryOptions_set_strict_globs(
        options: *mut QueryOptions,
        strict_globs: bool,
    ) {
        handle!(mut options, QueryOptions).inner.strict_globs = strict_globs;
    }
}

pub struct Session {
    magic: u32,
    inner: lib::LibSession,
    /// The disconnect description `RUSTY_VESSEL_Session_disconnect_message`
    /// returned last, kept alive for the `Txt` borrowing it.
    disconnect_cache: Option<String>,
}

impl Session {
    const MAGIC: u32 = 0x6f9a_d65f;

    /// The live session `RUSTY_VESSEL_Session_connect` made.
    fn live(&self) -> &lib::LibLiveSession {
        self.inner
            .live()
            .expect("RUSTY_VESSEL_Session_connect makes a live session")
    }

    /// As `live`, mutably.
    fn live_mut(&mut self) -> &mut lib::LibLiveSession {
        self.inner
            .live_mut()
            .expect("RUSTY_VESSEL_Session_connect makes a live session")
    }

    /// Connect to the server listening at `path`, performing the
    /// handshake, and promote the connection to a session. `timeout_ms`
    /// bounds each read and write of the handshake, and the wait for
    /// room in the server's listen queue. `client_name` is the identifier the
    /// server records for this consumer.
    ///
    /// Returns `INVALID_ARG` for a NULL or non-UTF-8 `path` /
    /// `client_name`; `General` (with `RUSTY_VESSEL_last_error`) for a
    /// connection, handshake, or session-setup failure. Writes the
    /// session through `out` on success, leaving `*out` untouched on
    /// failure.
    // SAFETY: `path` and `client_name` must be non-null, NUL-terminated
    // C strings; `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Session *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_connect(
        path: *const c_char,
        client_name: *const c_char,
        timeout_ms: u64,
        out: *mut *mut Session,
    ) -> Error {
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Session_connect: `out` must not be NULL"
        );
        let Some(path) = (unsafe { copy_c_str(path) }) else {
            return Error::InvalidArg;
        };
        let Some(client_name) = (unsafe { copy_c_str(client_name) }) else {
            return Error::InvalidArg;
        };
        let timeout = std::time::Duration::from_millis(timeout_ms);
        let connection = match lib::LibConnection::connect(Path::new(&path), &client_name, timeout)
        {
            Ok(c) => c,
            Err(e) => return client_error(&e),
        };
        match lib::LibSession::from_connection(connection) {
            Ok(inner) => {
                unsafe {
                    *out = Box::into_raw(Box::new(Session {
                        magic: Self::MAGIC,
                        inner,
                        disconnect_cache: None,
                    }))
                };
                Error::Ok
            }
            Err(e) => client_error(&e),
        }
    }

    /// Round-trip a no-payload ping to verify the connection is alive.
    /// Returns `General` (with `RUSTY_VESSEL_last_error`) on transport
    /// failure.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_ping(session: *mut Session) -> Error {
        let session = handle!(mut session, Session);
        match session.live_mut().connection_mut().ping(None) {
            Ok(_) => Error::Ok,
            Err(e) => client_error(&e),
        }
    }

    /// The server's self-reported name, as a `Txt` borrowing from the
    /// session, valid until the next `RUSTY_VESSEL_Session_poll`, which may
    /// reconnect, or until the session is closed.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_server_name(session: *mut Session) -> Txt {
        let session = handle!(session, Session);
        session
            .live()
            .connection()
            .server_info()
            .name
            .as_str()
            .into()
    }

    /// The server's info, free text it sent after its name, as a `Txt`
    /// borrowing from the session, the empty `Txt` for none. Valid until
    /// the next `RUSTY_VESSEL_Session_poll`, which may reconnect, or until
    /// the session is closed.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_server_info(session: *mut Session) -> Txt {
        let session = handle!(session, Session);
        match &session.live().connection().server_info().info {
            Some(info) => info.as_str().into(),
            None => Txt {
                b: null(),
                e: null(),
            },
        }
    }

    /// The connection id the server assigned to this session.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_connection_id(session: *mut Session) -> u64 {
        handle!(session, Session)
            .live()
            .connection()
            .connection_id()
    }

    /// The reason the server recorded for ending the session's current
    /// connection, as a `Txt` borrowing from the session, valid until the
    /// session is closed or this function is called again. Probes the
    /// server without blocking, so it answers "is the server still
    /// there?" after any error, not only after one observed on the
    /// control channel. The empty `Txt` while the server is still
    /// connected.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_disconnect_message(session: *mut Session) -> Txt {
        let session = handle!(mut session, Session);
        match session
            .live_mut()
            .connection_mut()
            .check_disconnect()
            .map(|info| info.to_string())
        {
            Some(message) => session.disconnect_cache.insert(message).as_str().into(),
            None => Txt {
                b: std::ptr::null(),
                e: std::ptr::null(),
            },
        }
    }

    /// Arm the tripwire so the server can forcefully terminate this
    /// session on shutdown. Requires `RUSTY_VESSEL_install_sigio_handler`
    /// to have been called first. Idempotent. Returns `General` on
    /// failure.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_install_tripwire(session: *mut Session) -> Error {
        let session = handle!(mut session, Session);
        match session.live_mut().connection_mut().install_tripwire() {
            Ok(()) => Error::Ok,
            Err(e) => client_error(&e),
        }
    }

    /// Open a query on the session under `options` (NULL for the
    /// defaults; see `RUSTY_VESSEL_QueryOptions`) and return its id (written
    /// through `out_query_id`).
    ///
    /// Returns `INVALID_ARG` for a NULL/non-UTF-8 `expr`; `General`
    /// (with `RUSTY_VESSEL_last_error`) for a compile or transport failure.
    // SAFETY: `expr` must be a non-null, NUL-terminated C string;
    // `options` must be NULL or a live `RUSTY_VESSEL_QueryOptions`;
    // `out_query_id` must be a non-null, writable pointer to a u64.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_add_query(
        session: *mut Session,
        expr: *const c_char,
        options: *const QueryOptions,
        out_query_id: *mut u64,
    ) -> Error {
        let session = handle!(mut session, Session);
        assert!(
            !out_query_id.is_null(),
            "RUSTY_VESSEL_Session_add_query: `out_query_id` must not be NULL"
        );
        let Some(expr) = (unsafe { copy_c_str(expr) }) else {
            return Error::InvalidArg;
        };
        let options = QueryOptions::resolve(options);
        match session.inner.add_query(lib::QueryExpr::from(expr), options) {
            Ok(id) => {
                unsafe { *out_query_id = id.id() };
                Error::Ok
            }
            Err(e) => client_error(&e),
        }
    }

    /// Compile `expr` as `RUSTY_VESSEL_Session_add_query` would under
    /// `options` (NULL for the defaults) and write its pretty-printed
    /// compiled form through `out` as an owned `RUSTY_VESSEL_Text`, without
    /// registering a reader. Returns `INVALID_ARG` for a NULL/non-UTF-8
    /// `expr`; `General` for a compile or transport failure.
    // SAFETY: `expr` must be a non-null, NUL-terminated C string;
    // `options` must be NULL or a live `RUSTY_VESSEL_QueryOptions`; `out`
    // must be a non-null, writable pointer to a `RUSTY_VESSEL_Text *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_describe_query(
        session: *mut Session,
        expr: *const c_char,
        options: *const QueryOptions,
        out: *mut *mut Text,
    ) -> Error {
        let session = handle!(mut session, Session);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Session_describe_query: `out` must not be NULL"
        );
        let Some(expr) = (unsafe { copy_c_str(expr) }) else {
            return Error::InvalidArg;
        };
        let options = QueryOptions::resolve(options);
        match session
            .inner
            .describe_query(lib::QueryExpr::from(expr), options)
        {
            Ok(pretty) => {
                unsafe { *out = Text::into_handle(pretty.into_bytes()) };
                Error::Ok
            }
            Err(e) => client_error(&e),
        }
    }

    /// Render the session's record schema in `format` through `out` as an
    /// owned `RUSTY_VESSEL_Text` the caller frees with
    /// `RUSTY_VESSEL_Text_destroy`.
    ///
    /// Drains pending registrations first, so the dump reflects everything the
    /// server has published up to this call.
    ///
    /// `include_unlisted` adds record types the schema marks `unlisted`. Left
    /// false, a dump is the schema's default enumeration, which those types
    /// are excluded from by definition - they are still loggable and queryable
    /// by exact name.
    ///
    /// Record IDs are deliberately absent from the output: they are assigned
    /// per server run and describe a session rather than a schema. Returns
    /// `General` on a serialization failure, with `RUSTY_VESSEL_last_error`
    /// set.
    // SAFETY: `session` must be a non-null, live `RUSTY_VESSEL_Session`;
    // `out` must be a non-null, writable pointer to a `RUSTY_VESSEL_Text *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_dump_schema(
        session: *mut Session,
        format: DumpFormat,
        include_unlisted: bool,
        out: *mut *mut Text,
    ) -> Error {
        let session = handle!(mut session, Session);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Session_dump_schema: `out` must not be NULL"
        );
        let schema = session.inner.schema();
        schema.refresh();
        unsafe { write_schema_dump(&schema.record_types(), format, include_unlisted, out) }
    }

    /// Refresh the session's schema: `RUSTY_VESSEL_Session_compile_query`
    /// after this knows every record type the server registered by then, and
    /// a later `RUSTY_VESSEL_Session_poll` announces the ones it found as
    /// `RUSTY_VESSEL_EVENT_SCHEMA_CHANGED`, ahead of any record of them. An
    /// import's schema is whole from the start, and this does nothing there.
    // SAFETY: `session` must be a non-null, live `RUSTY_VESSEL_Session`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_refresh_schema(session: *mut Session) {
        handle!(session, Session).inner.schema().refresh();
    }

    /// Subscribe to the channels `pattern` matches, under one id written
    /// through `out`, read as `replay` says. `pattern` is
    /// `category(glob,...)`: the channels in `category` whose name one of
    /// the globs matches, `*` in a glob standing for any run of
    /// characters; a bare `category` takes every channel in it. Matching
    /// nothing is not an error. Each channel joins with a
    /// `ChannelJoined` event, and leaves with `ChannelLeft` after its
    /// last record.
    ///
    /// Under `RUSTY_VESSEL_REPLAY_LIVE` the channels registered now start at
    /// their live edge, and the ones registered later are read from
    /// their oldest retained record; under
    /// `RUSTY_VESSEL_REPLAY_PAST_THEN_LIVE` every channel is read from its
    /// oldest retained record. Under `RUSTY_VESSEL_REPLAY_PAST_ONLY` the
    /// subscription takes only the channels registered now, each up to where
    /// it stood at subscribing, where it leaves for
    /// `RUSTY_VESSEL_CHANNEL_END_PAST_COMPLETE`, and is retired once the last
    /// has left.
    ///
    /// Returns `INVALID_ARG` for a NULL, non-UTF-8 or invalid `pattern`,
    /// and `General` on transport failure.
    // SAFETY: `pattern` must be a non-null, NUL-terminated C string; `out`
    // must be a non-null, writable pointer to a `uint64_t`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_subscribe_channel(
        session: *mut Session,
        pattern: *const c_char,
        replay: ReplayMode,
        out: *mut u64,
    ) -> Error {
        let session = handle!(mut session, Session);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Session_subscribe_channel: `out` must not be NULL"
        );
        let Some(pattern) = (unsafe { copy_c_str(pattern) }) else {
            return Error::InvalidArg;
        };
        let Some(pattern) = rusty_vessel::channel::ChannelPattern::new(&pattern) else {
            return Error::InvalidArg;
        };
        let options = lib::LibChannelOptions {
            replay: replay.into(),
        };
        match session.inner.subscribe_channel(&pattern, options) {
            Ok(id) => {
                unsafe { *out = id.id() };
                Error::Ok
            }
            Err(e) => client_error(&e),
        }
    }

    /// Open a real-time channel view over a node identified by its
    /// `(idx, xid)` and register it with the session's event loop.
    /// The single channel id is written through `out`; records appended to
    /// the node then surface via `RUSTY_VESSEL_Session_poll` as
    /// `ChannelReady` events, exactly like a name-subscribed channel.
    ///
    /// Returns `INVALID_ARG` if `idx` or `xid` is zero; `NOT_FOUND` if the
    /// slot no longer holds `xid` (the pair is stale / the node was
    /// recycled); and `GENERAL` (with `RUSTY_VESSEL_last_error`) on transient
    /// claim contention or a transport failure.
    // SAFETY: `out` must be a non-null, writable pointer to a `uint64_t`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_add_channel_view(
        session: *mut Session,
        idx: u32,
        xid: u64,
        out: *mut u64,
    ) -> Error {
        let session = handle!(mut session, Session);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Session_add_channel_view: `out` must not be NULL"
        );
        let (Some(idx), Some(xid)) = (NonZeroU32::new(idx), NonZeroU64::new(xid)) else {
            return Error::InvalidArg;
        };
        match session.live_mut().add_channel_view(idx, xid) {
            Ok(id) => {
                unsafe { *out = id.id() };
                Error::Ok
            }
            Err(rusty_vessel::client::ClientError::Claim(reason)) => claim_error(reason),
            Err(e) => client_error(&e),
        }
    }

    /// Advance a subscribed channel to its current live edge, discarding
    /// any buffered records without delivering them. Returns `NOT_FOUND`
    /// if `channel_id` is not a currently-registered channel, `OK`
    /// otherwise.
    // SAFETY: `session` must be a non-null, live `RUSTY_VESSEL_Session`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_channel_fast_forward(
        session: *mut Session,
        channel_id: u64,
    ) -> Error {
        let session = handle!(session, Session);
        if session
            .inner
            .channel_fast_forward(lib::LibChannelId::from_raw(channel_id))
        {
            Error::Ok
        } else {
            Error::NotFound
        }
    }

    /// Read the static context of the channel at `index` among those
    /// registered under `channel_id` - its transaction xid and
    /// hierarchical level.
    ///
    /// Writes the xid through `out_xid` and the level through `out_level`.
    /// Returns `NOT_FOUND` if `channel_id` names no registered channel or
    /// `index` is past its last channel (leaving both out-params
    /// untouched), `OK` otherwise.
    // SAFETY: `session` must be a non-null, live `RUSTY_VESSEL_Session`;
    // `out_xid` and `out_level` must be non-null, writable pointers.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_channel_info(
        session: *mut Session,
        channel_id: u64,
        index: usize,
        out_xid: *mut u64,
        out_level: *mut u8,
    ) -> Error {
        let session = handle!(session, Session);
        assert!(
            !out_xid.is_null(),
            "RUSTY_VESSEL_Session_channel_info: `out_xid` must not be NULL"
        );
        assert!(
            !out_level.is_null(),
            "RUSTY_VESSEL_Session_channel_info: `out_level` must not be NULL"
        );
        match session
            .inner
            .channel_info(lib::LibChannelId::from_raw(channel_id))
            .get(index)
        {
            Some(&(xid, level)) => {
                unsafe {
                    *out_xid = xid.get();
                    *out_level = level;
                }
                Error::Ok
            }
            None => Error::NotFound,
        }
    }

    /// List the channels visible to the server, as the texts they display
    /// as, by category. Writes an owned `RUSTY_VESSEL_StringList` through
    /// `out`. Does not register anything.
    /// Returns `General` on transport failure.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_StringList *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_list_channels(
        session: *mut Session,
        out: *mut *mut StringList,
    ) -> Error {
        let session = handle!(mut session, Session);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Session_list_channels: `out` must not be NULL"
        );
        match session.inner.list_channels() {
            Ok(categories) => {
                let texts = categories
                    .iter()
                    .flat_map(lib::LibChannelCategory::channel_names)
                    .map(|name| name.to_string())
                    .collect();
                unsafe { *out = StringList::into_handle(texts) };
                Error::Ok
            }
            Err(e) => client_error(&e),
        }
    }

    /// Whether the session has nothing left to do: no registered
    /// queries or channels, and no sign of the connection ending, or a
    /// `Disconnected` event the session does not reconnect after.
    /// `RUSTY_VESSEL_Session_poll` does not tell the end: a client's loop
    /// polls until this is `true`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_is_exhausted(session: *mut Session) -> bool {
        handle!(session, Session).inner.is_exhausted()
    }

    /// Whether the session reconnects after a `Disconnected` event, as
    /// `RUSTY_VESSEL_Session_poll` says; on until turned off. The poll reads
    /// it at each call, so a client stops at a disconnect by turning it
    /// off, at the latest at the `Disconnected` event: the session is
    /// then exhausted.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_set_reconnect(
        session: *mut Session,
        reconnect: bool,
    ) {
        handle!(mut session, Session).inner.set_reconnect(reconnect);
    }

    /// Set the server name the session expects to `name`. The session
    /// ends at a later server of another name, `RUSTY_VESSEL_Session_poll`
    /// returning `RUSTY_VESSEL_E_WRONG_SERVER_NAME`.
    ///
    /// Returns `RUSTY_VESSEL_E_INVALID_ARG` for a NULL or non-UTF-8 `name`,
    /// and `RUSTY_VESSEL_E_WRONG_SERVER_NAME`, setting nothing, when the
    /// server being read has another name. Neither populates
    /// `RUSTY_VESSEL_last_error`.
    // SAFETY: `name`, if non-null, must be a NUL-terminated C string.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_expect_server_name(
        session: *mut Session,
        name: *const c_char,
    ) -> Error {
        let session = handle!(mut session, Session);
        let Some(name) = (unsafe { copy_c_str(name) }) else {
            return Error::InvalidArg;
        };
        match session.inner.expect_server_name(&name) {
            Ok(()) => Error::Ok,
            Err(e) => client_error(&e),
        }
    }

    /// Yield the next event, blocking up to `timeout_ms` (or
    /// indefinitely when `timeout_ms == RUSTY_VESSEL_POLL_INFINITE`) for a
    /// wake-up if nothing is already buffered.
    ///
    /// On success, writes either an owned `RUSTY_VESSEL_Event *` through
    /// `out` (caller destroys it) or `NULL` when the timeout elapsed
    /// with nothing to deliver, or the session is exhausted. It does not
    /// tell the end: a client's loop polls while
    /// `RUSTY_VESSEL_Session_is_exhausted` is false, and a loop on this call
    /// alone never ends. Per-query recv errors arrive in-band as
    /// `QueryError` events, and the connection ending as a
    /// `Disconnected` event once what can still be delivered has been.
    /// After it the session reconnects as `Session::poll` does, unless
    /// turned off with `RUSTY_VESSEL_Session_set_reconnect`, with `Waiting`
    /// events while there is no server and a `Reconnected`
    /// event ahead of anything from the next. A session that does not
    /// reconnect is exhausted, and the call writes `NULL` without
    /// waiting; `RUSTY_VESSEL_Session_disconnect_message` says why. A session
    /// ending at a server of another name than
    /// `RUSTY_VESSEL_Session_expect_server_name` expects returns
    /// `WrongServerName`, and other session-level failures `General`
    /// (with `RUSTY_VESSEL_last_error`), each leaving `*out` untouched.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Event *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_poll(
        session: *mut Session,
        timeout_ms: u64,
        out: *mut *mut Event,
    ) -> Error {
        let session = handle!(mut session, Session);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Session_poll: `out` must not be NULL"
        );
        let timeout = if timeout_ms == POLL_INFINITE {
            None
        } else {
            Some(std::time::Duration::from_millis(timeout_ms))
        };
        match session.inner.poll(timeout) {
            Ok(Some(event)) => {
                unsafe { *out = Event::into_handle(event) };
                Error::Ok
            }
            Ok(None) => {
                unsafe { *out = null_mut() };
                Error::Ok
            }
            Err(e) => client_error(&e),
        }
    }

    /// Close the session and the underlying connection, flushing any
    /// pending releases to the server. The caller's pointer is set to
    /// NULL. Outstanding `RUSTY_VESSEL_Event` handles may still be destroyed
    /// safely after this call, but their contents must not be read once
    /// the session is closed (see `RUSTY_VESSEL_Event`).
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Session_close(p_session: *mut *mut Session) {
        let _ = take_handle!(p_session, Session);
    }
}

/// Install the process-global `SIGIO` handler that backs
/// `RUSTY_VESSEL_Session_install_tripwire`. Call once before arming any
/// session's tripwire. Returns `General` (with `RUSTY_VESSEL_last_error`) if
/// the handler could not be installed.
#[unsafe(no_mangle)]
pub extern "C" fn RUSTY_VESSEL_install_sigio_handler() -> Error {
    match rusty_vessel::client::tripwire::install_sigio_handler() {
        Ok(()) => Error::Ok,
        Err(e) => {
            set_last_error(&format!("install SIGIO handler: {e}"));
            Error::General
        }
    }
}

// ===========================================================================
// RUSTY_VESSEL_Query - a compiled, reusable per-record predicate
//
// Compiled once against a session's record registry, then applied to
// individual records as a stand-alone predicate.
// ===========================================================================

/// A compiled query usable as a stand-alone record predicate. Built with
/// `RUSTY_VESSEL_Session_compile_query`, applied with
/// `RUSTY_VESSEL_Query_matches_record`, released with
/// `RUSTY_VESSEL_Query_destroy`.
pub struct Query {
    magic: u32,
    inner: lib::LibCompiledQuery,
}

impl Query {
    const MAGIC: u32 = 0xa6fb_5b02;
}

/// Compile `expr` against the session's record registry into a reusable
/// `RUSTY_VESSEL_Query`. Compile-only: registers no reader and performs no
/// server round-trip. Returns `INVALID_ARG` for a NULL/non-UTF-8 `expr`;
/// `General` (with the rendered diagnostic in `RUSTY_VESSEL_last_error`) on a
/// compile failure. Writes the query through `out` on success, leaving
/// `*out` untouched on failure.
// SAFETY: `expr` must be a non-null, NUL-terminated C string; `out` must
// be a non-null, writable pointer to a `RUSTY_VESSEL_Query *`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Session_compile_query(
    session: *mut Session,
    expr: *const c_char,
    out: *mut *mut Query,
) -> Error {
    let session = handle!(session, Session);
    assert!(
        !out.is_null(),
        "RUSTY_VESSEL_Session_compile_query: `out` must not be NULL"
    );
    let Some(expr) = (unsafe { copy_c_str(expr) }) else {
        return Error::InvalidArg;
    };
    match session
        .inner
        .compile_query(lib::QueryExpr::from(expr), Default::default())
    {
        Ok(compiled) => {
            unsafe {
                *out = Box::into_raw(Box::new(Query {
                    magic: Query::MAGIC,
                    inner: compiled,
                }))
            };
            Error::Ok
        }
        Err(e) => client_error(&e),
    }
}

/// Test whether `rec` satisfies `query`, in the transaction context
/// `(xid, level, anchor_ms)`. The context is caller-supplied match
/// context, not properties of the record. `vxid`, `{level}`, and
/// `[@delta]` terms in the query resolve against exactly these values.
///
/// Passing `xid = 0` for a record with unknown transaction context will
/// make `vxid` terms evaluate as unsatisfied while the rest of the
/// predicate still applies. `anchor_ms` is the transaction's wall-clock
/// start time in milliseconds since the Unix epoch; passing `0` means
/// "no anchor" and makes `[@delta]` terms unsatisfied the same way.
/// `[@time]` terms need no context; they compare the record's own
/// timestamp.
///
/// Aborts on a NULL/mismatched query, a NULL record, or a record whose
/// id is zero. `query` and `rec` must originate from the same server's
/// registry.
// SAFETY: `query` must be a live `RUSTY_VESSEL_Query`; `rec` must be a
// `RUSTY_VESSEL_Record` filled by this library whose originating event is
// still alive and whose session is still open.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Query_matches_record(
    query: *const Query,
    rec: *const Record,
    xid: u64,
    level: u8,
    anchor_ms: u64,
) -> bool {
    let query = handle!(query, Query);
    assert!(
        !rec.is_null(),
        "RUSTY_VESSEL_Query_matches_record: `rec` must not be NULL"
    );
    let (meta, data) = unsafe { record_parts(rec) };
    let rec = unsafe { &*rec };
    // Rebuild the borrowed node::Record the matcher consumes. The
    // timestamp reconstructed from the descriptor's millis is exact -
    // the record's producer-side stamp at storage resolution - so
    // `[@time]` terms compare against the real value.
    let node_rec = rusty_vessel::node::Record {
        id: NonZeroU16::new(rec.id)
            .expect("RUSTY_VESSEL_Query_matches_record: record id must be nonzero"),
        length: rec.length,
        timestamp: std::time::UNIX_EPOCH + std::time::Duration::from_millis(rec.timestamp_ms),
        data,
        meta,
    };
    let mut txn = rusty_vessel::query::TxnCtx::new(NonZeroU64::new(xid), level);
    if anchor_ms != 0 {
        txn = txn.anchor(std::time::UNIX_EPOCH + std::time::Duration::from_millis(anchor_ms));
    }
    query.inner.matches_record(&node_rec, txn)
}

/// Release a `RUSTY_VESSEL_Query` and NULL the caller's pointer. Independent
/// of any session or event lifetime.
// SAFETY: `p_query` must be a non-null, writable pointer to a
// `RUSTY_VESSEL_Query *`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Query_destroy(p_query: *mut *mut Query) {
    let _ = take_handle!(p_query, Query);
}

// ===========================================================================
// Structured record access
//
// Beyond rendering, a consumer can walk the records of a matched
// transaction (or a channel record) and read individual fields by type.
// The surface is deliberately flat: `RUSTY_VESSEL_Event_records` /
// `RUSTY_VESSEL_Event_visits` hand back owned list handles of
// `RUSTY_VESSEL_Record` values, and the typed reads
// (`RUSTY_VESSEL_Record_read_u16`, `_read_str`, `_read_enum`, ...) hang off a
// `RUSTY_VESSEL_Record` directly, indexed by field position. No opaque
// metadata pointer is dereferenced by C; a record carries its metadata
// internally.
//
// LIFETIME CONTRACT: a `RUSTY_VESSEL_Record`'s `Txt` members and what its
// `internal_*` members point to borrow from the event the record came from,
// which in turn reads the session's shared memory. They are valid only
// while BOTH that event is alive (not yet destroyed) AND the session is
// still open. The same applies to every `RUSTY_VESSEL_RecordList` /
// `RUSTY_VESSEL_VisitList` and to the `Txt` ranges returned by `_read_str` /
// `_read_enum` / `_field_name`. Copy anything you need to outlive the
// event before destroying it or closing the session.
// ===========================================================================

/// Static field type of a record field, as reported by
/// `RUSTY_VESSEL_Record_field_type`. The variant determines which
/// `RUSTY_VESSEL_Record_read_*` accessor reads the field.
#[repr(C)]
pub enum FieldType {
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
    /// Variable-length byte string; read with `RUSTY_VESSEL_Record_read_str`.
    Str,
    /// Enumerated value stored as u8; read the numeric value with
    /// `RUSTY_VESSEL_Record_read_u8` or the variant text with
    /// `RUSTY_VESSEL_Record_read_enum`.
    Enum,
    /// IP address; read with `RUSTY_VESSEL_Record_read_ip`.
    IpAddr,
    /// Varnishlog-style prefixed text (`[prefix][delimiter][value]`);
    /// read with the `RUSTY_VESSEL_Record_read_text_*` accessors.
    Text,
    /// Wall-clock instant stored as epoch microseconds; read with
    /// `RUSTY_VESSEL_Record_read_ts`.
    Timestamp,
}

fn map_field_type(t: &lib::LibFieldType) -> FieldType {
    match t {
        lib::LibFieldType::U8 => FieldType::U8,
        lib::LibFieldType::U16 => FieldType::U16,
        lib::LibFieldType::U32 => FieldType::U32,
        lib::LibFieldType::U64 => FieldType::U64,
        lib::LibFieldType::I8 => FieldType::I8,
        lib::LibFieldType::I16 => FieldType::I16,
        lib::LibFieldType::I32 => FieldType::I32,
        lib::LibFieldType::I64 => FieldType::I64,
        lib::LibFieldType::F32 => FieldType::F32,
        lib::LibFieldType::F64 => FieldType::F64,
        lib::LibFieldType::Str => FieldType::Str,
        lib::LibFieldType::Enum(_) => FieldType::Enum,
        lib::LibFieldType::IpAddr => FieldType::IpAddr,
        lib::LibFieldType::Text => FieldType::Text,
        lib::LibFieldType::Timestamp => FieldType::Timestamp,
    }
}

/// One record from a matched transaction or a channel. A by-value
/// descriptor whose `Txt` members borrow from the originating event, as
/// do its library internal `internal_*` members (see the lifetime
/// contract above). Pass the whole `RUSTY_VESSEL_Record` to the
/// `RUSTY_VESSEL_Record_*` accessors.
#[repr(C)]
pub struct Record {
    /// Record-type id (the raw registry id, not a packed
    /// `RUSTY_VESSEL_RecordId`).
    pub id: u16,
    /// Declared record length in bytes.
    pub length: u16,
    /// Transaction id of the record's source.
    pub xid: u64,
    /// Hierarchical level of the record's source: the channel's for a
    /// channel record, the transaction's for a match's.
    pub level: u8,
    /// Producer-side timestamp, milliseconds since the Unix epoch.
    pub timestamp_ms: u64,
    /// Raw record bytes, borrowed from the originating event.
    pub data: Txt,
    /// The category of the channel the record came off, borrowed from
    /// the originating event; empty (`b == e`) for a transaction record
    /// and for a record of a channel view.
    pub channel_category: Txt,
    /// The label of the channel the record came off, borrowed from the
    /// originating event; empty for a channel without a label, for a
    /// transaction record and for a record of a channel view.
    pub channel_label: Txt,
    /// Library internal; do not read or change. (An opaque pointer to
    /// the record's metadata.)
    pub internal_meta: *const c_void,
    /// Library internal; do not read or change. (An opaque pointer to
    /// the name of the channel the record came off, null for a
    /// transaction record and for a record of a channel view.)
    pub internal_channel: *const c_void,
}

fn system_time_ms(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Internal record descriptor: borrowed pointers into one event's
/// backing store, gathered eagerly when a list is built. `xid`, `level`
/// and the channel name come from the record's surrounding context (the
/// match, visit, or channel), not the record itself.
#[derive(Clone, Copy)]
struct RecDesc {
    id: u16,
    length: u16,
    xid: u64,
    level: u8,
    timestamp_ms: u64,
    data_ptr: *const u8,
    data_len: usize,
    /// The record's channel name, null for a transaction record and for
    /// a record of a channel view.
    channel: *const lib::LibChannelName,
    meta: *const lib::LibRecordMeta,
}

impl RecDesc {
    fn of(
        r: &rusty_vessel::node::Record,
        xid: u64,
        level: u8,
        channel: Option<&lib::LibChannelName>,
    ) -> RecDesc {
        RecDesc {
            id: r.id.get(),
            length: r.length,
            xid,
            level,
            timestamp_ms: system_time_ms(r.timestamp),
            data_ptr: r.data.as_ptr(),
            data_len: r.data.len(),
            channel: channel.map_or(std::ptr::null(), |channel| channel as *const _),
            meta: r.meta as *const lib::LibRecordMeta,
        }
    }

    fn to_record(self) -> Record {
        // SAFETY: a set `channel` points into the originating event,
        // which outlives the records built from it.
        let (channel_category, channel_label) = match unsafe { self.channel.as_ref() } {
            Some(channel) => (
                channel.category().into(),
                channel.label().map_or_else(empty_txt, Txt::from),
            ),
            None => (empty_txt(), empty_txt()),
        };
        Record {
            id: self.id,
            length: self.length,
            xid: self.xid,
            level: self.level,
            timestamp_ms: self.timestamp_ms,
            data: Txt {
                b: self.data_ptr as *const c_char,
                e: unsafe { (self.data_ptr as *const c_char).add(self.data_len) },
            },
            channel_category,
            channel_label,
            internal_meta: self.meta as *const c_void,
            internal_channel: self.channel as *const c_void,
        }
    }
}

/// Re-borrow the metadata and data backing a `RUSTY_VESSEL_Record`.
// SAFETY: `rec` must be a non-null pointer to a `RUSTY_VESSEL_Record` filled
// by this library whose originating event is still alive and whose
// session is still open.
unsafe fn record_parts<'a>(rec: *const Record) -> (&'a lib::LibRecordMeta, &'a [u8]) {
    assert!(!rec.is_null());
    let rec = unsafe { &*rec };
    let meta = unsafe { &*(rec.internal_meta as *const lib::LibRecordMeta) };
    let b = rec.data.b as *const u8;
    let data = if b.is_null() {
        &[][..]
    } else {
        let len = (rec.data.e as usize) - (rec.data.b as usize);
        unsafe { std::slice::from_raw_parts(b, len) }
    };
    (meta, data)
}

/// Map a typed-read failure to a categorical code. None populate
/// `RUSTY_VESSEL_last_error` (hot-path reads). `InvalidArg` means the wrong
/// `read_*` was used for the field's type; `NotFound` means an optional
/// field is absent; `Other` means the record bytes are too short for
/// the field (a malformed record).
fn field_err(e: lib::LibFieldError) -> Error {
    match e {
        lib::LibFieldError::TypeMismatch => Error::InvalidArg,
        lib::LibFieldError::Absent => Error::NotFound,
        lib::LibFieldError::DataTooShort => Error::Other,
    }
}

fn empty_txt() -> Txt {
    Txt {
        b: std::ptr::null(),
        e: std::ptr::null(),
    }
}

fn bytes_txt(bytes: &[u8]) -> Txt {
    Txt {
        b: bytes.as_ptr() as *const c_char,
        e: unsafe { (bytes.as_ptr() as *const c_char).add(bytes.len()) },
    }
}

// ---------------------------------------------------------------------------
// RUSTY_VESSEL_RecordList - the records of one transaction chain or channel
// ---------------------------------------------------------------------------

/// An ordered list of `RUSTY_VESSEL_Record`s. Read entries with
/// `RUSTY_VESSEL_RecordList_get` and release with
/// `RUSTY_VESSEL_RecordList_destroy`. Borrows from the originating event (see
/// the structured-access lifetime contract).
pub struct RecordList {
    magic: u32,
    recs: Vec<RecDesc>,
}

impl RecordList {
    const MAGIC: u32 = 0x7bd6_7e29;

    fn into_handle(recs: Vec<RecDesc>) -> *mut RecordList {
        Box::into_raw(Box::new(RecordList {
            magic: Self::MAGIC,
            recs,
        }))
    }

    /// Number of records in the list.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordList_count(list: *mut RecordList) -> usize {
        handle!(list, RecordList).recs.len()
    }

    /// Fill `*out` with the record at `index`. Returns `false` if
    /// `index` is out of range, leaving `*out` untouched.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Record`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordList_get(
        list: *mut RecordList,
        index: usize,
        out: *mut Record,
    ) -> bool {
        let list = handle!(list, RecordList);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_RecordList_get: `out` must not be NULL"
        );
        match list.recs.get(index) {
            Some(desc) => {
                unsafe { *out = desc.to_record() };
                true
            }
            None => false,
        }
    }

    /// Destroy a record list; the caller's pointer is set to NULL.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_RecordList_destroy(p_list: *mut *mut RecordList) {
        let _ = take_handle!(p_list, RecordList);
    }
}

// ---------------------------------------------------------------------------
// RUSTY_VESSEL_VisitList - the per-transaction visits of a (context) match
// ---------------------------------------------------------------------------

/// Per-visit header for a context-tree walk: one entry per transaction
/// chain visited in pre-order. `matched` marks the transaction that
/// satisfied the predicate.
#[repr(C)]
pub struct VisitInfo {
    /// Depth within the context tree; `0` for the root / a contextless match.
    pub depth: usize,
    /// Hierarchical level stamped on the transaction.
    pub level: u8,
    /// Transaction id of this visit.
    pub xid: u64,
    /// Node index of this visit's head. Paired with `xid`, this is the
    /// `(idx, xid)` for `RUSTY_VESSEL_Session_add_channel_view`.
    pub idx: u32,
    /// Whether this visit is the focal (predicate-satisfying) transaction.
    pub matched: bool,
}

struct VisitDesc {
    info: VisitInfo,
    recs: Vec<RecDesc>,
}

/// An ordered list of visits produced by `RUSTY_VESSEL_Event_visits`. Read
/// headers with `RUSTY_VESSEL_VisitList_get`, the records of a visit with
/// `RUSTY_VESSEL_VisitList_records`, and release with
/// `RUSTY_VESSEL_VisitList_destroy`. Borrows from the originating event.
pub struct VisitList {
    magic: u32,
    visits: Vec<VisitDesc>,
}

impl VisitList {
    const MAGIC: u32 = 0x3961_7d60;

    fn into_handle(visits: Vec<VisitDesc>) -> *mut VisitList {
        Box::into_raw(Box::new(VisitList {
            magic: Self::MAGIC,
            visits,
        }))
    }

    /// Number of visits in the list.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_VisitList_count(list: *mut VisitList) -> usize {
        handle!(list, VisitList).visits.len()
    }

    /// Fill `*out` with the visit header at `index`. Returns `false`
    /// if `index` is out of range, leaving `*out` untouched.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_VisitInfo`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_VisitList_get(
        list: *mut VisitList,
        index: usize,
        out: *mut VisitInfo,
    ) -> bool {
        let list = handle!(list, VisitList);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_VisitList_get: `out` must not be NULL"
        );
        match list.visits.get(index) {
            Some(v) => {
                unsafe {
                    *out = VisitInfo {
                        depth: v.info.depth,
                        level: v.info.level,
                        xid: v.info.xid,
                        idx: v.info.idx,
                        matched: v.info.matched,
                    }
                };
                true
            }
            None => false,
        }
    }

    /// Write the records of the visit at `index` through `out` as an
    /// owned `RUSTY_VESSEL_RecordList`. Returns `NOT_FOUND` if `index` is out
    /// of range, leaving `*out` untouched. The returned list borrows
    /// from the same event as `list`.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_RecordList *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_VisitList_records(
        list: *mut VisitList,
        index: usize,
        out: *mut *mut RecordList,
    ) -> Error {
        let list = handle!(list, VisitList);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_VisitList_records: `out` must not be NULL"
        );
        match list.visits.get(index) {
            Some(v) => {
                let recs = v.recs.clone();
                unsafe { *out = RecordList::into_handle(recs) };
                Error::Ok
            }
            None => Error::NotFound,
        }
    }

    /// Destroy a visit list; the caller's pointer is set to NULL.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_VisitList_destroy(p_list: *mut *mut VisitList) {
        let _ = take_handle!(p_list, VisitList);
    }
}

impl Event {
    /// Gather the records of this event into an owned
    /// `RUSTY_VESSEL_RecordList`, written through `out`. For a `QueryReady`
    /// event these are the records of the matched transaction chain;
    /// for `ChannelReady`, the single channel record; for `Dropped` and
    /// `QueryError`, an empty list. The list borrows from this event
    /// (see the structured-access lifetime contract).
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_RecordList *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_records(
        event: *mut Event,
        out: *mut *mut RecordList,
    ) -> Error {
        let event = handle!(event, Event);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Event_records: `out` must not be NULL"
        );
        let recs: Vec<RecDesc> = match &event.inner {
            lib::LibEvent::QueryReady { m, .. } => {
                // The flat stream is the matched chain, so every record
                // shares the match's xid; it carries no channel name.
                let xid = m.xid().get();
                let level = m.level();
                m.records()
                    .map(|r| RecDesc::of(&r, xid, level, None))
                    .collect()
            }
            lib::LibEvent::ChannelReady { record, .. } => {
                let xid = record.xid().get();
                vec![RecDesc::of(
                    &record.as_record(),
                    xid,
                    record.level(),
                    record.name(),
                )]
            }
            lib::LibEvent::Dropped { .. }
            | lib::LibEvent::QueryError { .. }
            | lib::LibEvent::PastComplete { .. }
            | lib::LibEvent::ChannelEnded { .. }
            | lib::LibEvent::ChannelJoined { .. }
            | lib::LibEvent::ChannelLeft { .. }
            | lib::LibEvent::Disconnected { .. }
            | lib::LibEvent::Reconnected { .. }
            | lib::LibEvent::Waiting { .. }
            | lib::LibEvent::SchemaChanged { .. }
            | lib::LibEvent::SourceAdded { .. }
            | lib::LibEvent::SourceEnded { .. }
            | lib::LibEvent::CaptureNote { .. } => Vec::new(),
        };
        unsafe { *out = RecordList::into_handle(recs) };
        Error::Ok
    }

    /// Gather the context-tree visits of a `QueryReady` event into an
    /// owned `RUSTY_VESSEL_VisitList`, written through `out`. A contextless
    /// match yields a single visit (the matched chain); a context match
    /// yields the surrounding tree in pre-order. `ChannelReady`,
    /// `Dropped`, and `QueryError` events yield an empty list. Borrows
    /// from this event.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_VisitList *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Event_visits(
        event: *mut Event,
        out: *mut *mut VisitList,
    ) -> Error {
        let event = handle!(event, Event);
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Event_visits: `out` must not be NULL"
        );
        let mut visits: Vec<VisitDesc> = Vec::new();
        if let lib::LibEvent::QueryReady { m, .. } = &event.inner {
            for visit in m.visits() {
                // Records in a visit share that visit's transaction xid;
                // context visits are transactions, not registered
                // channels.
                let xid = visit.xid().get();
                let level = visit.level();
                let recs = visit
                    .records()
                    .map(|r| RecDesc::of(&r, xid, level, None))
                    .collect();
                visits.push(VisitDesc {
                    info: VisitInfo {
                        depth: visit.depth(),
                        level: visit.level(),
                        xid: visit.xid().get(),
                        idx: visit.head_idx().get(),
                        matched: visit.matched(),
                    },
                    recs,
                });
            }
        }
        unsafe { *out = VisitList::into_handle(visits) };
        Error::Ok
    }
}

impl Record {
    /// The record type's name, as a `Txt` borrowing from the record's
    /// metadata.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_name(rec: *const Record) -> Txt {
        let (meta, _) = unsafe { record_parts(rec) };
        meta.name().into()
    }

    /// Render this record's payload - the field content per the record
    /// type's display spec - into a freshly allocated `RUSTY_VESSEL_Text`
    /// through `out`. This is the payload body alone, with no framing;
    /// for a framed line see `RUSTY_VESSEL_Record_render`. On success `*out`
    /// owns a `RUSTY_VESSEL_Text` the caller frees with
    /// `RUSTY_VESSEL_Text_destroy`; on failure `*out` is left untouched.
    // SAFETY: `rec` must be a non-null `RUSTY_VESSEL_Record` filled by this
    // library whose originating event is still alive; `out` must be a
    // non-null, writable pointer to a `RUSTY_VESSEL_Text *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_render_payload(
        rec: *const Record,
        out: *mut *mut Text,
    ) -> Error {
        use std::fmt::Write as _;
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Record_render_payload: `out` must not be NULL"
        );
        let (meta, data) = unsafe { record_parts(rec) };
        let mut buf = String::new();
        match write!(buf, "{}", lib::LibRecordPayload { meta, data }) {
            Ok(()) => {
                unsafe { *out = Text::into_handle(buf.into_bytes()) };
                Error::Ok
            }
            Err(e) => {
                set_last_error(&format!("render failed: {e}"));
                Error::General
            }
        }
    }

    /// Render this record as a self-contained line into a freshly
    /// allocated `RUSTY_VESSEL_Text` through `out`. The format is
    /// `[=] <abs-ts> <identity> <name> <payload>`, where `identity` is
    /// `@<channel>` for a record of a registered channel and `#<xid>`
    /// otherwise. `options` sets the framing toggles (pass NULL for the
    /// defaults, markers on + aligned): with `markers` on the line carries
    /// a `=` marker; with `pad` on the identity and name align to fixed
    /// columns. Unlike
    /// `RUSTY_VESSEL_Event_render`, the timestamp is always absolute and
    /// there is no depth/tree framing. On success `*out` owns a
    /// `RUSTY_VESSEL_Text` the caller frees with `RUSTY_VESSEL_Text_destroy`;
    /// on failure `*out` is left untouched.
    // SAFETY: `rec` must be a non-null `RUSTY_VESSEL_Record` filled by this
    // library whose originating event is still alive; `options`, if
    // non-null, must point to a valid `RenderOptions`; `out` must be a
    // non-null, writable pointer to a `RUSTY_VESSEL_Text *`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_render(
        rec: *const Record,
        options: *const RenderOptions,
        out: *mut *mut Text,
    ) -> Error {
        use std::fmt::Write as _;
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Record_render: `out` must not be NULL"
        );
        let (meta, data) = unsafe { record_parts(rec) };
        let r = unsafe { &*rec };
        // SAFETY: a set `internal_channel` was filled by this library and
        // points into the originating event, alive per `rec`'s contract.
        let channel = unsafe { (r.internal_channel as *const lib::LibChannelName).as_ref() };
        let opts = unsafe { RenderOptions::read(options) };
        let line = lib::LibRecordLine {
            timestamp: std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_millis(r.timestamp_ms),
            xid: r.xid,
            channel,
            meta,
            data,
            past: false,
        };
        let mut buf = String::new();
        match write!(buf, "{}", line.styled(opts)) {
            Ok(()) => {
                unsafe { *out = Text::into_handle(buf.into_bytes()) };
                Error::Ok
            }
            Err(e) => {
                set_last_error(&format!("render failed: {e}"));
                Error::General
            }
        }
    }

    /// Whether the record's type is a phantom (an unresolved record id).
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_is_phantom(rec: *const Record) -> bool {
        let (meta, _) = unsafe { record_parts(rec) };
        meta.is_phantom()
    }

    /// Number of declared fields on the record's type.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_field_count(rec: *const Record) -> usize {
        let (meta, _) = unsafe { record_parts(rec) };
        meta.fields().len()
    }

    /// The name of field `index`, as a `Txt` borrowing from the
    /// record's metadata. Empty for an unnamed field or an out-of-range
    /// index.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_field_name(
        rec: *const Record,
        index: usize,
    ) -> Txt {
        let (meta, _) = unsafe { record_parts(rec) };
        match meta.fields().get(index) {
            Some(field) => field.name.as_str().into(),
            None => empty_txt(),
        }
    }

    /// Write the static type of field `index` through `out`. Returns
    /// `false` if `index` is out of range, leaving `*out` untouched.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_FieldType`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_field_type(
        rec: *const Record,
        index: usize,
        out: *mut FieldType,
    ) -> bool {
        let (meta, _) = unsafe { record_parts(rec) };
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Record_field_type: `out` must not be NULL"
        );
        match meta.fields().get(index) {
            Some(f) => {
                unsafe { *out = map_field_type(&f.field_type) };
                true
            }
            None => false,
        }
    }

    /// Whether field `index` is optional (carries a presence bit).
    /// `false` for a mandatory field or an out-of-range index.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_field_is_optional(
        rec: *const Record,
        index: usize,
    ) -> bool {
        let (meta, _) = unsafe { record_parts(rec) };
        meta.fields().get(index).is_some_and(|f| f.is_optional())
    }

    /// Write whether the optional field `index` is present in this
    /// record through `out` (mandatory fields are always present).
    /// Returns `InvalidArg` for an out-of-range index; `Other` if the
    /// record bytes are too short to hold the presence bit.
    // SAFETY: `out` must be a non-null, writable pointer to a bool.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_field_is_present(
        rec: *const Record,
        index: usize,
        out: *mut bool,
    ) -> Error {
        let (meta, data) = unsafe { record_parts(rec) };
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Record_field_is_present: `out` must not be NULL"
        );
        let Some(field) = meta.fields().get(index) else {
            return Error::InvalidArg;
        };
        match field.is_present(data) {
            Ok(b) => {
                unsafe { *out = b };
                Error::Ok
            }
            Err(e) => field_err(e),
        }
    }

    /// Write whether the value of field `index` was cut short when this
    /// record was written through `out`. A field that cannot truncate -
    /// anything but a `Str` or a `Text` - is never truncated. Returns
    /// `InvalidArg` for an out-of-range index; `Other` if the record
    /// bytes are too short to hold the truncation bit.
    // SAFETY: `out` must be a non-null, writable pointer to a bool.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_field_is_truncated(
        rec: *const Record,
        index: usize,
        out: *mut bool,
    ) -> Error {
        let (meta, data) = unsafe { record_parts(rec) };
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Record_field_is_truncated: `out` must not be NULL"
        );
        let Some(field) = meta.fields().get(index) else {
            return Error::InvalidArg;
        };
        match field.is_truncated(data) {
            Ok(b) => {
                unsafe { *out = b };
                Error::Ok
            }
            Err(e) => field_err(e),
        }
    }

    /// Whether any field of this record was cut short when it was
    /// written - the whole-record question the rendered line's `T` flag
    /// answers. `false` for a record whose type has no field that can
    /// truncate, and `false` rather than an error for one whose bytes
    /// are too short to hold the bitmap; the per-field accessor is where
    /// that reports as `Other`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_truncated(rec: *const Record) -> bool {
        let (meta, data) = unsafe { record_parts(rec) };
        meta.any_truncated(data)
    }

    /// Read field `index` as a `Str` (variable-length byte string),
    /// writing the borrowed range through `out`. `Text` fields are a
    /// distinct type - use the `RUSTY_VESSEL_Record_read_text_*` accessors
    /// for those. Returns `InvalidArg` on a type mismatch, `NotFound` if
    /// absent, `Other` if truncated.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Txt`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_str(
        rec: *const Record,
        index: usize,
        out: *mut Txt,
    ) -> Error {
        unsafe { read_bytes_field(rec, index, out, |f, d| f.read_str(d)) }
    }

    /// Read enum field `index` as its variant display text, writing the
    /// borrowed range through `out`. Returns `InvalidArg` on a type
    /// mismatch, `NotFound` if absent, `Other` if truncated.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Txt`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_enum(
        rec: *const Record,
        index: usize,
        out: *mut Txt,
    ) -> Error {
        let (meta, data) = unsafe { record_parts(rec) };
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Record_read_enum: `out` must not be NULL"
        );
        let Some(field) = meta.fields().get(index) else {
            return Error::InvalidArg;
        };
        match field.read_enum(data) {
            Ok(text) => {
                unsafe { *out = text.into() };
                Error::Ok
            }
            Err(e) => field_err(e),
        }
    }

    /// Look up the numeric value of an enum variant on field `index` by
    /// name (case-insensitive, matching identifier or display text),
    /// writing it through `out`. Returns `false` if `index` is out of
    /// range, the field is not an enum, `name` is NULL/non-UTF-8, or no
    /// variant matches.
    // SAFETY: `name` must be a non-null, NUL-terminated C string; `out`
    // must be a non-null, writable pointer to a u8.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_enum_value(
        rec: *const Record,
        index: usize,
        name: *const c_char,
        out: *mut u8,
    ) -> bool {
        let (meta, _) = unsafe { record_parts(rec) };
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Record_enum_value: `out` must not be NULL"
        );
        let Some(name) = (unsafe { copy_c_str(name) }) else {
            return false;
        };
        let Some(field) = meta.fields().get(index) else {
            return false;
        };
        match field.enum_value(&name) {
            Some(v) => {
                unsafe { *out = v };
                true
            }
            None => false,
        }
    }

    /// Read IP field `index`, writing the address through `out` in the
    /// 16-byte IPv4-mapped form used by `RUSTY_VESSEL_Ip`. Returns
    /// `InvalidArg` on a type mismatch, `NotFound` if absent, `Other`
    /// if truncated.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Ip`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_ip(
        rec: *const Record,
        index: usize,
        out: *mut Ip,
    ) -> Error {
        let (meta, data) = unsafe { record_parts(rec) };
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Record_read_ip: `out` must not be NULL"
        );
        let Some(field) = meta.fields().get(index) else {
            return Error::InvalidArg;
        };
        match field.read_ip(data) {
            Ok(ip) => {
                let bytes = match ip {
                    std::net::IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
                    std::net::IpAddr::V6(v6) => v6.octets(),
                };
                unsafe { *out = Ip { bytes } };
                Error::Ok
            }
            Err(e) => field_err(e),
        }
    }

    /// Read the prefix portion of `Text` field `index`, writing the
    /// borrowed range through `out`. A `Text` field is laid out as
    /// `[prefix][delimiter][value]`. Returns `InvalidArg` on a type
    /// mismatch, `Other` if truncated.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Txt`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_text_prefix(
        rec: *const Record,
        index: usize,
        out: *mut Txt,
    ) -> Error {
        unsafe { read_bytes_field(rec, index, out, |f, d| f.read_text_prefix(d)) }
    }

    /// Read the delimiter portion of `Text` field `index`, writing the
    /// borrowed range through `out`. See
    /// `RUSTY_VESSEL_Record_read_text_prefix` for the error contract.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Txt`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_text_delimiter(
        rec: *const Record,
        index: usize,
        out: *mut Txt,
    ) -> Error {
        unsafe { read_bytes_field(rec, index, out, |f, d| f.read_text_delimiter(d)) }
    }

    /// Read the value portion of `Text` field `index` (everything after
    /// the prefix and delimiter), writing the borrowed range through
    /// `out`. See `RUSTY_VESSEL_Record_read_text_prefix` for the error
    /// contract.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Txt`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_text_value(
        rec: *const Record,
        index: usize,
        out: *mut Txt,
    ) -> Error {
        unsafe { read_bytes_field(rec, index, out, |f, d| f.read_text_value(d)) }
    }

    /// Read the full content of `Text` field `index` (prefix +
    /// delimiter + value, i.e. the record bytes after the two length
    /// header bytes), writing the borrowed range through `out`. See
    /// `RUSTY_VESSEL_Record_read_text_prefix` for the error contract.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Txt`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_text_full(
        rec: *const Record,
        index: usize,
        out: *mut Txt,
    ) -> Error {
        unsafe { read_bytes_field(rec, index, out, |f, d| f.read_text_full(d)) }
    }

    /// Read the `n`th whitespace-separated subfield (1-based) of the
    /// value portion of `Text` field `index`, writing the borrowed
    /// range through `out`. Returns `InvalidArg` on a type mismatch,
    /// `Other` if truncated, and `NotFound` if the value has fewer than
    /// `n` whitespace-separated words.
    // SAFETY: `out` must be a non-null, writable pointer to a
    // `RUSTY_VESSEL_Txt`.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_text_subfield(
        rec: *const Record,
        index: usize,
        n: usize,
        out: *mut Txt,
    ) -> Error {
        let (meta, data) = unsafe { record_parts(rec) };
        assert!(
            !out.is_null(),
            "RUSTY_VESSEL_Record_read_text_subfield: `out` must not be NULL"
        );
        let Some(field) = meta.fields().get(index) else {
            return Error::InvalidArg;
        };
        match field.read_text_subfield(data, n) {
            Ok(Some(s)) => {
                unsafe { *out = s.into() };
                Error::Ok
            }
            Ok(None) => Error::NotFound,
            Err(e) => field_err(e),
        }
    }
}

/// Shared body for the typed scalar `RUSTY_VESSEL_Record_read_<ty>`
/// accessors: resolve field `index`, run `read` against the record bytes, and
/// write the value through `out`. `InvalidArg` on a type mismatch or
/// out-of-range index, `NotFound` if absent, `Other` if the record bytes
/// are too short.
/// Shared body for the byte-range readers (`read_str` and the
/// `read_text_*` family): resolve field `index`, run `read`, and write
/// the borrowed result through `out` as a `Txt`. Same categorical error
/// contract as `read_scalar`.
// SAFETY: `out` must be a non-null, writable pointer to a `RUSTY_VESSEL_Txt`;
// `rec` must satisfy `record_parts`.
unsafe fn read_bytes_field<'a>(
    rec: *const Record,
    index: usize,
    out: *mut Txt,
    read: impl FnOnce(&'a lib::LibFieldDescriptor, &'a [u8]) -> Result<&'a [u8], lib::LibFieldError>,
) -> Error {
    assert!(!out.is_null());
    let (meta, data) = unsafe { record_parts::<'a>(rec) };
    let Some(field) = meta.fields().get(index) else {
        return Error::InvalidArg;
    };
    match read(field, data) {
        Ok(bytes) => {
            unsafe { *out = bytes_txt(bytes) };
            Error::Ok
        }
        Err(e) => field_err(e),
    }
}

// SAFETY: `out` must be a non-null, writable pointer to `T`; `rec` must
// satisfy `record_parts`.
unsafe fn read_scalar<T>(
    rec: *const Record,
    index: usize,
    out: *mut T,
    read: impl FnOnce(&lib::LibFieldDescriptor, &[u8]) -> Result<T, lib::LibFieldError>,
) -> Error {
    assert!(!out.is_null());
    let (meta, data) = unsafe { record_parts(rec) };
    let Some(field) = meta.fields().get(index) else {
        return Error::InvalidArg;
    };
    match read(field, data) {
        Ok(v) => {
            unsafe { *out = v };
            Error::Ok
        }
        Err(e) => field_err(e),
    }
}

// The scalar readers are written out explicitly (not generated by a
// macro) so cbindgen, which does not expand macros, emits a prototype
// for each. `read_u8` also accepts `Enum` fields, matching the Rust
// accessor. SAFETY for each: `out` must be a non-null, writable pointer
// to the matching scalar type.

/// Read field `index` as a `uint8_t` (also valid for `Enum` fields).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_u8(
    rec: *const Record,
    index: usize,
    out: *mut u8,
) -> Error {
    unsafe { read_scalar(rec, index, out, |f, d| f.read_u8(d)) }
}

/// Read field `index` as a `uint16_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_u16(
    rec: *const Record,
    index: usize,
    out: *mut u16,
) -> Error {
    unsafe { read_scalar(rec, index, out, |f, d| f.read_u16(d)) }
}

/// Read field `index` as a `uint32_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_u32(
    rec: *const Record,
    index: usize,
    out: *mut u32,
) -> Error {
    unsafe { read_scalar(rec, index, out, |f, d| f.read_u32(d)) }
}

/// Read field `index` as a `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_u64(
    rec: *const Record,
    index: usize,
    out: *mut u64,
) -> Error {
    unsafe { read_scalar(rec, index, out, |f, d| f.read_u64(d)) }
}

/// Read field `index` as an `int8_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_i8(
    rec: *const Record,
    index: usize,
    out: *mut i8,
) -> Error {
    unsafe { read_scalar(rec, index, out, |f, d| f.read_i8(d)) }
}

/// Read field `index` as an `int16_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_i16(
    rec: *const Record,
    index: usize,
    out: *mut i16,
) -> Error {
    unsafe { read_scalar(rec, index, out, |f, d| f.read_i16(d)) }
}

/// Read field `index` as an `int32_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_i32(
    rec: *const Record,
    index: usize,
    out: *mut i32,
) -> Error {
    unsafe { read_scalar(rec, index, out, |f, d| f.read_i32(d)) }
}

/// Read field `index` as an `int64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_i64(
    rec: *const Record,
    index: usize,
    out: *mut i64,
) -> Error {
    unsafe { read_scalar(rec, index, out, |f, d| f.read_i64(d)) }
}

/// Read field `index` as a `float`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_f32(
    rec: *const Record,
    index: usize,
    out: *mut f32,
) -> Error {
    unsafe { read_scalar(rec, index, out, |f, d| f.read_f32(d)) }
}

/// Read field `index` as a `double`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_f64(
    rec: *const Record,
    index: usize,
    out: *mut f64,
) -> Error {
    unsafe { read_scalar(rec, index, out, |f, d| f.read_f64(d)) }
}

/// Read timestamp field `index` as epoch microseconds in an `int64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn RUSTY_VESSEL_Record_read_ts(
    rec: *const Record,
    index: usize,
    out: *mut i64,
) -> Error {
    unsafe { read_scalar(rec, index, out, |f, d| f.read_ts(d)) }
}

#[cfg(test)]
mod ip_tests {
    use super::*;

    fn v4_mapped(a: u8, b: u8, c: u8, d: u8) -> [u8; 16] {
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, a, b, c, d]
    }

    #[test]
    fn from_v4_octets_produces_mapped_layout() {
        let ip = RUSTY_VESSEL_Ip_from_v4_octets(192, 168, 1, 1);
        assert_eq!(ip.bytes, v4_mapped(192, 168, 1, 1));
    }

    #[test]
    fn from_v4_be_matches_octets_regardless_of_host_endian() {
        // 192.168.1.1 in network order is the byte sequence
        // c0 a8 01 01. Build a u32 whose in-memory bytes are
        // that sequence on this host via from_ne_bytes.
        let addr_be = u32::from_ne_bytes([192, 168, 1, 1]);
        let ip = RUSTY_VESSEL_Ip_from_v4_be(addr_be);
        assert_eq!(ip.bytes, v4_mapped(192, 168, 1, 1));
    }

    #[test]
    fn from_v6_bytes_copies_through() {
        let src: [u8; 16] = [
            0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01,
        ];
        let ip = unsafe { RUSTY_VESSEL_Ip_from_v6_bytes(src.as_ptr()) };
        assert_eq!(ip.bytes, src);
    }

    #[test]
    fn from_str_v4_matches_octets() {
        let s = std::ffi::CString::new("192.168.1.1").unwrap();
        let mut out = Ip { bytes: [0u8; 16] };
        let rc = unsafe { RUSTY_VESSEL_Ip_from_str(s.as_ptr(), &mut out as *mut _) };
        assert!(matches!(rc, Error::Ok));
        assert_eq!(out.bytes, v4_mapped(192, 168, 1, 1));
    }

    #[test]
    fn from_str_v6_matches_hand_computed() {
        let s = std::ffi::CString::new("2001:db8::1").unwrap();
        let mut out = Ip { bytes: [0u8; 16] };
        let rc = unsafe { RUSTY_VESSEL_Ip_from_str(s.as_ptr(), &mut out as *mut _) };
        assert!(matches!(rc, Error::Ok));
        assert_eq!(
            out.bytes,
            [
                0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01
            ],
        );
    }

    #[test]
    fn from_str_rejects_garbage_and_leaves_out_untouched() {
        let s = std::ffi::CString::new("not an ip").unwrap();
        let sentinel = [0xAAu8; 16];
        let mut out = Ip { bytes: sentinel };
        let rc = unsafe { RUSTY_VESSEL_Ip_from_str(s.as_ptr(), &mut out as *mut _) };
        assert!(matches!(rc, Error::InvalidArg));
        assert_eq!(out.bytes, sentinel);
    }

    #[test]
    fn from_str_rejects_null_s() {
        let mut out = Ip { bytes: [0u8; 16] };
        let rc = unsafe { RUSTY_VESSEL_Ip_from_str(std::ptr::null(), &mut out as *mut _) };
        assert!(matches!(rc, Error::InvalidArg));
    }

    #[test]
    fn from_str_rejects_null_out() {
        let s = std::ffi::CString::new("1.2.3.4").unwrap();
        let rc = unsafe { RUSTY_VESSEL_Ip_from_str(s.as_ptr(), std::ptr::null_mut()) };
        assert!(matches!(rc, Error::InvalidArg));
    }
}

#[cfg(test)]
mod event_tests {
    use super::*;
    use rusty_vessel::client::{CaptureSource, SourceKind};

    #[test]
    fn a_drop_notes_count_reads_as_a_drops() {
        let query = CaptureSource {
            kind: SourceKind::Query {
                with_context: false,
            },
            id: 1,
            text: "*".into(),
        };
        let mut event = Event::into_handle(lib::LibEvent::CaptureNote {
            generation: 1,
            time: std::time::SystemTime::UNIX_EPOCH,
            note: lib::LibCaptureNote::Dropped { query, count: 7 },
        });
        unsafe {
            assert_eq!(Event::RUSTY_VESSEL_Event_dropped_count(event), 7);
            Event::RUSTY_VESSEL_Event_destroy(&mut event);
        }
    }
}
