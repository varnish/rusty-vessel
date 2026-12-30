// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Demo consumer binary for Rusty Vessel.
//!
//! Connects to a server (or opens an offline import file), opens one
//! query, and prints matching transactions. The source is a live
//! server, connected through a [`Connector`], or an offline import
//! file; either way a [`Session`], so everything downstream of source
//! selection is source-agnostic. A run reconnects when the server goes
//! away, exporting or not; an import reconnects at the file's next
//! server.

use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{ArgGroup, Parser};

use rusty_vessel::channel::ChannelPattern;
use rusty_vessel::client::{
    ChannelOptions, ClientError, Connector, ConnectorState, Event, ExportStats, QueryExpr,
    QueryOptions, ReplayMode, Session,
};
use rusty_vessel::query::CompiledQuery;
use rusty_vessel::registry::{DumpOptions, Schema, SchemaRegistry, TextOptions};
use rusty_vessel::render::{Render, Renderer};

/// How long `poll()` is allowed to sleep before we re-check the shutdown
/// flag. Small enough that ctrl-C feels prompt; large enough that an idle
/// poller does not spin.
const SHUTDOWN_TICK: Duration = Duration::from_millis(250);

/// The name the demo identifies as to the server.
const CLIENT_NAME: &str = "demo-client";

/// Replay mode selection. These become  `live`, `past-then-live`, and `past-only`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
enum ReplayArg {
    /// Only transactions and channel records that arrive after the
    /// query opens. The channels a subscription finds when it is made
    /// are fast-forwarded past their backlog.
    #[default]
    Live,
    /// Replay the retained past, then continue with live results.
    PastThenLive,
    /// Replay the retained past, then exit (like varnishlog's -d).
    PastOnly,
}

/// Encoding for `--dump-schema`. These become `json` and `toml`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
enum DumpFormat {
    /// JSON, for consumption by tooling.
    #[default]
    Json,
    /// TOML, the form the schema importer accepts: feeding a dump to
    /// codegen regenerates the headers it was dumped from.
    Toml,
}

