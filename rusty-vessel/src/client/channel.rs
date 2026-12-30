// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Channel API: subscription handle, per-record event, and registry id.
//!
//! Channels deliver server-side records outside any transaction context.
//! The shape mirrors the query side: `Connection::subscribe(pattern)`
//! returns a [`ChannelSnapshot`] holding one [`ChannelHandle`] per
//! matching server-side channel; `LiveSession::register_channel_view`
//! puts one under a session, which yields its [`ChannelRecord`]s through
//! `Session::poll`.
//!
//! Built on top of [`crate::channel::reader`], which provides the
//! owned-record + auto-checkpoint primitives. This module's wrappers
//! add the channel name (as `Rc<ChannelName>` so records can share it
//! cheaply) and a `Rc<dyn MetaResolver>` for meta resolution; the
//! read/checkpoint lifecycle is fully delegated to the inner reader.

use std::rc::Rc;
use std::time::SystemTime;

use crate::channel::ChannelName;
use crate::channel::reader::{ChannelReader, ChannelRecord as InnerRecord};
use crate::format::{NodeIdx, RecordId, Xid};
use crate::node::remote::{RemoteHandle, RemoteStore};
use crate::node::{FieldDescriptor, MetaResolver, Record, RecordMeta};
use crate::protocol::ServerId;

// ---------------------------------------------------------------------------
// ChannelId - opaque registration token
// ---------------------------------------------------------------------------

/// Identifier for a channel registered with a session. Opaque to
/// consumers; the session uses it to route record events back to the
/// right handle and to support `Session::unregister_channel`. Numbered
/// from the session's one counter, with its queries
/// ([`QueryId`](crate::client::QueryId)), and ordered by number.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct ChannelId {
    pub(crate) id: u64,
}

impl ChannelId {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Reconstruct a `ChannelId` from a raw value previously obtained via
    /// [`Self::id`] - e.g. one round-tripped through the C API or stored
    /// as a plain `u64`. The inverse of [`Self::id`]. An id that names no
    /// registered channel is harmless: lookups simply miss.
    pub fn from_raw(id: u64) -> Self {
        Self { id }
    }
}

// ---------------------------------------------------------------------------
// ChannelHandle - public handle to a subscribed channel
// ---------------------------------------------------------------------------

/// A handle to a subscribed channel. Returned by `Connection::subscribe`
/// (one per matching server-side channel) and `Connection::acquire`, and
/// consumed by `LiveSession::register_channel_view` to put the channel
/// under session multiplexing. Move-only.
///
/// Thin wrapper around the inner crate-private `ChannelReader`: adds
/// the channel name and a store reference for meta resolution. The
/// owned-record + auto-checkpoint lifecycle is handled by the inner
/// reader.
pub struct ChannelHandle {
    name: Option<Rc<ChannelName>>,
    store: Rc<dyn MetaResolver>,
    reader: ChannelReader<RemoteHandle>,
    /// The server the channel was opened on.
    server: ServerId,
}

impl ChannelHandle {
    /// Wrap a freshly-constructed [`ChannelReader`] in the public-
    /// facing handle, attaching the channel's `name`, the store
    /// reference (for [`ChannelRecord::meta`] resolution) and the
    /// `server` it was opened on.
    pub(crate) fn new(
        reader: ChannelReader<RemoteHandle>,
        store: Rc<dyn MetaResolver>,
        name: Option<ChannelName>,
        server: ServerId,
    ) -> Self {
        Self {
            name: name.map(Rc::new),
            store,
            reader,
            server,
        }
    }

    /// The server the channel was opened on.
    pub(crate) fn server(&self) -> ServerId {
        self.server
    }

    /// The name the channel was registered under, spelled as registered,
    /// or `None` for a view opened at a node.
    pub fn name(&self) -> Option<&ChannelName> {
        self.name.as_deref()
    }

    /// Transaction xid this channel is bound to, fixed at its creation.
    /// A channel opened at a transaction carries that transaction's xid.
    pub fn xid(&self) -> Xid {
        self.reader.xid()
    }

    /// Hierarchical level of this channel, fixed at its creation. A
    /// channel opened at a transaction node carries that node's
    /// (possibly non-zero) level.
    pub fn level(&self) -> u8 {
        self.reader.level()
    }

    /// Non-blocking pull of the next record from this channel.
    /// Returns `None` when no record is currently pending. Channel
    /// data is read from shared memory, not a per-channel socket, so
    /// there is no per-channel I/O failure mode; session-level
    /// disconnects surface through `Session::poll` returning `Err`.
    pub fn next_record(&mut self) -> Option<ChannelRecord> {
        let inner = self.reader.next_record()?;
        Some(ChannelRecord {
            name: self.name.clone(),
            xid: self.reader.xid(),
            level: self.reader.level(),
            store: Rc::clone(&self.store),
            data: ChannelRecordData::Live(inner),
        })
    }

