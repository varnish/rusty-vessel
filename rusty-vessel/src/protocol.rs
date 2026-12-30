// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::fmt::{self, Display};
use std::num::NonZeroU32;
use std::os::fd::{AsFd, OwnedFd};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::query::QueryExpr;
use crate::transfer_fd::TransferFd;

pub const PROTOCOL_MARKER: &str = "RUSTY-VESSEL";
pub const PROTOCOL_VERSION_MAJOR: u32 = 3;
pub const PROTOCOL_VERSION_MINOR: u32 = 0;

pub const HANDSHAKE_HELLO: &str = "HELLO";
pub const HANDSHAKE_ERROR: &str = "ERROR";

type LimitedConfig<const LIMIT: usize> = bincode::config::Configuration<
    bincode::config::LittleEndian,
    bincode::config::Varint,
    bincode::config::Limit<LIMIT>,
>;

/// The encoding of every message. A string or byte vector is allocated
/// at the length the message declares before its bytes are read, so
/// decoding without a limit lets a few bytes ask for more memory than
/// there is and abort the process. The limit counts a field at its
/// decoded size, at most eight times what it takes in the message.
/// Encoding ignores it.
pub const BINCODE_CONFIG: LimitedConfig<{ 8 * MAX_SERVER_MESSAGE_SIZE }> =
    bincode::config::standard().with_limit::<{ 8 * MAX_SERVER_MESSAGE_SIZE }>();

/// What the server decodes a client's messages with: [`BINCODE_CONFIG`]
/// under the limit that goes with the smaller messages it accepts.
pub const CLIENT_MESSAGE_CONFIG: LimitedConfig<{ 8 * MAX_MESSAGE_SIZE }> =
    bincode::config::standard().with_limit::<{ 8 * MAX_MESSAGE_SIZE }>();

pub const MAX_FDS_PER_MESSAGE: usize = 5;

pub const MAX_MESSAGE_SIZE: usize = 4 * 1024;

/// Longest handshake line a client reads, newline included.
pub const MAX_HANDSHAKE_LINE_LENGTH: usize = 1024;

/// Largest message a client accepts from the server, far above anything
/// the server produces so it only catches a corrupt length prefix.
pub const MAX_SERVER_MESSAGE_SIZE: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Handshake {
    pub version_major: u32,
    pub version_minor: u32,
    pub format_version: u32,
    pub library_version: String,
    pub name: String,
    pub info: Option<String>,
}

impl Handshake {
    pub fn new(name: &str, info: Option<&str>) -> Self {
        Self {
            version_major: PROTOCOL_VERSION_MAJOR,
            version_minor: PROTOCOL_VERSION_MINOR,
            format_version: crate::format::FORMAT_VERSION,
            library_version: crate::VERSION.to_string(),
            name: name.to_string(),
            info: info.map(|i| i.to_string()),
        }
    }

    /// Parse a handshake acknowledgment from the peer.
    ///
    /// Returns `Ok(())` if the peer accepted the handshake (HELLO),
    /// or an appropriate error if the peer rejected it or sent an invalid response.
    pub fn parse_ack(line: &str) -> Result<(), HandshakeError> {
        if line.starts_with(HANDSHAKE_HELLO) {
            Ok(())
        } else if let Some(error_msg) = line.strip_prefix(HANDSHAKE_ERROR) {
            Err(HandshakeError::PeerRejected(error_msg.trim().to_string()))
        } else {
            Err(HandshakeError::InvalidHandshake)
        }
    }
}

impl FromStr for Handshake {
    type Err = HandshakeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        use HandshakeError as E;

        if s.contains('\n') || s.contains('\r') {
            return Err(E::InvalidHandshake);
        }

        let mut parts = s.trim().splitn(4, ' ');

        let (version_major, version_minor, format_version) = (|| {
            let mut token = parts.next()?.split('/');

            let marker = token.next()?;
            if marker != PROTOCOL_MARKER {
                return None;
            }

            let mut version = token.next()?.split('.');
            let major: u32 = version.next()?.parse().ok()?;
            let minor: u32 = version.next()?.parse().ok()?;

            if version.next().is_some() {
                return None;
            }

            let format: u32 = token.next()?.parse().ok()?;

            if token.next().is_some() {
                return None;
            }

            Some((major, minor, format))
        })()
        .ok_or(E::InvalidHandshake)?;
        if version_major != PROTOCOL_VERSION_MAJOR {
            return Err(E::UnsupportedVersion);
        }
        if version_minor != PROTOCOL_VERSION_MINOR {
            // For now we require match also on minor version
            return Err(E::IncompatibleVersion);
        }
        if format_version != crate::format::FORMAT_VERSION {
            return Err(E::IncompatibleFormatVersion {
                got: format_version,
                want: crate::format::FORMAT_VERSION,
            });
        }

        let library_version = parts.next().ok_or(E::InvalidHandshake)?.to_owned();
        let name = parts.next().ok_or(E::InvalidHandshake)?.to_owned();
        let info = parts.next().map(|info| info.to_owned());

        Ok(Handshake {
            version_major,
            version_minor,
            format_version,
            library_version,
            name,
            info,
        })
    }
}

impl Display for Handshake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{}.{}/{} {} {}{}",
            PROTOCOL_MARKER,
            self.version_major,
            self.version_minor,
            self.format_version,
            self.library_version,
            self.name,
            self.info
                .as_ref()
                .map(|info| format!(" {}", info))
                .unwrap_or_default()
        )
    }
}

