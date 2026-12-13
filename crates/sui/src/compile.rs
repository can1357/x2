//! Compiles `.sui` source text into [`CompiledSui`].

use std::fmt;

use crate::ast::{Attr, ElementKind, ElementNode, ScriptLang, Span, SuiAst, TemplateNode};
use crate::dedent::{DedentedScript, dedent_script};
use crate::host::RetentionMode;
use crate::parser::{ParseError, parse_sui};
use crate::template::{
    BlueprintKind, BlueprintNode, CompiledExpr, CompiledScript, CompiledSui, CompiledTemplate,
    ControlBlock, DirectiveKind, DirectiveSpec, NodeRef, PatchKind, PatchSlot, PropSpec,
    StyleAsset,
};

/// Compilation error for a `.sui` component (syntax or lowering error with exact `.sui` location).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileError {
    /// Source file path.
    pub file: String,
    /// 1-based line number in the `.sui` file.
    pub line: u32,
    /// 1-based column number in the `.sui` file.
    pub col: u32,
    /// Error message.
    pub message: String,
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}: {}",
            self.file, self.line, self.col, self.message
        )
    }
}

impl std::error::Error for CompileError {}

impl CompileError {
    fn from_parse(file: &str, err: ParseError) -> Self {
        Self {
            file: file.to_owned(),
            line: err.line,
            col: err.col,
            message: err.message,
        }
    }

    fn at(file: &str, span: Span, message: impl Into<String>) -> Self {
        Self {
            file: file.to_owned(),
            line: span.line,
            col: span.col,
            message: message.into(),
        }
    }
}

/// Parses and lowers a `.sui` single-file component into a [`CompiledSui`] IR.
pub fn compile_sui(path: &str, source: &str) -> Result<CompiledSui, CompileError> {
    let ast = parse_sui(source).map_err(|e| CompileError::from_parse(path, e))?;
    lower_ast(path, &ast)
}

/// Lowers a parsed [`SuiAst`] into [`CompiledSui`].
pub fn lower_ast(path: &str, ast: &SuiAst) -> Result<CompiledSui, CompileError> {
    let scope = ast
        .frontmatter
        .get("id")
        .cloned()
        .unwrap_or_else(|| normalize_scope(path));

    let lang = ast.script.as_ref().map_or(ScriptLang::Python, |s| s.lang);

    let script = if let Some(sb) = &ast.script {
        let dedented = dedent_script(&sb.raw_source, sb.start_line, true);
        // Validate syntax upfront so hot reload reports exact `.sui` line errors before touching
        // live instances!
        validate_script(path, sb.lang, &dedented)?;
        Some(CompiledScript {
            lang: sb.lang,
            content_hash: fast_hash::hash_of(&dedented.source),
            source: dedented.source,
            start_line: sb.start_line,
        })
    } else {
        None
    };

    let ctx = LowerCtx { path, lang };
    let template = lower_template(&ctx, &ast.template)?;
    let template_hash = hash_template(&template);

    let style = ast.style.as_ref().map(|st| StyleAsset {
        content_hash: fast_hash::hash_of(&st.source),
        css: st.source.clone(),
        scope: scope.clone(),
    });

    Ok(CompiledSui {
        path: path.to_owned(),
        scope,
        frontmatter: ast.frontmatter.clone(),
        script,
        template,
        template_hash,
        style,
    })
}

struct LowerCtx<'a> {
    path: &'a str,
    lang: ScriptLang,
}

impl LowerCtx<'_> {
    fn compile_expr(&self, source: &str, span: Span) -> Result<CompiledExpr, CompileError> {
        validate_expr(self.path, self.lang, source, span)?;
        Ok(CompiledExpr {
            has_call: expr_has_call(source),
            source: source.to_owned(),
            line: span.line,
        })
    }
}

