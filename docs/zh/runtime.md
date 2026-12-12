# 运行时

[English](../runtime.md) | **简体中文** · [返回概览](../../README.zh-CN.md) · [架构设计](architecture.md) · [语言设计](language.md) · [评测与验收](evaluation.md)

`wings-vm` 负责原生模块装载、协程栈管理、进程内精确 GC、能力寻址、多 worker 调度、定时器与监控、三级资源准入及外部服务适配。

## 微进程与能力寻址

- **轻量空闲态与无锁零栈直建**：Actor 仅在执行 handler 或在异步 Effect 检查点短暂让出时借用原生协程栈；handler 返回后立即归还执行栈，空闲等待消息期间不占用独立原生栈。Actor 创建过程通过分片无锁 `SlotPool` 申领槽位并直接初始化状态，不触发临时 `StackPool` `mmap`、协程栈构建或全局调度互斥锁；调度器槽位 `Slot` 通过复用 `SharedMailboxInner` 中的 `module`/`account`/`capability` 与紧凑 `u32` 配额记账压入单条 64 字节缓存行（`<= 64 B`）。
- **O(1) `slot + generation` 寻址**：`WorkerPid` 与 `SchedulerPid` 均编码槽位下标与递增代次（`generation`）。进程终止释放槽位后代次递增，旧 `pid` 的投递、请求或监控校验自动以过期身份拒绝，避免 ABA 误投递与全表线性扫描。Actor 能力字携带 21 位槽位与 29 位代次，请求能力字携带 14 位槽位与 36 位代次；代次即将溢出字段宽度的槽位会被永久退役，不会回绕复用。
- **容量上限与分段进程表**：单个调度器的 `SchedulerConfig::capacity` 最多 `2,097,152` 个 Actor 槽位，请求表最多 `16,384` 项。每个资源账户的字节最多记录 `256 GiB`、在途消息最多 `67,108,863`、进程与请求各最多 `4,294,967,295`：字节与消息共用一个打包原子字，进程与请求共用另一个，请求在共享的 VM 与租户账户上保留按线程分片的信用缓存。超出这些宽度的上限会被饱和截断。每个 Actor 的 `Slot`、`FastSlot` 以及 `SlotPool`（空闲/存活位图、代次数组与上层申领摘要位图）均按每段 1,024 项在首次使用时分配，启动成本仅为首段加上紧凑的段目录与摘要位图（每 1,024 个配置槽位约 24 B），不再按容量上限预分配整张表。每个 worker 最多同时持有 `16,384` 个挂起任务（各占一个协程栈）。定时器与 monitor 上限由 `SchedulerConfig::max_timers` / `max_monitors` 控制（默认各 `1,024`，可随大规模 Actor 集群调高），单邮箱最多 `256` 条消息。本机 release 实测（`scheduler_sparse`，AArch64 macOS，空闲标量 Actor）：创建 `1,000,000` 个 Actor 每个约 `194 ns`，每个约占 `564 B` 的 `WingsAllocator` 堆，峰值 RSS 约 `618 MB`；小规模（1,000 个 Actor）实测更接近每个 `480 B`。这是单次有界实测，不是与 BEAM 的对照结论。
- **按类型的 Spawn 资源策略**：语言级 `spawn` 优先读取通过 `SchedulerHandle::set_actor_policy` 注册的 `ActorSpawnPolicy`，未显式配置时按有界子 Actor 默认值推导，不再复制父 Actor 宽配额：模块从不触碰堆的 Actor 启动时不创建 `AotHeap`（编译器在 manifest 中静态输出 `uses_heap` 位）；有堆子 Actor 默认分配有界记录容量；字节/消息/请求上限同样收紧到有界默认值且进程账户以 `processes: 1` 创建（消息上限就是子 Actor 的邮箱上界，默认取父上限并钳制到 `16`，宽入口网关的扇入尺寸不会复制到每个叶子 Actor）。spawn 与退出时的 `{processes, bytes}` 准入拆分为两次独立的单维原子预留，不经 VM 级准入互斥锁。`uses_heap` 位是不限于 `spawn` 的全局不变量：标记用堆的模块永远不会在无堆状态下执行。库层实例化（`instantiate_in_pool` / `instantiate_detached`）在调用方未显式提供堆时自动按有界默认值 `DEFAULT_HEAP_RECORDS`（64 条记录槽）配置，并在无账户池上直接拒绝用堆模块，不再拖到执行中途才以空堆回调崩溃。CLI 遵循同一规则：`wings-vm run` 与 `wings-vm serve` 对纯标量模块不建堆，对用堆模块默认配置 256 条记录槽的堆，可用 `--heap-records` 调整。
- **唯一执行权**：任一时刻至多一个调度线程持有某 Actor 的执行权；跨消息与跨请求的值传递均在目标堆中深拷贝重建独立副本，微进程之间不共享可变堆指针。

