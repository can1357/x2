//! Single-pass `.sui` single-file component lexer and parser.

use std::collections::BTreeMap;
use std::fmt;

use crate::ast::{
    Attr, ElementKind, ElementNode, ScriptBlock, ScriptLang, Span, StyleBlock, SuiAst, TemplateNode,
};
use crate::host::EventModifiers;

/// Syntax error produced while parsing a `.sui` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    /// Human-readable error message.
    pub message: String,
    /// 1-based line number in the `.sui` source.
    pub line: u32,
    /// 1-based column number in the `.sui` source.
    pub col: u32,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.col, self.message)
    }
}

impl std::error::Error for ParseError {}

/// Parses a complete `.sui` source file into a [`SuiAst`].
pub fn parse_sui(source: &str) -> Result<SuiAst, ParseError> {
    let source = source.strip_prefix('\u{FEFF}').unwrap_or(source);
    let mut parser = Parser::new(source);
    parser.parse_document()
}

/// HTML/SVG void elements that do not require a closing tag when written without `/>`.
fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: u32,
    col: u32,
}

impl<'a> Parser<'a> {
    const fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    const fn eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn starts_with(&self, s: &str) -> bool {
        self.rest().starts_with(s)
    }

    const fn span_here(&self) -> Span {
        Span {
            start: self.pos,
            end: self.pos,
            line: self.line,
            col: self.col,
        }
    }

    fn err(&self, message: impl Into<String>) -> ParseError {
        ParseError {
            message: message.into(),
            line: self.line,
            col: self.col,
        }
    }

    fn err_at(span: Span, message: impl Into<String>) -> ParseError {
        ParseError {
            message: message.into(),
            line: span.line,
            col: span.col,
        }
    }

    fn advance(&mut self, n: usize) {
        let end = (self.pos + n).min(self.bytes.len());
        for &b in &self.bytes[self.pos..end] {
            if b == b'\n' {
                self.line += 1;
                self.col = 1;
            } else if (b & 0xC0) != 0x80 {
                // Count UTF-8 leading bytes so columns are 1-based Unicode scalar positions.
                self.col += 1;
            }
        }
        self.pos = end;
    }

