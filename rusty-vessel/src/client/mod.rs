// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Consumer-facing client API: connection, live sessions, queries,
//! channels, tripwire, and offline import/export.

mod channel;
mod connection;
mod connector;
mod error;
mod export;
mod import;
mod io;
mod query;
mod session;
pub mod tripwire;

pub use channel::{
    ChannelHandle, ChannelId, ChannelPublications, ChannelRecord, ChannelSnapshot, Publication,
    PublishedChannel,
};
pub use connection::{Connection, ServerInfo};
pub use connector::{Connector, ConnectorState};
pub use error::{ClientError, DisconnectInfo, Result};
pub use export::{ExportError, ExportStats};
pub use import::{ImportError, ImportSession};
pub use query::{Match, QueryHandle, QueryId, QueryRecv};
pub use session::{
    CaptureNote, CaptureSource, ChannelEndReason, ChannelOptions, Event, LiveSession, Session,
    Source, SourceKind,
};

pub use crate::protocol::{ClaimErrorReason, QueryOptions, ReplayMode};
pub use crate::query::QueryExpr;
