// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::channel::Channel;
use crate::format::Xid;
use crate::node::local::{LocalChainRef, LocalStoreHandle, LocalTreeRef, NodeError};
use crate::server::query::QueryRegistry;

/// Shared state for a group of related transactions (root + all descendants).
/// Tracks completion via atomic counters. The root counts as one of the
/// spawned transactions. The tree is complete when `finalized == spawned`.
struct TransactionGroup {
    root_head: LocalTreeRef,
    spawned: AtomicU32,
    finalized: AtomicU32,
    query_registry: Arc<QueryRegistry>,
}

impl TransactionGroup {
    /// Report that a transaction has completed. Pushes the match to all
    /// active queries via the registry, increments the finalized counter,
    /// and pushes tree completion if this was the last transaction.
    fn report_completed(&self, head: LocalChainRef) {
        debug_assert!(
            chain_ended(&head),
            "transaction reported before its chain ended"
        );
        self.query_registry.push_finalized_transaction(&head);
        let prev_finalized = self.finalized.fetch_add(1, Ordering::AcqRel);
        if prev_finalized + 1 == self.spawned.load(Ordering::Acquire) {
            self.query_registry.push_completed_tree(&self.root_head);
        }
    }
}

/// Whether the chain starting at `head` has ended: its final node is
/// marked as ending it.
fn chain_ended(head: &LocalChainRef) -> bool {
    let mut node = head.as_view();
    while let Some(next) = node.next_node() {
        node = next;
    }
    node.ends_chain()
}

/// A mutable transaction - the writer-side interface for logging records
/// within a hierarchical transaction tree.
///
/// Wraps a [`Channel`] with level tracking and tree completion semantics.
/// Records are written via [`channel_mut()`](TransactionMut::channel_mut).
/// Child transactions are created via [`spawn_child()`](TransactionMut::spawn_child).
///
/// Finalization happens automatically on [`Drop`] - the channel is closed,
/// marking its last node, then matches are pushed to active queries in the
/// [`QueryRegistry`], and if this is the last transaction in the tree to
/// finalize, tree-completion matches are also pushed.
pub struct TransactionMut {
    /// Dropped by hand in [`Drop`], ahead of the report.
    channel: ManuallyDrop<Channel>,
    group: Arc<TransactionGroup>,
}

impl TransactionMut {
    /// Create a root transaction at `level`.
    pub fn new_root(
        xid: Xid,
        level: u8,
        store: LocalStoreHandle,
        query_registry: Arc<QueryRegistry>,
    ) -> Result<Self, NodeError> {
        // Allocate the first node and take a TreeRef before wrapping
        // in Channel. The TreeRef is needed for delivery with context
        // (Channel only exposes ChainRefs).
        let tail = store.new_node(xid, level)?;
        let root_head: LocalTreeRef = (*tail).clone();
        let channel = ManuallyDrop::new(Channel::from_node(tail, store, None)?);
        let group = Arc::new(TransactionGroup {
            root_head,
            spawned: AtomicU32::new(1),
            finalized: AtomicU32::new(0),
            query_registry,
        });
        Ok(TransactionMut { channel, group })
    }

    /// Transaction ID.
    pub fn xid(&self) -> Xid {
        self.channel.xid()
    }

    /// Node index of this transaction's chain head. Paired with [`xid`],
    /// this is the `(idx, xid)` a reader uses to open a live channel view
    /// of the transaction while it is still being built.
    ///
    /// [`xid`]: Self::xid
    pub fn idx(&self) -> crate::format::NodeIdx {
        self.channel.head().idx()
    }

    /// The level this transaction was opened at.
    pub fn level(&self) -> u8 {
        self.channel.level()
    }

    /// Access the underlying channel for writing records.
    pub fn channel_mut(&mut self) -> &mut Channel {
        &mut self.channel
    }

    /// Spawn a child transaction at `level`, linked from the current tail
    /// node.
    pub fn spawn_child(&mut self, xid: Xid, level: u8) -> Result<TransactionMut, NodeError> {
        let child_channel = self.channel.new_linked(xid, level)?;
        self.group.spawned.fetch_add(1, Ordering::Release);
        Ok(TransactionMut {
            channel: ManuallyDrop::new(child_channel),
            group: Arc::clone(&self.group),
        })
    }
}

