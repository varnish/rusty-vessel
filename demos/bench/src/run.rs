// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One benchmark run: a server, emitter threads writing transactions
//! into its store, and optionally a client with queries open on it.
//!
//! A run fills the store first. With retention on, a busy server's
//! store is always full, and every node it writes was first taken back
//! from the retained past; that steady state is what is measured, not
//! the first pass over fresh memory.

use std::hint::black_box;
use std::io;
use std::num::NonZeroU64;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::ValueEnum;

use rusty_vessel::client::{Connector, Event, QueryExpr, QueryOptions, Session};
use rusty_vessel::node::local::{LocalStoreHandle, LogTime, NodeError};
use rusty_vessel::render::{Render, Renderer};
use rusty_vessel::server::query::QueryRegistry;
use rusty_vessel::server::{Server, ServerSettings};
use rusty_vessel::transaction::TransactionMut;

use crate::workload::{
    FETCH_RECORDS, REQUEST_HEAD_RECORDS, RESPONSE_RECORDS, Records, Request, Rng, SMALL_RECORDS,
    generate,
};

/// What one unit of emitter work writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Shape {
    /// One transaction of 3 records: the fixed cost of a transaction.
    Small,
    /// One transaction of 37 records: a client request served from cache.
    Http,
    /// Two transactions, 65 records: a client request and the backend
    /// fetch it caused, the fetch a child of the request.
    Tree,
}

impl Shape {
    pub fn name(self) -> &'static str {
        match self {
            Shape::Small => "small",
            Shape::Http => "http",
            Shape::Tree => "tree",
        }
    }
}

/// What the client does with a transaction delivered to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Consume {
    /// Count it.
    Count,
    /// Walk its records and read every payload byte.
    Read,
    /// Render it as text, into a sink.
    Render,
}

impl Consume {
    pub fn name(self) -> &'static str {
        match self {
            Consume::Count => "count",
            Consume::Read => "read",
            Consume::Render => "render",
        }
    }
}

/// A query the client opens.
#[derive(Clone, Debug)]
pub struct QuerySpec {
    pub text: String,
    pub with_context: bool,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub threads: usize,
    pub shape: Shape,
    pub warmup: Duration,
    pub duration: Duration,
    /// Retain finished transactions for replay, as a server does by
    /// default. Off, a transaction's nodes are free again as it ends.
    pub history: bool,
    pub map_mb: usize,
    /// Transactions a second to emit, over all threads; 0 is unpaced.
    /// A paced emitter starts its transactions at random, independent
    /// of the other emitters, as requests arrive at a server.
    pub rate: u64,
    pub queries: Vec<QuerySpec>,
    pub consume: Consume,
    /// Time the client idles after each match, to play a consumer
    /// slower than the emitters.
    pub client_delay: Duration,
    /// Time every transaction.
    pub latency: bool,
    /// Read the clock once per transaction rather than once per record.
    pub ts_cell: bool,
    /// Generate requests without emitting them: the harness's own cost.
    pub dry: bool,
    /// Pin each emitter to a CPU of its own.
    pub pin: bool,
    /// Give every emitter a server of its own, the segment split evenly
    /// between them. Nothing is then shared between emitters but the
    /// machine, which makes this the control a shared server's scaling
    /// is read against.
    pub isolated: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            threads: 1,
            shape: Shape::Http,
            warmup: Duration::from_secs(1),
            duration: Duration::from_secs(3),
            history: true,
            map_mb: 128,
            rate: 0,
            queries: Vec::new(),
            consume: Consume::Read,
            client_delay: Duration::ZERO,
            latency: false,
            ts_cell: false,
            dry: false,
            pin: true,
            isolated: false,
        }
    }
}

