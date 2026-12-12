use wings_abi::ValueType;
use wings_ir::{
    ExternalActor, ExternalHandler, Function, Handler, Instruction, MAX_HANDLERS, MAX_PARAMETERS,
    Operation, Operator, Program,
};

fn instruction(ty: ValueType, operation: Operation) -> Instruction {
    Instruction { ty, operation }
}

fn record_int(value: usize) -> Operation {
    Operation::RecordNew {
        schema: 0,
        arguments: vec![value],
    }
}

fn read_int(value: usize) -> Operation {
    Operation::RecordField { value, field: 0 }
}

fn valid_program() -> Program {
    Program {
        records: vec![wings_abi::RecordSchema {
            name: "Boxed".into(),
            fields: vec![("value".into(), ValueType::Int)],
        }],
        external_actors: Vec::new(),
        name: "Counter".into(),
        state: ValueType::Int,
        functions: Vec::new(),
        initializer: Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::Constant(0)),
                instruction(ValueType::Unit, Operation::Constant(0)),
            ],
            state: 0,
            reply: 1,
        },
        handlers: vec![Handler {
            name: "Add".into(),
            parameters: vec![("delta".into(), ValueType::Int)],
            reply: Some(ValueType::Int),
            source_parameters: None,
            completion: None,
            function: Function {
                instructions: vec![
                    instruction(ValueType::Int, Operation::State),
                    instruction(ValueType::Int, Operation::Argument(0)),
                    instruction(ValueType::Int, Operation::Binary(Operator::Add, 0, 1)),
                ],
                state: 2,
                reply: 2,
            },
        }],
    }
}

fn rejects(program: &Program, message: &str) {
    let error = program.validate().unwrap_err();
    assert!(error.contains(message), "unexpected error: {error}");
}

fn one_way_handler(name: &str, parameters: Vec<(&str, ValueType)>) -> Handler {
    Handler {
        name: name.into(),
        parameters: parameters
            .into_iter()
            .map(|(name, ty)| (name.into(), ty))
            .collect(),
        reply: None,
        source_parameters: None,
        completion: None,
        function: Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(ValueType::Unit, Operation::Constant(0)),
            ],
            state: 0,
            reply: 1,
        },
    }
}

fn timed_send_program() -> Program {
    let mut program = valid_program();
    program
        .handlers
        .push(one_way_handler("Notify", vec![("value", ValueType::Int)]));
    // Handler 0 keeps its integer reply so it is never a valid one-way target.
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Int, Operation::Constant(10)),
        instruction(ValueType::Bool, Operation::Constant(1)),
        instruction(ValueType::Pid, Operation::SelfPid),
        instruction(
            ValueType::Unit,
            Operation::SendAfterSelf {
                handler: 1,
                delay: 1,
                arguments: vec![1],
            },
        ),
        instruction(
            ValueType::Unit,
            Operation::SendAfter {
                target: 3,
                handler: 1,
                delay: 1,
                arguments: vec![1],
            },
        ),
        instruction(ValueType::Int, Operation::Constant(0)),
    ];
    function.state = 0;
    function.reply = 6;
    program
}

