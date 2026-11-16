//! Native tokenizer bridge for the unchanged Python 3.14 `tokenize` module.
//!
//! The compiler lexer supplies significant tokens. This adapter restores comments,
//! non-logical newlines, public token numbers and character-based source coordinates.
//! Completed logical chunks are discarded; a short lexical indentation prelude keeps
//! the compiler lexer in the correct state without retaining or relexing the file.
//!
//! This is deliberately a compiler-lexer bridge, not a second Python lexer. The
//! frontend rejects malformed numeric literals/identifiers, invalid punctuation,
//! mismatched brackets that CPython's public tokenizer may accept. Its fixed
//! nesting/digit limits also remain in force.

use abi::{RootRange, Value};
use core::cell::{Cell, RefCell};
use frontend::{SyntaxError, SyntaxErrorKind, lex, token::TokenKind};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags,
    attribute, bytes, native, number, string, tuple,
};
use vm::{TypeKey, VmThread};

/// Registry identity of `_tokenize.TokenizerIter`.
pub static TOKENIZER_ITER: TypeKey = TypeKey::new("_tokenize.TokenizerIter");

struct Tokenizer {
    readline: Value,
    encoding: Value,
    extra: bool,
    busy: Cell<bool>,
    state: RefCell<State>,
}

// SAFETY: the only Python references are immutable and both are traced. All mutable
// state contains Rust-owned text and offsets only; destruction never touches Python.
unsafe impl native::NativeObject for Tokenizer {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.readline);
        tracer.value(self.encoding);
    }
}

#[derive(Clone, Copy)]
struct Record {
    kind: u8,
    lo: usize,
    hi: usize,
}

#[derive(Clone, Copy)]
enum Mode {
    Literal { middle: u8, start: usize },
    Field { middle: u8, depth: usize },
    Format { middle: u8, depth: usize },
}

struct Line {
    start: usize,
    end: usize,
    raw_start: usize,
    raw_end: usize,
    row: usize,
    removed: Vec<usize>,
    synthetic: bool,
    lone_cr: bool,
}

#[derive(Default)]
struct State {
    source: String,
    raw: String,
    lines: Vec<Line>,
    prelude: usize,
    indents: Vec<String>,
    records: Vec<Record>,
    cursor: usize,
    rows: usize,
    eof: bool,
    finished: bool,
    compact: bool,
    error: Option<SyntaxError>,
    error_literal: Option<(usize, u8)>,
    last_line: String,
}

/// Creates `_tokenize` and its public native iterator type.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "TokenizerIter",
            module: "_tokenize",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: METHODS,
        },
        &[],
    )?;
    vm.register_type(&TOKENIZER_ITER, ty);
    rooted(&mut vm.rt, |rt, values| {
        // SAFETY: init receives this same interpreter's runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        values[0] = crate::module::new(vm, "_tokenize")?;
        let value = ty.value(&vm.rt);
        crate::module::add(vm, values[0], "TokenizerIter", value)?;
        Ok(values[0])
    })
}

fn rooted<T>(
    rt: &mut Rt,
    body: impl FnOnce(&mut Rt, &mut [Value; 6]) -> PyResult<T>,
) -> PyResult<T> {
    let mut values = [Value::NONE; 6];
    let mut roots = RootRange::new(values.as_ptr(), values.len());
    // SAFETY: the stack array and root node stay at fixed addresses through unlink.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = body(rt, &mut values);
    // SAFETY: this node was linked above; every return passes through this unlink.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}

fn new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let names = Gc::<tuple::Tuple>::downcast(names);
    let count = names.map_or(0, tuple::len);
    let positional = args.len() - count;
    if positional != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("tokenizeriter() takes exactly 1 positional argument ({positional} given)"),
        ));
    }
    let mut extra = None;
    let mut encoding = Value::NONE;
    for index in 0..count {
        let key = tuple::as_slice(&names.expect("keyword names"))[index];
        let text = Gc::<string::Str>::downcast(key)
            .expect("keyword str")
            .to_string();
        match text.as_str() {
            "extra_tokens" => extra = Some(args[positional + index]),
            "encoding" => {
                encoding = args[positional + index];
                if Gc::<string::Str>::downcast(encoding).is_none() {
                    let name = if encoding.is_none() {
                        "None".to_owned()
                    } else {
                        rt.type_name(encoding).to_string()
                    };
                    return Err(rt.raise(
                        Exc::TypeError,
                        format!("tokenizeriter() argument 'encoding' must be str, not {name}"),
                    ));
                }
                if string::code_points(Gc::<string::Str>::downcast(encoding).expect("encoding str"))
                    .any(|point| point == 0)
                {
                    return Err(rt.raise(Exc::ValueError, "embedded null character"));
                }
            }
            _ => {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("tokenizeriter() got an unexpected keyword argument '{text}'"),
                ));
            }
        }
    }
    let Some(extra) = extra else {
        return Err(rt.raise(
            Exc::TypeError,
            "tokenizeriter() missing required argument 'extra_tokens' (pos 2)",
        ));
    };
    let extra = number::truthy(rt, extra)?;
    let ty = Gc::<Type>::downcast(class).expect("native __new__ class");
    native::alloc(
        rt,
        ty,
        Tokenizer {
            readline: args[0],
            encoding,
            extra,
            busy: Cell::new(false),
            state: RefCell::new(State::default()),
        },
    )
}

