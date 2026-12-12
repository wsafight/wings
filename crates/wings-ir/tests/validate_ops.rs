use wings_abi::ValueType;
use wings_ir::{FormatPiece, Function, Handler, Instruction, Operation, Procedure, Program};

fn instruction(ty: ValueType, operation: Operation) -> Instruction {
    Instruction { ty, operation }
}

fn record_int(value: usize) -> Operation {
    Operation::RecordNew {
        schema: 0,
        arguments: vec![value],
    }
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
                    instruction(
                        ValueType::Int,
                        Operation::Binary(wings_ir::Operator::Add, 0, 1),
                    ),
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

fn format_program() -> Program {
    let mut program = valid_program();
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Int, Operation::Argument(0)),
        instruction(ValueType::StringRef, Operation::StringLiteral("s".into())),
        instruction(
            ValueType::StringRef,
            Operation::FormatString {
                blob: "ab".into(),
                pieces: vec![
                    FormatPiece::Literal { offset: 0, len: 1 },
                    FormatPiece::Int(0),
                    FormatPiece::String(1),
                    FormatPiece::Literal { offset: 1, len: 1 },
                ],
                arguments: vec![1, 2],
            },
        ),
        instruction(ValueType::Int, Operation::StringLen(3)),
    ];
    function.state = 0;
    function.reply = 4;
    program
}

#[test]
fn format_string_validates_pieces_arguments_blob_and_roots_inputs() {
    let program = format_program();
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    // The string argument must stay rooted across the format operation itself.
    assert!(plan.at[3].contains(&2));
    assert!(plan.at[4].contains(&3));

    let mut valid = program.clone();
    valid.handlers[0].function.instructions[3].operation = Operation::FormatString {
        blob: "a".repeat(65536),
        pieces: vec![FormatPiece::Literal { offset: 0, len: 1 }],
        arguments: vec![],
    };
    valid.validate().unwrap();

    for mutate in [
        // The piece list must not be empty.
        Box::new(|operation: &mut Operation| {
            *operation = Operation::FormatString {
                blob: "ab".into(),
                pieces: vec![],
                arguments: vec![],
            };
        }) as Box<dyn Fn(&mut Operation)>,
        // More pieces than the format piece limit.
        Box::new(|operation: &mut Operation| {
            *operation = Operation::FormatString {
                blob: "ab".into(),
                pieces: vec![FormatPiece::Literal { offset: 0, len: 1 }; 17],
                arguments: vec![],
            };
        }),
        // More arguments than pieces.
        Box::new(|operation: &mut Operation| {
            *operation = Operation::FormatString {
                blob: "ab".into(),
                pieces: vec![FormatPiece::Int(0)],
                arguments: vec![1, 1],
            };
        }),
        // Blob over the individual size limit.
        Box::new(|operation: &mut Operation| {
            *operation = Operation::FormatString {
                blob: "a".repeat(65537),
                pieces: vec![FormatPiece::Literal { offset: 0, len: 1 }],
                arguments: vec![],
            };
        }),
        // Literal piece out of blob bounds.
        Box::new(|operation: &mut Operation| {
            *operation = Operation::FormatString {
                blob: "ab".into(),
                pieces: vec![FormatPiece::Literal { offset: 1, len: 5 }],
                arguments: vec![],
            };
        }),
        // Literal piece ending mid-character.
        Box::new(|operation: &mut Operation| {
            *operation = Operation::FormatString {
                blob: "é".into(),
                pieces: vec![FormatPiece::Literal { offset: 0, len: 1 }],
                arguments: vec![],
            };
        }),
        // Literal piece starting mid-character.
        Box::new(|operation: &mut Operation| {
            *operation = Operation::FormatString {
                blob: "é".into(),
                pieces: vec![FormatPiece::Literal { offset: 1, len: 1 }],
                arguments: vec![],
            };
        }),
        // Int piece requires an integer argument.
        Box::new(|operation: &mut Operation| {
            *operation = Operation::FormatString {
                blob: "ab".into(),
                pieces: vec![FormatPiece::Int(1)],
                arguments: vec![1, 2],
            };
        }),
        // String piece requires a string argument.
        Box::new(|operation: &mut Operation| {
            *operation = Operation::FormatString {
                blob: "ab".into(),
                pieces: vec![FormatPiece::String(0)],
                arguments: vec![1, 2],
            };
        }),
        // Bool piece requires a boolean argument.
        Box::new(|operation: &mut Operation| {
            *operation = Operation::FormatString {
                blob: "ab".into(),
                pieces: vec![FormatPiece::Bool(0)],
                arguments: vec![1, 2],
            };
        }),
        // Piece argument index beyond the argument list.
        Box::new(|operation: &mut Operation| {
            *operation = Operation::FormatString {
                blob: "ab".into(),
                pieces: vec![FormatPiece::Int(2)],
                arguments: vec![1, 2],
            };
        }),
    ] {
        let mut invalid = program.clone();
        mutate(&mut invalid.handlers[0].function.instructions[3].operation);
        rejects(&invalid, "operand, type");
    }
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[3].ty = ValueType::Int;
    rejects(&invalid, "operand, type");
}

