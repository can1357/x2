//! Arena AST for CPython 3.15's abstract grammar.
//!
//! Nodes live in per-category vectors addressed by `u32` ids; repeated
//! children live in per-element-type side vectors addressed by [`List`]s;
//! identifiers are interned [`Name`]s; literal values sit in a constant pool.
//! Building a node never allocates on its own. The parser writes with
//! `new_*`, `begin`/`push`/`end` and the `const_*` methods; later passes read
//! with indexing (`ast[expr_id]`, `ast[list]`, `ast[name]`), [`Ast::span`] and
//! [`Ast::constant`].

mod constant;
mod list;
mod nodes;

use std::num::NonZeroU32;
use std::ops::{Index, IndexMut};

pub use constant::{CodePoints, Constant, IntLiteral, PyStr, PyString};
pub use list::{List, ListArena, Mark};
pub use nodes::{
    Alias, Arg, Arguments, BoolOp, CmpOp, Comprehension, ConstantKind, Conversion, ExceptHandler,
    Expr, ExprContext, Keyword, MatchCase, Mod, Operator, Pattern, Singleton, Stmt, TypeParam,
    UnaryOp, WithItem,
};

use crate::hash::{IndexTable, hash_text};
use crate::token::{LineIndex, Position, Span};
use constant::ConstPool;
use list::ArenaSizes;

macro_rules! id_type {
    ($(#[doc = $doc:literal])* $name:ident) => {
        $(#[doc = $doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(NonZeroU32);

        impl $name {
            fn from_index(index: usize) -> Self {
                let raw = u32::try_from(index + 1).ok().and_then(NonZeroU32::new);
                Self(raw.expect(concat!(stringify!($name), " space exhausted")))
            }

            /// Zero-based position in its arena, for side tables indexed by node.
            pub const fn index(self) -> usize {
                (self.0.get() - 1) as usize
            }
        }
    };
}

id_type! {
    /// Handle to an [`Expr`] node.
    ExprId
}
id_type! {
    /// Handle to a [`Stmt`] node.
    StmtId
}
id_type! {
    /// Handle to a [`Pattern`] node.
    PatternId
}
id_type! {
    /// Handle to an [`Arguments`] record.
    ArgumentsId
}
id_type! {
    /// Handle to a pooled literal, read with [`Ast::constant`].
    ConstId
}
id_type! {
    /// Interned identifier or dotted name; equal names have equal ids within one [`Ast`].
    Name
}

impl ConstId {
    /// The `None` constant, present in every pool.
    pub const NONE: Self = Self(NonZeroU32::MIN);
    /// The `True` constant, present in every pool.
    pub const TRUE: Self = Self(NonZeroU32::MIN.saturating_add(1));
    /// The `False` constant, present in every pool.
    pub const FALSE: Self = Self(NonZeroU32::MIN.saturating_add(2));
    /// The `...` constant, present in every pool.
    pub const ELLIPSIS: Self = Self(NonZeroU32::MIN.saturating_add(3));
}

/// Parse mode, selecting the [`Mod`] variant and the start rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    /// `exec`: a file → [`Mod::Module`].
    Module,
    /// `single`: one interactive statement → [`Mod::Interactive`].
    Interactive,
    /// `eval`: one expression → [`Mod::Expression`].
    Expression,
    /// `func_type`: a signature type comment → [`Mod::FunctionType`].
    FunctionType,
}

/// The node a `type_comment` field belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeCommentOwner {
    /// An `Assign`, `For`, `AsyncFor`, `With`, `AsyncWith`, `FunctionDef` or `AsyncFunctionDef`.
    Stmt(StmtId),
    /// A `def` parameter, identified by the start offset of its span.
    Arg(u32),
}

/// A `# type: ignore` comment (ASDL `TypeIgnore`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeIgnore {
    /// 1-based line of the comment.
    pub line: u32,
    /// Text after `ignore`, e.g. `[attr-defined]`.
    pub tag: Box<str>,
}