fn validate_script(
    path: &str,
    lang: ScriptLang,
    dedented: &DedentedScript,
) -> Result<(), CompileError> {
    let source = &dedented.source;
    match lang {
        ScriptLang::Python => {
            if let Err(err) = frontend::parse::parse(source, frontend::ast::Mode::Module) {
                let (span_line, span_col) = offset_to_line_col(source, err.span.lo as usize);
                let line = if err.line > 0 { err.line } else { span_line };
                let col = dedented.sui_col(line, span_col);
                return Err(CompileError {
                    file: path.to_owned(),
                    line: dedented.sui_line(line),
                    col,
                    message: format!("Python {}: {}", err.kind.name(), err.message),
                });
            }
        }
        ScriptLang::TypeScript => {
            if let Err(err) =
                ts::compile_module_with_dialect(source, path, ts::Dialect::TypeScript, None)
            {
                let line = dedented.sui_line(err.line);
                let col = dedented.sui_col(err.line, err.column);
                return Err(CompileError {
                    file: path.to_owned(),
                    line,
                    col,
                    message: format!("TypeScript syntax error: {}", err.message),
                });
            }
        }
    }
    Ok(())
}

fn validate_expr(
    path: &str,
    lang: ScriptLang,
    expr: &str,
    span: Span,
) -> Result<(), CompileError> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err(CompileError::at(path, span, "empty template expression"));
    }
    match lang {
        ScriptLang::Python => {
            if let Err(err) = frontend::parse::parse(trimmed, frontend::ast::Mode::Expression) {
                let (rel_line, rel_col) = offset_to_line_col(trimmed, err.span.lo as usize);
                let eff_rel_line = if err.line > 0 { err.line } else { rel_line };
                let line = span.line.saturating_add(eff_rel_line.saturating_sub(1));
                let col = if eff_rel_line <= 1 {
                    span.col.saturating_add(rel_col.saturating_sub(1))
                } else {
                    rel_col
                };
                return Err(CompileError {
                    file: path.to_owned(),
                    line,
                    col,
                    message: format!(
                        "invalid Python expression `{trimmed}`: {}: {}",
                        err.kind.name(),
                        err.message
                    ),
                });
            }
        }
        ScriptLang::TypeScript => {
            let wrapped = format!("({trimmed})");
            if let Err(err) = ts::compile(&wrapped, path, ts::Mode::Script, ts::Dialect::TypeScript)
            {
                let line = span.line.saturating_add(err.line.saturating_sub(1));
                let col = if err.line <= 1 {
                    // Subtract 1 for the synthetic leading `(`.
                    span.col.saturating_add(err.column.saturating_sub(2))
                } else {
                    err.column
                };
                return Err(CompileError {
                    file: path.to_owned(),
                    line,
                    col,
                    message: format!(
                        "invalid TypeScript expression `{trimmed}`: {}",
                        err.message
                    ),
                });
            }
        }
    }
    Ok(())
}

fn offset_to_line_col(src: &str, byte_offset: usize) -> (u32, u32) {
    let clamped = byte_offset.min(src.len());
    let mut line = 1u32;
    let mut col = 1u32;
    for &b in &src.as_bytes()[..clamped] {
        if b == b'\n' {
            line += 1;
            col = 1;
        } else if (b & 0xC0) != 0x80 {
            col += 1;
        }
    }
    (line, col)
}

fn normalize_scope(path: &str) -> String {
    let base = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .trim_end_matches(".sui");
    let mut out = String::with_capacity(base.len() + 4);
    out.push_str("sui-");
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    out
}

/// Heuristic check for whether an expression invokes a function call (e.g. `visible()`,
/// `doubled()`, `items.filter(...)`, `fns[0]()`) and thus benefits from automatic `MemoNode`
/// caching, while ignoring parenthesized keyword expressions like `not (a)` or `x in (1, 2)`.
fn expr_has_call(src: &str) -> bool {
    let bytes = src.as_bytes();
    let mut prev_callable = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            let triple =
                b != b'`' && bytes.get(i + 1) == Some(&b) && bytes.get(i + 2) == Some(&b);
            i += if triple { 3 } else { 1 };
            while i < bytes.len() {
                let c = bytes[i];
                if c == b'\\' {
                    i += 1;
                    if let Some(ch) = src[i..].chars().next() {
                        i += ch.len_utf8();
                    }
                    continue;
                }
                if triple {
                    if c == b && bytes.get(i + 1) == Some(&b) && bytes.get(i + 2) == Some(&b) {
                        i += 3;
                        break;
                    }
                } else if c == b {
                    i += 1;
                    break;
                }
                i += 1;
            }
            prev_callable = false;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &src[start..i];
            prev_callable = !is_non_callable_keyword(ident);
            continue;
        }
        match b {
            b'(' if prev_callable => return true,
            b')' | b']' => prev_callable = true,
            c if c.is_ascii_whitespace() => {}
            _ => prev_callable = false,
        }
        i += 1;
    }
    false
}

