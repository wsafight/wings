use super::*;
use cranelift_codegen::ir::FuncRef;

pub(super) fn emit_managed_call(
    builder: &mut FunctionBuilder<'_>,
    callee: FuncRef,
    context_ptr: Value,
    call_storage: Option<Value>,
    arguments: &[usize],
    registers: &[Value],
    exit: Block,
) -> Result<Value, String> {
    let output = call_storage.ok_or("missing managed call storage")?;
    let buffer = builder.ins().iadd_imm(output, 16);
    for (index, register) in arguments.iter().enumerate() {
        builder.ins().store(
            MemFlags::new(),
            registers[*register],
            buffer,
            (index * 8) as i32,
        );
    }
    let state = builder.ins().iconst(types::I64, 0);
    let call = builder
        .ins()
        .call(callee, &[state, buffer, output, context_ptr]);
    let status = builder.inst_results(call)[0];
    let success = builder.ins().icmp_imm(IntCC::Equal, status, 0);
    let continuation = builder.create_block();
    let failure = builder.create_block();
    builder.ins().brif(success, continuation, &[], failure, &[]);
    builder.switch_to_block(failure);
    builder.ins().jump(exit, &[status]);
    builder.switch_to_block(continuation);
    Ok(builder.ins().load(types::I64, MemFlags::new(), output, 8))
}
