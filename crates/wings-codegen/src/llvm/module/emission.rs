use std::collections::HashSet;
use std::ffi::CStr;

use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyModule};
use llvm_sys::error::{LLVMDisposeErrorMessage, LLVMGetErrorMessage};
use llvm_sys::prelude::*;
use llvm_sys::target_machine::LLVMTargetMachineRef;
use llvm_sys::transforms::pass_builder::*;

use super::{
    FrameHints, FramePolicy, FrameRequirement, FunctionRecord, InlineRejections, take_message,
};

pub struct ObjectEmission {
    pub bytes: Vec<u8>,
    pub frames: FrameHints,
    pub rejected_inline: InlineRejections,
    pub needs_retry: bool,
}

pub struct ObjectProduct {
    result: Result<ObjectEmission, String>,
}

impl ObjectProduct {
    pub fn emit(self) -> Result<ObjectEmission, String> {
        self.result
    }
}

impl From<Result<ObjectEmission, String>> for ObjectProduct {
    fn from(result: Result<ObjectEmission, String>) -> Self {
        Self { result }
    }
}

unsafe extern "C" {
    fn wings_llvm_emit_object(
        target_machine: LLVMTargetMachineRef,
        module: LLVMModuleRef,
        names: *const *const std::ffi::c_char,
        function_count: usize,
        frame_sizes: *mut u64,
        object_data: *mut *mut u8,
        object_size: *mut usize,
        error: *mut *const std::ffi::c_char,
    ) -> std::ffi::c_int;
    fn wings_llvm_free_object(data: *mut u8);
}

pub(super) fn emit_object(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    functions: &[FunctionRecord],
    frame_requirements: &[FrameRequirement],
    frame_hints: &FrameHints,
) -> ObjectProduct {
    // Verify before optimizing: the custom IR builder performs no structural
    // validation of its own, so invalid IR must be rejected here with a
    // readable diagnostic instead of reaching the pass pipeline, where it can
    // crash LLVM or miscompile silently.
    let mut error = std::ptr::null_mut();
    let verified = unsafe {
        LLVMVerifyModule(
            module,
            LLVMVerifierFailureAction::LLVMReturnStatusAction,
            &mut error,
        )
    };
    if verified != 0 {
        let message = take_message(error);
        return Err(format!("LLVM module verification failed: {message}")).into();
    }
    let options = unsafe { LLVMCreatePassBuilderOptions() };
    let passes = c"default<O3>";
    let pass_error = unsafe { LLVMRunPasses(module, passes.as_ptr(), target_machine, options) };
    unsafe { LLVMDisposePassBuilderOptions(options) };
    if !pass_error.is_null() {
        let error_message = unsafe { LLVMGetErrorMessage(pass_error) };
        let message = unsafe { CStr::from_ptr(error_message) }
            .to_string_lossy()
            .into_owned();
        unsafe { LLVMDisposeErrorMessage(error_message) };
        return Err(format!("LLVM optimization failed: {message}")).into();
    }
    let name_ptrs: Vec<*const std::ffi::c_char> = functions
        .iter()
        .map(|function| function.name.as_ptr())
        .collect();
    let mut frame_sizes = vec![u64::MAX; functions.len()];
    let mut object_data = std::ptr::null_mut();
    let mut object_size = 0usize;
    let mut error = std::ptr::null();
    let failed = unsafe {
        wings_llvm_emit_object(
            target_machine,
            module,
            name_ptrs.as_ptr(),
            name_ptrs.len(),
            frame_sizes.as_mut_ptr(),
            &mut object_data,
            &mut object_size,
            &mut error,
        )
    };
    if failed != 0 {
        let message = if error.is_null() {
            "LLVM object emission failed".to_string()
        } else {
            unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned()
        };
        return Err(message).into();
    }
    if object_data.is_null() {
        return Err("LLVM returned an empty object buffer".into()).into();
    }
    let bytes = unsafe {
        let bytes = std::slice::from_raw_parts(object_data, object_size).to_vec();
        wings_llvm_free_object(object_data);
        bytes
    };

    let mut needs_retry = false;
    let declared_names: HashSet<String> = functions
        .iter()
        .map(|function| function.name.to_string_lossy().into_owned())
        .collect();
    for previous_name in frame_hints.keys() {
        if !declared_names.contains(previous_name) {
            needs_retry = true;
        }
    }

    let mut frames = FrameHints::new();
    let mut rejected_inline = InlineRejections::new();
    for (index, function) in functions.iter().enumerate() {
        if frame_sizes[index] == u64::MAX {
            if function.hint.is_some() {
                needs_retry = true;
            }
            continue;
        }
        let size = u32::try_from(frame_sizes[index]).unwrap_or(u32::MAX);
        frames.insert(function.name.to_string_lossy().into_owned(), size);
        if function.hint != Some(size) {
            needs_retry = true;
        }
    }
    for requirement in frame_requirements {
        let Some(&size) = frame_sizes.get(requirement.function) else {
            continue;
        };
        if size == u64::MAX {
            continue;
        }
        let size = u32::try_from(size).unwrap_or(u32::MAX);
        match requirement.policy {
            FramePolicy::Reject if size > requirement.max_bytes => {
                return Err(format!(
                    "scalar stack frame for {} requires {size} bytes, limit is {}",
                    requirement.logical_name, requirement.max_bytes
                ))
                .into();
            }
            FramePolicy::InlineCandidate if size > requirement.max_bytes => {
                needs_retry = true;
                if let Some(function) = functions.get(requirement.function) {
                    rejected_inline.insert(function.name.to_string_lossy().into_owned());
                }
            }
            _ => {}
        }
    }
    Ok(ObjectEmission {
        bytes,
        frames,
        rejected_inline,
        needs_retry,
    })
    .into()
}