fn is_non_callable_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "if" | "elif"
            | "else"
            | "and"
            | "or"
            | "not"
            | "in"
            | "is"
            | "for"
            | "while"
            | "return"
            | "yield"
            | "await"
            | "lambda"
            | "as"
            | "from"
            | "import"
            | "assert"
            | "del"
            | "raise"
            | "typeof"
            | "void"
            | "delete"
            | "new"
            | "throw"
            | "of"
            | "case"
            | "instanceof"
    )
}

fn lower_template(
    ctx: &LowerCtx<'_>,
    nodes: &[TemplateNode],
) -> Result<CompiledTemplate, CompileError> {
    let mut tpl = CompiledTemplate::default();
    for node in nodes {
        let child_ref = lower_node(ctx, &mut tpl, node)?;
        tpl.roots.push(child_ref);
    }
    Ok(tpl)
}

fn lower_node(
    ctx: &LowerCtx<'_>,
    tpl: &mut CompiledTemplate,
    node: &TemplateNode,
) -> Result<NodeRef, CompileError> {
    match node {
        TemplateNode::Text(text) => {
            let id = tpl.nodes.len() as u32;
            tpl.nodes.push(BlueprintNode {
                kind: BlueprintKind::Text(text.clone()),
                static_classes: Vec::new(),
                static_attrs: Vec::new(),
                part: None,
                key_scope: None,
                retain: RetentionMode::None,
                children: Vec::new(),
            });
            Ok(NodeRef::Blueprint(id))
        }
        TemplateNode::Interpolation {
            expr,
            format_spec,
            span,
        } => {
            let compiled_expr = ctx.compile_expr(expr, *span)?;
            let id = tpl.nodes.len() as u32;
            tpl.nodes.push(BlueprintNode {
                kind: BlueprintKind::Text(String::new()),
                static_classes: Vec::new(),
                static_attrs: Vec::new(),
                part: None,
                key_scope: None,
                retain: RetentionMode::None,
                children: Vec::new(),
            });
            tpl.slots.push(PatchSlot {
                target_node: id,
                kind: PatchKind::Text {
                    format_spec: format_spec.clone(),
                },
                expr: compiled_expr,
            });
            Ok(NodeRef::Blueprint(id))
        }
        TemplateNode::Element(el) => lower_element(ctx, tpl, el),
        TemplateNode::If {
            branches,
            else_branch,
        } => {
            let mut compiled_branches = Vec::with_capacity(branches.len());
            for (cond, body, span) in branches {
                compiled_branches.push((ctx.compile_expr(cond, *span)?, lower_template(ctx, body)?));
            }
            let else_template = if else_branch.is_empty() {
                None
            } else {
                Some(lower_template(ctx, else_branch)?)
            };
            let id = tpl.blocks.len() as u32;
            tpl.blocks.push(ControlBlock::If {
                branches: compiled_branches,
                else_template,
            });
            Ok(NodeRef::Block(id))
        }
        TemplateNode::Match {
            subject,
            cases,
            span,
        } => {
            let compiled_subject = ctx.compile_expr(subject, *span)?;
            let mut compiled_cases = Vec::with_capacity(cases.len());
            for (pat, body, cspan) in cases {
                let pat_expr = if pat.trim() == "_" {
                    None
                } else {
                    Some(ctx.compile_expr(pat, *cspan)?)
                };
                compiled_cases.push((pat_expr, lower_template(ctx, body)?));
            }
            let id = tpl.blocks.len() as u32;
            tpl.blocks.push(ControlBlock::Match {
                subject: compiled_subject,
                cases: compiled_cases,
            });
            Ok(NodeRef::Block(id))
        }
        TemplateNode::Each {
            iterable,
            item_var,
            index_var,
            key_expr,
            body,
            empty,
            span,
        } => {
            let compiled_iterable = ctx.compile_expr(iterable, *span)?;
            let compiled_key = match key_expr.as_deref() {
                Some(k) => Some(ctx.compile_expr(k, *span)?),
                None => None,
            };
            let compiled_body = lower_template(ctx, body)?;
            let compiled_empty = if empty.is_empty() {
                None
            } else {
                Some(lower_template(ctx, empty)?)
            };
            let id = tpl.blocks.len() as u32;
            tpl.blocks.push(ControlBlock::Each {
                iterable: compiled_iterable,
                item_var: item_var.clone(),
                index_var: index_var.clone(),
                key_expr: compiled_key,
                body: compiled_body,
                empty: compiled_empty,
            });
            Ok(NodeRef::Block(id))
        }
        TemplateNode::Memo {
            key_expr,
            body,
            span,
        } => {
            let compiled_key = ctx.compile_expr(key_expr, *span)?;
            let compiled_body = lower_template(ctx, body)?;
            let id = tpl.blocks.len() as u32;
            tpl.blocks.push(ControlBlock::Memo {
                key_expr: compiled_key,
                body: compiled_body,
            });
            Ok(NodeRef::Block(id))
        }
    }
}

