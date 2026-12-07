use super::*;

pub(super) struct HandlerParamBridge {
    pub(super) source_parameters: Vec<(String, ValueType)>,
    pub(super) reply_bridge: Option<(String, ValueType)>,
    pub(super) monitor_bridge: Option<String>,
}

pub(super) fn resolve_handler_params(
    signature: &wings_sema::HandlerSignature,
    is_monitor: bool,
    records: &mut Vec<wings_abi::RecordSchema>,
    opt_schemas: &mut Vec<(ValueType, u16)>,
) -> Result<HandlerParamBridge, String> {
    let mut reply_bridge = None;
    let mut monitor_bridge = None;
    let source_parameters = if signature.is_reply && signature.parameters.len() == 2 {
        let Type::Reply(inner) = &signature.parameters[1].1 else {
            return Err("on reply handler requires Reply<T> second parameter".into());
        };
        let inner_vty = schema::sema_type_to_value_type_mut(inner, records, opt_schemas)?;
        let res_name = positional_parameter_name(&signature.parameters[1].0, 1);
        reply_bridge = Some((res_name, inner_vty));
        vec![
            (
                positional_parameter_name(&signature.parameters[0].0, 0),
                ValueType::RequestId,
            ),
            ("$status".to_owned(), ValueType::Int),
            ("$value".to_owned(), inner_vty),
        ]
    } else if is_monitor && signature.parameters.len() == 2 {
        let reason_name = positional_parameter_name(&signature.parameters[1].0, 1);
        monitor_bridge = Some(reason_name);
        vec![
            (
                positional_parameter_name(&signature.parameters[0].0, 0),
                ValueType::Pid,
            ),
            ("$reason_code".to_owned(), ValueType::Int),
        ]
    } else {
        signature
            .parameters
            .iter()
            .enumerate()
            .map(|(index, (name, ty))| {
                Ok((
                    positional_parameter_name(name, index),
                    schema::sema_type_to_value_type_mut(ty, records, opt_schemas)?,
                ))
            })
            .collect::<Result<Vec<_>, String>>()?
    };
    Ok(HandlerParamBridge {
        source_parameters,
        reply_bridge,
        monitor_bridge,
    })
}

pub(super) fn exit_reason_tag(variant: &str) -> Result<i64, String> {
    match variant {
        "Normal" => Ok(0),
        "Fault" => Ok(1),
        "OutOfMemory" => Ok(2),
        "BudgetExceeded" => Ok(3),
        "Killed" => Ok(4),
        _ => Err(format!("unknown ExitReason variant '{variant}'")),
    }
}

pub(super) fn reply_tag(variant: &str) -> Result<i64, String> {
    match variant {
        "Ok" => Ok(0),
        "Timeout" => Ok(1),
        "Dead" => Ok(2),
        "Failed" => Ok(3),
        "Cancelled" => Ok(4),
        _ => Err(format!("unknown Reply variant '{variant}'")),
    }
}

