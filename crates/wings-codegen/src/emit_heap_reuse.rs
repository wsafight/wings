use super::emit::{BudgetVars, ShadowRoots, call_heap, publish_roots};
use super::emit_heap::emit_inline_slot_checked;
use super::emit_heap_alloc::emit_inline_slot_alloc;
use super::*;

/// Clears `Slot::unique` (`HEAP_SLOT_UNIQUE_OFFSET = 31`) on a validated live
/// reference before passing it across a non-tail managed call boundary so the
/// callee cannot reuse a slot that remains live in the caller's frame or
/// `ShadowFrame`.
pub(super) fn emit_pin_shared_ref(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
) {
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
    let ok = builder.ins().band(has_slots, in_bounds);

    let check_block = builder.create_block();
    let pin_block = builder.create_block();
    let done_block = builder.create_block();
    builder.ins().brif(ok, check_block, &[], done_block, &[]);

    builder.switch_to_block(check_block);
    let idx_ext = builder.ins().uextend(pointer_type, slot_idx);
    let byte_off = builder
        .ins()
        .ishl_imm(idx_ext, i64::from(wings_abi::HEAP_SLOT_SHIFT));
    let slot_ptr = builder.ins().iadd(slots_ptr, byte_off);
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
    let is_occ = builder.ins().icmp_imm(IntCC::NotEqual, occupied, 0);
    let gen_eq = builder.ins().icmp(IntCC::Equal, slot_gen, ref_gen);
    let valid = builder.ins().band(is_occ, gen_eq);
    builder.ins().brif(valid, pin_block, &[], done_block, &[]);

    builder.switch_to_block(pin_block);
    let zero_i8 = builder.ins().iconst(types::I8, 0);
    builder.ins().store(
        MemFlags::new(),
        zero_i8,
        slot_ptr,
        wings_abi::HEAP_SLOT_UNIQUE_OFFSET,
    );
    builder.ins().jump(done_block, &[]);

    builder.switch_to_block(done_block);
}

