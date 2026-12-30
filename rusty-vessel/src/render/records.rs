// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! `Display` adapters for transaction / record / notice lines.
//!
//! Four line shapes, each carrying a two-column flag field between its
//! marker and its timestamp: `P` when the line opens an event from the
//! past, then `T` when the line's record lost data to truncation, each
//! blank otherwise. Only a header and a standalone record line open an
//! event, and only the two record-carrying shapes have a record:
//!
//! - [`TxnHeader`] - `*<depth+1> P_ <abs-ts> #<xid> << level=N [label] >>`
//! - [`TxnLine`] - `-<depth+1> _T +S.sss <name> <body>` (compact: the
//!   short delta frees space for the name, and the body lands on the same
//!   column as the other lines' identity)
//! - [`NoticeLine`] - `! __ <abs-ts> << <body> >>`
//! - [`RecordLine`] - `= PT <abs-ts> <@channel|#xid> <name> <body>` (any
//!   record outside a transaction chain, channel or standalone; a record
//!   of a registered channel is told apart by its `@{channel}` identity,
//!   not the marker)
//!
//! Column positions derive from the field widths in [`layout`], so the
//! grid is tuned in one place. The `<@channel|#xid>` identity token is one
//! rule shared by [`TxnHeader`] and [`RecordLine`] through
//! `RecordIdentity`, so the two cannot drift.
//!
//! The marker convention (`*` header, `-` in-txn record, `=` record,
//! `!` notice) is internal; consumers compose the types directly.

use std::fmt::{self, Write as _};
use std::time::SystemTime;

use crate::channel::ChannelName;
use crate::client::ChannelRecord;
use crate::node::Record;
use crate::node::RecordMeta;
use crate::node::record::render_display;
use crate::render::time::{Absolute, Delta};

/// Repeats `c` `n` times into `f`.
fn write_repeat(f: &mut fmt::Formatter<'_>, c: char, n: usize) -> fmt::Result {
    for _ in 0..n {
        f.write_char(c)?;
    }
    Ok(())
}

/// Column layout for the rendered line family. Every line is
/// `marker · flag · timestamp · id · name · payload`, single-space
/// separated.
/// The field *widths* are the tuning knobs; the `COL_*` positions are
/// derived from them, so adjusting one width reflows the whole grid and
/// nothing hard-codes an absolute column. Comments give the value each
/// constant takes with the defaults.
pub mod layout {
    /// The ISO-8601 timestamp's intrinsic rendered width; [`TS_W`] must be
    /// at least this so the stamp never overflows its field. `24`.
    pub const ISO_TS_W: usize = 24;

    /// Marker-glyph field (`*`/`-`/`!`/`=`), padded to this width. `3`.
    pub const MARKER_W: usize = 3;
    /// Per-line flag field: [`PAST_FLAG`](super::PAST_FLAG) when the
    /// line opens an event from the past, then
    /// [`TRUNCATED_FLAG`](super::TRUNCATED_FLAG) when the line's record
    /// lost data to truncation, each a blank otherwise. One column per
    /// flag, so the flags form a gutter to scan down. `2`.
    pub const FLAG_W: usize = 2;
    /// Column the timestamp field starts at, absolute or delta. `7`.
    pub const COL_TIME: usize = MARKER_W + 1 + FLAG_W + 1;
    /// Absolute-timestamp field: a *minimum* width the ISO stamp is padded
    /// out to. Wider than the stamp's [`ISO_TS_W`] so the content columns
    /// after it get more room - in particular so the compact in-txn name
    /// field ([`TXN_NAME_W`]) reaches 17. Its slack is also what pays for
    /// [`FLAG_W`], leaving every column from [`COL_ID`] on where it was. `27`.
    pub const TS_W: usize = 27;
    /// Identity column (`#{xid}` / `@{channel}`) width. `14`.
    pub const ID_W: usize = 14;
    /// Record-name column width on absolute-timestamp lines. `14`.
    pub const NAME_W: usize = 14;
    /// Delta-timestamp field on the compact in-transaction line; sized for
    /// `+9999.999` (~2.8 h) so the name below stays under the stamp's `T`. `9`.
    pub const DELTA_W: usize = 9;

    /// First content column: the identity on absolute-timestamp lines, and
    /// where the compact in-txn line's payload is made to land. `35`.
    pub const COL_ID: usize = COL_TIME + TS_W + 1;
    /// Name column on absolute-timestamp lines; also where the header's
    /// `<< … >>` body begins. `50`.
    pub const COL_NAME: usize = COL_ID + ID_W + 1;
    /// Payload column on absolute-timestamp lines. `65`.
    pub const COL_PAYLOAD: usize = COL_NAME + NAME_W + 1;

    /// Name field on the compact in-txn line, sized so its payload lands on
    /// [`COL_ID`]: the short delta frees the space the name moves into.
    /// With a record identity, the identity takes this field and the name
    /// moves to [`COL_ID`]. Equals `TS_W - DELTA_W - 1`. `17`.
    pub const TXN_NAME_W: usize = COL_ID - (COL_TIME + DELTA_W + 1 + 1);

