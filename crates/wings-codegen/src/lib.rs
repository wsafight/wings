use std::fs;
use std::path::Path;

use crate::llvm::{
    AbiParam, Block, CallConv, DataDescription, DataId, FrameFeedback, FramePolicy, FuncId,
    FunctionBuilder, FunctionBuilderContext, IntCC, Linkage, MemFlags, Module, ObjectModule,
    SigRef, StackSlotData, Value, types,
};
use wings_abi::{
    HEAP_COLLECT, HEAP_EMPTY_INTS, HEAP_HEAD_INT, HEAP_HEAD_REF, HEAP_IS_EMPTY_INTS,
    HEAP_PREPEND_INT, HEAP_PREPEND_REF, HEAP_TAIL_INTS, HEAP_TAIL_REFS, SCALAR_ABI_VERSION,
    STATUS_BUDGET_EXHAUSTED, STATUS_CANCELLED, STATUS_DIVISION_BY_ZERO, STATUS_INVALID_CONTROL,
    STATUS_OVERFLOW, STATUS_STACK_EXHAUSTED, ScalarContext, ShadowFrame, host_target,
};
use wings_artifact::{
    BUNDLE_FORMAT_VERSION, BundleManifest, DIRECT_META_SYMBOL, FORMAT_VERSION, INITIALIZER_SYMBOL,
    Manifest, bundle_direct_handler_symbol, bundle_direct_meta_symbol, bundle_handler_symbol,
    bundle_initializer_symbol, direct_handler_symbol, handler_symbol, library_name,
};
use wings_ir::{Comparison, Function, Operation, Operator, Program};

mod body;
mod constfold;
mod direct;
mod emit;
mod emit_heap;
mod emit_heap_alloc;
mod emit_heap_reuse;
mod emit_string;
mod inline;
mod llvm;
mod sra;
mod sra_alias;

use body::{BodyKind, compile_body};
use direct::{DirectSummary, summarize_direct_function};
use emit::fail_if;

pub const MAX_SCALAR_FRAME_BYTES: u32 = 64 * 1024;
const ENTRY_STACK_MARGIN: u32 = 4 * 1024;
const EFFECT_RESULT_OFFSET: i32 = std::mem::size_of::<wings_abi::EffectRequest>() as i32;
const EFFECT_ARGUMENT_OFFSET: i32 = EFFECT_RESULT_OFFSET + 8;

pub fn build(program: &Program, directory: &Path) -> Result<(), String> {
    build_with_frame_limit(program, directory, MAX_SCALAR_FRAME_BYTES)
}

pub fn build_app(programs: &[Program], directory: &Path) -> Result<(), String> {
    if programs.is_empty() || programs.len() > wings_artifact::MAX_BUNDLE_ACTORS {
        return Err("application bundle requires 1..=32 actors".into());
    }
    let (bytes, manifests) = compile_with_frame_feedback(|module, literal_pool| {
        let mut manifests = Vec::with_capacity(programs.len());
        for (actor_index, program) in programs.iter().enumerate() {
            manifests.push(compile_actor_into_module(
                module,
                program,
                MAX_SCALAR_FRAME_BYTES,
                ENTRY_STACK_MARGIN,
                Some(actor_index),
                literal_pool,
            )?);
        }
        Ok(manifests)
    })?;
    let entry = manifests
        .iter()
        .find(|m| m.process.as_str() == "Main")
        .or_else(|| manifests.last())
        .map(|m| m.process.clone())
        .ok_or_else(|| "application bundle requires 1..=32 actors".to_string())?;
    let bundle_bytes = BundleManifest {
        format: BUNDLE_FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: host_target()?.into(),
        entry,
        actors: manifests,
    }
    .encode()?;
    fs::create_dir(directory).map_err(|error| format!("create new bundle directory: {error}"))?;
    let write_inner = (|| -> Result<(), String> {
        link_object_to_library(directory, bytes)?;
        fs::write(directory.join("bundle.json"), bundle_bytes)
            .map_err(|error| error.to_string())?;
        Ok(())
    })();
    if write_inner.is_err() {
        let _ = fs::remove_dir_all(directory);
    }
    write_inner
}