/// Perceus in-place slot reuse fast path: when `donor` points to an occupied,
/// uniquely-owned inline slot (`Slot::unique != 0`) with non-wrapping generation
/// (`1..u32::MAX`), overwrites `(field0, field1, layout_id)` in place, bumps
/// `slot.generation` by 1 so stale capabilities are invalidated, and returns
/// the new handle with zero `free_bits` or `heap_inline_allocs` traffic.
/// Falls through to `fallback_alloc` whenever `donor` is shared, pinned, or stale.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_reuse_or_alloc(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    donor: Value,
    layout_id: u16,
    field0: Value,
    field1: Value,
    fallback_alloc: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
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
    let slot_idx = builder.ins().ireduce(types::I32, donor);
    let ref_gen_i64 = builder.ins().ushr_imm(donor, 32);
    let ref_gen = builder.ins().ireduce(types::I32, ref_gen_i64);
    let max_u32 = builder.ins().iconst(types::I32, i64::from(u32::MAX));

    let has_slots = builder.ins().icmp_imm(IntCC::NotEqual, slots_ptr, 0);
    let in_bounds = builder
        .ins()
        .icmp(IntCC::UnsignedLessThan, slot_idx, capacity);
    let nonzero_gen = builder.ins().icmp_imm(IntCC::NotEqual, ref_gen, 0);
    let below_max = builder.ins().icmp(IntCC::NotEqual, ref_gen, max_u32);
    let c0 = builder.ins().band(has_slots, in_bounds);
    let c1 = builder.ins().band(nonzero_gen, below_max);
    let bounds_ok = builder.ins().band(c0, c1);

    let check_slot = builder.create_block();
    let reuse_hit = builder.create_block();
    let miss_block = builder.create_block();
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);

    builder
        .ins()
        .brif(bounds_ok, check_slot, &[], miss_block, &[]);

    builder.switch_to_block(check_slot);
    let idx_ext = builder.ins().uextend(pointer_type, slot_idx);
    let byte_off = builder
        .ins()
        .ishl_imm(idx_ext, i64::from(wings_abi::HEAP_SLOT_SHIFT));
    let slot_ptr = builder.ins().iadd(slots_ptr, byte_off);
    let occupied = builder.ins().load(
        types::I8,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_OCCUPIED_OFFSET,
    );
    let unique = builder.ins().load(
        types::I8,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_UNIQUE_OFFSET,
    );
    let slot_gen = builder.ins().load(
        types::I32,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_GENERATION_OFFSET,
    );
    let occ_and_uniq = builder.ins().band(occupied, unique);
    let flags_ok = builder.ins().icmp_imm(IntCC::NotEqual, occ_and_uniq, 0);
    let gen_ok = builder.ins().icmp(IntCC::Equal, slot_gen, ref_gen);
    let can_reuse = builder.ins().band(flags_ok, gen_ok);
    builder
        .ins()
        .brif(can_reuse, reuse_hit, &[], miss_block, &[]);

    builder.switch_to_block(reuse_hit);
    let next_gen = builder.ins().iadd_imm(slot_gen, 1);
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
    builder.ins().store(
        MemFlags::new(),
        next_gen,
        slot_ptr,
        wings_abi::HEAP_SLOT_GENERATION_OFFSET,
    );
    let layout_val = builder.ins().iconst(types::I16, i64::from(layout_id));
    builder.ins().store(
        MemFlags::new(),
        layout_val,
        slot_ptr,
        wings_abi::HEAP_SLOT_LAYOUT_OFFSET,
    );
    let gen_i64 = builder.ins().uextend(types::I64, next_gen);
    let gen_hi = builder.ins().ishl_imm(gen_i64, 32);
    let idx_i64 = builder.ins().uextend(types::I64, slot_idx);
    let handle = builder.ins().bor(gen_hi, idx_i64);
    builder.ins().jump(done_block, &[handle]);

    builder.switch_to_block(miss_block);
    let allocated = fallback_alloc(builder);
    builder.ins().jump(done_block, &[allocated]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_prepend_int(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    budget: BudgetVars,
    heap_signature: SigRef,
    output: Value,
    value: usize,
    tail: usize,
    is_ref_head: bool,
    donor: Option<Value>,
    roots: Option<ShadowRoots>,
    live: &[usize],
    registers: &[Value],
    exit: Block,
) -> Value {
    let layout = if is_ref_head {
        wings_abi::HEAP_LAYOUT_CONS_REF_LIST
    } else {
        wings_abi::HEAP_LAYOUT_CONS_LIST
    };
    let slow_op = if is_ref_head {
        HEAP_PREPEND_REF
    } else {
        HEAP_PREPEND_INT
    };
    let slow_tail = builder.create_block();
    builder.set_cold_block(slow_tail);
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    let (tail_slot_ptr, _) = emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        registers[tail],
        slow_tail,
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
        tail_slot_ptr,
        wings_abi::HEAP_SLOT_UNIQUE_OFFSET,
    );
    if is_ref_head {
        let (head_slot_ptr, _) = emit_inline_slot_checked(
            builder,
            pointer_type,
            context,
            registers[value],
            slow_tail,
            |builder, _| builder.ins().iconst(types::I1, 1),
        );
        builder.ins().store(
            MemFlags::new(),
            zero_i8,
            head_slot_ptr,
            wings_abi::HEAP_SLOT_UNIQUE_OFFSET,
        );
    }
    let alloc_fresh = |builder: &mut FunctionBuilder<'_>| {
        emit_inline_slot_alloc(
            builder,
            pointer_type,
            context,
            layout,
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
                    slow_op,
                    registers[value],
                    output,
                    exit,
                )
            },
        )
    };
    let allocated = if let Some(donor_val) = donor {
        emit_reuse_or_alloc(
            builder,
            pointer_type,
            context,
            donor_val,
            layout,
            registers[value],
            registers[tail],
            alloc_fresh,
        )
    } else {
        alloc_fresh(builder)
    };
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
        slow_op,
        registers[value],
        output,
        exit,
    );
    builder.ins().jump(done, &[fallback]);

    builder.switch_to_block(done);
    builder.block_params(done)[0]
}
