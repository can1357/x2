//! Shared scalar/list conversions; generated matches cover every frontend node.

use super::*;
use frontend::ast::*;
use frontend::token::Span;
use objects::string::Str;

/// A scalar or arena reference that can be converted to a Python AST field.
pub(super) trait ToValue: Copy {
    fn to_value(self, cx: &mut ToPy<'_>) -> PyResult<Value>;
}

/// Source arena, interpreter and grammar/optimization options for conversion.
pub(super) struct ToPy<'a> {
    pub(super) vm: &'a mut VmThread,
    pub(super) ast: &'a Ast,
    pub(super) feature_version: isize,
    /// `PyCF_OPTIMIZED_AST` at this optimization level; `None` for a plain AST.
    pub(super) optimize: Option<u8>,
}

impl ToPy<'_> {
    pub(super) fn node(&mut self, name: &'static str, span: Option<Span>) -> PyResult<Value> {
        self.vm.rt.check_native_stack(" while converting an AST")?;
        let required_version = match name {
            "AsyncFunctionDef" | "AsyncFor" | "AsyncWith" | "Await" => 5,
            "AnnAssign" => 6,
            "NamedExpr" => 8,
            "Match" | "MatchValue" | "MatchSingleton" | "MatchSequence" | "MatchMapping"
            | "MatchClass" | "MatchStar" | "MatchAs" | "MatchOr" => 10,
            "TryStar" => 11,
            "TypeAlias" | "TypeVar" | "ParamSpec" | "TypeVarTuple" => 12,
            "TemplateStr" | "Interpolation" => 14,
            _ => 0,
        };
        if self.feature_version >= 0 && self.feature_version < required_version {
            let description = match name {
                "AsyncFunctionDef" => "Async functions are",
                "AsyncFor" => "Async for loops are",
                "AsyncWith" => "Async with statements are",
                "Await" => "Await expressions are",
                "AnnAssign" => "Variable annotation syntax is",
                "NamedExpr" => "Assignment expressions are",
                "Match" | "MatchValue" | "MatchSingleton" | "MatchSequence" | "MatchMapping"
                | "MatchClass" | "MatchStar" | "MatchAs" | "MatchOr" => "Pattern matching is",
                "TryStar" => "Exception groups are",
                "TypeAlias" => "Type statement is",
                "TemplateStr" | "Interpolation" => "t-strings are",
                _ => "Type parameter lists are",
            };
            return Err(self.vm.rt.raise(
                Exc::SyntaxError,
                format!("{description} only supported in Python 3.{required_version} and greater"),
            ));
        }
        let ty = node_type(self.vm, name);
        let result = instance::new(&mut self.vm.rt, ty)?;
        if let Some(span) = span {
            let (start, end) = self.ast.positions(span);
            for (name, value) in [
                ("lineno", start.line),
                ("col_offset", start.col),
                ("end_lineno", end.line),
                ("end_col_offset", end.col),
            ] {
                let value = int::from_i64(&mut self.vm.rt, i64::from(value))?;
                self.set(result, name, value)?;
            }
        }
        Ok(result)
    }

    pub(super) fn set(&mut self, this: Value, name: &'static str, value: Value) -> PyResult<()> {
        let key = intern::intern_static(&mut self.vm.rt, name)?;
        let mapping = namespace(&mut self.vm.rt, this)?;
        dict::setitem(&mut self.vm.rt, mapping, key, value)
    }

    pub(super) fn store<T: ToValue>(
        &mut self,
        this: Value,
        name: &'static str,
        value: T,
    ) -> PyResult<()> {
        let value = value.to_value(self)?;
        if name == "posonlyargs"
            && self.feature_version >= 0
            && self.feature_version < 8
            && container::len(&mut self.vm.rt, value)? != 0
        {
            return Err(self.vm.rt.raise(
                Exc::SyntaxError,
                "Positional-only parameters are only supported in Python 3.8 and greater",
            ));
        }
        if name == "is_async"
            && value == Value::int(1).expect("ASDL integer flag")
            && (0..6).contains(&self.feature_version)
        {
            return Err(self.vm.rt.raise(
                Exc::SyntaxError,
                "Async comprehensions are only supported in Python 3.6 and greater",
            ));
        }
        // `except A, B:` (PEP 758): a handler type that is a tuple without its own parentheses
        // starts at its first element or ends at its last.
        if name == "type" && (0..14).contains(&self.feature_version) && self.bare_tuple(value)? {
            return Err(self.vm.rt.raise(
                Exc::SyntaxError,
                "except expressions without parentheses are only supported in Python 3.14 and greater",
            ));
        }
        if name == "default_value"
            && !value.is_none()
            && self.feature_version >= 0
            && self.feature_version < 13
        {
            return Err(self.vm.rt.raise(
                Exc::SyntaxError,
                "Type parameter defaults are only supported in Python 3.13 and greater",
            ));
        }
        self.set(this, name, value)
    }

    /// Whether `value` is a non-empty `Tuple` node sharing its start with its first element
    /// or its end with its last: a tuple written without parentheses.
    fn bare_tuple(&mut self, value: Value) -> PyResult<bool> {
        if self.vm.rt.type_of(value) != node_type(self.vm, "Tuple") {
            return Ok(false);
        }
        let rt = &mut self.vm.rt;
        let key = intern::intern_static(rt, "elts")?;
        let elts = attribute::getattr(rt, value, key)?;
        let Some(elts) = Gc::<list::List>::downcast(elts) else {
            return Ok(false);
        };
        let count = list::len(elts);
        let (Some(first), Some(last)) = (
            list::item_at(elts, 0),
            count
                .checked_sub(1)
                .and_then(|end| list::item_at(elts, end)),
        ) else {
            return Ok(false);
        };
        let mut same = |a: Value, b: Value, names: [&'static str; 2]| -> PyResult<bool> {
            for name in names {
                let key = intern::intern_static(rt, name)?;
                let left = attribute::getattr_opt(rt, a, key)?;
                let right = attribute::getattr_opt(rt, b, key)?;
                match (left, right) {
                    (Some(left), Some(right)) if objects::compare::eq(rt, left, right)? => {}
                    _ => return Ok(false),
                }
            }
            Ok(true)
        };
        Ok(same(value, first, ["lineno", "col_offset"])?
            || same(value, last, ["end_lineno", "end_col_offset"])?)
    }

    pub(super) fn none(&mut self, this: Value, name: &'static str) -> PyResult<()> {
        self.set(this, name, Value::NONE)
    }

    /// Stores `owner`'s `type_comment`: its text, or `None` without one.
    pub(super) fn type_comment(&mut self, this: Value, owner: TypeCommentOwner) -> PyResult<()> {
        let ast = self.ast;
        let value = match ast.type_comment(owner) {
            Some(text) => string::from_str(&mut self.vm.rt, text)?,
            None => Value::NONE,
        };
        self.set(this, "type_comment", value)
    }

    /// Stores `Module.type_ignores` as a list of `TypeIgnore(lineno, tag)` nodes.
    pub(super) fn type_ignores(&mut self, this: Value) -> PyResult<()> {
        let value = list::from_slice(&mut self.vm.rt, &[])?;
        let output = Gc::<list::List>::exact(value).expect("new list");
        let ast = self.ast;
        for ignore in ast.type_ignores() {
            let node = self.node("TypeIgnore", None)?;
            let line = int::from_i64(&mut self.vm.rt, i64::from(ignore.line))?;
            self.set(node, "lineno", line)?;
            let tag = string::from_str(&mut self.vm.rt, &ignore.tag)?;
            self.set(node, "tag", tag)?;
            list::append(&mut self.vm.rt, output, node)?;
        }
        self.set(this, "type_ignores", value)
    }

    pub(super) fn body(&mut self, this: Value, body: List<StmtId>) -> PyResult<()> {
        let ast = self.ast;
        let statements = &ast[body];
        let skip = usize::from(
            matches!(self.optimize, Some(2..))
                && statements.first().is_some_and(|&id| {
                    matches!(ast[id], Stmt::Expr { value } if matches!(ast[value],
                Expr::Constant { value, .. } if matches!(ast.constant(value), Constant::Str(_))))
                }),
        );
        let value = list::from_slice(&mut self.vm.rt, &[])?;
        let list = Gc::<list::List>::exact(value).expect("new list");
        for &statement in &statements[skip..] {
            let statement = statement.to_value(self)?;
            list::append(&mut self.vm.rt, list, statement)?;
        }
        if skip != 0 && statements.len() == 1 {
            let class = self.vm.rt.type_of(this);
            if class != node_type(self.vm, "Module") {
                // CPython (gh-137308) spans the `Pass` as the word `pass` written where the
                // docstring starts.
                let span = ast.span(statements[0]);
                let pass = self.node("Pass", Some(span))?;
                let (start, _) = ast.positions(span);
                let end_line = int::from_i64(&mut self.vm.rt, i64::from(start.line))?;
                self.set(pass, "end_lineno", end_line)?;
                let end_col = int::from_i64(&mut self.vm.rt, i64::from(start.col) + 4)?;
                self.set(pass, "end_col_offset", end_col)?;
                list::append(&mut self.vm.rt, list, pass)?;
            }
        }
        self.set(this, "body", value)
    }

    pub(super) fn singleton(&mut self, name: &'static str) -> PyResult<Value> {
        if name == "MatMult" && (0..5).contains(&self.feature_version) {
            return Err(self.vm.rt.raise(
                Exc::SyntaxError,
                "The '@' operator is only supported in Python 3.5 and greater",
            ));
        }
        singleton(self.vm, name)
    }

    /// Stores a `MatchValue`'s value, folded when optimizing ([`ToPy::pattern_value`]).
    pub(super) fn match_value(
        &mut self,
        this: Value,
        name: &'static str,
        value: ExprId,
    ) -> PyResult<()> {
        let value = self.pattern_value(value)?.0;
        self.set(this, name, value)
    }

    /// Stores a `MatchMapping`'s keys, each folded when optimizing ([`ToPy::pattern_value`]).
    pub(super) fn match_keys(
        &mut self,
        this: Value,
        name: &'static str,
        keys: List<ExprId>,
    ) -> PyResult<()> {
        let result = list::from_slice(&mut self.vm.rt, &[])?;
        let output = Gc::<list::List>::exact(result).expect("new list");
        let ast = self.ast;
        for &key in &ast[keys] {
            let key = self.pattern_value(key)?.0;
            list::append(&mut self.vm.rt, output, key)?;
        }
        self.set(this, name, result)
    }

    /// Converts a value expression of a match pattern; when optimizing, folds `-constant` and
    /// `left ± constant` (with `left` folded first) into one `Constant`, as CPython's
    /// `fold_const_match_patterns` does. Also returns the constant's value when the result
    /// is a `Constant`.
    fn pattern_value(&mut self, id: ExprId) -> PyResult<(Value, Option<Value>)> {
        let ast = self.ast;
        if self.optimize.is_none() {
            return Ok((id.to_value(self)?, None));
        }
        let folded = match ast[id] {
            Expr::Constant { value, .. } => {
                let node = id.to_value(self)?;
                return Ok((node, Some(value.to_value(self)?)));
            }
            Expr::UnaryOp {
                op: UnaryOp::USub,
                operand,
            } => {
                let Expr::Constant { value, .. } = ast[operand] else {
                    return Ok((id.to_value(self)?, None));
                };
                let operand = value.to_value(self)?;
                objects::number::unary_op(&mut self.vm.rt, objects::number::UnaryOp::Neg, operand)?
            }
            Expr::BinOp { left, op, right } if matches!(op, Operator::Add | Operator::Sub) => {
                let Expr::Constant {
                    value: right_constant,
                    ..
                } = ast[right]
                else {
                    return Ok((id.to_value(self)?, None));
                };
                let (left_node, left_value) = self.pattern_value(left)?;
                let Some(left_value) = left_value else {
                    let node = self.node("BinOp", Some(ast.span(id)))?;
                    self.set(node, "left", left_node)?;
                    self.store(node, "op", op)?;
                    self.store(node, "right", right)?;
                    return Ok((node, None));
                };
                let right_value = right_constant.to_value(self)?;
                let op = if matches!(op, Operator::Add) {
                    objects::number::BinOp::Add
                } else {
                    objects::number::BinOp::Sub
                };
                objects::number::binary_op(&mut self.vm.rt, op, left_value, right_value)?
            }
            _ => return Ok((id.to_value(self)?, None)),
        };
        let node = self.node("Constant", Some(ast.span(id)))?;
        self.set(node, "value", folded)?;
        self.none(node, "kind")?;
        Ok((node, Some(folded)))
    }
}

