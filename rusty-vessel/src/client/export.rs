// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Streaming binary exporter.
//!
//! Stateful sink that a [`Session`](crate::client::Session) writes the
//! events it delivers to, one at a time, as self-sufficient binary
//! frames, through `event.export(&mut exporter)`.
//!
//! Construction writes the file header, with the source's channel
//! subscriptions; each subsequent event-export call checks the schema's
//! highest record id and dumps any newly-registered schemas before
//! writing the data frame. [`Exporter::finish`] writes
//! the END frame and patches the header's clean-shutdown byte.
//!
//! ## Byte order
//!
//! All multi-byte integers are written in **native** byte order, matching
//! the records embedded inside each transaction. The fixed
//! `endianness_sentinel` in the header is the canary that lets an
//! importer detect a mismatched-arch file at open time.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use crate::channel::ChannelName;
use crate::client::channel::ChannelRecord;
use crate::client::connection::ServerInfo;
use crate::client::connector::ConnectorState;
use crate::client::error::DisconnectInfo;
use crate::client::query::Match;
use crate::client::session::{
    CaptureNote, CaptureSource, CaptureStart, Event, SourceKind, SubscribedChannels,
};
use crate::export_format::{
    CONNECTED_FIRST_TABLE_OFFSET, ENDIANNESS_SENTINEL, FLAG_ENDS_CHAIN, FLAG_STARTS_CHAIN,
    FRAME_HEADER_LEN, MAGIC, MAJOR_VERSION, MINOR_VERSION, REGISTRY_SLOT_SIZE,
    SOURCE_CONTEXT_QUERY, SOURCE_QUERY, SOURCE_SUBSCRIPTION, SOURCE_VIEW, TAG_CAPTURE_ENDED,
    TAG_CAPTURE_SOURCE, TAG_CHANNEL, TAG_CHANNEL_RECORD, TAG_CONNECTED, TAG_DISCONNECTED,
    TAG_DROPPED, TAG_END, TAG_REGISTRY_TABLE, TAG_SCHEMA_BODY, TAG_TXN_TREE, TAG_WAITING,
    WAITING_CLOSED, WAITING_NO_SOCKET, WAITING_NOT_LISTENING, WAITING_QUEUE_FULL, WAITING_QUEUED,
};
use crate::node::{Chain, NodeView, RefKindMarker, StoreView, Tree};
use crate::protocol::ServerId;
use crate::registry::SchemaRegistry;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy)]
pub struct ExportStats {
    pub bytes_written: u64,
    pub txn_trees: u64,
    pub channel_records: u64,
    pub schemas_written: u64,
}

/// Why writing an export failed.
#[derive(Debug)]
pub enum ExportError {
    Io(io::Error),
    Bincode(String),
    /// An export-format precondition was violated, e.g. a string too
    /// long for its length prefix.
    Format(String),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io: {e}"),
            Self::Bincode(e) => write!(f, "bincode: {e}"),
            Self::Format(e) => write!(f, "format: {e}"),
        }
    }
}

impl std::error::Error for ExportError {}

impl From<io::Error> for ExportError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

pub type ExportResult<T> = Result<T, ExportError>;

/// The writer a [`Session`](crate::client::Session) exports to, boxed.
pub(crate) trait WriteSeek: Write + Seek {}

impl<T: Write + Seek> WriteSeek for T {}

// ---------------------------------------------------------------------------
// Export trait
// ---------------------------------------------------------------------------

/// Per-event sink trait implemented by every exportable client event
/// payload. Symmetric with [`crate::render::Render`]; the session
/// dispatches through `event.export(&mut exporter)`.
pub trait Export {
    fn export<W: Write + Seek>(&self, e: &mut Exporter<W>) -> ExportResult<()>;
}

impl Export for Match {
    fn export<W: Write + Seek>(&self, e: &mut Exporter<W>) -> ExportResult<()> {
        e.sync_schemas()?;
        e.write_txn_tree(self.as_view(), self.context())
    }
}

impl Export for ChannelRecord {
    fn export<W: Write + Seek>(&self, e: &mut Exporter<W>) -> ExportResult<()> {
        // A channel view opened at a node has no name, and the file no
        // place for its records.
        let Some(name) = self.name() else {
            return Ok(());
        };
        let xid = self.xid().get();
        e.sync_schemas()?;
        e.write_channel_record(name, xid, self.level(), &self.as_record())
    }
}

