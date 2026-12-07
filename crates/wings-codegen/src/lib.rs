use std::fs;
use std::path::Path;
use std::process::Command;

use cranelift_codegen::ir::{
    AbiParam, Block, InstBuilder, MemFlags, SigRef, StackSlotData, StackSlotKind, Value,
    condcodes::IntCC, types,
};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, FuncId, Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};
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
    let mut manifests = Vec::with_capacity(programs.len());
    let mut module = new_object_module()?;
    let mut literal_pool = std::collections::HashMap::new();
    for (actor_index, program) in programs.iter().enumerate() {
        let manifest = compile_actor_into_module(
            &mut module,
            program,
            MAX_SCALAR_FRAME_BYTES,
            Some(actor_index),
            &mut literal_pool,
        )?;
        manifests.push(manifest);
    }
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
    let bytes = module.finish().emit().map_err(|error| error.to_string())?;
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
    let mut module = new_object_module()?;
    let mut literal_pool = std::collections::HashMap::new();
    let manifest = compile_actor_into_module(
        &mut module,
        program,
        max_frame_bytes,
        None,
        &mut literal_pool,
    )?;
    let manifest_bytes = manifest.encode()?;
    let bytes = module.finish().emit().map_err(|error| error.to_string())?;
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

fn new_object_module() -> Result<ObjectModule, String> {
    let mut flags = settings::builder();
    flags
        .set("is_pic", "true")
        .map_err(|error| error.to_string())?;
    flags
        .set("opt_level", "speed")
        .map_err(|error| error.to_string())?;
    flags
        .set("enable_pinned_reg", "true")
        .map_err(|error| error.to_string())?;
    flags
        .set("preserve_frame_pointers", "true")
        .map_err(|error| error.to_string())?;
    let isa = cranelift_native::builder_with_options(false)
        .map_err(|error| error.to_string())?
        .finish(settings::Flags::new(flags))
        .map_err(|error| error.to_string())?;
    let object = ObjectBuilder::new(isa, "wings_scalar", default_libcall_names())
        .map_err(|error| error.to_string())?;
    Ok(ObjectModule::new(object))
}

fn link_object_to_library(directory: &Path, object_bytes: Vec<u8>) -> Result<(), String> {
    let directory = directory
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let object_path = directory.join("program.o");
    fs::write(&object_path, object_bytes).map_err(|error| error.to_string())?;
    let mut command = match std::env::var("CC") {
        Ok(cc) => {
            let mut parts = cc.split_whitespace();
            let program = parts.next().unwrap_or("cc");
            let mut cmd = Command::new(program);
            cmd.args(parts);
            cmd
        }
        Err(_) => Command::new("cc"),
    };
    if cfg!(target_os = "macos") {
        command.arg("-dynamiclib");
    } else {
        command.args(["-shared", "-Wl,-z,defs", "-Wl,-z,noexecstack"]);
    }
    let output = command
        .arg(&object_path)
        .arg("-o")
        .arg(directory.join(library_name()))
        .output()
        .map_err(|error| format!("start system linker (cc or CC): {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "system linker failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    fs::remove_file(&object_path).map_err(|error| error.to_string())?;
    Ok(())
}

fn compile_actor_into_module(
    module: &mut ObjectModule,
    program: &Program,
    max_frame_bytes: u32,
    actor_index: Option<usize>,
    literal_pool: &mut std::collections::HashMap<Vec<u8>, cranelift_module::DataId>,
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
        proc_sig.call_conv = cranelift_codegen::isa::CallConv::Tail;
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
            Linkage::Export,
            None,
            &procedures,
            literal_pool,
            &mut handler_analysis,
        )?;
        let summary = summarize_direct_function(
            &inlined_handler,
            entry_frame,
            &procedure_summaries,
            &handler_analysis,
        );
        if summary.eligible && !summary.uses_heap && !summary.uses_inline_effects {
            let d_sym = match actor_index {
                Some(a) => bundle_direct_handler_symbol(a, index),
                None => direct_handler_symbol(index),
            };
            direct::try_compile_direct_scalar(module, &d_sym, &inlined_handler, &handler_analysis)?;
        }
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
    literal_pool: &mut std::collections::HashMap<Vec<u8>, cranelift_module::DataId>,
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
    context.func.signature.call_conv = cranelift_codegen::isa::CallConv::Tail;
    context.func.signature.params = vec![AbiParam::new(types::I64); arity];
    context.func.signature.returns = vec![AbiParam::new(types::I32), AbiParam::new(types::I64)];
    let body = module.declare_func_in_func(body, &mut context.func);
    let mut builder_context = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let parameters = builder.block_params(entry).to_vec();
    let context_ptr = builder.ins().get_pinned_reg(pointer_type);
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
    let entry_bytes = context
        .compiled_code()
        .ok_or("backend did not produce scalar procedure entry machine code")?
        .frame_size;
    if entry_bytes > ENTRY_STACK_MARGIN {
        return Err(format!(
            "scalar entry frame for {name} requires {entry_bytes} bytes, limit is {ENTRY_STACK_MARGIN}"
        ));
    }
    module.clear_context(&mut context);
    Ok((declared_id, frame_bytes + ENTRY_STACK_MARGIN))
}

#[allow(clippy::too_many_arguments)]
fn compile_function(
    module: &mut ObjectModule,
    name: &str,
    function: &Function,
    max_frame_bytes: u32,
    linkage: Linkage,
    declared_id: Option<FuncId>,
    procedures: &[FuncId],
    literal_pool: &mut std::collections::HashMap<Vec<u8>, cranelift_module::DataId>,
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
        && max_frame_bytes >= ENTRY_STACK_MARGIN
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
            ENTRY_STACK_MARGIN,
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
    let status = if is_leaf_handler {
        let call = builder.ins().call(
            body,
            &[
                parameters[0],
                parameters[1],
                parameters[2],
                parameters[3],
                parameters[4],
                parameters[5],
            ],
        );
        builder.inst_results(call)[0]
    } else {
        // Pin `ScalarContext*` in Cranelift's dedicated callee-saved pinned
        // register (`r15` on x86-64 / `x21` on AArch64) across the entire
        // managed call tree and restore the caller's value before returning.
        let saved_pinned = builder.ins().get_pinned_reg(pointer_type);
        builder.ins().set_pinned_reg(parameters[5]);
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
        builder.ins().set_pinned_reg(saved_pinned);
        status
    };
    builder.ins().return_(&[status]);
    builder.seal_all_blocks();
    builder.finalize();
    module
        .define_function(identifier, &mut context)
        .map_err(|error| error.to_string())?;
    let entry_bytes = context
        .compiled_code()
        .ok_or("backend did not produce scalar entry machine code")?
        .frame_size;
    if entry_bytes > ENTRY_STACK_MARGIN {
        return Err(format!(
            "scalar entry frame for {name} requires {entry_bytes} bytes, limit is {ENTRY_STACK_MARGIN}"
        ));
    }
    module.clear_context(&mut context);
    Ok((identifier, frame_bytes + ENTRY_STACK_MARGIN))
}
