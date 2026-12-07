use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::sync::OnceLock;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target::*;
use llvm_sys::target_machine::*;
use llvm_sys::{LLVMAttributeFunctionIndex, LLVMLinkage};

use super::{AbiParam, CallConv, Type};

mod data;
mod emission;
pub use data::DataDescription;
pub use emission::ObjectProduct;

static LLVM_NATIVE_INITIALIZED: OnceLock<bool> = OnceLock::new();
const MAX_PARAMETERS: usize = 80;

#[derive(Clone, Debug)]
pub struct Signature {
    pub params: Vec<AbiParam>,
    pub returns: Vec<AbiParam>,
    pub call_conv: CallConv,
    pub managed_context: bool,
}

impl Signature {
    pub fn new() -> Self {
        Self {
            params: Vec::new(),
            returns: Vec::new(),
            call_conv: CallConv::SystemV,
            managed_context: false,
        }
    }

    pub(crate) fn lower(&self, context: LLVMContextRef) -> super::SigRef {
        let context_parameters = usize::from(self.managed_context);
        let parameter_count = self.params.len() + context_parameters;
        assert!(
            parameter_count <= MAX_PARAMETERS,
            "too many function parameters"
        );
        let mut parameter_types: Vec<LLVMTypeRef> = self
            .params
            .iter()
            .map(|parameter| parameter.ty.llvm(context))
            .collect();
        if self.managed_context {
            parameter_types.push(Type::I64.llvm(context));
        }
        let return_type = match self.returns.len() {
            0 => unsafe { LLVMVoidTypeInContext(context) },
            1 => self.returns[0].ty.llvm(context),
            2 => {
                let mut fields = [
                    self.returns[0].ty.llvm(context),
                    self.returns[1].ty.llvm(context),
                ];
                unsafe { LLVMStructTypeInContext(context, fields.as_mut_ptr(), 2, 0) }
            }
            _ => unreachable!("managed functions have at most two results"),
        };
        let function_type = unsafe {
            LLVMFunctionType(
                return_type,
                parameter_types.as_mut_ptr(),
                parameter_types.len() as u32,
                0,
            )
        };
        let mut params = [None; MAX_PARAMETERS];
        for (index, parameter) in self.params.iter().enumerate() {
            params[index] = Some(parameter.ty);
        }
        if self.managed_context {
            params[self.params.len()] = Some(Type::I64);
        }
        let mut returns = [None; 2];
        for (index, parameter) in self.returns.iter().enumerate().take(2) {
            returns[index] = Some(parameter.ty);
        }
        super::SigRef {
            function_type,
            parameter_count,
            return_count: self.returns.len(),
            params,
            returns,
            managed_context: self.managed_context,
        }
    }
}

impl Default for Signature {
    fn default() -> Self {
        Self::new()
    }
}

/// PEI-final stack frames and stable compilation decisions from previous passes.
pub type FrameHints = HashMap<String, u32>;
pub type InlineRejections = HashSet<String>;

#[derive(Clone, Default)]
pub struct FrameFeedback {
    pub hints: FrameHints,
    pub inline_rejections: InlineRejections,
}

#[derive(Clone, Copy, Debug)]
pub struct FuncId {
    pub(crate) function: LLVMValueRef,
    pub(crate) signature: super::SigRef,
    pub(crate) index: usize,
    pub(crate) frame_hint: Option<u32>,
}

pub type FuncRef = FuncId;

#[derive(Clone, Copy, Debug)]
pub enum FramePolicy {
    Reject,
    InlineCandidate,
}

struct FrameRequirement {
    function: usize,
    logical_name: String,
    max_bytes: u32,
    policy: FramePolicy,
}