    fn advance_char(&mut self) -> Option<char> {
        let ch = self.rest().chars().next()?;
        self.advance(ch.len_utf8());
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace() {
                self.advance(1);
            } else {
                break;
            }
        }
    }

    fn skip_ws_and_comments(&mut self) -> Result<(), ParseError> {
        loop {
            self.skip_ws();
            if self.starts_with("<!--") {
                self.skip_html_comment()?;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn parse_document(&mut self) -> Result<SuiAst, ParseError> {
        let mut frontmatter = BTreeMap::new();
        let mut script: Option<ScriptBlock> = None;
        let mut style: Option<StyleBlock> = None;
        let mut template = Vec::new();
        let mut seen_template_block = false;

        // Optional leading YAML-subset frontmatter `--- ... ---`.
        self.skip_ws();
        if self.starts_with("---") && self.is_frontmatter_fence(3) {
            self.parse_frontmatter(&mut frontmatter)?;
        }

        while !self.eof() {
            if self.starts_with("<!--") {
                self.skip_html_comment()?;
                continue;
            }
            if self.starts_with("<script") && self.is_tag_boundary(7) {
                if script.is_some() {
                    return Err(self.err("duplicate <script> block in .sui component"));
                }
                script = Some(self.parse_script_block()?);
                continue;
            }
            if self.starts_with("<style") && self.is_tag_boundary(6) {
                if style.is_some() {
                    return Err(self.err("duplicate <style> block in .sui component"));
                }
                style = Some(self.parse_style_block()?);
                continue;
            }
            if self.starts_with("<template") && self.is_tag_boundary(9) {
                if seen_template_block {
                    return Err(self.err("duplicate <template> block in .sui component"));
                }
                seen_template_block = true;
                let nodes = self.parse_template_block()?;
                template.extend(nodes);
                continue;
            }
            if let Some(node) = self.parse_template_node()? {
                template.push(node);
            }
        }

        trim_boundary_whitespace(&mut template);

        Ok(SuiAst {
            frontmatter,
            script,
            template,
            style,
        })
    }

    fn is_frontmatter_fence(&self, offset: usize) -> bool {
        let mut idx = self.pos + offset;
        while let Some(&b) = self.bytes.get(idx) {
            match b {
                b' ' | b'\t' => idx += 1,
                b'\r' | b'\n' => return true,
                _ => return false,
            }
        }
        true
    }

    fn is_tag_boundary(&self, offset: usize) -> bool {
        matches!(
            self.bytes.get(self.pos + offset),
            None | Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r')
        )
    }

    fn starts_with_block_clause(&self, clause: &str) -> bool {
        let rest = self.rest();
        let Some(after_open) = rest.strip_prefix('{') else {
            return false;
        };
        let after_ws = after_open.trim_start();
        let Some(after_kw) = after_ws.strip_prefix(clause) else {
            return false;
        };
        !after_kw
            .as_bytes()
            .first()
            .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_')
    }

    fn parse_frontmatter(
        &mut self,
        out: &mut BTreeMap<String, String>,
    ) -> Result<(), ParseError> {
        let open_span = self.span_here();
        // Consume opening `---` line.
        self.advance(3);
        self.skip_to_eol();
        // Track indented YAML mapping prefixes: `(indent_cols, full_key_prefix)`.
        let mut section_stack: Vec<(usize, String)> = Vec::new();
        loop {
            if self.eof() {
                return Err(Self::err_at(
                    open_span,
                    "unterminated frontmatter block (expected closing `---`)",
                ));
            }
            let entry_line = self.line;
            let line_start = self.pos;
            while let Some(b) = self.peek() {
                if b == b'\n' {
                    break;
                }
                self.advance(1);
            }
            let raw_line = self.src[line_start..self.pos].trim_end_matches('\r');
            if self.peek() == Some(b'\n') {
                self.advance(1);
            }
            let trimmed = raw_line.trim();
            if trimmed == "---" {
                return Ok(());
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = raw_line
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count();
            while let Some(&(sec_indent, _)) = section_stack.last() {
                if indent <= sec_indent {
                    section_stack.pop();
                } else {
                    break;
                }
            }

            // Block sequence item `- value` under an indented parent section.
            if let Some(item_rest) = trimmed.strip_prefix('-')
                && !item_rest.is_empty()
                && item_rest.as_bytes()[0].is_ascii_whitespace()
            {
                let Some((_, parent_key)) = section_stack.last() else {
                    return Err(ParseError {
                        message: format!("unexpected YAML sequence item `{trimmed}` without parent key"),
                        line: entry_line,
                        col: (indent + 1) as u32,
                    });
                };
                let item_val = strip_yaml_scalar(item_rest.trim());
                out.entry(parent_key.clone())
                    .and_modify(|existing| {
                        if !existing.is_empty() {
                            existing.push_str(", ");
                        }
                        existing.push_str(&item_val);
                    })
                    .or_insert(item_val);
                continue;
            }

            let Some((k, v)) = trimmed.split_once(':') else {
                return Err(ParseError {
                    message: format!("invalid frontmatter entry: `{trimmed}`"),
                    line: entry_line,
                    col: (indent + 1) as u32,
                });
            };
            let key_part = k.trim();
            if key_part.is_empty() {
                return Err(ParseError {
                    message: "frontmatter key cannot be empty".to_owned(),
                    line: entry_line,
                    col: (indent + 1) as u32,
                });
            }
            let full_key = match section_stack.last() {
                Some((_, prefix)) => format!("{prefix}.{key_part}"),
                None => key_part.to_owned(),
            };
            let val_raw = strip_yaml_comment(v.trim());
            if val_raw.is_empty() {
                // Start of nested YAML mapping or sequence block.
                section_stack.push((indent, full_key));
            } else {
                let val = strip_yaml_scalar(v.trim());
                out.insert(full_key, val);
            }
        }
    }

    fn skip_to_eol(&mut self) {
        while let Some(b) = self.peek() {
            self.advance(1);
            if b == b'\n' {
                break;
            }
        }
    }

    fn skip_html_comment(&mut self) -> Result<(), ParseError> {
        let open_span = self.span_here();
        self.advance(4); // `<!--`
        let Some(rel) = self.rest().find("-->") else {
            return Err(Self::err_at(open_span, "unterminated HTML comment"));
        };
        self.advance(rel + 3);
        Ok(())
    }

    fn parse_script_block(&mut self) -> Result<ScriptBlock, ParseError> {
        let open_span = self.span_here();
        self.advance(7); // `<script`
        let mut lang = ScriptLang::Python;
        let mut self_closing = false;
        loop {
            self.skip_ws();
            if self.starts_with("/>") {
                self.advance(2);
                self_closing = true;
                break;
            }
            if self.starts_with(">") {
                self.advance(1);
                break;
            }
            if self.eof() {
                return Err(Self::err_at(open_span, "unterminated <script> opening tag"));
            }
            let attr_span = self.span_here();
            let name = self.read_attr_name()?;
            self.skip_ws();
            let value = if self.peek() == Some(b'=') {
                self.advance(1);
                self.skip_ws();
                if matches!(self.peek(), Some(b'"' | b'\'')) {
                    self.read_quoted_string()?
                } else {
                    self.read_unquoted_value()?
                }
            } else {
                String::new()
            };
            if name == "lang" {
                match value.as_str() {
                    "ts" | "tsx" | "js" | "jsx" | "typescript" | "javascript" => {
                        lang = ScriptLang::TypeScript;
                    }
                    "py" | "python" | "" => lang = ScriptLang::Python,
                    other => {
                        return Err(Self::err_at(
                            attr_span,
                            format!("unsupported <script lang=\"{other}\">"),
                        ));
                    }
                }
            }
        }
        let start_line = self.line;
        if self_closing {
            return Ok(ScriptBlock {
                lang,
                raw_source: String::new(),
                start_line,
            });
        }
        let content_start = self.pos;
        let Some((close_rel, close_len)) = find_raw_closing_tag(self.rest(), "</script", true)
        else {
            return Err(Self::err_at(
                open_span,
                "unterminated <script> block (missing </script>)",
            ));
        };
        let raw_source = self.src[content_start..content_start + close_rel].to_owned();
        self.advance(close_rel + close_len);
        Ok(ScriptBlock {
            lang,
            raw_source,
            start_line,
        })
    }

    fn parse_style_block(&mut self) -> Result<StyleBlock, ParseError> {
        let open_span = self.span_here();
        self.advance(6); // `<style`
        let mut scoped = false;
        let mut lang: Option<String> = None;
        let mut self_closing = false;
        loop {
            self.skip_ws();
            if self.starts_with("/>") {
                self.advance(2);
                self_closing = true;
                break;
            }
            if self.starts_with(">") {
                self.advance(1);
                break;
            }
            if self.eof() {
                return Err(Self::err_at(open_span, "unterminated <style> opening tag"));
            }
            let name = self.read_attr_name()?;
            self.skip_ws();
            let value = if self.peek() == Some(b'=') {
                self.advance(1);
                self.skip_ws();
                if matches!(self.peek(), Some(b'"' | b'\'')) {
                    Some(self.read_quoted_string()?)
                } else {
                    Some(self.read_unquoted_value()?)
                }
            } else {
                None
            };
            match name.as_str() {
                "scoped" => {
                    scoped = value
                        .as_deref()
                        .is_none_or(|v| !v.eq_ignore_ascii_case("false"));
                }
                "lang" => lang = value,
                _ => {}
            }
        }
        let start_line = self.line;
        if self_closing {
            return Ok(StyleBlock {
                source: String::new(),
                start_line,
                scoped,
                lang,
            });
        }
        let content_start = self.pos;
        let Some((close_rel, close_len)) = find_raw_closing_tag(self.rest(), "</style", false)
        else {
            return Err(Self::err_at(
                open_span,
                "unterminated <style> block (missing </style>)",
            ));
        };
        let source = self.src[content_start..content_start + close_rel].to_owned();
        self.advance(close_rel + close_len);
        Ok(StyleBlock {
            source,
            start_line,
            scoped,
            lang,
        })
    }

    fn parse_template_block(&mut self) -> Result<Vec<TemplateNode>, ParseError> {
        let open_span = self.span_here();
        self.advance(9); // `<template`
        let (_attrs, self_closing) = self.parse_attrs_until_tag_end(open_span)?;
        if self_closing {
            return Ok(Vec::new());
        }
        let close_prefix = "</template";
        let children = self.parse_children_until(|p| {
            p.starts_with(close_prefix) && p.is_tag_boundary(close_prefix.len())
        })?;
        if !self.starts_with(close_prefix) {
            return Err(Self::err_at(
                open_span,
                "unterminated `<template>` block (expected `</template>`)",
            ));
        }
        self.advance(close_prefix.len());
        self.skip_ws();
        if self.peek() != Some(b'>') {
            return Err(self.err("expected `>` after `</template`"));
        }
        self.advance(1);
        Ok(children)
    }

    fn parse_children_until(
        &mut self,
        stop: impl Fn(&Self) -> bool,
    ) -> Result<Vec<TemplateNode>, ParseError> {
        let mut nodes = Vec::new();
        while !self.eof() && !stop(self) {
            if self.starts_with("<!--") {
                self.skip_html_comment()?;
                continue;
            }
            if let Some(node) = self.parse_template_node()? {
                nodes.push(node);
            }
        }
        trim_boundary_whitespace(&mut nodes);
        Ok(nodes)
    }

    fn parse_template_node(&mut self) -> Result<Option<TemplateNode>, ParseError> {
        if self.eof() {
            return Ok(None);
        }
        if self.starts_with("<!--") {
            self.skip_html_comment()?;
            return Ok(None);
        }
        if self.starts_with_block_prefix('#') {
            return self.parse_control_block().map(Some);
        }
        if self.starts_with_block_prefix(':') || self.starts_with_block_prefix('/') {
            return Err(self.err("unexpected block clause or closing tag"));
        }
        if self.peek() == Some(b'{') {
            return self.parse_interpolation().map(Some);
        }
        if self.starts_with("</") {
            let found = self.peek_closing_tag_name();
            return Err(self.err(format!("unexpected closing tag `</{found}>`")));
        }
        if self.peek() == Some(b'<') {
            return self.parse_element().map(|el| Some(TemplateNode::Element(el)));
        }
        // Plain text up to `<` or `{`.
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b == b'<' || b == b'{' {
                break;
            }
            self.advance(1);
        }
        let text = &self.src[start..self.pos];
        if text.is_empty() {
            Ok(None)
        } else {
            Ok(Some(TemplateNode::Text(decode_html_entities(text))))
        }
    }

    fn starts_with_block_prefix(&self, sigil: char) -> bool {
        let rest = self.rest();
        let Some(after_open) = rest.strip_prefix('{') else {
            return false;
        };
        after_open.trim_start().starts_with(sigil)
    }

    fn peek_closing_tag_name(&self) -> &str {
        let rest = self.rest().strip_prefix("</").unwrap_or("");
        let end = rest
            .bytes()
            .position(|b| b.is_ascii_whitespace() || b == b'>' || b == b'<')
            .unwrap_or(rest.len());
        &rest[..end]
    }

    fn parse_interpolation(&mut self) -> Result<TemplateNode, ParseError> {
        let (raw, expr_span) = self.read_balanced_braces_with_span()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(Self::err_at(expr_span, "empty interpolation `{}`"));
        }
        let (expr, format_spec) = split_format_spec(trimmed);
        Ok(TemplateNode::Interpolation {
            expr: expr.to_owned(),
            format_spec: format_spec.map(ToOwned::to_owned),
            span: expr_span,
        })
    }

    fn parse_control_block(&mut self) -> Result<TemplateNode, ParseError> {
        let span = self.span_here();
        let (header, header_span) = self.read_balanced_braces_with_span()?;
        let inner = header.trim();

        if let Some(cond_raw) = strip_block_keyword(inner, "#if") {
            let cond = cond_raw.trim().to_owned();
            if cond.is_empty() {
                return Err(Self::err_at(
                    span,
                    "{#if} requires a condition expression",
                ));
            }
            let cond_span = advance_span_to_subslice(header_span, inner, cond_raw.trim());
            let mut branches = Vec::new();
            let mut else_branch = Vec::new();
            let first_body = self.parse_children_until(|p| {
                p.starts_with_block_clause(":elif")
                    || p.starts_with_block_clause(":else")
                    || p.starts_with_block_clause("/if")
            })?;
            branches.push((cond, first_body, cond_span));

            loop {
                if self.starts_with_block_clause(":elif") {
                    let elif_span = self.span_here();
                    let (clause, clause_span) = self.read_balanced_braces_with_span()?;
                    let clause_inner = clause.trim();
                    let cond_str = strip_block_keyword(clause_inner, ":elif")
                        .unwrap_or("")
                        .trim();
                    if cond_str.is_empty() {
                        return Err(Self::err_at(
                            elif_span,
                            "`:elif` clause requires a condition expression",
                        ));
                    }
                    let cspan = advance_span_to_subslice(clause_span, clause_inner, cond_str);
                    let body = self.parse_children_until(|p| {
                        p.starts_with_block_clause(":elif")
                            || p.starts_with_block_clause(":else")
                            || p.starts_with_block_clause("/if")
                    })?;
                    branches.push((cond_str.to_owned(), body, cspan));
                } else if self.starts_with_block_clause(":else") {
                    let else_span = self.span_here();
                    let (clause, clause_span) = self.read_balanced_braces_with_span()?;
                    let clause_inner = clause.trim();
                    let after_else = strip_block_keyword(clause_inner, ":else")
                        .unwrap_or("")
                        .trim();
                    // Support Svelte-style `{:else if cond}` as an alias for `{:elif cond}`.
                    if let Some(cond_raw) = strip_block_keyword(after_else, "if") {
                        let cond_str = cond_raw.trim();
                        if cond_str.is_empty() {
                            return Err(Self::err_at(
                                else_span,
                                "{:else if} requires a condition expression",
                            ));
                        }
                        let cspan = advance_span_to_subslice(clause_span, clause_inner, cond_str);
                        let body = self.parse_children_until(|p| {
                            p.starts_with_block_clause(":elif")
                                || p.starts_with_block_clause(":else")
                                || p.starts_with_block_clause("/if")
                        })?;
                        branches.push((cond_str.to_owned(), body, cspan));
                    } else if after_else.is_empty() {
                        else_branch =
                            self.parse_children_until(|p| p.starts_with_block_clause("/if"))?;
                        break;
                    } else {
                        return Err(Self::err_at(
                            else_span,
                            format!("unexpected tokens `{after_else}` in `{{:else}}` clause"),
                        ));
                    }
                } else {
                    break;
                }
            }
            self.expect_close_block("/if", span)?;
            return Ok(TemplateNode::If {
                branches,
                else_branch,
            });
        }

        if let Some(rest) = strip_block_keyword(inner, "#each") {
            let trimmed_rest = rest.trim();
            let (iterable, item_var, index_var, key_expr) =
                parse_each_header(trimmed_rest).map_err(|msg| Self::err_at(span, msg))?;
            let iter_span = advance_span_to_subslice(header_span, inner, trimmed_rest);
            let body = self.parse_children_until(|p| {
                p.starts_with_block_clause(":empty") || p.starts_with_block_clause("/each")
            })?;
            let empty = if self.starts_with_block_clause(":empty") {
                let empty_span = self.span_here();
                let clause = self.read_balanced_braces()?;
                let trailing = strip_block_keyword(clause.trim(), ":empty")
                    .unwrap_or("")
                    .trim();
                if !trailing.is_empty() {
                    return Err(Self::err_at(
                        empty_span,
                        format!("unexpected tokens `{trailing}` in `{{:empty}}` clause"),
                    ));
                }
                self.parse_children_until(|p| p.starts_with_block_clause("/each"))?
            } else {
                Vec::new()
            };
            self.expect_close_block("/each", span)?;
            return Ok(TemplateNode::Each {
                iterable,
                item_var,
                index_var,
                key_expr,
                body,
                empty,
                span: iter_span,
            });
        }

        if let Some(rest) = strip_block_keyword(inner, "#match") {
            let subject = rest.trim().to_owned();
            if subject.is_empty() {
                return Err(Self::err_at(
                    span,
                    "{#match} requires a subject expression",
                ));
            }
            let subj_span = advance_span_to_subslice(header_span, inner, rest.trim());
            let mut cases = Vec::new();
            loop {
                self.skip_ws_and_comments()?;
                if self.starts_with_block_clause(":case") {
                    let case_span = self.span_here();
                    let (clause, clause_span) = self.read_balanced_braces_with_span()?;
                    let clause_inner = clause.trim();
                    let pat = strip_block_keyword(clause_inner, ":case")
                        .unwrap_or("")
                        .trim();
                    if pat.is_empty() {
                        return Err(Self::err_at(
                            case_span,
                            "`:case` clause requires a pattern expression",
                        ));
                    }
                    let pat_span = advance_span_to_subslice(clause_span, clause_inner, pat);
                    let body = self.parse_children_until(|p| {
                        p.starts_with_block_clause(":case")
                            || p.starts_with_block_clause("/match")
                    })?;
                    cases.push((pat.to_owned(), body, pat_span));
                } else {
                    break;
                }
            }
            self.expect_close_block("/match", span)?;
            if cases.is_empty() {
                return Err(Self::err_at(
                    span,
                    "{#match} requires at least one {:case} clause",
                ));
            }
            return Ok(TemplateNode::Match {
                subject,
                cases,
                span: subj_span,
            });
        }

        if let Some(rest) = strip_block_keyword(inner, "#memo") {
            let key_expr = rest.trim().to_owned();
            if key_expr.is_empty() {
                return Err(Self::err_at(span, "{#memo} requires a key expression"));
            }
            let key_span = advance_span_to_subslice(header_span, inner, rest.trim());
            let body = self.parse_children_until(|p| p.starts_with_block_clause("/memo"))?;
            self.expect_close_block("/memo", span)?;
            return Ok(TemplateNode::Memo {
                key_expr,
                body,
                span: key_span,
            });
        }

        Err(Self::err_at(span, format!("unknown control block `{{{inner}}}`")))
    }

    fn expect_close_block(&mut self, expected: &str, open_span: Span) -> Result<(), ParseError> {
        if self.eof() {
            return Err(Self::err_at(
                open_span,
                format!("unterminated block (expected closing `{{{expected}}}`)"),
            ));
        }
        if !self.starts_with_block_prefix('/') {
            return Err(self.err(format!("expected closing `{{{expected}}}`")));
        }
        let close_span = self.span_here();
        let close = self.read_balanced_braces()?;
        if close.trim() != expected {
            return Err(Self::err_at(
                close_span,
                format!(
                    "mismatched closing block: expected `{{{expected}}}`, found `{{{}}}`",
                    close.trim()
                ),
            ));
        }
        Ok(())
    }

    fn parse_element(&mut self) -> Result<ElementNode, ParseError> {
        let span = self.span_here();
        self.advance(1); // `<`

        // Check icon shorthand `<i:name/>` or `<i:{expr}/>`.
        if self.starts_with("i:") {
            self.advance(2);
            let (name_or_expr, dynamic, icon_span) = if self.peek() == Some(b'{') {
                let (raw, expr_span) = self.read_balanced_braces_with_span()?;
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(Self::err_at(expr_span, "empty icon expression `<i:{}/>`"));
                }
                (trimmed.to_owned(), true, expr_span)
            } else {
                (self.read_tag_name()?, false, span)
            };
            let (attrs, self_closing) = self.parse_attrs_until_tag_end(span)?;
            let children = if self_closing {
                Vec::new()
            } else {
                let expected_close = if dynamic {
                    format!("</i:{{{name_or_expr}}}>")
                } else {
                    format!("</i:{name_or_expr}>")
                };
                let c = self.parse_children_until(|p| {
                    p.starts_with(&expected_close) || (dynamic && p.starts_with("</i:>"))
                })?;
                if self.starts_with(&expected_close) {
                    self.advance(expected_close.len());
                } else if dynamic && self.starts_with("</i:>") {
                    self.advance("</i:>".len());
                } else {
                    return Err(Self::err_at(
                        span,
                        format!("missing closing `{expected_close}`"),
                    ));
                }
                c
            };
            return Ok(ElementNode {
                kind: ElementKind::Icon {
                    name_or_expr,
                    dynamic,
                },
                attrs,
                children,
                span: icon_span,
            });
        }

        // Check native structural primitives `<#vlist>`, `<#vgrid>`, `<#layer>`, `<#split>`,
        // `<#canvas>`, `<#embed>`.
        if self.peek() == Some(b'#') {
            return self.parse_primitive_element(span);
        }

        let tag = self.read_tag_name()?;
        let (attrs, self_closing) = self.parse_attrs_until_tag_end(span)?;

        let kind = if tag == "slot" {
            let slot_name = attrs.iter().find_map(|a| match a {
                Attr::Static { name, value } if name == "name" => Some(value.clone()),
                _ => None,
            });
            ElementKind::Slot(slot_name)
        } else if tag.contains('.') || tag.chars().next().is_some_and(char::is_uppercase) {
            ElementKind::Component(tag.clone())
        } else {
            ElementKind::Html(tag.clone())
        };

        let children = if self_closing || is_void_tag(&tag) {
            Vec::new()
        } else {
            let close_prefix = format!("</{tag}");
            let c = self.parse_children_until(|p| p.starts_with("</"))?;
            if self.starts_with(&close_prefix) && self.is_tag_boundary(close_prefix.len()) {
                self.advance(close_prefix.len());
                self.skip_ws();
                if self.peek() != Some(b'>') {
                    return Err(self.err(format!("expected `>` after `</{tag}`")));
                }
                self.advance(1);
                c
            } else if self.starts_with("</") {
                let found = self.peek_closing_tag_name();
                return Err(self.err(format!(
                    "mismatched closing tag `</{found}>` (expected `</{tag}>` opened at {}:{})",
                    span.line, span.col
                )));
            } else {
                return Err(Self::err_at(
                    span,
                    format!("unterminated `<{tag}>` (expected `</{tag}>`)"),
                ));
            }
        };

        Ok(ElementNode {
            kind,
            attrs,
            children,
            span,
        })
    }

    fn parse_primitive_element(&mut self, span: Span) -> Result<ElementNode, ParseError> {
        self.advance(1); // `#`
        let prim = self.read_tag_name()?;
        let is_virtual = prim == "vlist" || prim == "vgrid";
        let (attrs, vlist_binding, self_closing) = if is_virtual {
            self.parse_vlist_attrs(&prim, span)?
        } else {
            let (attrs, sc) = self.parse_attrs_until_tag_end(span)?;
            (attrs, None, sc)
        };

        let kind = match prim.as_str() {
            "vlist" => {
                let (item_var, index_var, key_expr) =
                    vlist_binding.unwrap_or_else(|| ("item".to_owned(), None, None));
                ElementKind::VList {
                    item_var,
                    index_var,
                    key_expr,
                }
            }
            "vgrid" => {
                let (item_var, index_var, key_expr) =
                    vlist_binding.unwrap_or_else(|| ("item".to_owned(), None, None));
                ElementKind::VGrid {
                    item_var,
                    index_var,
                    key_expr,
                }
            }
            "layer" => ElementKind::Layer,
            "split" => ElementKind::Split,
            "canvas" => ElementKind::Canvas,
            "embed" => ElementKind::Embed,
            other => {
                return Err(Self::err_at(
                    span,
                    format!("unknown native primitive `<#{other}>`"),
                ));
            }
        };

        let children = if self_closing {
            Vec::new()
        } else {
            let close_prefix = format!("</#{prim}");
            let c = self.parse_children_until(|p| p.starts_with("</"))?;
            if self.starts_with(&close_prefix) && self.is_tag_boundary(close_prefix.len()) {
                self.advance(close_prefix.len());
                self.skip_ws();
                if self.peek() != Some(b'>') {
                    return Err(self.err(format!("expected `>` after `</#{prim}`")));
                }
                self.advance(1);
                c
            } else if self.starts_with("</") {
                let found = self.peek_closing_tag_name();
                return Err(self.err(format!(
                    "mismatched closing tag `</{found}>` (expected `</#{prim}>` opened at {}:{})",
                    span.line, span.col
                )));
            } else {
                return Err(Self::err_at(
                    span,
                    format!("unterminated `<#{prim}>` (expected `</#{prim}>`)"),
                ));
            }
        };

        Ok(ElementNode {
            kind,
            attrs,
            children,
            span,
        })
    }

    #[expect(clippy::type_complexity, reason = "vlist binding tuple")]
    fn parse_vlist_attrs(
        &mut self,
        prim: &str,
        open_span: Span,
    ) -> Result<(Vec<Attr>, Option<(String, Option<String>, Option<String>)>, bool), ParseError> {
        let mut attrs = Vec::new();
        let mut binding = None;
        loop {
            self.skip_ws();
            if self.starts_with("/>") {
                self.advance(2);
                return Ok((attrs, binding, true));
            }
            if self.peek() == Some(b'>') {
                self.advance(1);
                return Ok((attrs, binding, false));
            }
            if self.eof() {
                return Err(Self::err_at(
                    open_span,
                    format!("unterminated `<#{prim}>` opening tag"),
                ));
            }
            if self.starts_with("as")
                && self
                    .peek_at(2)
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                self.advance(2);
                self.skip_ws();
                let item_var = if self.peek() == Some(b'(') {
                    let inner = self.read_balanced_parens()?;
                    format!("({})", inner.trim())
                } else if self.peek() == Some(b'[') {
                    let inner = self.read_balanced(b'[', b']')?;
                    format!("[{}]", inner.trim())
                } else {
                    self.read_ident()?
                };
                self.skip_ws();
                let index_var = if self.peek() == Some(b',') {
                    self.advance(1);
                    self.skip_ws();
                    Some(self.read_ident()?)
                } else {
                    None
                };
                self.skip_ws();
                let key_expr = if self.peek() == Some(b'(') {
                    let key_span = self.span_here();
                    let k = self.read_balanced_parens()?.trim().to_owned();
                    if k.is_empty() {
                        return Err(Self::err_at(
                            key_span,
                            format!("empty key expression in `<#{prim}>`"),
                        ));
                    }
                    Some(k)
                } else {
                    None
                };
                binding = Some((item_var, index_var, key_expr));
                continue;
            }
            attrs.push(self.parse_single_attr()?);
        }
    }

    fn parse_attrs_until_tag_end(
        &mut self,
        open_span: Span,
    ) -> Result<(Vec<Attr>, bool), ParseError> {
        let mut attrs = Vec::new();
        loop {
            self.skip_ws();
            if self.starts_with("/>") {
                self.advance(2);
                return Ok((attrs, true));
            }
            if self.peek() == Some(b'>') {
                self.advance(1);
                return Ok((attrs, false));
            }
            if self.eof() {
                return Err(Self::err_at(open_span, "unterminated opening tag"));
            }
            attrs.push(self.parse_single_attr()?);
        }
    }

    fn parse_single_attr(&mut self) -> Result<Attr, ParseError> {
        let span = self.span_here();

        // Shorthand dynamic attribute `{attr}` ≡ `attr={attr}`.
        if self.peek() == Some(b'{') {
            let (raw, expr_span) = self.read_balanced_braces_with_span()?;
            let name = raw.trim();
            if !is_valid_ident(name) {
                return Err(Self::err_at(
                    expr_span,
                    format!("shorthand attribute `{{{name}}}` must be a single identifier"),
                ));
            }
            return Ok(Attr::Dynamic {
                name: name.to_owned(),
                expr: name.to_owned(),
                span: expr_span,
            });
        }

        let raw_name = self.read_attr_name()?;
        self.skip_ws();

        enum Val {
            None,
            Static(String),
            Expr(String, Span),
        }

        let val = if self.peek() == Some(b'=') {
            self.advance(1);
            self.skip_ws();
            if self.peek() == Some(b'{') {
                let (raw, expr_span) = self.read_balanced_braces_with_span()?;
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(Self::err_at(
                        expr_span,
                        format!("empty expression in `{raw_name}={{}}`"),
                    ));
                }
                Val::Expr(trimmed.to_owned(), expr_span)
            } else if matches!(self.peek(), Some(b'"' | b'\'')) {
                Val::Static(self.read_quoted_string()?)
            } else {
                Val::Static(self.read_unquoted_value()?)
            }
        } else {
            Val::None
        };

        // Parse directives by prefix.
        if let Some(class_name) = raw_name.strip_prefix("class:") {
            if class_name.is_empty() {
                return Err(Self::err_at(span, "missing class name after `class:`"));
            }
            let (expr, expr_span) = match val {
                Val::Expr(e, s) => (e, s),
                Val::None => (class_name.to_owned(), span),
                Val::Static(s) => (format!("{s:?}"), span),
            };
            return Ok(Attr::ClassToggle {
                class: class_name.to_owned(),
                expr,
                span: expr_span,
            });
        }

        if let Some(prop) = raw_name.strip_prefix("style:") {
            if prop.is_empty() {
                return Err(Self::err_at(span, "missing property name after `style:`"));
            }
            let (expr, expr_span) = match val {
                Val::Expr(e, s) => (e, s),
                Val::Static(s) => (format!("{s:?}"), span),
                Val::None => (prop.to_owned(), span),
            };
            return Ok(Attr::StyleProp {
                prop: prop.to_owned(),
                expr,
                span: expr_span,
            });
        }

        if let Some(rest) = raw_name.strip_prefix("on:") {
            let (event, modifiers) = parse_event_spec(rest).map_err(|msg| Self::err_at(span, msg))?;
            let Val::Expr(expr, expr_span) = val else {
                return Err(Self::err_at(
                    span,
                    format!("`on:{rest}` requires a handler expression `={{...}}`"),
                ));
            };
            return Ok(Attr::Event {
                event,
                modifiers,
                expr,
                span: expr_span,
            });
        }

        if let Some(rest) = raw_name.strip_prefix("bind:") {
            if rest == "this" {
                let Val::Expr(expr, expr_span) = val else {
                    return Err(Self::err_at(
                        span,
                        "`bind:this` requires an expression `={var}`",
                    ));
                };
                return Ok(Attr::Ref {
                    expr,
                    span: expr_span,
                });
            }
            if rest == "value" || rest.starts_with("value|") {
                let debounce_ms = parse_bind_debounce(rest, span)?;
                let Val::Expr(expr, expr_span) = val else {
                    return Err(Self::err_at(
                        span,
                        "`bind:value` requires an expression `={var}`",
                    ));
                };
                return Ok(Attr::BindValue {
                    expr,
                    debounce_ms,
                    span: expr_span,
                });
            }
            if rest == "checked" {
                let Val::Expr(expr, expr_span) = val else {
                    return Err(Self::err_at(
                        span,
                        "`bind:checked` requires an expression `={var}`",
                    ));
                };
                return Ok(Attr::BindChecked {
                    expr,
                    span: expr_span,
                });
            }
            return Err(Self::err_at(
                span,
                format!("unsupported binding `bind:{rest}`"),
            ));
        }

        if raw_name == "ref" {
            let (expr, expr_span) = match val {
                Val::Expr(e, s) => (e, s),
                Val::Static(s) if !s.is_empty() => (s, span),
                Val::Static(_) | Val::None => {
                    return Err(Self::err_at(span, "`ref` requires a target expression"));
                }
            };
            return Ok(Attr::Ref {
                expr,
                span: expr_span,
            });
        }

        if let Some(kind) = raw_name.strip_prefix("animate:") {
            if !matches!(kind, "flip" | "glide") {
                return Err(Self::err_at(
                    span,
                    format!("unknown animation directive `animate:{kind}` (expected `flip` or `glide`)"),
                ));
            }
            let (expr, expr_span) = match val {
                Val::Expr(e, s) => (e, s),
                Val::Static(s) => (format!("{s:?}"), span),
                Val::None => ("{}".to_owned(), span),
            };
            return Ok(Attr::Animate {
                kind: kind.to_owned(),
                expr,
                span: expr_span,
            });
        }

        if let Some(out_rest) = raw_name.strip_prefix("out:") {
            let is_class = match out_rest {
                "exit" => false,
                "exit:class" => true,
                other => {
                    return Err(Self::err_at(
                        span,
                        format!("unknown exit directive `out:{other}` (expected `out:exit` or `out:exit:class`)"),
                    ));
                }
            };
            let (value, is_expr, expr_span) = match val {
                Val::Static(s) => (s, false, span),
                Val::Expr(e, s) => (e, true, s),
                Val::None => ("fade".to_owned(), false, span),
            };
            return Ok(Attr::Exit {
                is_class,
                value,
                is_expr,
                span: expr_span,
            });
        }

        if let Some(kind) = raw_name.strip_prefix("use:") {
            if kind.is_empty() {
                return Err(Self::err_at(span, "missing directive name after `use:`"));
            }
            let (expr, expr_span) = match val {
                Val::Expr(e, s) => (Some(e), s),
                Val::Static(s) => (Some(format!("{s:?}")), span),
                Val::None => (None, span),
            };
            return Ok(Attr::Use {
                kind: kind.to_owned(),
                expr,
                span: expr_span,
            });
        }

        match val {
            Val::None => Ok(Attr::Static {
                name: raw_name,
                value: "true".to_owned(),
            }),
            Val::Static(value) => Ok(Attr::Static {
                name: raw_name,
                value,
            }),
            Val::Expr(expr, expr_span) => Ok(Attr::Dynamic {
                name: raw_name,
                expr,
                span: expr_span,
            }),
        }
    }

    fn read_tag_name(&mut self) -> Result<String, ParseError> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.') {
                self.advance(1);
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(self.err("expected tag name"));
        }
        Ok(self.src[start..self.pos].to_owned())
    }

    fn read_ident(&mut self) -> Result<String, ParseError> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.advance(1);
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(self.err("expected identifier"));
        }
        Ok(self.src[start..self.pos].to_owned())
    }

    fn read_attr_name(&mut self) -> Result<String, ParseError> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace()
                || matches!(b, b'=' | b'>' | b'/' | b'<' | b'"' | b'\'' | b'{' | b'}')
            {
                break;
            }
            self.advance(1);
        }
        if self.pos == start {
            return Err(self.err("expected attribute name"));
        }
        Ok(self.src[start..self.pos].to_owned())
    }

    fn read_quoted_string(&mut self) -> Result<String, ParseError> {
        let open_span = self.span_here();
        let quote = self.peek().ok_or_else(|| self.err("expected string"))?;
        self.advance(1);
        let mut out = String::new();
        while let Some(b) = self.peek() {
            if b == b'\\' {
                self.advance(1);
                if let Some(esc) = self.advance_char() {
                    match esc {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        other => out.push(other),
                    }
                    continue;
                }
                break;
            }
            if b == quote {
                self.advance(1);
                return Ok(out);
            }
            if let Some(ch) = self.advance_char() {
                out.push(ch);
            }
        }
        Err(Self::err_at(open_span, "unterminated quoted string"))
    }

    fn read_unquoted_value(&mut self) -> Result<String, ParseError> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace() || matches!(b, b'>' | b'/' | b'<' | b'"' | b'\'') {
                break;
            }
            self.advance(1);
        }
        if self.pos == start {
            return Err(self.err("expected attribute value"));
        }
        Ok(self.src[start..self.pos].to_owned())
    }

    fn read_balanced_braces(&mut self) -> Result<String, ParseError> {
        self.read_balanced(b'{', b'}')
    }

    fn read_balanced_braces_with_span(&mut self) -> Result<(String, Span), ParseError> {
        let open_span = self.span_here();
        if self.peek() != Some(b'{') {
            return Err(self.err("expected `{`"));
        }
        let after_open = Span {
            start: open_span.start + 1,
            end: open_span.start + 1,
            line: open_span.line,
            col: open_span.col + 1,
        };
        let content = self.read_balanced(b'{', b'}')?;
        let trimmed = content.trim();
        let expr_span = if trimmed.is_empty() {
            open_span
        } else {
            advance_span_to_subslice(after_open, &content, trimmed)
        };
        Ok((content, expr_span))
    }

    fn read_balanced_parens(&mut self) -> Result<String, ParseError> {
        self.read_balanced(b'(', b')')
    }

    /// Reads balanced `open..close` text while respecting single/double/triple-quoted strings,
    /// escape sequences, Python f-strings (`f"...{...}..."`), and JS template literals
    /// (`` `...${...}...` ``).
    fn read_balanced(&mut self, open: u8, close: u8) -> Result<String, ParseError> {
        #[derive(Clone, Copy)]
        enum Interp {
            None,
            PyFString,
            JsTemplate,
        }
        #[derive(Clone, Copy)]
        enum Frame {
            Code { open: u8, close: u8, depth: usize },
            Str { quote: u8, triple: bool, interp: Interp },
        }

        let open_span = self.span_here();
        if self.peek() != Some(open) {
            return Err(self.err(format!("expected `{}`", open as char)));
        }
        self.advance(1);
        let start = self.pos;
        let mut stack = vec![Frame::Code {
            open,
            close,
            depth: 1,
        }];

        while let Some(b) = self.peek() {
            match stack.last_mut().copied().expect("non-empty frame stack") {
                Frame::Str {
                    quote,
                    triple,
                    interp,
                } => {
                    if b == b'\\' {
                        self.advance(1);
                        let _ = self.advance_char();
                        continue;
                    }
                    if triple {
                        if b == quote
                            && self.peek_at(1) == Some(quote)
                            && self.peek_at(2) == Some(quote)
                        {
                            self.advance(3);
                            stack.pop();
                            continue;
                        }
                    } else if b == quote {
                        self.advance(1);
                        stack.pop();
                        continue;
                    }
                    match interp {
                        Interp::PyFString => {
                            if b == b'{' {
                                if self.peek_at(1) == Some(b'{') {
                                    self.advance(2);
                                    continue;
                                }
                                self.advance(1);
                                stack.push(Frame::Code {
                                    open: b'{',
                                    close: b'}',
                                    depth: 1,
                                });
                                continue;
                            }
                            if b == b'}' && self.peek_at(1) == Some(b'}') {
                                self.advance(2);
                                continue;
                            }
                        }
                        Interp::JsTemplate => {
                            if b == b'$' && self.peek_at(1) == Some(b'{') {
                                self.advance(2);
                                stack.push(Frame::Code {
                                    open: b'{',
                                    close: b'}',
                                    depth: 1,
                                });
                                continue;
                            }
                        }
                        Interp::None => {}
                    }
                    let _ = self.advance_char();
                }
                Frame::Code {
                    open: f_open,
                    close: f_close,
                    ..
                } => {
                    if matches!(b, b'"' | b'\'') {
                        let is_fstring = is_python_fstring_quote(self.bytes, self.pos);
                        let triple =
                            self.peek_at(1) == Some(b) && self.peek_at(2) == Some(b);
                        self.advance(if triple { 3 } else { 1 });
                        stack.push(Frame::Str {
                            quote: b,
                            triple,
                            interp: if is_fstring {
                                Interp::PyFString
                            } else {
                                Interp::None
                            },
                        });
                        continue;
                    }
                    if b == b'`' {
                        self.advance(1);
                        stack.push(Frame::Str {
                            quote: b'`',
                            triple: false,
                            interp: Interp::JsTemplate,
                        });
                        continue;
                    }
                    if b == f_open {
                        if let Some(Frame::Code { depth, .. }) = stack.last_mut() {
                            *depth += 1;
                        }
                        self.advance(1);
                        continue;
                    }
                    if b == f_close {
                        let popped = if let Some(Frame::Code { depth, .. }) = stack.last_mut() {
                            *depth -= 1;
                            *depth == 0
                        } else {
                            false
                        };
                        if popped {
                            stack.pop();
                            if stack.is_empty() {
                                let content = self.src[start..self.pos].to_owned();
                                self.advance(1);
                                return Ok(content);
                            }
                        }
                        self.advance(1);
                        continue;
                    }
                    let _ = self.advance_char();
                }
            }
        }

        Err(Self::err_at(
            open_span,
            format!(
                "unterminated `{}` (missing `{}`)",
                open as char, close as char
            ),
        ))
    }
}

