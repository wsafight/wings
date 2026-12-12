use super::*;
use crate::llvm::Variable;

/// Register-resident effective step budget (`min(remaining_steps, slice_remaining)`).
///
/// Both `ScalarContext::remaining_steps` and `ScalarContext::slice_remaining`
/// decrement by the exact same step count between runtime callbacks, so keeping
/// their minimum in LLVM SSA values (promoted from entry allocas by `mem2reg`)
/// eliminates per-safepoint and per-loop-iteration memory loads/stores to
/// `ScalarContext`. `remaining` and `slice` hold the two counter values at the
/// last flush, so flushing computes both stores from registers instead of
/// reloading memory whose contents are already known. The delta
/// `synced - current` is flushed back only at runtime callbacks, managed calls,
/// slow-path checks, and function exits.
#[derive(Clone, Copy)]
pub(super) struct BudgetVars {
    pub(super) current: Variable,
    pub(super) synced: Variable,
    remaining: Variable,
    slice: Variable,
}

/// Shrink-wrapped `ShadowFrame` descriptor whose linkage into `ScalarContext::roots`
/// is deferred until the first non-empty `publish_roots` site on a path.
#[derive(Clone, Copy)]
pub(super) struct ShadowRoots {
    pub(super) context_ptr: Value,
    pub(super) frame: Value,
    pub(super) slots: Value,
    pub(super) previous: Variable,
    pub(super) linked: Variable,
}

pub(super) fn init_budget(builder: &mut FunctionBuilder<'_>, context: Value) -> BudgetVars {
    let current = builder.declare_var(types::I64);
    let synced = builder.declare_var(types::I64);
    let remaining = builder.declare_var(types::I64);
    let slice = builder.declare_var(types::I64);
    let budget = BudgetVars {
        current,
        synced,
        remaining,
        slice,
    };
    reload_budget(builder, context, budget);
    budget
}

fn set_budget_values(
    builder: &mut FunctionBuilder<'_>,
    budget: BudgetVars,
    remaining: Value,
    slice: Value,
) {
    let effective = builder.ins().umin(remaining, slice);
    builder.def_var(budget.current, effective);
    builder.def_var(budget.synced, effective);
    builder.def_var(budget.remaining, remaining);
    builder.def_var(budget.slice, slice);
}

pub(super) fn reload_budget(builder: &mut FunctionBuilder<'_>, context: Value, budget: BudgetVars) {
    let remaining = builder.ins().load(
        types::I64,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, remaining_steps) as i32,
    );
    let slice = builder.ins().load(
        types::I64,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, slice_remaining) as i32,
    );
    set_budget_values(builder, budget, remaining, slice);
}

pub(super) fn flush_budget(
    builder: &mut FunctionBuilder<'_>,
    context: Value,
    budget: BudgetVars,
) -> Value {
    let cur = builder.use_var(budget.current);
    let synced = builder.use_var(budget.synced);
    let consumed = builder.ins().isub(synced, cur);
    let remaining = builder.use_var(budget.remaining);
    let next_remaining = builder.ins().isub(remaining, consumed);
    builder.ins().store(
        MemFlags::new(),
        next_remaining,
        context,
        std::mem::offset_of!(ScalarContext, remaining_steps) as i32,
    );
    let slice = builder.use_var(budget.slice);
    let next_slice = builder.ins().isub(slice, consumed);
    builder.ins().store(
        MemFlags::new(),
        next_slice,
        context,
        std::mem::offset_of!(ScalarContext, slice_remaining) as i32,
    );
    builder.def_var(budget.synced, cur);
    builder.def_var(budget.remaining, next_remaining);
    builder.def_var(budget.slice, next_slice);
    next_remaining
}

pub(super) fn is_pure_scalar(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::Constant(_)
            | Operation::NullPid
            | Operation::State
            | Operation::Argument(_)
            | Operation::Negate(_)
            | Operation::Compare(_, _, _)
            | Operation::Binary(_, _, _)
    )
}

/// Operations that fold their step charge forward into the next polling
/// instruction instead of emitting a standalone safepoint each.
///
/// `Loop` and `While` defer into the mandatory `EndLoop` back-edge poll, so a
/// loop iteration pays exactly one safepoint instead of three. Iteration
/// accounting stays exact: each pass through the back edge charges the full
/// deferred static count again, and only the final exit iteration skips a
/// couple of steps, bounded like any other deferral window.
pub(super) fn is_deferrable_op(operation: &Operation) -> bool {
    !is_pure_scalar(operation)
        && !matches!(
            operation,
            Operation::Call { .. }
                | Operation::EndLoop(_)
                | Operation::If(_)
                | Operation::Else(_)
                | Operation::EndIf(_)
                | Operation::PhiValue(_)
        )
}