impl<T: ToValue> ToValue for Option<T> {
    fn to_value(self, cx: &mut ToPy<'_>) -> PyResult<Value> {
        self.map_or(Ok(Value::NONE), |value| value.to_value(cx))
    }
}

impl<T: ListItem + ToValue> ToValue for List<T> {
    fn to_value(self, cx: &mut ToPy<'_>) -> PyResult<Value> {
        let result = list::from_slice(&mut cx.vm.rt, &[])?;
        let output = Gc::<list::List>::exact(result).expect("new list");
        let ast = cx.ast;
        for &value in &ast[self] {
            let value = value.to_value(cx)?;
            list::append(&mut cx.vm.rt, output, value)?;
        }
        Ok(result)
    }
}

impl ToValue for Name {
    fn to_value(self, cx: &mut ToPy<'_>) -> PyResult<Value> {
        string::from_str(&mut cx.vm.rt, &cx.ast[self])
    }
}

impl ToValue for ArgumentsId {
    fn to_value(self, cx: &mut ToPy<'_>) -> PyResult<Value> {
        let arguments = cx.ast[self];
        arguments.to_value(cx)
    }
}

impl ToValue for ConstId {
    fn to_value(self, cx: &mut ToPy<'_>) -> PyResult<Value> {
        let rt = &mut cx.vm.rt;
        match cx.ast.constant(self) {
            Constant::None => Ok(Value::NONE),
            Constant::Bool(value) => Ok(Value::from_bool(value)),
            Constant::Ellipsis => Ok(Value::ELLIPSIS),
            Constant::Int(IntLiteral::Small(value)) => int::from_i128(rt, i128::from(value)),
            // From the limbs: a decimal round trip would be checked against
            // `sys.set_int_max_str_digits()`, which a binary or hex literal is not.
            Constant::Int(IntLiteral::Big(limbs)) => int::from_big(
                rt,
                num_bigint::BigInt::from_slice(num_bigint::Sign::Plus, limbs),
            ),
            Constant::Float(value) => Ok(Value::from_f64(value)),
            Constant::Complex(imag) => objects::complex::new(rt, 0.0, imag),
            Constant::Str(value) => {
                let points: Vec<u32> = value.code_points().collect();
                string::from_code_points(rt, &points)
            }
            Constant::Bytes(value) => objects::bytes::from_bytes(rt, value),
        }
    }
}

