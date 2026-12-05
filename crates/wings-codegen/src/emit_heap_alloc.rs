use super::emit::publish_roots;
use super::*;

pub(super) fn is_inline_alloc_op(function: &Function, operation: &Operation) -> bool {
    match operation {
        Operation::RecordNew { arguments, .. } => {
            arguments.len() <= wings_abi::HEAP_SLOT_INLINE_FIELDS
                && arguments.iter().all(|&reg| {
                    matches!(
                        function.instructions[reg].ty,
                        wings_abi::ValueType::Int
                            | wings_abi::ValueType::Bool
                            | wings_abi::ValueType::Unit
                    )
                })
        }
        Operation::PrependInt(_, _) => true,
        _ => false,
    }
}

/// Emits an inline fast-path slot allocation at `ScalarContext::heap_free_hint`
/// for 1–2 field inline records and cons cells, bypassing `heap_call`,
/// `flush_budget`/`reload_budget`, and eager `publish_roots` on the hot path.
/// Falls back to `slow_fallback` (publishing roots first) whenever the hint
/// slot is occupied, out of bounds, retired, or uninitialized.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_slot_alloc(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    layout_id: u16,
    field0: Value,
    field1: Value,
    roots: Option<(Value, Value, Value)>,
    live: &[usize],
    registers: &[Value],
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let slots_ptr = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, heap_slots) as i32,
    );
    let free_bits_ptr = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, heap_free_bits) as i32,
    );
    let capacity = builder.ins().load(
        types::I32,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, heap_capacity) as i32,
    );
    let hint = builder.ins().load(
        types::I32,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, heap_free_hint) as i32,
    );

    let has_slots = builder.ins().icmp_imm(IntCC::NotEqual, slots_ptr, 0);
    let has_bits = builder.ins().icmp_imm(IntCC::NotEqual, free_bits_ptr, 0);
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, hint, capacity);
    let c0 = builder.ins().band(has_slots, has_bits);
    let ptrs_ok = builder.ins().band(c0, in_bounds);

    let check_bit = builder.create_block();
    let check_gen = builder.create_block();
    let fast_alloc = builder.create_block();
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);

    builder.ins().brif(ptrs_ok, check_bit, &[], slow_block, &[]);

    builder.switch_to_block(check_bit);
    let hint_ext = builder.ins().uextend(pointer_type, hint);
    let word_idx = builder.ins().ushr_imm(hint_ext, 6);
    let word_byte_off = builder.ins().ishl_imm(word_idx, 3);
    let word_ptr = builder.ins().iadd(free_bits_ptr, word_byte_off);
    let word = builder.ins().load(types::I64, MemFlags::new(), word_ptr, 0);
    let bit_idx = builder.ins().band_imm(hint, 63);
    let one = builder.ins().iconst(types::I64, 1);
    let bit_mask = builder.ins().ishl(one, bit_idx);
    let bit_set = builder.ins().band(word, bit_mask);
    let is_free = builder.ins().icmp_imm(IntCC::NotEqual, bit_set, 0);
    builder.ins().brif(is_free, check_gen, &[], slow_block, &[]);

    builder.switch_to_block(check_gen);
    let slot_byte_off = builder
        .ins()
        .ishl_imm(hint_ext, i64::from(wings_abi::HEAP_SLOT_SHIFT));
    let slot_ptr = builder.ins().iadd(slots_ptr, slot_byte_off);
    let slot_gen = builder.ins().load(
        types::I32,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_GENERATION_OFFSET,
    );
    let nonzero_gen = builder.ins().icmp_imm(IntCC::NotEqual, slot_gen, 0);
    builder
        .ins()
        .brif(nonzero_gen, fast_alloc, &[], slow_block, &[]);

    builder.switch_to_block(fast_alloc);
    let neg_mask = builder.ins().bnot(bit_mask);
    let next_word = builder.ins().band(word, neg_mask);
    builder.ins().store(MemFlags::new(), next_word, word_ptr, 0);
    builder.ins().store(
        MemFlags::new(),
        field0,
        slot_ptr,
        wings_abi::HEAP_SLOT_INLINE_OFFSET,
    );
    builder.ins().store(
        MemFlags::new(),
        field1,
        slot_ptr,
        wings_abi::HEAP_SLOT_INLINE_OFFSET + 8,
    );
    let layout_val = builder.ins().iconst(types::I16, i64::from(layout_id));
    builder.ins().store(
        MemFlags::new(),
        layout_val,
        slot_ptr,
        wings_abi::HEAP_SLOT_LAYOUT_OFFSET,
    );
    let one_byte = builder.ins().iconst(types::I8, 1);
    let zero_byte = builder.ins().iconst(types::I8, 0);
    builder.ins().store(
        MemFlags::new(),
        one_byte,
        slot_ptr,
        wings_abi::HEAP_SLOT_OCCUPIED_OFFSET,
    );
    builder.ins().store(
        MemFlags::new(),
        zero_byte,
        slot_ptr,
        wings_abi::HEAP_SLOT_MARKED_OFFSET,
    );
    let next_hint = builder.ins().iadd_imm(hint, 1);
    builder.ins().store(
        MemFlags::new(),
        next_hint,
        context,
        std::mem::offset_of!(ScalarContext, heap_free_hint) as i32,
    );
    let inline_allocs = builder.ins().load(
        types::I32,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, heap_inline_allocs) as i32,
    );
    let next_inline_allocs = builder.ins().iadd_imm(inline_allocs, 1);
    builder.ins().store(
        MemFlags::new(),
        next_inline_allocs,
        context,
        std::mem::offset_of!(ScalarContext, heap_inline_allocs) as i32,
    );
    let gen_i64 = builder.ins().uextend(types::I64, slot_gen);
    let gen_hi = builder.ins().ishl_imm(gen_i64, 32);
    let idx_i64 = builder.ins().uextend(types::I64, hint);
    let handle = builder.ins().bor(gen_hi, idx_i64);
    builder.ins().jump(done_block, &[handle]);

    builder.switch_to_block(slow_block);
    publish_roots(builder, pointer_type, roots, live, registers);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}
