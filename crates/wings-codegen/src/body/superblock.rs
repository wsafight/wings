use super::*;
use crate::emit::{BudgetVars, ScalarParams, emit_pure_scalar, is_pure_scalar, poll_control};
use crate::sra::RecordAnalysis;

pub(super) struct SuperblockResult {
    pub(super) next_index: usize,
    pub(super) tail_polled: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_emit_superblock(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context_ptr: Value,
    control_flags: (Value, Value),
    budget: BudgetVars,
    slow_signature: SigRef,
    exit: Block,
    roots: Option<(Value, Value, Value)>,
    function: &Function,
    kind: BodyKind,
    parameters: &[Value],
    analysis: &RecordAnalysis,
    plan: &wings_ir::RootPlan,
    registers: &mut Vec<Value>,
    published_roots: &mut Option<&[usize]>,
    deferred_steps: &mut usize,
    index: usize,
) -> Option<SuperblockResult> {
    let is_superblock_op = |idx: usize| -> bool {
        is_pure_scalar(&function.instructions[idx].operation) || analysis.is_no_op_heap(idx)
    };
    if !is_superblock_op(index) {
        return None;
    }
    if *deferred_steps > 0 {
        poll_control(
            builder,
            pointer_type,
            context_ptr,
            control_flags,
            budget,
            slow_signature,
            exit,
            roots,
            &plan.at[index],
            registers,
            *deferred_steps as i64,
        );
        if *published_roots != Some(plan.at[index].as_slice()) {
            *published_roots = None;
        }
        *deferred_steps = 0;
    }
    let max_end = (index + 32).min(function.instructions.len());
    let mut end = index + 1;
    while end < max_end && is_superblock_op(end) {
        end += 1;
    }
    let is_tail = end == function.instructions.len() && (end - index) < 32;
    let total_steps = (end - index) + usize::from(is_tail);
    if total_steps < 2 {
        return None;
    }
    let (cancellation_ptr, yield_request_ptr) = control_flags;
    let cancelled = builder
        .ins()
        .load(types::I32, MemFlags::new(), cancellation_ptr, 0);
    let yielded = builder
        .ins()
        .load(types::I32, MemFlags::new(), yield_request_ptr, 0);
    let any_flag = builder.ins().bor(cancelled, yielded);
    let clean_flags = builder.ins().icmp_imm(IntCC::Equal, any_flag, 0);
    let effective = builder.use_var(budget.current);
    let enough_budget = builder.ins().icmp_imm(
        IntCC::UnsignedGreaterThanOrEqual,
        effective,
        total_steps as i64,
    );
    let can_fast = builder.ins().band(clean_flags, enough_budget);
    let fast_block = builder.create_block();
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let join_block = builder.create_block();
    for _ in index..end {
        builder.append_block_param(join_block, types::I64);
    }
    builder
        .ins()
        .brif(can_fast, fast_block, &[], slow_block, &[]);

    builder.switch_to_block(fast_block);
    registers.truncate(index);
    for offset in 0..(end - index) {
        let current = index + offset;
        let value = if let Some(target) = analysis.forwarded[current] {
            registers[target]
        } else if analysis.elided[current] {
            builder.ins().iconst(types::I64, 0)
        } else {
            emit_pure_scalar(
                builder,
                &function.instructions[current].operation,
                match kind {
                    BodyKind::Handler
                    | BodyKind::LeafHandler
                    | BodyKind::InlineLeafHandler { .. } => ScalarParams::Handler {
                        state: parameters[0],
                        inline_args: [parameters[1], parameters[2], parameters[3]],
                        args_ptr: parameters[4],
                    },
                    BodyKind::Procedure(_) => ScalarParams::Procedure(parameters),
                },
                registers,
                exit,
                Some((budget, effective, (offset + 1) as i64)),
            )
        };
        registers.push(value);
    }
    let next_effective = builder.ins().iadd_imm(effective, -(total_steps as i64));
    builder.def_var(budget.current, next_effective);
    builder.ins().jump(join_block, &registers[index..end]);

    builder.switch_to_block(slow_block);
    registers.truncate(index);
    for current in index..end {
        poll_control(
            builder,
            pointer_type,
            context_ptr,
            control_flags,
            budget,
            slow_signature,
            exit,
            roots,
            &plan.at[current],
            registers,
            1,
        );
        let value = if let Some(target) = analysis.forwarded[current] {
            registers[target]
        } else if analysis.elided[current] {
            builder.ins().iconst(types::I64, 0)
        } else {
            emit_pure_scalar(
                builder,
                &function.instructions[current].operation,
                match kind {
                    BodyKind::Handler
                    | BodyKind::LeafHandler
                    | BodyKind::InlineLeafHandler { .. } => ScalarParams::Handler {
                        state: parameters[0],
                        inline_args: [parameters[1], parameters[2], parameters[3]],
                        args_ptr: parameters[4],
                    },
                    BodyKind::Procedure(_) => ScalarParams::Procedure(parameters),
                },
                registers,
                exit,
                None,
            )
        };
        registers.push(value);
    }
    if is_tail {
        poll_control(
            builder,
            pointer_type,
            context_ptr,
            control_flags,
            budget,
            slow_signature,
            exit,
            roots,
            &plan.at[function.instructions.len()],
            registers,
            1,
        );
    }
    builder.ins().jump(join_block, &registers[index..end]);

    builder.switch_to_block(join_block);
    *published_roots = None;
    registers.truncate(index);
    registers.extend_from_slice(builder.block_params(join_block));
    Some(SuperblockResult {
        next_index: end,
        tail_polled: is_tail,
    })
}
