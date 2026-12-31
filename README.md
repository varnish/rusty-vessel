# Rusty Vessel

A shared-memory transaction log for servers, written in Rust.

## Overview

Rusty Vessel (`rusty-vessel`) is a structured logging subsystem that a host process embeds. The host emits strongly-typed records, grouped into transactions, into a shared-memory store with near-zero overhead. A log server gives clients a query language for filtering those transactions, and a protocol for live-streaming them and replaying past ones.

Record types are not built in: each host declares its own. A Rust host does so natively with the `rusty_vessel_record!` macro; a C host goes through the C API, see [Using it from C](#using-it-from-c).

The design descends from the Varnish Shared Log (VSL), and `varnishd` is one of its users.

This project targets Linux. FreeBSD and macOS are supported for development only at this stage.

## Workspace layout

- `rusty-vessel` — core library: shared-memory node/chain/tree store, record registry, query parser/matcher, wire protocol, server (connections, history/replay, query dispatch), client (connection, sessions, channels, import/export), rendering. The crate Rust users depend on.
- `api` — C FFI surface (cdylib, package `rusty-vessel-api`); generates C headers via `cbindgen`.
- `codegen` — `rusty-vessel-codegen` binary; turns TOML record schemas into typed C emit wrappers.
- `xtask` — dev task runner (`cargo run -p xtask -- test-c` runs the C integration test suite).
- `demos/demo-server`, `demos/demo-client` — example producer/consumer pair.
- `demos/bench` — benchmark harness (package `vessel-bench`), see [Benchmarking](#benchmarking).

## Using it from C

A C host links the `rusty-vessel-api` library and declares its record types in TOML schemas. `rusty-vessel-codegen` turns each schema into a header of typed emit wrappers, one per record, so logging a record is a type-checked function call. The wrappers only copy fields to offsets the codegen worked out; the wire format stays entirely on the Rust side. See [FFI-design.md](/FFI-design.md) for the design.

None of this applies to a Rust host, which uses the `rusty-vessel` crate directly.

## Building and testing

The top-level `Makefile` drives development, testing, and installation. The Rust toolchain is pinned in `rust-toolchain.toml`; rustup picks it up automatically.

- `make build` — build the codegen and C-API crates, and write `rusty-vessel-uninstalled.pc` next to them in `target/<profile>`. With that directory in `PKG_CONFIG_PATH`, pkg-config gives a C project the build tree in place of an installed Rusty Vessel.
- `make test-rs` — run Rust unit tests (`cargo test --workspace`).
- `make test-c` — run the C FFI integration test suite (requires a system C compiler, `cc`).
- `make test` — run both.
- `make fmt` — check formatting; does **not** rewrite files. Use `cargo fmt --all` to reformat.
- `make clippy` — lint with clippy, warnings denied.
- `make license-check` — check that every crate packages both license texts, unless it sets `publish = false`, and that every Rust source file starts with the license header.
- `make ci` — what CI runs on every push: fmt-check, clippy, the license check, and both test suites.

See the `Makefile` for the full target list, including install targets (`install`, `install-lib`, `install-dev`, ...).

## Quickstart

```
# terminal 1
cargo run -p demo-server -- -s /tmp/rusty-vessel-demo.sock

# terminal 2
cargo run -p demo-client -- -q '<query>' -n /tmp/rusty-vessel-demo.sock
```

The demo-server starts a Server on a Unix socket and synthesizes HTTP-flavored transactions. The demo-client connects, opens a query, and prints matching transactions.

## Benchmarking

`vessel-bench` runs a server in-process, emits synthetic HTTP-flavored transactions into it from one or more threads, and reports what that costs the emitting host. It measures at steady state, with the store full, as it is on a busy server. Build it with `--release`.

```
cargo build --release -p vessel-bench

# one configuration
target/release/vessel-bench run -t 8 -r 400000 --latency
target/release/vessel-bench run -t 4 -q 'RespStatus == 503'
target/release/vessel-bench run --help

# the whole suite as Markdown tables, about 11 minutes
target/release/vessel-bench suite -d 2 -n 3
```

`run` measures one configuration: the number of emitter threads, the transaction shape (`small`, `http`, `tree`), an optional target rate, queries for a client to open, and what the client does with its matches. `suite` runs a fixed set of configurations; `suite --only <name>` runs one section: `scaling`, `shapes`, `queries`, `delivery` or `latency`. The server's socket is created in `$TMPDIR`.

Unpaced multi-thread throughput on one shared server varies with memory layout, and so between invocations with different argument lists. When comparing two builds, run each configuration several times, and look at the single-thread and paced (`-r`) numbers first.

## Design documents

- [FFI-design.md](/FFI-design.md) — FFI/codegen design
- [replay-design.md](/replay-design.md) — past-transaction replay/history design
- [nodes.txt](/nodes.txt) — shared-memory node store notes

## License

Copyright (c) 2026 Varnish Software AS.

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