pub fn build_with_frame_limit(
    program: &Program,
    directory: &Path,
    max_frame_bytes: u32,
) -> Result<(), String> {
    if max_frame_bytes == 0 || max_frame_bytes > MAX_SCALAR_FRAME_BYTES {
        return Err("scalar frame limit must be within 1..=65536 bytes".into());
    }
    let (bytes, manifests) = compile_with_frame_feedback(|module, literal_pool| {
        Ok(vec![compile_actor_into_module(
            module,
            program,
            max_frame_bytes,
            ENTRY_STACK_MARGIN,
            None,
            literal_pool,
        )?])
    })?;
    let manifest = manifests
        .into_iter()
        .next()
        .ok_or_else(|| "scalar compilation produced no manifest".to_string())?;
    let manifest_bytes = manifest.encode()?;
    fs::create_dir(directory).map_err(|error| format!("create new artifact directory: {error}"))?;
    let write_inner = (|| -> Result<(), String> {
        link_object_to_library(directory, bytes)?;
        fs::write(directory.join("manifest.json"), manifest_bytes)
            .map_err(|error| error.to_string())?;
        Ok(())
    })();
    if write_inner.is_err() {
        let _ = fs::remove_dir_all(directory);
    }
    write_inner
}

type LiteralPool = std::collections::HashMap<Vec<u8>, DataId>;

/// LLVM cannot report the final frame until register allocation and prologue
/// insertion. Compile once to measure PEI-final frames, then rebuild with
/// those exact values in managed stack probes and direct-stack summaries.
/// Function sets can change when a measured inline leaf exceeds the 4 KiB
/// eligibility margin, so iterate until both the set and frames are stable.
fn compile_with_frame_feedback(
    mut compile: impl FnMut(&mut ObjectModule, &mut LiteralPool) -> Result<Vec<Manifest>, String>,
) -> Result<(Vec<u8>, Vec<Manifest>), String> {
    const MAX_FRAME_PASSES: usize = 12;

    let mut feedback = FrameFeedback::default();
    for pass in 0..MAX_FRAME_PASSES {
        let mut module = ObjectModule::new(feedback.clone())?;
        let mut literal_pool = LiteralPool::new();
        let manifests = compile(&mut module, &mut literal_pool)?;
        let emission = module.finish().emit()?;
        if !emission.needs_retry {
            return Ok((emission.bytes, manifests));
        }
        if pass + 1 == MAX_FRAME_PASSES {
            return Err("LLVM scalar stack frames did not stabilize".into());
        }
        feedback.hints = emission.frames;
        feedback.inline_rejections.extend(emission.rejected_inline);
    }
    unreachable!("frame feedback loop exits on the final pass")
}

fn link_object_to_library(directory: &Path, object_bytes: Vec<u8>) -> Result<(), String> {
    fs::write(directory.join(library_name()), object_bytes).map_err(|error| error.to_string())
}

