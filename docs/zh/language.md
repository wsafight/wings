# 语言设计（`wings-lang`）

[English](../language.md) | **简体中文** · [返回概览](../../README.zh-CN.md) · [架构设计](architecture.md) · [运行时](runtime.md)

`wings-lang` 是面向有状态微进程的静态类型语言：业务值全部不可变，进程之间仅通过异步消息交互，无共享可变内存，也无阻塞式 `receive` 或同步 `await`。

> **演进说明**：项目处于早期阶段，语法与内置库直接围绕清晰简洁的现代写法演进，不承诺保留早期过渡语法兼容。

## 完整示例：多 Actor 会话服务

以下示例（源自 [`examples/session-service.wings`](../../examples/session-service.wings)）展示了共享 `struct`、可空 `pid<Actor>` 状态、`spawn`、`monitor`、`send_after` 与异步 `.ask` 回调：

```wings
struct SessionCommand {
  session_id: int,
  prompt: str,
}

struct SessionStatus {
  alive: bool,
  turns: int,
  restarts: int,
  ticks: int,
  last_reply: str,
}

actor SessionWorker {
  state turns = 0
  state parent: pid = null

  on attach(owner: pid) -> pid {
    parent = owner
    self
  }

  on step(cmd: SessionCommand) -> str {
    if cmd.prompt == "boom" {
      let _ = 1 / 0
    }
    turns += 1
    f"s{cmd.session_id}#{turns}:{cmd.prompt}"
  }

  on ping_parent {
    if !parent.is_null() {
      send_after(5, noop)
    }
  }

  on noop {}
}

actor SessionManager {
  state worker: pid<SessionWorker> = null
  state bound_ok = false
  state turns = 0
  state restarts = 0
  state ticks = 0
  state last_reply = "idle"

  on boot -> bool {
    if worker.is_null() {
      let w = spawn(SessionWorker)
      worker = w
      w.monitor(on_worker_down)
      let _ = w.ask(attach(self), timeout: 500, then: on_attached)
      send_after(10, heartbeat)
    }
    true
  }

  on heartbeat {
    ticks += 1
  }

  on reply on_attached(id: req, status: int, who: pid) {
    if status == 0 && who == worker {
      bound_ok = true
      worker ! ping_parent
    }
  }

  on on_worker_down(dead: pid<SessionWorker>, reason: int) {
    if dead == worker && reason != 0 {
      restarts += 1
      let next = spawn(SessionWorker)
      worker = next
      next.monitor(on_worker_down)
      let _ = next.ask(attach(self), timeout: 500, then: on_attached)
    }
  }

  on dispatch(cmd: SessionCommand) -> bool {
    if worker.is_null() {
      false
    } else {
      let _ = worker.ask(step(cmd), timeout: 500, then: on_step_done)
      true
    }
  }

  on reply on_step_done(id: req, status: int, text: str) {
    if status == 0 {
      turns += 1
      last_reply = text
    } else {
      last_reply = f"err:{status}"
    }
  }

  on status -> SessionStatus => SessionStatus {
    alive: !worker.is_null() && bound_ok,
    turns: turns,
    restarts: restarts,
    ticks: ticks,
    last_reply: last_reply,
  }
}
```

## 类型系统

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `int` | 64 位有符号整数（`i64`） | 加/减/乘/取负/除法溢出或除零均触发受管失败，不静默回绕 |
| `bool` | 布尔值 `true` / `false` | 支持 `!`、短路 `&&` / `\|\|`、`==` / `!=` |
| `unit` / `()` | 单元值 `()` | 无返回值单向 handler 的块结果类型 |
| `str` | 不可变 UTF-8 字符串 | 单值 `0..=64 KiB`，支持字面量转义、插值 `f"..."`、`++`、内容相等比较、按 Unicode 标量值 `.len()` / `.at(i)` / `.slice(start, len)` |
| `bytes` | 不可变字节序列 | 单值 `0..=64 KiB`，支持 `bytes.fill(len, byte)`、`.len()`、`.get(i)`、`.set(i, b)`、64 位大小端读写、切片与拼接 |
| `[int]` | 不可变持久化整数链表 | 支持 `[a, b, ..tail]`、`.is_empty()`、`.head()`、`.tail()`、`.prepend(v)`；跨消息/回复最多 64 个元素 |
| `struct` | 顶层共享或 Actor 内具名不可变记录 | 名义类型等价；每 Actor 最多 32 种 schema、每种最多 8 个字段；支持具名构造与 `Struct { field: v, ..base }` 更新 |
| `pid` / `pid<Actor>` | 无类型 / 静态类型化进程引用（可空） | 接受 `null`，支持 `.is_null()` 与 `==` / `!=` 比较；裸 `pid` 可存储、比较与监控，但不可作为消息目标 |
| `req` | 异步请求关联句柄 | 用于 `.ask` 返回值与 `on reply` 完成回调匹配 |

