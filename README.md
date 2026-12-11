# Wings VM

**English** | [简体中文](README.zh-CN.md) · [Website & Docs](https://wsafight.github.io/wings/) · [crates.io](https://crates.io/crates/wings-vm)

A managed AOT microprocess virtual machine for high-concurrency stateful applications.

Wings implements its runtime in Rust and compiles `wings-lang` business logic ahead-of-time (AOT) into managed native machine code via LLVM. Its goal is to **deliver higher sustained throughput and lower memory footprint than BEAM under identical stateful workloads**, while preserving message isolation, preemptive fairness, hierarchical resource quotas, and fault recovery.

- **Throughput Goal**: Achieve higher sustained throughput under identical CPU quotas and tail-latency (p99 / p999) constraints.
- **Memory Goal**: Lower total machine memory footprint and raise single-node process density under identical session state, mailbox depth, and active ratios.
- **Primary Platforms**: **macOS AArch64 (Apple Silicon)** and **Linux x86-64**.

> [!IMPORTANT]
> **Early-Stage Notice (`0.0.x`)**: Wings is under rapid early iteration with **no backward-compatibility guarantees**. Language syntax, the managed C ABI, artifact manifests (`manifest.json` / `bundle.json`), CLI flags, and Rust APIs may change with breaking updates—always recompile `.wings` sources after upgrading.

## Current Capabilities

- **Language & Frontend (`wings-lang`)**: Supports `actor`, immutable `struct` and algebraic `enum` types, top-level `fn` / `pub fn`, cross-file `pub` / `import` modules, multiple `state` bindings, `int` / `bool` / `()` / generic immutable `[T]` (with `[int]` across actor boundaries) / `bytes` / `str`, non-null `pid<Actor>` and nullable `T?` (`if let`, `??`), typed `Reply<T>` / `ExitReason`, diverging `fail`, `if / else`, exhaustive nested `match`, `while` and `for` loops, bounded direct and mutual recursion within managed stack frames, and a lightweight `wings-lsp` language server (diagnostics, hover, goto-definition, references, document symbols, rename, completion).
- **Actor Messaging & Fault Tolerance**: Supports `spawn(Actor)`, one-way messaging (`!` / `.tell`), non-blocking requests with timeout callbacks (`.ask(..., timeout: ..., then: ...)`), delayed self-timers (`send_after`), and lifecycle exit notifications (`monitor`).
- **Compiler & Runtime**: Precise CFG-based GC root liveness analysis, per-process chunked bitmap mark-sweep GC with inline single-buffer storage (`BufferStorage::One`), O(1) `slot + generation` capability addressing (`Slot <= 64 B`) over lazily segmented process tables and `SlotPool`, pooled reusable coroutine stacks with zero-stack direct spawn, reclaimable chunked-list cache-line-partitioned lock-free fast mailboxes (`SharedMailboxInner <= 384 B`, 64 B `Envelope`), multi-worker preemptive `Scheduler` with zero-alloc intrusive ready lists, three-level (`VM -> Tenant -> Process`, 128 B `AccountNode`) resource admission, and zero-RMW global Rust allocator + OS process memory accounting (`WingsAllocator` / `native_memory_ledger`).
- **Bundling & Network Serving**: Multi-actor bundling via `wings-compile build-app`, and event-driven non-blocking `Reactor` serving (native `kqueue`/`epoll` + slab connection indexing + reply wakeup pipe + `Condvar` graceful drain) via `wings-vm serve` over `stdio`, `--tcp` (JSON Lines), and `--http` (JSON-RPC + `GET /healthz`, `/metrics`, `/faults`).
- **Paired BEAM Benchmarks & Known Boundaries**: The manual workflow runs `hot-queue`, `sparse-256` (10,000 actors), `mixed-4k`, and `fairness` on Linux x86-64 under a hard 2-vCPU quota and on macOS Arm64. See [Evaluation & Acceptance](docs/evaluation.md) for the latest CI results, methodology, and bare-metal sign-off. OS loader metadata outside the Rust allocator is measured at process scope; declarative supervision trees and parameterized `spawn` remain on the [roadmap](docs/roadmap.md).

## Quick Start

Prerequisites: Rust `1.85+`, LLVM `23.1` development files, and a C++17 compiler for the emitter shim (`CXX` is respected). `llvm-config` must be on `PATH`, or set `LLVM_SYS_231_PREFIX` to the LLVM installation prefix. macOS can use `brew install llvm`; Linux packages are available from `apt.llvm.org` for LLVM 23. Only the compiler links LLVM; generated `program.o` artifacts require neither LLVM nor a system linker at build or load time.

Install the CLI toolchain directly from crates.io:

```sh
cargo install wings-compile wings-vm wings-lsp --version 0.0.4 --locked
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

`serve` also accepts `--actors <1..=2097152>` (default `256`), `--messages <1..=16384>`, and `--requests <1..=16384>` to size the scheduler actor slot table, the entry actor's message quota (its mailbox bound), and in-flight request table. `--entry-instances <1..=workers>` (and `<= --actors`) binds each network shard to its own entry actor instance for multi-worker scaling; instances have independent `state`, so use it only for stateless or shardable handlers.

### 3. Development & Verification Commands

```sh
# Inspect checks selected for staged, unstaged, and untracked changes
python3 scripts/verify_incremental.py --plan

# Run selected checks; reuse successful local results when inputs are unchanged
python3 scripts/verify_incremental.py

# Include committed branch changes relative to main
python3 scripts/verify_incremental.py --base main
```

Routine CI uses the same incremental scheduler. Full dual-platform, MSRV, and release verification, including bounded end-to-end AOT smoke, runs manually through `release.yml` before publishing; paired BEAM benchmarks remain a separate manual workflow. See [Evaluation](docs/evaluation.md) for scope and cache rules.

## Documentation

中文读者请参阅 **[简体中文 README](README.zh-CN.md)** 及 `docs/zh/` 目录下的完整中文文档。

| Document | 中文文档 | Summary |
|---|---|---|
| [Product Positioning](docs/product.md) | [产品定位](docs/zh/product.md) | Performance & memory targets, target workloads, and trade-offs vs. BEAM / Tokio / Wasmtime |
| [Architecture](docs/architecture.md) | [架构设计](docs/zh/architecture.md) | 11-crate workspace isolation, LLVM AOT pipeline, managed C ABI, and precise GC |
| [Language Design](docs/language.md) | [语言设计](docs/zh/language.md) | `wings-lang` syntax, immutable value types, async messaging, timers, and monitors |
| [Runtime](docs/runtime.md) | [运行时](docs/zh/runtime.md) | Microprocess layout, stack pooling, lock-free mailboxes, M:N preemption, and 3-level quotas |
| [Evaluation & Acceptance](docs/evaluation.md) | [评测与验收](docs/zh/evaluation.md) | Paired BEAM benchmarks, dual-platform CI results, and optimization discipline |
| [Risks & Roadmap](docs/roadmap.md) | [风险与里程碑](docs/zh/roadmap.md) | `0.0.x` evolution policy, technical slices 1–7, known risks, and M1–M5 milestones |
| [Crate Publishing](docs/publishing.md) | [包发布](docs/zh/publishing.md) | `Apache-2.0` license, topological crates.io release order, and release history |

Before contributing code or documentation, please review [AGENTS.md](AGENTS.md).