impl From<ReplayArg> for ReplayMode {
    fn from(arg: ReplayArg) -> Self {
        match arg {
            ReplayArg::Live => ReplayMode::Live,
            ReplayArg::PastThenLive => ReplayMode::PastThenLive,
            ReplayArg::PastOnly => ReplayMode::PastOnly,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "demo-client",
    about = "Connect to a Rusty Vessel server and stream matching transactions",
    group(ArgGroup::new("schema_mode").args(["dump_schema", "records"])),
    group(
        ArgGroup::new("mode_selected")
            .multiple(true)
            .required(true)
            .args([
                "query",
                "context_query",
                "channel",
                "list_channels",
                "describe",
                "dump_schema",
                "records"
            ])
    )
)]
struct Args {
    /// Query: each finalized transaction is matched independently.
    /// Repeatable; mixable with `--context-query`.
    #[arg(
        short = 'q',
        long = "query",
        conflicts_with_all = ["list_channels", "dump_schema", "records"]
    )]
    query: Vec<String>,

    /// Query with context: matches fire on completed transaction
    /// trees (a root together with its linked children) and are
    /// rendered together. Repeatable; mixable with `-q`/`--query`.
    #[arg(
        long = "context-query",
        conflicts_with_all = ["list_channels", "dump_schema", "records"]
    )]
    context_query: Vec<String>,

    /// Subscribe to the channels each pattern in `<PATTERNS>` matches,
    /// including those registered later, each pattern a subscription of
    /// its own. Patterns are separated by the commas outside
    /// parentheses: `backend(a,b),expiry` is two. A pattern is
    /// `category(glob,...)`, `*` in a glob standing for any run of
    /// characters and an empty glob for a channel without a label; a bare
    /// `category` takes every channel in it. Repeatable; mixable with
    /// `-q`/`--context-query`. Channel records stream as `@<channel> ...`
    /// lines; channels joining and leaving show as notices.
    #[arg(
        short = 'C',
        long = "channel",
        value_name = "PATTERNS",
        value_parser = parse_channel_patterns,
        conflicts_with_all = ["list_channels", "dump_schema", "records"]
    )]
    channel: Vec<ChannelPatterns>,

    /// Render only the records this query matches, each tested on its
    /// own as a one-record transaction. Repeatable: a record renders when
    /// it matches any `-i`. Transaction headers and notices render
    /// regardless.
    #[arg(
        short = 'i',
        long = "include",
        value_name = "QUERY",
        conflicts_with_all = ["describe", "list_channels", "dump_schema", "records", "export"]
    )]
    include: Vec<String>,

    /// Render no record this query matches, tested as `-i` is.
    /// Repeatable: a record that matches any `-x` does not render.
    #[arg(
        short = 'x',
        long = "exclude",
        value_name = "QUERY",
        conflicts_with_all = ["describe", "list_channels", "dump_schema", "records", "export"]
    )]
    exclude: Vec<String>,

    /// How to treat the server's retained past before streaming live.
    /// Applies uniformly to every -q/--query, --context-query, and
    /// -C/--channel. An offline --import ignores it.
    #[arg(
        long = "replay",
        value_enum,
        default_value_t = ReplayArg::Live,
        conflicts_with_all = ["describe", "list_channels", "dump_schema", "records"]
    )]
    replay: ReplayArg,

    /// Shorthand for `--replay past-only`: replay the retained past,
    /// then exit (like varnishlog's -d).
    #[arg(
        short = 'd',
        conflicts_with_all = ["replay", "describe", "list_channels", "dump_schema", "records"]
    )]
    past: bool,

    /// Unix socket to connect to (the server's listen path).
    #[arg(short = 'n', long, default_value = "/tmp/rusty-vessel-demo.sock")]
    socket: PathBuf,

    /// How long the first connect waits for the server, in seconds, or
    /// `off` to wait until interrupted; `0` makes one attempt. Once
    /// connected, a run reconnects whenever the server stops,
    /// waiting until interrupted. Ignored with `--import`.
    #[arg(
        short = 't',
        long = "connect-timeout",
        default_value = "5",
        value_parser = parse_connect_timeout
    )]
    connect_timeout: ConnectTimeout,

    /// Parse and compile each query on the server without opening readers;
    /// print the compiled queries' pretty forms and exit.
    #[arg(long, conflicts_with_all = ["list_channels", "export", "dump_schema", "records"])]
    describe: bool,

    /// List the channel names, those registered on the server or, with
    /// --import, the file's at its start, and exit. Exclusive with `-q`,
    /// `--context-query`, `-C`, and `--describe`.
    #[arg(long, conflicts_with_all = ["query", "context_query", "channel", "describe", "export"])]
    list_channels: bool,

    /// Dump the source's record schema in machine-readable form and exit.
    /// Bare `--dump-schema` emits JSON; `--dump-schema=toml` emits the
    /// importable form. Exclusive with the streaming and parse-only modes.
    #[arg(
        long,
        value_enum,
        num_args = 0..=1,
        default_missing_value = "json",
        conflicts_with_all = ["query", "context_query", "channel", "describe", "list_channels", "export"]
    )]
    dump_schema: Option<DumpFormat>,

    /// List the source's record types and their fields as help for
    /// writing a query, then exit. Exclusive with the streaming and
    /// parse-only modes.
    #[arg(
        long,
        conflicts_with_all = ["dump_schema", "query", "context_query", "channel", "describe", "list_channels", "export"]
    )]
    records: bool,

    /// Include record types marked `unlisted`. Without this the schema
    /// output modes show the schema's default enumeration, which those
    /// types are excluded from by definition.
    #[arg(long, requires = "schema_mode")]
    unlisted: bool,

    /// Read events from an offline import file produced by `--export`
    /// instead of connecting to a live server. When set, `--socket` is
    /// ignored. Combines with `-q`, `--context-query`, `-C`, and
    /// `--export` to re-filter and re-emit the file's contents.
    #[arg(long)]
    import: Option<PathBuf>,

    /// Stream every match and channel record into a self-sufficient
    /// binary file at `<PATH>` instead of rendering to stdout. Requires
    /// at least one of `-q`, `--context-query`, or `-C`. Exclusive
    /// with `--describe` and `--list-channels`.
    #[arg(long, conflicts_with_all = ["describe", "list_channels", "dump_schema", "records"])]
    export: Option<PathBuf>,
}