impl Export for Event {
    /// Dispatch on the variant. `Disconnected` is written as the end of
    /// a server's part, `Reconnected` as the start of the next,
    /// `Waiting` between the two, `SourceAdded`, `SourceEnded` and
    /// `Dropped` as notes with the file's generation, but for a channel
    /// view opened at a node, and a `CaptureNote` as the note it is,
    /// with its generation. `QueryError`, `ChannelJoined`,
    /// `ChannelLeft`, `ChannelEnded`, `PastComplete` and `SchemaChanged`
    /// are skipped, as are the records of a channel view opened at a
    /// node: they are live-transport / session-lifecycle metadata, not
    /// stream data - importers replay the captured records, not the
    /// session that produced them.
    fn export<W: Write + Seek>(&self, e: &mut Exporter<W>) -> ExportResult<()> {
        match self {
            Event::QueryReady { m, .. } => m.export(e),
            Event::ChannelReady { record, .. } => record.export(e),
            Event::Dropped { id, count, time } => e.drop_note(*time, e.generation, id.id(), *count),
            Event::QueryError { .. }
            | Event::ChannelJoined { .. }
            | Event::ChannelLeft { .. }
            | Event::ChannelEnded { .. }
            | Event::PastComplete { .. }
            | Event::SchemaChanged { .. } => Ok(()),
            Event::Disconnected { info, time } => e.disconnect(info, *time),
            Event::Reconnected {
                server,
                server_info,
                schema,
                time,
            } => e.reconnect(*server, server_info, Rc::clone(schema), *time),
            Event::Waiting { state, time } => e.waiting(*state, *time),
            Event::SourceAdded { source, time } => match source.capture() {
                Some(capture) => e.add_source(*time, e.generation, &capture),
                None => Ok(()),
            },
            Event::SourceEnded { source, time } => match source.capture() {
                Some(_) => e.end_source(*time, e.generation, source.id()),
                None => Ok(()),
            },
            Event::CaptureNote {
                generation,
                time,
                note,
            } => match note {
                CaptureNote::SourceAdded(source) => e.add_source(*time, *generation, source),
                CaptureNote::SourceEnded(source) => e.end_source(*time, *generation, source.id),
                CaptureNote::Dropped { query, count } => {
                    e.drop_note(*time, *generation, query.id, *count)
                }
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Exporter
// ---------------------------------------------------------------------------

/// Streaming binary exporter. Consumes events one at a time via the
/// [`Export`] trait, tracking the source's schema and emitting
/// `SCHEMA_BODY` frames as it grows.
///
/// Construction writes the file header, which records the capture's
/// generation and the channels the session holds at that moment, then
/// starts the first server's part with its schema and the capture's
/// sources. A later channel is declared ahead of its first record, once
/// for the file.
/// [`Event::Disconnected`] ends the part, and [`Event::Reconnected`]
/// starts the next, with tables of its own.
///
/// On [`Exporter::finish`], a final schema sync runs to capture any
/// late registrations, an END frame is written, the clean-shutdown
/// byte in the header is patched to 1, and the buffer is flushed.
pub struct Exporter<W: Write + Seek> {
    writer: PositionWriter<W>,
    schema: Rc<dyn SchemaRegistry>,
    schemas_emitted: HashSet<u16>,
    last_seen_high: Option<u16>,
    /// The file's channels, by xid: the name and file id of each.
    channels: HashMap<u64, Vec<(ChannelName, u32)>>,
    /// The id the next channel declared gets; ids are never reused.
    next_channel_id: u32,
    /// File offset of the u64 slot the next declaration's offset is
    /// written to: the header's `first_channel_offset`, then each
    /// declaration's `next_channel_offset`.
    next_channel_link_offset: u64,
    stats: ExportStats,
    header_layout: HeaderLayout,
    /// File offset of the u64 slot where the *next* registry-table
    /// frame's start offset must be written. Set to the part's
    /// `TAG_CONNECTED` `first_table_offset` field as each part starts;
    /// reassigned to the previous table's `next_table_offset` field
    /// every time a new table is emitted. The exporter chains tables by
    /// patching this slot.
    next_chain_link_offset: u64,
    /// The current part has ended with a `TAG_DISCONNECTED`.
    disconnected: bool,
    /// The generation the file records its own sources as.
    generation: u16,
}

impl<W: Write + Seek> Exporter<W> {
    /// Open a new exporter over `writer`. Anchors at byte 0 of the
    /// writer (ignoring any prior cursor position), writes the header
    /// using `source_id`, `subscribed` and `capture`'s generation, and
    /// starts the part of `server`, which said `server_info` in its
    /// greeting and whose schema is `schema`, with `capture`'s sources.
    /// A session that delivered `disconnect` already gets the file's
    /// part ended at once, so every later part follows a disconnect.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        writer: W,
        source_id: &str,
        schema: Rc<dyn SchemaRegistry>,
        subscribed: SubscribedChannels,
        server: ServerId,
        server_info: &ServerInfo,
        disconnect: Option<(DisconnectInfo, SystemTime)>,
        capture: CaptureStart,
    ) -> ExportResult<Self> {
        let mut writer = PositionWriter::new(writer);
        writer.seek(SeekFrom::Start(0))?;

        let mut channels: HashMap<u64, Vec<(ChannelName, u32)>> = HashMap::new();
        let mut start_channels = Vec::new();
        let mut next_channel_id = 1;
        for (name, xid, level) in subscribed.channels {
            let held = channels.entry(xid.get()).or_default();
            if held.iter().all(|(held, _)| *held != name) {
                held.push((name.clone(), next_channel_id));
                start_channels.push((next_channel_id, name, xid.get(), level));
                next_channel_id += 1;
            }
        }
        let header_layout =
            write_header(&mut writer, source_id, capture.generation, &start_channels)?;

        let mut exporter = Self {
            writer,
            schema,
            schemas_emitted: HashSet::new(),
            last_seen_high: None,
            channels,
            next_channel_id,
            next_channel_link_offset: header_layout.first_channel_link_offset,
            stats: ExportStats::default(),
            header_layout,
            next_chain_link_offset: 0,
            disconnected: false,
            generation: capture.generation,
        };
        exporter.connect(server, server_info, SystemTime::now())?;
        for (generation, time, source) in &capture.sources {
            exporter.add_source(*time, *generation, source)?;
        }
        if let Some((info, time)) = disconnect {
            exporter.disconnect(&info, time)?;
        }
        Ok(exporter)
    }

    /// Start the part of `server`, which said `server_info` in its
    /// greeting, at `time` with a `TAG_CONNECTED` frame, which roots the
    /// part's registry tables, and write `self.schema`.
    fn connect(
        &mut self,
        server: ServerId,
        server_info: &ServerInfo,
        time: SystemTime,
    ) -> ExportResult<()> {
        let frame_offset = self.writer.position();
        let mut payload: Vec<u8> = Vec::with_capacity(8 + 4 + 8 + 3 * 4 + 3 * 2);
        payload.extend_from_slice(&timestamp_ms(time).to_ne_bytes());
        payload.extend_from_slice(&server.get().to_ne_bytes());
        payload.extend_from_slice(&0u64.to_ne_bytes());
        payload.extend_from_slice(&server_info.protocol_major.to_ne_bytes());
        payload.extend_from_slice(&server_info.protocol_minor.to_ne_bytes());
        payload.extend_from_slice(&server_info.format_version.to_ne_bytes());
        push_short_string(&mut payload, &server_info.library_version)?;
        push_short_string(&mut payload, &server_info.name)?;
        push_short_string(
            &mut payload,
            server_info.info.as_deref().unwrap_or_default(),
        )?;
        write_frame(&mut self.writer, TAG_CONNECTED, &payload)?;
        self.next_chain_link_offset =
            frame_offset + FRAME_HEADER_LEN + CONNECTED_FIRST_TABLE_OFFSET;
        self.disconnected = false;
        self.schemas_emitted.clear();
        self.last_seen_high = None;
        self.sync_schemas()
    }

    /// End the current part with a `TAG_DISCONNECTED` frame for `info`,
    /// found at `time`.
    fn disconnect(&mut self, info: &DisconnectInfo, time: SystemTime) -> ExportResult<()> {
        let message = info.message.as_deref().unwrap_or_default();
        let mut payload: Vec<u8> = Vec::with_capacity(8 + 1 + 2 + message.len());
        payload.extend_from_slice(&timestamp_ms(time).to_ne_bytes());
        payload.push(info.reason as u8);
        push_short_string(&mut payload, message)?;
        write_frame(&mut self.writer, TAG_DISCONNECTED, &payload)?;
        self.disconnected = true;
        Ok(())
    }

    /// Start the part of `server`, reached at `time`, which said
    /// `server_info` in its greeting and whose schema is `schema`, after
    /// the current one ended.
    fn reconnect(
        &mut self,
        server: ServerId,
        server_info: &ServerInfo,
        schema: Rc<dyn SchemaRegistry>,
        time: SystemTime,
    ) -> ExportResult<()> {
        if !self.disconnected {
            return Err(ExportError::Format(
                "a reconnect while the part's server is connected".into(),
            ));
        }
        self.schema = schema;
        self.connect(server, server_info, time)
    }

    /// Write the session waiting for the next server in `state` from
    /// `time`, between the parts.
    fn waiting(&mut self, state: ConnectorState, time: SystemTime) -> ExportResult<()> {
        if !self.disconnected {
            return Err(ExportError::Format(
                "waiting while the part's server is connected".into(),
            ));
        }
        let state = match state {
            ConnectorState::NoSocket => WAITING_NO_SOCKET,
            ConnectorState::NotListening => WAITING_NOT_LISTENING,
            ConnectorState::QueueFull => WAITING_QUEUE_FULL,
            ConnectorState::Queued => WAITING_QUEUED,
            ConnectorState::Closed => WAITING_CLOSED,
            ConnectorState::Idle => {
                return Err(ExportError::Format(
                    "waiting with no attempt under way".into(),
                ));
            }
        };
        let mut body: Vec<u8> = Vec::with_capacity(8 + 1);
        body.extend_from_slice(&timestamp_ms(time).to_ne_bytes());
        body.push(state);
        write_frame(&mut self.writer, TAG_WAITING, &body)
    }

    /// Write `source` joining the capture at `time`, as `generation`
    /// recorded it.
    fn add_source(
        &mut self,
        time: SystemTime,
        generation: u16,
        source: &CaptureSource,
    ) -> ExportResult<()> {
        let kind = match source.kind {
            SourceKind::Query {
                with_context: false,
            } => SOURCE_QUERY,
            SourceKind::Query { with_context: true } => SOURCE_CONTEXT_QUERY,
            SourceKind::Subscription => SOURCE_SUBSCRIPTION,
            SourceKind::View => SOURCE_VIEW,
        };
        let mut body: Vec<u8> = Vec::with_capacity(8 + 2 + 8 + 1 + 2 + source.text.len());
        body.extend_from_slice(&timestamp_ms(time).to_ne_bytes());
        body.extend_from_slice(&generation.to_ne_bytes());
        body.extend_from_slice(&source.id.to_ne_bytes());
        body.push(kind);
        push_short_string(&mut body, &source.text)?;
        write_frame(&mut self.writer, TAG_CAPTURE_SOURCE, &body)
    }

    /// Write the source `id` of `generation` leaving the capture at
    /// `time`.
    fn end_source(&mut self, time: SystemTime, generation: u16, id: u64) -> ExportResult<()> {
        let mut body: Vec<u8> = Vec::with_capacity(8 + 2 + 8);
        body.extend_from_slice(&timestamp_ms(time).to_ne_bytes());
        body.extend_from_slice(&generation.to_ne_bytes());
        body.extend_from_slice(&id.to_ne_bytes());
        write_frame(&mut self.writer, TAG_CAPTURE_ENDED, &body)
    }

    /// Write the query `id` of `generation` losing `count` matches at
    /// `time`.
    fn drop_note(
        &mut self,
        time: SystemTime,
        generation: u16,
        id: u64,
        count: u64,
    ) -> ExportResult<()> {
        let mut body: Vec<u8> = Vec::with_capacity(8 + 2 + 8 + 8);
        body.extend_from_slice(&timestamp_ms(time).to_ne_bytes());
        body.extend_from_slice(&generation.to_ne_bytes());
        body.extend_from_slice(&id.to_ne_bytes());
        body.extend_from_slice(&count.to_ne_bytes());
        write_frame(&mut self.writer, TAG_DROPPED, &body)
    }

    /// Generation check + write any new schemas. Called automatically
    /// at the start of every [`Export::export`] dispatch.
    ///
    /// New schemas are emitted as a batch: each becomes a
    /// `TAG_SCHEMA_BODY` frame, then one `TAG_REGISTRY_TABLE` frame
    /// chains them in via slots. The chain is patched in place by
    /// writing this new table's offset into `next_chain_link_offset`.
    fn sync_schemas(&mut self) -> ExportResult<()> {
        if self.disconnected {
            // A part's tables stay within it.
            return Ok(());
        }
        self.schema.refresh();
        let high = self.schema.highest_record_id();
        if self.last_seen_high == Some(high) {
            return Ok(());
        }
        let metas = self.schema.record_types();
        let mut batch: Vec<(u16, u64)> = Vec::new();
        for meta in metas {
            let id = meta.id().get();
            if !self.schemas_emitted.insert(id) {
                continue;
            }
            let schema_bytes =
                bincode::serde::encode_to_vec(&meta.schema, bincode::config::standard())
                    .map_err(|e| ExportError::Bincode(e.to_string()))?;
            let frame_offset = self.writer.position();
            write_frame(&mut self.writer, TAG_SCHEMA_BODY, &schema_bytes)?;
            let payload_offset = frame_offset + FRAME_HEADER_LEN;
            batch.push((id, payload_offset));
            self.stats.schemas_written += 1;
        }
        if !batch.is_empty() {
            self.append_registry_table(&batch)?;
        }
        self.last_seen_high = Some(high);
        Ok(())
    }

    /// Emit one `TAG_REGISTRY_TABLE` frame covering `slots`, chain it in
    /// via `next_chain_link_offset`, and advance the chain link to this
    /// new table's `next_table_offset` field.
    fn append_registry_table(&mut self, slots: &[(u16, u64)]) -> ExportResult<()> {
        let table_frame_offset = self.writer.position();
        let payload_len = 8 + slots.len() as u64 * REGISTRY_SLOT_SIZE;
        let mut payload: Vec<u8> = Vec::with_capacity(payload_len as usize);
        // next_table_offset: 0 (this is currently the tail of the chain).
        payload.extend_from_slice(&0u64.to_ne_bytes());
        for (id, offset) in slots {
            payload.extend_from_slice(&id.to_ne_bytes());
            payload.extend_from_slice(&offset.to_ne_bytes());
        }
        write_frame(&mut self.writer, TAG_REGISTRY_TABLE, &payload)?;
        patch_chain_link(
            &mut self.writer,
            self.next_chain_link_offset,
            table_frame_offset,
        )?;
        self.next_chain_link_offset = table_frame_offset + FRAME_HEADER_LEN;
        Ok(())
    }

    fn write_txn_tree<S: ?Sized + StoreView>(
        &mut self,
        chain: NodeView<'_, S, Chain>,
        context: Option<NodeView<'_, S, Tree>>,
    ) -> ExportResult<()> {
        let entries: Vec<TxnEntry> = if let Some(tree_root) = context {
            collect_tree(tree_root)
        } else {
            vec![collect_chain(chain)]
        };

        let mut body: Vec<u8> = Vec::new();
        let count: u16 = entries
            .len()
            .try_into()
            .map_err(|_| ExportError::Format("transaction tree too large for u16".into()))?;
        body.extend_from_slice(&count.to_ne_bytes());
        for e in &entries {
            body.extend_from_slice(&e.parent_xid.to_ne_bytes());
            body.extend_from_slice(&e.xid.to_ne_bytes());
            body.extend_from_slice(&e.timestamp_ms.to_ne_bytes());
            body.extend_from_slice(&e.flags.to_ne_bytes());
            body.push(e.level);
            let region_len: u32 = e
                .record_region
                .len()
                .try_into()
                .map_err(|_| ExportError::Format("record region too large for u32".into()))?;
            body.extend_from_slice(&region_len.to_ne_bytes());
            body.extend_from_slice(&e.record_region);
        }
        write_frame(&mut self.writer, TAG_TXN_TREE, &body)?;
        self.stats.txn_trees += 1;
        Ok(())
    }

    /// The file's id for the channel `(name, xid)`, declaring it at
    /// `level` first if the file has not: a `TAG_CHANNEL` frame, linked
    /// into the chain of declarations.
    fn declare_channel(&mut self, name: &ChannelName, xid: u64, level: u8) -> ExportResult<u32> {
        if let Some((_, id)) = self
            .channels
            .get(&xid)
            .and_then(|held| held.iter().find(|(held, _)| held == name))
        {
            return Ok(*id);
        }
        let id = self.next_channel_id;
        self.next_channel_id = id
            .checked_add(1)
            .ok_or_else(|| ExportError::Format("channel ids exhausted".into()))?;
        let frame_offset = self.writer.position();
        let mut body: Vec<u8> = Vec::with_capacity(8 + 4 + 8 + 1 + channel_name_len(name));
        // next_channel_offset: 0 (this is currently the tail of the chain).
        body.extend_from_slice(&0u64.to_ne_bytes());
        body.extend_from_slice(&id.to_ne_bytes());
        body.extend_from_slice(&xid.to_ne_bytes());
        body.push(level);
        push_channel_name(&mut body, name)?;
        write_frame(&mut self.writer, TAG_CHANNEL, &body)?;
        patch_chain_link(
            &mut self.writer,
            self.next_channel_link_offset,
            frame_offset,
        )?;
        self.next_channel_link_offset = frame_offset + FRAME_HEADER_LEN;
        self.channels
            .entry(xid)
            .or_default()
            .push((name.clone(), id));
        Ok(id)
    }

    fn write_channel_record(
        &mut self,
        name: &ChannelName,
        xid: u64,
        level: u8,
        record: &crate::node::Record<'_>,
    ) -> ExportResult<()> {
        let channel_id = self.declare_channel(name, xid, level)?;
        let timestamp_ms = timestamp_ms(record.timestamp);
        let data_len: u32 = record
            .data
            .len()
            .try_into()
            .map_err(|_| ExportError::Format("channel record data too large for u32".into()))?;

        let mut body: Vec<u8> = Vec::with_capacity(4 + 2 + 8 + 4 + record.data.len());
        body.extend_from_slice(&channel_id.to_ne_bytes());
        body.extend_from_slice(&record.id.get().to_ne_bytes());
        body.extend_from_slice(&timestamp_ms.to_ne_bytes());
        body.extend_from_slice(&data_len.to_ne_bytes());
        body.extend_from_slice(record.data);
        write_frame(&mut self.writer, TAG_CHANNEL_RECORD, &body)?;
        self.stats.channel_records += 1;
        Ok(())
    }

    /// Write the END frame, patch the header's clean-shutdown byte to
    /// 1, flush the buffer, and return the final stats. The caller is
    /// responsible for any further durability (e.g. `File::sync_all`)
    /// on the underlying writer.
    pub fn finish(mut self) -> ExportResult<ExportStats> {
        self.sync_schemas()?;
        write_frame(&mut self.writer, TAG_END, &[])?;
        let final_pos = self.writer.position();
        self.writer.flush()?;
        self.writer
            .seek(SeekFrom::Start(self.header_layout.clean_shutdown_offset))?;
        self.writer.inner_mut().write_all(&[1])?;
        let mut inner = self.writer.into_inner()?;
        inner.flush()?;
        self.stats.bytes_written = final_pos;
        Ok(self.stats)
    }
}

// ---------------------------------------------------------------------------
// Header layout
// ---------------------------------------------------------------------------

/// Offsets captured during header write, used for in-place patching.
#[derive(Debug, Clone, Copy)]
struct HeaderLayout {
    clean_shutdown_offset: u64,
    /// The header's `first_channel_offset` field, which roots the chain
    /// of channel declarations.
    first_channel_link_offset: u64,
    /// First byte after the header (= start of the body region, = the
    /// value written to the header's `first_frame_offset` field).
    /// Read by layout-stability tests; production code does not consult it.
    #[allow(dead_code)]
    body_start: u64,
}

/// Byte width of the header's fixed-position prefix: MAGIC(16) +
/// MAJOR(2) + MINOR(2) + SENTINEL(4) + clean(1) + reserved(7) +
/// start_ms(8) + first_frame_offset(8) + first_channel_offset(8).
const FIXED_PREFIX_LEN: u64 = 16 + 2 + 2 + 4 + 1 + 7 + 8 + 8 + 8;

fn write_header<W: Write + Seek>(
    w: &mut PositionWriter<W>,
    source_id: &str,
    generation: u16,
    channels: &[(u32, ChannelName, u64, u8)],
) -> ExportResult<HeaderLayout> {
    let source_id_size = 2 + source_id.len() as u64;
    let mut channels_size: u64 = 4; // channel_count u32
    for (_, name, _, _) in channels {
        channels_size += 4 + 8 + 1 + channel_name_len(name) as u64; // id + xid + level + name
    }
    let first_frame_offset = FIXED_PREFIX_LEN + source_id_size + 2 + channels_size;

    w.write_all(&MAGIC)?;
    w.write_all(&MAJOR_VERSION.to_ne_bytes())?;
    w.write_all(&MINOR_VERSION.to_ne_bytes())?;
    w.write_all(&ENDIANNESS_SENTINEL.to_ne_bytes())?;

    let clean_shutdown_offset = w.position();
    w.write_all(&[0])?;
    w.write_all(&[0u8; 7])?; // reserved / 8-byte align

    w.write_all(&timestamp_ms(SystemTime::now()).to_ne_bytes())?;
    w.write_all(&first_frame_offset.to_ne_bytes())?;
    let first_channel_link_offset = w.position();
    // first_channel_offset: 0 until the first channel is declared.
    w.write_all(&0u64.to_ne_bytes())?;

    write_short_string(w, source_id)?;
    w.write_all(&generation.to_ne_bytes())?;

    let channel_count = channels.len() as u32;
    w.write_all(&channel_count.to_ne_bytes())?;
    for (id, name, xid, level) in channels {
        w.write_all(&id.to_ne_bytes())?;
        w.write_all(&xid.to_ne_bytes())?;
        w.write_all(&[*level])?;
        let mut bytes = Vec::with_capacity(channel_name_len(name));
        push_channel_name(&mut bytes, name)?;
        w.write_all(&bytes)?;
    }

    let body_start = w.position();
    debug_assert_eq!(
        body_start, first_frame_offset,
        "first_frame_offset must equal the actual post-header position",
    );

    Ok(HeaderLayout {
        clean_shutdown_offset,
        first_channel_link_offset,
        body_start,
    })
}

/// `time` as milliseconds since the Unix epoch, as the file has it.
fn timestamp_ms(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

fn write_short_string<W: Write + Seek>(w: &mut PositionWriter<W>, s: &str) -> ExportResult<()> {
    let mut bytes = Vec::with_capacity(2 + s.len());
    push_short_string(&mut bytes, s)?;
    w.write_all(&bytes)?;
    Ok(())
}

/// The bytes [`push_channel_name`] appends for `name`.
fn channel_name_len(name: &ChannelName) -> usize {
    2 + name.category().len() + 2 + name.label().map_or(0, str::len)
}

/// Append `name`'s category and label to `buf`, each with its `u16`
/// length prefix, the label empty for none.
fn push_channel_name(buf: &mut Vec<u8>, name: &ChannelName) -> ExportResult<()> {
    push_short_string(buf, name.category())?;
    push_short_string(buf, name.label().unwrap_or_default())
}

/// Append `s` with its `u16` length prefix to `buf`.
fn push_short_string(buf: &mut Vec<u8>, s: &str) -> ExportResult<()> {
    let len: u16 = s
        .len()
        .try_into()
        .map_err(|_| ExportError::Format("string too long for u16 length prefix".into()))?;
    buf.extend_from_slice(&len.to_ne_bytes());
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

/// Write a `u64` value at an absolute file offset, restoring the cursor
/// afterwards. Used by [`Exporter::append_registry_table`] to thread a
/// new table into the chain via the previous link's slot (or the part's
/// `TAG_CONNECTED` `first_table_offset` field on its first table), and
/// by [`Exporter::declare_channel`] to thread a declaration into the
/// file's chain the same way.
fn patch_chain_link<W: Write + Seek>(
    w: &mut PositionWriter<W>,
    link_offset: u64,
    value: u64,
) -> ExportResult<()> {
    let saved = w.position();
    w.seek(SeekFrom::Start(link_offset))?;
    w.inner_mut().write_all(&value.to_ne_bytes())?;
    w.seek(SeekFrom::Start(saved))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// TXN_TREE frame collection helpers
// ---------------------------------------------------------------------------

struct TxnEntry {
    parent_xid: u64,
    xid: u64,
    timestamp_ms: u64,
    flags: u32,
    level: u8,
    record_region: Vec<u8>,
}

/// Pre-order traversal over a transaction tree, producing one
/// [`TxnEntry`] per logical transaction (one chain each).
fn collect_tree<'a, S: ?Sized + StoreView>(root: NodeView<'a, S, Tree>) -> Vec<TxnEntry> {
    let mut out = Vec::new();
    let mut stack: Vec<NodeView<'a, S, Tree>> = vec![root];
    while let Some(node) = stack.pop() {
        let children: Vec<_> = node.links().collect();
        for c in children.into_iter().rev() {
            stack.push(c);
        }
        out.push(collect_chain(node));
    }
    out
}

fn collect_chain<S: ?Sized + StoreView, K: RefKindMarker>(root: NodeView<'_, S, K>) -> TxnEntry {
    let xid = root.xid().get();
    let parent_xid = root.parent_xid().map_or(0, |x| x.get());
    let level = root.level();
    let timestamp_ms = root
        .timestamp()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64;

    let mut flags: u32 = 0;
    if root.starts_chain() {
        flags |= FLAG_STARTS_CHAIN;
    }

    let mut record_region: Vec<u8> = Vec::new();
    let mut cur = root;
    loop {
        // Read ahead of the records: once it reads true, every record of
        // the node is visible.
        let ends_chain = cur.ends_chain();
        record_region.extend_from_slice(cur.record_region());
        match cur.next_node() {
            Some(next) => cur = next,
            None => {
                if ends_chain {
                    flags |= FLAG_ENDS_CHAIN;
                }
                break;
            }
        }
    }

    TxnEntry {
        parent_xid,
        xid,
        timestamp_ms,
        flags,
        level,
        record_region,
    }
}

// ---------------------------------------------------------------------------
// Frame framing
// ---------------------------------------------------------------------------

fn write_frame<W: Write + Seek>(
    w: &mut PositionWriter<W>,
    tag: u8,
    payload: &[u8],
) -> ExportResult<()> {
    let len: u32 = payload
        .len()
        .try_into()
        .map_err(|_| ExportError::Format("frame payload too large for u32".into()))?;
    w.write_all(&[tag])?;
    w.write_all(&len.to_ne_bytes())?;
    w.write_all(payload)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Position-tracking BufWriter wrapper
// ---------------------------------------------------------------------------

/// Wrapper around `BufWriter` that tracks the current write position so
/// we can record frame offsets without an extra `stream_position()` call.
/// Seeks flush the buffer and update the cursor explicitly.
struct PositionWriter<W: Write + Seek> {
    inner: BufWriter<W>,
    pos: u64,
}

impl<W: Write + Seek> PositionWriter<W> {
    fn new(w: W) -> Self {
        Self {
            inner: BufWriter::new(w),
            pos: 0,
        }
    }

    fn position(&self) -> u64 {
        self.pos
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.inner.write_all(buf)?;
        self.pos += buf.len() as u64;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let new = self.inner.seek(to)?;
        self.pos = new;
        Ok(new)
    }

    fn inner_mut(&mut self) -> &mut BufWriter<W> {
        &mut self.inner
    }

    fn into_inner(self) -> ExportResult<W> {
        self.inner
            .into_inner()
            .map_err(|e| ExportError::Io(e.into_error()))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::RecordMeta;
    use std::io::Cursor;

    #[test]
    fn txn_entry_tells_whether_the_chain_started_and_ended() {
        use crate::channel::Channel;
        use crate::format::{RecordId, Xid};
        use crate::node::local::LocalStore;

        let store = LocalStore::new(65536, 4096);
        let mut ch = Channel::new(Xid::new(1).unwrap(), store, None).unwrap();
        for _ in 0..4 {
            ch.write(RecordId::new(1).unwrap(), &[0u8; 2000]).unwrap();
        }
        assert!(ch.chain_length() > 1, "test requires multi-node chain");
        let head = ch.head();

        assert_eq!(collect_chain(head.as_view()).flags, FLAG_STARTS_CHAIN);
        drop(ch);
        let entry = collect_chain(head.as_view());
        assert_eq!(entry.flags, FLAG_STARTS_CHAIN | FLAG_ENDS_CHAIN);
    }

    #[test]
    fn txn_entry_names_the_parent_from_any_node_of_the_chain() {
        use crate::format::Xid;
        use crate::node::local::LocalStore;

        let store = LocalStore::new(65536, 4096);
        let mut parent = store.new_node(Xid::new(1).unwrap(), 1).unwrap();
        let mut child = parent.new_linked(Xid::new(2).unwrap(), 2).unwrap();
        let next = child.append_node().unwrap();

        // From the chain's first node, and from a later one.
        assert_eq!(collect_chain(child.as_view()).parent_xid, 1);
        let entry = collect_chain(next.as_view());
        assert_eq!(entry.flags & FLAG_STARTS_CHAIN, 0);
        assert_eq!(entry.parent_xid, 1);

        // A root's chain names none.
        assert_eq!(collect_chain(parent.as_view()).parent_xid, 0);
    }

    /// Test-only empty schema. Lets us exercise header/frame layout
    /// without standing up a real session.
    struct EmptySchema;
    impl SchemaRegistry for EmptySchema {
        fn refresh(&self) {}
        fn highest_record_id(&self) -> u16 {
            0
        }
        fn record_types(&self) -> Vec<&RecordMeta> {
            Vec::new()
        }
        fn record_type_by_id(&self, _: crate::format::RecordId) -> Option<&RecordMeta> {
            None
        }
    }

    fn empty_schema() -> Rc<dyn SchemaRegistry> {
        Rc::new(EmptySchema)
    }

    /// Minimal `MetaResolver` for building a `ChannelRecord` in tests;
    /// the export error path never resolves meta.
    struct NoMeta;
    impl crate::node::MetaResolver for NoMeta {
        fn record_meta(&self, _: crate::format::RecordId) -> Option<&RecordMeta> {
            None
        }
        fn resolve_meta(&self, _: crate::format::RecordId) -> &RecordMeta {
            unreachable!("resolve_meta is not called on the export error path")
        }
    }

    #[test]
    fn export_of_channel_view_record_is_skipped() {
        // A view (opened by idx+xid) has no channel name to write.
        let store: Rc<dyn crate::node::MetaResolver> = Rc::new(NoMeta);
        let rec = ChannelRecord::new_owned(
            None,
            crate::format::Xid::new(1).unwrap(),
            0,
            store,
            crate::format::RecordId::new(1).unwrap(),
            std::time::SystemTime::UNIX_EPOCH,
            Vec::new(),
        );
        assert_eq!(rec.name(), None);

        let mut buf: Vec<u8> = Vec::new();
        let mut exporter = Exporter::new(
            Cursor::new(&mut buf),
            "t",
            empty_schema(),
            SubscribedChannels::default(),
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        rec.export(&mut exporter).unwrap();
        assert_eq!(exporter.finish().unwrap().channel_records, 0);
    }

    fn parse_header(bytes: &[u8]) -> (HeaderFields, usize) {
        let mut cursor = 0;
        let take = |c: &mut usize, n: usize| {
            let s = &bytes[*c..*c + n];
            *c += n;
            s
        };
        let magic = take(&mut cursor, 16);
        let major = u16::from_ne_bytes(take(&mut cursor, 2).try_into().unwrap());
        let minor = u16::from_ne_bytes(take(&mut cursor, 2).try_into().unwrap());
        let endian = u32::from_ne_bytes(take(&mut cursor, 4).try_into().unwrap());
        let clean = take(&mut cursor, 1)[0];
        let _reserved = take(&mut cursor, 7);
        let start_ms = u64::from_ne_bytes(take(&mut cursor, 8).try_into().unwrap());
        let first_frame_offset = u64::from_ne_bytes(take(&mut cursor, 8).try_into().unwrap());
        let first_channel_offset = u64::from_ne_bytes(take(&mut cursor, 8).try_into().unwrap());
        let src_len = u16::from_ne_bytes(take(&mut cursor, 2).try_into().unwrap()) as usize;
        let source = String::from_utf8(take(&mut cursor, src_len).to_vec()).unwrap();
        let generation = u16::from_ne_bytes(take(&mut cursor, 2).try_into().unwrap());
        let chan_count = u32::from_ne_bytes(take(&mut cursor, 4).try_into().unwrap()) as usize;
        let mut channels = Vec::new();
        for _ in 0..chan_count {
            let id = u32::from_ne_bytes(take(&mut cursor, 4).try_into().unwrap());
            let xid = u64::from_ne_bytes(take(&mut cursor, 8).try_into().unwrap());
            let level = take(&mut cursor, 1)[0];
            let mut string = || {
                let len = u16::from_ne_bytes(take(&mut cursor, 2).try_into().unwrap()) as usize;
                String::from_utf8(take(&mut cursor, len).to_vec()).unwrap()
            };
            let category = string();
            let label = string();
            channels.push((id, xid, level, category, label));
        }
        let body_start = first_frame_offset as usize;
        (
            HeaderFields {
                magic: magic.try_into().unwrap(),
                major,
                minor,
                endian,
                clean,
                start_ms,
                first_frame_offset,
                first_channel_offset,
                source,
                generation,
                channels,
            },
            body_start,
        )
    }

    /// The `(id, xid, level, category, label)` of each channel the chain
    /// of `TAG_CHANNEL` frames rooted at `first` declares, in its order.
    fn channel_chain(bytes: &[u8], first: u64) -> Vec<(u32, u64, u8, String, String)> {
        let mut channels = Vec::new();
        let mut offset = first as usize;
        while offset != 0 {
            assert_eq!(bytes[offset], TAG_CHANNEL, "the chain links a declaration");
            let payload = &bytes[offset + FRAME_HEADER_LEN as usize..];
            let id = u32::from_ne_bytes(payload[8..12].try_into().unwrap());
            let xid = read_u64_ne(payload, 12);
            let level = payload[20];
            let mut at = 21;
            let mut string = || {
                let len = u16::from_ne_bytes(payload[at..at + 2].try_into().unwrap()) as usize;
                let text = String::from_utf8(payload[at + 2..at + 2 + len].to_vec()).unwrap();
                at += 2 + len;
                text
            };
            let category = string();
            let label = string();
            channels.push((id, xid, level, category, label));
            offset = read_u64_ne(payload, 0) as usize;
        }
        channels
    }

    /// The first part's `TAG_CONNECTED` at `body_start`: its time, server
    /// and first registry table.
    fn parse_first_connected(bytes: &[u8], body_start: usize) -> (u64, u32, u64) {
        assert_eq!(bytes[body_start], TAG_CONNECTED, "the body starts a part");
        let payload = &bytes[body_start + FRAME_HEADER_LEN as usize..];
        (
            read_u64_ne(payload, 0),
            u32::from_ne_bytes(payload[8..12].try_into().unwrap()),
            read_u64_ne(payload, CONNECTED_FIRST_TABLE_OFFSET as usize),
        )
    }

    /// Parsed header view used by layout-stability tests. Fields are
    /// populated for completeness whether or not each test asserts on
    /// every one.
    #[derive(Debug)]
    #[allow(dead_code)]
    struct HeaderFields {
        magic: [u8; 16],
        major: u16,
        minor: u16,
        endian: u32,
        clean: u8,
        start_ms: u64,
        first_frame_offset: u64,
        first_channel_offset: u64,
        source: String,
        generation: u16,
        channels: Vec<(u32, u64, u8, String, String)>,
    }

    #[test]
    fn header_layout_offsets_are_stable() {
        let mut buf = Vec::new();
        let mut w = PositionWriter::new(Cursor::new(&mut buf));
        let layout = write_header(&mut w, "test-source", 1, &[]).unwrap();
        w.flush().unwrap();
        drop(w);
        assert_eq!(layout.clean_shutdown_offset, 24);
        assert_eq!(layout.first_channel_link_offset, 48);
        // body_start = fixed prefix (56) + source_id (2 + 11) +
        // generation (2) + channel_count (4).
        let expected_body_start = FIXED_PREFIX_LEN + 2 + "test-source".len() as u64 + 2 + 4;
        assert_eq!(layout.body_start, expected_body_start);

        // first_frame_offset field at bytes [40..48) must equal body_start.
        let written_ffo = u64::from_ne_bytes(buf[40..48].try_into().unwrap());
        assert_eq!(written_ffo, expected_body_start);
        // first_channel_offset at bytes [48..56) is 0: no channel yet.
        assert_eq!(read_u64_ne(&buf, 48), 0);
    }

    #[test]
    fn write_header_round_trips_generation_and_channels() {
        let mut buf = Vec::new();
        let mut w = PositionWriter::new(Cursor::new(&mut buf));
        let channels = [
            (1, ChannelName::new("metrics", None).unwrap(), 42, 0),
            (2, ChannelName::new("backend", Some("www")).unwrap(), 7, 3),
        ];
        write_header(&mut w, "src-host", 3, &channels).unwrap();
        w.flush().unwrap();
        drop(w);

        let (fields, _body_start) = parse_header(&buf);
        assert_eq!(fields.magic, MAGIC);
        assert_eq!(fields.major, MAJOR_VERSION);
        assert_eq!(fields.minor, MINOR_VERSION);
        assert_eq!(fields.endian, ENDIANNESS_SENTINEL);
        assert_eq!(fields.source, "src-host");
        assert_eq!(fields.generation, 3);
        assert_eq!(
            fields.channels,
            vec![
                (1u32, 42u64, 0u8, "metrics".to_string(), String::new()),
                (2u32, 7u64, 3u8, "backend".to_string(), "www".to_string())
            ],
        );
        assert_eq!(fields.first_channel_offset, 0);
    }

    /// An import refuses the end of a source the file did not declare.
    #[test]
    fn an_end_of_an_undeclared_source_is_an_invalid_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("undeclared.bin");
        let mut exporter = Exporter::new(
            std::fs::File::create(&path).unwrap(),
            "t",
            empty_schema(),
            SubscribedChannels::default(),
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&0u64.to_ne_bytes());
        body.extend_from_slice(&1u16.to_ne_bytes());
        body.extend_from_slice(&9u64.to_ne_bytes());
        write_frame(&mut exporter.writer, TAG_CAPTURE_ENDED, &body).unwrap();
        exporter.finish().unwrap();

        let mut import = crate::client::import::ImportSession::open(&path).unwrap();
        assert!(matches!(
            import.poll_next_event(),
            Err(crate::client::ImportError::InvalidFrame(_))
        ));
    }

    /// An import refuses a drop naming no query the file declared: an
    /// undeclared source, or a declared subscription.
    #[test]
    fn a_drop_of_no_declared_query_is_an_invalid_frame() {
        let dir = tempfile::tempdir().unwrap();
        for (name, declared) in [("undeclared.bin", false), ("subscription.bin", true)] {
            let path = dir.path().join(name);
            let mut exporter = Exporter::new(
                std::fs::File::create(&path).unwrap(),
                "t",
                empty_schema(),
                SubscribedChannels::default(),
                ServerId::random(),
                &ServerInfo::test_server(),
                None,
                crate::client::session::CaptureStart::empty(),
            )
            .unwrap();
            if declared {
                let subscription = CaptureSource {
                    kind: SourceKind::Subscription,
                    id: 9,
                    text: "events".into(),
                };
                exporter
                    .add_source(SystemTime::UNIX_EPOCH, 1, &subscription)
                    .unwrap();
            }
            exporter.drop_note(SystemTime::UNIX_EPOCH, 1, 9, 2).unwrap();
            exporter.finish().unwrap();

            let mut import = crate::client::import::ImportSession::open(&path).unwrap();
            if declared {
                assert!(matches!(
                    import.poll_next_event(),
                    Ok(Some(Event::CaptureNote { .. }))
                ));
            }
            assert!(
                matches!(
                    import.poll_next_event(),
                    Err(crate::client::ImportError::InvalidFrame(_))
                ),
                "{name}"
            );
        }
    }

    /// A later channel is declared once, by name and xid, and the chain
    /// from the header lists the declarations in their order.
    #[test]
    fn channels_are_found_by_xid_and_name() {
        let mut buf: Vec<u8> = Vec::new();
        let mut exporter = Exporter::new(
            Cursor::new(&mut buf),
            "t",
            empty_schema(),
            SubscribedChannels::default(),
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        let a = ChannelName::new("a", None).unwrap();
        let b = ChannelName::new("b", Some("x")).unwrap();
        assert_eq!(exporter.declare_channel(&a, 7, 0).unwrap(), 1);
        assert_eq!(exporter.declare_channel(&b, 7, 0).unwrap(), 2);
        assert_eq!(exporter.declare_channel(&a, 7, 0).unwrap(), 1);
        assert_eq!(exporter.declare_channel(&a, 8, 2).unwrap(), 3);
        exporter.finish().unwrap();

        let (fields, _) = parse_header(&buf);
        assert_eq!(
            channel_chain(&buf, fields.first_channel_offset),
            [
                (1, 7, 0, "a".to_string(), String::new()),
                (2, 7, 0, "b".to_string(), "x".to_string()),
                (3, 8, 2, "a".to_string(), String::new()),
            ]
        );
    }

    /// The header lists the channels the session holds at the export's
    /// start, each once.
    #[test]
    fn exporter_declares_each_start_channel_once() {
        let xid = |x| crate::format::Xid::new(x).unwrap();
        let name = |category| ChannelName::new(category, None).unwrap();
        let subscribed = SubscribedChannels {
            channels: vec![
                (name("metrics"), xid(42), 0),
                (name("lifecycle"), xid(7), 2),
                (name("metrics"), xid(99), 0), // same name, different xid: kept
                (name("metrics"), xid(42), 0), // exact duplicate: collapsed
            ],
        };
        let mut buf: Vec<u8> = Vec::new();
        Exporter::new(
            Cursor::new(&mut buf),
            "t",
            empty_schema(),
            subscribed,
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap()
        .finish()
        .unwrap();
        let (fields, _) = parse_header(&buf);
        assert_eq!(fields.generation, 1);
        let channels: Vec<(u32, u64, u8, &str)> = fields
            .channels
            .iter()
            .map(|(id, xid, level, category, _)| (*id, *xid, *level, category.as_str()))
            .collect();
        assert_eq!(
            channels,
            [
                (1, 42, 0, "metrics"),
                (2, 7, 2, "lifecycle"),
                (3, 99, 0, "metrics")
            ]
        );
        assert_eq!(fields.first_channel_offset, 0, "no later channel");
    }

    #[test]
    fn write_frame_layout() {
        let mut buf = Vec::new();
        let mut w = PositionWriter::new(Cursor::new(&mut buf));
        let payload = b"\x01\x02\x03";
        write_frame(&mut w, 0x42, payload).unwrap();
        w.flush().unwrap();
        drop(w);
        assert_eq!(buf[0], 0x42);
        assert_eq!(u32::from_ne_bytes(buf[1..5].try_into().unwrap()), 3);
        assert_eq!(&buf[5..8], payload);
    }

    #[test]
    fn empty_exporter_writes_clean_header_and_end_frame() {
        let mut buf: Vec<u8> = Vec::new();
        let server = ServerId::random();
        let exporter = Exporter::new(
            Cursor::new(&mut buf),
            "test-source",
            empty_schema(),
            SubscribedChannels::default(),
            server,
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        let stats = exporter.finish().unwrap();

        assert_eq!(buf[24], 1, "clean flag must be 1 after finish");
        let (fields, body_start) = parse_header(&buf);
        assert_eq!(fields.magic, MAGIC);
        assert_eq!(fields.major, MAJOR_VERSION);
        assert_eq!(fields.minor, MINOR_VERSION);
        assert_eq!(fields.endian, ENDIANNESS_SENTINEL);
        assert_eq!(fields.source, "test-source");
        assert_eq!(fields.channels.len(), 0);
        // Body should be one part, with no tables, then the END frame
        // (tag=TAG_END, len=0).
        let (_, part_server, first_table_offset) = parse_first_connected(&buf, body_start);
        assert_eq!((part_server, first_table_offset), (server.get(), 0));
        let connected_len =
            u32::from_ne_bytes(buf[body_start + 1..body_start + 5].try_into().unwrap()) as usize;
        let end = body_start + FRAME_HEADER_LEN as usize + connected_len;
        assert_eq!(buf[end], TAG_END);
        assert_eq!(
            u32::from_ne_bytes(buf[end + 1..end + 5].try_into().unwrap()),
            0
        );
        assert_eq!(stats.bytes_written, (end + 5) as u64);
    }

    #[test]
    fn a_part_ends_and_the_next_starts_with_its_own_tables() {
        let mut buf: Vec<u8> = Vec::new();
        let first = ServerId::random();
        let mut exporter = Exporter::new(
            Cursor::new(&mut buf),
            "parts",
            empty_schema(),
            SubscribedChannels::default(),
            first,
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        let info = DisconnectInfo {
            reason: crate::format::DisconnectReason::Shutdown,
            message: Some("bye".into()),
        };
        let at = |ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms);
        exporter.disconnect(&info, at(1_000)).unwrap();
        // A reconnect ends a part only once it has ended.
        let second = loop {
            let id = ServerId::random();
            if id != first {
                break id;
            }
        };
        exporter
            .reconnect(
                second,
                &ServerInfo::test_server(),
                empty_schema(),
                at(2_000),
            )
            .unwrap();
        assert!(matches!(
            exporter.reconnect(
                ServerId::random(),
                &ServerInfo::test_server(),
                empty_schema(),
                at(3_000),
            ),
            Err(ExportError::Format(_))
        ));
        exporter.finish().unwrap();

        let (_, body_start) = parse_header(&buf);
        let mut frames = Vec::new();
        let mut cursor = body_start;
        while cursor < buf.len() {
            let tag = buf[cursor];
            let len = u32::from_ne_bytes(buf[cursor + 1..cursor + 5].try_into().unwrap()) as usize;
            frames.push((tag, buf[cursor + 5..cursor + 5 + len].to_vec()));
            cursor += FRAME_HEADER_LEN as usize + len;
        }
        let tags: Vec<u8> = frames.iter().map(|(tag, _)| *tag).collect();
        assert_eq!(
            tags,
            [TAG_CONNECTED, TAG_DISCONNECTED, TAG_CONNECTED, TAG_END]
        );
        let disconnected = &frames[1].1;
        assert_eq!(read_u64_ne(disconnected, 0), 1_000);
        assert_eq!(disconnected[8], info.reason as u8);
        assert_eq!(
            &disconnected[9..],
            &[&3u16.to_ne_bytes()[..], b"bye"].concat()[..]
        );
        let connected = &frames[2].1;
        assert_eq!(read_u64_ne(connected, 0), 2_000);
        assert_eq!(
            u32::from_ne_bytes(connected[8..12].try_into().unwrap()),
            second.get()
        );
    }

    /// Write a file of two parts to `path`, calling `between` while the
    /// first has ended, and return the offset of the second part's
    /// `TAG_CONNECTED`.
    fn write_two_parts(
        path: &std::path::Path,
        between: impl FnOnce(&mut Exporter<std::fs::File>),
    ) -> usize {
        let first = ServerId::random();
        let mut exporter = Exporter::new(
            std::fs::File::create(path).unwrap(),
            "parts",
            empty_schema(),
            SubscribedChannels::default(),
            first,
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        let info = DisconnectInfo {
            reason: crate::format::DisconnectReason::Shutdown,
            message: None,
        };
        exporter.disconnect(&info, SystemTime::UNIX_EPOCH).unwrap();
        between(&mut exporter);
        let second = loop {
            let id = ServerId::random();
            if id != first {
                break id;
            }
        };
        let connected = exporter.writer.position() as usize;
        exporter
            .reconnect(
                second,
                &ServerInfo::test_server(),
                empty_schema(),
                SystemTime::UNIX_EPOCH,
            )
            .unwrap();
        exporter.finish().unwrap();
        connected
    }

    /// An import refuses a frame between parts that needs a part's
    /// tables.
    #[test]
    fn a_frame_needing_a_part_between_parts_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("between.bin");
        write_two_parts(&path, |exporter| {
            write_frame(&mut exporter.writer, TAG_SCHEMA_BODY, &[]).unwrap();
        });

        let error = import_error(&path);
        assert!(
            matches!(error, crate::client::ImportError::InvalidFrame(msg) if msg.contains("between parts")),
            "unexpected error: {error:?}"
        );
    }

    /// The first error an import of `path` meets, reading on through its
    /// parts.
    fn import_error(path: &std::path::Path) -> crate::client::ImportError {
        let mut import = crate::client::import::ImportSession::open(path).unwrap();
        import.add_query("*", QueryOptions::default()).unwrap();
        loop {
            match import.poll_next_event() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("read to the end"),
                Err(error) => break error,
            }
        }
    }

    /// The session waiting is written between the parts, and an import
    /// delivers it there, with its state and time.
    #[test]
    fn waiting_between_parts_is_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("waiting.bin");
        let at = |ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms);
        write_two_parts(&path, |exporter| {
            exporter
                .waiting(ConnectorState::NoSocket, at(1_000))
                .unwrap();
            exporter.waiting(ConnectorState::Queued, at(2_000)).unwrap();
        });

        let mut import = crate::client::Session::import(&path).unwrap();
        import.add_query("*", QueryOptions::default()).unwrap();
        let mut seen = Vec::new();
        while !import.is_exhausted() {
            match import.poll(None).unwrap() {
                Some(Event::Disconnected { .. }) => seen.push("disconnected".to_string()),
                Some(Event::Waiting { state, time }) => {
                    let since = time.duration_since(SystemTime::UNIX_EPOCH).unwrap();
                    seen.push(format!("{state:?} {since:?}"));
                }
                Some(Event::Reconnected { .. }) => seen.push("reconnected".to_string()),
                _ => {}
            }
        }
        assert_eq!(
            seen,
            ["disconnected", "NoSocket 1s", "Queued 2s", "reconnected"]
        );
    }

    /// The exporter writes the session waiting only between the parts,
    /// and only in the state of an attempt under way.
    #[test]
    fn waiting_is_written_only_between_the_parts() {
        let mut exporter = Exporter::new(
            Cursor::new(Vec::new()),
            "waiting",
            empty_schema(),
            SubscribedChannels::default(),
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        assert!(matches!(
            exporter.waiting(ConnectorState::NoSocket, SystemTime::UNIX_EPOCH),
            Err(ExportError::Format(_))
        ));
        let info = DisconnectInfo {
            reason: crate::format::DisconnectReason::Shutdown,
            message: None,
        };
        exporter.disconnect(&info, SystemTime::UNIX_EPOCH).unwrap();
        assert!(matches!(
            exporter.waiting(ConnectorState::Idle, SystemTime::UNIX_EPOCH),
            Err(ExportError::Format(_))
        ));
        exporter
            .waiting(ConnectorState::NoSocket, SystemTime::UNIX_EPOCH)
            .unwrap();
    }

    /// An import refuses `TAG_WAITING` within a part.
    #[test]
    fn a_waiting_frame_within_a_part_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("within.bin");
        let mut exporter = Exporter::new(
            std::fs::File::create(&path).unwrap(),
            "within",
            empty_schema(),
            SubscribedChannels::default(),
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        let mut body = 0u64.to_ne_bytes().to_vec();
        body.push(WAITING_NO_SOCKET);
        write_frame(&mut exporter.writer, TAG_WAITING, &body).unwrap();
        exporter.finish().unwrap();

        let error = import_error(&path);
        assert!(
            matches!(error, crate::client::ImportError::InvalidFrame(msg) if msg.contains("within a part")),
            "unexpected error: {error:?}"
        );
    }

    /// An import refuses `TAG_WAITING` with a state it does not know.
    #[test]
    fn a_waiting_frame_with_an_unknown_state_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unknown.bin");
        write_two_parts(&path, |exporter| {
            let mut body = 0u64.to_ne_bytes().to_vec();
            body.push(0);
            write_frame(&mut exporter.writer, TAG_WAITING, &body).unwrap();
        });

        let error = import_error(&path);
        assert!(
            matches!(error, crate::client::ImportError::InvalidFrame(msg) if msg.contains("unknown state")),
            "unexpected error: {error:?}"
        );
    }

    /// A declaration the file's chain does not reach, as in a file cut
    /// short before its link was patched, is taken as the import reads
    /// it.
    #[test]
    fn a_declaration_off_the_chain_is_taken_as_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("off-chain.bin");
        let mut exporter = Exporter::new(
            std::fs::File::create(&path).unwrap(),
            "chain",
            empty_schema(),
            SubscribedChannels::default(),
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        exporter
            .declare_channel(&ChannelName::new("a", None).unwrap(), 1, 0)
            .unwrap();
        exporter
            .declare_channel(&ChannelName::new("b", None).unwrap(), 2, 0)
            .unwrap();
        exporter.finish().unwrap();
        // Unlink the second declaration, as a file that ended before its
        // link was patched has it.
        let mut bytes = std::fs::read(&path).unwrap();
        let first = read_u64_ne(&bytes, 48) as usize + FRAME_HEADER_LEN as usize;
        bytes[first..first + 8].copy_from_slice(&0u64.to_ne_bytes());
        std::fs::write(&path, &bytes).unwrap();

        let listed = |import: &crate::client::import::ImportSession| -> Vec<String> {
            import
                .list_channels()
                .iter()
                .flat_map(crate::channel::ChannelCategory::channel_names)
                .map(|name| name.to_string())
                .collect()
        };
        let mut import = crate::client::import::ImportSession::open(&path).unwrap();
        assert_eq!(listed(&import), ["a"]);
        while import.poll_next_event().unwrap().is_some() {}
        assert_eq!(listed(&import), ["a", "b"]);
    }

    /// An import refuses a declaration that gives a declared channel's id
    /// to another channel.
    #[test]
    fn a_declaration_reusing_an_id_is_an_invalid_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reused.bin");
        let mut exporter = Exporter::new(
            std::fs::File::create(&path).unwrap(),
            "reused",
            empty_schema(),
            SubscribedChannels::default(),
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        let id = exporter
            .declare_channel(&ChannelName::new("a", None).unwrap(), 1, 0)
            .unwrap();
        let mut body = 0u64.to_ne_bytes().to_vec();
        body.extend_from_slice(&id.to_ne_bytes());
        body.extend_from_slice(&9u64.to_ne_bytes());
        body.push(0);
        push_channel_name(&mut body, &ChannelName::new("z", None).unwrap()).unwrap();
        write_frame(&mut exporter.writer, TAG_CHANNEL, &body).unwrap();
        exporter.finish().unwrap();

        let error = import_error(&path);
        assert!(
            matches!(error, crate::client::ImportError::InvalidFrame(msg) if msg.contains("reused")),
            "unexpected error: {error:?}"
        );
    }

    /// A chain's link past the end of a file cut short ends the chain,
    /// the channel declarations' and a part's registry tables' alike: the
    /// file opens and reads to its end.
    #[test]
    fn a_link_past_the_end_of_the_file_ends_its_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("links.bin");
        Exporter::new(
            std::fs::File::create(&path).unwrap(),
            "links",
            empty_schema(),
            SubscribedChannels::default(),
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap()
        .finish()
        .unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let end = (bytes.len() as u64).to_ne_bytes();
        // The header's first_channel_offset, and the first part's
        // first_table_offset.
        bytes[48..56].copy_from_slice(&end);
        let (_, body_start) = parse_header(&bytes);
        let first_table =
            body_start + FRAME_HEADER_LEN as usize + CONNECTED_FIRST_TABLE_OFFSET as usize;
        bytes[first_table..first_table + 8].copy_from_slice(&end);
        std::fs::write(&path, &bytes).unwrap();

        let mut import = crate::client::import::ImportSession::open(&path).unwrap();
        while import.poll_next_event().unwrap().is_some() {}
        assert!(!import.was_truncated());
    }

    /// Opening refuses a chain of channel declarations whose link points
    /// back, at a frame that declares no channel, or at a declaration
    /// reusing an id.
    #[test]
    fn opening_refuses_a_broken_channel_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chain.bin");
        let mut exporter = Exporter::new(
            std::fs::File::create(&path).unwrap(),
            "chain",
            empty_schema(),
            SubscribedChannels::default(),
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        exporter
            .declare_channel(&ChannelName::new("a", None).unwrap(), 1, 0)
            .unwrap();
        exporter
            .declare_channel(&ChannelName::new("b", None).unwrap(), 2, 0)
            .unwrap();
        exporter.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let (_, body_start) = parse_header(&bytes);
        let payload = |frame: usize| frame + FRAME_HEADER_LEN as usize;
        let a = read_u64_ne(&bytes, 48) as usize;
        let b = read_u64_ne(&bytes, payload(a)) as usize;
        let cases = [
            // b links back to a.
            (
                "not strictly forward",
                payload(b),
                (a as u64).to_ne_bytes().to_vec(),
            ),
            // The header links the first part's TAG_CONNECTED.
            (
                "non-channel frame",
                48,
                (body_start as u64).to_ne_bytes().to_vec(),
            ),
            // b takes a's id.
            ("reused", payload(b) + 8, 1u32.to_ne_bytes().to_vec()),
        ];
        for (what, at, patch) in cases {
            let mut broken = bytes.clone();
            broken[at..at + patch.len()].copy_from_slice(&patch);
            std::fs::write(&path, &broken).unwrap();
            let error = crate::client::import::ImportSession::open(&path).unwrap_err();
            assert!(
                matches!(&error, crate::client::ImportError::InvalidFrame(msg) if msg.contains(what)),
                "{what}: {error:?}"
            );
        }
    }

    /// A file cut short between parts ends there, truncated, as one cut
    /// short anywhere else.
    #[test]
    fn a_file_cut_short_between_parts_ends_quietly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.bin");
        let connected = write_two_parts(&path, |_| {});
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..connected + FRAME_HEADER_LEN as usize + 4]).unwrap();

        let mut import = crate::client::Session::import(&path).unwrap();
        import.add_query("*", QueryOptions::default()).unwrap();
        let mut disconnected = false;
        while !import.is_exhausted() {
            if let Some(Event::Disconnected { .. }) = import.poll(None).unwrap() {
                disconnected = true;
            }
        }
        assert!(disconnected);
        assert!(import.file().unwrap().was_truncated());
    }

    #[test]
    fn exporter_anchors_at_byte_zero_even_when_writer_is_not_fresh() {
        // Pre-fill the buffer and advance the cursor so the writer
        // starts past byte 0. The exporter should rewind.
        let mut buf: Vec<u8> = vec![0xAAu8; 64];
        let mut cur = Cursor::new(&mut buf);
        cur.set_position(64);

        let exporter = Exporter::new(
            cur,
            "rewind-test",
            empty_schema(),
            SubscribedChannels::default(),
            ServerId::random(),
            &ServerInfo::test_server(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        exporter.finish().unwrap();

        assert_eq!(&buf[..16], &MAGIC);
        assert_eq!(buf[24], 1, "clean flag must be at absolute offset 24");
    }

    // -- Integration tests below need a live server. --

    use crate::client::connection::Connection;
    use crate::client::session::{Backend, LiveSession};
    use crate::format::Xid;
    use crate::protocol::QueryOptions;
    use crate::registry::RecordSpec;
    use crate::server::{Server, ServerSettings};
    use crate::transaction::TransactionMut;

    fn boot() -> (tempfile::TempDir, Server, LiveSession) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let connection = Connection::connect(&path, "test-export", Duration::from_secs(5)).unwrap();
        let client = LiveSession::new(connection).unwrap();
        (dir, server, client)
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

    fn read_u64_ne(buf: &[u8], off: usize) -> u64 {
        u64::from_ne_bytes(buf[off..off + 8].try_into().unwrap())
    }

    #[test]
    fn empty_exporter_on_live_session_captures_initial_schemas() {
        let (_dir, server, client) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        let mut buf: Vec<u8> = Vec::new();
        let registry = client.schema();
        let channels = client.subscribed_channels();
        let exporter = Exporter::new(
            Cursor::new(&mut buf),
            "test-export",
            registry,
            channels,
            client.server(),
            &client.server_info(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();
        let stats = exporter.finish().unwrap();

        assert_eq!(buf[24], 1, "clean flag must be 1 after finish");
        assert!(
            stats.schemas_written >= 1,
            "expected at least one schema dump (status), got {stats:?}"
        );

        let (fields, body_start) = parse_header(&buf);
        assert_eq!(fields.source, "test-export");

        // Walk the body: TAG_CONNECTED, SCHEMA_BODY + REGISTRY_TABLE
        // frames, then END.
        let (_, part_server, first_table_offset) = parse_first_connected(&buf, body_start);
        assert_eq!(part_server, client.server().get());
        let mut cursor = body_start;
        let mut seen_schema = false;
        let mut seen_table = false;
        let mut seen_end = false;
        while cursor < buf.len() {
            let tag = buf[cursor];
            let len = u32::from_ne_bytes(buf[cursor + 1..cursor + 5].try_into().unwrap()) as usize;
            match tag {
                TAG_CONNECTED => assert_eq!(cursor, body_start),
                TAG_SCHEMA_BODY => seen_schema = true,
                TAG_REGISTRY_TABLE => seen_table = true,
                TAG_END => {
                    seen_end = true;
                    assert_eq!(len, 0);
                }
                other => panic!("unexpected frame tag {other:#x}"),
            }
            cursor += FRAME_HEADER_LEN as usize + len;
        }
        assert!(seen_schema);
        assert!(seen_table);
        assert!(seen_end);

        // first_table_offset must be patched to point at a TAG_REGISTRY_TABLE
        // frame somewhere in the body region.
        assert!(first_table_offset >= body_start as u64);
        let table_off = first_table_offset as usize;
        assert_eq!(buf[table_off], TAG_REGISTRY_TABLE);
        let table_payload_len =
            u32::from_ne_bytes(buf[table_off + 1..table_off + 5].try_into().unwrap()) as usize;
        let payload_start = table_off + FRAME_HEADER_LEN as usize;
        // next_table_offset must be zero (only one table written).
        let next_off = read_u64_ne(&buf, payload_start);
        assert_eq!(next_off, 0);
        // The table should carry exactly one slot, for `status`.
        let slot_count = (table_payload_len - 8) / REGISTRY_SLOT_SIZE as usize;
        assert_eq!(slot_count, 1, "expected one slot for `status`");
        let slot_start = payload_start + 8;
        let slot_id = u16::from_ne_bytes(buf[slot_start..slot_start + 2].try_into().unwrap());
        let slot_offset = read_u64_ne(&buf, slot_start + 2);
        assert_eq!(slot_id, server.record_id("status").get());
        // Slot offset points at the schema-body payload, before our table.
        assert!(slot_offset >= body_start as u64);
        assert!(slot_offset < first_table_offset);
    }

    #[test]
    fn export_captures_query_match_as_txn_tree() {
        let (_dir, server, mut client) = boot();
        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        let handle = client
            .connection_mut()
            .open_query("*", QueryOptions::default())
            .unwrap();
        client.register_query(handle).unwrap();

        write_status_txn(&server, 100, 200);

        let registry = client.schema();
        let channels = client.subscribed_channels();
        let mut buf: Vec<u8> = Vec::new();
        let mut exporter = Exporter::new(
            Cursor::new(&mut buf),
            "test-export",
            registry,
            channels,
            client.server(),
            &client.server_info(),
            None,
            crate::client::session::CaptureStart::empty(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_millis(400);
        let mut got_match = false;
        while std::time::Instant::now() < deadline {
            match client.poll(Some(Duration::from_millis(50))).unwrap() {
                Some(event) => {
                    event.export(&mut exporter).unwrap();
                    if matches!(event, Event::QueryReady { .. }) {
                        got_match = true;
                        break;
                    }
                }
                None => continue,
            }
        }
        assert!(got_match, "did not see a QueryReady event in time");

        let stats = exporter.finish().unwrap();
        assert_eq!(buf[24], 1);
        assert!(
            stats.txn_trees >= 1,
            "expected at least one TXN_TREE: {stats:?}"
        );

        let (_fields, body_start) = parse_header(&buf);
        let mut off = body_start;
        let mut found = false;
        while off < buf.len() {
            let tag = buf[off];
            let len = u32::from_ne_bytes(buf[off + 1..off + 5].try_into().unwrap()) as usize;
            if tag == TAG_TXN_TREE && !found {
                let body = &buf[off + 5..off + 5 + len];
                let count = u16::from_ne_bytes(body[0..2].try_into().unwrap());
                assert_eq!(count, 1);
                let entry = &body[2..];
                let parent_xid = u64::from_ne_bytes(entry[0..8].try_into().unwrap());
                let xid = u64::from_ne_bytes(entry[8..16].try_into().unwrap());
                assert_eq!(parent_xid, 0);
                assert_eq!(xid, 100);
                // flags [24..28], level [28], region_len [29..33].
                let level = entry[28];
                assert_eq!(level, 0, "root transaction is level 0");
                let region_len = u32::from_ne_bytes(entry[29..33].try_into().unwrap()) as usize;
                assert!(region_len > 0);
                found = true;
            }
            off += FRAME_HEADER_LEN as usize + len;
        }
        assert!(found, "no TXN_TREE frame in body");
    }
}