fn compile_actor_into_module(
    module: &mut ObjectModule,
    program: &Program,
    max_frame_bytes: u32,
    inline_frame_bytes: u32,
    actor_index: Option<usize>,
    literal_pool: &mut std::collections::HashMap<Vec<u8>, DataId>,
) -> Result<Manifest, String> {
    program.validate()?;
    let manifest = Manifest {
        records: program.records.clone(),
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: host_target()?.into(),
        process: program.name.clone(),
        state: program.state,
        handlers: program
            .handlers
            .iter()
            .map(|handler| wings_artifact::Handler {
                name: handler.name.clone(),
                parameters: handler.parameters.clone(),
                source_parameters: handler.source_parameters.clone(),
                reply: handler.reply,
                completion: handler.completion,
            })
            .collect(),
    };
    manifest.encode()?;
    let proc_symbol = |idx: usize| match actor_index {
        Some(a) => format!("wings_actor_{a}_fn_{idx}"),
        None => format!("wings_managed_function_{idx}"),
    };
    let init_symbol = match actor_index {
        Some(a) => bundle_initializer_symbol(a),
        None => INITIALIZER_SYMBOL.to_string(),
    };
    let meta_symbol = match actor_index {
        Some(a) => bundle_direct_meta_symbol(a),
        None => DIRECT_META_SYMBOL.to_string(),
    };
    let mut procedures = Vec::with_capacity(program.functions.len());
    for (index, procedure) in program.functions.iter().enumerate() {
        let mut proc_sig = module.make_signature();
        proc_sig.call_conv = CallConv::Tail;
        proc_sig.managed_context = true;
        proc_sig.params = vec![AbiParam::new(types::I64); procedure.parameters.len()];
        proc_sig.returns = vec![AbiParam::new(types::I32), AbiParam::new(types::I64)];
        let func_id = module
            .declare_function(&proc_symbol(index), Linkage::Local, &proc_sig)
            .map_err(|error| error.to_string())?;
        procedures.push(func_id);
    }
    let optimized_procedures = inline::optimize_procedures(&program.functions);
    let mut procedure_frames = Vec::with_capacity(optimized_procedures.len());
    let mut procedure_analyses = Vec::with_capacity(optimized_procedures.len());
    for (index, procedure) in optimized_procedures.iter().enumerate() {
        let mut analysis = sra::RecordAnalysis::analyze(&procedure.function);
        let (_, entry_frame) = compile_procedure(
            module,
            &proc_symbol(index),
            &procedure.function,
            index,
            procedure.parameters.len(),
            max_frame_bytes,
            procedures[index],
            &procedures,
            literal_pool,
            &mut analysis,
        )?;
        procedure_frames.push(entry_frame);
        procedure_analyses.push(analysis);
    }
    let mut procedure_summaries = vec![DirectSummary::default(); optimized_procedures.len()];
    for _ in 0..optimized_procedures.len() {
        let mut next = Vec::with_capacity(optimized_procedures.len());
        let mut changed = false;
        for (index, procedure) in optimized_procedures.iter().enumerate() {
            let summary = summarize_direct_function(
                &procedure.function,
                procedure_frames[index],
                &procedure_summaries,
                &procedure_analyses[index],
            );
            if summary != procedure_summaries[index] {
                changed = true;
            }
            next.push(summary);
        }
        procedure_summaries = next;
        if !changed {
            break;
        }
    }
    let mut inlined_initializer =
        inline::inline_small_leaf_calls(&program.initializer, &optimized_procedures);
    constfold::optimize_function(&mut inlined_initializer);
    let mut init_analysis = sra::RecordAnalysis::analyze(&inlined_initializer);
    compile_function(
        module,
        &init_symbol,
        &inlined_initializer,
        max_frame_bytes,
        inline_frame_bytes,
        Linkage::Export,
        None,
        &procedures,
        literal_pool,
        &mut init_analysis,
    )?;
    let mut direct_meta_bytes = Vec::with_capacity(program.handlers.len() * 16);
    for (index, handler) in program.handlers.iter().enumerate() {
        let mut inlined_handler =
            inline::inline_small_leaf_calls(&handler.function, &optimized_procedures);
        constfold::optimize_function(&mut inlined_handler);
        let h_sym = match actor_index {
            Some(a) => bundle_handler_symbol(a, index),
            None => handler_symbol(index),
        };
        let mut handler_analysis = sra::RecordAnalysis::analyze(&inlined_handler);
        let (_, entry_frame) = compile_function(
            module,
            &h_sym,
            &inlined_handler,
            max_frame_bytes,
            inline_frame_bytes,
            Linkage::Export,
            None,
            &procedures,
            literal_pool,
            &mut handler_analysis,
        )?;
        let d_sym = match actor_index {
            Some(a) => bundle_direct_handler_symbol(a, index),
            None => direct_handler_symbol(index),
        };
        let preview = summarize_direct_function(
            &inlined_handler,
            entry_frame,
            &procedure_summaries,
            &handler_analysis,
        );
        // Stack metadata can disable the fast path, but must not remove the
        // symbol on the next pass: absent frame hints would otherwise make
        // emission alternate forever around the 32 KiB eligibility cutoff.
        let emit_direct = preview.eligible && !preview.uses_heap && !preview.uses_inline_effects;
        let direct_id = if emit_direct {
            direct::try_compile_direct_scalar(module, &d_sym, &inlined_handler, &handler_analysis)?
        } else {
            None
        };
        let summary_frame = direct_id
            .and_then(|identifier| identifier.frame_hint)
            .unwrap_or(entry_frame);
        let summary = summarize_direct_function(
            &inlined_handler,
            summary_frame,
            &procedure_summaries,
            &handler_analysis,
        );
        let (word0, word1) = summary.encode();
        direct_meta_bytes.extend_from_slice(&word0.to_ne_bytes());
        direct_meta_bytes.extend_from_slice(&word1.to_ne_bytes());
    }
    let meta_id = module
        .declare_data(&meta_symbol, Linkage::Export, false, false)
        .map_err(|error| error.to_string())?;
    let mut meta_data = DataDescription::new();
    meta_data.define(if direct_meta_bytes.is_empty() {
        vec![0u8; 16].into_boxed_slice()
    } else {
        direct_meta_bytes.into_boxed_slice()
    });
    meta_data.set_align(8);
    module
        .define_data(meta_id, &meta_data)
        .map_err(|error| error.to_string())?;
    Ok(manifest)
}