#[derive(Error, Debug)]
pub enum HandshakeError {
    #[error("Invalid handshake")]
    InvalidHandshake,

    #[error("Line too long")]
    LineTooLong,

    #[error("Unsupported protocol version")]
    UnsupportedVersion,

    #[error("Incompatible protocol minor version")]
    IncompatibleVersion,

    #[error("peer record format version {got} does not match {want}")]
    IncompatibleFormatVersion { got: u32, want: u32 },

    #[error("Peer rejected handshake")]
    PeerRejected(String),
}

#[derive(Error, Debug)]
pub enum ProtocolError {
    #[error("Message too large")]
    MessageTooLarge,

    #[error("Message encoding error: {0}")]
    EncodingError(String),

    #[error("Message decoding error: {0}")]
    DecodingError(String),

    /// The server sent on the control channel while no request was
    /// outstanding; every server frame there is a response.
    #[error("Unsolicited message from server")]
    UnsolicitedMessage,
}

impl From<bincode::error::EncodeError> for ProtocolError {
    fn from(e: bincode::error::EncodeError) -> Self {
        ProtocolError::EncodingError(e.to_string())
    }
}

impl From<bincode::error::DecodeError> for ProtocolError {
    fn from(e: bincode::error::DecodeError) -> Self {
        ProtocolError::DecodingError(e.to_string())
    }
}

/// Random identity of one server instance, embedded into record-type
/// tokens so an emit to another instance is refused, and sent to each
/// client in its welcome package.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ServerId(NonZeroU32);

impl ServerId {
    pub(crate) fn random() -> Self {
        loop {
            if let Some(id) = NonZeroU32::new(rand::random()) {
                return Self(id);
            }
        }
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }

    /// The server id `id` is, as [`get`](Self::get) gives it; `None`
    /// for zero.
    pub(crate) fn from_raw(id: u32) -> Option<Self> {
        NonZeroU32::new(id).map(Self)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(bound(serialize = "F1: AsFd, F2: AsFd"))]
#[serde(bound(deserialize = "F1: AsFd + From<OwnedFd>, F2: AsFd + From<OwnedFd>"))]
pub struct WelcomePackage<F1: AsFd, F2: AsFd> {
    pub tripwire: TransferFd<F1>,
    pub shared_fd: TransferFd<F2>,
    pub shared_length: usize,
    pub node_size: usize,
    /// Byte offset from the start of shared memory to this connection's status slot.
    pub status_offset: usize,
    /// Byte offset from the start of shared memory to the server-wide status header.
    pub server_status_offset: usize,
    /// Unique connection identifier
    pub connection_id: u64,
    /// Identity of the server instance.
    pub server_id: ServerId,
    /// Adoption offer for the record-type registry channel.
    pub registry_channel: AdoptionOffer,
}

use crate::format::{NodeIdx, RecordId, Xid};

/// Primitive types supported in record format strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    Str,
    /// C-enum-like field: stored as u8, displayed as a variant name.
    Enum(Vec<String>),
    /// IP address: stored as 16 bytes (IPv6, with IPv4 mapped as ::ffff:x.x.x.x).
    IpAddr,
    /// Varnishlog-compatible text: sole field, layout is
    /// `[truncation bitmap][u8 prefix_len][u8 delimiter_len][text bytes]`.
    /// Supports prefix matching and whitespace-separated subfield
    /// indexing.
    Text,
    /// Wall-clock instant: epoch microseconds stored as `i64`.
    Timestamp,
}

impl FieldType {
    /// Size in bytes of this field's slot in the fixed-field area.
    /// `Str` returns 2 (a `u16` offset to variable-length data).
    /// `Text` returns 0 (it IS the entire record data).
    pub fn size(&self) -> usize {
        match self {
            FieldType::U8 | FieldType::I8 | FieldType::Enum(_) => 1,
            FieldType::U16 | FieldType::I16 | FieldType::Str => 2,
            FieldType::U32 | FieldType::I32 | FieldType::F32 => 4,
            FieldType::U64 | FieldType::I64 | FieldType::F64 | FieldType::Timestamp => 8,
            FieldType::IpAddr => 16,
            FieldType::Text => 0,
        }
    }

    /// Natural alignment of this field type.
    pub fn alignment(&self) -> usize {
        match self {
            FieldType::Enum(_) | FieldType::IpAddr | FieldType::Text => 1,
            other => other.size(),
        }
    }

    /// Parse a type specifier string (e.g., "u32", "f64", "s", "ip", "t").
    pub fn from_specifier(s: &str) -> Option<FieldType> {
        match s {
            "u8" => Some(FieldType::U8),
            "u16" => Some(FieldType::U16),
            "u32" => Some(FieldType::U32),
            "u64" => Some(FieldType::U64),
            "i8" => Some(FieldType::I8),
            "i16" => Some(FieldType::I16),
            "i32" => Some(FieldType::I32),
            "i64" => Some(FieldType::I64),
            "f32" => Some(FieldType::F32),
            "f64" => Some(FieldType::F64),
            "s" => Some(FieldType::Str),
            "ip" => Some(FieldType::IpAddr),
            "t" => Some(FieldType::Text),
            "ts" => Some(FieldType::Timestamp),
            _ => None,
        }
    }

