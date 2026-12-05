import type { Locale } from './docs';

export function getHomeCopy(locale: Locale) {
  const installCmd = 'cargo install wings-compile wings-vm wings-lsp --version 0.0.3 --locked';

  const sampleCodeEn = `struct Command { session_id: int, prompt: str }
  struct Reply   { session_id: int, turn: int, output: str }

  actor Worker {
    state turns = 0

    on step(cmd: Command) -> Reply {
      turns += 1
      Reply {
        session_id: cmd.session_id,
        turn: turns,
        output: f"s{cmd.session_id}#{turns}:{cmd.prompt}",
      }
    }
  }

  actor Supervisor {
    state worker: pid<Worker> = null
    state restarts = 0

    on boot -> bool {
      if worker.is_null() {
        let child = spawn(Worker)
        worker = child
        child.monitor(on_down)
        send_after(1000, tick(1))
      }
      true
    }

    on tick(n: int) { /* periodic heartbeat */ }

    on on_down(dead: pid<Worker>, reason: int) {
      if dead == worker && reason != 0 {
        restarts += 1
        let next = spawn(Worker)
        worker = next
        next.monitor(on_down)
      }
    }
  }`;

  const sampleCodeZh = sampleCodeEn.replace('/* periodic heartbeat */', '/* 周期自定时心跳 */');
  const sampleCode = locale === 'zh' ? sampleCodeZh : sampleCodeEn;

  const cliCodeEn = `# 1. Static type, state & protocol verification
  $ wings-compile check examples/session-service.wings

  # 2. Emit native AOT bundle (Cranelift 0.118 + ShadowFrame GC roots)
  $ wings-compile build-app examples/session-service.wings -o target/session-bundle

  # 3. Launch preemptive multi-worker HTTP JSON-RPC server
  $ wings-vm serve --trusted target/session-bundle --workers 4 --http 127.0.0.1:8080

  # 4. Dispatch typed actor message & inspect health
  $ curl -s http://127.0.0.1:8080/healthz
  {"ok":true,"status":"ready","workers":4}`;

  const cliCodeZh = `# 1. 静态类型、不可变值与消息协议检查
  $ wings-compile check examples/session-service.wings

  # 2. 编译多 Actor 原生 AOT 产物包（Cranelift 0.118 + 精确 GC 根）
  $ wings-compile build-app examples/session-service.wings -o target/session-bundle

  # 3. 启动多 Worker 抢占式 HTTP JSON-RPC 服务
  $ wings-vm serve --trusted target/session-bundle --workers 4 --http 127.0.0.1:8080

  # 4. 探活与状态检查
  $ curl -s http://127.0.0.1:8080/healthz
  {"ok":true,"status":"ready","workers":4}`;

  const cliCode = locale === 'zh' ? cliCodeZh : cliCodeEn;

  const copy =
    locale === 'zh'
      ? {
          pageTitle: 'Wings VM — 面向高并发有状态应用的受管 AOT 微进程虚拟机',
          pageDesc:
            '通过 Cranelift 将静态类型 wings-lang AOT 编译为受管原生机器码，兼具消息隔离、强制抢占调度、精确 GC 与三级资源配额。',
          eyebrowTag: 'v0.0.3 PREVIEW',
          eyebrow: 'Rust 微进程运行时 + Cranelift 0.118 原生 AOT',
          h1Prefix: '面向高并发有状态应用的',
          h1Highlight: '受管 AOT 微进程虚拟机',
          lead: 'Wings 将静态不可变值语言 wings-lang 提前编译为带安全点插桩与精确引用根的原生机器码，在保留消息隔离、抢占式公平调度、监控恢复与三级配额账本的同时，面向高密度有状态会话追求更低的内存斜率与更高的吞吐上限。',
          copyLabel: '复制',
          ctaPrimary: '快速开始',
          ctaSecondary: '架构设计',
          ctaGithub: 'GitHub 仓库',
          tabActor: 'session-service.wings',
          tabCli: 'AOT 编译与服务化',
          codeTag: '零共享可变内存 · 编译期契约',
          pipeline: ['wings-lang AST', 'SSA + 精确根活跃分析', 'Cranelift 原生 AOT', 'wings-vm M:N 调度'],
          metrics: [
            {
              value: '0 B',
              unit: 'IDLE STACK',
              label: '空闲驻留原生栈',
              detail: '挂起期间零原生栈占用，调度唤醒时按需借用 256 KiB 池化协程栈',
            },
            {
              value: 'O(1)',
              unit: 'SLOT + GEN',
              label: '能力句柄寻址',
              detail: '槽位索引与代次校验直接路由消息，杜绝进程退出后的幽灵 PID 复用',
            },
            {
              value: '16-node',
              unit: 'CHUNKED GC',
              label: '分块精确非移动 GC',
              detail: '显式 ShadowFrame 根链追踪，每 16 节点轮询预算且严禁跨 C ABI 展开',
            },
            {
              value: '3-Tier',
              unit: 'QUOTA LEDGER',
              label: '分层资源准入账本',
              detail: 'VM → Tenant → Process 四维预留记账，超限拒绝并原子回滚',
            },
          ],
          archKicker: 'CO-DESIGNED COMPILER & RUNTIME',
          archTitle: '端到端受管 AOT 执行拓扑',
          archSub: '前端编译器与微进程运行时围绕窄受管 C ABI 协同设计，将安全检查点、引用根与配额准入内化为确定性机制。',
          archBoxes: [
            {
              step: 'STAGE 01 · FRONTEND',
              title: 'wings-lang 静态前端',
              items: ['actor / struct / 多 state', '可空 pid<Actor> 与消息契约', '零后端重依赖 wings-lsp'],
            },
            {
              step: 'STAGE 02 · AOT COMPILER',
              title: 'SSA + Cranelift 0.118',
              items: ['CFG 精确活跃引用根分析', '回边/调用点强制 safepoint', '产物包 manifest / bundle.json'],
            },
            {
              step: 'STAGE 03 · MANAGED ABI',
              title: '受管 C ABI 隔离边界',
              items: ['显式 ShadowFrame 根栈链', '严禁 Rust panic/unwind 跨越', '副作用即时生效 / 状态返回提交'],
            },
            {
              step: 'STAGE 04 · MICROPROCESS VM',
              title: 'wings-vm 抢占运行时',
              items: ['无锁快速邮箱 + 每轮 32 条批处理', '256 KiB 协程栈池 + 定时器/监控', 'VM → Tenant → Process 准入'],
            },
          ],
          pillarsKicker: 'CORE MECHANISMS',
          pillarsTitle: '核心机制与工程边界',
          pillarsSub: '专用前端、受管 C ABI 与轻量微进程运行时一体演进，绝不靠牺牲抢占或配额安全换取合成跑分。',
          pillars: [
            {
              tag: 'Language & LSP',
              metric: 'Zero Blocking Receive',
              title: '静态不可变值与编译期消息契约',
              body: '一等公民 actor、共享不可变 struct、多 state、可空 pid<Actor>、str / bytes / [int] 与受管栈帧有界递归；采用非阻塞 .ask(..., timeout, then) 回调，配套轻量 wings-lsp。',
            },
            {
              tag: 'Cranelift AOT & Precise GC',
              metric: 'Exact CFG Roots',
              title: '精确 CFG 引用根与分块非移动 GC',
              body: '在循环回边、调用点与分配点自动插桩步数/栈界检查与 ShadowFrame 根链；进程独立堆 mark-sweep GC 按 16 节点分块轮询预算与取消，彻底杜绝跨 ABI 栈展开。',
            },
            {
              tag: 'Stack Pool & M:N Scheduler',
              metric: '256 KiB Pooled Stacks',
              title: '空闲零原生栈与无锁快速邮箱',
              body: '休眠微进程不持有原生执行栈，激活时按需借用池化协程栈或走直接栈快路径；搭配 64B 对齐的无锁快速邮箱与有界消息批处理（每轮上限 32 条）。',
            },
            {
              tag: 'Admission & Supervision',
              metric: '4 Quota Dimensions',
              title: '三级四维账本与有界故障恢复',
              body: '围绕 bytes / processes / messages / requests 建立三级原子预留；handler 异常退出自动丢弃未提交状态、触发 monitor 通知，原生提供 stdio / --tcp / --http 服务入口。',
            },
          ],
          compareKicker: 'ARCHITECTURE TRADE-OFFS',
          compareTitle: '主流并发运行时取舍对照',
          compareSub: '主动放弃任意第三方原生库直接混跑，换取静态紧凑值布局、确定性抢占安全点与细粒度进程级内存账本。',
          compareCols: ['运行时方案', '执行形态', '抢占与配额隔离边界', '核心工程权衡'],
          compareRows: [
            {
              name: '普通 Rust Actor（Tokio）',
              mode: '原生机器码',
              boundary: '无计算死循环自动抢占；无细粒度进程内存账本',
              tradeoff: '裸吞吐上限高，但公平调度、配额防打爆与零可变共享完全依赖人工自律',
              highlight: false,
            },
            {
              name: 'WASM Actor（Wasmtime）',
              mode: 'JIT / AOT 线性内存沙箱',
              boundary: '面向多租户不可信代码的强硬件/页级沙箱边界',
              tradeoff: '每实例独立线性内存、表与宿主桥接成本对百万级微小会话偏重',
              highlight: false,
            },
            {
              name: 'BEAM（Erlang / Elixir）',
              mode: 'JIT 字节码虚拟机',
              boundary: '工业级独立进程堆、归约计数抢占与成熟 OTP 监督树',
              tradeoff: '动态标签字与运行时动态派发在高密度会话与混合计算场景仍有压缩空间',
              highlight: false,
            },
            {
              name: 'Wings VM',
              mode: '受管 wings-lang 原生 AOT',
              boundary: '编译期强制 safepoint + 精确 GC + 三级预留账本',
              tradeoff: '聚焦可信自研业务（--trusted），兼顾原生 AOT 紧凑布局与软实时故障隔离',
              highlight: true,
            },
          ],
          statusKicker: 'VERIFICATION & TRANSPARENCY',
          statusTitle: '工程进展与基准边界透明度',
          statusSub: '所有配对基准与内存对账均附带宿主机环境、CPU 配额条件与客观保留边界。',
          okBadge: 'VERIFIED IN CI · DUAL-PLATFORM',
          okTitle: '已落地并纳入自动化门禁的能力',
          okItems: [
            '单模块 build、多 Actor 应用包 build-app 与 wings-vm serve（stdio / --tcp / --http）完整闭环',
            'Linux x86-64（cgroup v2 2-vCPU 硬配额，OTP 28）与本机 Apple Silicon（OTP 29）四组 BEAM 配对基准（hot-queue / sparse-256 / mixed-4k / fairness）全部通过',
            '三级四维准入账本（128 B AccountNode）+ 热路径无全局 RMW 的 WingsAllocator + OS 物理对账（Linux sparse-256 万级会话进程树 PSS 约 36.4 MB vs BEAM 94.0 MB，单 VM 峰值可用堆约 20.2 MB；本机 Apple Silicon 单 VM 峰值可用堆约 20.1 MB / OS 物理占用约 6.0 MB）',
            '单缓冲内联堆（BufferStorage::One）、位图精确 GC、分段无锁邮箱（448 B 控制块 / 64 B 信封）、64 B 槽位与事件驱动 Reactor（Linux cgroup v2：hot-queue 约 3.4 µs vs BEAM 6.6 µs、mixed-4k 约 3.9 µs vs 32.5 µs，fairness 计算吞吐约 2,690.8/s vs 126.0/s、心跳 p99 约 187 µs vs 458 µs；Apple Silicon：hot-queue 约 5.4 µs vs 14.5 µs，fairness 心跳 p99 约 218 µs vs 445 µs）',
          ],
          pendingBadge: 'KNOWN BOUNDARIES & NEXT',
          pendingTitle: '诚实披露的当前边界与后续演进',
          pendingItems: [
            '早期版本与微基准口径：仍处于 0.0.x 阶段，当前数字对应 3–5s 有界窗口微基准；共享云端虚拟化 macOS runner 存在宿主调度抖动，独占物理机保留 30s/60s 五对长稳脚本作权威验收',
            '受管 C ABI 稳定化路线：0.0.x 阶段不承诺向后兼容，SCALAR_ABI_VERSION 仅作产物匹配护栏；正式 ABI 冻结与版本号重置为 v1 计划在 0.1.0 完成',
            '动态装载器元数据：Rust 全局分配器外侧的 dyld / ld.so 内部结构按整进程 OS 物理占用对账，未做租户级拆分',
            '0.1.0 语言与监督树演进：通用可空类型 T?、enum / Reply<T>、跨文件模块导入与声明式监督策略位于后续里程碑',
          ],
          docsKicker: 'CANONICAL DOCS',
          docsTitle: '深入阅读 7 篇核心文档',
          docsSub: '与仓库 docs/zh/ 实时同源构建，克制、具体、无空洞宣传语。',
        }
      : {
          pageTitle: 'Wings VM — Managed AOT Microprocess VM for Stateful Concurrency',
          pageDesc:
            'Ahead-of-time compile statically typed wings-lang actors to native code via Cranelift with message isolation, preemptive scheduling, precise GC, and 3-tier quotas.',
          eyebrowTag: 'v0.0.3 PREVIEW',
          eyebrow: 'Rust Microprocess Runtime + Cranelift 0.118 Native AOT',
          h1Prefix: 'Managed AOT Microprocess VM for ',
          h1Highlight: 'Stateful Concurrency',
          lead: 'Wings compiles the statically typed, immutable-value language wings-lang ahead-of-time into native machine code with compiler-enforced safepoints and exact GC roots—combining BEAM-grade fault isolation, preemptive fairness, and three-tier resource quotas with compact native value layouts.',
          copyLabel: 'Copy',
          ctaPrimary: 'Quick Start',
          ctaSecondary: 'Architecture',
          ctaGithub: 'GitHub Source',
          tabActor: 'session-service.wings',
          tabCli: 'Build & Serve CLI',
          codeTag: 'Zero Shared State · Typed Contracts',
          pipeline: ['wings-lang AST', 'SSA + Exact Root Liveness', 'Cranelift Native AOT', 'wings-vm M:N Runtime'],
          metrics: [
            {
              value: '0 B',
              unit: 'IDLE STACK',
              label: 'Idle Native Stack',
              detail: 'Dormant actors hold zero native stack, borrowing 256 KiB pooled stacks only while running',
            },
            {
              value: 'O(1)',
              unit: 'SLOT + GEN',
              label: 'Capability Addressing',
              detail: 'Direct slot index + generation guard prevents stale PID reuse after termination',
            },
            {
              value: '16-node',
              unit: 'CHUNKED GC',
              label: 'Chunked Precise GC',
              detail: 'Explicit ShadowFrame root chains, budget-polled mark-sweep, zero C-ABI unwind',
            },
            {
              value: '3-Tier',
              unit: 'QUOTA LEDGER',
              label: 'Resource Admission',
              detail: 'Atomic VM → Tenant → Process reservation across 4 dimensions with clean rollback',
            },
          ],
          archKicker: 'CO-DESIGNED COMPILER & RUNTIME',
          archTitle: 'End-to-End Managed AOT Execution Pipeline',
          archSub:
            'Frontend semantics, AOT codegen, and runtime scheduling are co-designed around a narrow managed C ABI—making preemption, exact GC roots, and quota accounting deterministic.',
          archBoxes: [
            {
              step: 'STAGE 01 · FRONTEND',
              title: 'wings-lang Static Frontend',
              items: ['actor / struct / multi-state', 'Nullable pid<Actor> contracts', 'Zero-backend-dep wings-lsp'],
            },
            {
              step: 'STAGE 02 · AOT COMPILER',
              title: 'SSA + Cranelift 0.118',
              items: ['Exact CFG root liveness', 'Backedge & call safepoints', 'manifest.json / bundle.json'],
            },
            {
              step: 'STAGE 03 · MANAGED ABI',
              title: 'Narrow C ABI Boundary',
              items: ['Explicit ShadowFrame root chain', 'Zero Rust panic/unwind across ABI', 'Atomic state commit on return'],
            },
            {
              step: 'STAGE 04 · MICROPROCESS VM',
              title: 'wings-vm Preemptive Runtime',
              items: ['Lock-free mailboxes (batch ≤ 32)', '256 KiB stack pool + timers/monitors', 'VM → Tenant → Process ledger'],
            },
          ],
          pillarsKicker: 'CORE MECHANISMS',
          pillarsTitle: 'Core Mechanisms & Design Boundaries',
          pillarsSub:
            'Co-evolving language, compiler, and runtime—never sacrificing preemption or admission safety for synthetic benchmark numbers.',
          pillars: [
            {
              tag: 'Language & LSP',
              metric: 'Zero Blocking Receive',
              title: 'Static Immutable Values & Typed Protocols',
              body: 'First-class actors, shared immutable structs, multi-state bindings, nullable pid<Actor>, str / bytes / [int], and bounded recursion—paired with non-blocking .ask(..., timeout, then) continuations and wings-lsp.',
            },
            {
              tag: 'Cranelift AOT & Precise GC',
              metric: 'Exact CFG Roots',
              title: 'Exact CFG Root Liveness & Chunked Mark-Sweep',
              body: 'Automatically instruments loop backedges, calls, and allocations with reduction/stack checks and explicit ShadowFrame chains; per-process GC polls budget every 16 nodes with zero unwind across C ABI.',
            },
            {
              tag: 'Stack Pool & M:N Scheduler',
              metric: '256 KiB Pooled Stacks',
              title: 'Zero Idle Native Stack & Lock-Free Mailboxes',
              body: 'Suspended microprocesses hold zero native stack memory, borrowing 256 KiB pooled coroutine stacks or direct-stack fast paths on demand, backed by generation-bound lock-free fast mailboxes.',
            },
            {
              tag: 'Admission & Supervision',
              metric: '4 Quota Dimensions',
              title: '3-Tier Ledger & Bounded Crash Recovery',
              body: 'Reserves bytes, processes, messages, and requests across VM → Tenant → Process upfront; discards uncommitted state on fault, fires monitor notifications, and serves stdio / --tcp / --http.',
            },
          ],
          compareKicker: 'ARCHITECTURE TRADE-OFFS',
          compareTitle: 'Runtime Trade-Off Matrix',
          compareSub:
            'Trading arbitrary third-party native crate linking inside actors for compact static layouts, compiler safepoints, and exact per-actor memory accounting.',
          compareCols: ['Runtime', 'Execution Model', 'Preemption & Quota Boundary', 'Primary Engineering Trade-Off'],
          compareRows: [
            {
              name: 'Native Rust Actors (Tokio)',
              mode: 'Unrestricted native code',
              boundary: 'Cooperative yield only; no automatic loop preemption or per-actor heap ledger',
              tradeoff: 'Peak raw throughput, but fairness, memory containment, and state isolation rely on developer discipline',
              highlight: false,
            },
            {
              name: 'WASM Actors (Wasmtime)',
              mode: 'JIT / AOT linear-memory sandbox',
              boundary: 'Hardware/trap isolation designed for untrusted multi-tenant code',
              tradeoff: 'Per-instance linear memory, tables, and host marshaling add overhead for millions of tiny sessions',
              highlight: false,
            },
            {
              name: 'BEAM (Erlang / Elixir)',
              mode: 'JIT bytecode VM',
              boundary: 'Battle-tested per-process heaps, reduction preemption & OTP supervision',
              tradeoff: 'Dynamic tagged words and dispatch leave headroom in dense session and compute-mixed workloads',
              highlight: false,
            },
            {
              name: 'Wings VM',
              mode: 'Managed wings-lang Native AOT',
              boundary: 'Compiler safepoints + exact GC + 3-tier admission ledger',
              tradeoff: 'Purpose-built for trusted first-party workloads (--trusted) needing high session density & fault containment',
              highlight: true,
            },
          ],
          statusKicker: 'VERIFICATION & TRANSPARENCY',
          statusTitle: 'Engineering Status & Benchmark Boundaries',
          statusSub:
            'Every paired benchmark and memory ledger claim states its exact host environment, CPU quota, and remaining boundaries.',
          okBadge: 'VERIFIED IN CI · DUAL-PLATFORM',
          okTitle: 'Implemented & Guarded in Automated Suites',
          okItems: [
            'Single-actor build, multi-actor build-app bundles, and wings-vm serve over stdio, --tcp, and --http',
            'Passes hot-queue, sparse-256 (10k actors), mixed-4k, and fairness vs. BEAM on Linux x86-64 (cgroup v2 2-vCPU hard quota, OTP 28) and local Apple Silicon (OTP 29)',
            '3-tier resource ledger (128 B AccountNode) + zero-RMW WingsAllocator + OS footprint audit (10k sparse actors: ~36.4 MB vs. BEAM ~94.0 MB process-tree PSS on Linux with ~20.2 MB standalone VM peak heap; ~20.1 MB peak heap / ~6.0 MB OS footprint on local Apple Silicon)',
            'Inline single-buffer heap (BufferStorage::One), bitmap precise GC, segmented lock-free mailboxes (448 B control / 64 B Envelope), 64 B actor slots & non-blocking Reactor (Linux cgroup v2: hot-queue ~3.4 µs vs. BEAM ~6.6 µs, mixed-4k ~3.9 µs vs. ~32.5 µs, fairness ~2,690.8/s vs. ~126.0/s & heartbeat p99 ~187 µs vs. ~458 µs; Apple Silicon: hot-queue ~5.4 µs vs. ~14.5 µs, heartbeat p99 ~218 µs vs. ~445 µs)',
          ],
          pendingBadge: 'KNOWN BOUNDARIES & NEXT',
          pendingTitle: 'Honest Caveats & Upcoming Roadmap',
          pendingItems: [
            'Pre-release micro-benchmark scope: still in 0.0.x evolution; numbers reflect bounded 3–5s micro-workloads, shared virtualized cloud macOS runners remain subject to hypervisor jitter, and 30s/60s 5-pair scripts remain for dedicated bare-metal sign-off',
            'Managed C ABI stabilization: zero backward-compatibility guarantees during 0.0.x; SCALAR_ABI_VERSION acts as an artifact mismatch guard, with formal ABI freeze and v1 reset planned for 0.1.0',
            'Dynamic loader metadata: dyld / ld.so structures outside the Rust global allocator are audited via whole-process OS footprint/PSS rather than per-tenant accounts',
            '0.1.0 language & supervision roadmap: general T? optionals, enum / Reply<T>, multi-file module imports, and declarative supervision trees are scheduled for upcoming milestones',
          ],
          docsKicker: 'CANONICAL DOCS',
          docsTitle: 'Explore the 7 Core Documents',
          docsSub: 'Rendered directly from docs/ in the repository—concise, concrete, and free of marketing hype.',
        };

  return { installCmd, sampleCode, cliCode, copy };
}