/// Interning table for identifiers: every text once, back to back in one buffer.
#[derive(Debug, Default)]
struct Interner {
    text: String,
    /// End offset in `text` of each name; a name starts where the previous one ends.
    ends: Vec<u32>,
    index: IndexTable,
}

impl Interner {
    #[inline]
    fn text(&self, index: usize) -> &str {
        Self::spelling(&self.text, &self.ends, index)
    }

    #[inline]
    fn spelling<'a>(text: &'a str, ends: &[u32], index: usize) -> &'a str {
        let end = ends[index] as usize;
        let start = index.checked_sub(1).map_or(0, |before| ends[before]) as usize;
        // SAFETY: `intern` records the end of each appended `&str` in order and
        // never removes text. Both offsets are therefore UTF-8 boundaries.
        unsafe { text.get_unchecked(start..end) }
    }

    fn find(&self, hash: u64, text: &str) -> Option<Name> {
        self.index
            .find(hash, |at| self.text(at as usize) == text)
            .map(|at| Name::from_index(at as usize))
    }

    fn intern(&mut self, text: &str) -> Name {
        let new = u32::try_from(self.ends.len()).expect("name index fits u32");
        let at = self.index.intern(hash_text(text), new, |at| {
            Self::spelling(&self.text, &self.ends, at as usize) == text
        });
        if at == new {
            self.text.push_str(text);
            self.ends.push(u32::try_from(self.text.len()).expect("interned names fit 4 GiB"));
        }
        Name::from_index(at as usize)
    }
}

/// The tree of one parse plus everything its nodes point into.
#[derive(Debug)]
pub struct Ast {
    root: Mod,
    lines: LineIndex,
    exprs: Vec<Expr>,
    expr_spans: Vec<Span>,
    stmts: Vec<Stmt>,
    stmt_spans: Vec<Span>,
    patterns: Vec<Pattern>,
    pattern_spans: Vec<Span>,
    arguments: Vec<Arguments>,
    names: Interner,
    consts: ConstPool,
    lists: ListArenas,
    type_comments: Vec<(TypeCommentOwner, Box<str>)>,
    type_ignores: Vec<TypeIgnore>,
}

/// Arena sizes saved by [`Ast::checkpoint`] for [`Ast::rollback`].
#[derive(Clone, Copy, Debug)]
pub struct Checkpoint {
    exprs: usize,
    stmts: usize,
    patterns: usize,
    arguments: usize,
    lists: ListSizes,
    type_comments: usize,
}

mod sealed {
    use super::{Ast, ListArena};

    /// Selects the arena holding lists of `Self`.
    pub trait Sealed: Sized {
        /// The arena in `ast` that stores lists of `Self`.
        fn arena(ast: &Ast) -> &ListArena<Self>;
        /// Mutable access to the same arena.
        fn arena_mut(ast: &mut Ast) -> &mut ListArena<Self>;
    }
}

/// Element types that can form a [`List`] in an [`Ast`].
pub trait ListItem: sealed::Sealed + Copy {}

macro_rules! list_arenas {
    ($($item:ty => $field:ident,)*) => {
        /// One list arena per element type.
        #[derive(Debug, Default)]
        struct ListArenas {
            $($field: ListArena<$item>,)*
        }

        /// Sizes of every list arena.
        #[derive(Clone, Copy, Debug)]
        struct ListSizes {
            $($field: ArenaSizes,)*
        }

        impl ListArenas {
            const fn sizes(&self) -> ListSizes {
                ListSizes { $($field: self.$field.sizes(),)* }
            }

            fn rollback(&mut self, sizes: ListSizes) {
                $(self.$field.rollback(sizes.$field);)*
            }
        }

        $(
            impl sealed::Sealed for $item {
                fn arena(ast: &Ast) -> &ListArena<Self> {
                    &ast.lists.$field
                }

                fn arena_mut(ast: &mut Ast) -> &mut ListArena<Self> {
                    &mut ast.lists.$field
                }
            }

            impl ListItem for $item {}
        )*
    };
}