const fn iter(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let tokenizer = native::get::<Tokenizer>(&this).expect("TokenizerIter payload");
    if tokenizer.busy.replace(true) {
        return Err(rt.raise(Exc::RuntimeError, "TokenizerIter is already executing"));
    }
    let result = advance(rt, tokenizer);
    tokenizer.busy.set(false);
    result
}

fn advance(rt: &mut Rt, tokenizer: &Tokenizer) -> PyResult<Value> {
    loop {
        {
            let mut state = tokenizer.state.borrow_mut();
            if let Some(error) = state.error.as_ref()
                && error.message.as_ref() == "source code string cannot contain null bytes"
            {
                let error = state.error.take().expect("NUL error");
                state.finished = true;
                return Err(state.raise_error(rt, error));
            }
            if state.cursor < state.records.len() {
                let record = state.records[state.cursor];
                let value = state.token(rt, record, tokenizer.extra)?;
                state.cursor += 1;
                return Ok(value);
            }
            if let Some(error) = state.error.take() {
                state.finished = true;
                return Err(state.raise_error(rt, error));
            }
            if state.finished || state.eof {
                state.finished = true;
                return Err(rt.raise(Exc::StopIteration, "EOF"));
            }
            if state.compact {
                state.reset_chunk();
            }
        }
        // No RefCell borrow survives a Python callback (including codec callbacks).
        let line = match rt.call(tokenizer.readline, &[]) {
            Ok(value) => Some(value),
            Err(_) if rt.catch(Exc::StopIteration) => None,
            Err(error) => return Err(error),
        };
        let text = match line {
            None => None,
            Some(value) if tokenizer.encoding.is_none() => {
                let Some(text) = Gc::<string::Str>::downcast(value) else {
                    return Err(rt.raise(Exc::TypeError, "readline() returned a non-string object"));
                };
                Some(rust_text(rt, text)?)
            }
            Some(value) => {
                if !rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS) {
                    return Err(rt.raise(Exc::TypeError, "readline() returned a non-bytes object"));
                }
                let data = bytes::as_vec(value).expect("bytes callback result");
                if data.is_empty() {
                    None
                } else {
                    Some(rooted(rt, |rt, values| {
                        values[0] = string::from_str(rt, "replace")?;
                        // TokenizerIter's explicit encoding overrides coding cookies.
                        // This decoder uses the runtime codec registry. Whole-file
                        // source decoding would reapply cookies and lose the raw
                        // CRLF text required in the returned token records.
                        values[1] = bytes::decode(rt, &data, tokenizer.encoding, values[0])?;
                        rust_text(
                            rt,
                            Gc::<string::Str>::downcast(values[1]).expect("text decoder"),
                        )
                    })?)
                }
            }
        };
        let mut state = tokenizer.state.borrow_mut();
        match text {
            Some(text) if !text.is_empty() => state.append(&text),
            _ => state.eof = true,
        }
        state.lex(tokenizer.extra);
    }
}

fn rust_text(rt: &mut Rt, text: Gc<string::Str>) -> PyResult<String> {
    let mut result = String::with_capacity(string::len(text));
    for point in string::code_points(text) {
        let Some(character) = char::from_u32(point) else {
            return Err(rt.raise(Exc::SyntaxError, "source contains a lone surrogate"));
        };
        result.push(character);
    }
    Ok(result)
}

