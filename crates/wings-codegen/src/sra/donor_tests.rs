use wings_abi::ValueType;
use wings_ir::{Function, Instruction, Operation, Operator};

use super::RecordAnalysis;

fn inst(ty: ValueType, operation: Operation) -> Instruction {
    Instruction { ty, operation }
}

#[test]
fn perceus_reuse_selects_loop_carried_donor_and_rejects_aliased_branch_merge() {
    // Loop-carried Pair update: p_phi (reg 4) dies at RecordField(4, 1) (reg 7),
    // and RecordNew (reg 10) reuses reg 4 in place!
    let loop_fn = Function {
        instructions: vec![
            inst(ValueType::Int, Operation::Constant(0)),  // 0
            inst(ValueType::Int, Operation::Constant(10)), // 1
            inst(
                ValueType::RecordRef(0),
                Operation::RecordNew {
                    schema: 0,
                    arguments: vec![0, 0],
                },
            ), // 2: init_p
            inst(ValueType::Int, Operation::Loop(vec![0, 2])), // 3: i_phi
            inst(ValueType::RecordRef(0), Operation::PhiValue(1)), // 4: p_phi
            inst(
                ValueType::Bool,
                Operation::Compare(wings_ir::Comparison::Less, 3, 1),
            ), // 5
            inst(ValueType::Unit, Operation::While(5, vec![3, 4])), // 6
            inst(
                ValueType::Int,
                Operation::RecordField { value: 4, field: 0 },
            ), // 7
            inst(
                ValueType::Int,
                Operation::RecordField { value: 4, field: 1 },
            ), // 8 (p_phi dies here!)
            inst(ValueType::Int, Operation::Constant(1)),  // 9
            inst(ValueType::Int, Operation::Binary(Operator::Add, 7, 3)), // 10
            inst(ValueType::Int, Operation::Binary(Operator::Add, 8, 9)), // 11
            inst(
                ValueType::RecordRef(0),
                Operation::RecordNew {
                    schema: 0,
                    arguments: vec![10, 11],
                },
            ), // 12: next_p -> reuses 4!
            inst(ValueType::Int, Operation::Binary(Operator::Add, 3, 9)), // 13
            inst(ValueType::Int, Operation::EndLoop(vec![13, 12])), // 14
            inst(ValueType::RecordRef(0), Operation::PhiValue(1)), // 15
        ],
        state: 0,
        reply: 15,
    };
    let mut analysis = RecordAnalysis::analyze(&loop_fn);
    let mut plan = loop_fn.root_plan();
    analysis.rewrite_root_plan(&loop_fn, &mut plan);
    let donors = analysis.compute_reuse_donors(&loop_fn, &plan);
    assert_eq!(donors[12], Some(4));

    // Aliased branch merge: `a` (reg 1) may equal `b` (reg 4) while `a` stays live
    // past `c = RecordNew` (reg 7) for `a.x` (reg 8) -> MUST NOT reuse `b`!
    let aliased_fn = Function {
        instructions: vec![
            inst(ValueType::Bool, Operation::Argument(0)), // 0: cond
            inst(
                ValueType::RecordRef(0),
                Operation::RecordNew {
                    schema: 0,
                    arguments: vec![],
                },
            ), // 1: a
            inst(ValueType::Unit, Operation::If(0)),       // 2
            inst(ValueType::Unit, Operation::Else(vec![1])), // 3: then returns a
            inst(
                ValueType::RecordRef(0),
                Operation::RecordNew {
                    schema: 0,
                    arguments: vec![],
                },
            ), // 4: else alloc
            inst(ValueType::RecordRef(0), Operation::EndIf(vec![4])), // 5: b (aliases a!)
            inst(
                ValueType::Int,
                Operation::RecordField { value: 5, field: 0 },
            ), // 6 (b dies here)
            inst(
                ValueType::RecordRef(0),
                Operation::RecordNew {
                    schema: 0,
                    arguments: vec![],
                },
            ), // 7: c (a is still live!)
            inst(
                ValueType::Int,
                Operation::RecordField { value: 1, field: 0 },
            ), // 8: reads a!
        ],
        state: 8,
        reply: 7,
    };
    let mut alias_analysis = RecordAnalysis::analyze(&aliased_fn);
    let mut alias_plan = aliased_fn.root_plan();
    alias_analysis.rewrite_root_plan(&aliased_fn, &mut alias_plan);
    let alias_donors = alias_analysis.compute_reuse_donors(&aliased_fn, &alias_plan);
    assert_eq!(alias_donors[7], None);
}