impl ToValue for bool {
    fn to_value(self, _: &mut ToPy<'_>) -> PyResult<Value> {
        Ok(Value::int(i64::from(self)).expect("ASDL integer flag"))
    }
}

impl ToValue for u32 {
    fn to_value(self, cx: &mut ToPy<'_>) -> PyResult<Value> {
        int::from_i64(&mut cx.vm.rt, i64::from(self))
    }
}

impl ToValue for Conversion {
    fn to_value(self, _: &mut ToPy<'_>) -> PyResult<Value> {
        Ok(Value::int(i64::from(self.code())).expect("conversion character"))
    }
}

impl ToValue for ConstantKind {
    fn to_value(self, cx: &mut ToPy<'_>) -> PyResult<Value> {
        match self {
            Self::Plain => Ok(Value::NONE),
            Self::U => intern::intern_static(&mut cx.vm.rt, "u"),
        }
    }
}

impl ToValue for Singleton {
    fn to_value(self, _: &mut ToPy<'_>) -> PyResult<Value> {
        Ok(match self {
            Self::None => Value::NONE,
            Self::True => Value::TRUE,
            Self::False => Value::FALSE,
        })
    }
}

/// A Python field that can be represented in the frontend arena.
pub(super) trait FromValue: Sized {
    const NONE_ERROR: Option<&'static str> = None;
    const IS_LIST: bool = false;
    const REQUIRED: bool = false;
    fn from_value(cx: &mut FromPy<'_>, object: Value) -> PyResult<Self>;
}

/// Arena builder and normalized byte positions for node-object compilation.
pub(super) struct FromPy<'a> {
    pub(super) vm: &'a mut VmThread,
    pub(super) ast: Ast,
    starts: Vec<usize>,
}

