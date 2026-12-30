// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Offline binary importer.
//!
//! Opens a self-sufficient file produced by [`crate::client::export`],
//! lets queries compile against the schemas the file carries, and drives
//! matches plus channel records through a
//! [`Session`](crate::client::Session), as a live session does.
//!
//! ## Shape
//!
//! ```ignore
//! let mut session = Session::import(path)?;
//! session.add_query("*", QueryOptions::default())?;
//! while !session.is_exhausted() {
//!     if let Some(event) = session.poll(None)? {
//!         match event {
//!             Event::QueryReady { id, m, .. }   => { /* render m */ }
//!             Event::ChannelReady { id, record, .. } => { /* render record */ }
//!             Event::QueryError { .. } => { /* not produced by import */ }
//!         }
//!     }
//! }
//! ```

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicPtr, AtomicU16, Ordering};
use std::time::{Duration, SystemTime};

use crate::channel::{ChannelCategory, ChannelName, ChannelPattern, list_categories};
use crate::client::channel::{ChannelId, ChannelRecord};
use crate::client::connection::ServerInfo;
use crate::client::connector::ConnectorState;
use crate::client::error::{ClientError, DisconnectInfo, Result};
use crate::client::query::{Match, QueryId};
use crate::client::session::{
    Backend, CaptureNote, CaptureSource, ChannelOptions, Event, Source, SourceKind,
    SubscribedChannels, names_source, query_source, queue_reconnected, subscription_source,
};
use crate::export_format::{
    ENDIANNESS_SENTINEL, FLAG_ENDS_CHAIN, FLAG_STARTS_CHAIN, FRAME_HEADER_LEN, MAGIC,
    MAJOR_VERSION, REGISTRY_SLOT_SIZE, SOURCE_CONTEXT_QUERY, SOURCE_QUERY, SOURCE_SUBSCRIPTION,
    SOURCE_VIEW, TAG_CAPTURE_ENDED, TAG_CAPTURE_SOURCE, TAG_CHANNEL, TAG_CHANNEL_RECORD,
    TAG_CONNECTED, TAG_DISCONNECTED, TAG_DROPPED, TAG_END, TAG_REGISTRY_TABLE, TAG_SCHEMA_BODY,
    TAG_TXN_TREE, TAG_WAITING, WAITING_CLOSED, WAITING_NO_SOCKET, WAITING_NOT_LISTENING,
    WAITING_QUEUE_FULL, WAITING_QUEUED, capture_text,
};
use crate::format::{DisconnectReason, NodeIdx, RecordId, Xid};
use crate::node::record::{RecordMeta, make_phantom};
use crate::node::{Chain, MetaResolver, NodeView, RawRecordIter, StoreView, Tree};
use crate::protocol::{QueryOptions, RecordSchema, ServerId};
use crate::query::{CompileError, CompileOptions, CompiledQuery, QueryExpr, TxnCtx};
use crate::registry::SchemaRegistry;

/// In-memory SchemaTable slot count. `RecordId` is `NonZeroU16`, so any
/// valid id fits in `[1, u16::MAX]`. The reader allocates one
/// `AtomicPtr<RecordMeta>` per id; lookups are O(1) array index.
const SCHEMA_SLOT_COUNT: usize = u16::MAX as usize + 1;

// ---------------------------------------------------------------------------
// Public error type
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum ImportError {
    Io(io::Error),
    BadMagic,
    /// The file ends within its header: empty, cut short, or no export.
    HeaderTruncated,
    UnsupportedMajor {
        found: u16,
        expected: u16,
    },
    EndianMismatch {
        found: u32,
        expected: u32,
    },
    Truncated,
    BincodeSchema(String),
    Compile(CompileError),
    InvalidFrame(&'static str),
    /// A part's server is named `name`, where the session expects
    /// `expected`.
    WrongServer {
        name: String,
        expected: String,
    },
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io: {e}"),
            Self::BadMagic => write!(f, "not a Rusty Vessel export"),
            Self::HeaderTruncated => write!(f, "file ends within its header"),
            Self::UnsupportedMajor { found, expected } => {
                write!(f, "unsupported major version {found} (expected {expected})")
            }
            Self::EndianMismatch { found, expected } => write!(
                f,
                "endianness sentinel mismatch (found 0x{found:08x}, expected 0x{expected:08x})"
            ),
            Self::Truncated => write!(f, "file truncated mid-frame"),
            Self::BincodeSchema(e) => write!(f, "schema decode: {e}"),
            Self::Compile(e) => write!(f, "query compile: {e}"),
            Self::InvalidFrame(reason) => write!(f, "invalid frame: {reason}"),
            Self::WrongServer { name, expected } => {
                write!(f, "wrong server: {name:?}, expected {expected:?}")
            }
        }
    }
}

impl std::error::Error for ImportError {}

impl From<io::Error> for ImportError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<CompileError> for ImportError {
    fn from(e: CompileError) -> Self {
        Self::Compile(e)
    }
}

/// Map to the [`ClientError`] a [`Session`](crate::client::Session)
/// reports an import's errors as: an I/O failure as `Io`, a query's
/// compile errors as `Compile`, a server of another name as
/// `WrongServer`, and everything wrong with the file as `Import`.
impl From<ImportError> for ClientError {
    fn from(e: ImportError) -> Self {
        match e {
            ImportError::Io(io) => ClientError::Io(io),
            ImportError::Compile(c) => ClientError::Compile(c),
            ImportError::WrongServer { name, expected } => {
                ClientError::WrongServer { name, expected }
            }
            other => ClientError::Import(other),
        }
    }
}

// ---------------------------------------------------------------------------
// AlignedBytes - 8-byte aligned heap storage
// ---------------------------------------------------------------------------

/// A heap allocation guaranteed to be at least 8-byte aligned (needed for
/// `RecordMarker`-aligned `RawRecordIter::from_snapshot`). Stored as a
/// `Vec<u64>` and exposed as `&[u8]` via a slice cast.
struct AlignedBytes {
    storage: Vec<u64>,
    len_bytes: usize,
}

impl AlignedBytes {
    fn from_slice(bytes: &[u8]) -> Self {
        let len_u64s = bytes.len().div_ceil(8);
        let mut storage = vec![0u64; len_u64s];
        if !bytes.is_empty() {
            // Safety: storage has capacity for `len_u64s * 8 >= bytes.len()` bytes,
            // and the underlying allocator returns 8-byte aligned memory for u64.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    storage.as_mut_ptr() as *mut u8,
                    bytes.len(),
                );
            }
        }
        Self {
            storage,
            len_bytes: bytes.len(),
        }
    }

    fn as_bytes(&self) -> &[u8] {
        // Safety: storage is at least `len_bytes` bytes long (rounded up to
        // u64 boundary); the underlying allocator guarantees 8-byte alignment.
        unsafe { std::slice::from_raw_parts(self.storage.as_ptr() as *const u8, self.len_bytes) }
    }
}

// ---------------------------------------------------------------------------
// SchemaTable - id-indexed slots, populated once at open time
// ---------------------------------------------------------------------------

/// Schema registry built once at open time.
struct SchemaTable {
    slots: Vec<AtomicPtr<RecordMeta>>,
    /// Highest record id installed; `record_types` scans no further.
    /// Phantoms do not raise it.
    high: AtomicU16,
}

impl SchemaTable {
    fn new() -> Self {
        let mut slots = Vec::with_capacity(SCHEMA_SLOT_COUNT);
        for _ in 0..SCHEMA_SLOT_COUNT {
            slots.push(AtomicPtr::new(std::ptr::null_mut()));
        }
        Self {
            slots,
            high: AtomicU16::new(0),
        }
    }

    fn install(&self, meta: Box<RecordMeta>) {
        let id = meta.id().get();
        let ptr = Box::into_raw(meta);
        let prev = self.slots[id as usize].swap(ptr, Ordering::Release);
        debug_assert!(prev.is_null(), "schema slot {id} double-installed");
        self.high.fetch_max(id, Ordering::Release);
    }

    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        let ptr = self.slots[id.get() as usize].load(Ordering::Acquire);
        if ptr.is_null() {
            None
        } else {
            // Safety: non-null slot pointers are `Box::into_raw` results,
            // freed only in `SchemaTable::drop` (which happens after no
            // borrow of `&self` is live).
            Some(unsafe { &*ptr })
        }
    }

    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        if let Some(m) = self.record_meta(id) {
            return m;
        }
        // Install a phantom for this id. CAS to avoid double-install if
        // some other path raced us to the same id.
        let phantom = Box::into_raw(Box::new(make_phantom(id)));
        match self.slots[id.get() as usize].compare_exchange(
            std::ptr::null_mut(),
            phantom,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => unsafe { &*phantom },
            Err(existing) => {
                // Safety: phantom never published; we are the sole owner.
                drop(unsafe { Box::from_raw(phantom) });
                unsafe { &*existing }
            }
        }
    }

    /// Every record type the file declared. Phantoms installed by
    /// `resolve_meta` are plumbing and left out; see
    /// [`RecordMeta::is_internal`]. They still resolve by id.
    fn record_types(&self) -> Vec<&RecordMeta> {
        let high = self.high.load(Ordering::Acquire) as usize;
        let mut out = Vec::new();
        for slot in &self.slots[..=high] {
            let ptr = slot.load(Ordering::Acquire);
            if !ptr.is_null() {
                let meta = unsafe { &*ptr };
                if !meta.is_internal() {
                    out.push(meta);
                }
            }
        }
        out
    }
}

impl MetaResolver for SchemaTable {
    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        SchemaTable::record_meta(self, id)
    }
    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        SchemaTable::resolve_meta(self, id)
    }
}

