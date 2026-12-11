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

Automated paired runs in `.github/workflows/benchmark.yml` compare Wings and Erlang/OTP across `hot-queue`, `sparse-256` (10,000 actors), `mixed-4k` (1,000 actors), and `fairness` (101 actors) on both **Linux x86-64 (`ubuntu-24.04`, `cgroup v2` hard CPU quota `cpu.max = 20000 10000`, `cpu.max.burst = 0`, Erlang/OTP 28)** and **macOS AArch64 (`macos-15`, Erlang/OTP 29)**, using 3s warmup / 5s sample × 3 alternating pairs per case.

### Latest Remote CI Snapshot (Linux: run `#48770397166`, commit `a4888a7`, 5 pairs; macOS: run `#48801534350`, commit `45dbfa1`, 5 pairs)

All memory values below use binary mebibytes (`MiB`, `1024²` bytes). Process-tree memory (`PSS` on Linux, `physical footprint` on macOS) includes the Python benchmark driver (~19 MiB baseline); standalone VM numbers come from `WingsAllocator` peak usable heap and `native_memory_ledger` OS footprint.

#### Linux x86-64 (`ubuntu-24.04`, `cgroup v2` 2.0-vCPU Hard Quota, OTP 28)

| Workload | Scope | Throughput / CPU Rate (Wings vs. BEAM) | Latency p50 / p99 (Wings vs. BEAM) | Process-Tree Peak PSS (Wings vs. BEAM) | Wings VM Heap / OS | Gate (Clean Runs) |
|---|---|---|---|---|---|---|
| `hot-queue` | 1 hot actor, 10,000 RPS | `10,000.0/s` vs. `10,000.0/s` | `2.12 µs / 4.39 µs` vs. `1.70 µs / 9.73 µs` | `16.82 MiB` vs. `59.14 MiB` (`0.28×`) | `0.89 MiB` / `2.42 MiB` | Pass (`5/5` vs. `5/5`) |
| `sparse-256` | 10,000 actors, 1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `2.79 µs / 6.34 µs` vs. `3.30 µs / 9.50 µs` | `41.11 MiB` vs. `96.68 MiB` (`0.43×`) | `21.39 MiB` / `23.27 MiB` | Pass (`5/5` vs. `5/5`) |
| `mixed-4k` | 1,000 actors, 1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `3.20 µs / 6.40 µs` vs. `3.48 µs / 10.27 µs` | `24.50 MiB` vs. `66.50 MiB` (`0.37×`) | `6.03 MiB` / `4.31 MiB` | Pass (`5/5` vs. `5/5`) |
| `fairness` | 101 actors, CPU saturation + heartbeat | `2,206.6/s` vs. `61.2/s` (`36.1×`) | `108.26 µs / 250.16 µs` vs. `253.90 µs / 640.38 µs` | `20.19 MiB` vs. `60.26 MiB` (`0.33×`) | `0.51 MiB` / `2.18 MiB` | Pass (`5/5` vs. `5/5`) |

#### macOS AArch64 (`macos-15` Shared Cloud VM Runner, OTP 29)

| Workload | Scope | Throughput / CPU Rate (Wings vs. BEAM) | Latency p50 / p99 (Wings vs. BEAM) | Process-Tree Peak Footprint (Wings vs. BEAM) | Wings VM Heap / OS | Gate (Clean Runs) |
|---|---|---|---|---|---|---|
| `hot-queue` | 1 hot actor, 10,000 RPS | `10,000.0/s` vs. `9,954.2/s` | `2.71 µs / 1,263.0 µs` vs. `2.67 µs / 5,642.1 µs` | `21.42 MiB` vs. `58.16 MiB` (`0.37×`) | `1.02 MiB` / `2.61 MiB` | Fail (`4/5` vs. `0/5`)¹ |
| `sparse-256` | 10,000 actors, 1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `7.21 µs / 1,391.4 µs` vs. `8.92 µs / 106.04 µs` | `38.50 MiB` vs. `91.72 MiB` (`0.42×`) | `21.24 MiB` / `5.95 MiB` | Pass (`5/5` vs. `4/5`) |
| `mixed-4k` | 1,000 actors, 1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `7.88 µs / 1,100.3 µs` vs. `9.38 µs / 69.17 µs` | `24.20 MiB` vs. `60.77 MiB` (`0.40×`) | `6.09 MiB` / `7.38 MiB` | Pass (`5/5` vs. `5/5`) |
| `fairness` | 101 actors, CPU saturation + heartbeat | `1,646.0/s` vs. `45.6/s` (`36.1×`) | `230.21 µs / 6,309.8 µs` vs. `458.71 µs / 9,953.0 µs` | `21.14 MiB` vs. `54.47 MiB` (`0.39×`) | `0.57 MiB` / `1.97 MiB` | Pass (`3/5` vs. `5/5`) |