impl FromPy<'_> {
    pub(super) fn kind(&mut self, object: Value, expected: &str) -> PyResult<&'static str> {
        self.vm.rt.check_native_stack(" while converting an AST")?;
        let ty = self.vm.rt.type_of(object);
        for (i, node) in NODES.iter().enumerate().rev() {
            let base = self.vm.registered_type(&AST_TYPES[i]).expect("AST class");
            if mro::is_subtype(ty, base) {
                return Ok(node.name);
            }
        }
        self.unexpected(object, expected)
    }

    pub(super) fn require_kind(&mut self, object: Value, name: &str) -> PyResult<()> {
        if self.kind(object, name)? != name {
            return self.unexpected(object, name);
        }
        Ok(())
    }

    pub(super) fn unexpected<T>(&mut self, object: Value, expected: &str) -> PyResult<T> {
        let rendered = repr::repr(&mut self.vm.rt, object)?;
        let rendered = Gc::<Str>::downcast(rendered).expect("repr");
        Err(self.vm.rt.raise(
            Exc::TypeError,
            format!("expected some sort of {expected}, but got {}", *rendered),
        ))
    }

    pub(super) fn field<T: FromValue>(
        &mut self,
        object: Value,
        class: &str,
        name: &'static str,
    ) -> PyResult<T> {
        self.vm.rt.check_native_stack(" while converting an AST")?;
        let key = intern::intern_static(&mut self.vm.rt, name)?;
        let value = attribute::getattr_opt(&mut self.vm.rt, object, key)?.ok_or_else(|| {
            self.vm.rt.raise(
                Exc::TypeError,
                format!("required field \"{name}\" missing from {class}"),
            )
        })?;
        if T::IS_LIST && Gc::<list::List>::downcast(value).is_none() {
            return Err(self.vm.rt.raise(
                Exc::TypeError,
                format!(
                    "{class} field \"{name}\" must be a list, not a {}",
                    self.vm.rt.type_name(value)
                ),
            ));
        }
        if T::REQUIRED && value.is_none() {
            return Err(self.vm.rt.raise(
                Exc::ValueError,
                format!("field '{name}' is required for {class}"),
            ));
        }
        T::from_value(self, value)
    }

    pub(super) fn span(&mut self, object: Value, class: &str) -> PyResult<Span> {
        let line: u32 = self.field(object, class, "lineno")?;
        let column: u32 = self.field(object, class, "col_offset")?;
        let end_line: Option<u32> = self.field(object, class, "end_lineno")?;
        let end_column: Option<u32> = self.field(object, class, "end_col_offset")?;
        // CPython's `VALIDATE_POSITIONS`, on the signed values.
        let (line, column) = (line as i32, column as i32);
        let end_line = end_line.map_or(line, |value| value as i32);
        let end_column = end_column.map_or(column, |value| value as i32);
        if line > end_line {
            return Err(self.vm.rt.raise(
                Exc::ValueError,
                format!("AST node line range ({line}, {end_line}) is not valid"),
            ));
        }
        if (line < 0 && end_line != line) || (column < 0 && column != end_column) {
            return Err(self.vm.rt.raise(
                Exc::ValueError,
                format!(
                    "AST node column range ({column}, {end_column}) for line range ({line}, {end_line}) is not valid"
                ),
            ));
        }
        if line == end_line && column > end_column {
            return Err(self.vm.rt.raise(
                Exc::ValueError,
                format!("line {line}, column {column}-{end_column} is not a valid range"),
            ));
        }
        // CPython compiles the negative positions that pass (gh-130775: a negative column is
        // no column, a negative line is kept); byte spans cannot hold them, so they become
        // line or column 0.
        let clamp = |value: i32| u32::try_from(value).unwrap_or(0);
        let (line, column, end_line, end_column) = (
            clamp(line),
            clamp(column),
            clamp(end_line),
            clamp(end_column),
        );
        let offset = |line: u32, col: u32| {
            self.starts
                .get(line.saturating_sub(1) as usize)
                .copied()
                .unwrap_or(0)
                + col as usize
        };
        Ok(Span::new(
            offset(line, column) as u32,
            offset(end_line, end_column) as u32,
        ))
    }

    pub(super) fn type_ignores(&mut self, object: Value) -> PyResult<()> {
        let key = intern::intern_static(&mut self.vm.rt, "type_ignores")?;
        let value = attribute::getattr_opt(&mut self.vm.rt, object, key)?.ok_or_else(|| {
            self.vm.rt.raise(
                Exc::TypeError,
                "required field \"type_ignores\" missing from Module",
            )
        })?;
        let values = Gc::<list::List>::downcast(value).ok_or_else(|| {
            self.vm.rt.raise(
                Exc::TypeError,
                "Module field \"type_ignores\" must be a list",
            )
        })?;
        for i in 0..list::len(values) {
            let node = list::item_at(values, i).ok_or_else(|| {
                self.vm
                    .rt
                    .raise(Exc::RuntimeError, "AST list changed during conversion")
            })?;
            self.require_kind(node, "TypeIgnore")?;
            let _: u32 = self.field(node, "TypeIgnore", "lineno")?;
            let key = intern::intern_static(&mut self.vm.rt, "tag")?;
            let tag = attribute::getattr_opt(&mut self.vm.rt, node, key)?.ok_or_else(|| {
                self.vm.rt.raise(
                    Exc::TypeError,
                    "required field \"tag\" missing from TypeIgnore",
                )
            })?;
            if Gc::<Str>::downcast(tag).is_none() {
                return Err(self
                    .vm
                    .rt
                    .raise(Exc::TypeError, "AST string must be of type str"));
            }
        }
        Ok(())
    }

    pub(super) fn constant_expr(&mut self, object: Value, span: Span) -> PyResult<ExprId> {
        let value_key = intern::intern_static(&mut self.vm.rt, "value")?;
        let value =
            attribute::getattr_opt(&mut self.vm.rt, object, value_key)?.ok_or_else(|| {
                self.vm.rt.raise(
                    Exc::TypeError,
                    "required field \"value\" missing from Constant",
                )
            })?;
        let kind: ConstantKind = self.field(object, "Constant", "kind")?;
        self.constant_value_expr(value, kind, span)
    }

    fn constant_value_expr(
        &mut self,
        value: Value,
        kind: ConstantKind,
        span: Span,
    ) -> PyResult<ExprId> {
        self.vm
            .rt
            .check_native_stack(" while converting an AST constant")?;
        if let Some(tuple) = Gc::<tuple::Tuple>::exact(value) {
            let mark = self.ast.begin::<ExprId>();
            for i in 0..tuple::len(tuple) {
                let item = tuple::item(tuple, i);
                let expression = self.constant_value_expr(item, ConstantKind::Plain, span)?;
                self.ast.push(expression);
            }
            let elts = self.ast.end(mark);
            return Ok(self.ast.new_expr(
                Expr::Tuple {
                    elts,
                    ctx: ExprContext::Load,
                },
                span,
            ));
        }
        if (value.is_int() || value.is_bigint()) && int::is_negative(value) {
            let text = int::repr(&mut self.vm.rt, value)?;
            let text = Gc::<Str>::downcast(text).expect("integer repr").to_string();
            let constant = self.ast.const_int_digits(10, &text.as_bytes()[1..]);
            let operand = self.ast.new_expr(
                Expr::Constant {
                    value: constant,
                    kind,
                },
                span,
            );
            return Ok(self.ast.new_expr(
                Expr::UnaryOp {
                    op: UnaryOp::USub,
                    operand,
                },
                span,
            ));
        }
        if self.vm.rt.is_exact(value, BuiltinType::Complex) {
            let (real, imag) = objects::complex::parts(&self.vm.rt, value).expect("complex");
            if (real == 0.0 && real.is_sign_negative())
                || (real != 0.0 && imag == 0.0 && imag.is_sign_negative())
            {
                return Err(self.vm.rt.raise(
                    Exc::ValueError,
                    "the frontend cannot preserve signed zero in this complex AST constant",
                ));
            }
            if real != 0.0 || real.is_sign_negative() {
                let left = self.ast.const_float(real);
                let right = self.ast.const_complex(imag);
                let left = self
                    .ast
                    .new_expr(Expr::Constant { value: left, kind }, span);
                let right = self
                    .ast
                    .new_expr(Expr::Constant { value: right, kind }, span);
                return Ok(self.ast.new_expr(
                    Expr::BinOp {
                        left,
                        op: Operator::Add,
                        right,
                    },
                    span,
                ));
            }
        }
        let value = ConstId::from_value(self, value)?;
        Ok(self.ast.new_expr(Expr::Constant { value, kind }, span))
    }
}