#[test]
fn timed_sends_validate_delay_target_and_one_way_handler_protocol() {
    let program = timed_send_program();
    program.validate().unwrap();
    for (delay, error) in [(2usize, "operand, type"), (usize::MAX, "operand")] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[4].operation = Operation::SendAfterSelf {
            handler: 1,
            delay,
            arguments: vec![1],
        };
        rejects(&invalid, error);
        invalid.handlers[0].function.instructions[4].operation = Operation::SendAfterSelf {
            handler: 1,
            delay: 1,
            arguments: vec![1],
        };
        invalid.handlers[0].function.instructions[5].operation = Operation::SendAfter {
            target: 3,
            handler: 1,
            delay,
            arguments: vec![1],
        };
        rejects(&invalid, error);
    }
    // Handler resolution mistakes are shared with the plain self-send path.
    for (handler, arguments, error) in [
        (usize::MAX, vec![1], "invalid self-send handler"),
        (0, vec![1], "one-way handler"),
        (1, vec![], "one-way handler"),
        (1, vec![3], "one-way handler"),
    ] {
        for index in [4, 5] {
            let mut invalid = program.clone();
            invalid.handlers[0].function.instructions[index].operation = if index == 4 {
                Operation::SendAfterSelf {
                    handler,
                    delay: 1,
                    arguments: arguments.clone(),
                }
            } else {
                Operation::SendAfter {
                    target: 3,
                    handler,
                    delay: 1,
                    arguments: arguments.clone(),
                }
            };
            rejects(&invalid, error);
        }
    }
    // The cross-process timed send also requires a pid target.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[5].operation = Operation::SendAfter {
        target: 1,
        handler: 1,
        delay: 1,
        arguments: vec![1],
    };
    rejects(&invalid, "operand, type");
}

#[test]
fn send_roots_reference_arguments_across_the_effect_boundary() {
    let mut program = valid_program();
    program.handlers.push(one_way_handler(
        "Notify",
        vec![("text", ValueType::StringRef)],
    ));
    program.handlers[0].reply = None;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::StringRef, Operation::StringLiteral("x".into())),
        instruction(ValueType::Pid, Operation::SelfPid),
        instruction(
            ValueType::Unit,
            Operation::Send {
                target: 2,
                handler: 1,
                arguments: vec![1],
            },
        ),
        instruction(
            ValueType::Unit,
            Operation::SendAfterSelf {
                handler: 1,
                delay: 0,
                arguments: vec![1],
            },
        ),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    function.state = 0;
    function.reply = 5;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.at[3], vec![1]);
    assert_eq!(plan.at[4], vec![1]);
    assert!(plan.at[5].is_empty());
}

#[test]
fn send_arguments_reject_records_and_request_id_capabilities() {
    let mut program = valid_program();
    program
        .handlers
        .push(one_way_handler("Notify", vec![("value", ValueType::Int)]));
    program.handlers[0].reply = None;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Pid, Operation::SelfPid),
        instruction(ValueType::RecordRef(0), record_int(0)),
        instruction(
            ValueType::Unit,
            Operation::Send {
                target: 1,
                handler: 1,
                arguments: vec![2],
            },
        ),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    function.state = 0;
    function.reply = 4;
    // The record argument is not a sendable message type, so even though the
    // handler signature is checked later the scalar typing rule fires first.
    rejects(&program, "operand, type");
}

#[test]
fn spawn_self_and_monitor_validate_pid_targets_and_handler_shape() {
    let mut program = valid_program();
    program
        .handlers
        .push(one_way_handler("Notify", vec![("value", ValueType::Int)]));
    program.handlers.push(one_way_handler(
        "Down",
        vec![("peer", ValueType::Pid), ("reason", ValueType::Int)],
    ));
    program.handlers[0].reply = None;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Pid, Operation::SpawnSelf),
        instruction(
            ValueType::Unit,
            Operation::Monitor {
                target: 1,
                handler: 2,
            },
        ),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    function.state = 0;
    function.reply = 3;
    program.validate().unwrap();

    // Monitor target must be a pid register.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[2].operation = Operation::Monitor {
        target: 0,
        handler: 2,
    };
    rejects(&invalid, "operand, type");
    // Monitor result must be unit typed.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[2].ty = ValueType::Int;
    rejects(&invalid, "operand, type");
    // The notification handler must exist.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[2].operation = Operation::Monitor {
        target: 1,
        handler: usize::MAX,
    };
    rejects(&invalid, "invalid monitor handler");
    for handler in [0usize, 1] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[2].operation =
            Operation::Monitor { target: 1, handler };
        rejects(&invalid, "(Pid, Int)");
    }
    // Spawn results must be pid typed.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[1].ty = ValueType::Int;
    rejects(&invalid, "operand, type");
}