/// Operations that may allocate, invoke GC, call another managed function, or
/// suspend via runtime callbacks, and therefore require live references to be
/// published into the `ShadowFrame` before execution. Pure O(1) read-only heap
/// operations never allocate or checkpoint and skip `publish_roots`.
pub(super) fn needs_inline_roots(operation: &Operation) -> bool {
    (is_deferrable_op(operation) || matches!(operation, Operation::Call { .. }))
        && !matches!(
            operation,
            Operation::Loop(_)
                | Operation::While(_, _)
                | Operation::RecordField { .. }
                | Operation::HeadInt(_)
                | Operation::TailInts(_)
                | Operation::HeadRef(_)
                | Operation::TailRefs(_)
                | Operation::IsEmptyInts(_)
                | Operation::BytesLen(_)
                | Operation::StringLen(_)
                | Operation::ByteAt(_, _)
                | Operation::ReadI64Be(_, _)
        )
}

pub(super) enum ScalarParams<'a> {
    Handler {
        state: Value,
        inline_args: [Value; 3],
        args_ptr: Value,
    },
    Procedure(&'a [Value]),
}

pub(super) fn emit_pure_scalar(
    builder: &mut FunctionBuilder<'_>,
    operation: &Operation,
    parameters: ScalarParams<'_>,
    registers: &[Value],
    exit: Block,
) -> Value {
    match *operation {
        Operation::Constant(value) => builder.ins().iconst(types::I64, value),
        Operation::NullPid => builder.ins().iconst(types::I64, 0),
        Operation::State => match parameters {
            ScalarParams::Handler { state, .. } => state,
            ScalarParams::Procedure(_) => unreachable!("procedures cannot read actor state"),
        },
        Operation::Argument(index) => match parameters {
            ScalarParams::Handler {
                inline_args,
                args_ptr,
                ..
            } => {
                if index < inline_args.len() {
                    inline_args[index]
                } else {
                    builder
                        .ins()
                        .load(types::I64, MemFlags::new(), args_ptr, (index * 8) as i32)
                }
            }
            ScalarParams::Procedure(args) => args[index],
        },
        Operation::Negate(value) => {
            let zero = builder.ins().iconst(types::I64, 0);
            let (result, overflow) = builder.ins().ssub_overflow(zero, registers[value]);
            fail_if_to(builder, overflow, STATUS_OVERFLOW, exit);
            result
        }
        Operation::Compare(comparison, left, right) => {
            let condition = match comparison {
                Comparison::Equal => IntCC::Equal,
                Comparison::NotEqual => IntCC::NotEqual,
                Comparison::Less => IntCC::SignedLessThan,
                Comparison::LessEqual => IntCC::SignedLessThanOrEqual,
                Comparison::Greater => IntCC::SignedGreaterThan,
                Comparison::GreaterEqual => IntCC::SignedGreaterThanOrEqual,
            };
            let result = builder
                .ins()
                .icmp(condition, registers[left], registers[right]);
            builder.ins().uextend(types::I64, result)
        }
        Operation::Binary(operator, left, right) => {
            let left = registers[left];
            let right = registers[right];
            match operator {
                Operator::Divide | Operator::Remainder => {
                    let zero = builder.ins().icmp_imm(IntCC::Equal, right, 0);
                    fail_if_to(builder, zero, STATUS_DIVISION_BY_ZERO, exit);
                    let minimum = builder.ins().icmp_imm(IntCC::Equal, left, i64::MIN);
                    let negative_one = builder.ins().icmp_imm(IntCC::Equal, right, -1);
                    let overflow = builder.ins().band(minimum, negative_one);
                    fail_if_to(builder, overflow, STATUS_OVERFLOW, exit);
                    if matches!(operator, Operator::Divide) {
                        builder.ins().sdiv(left, right)
                    } else {
                        builder.ins().srem(left, right)
                    }
                }
                _ => {
                    let (result, overflow) = match operator {
                        Operator::Add => builder.ins().sadd_overflow(left, right),
                        Operator::Subtract => builder.ins().ssub_overflow(left, right),
                        Operator::Multiply => builder.ins().smul_overflow(left, right),
                        Operator::Divide | Operator::Remainder => unreachable!(),
                    };
                    fail_if_to(builder, overflow, STATUS_OVERFLOW, exit);
                    result
                }
            }
        }
        _ => unreachable!("expected pure scalar operation"),
    }
}

