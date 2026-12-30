// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Demo producer binary for Rusty Vessel. Starts a Server, registers an
//! HTTP-flavoured record schema, and spawns worker threads that synthesise
//! client-side (and occasionally backend-side) transactions until Ctrl-C.

use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, ValueEnum};
use rand::seq::IndexedRandom;
use rand::{Rng, RngExt};

use rusty_vessel::channel::Channel;
use rusty_vessel::node::local::LocalStoreHandle;
use rusty_vessel::rusty_vessel_record;
use rusty_vessel::server::query::QueryRegistry;
use rusty_vessel::server::{Server, ServerSettings};
use rusty_vessel::transaction::TransactionMut;

// --- Records -----------------------------------------------------------------

rusty_vessel_record!(ClientReq {
    name: "clientreq",
    display: "{method} {url} from {client_ip}",
    fields: {
        method: enum(Get, Post, Put, Delete, Head, Patch),
        url: str,
        client_ip: ip,
    }
});

rusty_vessel_record!(ClientResp {
    name: "clientresp",
    display: "{status_code} ({bytes_sent} bytes, {time_ms} ms)",
    fields: {
        status_code: u16,
        bytes_sent: u32,
        time_ms: u32,
    }
});

rusty_vessel_record!(Bereq {
    name: "bereq",
    display: "{method} {url} -> {backend}",
    fields: {
        method: enum(Get, Post, Put, Delete, Head, Patch),
        url: str,
        backend: str,
    }
});

rusty_vessel_record!(Beresp {
    name: "beresp",
    display: "{status_code} ({bytes_received} bytes, {time_ms} ms)",
    fields: {
        status_code: u16,
        bytes_received: u32,
        time_ms: u32,
    }
});

rusty_vessel_record!(Log {
    name: "log",
    doc: "Narrative log lines per transaction",
    fields: {
        line: t,
    }
});

rusty_vessel_record!(ServerStats {
    name: "serverstats",
    display: "tick={tick} counter={counter}",
    fields: {
        tick: u64,
        counter: u64,
    }
});

rusty_vessel_record!(WorkerStarted {
    name: "workerstarted",
    display: "worker {worker_id} started",
    fields: {
        worker_id: u32,
    }
});

rusty_vessel_record!(WorkerStopped {
    name: "workerstopped",
    display: "worker {worker_id} stopped",
    fields: {
        worker_id: u32,
    }
});

rusty_vessel_record!(WorkerNote {
    name: "workernote",
    display: "worker {worker_id} at {tx_count} tx",
    fields: {
        worker_id: u32,
        tx_count: u64,
    }
});

struct Records {
    clientreq: ClientReq,
    clientresp: ClientResp,
    bereq: Bereq,
    beresp: Beresp,
    log: Log,
    server_stats: ServerStats,
    worker_started: WorkerStarted,
    worker_stopped: WorkerStopped,
    worker_note: WorkerNote,
}

// --- CLI ---------------------------------------------------------------------

#[derive(Clone, Copy, Debug, ValueEnum)]
enum XidArg {
    Random,
    Sequential,
}

#[derive(Parser, Debug)]
#[command(
    name = "demo-server",
    about = "Synthetic Rusty Vessel transaction producer"
)]
struct Args {
    /// Unix socket path to listen on.
    #[arg(short = 's', long, default_value = "/tmp/rusty-vessel-demo.sock")]
    socket: PathBuf,

    /// Number of worker threads.
    #[arg(short = 'w', long, default_value_t = 4)]
    workers: usize,

    /// Sleep between iterations, in milliseconds.
    #[arg(long, default_value_t = 500)]
    sleep_ms: u64,

    /// Emit a tree (client + backend child) every Nth transaction. 0 disables.
    #[arg(long, default_value_t = 3)]
    tree_every: u64,

    /// Transaction ID allocation strategy.
    #[arg(long, value_enum, default_value_t = XidArg::Random)]
    xid: XidArg,
}

// --- Xid source --------------------------------------------------------------

#[derive(Clone)]
enum XidSource {
    Random,
    Sequential(Arc<AtomicU64>),
}

impl XidSource {
    fn next(&self) -> NonZeroU64 {
        match self {
            XidSource::Random => loop {
                if let Some(x) = NonZeroU64::new(rand::random::<u64>()) {
                    return x;
                }
            },
            XidSource::Sequential(counter) => {
                let v = counter.fetch_add(1, Ordering::Relaxed);
                NonZeroU64::new(v).expect("sequential counter started at 1")
            }
        }
    }
}

