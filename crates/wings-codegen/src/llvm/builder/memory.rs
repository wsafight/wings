use llvm_sys::LLVMAtomicOrdering;
use llvm_sys::core::*;
use llvm_sys::prelude::*;

use super::{FunctionBuilder, Value};
use crate::llvm::{GlobalValue, MemFlags, StackSlot, Type};

impl FunctionBuilder<'_> {
    pub fn load(&mut self, ty: Type, flags: MemFlags, address: Value, offset: i32) -> Value {
        let pointer = self.address_pointer(address, offset);
        let load =
            unsafe { LLVMBuildLoad2(self.builder, ty.llvm(self.context), pointer, c"".as_ptr()) };
        unsafe { LLVMSetAlignment(load, ty.byte_width().min(8)) };
        if flags.is_invariant() {
            // LLVM's invariant contract applies for the whole allocation
            // lifetime, not just until the current call returns.
            let kind = unsafe {
                LLVMGetMDKindIDInContext(
                    self.context,
                    c"invariant.load".as_ptr(),
                    c"invariant.load".count_bytes() as u32,
                )
            };
            let metadata = unsafe { LLVMMDNodeInContext2(self.context, std::ptr::null_mut(), 0) };
            let node = unsafe { LLVMMetadataAsValue(self.context, metadata) };
            unsafe { LLVMSetMetadata(load, kind, node) };
        }
        Value::new(load, ty)
    }

    /// Loads a cross-thread control flag. Unlike a plain load, LLVM may not
    /// treat this as loop-invariant memory or hoist it out of a safepoint loop.
    pub fn load_atomic(&mut self, ty: Type, address: Value, offset: i32) -> Value {
        debug_assert_eq!(ty, Type::I32);
        let pointer = self.address_pointer(address, offset);
        let load =
            unsafe { LLVMBuildLoad2(self.builder, ty.llvm(self.context), pointer, c"".as_ptr()) };
        unsafe {
            LLVMSetAlignment(load, 4);
            LLVMSetOrdering(load, LLVMAtomicOrdering::LLVMAtomicOrderingMonotonic);
        }
        Value::new(load, ty)
    }

    /// Loads at a byte-granular address with no alignment guarantee. Required
    /// for `data_ptr + index` reads into `bytes` payloads, where the index is
    /// arbitrary: claiming natural alignment would be undefined behavior and
    /// lets the optimizer select aligned-only instructions.
    pub fn load_unaligned(&mut self, ty: Type, address: Value, offset: i32) -> Value {
        let pointer = self.address_pointer(address, offset);
        let load =
            unsafe { LLVMBuildLoad2(self.builder, ty.llvm(self.context), pointer, c"".as_ptr()) };
        unsafe { LLVMSetAlignment(load, 1) };
        Value::new(load, ty)
    }

    pub fn uload32(&mut self, flags: MemFlags, address: Value, offset: i32) -> Value {
        let loaded = self.load(Type::I32, flags, address, offset);
        self.uextend(Type::I64, loaded)
    }

    pub fn uload8(&mut self, ty: Type, flags: MemFlags, address: Value, offset: i32) -> Value {
        let byte = self.load(Type::I8, flags, address, offset);
        self.uextend(ty, byte)
    }

    pub fn store(&mut self, flags: MemFlags, value: Value, address: Value, offset: i32) {
        let _ = flags;
        let pointer = self.address_pointer(address, offset);
        let store = unsafe { LLVMBuildStore(self.builder, value.value, pointer) };
        unsafe { LLVMSetAlignment(store, value.ty.byte_width().min(8)) };
    }

    pub fn stack_addr(&mut self, ty: Type, slot: StackSlot, offset: i32) -> Value {
        debug_assert_eq!(ty, Type::I64);
        let base = self.slots[slot.index];
        let pointer = self.gep_byte(base, offset);
        let result = unsafe {
            LLVMBuildPtrToInt(self.builder, pointer, ty.llvm(self.context), c"".as_ptr())
        };
        Value::new(result, ty)
    }

    pub fn global_value(&mut self, ty: Type, global: GlobalValue) -> Value {
        debug_assert_eq!(ty, Type::I64);
        let result = unsafe { LLVMConstPtrToInt(global.0, ty.llvm(self.context)) };
        Value::new(result, ty)
    }

    pub fn get_stack_pointer(&mut self, ty: Type) -> Value {
        debug_assert_eq!(ty, Type::I64);
        let name = c"llvm.stacksave.p0";
        let function_type = unsafe {
            LLVMFunctionType(
                LLVMPointerTypeInContext(self.context, 0),
                std::ptr::null_mut(),
                0,
                0,
            )
        };
        let function = self.get_or_add_function(name, function_type);
        let call = unsafe {
            LLVMBuildCall2(
                self.builder,
                function_type,
                function,
                std::ptr::null_mut(),
                0,
                c"".as_ptr(),
            )
        };
        let result =
            unsafe { LLVMBuildPtrToInt(self.builder, call, ty.llvm(self.context), c"".as_ptr()) };
        Value::new(result, ty)
    }

    fn address_pointer(&mut self, address: Value, offset: i32) -> LLVMValueRef {
        debug_assert_eq!(address.ty, Type::I64);
        let base = unsafe {
            LLVMBuildIntToPtr(
                self.builder,
                address.value,
                LLVMPointerTypeInContext(self.context, 0),
                c"".as_ptr(),
            )
        };
        self.gep_byte(base, offset)
    }

    fn gep_byte(&mut self, base: LLVMValueRef, offset: i32) -> LLVMValueRef {
        if offset == 0 {
            return base;
        }
        let index = unsafe { LLVMConstInt(Type::I64.llvm(self.context), offset as u64, 1) };
        let mut indices = [index];
        unsafe {
            LLVMBuildGEP2(
                self.builder,
                Type::I8.llvm(self.context),
                base,
                indices.as_mut_ptr(),
                1,
                c"".as_ptr(),
            )
        }
    }
}