#[test]
fn format_string_bool_piece_accepts_boolean_arguments() {
    let mut program = format_program();
    let function = &mut program.handlers[0].function;
    function
        .instructions
        .insert(2, instruction(ValueType::Bool, Operation::Constant(1)));
    // Shifted layout: 0 state, 1 argument, 2 bool, 3 string, 4 format, 5 len.
    function.instructions[4].operation = Operation::FormatString {
        blob: "ab".into(),
        pieces: vec![
            FormatPiece::Bool(0),
            FormatPiece::Int(1),
            FormatPiece::String(2),
        ],
        arguments: vec![2, 1, 3],
    };
    function.instructions[5].operation = Operation::StringLen(4);
    function.reply = 5;
    program.validate().unwrap();
}

#[test]
fn bytes_literal_validates_type_size_and_aggregate_budget() {
    let mut program = valid_program();
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::BytesRef, Operation::BytesLiteral(vec![7; 65536])),
        instruction(ValueType::Int, Operation::BytesLen(1)),
    ];
    function.state = 0;
    function.reply = 2;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert!(plan.at[2].contains(&1));

    for (ty, size) in [
        (ValueType::Int, 1),
        (ValueType::StringRef, 1),
        (ValueType::BytesRef, 65537),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[1] =
            instruction(ty, Operation::BytesLiteral(vec![0; size]));
        rejects(&invalid, "operand, type");
    }

    // Bytes literals share the 1 MiB aggregate literal budget with strings.
    let mut total = valid_program();
    let function = &mut total.handlers[0].function;
    function.instructions = vec![instruction(ValueType::Int, Operation::State)];
    for _ in 0..16 {
        function.instructions.push(instruction(
            ValueType::BytesRef,
            Operation::BytesLiteral(vec![0; 65536]),
        ));
    }
    function
        .instructions
        .push(instruction(ValueType::Int, Operation::BytesLen(1)));
    function.state = 0;
    function.reply = 17;
    total.validate().unwrap();
    total.handlers[0].function.instructions.push(instruction(
        ValueType::BytesRef,
        Operation::BytesLiteral(vec![0]),
    ));
    rejects(&total, "1 MiB total string literal");
}

