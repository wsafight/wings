use std::collections::HashMap;

use llvm_sys::LLVMTailCallKind;
use llvm_sys::core::*;
use llvm_sys::prelude::*;

use super::module::{FuncId, FunctionDecl};
use super::{Block, IntCC, SigRef, StackSlot, StackSlotData, Type, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Variable(pub(crate) u32);

mod memory;
mod ops;

#[derive(Default)]
pub struct FunctionBuilderContext;

impl FunctionBuilderContext {
    pub fn new() -> Self {
        Self
    }
}

struct BlockState {
    params: Vec<Value>,
    phis: Vec<LLVMValueRef>,
}

#[derive(Clone, Copy)]
struct VariableState {
    address: LLVMValueRef,
    ty: Type,
}

pub struct FunctionBuilder<'a> {
    pub(crate) builder: LLVMBuilderRef,
    phi_builder: LLVMBuilderRef,
    context: LLVMContextRef,
    pub(crate) function: LLVMValueRef,
    pub(crate) signature: SigRef,
    current_block: Option<Block>,
    blocks: HashMap<Block, BlockState>,
    variables: Vec<Option<VariableState>>,
    next_variable: u32,
    pub(crate) slots: Vec<LLVMValueRef>,
    results: HashMap<LLVMValueRef, Vec<Value>>,
    declaration: &'a mut FunctionDecl,
}

impl<'a> FunctionBuilder<'a> {
    pub fn new(
        declaration: &'a mut FunctionDecl,
        _context: &'a mut FunctionBuilderContext,
    ) -> Self {
        let identifier = declaration.identifier.expect("function must be declared");
        let context = unsafe { LLVMGetModuleContext(LLVMGetGlobalParent(identifier.function)) };
        Self {
            builder: unsafe { LLVMCreateBuilderInContext(context) },
            phi_builder: unsafe { LLVMCreateBuilderInContext(context) },
            context,
            function: identifier.function,
            signature: identifier.signature,
            current_block: None,
            blocks: HashMap::new(),
            variables: Vec::new(),
            next_variable: 0,
            slots: Vec::new(),
            results: HashMap::new(),
            declaration,
        }
    }

    pub fn ins(&mut self) -> &mut Self {
        self
    }

    pub fn import_signature(&mut self, signature: super::Signature) -> SigRef {
        signature.lower(self.context)
    }

    pub fn create_block(&mut self) -> Block {
        let block =
            unsafe { LLVMAppendBasicBlockInContext(self.context, self.function, c"".as_ptr()) };
        let block = Block(block);
        self.blocks.insert(
            block,
            BlockState {
                params: Vec::new(),
                phis: Vec::new(),
            },
        );
        block
    }

    pub fn append_block_param(&mut self, block: Block, ty: Type) -> Value {
        unsafe {
            LLVMPositionBuilderAtEnd(self.phi_builder, block.0);
        }
        let phi = unsafe { LLVMBuildPhi(self.phi_builder, ty.llvm(self.context), c"".as_ptr()) };
        let value = Value::new(phi, ty);
        let state = self.blocks.get_mut(&block).expect("unknown block");
        state.params.push(value);
        state.phis.push(phi);
        value
    }

    pub fn append_block_params_for_function_params(&mut self, block: Block) {
        let count = unsafe { LLVMCountParams(self.function) } as usize;
        let mut params = Vec::with_capacity(count);
        for index in 0..count {
            let value = unsafe { LLVMGetParam(self.function, index as u32) };
            let ty = self
                .signature
                .parameter_type(index)
                .expect("parameter type");
            params.push(Value::new(value, ty));
        }
        self.blocks.get_mut(&block).expect("unknown block").params = params;
    }

    pub fn switch_to_block(&mut self, block: Block) {
        unsafe { LLVMPositionBuilderAtEnd(self.builder, block.0) };
        self.current_block = Some(block);
    }

    pub fn block_params(&self, block: Block) -> &[Value] {
        &self.blocks.get(&block).expect("unknown block").params
    }

    pub fn seal_block(&mut self, _block: Block) {}

    pub fn seal_all_blocks(&mut self) {}

    pub fn set_cold_block(&mut self, _block: Block) {}

    pub fn declare_var(&mut self, ty: Type) -> Variable {
        let variable = Variable(self.next_variable);
        self.next_variable += 1;
        let index = variable.0 as usize;
        if self.variables.len() <= index {
            self.variables.resize(index + 1, None);
        }
        let address = self.build_alloca(ty, ty.byte_width().clamp(1, 8));
        self.variables[index] = Some(VariableState { address, ty });
        variable
    }

    pub fn def_var(&mut self, variable: Variable, value: Value) {
        let state = self.variables[variable.0 as usize].expect("undeclared variable");
        let value = self.coerce(value, state.ty);
        unsafe { LLVMBuildStore(self.builder, value.value, state.address) };
    }

