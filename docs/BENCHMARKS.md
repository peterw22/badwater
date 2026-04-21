# Benchmarks

All numbers are from real measurements, not synthetic benchmarks. The environment and methodology are described for each section so they can be reproduced or adjusted.

---

## Environments

| Label | Hardware | OS | Notes |
|---|---|---|---|
| **Local (7800X3D)** | AMD Ryzen 7 7800X3D, 32GB DDR5 | Fedora Linux | Development machine |
| **OVH VPS** | 4 vCPU, 8GB RAM, 75GB SSD | Fedora Linux | $7.60/month, US-West (Los Angeles) |
| **Cloud Run** | 1 vCPU, 512MB, Gen2 | Google-managed | us-west1, min-instances=0 |
| **MacBook Air** | Apple M2 | macOS | Client for end-to-end measurements |

---

## Platform floor — health-check (WASM on disk)

The health-check endpoint loads a precompiled WASM component from disk (bind-mounted into the sandbox) and returns `{'status': 'OK'}`. No object storage fetch. This isolates the raw platform overhead.

```
Environment: OVH VPS, measured with curl -w '%{time_total}'

Dispatcher + bwrap fork + sandbox + runner + WASM execution:  ~9ms
WASM execution only (from runner logs):                        ~1ms
Localhost round-trip:                                         ~16ms
End-to-end from MacBook (TLS + Cloudflare proxy):            ~208ms
```

**Fuel consumed:** 2,376 / 5,000,000,000 — 0.0% utilization

The 9ms server-side is the irreducible floor of the per-request process model: a fresh Linux process, new user/pid/ipc/uts/cgroup namespaces, capability drop, WASM binary deserialization, instantiation, and execution. All of that in under 10ms.

---

## With cold object-storage fetch — trace.cwasm

The trace function makes an outbound HTTPS request to Cloudflare's trace API (`cloudflare.com/cdn-cgi/trace`) from inside the sandbox, including a full TLS 1.3 handshake. The `.cwasm` file (4.9 MB) is fetched cold from Cloudflare R2 on every request — there is no cache.

```
Environment: OVH VPS (S3 backend: Cloudflare R2)

R2 fetch — 4.9 MB .cwasm, no cache:                ~14ms
bwrap fork + runner startup:                         ~6ms
WASM execution (includes outbound TLS 1.3 + HTTP):  ~162ms
──────────────────────────────────────────────────────────
Total server-side:                                  ~182ms

Fuel consumed: 182,294,528 / 5,000,000,000 — 3.6% utilization

End-to-end from MacBook (via Cloudflare proxy):     ~533ms
```

The 162ms of WASM execution includes everything the guest code does: DNS lookup, TCP connect, TLS 1.3 handshake, HTTP request, response parsing. The guest HTTP client is `ureq` compiled to `wasm32-wasip2` using WASI sockets.

To reproduce:
```sh
curl -w '\n* Response time: %{time_total}s\n' https://us-west.badwater.app/invoke/trace.cwasm
```

---

## JIT vs AOT compilation

One of the most impactful optimizations in the project was switching from JIT-compiled WASM to ahead-of-time precompiled `.cwasm` components. Wasmtime can pre-compile a WASM component to native machine code using `wasmtime compile`, producing a `.cwasm` file that skips the JIT pass entirely at request time.

**Measured on local 7800X3D (trace.cwasm workload):**

| Mode | Total elapsed | Fuel consumed | Notes |
|---|---|---|---|
| JIT (`.wasm`) | ~555ms | ~182M | JIT compilation dominates |
| AOT (`.cwasm`) | ~181ms | ~182M | JIT cost eliminated |
| **Difference** | **~374ms** | **0** | Pure JIT compilation cost |

Fuel is identical between modes — fuel counts WASM instructions, not compilation overhead. This confirms fuel is a clean billing primitive: same workload always costs the same regardless of how it was loaded.

**On Cloud Run (Gen2, 1 vCPU):**

| Mode | Server-side | Notes |
|---|---|---|
| JIT (`.wasm`) | ~555ms | JIT is slower on shared vCPU |
| AOT (`.cwasm`) | ~100ms | Consistent across cold and warm starts |

