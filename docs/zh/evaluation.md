# 评测与验收

[English](../evaluation.md) | **简体中文** · [返回概览](../../README.zh-CN.md) · [产品定位](product.md) · [运行时](runtime.md) · [风险与里程碑](roadmap.md)

Wings 的核心目标是**在相同业务负载下同时取得高于 BEAM 的持续吞吐与低于 BEAM 的整机内存占用**。功能正确不等于性能达标；所有基准结论必须附负载条件、平台环境与尾延迟边界。

## 对照负载与正确性基线

仓库在 `scripts/` 与 `crates/wings-vm/examples/` 中维护与 Erlang/OTP 同语义的可执行对照负载：

1. **状态与消息等价验证**：覆盖单 Actor / 多 Actor 计数器、双发送者合法交错、64 KiB `bytes` TCP 分片/流水线服务（`verify_tcp_bytes.py`），以及并发请求取消、除零故障与独立子进程监督重启等价性（`verify_recovery_soak.py`、`verify_failure_soak.py`）。
2. **计划开环吞吐与服务延迟（`measure_open_loop.py`）**：
   - 采用固定计划时刻发生器（避免闭环客户端掩盖排队延迟），同时报告端到端延迟（`observed - planned`）、真实服务延迟（`observed - sent`）与发生器迟发分布，记录 `mailbox_full` 拒绝、超时及进程树内存采样。
   - 代表场景包含 `mixed`（稀疏活跃会话）与 `hot-queue`（热点收件人高争用队列），每组执行 30s 预热 + 60s 采样 × 5 对独立交替重复。
3. **抢占公平性与心跳尾延迟（`measure_fairness.py`）**：在重度计算 Actor 持续施压的同时注入突发轻量心跳请求，验证受管抢占下的心跳 p99 / p999 尾延迟、零超时与资源完整回收。
4. **受限故障注入**：在 `RLIMIT_CPU` / 墙钟 / 禁 core dump 约束的独立子进程中执行真实系统分配器 `null` 注入（`verify_allocation_failures.py`）与无限循环原子让出进展回归（`verify_atomic_progress.py`）。

## 当前实测状态（双平台配对基准与 `cgroup v2` 硬配额）

`.github/workflows/benchmark.yml` 在 **Linux x86-64（`ubuntu-24.04`，`cgroup v2` 硬 CPU 配额 `cpu.max = 20000 10000`、`cpu.max.burst = 0`，Erlang/OTP 28）** 与 **macOS AArch64（`macos-15`，Erlang/OTP 29）** 上自动化对比 Wings 与 BEAM 的四组工作负载（`hot-queue`、`sparse-256`、`mixed-4k`、`fairness`），每组采用 3s 预热 / 5s 采样 × 3 对交替重复。

### 最新远程 CI 实测快照（Linux：run `#48770397166`，commit `a4888a7`，5 对重复；macOS：run `#48801534350`，commit `45dbfa1`，5 对重复）

下表内存单位均为二进制兆字节（`MiB`，`1024²` 字节）。进程树内存（Linux 为 `PSS`，macOS 为 `physical footprint`）包含约 19 MiB 的 Python 驱动基线；单 VM 指标来自 `WingsAllocator` 峰值可用堆与 `native_memory_ledger` 的 OS 物理占用。

#### Linux x86-64（`ubuntu-24.04`，`cgroup v2` 2.0-vCPU 硬配额，OTP 28）

