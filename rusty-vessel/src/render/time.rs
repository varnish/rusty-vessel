// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Timestamp `Display` adapters.
//!
//! Two newtypes cover the project's default timestamp model:
//! [`Absolute`] for the header, notice, and record lines, [`Delta`] for
//! in-transaction record lines.

use std::fmt;
use std::time::{Duration, SystemTime};

use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;

/// Shared ISO 8601 UTC format with millisecond precision.
pub(crate) const TS_FMT: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");

/// `Display` adapter rendering a [`SystemTime`] as `YYYY-MM-DDTHH:MM:SS.sssZ`.
#[derive(Clone, Copy, Debug)]
pub struct Absolute(pub SystemTime);

impl fmt::Display for Absolute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let dt: OffsetDateTime = self.0.into();
        match dt.to_offset(time::UtcOffset::UTC).format(TS_FMT) {
            Ok(s) => f.pad(&s),
            Err(_) => f.pad("<time fmt error>"),
        }
    }
}

/// ISO 8601 UTC format with microsecond precision, for `%ts` payload
/// fields.
pub(crate) const TS_FMT_MICROS: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]Z");

/// `Display` adapter rendering epoch microseconds as
/// `YYYY-MM-DDTHH:MM:SS.ssssssZ`.
#[derive(Clone, Copy, Debug)]
pub struct AbsoluteMicros(pub i64);

impl fmt::Display for AbsoluteMicros {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let formatted = OffsetDateTime::from_unix_timestamp_nanos(i128::from(self.0) * 1000)
            .ok()
            .and_then(|dt| dt.format(TS_FMT_MICROS).ok());
        match formatted {
            Some(s) => f.pad(&s),
            None => f.pad("<time fmt error>"),
        }
    }
}

/// `Display` adapter rendering `when - anchor` as `+S.sss` (millisecond precision).
///
/// Saturates at zero when `anchor > when` (clock skew).
#[derive(Clone, Copy, Debug)]
pub struct Delta {
    pub when: SystemTime,
    pub anchor: SystemTime,
}

impl fmt::Display for Delta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = self
            .when
            .duration_since(self.anchor)
            .unwrap_or_else(|_| Duration::from_secs(0));
        let total_ms = d.as_millis() as u64;
        let secs = total_ms / 1000;
        let rem_ms = total_ms % 1000;
        f.pad(&format!("+{secs}.{rem_ms:03}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn epoch_ms(ms: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
    }

    #[test]
    fn absolute_epoch() {
        let s = format!("{}", Absolute(SystemTime::UNIX_EPOCH));
        assert_eq!(s, "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn absolute_subsecond() {
        let s = format!("{}", Absolute(epoch_ms(1_700_000_000_789)));
        assert_eq!(s, "2023-11-14T22:13:20.789Z");
    }

    #[test]
    fn absolute_micros_epoch() {
        assert_eq!(
            format!("{}", AbsoluteMicros(0)),
            "1970-01-01T00:00:00.000000Z"
        );
    }

    #[test]
    fn absolute_micros_subsecond() {
        assert_eq!(
            format!("{}", AbsoluteMicros(1_700_000_000_789_123)),
            "2023-11-14T22:13:20.789123Z"
        );
    }

    #[test]
    fn absolute_micros_pre_epoch() {
        assert_eq!(
            format!("{}", AbsoluteMicros(-1)),
            "1969-12-31T23:59:59.999999Z"
        );
    }

    #[test]
    fn absolute_micros_out_of_range() {
        assert_eq!(format!("{}", AbsoluteMicros(i64::MAX)), "<time fmt error>");
    }

    #[test]
    fn delta_zero() {
        let t = epoch_ms(1_000);
        assert_eq!(format!("{}", Delta { when: t, anchor: t }), "+0.000");
    }

    #[test]
    fn delta_subsecond() {
        let anchor = epoch_ms(1_000);
        let when = epoch_ms(1_042);
        assert_eq!(format!("{}", Delta { when, anchor }), "+0.042");
    }

    #[test]
    fn delta_multi_second() {
        let anchor = epoch_ms(1_000);
        let when = epoch_ms(13_456);
        assert_eq!(format!("{}", Delta { when, anchor }), "+12.456");
    }

    #[test]
    fn delta_clock_skew_saturates() {
        let anchor = epoch_ms(2_000);
        let when = epoch_ms(1_000);
        assert_eq!(format!("{}", Delta { when, anchor }), "+0.000");
    }
}