#[allow(clippy::too_many_arguments)]
fn compile_procedure(
    module: &mut ObjectModule,
    name: &str,
    function: &Function,
    proc_index: usize,
    arity: usize,
    max_frame_bytes: u32,
    declared_id: FuncId,
    procedures: &[FuncId],
    literal_pool: &mut std::collections::HashMap<Vec<u8>, DataId>,
    analysis: &mut sra::RecordAnalysis,
) -> Result<(FuncId, u32), String> {
    let (body, frame_bytes) = compile_body(
        module,
        name,
        function,
        BodyKind::Procedure {
            index: proc_index,
            arity,
        },
        max_frame_bytes,
        &mut body::BodyContext {
            procedures,
            literal_pool,
            analysis,
        },
    )?;
    let mut context = module.make_context();
    let pointer_type = module.target_config().pointer_type();
    context.func.signature.call_conv = CallConv::Tail;
    context.func.signature.managed_context = true;
    context.func.signature.params = vec![AbiParam::new(types::I64); arity];
    context.func.signature.returns = vec![AbiParam::new(types::I32), AbiParam::new(types::I64)];
    let body = module.declare_func_in_func(body, &mut context.func);
    let mut builder_context = FunctionBuilderContext::new();
    context.func.identifier = Some(declared_id);
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let mut parameters = builder.block_params(entry).to_vec();
    let context_ptr = builder.context_parameter(pointer_type);
    parameters.truncate(arity);
    let limit = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context_ptr,
        std::mem::offset_of!(ScalarContext, stack_limit) as i32,
    );
    let fail_stack = builder.create_block();
    builder.set_cold_block(fail_stack);
    let check_below = builder.create_block();
    let missing = builder.ins().icmp_imm(IntCC::Equal, limit, 0);
    builder
        .ins()
        .brif(missing, fail_stack, &[], check_below, &[]);

    builder.switch_to_block(check_below);
    let stack_pointer = builder.ins().get_stack_pointer(pointer_type);
    let below_limit = builder
        .ins()
        .icmp(IntCC::UnsignedLessThan, stack_pointer, limit);
    let check_margin = builder.create_block();
    builder
        .ins()
        .brif(below_limit, fail_stack, &[], check_margin, &[]);

    builder.switch_to_block(check_margin);
    let available = builder.ins().isub(stack_pointer, limit);
    let insufficient = builder.ins().icmp_imm(
        IntCC::UnsignedLessThan,
        available,
        i64::from(frame_bytes + ENTRY_STACK_MARGIN),
    );
    let run_body = builder.create_block();
    builder
        .ins()
        .brif(insufficient, fail_stack, &[], run_body, &[]);

    builder.switch_to_block(fail_stack);
    let exhausted = builder
        .ins()
        .iconst(types::I32, i64::from(STATUS_STACK_EXHAUSTED));
    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().return_(&[exhausted, zero]);

    builder.switch_to_block(run_body);
    builder.ins().return_call(body, &parameters);
    builder.seal_all_blocks();
    builder.finalize();
    module
        .define_function(declared_id, &mut context)
        .map_err(|error| error.to_string())?;
    module.require_frame(
        declared_id,
        &format!("{name} entry"),
        ENTRY_STACK_MARGIN,
        FramePolicy::Reject,
    );
    module.clear_context(&mut context);
    Ok((declared_id, frame_bytes + ENTRY_STACK_MARGIN))
}