    /// Tuning guard: the stamp must fit its field, and the delta field must
    /// leave room to reach the identity column.
    const _: () = assert!(
        TS_W >= ISO_TS_W,
        "TS_W must be at least the 24-char ISO-8601 timestamp width",
    );
    const _: () = assert!(
        COL_ID > COL_TIME + DELTA_W + 1 + 1,
        "DELTA_W too wide for COL_ID: compact in-txn name field underflows",
    );
}

/// Writes the marker for nesting `n`: the glyph `n` times, or past
/// [`layout::MARKER_W`] the glyph, `n` and the glyph again (`*4*`). Pads
/// the marker field to [`layout::MARKER_W`], then emits the single
/// field-separator space, so the timestamp that follows starts at a fixed
/// column however deep the marker nests, until `n` takes two digits.
fn write_marker(f: &mut fmt::Formatter<'_>, glyph: char, n: usize) -> fmt::Result {
    let width = if n > layout::MARKER_W {
        write!(f, "{glyph}{n}{glyph}")?;
        2 + n.checked_ilog10().map_or(1, |d| d as usize + 1)
    } else {
        write_repeat(f, glyph, n)?;
        n
    };
    write_repeat(f, ' ', layout::MARKER_W.saturating_sub(width))?;
    f.write_char(' ')
}

/// The glyph a line's flag field carries, first, when the line opens an
/// event from the past. Other lines leave the column blank.
pub const PAST_FLAG: char = 'P';

/// The glyph a line's flag field carries, second, when its record lost
/// data to truncation. Lines that carry no record leave the column blank.
pub const TRUNCATED_FLAG: char = 'T';

/// Writes the flag field and the field-separator space after it, so the
/// timestamp starts at [`layout::COL_TIME`] whatever the flags.
fn write_flags(f: &mut fmt::Formatter<'_>, past: bool, flag: Option<char>) -> fmt::Result {
    f.write_char(if past { PAST_FLAG } else { ' ' })?;
    f.write_char(flag.unwrap_or(' '))?;
    f.write_char(' ')
}

/// The identity token every detached line shape agrees on: `@{channel}`
/// when the record came off a named channel, else `#{xid}`. A `0` xid
/// (unknown source) renders `#0`. The `Display` respects a format width,
/// so callers pad it into a fixed identity column with `{:<14}`.
///
/// Shared by [`TxnHeader`] and [`RecordLine`] so the `@`-vs-`#` rule
/// lives in exactly one place.
#[derive(Clone, Copy, Debug)]
struct RecordIdentity<'a> {
    channel: Option<&'a ChannelName>,
    xid: u64,
}

impl fmt::Display for RecordIdentity<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token = match self.channel {
            Some(channel) => format!("@{channel}"),
            None => format!("#{}", self.xid),
        };
        f.pad(&token)
    }
}

/// The format lines are rendered in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenderFormat {
    /// The text lines this module composes.
    #[default]
    Text,
    /// One JSON text a line, see [`json`](super::json).
    Json,
}

/// The time a record line under its transaction's header gives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecordTime {
    /// Its delta from the transaction's start, `+S.sss`.
    #[default]
    Delta,
    /// Its absolute time, as the header gives the transaction's start.
    Absolute,
}

/// Orthogonal toggles controlling how a line is framed. The defaults are
/// the full aligned stream. Turning `markers` off drops the leading
/// glyph column; turning `pad` off single-spaces the fields instead of
/// aligning them to the [`layout`] widths. Both off is the compact,
/// machine-readable form. Turning `sources` off leaves out which source
/// an event came from, and turning `record_identity` on names a
/// transaction on each of its record lines; `record_time` picks the time
/// those lines give. `format` picks text or JSON; markers, padding and a
/// record line's identity and time are the text's only.
#[derive(Clone, Copy, Debug)]
pub struct RenderOptions {
    /// Emit the leading gutter: the marker column (`*`/`-`/`!`/`=`) and
    /// the flag column after it. When false, the line starts at the
    /// timestamp and a consumer composing its own framing reads
    /// truncation off the record instead.
    pub markers: bool,
    /// Left-pad fields to the [`layout`] column widths so stacked lines
    /// align. When false, fields are single-spaced.
    pub pad: bool,
    /// Name the source an event came from, the query, channel
    /// subscription or channel view, as `source=N`, a `source` key in
    /// JSON: on a header the match's query, at the start of a notice
    /// about a source, and in JSON on a channel record its subscription
    /// or view. When false, none shows it. A capture note's `source=N`,
    /// the capturing session's, shows regardless.
    pub sources: bool,
    /// Name the transaction on each of its record lines as `#{xid}`, in
    /// an identity column after the time, as its header does. When false,
    /// a record line under its header has no identity.
    pub record_identity: bool,
    /// The time a record line under its header gives: its delta from the
    /// transaction's start, or its absolute time.
    pub record_time: RecordTime,
    /// Render as text, or as JSON.
    pub format: RenderFormat,
}