fn external_program() -> Program {
    let mut program = valid_program();
    program.external_actors = vec![ExternalActor {
        name: "Store".into(),
        records: vec![],
        handlers: vec![
            ExternalHandler {
                name: "Put".into(),
                parameters: vec![("value".into(), ValueType::Int)],
                reply: None,
            },
            ExternalHandler {
                name: "Get".into(),
                parameters: vec![("key".into(), ValueType::Int)],
                reply: Some(ValueType::Int),
            },
        ],
    }];
    program.handlers.push(Handler {
        name: "Got".into(),
        parameters: vec![
            ("id".into(), ValueType::RequestId),
            ("status".into(), ValueType::Int),
            ("value".into(), ValueType::Int),
        ],
        reply: None,
        source_parameters: None,
        completion: None,
        function: Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(ValueType::Unit, Operation::Constant(0)),
            ],
            state: 0,
            reply: 1,
        },
    });
    program.handlers[0].reply = None;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Int, Operation::Constant(1)),
        instruction(ValueType::Pid, Operation::NullPid),
        instruction(ValueType::Pid, Operation::SpawnActor(0)),
        instruction(
            ValueType::Unit,
            Operation::SendActor {
                target: 3,
                actor: 0,
                handler: 0,
                arguments: vec![1],
            },
        ),
        instruction(
            ValueType::Unit,
            Operation::SendAfterActor {
                target: 3,
                actor: 0,
                handler: 0,
                delay: 1,
                arguments: vec![1],
            },
        ),
        instruction(
            ValueType::RequestId,
            Operation::RequestActor {
                target: 3,
                actor: 0,
                handler: 1,
                callback: 1,
                timeout: 1,
                arguments: vec![1],
            },
        ),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    function.state = 0;
    function.reply = 7;
    program
}

#[test]
fn external_spawn_send_and_request_validate_indices_and_protocols() {
    let program = external_program();
    program.validate().unwrap();

    // Spawning an unknown external actor index is rejected.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[3].operation = Operation::SpawnActor(1);
    rejects(&invalid, "invalid external actor spawn index");

    for index in [4, 5] {
        for (actor, handler, arguments, error) in [
            (1usize, 0usize, vec![1usize], "invalid external actor index"),
            (0, 5, vec![1], "invalid external send handler"),
            // A replying external handler cannot be a one-way send target.
            (0, 1, vec![1], "one-way handler parameters"),
            // Argument count and type must match the external signature.
            (0, 0, vec![], "one-way handler parameters"),
            (0, 0, vec![3], "one-way handler parameters"),
        ] {
            let mut invalid = program.clone();
            invalid.handlers[0].function.instructions[index].operation = if index == 4 {
                Operation::SendActor {
                    target: 3,
                    actor,
                    handler,
                    arguments,
                }
            } else {
                Operation::SendAfterActor {
                    target: 3,
                    actor,
                    handler,
                    delay: 1,
                    arguments,
                }
            };
            rejects(&invalid, error);
        }
    }

    for (actor, handler, callback, arguments, error) in [
        (
            1usize,
            1usize,
            1usize,
            vec![1usize],
            "invalid external actor index",
        ),
        (0, 9, 1, vec![1], "invalid external request handler"),
        (0, 1, 9, vec![1], "invalid request completion"),
        // Handler 0 is not a completion event for integer replies.
        (0, 1, 0, vec![1], "matching completion event"),
        // The one-way external handler has no supported reply for requests.
        (0, 0, 1, vec![1], "supported reply"),
        // Argument count and type must match the external signature.
        (0, 1, 1, vec![], "matching parameters"),
        (0, 1, 1, vec![3], "matching parameters"),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[6].operation = Operation::RequestActor {
            target: 3,
            actor,
            handler,
            callback,
            timeout: 1,
            arguments,
        };
        rejects(&invalid, error);
    }
    // The request target and timeout must be pid/int registers.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[6].operation = Operation::RequestActor {
        target: 1,
        actor: 0,
        handler: 1,
        callback: 1,
        timeout: 1,
        arguments: vec![1],
    };
    rejects(&invalid, "operand, type");
}

