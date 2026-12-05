# Wings VM

**English** | [简体中文](README.zh-CN.md) · [Website & Docs](https://wsafight.github.io/wings/) · [crates.io](https://crates.io/crates/wings-vm)

A managed AOT microprocess virtual machine for high-concurrency stateful applications.

Wings implements its runtime in Rust and compiles `wings-lang` business logic ahead-of-time (AOT) into managed native machine code via Cranelift. Its goal is to **deliver higher sustained throughput and lower memory footprint than BEAM under identical stateful workloads**, while preserving message isolation, preemptive fairness, hierarchical resource quotas, and fault recovery.

- **Throughput Goal**: Achieve higher sustained throughput under identical CPU quotas and tail-latency (p99 / p999) constraints.
- **Memory Goal**: Lower total machine memory footprint and raise single-node process density under identical session state, mailbox depth, and active ratios.
- **Primary Platforms**: **macOS AArch64 (Apple Silicon)** and **Linux x86-64**.

> [!IMPORTANT]
> **Early-Stage Notice (`0.0.x`)**: Wings is under rapid early iteration with **no backward-compatibility guarantees**. Language syntax, the managed C ABI, artifact manifests (`manifest.json` / `bundle.json`), CLI flags, and Rust APIs may change with breaking updates—always recompile `.wings` sources after upgrading.

## Current Capabilities

- **Language & Frontend (`wings-lang`)**: Supports `actor` and top-level/local immutable `struct` types, multiple `state` bindings, `int` / `bool` / `unit` / `[int]` / `bytes` / `str`, typed nullable `pid<Actor>` handles, `if / else` branching, `while` loops, bounded direct and mutual recursion within managed stack frames, and a lightweight `wings-lsp` language server (diagnostics, hover, goto-definition, references, document symbols, rename, completion).
- **Actor Messaging & Fault Tolerance**: Supports `spawn(Actor)`, one-way messaging (`!` / `.tell`), non-blocking requests with timeout callbacks (`.ask(..., timeout: ..., then: ...)`), delayed self-timers (`send_after`), and lifecycle exit notifications (`monitor`).
- **Compiler & Runtime**: Precise CFG-based GC root liveness analysis, per-process chunked bitmap mark-sweep GC with inline single-buffer storage (`BufferStorage::One`), O(1) `slot + generation` capability addressing (`Slot <= 64 B`), pooled reusable coroutine stacks with zero-stack direct spawn, segmented cache-line-partitioned lock-free fast mailboxes (`SharedMailboxInner <= 448 B`, 64 B `Envelope`), multi-worker preemptive `Scheduler` with zero-alloc intrusive ready lists, three-level (`VM -> Tenant -> Process`, 128 B `AccountNode`) resource admission, and zero-RMW global Rust allocator + OS process memory accounting (`WingsAllocator` / `native_memory_ledger`).
- **Bundling & Network Serving**: Multi-actor bundling via `wings-compile build-app`, and event-driven non-blocking `Reactor` serving (native `kqueue`/`epoll` + slab connection indexing + reply wakeup pipe + `Condvar` graceful drain) via `wings-vm serve` over `stdio`, `--tcp` (JSON Lines), and `--http` (JSON-RPC + `GET /healthz`, `/metrics`, `/faults`).
- **Paired BEAM Benchmarks & Known Boundaries**: Paired benchmarks (`.github/workflows/benchmark.yml`) pass `hot-queue`, `sparse-256` (10k actors), `mixed-4k`, and `fairness` against Erlang/OTP on Linux x86-64 (`cgroup v2` hard 2-vCPU quota, `hot-queue` service p99 ~`3.4 µs` vs. BEAM ~`6.6 µs`, `sparse-256` PSS ~`36.4 MB` vs. ~`94.0 MB` with ~`20.2 MB` standalone VM peak heap, `mixed-4k` p99 ~`3.9 µs` vs. ~`32.5 µs` / PSS ~`20.8 MB` vs. ~`64.2 MB`, `fairness` CPU throughput ~`2,690.8/s` vs. ~`126.0/s`) and local Apple Silicon (`hot-queue` service p99 ~`5.4 µs` vs. BEAM ~`14.5 µs`, `fairness` heartbeat p99 ~`218 µs` vs. ~`445 µs`, `sparse-256` standalone VM peak heap ~`20.1 MB` / OS footprint ~`6.0 MB`). Remaining boundaries: current numbers reflect 3–5s bounded micro-workloads (shared virtualized `macos-15` cloud runners remain subject to hypervisor jitter; 30s/60s 5-pair bare-metal scripts remain for sign-off), OS dynamic-loader (`dyld`/`ld.so`) metadata outside the Rust allocator is observed at whole-process RSS/PSS/footprint granularity, and multi-file module imports plus declarative supervision trees remain on the post-MVP roadmap (see [Evaluation & Acceptance](docs/evaluation.md) and [Risks & Roadmap](docs/roadmap.md)).

## Quick Start

Prerequisites: Rust `1.85+` and a system C linker (`cc`, overridable via `CC`). Install the CLI toolchain directly from crates.io:

```sh
cargo install wings-compile wings-vm wings-lsp --version 0.0.3 --locked
```

### 1. Static Check & Single-Actor Execution

```sh
# Static syntax, type, and protocol check
cargo run -p wings-compile -- check examples/counter.wings

# Build a single-actor native AOT artifact (output directory must not exist)
cargo run -p wings-compile -- build examples/counter.wings -o target/counter-aot

# Execute a JSON Lines message stream (--trusted is for trusted local builds only)
cargo run -p wings-vm -- run --trusted target/counter-aot < examples/counter.messages.jsonl
```

### 2. Multi-Actor Application Bundle & Serving

```sh
# Compile a multi-actor bundle (includes supervision restart and heartbeat timers)
cargo run -p wings-compile -- build-app examples/session-service.wings -o target/session-bundle

# Start a multi-worker HTTP server (POST /<handler> and GET /healthz)
cargo run -p wings-vm -- serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080

# Or start a TCP JSON Lines server
cargo run -p wings-vm -- serve --trusted target/session-bundle --workers 2 --tcp 127.0.0.1:9000
```

### 3. Development & Verification Commands

```sh
# Inspect checks selected for staged, unstaged, and untracked changes
python3 scripts/verify_incremental.py --plan

# Run selected checks; reuse successful local results when inputs are unchanged
python3 scripts/verify_incremental.py

# Include committed branch changes relative to main
python3 scripts/verify_incremental.py --base main
```

Routine CI uses the same incremental scheduler. Full dual-platform, MSRV, and AOT checks run manually through `release.yml` before publishing; paired BEAM benchmarks remain a separate manual workflow. See [Evaluation](docs/evaluation.md) for scope and cache rules.

## Documentation

中文读者请参阅 **[简体中文 README](README.zh-CN.md)** 及 `docs/zh/` 目录下的完整中文文档。

| Document | 中文文档 | Summary |
|---|---|---|
| [Product Positioning](docs/product.md) | [产品定位](docs/zh/product.md) | Performance & memory targets, target workloads, and trade-offs vs. BEAM / Tokio / Wasmtime |
| [Architecture](docs/architecture.md) | [架构设计](docs/zh/architecture.md) | 10-crate workspace isolation, Cranelift AOT pipeline, managed C ABI, and precise GC |
| [Language Design](docs/language.md) | [语言设计](docs/zh/language.md) | `wings-lang` syntax, immutable value types, async messaging, timers, and monitors |
| [Runtime](docs/runtime.md) | [运行时](docs/zh/runtime.md) | Microprocess layout, stack pooling, lock-free mailboxes, M:N preemption, and 3-level quotas |
| [Evaluation & Acceptance](docs/evaluation.md) | [评测与验收](docs/zh/evaluation.md) | Paired BEAM benchmarks, current macOS AArch64 measurements, and optimization discipline |
| [Risks & Roadmap](docs/roadmap.md) | [风险与里程碑](docs/zh/roadmap.md) | `0.0.x` evolution policy, technical slices 1–7, known risks, and M1–M5 milestones |
| [Crate Publishing](docs/publishing.md) | [包发布](docs/zh/publishing.md) | `Apache-2.0` license, topological crates.io release order, and release history |

Before contributing code or documentation, please review [AGENTS.md](AGENTS.md).