#[test]
fn forwarded_death_read_still_donates_its_source() {
    // b1 (reg 3) is the CSE survivor and b2 (reg 4) forwards to it; the
    // forwarding replaces the load but not the consumption, so reg 4 is
    // still where `r` (reg 0) dies and the trailing RecordNew may reuse
    // its slot.
    let function = Function {
        instructions: vec![
            inst(ValueType::RecordRef(0), Operation::Argument(0)), // 0: r
            inst(ValueType::Int, Operation::Constant(1)),          // 1
            inst(ValueType::Int, Operation::Constant(2)),          // 2
            inst(
                ValueType::Int,
                Operation::RecordField { value: 0, field: 0 },
            ), // 3: b1 (CSE survivor)
            inst(
                ValueType::Int,
                Operation::RecordField { value: 0, field: 0 },
            ), // 4: b2 -> forwarded, r dies here
            inst(
                ValueType::RecordRef(0),
                Operation::RecordNew {
                    schema: 0,
                    arguments: vec![1, 2],
                },
            ), // 5: reuses 0
        ],
        state: 5,
        reply: 5,
    };
    let mut analysis = RecordAnalysis::analyze(&function);
    assert_eq!(analysis.forwarded[4], Some(3));
    let mut plan = function.root_plan();
    analysis.rewrite_root_plan(&function, &mut plan);
    let donors = analysis.compute_reuse_donors(&function, &plan);
    assert_eq!(donors[5], Some(0));
}

#[test]
fn aliased_operand_is_not_reused_as_donor() {
    // `x` (reg 1) is aliased through an `if` merge into `m` (reg 6). After
    // `x` dies at its field read (reg 7), `y = RecordNew(m, ..)` (reg 8)
    // consumes `m` as its last use; static analysis must refuse `x` as a
    // reuse donor because `m` is in `x`'s alias class.
    let function = Function {
        instructions: vec![
            inst(ValueType::Bool, Operation::Argument(0)), // 0: cond
            inst(ValueType::RecordRef(0), Operation::Argument(1)), // 1: x
            inst(ValueType::Int, Operation::Constant(7)),  // 2: c
            inst(ValueType::Unit, Operation::If(0)),       // 3
            inst(ValueType::Unit, Operation::Else(vec![1])), // 4
            inst(ValueType::RecordRef(0), Operation::EndIf(vec![1])), // 5: m (alias of x)
            inst(
                ValueType::Int,
                Operation::RecordField { value: 1, field: 0 },
            ), // 6: x dies here
            inst(
                ValueType::RecordRef(0),
                Operation::RecordNew {
                    schema: 0,
                    arguments: vec![5, 2],
                },
            ), // 7: consumes m (alias of x), must not reuse x
        ],
        state: 7,
        reply: 7,
    };
    let mut analysis = RecordAnalysis::analyze(&function);
    let mut plan = function.root_plan();
    analysis.rewrite_root_plan(&function, &mut plan);
    let donors = analysis.compute_reuse_donors(&function, &plan);
    assert_eq!(donors[7], None);
}

#[test]
fn loop_exit_phi_merges_with_pre_loop_alias_class() {
    // `x` (reg 1) enters a loop that may execute zero iterations. After
    // `EndLoop` produces `x_exit` (reg 4), `x` is still returned as state,
    // so `x_exit` and `x` must share an alias class and `inplace_safe`
    // must refuse in-place mutation on `x_exit`.
    let function = Function {
        instructions: vec![
            inst(ValueType::Bool, Operation::Argument(0)), // 0: cond
            inst(ValueType::BytesRef, Operation::Argument(1)), // 1: x
            inst(ValueType::BytesRef, Operation::Loop(vec![1])), // 2: header phi
            inst(ValueType::Unit, Operation::While(0, vec![2])), // 3: exit check
            inst(ValueType::BytesRef, Operation::EndLoop(vec![2])), // 4: x_exit
            inst(ValueType::Int, Operation::Constant(0)),  // 5: offset
            inst(ValueType::Int, Operation::Constant(42)), // 6: byte
            inst(ValueType::BytesRef, Operation::ReplaceByte([4, 5, 6])), // 7: mutating x_exit while x (reg 1) is still live as state
        ],
        state: 1,
        reply: 7,
    };
    let mut analysis = RecordAnalysis::analyze(&function);
    let mut plan = function.root_plan();
    analysis.rewrite_root_plan(&function, &mut plan);
    assert_eq!(analysis.alias_class(1), analysis.alias_class(4));
    assert!(!analysis.inplace_safe(4, 7, &[], function.state, function.reply));
}

