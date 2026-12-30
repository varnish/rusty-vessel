// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Channels a producer writes records to, and the registry that names
//! them.
//!
//! # Names and patterns
//!
//! A channel is named by a category and, optionally, a label, and
//! displays as `category(label)`, or as `category` without a label. A
//! category matches `[A-Za-z_][A-Za-z0-9_.-]*`. A label is ASCII from `!`
//! to `~` other than `(`, `)`, `*` and `,`. Each is 1 to
//! [`MAX_CHANNEL_NAME_LEN`] characters long. Channels may share a
//! category and a label.
//!
//! A channel pattern is `category(glob,...)`: it matches the channels in
//! `category` whose label one of the globs matches. A glob is a label in
//! which `*` may stand anywhere, for any run of characters, or empty. A
//! channel without a label has the empty label, which only `*` runs and
//! the empty glob match: `category()` matches the channels without a
//! label, and `category(*)` every channel in `category`. A bare
//! `category` is `category(*)`. The registry looks channels up, and
//! patterns match them, ignoring ASCII case.
//!
//! A pattern list is patterns separated by the commas outside
//! parentheses: `backend(a,b),expiry` is two patterns.

mod publications;
pub(crate) mod reader;
pub(crate) mod text;

pub(crate) use publications::PUBLICATION_RECORD_NAME;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::mem::MaybeUninit;
use std::sync::{Arc, RwLock};

use thiserror::Error;

use crate::format::{NodeHeader, RecordId, Xid};
use crate::node::local::{
    LocalStore, LocalStoreHandle, LogTime, NodeError, NodeMut, RecordReservation,
};
use crate::node::{Chain, Ref, RefKindMarker, Tree};
use crate::registry::{RecordTypeRegistry, RegistrationError};

pub type Channel = ChannelCore<Chain>;
pub type TreeChannel = ChannelCore<Tree>;

#[derive(Error, Debug)]
pub enum RegistryError {
    #[error("invalid channel name: {0:?}")]
    InvalidName(String),
    #[error("channel xid already registered: {0}")]
    DuplicateXid(String),
    #[error("channel already has a name, refused: {0}")]
    AlreadyRegistered(String),
    #[error("channel publication write failed")]
    Node(#[from] NodeError),
}

/// Longest channel category or label, in characters.
pub const MAX_CHANNEL_NAME_LEN: usize = 255;

/// Whether `s` is a channel category: `[A-Za-z_][A-Za-z0-9_.-]*`, at most
/// [`MAX_CHANNEL_NAME_LEN`] characters long.
fn is_channel_category(s: &str) -> bool {
    if s.len() > MAX_CHANNEL_NAME_LEN {
        return false;
    }
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Whether `s` is a channel label: 1 to [`MAX_CHANNEL_NAME_LEN`] label
/// characters.
fn is_channel_label(s: &str) -> bool {
    (1..=MAX_CHANNEL_NAME_LEN).contains(&s.len()) && s.chars().all(is_label_char)
}

/// Whether `s` is a glob: label characters and `*`.
fn is_channel_glob(s: &str) -> bool {
    s.chars().all(|c| c == '*' || is_label_char(c))
}

/// Whether `c` may be in a channel label: ASCII from `!` to `~` other
/// than `(`, `)`, `*` and `,`.
fn is_label_char(c: char) -> bool {
    matches!(c, '!'..='~') && !matches!(c, '(' | ')' | '*' | ',')
}

/// A channel's [category and label](self#names-and-patterns). Two names
/// compare as spelled.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChannelName {
    category: String,
    label: Option<String>,
}

impl ChannelName {
    /// Make a channel name, or `None` if `category` or `label` is invalid.
    pub fn new(category: &str, label: Option<&str>) -> Option<Self> {
        (is_channel_category(category) && label.is_none_or(is_channel_label)).then(|| Self {
            category: category.to_string(),
            label: label.map(str::to_string),
        })
    }

    /// Parse the text a channel name displays as, or `None` if it is not
    /// one.
    #[cfg(test)]
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text.split_once('(') {
            None => Self::new(text, None),
            Some((category, label)) => Self::new(category, Some(label.strip_suffix(')')?)),
        }
    }

    pub fn category(&self) -> &str {
        &self.category
    }

    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }
}

impl fmt::Display for ChannelName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.label {
            Some(label) => write!(f, "{}({label})", self.category),
            None => f.write_str(&self.category),
        }
    }
}

/// A category and the labels of the channels in it, as listed. Each
/// label is listed once, `None` for the channels without one, and the
/// category and each label are spelled as the earliest of their
/// channels. A listing sorts its categories, and a category its labels,
/// ignoring ASCII case, `None` first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelCategory {
    category: String,
    labels: Vec<Option<String>>,
}

impl ChannelCategory {
    pub fn category(&self) -> &str {
        &self.category
    }

    pub fn labels(&self) -> &[Option<String>] {
        &self.labels
    }

    /// The category with each of its labels.
    pub fn channel_names(&self) -> impl Iterator<Item = ChannelName> + '_ {
        self.labels.iter().map(|label| ChannelName {
            category: self.category.clone(),
            label: label.clone(),
        })
    }
}

/// List `names`, earliest first, by category.
pub(crate) fn list_categories<'a>(
    names: impl IntoIterator<Item = &'a ChannelName>,
) -> Vec<ChannelCategory> {
    let mut categories = BTreeMap::new();
    for name in names {
        let (_, labels) = categories
            .entry(name.category.to_ascii_lowercase())
            .or_insert_with(|| (name.category.clone(), BTreeMap::new()));
        labels
            .entry(name.label().map(str::to_ascii_lowercase))
            .or_insert_with(|| name.label.clone());
    }
    categories
        .into_values()
        .map(|(category, labels)| ChannelCategory {
            category,
            labels: labels.into_values().collect(),
        })
        .collect()
}

/// A [channel pattern](self#names-and-patterns).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChannelPattern {
    /// In ASCII lowercase.
    category: String,
    /// In ASCII lowercase; at least one.
    globs: Vec<String>,
}

impl ChannelPattern {
    /// Parse `pattern`, or `None` if it is not a channel pattern.
    pub fn new(pattern: &str) -> Option<Self> {
        match pattern.split_once('(') {
            None => Self::from_parts(pattern, &["*"]),
            Some((category, globs)) => {
                let globs: Vec<&str> = globs.strip_suffix(')')?.split(',').collect();
                Self::from_parts(category, &globs)
            }
        }
    }

    /// Parse a [pattern list](self#names-and-patterns) into its
    /// patterns, or return its first part that is not a pattern.
    pub fn parse_list(list: &str) -> Result<Vec<Self>, &str> {
        let mut inside = false;
        list.split(|c| {
            match c {
                '(' => inside = true,
                ')' => inside = false,
                _ => {}
            }
            c == ',' && !inside
        })
        .map(|part| Self::new(part).ok_or(part))
        .collect()
    }

    /// Make the pattern of `category` and `globs`, or `None` if it is not
    /// one.
    pub(crate) fn from_parts(category: &str, globs: &[impl AsRef<str>]) -> Option<Self> {
        let valid = is_channel_category(category)
            && !globs.is_empty()
            && globs.iter().all(|glob| is_channel_glob(glob.as_ref()));
        valid.then(|| Self {
            category: category.to_ascii_lowercase(),
            globs: globs
                .iter()
                .map(|glob| glob.as_ref().to_ascii_lowercase())
                .collect(),
        })
    }