/// Checks whether the quote at `bytes[quote_pos]` is immediately preceded by a standalone Python
/// f-string prefix (`f`, `F`, `rf`, `fr`, `rF`, `fR`, `Rf`, `Fr`, `RF`, `FR`).
const fn is_python_fstring_quote(bytes: &[u8], quote_pos: usize) -> bool {
    if quote_pos == 0 {
        return false;
    }
    let mut start = quote_pos;
    let mut len = 0usize;
    let mut has_f = false;
    while start > 0 && len < 2 {
        let prev = bytes[start - 1];
        match prev {
            b'f' | b'F' => {
                has_f = true;
                start -= 1;
                len += 1;
            }
            b'r' | b'R' => {
                start -= 1;
                len += 1;
            }
            _ => break,
        }
    }
    if !has_f {
        return false;
    }
    // Must not be the tail of a longer identifier such as `if"x"` or `self"x"`.
    start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
}

/// Advances `base` span from the start of `outer` to the byte offset of `sub` inside `outer`.
fn advance_span_to_subslice(base: Span, outer: &str, sub: &str) -> Span {
    let base_ptr = outer.as_ptr() as usize;
    let sub_ptr = sub.as_ptr() as usize;
    if sub_ptr < base_ptr || sub_ptr > base_ptr + outer.len() {
        return base;
    }
    let rel = sub_ptr - base_ptr;
    let mut line = base.line;
    let mut col = base.col;
    for &b in &outer.as_bytes()[..rel] {
        if b == b'\n' {
            line += 1;
            col = 1;
        } else if (b & 0xC0) != 0x80 {
            col += 1;
        }
    }
    Span {
        start: base.start + rel,
        end: base.start + rel + sub.len(),
        line,
        col,
    }
}