## 状态、函数与控制流

- **多 `state` 声明**：每个 `actor` 最多声明 8 个状态字段（支持从初始表达式推导类型）。handler 执行期间对状态变量的赋值只更新候选状态；**只有 handler 正常返回时才原子提交状态与回复**，算术错误、配额耗尽或预算超时均保留旧状态。
- **表达式与语句**：换行或 `;` 分隔语句；支持 `let` 绑定、结构体字段路径更新、`if / else if / else`、`while` 循环、管道 `x |> fn_call(arg)` 与复合赋值（`+=`、`-=`、`*=`、`/=`、`%=`、`++=`）。
- **受管函数与有界递归**：Actor 内 `fn` 只访问参数、局部绑定与其他 `fn`（不直接读写 `state`），支持直接递归与互递归。每次调用前校验剩余原生栈空间与执行步数预算，并维护跨帧精确 GC 根链。

## 消息、定时器与监控语义

- **单向消息与请求入口**：
  - `on msg(args...) { ... }`（无 `->`）仅接收单向投递；
  - `on msg(args...) -> ReplyType { ... }`（含 `-> ()`）接收请求并返回回复，也可通过 `on msg -> T => expr` 简写。
- **跨 Actor 交互**：
  - `spawn(TargetActor)` 创建子进程并返回 `pid<TargetActor>`；无参 `spawn()` 派生当前 Actor 类型，`self` 指向当前进程，两者均为 `pid<SelfActor>` 类型化引用，可直接收发消息。
  - `target ! msg(args...)` 或 `target.tell(msg(args...))` 发送异步单向消息。消息目标必须是静态类型化的 `pid<Actor>`：裸 `pid` 不携带 Actor 证据，对其直接使用 `!`、`.ask` 或 `send_after` 会在编译期拒绝，而非隐式按当前 Actor 的 handler 表解析。类型化 pid 可隐式放宽存入裸 `pid` 绑定，但裸 `pid` 不可反向收窄为 `pid<Actor>`。
  - `target.ask(msg(args...), timeout: ms, then: on_done)` 发起非阻塞请求，目标完成、失败或超时后向当前 Actor 投递 `on reply on_done(id: req, status: int, value: ReplyType)` 事件。
  - pid 的 `==` / `!=` 判等对称：两个操作数类型须在任一方向上兼容（类型相同、`null` 对任意 pid、类型化 pid 对裸 `pid`）；分属不同 Actor 的 pid 不可比较。
- **延时消息、监控与 Hostcall**：
  - `send_after(delay_ms, msg(args...))` 在指定毫秒后向 `self` 投递单向消息。
  - `target.monitor(on_down_handler)`（或 `monitor(target_pid, on_down_handler)`）返回 `()`，监控目标 Actor 生命周期；若目标已退出或后续异常/正常终止，向当前 Actor 投递一次 `on_down_handler(dead: pid<TargetActor>, reason: int)` 通知。
  - `hostcall(capability, payload, timeout_ms) -> bytes` 在 handler 中受授权、配额、载荷上限与超时约束地调用宿主注册能力并返回受管 `bytes`。
- **副作用边界**：`spawn`、`!` / `.tell`、`.ask`、`send_after`、`monitor` 与 `hostcall` 在调用点立即生效并扣费；后续若当前 handler 发生受管失败，已发出的消息或创建的子进程不会撤回（不承诺跨进程事务）。

---

## 下一阶段语法演进设计（`0.1` 规划，尚未实现）

> **状态说明**：本节为 `wings-lang` 面向 `0.1` 的语法演进设计规范，**当前尚未在编译器或运行时中实现**；上方章节描述的是当前 `0.0.x` 已实现并纳入 CI 门禁的语言子集。

### 设计原则与反设计边界

1. **守住运行时不变量**：所有业务值继续保持不可变、微进程之间无共享可变内存；每个新增值类型都必须支持 O(1) 或有界步长的精确 GC 扫描与跨消息边界校验。
2. **坚持非阻塞事件模型（反设计）**：**不引入**阻塞式 `receive` 或同步 `await`。在等待远端回复期间不保留原生协程栈，确保空闲微进程 100% 归还栈池，维持低常驻内存基线。
3. **保持语言面克制（反设计）**：**不引入** trait/继承体系、宏系统、隐式类型转换或复杂生命周期标注；优先提供面向有状态 Actor 业务的高频、可静态验证语法。
4. **零历史兼容包袱**：`0.1` 特性落地后直接移除早期过渡写法（例如 `on reply` 裸 `status: int`、隐式可空 `pid<Actor> = null`、手工 `1 / 0` 触发失败等），不保留双轨语法。

### 分阶段特性规范

