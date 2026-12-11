# Language Design (`wings-lang`)

**English** | [简体中文](zh/language.md) · [Back to Overview](../README.md) · [Architecture](architecture.md) · [Runtime](runtime.md)

`wings-lang` is a statically typed language tailored for stateful microprocesses: all business values are immutable, actors interact exclusively via asynchronous messages, there is no shared mutable memory, and handlers never block on selective `receive` or synchronous `await`.

> **Evolution Note**: During `0.0.x`, syntax and built-ins evolve directly toward clarity and conciseness without retaining legacy transitional forms.

## Complete Example: Multi-Actor Session Service

The following example (from [`examples/session-service.wings`](../examples/session-service.wings)) demonstrates shared `struct` definitions, nullable `pid<Actor>` state, `spawn`, `monitor`, `send_after`, and asynchronous `.ask` reply callbacks:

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

## Type System

| Type | Description | Bounds & Semantics |
|---|---|---|
| `int` | 64-bit signed integer (`i64`) | Checked add/sub/mul/neg/div/rem; overflow or division by zero triggers a managed fault rather than wrapping |
| `bool` | Boolean `true` / `false` | Supports `!`, short-circuit `&&` / `\|\|`, and `==` / `!=` |
| `()` | Unit value `()` | Result type of one-way handlers and unit expressions |
| `str` | Immutable UTF-8 string | `0..=64 KiB` per value; supports escapes, `f"..."` interpolation, `+`, equality, and Unicode scalar `.len()` / `.at(i)` / `.slice(start, len)` |
| `bytes` | Immutable byte buffer | `0..=64 KiB` per value; supports `b"..."`, `bytes::fill(len, byte)`, `.len()`, `.at(i)`, `.set(i, byte)`, and big-endian `.i64_at(offset)` / `.set_i64(offset, value)` |
| `[T]` | Immutable persistent list | Supports `[a, b, ..tail]`, `.is_empty()`, `.head()`, `.tail()`, and `.push(v)` for scalars, `str`, `bytes`, `struct`, `enum`, `T?`, and nested `[[T]]` with exact GC tracing; cross-actor message/reply boundaries currently accept `[int]` (up to 64 elements) |
| `struct` | Top-level shared or actor-local record | Nominal typing; up to 32 schemas per actor and 8 fields per schema; supports named literals and `Struct { field: v, ..base }` functional updates |
| `enum` | Algebraic data type (unit, tuple, named variants) | Nominal tagged union with exact GC root tracking; constructed via `Enum::Variant(...)` and destructured exhaustively with `match` |
| `T?` | Nullable optional value | Wraps any value type (including `pid<Actor>?`, `int?`, `str?`, structs, enums); accepts `null` and narrows via `if let x = opt`, `match`, or short-circuit `opt ?? fallback` |
| `pid` / `pid<Actor>` | Non-null untyped / statically typed process handle | Non-null by default (use `pid<Actor>?` for nullable handles); supports `==` / `!=`; a bare `pid` can be stored, compared and monitored but never messaged |
| `req` | Request capability | Returned by `.ask`, passed to `on reply` handlers, and supports `.cancel()`. Cannot be sent, compared, or stored in actor state or record fields |
| `Reply<T>` / `ExitReason` | Built-in completion & monitor enums | `Reply::Ok(T) \| Timeout \| Dead \| Failed \| Cancelled` for `on reply`; `ExitReason::Normal \| Failed \| Cancelled \| Killed` for `monitor` callbacks |

## Reserved Words and Names

- **Hard keywords**: `actor`, `struct`, `enum`, `pub`, `import`, `state`, `on`, `fn`, `let`, `if`, `else`, `while`, `for`, `in`, `match`, `self`, `spawn`, `null`, `true`, `false`. They cannot be identifiers.
- **Contextual syntax**: `reply` is a modifier in `on reply <handler>`, but is otherwise a valid identifier. `timeout:` and `then:` are labels in `.ask`, not global keywords. `_` is a discard or wildcard, not a binding.
- **Built-in names**: `int`, `bool`, `str`, `bytes`, `pid`, `req`, `Reply`, and `ExitReason` are reserved as type names; `fail`, `gc`, `hostcall`, and `send_after` are reserved as function names. Such names can still be value bindings: `let gc = 0` does not change what `gc()` calls. Methods like `.ask`, `.tell`, `.monitor`, and `.cancel` are not global keywords.
- **Planned declarations**: Keep `supervisor` and its policy fields contextual when declarative supervision lands. Words such as `async` and `await` are not reserved.