/// Strips a block keyword (`#if`, `:elif`, etc.) only at a non-identifier boundary so
/// `{#ifdef x}` is not misparsed as `{#if def x}`.
fn strip_block_keyword<'a>(inner: &'a str, kw: &str) -> Option<&'a str> {
    let rest = inner.strip_prefix(kw)?;
    match rest.as_bytes().first() {
        None => Some(rest),
        Some(&b) if b.is_ascii_alphanumeric() || b == b'_' => None,
        Some(_) => Some(rest),
    }
}

fn is_valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Locates `</script>` or `</style>` (allowing optional horizontal whitespace before `>`).
/// When `skip_strings` is true, occurrences inside closed single/double/triple/template string
/// literals are skipped, falling back to the literal match if an unclosed string prevents
/// finding the closing tag.
fn find_raw_closing_tag(src: &str, prefix: &str, skip_strings: bool) -> Option<(usize, usize)> {
    let literal_match = |haystack: &str| -> Option<(usize, usize)> {
        let mut offset = 0usize;
        while let Some(rel) = haystack[offset..].find(prefix) {
            let pos = offset + rel;
            let after = pos + prefix.len();
            let rest = &haystack[after..];
            let ws_len = rest
                .bytes()
                .take_while(|&b| b.is_ascii_whitespace())
                .count();
            if rest.as_bytes().get(ws_len) == Some(&b'>') {
                return Some((pos, prefix.len() + ws_len + 1));
            }
            offset = after;
        }
        None
    };

    if !skip_strings {
        return literal_match(src);
    }

    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            let triple = b != b'`' && bytes.get(i + 1) == Some(&b) && bytes.get(i + 2) == Some(&b);
            let mut j = i + if triple { 3 } else { 1 };
            let mut closed = false;
            while j < bytes.len() {
                let c = bytes[j];
                if c == b'\\' {
                    j += 1;
                    if let Some(ch) = src[j..].chars().next() {
                        j += ch.len_utf8();
                    }
                    continue;
                }
                if triple {
                    if c == b && bytes.get(j + 1) == Some(&b) && bytes.get(j + 2) == Some(&b) {
                        j += 3;
                        closed = true;
                        break;
                    }
                } else {
                    if c == b {
                        j += 1;
                        closed = true;
                        break;
                    }
                    if c == b'\n' && b != b'`' {
                        // Single-line string didn't close on this line.
                        break;
                    }
                }
                j += 1;
            }
            if closed {
                i = j;
                continue;
            }
        }
        if src[i..].starts_with(prefix) {
            let after = i + prefix.len();
            let rest = &src[after..];
            let ws_len = rest
                .bytes()
                .take_while(|&c| c.is_ascii_whitespace())
                .count();
            if rest.as_bytes().get(ws_len) == Some(&b'>') {
                return Some((i, prefix.len() + ws_len + 1));
            }
        }
        i += 1;
    }
    literal_match(src)
}

