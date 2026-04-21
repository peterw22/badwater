// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Tingou Wu
//
// src/dispatcher/main.rs
//
// Badwater dispatcher: the axum HTTP server that accepts invoke requests,
// spawns a sandboxed runner per request via bwrap, and returns the result.
//
// Architecture:
//   HTTP request → dispatcher handler
//     → socketpair() → (parent_fd, child_fd)
//     → fork + exec /usr/bin/bwrap
//        → pre_exec: dup2(child_fd, 3), close extra fds
//        → bwrap sets up namespaces, execs /badwater-runner
//        → runner reads RunnerRequest from fd 3, executes wasm, writes RunnerResponse
//     → parent reads response from parent_fd
//     → HTTP response back to client
//
// Hard timeout via child.kill() if runner takes too long.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(all(feature = "storage-gcs", feature = "storage-s3"))]
compile_error!("enable exactly one storage backend: --features storage-gcs OR --features storage-s3");
#[cfg(not(any(feature = "storage-gcs", feature = "storage-s3")))]
compile_error!("enable exactly one storage backend: --features storage-gcs OR --features storage-s3");

#[cfg(feature = "storage-gcs")]
mod gcs_plugin;
#[cfg(feature = "storage-s3")]
mod s3_plugin;

use anyhow::{anyhow, Context, Result};
use axum::{
    body::Bytes,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Router,
};
use tracing::{error, info, warn};
use wincode::{SchemaRead, SchemaWrite};

// ============================================================================
// Wire format
// ============================================================================
//
// Duplicated from runner/main.rs by design — both binaries are intentionally
// self-contained so they can be read and understood independently.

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
// Dispatcher config & state
// ============================================================================

#[derive(Clone, Debug)]
pub struct DispatcherConfig {
    /// Path to the bwrap binary.
    pub bwrap_path: PathBuf,
    /// Path to the runner binary (will be bind-mounted into the sandbox).
    pub runner_path: PathBuf,
    /// Path to the health-check wasm (will be bind-mounted as /healthcheck_wasip2.wasm).
    pub health_wasm_path: PathBuf,
    /// Default request timeout (wall-clock, enforced by dispatcher kill).
    pub default_timeout_ms: u64,
    /// Default fuel limit per request.
    pub default_fuel_limit: u64,
    /// Padding around tenant timeout before hard-kill (ms).
    pub hard_timeout_margin_ms: u64,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            bwrap_path: PathBuf::from("/bwrap"),
            runner_path: PathBuf::from("/badwater-runner"),
            health_wasm_path: PathBuf::from("/healthcheck_wasip2.wasm"),
            default_timeout_ms: 10_000,
            default_fuel_limit: 5_000_000_000,
            hard_timeout_margin_ms: 2_000,
        }
    }
}

/// Storage backend selected at compile time via Cargo features.
/// Build with `--features storage-s3 --no-default-features` for S3,
/// or `--features storage-gcs --no-default-features` for GCS.
#[derive(Clone)]
enum StorageBackend {
    #[cfg(feature = "storage-gcs")]
    Gcs(gcs_plugin::GcsPlugin),
    #[cfg(feature = "storage-s3")]
    S3(s3_plugin::S3Plugin),
}

impl StorageBackend {
    async fn read_object(&self, key: &str) -> anyhow::Result<bytes::Bytes> {
        match self {
            #[cfg(feature = "storage-gcs")]
            Self::Gcs(p) => p.read_object(key).await,
            #[cfg(feature = "storage-s3")]
            Self::S3(p) => p.read_object(key).await,
        }
    }
}

#[derive(Clone)]
struct AppState {
    config: Arc<DispatcherConfig>,
    storage: StorageBackend,
}