/// Emits one safepoint covering `steps` straight-line operations. The caller
/// folds their cost into this single charge after observing a clean control
/// word. A slow-path poll flushes earlier charges and grants only the part of
/// the current batch affordable by both budgets; an already-pending yield
/// grants none of the current batch, matching the runtime's check-before-
/// consume order. The deferred window is bounded by `DEFER_POLL_MAX`.
#[allow(clippy::too_many_arguments)]
pub(super) fn poll_control(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    control_ptr: Value,
    budget: BudgetVars,
    slow_signature: SigRef,
    exit: Block,
    roots: Option<ShadowRoots>,
    live: &[usize],
    registers: &[Value],
    steps: i64,
) {
    debug_assert!(steps > 0);
    let poll = builder.create_block();
    builder.append_block_param(poll, types::I64);
    let continuation = builder.create_block();
    let slow_check = builder.create_block();
    builder.set_cold_block(slow_check);
    let reload_block = builder.create_block();
    builder.set_cold_block(reload_block);
    let initial_owed = builder.ins().iconst(types::I64, steps);
    builder.ins().jump(poll, &[initial_owed]);

    builder.switch_to_block(poll);
    let owed = builder.block_params(poll)[0];
    // Single aligned 32-bit control-word load (`CONTROL_CANCELLED | CONTROL_YIELD_REQUESTED`).
    // Atomic monotonic ordering keeps each poll observable to LLVM's loop
    // optimizers while lowering to an ordinary load on x86-64 and AArch64.
    let control_word = builder.ins().load_atomic(types::I32, control_ptr, 0);
    let effective = builder.use_var(budget.current);
    let clean_flags = builder.ins().icmp_imm(IntCC::Equal, control_word, 0);
    let has_budget = builder
        .ins()
        .icmp(IntCC::UnsignedGreaterThanOrEqual, effective, owed);
    let can_continue = builder.ins().band(clean_flags, has_budget);
    builder
        .ins()
        .brif(can_continue, continuation, &[], slow_check, &[]);

    builder.switch_to_block(slow_check);
    let cancel_bit = builder
        .ins()
        .band_imm(control_word, i64::from(wings_abi::CONTROL_CANCELLED));
    let cancelled = builder.ins().icmp_imm(IntCC::NotEqual, cancel_bit, 0);
    fail_if_to(builder, cancelled, STATUS_CANCELLED, exit);
    // Sequential polls stop before consuming another step when yield is
    // already pending. Flush charges from earlier fast-path polls, but do not
    // purchase the current deferred batch before entering the slow path.
    // Otherwise a request installed while suspended can execute bounded
    // straight-line work before the coroutine yields. Budget exhaustion still
    // takes precedence below, matching `runtime_checkpoint`.
    let grant = builder.ins().umin(effective, owed);
    let yield_bit = builder
        .ins()
        .band_imm(control_word, i64::from(wings_abi::CONTROL_YIELD_REQUESTED));
    let yielded = builder.ins().icmp_imm(IntCC::NotEqual, yield_bit, 0);
    let yielded = builder.ins().uextend(types::I64, yielded);
    // yield: 1 - 1 = 0; no yield: 0 - 1 = -1 (all mask bits set).
    let charge_mask = builder.ins().iadd_imm(yielded, -1);
    let grant = builder.ins().band(grant, charge_mask);
    let granted_effective = builder.ins().isub(effective, grant);
    builder.def_var(budget.current, granted_effective);
    let granted_remaining = flush_budget(builder, context, budget);
    let next_owed = builder.ins().isub(owed, grant);
    let exhausted = builder.ins().icmp_imm(IntCC::Equal, granted_remaining, 0);
    fail_if_to(builder, exhausted, STATUS_BUDGET_EXHAUSTED, exit);
    publish_roots(builder, pointer_type, roots, live, registers);
    let callback = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, slow_path) as i32,
    );
    let missing = builder.ins().icmp_imm(IntCC::Equal, callback, 0);
    fail_if_to(builder, missing, STATUS_INVALID_CONTROL, exit);
    let call = builder
        .ins()
        .call_indirect(slow_signature, callback, &[context]);
    let status = builder.inst_results(call)[0];
    // Preserve runtime budget updates on failure as well as on continuation.
    reload_budget(builder, context, budget);
    let success = builder.ins().icmp_imm(IntCC::Equal, status, 0);
    builder
        .ins()
        .brif(success, reload_block, &[], exit, &[status]);

    builder.switch_to_block(reload_block);
    builder.ins().jump(poll, &[next_owed]);

    builder.switch_to_block(continuation);
    let next_effective = builder.ins().isub(effective, owed);
    builder.def_var(budget.current, next_effective);
}