The AOT improvement is larger on cloud vCPUs than on a desktop CPU — Cranelift JIT is more expensive on slower or shared hardware.

---

## Cloud Run cold start (before and after AOT)

Cold start measured by scaling to 0 instances then sending a request and watching Cloud Run logs. Includes gVisor microVM boot, image pull (if uncached), binary startup, and first request.

```
Image size (compressed in Artifact Registry): ~5.8 MB
  - dispatcher binary:    ~3.5 MB
  - runner binary:        ~1.8 MB
  - bwrap static binary:  ~0.2 MB
  - healthcheck.wasm:     ~0.3 MB
```

| Deployment | Cold start (total) | Server-side |
|---|---|---|
| JIT mode `.wasm` | ~2500–3000ms | ~550ms |
| AOT mode `.cwasm` | **~80–120ms** | ~100ms |

Most of the Cloud Run cold start time in JIT mode was Cranelift compiling the component — not image pull, not binary startup, not gVisor. Switching to `.cwasm` collapsed the cold start by ~2 seconds.

---

## Memory efficiency

Measured with `podman stats` on local machine running concurrent requests.

```
Baseline (dispatcher + 0 runners):    ~25–30 MB RSS
Single concurrent request:            ~35–40 MB RSS
50 concurrent requests (estimated):   ~80–100 MB RSS

Per-instance overhead:                ~1–3 MB
```

128MB container limit is sufficient for low-to-medium concurrency. 256MB is recommended if running with `--concurrency=80` and tenant code that uses `rustls` (TLS session state adds ~50–100KB per connection).

Wasmtime uses lazy linear memory allocation — guest memory pages are not allocated until the guest actually writes to them. A tenant function that declares a 4MB memory limit but only uses 100KB costs 100KB, not 4MB.

---

## The AVX-512 production bug

This is documented here because it will affect anyone who compiles `.cwasm` files on a modern AMD desktop (7000-series Ryzen or similar) and deploys to cloud infrastructure.

**What happened:** `.cwasm` files compiled on a 7800X3D worked on some Cloud Run instances and crashed on others with:

```
compilation setting "has_avx512bitalg" is enabled, but not available on the host
```

**Why:** Cranelift (Wasmtime's code generator) detects CPU features at compile time and emits native code using whatever extensions the host supports. The 7800X3D supports AVX-512 variants. Cloud Run's Intel Xeon (Cascade Lake / Ice Lake) and AMD EPYC Milan vCPUs do not. The `.cwasm` file embedded AVX-512 requirements; Wasmtime correctly refused to load it on CPUs that couldn't execute the code safely.

The failure was intermittent because Cloud Run has multiple CPU generations in its fleet — newer instances (Sapphire Rapids, EPYC Genoa) happened to have AVX-512 and loaded fine; older ones didn't.

**Fix:** Set an explicit baseline target in `badwater-build-cwasm` to disable AVX-512:

```rust
config.cranelift_flag_set("has_avx512bitalg", "false")?;
config.cranelift_flag_set("has_avx512dq",     "false")?;
config.cranelift_flag_set("has_avx512vl",     "false")?;
config.cranelift_flag_set("has_avx512f",      "false")?;
config.cranelift_flag_set("has_avx512vbmi",   "false")?;
```

AVX2 is enabled — it's universally available on x86_64 cloud hardware from the last decade. AVX-512 is not.

**Rule:** Always compile `.cwasm` files on hardware that matches (or is older than) your deployment target, or explicitly configure a baseline CPU feature set. Never cross-compile AOT artifacts from a consumer desktop to cloud infrastructure without checking ISA compatibility.

---

## Methodology notes

- All server-side times are from `tracing` log output (`runner: wasm completed - elapsed=Xms`), not curl wall-clock time
- End-to-end times include Cloudflare proxy overhead (TLS termination, routing) — not attributable to Badwater
- Fuel numbers are deterministic for a given WASM binary + inputs — they do not vary between runs
- No warm-up, no caching — every measurement is a cold request to a fresh sandbox process
- Cloud Run measurements were taken with `min-instances=0` and at least 15 minutes of idle time to ensure scale-to-zero