    pub fn use_var(&mut self, variable: Variable) -> Value {
        let state = self.variables[variable.0 as usize]
            .as_ref()
            .expect("undeclared variable");
        let value = unsafe {
            LLVMBuildLoad2(
                self.builder,
                state.ty.llvm(self.context),
                state.address,
                c"".as_ptr(),
            )
        };
        Value::new(value, state.ty)
    }

    pub fn create_sized_stack_slot(&mut self, data: StackSlotData) -> StackSlot {
        let array_type =
            unsafe { LLVMArrayType2(Type::I8.llvm(self.context), u64::from(data.size)) };
        let alloca = self.build_alloca_raw(array_type, data.align);
        self.slots.push(alloca);
        StackSlot {
            index: self.slots.len() - 1,
        }
    }

    pub fn finalize(self) {
        let _ = self.declaration;
    }

    pub fn inst_results(&self, call: Value) -> &[Value] {
        self.results
            .get(&call.value)
            .map(Vec::as_slice)
            .expect("call results must be registered")
    }

    pub fn jump(&mut self, target: Block, args: &[Value]) {
        self.add_incoming(target, args);
        unsafe { LLVMBuildBr(self.builder, target.0) };
    }

    pub fn brif(
        &mut self,
        condition: Value,
        then_block: Block,
        then_args: &[Value],
        else_block: Block,
        else_args: &[Value],
    ) {
        let condition = self.as_i1(condition);
        let current = self.current_block.expect("no current block").0;
        self.add_incoming_from(current, then_block, then_args);
        self.add_incoming_from(current, else_block, else_args);
        unsafe { LLVMBuildCondBr(self.builder, condition.value, then_block.0, else_block.0) };
    }

    fn add_incoming(&mut self, target: Block, args: &[Value]) {
        let current = self.current_block.expect("no current block").0;
        self.add_incoming_from(current, target, args);
    }

    fn add_incoming_from(&mut self, current: LLVMBasicBlockRef, target: Block, args: &[Value]) {
        let (phis, expected_types) = {
            let state = self.blocks.get(&target).expect("unknown target block");
            (
                state.phis.clone(),
                state
                    .params
                    .iter()
                    .map(|value| value.ty)
                    .collect::<Vec<_>>(),
            )
        };
        if phis.is_empty() {
            return;
        }
        assert_eq!(phis.len(), args.len(), "block argument count mismatch");
        for ((phi, argument), expected) in phis.into_iter().zip(args).zip(expected_types) {
            let value = self.coerce(*argument, expected).value;
            let mut value = value;
            let mut block = current;
            unsafe { LLVMAddIncoming(phi, &mut value, &mut block, 1) };
        }
    }

    pub fn return_(&mut self, values: &[Value]) {
        let expected = self.signature.return_count;
        if expected == 0 {
            unsafe { LLVMBuildRetVoid(self.builder) };
        } else if expected == 1 {
            let value = self.coerce(values[0], self.signature.returns[0].unwrap());
            unsafe { LLVMBuildRet(self.builder, value.value) };
        } else {
            let return_type = unsafe { LLVMGetReturnType(self.signature.function_type) };
            let mut aggregate = unsafe { LLVMGetUndef(return_type) };
            for (index, value) in values.iter().enumerate().take(expected) {
                let value = self.coerce(*value, self.signature.returns[index].unwrap());
                aggregate = unsafe {
                    LLVMBuildInsertValue(
                        self.builder,
                        aggregate,
                        value.value,
                        index as u32,
                        c"".as_ptr(),
                    )
                };
            }
            unsafe { LLVMBuildRet(self.builder, aggregate) };
        }
    }

    pub fn call(&mut self, callee: FuncId, args: &[Value]) -> Value {
        self.build_direct_call(callee.signature, callee.function, args, false)
    }

    pub fn return_call(&mut self, callee: FuncId, args: &[Value]) {
        // LLVM's `musttail` contract requires identical caller/callee ABI
        // signatures, including the explicit context argument. Mutually
        // recursive Wings procedures may have different arities; those calls
        // stay ordinary calls and return the callee's result directly.
        let identical_signature = self.signature.parameter_count
            == callee.signature.parameter_count
            && self.signature.return_count == callee.signature.return_count
            && (0..self.signature.parameter_count).all(|index| {
                self.signature.parameter_type(index) == callee.signature.parameter_type(index)
            })
            && (0..self.signature.return_count)
                .all(|index| self.signature.returns[index] == callee.signature.returns[index]);
        let call =
            self.build_call_raw(callee.signature, callee.function, args, identical_signature);
        unsafe {
            if identical_signature {
                LLVMSetTailCallKind(call.value, LLVMTailCallKind::LLVMTailCallKindMustTail);
            }
            LLVMBuildRet(self.builder, call.value);
        }
    }