list_arenas! {
    ExprId => exprs,
    Option<ExprId> => opt_exprs,
    StmtId => stmts,
    PatternId => patterns,
    Name => names,
    CmpOp => cmp_ops,
    Keyword => keywords,
    Alias => aliases,
    WithItem => with_items,
    MatchCase => match_cases,
    Comprehension => comprehensions,
    ExceptHandler => handlers,
    Arg => args,
    TypeParam => type_params,
}

/// Node ids that carry a source span.
pub trait Spanned: Copy {
    /// The node's span in `ast`.
    fn span_in(self, ast: &Ast) -> Span;
    /// Replace the node's span in `ast`.
    fn set_span_in(self, ast: &mut Ast, span: Span);
}

macro_rules! spanned {
    ($($id:ty => $spans:ident,)*) => {$(
        impl Spanned for $id {
            fn span_in(self, ast: &Ast) -> Span {
                ast.$spans[self.index()]
            }

            fn set_span_in(self, ast: &mut Ast, span: Span) {
                ast.$spans[self.index()] = span;
            }
        }
    )*};
}

spanned! {
    ExprId => expr_spans,
    StmtId => stmt_spans,
    PatternId => pattern_spans,
}

macro_rules! node_index {
    ($($id:ty => $node:ty, $field:ident;)*) => {$(
        impl Index<$id> for Ast {
            type Output = $node;

            fn index(&self, id: $id) -> &$node {
                &self.$field[id.index()]
            }
        }

        impl IndexMut<$id> for Ast {
            fn index_mut(&mut self, id: $id) -> &mut $node {
                &mut self.$field[id.index()]
            }
        }
    )*};
}

node_index! {
    ExprId => Expr, exprs;
    StmtId => Stmt, stmts;
    PatternId => Pattern, patterns;
    ArgumentsId => Arguments, arguments;
}

impl<T: ListItem> Index<List<T>> for Ast {
    type Output = [T];

    fn index(&self, list: List<T>) -> &[T] {
        T::arena(self).get(list)
    }
}

impl<T: ListItem> IndexMut<List<T>> for Ast {
    fn index_mut(&mut self, list: List<T>) -> &mut [T] {
        T::arena_mut(self).get_mut(list)
    }
}

impl Index<Name> for Ast {
    type Output = str;

    fn index(&self, name: Name) -> &str {
        self.names.text(name.index())
    }
}

impl Ast {
    /// Empty tree for `src`, the decoded source the spans will point into.
    ///
    /// The root starts as an empty `Module`; the parser replaces it with
    /// [`Ast::set_root`] once the start rule is complete.
    pub fn new(src: &str) -> Self {
        Self::with_lines(LineIndex::new(src))
    }

    pub(crate) fn with_lines(lines: LineIndex) -> Self {
        Self {
            root: Mod::Module { body: List::EMPTY },
            lines,
            exprs: Vec::new(),
            expr_spans: Vec::new(),
            stmts: Vec::new(),
            stmt_spans: Vec::new(),
            patterns: Vec::new(),
            pattern_spans: Vec::new(),
            arguments: Vec::new(),
            names: Interner::default(),
            consts: ConstPool::new(),
            lists: ListArenas::default(),
            type_comments: Vec::new(),
            type_ignores: Vec::new(),
        }
    }

    // ── building ────────────────────────────────────────────────────────────
    /// Reserves arena room for the parse of `tokens` tokens, so the busiest arenas rarely
    /// regrow (typical code has under 2/3 of an expression and 1/4 of a statement per token).
    pub fn reserve(&mut self, tokens: usize) {
        let exprs = tokens * 2 / 3;
        let stmts = tokens / 4;
        self.exprs.reserve(exprs);
        self.expr_spans.reserve(exprs);
        self.stmts.reserve(stmts);
        self.stmt_spans.reserve(stmts);
        self.lists.exprs.reserve(exprs / 2, 32);
        self.lists.stmts.reserve(stmts, 32);
        self.names.text.reserve(tokens);
        self.names.ends.reserve(tokens / 8);
    }

