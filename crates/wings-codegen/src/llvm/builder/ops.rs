use llvm_sys::core::*;
use llvm_sys::{LLVMIntPredicate, LLVMOpcode};

use super::{FunctionBuilder, Value};
use crate::llvm::{IntCC, Type};

impl FunctionBuilder<'_> {
    pub fn iconst(&mut self, ty: Type, value: i64) -> Value {
        Value::new(
            unsafe { LLVMConstInt(ty.llvm(self.context), value as u64, 1) },
            ty,
        )
    }

    pub fn iadd(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMAdd, left, right)
    }

    pub fn isub(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMSub, left, right)
    }

    pub fn band(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMAnd, left, right)
    }

    pub fn bor(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMOr, left, right)
    }

    pub fn bnot(&mut self, value: Value) -> Value {
        let result = unsafe { LLVMBuildNot(self.builder, value.value, c"".as_ptr()) };
        Value::new(result, value.ty)
    }

    pub fn ishl(&mut self, left: Value, right: Value) -> Value {
        let right = self.coerce(right, left.ty);
        self.binary(LLVMOpcode::LLVMShl, left, right)
    }

    pub fn ushr(&mut self, left: Value, right: Value) -> Value {
        let right = self.coerce(right, left.ty);
        self.binary(LLVMOpcode::LLVMLShr, left, right)
    }

    pub fn sdiv(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMSDiv, left, right)
    }

    pub fn srem(&mut self, left: Value, right: Value) -> Value {
        self.binary(LLVMOpcode::LLVMSRem, left, right)
    }

    pub fn iadd_imm(&mut self, value: Value, immediate: i64) -> Value {
        let constant = self.iconst(value.ty, immediate);
        self.iadd(value, constant)
    }

    pub fn band_imm(&mut self, value: Value, immediate: i64) -> Value {
        let constant = self.iconst(value.ty, immediate);
        self.band(value, constant)
    }

    pub fn ishl_imm(&mut self, value: Value, immediate: i64) -> Value {
        let constant = self.iconst(value.ty, immediate);
        self.ishl(value, constant)
    }

    pub fn ushr_imm(&mut self, value: Value, immediate: i64) -> Value {
        let constant = self.iconst(value.ty, immediate);
        self.ushr(value, constant)
    }

    pub fn icmp(&mut self, condition: IntCC, left: Value, right: Value) -> Value {
        let predicate = predicate(condition);
        let result = unsafe {
            LLVMBuildICmp(
                self.builder,
                predicate,
                left.value,
                right.value,
                c"".as_ptr(),
            )
        };
        Value::new(result, Type::I1)
    }

    pub fn icmp_imm(&mut self, condition: IntCC, left: Value, immediate: i64) -> Value {
        let right = self.iconst(left.ty, immediate);
        self.icmp(condition, left, right)
    }

    pub fn uextend(&mut self, ty: Type, value: Value) -> Value {
        if value.ty == ty {
            return value;
        }
        assert!(value.ty.bits() < ty.bits());
        let result = unsafe {
            LLVMBuildZExt(
                self.builder,
                value.value,
                ty.llvm(self.context),
                c"".as_ptr(),
            )
        };
        Value::new(result, ty)
    }

    pub fn ireduce(&mut self, ty: Type, value: Value) -> Value {
        if value.ty == ty {
            return value;
        }
        assert!(value.ty.bits() > ty.bits());
        let result = unsafe {
            LLVMBuildTrunc(
                self.builder,
                value.value,
                ty.llvm(self.context),
                c"".as_ptr(),
            )
        };
        Value::new(result, ty)
    }

    pub fn umin(&mut self, left: Value, right: Value) -> Value {
        let less = self.icmp(IntCC::UnsignedLessThan, left, right);
        let result = unsafe {
            LLVMBuildSelect(
                self.builder,
                less.value,
                left.value,
                right.value,
                c"".as_ptr(),
            )
        };
        Value::new(result, left.ty)
    }

    pub fn sadd_overflow(&mut self, left: Value, right: Value) -> (Value, Value) {
        self.overflow("sadd", left, right)
    }

    pub fn ssub_overflow(&mut self, left: Value, right: Value) -> (Value, Value) {
        self.overflow("ssub", left, right)
    }

    pub fn smul_overflow(&mut self, left: Value, right: Value) -> (Value, Value) {
        self.overflow("smul", left, right)
    }

    pub fn bswap(&mut self, value: Value) -> Value {
        let bits = value.ty.bits();
        let name = format!("llvm.bswap.i{bits}");
        let name = std::ffi::CString::new(name).expect("intrinsic name");
        let parameter_types = [value.ty.llvm(self.context)];
        let function_type = unsafe {
            LLVMFunctionType(
                value.ty.llvm(self.context),
                parameter_types.as_ptr().cast_mut(),
                1,
                0,
            )
        };
        let function = self.get_or_add_function(&name, function_type);
        let mut arguments = [value.value];
        let call = unsafe {
            LLVMBuildCall2(
                self.builder,
                function_type,
                function,
                arguments.as_mut_ptr(),
                1,
                c"".as_ptr(),
            )
        };
        Value::new(call, value.ty)
    }

    pub fn trap(&mut self, _code: super::super::TrapCode) {
        unsafe { LLVMBuildUnreachable(self.builder) };
    }

    fn binary(&mut self, opcode: LLVMOpcode, left: Value, right: Value) -> Value {
        assert_eq!(left.ty, right.ty, "binary operation type mismatch");
        let result =
            unsafe { LLVMBuildBinOp(self.builder, opcode, left.value, right.value, c"".as_ptr()) };
        Value::new(result, left.ty)
    }

    fn overflow(&mut self, operation: &str, left: Value, right: Value) -> (Value, Value) {
        assert_eq!(left.ty, right.ty);
        let bits = left.ty.bits();
        let name = format!("llvm.{operation}.with.overflow.i{bits}");
        let name = std::ffi::CString::new(name).expect("intrinsic name");
        let parameter_types = [left.ty.llvm(self.context), right.ty.llvm(self.context)];
        let result_fields = [left.ty.llvm(self.context), Type::I1.llvm(self.context)];
        let result_type = unsafe {
            LLVMStructTypeInContext(self.context, result_fields.as_ptr().cast_mut(), 2, 0)
        };
        let function_type =
            unsafe { LLVMFunctionType(result_type, parameter_types.as_ptr().cast_mut(), 2, 0) };
        let function = self.get_or_add_function(&name, function_type);
        let mut arguments = [left.value, right.value];
        let call = unsafe {
            LLVMBuildCall2(
                self.builder,
                function_type,
                function,
                arguments.as_mut_ptr(),
                2,
                c"".as_ptr(),
            )
        };
        let value = unsafe { LLVMBuildExtractValue(self.builder, call, 0, c"".as_ptr()) };
        let overflow = unsafe { LLVMBuildExtractValue(self.builder, call, 1, c"".as_ptr()) };
        (Value::new(value, left.ty), Value::new(overflow, Type::I1))
    }
}

fn predicate(condition: IntCC) -> LLVMIntPredicate {
    match condition {
        IntCC::Equal => LLVMIntPredicate::LLVMIntEQ,
        IntCC::NotEqual => LLVMIntPredicate::LLVMIntNE,
        IntCC::SignedLessThan => LLVMIntPredicate::LLVMIntSLT,
        IntCC::SignedLessThanOrEqual => LLVMIntPredicate::LLVMIntSLE,
        IntCC::SignedGreaterThan => LLVMIntPredicate::LLVMIntSGT,
        IntCC::SignedGreaterThanOrEqual => LLVMIntPredicate::LLVMIntSGE,
        IntCC::UnsignedLessThan => LLVMIntPredicate::LLVMIntULT,
        IntCC::UnsignedLessThanOrEqual => LLVMIntPredicate::LLVMIntULE,
        IntCC::UnsignedGreaterThanOrEqual => LLVMIntPredicate::LLVMIntUGE,
    }
}