#### Phase 1：表达力底座（前端 / IR / LSP）

目标是在不改动 ABI 与 VM 内存模型的前提下，消除日常业务代码中的高频样板与脆弱写法：

| 特性 | 语法示例 | 语义与编译期约束 |
|---|---|---|
| `struct` 同名字段简写 | `SessionStatus { alive, turns, ..prev }` | 当字段名与当前作用域变量同名时省略 `: name`；与现有 `..base` 函数式更新完全正交 |
| 时间字面量 | `10ms`、`500ms`、`2s`、`1m` | 编译期归约为 `int` 毫秒常量并做溢出检查，可用于 `send_after`、`.ask(..., timeout: ...)` 与 `supervisor` 窗口，零运行时开销 |
| 受管失败原语 `fail` | `fail("invalid prompt")` | 替代 `let _ = 1 / 0`；返回底类型 `!`（可出现在任意表达式分支），触发受管失败、回滚未提交 `state`、保留已发副作用并附带截断诊断信息 |
| 列表遍历 `for` | `for item in items { ... }` | 只读遍历不可变链表；在前端/IR 降级为带 safepoint 检查的 `while` 循环，不分配额外迭代器对象 |

#### Phase 2：类型安全跃升（ADT、穷尽匹配与去魔数）

目标是用静态类型系统彻底消除状态机中的布尔标志位拼凑与 `status == 0` / `reason != 0` 魔数判断：

1. **代数数据类型 `enum`**：
   - 支持无负载变体与具名/位置负载变体，例如：
     ```wings
     enum WorkerState {
       Idle,
       Busy(req_id: req, started_at: int),
       Crashed(reason: ExitReason),
     }
     ```
   - 边界约束与 `struct` 对齐（schema 数量与单变体字段数有界）；受管堆上采用带 `tag` 的定长记录布局，GC 按 `tag` 精确追踪活跃引用字段。
2. **穷尽 `match` 表达式**：
   - 支持对 `enum`、`T?`、`bool`、`int` 进行模式解构与绑定，编译期强制穷尽性检查（缺失分支或不可达分支直接报错）：
     ```wings
     match res {
       Reply.Ok(text) => { turns += 1; last_reply = text }
       Reply.Timeout => { last_reply = "timeout" }
       Reply.Failed(reason) => { last_reply = f"failed:{reason}" }
       _ => { last_reply = "unavailable" }
     }
     ```
3. **通用可空类型 `T?` 与空值合并 `??`**：
   - 将当前隐式可空的 `pid<Actor> = null` 替换为适用于任意值类型的显式 `T?`（例如 `pid<SessionWorker>?`、`str?`、`int?`），支持 `null`、`if let x = opt`、`match` 与短路空值合并 `opt ?? fallback`。
4. **类型化 `Reply<T>` 与 `ExitReason`**：
   - 异步回复回调签名统一收口为 `on reply on_done(id: req, res: Reply<T>)`，内置标准枚举：
     ```wings
     enum Reply<T> {
       Ok(T),
       Timeout,
       Dead,
       Failed(ExitReason),
       MailboxFull,
     }

     enum ExitReason {
       Normal,
       Fault(str),
       OutOfMemory,
       BudgetExceeded,
       Killed,
     }
     ```
   - `monitor` 回调同步升级为 `on on_worker_down(dead: pid<SessionWorker>, reason: ExitReason)`，直接承载类型化退出原因。

#### Phase 3：工程化 — 跨文件模块系统（对应路线图 M1）

目标是将单文件脚本升级为可拆分、可复用的多文件工程，与 `build-app` 和多文件 `wings-lsp` 联动：

- **默认私有 + `pub` 导出**：顶层 `struct`、`enum`、`actor`、`fn` 默认仅当前文件可见，加 `pub` 后对外导出。
- **静态显式 `import`**：
  ```wings
  import "./types.wings" { SessionCommand, SessionStatus }
  import "./worker.wings" { SessionWorker }
  ```
- **模块图约束**：禁止循环导入；编译期按依赖图拓扑排序解析符号，模块边界不引入运行时动态加载开销。
- **工具链联动**：`wings-source` 维护多文件源表，`wings-sema` 构建跨文件符号解析，`wings-lsp` 支持跨文件跳转、补全与即时诊断，`build-app` 从入口文件自动发现并打包全部依赖 Actor。

#### Phase 4：可靠性 — 参数化启动、声明式监督与泛型列表（对应路线图 M2）

目标是消除“先 `spawn` 再发 `boot/attach`”的半初始化窗口以及手写 `monitor` 重启样板，并补齐集合类型通用性：