/// Strips a YAML inline `# ...` comment outside single/double quotes.
fn strip_yaml_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if q == b'"' && b == b'\\' {
                i += 1;
                if let Some(ch) = s[i..].chars().next() {
                    i += ch.len_utf8();
                }
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => return s[..i].trim(),
            _ => {}
        }
        i += 1;
    }
    s.trim()
}

fn strip_yaml_scalar(raw: &str) -> String {
    let s = strip_yaml_comment(raw);
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    s.to_owned()
}

fn parse_event_spec(raw: &str) -> Result<(String, EventModifiers), String> {
    let mut parts = raw.split('|');
    let event = parts.next().unwrap_or("").trim().to_owned();
    if event.is_empty() {
        return Err("missing event name after `on:`".to_owned());
    }
    let mut mods = EventModifiers::EMPTY;
    for part in parts {
        match part.trim() {
            "stop" => mods = mods.with(EventModifiers::STOP),
            "prevent" => mods = mods.with(EventModifiers::PREVENT),
            "self" => mods = mods.with(EventModifiers::SELF),
            "keep-focus" => mods = mods.with(EventModifiers::KEEP_FOCUS),
            "not-in-field" => mods = mods.with(EventModifiers::NOT_IN_FIELD),
            "coalesce" => mods = mods.with(EventModifiers::COALESCE),
            other => return Err(format!("unknown event modifier `|{other}`")),
        }
    }
    Ok((event, mods))
}