## 协程栈池与精确分块 GC

- **有界可复用栈池（`StackPool` / `WorkerFibers`）**：
  - 每个槽位具备固定可用原生栈（256 KiB）与硬件保护页（guard page），按租户预留总容量并在借出执行时净转移至目标进程账户。
  - 正常返回、受管错误或取消均正常回收协程帧供同 worker 后续调用直接复用，避免每次消息触发 `mmap`/`mprotect` 系统调用；超出缓存上限的空闲栈重映射为 `PROT_NONE` 归还物理页。
- **直接快路径、寄存器传参、真尾调用与活栈挂起**：受管 handler 入口将前 3 个短参数直接通过 CPU 寄存器传递，小栈帧叶子 handler 内联省去外层包装调用，受管过程使用 `CallConv::Tail` 实现真尾调用优化。纯标量无环 DAG handler 导出零上下文 `DirectScalarEntry`（单次取消加载 + 最坏路径一次性步数扣减），短堆操作与轻量副作用（`self_pid`、标量 `send`）通过批处理复用的 `DirectBatchContext` 在 worker 线程直跑；需要跨检查点抢占或 Effect 挂起的调用运行在池化协程栈上，两者共享相同的步数预算、栈界检查与原子状态提交语义。
- **位图标记清扫 GC、扁平堆池与多字段零拷贝传递（`RecordHeap` / `aot_heap`）**：非移动精确位图 mark-sweep（`FreeBits` 内联 `u64` 位图快路径）每处理 16 个根或堆节点轮询步数预算与统一安全点控制字。`RecordHeap` 将记录、列表与字节元数据存放在 32 字节内联槽与扁平化的 `OverflowPool` / `BufferStorage` 中（单缓冲 Actor 走 `BufferStorage::One` 内联快路径，彻底消除 `Box<BufferPool>` 与 `Vec` 两层堆包装），按需懒分配 GC 工作队列、按需收缩链接的 `ShadowFrame` 与 `ByteUndo` 回滚日志，结合内联 ABI 分配/读取快路径、基于线性所有权的 FBIP `Bytes` 原地覆写与 Perceus 唯一槽 `FormatString` 原地追加、4 槽空闲缓冲池复用，以及多字段 `bytes`/`str` 载荷（`>= 1 KiB`）的零拷贝 `Arc<[u8]>` 共享与 UTF-8 `char_len` 元数据透传。受管堆初始仅分配 `min(capacity, 2)` 个记录槽，`ShadowRoots` 槽位扩容与入参缓存（`incoming`）均按实际使用增量扣费；弹性堆在三级准入下按需翻倍扩容至声明上限，空闲分离时顺手清扫已失效的叶子临时对象；突发扩容后的 Actor 在邮箱排空转入空闲时自动触发冷休眠（亦支持显式调用 `SchedulerHandle::hibernate(pid)`），收缩回 `min_capacity` 并释放空闲缓存退还多余配额。

## 无锁快速邮箱与 M:N 调度器

