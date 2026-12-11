# Wings VM

[English](README.md) | **简体中文** · [官网与文档](https://wsafight.github.io/wings/zh/) · [crates.io](https://crates.io/crates/wings-vm)

面向高并发有状态应用的受管 AOT 微进程虚拟机。

Wings 用 Rust 实现运行时，通过 LLVM 将 `wings-lang` 业务代码 AOT 编译为受管原生机器码，目标是**在相同业务负载下，比 BEAM 更快、更省内存**，同时保留消息隔离、抢占调度、资源配额与故障恢复能力。

- **性能目标**：在相同 CPU 配额和尾延迟要求下，取得更高的持续吞吐。
- **内存目标**：在相同业务状态、邮箱深度和活跃比例下，降低整机内存占用，提高单机进程密度。
- **首要平台**：**macOS AArch64（Apple Silicon）** 与 **Linux x86-64**。

> [!IMPORTANT]
> **早期开发声明（`0.0.x`）**：项目处于早期快速迭代阶段，**当前不考虑任何向后兼容**。语言语法、受管 ABI、编译产物清单（`manifest.json` / `bundle.json`）、CLI 选项与 Rust 内部/公开接口均可能直接发生破坏性演进，升级版本后请直接重新编译源码。

## 当前能力概览

- **语言与前端**：支持 `actor`、不可变 `struct` 与代数枚举 `enum`、顶层纯函数 `fn` / `pub fn`、跨文件 `pub` / `import` 模块、多 `state` 绑定、`int` / `bool` / `()` / 泛型不可变列表 `[T]`（跨 Actor 消息边界当前限 `[int]`） / `bytes` / `str`、非空 `pid<Actor>` 与通用可空 `T?`（`if let`、`??`）、类型化 `Reply<T>` / `ExitReason`、发散 `fail`、`if / else`、穷尽嵌套 `match`、`while` 与 `for` 循环、受管栈帧内的有界函数递归（含互递归），以及配套 `wings-lsp` 语言服务器（诊断、悬停、跳转、引用查找、文档符号、重命名、补全）。
- **Actor 交互与容错**：支持 `spawn(Actor)`、单向消息（`!` / `.tell`）、带超时回调的异步请求（`.ask(..., timeout: ..., then: ...)`）、延时自定时消息（`send_after`）以及进程监控通知（`monitor`）。
- **编译与运行时**：支持精确 CFG GC 根计算、进程内分块位图非移动 mark-sweep GC 与单缓冲内联（`BufferStorage::One`）、基于分段懒分配进程表与 `SlotPool` 的 O(1) `slot + generation` 能力寻址（`Slot <= 64 B`）、可复用协程栈池与零栈直建、可回收分块链式缓存行隔离无锁快速邮箱（`SharedMailboxInner <= 384 B`、64 B `Envelope`）、带零分配侵入式就绪链表的抢占式 `Scheduler`、`VM -> Tenant -> Process`（128 B `AccountNode`）三级资源准入，以及热路径无全局 RMW 分配器与 OS 物理内存对账（`WingsAllocator` / `native_memory_ledger`）。
- **应用打包与网络接入**：支持 `wings-compile build-app` 打包多 Actor 应用，并通过 `wings-vm serve` 提供事件驱动非阻塞 `Reactor`（原生 `kqueue`/`epoll` + 固定槽位 Slab 连接索引 + 回复唤醒管道 + `Condvar` 优雅排水）的 `stdio`、`--tcp`（JSON Lines）与 `--http`（JSON-RPC + `/healthz`、`/metrics`、`/faults`）服务入口。
- **配对基准与当前边界**：手动工作流在 Linux x86-64（2 vCPU 硬配额）与 macOS Arm64 上运行 `hot-queue`、`sparse-256`（1 万 Actor）、`mixed-4k` 和 `fairness`。最新 CI 数据、测量口径和裸金属验收要求见[评测与验收](docs/zh/evaluation.md)。Rust 分配器之外的系统装载器元数据按进程计量；声明式监督树与参数化 `spawn` 仍在[路线图](docs/zh/roadmap.md)中。

## 快速开始

环境要求：Rust `1.85+`、LLVM `23.1` 开发文件，以及用于编译目标码发射垫片的 C++17 编译器（支持 `CXX`）。`llvm-config` 需位于 `PATH`，或将 `LLVM_SYS_231_PREFIX` 指向 LLVM 安装前缀。macOS 可使用 `brew install llvm`；Linux 可通过 `apt.llvm.org` 安装 LLVM 23。仅编译器链接 LLVM；生成的 `program.o` 产物在构建和加载时都不需要 LLVM 或系统链接器。

可直接从 crates.io 安装命令行工具：

```sh
cargo install wings-compile wings-vm wings-lsp --version 0.0.4 --locked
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

`serve` 还支持 `--actors <1..=2097152>`（默认 `256`）、`--messages <1..=16384>` 与 `--requests <1..=16384>`，分别调整调度器 Actor 槽位表、入口 Actor 的消息配额（即其邮箱上界）与在途请求表容量；`--entry-instances <1..=workers>`（且不超过 `--actors`）将各网络分片绑定到独立的入口 Actor 实例，以利用多个 worker。各实例的 `state` 相互独立，仅适用于无状态或可按分片划分的处理器。

### 3. 开发与验证命令

```sh
# 查看暂存、未暂存和未跟踪改动对应的验证计划
python3 scripts/verify_incremental.py --plan

# 执行选中的检查；输入未变时复用本地成功结果
python3 scripts/verify_incremental.py

# 同时检查当前分支相对 main 已提交的改动
python3 scripts/verify_incremental.py --base main
```

日常 CI 使用同一增量调度器；双平台、MSRV 与包含有界端到端 AOT 冒烟的发布验证仅在发布前手动运行 `release.yml`，BEAM 配对基准保留独立手动入口。验证范围与缓存规则见[评估与验收](docs/zh/evaluation.md)。

## 文档导航

For English documentation, see **[README.md](README.md)** and `docs/`.

| 文档 | English | 说明 |
|---|---|---|
| [产品定位](docs/zh/product.md) | [Product Positioning](docs/product.md) | 性能与内存目标、适用场景、与 BEAM / Tokio / Wasmtime 的取舍对照 |
| [架构设计](docs/zh/architecture.md) | [Architecture](docs/architecture.md) | 11 个 Workspace Crate 边界、LLVM AOT 管线、受管 C ABI 与精确 GC |
| [语言设计](docs/zh/language.md) | [Language Design](docs/language.md) | `wings-lang` 语法、类型系统、异步消息、定时器与监控语义 |
| [运行时](docs/zh/runtime.md) | [Runtime](docs/runtime.md) | 微进程表示、栈池、无锁邮箱、M:N 调度器、三级资源准入与网络服务入口 |
| [评测与验收](docs/zh/evaluation.md) | [Evaluation](docs/evaluation.md) | BEAM 对照基准、双平台 CI 结果与优化实验纪律 |
| [风险与里程碑](docs/zh/roadmap.md) | [Roadmap](docs/roadmap.md) | 早期演进策略、已知风险、技术切片进度与正式 MVP 门禁清单 |
| [包发布](docs/zh/publishing.md) | [Publishing](docs/publishing.md) | `Apache-2.0` 许可、crates.io 拓扑发布顺序与版本记录 |

参与代码或文档贡献前请阅读 [协作约定](AGENTS.md)。