impl Default for RenderOptions {
    /// The full stream form: text, markers on, columns aligned, sources
    /// named, record lines without an identity and timed from their
    /// transaction's start.
    fn default() -> Self {
        Self {
            markers: true,
            pad: true,
            sources: true,
            record_identity: false,
            record_time: RecordTime::Delta,
            format: RenderFormat::Text,
        }
    }
}

/// A renderable line, split into its leading marker and its body so the
/// two framing toggles can be applied uniformly by [`Styled`]. Each line
/// type's `Display` renders it with [`RenderOptions::default`]; the render
/// layer and FFI render it with explicit options via `styled`.
trait LineBody {
    /// Leading marker glyph and repeat count (repeats encode nesting
    /// depth), or `None` for a line that carries no marker even when
    /// markers are enabled.
    fn marker(&self) -> Option<(char, usize)>;
    /// Whether the line opens an event from the past. Only a header and
    /// a standalone record line ever do; the column is reserved on every
    /// shape so the grid stays square.
    fn past(&self) -> bool {
        false
    }
    /// Glyph for the record's flag, or `None` to leave it blank. Only the
    /// two record-carrying line shapes ever set one; the column is
    /// reserved on every shape so the grid stays square.
    fn flag(&self) -> Option<char> {
        None
    }
    /// Everything after the marker and flag fields, honoring `opts.pad`
    /// for column alignment.
    fn body(&self, f: &mut fmt::Formatter<'_>, opts: RenderOptions) -> fmt::Result;
}

/// A line paired with the options it should honor. This is the `Display`
/// each line type's `styled` returns (as an opaque `impl Display`); a
/// line type's own `Display` is this with [`RenderOptions::default`].
struct Styled<'a, T>(&'a T, RenderOptions);

impl<T: LineBody> fmt::Display for Styled<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Styled(line, opts) = self;
        if opts.markers {
            if let Some((glyph, n)) = line.marker() {
                write_marker(f, glyph, n)?;
            }
            write_flags(f, line.past(), line.flag())?;
        }
        line.body(f, *opts)
    }
}

/// Header line marking the start of a transaction (or channel) chain.
///
/// Format: `{marker} {timestamp} {#xid} << level={level} [label] >>`. The
/// marker is `*` repeated `depth + 1` times, or `*N*` for `N = depth + 1`
/// past three (a visual nesting aid). The
/// xid renders as the shared `#{xid}` identity token in the identity
/// column ([`layout::COL_ID`]) so it lines up with the channel and record
/// lines; `level`, the optional `source` and the optional `focus_label`
/// share one `<< >>` annotation block starting at the body column
/// ([`layout::COL_NAME`]) -
/// the header's "body", analogous to a record line's payload. When
/// `focus_label` is `Some(label)` it is appended inside that block; the
/// library has no opinion on the literal (`"MATCHED"` for query-match
/// highlighting is a common convention).
#[derive(Clone, Copy, Debug)]
pub struct TxnHeader<'a> {
    /// Nesting the marker shows, 0 for the rendered root. The render
    /// layer gives a visit's level less its walk root's.
    pub depth: usize,
    pub xid: u64,
    pub level: u8,
    /// When `Some`, the id of the query whose match the header opens,
    /// shown as `source=N` after `level=` when
    /// [`RenderOptions::sources`] is on.
    pub source: Option<u64>,
    pub timestamp: SystemTime,
    /// When `Some`, the label is appended inside the header's `<< >>`
    /// block. Callers choose the literal; common conventions are
    /// `"MATCHED"` for query-match highlighting, but any string is accepted.
    pub focus_label: Option<&'a str>,
    /// The header opens an event from the past: its flag field carries
    /// [`PAST_FLAG`].
    pub past: bool,
}

impl<'a> TxnHeader<'a> {
    /// Render with explicit options; the `Display` impl uses the defaults.
    pub fn styled(&self, opts: RenderOptions) -> impl fmt::Display + '_ {
        Styled(self, opts)
    }
}

impl LineBody for TxnHeader<'_> {
    fn marker(&self) -> Option<(char, usize)> {
        Some(('*', self.depth + 1))
    }

    fn past(&self) -> bool {
        self.past
    }

    fn body(&self, f: &mut fmt::Formatter<'_>, opts: RenderOptions) -> fmt::Result {
        let ts = Absolute(self.timestamp);
        let identity = RecordIdentity {
            channel: None,
            xid: self.xid,
        };
        let level = self.level;
        if opts.pad {
            write!(
                f,
                "{ts:<tw$} {identity:<iw$} << level={level}",
                tw = layout::TS_W,
                iw = layout::ID_W,
            )?;
        } else {
            write!(f, "{ts} {identity} << level={level}")?;
        }
        if let Some(source) = self.source.filter(|_| opts.sources) {
            write!(f, " source={source}")?;
        }
        if let Some(label) = self.focus_label {
            write!(f, " {label}")?;
        }
        f.write_str(" >>")
    }
}

