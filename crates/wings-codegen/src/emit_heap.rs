use super::emit::{BudgetVars, call_heap, publish_roots};
pub(super) use super::emit_heap_alloc::is_inline_alloc_op;
use super::emit_heap_alloc::{
    emit_inline_bytes_read, emit_inline_empty_ints, emit_inline_record_new, emit_inline_slot_alloc,
};
use super::*;

/// Shared inline slot-table lookup and generation/occupied validation for
/// 32-byte `#[repr(C)]` `RecordHeap::Slot` fast paths. Returns `(slot_ptr, slot_layout)`
/// inside a validated block, branching to `slow_block` on any mismatch.
pub(super) fn emit_inline_slot_checked(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
    slow_block: Block,
    layout_ok: impl FnOnce(&mut FunctionBuilder<'_>, Value) -> Value,
) -> (Value, Value) {
    let slots_ptr = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, heap_slots) as i32,
    );
    let capacity = builder.ins().load(
        types::I32,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, heap_capacity) as i32,
    );
    let slot_idx = builder.ins().ireduce(types::I32, reference);
    let ref_gen_i64 = builder.ins().ushr_imm(reference, 32);
    let ref_gen = builder.ins().ireduce(types::I32, ref_gen_i64);

    let has_slots = builder.ins().icmp_imm(IntCC::NotEqual, slots_ptr, 0);
    let in_bounds = builder
        .ins()
        .icmp(IntCC::UnsignedLessThan, slot_idx, capacity);
    let nonzero_gen = builder.ins().icmp_imm(IntCC::NotEqual, ref_gen, 0);
    let c0 = builder.ins().band(has_slots, in_bounds);
    let bounds_ok = builder.ins().band(c0, nonzero_gen);

    let check_slot = builder.create_block();
    let fast_block = builder.create_block();
    builder
        .ins()
        .brif(bounds_ok, check_slot, &[], slow_block, &[]);

    builder.switch_to_block(check_slot);
    let idx_ext = builder.ins().uextend(pointer_type, slot_idx);
    let byte_offset = builder
        .ins()
        .ishl_imm(idx_ext, i64::from(wings_abi::HEAP_SLOT_SHIFT));
    let slot_ptr = builder.ins().iadd(slots_ptr, byte_offset);
    let occupied = builder.ins().load(
        types::I8,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_OCCUPIED_OFFSET,
    );
    let slot_gen = builder.ins().load(
        types::I32,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_GENERATION_OFFSET,
    );
    let slot_layout = builder.ins().load(
        types::I16,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_LAYOUT_OFFSET,
    );
    let is_occupied = builder.ins().icmp_imm(IntCC::NotEqual, occupied, 0);
    let gen_match = builder.ins().icmp(IntCC::Equal, slot_gen, ref_gen);
    let layout_match = layout_ok(builder, slot_layout);
    let m0 = builder.ins().band(is_occupied, gen_match);
    let slot_ok = builder.ins().band(m0, layout_match);
    builder
        .ins()
        .brif(slot_ok, fast_block, &[], slow_block, &[]);

    builder.switch_to_block(fast_block);
    (slot_ptr, slot_layout)
}

#[allow(clippy::too_many_arguments)]
fn emit_inline_slot_read(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
    expected_layout: u16,
    field_index: usize,
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    debug_assert!(field_index < wings_abi::HEAP_SLOT_INLINE_FIELDS);
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);

    let (slot_ptr, _) = emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        reference,
        slow_block,
        |builder, slot_layout| {
            builder
                .ins()
                .icmp_imm(IntCC::Equal, slot_layout, i64::from(expected_layout))
        },
    );
    let field_val = builder.ins().load(
        types::I64,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_INLINE_OFFSET + (field_index * 8) as i32,
    );
    builder.ins().jump(done_block, &[field_val]);

    builder.switch_to_block(slow_block);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}