    /// The type's format-string specifier, the inverse of
    /// [`FieldType::from_specifier`]; `enum` for an enum field, whose
    /// specifier carries its variants.
    pub fn specifier(&self) -> &'static str {
        match self {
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
            FieldType::Str => "s",
            FieldType::IpAddr => "ip",
            FieldType::Text => "t",
            FieldType::Timestamp => "ts",
            FieldType::Enum(_) => "enum",
        }
    }
}

/// Location of a single per-field bit in one of the record payload's
/// bitmaps - presence for optional fields, truncation for
/// variable-length ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadBit {
    pub byte_offset: u16,
    pub mask: u8,
}

/// Describes a single field in a record's binary layout.
///
/// Carries no `#[serde(default)]`. A descriptor travels only over bincode,
/// which has no way to signal an absent field - a short buffer is just
/// `UnexpectedEnd` - so the attribute cannot make a new field tolerable to an
/// older peer, and claiming otherwise misleads. Adding a field here is a
/// format change, gated by `FORMAT_VERSION` at the handshake. Contrast
/// `Specifier::Unknown`, where `#[serde(other)]` does work: bincode can
/// express an unrecognised *value* even though it cannot express a missing
/// one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldDescriptor {
    pub offset: u16,
    pub field_type: FieldType,
    /// Field name, always present.
    pub name: String,
    pub doc: Option<String>,
    /// Presence bit for optional fields; `None` means mandatory.
    pub presence: Option<PayloadBit>,
    /// Truncation bit for variable-length fields; `None` for a field
    /// whose value cannot lose data.
    pub truncation: Option<PayloadBit>,
    /// Default render specifier, applied wherever the display defers to
    /// the field: the default display, a bare `{field}` reference, and
    /// `DefaultFields`. `None` renders with the type default.
    pub default_spec: Option<Specifier>,
    /// Cosmetic per-variant display text for `Enum` fields, aligned to the
    /// variant list. Empty means none declared; `Some(t)` overrides the
    /// rendered text for that variant while the identifier in
    /// `FieldType::Enum` stays the contract. Not part of the hashed
    /// contract, mirroring `doc`/`default_spec`.
    pub variant_texts: Vec<Option<String>>,
    /// Per-variant documentation for `Enum` fields, aligned to the variant
    /// list like `variant_texts`. A parallel vector rather than a struct per
    /// variant, so the variant list in `FieldType::Enum` stays the single
    /// source of ordering and a variant carrying neither text nor doc costs
    /// nothing. Not part of the hashed contract.
    pub variant_docs: Vec<Option<String>>,
    /// Marks this `Str` or `Enum` field as the record's prefix: the field a
    /// query `:prefix` matches against, rendered with a trailing `:` by the
    /// default display. At most one field per record may set it. Not part
    /// of the hashed contract, mirroring `doc`/`default_spec`, but a
    /// disagreement between two registrations of one name is a
    /// `SpecMismatch`.
    pub prefix: bool,
}

impl FieldDescriptor {
    pub fn is_optional(&self) -> bool {
        self.presence.is_some()
    }

    /// Whether this field carries a truncation bit, which every
    /// variable-length field does and no other field can.
    pub fn can_truncate(&self) -> bool {
        self.truncation.is_some()
    }
}

/// Display format specifier for a field reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Specifier {
    /// Use the type's default formatting.
    Default,
    /// Hex (lowercase): integers as `{:x}`, byte payloads as hex bytes.
    Hex,
    /// Hex (uppercase): integers as `{:X}`, byte payloads as hex bytes.
    HexUpper,
    /// Octal: integers as `{:o}`.
    Octal,
    /// Binary: integers as `{:b}`.
    Binary,
    /// ASCII only, with every other byte escaped (byte payloads only).
    /// Newline, tab and carriage return get their conventional `\n`/`\t`/`\r`
    /// spelling, anything else becomes `\xNN`, and a backslash is doubled.
    Ascii,
    /// UTF-8 text (byte payloads only, same as their Default): bytes below
    /// 0x20, DEL, a backslash and any invalid byte are escaped as for
    /// `Ascii`, and all valid text passes through.
    Utf8,
    /// Explicit decimal formatting (same as Default for integers; shows
    /// raw numeric value for Enum fields).
    Decimal,
    /// Render an enum variant by its identifier, even when a display text
    /// override is declared (Enum fields only; `Default` shows the text).
    Identifier,
    /// Fixed decimal precision for floats: `{:.Nf}`.
    Precision(u8),
    /// Forward-compatibility: unknown specifier falls back to Default.
    #[serde(other)]
    Unknown,
}

/// The presence test that decides whether a conditional display group
/// renders. Fields are named by index into the record's fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroupCond {
    /// Renders when every listed optional field is present. An inferred
    /// group (`{? ... }`) collects the list from the field references at
    /// its own level; `{?name: ... }` names a single field.
    All(Vec<usize>),
    /// Renders when the named optional field is absent (`{!name: ... }`).
    Absent(usize),
}

/// A segment of a compiled display format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DisplaySegment {
    /// Literal text, written as-is.
    Literal(String),
    /// A field reference: field index + format specifier.
    Field(usize, Specifier),
    /// Dump the raw record data as hex bytes (for opaque records).
    RawHex,
    /// All fields with default formatting, space-joined, absent fields
    /// omitted together with their separator.
    DefaultFields,
    /// A conditional group: the nested segments render only while the
    /// condition holds, so literal text inside drops out along with the
    /// absent optional it belongs to.
    Group(GroupCond, Vec<DisplaySegment>),
}

