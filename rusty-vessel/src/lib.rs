// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

// Linux is the production platform; FreeBSD and macOS build and run for
// development. Adding a platform means adding it here and checking every
// cfg gate in util.rs and server/mod.rs against it.
#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
compile_error!("This crate supports Linux, FreeBSD and macOS.");

pub mod client;
pub mod server;

pub(crate) mod transfer_fd;

pub(crate) mod protocol;
pub(crate) mod util;

pub mod query;

pub(crate) mod glob;

pub mod channel;
pub mod node;
pub mod registry;
pub mod transaction;

pub mod format;
pub use format::FORMAT_VERSION;

/// The version of this crate.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Displays an error followed by each of its sources, joined by `": "`,
/// for where this crate prints an error of its own whole.
pub(crate) struct ErrorChain<'a>(pub(crate) &'a (dyn std::error::Error + 'a));

impl std::fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(e) = source {
            write!(f, ": {e}")?;
            source = e.source();
        }
        Ok(())
    }
}

pub mod export_format;

pub mod render;

mod macros;

pub mod counters;

/// Items referenced by `#[macro_export]` macros must live here and be
/// addressed as `$crate::__macro_support::...` so expansion in a consumer
/// crate does not require that crate to depend on the underlying source;
/// not part of the public API.
#[doc(hidden)]
pub mod __macro_support {
    pub use crate::channel::text::{write_text_fmt, write_text_fmt_split};
    pub use crate::format::RecordId;
    pub use paste::paste;
}