pub(super) fn publish_roots(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    roots: Option<ShadowRoots>,
    live: &[usize],
    registers: &[Value],
) {
    publish_roots_incremental(builder, pointer_type, roots, live, None, registers);
}

/// Publishes live reference registers into the function's `ShadowFrame`,
/// lazily linking the frame into `ScalarContext::roots` on first non-empty
/// publication and skipping redundant prefix stores along straight-line blocks.
pub(super) fn publish_roots_incremental(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    roots: Option<ShadowRoots>,
    live: &[usize],
    previously_published: Option<&[usize]>,
    registers: &[Value],
) {
    let Some(roots) = roots else {
        return;
    };
    if previously_published == Some(live) {
        return;
    }
    if live.is_empty() {
        let is_linked = builder.use_var(roots.linked);
        let clear_block = builder.create_block();
        builder.set_cold_block(clear_block);
        let done_block = builder.create_block();
        builder
            .ins()
            .brif(is_linked, clear_block, &[], done_block, &[]);
        builder.switch_to_block(clear_block);
        let zero = builder.ins().iconst(pointer_type, 0);
        builder.ins().store(
            MemFlags::new(),
            zero,
            roots.frame,
            std::mem::offset_of!(ShadowFrame, count) as i32,
        );
        builder.ins().jump(done_block, &[]);
        builder.switch_to_block(done_block);
        return;
    }
    let common_prefix = previously_published
        .map(|prev| {
            prev.iter()
                .zip(live.iter())
                .take_while(|(a, b)| a == b)
                .count()
        })
        .unwrap_or(0);
    for (index, register) in live.iter().enumerate().skip(common_prefix) {
        builder.ins().store(
            MemFlags::new(),
            registers[*register],
            roots.slots,
            (index * 8) as i32,
        );
    }
    if previously_published.map(<[usize]>::len) != Some(live.len()) {
        let count = builder.ins().iconst(pointer_type, live.len() as i64);
        builder.ins().store(
            MemFlags::new(),
            count,
            roots.frame,
            std::mem::offset_of!(ShadowFrame, count) as i32,
        );
    }
    if previously_published.is_some_and(|prev| !prev.is_empty()) {
        return;
    }
    let is_linked = builder.use_var(roots.linked);
    let link_block = builder.create_block();
    let after_link = builder.create_block();
    builder
        .ins()
        .brif(is_linked, after_link, &[], link_block, &[]);
    builder.switch_to_block(link_block);
    let prev = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        roots.context_ptr,
        std::mem::offset_of!(ScalarContext, roots) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        prev,
        roots.frame,
        std::mem::offset_of!(ShadowFrame, previous) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        roots.slots,
        roots.frame,
        std::mem::offset_of!(ShadowFrame, slots) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        roots.frame,
        roots.context_ptr,
        std::mem::offset_of!(ScalarContext, roots) as i32,
    );
    builder.def_var(roots.previous, prev);
    let one = builder.ins().iconst(types::I8, 1);
    builder.def_var(roots.linked, one);
    builder.ins().jump(after_link, &[]);
    builder.switch_to_block(after_link);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn call_heap(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    budget: BudgetVars,
    signature: SigRef,
    operation: u32,
    argument: Value,
    output: Value,
    exit: Block,
) -> Value {
    let callback = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, heap_call) as i32,
    );
    let missing = builder.ins().icmp_imm(IntCC::Equal, callback, 0);
    fail_if_to(builder, missing, STATUS_INVALID_CONTROL, exit);
    flush_budget(builder, context, budget);
    let operation = builder.ins().iconst(types::I32, i64::from(operation));
    let call =
        builder
            .ins()
            .call_indirect(signature, callback, &[context, operation, argument, output]);
    let status = builder.inst_results(call)[0];
    // The exit epilogue must not overwrite budget charged by a failing call.
    reload_budget(builder, context, budget);
    let success = builder.ins().icmp_imm(IntCC::Equal, status, 0);
    let continuation = builder.create_block();
    builder
        .ins()
        .brif(success, continuation, &[], exit, &[status]);
    builder.switch_to_block(continuation);
    builder.ins().load(types::I64, MemFlags::new(), output, 0)
}

