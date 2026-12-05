use super::*;
use crate::emit::{BudgetVars, flush_budget, reload_budget};
use cranelift_codegen::ir::FuncRef;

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
