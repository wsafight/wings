use super::emit::{BudgetVars, call_heap, publish_roots};
use super::emit_heap::emit_inline_slot_checked;
use super::*;

#[allow(clippy::too_many_arguments)]
fn call_string_slow(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    budget: BudgetVars,
    heap_signature: SigRef,
    output: Value,
    op_code: u32,
    a0: Value,
    a1: Option<Value>,
    exit: Block,
) -> Value {
    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().store(MemFlags::new(), a0, output, 0);
    builder
        .ins()
        .store(MemFlags::new(), a1.unwrap_or(zero), output, 8);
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
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_string_op(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    budget: BudgetVars,
    heap_signature: SigRef,
    output: Value,
    operation: &Operation,
    roots: Option<(Value, Value, Value)>,
    live: &[usize],
    registers: &[Value],
    exit: Block,
) -> Value {
    match *operation {
        Operation::StringLen(value) => {
            emit_inline_string_len(builder, pointer_type, context, registers[value], |b| {
                call_string_slow(
                    b,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    output,
                    wings_abi::HEAP_STRING_LEN,
                    registers[value],
                    None,
                    exit,
                )
            })
        }
        Operation::StringAt(value, index) => emit_inline_string_at(
            builder,
            pointer_type,
            context,
            registers[value],
            registers[index],
            roots,
            live,
            registers,
            |b| {
                call_string_slow(
                    b,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    output,
                    wings_abi::HEAP_STRING_AT,
                    registers[value],
                    Some(registers[index]),
                    exit,
                )
            },
        ),
        Operation::EqualStrings(left, right) => emit_inline_equal_strings(
            builder,
            pointer_type,
            context,
            registers[left],
            registers[right],
            roots,
            live,
            registers,
            |b| {
                call_string_slow(
                    b,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    output,
                    wings_abi::HEAP_EQUAL_STRINGS,
                    registers[left],
                    Some(registers[right]),
                    exit,
                )
            },
        ),
        _ => unreachable!(),
    }
}

/// Emits a zero-call O(1) inline fast path for `StringLen` reading the 32-bit
/// `char_len` packed into `Slot::inline_fields[1]` (`HEAP_SLOT_STRING_CHAR_LEN_OFFSET`).
pub(super) fn emit_inline_string_len(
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

    let (slot_ptr, _) = emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        reference,
        slow_block,
        |builder, slot_layout| {
            builder.ins().icmp_imm(
                IntCC::Equal,
                slot_layout,
                i64::from(wings_abi::HEAP_LAYOUT_STRING),
            )
        },
    );
    let char_len = builder.ins().uload32(
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_STRING_CHAR_LEN_OFFSET,
    );
    builder.ins().jump(done_block, &[char_len]);

    builder.switch_to_block(slow_block);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}

/// Emits a zero-call O(1) inline fast path for `StringAt` on ASCII strings
/// (`byte_len == char_len` and `index <u char_len`), falling back to `slow_fallback`
/// (with lazy root publication) for multi-byte UTF-8 or out-of-bounds indices.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_string_at(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
    index: Value,
    roots: Option<(Value, Value, Value)>,
    live: &[usize],
    registers: &[Value],
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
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
            builder.ins().icmp_imm(
                IntCC::Equal,
                slot_layout,
                i64::from(wings_abi::HEAP_LAYOUT_STRING),
            )
        },
    );
    let byte_len = builder.ins().uload32(
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_STRING_BYTE_LEN_OFFSET,
    );
    let char_len = builder.ins().uload32(
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_STRING_CHAR_LEN_OFFSET,
    );
    let is_ascii = builder.ins().icmp(IntCC::Equal, byte_len, char_len);
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, index, char_len);
    let fast_ok = builder.ins().band(is_ascii, in_bounds);
    let fast_load = builder.create_block();
    builder.ins().brif(fast_ok, fast_load, &[], slow_block, &[]);

    builder.switch_to_block(fast_load);
    let data_ptr = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_INLINE_OFFSET,
    );
    let offset = if pointer_type == types::I64 {
        index
    } else {
        builder.ins().ireduce(pointer_type, index)
    };
    let elem_ptr = builder.ins().iadd(data_ptr, offset);
    let code_point = builder
        .ins()
        .uload8(types::I64, MemFlags::new(), elem_ptr, 0);
    builder.ins().jump(done_block, &[code_point]);

    builder.switch_to_block(slow_block);
    publish_roots(builder, pointer_type, roots, live, registers);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}

