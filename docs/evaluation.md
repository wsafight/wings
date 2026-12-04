# Evaluation & Acceptance

**English** | [简体中文](zh/evaluation.md) · [Back to Overview](../README.md) · [Product Positioning](product.md) · [Runtime](runtime.md) · [Risks & Roadmap](roadmap.md)

Wings aims to **achieve both higher sustained throughput and lower whole-machine memory footprint than BEAM under identical stateful workloads**. Functional correctness does not imply benchmark completion; every claim must report workload parameters, host environment, and tail-latency bounds.

## Reference Workloads & Correctness Suites

The repository maintains semantically equivalent Wings and Erlang/OTP workloads under `scripts/` and `crates/wings-vm/examples/`:

1. **State & Protocol Equivalence**: Covers single/multi-actor counters, legal two-sender interleavings, 64 KiB `bytes` TCP framing & pipelining (`verify_tcp_bytes.py`), concurrent request cancellation, divide-by-zero faults, and out-of-process supervision soak tests (`verify_recovery_soak.py`, `verify_failure_soak.py`).
2. **Scheduled Open-Loop Throughput & Service Latency (`measure_open_loop.py`)**:
   - Uses a fixed-schedule open-loop generator (preventing closed-loop clients from masking queueing delay), reporting end-to-end latency (`observed - planned`), true service latency (`observed - sent`), and generator schedule slip alongside `mailbox_full` rejections, timeouts, and process-tree memory samples.
   - Evaluates `mixed` (sparse active sessions) and `hot-queue` (single-recipient high contention) across 5 alternating paired runs (30s warmup + 60s measurement each).
3. **Preemptive Fairness & Heartbeat Tail Latency (`measure_fairness.py`)**: Injects bursty lightweight heartbeat requests alongside compute-saturated actors, verifying p99 / p999 heartbeat latency, zero timeouts, and full resource reclamation.
4. **Bounded Fault Injection**: Runs real system-allocator `null` injection (`verify_allocation_failures.py`) and infinite-loop atomic yield regressions (`verify_atomic_progress.py`) inside isolated child processes bounded by `RLIMIT_CPU`, wall-clock timeouts, and disabled core dumps.

## Current Measured Status (Dual-Platform Paired CI & CPU-Quota Runs)

Automated paired runs in `.github/workflows/benchmark.yml` compare Wings and Erlang/OTP 28 across `hot-queue`, `sparse-256` (10,000 actors), `mixed-4k` (1,000 actors), and `fairness` (101 actors) on both **Linux x86-64 under `cgroup v2` hard CPU quotas (`cpu.max = 20000 10000`, `cpu.max.burst = 0`, 3s warmup / 5s sample × 3 alternating pairs)** and **macOS AArch64 (`macos-15`, 5s warmup / 5s sample × 3 alternating pairs)**:

- **Linux x86-64 (`cgroup v2` 2.0-vCPU Hard Quota, OTP 28)**:
  - **Open-Loop Suites**: Wings passes 3/3 clean runs with zero rejections/timeouts across `hot-queue` (`10,000` on-time RPS, median service p99 `~18.7 µs` vs. BEAM `~7.0 µs`, peak PSS `~31.3 MB` vs. `~71.8 MB`), `sparse-256` (`1,000` RPS, 10,000 actors, service p99 `~25.0 µs` vs. `~7.3 µs`, PSS `~56.6 MB` vs. `~97.5 MB`), and `mixed-4k` (`1,000` RPS, 1,000 actors, service p99 `~11.8 µs` vs. `~9.7 µs`, PSS `~31.9 MB` vs. `~65.7 MB`).
  - **Preemptive Fairness**: Wings passes 3/3 clean runs with zero rejections/timeouts, `~12.6×` higher CPU completion rate (`~879.0/s` vs. BEAM `~70.0/s`), lower median heartbeat p99 (`~492 µs` vs. BEAM `~598 µs`), and `~3.0×` lower PSS (`~20.8 MB` vs. `~61.6 MB`).
- **macOS AArch64 (Local Apple Silicon, OTP 29 & `macos-15` CI)**:
  - Passes all four paired suites (3s warmup / 5s sample × 3 pairs on local Apple Silicon, OTP 29) with `1.7×–2.7×` lower physical footprint than BEAM across `hot-queue` (`~27.3 MB` vs. `~71.8 MB`, median service p99 `~25.5 µs` vs. `~19.2 µs`), `sparse-256` (`~64.2 MB` vs. `~109.5 MB`, service p99 `~47.2 µs` vs. `~33.5 µs`), `mixed-4k` (`~40.1 MB` vs. `~76.9 MB`, service p99 `~28.4 µs` vs. `~26.5 µs`), and `fairness` (`~24.4 MB` vs. `~65.0 MB`, `~19.2×` higher CPU completion rate `~1,350.8/s` vs. `~70.4/s`, lower heartbeat p99 `~390 µs` vs. `~542 µs`). Earlier 30s/60s 5-pair bare-metal Apple Silicon runs similarly passed 5/5 fairness runs.