| 场景 | 规模与负载 | 吞吐 / 计算完成率（Wings vs BEAM） | 延迟 p50 / p99（Wings vs BEAM） | 进程树峰值 PSS（Wings vs BEAM） | Wings 单 VM 堆 / OS | 门禁（洁净轮次） |
|---|---|---|---|---|---|---|
| `hot-queue` | 1 个热点 Actor，10,000 RPS | `10,000.0/s` vs. `10,000.0/s` | `2.12 µs / 4.39 µs` vs. `1.70 µs / 9.73 µs` | `16.82 MiB` vs. `59.14 MiB` (`0.28×`) | `0.89 MiB` / `2.42 MiB` | 通过（`5/5` vs. `5/5`） |
| `sparse-256` | 10,000 个 Actor，1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `2.79 µs / 6.34 µs` vs. `3.30 µs / 9.50 µs` | `41.11 MiB` vs. `96.68 MiB` (`0.43×`) | `21.39 MiB` / `23.27 MiB` | 通过（`5/5` vs. `5/5`） |
| `mixed-4k` | 1,000 个 Actor，1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `3.20 µs / 6.40 µs` vs. `3.48 µs / 10.27 µs` | `24.50 MiB` vs. `66.50 MiB` (`0.37×`) | `6.03 MiB` / `4.31 MiB` | 通过（`5/5` vs. `5/5`） |
| `fairness` | 101 个 Actor，CPU 饱和 + 心跳 | `2,206.6/s` vs. `61.2/s` (`36.1×`) | `108.26 µs / 250.16 µs` vs. `253.90 µs / 640.38 µs` | `20.19 MiB` vs. `60.26 MiB` (`0.33×`) | `0.51 MiB` / `2.18 MiB` | 通过（`5/5` vs. `5/5`） |

#### macOS AArch64（`macos-15` 云端共享虚拟化 Runner，OTP 29）

| 场景 | 规模与负载 | 吞吐 / 计算完成率（Wings vs BEAM） | 延迟 p50 / p99（Wings vs BEAM） | 进程树峰值物理内存（Wings vs BEAM） | Wings 单 VM 堆 / OS | 门禁（洁净轮次） |
|---|---|---|---|---|---|---|
| `hot-queue` | 1 个热点 Actor，10,000 RPS | `10,000.0/s` vs. `9,954.2/s` | `2.71 µs / 1,263.0 µs` vs. `2.67 µs / 5,642.1 µs` | `21.42 MiB` vs. `58.16 MiB` (`0.37×`) | `1.02 MiB` / `2.61 MiB` | 未通过（`4/5` vs. `0/5`）¹ |
| `sparse-256` | 10,000 个 Actor，1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `7.21 µs / 1,391.4 µs` vs. `8.92 µs / 106.04 µs` | `38.50 MiB` vs. `91.72 MiB` (`0.42×`) | `21.24 MiB` / `5.95 MiB` | 通过（`5/5` vs. `4/5`） |
| `mixed-4k` | 1,000 个 Actor，1,000 RPS | `1,000.0/s` vs. `1,000.0/s` | `7.88 µs / 1,100.3 µs` vs. `9.38 µs / 69.17 µs` | `24.20 MiB` vs. `60.77 MiB` (`0.40×`) | `6.09 MiB` / `7.38 MiB` | 通过（`5/5` vs. `5/5`） |
| `fairness` | 101 个 Actor，CPU 饱和 + 心跳 | `1,646.0/s` vs. `45.6/s` (`36.1×`) | `230.21 µs / 6,309.8 µs` vs. `458.71 µs / 9,953.0 µs` | `21.14 MiB` vs. `54.47 MiB` (`0.39×`) | `0.57 MiB` / `1.97 MiB` | 通过（`3/5` vs. `5/5`） |

¹ “通过 / 未通过”按门禁的干净运行数判定（每个运行时 5 次中至少 3 次）。在云端共享 3-vCPU 虚拟化 `macos-15` runner 上，宿主机调度抖动主导了 p99 一列：Wings 的 p50 在每个场景都不高于 BEAM，但 `sparse-256` 与 `mixed-4k` 中 Wings 的 p99 约 1.1 到 1.4 ms，而 BEAM 只有 69 到 106 µs；`hot-queue` 中 BEAM 被拒绝 1,243 次、没有一次干净运行，Wings 被拒绝 7 次（`fairness` 中 Wings 被拒绝 392 次，3 次干净运行）。macOS 的 p99 与拒绝数反映的是 runner，而不是任一运行时。

### 本机 Apple Silicon 参考与保留边界

