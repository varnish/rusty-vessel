// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Rendering for client events, as text lines or, with
//! [`RenderFormat::Json`], as JSON lines.
//!
//! Rendering is exposed through the [`Render`] trait. Bring the trait
//! into scope and call `.render(&mut renderer, filter)` on a renderable
//! value:
//!
//! - [`VisitItem`] - one chain (header + records).
//! - [`ChannelRecord`] - one channel record line.
//! - [`Match`] - walks every visit produced by
//!   [`Match::visits`](crate::client::Match::visits).
//! - [`Event`] - variant-dispatching convenience over the three above
//!   plus an `!` notice line for each other variant.
//!
//! Construct a [`Renderer`] once with a borrowed writer (typically a
//! locked stdout) and an optional focus label used to highlight matched
//! visit headers in text, then call `value.render(&mut renderer, filter)`
//! on each event, `filter` a query the records must match or `None`.
//! [`Renderer::render_visit`] renders one visit of a match with the
//! past flag and source its [`Event::QueryReady`] gives it, and
//! [`Renderer::render_visits`] renders some of them as one tree, as a
//! match with context renders: in JSON, one line.
//!
//! Text lines are composed through the `Display` adapters in [`records`]
//! ([`TxnHeader`], [`TxnLine`], [`NoticeLine`], [`RecordLine`]).
//! They remain public for callers that want to compose lines manually
//! (snapshot tests, custom output formats). JSON lines are written by
//! [`json`].

pub mod json;
pub mod records;
pub mod time;

pub use records::{
    NoticeLine, RecordLine, RecordPayload, RecordTime, RenderFormat, RenderOptions, TxnHeader,
    TxnLine, layout,
};
pub use time::{Absolute, Delta};

use std::io::{self, Write};
use std::time::SystemTime;

use crate::client::{CaptureNote, ChannelRecord, Event, Match, QueryId};
use crate::node::VisitItem;
use crate::query::{CompiledQuery, TxnCtx};

/// Output sink for [`Render::render`] impls.
///
/// Carries a borrowed writer plus an optional `focus_label` used to
/// suffix the text headers of matched visits as `<< {label} >>`. The
/// writer is borrowed (not owned) so the same writer can be used between
/// renders - e.g. for blank separator lines.
pub struct Renderer<'w, W: Write> {
    writer: &'w mut W,
    focus_label: Option<String>,
    options: RenderOptions,
}

impl<'w, W: Write> Renderer<'w, W> {
    /// Build a renderer over a borrowed writer, with the default render
    /// options (markers on, columns aligned, sources named). Chain
    /// [`Renderer::with_options`] to change them.
    pub fn new(writer: &'w mut W, focus_label: Option<String>) -> Self {
        Self {
            writer,
            focus_label,
            options: RenderOptions::default(),
        }
    }

    /// Set the framing options every line is rendered with.
    pub fn with_options(mut self, options: RenderOptions) -> Self {
        self.options = options;
        self
    }

    /// Borrow the inner writer (e.g. to emit a blank separator).
    pub fn writer(&mut self) -> &mut W {
        self.writer
    }

    /// The configured focus label.
    pub fn focus_label(&self) -> Option<&str> {
        self.focus_label.as_deref()
    }

    /// The configured render options.
    pub fn options(&self) -> RenderOptions {
        self.options
    }

    /// Render one visit of a match, as [`Event::QueryReady`] renders each:
    /// `past` flags its header, `query` names the match's query on it
    /// unless the options leave sources out, and only the records
    /// `filter` matches render. In JSON it is a line of its own, where
    /// [`render_visits`](Self::render_visits) renders several as one.
    pub fn render_visit(
        &mut self,
        visit: &VisitItem<'_>,
        past: bool,
        query: QueryId,
        filter: Option<&CompiledQuery>,
    ) -> io::Result<()> {
        render_visit(visit, past, Some(query.id()), filter, self)
    }

    /// Render `visits` of a match as one tree, as [`Event::QueryReady`]
    /// renders a match with context: in JSON one line, an array of them,
    /// and in text each as [`render_visit`](Self::render_visit) renders
    /// it. `past`, `query` and `filter` apply to each.
    pub fn render_visits<'v>(
        &mut self,
        visits: impl IntoIterator<Item = VisitItem<'v>>,
        past: bool,
        query: QueryId,
        filter: Option<&CompiledQuery>,
    ) -> io::Result<()> {
        render_visits(visits, past, Some(query.id()), filter, self)
    }
}

/// Trait implemented by every renderable payload. Importing this trait
/// brings `value.render(&mut renderer, filter)` into scope for all
/// `impl Render` types.
pub trait Render {
    /// Write one or more lines representing `self` to `r`'s writer,
    /// with only the records `filter` matches when it is `Some`. A
    /// transaction's record is tested with
    /// [`CompiledQuery::matches_record`] in the context
    /// [`TxnCtx::of_chain`] gives for its chain, and a channel record
    /// with no xid at its channel's level. Transaction headers and
    /// notices render regardless. `filter` tests records of the server
    /// whose schema it was compiled against.
    fn render<W: Write>(
        &self,
        r: &mut Renderer<'_, W>,
        filter: Option<&CompiledQuery>,
    ) -> io::Result<()>;
}

/// Whether the channel record `record` renders under `filter`.
fn shows_channel_record(filter: Option<&CompiledQuery>, record: &ChannelRecord) -> bool {
    filter.is_none_or(|f| f.matches_record(&record.as_record(), TxnCtx::new(None, record.level())))
}