/// The serialized definition of a record type. This is what gets written
/// to the registry channel and sent over the wire. Includes pre-computed
/// field descriptors so clients don't need to replicate the packing
/// algorithm.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordSchema {
    pub id: RecordId,
    pub name: String,
    pub doc: Option<String>,
    pub format: Option<String>,
    pub fields: Vec<FieldDescriptor>,
    pub display: Option<String>,
    pub display_segments: Vec<DisplaySegment>,
    pub once: bool,
    /// Omitted from the default schema enumeration.
    pub unlisted: bool,
    /// Library plumbing: resolves by id, but is left out of every
    /// enumeration of record types, so queries, globs, schema listings
    /// and exports never see it.
    pub internal: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefKind {
    Chain,
    Tree,
}

/// A reference the server has prepared for client adoption.
///
/// Used as a transport primitive in many contexts: query-match
/// delivery, channel-reader subscriptions, claim responses, the
/// registry channel in [`WelcomePackage`], the channel publications.
/// Per-match query metadata (e.g. which transaction inside a tree
/// triggered the predicate) lives in [`QueryMatch`], which wraps an
/// `AdoptionOffer`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdoptionOffer {
    pub xid: Xid,
    pub idx: NodeIdx,
    pub kind: RefKind,
}

/// One channel of a [`Response::Subscribed`] or
/// [`Response::Acquired`]: its publication number, its category and
/// label as registered, and an offer for its current head.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscribedChannel {
    pub publication: u64,
    pub category: String,
    pub label: Option<String>,
    pub offer: AdoptionOffer,
}

/// One match inside a [`QueryMatchBatch`]. Every match is represented
/// by a `Chain`-kind [`AdoptionOffer`] (`matched`) pointing at the
/// transaction whose records satisfied the predicate. Queries opened
/// with `with_context` additionally carry a `Tree`-kind
/// [`AdoptionOffer`] in `context`, which provides the surrounding
/// tree's root for rendering / navigation.
///
/// Both fields, when present, are real refcounted offers - the client
/// adopts each one independently and releases on batch ack.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryMatch {
    /// Chain-kind ref to the matching transaction.
    pub matched: AdoptionOffer,
    /// Tree-kind ref to the surrounding tree's root. `Some` only for
    /// queries opened with `with_context`.
    pub context: Option<AdoptionOffer>,
}

// ---------------------------------------------------------------------------
// Client -> Server framing
// ---------------------------------------------------------------------------

/// Top-level frame sent by the client. Requests expect a response;
/// messages are fire-and-forget.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientFrame {
    Request(Request),
    Message(Message),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    /// Ping request with optional payload
    Ping { payload: Option<Vec<u8>> },
    /// Take the channels in `category` whose name one of `globs`
    /// matches.
    Subscribe {
        category: String,
        globs: Vec<String>,
    },
    /// Take the channel published as `publication` in `category`.
    Acquire { category: String, publication: u64 },
    /// Open the channel publications.
    OpenChannelPublications,
    /// Open a query - `options` bundles per-query tunables, including
    /// whether each match should be delivered with its surrounding
    /// transaction tree as context.
    OpenQuery {
        expr: QueryExpr,
        options: QueryOptions,
    },
    /// Parse + compile a query and return the pretty-printed compiled form.
    /// Compile `expr` as `OpenQuery` would and return its pretty-printed
    /// form, without opening it.
    DescribeQuery {
        expr: QueryExpr,
        options: QueryOptions,
    },
    /// Claim a persistent ref on a node.
    Claim {
        idx: NodeIdx,
        xid: Xid,
        kind: RefKind,
    },
    /// Ask the server for the list of currently registered channel names.
    ListChannels,
}

/// Whether a query starts from the server's retained past, and
/// whether it continues onto the live stream afterwards. Binding like
/// `with_context`, never rejected: a server retaining nothing serves
/// the past modes honestly with an empty replay and an immediate
/// end-of-past marker. A channel subscription takes one too, in
/// [`ChannelOptions`](crate::client::ChannelOptions).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayMode {
    /// Deliver only transactions that finalize after the query opens.
    #[default]
    Live,
    /// Replay the retained past first, then continue onto the live
    /// stream. Replayed matches are lossless (delivered at ack pace);
    /// live matches arriving during the replay are subject to the
    /// buffer's dropped-count accounting as usual.
    PastThenLive,
    /// Replay the retained past, then end the query. The server sends
    /// the end-of-past marker and closes the query socket once every
    /// batch has been acked.
    PastOnly,
}

/// Per-query tunables; each field is a hint the server may clamp.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryOptions {
    /// Client hint for the per-query buffer capacity, clamped by the server's max.
    pub buffer_capacity: Option<u32>,
    /// When true, each match is delivered together with the
    /// surrounding transaction tree's root as context. Delivery is
    /// deferred until every transaction in the tree has finalized.
    /// When false, each finalized transaction is matched and reported
    /// independently as it lands.
    pub with_context: bool,
    /// Whether to replay the server's retained past before (or instead
    /// of) the live stream. Binding: the server respects this 1:1.
    pub replay: ReplayMode,
    /// Compile every record type a glob selects as if it were named
    /// exactly: a type the match does not fit is a compile error rather
    /// than a skip.
    pub strict_globs: bool,
    /// Compare strings and match regexes case-insensitively: `eq` and
    /// `ne` fold ASCII case, `~` and `!~` fold Unicode case.
    pub caseless: bool,
}