- **macOS AArch64（本机独占 Apple Silicon，OTP 29）**：
  - 同口径（3s 预热 / 5s 采样 × 3 对）四组配对套件均以 3/3 零拒绝、零超时通过：`hot-queue`（服务 p99 约 `5.4 µs` vs `14.5 µs`）、`sparse-256`（服务 p99 约 `7.9 µs` vs `19.0 µs`）、`mixed-4k`（服务 p99 约 `11.8 µs` vs `20.6 µs`）与 `fairness`（计算完成率约 `1,079.6/s` vs `68.2/s`，心跳 p99 约 `218 µs` vs `445 µs`）。本机单 VM 实测 `sparse-256`（10,000 Actor）峰值可用堆约 `20.1 MB`（OS 物理占用约 `6.0 MB`），`mixed-4k` 峰值可用堆约 `5.9 MB`。
- **抓取开销与在途 `.ask` 探针（本机 Apple M3 Pro，release，单次有界运行）**：
  - `scheduler_metrics`（1,000 至 1,000,000 个空闲 Actor，外加一条闭环请求流，各 3 s 有/无 1 kHz `metrics()` 抓取）：抓取 p50 约 `1.5 µs`，两个窗口的请求服务 p99 均约 `23 µs`。每秒一次的精确邮箱扫描在 1,000,000 个 Actor 时最长约 `94 ms`，只占用抓取线程。
  - `scheduler_asks`（`examples/ask-load.wings`，10 个 owner 及其子 Actor 共 2,000 个在途 ask）：立即回复约 `606k asks/s`，延迟回复采样峰值达到 `1,819` 个在途 ask，`5 ms` 超时全部返回 `Timeout`（排空约 `8.7 s`，因为子 Actor 仍要执行已入队的工作）。这些运行不测量单个 ask 的延迟或超时滞后，目前也没有对应的阶段时间戳。
  - `scheduler_asks` 现在驱动至多 16,000 个在途 ask（请求表容量 `16,384`）：每个场景下 16,000 个全部完成，延迟回复场景峰值同时在途 `5,809` 个。此前单账户 `2,047` 的上限已取消（见 `docs/zh/runtime.md`）。
- **保留边界说明**：
  - 项目仍处于 `0.0.x` 早期演进阶段，当前数字仅反映上述四组微基准在 3–5s 有界窗口下的实测结果，不作为正式发布版本承诺。
  - 在 Linux 硬配额下，`hot-queue` 的毫秒级最大值主要是 CPU 配额节流。在 10 s 预热 + 30 s 采样、5 次重复的运行中，Wings 在约 4,140 个 cgroup 周期里有 28 到 47 个被节流（BEAM 为 1 到 3 个），最大值 1.3 到 2.8 ms，BEAM 为 0.4 到 1.4 ms。以 10 ms 间隔读取 cgroup 的节流计数后（报告中的 `cpu_throttle` 与 `slowest_vs_throttle`），Wings 最慢的 50 个回复中有 42 个（84%）落在有节流的 10 ms 区间内，而普通回复（每 50 个取 1 个）只有 1.4%（30,000 个中的 415 个）。执行切片（最大 1.4 到 28 µs）与 GC 暂停（为零）已被排除。该 cgroup 同时包含负载发生器与测量用的 Python 进程，读数区间只能说明配额在其中被用尽，不能说明是哪个线程被停住，所以这并不证明运行时自身被节流，只说明慢回复与配额被触发同时发生。`sparse-256` 与 `mixed-4k` 的最大值（150 到 390 µs）则不是：它们最慢的回复只有 2% 与 0% 落在被节流的区间，原因未知。`hot-queue` 中 Wings 在同一个 2 vCPU 配额内运行的线程数多于 BEAM，这是节流差异的一个合理解释，但没有被测量。
  - 手动基准 CI 采用有界 3–5s 窗口（`WINGS_BENCH_WINDOW`）适配云端共享 runner；共享虚拟化 `macos-15` runner（3 vCPU）仍可能受宿主机调度抖动影响，对 Wings 与 BEAM 同时引入毫秒级尾延迟毛刺，因此独占物理机 30s 预热 + 60s 采样 × 5 对脚本仍是权威长稳验收口径。日常 `ci.yml` 仅执行增量正确性检查，`.github/workflows/benchmark.yml` 仅手动触发。
  - `WingsAllocator` 与 `native_memory_ledger` 已覆盖全局 Rust 堆请求/可用/碎片字节及 OS PSS/physical footprint 对账，Rust 分配器之外的系统动态装载器（`dyld`/`ld.so`）内部元数据按整进程物理内存口径观测。

