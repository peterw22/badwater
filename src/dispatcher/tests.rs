// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Tingou Wu
//
// src/dispatcher/tests.rs

use super::*;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

// ----- Helpers -----

fn sample_request() -> RunnerRequest {
    RunnerRequest {
        tenant_id: "test-tenant".to_string(),
        method: "POST".to_string(),
        path: "/invoke".to_string(),
        headers: vec![],
        body: b"hello".to_vec(),
        preloaded_kv: vec![],
        timeout_ms: 15_000,
        fuel_limit: 5_000_000_000,
        wasm_path: None,
    }
}

/// Spawns the runner binary directly (no bwrap), duping the socket to fd 3.
/// Returns (child, dispatcher_socket). Caller is responsible for send/recv and wait.
fn spawn_runner_direct(runner_bin: &str) -> (std::process::Child, UnixStream) {
    let (dispatcher_side, runner_side) = UnixStream::pair().unwrap();
    let runner_fd = runner_side.into_raw_fd();

    let mut cmd = Command::new(runner_bin);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::inherit());

    unsafe {
        cmd.pre_exec(move || {
            let rv = libc::dup2(runner_fd, 3);
            if rv < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let flags = libc::fcntl(3, libc::F_GETFD);
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            if runner_fd != 3 {
                libc::close(runner_fd);
            }
            Ok(())
        });
    }

    let child = cmd.spawn().expect("spawning runner");

    unsafe {
        libc::close(runner_fd);
    }

    (child, dispatcher_side)
}

// ----- Test 1: path-based (runner loads wasm from disk, no bwrap) -----
//
// Sends request with wasm_path: Some(path). The runner loads the file
// directly — no inline bytes over the socket. Validates the fd-passing
// mechanism without bwrap or the GCS byte-streaming path.
//
// Set BADWATER_TEST_WASM to a wasm component file.
// Default runner: ./target/x86_64-unknown-linux-musl/release/badwater-runner

#[test]
fn run_over_raw_fd_path_based() {
    let Ok(wasm_path) = std::env::var("BADWATER_TEST_WASM") else {
        eprintln!("skipping: set BADWATER_TEST_WASM=/path/to/function.wasm to run");
        return;
    };
    let runner_bin = std::env::var("BADWATER_RUNNER_BIN")
        .unwrap_or_else(|_| "./target/x86_64-unknown-linux-musl/release/badwater-runner".to_string());

    if !Path::new(&runner_bin).exists() {
        panic!(
            "runner binary not found at {}. Build with:\n  \
             cargo build --release --bin badwater-runner",
            runner_bin
        );
    }

    let (mut child, mut sock) = spawn_runner_direct(&runner_bin);

    let mut request = sample_request();
    request.wasm_path = Some(wasm_path.clone());
    send_request(&mut sock, &request, None).unwrap();

    let response =
        read_response_with_timeout(&mut sock, &mut child, Duration::from_secs(30)).unwrap();

    let status = child.wait().expect("waiting for child");
    eprintln!("runner exit status: {:?}", status);

    match response {
        RunnerResponse::Ok { status, body, execution_time_ms, fuel_consumed, .. } => {
            eprintln!(
                "path-based ok: status={}, elapsed={}ms, fuel={}, body={}",
                status,
                execution_time_ms,
                fuel_consumed,
                String::from_utf8_lossy(&body)
            );
            assert!(!body.is_empty());
        }
        other => panic!("unexpected response: {:?}", other),
    }
}

// ----- Test 2: inline bytes (no bwrap, wasm sent over fd) -----
//
// This is the production path for tenant requests: wasm_path is None and the
// dispatcher reads the wasm from GCS and streams the raw bytes over the socket
// immediately after the serialised RunnerRequest frame.
//
// Here we read the file from disk instead of GCS to keep the test self-contained.
//
// Wire layout:
//   [u32 request_len][request bytes][u64 wasm_len][wasm bytes]
//
// Set BADWATER_TEST_WASM to a wasm component file.

