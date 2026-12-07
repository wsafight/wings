use super::emit::{ShadowRoots, publish_roots};
use super::emit_heap::emit_inline_slot_checked;
use super::emit_heap_reuse::emit_reuse_or_alloc;
use super::*;

pub(super) fn is_inline_alloc_op(function: &Function, operation: &Operation) -> bool {
    match operation {
        Operation::RecordNew { arguments, .. } => {
            arguments.len() <= wings_abi::HEAP_SLOT_INLINE_FIELDS
                && arguments
                    .iter()
                    .all(|&reg| function.instructions[reg].ty != wings_abi::ValueType::RequestId)
        }
        Operation::PrependInt(_, _)
        | Operation::PrependRef(_, _)
        | Operation::EmptyInts
        | Operation::StringAt(_, _)
        | Operation::EqualStrings(_, _) => true,
        _ => false,
    }
}

/// Emits an inline `RecordNew` fast path for any <= 2 field record (scalars,
/// `Pid`, or references), validating non-scalar arguments inline before
/// allocating at `heap_free_hint` and falling back to `slow` on any miss.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_record_new(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    function: &Function,
    schema: u16,
    arguments: &[usize],
    donor: Option<Value>,
    roots: Option<ShadowRoots>,
    live: &[usize],
    registers: &[Value],
    slow: impl Fn(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let layout_id = wings_abi::HEAP_LAYOUT_NAMED_BASE + schema;
    let needs_check = arguments.iter().any(|&r| {
        !matches!(
            function.instructions[r].ty,
            wings_abi::ValueType::Int | wings_abi::ValueType::Bool | wings_abi::ValueType::Unit
        )
    });
    let zero = builder.ins().iconst(types::I64, 0);
    let f0 = arguments.first().map_or(zero, |&r| registers[r]);
    let f1 = arguments.get(1).map_or(zero, |&r| registers[r]);
    if needs_check {
        let slow_arg = builder.create_block();
        builder.set_cold_block(slow_arg);
        let done = builder.create_block();
        builder.append_block_param(done, types::I64);
        for &reg in arguments {
            emit_inline_arg_check(
                builder,
                pointer_type,
                context,
                registers[reg],
                function.instructions[reg].ty,
                slow_arg,
            );
        }
        let allocated = if let Some(donor_val) = donor {
            emit_reuse_or_alloc(
                builder,
                pointer_type,
                context,
                donor_val,
                layout_id,
                f0,
                f1,
                |builder| {
                    emit_inline_slot_alloc(
                        builder,
                        pointer_type,
                        context,
                        layout_id,
                        f0,
                        f1,
                        roots,
                        live,
                        registers,
                        &slow,
                    )
                },
            )
        } else {
            emit_inline_slot_alloc(
                builder,
                pointer_type,
                context,
                layout_id,
                f0,
                f1,
                roots,
                live,
                registers,
                &slow,
            )
        };
        builder.ins().jump(done, &[allocated]);
        builder.switch_to_block(slow_arg);
        publish_roots(builder, pointer_type, roots, live, registers);
        let fallback = slow(builder);
        builder.ins().jump(done, &[fallback]);
        builder.switch_to_block(done);
        builder.block_params(done)[0]
    } else if let Some(donor_val) = donor {
        emit_reuse_or_alloc(
            builder,
            pointer_type,
            context,
            donor_val,
            layout_id,
            f0,
            f1,
            |builder| {
                emit_inline_slot_alloc(
                    builder,
                    pointer_type,
                    context,
                    layout_id,
                    f0,
                    f1,
                    roots,
                    live,
                    registers,
                    slow,
                )
            },
        )
    } else {
        emit_inline_slot_alloc(
            builder,
            pointer_type,
            context,
            layout_id,
            f0,
            f1,
            roots,
            live,
            registers,
            slow,
        )
    }
}