/// What the client saw during the measured window.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClientOutcome {
    /// Matches delivered.
    pub matches: u64,
    /// Records read, in [`Consume::Read`] mode.
    pub records: u64,
    /// Bytes of text rendered, in [`Consume::Render`] mode.
    pub rendered: u64,
    /// Matches the server reported dropping for the client's queries.
    pub dropped: u64,
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub elapsed: Duration,
    pub txns: u64,
    pub records: u64,
    /// Record payload bytes the server counted.
    pub bytes: u64,
    /// Emits that failed for want of a free node.
    pub errors: u64,
    /// Retained transactions released because the store was full.
    pub pressure_released: u64,
    pub node_capacity: usize,
    pub nodes_in_use: u32,
    /// CPU time the whole process spent in user and in kernel mode.
    pub cpu_user: Duration,
    pub cpu_sys: Duration,
    /// Times a thread of the process gave up its CPU to wait.
    pub voluntary_switches: u64,
    pub client: Option<ClientOutcome>,
    pub latency: Option<Histogram>,
}

impl Outcome {
    pub fn txn_rate(&self) -> f64 {
        self.txns as f64 / self.elapsed.as_secs_f64()
    }

    pub fn record_rate(&self) -> f64 {
        self.records as f64 / self.elapsed.as_secs_f64()
    }

    pub fn byte_rate(&self) -> f64 {
        self.bytes as f64 / self.elapsed.as_secs_f64()
    }

    /// CPUs the process kept busy, on average.
    pub fn cpus_busy(&self) -> f64 {
        (self.cpu_user + self.cpu_sys).as_secs_f64() / self.elapsed.as_secs_f64()
    }

    /// The share of the process's CPU time spent in the kernel.
    pub fn sys_share(&self) -> f64 {
        let total = (self.cpu_user + self.cpu_sys).as_secs_f64();
        if total == 0.0 {
            0.0
        } else {
            self.cpu_sys.as_secs_f64() / total
        }
    }

    /// Voluntary context switches for every thousand transactions.
    pub fn switches_per_kilo_txn(&self) -> f64 {
        if self.txns == 0 {
            0.0
        } else {
            self.voluntary_switches as f64 * 1000.0 / self.txns as f64
        }
    }
}

/// The process's resource usage so far.
struct Usage {
    user: Duration,
    sys: Duration,
    voluntary_switches: u64,
}

impl Usage {
    fn now() -> Usage {
        let timeval = |t: libc::timeval| {
            Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
        };
        // SAFETY: a zeroed rusage is valid, and getrusage fills it in.
        let usage = unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_SELF, &mut usage);
            usage
        };
        Usage {
            user: timeval(usage.ru_utime),
            sys: timeval(usage.ru_stime),
            voluntary_switches: usage.ru_nvcsw as u64,
        }
    }
}

// ---------------------------------------------------------------------------
// Histogram
// ---------------------------------------------------------------------------

/// Log-linear histogram of nanosecond values, 16 buckets to the octave:
/// a quantile is read to within about 6%.
#[derive(Clone, Debug)]
pub struct Histogram {
    buckets: Vec<u64>,
    count: u64,
    max: u64,
}

impl Histogram {
    const SUB_BITS: u32 = 4;

    pub fn new() -> Self {
        Histogram {
            buckets: vec![0; (64 << Self::SUB_BITS) as usize],
            count: 0,
            max: 0,
        }
    }

    fn index(v: u64) -> usize {
        let sub = 1u64 << Self::SUB_BITS;
        if v < sub {
            return v as usize;
        }
        let exp = 63 - v.leading_zeros();
        let shift = exp - Self::SUB_BITS;
        ((((shift + 1) as u64) << Self::SUB_BITS) | ((v >> shift) & (sub - 1))) as usize
    }

    /// Upper bound of bucket `i`.
    fn bound(i: usize) -> u64 {
        let sub = 1usize << Self::SUB_BITS;
        if i < sub {
            return i as u64;
        }
        let shift = (i >> Self::SUB_BITS) as u32 - 1;
        let mantissa = (sub | (i & (sub - 1))) as u64;
        ((mantissa + 1) << shift) - 1
    }

    #[inline]
    pub fn record(&mut self, v: u64) {
        self.buckets[Self::index(v)] += 1;
        self.count += 1;
        self.max = self.max.max(v);
    }