    /// The category, in ASCII lowercase.
    pub fn category(&self) -> &str {
        &self.category
    }

    /// The globs, in ASCII lowercase.
    pub(crate) fn globs(&self) -> &[String] {
        &self.globs
    }

    /// Whether `name` matches the pattern.
    pub fn matches(&self, name: &ChannelName) -> bool {
        if !name.category().eq_ignore_ascii_case(&self.category) {
            return false;
        }
        let label = name.label().unwrap_or_default().to_ascii_lowercase();
        self.globs
            .iter()
            .any(|glob| crate::glob::matches_lowercase(glob, &label))
    }
}

impl fmt::Display for ChannelPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.globs == ["*"] {
            return f.write_str(&self.category);
        }
        write!(f, "{}({})", self.category, self.globs.join(","))
    }
}

type ServerRef<K> = Ref<Arc<LocalStore>, K>;

struct Registration<K: RefKindMarker> {
    /// As registered.
    name: ChannelName,
    publication: u64,
    head: ServerRef<K>,
}

impl<K: RefKindMarker> Registration<K> {
    fn published(&self) -> Published<K> {
        Published {
            publication: self.publication,
            name: self.name.clone(),
            head: self.head.clone(),
        }
    }
}

/// A registered channel as [`ChannelRegistry::snapshot`] found it.
pub(crate) struct Published<K: RefKindMarker> {
    pub publication: u64,
    /// As registered.
    pub name: ChannelName,
    pub head: ServerRef<K>,
}

struct RegistryInner<K: RefKindMarker> {
    /// Keyed by the lowercased category. A category's registrations are
    /// never empty, and run oldest first.
    categories: HashMap<String, Vec<Registration<K>>>,
    /// The lowercased category of each registered xid.
    xids: HashMap<Xid, String>,
    /// The highest publication number assigned; 0 before the first.
    published_through: u64,
    publications: Channel,
}

/// The channels registered in each category. Categories and labels are
/// ASCII case-insensitive.
///
/// Each registration gets a publication number, increasing from 1, and
/// a record on the registry's channel publications.
pub struct ChannelRegistry<K: RefKindMarker> {
    inner: RwLock<RegistryInner<K>>,
    publication_record: publications::PublicationRecord,
}

impl<K: RefKindMarker> ChannelRegistry<K> {
    /// Create a registry, registering the record type of its channel
    /// publications in `record_registry` and allocating their channel in its
    /// store. Fails with `Node(Oversized)` if the store's nodes cannot
    /// hold the publication record of a category and a label
    /// [`MAX_CHANNEL_NAME_LEN`] characters long each.
    pub fn new(record_registry: &RecordTypeRegistry) -> Result<Self, RegistrationError> {
        let publication_record = publications::PublicationRecord::register(record_registry)?;
        let store = record_registry.store().clone();
        let limit = NodeHeader::record_size(store.max_record_payload());
        let publications = Channel::new_with_limit(
            rand::random(),
            store,
            Some(publications::PUBLICATIONS_BACKLOG_DEPTH),
            limit,
        )?;
        if !publications::PublicationRecord::fits(
            &publications,
            MAX_CHANNEL_NAME_LEN,
            MAX_CHANNEL_NAME_LEN,
        ) {
            return Err(RegistrationError::Node(NodeError::Oversized));
        }
        Ok(ChannelRegistry {
            inner: RwLock::new(RegistryInner {
                categories: HashMap::new(),
                xids: HashMap::new(),
                published_through: 0,
                publications,
            }),
            publication_record,
        })
    }

    /// Register `head` under `name` and publish it on the channel
    /// publications.
    fn register(&self, name: ChannelName, head: ServerRef<K>) -> Result<(), RegistryError> {
        let xid = head.xid();
        let mut inner = self.inner.write().unwrap();
        let inner = &mut *inner;
        if inner.xids.contains_key(&xid) {
            return Err(RegistryError::DuplicateXid(name.to_string()));
        }
        let publication = inner.published_through + 1;
        self.publication_record.write(
            &mut inner.publications,
            publication,
            xid.get(),
            head.idx().get(),
            name.category(),
            name.label().unwrap_or_default(),
        )?;
        inner.published_through = publication;
        let key = name.category().to_ascii_lowercase();
        inner.xids.insert(xid, key.clone());
        inner.categories.entry(key).or_default().push(Registration {
            name,
            publication,
            head,
        });
        Ok(())
    }

    fn update(&self, xid: Xid, head: ServerRef<K>) {
        let mut inner = self.inner.write().unwrap();
        let inner = &mut *inner;
        if let Some(key) = inner.xids.get(&xid)
            && let Some(channels) = inner.categories.get_mut(key)
            && let Some(entry) = channels.iter_mut().find(|r| r.head.xid() == xid)
        {
            entry.head = head;
        }
    }

    /// Return the heads of the channels registered in `category` under
    /// `label`.
    pub fn get(&self, category: &str, label: Option<&str>) -> Vec<ServerRef<K>> {
        let inner = self.inner.read().unwrap();
        let same = |registered: Option<&str>| match (registered, label) {
            (Some(registered), Some(label)) => registered.eq_ignore_ascii_case(label),
            (registered, label) => registered == label,
        };
        match inner.categories.get(&category.to_ascii_lowercase()) {
            Some(channels) => channels
                .iter()
                .filter(|r| same(r.name.label()))
                .map(|r| r.head.clone())
                .collect(),
            None => Vec::new(),
        }
    }

    /// Return the channels `pattern` matches, in publication order, with
    /// the highest publication number assigned, both read at once.
    pub(crate) fn snapshot(&self, pattern: &ChannelPattern) -> (Vec<Published<K>>, u64) {
        let inner = self.inner.read().unwrap();
        let channels = match inner.categories.get(pattern.category()) {
            Some(channels) => channels
                .iter()
                .filter(|r| pattern.matches(&r.name))
                .map(Registration::published)
                .collect(),
            None => Vec::new(),
        };
        (channels, inner.published_through)
    }

    /// Return the channel published as `publication` in `category`, or
    /// `None` if it is no longer registered.
    pub(crate) fn acquire(&self, category: &str, publication: u64) -> Option<Published<K>> {
        let inner = self.inner.read().unwrap();
        inner
            .categories
            .get(&category.to_ascii_lowercase())?
            .iter()
            .find(|r| r.publication == publication)
            .map(Registration::published)
    }

    /// Return the head of the channel publications.
    pub(crate) fn publications_head(&self) -> ServerRef<Chain> {
        self.inner.read().unwrap().publications.head()
    }

    /// List the registered channels by category.
    pub fn list_channels(&self) -> Vec<ChannelCategory> {
        let inner = self.inner.read().unwrap();
        list_categories(inner.categories.values().flatten().map(|r| &r.name))
    }

    fn deregister(&self, xid: Xid) {
        let mut inner = self.inner.write().unwrap();
        let key = inner
            .xids
            .remove(&xid)
            .expect("deregister: xid not registered");
        let channels = inner
            .categories
            .get_mut(&key)
            .expect("deregister: a registered xid's category is held");
        channels.retain(|r| r.head.xid() != xid);
        if channels.is_empty() {
            inner.categories.remove(&key);
        }
    }
}