fn parse_bind_debounce(raw: &str, span: Span) -> Result<u32, ParseError> {
    let mut debounce = 0u32;
    for part in raw.split('|').skip(1) {
        if let Some(ms) = part.strip_prefix("debounce:") {
            debounce = ms.trim().parse::<u32>().map_err(|_| ParseError {
                message: format!("invalid debounce duration `{ms}`"),
                line: span.line,
                col: span.col,
            })?;
        } else {
            return Err(ParseError {
                message: format!("unknown `bind:value` modifier `|{part}`"),
                line: span.line,
                col: span.col,
            });
        }
    }
    Ok(debounce)
}

fn parse_each_header(
    raw: &str,
) -> Result<(String, String, Option<String>, Option<String>), String> {
    // Syntax:
    //   <iterable> as <item>[, <index>] [(<key_expr>)]
    //   <iterable> as (<k>, <v>)[, <index>] [(<key_expr>)]
    //   <iterable> as [<k>, <v>][, <index>] [(<key_expr>)]
    // Search for the LAST top-level `as` keyword so TS `items as Item[] as item` works too.
    let as_pos = find_last_top_level_keyword(raw, "as")
        .ok_or_else(|| format!("invalid {{#each}} syntax (expected `as`): `{raw}`"))?;
    let iterable = raw[..as_pos].trim().to_owned();
    if iterable.is_empty() {
        return Err(format!("missing iterable expression in {{#each}}: `{raw}`"));
    }
    let tail = raw[as_pos + 2..].trim();
    if tail.is_empty() {
        return Err(format!("missing item variable in {{#each}}: `{raw}`"));
    }

    // Check if the item binding itself starts with tuple/list destructuring `(...)` or `[...]`.
    let (item_var, after_item) = if let Some(first) = tail.as_bytes().first().copied()
        && matches!(first, b'(' | b'[')
    {
        let close = if first == b'(' { b')' } else { b']' };
        let end = find_matching_delimiter(tail, first, close)
            .ok_or_else(|| format!("unterminated destructuring pattern in {{#each}}: `{raw}`"))?;
        let pattern = tail[..=end].trim();
        let inner = pattern[1..pattern.len() - 1].trim();
        if inner.is_empty() {
            return Err(format!("empty destructuring pattern in {{#each}}: `{raw}`"));
        }
        (pattern.to_owned(), tail[end + 1..].trim())
    } else {
        // Parse identifier(s) up to optional trailing `(key_expr)`.
        let (vars_part, key_expr) = split_trailing_key_expr(tail, raw)?;
        let parts: Vec<&str> = vars_part.split(',').map(str::trim).collect();
        if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
            return Err(format!("invalid binding in {{#each}}: `{raw}`"));
        }
        for &p in &parts {
            if !is_valid_ident(p) {
                return Err(format!("invalid binding identifier `{p}` in {{#each}}: `{raw}`"));
            }
        }
        return match parts.as_slice() {
            [item] => Ok((iterable, (*item).to_owned(), None, key_expr)),
            [item, idx] => Ok((iterable, (*item).to_owned(), Some((*idx).to_owned()), key_expr)),
            _ => Ok((iterable, parts.join(", "), None, key_expr)),
        };
    };

    // After destructured item pattern `(k, v)` or `[k, v]`, parse optional `, idx` and `(key)`.
    let (index_var, rest_for_key) = if let Some(after_comma) = after_item.strip_prefix(',') {
        let after_comma = after_comma.trim_start();
        let ident_end = after_comma
            .bytes()
            .take_while(|&b| b.is_ascii_alphanumeric() || b == b'_')
            .count();
        let idx = &after_comma[..ident_end];
        if !is_valid_ident(idx) {
            return Err(format!(
                "invalid index variable in {{#each}}: `{raw}`"
            ));
        }
        (Some(idx.to_owned()), after_comma[ident_end..].trim())
    } else {
        (None, after_item)
    };

    let key_expr = if rest_for_key.is_empty() {
        None
    } else if rest_for_key.starts_with('(') {
        let end = find_matching_delimiter(rest_for_key, b'(', b')')
            .ok_or_else(|| format!("unterminated key expression in {{#each}}: `{raw}`"))?;
        if !rest_for_key[end + 1..].trim().is_empty() {
            return Err(format!(
                "unexpected trailing tokens after key expression in {{#each}}: `{raw}`"
            ));
        }
        let key = rest_for_key[1..end].trim();
        if key.is_empty() {
            return Err(format!("empty key expression in {{#each}}: `{raw}`"));
        }
        Some(key.to_owned())
    } else {
        return Err(format!(
            "unexpected tokens `{rest_for_key}` in {{#each}}: `{raw}`"
        ));
    };

    Ok((iterable, item_var, index_var, key_expr))
}

fn split_trailing_key_expr<'a>(
    tail: &'a str,
    full_raw: &str,
) -> Result<(&'a str, Option<String>), String> {
    if let Some(paren_pos) = find_top_level_char(tail, b'(') {
        let vars = tail[..paren_pos].trim();
        let key_part = tail[paren_pos..].trim();
        let end = find_matching_delimiter(key_part, b'(', b')')
            .ok_or_else(|| format!("unterminated key expression in {{#each}}: `{full_raw}`"))?;
        if !key_part[end + 1..].trim().is_empty() {
            return Err(format!(
                "unexpected trailing tokens after key expression in {{#each}}: `{full_raw}`"
            ));
        }
        let key = key_part[1..end].trim();
        if key.is_empty() {
            return Err(format!("empty key expression in {{#each}}: `{full_raw}`"));
        }
        Ok((vars, Some(key.to_owned())))
    } else {
        Ok((tail, None))
    }
}

/// Finds the byte index of the closing delimiter matching `s.as_bytes()[0] == open`,
/// skipping nested pairs and single/double/triple/template strings.
fn find_matching_delimiter(s: &str, open: u8, close: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&open) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = skip_string_literal(s, i);
            continue;
        }
        if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Skips a single/double/triple-quoted string or JS template literal starting at `start`,
/// returning the byte index immediately after the closing quote (or `s.len()` if unterminated).
fn skip_string_literal(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let quote = bytes[start];
    let is_fstring = quote != b'`' && is_python_fstring_quote(bytes, start);
    let triple =
        quote != b'`' && bytes.get(start + 1) == Some(&quote) && bytes.get(start + 2) == Some(&quote);
    let mut i = start + if triple { 3 } else { 1 };
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 1;
            if let Some(ch) = s[i..].chars().next() {
                i += ch.len_utf8();
            }
            continue;
        }
        if triple {
            if b == quote && bytes.get(i + 1) == Some(&quote) && bytes.get(i + 2) == Some(&quote) {
                return i + 3;
            }
        } else if b == quote {
            return i + 1;
        }
        if is_fstring && b == b'{' {
            if bytes.get(i + 1) == Some(&b'{') {
                i += 2;
                continue;
            }
            if let Some(end) = find_matching_delimiter(&s[i..], b'{', b'}') {
                i += end + 1;
                continue;
            }
        }
        if quote == b'`' && b == b'$' && bytes.get(i + 1) == Some(&b'{')
            && let Some(end) = find_matching_delimiter(&s[i + 1..], b'{', b'}')
        {
            i += 1 + end + 1;
            continue;
        }
        i += 1;
    }
    bytes.len()
}

