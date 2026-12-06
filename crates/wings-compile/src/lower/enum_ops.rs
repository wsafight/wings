use super::*;

impl Lowerer<'_> {
    pub(super) fn enum_layout(&self, name: &str) -> Result<&EnumLayout, String> {
        self.enums
            .and_then(|map| map.get(name))
            .ok_or_else(|| format!("unknown enum '{name}'"))
    }

    pub(super) fn default_value_for(&mut self, ty: ValueType) -> Result<Register, String> {
        match ty {
            ValueType::Int => self.push(ValueType::Int, Operation::Constant(0)),
            ValueType::Bool => self.push(ValueType::Bool, Operation::Constant(0)),
            ValueType::Unit => self.push(ValueType::Unit, Operation::Constant(0)),
            ValueType::Pid => self.push(ValueType::Pid, Operation::NullPid),
            ValueType::ListRef => self.push(ValueType::ListRef, Operation::EmptyInts),
            ValueType::StringRef => self.push(
                ValueType::StringRef,
                Operation::StringLiteral(String::new()),
            ),
            ValueType::BytesRef => {
                self.push(ValueType::BytesRef, Operation::BytesLiteral(Vec::new()))
            }
            ValueType::RecordRef(schema) => {
                let fields: Vec<ValueType> = self.records[usize::from(schema)]
                    .fields
                    .iter()
                    .map(|(_, fty)| *fty)
                    .collect();
                let mut args = Vec::with_capacity(fields.len());
                for fty in fields {
                    args.push(self.default_value_for(fty)?);
                }
                self.push(
                    ValueType::RecordRef(schema),
                    Operation::RecordNew {
                        schema,
                        arguments: args,
                    },
                )
            }
            ValueType::RequestId => Err("request capabilities cannot have default values".into()),
        }
    }

    pub(super) fn lower_enum_variant(
        &mut self,
        enum_name: &str,
        variant_name: &str,
        slot_values: Vec<(usize, ValueType, Register)>,
    ) -> Result<Register, String> {
        let (schema, tag, schema_fields) = {
            let layout = self.enum_layout(enum_name)?;
            let variant = layout
                .variants
                .iter()
                .find(|v| v.name == variant_name)
                .ok_or_else(|| format!("unknown variant '{enum_name}::{variant_name}'"))?;
            (
                layout.schema,
                variant.tag,
                self.records[usize::from(layout.schema)].fields.clone(),
            )
        };
        let mut args: Vec<Option<Register>> = vec![None; schema_fields.len()];
        args[0] = Some(self.push(ValueType::Int, Operation::Constant(tag))?);
        for (slot, vty, reg) in slot_values {
            self.retype_diverging(reg, vty);
            args[slot] = Some(reg);
        }
        let mut final_args = Vec::with_capacity(schema_fields.len());
        for (idx, (_, fty)) in schema_fields.into_iter().enumerate() {
            if let Some(reg) = args[idx] {
                final_args.push(reg);
            } else {
                final_args.push(self.default_value_for(fty)?);
            }
        }
        self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew {
                schema,
                arguments: final_args,
            },
        )
    }

    pub(super) fn is_diverging(&self, reg: Register) -> bool {
        self.diverging.contains(&reg)
    }

    pub(super) fn retype_diverging(&mut self, reg: Register, target_ty: ValueType) {
        if !self.is_diverging(reg) || self.instructions[reg].ty == target_ty {
            return;
        }
        self.instructions[reg].ty = target_ty;
        if let Some(&(then_val, else_val)) = self.diverging_branch_inputs.get(&reg) {
            self.retype_diverging(then_val, target_ty);
            self.retype_diverging(else_val, target_ty);
        }
    }

    pub(super) fn lower_branch_with<FThen, FElse>(
        &mut self,
        condition: Register,
        mutated_keys: &[String],
        mut emit_then: FThen,
        mut emit_else: FElse,
    ) -> Result<Register, String>
    where
        FThen: FnMut(&mut Self) -> Result<Register, String>,
        FElse: FnMut(&mut Self) -> Result<Register, String>,
    {
        let outer = self.bindings.clone();
        self.push(ValueType::Unit, Operation::If(condition))?;

        self.bindings = outer.clone();
        let then_val = emit_then(self)?;
        let then_bindings = self.bindings.clone();

        let mut then_vec = Vec::with_capacity(1 + mutated_keys.len());
        then_vec.push(then_val);
        for key in mutated_keys {
            then_vec.push(then_bindings[key]);
        }
        let else_index = self.push(ValueType::Unit, Operation::Else(then_vec))?;

        self.bindings = outer.clone();
        let else_val = emit_else(self)?;
        let mut else_vec = Vec::with_capacity(1 + mutated_keys.len());
        else_vec.push(else_val);
        for key in mutated_keys {
            else_vec.push(self.bindings[key]);
        }

        let then_diverged = self.is_diverging(then_val);
        let else_diverged = self.is_diverging(else_val);
        if then_diverged && !else_diverged {
            let ty = self.instructions[else_val].ty;
            self.retype_diverging(then_val, ty);
        } else if !then_diverged && else_diverged {
            let ty = self.instructions[then_val].ty;
            self.retype_diverging(else_val, ty);
        } else if then_diverged && else_diverged {
            let ty = self.instructions[then_val].ty;
            self.retype_diverging(else_val, ty);
        }

        let then_regs = match &self.instructions[else_index].operation {
            Operation::Else(regs) => regs.clone(),
            _ => unreachable!(),
        };
        for (&t_reg, &e_reg) in then_regs.iter().zip(&else_vec).skip(1) {
            let td = self.is_diverging(t_reg);
            let ed = self.is_diverging(e_reg);
            if td && !ed {
                let ty = self.instructions[e_reg].ty;
                self.retype_diverging(t_reg, ty);
            } else if !td && ed {
                let ty = self.instructions[t_reg].ty;
                self.retype_diverging(e_reg, ty);
            }
        }

        let phi_types: Vec<ValueType> = then_regs
            .iter()
            .map(|&reg| self.instructions[reg].ty)
            .collect();

        let merged_base = self.push(phi_types[0], Operation::EndIf(else_vec))?;
        if then_diverged && else_diverged {
            self.diverging.insert(merged_base);
            self.diverging_branch_inputs
                .insert(merged_base, (then_val, else_val));
        }
        for (idx, &ty) in phi_types.iter().enumerate().skip(1) {
            self.push(ty, Operation::PhiValue(idx))?;
        }
        self.bindings = outer;
        for (idx, key) in mutated_keys.iter().enumerate() {
            self.bindings.insert(key.clone(), merged_base + 1 + idx);
        }
        Ok(merged_base)
    }
}