#[test]
fn retract_elided_recursively_unelides_nested_operands() {
    // Nested elided records `r1 = RecordNew(a, b)` and `r2 = RecordNew(r1, c)`.
    // Pre-SRA `plan.capacity` is 3 (at reg 3: a, b, c), whereas at reg 6
    // `live` is `[r2, d]` (2 roots) and expanding `r2` yields `[a, b, c, d]`
    // (4 roots > 3). Retracting `r2` must also retract `r1` so codegen does
    // not pass a null handle `0` to `RecordNew(r1, c)`.
    let function = Function {
        instructions: vec![
            inst(ValueType::BytesRef, Operation::Argument(0)), // 0: a
            inst(ValueType::BytesRef, Operation::Argument(1)), // 1: b
            inst(ValueType::BytesRef, Operation::Argument(2)), // 2: c
            inst(
                ValueType::RecordRef(0),
                Operation::RecordNew {
                    schema: 0,
                    arguments: vec![0, 1],
                },
            ), // 3: r1
            inst(
                ValueType::RecordRef(1),
                Operation::RecordNew {
                    schema: 1,
                    arguments: vec![3, 2],
                },
            ), // 4: r2
            inst(ValueType::Int, Operation::Constant(0)),      // 5: zero
            inst(ValueType::ListRef, Operation::EmptyInts),    // 6: d (live: r2)
            inst(ValueType::Bool, Operation::IsEmptyInts(6)), // 7: live: r2, d -> expands to a,b,c,d (4 > 3)
            inst(
                ValueType::RecordRef(0),
                Operation::RecordField { value: 4, field: 0 },
            ), // 8: forwards to r1
            inst(
                ValueType::BytesRef,
                Operation::RecordField { value: 8, field: 0 },
            ), // 9: forwards to a
            inst(ValueType::Int, Operation::BytesLen(9)),     // 10
        ],
        state: 6,
        reply: 10,
    };
    let mut analysis = RecordAnalysis::analyze(&function);
    assert!(analysis.elided[3]);
    assert!(analysis.elided[4]);
    let mut plan = function.root_plan();
    let cap = plan.capacity;
    assert_eq!(cap, 3);
    analysis.rewrite_root_plan_bounded(&function, &mut plan, cap);
    assert!(!analysis.elided[4]);
    assert!(!analysis.elided[3]);
}

#[test]
fn head_and_tail_reads_forward_through_prepend_constructors() {
    // Non-escaping int list: head forwards to the prepended element and
    // tail forwards to the prior list, eliding the prepend allocation.
    let function = Function {
        instructions: vec![
            inst(ValueType::Int, Operation::Constant(1)),   // 0
            inst(ValueType::ListRef, Operation::EmptyInts), // 1
            inst(ValueType::ListRef, Operation::PrependInt(0, 1)), // 2
            inst(ValueType::Int, Operation::HeadInt(2)),    // 3 -> 0
            inst(ValueType::ListRef, Operation::TailInts(2)), // 4 -> 1
            inst(ValueType::Bool, Operation::IsEmptyInts(4)), // 5
        ],
        state: 5,
        reply: 3,
    };
    let analysis = RecordAnalysis::analyze(&function);
    assert_eq!(analysis.forwarded[3], Some(0));
    assert_eq!(analysis.forwarded[4], Some(1));
    assert!(analysis.elided[2], "non-escaping prepend should be elided");
}

#[test]
fn head_and_tail_ref_reads_forward_through_prepend_ref() {
    let function = Function {
        instructions: vec![
            inst(ValueType::ListRef, Operation::EmptyInts), // 0
            inst(ValueType::ListRef, Operation::EmptyInts), // 1
            inst(ValueType::ListRef, Operation::PrependRef(0, 1)), // 2
            inst(ValueType::ListRef, Operation::HeadRef(2)), // 3 -> 0
            inst(ValueType::ListRef, Operation::TailRefs(2)), // 4 -> 1
            inst(ValueType::Bool, Operation::IsEmptyInts(3)), // 5
            inst(ValueType::Bool, Operation::IsEmptyInts(4)), // 6
            inst(ValueType::Bool, Operation::Binary(Operator::Add, 5, 6)), // 7 keeps both reads alive
        ],
        state: 7,
        reply: 7,
    };
    let analysis = RecordAnalysis::analyze(&function);
    assert_eq!(analysis.forwarded[3], Some(0));
    assert_eq!(analysis.forwarded[4], Some(1));
    assert!(analysis.elided[2]);
}

#[test]
fn prepend_survives_when_it_escapes_as_reply() {
    let function = Function {
        instructions: vec![
            inst(ValueType::Int, Operation::Constant(1)),
            inst(ValueType::ListRef, Operation::EmptyInts),
            inst(ValueType::ListRef, Operation::PrependInt(0, 1)),
            inst(ValueType::Int, Operation::HeadInt(2)),
        ],
        state: 2,
        reply: 2,
    };
    let analysis = RecordAnalysis::analyze(&function);
    // The forwarded read happens, but the list itself escapes so the
    // allocation must remain.
    assert_eq!(analysis.forwarded[3], Some(0));
    assert!(!analysis.elided[2]);
}