    /// Add an expression node.
    pub fn new_expr(&mut self, node: Expr, span: Span) -> ExprId {
        self.exprs.push(node);
        self.expr_spans.push(span);
        ExprId::from_index(self.exprs.len() - 1)
    }

    /// Add a statement node.
    pub fn new_stmt(&mut self, node: Stmt, span: Span) -> StmtId {
        self.stmts.push(node);
        self.stmt_spans.push(span);
        StmtId::from_index(self.stmts.len() - 1)
    }

    /// Add a pattern node.
    pub fn new_pattern(&mut self, node: Pattern, span: Span) -> PatternId {
        self.patterns.push(node);
        self.pattern_spans.push(span);
        PatternId::from_index(self.patterns.len() - 1)
    }

    /// Add a parameter list.
    pub fn new_arguments(&mut self, arguments: Arguments) -> ArgumentsId {
        self.arguments.push(arguments);
        ArgumentsId::from_index(self.arguments.len() - 1)
    }

    /// Attach the text of a `# type:` comment to `owner`.
    pub fn set_type_comment(&mut self, owner: TypeCommentOwner, text: &str) {
        self.type_comments.push((owner, text.into()));
    }

    /// Install the module's `# type: ignore` comments.
    pub fn set_type_ignores(&mut self, type_ignores: Vec<TypeIgnore>) {
        self.type_ignores = type_ignores;
    }

    /// Install the finished root.
    pub const fn set_root(&mut self, root: Mod) {
        self.root = root;
    }

    /// Intern an identifier (already NFKC-normalized) or dotted name.
    pub fn intern(&mut self, text: &str) -> Name {
        self.names.intern(text)
    }

    /// Open a list of `T`; push its items, then [`Ast::end`] it.
    ///
    /// Lists of different element types may be open at once. Lists of the
    /// same type must be ended innermost first.
    pub fn begin<T: ListItem>(&self) -> Mark<T> {
        T::arena(self).begin()
    }

    /// Append an item to the innermost open list of its type.
    pub fn push<T: ListItem>(&mut self, item: T) {
        T::arena_mut(self).push(item);
    }

    /// Close the list opened as `mark` and store it.
    pub fn end<T: ListItem>(&mut self, mark: Mark<T>) -> List<T> {
        T::arena_mut(self).end(mark)
    }

    /// Store a list given all at once.
    pub fn list<T: ListItem>(&mut self, items: &[T]) -> List<T> {
        T::arena_mut(self).alloc(items)
    }