/// Validates a `RecordNew` argument inline (scalars are statically valid; `Pid`
/// must be non-negative; references must point to a live slot with matching
/// layout), branching to `slow_block` on any mismatch.
pub(super) fn emit_inline_arg_check(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    value: Value,
    ty: wings_abi::ValueType,
    slow_block: Block,
) {
    match ty {
        wings_abi::ValueType::Int | wings_abi::ValueType::Bool | wings_abi::ValueType::Unit => {}
        wings_abi::ValueType::Pid => {
            let valid = builder
                .ins()
                .icmp_imm(IntCC::SignedGreaterThanOrEqual, value, 0);
            let next = builder.create_block();
            builder.ins().brif(valid, next, &[], slow_block, &[]);
            builder.switch_to_block(next);
        }
        wings_abi::ValueType::ListRef => {
            let (slot_ptr, _) = emit_inline_slot_checked(
                builder,
                pointer_type,
                context,
                value,
                slow_block,
                |builder, slot_layout| {
                    builder.ins().icmp_imm(
                        IntCC::UnsignedLessThanOrEqual,
                        slot_layout,
                        i64::from(wings_abi::HEAP_LAYOUT_CONS_REF_LIST),
                    )
                },
            );
            let zero_i8 = builder.ins().iconst(types::I8, 0);
            builder.ins().store(
                MemFlags::new(),
                zero_i8,
                slot_ptr,
                wings_abi::HEAP_SLOT_UNIQUE_OFFSET,
            );
        }
        wings_abi::ValueType::BytesRef => {
            let (slot_ptr, _) = emit_inline_slot_checked(
                builder,
                pointer_type,
                context,
                value,
                slow_block,
                |builder, slot_layout| {
                    builder.ins().icmp_imm(
                        IntCC::Equal,
                        slot_layout,
                        i64::from(wings_abi::HEAP_LAYOUT_BYTES),
                    )
                },
            );
            let zero_i8 = builder.ins().iconst(types::I8, 0);
            builder.ins().store(
                MemFlags::new(),
                zero_i8,
                slot_ptr,
                wings_abi::HEAP_SLOT_UNIQUE_OFFSET,
            );
        }
        wings_abi::ValueType::StringRef => {
            let (slot_ptr, _) = emit_inline_slot_checked(
                builder,
                pointer_type,
                context,
                value,
                slow_block,
                |builder, slot_layout| {
                    builder.ins().icmp_imm(
                        IntCC::Equal,
                        slot_layout,
                        i64::from(wings_abi::HEAP_LAYOUT_STRING),
                    )
                },
            );
            let zero_i8 = builder.ins().iconst(types::I8, 0);
            builder.ins().store(
                MemFlags::new(),
                zero_i8,
                slot_ptr,
                wings_abi::HEAP_SLOT_UNIQUE_OFFSET,
            );
        }
        wings_abi::ValueType::RecordRef(schema) => {
            let expected = i64::from(wings_abi::HEAP_LAYOUT_NAMED_BASE + schema);
            let (slot_ptr, _) = emit_inline_slot_checked(
                builder,
                pointer_type,
                context,
                value,
                slow_block,
                |builder, slot_layout| builder.ins().icmp_imm(IntCC::Equal, slot_layout, expected),
            );
            let zero_i8 = builder.ins().iconst(types::I8, 0);
            builder.ins().store(
                MemFlags::new(),
                zero_i8,
                slot_ptr,
                wings_abi::HEAP_SLOT_UNIQUE_OFFSET,
            );
        }
        wings_abi::ValueType::RequestId => {
            builder.ins().jump(slow_block, &[]);
            let unreachable = builder.create_block();
            builder.switch_to_block(unreachable);
        }
    }
}

/// Emits a 2-instruction inline fast path for `EmptyInts` (`[]`) using
/// `ScalarContext::heap_empty_list`, falling back to `slow_fallback` on cold miss.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_empty_ints(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    roots: Option<ShadowRoots>,
    live: &[usize],
    registers: &[Value],
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let cached = builder.ins().load(
        types::I64,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, heap_empty_list) as i32,
    );
    let has_cached = builder.ins().icmp_imm(IntCC::NotEqual, cached, 0);
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);
    builder
        .ins()
        .brif(has_cached, done_block, &[cached], slow_block, &[]);

    builder.switch_to_block(slow_block);
    publish_roots(builder, pointer_type, roots, live, registers);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}

/// Emits zero-call inline fast paths for `BytesLen`, `ByteAt`, and `ReadI64Be`
/// using `(data_ptr, data_len)` cached in `Slot::inline_fields[0..2]` for
/// `HEAP_LAYOUT_BYTES` slots.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_bytes_read(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
    index: Option<Value>,
    width: usize,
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
                i64::from(wings_abi::HEAP_LAYOUT_BYTES),
            )
        },
    );
    let data_len = builder.ins().load(
        types::I64,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_INLINE_OFFSET + 8,
    );
    let Some(index_val) = index else {
        builder.ins().jump(done_block, &[data_len]);
        builder.switch_to_block(slow_block);
        let slow_val = slow_fallback(builder);
        builder.ins().jump(done_block, &[slow_val]);
        builder.switch_to_block(done_block);
        return builder.block_params(done_block)[0];
    };
    let bounds_ok = if width == 1 {
        builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, index_val, data_len)
    } else {
        let min_len =
            builder
                .ins()
                .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, data_len, width as i64);
        let max_idx = builder.ins().iadd_imm(data_len, -(width as i64));
        let in_range = builder
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, index_val, max_idx);
        builder.ins().band(min_len, in_range)
    };
    let fast_load = builder.create_block();
    builder
        .ins()
        .brif(bounds_ok, fast_load, &[], slow_block, &[]);

    builder.switch_to_block(fast_load);
    let data_ptr = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_INLINE_OFFSET,
    );
    let offset = if pointer_type == types::I64 {
        index_val
    } else {
        builder.ins().ireduce(pointer_type, index_val)
    };
    let elem_ptr = builder.ins().iadd(data_ptr, offset);
    let result = if width == 1 {
        builder
            .ins()
            .uload8(types::I64, MemFlags::new(), elem_ptr, 0)
    } else {
        let raw = builder.ins().load(types::I64, MemFlags::new(), elem_ptr, 0);
        builder.ins().bswap(raw)
    };
    builder.ins().jump(done_block, &[result]);

    builder.switch_to_block(slow_block);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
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
    roots: Option<ShadowRoots>,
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
    builder.ins().store(
        MemFlags::new(),
        one_byte,
        slot_ptr,
        wings_abi::HEAP_SLOT_OCCUPIED_OFFSET,
    );
    builder.ins().store(
        MemFlags::new(),
        one_byte,
        slot_ptr,
        wings_abi::HEAP_SLOT_UNIQUE_OFFSET,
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