impl Drop for SchemaTable {
    fn drop(&mut self) {
        for slot in &self.slots {
            let ptr = slot.swap(std::ptr::null_mut(), Ordering::Acquire);
            if !ptr.is_null() {
                drop(unsafe { Box::from_raw(ptr) });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// ImportStore - record-types view
// ---------------------------------------------------------------------------

/// Read-only handle on the schemas of an open import file. Used at
/// compile time as the [`SchemaRegistry`] passed to [`compile`](crate::query::compile), and as
/// the one [`Session::schema`](crate::client::Session::schema) returns.
pub struct ImportStore {
    schemas: Rc<SchemaTable>,
}

impl SchemaRegistry for ImportStore {
    fn refresh(&self) {
        // Schemas are loaded eagerly at open and never change afterwards.
    }
    fn highest_record_id(&self) -> u16 {
        self.schemas.high.load(Ordering::Acquire)
    }
    fn record_types(&self) -> Vec<&RecordMeta> {
        self.schemas.record_types()
    }
    fn record_type_by_id(&self, id: RecordId) -> Option<&RecordMeta> {
        self.schemas.record_meta(id).filter(|m| !m.is_internal())
    }
}

// ---------------------------------------------------------------------------
// TxnEntry / FrameStore - per-TXN_TREE-frame StoreView
// ---------------------------------------------------------------------------

struct TxnEntry {
    xid: Xid,
    parent_xid: Option<Xid>,
    timestamp: SystemTime,
    flags: u32,
    level: u8,
    idx: NodeIdx,
    record_region: AlignedBytes,
}

/// One TXN_TREE frame, decoded and indexed for [`StoreView`] lookup.
/// Reference-counted so [`Match`]es minted from it can outlive the
/// poller's advance to the next frame.
struct FrameStore {
    schemas: Rc<SchemaTable>,
    entries: Vec<TxnEntry>,
    /// idx -> entries[index]
    by_idx: HashMap<NodeIdx, usize>,
    /// idx -> child idx list (pre-computed from parent_xid edges)
    children: HashMap<NodeIdx, Vec<NodeIdx>>,
    /// xid -> idx (for parent_xid -> child resolution and tree-root lookup)
    by_xid: HashMap<Xid, NodeIdx>,
}

impl FrameStore {
    fn entry(&self, idx: NodeIdx) -> &TxnEntry {
        let i = self.by_idx[&idx];
        &self.entries[i]
    }
}

impl StoreView for FrameStore {
    fn xid(&self, idx: NodeIdx) -> Xid {
        self.entry(idx).xid
    }
    fn parent_xid(&self, idx: NodeIdx) -> Option<Xid> {
        self.entry(idx).parent_xid
    }
    fn node_timestamp(&self, idx: NodeIdx) -> SystemTime {
        self.entry(idx).timestamp
    }
    fn node_level(&self, idx: NodeIdx) -> u8 {
        self.entry(idx).level
    }
    fn starts_chain(&self, idx: NodeIdx) -> bool {
        (self.entry(idx).flags & FLAG_STARTS_CHAIN) != 0
    }
    fn ends_chain(&self, idx: NodeIdx) -> bool {
        (self.entry(idx).flags & FLAG_ENDS_CHAIN) != 0
    }
    fn next_chain(&self, _idx: NodeIdx) -> Option<NodeIdx> {
        // Each TxnEntry already concatenates the entire chain's record
        // region; there's no separate "next" node within the frame.
        None
    }
    fn link_count(&self, idx: NodeIdx) -> usize {
        self.children.get(&idx).map_or(0, Vec::len)
    }
    fn link(&self, idx: NodeIdx, i: usize) -> Option<NodeIdx> {
        self.children.get(&idx)?.get(i).copied()
    }
    fn raw_records(&self, idx: NodeIdx) -> RawRecordIter<'_> {
        let e = self.entry(idx);
        RawRecordIter::from_snapshot(e.record_region.as_bytes(), e.timestamp)
    }
    fn record_region(&self, idx: NodeIdx) -> &[u8] {
        self.entry(idx).record_region.as_bytes()
    }
    fn record_meta(&self, id: RecordId) -> Option<&RecordMeta> {
        self.schemas.record_meta(id)
    }
    fn resolve_meta(&self, id: RecordId) -> &RecordMeta {
        self.schemas.resolve_meta(id)
    }
}

// ---------------------------------------------------------------------------
// Registration records (private)
// ---------------------------------------------------------------------------

/// A query registered with the session's event loop, compiled against
/// the current part's schema.
struct QueryReg {
    expr: QueryExpr,
    options: QueryOptions,
    query: CompiledQuery,
}

/// A channel the file declares.
struct FileChannel {
    name: Rc<ChannelName>,
    xid: Xid,
    level: u8,
    /// The subscriptions whose pattern matches its name, in id order.
    subscriptions: Vec<ChannelId>,
}

impl FileChannel {
    /// Whether it is the channel `other` declares too.
    fn is(&self, other: &FileChannel) -> bool {
        self.name == other.name && self.xid == other.xid
    }
}

/// The file's channel `(category, label)` with xid `xid` at `level`,
/// `label` empty for none, taken by no subscription yet.
fn file_channel(
    xid: u64,
    level: u8,
    category: &str,
    label: &str,
) -> std::result::Result<FileChannel, ImportError> {
    let name = ChannelName::new(category, (!label.is_empty()).then_some(label))
        .ok_or(ImportError::InvalidFrame("invalid channel name"))?;
    Ok(FileChannel {
        name: Rc::new(name),
        xid: Xid::new(xid).ok_or(ImportError::InvalidFrame("channel has zero xid"))?,
        level,
        subscriptions: Vec::new(),
    })
}

/// Decode a `TAG_CHANNEL` payload: the next declaration's offset, the
/// channel's file id, and the channel.
fn parse_channel(payload: &[u8]) -> std::result::Result<(u64, u32, FileChannel), ImportError> {
    let invalid = || ImportError::InvalidFrame("TAG_CHANNEL malformed");
    let Some((head, mut rest)) = payload.split_at_checked(8 + 4 + 8 + 1) else {
        return Err(invalid());
    };
    let next = u64::from_ne_bytes(head[0..8].try_into().unwrap());
    let id = u32::from_ne_bytes(head[8..12].try_into().unwrap());
    let xid = u64::from_ne_bytes(head[12..20].try_into().unwrap());
    let level = head[20];
    let (Some(category), Some(label)) =
        (take_short_string(&mut rest), take_short_string(&mut rest))
    else {
        return Err(invalid());
    };
    if !rest.is_empty() {
        return Err(ImportError::InvalidFrame("TAG_CHANNEL length mismatch"));
    }
    Ok((next, id, file_channel(xid, level, category, label)?))
}

/// Take a `u16`-length-prefixed string off the front of `bytes`.
fn take_short_string<'a>(bytes: &mut &'a [u8]) -> Option<&'a str> {
    let (len, rest) = bytes.split_first_chunk::<2>()?;
    let (text, rest) = rest.split_at_checked(u16::from_ne_bytes(*len) as usize)?;
    *bytes = rest;
    std::str::from_utf8(text).ok()
}

/// A channel subscription; the file's channels list the ones that take
/// it.
struct ImportSubscription {
    pattern: ChannelPattern,
}

// ---------------------------------------------------------------------------
// ImportSession
// ---------------------------------------------------------------------------

/// A [`Session`](crate::client::Session) from an export file. Header
/// has been validated and schemas loaded; the file cursor sits at the
/// start of the body.
pub struct ImportSession {
    reader: BufReader<File>,
    source_id: String,
    /// The file's generation: 1 when a live session exported it.
    generation: u16,
    /// The capture's sources the file has declared so far, by
    /// generation and id.
    capture: HashMap<(u16, u64), CaptureSource>,
    /// The channels the file declares, by file id: the chain's, and any
    /// read since that the chain does not reach.
    file_channels: BTreeMap<u32, FileChannel>,
    clean_shutdown: bool,
    /// The current part's schemas.
    store: Rc<ImportStore>,
    queries: BTreeMap<QueryId, QueryReg>,
    /// Channel subscriptions keyed by their session-scoped id.
    channels: BTreeMap<ChannelId, ImportSubscription>,
    /// The server of the current part.
    server: ServerId,
    /// What the server of the current part said in its greeting.
    server_info: Rc<ServerInfo>,
    /// The disconnect the last part ended with, from its
    /// `TAG_DISCONNECTED` to the next part's `TAG_CONNECTED`: set while
    /// the import reads between the parts.
    disconnect: Option<DisconnectInfo>,
    /// Whether the session reconnects after a disconnect.
    reconnect: bool,
    /// The name a part's server must have, if any.
    expected_name: Option<String>,
    /// Whether the session refused a part's server, of another name than
    /// expected: reading stops.
    refused: bool,
    /// The id the next query or channel subscription takes: one
    /// counter for both, as on a live session.
    next_source_id: u64,
    pending_events: VecDeque<Event>,
    eof: bool,
    truncated: bool,
}

impl std::fmt::Debug for ImportSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportSession")
            .field("source_id", &self.source_id)
            .field("file_channels", &self.file_channels.len())
            .field("clean_shutdown", &self.clean_shutdown)
            .field("queries", &self.queries.len())
            .field("channels", &self.channels.len())
            .field("pending_events", &self.pending_events.len())
            .field("eof", &self.eof)
            .field("truncated", &self.truncated)
            .finish()
    }
}

impl ImportSession {
    /// Open `path`, validate the header and read its channels, read the
    /// first part's `TAG_CONNECTED` at the start of the body
    /// (`first_frame_offset` from the header), eagerly walk that part's
    /// registry-table chain to load its schemas and the file's chain of
    /// later channel declarations, and seek to the part's first frame.
    /// The
    /// returned session is ready for [`add_query`](Self::add_query) /
    /// [`subscribe_channel`](Self::subscribe_channel).
    pub(crate) fn open(path: impl AsRef<Path>) -> std::result::Result<Self, ImportError> {
        let mut file = File::open(path)?;
        // Fixed prefix: MAGIC(16) + MAJOR(2) + MINOR(2) + SENTINEL(4)
        // + clean(1) + reserved(7) + start_ms(8) + first_frame_offset(8)
        // + first_channel_offset(8) = 56 bytes. A file that ends sooner
        // is no export unless what it has is the magic's start.
        let mut hdr = Vec::with_capacity(56);
        file.by_ref().take(56).read_to_end(&mut hdr)?;
        let have = hdr.len().min(MAGIC.len());
        if hdr[..have] != MAGIC[..have] {
            return Err(ImportError::BadMagic);
        }
        let Ok(hdr_fixed) = <[u8; 56]>::try_from(hdr) else {
            return Err(ImportError::HeaderTruncated);
        };
        let major = u16::from_ne_bytes(hdr_fixed[16..18].try_into().unwrap());
        if major != MAJOR_VERSION {
            return Err(ImportError::UnsupportedMajor {
                found: major,
                expected: MAJOR_VERSION,
            });
        }
        let _minor = u16::from_ne_bytes(hdr_fixed[18..20].try_into().unwrap());
        let sentinel = u32::from_ne_bytes(hdr_fixed[20..24].try_into().unwrap());
        if sentinel != ENDIANNESS_SENTINEL {
            return Err(ImportError::EndianMismatch {
                found: sentinel,
                expected: ENDIANNESS_SENTINEL,
            });
        }
        let clean_shutdown = hdr_fixed[24] != 0;
        // hdr_fixed[25..32]: reserved; hdr_fixed[32..40]: start_ms
        let first_frame_offset = u64::from_ne_bytes(hdr_fixed[40..48].try_into().unwrap());
        let first_channel_offset = u64::from_ne_bytes(hdr_fixed[48..56].try_into().unwrap());

        let source_id = read_short_string(&mut file)?;
        let mut generation_bytes = [0u8; 2];
        file.read_exact(&mut generation_bytes).map_err(in_header)?;
        let generation = u16::from_ne_bytes(generation_bytes);

        let mut count_bytes = [0u8; 4];
        file.read_exact(&mut count_bytes).map_err(in_header)?;
        let channel_count = u32::from_ne_bytes(count_bytes);
        let mut file_channels = BTreeMap::new();
        for _ in 0..channel_count {
            let mut id_bytes = [0u8; 4];
            file.read_exact(&mut id_bytes).map_err(in_header)?;
            let id = u32::from_ne_bytes(id_bytes);
            let mut xid_bytes = [0u8; 8];
            file.read_exact(&mut xid_bytes).map_err(in_header)?;
            let xid = u64::from_ne_bytes(xid_bytes);
            let mut level = [0u8; 1];
            file.read_exact(&mut level).map_err(in_header)?;
            let category = read_short_string(&mut file)?;
            let label = read_short_string(&mut file)?;
            let channel = file_channel(xid, level[0], &category, &label)?;
            if file_channels.insert(id, channel).is_some() {
                return Err(ImportError::InvalidFrame("channel id reused"));
            }
        }

        // The body starts with the first part's TAG_CONNECTED.
        file.seek(SeekFrom::Start(first_frame_offset))?;
        let mut frame_hdr = [0u8; FRAME_HEADER_LEN as usize];
        file.read_exact(&mut frame_hdr).map_err(in_body)?;
        if frame_hdr[0] != TAG_CONNECTED {
            return Err(ImportError::InvalidFrame(
                "body does not start with TAG_CONNECTED",
            ));
        }
        let length = u32::from_ne_bytes(frame_hdr[1..5].try_into().unwrap()) as usize;
        let mut payload = vec![0u8; length];
        file.read_exact(&mut payload).map_err(in_body)?;
        let (_, server, first_table_offset, server_info) = parse_connected(&payload)?;
        let first_part_body = file.stream_position()?;

        // Walk the part's registry-table chain (if any) and install
        // schemas, and the chain of later channels, then go back to the
        // part's frames.
        let schemas = Rc::new(SchemaTable::new());
        load_schemas(&mut file, first_table_offset, &schemas)?;
        load_channels(&mut file, first_channel_offset, &mut file_channels)?;
        file.seek(SeekFrom::Start(first_part_body))?;

        let store = Rc::new(ImportStore { schemas });

        Ok(Self {
            reader: BufReader::new(file),
            source_id,
            generation,
            capture: HashMap::new(),
            file_channels,
            clean_shutdown,
            store,
            queries: BTreeMap::new(),
            channels: BTreeMap::new(),
            server,
            server_info: Rc::new(server_info),
            disconnect: None,
            next_source_id: 1,
            pending_events: VecDeque::new(),
            reconnect: true,
            expected_name: None,
            refused: false,
            eof: false,
            truncated: false,
        })
    }

    /// The exporter's `source_id` string.
    pub fn source_id(&self) -> &str {
        &self.source_id
    }

    /// Whether the file ended with a clean shutdown marker.
    pub fn is_clean(&self) -> bool {
        self.clean_shutdown
    }

    /// Whether polling stopped because the file was truncated mid-frame,
    /// rather than ending with a clean END marker.
    pub fn was_truncated(&self) -> bool {
        self.truncated
    }

    /// The file's generation: 1 when a live session exported it, one
    /// more than the imported file's when an import did.
    pub fn generation(&self) -> u16 {
        self.generation
    }

    /// [`ClientError::Disconnected`] once the session read the
    /// disconnect ending its part, until a reconnect.
    fn refuse_disconnected(&self) -> Result<()> {
        match &self.disconnect {
            Some(info) => Err(ClientError::Disconnected(info.clone())),
            None => Ok(()),
        }
    }

    /// Queue the end of `source`, unregistered now, behind what is
    /// queued.
    fn queue_end(&mut self, source: Source) {
        self.pending_events.push_back(Event::SourceEnded {
            source,
            time: SystemTime::now(),
        });
    }

    /// List the channels the file declares by category.
    pub(crate) fn list_channels(&self) -> Vec<ChannelCategory> {
        list_categories(self.file_channels.values().map(|channel| &*channel.name))
    }

    /// Compile `query` against the file's schemas and register it with
    /// the event loop. It sees the file from the current read position;
    /// `options.replay` has no effect. Returns the rich [`ImportError`];
    /// the [`Backend`] impl maps it to [`ClientError`].
    pub(crate) fn add_query(
        &mut self,
        query: impl Into<QueryExpr>,
        options: QueryOptions,
    ) -> std::result::Result<QueryId, ImportError> {
        let expr = query.into();
        let compiled = compile_for(&expr, &options, &self.store)?;
        let id = QueryId {
            id: self.next_source_id,
        };
        self.next_source_id += 1;
        self.pending_events.push_back(Event::SourceAdded {
            source: query_source(id, &expr, &options),
            time: SystemTime::now(),
        });
        self.queries.insert(
            id,
            QueryReg {
                expr,
                options,
                query: compiled,
            },
        );
        Ok(id)
    }