#[test]
fn int_and_bool_to_string_validate_operand_and_result_types() {
    let mut program = valid_program();
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Int, Operation::Argument(0)),
        instruction(ValueType::Bool, Operation::Constant(1)),
        instruction(ValueType::StringRef, Operation::IntToString(1)),
        instruction(ValueType::StringRef, Operation::BoolToString(2)),
        instruction(ValueType::Int, Operation::StringLen(3)),
        instruction(ValueType::Int, Operation::StringLen(4)),
        instruction(
            ValueType::Int,
            Operation::Binary(wings_ir::Operator::Add, 5, 6),
        ),
    ];
    function.state = 0;
    function.reply = 7;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    // Both conversions feed later reads: each string stays rooted until its
    // own length operation consumes it.
    assert_eq!(plan.at[5], vec![3, 4]);
    assert_eq!(plan.at[6], vec![4]);

    for (index, ty, operation) in [
        (3, ValueType::Int, Operation::IntToString(1)),
        (3, ValueType::StringRef, Operation::IntToString(2)),
        (3, ValueType::StringRef, Operation::IntToString(3)),
        (4, ValueType::Bool, Operation::BoolToString(2)),
        (4, ValueType::StringRef, Operation::BoolToString(1)),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[index] = instruction(ty, operation);
        rejects(&invalid, "operand, type");
    }
}

#[test]
fn reference_list_operations_validate_element_types_and_root_inputs() {
    let mut program = valid_program();
    program.handlers[0].reply = Some(ValueType::Int);
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::ListRef, Operation::EmptyInts),
        instruction(ValueType::StringRef, Operation::StringLiteral("a".into())),
        instruction(ValueType::ListRef, Operation::PrependRef(2, 1)),
        instruction(ValueType::StringRef, Operation::HeadRef(3)),
        instruction(ValueType::ListRef, Operation::TailRefs(3)),
        instruction(ValueType::Int, Operation::StringLen(4)),
        instruction(ValueType::Bool, Operation::IsEmptyInts(5)),
        instruction(
            ValueType::Int,
            Operation::Binary(wings_ir::Operator::Add, 6, 6),
        ),
    ];
    function.state = 0;
    function.reply = 8;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.at[3], vec![1, 2]);
    assert!(plan.at[4].contains(&3));
    assert!(plan.at[5].contains(&3));
    assert!(plan.at[6].contains(&4));

    for (index, ty, operation) in [
        // PrependRef head must be a reference.
        (3, ValueType::ListRef, Operation::PrependRef(0, 1)),
        // PrependRef tail must be a list.
        (3, ValueType::ListRef, Operation::PrependRef(2, 2)),
        // HeadRef result must be a reference.
        (4, ValueType::Int, Operation::HeadRef(3)),
        // HeadRef input must be a list.
        (4, ValueType::StringRef, Operation::HeadRef(2)),
        // TailRefs result must be a list.
        (5, ValueType::Int, Operation::TailRefs(3)),
        // TailRefs input must be a list.
        (5, ValueType::ListRef, Operation::TailRefs(2)),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[index] = instruction(ty, operation);
        rejects(&invalid, "operand, type");
    }
}

#[test]
fn scalar_list_operations_reject_reference_and_request_id_elements() {
    let mut program = valid_program();
    program.handlers[0].reply = Some(ValueType::Int);
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::ListRef, Operation::EmptyInts),
        instruction(ValueType::StringRef, Operation::StringLiteral("a".into())),
        instruction(ValueType::ListRef, Operation::PrependInt(0, 1)),
        instruction(ValueType::Int, Operation::HeadInt(3)),
    ];
    function.state = 0;
    function.reply = 4;
    program.validate().unwrap();

    // Reference-typed elements cannot go into a scalar list.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[3].operation = Operation::PrependInt(2, 1);
    rejects(&invalid, "operand, type");
    // HeadInt cannot produce a reference or capability typed result.
    for ty in [
        ValueType::StringRef,
        ValueType::RequestId,
        ValueType::ListRef,
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[4].ty = ty;
        rejects(&invalid, "operand, type");
    }
    // RequestId elements cannot go into a scalar list either; the effects
    // suite covers this with a genuine request register.
}