#[allow(clippy::too_many_arguments)]
fn compile_function(
    module: &mut ObjectModule,
    name: &str,
    function: &Function,
    max_frame_bytes: u32,
    inline_frame_bytes: u32,
    linkage: Linkage,
    declared_id: Option<FuncId>,
    procedures: &[FuncId],
    literal_pool: &mut std::collections::HashMap<Vec<u8>, DataId>,
    analysis: &mut sra::RecordAnalysis,
) -> Result<(FuncId, u32), String> {
    let is_leaf_handler = !function
        .instructions
        .iter()
        .any(|inst| matches!(inst.operation, Operation::Call { .. }));
    let mut body_ctx = body::BodyContext {
        procedures,
        literal_pool,
        analysis,
    };
    if is_leaf_handler
        && max_frame_bytes >= inline_frame_bytes
        && function.instructions.len() <= 256
    {
        if let Some((identifier, frame_bytes)) = body::try_compile_inline_body(
            module,
            name,
            function,
            BodyKind::InlineLeafHandler {
                linkage,
                declared_id,
            },
            inline_frame_bytes,
            &mut body_ctx,
        )? {
            return Ok((identifier, frame_bytes + ENTRY_STACK_MARGIN));
        }
    }
    let (body, frame_bytes) = compile_body(
        module,
        name,
        function,
        if is_leaf_handler {
            BodyKind::LeafHandler
        } else {
            BodyKind::Handler
        },
        max_frame_bytes,
        &mut body_ctx,
    )?;
    let mut context = module.make_context();
    let pointer_type = module.target_config().pointer_type();
    context.func.signature.params = vec![
        AbiParam::new(types::I64),
        AbiParam::new(types::I64),
        AbiParam::new(types::I64),
        AbiParam::new(types::I64),
        AbiParam::new(pointer_type),
        AbiParam::new(pointer_type),
    ];
    context.func.signature.returns = vec![AbiParam::new(types::I32)];
    let identifier = match declared_id {
        Some(id) => id,
        None => module
            .declare_function(name, linkage, &context.func.signature)
            .map_err(|error| error.to_string())?,
    };
    let body = module.declare_func_in_func(body, &mut context.func);
    let mut builder_context = FunctionBuilderContext::new();
    context.func.identifier = Some(identifier);
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let parameters = builder.block_params(entry).to_vec();
    let limit = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        parameters[5],
        std::mem::offset_of!(ScalarContext, stack_limit) as i32,
    );
    let missing = builder.ins().icmp_imm(IntCC::Equal, limit, 0);
    fail_if(&mut builder, missing, STATUS_STACK_EXHAUSTED);
    let stack_pointer = builder.ins().get_stack_pointer(pointer_type);
    let below_limit = builder
        .ins()
        .icmp(IntCC::UnsignedLessThan, stack_pointer, limit);
    fail_if(&mut builder, below_limit, STATUS_STACK_EXHAUSTED);
    let available = builder.ins().isub(stack_pointer, limit);
    let insufficient = builder.ins().icmp_imm(
        IntCC::UnsignedLessThan,
        available,
        i64::from(frame_bytes + ENTRY_STACK_MARGIN),
    );
    fail_if(&mut builder, insufficient, STATUS_STACK_EXHAUSTED);
    let call = builder.ins().call(
        body,
        &[
            parameters[0],
            parameters[1],
            parameters[2],
            parameters[3],
            parameters[4],
        ],
    );
    let status = builder.inst_results(call)[0];
    builder.ins().return_(&[status]);
    builder.seal_all_blocks();
    builder.finalize();
    module
        .define_function(identifier, &mut context)
        .map_err(|error| error.to_string())?;
    module.require_frame(
        identifier,
        &format!("{name} entry"),
        ENTRY_STACK_MARGIN,
        FramePolicy::Reject,
    );
    module.clear_context(&mut context);
    Ok((identifier, frame_bytes + ENTRY_STACK_MARGIN))
}

