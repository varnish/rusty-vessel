// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Structured diagnostics with ariadne rendering.
//!
//! A [`Diagnostic`] has one or more primary spans, zero or more secondary
//! labels, and an optional `help:` note. Rendering is done via free
//! functions ([`render_plain`], [`eprint`](fn@eprint)) that take a slice of
//! diagnostics and a slice of [`SourceEntry`] - the holder of those two
//! lists (e.g. [`CompileError`]) pairs them at render time.

use std::fmt;
use std::sync::Arc;

use ariadne::{Color, Config, IndexType, Label, Report, ReportKind, Source};

/// Index into a `sources` list that accompanies a diagnostic list.
pub type SourceId = u16;

/// Byte-offset span into a source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub source_id: SourceId,
}

impl Span {
    pub fn in_source(start: usize, end: usize, source_id: SourceId) -> Self {
        assert!(start <= end, "Span: start > end");
        Self {
            start,
            end,
            source_id,
        }
    }

    /// Join two spans covering the same source. Panics if the spans come
    /// from different sources - silently mixing them would label byte
    /// offsets from one source with another source's id, producing
    /// diagnostics that point at the wrong file.
    pub fn join(self, other: Span) -> Span {
        assert!(
            self.source_id == other.source_id,
            "Span::join across different source_ids"
        );
        Span::in_source(
            self.start.min(other.start),
            self.end.max(other.end),
            self.source_id,
        )
    }
}

impl ariadne::Span for Span {
    type SourceId = SourceId;

    fn source(&self) -> &Self::SourceId {
        &self.source_id
    }
    fn start(&self) -> usize {
        self.start
    }
    fn end(&self) -> usize {
        self.end
    }
}

/// Ariadne cache serving one `Source` per `source_id`. Lazily constructs
/// each `Source` on first fetch so we don't pay the line-indexing cost for
/// sources that have no diagnostics attached.
struct MultiSourceCache<'a> {
    entries: &'a [SourceEntry],
    sources: Vec<Option<Source<Arc<str>>>>,
}

impl<'a> MultiSourceCache<'a> {
    fn new(entries: &'a [SourceEntry]) -> Self {
        Self {
            sources: vec![None; entries.len()],
            entries,
        }
    }
}

impl ariadne::Cache<SourceId> for MultiSourceCache<'_> {
    type Storage = Arc<str>;

    fn fetch(&mut self, id: &SourceId) -> Result<&Source<Self::Storage>, impl std::fmt::Debug> {
        let idx = *id as usize;
        if idx >= self.entries.len() {
            return Err(format!("unknown source_id {id}"));
        }
        let slot = &mut self.sources[idx];
        if slot.is_none() {
            *slot = Some(Source::from(Arc::clone(&self.entries[idx].text)));
        }
        Ok(slot.as_ref().expect("populated above"))
    }

    fn display<'b>(&self, id: &'b SourceId) -> Option<impl std::fmt::Display + 'b> {
        let idx = *id as usize;
        self.entries.get(idx).map(|e| e.display_name.clone())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LabelInfo {
    pub span: Span,
    pub message: String,
}

/// A single diagnostic: headline message, one or more primary (red) spans,
/// zero or more secondary (yellow) context spans, and an optional help note.
#[derive(Clone, Debug, PartialEq)]
pub struct Diagnostic {
    pub message: String,
    /// Non-empty: at least one primary span identifies the offender.
    pub primaries: Vec<LabelInfo>,
    pub secondary: Vec<LabelInfo>,
    pub help: Option<String>,
}

impl Diagnostic {
    pub fn new(primary_span: Span, primary_msg: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            primaries: vec![LabelInfo {
                span: primary_span,
                message: primary_msg.into(),
            }],
            secondary: Vec::new(),
            help: None,
        }
    }

    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    pub fn with_label(mut self, span: Span, msg: impl Into<String>) -> Self {
        self.secondary.push(LabelInfo {
            span,
            message: msg.into(),
        });
        self
    }

    /// Append an additional primary (red) label.
    pub fn with_primary(mut self, span: Span, msg: impl Into<String>) -> Self {
        self.primaries.push(LabelInfo {
            span,
            message: msg.into(),
        });
        self
    }

    /// Anchor span used by ariadne to pick the reporting location.
    fn anchor(&self) -> Span {
        self.primaries
            .first()
            .expect("Diagnostic has no primary label")
            .span
    }

    fn build_report(&self, color: bool) -> Report<'_, Span> {
        let mut b = Report::build(ReportKind::Error, self.anchor())
            .with_config(
                Config::new()
                    .with_index_type(IndexType::Byte)
                    .with_color(color),
            )
            .with_message(&self.message);
        for p in &self.primaries {
            b = b.with_label(
                Label::new(p.span)
                    .with_message(&p.message)
                    .with_color(Color::Red),
            );
        }
        for sec in &self.secondary {
            b = b.with_label(
                Label::new(sec.span)
                    .with_message(&sec.message)
                    .with_color(Color::Yellow),
            );
        }
        if let Some(h) = &self.help {
            b = b.with_help(h);
        }
        b.finish()
    }
}

