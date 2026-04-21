# Security Model

Badwater uses a defense-in-depth approach: three independent isolation layers stacked so that a failure in any one of them is contained by the others. This comes directly from an embedded security background — hardware security teaches you to assume any single boundary can fail.

---

## The three layers

```
┌─────────────────────────────────────────────┐
│  Layer 3: Linux kernel primitives            │
│  (process boundary, address space, cgroups)  │
│  ┌───────────────────────────────────────┐   │
│  │  Layer 2: bubblewrap namespaces       │   │
│  │  (user, pid, ipc, uts, cgroup, fs)    │   │
│  │  ┌─────────────────────────────────┐  │   │
│  │  │  Layer 1: Wasmtime sandbox      │  │   │
│  │  │  (fuel metering, capability     │  │   │
│  │  │   model, WASI P2 interfaces)    │  │   │
│  │  └─────────────────────────────────┘  │   │
│  └───────────────────────────────────────┘   │
└─────────────────────────────────────────────┘
```

If a tenant finds a bug in wasmtime (Layer 1), they're still inside a bubblewrap sandbox (Layer 2). If they escape the namespace, they're still inside a Linux process boundary with dropped capabilities (Layer 3). Each layer has independently failed in other projects; stacking them is the point.

---

## Layer 1 — Wasmtime sandbox

Wasmtime provides the primary execution boundary. Every tenant invocation runs inside a fresh `Store` with no shared state from previous requests.

**Fuel metering** — Each request gets a configurable fuel budget (default 5 billion units). When the guest exhausts its fuel, Wasmtime traps at the instruction level — no way to loop forever or consume unbounded CPU. Fuel is also deterministic: the same WASM binary consuming the same inputs always burns the same fuel, making it a clean billing primitive.

**Capability model via WASI P2** — Guests can only access what the host explicitly grants through WIT interfaces. Currently granted:
- `wasi:sockets` — TCP/UDP, DNS lookup
- `wasi:io` — async I/O primitives
- `badwater:function/host` — the `http-respond` host function

Guests cannot access the filesystem, environment variables, host processes, or any other system resource. There is no `open()`, no `exec()`, no `/proc`.

**WASM component model** — Badwater uses WASI P2 components (not core modules). The component model enforces typed, versioned interfaces between host and guest. The guest cannot call arbitrary host functions — only the ones declared in the WIT world.

---

## Layer 2 — bubblewrap namespaces

Every request spawns a fresh bubblewrap (`bwrap`) process. The full set of flags used:

```sh
bwrap \
  --unshare-user   \  # new user namespace: runner is UID 65534 (nobody), isolated from host UIDs
  --unshare-ipc    \  # new IPC namespace: no shared memory segments, semaphores, or message queues
  --unshare-pid    \  # new PID namespace: runner sees only its own process tree
  --unshare-uts    \  # new UTS namespace: isolated hostname and domainname
  --unshare-cgroup \  # new cgroup namespace: can't see or manipulate host cgroup hierarchy
  --die-with-parent \ # runner is killed automatically if the dispatcher dies
  --new-session    \  # new session: disconnects from terminal, prevents SIGHUP propagation
  --uid 65534      \  # run as nobody
  --gid 65534      \  # run as nogroup
  --tmpfs /        \  # root filesystem is a fresh tmpfs — no host filesystem visible
  --ro-bind /badwater-runner /badwater-runner \  # only the runner binary is bind-mounted
  --ro-bind /healthcheck_wasip2.wasm /healthcheck_wasip2.wasm \
  --ro-bind /etc/resolv.conf /etc/resolv.conf \  # DNS resolver config
  --dev /dev       \  # minimal /dev (null, zero, random, urandom only)
  --chdir /        \  # working directory is sandbox root
  --cap-drop ALL   \  # drop all Linux capabilities
  -- /badwater-runner
```

**What this means in practice:**