impl State {
    fn reset_chunk(&mut self) {
        self.source.clear();
        self.raw.clear();
        self.lines.clear();
        // A lexer does not parse suites: one dummy number at each active indent
        // recreates its entire indentation stack, including tab-width checks.
        for indent in &self.indents {
            self.source.push_str(indent);
            self.source.push_str("0\n");
        }
        self.prelude = self.source.len();
        self.records.clear();
        self.cursor = 0;
        self.compact = false;
        self.error_literal = None;
    }

    fn append(&mut self, text: &str) {
        let start = self.source.len();
        let raw_start = self.raw.len();
        self.raw.push_str(text);
        let mut removed = Vec::new();
        let mut chars = text.char_indices().peekable();
        while let Some((_, character)) = chars.next() {
            if character == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
                removed.push(self.source.len() - start);
                continue;
            }
            self.source.push(character);
        }
        let lone_cr = self.source.ends_with('\r');
        if lone_cr {
            self.source.pop();
            self.source.push('\n');
        }
        let synthetic = !self.source.ends_with('\n');
        if synthetic {
            self.source.push('\n');
        }
        self.rows += 1;
        self.lines.push(Line {
            start,
            end: self.source.len(),
            raw_start,
            raw_end: self.raw.len(),
            row: self.rows,
            removed,
            synthetic,
            lone_cr,
        });
    }

    fn lex(&mut self, extra: bool) {
        if let Some(at) = self.source.bytes().position(|byte| byte == 0) {
            self.error = Some(SyntaxError::new(
                SyntaxErrorKind::Syntax,
                "source code string cannot contain null bytes",
                0,
                frontend::token::Span::empty(at as u32),
            ));
            return;
        }
        let lexed = lex::tokenize_prefix(&self.source);
        let complete = lexed.error.is_none();
        let mut records = core::mem::take(&mut self.records);
        records.clear();
        let mut at = self.prelude;
        let mut stack = if complete {
            core::mem::take(&mut self.indents)
        } else {
            Vec::new()
        };
        let mut modes = Vec::new();
        let mut depth = 0;
        for token in lexed.tokens {
            let lo = token.span.lo as usize;
            let hi = token.span.hi as usize;
            if lo < self.prelude {
                continue;
            }
            if token.kind == TokenKind::EndMarker {
                break;
            }
            if !self.eof && lo == self.source.len() {
                continue;
            }
            if extra {
                self.gaps(at, lo, &mut records);
            }
            match token.kind {
                TokenKind::FstringStart => modes.push(Mode::Literal {
                    middle: 60,
                    start: lo,
                }),
                TokenKind::TstringStart => modes.push(Mode::Literal {
                    middle: 63,
                    start: lo,
                }),
                TokenKind::FstringEnd | TokenKind::TstringEnd => {
                    modes.pop();
                }
                TokenKind::Lpar | TokenKind::Lsqb => depth += 1,
                TokenKind::Rpar | TokenKind::Rsqb => depth -= 1,
                TokenKind::Lbrace => {
                    let middle = match modes.last().copied() {
                        Some(Mode::Literal { middle, .. }) => Some(middle),
                        Some(Mode::Format { middle, .. }) => {
                            if self.source[lo..].starts_with("{{") {
                                records.push(Record {
                                    kind: middle,
                                    lo,
                                    hi: lo,
                                });
                            }
                            Some(middle)
                        }
                        _ => None,
                    };
                    depth += 1;
                    if let Some(middle) = middle {
                        modes.push(Mode::Field { middle, depth });
                    }
                }
                TokenKind::Colon => {
                    if let Some(Mode::Field {
                        middle,
                        depth: field,
                    }) = modes.last().copied()
                        && field == depth
                    {
                        *modes.last_mut().expect("field mode") = Mode::Format { middle, depth };
                    }
                }
                TokenKind::Rbrace => {
                    match modes.last().copied() {
                        Some(Mode::Format {
                            middle,
                            depth: field,
                        }) if field == depth => {
                            if !records
                                .last()
                                .is_some_and(|record| record.kind == middle && record.hi == lo)
                            {
                                records.push(Record {
                                    kind: middle,
                                    lo,
                                    hi: lo,
                                });
                            }
                            modes.pop();
                        }
                        Some(Mode::Field { depth: field, .. }) if field == depth => {
                            modes.pop();
                        }
                        _ => {}
                    }
                    depth -= 1;
                }
                _ => {}
            }
            if complete {
                if token.kind == TokenKind::Indent {
                    stack.push(self.source[lo..hi].to_owned());
                } else if token.kind == TokenKind::Dedent && lo < self.source.len() {
                    stack.pop();
                }
            }
            if matches!(
                token.kind,
                TokenKind::FstringMiddle | TokenKind::TstringMiddle
            ) {
                let mut begin = lo;
                let mut index = lo;
                while index + 1 < hi {
                    if matches!(self.source.as_bytes()[index], b'{' | b'}')
                        && self.source.as_bytes()[index + 1] == self.source.as_bytes()[index]
                    {
                        records.push(Record {
                            kind: token_number(token.kind),
                            lo: begin,
                            hi: index + 1,
                        });
                        index += 2;
                        begin = index;
                    } else {
                        index += 1;
                    }
                }
                if begin < hi {
                    records.push(Record {
                        kind: token_number(token.kind),
                        lo: begin,
                        hi,
                    });
                }
            } else {
                let (lo, hi) = if !extra && token.kind == TokenKind::Newline {
                    self.source[at..lo]
                        .find('#')
                        .map_or((lo, lo), |index| (at + index, lo))
                } else {
                    (lo, hi)
                };
                records.push(Record {
                    kind: if extra && token.kind.operator_text().is_some() {
                        55
                    } else {
                        token_number(token.kind)
                    },
                    lo,
                    hi,
                });
            }
            at = at.max(hi);
        }
        let incomplete = lexed.error.as_ref().is_some_and(|error| {
            error.message.as_ref() == "unclosed bracket"
                || error.message.starts_with("unexpected EOF")
                || (error.message.as_ref() == "unterminated string literal"
                    && self.multiline_string(error))
        });
        // The compiler lexer coalesces an entire literal middle, but CPython
        // publishes a middle immediately at each doubled brace, even if the
        // rest of a triple-quoted literal needs another readline call.
        if lexed
            .error
            .as_ref()
            .is_some_and(|error| error.message.as_ref() == "unterminated string literal")
            && let Some(Mode::Literal { middle, .. }) = modes.last().copied()
        {
            let mut begin = at;
            let mut index = at;
            while index + 1 < self.source.len() {
                let byte = self.source.as_bytes()[index];
                if matches!(byte, b'{' | b'}') && self.source.as_bytes()[index + 1] == byte {
                    records.push(Record {
                        kind: middle,
                        lo: begin,
                        hi: index + 1,
                    });
                    index += 2;
                    begin = index;
                } else {
                    index += 1;
                }
            }
        }
        if extra {
            let end = lexed.error.as_ref().map_or(self.source.len(), |error| {
                if error.message.as_ref() == "unterminated string literal" {
                    at
                } else if incomplete {
                    self.source.len()
                } else {
                    error.span.lo as usize
                }
            });
            self.gaps(at, end.max(at), &mut records);
        }
        if self.eof && complete && (extra || self.rows != 0) {
            records.push(Record {
                kind: 0,
                lo: self.source.len(),
                hi: self.source.len(),
            });
        }
        // The already returned prefix is stable: synthetic EOF tokens were never
        // published, and incomplete f/t middles are withheld by the lexer itself.
        if complete && !self.eof {
            self.indents = stack;
            self.compact = true;
            if let Some(last) = self.lines.last() {
                let significant = records.iter().any(|record| {
                    !matches!(record.kind, 0 | 5 | 6 | 65 | 66)
                        && self
                            .line_at(record.lo)
                            .is_some_and(|line| line.row == last.row)
                });
                self.last_line.clear();
                if significant {
                    self.last_line
                        .push_str(&self.raw[last.raw_start..last.raw_end]);
                }
            }
        }
        self.records = records;
        if let Some(error) = lexed.error
            && (self.eof || !incomplete)
        {
            self.error_literal = if error.message.as_ref() == "unterminated string literal"
                && matches!(
                    modes.last(),
                    Some(Mode::Literal { .. } | Mode::Format { .. })
                ) {
                modes.iter().rev().find_map(|mode| match *mode {
                    Mode::Literal { middle, start } => Some((start, middle)),
                    _ => None,
                })
            } else {
                None
            };
            self.error = Some(error);
        }
    }

    fn gaps(&self, mut at: usize, end: usize, records: &mut Vec<Record>) {
        let bytes = self.source.as_bytes();
        while at < end {
            match bytes[at] {
                b'#' => {
                    let lo = at;
                    while at < end && bytes[at] != b'\n' {
                        at += 1;
                    }
                    records.push(Record {
                        kind: 65,
                        lo,
                        hi: at,
                    });
                }
                b'\\' if bytes.get(at + 1) == Some(&b'\n') => at += 2,
                b'\n' => {
                    records.push(Record {
                        kind: 66,
                        lo: at,
                        hi: at + 1,
                    });
                    at += 1;
                }
                _ => at += 1,
            }
        }
    }

    fn line_at(&self, offset: usize) -> Option<&Line> {
        let index = self.lines.partition_point(|line| line.start <= offset);
        index.checked_sub(1).map(|index| &self.lines[index])
    }

    fn raw_offset(line: &Line, offset: usize) -> usize {
        let relative = offset.saturating_sub(line.start);
        let extra = line
            .removed
            .partition_point(|&position| position < relative);
        (line.raw_start + relative + extra).min(line.raw_end)
    }

    fn coordinate(&self, offset: usize, end: bool) -> (i64, i64) {
        let probe = if end {
            offset.saturating_sub(1)
        } else {
            offset
        };
        let Some(line) = self.line_at(probe) else {
            return (self.rows as i64 + 1, 0);
        };
        let raw = Self::raw_offset(line, offset);
        let mut col = xutf::Text::transcoded_len::<u32>(&self.raw[line.raw_start..raw]);
        if end && offset == line.end && (line.synthetic || line.lone_cr) {
            col += 1;
        }
        (line.row as i64, col as i64)
    }

    fn token(&self, rt: &mut Rt, record: Record, extra: bool) -> PyResult<Value> {
        let eof = record.lo == self.source.len() && matches!(record.kind, 0 | 6);
        let line = if eof {
            self.lines.last()
        } else {
            self.line_at(record.lo)
        };
        let mut start = self.coordinate(record.lo, false);
        let mut end = self.coordinate(record.hi, record.hi > record.lo);
        let lo = record.lo;
        let mut hi = record.hi;
        let mut newline_text = None;
        if eof && extra {
            start = (self.rows as i64 + 1, 0);
            end = start;
        }
        if !extra && matches!(record.kind, 0 | 5 | 6) {
            start = (line.map_or(self.rows, |line| line.row) as i64, -1);
            end = start;
            hi = lo;
        }
        if !extra && record.kind == 4 {
            if let Some(line) = line {
                let raw_hi = Self::raw_offset(line, hi);
                if raw_hi < line.raw_end && self.raw.as_bytes()[raw_hi] == b'\r' {
                    newline_text = Some(&self.raw[Self::raw_offset(line, lo)..=raw_hi]);
                }
            }
            start = self.coordinate(lo, false);
            end = (
                start.0,
                start.1
                    + newline_text
                        .unwrap_or_else(|| self.text(lo, hi))
                        .chars()
                        .count() as i64,
            );
        }
        let text = if matches!(record.kind, 0 | 6) || (!extra && record.kind == 5) {
            ""
        } else {
            newline_text.unwrap_or_else(|| self.text(lo, hi))
        };
        let physical = if eof && extra {
            ""
        } else if eof {
            &self.last_line
        } else if let Some(first) = line {
            let last = self
                .line_at(record.hi.saturating_sub(usize::from(record.hi > record.lo)))
                .unwrap_or(first);
            &self.raw[first.raw_start..last.raw_end]
        } else {
            ""
        };
        rooted(rt, |rt, values| {
            values[0] = string::from_str(rt, text)?;
            values[1] = tuple::from_slice(rt, &[small(start.0), small(start.1)])?;
            values[2] = tuple::from_slice(rt, &[small(end.0), small(end.1)])?;
            values[3] = string::from_str(rt, physical)?;
            tuple::from_slice(
                rt,
                &[
                    small(record.kind as i64),
                    values[0],
                    values[1],
                    values[2],
                    values[3],
                ],
            )
        })
    }

    fn text(&self, lo: usize, hi: usize) -> &str {
        let Some(first) = self.line_at(lo) else {
            return "";
        };
        let last = self
            .line_at(hi.saturating_sub(usize::from(hi > lo)))
            .unwrap_or(first);
        &self.raw[Self::raw_offset(first, lo)..Self::raw_offset(last, hi)]
    }

    fn multiline_string(&self, error: &SyntaxError) -> bool {
        let tail = &self.source[error.span.lo as usize..];
        tail.contains("\"\"\"")
            || tail.contains("'''")
            || tail.ends_with("\\\n")
            || self.source[self.prelude..].contains("\"\"\"")
            || self.source[self.prelude..].contains("'''")
    }

    fn raise_error(&self, rt: &mut Rt, error: SyntaxError) -> Raised {
        let class = match error.kind {
            SyntaxErrorKind::Syntax => Exc::SyntaxError,
            SyntaxErrorKind::Indentation => Exc::IndentationError,
            SyntaxErrorKind::Tab => Exc::TabError,
        };
        let eof = error.message.as_ref() == "unclosed bracket"
            || error.message.starts_with("unexpected EOF");
        let mut message = error.message.to_string();
        let mut offset = error.span.lo as usize;
        if eof {
            "unexpected EOF in multi-line statement".clone_into(&mut message);
        }
        let nul = message == "source code string cannot contain null bytes";
        if nul {
            "source code cannot contain null bytes".clone_into(&mut message);
        }
        if message == "unterminated string literal" {
            let literal_start = self.error_literal.map_or(offset, |(start, _)| start);
            let tail = &self.source[literal_start..];
            let triple = tail.find(['\'', '"']).is_some_and(|quote| {
                tail[quote..].starts_with("'''") || tail[quote..].starts_with("\"\"\"")
            });
            let family = self.error_literal.map_or("", |(start, middle)| {
                offset = start;
                if middle == 60 { "f-" } else { "t-" }
            });
            message = format!(
                "unterminated {}{family}string literal (detected at line {})",
                if triple { "triple-quoted " } else { "" },
                self.rows
            );
        }
        let result = rooted(rt, |rt, values| {
            values[0] = string::from_str(rt, &message)?;
            let (row, col) = self.coordinate(offset, false);
            let col = if nul { -1 } else { col };
            if eof {
                values[1] = rt.call(rt.ty(BuiltinType::SyntaxError).value(rt), &[values[0]])?;
                let column = if error.message.as_ref() == "unclosed bracket" {
                    0
                } else {
                    self.lines.last().map_or(0, |line| {
                        xutf::Text::transcoded_len::<u32>(&self.raw[line.raw_start..line.raw_end])
                            as i64
                    })
                };
                for (name, value) in [
                    ("lineno", small(self.rows as i64)),
                    ("offset", small(column)),
                    ("end_lineno", small(self.rows as i64)),
                ] {
                    values[2] = string::from_str(rt, name)?;
                    attribute::setattr(rt, values[1], values[2], value)?;
                }
                return Ok(rt.raise_value(values[1]));
            }
            values[1] = string::from_str(rt, "<string>")?;
            let physical = self
                .line_at(offset)
                .map_or("", |line| &self.raw[line.raw_start..line.raw_end]);
            let physical = if nul {
                physical.split('\0').next().unwrap_or("")
            } else {
                physical.trim_end_matches(['\n', '\r'])
            };
            values[2] = string::from_str(rt, physical)?;
            let generic = class != Exc::SyntaxError
                || message == "unexpected character after line continuation character";
            let column = if generic {
                xutf::Text::transcoded_len::<u32>(physical) as i64 + 1
            } else {
                col + 1
            };
            values[3] = tuple::from_slice(
                rt,
                &[
                    values[1],
                    small(row),
                    small(column),
                    values[2],
                    if generic { Value::NONE } else { small(row) },
                    if generic { Value::NONE } else { small(column) },
                ],
            )?;
            values[4] = tuple::from_slice(rt, &[values[0], values[3]])?;
            Ok(rt.raise(class, ErrArg::Args(values[4])))
        });
        result.unwrap_or_else(|error| error)
    }
}

const fn small(value: i64) -> Value {
    Value::int(value).expect("source coordinate fits immediate int")
}

const fn token_number(kind: TokenKind) -> u8 {
    // The frontend omits OP/TYPE_IGNORE/TYPE_COMMENT/SOFT_KEYWORD, numbers 55-58.
    let number = kind as u8;
    if number >= TokenKind::FstringStart as u8 {
        number + 4
    } else {
        number
    }
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iter)),
    MethodDef::method("__next__", NativeFn::NoArgs(next)),
];