impl<T: FromValue> FromValue for Option<T> {
    fn from_value(cx: &mut FromPy<'_>, object: Value) -> PyResult<Self> {
        if object.is_none() {
            Ok(None)
        } else {
            T::from_value(cx, object).map(Some)
        }
    }
}

impl<T: ListItem + FromValue> FromValue for List<T> {
    const IS_LIST: bool = true;

    fn from_value(cx: &mut FromPy<'_>, object: Value) -> PyResult<Self> {
        let values = Gc::<list::List>::downcast(object).ok_or_else(|| {
            cx.vm.rt.raise(
                Exc::TypeError,
                format!(
                    "AST field must be a list, not {}",
                    cx.vm.rt.type_name(object)
                ),
            )
        })?;
        let mark = cx.ast.begin::<T>();
        let count = list::len(values);
        for i in 0..count {
            let value = list::item_at(values, i).ok_or_else(|| {
                cx.vm
                    .rt
                    .raise(Exc::RuntimeError, "AST list changed during conversion")
            })?;
            if value.is_none()
                && let Some(message) = T::NONE_ERROR
            {
                return Err(cx.vm.rt.raise(Exc::ValueError, message));
            }
            let value = T::from_value(cx, value)?;
            cx.ast.push(value);
        }
        Ok(cx.ast.end(mark))
    }
}