    /// Subscribe to the file's channels `pattern` matches, under one
    /// id: [`Event::SourceAdded`], then the records of the channels the
    /// file declares, and of each later one the import reads, whose name
    /// it matches.
    pub(crate) fn subscribe_channel(&mut self, pattern: &ChannelPattern) -> ChannelId {
        let id = ChannelId {
            id: self.next_source_id,
        };
        self.next_source_id += 1;
        self.pending_events.push_back(Event::SourceAdded {
            source: subscription_source(id, pattern),
            time: SystemTime::now(),
        });
        for channel in self.file_channels.values_mut() {
            if pattern.matches(&channel.name) {
                channel.subscriptions.push(id);
            }
        }
        self.channels.insert(
            id,
            ImportSubscription {
                pattern: pattern.clone(),
            },
        );
        id
    }

    /// Compile `query` against the file's schemas as
    /// [`add_query`](Self::add_query) would and return its
    /// pretty-printed form without registering a reader.
    pub(crate) fn describe_query(
        &self,
        query: impl Into<QueryExpr>,
        options: QueryOptions,
    ) -> std::result::Result<String, ImportError> {
        let compiled = crate::query::compile_with(
            query,
            &*self.store,
            crate::query::CompileOptions::from(&options),
        )?;
        Ok(format!("{}", compiled.display(&*self.store)))
    }

    // ----- Consumption state -----

    /// Whether the pending-event buffer is empty and the session has no
    /// sources left, or reading stops: polling has reached the END frame
    /// (or stopped on truncation), or a part's disconnect the session
    /// does not reconnect after. Further polls then return `Ok(None)`.
    pub(crate) fn is_exhausted(&self) -> bool {
        self.pending_events.is_empty()
            && ((self.queries.is_empty() && self.channels.is_empty()) || self.reading_stops())
    }

    /// Whether the session, at a part's disconnect, reconnects:
    /// reconnecting is on, the server stopped rather than ending the
    /// connection, the session refused no part's server, and sources are
    /// left to carry over.
    fn reconnects(&self) -> bool {
        self.reconnect
            && !self.refused
            && self
                .disconnect
                .as_ref()
                .is_some_and(DisconnectInfo::server_stopped)
            && !(self.queries.is_empty() && self.channels.is_empty())
    }

    // ----- Private frame consumption -----

    /// Mark the file exhausted.
    fn finish_file(&mut self, truncated: bool) {
        self.eof = true;
        self.truncated = truncated;
    }

    /// Whether reading stops: at the file's end, or at a disconnect the
    /// session does not reconnect after.
    fn reading_stops(&self) -> bool {
        self.eof || (self.disconnect.is_some() && !self.reconnects())
    }

    /// Read the next frame from the file and append any resulting events
    /// to `self.pending_events`. Sets `self.eof` on END or on a truncated
    /// header / payload read.
    fn consume_next_frame(&mut self) -> std::result::Result<(), ImportError> {
        if self.reading_stops() {
            return Ok(());
        }

        let mut hdr = [0u8; FRAME_HEADER_LEN as usize];
        match self.reader.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                // Either clean EOF (END frame already consumed) or
                // truncation before reaching one. If we never saw END,
                // the file is implicitly truncated.
                self.finish_file(true);
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        }
        let tag = hdr[0];
        let length = u32::from_ne_bytes(hdr[1..5].try_into().unwrap()) as usize;

        let mut payload = vec![0u8; length];
        if let Err(e) = self.reader.read_exact(&mut payload) {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                self.finish_file(true);
                return Ok(());
            }
            return Err(e.into());
        }

        if self.disconnect.is_some()
            && matches!(
                tag,
                TAG_TXN_TREE
                    | TAG_CHANNEL_RECORD
                    | TAG_SCHEMA_BODY
                    | TAG_REGISTRY_TABLE
                    | TAG_DISCONNECTED
            )
        {
            return Err(ImportError::InvalidFrame(
                "a frame that needs a part between parts",
            ));
        }
        match tag {
            TAG_TXN_TREE => self.handle_txn_tree(&payload)?,
            TAG_CHANNEL_RECORD => self.handle_channel_record(&payload)?,
            TAG_CHANNEL => self.handle_channel(&payload)?,
            TAG_CAPTURE_SOURCE | TAG_CAPTURE_ENDED | TAG_DROPPED => {
                self.handle_capture_note(tag, &payload)?
            }
            TAG_DISCONNECTED => {
                let (info, time) = parse_disconnected(&payload)?;
                self.pending_events.push_back(Event::Disconnected {
                    info: info.clone(),
                    time,
                });
                self.disconnect = Some(info);
            }
            TAG_WAITING if self.disconnect.is_some() => {
                let (state, time) = parse_waiting(&payload)?;
                self.pending_events
                    .push_back(Event::Waiting { state, time });
            }
            TAG_WAITING => {
                return Err(ImportError::InvalidFrame("TAG_WAITING within a part"));
            }
            TAG_CONNECTED if self.disconnect.is_some() => self.handle_connected(&payload)?,
            TAG_CONNECTED => {
                return Err(ImportError::InvalidFrame(
                    "TAG_CONNECTED without a TAG_DISCONNECTED ahead of it",
                ));
            }
            TAG_SCHEMA_BODY => {
                // Schemas were loaded eagerly at open; nothing to do.
            }
            TAG_END => {
                self.finish_file(false);
            }
            _ => {
                // Unknown tag: skipped via length (forward compat).
            }
        }
        Ok(())
    }

    fn handle_txn_tree(&mut self, payload: &[u8]) -> std::result::Result<(), ImportError> {
        let frame_store = Rc::new(decode_txn_tree(payload, Rc::clone(&self.store.schemas))?);
        for (&id, reg) in &self.queries {
            let entries =
                evaluate_query_against_frame(&reg.query, reg.options.with_context, &frame_store);
            for entry in entries {
                let store_view: Rc<dyn StoreView> = Rc::clone(&frame_store) as Rc<dyn StoreView>;
                let m = Match::new_owned(
                    store_view,
                    entry.xid,
                    entry.matched_idx,
                    entry.context_root_idx,
                );
                self.pending_events
                    .push_back(Event::QueryReady { id, m, past: true });
            }
        }
        Ok(())
    }

    fn handle_channel_record(&mut self, payload: &[u8]) -> std::result::Result<(), ImportError> {
        if payload.len() < 4 + 2 + 8 + 4 {
            return Err(ImportError::InvalidFrame("channel record too short"));
        }
        let channel_id = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
        let meta_id = u16::from_ne_bytes(payload[4..6].try_into().unwrap());
        let timestamp_ms = u64::from_ne_bytes(payload[6..14].try_into().unwrap());
        let data_len = u32::from_ne_bytes(payload[14..18].try_into().unwrap()) as usize;
        if payload.len() != 18 + data_len {
            return Err(ImportError::InvalidFrame("channel record length mismatch"));
        }
        let Some(channel) = self.file_channels.get(&channel_id) else {
            return Err(ImportError::InvalidFrame(
                "channel record of a channel the file does not declare",
            ));
        };
        let timestamp = SystemTime::UNIX_EPOCH + Duration::from_millis(timestamp_ms);
        let data = payload[18..].to_vec();
        let Some(record_id) = RecordId::new(meta_id) else {
            return Err(ImportError::InvalidFrame("channel record has zero meta_id"));
        };

        for &id in &channel.subscriptions {
            let resolver: Rc<dyn MetaResolver> =
                Rc::clone(&self.store.schemas) as Rc<dyn MetaResolver>;
            let record = ChannelRecord::new_owned(
                Some(Rc::clone(&channel.name)),
                channel.xid,
                channel.level,
                resolver,
                record_id,
                timestamp,
                data.clone(),
            );
            self.pending_events.push_back(Event::ChannelReady {
                id,
                record,
                past: true,
            });
        }
        Ok(())
    }

    /// Take the channel a `TAG_CHANNEL` frame declares, if the file's
    /// chain did not, for the subscriptions whose pattern matches its
    /// name.
    fn handle_channel(&mut self, payload: &[u8]) -> std::result::Result<(), ImportError> {
        let (_, id, mut channel) = parse_channel(payload)?;
        match self.file_channels.get(&id) {
            Some(known) if known.is(&channel) => return Ok(()),
            Some(_) => return Err(ImportError::InvalidFrame("channel id reused")),
            None => {}
        }
        channel.subscriptions = self
            .channels
            .iter()
            .filter(|(_, subscription)| subscription.pattern.matches(&channel.name))
            .map(|(&subscription_id, _)| subscription_id)
            .collect();
        self.file_channels.insert(id, channel);
        Ok(())
    }

    /// Deliver the capture note of a `TAG_CAPTURE_SOURCE`,
    /// `TAG_CAPTURE_ENDED` or `TAG_DROPPED` frame, keeping the sources
    /// the file has declared up to date.
    fn handle_capture_note(
        &mut self,
        tag: u8,
        payload: &[u8],
    ) -> std::result::Result<(), ImportError> {
        if tag == TAG_DROPPED {
            if payload.len() != 8 + 2 + 8 + 8 {
                return Err(ImportError::InvalidFrame("drop length mismatch"));
            }
            let time = time_ms(u64::from_ne_bytes(payload[0..8].try_into().unwrap()));
            let generation = u16::from_ne_bytes(payload[8..10].try_into().unwrap());
            let id = u64::from_ne_bytes(payload[10..18].try_into().unwrap());
            let count = u64::from_ne_bytes(payload[18..26].try_into().unwrap());
            let query = match self.capture.get(&(generation, id)) {
                Some(query) if matches!(query.kind, SourceKind::Query { .. }) => query.clone(),
                _ => {
                    return Err(ImportError::InvalidFrame(
                        "drop of a query the file did not declare",
                    ));
                }
            };
            self.pending_events.push_back(Event::CaptureNote {
                generation,
                time,
                note: CaptureNote::Dropped { query, count },
            });
            return Ok(());
        }
        if tag == TAG_CAPTURE_ENDED {
            if payload.len() != 8 + 2 + 8 {
                return Err(ImportError::InvalidFrame("capture end length mismatch"));
            }
            let time = time_ms(u64::from_ne_bytes(payload[0..8].try_into().unwrap()));
            let generation = u16::from_ne_bytes(payload[8..10].try_into().unwrap());
            let id = u64::from_ne_bytes(payload[10..18].try_into().unwrap());
            let Some(source) = self.capture.remove(&(generation, id)) else {
                return Err(ImportError::InvalidFrame(
                    "capture end of a source the file did not declare",
                ));
            };
            self.pending_events.push_back(Event::CaptureNote {
                generation,
                time,
                note: CaptureNote::SourceEnded(source),
            });
            return Ok(());
        }
        let invalid = ImportError::InvalidFrame("capture source malformed");
        let Some((head, mut rest)) = payload.split_at_checked(8 + 2 + 8 + 1) else {
            return Err(invalid);
        };
        let time = time_ms(u64::from_ne_bytes(head[0..8].try_into().unwrap()));
        let generation = u16::from_ne_bytes(head[8..10].try_into().unwrap());
        let id = u64::from_ne_bytes(head[10..18].try_into().unwrap());
        let kind = match head[18] {
            SOURCE_QUERY => SourceKind::Query {
                with_context: false,
            },
            SOURCE_CONTEXT_QUERY => SourceKind::Query { with_context: true },
            SOURCE_SUBSCRIPTION => SourceKind::Subscription,
            SOURCE_VIEW => SourceKind::View,
            _ => return Err(ImportError::InvalidFrame("unknown capture source kind")),
        };
        let text = take_short_string(&mut rest).ok_or(invalid)?;
        let source = CaptureSource {
            kind,
            id,
            text: capture_text(text).into(),
        };
        self.capture.insert((generation, id), source.clone());
        self.pending_events.push_back(Event::CaptureNote {
            generation,
            time,
            note: CaptureNote::SourceAdded(source),
        });
        Ok(())
    }

    /// Drive the consume-frame loop until the next [`Event`] surfaces or
    /// the file is exhausted. [`Backend::poll`] forwards here and maps
    /// errors to [`ClientError`]; this returns the richer
    /// [`ImportError`].
    pub(crate) fn poll_next_event(&mut self) -> std::result::Result<Option<Event>, ImportError> {
        loop {
            if let Some(e) = self.pending_events.pop_front() {
                return Ok(Some(e));
            }
            if self.reading_stops() {
                return Ok(None);
            }
            self.consume_next_frame()?;
        }
    }

    /// Move to the part a `TAG_CONNECTED` frame starts after the
    /// disconnect: load its tables, compile the queries against them,
    /// keep the subscriptions and queue [`Event::Reconnected`], with
    /// right after it the end of each query that does not compile. A
    /// part's server of another name than expected is refused, and
    /// reading stops.
    fn handle_connected(&mut self, payload: &[u8]) -> std::result::Result<(), ImportError> {
        let (time, server, first_table_offset, server_info) = parse_connected(payload)?;
        if let Some(expected) = &self.expected_name
            && server_info.name != *expected
        {
            self.refused = true;
            return Err(ImportError::WrongServer {
                name: server_info.name,
                expected: expected.clone(),
            });
        }
        let part_body = self.reader.stream_position()?;
        let schemas = Rc::new(SchemaTable::new());
        load_schemas(self.reader.get_mut(), first_table_offset, &schemas)?;
        self.reader.seek(SeekFrom::Start(part_body))?;
        let store = Rc::new(ImportStore { schemas });
        let mut uncompiled = Vec::new();
        self.queries.retain(
            |&id, reg| match compile_for(&reg.expr, &reg.options, &store) {
                Ok(query) => {
                    reg.query = query;
                    true
                }
                Err(error) => {
                    uncompiled.push((id, error, query_source(id, &reg.expr, &reg.options)));
                    false
                }
            },
        );
        self.store = store;
        self.server = server;
        self.server_info = Rc::new(server_info);
        self.disconnect = None;
        queue_reconnected(
            &mut self.pending_events,
            uncompiled,
            server,
            Rc::clone(&self.server_info),
            Rc::clone(&self.store) as Rc<dyn SchemaRegistry>,
            time,
        );
        Ok(())
    }
}

