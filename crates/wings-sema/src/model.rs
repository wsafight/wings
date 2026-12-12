use std::collections::HashMap;

use wings_source::{Diagnostic, Span};
use wings_syntax::Parse;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    Int,
    Bool,
    Unit,
    List(Box<Type>),
    EmptyList,
    Bytes,
    String,
    Struct(String),
    Enum(String),
    Pid,
    ActorPid(String),
    Optional(Box<Type>),
    ExitReason,
    Reply(Box<Type>),
    Null,
    RequestId,
    Never,
    Function {
        parameters: Vec<(String, Type)>,
        result: Box<Type>,
    },
    Message {
        parameters: Vec<(String, Type)>,
        reply: Option<Box<Type>>,
        is_reply: bool,
    },
    Unknown,
}

impl std::fmt::Display for Type {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Int => formatter.write_str("int"),
            Self::Bool => formatter.write_str("bool"),
            Self::Unit => formatter.write_str("()"),
            Self::List(inner) => write!(formatter, "[{inner}]"),
            Self::EmptyList => formatter.write_str("[]"),
            Self::Bytes => formatter.write_str("bytes"),
            Self::String => formatter.write_str("str"),
            Self::Struct(name) | Self::Enum(name) => formatter.write_str(name),
            Self::Pid => formatter.write_str("pid"),
            Self::ActorPid(name) => write!(formatter, "pid<{name}>"),
            Self::Optional(inner) => write!(formatter, "{inner}?"),
            Self::ExitReason => formatter.write_str("ExitReason"),
            Self::Reply(inner) => write!(formatter, "Reply<{inner}>"),
            Self::Null => formatter.write_str("null"),
            Self::RequestId => formatter.write_str("req"),
            Self::Never => formatter.write_str("!"),
            Self::Function { parameters, result } => {
                formatter.write_str("(")?;
                for (index, (name, ty)) in parameters.iter().enumerate() {
                    if index != 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{name}: {ty}")?;
                }
                write!(formatter, ") -> {result}")
            }
            Self::Message {
                parameters,
                reply,
                is_reply,
            } => {
                formatter.write_str("(")?;
                for (index, (name, ty)) in parameters.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{name}: {ty}")?;
                }
                formatter.write_str(")")?;
                if *is_reply {
                    formatter.write_str(" (reply)")
                } else if let Some(ty) = reply {
                    write!(formatter, " -> {ty}")
                } else {
                    formatter.write_str(" (one-way)")
                }
            }
            Self::Unknown => formatter.write_str("unknown"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolKind {
    Actor,
    Struct,
    Enum,
    EnumVariant,
    Handler,
    Function,
    Parameter,
    State,
    Local,
}

#[derive(Clone, Debug)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub ty: Type,
    pub span: Span,
    pub scope: Span,
}

#[derive(Clone, Debug)]
pub struct Reference {
    pub span: Span,
    pub symbol: usize,
}

/// One struct declaration with its resolved field types, in declaration
/// order.
#[derive(Clone, Debug)]
pub struct StructSchema {
    pub name: String,
    pub fields: Vec<(String, Type)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnumVariantFieldsSchema {
    Unit,
    Tuple(Vec<Type>),
    Named(Vec<(String, Type)>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumVariantSchema {
    pub name: String,
    pub fields: EnumVariantFieldsSchema,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumSchema {
    pub name: String,
    pub variants: Vec<EnumVariantSchema>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeDeclKind {
    Struct(usize),
    Enum(usize),
}

/// A handler's resolved signature: parameter names with types in declaration
/// order, the reply type when declared, and whether this is an `on reply`
/// completion handler.
#[derive(Clone, Debug)]
pub struct HandlerSignature {
    pub parameters: Vec<(String, Type)>,
    pub reply: Option<Type>,
    pub is_reply: bool,
}

/// A managed function's resolved signature.
#[derive(Clone, Debug)]
pub struct FunctionSignature {
    pub parameters: Vec<(String, Type)>,
    pub result: Type,
}

/// Per-actor resolved declaration tables, parallel to the actor's AST
/// declarations. Structs merge the shared top-level declarations ahead of
/// the actor-local ones, matching record-schema registration order.
///
/// Entries are only positionally aligned with their AST declarations when
/// the analysis is diagnostic-free: semantic errors can skip registrations,
/// and consumers reject dirty analyses before reading these tables.
#[derive(Clone, Debug, Default)]
pub struct ActorTables {
    pub structs: Vec<StructSchema>,
    pub enums: Vec<EnumSchema>,
    pub type_order: Vec<TypeDeclKind>,
    pub handlers: Vec<HandlerSignature>,
    pub functions: Vec<FunctionSignature>,
}

#[derive(Clone, Debug)]
pub struct Analysis {
    pub parsed: Parse,
    pub diagnostics: Vec<Diagnostic>,
    pub symbols: Vec<Symbol>,
    pub references: Vec<Reference>,
    pub shorthand_spans: std::collections::HashSet<(usize, usize)>,
    pub actor_states: Vec<Vec<(String, Type)>>,
    pub actor_tables: Vec<ActorTables>,
    pub functions: Vec<FunctionSignature>,
    pub target_actors: HashMap<(usize, usize), String>,
    pub optional_expr_types: HashMap<(usize, usize), Type>,
    pub list_elem_types: HashMap<(usize, usize), Type>,
    /// Resolved `Reply<T>` inner types for constructor expressions whose own
    /// arguments cannot determine the payload type (`Reply::Failed` and the
    /// unit variants), keyed by the constructor expression span.
    pub reply_inner_types: HashMap<(usize, usize), Type>,
    /// Joined concrete `Reply<T>` types of expressions, mirroring
    /// `optional_expr_types`: lowering coerces every branch of `if`/`match`
    /// expressions into this single record schema.
    pub reply_expr_types: HashMap<(usize, usize), Type>,
    pub monitor_handlers: std::collections::HashSet<(String, String)>,
}

impl Analysis {
    pub fn symbol_at(&self, offset: usize) -> Option<&Symbol> {
        let idx = self.references.partition_point(|r| r.span.start <= offset);
        if idx > 0 {
            let reference = &self.references[idx - 1];
            if reference.span.contains(offset) {
                return self.symbols.get(reference.symbol);
            }
        }
        self.symbols
            .iter()
            .find(|symbol| symbol.span.contains(offset))
    }

    pub fn visible_symbols(&self, offset: usize) -> impl Iterator<Item = &Symbol> {
        self.symbols
            .iter()
            .filter(move |symbol| symbol.kind == SymbolKind::Actor || symbol.scope.contains(offset))
    }
}
