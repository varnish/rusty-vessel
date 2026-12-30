// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Channel publications: the built-in channel on which the server
//! publishes every registration of a channel under a name.

use crate::channel::Channel;
use crate::node::record::VarBudget;

/// Name of the channel publications' record type.
pub(crate) const PUBLICATION_RECORD_NAME: &str = "_channel_publication";

/// Nodes the channel publications retain.
pub(crate) const PUBLICATIONS_BACKLOG_DEPTH: u32 = 4;

crate::rusty_vessel_record!(PublicationRecord {
    name: "_channel_publication",
    doc: "A channel registered under a category and a label.",
    flags: [internal],
    fields: {
        /// The registration's publication number.
        publication: u64,
        xid: u64,
        /// The channel's head when published.
        idx: u32,
        /// The category as registered.
        category: str,
        /// The label as registered, empty for none.
        label: str,
    }
});

impl PublicationRecord {
    /// Whether the record of a category and a label of these lengths, in
    /// characters, fits `channel` whole.
    pub(crate) fn fits(channel: &Channel, category: usize, label: usize) -> bool {
        VarBudget::new(channel.record_payload_budget(), Self::FIXED_SIZE, 2)
            .is_some_and(|mut budget| !budget.grant(category).1 && !budget.grant(label).1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::MAX_CHANNEL_NAME_LEN;
    use crate::node::local::LocalStore;
    use crate::registry::{RecordSpec, RecordTypeRegistry, RegistrationError};

    #[test]
    fn record_name_matches_its_constant() {
        let registry = RecordTypeRegistry::new(LocalStore::new(65536, 4096)).unwrap();
        let record = PublicationRecord::register(&registry).unwrap();
        let meta = registry.store().record_meta(record.id).unwrap();
        assert_eq!(meta.name(), PUBLICATION_RECORD_NAME);
        assert!(meta.is_internal());
    }

    #[test]
    fn fits_tells_whether_a_name_would_be_cut_short() {
        let store = LocalStore::new(65536, 4096);
        let roomy = Channel::new(rand::random(), store.clone(), None).unwrap();
        assert!(PublicationRecord::fits(
            &roomy,
            MAX_CHANNEL_NAME_LEN,
            MAX_CHANNEL_NAME_LEN
        ));
        let small = Channel::new_with_limit(rand::random(), store, None, 128).unwrap();
        assert!(PublicationRecord::fits(&small, 16, 16));
        assert!(!PublicationRecord::fits(&small, 16, MAX_CHANNEL_NAME_LEN));
        assert!(!PublicationRecord::fits(&small, MAX_CHANNEL_NAME_LEN, 16));
    }

    #[test]
    fn a_producer_cannot_take_the_name() {
        let registry = RecordTypeRegistry::new(LocalStore::new(65536, 4096)).unwrap();
        PublicationRecord::register(&registry).unwrap();
        let spec =
            RecordSpec::new(PUBLICATION_RECORD_NAME).format(PublicationRecord::FORMAT_STR.trim());
        assert!(matches!(
            registry.register(spec),
            Err(RegistrationError::SpecMismatch(_))
        ));
    }
}