/// Compile `expr` under `options` against `store`.
fn compile_for(
    expr: &QueryExpr,
    options: &QueryOptions,
    store: &ImportStore,
) -> std::result::Result<CompiledQuery, CompileError> {
    crate::query::compile_with(
        expr.clone(),
        store,
        crate::query::CompileOptions::from(options),
    )
}

/// Decode a `TAG_CONNECTED` payload: the part's start time, server,
/// first registry table, and what the server said in its greeting.
/// Bytes after the greeting's fields are ignored.
fn parse_connected(
    payload: &[u8],
) -> std::result::Result<(SystemTime, ServerId, u64, ServerInfo), ImportError> {
    let Some((fixed, mut rest)) = payload.split_first_chunk::<{ 8 + 4 + 8 + 3 * 4 }>() else {
        return Err(ImportError::InvalidFrame("TAG_CONNECTED too short"));
    };
    let u32_at = |at: usize| u32::from_ne_bytes(fixed[at..at + 4].try_into().unwrap());
    let time = time_ms(u64::from_ne_bytes(fixed[0..8].try_into().unwrap()));
    let server = ServerId::from_raw(u32_at(8)).ok_or(ImportError::InvalidFrame(
        "TAG_CONNECTED has server id zero",
    ))?;
    let first_table_offset = u64::from_ne_bytes(fixed[12..20].try_into().unwrap());
    let mut text = || {
        take_short_string(&mut rest)
            .map(str::to_string)
            .ok_or(ImportError::InvalidFrame(
                "TAG_CONNECTED greeting truncated",
            ))
    };
    let library_version = text()?;
    let name = text()?;
    let info = text()?;
    let server_info = ServerInfo {
        protocol_major: u32_at(20),
        protocol_minor: u32_at(24),
        format_version: u32_at(28),
        library_version,
        name,
        info: (!info.is_empty()).then_some(info),
    };
    Ok((time, server, first_table_offset, server_info))
}

/// Decode a `TAG_DISCONNECTED` payload: the disconnect and its time. A
/// reason byte this version does not know is `DisconnectReason::Unknown`.
fn parse_disconnected(
    payload: &[u8],
) -> std::result::Result<(DisconnectInfo, SystemTime), ImportError> {
    if payload.len() < 8 + 1 + 2 {
        return Err(ImportError::InvalidFrame("TAG_DISCONNECTED too short"));
    }
    let time = time_ms(u64::from_ne_bytes(payload[0..8].try_into().unwrap()));
    let reason = DisconnectReason::try_from(payload[8]).unwrap_or(DisconnectReason::Unknown);
    let mut rest = &payload[9..];
    let message = take_short_string(&mut rest).ok_or(ImportError::InvalidFrame(
        "TAG_DISCONNECTED message truncated",
    ))?;
    if !rest.is_empty() {
        return Err(ImportError::InvalidFrame(
            "TAG_DISCONNECTED length mismatch",
        ));
    }
    let message = (!message.is_empty()).then(|| message.to_string());
    Ok((DisconnectInfo { reason, message }, time))
}

/// Decode a `TAG_WAITING` payload: the connector's state and when it
/// changed.
fn parse_waiting(payload: &[u8]) -> std::result::Result<(ConnectorState, SystemTime), ImportError> {
    if payload.len() != 8 + 1 {
        return Err(ImportError::InvalidFrame("TAG_WAITING length mismatch"));
    }
    let time = time_ms(u64::from_ne_bytes(payload[0..8].try_into().unwrap()));
    let state = match payload[8] {
        WAITING_NO_SOCKET => ConnectorState::NoSocket,
        WAITING_NOT_LISTENING => ConnectorState::NotListening,
        WAITING_QUEUE_FULL => ConnectorState::QueueFull,
        WAITING_QUEUED => ConnectorState::Queued,
        WAITING_CLOSED => ConnectorState::Closed,
        _ => {
            return Err(ImportError::InvalidFrame(
                "TAG_WAITING with an unknown state",
            ));
        }
    };
    Ok((state, time))
}

/// `ms` milliseconds after the Unix epoch.
fn time_ms(ms: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
}

// ---------------------------------------------------------------------------
// Backend impl
// ---------------------------------------------------------------------------

impl Backend for ImportSession {
    fn add_query(&mut self, query: QueryExpr, options: QueryOptions) -> Result<QueryId> {
        self.refuse_disconnected()?;
        Ok(ImportSession::add_query(self, query, options)?)
    }

    fn unregister_query(&mut self, id: QueryId) -> bool {
        let Some(reg) = self.queries.remove(&id) else {
            return false;
        };
        self.pending_events
            .retain(|event| !names_source(event, id.id()));
        self.queue_end(query_source(id, &reg.expr, &reg.options));
        true
    }

    fn describe_query(&mut self, query: QueryExpr, options: QueryOptions) -> Result<String> {
        self.refuse_disconnected()?;
        Ok(ImportSession::describe_query(self, query, options)?)
    }

    fn compile_query(&self, query: QueryExpr, options: CompileOptions) -> Result<CompiledQuery> {
        crate::query::compile_with(query, &*self.store, options).map_err(ClientError::Compile)
    }

    fn subscribe_channel(
        &mut self,
        pattern: &ChannelPattern,
        _options: ChannelOptions,
    ) -> Result<ChannelId> {
        self.refuse_disconnected()?;
        Ok(ImportSession::subscribe_channel(self, pattern))
    }

    fn unregister_channel(&mut self, id: ChannelId) -> bool {
        let Some(subscription) = self.channels.remove(&id) else {
            return false;
        };
        for channel in self.file_channels.values_mut() {
            channel.subscriptions.retain(|&of| of != id);
        }
        self.pending_events
            .retain(|event| !names_source(event, id.id()));
        self.queue_end(subscription_source(id, &subscription.pattern));
        true
    }

    fn channel_fast_forward(&self, id: ChannelId) -> bool {
        // A file has no live edge to skip to: its records stream as the
        // frames are read regardless of replay mode. Report only whether
        // the id names a channel registered with this session.
        self.channels.contains_key(&id)
    }

    fn channel_info(&self, id: ChannelId) -> Vec<(Xid, u8)> {
        self.file_channels
            .values()
            .filter(|channel| channel.subscriptions.contains(&id))
            .map(|channel| (channel.xid, channel.level))
            .collect()
    }

    fn list_channels(&mut self) -> Result<Vec<ChannelCategory>> {
        self.refuse_disconnected()?;
        Ok(ImportSession::list_channels(self))
    }

    fn poll(&mut self, _timeout: Option<Duration>) -> Result<Option<Event>> {
        // File reads are non-blocking; the timeout is irrelevant here.
        // Each call drives frames until an event surfaces or EOF, and
        // reads on through a disconnect while the session reconnects.
        Ok(self.poll_next_event()?)
    }

    fn is_exhausted(&self) -> bool {
        ImportSession::is_exhausted(self)
    }

    fn schema(&self) -> Rc<dyn SchemaRegistry> {
        Rc::clone(&self.store) as Rc<dyn SchemaRegistry>
    }

    fn subscribed_channels(&self) -> SubscribedChannels {
        let mut channels: Vec<(ChannelName, Xid, u8)> = self
            .file_channels
            .values()
            .filter(|channel| !channel.subscriptions.is_empty())
            .map(|channel| ((*channel.name).clone(), channel.xid, channel.level))
            .collect();
        channels.sort();
        channels.dedup();
        SubscribedChannels { channels }
    }

    fn capture_generation(&self) -> u16 {
        self.generation.saturating_add(1)
    }

    fn server(&self) -> ServerId {
        self.server
    }

    fn server_info(&self) -> Rc<ServerInfo> {
        Rc::clone(&self.server_info)
    }

    fn expect_server_name(&mut self, name: &str) {
        self.expected_name = Some(name.to_string());
    }

    fn set_reconnect(&mut self, reconnect: bool) {
        self.reconnect = reconnect;
    }

    fn put_back(&mut self, event: Event) {
        self.pending_events.push_front(event);
    }

    fn file(&self) -> Option<&ImportSession> {
        Some(self)
    }
}

// ---------------------------------------------------------------------------
// Body decoders
// ---------------------------------------------------------------------------

struct MatchEntry {
    xid: Xid,
    matched_idx: NodeIdx,
    context_root_idx: Option<NodeIdx>,
}

fn decode_txn_tree(
    payload: &[u8],
    schemas: Rc<SchemaTable>,
) -> std::result::Result<FrameStore, ImportError> {
    if payload.len() < 2 {
        return Err(ImportError::InvalidFrame("txn tree too short"));
    }
    let count = u16::from_ne_bytes(payload[0..2].try_into().unwrap()) as usize;
    let mut cursor = 2usize;
    let mut entries: Vec<TxnEntry> = Vec::with_capacity(count);
    for i in 0..count {
        if cursor + 33 > payload.len() {
            return Err(ImportError::InvalidFrame("txn entry header truncated"));
        }
        let parent_xid = u64::from_ne_bytes(payload[cursor..cursor + 8].try_into().unwrap());
        let xid = u64::from_ne_bytes(payload[cursor + 8..cursor + 16].try_into().unwrap());
        let timestamp_ms =
            u64::from_ne_bytes(payload[cursor + 16..cursor + 24].try_into().unwrap());
        let flags = u32::from_ne_bytes(payload[cursor + 24..cursor + 28].try_into().unwrap());
        let level = payload[cursor + 28];
        let region_len =
            u32::from_ne_bytes(payload[cursor + 29..cursor + 33].try_into().unwrap()) as usize;
        cursor += 33;
        if cursor + region_len > payload.len() {
            return Err(ImportError::InvalidFrame("txn record region truncated"));
        }
        let region_bytes = &payload[cursor..cursor + region_len];
        cursor += region_len;

        let entry_xid = Xid::new(xid).ok_or(ImportError::InvalidFrame("txn entry has zero xid"))?;
        let entry_parent = if parent_xid == 0 {
            None
        } else {
            Some(Xid::new(parent_xid).expect("nonzero parent_xid"))
        };
        // Frame-local 1-based NodeIdx: entry index + 1.
        let idx = NodeIdx::new((i + 1) as u32).expect("nonzero idx");

        entries.push(TxnEntry {
            xid: entry_xid,
            parent_xid: entry_parent,
            timestamp: SystemTime::UNIX_EPOCH + Duration::from_millis(timestamp_ms),
            flags,
            level,
            idx,
            record_region: AlignedBytes::from_slice(region_bytes),
        });
    }
    if cursor != payload.len() {
        return Err(ImportError::InvalidFrame("txn tree has trailing bytes"));
    }

    let mut by_idx: HashMap<NodeIdx, usize> = HashMap::with_capacity(entries.len());
    let mut by_xid: HashMap<Xid, NodeIdx> = HashMap::with_capacity(entries.len());
    for (i, e) in entries.iter().enumerate() {
        by_idx.insert(e.idx, i);
        by_xid.insert(e.xid, e.idx);
    }
    let mut children: HashMap<NodeIdx, Vec<NodeIdx>> = HashMap::new();
    for e in &entries {
        if let Some(parent_xid) = e.parent_xid
            && let Some(&parent_idx) = by_xid.get(&parent_xid)
        {
            children.entry(parent_idx).or_default().push(e.idx);
        }
    }

    Ok(FrameStore {
        schemas,
        entries,
        by_idx,
        children,
        by_xid,
    })
}