pub(super) fn fail_if_to(
    builder: &mut FunctionBuilder<'_>,
    condition: Value,
    status: u32,
    exit: Block,
) {
    let continuation = builder.create_block();
    let status = builder.ins().iconst(types::I32, i64::from(status));
    builder
        .ins()
        .brif(condition, exit, &[status], continuation, &[]);
    builder.switch_to_block(continuation);
}

pub(super) fn fail_if(builder: &mut FunctionBuilder<'_>, condition: Value, status: u32) {
    let failure = builder.create_block();
    builder.set_cold_block(failure);
    let continuation = builder.create_block();
    builder
        .ins()
        .brif(condition, failure, &[], continuation, &[]);
    builder.switch_to_block(failure);
    let status = builder.ins().iconst(types::I32, i64::from(status));
    builder.ins().return_(&[status]);
    builder.switch_to_block(continuation);
}

/// Maps loop-header phi roots (`header..header + initials.len()`) back to their
/// pre-loop `initials` so a pre-header poll publishes only registers defined
/// before the loop block.
pub(super) fn remap_pre_loop_roots(
    live: &[usize],
    header: usize,
    initials: &[usize],
) -> Vec<usize> {
    let mut mapped: Vec<usize> = live
        .iter()
        .map(|&r| {
            r.checked_sub(header)
                .and_then(|s| initials.get(s).copied())
                .unwrap_or(r)
        })
        .collect();
    mapped.sort_unstable();
    mapped.dedup();
    mapped
}

/// Emits a zero-call inline fast path for reading inline fields (`0` or `1`) of
/// a 32-byte `#[repr(C)]` `RecordHeap::Slot` directly from `ScalarContext::heap_slots`,
/// falling back to `slow_fallback` on any invalid reference, layout mismatch,
/// or absent slot table.
pub(super) use super::emit_heap::{emit_heap_op, is_inline_alloc_op};

#[cfg(test)]
mod tests {
    use wings_abi::ValueType;
    use wings_ir::{Comparison, Function, Instruction, Operation, Operator};

    use super::{
        is_deferrable_op, is_inline_alloc_op, is_pure_scalar, needs_inline_roots,
        remap_pre_loop_roots,
    };

    #[test]
    fn pure_scalar_covers_exactly_the_seven_scalar_operations() {
        let positives = [
            Operation::Constant(1),
            Operation::NullPid,
            Operation::State,
            Operation::Argument(0),
            Operation::Negate(0),
            Operation::Compare(Comparison::Equal, 0, 0),
            Operation::Binary(Operator::Add, 0, 0),
        ];
        for operation in positives {
            assert!(is_pure_scalar(&operation), "{operation:?}");
        }
        let negatives = [
            Operation::EmptyInts,
            Operation::If(0),
            Operation::EndIf(vec![0]),
            Operation::PhiValue(0),
            Operation::Loop(vec![0]),
            Operation::While(0, vec![0]),
            Operation::EndLoop(vec![0]),
            Operation::SelfPid,
            Operation::Collect,
            Operation::HeadInt(0),
            Operation::BytesLen(0),
            Operation::RecordNew {
                schema: 0,
                arguments: vec![],
            },
            Operation::Call {
                function: 0,
                arguments: vec![],
            },
            Operation::StringLiteral("x".into()),
            Operation::Fail(None),
        ];
        for operation in negatives {
            assert!(!is_pure_scalar(&operation), "{operation:?}");
        }
    }

    #[test]
    fn deferrable_ops_exclude_pure_scalar_and_control_flow() {
        // Control flow and calls never defer.
        for operation in [
            Operation::If(0),
            Operation::Else(vec![0]),
            Operation::EndIf(vec![0]),
            Operation::PhiValue(0),
            Operation::EndLoop(vec![0]),
            Operation::Call {
                function: 0,
                arguments: vec![],
            },
            Operation::Constant(1),
            Operation::Binary(Operator::Add, 0, 0),
        ] {
            assert!(!is_deferrable_op(&operation), "{operation:?}");
        }
        // Heap operations, effects, and loop headers do defer.
        for operation in [
            Operation::Loop(vec![0]),
            Operation::While(0, vec![0]),
            Operation::HeadInt(0),
            Operation::PrependInt(0, 0),
            Operation::SelfPid,
            Operation::Collect,
            Operation::RecordNew {
                schema: 0,
                arguments: vec![],
            },
            Operation::ConcatStrings(0, 0),
        ] {
            assert!(is_deferrable_op(&operation), "{operation:?}");
        }
    }

