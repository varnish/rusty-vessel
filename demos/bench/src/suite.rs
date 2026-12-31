// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The benchmark suite: the configurations worth comparing, run in
//! turn, each section printed as a Markdown table.

use std::cell::Cell;
use std::io::Write;
use std::time::Duration;

use anyhow::Result;

use crate::run::{self, Config, Consume, Outcome, QuerySpec, Shape};

pub struct Options {
    pub duration: Duration,
    pub warmup: Duration,
    pub repeat: usize,
    pub only: Option<String>,
}

/// A count or rate with an SI suffix, three significant digits.
pub fn si(v: f64) -> String {
    let (scaled, suffix) = if v >= 1e9 {
        (v / 1e9, "G")
    } else if v >= 1e6 {
        (v / 1e6, "M")
    } else if v >= 1e3 {
        (v / 1e3, "k")
    } else {
        (v, "")
    };
    if scaled >= 100.0 || (suffix.is_empty() && scaled.fract() == 0.0) {
        format!("{scaled:.0}{suffix}")
    } else if scaled >= 10.0 {
        format!("{scaled:.1}{suffix}")
    } else {
        format!("{scaled:.2}{suffix}")
    }
}

/// A duration in nanoseconds, in the unit that reads best.
pub fn nanos(ns: u64) -> String {
    let v = ns as f64;
    if v >= 1e9 {
        format!("{:.2} s", v / 1e9)
    } else if v >= 1e6 {
        format!("{:.2} ms", v / 1e6)
    } else if v >= 1e3 {
        format!("{:.2} µs", v / 1e3)
    } else {
        format!("{ns} ns")
    }
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    }
}

/// The runs of one configuration.
struct Runs(Vec<Outcome>);

impl Runs {
    fn median(&self, f: impl Fn(&Outcome) -> f64) -> f64 {
        median(self.0.iter().map(f).collect())
    }

    fn txn_rate(&self) -> f64 {
        self.median(Outcome::txn_rate)
    }

    /// How far the runs' transaction rates lie from their median, as
    /// the larger of the two distances, in percent.
    fn spread(&self) -> f64 {
        let mid = self.txn_rate();
        self.0
            .iter()
            .map(|o| ((o.txn_rate() - mid) / mid).abs() * 100.0)
            .fold(0.0, f64::max)
    }

    fn client(&self, f: impl Fn(&run::ClientOutcome) -> u64) -> f64 {
        self.median(|o| o.client.as_ref().map_or(0.0, |c| f(c) as f64) / o.elapsed.as_secs_f64())
    }
}

struct Suite<'a> {
    opts: &'a Options,
    /// Emits that failed, over every run so far.
    failed_emits: Cell<u64>,
}