struct FunctionRecord {
    name: CString,
    hint: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlobalValue(pub(crate) LLVMValueRef);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DataId(pub(crate) usize);

struct DataEntry {
    name: String,
    linkage: Linkage,
    writable: bool,
    global: Option<LLVMValueRef>,
}

pub struct FunctionDecl {
    pub signature: Signature,
    pub(crate) identifier: Option<FuncId>,
}

impl FunctionDecl {
    fn new() -> Self {
        Self {
            signature: Signature::new(),
            identifier: None,
        }
    }
}

pub struct Context {
    pub func: FunctionDecl,
}

#[derive(Clone, Copy)]
pub struct TargetConfig;

impl TargetConfig {
    pub fn pointer_type(self) -> Type {
        Type::I64
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Linkage {
    Local,
    Export,
}

pub struct ObjectModule {
    context: LLVMContextRef,
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    data: Vec<DataEntry>,
    functions: Vec<FunctionRecord>,
    frame_requirements: Vec<FrameRequirement>,
    frame_hints: FrameHints,
    inline_rejections: InlineRejections,
    anonymous_data: usize,
}

pub trait Module {
    fn declare_function(
        &mut self,
        name: &str,
        linkage: Linkage,
        signature: &Signature,
    ) -> Result<FuncId, String>;
    fn declare_data(
        &mut self,
        name: &str,
        linkage: Linkage,
        writable: bool,
        thread_local: bool,
    ) -> Result<DataId, String>;
    fn define_data(&mut self, id: DataId, data: &DataDescription) -> Result<(), String>;
    fn declare_data_in_func(&self, id: DataId, function: &mut FunctionDecl) -> GlobalValue;
    fn declare_func_in_func(&self, id: FuncId, function: &mut FunctionDecl) -> FuncRef;
}

impl ObjectModule {
    pub fn new(feedback: FrameFeedback) -> Result<Self, String> {
        let initialized = *LLVM_NATIVE_INITIALIZED.get_or_init(|| unsafe {
            LLVM_InitializeNativeTarget() == 0 && LLVM_InitializeNativeAsmPrinter() == 0
        });
        if !initialized {
            return Err("LLVM native target initialization failed".into());
        }
        let triple = unsafe {
            let pointer = LLVMGetDefaultTargetTriple();
            let value = CStr::from_ptr(pointer).to_string_lossy().into_owned();
            LLVMDisposeMessage(pointer);
            value
        };
        let triple_c = CString::new(triple).map_err(|error| error.to_string())?;
        let mut target = std::ptr::null_mut();
        let mut error = std::ptr::null_mut();
        if unsafe { LLVMGetTargetFromTriple(triple_c.as_ptr(), &mut target, &mut error) } != 0 {
            return Err(take_message(error));
        }
        let (cpu, features) = unsafe {
            let cpu_ptr = LLVMGetHostCPUName();
            let cpu = CStr::from_ptr(cpu_ptr).to_bytes().to_vec();
            LLVMDisposeMessage(cpu_ptr);
            let features_ptr = LLVMGetHostCPUFeatures();
            let features = CStr::from_ptr(features_ptr).to_bytes().to_vec();
            LLVMDisposeMessage(features_ptr);
            (cpu, features)
        };
        let cpu = CString::new(cpu).map_err(|error| error.to_string())?;
        let features = CString::new(features).map_err(|error| error.to_string())?;
        let target_machine = unsafe {
            LLVMCreateTargetMachine(
                target,
                triple_c.as_ptr(),
                cpu.as_ptr(),
                features.as_ptr(),
                LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive,
                LLVMRelocMode::LLVMRelocPIC,
                LLVMCodeModel::LLVMCodeModelDefault,
            )
        };
        if target_machine.is_null() {
            return Err("LLVM could not create the native target machine".into());
        }
        let module_name = c"wings_scalar";
        let context = unsafe { LLVMContextCreate() };
        let module = unsafe { LLVMModuleCreateWithNameInContext(module_name.as_ptr(), context) };
        unsafe { LLVMSetTarget(module, triple_c.as_ptr()) };
        let data_layout = unsafe { LLVMCreateTargetDataLayout(target_machine) };
        let layout_string = unsafe { LLVMCopyStringRepOfTargetData(data_layout) };
        unsafe { LLVMSetDataLayout(module, layout_string) };
        unsafe { LLVMDisposeMessage(layout_string) };
        unsafe { LLVMDisposeTargetData(data_layout) };
        Ok(Self {
            context,
            module,
            target_machine,
            data: Vec::new(),
            functions: Vec::new(),
            frame_requirements: Vec::new(),
            frame_hints: feedback.hints,
            inline_rejections: feedback.inline_rejections,
            anonymous_data: 0,
        })
    }

    pub fn target_config(&self) -> TargetConfig {
        TargetConfig
    }

    pub fn make_signature(&self) -> Signature {
        Signature::new()
    }

    pub fn make_context(&self) -> Context {
        Context {
            func: FunctionDecl::new(),
        }
    }

    pub fn declare_anonymous_data(
        &mut self,
        writable: bool,
        thread_local: bool,
    ) -> Result<DataId, String> {
        let name = format!(".Lwings_literal_{}", self.anonymous_data);
        self.anonymous_data += 1;
        self.declare_data(&name, Linkage::Local, writable, thread_local)
    }

    pub fn define_function(&mut self, id: FuncId, context: &mut Context) -> Result<(), String> {
        context.func.identifier = Some(id);
        let frame_pointer = c"frame-pointer";
        let all = c"all";
        let attribute = unsafe {
            LLVMCreateStringAttribute(
                self.context,
                frame_pointer.as_ptr(),
                frame_pointer.count_bytes() as u32,
                all.as_ptr(),
                all.count_bytes() as u32,
            )
        };
        unsafe { LLVMAddAttributeAtIndex(id.function, LLVMAttributeFunctionIndex, attribute) };
        Ok(())
    }

    pub fn clear_context(&mut self, _context: &mut Context) {}

    pub fn inline_rejected(&self, name: &str) -> bool {
        self.inline_rejections.contains(name)
    }

    pub fn require_frame(
        &mut self,
        function: FuncId,
        logical_name: &str,
        max_bytes: u32,
        policy: FramePolicy,
    ) {
        self.frame_requirements.push(FrameRequirement {
            function: function.index,
            logical_name: logical_name.to_string(),
            max_bytes,
            policy,
        });
    }

    pub fn finish(self) -> ObjectProduct {
        emission::emit_object(
            self.module,
            self.target_machine,
            &self.functions,
            &self.frame_requirements,
            &self.frame_hints,
        )
    }
}

impl Drop for ObjectModule {
    fn drop(&mut self) {
        unsafe {
            LLVMDisposeTargetMachine(self.target_machine);
            LLVMDisposeModule(self.module);
            LLVMContextDispose(self.context);
        }
    }
}

impl Module for ObjectModule {
    fn declare_function(
        &mut self,
        name: &str,
        linkage: Linkage,
        signature: &Signature,
    ) -> Result<FuncId, String> {
        let frame_hint = self.frame_hints.get(name).copied();
        let name = CString::new(name).map_err(|error| error.to_string())?;
        let signature = signature.lower(self.context);
        let function =
            unsafe { LLVMAddFunction(self.module, name.as_ptr(), signature.function_type) };
        let linkage = match linkage {
            Linkage::Local => LLVMLinkage::LLVMInternalLinkage,
            Linkage::Export => LLVMLinkage::LLVMExternalLinkage,
        };
        unsafe {
            LLVMSetLinkage(function, linkage);
            let kind = LLVMGetEnumAttributeKindForName(c"noinline".as_ptr(), 8);
            let noinline = LLVMCreateEnumAttribute(self.context, kind, 0);
            LLVMAddAttributeAtIndex(function, LLVMAttributeFunctionIndex, noinline);
        }
        let index = self.functions.len();
        self.functions.push(FunctionRecord {
            name,
            hint: frame_hint,
        });
        Ok(FuncId {
            function,
            signature,
            index,
            frame_hint,
        })
    }

    fn declare_data(
        &mut self,
        name: &str,
        linkage: Linkage,
        writable: bool,
        _thread_local: bool,
    ) -> Result<DataId, String> {
        let name = CString::new(name).map_err(|error| error.to_string())?;
        self.data.push(DataEntry {
            name: name.to_string_lossy().into_owned(),
            linkage,
            writable,
            global: None,
        });
        Ok(DataId(self.data.len() - 1))
    }

    fn define_data(&mut self, id: DataId, data: &DataDescription) -> Result<(), String> {
        let entry = self
            .data
            .get_mut(id.0)
            .ok_or_else(|| "unknown LLVM data declaration".to_string())?;
        if entry.global.is_some() {
            return Err("LLVM data was defined more than once".into());
        }
        let name = CString::new(entry.name.as_str()).map_err(|error| error.to_string())?;
        let bytes = data.bytes();
        let initializer = unsafe {
            LLVMConstStringInContext2(
                self.context,
                bytes.as_ptr().cast::<std::ffi::c_char>(),
                bytes.len(),
                1,
            )
        };
        let global = unsafe { LLVMAddGlobal(self.module, LLVMTypeOf(initializer), name.as_ptr()) };
        let linkage = match entry.linkage {
            Linkage::Local => LLVMLinkage::LLVMPrivateLinkage,
            Linkage::Export => LLVMLinkage::LLVMExternalLinkage,
        };
        unsafe {
            LLVMSetLinkage(global, linkage);
            LLVMSetInitializer(global, initializer);
            LLVMSetAlignment(global, data.align());
            LLVMSetGlobalConstant(global, LLVMBool::from(!entry.writable));
        }
        entry.global = Some(global);
        Ok(())
    }

    fn declare_data_in_func(&self, id: DataId, _function: &mut FunctionDecl) -> GlobalValue {
        GlobalValue(
            self.data[id.0]
                .global
                .expect("literal data must be defined before use"),
        )
    }

    fn declare_func_in_func(&self, id: FuncId, _function: &mut FunctionDecl) -> FuncRef {
        id
    }
}

fn take_message(message: *mut std::ffi::c_char) -> String {
    if message.is_null() {
        return "LLVM operation failed".into();
    }
    let text = unsafe { CStr::from_ptr(message) }
        .to_string_lossy()
        .into_owned();
    unsafe { LLVMDisposeMessage(message) };
    text
}