pub struct ChannelCore<K: RefKindMarker> {
    xid: Xid,
    head: Ref<Arc<LocalStore>, K>,
    tail: NodeMut,
    backlog_depth: Option<u32>,
    chain_length: u32,
    store: LocalStoreHandle,
    /// Largest node space a record on this channel may consume. Taken
    /// from the store, but held here so the registry channel can carry
    /// a different one.
    max_record_size: usize,
    /// The payload that fits within `max_record_size`, precomputed
    /// because every variable-length write asks for it.
    record_payload_budget: usize,
    /// The registry this channel is registered in.
    registration: Option<Arc<ChannelRegistry<K>>>,
}

impl<K: RefKindMarker> ChannelCore<K> {
    pub fn new(
        xid: Xid,
        store: LocalStoreHandle,
        backlog_depth: Option<u32>,
    ) -> Result<Self, NodeError> {
        let limit = store.max_record_size();
        Self::new_with_limit(xid, store, backlog_depth, limit)
    }

    /// As [`Self::new`], but with a record size limit of its own rather
    /// than the store's configured one. Still clamped to what a node can
    /// hold, so this can relax the operator's policy but not the
    /// geometry.
    ///
    /// `max_record_size` is a footprint: a record's payload, its marker,
    /// and the rounding to 8 together.
    pub fn new_with_limit(
        xid: Xid,
        store: LocalStoreHandle,
        backlog_depth: Option<u32>,
        max_record_size: usize,
    ) -> Result<Self, NodeError> {
        let tail = store.new_node(xid, 0)?;
        Self::from_node_with_limit(tail, store, backlog_depth, max_record_size)
    }

    /// Create a channel from an existing `NodeMut`.
    /// The node becomes both the head (first node, read end) and
    /// tail (last node, write end) of a new single-node chain.
    pub fn from_node(
        tail: NodeMut,
        store: LocalStoreHandle,
        backlog_depth: Option<u32>,
    ) -> Result<Self, NodeError> {
        let limit = store.max_record_size();
        Self::from_node_with_limit(tail, store, backlog_depth, limit)
    }

    fn from_node_with_limit(
        tail: NodeMut,
        store: LocalStoreHandle,
        backlog_depth: Option<u32>,
        max_record_size: usize,
    ) -> Result<Self, NodeError> {
        let xid = tail.xid();
        let head = tail.as_kind::<K>();
        let max_record_size =
            max_record_size.min(NodeHeader::record_size(store.max_record_payload()));
        let record_payload_budget = NodeHeader::max_body_within(max_record_size);
        Ok(ChannelCore {
            xid,
            head,
            tail,
            backlog_depth,
            chain_length: 1,
            store,
            max_record_size,
            record_payload_budget,
            registration: None,
        })
    }

    pub fn write(&mut self, id: RecordId, data: &[u8]) -> Result<(), NodeError> {
        self.ensure_tail_capacity(data.len())?;
        self.tail.add_record(id, data)
    }

    /// Write a record using a closure that fills the data directly.
    ///
    /// Pre-checks available space and advances to a new tail node if needed,
    /// then calls the closure exactly once via `NodeMut::add_record_with`.
    ///
    /// `now` optionally amortises the emit-time clock read across a burst;
    /// see [`crate::node::local::LogTime`].
    ///
    /// # Safety
    /// The closure must initialize at least as many bytes as it returns.
    pub unsafe fn write_with<F>(
        &mut self,
        id: RecordId,
        max_size: usize,
        now: Option<&mut LogTime>,
        f: F,
    ) -> Result<(), NodeError>
    where
        F: FnOnce(&mut [MaybeUninit<u8>]) -> usize,
    {
        self.ensure_tail_capacity(max_size)?;
        unsafe { self.tail.add_record_with(id, max_size, now, f) }
    }

    /// Reserve space for a record on this channel without publishing
    /// it. Pre-checks available space and advances to a new tail node
    /// if needed, then delegates to `NodeMut::reserve_record`. The
    /// record only becomes visible to readers when `commit()` is
    /// called on the returned `RecordReservation`.
    pub fn reserve_record(
        &mut self,
        id: RecordId,
        max_size: usize,
    ) -> Result<RecordReservation<'_>, NodeError> {
        self.ensure_tail_capacity(max_size)?;
        self.tail.reserve_record(id, max_size)
    }

    /// Reserve space for a record whose final size is not yet known,
    /// handing the caller every byte the tail can give up to this
    /// channel's record size limit.
    ///
    /// Fails exactly where [`Self::reserve_record`] would for `min_size`,
    /// and rolls the tail only when `min_size` itself does not fit - the
    /// surplus is whatever happens to be left over, never a reason to
    /// advance and evict backlog. The reservation's `max_size` reports
    /// what was granted, never less than `min_size`.
    pub fn reserve_record_atleast(
        &mut self,
        id: RecordId,
        min_size: usize,
    ) -> Result<RecordReservation<'_>, NodeError> {
        self.ensure_tail_capacity(min_size)?;
        let room = NodeHeader::max_body(self.tail.space()).min(self.record_payload_budget);
        self.tail.reserve_record(id, room)
    }

    /// Report that the record just written to this channel had a
    /// variable-length field cut to fit. The writer decides truncation
    /// and records it in the payload; this is how the count reaches the
    /// store's statistics sink without anyone re-reading the record.
    pub fn note_truncated(&self) {
        self.store.report_record_truncated();
    }

    /// Largest node space a record written to this channel may consume.
    pub fn max_record_size(&self) -> usize {
        self.max_record_size
    }

    /// Largest payload a record written to this channel may occupy. A
    /// writer with variable-length fields truncates them to fit this;
    /// one without either fits or fails with
    /// [`NodeError::Oversized`].
    pub fn record_payload_budget(&self) -> usize {
        self.record_payload_budget
    }

    /// Prepare the tail to accept a record whose payload is `max_size`
    /// bytes.
    ///
    /// Returns `Err(NodeError::Oversized)` without mutating chain state
    /// when the record would consume more than this channel's limit, so
    /// an impossible request never allocates a fresh tail or evicts
    /// backlog under a bounded depth. Otherwise advances to a new tail
    /// only when the current one lacks room for it.
    ///
    /// Both questions are asked of the same number: what the record
    /// costs a node, marker and rounding included.
    fn ensure_tail_capacity(&mut self, max_size: usize) -> Result<(), NodeError> {
        let footprint = NodeHeader::record_size(max_size);
        if footprint > self.max_record_size {
            self.store.report_record_oversized();
            return Err(NodeError::Oversized);
        }
        if footprint > self.tail.space() {
            self.advance_tail()?;
        }
        Ok(())
    }

    fn advance_tail(&mut self) -> Result<(), NodeError> {
        let new_tail = self.tail.append_node()?;
        self.chain_length += 1;
        if let Some(depth) = self.backlog_depth {
            self.truncate(depth);
        }
        self.tail = new_tail;
        Ok(())
    }

    /// Return a reference to the head (first) node - the read end of the chain.
    pub fn head(&self) -> Ref<Arc<LocalStore>, K> {
        self.head.clone()
    }

    /// Return a reference to the tail (last) node - the write end of the chain.
    pub fn tail(&self) -> Ref<Arc<LocalStore>, K> {
        self.tail.as_kind::<K>()
    }

    /// Mutable access to the tail `NodeMut`. Intended for callers that
    /// need to drive node-level operations directly (e.g. the FFI's
    /// snapshot-driven `commit_reservation`) while the channel retains
    /// responsibility for tail rollover.
    pub fn tail_mut(&mut self) -> &mut NodeMut {
        &mut self.tail
    }

    pub fn xid(&self) -> Xid {
        self.xid
    }

    /// Hierarchical level of this chain.
    pub fn level(&self) -> u8 {
        self.head.level()
    }

    pub fn chain_length(&self) -> u32 {
        self.chain_length
    }

    pub fn truncate(&mut self, max_length: u32) {
        while self.chain_length > max_length {
            self.head = self
                .head
                .next_node()
                .expect("head behind tail must have next");
            self.chain_length -= 1;
        }
        if let Some(ref registry) = self.registration {
            registry.update(self.xid, self.head.clone());
        }
    }

    /// Create a linked child channel with a new xid, at `level`.
    /// The child is linked from the current tail node via `NodeMut::new_linked`.
    pub fn new_linked(&mut self, xid: Xid, level: u8) -> Result<Self, NodeError> {
        let child_tail = self.tail.new_linked(xid, level)?;
        Self::from_node_with_limit(child_tail, self.store.clone(), None, self.max_record_size)
    }

    /// Register this channel in `category`, labelled `label` if given, a
    /// [channel name](self#names-and-patterns), or fail with
    /// `InvalidName`. An xid already registered, in any category, is
    /// refused with `DuplicateXid`. A channel takes one name: once
    /// registered, it refuses another with `AlreadyRegistered`. The
    /// registration is published on the registry's channel publications;
    /// when its record cannot be written, it fails with `Node` and the
    /// name is not registered.
    pub fn register(
        &mut self,
        registry: Arc<ChannelRegistry<K>>,
        category: &str,
        label: Option<&str>,
    ) -> Result<(), RegistryError> {
        let Some(name) = ChannelName::new(category, label) else {
            return Err(RegistryError::InvalidName(match label {
                Some(label) => format!("{category}({label})"),
                None => category.to_string(),
            }));
        };
        if self.registration.is_some() {
            return Err(RegistryError::AlreadyRegistered(name.to_string()));
        }
        registry.register(name, self.head.clone())?;
        self.registration = Some(registry);
        Ok(())
    }
}

