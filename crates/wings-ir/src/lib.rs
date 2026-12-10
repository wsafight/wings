use wings_abi::{MAX_SHADOW_ROOTS, ValueType};

mod root_plan;

pub const MAX_OPERATIONS: usize = 4096;
pub const MAX_HANDLERS: usize = 128;
pub const MAX_PARAMETERS: usize = 64;
pub(crate) const MAX_FUNCTIONS: usize = 64;
pub(crate) const MAX_TOTAL_OPERATIONS: usize = 65536;
pub(crate) const MAX_LITERAL_BYTES: usize = 1 << 20;

pub type Register = usize;

#[derive(Clone, Copy, Debug)]
pub enum Operator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
}

#[derive(Clone, Copy, Debug)]
pub enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatPiece {
    Literal { offset: u32, len: u32 },
    String(usize),
    Int(usize),
    Bool(usize),
}

#[derive(Clone, Debug)]
pub enum Operation {
    Constant(i64),
    StringLiteral(String),
    FormatString {
        blob: String,
        pieces: Vec<FormatPiece>,
        arguments: Vec<Register>,
    },
    BytesLiteral(Vec<u8>),
    IntToString(Register),
    BoolToString(Register),
    RecordNew {
        schema: u16,
        arguments: Vec<Register>,
    },
    RecordField {
        value: Register,
        field: usize,
    },
    State,
    Argument(usize),
    Negate(Register),
    Binary(Operator, Register, Register),
    Compare(Comparison, Register, Register),
    Collect,
    Fail(Option<Register>),
    EmptyInts,
    PrependInt(Register, Register),
    HeadInt(Register),
    TailInts(Register),
    PrependRef(Register, Register),
    HeadRef(Register),
    TailRefs(Register),
    IsEmptyInts(Register),
    FillBytes(Register, Register),
    BytesLen(Register),
    ByteAt(Register, Register),
    ReplaceByte([Register; 3]),
    ReadI64Be(Register, Register),
    ReplaceI64Be([Register; 3]),
    StringFromBytes(Register),
    StringBytes(Register),
    StringLen(Register),
    StringAt(Register, Register),
    StringSlice([Register; 3]),
    ConcatStrings(Register, Register),
    EqualStrings(Register, Register),
    SendSelf {
        handler: usize,
        arguments: Vec<Register>,
    },
    SendAfterSelf {
        handler: usize,
        delay: Register,
        arguments: Vec<Register>,
    },
    NullPid,
    SelfPid,
    SpawnSelf,
    SpawnActor(usize),
    Send {
        target: Register,
        handler: usize,
        arguments: Vec<Register>,
    },
    SendActor {
        target: Register,
        actor: usize,
        handler: usize,
        arguments: Vec<Register>,
    },
    SendAfter {
        target: Register,
        handler: usize,
        delay: Register,
        arguments: Vec<Register>,
    },
    SendAfterActor {
        target: Register,
        actor: usize,
        handler: usize,
        delay: Register,
        arguments: Vec<Register>,
    },
    Monitor {
        target: Register,
        handler: usize,
    },
    Hostcall {
        timeout: Register,
        arguments: Vec<Register>,
    },
    Request {
        target: Register,
        handler: usize,
        callback: usize,
        timeout: Register,
        arguments: Vec<Register>,
    },
    RequestActor {
        target: Register,
        actor: usize,
        handler: usize,
        callback: usize,
        timeout: Register,
        arguments: Vec<Register>,
    },
    CancelRequest(Register),
    Call {
        function: usize,
        arguments: Vec<Register>,
    },
    If(Register),
    Else(Vec<Register>),
    EndIf(Vec<Register>),
    Loop(Vec<Register>),
    While(Register, Vec<Register>),
    EndLoop(Vec<Register>),
    PhiValue(usize),
}

impl Operation {
    /// Runtime side effects suspend the coroutine at the effect boundary and
    /// therefore require a resumable frame; pure operations execute inline.
    pub fn is_effect(&self) -> bool {
        matches!(
            self,
            Self::SendSelf { .. }
                | Self::SendAfterSelf { .. }
                | Self::Send { .. }
                | Self::SendActor { .. }
                | Self::SendAfter { .. }
                | Self::SendAfterActor { .. }
                | Self::Monitor { .. }
                | Self::Hostcall { .. }
                | Self::SelfPid
                | Self::SpawnSelf
                | Self::SpawnActor(_)
                | Self::Request { .. }
                | Self::RequestActor { .. }
                | Self::CancelRequest(_)
        )
    }
}

#[derive(Clone, Debug)]
pub struct Instruction {
    pub ty: ValueType,
    pub operation: Operation,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub instructions: Vec<Instruction>,
    pub state: Register,
    pub reply: Register,
}

#[derive(Clone, Debug)]
pub struct Handler {
    pub name: String,
    pub parameters: Vec<(String, ValueType)>,
    pub source_parameters: Option<Vec<ValueType>>,
    pub reply: Option<ValueType>,
    pub completion: Option<ValueType>,
    pub function: Function,
}

impl Handler {
    pub fn is_completion(&self) -> bool {
        self.completion_reply().is_some()
    }

    pub fn completion_reply(&self) -> Option<ValueType> {
        wings_abi::completion_reply(self.completion, self.reply, &self.parameters)
    }
}

#[derive(Clone, Debug)]
pub struct ExternalHandler {
    pub name: String,
    pub parameters: Vec<(String, ValueType)>,
    pub reply: Option<ValueType>,
}

#[derive(Clone, Debug)]
pub struct ExternalActor {
    pub name: String,
    pub records: Vec<wings_abi::RecordSchema>,
    pub handlers: Vec<ExternalHandler>,
}

#[derive(Clone, Debug)]
pub struct Program {
    pub name: String,
    pub records: Vec<wings_abi::RecordSchema>,
    pub external_actors: Vec<ExternalActor>,
    pub state: ValueType,
    pub initializer: Function,
    pub functions: Vec<Procedure>,
    pub handlers: Vec<Handler>,
}

impl Program {
    /// Conservative heap requirement: any reference-typed state, handler
    /// signature, function signature or instruction value means the actor
    /// may allocate on, or import into, its managed heap.
    pub fn uses_heap(&self) -> bool {
        let function_uses_heap = |function: &Function| {
            function
                .instructions
                .iter()
                .any(|instruction| instruction.ty.is_reference())
        };
        self.state.is_reference()
            || function_uses_heap(&self.initializer)
            || self.handlers.iter().any(|handler| {
                handler.parameters.iter().any(|(_, ty)| ty.is_reference())
                    || handler.reply.is_some_and(ValueType::is_reference)
                    || handler.completion.is_some_and(ValueType::is_reference)
                    || function_uses_heap(&handler.function)
            })
            || self.functions.iter().any(|procedure| {
                procedure.result.is_reference()
                    || procedure.parameters.iter().any(|(_, ty)| ty.is_reference())
                    || function_uses_heap(&procedure.function)
            })
    }
}

#[derive(Clone, Debug)]
pub struct Procedure {
    pub name: String,
    pub parameters: Vec<(String, ValueType)>,
    pub result: ValueType,
    pub function: Function,
}

enum Region {
    Branch(usize, Option<Vec<ValueType>>),
    Loop(usize, Vec<ValueType>, bool),
}

mod validate;
pub use validate::operands;

pub struct RootPlan {
    pub capacity: usize,
    pub at: Vec<Vec<Register>>,
}