/// Resolved per-query settings: the server's commitment after
/// applying policy to a [`QueryOptions`] hint. Echoed back in
/// [`Response::QueryOpened`] so the client can observe how its
/// hints were honored, and reused server-internally as the
/// configuration handed to the active-query registry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuerySettings {
    /// Whether matches are delivered together with the surrounding
    /// transaction tree's root as context. Binding: the server
    /// respects this 1:1.
    pub with_context: bool,
    /// Per-query buffer capacity, in matches. Already clamped against
    /// the server's configured maximum.
    pub buffer_capacity: u32,
    /// The replay mode this query runs under. Binding: the server
    /// respects this 1:1.
    pub replay: ReplayMode,
    /// The server's nominally configured retention window. `None` when
    /// retention is disabled or the window is unknowable (externally
    /// driven retention clock). Informational: the per-replay truth is
    /// the end-of-past marker's `oldest_ms`.
    pub history_window: Option<std::time::Duration>,
}

/// One-way messages that do not expect a response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Message {
    /// Release a reference the server is holding on our behalf
    Release { idx: NodeIdx, kind: RefKind },
    /// Transfer a reference from one node to another reachable via next pointers.
    /// If `release` is true, the `from` ref is released (normal checkpoint).
    /// If false, the `from` ref is kept (acquire via shared ref).
    Transfer {
        from: NodeIdx,
        to: NodeIdx,
        kind: RefKind,
        release: bool,
    },
}

// ---------------------------------------------------------------------------
// Server -> Client framing
// ---------------------------------------------------------------------------

/// Wire-level label: a byte-range in one of the report's sources and a
/// message. `source_id` indexes into `QueryDiagnostics.sources`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireLabelInfo {
    pub span_start: usize,
    pub span_end: usize,
    pub source_id: u16,
    pub message: String,
}

/// Wire-level source entry: raw text plus the human-readable display name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireSourceEntry {
    pub source_name: String,
    pub text: String,
}

/// Wire-level diagnostic. Decoupled from the local `Diagnostic` rendering type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireDiagnostic {
    pub message: String,
    pub primaries: Vec<WireLabelInfo>,
    pub secondary: Vec<WireLabelInfo>,
    pub help: Option<String>,
}

/// Top-level frame sent by the server.
#[derive(Debug, Serialize, Deserialize)]
pub enum ServerFrame {
    Response(Response),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    /// Pong response to a ping
    Pong { payload: Option<Vec<u8>> },
    /// The channels the pattern matches, and the highest publication
    /// number assigned, taken together.
    Subscribed {
        channels: Vec<SubscribedChannel>,
        published_through: u64,
    },
    /// Subscription failed
    SubscribeError { message: String },
    /// The channel, with an offer for its current head, or `None` if it
    /// is no longer registered. Response to `Request::Acquire`.
    Acquired { channel: Option<SubscribedChannel> },
    /// An offer for the head of the channel publications. Response to
    /// `Request::OpenChannelPublications`.
    ChannelPublications { offer: AdoptionOffer },
    /// Query opened. `query_fd` is the dedicated query socket;
    /// `settings` is the server's resolved [`QuerySettings`]; `skipped`
    /// counts the record types a glob in the query matched but the
    /// match does not fit, zero for a query without globs. The types
    /// themselves are listed by `Request::DescribeQuery`.
    QueryOpened {
        query_fd: TransferFd<OwnedFd>,
        settings: QuerySettings,
        skipped: u32,
    },
    /// Generic, non-diagnostic query error (registry full, I/O, etc.).
    QueryError { message: String },
    /// Query failed during parse or compile. Structured diagnostics plus the
    /// original sources (one per named fragment) so the client can reference
    /// the offending spans with correct per-source labels.
    QueryDiagnostics {
        sources: Vec<WireSourceEntry>,
        diagnostics: Vec<WireDiagnostic>,
    },
    /// Parse + compile succeeded; `pretty` is the compiled form rendered via
    /// `CompiledQuery::display(&store)`. Response to `Request::DescribeQuery`.
    QueryDescription { pretty: String },
    /// Claim succeeded: the server has incremented the requested refcount.
    Claimed,
    /// Claim failed; `reason` identifies the cause.
    ClaimError { reason: ClaimErrorReason },
    /// The category and label of each registered channel, as
    /// `ChannelRegistry::list_channels` lists them. Response to
    /// `Request::ListChannels`.
    ChannelList {
        channels: Vec<(String, Option<String>)>,
    },
    /// Generic error response
    Error { message: String },
}

/// Reasons a `Request::Claim` can fail. Mirrors `node::local::NodeLookupError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClaimErrorReason {
    /// The requested idx is out of range for the server's node store.
    InvalidIndex,
    /// The slot at `idx` currently holds a different xid - the batch ref
    /// this claim relied on has already been released and the slot recycled.
    XidMismatch,
    /// The refcount slot was too contended to acquire within the retry
    /// budget; the client may retry.
    Contention,
}