impl<K: RefKindMarker> Drop for ChannelCore<K> {
    fn drop(&mut self) {
        if let Some(ref registry) = self.registration {
            registry.deregister(self.xid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::reader::ChannelReader;
    use rand::random;

    fn create_store() -> LocalStoreHandle {
        LocalStore::new(65536, 4096)
    }

    /// The channel name `text` displays.
    fn name(text: &str) -> ChannelName {
        ChannelName::parse(text).unwrap()
    }

    /// The texts the channels `registry` lists display as.
    fn listed(registry: &ChannelRegistry<Chain>) -> Vec<String> {
        let categories = registry.list_channels();
        categories
            .iter()
            .flat_map(ChannelCategory::channel_names)
            .map(|name| name.to_string())
            .collect()
    }

    fn create_registry(store: &LocalStoreHandle) -> ChannelRegistry<Chain> {
        let record_registry = RecordTypeRegistry::new(store.clone()).unwrap();
        ChannelRegistry::new(&record_registry).unwrap()
    }

    fn create_store_with_limit(limit: usize) -> LocalStoreHandle {
        LocalStore::new_with_limit(65536, 4096, limit)
    }

    fn subscribe_reader(ch: &Channel) -> ChannelReader<Arc<LocalStore>> {
        ChannelReader::new(ch.xid(), ch.head())
    }

    #[test]
    fn record_stats_flush_on_rollover_and_close() {
        use crate::node::local::{RecordStats, RecordStatsSink};
        use std::sync::atomic::{AtomicU64, Ordering};

        #[derive(Default)]
        struct Total {
            records: AtomicU64,
            bytes: AtomicU64,
            oversized: AtomicU64,
        }
        impl RecordStatsSink for Total {
            fn node_retired(&self, s: RecordStats) {
                self.records.fetch_add(s.records as u64, Ordering::Relaxed);
                self.bytes.fetch_add(s.bytes as u64, Ordering::Relaxed);
            }
            fn record_oversized(&self) {
                self.oversized.fetch_add(1, Ordering::Relaxed);
            }
        }

        let store = create_store();
        let total = Arc::new(Total::default());
        store.set_record_stats_sink(Arc::clone(&total) as Arc<dyn RecordStatsSink>);
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        let payload = [7u8; 1000];

        // Write until the tail rolls over; the retired node's tally is
        // reported at that moment and the new tail starts from zero.
        let mut written = 0u64;
        while ch.chain_length() == 1 {
            ch.write(id, &payload).unwrap();
            written += 1;
        }
        let flushed = total.records.load(Ordering::Relaxed);
        assert!(flushed > 0, "rollover must report the retired node");
        assert_eq!(flushed + ch.tail_mut().stats().records as u64, written);
        assert_eq!(total.bytes.load(Ordering::Relaxed), flushed * 1000);

        // Oversized rejections report immediately.
        let too_big = vec![0u8; ch.max_record_size() + 1];
        assert!(matches!(ch.write(id, &too_big), Err(NodeError::Oversized)));
        assert_eq!(total.oversized.load(Ordering::Relaxed), 1);

        drop(ch);
        assert_eq!(total.records.load(Ordering::Relaxed), written);
        assert_eq!(total.bytes.load(Ordering::Relaxed), written * 1000);
    }

    #[test]
    fn test_create_channel_and_write() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), Some(4)).unwrap();

        let id = RecordId::new(1).unwrap();
        ch.write(id, b"hello world").unwrap();

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        assert_eq!(record.data(), b"hello world");
        assert_eq!(record.id(), id);
        assert!(reader.next_record().is_none());
    }

    #[test]
    fn test_write_multiple_nodes() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();

        let id = RecordId::new(1).unwrap();
        let data = vec![0xABu8; 2000];
        for _ in 0..10 {
            ch.write(id, &data).unwrap();
        }