    pub fn merge(&mut self, other: &Histogram) {
        for (a, b) in self.buckets.iter_mut().zip(&other.buckets) {
            *a += b;
        }
        self.count += other.count;
        self.max = self.max.max(other.max);
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn max(&self) -> u64 {
        self.max
    }

    /// The value at quantile `q` of the recorded ones, in nanoseconds.
    pub fn quantile(&self, q: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let rank = ((self.count as f64 * q).ceil() as u64).clamp(1, self.count);
        let mut seen = 0;
        for (i, n) in self.buckets.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return Self::bound(i).min(self.max);
            }
        }
        self.max
    }
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

const PHASE_WARMUP: u8 = 0;
const PHASE_MEASURE: u8 = 1;
const PHASE_STOP: u8 = 2;

/// One writer's running totals, on cache lines of their own so that
/// publishing them costs the writer nothing shared.
#[repr(align(128))]
#[derive(Default)]
struct Slot {
    txns: AtomicU64,
    records: AtomicU64,
    errors: AtomicU64,
    dropped: AtomicU64,
    rendered: AtomicU64,
}

struct Shared {
    phase: AtomicU8,
    emitters: Vec<Slot>,
    client: Slot,
    client_failed: AtomicBool,
}

impl Shared {
    fn phase(&self) -> u8 {
        self.phase.load(Ordering::Relaxed)
    }

    fn emitted(&self) -> (u64, u64, u64) {
        self.emitters.iter().fold((0, 0, 0), |acc, s| {
            (
                acc.0 + s.txns.load(Ordering::Relaxed),
                acc.1 + s.records.load(Ordering::Relaxed),
                acc.2 + s.errors.load(Ordering::Relaxed),
            )
        })
    }

    fn consumed(&self) -> ClientOutcome {
        ClientOutcome {
            matches: self.client.txns.load(Ordering::Relaxed),
            records: self.client.records.load(Ordering::Relaxed),
            dropped: self.client.dropped.load(Ordering::Relaxed),
            rendered: self.client.rendered.load(Ordering::Relaxed),
        }
    }
}

// ---------------------------------------------------------------------------
// Emitting
// ---------------------------------------------------------------------------

struct Emitter<'a> {
    store: LocalStoreHandle,
    queries: Arc<QueryRegistry>,
    /// Borrowed, not a handle of the emitter's own: a count written by
    /// every emitter would sit on the cache line the record ids are
    /// read from, and the harness would be measuring itself.
    records: &'a Records,
    shape: Shape,
    ts_cell: bool,
    /// The last xid handed out. Each emitter has a range of its own:
    /// a shared counter would be the benchmark's contention, not the
    /// library's.
    xid: u64,
}

impl<'a> Emitter<'a> {
    /// Emitter `n` on `host`, with the `n`th range of xids.
    fn new(host: &'a Host, cfg: &Config, n: usize) -> Self {
        Emitter {
            store: host.server.store().clone(),
            queries: Arc::clone(host.server.query_registry()),
            records: &host.records.0,
            shape: cfg.shape,
            ts_cell: cfg.ts_cell,
            xid: (n as u64 + 1) << 40,
        }
    }

    fn next_xid(&mut self) -> NonZeroU64 {
        self.xid += 1;
        NonZeroU64::new(self.xid).expect("xid ranges start above zero")
    }

    /// Emit one unit of work for `req`. Returns the transactions and
    /// records written.
    fn emit(&mut self, req: &Request) -> Result<(u64, u64), NodeError> {
        let mut cell = LogTime::unset();
        let mut ts = self.ts_cell.then_some(&mut cell);
        let xid = self.next_xid();
        let mut root =
            TransactionMut::new_root(xid, 1, self.store.clone(), Arc::clone(&self.queries))?;
        let records = self.records;
        match self.shape {
            Shape::Small => {
                records.emit_small(root.channel_mut(), ts, req)?;
                Ok((1, SMALL_RECORDS))
            }
            Shape::Http => {
                records.emit_request_head(root.channel_mut(), ts.as_deref_mut(), req)?;
                records.emit_response(root.channel_mut(), ts, req)?;
                Ok((1, REQUEST_HEAD_RECORDS + RESPONSE_RECORDS))
            }
            Shape::Tree => {
                records.emit_request_head(root.channel_mut(), ts.as_deref_mut(), req)?;
                {
                    let child_xid = self.next_xid();
                    let mut child = root.spawn_child(child_xid, 2)?;
                    let mut child_cell = LogTime::unset();
                    let child_ts = self.ts_cell.then_some(&mut child_cell);
                    records.emit_fetch(child.channel_mut(), child_ts, req, xid.get())?;
                }
                records.emit_response(root.channel_mut(), ts, req)?;
                Ok((2, REQUEST_HEAD_RECORDS + FETCH_RECORDS + RESPONSE_RECORDS))
            }
        }
    }
}

