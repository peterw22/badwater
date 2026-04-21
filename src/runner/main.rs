// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Tingou Wu
//
// src/runner/main.rs
//
// Badwater runner: the sandboxed wasm execution process.
//
// Architecture:
//   main()                - thin entry point, acquires fd 3, calls run()
//   run()                 - reads request, calls execute_wasm(), writes response
//   execute_wasm()        - pure function: RunnerRequest -> RunnerResponse
//   read_request/write_response - wire protocol framing
//
// This separation makes testing trivial:
//   - execute_wasm() can be called directly with a RunnerRequest
//   - run() can be tested with a socketpair
//   - main() is just glue
//
// Uses wincode for serialization (Apache-2.0, Anza-maintained, bincode-compatible).

use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Instant};

use anyhow::{anyhow, Context, Result};
use tracing::{error, info, warn};
use wasmtime::component::{bindgen, Component, HasSelf, Linker, ResourceTable};
use wasmtime::{Engine, Store};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiCtxBuilder, WasiView};
use wincode::{SchemaRead, SchemaWrite};

// ============================================================================
// WIT bindings
// ============================================================================

bindgen!({
    world: "function",
    path: "wit",
});

// Alias to avoid collision with wasmtime's Function type
use Function as GuestBindings;

// ============================================================================
// Wire format
// ============================================================================

#[derive(Debug, Clone, SchemaWrite, SchemaRead)]
pub struct RunnerRequest {
    pub tenant_id: String,
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub preloaded_kv: Vec<(String, Vec<u8>)>,
    pub timeout_ms: u64,
    pub fuel_limit: u64,
    /// Path to a local wasm file (health-check only). None when bytes arrive inline over fd.
    pub wasm_path: Option<String>,
}

#[derive(Debug, SchemaWrite, SchemaRead)]
pub enum RunnerResponse {
    Ok {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        execution_time_ms: u64,
        fuel_consumed: u64,
    },
    Trap {
        message: String,
        execution_time_ms: u64,
    },
    Timeout {
        execution_time_ms: u64,
    },
    OutOfFuel {
        execution_time_ms: u64,
        fuel_consumed: u64,
    },
    Error {
        message: String,
    },
}

// ============================================================================
// Tenant state
// ============================================================================

pub struct TenantState {
    pub response_body: Option<String>,
    pub response_status: u16,
    pub response_headers: Vec<(String, String)>,
    pub kv_data: std::collections::HashMap<String, Vec<u8>>,
    pub wasi_ctx: WasiCtx,
    pub table: ResourceTable,
}

impl WasiView for TenantState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi_ctx,
            table: &mut self.table,
        }
    }
}

// ============================================================================
// Host function implementations
// ============================================================================
//
// Adjust trait path if your WIT package declaration differs.
// For `package badwater:function@0.1.0;` the path is `badwater::function::host::Host`.

impl badwater::function::host::Host for TenantState {
    fn http_respond(&mut self, body: Vec<u8>) {
        self.response_body = Some(String::from_utf8_lossy(&body).to_string());
    }
}

// Uncomment when you add a kv interface to your function.wit:
/*
impl badwater::function::kv::Host for TenantState {
    fn get(&mut self, key: String) -> Option<Vec<u8>> {
        self.kv_data.get(&key).cloned()
    }
}
*/

// ============================================================================
// Main & run loop
// ============================================================================

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
        )
        .with_writer(std::io::stderr)
        .with_thread_ids(false)          // drop thread IDs (not useful here)
        .compact()                       // slightly shorter output
        .init();

    info!("runner: starting (pid={})", std::process::id());

    let socket = acquire_socket_from_fd3()?;
    info!("runner: socket acquired");

    match run(socket) {
        Ok(()) => {
            info!("runner: request handled successfully");
            Ok(())
        }
        Err(e) => {
            error!("runner: error: {:?}", e);
            std::process::exit(1);
        }
    }
}

fn acquire_socket_from_fd3() -> Result<UnixStream> {
    const EXPECTED_FD: RawFd = 3;
    // SAFETY: we're claiming ownership of fd 3 which should have been passed
    // by the dispatcher. If it's invalid, peer_addr() below will fail.
    let socket = unsafe { UnixStream::from_raw_fd(EXPECTED_FD) };
    socket
        .peer_addr()
        .context("fd 3 is not a valid unix socket")?;
    Ok(socket)
}