/// Shared visit-rendering helper. Used by both `Render for VisitItem`
/// and `Render for Match` so the latter doesn't have to dispatch
/// through trait UFCS - inherent method resolution would otherwise
/// prefer any `impl VisitItem` in another module over our trait impl.
/// `past` flags the header, `source` names the match's query on it,
/// and only the records `filter` matches render.
fn render_visit<W: Write>(
    v: &VisitItem<'_>,
    past: bool,
    source: Option<u64>,
    filter: Option<&CompiledQuery>,
    r: &mut Renderer<'_, W>,
) -> io::Result<()> {
    let opts = r.options;
    if opts.format == RenderFormat::Json {
        let source = source.filter(|_| opts.sources);
        json::visit(r.writer, v, past, source, filter)?;
        return r.writer.write_all(b"\n");
    }
    let label = if v.matched() {
        r.focus_label.as_deref()
    } else {
        None
    };
    // The markers nest by level, counted from the walk's root, so a
    // visit at its parent's level shows at its parent's depth.
    let depth = usize::from(v.level().saturating_sub(v.root_level()));
    let header = TxnHeader {
        depth,
        xid: v.xid().get(),
        level: v.level(),
        source,
        timestamp: v.anchor(),
        focus_label: label,
        past,
    };
    writeln!(r.writer, "{}", header.styled(opts))?;
    let filter = filter.map(|f| (f, TxnCtx::of_chain(v.as_view())));
    for record in v.records() {
        if filter.is_some_and(|(f, txn)| !f.matches_record(&record, txn)) {
            continue;
        }
        let line = TxnLine {
            depth,
            xid: v.xid().get(),
            txn_start: v.anchor(),
            record: &record,
        };
        writeln!(r.writer, "{}", line.styled(opts))?;
    }
    Ok(())
}

impl<'a> Render for VisitItem<'a> {
    /// Render this visit: one header line followed by one record line
    /// per record. Per-record deltas are anchored at the visit's
    /// head-node base timestamp ([`VisitItem::anchor`]).
    fn render<W: Write>(
        &self,
        r: &mut Renderer<'_, W>,
        filter: Option<&CompiledQuery>,
    ) -> io::Result<()> {
        render_visit(self, false, None, filter, r)
    }
}

/// Render `visits` as one tree, `past` flagging each header and `source`
/// naming the match's query on it, with only the records `filter`
/// matches: in JSON one line, an array of them.
fn render_visits<'v, W: Write>(
    visits: impl IntoIterator<Item = VisitItem<'v>>,
    past: bool,
    source: Option<u64>,
    filter: Option<&CompiledQuery>,
    r: &mut Renderer<'_, W>,
) -> io::Result<()> {
    let opts = r.options;
    if opts.format != RenderFormat::Json {
        for visit in visits {
            render_visit(&visit, past, source, filter, r)?;
        }
        return Ok(());
    }
    let source = source.filter(|_| opts.sources);
    r.writer.write_all(b"[")?;
    for (i, visit) in visits.into_iter().enumerate() {
        if i > 0 {
            r.writer.write_all(b",")?;
        }
        json::visit(r.writer, &visit, past, source, filter)?;
    }
    r.writer.write_all(b"]\n")
}

impl Render for ChannelRecord {
    /// Render this channel record as a single `=` record line. A record of
    /// a registered channel shows the `@{name}` identity; one of a view
    /// (opened at a node by idx+xid) falls back to the `#{xid}` it already
    /// carries.
    fn render<W: Write>(
        &self,
        r: &mut Renderer<'_, W>,
        filter: Option<&CompiledQuery>,
    ) -> io::Result<()> {
        render_channel_record(self, false, None, filter, r)
    }
}

/// Render the channel record `record`, `past` flagging it, if `filter`
/// matches it. `source`, the subscription or view it came from, shows in
/// JSON only.
fn render_channel_record<W: Write>(
    record: &ChannelRecord,
    past: bool,
    source: Option<u64>,
    filter: Option<&CompiledQuery>,
    r: &mut Renderer<'_, W>,
) -> io::Result<()> {
    if !shows_channel_record(filter, record) {
        return Ok(());
    }
    let opts = r.options;
    if opts.format == RenderFormat::Json {
        let source = source.filter(|_| opts.sources);
        json::channel_record(r.writer, record, past, source)?;
        return r.writer.write_all(b"\n");
    }
    let line = RecordLine {
        past,
        ..RecordLine::channel(record)
    };
    writeln!(r.writer, "{}", line.styled(opts))
}

/// Render a notice saying `body` at `time`, about the source `source`
/// if any.
fn render_notice<W: Write>(
    r: &mut Renderer<'_, W>,
    time: SystemTime,
    source: Option<u64>,
    body: String,
) -> io::Result<()> {
    if r.options.format == RenderFormat::Json {
        json::notice(r.writer, time, source, &body)?;
        return r.writer.write_all(b"\n");
    }
    // A notice about a source starts by naming it.
    let body = match source {
        Some(id) => format!("source={id} {body}"),
        None => body,
    };
    let line = NoticeLine {
        timestamp: time,
        body: &body,
    };
    writeln!(r.writer, "{}", line.styled(r.options))
}

impl Render for Match {
    /// Render every visit produced by [`Match::visits`]. The headers name
    /// no source and carry no past flag: the [`Event::QueryReady`] that
    /// delivers the match has those.
    fn render<W: Write>(
        &self,
        r: &mut Renderer<'_, W>,
        filter: Option<&CompiledQuery>,
    ) -> io::Result<()> {
        render_match(self, false, None, filter, r)
    }
}

/// Render every visit of `m`, `past` flagging each header, with only the
/// records `filter` matches. With context, its visits are one tree.
fn render_match<W: Write>(
    m: &Match,
    past: bool,
    source: Option<u64>,
    filter: Option<&CompiledQuery>,
    r: &mut Renderer<'_, W>,
) -> io::Result<()> {
    if m.has_context() {
        return render_visits(m.visits(), past, source, filter, r);
    }
    for visit in m.visits() {
        render_visit(&visit, past, source, filter, r)?;
    }
    Ok(())
}

impl Render for Event {
    /// Dispatch on the variant. A `QueryReady` names its query on its
    /// headers as `source=<id>`. A past `QueryReady` flags its headers,
    /// and a past `ChannelReady` its line, with
    /// [`PAST_FLAG`](records::PAST_FLAG). Every other variant renders as
    /// a notice line, which starts `source=<id>` for one about a
    /// source; `QueryError` and `ChannelEnded` say the source closed,
    /// with the error or the reason. Neither a header nor a notice names
    /// the source when [`RenderOptions::sources`] is off. A notice
    /// carries the event's time where it has one, as
    /// `Disconnected` and `Reconnected` do, and the time of rendering
    /// otherwise.
    fn render<W: Write>(
        &self,
        r: &mut Renderer<'_, W>,
        filter: Option<&CompiledQuery>,
    ) -> io::Result<()> {
        match self {
            Event::QueryReady { id, m, past } => render_match(m, *past, Some(id.id()), filter, r),
            Event::ChannelReady { id, record, past } => {
                render_channel_record(record, *past, Some(id.id()), filter, r)
            }
            notice => {
                let (time, source, body) = notice_text(notice);
                let source = source.filter(|_| r.options.sources);
                render_notice(r, time, source, body)
            }
        }
    }
}

