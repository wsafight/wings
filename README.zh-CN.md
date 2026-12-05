# Wings VM

[English](README.md) | **简体中文** · [官网与文档](https://wsafight.github.io/wings/zh/) · [crates.io](https://crates.io/crates/wings-vm)

面向高并发有状态应用的受管 AOT 微进程虚拟机。

Wings 用 Rust 实现运行时，通过 Cranelift 将 `wings-lang` 业务代码 AOT 编译为受管原生机器码，目标是**在相同业务负载下，比 BEAM 更快、更省内存**，同时保留消息隔离、抢占调度、资源配额与故障恢复能力。

- **性能目标**：在相同 CPU 配额和尾延迟要求下，取得更高的持续吞吐。
- **内存目标**：在相同业务状态、邮箱深度和活跃比例下，降低整机内存占用，提高单机进程密度。
- **首要平台**：**macOS AArch64（Apple Silicon）** 与 **Linux x86-64**。

> [!IMPORTANT]
> **早期开发声明（`0.0.x`）**：项目处于早期快速迭代阶段，**当前不考虑任何向后兼容**。语言语法、受管 ABI、编译产物清单（`manifest.json` / `bundle.json`）、CLI 选项与 Rust 内部/公开接口均可能直接发生破坏性演进，升级版本后请直接重新编译源码。

## 当前能力概览

- **语言与前端**：支持 `actor` 与顶层/局部不可变 `struct`、多 `state` 绑定、`int` / `bool` / `unit` / `[int]` / `bytes` / `str`、类型化可空 `pid<Actor>`、分支与 `while` 循环、受管栈帧内的有界函数递归（含互递归），以及配套 `wings-lsp` 语言服务器（诊断、悬停、跳转、引用查找、文档符号、重命名、补全）。
- **Actor 交互与容错**：支持 `spawn(Actor)`、单向消息（`!` / `.tell`）、带超时回调的异步请求（`.ask(..., timeout: ..., then: ...)`）、延时自定时消息（`send_after`）以及进程监控通知（`monitor`）。
- **编译与运行时**：支持精确 CFG GC 根计算、进程内分块位图非移动 mark-sweep GC 与单缓冲内联（`BufferStorage::One`）、O(1) `slot + generation` 能力寻址（`Slot <= 64 B`）、可复用协程栈池与零栈直建、分段缓存行隔离无锁快速邮箱（`SharedMailboxInner <= 448 B`、64 B `Envelope`）、带零分配侵入式就绪链表的抢占式 `Scheduler`、`VM -> Tenant -> Process`（128 B `AccountNode`）三级资源准入，以及热路径无全局 RMW 分配器与 OS 物理内存对账（`WingsAllocator` / `native_memory_ledger`）。
- **应用打包与网络接入**：支持 `wings-compile build-app` 打包多 Actor 应用，并通过 `wings-vm serve` 提供事件驱动非阻塞 `Reactor`（原生 `kqueue`/`epoll` + 固定槽位 Slab 连接索引 + 回复唤醒管道 + `Condvar` 优雅排水）的 `stdio`、`--tcp`（JSON Lines）与 `--http`（JSON-RPC + `/healthz`、`/metrics`、`/faults`）服务入口。
- **配对基准与当前边界**：配对基准套件（`.github/workflows/benchmark.yml`）已在 Linux x86-64（`cgroup v2` 硬 2-vCPU 配额，`hot-queue` 服务 p99 约 `3.4 µs` vs BEAM `6.6 µs`，`sparse-256` 万级 Actor PSS 约 `36.4 MB` vs `94.0 MB`、单 VM 峰值堆约 `20.2 MB`，`mixed-4k` p99 约 `3.9 µs` vs `32.5 µs` / PSS 约 `20.8 MB` vs `64.2 MB`，`fairness` 计算完成率约 `2,690.8/s` vs `126.0/s`）与本机 Apple Silicon（`hot-queue` 服务 p99 约 `5.4 µs` vs BEAM `14.5 µs`，`fairness` 心跳 p99 约 `218 µs` vs `445 µs`，`sparse-256` 单 VM 峰值堆约 `20.1 MB` / OS 占用约 `6.0 MB`）上通过 `hot-queue`、`sparse-256`（1 万 Actor）、`mixed-4k` 与 `fairness` 四组 BEAM 对照门禁。当前边界包括：上述数字对应 3–5s 有界窗口微基准（云端共享虚拟化 `macos-15` runner 存在宿主机调度抖动，权威长稳验收仍依赖独占物理机 30s/60s 五对脚本）、Rust 全局分配器之外的系统动态装载器（`dyld`/`ld.so`）元数据按整进程 RSS/PSS/footprint 口径对账，以及跨文件模块导入与声明式监督树位于后续里程碑（详见[评测与验收](docs/zh/evaluation.md)与[风险与里程碑](docs/zh/roadmap.md)）。

## 快速开始

环境要求：Rust `1.85+`，以及系统 C 链接器（`cc`，可通过环境变量 `CC` 指定）。可直接从 crates.io 安装命令行工具：

```sh
cargo install wings-compile wings-vm wings-lsp --version 0.0.3 --locked
```

### 1. 检查与单 Actor 运行

```sh
# 静态语法与类型检查
cargo run -p wings-compile -- check examples/counter.wings

# 编译单 Actor AOT 产物（输出目录须不存在）
cargo run -p wings-compile -- build examples/counter.wings -o target/counter-aot

# 通过 JSON Lines 执行消息序列（--trusted 仅用于运行可信本地构建产物）
cargo run -p wings-vm -- run --trusted target/counter-aot < examples/counter.messages.jsonl
```

### 2. 多 Actor 应用打包与服务化启动

```sh
# 编译多 Actor 应用包（含监督重启与定时心跳示例）
cargo run -p wings-compile -- build-app examples/session-service.wings -o target/session-bundle

# 启动多 worker HTTP 服务（支持 POST /<handler> 与 GET /healthz）
cargo run -p wings-vm -- serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080

# 或启动 TCP JSON Lines 服务
cargo run -p wings-vm -- serve --trusted target/session-bundle --workers 2 --tcp 127.0.0.1:9000
```

### 3. 开发与验证命令

```sh
# 查看暂存、未暂存和未跟踪改动对应的验证计划
python3 scripts/verify_incremental.py --plan

# 执行选中的检查；输入未变时复用本地成功结果
python3 scripts/verify_incremental.py

# 同时检查当前分支相对 main 已提交的改动
python3 scripts/verify_incremental.py --base main
```

日常 CI 使用同一增量调度器；双平台、MSRV 与完整 AOT 检查仅在发布前手动运行 `release.yml`，BEAM 配对基准保留独立手动入口。验证范围与缓存规则见[评估与验收](docs/zh/evaluation.md)。

## 文档导航

For English documentation, see **[README.md](README.md)** and `docs/`.

| 文档 | English | 说明 |
|---|---|---|
| [产品定位](docs/zh/product.md) | [Product Positioning](docs/product.md) | 性能与内存目标、适用场景、与 BEAM / Tokio / Wasmtime 的取舍对照 |
| [架构设计](docs/zh/architecture.md) | [Architecture](docs/architecture.md) | 10 个 Workspace Crate 边界、Cranelift AOT 管线、受管 C ABI 与精确 GC |
| [语言设计](docs/zh/language.md) | [Language Design](docs/language.md) | `wings-lang` 语法、类型系统、异步消息、定时器与监控语义 |
| [运行时](docs/zh/runtime.md) | [Runtime](docs/runtime.md) | 微进程表示、栈池、无锁邮箱、M:N 调度器、三级资源准入与网络服务入口 |
| [评测与验收](docs/zh/evaluation.md) | [Evaluation](docs/evaluation.md) | BEAM 对照负载、当前性能/内存实测状态与优化实验纪律 |
| [风险与里程碑](docs/zh/roadmap.md) | [Roadmap](docs/roadmap.md) | 早期演进策略、已知风险、技术切片进度与正式 MVP 门禁清单 |
| [包发布](docs/zh/publishing.md) | [Publishing](docs/publishing.md) | `Apache-2.0` 许可、crates.io 拓扑发布顺序与版本记录 |

参与代码或文档贡献前请阅读 [协作约定](AGENTS.md)。
