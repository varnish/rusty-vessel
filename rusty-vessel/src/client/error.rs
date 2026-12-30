// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::fmt;

use thiserror::Error;

use crate::format::DisconnectReason;
use crate::query::CompileError;

/// Snapshot of the disconnect status sampled from shared memory.
#[derive(Clone, Debug)]
pub struct DisconnectInfo {
    pub reason: DisconnectReason,
    pub message: Option<String>,
}

impl DisconnectInfo {
    /// Whether the server stopped: it shut down, or no reason was
    /// recorded, as when it crashed. Only then can a reconnect reach a new
    /// server instance, and a session reconnects only then. `false` when
    /// the server ended this connection and runs on, and when the reason
    /// is unknown.
    pub fn server_stopped(&self) -> bool {
        match self.reason {
            DisconnectReason::Shutdown | DisconnectReason::NotSet => true,
            DisconnectReason::ProtocolViolation
            | DisconnectReason::ClientDisconnect
            | DisconnectReason::InternalError
            | DisconnectReason::RefCountViolation
            | DisconnectReason::Unknown
            | DisconnectReason::Tripwire
            | DisconnectReason::ConnectionShutdown => false,
        }
    }
}

impl fmt::Display for DisconnectInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reason {
            // No reason was written to the slot, so the server vanished without running its shutdown path.
            DisconnectReason::NotSet => {
                write!(f, "server exited without notice (likely killed or crashed)")?
            }
            other => write!(f, "{:?}", other)?,
        }
        if let Some(msg) = &self.message {
            write!(f, ": {}", msg)?;
        }
        Ok(())
    }
}

#[derive(Error, Debug)]
pub enum ClientError {
    #[error("Handshake error")]
    Handshake(#[from] crate::protocol::HandshakeError),

    #[error("Protocol error")]
    Protocol(#[from] crate::protocol::ProtocolError),

    #[error("Connection timeout")]
    Timeout,

    #[error("IO error")]
    Io(#[from] std::io::Error),

    #[error("Server error: {0}")]
    Server(String),

    /// A `Claim` (acquire a ref by idx+xid) was rejected by the server.
    /// `XidMismatch` means the slot was recycled (stale idx+xid); the
    /// other reasons are transient or a bad index.
    #[error("claim failed: {0:?}")]
    Claim(crate::protocol::ClaimErrorReason),

    /// Structured query diagnostics (parse or compile) produced by the
    /// server.
    #[error("query error:\n{0}")]
    Compile(CompileError),

    #[error("Server disconnected: {0}")]
    Disconnected(DisconnectInfo),

    /// A reconnect in [`Session::poll`](crate::client::Session::poll)
    /// reached the same server instance again: the server ended this
    /// connection and kept running. Carries the disconnect.
    #[error("Expelled by the server: {0}")]
    Expelled(DisconnectInfo),

    /// The session reached a server named `name`, where
    /// [`Session::expect_server_name`](crate::client::Session::expect_server_name)
    /// expects `expected`.
    #[error("Wrong server: {name:?}, expected {expected:?}")]
    WrongServer { name: String, expected: String },

    #[error("Invalid state: {0}")]
    InvalidState(String),

    /// Writing the session's export failed, which ended it.
    #[error("Export error")]
    Export(#[from] crate::client::export::ExportError),

    /// An import's file is not an export this library reads, or is cut
    /// short or malformed.
    #[error("Import error")]
    Import(#[source] crate::client::import::ImportError),

    #[error("Shared memory error: {0}")]
    SharedMemory(String),

    #[error("unknown poller token (not registered or already closed)")]
    UnknownToken,
}

impl ClientError {
    /// Print self to stderr, using a rich representation when one is available
    /// and stderr is a TTY; otherwise prints the `Display` form. Intended as
    /// the single error-exit call from a CLI binary's `main`.
    pub fn eprint_pretty(&self) {
        match self {
            ClientError::Compile(err) => err.eprint(),
            other => eprintln!("{}", crate::ErrorChain(other)),
        }
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

#[cfg(test)]
mod tests {
    use super::ClientError;
    use crate::ErrorChain;
    use std::error::Error;
    use std::io;

    #[test]
    fn a_wrapped_error_is_its_source_and_not_its_message() {
        let e = ClientError::from(io::Error::new(io::ErrorKind::NotFound, "no such file"));
        assert_eq!(e.to_string(), "IO error");
        assert_eq!(e.source().unwrap().to_string(), "no such file");
        assert_eq!(ErrorChain(&e).to_string(), "IO error: no such file");
    }
}