fn evaluate_query_against_frame(
    query: &CompiledQuery,
    has_context: bool,
    frame: &FrameStore,
) -> Vec<MatchEntry> {
    let mut out = Vec::new();
    if has_context {
        // For with_context: find tree roots in this frame (entries whose
        // parent_xid is NOT in this frame) and evaluate each subtree.
        let roots: Vec<NodeIdx> = frame
            .entries
            .iter()
            .filter(|e| match e.parent_xid {
                None => true,
                Some(p) => !frame.by_xid.contains_key(&p),
            })
            .map(|e| e.idx)
            .collect();
        for root_idx in roots {
            if let Some(matched_idx) = find_match_in_tree(query, frame, root_idx) {
                out.push(MatchEntry {
                    xid: frame.entry(matched_idx).xid,
                    matched_idx,
                    context_root_idx: Some(root_idx),
                });
            }
        }
    } else {
        for e in &frame.entries {
            // SAFETY: `e.idx` is a valid 1-based idx within `frame`'s
            // entry table (see `decode_txn_tree`), and `frame` outlives
            // the produced `NodeView` for the duration of this loop body.
            let view: NodeView<'_, FrameStore, Chain> = unsafe { NodeView::new(frame, e.idx) };
            let txn = TxnCtx::of_chain(view);
            if query.evaluate(view.records(), txn) {
                out.push(MatchEntry {
                    xid: e.xid,
                    matched_idx: e.idx,
                    context_root_idx: None,
                });
            }
        }
    }
    out
}

