//! Node types of CPython 3.15's abstract grammar (`Parser/Python.asdl`).
//!
//! Variant and field names are the ASDL names (`type` becomes `type_`), in
//! ASDL field order, so the `ast` dump and `ast.dump` line up field by field.
//! Children are ids into the [`Ast`](super::Ast) arenas; repeated children are
//! [`List`]s. `type_comment` fields and `Module.type_ignores` live in side
//! tables of the [`Ast`](super::Ast) (`Ast::type_comment`, `Ast::type_ignores`),
//! filled only when parsing with type comments; the dump prints `None` and `[]`.

use crate::ast::{ArgumentsId, ConstId, ExprId, List, Name, PatternId, StmtId};
use crate::token::Span;

/// Root of a parse, one variant per parse mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mod {
    /// `exec` mode: a whole file.
    Module {
        /// Top-level statements.
        body: List<StmtId>,
    },
    /// `single` mode: one interactive statement.
    Interactive {
        /// The statement(s) of the interactive input.
        body: List<StmtId>,
    },
    /// `eval` mode: one expression.
    Expression {
        /// The expression.
        body: ExprId,
    },
    /// `func_type` mode: a PEP 484 signature comment such as `(int, str) -> bool`.
    FunctionType {
        /// Parameter types.
        argtypes: List<ExprId>,
        /// Return type.
        returns: ExprId,
    },
}