- **单发送者 FIFO 与显式背压**：邮箱自身没有容量。每条信封在创建时向所属进程预留 `messages` 配额（以及字节），进程达到配额时下一条消息立即返回 `resource_exhausted at Process account`（租户或 VM 达到上限时报告各自层级），不静默丢消息，也不无限扩张内存。配额统计从入队到 handler 结束的消息，因此约束的是排队加执行中的消息数。`ask` 完成回复与 monitor 通知在创建时就已预留消息，投递时不会再等待空间。
- **可回收分块链式无锁邮箱、64B 信封与侵入式就绪链表**：`Scheduler` 维护 `#[repr(C, align(64))]` 缓存行隔离的 `SharedMailboxInner`（通过 `Align64` 屏障与同行 `exec_locked` + `ActorExecState` 压缩至 `<= 384 B`，其中 `ActorExecState` 将 owner/last_worker 压入 `u8`、能力字由 pid 现算），底层采用固定 8 槽块构成的有界分块链式 MPSC 队列：首块在创建时预扣费，超出首块的突发块按实际深度动态扣费；消费完的旧块优先进入单块 `spare_chunk` 复用槽以保证稳态零分配，多余突发块在消费退潮时立即释放并退账，队列只对外发布一个由拥有者独写的单调计数 `popped`；“有没有消息可处理”和“排队了多少”都是 `tail - popped`，读取方不再组合多个分步更新的变量（stash、队头与预取均为拥有者私有）。配合 64 字节 `Envelope`（8 字节 `Reply` + 无 `Arc` 扣费句柄）、零堆分配侵入式 `WorkerRunQueue` 就绪链表、按 worker 缓存行隔离的完成/失败计数、TTAS 指数自旋退避（`Backoff`）、按需懒分配并在空闲/退役时弹性回收底层内存的消费者私有预取队列（`stash`）、按 worker 定向唤醒位图（`WorkerWakeHub`）、用于同核 Actor 唤醒的 Go/Tokio 式有界单槽 LIFO（`MAX_LIFO_STREAK = 3`）、优先复用上次 worker 且支持零堆分配最高负载批量窃取（单次窃取拥堵同侪队列一半、上限 16）的亲和路由、回复前置（Reply-Before-Cleanup）外部响应发布，以及无竞争时的有界积压批处理（单轮上限 32 条），并将短路径消息与已挂起长任务按 1:1 切片交错推进。
- **空闲内存回收**：handler 完成时若邮箱已空且未重新入队，worker 会释放常驻执行快照、收缩预取 `stash` 并释放缓存的 `spare_chunk` 退还配额，使空闲及长期低深度 Actor 稳定保持在单个活跃邮箱块内。
- **抢占式公平调度与共享计时器**：
  - 编译代码在寄存器内维护有效步数预算，并在分支/循环/调用安全点通过单次 32 位读取轮询 `ScalarContext::control` 合并控制字（`CONTROL_CANCELLED | CONTROL_YIELD_REQUESTED`），同时全调度器共享的单线程抢占计时器（`SharedDeadlineTimer`，每 worker 独立 64B 缓存行槽位）在时间片到期时原子镜像置位让出标志；`send_after` 定时器采用分片 64 槽位分层时间轮（`TimerHub`）并支持按 Actor 索引的 O(1) 退出清理，`monitor` 通过索引化 `MonitorArena` 实现 O(k) 退出通知，VM 内部 `ask` 请求、取消、回复完成与超时回收通过分片 `RequestHub` + `FastSlot` 快路径脱离全局调度锁执行——维护与到期处理只访问就绪位图和按分片截止时间索引的到期前缀，不再全表扫描在途请求，开销跟随到期工作量而非在途总数。
  - 长计算或死循环 handler 到达安全点后自动挂起活栈并排回就绪队列尾部，同 worker 上的其他健康 Actor 继续获得推进机会。
- **平台唤醒与定时**：空闲 worker 通过平台原生事件机制（macOS `kqueue`、Linux `epoll` + `eventfd`）阻塞等待新消息或最早到期时间（请求超时与 `send_after` 定时器），避免空转轮询。

## 故障隔离、监控与有界监督

