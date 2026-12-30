// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use anyhow::{Context, Result};
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    if let Err(e) = try_main() {
        eprintln!("Error: {:#}", e);
        std::process::exit(1);
    }
}

fn try_main() -> Result<()> {
    let task = env::args().nth(1);
    match task.as_deref() {
        Some("test-c") => test_c_integration(),
        _ => print_help(),
    }
}

fn print_help() -> Result<()> {
    println!("Available tasks:");
    println!("  test-c    Run C integration tests");
    Ok(())
}

fn test_c_integration() -> Result<()> {
    let project_root = project_root();

    println!("Building rusty-vessel-api library...");
    build_library(&project_root)?;

    println!("Building rusty-vessel-codegen...");
    build_codegen(&project_root)?;

    println!("Running rusty-vessel-codegen on test schemas...");
    let codegen = run_codegen(&project_root)?;

    println!("Compiling C integration tests...");
    let test_executables = compile_c_tests(&project_root, &codegen)?;

    println!("Running C integration tests...");
    run_c_tests(&test_executables)?;

    println!("\nAll C integration tests passed!");
    Ok(())
}

fn build_library(project_root: &Path) -> Result<()> {
    let status = Command::new("cargo")
        .current_dir(project_root)
        .args(["build", "-p", "rusty-vessel-api"])
        .status()
        .context("Failed to execute cargo build")?;

    if !status.success() {
        anyhow::bail!("cargo build failed");
    }
    Ok(())
}

fn build_codegen(project_root: &Path) -> Result<()> {
    let status = Command::new("cargo")
        .current_dir(project_root)
        .args(["build", "-p", "rusty-vessel-codegen"])
        .status()
        .context("Failed to execute cargo build for codegen")?;

    if !status.success() {
        anyhow::bail!("cargo build for codegen failed");
    }
    Ok(())
}

/// Outputs of the codegen step: extra include directory tests can
/// pick up generated headers from, the generated `.c` files to link
/// into every test binary, and the `--legacy` sources linked only
/// into test_codegen_legacy (their RUSTY_VESSEL_LEGACY_* macros resolve to
/// capture buffers that only that test defines).
struct CodegenOut {
    include_dir: PathBuf,
    sources: Vec<PathBuf>,
    legacy_sources: Vec<PathBuf>,
    /// `--log-include` override-mode sources, linked only into
    /// test_codegen_adapter: their emit functions take the consumer's
    /// `struct my_log *` and resolve it via the RUSTY_VESSEL_LOG_HANDLE
    /// macro that test's fixture header (cgadapter_log.h) defines.
    adapter_sources: Vec<PathBuf>,
}

fn run_codegen(project_root: &Path) -> Result<CodegenOut> {
    let target_dir = target_dir(project_root);
    let out_dir = target_dir.join("c_tests/codegen");
    std::fs::create_dir_all(&out_dir).context("creating codegen output directory")?;

    let codegen_bin = target_dir.join("debug/rusty-vessel-codegen");
    let toml_path = project_root.join("tests/c_integration/cgtest.toml");

    let status = Command::new(&codegen_bin)
        .arg("-m")
        .arg("cgtest")
        .arg("-o")
        .arg(&out_dir)
        .arg(&toml_path)
        .status()
        .context("Failed to execute rusty-vessel-codegen")?;
    if !status.success() {
        anyhow::bail!("rusty-vessel-codegen failed");
    }

    let legacy_toml = project_root.join("tests/c_integration/cglegacy.toml");
    let status = Command::new(&codegen_bin)
        .arg("-m")
        .arg("cglegacy")
        .arg("--legacy")
        .arg("--legacy-tag-prefix")
        .arg("SLT_")
        .arg("-o")
        .arg(&out_dir)
        .arg(&legacy_toml)
        .status()
        .context("Failed to execute rusty-vessel-codegen --legacy")?;
    if !status.success() {
        anyhow::bail!("rusty-vessel-codegen --legacy failed");
    }

    // Override-mode module: the same schema generated with
    // `--log-include`, so the emit functions take the consumer arg type
    // from cgadapter_log.h. test_codegen_adapter adds tests/c_integration
    // to its include path so the generated header can pull that in.
    let status = Command::new(&codegen_bin)
        .arg("-m")
        .arg("cgadapter")
        .arg("--log-include")
        .arg("cgadapter_log.h")
        .arg("-o")
        .arg(&out_dir)
        .arg(&toml_path)
        .status()
        .context("Failed to execute rusty-vessel-codegen --log-include")?;
    if !status.success() {
        anyhow::bail!("rusty-vessel-codegen --log-include failed");
    }

    Ok(CodegenOut {
        sources: vec![out_dir.join("rusty-vessel-cgtest.c")],
        legacy_sources: vec![out_dir.join("rusty-vessel-cglegacy.c")],
        adapter_sources: vec![out_dir.join("rusty-vessel-cgadapter.c")],
        include_dir: out_dir,
    })
}

