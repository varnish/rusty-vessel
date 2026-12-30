// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Channel reader yielding owned, self-checkpointing records.
//!
//! [`ChannelReader`] wraps a chain cursor in an `Rc<RefCell<...>>`-
//! based cell, so each record returned by [`ChannelReader::next_record`]
//! is fully owned (no lifetime parameter). The reader tracks
//! outstanding [`ChannelRecord`] values internally; when the last
//! outstanding record drops, the reader's cursor is checkpointed
//! automatically to release any chain nodes the cursor has read past.

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::SystemTime;

use crate::format::{RecordId, Xid};
use crate::node::{ChainCursor, ChainRef, StoreOp, StoreTransfer};

// ---------------------------------------------------------------------------
// ChannelReaderState - inner mutable state shared via Rc<RefCell<>>
// ---------------------------------------------------------------------------

/// Mutable state co-owned by a [`ChannelReader`] and every
/// [`ChannelRecord`] yielded from it. Carries the chain cursor plus a
/// counter of outstanding records; the latter governs when the cursor
/// is safe to checkpoint.
struct ChannelReaderState<S: StoreOp + StoreTransfer> {
    chain: ChainCursor<S>,
    record_count: Cell<usize>,
}

// ---------------------------------------------------------------------------
// ChannelReader - public, self-managing reader
// ---------------------------------------------------------------------------

/// A channel reader that yields owned records. Methods take `&self`
/// and rely on interior mutability via an `Rc<RefCell<...>>`-wrapped
/// chain cursor, so consumers can pull records without holding a
/// `&mut` borrow over the reader.
///
/// The reader auto-checkpoints when the last outstanding
/// [`ChannelRecord`] drops, advancing its cursor anchor and releasing
/// chain nodes the cursor has read past. Consumers never call
/// `checkpoint` directly; the keepalive lifecycle is hidden inside
/// the reader.
///
/// Cheap to clone: each clone shares the same underlying cursor and
/// record-count state. Multiple holders can call
/// [`Self::next_record`] in any order; the `RefCell` serialises the
/// individual calls.
pub struct ChannelReader<S: StoreOp + StoreTransfer> {
    xid: Xid,
    state: Rc<RefCell<ChannelReaderState<S>>>,
}

impl<S: StoreOp + StoreTransfer> ChannelReader<S> {
    /// Build a reader from a chain ref's head and the transaction xid.
    /// Consumes the chain ref; its refcount becomes the cursor's anchor.
    pub fn new(xid: Xid, node_ref: ChainRef<S>) -> Self {
        let chain = node_ref.into_cursor();
        Self {
            xid,
            state: Rc::new(RefCell::new(ChannelReaderState {
                chain,
                record_count: Cell::new(0),
            })),
        }
    }

    /// Transaction xid this reader was opened with.
    pub fn xid(&self) -> Xid {
        self.xid
    }

    /// Hierarchical level of the channel, fixed at its creation. Every
    /// node in the chain shares the anchoring transaction's level, so a
    /// channel opened at a transaction carries that (possibly non-zero)
    /// level.
    pub fn level(&self) -> u8 {
        self.state.borrow().chain.anchor_level()
    }

    /// Yield the next available record, or `None` when nothing is
    /// currently pending. The returned [`ChannelRecord`] is owned;
    /// while it (or any sibling produced from the same reader) is
    /// alive, the reader's cursor anchor stays put, keeping the
    /// record's bytes valid.
    pub fn next_record(&self) -> Option<ChannelRecord<S>> {
        let mut state = self.state.borrow_mut();
        let (id, length, timestamp, data_ptr, data_len) = {
            let record = state.chain.next_record()?;
            // SAFETY: the slice's pointer comes from the chain
            // cursor's currently-anchored node. As long as a
            // ChannelRecord holds an Rc clone of the state with a
            // non-zero record_count, the cursor cannot checkpoint
            // past this node, so the pointer stays valid for the
            // record's lifetime.
            let data_ptr = NonNull::new(record.data.as_ptr() as *mut u8)
                .expect("record data must come from a valid node payload");
            (
                record.id,
                record.length,
                record.timestamp,
                data_ptr,
                record.data.len(),
            )
        };
        state.record_count.set(state.record_count.get() + 1);
        Some(ChannelRecord {
            state: Rc::clone(&self.state),
            id,
            length,
            timestamp,
            data_ptr,
            data_len,
        })
    }

