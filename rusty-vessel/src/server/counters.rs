// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! The server's statistics counter set.
//!
//! Connection, query and retention events update their slots inline.
//! Occupancy gauges owned by the node store and the retention lanes are
//! sampled once a second by a task on the server runtime, so they trail
//! reality by at most that much. Record tallies arrive through the
//! store's [`RecordStatsSink`] as nodes retire.

use crate::node::local::{RecordStats, RecordStatsSink};

crate::rusty_vessel_counters!(ServerCounters {
    name: "rusty_vessel",
    oneliner: "Rusty Vessel log server",
    order: 60,
    docs: "Statistics for the Rusty Vessel shared memory log server: client \
           connections, open queries, and the shared memory node pool.",
    counters: {
        c_conn_accepted: counter, level: info,
            oneliner: "Client connections accepted",
            docs: "Number of client connections accepted on the listen \
                   socket since start, whether or not the handshake later \
                   succeeded.",
        g_conn: gauge, level: info,
            oneliner: "Client connections established",
            docs: "Number of client connections that have completed the \
                   handshake and are currently being served.",
        c_conn_handshake_fail: counter, level: diag,
            oneliner: "Client handshakes failed",
            docs: "Number of accepted connections closed before completing \
                   the handshake: malformed greeting, version mismatch, \
                   overlong line or timeout.",
        c_conn_error: counter, level: diag,
            oneliner: "Client connections closed on error",
            docs: "Number of established connections closed by the server \
                   because of a protocol violation, a reference count \
                   violation or an I/O error.",
        c_conn_tripped: counter, level: diag,
            oneliner: "Client connections tripped",
            docs: "Number of established connections forcibly disconnected \
                   through the tripwire by the embedding application.",
        c_query: counter, level: info,
            oneliner: "Queries opened",
            docs: "Number of queries opened by clients since start, \
                   including past-replay queries.",
        g_query: gauge, level: info,
            oneliner: "Queries active",
            docs: "Number of queries currently receiving matches.",
        c_query_match_dropped: counter, level: info,
            oneliner: "Query matches dropped",
            docs: "Number of transaction matches discarded because the \
                   owning query's accumulation buffer was full. The client \
                   is told how many it missed in the next batch it receives, \
                   so every drop here is visible to a consumer.",
        c_records: counter, level: info,
            oneliner: "Records logged",
            docs: "Number of log records committed to shared memory, on \
                   transactions and channels alike. Tallied per node and \
                   added when the node fills or its writer closes.",
        c_record_bytes: counter, level: info, format: bytes,
            oneliner: "Record payload bytes logged",
            docs: "Payload bytes of the records counted by c_records, \
                   excluding per-record markers and alignment padding. \
                   Updated on the same schedule as c_records.",
        c_records_oversized: counter, level: diag,
            oneliner: "Records rejected as oversized",
            docs: "Number of records refused because they would consume \
                   more than the record size limit. A record with \
                   variable-length fields is truncated to fit instead and \
                   is not counted here.",
        c_records_truncated: counter, level: diag,
            oneliner: "Records logged truncated",
            docs: "Number of records written with at least one \
                   variable-length field cut to fit the record size limit. \
                   Each such record is also flagged in the log itself, so \
                   a consumer can tell which fields lost data.",
        c_history_pressure_release: counter, level: diag,
            oneliner: "Retained transactions released under pressure",
            docs: "Number of retained past transactions released early \
                   because the node pool ran out of space for live traffic.",
        c_history_expired: counter, level: diag,
            oneliner: "Retained transactions expired",
            docs: "Number of retained past transactions released because \
                   they aged out of the retention window.",
        g_nodes_in_use: gauge, level: info,
            oneliner: "Shared memory nodes in use",
            docs: "Number of nodes currently allocated from the shared \
                   memory pool, for live records, retained history and \
                   connection status slots. Sampled once a second.",
        g_node_capacity: gauge, level: info,
            oneliner: "Shared memory node capacity",
            docs: "Total number of nodes the shared memory pool can hold, \
                   as fixed by the map size and node size at start. Sampled \
                   once a second.",
        g_history_singles: gauge, level: diag,
            oneliner: "Retained single transactions",
            docs: "Number of standalone transactions currently held on the \
                   retention lane for past replay. Sampled once a second.",
        g_history_trees: gauge, level: diag,
            oneliner: "Retained transaction trees",
            docs: "Number of transaction trees currently held on the \
                   retention lane for past replay. Sampled once a second.",
    }
});

impl RecordStatsSink for ServerCounters {
    fn node_retired(&self, stats: RecordStats) {
        self.c_records().add(stats.records as u64);
        self.c_record_bytes().add(stats.bytes as u64);
    }

    fn record_oversized(&self) {
        self.c_records_oversized().inc();
    }

    fn record_truncated(&self) {
        self.c_records_truncated().inc();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_describes_the_set() {
        assert_eq!(ServerCounters::SIZE, ServerCounters::COUNT * 8);
        let v: serde_json::Value =
            serde_json::from_str(ServerCounters::json().to_str().unwrap()).unwrap();
        assert_eq!(v["name"], "rusty_vessel");
        assert_eq!(v["elements"], ServerCounters::COUNT as u64);
    }
}
