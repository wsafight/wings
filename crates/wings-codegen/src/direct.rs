use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlags, condcodes::IntCC, types};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{Linkage, Module};
use cranelift_object::ObjectModule;
use wings_abi::{STATUS_BUDGET_EXHAUSTED, STATUS_CANCELLED};
use wings_ir::Function;

use crate::emit::{emit_pure_scalar, is_pure_scalar};
use crate::sra::RecordAnalysis;

/// Compiles a specialized zero-context direct entry for pure-scalar,
/// branch-free handlers (`DirectScalarEntry`).
///
/// Compared to `wings_scalar_handler_N`, this entry:
/// - avoids `ScalarContext` construction (112 bytes),
/// - performs a single `atomic_load` on `cancellation` (no `yield_request`),
/// - maintains a single `budget` value instead of `remaining_steps` +
///   `slice_remaining`, and
/// - omits `ShadowFrame` setup and native stack-limit checks (already proven
///   bounded by `DirectSummary`).
pub(super) fn try_compile_direct_scalar(
    module: &mut ObjectModule,
    symbol: &str,
    function: &Function,
) -> Result<bool, String> {
    let analysis = RecordAnalysis::analyze(function);
    let pure_straight_line = function
        .instructions
        .iter()
        .enumerate()
        .all(|(index, inst)| is_pure_scalar(&inst.operation) || analysis.is_no_op_heap(index));
    if !pure_straight_line {
        return Ok(false);
    }

    let pointer_type = module.target_config().pointer_type();
    let mut context = module.make_context();
    context.func.signature.params = vec![
        AbiParam::new(types::I64),
        AbiParam::new(pointer_type),
        AbiParam::new(pointer_type),
        AbiParam::new(pointer_type),
        AbiParam::new(pointer_type),
    ];
    context.func.signature.returns = vec![AbiParam::new(types::I32)];
    let identifier = module
        .declare_function(symbol, Linkage::Export, &context.func.signature)
        .map_err(|error| error.to_string())?;

    let mut builder_context = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let params = builder.block_params(entry).to_vec();
    let state_param = params[0];
    let args_ptr = params[1];
    let output_ptr = params[2];
    let cancellation_ptr = params[3];
    let budget_ptr = params[4];

    let exit = builder.create_block();
    builder.append_block_param(exit, types::I32);

    let cancelled_val = builder
        .ins()
        .atomic_load(types::I32, MemFlags::new(), cancellation_ptr);
    let is_cancelled = builder.ins().icmp_imm(IntCC::NotEqual, cancelled_val, 0);
    let cancel_block = builder.create_block();
    builder.set_cold_block(cancel_block);
    let check_budget = builder.create_block();
    builder
        .ins()
        .brif(is_cancelled, cancel_block, &[], check_budget, &[]);

    builder.switch_to_block(cancel_block);
    let cancel_status = builder
        .ins()
        .iconst(types::I32, i64::from(STATUS_CANCELLED));
    builder.ins().jump(exit, &[cancel_status]);

    builder.switch_to_block(check_budget);
    let total_steps = (function.instructions.len() + 1) as i64;
    let budget = builder
        .ins()
        .load(types::I64, MemFlags::new(), budget_ptr, 0);
    let has_budget = builder
        .ins()
        .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, budget, total_steps);
    let body_block = builder.create_block();
    let exhausted_block = builder.create_block();
    builder.set_cold_block(exhausted_block);
    builder
        .ins()
        .brif(has_budget, body_block, &[], exhausted_block, &[]);

    builder.switch_to_block(exhausted_block);
    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().store(MemFlags::new(), zero, budget_ptr, 0);
    let exhausted_status = builder
        .ins()
        .iconst(types::I32, i64::from(STATUS_BUDGET_EXHAUSTED));
    builder.ins().jump(exit, &[exhausted_status]);

    builder.switch_to_block(body_block);
    let scalar_params = [state_param, args_ptr];
    let mut registers = Vec::with_capacity(function.instructions.len());
    for (index, instruction) in function.instructions.iter().enumerate() {
        let value = if let Some(target) = analysis.forwarded[index] {
            registers[target]
        } else if analysis.elided[index] {
            builder.ins().iconst(types::I64, 0)
        } else {
            let fault_exit = builder.create_block();
            builder.set_cold_block(fault_exit);
            builder.append_block_param(fault_exit, types::I32);
            let value = emit_pure_scalar(
                &mut builder,
                &instruction.operation,
                &scalar_params,
                &registers,
                fault_exit,
                None,
            );
            let next_block = builder.create_block();
            builder.ins().jump(next_block, &[]);

            builder.switch_to_block(fault_exit);
            let fault_status = builder.block_params(fault_exit)[0];
            let next_budget = builder.ins().iadd_imm(budget, -((index + 1) as i64));
            builder
                .ins()
                .store(MemFlags::new(), next_budget, budget_ptr, 0);
            builder.ins().jump(exit, &[fault_status]);

            builder.switch_to_block(next_block);
            value
        };
        registers.push(value);
    }

    let remaining = builder.ins().iadd_imm(budget, -total_steps);
    builder
        .ins()
        .store(MemFlags::new(), remaining, budget_ptr, 0);
    builder
        .ins()
        .store(MemFlags::new(), registers[function.state], output_ptr, 0);
    builder
        .ins()
        .store(MemFlags::new(), registers[function.reply], output_ptr, 8);
    let ok_status = builder.ins().iconst(types::I32, 0);
    builder.ins().jump(exit, &[ok_status]);

    builder.switch_to_block(exit);
    let status = builder.block_params(exit)[0];
    builder.ins().return_(&[status]);
    builder.seal_all_blocks();
    builder.finalize();

    module
        .define_function(identifier, &mut context)
        .map_err(|error| error.to_string())?;
    Ok(true)
}