impl FromValue for Name {
    const REQUIRED: bool = true;

    fn from_value(cx: &mut FromPy<'_>, object: Value) -> PyResult<Self> {
        let value = Gc::<Str>::downcast(object).ok_or_else(|| {
            cx.vm
                .rt
                .raise(Exc::TypeError, "AST identifier must be of type str")
        })?;
        if string::code_points(value).any(|point| (0xd800..=0xdfff).contains(&point)) {
            return Err(cx.vm.rt.raise(
                Exc::ValueError,
                "the frontend cannot represent surrogates in AST identifiers",
            ));
        }
        let text = value.to_string();
        Ok(cx.ast.intern(&text))
    }
}

impl FromValue for ArgumentsId {
    const REQUIRED: bool = true;

    fn from_value(cx: &mut FromPy<'_>, object: Value) -> PyResult<Self> {
        let arguments = Arguments::from_value(cx, object)?;
        Ok(cx.ast.new_arguments(arguments))
    }
}

impl FromValue for u32 {
    fn from_value(cx: &mut FromPy<'_>, object: Value) -> PyResult<Self> {
        if !cx.vm.rt.has_type_flags(object, TypeFlags::INT_SUBCLASS)
            && !object.is_int_or_bool()
            && !object.is_bigint()
        {
            let rendered = repr::repr(&mut cx.vm.rt, object)?;
            let rendered = Gc::<Str>::downcast(rendered).expect("repr");
            return Err(cx.vm.rt.raise(
                Exc::ValueError,
                format!("invalid integer value: {}", *rendered),
            ));
        }
        let value = number::index(&mut cx.vm.rt, object)?;
        let value = int::to_i64(value)
            .filter(|&value| i32::try_from(value).is_ok())
            .ok_or_else(|| {
                cx.vm.rt.raise(
                    Exc::OverflowError,
                    "Python int too large to convert to C int",
                )
            })?;
        Ok(value as Self)
    }
}