// ============================================================================
// HTTP entry point
// ============================================================================

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = DispatcherConfig::default();
    info!("dispatcher starting with config: {:?}", config);

    // Sanity checks — fail fast if required binaries/files are missing.
    for (label, path) in [
        ("bwrap", &config.bwrap_path),
        ("runner", &config.runner_path),
        ("health-check wasm", &config.health_wasm_path),
    ] {
        if !path.exists() {
            return Err(anyhow!(
                "required {} not found at {}",
                label,
                path.display()
            ));
        }
    }

    #[cfg(feature = "storage-s3")]
    let storage = {
        let base_url = std::env::var("S3_BASE_URL")
            .unwrap_or_else(|_| "https://s3.amazonaws.com".to_string());
        info!("storage backend: S3 ({})", base_url);
        StorageBackend::S3(s3_plugin::S3Plugin::new(s3_plugin::S3PluginConfig {
            bucket: std::env::var("S3_BUCKET").unwrap_or_else(|_| "badwater".to_string()),
            region: std::env::var("S3_REGION")
                .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
                .unwrap_or_else(|_| "us-east-1".to_string()),
            access_key_id: std::env::var("AWS_ACCESS_KEY_ID").unwrap_or_default(),
            secret_access_key: std::env::var("AWS_SECRET_ACCESS_KEY").unwrap_or_default(),
            base_url,
            method: std::env::var("S3_METHOD").unwrap_or_else(|_| "GET".to_string()),
        }))
    };
    #[cfg(feature = "storage-gcs")]
    let storage = {
        info!("storage backend: GCS");
        StorageBackend::Gcs(gcs_plugin::GcsPlugin::new(gcs_plugin::GcsPluginConfig {
            bucket: std::env::var("GCS_BUCKET").unwrap_or_else(|_| "badwater".to_string()),
        }))
    };

    let state = AppState {
        config: Arc::new(config),
        storage,
    };

    let app = Router::new()
        .route("/invoke/{tenant_id}", get(invoke_handler).post(invoke_handler))
        .with_state(state);

    let addr = "0.0.0.0:8080";
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("dispatcher listening on {}", addr);
    axum::serve(listener, app).await?;

    Ok(())
}

async fn invoke_handler(
    State(state): State<AppState>,
    AxumPath(tenant_id): AxumPath<String>,
    body: Bytes,
) -> impl IntoResponse {
    // Fetch tenant wasm from GCS before handing off to the synchronous runner.
    // Health-check uses a bind-mounted local path; all other tenants stream
    // bytes over the fd so the sandbox never needs a wasm file on disk.
    let wasm_bytes: Option<Vec<u8>> = if tenant_id == "health-check" {
        None
    } else {
        match state.storage.read_object(&tenant_id).await {
            Ok(b) => Some(b.to_vec()),
            Err(e) => {
                error!("gcs fetch failed for '{}': {}", tenant_id, e);
                return (
                    StatusCode::NOT_FOUND,
                    format!("wasm not found: {e}"),
                )
                    .into_response();
            }
        }
    };

    let request = RunnerRequest {
        tenant_id: tenant_id.clone(),
        method: "POST".to_string(),
        path: "/invoke".to_string(),
        headers: vec![],
        body: body.to_vec(),
        preloaded_kv: vec![],
        timeout_ms: state.config.default_timeout_ms,
        fuel_limit: state.config.default_fuel_limit,
        wasm_path: if tenant_id == "health-check" {
            Some("/healthcheck_wasip2.wasm".to_string())
        } else {
            None
        },
    };

    // Tokio's spawn_blocking so we don't block the async runtime on the
    // synchronous bwrap / socketpair dance.
    let config = Arc::clone(&state.config);
    let result = tokio::task::spawn_blocking(move || spawn_runner(&config, request, wasm_bytes)).await;

    match result {
        Ok(Ok(response)) => runner_response_to_http(response),
        Ok(Err(e)) => {
            error!("dispatcher error: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("dispatcher error: {}", e),
            )
                .into_response()
        }
        Err(e) => {
            error!("tokio join error: {:?}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error".to_string(),
            )
                .into_response()
        }
    }
}

fn runner_response_to_http(response: RunnerResponse) -> axum::response::Response {
    match response {
        RunnerResponse::Ok {
            status,
            headers,
            body,
            execution_time_ms,
            fuel_consumed,
        } => {
            info!(
                "tenant ok: status={}, elapsed={}ms, fuel={}",
                status, execution_time_ms, fuel_consumed
            );
            let mut resp = (StatusCode::from_u16(status).unwrap_or(StatusCode::OK), body)
                .into_response();
            for (k, v) in headers {
                if let (Ok(hk), Ok(hv)) = (
                    axum::http::HeaderName::try_from(k),
                    axum::http::HeaderValue::try_from(v),
                ) {
                    resp.headers_mut().insert(hk, hv);
                }
            }
            resp
        }
        RunnerResponse::Timeout { execution_time_ms } => {
            warn!("tenant timeout after {}ms", execution_time_ms);
            (
                StatusCode::GATEWAY_TIMEOUT,
                format!("timeout after {}ms", execution_time_ms),
            )
                .into_response()
        }
        RunnerResponse::OutOfFuel {
            execution_time_ms,
            fuel_consumed,
        } => {
            warn!(
                "tenant out of fuel: elapsed={}ms, fuel={}",
                execution_time_ms, fuel_consumed
            );
            (
                StatusCode::INSUFFICIENT_STORAGE, // 507 — repurposed for "out of fuel"
                format!("out of fuel after {} units", fuel_consumed),
            )
                .into_response()
        }
        RunnerResponse::Trap {
            message,
            execution_time_ms,
        } => {
            warn!("tenant trap: {} (elapsed={}ms)", message, execution_time_ms);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("tenant trap: {}", message),
            )
                .into_response()
        }
        RunnerResponse::Error { message } => {
            error!("runner error: {}", message);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("runner error: {}", message),
            )
                .into_response()
        }
    }
}