fn find_last_top_level_keyword(s: &str, kw: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut last_match = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = skip_string_literal(s, i);
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ if depth == 0 && s[i..].starts_with(kw) => {
                let before_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
                let after_ok = i + kw.len() == bytes.len()
                    || bytes[i + kw.len()].is_ascii_whitespace();
                if before_ok && after_ok {
                    last_match = Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    last_match
}

fn find_top_level_char(s: &str, target: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = skip_string_literal(s, i);
            continue;
        }
        if depth == 0 && b == target {
            return Some(i);
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Splits `{expr:format_spec}` at a top-level `:` when the right-hand side is a genuine Python
/// format specifier (e.g. `.2f`, `04d`, `>10s`, `,d`, ` .2f`, `%Y-%m-%d`) rather than a Python
/// slice `a[1:3]`, `lambda x: x`, walrus `:=`, dict literal `{"a": 1}`, or JS ternary `a ? b : c`.
fn split_format_spec(raw: &str) -> (&str, Option<&str>) {
    let bytes = raw.as_bytes();
    let mut depth = 0usize;
    let mut ternary_depth = 0usize;
    let mut lambda_depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = skip_string_literal(raw, i);
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b'?' if depth == 0 => {
                // Ignore JS/TS optional chaining `?.` and nullish coalescing `??`.
                let prev_q = i > 0 && bytes[i - 1] == b'?';
                let next_is_q_or_dot = matches!(bytes.get(i + 1), Some(b'?' | b'.'));
                if !prev_q && !next_is_q_or_dot {
                    ternary_depth += 1;
                }
            }
            b'l' if depth == 0 && raw[i..].starts_with("lambda") => {
                let before_ok =
                    i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                let after_ok = bytes
                    .get(i + 6)
                    .is_none_or(|&c| !(c.is_ascii_alphanumeric() || c == b'_'));
                if before_ok && after_ok {
                    lambda_depth += 1;
                    i += 6;
                    continue;
                }
            }
            b':' if depth == 0 => {
                // Skip Python walrus operator `:=`.
                if bytes.get(i + 1) == Some(&b'=') {
                    i += 2;
                    continue;
                }
                if lambda_depth > 0 {
                    lambda_depth -= 1;
                } else if ternary_depth > 0 {
                    ternary_depth -= 1;
                } else {
                    let lhs = raw[..i].trim();
                    let rhs = raw[i + 1..].trim_end();
                    if !lhs.is_empty() && is_valid_format_spec(rhs) {
                        return (lhs, Some(rhs));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    (raw, None)
}

/// Validates Python PEP 3101 format specs (`[[fill]align][sign][z][#][0][width][grouping][.prec][type]`)
/// and `strftime` specs (`%Y-%m-%d`, `%H:%M:%S`).
fn is_valid_format_spec(spec: &str) -> bool {
    if spec.trim().is_empty() || spec.starts_with('=') || spec.contains(['\n', '\r']) {
        return false;
    }
    // `strftime`-style format specifiers (e.g. `{dt:%Y-%m-%d}`).
    if spec.starts_with('%') {
        return spec.len() >= 2 && !spec.contains(['{', '}', '"', '\'', ';']);
    }

    let chars: Vec<char> = spec.chars().collect();
    let mut i = 0usize;
    let is_align = |c: char| matches!(c, '<' | '>' | '=' | '^');

    // [[fill]align]
    if i + 1 < chars.len() && is_align(chars[i + 1]) && !matches!(chars[i], '{' | '}') {
        i += 2;
    } else if i < chars.len() && is_align(chars[i]) {
        i += 1;
    }
    // [sign]
    if i < chars.len() && matches!(chars[i], '+' | '-' | ' ') {
        i += 1;
    }
    // ["z"] (PEP 682 coerce negative zero)
    if i < chars.len() && chars[i] == 'z' {
        i += 1;
    }
    // ["#"]
    if i < chars.len() && chars[i] == '#' {
        i += 1;
    }
    // ["0"]
    if i < chars.len() && chars[i] == '0' {
        i += 1;
    }
    // [width]
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    // [grouping_option]
    if i < chars.len() && matches!(chars[i], ',' | '_') {
        i += 1;
    }
    // ["." precision]
    if i < chars.len() && chars[i] == '.' {
        i += 1;
        let start = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    // [type]
    if i < chars.len()
        && matches!(
            chars[i],
            'b' | 'c'
                | 'd'
                | 'e'
                | 'E'
                | 'f'
                | 'F'
                | 'g'
                | 'G'
                | 'n'
                | 'o'
                | 's'
                | 'x'
                | 'X'
                | '%'
        )
    {
        i += 1;
    }
    i == chars.len()
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let candidate = &after[..semi];
            if !candidate.contains('&')
                && let Some(decoded) = decode_entity(candidate)
            {
                out.push_str(&decoded);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn decode_entity(name: &str) -> Option<String> {
    let named = match name {
        "lt" => "<",
        "gt" => ">",
        "amp" => "&",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{00a0}",
        "middot" => "\u{00b7}",
        "rarr" => "\u{2192}",
        "larr" => "\u{2190}",
        "mdash" => "\u{2014}",
        "ndash" => "\u{2013}",
        "hellip" => "\u{2026}",
        "copy" => "\u{00a9}",
        _ => "",
    };
    if !named.is_empty() {
        return Some(named.to_owned());
    }
    if let Some(num) = name.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num.parse::<u32>().ok()?
        };
        return char::from_u32(code).map(|c| c.to_string());
    }
    None
}

fn trim_boundary_whitespace(nodes: &mut Vec<TemplateNode>) {
    // Drop pure whitespace text nodes that contain newlines between sibling tags, while
    // preserving meaningful inline spaces (e.g. `<span>{a} ({b})</span>`).
    nodes.retain(|n| match n {
        TemplateNode::Text(t) => !(t.contains('\n') && t.trim().is_empty()),
        _ => true,
    });
    if let Some(TemplateNode::Text(first)) = nodes.first_mut() {
        let trimmed = first.trim_start_matches(['\n', '\r', '\t']);
        if trimmed.len() != first.len() {
            *first = trimmed.to_owned();
        }
    }
    if let Some(TemplateNode::Text(last)) = nodes.last_mut() {
        let trimmed = last.trim_end_matches(['\n', '\r', '\t']);
        if trimmed.len() != last.len() {
            *last = trimmed.to_owned();
        }
    }
    nodes.retain(|n| !matches!(n, TemplateNode::Text(t) if t.is_empty()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_sui_component() {
        let src = r#"---
slot: "pane.body"
id: "my.component"
retain: "fragment" # comment
---

<script>
	count = 0
	items = []
</script>

<!-- comment -->
<div class="box" class:empty={len(items) == 0} style:--n={count}>
	<span>{count} ({doubled():.0f})</span>
	<i:search/>
	<i:{icon_name}/>
	<input bind:value|debounce:50={query} on:keydown|prevent|stop={on_key}/>
	{#if len(items) == 0}
		<p>Empty</p>
	{:else}
		{#each items as item, i (item.id)}
			<div animate:flip={{ "ms": 200 }}>{item.name}</div>
		{:empty}
			<span>none</span>
		{/each}
	{/if}
	<#vlist source={rows} stride={25} overscan={8} pin={cur} as row, idx (row.key)>
		<div>{row.name}</div>
	</#vlist>
	<kit.SearchField value={query}/>
</div>

<style>
	:host { display: flex; }
</style>
"#;
        let ast = parse_sui(src).expect("parse_sui");
        assert_eq!(ast.frontmatter.get("slot").map(String::as_str), Some("pane.body"));
        assert_eq!(ast.frontmatter.get("retain").map(String::as_str), Some("fragment"));
        assert_eq!(ast.script.as_ref().expect("script").lang, ScriptLang::Python);
        let style = ast.style.as_ref().expect("style");
        assert!(style.source.contains(":host"));
        assert!(!style.scoped);
        assert_eq!(ast.template.len(), 1);
        let TemplateNode::Element(root) = &ast.template[0] else {
            panic!("expected root div");
        };
        assert_eq!(root.kind, ElementKind::Html("div".to_owned()));
        assert!(
            root.attrs
                .iter()
                .any(|a| matches!(a, Attr::ClassToggle { class, .. } if class == "empty"))
        );
        assert!(
            root.attrs
                .iter()
                .any(|a| matches!(a, Attr::StyleProp { prop, .. } if prop == "--n"))
        );
    }

    #[test]
    fn parses_ts_script_match_and_memo() {
        let src = r#"
<script lang="ts">
export let count = 0;
</script>
{#memo (count)}
	{#match state}
		<!-- leading comment -->
		{:case "a"}<span>A</span>
		{:case _}<span>Other</span>
	{/match}
{/memo}
"#;
        let ast = parse_sui(src).expect("parse_sui");
        assert_eq!(
            ast.script.as_ref().expect("script").lang,
            ScriptLang::TypeScript
        );
        assert!(matches!(ast.template[0], TemplateNode::Memo { .. }));
    }

    #[test]
    fn parses_frontmatter_metadata_nested_props_and_quoted_hashes() {
        let src = r##"---
name: "search-box"
version: 1.2.0
description: "Uses #hashtag inside quotes" # trailing comment
color: '#ff00aa' # pink
props:
  placeholder: "Search..."
  debounce: 150
inputs:
  - query
  - filter
---
<div/>
"##;
        let ast = parse_sui(src).expect("parse_sui");
        assert_eq!(ast.frontmatter["name"], "search-box");
        assert_eq!(ast.frontmatter["version"], "1.2.0");
        assert_eq!(
            ast.frontmatter["description"],
            "Uses #hashtag inside quotes"
        );
        assert_eq!(ast.frontmatter["color"], "#ff00aa");
        assert_eq!(ast.frontmatter["props.placeholder"], "Search...");
        assert_eq!(ast.frontmatter["props.debounce"], "150");
        assert_eq!(ast.frontmatter["inputs"], "query, filter");
    }

    #[test]
    fn parses_explicit_template_block_and_style_attrs() {
        let src = r#"
<script>
    title = "Hello"
</script>
<template>
    <h1>{title}</h1>
    <p>Body</p>
</template>
<style scoped lang="css">
    h1 { color: red; }
</style>
"#;
        let ast = parse_sui(src).expect("parse_sui");
        assert_eq!(ast.template.len(), 2);
        let style = ast.style.expect("style");
        assert!(style.scoped);
        assert_eq!(style.lang.as_deref(), Some("css"));
        assert!(style.source.contains("color: red"));
    }

    #[test]
    fn parses_shorthand_attrs_bind_checked_and_all_directives() {
        let src = r#"
<div
    {id}
    {disabled}
    part="card"
    retain="alive"
    key-scope="board"
    class:active
    class:selected={is_selected}
    style:color={fg}
    style:--depth={d}
    ref={card_ref}
    animate:flip={{"ms": 150}}
    animate:glide={card.id}
    out:exit="fade"
    out:exit:class="closing"
    use:drag={card}
    use:drop={on_drop}
    use:swipe={{"axis": "x"}}
    use:follow={sticky}
    use:preserve-focus
    on:click|stop|prevent|self|keep-focus|not-in-field|coalesce={on_click}
>
    <input type="checkbox" bind:checked={done} bind:this={cb_el}>
    <input bind:value|debounce:200={text}>
    <br>
    <img src="a.png" alt="pic">
    <hr>
</div>
"#;
        let ast = parse_sui(src).expect("parse_sui");
        let TemplateNode::Element(div) = &ast.template[0] else {
            panic!("expected div");
        };
        assert!(div.attrs.iter().any(|a| matches!(a, Attr::Dynamic { name, expr, .. } if name == "id" && expr == "id")));
        assert!(div.attrs.iter().any(|a| matches!(a, Attr::Dynamic { name, expr, .. } if name == "disabled" && expr == "disabled")));
        assert!(div.attrs.iter().any(|a| matches!(a, Attr::ClassToggle { class, expr, .. } if class == "active" && expr == "active")));
        assert!(div.attrs.iter().any(|a| matches!(a, Attr::Event { event, modifiers, .. }
            if event == "click"
                && modifiers.contains(EventModifiers::STOP)
                && modifiers.contains(EventModifiers::PREVENT)
                && modifiers.contains(EventModifiers::SELF)
                && modifiers.contains(EventModifiers::KEEP_FOCUS)
                && modifiers.contains(EventModifiers::NOT_IN_FIELD)
                && modifiers.contains(EventModifiers::COALESCE)
        )));
        assert_eq!(div.children.len(), 5);
        let TemplateNode::Element(cb) = &div.children[0] else {
            panic!("expected checkbox input");
        };
        assert!(cb.attrs.iter().any(|a| matches!(a, Attr::BindChecked { expr, .. } if expr == "done")));
        assert!(cb.attrs.iter().any(|a| matches!(a, Attr::Ref { expr, .. } if expr == "cb_el")));
    }

    #[test]
    fn parses_svg_and_all_void_tags() {
        let src = r##"
<div>
    <area href="a"><base href="/"><br><col><embed src="x"><hr>
    <img src="i"><input><link rel="s"><meta charset="utf-8">
    <param name="p"><source src="s"><track src="t"><wbr>
    <svg viewBox="0 0 24 24">
        <defs><linearGradient id="g"><stop offset="0%"/></linearGradient></defs>
        <path d="M0 0 L10 10" xlink:href="#g"/>
    </svg>
</div>
"##;
        let ast = parse_sui(src).expect("parse_sui");
        let TemplateNode::Element(div) = &ast.template[0] else {
            panic!("expected div");
        };
        assert_eq!(div.children.len(), 15);
        let TemplateNode::Element(svg) = &div.children[14] else {
            panic!("expected svg");
        };
        assert_eq!(svg.kind, ElementKind::Html("svg".to_owned()));
        assert_eq!(svg.children.len(), 2);
    }

    #[test]
    fn parses_tricky_brace_balancing_and_format_specs() {
        let src = r####"
<div>
    <span>{price:.2f}</span>
    <span>{a[1:3]}</span>
    <span>{a[1:3]:.2f}</span>
    <span>{lambda x: x}</span>
    <span>{f(1) if ok else lambda x: x}</span>
    <span>{lambda_val:.2f}</span>
    <span>{{"a": 1, "b": {"c": "}"}}}</span>
    <span>{"""triple "quote" } inside"""}</span>
    <span>{f"nested { {'k': 'v'} } end"}</span>
    <span>{user?.price:.2f}</span>
    <span>{count ?? 0:04d}</span>
    <span>{cond ? "yes" : "no"}</span>
    <span>{val: .2f}</span>
    <span>{dt:%Y-%m-%d}</span>
</div>
"####;
        let ast = parse_sui(src).expect("parse_sui");
        let TemplateNode::Element(div) = &ast.template[0] else {
            panic!("expected div");
        };
        let specs: Vec<(&str, Option<&str>)> = div
            .children
            .iter()
            .map(|c| {
                let TemplateNode::Element(span) = c else {
                    panic!("expected span");
                };
                let TemplateNode::Interpolation {
                    expr, format_spec, ..
                } = &span.children[0]
                else {
                    panic!("expected interpolation");
                };
                (expr.as_str(), format_spec.as_deref())
            })
            .collect();

        assert_eq!(specs[0], ("price", Some(".2f")));
        assert_eq!(specs[1], ("a[1:3]", None));
        assert_eq!(specs[2], ("a[1:3]", Some(".2f")));
        assert_eq!(specs[3], ("lambda x: x", None));
        assert_eq!(specs[4], ("f(1) if ok else lambda x: x", None));
        assert_eq!(specs[5], ("lambda_val", Some(".2f")));
        assert_eq!(specs[6], (r#"{"a": 1, "b": {"c": "}"}}"#, None));
        assert_eq!(specs[7], (r#""""triple "quote" } inside""""#, None));
        assert_eq!(specs[8], (r#"f"nested { {'k': 'v'} } end""#, None));
        assert_eq!(specs[9], ("user?.price", Some(".2f")));
        assert_eq!(specs[10], ("count ?? 0", Some("04d")));
        assert_eq!(specs[11], (r#"cond ? "yes" : "no""#, None));
        assert_eq!(specs[12], ("val", Some(" .2f")));
        assert_eq!(specs[13], ("dt", Some("%Y-%m-%d")));
    }

    #[test]
    fn parses_each_variants_destructuring_and_nested_paren_keys() {
        let src = r#"
<div>
    {#each items as item}<span>{item}</span>{/each}
    {#each items as item, idx}<span>{idx}:{item}</span>{/each}
    {#each items as item (str(item.id) + "_" + str(item.ver))}<span>{item}</span>{/each}
    {#each d.items() as k, v}<span>{k}={v}</span>{/each}
    {#each d.items() as (k, v), i (hash((k, v)))}<span>{k}:{v}:{i}</span>{/each}
    {#each pairs as [a, b] (a)}<span>{a}{b}</span>{/each}
</div>
"#;
        let ast = parse_sui(src).expect("parse_sui");
        let TemplateNode::Element(div) = &ast.template[0] else {
            panic!("expected div");
        };
        assert_eq!(div.children.len(), 6);

        let TemplateNode::Each {
            item_var,
            index_var,
            key_expr,
            ..
        } = &div.children[2]
        else {
            panic!("expected each");
        };
        assert_eq!(item_var, "item");
        assert_eq!(index_var.as_deref(), None);
        assert_eq!(
            key_expr.as_deref(),
            Some(r#"str(item.id) + "_" + str(item.ver)"#)
        );

        let TemplateNode::Each {
            item_var,
            index_var,
            key_expr,
            ..
        } = &div.children[4]
        else {
            panic!("expected destructured each");
        };
        assert_eq!(item_var, "(k, v)");
        assert_eq!(index_var.as_deref(), Some("i"));
        assert_eq!(key_expr.as_deref(), Some("hash((k, v))"));

        let TemplateNode::Each {
            item_var,
            index_var,
            key_expr,
            ..
        } = &div.children[5]
        else {
            panic!("expected bracket destructured each");
        };
        assert_eq!(item_var, "[a, b]");
        assert_eq!(index_var.as_deref(), None);
        assert_eq!(key_expr.as_deref(), Some("a"));
    }

    #[test]
    fn parses_all_native_primitives_and_slots() {
        let src = r#"
<div>
    <slot/>
    <slot name="header"><span>Default</span></slot>
    <#vgrid source={cells} stride={40} as cell, i (cell.id)><div>{cell}</div></#vgrid>
    <#layer popover anchor={btn} side="bottom" dismiss="light" focus="restore"><p>Pop</p></#layer>
    <#split direction="horizontal" shares={s} on:resize={on_res}><div/><div/></#split>
    <#canvas width={300} height={200} on:hit={on_hit}><rect x={0} y={0} w={10} h={10}/></#canvas>
    <#embed kind="terminal" cols={80}/>
</div>
"#;
        let ast = parse_sui(src).expect("parse_sui");
        let TemplateNode::Element(div) = &ast.template[0] else {
            panic!("expected div");
        };
        assert_eq!(div.children.len(), 7);
    }

    #[test]
    fn script_containing_closing_tag_in_string_parses_cleanly() {
        let src = "<script>\n\ts = \"</script>\"\n\tx = 1\n</script>\n<div>{x}</div>\n";
        let ast = parse_sui(src).expect("parse_sui");
        let sb = ast.script.expect("script");
        assert!(sb.raw_source.contains("x = 1"));
    }

    #[test]
    fn reports_exact_line_numbers_on_malformed_templates() {
        // Mismatched closing tag
        let err = parse_sui("<div>\n  <span>\n  </div>\n").expect_err("mismatch");
        assert_eq!(err.line, 3);
        assert!(err.message.contains("mismatched closing tag"));

        // Unclosed block
        let err = parse_sui("<div>\n  {#if ok}\n    <p>hi</p>\n").expect_err("unclosed if");
        assert_eq!(err.line, 2);

        // Bad frontmatter line number (no off-by-one!)
        let err = parse_sui("---\nname: ok\nbad line\n---\n<div/>\n").expect_err("bad fm");
        assert_eq!(err.line, 3);

        // Unknown event modifier
        let err = parse_sui("\n<button on:click|bogus={f}/>").expect_err("bad mod");
        assert_eq!(err.line, 2);

        // Unknown bind modifier
        let err = parse_sui("\n\n<input bind:value|nope={q}/>").expect_err("bad bind mod");
        assert_eq!(err.line, 3);

        // Empty interpolation
        let err = parse_sui("\n<span>{}</span>").expect_err("empty interp");
        assert_eq!(err.line, 2);

        // Unknown control block (boundary check: #ifdef is NOT #if)
        let err = parse_sui("{#ifdef foo}x{/if}").expect_err("ifdef");
        assert_eq!(err.line, 1);
        assert!(err.message.contains("unknown control block"));
    }
}