    /// Whether the channel's writer closed it and every record has been
    /// read: no record will follow.
    pub fn is_ended(&self) -> bool {
        self.state.borrow().chain.is_ended()
    }

    /// Mark the channel's current live edge: a record written before it
    /// is past.
    pub(crate) fn mark_live_edge(&self) {
        self.state.borrow_mut().chain.mark_live_edge();
    }

    /// Mark the channel's current live edge and stop there: a record
    /// written after it is not yielded.
    pub(crate) fn stop_at_live_edge(&self) {
        self.state.borrow_mut().chain.stop_at_live_edge();
    }

    /// Whether every record up to the stop
    /// [`stop_at_live_edge`](Self::stop_at_live_edge) set has been read.
    pub(crate) fn is_stopped(&self) -> bool {
        self.state.borrow().chain.is_stopped()
    }

    /// Whether the record last yielded was written before the mark.
    pub(crate) fn is_past(&self) -> bool {
        self.state.borrow().chain.is_past()
    }

    /// Advance to the channel's current live edge, discarding every
    /// currently-buffered record without materialising it or resolving
    /// its metadata. A reader with a stop advances to its stop instead.
    pub fn fast_forward(&self) {
        let mut state = self.state.borrow_mut();
        state.chain.skip_to_end();
        if state.record_count.get() == 0 {
            state.chain.checkpoint();
        }
    }
}

impl<S: StoreOp + StoreTransfer> Clone for ChannelReader<S> {
    fn clone(&self) -> Self {
        Self {
            xid: self.xid,
            state: Rc::clone(&self.state),
        }
    }
}

// ---------------------------------------------------------------------------
// ChannelRecord - owned channel record with auto-checkpoint Drop
// ---------------------------------------------------------------------------

/// A single record yielded by [`ChannelReader::next_record`]. Owned
/// (no lifetime parameter) so it outlives the call that produced it.
///
/// Co-owns the reader's state Rc as a keepalive: while any record is
/// alive, the reader's cursor anchor cannot advance past this
/// record's source node. On the last outstanding record's drop, the
/// reader checkpoints automatically.
pub struct ChannelRecord<S: StoreOp + StoreTransfer> {
    state: Rc<RefCell<ChannelReaderState<S>>>,
    id: RecordId,
    length: u16,
    timestamp: SystemTime,
    data_ptr: NonNull<u8>,
    data_len: usize,
}

impl<S: StoreOp + StoreTransfer> ChannelRecord<S> {
    /// Record-type id.
    pub fn id(&self) -> RecordId {
        self.id
    }

    /// Declared record length, in bytes.
    pub fn length(&self) -> u16 {
        self.length
    }

    /// Producer-side timestamp of this record.
    pub fn timestamp(&self) -> SystemTime {
        self.timestamp
    }

    /// Raw record bytes. Borrowed from shared memory; valid for as
    /// long as `self` is alive (the state keepalive prevents the
    /// reader's cursor anchor from advancing past this node).
    pub fn data(&self) -> &[u8] {
        // SAFETY: `data_ptr` was captured in
        // `ChannelReader::next_record` from a slice into the
        // currently-anchored chain node; the Rc keepalive on
        // `self.state` keeps the node alive for `self`'s lifetime.
        unsafe { std::slice::from_raw_parts(self.data_ptr.as_ptr(), self.data_len) }
    }
}