fn compile_c_tests(project_root: &Path, codegen: &CodegenOut) -> Result<Vec<PathBuf>> {
    let target_dir = target_dir(project_root);
    let test_dir = project_root.join("tests/c_integration");
    let lib_dir = target_dir.join("debug");
    let include_dir = project_root.join("api/target/include");
    let out_dir = target_dir.join("c_tests");

    std::fs::create_dir_all(&out_dir).context("Failed to create output directory")?;

    // Find all .c files in the test directory
    let c_files: Vec<_> = std::fs::read_dir(&test_dir)
        .context("Failed to read test directory")?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().and_then(|s| s.to_str()) == Some("c"))
        .collect();

    let mut executables = Vec::new();

    for entry in c_files {
        let source_path = entry.path();
        let test_name = source_path.file_stem().unwrap().to_str().unwrap();
        let exe_path = out_dir.join(test_name);

        println!("  Compiling {}...", test_name);

        // Compile and link the test executable using cc directly,
        // pulling in the codegen-generated .c files and exposing the
        // codegen-generated header directory on the include path.
        let mut cmd = Command::new("cc");
        cmd.arg(&source_path);
        for src in &codegen.sources {
            cmd.arg(src);
        }
        // The legacy module is linked only here: its emit macros
        // reference capture buffers this test defines, and the test
        // shim header lives in the test directory. -Werror=format
        // makes the compiler reject any generated printf combination
        // whose format string disagrees with its arguments.
        if test_name == "test_codegen_legacy" {
            for src in &codegen.legacy_sources {
                cmd.arg(src);
            }
            cmd.arg("-I").arg(&test_dir);
        }
        // The override-mode module links only here, and its generated
        // header `#include`s the fixture (cgadapter_log.h) from the test
        // directory, so that dir must be on the include path too.
        if test_name == "test_codegen_adapter" {
            for src in &codegen.adapter_sources {
                cmd.arg(src);
            }
            cmd.arg("-I").arg(&test_dir);
        }
        cmd.arg("-Wall")
            .arg("-Werror=format")
            .arg("-I")
            .arg(&include_dir)
            .arg("-I")
            .arg(&codegen.include_dir)
            .arg("-L")
            .arg(&lib_dir)
            .arg("-lrusty_vessel_api")
            .arg("-Wl,-rpath")
            .arg(&lib_dir)
            .arg("-o")
            .arg(&exe_path);

        let status = cmd
            .status()
            .context(format!("Failed to compile {}", test_name))?;

        if !status.success() {
            anyhow::bail!("Failed to compile {}", test_name);
        }

        executables.push(exe_path);
    }

    Ok(executables)
}

fn run_c_tests(executables: &[PathBuf]) -> Result<()> {
    for exe in executables {
        let test_name = exe.file_name().unwrap().to_str().unwrap();
        println!("  Running {}...", test_name);

        let status = Command::new(exe)
            .status()
            .context(format!("Failed to execute {}", test_name))?;

        if !status.success() {
            anyhow::bail!("{} failed: {}", test_name, status);
        }
    }
    Ok(())
}

fn project_root() -> PathBuf {
    Path::new(&env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(1)
        .unwrap()
        .to_path_buf()
}

/// Where cargo puts build output: CARGO_TARGET_DIR if set, resolved like
/// cargo does (relative to the working directory), else target/.
fn target_dir(project_root: &Path) -> PathBuf {
    match env::var_os("CARGO_TARGET_DIR") {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            if dir.is_absolute() {
                dir
            } else {
                env::current_dir().expect("current directory").join(dir)
            }
        }
        None => project_root.join("target"),
    }
}