#[test]
fn external_actor_count_handler_count_and_parameter_count_are_bounded() {
    let mut program = valid_program();
    let external = ExternalActor {
        name: "Empty".into(),
        records: vec![],
        handlers: vec![],
    };
    program.external_actors = vec![external.clone(); 32];
    program.validate().unwrap();
    program.external_actors.push(external.clone());
    rejects(&program, "external actor count exceeds 32");

    let mut program = valid_program();
    let handler = ExternalHandler {
        name: "Ping".into(),
        parameters: vec![],
        reply: None,
    };
    program.external_actors = vec![ExternalActor {
        name: "Wide".into(),
        records: vec![],
        handlers: vec![handler.clone(); MAX_HANDLERS],
    }];
    program.validate().unwrap();
    program.external_actors[0].handlers.push(handler.clone());
    rejects(&program, "external actor exceeds 128 handlers");

    let mut program = valid_program();
    program.external_actors = vec![ExternalActor {
        name: "Deep".into(),
        records: vec![],
        handlers: vec![ExternalHandler {
            name: "Wide".into(),
            parameters: (0..MAX_PARAMETERS)
                .map(|index| (format!("p{index}"), ValueType::Int))
                .collect(),
            reply: None,
        }],
    }];
    program.validate().unwrap();
    program.external_actors[0].handlers[0]
        .parameters
        .push(("extra".into(), ValueType::Int));
    rejects(&program, "external actor handler exceeds 64 parameters");
}

#[test]
fn completion_metadata_is_reserved_for_expanded_named_record_events() {
    let mut program = valid_program();
    program.handlers[0].reply = None;
    program.handlers[0].parameters = vec![
        ("id".into(), ValueType::RequestId),
        ("status".into(), ValueType::Int),
        ("value".into(), ValueType::Int),
    ];
    program.handlers[0].function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    program.handlers[0].function.state = 0;
    program.handlers[0].function.reply = 1;

    // Non-record explicit completion metadata is rejected outright.
    let mut invalid = program.clone();
    invalid.handlers[0].completion = Some(ValueType::Int);
    rejects(&invalid, "reserved for named records");

    // The single-field record expands to exactly one scalar value parameter.
    program.handlers[0].completion = Some(ValueType::RecordRef(0));
    program.validate().unwrap();

    for mutate in [
        Box::new(|handler: &mut Handler| {
            handler.parameters.pop();
        }) as Box<dyn Fn(&mut Handler)>,
        Box::new(|handler: &mut Handler| {
            handler.parameters[1].1 = ValueType::Bool;
        }),
        Box::new(|handler: &mut Handler| {
            handler.parameters[0].1 = ValueType::Int;
        }),
        Box::new(|handler: &mut Handler| {
            handler.reply = Some(ValueType::Int);
        }),
    ] {
        let mut invalid = program.clone();
        mutate(&mut invalid.handlers[0]);
        rejects(&invalid, "invalid named record completion signature");
    }
}

fn merge_program() -> Program {
    let mut program = valid_program();
    program.handlers[0].reply = None;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State), // 0
        instruction(ValueType::Bool, Operation::Constant(1)), // 1
        instruction(ValueType::Int, Operation::Constant(0)), // 2
        instruction(ValueType::Unit, Operation::If(1)), // 3
        instruction(ValueType::RecordRef(0), record_int(2)), // 4
        instruction(ValueType::RecordRef(0), record_int(2)), // 5
        instruction(ValueType::Unit, Operation::Else(vec![4, 5])), // 6
        instruction(ValueType::RecordRef(0), record_int(2)), // 7
        instruction(ValueType::RecordRef(0), record_int(2)), // 8
        instruction(ValueType::RecordRef(0), Operation::EndIf(vec![7, 8])), // 9
        instruction(ValueType::RecordRef(0), Operation::PhiValue(1)), // 10
        instruction(ValueType::Unit, Operation::Collect), // 11
        instruction(ValueType::Int, read_int(9)),      // 12
        instruction(ValueType::Int, read_int(10)),     // 13
        instruction(ValueType::Int, Operation::Binary(Operator::Add, 12, 13)), // 14
        instruction(ValueType::Unit, Operation::Constant(0)), // 15
    ];
    function.state = 0;
    function.reply = 15;
    program
}

