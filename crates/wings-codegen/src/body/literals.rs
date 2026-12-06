use super::*;
use crate::emit::{BudgetVars, call_heap};
use cranelift_codegen::ir::GlobalValue;
use cranelift_module::DataId;
use std::collections::HashMap;

pub(super) fn declare_literals(
    module: &mut ObjectModule,
    func: &mut cranelift_codegen::ir::Function,
    function: &Function,
    pool: &mut HashMap<Vec<u8>, DataId>,
) -> Result<Vec<Option<GlobalValue>>, String> {
    let mut literals = Vec::with_capacity(function.instructions.len());
    let mut seen: HashMap<DataId, GlobalValue> = HashMap::new();
    for instruction in &function.instructions {
        let raw_bytes: Option<&[u8]> = match &instruction.operation {
            Operation::StringLiteral(value) => Some(value.as_bytes()),
            Operation::FormatString { blob, .. } if !blob.is_empty() => Some(blob.as_bytes()),
            Operation::BytesLiteral(value) => Some(value.as_slice()),
            _ => None,
        };
        let literal = if let Some(bytes) = raw_bytes {
            let data_id = if let Some(&existing_id) = pool.get(bytes) {
                existing_id
            } else {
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
                pool.insert(bytes.to_vec(), identifier);
                identifier
            };
            let gv = *seen
                .entry(data_id)
                .or_insert_with(|| module.declare_data_in_func(data_id, func));
            Some(gv)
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

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_format_string_op(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context_ptr: Value,
    budget: BudgetVars,
    heap_signature: SigRef,
    heap_output: Option<Value>,
    literal: Option<GlobalValue>,
    function: &Function,
    blob_len: usize,
    pieces: &[wings_ir::FormatPiece],
    arguments: &[usize],
    index: usize,
    analysis: &crate::sra::RecordAnalysis,
    live_after: &[usize],
    registers: &[Value],
    exit: Block,
) -> Result<Value, String> {
    let output = heap_output.ok_or("missing format string scratch")?;
    let blob_addr = if blob_len == 0 {
        builder.ins().iconst(pointer_type, 0)
    } else {
        builder
            .ins()
            .global_value(pointer_type, literal.ok_or("missing format literal data")?)
    };
    let blob_addr_i64 = if pointer_type == types::I64 {
        blob_addr
    } else {
        builder.ins().uextend(types::I64, blob_addr)
    };
    builder
        .ins()
        .store(MemFlags::new(), blob_addr_i64, output, 0);
    let header = (blob_len as u64) | ((pieces.len() as u64) << 32);
    let header_val = builder.ins().iconst(types::I64, header as i64);
    builder.ins().store(MemFlags::new(), header_val, output, 8);
    let zero = builder.ins().iconst(types::I64, 0);
    for (idx, piece) in pieces.iter().enumerate() {
        let (desc, val) = match *piece {
            wings_ir::FormatPiece::Literal { offset, len } => {
                let d = wings_abi::FORMAT_PIECE_LITERAL
                    | (u64::from(offset) << 8)
                    | (u64::from(len) << 32);
                (d, zero)
            }
            wings_ir::FormatPiece::String(arg_i) => {
                (wings_abi::FORMAT_PIECE_STRING, registers[arguments[arg_i]])
            }
            wings_ir::FormatPiece::Int(arg_i) => {
                (wings_abi::FORMAT_PIECE_INT, registers[arguments[arg_i]])
            }
            wings_ir::FormatPiece::Bool(arg_i) => {
                (wings_abi::FORMAT_PIECE_BOOL, registers[arguments[arg_i]])
            }
        };
        let desc_val = builder.ins().iconst(types::I64, desc as i64);
        let base_off = (16 + idx * 16) as i32;
        builder
            .ins()
            .store(MemFlags::new(), desc_val, output, base_off);
        builder
            .ins()
            .store(MemFlags::new(), val, output, base_off + 8);
    }
    let inplace = matches!(pieces.first(), Some(wings_ir::FormatPiece::String(0)))
        && arguments.first().is_some_and(|&arg0| {
            let arg0_class = analysis.alias_class(arg0);
            let aliased_in_rest = pieces[1..].iter().any(|piece| match *piece {
                wings_ir::FormatPiece::String(idx) => {
                    idx == 0
                        || arguments
                            .get(idx)
                            .is_some_and(|&other| analysis.alias_class(other) == arg0_class)
                }
                _ => false,
            });
            !aliased_in_rest
                && analysis.inplace_safe(arg0, index, live_after, function.state, function.reply)
        });
    let op_code = if inplace {
        wings_abi::HEAP_FORMAT_STRING | wings_abi::HEAP_OP_INPLACE_FLAG
    } else {
        wings_abi::HEAP_FORMAT_STRING
    };
    let arg_i64 = if pointer_type == types::I64 {
        output
    } else {
        builder.ins().uextend(types::I64, output)
    };
    Ok(call_heap(
        builder,
        pointer_type,
        context_ptr,
        budget,
        heap_signature,
        op_code,
        arg_i64,
        output,
        exit,
    ))
}