impl Drop for TransactionMut {
    fn drop(&mut self) {
        let head = self.channel.head();
        // SAFETY: `channel` is dropped here only, and not used after.
        unsafe { ManuallyDrop::drop(&mut self.channel) };
        self.group.report_completed(head);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::local::LocalStore;
    use crate::query::CompiledQuery;
    use crate::registry::RecordTypeRegistry;
    use crate::server::query::QuerySettings;

    fn setup() -> (
        LocalStoreHandle,
        Arc<QueryRegistry>,
        Arc<RecordTypeRegistry>,
    ) {
        let store = LocalStore::new(65536, 4096);
        let record_registry = Arc::new(RecordTypeRegistry::new(store.clone()).unwrap());
        let registry = Arc::new(QueryRegistry::new(1024, Arc::clone(&record_registry)));
        (store, registry, record_registry)
    }

    fn match_all(rr: &RecordTypeRegistry) -> CompiledQuery {
        crate::query::compile("", rr).expect("empty query compiles cleanly")
    }

    #[test]
    fn root_transaction_creation() {
        let (store, registry, _rr) = setup();
        let xid = Xid::new(1).unwrap();

        let tx = TransactionMut::new_root(xid, 1, store, registry).unwrap();
        assert_eq!(tx.xid(), xid);
        assert_eq!(tx.level(), 1);
    }

    #[test]
    fn spawn_child_takes_the_level_given() {
        let (store, registry, _rr) = setup();
        let xid = Xid::new(1).unwrap();
        let child_xid = Xid::new(2).unwrap();

        let mut root = TransactionMut::new_root(xid, 1, store, registry).unwrap();
        let mut child = root.spawn_child(child_xid, 2).unwrap();
        assert_eq!(child.xid(), child_xid);
        assert_eq!(child.level(), 2);

        // A child at its parent's level.
        let continued = child.spawn_child(Xid::new(3).unwrap(), 2).unwrap();
        assert_eq!(continued.level(), 2);
    }

    #[test]
    fn drop_pushes_match_to_query() {
        let (store, registry, rr) = setup();
        let query = registry.register(
            QuerySettings {
                with_context: false,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(&rr),
        );
        let xid = Xid::new(1).unwrap();

        {
            let _tx = TransactionMut::new_root(xid, 0, store, registry.clone()).unwrap();
        }

        // Drop should push a match without context
        let (matches, _) = query.drain().expect("matches");
        assert_eq!(matches.len(), 1);
        assert!(matches[0].context.is_none());
    }

    #[test]
    fn drop_pushes_context_match_when_tree_complete() {
        let (store, registry, rr) = setup();
        let query = registry.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(&rr),
        );
        let xid = Xid::new(1).unwrap();

        {
            let _tx = TransactionMut::new_root(xid, 0, store, registry.clone()).unwrap();
        }

        // Root-only transaction: tree is immediately complete
        let (matches, _) = query.drain().expect("matches");
        assert_eq!(matches.len(), 1);
        assert!(matches[0].context.is_some());
    }

    #[test]
    fn child_before_root_completes_tree() {
        let (store, registry, rr) = setup();
        let plain_q = registry.register(
            QuerySettings {
                with_context: false,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(&rr),
        );
        let context_q = registry.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(&rr),
        );

        let mut root =
            TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, registry.clone()).unwrap();
        let child = root
            .spawn_child(Xid::new(2).unwrap(), root.level() + 1)
            .unwrap();

        // Drop child first
        drop(child);

        // Child drop: 1 plain match, no context match yet
        let (plain, _) = plain_q.drain().expect("matches");
        assert_eq!(plain.len(), 1);
        assert!(context_q.drain().is_none());

        // Drop root
        drop(root);

        // Root drop: 1 more plain, and now context (tree) is complete
        let (plain, _) = plain_q.drain().expect("matches");
        assert_eq!(plain.len(), 1);
        let (contexts, _) = context_q.drain().expect("matches");
        assert_eq!(contexts.len(), 1);
    }

    #[test]
    fn root_before_child_completes_tree() {
        let (store, registry, rr) = setup();
        let plain_q = registry.register(
            QuerySettings {
                with_context: false,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(&rr),
        );
        let context_q = registry.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(&rr),
        );

        let mut root =
            TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, registry.clone()).unwrap();
        let child = root
            .spawn_child(Xid::new(2).unwrap(), root.level() + 1)
            .unwrap();

        // Drop root first
        drop(root);

        // Root drop: 1 plain match, no context match yet
        let (plain, _) = plain_q.drain().expect("matches");
        assert_eq!(plain.len(), 1);
        assert!(context_q.drain().is_none());

        // Drop child
        drop(child);