- **Remaining Boundaries & Caveats**:
  - While Wings outperforms BEAM on physical memory (`1.7×–3.0×` lower across all four suites), compute throughput (`12.6×–19.2×` higher in `fairness`), and preemptive heartbeat p99, single-actor and sparse short-message service p99 on Linux `cgroup v2` (`~18.7 µs` in `hot-queue` vs. BEAM `~7.0 µs`; `~25.0 µs` in `sparse-256` vs. `~7.3 µs`) still remains ~`2.7×–3.4×` higher than BEAM's in-process reduction loop (though well under the `< 100 µs` gate, and `mixed-4k` is nearly tied at `~11.8 µs` vs. `~9.7 µs`).
  - Manual benchmark CI uses bounded 3–5s windows (`WINGS_BENCH_WINDOW`) on shared cloud VMs; routine `ci.yml` runs incremental correctness checks only. `.github/workflows/benchmark.yml` is manual-only; default 30s warmup + 60s sample × 5-pair scripts remain available for dedicated bare-metal sign-off.
  - `WingsAllocator` and `native_memory_ledger` report exact Rust heap requested/usable/fragmentation bytes alongside OS PSS/physical footprint, while OS dynamic-loader (`dyld`/`ld.so`) internal metadata outside the Rust allocator is observed at whole-process granularity.

## Optimization Discipline

Aggressive throughput or memory optimizations (superblock check coalescing, fiber reuse, lock-free mailbox batching, buffer pooling, compact object layouts, or future generational/compacting GC) must follow three rules:

1. **Never Trade Away Safety Boundaries**: Mandatory safepoints, native stack bounds checks, and 3-level resource admission must never be disabled to inflate benchmark numbers.
2. **Attribute Before Changing**: Optional `--observe-locks` reports scheduler mutex wait/hold by phase, worker-thread CPU, and FastSlot/mailbox spin contention (contended acquisitions, failed attempts, yields, and wait time), with configurable power-of-two timing sampling (`SchedulerConfig::lock_statistics_sample_stride`) to keep timing overhead bounded. It preserves direct and batch fast paths. Treat observed runs as diagnostic evidence only, not performance acceptance.
3. **Paired A/B Validation & Decisive Rollback**: Evaluate each candidate across 5 alternating paired runs measuring throughput, p99/p999, rejections, and platform memory (Linux RSS/PSS, macOS RSS/physical footprint); revert any change that adds complexity without durable gains.

## Incremental Development Checks

`python3 scripts/verify_incremental.py` selects checks for staged, unstaged, deleted, renamed, and untracked files. `--base <ref>` also includes committed changes since the merge-base; an invalid base fails rather than silently skipping changes. `--plan` prints the task graph, `--all` selects all incremental checks, and `--no-cache` forces fresh execution. None of these options runs release or performance acceptance.

- Rust changes select the owning crate and transitive workspace dependents using Cargo metadata, then run formatting, dependency isolation, all-target scoped Clippy, and library/binary/integration test harnesses under the existing CPU/wall/core limits. Changed example targets also run their harnesses; other examples are compile-checked, with all-target execution reserved for release. No individual tests within a selected harness are filtered out.
- Changes affecting compilation or execution add a bounded counter/session AOT smoke check, including TCP/HTTP serving and recovery. Shared build steps run once, with Cargo incremental artifacts reused. The full AOT suite stays in release verification.
- Script/workflow changes run Python regression tests; documentation/site changes build the website. Unknown paths conservatively expand to every incremental check. Tasks run serially, and a local lock prevents overlapping scheduler runs.
- Successful local task evidence is keyed by relevant file contents, deletions, file modes, dependencies, runner scripts, lockfiles, tool versions, platform, Cargo configuration, and an environment digest. Failed/interrupted tasks are not cached; edits during execution make the run inconclusive. Cache files and reports live under ignored `target/incremental-validation/` and are local convenience evidence, not trusted release attestations.
- Routine pull requests and pushes to `main` run the same scheduler on Linux with `--no-cache`. The `incremental` check replaces daily full native/MSRV/site jobs. Pages publishing remains separate. Full dual-platform, MSRV, doctest, and AOT verification is manual through `.github/workflows/release.yml` before publishing; BEAM comparisons are manual through `benchmark.yml`. Incremental success never means release or performance acceptance.

## Pre-Release Verification Commands

```sh
# 1. Formatting, lints, and workspace unit/integration tests
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# 2. Resource-bounded workspace test runner
python3 scripts/verify_workspace.py --output target/workspace-validation/debug

# 3. Full end-to-end native AOT verification (Debug & Release)
cargo build --locked -p wings-compile -p wings-vm --bins --examples
python3 scripts/verify_scalar_aot.py

cargo build --release --locked -p wings-compile -p wings-vm --bins --examples
WINGS_PROFILE=release python3 scripts/verify_scalar_aot.py
```