impl FromValue for bool {
    fn from_value(cx: &mut FromPy<'_>, object: Value) -> PyResult<Self> {
        let value = u32::from_value(cx, object)?;
        Ok(value != 0)
    }
}

impl FromValue for Conversion {
    fn from_value(cx: &mut FromPy<'_>, object: Value) -> PyResult<Self> {
        let value = u32::from_value(cx, object)? as i32;
        match value {
            -1 => Ok(Self::None),
            115 => Ok(Self::Str),
            114 => Ok(Self::Repr),
            97 => Ok(Self::Ascii),
            _ => Err(cx
                .vm
                .rt
                .raise(Exc::SystemError, "unknown conversion character")),
        }
    }
}

impl FromValue for ConstantKind {
    fn from_value(cx: &mut FromPy<'_>, object: Value) -> PyResult<Self> {
        if object.is_none() {
            return Ok(Self::Plain);
        }
        let value = Gc::<Str>::downcast(object).ok_or_else(|| {
            cx.vm
                .rt
                .raise(Exc::TypeError, "AST string must be of type str")
        })?;
        Ok(if string::code_points(value).eq([u32::from('u')]) {
            Self::U
        } else {
            Self::Plain
        })
    }
}

impl FromValue for Singleton {
    fn from_value(cx: &mut FromPy<'_>, object: Value) -> PyResult<Self> {
        if object == Value::NONE {
            Ok(Self::None)
        } else if object == Value::TRUE {
            Ok(Self::True)
        } else if object == Value::FALSE {
            Ok(Self::False)
        } else {
            Err(cx.vm.rt.raise(
                Exc::ValueError,
                "MatchSingleton can only contain True, False and None",
            ))
        }
    }
}

impl FromValue for ConstId {
    fn from_value(cx: &mut FromPy<'_>, object: Value) -> PyResult<Self> {
        if object.is_none() {
            return Ok(Self::NONE);
        }
        if object == Value::TRUE {
            return Ok(Self::TRUE);
        }
        if object == Value::FALSE {
            return Ok(Self::FALSE);
        }
        if object == Value::ELLIPSIS {
            return Ok(Self::ELLIPSIS);
        }
        if object.is_int() || object.is_bigint() {
            let text = int::repr(&mut cx.vm.rt, object)?;
            let text = Gc::<Str>::downcast(text).expect("integer repr").to_string();
            return Ok(cx.ast.const_int_digits(10, text.as_bytes()));
        }
        if object.is_float() {
            return Ok(cx.ast.const_float(object.as_f64()));
        }
        if cx.vm.rt.is_exact(object, BuiltinType::Complex) {
            let (_, imag) = objects::complex::parts(&cx.vm.rt, object).expect("complex");
            return Ok(cx.ast.const_complex(imag));
        }
        if let Some(value) = Gc::<Str>::exact(object) {
            let mut text = PyString::new();
            for point in string::code_points(value) {
                text.push_code_point(point);
            }
            return Ok(cx.ast.const_str(text.as_py_str()));
        }
        if cx.vm.rt.is_exact(object, BuiltinType::Bytes) {
            let bytes = objects::bytes::as_vec(object).expect("bytes contents");
            return Ok(cx.ast.const_bytes(&bytes));
        }
        if cx.vm.rt.is_exact(object, BuiltinType::FrozenSet) {
            // CPython's `validate_constant` names the first element of a type a constant
            // cannot hold, at any depth.
            if let Some(invalid) = invalid_constant_item(cx.vm, object) {
                return Err(cx.vm.rt.raise(
                    Exc::TypeError,
                    format!(
                        "got an invalid type in Constant: {}",
                        cx.vm.rt.type_name(invalid)
                    ),
                ));
            }
            return Err(cx.vm.rt.raise(
                Exc::ValueError,
                "the frontend cannot represent frozenset AST constants",
            ));
        }
        Err(cx.vm.rt.raise(
            Exc::TypeError,
            format!(
                "got an invalid type in Constant: {}",
                cx.vm.rt.type_name(object)
            ),
        ))
    }
}