#[test]
fn hostcall_validates_timeout_argument_shape_and_result_type() {
    let mut program = valid_program();
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Int, Operation::Constant(5000)),
        instruction(ValueType::StringRef, Operation::StringLiteral("op".into())),
        instruction(ValueType::BytesRef, Operation::BytesLiteral(vec![1, 2, 3])),
        instruction(
            ValueType::BytesRef,
            Operation::Hostcall {
                timeout: 1,
                arguments: vec![2, 3],
            },
        ),
        instruction(ValueType::Int, Operation::BytesLen(4)),
    ];
    function.state = 0;
    function.reply = 5;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    // Both payload arguments must stay rooted across the hostcall suspension.
    assert!(plan.at[4].contains(&2) && plan.at[4].contains(&3));
    assert_eq!(plan.at[5], vec![4]);

    for (timeout, arguments) in [
        (2, vec![2, 3]),          // timeout must be an integer
        (usize::MAX, vec![2, 3]), // missing timeout register
        (1, vec![2]),             // too few arguments
        (1, vec![2, 3, 3]),       // too many arguments
        (1, vec![3, 2]),          // swapped argument types
        (1, vec![1, 3]),          // operation name must be a string
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[4].operation =
            Operation::Hostcall { timeout, arguments };
        assert!(invalid.validate().is_err());
    }
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[4].ty = ValueType::StringRef;
    rejects(&invalid, "operand, type");
}

#[test]
fn fail_accepts_missing_or_string_message_and_rejects_scalar_message() {
    let mut program = valid_program();
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(
            ValueType::StringRef,
            Operation::StringLiteral("boom".into()),
        ),
        instruction(ValueType::Unit, Operation::Fail(Some(1))),
        instruction(ValueType::Unit, Operation::Fail(None)),
        instruction(ValueType::Int, Operation::Constant(0)),
    ];
    function.state = 0;
    function.reply = 4;
    program.validate().unwrap();
    let plan = program.handlers[0].function.root_plan();
    assert_eq!(plan.at[2], vec![1]);
    assert!(plan.at[3].is_empty());

    // A non-string failure message is rejected.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[2].operation = Operation::Fail(Some(0));
    rejects(&invalid, "operand, type");
    // A missing message register is a plain invalid operand.
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[2].operation = Operation::Fail(Some(usize::MAX));
    rejects(&invalid, "operand");
}

#[test]
fn uses_heap_detects_reference_use_across_all_program_parts() {
    // The purely scalar baseline program never touches the managed heap.
    assert!(!valid_program().uses_heap());

    // A reference-typed instruction anywhere in a handler marks the program.
    let mut program = valid_program();
    program
        .handlers
        .get_mut(0)
        .unwrap()
        .function
        .instructions
        .push(instruction(
            ValueType::BytesRef,
            Operation::BytesLiteral(vec![1]),
        ));
    assert!(program.uses_heap());

    // Reference-typed handler parameters and replies each mark the program.
    let mut program = valid_program();
    program.handlers[0].parameters[0].1 = ValueType::BytesRef;
    assert!(program.uses_heap());
    let mut program = valid_program();
    program.handlers[0].reply = Some(ValueType::StringRef);
    assert!(program.uses_heap());
    let mut program = valid_program();
    program.handlers[0].completion = Some(ValueType::RecordRef(0));
    assert!(program.uses_heap());

    // Reference state, initializer instructions and managed function
    // signatures each mark the program.
    let mut program = valid_program();
    program.state = ValueType::ListRef;
    assert!(program.uses_heap());
    let mut program = valid_program();
    program
        .initializer
        .instructions
        .push(instruction(ValueType::ListRef, Operation::EmptyInts));
    assert!(program.uses_heap());
    let mut program = valid_program();
    program.functions.push(Procedure {
        name: "make".into(),
        parameters: vec![("value".into(), ValueType::Int)],
        result: ValueType::RecordRef(0),
        function: Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::Constant(0)),
                instruction(ValueType::RecordRef(0), record_int(0)),
            ],
            state: 0,
            reply: 1,
        },
    });
    assert!(program.uses_heap());
}