impl Lowerer<'_> {
    pub(super) fn lower_exit_reason_construct(
        &mut self,
        variant: &str,
        msg: Option<Register>,
    ) -> Result<Register, String> {
        let schema = schema::ensure_exit_reason_record(&mut self.records)?;
        let tag = self.push(
            ValueType::Int,
            Operation::Constant(exit_reason_tag(variant)?),
        )?;
        let msg_reg = match msg {
            Some(r) => self.coerce_value(r, ValueType::StringRef)?,
            None => self.push(
                ValueType::StringRef,
                Operation::StringLiteral(String::new()),
            )?,
        };
        self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew {
                schema,
                arguments: vec![tag, msg_reg],
            },
        )
    }

    pub(super) fn lower_reply_construct(
        &mut self,
        variant: &str,
        ok_val: Option<Register>,
        failed_reason: Option<Register>,
        inner_ty: ValueType,
    ) -> Result<Register, String> {
        let schema = schema::ensure_reply_record(inner_ty, &mut self.records)?;
        let tag = self.push(ValueType::Int, Operation::Constant(reply_tag(variant)?))?;
        let payload = match ok_val {
            Some(r) => self.coerce_value(r, inner_ty)?,
            None => self.default_value_for(inner_ty)?,
        };
        let reason = match failed_reason {
            Some(r) => r,
            None => self.lower_exit_reason_construct("Normal", None)?,
        };
        self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew {
                schema,
                arguments: vec![tag, payload, reason],
            },
        )
    }

    /// Synthesizes an `ExitReason` record from a runtime monitor status code.
    pub(super) fn synthesize_exit_reason_from_code(
        &mut self,
        code: Register,
    ) -> Result<Register, String> {
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        let is_normal = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Equal, code, zero),
        )?;
        self.lower_branch_with(
            is_normal,
            &[],
            |this| this.lower_exit_reason_construct("Normal", None),
            |this| {
                let oom_code = this.push(
                    ValueType::Int,
                    Operation::Constant(i64::from(wings_abi::STATUS_HEAP_EXHAUSTED)),
                )?;
                let is_oom = this.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, code, oom_code),
                )?;
                this.lower_branch_with(
                    is_oom,
                    &[],
                    |b| b.lower_exit_reason_construct("OutOfMemory", None),
                    |b| {
                        let budget_code = b.push(
                            ValueType::Int,
                            Operation::Constant(i64::from(wings_abi::STATUS_BUDGET_EXHAUSTED)),
                        )?;
                        let is_budget = b.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, code, budget_code),
                        )?;
                        b.lower_branch_with(
                            is_budget,
                            &[],
                            |c| c.lower_exit_reason_construct("BudgetExceeded", None),
                            |c| {
                                let cancel_code = c.push(
                                    ValueType::Int,
                                    Operation::Constant(i64::from(wings_abi::STATUS_CANCELLED)),
                                )?;
                                let is_killed = c.push(
                                    ValueType::Bool,
                                    Operation::Compare(Comparison::Equal, code, cancel_code),
                                )?;
                                c.lower_branch_with(
                                    is_killed,
                                    &[],
                                    |d| d.lower_exit_reason_construct("Killed", None),
                                    |d| {
                                        let label = d.push(
                                            ValueType::StringRef,
                                            Operation::StringLiteral("fault".into()),
                                        )?;
                                        d.lower_exit_reason_construct("Fault", Some(label))
                                    },
                                )
                            },
                        )
                    },
                )
            },
        )
    }

    /// Synthesizes a `Reply<T>` record from the runtime completion `(status, value)` pair.
    pub(super) fn synthesize_reply_from_status(
        &mut self,
        status: Register,
        value: Register,
        inner_ty: ValueType,
    ) -> Result<Register, String> {
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        let is_ok = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Equal, status, zero),
        )?;
        self.lower_branch_with(
            is_ok,
            &[],
            |this| this.lower_reply_construct("Ok", Some(value), None, inner_ty),
            |this| {
                let one = this.push(ValueType::Int, Operation::Constant(1))?;
                let is_timeout = this.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, status, one),
                )?;
                this.lower_branch_with(
                    is_timeout,
                    &[],
                    |b| b.lower_reply_construct("Timeout", None, None, inner_ty),
                    |b| {
                        let two = b.push(ValueType::Int, Operation::Constant(2))?;
                        let is_cancelled = b.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, status, two),
                        )?;
                        b.lower_branch_with(
                            is_cancelled,
                            &[],
                            |c| c.lower_reply_construct("Cancelled", None, None, inner_ty),
                            |c| {
                                let four = c.push(ValueType::Int, Operation::Constant(4))?;
                                let is_dead = c.push(
                                    ValueType::Bool,
                                    Operation::Compare(Comparison::Equal, status, four),
                                )?;
                                c.lower_branch_with(
                                    is_dead,
                                    &[],
                                    |d| d.lower_reply_construct("Dead", None, None, inner_ty),
                                    |d| {
                                        let msg = d.push(
                                            ValueType::StringRef,
                                            Operation::StringLiteral("failed".into()),
                                        )?;
                                        let reason =
                                            d.lower_exit_reason_construct("Fault", Some(msg))?;
                                        d.lower_reply_construct(
                                            "Failed",
                                            None,
                                            Some(reason),
                                            inner_ty,
                                        )
                                    },
                                )
                            },
                        )
                    },
                )
            },
        )
    }
}
