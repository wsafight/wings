mod calls;
mod effects;
mod frame;
mod literals;

use super::*;
use crate::emit::{
    ScalarParams, emit_heap_op, emit_pure_scalar, init_budget, is_deferrable_op,
    is_inline_alloc_op, is_pure_scalar, needs_inline_roots, poll_control,
    publish_roots_incremental,
};

#[derive(Clone, Copy)]
pub(super) enum BodyKind {
    Handler,
    Procedure(usize),
}

pub(super) fn compile_body(
    module: &mut ObjectModule,
    name: &str,
    function: &Function,
    kind: BodyKind,
    max_frame_bytes: u32,
    procedures: &[FuncId],
) -> Result<(FuncId, u32), String> {
    let mut context = module.make_context();
    let pointer_type = module.target_config().pointer_type();
    match kind {
        BodyKind::Handler => {
            context.func.signature.params = vec![
                AbiParam::new(types::I64),
                AbiParam::new(pointer_type),
                AbiParam::new(pointer_type),
            ];
            context.func.signature.returns = vec![AbiParam::new(types::I32)];
        }
        BodyKind::Procedure(arity) => {
            context.func.signature.params = vec![AbiParam::new(types::I64); arity];
            context.func.signature.returns =
                vec![AbiParam::new(types::I32), AbiParam::new(types::I64)];
        }
    }
    let identifier = module
        .declare_function(
            &format!("{name}_body"),
            Linkage::Local,
            &context.func.signature,
        )
        .map_err(|error| error.to_string())?;
    let callees: Vec<_> = procedures
        .iter()
        .map(|identifier| module.declare_func_in_func(*identifier, &mut context.func))
        .collect();
    let literals = literals::declare_literals(module, &mut context.func, function)?;
    let mut builder_context = FunctionBuilderContext::new();
    let analysis = crate::sra::RecordAnalysis::analyze(function);
    let mut plan = function.root_plan();
    analysis.rewrite_root_plan(function, &mut plan);
    let uses_heap = function
        .instructions
        .iter()
        .enumerate()
        .any(|(index, instruction)| {
            !analysis.is_no_op_heap(index) && frame::is_heap_op(&instruction.operation)
        });
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let (slow_signature, heap_signature, effect_signature) =
        frame::import_runtime_signatures(module, &mut builder, pointer_type);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let parameters = builder.block_params(entry).to_vec();
    let context_ptr = builder.ins().get_pinned_reg(pointer_type);
    let readonly = MemFlags::new().with_readonly();
    let cancellation_ptr = builder.ins().load(
        pointer_type,
        readonly,
        context_ptr,
        std::mem::offset_of!(ScalarContext, cancellation) as i32,
    );
    let yield_request_ptr = builder.ins().load(
        pointer_type,
        readonly,
        context_ptr,
        std::mem::offset_of!(ScalarContext, yield_request) as i32,
    );
    let control_flags = (cancellation_ptr, yield_request_ptr);
    let budget = init_budget(&mut builder, context_ptr);
    let exit = builder.create_block();
    builder.append_block_param(exit, types::I32);
    let roots = frame::setup_shadow_roots(&mut builder, pointer_type, context_ptr, plan.capacity);
    let heap_output = uses_heap.then(|| {
        let slot = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            if function
                .instructions
                .iter()
                .enumerate()
                .any(|(index, instruction)| {
                    !analysis.elided[index]
                        && matches!(instruction.operation, Operation::RecordNew { .. })
                })
            {
                80
            } else {
                24
            },
            3,
        ));
        builder.ins().stack_addr(pointer_type, slot, 0)
    });
    let effect_arguments = function
        .instructions
        .iter()
        .any(|instruction| effects::is_effect_op(&instruction.operation))
        .then(|| {
            let slot = builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                64 * 8 + EFFECT_ARGUMENT_OFFSET as u32,
                3,
            ));
            builder.ins().stack_addr(pointer_type, slot, 0)
        });
    let mut registers = Vec::new();
    let mut branches = Vec::new();
    let mut loops = Vec::new();
    // Straight-line operations that own no internal branch or suspension do
    // not need a safepoint of their own: their step charge folds forward into
    // the next poll-carrying instruction, which charges `deferred + 1` once.
    // The window is capped so a long run of sends or allocations cannot defer
    // flag observation without bound.
    const DEFER_POLL_MAX: usize = 16;
    let mut deferred_steps = 0usize;
    let mut published_roots: Option<&[usize]> = Some(&[]);
    let mut index = 0;
    let mut tail_polled = false;
    let is_superblock_op = |idx: usize| -> bool {
        is_pure_scalar(&function.instructions[idx].operation) || analysis.is_no_op_heap(idx)
    };
    while index < function.instructions.len() {
        if is_superblock_op(index) {
            if deferred_steps > 0 {
                poll_control(
                    &mut builder,
                    pointer_type,
                    context_ptr,
                    control_flags,
                    budget,
                    slow_signature,
                    exit,
                    roots,
                    &plan.at[index],
                    &registers,
                    deferred_steps as i64,
                );
                if published_roots != Some(plan.at[index].as_slice()) {
                    published_roots = None;
                }
                deferred_steps = 0;
            }
            let max_end = (index + 32).min(function.instructions.len());
            let mut end = index + 1;
            while end < max_end && is_superblock_op(end) {
                end += 1;
            }
            let is_tail = end == function.instructions.len() && (end - index) < 32;
            let total_steps = (end - index) + usize::from(is_tail);
            if total_steps >= 2 {
                let cancelled =
                    builder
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
                            &mut builder,
                            &function.instructions[current].operation,
                            match kind {
                                BodyKind::Handler => ScalarParams::Handler {
                                    state: parameters[0],
                                    args_ptr: parameters[1],
                                },
                                BodyKind::Procedure(_) => ScalarParams::Procedure(&parameters),
                            },
                            &registers,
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
                        &mut builder,
                        pointer_type,
                        context_ptr,
                        control_flags,
                        budget,
                        slow_signature,
                        exit,
                        roots,
                        &plan.at[current],
                        &registers,
                        1,
                    );
                    let value = if let Some(target) = analysis.forwarded[current] {
                        registers[target]
                    } else if analysis.elided[current] {
                        builder.ins().iconst(types::I64, 0)
                    } else {
                        emit_pure_scalar(
                            &mut builder,
                            &function.instructions[current].operation,
                            match kind {
                                BodyKind::Handler => ScalarParams::Handler {
                                    state: parameters[0],
                                    args_ptr: parameters[1],
                                },
                                BodyKind::Procedure(_) => ScalarParams::Procedure(&parameters),
                            },
                            &registers,
                            exit,
                            None,
                        )
                    };
                    registers.push(value);
                }
                if is_tail {
                    poll_control(
                        &mut builder,
                        pointer_type,
                        context_ptr,
                        control_flags,
                        budget,
                        slow_signature,
                        exit,
                        roots,
                        &plan.at[function.instructions.len()],
                        &registers,
                        1,
                    );
                }
                builder.ins().jump(join_block, &registers[index..end]);

                builder.switch_to_block(join_block);
                published_roots = None;
                registers.truncate(index);
                registers.extend_from_slice(builder.block_params(join_block));
                index = end;
                if is_tail {
                    tail_polled = true;
                }
                continue;
            }
        }
        let instruction = &function.instructions[index];
        let early_count = match instruction.operation {
            Operation::Loop(ref initials) => {
                let header = builder.create_block();
                let after = builder.create_block();
                let arity = initials.len();
                for _ in 0..arity {
                    builder.append_block_param(header, types::I64);
                    builder.append_block_param(after, types::I64);
                }
                let args: Vec<Value> = initials.iter().map(|&reg| registers[reg]).collect();
                builder.ins().jump(header, &args);
                builder.switch_to_block(header);
                published_roots = None;
                loops.push((header, after, index, arity));
                registers.extend_from_slice(builder.block_params(header));
                arity
            }
            Operation::EndIf(ref values) => {
                let (_, merge_block) = branches.pop().ok_or("missing validated branch")?;
                let args: Vec<Value> = values.iter().map(|&reg| registers[reg]).collect();
                builder.ins().jump(merge_block, &args);
                builder.switch_to_block(merge_block);
                published_roots = None;
                registers.extend_from_slice(builder.block_params(merge_block));
                values.len()
            }
            _ => 0usize,
        };
        let no_op_heap = analysis.is_no_op_heap(index);
        if (is_deferrable_op(&instruction.operation) || no_op_heap)
            && deferred_steps < DEFER_POLL_MAX
        {
            deferred_steps += 1;
        } else {
            poll_control(
                &mut builder,
                pointer_type,
                context_ptr,
                control_flags,
                budget,
                slow_signature,
                exit,
                roots,
                &plan.at[index],
                &registers,
                (deferred_steps + 1) as i64,
            );
            if published_roots != Some(plan.at[index].as_slice()) {
                published_roots = None;
            }
            deferred_steps = 0;
        }
        if no_op_heap {
            let value = if let Some(target) = analysis.forwarded[index] {
                registers[target]
            } else {
                builder.ins().iconst(types::I64, 0)
            };
            registers.push(value);
            index += 1;
            continue;
        }
        let inline_alloc = is_inline_alloc_op(function, &instruction.operation);
        if needs_inline_roots(&instruction.operation) && !inline_alloc {
            let live = plan.at[index].as_slice();
            publish_roots_incremental(
                &mut builder,
                pointer_type,
                roots,
                live,
                published_roots,
                &registers,
            );
            published_roots = Some(live);
        } else if inline_alloc && published_roots != Some(plan.at[index].as_slice()) {
            published_roots = None;
        }
        let value = match instruction.operation {
            Operation::Call {
                function,
                ref arguments,
            } => calls::emit_managed_call(
                &mut builder,
                context_ptr,
                budget,
                callees[function],
                arguments,
                &registers,
                exit,
            ),
            Operation::SendSelf { .. }
            | Operation::SendAfterSelf { .. }
            | Operation::Send { .. }
            | Operation::SendActor { .. }
            | Operation::SendAfter { .. }
            | Operation::SendAfterActor { .. }
            | Operation::Monitor { .. }
            | Operation::Hostcall { .. }
            | Operation::SelfPid
            | Operation::SpawnSelf
            | Operation::SpawnActor(_)
            | Operation::Request { .. }
            | Operation::RequestActor { .. }
            | Operation::CancelRequest(_) => effects::emit_effect_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                effect_signature,
                effect_arguments,
                function,
                &instruction.operation,
                &registers,
                exit,
            )?,
            Operation::Loop(_) => builder.ins().iconst(types::I64, 0),
            Operation::While(condition) => {
                let (_, after, header_index, arity) =
                    *loops.last().ok_or("missing validated loop")?;
                let body = builder.create_block();
                builder.ins().brif(
                    registers[condition],
                    body,
                    &[],
                    after,
                    &registers[header_index..header_index + arity],
                );
                builder.switch_to_block(body);
                builder.ins().iconst(types::I64, 0)
            }
            Operation::EndLoop(ref values) => {
                let (header, after, _, _) = loops.pop().ok_or("missing validated loop")?;
                let args: Vec<Value> = values.iter().map(|&reg| registers[reg]).collect();
                builder.ins().jump(header, &args);
                builder.switch_to_block(after);
                published_roots = None;
                registers.extend_from_slice(builder.block_params(after));
                index += values.len();
                continue;
            }
            Operation::If(condition) => {
                let then_block = builder.create_block();
                let else_block = builder.create_block();
                let merge_block = builder.create_block();
                builder
                    .ins()
                    .brif(registers[condition], then_block, &[], else_block, &[]);
                builder.switch_to_block(then_block);
                branches.push((else_block, merge_block));
                builder.ins().iconst(types::I64, 0)
            }
            Operation::Else(ref values) => {
                let (else_block, merge_block) =
                    *branches.last().ok_or("missing validated branch")?;
                for _ in 0..values.len() {
                    builder.append_block_param(merge_block, types::I64);
                }
                let args: Vec<Value> = values.iter().map(|&reg| registers[reg]).collect();
                builder.ins().jump(merge_block, &args);
                builder.switch_to_block(else_block);
                published_roots = None;
                builder.ins().iconst(types::I64, 0)
            }
            Operation::EndIf(_) => builder.ins().iconst(types::I64, 0),
            Operation::PhiValue(_) => unreachable!("phi values are consumed with owner op"),
            Operation::Constant(_)
            | Operation::NullPid
            | Operation::State
            | Operation::Argument(_)
            | Operation::Negate(_)
            | Operation::Compare(_, _, _)
            | Operation::Binary(_, _, _) => emit_pure_scalar(
                &mut builder,
                &instruction.operation,
                match kind {
                    BodyKind::Handler => ScalarParams::Handler {
                        state: parameters[0],
                        args_ptr: parameters[1],
                    },
                    BodyKind::Procedure(_) => ScalarParams::Procedure(&parameters),
                },
                &registers,
                exit,
                None,
            ),
            Operation::StringLiteral(ref value) => literals::emit_literal_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                heap_signature,
                heap_output,
                literals[index],
                wings_abi::HEAP_STRING_LITERAL,
                value.len(),
                exit,
            )?,
            Operation::BytesLiteral(ref value) => literals::emit_literal_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                heap_signature,
                heap_output,
                literals[index],
                wings_abi::HEAP_BYTES_LITERAL,
                value.len(),
                exit,
            )?,
            Operation::IntToString(operand) => literals::emit_to_string_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                heap_signature,
                heap_output,
                wings_abi::HEAP_INT_TO_STRING,
                registers[operand],
                exit,
            )?,
            Operation::BoolToString(operand) => literals::emit_to_string_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                heap_signature,
                heap_output,
                wings_abi::HEAP_BOOL_TO_STRING,
                registers[operand],
                exit,
            )?,
            Operation::FillBytes(_, _)
            | Operation::BytesLen(_)
            | Operation::ByteAt(_, _)
            | Operation::ReplaceByte(_)
            | Operation::ReadI64Be(_, _)
            | Operation::ReplaceI64Be(_)
            | Operation::StringFromBytes(_)
            | Operation::StringBytes(_)
            | Operation::StringLen(_)
            | Operation::StringAt(_, _)
            | Operation::StringSlice(_)
            | Operation::ConcatStrings(_, _)
            | Operation::EqualStrings(_, _)
            | Operation::RecordNew { .. }
            | Operation::RecordField { .. }
            | Operation::PrependInt(_, _)
            | Operation::HeadInt(_)
            | Operation::TailInts(_)
            | Operation::IsEmptyInts(_)
            | Operation::Collect
            | Operation::EmptyInts => emit_heap_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                heap_signature,
                heap_output.ok_or("missing heap operation scratch")?,
                function,
                &instruction.operation,
                roots,
                &plan.at[index],
                &registers,
                exit,
            ),
        };
        if early_count == 0 {
            registers.push(value);
            index += 1;
        } else {
            index += early_count;
        }
    }
    if !tail_polled {
        poll_control(
            &mut builder,
            pointer_type,
            context_ptr,
            control_flags,
            budget,
            slow_signature,
            exit,
            roots,
            &plan.at[function.instructions.len()],
            &registers,
            (deferred_steps + 1) as i64,
        );
    }
    frame::emit_epilogue(
        builder,
        kind,
        function,
        &parameters,
        &registers,
        exit,
        roots,
        context_ptr,
        budget,
    );
    frame::finalize_function(module, identifier, &mut context, name, max_frame_bytes)
}