fn lower_props(ctx: &LowerCtx<'_>, attrs: &[Attr]) -> Result<Vec<PropSpec>, CompileError> {
    let mut props = Vec::new();
    for attr in attrs {
        match attr {
            Attr::Static { name, value } => props.push(PropSpec::Static {
                name: name.clone(),
                value: value.clone(),
            }),
            Attr::Dynamic { name, expr, span } => props.push(PropSpec::Dynamic {
                name: name.clone(),
                expr: ctx.compile_expr(expr, *span)?,
            }),
            Attr::Event {
                event, expr, span, ..
            } => props.push(PropSpec::Event {
                event: event.clone(),
                handler: ctx.compile_expr(expr, *span)?,
            }),
            Attr::Ref { expr, span } => props.push(PropSpec::Dynamic {
                name: "ref".to_owned(),
                expr: ctx.compile_expr(expr, *span)?,
            }),
            Attr::BindValue { expr, span, .. } => props.push(PropSpec::Dynamic {
                name: "value".to_owned(),
                expr: ctx.compile_expr(expr, *span)?,
            }),
            Attr::BindChecked { expr, span } => props.push(PropSpec::Dynamic {
                name: "checked".to_owned(),
                expr: ctx.compile_expr(expr, *span)?,
            }),
            Attr::ClassToggle { .. }
            | Attr::StyleProp { .. }
            | Attr::Animate { .. }
            | Attr::Exit { .. }
            | Attr::Use { .. } => {}
        }
    }
    Ok(props)
}

fn find_attr_expr(
    ctx: &LowerCtx<'_>,
    attrs: &[Attr],
    target: &str,
    fallback_span: Span,
) -> Result<Option<CompiledExpr>, CompileError> {
    for attr in attrs {
        match attr {
            Attr::Dynamic { name, expr, span } if name == target => {
                return Ok(Some(ctx.compile_expr(expr, *span)?));
            }
            Attr::Static { name, value } if name == target => {
                return Ok(Some(ctx.compile_expr(value, fallback_span)?));
            }
            _ => {}
        }
    }
    Ok(None)
}

