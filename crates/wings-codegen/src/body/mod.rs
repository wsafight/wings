mod calls;
mod effects;
mod literals;

use super::*;
use crate::emit::{
    ScalarParams, emit_heap_op, emit_pure_scalar, is_deferrable_op, is_pure_scalar,
    needs_inline_roots, poll_control, publish_roots,
};

#[derive(Clone, Copy)]
pub(super) enum BodyKind {
    Handler,
    Procedure(usize),
}

fn is_heap_op(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::RecordNew { .. }
            | Operation::RecordField { .. }
            | Operation::Collect
            | Operation::EmptyInts
            | Operation::PrependInt(_, _)
            | Operation::HeadInt(_)
            | Operation::TailInts(_)
            | Operation::IsEmptyInts(_)
            | Operation::FillBytes(_, _)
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
            | Operation::StringLiteral(_)
            | Operation::BytesLiteral(_)
            | Operation::IntToString(_)
            | Operation::BoolToString(_)
    )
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
    let mut slow_signature = module.make_signature();
    slow_signature.params.push(AbiParam::new(pointer_type));
    slow_signature.returns.push(AbiParam::new(types::I32));
    let mut heap_signature = module.make_signature();
    heap_signature.params = vec![
        AbiParam::new(pointer_type),
        AbiParam::new(types::I32),
        AbiParam::new(types::I64),
        AbiParam::new(pointer_type),
    ];
    heap_signature.returns.push(AbiParam::new(types::I32));
    let mut effect_signature = module.make_signature();
    effect_signature.params = vec![
        AbiParam::new(pointer_type),
        AbiParam::new(pointer_type),
        AbiParam::new(pointer_type),
    ];
    effect_signature.returns.push(AbiParam::new(types::I32));
    let analysis = crate::sra::RecordAnalysis::analyze(function);
    let mut plan = function.root_plan();
    analysis.rewrite_root_plan(function, &mut plan);
    let uses_heap = function
        .instructions
        .iter()
        .enumerate()
        .any(|(index, instruction)| {
            !analysis.is_no_op_heap(index) && is_heap_op(&instruction.operation)
        });
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let slow_signature = builder.import_signature(slow_signature);
    let heap_signature = builder.import_signature(heap_signature);
    let effect_signature = builder.import_signature(effect_signature);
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
    let exit = builder.create_block();
    builder.append_block_param(exit, types::I32);
    let roots = if plan.capacity != 0 {
        let slot = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (std::mem::size_of::<ShadowFrame>() + plan.capacity * 8) as u32,
            3,
        ));
        let frame = builder.ins().stack_addr(pointer_type, slot, 0);
        let slots = builder.ins().stack_addr(
            pointer_type,
            slot,
            std::mem::size_of::<ShadowFrame>() as i32,
        );
        let previous = builder.ins().load(
            pointer_type,
            MemFlags::new(),
            context_ptr,
            std::mem::offset_of!(ScalarContext, roots) as i32,
        );
        builder.ins().store(
            MemFlags::new(),
            previous,
            frame,
            std::mem::offset_of!(ShadowFrame, previous) as i32,
        );
        builder.ins().store(
            MemFlags::new(),
            slots,
            frame,
            std::mem::offset_of!(ShadowFrame, slots) as i32,
        );
        let zero = builder.ins().iconst(pointer_type, 0);
        builder.ins().store(
            MemFlags::new(),
            zero,
            frame,
            std::mem::offset_of!(ShadowFrame, count) as i32,
        );
        builder.ins().store(
            MemFlags::new(),
            frame,
            context_ptr,
            std::mem::offset_of!(ScalarContext, roots) as i32,
        );
        Some((frame, slots, previous))
    } else {
        None
    };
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
                    slow_signature,
                    exit,
                    roots,
                    &plan.at[index],
                    &registers,
                    deferred_steps as i64,
                );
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
                let remaining = builder.ins().load(
                    types::I64,
                    MemFlags::new(),
                    context_ptr,
                    std::mem::offset_of!(ScalarContext, remaining_steps) as i32,
                );
                let slice = builder.ins().load(
                    types::I64,
                    MemFlags::new(),
                    context_ptr,
                    std::mem::offset_of!(ScalarContext, slice_remaining) as i32,
                );
                let min_budget = builder.ins().umin(remaining, slice);
                let enough_budget = builder.ins().icmp_imm(
                    IntCC::UnsignedGreaterThanOrEqual,
                    min_budget,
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
                            Some((context_ptr, remaining, slice, (offset + 1) as i64)),
                        )
                    };
                    registers.push(value);
                }
                let next_remaining = builder.ins().iadd_imm(remaining, -(total_steps as i64));
                builder.ins().store(
                    MemFlags::new(),
                    next_remaining,
                    context_ptr,
                    std::mem::offset_of!(ScalarContext, remaining_steps) as i32,
                );
                let next_slice = builder.ins().iadd_imm(slice, -(total_steps as i64));
                builder.ins().store(
                    MemFlags::new(),
                    next_slice,
                    context_ptr,
                    std::mem::offset_of!(ScalarContext, slice_remaining) as i32,
                );
                builder.ins().jump(join_block, &registers[index..end]);

                builder.switch_to_block(slow_block);
                registers.truncate(index);
                for current in index..end {
                    poll_control(
                        &mut builder,
                        pointer_type,
                        context_ptr,
                        control_flags,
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
                loops.push((header, after, index, arity));
                registers.extend_from_slice(builder.block_params(header));
                arity
            }
            Operation::EndIf(ref values) => {
                let (_, merge_block) = branches.pop().ok_or("missing validated branch")?;
                let args: Vec<Value> = values.iter().map(|&reg| registers[reg]).collect();
                builder.ins().jump(merge_block, &args);
                builder.switch_to_block(merge_block);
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
                slow_signature,
                exit,
                roots,
                &plan.at[index],
                &registers,
                (deferred_steps + 1) as i64,
            );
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
        if needs_inline_roots(&instruction.operation) {
            publish_roots(
                &mut builder,
                pointer_type,
                roots,
                &plan.at[index],
                &registers,
            );
        }
        let value = match instruction.operation {
            Operation::Call {
                function,
                ref arguments,
            } => calls::emit_managed_call(
                &mut builder,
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
                heap_signature,
                heap_output.ok_or("missing heap operation scratch")?,
                function,
                &instruction.operation,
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
            slow_signature,
            exit,
            roots,
            &plan.at[function.instructions.len()],
            &registers,
            (deferred_steps + 1) as i64,
        );
    }
    match kind {
        BodyKind::Handler => {
            builder
                .ins()
                .store(MemFlags::new(), registers[function.state], parameters[2], 0);
            builder
                .ins()
                .store(MemFlags::new(), registers[function.reply], parameters[2], 8);
            let status = builder.ins().iconst(types::I32, 0);
            builder.ins().jump(exit, &[status]);
            builder.switch_to_block(exit);
            let status = builder.block_params(exit)[0];
            if let Some((_, _, previous)) = roots {
                builder.ins().store(
                    MemFlags::new(),
                    previous,
                    context_ptr,
                    std::mem::offset_of!(ScalarContext, roots) as i32,
                );
            }
            builder.ins().return_(&[status]);
        }
        BodyKind::Procedure(_) => {
            if let Some((_, _, previous)) = roots {
                builder.ins().store(
                    MemFlags::new(),
                    previous,
                    context_ptr,
                    std::mem::offset_of!(ScalarContext, roots) as i32,
                );
            }
            let ok = builder.ins().iconst(types::I32, 0);
            builder.ins().return_(&[ok, registers[function.reply]]);
            builder.switch_to_block(exit);
            let status = builder.block_params(exit)[0];
            if let Some((_, _, previous)) = roots {
                builder.ins().store(
                    MemFlags::new(),
                    previous,
                    context_ptr,
                    std::mem::offset_of!(ScalarContext, roots) as i32,
                );
            }
            let zero = builder.ins().iconst(types::I64, 0);
            builder.ins().return_(&[status, zero]);
        }
    }
    builder.seal_all_blocks();
    builder.finalize();
    module
        .define_function(identifier, &mut context)
        .map_err(|error| error.to_string())?;
    let frame_bytes = context
        .compiled_code()
        .ok_or("backend did not produce scalar machine code")?
        .frame_size;
    if frame_bytes > max_frame_bytes {
        return Err(format!(
            "scalar stack frame for {name} requires {frame_bytes} bytes, limit is {max_frame_bytes}"
        ));
    }
    module.clear_context(&mut context);
    Ok((identifier, frame_bytes))
}