#[test]
fn multi_value_merges_validate_phi_results_and_root_both_values() {
    let program = merge_program();
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.at[6], vec![4, 5]);
    assert_eq!(plan.at[8], vec![7]);
    assert_eq!(plan.at[9], vec![9, 10]);
    assert_eq!(plan.at[11], vec![9, 10]);
    assert_eq!(plan.at[12], vec![9, 10]);
    assert_eq!(plan.at[13], vec![10]);
    assert!(plan.at[15].is_empty());
    assert_eq!(plan.capacity, 2);
}

#[test]
fn phi_result_instructions_must_match_index_count_and_types() {
    // Phi results must follow the merge in index order with matching types.
    for replacement in [
        instruction(ValueType::RecordRef(0), Operation::PhiValue(0)),
        instruction(ValueType::RecordRef(0), Operation::PhiValue(2)),
    ] {
        let mut invalid = merge_program();
        invalid.handlers[0].function.instructions[10] = replacement;
        rejects(&invalid, "invalid or missing phi");
    }
    // A wrongly typed phi result confuses the downstream record read, so the
    // program is invalid before the phi message can surface.
    let mut invalid = merge_program();
    invalid.handlers[0].function.instructions[10] =
        instruction(ValueType::Int, Operation::PhiValue(1));
    assert!(invalid.validate().is_err());
    // Dropping the phi instruction leaves the merge result unmatched and the
    // later record reads mistyped as well.
    let mut invalid = merge_program();
    invalid.handlers[0].function.instructions[10] =
        instruction(ValueType::Unit, Operation::Collect);
    assert!(invalid.validate().is_err());
    // Ending the function right after the merge leaves a missing phi.
    let mut invalid = merge_program();
    invalid.handlers[0].function.instructions.truncate(10);
    invalid.handlers[0]
        .function
        .instructions
        .push(instruction(ValueType::Unit, Operation::Constant(0)));
    invalid.handlers[0].function.reply = 10;
    rejects(&invalid, "missing phi");
    // A phi instruction without a pending merge is unexpected.
    let mut invalid = valid_program();
    invalid.handlers[0]
        .function
        .instructions
        .insert(0, instruction(ValueType::Int, Operation::PhiValue(1)));
    rejects(&invalid, "unexpected phi");
}

#[test]
fn else_branch_arity_and_loop_initial_arity_are_bounded() {
    // An empty else yield list is invalid even when registers exist.
    let mut invalid = valid_program();
    invalid.initializer.instructions = vec![
        instruction(ValueType::Bool, Operation::Constant(1)),
        instruction(ValueType::Unit, Operation::If(0)),
        instruction(ValueType::Int, Operation::Constant(7)),
        instruction(ValueType::Unit, Operation::Else(vec![])),
        instruction(ValueType::Int, Operation::Constant(9)),
        instruction(ValueType::Int, Operation::EndIf(vec![4])),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    invalid.initializer.state = 5;
    invalid.initializer.reply = 6;
    rejects(&invalid, "invalid branch arity");

    // An empty loop initial list is invalid.
    let mut invalid = valid_program();
    invalid.handlers[0].function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Int, Operation::Loop(vec![])),
        instruction(ValueType::Bool, Operation::Constant(0)),
        instruction(ValueType::Unit, Operation::While(2, vec![])),
        instruction(ValueType::Int, Operation::EndLoop(vec![0])),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    invalid.handlers[0].function.state = 0;
    invalid.handlers[0].function.reply = 5;
    rejects(&invalid, "operand, type");
}

