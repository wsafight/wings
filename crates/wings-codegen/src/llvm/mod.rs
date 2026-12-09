use llvm_sys::prelude::*;

pub mod builder;
pub mod module;

pub use builder::{FunctionBuilder, FunctionBuilderContext, Variable};
pub use module::{
    Context, DataDescription, DataId, FrameFeedback, FramePolicy, FuncId, FuncRef, GlobalValue,
    Linkage, Module, ObjectModule, Signature,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Type {
    I1,
    I8,
    I16,
    I32,
    I64,
}

pub mod types {
    pub use super::Type;

    pub const I1: Type = Type::I1;
    pub const I8: Type = Type::I8;
    pub const I16: Type = Type::I16;
    pub const I32: Type = Type::I32;
    pub const I64: Type = Type::I64;
}

impl Type {
    pub(crate) fn llvm(self, context: LLVMContextRef) -> LLVMTypeRef {
        let bits = self.bits();
        unsafe { llvm_sys::core::LLVMIntTypeInContext(context, bits) }
    }

    pub(crate) fn bits(self) -> u32 {
        match self {
            Self::I1 => 1,
            Self::I8 => 8,
            Self::I16 => 16,
            Self::I32 => 32,
            Self::I64 => 64,
        }
    }

    pub(crate) fn byte_width(self) -> u32 {
        self.bits().div_ceil(8)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct AbiParam {
    pub ty: Type,
}

impl AbiParam {
    pub fn new(ty: Type) -> Self {
        Self { ty }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallConv {
    SystemV,
    Tail,
}

#[derive(Clone, Copy, Debug)]
pub struct MemFlags {
    invariant: bool,
}

impl MemFlags {
    pub fn new() -> Self {
        Self { invariant: false }
    }

    /// Marks a field that is never mutated for the entire lifetime of its
    /// allocation. Do not use this for reused `ScalarContext` fields that the
    /// host rewrites between invocations.
    pub fn with_invariant(self) -> Self {
        Self { invariant: true }
    }

    pub(crate) fn is_invariant(self) -> bool {
        self.invariant
    }
}

impl Default for MemFlags {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntCC {
    Equal,
    NotEqual,
    SignedLessThan,
    SignedLessThanOrEqual,
    SignedGreaterThan,
    SignedGreaterThanOrEqual,
    UnsignedLessThan,
    UnsignedLessThanOrEqual,
    UnsignedGreaterThanOrEqual,
}

#[derive(Clone, Copy, Debug)]
pub struct Value {
    pub(crate) value: LLVMValueRef,
    pub(crate) ty: Type,
}

impl Value {
    pub(crate) fn new(value: LLVMValueRef, ty: Type) -> Self {
        Self { value, ty }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Block(pub(crate) LLVMBasicBlockRef);

#[derive(Clone, Copy, Debug)]
pub struct SigRef {
    pub(crate) function_type: LLVMTypeRef,
    pub(crate) parameter_count: usize,
    pub(crate) return_count: usize,
    pub(crate) params: [Option<Type>; 80],
    pub(crate) returns: [Option<Type>; 2],
    pub(crate) managed_context: bool,
}

impl SigRef {
    pub(crate) fn parameter_type(self, index: usize) -> Option<Type> {
        self.params.get(index).and_then(|ty| *ty)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StackSlot {
    pub(crate) index: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct StackSlotData {
    pub(crate) size: u32,
    pub(crate) align: u32,
}

impl StackSlotData {
    pub fn new(size: u32, align_log2: u8) -> Self {
        Self {
            size,
            align: 1u32 << align_log2,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TrapCode;

impl TrapCode {
    pub fn unwrap_user(_code: u32) -> Self {
        Self
    }
}