    /// Save the arena sizes before a speculative parse.
    pub const fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            exprs: self.exprs.len(),
            stmts: self.stmts.len(),
            patterns: self.patterns.len(),
            arguments: self.arguments.len(),
            lists: self.lists.sizes(),
            type_comments: self.type_comments.len(),
        }
    }

    /// Forget every node, list and open list item added since `checkpoint`.
    ///
    /// Ids created after the checkpoint become invalid. Interned names and
    /// pooled constants stay; they are harmless if unused.
    pub fn rollback(&mut self, checkpoint: Checkpoint) {
        self.exprs.truncate(checkpoint.exprs);
        self.expr_spans.truncate(checkpoint.exprs);
        self.stmts.truncate(checkpoint.stmts);
        self.stmt_spans.truncate(checkpoint.stmts);
        self.patterns.truncate(checkpoint.patterns);
        self.pattern_spans.truncate(checkpoint.patterns);
        self.arguments.truncate(checkpoint.arguments);
        self.lists.rollback(checkpoint.lists);
        self.type_comments.truncate(checkpoint.type_comments);
    }

    /// Set the context of an assignment or deletion target, recursing like
    /// CPython's `_PyPegen_set_expr_context` into `Tuple`, `List` and `Starred`.
    pub fn set_context(&mut self, target: ExprId, context: ExprContext) {
        match &mut self[target] {
            Expr::Name { ctx, .. } | Expr::Attribute { ctx, .. } | Expr::Subscript { ctx, .. } => {
                *ctx = context;
            }
            Expr::Starred { value, ctx } => {
                *ctx = context;
                let value = *value;
                self.set_context(value, context);
            }
            Expr::List { elts, ctx } | Expr::Tuple { elts, ctx } => {
                *ctx = context;
                let elts = *elts;
                for index in 0..elts.len() {
                    let element = self[elts][index];
                    self.set_context(element, context);
                }
            }
            _ => {}
        }
    }

    /// Replace a node's span, e.g. to widen it over enclosing parentheses.
    pub fn set_span<N: Spanned>(&mut self, node: N, span: Span) {
        node.set_span_in(self, span);
    }

    /// Pool an integer below 2**64.
    pub fn const_int(&mut self, value: u64) -> ConstId {
        self.consts.int(value)
    }

    /// Pool the exact integer spelled by `digits` in `radix` (2, 8, 10 or 16).
    ///
    /// `digits` are the ASCII digits only: no prefix, no underscores.
    pub fn const_int_digits(&mut self, radix: u32, digits: &[u8]) -> ConstId {
        self.consts.int_digits(radix, digits)
    }

    /// Pool a float.
    pub fn const_float(&mut self, value: f64) -> ConstId {
        self.consts.float(value)
    }

    /// Pool an imaginary literal with imaginary part `imag`.
    pub fn const_complex(&mut self, imag: f64) -> ConstId {
        self.consts.complex(imag)
    }

    /// Pool a string value.
    pub fn const_str(&mut self, text: PyStr<'_>) -> ConstId {
        self.consts.str(text)
    }

    /// Pool a bytes value.
    pub fn const_bytes(&mut self, value: &[u8]) -> ConstId {
        self.consts.bytes(value)
    }

    // ── reading ─────────────────────────────────────────────────────────────

    /// The `type_comment` of `owner`, present only when parsed with type comments.
    pub fn type_comment(&self, owner: TypeCommentOwner) -> Option<&str> {
        self.type_comments
            .iter()
            .find(|(candidate, _)| *candidate == owner)
            .map(|(_, text)| &**text)
    }

    /// The module's `# type: ignore` comments, in source order.
    pub fn type_ignores(&self) -> &[TypeIgnore] {
        &self.type_ignores
    }

    /// The root node.
    pub const fn root(&self) -> Mod {
        self.root
    }

    /// Source span of an expression, statement or pattern.
    pub fn span<N: Spanned>(&self, node: N) -> Span {
        node.span_in(self)
    }

    /// The value of a pooled constant.
    pub fn constant(&self, id: ConstId) -> Constant<'_> {
        self.consts.get(id)
    }

    /// The id of `text` if it has been interned.
    pub fn lookup_name(&self, text: &str) -> Option<Name> {
        self.names.find(hash_text(text), text)
    }

    /// Line starts of the source, for offset → line lookups.
    pub const fn lines(&self) -> &LineIndex {
        &self.lines
    }

    /// 1-based line of a source offset.
    pub fn line(&self, offset: u32) -> u32 {
        self.lines.line(offset)
    }

    /// `(lineno, col_offset)` / `(end_lineno, end_col_offset)` of a span, columns in UTF-8 bytes like `ast`.
    pub fn positions(&self, span: Span) -> (Position, Position) {
        self.lines.byte_positions(span)
    }

    /// Number of expression nodes; expression ids index `0..expr_count()`.
    pub const fn expr_count(&self) -> usize {
        self.exprs.len()
    }

    /// Number of statement nodes; statement ids index `0..stmt_count()`.
    pub const fn stmt_count(&self) -> usize {
        self.stmts.len()
    }

    /// Number of pattern nodes; pattern ids index `0..pattern_count()`.
    pub const fn pattern_count(&self) -> usize {
        self.patterns.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build `a, *b = c` the way the parser does: parse as a load expression, then retarget.
    #[test]
    fn set_context_retargets_nested_targets_only() {
        let mut ast = Ast::new("a, *b = c\n");
        let a = ast.intern("a");
        let b = ast.intern("b");
        let c = ast.intern("c");
        let a = ast.new_expr(
            Expr::Name {
                id: a,
                ctx: ExprContext::Load,
            },
            Span::new(0, 1),
        );
        let b_name = ast.new_expr(
            Expr::Name {
                id: b,
                ctx: ExprContext::Load,
            },
            Span::new(4, 5),
        );
        let star = ast.new_expr(
            Expr::Starred {
                value: b_name,
                ctx: ExprContext::Load,
            },
            Span::new(3, 5),
        );
        let elts = ast.list(&[a, star]);
        let target = ast.new_expr(
            Expr::Tuple {
                elts,
                ctx: ExprContext::Load,
            },
            Span::new(0, 5),
        );
        let value = ast.new_expr(
            Expr::Name {
                id: c,
                ctx: ExprContext::Load,
            },
            Span::new(8, 9),
        );
        ast.set_context(target, ExprContext::Store);

        assert!(matches!(
            ast[target],
            Expr::Tuple {
                ctx: ExprContext::Store,
                ..
            }
        ));
        assert!(matches!(
            ast[a],
            Expr::Name {
                ctx: ExprContext::Store,
                ..
            }
        ));
        assert!(matches!(
            ast[star],
            Expr::Starred {
                ctx: ExprContext::Store,
                ..
            }
        ));
        assert!(matches!(
            ast[b_name],
            Expr::Name {
                ctx: ExprContext::Store,
                ..
            }
        ));
        assert!(matches!(
            ast[value],
            Expr::Name {
                ctx: ExprContext::Load,
                ..
            }
        ));
    }

    #[test]
    fn interning_is_stable_and_reversible() {
        let mut ast = Ast::new("");
        let x = ast.intern("x");
        let dotted = ast.intern("os.path");
        assert_eq!(ast.intern("x"), x);
        assert_ne!(x, dotted);
        assert_eq!(&ast[dotted], "os.path");
        assert_eq!(ast.lookup_name("x"), Some(x));
        assert_eq!(ast.lookup_name("y"), None);
    }

    #[test]
    fn positions_use_utf8_byte_columns() {
        let src = "s = 'é'\nt = 1\n";
        let ast = Ast::new(src);
        let (start, end) = ast.positions(Span::new(4, 8));
        assert_eq!(start, Position { line: 1, col: 4 });
        assert_eq!(end, Position { line: 1, col: 8 });
        assert_eq!(ast.line(9), 2);
    }

    #[test]
    fn rollback_discards_a_failed_alternative_mid_list() {
        let mut ast = Ast::new("");
        let outer = ast.begin::<ExprId>();
        let kept = ast.new_expr(
            Expr::Constant {
                value: ConstId::NONE,
                kind: ConstantKind::Plain,
            },
            Span::empty(0),
        );
        ast.push(kept);
        let checkpoint = ast.checkpoint();
        let _inner = ast.begin::<ExprId>();
        let doomed = ast.new_expr(
            Expr::Constant {
                value: ConstId::TRUE,
                kind: ConstantKind::Plain,
            },
            Span::empty(1),
        );
        ast.push(doomed);
        let _done = ast.list(&[doomed]);
        ast.rollback(checkpoint);
        let outer = ast.end(outer);
        assert_eq!(&ast[outer], &[kept]);
        assert_eq!(ast.expr_count(), 1);
    }

    #[test]
    fn interleaved_lists_of_different_types() {
        let mut ast = Ast::new("");
        let keys = ast.begin::<Option<ExprId>>();
        let values = ast.begin::<ExprId>();
        let one = ast.new_expr(
            Expr::Constant {
                value: ConstId::TRUE,
                kind: ConstantKind::Plain,
            },
            Span::empty(0),
        );
        ast.push(Some(one));
        ast.push(one);
        ast.push(None::<ExprId>);
        ast.push(one);
        let values = ast.end(values);
        let keys = ast.end(keys);
        assert_eq!(&ast[keys], &[Some(one), None]);
        assert_eq!(&ast[values], &[one, one]);
        assert_eq!(ast.root(), Mod::Module { body: List::EMPTY });
    }
}