¹ `Pass` and `Fail` follow the gate's count of clean runs (at least 3 of 5 for each runtime). On the shared 3-vCPU virtualized `macos-15` runner, host scheduling jitter dominates the p99 column: Wings' p50 is at or below BEAM's in every case, but its p99 sits near 1.1 to 1.4 ms in `sparse-256` and `mixed-4k` where BEAM's is 69 to 106 µs, and in `hot-queue` BEAM was refused 1,243 times with no clean run while Wings was refused 7 times (`fairness` Wings: 392 refusals, 3 clean runs). Treat the macOS p99 and refusal counts as a statement about the runner, not about either runtime.

### Local Apple Silicon Reference & Remaining Boundaries

- **macOS AArch64 (Local Bare-Metal Apple Silicon, OTP 29)**:
  - Paired runs (3s warmup / 5s sample × 3 pairs, 3/3 clean runs) pass across `hot-queue` (service p99 `~5.4 µs` vs. `~14.5 µs`), `sparse-256` (`~7.9 µs` vs. `~19.0 µs`), `mixed-4k` (`~11.8 µs` vs. `~20.6 µs`), and `fairness` (CPU completion rate `~1,079.6/s` vs. `~68.2/s`, heartbeat p99 `~218 µs` vs. `~445 µs`). Standalone Apple Silicon VM memory measures `~20.1 MB` peak usable heap / `~6.0 MB` OS physical footprint on `sparse-256` (10,000 actors) and `~5.9 MB` peak usable heap on `mixed-4k`.
- **Scrape Cost & In-Flight `.ask` Probes (local Apple M3 Pro, release, single bounded runs)**:
  - `scheduler_metrics` (1,000 to 1,000,000 idle actors plus one closed-loop request stream, 3 s with and 3 s without a 1 kHz `metrics()` scraper): scrape p50 `~1.5 µs`, request service p99 `~23 µs` in both windows. The once-per-second exact mailbox scan took up to `~94 ms` at 1,000,000 actors, on the scraper thread only.
  - `scheduler_asks` (`examples/ask-load.wings`, 2,000 asks pending across 10 owners and their children): immediate replies complete at `~606k asks/s`, delayed replies reach `1,819` pending asks at the sampled peak, and `5 ms` timeouts all report `Timeout` (the drain takes `~8.7 s` because children still run the already-queued work). These runs do not measure per-ask latency or timeout lag; there is no stage timestamp for them yet.
  - `scheduler_asks` now drives up to 16,000 pending asks (the request table holds 16,384): all 16,000 complete in each scenario, with up to `5,809` asks pending at once in the delayed-reply case. The earlier 2,047 per-account ceiling is gone (see `docs/runtime.md`).