/// A statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stmt {
    /// `def name[type_params](args) -> returns: body`
    FunctionDef {
        /// Function name.
        name: Name,
        /// Parameters.
        args: ArgumentsId,
        /// Function body.
        body: List<StmtId>,
        /// Decorators, outermost first.
        decorator_list: List<ExprId>,
        /// Return annotation.
        returns: Option<ExprId>,
        /// PEP 695 type parameters.
        type_params: List<TypeParam>,
    },
    /// `async def`, fields as [`Stmt::FunctionDef`].
    AsyncFunctionDef {
        /// Function name.
        name: Name,
        /// Parameters.
        args: ArgumentsId,
        /// Function body.
        body: List<StmtId>,
        /// Decorators, outermost first.
        decorator_list: List<ExprId>,
        /// Return annotation.
        returns: Option<ExprId>,
        /// PEP 695 type parameters.
        type_params: List<TypeParam>,
    },
    /// `class name[type_params](bases, keywords): body`
    ClassDef {
        /// Class name.
        name: Name,
        /// Positional base expressions, including `*args`.
        bases: List<ExprId>,
        /// Keyword arguments such as `metaclass=M`, including `**kw`.
        keywords: List<Keyword>,
        /// Class body.
        body: List<StmtId>,
        /// Decorators, outermost first.
        decorator_list: List<ExprId>,
        /// PEP 695 type parameters.
        type_params: List<TypeParam>,
    },
    /// `return value`
    Return {
        /// Returned expression.
        value: Option<ExprId>,
    },
    /// `del targets`
    Delete {
        /// Deleted targets, context `Del`.
        targets: List<ExprId>,
    },
    /// `t1 = t2 = value`
    Assign {
        /// Targets left to right, context `Store`.
        targets: List<ExprId>,
        /// Assigned value.
        value: ExprId,
    },
    /// `type name[type_params] = value`
    TypeAlias {
        /// Alias name, a `Name` expression with context `Store`.
        name: ExprId,
        /// PEP 695 type parameters.
        type_params: List<TypeParam>,
        /// Lazily evaluated alias value.
        value: ExprId,
    },
    /// `target op= value`
    AugAssign {
        /// Target, context `Store`.
        target: ExprId,
        /// The in-place operator.
        op: Operator,
        /// Right operand.
        value: ExprId,
    },
    /// `target: annotation = value`
    AnnAssign {
        /// Target, context `Store`.
        target: ExprId,
        /// Annotation expression.
        annotation: ExprId,
        /// Assigned value.
        value: Option<ExprId>,
        /// Target is a bare name not in parentheses (ASDL `simple = 1`).
        simple: bool,
    },
    /// `for target in iter: body else: orelse`
    For {
        /// Loop target, context `Store`.
        target: ExprId,
        /// Iterated expression.
        iter: ExprId,
        /// Loop body.
        body: List<StmtId>,
        /// `else` clause.
        orelse: List<StmtId>,
    },
    /// `async for`, fields as [`Stmt::For`].
    AsyncFor {
        /// Loop target, context `Store`.
        target: ExprId,
        /// Iterated expression.
        iter: ExprId,
        /// Loop body.
        body: List<StmtId>,
        /// `else` clause.
        orelse: List<StmtId>,
    },
    /// `while test: body else: orelse`
    While {
        /// Loop condition.
        test: ExprId,
        /// Loop body.
        body: List<StmtId>,
        /// `else` clause.
        orelse: List<StmtId>,
    },
    /// `if test: body else: orelse`; `elif` nests another `If` in `orelse`.
    If {
        /// Condition.
        test: ExprId,
        /// Statements run when true.
        body: List<StmtId>,
        /// `elif`/`else` statements.
        orelse: List<StmtId>,
    },
    /// `with items: body`
    With {
        /// Context managers.
        items: List<WithItem>,
        /// Block body.
        body: List<StmtId>,
    },
    /// `async with`, fields as [`Stmt::With`].
    AsyncWith {
        /// Context managers.
        items: List<WithItem>,
        /// Block body.
        body: List<StmtId>,
    },
    /// `match subject: cases`
    Match {
        /// Matched expression.
        subject: ExprId,
        /// `case` blocks in order.
        cases: List<MatchCase>,
    },
    /// `raise exc from cause`
    Raise {
        /// Raised exception.
        exc: Option<ExprId>,
        /// `from` clause.
        cause: Option<ExprId>,
    },
    /// `try` with `except` clauses.
    Try {
        /// Protected block.
        body: List<StmtId>,
        /// `except` clauses.
        handlers: List<ExceptHandler>,
        /// `else` clause.
        orelse: List<StmtId>,
        /// `finally` clause.
        finalbody: List<StmtId>,
    },
    /// `try` with `except*` clauses.
    TryStar {
        /// Protected block.
        body: List<StmtId>,
        /// `except*` clauses.
        handlers: List<ExceptHandler>,
        /// `else` clause.
        orelse: List<StmtId>,
        /// `finally` clause.
        finalbody: List<StmtId>,
    },
    /// `assert test, msg`
    Assert {
        /// Asserted condition.
        test: ExprId,
        /// Message expression.
        msg: Option<ExprId>,
    },
    /// `import names`
    Import {
        /// Imported modules.
        names: List<Alias>,
        /// `lazy import` (PEP 810; ASDL `is_lazy = 1`).
        is_lazy: bool,
    },
    /// `from module import names`
    ImportFrom {
        /// Dotted module name without leading dots; absent for `from . import x`.
        module: Option<Name>,
        /// Imported names; one alias named `*` for a star import.
        names: List<Alias>,
        /// Number of leading dots.
        level: u32,
        /// `lazy from` (PEP 810; ASDL `is_lazy = 1`).
        is_lazy: bool,
    },
    /// `global names`
    Global {
        /// Declared names.
        names: List<Name>,
    },
    /// `nonlocal names`
    Nonlocal {
        /// Declared names.
        names: List<Name>,
    },
    /// Expression statement.
    Expr {
        /// The evaluated expression.
        value: ExprId,
    },
    /// `pass`
    Pass,
    /// `break`
    Break,
    /// `continue`
    Continue,
}