// ============================================================================
// Core: spawn runner in bwrap, send request, read response
// ============================================================================

/// Spawn the runner inside a bwrap sandbox, send the request, return the response.
///
/// This is synchronous and blocking — call from spawn_blocking in async contexts.
pub fn spawn_runner(config: &DispatcherConfig, request: RunnerRequest, wasm_bytes: Option<Vec<u8>>) -> Result<RunnerResponse> {
    let start = Instant::now();

    // Create socketpair: (dispatcher_side, runner_side)
    let (dispatcher_socket, runner_socket) = UnixStream::pair().context("creating socketpair")?;

    // Extract raw fd from the runner side — we'll dup2 this to fd 3 in the child.
    // Use IntoRawFd to transfer ownership; the OS fd is what we pass to the child.
    let runner_fd = runner_socket.into_raw_fd();

    // Build the bwrap command with all the sandbox flags + our runner path.
    // Tenant wasm is streamed over the fd; only the health-check wasm is bind-mounted.
    let bwrap_args = build_bwrap_args(&config.runner_path, &config.health_wasm_path);

    // Spawn bwrap with pre_exec that dup2s the socket to fd 3.
    let mut child = spawn_bwrap_with_fd3(&config.bwrap_path, &bwrap_args, runner_fd)
        .context("spawning bwrap")?;

    // Hard timeout = tenant's timeout + dispatcher margin.
    let hard_deadline = Duration::from_millis(request.timeout_ms + config.hard_timeout_margin_ms);

    // Send the request (and optional inline wasm bytes) on the dispatcher side.
    let send_result = {
        let mut sock = dispatcher_socket;
        send_request(&mut sock, &request, wasm_bytes.as_deref())
            .and_then(|_| read_response_with_timeout(&mut sock, &mut child, hard_deadline))
    };

    match send_result {
        Ok(response) => {
            // Reap the child process cleanly.
            let _ = child.wait();
            info!(
                "dispatcher: runner completed in {}ms",
                start.elapsed().as_millis()
            );
            Ok(response)
        }
        Err(e) => {
            // Kill and reap on any error — don't leak runner processes.
            warn!("dispatcher: killing runner due to error: {:?}", e);
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}

fn build_bwrap_args(runner_path: &Path, health_wasm_path: &Path) -> Vec<String> {
    // Minimal sandbox config. Tenant wasm is no longer bind-mounted — it arrives
    // over the socketpair fd. Only the health-check wasm needs a bind.
    vec![
        "--unshare-user".into(),
        "--unshare-ipc".into(),
        "--unshare-pid".into(),
        "--unshare-uts".into(),
        "--unshare-cgroup".into(),
        "--die-with-parent".into(),
        "--new-session".into(),
        "--uid".into(),
        "65534".into(),
        "--gid".into(),
        "65534".into(),
        "--tmpfs".into(),
        "/".into(),
        "--ro-bind".into(),
        runner_path.display().to_string(),
        "/badwater-runner".into(),
        "--ro-bind".into(),
        health_wasm_path.display().to_string(),
        "/healthcheck_wasip2.wasm".into(),
        "--ro-bind".into(),
        "/etc/resolv.conf".into(),
        "/etc/resolv.conf".into(),
        "--dev".into(),
        "/dev".into(),
        "--chdir".into(),
        "/".into(),
        "--cap-drop".into(),
        "ALL".into(),
        "--".into(),
        "/badwater-runner".into(),
    ]
}

/// Spawn a command with a specific fd duped to fd 3 in the child.
///
/// Uses pre_exec to run dup2 + cleanup between fork and exec. The passed
/// `source_fd` is consumed — it's closed in the parent after spawn (since
/// it's been duped to the child's fd 3).
fn spawn_bwrap_with_fd3(bwrap_path: &Path, args: &[String], source_fd: RawFd) -> Result<Child> {
    let mut cmd = Command::new(bwrap_path);
    cmd.args(args);

    // Redirect child's stdin/stdout to /dev/null; let stderr inherit for debugging.
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::inherit());

    // Key unsafe block: between fork and exec, we need to dup the socket fd
    // to fd 3 and ensure the original fd number is closed (so there's no
    // collision). Everything here must be async-signal-safe — no allocations,
    // no Rust runtime calls, just libc.
    unsafe {
        cmd.pre_exec(move || {
            // Duplicate source_fd to fd 3. If source_fd == 3 already, dup2
            // is a no-op. Otherwise dup2 closes the existing fd 3 first
            // (there isn't one, unless bwrap inherits something) and copies.
            let rv = libc::dup2(source_fd, 3);
            if rv < 0 {
                return Err(std::io::Error::last_os_error());
            }

            // Clear FD_CLOEXEC on fd 3 so bwrap doesn't close it when it execs
            // the runner. (Rust's default socketpair sets CLOEXEC.)
            let flags = libc::fcntl(3, libc::F_GETFD);
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let rv = libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            if rv < 0 {
                return Err(std::io::Error::last_os_error());
            }

            // If source_fd wasn't 3, we can close it — the kernel's already
            // given us a duplicate at fd 3. Don't close if they were the same.
            if source_fd != 3 {
                libc::close(source_fd);
            }

            Ok(())
        });
    }

    let child = cmd.spawn().context("Command::spawn")?;

    // In the parent, close our copy of source_fd. The child has its own via dup2.
    // SAFETY: we're explicitly dropping our reference; the kernel handles the rest.
    unsafe {
        libc::close(source_fd);
    }

    Ok(child)
}

// ============================================================================
// Wire I/O
// ============================================================================

fn send_request(sock: &mut UnixStream, request: &RunnerRequest, wasm_bytes: Option<&[u8]>) -> Result<()> {
    let payload = wincode::serialize(request)
        .map_err(|e| anyhow!("serialize request: {:?}", e))?;
    let len = payload.len() as u32;

    sock.write_all(&len.to_be_bytes())
        .context("writing request length")?;
    sock.write_all(&payload).context("writing request payload")?;

    // If wasm_path is None the runner expects inline bytes: [u64 len][bytes].
    if let Some(bytes) = wasm_bytes {
        let wasm_len = bytes.len() as u64;
        sock.write_all(&wasm_len.to_be_bytes())
            .context("writing wasm length")?;
        sock.write_all(bytes).context("writing wasm bytes")?;
    }

    sock.flush().context("flushing socket")?;

    Ok(())
}

/// Read the response with a hard timeout. If the deadline passes before
/// we get the response, kill the child and return a Timeout response.
fn read_response_with_timeout(
    sock: &mut UnixStream,
    child: &mut Child,
    hard_deadline: Duration,
) -> Result<RunnerResponse> {
    sock.set_read_timeout(Some(hard_deadline))
        .context("setting read timeout")?;

    let start = Instant::now();

    let mut len_buf = [0u8; 4];
    match sock.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
            || e.kind() == std::io::ErrorKind::TimedOut =>
        {
            // Hard timeout: kill the child and report timeout.
            warn!("dispatcher: hard timeout reached, killing runner");
            let _ = child.kill();
            return Ok(RunnerResponse::Timeout {
                execution_time_ms: start.elapsed().as_millis() as u64,
            });
        }
        Err(e) => return Err(e).context("reading response length"),
    }

    let len = u32::from_be_bytes(len_buf) as usize;
    const MAX_RESPONSE_SIZE: usize = 64 * 1024 * 1024;
    if len > MAX_RESPONSE_SIZE {
        return Err(anyhow!(
            "response too large: {} bytes (max {})",
            len,
            MAX_RESPONSE_SIZE
        ));
    }

    let mut buf = vec![0u8; len];
    sock.read_exact(&mut buf).context("reading response body")?;

    let response: RunnerResponse =
        wincode::deserialize(&buf).map_err(|e| anyhow!("deserialize response: {:?}", e))?;

    Ok(response)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests;