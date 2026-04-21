# Badwater

A multi-tenant WebAssembly function execution platform written in Rust. Each HTTP request runs a fresh sandboxed process — no shared state, no warm containers, no cache.

## Background

I co-founded a bootstrapped hardware audio startup. We needed real infrastructure — firmware signing, device activation, OTA delivery. The hyperscaler options (AWS KMS, Azure signing services) priced at levels that don't make sense for a startup that's still finding its footing. We're talking hundreds of dollars a month for workloads that consume almost nothing.

My background before this was embedded security: ESP32-S3 deep-sleep security, ARM TrustZone-M, HKDF key derivation on constrained hardware. The embedded mindset is to never trust a single layer, account for every byte of memory, and give users a way to verify what's running rather than just asking them to trust the vendor. Badwater applies that same mindset to cloud FaaS — defense-in-depth sandboxing, fuel-metered resource accounting, and a simple trust model where the tenant code is the only thing running in the process.

Badwater runs on an $8/month OVH VPS and handles firmware signing for the audio company in production. Building it for a real constraint (commodity hardware, real security requirements, zero budget for hyperscaler services) shaped every architectural decision. If you're building something similar — embedded-adjacent security workflows, multi-tenant execution on a budget, or just curious how platforms like Cloudflare Workers work under the hood — this might be useful to you.

**Live demo**

```sh
# Health-check — WASM loaded from disk, isolates raw platform overhead
curl https://us-west.badwater.app/invoke/health-check

# Cloudflare trace — WASM cold-loaded from R2, makes outbound HTTPS inside the sandbox
curl https://us-west.badwater.app/invoke/trace.cwasm
```

### Benchmarks (OVH VPS, US-West)

**Platform overhead — health-check (WASM on disk)**

```
~1ms    WASM execution   (fuel consumed: 2376 / 5,000,000,000 — 0.0%)
~9ms    total server-side (bwrap fork + sandbox + runner + execution)
~16ms   localhost round-trip
~208ms  end-to-end from MacBook over public internet (TLS + Cloudflare proxy)
```

**With cold object-storage fetch — trace.cwasm (4.9 MB from Cloudflare R2)**

```
~14ms   fetch 4.9 MB .cwasm from R2 (no cache)
~6ms    bwrap fork + runner startup
~162ms  WASM execution (includes outbound TLS 1.3 + HTTP roundtrip to Cloudflare)
────────
~182ms  total server-side  •  3.6% fuel utilization  •  no caching
~533ms  end-to-end from MacBook over public internet
```

The 9ms server-side on health-check is the irreducible floor of the sandbox model: a fresh Linux process, new user/pid/ipc namespaces, capability drop, WASM deserialization, and execution — all in under 10ms. The difference between 9ms and 182ms is entirely the R2 fetch and the guest's own outbound HTTP call.

Full benchmark methodology, JIT vs AOT numbers, memory usage, and the AVX-512 production bug: [docs/BENCHMARKS.md](docs/BENCHMARKS.md)

---

## How it works

```
HTTP request
  └─ Dispatcher (Axum)
       ├─ fetch tenant .cwasm from GCS / S3
       ├─ socketpair() → (dispatcher_fd, runner_fd)
       ├─ fork + exec bwrap
       │    └─ pre_exec: dup2(runner_fd, 3), clear CLOEXEC
       │         └─ bwrap sets up Linux namespaces, execs /badwater-runner
       │              ├─ reads RunnerRequest from fd 3
       │              ├─ deserializes precompiled component
       │              ├─ instantiates Wasmtime with fuel + WASI P2
       │              ├─ calls handle()
       │              └─ writes RunnerResponse to fd 3
       ├─ hard timeout via child.kill()
       └─ HTTP response
```

### Security model

Every invocation gets its own bubblewrap sandbox. The design comes from embedded security — hardware systems teach you to assume any single layer can fail, so you stack layers.

Three independent boundaries:
1. **Wasmtime sandbox** — capability model via WASI P2, fuel metering at the instruction level, fresh `Store` per request with no shared state
2. **bubblewrap namespaces** — new user/pid/ipc/uts/cgroup namespaces, `--tmpfs /` root, `--cap-drop ALL`, UID 65534 (nobody)
3. **Linux process boundary** — runner is a separate OS process; dispatcher kills it via `child.kill()` if the wall-clock deadline passes

| Control | Detail |
|---|---|
| Linux namespaces | `--unshare-user/ipc/pid/uts/cgroup` |
| Filesystem | `--tmpfs /`, read-only runner bind-mount only |
| Capabilities | `--cap-drop ALL` |
| Process isolation | `--die-with-parent`, `--new-session`, UID/GID 65534 |
| Fuel metering | Wasmtime fuel prevents infinite loops at the instruction level |
| Hard timeout | Dispatcher kills the child process if wall-clock deadline is exceeded |
| Response size cap | 64 MB max response, 128 MB max WASM input |

The tenant WASM is streamed over the socket — it never touches disk inside or outside the sandbox.

This is structurally the same isolation model as Cloudflare Workers (language-runtime sandbox + process grouping). Cloudflare's implementation has years of hostile production traffic behind it. This one does not — that gap in operational maturity is real. See [docs/SECURITY.md](docs/SECURITY.md) for the full threat model, what's been validated, and what's not yet implemented.

---

## Architecture

The architecture came from thinking through the isolation problem rather than copying an existing design — and it turns out to be the same pattern Cloudflare Workers and Fastly Compute use: a language-runtime sandbox (Wasmtime) as the first line of defense, with process-level grouping underneath. I arrived at this independently by asking "what happens if Wasmtime has a bug?" The answer is that you need a process boundary so the blast radius is contained. That question comes naturally from embedded work, where you always ask what the failure mode of each individual component is.

Two static binaries ship in a `FROM scratch` container:

**`badwater-dispatcher`** — async Axum HTTP server. Accepts `GET /invoke/:tenant_id`, fetches the tenant's `.cwasm` from object storage, spawns a sandboxed runner per request, enforces the hard timeout, and returns the result.

**`badwater-runner`** — synchronous WASM executor. Reads a `RunnerRequest` from fd 3, loads the component (precompiled or JIT), configures Wasmtime with fuel + WASI P2, calls `handle()`, and writes a `RunnerResponse` back.

**`badwater-build-cwasm`** — offline tool to AOT-compile a `.wasm` component into a `.cwasm` for the current Wasmtime version, eliminating JIT overhead at runtime. This matters: switching from JIT to AOT dropped Cloud Run cold start from ~2500ms to ~100ms. See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) for the full comparison, including a production bug where AVX-512 instructions compiled on a desktop AMD CPU caused intermittent failures on older cloud vCPUs.

### Wire protocol

Binary framing over a Unix socketpair: `[u32 len][wincode payload]`. The dispatcher sends a `RunnerRequest` followed by `[u64 len][wasm bytes]`; the runner replies with a `RunnerResponse`.

```
RunnerResponse variants:
  Ok          { status, headers, body, execution_time_ms, fuel_consumed }
  Trap        { message, execution_time_ms }
  Timeout     { execution_time_ms }
  OutOfFuel   { execution_time_ms, fuel_consumed }
  Error       { message }
```

### Storage backends

Selected at compile time via Cargo features. Exactly one must be enabled.

| Feature | Backend | Auth |
|---|---|---|
| `storage-gcs` *(default)* | Google Cloud Storage | Workload Identity / ADC |
| `storage-s3` | S3-compatible (AWS, Cloudflare R2, MinIO, Wasabi, DigitalOcean Spaces) | `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY` |

The S3 plugin uses a hand-rolled SigV4 implementation in pure Rust — no AWS SDK, no native crypto dependencies.

---

## Writing a guest function

Guest functions implement the `badwater:function` WIT world:

```wit
// wit/world.wit
package badwater:function;

interface host {
  http-respond: func(body: list<u8>);
}

world function {
  import host;
  export handle: func();
}
```

A minimal guest in Rust:

```rust
wit_bindgen::generate!({ world: "function", path: "wit" });

struct MyFunction;

impl Guest for MyFunction {
    fn handle() {
        let body = b"hello from wasm";
        host::http_respond(body);
    }
}

export!(MyFunction);
```

Guests have full WASI P2 network access — they can open TCP connections, do DNS lookups, and make HTTPS requests using any WASI-compatible HTTP client (e.g. `ureq` with the `wasm32-wasip2` target).

Compile to a WASM component, then AOT-compile for the runtime:

```sh
cargo build --release --target wasm32-wasip2
badwater-build-cwasm my_function.wasm my_function.cwasm
```

Upload `my_function.cwasm` to your configured bucket under the key `my_function.cwasm`, then invoke:

```sh
curl https://your-host/invoke/my_function.cwasm
```

---

## Running

Full deployment guide: [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md)

### Prebuilt images