/// An expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expr {
    /// `a and b and c` / `a or b`: one node per run of the same operator.
    BoolOp {
        /// `and` or `or`.
        op: BoolOp,
        /// Operands, at least two.
        values: List<ExprId>,
    },
    /// `target := value`
    NamedExpr {
        /// A `Name`, context `Store`.
        target: ExprId,
        /// Assigned value.
        value: ExprId,
    },
    /// `left op right`
    BinOp {
        /// Left operand.
        left: ExprId,
        /// The operator.
        op: Operator,
        /// Right operand.
        right: ExprId,
    },
    /// `op operand`
    UnaryOp {
        /// The operator.
        op: UnaryOp,
        /// Operand.
        operand: ExprId,
    },
    /// `lambda args: body`
    Lambda {
        /// Parameters; empty [`Arguments`] when there are none.
        args: ArgumentsId,
        /// Body expression.
        body: ExprId,
    },
    /// `body if test else orelse`
    IfExp {
        /// Condition.
        test: ExprId,
        /// Value when true.
        body: ExprId,
        /// Value when false.
        orelse: ExprId,
    },
    /// `{k: v, **d}`
    Dict {
        /// Keys; `None` marks a `**d` entry whose mapping is the matching value.
        keys: List<Option<ExprId>>,
        /// Values, same length as `keys`.
        values: List<ExprId>,
    },
    /// `{a, b}`
    Set {
        /// Elements.
        elts: List<ExprId>,
    },
    /// `[elt for ...]`
    ListComp {
        /// Element expression.
        elt: ExprId,
        /// `for`/`if` clauses, outermost first.
        generators: List<Comprehension>,
    },
    /// `{elt for ...}`
    SetComp {
        /// Element expression.
        elt: ExprId,
        /// `for`/`if` clauses, outermost first.
        generators: List<Comprehension>,
    },
    /// `{key: value for ...}`, or `{**key for ...}` (PEP 798)
    DictComp {
        /// Key expression, or the mapping unpacked by `**`.
        key: ExprId,
        /// Value expression; `None` when `key` is unpacked.
        value: Option<ExprId>,
        /// `for`/`if` clauses, outermost first.
        generators: List<Comprehension>,
    },
    /// `(elt for ...)`
    GeneratorExp {
        /// Element expression.
        elt: ExprId,
        /// `for`/`if` clauses, outermost first.
        generators: List<Comprehension>,
    },
    /// `await value`
    Await {
        /// Awaited expression.
        value: ExprId,
    },
    /// `yield value`
    Yield {
        /// Yielded expression.
        value: Option<ExprId>,
    },
    /// `yield from value`
    YieldFrom {
        /// Delegated iterable.
        value: ExprId,
    },
    /// `left op1 c1 op2 c2 ...`
    Compare {
        /// First operand.
        left: ExprId,
        /// Operators, one per comparator.
        ops: List<CmpOp>,
        /// Right-hand operands.
        comparators: List<ExprId>,
    },
    /// `func(args, keywords)`
    Call {
        /// Callee.
        func: ExprId,
        /// Positional arguments, `*x` as `Starred`.
        args: List<ExprId>,
        /// Keyword arguments, `**x` with no name.
        keywords: List<Keyword>,
    },
    /// One `{...}` replacement field of an f-string.
    FormattedValue {
        /// Formatted expression.
        value: ExprId,
        /// `!s`, `!r`, `!a` or none.
        conversion: Conversion,
        /// Format spec, a `JoinedStr`.
        format_spec: Option<ExprId>,
    },
    /// One `{...}` replacement field of a t-string.
    Interpolation {
        /// Interpolated expression.
        value: ExprId,
        /// Source text of the expression, a `str` constant.
        str: ConstId,
        /// `!s`, `!r`, `!a` or none.
        conversion: Conversion,
        /// Format spec, a `JoinedStr`.
        format_spec: Option<ExprId>,
    },
    /// f-string: `Constant` and `FormattedValue` parts.
    JoinedStr {
        /// Parts in order.
        values: List<ExprId>,
    },
    /// t-string: `Constant` and `Interpolation` parts.
    TemplateStr {
        /// Parts in order.
        values: List<ExprId>,
    },
    /// Literal value.
    Constant {
        /// The value in the constant pool.
        value: ConstId,
        /// `u` prefix marker of a string literal.
        kind: ConstantKind,
    },
    /// `value.attr`
    Attribute {
        /// Object expression.
        value: ExprId,
        /// Attribute name, unmangled.
        attr: Name,
        /// Load, store or delete.
        ctx: ExprContext,
    },
    /// `value[slice]`
    Subscript {
        /// Container expression.
        value: ExprId,
        /// Index; a `Slice`, a `Tuple` for `a[i, j]`, or any expression.
        slice: ExprId,
        /// Load, store or delete.
        ctx: ExprContext,
    },
    /// `*value`
    Starred {
        /// Unpacked expression.
        value: ExprId,
        /// Load or store.
        ctx: ExprContext,
    },
    /// Identifier reference.
    Name {
        /// The identifier, NFKC-normalized.
        id: Name,
        /// Load, store or delete.
        ctx: ExprContext,
    },
    /// `[a, b]`
    List {
        /// Elements.
        elts: List<ExprId>,
        /// Load, store or delete.
        ctx: ExprContext,
    },
    /// `(a, b)` or `a, b`
    Tuple {
        /// Elements.
        elts: List<ExprId>,
        /// Load, store or delete.
        ctx: ExprContext,
    },
    /// `lower:upper:step`, only directly inside a subscript or its tuple.
    Slice {
        /// Start bound.
        lower: Option<ExprId>,
        /// End bound.
        upper: Option<ExprId>,
        /// Step.
        step: Option<ExprId>,
    },
}