fn emit_inline_is_empty_ints(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);

    let (_, slot_layout) = emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        reference,
        slow_block,
        |builder, slot_layout| {
            builder.ins().icmp_imm(
                IntCC::UnsignedLessThanOrEqual,
                slot_layout,
                i64::from(wings_abi::HEAP_LAYOUT_CONS_LIST),
            )
        },
    );
    let is_empty = builder.ins().icmp_imm(
        IntCC::Equal,
        slot_layout,
        i64::from(wings_abi::HEAP_LAYOUT_EMPTY_LIST),
    );
    let val = builder.ins().uextend(types::I64, is_empty);
    builder.ins().jump(done_block, &[val]);

    builder.switch_to_block(slow_block);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_heap_op(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    budget: BudgetVars,
    heap_signature: SigRef,
    output: Value,
    function: &Function,
    operation: &Operation,
    roots: Option<(Value, Value, Value)>,
    live: &[usize],
    live_after: &[usize],
    registers: &[Value],
    exit: Block,
) -> Value {
    match *operation {
        Operation::BytesLen(value)
        | Operation::ByteAt(value, _)
        | Operation::ReadI64Be(value, _) => {
            let (op_code, index_reg, width) = match *operation {
                Operation::BytesLen(_) => (wings_abi::HEAP_BYTES_LEN, None, 0),
                Operation::ByteAt(_, idx) => (wings_abi::HEAP_BYTE_AT, Some(idx), 1),
                Operation::ReadI64Be(_, idx) => (wings_abi::HEAP_READ_I64_BE, Some(idx), 8),
                _ => unreachable!(),
            };
            let index_val = index_reg.map(|idx| registers[idx]);
            emit_inline_bytes_read(
                builder,
                pointer_type,
                context,
                registers[value],
                index_val,
                width,
                |builder| {
                    let zero = builder.ins().iconst(types::I64, 0);
                    builder
                        .ins()
                        .store(MemFlags::new(), registers[value], output, 0);
                    builder
                        .ins()
                        .store(MemFlags::new(), index_val.unwrap_or(zero), output, 8);
                    builder.ins().store(MemFlags::new(), zero, output, 16);
                    let argument = if pointer_type == types::I64 {
                        output
                    } else {
                        builder.ins().uextend(types::I64, output)
                    };
                    call_heap(
                        builder,
                        pointer_type,
                        context,
                        budget,
                        heap_signature,
                        op_code,
                        argument,
                        output,
                        exit,
                    )
                },
            )
        }
        Operation::FillBytes(_, _)
        | Operation::ReplaceByte(_)
        | Operation::ReplaceI64Be(_)
        | Operation::StringFromBytes(_)
        | Operation::StringBytes(_)
        | Operation::StringLen(_)
        | Operation::StringAt(_, _)
        | Operation::StringSlice(_)
        | Operation::ConcatStrings(_, _)
        | Operation::EqualStrings(_, _) => {
            let (operation, arguments) = match *operation {
                Operation::StringFromBytes(value) => {
                    (wings_abi::HEAP_STRING_FROM_BYTES, [Some(value), None, None])
                }
                Operation::StringBytes(value) => {
                    (wings_abi::HEAP_STRING_BYTES, [Some(value), None, None])
                }
                Operation::StringLen(value) => {
                    (wings_abi::HEAP_STRING_LEN, [Some(value), None, None])
                }
                Operation::StringAt(value, index) => {
                    (wings_abi::HEAP_STRING_AT, [Some(value), Some(index), None])
                }
                Operation::StringSlice([value, start, length]) => (
                    wings_abi::HEAP_STRING_SLICE,
                    [Some(value), Some(start), Some(length)],
                ),
                Operation::ConcatStrings(left, right) => (
                    wings_abi::HEAP_CONCAT_STRINGS,
                    [Some(left), Some(right), None],
                ),
                Operation::EqualStrings(left, right) => (
                    wings_abi::HEAP_EQUAL_STRINGS,
                    [Some(left), Some(right), None],
                ),
                Operation::FillBytes(length, value) => (
                    wings_abi::HEAP_FILL_BYTES,
                    [Some(length), Some(value), None],
                ),
                Operation::ReplaceByte([value, index, byte]) => {
                    let inplace = !live_after.contains(&value)
                        && function.state != value
                        && function.reply != value;
                    let op = if inplace {
                        wings_abi::HEAP_REPLACE_BYTE | wings_abi::HEAP_OP_INPLACE_FLAG
                    } else {
                        wings_abi::HEAP_REPLACE_BYTE
                    };
                    (op, [Some(value), Some(index), Some(byte)])
                }
                Operation::ReplaceI64Be([value, index, number]) => {
                    let inplace = !live_after.contains(&value)
                        && function.state != value
                        && function.reply != value;
                    let op = if inplace {
                        wings_abi::HEAP_REPLACE_I64_BE | wings_abi::HEAP_OP_INPLACE_FLAG
                    } else {
                        wings_abi::HEAP_REPLACE_I64_BE
                    };
                    (op, [Some(value), Some(index), Some(number)])
                }
                _ => unreachable!(),
            };
            for (index, argument) in arguments.into_iter().enumerate() {
                let value = argument
                    .map(|register| registers[register])
                    .unwrap_or_else(|| builder.ins().iconst(types::I64, 0));
                builder
                    .ins()
                    .store(MemFlags::new(), value, output, (index * 8) as i32);
            }
            let argument = if pointer_type == types::I64 {
                output
            } else {
                builder.ins().uextend(types::I64, output)
            };
            call_heap(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                operation,
                argument,
                output,
                exit,
            )
        }
        Operation::RecordNew {
            schema,
            ref arguments,
        } => {
            let slow = |builder: &mut FunctionBuilder<'_>| {
                let identifier = builder.ins().iconst(types::I64, i64::from(schema));
                builder.ins().store(MemFlags::new(), identifier, output, 0);
                for (index, register) in arguments.iter().enumerate() {
                    builder.ins().store(
                        MemFlags::new(),
                        registers[*register],
                        output,
                        ((index + 1) * 8) as i32,
                    );
                }
                let argument = if pointer_type == types::I64 {
                    output
                } else {
                    builder.ins().uextend(types::I64, output)
                };
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    wings_abi::HEAP_RECORD_NEW,
                    argument,
                    output,
                    exit,
                )
            };
            if is_inline_alloc_op(function, operation) {
                emit_inline_record_new(
                    builder,
                    pointer_type,
                    context,
                    function,
                    schema,
                    arguments,
                    roots,
                    live,
                    registers,
                    slow,
                )
            } else {
                slow(builder)
            }
        }
        Operation::RecordField { value, field } => {
            let wings_abi::ValueType::RecordRef(schema) = function.instructions[value].ty else {
                unreachable!("validated record")
            };
            let slow = |builder: &mut FunctionBuilder<'_>| {
                let identifier = builder.ins().iconst(types::I64, i64::from(schema));
                let index = builder.ins().iconst(types::I64, field as i64);
                builder.ins().store(MemFlags::new(), identifier, output, 0);
                builder
                    .ins()
                    .store(MemFlags::new(), registers[value], output, 8);
                builder.ins().store(MemFlags::new(), index, output, 16);
                let argument = if pointer_type == types::I64 {
                    output
                } else {
                    builder.ins().uextend(types::I64, output)
                };
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    wings_abi::HEAP_RECORD_FIELD,
                    argument,
                    output,
                    exit,
                )
            };
            if field < wings_abi::HEAP_SLOT_INLINE_FIELDS {
                emit_inline_slot_read(
                    builder,
                    pointer_type,
                    context,
                    registers[value],
                    wings_abi::HEAP_LAYOUT_NAMED_BASE + schema,
                    field,
                    slow,
                )
            } else {
                slow(builder)
            }
        }
        Operation::PrependInt(value, tail) => {
            let slow_tail = builder.create_block();
            builder.set_cold_block(slow_tail);
            let done = builder.create_block();
            builder.append_block_param(done, types::I64);
            let _ = emit_inline_slot_checked(
                builder,
                pointer_type,
                context,
                registers[tail],
                slow_tail,
                |builder, slot_layout| {
                    builder.ins().icmp_imm(
                        IntCC::UnsignedLessThanOrEqual,
                        slot_layout,
                        i64::from(wings_abi::HEAP_LAYOUT_CONS_LIST),
                    )
                },
            );
            let allocated = emit_inline_slot_alloc(
                builder,
                pointer_type,
                context,
                wings_abi::HEAP_LAYOUT_CONS_LIST,
                registers[value],
                registers[tail],
                roots,
                live,
                registers,
                |builder| {
                    builder
                        .ins()
                        .store(MemFlags::new(), registers[tail], output, 0);
                    call_heap(
                        builder,
                        pointer_type,
                        context,
                        budget,
                        heap_signature,
                        HEAP_PREPEND_INT,
                        registers[value],
                        output,
                        exit,
                    )
                },
            );
            builder.ins().jump(done, &[allocated]);

            builder.switch_to_block(slow_tail);
            publish_roots(builder, pointer_type, roots, live, registers);
            builder
                .ins()
                .store(MemFlags::new(), registers[tail], output, 0);
            let fallback = call_heap(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                HEAP_PREPEND_INT,
                registers[value],
                output,
                exit,
            );
            builder.ins().jump(done, &[fallback]);

            builder.switch_to_block(done);
            builder.block_params(done)[0]
        }
        Operation::HeadInt(value) => emit_inline_slot_read(
            builder,
            pointer_type,
            context,
            registers[value],
            wings_abi::HEAP_LAYOUT_CONS_LIST,
            0,
            |builder| {
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    HEAP_HEAD_INT,
                    registers[value],
                    output,
                    exit,
                )
            },
        ),
        Operation::TailInts(value) => emit_inline_slot_read(
            builder,
            pointer_type,
            context,
            registers[value],
            wings_abi::HEAP_LAYOUT_CONS_LIST,
            1,
            |builder| {
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    HEAP_TAIL_INTS,
                    registers[value],
                    output,
                    exit,
                )
            },
        ),
        Operation::IsEmptyInts(value) => emit_inline_is_empty_ints(
            builder,
            pointer_type,
            context,
            registers[value],
            |builder| {
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    HEAP_IS_EMPTY_INTS,
                    registers[value],
                    output,
                    exit,
                )
            },
        ),
        Operation::EmptyInts => emit_inline_empty_ints(
            builder,
            pointer_type,
            context,
            roots,
            live,
            registers,
            |builder| {
                let argument = builder.ins().iconst(types::I64, 0);
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    HEAP_EMPTY_INTS,
                    argument,
                    output,
                    exit,
                )
            },
        ),
        Operation::Collect => {
            let argument = builder.ins().iconst(types::I64, 0);
            call_heap(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                HEAP_COLLECT,
                argument,
                output,
                exit,
            )
        }
        _ => unreachable!("expected heap operation"),
    }
}
