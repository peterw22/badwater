// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Tingou Wu
//
// src/tools/build_cwasm.rs — ahead-of-time compile a .wasm component into a
// .cwasm using the same wasmtime Config as the runner, ensuring the artifact
// will deserialize successfully at request time.
//
// Usage:
//   cargo run --release --bin badwater-build-cwasm -- input.wasm output.cwasm
//
// The CLI `wasmtime compile` command uses default config, which won't
// match runners that enable fuel metering or epoch interruption. This
// binary exists specifically to produce runner-compatible .cwasm files.

use std::path::PathBuf;

use anyhow::{Context, Result};
use wasmtime::{Config, Engine};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    if args.len() != 3 {
        eprintln!("usage: {} <input.wasm> <output.cwasm>", args[0]);
        eprintln!();
        eprintln!("Compiles a wasm component to a precompiled .cwasm file");
        eprintln!("using the same Config as the Badwater runner. Produces");
        eprintln!("a file that can be loaded with Component::deserialize_file");
        eprintln!("at runtime, skipping JIT compilation.");
        std::process::exit(1);
    }

    let input_path = PathBuf::from(&args[1]);
    let output_path = PathBuf::from(&args[2]);

    if !input_path.exists() {
        anyhow::bail!("input file does not exist: {}", input_path.display());
    }

    println!("reading {}", input_path.display());
    let wasm_bytes = std::fs::read(&input_path)
        .with_context(|| format!("reading {}", input_path.display()))?;
    println!("read {} bytes", wasm_bytes.len());

    // CRITICAL: this config must match the runner's config exactly.
    // Any mismatch will cause Component::deserialize_file to fail at runtime.
    // If you change the runner's Config::new() in src/runner/main.rs, make
    // the same changes here.
    let mut config = Config::new();
    config.wasm_component_model(true);
    config.consume_fuel(true);

    // CRITICAL: target baseline x86_64 so precompiled cwasm runs on
    // any x86_64 host, not just this machine's CPU.
    // Without this, wasmtime targets the host CPU (currently 7800X3D)
    // which emits AVX-512 instructions unavailable on older cloud CPUs.
    config.target("x86_64-unknown-linux-musl")
        .map_err(|e| anyhow::anyhow!("setting target: {:?}", e))?;

    let engine = match Engine::new(&config) {
        Ok(e) => e,
        Err(e) => {
            panic!("engine init failed: {:?}", e);
        }
    };

    println!("compiling component (this may take a few seconds)...");
    let precompiled = match engine
        .precompile_component(&wasm_bytes) {
            Ok(e) => e,
            Err(e) => {
                panic!("precompiling component failed: {:?}", e);
            }
        };
    println!("compiled to {} bytes", precompiled.len());

    std::fs::write(&output_path, &precompiled)
        .with_context(|| format!("writing {}", output_path.display()))?;

    println!("wrote {}", output_path.display());
    println!();
    println!(
        "size: {} bytes -> {} bytes ({}x larger)",
        wasm_bytes.len(),
        precompiled.len(),
        precompiled.len() as f64 / wasm_bytes.len() as f64
    );
    println!();
    println!("This .cwasm is compiled for this host's architecture and the");
    println!("specific wasmtime version currently in use. It will need to be");
    println!("recompiled if you upgrade wasmtime or deploy to a different");
    println!("architecture (e.g., x86_64 vs ARM64).");

    Ok(())
}