## 优化实验纪律

任何面向吞吐或内存的激进优化（如超块检查合并、协程帧复用、无锁邮箱批处理、对象池化、紧凑布局或未来的分代/移动式 GC）必须遵循：

1. **不牺牲安全边界换取跑分**：不得移除强制 safepoint、栈界检查或三级资源准入来刷高吞吐数字。
2. **先归因再改动**：可选 `--observe-locks` 会报告调度器互斥锁各阶段的等待/持有时间、worker 线程 CPU，以及 FastSlot/邮箱自旋竞争（竞争获取次数、失败尝试、让出次数和等待时间），并支持通过 `SchedulerConfig::lock_statistics_sample_stride` 配置 2 的幂次采样步长以控制计时开销；观测时仍保留直接执行与批处理快路径。观测结果仅用于归因，不作为性能验收结论。
3. **配对 A/B 验收与果断回退**：单项优化在同业务五对交替长测下对比吞吐、p99/p999、拒绝数与分口径内存（Linux RSS/PSS、macOS RSS/physical footprint）；无稳定收益或引发尾延迟退化时直接回退，不保留无效复杂度。

### 尾延迟归因观测模式

开环报告会保留最慢的 50 个请求及其 sequence、Actor、admission/observed 偏移、在途深度和前一请求到达间隔，并保留有界普通请求样本。trace 缓冲刷盘区间会与这些请求的存活区间关联；overlap 只表示请求尚未结束时发生了同步刷盘，不证明刷盘导致了该次延迟。`flushes_truncated` 与逐请求 `trace_flush_overlap_count` 会明确保留这一限制。

以下附加观测器均为显式开启，便于做开销 A/B，而不是静默混入正式验收：

- `--disable-memory-sampler` 跳过内存探针构建、preflight 与周期采样。运行会报告零样本和 `all_samples_complete: null`，内存中位数为 `null`，`memory_acceptance_enabled` 与 `memory_gate_applicable` 均为 `false`，`memory_gate_passed` 为 `false`，组合双门禁不能通过。该模式只用于观测器开销 A/B，不能用于内存验收；启用采样时，零样本或样本不完整同样不能通过内存门禁。`--disable-fine-throttle-sampler` 只关闭约 10 ms 的 `cpu.stat` 读取器；配置配额后，每秒一次的粗粒度 cgroup 读数仍会保留。
- `--thread-schedstat` 在 Linux 上最多采样 64 个子进程 TID，并把有界完整区间与逐 TID 行写入 `*.schedstat.json`，同时记录 SHA-256。请求关联只使用与请求存活区间重叠的完整采样区间。全局区间结束时间在 procfs 读取之后获取，而每个 TID 的增量各自覆盖该线程上次读取到本次读取的区间，因此仍存在边界偏移。它不提供精确的 wakeup-to-claim 延迟，也不能证明某个 TID 执行了该请求；BEAM 因尚未建立共同时钟映射，只报告 TID 总量。线程截断、采样器错误、join 超时和 task root 消失都会在产物中显式标记。
- `--request-trace-targets a,b,c` 或 `--request-trace-stride N` 会在 setup 完成后开启仅用于 Wings 的定向请求 ring。label 是负载中的正请求 sequence 参数，并在发送前确定选择。最多保留 64 个请求、每请求 24 个阶段事件（admission/selection、mailbox/ready、pop、slice、reply publication 与 driver observation），并记录 slot/generation、记录线程 TID、worker 和 `CLOCK_MONOTONIC` 时间戳。`admission` 指 reply slot 与 envelope 准入之后的发送路径选择点，不是 driver 的最早时间戳。完整事件写入带 SHA-256 的 `*.request-trace.json`，最慢/普通保留请求只附带各自的有界阶段耗时；多 slice 指标明确区分首次 pop/slice 开始与最后一次 slice 结束。`requests_truncated` 与 `events_dropped` 分别暴露选择截断和事件丢弃；`complete` 只检查 admission、mailbox publication、reply publication 与 observation 四个边界，不要求所有可选阶段都存在。这些运行仅用于诊断，不能证明配对性能门禁。

