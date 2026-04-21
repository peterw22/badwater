// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Tingou Wu
//
// src/runner/tests.rs

use super::*;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::Instant;

// ----- Helpers -----

fn sample_request(wasm_path: &str) -> RunnerRequest {
    RunnerRequest {
        tenant_id: "test-tenant".to_string(),
        method: "POST".to_string(),
        path: "/invoke".to_string(),
        headers: vec![("content-type".to_string(), "text/plain".to_string())],
        body: b"hello".to_vec(),
        preloaded_kv: vec![("api_key".to_string(), b"secret".to_vec())],
        timeout_ms: 10000,
        fuel_limit: 5_000_000_000,
        wasm_path: Some(wasm_path.to_string()),
    }
}

// ----- Wire format tests -----
// These don't need any wasm file; they just check serialization.

#[test]
fn request_roundtrip() {
    let request = sample_request("/function.wasm");
    let bytes = wincode::serialize(&request).unwrap();
    let decoded: RunnerRequest = wincode::deserialize(&bytes).unwrap();

    assert_eq!(decoded.tenant_id, request.tenant_id);
    assert_eq!(decoded.body, request.body);
    assert_eq!(decoded.preloaded_kv.len(), 1);
    assert_eq!(decoded.wasm_path, Some("/function.wasm".to_string()));
}

#[test]
fn response_ok_roundtrip() {
    let resp = RunnerResponse::Ok {
        status: 200,
        headers: vec![("x-custom".to_string(), "value".to_string())],
        body: b"hello world".to_vec(),
        execution_time_ms: 42,
        fuel_consumed: 1000,
    };
    let bytes = wincode::serialize(&resp).unwrap();
    let decoded: RunnerResponse = wincode::deserialize(&bytes).unwrap();
    match decoded {
        RunnerResponse::Ok { status, body, .. } => {
            assert_eq!(status, 200);
            assert_eq!(body, b"hello world");
        }
        _ => panic!("expected Ok variant"),
    }
}

#[test]
fn response_trap_roundtrip() {
    let resp = RunnerResponse::Trap {
        message: "out of bounds".to_string(),
        execution_time_ms: 42,
    };
    let bytes = wincode::serialize(&resp).unwrap();
    let decoded: RunnerResponse = wincode::deserialize(&bytes).unwrap();
    match decoded {
        RunnerResponse::Trap { message, .. } => {
            assert_eq!(message, "out of bounds");
        }
        _ => panic!("expected Trap variant"),
    }
}

// ----- Execute wasm test -----
// Requires a real wasm component at the path. Skipped unless $BADWATER_TEST_WASM
// is set (e.g. to the path of your function.wasm built).
//
// Run with: BADWATER_TEST_WASM=./function.wasm cargo test --bin badwater-runner

#[test]
fn execute_wasm_happy_path() {
    let Ok(wasm_path) = std::env::var("BADWATER_TEST_WASM") else {
        eprintln!("skipping: set BADWATER_TEST_WASM=/path/to/function.wasm to run");
        return;
    };

    let request = sample_request(&wasm_path);
    let response = execute_wasm(request, None);

    match response {
        RunnerResponse::Ok { body, .. } => {
            println!("got body: {}", String::from_utf8_lossy(&body));
            assert!(!body.is_empty());
        }
        RunnerResponse::Error { message } => panic!("runner error: {}", message),
        RunnerResponse::Trap { message, .. } => panic!("trap: {}", message),
        RunnerResponse::Timeout { .. } => panic!("unexpected timeout"),
        RunnerResponse::OutOfFuel { execution_time_ms, fuel_consumed } => {
            panic!(
                "unexpected OutOfFuel: elapsed={}ms, fuel={}",
                execution_time_ms, fuel_consumed
            );
        }
    }
}

#[test]
fn execute_wasm_missing_file() {
    let request = sample_request("/nonexistent/path/to/nowhere.wasm");
    let response = execute_wasm(request, None);
    match response {
        RunnerResponse::Error { message } => {
            assert!(
                message.contains("loading component"),
                "unexpected error message: {}",
                message
            );
        }
        _ => panic!("expected Error variant for missing file"),
    }
}

#[test]
fn execute_wasm_precompiled() {
    let Ok(cwasm_path) = std::env::var("BADWATER_TEST_CWASM") else {
        eprintln!(
            "skipping: set BADWATER_TEST_CWASM=/path/to/function.cwasm to run. \
            Produce one with: wasmtime compile function.wasm -o function.cwasm"
        );
        return;
    };

    let request = sample_request(&cwasm_path);

    let start = Instant::now();
    let response = execute_wasm(request, None);
    let total_elapsed = start.elapsed();

    eprintln!(
        "precompiled: total elapsed (incl. engine setup) = {}ms",
        total_elapsed.as_millis()
    );

    match response {
        RunnerResponse::Ok {
            body,
            execution_time_ms,
            fuel_consumed,
            ..
        } => {
            eprintln!(
                "precompiled ok: elapsed={}ms, fuel={}, body_len={}",
                execution_time_ms,
                fuel_consumed,
                body.len()
            );
            assert!(!body.is_empty(), "body should not be empty");
            // The Cloudflare trace response should contain these markers
            let body_str = String::from_utf8_lossy(&body);
            assert!(
                body_str.contains("tls=") || body_str.contains("fl="),
                "body doesn't look like cloudflare trace: {}",
                body_str
            );
        }
        other => panic!("unexpected response from precompiled wasm: {:?}", other),
    }
}

