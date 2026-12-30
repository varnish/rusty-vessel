// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::env;
use std::path::PathBuf;

fn main() {
    let crate_dir: PathBuf = env::var("CARGO_MANIFEST_DIR").unwrap().into();
    let include_dir = crate_dir.join("target/include/rusty-vessel");
    std::fs::create_dir_all(&include_dir).expect("create target/include/rusty-vessel");

    cbindgen::generate(&crate_dir).map_or_else(
        |error| match error {
            cbindgen::Error::ParseSyntaxError { .. } => (), // Ignored
            e => panic!("{:?}", e),
        },
        |bindings| {
            bindings.write_to_file(include_dir.join("rusty-vessel.h"));
        },
    );

    let net_src = crate_dir.join("include/rusty-vessel-net.h");
    let net_dst = include_dir.join("rusty-vessel-net.h");
    std::fs::copy(&net_src, &net_dst)
        .expect("copy rusty-vessel-net.h to target/include/rusty-vessel");

    // Emitting any rerun-if-changed line disables cargo's default
    // "rerun on any package file change" heuristic, so every cbindgen
    // input must be listed explicitly - the parsed `src` tree and the
    // config that shapes the output included, not just the mirrored
    // companion header.
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=cbindgen.toml");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed={}", net_src.display());
}