/// Read a single request from the socket, execute the wasm, and write
/// the response back. This is the heart of the runner loop, extracted
/// so tests can provide any `UnixStream` (including one end of a socketpair).
pub fn run(mut socket: UnixStream) -> Result<()> {
    let (request, wasm_bytes) = read_request(&mut socket).context("reading request")?;
    info!(
        "runner: received request for tenant {} ({} bytes body, {} wasm bytes)",
        request.tenant_id,
        request.body.len(),
        wasm_bytes.as_ref().map_or(0, |b| b.len()),
    );

    let response = execute_wasm(request, wasm_bytes);
    write_response(&mut socket, &response).context("writing response")?;

    socket
        .shutdown(std::net::Shutdown::Both)
        .context("shutting down socket")?;

    Ok(())
}

// ============================================================================
// Wire protocol framing
// ============================================================================

pub fn read_request(socket: &mut UnixStream) -> Result<(RunnerRequest, Option<Vec<u8>>)> {
    let mut len_buf = [0u8; 4];
    socket.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;

    const MAX_REQUEST_SIZE: usize = 64 * 1024 * 1024;
    if len > MAX_REQUEST_SIZE {
        return Err(anyhow!(
            "request too large: {} bytes (max {})",
            len,
            MAX_REQUEST_SIZE
        ));
    }

    let mut buf = vec![0u8; len];
    socket.read_exact(&mut buf)?;

    let request: RunnerRequest = wincode::deserialize(&buf)
        .map_err(|e| anyhow!("wincode deserialize failed: {:?}", e))?;

    // If wasm_path is None the dispatcher streams inline wasm bytes: [u64 len][bytes].
    let wasm_bytes = if request.wasm_path.is_none() {
        let mut wlen_buf = [0u8; 8];
        socket.read_exact(&mut wlen_buf)?;
        let wasm_len = u64::from_be_bytes(wlen_buf) as usize;

        const MAX_WASM_SIZE: usize = 128 * 1024 * 1024;
        if wasm_len > MAX_WASM_SIZE {
            return Err(anyhow!(
                "wasm too large: {} bytes (max {})",
                wasm_len,
                MAX_WASM_SIZE
            ));
        }

        let mut wasm_buf = vec![0u8; wasm_len];
        socket.read_exact(&mut wasm_buf)?;
        Some(wasm_buf)
    } else {
        None
    };

    Ok((request, wasm_bytes))
}

pub fn write_response(socket: &mut UnixStream, response: &RunnerResponse) -> Result<()> {
    let payload = wincode::serialize(response)
        .map_err(|e| anyhow!("wincode serialize failed: {:?}", e))?;
    let len = payload.len() as u32;

    socket.write_all(&len.to_be_bytes())?;
    socket.write_all(&payload)?;
    socket.flush()?;

    Ok(())
}

/// Load a wasm component from disk, auto-detecting precompiled format.
///
/// If the file at `path` is a precompiled `.cwasm` produced by the same
/// wasmtime version as this runtime, uses `Component::deserialize_file`
/// which skips JIT compilation entirely. Otherwise, falls back to
/// `Component::from_file` which compiles the source wasm.
///
/// # Safety considerations
/// `deserialize_file` is unsafe because the file contents are trusted
/// native code. The caller must ensure:
///   - The file was produced by the same wasmtime version
///   - The file's Config flags match the runtime's Config
///   - The file hasn't been tampered with since production
/// For Badwater, `.cwasm` files are produced by our own build pipeline
/// and stored in paths we control, so these invariants hold.
fn load_component(engine: &Engine, path: &str) -> wasmtime::Result<Component> {
    let is_precompiled = Engine::detect_precompiled_file(path)
        .ok()
        .flatten()
        .is_some();

    if is_precompiled {
        info!("runner: loading precompiled component from {}", path);
        // SAFETY: .cwasm files come from our own build pipeline and are trusted.
        unsafe { Component::deserialize_file(engine, path) }
    } else {
        warn!("runner: JIT-compiling component from {}", path);
        Component::from_file(engine, path)
    }
}

fn load_component_from_bytes(engine: &Engine, bytes: &[u8]) -> wasmtime::Result<Component> {
    let is_precompiled = Engine::detect_precompiled(bytes).is_some();

    if is_precompiled {
        info!("runner: deserializing precompiled component ({} bytes)", bytes.len());
        // SAFETY: bytes originate from GCS artifacts produced by our own build
        // pipeline, fetched over an authenticated connection by the dispatcher.
        unsafe { Component::deserialize(engine, bytes) }
    } else {
        info!("runner: JIT-compiling component from {} bytes", bytes.len());
        Component::from_binary(engine, bytes)
    }
}

// ============================================================================
// Wasm execution (pure function — easy to unit test)
// ============================================================================