/// The time of the notice `event` renders as, the source it is about if
/// any, and its text: any but a `QueryReady` and a `ChannelReady`.
fn notice_text(event: &Event) -> (SystemTime, Option<u64>, String) {
    match event {
        Event::QueryReady { .. } | Event::ChannelReady { .. } => {
            unreachable!("a match or a channel record is no notice")
        }
        Event::Dropped { id, count, time } => (
            *time,
            Some(id.id()),
            format!("dropped {count} transaction(s)"),
        ),
        Event::QueryError { id, error } => (
            SystemTime::now(),
            Some(id.id()),
            format!("closed: {}", crate::ErrorChain(error)),
        ),
        Event::ChannelEnded { id, reason } => (
            SystemTime::now(),
            Some(id.id()),
            format!("closed: {reason}"),
        ),
        Event::ChannelJoined {
            id,
            name,
            xid,
            time,
        } => (*time, Some(id.id()), format!("joined: {name} #{xid}")),
        Event::ChannelLeft {
            id,
            name,
            xid,
            reason,
            time,
        } => (
            *time,
            Some(id.id()),
            format!("left: {name} #{xid}: {reason}"),
        ),
        Event::PastComplete {
            id,
            oldest,
            cut_short,
        } => {
            let body = match oldest {
                _ if *cut_short => "end of past (cut short)".to_owned(),
                Some(ts) => {
                    let age = SystemTime::now().duration_since(*ts).unwrap_or_default();
                    format!("end of past ({:.3}s replayed)", age.as_secs_f64())
                }
                None => "end of past (empty)".to_owned(),
            };
            (SystemTime::now(), Some(id.id()), body)
        }
        Event::Disconnected { info, time } => (*time, None, format!("disconnected: {info}")),
        Event::Reconnected { server, time, .. } => {
            (*time, None, format!("reconnected: server {}", server.get()))
        }
        Event::Waiting { state, time } => (*time, None, format!("waiting: {state}")),
        Event::SchemaChanged {
            added,
            schema,
            time,
        } => {
            let names: Vec<&str> = added
                .iter()
                .filter_map(|&id| schema.record_type_by_id(id))
                .map(|meta| meta.name())
                .collect();
            (*time, None, format!("schema: added {}", names.join(", ")))
        }
        Event::SourceAdded { source, time } => {
            (*time, Some(source.id()), format!("added: {source}"))
        }
        Event::SourceEnded { source, time } => {
            (*time, Some(source.id()), format!("ended: {source}"))
        }
        Event::CaptureNote {
            generation,
            time,
            note,
        } => {
            let body = match note {
                CaptureNote::SourceAdded(source) => {
                    format!("capture {generation}: source={} added: {source}", source.id)
                }
                CaptureNote::SourceEnded(source) => {
                    format!("capture {generation}: source={} ended: {source}", source.id)
                }
                CaptureNote::Dropped { query, count } => format!(
                    "capture {generation}: source={} dropped {count} transaction(s)",
                    query.id
                ),
            };
            // The capturing session's source is no source of this one.
            (*time, None, body)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::ChannelName;
    use crate::format::{RecordId, Xid};
    use crate::node::RecordMeta;
    use crate::node::local::LocalStore;
    use crate::node::{MetaResolver, StoreView, walk_tree};
    use crate::protocol::{DisplaySegment, RecordSchema};
    use crate::registry::{RecordSpec, RecordTypeRegistry};
    use std::rc::Rc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    /// Test-only [`MetaResolver`] that returns a single stashed meta
    /// for every id. Used by the channel-record render test, which
    /// needs `Rc<dyn MetaResolver>` to construct a [`ChannelRecord`].
    struct MetaOnlyStore {
        meta: Box<RecordMeta>,
    }

    impl MetaOnlyStore {
        fn with(meta: Box<RecordMeta>) -> Self {
            Self { meta }
        }
    }

    impl MetaResolver for MetaOnlyStore {
        fn record_meta(&self, _: RecordId) -> Option<&RecordMeta> {
            Some(&self.meta)
        }
        fn resolve_meta(&self, _: RecordId) -> &RecordMeta {
            &self.meta
        }
    }

    impl crate::registry::SchemaRegistry for MetaOnlyStore {
        fn refresh(&self) {}
        fn highest_record_id(&self) -> u16 {
            self.meta.id().get()
        }
        fn record_types(&self) -> Vec<&RecordMeta> {
            vec![&self.meta]
        }
        fn record_type_by_id(&self, id: RecordId) -> Option<&RecordMeta> {
            (id == self.meta.id()).then_some(&*self.meta)
        }
    }

    fn raw_hex_meta(id: u16) -> Box<RecordMeta> {
        Box::new(RecordMeta::from_schema(RecordSchema {
            id: RecordId::new(id).unwrap(),
            name: format!("test_{id}"),
            doc: None,
            format: None,
            fields: Vec::new(),
            display: None,
            display_segments: vec![DisplaySegment::RawHex],
            once: false,
            unlisted: false,
            internal: false,
        }))
    }

    fn epoch_ms(ms: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(ms)
    }

    /// A schema with no record types.
    struct NoTypes;

    impl crate::registry::SchemaRegistry for NoTypes {
        fn refresh(&self) {}
        fn highest_record_id(&self) -> u16 {
            0
        }
        fn record_types(&self) -> Vec<&RecordMeta> {
            Vec::new()
        }
        fn record_type_by_id(&self, _: RecordId) -> Option<&RecordMeta> {
            None
        }
    }

    #[test]
    fn disconnect_waiting_and_reconnect_notices_carry_the_events_times() {
        let events = [
            Event::Disconnected {
                info: crate::client::DisconnectInfo {
                    reason: crate::format::DisconnectReason::Shutdown,
                    message: None,
                },
                time: epoch_ms(1_000),
            },
            Event::Waiting {
                state: crate::client::ConnectorState::Queued,
                time: epoch_ms(1_500),
            },
            Event::Reconnected {
                server: crate::protocol::ServerId::random(),
                server_info: Rc::new(crate::client::ServerInfo::test_server()),
                schema: Rc::new(NoTypes),
                time: epoch_ms(2_000),
            },
        ];
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut renderer = Renderer::new(&mut buf, None);
            for event in &events {
                event.render(&mut renderer, None).unwrap();
            }
        }
        let buf = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = buf.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(
            lines[0].contains("1970-01-01T00:00:01.000Z")
                && lines[0].contains("<< disconnected: Shutdown >>"),
            "{:?}",
            lines[0]
        );
        assert!(
            lines[1].contains("1970-01-01T00:00:01.500Z")
                && lines[1].contains("<< waiting: waiting to be accepted >>"),
            "{:?}",
            lines[1]
        );
        assert!(
            lines[2].contains("1970-01-01T00:00:02.000Z")
                && lines[2].contains("<< reconnected: server "),
            "{:?}",
            lines[2]
        );
    }

    #[test]
    fn source_notices_start_with_their_id() {
        use crate::client::{
            CaptureNote, CaptureSource, ChannelEndReason, ChannelId, QueryId, Source, SourceKind,
        };
        let time = epoch_ms(4_000);
        let query = Source::Query {
            id: QueryId { id: 3 },
            text: "ReqURL ~ /api".into(),
            with_context: true,
        };
        let subscription = Source::Subscription {
            id: ChannelId { id: 4 },
            text: "metrics".into(),
        };
        let captured = CaptureSource {
            kind: SourceKind::Query {
                with_context: false,
            },
            id: 1,
            text: "*".into(),
        };
        let events = [
            Event::SourceAdded {
                source: query,
                time,
            },
            Event::ChannelJoined {
                id: ChannelId { id: 4 },
                name: ChannelName::new("metrics", None).unwrap(),
                xid: Xid::new(7).unwrap(),
                time,
            },
            Event::SourceEnded {
                source: subscription,
                time,
            },
            Event::ChannelEnded {
                id: ChannelId { id: 5 },
                reason: ChannelEndReason::Closed,
            },
            Event::SourceAdded {
                source: Source::View {
                    id: ChannelId { id: 6 },
                    name: ChannelName::new("events", Some("front")),
                    xid: Xid::new(7).unwrap(),
                },
                time,
            },
            Event::CaptureNote {
                generation: 1,
                time,
                note: CaptureNote::SourceAdded(captured.clone()),
            },
            Event::CaptureNote {
                generation: 1,
                time,
                note: CaptureNote::Dropped {
                    query: captured.clone(),
                    count: 2,
                },
            },
            Event::CaptureNote {
                generation: 2,
                time,
                note: CaptureNote::SourceEnded(captured),
            },
        ];
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut renderer = Renderer::new(&mut buf, None);
            for event in &events {
                event.render(&mut renderer, None).unwrap();
            }
        }
        let buf = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = buf.lines().collect();
        assert!(lines[0].contains("1970-01-01T00:00:04.000Z"), "{lines:?}");
        let notices: Vec<&str> = lines
            .iter()
            .map(|line| &line[line.find("<< ").unwrap()..])
            .collect();
        assert_eq!(
            notices,
            [
                r#"<< source=3 added: query "ReqURL ~ /api" (context) >>"#,
                "<< source=4 joined: metrics #7 >>",
                r#"<< source=4 ended: subscription "metrics" >>"#,
                "<< source=5 closed: closed >>",
                r#"<< source=6 added: view "events(front)" >>"#,
                r#"<< capture 1: source=1 added: query "*" >>"#,
                "<< capture 1: source=1 dropped 2 transaction(s) >>",
                r#"<< capture 2: source=1 ended: query "*" >>"#,
            ]
        );
    }

    #[test]
    fn a_drop_notice_carries_its_time() {
        let event = Event::Dropped {
            id: crate::client::QueryId { id: 3 },
            count: 2,
            time: epoch_ms(3_000),
        };
        let mut buf: Vec<u8> = Vec::new();
        event
            .render(&mut Renderer::new(&mut buf, None), None)
            .unwrap();
        let line = String::from_utf8(buf).unwrap();
        assert!(
            line.contains("1970-01-01T00:00:03.000Z")
                && line.contains("<< source=3 dropped 2 transaction(s) >>"),
            "{line:?}"
        );
    }

    #[test]
    fn without_sources_neither_headers_nor_notices_name_them() {
        let no_sources = RenderOptions {
            sources: false,
            ..RenderOptions::default()
        };

        let event = Event::Dropped {
            id: crate::client::QueryId { id: 3 },
            count: 2,
            time: epoch_ms(3_000),
        };
        let mut buf: Vec<u8> = Vec::new();
        event
            .render(
                &mut Renderer::new(&mut buf, None).with_options(no_sources),
                None,
            )
            .unwrap();
        let line = String::from_utf8(buf).unwrap();
        assert!(line.contains("<< dropped 2 transaction(s) >>"), "{line:?}");

        let store = LocalStore::new(32768, 4096);
        unsafe { store.store_record_meta(raw_hex_meta(7)) };
        let node = store.new_node(Xid::new(42).unwrap(), 1).unwrap();
        let tree = node.into_tree_node();
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut renderer = Renderer::new(&mut buf, None).with_options(no_sources);
            let mut walker = walk_tree(0, tree.as_view().as_dyn(), None);
            let visit = walker.next().expect("one visit");
            renderer
                .render_visit(&visit, false, QueryId { id: 3 }, None)
                .unwrap();
        }
        let header = String::from_utf8(buf).unwrap();
        assert!(header.trim_end().ends_with("<< level=1 >>"), "{header:?}");
    }

    #[test]
    fn past_complete_notices_say_how_the_past_ended() {
        let id = crate::client::QueryId { id: 1 };
        let events = [
            Event::PastComplete {
                id,
                oldest: Some(SystemTime::now()),
                cut_short: false,
            },
            Event::PastComplete {
                id,
                oldest: None,
                cut_short: false,
            },
            Event::PastComplete {
                id,
                oldest: None,
                cut_short: true,
            },
        ];
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut renderer = Renderer::new(&mut buf, None);
            for event in &events {
                event.render(&mut renderer, None).unwrap();
            }
        }
        let buf = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = buf.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("s replayed) >>"), "{:?}", lines[0]);
        assert!(
            lines[1].ends_with("<< source=1 end of past (empty) >>"),
            "{:?}",
            lines[1]
        );
        assert!(
            lines[2].ends_with("<< source=1 end of past (cut short) >>"),
            "{:?}",
            lines[2]
        );
    }

    #[test]
    fn visit_item_render_emits_header_and_records() {
        let store = LocalStore::new(32768, 4096);
        unsafe { store.store_record_meta(raw_hex_meta(7)) };

        let xid = Xid::new(42).unwrap();
        let mut node = store.new_node(xid, 0).unwrap();
        node.add_record(RecordId::new(7).unwrap(), b"hello")
            .unwrap();
        node.add_record(RecordId::new(7).unwrap(), b"world")
            .unwrap();
        let tree = node.into_tree_node();

        let mut buf: Vec<u8> = Vec::new();
        {
            let mut renderer = Renderer::new(&mut buf, Some("MATCHED".to_string()));
            let mut walker = walk_tree(0, tree.as_view().as_dyn(), Some(xid));
            let visit = walker.next().expect("one visit");
            assert!(visit.matched());
            visit.render(&mut renderer, None).unwrap();
        }
        let buf = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = buf.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains(&format!("#{}", xid.get())));
        assert!(lines[0].contains("MATCHED"));
    }

    #[test]
    fn a_visit_renders_with_the_past_flag_and_query_given() {
        let store = LocalStore::new(32768, 4096);
        unsafe { store.store_record_meta(raw_hex_meta(7)) };

        let xid = Xid::new(42).unwrap();
        let mut node = store.new_node(xid, 1).unwrap();
        node.add_record(RecordId::new(7).unwrap(), b"hello")
            .unwrap();
        let tree = node.into_tree_node();

        let header = |past| {
            let mut buf: Vec<u8> = Vec::new();
            {
                let mut renderer = Renderer::new(&mut buf, None);
                let mut walker = walk_tree(0, tree.as_view().as_dyn(), None);
                let visit = walker.next().expect("one visit");
                renderer
                    .render_visit(&visit, past, QueryId { id: 3 }, None)
                    .unwrap();
            }
            let buf = String::from_utf8(buf).unwrap();
            assert_eq!(buf.lines().count(), 2, "{buf}");
            buf.lines().next().unwrap().to_string()
        };
        let past = header(true);
        assert!(past.starts_with("*   P  "), "{past}");
        assert!(past.ends_with("<< level=1 source=3 >>"), "{past}");
        let live = header(false);
        assert!(live.starts_with("*      "), "{live}");
        assert!(live.ends_with("<< level=1 source=3 >>"), "{live}");
    }

    #[test]
    fn with_record_identity_each_record_line_names_its_transaction() {
        let store = LocalStore::new(32768, 4096);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let alpha = registry
            .register(RecordSpec::new("alpha").format("%u8:n"))
            .unwrap()
            .id();
        let mut root = store.new_node(Xid::new(100).unwrap(), 1).unwrap();
        root.add_record(alpha, &[1]).unwrap();
        let mut child = root.new_linked(Xid::new(101).unwrap(), 2).unwrap();
        child.add_record(alpha, &[3]).unwrap();
        let tree = root.into_tree_node();
        drop(child);

        let mut buf: Vec<u8> = Vec::new();
        let options = RenderOptions {
            record_identity: true,
            ..RenderOptions::default()
        };
        Renderer::new(&mut buf, None)
            .with_options(options)
            .render_visits(
                walk_tree(0, tree.as_view().as_dyn(), None),
                false,
                QueryId { id: 1 },
                None,
            )
            .unwrap();
        let buf = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = buf.lines().collect();
        // Headers as without it; each record line names its own
        // transaction and keeps its nesting.
        assert_eq!(lines.len(), 4, "{buf}");
        assert!(lines[0].starts_with("*      "), "{buf}");
        assert!(lines[1].starts_with("-      +0.000    #100 "), "{buf}");
        assert!(lines[2].starts_with("**     "), "{buf}");
        assert!(lines[3].starts_with("--     +0.000    #101 "), "{buf}");
    }

    #[test]
    fn channel_record_renders_one_record_line() {
        let store: Rc<dyn MetaResolver> = Rc::new(MetaOnlyStore::with(raw_hex_meta(7)));
        let record = ChannelRecord::new_owned(
            Some(Rc::new(ChannelName::new("metrics", None).unwrap())),
            Xid::new(1).unwrap(),
            0,
            store,
            RecordId::new(7).unwrap(),
            epoch_ms(1_000),
            Vec::new(),
        );

        let mut buf: Vec<u8> = Vec::new();
        {
            let mut renderer = Renderer::new(&mut buf, None);
            record.render(&mut renderer, None).unwrap();
        }
        let buf = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = buf.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "ChannelRecord must render to exactly one line"
        );
        // A channel record is a `=` record line; the `@metrics` identity,
        // not a distinct marker, tells it apart from a `#xid` record.
        assert!(
            lines[0].starts_with("=   "),
            "channel record line must start with '=   ', got {:?}",
            lines[0]
        );
        assert!(
            lines[0].contains("@metrics"),
            "channel name must appear in the rendered line, got {:?}",
            lines[0]
        );
    }

    fn json_options() -> RenderOptions {
        RenderOptions {
            format: RenderFormat::Json,
            ..RenderOptions::default()
        }
    }

    #[test]
    fn json_renders_a_line_per_visit_and_one_per_tree() {
        let store = LocalStore::new(32768, 4096);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let alpha = registry
            .register(RecordSpec::new("alpha").format("%u8:n"))
            .unwrap()
            .id();
        let mut root = store.new_node(Xid::new(100).unwrap(), 1).unwrap();
        root.add_record(alpha, &[1]).unwrap();
        let mut child = root.new_linked(Xid::new(101).unwrap(), 2).unwrap();
        child.add_record(alpha, &[2]).unwrap();
        let tree = root.into_tree_node();
        drop(child);

        let render = |as_tree: bool| {
            let mut buf: Vec<u8> = Vec::new();
            {
                let mut renderer = Renderer::new(&mut buf, None).with_options(json_options());
                let visits = walk_tree(0, tree.as_view().as_dyn(), None);
                if as_tree {
                    renderer
                        .render_visits(visits, false, QueryId { id: 1 }, None)
                        .unwrap();
                } else {
                    for visit in visits {
                        renderer
                            .render_visit(&visit, false, QueryId { id: 1 }, None)
                            .unwrap();
                    }
                }
            }
            String::from_utf8(buf).unwrap()
        };

        let lines = render(false);
        let lines: Vec<serde_json::Value> = lines
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["xid"], 100);
        assert_eq!(lines[0]["source"], 1);
        assert_eq!(lines[0]["records"][0]["fields"]["n"], 1);
        assert_eq!(lines[1]["xid"], 101);
        assert_eq!(lines[1]["level"], 2);
        assert!(lines[0].get("parent").is_none());
        assert_eq!(lines[1]["parent"], 100);

        let tree_line = render(true);
        assert_eq!(tree_line.lines().count(), 1, "{tree_line}");
        let parsed: serde_json::Value = serde_json::from_str(&tree_line).unwrap();
        let xids: Vec<_> = parsed
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["xid"].clone())
            .collect();
        assert_eq!(xids, [100, 101]);

        // Some of the visits are one tree too.
        let mut buf: Vec<u8> = Vec::new();
        Renderer::new(&mut buf, None)
            .with_options(json_options())
            .render_visits(
                walk_tree(0, tree.as_view().as_dyn(), None).filter(|v| v.level() == 2),
                false,
                QueryId { id: 1 },
                None,
            )
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 1);
        assert_eq!(parsed[0]["xid"], 101);
        assert_eq!(parsed[0]["parent"], 100);
    }

    #[test]
    fn json_gives_each_transaction_its_parent() {
        let store = LocalStore::new(32768, 4096);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let alpha = registry
            .register(RecordSpec::new("alpha").format("%u8:n"))
            .unwrap()
            .id();

        // A root at level 1, a child at 2 with a grandchild at 3, and a
        // child at the root's own level.
        let mut root = store.new_node(Xid::new(100).unwrap(), 1).unwrap();
        root.add_record(alpha, &[1]).unwrap();
        let mut deeper = root.new_linked(Xid::new(101).unwrap(), 2).unwrap();
        deeper.add_record(alpha, &[2]).unwrap();
        let mut grandchild = deeper.new_linked(Xid::new(102).unwrap(), 3).unwrap();
        grandchild.add_record(alpha, &[3]).unwrap();
        let mut same = root.new_linked(Xid::new(103).unwrap(), 1).unwrap();
        same.add_record(alpha, &[4]).unwrap();
        let tree = root.into_tree_node();
        drop((deeper, grandchild, same));

        let mut buf: Vec<u8> = Vec::new();
        Renderer::new(&mut buf, None)
            .with_options(json_options())
            .render_visits(
                walk_tree(0, tree.as_view().as_dyn(), None),
                false,
                QueryId { id: 1 },
                None,
            )
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        let shape: Vec<(u64, u64, Option<u64>)> = parsed
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                let n = |key: &str| t[key].as_u64();
                (n("xid").unwrap(), n("level").unwrap(), n("parent"))
            })
            .collect();
        // The child at the root's level has the root as its parent.
        assert_eq!(
            shape,
            [
                (100, 1, None),
                (101, 2, Some(100)),
                (102, 3, Some(101)),
                (103, 1, Some(100)),
            ]
        );
    }

    #[test]
    fn json_renders_a_match_with_context_as_one_tree() {
        let store = LocalStore::new(32768, 4096);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let alpha = registry
            .register(RecordSpec::new("alpha").format("%u8:n"))
            .unwrap()
            .id();
        let mut root = store.new_node(Xid::new(100).unwrap(), 1).unwrap();
        root.add_record(alpha, &[1]).unwrap();
        let mut child = root.new_linked(Xid::new(101).unwrap(), 2).unwrap();
        child.add_record(alpha, &[2]).unwrap();
        let child_idx = child.as_view().idx();
        let tree = root.into_tree_node();
        let root_idx = tree.as_view().idx();
        drop(child);
        let view: Rc<dyn StoreView> = Rc::new(store.clone());
        let xid = Xid::new(101).unwrap();
        let alone = Match::new_owned(view.clone(), xid, child_idx, None);
        let in_context = Match::new_owned(view, xid, child_idx, Some(root_idx));

        let render = |m: &Match| {
            let mut buf: Vec<u8> = Vec::new();
            m.render(
                &mut Renderer::new(&mut buf, None).with_options(json_options()),
                None,
            )
            .unwrap();
            String::from_utf8(buf)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect::<Vec<serde_json::Value>>()
        };
        let xids = |line: &serde_json::Value| {
            line.as_array()
                .unwrap()
                .iter()
                .map(|t| t["xid"].clone())
                .collect::<Vec<_>>()
        };
        let matched = |line: &serde_json::Value| {
            line.as_array()
                .unwrap()
                .iter()
                .map(|t| t["matched"] == true)
                .collect::<Vec<_>>()
        };

        // The match is marked with no focus label.
        let lines = render(&in_context);
        assert_eq!(lines.len(), 1);
        assert_eq!(xids(&lines[0]), [100, 101]);
        assert_eq!(matched(&lines[0]), [false, true]);

        // Without context, the match is one object, naming its parent.
        let lines = render(&alone);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["xid"], 101);
        assert_eq!(lines[0]["parent"], 100);
        assert_eq!(lines[0]["matched"], true);
    }

    #[test]
    fn json_renders_notices_and_channel_records() {
        let dropped = Event::Dropped {
            id: QueryId { id: 3 },
            count: 2,
            time: epoch_ms(3_000),
        };
        let render = |event: &Event, options: RenderOptions| {
            let mut buf: Vec<u8> = Vec::new();
            event
                .render(
                    &mut Renderer::new(&mut buf, None).with_options(options),
                    None,
                )
                .unwrap();
            let buf = String::from_utf8(buf).unwrap();
            assert_eq!(buf.lines().count(), 1, "{buf}");
            serde_json::from_str::<serde_json::Value>(&buf).unwrap()
        };
        assert_eq!(
            render(&dropped, json_options()),
            serde_json::json!({"notice": "dropped 2 transaction(s)", "time": 3.0, "source": 3})
        );
        let no_sources = RenderOptions {
            sources: false,
            ..json_options()
        };
        assert_eq!(
            render(&dropped, no_sources),
            serde_json::json!({"notice": "dropped 2 transaction(s)", "time": 3.0})
        );
        let captured = Event::CaptureNote {
            generation: 2,
            time: epoch_ms(3_000),
            note: CaptureNote::Dropped {
                query: crate::client::CaptureSource {
                    kind: crate::client::SourceKind::Query {
                        with_context: false,
                    },
                    id: 1,
                    text: "*".into(),
                },
                count: 2,
            },
        };
        assert_eq!(
            render(&captured, json_options()),
            serde_json::json!({
                "notice": "capture 2: source=1 dropped 2 transaction(s)", "time": 3.0,
            })
        );

        let store: Rc<dyn MetaResolver> = Rc::new(MetaOnlyStore::with(raw_hex_meta(7)));
        let record = ChannelRecord::new_owned(
            Some(Rc::new(ChannelName::new("metrics", None).unwrap())),
            Xid::new(1).unwrap(),
            0,
            store,
            RecordId::new(7).unwrap(),
            epoch_ms(1_000),
            Vec::new(),
        );
        let event = Event::ChannelReady {
            id: crate::client::ChannelId::from_raw(1),
            record,
            past: true,
        };
        let parsed = render(&event, json_options());
        assert_eq!(parsed["channel"], "metrics");
        assert_eq!(parsed["time"], 1.0);
        assert_eq!(parsed["past"], true);
        assert_eq!(parsed["source"], 1);
        assert_eq!(parsed["record"], "test_7");
        assert!(render(&event, no_sources).get("source").is_none());
    }

    #[test]
    fn a_record_filter_renders_the_records_it_matches_under_every_header() {
        let store = LocalStore::new(32768, 4096);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let alpha = registry
            .register(RecordSpec::new("alpha").format("%u8:n"))
            .unwrap()
            .id();
        let beta = registry
            .register(RecordSpec::new("beta").format("%u8:n"))
            .unwrap()
            .id();

        let root_xid = Xid::new(100).unwrap();
        let child_xid = Xid::new(101).unwrap();
        let mut root = store.new_node(root_xid, 0).unwrap();
        root.add_record(alpha, &[1]).unwrap();
        root.add_record(beta, &[2]).unwrap();
        let mut child = root.new_linked(child_xid, root.level() + 1).unwrap();
        child.add_record(alpha, &[3]).unwrap();
        let tree = root.into_tree_node();
        drop(child);

        let filter = crate::query::compile("beta or vxid == 101", &registry).unwrap();
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut renderer = Renderer::new(&mut buf, None);
            for visit in walk_tree(0, tree.as_view().as_dyn(), None) {
                visit.render(&mut renderer, Some(&filter)).unwrap();
            }
        }
        let buf = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = buf.lines().collect();
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines[0].contains("#100"), "{lines:?}");
        assert!(lines[1].contains("beta"), "{lines:?}");
        assert!(lines[2].contains("#101"), "{lines:?}");
        assert!(lines[3].contains("alpha"), "{lines:?}");
    }

    #[test]
    fn markers_nest_by_level_from_the_walk_root() {
        let store = LocalStore::new(32768, 4096);
        let registry = RecordTypeRegistry::new(store.clone()).unwrap();
        let alpha = registry
            .register(RecordSpec::new("alpha").format("%u8:n"))
            .unwrap()
            .id();

        // A root at level 1, a child at 2 with a grandchild at 3, and a
        // child at the root's own level.
        let mut root = store.new_node(Xid::new(100).unwrap(), 1).unwrap();
        root.add_record(alpha, &[1]).unwrap();
        let mut deeper = root.new_linked(Xid::new(101).unwrap(), 2).unwrap();
        deeper.add_record(alpha, &[2]).unwrap();
        let mut grandchild = deeper.new_linked(Xid::new(102).unwrap(), 3).unwrap();
        grandchild.add_record(alpha, &[3]).unwrap();
        let mut same = root.new_linked(Xid::new(103).unwrap(), 1).unwrap();
        same.add_record(alpha, &[4]).unwrap();
        let tree = root.into_tree_node();
        let deeper = deeper.into_tree_node();
        drop((grandchild, same));

        let markers = |root: &crate::node::local::LocalTreeRef| -> Vec<String> {
            let mut buf: Vec<u8> = Vec::new();
            {
                let mut renderer = Renderer::new(&mut buf, None);
                for visit in walk_tree(0, root.as_view().as_dyn(), None) {
                    visit.render(&mut renderer, None).unwrap();
                }
            }
            String::from_utf8(buf)
                .unwrap()
                .lines()
                .map(|l| l.split_whitespace().next().unwrap().to_string())
                .collect()
        };
        // Pre-order: root, deeper, grandchild, then the same-level child,
        // which nests no deeper than the root.
        assert_eq!(
            markers(&tree),
            ["*", "-", "**", "--", "***", "---", "*", "-"]
        );
        // Walked from the level-2 child, it is the one at `*`.
        assert_eq!(markers(&deeper), ["*", "-", "**", "--"]);
    }

    #[test]
    fn a_record_filter_tests_a_channel_record_with_no_xid() {
        let store = Rc::new(MetaOnlyStore::with(raw_hex_meta(7)));
        let record = || {
            ChannelRecord::new_owned(
                Some(Rc::new(ChannelName::new("metrics", None).unwrap())),
                Xid::new(1).unwrap(),
                0,
                store.clone(),
                RecordId::new(7).unwrap(),
                epoch_ms(1_000),
                Vec::new(),
            )
        };
        let by_name = crate::query::compile("test_7", &*store).unwrap();
        let by_xid = crate::query::compile("vxid == 1", &*store).unwrap();

        let mut buf: Vec<u8> = Vec::new();
        {
            let mut renderer = Renderer::new(&mut buf, None);
            record().render(&mut renderer, Some(&by_name)).unwrap();
            record().render(&mut renderer, Some(&by_xid)).unwrap();
            Event::ChannelReady {
                id: crate::client::ChannelId { id: 1 },
                record: record(),
                past: false,
            }
            .render(&mut renderer, Some(&by_xid))
            .unwrap();
        }
        let buf = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = buf.lines().collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("@metrics") && lines[0].contains("test_7"),
            "{lines:?}"
        );
    }

    #[test]
    fn record_line_channel_constructor() {
        let store: Rc<dyn MetaResolver> = Rc::new(MetaOnlyStore::with(raw_hex_meta(7)));
        let record = ChannelRecord::new_owned(
            Some(Rc::new(ChannelName::new("metrics", None).unwrap())),
            Xid::new(1).unwrap(),
            0,
            store,
            RecordId::new(7).unwrap(),
            epoch_ms(1_000),
            Vec::new(),
        );
        // The `=` line for a channel record keeps the `@{name}` identity
        // in its body; this is the same line the `Render for ChannelRecord`
        // impl now emits (the constructor is how it builds it).
        let line = RecordLine::channel(&record);
        assert_eq!(
            line.styled(RenderOptions {
                markers: false,
                pad: false,
                ..RenderOptions::default()
            })
            .to_string(),
            "1970-01-01T00:00:01.000Z @metrics test_7 "
        );
        assert!(line.to_string().starts_with("=   "));
    }

    #[test]
    fn a_past_channel_record_flags_its_line() {
        let store: Rc<dyn MetaResolver> = Rc::new(MetaOnlyStore::with(raw_hex_meta(7)));
        let record = |past| Event::ChannelReady {
            id: crate::client::ChannelId { id: 1 },
            record: ChannelRecord::new_owned(
                Some(Rc::new(ChannelName::new("metrics", None).unwrap())),
                Xid::new(1).unwrap(),
                0,
                store.clone(),
                RecordId::new(7).unwrap(),
                epoch_ms(1_000),
                Vec::new(),
            ),
            past,
        };
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut renderer = Renderer::new(&mut buf, None);
            record(true).render(&mut renderer, None).unwrap();
            record(false).render(&mut renderer, None).unwrap();
        }
        let buf = String::from_utf8(buf).unwrap();
        let flags: Vec<&str> = buf
            .lines()
            .map(|line| &line[layout::MARKER_W + 1..layout::COL_TIME - 1])
            .collect();
        assert_eq!(flags, ["P ", "  "]);
    }

    #[test]
    fn record_line_renders_identity_name_payload() {
        let meta = raw_hex_meta(7);
        // "ABC" under the RawHex display spec renders as "41 42 43".
        let data = [0x41u8, 0x42, 0x43];
        // Compact body, no marker: the shape the FFI single-record render
        // uses (markers off so no `=`, pad off so single-spaced).
        let compact = RenderOptions {
            markers: false,
            pad: false,
            ..RenderOptions::default()
        };

        // Transaction record: identity is `#xid`, timestamp absolute.
        let line = RecordLine {
            timestamp: epoch_ms(1_000),
            xid: 100,
            channel: None,
            meta: &meta,
            data: &data,
            past: false,
        };
        assert_eq!(
            line.styled(compact).to_string(),
            "1970-01-01T00:00:01.000Z #100 test_7 41 42 43"
        );

        // Channel record: identity is `@name`, xid not rendered.
        let metrics = ChannelName::new("metrics", None).unwrap();
        let line = RecordLine {
            timestamp: epoch_ms(1_000),
            xid: 100,
            channel: Some(&metrics),
            meta: &meta,
            data: &data,
            past: false,
        };
        assert_eq!(
            line.styled(compact).to_string(),
            "1970-01-01T00:00:01.000Z @metrics test_7 41 42 43"
        );

        // Markers on prepends the `=` line marker (padded to the marker
        // field), and pad on aligns the fields to the layout columns.
        // Building the expectation from the layout widths avoids
        // hand-counting and tracks any future tuning of the grid.
        let line = RecordLine {
            timestamp: epoch_ms(1_000),
            xid: 100,
            channel: None,
            meta: &meta,
            data: &data,
            past: false,
        };
        // The lead is the `=` glyph, the rest of the marker field, the
        // blank flag field, and both separators.
        let expected = format!(
            "={lead:<lw$}{ts:<tw$} {id:<iw$} {name:<nw$} 41 42 43",
            lead = "",
            lw = records::layout::COL_TIME - 1,
            ts = "1970-01-01T00:00:01.000Z",
            id = "#100",
            name = "test_7",
            tw = records::layout::TS_W,
            iw = records::layout::ID_W,
            nw = records::layout::NAME_W,
        );
        // Default options are markers-on + pad-on, so `Display` matches.
        assert_eq!(line.to_string(), expected);
    }

    #[test]
    fn tree_walk_yields_preorder_with_matched_flag_only_on_focal() {
        let store = LocalStore::new(32768, 4096);
        unsafe { store.store_record_meta(raw_hex_meta(7)) };

        let root_xid = Xid::new(100).unwrap();
        let c1_xid = Xid::new(101).unwrap();
        let c2_xid = Xid::new(102).unwrap();

        let mut root = store.new_node(root_xid, 0).unwrap();
        root.add_record(RecordId::new(7).unwrap(), b"root").unwrap();
        let mut c1 = root.new_linked(c1_xid, root.level() + 1).unwrap();
        c1.add_record(RecordId::new(7).unwrap(), b"c1").unwrap();
        let mut c2 = root.new_linked(c2_xid, root.level() + 1).unwrap();
        c2.add_record(RecordId::new(7).unwrap(), b"c2").unwrap();
        let tree = root.into_tree_node();
        drop(c1);
        drop(c2);

        let mut buf: Vec<u8> = Vec::new();
        {
            let mut renderer = Renderer::new(&mut buf, Some("MATCHED".to_string()));
            for visit in walk_tree(0, tree.as_view().as_dyn(), Some(c1_xid)) {
                visit.render(&mut renderer, None).unwrap();
            }
        }
        let buf = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = buf.lines().collect();
        let root_pos = lines
            .iter()
            .position(|l| l.contains(&format!("#{}", root_xid.get())))
            .expect("root header");
        let c1_pos = lines
            .iter()
            .position(|l| l.contains(&format!("#{}", c1_xid.get())))
            .expect("c1 header");
        let c2_pos = lines
            .iter()
            .position(|l| l.contains(&format!("#{}", c2_xid.get())))
            .expect("c2 header");
        assert!(root_pos < c1_pos && c1_pos < c2_pos);
        assert!(lines[c1_pos].contains("MATCHED"));
        assert!(!lines[root_pos].contains("MATCHED"));
        assert!(!lines[c2_pos].contains("MATCHED"));
    }
}