/// A `match` pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pattern {
    /// Value pattern: a literal or dotted name compared with `==`.
    MatchValue {
        /// The compared expression.
        value: ExprId,
    },
    /// `None`, `True` or `False`, compared with `is`.
    MatchSingleton {
        /// The singleton.
        value: Singleton,
    },
    /// `[p, *rest]` or `(p, q)`
    MatchSequence {
        /// Subpatterns; at most one `MatchStar`.
        patterns: List<PatternId>,
    },
    /// `{k: p, **rest}`
    MatchMapping {
        /// Key expressions (literals or value patterns).
        keys: List<ExprId>,
        /// Value subpatterns, same length as `keys`.
        patterns: List<PatternId>,
        /// `**rest` capture name.
        rest: Option<Name>,
    },
    /// `cls(p, kw=q)`
    MatchClass {
        /// Class expression (a name or dotted name).
        cls: ExprId,
        /// Positional subpatterns.
        patterns: List<PatternId>,
        /// Keyword attribute names.
        kwd_attrs: List<Name>,
        /// Keyword subpatterns, same length as `kwd_attrs`.
        kwd_patterns: List<PatternId>,
    },
    /// `*name` inside a sequence pattern; `*_` has no name.
    MatchStar {
        /// Capture name.
        name: Option<Name>,
    },
    /// `pattern as name`, a bare capture `name`, or the wildcard `_` (both absent).
    MatchAs {
        /// Inner pattern.
        pattern: Option<PatternId>,
        /// Capture name.
        name: Option<Name>,
    },
    /// `p | q`
    MatchOr {
        /// Alternatives, at least two.
        patterns: List<PatternId>,
    },
}

/// Parameters of a `def` or `lambda` (ASDL `arguments`, no position).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arguments {
    /// Parameters before `/`.
    pub posonlyargs: List<Arg>,
    /// Ordinary positional-or-keyword parameters.
    pub args: List<Arg>,
    /// `*args`.
    pub vararg: Option<Arg>,
    /// Parameters after `*` or `*args`.
    pub kwonlyargs: List<Arg>,
    /// Defaults of `kwonlyargs`, one per parameter, `None` where absent.
    pub kw_defaults: List<Option<ExprId>>,
    /// `**kwargs`.
    pub kwarg: Option<Arg>,
    /// Defaults of the last `posonlyargs` + `args`.
    pub defaults: List<ExprId>,
}

impl Arguments {
    /// No parameters at all, as for `lambda: 0`.
    pub const EMPTY: Self = Self {
        posonlyargs: List::EMPTY,
        args: List::EMPTY,
        vararg: None,
        kwonlyargs: List::EMPTY,
        kw_defaults: List::EMPTY,
        kwarg: None,
        defaults: List::EMPTY,
    };
}

/// One parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arg {
    /// Parameter name.
    pub arg: Name,
    /// Annotation.
    pub annotation: Option<ExprId>,
    /// Source span of the parameter, annotation included.
    pub span: Span,
}

/// Keyword argument `arg=value`, or `**value` when `arg` is absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keyword {
    /// Keyword name.
    pub arg: Option<Name>,
    /// Argument value.
    pub value: ExprId,
    /// Source span.
    pub span: Span,
}

/// `name as asname` in an import.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alias {
    /// Dotted name as written (`a.b.c`), or `*`.
    pub name: Name,
    /// Binding name.
    pub asname: Option<Name>,
    /// Source span.
    pub span: Span,
}

/// `context_expr as optional_vars` in a `with` (no position).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WithItem {
    /// Context manager expression.
    pub context_expr: ExprId,
    /// Target, context `Store`.
    pub optional_vars: Option<ExprId>,
}

/// `case pattern if guard: body` (no position).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatchCase {
    /// The pattern.
    pub pattern: PatternId,
    /// Guard expression.
    pub guard: Option<ExprId>,
    /// Case body.
    pub body: List<StmtId>,
}

/// `[async] for target in iter if ifs` clause of a comprehension (no position).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Comprehension {
    /// Loop target, context `Store`.
    pub target: ExprId,
    /// Iterated expression.
    pub iter: ExprId,
    /// Filter conditions.
    pub ifs: List<ExprId>,
    /// `async for` (ASDL `is_async = 1`).
    pub is_async: bool,
}