/// How long the first connect waits for the server; `None` waits until
/// interrupted.
#[derive(Clone, Copy, Debug)]
struct ConnectTimeout(Option<Duration>);

fn parse_connect_timeout(s: &str) -> std::result::Result<ConnectTimeout, String> {
    if s == "off" {
        return Ok(ConnectTimeout(None));
    }
    let secs: f64 = s
        .parse()
        .map_err(|_| format!("expected seconds or `off`, got {s:?}"))?;
    Duration::try_from_secs_f64(secs)
        .map(|timeout| ConnectTimeout(Some(timeout)))
        .map_err(|e| format!("{s:?}: {e}"))
}

/// The patterns of one `-C`.
#[derive(Clone, Debug)]
struct ChannelPatterns(Vec<ChannelPattern>);

fn parse_channel_patterns(s: &str) -> std::result::Result<ChannelPatterns, String> {
    ChannelPattern::parse_list(s)
        .map(ChannelPatterns)
        .map_err(|part| format!("{part:?} is not a channel pattern"))
}

impl Args {
    /// The patterns of every `-C`, in order.
    fn channel_patterns(&self) -> impl Iterator<Item = &ChannelPattern> {
        self.channel.iter().flat_map(|patterns| &patterns.0)
    }

    /// The replay mode this run applies to every query and channel.
    /// `-d` is a shorthand for `--replay past-only`; the two are
    /// mutually exclusive at the clap layer, so `-d` simply wins when
    /// set and otherwise the `--replay` value (default `live`) stands.
    fn effective_replay(&self) -> ReplayMode {
        if self.past {
            ReplayMode::PastOnly
        } else {
            self.replay.into()
        }
    }

    /// The query of every `-i` and `-x`: a record matches it when it
    /// matches some `-i`, or there is none, and no `-x`. `None` without
    /// either.
    fn record_filter(&self) -> Option<QueryExpr> {
        let any = |option: &str, queries: &[String]| {
            queries
                .iter()
                .map(|q| QueryExpr::leaf(option, q.clone()))
                .reduce(QueryExpr::or)
        };
        let include = any("--include", &self.include);
        let exclude = any("--exclude", &self.exclude).map(QueryExpr::not);
        match (include, exclude) {
            (Some(include), Some(exclude)) => Some(include.and(exclude)),
            (include, exclude) => include.or(exclude),
        }
    }
}

fn eprint_pretty_error(err: &anyhow::Error) {
    // A query's compile errors print as their own multi-line report.
    for cause in err.chain() {
        if let Some(ClientError::Compile(e)) = cause.downcast_ref::<ClientError>() {
            e.eprint();
            return;
        }
    }
    eprintln!("{err:#}");
}

