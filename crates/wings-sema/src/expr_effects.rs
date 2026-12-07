use super::*;

impl Checker {
    pub(super) fn check_effect_expr(
        &mut self,
        expression: &Expr,
        scope: &HashMap<String, usize>,
    ) -> Type {
        match &expression.kind {
            ExprKind::Send {
                target,
                message,
                arguments,
            } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "message send ('!') is only supported in handlers",
                        expression.span,
                    );
                }
                let target_ty = self.expression(target, scope);
                let resolved_target = match &target_ty {
                    Type::Pid => {
                        // Bare `pid` carries no actor evidence: resolving the
                        // handler against the current actor would silently
                        // deliver the message with the wrong handler table.
                        self.error(
                            "T018",
                            "cannot send to a bare 'pid'; annotate the target as 'pid<Actor>'",
                            target.span,
                        );
                        None
                    }
                    Type::ActorPid(name) => Some(name.clone()),
                    Type::Unknown => None,
                    other => {
                        self.error("T005", format!("expected pid, found {other}"), target.span);
                        None
                    }
                };
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();
                if let Some(target_actor) = resolved_target {
                    self.target_actors.insert(
                        (expression.span.start, expression.span.end),
                        target_actor.clone(),
                    );
                    let msg_sym = if target_actor == self.current_actor {
                        self.handlers.get(&message.text).copied()
                    } else {
                        self.actor_handlers
                            .get(&target_actor)
                            .and_then(|m| m.get(&message.text))
                            .copied()
                    };
                    if let Some(sym) = msg_sym {
                        self.references.push(Reference {
                            span: message.span,
                            symbol: sym,
                        });
                        if let Type::Message {
                            parameters,
                            reply,
                            is_reply,
                        } = self.symbols[sym].ty.clone()
                        {
                            if is_reply {
                                self.error(
                                    "T018",
                                    "'on reply' completion handlers cannot be sent directly",
                                    message.span,
                                );
                            } else if reply.is_some() {
                                self.error(
                                    "T018",
                                    "'!' requires a one-way handler; use '.ask(...)' for request/reply handlers",
                                    message.span,
                                );
                            }
                            if arguments.len() != parameters.len() {
                                self.error(
                                    "T013",
                                    format!(
                                        "message '{}' expects {} argument(s), found {}",
                                        message.text,
                                        parameters.len(),
                                        arguments.len()
                                    ),
                                    expression.span,
                                );
                            }
                            for ((actual, (_, expected)), arg) in
                                arg_types.iter().zip(&parameters).zip(arguments)
                            {
                                self.require(actual, expected, arg.span);
                                self.check_cross_actor_struct(&target_actor, expected, arg.span);
                            }
                        }
                    } else if !message.text.is_empty() {
                        self.error(
                            "T018",
                            format!("unknown message handler '{}'", message.text),
                            message.span,
                        );
                    }
                }
                Type::Unit
            }
            ExprKind::SendAfter {
                target,
                delay,
                message,
                arguments,
            } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'send_after(...)' is only supported in handlers",
                        expression.span,
                    );
                }
                let target_ty = self.expression(target, scope);
                let resolved_target = match &target_ty {
                    Type::Pid => {
                        self.error(
                            "T018",
                            "cannot schedule a message to a bare 'pid'; annotate the target as 'pid<Actor>'",
                            target.span,
                        );
                        None
                    }
                    Type::ActorPid(name) => Some(name.clone()),
                    Type::Unknown => None,
                    other => {
                        self.error("T005", format!("expected pid, found {other}"), target.span);
                        None
                    }
                };
                let delay_ty = self.expression(delay, scope);
                self.require(&delay_ty, &Type::Int, delay.span);
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();
                if let Some(target_actor) = resolved_target {
                    self.target_actors.insert(
                        (expression.span.start, expression.span.end),
                        target_actor.clone(),
                    );
                    let msg_sym = if target_actor == self.current_actor {
                        self.handlers.get(&message.text).copied()
                    } else {
                        self.actor_handlers
                            .get(&target_actor)
                            .and_then(|m| m.get(&message.text))
                            .copied()
                    };
                    if let Some(sym) = msg_sym {
                        self.references.push(Reference {
                            span: message.span,
                            symbol: sym,
                        });
                        if let Type::Message {
                            parameters,
                            reply,
                            is_reply,
                        } = self.symbols[sym].ty.clone()
                        {
                            if is_reply {
                                self.error(
                                    "T018",
                                    "'on reply' completion handlers cannot be scheduled with send_after",
                                    message.span,
                                );
                            } else if reply.is_some() {
                                self.error(
                                    "T018",
                                    "'send_after' requires a one-way handler",
                                    message.span,
                                );
                            }
                            if arguments.len() != parameters.len() {
                                self.error(
                                    "T013",
                                    format!(
                                        "message '{}' expects {} argument(s), found {}",
                                        message.text,
                                        parameters.len(),
                                        arguments.len()
                                    ),
                                    expression.span,
                                );
                            }
                            for ((actual, (_, expected)), arg) in
                                arg_types.iter().zip(&parameters).zip(arguments)
                            {
                                self.require(actual, expected, arg.span);
                                self.check_cross_actor_struct(&target_actor, expected, arg.span);
                            }
                        }
                    } else if !message.text.is_empty() {
                        self.error(
                            "T018",
                            format!("unknown message handler '{}'", message.text),
                            message.span,
                        );
                    }
                }
                Type::Unit
            }
            ExprKind::Monitor { target, handler } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'monitor(...)' is only supported in handlers",
                        expression.span,
                    );
                }
                let target_ty = self.expression(target, scope);
                if !matches!(target_ty, Type::Pid | Type::ActorPid(_) | Type::Unknown) {
                    self.error(
                        "T005",
                        format!("expected pid, found {target_ty}"),
                        target.span,
                    );
                }
                if let Some(&sym) = self.handlers.get(&handler.text) {
                    self.references.push(Reference {
                        span: handler.span,
                        symbol: sym,
                    });
                    if let Type::Message {
                        parameters,
                        reply,
                        is_reply,
                    } = self.symbols[sym].ty.clone()
                    {
                        if is_reply || reply.is_some() || parameters.len() != 2 {
                            self.error(
                                "T018",
                                "monitor handler must be a one-way 'on <name>(dead: pid, reason: ExitReason)' handler",
                                handler.span,
                            );
                        } else {
                            if !matches!(target_ty, Type::Unknown) {
                                self.require(&target_ty, &parameters[0].1, handler.span);
                            }
                            self.require(&parameters[1].1, &Type::ExitReason, handler.span);
                            self.monitor_handlers
                                .insert((self.current_actor.clone(), handler.text.clone()));
                        }
                    }
                } else if !handler.text.is_empty() {
                    self.error(
                        "T018",
                        format!("unknown monitor handler '{}'", handler.text),
                        handler.span,
                    );
                }
                Type::Unit
            }
            ExprKind::Ask {
                target,
                message,
                arguments,
                timeout,
                then,
            } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'.ask(...)' is only supported in handlers",
                        expression.span,
                    );
                }
                let target_ty = self.expression(target, scope);
                let resolved_target = match &target_ty {
                    Type::Pid => {
                        self.error(
                            "T018",
                            "cannot send a request to a bare 'pid'; annotate the target as 'pid<Actor>'",
                            target.span,
                        );
                        None
                    }
                    Type::ActorPid(name) => Some(name.clone()),
                    Type::Unknown => None,
                    other => {
                        self.error("T005", format!("expected pid, found {other}"), target.span);
                        None
                    }
                };
                let timeout_ty = self.expression(timeout, scope);
                self.require(&timeout_ty, &Type::Int, timeout.span);
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();

                let mut target_reply: Option<Type> = None;
                if let Some(target_actor) = resolved_target {
                    self.target_actors.insert(
                        (expression.span.start, expression.span.end),
                        target_actor.clone(),
                    );
                    let msg_sym = if target_actor == self.current_actor {
                        self.handlers.get(&message.text).copied()
                    } else {
                        self.actor_handlers
                            .get(&target_actor)
                            .and_then(|m| m.get(&message.text))
                            .copied()
                    };
                    if let Some(msg_sym) = msg_sym {
                        self.references.push(Reference {
                            span: message.span,
                            symbol: msg_sym,
                        });
                        if let Type::Message {
                            parameters,
                            reply,
                            is_reply,
                        } = self.symbols[msg_sym].ty.clone()
                        {
                            if is_reply || reply.is_none() {
                                self.error(
                                    "T018",
                                    "'.ask(...)' requires a handler that returns '-> type'",
                                    message.span,
                                );
                            } else {
                                if let Some(ref rep_ty) = reply {
                                    self.check_cross_actor_struct(
                                        &target_actor,
                                        rep_ty,
                                        message.span,
                                    );
                                }
                                target_reply = reply.map(|b| *b);
                            }
                            if arguments.len() != parameters.len() {
                                self.error(
                                    "T013",
                                    format!(
                                        "message '{}' expects {} argument(s), found {}",
                                        message.text,
                                        parameters.len(),
                                        arguments.len()
                                    ),
                                    expression.span,
                                );
                            }
                            for ((actual, (_, expected)), arg) in
                                arg_types.iter().zip(&parameters).zip(arguments)
                            {
                                self.require(actual, expected, arg.span);
                                self.check_cross_actor_struct(&target_actor, expected, arg.span);
                            }
                        }
                    } else if !message.text.is_empty() {
                        self.error(
                            "T018",
                            format!("unknown request message '{}'", message.text),
                            message.span,
                        );
                    }
                }

                if let Some(&then_sym) = self.handlers.get(&then.text) {
                    self.references.push(Reference {
                        span: then.span,
                        symbol: then_sym,
                    });
                    if let Type::Message {
                        parameters,
                        is_reply,
                        ..
                    } = self.symbols[then_sym].ty.clone()
                    {
                        if !is_reply || parameters.len() != 2 {
                            self.error(
                                "T018",
                                "'then:' handler must be declared with 'on reply'",
                                then.span,
                            );
                        } else if let Some(expected_reply) = &target_reply {
                            if let Type::Reply(reply_inner) = &parameters[1].1 {
                                self.require(expected_reply, reply_inner, then.span);
                            } else {
                                self.require(
                                    &Type::Reply(Box::new(expected_reply.clone())),
                                    &parameters[1].1,
                                    then.span,
                                );
                            }
                        }
                    }
                } else if !then.text.is_empty() {
                    self.error(
                        "T018",
                        format!("unknown completion handler '{}'", then.text),
                        then.span,
                    );
                }
                Type::RequestId
            }
            _ => unreachable!("non-effect expression passed to check_effect_expr"),
        }
    }
}