impl<'a> fmt::Display for TxnHeader<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.styled(RenderOptions::default()), f)
    }
}

/// One enriched record line under its transaction's header, by default
/// delta-relative to the transaction's start.
///
/// Format: `{marker} {delta} {name} {body}`, marker `-` repeated
/// `depth + 1` times, or `-N-` past three, as for [`TxnHeader`]. Unlike
/// the absolute-timestamp lines, the delta is
/// compact ([`layout::DELTA_W`], sized for `+9999.999`), so the record name
/// moves left into the space the timestamp would otherwise occupy and the
/// body lands on the identity column ([`layout::COL_ID`]) the other lines
/// share - reclaiming width for the payload on the most common line type.
/// A delta beyond `+9999.999` overflows its field, nudging that one line's
/// columns right rather than truncating the elapsed time.
///
/// With [`RenderOptions::record_identity`], the transaction's `#{xid}`
/// follows the delta in the name's field, and the name and body move to
/// [`layout::COL_ID`] and [`layout::COL_NAME`].
///
/// With [`RenderOptions::record_time`] [`RecordTime::Absolute`], the time
/// is the record's absolute time in the [`layout::TS_W`] field, and the
/// line takes the columns of the absolute-timestamp lines: the name on
/// [`layout::COL_ID`], or the identity there and the name on
/// [`layout::COL_NAME`].
#[derive(Clone, Copy, Debug)]
pub struct TxnLine<'a> {
    pub depth: usize,
    /// The record's transaction, named with
    /// [`RenderOptions::record_identity`].
    pub xid: u64,
    pub txn_start: SystemTime,
    pub record: &'a Record<'a>,
}

impl<'a> TxnLine<'a> {
    /// Render with explicit options; the `Display` impl uses the defaults.
    pub fn styled(&self, opts: RenderOptions) -> impl fmt::Display + '_ {
        Styled(self, opts)
    }
}

impl LineBody for TxnLine<'_> {
    fn marker(&self) -> Option<(char, usize)> {
        Some(('-', self.depth + 1))
    }

    fn flag(&self) -> Option<char> {
        self.record.truncated().then_some(TRUNCATED_FLAG)
    }

    fn body(&self, f: &mut fmt::Formatter<'_>, opts: RenderOptions) -> fmt::Result {
        let delta = Delta {
            when: self.record.timestamp,
            anchor: self.txn_start,
        };
        let absolute = Absolute(self.record.timestamp);
        let name = self.record.meta.name();
        let rec = self.record;
        let identity = opts.record_identity.then_some(RecordIdentity {
            channel: None,
            xid: self.xid,
        });
        // Each field after the time fills out to the next grid column.
        let (time, tw, first_w, second_w): (&dyn fmt::Display, _, _, _) = match opts.record_time {
            RecordTime::Delta => (&delta, layout::DELTA_W, layout::TXN_NAME_W, layout::ID_W),
            RecordTime::Absolute => (&absolute, layout::TS_W, layout::ID_W, layout::NAME_W),
        };
        match (opts.pad, identity) {
            (true, None) => write!(f, "{time:<tw$} {name:<first_w$} {rec}"),
            (true, Some(id)) => write!(f, "{time:<tw$} {id:<first_w$} {name:<second_w$} {rec}"),
            (false, None) => write!(f, "{time} {name} {rec}"),
            (false, Some(id)) => write!(f, "{time} {id} {name} {rec}"),
        }
    }
}

impl<'a> fmt::Display for TxnLine<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.styled(RenderOptions::default()), f)
    }
}

/// A record's payload rendered on its own: the field content per the
/// record type's display spec, with no line framing. The building block
/// shared by [`RecordLine`] and consumers that want only the body
/// (it drives the same `render_display` engine as `Record`'s `Display`).
#[derive(Clone, Copy, Debug)]
pub struct RecordPayload<'a> {
    pub meta: &'a RecordMeta,
    pub data: &'a [u8],
}

impl<'a> fmt::Display for RecordPayload<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        render_display(
            &self.meta.schema.display_segments,
            self.data,
            self.meta.fields(),
            f,
        )
    }
}

