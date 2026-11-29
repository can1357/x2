//! Statements and declarations, including the `TypeScript` declarations that are
//! erased (`interface`, `type`, `declare`, overload signatures) or lowered
//! (`enum`, `namespace`, parameter properties, `import x = …`).

use super::expr::{expr_to_pattern, ident_expr};
use super::{BumpVec, node, Context, Label, PResult, Parser};
use crate::ast::*;
use crate::token::{Span, TokenKind};
use crate::{CompileError, Mode};

/// What a statement-list item starts with, decided by looking ahead.
#[derive(Clone, Copy)]
enum Item {
    Function,
    Class,
    AbstractClass,
    ConstEnum,
    Enum,
    Let,
    Const,
    Using,
    AwaitUsing,
    Import,
    Export,
    Interface,
    TypeAlias,
    Declare,
    Namespace,
    AmbientModule,
    Statement,
}

/// The parts shared by class declarations and class expressions.
struct ClassParts<'a> {
    name: Option<&'a str>,
    super_class: Option<&'a Expr<'a>>,
    members: &'a [ClassMember<'a>],
    span: Span,
}

/// A modifier keyword in front of a class member.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Modifier {
    Static,
    Abstract,
    Declare,
    Accessor,
    /// `public`, `private`, `protected`, `readonly`, `override`.
    Erased,
}

/// Whether `kind` can follow `declare` in an ambient declaration.
fn is_declarable(kind: &TokenKind) -> bool {
    match kind {
        TokenKind::Var | TokenKind::Const | TokenKind::Enum | TokenKind::Function | TokenKind::Class => true,
        TokenKind::Ident(name) => matches!(
            &**name,
            "let" | "async" | "abstract" | "interface" | "type" | "namespace" | "module" | "global"
        ),
        _ => false,
    }
}

/// Whether `kind` can start a class member name (after a modifier).
const fn is_class_member_start(kind: &TokenKind) -> bool {
    kind.identifier_name().is_some()
        || matches!(
            kind,
            TokenKind::Str(_)
                | TokenKind::Int(_)
                | TokenKind::Float(_)
                | TokenKind::BigInt(_)
                | TokenKind::LBracket
                | TokenKind::PrivateIdent(_)
                | TokenKind::Star
        )
}

/// Whether `key` names the constructor.
fn is_constructor_key(key: &PropKey<'_>) -> bool {
    matches!(key, PropKey::Ident(name) | PropKey::Str(name) if &**name == "constructor")
}

impl<'a> Parser<'a> {
    // ── Statement lists ─────────────────────────────────────────────────────