/// The first item, at any depth of the tuples and frozensets in `value`, whose type an AST
/// constant cannot hold (CPython's `validate_constant`).
fn invalid_constant_item(vm: &VmThread, value: Value) -> Option<Value> {
    let rt = &vm.rt;
    let scalar = value.is_none()
        || value == Value::ELLIPSIS
        || value.is_int()
        || value.is_bigint()
        || value.is_float()
        || value == Value::TRUE
        || value == Value::FALSE
        || rt.is_exact(value, BuiltinType::Complex)
        || rt.is_exact(value, BuiltinType::Str)
        || rt.is_exact(value, BuiltinType::Bytes);
    if scalar {
        return None;
    }
    if let Some(items) = Gc::<tuple::Tuple>::exact(value) {
        return (0..tuple::len(items))
            .find_map(|i| invalid_constant_item(vm, tuple::item(items, i)));
    }
    if rt.is_exact(value, BuiltinType::FrozenSet) {
        let mut cursor = 0;
        while let Some((item, _)) = objects::set::next_entry(value, &mut cursor) {
            if let Some(invalid) = invalid_constant_item(vm, item) {
                return Some(invalid);
            }
        }
        return None;
    }
    Some(value)
}

fn coordinate(vm: &mut VmThread, node: Value, name: &'static str) -> PyResult<Option<usize>> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    let value = attribute::getattr_opt(&mut vm.rt, node, key)?;
    Ok(value
        .and_then(int::to_i64)
        .filter(|value| *value >= 0)
        .map(|value| value as usize))
}

fn measure(
    vm: &mut VmThread,
    object: Value,
    widths: &mut Vec<usize>,
    seen: &mut std::collections::HashSet<u64>,
) -> PyResult<()> {
    vm.rt.check_native_stack(" while reading AST positions")?;
    if !seen.insert(object.to_bits()) {
        return Ok(());
    }
    if !is_ast(vm, object) {
        return Ok(());
    }
    for (line_name, col_name) in [("lineno", "col_offset"), ("end_lineno", "end_col_offset")] {
        if let (Some(line), Some(col)) = (
            coordinate(vm, object, line_name)?,
            coordinate(vm, object, col_name)?,
        ) && line > 0
        {
            widths
                .try_reserve(line.saturating_sub(widths.len()))
                .map_err(|_| vm.rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
            widths.resize(widths.len().max(line), 0);
            widths[line - 1] = widths[line - 1].max(col);
        }
    }
    let class = vm.rt.type_of(object).value(&vm.rt);
    let fields = names(&mut vm.rt, class, "_fields")?;
    let count = container::len(&mut vm.rt, fields)?;
    for i in 0..count {
        let key = container::getitem(
            &mut vm.rt,
            fields,
            Value::int(i as i64).expect("field index"),
        )?;
        if let Some(value) = attribute::getattr_opt(&mut vm.rt, object, key)? {
            if let Some(list) = Gc::<list::List>::downcast(value) {
                for i in 0..list::len(list) {
                    if let Some(item) = list::item_at(list, i) {
                        measure(vm, item, widths, seen)?;
                    }
                }
            } else {
                measure(vm, value, widths, seen)?;
            }
        }
    }
    Ok(())
}

pub(super) fn arena(vm: &mut VmThread, object: Value, mode: Mode) -> PyResult<Ast> {
    let root = match mode {
        Mode::Module => "Module",
        Mode::Interactive => "Interactive",
        Mode::Expression => "Expression",
        Mode::FunctionType => "FunctionType",
    };
    let expected = node_type(vm, root);
    if !mro::is_subtype(vm.rt.type_of(object), expected) {
        let got = vm.rt.type_of(object).name.get();
        let got = Gc::<Str>::downcast(got).expect("type name");
        return Err(vm.rt.raise(
            Exc::TypeError,
            format!("expected {root} node, got {}", *got),
        ));
    }
    let mut widths = Vec::new();
    measure(
        vm,
        object,
        &mut widths,
        &mut std::collections::HashSet::new(),
    )?;
    let mut starts = Vec::with_capacity(widths.len());
    let mut source = String::new();
    for &width in &widths {
        starts.push(source.len());
        let end = source
            .len()
            .checked_add(width)
            .filter(|&end| u32::try_from(end).is_ok())
            .ok_or_else(|| vm.rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
        source
            .try_reserve(end - source.len() + 1)
            .map_err(|_| vm.rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
        source.extend(std::iter::repeat_n(' ', end - source.len()));
        source.push('\n');
    }
    let ast = Ast::new(&source);
    let mut cx = FromPy { vm, ast, starts };
    let root = Mod::from_value(&mut cx, object)?;
    cx.ast.set_root(root);
    super::validate::validate(&mut cx.vm.rt, &cx.ast)?;
    Ok(cx.ast)
}