/// Sleep, then spin, until `deadline`.
fn wait_until(deadline: Instant) {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let left = deadline - now;
        if left > Duration::from_micros(200) {
            std::thread::sleep(left - Duration::from_micros(100));
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Pin the calling thread to the `n`th CPU, physical cores before their
/// hyperthread siblings where the kernel numbers them that way.
#[cfg(target_os = "linux")]
fn pin_to_cpu(n: usize) {
    // SAFETY: a zeroed cpu_set_t is a valid empty set, and the calls
    // write within it.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        let cpus = libc::sysconf(libc::_SC_NPROCESSORS_ONLN).max(1) as usize;
        libc::CPU_SET(n % cpus, &mut set);
        libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &set);
    }
}

#[cfg(not(target_os = "linux"))]
fn pin_to_cpu(_n: usize) {}

fn emitter_thread(
    tid: usize,
    cfg: &Config,
    mut emitter: Emitter<'_>,
    shared: &Shared,
) -> Option<Histogram> {
    if cfg.pin {
        pin_to_cpu(tid);
    }
    let slot = &shared.emitters[tid];
    let mut rng = Rng::new(tid as u64 + 1);
    let mut hist = cfg.latency.then(Histogram::new);
    let (mut txns, mut records, mut errors) = (0u64, 0u64, 0u64);
    // Mean seconds between this emitter's transactions when paced.
    let interval = (cfg.rate > 0).then(|| cfg.threads as f64 / cfg.rate as f64);
    let mut next = Instant::now();

    loop {
        let phase = shared.phase();
        if phase == PHASE_STOP {
            break;
        }
        if let Some(interval) = interval {
            wait_until(next);
            // Exponential gaps: emitters on a common beat would meet at
            // every lock, which independent arrivals do not.
            let uniform = ((rng.next() >> 11) + 1) as f64 / (1u64 << 53) as f64;
            next += Duration::from_secs_f64(interval * -uniform.ln());
            // Having fallen far behind, do not burst to catch up.
            let now = Instant::now();
            if now > next + Duration::from_secs_f64(interval * 1000.0) {
                next = now;
            }
        }
        let req = generate(&mut rng);
        if cfg.dry {
            black_box(&req);
            txns += 1;
        } else {
            let started = (phase == PHASE_MEASURE && hist.is_some()).then(Instant::now);
            match emitter.emit(&req) {
                Ok((t, r)) => {
                    txns += t;
                    records += r;
                }
                Err(_) => {
                    errors += 1;
                    std::thread::yield_now();
                }
            }
            if let (Some(started), Some(hist)) = (started, hist.as_mut()) {
                hist.record(started.elapsed().as_nanos() as u64);
            }
        }
        slot.txns.store(txns, Ordering::Relaxed);
        slot.records.store(records, Ordering::Relaxed);
        slot.errors.store(errors, Ordering::Relaxed);
    }
    hist
}

// ---------------------------------------------------------------------------
// Consuming
// ---------------------------------------------------------------------------

/// Discards what is written to it, and counts the bytes.
struct CountingSink(u64);