#[test]
fn run_over_raw_fd_inline_bytes() {
    let Ok(wasm_path) = std::env::var("BADWATER_TEST_WASM") else {
        eprintln!("skipping: set BADWATER_TEST_WASM=/path/to/function.wasm to run");
        return;
    };
    let runner_bin = std::env::var("BADWATER_RUNNER_BIN")
        .unwrap_or_else(|_| "./target/x86_64-unknown-linux-musl/release/badwater-runner".to_string());

    if !Path::new(&runner_bin).exists() {
        panic!(
            "runner binary not found at {}. Build with:\n  \
             cargo build --release --bin badwater-runner",
            runner_bin
        );
    }

    let wasm_bytes = std::fs::read(&wasm_path)
        .unwrap_or_else(|e| panic!("reading {}: {}", wasm_path, e));

    eprintln!(
        "inline-bytes test: wasm file={} ({} bytes)",
        wasm_path,
        wasm_bytes.len()
    );

    let (mut child, mut sock) = spawn_runner_direct(&runner_bin);

    // wasm_path: None signals the runner to read inline bytes from the socket.
    let request = sample_request();
    send_request(&mut sock, &request, Some(&wasm_bytes)).unwrap();

    let response =
        read_response_with_timeout(&mut sock, &mut child, Duration::from_secs(30)).unwrap();

    let status = child.wait().expect("waiting for child");
    eprintln!("runner exit status: {:?}", status);

    match response {
        RunnerResponse::Ok { status, body, execution_time_ms, fuel_consumed, .. } => {
            eprintln!(
                "inline-bytes ok: status={}, elapsed={}ms, fuel={}, body={}",
                status,
                execution_time_ms,
                fuel_consumed,
                String::from_utf8_lossy(&body)
            );
            assert!(!body.is_empty(), "response body should not be empty");
        }
        RunnerResponse::Error { message } => panic!("runner error: {}", message),
        RunnerResponse::Trap { message, .. } => panic!("trap: {}", message),
        RunnerResponse::Timeout { .. } => panic!("unexpected timeout"),
        RunnerResponse::OutOfFuel { execution_time_ms, fuel_consumed } => {
            panic!("out of fuel: elapsed={}ms, fuel={}", execution_time_ms, fuel_consumed);
        }
    }
}

// ----- Test 3: run through bwrap sandbox (inline bytes) -----
//
// Full end-to-end: dispatcher → bwrap → runner → wasm bytes (over fd) → response.
// The tenant wasm is no longer bind-mounted into the sandbox; bytes stream over
// the socketpair instead.

#[test]
fn run_through_bwrap_sandbox() {
    let Ok(wasm_path) = std::env::var("BADWATER_TEST_WASM") else {
        eprintln!("skipping: set BADWATER_TEST_WASM=/path/to/function.wasm to run");
        return;
    };
    let runner_bin = std::env::var("BADWATER_RUNNER_BIN")
        .unwrap_or_else(|_| "./target/x86_64-unknown-linux-musl/release/badwater-runner".to_string());
    let bwrap_path = std::env::var("BADWATER_BWRAP")
        .unwrap_or_else(|_| "/usr/bin/bwrap".to_string());

    if !Path::new(&bwrap_path).exists() {
        eprintln!("skipping: {} not found", bwrap_path);
        return;
    }
    if !Path::new(&runner_bin).exists() {
        panic!(
            "runner binary not found at {}. Build with: \
             cargo build --release --bin badwater-runner",
            runner_bin
        );
    }

    let wasm_bytes = std::fs::read(&wasm_path)
        .unwrap_or_else(|e| panic!("reading {}: {}", wasm_path, e));

    let runner_abs = std::fs::canonicalize(&runner_bin).expect("canonicalize runner");
    let health_wasm = std::env::var("BADWATER_HEALTH_WASM")
        .unwrap_or_else(|_| "./healthcheck_wasip2.wasm".to_string());
    let health_wasm_abs = std::fs::canonicalize(&health_wasm).expect("canonicalize health wasm");

    let config = DispatcherConfig {
        bwrap_path: PathBuf::from(&bwrap_path),
        runner_path: runner_abs,
        health_wasm_path: health_wasm_abs,
        default_timeout_ms: 15_000,
        default_fuel_limit: 5_000_000_000,
        hard_timeout_margin_ms: 5_000,
    };

    // wasm_path: None — bytes arrive inline over fd, no bind-mount needed.
    let request = sample_request();
    let response = spawn_runner(&config, request, Some(wasm_bytes)).expect("spawn_runner");

    match response {
        RunnerResponse::Ok { status, body, execution_time_ms, fuel_consumed, .. } => {
            eprintln!(
                "bwrap ok: status={}, elapsed={}ms, fuel={}, body_len={}",
                status, execution_time_ms, fuel_consumed, body.len()
            );
            assert!(!body.is_empty(), "body should not be empty");
        }
        other => panic!("unexpected response from sandboxed runner: {:?}", other),
    }
}