/// A record rendered as a self-contained line with an absolute timestamp:
/// every record outside a transaction chain, whether pulled from a channel
/// or a standalone event. Unlike [`TxnLine`] (which needs a depth and a
/// txn-start anchor for its delta timestamp), this takes its framing
/// context directly. Build one with [`RecordLine::transaction`] (a record
/// from a visit, plus its xid) or [`RecordLine::channel`] (a
/// [`ChannelRecord`]), then render via `Display` or [`RecordLine::styled`].
///
/// Fields are ordered as they render: `[=] {timestamp} {identity} {name}
/// {payload}`, where `identity` is `@{channel}` for a channel record
/// (one whose `channel` name is set) and `#{xid}` otherwise. Its marker is
/// `=` (paired with the `-` in-transaction line - both records, one nested,
/// one standalone); a record of a registered channel is told apart by
/// its `@{channel}` identity, not the marker. With markers off (and a blank lead) it slots
/// onto the stream grid, which is how the FFI single-record render is
/// framed. Padding follows
/// [`RenderOptions::pad`]: on, the timestamp, identity, and name align to
/// the [`layout::TS_W`] / [`layout::ID_W`] / [`layout::NAME_W`] columns;
/// off, the fields are single-spaced.
#[derive(Clone, Copy, Debug)]
pub struct RecordLine<'a> {
    /// Absolute timestamp of the record.
    pub timestamp: SystemTime,
    /// Transaction id of the record's source; rendered as `#{xid}` when
    /// the record has no channel name. `0` marks an unknown xid.
    pub xid: u64,
    /// The name of the channel the record came off; rendered as
    /// `@{channel}`. `None` for a transaction record and for a record of
    /// a channel view.
    pub channel: Option<&'a ChannelName>,
    /// Record-type metadata: supplies the record name and display spec.
    pub meta: &'a RecordMeta,
    /// Raw record bytes the payload is rendered from.
    pub data: &'a [u8],
    /// The line opens an event from the past: its flag field carries
    /// [`PAST_FLAG`].
    pub past: bool,
}

impl<'a> RecordLine<'a> {
    /// The standalone line for a transaction record. `xid` is the record's
    /// transaction id (carried by the enclosing visit, not the record
    /// itself), so the identity renders as `#{xid}`.
    pub fn transaction(record: &'a Record<'a>, xid: u64) -> Self {
        Self {
            timestamp: record.timestamp,
            xid,
            channel: None,
            meta: record.meta,
            data: record.data,
            past: false,
        }
    }

    /// The standalone line for a channel record. Identity renders as
    /// `@{name}` for a registered channel, else `#{xid}`.
    pub fn channel(record: &'a ChannelRecord) -> Self {
        Self {
            timestamp: record.timestamp(),
            xid: record.xid().get(),
            channel: record.name(),
            meta: record.meta(),
            data: record.data(),
            past: false,
        }
    }

    /// Render with explicit options; the `Display` impl uses the defaults.
    pub fn styled(&self, opts: RenderOptions) -> impl fmt::Display + '_ {
        Styled(self, opts)
    }
}

impl LineBody for RecordLine<'_> {
    fn marker(&self) -> Option<(char, usize)> {
        Some(('=', 1))
    }

    fn past(&self) -> bool {
        self.past
    }

    fn flag(&self) -> Option<char> {
        self.meta.any_truncated(self.data).then_some(TRUNCATED_FLAG)
    }

    fn body(&self, f: &mut fmt::Formatter<'_>, opts: RenderOptions) -> fmt::Result {
        let ts = Absolute(self.timestamp);
        let identity = RecordIdentity {
            channel: self.channel,
            xid: self.xid,
        };
        let name = self.meta.name();
        let payload = RecordPayload {
            meta: self.meta,
            data: self.data,
        };
        if opts.pad {
            write!(
                f,
                "{ts:<tw$} {identity:<iw$} {name:<nw$} {payload}",
                tw = layout::TS_W,
                iw = layout::ID_W,
                nw = layout::NAME_W,
            )
        } else {
            write!(f, "{ts} {identity} {name} {payload}")
        }
    }
}

impl<'a> fmt::Display for RecordLine<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.styled(RenderOptions::default()), f)
    }
}

/// Out-of-band notice line: dropped batches, query closures, unknown
/// record stalls, or any other event a CLI wants to surface inline with
/// the record stream.
///
/// Format: `! {timestamp} << {body} >>`, the `<< >>` block starting at the
/// identity column ([`layout::COL_ID`]) so a notice runs the full content
/// width.
#[derive(Clone, Copy, Debug)]
pub struct NoticeLine<'a> {
    pub timestamp: SystemTime,
    pub body: &'a str,
}

impl<'a> NoticeLine<'a> {
    /// Render with explicit options; the `Display` impl uses the defaults.
    pub fn styled(&self, opts: RenderOptions) -> impl fmt::Display + '_ {
        Styled(self, opts)
    }
}

impl LineBody for NoticeLine<'_> {
    fn marker(&self) -> Option<(char, usize)> {
        Some(('!', 1))
    }

    fn body(&self, f: &mut fmt::Formatter<'_>, opts: RenderOptions) -> fmt::Result {
        let ts = Absolute(self.timestamp);
        let body = self.body;
        if opts.pad {
            write!(f, "{ts:<tw$} << {body} >>", tw = layout::TS_W)
        } else {
            write!(f, "{ts} << {body} >>")
        }
    }
}