fn main() {
    if let Err(err) = run() {
        eprint_pretty_error(&err);
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();
    let shutdown = install_shutdown_handler()?;

    let Some((mut session, default_source_id)) = open_session(&args, &shutdown)? else {
        return Ok(());
    };

    if args.list_channels {
        for category in session.list_channels()? {
            for name in category.channel_names() {
                println!("{name}");
            }
        }
        return Ok(());
    }
    if let Some(format) = args.dump_schema {
        print!("{}", dump_schema_text(&session, format, args.unlisted)?);
        return Ok(());
    }
    if args.records {
        print!("{}", records_text(&session, args.unlisted));
        return Ok(());
    }
    if args.describe {
        describe_queries(&mut session, &args)?;
        return Ok(());
    }

    // The record filter, compiled against the schema of the server being
    // read, and again against each server reconnected to.
    let filter_expr = args.record_filter();
    let mut filter = filter_expr
        .as_ref()
        .map(|expr| compile_record_filter(expr, &*session.schema()))
        .transpose()?;

    log::info!(
        "queries={} context_queries={} channels={}",
        args.query.len(),
        args.context_query.len(),
        args.channel_patterns().count(),
    );
    add_readers(&mut session, &args)?;

    // Set up the sink: the renderer, which the event loop drives, or the
    // export, which the session writes as `poll` delivers.
    let stdout = io::stdout();
    let mut out = args.export.is_none().then(|| stdout.lock());
    let mut renderer = out
        .as_mut()
        .map(|o| Renderer::new(o, Some("MATCHED".to_string())));
    if let Some(path) = &args.export {
        let file = std::fs::File::create(path)
            .map_err(|e| anyhow::anyhow!("create {}: {e}", path.display()))?;
        session
            .export(file, &default_source_id)
            .with_context(|| format!("export to {}", path.display()))?;
    }

    // Event loop. A run reconnects when the server stops: to the next
    // server at the socket, or an import's next server in the file.
    // It ends when the session does not reconnect, or when interrupted.
    while !shutdown.load(Ordering::Relaxed) && !session.is_exhausted() {
        let Some(event) = session.poll(Some(SHUTDOWN_TICK))? else {
            continue;
        };
        match &event {
            Event::QueryError { id, error } => {
                let chain: Vec<String> =
                    std::iter::successors(Some(error as &dyn std::error::Error), |e| e.source())
                        .map(ToString::to_string)
                        .collect();
                log::warn!("source={} closed: {}", id.id(), chain.join(": "))
            }
            Event::Disconnected { info, .. } => log::warn!("disconnected: {info}"),
            Event::Waiting { state, .. } => log::info!("{}: {state}", args.socket.display()),
            Event::Reconnected { schema, .. } => {
                log::info!("reconnected");
                if let Some(expr) = &filter_expr {
                    filter = Some(compile_record_filter(expr, &**schema)?);
                }
            }
            _ => {}
        }
        if let Some(r) = &mut renderer {
            event.render(r, filter.as_ref())?;
        }
    }

    // End the export. The renderer needs no teardown.
    if let Some(path) = &args.export {
        let stats = session.end_export().context("finish export")?;
        log_export_stats(&stats, path);
    }

    // The server ended the connection and runs on.
    match session.disconnect_info() {
        Some(info) if !info.server_stopped() => Err(ClientError::Disconnected(info.clone()).into()),
        _ => Ok(()),
    }
}

/// Compile the record filter `expr` against `schema`.
fn compile_record_filter(expr: &QueryExpr, schema: &dyn SchemaRegistry) -> Result<CompiledQuery> {
    rusty_vessel::query::compile(expr.clone(), schema).map_err(|e| ClientError::Compile(e).into())
}

fn install_shutdown_handler() -> Result<Arc<AtomicBool>> {
    let shutdown = Arc::new(AtomicBool::new(false));
    let handler = Arc::clone(&shutdown);
    ctrlc::set_handler(move || handler.store(true, Ordering::Relaxed))?;
    Ok(shutdown)
}

/// Pick the session backing this run. Returns the [`Session`] plus the
/// default source id the exporter tags its output with, or `None` if
/// interrupted while connecting. Connecting waits up to
/// `--connect-timeout`, or until interrupted without one.
fn open_session(args: &Args, shutdown: &AtomicBool) -> Result<Option<(Session, String)>> {
    if let Some(path) = &args.import {
        let session =
            Session::import(path).with_context(|| format!("open import {}", path.display()))?;
        let file = session.file().expect("an import reads a file");
        log::info!(
            "opened import {} (source {:?}, clean_shutdown={})",
            path.display(),
            file.source_id(),
            file.is_clean()
        );
        let source_id = format!("filtered-from:{}", file.source_id());
        Ok(Some((session, source_id)))
    } else {
        let timeout = args.connect_timeout.0;
        let mut connector = Connector::new(&args.socket, CLIENT_NAME);
        let mut logged = None;
        let session = Session::connect(&mut connector, timeout, |state| {
            wait_for_server(&mut logged, state, &args.socket, shutdown)
        });
        let session = match session {
            Err(ClientError::Timeout) => bail!(
                "gave up after {:?}: {}: {}",
                timeout.unwrap_or_default(),
                args.socket.display(),
                connector.state()
            ),
            session => session?,
        };
        let Some(session) = session else {
            return Ok(None);
        };
        log::info!("connected to {}", args.socket.display());
        let source_id = format!("demo-client@{}", args.socket.display());
        Ok(Some((session, source_id)))
    }
}

/// A connector's `wait` while there is no server at `path`: log each
/// state it waits in, kept in `logged`, and stop on shutdown.
fn wait_for_server(
    logged: &mut Option<ConnectorState>,
    state: ConnectorState,
    path: &Path,
    shutdown: &AtomicBool,
) -> ControlFlow<()> {
    if *logged != Some(state) {
        log::info!("{}: {state}", path.display());
        *logged = Some(state);
    }
    if shutdown.load(Ordering::Relaxed) {
        ControlFlow::Break(())
    } else {
        ControlFlow::Continue(())
    }
}

/// Reduce the session's registered record types to the source-shape schema
/// both `--dump-schema` and `--records` render.
///
/// Works the same against a live server and an offline import: both expose
/// their record-type metadata through the session's schema registry. The
/// refresh picks up any registrations that landed between connecting and
/// reading the schema.
fn session_schema(session: &Session, unlisted: bool) -> Schema {
    let registry = session.schema();
    registry.refresh();
    rusty_vessel::registry::dump_schema(
        &registry.record_types(),
        DumpOptions {
            include_unlisted: unlisted,
        },
    )
}

/// Render the session's record schema in the requested encoding.
fn dump_schema_text(session: &Session, format: DumpFormat, unlisted: bool) -> Result<String> {
    let schema = session_schema(session, unlisted);
    match format {
        DumpFormat::Json => rusty_vessel::registry::to_json(&schema),
        DumpFormat::Toml => rusty_vessel::registry::to_toml(&schema),
    }
    .map_err(|e| anyhow::anyhow!("render schema dump: {e}"))
}

/// Render the record listing that helps a user write a query.
///
/// The width is the CLI's to choose, not the library's: `to_text` neither
/// inspects the terminal nor emits escape sequences.
fn records_text(session: &Session, unlisted: bool) -> String {
    let schema = session_schema(session, unlisted);
    rusty_vessel::registry::to_text(&schema, &TextOptions::default())
}

/// Add every `--query`, `--context-query`, and `-C/--channel` from
/// `args` to `session`.
fn add_readers(session: &mut Session, args: &Args) -> Result<()> {
    let replay = args.effective_replay();
    for q in &args.query {
        session.add_query(
            QueryExpr::leaf("--query", q.clone()),
            QueryOptions {
                replay,
                ..Default::default()
            },
        )?;
    }
    for q in &args.context_query {
        session.add_query(
            QueryExpr::leaf("--context-query", q.clone()),
            QueryOptions {
                with_context: true,
                replay,
                ..Default::default()
            },
        )?;
    }
    for pattern in args.channel_patterns() {
        let id = session.subscribe_channel(pattern, ChannelOptions { replay })?;
        let text = pattern.to_string();
        if session.channel_info(id).is_empty() {
            log::warn!("channel pattern {text:?} matches no channel yet");
        }
    }
    Ok(())
}

fn log_export_stats(stats: &ExportStats, path: &Path) {
    log::info!(
        "exported {} txn trees + {} channel records ({} schemas, {} bytes) to {}",
        stats.txn_trees,
        stats.channel_records,
        stats.schemas_written,
        stats.bytes_written,
        path.display(),
    );
}

/// Print the pretty-printed compiled form of every query, one per
/// `--query` / `--context-query` flag, separated by blank lines.
fn describe_queries(session: &mut Session, args: &Args) -> Result<()> {
    let replay = args.effective_replay();
    let mut first = true;
    for q in args.query.iter() {
        if !first {
            println!();
        }
        first = false;
        println!("# {q:?}");
        let pretty = session.describe_query(
            QueryExpr::leaf("--query", q.clone()),
            QueryOptions {
                replay,
                ..Default::default()
            },
        )?;
        println!("{pretty}");
    }
    for q in args.context_query.iter() {
        if !first {
            println!();
        }
        first = false;
        println!("# {q:?}");
        let pretty = session.describe_query(
            QueryExpr::leaf("--context-query", q.clone()),
            QueryOptions {
                with_context: true,
                replay,
                ..Default::default()
            },
        )?;
        println!("{pretty}");
    }
    Ok(())
}