手动 benchmark workflow 提供相同开关并上传 JSON 报告及有界详细产物。schedstat 与请求阶段边界只能缩小待排查区间；它们不会把整个 cgroup 的节流计数或采样区间计数变成“某个 worker/runtime 线程被停住”的因果证据。

配对负载未单独测量大量 Actor `.ask` 同时在途的成本；`scheduler_asks`（至多 16,000 个在途 ask，带生命周期与超时滞后直方图）是目前唯一的探针，且不是配对对照。请求分片已使用 O(1) 计数与截止时间索引，扫描不再是嫌疑点；改动前先做剖析。

## 日常增量验证

`python3 scripts/verify_incremental.py` 根据暂存、未暂存、删除、重命名和未跟踪文件选择检查；`--base <ref>` 同时包含相对 merge-base 已提交的改动，基准引用无效时直接失败，不静默漏检。`--plan` 输出任务图，`--all` 选择全部增量检查，`--no-cache` 强制重新执行；这些选项均不会运行发布或性能验收。

- Rust 改动通过 Cargo metadata 选择所属 crate 及其 workspace 传递依赖方，执行格式、依赖隔离、全 target 定向 Clippy，以及沿用 CPU/墙钟/core 限制的库/二进制/集成测试 harness。改动的示例 target 也执行其 harness，其余示例仅编译检查，全 target 执行保留在发布验证；选中 harness 内不再过滤单个测试。
- 影响编译或执行的改动增加有界计数器/会话 AOT 冒烟，覆盖 TCP/HTTP 服务与故障恢复。共享构建步骤只执行一次，复用 Cargo 增量产物；完整标量 AOT 套件不进每个 PR 的检查，保留在发布验证中；因为曾有两个已合并的 PR 在无人察觉的情况下把它弄坏，现在还在 `.github/workflows/nightly.yml` 中每天对 `main` 跑一次（Linux 与 macOS，release 配置）。
- 脚本与 workflow 改动运行 Python 回归，文档与网站改动构建网站；未知路径保守扩大到全部增量检查。任务串行执行，本地文件锁防止调度器重叠运行。
- 本地成功证据按相关文件内容、删除、权限、依赖、执行脚本、锁文件、工具版本、平台、Cargo 配置和环境摘要生成指纹；失败/中断不缓存，执行中输入变化则本轮不可采信。缓存与报告放在已忽略的 `target/incremental-validation/`，仅供本地提速，不是可信发布凭证。
- 日常 PR 和 `main` 推送在 Linux 上以 `--no-cache` 运行同一调度器，`incremental` 检查替代日常全量 native/MSRV/site 任务，Pages 部署保持独立。发布前手动运行 `.github/workflows/release.yml` 的双平台、MSRV、doctest 与完整 AOT 检查，BEAM 配对另由 `benchmark.yml` 手动触发；增量通过不代表发布或性能验收通过。

## 发布前验证命令

```sh
# 1. 静态检查与全工作区单元测试
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# 2. OS 限额下的全测试目标运行器
python3 scripts/verify_workspace.py --output target/workspace-validation/debug

# 3. 有界冒烟与完整端到端原生 AOT 回归（覆盖 Debug / Release）
cargo build --locked -p wings-compile -p wings-vm --bins --examples
python3 scripts/verify_smoke.py --target-dir "$PWD/target"
WINGS_PREBUILT_EXAMPLES=1 python3 scripts/verify_scalar_aot.py

cargo build --release --locked -p wings-compile -p wings-vm --bins --examples
python3 scripts/verify_smoke.py --target-dir "$PWD/target" --profile release
WINGS_PROFILE=release WINGS_PREBUILT_EXAMPLES=1 python3 scripts/verify_scalar_aot.py
```