#[cfg(test)]
mod frame_feedback_tests {
    use super::*;
    use wings_abi::ValueType;
    use wings_ir::{Handler, Instruction, Operation};

    fn instruction(ty: ValueType, operation: Operation) -> Instruction {
        Instruction { ty, operation }
    }

    #[test]
    fn rejected_inline_leaf_stays_on_wrapper_and_body_path() {
        let mut instructions = vec![
            instruction(ValueType::Int, Operation::State),
            instruction(ValueType::Int, Operation::Argument(0)),
        ];
        let mut live = Vec::new();
        for value in 0..80 {
            let constant = instructions.len();
            instructions.push(instruction(ValueType::Int, Operation::Constant(value)));
            live.push(instructions.len());
            instructions.push(instruction(
                ValueType::Int,
                Operation::Binary(Operator::Add, 1, constant),
            ));
        }
        let mut total = live[0];
        for register in live.into_iter().skip(1) {
            let next = instructions.len();
            instructions.push(instruction(
                ValueType::Int,
                Operation::Binary(Operator::Add, total, register),
            ));
            total = next;
        }

        let program = Program {
            records: Vec::new(),
            external_actors: Vec::new(),
            name: "FrameFeedback".into(),
            state: ValueType::Int,
            functions: Vec::new(),
            initializer: Function {
                instructions: vec![
                    instruction(ValueType::Int, Operation::Constant(0)),
                    instruction(ValueType::Unit, Operation::Constant(0)),
                ],
                state: 0,
                reply: 1,
            },
            handlers: vec![Handler {
                name: "Add".into(),
                parameters: vec![("delta".into(), ValueType::Int)],
                reply: Some(ValueType::Int),
                source_parameters: None,
                completion: None,
                function: Function {
                    instructions,
                    state: 0,
                    reply: total,
                },
            }],
        };

        let (object, _) = compile_with_frame_feedback(|module, literal_pool| {
            compile_actor_into_module(
                module,
                &program,
                MAX_SCALAR_FRAME_BYTES,
                128,
                None,
                literal_pool,
            )
            .map(|manifest| vec![manifest])
        })
        .expect("inline rejection should converge to a wrapper");
        let body_symbol = b"wings_scalar_handler_0_body";
        assert!(
            object
                .windows(body_symbol.len())
                .any(|window| window == body_symbol)
        );
    }
}