#[test]
fn multi_value_loops_validate_exit_and_backedge_phi_results() {
    let mut program = valid_program();
    program.handlers[0].reply = None;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State), // 0
        instruction(ValueType::Int, Operation::Constant(0)), // 1
        instruction(ValueType::Int, Operation::Constant(1)), // 2
        instruction(ValueType::Int, Operation::Loop(vec![1, 2])), // 3
        instruction(ValueType::Int, Operation::PhiValue(1)), // 4
        instruction(ValueType::Bool, Operation::Constant(1)), // 5
        instruction(ValueType::Unit, Operation::While(5, vec![3, 4])), // 6
        instruction(ValueType::Int, Operation::Binary(Operator::Add, 3, 2)), // 7
        instruction(ValueType::Int, Operation::Binary(Operator::Add, 4, 2)), // 8
        instruction(ValueType::Int, Operation::EndLoop(vec![7, 8])), // 9
        instruction(ValueType::Int, Operation::PhiValue(1)), // 10
        instruction(ValueType::Int, Operation::Binary(Operator::Add, 9, 10)), // 11
        instruction(ValueType::Unit, Operation::Constant(0)), // 12
    ];
    function.state = 11;
    function.reply = 12;
    program.validate().unwrap();

    for (index, replacement, error) in [
        // The first loop phi result must match the first initial type.
        (
            4,
            instruction(ValueType::Bool, Operation::PhiValue(1)),
            "invalid or missing phi",
        ),
        // While exit values must match the loop-carried types.
        (
            6,
            instruction(ValueType::Unit, Operation::While(5, vec![3, 5])),
            "operand, type",
        ),
        // The backedge must carry both values.
        (
            9,
            instruction(ValueType::Int, Operation::EndLoop(vec![7])),
            "operand, type",
        ),
        // The after-loop phi must match the second carried type.
        (
            10,
            instruction(ValueType::Bool, Operation::PhiValue(1)),
            "invalid or missing phi",
        ),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[index] = replacement;
        rejects(&invalid, error);
    }
}

#[test]
fn root_plan_tracks_registers_beyond_the_first_bitset_word() {
    // Registers at index 64 and beyond live in later bitset words; a reference
    // defined early and used late must stay rooted across the word boundary.
    let mut instructions = vec![
        instruction(ValueType::Int, Operation::Constant(7)),
        instruction(ValueType::StringRef, Operation::StringLiteral("x".into())),
    ];
    while instructions.len() < 70 {
        instructions.push(instruction(ValueType::Int, Operation::Constant(0)));
    }
    instructions.push(instruction(ValueType::Int, Operation::StringLen(1)));
    let function = Function {
        state: 0,
        reply: 70,
        instructions,
    };
    let plan = function.root_plan();
    assert_eq!(plan.at[2], vec![1]);
    assert_eq!(plan.at[64], vec![1]);
    assert_eq!(plan.at[65], vec![1]);
    assert_eq!(plan.at[69], vec![1]);
    assert_eq!(plan.at[70], vec![1]);
    assert!(plan.at[71].is_empty());
    assert_eq!(plan.capacity, 1);
}

#[test]
fn dead_reference_definitions_do_not_count_toward_root_capacity() {
    // A reference that is never used and never returned is dead at its own
    // definition point, so the final checkpoint roots nothing.
    let function = Function {
        instructions: vec![
            instruction(ValueType::Int, Operation::Constant(7)),
            instruction(ValueType::RecordRef(0), record_int(0)),
            instruction(ValueType::RecordRef(0), record_int(0)),
            instruction(ValueType::Int, Operation::Constant(0)),
        ],
        state: 0,
        reply: 3,
    };
    let plan = function.root_plan();
    assert!(plan.at[1].is_empty());
    assert!(plan.at[2].is_empty());
    assert_eq!(plan.capacity, 0);
}