        // Child drop: 1 more plain match, and context (tree) is complete
        let (plain, _) = plain_q.drain().expect("matches");
        assert_eq!(plain.len(), 1);
        let (contexts, _) = context_q.drain().expect("matches");
        assert_eq!(contexts.len(), 1);
    }

    #[test]
    fn multiple_children_tree_complete_when_all_finalized() {
        let (store, registry, rr) = setup();
        let plain_q = registry.register(
            QuerySettings {
                with_context: false,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(&rr),
        );
        let context_q = registry.register(
            QuerySettings {
                with_context: true,
                buffer_capacity: 1024,
                ..Default::default()
            },
            match_all(&rr),
        );

        let mut root =
            TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, registry.clone()).unwrap();
        let child1 = root
            .spawn_child(Xid::new(2).unwrap(), root.level() + 1)
            .unwrap();
        let child2 = root
            .spawn_child(Xid::new(3).unwrap(), root.level() + 1)
            .unwrap();
        let child3 = root
            .spawn_child(Xid::new(4).unwrap(), root.level() + 1)
            .unwrap();

        // Drop root and two children
        drop(root);
        drop(child1);
        drop(child2);

        let (plain, _) = plain_q.drain().expect("matches");
        assert_eq!(plain.len(), 3);
        assert!(context_q.drain().is_none()); // child3 still alive

        // Drop last child
        drop(child3);

        let (plain, _) = plain_q.drain().expect("matches");
        assert_eq!(plain.len(), 1);
        let (contexts, _) = context_q.drain().expect("matches");
        assert_eq!(contexts.len(), 1); // tree now complete
    }

    #[test]
    fn no_queries_means_no_crash() {
        let (store, registry, _rr) = setup();
        // No queries registered - dropping transactions should be fine
        let xid = Xid::new(1).unwrap();
        let _tx = TransactionMut::new_root(xid, 0, store, registry).unwrap();
    }

    // Regression test for the race in `TransactionGroup::report_completed`
    // where `fetch_add` and the subsequent `load` were split, letting every
    // concurrent finalizer observe `finalized == spawned` and each push a
    // tree-completion match. With N transactions finalizing in parallel the
    // consumer could receive up to N duplicates of the same tree.
    #[test]
    fn concurrent_finalize_does_not_duplicate_tree_match() {
        use std::sync::Barrier;

        const N_CHILDREN: usize = 7;
        const ITERATIONS: usize = 200;

        for iter in 0..ITERATIONS {
            let (store, registry, rr) = setup();
            let context_q = registry.register(
                QuerySettings {
                    with_context: true,
                    buffer_capacity: 1024,
                    ..Default::default()
                },
                match_all(&rr),
            );

            let mut root =
                TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, registry.clone()).unwrap();
            let mut txs: Vec<TransactionMut> = Vec::with_capacity(N_CHILDREN + 1);
            for i in 0..N_CHILDREN {
                txs.push(
                    root.spawn_child(Xid::new(2 + i as u64).unwrap(), root.level() + 1)
                        .unwrap(),
                );
            }
            txs.push(root);

            let n_threads = txs.len();
            let barrier = Arc::new(Barrier::new(n_threads));
            let handles: Vec<_> = txs
                .into_iter()
                .map(|tx| {
                    let b = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        b.wait();
                        drop(tx);
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }

            let (contexts, _) = context_q.drain().unwrap_or_else(|| {
                panic!("iter {iter}: expected one tree-completion match, got none")
            });
            assert_eq!(
                contexts.len(),
                1,
                "iter {iter}: expected exactly one tree-completion match, got {}",
                contexts.len(),
            );
        }
    }

    #[test]
    fn drop_ends_the_chain_before_reporting() {
        let (store, registry, rr) = setup();
        rr.register(crate::registry::RecordSpec::new("marker").format("%u8:flag"))
            .unwrap();
        let mut tx = TransactionMut::new_root(Xid::new(1).unwrap(), 0, store, registry).unwrap();
        let id = crate::format::RecordId::new(2).unwrap();
        while tx.channel_mut().chain_length() < 3 {
            tx.channel_mut().write(id, &[0u8; 2000]).unwrap();
        }
        let head = tx.channel_mut().head();
        assert!(!chain_ended(&head));

        // The report in drop asserts the chain has ended (debug builds).
        drop(tx);
        assert!(chain_ended(&head));
    }

    #[test]
    fn write_records_through_channel() {
        let (store, registry, rr) = setup();
        rr.register(crate::registry::RecordSpec::new("marker").format("%u8:flag"))
            .unwrap();

        let xid = Xid::new(1).unwrap();
        let mut tx = TransactionMut::new_root(xid, 0, store, registry).unwrap();

        // Write a raw record through the channel
        let id = crate::format::RecordId::new(2).unwrap();
        tx.channel_mut().write(id, &[42u8]).unwrap();

        // Verify the record is readable via the head
        let head = tx.channel_mut().head();
        let mut chain = head.into_cursor();
        let record = chain.next_record().unwrap();
        assert_eq!(record.data, &[42u8]);
    }
}
