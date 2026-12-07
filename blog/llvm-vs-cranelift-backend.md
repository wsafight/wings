---
title: "Why Wings Moved Its AOT Backend from Cranelift to LLVM"
date: "2026-12-07"
summary: "Motivation, breakage, and measured results of migrating the Wings AOT backend from Cranelift to LLVM 23: exact PEI frame feedback, unwind-section loader fixes, safepoint atomics, and 1.6-2x latency improvements in paired BEAM benchmarks."
---

# Why Wings Moved Its AOT Backend from Cranelift to LLVM

*2026-12-07 · Backend engineering notes*

Wings `0.0.x` started with a Cranelift-based AOT backend: fast to compile, small dependency surface, and a good fit for a young project that mostly needed correct, predictable machine code rather than peak optimization. With the LLVM migration merged on `feat/llvm-backend`, this post records what motivated the switch, what actually broke, and what the paired BEAM benchmarks measured afterwards.

## What the backend must guarantee

The managed runtime has hard requirements that not every compiler pipeline respects out of the box:

- **Exact compile-time stack accounting.** Managed actors run on small pooled coroutine stacks. The compiler emits an exact frame-size probe at every entry point, and the VM rejects work that cannot fit. Cranelift exposed final frame sizes directly; LLVM only knows them after prologue/epilogue insertion (PEI).
- **Preemption safepoints.** Handlers poll a cross-thread control word at superblock entries and call sites. An optimizer that treats that poll as an ordinary load may hoist it out of loops and silently disable preemption.
- **No unwinding.** Rust panics must never cross the managed C ABI, so unwind tables are dead weight — but the object the VM's W^X loader receives must not contain section kinds it does not understand.
- **Tail calls.** Bounded direct and mutual recursion inside managed frames relies on guaranteed tail-call elimination, not best-effort optimization.

## Why migrate at all

Cranelift served the project well, but three pressures built up:

1. **Codegen quality.** Cranelift intentionally performs only lightweight optimization. For interpreter-adjacent workloads this matters little; for in-handler arithmetic, shadow-stack bookkeeping, and budget accounting it leaves measurable performance on the table.
2. **Optimization ordering.** Wings already performs IR-level inlining, constant folding, and scalar replacement of aggregates. Feeding that optimized IR into a second powerful optimizer compounds the benefit; feeding it into a minimal one does not.
3. **Ecosystem leverage.** LLVM's target matrix, object emission, and diagnostic infrastructure are battle-tested in exactly the ways a custom W^X loader stresses: relocation variety, section layout, PIC correctness on both ELF x86-64 and Mach-O AArch64.

The cost is real too: LLVM is a large external toolchain dependency (pinned to LLVM 23.x, installed per-platform by `scripts/install_llvm.sh`), and compile times for a single actor module are longer. At the current module sizes — kilobytes of object code per actor — the compile-time cost is noise compared to the runtime win.

## What actually broke

The migration was not a recompile-and-go exercise. Three concrete problems surfaced, each worth documenting:

**Frame sizes are only known after PEI.** Cranelift reports final frame sizes before emission; LLVM computes them during register allocation and prologue insertion. The backend now compiles each module, reads the `warn-stack-size` diagnostic stream — structured per-function frame sizes captured through a diagnostic handler in a small C++ emission shim — and then recompiles with those measured values baked into the stack probes and direct-path summaries. The loop iterates until the function set and frame measurements stabilize (at most 12 passes, erroring otherwise). Because LLVM inlines aggressively by default, all managed functions carry `noinline` and inlining remains an explicit IR-level decision; leaf handlers that exceed the 4 KiB inline margin are rejected and rebuilt through the wrapper-plus-body path.

**`SHT_X86_64_UNWIND` broke module loading on Linux.** The first Linux benchmark run failed immediately with `unsupported object section kind: Elf(1879048193)` — LLVM emits `.eh_frame` by default where Cranelift emitted nothing, and the loader's conservative section whitelist rejected it. Since unwind tables are semantically dead in this runtime, the loader now skips them explicitly, and the emitter strips the `uwtable` attribute where the target honors it (Mach-O compact unwind is emitted unconditionally at the MC layer and was always ignored as `Unknown`).

**Safepoint polls must survive `O3`.** Control-word polls are emitted as monotonic atomic loads. LLVM may not treat atomics as loop-invariant or eliminate them as dead, so preemption and cancellation survive the full optimization pipeline.

## Measured results

Paired BEAM benchmarks on Linux x86-64 under a cgroup v2 hard 2-vCPU quota, LLVM backend vs. the previous Cranelift backend (same runners, same windows, `workflow_dispatch` A/B):

| Workload | Metric | LLVM | Cranelift | Improvement |
|---|---|---|---|---|
| hot-queue | service p99 | 2.8 µs | 4.9 µs | 1.74× |
| sparse-256 (10k actors) | service p99 | 3.5 µs | 7.0 µs | 2.01× |
| mixed-4k | service p99 | 4.4 µs | 7.0 µs | 1.60× |
| fairness | CPU completions | 3157/s | 1515/s | 2.08× |
| fairness | heartbeat p99 | 0.16 ms | 0.37 ms | 2.3× |
| hot-queue | memory footprint | 19.4 MB | 27.8 MB | −30% |

All four dual gates passed with 3/3 clean runs on both backends; sparse/mixed memory footprints stayed within ±4%. The latency and throughput deltas are large enough to be unambiguous even on shared virtualized CI runners.

## Verdict

The migration is worth it. LLVM costs a heavier toolchain dependency and a more elaborate compile-time feedback loop, and in return buys roughly 1.6–2× lower service latency, double the compute throughput, and somewhat lower memory footprint on the same workloads. The interesting engineering was never "swap one emitter for another" — it was preserving exact stack accounting, preemption semantics, and loader invariants across an optimizer that is far more aggressive than the one it replaces.

The Cranelift backend is gone entirely, in line with the project's zero-backward-compatibility policy: there is no feature flag, no dual-track emission path, and no transitional shim.