        let reader = subscribe_reader(&ch);
        let mut count = 0;
        while let Some(record) = reader.next_record() {
            assert_eq!(record.data().len(), 2000);
            count += 1;
        }
        assert_eq!(count, 10);
    }

    #[test]
    fn test_backlog_advances_and_frees_nodes() {
        let store = create_store();
        let initial_in_use = store.nodes_in_use();
        let mut ch = Channel::new(random(), store.clone(), Some(2)).unwrap();

        let id = RecordId::new(1).unwrap();
        let data = vec![0xCDu8; 2000];

        for _ in 0..40 {
            ch.write(id, &data).unwrap();
        }

        let in_use = store.nodes_in_use();
        assert!(
            in_use <= initial_in_use + 4,
            "Expected at most 4 nodes in use after backlog advances, got {}",
            in_use
        );
    }

    #[test]
    fn oversized_reserve_does_not_mutate_chain() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), Some(2)).unwrap();

        let id = RecordId::new(1).unwrap();
        let data = vec![0xCDu8; 2000];
        for _ in 0..6 {
            ch.write(id, &data).unwrap();
        }
        let chain_len_before = ch.chain_length();
        let nodes_before = store.nodes_in_use();
        let oversized = store.max_record_payload() + 1;

        assert!(matches!(
            ch.reserve_record(id, oversized),
            Err(NodeError::Oversized)
        ));
        assert_eq!(ch.chain_length(), chain_len_before);
        assert_eq!(store.nodes_in_use(), nodes_before);

        let big = vec![0xABu8; oversized];
        assert!(matches!(ch.write(id, &big), Err(NodeError::Oversized)));
        assert_eq!(ch.chain_length(), chain_len_before);
        assert_eq!(store.nodes_in_use(), nodes_before);

        assert!(matches!(
            unsafe { ch.write_with(id, oversized, None, |_| 0) },
            Err(NodeError::Oversized),
        ));
        assert_eq!(ch.chain_length(), chain_len_before);
        assert_eq!(store.nodes_in_use(), nodes_before);
    }

    #[test]
    fn configured_record_size_limit_clamps_down_never_up() {
        let unset = create_store();
        assert_eq!(unset.record_payload_budget(), unset.max_record_payload());

        // The limit counts the record's marker and its rounding, so 512
        // bytes of node buy 504 bytes of payload.
        let capped = create_store_with_limit(512);
        assert_eq!(capped.max_record_size(), 512);
        assert_eq!(capped.record_payload_budget(), 504);

        let greedy = create_store_with_limit(usize::MAX);
        assert_eq!(greedy.record_payload_budget(), greedy.max_record_payload());
    }

    #[test]
    fn a_limit_between_two_records_buys_the_lower_one() {
        // 511 cannot hold a 504-byte payload, whose record is 512, so it
        // buys the same as 504 would.
        let store = create_store_with_limit(511);
        assert_eq!(store.record_payload_budget(), 496);
    }

    #[test]
    fn configured_limit_rejects_without_mutating_chain() {
        let store = create_store_with_limit(512);
        assert!(512 < store.max_record_payload());
        let mut ch = Channel::new(random(), store.clone(), Some(2)).unwrap();
        let id = RecordId::new(1).unwrap();

        let chain_before = ch.chain_length();
        let nodes_before = store.nodes_in_use();
        assert!(matches!(
            ch.write(id, &vec![0xABu8; 505]),
            Err(NodeError::Oversized)
        ));
        assert_eq!(ch.chain_length(), chain_before);
        assert_eq!(store.nodes_in_use(), nodes_before);

        // 504 bytes of payload is a 512-byte record, exactly the limit,
        // so the rejection is off by one byte of payload and not a
        // fencepost in the node geometry.
        ch.write(id, &vec![0xABu8; 504]).unwrap();
    }

    #[test]
    fn reserve_atleast_grants_no_more_than_the_limit() {
        let store = create_store_with_limit(512);
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        let chain_before = ch.chain_length();
        let granted = ch.reserve_record_atleast(id, 16).unwrap().max_size();
        assert_eq!(granted, 504);
        // A fresh tail has far more than that to give, so capping the
        // surplus must not have moved the chain along.
        assert_eq!(ch.chain_length(), chain_before);
    }

    #[test]
    fn reserve_atleast_grants_min_size_even_below_the_limit() {
        let store = create_store_with_limit(512);
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        // Walk the tail down until the room left is under the cap, so
        // the grant is the remainder rather than the limit.
        let mut saw_remainder = false;
        for _ in 0..12 {
            let granted = ch.reserve_record_atleast(id, 16).unwrap().max_size();
            assert!(granted >= 16, "grant {granted} below min_size");
            assert!(granted <= 504, "grant {granted} above the limit");
            saw_remainder |= granted < 504;
            ch.write(id, &vec![0xCDu8; 400]).unwrap();
        }
        assert!(saw_remainder, "never observed a grant below the limit");
    }

    #[test]
    fn linked_child_inherits_the_record_size_limit() {
        let store = create_store_with_limit(512);
        let mut parent = Channel::new(random(), store.clone(), None).unwrap();
        let child = parent.new_linked(random(), parent.level() + 1).unwrap();
        assert_eq!(child.max_record_size(), 512);
        assert_eq!(child.record_payload_budget(), 504);
    }

    #[test]
    fn test_subscriber_keeps_nodes_alive() {
        let store = LocalStore::new(256 * 4096, 4096);
        let mut ch = Channel::new(random(), store.clone(), Some(2)).unwrap();

        let id = RecordId::new(1).unwrap();
        let data = vec![0xEFu8; 2000];

        for _ in 0..5 {
            ch.write(id, &data).unwrap();
        }

        let subscriber = ch.head();

        for _ in 0..10 {
            ch.write(id, &data).unwrap();
        }

        drop(subscriber);

        ch.write(id, &data).unwrap();
    }

    #[test]
    fn test_register_and_find() {
        let store = create_store();
        let registry = create_registry(&store);
        let xid: Xid = random();

        let ch = Channel::new(xid, store.clone(), None).unwrap();
        let head = ch.head();

        registry.register(name("test"), head.clone()).unwrap();
        let results = registry.get("test", None);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].xid(), xid);
        assert_eq!(results[0].idx(), head.idx());
    }

    #[test]
    fn test_find_nonexistent_returns_empty() {
        let registry = create_registry(&create_store());
        assert!(registry.get("nope", None).is_empty());
    }

    #[test]
    fn test_multiple_channels_same_name() {
        let store = create_store();
        let registry = create_registry(&store);
        let xid1: Xid = random();
        let xid2: Xid = random();

        let ch1 = Channel::new(xid1, store.clone(), None).unwrap();
        let ch2 = Channel::new(xid2, store.clone(), None).unwrap();

        registry.register(name("shared"), ch1.head()).unwrap();
        registry.register(name("shared"), ch2.head()).unwrap();

        let results = registry.get("shared", None);
        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|r| r.xid() == xid1));
        assert!(results.iter().any(|r| r.xid() == xid2));
    }

    #[test]
    fn test_duplicate_xid_error() {
        let store = create_store();
        let registry = create_registry(&store);
        let xid: Xid = random();

        let ch = Channel::new(xid, store.clone(), None).unwrap();
        registry.register(name("ch"), ch.head()).unwrap();
        for text in ["ch", "ch(other)", "other"] {
            let result = registry.register(name(text), ch.head());
            assert!(matches!(result, Err(RegistryError::DuplicateXid(_))));
        }
        assert!(registry.get("other", None).is_empty());
    }

    #[test]
    fn test_channel_category_characters() {
        for category in ["a", "_", "Z9", "http.req", "multi-node", "a.-_b"] {
            assert!(is_channel_category(category), "{category:?}");
        }
        for category in ["", "9a", ".a", "-a", "a*", "a b", "a/b", "a(b)", "æ"] {
            assert!(!is_channel_category(category), "{category:?}");
        }
        assert!(is_channel_category(&"n".repeat(MAX_CHANNEL_NAME_LEN)));
        assert!(!is_channel_category(&"n".repeat(MAX_CHANNEL_NAME_LEN + 1)));
    }

    #[test]
    fn test_channel_label_characters() {
        for label in ["a", "9", "10.0.0.1:8080", "www.example.com", "a/b", "!~"] {
            assert!(is_channel_label(label), "{label:?}");
        }
        for label in ["", "a b", "a*", "a,b", "a(b", "a)b", "æ", "a\tb"] {
            assert!(!is_channel_label(label), "{label:?}");
        }
        assert!(is_channel_label(&"n".repeat(MAX_CHANNEL_NAME_LEN)));
        assert!(!is_channel_label(&"n".repeat(MAX_CHANNEL_NAME_LEN + 1)));
    }

    #[test]
    fn test_channel_name_displays_and_parses() {
        let labelled = ChannelName::new("Backend", Some("www.example.com")).unwrap();
        assert_eq!(labelled.to_string(), "Backend(www.example.com)");
        assert_eq!(labelled.category(), "Backend");
        assert_eq!(labelled.label(), Some("www.example.com"));
        assert_eq!(
            ChannelName::parse("Backend(www.example.com)"),
            Some(labelled)
        );
        let unlabelled = ChannelName::new("Events", None).unwrap();
        assert_eq!(unlabelled.to_string(), "Events");
        assert_eq!(unlabelled.category(), "Events");
        assert_eq!(unlabelled.label(), None);
        assert_eq!(ChannelName::parse("Events"), Some(unlabelled));
        for text in ["backend()", "backend(a)b", "backend(a(b))", "(a)", "a b"] {
            assert!(ChannelName::parse(text).is_none(), "{text:?}");
        }
        assert!(ChannelName::new("backend", Some("")).is_none());
        assert!(ChannelName::new("9", Some("a")).is_none());
    }

    #[test]
    fn test_second_name_is_refused() {
        let store = create_store();
        let registry = Arc::new(create_registry(&store));
        let mut ch = Channel::new(random(), store.clone(), Some(2)).unwrap();
        ch.register(Arc::clone(&registry), "a", None).unwrap();
        let result = ch.register(Arc::clone(&registry), "b", None);
        assert!(matches!(result, Err(RegistryError::AlreadyRegistered(_))));
        assert!(registry.get("b", None).is_empty());

        // The backlog depth holds, and the name goes with the channel.
        let id = RecordId::new(1).unwrap();
        for _ in 0..200 {
            ch.write(id, &[0u8; 2000]).unwrap();
        }
        assert_eq!(ch.chain_length(), 2);
        drop(ch);
        assert!(registry.get("a", None).is_empty());
    }

    #[test]
    fn test_invalid_name_error() {
        let store = create_store();
        let registry = Arc::new(create_registry(&store));
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        for (category, label) in [("a*", None), ("a", Some("b(c)")), ("a", Some(""))] {
            let result = ch.register(Arc::clone(&registry), category, label);
            assert!(matches!(result, Err(RegistryError::InvalidName(_))));
        }
        assert!(registry.list_channels().is_empty());
    }

    #[test]
    fn test_names_are_case_insensitive() {
        let store = create_store();
        let registry = Arc::new(create_registry(&store));
        let mut ch1 = Channel::new(random(), store.clone(), None).unwrap();
        let mut ch2 = Channel::new(random(), store.clone(), None).unwrap();

        ch1.register(Arc::clone(&registry), "Events", Some("Main"))
            .unwrap();
        ch2.register(Arc::clone(&registry), "EVENTS", Some("MAIN"))
            .unwrap();
        assert_eq!(registry.get("events", Some("main")).len(), 2);
        assert!(registry.get("events", None).is_empty());
        assert_eq!(listed(&registry), ["Events(Main)"]);

        let result = registry.register(name("eVeNtS(other)"), ch1.head());
        assert!(matches!(result, Err(RegistryError::DuplicateXid(_))));

        drop(ch1);
        assert_eq!(listed(&registry), ["EVENTS(MAIN)"]);
        drop(ch2);
        assert!(registry.get("Events", Some("Main")).is_empty());
    }

    #[test]
    fn test_channel_pattern_form() {
        for pattern in [
            "a",
            "a(*)",
            "a(b)",
            "a(*.b,c*,**)",
            "a.b(10.0.0.1:*)",
            "_x",
            "a()",
            "a(b,)",
            "a(,b)",
        ] {
            assert!(ChannelPattern::new(pattern).is_some(), "{pattern:?}");
        }
        for pattern in [
            "", "*", "a*", "9", "a(b", "a(b)c", "a(b),c", "a b", "a(b c)", "a(b(c))",
        ] {
            assert!(ChannelPattern::new(pattern).is_none(), "{pattern:?}");
        }
        assert_eq!(ChannelPattern::new("A(*)").unwrap().to_string(), "a");
        assert_eq!(ChannelPattern::new("A()").unwrap().to_string(), "a()");
        assert_eq!(
            ChannelPattern::new("A(X*,y)").unwrap().to_string(),
            "a(x*,y)"
        );
    }

    #[test]
    fn test_channel_pattern_list() {
        let texts = |list: &str| -> Vec<String> {
            let patterns = ChannelPattern::parse_list(list).unwrap();
            patterns.iter().map(ToString::to_string).collect()
        };
        assert_eq!(texts("backend(a,b),expiry"), ["backend(a,b)", "expiry"]);
        assert_eq!(texts("a"), ["a"]);
        assert_eq!(texts("a(),b(,x),c(*)"), ["a()", "b(,x)", "c"]);
        for (list, part) in [
            ("", ""),
            (",", ""),
            ("a,", ""),
            (",a", ""),
            ("a,,b", ""),
            ("a(b,c", "a(b,c"),
            ("a(b)c,d", "a(b)c"),
            ("a,b c", "b c"),
            ("a(b(c),d)", "a(b(c)"),
        ] {
            assert_eq!(ChannelPattern::parse_list(list), Err(part), "{list:?}");
        }
    }

    #[test]
    fn test_channel_pattern_matches_case_insensitively() {
        let pattern = ChannelPattern::new("Backend(*.Example.com,x)").unwrap();
        assert_eq!(pattern.category(), "backend");
        assert!(pattern.matches(&name("BACKEND(www.example.COM)")));
        assert!(pattern.matches(&name("backend(X)")));
        assert!(!pattern.matches(&name("backend(www.example.org)")));
        assert!(!pattern.matches(&name("backend")));
        assert!(!pattern.matches(&name("frontend(x)")));
    }

    #[test]
    fn test_channel_pattern_matches_channels_without_a_label() {
        let all = ChannelPattern::new("backend").unwrap();
        let star = ChannelPattern::new("backend(*)").unwrap();
        let unlabelled = ChannelPattern::new("backend()").unwrap();
        let either = ChannelPattern::new("backend(,x)").unwrap();
        let labelled = ChannelPattern::new("backend(x*)").unwrap();
        for (channel, matched) in [
            ("Backend", [true, true, true, true, false]),
            ("backend(9)", [true, true, false, false, false]),
            ("backend(x)", [true, true, false, true, true]),
        ] {
            let channel = name(channel);
            let found = [&all, &star, &unlabelled, &either, &labelled].map(|p| p.matches(&channel));
            assert_eq!(found, matched, "{channel}");
        }
    }

    #[test]
    fn test_snapshot_matches_and_marks_publications() {
        let store = LocalStore::new(1 << 20, 4096);
        let registry = create_registry(&store);
        let ch1 = Channel::new(random(), store.clone(), None).unwrap();
        let ch2 = Channel::new(random(), store.clone(), None).unwrap();
        let ch3 = Channel::new(random(), store.clone(), None).unwrap();
        registry.register(name("a(One)"), ch1.head()).unwrap();
        registry.register(name("A(two)"), ch2.head()).unwrap();
        registry.register(name("b(one)"), ch3.head()).unwrap();

        let (found, through) = registry.snapshot(&ChannelPattern::new("a").unwrap());
        let found: Vec<(u64, String, Xid)> = found
            .iter()
            .map(|p| (p.publication, p.name.to_string(), p.head.xid()))
            .collect();
        assert_eq!(
            found,
            [
                (1, "a(One)".to_string(), ch1.xid()),
                (2, "A(two)".to_string(), ch2.xid())
            ]
        );
        assert_eq!(through, 3);

        let (found, _) = registry.snapshot(&ChannelPattern::new("a(o*)").unwrap());
        assert_eq!(found.len(), 1);
        let (found, through) = registry.snapshot(&ChannelPattern::new("x").unwrap());
        assert!(found.is_empty());
        assert_eq!(through, 3);

        for i in 0..32 {
            let ch = Channel::new(random(), store.clone(), None).unwrap();
            registry
                .register(name(&format!("c({i})")), ch.head())
                .unwrap();
        }
        let publications: Vec<u64> = registry
            .snapshot(&ChannelPattern::new("c").unwrap())
            .0
            .iter()
            .map(|p| p.publication)
            .collect();
        assert_eq!(publications, (4..36).collect::<Vec<u64>>());
    }

    #[test]
    fn test_acquire_by_publication() {
        let store = create_store();
        let registry = Arc::new(create_registry(&store));
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        ch.register(Arc::clone(&registry), "Events", None).unwrap();

        let published = registry.acquire("EVENTS", 1).unwrap();
        assert_eq!(published.head.xid(), ch.xid());
        assert_eq!(published.name, name("Events"));
        assert!(registry.acquire("events", 2).is_none());
        drop(ch);
        assert!(registry.acquire("events", 1).is_none());
    }

    #[test]
    fn test_failed_publication_write_registers_nothing() {
        let store = LocalStore::new(1 << 20, 4096);
        let registry = create_registry(&store);
        let channels: Vec<Channel> = (0..32)
            .map(|_| Channel::new(random(), store.clone(), None).unwrap())
            .collect();
        let mut held = Vec::new();
        while let Ok(node) = Channel::new(random(), store.clone(), None) {
            held.push(node);
        }

        let long = "n".repeat(MAX_CHANNEL_NAME_LEN);
        let mut registered = 0;
        let err = loop {
            match registry.register(name(&format!("c({long})")), channels[registered].head()) {
                Ok(_) => registered += 1,
                Err(err) => break err,
            }
        };
        assert!(matches!(err, RegistryError::Node(NodeError::NoSpace)));
        assert_eq!(registry.get("c", Some(&long)).len(), registered);
        assert_eq!(
            registry.snapshot(&ChannelPattern::new("c").unwrap()).1,
            registered as u64
        );
    }

    #[test]
    fn test_list_channels_by_category_ignoring_case() {
        let store = create_store();
        let registry = Arc::new(create_registry(&store));
        let mut channels = Vec::new();
        for (category, label) in [
            ("b", Some("x")),
            ("C", None),
            ("a", Some("Y")),
            ("a", Some("x")),
            ("A", Some("X")),
            ("A", Some("z")),
            ("a", None),
        ] {
            let mut ch = Channel::new(random(), store.clone(), None).unwrap();
            ch.register(Arc::clone(&registry), category, label).unwrap();
            channels.push(ch);
        }
        let categories = registry.list_channels();
        let categories: Vec<_> = categories.iter().map(ChannelCategory::category).collect();
        assert_eq!(categories, ["a", "b", "C"]);
        assert_eq!(
            listed(&registry),
            ["a", "a(x)", "a(Y)", "a(z)", "b(x)", "C"]
        );
    }

    #[test]
    fn test_update_changes_head() {
        let store = create_store();
        let registry = create_registry(&store);
        let xid: Xid = random();

        let mut ch = Channel::new(xid, store.clone(), None).unwrap();
        registry.register(name("ch"), ch.head()).unwrap();

        // Write enough to create a new node, then advance head via truncation
        let id = RecordId::new(1).unwrap();
        let data = vec![0xABu8; 2000];
        for _ in 0..5 {
            ch.write(id, &data).unwrap();
        }
        let new_head = ch.head();
        registry.update(xid, new_head.clone());

        let results = registry.get("ch", None);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].idx(), new_head.idx());
    }

    #[test]
    fn test_deregister_removes_entry() {
        let store = create_store();
        let registry = create_registry(&store);
        let xid: Xid = random();

        let ch = Channel::new(xid, store.clone(), None).unwrap();
        registry.register(name("gone"), ch.head()).unwrap();
        registry.deregister(xid);
        assert!(registry.get("gone", None).is_empty());
    }

    #[test]
    #[should_panic(expected = "xid not registered")]
    fn test_deregister_unknown_xid_panics() {
        let store = create_store();
        let registry = create_registry(&store);
        let ch = Channel::new(random(), store.clone(), None).unwrap();
        registry.register(name("ch"), ch.head()).unwrap();
        registry.deregister(random());
    }

    #[test]
    fn test_deregister_one_of_many() {
        let store = create_store();
        let registry = create_registry(&store);
        let xid1: Xid = random();
        let xid2: Xid = random();

        let ch1 = Channel::new(xid1, store.clone(), None).unwrap();
        let ch2 = Channel::new(xid2, store.clone(), None).unwrap();

        registry.register(name("multi"), ch1.head()).unwrap();
        registry.register(name("multi"), ch2.head()).unwrap();

        registry.deregister(xid1);
        let results = registry.get("multi", None);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].xid(), xid2);
    }

    #[test]
    fn test_channel_truncate_updates_registry() {
        let store = create_store();
        let registry = Arc::new(create_registry(&store));
        let mut ch = Channel::new(random(), store.clone(), Some(2)).unwrap();
        let xid = ch.xid();

        ch.register(Arc::clone(&registry), "trunc", None).unwrap();

        let initial_idx = ch.head().idx();
        let results = registry.get("trunc", None);
        assert_eq!(results[0].xid(), xid);
        assert_eq!(results[0].idx(), initial_idx);
        drop(results);

        let id = RecordId::new(1).unwrap();
        let data = vec![0xABu8; 2000];
        for _ in 0..20 {
            ch.write(id, &data).unwrap();
        }

        let new_idx = ch.head().idx();
        assert_ne!(initial_idx, new_idx);
        let results = registry.get("trunc", None);
        assert_eq!(results[0].xid(), xid);
        assert_eq!(results[0].idx(), new_idx);
    }

    #[test]
    fn test_drop_channel_deregisters() {
        let store = create_store();
        let registry = Arc::new(create_registry(&store));
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();

        ch.register(Arc::clone(&registry), "ephemeral", None)
            .unwrap();
        assert!(!registry.get("ephemeral", None).is_empty());

        drop(ch);
        assert!(registry.get("ephemeral", None).is_empty());
    }

    #[test]
    fn test_find_returns_live_ref() {
        let store = create_store();
        let registry = Arc::new(create_registry(&store));
        let mut ch = Channel::new(random(), store.clone(), Some(2)).unwrap();

        ch.register(Arc::clone(&registry), "live", None).unwrap();

        // Get a ref from the registry
        let results = registry.get("live", None);
        let head_ref = &results[0];
        let head_idx = head_ref.idx();

        // Write enough to trigger truncation past the original head
        let id = RecordId::new(1).unwrap();
        let data = vec![0xABu8; 2000];
        for _ in 0..20 {
            ch.write(id, &data).unwrap();
        }

        // The channel's head has moved
        assert_ne!(ch.head().idx(), head_idx);

        // But our ref still points at the original node and keeps it alive
        assert_eq!(head_ref.idx(), head_idx);

        // We can still iterate records from the old head
        let reader = ChannelReader::new(ch.xid(), head_ref.clone());
        let mut count = 0;
        while reader.next_record().is_some() {
            count += 1;
        }
        assert!(
            count > 0,
            "should be able to read records from the old head"
        );
    }

    // --- write_with tests ---

    #[test]
    fn test_write_with_basic() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        unsafe {
            ch.write_with(id, 5, None, |buf| {
                buf.as_mut_ptr()
                    .cast::<u8>()
                    .copy_from_nonoverlapping(b"hello".as_ptr(), 5);
                5
            })
            .unwrap();
        }

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        assert_eq!(record.data(), b"hello");
    }

    #[test]
    fn test_write_with_advances_tail() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        // Fill the first node, then write_with should advance to a new one
        let big_data = vec![0xABu8; 2000];
        for _ in 0..5 {
            ch.write(id, &big_data).unwrap();
        }

        unsafe {
            ch.write_with(id, 3, None, |buf| {
                buf[0].write(b'a');
                buf[1].write(b'b');
                buf[2].write(b'c');
                3
            })
            .unwrap();
        }

        let reader = subscribe_reader(&ch);
        let mut count = 0;
        let mut last_data = Vec::new();
        while let Some(r) = reader.next_record() {
            last_data = r.data().to_vec();
            count += 1;
        }
        assert_eq!(count, 6);
        assert_eq!(last_data, b"abc");
    }

    // --- reserve_record / commit tests at the channel level ---

    #[test]
    fn test_reserve_commit_basic() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        let mut r = ch.reserve_record(id, 5).unwrap();
        r.buffer()[0].write(b'h');
        r.buffer()[1].write(b'e');
        r.buffer()[2].write(b'l');
        r.buffer()[3].write(b'l');
        r.buffer()[4].write(b'o');
        // SAFETY: 5 bytes initialised above.
        unsafe { r.commit(5, None) };

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        assert_eq!(record.data(), b"hello");
    }

    #[test]
    fn test_reserve_advances_tail() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        // Fill the first node so reserve_record must roll over.
        let big_data = vec![0xABu8; 2000];
        for _ in 0..5 {
            ch.write(id, &big_data).unwrap();
        }

        let mut r = ch.reserve_record(id, 3).unwrap();
        r.buffer()[0].write(b'a');
        r.buffer()[1].write(b'b');
        r.buffer()[2].write(b'c');
        unsafe { r.commit(3, None) };

        let reader = subscribe_reader(&ch);
        let mut count = 0;
        let mut last_data = Vec::new();
        while let Some(rec) = reader.next_record() {
            last_data = rec.data().to_vec();
            count += 1;
        }
        assert_eq!(count, 6);
        assert_eq!(last_data, b"abc");
    }

    #[test]
    fn reserve_atleast_grants_the_whole_tail_remainder() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        // A fresh channel's tail is empty, so the surplus over a
        // one-byte request is the node's whole record payload.
        let r = ch.reserve_record_atleast(id, 1).unwrap();
        assert_eq!(r.max_size(), store.max_record_payload());
        drop(r);

        // With a record in the tail, the surplus shrinks by exactly the
        // space that record's rounded-up size took.
        ch.write(id, &[0xAB; 100]).unwrap();
        let r = ch.reserve_record_atleast(id, 1).unwrap();
        assert_eq!(
            r.max_size(),
            store.max_record_payload() - NodeHeader::record_size(100)
        );
    }

    #[test]
    fn reserve_atleast_does_not_roll_for_the_surplus() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        // Leave the tail with very little room: a small request still
        // fits, so no new node may be allocated just to offer more.
        let almost = store.max_record_payload() - 64;
        ch.write(id, &vec![0xCD; almost]).unwrap();
        let chain_before = ch.chain_length();
        let nodes_before = store.nodes_in_use();

        let r = ch.reserve_record_atleast(id, 8).unwrap();
        assert!(r.max_size() >= 8);
        assert!(r.max_size() < almost, "surplus came from a fresh node");
        drop(r);
        assert_eq!(ch.chain_length(), chain_before);
        assert_eq!(store.nodes_in_use(), nodes_before);
    }

    #[test]
    fn reserve_atleast_rolls_when_the_minimum_does_not_fit() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        let almost = store.max_record_payload() - 64;
        ch.write(id, &vec![0xCD; almost]).unwrap();
        let chain_before = ch.chain_length();

        // 512 does not fit the 64-byte remainder, so this rolls exactly
        // as `reserve_record` would, and the fresh node's full payload
        // becomes the surplus.
        let r = ch.reserve_record_atleast(id, 512).unwrap();
        assert_eq!(r.max_size(), store.max_record_payload());
        drop(r);
        assert_eq!(ch.chain_length(), chain_before + 1);
    }

    #[test]
    fn reserve_atleast_oversized_is_keyed_to_the_minimum() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        let chain_before = ch.chain_length();
        let nodes_before = store.nodes_in_use();
        assert!(matches!(
            ch.reserve_record_atleast(id, store.max_record_payload() + 1),
            Err(NodeError::Oversized)
        ));
        assert_eq!(ch.chain_length(), chain_before);
        assert_eq!(store.nodes_in_use(), nodes_before);
    }

    #[test]
    fn reserve_atleast_commits_only_what_was_written() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        let mut r = ch.reserve_record_atleast(id, 2).unwrap();
        assert!(r.max_size() > 2);
        r.buffer()[0].write(b'o');
        r.buffer()[1].write(b'k');
        // SAFETY: 2 bytes initialised above.
        unsafe { r.commit(2, None) };

        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        assert_eq!(record.data(), b"ok");
        assert!(reader.next_record().is_none());
    }

    #[test]
    fn test_reserve_drop_without_commit() {
        let store = create_store();
        let mut ch = Channel::new(random(), store.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();

        // Reserve and abandon.
        {
            let mut r = ch.reserve_record(id, 64).unwrap();
            r.buffer()[0].write(b'x');
        }

        // No record visible to readers.
        let reader = subscribe_reader(&ch);
        assert!(reader.next_record().is_none());

        // Next reserve still works and the channel is unchanged.
        let mut r2 = ch.reserve_record(id, 2).unwrap();
        r2.buffer()[0].write(b'o');
        r2.buffer()[1].write(b'k');
        unsafe { r2.commit(2, None) };
        let reader = subscribe_reader(&ch);
        let record = reader.next_record().unwrap();
        assert_eq!(record.data(), b"ok");
    }
}