    pub fn call_indirect(&mut self, signature: SigRef, callee: Value, args: &[Value]) -> Value {
        let callee = unsafe {
            LLVMBuildIntToPtr(
                self.builder,
                callee.value,
                LLVMPointerTypeInContext(self.context, 0),
                c"".as_ptr(),
            )
        };
        self.build_direct_call(signature, callee, args, false)
    }

    fn build_direct_call(
        &mut self,
        signature: SigRef,
        callee: LLVMValueRef,
        args: &[Value],
        tail: bool,
    ) -> Value {
        let call = self.build_call_raw(signature, callee, args, tail);
        let results = if signature.return_count == 2 {
            let mut extracted = Vec::with_capacity(2);
            for (index, return_type) in signature.returns.iter().enumerate().take(2) {
                let value = unsafe {
                    LLVMBuildExtractValue(self.builder, call.value, index as u32, c"".as_ptr())
                };
                extracted.push(Value::new(value, return_type.unwrap()));
            }
            extracted
        } else {
            vec![call]
        };
        self.results.insert(call.value, results);
        call
    }

    fn build_call_raw(
        &mut self,
        signature: SigRef,
        callee: LLVMValueRef,
        args: &[Value],
        tail: bool,
    ) -> Value {
        let mut owned = args.to_vec();
        if signature.managed_context {
            let visible_parameters = signature.parameter_count - 1;
            assert!(owned.len() <= visible_parameters);
            while owned.len() < visible_parameters {
                owned.push(Value::new(
                    unsafe { LLVMConstInt(Type::I64.llvm(self.context), 0, 0) },
                    Type::I64,
                ));
            }
            owned.push(self.context_value());
        }
        let mut llvm_args: Vec<LLVMValueRef> = owned
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let expected = signature.parameter_type(index).unwrap_or(Type::I64);
                self.coerce(*value, expected).value
            })
            .collect();
        let call = unsafe {
            LLVMBuildCall2(
                self.builder,
                signature.function_type,
                callee,
                llvm_args.as_mut_ptr(),
                llvm_args.len() as u32,
                c"".as_ptr(),
            )
        };
        if tail {
            unsafe { LLVMSetTailCall(call, 1) };
        }
        let ty = signature.returns[0].unwrap_or(Type::I64);
        Value::new(call, ty)
    }

    pub fn context_parameter(&mut self, ty: Type) -> Value {
        let value = self.context_value();
        if ty == Type::I64 {
            value
        } else {
            Value::new(value.value, ty)
        }
    }

    fn context_value(&self) -> Value {
        let index = self.signature.parameter_count.saturating_sub(1) as u32;
        Value::new(unsafe { LLVMGetParam(self.function, index) }, Type::I64)
    }

    pub(crate) fn build_alloca(&mut self, ty: Type, align: u32) -> LLVMValueRef {
        self.build_alloca_raw(ty.llvm(self.context), align)
    }

    pub(crate) fn build_alloca_raw(&mut self, ty: LLVMTypeRef, align: u32) -> LLVMValueRef {
        let alloca = unsafe { LLVMBuildAlloca(self.builder, ty, c"".as_ptr()) };
        unsafe { LLVMSetAlignment(alloca, align) };
        alloca
    }

    pub(crate) fn coerce(&mut self, value: Value, target: Type) -> Value {
        if value.ty == target {
            return value;
        }
        if value.ty.bits() < target.bits() {
            return self.uextend(target, value);
        }
        if value.ty.bits() > target.bits() {
            return self.ireduce(target, value);
        }
        Value::new(value.value, target)
    }

    pub(crate) fn as_i1(&mut self, value: Value) -> Value {
        if value.ty == Type::I1 {
            return value;
        }
        let zero = self.iconst(value.ty, 0);
        self.icmp(IntCC::NotEqual, value, zero)
    }

    pub(crate) fn module(&self) -> LLVMModuleRef {
        unsafe { LLVMGetGlobalParent(self.function) }
    }

    pub(crate) fn get_or_add_function(
        &self,
        name: &std::ffi::CStr,
        function_type: LLVMTypeRef,
    ) -> LLVMValueRef {
        let module = self.module();
        unsafe {
            let existing = LLVMGetNamedFunction(module, name.as_ptr());
            if !existing.is_null() {
                existing
            } else {
                LLVMAddFunction(module, name.as_ptr(), function_type)
            }
        }
    }
}

impl Drop for FunctionBuilder<'_> {
    fn drop(&mut self) {
        unsafe {
            LLVMDisposeBuilder(self.builder);
            LLVMDisposeBuilder(self.phi_builder);
        }
    }
}