/// Pre-order DFS over the subtree rooted at `root_idx`. Returns the idx
/// of the first transaction whose records satisfy `query`.
fn find_match_in_tree(
    query: &CompiledQuery,
    frame: &FrameStore,
    root_idx: NodeIdx,
) -> Option<NodeIdx> {
    // SAFETY: `root_idx` is a valid idx within `frame` (caller obtained
    // it from `frame.entries.iter().map(|e| e.idx)`); the produced
    // `NodeView` lives strictly within this function's frame.
    let root = unsafe { NodeView::<'_, FrameStore, Tree>::new(frame, root_idx) };
    let mut stack: Vec<NodeView<'_, FrameStore, Tree>> = vec![root];
    while let Some(node) = stack.pop() {
        let txn = TxnCtx::of_chain(node.as_chain());
        if query.evaluate(node.as_chain().records(), txn) {
            return Some(node.idx());
        }
        let children: Vec<_> = node.links().collect();
        for c in children.into_iter().rev() {
            stack.push(c);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Header / schema decode helpers
// ---------------------------------------------------------------------------

/// An error reading the header: the file ending there is
/// [`ImportError::HeaderTruncated`], anything else [`ImportError::Io`].
fn in_header(e: io::Error) -> ImportError {
    match e.kind() {
        io::ErrorKind::UnexpectedEof => ImportError::HeaderTruncated,
        _ => ImportError::Io(e),
    }
}

/// An error reading the body: the file ending there is
/// [`ImportError::Truncated`], anything else [`ImportError::Io`].
fn in_body(e: io::Error) -> ImportError {
    match e.kind() {
        io::ErrorKind::UnexpectedEof => ImportError::Truncated,
        _ => ImportError::Io(e),
    }
}

/// A length-prefixed string of the header.
fn read_short_string(file: &mut File) -> std::result::Result<String, ImportError> {
    let mut len_bytes = [0u8; 2];
    file.read_exact(&mut len_bytes).map_err(in_header)?;
    let len = u16::from_ne_bytes(len_bytes) as usize;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).map_err(in_header)?;
    String::from_utf8(buf).map_err(|_| ImportError::InvalidFrame("header string is not UTF-8"))
}

/// The tag and payload of the frame a chain links at `offset`, or
/// `None` where the file ends first: a link past the end of a file cut
/// short ends its chain.
fn read_chained_frame(
    file: &mut File,
    offset: u64,
) -> std::result::Result<Option<(u8, Vec<u8>)>, ImportError> {
    let at_end = |e: io::Error| match e.kind() {
        io::ErrorKind::UnexpectedEof => Ok(None),
        _ => Err(ImportError::from(e)),
    };
    file.seek(SeekFrom::Start(offset))?;
    let mut frame_hdr = [0u8; FRAME_HEADER_LEN as usize];
    if let Err(e) = file.read_exact(&mut frame_hdr) {
        return at_end(e);
    }
    let length = u32::from_ne_bytes(frame_hdr[1..5].try_into().unwrap()) as usize;
    let mut payload = vec![0u8; length];
    if let Err(e) = file.read_exact(&mut payload) {
        return at_end(e);
    }
    Ok(Some((frame_hdr[0], payload)))
}

/// Walk the forward chain of `TAG_CHANNEL` frames rooted at
/// `first_channel_offset`, the file's later channel declarations, into
/// `channels`.
fn load_channels(
    file: &mut File,
    first_channel_offset: u64,
    channels: &mut BTreeMap<u32, FileChannel>,
) -> std::result::Result<(), ImportError> {
    let mut prev_offset: u64 = 0;
    let mut offset = first_channel_offset;
    while offset != 0 {
        if offset <= prev_offset {
            return Err(ImportError::InvalidFrame(
                "channel chain pointer is not strictly forward",
            ));
        }
        let Some((tag, payload)) = read_chained_frame(file, offset)? else {
            break;
        };
        if tag != TAG_CHANNEL {
            return Err(ImportError::InvalidFrame(
                "channel chain pointer to non-channel frame",
            ));
        }
        let (next, id, channel) = parse_channel(&payload)?;
        if channels.insert(id, channel).is_some() {
            return Err(ImportError::InvalidFrame("channel id reused"));
        }
        prev_offset = offset;
        offset = next;
    }
    Ok(())
}

/// Walk the forward chain of `TAG_REGISTRY_TABLE` frames rooted at
/// `first_table_offset`, decoding every `(id, offset)` slot and
/// installing the schema referenced by each.
fn load_schemas(
    file: &mut File,
    first_table_offset: u64,
    schemas: &SchemaTable,
) -> std::result::Result<(), ImportError> {
    let mut prev_offset: u64 = 0;
    let mut table_offset = first_table_offset;
    while table_offset != 0 {
        if table_offset <= prev_offset {
            return Err(ImportError::InvalidFrame(
                "registry chain pointer is not strictly forward",
            ));
        }

        let Some((tag, payload)) = read_chained_frame(file, table_offset)? else {
            break;
        };
        if tag != TAG_REGISTRY_TABLE {
            return Err(ImportError::InvalidFrame(
                "registry chain pointer to non-registry-table frame",
            ));
        }
        if payload.len() < 8 {
            return Err(ImportError::InvalidFrame("registry table truncated"));
        }
        let slot_bytes = payload.len() - 8;
        if !slot_bytes.is_multiple_of(REGISTRY_SLOT_SIZE as usize) {
            return Err(ImportError::InvalidFrame(
                "registry table payload length not a slot multiple",
            ));
        }
        let next_offset = u64::from_ne_bytes(payload[0..8].try_into().unwrap());

        let slot_count = slot_bytes / REGISTRY_SLOT_SIZE as usize;
        for s in 0..slot_count {
            let off = 8 + s * REGISTRY_SLOT_SIZE as usize;
            let id = u16::from_ne_bytes(payload[off..off + 2].try_into().unwrap());
            let schema_offset = u64::from_ne_bytes(payload[off + 2..off + 10].try_into().unwrap());
            if id == 0 {
                return Err(ImportError::InvalidFrame("registry slot has zero id"));
            }
            load_one_schema(file, id, schema_offset, schemas)?;
        }

        prev_offset = table_offset;
        table_offset = next_offset;
    }
    Ok(())
}

/// Decode the `TAG_SCHEMA_BODY` frame whose payload begins at
/// `schema_offset` and install it under `expected_id`. Validates the
/// frame tag and confirms the embedded `schema.id` matches the slot.
fn load_one_schema(
    file: &mut File,
    expected_id: u16,
    schema_offset: u64,
    schemas: &SchemaTable,
) -> std::result::Result<(), ImportError> {
    file.seek(SeekFrom::Start(schema_offset - FRAME_HEADER_LEN))?;
    let mut frame_hdr = [0u8; FRAME_HEADER_LEN as usize];
    file.read_exact(&mut frame_hdr)?;
    if frame_hdr[0] != TAG_SCHEMA_BODY {
        return Err(ImportError::InvalidFrame(
            "registry slot points to non-schema frame",
        ));
    }
    let length = u32::from_ne_bytes(frame_hdr[1..5].try_into().unwrap()) as usize;
    let mut payload = vec![0u8; length];
    file.read_exact(&mut payload)?;
    let (schema, _consumed): (RecordSchema, usize) =
        bincode::serde::decode_from_slice(&payload, bincode::config::standard())
            .map_err(|e| ImportError::BincodeSchema(e.to_string()))?;
    if schema.id.get() != expected_id {
        return Err(ImportError::InvalidFrame(
            "schema id mismatches registry slot",
        ));
    }
    schemas.install(Box::new(RecordMeta::from_schema(schema)));
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::{Channel, ChannelName};
    use crate::client::connection::Connection;
    use crate::client::export::{Export, Exporter};
    use crate::client::session::{LiveSession, Session};
    use crate::export_format::CONNECTED_FIRST_TABLE_OFFSET;
    use crate::registry::RecordSpec;
    use crate::server::{Server, ServerSettings};
    use crate::transaction::TransactionMut;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use tempfile::tempdir;

    fn pattern(pattern: &str) -> ChannelPattern {
        ChannelPattern::new(pattern).unwrap()
    }

    /// Reads each channel from its oldest retained record, then follows it.
    const PAST_THEN_LIVE: ChannelOptions = ChannelOptions {
        replay: crate::protocol::ReplayMode::PastThenLive,
    };

    /// The texts the channels `session` lists display as.
    fn listed(session: &ImportSession) -> Vec<String> {
        let categories = session.list_channels();
        categories
            .iter()
            .flat_map(ChannelCategory::channel_names)
            .map(|name| name.to_string())
            .collect()
    }

    #[test]
    fn take_short_string_reads_a_length_prefixed_string() {
        let bytes = [&3u16.to_ne_bytes()[..], b"abc", &0u16.to_ne_bytes(), &[9]].concat();
        let mut rest = bytes.as_slice();
        assert_eq!(take_short_string(&mut rest), Some("abc"));
        assert_eq!(take_short_string(&mut rest), Some(""));
        assert_eq!(rest, [9]);
        assert_eq!(take_short_string(&mut rest), None);
        let cut = [&4u16.to_ne_bytes()[..], b"a"].concat();
        assert_eq!(take_short_string(&mut cut.as_slice()), None);
    }

    /// A `TAG_CONNECTED` gives the server's greeting, an empty info as
    /// none, and ignores bytes after it; cut short in it, the frame is
    /// invalid.
    #[test]
    fn parse_connected_ignores_bytes_after_the_greeting() {
        let connected = |info: &str| {
            let mut payload = [&1_000u64.to_ne_bytes()[..], &7u32.to_ne_bytes(), &[0; 8]].concat();
            for field in [2u32, 5, 6] {
                payload.extend_from_slice(&field.to_ne_bytes());
            }
            for text in ["0.6.0", "app", info] {
                payload.extend_from_slice(&(text.len() as u16).to_ne_bytes());
                payload.extend_from_slice(text.as_bytes());
            }
            payload
        };
        let mut payload = connected("some info");
        let greeting = payload.len();
        payload.extend_from_slice(b"a later field");
        let (_, server, first_table_offset, server_info) = parse_connected(&payload).unwrap();
        assert_eq!((server.get(), first_table_offset), (7, 0));
        assert_eq!(
            server_info,
            ServerInfo {
                protocol_major: 2,
                protocol_minor: 5,
                format_version: 6,
                library_version: "0.6.0".into(),
                name: "app".into(),
                info: Some("some info".into()),
            }
        );
        assert_eq!(parse_connected(&connected("")).unwrap().3.info, None);
        assert!(matches!(
            parse_connected(&payload[..greeting - 1]),
            Err(ImportError::InvalidFrame(_))
        ));
    }

    fn boot() -> (tempfile::TempDir, Server, LiveSession) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let conn = Connection::connect(&path, "test-import2", Duration::from_secs(5)).unwrap();
        let live = LiveSession::new(conn).unwrap();
        (dir, server, live)
    }

    fn write_status_txn(server: &Server, xid: u64, code: u16) {
        let record_id = server.record_id("status");
        let mut tx = TransactionMut::new_root(
            Xid::new(xid).unwrap(),
            0,
            server.store().clone(),
            server.query_registry().clone(),
        )
        .unwrap();
        tx.channel_mut()
            .write(record_id, &code.to_ne_bytes())
            .unwrap();
    }

    /// A channel registered under the name `name` displays, with
    /// xid `xid`, holding one record `payload`.
    fn named_channel(server: &Server, name: &str, xid: u64, payload: &[u8]) -> Channel {
        let name = ChannelName::parse(name).unwrap();
        let mut ch = Channel::new(Xid::new(xid).unwrap(), server.store().clone(), None).unwrap();
        ch.write(RecordId::new(1).unwrap(), payload).unwrap();
        ch.register(
            Arc::clone(server.channel_registry()),
            name.category(),
            name.label(),
        )
        .unwrap();
        ch
    }

    /// Drive `session`, which has delivered nothing yet, through the
    /// exporter until either `shutdown` is set or the session is
    /// exhausted. Mirrors the demo-client export loop.
    fn export_session(
        session: &mut dyn Backend,
        source_id: &str,
        path: &Path,
        shutdown: Arc<AtomicBool>,
        tick: Duration,
    ) {
        let file = File::create(path).unwrap();
        let registry = session.schema();
        let channels = session.subscribed_channels();
        let mut exporter = Exporter::new(
            file,
            source_id,
            registry,
            channels,
            session.server(),
            &session.server_info(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        while !shutdown.load(Ordering::Relaxed) && !session.is_exhausted() {
            if let Some(event) = session.poll(Some(tick)).unwrap() {
                event.export(&mut exporter).unwrap();
            }
        }
        exporter.finish().unwrap();
    }

    #[test]
    fn roundtrip_via_export_yields_matching_xids() {
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        live.add_query("*".into(), QueryOptions::default()).unwrap();

        // Drive matches through the exporter.
        write_status_txn(&server, 100, 200);
        write_status_txn(&server, 101, 404);

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_t = Arc::clone(&shutdown);
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            shutdown_t.store(true, Ordering::Relaxed);
        });

        let tmp = tempdir().unwrap();
        let out = tmp.path().join("export.bin");
        export_session(
            &mut live,
            "roundtrip-test",
            &out,
            shutdown,
            Duration::from_millis(50),
        );
        timer.join().unwrap();

        let mut session = ImportSession::open(&out).expect("open import");
        assert_eq!(session.source_id(), "roundtrip-test");
        assert!(session.is_clean(), "exporter flagged clean shutdown");
        let _token = session
            .add_query("*", QueryOptions::default())
            .expect("compile *");

        let mut matched_xids: Vec<u64> = Vec::new();
        while !session.is_exhausted() {
            if let Some(event) = session.poll(None).expect("poll ok")
                && let Event::QueryReady { m, .. } = event
            {
                matched_xids.push(m.xid().get());
            }
        }
        matched_xids.sort_unstable();
        assert_eq!(matched_xids, vec![100, 101]);
    }

    #[test]
    fn import_ignores_the_replay_mode() {
        use crate::protocol::ReplayMode;

        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        live.add_query("*".into(), QueryOptions::default()).unwrap();
        write_status_txn(&server, 100, 200);
        write_status_txn(&server, 101, 404);

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_t = Arc::clone(&shutdown);
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            shutdown_t.store(true, Ordering::Relaxed);
        });
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("export.bin");
        export_session(
            &mut live,
            "replay-mode-test",
            &out,
            shutdown,
            Duration::from_millis(50),
        );
        timer.join().unwrap();

        // Each mode sees every match, and none a marker.
        let mut session = ImportSession::open(&out).expect("open import");
        let ids: Vec<QueryId> = [
            ReplayMode::Live,
            ReplayMode::PastThenLive,
            ReplayMode::PastOnly,
        ]
        .into_iter()
        .map(|replay| {
            session
                .add_query(
                    "*",
                    QueryOptions {
                        replay,
                        ..Default::default()
                    },
                )
                .unwrap()
        })
        .collect();

        let mut events = Vec::new();
        while !session.is_exhausted() {
            if let Some(event) = session.poll(None).expect("poll ok") {
                events.push(event);
            }
        }

        for q in ids {
            let ready = events
                .iter()
                .filter(|e| matches!(e, Event::QueryReady { id, .. } if *id == q))
                .count();
            assert_eq!(ready, 2);
        }
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::PastComplete { .. })),
            "an import reports no PastComplete"
        );
    }

    #[test]
    fn query_added_midfile_sees_the_file_from_there() {
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        live.add_query("*".into(), QueryOptions::default()).unwrap();
        write_status_txn(&server, 100, 200);
        write_status_txn(&server, 101, 404);
        write_status_txn(&server, 102, 500);

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_t = Arc::clone(&shutdown);
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            shutdown_t.store(true, Ordering::Relaxed);
        });
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("export.bin");
        export_session(
            &mut live,
            "midfile-test",
            &out,
            shutdown,
            Duration::from_millis(50),
        );
        timer.join().unwrap();

        let mut session = ImportSession::open(&out).expect("open import");
        let early = session.add_query("*", QueryOptions::default()).unwrap();

        // Added once the first query has seen transaction 100.
        let mut late = None;
        let (mut early_xids, mut late_xids) = (Vec::new(), Vec::new());
        while !session.is_exhausted() {
            let Some(event) = session.poll(None).unwrap() else {
                continue;
            };
            match event {
                Event::QueryReady { id, m, .. } if id == early => {
                    early_xids.push(m.xid().get());
                    if late.is_none() {
                        late = Some(session.add_query("*", QueryOptions::default()).unwrap());
                    }
                }
                Event::QueryReady { m, .. } => late_xids.push(m.xid().get()),
                Event::SourceAdded { .. } | Event::CaptureNote { .. } => {}
                _ => panic!("unexpected event"),
            }
        }

        assert_eq!(early_xids, vec![100, 101, 102]);
        assert_eq!(late_xids, vec![101, 102]);
    }

    #[test]
    fn roundtrip_preserves_transaction_level() {
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        let ctx = QueryOptions {
            with_context: true,
            ..Default::default()
        };
        live.add_query("*".into(), ctx.clone()).unwrap();

        // Root (level 0) with a linked child (level 1).
        {
            let record_id = server.record_id("status");
            let mut root = TransactionMut::new_root(
                Xid::new(100).unwrap(),
                0,
                server.store().clone(),
                server.query_registry().clone(),
            )
            .unwrap();
            root.channel_mut()
                .write(record_id, &200u16.to_ne_bytes())
                .unwrap();
            let mut child = root
                .spawn_child(Xid::new(101).unwrap(), root.level() + 1)
                .unwrap();
            child
                .channel_mut()
                .write(record_id, &404u16.to_ne_bytes())
                .unwrap();
        }

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_t = Arc::clone(&shutdown);
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            shutdown_t.store(true, Ordering::Relaxed);
        });
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("levels.bin");
        export_session(
            &mut live,
            "level-test",
            &out,
            shutdown,
            Duration::from_millis(50),
        );
        timer.join().unwrap();

        let mut session = ImportSession::open(&out).expect("open import");
        session.add_query("*", ctx).expect("compile *");

        // Collect (xid, level) over the imported context tree; with_context
        // walks root + child, so the serialized level must come back intact.
        let mut levels: Vec<(u64, u8)> = Vec::new();
        while !session.is_exhausted() {
            if let Some(event) = session.poll(None).expect("poll ok")
                && let Event::QueryReady { m, .. } = event
            {
                for visit in m.visits() {
                    let pair = (visit.xid().get(), visit.level());
                    if !levels.contains(&pair) {
                        levels.push(pair);
                    }
                }
            }
        }
        levels.sort_unstable();
        assert_eq!(levels, vec![(100, 0), (101, 1)]);
    }

    #[test]
    fn import_to_export_filters_matched_xids_only() {
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        live.add_query("*".into(), QueryOptions::default()).unwrap();
        write_status_txn(&server, 200, 200);
        write_status_txn(&server, 404, 404);

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_t = Arc::clone(&shutdown);
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            shutdown_t.store(true, Ordering::Relaxed);
        });
        let tmp = tempdir().unwrap();
        let file1 = tmp.path().join("capture.bin");
        export_session(
            &mut live,
            "capture",
            &file1,
            shutdown,
            Duration::from_millis(50),
        );
        timer.join().unwrap();

        // Re-export through a query that matches code==404 only.
        let mut session = Session::import(&file1).expect("open file1");
        session
            .add_query("status[code] == 404", QueryOptions::default())
            .expect("compile filter");

        let file2 = tmp.path().join("filtered.bin");
        session
            .export(File::create(&file2).unwrap(), "filtered")
            .unwrap();
        while !session.is_exhausted() {
            session.poll(None).expect("poll ok");
        }
        session.end_export().unwrap();

        // Read the filtered file back and confirm only xid=404 survived.
        let mut filtered = ImportSession::open(&file2).expect("open file2");
        assert_eq!(filtered.source_id(), "filtered");
        assert!(filtered.is_clean(), "filtered file marked clean");
        filtered
            .add_query("*", QueryOptions::default())
            .expect("compile *");

        let mut xids: Vec<u64> = Vec::new();
        while !filtered.is_exhausted() {
            if let Some(event) = filtered.poll(None).expect("poll ok")
                && let Event::QueryReady { m, .. } = event
            {
                xids.push(m.xid().get());
            }
        }
        assert_eq!(xids, vec![404]);
    }

    #[test]
    fn open_rejects_bad_magic() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("bogus.bin");
        std::fs::write(&path, b"\x00".repeat(64)).unwrap();
        match ImportSession::open(&path) {
            Err(ImportError::BadMagic) => {}
            other => panic!("expected BadMagic, got {other:?}"),
        }
    }

    #[test]
    fn open_tells_a_short_file_apart_from_a_short_header() {
        let tmp = tempdir().unwrap();
        let open = |name: &str, bytes: &[u8]| {
            let path = tmp.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            ImportSession::open(&path)
        };

        // Bytes that are not the magic's start: no export.
        assert!(matches!(open("text", b"hello"), Err(ImportError::BadMagic)));
        // Nothing, or the magic's start alone: the header is cut short.
        assert!(matches!(
            open("empty", b""),
            Err(ImportError::HeaderTruncated)
        ));
        assert!(matches!(
            open("magic", &MAGIC[..8]),
            Err(ImportError::HeaderTruncated)
        ));
        // A whole fixed prefix that ends before the source id.
        let mut prefix = Vec::new();
        prefix.extend_from_slice(&MAGIC);
        prefix.extend_from_slice(&MAJOR_VERSION.to_ne_bytes());
        prefix.extend_from_slice(&0u16.to_ne_bytes());
        prefix.extend_from_slice(&ENDIANNESS_SENTINEL.to_ne_bytes());
        prefix.extend_from_slice(&[0u8; 32]);
        assert!(matches!(
            open("prefix", &prefix),
            Err(ImportError::HeaderTruncated)
        ));
    }

    #[test]
    fn session_import_reports_a_bad_file_as_import_and_a_missing_one_as_io() {
        let tmp = tempdir().unwrap();
        let empty = tmp.path().join("empty");
        std::fs::write(&empty, b"").unwrap();

        let Err(err) = Session::import(&empty) else {
            panic!("an empty file imports");
        };
        assert!(
            matches!(err, ClientError::Import(ImportError::HeaderTruncated)),
            "{err:?}"
        );
        assert_eq!(
            crate::ErrorChain(&err).to_string(),
            "Import error: file ends within its header"
        );

        let Err(err) = Session::import(tmp.path().join("missing")) else {
            panic!("a missing file imports");
        };
        assert!(matches!(err, ClientError::Io(_)), "{err:?}");
    }

    #[test]
    fn open_rejects_endian_mismatch() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&MAGIC);
        buf.extend_from_slice(&MAJOR_VERSION.to_ne_bytes());
        buf.extend_from_slice(&0u16.to_ne_bytes()); // minor
        buf.extend_from_slice(&0xDEADBEEFu32.to_ne_bytes()); // bad sentinel
        // Pad out the rest of the 56-byte fixed prefix (clean + reserved +
        // start_ms + first_frame_offset + first_table_offset).
        buf.extend_from_slice(&[0u8; 32]);

        let tmp = tempdir().unwrap();
        let path = tmp.path().join("bad-endian.bin");
        std::fs::write(&path, &buf).unwrap();
        match ImportSession::open(&path) {
            Err(ImportError::EndianMismatch { .. }) => {}
            other => panic!("expected EndianMismatch, got {other:?}"),
        }
    }

    #[test]
    fn open_rejects_unsupported_major() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&MAGIC);
        buf.extend_from_slice(&(MAJOR_VERSION + 1).to_ne_bytes());
        buf.extend_from_slice(&0u16.to_ne_bytes()); // minor
        buf.extend_from_slice(&ENDIANNESS_SENTINEL.to_ne_bytes());
        // Pad out the rest of the 56-byte fixed prefix.
        buf.extend_from_slice(&[0u8; 32]);

        let tmp = tempdir().unwrap();
        let path = tmp.path().join("bad-major.bin");
        std::fs::write(&path, &buf).unwrap();
        match ImportSession::open(&path) {
            Err(ImportError::UnsupportedMajor { found, .. }) => {
                assert_eq!(found, MAJOR_VERSION + 1);
            }
            other => panic!("expected UnsupportedMajor, got {other:?}"),
        }
    }

    #[test]
    fn list_channels_reflects_the_header() {
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("metric").format("%u32:tick"))
            .unwrap();
        let registry = Arc::clone(server.channel_registry());
        let mut ch = Channel::new(
            Xid::new(rand::random()).unwrap(),
            server.store().clone(),
            Some(4),
        )
        .unwrap();
        ch.register(registry, "metrics", None).unwrap();
        std::thread::sleep(Duration::from_millis(50));

        let _ids = live
            .subscribe_channel(&pattern("metrics"), PAST_THEN_LIVE)
            .expect("subscribe");

        let shutdown = Arc::new(AtomicBool::new(true));
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("export-channels.bin");
        export_session(
            &mut live,
            "list-channels-test",
            &out,
            shutdown,
            Duration::from_millis(10),
        );

        let session = ImportSession::open(&out).expect("open");
        assert!(
            session
                .list_channels()
                .iter()
                .any(|c| c.category() == "metrics"),
            "the header should list metrics: {:?}",
            session.list_channels()
        );
    }

    #[test]
    fn subscription_name_ignores_case() {
        let (_dir, server, mut live) = boot();
        let mut ch = Channel::new(
            Xid::new(rand::random()).unwrap(),
            server.store().clone(),
            Some(4),
        )
        .unwrap();
        ch.register(Arc::clone(server.channel_registry()), "Metrics", None)
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        live.subscribe_channel(&pattern("metrics"), PAST_THEN_LIVE)
            .expect("subscribe");

        let shutdown = Arc::new(AtomicBool::new(true));
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("export-case.bin");
        export_session(
            &mut live,
            "case-test",
            &out,
            shutdown,
            Duration::from_millis(10),
        );

        let mut session = ImportSession::open(&out).expect("open");
        session.subscribe_channel(&pattern("METRICS"));
    }

    #[test]
    fn imported_channel_record_carries_xid() {
        // The export format persists each channel's xid,
        // so an imported channel record recovers the real xid (matching
        // the live side) rather than the deferred `None`.
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("metric").format("%u32:tick"))
            .unwrap();
        let registry = Arc::clone(server.channel_registry());
        let chan_xid = Xid::new(4242).unwrap();
        let mut ch = Channel::new(chan_xid, server.store().clone(), Some(4)).unwrap();
        // A record written before subscribing rides the backlog into the
        // export, so the file carries a channel record to re-read.
        ch.write(server.record_id("metric"), &7u32.to_ne_bytes())
            .unwrap();
        ch.register(registry, "metrics", None).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        live.subscribe_channel(&pattern("metrics"), PAST_THEN_LIVE)
            .expect("subscribe");

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_t = Arc::clone(&shutdown);
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            shutdown_t.store(true, Ordering::Relaxed);
        });
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("export-xid.bin");
        export_session(
            &mut live,
            "xid-test",
            &out,
            shutdown,
            Duration::from_millis(10),
        );
        timer.join().unwrap();

        let mut session = ImportSession::open(&out).expect("open");
        session.subscribe_channel(&pattern("metrics"));
        let mut saw = false;
        while !session.is_exhausted() {
            if let Some(Event::ChannelReady { record, .. }) = session.poll(None).unwrap() {
                assert_eq!(record.xid(), chan_xid);
                saw = true;
            }
        }
        assert!(saw, "expected an imported channel record");
    }

    /// An import session reads a file, with no server, and unregisters
    /// its queries and subscriptions: no event names them after.
    #[test]
    fn an_import_session_unregisters_its_sources() {
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        let _ch = named_channel(&server, "metrics", 4242, b"busy");
        std::thread::sleep(Duration::from_millis(50));
        live.add_query("*".into(), QueryOptions::default()).unwrap();
        live.subscribe_channel(&pattern("metrics"), PAST_THEN_LIVE)
            .unwrap();
        write_status_txn(&server, 100, 200);

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_t = Arc::clone(&shutdown);
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            shutdown_t.store(true, Ordering::Relaxed);
        });
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("unregister.bin");
        export_session(
            &mut live,
            "unregister-test",
            &out,
            shutdown,
            Duration::from_millis(10),
        );
        timer.join().unwrap();

        // The file holds a match and a channel record.
        let mut control = Session::import(&out).unwrap();
        control.add_query("*", QueryOptions::default()).unwrap();
        control
            .subscribe_channel(&pattern("metrics"), PAST_THEN_LIVE)
            .unwrap();
        let (mut matched, mut recorded) = (false, false);
        while !control.is_exhausted() {
            match control.poll(None).unwrap() {
                Some(Event::QueryReady { .. }) => matched = true,
                Some(Event::ChannelReady { .. }) => recorded = true,
                _ => {}
            }
        }
        assert!(matched && recorded);

        let mut session = Session::import(&out).unwrap();
        assert!(session.live().is_none());
        assert_eq!(
            session.file().map(ImportSession::source_id),
            Some("unregister-test")
        );
        let query = session.add_query("*", QueryOptions::default()).unwrap();
        let channel = session
            .subscribe_channel(&pattern("metrics"), ChannelOptions::default())
            .unwrap();
        assert!(session.unregister_channel(channel));
        assert!(!session.unregister_channel(channel));
        assert!(session.unregister_query(query));
        assert!(!session.unregister_query(query));
        let mut sources = Vec::new();
        while !session.is_exhausted() {
            match session.poll(None).unwrap() {
                Some(Event::SourceAdded { source, .. }) => {
                    sources.push(format!("added {}", source.id()))
                }
                Some(Event::SourceEnded { source, .. }) => {
                    sources.push(format!("ended {}", source.id()))
                }
                Some(Event::CaptureNote { .. }) | None => {}
                Some(_) => panic!("an event after unregistering"),
            }
        }
        assert_eq!(sources, ["added 1", "added 2", "ended 2", "ended 1"]);
    }

    #[test]
    fn subscription_covers_every_imported_channel_under_its_name() {
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("metric").format("%u32:tick"))
            .unwrap();
        let xids = [Xid::new(4242).unwrap(), Xid::new(4343).unwrap()];
        let mut channels = Vec::new();
        for xid in xids {
            let mut ch = Channel::new(xid, server.store().clone(), Some(4)).unwrap();
            ch.write(server.record_id("metric"), &7u32.to_ne_bytes())
                .unwrap();
            ch.register(Arc::clone(server.channel_registry()), "metrics", None)
                .unwrap();
            channels.push(ch);
        }
        std::thread::sleep(Duration::from_millis(50));
        live.subscribe_channel(&pattern("metrics"), PAST_THEN_LIVE)
            .expect("subscribe");

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_t = Arc::clone(&shutdown);
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            shutdown_t.store(true, Ordering::Relaxed);
        });
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("export-two.bin");
        export_session(
            &mut live,
            "two-test",
            &out,
            shutdown,
            Duration::from_millis(10),
        );
        timer.join().unwrap();

        let mut session = ImportSession::open(&out).expect("open");
        let channel = session.subscribe_channel(&pattern("METRICS()"));
        let mut info = session.channel_info(channel);
        info.sort();
        assert_eq!(info, xids.map(|xid| (xid, 0)));
        let mut seen = Vec::new();
        while !session.is_exhausted() {
            if let Some(Event::ChannelReady { id, record, .. }) = session.poll(None).unwrap() {
                assert_eq!(id, channel);
                seen.push(record.xid());
            }
        }
        seen.sort();
        assert_eq!(seen, xids);
    }

    /// An import knows every channel the file declares from its chain,
    /// wherever it reads: it lists them, and a subscription takes them,
    /// delivering their records with no channel joining or leaving.
    #[test]
    fn an_import_takes_every_channel_the_file_declares() {
        let (_dir, server, mut live) = boot();
        let early = named_channel(&server, "metrics(early)", 1, b"early");
        live.subscribe_channel(&pattern("metrics"), PAST_THEN_LIVE)
            .expect("subscribe");
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("export-membership.bin");
        let mut exporter = Exporter::new(
            File::create(&out).unwrap(),
            "membership-test",
            live.schema(),
            live.subscribed_channels(),
            live.server(),
            &live.server_info(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();

        let late = named_channel(&server, "metrics(late)", 2, b"late");
        let mut export_until = |live: &mut LiveSession, until: fn(&Event) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                assert!(std::time::Instant::now() < deadline, "timed out");
                let Some(event) = live.poll(Some(Duration::from_millis(50))).unwrap() else {
                    continue;
                };
                event.export(&mut exporter).unwrap();
                if until(&event) {
                    break;
                }
            }
        };
        let is_record: fn(&Event) -> bool = |event| matches!(event, Event::ChannelReady { .. });
        export_until(&mut live, is_record);
        export_until(&mut live, is_record);
        drop(early);
        export_until(&mut live, |event| {
            matches!(event, Event::ChannelLeft { .. })
        });
        exporter.finish().unwrap();
        drop(late);

        let mut session = ImportSession::open(&out).expect("open");
        assert_eq!(session.generation(), 1);
        assert_eq!(listed(&session), ["metrics(early)", "metrics(late)"]);
        let id = session.subscribe_channel(&pattern("metrics"));
        assert_eq!(
            session.channel_info(id),
            [(Xid::new(1).unwrap(), 0), (Xid::new(2).unwrap(), 0)]
        );
        let mut seen = Vec::new();
        while !session.is_exhausted() {
            match session.poll(None).unwrap() {
                Some(Event::ChannelReady { record, .. }) => {
                    seen.push(String::from_utf8_lossy(record.data()).into_owned());
                }
                Some(Event::SourceAdded { .. } | Event::CaptureNote { .. }) | None => {}
                Some(_) => panic!("unexpected event"),
            }
        }
        seen.sort();
        assert_eq!(seen, ["early", "late"]);
    }

    #[test]
    fn channel_fast_forward_is_noop_reporting_id_presence() {
        // On an import there is no live edge to skip to, so
        // `channel_fast_forward` only reports whether the id is known;
        // it never suppresses the file's channel records.
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("metric").format("%u32:tick"))
            .unwrap();
        let registry = Arc::clone(server.channel_registry());
        let mut ch = Channel::new(
            Xid::new(rand::random()).unwrap(),
            server.store().clone(),
            Some(4),
        )
        .unwrap();
        ch.register(registry, "metrics", None).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        live.subscribe_channel(&pattern("metrics"), PAST_THEN_LIVE)
            .expect("subscribe");

        let shutdown = Arc::new(AtomicBool::new(true));
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("export-ff.bin");
        export_session(
            &mut live,
            "ff-test",
            &out,
            shutdown,
            Duration::from_millis(10),
        );

        let mut session = ImportSession::open(&out).expect("open");
        let channel = session.subscribe_channel(&pattern("metrics"));
        assert!(
            session.channel_fast_forward(channel),
            "a registered id reports true"
        );
        assert!(
            !session.channel_fast_forward(ChannelId::from_raw(9999)),
            "an unknown id reports false"
        );
    }

    #[test]
    fn schemas_visible_via_record_store() {
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        live.add_query("*".into(), QueryOptions::default()).unwrap();

        let shutdown = Arc::new(AtomicBool::new(true));
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("export.bin");
        export_session(
            &mut live,
            "schema-test",
            &out,
            shutdown,
            Duration::from_millis(10),
        );

        let session = ImportSession::open(&out).expect("open");
        let store = &session.store;
        let status_meta = store
            .record_types()
            .into_iter()
            .find(|m| m.schema.name == "status");
        assert!(status_meta.is_some(), "status schema should be visible");
        assert_eq!(status_meta.unwrap().schema.id, server.record_id("status"));
    }

    #[test]
    fn truncated_file_stops_gracefully() {
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        live.add_query("*".into(), QueryOptions::default()).unwrap();
        write_status_txn(&server, 7, 200);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_t = Arc::clone(&shutdown);
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            shutdown_t.store(true, Ordering::Relaxed);
        });

        let tmp = tempdir().unwrap();
        let out = tmp.path().join("truncated.bin");
        export_session(
            &mut live,
            "trunc-test",
            &out,
            shutdown,
            Duration::from_millis(50),
        );
        timer.join().unwrap();

        // Chop the last 8 bytes (covers END + clean flag patch worst case).
        let len = std::fs::metadata(&out).unwrap().len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&out)
            .unwrap()
            .set_len(len.saturating_sub(8))
            .unwrap();

        let mut session = ImportSession::open(&out).expect("open");
        session
            .add_query("*", QueryOptions::default())
            .expect("compile *");

        while !session.is_exhausted() {
            let _ = session.poll(None).expect("poll ok");
        }
        assert!(
            session.was_truncated(),
            "truncated file should set was_truncated"
        );
    }

    #[test]
    fn subscription_matching_nothing_is_kept_and_a_bad_pattern_refused() {
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();

        live.add_query("*".into(), QueryOptions::default()).unwrap();
        let shutdown = Arc::new(AtomicBool::new(true));
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("export.bin");
        export_session(
            &mut live,
            "unknown-chan-test",
            &out,
            shutdown,
            Duration::from_millis(10),
        );

        let mut session = ImportSession::open(&out).expect("open");
        let id = session.subscribe_channel(&pattern("nope"));
        assert!(session.channel_fast_forward(id));
        assert!(session.channel_info(id).is_empty());
        while !session.is_exhausted() {
            if let Some(event) = session.poll(None).unwrap() {
                assert!(
                    !matches!(event, Event::ChannelJoined { .. }),
                    "nothing matches `nope`"
                );
            }
        }
    }

    /// Empty-schema happy path: with no schemas to publish, the
    /// exporter must leave the first part's `first_table_offset` field
    /// at zero and emit no `TAG_REGISTRY_TABLE` frame. The importer must
    /// open the file without walking any chain.
    #[test]
    fn empty_schema_skips_chain_walk() {
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("empty-schema.bin");

        // Build an exporter against an EmptySchema; finish immediately.
        struct EmptySchema;
        impl SchemaRegistry for EmptySchema {
            fn refresh(&self) {}
            fn highest_record_id(&self) -> u16 {
                0
            }
            fn record_types(&self) -> Vec<&RecordMeta> {
                Vec::new()
            }
            fn record_type_by_id(&self, _: RecordId) -> Option<&RecordMeta> {
                None
            }
        }
        let registry: Rc<dyn SchemaRegistry> = Rc::new(EmptySchema);
        let file = File::create(&out).unwrap();
        let exporter = Exporter::new(
            file,
            "empty-test",
            registry,
            SubscribedChannels::default(),
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        exporter.finish().unwrap();

        // Read the first part's TAG_CONNECTED and confirm first_table_offset == 0.
        let bytes = std::fs::read(&out).unwrap();
        let first_table_offset = read_first_table_offset(&bytes);
        assert_eq!(
            first_table_offset, 0,
            "empty registry must leave first_table_offset zero"
        );

        // Walk the body; assert no TAG_REGISTRY_TABLE frame is present.
        let first_frame_offset = u64::from_ne_bytes(bytes[40..48].try_into().unwrap()) as usize;
        let mut cur = first_frame_offset;
        while cur < bytes.len() {
            let tag = bytes[cur];
            let len = u32::from_ne_bytes(bytes[cur + 1..cur + 5].try_into().unwrap()) as usize;
            assert_ne!(tag, TAG_REGISTRY_TABLE, "no registry-table frame expected");
            if tag == TAG_END {
                break;
            }
            cur += FRAME_HEADER_LEN as usize + len;
        }

        // Importer opens cleanly.
        let session = ImportSession::open(&out).expect("open empty-schema file");
        assert_eq!(session.source_id(), "empty-test");
        assert!(session.is_clean());
        assert_eq!(session.store.record_types().len(), 0);
    }

    #[test]
    fn schema_table_hides_phantoms_from_enumeration() {
        // A phantom installed for an unknown id resolves by that id, so
        // the record renders, but it is not a declared type and stays out
        // of `record_types()`.
        let table = SchemaTable::new();
        let id = RecordId::new(7).unwrap();
        let meta = table.resolve_meta(id);
        assert!(meta.is_phantom());
        assert!(table.record_meta(id).is_some_and(|m| m.is_phantom()));
        assert!(table.record_types().is_empty());
    }

    #[test]
    fn schema_table_enumerates_up_to_the_highest_id() {
        let table = SchemaTable::new();
        for id in [3, u16::MAX] {
            table.install(Box::new(RecordMeta::from_schema(
                crate::protocol::RecordSchema {
                    id: RecordId::new(id).unwrap(),
                    name: format!("t{id}"),
                    doc: None,
                    format: None,
                    fields: Vec::new(),
                    display: None,
                    display_segments: vec![crate::protocol::DisplaySegment::RawHex],
                    once: false,
                    unlisted: false,
                    internal: false,
                },
            )));
        }
        table.resolve_meta(RecordId::new(9).unwrap());
        let ids: Vec<u16> = table.record_types().iter().map(|m| m.id().get()).collect();
        assert_eq!(ids, [3, u16::MAX]);
    }

    /// Two-batch chain: register one schema before construction, then
    /// register a second schema mid-stream so a second
    /// `sync_schemas` call writes another table. The importer's eager
    /// chain walk must surface both schemas.
    #[test]
    fn two_batch_chain_loads_both_schemas() {
        let (_dir, server, mut live) = boot();
        // Pre-construction schema.
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        live.add_query("*".into(), QueryOptions::default()).unwrap();

        // Open the exporter (sync 1 writes a one-slot table for `status`).
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("two-batch.bin");
        let file = File::create(&out).unwrap();
        let registry = live.schema();
        let channels = live.subscribed_channels();
        let mut exporter = Exporter::new(
            file,
            "two-batch",
            registry,
            channels,
            live.server(),
            &live.server_info(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();

        // Mid-stream: register a second schema, then write a transaction
        // using one of the known record ids so sync_schemas runs and
        // emits the second batch.
        server
            .record_registry()
            .register(RecordSpec::new("latency").format("%u32:us"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        write_status_txn(&server, 7, 200);

        let deadline = std::time::Instant::now() + Duration::from_millis(400);
        while std::time::Instant::now() < deadline {
            if let Some(event) = live.poll(Some(Duration::from_millis(50))).unwrap() {
                event.export(&mut exporter).unwrap();
                if matches!(event, Event::QueryReady { .. }) {
                    break;
                }
            }
        }
        exporter.finish().unwrap();

        // Inspect the on-disk chain: header points at the first table,
        // which points at a second table whose offset is greater.
        let bytes = std::fs::read(&out).unwrap();
        let first_table_offset = read_first_table_offset(&bytes) as usize;
        assert!(first_table_offset > 0, "first table must be present");
        assert_eq!(bytes[first_table_offset], TAG_REGISTRY_TABLE);
        let payload_start = first_table_offset + FRAME_HEADER_LEN as usize;
        let next_table_offset =
            u64::from_ne_bytes(bytes[payload_start..payload_start + 8].try_into().unwrap())
                as usize;
        assert!(
            next_table_offset > first_table_offset,
            "chain must be strictly forward (got {next_table_offset} after {first_table_offset})"
        );
        assert_eq!(bytes[next_table_offset], TAG_REGISTRY_TABLE);

        // Importer surfaces both schemas.
        let session = ImportSession::open(&out).expect("open two-batch file");
        let names: Vec<&str> = session
            .store
            .record_types()
            .into_iter()
            .map(|m| m.schema.name.as_str())
            .collect();
        assert!(names.contains(&"status"));
        assert!(names.contains(&"latency"));
    }

    /// A backward chain pointer must be rejected as InvalidFrame.
    /// Forge by patching a real file's `next_table_offset` to a value
    /// smaller than the table's own offset.
    #[test]
    fn open_rejects_backward_chain_pointer() {
        let out = make_simple_export("backward");
        let bytes = std::fs::read(&out).unwrap();
        let first_table_offset = read_first_table_offset(&bytes) as usize;
        assert!(first_table_offset > 0);
        let next_field = first_table_offset + FRAME_HEADER_LEN as usize;
        // Overwrite next_table_offset with a value <= first_table_offset.
        // first_table_offset itself is the easiest "<=" sentinel.
        let mut corrupted = bytes;
        corrupted[next_field..next_field + 8]
            .copy_from_slice(&(first_table_offset as u64).to_ne_bytes());
        std::fs::write(&out, &corrupted).unwrap();

        match ImportSession::open(&out) {
            Err(ImportError::InvalidFrame(msg)) => {
                assert!(msg.contains("strictly forward"), "unexpected msg: {msg}");
            }
            other => panic!("expected InvalidFrame, got {other:?}"),
        }
    }

    /// A chain pointer that lands on a non-registry-table frame must
    /// be rejected. Forge by retargeting first_table_offset to the
    /// END frame's offset.
    #[test]
    fn open_rejects_wrong_tag_at_chain_pointer() {
        let out = make_simple_export("wrong-tag");
        let mut bytes = std::fs::read(&out).unwrap();
        // Find an END frame by scanning the body forward from body_start.
        let first_frame_offset = u64::from_ne_bytes(bytes[40..48].try_into().unwrap()) as usize;
        let mut end_offset = None;
        let mut cur = first_frame_offset;
        while cur < bytes.len() {
            let tag = bytes[cur];
            let len = u32::from_ne_bytes(bytes[cur + 1..cur + 5].try_into().unwrap()) as usize;
            if tag == TAG_END {
                end_offset = Some(cur);
                break;
            }
            cur += FRAME_HEADER_LEN as usize + len;
        }
        let end_offset = end_offset.expect("END frame present");
        let field = first_table_field(&bytes);
        bytes[field..field + 8].copy_from_slice(&(end_offset as u64).to_ne_bytes());
        std::fs::write(&out, &bytes).unwrap();

        match ImportSession::open(&out) {
            Err(ImportError::InvalidFrame(msg)) => {
                assert!(msg.contains("non-registry-table"), "unexpected msg: {msg}");
            }
            other => panic!("expected InvalidFrame, got {other:?}"),
        }
    }

    /// A body must start with the first part's `TAG_CONNECTED`.
    #[test]
    fn open_rejects_a_body_not_starting_a_part() {
        let out = make_simple_export("no-part");
        let mut bytes = std::fs::read(&out).unwrap();
        let body_start = u64::from_ne_bytes(bytes[40..48].try_into().unwrap()) as usize;
        bytes[body_start] = TAG_END;
        std::fs::write(&out, &bytes).unwrap();

        match ImportSession::open(&out) {
            Err(ImportError::InvalidFrame(msg)) => {
                assert!(msg.contains("TAG_CONNECTED"), "unexpected msg: {msg}");
            }
            other => panic!("expected InvalidFrame, got {other:?}"),
        }
    }

    /// A `TAG_CONNECTED` must follow a `TAG_DISCONNECTED`. Forge by
    /// repeating the first part's ahead of the END frame.
    #[test]
    fn a_part_starting_without_a_disconnect_is_refused() {
        let out = make_simple_export("no-disconnect");
        let bytes = std::fs::read(&out).unwrap();
        let body_start = u64::from_ne_bytes(bytes[40..48].try_into().unwrap()) as usize;
        let len = u32::from_ne_bytes(bytes[body_start + 1..body_start + 5].try_into().unwrap());
        let connected = &bytes[body_start..body_start + FRAME_HEADER_LEN as usize + len as usize];
        let end = bytes.len() - FRAME_HEADER_LEN as usize;
        assert_eq!(bytes[end], TAG_END);
        std::fs::write(&out, [&bytes[..end], connected, &bytes[end..]].concat()).unwrap();

        let mut session = ImportSession::open(&out).expect("open");
        let error = loop {
            match session.poll_next_event() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("read to the end"),
                Err(error) => break error,
            }
        };
        assert!(
            matches!(error, ImportError::InvalidFrame(msg) if msg.contains("without a TAG_DISCONNECTED")),
            "unexpected error: {error:?}"
        );
    }

    /// A slot whose `id` field is zero must be rejected.
    #[test]
    fn open_rejects_zero_id_slot() {
        let out = make_simple_export("zero-id");
        let mut bytes = std::fs::read(&out).unwrap();
        let first_table_offset = read_first_table_offset(&bytes) as usize;
        // Slot 0 starts at payload_start + 8 (skipping next_table_offset).
        let slot0_off = first_table_offset + FRAME_HEADER_LEN as usize + 8;
        bytes[slot0_off..slot0_off + 2].copy_from_slice(&0u16.to_ne_bytes());
        std::fs::write(&out, &bytes).unwrap();

        match ImportSession::open(&out) {
            Err(ImportError::InvalidFrame(msg)) => {
                assert!(msg.contains("zero id"), "unexpected msg: {msg}");
            }
            other => panic!("expected InvalidFrame, got {other:?}"),
        }
    }

    /// The offset of the first part's `first_table_offset` field.
    fn first_table_field(bytes: &[u8]) -> usize {
        let body_start = u64::from_ne_bytes(bytes[40..48].try_into().unwrap()) as usize;
        assert_eq!(bytes[body_start], TAG_CONNECTED, "the body starts a part");
        body_start + FRAME_HEADER_LEN as usize + CONNECTED_FIRST_TABLE_OFFSET as usize
    }

    fn read_first_table_offset(bytes: &[u8]) -> u64 {
        let field = first_table_field(bytes);
        u64::from_ne_bytes(bytes[field..field + 8].try_into().unwrap())
    }

    /// Boots a live session with a single `status` schema, exports a
    /// brief session to `<tmp>/<label>.bin`, and returns the path.
    /// Used by the malformed-chain forging tests.
    fn make_simple_export(label: &str) -> std::path::PathBuf {
        let (_dir, server, mut live) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        live.add_query("*".into(), QueryOptions::default()).unwrap();

        let shutdown = Arc::new(AtomicBool::new(true));
        let tmp = tempdir().unwrap();
        // Persist into a path the caller can keep using after this
        // function returns. tempdir is otherwise dropped immediately.
        let dest = std::env::temp_dir().join(format!("rusty-vessel-test-{label}.bin"));
        let stage = tmp.path().join("stage.bin");
        export_session(
            &mut live,
            label,
            &stage,
            shutdown,
            Duration::from_millis(10),
        );
        std::fs::copy(&stage, &dest).unwrap();
        dest
    }
}