- **Remaining Boundaries & Caveats**:
  - Wings is still in `0.0.x` pre-release evolution; current benchmark numbers reflect the four micro-workloads above under bounded 3–5s windows (`WINGS_BENCH_WINDOW`) rather than a final release sign-off.
  - Under the Linux hard quota, `hot-queue` millisecond maxima are largely CPU-quota throttling. In a 10 s warmup + 30 s sample run (5 repetitions), Wings was throttled in 28 to 47 of about 4,140 cgroup periods (BEAM: 1 to 3) and its maxima were 1.3 to 2.8 ms against BEAM's 0.4 to 1.4 ms. With the cgroup's throttle counters read every 10 ms (`cpu_throttle` and `slowest_vs_throttle` in the report), 42 of the 50 slowest Wings replies (84%) fell in a 10 ms interval with throttling, against 1.4% of ordinary replies (every 50th; 415 of 30,000). Execution slices (maxima 1.4 to 28 µs) and GC pauses (zero) are ruled out. The cgroup also holds the load generator and the measuring Python process, and a reading interval says the quota was exhausted somewhere in it, not which thread stopped, so this does not show the runtime itself was throttled; it shows the slow replies coincide with the quota being hit. The `sparse-256` and `mixed-4k` maxima (150 to 390 µs) do not: 2% and 0% of their slowest replies fall in a throttled interval, and what causes them is not known. Wings runs more threads than BEAM inside the same 2 vCPU quota in `hot-queue`; that is a plausible reason for the difference in throttling, not a measured one.
  - Manual benchmark CI uses bounded 3–5s windows (`WINGS_BENCH_WINDOW`) on shared cloud VMs; shared virtualized `macos-15` runners (3 vCPUs) can experience hypervisor scheduling jitter that induces millisecond-scale tail spikes in both Wings and BEAM, so dedicated bare-metal 30s warmup + 60s sample × 5-pair runs remain the authoritative sign-off. Routine `ci.yml` runs incremental correctness checks only, and `.github/workflows/benchmark.yml` is manual-only.
  - `WingsAllocator` and `native_memory_ledger` report exact Rust heap requested/usable/fragmentation bytes alongside OS PSS/physical footprint, while OS dynamic-loader (`dyld`/`ld.so`) internal metadata outside the Rust allocator is observed at whole-process granularity.

## Optimization Discipline

Aggressive throughput or memory optimizations (superblock check coalescing, fiber reuse, lock-free mailbox batching, buffer pooling, compact object layouts, or future generational/compacting GC) must follow three rules:

1. **Never Trade Away Safety Boundaries**: Mandatory safepoints, native stack bounds checks, and 3-level resource admission must never be disabled to inflate benchmark numbers.
2. **Attribute Before Changing**: Optional `--observe-locks` reports scheduler mutex wait/hold by phase, worker-thread CPU, and FastSlot/mailbox spin contention (contended acquisitions, failed attempts, yields, and wait time), with configurable power-of-two timing sampling (`SchedulerConfig::lock_statistics_sample_stride`) to keep timing overhead bounded. It preserves direct and batch fast paths. Treat observed runs as diagnostic evidence only, not performance acceptance.
3. **Paired A/B Validation & Decisive Rollback**: Evaluate each candidate across 5 alternating paired runs measuring throughput, p99/p999, rejections, and platform memory (Linux RSS/PSS, macOS RSS/physical footprint); revert any change that adds complexity without durable gains.

### Tail-Attribution Observer Modes

The open-loop report retains the 50 slowest requests with sequence, actor, admission/observation offsets, pending depth, and previous arrival gap, plus a bounded ordinary sample. Trace-buffer flush intervals are associated with those request lifetimes; overlap means a synchronous flush happened while the request was outstanding, not that the flush caused its latency. `flushes_truncated` and per-request `trace_flush_overlap_count` preserve that limitation.

Additional observers are opt-in so their costs can be A/B tested rather than silently included in acceptance runs:

- `--disable-memory-sampler` skips probe construction, preflight, and memory snapshots. The run reports zero samples and `all_samples_complete: null`; median footprints are `null`, `memory_acceptance_enabled` and `memory_gate_applicable` are `false`, `memory_gate_passed` is `false`, and the combined dual gate cannot pass. This mode is for observer-overhead A/Bs, not memory acceptance. When sampling is enabled, zero or incomplete samples also fail the memory gate. `--disable-fine-throttle-sampler` disables only the roughly 10 ms `cpu.stat` reader; coarse per-second cgroup readings remain when a quota is configured.
- `--thread-schedstat` samples up to 64 child TIDs on Linux and writes bounded full intervals/TID rows to `*.schedstat.json` with a SHA-256 digest. Request association uses whole sampling intervals overlapping the request lifetime. The interval end is read after the procfs reads, while each TID delta spans its own previous-read/current-read pair; boundary skew is therefore possible. It does not provide exact wakeup-to-claim latency or identify which TID executed a particular request; BEAM reports TID totals only because a common clock mapping is not established. Thread truncation, sampler errors, join timeouts, and missing task roots remain explicit in the artifact.
- `--request-trace-targets a,b,c` or `--request-trace-stride N` enables the Wings-only selected-request ring after setup. Labels are the workload's positive request sequence argument and are selected before sending. At most 64 requests retain 24 phase events each (admission/selection, mailbox/ready, pop, slice, reply publication, and driver observation), including slot/generation, recording TID, worker, and CLOCK_MONOTONIC timestamp. `admission` is the send-path selection point after reply-slot and envelope admission, not the earliest driver timestamp. Full events go to `*.request-trace.json` with a SHA-256 digest, while retained slow/ordinary requests receive bounded phase durations; multi-slice metrics explicitly use the first pop/slice start and the final slice end. `requests_truncated` and `events_dropped` expose lost selection or events; `complete` checks only the admission, mailbox-publication, reply-publication, and observation boundaries, not every optional phase. These runs are diagnostic only and cannot prove the paired performance gate.

The manual benchmark workflow exposes the same switches and uploads the JSON reports and bounded detailed artifacts. Schedstat and request-phase boundaries narrow the interval under study; neither turns whole-cgroup throttling or a sampling-interval counter into proof that a particular worker or runtime thread was stopped.

The paired workloads do not isolate the cost of many outstanding actor `.ask` requests; `scheduler_asks` (up to 16,000 pending asks, with lifecycle and timeout-lag histograms) is the only probe for it and is not a paired comparison. Request shards keep O(1) counts and a deadline index, so a scan is no longer a suspect; profile before changing them.

## Incremental Development Checks

`python3 scripts/verify_incremental.py` selects checks for staged, unstaged, deleted, renamed, and untracked files. `--base <ref>` also includes committed changes since the merge-base; an invalid base fails rather than silently skipping changes. `--plan` prints the task graph, `--all` selects all incremental checks, and `--no-cache` forces fresh execution. None of these options runs release or performance acceptance.

- Rust changes select the owning crate and transitive workspace dependents using Cargo metadata, then run formatting, dependency isolation, all-target scoped Clippy, and library/binary/integration test harnesses under the existing CPU/wall/core limits. Changed example targets also run their harnesses; other examples are compile-checked, with all-target execution reserved for release. No individual tests within a selected harness are filtered out.
- Changes affecting compilation or execution add a bounded counter/session AOT smoke check, including TCP/HTTP serving and recovery. Shared build steps run once, with Cargo incremental artifacts reused. The full scalar AOT suite stays out of the per-PR check; it runs in release verification and, since two merged PRs once broke it unnoticed, once a day on `main` in `.github/workflows/nightly.yml` (Linux and macOS, release profile).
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

# 3. Bounded smoke and full end-to-end native AOT verification (Debug & Release)
cargo build --locked -p wings-compile -p wings-vm --bins --examples
python3 scripts/verify_smoke.py --target-dir "$PWD/target"
WINGS_PREBUILT_EXAMPLES=1 python3 scripts/verify_scalar_aot.py

cargo build --release --locked -p wings-compile -p wings-vm --bins --examples
python3 scripts/verify_smoke.py --target-dir "$PWD/target" --profile release
WINGS_PROFILE=release WINGS_PREBUILT_EXAMPLES=1 python3 scripts/verify_scalar_aot.py
```
