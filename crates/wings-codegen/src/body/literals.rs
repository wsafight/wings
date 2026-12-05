use super::*;
use crate::emit::{BudgetVars, call_heap};
use cranelift_codegen::ir::GlobalValue;

pub(super) fn declare_literals(
    module: &mut ObjectModule,
    func: &mut cranelift_codegen::ir::Function,
    function: &Function,
) -> Result<Vec<Option<GlobalValue>>, String> {
    let mut literals = Vec::with_capacity(function.instructions.len());
    for instruction in &function.instructions {
        let raw_bytes: Option<&[u8]> = match &instruction.operation {
            Operation::StringLiteral(value) => Some(value.as_bytes()),
            Operation::BytesLiteral(value) => Some(value.as_slice()),
            _ => None,
        };
        let literal = if let Some(bytes) = raw_bytes {
            let identifier = module
                .declare_anonymous_data(false, false)
                .map_err(|error| error.to_string())?;
            let mut data = DataDescription::new();
            data.define(if bytes.is_empty() {
                vec![0].into_boxed_slice()
            } else {
                bytes.into()
            });
            module
                .define_data(identifier, &data)
                .map_err(|error| error.to_string())?;
            Some(module.declare_data_in_func(identifier, func))
        } else {
            None
        };
        literals.push(literal);
    }
    Ok(literals)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_literal_op(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context_ptr: Value,
    budget: BudgetVars,
    heap_signature: SigRef,
    heap_output: Option<Value>,
    literal: Option<GlobalValue>,
    op_code: u32,
    length: usize,
    exit: Block,
) -> Result<Value, String> {
    let output = heap_output.ok_or("missing literal heap scratch")?;
    let address = builder
        .ins()
        .global_value(pointer_type, literal.ok_or("missing literal data")?);
    builder.ins().store(MemFlags::new(), address, output, 0);
    let length = builder.ins().iconst(types::I64, length as i64);
    builder.ins().store(MemFlags::new(), length, output, 8);
    let unused = builder.ins().iconst(types::I64, 0);
    builder.ins().store(MemFlags::new(), unused, output, 16);
    Ok(call_heap(
        builder,
        pointer_type,
        context_ptr,
        budget,
        heap_signature,
        op_code,
        output,
        output,
        exit,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_to_string_op(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context_ptr: Value,
    budget: BudgetVars,
    heap_signature: SigRef,
    heap_output: Option<Value>,
    op_code: u32,
    operand: Value,
    exit: Block,
) -> Result<Value, String> {
    Ok(call_heap(
        builder,
        pointer_type,
        context_ptr,
        budget,
        heap_signature,
        op_code,
        operand,
        heap_output.ok_or("missing heap operation scratch")?,
        exit,
    ))
}
