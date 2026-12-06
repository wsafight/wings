use super::*;

impl Lowerer<'_> {
    pub(super) fn lower_effect_expr(&mut self, expression: &Expr) -> Result<Register, String> {
        match &expression.kind {
            ExprKind::Send {
                target,
                message,
                arguments,
            } => {
                let target_actor = self
                    .target_actors
                    .and_then(|map| map.get(&(expression.span.start, expression.span.end)))
                    .map(String::as_str)
                    .ok_or("unresolved message target")?;
                if target_actor == self.actor_name {
                    let handler = *self
                        .handlers
                        .get(message.text.as_str())
                        .ok_or("unknown send target")?;
                    if matches!(target.kind, ExprKind::SelfPid) {
                        let arg_regs: Vec<Register> = arguments
                            .iter()
                            .map(|a| self.expression(a))
                            .collect::<Result<_, _>>()?;
                        let flattened = self.message_arguments(arg_regs)?;
                        self.push(
                            ValueType::Unit,
                            Operation::SendSelf {
                                handler,
                                arguments: flattened,
                            },
                        )
                    } else {
                        let target_reg = self.expression(target)?;
                        let arg_regs: Vec<Register> = arguments
                            .iter()
                            .map(|a| self.expression(a))
                            .collect::<Result<_, _>>()?;
                        let flattened = self.message_arguments(arg_regs)?;
                        self.push(
                            ValueType::Unit,
                            Operation::Send {
                                target: target_reg,
                                handler,
                                arguments: flattened,
                            },
                        )
                    }
                } else {
                    let (actor_idx, ext_actor) = self
                        .external_actors
                        .iter()
                        .enumerate()
                        .find(|(_, ext)| ext.name == target_actor)
                        .ok_or("unknown external send actor")?;
                    let handler = ext_actor
                        .handlers
                        .iter()
                        .position(|h| h.name == message.text)
                        .ok_or("unknown external send handler")?;
                    let target_reg = self.expression(target)?;
                    let arg_regs: Vec<Register> = arguments
                        .iter()
                        .map(|a| self.expression(a))
                        .collect::<Result<_, _>>()?;
                    let flattened = self.message_arguments(arg_regs)?;
                    self.push(
                        ValueType::Unit,
                        Operation::SendActor {
                            target: target_reg,
                            actor: actor_idx,
                            handler,
                            arguments: flattened,
                        },
                    )
                }
            }
            ExprKind::SendAfter {
                target,
                delay,
                message,
                arguments,
            } => {
                let target_actor = self
                    .target_actors
                    .and_then(|map| map.get(&(expression.span.start, expression.span.end)))
                    .map(String::as_str)
                    .ok_or("unresolved message target")?;
                if target_actor == self.actor_name {
                    let handler = *self
                        .handlers
                        .get(message.text.as_str())
                        .ok_or("unknown send_after target")?;
                    if matches!(target.kind, ExprKind::SelfPid) {
                        let delay_reg = self.expression(delay)?;
                        let arg_regs: Vec<Register> = arguments
                            .iter()
                            .map(|a| self.expression(a))
                            .collect::<Result<_, _>>()?;
                        let flattened = self.message_arguments(arg_regs)?;
                        self.push(
                            ValueType::Unit,
                            Operation::SendAfterSelf {
                                handler,
                                delay: delay_reg,
                                arguments: flattened,
                            },
                        )
                    } else {
                        let target_reg = self.expression(target)?;
                        let delay_reg = self.expression(delay)?;
                        let arg_regs: Vec<Register> = arguments
                            .iter()
                            .map(|a| self.expression(a))
                            .collect::<Result<_, _>>()?;
                        let flattened = self.message_arguments(arg_regs)?;
                        self.push(
                            ValueType::Unit,
                            Operation::SendAfter {
                                target: target_reg,
                                handler,
                                delay: delay_reg,
                                arguments: flattened,
                            },
                        )
                    }
                } else {
                    let (actor_idx, ext_actor) = self
                        .external_actors
                        .iter()
                        .enumerate()
                        .find(|(_, ext)| ext.name == target_actor)
                        .ok_or("unknown external send_after actor")?;
                    let handler = ext_actor
                        .handlers
                        .iter()
                        .position(|h| h.name == message.text)
                        .ok_or("unknown external send_after handler")?;
                    let target_reg = self.expression(target)?;
                    let delay_reg = self.expression(delay)?;
                    let arg_regs: Vec<Register> = arguments
                        .iter()
                        .map(|a| self.expression(a))
                        .collect::<Result<_, _>>()?;
                    let flattened = self.message_arguments(arg_regs)?;
                    self.push(
                        ValueType::Unit,
                        Operation::SendAfterActor {
                            target: target_reg,
                            actor: actor_idx,
                            handler,
                            delay: delay_reg,
                            arguments: flattened,
                        },
                    )
                }
            }
            ExprKind::Monitor { target, handler } => {
                let target_reg = self.expression(target)?;
                let handler_idx = *self
                    .handlers
                    .get(handler.text.as_str())
                    .ok_or("unknown monitor handler")?;
                self.push(
                    ValueType::Unit,
                    Operation::Monitor {
                        target: target_reg,
                        handler: handler_idx,
                    },
                )
            }
            ExprKind::Ask {
                target,
                message,
                arguments,
                timeout,
                then,
            } => {
                let target_actor = self
                    .target_actors
                    .and_then(|map| map.get(&(expression.span.start, expression.span.end)))
                    .map(String::as_str)
                    .ok_or("unresolved message target")?;
                let target_reg = self.expression(target)?;
                let callback = *self
                    .handlers
                    .get(then.text.as_str())
                    .ok_or("unknown completion handler")?;
                let arg_regs: Vec<Register> = arguments
                    .iter()
                    .map(|a| self.expression(a))
                    .collect::<Result<_, _>>()?;
                let timeout_reg = self.expression(timeout)?;
                let flattened = self.message_arguments(arg_regs)?;
                if target_actor == self.actor_name {
                    let handler = *self
                        .handlers
                        .get(message.text.as_str())
                        .ok_or("unknown request message")?;
                    self.push(
                        ValueType::RequestId,
                        Operation::Request {
                            target: target_reg,
                            handler,
                            callback,
                            timeout: timeout_reg,
                            arguments: flattened,
                        },
                    )
                } else {
                    let (actor_idx, ext_actor) = self
                        .external_actors
                        .iter()
                        .enumerate()
                        .find(|(_, ext)| ext.name == target_actor)
                        .ok_or("unknown external request actor")?;
                    let handler = ext_actor
                        .handlers
                        .iter()
                        .position(|h| h.name == message.text)
                        .ok_or("unknown external request handler")?;
                    self.push(
                        ValueType::RequestId,
                        Operation::RequestActor {
                            target: target_reg,
                            actor: actor_idx,
                            handler,
                            callback,
                            timeout: timeout_reg,
                            arguments: flattened,
                        },
                    )
                }
            }
            _ => unreachable!("non-effect expression passed to lower_effect_expr"),
        }
    }
}