impl io::Write for CountingSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn client_thread(
    socket: &Path,
    cfg: &Config,
    shared: &Shared,
    ready: mpsc::Sender<Result<()>>,
) -> Result<()> {
    let open = || -> Result<Session> {
        let mut connector = Connector::new(socket, "vessel-bench");
        let mut session = Session::connect(&mut connector, Some(Duration::from_secs(5)), |_| {
            ControlFlow::Continue(())
        })?
        .ok_or_else(|| anyhow!("connecting was interrupted"))?;
        for (i, q) in cfg.queries.iter().enumerate() {
            session
                .add_query(
                    QueryExpr::leaf(format!("query-{i}"), q.text.clone()),
                    QueryOptions {
                        with_context: q.with_context,
                        ..Default::default()
                    },
                )
                .with_context(|| format!("open query {:?}", q.text))?;
        }
        Ok(session)
    };
    let mut session = match open() {
        Ok(session) => {
            let _ = ready.send(Ok(()));
            session
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return Ok(());
        }
    };

    let slot = &shared.client;
    let mut sink = CountingSink(0);
    let mut renderer = Renderer::new(&mut sink, None);
    let (mut matches, mut records, mut dropped) = (0u64, 0u64, 0u64);
    while shared.phase() != PHASE_STOP {
        let Some(event) = session.poll(Some(Duration::from_millis(20)))? else {
            continue;
        };
        match &event {
            Event::QueryReady { m, .. } => {
                matches += 1;
                match cfg.consume {
                    Consume::Count => {}
                    Consume::Read => {
                        for visit in m.visits() {
                            for record in visit.records() {
                                records += 1;
                                black_box(record.data.iter().fold(0u8, |acc, b| acc ^ b));
                            }
                        }
                    }
                    Consume::Render => event.render(&mut renderer, None)?,
                }
            }
            Event::Dropped { count, .. } => dropped += count,
            Event::QueryError { error, .. } => bail!("query failed: {error}"),
            Event::Disconnected { info, .. } => bail!("disconnected: {info}"),
            _ => {}
        }
        let matched = matches!(event, Event::QueryReady { .. });
        drop(event);
        if matched && !cfg.client_delay.is_zero() {
            wait_until(Instant::now() + cfg.client_delay);
        }
        slot.txns.store(matches, Ordering::Relaxed);
        slot.records.store(records, Ordering::Relaxed);
        slot.dropped.store(dropped, Ordering::Relaxed);
        slot.rendered.store(renderer.writer().0, Ordering::Relaxed);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

/// Removes the server's socket and lock file when the run ends.
struct SocketPath(PathBuf);

impl SocketPath {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "vessel-bench-{}-{}.sock",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        SocketPath(std::env::temp_dir().join(name))
    }

    fn lock_path(&self) -> PathBuf {
        let mut name = self.0.clone().into_os_string();
        name.push(".lock");
        PathBuf::from(name)
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.lock_path());
    }
}

/// A value on cache lines of its own.
#[repr(align(128))]
struct Padded<T>(T);

/// A server and the workload's record types registered on it.
struct Host {
    server: Server,
    /// Read by every emitter for every record, so kept off the cache
    /// lines of whatever the allocator would have put beside it: were
    /// that something the emitters write, the harness would be
    /// measuring its own false sharing.
    records: Padded<Records>,
    socket: SocketPath,
}

impl Host {
    fn new(cfg: &Config, map_size: usize) -> Result<Host> {
        let socket = SocketPath::new();
        let defaults = ServerSettings::default();
        let settings = ServerSettings {
            name: "vessel-bench".to_string(),
            map_size,
            history_depth: if cfg.history {
                defaults.history_depth
            } else {
                0
            },
            ..defaults
        };
        let server = Server::new(&socket.0, None, settings).context("start server")?;
        let records = Padded(Records::register(server.record_registry())?);
        server.start_accepting();
        Ok(Host {
            server,
            records,
            socket,
        })
    }
}

