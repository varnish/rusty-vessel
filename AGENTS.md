# AGENTS.md

This file is guidance for AI coding agents working in this repo.

## Repo layout

- `rusty-vessel` — core library: shared-memory node/chain/tree store, record registry, query engine, wire protocol, server, client, rendering. The only crate published to crates.io.
- `api` — C FFI surface (cdylib, package `rusty-vessel-api`), generates C headers via `cbindgen`.
- `codegen` — `rusty-vessel-codegen` binary, turns TOML record schemas into typed C emit wrappers.
- `xtask` — dev task runner (`cargo run -p xtask -- test-c`).
- `demos/demo-server`, `demos/demo-client` — example producer/consumer pair.
- `demos/bench` — benchmark harness (package `vessel-bench`): emit cost, thread scaling, query cost, client delivery, emit latency.

## Commands

Use these, and nothing else, for the dev loop:

- `make build` — build codegen + C-API crates.
- `make test-rs` — Rust unit tests.
- `make test-c` — C FFI integration tests (needs system `cc`).
- `make test` — both.
- `cargo fmt --all` — reformat code; run before committing (`make fmt` only checks).
- `make license-check` — every crate packages both license texts, unless it sets `publish = false`; every `.rs` file starts with the license header.
- `make ci` — fmt-check, clippy, license check, both test suites. **Run `make ci` before considering any change done.**

## Invariants — do not violate

- Linux is the production platform. FreeBSD and macOS build, run and are type-checked in CI so the code can be developed there, but nothing is shipped for them and they may break between releases. `rusty-vessel/src/lib.rs` has a `compile_error!` allowlist of the three; adding a platform means adding it there and verifying every `cfg` gate in `util.rs` and `server/mod.rs` against it, not adding a `cfg` for it at the point of failure.
- Per `FFI-design.md`: Rust owns the wire format exclusively; the C side of the FFI must stay "dumb" (plain field memcpy at codegen-known offsets) — do not push wire-format logic into C.
- Generated C headers (under `api/target/include/...`) and codegen output are build artifacts — never hand-edit generated files; change the source (schemas/codegen) instead.
- The toolchain is pinned in `rust-toolchain.toml`; fmt and clippy (warnings denied) are enforced via `make ci` — new code must pass both.
- Every `.rs` file starts with two lines: `// Copyright (c) <year> Varnish Software AS`, then `// SPDX-License-Identifier: MIT OR Apache-2.0`. A new file takes the current year. `make license-check` fails without them.

## Design docs

Read the relevant design doc before touching these areas:

- `FFI-design.md` — before touching FFI
- `replay-design.md` — before touching replay/history
- `reconnect-design.md` — before touching session reconnects
- `session-design.md` — before touching sessions, exports or imports
- `channel-subscription-design.md` — before touching channel subscriptions or the channel publications
- `nodes.txt` — before touching the node store