## State, Functions & Control Flow

- **Multiple `state` Bindings**: Each `actor` may declare up to 8 state fields (with type inference from initializers). Assignments during a handler mutate candidate state only; **state updates and replies commit atomically only on normal handler return**, preserving prior committed state on arithmetic faults, quota exhaustion, or budget cancellation.
- **Statements & Expressions**: Newlines or `;` separate statements. A final expression without `;` supplies the block's value. End it with `;` to discard the result in a `()` block, including a one-way handler, a loop body, or a branch of `if` without a final `else`. Supports `let`, nested struct field updates, `if / else if / else`, `while`, pipe expressions `x |> fn_call(arg)` (pass `x` as the first argument), and compound assignment (`+=`, `-=`, `*=`, `/=`, `%=`).
- **Managed Functions & Bounded Recursion**: Both top-level `fn` / `pub fn` and actor-local `fn` items operate on parameters, local bindings, and sibling `fn` calls (without implicitly mutating actor `state`), supporting direct and mutual recursion. Every call validates remaining native stack space and execution step budgets while maintaining exact cross-frame GC roots.
- **Field Shorthand**: `Point { x, y, ..base }` reads the in-scope `x` and `y` bindings and takes other fields from `base`.
- **Duration Literals**: `10ms`, `2s`, `1m`, and `1h` are checked `int` constants in milliseconds. They can be used wherever an `int` is expected, including timer and request timeouts.
- **Iteration**: `for item in items { ... }` traverses an immutable `[T]` list without allocating an iterator. Integer ranges `start..end` and `start..=end` exclude and include `end`, respectively. Both forms keep loop safepoints.
- **Pattern Matching & Optionals**: `match value { pattern => expr, ... }` supports integer, boolean and string literals, nested `enum` variant destructuring (`Outer::Wrap(Inner::Val(0))` / `Enum::Var(field: pat)`), nullable `T?` (`null` / binding), list patterns `[]` and `[head, ..tail]`, and `_` as a fallback. A match must cover every input; `bool`, `enum` (including variant-aggregated nested patterns), `T?`, and list matches can do so without `_`. Unreachable arms are rejected. `if let x = opt { ... }` narrows `T?` to `T`, and `opt ?? fallback` short-circuits when `opt` is non-null.
- **Managed Failure**: `fail()` and `fail("message")` have the diverging never type (`!`), so they can appear in any value-producing branch (`if`/`match` arms, `??` fallback). They raise a managed fault while leaving committed state and already-dispatched effects intact.
- **Cross-File Modules**: Top-level `struct`, `enum`, `actor`, and `fn` items are file-private by default and exported with `pub`. Files import explicit symbols via `import "./path" { ItemA, ItemB }`. `wings-compile check`, `build`, and `build-app` resolve imports topologically, reject cycles (`M003`) and private/missing imports (`M004`/`M005`), and bundle all reachable actors. Loading is bounded to import depth 64, 1,024 modules, and 32 MiB of total source; exceeding a budget reports `M009` at the importing file and span (or at the entry file for an oversized entry).
- **Editor Rename**: `wings-lsp` requires a diagnostic-free file and rejects edits that introduce errors or change which declaration a reference resolves to. Renaming a value used in field shorthand expands it to `field: new_name`.

## Messaging, Timers & Monitoring

- **One-Way Casts vs. Typed Requests**:
  - `on msg(args...) { ... }` (without `->`) accepts asynchronous one-way casts;
  - `on msg(args...) -> ReplyType { ... }` (including `-> ()`) handles request-reply calls, with `on msg -> T => expr` shorthand for single-expression handlers.