fn external_record_program() -> Program {
    let mut program = valid_program();
    program.external_actors = vec![ExternalActor {
        name: "Store".into(),
        records: vec![wings_abi::RecordSchema {
            name: "Boxed".into(),
            fields: vec![("value".into(), ValueType::Int)],
        }],
        handlers: vec![
            ExternalHandler {
                name: "Put".into(),
                parameters: vec![("value".into(), ValueType::Int)],
                reply: None,
            },
            ExternalHandler {
                name: "Get".into(),
                parameters: vec![],
                reply: Some(ValueType::RecordRef(0)),
            },
        ],
    }];
    // The completion event carries the expanded single integer field.
    program.handlers.push(Handler {
        name: "Got".into(),
        parameters: vec![
            ("id".into(), ValueType::RequestId),
            ("status".into(), ValueType::Int),
            ("value".into(), ValueType::Int),
        ],
        reply: None,
        source_parameters: None,
        completion: Some(ValueType::RecordRef(0)),
        function: Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(ValueType::Unit, Operation::Constant(0)),
            ],
            state: 0,
            reply: 1,
        },
    });
    program.handlers[0].reply = None;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Int, Operation::Constant(1)),
        instruction(ValueType::Pid, Operation::NullPid),
        instruction(ValueType::Pid, Operation::SpawnActor(0)),
        instruction(
            ValueType::RequestId,
            Operation::RequestActor {
                target: 3,
                actor: 0,
                handler: 1,
                callback: 1,
                timeout: 1,
                arguments: vec![],
            },
        ),
        instruction(ValueType::Unit, Operation::Constant(0)),
    ];
    function.state = 0;
    function.reply = 5;
    program
}

#[test]
fn external_requests_match_record_replies_by_structural_schema_equivalence() {
    // Both actors name their single-field record schema "Boxed" with an
    // integer "value" field, so the record reply is a compatible completion.
    let program = external_record_program();
    program.validate().unwrap();

    // Renaming the external record breaks structural equivalence even though
    // the field shape is unchanged.
    let mut invalid = program.clone();
    invalid.external_actors[0].records[0].name = "Crate".into();
    rejects(&invalid, "matching completion event");
    // Renaming a field breaks structural equivalence too.
    let mut invalid = program.clone();
    invalid.external_actors[0].records[0].fields[0].0 = "payload".into();
    rejects(&invalid, "matching completion event");
    // A record whose fields cannot expand into the completion arity is not a
    // supported external request reply either.
    let mut invalid = program.clone();
    invalid.external_actors[0].records[0].fields.clear();
    rejects(&invalid, "matching completion event");
}

#[test]
fn while_exit_arity_must_match_loop_carried_count() {
    let mut program = valid_program();
    program.handlers[0].reply = None;
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State), // 0
        instruction(ValueType::Int, Operation::Constant(0)), // 1
        instruction(ValueType::Int, Operation::Constant(1)), // 2
        instruction(ValueType::Int, Operation::Loop(vec![1, 2])), // 3
        instruction(ValueType::Int, Operation::PhiValue(1)), // 4
        instruction(ValueType::Bool, Operation::Constant(1)), // 5
        instruction(ValueType::Unit, Operation::While(5, vec![3, 4])), // 6
        instruction(ValueType::Int, Operation::Binary(Operator::Add, 3, 2)), // 7
        instruction(ValueType::Int, Operation::Binary(Operator::Add, 4, 2)), // 8
        instruction(ValueType::Int, Operation::EndLoop(vec![7, 8])), // 9
        instruction(ValueType::Int, Operation::PhiValue(1)), // 10
        instruction(ValueType::Unit, Operation::Constant(0)), // 11
    ];
    function.state = 9;
    function.reply = 11;
    program.validate().unwrap();

    // A single exit value cannot match a two-value loop-carried state.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[6].operation = Operation::While(5, vec![3]);
    rejects(&invalid, "operand, type");
    // An extra exit value is equally invalid.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[6].operation = Operation::While(5, vec![3, 4, 3]);
    rejects(&invalid, "operand, type");
    // A non-boolean while condition is rejected.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[6].operation = Operation::While(1, vec![3, 4]);
    rejects(&invalid, "operand, type");
}
