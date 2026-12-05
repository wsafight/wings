use super::*;
use crate::emit::{BudgetVars, flush_budget, reload_budget};
use cranelift_codegen::ir::FuncRef;

/// Returns `true` when `Operation::Call` at `index` inside a managed procedure
/// is in strict tail position (its return value flows directly to `function.reply`
/// through zero or more `Else`/`EndIf` merges with no intervening operations).
pub(super) fn is_tail_call(function: &Function, kind: BodyKind, index: usize) -> bool {
    if !matches!(kind, BodyKind::Procedure(_)) {
        return false;
    }
    let mut cur = index;
    loop {
        if cur + 1 == function.instructions.len() {
            return function.reply == cur;
        }
        match &function.instructions[cur + 1].operation {
            Operation::Else(values) if values.len() == 1 && values[0] == cur => {
                let Some(endif) = find_matching_endif(function, cur + 1) else {
                    return false;
                };
                cur = endif;
            }
            Operation::EndIf(values) if values.len() == 1 && values[0] == cur => {
                cur += 1;
            }
            _ => return false,
        }
    }
}

fn find_matching_endif(function: &Function, else_index: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, inst) in function
        .instructions
        .iter()
        .enumerate()
        .skip(else_index + 1)
    {
        match inst.operation {
            Operation::If(_) => depth += 1,
            Operation::EndIf(_) => {
                if depth == 0 {
                    return Some(idx);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

/// Emits a true zero-frame tail call (`return_call`) for a tail-position
/// managed procedure invocation, unlinking any local `ShadowFrame` and flushing
/// the step budget before transferring control.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_tail_call(
    builder: &mut FunctionBuilder<'_>,
    context_ptr: Value,
    budget: BudgetVars,
    roots: Option<(Value, Value, Value)>,
    callee: FuncRef,
    arguments: &[usize],
    registers: &[Value],
) {
    flush_budget(builder, context_ptr, budget);
    if let Some((_, _, previous)) = roots {
        builder.ins().store(
            MemFlags::new(),
            previous,
            context_ptr,
            std::mem::offset_of!(ScalarContext, roots) as i32,
        );
    }
    let args: Vec<Value> = arguments
        .iter()
        .map(|&register| registers[register])
        .collect();
    builder.ins().return_call(callee, &args);
}

/// Calls an internal managed procedure using direct register arguments and a
/// two-register `(status: I32, result: I64)` return convention, avoiding stack
/// argument marshaling and output slot spills. `ScalarContext*` is already
/// resident in Cranelift's pinned register across the call.
pub(super) fn emit_managed_call(
    builder: &mut FunctionBuilder<'_>,
    context_ptr: Value,
    budget: BudgetVars,
    callee: FuncRef,
    arguments: &[usize],
    registers: &[Value],
    exit: Block,
) -> Value {
    flush_budget(builder, context_ptr, budget);
    let args: Vec<Value> = arguments
        .iter()
        .map(|&register| registers[register])
        .collect();
    let call = builder.ins().call(callee, &args);
    let results = builder.inst_results(call);
    let status = results[0];
    let value = results[1];
    let success = builder.ins().icmp_imm(IntCC::Equal, status, 0);
    let continuation = builder.create_block();
    let failure = builder.create_block();
    builder.set_cold_block(failure);
    builder.ins().brif(success, continuation, &[], failure, &[]);
    builder.switch_to_block(failure);
    builder.ins().jump(exit, &[status]);
    builder.switch_to_block(continuation);
    reload_budget(builder, context_ptr, budget);
    value
}