// ----- Test 4: S3 fetch (requires storage-s3 feature + live credentials) -----
//
// Verifies that the S3 plugin can sign a request, reach the endpoint, and
// download a real object. Skips gracefully when credentials are absent.
//
// Required env vars:
//   S3_BASE_URL            e.g. "https://s3.us-east-1.amazonaws.com"
//                               "https://<account>.r2.cloudflarestorage.com"
//   AWS_ACCESS_KEY_ID
//   AWS_SECRET_ACCESS_KEY
//   S3_TEST_OBJECT         object key inside the bucket, e.g. "hello.wasm"
//
// Optional:
//   S3_BUCKET              default: "badwater"
//   S3_REGION              default: "us-east-1"   (use "auto" for R2)
//   S3_METHOD              default: "GET"

#[cfg(feature = "storage-s3")]
#[test]
fn s3_fetch_object() {
    let required = [
        "S3_BASE_URL",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "S3_TEST_OBJECT",
    ];
    if required.iter().any(|v| std::env::var(v).is_err()) {
        eprintln!(
            "skipping s3_fetch_object: set S3_BASE_URL, AWS_ACCESS_KEY_ID, \
             AWS_SECRET_ACCESS_KEY, S3_TEST_OBJECT to run"
        );
        return;
    }

    let base_url = std::env::var("S3_BASE_URL").unwrap();
    let object_key = std::env::var("S3_TEST_OBJECT").unwrap();

    let plugin = s3_plugin::S3Plugin::new(s3_plugin::S3PluginConfig {
        bucket: std::env::var("S3_BUCKET").unwrap_or_else(|_| "badwater".to_string()),
        region: std::env::var("S3_REGION").unwrap_or_else(|_| "us-east-1".to_string()),
        access_key_id: std::env::var("AWS_ACCESS_KEY_ID").unwrap(),
        secret_access_key: std::env::var("AWS_SECRET_ACCESS_KEY").unwrap(),
        base_url: base_url.clone(),
        method: std::env::var("S3_METHOD").unwrap_or_else(|_| "GET".to_string()),
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let bucket = plugin.config.bucket.clone();
    let bytes = rt
        .block_on(plugin.read_object(&object_key))
        .unwrap_or_else(|e| panic!(
            "S3 fetch failed: {}\n  url attempted: {}/{}/{}\n  \
             hint: S3_TEST_OBJECT should be the object key only, not including the bucket name",
            e, base_url, bucket, object_key
        ));

    eprintln!(
        "s3_fetch_object ok: fetched {} bytes from {}/{}",
        bytes.len(),
        base_url,
        object_key
    );
    assert!(!bytes.is_empty(), "fetched object must not be empty");
}

// ----- Test 5: hard timeout (dispatcher kills runner) -----

#[test]
fn hard_timeout_kills_runner() {
    let Ok(wasm_path) = std::env::var("BADWATER_TEST_WASM") else {
        eprintln!("skipping: set BADWATER_TEST_WASM=/path/to/function.wasm to run");
        return;
    };
    let runner_bin = std::env::var("BADWATER_RUNNER_BIN")
        .unwrap_or_else(|_| "./target/x86_64-unknown-linux-musl/release/badwater-runner".to_string());
    let bwrap_path = std::env::var("BADWATER_BWRAP")
        .unwrap_or_else(|_| "/usr/bin/bwrap".to_string());

    if !Path::new(&bwrap_path).exists() || !Path::new(&runner_bin).exists() {
        eprintln!("skipping: bwrap or runner not available");
        return;
    }

    let wasm_bytes = std::fs::read(&wasm_path)
        .unwrap_or_else(|e| panic!("reading {}: {}", wasm_path, e));

    let runner_abs = std::fs::canonicalize(&runner_bin).unwrap();
    let health_wasm = std::env::var("BADWATER_HEALTH_WASM")
        .unwrap_or_else(|_| "./healthcheck_wasip2.wasm".to_string());
    let health_wasm_abs = std::fs::canonicalize(&health_wasm).expect("canonicalize health wasm");

    let config = DispatcherConfig {
        bwrap_path: PathBuf::from(&bwrap_path),
        runner_path: runner_abs,
        health_wasm_path: health_wasm_abs,
        default_timeout_ms: 100,
        default_fuel_limit: 5_000_000_000,
        hard_timeout_margin_ms: 100,
    };

    let mut request = sample_request();
    request.timeout_ms = 100;

    let start = Instant::now();
    let response = spawn_runner(&config, request, Some(wasm_bytes)).expect("spawn_runner");
    let elapsed = start.elapsed();

    eprintln!(
        "hard timeout test: elapsed={}ms, response={:?}",
        elapsed.as_millis(),
        response
    );

    assert!(
        elapsed < Duration::from_secs(5),
        "dispatcher should have killed runner quickly, but took {}ms",
        elapsed.as_millis()
    );
}