1. **参数化 `spawn`（构造参数）**：
   - Actor 支持在声明头部定义不可变构造参数，并直接用于 `state` 初始表达式：
     ```wings
     actor SessionWorker(owner: pid<SessionManager>) {
       state parent = owner
       state turns = 0
     }
     ```
   - 调用侧使用 `spawn(SessionWorker(self))`；构造参数按跨消息边界做值校验与配额记账，Actor 创建即进入完整有效状态。
2. **声明式 `supervisor` 树**：
   - 以语言级 `supervisor` 声明替代手写 `monitor` + 重启计数逻辑，直接编译为 `wings-vm` 现有有界重启引擎可消费的监督元数据：
     ```wings
     supervisor SessionSupervisor {
       strategy: one_for_one
       max_restarts: 5
       within: 30s

       child worker: SessionWorker(self) restart: transient
     }
     ```
   - 支持 `one_for_one` / `one_for_all` 策略与 `permanent` / `transient` / `temporary` 重启属性，重启超限时按树向上传播终止信号。
3. **泛型不可变列表 `[T]`**：
   - 将当前 `[int]` 泛化为任意受管值类型 `[T]`（如 `[str]`、`[SessionCommand]`、`[pid<SessionWorker>]`），保留不可变持久化链表语义、跨消息元素上限与精确 GC 扫描。

### 目标语法对照示例（重写 `SessionService`）

使用上述 `0.1` 语法重写本页顶部的会话服务示例（对比当前 `0.0.x` 实现）：

```wings
pub struct SessionCommand {
  session_id: int,
  prompt: str,
}

pub struct SessionStatus {
  alive: bool,
  turns: int,
  restarts: int,
  ticks: int,
  last_reply: str,
}

pub actor SessionWorker(owner: pid<SessionManager>) {
  state parent = owner
  state turns = 0

  on step(cmd: SessionCommand) -> str {
    if cmd.prompt == "boom" {
      fail("boom requested")
    }
    turns += 1
    f"s{cmd.session_id}#{turns}:{cmd.prompt}"
  }
}

pub actor SessionManager {
  state worker: pid<SessionWorker>? = null
  state turns = 0
  state restarts = 0
  state ticks = 0
  state last_reply = "idle"

  on boot -> bool {
    if worker == null {
      let w = spawn(SessionWorker(self))
      worker = w
      w.monitor(on_worker_down)
      send_after(10ms, heartbeat(1))
    }
    true
  }

  on heartbeat(delta: int) {
    ticks += delta
  }

  on dispatch(cmd: SessionCommand) -> bool {
    if let w = worker {
      w.ask(step(cmd), timeout: 500ms, then: on_step_done)
      true
    } else {
      false
    }
  }

  on reply on_step_done(id: req, res: Reply<str>) {
    match res {
      Reply.Ok(text) => {
        turns += 1
        last_reply = text
      }
      Reply.Timeout => { last_reply = "err:timeout" }
      Reply.Failed(reason) => { last_reply = f"err:{reason}" }
      _ => { last_reply = "err:unavailable" }
    }
  }

  on on_worker_down(dead: pid<SessionWorker>, reason: ExitReason) {
    match reason {
      ExitReason.Normal => {}
      _ => {
        if worker == dead {
          restarts += 1
          let next = spawn(SessionWorker(self))
          worker = next
          next.monitor(on_worker_down)
        }
      }
    }
  }

  on status -> SessionStatus => SessionStatus {
    alive: worker != null,
    turns,
    restarts,
    ticks,
    last_reply,
  }
}
```

### 分阶段实施矩阵与依赖边界

各阶段严格维持仓库无环依赖约束（`wings-lsp` 不依赖 IR/Cranelift/VM；`wings-vm` 不依赖前端/Sema/IR/Cranelift/`wings-compile`）：

| 阶段 | 对应里程碑 | 主要涉及 Crate | 核心验收标准 |
|---|---|---|---|
| Phase 1 | `0.1-alpha` | `wings-syntax`、`wings-sema`、`wings-ir`、`wings-lsp` | 字段简写、时间字面量、`fail`、`for` 全链路单测与 LSP 补全/诊断通过，不引入额外运行时分配 |
| Phase 2 | `0.1-beta` | 全编译链 + `wings-abi`、`wings-vm` | `enum` 精确 GC 根扫描验证、`match` 穷尽性静态检查、`Reply<T>` / `ExitReason` 替换裸状态码且现有示例迁移通过 |
| Phase 3 | M1 | `wings-source`、`wings-syntax`、`wings-sema`、`wings-compile`、`wings-lsp` | 多文件 `import` / `pub` 拓扑编译、循环依赖报错、跨文件 LSP 诊断与 `build-app` 多文件打包通过 |
| Phase 4 | M2 | 全编译链 + `wings-abi`、`wings-vm` | 参数化 `spawn` 边界记账、声明式 `supervisor` 树有界重启验证、`[T]` 精确 GC 与跨消息编解码通过 |