- **受管故障隔离**：算术溢出、除零、切片越界、步数耗尽、堆配额耗尽或栈帧超限均捕获为 `ExecutionFault`，回滚本次未提交的候选状态，记录 `last_exit` 诊断快照，不影响同 VM 其他 Actor。
- **语言级 `monitor` 与宿主级 `Supervisor`**：
  - Actor 可通过 `child_pid.monitor(callback)` 订阅目标退出事件，在语言层编写有状态的按需重建逻辑（见 [`examples/session-service.wings`](../../examples/session-service.wings)）。
  - 宿主 API 同时提供 `SchedulerSupervisor`，支持带滚动时间窗重启强度上限的 `one-for-one` 自动重启。

## 三级资源准入与外部服务入口

- **三级四维账本（`Resources`）与热路径无全局 RMW 分配器（`WingsAllocator`）**：围绕 `bytes`、`processes`、`messages`、`requests` 四个维度建立由紧凑 128 字节 `AccountNode` 构成的 `VM -> Tenant -> Process` 树形账户。容量预留在分配前原子扣减，任一层级超限立即回滚，跨层级转移只更新非共享祖先路径，句柄释放（`Drop`）自动退账。`WingsAllocator` 在热路径消除全局原子 RMW 竞争，并通过 `native_memory_ledger` 统计全局 Rust 堆请求字节、尺寸分级可用字节、分配器碎片、峰值占用、可选全局硬上限及内核物理占用（macOS `ri_phys_footprint`、Linux `/proc/self/smaps_rollup` `Pss`）。
- **运行入口**：
  - `wings-vm run --trusted <artifact-dir>`：单 Actor 原生标准输入/输出 JSON Lines 执行器。
  - `wings-vm serve --trusted <dir> [--workers N] [--actors 1..=2097152] [--messages 1..=16384] [--requests 1..=16384] [--entry-instances 1..=workers] [--tcp ADDR | --http ADDR]`：支持单模块或多 Actor 应用包（`bundle.json`），基于多 `Reactor` 分片池（按调度并发度扩展 `1..=16` 个原生 `kqueue` / `epoll` 事件循环、带代次标签的 Slab 连接表、读游标帧切分、借用切片的零分配 `JsonScratch` 竞技场解码、`O(pending)` 在途回复轮询（每个 Reactor 周期只读取一次时钟）与按分片定向的 `ReplyTable` 唤醒管道及 `sigaction` 自唤醒管道），内置有界连接与请求体限制，支持结构化 JSON 参数自动展开为具名 `struct` / `str` / `bytes` / `[int]` 消息并流式序列化具名记录回复。调度器 Actor 槽位表默认 `256` 槽（`--actors`，最高 `2,097,152`，并同步放大租户进程/字节/消息上限），入口邮箱默认 `256` 槽（`--mailbox`），全局在途请求表默认 `1024` 槽（`--requests`，Actor 级请求准入同步放大；请求表耗尽统一报告 `request_table_full`，HTTP 返回 503）。`--entry-instances` 会启动多个入口 Actor，并将 Reactor 分片 `i` 永久绑定到实例 `i % count`，使 TCP/HTTP 入口可以利用多个调度 worker；各实例的 `state` 相互独立，因此该选项仅适用于无状态或可按分片划分的处理器，且不得超过 `--workers` 或 `--actors`。

`serve` 的 JSON 参数列表遵循 handler 的源码签名。每个 `struct` 参数接收一个 JSON 对象，并按声明中的字段名解码；不接受把结构体字段直接平铺到参数列表。清单格式从 2 升级到 3 后需要重新构建原生产物。

直接 HTTP 服务会校验 `Host`：只接受该连接所在 socket 的本机 IP/端口（另允许 `localhost`）；若请求携带 `Origin`，必须与 `Host` 同源；POST RPC 必须使用 `application/json`（允许 `charset=utf-8` 等参数）。这些检查用于降低浏览器跨站请求与 DNS rebinding 风险，但不等于身份认证：监听地址应位于可信网络边界，或由带认证的反向代理承接访问；代理需保留或改写为直接监听器接受的 `Host`。