/// One source that diagnostics can reference by index.
#[derive(Clone, Debug)]
pub struct SourceEntry {
    pub text: Arc<str>,
    pub display_name: String,
}

impl SourceEntry {
    pub fn new(display_name: impl Into<String>, text: impl Into<Arc<str>>) -> Self {
        Self {
            text: text.into(),
            display_name: display_name.into(),
        }
    }
}

impl Default for SourceEntry {
    fn default() -> Self {
        Self {
            text: Arc::from(""),
            display_name: "<unknown>".into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Rendering - free functions over (diagnostics, sources). Callers that hold
// the two pieces (CompiledQuery, CompileError, ClientError::Compile)
// pass them in at render time.
// ---------------------------------------------------------------------------

/// Render as plain text (no ANSI escapes).
pub fn render_plain(diagnostics: &[Diagnostic], sources: &[SourceEntry]) -> String {
    let mut cache = MultiSourceCache::new(sources);
    let mut buf = Vec::new();
    for d in diagnostics {
        let _ = d.build_report(false).write(&mut cache, &mut buf);
    }
    String::from_utf8(buf).unwrap_or_default()
}

/// Render to stderr; ariadne consults `concolor` to decide whether to
/// emit ANSI escapes based on the stream's TTY status, `NO_COLOR`,
/// `CLICOLOR`/`FORCE_COLOR`, and `TERM`. The same decision is reachable
/// from elsewhere in the crate via `concolor::get(Stream::Stderr)`.
pub fn eprint(diagnostics: &[Diagnostic], sources: &[SourceEntry]) {
    let mut cache = MultiSourceCache::new(sources);
    for d in diagnostics {
        let _ = d.build_report(true).eprint(&mut cache);
    }
}

/// A query that failed to parse or compile, carrying the source list it
/// references and the diagnostics explaining why.
#[derive(Clone, Debug)]
pub struct CompileError {
    pub sources: Vec<SourceEntry>,
    pub diagnostics: Vec<Diagnostic>,
}

impl CompileError {
    pub fn new(sources: Vec<SourceEntry>, diagnostics: Vec<Diagnostic>) -> Self {
        Self {
            sources,
            diagnostics,
        }
    }

    pub fn eprint(&self) {
        eprint(&self.diagnostics, &self.sources);
    }

    pub fn render_plain(&self) -> String {
        render_plain(&self.diagnostics, &self.sources)
    }
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render_plain())
    }
}

impl std::error::Error for CompileError {}

// ---------------------------------------------------------------------------
// Conversions between the local rendering-focused `Diagnostic` and the wire
// `WireDiagnostic`. The wire type lives in `crate::protocol` so its serde
// evolution stays decoupled from local rendering changes.
// ---------------------------------------------------------------------------

use crate::protocol::{WireDiagnostic, WireLabelInfo, WireSourceEntry};

fn label_to_wire(l: &LabelInfo) -> WireLabelInfo {
    WireLabelInfo {
        span_start: l.span.start,
        span_end: l.span.end,
        source_id: l.span.source_id,
        message: l.message.clone(),
    }
}

fn wire_to_label(w: &WireLabelInfo) -> LabelInfo {
    LabelInfo {
        span: Span::in_source(w.span_start, w.span_end, w.source_id),
        message: w.message.clone(),
    }
}

impl From<&Diagnostic> for WireDiagnostic {
    fn from(d: &Diagnostic) -> Self {
        Self {
            message: d.message.clone(),
            primaries: d.primaries.iter().map(label_to_wire).collect(),
            secondary: d.secondary.iter().map(label_to_wire).collect(),
            help: d.help.clone(),
        }
    }
}

impl From<&WireDiagnostic> for Diagnostic {
    fn from(w: &WireDiagnostic) -> Self {
        Self {
            message: w.message.clone(),
            primaries: w.primaries.iter().map(wire_to_label).collect(),
            secondary: w.secondary.iter().map(wire_to_label).collect(),
            help: w.help.clone(),
        }
    }
}

impl From<&SourceEntry> for WireSourceEntry {
    fn from(e: &SourceEntry) -> Self {
        Self {
            source_name: e.display_name.clone(),
            text: e.text.to_string(),
        }
    }
}

impl From<&WireSourceEntry> for SourceEntry {
    fn from(w: &WireSourceEntry) -> Self {
        Self {
            text: Arc::from(w.text.as_str()),
            display_name: w.source_name.clone(),
        }
    }
}

/// Convert a slice of local diagnostics + sources into the wire-level vecs.
pub fn to_wire(
    diagnostics: &[Diagnostic],
    sources: &[SourceEntry],
) -> (Vec<WireSourceEntry>, Vec<WireDiagnostic>) {
    (
        sources.iter().map(WireSourceEntry::from).collect(),
        diagnostics.iter().map(WireDiagnostic::from).collect(),
    )
}

/// Rebuild local diagnostics + sources from the wire-level vecs.
pub fn from_wire(
    sources: Vec<WireSourceEntry>,
    diagnostics: Vec<WireDiagnostic>,
) -> (Vec<SourceEntry>, Vec<Diagnostic>) {
    (
        sources.iter().map(SourceEntry::from).collect(),
        diagnostics.iter().map(Diagnostic::from).collect(),
    )
}