// --- Content pools -----------------------------------------------------------

const URLS: &[&str] = &[
    "/",
    "/index.html",
    "/api/v1/users",
    "/api/v1/items",
    "/static/logo.png",
    "/login",
    "/health",
];

const BACKENDS: &[&str] = &["origin-1", "origin-2", "origin-cache"];

const STATUSES: &[u16] = &[200, 200, 200, 301, 404, 500, 503];

const WORKER_NOTE_EVERY: u64 = 50;
const METRICS_PERIOD_MS: u64 = 1000;
const METRICS_BACKLOG: u32 = 4;
const LIFECYCLE_BACKLOG: u32 = 2;

fn client_ips() -> [IpAddr; 4] {
    [
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 11)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 42)),
        IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)),
    ]
}

fn random_client_method<R: Rng>(rng: &mut R) -> ClientReqMethod {
    match rng.random_range(0..6) {
        0 => ClientReqMethod::Get,
        1 => ClientReqMethod::Post,
        2 => ClientReqMethod::Put,
        3 => ClientReqMethod::Delete,
        4 => ClientReqMethod::Head,
        _ => ClientReqMethod::Patch,
    }
}

fn random_backend_method<R: Rng>(rng: &mut R) -> BereqMethod {
    match rng.random_range(0..6) {
        0 => BereqMethod::Get,
        1 => BereqMethod::Post,
        2 => BereqMethod::Put,
        3 => BereqMethod::Delete,
        4 => BereqMethod::Head,
        _ => BereqMethod::Patch,
    }
}