#[test]
fn inplace_safe_accepts_unaliased_operands_and_rejects_observers() {
    let function = Function {
        instructions: vec![
            inst(ValueType::BytesRef, Operation::Argument(1)), // 0: x
            inst(ValueType::Int, Operation::Constant(0)),      // 1
            inst(ValueType::Int, Operation::Constant(42)),     // 2
            inst(ValueType::BytesRef, Operation::ReplaceByte([0, 1, 2])), // 3
        ],
        state: 3,
        reply: 3,
    };
    let analysis = RecordAnalysis::analyze(&function);
    // No aliases and no surviving observers: mutation in place is sound.
    assert!(analysis.inplace_safe(0, 3, &[], 3, 3));
    // A live register in the same alias class blocks in-place mutation.
    assert!(!analysis.inplace_safe(0, 3, &[0], 3, 3));
    // When the operand itself is returned as state (defined before the
    // mutation), in-place reuse is unsound.
    assert!(!analysis.inplace_safe(0, 3, &[], 0, 3));
    // The output register itself never counts as an observer.
    assert!(analysis.inplace_safe(0, 3, &[3], 3, 3));
}

#[test]
fn intervening_effect_or_allocation_resets_reuse_donor() {
    // The donor record dies at its field read, but an intervening effect
    // (or runtime allocation) may reclaim its slot before the next inline
    // allocation, so no reuse is allowed.
    for blocker in [
        inst(ValueType::Pid, Operation::SelfPid),
        inst(ValueType::Unit, Operation::Collect),
        inst(ValueType::BytesRef, Operation::FillBytes(1, 1)),
    ] {
        let function = Function {
            instructions: vec![
                inst(ValueType::RecordRef(0), Operation::Argument(0)), // 0: r
                inst(ValueType::Int, Operation::Constant(1)),          // 1
                inst(
                    ValueType::Int,
                    Operation::RecordField { value: 0, field: 0 },
                ), // 2: r dies here
                blocker, // 3: intervening effect/allocation
                inst(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![1],
                    },
                ), // 4: must not reuse 0
            ],
            state: 4,
            reply: 4,
        };
        let mut analysis = RecordAnalysis::analyze(&function);
        let mut plan = function.root_plan();
        analysis.rewrite_root_plan(&function, &mut plan);
        let donors = analysis.compute_reuse_donors(&function, &plan);
        assert_eq!(donors[4], None, "donor must not survive the blocker");
    }
}

#[test]
fn straight_line_reuse_selects_dead_donor_for_prepend() {
    // r dies at its field read and the very next list prepend may reuse
    // its inline slot: no control flow, effects, or allocations intervene.
    let function = Function {
        instructions: vec![
            inst(ValueType::RecordRef(0), Operation::Argument(0)), // 0: r
            inst(ValueType::Int, Operation::Constant(7)),          // 1
            inst(ValueType::ListRef, Operation::EmptyInts),        // 2
            inst(
                ValueType::Int,
                Operation::RecordField { value: 0, field: 0 },
            ), // 3: r dies here
            inst(ValueType::ListRef, Operation::PrependInt(1, 2)), // 4: reuse 0
        ],
        state: 4,
        reply: 4,
    };
    let mut analysis = RecordAnalysis::analyze(&function);
    let mut plan = function.root_plan();
    analysis.rewrite_root_plan(&function, &mut plan);
    let donors = analysis.compute_reuse_donors(&function, &plan);
    assert_eq!(donors[4], Some(0));
}

#[test]
fn byte_at_and_read_i64_be_with_distinct_offsets_do_not_forward() {
    let function = Function {
        instructions: vec![
            inst(ValueType::BytesRef, Operation::Argument(0)), // 0
            inst(ValueType::Int, Operation::Constant(0)),      // 1
            inst(ValueType::Int, Operation::Constant(8)),      // 2
            inst(ValueType::Int, Operation::ByteAt(0, 1)),     // 3
            inst(ValueType::Int, Operation::ByteAt(0, 2)),     // 4 different offset
            inst(ValueType::Int, Operation::ByteAt(0, 1)),     // 5 same as 3
            inst(ValueType::Int, Operation::ReadI64Be(0, 2)),  // 6
            inst(ValueType::Int, Operation::ReadI64Be(0, 2)),  // 7 same as 6
            inst(ValueType::Int, Operation::Binary(Operator::Add, 4, 5)), // 8
            inst(ValueType::Int, Operation::Binary(Operator::Add, 7, 8)), // 9
            inst(ValueType::Int, Operation::Binary(Operator::Add, 3, 9)), // 10
        ],
        state: 10,
        reply: 10,
    };
    let analysis = RecordAnalysis::analyze(&function);
    assert_eq!(analysis.forwarded[4], None);
    assert_eq!(analysis.forwarded[5], Some(3));
    assert_eq!(analysis.forwarded[6], None);
    assert_eq!(analysis.forwarded[7], Some(6));
}