/// `except type_ as name: body` (ASDL `ExceptHandler`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExceptHandler {
    /// Exception class expression; a `Tuple` for `except (A, B)` and `except A, B`.
    pub type_: Option<ExprId>,
    /// Bound name.
    pub name: Option<Name>,
    /// Handler body.
    pub body: List<StmtId>,
    /// Source span.
    pub span: Span,
}

/// A PEP 695 type parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeParam {
    /// `T: bound = default`
    TypeVar {
        /// Parameter name.
        name: Name,
        /// Bound or constraint tuple.
        bound: Option<ExprId>,
        /// PEP 696 default.
        default_value: Option<ExprId>,
        /// Source span.
        span: Span,
    },
    /// `**P = default`
    ParamSpec {
        /// Parameter name.
        name: Name,
        /// PEP 696 default.
        default_value: Option<ExprId>,
        /// Source span.
        span: Span,
    },
    /// `*Ts = default`
    TypeVarTuple {
        /// Parameter name.
        name: Name,
        /// PEP 696 default.
        default_value: Option<ExprId>,
        /// Source span.
        span: Span,
    },
}

impl TypeParam {
    /// The parameter name, whatever the kind.
    pub const fn name(self) -> Name {
        match self {
            Self::TypeVar { name, .. }
            | Self::ParamSpec { name, .. }
            | Self::TypeVarTuple { name, .. } => name,
        }
    }

    /// The default, whatever the kind.
    pub const fn default_value(self) -> Option<ExprId> {
        match self {
            Self::TypeVar { default_value, .. }
            | Self::ParamSpec { default_value, .. }
            | Self::TypeVarTuple { default_value, .. } => default_value,
        }
    }

    /// The source span, whatever the kind.
    pub const fn span(self) -> Span {
        match self {
            Self::TypeVar { span, .. }
            | Self::ParamSpec { span, .. }
            | Self::TypeVarTuple { span, .. } => span,
        }
    }
}

/// The `u` marker on a string `Constant` (ASDL `kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConstantKind {
    /// No marker: every non-string constant and strings without a `u` prefix.
    Plain,
    /// The first string piece had a `u` prefix (`kind='u'`).
    U,
}

/// Value of a `MatchSingleton` pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Singleton {
    /// `None`
    None,
    /// `True`
    True,
    /// `False`
    False,
}

/// Conversion of an f/t-string replacement field; ASDL stores the character code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Conversion {
    /// No `!` conversion (`-1`).
    None,
    /// `!s` (`115`).
    Str,
    /// `!r` (`114`).
    Repr,
    /// `!a` (`97`).
    Ascii,
}

impl Conversion {
    /// The integer the ASDL `conversion` field holds.
    pub const fn code(self) -> i32 {
        match self {
            Self::None => -1,
            Self::Str => 's' as i32,
            Self::Repr => 'r' as i32,
            Self::Ascii => 'a' as i32,
        }
    }

    /// Conversion named by the character after `!`.
    pub const fn from_char(c: char) -> Option<Self> {
        match c {
            's' => Some(Self::Str),
            'r' => Some(Self::Repr),
            'a' => Some(Self::Ascii),
            _ => None,
        }
    }
}

macro_rules! asdl_enum {
    ($(#[doc = $doc:literal])* $name:ident { $($variant:ident),* $(,)? }) => {
        $(#[doc = $doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name {
            $(#[doc = concat!("ASDL `", stringify!($variant), "`.")] $variant,)*
        }

        impl $name {
            /// The ASDL constructor name, as the dump prints it.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => stringify!($variant),)*
                }
            }
        }
    };
}

asdl_enum! {
    /// Whether an expression is read, bound or deleted.
    ExprContext { Load, Store, Del }
}

asdl_enum! {
    /// Boolean operator of a `BoolOp`.
    BoolOp { And, Or }
}

asdl_enum! {
    /// Binary operator of a `BinOp` or `AugAssign`.
    Operator { Add, Sub, Mult, MatMult, Div, Mod, Pow, LShift, RShift, BitOr, BitXor, BitAnd, FloorDiv }
}

asdl_enum! {
    /// Unary operator of a `UnaryOp`.
    UnaryOp { Invert, Not, UAdd, USub }
}

asdl_enum! {
    /// Comparison operator of a `Compare`.
    CmpOp { Eq, NotEq, Lt, LtE, Gt, GtE, Is, IsNot, In, NotIn }
}