Images are published to GitHub Container Registry for both storage backends:

```sh
# GCS backend (Google Cloud Run / GCE VM)
docker pull ghcr.io/peterw22/badwater:gcs-0.09

# S3-compatible backend (any VPS, Cloudflare R2, AWS S3, MinIO)
docker pull ghcr.io/peterw22/badwater:s3-0.09
```

### Docker (build from source)

```sh
# GCS backend (default — for Cloud Run / GKE with Workload Identity)
docker build -t badwater .

# S3-compatible backend
docker build -t badwater . --build-arg STORAGE=storage-s3
```

```sh
# Run with S3 / Cloudflare R2
docker run \
  -e AWS_ACCESS_KEY_ID=your_key \
  -e AWS_SECRET_ACCESS_KEY=your_secret \
  -e S3_BASE_URL=https://<account>.r2.cloudflarestorage.com \
  -e S3_BUCKET=your-bucket \
  -e S3_REGION=auto \
  -p 8080:8080 --privileged \
  badwater

# Run with GCS (relies on Application Default Credentials)
docker run \
  -e GCS_BUCKET=your-bucket \
  -p 8080:8080 --privileged \
  badwater
```

> `--privileged` is required for bubblewrap to create user namespaces inside Docker. On bare metal or Cloud Run, this is not needed.

### Environment variables

| Variable | Default | Description |
|---|---|---|
| `GCS_BUCKET` | `badwater` | GCS bucket name (`storage-gcs` build) |
| `S3_BUCKET` | `badwater` | S3 bucket name (`storage-s3` build) |
| `S3_BASE_URL` | `https://s3.amazonaws.com` | S3 endpoint URL |
| `S3_REGION` | `us-east-1` | S3 region (use `auto` for R2) |
| `AWS_ACCESS_KEY_ID` | — | S3 access key |
| `AWS_SECRET_ACCESS_KEY` | — | S3 secret key |
| `RUST_LOG` | `info` | Log level filter (e.g. `debug`, `badwater_dispatcher=trace`) |

---

## Building from source

Requires Rust with the `x86_64-unknown-linux-musl` target and `musl-tools`:

```sh
rustup target add x86_64-unknown-linux-musl
apt install musl-tools   # Debian/Ubuntu

# GCS backend
cargo build --release --target x86_64-unknown-linux-musl

# S3 backend
cargo build --release --target x86_64-unknown-linux-musl \
  --no-default-features --features storage-s3
```

### Running tests

```sh
cargo test

# Integration tests require a real .cwasm file
BADWATER_TEST_CWASM=/path/to/function.cwasm cargo test
```

---

## Roadmap & Known Limitations

Badwater is actively used in production for controlled workloads, but it lacks two critical features required for zero-trust, public multi-tenancy:

- **Pre-warmed Runner Pool:** Currently, every invocation synchronously spawns a new OS process (fork + exec bwrap). While this overhead is low (~9ms), it prevents massive concurrent scaling. The architecture needs a background manager to maintain a pool of pre-initialized runners waiting on Unix sockets to eliminate OS spawn time from the request path.

- **Network Egress Filtering / SSRF Protection:** The bwrap sandbox heavily restricts capabilities and filesystem access, but currently allows standard outbound network routing. If deployed on AWS/GCP, a malicious WASM guest could query the local metadata endpoint (169.254.169.254) to extract host IAM credentials. We need an egress filtering strategy (either via dedicated network namespaces and veth bridges, or host-level UID packet filtering) to block access to local and cloud-internal IP ranges.

- **Tiered .cwasm Caching:** Currently, Badwater fetches the tenant's precompiled WASM component from remote object storage (S3/GCS) on every time it get a request, introducing ~10-20ms of network latency on the critical path. To eliminate this without exhausting the host machine's RAM, the dispatcher requires a tiered LRU caching mechanism: In-Memory (Tier 1) fallback to Local SSD (Tier 2), only relying on network fetches (Tier 3) for absolute cold starts.



## Stack

| | |
|---|---|
| Runtime | Rust, Wasmtime 43 (Component Model + WASI P2) |
| HTTP server | Axum + Tokio |
| Sandboxing | bubblewrap (static-pie build from source) |
| Serialization | wincode (bincode-compatible, Apache-2.0) |
| Crypto | RustCrypto (HMAC-SHA256 for SigV4), rustls + aws_lc_rs |
| Container | `FROM scratch`, static musl binaries |

---

## License

GPL-3.0-or-later