    /// A `StatementListItem`; `None` when the item was erased (a type declaration,
    /// an overload signature, a `declare` declaration, a type-only import or
    /// export, a non-instantiated namespace).
    pub(super) fn parse_stmt_list_item(&mut self) -> PResult<Option<Stmt<'a>>> {
        let start = self.span();
        match self.classify_item() {
            Item::Function => self.parse_function_decl(),
            Item::Class => self.parse_class_decl(start).map(Some),
            Item::AbstractClass => {
                self.typescript_only("abstract classes")?;
                self.advance();
                self.parse_class_decl(start).map(Some)
            }
            Item::ConstEnum => {
                self.advance();
                self.parse_enum(start, true).map(Some)
            }
            Item::Enum => self.parse_enum(start, false).map(Some),
            Item::Let => self.parse_var_statement(VarKind::Let).map(Some),
            Item::Const => self.parse_var_statement(VarKind::Const).map(Some),
            Item::Using => self.parse_using_statement(VarKind::Using).map(Some),
            Item::AwaitUsing => self.parse_using_statement(VarKind::AwaitUsing).map(Some),
            Item::Import => self.parse_import(),
            Item::Export => self.parse_export(),
            Item::Interface => self.skip_interface().map(|()| None),
            Item::TypeAlias => self.skip_type_alias().map(|()| None),
            Item::Declare => self.parse_declare().map(|_| None),
            Item::Namespace => self.parse_namespace(),
            Item::AmbientModule => {
                let saved = std::mem::replace(&mut self.ambient, true);
                let result = self.parse_ambient_module();
                self.ambient = saved;
                result.map(|()| None)
            }
            Item::Statement => self.parse_statement().map(Some),
        }
    }

    fn classify_item(&self) -> Item {
        let same_line = !self.nth_newline(1);
        let next = self.peek_nth(1);
        match self.peek() {
            TokenKind::Function => Item::Function,
            TokenKind::Class => Item::Class,
            TokenKind::Const if next == &TokenKind::Enum => Item::ConstEnum,
            TokenKind::Const => Item::Const,
            TokenKind::Enum => Item::Enum,
            TokenKind::Import if !matches!(next, TokenKind::LParen | TokenKind::Dot) => Item::Import,
            TokenKind::Export => Item::Export,
            TokenKind::Await if self.await_using_starts_declaration(false) => Item::AwaitUsing,
            TokenKind::Ident(name) => match &**name {
                "let" if self.let_starts_declaration() => Item::Let,
                "using" if self.using_starts_declaration(0, false) => Item::Using,
                "async" if same_line && next == &TokenKind::Function => Item::Function,
                "interface" if same_line && matches!(next, TokenKind::Ident(_)) => Item::Interface,
                "type" if same_line && matches!(next, TokenKind::Ident(_)) => Item::TypeAlias,
                "declare" if same_line && is_declarable(next) => Item::Declare,
                "abstract" if same_line && next == &TokenKind::Class => Item::AbstractClass,
                "namespace" | "module" if same_line && matches!(next, TokenKind::Ident(_)) => {
                    Item::Namespace
                }
                "module" if same_line && matches!(next, TokenKind::Str(_)) => Item::AmbientModule,
                _ => Item::Statement,
            },
            _ => Item::Statement,
        }
    }

    /// Whether the `let` at the current token starts a declaration.
    fn let_starts_declaration(&self) -> bool {
        matches!(
            self.peek_nth(1),
            TokenKind::Ident(_)
                | TokenKind::LBracket
                | TokenKind::LBrace
                | TokenKind::Await
                | TokenKind::Yield
        )
    }

    /// Whether the `using` at `offset` tokens ahead starts a `using` declaration: a
    /// binding identifier follows on the same line. In a `for` head (`for_head`),
    /// `using of` starts one only before `=` (`for (using of = r;;)`), so that
    /// `for (using of xs)` keeps iterating into the variable `using`.
    fn using_starts_declaration(&self, offset: usize, for_head: bool) -> bool {
        if !self.peek_nth(offset).is_ident_named("using") || self.nth_newline(offset + 1) {
            return false;
        }
        match self.peek_nth(offset + 1) {
            TokenKind::Ident(name) if for_head && &**name == "of" => {
                self.peek_nth(offset + 2) == &TokenKind::Eq
            }
            TokenKind::Ident(_) | TokenKind::Await | TokenKind::Yield => true,
            _ => false,
        }
    }

    /// Whether the `await` at the current token starts an `await using` declaration
    /// (async code only; `await` and `using` on one line).
    fn await_using_starts_declaration(&self, for_head: bool) -> bool {
        self.in_async
            && self.at(&TokenKind::Await)
            && !self.nth_newline(1)
            && self.using_starts_declaration(1, for_head)
    }

    /// `{ statements }`: a block or function body.
    pub(super) fn parse_block_body(&mut self) -> PResult<&'a [Stmt<'a>]> {
        self.expect(&TokenKind::LBrace)?;
        let saved = std::mem::replace(&mut self.using_allowed, true);
        let body = self.parse_block_items();
        self.using_allowed = saved;
        body
    }

    /// The statements of a block through its `}`.
    fn parse_block_items(&mut self) -> PResult<&'a [Stmt<'a>]> {
        let refs_start = self.value_refs.len();
        let mut body = BumpVec::new_in(self.arena);
        while !self.at(&TokenKind::RBrace) {
            if self.at(&TokenKind::Eof) {
                return Err(self.error_here("expected `}`, found end of input"));
            }
            if let Some(stmt) = self.parse_stmt_list_item()? {
                body.push(stmt);
            }
        }
        self.advance();
        self.elide_unused_import_aliases(&mut body, refs_start);
        Ok(body.into_bump_slice())
    }

    /// Drops `import A = N.B;` aliases of `body` that no value position since
    /// `refs_start` mentions (like `tsc`, which treats them as type-only).
    pub(super) fn elide_unused_import_aliases(&self, body: &mut BumpVec<'a, Stmt<'a>>, refs_start: usize) {
        if self.import_aliases.is_empty() {
            return;
        }
        let refs = &self.value_refs[refs_start..];
        body.retain(|stmt| {
            let Stmt::VarDecl { decls, span, .. } = stmt else {
                return true;
            };
            if !self.import_aliases.contains(&span.start) {
                return true;
            }
            let Some(Pattern::Ident(name, _)) = decls.first().map(|decl| &decl.pat) else {
                return true;
            };
            refs.iter().any(|&index| matches!(self.tokens[index].kind,
                TokenKind::Ident(read) | TokenKind::JsxName(read) if read == *name))
        });
    }

    // ── Statements ──────────────────────────────────────────────────────────

    /// A `Statement` (the body of `if`, loops and labels: no declarations).
    pub(super) fn parse_statement(&mut self) -> PResult<Stmt<'a>> {
        let start = self.span();
        match self.peek() {
            TokenKind::LBrace => {
                let body = self.parse_block_body()?;
                Ok(Stmt::Block(body, self.finish(start)))
            }
            TokenKind::Var => self.parse_var_statement(VarKind::Var),
            TokenKind::Semi => {
                self.advance();
                Ok(Stmt::Empty(start))
            }
            TokenKind::If => self.parse_if(),
            TokenKind::For => self.parse_for(),
            TokenKind::While => {
                self.advance();
                let test = self.parse_paren_expr()?;
                let body = self.parse_loop_body()?;
                Ok(Stmt::While {
                    test,
                    body: node(self.arena, body),
                    span: self.finish(start),
                })
            }
            TokenKind::Do => {
                self.advance();
                let body = self.parse_loop_body()?;
                self.expect(&TokenKind::While)?;
                let test = self.parse_paren_expr()?;
                self.eat(&TokenKind::Semi);
                Ok(Stmt::DoWhile {
                    body: node(self.arena, body),
                    test,
                    span: self.finish(start),
                })
            }
            TokenKind::Break | TokenKind::Continue => self.parse_break_continue(),
            TokenKind::Return => self.parse_return(),
            TokenKind::Throw => {
                self.advance();
                if self.newline_before() {
                    return Err(self.error_here("a line break is not allowed after `throw`"));
                }
                let expr = self.with_in(true, Self::parse_expression)?;
                self.expect_semi()?;
                Ok(Stmt::Throw(expr, self.finish(start)))
            }
            TokenKind::Try => self.parse_try(),
            TokenKind::Switch => self.parse_switch(),
            TokenKind::Debugger => {
                self.advance();
                self.expect_semi()?;
                Ok(Stmt::Debugger(self.finish(start)))
            }
            TokenKind::With => Err(self.error_here("`with` statements are not allowed in strict mode")),
            TokenKind::At => Err(self.error_here("decorators are not supported")),
            TokenKind::Function | TokenKind::Class | TokenKind::Const | TokenKind::Enum | TokenKind::Export => {
                Err(self.error_here("a declaration is not allowed in a single-statement context"))
            }
            TokenKind::Import if !matches!(self.peek_nth(1), TokenKind::LParen | TokenKind::Dot) => {
                Err(self.error_here("a declaration is not allowed in a single-statement context"))
            }
            TokenKind::Ident(name) if &**name == "let" && self.peek_nth(1) == &TokenKind::LBracket => {
                Err(self.error_here("a declaration is not allowed in a single-statement context"))
            }
            TokenKind::Ident(name) if &**name == "using" && self.using_starts_declaration(0, false) => {
                Err(self.error_here("a declaration is not allowed in a single-statement context"))
            }
            TokenKind::Await if self.await_using_starts_declaration(false) => {
                Err(self.error_here("a declaration is not allowed in a single-statement context"))
            }
            TokenKind::Ident(_) if self.peek_nth(1) == &TokenKind::Colon => self.parse_labeled(),
            _ => {
                let expr = self.with_in(true, Self::parse_expression)?;
                self.expect_semi()?;
                Ok(Stmt::Expr(expr, self.finish(start)))
            }
        }
    }

    /// `(expression)`.
    fn parse_paren_expr(&mut self) -> PResult<Expr<'a>> {
        self.expect(&TokenKind::LParen)?;
        let expr = self.with_in(true, Self::parse_expression)?;
        self.expect(&TokenKind::RParen)?;
        Ok(expr)
    }

    fn parse_loop_body(&mut self) -> PResult<Stmt<'a>> {
        let saved = std::mem::replace(&mut self.in_loop, true);
        let result = self.parse_statement();
        self.in_loop = saved;
        result
    }

    fn parse_if(&mut self) -> PResult<Stmt<'a>> {
        let start = self.span();
        self.advance();
        let test = self.parse_paren_expr()?;
        let consequent = self.parse_statement()?;
        let alternate = if self.eat(&TokenKind::Else) {
            Some(node(self.arena, self.parse_statement()?))
        } else {
            None
        };
        Ok(Stmt::If {
            test,
            consequent: node(self.arena, consequent),
            alternate,
            span: self.finish(start),
        })
    }

    fn parse_for(&mut self) -> PResult<Stmt<'a>> {
        let start = self.span();
        self.advance();
        let is_await = self.at(&TokenKind::Await);
        if is_await {
            if !self.in_async {
                return Err(self.error_here(
                    "`for await` is only valid in async functions and at the top level of modules",
                ));
            }
            self.advance();
        }
        self.expect(&TokenKind::LParen)?;
        let decl_kind = match self.peek() {
            TokenKind::Var => Some(VarKind::Var),
            TokenKind::Const => Some(VarKind::Const),
            TokenKind::Ident(name) if &**name == "let" && self.let_starts_declaration() => {
                Some(VarKind::Let)
            }
            TokenKind::Ident(_) if self.using_starts_declaration(0, true) => Some(VarKind::Using),
            TokenKind::Await if self.await_using_starts_declaration(true) => Some(VarKind::AwaitUsing),
            _ => None,
        };
        let mut init = None;
        if let Some(kind) = decl_kind {
            let decl_start = self.span();
            if kind == VarKind::AwaitUsing {
                self.advance();
            }
            self.advance();
            let decls = self.with_in(false, |p| p.parse_declarators(kind, true))?;
            let decl_span = self.finish(decl_start);
            if kind.is_using() {
                Self::check_using_declarators(decls)?;
                if self.at(&TokenKind::In) {
                    return Err(self.error_here("a `using` declaration cannot be the variable of a for-in loop"));
                }
            }
            if self.at(&TokenKind::In) || self.at_ident("of") {
                let [decl] = decls else {
                    return Err(CompileError::at(
                        "only one variable can be declared in the head of a for-in or for-of loop",
                        decl_span,
                    ));
                };
                if decl.init.is_some() {
                    return Err(CompileError::at(
                        "the variable of a for-in or for-of loop cannot have an initializer",
                        decl.span,
                    ));
                }
                let left = ForEachLeft::VarDecl {
                    kind,
                    pat: decl.pat,
                    span: decl_span,
                };
                return self.parse_for_each(start, is_await, left);
            }
            for decl in decls {
                if decl.init.is_none() {
                    Self::check_declarator_init(kind, decl)?;
                }
            }
            init = Some(ForInit::VarDecl {
                kind,
                decls,
                span: decl_span,
            });
        } else if !self.at(&TokenKind::Semi) {
            let cover_len = self.cover_init.len();
            let expr = self.with_in(false, Self::parse_expression)?;
            if self.at(&TokenKind::In) || self.at_ident("of") {
                let target = match expr {
                    Expr::Ident(..)
                    | Expr::Member {
                        optional: false, ..
                    }
                    | Expr::Object(..)
                    | Expr::Array(..) => expr_to_pattern(self.arena, expr)?,
                    other => {
                        return Err(CompileError::at(
                            "invalid left-hand side in a for-in or for-of loop",
                            other.span(),
                        ));
                    }
                };
                self.cover_init.truncate(cover_len);
                return self.parse_for_each(start, is_await, ForEachLeft::Pattern(target));
            }
            self.check_cover_init(cover_len)?;
            init = Some(ForInit::Expr(node(self.arena, expr)));
        }
        if is_await {
            return Err(self.error_here("`for await` requires an `of` loop"));
        }
        self.expect(&TokenKind::Semi)?;
        let test = if self.at(&TokenKind::Semi) {
            None
        } else {
            Some(self.with_in(true, Self::parse_expression)?)
        };
        self.expect(&TokenKind::Semi)?;
        let update = if self.at(&TokenKind::RParen) {
            None
        } else {
            Some(self.with_in(true, Self::parse_expression)?)
        };
        self.expect(&TokenKind::RParen)?;
        let body = self.parse_loop_body()?;
        Ok(Stmt::For {
            init,
            test: test.map(|expr| node(self.arena, expr)),
            update: update.map(|expr| node(self.arena, expr)),
            body: node(self.arena, body),
            span: self.finish(start),
        })
    }

    /// The rest of `for (left in right) body` / `for (left of right) body`, at
    /// `in` or `of`.
    fn parse_for_each(&mut self, start: Span, is_await: bool, left: ForEachLeft<'a>) -> PResult<Stmt<'a>> {
        if self.eat(&TokenKind::In) {
            if is_await {
                return Err(CompileError::at("`for await` requires an `of` loop", start));
            }
            let right = self.with_in(true, Self::parse_expression)?;
            self.expect(&TokenKind::RParen)?;
            let body = self.parse_loop_body()?;
            return Ok(Stmt::ForIn {
                left,
                right: node(self.arena, right),
                body: node(self.arena, body),
                span: self.finish(start),
            });
        }
        self.advance();
        let right = self.with_in(true, Self::parse_assignment)?;
        self.expect(&TokenKind::RParen)?;
        let body = self.parse_loop_body()?;
        Ok(Stmt::ForOf {
            is_await,
            left,
            right: node(self.arena, right),
            body: node(self.arena, body),
            span: self.finish(start),
        })
    }

    fn parse_break_continue(&mut self) -> PResult<Stmt<'a>> {
        let start = self.span();
        let is_break = self.at(&TokenKind::Break);
        self.advance();
        let label = match self.peek() {
            TokenKind::Ident(name) if !self.newline_before() => {
                let name = *name;
                self.advance();
                Some(name)
            }
            _ => None,
        };
        match &label {
            Some(name) => match self.labels.iter().find(|label| &label.name == name) {
                None => {
                    return Err(CompileError::at(format!("undefined label `{name}`"), start));
                }
                Some(target) if !is_break && !target.is_loop => {
                    return Err(CompileError::at(
                        format!("`continue {name}` must name a loop"),
                        start,
                    ));
                }
                Some(_) => {}
            },
            None if !(self.in_loop || (is_break && self.in_switch)) => {
                return Err(CompileError::at(
                    if is_break {
                        "`break` must be inside a loop or `switch`"
                    } else {
                        "`continue` must be inside a loop"
                    },
                    start,
                ));
            }
            None => {}
        }
        self.expect_semi()?;
        let span = self.finish(start);
        Ok(if is_break {
            Stmt::Break(label, span)
        } else {
            Stmt::Continue(label, span)
        })
    }

    fn parse_return(&mut self) -> PResult<Stmt<'a>> {
        let start = self.span();
        if !self.in_function {
            // A module's top level may turn out to be CommonJS, whose body is a function.
            if self.mode != Mode::Module || self.in_class || self.in_namespace {
                return Err(self.error_here("`return` is only valid inside a function"));
            }
            self.top_level_return.get_or_insert(start);
        }
        self.advance();
        let arg = if matches!(self.peek(), TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof)
            || self.newline_before()
        {
            None
        } else {
            Some(self.with_in(true, Self::parse_expression)?)
        };
        self.expect_semi()?;
        Ok(Stmt::Return(arg, self.finish(start)))
    }

    fn parse_labeled(&mut self) -> PResult<Stmt<'a>> {
        let start = self.span();
        let TokenKind::Ident(label) = self.peek() else {
            return Err(self.unexpected());
        };
        let label = *label;
        if self.labels.iter().any(|outer| outer.name == label) {
            return Err(self.error_here(format!("duplicate label `{label}`")));
        }
        self.advance_by(2);
        // `a: b: while (…)` lets `continue a` continue the loop.
        let mut lookahead = 0;
        while matches!(self.peek_nth(lookahead), TokenKind::Ident(_))
            && self.peek_nth(lookahead + 1) == &TokenKind::Colon
        {
            lookahead += 2;
        }
        let is_loop = matches!(
            self.peek_nth(lookahead),
            TokenKind::For | TokenKind::While | TokenKind::Do
        );
        self.labels.push(Label {
            name: label,
            is_loop,
        });
        let body = self.parse_statement();
        self.labels.pop();
        Ok(Stmt::Labeled {
            label,
            body: node(self.arena, body?),
            span: self.finish(start),
        })
    }

    fn parse_switch(&mut self) -> PResult<Stmt<'a>> {
        let start = self.span();
        self.advance();
        let discriminant = self.parse_paren_expr()?;
        self.expect(&TokenKind::LBrace)?;
        let saved = std::mem::replace(&mut self.in_switch, true);
        let using_allowed = std::mem::replace(&mut self.using_allowed, false);
        let cases = self.parse_switch_cases();
        self.using_allowed = using_allowed;
        self.in_switch = saved;
        Ok(Stmt::Switch {
            discriminant,
            cases: cases?,
            span: self.finish(start),
        })
    }

    fn parse_switch_cases(&mut self) -> PResult<&'a [SwitchCase<'a>]> {
        let mut cases = BumpVec::new_in(self.arena);
        let mut has_default = false;
        while !self.at(&TokenKind::RBrace) {
            let case_start = self.span();
            let test = if self.eat(&TokenKind::Case) {
                Some(self.with_in(true, Self::parse_expression)?)
            } else if self.at(&TokenKind::Default) {
                if has_default {
                    return Err(self.error_here("a `switch` can have only one `default` clause"));
                }
                has_default = true;
                self.advance();
                None
            } else {
                return Err(self.error_here(format!(
                    "expected `case`, `default` or `}}`, found {}",
                    self.peek()
                )));
            };
            self.expect(&TokenKind::Colon)?;
            let mut body = BumpVec::new_in(self.arena);
            while !matches!(
                self.peek(),
                TokenKind::Case | TokenKind::Default | TokenKind::RBrace | TokenKind::Eof
            ) {
                if let Some(stmt) = self.parse_stmt_list_item()? {
                    body.push(stmt);
                }
            }
            cases.push(SwitchCase {
                test,
                body: body.into_bump_slice(),
                span: self.finish(case_start),
            });
        }
        self.advance();
        Ok(cases.into_bump_slice())
    }

    fn parse_try(&mut self) -> PResult<Stmt<'a>> {
        let start = self.span();
        self.advance();
        let block = self.parse_block_body()?;
        let handler = if self.at(&TokenKind::Catch) {
            let catch_start = self.span();
            self.advance();
            let param = if self.eat(&TokenKind::LParen) {
                let pat = self.parse_binding_target()?;
                if self.at(&TokenKind::Colon) {
                    self.parse_type_annotation()?;
                }
                self.expect(&TokenKind::RParen)?;
                Some(pat)
            } else {
                None
            };
            let body = self.parse_block_body()?;
            Some(CatchClause {
                param,
                body,
                span: self.finish(catch_start),
            })
        } else {
            None
        };
        let finalizer = if self.eat(&TokenKind::Finally) {
            Some(self.parse_block_body()?)
        } else {
            None
        };
        if handler.is_none() && finalizer.is_none() {
            return Err(self.error_here(format!(
                "expected `catch` or `finally`, found {}",
                self.peek()
            )));
        }
        Ok(Stmt::Try {
            block,
            handler,
            finalizer,
            span: self.finish(start),
        })
    }

    // ── Variables ───────────────────────────────────────────────────────────

    /// `var`/`let`/`const` declarations through the `;`.
    fn parse_var_statement(&mut self, kind: VarKind) -> PResult<Stmt<'a>> {
        let start = self.span();
        self.advance();
        let decls = self.parse_declarators(kind, false)?;
        self.expect_semi()?;
        Ok(Stmt::VarDecl {
            kind,
            decls,
            span: self.finish(start),
        })
    }

    /// `using x = r, y = s;` / `await using x = r;` through the `;` (at `using` or
    /// `await`).
    fn parse_using_statement(&mut self, kind: VarKind) -> PResult<Stmt<'a>> {
        let start = self.span();
        if !self.using_allowed {
            return Err(self.error_here(
                "a `using` declaration is not allowed at the top level of a script or directly in a `case` clause",
            ));
        }
        if kind == VarKind::AwaitUsing {
            self.advance();
        }
        self.advance();
        let decls = self.parse_declarators(kind, false)?;
        Self::check_using_declarators(decls)?;
        self.expect_semi()?;
        Ok(Stmt::VarDecl {
            kind,
            decls,
            span: self.finish(start),
        })
    }

    /// Rejects the `using` declarators that do not bind a plain name (or bind `let`).
    fn check_using_declarators(decls: &[VarDeclarator<'a>]) -> PResult<()> {
        for decl in decls {
            match &decl.pat {
                Pattern::Ident(name, span) if &**name == "let" => {
                    return Err(CompileError::at("`let` cannot be the name of a `using` declaration", *span));
                }
                Pattern::Ident(..) => {}
                _ => {
                    return Err(CompileError::at(
                        "a `using` declaration cannot destructure its value",
                        decl.span,
                    ));
                }
            }
        }
        Ok(())
    }

    /// `a: T = 1, [b, c] = d, e!: U`. In a `for` head (`in_for_head`) a missing
    /// initializer is checked by the caller.
    fn parse_declarators(&mut self, kind: VarKind, in_for_head: bool) -> PResult<&'a [VarDeclarator<'a>]> {
        let mut decls = BumpVec::new_in(self.arena);
        loop {
            let start = self.span();
            let pat = self.parse_binding_target()?;
            let is_name = matches!(pat, Pattern::Ident(..));
            if is_name && self.at(&TokenKind::Bang) && !self.newline_before() {
                // `let x!: T`: a definite assignment assertion, erased.
                self.typescript_only("definite assignment assertions")?;
                self.advance();
            }
            let mut type_hint = TypeHint::Unknown;
            if self.at(&TokenKind::Colon) {
                let hint = self.parse_type_annotation()?;
                if is_name {
                    type_hint = hint;
                }
            }
            let init = if self.eat(&TokenKind::Eq) {
                Some(self.parse_assignment()?)
            } else {
                None
            };
            let decl = VarDeclarator {
                pat,
                init,
                type_hint,
                span: self.finish(start),
            };
            if decl.init.is_none() && !in_for_head && !self.ambient {
                Self::check_declarator_init(kind, &decl)?;
            }
            decls.push(decl);
            if !self.eat(&TokenKind::Comma) {
                return Ok(decls.into_bump_slice());
            }
        }
    }

    /// Rejects a declarator without initializer that needs one.
    fn check_declarator_init(kind: VarKind, decl: &VarDeclarator<'a>) -> PResult<()> {
        match kind {
            VarKind::Const => {
                return Err(CompileError::at("`const` declarations must be initialized", decl.span));
            }
            VarKind::Using | VarKind::AwaitUsing => {
                return Err(CompileError::at("`using` declarations must be initialized", decl.span));
            }
            VarKind::Var | VarKind::Let => {}
        }
        if !matches!(decl.pat, Pattern::Ident(..)) {
            return Err(CompileError::at(
                "destructuring declarations must have an initializer",
                decl.span,
            ));
        }
        Ok(())
    }

    // ── Functions & classes ─────────────────────────────────────────────────

    /// `[async] function[*] name(…) { … }`; `None` for an overload signature.
    fn parse_function_decl(&mut self) -> PResult<Option<Stmt<'a>>> {
        let start = self.span();
        let is_async = self.eat_ident("async");
        self.expect(&TokenKind::Function)?;
        let is_generator = self.eat(&TokenKind::Star);
        let (name, _) = self.binding_ident()?;
        let Some((params, body)) = self.parse_function_rest(is_async, is_generator)? else {
            self.expect_semi()?;
            return Ok(None);
        };
        if self.ambient {
            return Err(CompileError::at(
                "an implementation cannot be declared in an ambient context",
                start,
            ));
        }
        Ok(Some(Stmt::FuncDecl(FuncDecl {
            name,
            params,
            body,
            is_async,
            is_generator,
            span: self.finish(start),
        })))
    }

    /// `class Name … { … }` (at `class`; `start` may be an earlier `abstract`).
    fn parse_class_decl(&mut self, start: Span) -> PResult<Stmt<'a>> {
        let parts = self.parse_class(start, true)?;
        let Some(name) = parts.name else {
            return Err(CompileError::at("a class declaration needs a name", start));
        };
        Ok(Stmt::ClassDecl(ClassDecl {
            name,
            super_class: parts.super_class,
            members: parts.members,
            span: parts.span,
        }))
    }

    /// A class expression (at `class`).
    pub(super) fn parse_class_expr(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        let parts = self.parse_class(start, false)?;
        Ok(Expr::ClassExpr(ClassExpr {
            name: parts.name,
            super_class: parts.super_class,
            members: parts.members,
            span: parts.span,
        }))
    }

    /// `class [Name][<T>] [extends Base[<A>]] [implements I, J] { members }`.
    fn parse_class(&mut self, start: Span, name_required: bool) -> PResult<ClassParts<'a>> {
        self.expect(&TokenKind::Class)?;
        let name = if self.is_binding_ident(self.peek()) && !self.at_ident("implements") {
            Some(self.binding_ident()?.0)
        } else if name_required {
            return Err(self.error_here(format!("expected class name, found {}", self.peek())));
        } else {
            None
        };
        if self.at(&TokenKind::Lt) {
            self.skip_type_params()?;
        }
        let super_class = if self.eat(&TokenKind::Extends) {
            let base = self.parse_lhs()?;
            if self.at(&TokenKind::Lt) {
                self.skip_type_args()?;
            }
            Some(node(self.arena, base))
        } else {
            None
        };
        if self.at_ident("implements") {
            self.skip_implements()?;
        }
        self.expect(&TokenKind::LBrace)?;
        let mut context = self.context();
        context.in_class = true;
        let members = self.with_context(context, |p| {
            let mut members = BumpVec::new_in(p.arena);
            loop {
                if p.eat(&TokenKind::Semi) {
                    continue;
                }
                if p.eat(&TokenKind::RBrace) {
                    return Ok(members.into_bump_slice());
                }
                if p.at(&TokenKind::Eof) {
                    return Err(p.error_here("expected `}`, found end of input"));
                }
                if let Some(member) = p.parse_class_member()? {
                    members.push(member);
                }
            }
        })?;
        let has_constructor = members
            .iter()
            .filter(|member| matches!(member, ClassMember::Constructor { .. }))
            .count();
        if has_constructor > 1 {
            return Err(CompileError::at("a class may have only one constructor", start));
        }
        Ok(ClassParts {
            name,
            super_class,
            members,
            span: self.finish(start),
        })
    }

    /// One class member; `None` when erased (index signature, overload, abstract or
    /// `declare` member).
    pub(super) fn parse_class_member(&mut self) -> PResult<Option<ClassMember<'a>>> {
        let start = self.span();
        if self.at(&TokenKind::At) {
            return Err(self.error_here("decorators are not supported"));
        }
        let mut is_static = false;
        let mut is_abstract = false;
        let mut is_declare = false;
        loop {
            let modifier = match self.peek().as_ident() {
                Some("static") => Modifier::Static,
                Some("abstract") => Modifier::Abstract,
                Some("declare") => Modifier::Declare,
                Some("accessor") => Modifier::Accessor,
                Some("public" | "private" | "protected" | "readonly" | "override") => Modifier::Erased,
                _ => break,
            };
            if modifier == Modifier::Static && self.peek_nth(1) == &TokenKind::LBrace {
                self.advance();
                let mut context = self.function_context(false, false);
                context.in_function = false;
                let body = self.with_context(context, Self::parse_block_body)?;
                return Ok(Some(ClassMember::StaticBlock(body, self.finish(start))));
            }
            let applies = is_class_member_start(self.peek_nth(1))
                && (modifier == Modifier::Static || !self.nth_newline(1));
            if !applies {
                break;
            }
            if matches!(modifier, Modifier::Abstract | Modifier::Declare | Modifier::Erased) {
                let name = self.peek().as_ident().unwrap_or_default();
                self.typescript_only(&format!("the `{name}` modifier"))?;
            }
            match modifier {
                Modifier::Static => is_static = true,
                Modifier::Abstract => is_abstract = true,
                Modifier::Declare => is_declare = true,
                Modifier::Accessor => {
                    return Err(self.error_here("auto-accessor fields are not supported"));
                }
                Modifier::Erased => {}
            }
            self.advance();
        }
        // Index signature `[key: K]: V;`.
        if self.at(&TokenKind::LBracket)
            && self.peek_nth(1).identifier_name().is_some()
            && self.peek_nth(2) == &TokenKind::Colon
        {
            self.advance_by(2);
            self.parse_type_annotation()?;
            self.expect(&TokenKind::RBracket)?;
            if self.at(&TokenKind::Colon) {
                self.parse_type_annotation()?;
            }
            self.expect_semi()?;
            return Ok(None);
        }
        let is_async = self.at_ident("async")
            && !self.nth_newline(1)
            && is_class_member_start(self.peek_nth(1));
        if is_async {
            self.advance();
        }
        let is_generator = self.eat(&TokenKind::Star);
        let mut kind = MethodKind::Method;
        if !is_async
            && !is_generator
            && (self.at_ident("get") || self.at_ident("set"))
            && is_class_member_start(self.peek_nth(1))
            && self.peek_nth(1) != &TokenKind::Star
        {
            kind = if self.at_ident("get") {
                MethodKind::Get
            } else {
                MethodKind::Set
            };
            self.advance();
        }
        let key_span = self.span();
        let key = self.parse_prop_key()?;
        // `x?` (optional) and `x!` (definite assignment) markers are erased.
        if matches!(self.peek(), TokenKind::Question | TokenKind::Bang) {
            self.typescript_only("optional and definite assignment markers")?;
        }
        if !self.eat(&TokenKind::Question) {
            self.eat(&TokenKind::Bang);
        }
        if matches!(self.peek(), TokenKind::LParen | TokenKind::Lt) {
            let is_constructor = !is_static && kind == MethodKind::Method && is_constructor_key(&key);
            if is_constructor && (is_async || is_generator) {
                return Err(CompileError::at(
                    "a constructor cannot be async or a generator",
                    key_span,
                ));
            }
            let Some((params, body)) = self.parse_method(is_async, is_generator, kind, is_constructor)?
            else {
                // An overload signature or an abstract method.
                self.expect_semi()?;
                return Ok(None);
            };
            if is_abstract || is_declare || self.ambient {
                return Err(CompileError::at(
                    "an abstract or ambient method cannot have an implementation",
                    start,
                ));
            }
            return Ok(Some(if is_constructor {
                ClassMember::Constructor {
                    params,
                    body,
                    span: self.finish(key_span),
                }
            } else {
                ClassMember::Method {
                    key,
                    kind,
                    is_static,
                    is_async,
                    is_generator,
                    params,
                    body,
                    span: self.finish(start),
                }
            }));
        }
        if is_async || is_generator || kind != MethodKind::Method {
            return Err(self.error_here(format!("expected `(`, found {}", self.peek())));
        }
        if self.at(&TokenKind::Colon) {
            self.parse_type_annotation()?;
        }
        let value = if self.eat(&TokenKind::Eq) {
            let context = self.function_context(false, false);
            Some(self.with_context(context, Self::parse_assignment)?)
        } else {
            None
        };
        self.expect_semi()?;
        if is_declare || is_abstract {
            return Ok(None);
        }
        if is_constructor_key(&key) {
            return Err(CompileError::at(
                "a class cannot have a field named `constructor`",
                key_span,
            ));
        }
        Ok(Some(ClassMember::Field {
            key,
            is_static,
            value,
            span: self.finish(start),
        }))
    }

    // ── Enums & namespaces ──────────────────────────────────────────────────

    /// `enum E { A, B = 2, "c" = 3 }` (at `enum`; `start` may be an earlier `const`).
    fn parse_enum(&mut self, start: Span, is_const: bool) -> PResult<Stmt<'a>> {
        self.typescript_only("enum declarations")?;
        self.expect(&TokenKind::Enum)?;
        let (name, _) = self.binding_ident()?;
        self.expect(&TokenKind::LBrace)?;
        let mut members = BumpVec::new_in(self.arena);
        while !self.at(&TokenKind::RBrace) {
            let member_start = self.span();
            let member_name = if matches!(self.peek(), TokenKind::Str(_)) {
                self.string_name()?.0
            } else if self.peek().identifier_name().is_some() {
                self.identifier_name()?.0
            } else {
                return Err(self.error_here(format!(
                    "expected enum member name, found {}",
                    self.peek()
                )));
            };
            let init = if self.eat(&TokenKind::Eq) {
                Some(self.with_in(true, Self::parse_assignment)?)
            } else {
                None
            };
            members.push(EnumMember {
                name: member_name,
                init,
                span: self.finish(member_start),
            });
            if !self.at(&TokenKind::RBrace) {
                self.expect(&TokenKind::Comma)?;
            }
        }
        self.advance();
        Ok(Stmt::EnumDecl {
            name,
            is_const,
            members: members.into_bump_slice(),
            span: self.finish(start),
        })
    }

    /// `namespace A.B.C { … }` (also `module A { … }`); `None` when the body is
    /// empty once types are erased.
    fn parse_namespace(&mut self) -> PResult<Option<Stmt<'a>>> {
        self.typescript_only("namespace declarations")?;
        let start = self.span();
        self.advance();
        let mut names = vec![self.binding_ident()?];
        while self.eat(&TokenKind::Dot) {
            names.push(self.binding_ident()?);
        }
        let body = self.parse_namespace_body()?;
        if body.is_empty() {
            return Ok(None);
        }
        let end = self.finish(start);
        let mut innermost_body = Some(body);
        let mut decl: Option<Stmt> = None;
        for (index, (name, name_span)) in names.into_iter().enumerate().rev() {
            let first = if index == 0 { start } else { name_span };
            let body = match decl.take() {
                None => innermost_body.take().unwrap_or_default(),
                Some(inner) => {
                    let inner_span = inner.span();
                    self.arena.alloc_slice_copy(&[Stmt::Export(
                        ExportDecl::Named {
                            decl: Some(node(self.arena, inner)),
                            specifiers: &[],
                            source: None,
                            with_type: None,
                        },
                        inner_span,
                    )])
                }
            };
            decl = Some(Stmt::NamespaceDecl {
                name,
                body,
                span: first.to(end),
            });
        }
        Ok(decl)
    }

    /// `{ … }` of a namespace: its own function-like scope where declarations may be
    /// exported.
    fn parse_namespace_body(&mut self) -> PResult<&'a [Stmt<'a>]> {
        let context = Context {
            in_async: false,
            in_generator: false,
            in_function: false,
            in_loop: false,
            in_switch: false,
            in_class: self.in_class,
            in_namespace: true,
            no_in: false,
        };
        self.with_context(context, Self::parse_block_body)
    }

    /// `declare …` (at `declare`): parsed for syntax; the ambient statement it declares,
    /// if any, is never emitted itself (see [`Self::parse_namespace_declare`]).
    fn parse_declare(&mut self) -> PResult<Option<Stmt<'a>>> {
        self.typescript_only("`declare` declarations")?;
        self.advance();
        let saved = std::mem::replace(&mut self.ambient, true);
        let result = if self.at_ident("global") && self.peek_nth(1) == &TokenKind::LBrace {
            self.advance();
            self.parse_namespace_body().map(|_| None)
        } else if self.at_ident("module") && matches!(self.peek_nth(1), TokenKind::Str(_)) {
            self.parse_ambient_module().map(|()| None)
        } else {
            self.parse_stmt_list_item()
        };
        self.ambient = saved;
        result
    }

    /// `export declare …` (at `declare`) inside a namespace body: the value names it
    /// declares as an [`ExportDecl::Declare`], or `None` for a declaration that binds no
    /// value (a type, an interface, a non-instantiated namespace).
    fn parse_namespace_declare(&mut self, start: Span) -> PResult<Option<Stmt<'a>>> {
        // The name token of a function, class, enum or namespace: an ambient function
        // has no body, so it parses to no statement.
        let mut offset = 1;
        while matches!(self.peek_nth(offset), TokenKind::Const)
            || self.peek_nth(offset).is_ident_named("async")
            || self.peek_nth(offset).is_ident_named("abstract")
        {
            offset += 1;
        }
        let keyword = self.peek_nth(offset);
        let is_function = keyword == &TokenKind::Function;
        let named = matches!(keyword, TokenKind::Function | TokenKind::Class | TokenKind::Enum)
            || keyword.is_ident_named("namespace")
            || keyword.is_ident_named("module");
        offset += 1;
        if self.peek_nth(offset) == &TokenKind::Star {
            offset += 1;
        }
        let name = match self.peek_nth(offset) {
            TokenKind::Ident(name) if named => Some((*name, self.nth(offset).span)),
            _ => None,
        };
        let names = match self.parse_declare()? {
            Some(Stmt::VarDecl { decls, .. }) => decls
                .iter()
                .map(|decl| match decl.pat {
                    Pattern::Ident(name, span) => Ok((name, span)),
                    _ => Err(CompileError::at(
                        "a destructuring declaration is not allowed in an ambient context",
                        decl.span,
                    )),
                })
                .collect::<PResult<Vec<_>>>()?,
            Some(_) => name.into_iter().collect(),
            // Only a function binds a value without a statement of its own.
            None if is_function => name.into_iter().collect(),
            None => Vec::new(),
        };
        if names.is_empty() {
            return Ok(None);
        }
        Ok(Some(Stmt::Export(ExportDecl::Declare(self.arena.alloc_slice_copy(&names)), self.finish(start))))
    }

    /// `module "name" { … }` or `module "name";` (at `module`).
    fn parse_ambient_module(&mut self) -> PResult<()> {
        self.typescript_only("ambient module declarations")?;
        self.advance_by(2);
        if self.at(&TokenKind::LBrace) {
            self.parse_namespace_body().map(drop)
        } else {
            self.expect_semi()
        }
    }

    // ── Modules ─────────────────────────────────────────────────────────────

    /// Whether the `type` at the current token modifies the following import or
    /// export specifier (`{ type A }`) rather than naming it (`{ type }`,
    /// `{ type as t }`).
    fn is_specifier_type_modifier(&self) -> bool {
        match self.peek_nth(1) {
            TokenKind::Ident(name) if &**name == "as" => {
                let after = self.peek_nth(2);
                after.is_ident_named("as") || (after.identifier_name().is_none() && !matches!(after, TokenKind::Str(_)))
            }
            TokenKind::Str(_) => true,
            kind => kind.identifier_name().is_some(),
        }
    }

    /// `with { type: "json" }` / `assert { … }` after a module specifier: the value of its
    /// `type` key, the only attribute Bun's loader reads. Keys are identifier names or
    /// strings, values strings; a repeated key is a syntax error.
    fn parse_import_attributes(&mut self) -> PResult<Option<&'a str>> {
        let keyword = self.at(&TokenKind::With) || (self.at_ident("assert") && !self.newline_before());
        if !keyword || self.peek_nth(1) != &TokenKind::LBrace {
            return Ok(None);
        }
        let brace = self.nth(1).span;
        self.advance_by(2);
        let mut seen: Vec<&'a str> = Vec::new();
        let mut with_type = None;
        while !self.at(&TokenKind::RBrace) {
            let key_span = self.span();
            let key = if let TokenKind::Str(_) = self.peek() {
                self.string_name()?.0
            } else {
                self.identifier_name()?.0
            };
            if seen.contains(&key) {
                return Err(CompileError::at(format!("Duplicate import attribute \"{key}\""), key_span));
            }
            self.expect(&TokenKind::Colon)?;
            let (value, _) = self.string_name()?;
            if key == "type" {
                with_type = Some(value);
            }
            seen.push(key);
            if !self.at(&TokenKind::RBrace) {
                self.expect(&TokenKind::Comma)?;
            }
        }
        let end = self.span();
        if let Some(spans) = &mut self.output_attributes {
            spans.push(brace.to(end));
        }
        self.advance();
        Ok(with_type)
    }

    /// An `import` declaration (at `import`).
    fn parse_import(&mut self) -> PResult<Option<Stmt<'a>>> {
        let start = self.span();
        self.advance();
        let type_only = self.at_ident("type")
            && match self.peek_nth(1) {
                TokenKind::LBrace | TokenKind::Star => true,
                TokenKind::Ident(name) => {
                    &**name != "from" || !matches!(self.peek_nth(2), TokenKind::Str(_))
                }
                _ => false,
            };
        if type_only {
            self.typescript_only("type-only imports")?;
            self.advance();
        }
        if matches!(self.peek(), TokenKind::Ident(_)) && self.peek_nth(1) == &TokenKind::Eq {
            return self.parse_import_equals(start, type_only, false);
        }
        if self.mode != Mode::Module && !self.ambient {
            return Err(CompileError::at("`import` declarations are only valid in modules", start));
        }
        let mut specifiers = BumpVec::new_in(self.arena);
        let mut elided = false;
        if !matches!(self.peek(), TokenKind::Str(_)) {
            let needs_clause = if self.is_binding_ident(self.peek()) {
                let (local, _) = self.binding_ident()?;
                self.minify_mark(self.pos - 1, super::minify::NAME);
                specifiers.push(ImportSpecifier::Default(local));
                self.eat(&TokenKind::Comma)
            } else {
                true
            };
            if needs_clause {
                if self.eat(&TokenKind::Star) {
                    self.expect_ident("as")?;
                    let (local, _) = self.binding_ident()?;
                    self.minify_mark(self.pos - 1, super::minify::NAME);
                    specifiers.push(ImportSpecifier::Namespace(local));
                } else if self.at(&TokenKind::LBrace) {
                    elided = self.parse_import_specifiers(&mut specifiers)?;
                } else {
                    return Err(self.unexpected());
                }
            }
            self.expect_ident("from")?;
        }
        let (source, _) = self.string_name()?;
        let with_type = self.parse_import_attributes()?;
        self.expect_semi()?;
        if type_only || (elided && specifiers.is_empty()) {
            return Ok(None);
        }
        Ok(Some(Stmt::Import(ImportDecl {
            specifiers: specifiers.into_bump_slice(),
            source,
            with_type,
            span: self.finish(start),
        })))
    }

    /// `{ a, b as c, type T, "s" as d }`; returns whether a `type` specifier was
    /// dropped.
    fn parse_import_specifiers(&mut self, specifiers: &mut BumpVec<'a, ImportSpecifier<'a>>) -> PResult<bool> {
        self.advance();
        let mut elided = false;
        while !self.at(&TokenKind::RBrace) {
            let is_type = self.at_ident("type") && self.is_specifier_type_modifier();
            if is_type {
                self.typescript_only("type-only specifiers")?;
                self.advance();
            }
            let import_index = self.pos;
            let (imported, imported_span, is_string) = self.module_export_name()?;
            let local = if self.eat_ident("as") {
                self.binding_ident()?.0
            } else if is_string || TokenKind::keyword_from_str(imported).is_some() {
                return Err(CompileError::at(
                    format!("`{imported}` must be renamed with `as`"),
                    imported_span,
                ));
            } else {
                imported
            };
            if is_type {
                elided = true;
            } else {
                let shorthand = if self.pos == import_index + 1 { super::minify::IMPORT_SHORTHAND } else { 0 };
                self.minify_mark(self.pos - 1, super::minify::NAME | shorthand);
                specifiers.push(ImportSpecifier::Named { imported, local });
            }
            if !self.at(&TokenKind::RBrace) {
                self.expect(&TokenKind::Comma)?;
            }
        }
        self.advance();
        Ok(elided)
    }

    /// `import A = N.B;` (a `const` alias) or `import A = require("m");` (a
    /// namespace import), at `A`.
    fn parse_import_equals(&mut self, start: Span, type_only: bool, exported: bool) -> PResult<Option<Stmt<'a>>> {
        self.typescript_only("`import … =` declarations")?;
        let (name, name_span) = self.binding_ident()?;
        self.expect(&TokenKind::Eq)?;
        if self.at_ident("require") && self.peek_nth(1) == &TokenKind::LParen {
            if exported {
                return Err(self.error_here("`export import … = require(…)` is not supported"));
            }
            self.advance_by(2);
            let (source, _) = self.string_name()?;
            self.expect(&TokenKind::RParen)?;
            self.expect_semi()?;
            if self.mode != Mode::Module && !self.ambient {
                return Err(CompileError::at(
                    "`import … = require(…)` is only valid in modules",
                    start,
                ));
            }
            if type_only {
                return Ok(None);
            }
            return Ok(Some(Stmt::Import(ImportDecl {
                specifiers: self.arena.alloc_slice_copy(&[ImportSpecifier::Namespace(name)]),
                source,
                with_type: None,
                span: self.finish(start),
            })));
        }
        let value_start = self.span();
        let (first, first_span) = self.binding_ident()?;
        self.value_refs.push(self.pos - 1);
        let mut value = ident_expr(first, first_span);
        while self.eat(&TokenKind::Dot) {
            let (prop, _) = self.identifier_name()?;
            value = Expr::Member {
                object: node(self.arena, value),
                prop: MemberProp::Ident(prop),
                optional: false,
                span: self.finish(value_start),
            };
        }
        let decl_span = self.finish(name_span);
        self.expect_semi()?;
        if type_only {
            return Ok(None);
        }
        let span = self.finish(start);
        if !exported {
            self.import_aliases.push(span.start);
        }
        Ok(Some(Stmt::VarDecl {
            kind: VarKind::Const,
            decls: self.arena.alloc_slice_copy(&[VarDeclarator {
                pat: Pattern::Ident(name, name_span),
                init: Some(value),
                type_hint: TypeHint::Unknown,
                span: decl_span,
            }]),
            span,
        }))
    }

    /// An `export` declaration (at `export`).
    fn parse_export(&mut self) -> PResult<Option<Stmt<'a>>> {
        let start = self.span();
        self.advance();
        if !self.in_namespace && self.mode != Mode::Module && !self.ambient {
            return Err(CompileError::at("`export` declarations are only valid in modules", start));
        }
        // Inside a namespace only declarations can be exported.
        let declarations_only = self.in_namespace && !self.ambient;
        let same_line = !self.nth_newline(1);
        if self.at_ident("type") && same_line {
            match self.peek_nth(1) {
                TokenKind::LBrace => {
                    self.typescript_only("type-only exports")?;
                    self.advance();
                    return self.parse_export_clause(start, true);
                }
                TokenKind::Star => {
                    self.typescript_only("type-only exports")?;
                    self.advance();
                    return self.parse_export_star(start).map(|_| None);
                }
                TokenKind::Ident(_) => return self.skip_type_alias().map(|()| None),
                _ => {}
            }
        }
        if self.at_ident("interface") && same_line && matches!(self.peek_nth(1), TokenKind::Ident(_)) {
            return self.skip_interface().map(|()| None);
        }
        if self.at_ident("declare") && same_line && is_declarable(self.peek_nth(1)) {
            if declarations_only {
                return self.parse_namespace_declare(start);
            }
            return self.parse_declare().map(|_| None);
        }
        if self.at_ident("as") && self.peek_nth(1).is_ident_named("namespace") {
            // `export as namespace N;` (UMD global declaration).
            self.typescript_only("`export as namespace` declarations")?;
            self.advance_by(2);
            self.binding_ident()?;
            self.expect_semi()?;
            return Ok(None);
        }
        if self.at(&TokenKind::Import) {
            self.advance();
            let type_only = self.at_ident("type")
                && matches!(self.peek_nth(1), TokenKind::Ident(_))
                && self.peek_nth(2) == &TokenKind::Eq;
            if type_only {
                self.advance();
            }
            let decl = self.parse_import_equals(start, type_only, true)?;
            return Ok(decl.map(|decl| self.wrap_export(decl, start)));
        }
        if self.at(&TokenKind::Eq) {
            self.typescript_only("`export =` assignments")?;
            if self.mode != Mode::Module || declarations_only {
                return Err(self.error_here("`export =` is only valid in modules"));
            }
            self.advance();
            let expr = self.with_in(true, Self::parse_assignment)?;
            self.expect_semi()?;
            return Ok(Some(Stmt::Export(
                ExportDecl::DefaultExpr(node(self.arena, expr)),
                self.finish(start),
            )));
        }
        let is_clause = matches!(
            self.peek(),
            TokenKind::Default | TokenKind::Star | TokenKind::LBrace
        );
        if is_clause && declarations_only {
            return Err(self.error_here("only declarations can be exported from a namespace"));
        }
        match self.peek() {
            TokenKind::Default => self.parse_export_default(start),
            TokenKind::Star => self.parse_export_star(start).map(Some),
            TokenKind::LBrace => self.parse_export_clause(start, false),
            _ => {
                let is_declaration = match self.classify_item() {
                    Item::Function
                    | Item::Class
                    | Item::AbstractClass
                    | Item::ConstEnum
                    | Item::Enum
                    | Item::Let
                    | Item::Const
                    | Item::Namespace => true,
                    Item::Statement => self.at(&TokenKind::Var),
                    _ => false,
                };
                if !is_declaration {
                    return Err(self.error_here(format!(
                        "expected a declaration after `export`, found {}",
                        self.peek()
                    )));
                }
                let decl = self.parse_stmt_list_item()?;
                Ok(decl.map(|decl| self.wrap_export(decl, start)))
            }
        }
    }

    /// `export <decl>` as a [`Stmt::Export`].
    fn wrap_export(&self, decl: Stmt<'a>, start: Span) -> Stmt<'a> {
        Stmt::Export(
            ExportDecl::Named {
                decl: Some(node(self.arena, decl)),
                specifiers: &[],
                source: None,
                with_type: None,
            },
            self.finish(start),
        )
    }

    /// `export * from "m";` / `export * as ns from "m";` (at `*`).
    fn parse_export_star(&mut self, start: Span) -> PResult<Stmt<'a>> {
        self.expect(&TokenKind::Star)?;
        let alias = if self.eat_ident("as") {
            Some(self.module_export_name()?.0)
        } else {
            None
        };
        self.expect_ident("from")?;
        let (source, _) = self.string_name()?;
        let with_type = self.parse_import_attributes()?;
        self.expect_semi()?;
        Ok(Stmt::Export(ExportDecl::All { alias, source, with_type }, self.finish(start)))
    }

    /// `export { a, b as c } [from "m"];` (at `{`); `None` when nothing remains
    /// once `type` specifiers are dropped.
    fn parse_export_clause(&mut self, start: Span, type_only: bool) -> PResult<Option<Stmt<'a>>> {
        self.expect(&TokenKind::LBrace)?;
        let mut specifiers = BumpVec::new_in(self.arena);
        let mut local_refs = Vec::new();
        let mut string_local = None;
        let empty_clause = self.at(&TokenKind::RBrace);
        while !self.at(&TokenKind::RBrace) {
            let spec_start = self.span();
            let is_type = self.at_ident("type") && self.is_specifier_type_modifier();
            if is_type {
                self.typescript_only("type-only specifiers")?;
                self.advance();
            }
            let local_index = self.pos;
            let (local, local_span, is_string) = self.module_export_name()?;
            let exported = if self.eat_ident("as") {
                self.module_export_name()?.0
            } else {
                local
            };
            if !is_type {
                if is_string {
                    string_local = string_local.or(Some(local_span));
                } else if self.is_typescript() {
                    local_refs.push(local_index);
                }
                specifiers.push(ExportSpecifier {
                    local,
                    exported,
                    span: self.finish(spec_start),
                });
            }
            if !self.at(&TokenKind::RBrace) {
                self.expect(&TokenKind::Comma)?;
            }
        }
        self.advance();
        let source = if self.eat_ident("from") {
            Some(self.string_name()?.0)
        } else {
            None
        };
        if source.is_none() {
            if let Some(span) = string_local {
                return Err(CompileError::at(
                    "a string export name needs a `from` clause",
                    span,
                ));
            }
            self.value_refs.extend(local_refs);
        }
        let with_type = if source.is_some() { self.parse_import_attributes()? } else { None };
        self.expect_semi()?;
        // Only a syntactically empty `export {} from "m"` loads `m` for effects.
        // An all-type re-export has no runtime request at all.
        if type_only || (specifiers.is_empty() && (!empty_clause || source.is_none())) {
            return Ok(None);
        }
        Ok(Some(Stmt::Export(
            ExportDecl::Named {
                decl: None,
                specifiers: specifiers.into_bump_slice(),
                source,
                with_type,
            },
            self.finish(start),
        )))
    }

    /// `export default …` (at `default`).
    fn parse_export_default(&mut self, start: Span) -> PResult<Option<Stmt<'a>>> {
        if self.mode != Mode::Module && !self.ambient {
            return Err(self.error_here("`export default` is only valid in modules"));
        }
        self.advance();
        let decl_start = self.span();
        let async_function = self.at_ident("async")
            && self.peek_nth(1) == &TokenKind::Function
            && !self.nth_newline(1);
        if self.at(&TokenKind::Function) || async_function {
            let is_async = self.eat_ident("async");
            self.advance();
            let is_generator = self.eat(&TokenKind::Star);
            let name = if self.is_binding_ident(self.peek()) {
                Some(self.binding_ident()?.0)
            } else {
                None
            };
            let Some((params, body)) = self.parse_function_rest(is_async, is_generator)? else {
                self.expect_semi()?;
                return Ok(None);
            };
            let func = FuncExpr {
                name,
                params,
                body,
                is_async,
                is_generator,
                span: self.finish(decl_start),
            };
            return Ok(Some(Stmt::Export(ExportDecl::DefaultFunc(func), self.finish(start))));
        }
        let abstract_class = self.at_ident("abstract")
            && self.peek_nth(1) == &TokenKind::Class
            && !self.nth_newline(1);
        if self.at(&TokenKind::Class) || abstract_class {
            if abstract_class {
                self.typescript_only("abstract classes")?;
                self.advance();
            }
            let parts = self.parse_class(decl_start, false)?;
            let class = ClassExpr {
                name: parts.name,
                super_class: parts.super_class,
                members: parts.members,
                span: parts.span,
            };
            return Ok(Some(Stmt::Export(ExportDecl::DefaultClass(class), self.finish(start))));
        }
        if self.at_ident("interface")
            && matches!(self.peek_nth(1), TokenKind::Ident(_))
            && !self.nth_newline(1)
        {
            return self.skip_interface().map(|()| None);
        }
        let expr = self.with_in(true, Self::parse_assignment)?;
        self.expect_semi()?;
        Ok(Some(Stmt::Export(
            ExportDecl::DefaultExpr(node(self.arena, expr)),
            self.finish(start),
        )))
    }
}