/// Side-by-side comparison: run both .wasm and .cwasm and log the timing difference.
/// Gives you concrete numbers for the performance benefit of AOT compilation.
#[test]
fn compare_precompiled_vs_jit() {
    let (Ok(wasm_path), Ok(cwasm_path)) = (
        std::env::var("BADWATER_TEST_WASM"),
        std::env::var("BADWATER_TEST_CWASM"),
    ) else {
        eprintln!("skipping: set both BADWATER_TEST_WASM and BADWATER_TEST_CWASM to run");
        return;
    };

    // JIT path (raw .wasm)
    let jit_start = Instant::now();
    let jit_response = execute_wasm(sample_request(&wasm_path), None);
    let jit_total = jit_start.elapsed();

    // AOT path (.cwasm)
    let aot_start = Instant::now();
    let aot_response = execute_wasm(sample_request(&cwasm_path), None);
    let aot_total = aot_start.elapsed();

    let jit_exec = match jit_response {
        RunnerResponse::Ok {
            execution_time_ms, ..
        } => execution_time_ms,
        other => panic!("JIT run failed: {:?}", other),
    };

    let aot_exec = match aot_response {
        RunnerResponse::Ok {
            execution_time_ms, ..
        } => execution_time_ms,
        other => panic!("AOT run failed: {:?}", other),
    };

    eprintln!("=== AOT vs JIT comparison ===");
    eprintln!(
        "JIT total (including compile): {}ms   (execute_wasm-reported: {}ms)",
        jit_total.as_millis(),
        jit_exec
    );
    eprintln!(
        "AOT total (already compiled):  {}ms   (execute_wasm-reported: {}ms)",
        aot_total.as_millis(),
        aot_exec
    );
    eprintln!(
        "Startup savings (AOT vs JIT):  {}ms",
        jit_total.as_millis().saturating_sub(aot_total.as_millis())
    );
    eprintln!(
        "Note: execution_time_ms is wall-clock including network I/O, not \
        compile-time. Look at the difference in 'total' to see AOT benefit."
    );
}

// ----- Health-check wasm test -----
// Uses the pre-built health-check component at a fixed path relative to the workspace.
// Run with: cargo test --bin badwater-runner execute_health_check -- --nocapture

#[test]
fn execute_health_check() {
    let wasm_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/health-check/target/wasm32-wasip2/release/healthcheck_wasip2.wasm"
    );

    if !std::path::Path::new(wasm_path).exists() {
        eprintln!(
            "skipping: build the health-check component first:\n  \
            cd health-check && cargo build --target wasm32-wasip2 --release"
        );
        return;
    }

    let request = sample_request(wasm_path);
    let response = execute_wasm(request, None);

    match response {
        RunnerResponse::Ok { body, .. } => {
            let body_str = String::from_utf8_lossy(&body);
            eprintln!("health-check body: {}", body_str);
            assert_eq!(body_str, "{'status': 'OK'}");
        }
        RunnerResponse::Error { message } => panic!("runner error: {}", message),
        RunnerResponse::Trap { message, .. } => panic!("trap: {}", message),
        RunnerResponse::Timeout { .. } => panic!("unexpected timeout"),
        RunnerResponse::OutOfFuel { execution_time_ms, fuel_consumed } => {
            panic!(
                "unexpected OutOfFuel: elapsed={}ms, fuel={}",
                execution_time_ms, fuel_consumed
            );
        }
    }
}

// ----- run() over socketpair -----
// Tests the full in-process flow (minus actual fd 3 handling).

#[test]
fn run_over_socketpair() {
    let Ok(wasm_path) = std::env::var("BADWATER_TEST_WASM") else {
        eprintln!("skipping: set BADWATER_TEST_WASM=/path/to/function.wasm to run");
        return;
    };

    // Create a connected pair of Unix sockets
    let (mut client_side, runner_side) = UnixStream::pair().unwrap();

    // Spawn the runner in a thread with one end
    let runner_thread = thread::spawn(move || run(runner_side));

    // Write a request to the other end (simulating dispatcher)
    let request = sample_request(&wasm_path);
    let payload = wincode::serialize(&request).unwrap();
    let len = payload.len() as u32;
    client_side.write_all(&len.to_be_bytes()).unwrap();
    client_side.write_all(&payload).unwrap();
    client_side.flush().unwrap();

    // Read the response
    let mut len_buf = [0u8; 4];
    client_side.read_exact(&mut len_buf).unwrap();
    let resp_len = u32::from_be_bytes(len_buf) as usize;
    let mut resp_buf = vec![0u8; resp_len];
    client_side.read_exact(&mut resp_buf).unwrap();
    let response: RunnerResponse = wincode::deserialize(&resp_buf).unwrap();

    // Verify runner thread completed successfully
    runner_thread.join().unwrap().unwrap();

    match response {
        RunnerResponse::Ok { body, .. } => {
            println!("got body: {}", String::from_utf8_lossy(&body));
        }
        other => panic!("unexpected response: {:?}", other),
    }
}
