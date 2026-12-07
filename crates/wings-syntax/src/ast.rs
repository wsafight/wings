use wings_source::Span;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    pub text: String,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeExpr {
    pub kind: TypeKind,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeKind {
    Named(Name),
    Unit,
    List(Box<TypeExpr>),
    ActorPid(Name),
    Reply(Box<TypeExpr>),
    Optional(Box<TypeExpr>),
    Error,
}

#[derive(Clone, Debug)]
pub struct ImportDecl {
    pub path: String,
    pub path_span: Span,
    pub items: Vec<Name>,
    pub span: Span,
}

#[derive(Clone, Debug, Default)]
pub struct Program {
    pub imports: Vec<ImportDecl>,
    pub structs: Vec<StructDecl>,
    pub enums: Vec<EnumDecl>,
    pub functions: Vec<Function>,
    pub actors: Vec<Actor>,
}

#[derive(Clone, Debug)]
pub struct Actor {
    pub is_pub: bool,
    pub name: Name,
    pub structs: Vec<StructDecl>,
    pub enums: Vec<EnumDecl>,
    pub states: Vec<State>,
    pub handlers: Vec<Handler>,
    pub functions: Vec<Function>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct StructDecl {
    pub is_pub: bool,
    pub name: Name,
    pub fields: Vec<Parameter>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct EnumDecl {
    pub is_pub: bool,
    pub name: Name,
    pub variants: Vec<EnumVariant>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct EnumVariant {
    pub name: Name,
    pub fields: EnumVariantFields,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum EnumVariantFields {
    Unit,
    Tuple(Vec<TypeExpr>),
    Named(Vec<Parameter>),
}

#[derive(Clone, Debug)]
pub struct State {
    pub name: Name,
    pub ty: Option<TypeExpr>,
    pub default: Expr,
}

#[derive(Clone, Debug)]
pub struct Parameter {
    pub name: Name,
    pub ty: TypeExpr,
}

#[derive(Clone, Debug)]
pub struct Handler {
    pub is_reply: bool,
    pub name: Name,
    pub parameters: Vec<Parameter>,
    pub reply_type: Option<TypeExpr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub is_pub: bool,
    pub name: Name,
    pub parameters: Vec<Parameter>,
    pub result: Option<TypeExpr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Block {
    pub statements: Vec<Statement>,
    pub tail: Option<Box<Expr>>,
    pub span: Span,
}

impl Block {
    pub fn sole_if_expression(&self) -> Option<&Expr> {
        if !self.statements.is_empty() {
            return None;
        }
        self.tail
            .as_deref()
            .filter(|tail| matches!(tail.kind, ExprKind::If { .. } | ExprKind::IfLet { .. }))
    }
}

#[derive(Clone, Debug)]
pub struct AssignTarget {
    pub base: Name,
    pub fields: Vec<Name>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum Statement {
    Let {
        name: Name,
        ty: Option<TypeExpr>,
        value: Expr,
    },
    Assign {
        target: AssignTarget,
        operator: Option<BinaryOperator>,
        value: Expr,
    },
    While {
        condition: Expr,
        body: Block,
    },
    ForRange {
        binding: Name,
        start: Expr,
        end: Expr,
        inclusive: bool,
        body: Block,
        span: Span,
    },
    ForList {
        binding: Name,
        list: Expr,
        body: Block,
        span: Span,
    },
    Expr(Expr),
}

#[derive(Clone, Debug)]
pub enum InterpolatedPart {
    Literal(String),
    Expr(Expr),
}

#[derive(Clone, Debug)]
pub enum EnumPatternArgs {
    Unit,
    Tuple(Vec<MatchPattern>),
    Named(Vec<(Name, MatchPattern)>),
}

#[derive(Clone, Debug)]
pub enum MatchPattern {
    Wildcard(Span),
    Binding(Name),
    Null(Span),
    Integer(i64, Span),
    Boolean(bool, Span),
    String(String, Span),
    EmptyList(Span),
    ConsList {
        head: Name,
        tail: Name,
        span: Span,
    },
    EnumVariant {
        enum_name: Name,
        variant: Name,
        args: EnumPatternArgs,
        span: Span,
    },
}

#[derive(Clone, Debug)]
pub struct MatchArm {
    pub pattern: MatchPattern,
    pub body: Block,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Integer(i64),
    String(String),
    InterpolatedString(Vec<InterpolatedPart>),
    Bytes(Vec<u8>),
    Boolean(bool),
    Unit,
    Null,
    SelfPid,
    Spawn(Option<Name>),
    Name(Name),
    List {
        elements: Vec<Expr>,
        tail: Option<Box<Expr>>,
    },
    StructInit {
        name: Name,
        base: Option<Box<Expr>>,
        fields: Vec<(Name, Expr)>,
    },
    Field {
        value: Box<Expr>,
        name: Name,
    },
    MethodCall {
        receiver: Box<Expr>,
        method: Name,
        arguments: Vec<Expr>,
    },
    Path {
        namespace: Name,
        member: Name,
    },
    StaticCall {
        namespace: Name,
        method: Name,
        arguments: Vec<Expr>,
    },
    NamedStaticCall {
        namespace: Name,
        method: Name,
        fields: Vec<(Name, Expr)>,
    },
    Call {
        callee: Name,
        arguments: Vec<Expr>,
    },
    Send {
        target: Box<Expr>,
        message: Name,
        arguments: Vec<Expr>,
    },
    SendAfter {
        target: Box<Expr>,
        delay: Box<Expr>,
        message: Name,
        arguments: Vec<Expr>,
    },
    Monitor {
        target: Box<Expr>,
        handler: Name,
    },
    Ask {
        target: Box<Expr>,
        message: Name,
        arguments: Vec<Expr>,
        timeout: Box<Expr>,
        then: Name,
    },
    If {
        condition: Box<Expr>,
        then_branch: Block,
        else_branch: Option<Block>,
    },
    IfLet {
        binding: Name,
        value: Box<Expr>,
        then_branch: Block,
        else_branch: Option<Block>,
    },
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    Negate(Box<Expr>),
    Not(Box<Expr>),
    Binary {
        operator: BinaryOperator,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOperator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    And,
    Or,
    Coalesce,
}
