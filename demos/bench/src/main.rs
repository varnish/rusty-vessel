// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Benchmark harness for Rusty Vessel.
//!
//! `vessel-bench run` measures one configuration; `vessel-bench suite`
//! runs the set of them that answers the questions a host embedding the
//! library has:
//!
//! - what a transaction costs to emit, and how that scales with threads;
//! - what queries opened by a client add to that cost, since they are
//!   matched on the emitting thread;
//! - how many transactions a second a client can take delivery of
//!   before the server starts dropping matches;
//! - how long the slowest emits take.
//!
//! Build it with `--release`; the numbers of a debug build mean nothing.

mod run;
mod suite;
mod workload;

use std::time::Duration;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use run::{Config, Consume, QuerySpec, Shape};

#[derive(Parser, Debug)]
#[command(name = "vessel-bench", about = "Benchmark harness for Rusty Vessel")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Measure one configuration.
    Run(RunArgs),
    /// Run the whole suite and print its tables as Markdown.
    Suite(SuiteArgs),
}

#[derive(Args, Debug)]
struct RunArgs {
    /// Emitter threads.
    #[arg(short = 't', long, default_value_t = 1)]
    threads: usize,

    /// What each unit of emitter work writes.
    #[arg(short = 's', long, value_enum, default_value_t = Shape::Http)]
    shape: Shape,

    /// Seconds to run before measuring.
    #[arg(long, default_value_t = 1.0)]
    warmup: f64,

    /// Seconds to measure for.
    #[arg(short = 'd', long, default_value_t = 3.0)]
    duration: f64,

    /// Do not retain finished transactions for replay.
    #[arg(long)]
    no_history: bool,

    /// Size of the shared memory segment, in MiB.
    #[arg(long, default_value_t = 128)]
    map_mb: usize,

    /// Transactions a second to emit, over all threads; 0 is unpaced.
    #[arg(short = 'r', long, default_value_t = 0)]
    rate: u64,

    /// Open this query from a client. Repeatable.
    #[arg(short = 'q', long = "query")]
    query: Vec<String>,

    /// Open this query with context from a client. Repeatable.
    #[arg(long = "context-query")]
    context_query: Vec<String>,

    /// What the client does with each transaction delivered.
    #[arg(long, value_enum, default_value_t = Consume::Read)]
    consume: Consume,

    /// Microseconds the client idles after each match, to play a
    /// consumer slower than the emitters.
    #[arg(long, default_value_t = 0)]
    client_delay_us: u64,

    /// Time every transaction and report the distribution.
    #[arg(long)]
    latency: bool,

    /// Read the clock once per transaction rather than once per record.
    #[arg(long)]
    ts_cell: bool,

    /// Generate requests without emitting them: the harness's own cost.
    #[arg(long)]
    dry: bool,

    /// Leave the emitter threads unpinned.
    #[arg(long)]
    no_pin: bool,

    /// Give every emitter thread a server of its own, the segment split
    /// between them: the control a shared server's scaling is read
    /// against.
    #[arg(long)]
    isolated: bool,
}

#[derive(Args, Debug)]
struct SuiteArgs {
    /// Seconds to measure each configuration for.
    #[arg(short = 'd', long, default_value_t = 3.0)]
    duration: f64,

    /// Seconds each configuration runs before it is measured.
    #[arg(long, default_value_t = 1.0)]
    warmup: f64,

    /// Times to run each configuration; the median is reported.
    #[arg(short = 'n', long, default_value_t = 3)]
    repeat: usize,

    /// Run only the sections whose name contains this.
    #[arg(long)]
    only: Option<String>,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Run(args) => run_one(args),
        Command::Suite(args) => suite::run(&suite::Options {
            duration: Duration::from_secs_f64(args.duration),
            warmup: Duration::from_secs_f64(args.warmup),
            repeat: args.repeat.max(1),
            only: args.only,
        }),
    }
}

fn run_one(args: RunArgs) -> Result<()> {
    let queries = args
        .query
        .into_iter()
        .map(|text| QuerySpec {
            text,
            with_context: false,
        })
        .chain(args.context_query.into_iter().map(|text| QuerySpec {
            text,
            with_context: true,
        }))
        .collect();
    let cfg = Config {
        threads: args.threads,
        shape: args.shape,
        warmup: Duration::from_secs_f64(args.warmup),
        duration: Duration::from_secs_f64(args.duration),
        history: !args.no_history,
        map_mb: args.map_mb,
        rate: args.rate,
        queries,
        consume: args.consume,
        client_delay: Duration::from_micros(args.client_delay_us),
        latency: args.latency,
        ts_cell: args.ts_cell,
        dry: args.dry,
        pin: !args.no_pin,
        isolated: args.isolated,
    };
    let out = run::run(&cfg)?;

    let secs = out.elapsed.as_secs_f64();
    println!(
        "shape={} threads={} history={} measured={secs:.2}s",
        cfg.shape.name(),
        cfg.threads,
        if cfg.history { "on" } else { "off" },
    );
    println!(
        "emit: {} txn/s, {} records/s, {:.1} MiB/s payload, {:.0} ns per txn per thread",
        suite::si(out.txn_rate()),
        suite::si(out.record_rate()),
        out.byte_rate() / (1024.0 * 1024.0),
        cfg.threads as f64 * 1e9 / out.txn_rate(),
    );
    println!(
        "store: {}/{} nodes in use, {} retained transactions released under pressure, {} failed emits",
        out.nodes_in_use, out.node_capacity, out.pressure_released, out.errors,
    );
    println!(
        "cpu: {:.2} CPUs busy, {:.0}% of it in the kernel, {:.1} voluntary context switches per 1000 txns",
        out.cpus_busy(),
        out.sys_share() * 100.0,
        out.switches_per_kilo_txn(),
    );
    if let Some(client) = out.client {
        println!(
            "client ({}): {} matches/s delivered, {} records/s read, {:.1} MiB/s rendered, {} matches/s dropped",
            cfg.consume.name(),
            suite::si(client.matches as f64 / secs),
            suite::si(client.records as f64 / secs),
            client.rendered as f64 / secs / (1024.0 * 1024.0),
            suite::si(client.dropped as f64 / secs),
        );
    }
    if let Some(hist) = &out.latency {
        println!(
            "latency over {} txns: p50 {} p90 {} p99 {} p99.9 {} p99.99 {} max {}",
            hist.count(),
            suite::nanos(hist.quantile(0.50)),
            suite::nanos(hist.quantile(0.90)),
            suite::nanos(hist.quantile(0.99)),
            suite::nanos(hist.quantile(0.999)),
            suite::nanos(hist.quantile(0.9999)),
            suite::nanos(hist.max()),
        );
    }
    Ok(())
}
