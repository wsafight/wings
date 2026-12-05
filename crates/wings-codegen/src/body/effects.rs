use super::*;
use crate::emit::{BudgetVars, fail_if_to, flush_budget, reload_budget};

pub(super) fn is_effect_op(operation: &Operation) -> bool {
    matches!(
        operation,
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
            | Operation::CancelRequest(_)
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_effect_op(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context_ptr: Value,
    budget: BudgetVars,
    effect_signature: SigRef,
    effect_arguments: Option<Value>,
    function: &Function,
    operation_ir: &Operation,
    registers: &[Value],
    exit: Block,
) -> Result<Value, String> {
    let (operation, handler, arguments): (_, _, &[usize]) = match operation_ir {
        Operation::SendSelf { handler, arguments } => {
            (wings_abi::EFFECT_SEND_SELF, *handler, arguments)
        }
        Operation::SendAfterSelf {
            handler, arguments, ..
        } => (wings_abi::EFFECT_SEND_AFTER_SELF, *handler, arguments),
        Operation::Send {
            handler, arguments, ..
        } => (wings_abi::EFFECT_SEND, *handler, arguments),
        Operation::SendActor {
            actor,
            handler,
            arguments,
            ..
        } => (
            wings_abi::EFFECT_SEND_ACTOR,
            wings_abi::encode_actor_handler(*actor, *handler)? as usize,
            arguments,
        ),
        Operation::SendAfter {
            handler, arguments, ..
        } => (wings_abi::EFFECT_SEND_AFTER, *handler, arguments),
        Operation::SendAfterActor {
            actor,
            handler,
            arguments,
            ..
        } => (
            wings_abi::EFFECT_SEND_AFTER_ACTOR,
            wings_abi::encode_actor_handler(*actor, *handler)? as usize,
            arguments,
        ),
        Operation::Monitor { handler, .. } => (wings_abi::EFFECT_MONITOR, *handler, &[]),
        Operation::Hostcall { arguments, .. } => (wings_abi::EFFECT_HOSTCALL, 0, arguments),
        Operation::SelfPid => (wings_abi::EFFECT_SELF_PID, 0, &[]),
        Operation::SpawnSelf => (wings_abi::EFFECT_SPAWN_SELF, 0, &[]),
        Operation::SpawnActor(actor) => (wings_abi::EFFECT_SPAWN_ACTOR, *actor, &[]),
        Operation::Request {
            handler, arguments, ..
        } => (wings_abi::EFFECT_REQUEST, *handler, arguments),
        Operation::RequestActor {
            actor,
            handler,
            arguments,
            ..
        } => (
            wings_abi::EFFECT_REQUEST_ACTOR,
            wings_abi::encode_actor_handler(*actor, *handler)? as usize,
            arguments,
        ),
        Operation::CancelRequest(_) => (wings_abi::EFFECT_CANCEL_REQUEST, 0, &[]),
        _ => unreachable!(),
    };
    let request = effect_arguments.ok_or("missing effect argument storage")?;
    let list_mask = arguments
        .iter()
        .enumerate()
        .fold(0u64, |mask, (index, register)| {
            mask | (u64::from(function.instructions[*register].ty == wings_abi::ValueType::ListRef)
                << index)
        });
    let list_mask = builder.ins().iconst(types::I64, list_mask as i64);
    builder.ins().store(
        MemFlags::new(),
        list_mask,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, list_mask) as i32,
    );
    let bytes_mask = arguments
        .iter()
        .enumerate()
        .fold(0u64, |mask, (index, register)| {
            mask | (u64::from(
                function.instructions[*register].ty == wings_abi::ValueType::BytesRef,
            ) << index)
        });
    let bytes_mask = builder.ins().iconst(types::I64, bytes_mask as i64);
    builder.ins().store(
        MemFlags::new(),
        bytes_mask,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, bytes_mask) as i32,
    );
    let string_mask = arguments
        .iter()
        .enumerate()
        .fold(0u64, |mask, (index, register)| {
            mask | (u64::from(
                function.instructions[*register].ty == wings_abi::ValueType::StringRef,
            ) << index)
        });
    let string_mask = builder.ins().iconst(types::I64, string_mask as i64);
    builder.ins().store(
        MemFlags::new(),
        string_mask,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, string_mask) as i32,
    );
    let buffer = builder
        .ins()
        .iadd_imm(request, i64::from(EFFECT_ARGUMENT_OFFSET));
    let output = builder
        .ins()
        .iadd_imm(request, i64::from(EFFECT_RESULT_OFFSET));
    for (index, register) in arguments.iter().enumerate() {
        builder.ins().store(
            MemFlags::new(),
            registers[*register],
            buffer,
            (index * 8) as i32,
        );
    }
    let callback = builder.ins().load(
        pointer_type,
        MemFlags::new().with_readonly(),
        context_ptr,
        std::mem::offset_of!(ScalarContext, effect_call) as i32,
    );
    let missing = builder.ins().icmp_imm(IntCC::Equal, callback, 0);
    fail_if_to(builder, missing, STATUS_INVALID_CONTROL, exit);
    let target = builder.ins().iconst(types::I32, handler as i64);
    let operation = builder.ins().iconst(types::I32, i64::from(operation));
    let pid = match operation_ir {
        Operation::Send { target, .. }
        | Operation::SendActor { target, .. }
        | Operation::SendAfter { target, .. }
        | Operation::SendAfterActor { target, .. }
        | Operation::Monitor { target, .. }
        | Operation::Request { target, .. }
        | Operation::RequestActor { target, .. } => registers[*target],
        Operation::CancelRequest(target) => registers[*target],
        _ => builder.ins().iconst(types::I64, 0),
    };
    let count = builder.ins().iconst(pointer_type, arguments.len() as i64);
    let (completion, timeout) = match operation_ir {
        Operation::Request {
            callback, timeout, ..
        }
        | Operation::RequestActor {
            callback, timeout, ..
        } => (*callback, registers[*timeout]),
        Operation::SendAfterSelf { delay, .. }
        | Operation::SendAfter { delay, .. }
        | Operation::SendAfterActor { delay, .. } => (0, registers[*delay]),
        Operation::Hostcall { timeout, .. } => (0, registers[*timeout]),
        _ => (0, builder.ins().iconst(types::I64, 0)),
    };
    let completion = builder.ins().iconst(types::I32, completion as i64);
    builder.ins().store(
        MemFlags::new(),
        completion,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, callback) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        timeout,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, timeout_ms) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        operation,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, operation) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        target,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, handler) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        pid,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, target) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        buffer,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, arguments) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        count,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, count) as i32,
    );
    flush_budget(builder, context_ptr, budget);
    let call =
        builder
            .ins()
            .call_indirect(effect_signature, callback, &[context_ptr, request, output]);
    let status = builder.inst_results(call)[0];
    let failed = builder.ins().icmp_imm(IntCC::NotEqual, status, 0);
    let continued = builder.create_block();
    builder.ins().brif(failed, exit, &[status], continued, &[]);
    builder.switch_to_block(continued);
    reload_budget(builder, context_ptr, budget);
    Ok(builder.ins().load(types::I64, MemFlags::new(), output, 0))
}