impl Suite<'_> {
    fn base(&self) -> Config {
        Config {
            warmup: self.opts.warmup,
            duration: self.opts.duration,
            ..Config::default()
        }
    }

    fn measure(&self, cfg: &Config) -> Result<Runs> {
        let mut outcomes = Vec::with_capacity(self.opts.repeat);
        for _ in 0..self.opts.repeat {
            let outcome = run::run(cfg)?;
            self.failed_emits
                .set(self.failed_emits.get() + outcome.errors);
            outcomes.push(outcome);
            eprint!(".");
            let _ = std::io::stderr().flush();
        }
        Ok(Runs(outcomes))
    }

    fn wanted(&self, section: &str) -> bool {
        self.opts
            .only
            .as_deref()
            .is_none_or(|only| section.contains(only))
    }

    /// Emit throughput against emitter threads: on one server with
    /// retention, on one without, and on a server per thread.
    fn scaling(&self) -> Result<()> {
        println!("\n## scaling: emit throughput by emitter threads\n");
        println!(
            "Shape `http` (37 records a transaction), unpaced, no client attached. \
             `isolated` gives every thread a server of its own, the segment split between \
             them: nothing is shared but the machine.\n"
        );
        println!(
            "| server | threads | txn/s | spread | records/s | payload MiB/s | ns/txn per thread | speedup | CPUs busy | in kernel | waits per 1000 txn |"
        );
        println!("|:---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
        let modes = [
            ("shared, retention on", true, false),
            ("shared, retention off", false, false),
            ("isolated, retention on", true, true),
        ];
        for (label, history, isolated) in modes {
            let mut single = None;
            for threads in [1, 2, 4, 8, 16] {
                let cfg = Config {
                    threads,
                    history,
                    isolated,
                    ..self.base()
                };
                let runs = self.measure(&cfg)?;
                let rate = runs.txn_rate();
                let single = *single.get_or_insert(rate);
                println!(
                    "| {label} | {threads} | {} | ±{:.1}% | {} | {:.0} | {:.0} | {:.2}x | {:.1} | {:.0}% | {:.1} |",
                    si(rate),
                    runs.spread(),
                    si(runs.median(Outcome::record_rate)),
                    runs.median(Outcome::byte_rate) / (1024.0 * 1024.0),
                    threads as f64 * 1e9 / rate,
                    rate / single,
                    runs.median(Outcome::cpus_busy),
                    runs.median(Outcome::sys_share) * 100.0,
                    runs.median(Outcome::switches_per_kilo_txn),
                );
            }
        }
        Ok(())
    }

    /// What a transaction costs by its shape, and what the per-record
    /// clock read is of that.
    fn shapes(&self) -> Result<()> {
        println!("\n## shapes: cost of a transaction, one emitter thread\n");
        println!(
            "Unpaced, no client attached. `tree` is two transactions; its ns/txn is for each.\n"
        );
        println!(
            "| shape | retention | clock read | txn/s | spread | ns/txn | ns/record | payload bytes/txn |"
        );
        println!("|:---|:---|:---|---:|---:|---:|---:|---:|");
        let dry = self.measure(&Config {
            dry: true,
            ..self.base()
        })?;
        println!(
            "| (generator only) | - | - | {} | ±{:.1}% | {:.1} | - | - |",
            si(dry.txn_rate()),
            dry.spread(),
            1e9 / dry.txn_rate(),
        );
        for shape in [Shape::Small, Shape::Http, Shape::Tree] {
            for (history, ts_cell) in [(true, false), (true, true), (false, false)] {
                let cfg = Config {
                    shape,
                    history,
                    ts_cell,
                    ..self.base()
                };
                let runs = self.measure(&cfg)?;
                let rate = runs.txn_rate();
                println!(
                    "| {} | {} | {} | {} | ±{:.1}% | {:.0} | {:.1} | {:.0} |",
                    shape.name(),
                    if history { "on" } else { "off" },
                    if ts_cell { "per txn" } else { "per record" },
                    si(rate),
                    runs.spread(),
                    1e9 / rate,
                    1e9 / runs.median(Outcome::record_rate),
                    runs.median(|o| o.bytes as f64 / o.txns.max(1) as f64),
                );
            }
        }
        Ok(())
    }

    /// What open queries cost the emitters, which match them.
    fn queries(&self) -> Result<()> {
        println!("\n## queries: what open queries cost the emitters\n");
        println!(
            "Unpaced. A query is matched on the emitting thread as each transaction ends; \
             the client reads every record delivered to it. `added` is the emitter time a \
             transaction costs over the same run with no query open.\n"
        );
        println!(
            "| threads | shape | queries open | txn/s emitted | spread | vs none | added ns/txn | matches/s delivered | matches/s dropped |"
        );
        println!("|---:|:---|:---|---:|---:|---:|---:|---:|---:|");
        let plain = |text: &str, n: usize| -> Vec<QuerySpec> {
            (0..n)
                .map(|_| QuerySpec {
                    text: text.to_string(),
                    with_context: false,
                })
                .collect()
        };
        let context = |text: &str| -> Vec<QuerySpec> {
            vec![QuerySpec {
                text: text.to_string(),
                with_context: true,
            }]
        };
        const SELECTIVE: &str = "RespStatus == 503";
        const REGEX: &str = r#"ReqHeader:user-agent ~ "bot|spider|crawl""#;
        const COMPOUND: &str =
            r#"ReqURL ~ "^/api/" and RespStatus >= 500 and Timestamp:Resp[since_start] > 0.05"#;
        let cases: Vec<(Shape, String, Vec<QuerySpec>)> = vec![
            (Shape::Http, "none".into(), vec![]),
            (
                Shape::Http,
                format!("1 x `{SELECTIVE}` (1 in 64 matches)"),
                plain(SELECTIVE, 1),
            ),
            (
                Shape::Http,
                format!("1 x `{REGEX}` (none match)"),
                plain(REGEX, 1),
            ),
            (
                Shape::Http,
                format!("1 x `{COMPOUND}` (few match)"),
                plain(COMPOUND, 1),
            ),
            (
                Shape::Http,
                format!("16 x `{SELECTIVE}`"),
                plain(SELECTIVE, 16),
            ),
            (Shape::Http, format!("16 x `{REGEX}`"), plain(REGEX, 16)),
            (Shape::Http, "1 x match-all".into(), plain("", 1)),
            (Shape::Tree, "none".into(), vec![]),
            (
                Shape::Tree,
                format!("1 x `{SELECTIVE}`, with context"),
                context(SELECTIVE),
            ),
            (
                Shape::Tree,
                "1 x match-all, with context".into(),
                context(""),
            ),
        ];
        for threads in [1, 4] {
            let mut baseline = 0.0;
            for (shape, label, queries) in &cases {
                let none = queries.is_empty();
                let cfg = Config {
                    threads,
                    shape: *shape,
                    queries: queries.clone(),
                    ..self.base()
                };
                let runs = self.measure(&cfg)?;
                let rate = runs.txn_rate();
                if none {
                    baseline = rate;
                }
                let dash = |v: String| if none { "-".to_string() } else { v };
                println!(
                    "| {threads} | {} | {label} | {} | ±{:.1}% | {} | {} | {} | {} |",
                    shape.name(),
                    si(rate),
                    runs.spread(),
                    dash(format!("{:+.1}%", (rate / baseline - 1.0) * 100.0)),
                    dash(format!(
                        "{:+.0}",
                        threads as f64 * 1e9 / rate - threads as f64 * 1e9 / baseline
                    )),
                    dash(si(runs.client(|c| c.matches))),
                    dash(si(runs.client(|c| c.dropped))),
                );
            }
        }
        Ok(())
    }

    /// How much a client with a match-all query receives of what is
    /// emitted.
    fn delivery(&self) -> Result<()> {
        println!("\n## delivery: what a client receives of a match-all query\n");
        println!(
            "Shape `http`, one client with one match-all query open. The server drops \
             matches while the query's buffer (1024 matches) is full, and tells the client \
             how many.\n"
        );
        println!(
            "| client does | emitters | target txn/s | txn/s emitted | matches/s delivered | matches/s dropped | delivered | text MiB/s |"
        );
        println!("|:---|---:|---:|---:|---:|---:|---:|---:|");
        let slow = Duration::from_micros(10);
        let cases: [(&str, Consume, Duration, usize, u64); 11] = [
            ("count", Consume::Count, Duration::ZERO, 1, 0),
            ("count", Consume::Count, Duration::ZERO, 4, 0),
            ("read records", Consume::Read, Duration::ZERO, 1, 0),
            ("read records", Consume::Read, Duration::ZERO, 4, 0),
            ("render text", Consume::Render, Duration::ZERO, 1, 50_000),
            ("render text", Consume::Render, Duration::ZERO, 1, 100_000),
            ("render text", Consume::Render, Duration::ZERO, 1, 150_000),
            ("render text", Consume::Render, Duration::ZERO, 1, 200_000),
            ("render text", Consume::Render, Duration::ZERO, 1, 400_000),
            ("render text", Consume::Render, Duration::ZERO, 1, 0),
            ("read records, then idle 10 µs", Consume::Read, slow, 1, 0),
        ];
        for (label, consume, client_delay, threads, rate) in cases {
            let cfg = Config {
                threads,
                rate,
                consume,
                client_delay,
                queries: vec![QuerySpec {
                    text: String::new(),
                    with_context: false,
                }],
                ..self.base()
            };
            let runs = self.measure(&cfg)?;
            let emitted = runs.txn_rate();
            let delivered = runs.client(|c| c.matches);
            println!(
                "| {label} | {threads} | {} | {} | {} | {} | {:.1}% | {} |",
                target(rate),
                si(emitted),
                si(delivered),
                si(runs.client(|c| c.dropped)),
                delivered / emitted * 100.0,
                if consume == Consume::Render {
                    format!("{:.0}", runs.client(|c| c.rendered) / (1024.0 * 1024.0))
                } else {
                    "-".to_string()
                },
            );
        }
        Ok(())
    }

    /// The distribution of the time one transaction takes to emit.
    fn latency(&self) -> Result<()> {
        println!("\n## latency: time to emit one transaction\n");
        println!(
            "Shape `http`, retention on unless noted. Every transaction is timed from before \
             it is opened to after it is finalized; the runs of a configuration are pooled. \
             A paced emitter starts its transactions at random intervals, independent of the \
             others, and spins between them.\n"
        );
        println!(
            "| threads | target txn/s | variant | txn/s emitted | p50 | p90 | p99 | p99.9 | p99.99 | max |"
        );
        println!("|---:|---:|:---|---:|---:|---:|---:|---:|---:|---:|");
        let query = |text: &str| {
            vec![QuerySpec {
                text: text.to_string(),
                with_context: false,
            }]
        };
        struct Case {
            threads: usize,
            rate: u64,
            variant: &'static str,
            history: bool,
            isolated: bool,
            queries: Vec<QuerySpec>,
        }
        let case = |threads, rate| Case {
            threads,
            rate,
            variant: "-",
            history: true,
            isolated: false,
            queries: vec![],
        };
        let cases = [
            case(1, 100_000),
            case(1, 0),
            case(8, 100_000),
            case(8, 200_000),
            case(8, 400_000),
            case(8, 800_000),
            case(8, 0),
            Case {
                variant: "retention off",
                history: false,
                ..case(8, 0)
            },
            Case {
                variant: "a server per thread",
                isolated: true,
                ..case(8, 0)
            },
            Case {
                variant: "1 x `RespStatus == 503` open",
                queries: query("RespStatus == 503"),
                ..case(8, 400_000)
            },
            Case {
                variant: "1 x match-all open, client reading",
                queries: query(""),
                ..case(8, 400_000)
            },
        ];
        for c in cases {
            let cfg = Config {
                threads: c.threads,
                rate: c.rate,
                history: c.history,
                isolated: c.isolated,
                queries: c.queries,
                latency: true,
                ..self.base()
            };
            let runs = self.measure(&cfg)?;
            let mut hist = run::Histogram::new();
            for outcome in &runs.0 {
                if let Some(h) = &outcome.latency {
                    hist.merge(h);
                }
            }
            println!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                c.threads,
                target(c.rate),
                c.variant,
                si(runs.txn_rate()),
                nanos(hist.quantile(0.50)),
                nanos(hist.quantile(0.90)),
                nanos(hist.quantile(0.99)),
                nanos(hist.quantile(0.999)),
                nanos(hist.quantile(0.9999)),
                nanos(hist.max()),
            );
        }
        Ok(())
    }
}

/// A target rate as a table cell.
fn target(rate: u64) -> String {
    if rate == 0 {
        "unpaced".to_string()
    } else {
        si(rate as f64)
    }
}

pub fn run(opts: &Options) -> Result<()> {
    let suite = Suite {
        opts,
        failed_emits: Cell::new(0),
    };
    let sections: [(&str, &dyn Fn() -> Result<()>); 5] = [
        ("scaling", &|| suite.scaling()),
        ("shapes", &|| suite.shapes()),
        ("queries", &|| suite.queries()),
        ("delivery", &|| suite.delivery()),
        ("latency", &|| suite.latency()),
    ];
    for (name, section) in sections {
        if suite.wanted(name) {
            section()?;
            eprintln!();
        }
    }
    // A failed emit is a transaction the host lost, which no table
    // above shows.
    println!(
        "\nEmits that failed for want of a free node, over every run: {}",
        suite.failed_emits.get()
    );
    Ok(())
}