| Attempt | Result |
|---|---|
| Read host filesystem | No — root is a fresh tmpfs |
| Inspect other tenant processes | No — isolated PID namespace |
| Send signals to host processes | No — separate session + dropped capabilities |
| Modify hostname | No — isolated UTS namespace |
| Access IPC (shared memory etc.) | No — isolated IPC namespace |
| Escalate to root | No — all capabilities dropped |
| Survive dispatcher crash | No — `--die-with-parent` ensures cleanup |

**Tenant WASM is streamed over the socket** — it never touches disk inside or outside the sandbox. The runner receives the `.cwasm` bytes over the file descriptor and loads them directly into memory.

---

## Layer 3 — Linux kernel process boundary

The runner is a completely separate OS process from the dispatcher. They communicate only via a Unix socketpair with a well-defined binary protocol. The runner has no access to the dispatcher's memory, file descriptors, or state.

The dispatcher enforces a **hard wall-clock timeout** by calling `child.kill()` if the runner hasn't responded within `timeout_ms + 2000ms`. This is a kernel-enforced kill — the runner cannot intercept or ignore it.

---

## Honest comparison to Cloudflare Workers and gVisor

Badwater's isolation model is **structurally equivalent to Cloudflare Workers**: a language-runtime sandbox (Wasmtime vs V8) combined with process-level tenant grouping. Neither approach provides OS-level isolation — both are application-layer sandboxes that assume the runtime itself is correct.

| | Badwater | Cloudflare Workers | Cloud Run (gVisor) |
|---|---|---|---|
| Primary sandbox | Wasmtime | V8 isolates | gVisor (kernel emulation) |
| Process isolation | Per-request bwrap | Multiple workerd processes | Per-container microVM |
| Filesystem isolation | tmpfs root | None (no filesystem) | Full container namespace |
| Capability model | WASI P2 (WIT) | Workers APIs | Full POSIX (limited by image) |
| Isolation category | Language runtime | Language runtime | OS-level |

Cloudflare Workers has several years of hostile production traffic and published security research behind it. Badwater does not. That gap in operational maturity is real and worth stating plainly.

The isolation structure is the same. The battle-hardening is not yet.

---

## What is validated

The following were empirically tested during development:

- **PID isolation**: runner cannot list host processes (`ps` inside sandbox sees only itself)
- **Hostname isolation**: runner cannot read or modify the host's hostname
- **Filesystem isolation**: runner's root is a fresh tmpfs; no host paths are visible
- **Capability dropping**: `getcap` inside sandbox shows no capabilities on any binary
- **`--die-with-parent`**: killing the dispatcher kills the runner immediately (no zombie processes)
- **Fuel metering**: out-of-fuel trap fires correctly, runner returns `OutOfFuel` response
- **Hard timeout**: dispatcher `child.kill()` fires correctly when runner exceeds wall-clock deadline

---

## What is not yet implemented

These are known gaps, stated honestly:

| Gap | Impact | Notes |
|---|---|---|
| No seccomp filter | Tenant code (via a wasmtime bug) could make arbitrary syscalls | Wasmtime itself uses seccomp internally on some platforms |
| No per-tenant network namespace | All tenants share the host network stack — tenant A and tenant B can both reach the same destinations | A future `--unshare-net` + veth pair would isolate this |
| No per-tenant cgroup resource limits | Memory and CPU are bounded by fuel and the hard timeout, but no kernel-level cgroup enforcement | Relevant if running many concurrent tenants |
| No Spectre mitigations | Wasmtime has basic branch-index masking but not the full Spectre hardening Cloudflare applies to Workers | Relevant for shared-hardware multi-tenant deployments |

---

## Threat model

Badwater's current security posture is appropriate for:
- Your own team's code running in an isolated environment
- Trusted partners whose code you've reviewed
- Workloads where a wasmtime sandbox escape is an acceptable residual risk

It is **not yet appropriate** (without the gaps above addressed) for:
- Arbitrary untrusted code from the public internet
- Workloads with regulatory isolation requirements
- High-value targets that would attract sophisticated adversaries
