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
  state parent: pid? = null

  on attach(owner: pid) -> pid {
    parent = owner
    self
  }

  on step(cmd: SessionCommand) -> str {
    if cmd.prompt == "boom" {
      fail("boom")
    }
    turns += 1
    f"s{cmd.session_id}#{turns}:{cmd.prompt}"
  }

  on ping_parent {
    if !parent.is_null() {
      send_after(5ms, noop)
    }
  }

  on noop {}
}

actor SessionManager {
  state worker: pid<SessionWorker>? = null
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
      w.ask(attach(self), timeout: 500ms, then: on_attached);
      send_after(10ms, heartbeat)
    }
    true
  }

  on heartbeat {
    ticks += 1
  }

  on reply on_attached(id: req, res: Reply<pid>) {
    if let w = worker {
      match res {
        Reply::Ok(who) => {
          if who == w {
            bound_ok = true
            w ! ping_parent
          }
        }
        _ => {}
      }
    }
  }

  on on_worker_down(dead: pid<SessionWorker>, reason: ExitReason) {
    if let w = worker {
      if dead == w {
        match reason {
          ExitReason::Normal => {}
          _ => {
            restarts += 1
            let next = spawn(SessionWorker)
            worker = next
            next.monitor(on_worker_down)
            next.ask(attach(self), timeout: 500ms, then: on_attached);
          }
        }
      }
    }
  }

  on dispatch(cmd: SessionCommand) -> bool {
    if let w = worker {
      w.ask(step(cmd), timeout: 500ms, then: on_step_done);
      true
    } else {
      false
    }
  }

  on reply on_step_done(id: req, res: Reply<str>) {
    match res {
      Reply::Ok(text) => {
        turns += 1
        last_reply = text
      }
      Reply::Timeout => { last_reply = "err:timeout" }
      Reply::Cancelled => { last_reply = "err:cancelled" }
      Reply::Dead => { last_reply = "err:dead" }
      Reply::Failed(_) => { last_reply = "err:failed" }
    }
  }

  on status -> SessionStatus => SessionStatus {
    alive: !worker.is_null() && bound_ok,
    turns,
    restarts,
    ticks,
    last_reply,
  }
}
```

## 类型系统

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `int` | 64 位有符号整数（`i64`） | 加/减/乘/取负/除法溢出或除零均触发受管失败，不静默回绕 |
| `bool` | 布尔值 `true` / `false` | 支持 `!`、短路 `&&` / `\|\|`、`==` / `!=` |
| `()` | 单元值 `()` | 单向 handler 和单元表达式的结果类型 |
| `str` | 不可变 UTF-8 字符串 | 单值 `0..=64 KiB`，支持字面量转义、插值 `f"..."`、`+` 拼接、内容相等比较、按 Unicode 标量值 `.len()` / `.at(i)` / `.slice(start, len)` |
| `bytes` | 不可变字节序列 | 单值 `0..=64 KiB`，支持 `b"..."`、`bytes::fill(len, byte)`、`.len()`、`.at(i)`、`.set(i, byte)`，以及大端 `.i64_at(offset)` / `.set_i64(offset, value)` |
| `[T]` | 不可变持久化泛型链表 | 支持标量、`str`、`bytes`、`struct`、`enum`、`T?` 及嵌套 `[[T]]`，提供 `[a, b, ..tail]`、`.is_empty()`、`.head()`、`.tail()`、`.push(v)` 与精确 GC 扫描；跨 Actor 消息/回复边界当前限 `[int]`（最多 64 个元素） |
| `struct` | 顶层共享或 Actor 内具名不可变记录 | 名义类型等价；每 Actor 最多 32 种 schema、每种最多 8 个字段；支持具名构造与 `Struct { field: v, ..base }` 更新 |
| `enum` | 代数数据类型（单元、元组、具名变体） | 名义标签联合体，支持精确 GC 根追踪；通过 `Enum::Variant(...)` 构造并用 `match` 穷尽解构 |
| `T?` | 通用可空类型 | 可包装任意值类型（含 `pid<Actor>?`、`int?`、`str?`、结构体、枚举）；接受 `null`，支持 `if let x = opt`、`match` 与短路 `opt ?? fallback` |
| `pid` / `pid<Actor>` | 非空无类型 / 静态类型化进程引用 | 默认非空（可空句柄显式写 `pid<Actor>?`）；支持 `==` / `!=`；裸 `pid` 可存储、比较与监控，但不可作为消息目标 |
| `req` | 请求能力句柄 | 由 `.ask` 返回，也作为 `on reply` 回调参数，支持 `.cancel()`。不可发送、比较或存入 Actor 状态和记录字段 |
| `Reply<T>` / `ExitReason` | 内置请求回复与监控退出枚举 | `on reply` 接收 `Reply::Ok(T) \| Timeout \| Dead \| Failed \| Cancelled`；`monitor` 回调接收 `ExitReason::Normal \| Failed \| Cancelled \| Killed` |

## 保留字与内置名称

- **全局保留字**：`actor`、`struct`、`enum`、`pub`、`import`、`state`、`on`、`fn`、`let`、`if`、`else`、`while`、`for`、`in`、`match`、`self`、`spawn`、`null`、`true`、`false`。这些词不能用作标识符。
- **上下文语法**：`reply` 只在 `on reply <handler>` 中是修饰词，其他位置仍可作为标识符。`timeout:` 和 `then:` 是 `.ask` 的参数标签，不是全局保留字。`_` 用于丢弃值或匹配任意值，不创建绑定。
- **内置名称**：`int`、`bool`、`str`、`bytes`、`pid`、`req`、`Reply`、`ExitReason` 只在类型命名空间保留；`fail`、`gc`、`hostcall`、`send_after` 是保留的函数名。这些词仍可作为值名称，例如 `let gc = 0` 不改变 `gc()` 调用的含义。`.ask`、`.tell`、`.monitor`、`.cancel` 等方法名不全局保留。
- **规划中的声明**：`supervisor` 及策略字段将在声明式监督落地时只在对应语法位置生效。`async`、`await` 等不提前保留。

## 状态、函数与控制流

- **多 `state` 声明**：每个 `actor` 最多声明 8 个状态字段（支持从初始表达式推导类型）。handler 执行期间对状态变量的赋值只更新候选状态；**只有 handler 正常返回时才原子提交状态与回复**，算术错误、配额耗尽或预算超时均保留旧状态。
- **表达式与语句**：换行或 `;` 分隔语句；不带 `;` 的末尾表达式提供块的结果。单向 handler、循环体和没有最终 `else` 的 `if` 分支都要求结果为 `()`；要丢弃末尾表达式的值，在末尾写 `;`。支持 `let` 绑定、结构体字段路径更新、`if / else if / else`、`while`、管道 `x |> fn_call(arg)`（将 `x` 作为第一个参数）与复合赋值（`+=`、`-=`、`*=`、`/=`、`%=`）。
- **受管函数与有界递归**：支持顶层 `fn` / `pub fn` 与 Actor 内 `fn`，只访问参数、局部绑定与其他 `fn`（不直接读写 `state`），支持直接递归与互递归。每次调用前校验剩余原生栈空间与执行步数预算，并维护跨帧精确 GC 根链。
- **同名字段简写**：`Point { x, y, ..base }` 读取当前作用域的 `x`、`y` 绑定，其余字段沿用 `base`。
- **时间字面量**：`10ms`、`2s`、`1m` 和 `1h` 在编译期转换为带溢出检查的毫秒 `int` 常量，可用于定时器、请求超时及其他接受 `int` 的位置。
- **遍历**：`for item in items { ... }` 遍历不可变泛型列表 `[T]`，不分配迭代器。整数区间 `start..end` 不含终点，`start..=end` 包含终点。这两类循环都保留 safepoint。
- **模式匹配与可空收窄**：`match value { pattern => expr, ... }` 支持整数、布尔、字符串字面量、嵌套 `enum` 变体解构（`Outer::Wrap(Inner::Val(0))` / `Enum::Var(field: pat)`）、可空 `T?`（`null` 与绑定）、列表模式 `[]` 与 `[head, ..tail]`，以及兜底模式 `_`。匹配必须覆盖所有输入；`bool`、`enum`（含按变体聚合的嵌套模式）、`T?` 与列表均可在无 `_` 时实现穷尽，不可达分支会报错。`if let x = opt { ... }` 用于安全收窄 `T?`，`opt ?? fallback` 提供短路空值合并。
- **受管失败**：`fail()` 和 `fail("消息")` 具有发散 never 类型（`!`），可用于任意产生值的分支（如 `if`/`match` 分支或 `??` 右侧），触发受管错误并保留已提交状态与已发出副作用。
- **跨文件模块**：顶层 `struct`、`enum`、`actor`、`fn` 默认仅当前文件可见，标记 `pub` 后可被其他文件通过 `import "./path" { ItemA, ItemB }` 显式导入。`wings-compile check` / `build` / `build-app` 按拓扑顺序解析模块，拦截循环导入（`M003`）与私有/缺失导入（`M004`/`M005`），并将可达 Actor 统一打包。加载预算为导入深度 64、最多 1,024 个模块、源码总量 32 MiB；超限时在导入方文件与 span 报告 `M009`（入口自身超限则归因于入口文件）。
- **编辑器重命名**：`wings-lsp` 要求当前文件无诊断；如果修改会引入错误或使引用指向其他声明，则拒绝重命名。重命名字段简写引用的变量时，自动展开为 `field: new_name`。

## 消息、定时器与监控语义

- **单向消息与请求入口**：
  - `on msg(args...) { ... }`（无 `->`）仅接收单向投递；
  - `on msg(args...) -> ReplyType { ... }`（含 `-> ()`）接收请求并返回回复，也可通过 `on msg -> T => expr` 简写。
- **跨 Actor 交互**：
  - `spawn(TargetActor)` 创建子进程并返回 `pid<TargetActor>`；无参 `spawn()` 派生当前 Actor 类型，`self` 指向当前进程，两者均为 `pid<SelfActor>` 类型化引用，可直接收发消息。
  - `target ! msg(args...)` 或 `target.tell(msg(args...))` 发送异步单向消息。消息目标必须是静态类型化的 `pid<Actor>`：裸 `pid` 不携带 Actor 证据，对其直接使用 `!`、`.ask` 或 `send_after` 会在编译期拒绝，而非隐式按当前 Actor 的 handler 表解析。类型化 pid 可隐式放宽存入裸 `pid` 绑定，但裸 `pid` 不可反向收窄为 `pid<Actor>`。
  - `target.ask(msg(args...), timeout: ms, then: on_done)` 提交非阻塞请求。请求受理后的结果投递给 `on reply on_done(id: req, res: Reply<ReplyType>)`。提交被拒绝（例如目标消息配额已用尽）时，调用点触发受管失败，不会投递完成回调。
  - pid 的 `==` / `!=` 判等对称：两个操作数类型须在任一方向上兼容（类型相同、`null` 对任意 `pid?`、类型化 pid 对裸 `pid`）；分属不同 Actor 的 pid 不可比较。
- **延时消息、监控与 Hostcall**：
  - `target.send_after(delay_ms, msg(args...))` 调度延时单向消息；省略接收者的 `send_after(delay_ms, msg(args...))` 以 `self` 为目标。
  - `target.monitor(on_down_handler)` 返回 `()`，监控目标 Actor 生命周期；若目标已退出或后续异常/正常终止，向当前 Actor 投递一次 `on_down_handler(dead: pid<TargetActor>, reason: ExitReason)` 通知。
  - `hostcall(capability, payload, timeout_ms) -> bytes` 在 Actor worker 上直接调用显式授权的宿主回调。回调自身必须有界且不阻塞；超时依赖协作式检查，不能强制打断原生代码。
- **副作用边界**：`spawn`、`!` / `.tell`、`.ask`、`send_after`、`monitor` 与 `hostcall` 在调用点立即生效并扣费；后续若当前 handler 发生受管失败，已发出的消息或创建的子进程不会撤回（不承诺跨进程事务）。

---

## 下一阶段语法演进设计（`0.1` 规划）

> **状态说明**：上方章节描述 `0.0.x` 当前行为；下方列出尚未完成的工作和计划扩展。

### 设计原则与反设计边界

1. **守住运行时不变量**：所有业务值继续保持不可变、微进程之间无共享可变内存；每个新增值类型都必须支持 O(1) 或有界步长的精确 GC 扫描与跨消息边界校验。
2. **坚持非阻塞事件模型（反设计）**：**不引入**阻塞式 `receive` 或同步 `await`。在等待远端回复期间不保留原生协程栈，确保空闲微进程 100% 归还栈池，维持低常驻内存基线。
3. **保持语言面克制（反设计）**：**不引入** trait/继承体系、宏系统、隐式类型转换或复杂生命周期标注；优先提供面向有状态 Actor 业务的高频、可静态验证语法。
4. **零历史兼容包袱**：`0.1` 特性落地后直接移除早期过渡写法（例如 `on reply` 裸 `status: int`、隐式可空 `pid<Actor> = null`、手工 `1 / 0` 触发失败等），不保留双轨语法。

### 分阶段特性规范

#### Phase 1：表达力底座（前端 / IR / LSP）

已完成：同名字段简写、时间字面量、列表 `for`，以及 `fail()` / `fail("消息")` 的发散 never 类型（`!`），可出现在产生值的分支中。

#### Phase 2：类型安全跃升（ADT、穷尽匹配与去魔数）

目标是用静态类型系统彻底消除状态机中的布尔标志位拼凑与 `status == 0` / `reason != 0` 魔数判断：

1. **代数数据类型 `enum`**：
   - 支持无负载变体与具名/位置负载变体，例如：
     ```wings
     enum WorkerState {
       Idle,
       Busy(started_at: int),
       Crashed(reason: ExitReason),
     }
     ```
   - 边界约束与 `struct` 对齐（schema 数量与单变体字段数有界）；受管堆上采用带 `tag` 的定长记录布局，GC 按 `tag` 精确追踪活跃引用字段。`req` 仍是不能存储的能力句柄；需要跨 handler 关联请求时，应另设计不授予取消权限的数据标识。
2. **穷尽 `match` 表达式**：
   - 扩展现有 `match`，支持解构 `enum` 和 `T?`，并在编译期检查穷尽性与可达性。枚举变体用 `::`，`.` 留给实例成员：
     ```wings
     match res {
       Reply::Ok(text) => { turns += 1; last_reply = text }
       Reply::Timeout => { last_reply = "timeout" }
       Reply::Cancelled => { last_reply = "cancelled" }
       Reply::Dead => { last_reply = "dead" }
       Reply::Failed(_) => { last_reply = "failed" }
     }
     ```
3. **通用可空类型 `T?` 与空值合并 `??`**：
   - 先让 `pid<Actor>` 表示非空句柄，用 `pid<Actor>?` 表示可空句柄，并由 `if let x = opt` 或 `match` 收窄。句柄非空不代表 Actor 仍存活。PID 收窄贯通后，再扩展到 `str?`、`int?` 等其他值类型和短路空值合并 `opt ?? fallback`。
4. **类型化 `Reply<T>` 与 `ExitReason`**：
   - 异步回复回调签名统一收口为 `on reply on_done(id: req, res: Reply<T>)`，内置标准枚举：
     ```wings
     enum Reply<T> {
       Ok(T),
       Timeout,
       Dead,
       Failed(ExitReason),
       Cancelled,
     }

     enum ExitReason {
       Normal,
       Fault(str),
       OutOfMemory,
       BudgetExceeded,
       Killed,
     }
     ```
   - `Reply<T>` 只描述已受理请求的结果。消息配额耗尽等提交失败仍在调用点触发受管失败，不是完成结果。受理后，取消与完成、超时可能竞争；在开放类型化 API 前确定胜出规则并验证。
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
   - 调用侧使用 `spawn(SessionWorker, self)`；先校验构造参数、预留配额并完成初始化，再发布子 Actor 的 PID。初始化失败时不发布 PID，退还预留配额。
2. **声明式 `supervisor` 树**：
   - 以语言级 `supervisor` 声明替代手写 `monitor` 和重启计数。在 `wings-vm` 有界重启引擎上扩展整棵树的重启与失败传播语义，验证后再开放各项策略：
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
   - Actor 内泛型不可变列表 `[T]`（含 `[str]`、`[Struct]`、`[Enum]`、`[T?]`、`[[T]]`）及精确 GC 扫描已落地；非 `[int]` 列表的跨 Actor 消息/回复序列化保留在 Phase 4 推进。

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
      let w = spawn(SessionWorker, self)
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
      w.ask(step(cmd), timeout: 500ms, then: on_step_done);
      true
    } else {
      false
    }
  }

  on reply on_step_done(id: req, res: Reply<str>) {
    match res {
      Reply::Ok(text) => {
        turns += 1
        last_reply = text
      }
      Reply::Timeout => { last_reply = "err:timeout" }
      Reply::Cancelled => { last_reply = "err:cancelled" }
      Reply::Dead => { last_reply = "err:dead" }
      Reply::Failed(_) => { last_reply = "err:failed" }
    }
  }

  on on_worker_down(dead: pid<SessionWorker>, reason: ExitReason) {
    if let current = worker {
      if current == dead {
        worker = null
        match reason {
          ExitReason::Normal => {}
          _ => {
            restarts += 1
            let next = spawn(SessionWorker, self)
            worker = next
            next.monitor(on_worker_down)
          }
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

各阶段严格维持仓库无环依赖约束（`wings-lsp` 不依赖 IR/LLVM/VM；`wings-vm` 不依赖前端/Sema/IR/LLVM/`wings-compile`）：

| 阶段 | 对应里程碑 | 主要涉及 Crate | 当前状态与验收标准 |
|---|---|---|---|
| Phase 1 | `0.1-alpha` | 前端、编译器与运行时 | **已完成** — `fail` 发散 never 类型（`!`）可用于产生值的分支，并保留状态回滚与已发副作用 |
| Phase 2 | `0.1-beta` | 全编译链 + `wings-abi`、`wings-vm` | **已完成** — `enum` 精确 GC 根扫描、`match` 穷尽性检查、非空 `pid<Actor>` / 可空 `T?`（`if let`/`??`）及 `Reply<T>` / `ExitReason` 全示例迁移 |
| Phase 3 | M1 | `wings-source`、`wings-syntax`、`wings-sema`、`wings-compile`、`wings-lsp` | **已完成** — 多文件 `import` / `pub` 拓扑编译、循环依赖与可见性检查，以及 `build-app` 多文件打包 |
| Phase 4 | M2 | 全编译链 + `wings-abi`、`wings-vm` | **规划中** — 参数化 `spawn` 边界记账、声明式 `supervisor` 树有界重启验证、`[T]` 精确 GC 与跨消息编解码 |