/// Emits an inline fast path for `EqualStrings` that resolves length/char-count
/// mismatches, handle/pointer identity, empty strings, 1-byte strings, and
/// first-byte mismatches without a runtime call or eager root publication.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_equal_strings(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    left: Value,
    right: Value,
    roots: Option<(Value, Value, Value)>,
    live: &[usize],
    registers: &[Value],
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);

    let (left_slot, _) = emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        left,
        slow_block,
        |builder, slot_layout| {
            builder.ins().icmp_imm(
                IntCC::Equal,
                slot_layout,
                i64::from(wings_abi::HEAP_LAYOUT_STRING),
            )
        },
    );
    let (right_slot, _) = emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        right,
        slow_block,
        |builder, slot_layout| {
            builder.ins().icmp_imm(
                IntCC::Equal,
                slot_layout,
                i64::from(wings_abi::HEAP_LAYOUT_STRING),
            )
        },
    );
    let meta_left = builder.ins().load(
        types::I64,
        MemFlags::new(),
        left_slot,
        wings_abi::HEAP_SLOT_STRING_BYTE_LEN_OFFSET,
    );
    let meta_right = builder.ins().load(
        types::I64,
        MemFlags::new(),
        right_slot,
        wings_abi::HEAP_SLOT_STRING_BYTE_LEN_OFFSET,
    );
    let same_meta = builder.ins().icmp(IntCC::Equal, meta_left, meta_right);
    let meta_eq_block = builder.create_block();
    let false_meta = builder.ins().iconst(types::I64, 0);
    builder
        .ins()
        .brif(same_meta, meta_eq_block, &[], done_block, &[false_meta]);

    builder.switch_to_block(meta_eq_block);
    let ptr_left = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        left_slot,
        wings_abi::HEAP_SLOT_INLINE_OFFSET,
    );
    let ptr_right = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        right_slot,
        wings_abi::HEAP_SLOT_INLINE_OFFSET,
    );
    let same_handle = builder.ins().icmp(IntCC::Equal, left, right);
    let is_empty = builder.ins().icmp_imm(IntCC::Equal, meta_left, 0);
    let same_ptr = builder.ins().icmp(IntCC::Equal, ptr_left, ptr_right);
    let t0 = builder.ins().bor(same_handle, is_empty);
    let trivial_eq = builder.ins().bor(t0, same_ptr);
    let true_trivial = builder.ins().iconst(types::I64, 1);
    let check_first = builder.create_block();
    builder
        .ins()
        .brif(trivial_eq, done_block, &[true_trivial], check_first, &[]);

    builder.switch_to_block(check_first);
    let b0_left = builder
        .ins()
        .uload8(types::I32, MemFlags::new(), ptr_left, 0);
    let b0_right = builder
        .ins()
        .uload8(types::I32, MemFlags::new(), ptr_right, 0);
    let same_b0 = builder.ins().icmp(IntCC::Equal, b0_left, b0_right);
    let false_b0 = builder.ins().iconst(types::I64, 0);
    let check_len_one = builder.create_block();
    builder
        .ins()
        .brif(same_b0, check_len_one, &[], done_block, &[false_b0]);

    builder.switch_to_block(check_len_one);
    let is_one_byte = builder
        .ins()
        .icmp_imm(IntCC::Equal, meta_left, (1i64 << 32) | 1);
    let true_one = builder.ins().iconst(types::I64, 1);
    builder
        .ins()
        .brif(is_one_byte, done_block, &[true_one], slow_block, &[]);

    builder.switch_to_block(slow_block);
    publish_roots(builder, pointer_type, roots, live, registers);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}