fn lower_element(
    ctx: &LowerCtx<'_>,
    tpl: &mut CompiledTemplate,
    el: &ElementNode,
) -> Result<NodeRef, CompileError> {
    match &el.kind {
        ElementKind::Component(name) => {
            let props = lower_props(ctx, &el.attrs)?;
            let children = if el.children.is_empty() {
                None
            } else {
                Some(lower_template(ctx, &el.children)?)
            };
            let id = tpl.blocks.len() as u32;
            tpl.blocks.push(ControlBlock::Component {
                name: name.clone(),
                props,
                children,
            });
            return Ok(NodeRef::Block(id));
        }
        ElementKind::Slot(name) => {
            let fallback = if el.children.is_empty() {
                None
            } else {
                Some(lower_template(ctx, &el.children)?)
            };
            let id = tpl.blocks.len() as u32;
            tpl.blocks.push(ControlBlock::Slot {
                name: name.clone(),
                fallback,
            });
            return Ok(NodeRef::Block(id));
        }
        ElementKind::VList {
            item_var,
            index_var,
            key_expr,
        }
        | ElementKind::VGrid {
            item_var,
            index_var,
            key_expr,
        } => {
            let is_grid = matches!(el.kind, ElementKind::VGrid { .. });
            let source = match find_attr_expr(ctx, &el.attrs, "source", el.span)?
                .or(find_attr_expr(ctx, &el.attrs, "items", el.span)?)
            {
                Some(s) => s,
                None => CompiledExpr {
                    source: "[]".to_owned(),
                    line: el.span.line,
                    has_call: false,
                },
            };
            let stride = find_attr_expr(ctx, &el.attrs, "stride", el.span)?
                .or(find_attr_expr(ctx, &el.attrs, "item-height", el.span)?);
            let overscan = find_attr_expr(ctx, &el.attrs, "overscan", el.span)?;
            let pin = find_attr_expr(ctx, &el.attrs, "pin", el.span)?;
            let compiled_key = match key_expr.as_deref() {
                Some(k) => Some(ctx.compile_expr(k, el.span)?),
                None => None,
            };
            let body = lower_template(ctx, &el.children)?;
            let id = tpl.blocks.len() as u32;
            tpl.blocks.push(ControlBlock::VList {
                is_grid,
                source,
                stride,
                overscan,
                pin,
                item_var: item_var.clone(),
                index_var: index_var.clone(),
                key_expr: compiled_key,
                body,
            });
            return Ok(NodeRef::Block(id));
        }
        ElementKind::Layer => {
            let props = lower_props(ctx, &el.attrs)?;
            let body = lower_template(ctx, &el.children)?;
            let id = tpl.blocks.len() as u32;
            tpl.blocks.push(ControlBlock::Layer { props, body });
            return Ok(NodeRef::Block(id));
        }
        ElementKind::Split => {
            let props = lower_props(ctx, &el.attrs)?;
            let body = lower_template(ctx, &el.children)?;
            let id = tpl.blocks.len() as u32;
            tpl.blocks.push(ControlBlock::Split { props, body });
            return Ok(NodeRef::Block(id));
        }
        ElementKind::Canvas => {
            let props = lower_props(ctx, &el.attrs)?;
            let body = lower_template(ctx, &el.children)?;
            let id = tpl.blocks.len() as u32;
            tpl.blocks.push(ControlBlock::Canvas { props, body });
            return Ok(NodeRef::Block(id));
        }
        ElementKind::Embed => {
            let kind = el
                .attrs
                .iter()
                .find_map(|a| match a {
                    Attr::Static { name, value } if name == "kind" => Some(value.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            let props = lower_props(ctx, &el.attrs)?;
            let id = tpl.blocks.len() as u32;
            tpl.blocks.push(ControlBlock::Embed { kind, props });
            return Ok(NodeRef::Block(id));
        }
        ElementKind::Html(_) | ElementKind::Icon { .. } => {}
    }

    let id = tpl.nodes.len() as u32;
    let kind = match &el.kind {
        ElementKind::Html(tag) => BlueprintKind::Element(tag.clone()),
        ElementKind::Icon {
            name_or_expr,
            dynamic,
        } => {
            if *dynamic {
                let compiled_expr = ctx.compile_expr(name_or_expr, el.span)?;
                tpl.slots.push(PatchSlot {
                    target_node: id,
                    kind: PatchKind::IconName,
                    expr: compiled_expr,
                });
                BlueprintKind::Icon(String::new())
            } else {
                BlueprintKind::Icon(name_or_expr.clone())
            }
        }
        _ => unreachable!(),
    };

    let mut static_classes = Vec::new();
    let mut static_attrs = Vec::new();
    let mut part = None;
    let mut key_scope = None;
    let mut retain = RetentionMode::None;

    for attr in &el.attrs {
        match attr {
            Attr::Static { name, value } => match name.as_str() {
                "class" => {
                    for cls in value.split_whitespace() {
                        static_classes.push(cls.to_owned());
                    }
                }
                "part" => part = Some(value.clone()),
                "key-scope" => key_scope = Some(value.clone()),
                "retain" => {
                    retain = match value.as_str() {
                        "fragment" | "alive" => RetentionMode::Fragment,
                        "windowed" | "scroll" => RetentionMode::Windowed,
                        "none" => RetentionMode::None,
                        other => {
                            return Err(CompileError::at(
                                ctx.path,
                                el.span,
                                format!(
                                    "invalid `retain=\"{other}\"` (expected `fragment`, `windowed`, `alive`, `scroll`, or `none`)"
                                ),
                            ));
                        }
                    };
                }
                _ => static_attrs.push((name.clone(), value.clone())),
            },
            Attr::Dynamic { name, expr, span } => {
                let compiled = ctx.compile_expr(expr, *span)?;
                tpl.slots.push(PatchSlot {
                    target_node: id,
                    kind: PatchKind::Attr(name.clone()),
                    expr: compiled,
                });
            }
            Attr::ClassToggle { class, expr, span } => {
                let compiled = ctx.compile_expr(expr, *span)?;
                tpl.slots.push(PatchSlot {
                    target_node: id,
                    kind: PatchKind::ClassToggle(class.clone()),
                    expr: compiled,
                });
            }
            Attr::StyleProp { prop, expr, span } => {
                let compiled = ctx.compile_expr(expr, *span)?;
                tpl.slots.push(PatchSlot {
                    target_node: id,
                    kind: PatchKind::StyleProp(prop.clone()),
                    expr: compiled,
                });
            }
            Attr::BindValue {
                expr,
                debounce_ms,
                span,
            } => {
                let compiled = ctx.compile_expr(expr, *span)?;
                tpl.slots.push(PatchSlot {
                    target_node: id,
                    kind: PatchKind::BindValue {
                        debounce_ms: *debounce_ms,
                    },
                    expr: compiled,
                });
                tpl.directives.push(DirectiveSpec {
                    target_node: id,
                    kind: DirectiveKind::BindValueWrite {
                        target: expr.clone(),
                        debounce_ms: *debounce_ms,
                    },
                });
            }
            Attr::BindChecked { expr, span } => {
                let compiled = ctx.compile_expr(expr, *span)?;
                tpl.slots.push(PatchSlot {
                    target_node: id,
                    kind: PatchKind::Attr("checked".to_owned()),
                    expr: compiled,
                });
                tpl.directives.push(DirectiveSpec {
                    target_node: id,
                    kind: DirectiveKind::BindValueWrite {
                        target: expr.clone(),
                        debounce_ms: 0,
                    },
                });
            }
            Attr::Ref { expr, span } => {
                validate_expr(ctx.path, ctx.lang, expr, *span)?;
                tpl.directives.push(DirectiveSpec {
                    target_node: id,
                    kind: DirectiveKind::Ref {
                        target: expr.clone(),
                    },
                });
            }
            Attr::Event {
                event,
                modifiers,
                expr,
                span,
            } => {
                let compiled = ctx.compile_expr(expr, *span)?;
                tpl.directives.push(DirectiveSpec {
                    target_node: id,
                    kind: DirectiveKind::Event {
                        event: event.clone(),
                        modifiers: *modifiers,
                        handler: compiled,
                    },
                });
            }
            Attr::Animate { kind, expr, span } => {
                let compiled = ctx.compile_expr(expr, *span)?;
                let dk = match kind.as_str() {
                    "flip" => DirectiveKind::Flip(compiled),
                    "glide" => DirectiveKind::Glide(compiled),
                    other => {
                        return Err(CompileError::at(
                            ctx.path,
                            *span,
                            format!("unknown animation directive `animate:{other}`"),
                        ));
                    }
                };
                tpl.directives.push(DirectiveSpec {
                    target_node: id,
                    kind: dk,
                });
            }
            Attr::Exit {
                is_class,
                value,
                is_expr,
                span,
            } => {
                if *is_expr {
                    validate_expr(ctx.path, ctx.lang, value, *span)?;
                }
                tpl.directives.push(DirectiveSpec {
                    target_node: id,
                    kind: DirectiveKind::Exit {
                        is_class: *is_class,
                        value: value.clone(),
                        is_expr: *is_expr,
                    },
                });
            }
            Attr::Use { kind, expr, span } => {
                let compiled = match expr.as_deref() {
                    Some(e) => Some(ctx.compile_expr(e, *span)?),
                    None => None,
                };
                let dk = match kind.as_str() {
                    "drag" => DirectiveKind::Drag(compiled),
                    "drop" => DirectiveKind::Drop(compiled),
                    "swipe" => DirectiveKind::Swipe(compiled),
                    "follow" => DirectiveKind::Follow(compiled),
                    "preserve-focus" => DirectiveKind::PreserveFocus,
                    other => {
                        return Err(CompileError::at(
                            ctx.path,
                            *span,
                            format!("unknown `use:` directive `use:{other}`"),
                        ));
                    }
                };
                tpl.directives.push(DirectiveSpec {
                    target_node: id,
                    kind: dk,
                });
            }
        }
    }

    // Reserve this blueprint slot before recursing into children so indices stay stable.
    tpl.nodes.push(BlueprintNode {
        kind,
        static_classes,
        static_attrs,
        part,
        key_scope,
        retain,
        children: Vec::new(),
    });

    let mut children = Vec::with_capacity(el.children.len());
    for child in &el.children {
        children.push(lower_node(ctx, tpl, child)?);
    }
    tpl.nodes[id as usize].children = children;
    Ok(NodeRef::Blueprint(id))
}

fn hash_template(tpl: &CompiledTemplate) -> u64 {
    // Deterministic hash via binary serialization of a minimal wrapper.
    let stub = CompiledSui {
        path: String::new(),
        scope: String::new(),
        frontmatter: Default::default(),
        script: None,
        template: tpl.clone(),
        template_hash: 0,
        style: None,
    };
    fast_hash::hash_of(&stub.to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_and_roundtrips_binary_serialization() {
        let src = r#"---
slot: "pane.body"
id: "demo.counter"
---
<script>
    count = 0
    def doubled():
        return count * 2
</script>
<div class="box" key-scope="cards" retain="fragment">
    <span>{count} ({doubled():.0f})</span>
    <button on:click|stop|prevent={inc}>+</button>
</div>
<style>
    .box { padding: 8px; }
</style>
"#;
        let compiled = compile_sui("demo/counter.sui", src).expect("compile_sui");
        assert_eq!(compiled.scope, "demo.counter");
        assert_eq!(compiled.template.slots.len(), 2);
        assert!(!compiled.template.slots[0].expr.has_call);
        assert!(compiled.template.slots[1].expr.has_call);

        let bytes = compiled.to_bytes();
        let decoded = CompiledSui::from_bytes(&bytes).expect("from_bytes");
        assert_eq!(compiled, decoded);
    }

    #[test]
    fn compiles_typescript_component_and_validates_ts_expressions() {
        let src = r#"
<script lang="ts">
    let count: number = 0;
    const doubled = (): number => count * 2;
</script>
<div {count}>
    <span>{count ?? 0:04d}</span>
    <span>{doubled():.1f}</span>
    <button on:click={() => count + 1}>Inc</button>
</div>
"#;
        let compiled = compile_sui("demo/ts_counter.sui", src).expect("compile TS .sui");
        assert_eq!(
            compiled.script.as_ref().expect("script").lang,
            ScriptLang::TypeScript
        );
        assert_eq!(compiled.template.slots.len(), 3);
        let bytes = compiled.to_bytes();
        assert_eq!(CompiledSui::from_bytes(&bytes).expect("decode"), compiled);
    }

    #[test]
    fn reports_exact_sui_line_on_python_syntax_error() {
        let src = "<script>\n\tx = 1\n\tdef broken(:\n\t\tpass\n</script>\n<div/>\n";
        let err = compile_sui("bad.sui", src).expect_err("should fail");
        assert_eq!(err.file, "bad.sui");
        assert_eq!(err.line, 3);
    }

    #[test]
    fn reports_exact_sui_line_on_typescript_syntax_error() {
        let src = "<script lang=\"ts\">\n  const a = 1;\n  const b = (;\n</script>\n<div/>\n";
        let err = compile_sui("bad_ts.sui", src).expect_err("should fail");
        assert_eq!(err.file, "bad_ts.sui");
        assert_eq!(err.line, 3);
        assert!(err.message.contains("TypeScript"));
    }

    #[test]
    fn reports_exact_sui_line_on_invalid_template_expressions() {
        // Broken Python interpolation on line 4
        let py_src = "<script>\n  x = 1\n</script>\n<div>{1 + }</div>\n";
        let err = compile_sui("expr.sui", py_src).expect_err("bad py expr");
        assert_eq!(err.line, 4);
        assert!(err.message.contains("invalid Python expression"));

        // Broken Python condition in {#if} on line 2
        let if_src = "<div>\n  {#if a == }\n    <p>x</p>\n  {/if}\n</div>\n";
        let err = compile_sui("if.sui", if_src).expect_err("bad if expr");
        assert_eq!(err.line, 2);

        // Broken TS expression on line 4
        let ts_src = "<script lang=\"ts\">\n  let x = 1;\n</script>\n<div>{x + * 2}</div>\n";
        let err = compile_sui("ts_expr.sui", ts_src).expect_err("bad ts expr");
        assert_eq!(err.line, 4);
        assert!(err.message.contains("invalid TypeScript expression"));
    }

    #[test]
    fn lowers_bind_checked_shorthand_and_retain_modes() {
        let src = r#"
<div retain="alive" {title}>
    <section retain="scroll">
        <input type="checkbox" bind:checked={done}/>
    </section>
    <footer retain="none"/>
</div>
"#;
        let compiled = compile_sui("form.sui", src).expect("compile");
        assert_eq!(compiled.template.nodes[0].retain, RetentionMode::Fragment);
        assert_eq!(compiled.template.nodes[1].retain, RetentionMode::Windowed);
        assert_eq!(compiled.template.nodes[3].retain, RetentionMode::None);
        assert!(compiled.template.slots.iter().any(|s| {
            s.target_node == 0 && matches!(&s.kind, PatchKind::Attr(a) if a == "title")
        }));
        assert!(compiled.template.slots.iter().any(|s| {
            s.target_node == 2 && matches!(&s.kind, PatchKind::Attr(a) if a == "checked")
        }));
        assert!(compiled.template.directives.iter().any(|d| {
            d.target_node == 2
                && matches!(&d.kind, DirectiveKind::BindValueWrite { target, debounce_ms: 0 } if target == "done")
        }));

        // Invalid retain value errors with exact line
        let err = compile_sui("bad_retain.sui", "\n<div retain=\"bogus\"/>")
            .expect_err("bad retain");
        assert_eq!(err.line, 2);
        assert!(err.message.contains("retain"));

        // Unknown use: directive errors with exact line
        let err = compile_sui("bad_use.sui", "\n\n<div use:bogus={1}/>").expect_err("bad use");
        assert_eq!(err.line, 3);
        assert!(err.message.contains("use:bogus"));
    }

    #[test]
    fn expr_has_call_distinguishes_calls_from_keywords_and_strings() {
        assert!(expr_has_call("doubled()"));
        assert!(expr_has_call("len(items) == 0"));
        assert!(expr_has_call("items.filter(fn)"));
        assert!(expr_has_call("handlers[0]()"));
        assert!(expr_has_call("(get_fn())()"));
        assert!(!expr_has_call("count + 1"));
        assert!(!expr_has_call("not (a and b)"));
        assert!(!expr_has_call("x in (1, 2, 3)"));
        assert!(!expr_has_call("(a + b) if (c) else (d)"));
        assert!(!expr_has_call(r#""""foo()""""#));
        assert!(!expr_has_call(r#"'bar()'"#));
    }
}