impl<'a> fmt::Display for NoticeLine<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.styled(RenderOptions::default()), f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::RecordId;
    use crate::node::RecordMeta;
    use crate::protocol::{DisplaySegment, RecordSchema};
    use std::time::Duration;

    fn epoch_ms(ms: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
    }

    fn synth_meta(name: &str) -> RecordMeta {
        let schema = RecordSchema {
            id: RecordId::new(7).unwrap(),
            name: name.to_string(),
            doc: None,
            format: None,
            fields: Vec::new(),
            display: None,
            display_segments: vec![DisplaySegment::Literal("hello".to_string())],
            once: false,
            unlisted: false,
            internal: false,
        };
        RecordMeta::from_schema(schema)
    }

    /// A `%t` record type, so the fixture has a field that can truncate.
    fn text_meta(name: &str) -> RecordMeta {
        let fields = crate::node::parse_format("%t:body").unwrap();
        let display_segments = crate::node::default_display_segments(&fields);
        RecordMeta::from_schema(RecordSchema {
            id: RecordId::new(7).unwrap(),
            name: name.to_string(),
            doc: None,
            format: Some("%t:body".to_string()),
            fields,
            display: None,
            display_segments,
            once: false,
            unlisted: false,
            internal: false,
        })
    }

    /// A `%t` payload with no prefix or delimiter: the truncation byte,
    /// the two length bytes, then the text.
    fn text_payload(truncated: bool, text: &[u8]) -> Vec<u8> {
        let mut data = vec![u8::from(truncated), 0, 0];
        data.extend_from_slice(text);
        data
    }

    fn record<'a>(meta: &'a RecordMeta, data: &'a [u8]) -> Record<'a> {
        Record {
            id: meta.id(),
            length: data.len() as u16,
            timestamp: epoch_ms(1_500),
            data,
            meta,
        }
    }

    #[test]
    fn txn_line_flags_truncation_without_moving_columns() {
        let meta = text_meta("ReqHeader");
        let intact = text_payload(false, b"Host: example.com");
        let cut = text_payload(true, b"Host: example.com");
        let line = |data: &[u8]| {
            TxnLine {
                depth: 0,
                xid: 9,
                txn_start: epoch_ms(1_000),
                record: &record(&meta, data),
            }
            .to_string()
        };
        let (intact, cut) = (line(&intact), line(&cut));

        // The flag field sits between the marker and the timestamp; the
        // truncation flag is its second column.
        let flag_col = layout::MARKER_W + 2;
        assert_eq!(intact.as_bytes()[flag_col], b' ');
        assert_eq!(cut.as_bytes()[flag_col] as char, TRUNCATED_FLAG);

        // Setting it moves nothing: the payload still starts at COL_ID.
        assert!(intact[layout::COL_ID..].starts_with("Host:"));
        assert!(cut[layout::COL_ID..].starts_with("Host:"));

        // And the field itself carries the mark, appended to what survived.
        assert!(cut.ends_with("example.com\u{2026}"));
        assert!(intact.ends_with("example.com"));
    }

    #[test]
    fn the_past_flag_leads_the_flag_field() {
        let header = TxnHeader {
            depth: 0,
            xid: 42,
            level: 0,
            source: None,
            timestamp: epoch_ms(0),
            focus_label: None,
            past: true,
        }
        .to_string();
        assert_eq!(header.as_bytes()[layout::MARKER_W + 1] as char, PAST_FLAG);
        assert!(header[layout::COL_ID..].starts_with("#42"));

        let meta = text_meta("ReqHeader");
        let cut = text_payload(true, b"Host: example.com");
        let metrics = ChannelName::new("metrics", None).unwrap();
        let line = RecordLine {
            timestamp: epoch_ms(1_000),
            xid: 42,
            channel: Some(&metrics),
            meta: &meta,
            data: &cut,
            past: true,
        }
        .to_string();
        let flags = &line[layout::MARKER_W + 1..layout::COL_TIME - 1];
        assert_eq!(flags, format!("{PAST_FLAG}{TRUNCATED_FLAG}"));
        assert!(line[layout::COL_ID..].starts_with("@metrics"));
    }

    #[test]
    fn record_line_flags_truncation() {
        let meta = text_meta("ReqHeader");
        let cut = text_payload(true, b"Host: example.com");
        let metrics = ChannelName::new("metrics", None).unwrap();
        let line = RecordLine {
            timestamp: epoch_ms(1_000),
            xid: 42,
            channel: Some(&metrics),
            meta: &meta,
            data: &cut,
            past: false,
        }
        .to_string();

        assert_eq!(
            line.as_bytes()[layout::MARKER_W + 2] as char,
            TRUNCATED_FLAG
        );
        assert!(line[layout::COL_ID..].starts_with("@metrics"));
    }

    #[test]
    fn header_and_notice_reserve_the_flag_column() {
        // Nothing sets the flag on a line that carries no record, but the
        // column is still there, so every shape's timestamp starts at
        // COL_TIME.
        let header = TxnHeader {
            depth: 0,
            xid: 42,
            level: 0,
            source: None,
            timestamp: epoch_ms(0),
            focus_label: None,
            past: false,
        }
        .to_string();
        let notice = NoticeLine {
            timestamp: epoch_ms(0),
            body: "x",
        }
        .to_string();
        for line in [&header, &notice] {
            assert_eq!(line.as_bytes()[layout::MARKER_W + 1], b' ');
            assert!(line[layout::COL_TIME..].starts_with("1970-01-01T"));
        }
    }

    #[test]
    fn txn_header_depth_zero() {
        let h = TxnHeader {
            depth: 0,
            xid: 42,
            level: 0,
            source: None,
            timestamp: epoch_ms(1_700_000_000_000),
            focus_label: None,
            past: false,
        };
        assert_eq!(
            format!("{}", h),
            "*      2023-11-14T22:13:20.000Z    #42            << level=0 >>"
        );
    }

    #[test]
    fn txn_header_nested_depth() {
        let h = TxnHeader {
            depth: 2,
            xid: 9,
            level: 2,
            source: None,
            timestamp: epoch_ms(0),
            focus_label: None,
            past: false,
        };
        assert_eq!(
            format!("{}", h),
            "***    1970-01-01T00:00:00.000Z    #9             << level=2 >>"
        );
    }

    #[test]
    fn txn_header_focus_label_depth_zero() {
        let h = TxnHeader {
            depth: 0,
            xid: 42,
            level: 0,
            source: None,
            timestamp: epoch_ms(1_700_000_000_000),
            focus_label: Some("MATCHED"),
            past: false,
        };
        assert_eq!(
            format!("{}", h),
            "*      2023-11-14T22:13:20.000Z    #42            << level=0 MATCHED >>"
        );
    }

    #[test]
    fn txn_header_names_its_source_ahead_of_the_label() {
        let h = TxnHeader {
            depth: 0,
            xid: 42,
            level: 0,
            source: Some(3),
            timestamp: epoch_ms(1_700_000_000_000),
            focus_label: Some("MATCHED"),
            past: false,
        };
        assert_eq!(
            format!("{}", h),
            "*      2023-11-14T22:13:20.000Z    #42            << level=0 source=3 MATCHED >>"
        );
    }

    #[test]
    fn txn_header_focus_label_nested_depth() {
        let h = TxnHeader {
            depth: 2,
            xid: 9,
            level: 2,
            source: None,
            timestamp: epoch_ms(0),
            focus_label: Some("CURRENT"),
            past: false,
        };
        assert_eq!(
            format!("{}", h),
            "***    1970-01-01T00:00:00.000Z    #9             << level=2 CURRENT >>"
        );
    }

    #[test]
    fn txn_line_basic() {
        let meta = synth_meta("Begin");
        let rec = Record {
            id: meta.id(),
            length: 0,
            timestamp: epoch_ms(1_500),
            data: &[],
            meta: &meta,
        };
        let line = TxnLine {
            depth: 0,
            xid: 9,
            txn_start: epoch_ms(1_000),
            record: &rec,
        };
        assert_eq!(
            format!("{}", line),
            "-      +0.500    Begin             hello"
        );
    }

    #[test]
    fn txn_line_nested_depth() {
        let meta = synth_meta("X");
        let rec = Record {
            id: meta.id(),
            length: 0,
            timestamp: epoch_ms(2_000),
            data: &[],
            meta: &meta,
        };
        let line = TxnLine {
            depth: 1,
            xid: 9,
            txn_start: epoch_ms(2_000),
            record: &rec,
        };
        assert_eq!(
            format!("{}", line),
            "--     +0.000    X                 hello"
        );
    }

    #[test]
    fn txn_line_columns_follow_its_time_and_identity() {
        let meta = synth_meta("Begin");
        let rec = Record {
            id: meta.id(),
            length: 0,
            timestamp: epoch_ms(1_500),
            data: &[],
            meta: &meta,
        };
        let line = TxnLine {
            depth: 0,
            xid: 42,
            txn_start: epoch_ms(1_000),
            record: &rec,
        };
        let styled = |record_time, record_identity| {
            line.styled(RenderOptions {
                record_time,
                record_identity,
                ..RenderOptions::default()
            })
            .to_string()
        };
        let columns = |s: String| (s.find("Begin"), s.find("hello"));
        // Each addition moves the name and the body one grid column on.
        let compact_name = layout::COL_TIME + layout::DELTA_W + 1;
        assert_eq!(
            columns(styled(RecordTime::Delta, false)),
            (Some(compact_name), Some(layout::COL_ID))
        );
        assert_eq!(
            columns(styled(RecordTime::Delta, true)),
            (Some(layout::COL_ID), Some(layout::COL_NAME))
        );
        assert_eq!(
            columns(styled(RecordTime::Absolute, false)),
            (Some(layout::COL_ID), Some(layout::COL_NAME))
        );
        assert_eq!(
            columns(styled(RecordTime::Absolute, true)),
            (Some(layout::COL_NAME), Some(layout::COL_PAYLOAD))
        );
        // An absolute line gives the record's own time.
        assert_eq!(
            styled(RecordTime::Absolute, false),
            "-      1970-01-01T00:00:01.500Z    Begin          hello"
        );
        assert_eq!(
            styled(RecordTime::Absolute, true),
            "-      1970-01-01T00:00:01.500Z    #42            Begin          hello"
        );
        let compact = RenderOptions {
            markers: false,
            pad: false,
            record_identity: true,
            record_time: RecordTime::Absolute,
            ..RenderOptions::default()
        };
        assert_eq!(
            line.styled(compact).to_string(),
            "1970-01-01T00:00:01.500Z #42 Begin hello"
        );
    }

    #[test]
    fn txn_line_with_record_identity_names_its_transaction() {
        let meta = synth_meta("Begin");
        let rec = Record {
            id: meta.id(),
            length: 0,
            timestamp: epoch_ms(1_500),
            data: &[],
            meta: &meta,
        };
        let line = TxnLine {
            depth: 1,
            xid: 42,
            txn_start: epoch_ms(1_000),
            record: &rec,
        };
        let with = |opts: RenderOptions| {
            line.styled(RenderOptions {
                record_identity: true,
                ..opts
            })
            .to_string()
        };
        // The identity takes the name's field; the name and body move to
        // the identity and name columns.
        let padded = with(RenderOptions::default());
        assert_eq!(
            padded,
            "--     +0.500    #42               Begin          hello"
        );
        assert_eq!(padded.find("Begin"), Some(layout::COL_ID));
        assert_eq!(padded.find("hello"), Some(layout::COL_NAME));
        let compact = RenderOptions {
            markers: false,
            pad: false,
            ..RenderOptions::default()
        };
        assert_eq!(with(compact), "+0.500 #42 Begin hello");
        // Off, the line has no identity.
        assert_eq!(line.to_string(), "--     +0.500    Begin             hello");
    }

    #[test]
    fn markers_past_three_show_the_number() {
        let header = |depth| TxnHeader {
            depth,
            xid: 9,
            level: 4,
            source: None,
            timestamp: epoch_ms(0),
            focus_label: None,
            past: false,
        };
        // Three still repeat; four fills the field as `*4*`.
        assert!(format!("{}", header(2)).starts_with("***    1970"));
        assert!(format!("{}", header(3)).starts_with("*4*    1970"));
        // Two digits push the line one column right.
        assert!(format!("{}", header(11)).starts_with("*12*    1970"));

        let meta = synth_meta("X");
        let rec = Record {
            id: meta.id(),
            length: 0,
            timestamp: epoch_ms(2_000),
            data: &[],
            meta: &meta,
        };
        let line = TxnLine {
            depth: 3,
            xid: 9,
            txn_start: epoch_ms(2_000),
            record: &rec,
        };
        assert_eq!(
            format!("{}", line),
            "-4-    +0.000    X                 hello"
        );
    }

    #[test]
    fn notice_line() {
        let n = NoticeLine {
            timestamp: epoch_ms(0),
            body: "source=3 closed: connection reset",
        };
        assert_eq!(
            format!("{}", n),
            "!      1970-01-01T00:00:00.000Z    << source=3 closed: connection reset >>",
        );
    }

    #[test]
    fn record_line_registered_channel_identity() {
        let meta = synth_meta("ping");
        // A registered channel's record renders `@{name}` under the `=`
        // marker - the name, not a distinct marker, is what sets it apart.
        let metrics = ChannelName::new("metrics", None).unwrap();
        let line = RecordLine {
            timestamp: epoch_ms(1_000),
            xid: 0,
            channel: Some(&metrics),
            meta: &meta,
            data: &[],
            past: false,
        };
        let s = format!("{}", line);
        assert!(s.starts_with("=   "));
        assert!(s.contains("@metrics"));
        assert!(s.contains("ping"));
        assert!(s.ends_with("hello"));
    }

    #[test]
    fn record_line_without_channel_name_falls_back_to_xid() {
        let meta = synth_meta("ping");
        // A record without a channel name renders the `#{xid}` identity it
        // carries; with the `=` marker there is no `@` in the line at all.
        let line = RecordLine {
            timestamp: epoch_ms(1_000),
            xid: 77,
            channel: None,
            meta: &meta,
            data: &[],
            past: false,
        };
        let s = format!("{}", line);
        assert!(s.starts_with("=   "));
        assert!(!s.contains('@'), "no channel marker or identity: {s:?}");
        assert!(s.contains("#77"));
        assert!(s.ends_with("hello"));
    }

    #[test]
    fn record_line_transaction_constructor() {
        let meta = synth_meta("Begin");
        let rec = Record {
            id: meta.id(),
            length: 0,
            timestamp: epoch_ms(1_000),
            data: &[],
            meta: &meta,
        };
        // A transaction record carries no xid of its own; the visit
        // supplies it, and identity renders `#{xid}`.
        let line = RecordLine::transaction(&rec, 42);
        let compact = RenderOptions {
            markers: false,
            pad: false,
            ..RenderOptions::default()
        };
        assert_eq!(
            line.styled(compact).to_string(),
            "1970-01-01T00:00:01.000Z #42 Begin hello"
        );
        // Default options prepend the `=` marker.
        assert!(line.to_string().starts_with("=   "));
    }
}