    /// Whether the channel's writer closed it and every record has been
    /// read: [`Self::next_record`] will return no more.
    pub fn is_ended(&self) -> bool {
        self.reader.is_ended()
    }

    /// Advance the channel to its current live edge, discarding any
    /// currently-buffered records without delivering them. Subsequent
    /// pulls (direct or via the session poll loop) yield only records
    /// appended after this call. A channel of a past-only subscription
    /// advances to where its past ends instead.
    pub fn fast_forward(&self) {
        self.reader.fast_forward();
    }

    /// Mark the channel's current live edge: a record written before it
    /// is past.
    pub(crate) fn mark_live_edge(&self) {
        self.reader.mark_live_edge();
    }

    /// Mark the channel's current live edge and stop there: a record
    /// written after it is not delivered.
    pub(crate) fn stop_at_live_edge(&self) {
        self.reader.stop_at_live_edge();
    }

    /// Whether every record up to the stop
    /// [`stop_at_live_edge`](Self::stop_at_live_edge) set has been read.
    pub(crate) fn is_stopped(&self) -> bool {
        self.reader.is_stopped()
    }

    /// Whether the record last delivered was written before the mark.
    pub(crate) fn is_past(&self) -> bool {
        self.reader.is_past()
    }
}

// ---------------------------------------------------------------------------
// ChannelSnapshot - what one subscribe found
// ---------------------------------------------------------------------------

/// The channels a pattern matches, as one `Connection::subscribe` found
/// them.
pub struct ChannelSnapshot {
    /// One per channel.
    pub channels: Vec<PublishedChannel>,
    /// The highest publication number the server had assigned. Every
    /// publication above it came after the snapshot.
    pub published_through: u64,
}

/// A channel of a [`ChannelSnapshot`], read from its head when taken.
pub struct PublishedChannel {
    /// The registration's publication number.
    pub publication: u64,
    pub handle: ChannelHandle,
}

// ---------------------------------------------------------------------------
// Publication - one channel publication record
// ---------------------------------------------------------------------------

/// A registration of a channel under a name, as the server published it
/// on its channel publications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publication {
    /// Increasing per server instance, from 1.
    pub publication: u64,
    /// As registered.
    pub name: ChannelName,
    pub xid: Xid,
    /// The channel's head when published. It moves on; acquire the
    /// channel with `Connection::acquire`.
    pub idx: NodeIdx,
}

// ---------------------------------------------------------------------------
// ChannelPublications - the server's publications
// ---------------------------------------------------------------------------

/// The server's channel publications, from
/// `Connection::open_channel_publications`.
pub struct ChannelPublications {
    handle: ChannelHandle,
    layout: PublicationLayout,
}

impl ChannelPublications {
    /// Read the publications through `handle`, resolving their record type
    /// in `store`.
    pub(crate) fn new(handle: ChannelHandle, store: &RemoteStore) -> Self {
        Self {
            handle,
            layout: PublicationLayout::resolve(store),
        }
    }

    /// Read the next publication, or `None` when every one published so
    /// far has been read.
    pub fn next_publication(&mut self) -> Option<Publication> {
        loop {
            let record = self.handle.next_record()?;
            if let Some(publication) = self.layout.decode(&record) {
                return Some(publication);
            }
        }
    }
}

/// The fields of the channel publications' record type, resolved once from
/// the server's schema.
struct PublicationLayout {
    id: RecordId,
    publication: FieldDescriptor,
    xid: FieldDescriptor,
    idx: FieldDescriptor,
    category: FieldDescriptor,
    label: FieldDescriptor,
}

impl PublicationLayout {
    /// Resolve the layout from `store`, which must hold the publications'
    /// record type: a server registers it before it accepts a client.
    fn resolve(store: &RemoteStore) -> Self {
        let meta = store
            .internal_record_type(crate::channel::PUBLICATION_RECORD_NAME)
            .expect("server registered the channel publications' record type");
        let field = |name: &str| {
            meta.field(name)
                .cloned()
                .expect("channel publication record type has its fields")
        };
        Self {
            id: meta.id(),
            publication: field("publication"),
            xid: field("xid"),
            idx: field("idx"),
            category: field("category"),
            label: field("label"),
        }
    }

