# Risks & Roadmap

**English** | [简体中文](zh/roadmap.md) · [Back to Overview](../README.md) · [Product Positioning](product.md) · [Architecture](architecture.md) · [Evaluation](evaluation.md)

## Evolution Policy

Wings is in its `0.0.x` early stage with **zero legacy compatibility baggage**: language syntax, built-ins, IR instructions, the managed C ABI, artifact manifests, and Rust APIs may undergo direct breaking changes to converge rapidly on architectural clarity and performance targets. During `0.0.x`, `SCALAR_ABI_VERSION` is incremented strictly as an internal mismatch guard for compiled artifacts; formal managed C ABI stabilization and resetting the ABI version to `v1` are deferred to `0.1.0`.

## MVP Technical Slices (1–7)

Engineering progresses sequentially across seven slices; slices 1–6 form a feature-complete developer preview, while slice 7 closes the formal dual-platform performance and memory MVP gate:

| # | Technical Slice | Core Acceptance Criteria | Status |
|---|---|---|---|
| 1 | Same-Thread Live-Stack Yield & Resume | Suspend/resume at mandatory checkpoints preserving native stack & live values; cancel/drop without cross-ABI unwinding | Completed |
| 2 | Managed Execution & Language Core | Precise CFG shadow stack, native stack-limit checks, branches/loops/bounded recursion, dual-platform wakeups | Completed |
| 3 | Multi-Actor & Bounded Mailboxes | `spawn`, one-way casts, async `ask` replies & timeouts, per-sender FIFO, explicit quota backpressure (`resource_exhausted`) | Completed |
| 4 | Rich Values, GC & 3-Level Ledger | `str`/`bytes`/`[int]`/named `struct`, nullable `pid<Actor>`, chunked precise GC, 3-level reservation + `WingsAllocator` & OS footprint ledger | Completed (W^X in-memory object loader; OS process-level memory accounting retained) |
| 5 | Fair Preemption & Network Serving | M:N preemptive scheduler, `send_after` timers, `wings-vm serve` (`stdio`/`--tcp`/`--http`) | Completed |
| 6 | Fault Isolation, Monitors & Supervision | Uncommitted state rollback on fault, `monitor` down notifications, bounded host restart intensity, exit snapshots | Completed |
| 7 | Dual-Platform Workload & Performance Gate | Beat/match BEAM simultaneously on sustained throughput and whole-machine memory under hard CPU quotas on macOS ARM64 & Linux x86-64 | **Completed in Paired CI** (30s/60s bare-metal soak & hot-queue sub-10µs tuning ongoing) |

Deferred beyond MVP: hot code swapping, transparent hibernation compaction, multi-node distributed clustering, untrusted native plugin sandboxes, and full IDE refactoring suites.

## Key Risks & Mitigations

1. **Shared Cloud Runner Jitter & Bare-Metal Soak Coverage**: Lock-free epoch `FastSlot`, flat heap pools, FBIP in-place `Bytes` updates, register-passed ABI args, batch `DirectBatchContext` reuse, and ARM64 Dekker wake pairing brought `hot-queue` service p99 down to `~4.0 µs` on Linux `cgroup v2` (vs. BEAM `~5.7 µs`, `mixed-4k` `~3.6 µs` vs. `~5.4 µs`) and `~5.4 µs` on local Apple Silicon (vs. BEAM `~14.5 µs`), closing the previous macOS bare-metal hot-queue gap. Shared virtualized `macos-15` cloud runners (3 vCPUs) still exhibit hypervisor jitter, so extended 30s/60s 5-pair bare-metal soak runs remain the authoritative latency sign-off.
2. **Dynamic Loader Metadata Outside Global Allocator**: Managed heaps, stack pools, mailboxes, Mach-O/ELF image spans, and global Rust heap allocations/fragmentation (`WingsAllocator`) are tracked explicitly, while OS dynamic-loader (`dyld`/`ld.so`) internal metadata is audited alongside OS process-tree RSS / physical footprint / PSS (`native_memory_ledger`).
3. **Domain Language Adoption Cost**: `wings-lang` does not transparently embed arbitrary Rust crates. We mitigate adoption friction with expressive v2 syntax, zero-compiler-bloat `wings-lsp` tooling, and turnkey `--http` / `--tcp` JSON-RPC serving.

## Post-MVP Milestones (M1–M5)

- **M1–M2**: Multi-file `pub`/`import` modules, top-level `fn`/`pub fn`, algebraic `enum`, nested `match` patterns, nullable `T?`, typed `Reply<T>`/`ExitReason`, and actor-local generic `[T]` lists are implemented; next up are language-level declarative supervision specs, parameterized `spawn`, cross-actor non-`[int]` list serialization, and extended 30s/60s bare-metal soak campaigns.
- **M3**: Million-actor scale. Done: 21-bit actor capability slots (up to `2,097,152` actors per scheduler) with lazily segmented `Slot` / `FastSlot` / `SlotPool` tables (`--actors` exposed in `wings-vm serve`), and `1,000,000` idle actors measured locally; per-actor control blocks slimmed (`FastSlot` packed to 16 B, `SharedMailboxInner` to `<= 384 B`, `ActorExecState` owner/`u8`, unpadded process `AccountNode`, heap-free actors skipping `AotHeap`, managed heaps starting at `min(capacity, 2)` slots with incremental `ShadowRoots`/`incoming` charging and idle refund); reclaimable chunked-list MPSC mailboxes with a single recyclable `spare_chunk` (freeing and refunding burst chunks as they drain and releasing idle spares alongside the execution snapshot); explicit `ActorSpawnPolicy` (`SchedulerHandle::set_actor_policy`) and bounded child defaults for language `spawn`; `max_timers`/`max_monitors` scheduler configuration; O(1) request shard counts with deadline-indexed expiry and exact early-removal; and gate-free two-step spawn/drop admission. Next: structural slimming of `AotHeap`/`RecordHeap`/`ShadowRoots` toward the `288 B` heap-actor target and a paired `million-idle` BEAM benchmark.
- **M4**: Pilot production observability metrics and diagnostic tooling on real AI agent orchestration or session-gateway workloads.
- **M5+**: Independently evaluate idle-boundary static code reload, bounded external I/O pools, Linux AArch64 support, and isolated out-of-process extension pools.