impl<S: StoreOp + StoreTransfer> Drop for ChannelRecord<S> {
    fn drop(&mut self) {
        // `try_borrow_mut` is defensive against a future accessor on
        // ChannelReader holding a borrow across a record drop. In
        // single-threaded code with the current API surface no such
        // accessor exists; the call always succeeds.
        if let Ok(mut state) = self.state.try_borrow_mut() {
            let n = state.record_count.get() - 1;
            state.record_count.set(n);
            if n == 0 {
                state.chain.checkpoint();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::Channel;
    use crate::format::RecordId;
    use crate::node::local::LocalStoreHandle;
    use crate::node::remote::{RefEvent, RemoteHandle, RemoteStore};
    use crate::protocol::AdoptionOffer;
    use rand::random;
    use std::sync::mpsc;

    fn setup() -> (LocalStoreHandle, RemoteStore, mpsc::Receiver<RefEvent>) {
        crate::node::remote::test_stores(65536, 4096)
    }

    /// Adopt the channel's head node on the client side and build a
    /// fresh [`ChannelReader`] over it. Returns the reader plus the
    /// node idx (used by callers that want to assert refcount events).
    fn build_reader(
        server: &LocalStoreHandle,
        client: &RemoteStore,
        ch: &Channel,
    ) -> (ChannelReader<RemoteHandle>, crate::format::NodeIdx) {
        let server_node = ch.head();
        let node_idx = server_node.idx();
        let node_xid = server_node.xid();
        unsafe { server.inc_chain(node_idx) };
        let client_node = unsafe {
            client.adopt_node(AdoptionOffer {
                xid: node_xid,
                idx: node_idx,
                kind: crate::protocol::RefKind::Chain,
            })
        };
        drop(server_node);
        let reader = ChannelReader::new(ch.xid(), client_node);
        (reader, node_idx)
    }

    #[test]
    fn reader_yields_owned_records() {
        let (server, client, rx) = setup();

        let mut ch = Channel::new(random(), server.clone(), Some(4)).unwrap();
        let id = RecordId::new(1).unwrap();
        ch.write(id, b"record-1").unwrap();
        ch.write(id, b"record-2").unwrap();
        ch.write(id, b"record-3").unwrap();

        let (reader, node_idx) = build_reader(&server, &client, &ch);

        assert_eq!(reader.xid(), ch.xid());

        // next_record takes &self - no `mut` binding needed.
        let r1 = reader.next_record().unwrap();
        assert_eq!(r1.data(), b"record-1");
        let r2 = reader.next_record().unwrap();
        assert_eq!(r2.data(), b"record-2");
        let r3 = reader.next_record().unwrap();
        assert_eq!(r3.data(), b"record-3");
        assert!(reader.next_record().is_none());

        // Records and reader drop here; the final cleanup releases
        // the chain ref. The release event fires when the reader's
        // chain cursor drops (after all ChannelRecord refs gone).
        drop((r1, r2, r3, reader));
        let event = rx.try_recv().unwrap();
        assert!(matches!(event, RefEvent::Release(idx, _) if idx == node_idx));
    }

    #[test]
    fn reader_outlives_handle_via_record_keepalive() {
        let (server, client, _rx) = setup();

        let mut ch = Channel::new(random(), server.clone(), Some(4)).unwrap();
        let id = RecordId::new(1).unwrap();
        ch.write(id, b"hello").unwrap();

        let (reader, _) = build_reader(&server, &client, &ch);
        let record = reader.next_record().unwrap();
        drop(reader);

        // The reader is gone but the record still works - its state
        // keepalive holds the chain cursor alive via the Rc.
        assert_eq!(record.data(), b"hello");
    }

    #[test]
    fn reader_spans_multi_node_chain() {
        let (server, client, _rx) = setup();

        let mut ch = Channel::new(random(), server.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        let data = vec![0xABu8; 2000];
        for _ in 0..10 {
            ch.write(id, &data).unwrap();
        }
        assert!(ch.chain_length() > 1, "test requires multi-node chain");

        let (reader, _) = build_reader(&server, &client, &ch);

        // Drain by iterating - each record drops at end of its
        // block-expression scope, decrementing record_count to zero
        // and firing an auto-checkpoint.
        let mut count = 0;
        while let Some(record) = reader.next_record() {
            assert_eq!(record.data().len(), 2000);
            count += 1;
        }
        assert_eq!(count, 10);
    }

    #[test]
    fn fast_forward_skips_multi_node_backlog() {
        let (server, client, _rx) = setup();

        let mut ch = Channel::new(random(), server.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        let data = vec![0xABu8; 2000];
        for _ in 0..10 {
            ch.write(id, &data).unwrap();
        }
        assert!(ch.chain_length() > 1, "test requires multi-node chain");

        let (reader, _) = build_reader(&server, &client, &ch);

        // Skip the whole multi-node backlog in one call (walks `next` to
        // the last node, then jumps to its front).
        reader.fast_forward();
        assert!(
            reader.next_record().is_none(),
            "backlog must be fully skipped"
        );

        // A record appended afterwards is still delivered.
        ch.write(id, b"after").unwrap();
        let record = reader.next_record().expect("post-fast-forward record");
        assert_eq!(record.data(), b"after");
        assert!(reader.next_record().is_none());
    }

    #[test]
    fn fast_forward_on_empty_channel_then_reads_resume() {
        let (server, client, _rx) = setup();

        let mut ch = Channel::new(random(), server.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        let (reader, _) = build_reader(&server, &client, &ch);

        // Nothing buffered: fast-forward (front == 0) is a safe no-op.
        reader.fast_forward();
        assert!(reader.next_record().is_none());

        // Reads resume normally for records appended afterwards.
        ch.write(id, b"x").unwrap();
        assert_eq!(reader.next_record().unwrap().data(), b"x");
    }

    #[test]
    fn fast_forward_then_record_in_a_fresh_node_is_delivered() {
        let (server, client, _rx) = setup();

        let mut ch = Channel::new(random(), server.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        let backlog = vec![0xABu8; 2000];
        for _ in 0..4 {
            ch.write(id, &backlog).unwrap();
        }
        assert!(ch.chain_length() > 1, "test requires multi-node chain");

        let (reader, _) = build_reader(&server, &client, &ch);
        reader.fast_forward();
        assert!(reader.next_record().is_none(), "backlog fully skipped");

        // The tail node already holds a 2000-byte record and cannot fit
        // another, so this write spills into a fresh node - exactly the
        // boundary where a fast-forwarded reader must follow `next` from
        // its front position to reach the new node.
        let before = ch.chain_length();
        let spilled = vec![0xEEu8; 2000];
        ch.write(id, &spilled).unwrap();
        assert!(
            ch.chain_length() > before,
            "post-fast-forward write must land in a new node"
        );

        let record = reader.next_record().expect("record in the new node");
        assert_eq!(record.data(), &spilled[..]);
        assert!(reader.next_record().is_none());
    }

    #[test]
    fn auto_checkpoint_releases_earlier_nodes_on_record_drop() {
        let (server, client, rx) = setup();

        let mut ch = Channel::new(random(), server.clone(), Some(8)).unwrap();
        let id = RecordId::new(1).unwrap();
        let data = vec![0xCDu8; 2000];
        for _ in 0..10 {
            ch.write(id, &data).unwrap();
        }
        assert!(ch.chain_length() > 1);

        let (reader, _) = build_reader(&server, &client, &ch);

        // Drain. Each record drops between loop iterations; the drop
        // sees record_count == 0 and fires checkpoint internally.
        // Where the cursor crossed a node boundary in the previous
        // iteration, the checkpoint emits a Transfer event to release
        // the now-passed node.
        while reader.next_record().is_some() {}

        // We should observe at least one Transfer event from the
        // auto-checkpoint. Drain the channel and look for one.
        let mut saw_transfer = false;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, RefEvent::Transfer { release: true, .. }) {
                saw_transfer = true;
            }
        }
        assert!(
            saw_transfer,
            "auto-checkpoint must emit a Transfer event when crossing nodes"
        );
    }

    #[test]
    fn reader_ends_once_a_closed_channel_is_drained() {
        let (server, client, _rx) = setup();

        let mut ch = Channel::new(random(), server.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        ch.write(id, b"first").unwrap();
        ch.write(id, b"second").unwrap();
        let (reader, _) = build_reader(&server, &client, &ch);

        while reader.next_record().is_some() {}
        assert!(!reader.is_ended(), "an open channel has not ended");

        ch.write(id, b"last").unwrap();
        drop(ch);
        assert!(!reader.is_ended(), "a record is left to read");
        assert_eq!(reader.next_record().unwrap().data(), b"last");
        assert!(reader.next_record().is_none());
        assert!(reader.is_ended());
    }

    #[test]
    fn reader_ends_after_every_node_of_a_closed_chain() {
        let (server, client, _rx) = setup();

        let mut ch = Channel::new(random(), server.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        let data = vec![0xABu8; 2000];
        for _ in 0..10 {
            ch.write(id, &data).unwrap();
        }
        assert!(ch.chain_length() > 1, "test requires multi-node chain");
        let (reader, _) = build_reader(&server, &client, &ch);
        drop(ch);

        assert!(!reader.is_ended(), "the head node does not end the chain");
        let mut count = 0;
        while reader.next_record().is_some() {
            count += 1;
        }
        assert_eq!(count, 10);
        assert!(reader.is_ended());
    }

    #[test]
    fn closed_empty_channel_reads_as_ended() {
        let (server, client, _rx) = setup();

        let ch = Channel::new(random(), server.clone(), None).unwrap();
        let (reader, _) = build_reader(&server, &client, &ch);
        drop(ch);

        assert!(reader.next_record().is_none());
        assert!(reader.is_ended());
    }

    #[test]
    fn fast_forward_over_a_closed_channel_reads_as_ended() {
        let (server, client, _rx) = setup();

        let mut ch = Channel::new(random(), server.clone(), None).unwrap();
        let id = RecordId::new(1).unwrap();
        let data = vec![0xABu8; 2000];
        for _ in 0..10 {
            ch.write(id, &data).unwrap();
        }
        let (reader, _) = build_reader(&server, &client, &ch);
        drop(ch);

        reader.fast_forward();
        assert!(reader.is_ended());
    }

    /// A writer closing the channel right after its last write, while the
    /// reader polls: the reader reads every record before it sees the end.
    #[test]
    fn reader_reads_every_record_before_the_end() {
        const RECORDS: u32 = 600;

        for _ in 0..50 {
            let (server, client, _rx) = setup();
            let mut ch = Channel::new(random(), server.clone(), None).unwrap();
            let (reader, _) = build_reader(&server, &client, &ch);

            let writer = std::thread::spawn(move || {
                let id = RecordId::new(1).unwrap();
                for i in 0..RECORDS {
                    ch.write(id, &i.to_le_bytes()).unwrap();
                }
            });

            let mut next = 0u32;
            loop {
                while let Some(record) = reader.next_record() {
                    assert_eq!(record.data(), next.to_le_bytes());
                    next += 1;
                }
                if reader.is_ended() {
                    break;
                }
                std::hint::spin_loop();
            }
            writer.join().unwrap();
            assert_eq!(next, RECORDS);
        }
    }

    #[test]
    fn record_keeps_state_alive_until_last_drop() {
        let (server, client, _rx) = setup();

        let mut ch = Channel::new(random(), server.clone(), Some(8)).unwrap();
        let id = RecordId::new(1).unwrap();
        let data = vec![0xCDu8; 2000];
        for _ in 0..10 {
            ch.write(id, &data).unwrap();
        }

        let (reader, _) = build_reader(&server, &client, &ch);

        // Pull two records and stash them; cursor advances across
        // the first node. record_count == 2 prevents checkpoint
        // from firing during these drops.
        let r1 = reader.next_record().unwrap();
        let r2 = reader.next_record().unwrap();

        // Drop r1. record_count goes 2 -> 1; checkpoint does NOT
        // fire because r2 still depends on the anchor's position.
        drop(r1);

        // r2's data is still valid - we can read it.
        assert_eq!(r2.data().len(), 2000);

        // Drop r2. record_count goes 1 -> 0; checkpoint fires now.
        drop(r2);

        // Reader can keep pulling.
        let mut count = 2;
        while reader.next_record().is_some() {
            count += 1;
        }
        assert_eq!(count, 10);
    }
}