    /// Decode a publication record, or `None` if it is not one.
    fn decode(&self, record: &ChannelRecord) -> Option<Publication> {
        if record.id() != self.id {
            return None;
        }
        let data = record.data();
        let category = std::str::from_utf8(self.category.read_str(data).ok()?).ok()?;
        let label = std::str::from_utf8(self.label.read_str(data).ok()?).ok()?;
        Some(Publication {
            publication: self.publication.read_u64(data).ok()?,
            name: ChannelName::new(category, (!label.is_empty()).then_some(label))?,
            xid: Xid::new(self.xid.read_u64(data).ok()?)?,
            idx: NodeIdx::new(self.idx.read_u32(data).ok()?)?,
        })
    }
}

// ---------------------------------------------------------------------------
// ChannelRecord - owned single-record event
// ---------------------------------------------------------------------------

/// A single record yielded by a subscribed channel. Owned (no
/// lifetime parameter) so it can be yielded one-at-a-time from a
/// session's event stream and outlive the [`ChannelHandle`] it came
/// from.
///
/// The data backing is source-specific: live records borrow from
/// shared memory and trigger an auto-checkpoint when the last record
/// of a batch drops; offline records (e.g., from an import file)
/// carry an owned heap buffer with no checkpoint logic. Both shapes
/// expose the same public surface.
pub struct ChannelRecord {
    name: Option<Rc<ChannelName>>,
    xid: Xid,
    level: u8,
    store: Rc<dyn MetaResolver>,
    data: ChannelRecordData,
}

/// Source-specific data backing for [`ChannelRecord`]. Private; the
/// public accessors uniformly project across variants.
enum ChannelRecordData {
    /// Live source: data borrows from shared memory through the
    /// inner reader-state Rc, whose Drop performs the auto-checkpoint.
    Live(InnerRecord<RemoteHandle>),
    /// Offline source: data lives in an owned heap buffer.
    Owned {
        id: RecordId,
        timestamp: SystemTime,
        data: Vec<u8>,
    },
}

impl ChannelRecord {
    /// Build an offline-source record from owned data. Used by source
    /// impls that read records from a file or other non-shared-memory
    /// backing.
    pub(crate) fn new_owned(
        name: Option<Rc<ChannelName>>,
        xid: Xid,
        level: u8,
        store: Rc<dyn MetaResolver>,
        id: RecordId,
        timestamp: SystemTime,
        data: Vec<u8>,
    ) -> Self {
        Self {
            name,
            xid,
            level,
            store,
            data: ChannelRecordData::Owned {
                id,
                timestamp,
                data,
            },
        }
    }

    /// The name the source channel was registered under, spelled as
    /// registered, or `None` for a record from a view opened at a node
    /// by `(idx, xid)`.
    pub fn name(&self) -> Option<&ChannelName> {
        self.name.as_deref()
    }

    /// Transaction id of the channel this record came from.
    pub fn xid(&self) -> Xid {
        self.xid
    }

    /// Hierarchical level of the channel this record came from.
    pub fn level(&self) -> u8 {
        self.level
    }

    /// Record-type id.
    pub fn id(&self) -> RecordId {
        match &self.data {
            ChannelRecordData::Live(inner) => inner.id(),
            ChannelRecordData::Owned { id, .. } => *id,
        }
    }

    /// Declared record length, in bytes.
    pub fn length(&self) -> u16 {
        match &self.data {
            ChannelRecordData::Live(inner) => inner.length(),
            ChannelRecordData::Owned { data, .. } => data.len() as u16,
        }
    }

    /// Producer-side timestamp of this record.
    pub fn timestamp(&self) -> SystemTime {
        match &self.data {
            ChannelRecordData::Live(inner) => inner.timestamp(),
            ChannelRecordData::Owned { timestamp, .. } => *timestamp,
        }
    }

    /// Raw record bytes. Live: borrowed from shared memory through
    /// the inner reader-state keepalive. Owned: from the record's
    /// heap buffer. Either way, valid for as long as `self` is alive.
    pub fn data(&self) -> &[u8] {
        match &self.data {
            ChannelRecordData::Live(inner) => inner.data(),
            ChannelRecordData::Owned { data, .. } => data,
        }
    }

    /// Runtime record metadata (schema, name, fields). Resolved
    /// against the underlying store's registry.
    pub fn meta(&self) -> &RecordMeta {
        self.store.resolve_meta(self.id())
    }

    /// View this record in the borrowed [`Record`] shape that the
    /// rest of the codebase uses. Convenience for rendering code
    /// that expects `Record<'_>`.
    pub fn as_record(&self) -> Record<'_> {
        Record {
            id: self.id(),
            length: self.length(),
            timestamp: self.timestamp(),
            data: self.data(),
            meta: self.meta(),
        }
    }
}

impl std::fmt::Display for ChannelRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.as_record(), f)
    }
}