// ---------------------------------------------------------------------------
// Query socket protocol (dedicated per-query socket, not the control connection)
// ---------------------------------------------------------------------------

/// A frame sent from server to client on the query socket. The
/// envelope leaves room for stream events beyond match batches.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum QueryStreamFrame {
    /// A batch of matched transactions.
    Batch(QueryMatchBatch),
    /// The past-replay phase is complete; only sent to queries opened
    /// with a past [`ReplayMode`], after the last replayed batch.
    /// `oldest_ms` is the wall-clock timestamp (millis since epoch) of
    /// the oldest transaction actually replayed - the honest answer
    /// after any pressure-driven window shrinkage - or `None` when the
    /// replay set was empty. For `PastOnly` queries this is the final
    /// frame before the server closes the socket.
    EndOfPast { oldest_ms: Option<u64> },
}

/// A batch of matched transactions sent from server to client on the query socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryMatchBatch {
    pub matches: Vec<QueryMatch>,
    pub dropped: u64,
}

/// A frame sent from client to server on the query socket.
///
/// The first frame must be [`Hello`](Self::Hello) and every later one
/// [`Ack`](Self::Ack); the server closes the connection as a protocol
/// violation otherwise.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum QueryClientFrame {
    /// The client's first frame, written as soon as it holds the query
    /// socket's fd from [`Response::QueryOpened`], before the query is
    /// handed to the caller.
    ///
    /// The server keeps a reference to the client end of the socketpair
    /// until this arrives. The fd travels to the client as `SCM_RIGHTS`
    /// ancillary data on the control connection, and on some kernels
    /// closing the sender's last reference while the fd is still in
    /// flight can tear the socket down and discard whatever the server
    /// has already queued on it. The hello proves the fd has landed, so
    /// from then on the server may drop its references freely.
    Hello,
    /// Acknowledgment of a released batch. Acks carry no payload and the
    /// server counts them rather than matching them to batches: each one
    /// releases the oldest in-flight batch.
    Ack,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::FORMAT_VERSION;

    #[test]
    fn handshake_new_without_info() {
        let hs = Handshake::new("name", None);

        assert_eq!(hs.version_major, PROTOCOL_VERSION_MAJOR);
        assert_eq!(hs.version_minor, PROTOCOL_VERSION_MINOR);
        assert_eq!(hs.library_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(hs.name, "name");
        assert_eq!(hs.info, None);
    }

    #[test]
    fn handshake_new_with_info() {
        let hs = Handshake::new("nameæøå", Some("info utf-8 æøå"));

        assert_eq!(hs.version_major, PROTOCOL_VERSION_MAJOR);
        assert_eq!(hs.version_minor, PROTOCOL_VERSION_MINOR);
        assert_eq!(hs.library_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(hs.name, "nameæøå");
        assert_eq!(hs.info, Some("info utf-8 æøå".to_string()));
    }

    #[test]
    fn handshake_parse_valid_without_info() {
        let input = format!(
            "{}/{}.{}/{} 1.2.3 client-name",
            PROTOCOL_MARKER, PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR, FORMAT_VERSION
        );
        let hs = input.parse::<Handshake>().unwrap();

        assert_eq!(hs.version_major, PROTOCOL_VERSION_MAJOR);
        assert_eq!(hs.version_minor, PROTOCOL_VERSION_MINOR);
        assert_eq!(hs.library_version, "1.2.3");
        assert_eq!(hs.name, "client-name");
        assert_eq!(hs.info, None);
    }

    #[test]
    fn handshake_parse_valid_with_info() {
        let input = format!(
            "{}/{}.{}/{} 1.2.3 client-name extra info here",
            PROTOCOL_MARKER, PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR, FORMAT_VERSION
        );
        let hs = input.parse::<Handshake>().unwrap();

        assert_eq!(hs.version_major, PROTOCOL_VERSION_MAJOR);
        assert_eq!(hs.version_minor, PROTOCOL_VERSION_MINOR);
        assert_eq!(hs.library_version, "1.2.3");
        assert_eq!(hs.name, "client-name");
        assert_eq!(hs.info, Some("extra info here".to_string()));
    }

    #[test]
    fn unknown_specifier_decodes_to_unknown() {
        // `Specifier::Unknown`'s `#[serde(other)]` is load-bearing, not
        // decoration: a peer may name a specifier this build does not know,
        // and `RemoteStore` treats a schema decode failure as unrecoverable
        // (it `expect`s). Degrading to `Unknown` - which renders as the type
        // default - is what keeps that from being a panic.
        let bogus = vec![99u8];
        let (spec, _): (Specifier, usize) =
            bincode::serde::decode_from_slice(&bogus, BINCODE_CONFIG).unwrap();
        assert!(matches!(spec, Specifier::Unknown), "got {spec:?}");
    }

    #[test]
    fn truncated_field_descriptor_errors_rather_than_defaulting() {
        // The evidence behind `FieldDescriptor` carrying no
        // `#[serde(default)]`: over bincode a buffer that stops short is
        // indistinguishable from a corrupt one, so the attribute could not let
        // an older peer accept a descriptor grown a field. Adding one is a
        // `FORMAT_VERSION` change, which the handshake now enforces.
        let partial =
            bincode::serde::encode_to_vec(&(0u16, FieldType::U32, "a".to_string()), BINCODE_CONFIG)
                .unwrap();
        let decoded: Result<(FieldDescriptor, usize), _> =
            bincode::serde::decode_from_slice(&partial, BINCODE_CONFIG);
        assert!(
            decoded.is_err(),
            "a short descriptor must not silently default its tail"
        );
    }

    #[test]
    fn handshake_parse_with_newline() {
        let input = "RUSTY-VESSEL/1.0 1.2.3 client-name\n";
        assert!(matches!(
            input.parse::<Handshake>(),
            Err(HandshakeError::InvalidHandshake)
        ));
    }

    #[test]
    fn handshake_parse_wrong_marker() {
        let input = "WRONG/1.0 1.2.3 client-name";
        assert!(matches!(
            input.parse::<Handshake>(),
            Err(HandshakeError::InvalidHandshake)
        ));
    }

    #[test]
    fn handshake_parse_invalid_version_format() {
        let input = "RUSTY-VESSEL/1 1.2.3 client-name";
        assert!(matches!(
            input.parse::<Handshake>(),
            Err(HandshakeError::InvalidHandshake)
        ));
    }

    #[test]
    fn handshake_parse_unsupported_major_version() {
        // A different major version (one past current) is unsupported.
        let input = format!(
            "{}/{}.0/{} 1.2.3 client-name",
            PROTOCOL_MARKER,
            PROTOCOL_VERSION_MAJOR + 1,
            FORMAT_VERSION
        );
        assert!(matches!(
            input.parse::<Handshake>(),
            Err(HandshakeError::UnsupportedVersion)
        ));
    }

    #[test]
    fn handshake_parse_incompatible_minor_version() {
        // Same major, a different minor (one past current) is incompatible.
        let input = format!(
            "{}/{}.{}/{} 1.2.3 client-name",
            PROTOCOL_MARKER,
            PROTOCOL_VERSION_MAJOR,
            PROTOCOL_VERSION_MINOR + 1,
            FORMAT_VERSION
        );
        assert!(matches!(
            input.parse::<Handshake>(),
            Err(HandshakeError::IncompatibleVersion)
        ));
    }

    #[test]
    fn handshake_parse_incompatible_format_version() {
        // A peer whose record layout differs is rejected at the greeting,
        // before any shared memory is mapped or schema decoded. Reported
        // distinctly from a protocol mismatch: the remedy is regenerating
        // schemas, not upgrading the peer.
        let input = format!(
            "{}/{}.{}/{} 1.2.3 client-name",
            PROTOCOL_MARKER,
            PROTOCOL_VERSION_MAJOR,
            PROTOCOL_VERSION_MINOR,
            FORMAT_VERSION + 1
        );
        let err = input.parse::<Handshake>().unwrap_err();
        assert!(
            matches!(
                err,
                HandshakeError::IncompatibleFormatVersion { got, want }
                    if got == FORMAT_VERSION + 1 && want == FORMAT_VERSION
            ),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn handshake_parse_missing_format_version() {
        // The old two-component form no longer parses, which is what the major
        // version bump announces.
        let input = format!(
            "{}/{}.{} 1.2.3 client-name",
            PROTOCOL_MARKER, PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR
        );
        assert!(matches!(
            input.parse::<Handshake>(),
            Err(HandshakeError::InvalidHandshake)
        ));
    }

    #[test]
    fn handshake_parse_trailing_version_component() {
        let input = format!(
            "{}/{}.{}/{}/9 1.2.3 client-name",
            PROTOCOL_MARKER, PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR, FORMAT_VERSION
        );
        assert!(matches!(
            input.parse::<Handshake>(),
            Err(HandshakeError::InvalidHandshake)
        ));
    }

    #[test]
    fn handshake_new_carries_the_library_format_version() {
        let hs = Handshake::new("client-name", None);
        assert_eq!(hs.format_version, FORMAT_VERSION);
        assert!(
            hs.to_string()
                .starts_with(&format!("{PROTOCOL_MARKER}/{PROTOCOL_VERSION_MAJOR}.{PROTOCOL_VERSION_MINOR}/{FORMAT_VERSION} ")),
            "greeting omits the format version: {hs}"
        );
    }

    #[test]
    fn handshake_parse_missing_library_version() {
        let input = format!(
            "{}/{}.{}",
            PROTOCOL_MARKER, PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR
        );
        assert!(matches!(
            input.parse::<Handshake>(),
            Err(HandshakeError::InvalidHandshake)
        ));
    }

    #[test]
    fn handshake_parse_missing_name() {
        let input = format!(
            "{}/{}.{} 1.2.3",
            PROTOCOL_MARKER, PROTOCOL_VERSION_MAJOR, PROTOCOL_VERSION_MINOR
        );
        assert!(matches!(
            input.parse::<Handshake>(),
            Err(HandshakeError::InvalidHandshake)
        ));
    }

    #[test]
    fn handshake_to_string_without_info() {
        let hs = Handshake {
            version_major: 1,
            version_minor: 0,
            format_version: 7,
            library_version: "1.2.3".to_string(),
            name: "client-name".to_string(),
            info: None,
        };

        assert_eq!(hs.to_string(), "RUSTY-VESSEL/1.0/7 1.2.3 client-name");
    }

    #[test]
    fn handshake_to_string_with_info() {
        let hs = Handshake {
            version_major: 1,
            version_minor: 0,
            format_version: 7,
            library_version: "1.2.3".to_string(),
            name: "client-name".to_string(),
            info: Some("extra info".to_string()),
        };

        assert_eq!(
            hs.to_string(),
            "RUSTY-VESSEL/1.0/7 1.2.3 client-name extra info"
        );
    }

    #[test]
    fn handshake_roundtrip_without_info() {
        // Round-trips only hold for a currently-valid version, so build via
        // `new` rather than a pinned literal.
        let hs1 = Handshake::new("client-name", None);

        let s = hs1.to_string();
        let hs2 = s.parse::<Handshake>().unwrap();

        assert_eq!(hs1.version_major, hs2.version_major);
        assert_eq!(hs1.version_minor, hs2.version_minor);
        assert_eq!(hs1.library_version, hs2.library_version);
        assert_eq!(hs1.name, hs2.name);
        assert_eq!(hs1.info, hs2.info);
    }

    #[test]
    fn handshake_roundtrip_with_info() {
        let hs1 = Handshake::new("client-name", Some("extra info here"));

        let s = hs1.to_string();
        let hs2 = s.parse::<Handshake>().unwrap();

        assert_eq!(hs1.version_major, hs2.version_major);
        assert_eq!(hs1.version_minor, hs2.version_minor);
        assert_eq!(hs1.library_version, hs2.library_version);
        assert_eq!(hs1.name, hs2.name);
        assert_eq!(hs1.info, hs2.info);
    }

    #[test]
    fn adoption_offer_roundtrip() {
        let offer = AdoptionOffer {
            xid: Xid::new(7).unwrap(),
            idx: NodeIdx::new(42).unwrap(),
            kind: RefKind::Chain,
        };
        let bytes = bincode::serde::encode_to_vec(&offer, BINCODE_CONFIG).unwrap();
        let (back, _): (AdoptionOffer, _) =
            bincode::serde::decode_from_slice(&bytes, BINCODE_CONFIG).unwrap();
        assert_eq!(back.xid, offer.xid);
        assert_eq!(back.idx, offer.idx);
        assert_eq!(back.kind, offer.kind);
    }

    #[test]
    fn query_match_roundtrip_no_context() {
        let m = QueryMatch {
            matched: AdoptionOffer {
                xid: Xid::new(7).unwrap(),
                idx: NodeIdx::new(42).unwrap(),
                kind: RefKind::Chain,
            },
            context: None,
        };
        let bytes = bincode::serde::encode_to_vec(&m, BINCODE_CONFIG).unwrap();
        let (back, _): (QueryMatch, _) =
            bincode::serde::decode_from_slice(&bytes, BINCODE_CONFIG).unwrap();
        assert_eq!(back.matched.xid, m.matched.xid);
        assert_eq!(back.matched.idx, m.matched.idx);
        assert_eq!(back.matched.kind, RefKind::Chain);
        assert!(back.context.is_none());
    }

    #[test]
    fn query_match_roundtrip_with_context() {
        let m = QueryMatch {
            matched: AdoptionOffer {
                xid: Xid::new(101).unwrap(),
                idx: NodeIdx::new(7).unwrap(),
                kind: RefKind::Chain,
            },
            context: Some(AdoptionOffer {
                xid: Xid::new(100).unwrap(),
                idx: NodeIdx::new(1).unwrap(),
                kind: RefKind::Tree,
            }),
        };
        let bytes = bincode::serde::encode_to_vec(&m, BINCODE_CONFIG).unwrap();
        let (back, _): (QueryMatch, _) =
            bincode::serde::decode_from_slice(&bytes, BINCODE_CONFIG).unwrap();
        assert_eq!(back.matched.xid, Xid::new(101).unwrap());
        assert_eq!(back.matched.idx, NodeIdx::new(7).unwrap());
        assert_eq!(back.matched.kind, RefKind::Chain);
        let ctx = back.context.expect("context should be Some");
        assert_eq!(ctx.xid, Xid::new(100).unwrap());
        assert_eq!(ctx.idx, NodeIdx::new(1).unwrap());
        assert_eq!(ctx.kind, RefKind::Tree);
    }

    #[test]
    fn declared_length_beyond_the_limit_is_an_error() {
        // The start of a `Subscribe` whose category declares 2^62 bytes.
        // Allocating that would abort the process.
        let bytes = [0, 1, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0x40];
        let decoded = [
            bincode::serde::decode_from_slice::<ClientFrame, _>(&bytes, CLIENT_MESSAGE_CONFIG),
            bincode::serde::decode_from_slice::<ClientFrame, _>(&bytes, BINCODE_CONFIG),
        ];
        for result in decoded {
            let err = result.unwrap_err();
            assert!(
                matches!(err, bincode::error::DecodeError::LimitExceeded),
                "{err:?}"
            );
        }
    }

    #[test]
    fn largest_client_message_fits_the_decode_limit() {
        let globs = vec![String::new(); MAX_MESSAGE_SIZE - 16];
        let frame = ClientFrame::Request(Request::Subscribe {
            category: String::new(),
            globs,
        });
        let bytes = bincode::serde::encode_to_vec(&frame, BINCODE_CONFIG).unwrap();
        assert!(bytes.len() > MAX_MESSAGE_SIZE - 16);
        bincode::serde::decode_from_slice::<ClientFrame, _>(&bytes, CLIENT_MESSAGE_CONFIG).unwrap();
    }
}