// --- Worker ------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn run_worker(
    id: usize,
    store: LocalStoreHandle,
    qreg: Arc<QueryRegistry>,
    records: Arc<Records>,
    xid: XidSource,
    sleep_ms: u64,
    tree_every: u64,
    lifecycle: Arc<Mutex<Channel>>,
    shutdown: Arc<AtomicBool>,
) {
    let mut rng = rand::rng();
    let mut count: u64 = 0;
    let mut last_tick = Instant::now();
    let ips = client_ips();
    let worker_id = id as u32;

    {
        let mut ch = lifecycle.lock().unwrap();
        records.worker_started.write(&mut ch, worker_id).unwrap();
    }

    while !shutdown.load(Ordering::Relaxed) {
        count += 1;
        let is_tree = tree_every != 0 && count.is_multiple_of(tree_every);

        if count.is_multiple_of(WORKER_NOTE_EVERY) {
            let mut ch = lifecycle.lock().unwrap();
            records
                .worker_note
                .write(&mut ch, worker_id, count)
                .unwrap();
        }

        let url = *URLS.choose(&mut rng).unwrap();
        let status = *STATUSES.choose(&mut rng).unwrap();
        let client_ip = *ips.choose(&mut rng).unwrap();
        let bytes_sent = rng.random_range(128..8_192);
        let time_ms = rng.random_range(1..250);

        let mut root = match TransactionMut::new_root(xid.next(), 1, store.clone(), qreg.clone()) {
            Ok(tx) => tx,
            Err(e) => {
                log::warn!("worker {id}: failed to open root tx: {e}");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };

        records
            .clientreq
            .write(
                root.channel_mut(),
                random_client_method(&mut rng),
                url,
                client_ip,
            )
            .unwrap();
        records
            .log
            .write(root.channel_mut(), "client", ": ", "request received")
            .unwrap();
        records
            .clientresp
            .write(root.channel_mut(), status, bytes_sent, time_ms)
            .unwrap();

        if is_tree {
            let backend = *BACKENDS.choose(&mut rng).unwrap();
            let be_bytes = rng.random_range(64..16_384);
            let be_time = rng.random_range(1..200);
            match root.spawn_child(xid.next(), root.level() + 1) {
                Ok(mut child) => {
                    records
                        .bereq
                        .write(
                            child.channel_mut(),
                            random_backend_method(&mut rng),
                            url,
                            backend,
                        )
                        .unwrap();
                    records
                        .log
                        .write(child.channel_mut(), "backend", ": ", "fetch complete")
                        .unwrap();
                    records
                        .beresp
                        .write(child.channel_mut(), status, be_bytes, be_time)
                        .unwrap();
                }
                Err(e) => log::warn!("worker {id}: failed to spawn child tx: {e}"),
            }
        }

        log::debug!(
            "worker {id}: tx {count} url={url} status={status}{}",
            if is_tree { " (tree)" } else { "" }
        );

        if last_tick.elapsed() >= Duration::from_secs(10) {
            log::info!("worker {id}: {count} transactions produced");
            last_tick = Instant::now();
        }

        let mut remaining = sleep_ms;
        while remaining > 0 && !shutdown.load(Ordering::Relaxed) {
            let chunk = remaining.min(100);
            std::thread::sleep(Duration::from_millis(chunk));
            remaining -= chunk;
        }
    }

    {
        let mut ch = lifecycle.lock().unwrap();
        records.worker_stopped.write(&mut ch, worker_id).unwrap();
    }

    log::info!("worker {id}: shutting down after {count} transactions");
}

// --- main --------------------------------------------------------------------

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args = Args::parse();

    let server = Server::new(&args.socket, None, ServerSettings::default())?;

    let records = Arc::new(Records {
        clientreq: ClientReq::register(server.record_registry())?,
        clientresp: ClientResp::register(server.record_registry())?,
        bereq: Bereq::register(server.record_registry())?,
        beresp: Beresp::register(server.record_registry())?,
        log: Log::register(server.record_registry())?,
        server_stats: ServerStats::register(server.record_registry())?,
        worker_started: WorkerStarted::register(server.record_registry())?,
        worker_stopped: WorkerStopped::register(server.record_registry())?,
        worker_note: WorkerNote::register(server.record_registry())?,
    });

    let xid_source = match args.xid {
        XidArg::Random => XidSource::Random,
        XidArg::Sequential => XidSource::Sequential(Arc::new(AtomicU64::new(1))),
    };

    let shutdown = Arc::new(AtomicBool::new(false));
    {
        let shutdown = Arc::clone(&shutdown);
        ctrlc::set_handler(move || shutdown.store(true, Ordering::Relaxed))?;
    }

    log::info!("demo-server listening on {}", args.socket.display());
    log::info!(
        "workers={} sleep_ms={} tree_every={} xid={:?}",
        args.workers,
        args.sleep_ms,
        args.tree_every,
        args.xid
    );

    let channel_registry = Arc::clone(server.channel_registry());

    let mut metrics_channel = Channel::new(
        xid_source.next(),
        server.store().clone(),
        Some(METRICS_BACKLOG),
    )?;
    metrics_channel.register(Arc::clone(&channel_registry), "metrics", None)?;

    let lifecycle_channel = {
        let mut ch = Channel::new(
            xid_source.next(),
            server.store().clone(),
            Some(LIFECYCLE_BACKLOG),
        )?;
        ch.register(Arc::clone(&channel_registry), "lifecycle", None)?;
        Arc::new(Mutex::new(ch))
    };

    // Clients see every record type and channel from their first request
    server.start_accepting();

    let metrics_handle = {
        let shutdown = Arc::clone(&shutdown);
        let records = Arc::clone(&records);
        std::thread::spawn(move || {
            let mut tick: u64 = 0;
            while !shutdown.load(Ordering::Relaxed) {
                tick += 1;
                let counter: u64 = rand::random();
                if let Err(e) = records
                    .server_stats
                    .write(&mut metrics_channel, tick, counter)
                {
                    log::warn!("metrics publisher: write failed: {e}");
                }
                let mut remaining = METRICS_PERIOD_MS;
                while remaining > 0 && !shutdown.load(Ordering::Relaxed) {
                    let chunk = remaining.min(100);
                    std::thread::sleep(Duration::from_millis(chunk));
                    remaining -= chunk;
                }
            }
        })
    };

    let mut handles = Vec::with_capacity(args.workers);
    for id in 0..args.workers {
        let store = server.store().clone();
        let qreg = Arc::clone(server.query_registry());
        let records = Arc::clone(&records);
        let xid = xid_source.clone();
        let shutdown = Arc::clone(&shutdown);
        let lifecycle = Arc::clone(&lifecycle_channel);
        let sleep_ms = args.sleep_ms;
        let tree_every = args.tree_every;
        handles.push(std::thread::spawn(move || {
            run_worker(
                id, store, qreg, records, xid, sleep_ms, tree_every, lifecycle, shutdown,
            );
        }));
    }

    while !shutdown.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
    }
    log::info!("shutdown signal received; joining workers");

    for h in handles {
        if let Err(e) = h.join() {
            log::error!("worker thread panicked: {e:?}");
        }
    }

    if let Err(e) = metrics_handle.join() {
        log::error!("metrics publisher thread panicked: {e:?}");
    }

    log::info!("demo-server stopped");
    Ok(())
}