- **Cross-Actor Operations**:
  - `spawn(TargetActor)` creates a child actor and returns `pid<TargetActor>`; bare `spawn()` spawns the current actor type and `self` refers to the current actor, both typed `pid<SelfActor>` so they can always be messaged directly.
  - `target ! msg(args...)` or `target.tell(msg(args...))` enqueues a non-blocking one-way message. The target must be a statically typed `pid<Actor>`: a bare `pid` carries no actor evidence, so `!`, `.ask` and `send_after` on it are rejected at compile time rather than silently resolved against the current actor's handler table. Typed pids widen implicitly into bare `pid` bindings, but bare pids never narrow back into `pid<Actor>`.
  - `target.ask(msg(args...), timeout: ms, then: on_done)` submits a non-blocking request. Once accepted, completion is delivered to `on reply on_done(id: req, res: Reply<ReplyType>)`. Submission rejection (for example, the target's message quota is exhausted) fails at the call site and does not deliver a callback.
  - `==` / `!=` on pid values is symmetric: operands must overlap in either direction (identical types, `null` against any `pid?`, or a typed pid against bare `pid`); pids of two different actors never compare.
- **Timers, Monitors & Hostcalls**:
  - `target.send_after(delay_ms, msg(args...))` schedules a delayed one-way message. The bare form `send_after(delay_ms, msg(args...))` targets `self`.
  - `target.monitor(on_down_handler)` returns `()`, watches a target actor, and delivers `on_down_handler(dead: pid<TargetActor>, reason: ExitReason)` once if the target has already exited or terminates later.
  - `hostcall(capability, payload, timeout_ms) -> bytes` invokes an explicitly granted host callback inline on the actor worker. The callback must be bounded and nonblocking; its deadline is cooperative and cannot interrupt native code.
- **Effect Commit Boundary**: `spawn`, `!` / `.tell`, `.ask`, `send_after`, `monitor`, and `hostcall` take effect and charge quotas immediately at the call site; if the handler subsequently faults, already-dispatched messages and spawned children are not rolled back (no cross-process distributed transactions).

---

## Next-Stage Syntax Evolution Design (`0.1` Plan)

> **Status Note**: The sections above describe current `0.0.x` behavior. The sections below describe remaining work and extensions to that behavior.

### Design Principles & Non-Goals

1. **Preserve Runtime Invariants**: All business values remain immutable with zero shared mutable memory across actors; every new value representation must support bounded, exact GC root scanning and cross-message boundary validation.
2. **Keep the Non-Blocking Event Model (Non-Goal)**: Wings will **not** add blocking selective `receive` or synchronous `await`. Handlers never hold native coroutine stacks across remote waits, preserving 100% stack-pool return for idle microprocesses and keeping resident memory low.
3. **Keep the Surface Area Restrained (Non-Goal)**: Wings will **not** add traits/inheritance, macro systems, implicit type coercions, or complex lifetime annotations; syntax additions focus strictly on high-frequency, statically verifiable stateful-actor patterns.
4. **Zero Legacy Baggage**: As `0.1` features land, transitional `0.0.x` forms (raw `status: int` in `on reply`, implicitly nullable `pid<Actor> = null`, `let _ = 1 / 0` fault triggers) are removed outright rather than maintained in parallel.

### Phased Feature Specification

#### Phase 1: Ergonomic Foundation (Frontend / IR / LSP)

Completed: field shorthand, duration literals, list `for`, and the diverging never type (`!`) for `fail()` / `fail("message")`, which can appear in value-producing branches.

#### Phase 2: Type-Safety Leap (ADTs, Exhaustive Matching & No Magic Numbers)

Eliminates ad-hoc boolean flags and raw `status == 0` / `reason != 0` integer codes from actor state machines:

1. **Algebraic Data Types (`enum`)**:
   - Supports unit variants and payload variants (named or positional):
     ```wings
     enum WorkerState {
       Idle,
       Busy(started_at: int),
       Crashed(reason: ExitReason),
     }
     ```
   - Bounded by schema and field limits aligned with `struct`; stored on the managed heap as tagged fixed-layout records so the exact GC scans active reference fields by tag. A `req` remains a non-storable capability; stateful correlation needs a separate data identifier that does not authorize cancellation.
2. **Exhaustive `match` Expressions**:
   - Extends existing `match` to destructure `enum` and `T?`, with compile-time exhaustiveness and reachability checks. Enum variants use `::`, while `.` remains for instance members:
     ```wings
     match res {
       Reply::Ok(text) => { turns += 1; last_reply = text }
       Reply::Timeout => { last_reply = "timeout" }
       Reply::Cancelled => { last_reply = "cancelled" }
       Reply::Dead => { last_reply = "dead" }
       Reply::Failed(_) => { last_reply = "failed" }
     }
     ```
3. **General Nullable Types `T?` & Null Coalescing `??`**:
   - First make `pid<Actor>` non-null and use `pid<Actor>?` for nullable handles, with `if let x = opt` and `match` to narrow them. A non-null handle does not guarantee the actor is alive. Generalize to other value types (e.g. `str?`, `int?`) and short-circuit `opt ?? fallback` after PID narrowing works end to end.
4. **Typed `Reply<T>` and `ExitReason`**:
   - Replaces raw integer status codes in `on reply` with `on reply on_done(id: req, res: Reply<T>)` using built-in enums:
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
   - `Reply<T>` covers only accepted requests. Submission failures such as an exhausted message quota remain synchronous managed faults, not completion variants. Cancellation after submission races with completion and timeout; define and test which outcome wins before exposing the typed API.
   - Upgrades `monitor` down handlers to `on on_worker_down(dead: pid<SessionWorker>, reason: ExitReason)`.

#### Phase 3: Multi-File Module System (Roadmap M1)

Scales `wings-lang` from single-file programs to modular multi-file applications integrated with `build-app` and `wings-lsp`:

- **Private-by-Default + `pub` Exports**: Top-level `struct`, `enum`, `actor`, and `fn` items are file-private unless marked `pub`.
- **Static Explicit `import`**:
  ```wings
  import "./types.wings" { SessionCommand, SessionStatus }
  import "./worker.wings" { SessionWorker }
  ```
- **Acyclic Module Graph**: Import cycles are rejected at compile time; modules are resolved in topological order with zero dynamic runtime loading overhead.
- **Toolchain Integration**: Multi-file source tables in `wings-source`, cross-module resolution in `wings-sema`, cross-file go-to-definition/diagnostics in `wings-lsp`, and automatic dependency discovery from entry files in `build-app`.

#### Phase 4: Parameterized Spawn, Declarative Supervision & Generic Lists (Roadmap M2)

Eliminates post-`spawn` half-initialized windows (`boot` / `attach` handshakes), replaces manual `monitor` restart boilerplate, and generalizes list payloads:

1. **Parameterized `spawn` (Actor Constructor Arguments)**:
   - Actors declare immutable constructor parameters usable directly in `state` initializers:
     ```wings
     actor SessionWorker(owner: pid<SessionManager>) {
       state parent = owner
       state turns = 0
     }
     ```
   - Callers write `spawn(SessionWorker, self)`. Validate constructor arguments and reserve quotas before publishing the child PID; if initialization fails, publish no PID and refund the reservation.
2. **Declarative `supervisor` Trees**:
   - Replaces hand-rolled `monitor` + restart counters with declarative supervision specs. Build on `wings-vm`'s bounded restart engine and validate tree-wide restart and escalation semantics before exposing policies:
     ```wings
     supervisor SessionSupervisor {
       strategy: one_for_one
       max_restarts: 5
       within: 30s

       child worker: SessionWorker(self) restart: transient
     }
     ```
   - Supports `one_for_one` / `one_for_all` strategies and `permanent` / `transient` / `temporary` child restart policies, propagating termination upward when restart intensity exceeds the configured window.
3. **Generic Immutable Lists `[T]`**:
   - Actor-local generic `[T]` lists (including `[str]`, `[Struct]`, `[Enum]`, `[T?]`, `[[T]]`) are implemented with exact GC traversal; extending cross-actor message/reply serialization beyond `[int]` remains in Phase 4.

### Before / After Preview (`SessionService` in `0.1` Target Syntax)

Rewriting the session service example from the top of this page using the planned `0.1` syntax:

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

### Implementation Sequence & Crate Boundaries

All phases strictly preserve the acyclic workspace graph (`wings-lsp` never depends on IR/LLVM/VM; `wings-vm` never depends on frontend/sema/IR/LLVM/`wings-compile`):

| Phase | Target Milestone | Primary Crates | Status & Acceptance Criteria |
|---|---|---|---|
| Phase 1 | `0.1-alpha` | Frontend, compiler and runtime | **Completed** — `fail` diverging never type (`!`) works in value-producing branches while preserving state rollback and already-dispatched effects |
| Phase 2 | `0.1-beta` | Full compiler pipeline + `wings-abi`, `wings-vm` | **Completed** — `enum` with exact GC roots, exhaustive `match`, non-null `pid<Actor>` / nullable `T?` (`if let`, `??`), and `Reply<T>` / `ExitReason` across all examples |
| Phase 3 | M1 | `wings-source`, `wings-syntax`, `wings-sema`, `wings-compile`, `wings-lsp` | **Completed** — Topological multi-file `import`/`pub` compilation, cycle & visibility checks, and `build-app` multi-file bundling |
| Phase 4 | M2 | Full compiler pipeline + `wings-abi`, `wings-vm` | **Planned** — Quota-checked parameterized `spawn`, bounded restart verification for declarative `supervisor` trees, and exact GC / cross-message codec for `[T]` |