    #[test]
    fn inline_roots_skip_readonly_heap_ops_and_loop_structure() {
        // Read-only O(1) heap reads and loop structure never publish roots.
        for operation in [
            Operation::Loop(vec![0]),
            Operation::While(0, vec![0]),
            Operation::RecordField { value: 0, field: 0 },
            Operation::HeadInt(0),
            Operation::TailInts(0),
            Operation::HeadRef(0),
            Operation::TailRefs(0),
            Operation::IsEmptyInts(0),
            Operation::BytesLen(0),
            Operation::StringLen(0),
            Operation::ByteAt(0, 0),
            Operation::ReadI64Be(0, 0),
        ] {
            assert!(!needs_inline_roots(&operation), "{operation:?}");
        }
        // Allocating or suspending operations do publish roots.
        for operation in [
            Operation::PrependInt(0, 0),
            Operation::EmptyInts,
            Operation::RecordNew {
                schema: 0,
                arguments: vec![],
            },
            Operation::ConcatStrings(0, 0),
            Operation::Call {
                function: 0,
                arguments: vec![],
            },
            Operation::SelfPid,
        ] {
            assert!(needs_inline_roots(&operation), "{operation:?}");
        }
        // Pure scalar operations never publish roots.
        assert!(!needs_inline_roots(&Operation::Constant(0)));
        assert!(!needs_inline_roots(&Operation::Binary(Operator::Add, 0, 0)));
    }

    #[test]
    fn inline_alloc_ops_cover_small_records_and_list_operations() {
        let function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(0),
                },
                Instruction {
                    ty: ValueType::RequestId,
                    operation: Operation::Constant(0),
                },
            ],
            state: 0,
            reply: 0,
        };
        // Records within the inline-field width are inline-allocated.
        assert!(is_inline_alloc_op(
            &function,
            &Operation::RecordNew {
                schema: 0,
                arguments: vec![0, 0],
            }
        ));
        // Records wider than the inline slot are not.
        assert!(!is_inline_alloc_op(
            &function,
            &Operation::RecordNew {
                schema: 0,
                arguments: vec![0, 0, 0],
            }
        ));
        // Any RequestId field forces the slow path.
        assert!(!is_inline_alloc_op(
            &function,
            &Operation::RecordNew {
                schema: 0,
                arguments: vec![1],
            }
        ));
        for operation in [
            Operation::PrependInt(0, 0),
            Operation::PrependRef(0, 0),
            Operation::EmptyInts,
            Operation::StringAt(0, 0),
            Operation::EqualStrings(0, 0),
        ] {
            assert!(is_inline_alloc_op(&function, &operation), "{operation:?}");
        }
        for operation in [
            Operation::Constant(0),
            Operation::HeadInt(0),
            Operation::ConcatStrings(0, 0),
            Operation::FillBytes(0, 0),
        ] {
            assert!(!is_inline_alloc_op(&function, &operation), "{operation:?}");
        }
    }

    #[test]
    fn remap_pre_loop_roots_substitutes_header_slots_with_initials() {
        // Loop header at 4 with two phi slots: registers 4 and 5 in the live
        // set map back to their pre-loop initial registers 1 and 2.
        let mapped = remap_pre_loop_roots(&[0, 4, 5, 9], 4, &[1, 2]);
        assert_eq!(mapped, vec![0, 1, 2, 9]);
    }

    #[test]
    fn remap_pre_loop_roots_deduplicates_after_substitution() {
        // If an initial register was already live alongside its header slot,
        // the substitution collapses them into one entry.
        let mapped = remap_pre_loop_roots(&[1, 4], 4, &[1]);
        assert_eq!(mapped, vec![1]);
    }

    #[test]
    fn remap_pre_loop_roots_passes_registers_outside_the_header_through() {
        // Registers below the header or beyond the phi arity stay unchanged.
        let mapped = remap_pre_loop_roots(&[0, 3, 6, 7], 4, &[1, 2]);
        assert_eq!(mapped, vec![0, 3, 6, 7]);
    }
}