pub fn run(cfg: &Config) -> Result<Outcome> {
    if cfg.threads == 0 {
        bail!("a run needs at least one emitter thread");
    }
    if cfg.isolated && !cfg.queries.is_empty() {
        bail!("an isolated run has no one server for a client to query");
    }
    let map_size = cfg.map_mb * 1024 * 1024;
    let hosts = if cfg.isolated {
        (0..cfg.threads)
            .map(|_| Host::new(cfg, map_size / cfg.threads))
            .collect::<Result<Vec<_>>>()?
    } else {
        vec![Host::new(cfg, map_size)?]
    };

    let shared = Shared {
        phase: AtomicU8::new(PHASE_WARMUP),
        emitters: (0..cfg.threads).map(|_| Slot::default()).collect(),
        client: Slot::default(),
        client_failed: AtomicBool::new(false),
    };
    // Emitter `n` of however many: the fillers take the numbers past
    // the emitter threads' own.
    let new_emitter = |host, n| Emitter::new(host, cfg, n);
    let record_bytes = || -> u64 {
        hosts
            .iter()
            .map(|h| h.server.counters().c_record_bytes().get())
            .sum()
    };
    let pressure_released = || -> u64 {
        hosts
            .iter()
            .map(|h| h.server.counters().c_history_pressure_release().get())
            .sum()
    };

    std::thread::scope(|scope| -> Result<Outcome> {
        let stop = |shared: &Shared| shared.phase.store(PHASE_STOP, Ordering::Relaxed);

        let client = if cfg.queries.is_empty() {
            None
        } else {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (shared, socket) = (&shared, hosts[0].socket.0.as_path());
            let handle = scope.spawn(move || {
                let result = client_thread(socket, cfg, shared, ready_tx);
                if result.is_err() {
                    shared.client_failed.store(true, Ordering::Relaxed);
                }
                result
            });
            ready_rx
                .recv()
                .context("client thread died")?
                .context("client setup")?;
            Some(handle)
        };

        // Fill the store, one node a transaction at the least.
        if !cfg.dry {
            let mut rng = Rng::new(0);
            for (i, host) in hosts.iter().enumerate() {
                let mut filler = new_emitter(host, cfg.threads + i);
                for _ in 0..host.server.store().capacity() {
                    let _ = filler.emit(&generate(&mut rng));
                }
            }
        }

        let emitters: Vec<_> = (0..cfg.threads)
            .map(|tid| {
                let emitter = new_emitter(&hosts[tid % hosts.len()], tid);
                let shared = &shared;
                scope.spawn(move || emitter_thread(tid, cfg, emitter, shared))
            })
            .collect();

        std::thread::sleep(cfg.warmup);
        shared.phase.store(PHASE_MEASURE, Ordering::Relaxed);
        let started = Instant::now();
        let emitted_0 = shared.emitted();
        let consumed_0 = shared.consumed();
        let bytes_0 = record_bytes();
        let released_0 = pressure_released();
        let usage_0 = Usage::now();

        std::thread::sleep(cfg.duration);
        let elapsed = started.elapsed();
        let emitted_1 = shared.emitted();
        let consumed_1 = shared.consumed();
        let bytes_1 = record_bytes();
        let released_1 = pressure_released();
        let usage_1 = Usage::now();
        let nodes_in_use = hosts.iter().map(|h| h.server.store().nodes_in_use()).sum();
        stop(&shared);

        let mut latency: Option<Histogram> = None;
        for handle in emitters {
            let hist = handle
                .join()
                .map_err(|_| anyhow!("emitter thread panicked"))?;
            if let Some(hist) = hist {
                match latency.as_mut() {
                    Some(total) => total.merge(&hist),
                    None => latency = Some(hist),
                }
            }
        }
        let client = match client {
            Some(handle) => {
                handle
                    .join()
                    .map_err(|_| anyhow!("client thread panicked"))?
                    .context("client")?;
                Some(ClientOutcome {
                    matches: consumed_1.matches - consumed_0.matches,
                    records: consumed_1.records - consumed_0.records,
                    dropped: consumed_1.dropped - consumed_0.dropped,
                    rendered: consumed_1.rendered - consumed_0.rendered,
                })
            }
            None => None,
        };
        if shared.client_failed.load(Ordering::Relaxed) {
            bail!("the client failed during the run");
        }

        Ok(Outcome {
            elapsed,
            txns: emitted_1.0 - emitted_0.0,
            records: emitted_1.1 - emitted_0.1,
            bytes: bytes_1 - bytes_0,
            errors: emitted_1.2 - emitted_0.2,
            pressure_released: released_1 - released_0,
            node_capacity: hosts.iter().map(|h| h.server.store().capacity()).sum(),
            nodes_in_use,
            cpu_user: usage_1.user - usage_0.user,
            cpu_sys: usage_1.sys - usage_0.sys,
            voluntary_switches: usage_1.voluntary_switches - usage_0.voluntary_switches,
            client,
            latency,
        })
    })
}