pub fn execute_wasm(request: RunnerRequest, wasm_bytes: Option<Vec<u8>>) -> RunnerResponse {
    let start = Instant::now();

    let mut config = wasmtime::Config::new();
    config.wasm_component_model(true);
    config.consume_fuel(true);

    let engine = match Engine::new(&config) {
        Ok(e) => e,
        Err(e) => {
            return RunnerResponse::Error {
                message: format!("engine init failed: {:?}", e),
            }
        }
    };

    let component = match wasm_bytes {
        Some(ref bytes) => {
            match load_component_from_bytes(&engine, bytes) {
                Ok(c) => c,
                Err(e) => {
                    return RunnerResponse::Error {
                        message: format!("loading component failed: {:?}", e),
                    }
                }
            }
        }
        None => {
            let path = match request.wasm_path.as_deref() {
                Some(p) => p,
                None => {
                    return RunnerResponse::Error {
                        message: "no wasm_path and no inline wasm bytes".to_string(),
                    }
                }
            };
            match load_component(&engine, path) {
                Ok(c) => c,
                Err(e) => {
                    return RunnerResponse::Error {
                        message: format!("loading component failed: {:?}", e),
                    }
                }
            }
        }
    };

    let mut linker = Linker::<TenantState>::new(&engine);

    if let Err(e) = wasmtime_wasi::p2::add_to_linker_sync(&mut linker) {
        return RunnerResponse::Error {
            message: format!("adding WASI to linker failed: {:?}", e),
        };
    }

    if let Err(e) = GuestBindings::add_to_linker::<_, HasSelf<TenantState>>(&mut linker, |t| t) {
        return RunnerResponse::Error {
            message: format!("adding host functions to linker failed: {:?}", e),
        };
    }

    let wasi_ctx = WasiCtxBuilder::new()
        .inherit_stderr()
        .inherit_network()              // grant socket access (IPv4/IPv6 TCP/UDP)
        .allow_ip_name_lookup(true)     // grant DNS lookup capability
        .build();

    let kv_data: std::collections::HashMap<String, Vec<u8>> =
        request.preloaded_kv.iter().cloned().collect();

    let state = TenantState {
        response_body: None,
        response_status: 200,
        response_headers: vec![("content-type".to_string(), "text/plain".to_string())],
        kv_data,
        wasi_ctx,
        table: ResourceTable::new(),
    };

    let mut store = Store::new(&engine, state);

    if let Err(e) = store.set_fuel(request.fuel_limit) {
        return RunnerResponse::Error {
            message: format!("setting fuel failed: {:?}", e),
        };
    }

    store.set_epoch_deadline(1);

    let bindings = match GuestBindings::instantiate(&mut store, &component, &linker) {
        Ok(b) => b,
        Err(e) => {
            return RunnerResponse::Error {
                message: format!("instantiating component failed: {:?}", e),
            };
        }
    };

    let call_result = bindings.call_handle(&mut store);
    let elapsed = start.elapsed();
    let remaining_fuel = store.get_fuel().unwrap_or(0);
    let fuel_consumed = request
        .fuel_limit
        .saturating_sub(store.get_fuel().unwrap_or(0));

    info!(
        "runner: wasm completed - elapsed={}ms, fuel_consumed={}, fuel_remaining={}, fuel_limit={}, utilization={:.1}%",
        elapsed.as_millis(),
        fuel_consumed,
        remaining_fuel,
        request.fuel_limit,
        (fuel_consumed as f64 / request.fuel_limit as f64) * 100.0
    );

    match call_result {
        Ok(()) => {
            let state = store.into_data();
            let body = state
                .response_body
                .unwrap_or_else(|| "(no body)".to_string());

            RunnerResponse::Ok {
                status: state.response_status,
                headers: state.response_headers,
                body: body.into_bytes(),
                execution_time_ms: elapsed.as_millis() as u64,
                fuel_consumed,
            }
        }
        Err(err) => {
            if let Some(trap) = err.downcast_ref::<wasmtime::Trap>() {
                match trap {
                    wasmtime::Trap::OutOfFuel => {
                        return RunnerResponse::OutOfFuel {
                            execution_time_ms: elapsed.as_millis() as u64,
                            fuel_consumed,
                        };
                    }
                    other => {
                        return RunnerResponse::Trap {
                            message: format!("{:?}", other),
                            execution_time_ms: elapsed.as_millis() as u64,
                        };
                    }
                }
            }
            // fallback
            RunnerResponse::Trap {
                message: format!("{:?}", err),
                execution_time_ms: elapsed.as_millis() as u64,
            }
        }
    }
}

// ============================================================================
// Tests
// ============================================================================
//
// Run these with:
//   cargo test --bin badwater-runner
//   cargo test --bin badwater-runner -- --nocapture   (see eprintln! output)
//   cargo test --bin badwater-runner test_name         (run a specific test)

#[cfg(test)]
mod tests;