`stdio` 是长驻 JSON Lines 会话：畸形 JSON、非法或未知 handler、背压、超时及 handler 失败都会针对当前输入行返回一条 `{"error": ...}`，随后继续处理下一行；stdin/stdout I/O 故障和本地资源初始化失败仍会终止进程。

## 可观测性、优雅排水与能力型 Hostcall

- **统一指标与结构化故障日志**：`SchedulerHandle::metrics()` 返回只读 `SchedulerMetrics` 快照（worker 数、draining/closed 状态、存活/活跃 Actor、排队/完成/失败/拒绝消息数、故障数、在途 `.ask` 请求数及其回复/超时/取消/失败累计数、待触发定时器数、五个延迟直方图、`WingsAllocator` 分配与碎片统计及进程 RSS），支持 `to_prometheus_text()` 导出（`queued_messages` 以 O(1) 读取按线程分片的计数器，每个邮箱在推入、弹出、放回与退役时更新它；它是逐分片读取的采样和，而 `drain()` 仍以对邮箱的精确扫描确认排空）；延迟直方图使用固定的 2 的幂纳秒桶（首个桶涵盖 256 ns 以内，因此分位数是上界，可能高估至多 2 倍），以 Prometheus 直方图形式导出：`wings_vm_ask_lifecycle_seconds`（`.ask` 调用到完成回复入队）、`wings_vm_ask_timeout_lag_seconds`（请求超时时已超过截止时间多久）、`wings_vm_execution_slice_seconds`（worker 运行一个 handler 或抢占切片，64 取 1 采样）、`wings_vm_schedule_delay_seconds`（Actor 变为可运行到被 worker 认领，按每 16 个队列位置采样一次；它就是唤醒该 Actor 的那条消息在邮箱里等了多久，也是唯一记录的排队等待，因为给每条消息或一部分槽位打时间戳会让封闭回路探针的消息吞吐下降 5% 到 9%）、`wings_vm_gc_pause_seconds`（进程级，与分配器计数一致）。每个直方图还以 `<name>_max` 给出精确最大值。`SchedulerMetrics.handlers` 与 `wings_vm_handler_execution_seconds{actor,handler}` 给出各 Actor handler 的采样执行时间（计数、总和与最大值，约每 64 次调用采样一次，均值为 `sum / count`）；可选锁竞争观测支持 2 的幂次采样步长（`SchedulerConfig::lock_statistics_sample_stride`）在非采样路径跳过 `Instant::now()` 开销；Actor 异常退出同时写入有界 64 条环形缓冲 `FaultReport`（`recent_faults()` / `drain_faults()`）。`wings-vm serve --http` 暴露 `GET /healthz`（排水时返回 `503`）、`GET /metrics`、`GET /metrics/prometheus` 与 `GET /faults`。
- **优雅停机排水（`begin_drain` / `drain`）**：停止接收新的宿主消息，并在指定时限内等待活跃 handler、排队消息、定时器、在途 Actor 请求和待投递的监控通知。仍在监听存活 Actor 的监控不会阻碍停机。嵌入方应先让与 `begin_drain` 并发的提交返回，再调用 `drain`。超时只报告剩余工作，不会取消它们。收到 `SIGTERM` 或 `SIGINT` 后，TCP/HTTP `serve` 先排空连接，再给调度器最多 250 ms；未排空时会记日志，再关闭调度器。
- **能力型 Hostcall（`HostCapabilityRegistry`）**：Actor 通过 `hostcall(capability, payload, timeout_ms) -> bytes`（`EFFECT_HOSTCALL`）调用显式授权的宿主能力。运行时检查载荷与响应上限，在调用方 `AotHeap` 中返回受管 `bytes`。原生回调（包括内置的 `clock.now_ms`）直接在 Actor worker 上执行，不持有调度器全局锁。只应注册短时、有界、非阻塞的回调；阻塞 I/O 会拖住同一 worker 上的其他 Actor。调用前后检查超时与取消，回调内部也可主动检查，但运行时无法强制打断原生代码或撤销宿主副作用。需要等待的操作应交给独立服务，通过异步消息交互。
