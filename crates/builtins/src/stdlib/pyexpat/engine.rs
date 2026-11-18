//! The parsing engine: input decoding, positions, the document state machine, the DTD,
//! namespaces and entity expansion. It produces events; `parser.rs` dispatches them.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use core::cell::RefCell;

use super::dtd::{self, Decl, Model, Tok};
use super::errors as code;
use super::scan::{Fail, RawAttribute, Reference, Src, Unit};
use super::text::{Decoder, Encoding, is_char, is_space};

/// The namespace bound to the `xml` prefix.
const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";
/// The namespace of `xmlns` attributes.
const XMLNS_NAMESPACE: &str = "http://www.w3.org/2000/xmlns/";

/// Python-visible handler slots, in field order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Handler {
    StartElement,
    EndElement,
    ProcessingInstruction,
    CharacterData,
    UnparsedEntityDecl,
    NotationDecl,
    StartNamespaceDecl,
    EndNamespaceDecl,
    Comment,
    StartCdataSection,
    EndCdataSection,
    Default,
    DefaultExpand,
    NotStandalone,
    ExternalEntityRef,
    StartDoctypeDecl,
    EndDoctypeDecl,
    EntityDecl,
    XmlDecl,
    ElementDecl,
    AttlistDecl,
    SkippedEntity,
}

/// Attribute names of the handlers, indexed by `Handler as usize`.
pub(super) const HANDLER_NAMES: [&str; 22] = [
    "StartElementHandler",
    "EndElementHandler",
    "ProcessingInstructionHandler",
    "CharacterDataHandler",
    "UnparsedEntityDeclHandler",
    "NotationDeclHandler",
    "StartNamespaceDeclHandler",
    "EndNamespaceDeclHandler",
    "CommentHandler",
    "StartCdataSectionHandler",
    "EndCdataSectionHandler",
    "DefaultHandler",
    "DefaultHandlerExpand",
    "NotStandaloneHandler",
    "ExternalEntityRefHandler",
    "StartDoctypeDeclHandler",
    "EndDoctypeDeclHandler",
    "EntityDeclHandler",
    "XmlDeclHandler",
    "ElementDeclHandler",
    "AttlistDeclHandler",
    "SkippedEntityHandler",
];

/// What happened, with owned data for the Python layer.
pub(super) enum Kind {
    XmlDecl {
        version: Option<String>,
        encoding: Option<String>,
        standalone: i32,
    },
    StartDoctype {
        name: String,
        system: Option<String>,
        public: Option<String>,
        internal: bool,
    },
    EndDoctype,
    StartElement {
        name: String,
        attributes: Vec<(String, String)>,
        specified: usize,
    },
    EndElement {
        name: String,
    },
    StartNamespace {
        prefix: Option<String>,
        uri: Option<String>,
    },
    EndNamespace {
        prefix: Option<String>,
    },
    Characters(String),
    Pi {
        target: String,
        data: String,
    },
    Comment(String),
    StartCdata,
    EndCdata,
    EntityDecl {
        name: String,
        parameter: bool,
        value: Option<String>,
        system: Option<String>,
        public: Option<String>,
        notation: Option<String>,
    },
    UnparsedEntityDecl {
        name: String,
        system: Option<String>,
        public: Option<String>,
        notation: String,
    },
    NotationDecl {
        name: String,
        system: Option<String>,
        public: Option<String>,
    },
    ElementDecl {
        name: String,
        model: Model,
    },
    AttlistDecl {
        element: String,
        attribute: String,
        kind: String,
        default: Option<String>,
        required: bool,
    },
    SkippedEntity {
        name: String,
        parameter: bool,
    },
    NotStandalone,
    ExternalEntityRef {
        context: Option<String>,
        system: Option<String>,
        public: Option<String>,
    },
    /// Raw markup for the default handler only.
    Default,
}

/// An event: its kind, position, default-handler text and suppressing handlers.
pub(super) struct Event {
    pub(super) kind: Kind,
    pub(super) at: usize,
    /// Text for the default handler when the specific handler is not set.
    pub(super) raw: Option<String>,
    /// For default-only events: skipped when any of these handlers is set.
    pub(super) unless: &'static [Handler],
}

/// An entity declaration.
pub(super) struct Entity {
    text: Option<Rc<[char]>>,
    system: Option<String>,
    public: Option<String>,
    notation: Option<String>,
}

/// A declared attribute with its normalized default.
struct AttributeDefault {
    name: String,
    default: Option<String>,
    cdata: bool,
}

/// Declarations shared by a parser and its external entity parsers.
pub(super) struct Dtd {
    general: HashMap<String, Entity>,
    parameter: HashMap<String, Entity>,
    attributes: HashMap<String, Vec<AttributeDefault>>,
    has_param_entity_refs: bool,
    standalone: bool,
    keep_processing: bool,
}

impl Dtd {
    pub(super) fn new() -> Self {
        Self {
            general: HashMap::new(),
            parameter: HashMap::new(),
            attributes: HashMap::new(),
            has_param_entity_refs: false,
            standalone: false,
            keep_processing: true,
        }
    }
}

/// What the parser reads.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Document,
    ExternalSubset,
    ExternalEntity,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Prolog,
    Subset,
    AfterDoctype,
    Content,
    Epilog,
    ExternalSubset,
    Done,
}

/// Position bookkeeping at one character index.
#[derive(Clone)]
struct Cursor {
    index: usize,
    line: u64,
    column: u64,
    carriage: bool,
}

struct Open {
    qname: String,
    name: String,
    bindings: usize,
}

struct Frame {
    chars: Rc<[char]>,
    pos: usize,
    ref_at: usize,
    depth: usize,
    dtd: bool,
}

/// Per-step settings read from the Python object.
pub(super) struct Options {
    /// Internal entities expand unless a non-expanding `DefaultHandler` is set.
    pub(super) expand_internal: bool,
    pub(super) namespace_prefixes: bool,
}

/// Result of one engine step.
pub(super) enum Step {
    Progress,
    Blocked,
    Finished,
    Encoding(String),
    Failed,
}

type Res<T> = Result<T, (u8, usize)>;

/// A namespace-resolved start tag: element name, attributes, bindings pushed and the count
/// of specified attributes.
type Resolved = (String, Vec<(String, String)>, usize, usize);

/// A scanned declaration: its value, its tokens with positions, and the end index.
type Declared<T> = (T, Vec<(String, usize)>, usize);

/// The engine of one `xmlparser`.
pub(super) struct Core {
    pub(super) dtd: Rc<RefCell<Dtd>>,
    separator: Option<String>,
    mode: Mode,
    forced: Option<String>,
    resolved: Option<Encoding>,
    pub(super) param_parsing: i32,
    pub(super) foreign_dtd: bool,
    decoder: Option<Decoder>,
    head: Vec<u8>,
    utf16: bool,
    chars: Vec<char>,
    offsets: Vec<u64>,
    end_offset: u64,
    total: u64,
    raw: Vec<u8>,
    raw_base: u64,
    pos: usize,
    fin: bool,
    origin: Cursor,
    cursor: Cursor,
    phase: Phase,
    decl_allowed: bool,
    doctype_external: Option<(Option<String>, Option<String>)>,
    stack: Vec<Open>,
    in_cdata: bool,
    include_depth: usize,
    frames: Vec<Frame>,
    open_entities: Vec<String>,
    bindings: Vec<(Option<String>, Option<String>)>,
    pub(super) events: VecDeque<Event>,
    pub(super) failure: Option<(u8, usize)>,
    pub(super) started: bool,
    pub(super) finished: bool,
    /// Expat's reparse deferral: unparsed bytes when the last call consumed nothing.
    pub(super) deferral: bool,
    partial_before: u64,
    indirect: u64,
    pub(super) amplification: f32,
    pub(super) threshold: u64,
    /// The allocation tracker's maximum amplification (`SetAllocTrackerMaximumAmplification`).
    pub(super) alloc_amplification: f32,
    /// The allocation tracker's activation threshold in bytes
    /// (`SetAllocTrackerActivationThreshold`).
    pub(super) alloc_threshold: u64,
}

const fn predefined(name: &str) -> Option<char> {
    match name.as_bytes() {
        b"amp" => Some('&'),
        b"lt" => Some('<'),
        b"gt" => Some('>'),
        b"quot" => Some('"'),
        b"apos" => Some('\''),
        _ => None,
    }
}

impl Core {
    pub(super) fn new(
        separator: Option<String>,
        encoding: Option<String>,
        dtd: Rc<RefCell<Dtd>>,
        mode: Mode,
    ) -> Self {
        let start = Cursor {
            index: 0,
            line: 1,
            column: 0,
            carriage: false,
        };
        Self {
            dtd,
            separator,
            mode,
            forced: encoding,
            resolved: None,
            param_parsing: 0,
            foreign_dtd: false,
            decoder: None,
            head: Vec::new(),
            utf16: false,
            chars: Vec::new(),
            offsets: Vec::new(),
            end_offset: 0,
            total: 0,
            raw: Vec::new(),
            raw_base: 0,
            pos: 0,
            fin: false,
            origin: start.clone(),
            cursor: start,
            phase: match mode {
                Mode::Document => Phase::Prolog,
                Mode::ExternalSubset => Phase::ExternalSubset,
                Mode::ExternalEntity => Phase::Content,
            },
            decl_allowed: true,
            doctype_external: None,
            stack: Vec::new(),
            in_cdata: false,
            include_depth: 0,
            frames: Vec::new(),
            open_entities: Vec::new(),
            bindings: Vec::new(),
            events: VecDeque::new(),
            failure: None,
            started: false,
            finished: false,
            deferral: true,
            partial_before: 0,
            indirect: 0,
            amplification: 100.0,
            threshold: 8 * 1024 * 1024,
            alloc_amplification: 100.0,
            alloc_threshold: 64 * 1024 * 1024,
        }
    }

    /// Applies an external entity parser's context: namespace bindings and open entities.
    pub(super) fn set_context(&mut self, context: &str) {
        for item in context.split('\x0c').filter(|item| !item.is_empty()) {
            match item.split_once('=') {
                Some(("xmlns", uri)) => self.bindings.push((None, Some(uri.to_owned()))),
                Some((prefix, uri)) => {
                    self.bindings
                        .push((Some(prefix.to_owned()), Some(uri.to_owned())));
                }
                None => self.open_entities.push(item.to_owned()),
            }
        }
    }

    /// Forces the input encoding (`str` data is UTF-8); ignored once parsing began.
    pub(super) fn force_encoding(&mut self, name: &str) {
        if !self.started && self.decoder.is_none() {
            self.forced = Some(name.to_owned());
        }
    }

    /// Supplies the table for an encoding requested with `Step::Encoding`.
    pub(super) fn resolve_encoding(&mut self, table: Box<[Option<char>; 256]>) {
        self.resolved = Some(Encoding::Table(table));
    }

    /// Fails with `unknown encoding` at the declared encoding name: libexpat's
    /// `XmlInitUnknownEncoding` refused the codec's table.
    pub(super) fn reject_encoding(&mut self) {
        let head = &self.head;
        let at = head
            .windows(8)
            .position(|window| window == b"encoding")
            .map_or(0, |start| {
                let mut index = start + 8;
                while head
                    .get(index)
                    .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'='))
                {
                    index += 1;
                }
                // Past the opening quote.
                (index + 1).min(head.len())
            });
        // Nothing is decoded yet; the declaration is ASCII, so its bytes locate the error.
        if self.chars.is_empty() {
            for (index, &byte) in head[..at].iter().enumerate() {
                self.chars.push(char::from(byte));
                self.offsets.push(index as u64);
            }
        }
        self.failure = Some((code::UNKNOWN_ENCODING, at));
    }

    /// Appends input.
    pub(super) fn feed(&mut self, data: &[u8], fin: bool) {
        self.started = true;
        self.fin = fin;
        let offset = self.total;
        self.total += data.len() as u64;
        self.raw.extend_from_slice(data);
        if let Some(decoder) = &mut self.decoder {
            decoder.feed(data, offset, &mut self.chars, &mut self.offsets);
            self.end_offset = decoder.decoded_end();
        } else {
            self.head.extend_from_slice(data);
        }
    }

    fn available(&self) -> u64 {
        let start = self
            .offsets
            .get(self.pos)
            .copied()
            .unwrap_or(self.end_offset);
        self.total - start
    }

    /// Whether this `Parse` call skips parsing: a partial token waits until the unparsed
    /// input has doubled (expat's reparse deferral heuristic).
    pub(super) fn defers(&self, length: usize) -> bool {
        self.deferral
            && !self.fin
            && self.frames.is_empty()
            && self.partial_before > 0
            && self.available() < 2 * self.partial_before
            && length <= 1024
    }

    /// Records, after a call, whether it consumed nothing from position `before`.
    pub(super) fn mark_progress(&mut self, before: usize) {
        self.partial_before = if self.pos == before && !self.finished && self.decoder.is_some() {
            self.available()
        } else {
            0
        };
    }

    /// The index where the next token starts.
    pub(super) const fn position(&self) -> usize {
        self.pos
    }

    /// Line, column and byte index of character `at` (the end when past the input).
    pub(super) fn locate(&mut self, at: usize) -> (u64, u64, i64) {
        if at < self.cursor.index {
            self.cursor = self.origin.clone();
        }
        let limit = at.min(self.chars.len());
        while self.cursor.index < limit {
            let c = self.chars[self.cursor.index];
            if c == '\n' {
                if self.cursor.carriage {
                    self.cursor.carriage = false;
                } else {
                    self.cursor.line += 1;
                    self.cursor.column = 0;
                }
            } else if c == '\r' {
                self.cursor.line += 1;
                self.cursor.column = 0;
                self.cursor.carriage = true;
            } else {
                self.cursor.column += 1;
                self.cursor.carriage = false;
            }
            self.cursor.index += 1;
        }
        let byte = self.offsets.get(at).copied().unwrap_or(self.end_offset);
        (self.cursor.line, self.cursor.column, byte as i64)
    }

    /// The index just past the processed input.
    pub(super) const fn processed(&self) -> usize {
        self.pos
    }

    /// True for a parser made by `ParserCreate`, false for an `ExternalEntityParserCreate`
    /// child (libexpat's "root parser", which alone takes the amplification settings).
    pub(super) fn is_root(&self) -> bool {
        self.mode == Mode::Document
    }

    /// The buffered input bytes from character `at` on (`GetInputContext`).
    pub(super) fn input_context(&self, at: usize) -> Vec<u8> {
        let byte = self.offsets.get(at).copied().unwrap_or(self.end_offset);
        let start = usize::try_from(byte.saturating_sub(self.raw_base)).unwrap_or(0);
        self.raw.get(start..).map_or_default(<[u8]>::to_vec)
    }

    /// Drops processed input between `Parse` calls.
    pub(super) fn compact(&mut self) {
        if !self.events.is_empty() || !self.frames.is_empty() || self.failure.is_some() {
            return;
        }
        let keep = self.pos;
        self.locate(keep);
        self.chars.drain(..keep);
        self.offsets.drain(..keep);
        self.pos = 0;
        self.cursor.index = 0;
        self.origin = self.cursor.clone();
        let first = self.offsets.first().copied().unwrap_or(self.end_offset);
        let drop = usize::try_from(first.saturating_sub(self.raw_base)).unwrap_or(0);
        self.raw.drain(..drop.min(self.raw.len()));
        self.raw_base += drop as u64;
    }

    fn push(&mut self, kind: Kind, at: usize, raw: Option<String>) {
        self.events.push_back(Event {
            kind,
            at,
            raw,
            unless: &[],
        });
    }

    /// Character data read from the document: expat converts a document that is not in
    /// UTF-8 (or ASCII) through its 1024-byte data buffer (`INIT_DATA_BUF_SIZE`) and reports
    /// each filled buffer as its own piece, never splitting a character.
    fn push_converted(&mut self, text: String, at: usize, raw: String) {
        const DATA_BUFFER: usize = 1024;
        let converted = self
            .decoder
            .as_ref()
            .is_some_and(|decoder| !matches!(decoder.encoding, Encoding::Utf8 | Encoding::Ascii));
        if !converted || text.len() <= DATA_BUFFER {
            self.push(Kind::Characters(text), at, Some(raw));
            return;
        }
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let mut cut = rest.len().min(DATA_BUFFER);
            while !rest.is_char_boundary(cut) {
                cut -= 1;
            }
            let piece = rest[..cut].to_owned();
            self.push(Kind::Characters(piece.clone()), at, Some(piece));
            rest = &rest[cut..];
        }
    }

    fn push_default(&mut self, text: String, at: usize, unless: &'static [Handler]) {
        self.events.push_back(Event {
            kind: Kind::Default,
            at,
            raw: Some(text),
            unless,
        });
    }

    /// Decides the input encoding from the first bytes; `Err(name)` asks for a codec table.
    fn decide(&mut self) -> Result<bool, String> {
        let encoding = if let Some(table) = self.resolved.take() {
            Some((table, 0))
        } else if let Some(name) = self.forced.clone() {
            match Encoding::builtin(&name) {
                // expat's `UTF-16` has no byte order of its own: a BOM (or a NUL byte, as in
                // `initScan`) decides it.
                Some(encoding) if encoding.is_utf16() && name.eq_ignore_ascii_case("utf-16") => {
                    if self.head.len() < 2 && !self.fin {
                        return Ok(false);
                    }
                    self.utf16 = true;
                    Some(match self.head.as_slice() {
                        [0xFE, 0xFF, ..] => (Encoding::Utf16Be, 2),
                        [0xFF, 0xFE, ..] => (Encoding::Utf16Le, 2),
                        [0x00, _, ..] => (Encoding::Utf16Be, 0),
                        _ => (Encoding::Utf16Le, 0),
                    })
                }
                Some(encoding) => {
                    self.utf16 = encoding.is_utf16();
                    Some((encoding, 0))
                }
                None => return Err(name),
            }
        } else {
            None
        };
        let (encoding, skip) = if let Some(found) = encoding {
            found
        } else {
            let head = &self.head;
            if head.len() < 4 && !self.fin {
                return Ok(false);
            }
            match head.as_slice() {
                [0xFE, 0xFF, ..] => {
                    self.utf16 = true;
                    (Encoding::Utf16Be, 2)
                }
                [0xFF, 0xFE, ..] => {
                    self.utf16 = true;
                    (Encoding::Utf16Le, 2)
                }
                [0xEF, 0xBB, 0xBF, ..] => (Encoding::Utf8, 3),
                // xmltok's `initScan`: a document starts with ASCII, so a NUL first byte is
                // big-endian UTF-16 and a NUL second byte little-endian.
                [0x00, _, ..] => {
                    self.utf16 = true;
                    (Encoding::Utf16Be, 0)
                }
                [_, 0x00, ..] => {
                    self.utf16 = true;
                    (Encoding::Utf16Le, 0)
                }
                // `initScan` on a final lone NUL byte: an unfinished UTF-16 token.
                [0x00] => {
                    self.utf16 = true;
                    (Encoding::Utf16Be, 0)
                }
                _ if head.starts_with(b"<?xml") => {
                    let Some(end) = head.windows(2).position(|pair| pair == b"?>") else {
                        if !self.fin && head.len() < 4096 {
                            return Ok(false);
                        }
                        return self.decided(Encoding::Utf8, 0);
                    };
                    match declared_encoding(&head[..end]) {
                        Some(name) => match Encoding::builtin(&name) {
                            Some(Encoding::Latin1) => (Encoding::Latin1, 0),
                            Some(Encoding::Ascii) => (Encoding::Ascii, 0),
                            Some(_) => (Encoding::Utf8, 0),
                            None => return Err(name),
                        },
                        None => (Encoding::Utf8, 0),
                    }
                }
                _ => (Encoding::Utf8, 0),
            }
        };
        self.decided(encoding, skip)
    }

    fn decided(&mut self, encoding: Encoding, skip: usize) -> Result<bool, String> {
        let mut decoder = Decoder::new(encoding);
        let head = core::mem::take(&mut self.head);
        let skip = skip.min(head.len());
        if skip > 0 {
            // Expat counts a byte-order mark as one column.
            self.origin.column = 1;
            self.cursor = self.origin.clone();
        }
        decoder.feed(
            &head[skip..],
            skip as u64,
            &mut self.chars,
            &mut self.offsets,
        );
        self.end_offset = decoder.decoded_end();
        self.decoder = Some(decoder);
        Ok(true)
    }

    /// Runs one step: decodes, scans one token and queues its events.
    pub(super) fn step(&mut self, options: &Options) -> Step {
        if self.failure.is_some() {
            return Step::Failed;
        }
        if self.decoder.is_none() {
            match self.decide() {
                Ok(true) => {}
                Ok(false) => {
                    if self.fin {
                        self.failure = Some((code::NO_ELEMENTS, 0));
                        return Step::Failed;
                    }
                    return Step::Blocked;
                }
                Err(name) => return Step::Encoding(name),
            }
        }
        let result = self.check_allocation().and_then(|()| {
            if self.frames.is_empty() {
                self.main_step(options)
            } else {
                self.frame_step(options)
            }
        });
        match result {
            Ok(true) => Step::Progress,
            Ok(false) if self.finished => Step::Finished,
            Ok(false) => Step::Blocked,
            Err(failure) => {
                self.failure = Some(failure);
                Step::Failed
            }
        }
    }

    fn input_final(&self) -> bool {
        self.fin && !self.decoder.as_ref().is_some_and(Decoder::has_pending)
    }

    fn main_step(&mut self, options: &Options) -> Res<bool> {
        if self.phase == Phase::Done {
            return Ok(false);
        }
        if self.pos >= self.chars.len() {
            if !self.fin {
                return Ok(false);
            }
            return self.finish();
        }
        let fin = self.input_final();
        let outcome = match self.phase {
            Phase::Prolog | Phase::AfterDoctype | Phase::Epilog => self.prolog_step(options, fin),
            Phase::Subset | Phase::ExternalSubset => self.subset_step(options, fin, None),
            Phase::Content => self.content_step(options, fin, None),
            Phase::Done => Ok(false),
        };
        match outcome {
            // The final input ends inside a character: nothing after the decoded text can
            // complete the token waiting for it.
            Ok(false) | Err((code::UNCLOSED_TOKEN, _)) if self.fin && !fin => {
                let error = self.decoder.as_ref().and_then(Decoder::pending_error);
                Err((error.unwrap_or(code::PARTIAL_CHAR), self.chars.len()))
            }
            Err((code::UNCLOSED_TOKEN, _)) if !fin => Ok(false),
            other => other,
        }
    }

    fn finish(&mut self) -> Res<bool> {
        let end = self.chars.len();
        if let Some(error) = self.decoder.as_ref().and_then(Decoder::pending_error) {
            return Err((error, end));
        }
        match (self.mode, self.phase) {
            (Mode::Document, Phase::Epilog)
            | (Mode::ExternalSubset, _)
            | (Mode::ExternalEntity, Phase::Content)
                if self.stack.is_empty() && !self.in_cdata && self.include_depth == 0 => {}
            (_, Phase::Content) if self.in_cdata => {
                return Err((code::UNCLOSED_CDATA_SECTION, end));
            }
            (_, Phase::Subset) => return Err((code::UNCLOSED_TOKEN, end)),
            _ => return Err((code::NO_ELEMENTS, end)),
        }
        self.phase = Phase::Done;
        self.finished = true;
        Ok(false)
    }

    fn frame_step(&mut self, options: &Options) -> Res<bool> {
        let frame = self.frames.last().expect("frame");
        if frame.pos >= frame.chars.len() {
            let frame = self.frames.pop().expect("frame");
            self.open_entities.pop();
            if !frame.dtd && (self.stack.len() != frame.depth || self.in_cdata) {
                return Err((code::ASYNC_ENTITY, frame.ref_at));
            }
            return Ok(true);
        }
        let ref_at = frame.ref_at;
        let dtd = frame.dtd;
        let outcome = if dtd {
            self.subset_step(options, true, Some(ref_at))
        } else {
            self.content_step(options, true, Some(ref_at))
        };
        outcome.map_err(|(code, _)| (code, ref_at))
    }

    /// The characters and position of the current source.
    fn source(&self, base: Option<usize>) -> (Rc<[char]>, usize) {
        match (base, self.frames.last()) {
            (Some(_), Some(frame)) => (frame.chars.clone(), frame.pos),
            _ => (Rc::from(&[][..]), self.pos),
        }
    }

    fn advance(&mut self, base: Option<usize>, end: usize) {
        if base.is_some() {
            self.frames.last_mut().expect("frame").pos = end;
        } else {
            self.pos = end;
        }
    }

    fn scan<T>(
        &self,
        base: Option<usize>,
        fin: bool,
        f: impl FnOnce(&Src<'_>, usize) -> Result<T, Fail>,
    ) -> Res<Option<(T, String, usize)>>
    where
        T: Ended,
    {
        let (frame_chars, pos) = self.source(base);
        let s: &[char] = if base.is_some() {
            &frame_chars
        } else {
            &self.chars
        };
        let src = Src {
            s,
            ns: self.separator.is_some(),
            fin,
        };
        match f(&src, pos) {
            Ok(value) => {
                let end = value.end();
                let raw: String = s[pos..end].iter().collect();
                Ok(Some((value, raw, pos)))
            }
            Err(Fail::More) if fin => Err((code::UNCLOSED_TOKEN, pos)),
            Err(Fail::More) => Ok(None),
            Err(Fail::Err(code, at)) => Err((code, at)),
        }
    }

    fn content_step(&mut self, options: &Options, fin: bool, base: Option<usize>) -> Res<bool> {
        if self.mode != Mode::Document && self.decl_allowed && base.is_none() {
            self.decl_allowed = false;
            if self.starts_xml_decl() {
                return self.text_decl(fin);
            }
        }
        self.decl_allowed = false;
        let cdata = self.in_cdata;
        let scanned = self.scan(base, fin, |src, pos| {
            if cdata {
                src.cdata(pos)
            } else {
                src.content(pos)
            }
        });
        let scanned = match scanned {
            Err((code::UNCLOSED_TOKEN, _)) if cdata && fin => {
                let end = base.unwrap_or(self.chars.len());
                return Err((code::UNCLOSED_CDATA_SECTION, end));
            }
            other => other?,
        };
        let Some((unit, raw, start)) = scanned else {
            return Ok(false);
        };
        self.advance(base, unit.end());
        let at = |index: usize| base.unwrap_or(index);
        match unit {
            Unit::Data { text, .. } if base.is_none() => self.push_converted(text, start, raw),
            Unit::Data { text, .. } => self.push(Kind::Characters(text), at(start), Some(raw)),
            Unit::Newline { .. } => {
                self.push(Kind::Characters("\n".into()), at(start), Some("\n".into()));
            }
            Unit::CharRef { ch, .. } => {
                self.push(Kind::Characters(ch.to_string()), at(start), Some(raw));
            }
            Unit::EntityRef { name, .. } => self.entity_reference(options, name, at(start), raw)?,
            Unit::StartTag {
                name,
                attributes,
                empty,
                end,
            } => self.start_element(options, &name, attributes, (empty, end), start, base, raw)?,
            Unit::EndTag { name, name_at, .. } => {
                let depth = self.frames.last().map_or(0, |frame| frame.depth);
                if base.is_some() && self.stack.len() <= depth {
                    return Err((code::ASYNC_ENTITY, at(start)));
                }
                if self.stack.is_empty() {
                    return Err((code::INVALID_TOKEN, at(start + 1)));
                }
                if self.stack.last().expect("open element").qname != name {
                    return Err((code::TAG_MISMATCH, at(name_at)));
                }
                self.end_element(at(start), Some(raw));
            }
            Unit::Comment { text, .. } => self.push(Kind::Comment(text), at(start), Some(raw)),
            Unit::Pi { target, data, .. } => {
                self.push(Kind::Pi { target, data }, at(start), Some(raw));
            }
            Unit::CdataOpen { .. } => {
                self.in_cdata = true;
                self.push(Kind::StartCdata, at(start), Some(raw));
            }
            Unit::CdataClose { .. } => {
                self.in_cdata = false;
                self.push(Kind::EndCdata, at(start), Some(raw));
            }
        }
        if base.is_none() && self.stack.is_empty() && self.mode == Mode::Document {
            self.phase = Phase::Epilog;
        }
        Ok(true)
    }

    fn entity_reference(
        &mut self,
        options: &Options,
        name: String,
        at: usize,
        raw: String,
    ) -> Res<()> {
        if let Some(ch) = predefined(&name) {
            self.push(Kind::Characters(ch.to_string()), at, Some(raw));
            return Ok(());
        }
        let dtd = self.dtd.borrow();
        let Some(entity) = dtd.general.get(&name) else {
            let skip = dtd.has_param_entity_refs && !dtd.standalone;
            drop(dtd);
            if skip {
                self.push(
                    Kind::SkippedEntity {
                        name,
                        parameter: false,
                    },
                    at,
                    Some(raw),
                );
                return Ok(());
            }
            return Err((code::UNDEFINED_ENTITY, at));
        };
        if self.open_entities.contains(&name) {
            return Err((code::RECURSIVE_ENTITY_REF, at));
        }
        if entity.notation.is_some() {
            return Err((code::BINARY_ENTITY_REF, at));
        }
        if let Some(text) = entity.text.clone() {
            drop(dtd);
            if !options.expand_internal {
                self.push(Kind::Default, at, Some(raw));
                return Ok(());
            }
            self.amplify(text.len(), at)?;
            self.frames.push(Frame {
                chars: text,
                pos: 0,
                ref_at: at,
                depth: self.stack.len(),
                dtd: false,
            });
            self.open_entities.push(name);
            return Ok(());
        }
        let system = entity.system.clone();
        let public = entity.public.clone();
        drop(dtd);
        let context = self.context(&name);
        self.push(
            Kind::ExternalEntityRef {
                context: Some(context),
                system,
                public,
            },
            at,
            Some(raw),
        );
        Ok(())
    }

    /// The `context` string of an external entity reference to `name`.
    fn context(&self, name: &str) -> String {
        let mut items: Vec<String> = Vec::new();
        if self.separator.is_some() {
            let mut seen: Vec<&Option<String>> = Vec::new();
            for (prefix, uri) in self.bindings.iter().rev() {
                if seen.contains(&prefix) {
                    continue;
                }
                seen.push(prefix);
                if let Some(uri) = uri {
                    match prefix {
                        None => items.insert(0, format!("xmlns={uri}")),
                        Some(prefix) => items.push(format!("{prefix}={uri}")),
                    }
                }
            }
        }
        items.extend(self.open_entities.iter().cloned());
        items.push(name.to_owned());
        items.join("\x0c")
    }

    /// libexpat's allocation tracker (`expat_heap_increase_tolerable`) over this parser's
    /// memory: the input it holds (bytes, decoded characters and their offsets) and the text
    /// its entity references expanded to. Past the activation threshold, that memory may be
    /// at most the maximum amplification times the input read so far, or the parse fails
    /// with `out of memory` at the current position.
    fn check_allocation(&self) -> Res<()> {
        let held = self.raw.capacity()
            + self.head.capacity()
            + self.chars.capacity() * size_of::<char>()
            + self.offsets.capacity() * size_of::<u64>();
        let total = held as u64 + self.indirect;
        if total >= self.alloc_threshold
            && total as f64 > f64::from(self.alloc_amplification) * self.total as f64
        {
            return Err((code::NO_MEMORY, self.pos));
        }
        Ok(())
    }

    /// Counts entity expansion against the billion-laughs protection.
    fn amplify(&mut self, expanded: usize, at: usize) -> Res<()> {
        self.indirect += expanded as u64;
        let direct = self.end_offset.max(1);
        let total = direct + self.indirect;
        if total >= self.threshold && total as f64 / direct as f64 > f64::from(self.amplification) {
            return Err((code::AMPLIFICATION_LIMIT_BREACH, at));
        }
        Ok(())
    }

    /// Normalizes an attribute value, expanding references.
    fn normalize(
        &mut self,
        value: &[char],
        at: usize,
        tag_at: usize,
        nested: bool,
        out: &mut String,
    ) -> Res<()> {
        let view = Src {
            s: value,
            ns: false,
            fin: true,
        };
        let mut index = 0;
        while index < value.len() {
            let c = value[index];
            match c {
                '&' => {
                    let (reference, end) = match view.reference(index) {
                        Ok(found) => found,
                        Err(Fail::Err(code, k)) if !nested => return Err((code, at + k)),
                        Err(_) => return Err((code::INVALID_TOKEN, tag_at)),
                    };
                    let ref_at = if nested { tag_at } else { at + index };
                    index = end;
                    match reference {
                        Reference::Char(ch) => out.push(ch),
                        Reference::Name(name) => {
                            if let Some(ch) = predefined(&name) {
                                out.push(ch);
                                continue;
                            }
                            let dtd = self.dtd.borrow();
                            let Some(entity) = dtd.general.get(&name) else {
                                if dtd.has_param_entity_refs && !dtd.standalone {
                                    continue;
                                }
                                return Err((code::UNDEFINED_ENTITY, ref_at));
                            };
                            if self.open_entities.contains(&name) {
                                return Err((code::RECURSIVE_ENTITY_REF, ref_at));
                            }
                            if entity.notation.is_some() {
                                return Err((code::BINARY_ENTITY_REF, ref_at));
                            }
                            let Some(text) = entity.text.clone() else {
                                return Err((code::ATTRIBUTE_EXTERNAL_ENTITY_REF, ref_at));
                            };
                            drop(dtd);
                            self.amplify(text.len(), ref_at)?;
                            self.open_entities.push(name);
                            let result = self.normalize(&text, tag_at, tag_at, true, out);
                            self.open_entities.pop();
                            result?;
                        }
                    }
                    continue;
                }
                '<' if nested => return Err((code::INVALID_TOKEN, tag_at)),
                '\r' => {
                    out.push(' ');
                    if value.get(index + 1) == Some(&'\n') {
                        index += 1;
                    }
                }
                '\n' | '\t' => out.push(' '),
                c => out.push(c),
            }
            index += 1;
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one start tag's parts and source"
    )]
    fn start_element(
        &mut self,
        options: &Options,
        name: &str,
        attributes: Vec<RawAttribute>,
        (empty, end): (bool, usize),
        start: usize,
        base: Option<usize>,
        raw: String,
    ) -> Res<()> {
        let at = |index: usize| base.unwrap_or(index);
        let tag_at = at(start);
        for (index, attribute) in attributes.iter().enumerate() {
            if attributes[..index]
                .iter()
                .any(|other| other.name == attribute.name)
            {
                return Err((code::DUPLICATE_ATTRIBUTE, at(attribute.at)));
            }
        }
        let defaults: Vec<(String, Option<String>, bool)> = self
            .dtd
            .borrow()
            .attributes
            .get(name)
            .map_or_default(|list| {
                list.iter()
                    .map(|entry| (entry.name.clone(), entry.default.clone(), entry.cdata))
                    .collect()
            });
        let mut values = Vec::with_capacity(attributes.len());
        for attribute in &attributes {
            let mut value = String::new();
            let value_at = if base.is_some() {
                tag_at
            } else {
                attribute.value_at
            };
            self.normalize(
                &attribute.value,
                value_at,
                tag_at,
                base.is_some(),
                &mut value,
            )
            .map_err(|(code, k)| (code, if base.is_some() { tag_at } else { k }))?;
            let cdata = defaults
                .iter()
                .find(|entry| entry.0 == attribute.name)
                .is_none_or(|entry| entry.2);
            if !cdata {
                value = value
                    .split(' ')
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
            }
            values.push((attribute.name.clone(), value));
        }
        let specified = values.len();
        for (default_name, default, _) in defaults {
            if let Some(default) = default
                && !values.iter().any(|entry| entry.0 == default_name)
            {
                values.push((default_name, default));
            }
        }
        let (element, values, bindings, specified) = if self.separator.is_some() {
            self.namespaces(options, name, values, specified, tag_at)?
        } else {
            (name.to_owned(), values, 0, specified)
        };
        self.push(
            Kind::StartElement {
                name: element.clone(),
                attributes: values,
                specified,
            },
            tag_at,
            Some(raw),
        );
        self.stack.push(Open {
            qname: name.to_owned(),
            name: element,
            bindings,
        });
        if self.phase == Phase::Prolog || self.phase == Phase::AfterDoctype {
            self.phase = Phase::Content;
        }
        if empty {
            self.end_element(at(end), None);
        }
        Ok(())
    }

    fn end_element(&mut self, at: usize, raw: Option<String>) {
        let open = self.stack.pop().expect("open element");
        self.push(Kind::EndElement { name: open.name }, at, raw);
        for _ in 0..open.bindings {
            let (prefix, _) = self.bindings.pop().expect("binding");
            self.push(Kind::EndNamespace { prefix }, at, None);
        }
    }

    fn lookup(&self, prefix: Option<&str>) -> Option<String> {
        for (bound, uri) in self.bindings.iter().rev() {
            if bound.as_deref() == prefix {
                return uri.clone();
            }
        }
        (prefix == Some("xml")).then(|| XML_NAMESPACE.to_owned())
    }

    fn expanded(&self, uri: &str, local: &str, prefix: Option<&str>, prefixes: bool) -> String {
        let separator = self.separator.as_deref().unwrap_or("");
        match prefix {
            Some(prefix) if prefixes => format!("{uri}{separator}{local}{separator}{prefix}"),
            _ => format!("{uri}{separator}{local}"),
        }
    }

    fn namespaces(
        &mut self,
        options: &Options,
        name: &str,
        values: Vec<(String, String)>,
        specified: usize,
        tag_at: usize,
    ) -> Res<Resolved> {
        let mut kept = Vec::with_capacity(values.len());
        let mut kept_specified = 0;
        let mut declared = 0;
        for (index, (qname, value)) in values.into_iter().enumerate() {
            let prefix = if qname == "xmlns" {
                None
            } else if let Some(prefix) = qname.strip_prefix("xmlns:") {
                Some(prefix.to_owned())
            } else {
                if index < specified {
                    kept_specified += 1;
                }
                kept.push((qname, value));
                continue;
            };
            let is_xml = value == XML_NAMESPACE;
            let is_xmlns = value == XMLNS_NAMESPACE;
            match prefix.as_deref() {
                Some("xmlns") => return Err((code::RESERVED_PREFIX_XMLNS, tag_at)),
                Some("xml") if !is_xml => return Err((code::RESERVED_PREFIX_XML, tag_at)),
                Some("xml") => {}
                _ if is_xml || is_xmlns => return Err((code::RESERVED_NAMESPACE_URI, tag_at)),
                Some(_) if value.is_empty() => return Err((code::UNDECLARING_PREFIX, tag_at)),
                _ => {}
            }
            let uri = (!value.is_empty()).then_some(value);
            self.bindings.push((prefix.clone(), uri.clone()));
            declared += 1;
            self.push(Kind::StartNamespace { prefix, uri }, tag_at, None);
        }
        let resolve =
            |this: &Self, qname: &str, element: bool| -> Res<(String, Option<(String, String)>)> {
                match qname.split_once(':') {
                    Some((prefix, local)) => match this.lookup(Some(prefix)) {
                        Some(uri) => Ok((
                            this.expanded(&uri, local, Some(prefix), options.namespace_prefixes),
                            Some((uri, local.to_owned())),
                        )),
                        None => Err((code::UNBOUND_PREFIX, tag_at)),
                    },
                    None if element => match this.lookup(None) {
                        Some(uri) => Ok((
                            this.expanded(&uri, qname, None, false),
                            Some((uri, qname.to_owned())),
                        )),
                        None => Ok((qname.to_owned(), None)),
                    },
                    None => Ok((qname.to_owned(), None)),
                }
            };
        let (element, _) = resolve(self, name, true)?;
        let mut resolved = Vec::with_capacity(kept.len());
        let mut keys: Vec<(String, String)> = Vec::with_capacity(kept.len());
        for (qname, value) in kept {
            let (expanded, key) = resolve(self, &qname, false)?;
            let key = key.unwrap_or_else(|| (String::new(), qname.clone()));
            if keys.contains(&key) {
                return Err((code::DUPLICATE_ATTRIBUTE, tag_at));
            }
            keys.push(key);
            resolved.push((expanded, value));
        }
        Ok((element, resolved, declared, kept_specified))
    }

    fn starts_xml_decl(&self) -> bool {
        let s = &self.chars[self.pos..];
        s.len() >= 6 && s[..5] == ['<', '?', 'x', 'm', 'l'] && (is_space(s[5]) || s[5] == '?')
    }

    /// The text declaration of an external entity or subset.
    fn text_decl(&mut self, fin: bool) -> Res<bool> {
        let scanned = self.scan(None, fin, |src, pos| {
            dtd::xml_decl(src, pos, true).map(DeclEnd)
        })?;
        let Some((DeclEnd(decl), _, _)) = scanned else {
            self.decl_allowed = true;
            return Ok(false);
        };
        self.pos = decl.end;
        Ok(true)
    }

    fn prolog_step(&mut self, options: &Options, fin: bool) -> Res<bool> {
        let pos = self.pos;
        let c = self.chars[pos];
        if self.decl_allowed && self.phase == Phase::Prolog {
            if pos + 6 > self.chars.len()
                && !fin
                && "<?xml".starts_with(&*self.chars[pos..].iter().collect::<String>())
            {
                return Ok(false);
            }
            self.decl_allowed = false;
            if self.starts_xml_decl() {
                return self.xml_decl(fin);
            }
        }
        self.decl_allowed = false;
        let epilog = self.phase == Phase::Epilog;
        if is_space(c) {
            let mut end = pos;
            while end < self.chars.len() && is_space(self.chars[end]) {
                end += 1;
            }
            if end == self.chars.len() && !fin {
                return Ok(false);
            }
            let text = super::scan::lines(&self.chars[pos..end]);
            self.pos = end;
            self.push(Kind::Default, pos, Some(text));
            return Ok(true);
        }
        match c {
            '<' => {
                let Some(&next) = self.chars.get(pos + 1) else {
                    return if fin {
                        Err((code::UNCLOSED_TOKEN, pos))
                    } else {
                        Ok(false)
                    };
                };
                match next {
                    '?' => self.misc(fin),
                    '!' => {
                        let Some(&third) = self.chars.get(pos + 2) else {
                            return if fin {
                                Err((code::UNCLOSED_TOKEN, pos))
                            } else {
                                Ok(false)
                            };
                        };
                        if third == '-' {
                            return self.misc(fin);
                        }
                        if epilog {
                            return Err((code::JUNK_AFTER_DOC_ELEMENT, pos));
                        }
                        let scanned =
                            self.scan(None, fin, |src, pos| dtd::token(src, pos).map(TokenEnd))?;
                        let Some((TokenEnd(token), _, _)) = scanned else {
                            return Ok(false);
                        };
                        match token.tok {
                            Tok::DeclOpen(name)
                                if name == "DOCTYPE" && self.phase == Phase::Prolog =>
                            {
                                self.doctype(fin)
                            }
                            _ => Err((code::SYNTAX, pos)),
                        }
                    }
                    _ if epilog => Err((code::JUNK_AFTER_DOC_ELEMENT, pos)),
                    _ => {
                        if self.foreign_dtd
                            && self.phase == Phase::Prolog
                            && self.param_parsing != 0
                        {
                            self.foreign_dtd = false;
                            self.dtd.borrow_mut().has_param_entity_refs = true;
                            self.push(
                                Kind::ExternalEntityRef {
                                    context: None,
                                    system: None,
                                    public: None,
                                },
                                pos,
                                None,
                            );
                            return Ok(true);
                        }
                        self.content_step(options, fin, None)
                    }
                }
            }
            '&' => Err((code::INVALID_TOKEN, pos)),
            c if !is_char(c) => Err((code::INVALID_TOKEN, pos)),
            // Expat's prolog tokenizer reads a name or name token to its end first: a
            // character that cannot end one is an invalid token there (`foobar<`).
            c if c == ':' || super::text::is_name_char(c) => {
                let mut end = pos;
                while end < self.chars.len()
                    && (self.chars[end] == ':' || super::text::is_name_char(self.chars[end]))
                {
                    end += 1;
                }
                match self.chars.get(end) {
                    None if !fin => Ok(false),
                    Some(&after)
                        if !is_space(after)
                            && !matches!(
                                after,
                                '>' | ')' | ',' | '|' | '[' | '%' | '+' | '*' | '?'
                            ) =>
                    {
                        Err((code::INVALID_TOKEN, end))
                    }
                    _ if epilog => Err((code::JUNK_AFTER_DOC_ELEMENT, pos)),
                    _ => Err((code::SYNTAX, pos)),
                }
            }
            _ if epilog => Err((code::JUNK_AFTER_DOC_ELEMENT, pos)),
            _ => Err((code::SYNTAX, pos)),
        }
    }

    /// A comment or PI outside the document element.
    fn misc(&mut self, fin: bool) -> Res<bool> {
        let scanned = self.scan(None, fin, |src, pos| {
            if src.s.get(pos + 1) == Some(&'?') {
                src.pi(pos)
            } else {
                if src.at(pos + 3)? != '-' {
                    return Err(Fail::Err(code::INVALID_TOKEN, pos + 3));
                }
                src.comment(pos)
            }
        })?;
        let Some((unit, raw, start)) = scanned else {
            return Ok(false);
        };
        self.pos = unit.end();
        match unit {
            Unit::Comment { text, .. } => self.push(Kind::Comment(text), start, Some(raw)),
            Unit::Pi { target, data, .. } => self.push(Kind::Pi { target, data }, start, Some(raw)),
            _ => unreachable!("misc scans comments and PIs"),
        }
        Ok(true)
    }

    fn xml_decl(&mut self, fin: bool) -> Res<bool> {
        let scanned = self.scan(None, fin, |src, pos| {
            dtd::xml_decl(src, pos, false).map(DeclEnd)
        })?;
        let Some((DeclEnd(decl), raw, start)) = scanned else {
            self.decl_allowed = true;
            return Ok(false);
        };
        if let Some((name, at)) = &decl.encoding
            && self.forced.is_none()
        {
            let upper = name.to_ascii_uppercase();
            if self.utf16 != upper.starts_with("UTF-16") {
                return Err((code::INCORRECT_ENCODING, *at));
            }
        }
        if decl.standalone == 1 {
            self.dtd.borrow_mut().standalone = true;
            if self.param_parsing == 1 {
                self.param_parsing = 0;
            }
        }
        self.pos = decl.end;
        self.push(
            Kind::XmlDecl {
                version: decl.version,
                encoding: decl.encoding.map(|(name, _)| name),
                standalone: decl.standalone,
            },
            start,
            Some(raw),
        );
        Ok(true)
    }

    /// Reads tokens of one declaration with a cursor over the current source.
    fn declaration_tokens<T>(
        &self,
        base: Option<usize>,
        fin: bool,
        f: impl FnOnce(&mut dtd::Cursor<'_, '_>) -> Result<T, Fail>,
    ) -> Res<Option<Declared<T>>> {
        let (frame_chars, pos) = self.source(base);
        let s: &[char] = if base.is_some() {
            &frame_chars
        } else {
            &self.chars
        };
        let src = Src { s, ns: false, fin };
        let mut cursor = dtd::Cursor {
            src: &src,
            index: pos,
            tokens: Vec::new(),
        };
        match f(&mut cursor) {
            Ok(value) => {
                let tokens = cursor
                    .tokens
                    .iter()
                    .map(|&(start, end)| (s[start..end].iter().collect(), start))
                    .collect();
                Ok(Some((value, tokens, cursor.index)))
            }
            Err(Fail::More) if fin => Err((code::UNCLOSED_TOKEN, pos)),
            Err(Fail::More) => Ok(None),
            Err(Fail::Err(code, at)) => Err((code, at)),
        }
    }

    fn doctype(&mut self, fin: bool) -> Res<bool> {
        let scanned = self.declaration_tokens(None, fin, |cursor| {
            let open = dtd::token(cursor.src, cursor.index)?;
            cursor.index = open.end;
            cursor.tokens.push((open.start, open.end));
            let (name, _) = cursor.name()?;
            let (token, spaced) = cursor.next_spaced()?;
            let keyword = match &token.tok {
                Tok::Name(keyword) if spaced && (keyword == "SYSTEM" || keyword == "PUBLIC") => {
                    Some(keyword.clone())
                }
                _ => None,
            };
            let (external, token) = match keyword {
                Some(keyword) => {
                    let found = dtd::external_id(cursor, &keyword, false)?;
                    (Some(found), cursor.next_spaced()?.0)
                }
                None => (None, token),
            };
            let internal = match token.tok {
                Tok::Lsqb => true,
                Tok::Gt => false,
                _ => return Err(Fail::Err(code::SYNTAX, token.start)),
            };
            Ok((name, external, internal, token.start))
        })?;
        let Some(((name, external, internal, close_at), tokens, end)) = scanned else {
            return Ok(false);
        };
        self.pos = end;
        let (system, public, system_at) = match external {
            Some((system, public, at)) => (system, public, at),
            None => (None, None, None),
        };
        let standalone = {
            let mut dtd = self.dtd.borrow_mut();
            if system.is_some() {
                dtd.has_param_entity_refs = true;
            }
            dtd.standalone
        };
        for (text, at) in tokens {
            if Some(at) == system_at && !standalone && self.param_parsing == 0 {
                self.push(Kind::NotStandalone, at, None);
            }
            self.push_default(text, at, &[Handler::StartDoctypeDecl]);
        }
        self.push(
            Kind::StartDoctype {
                name,
                system: system.clone(),
                public: public.clone(),
                internal,
            },
            close_at,
            None,
        );
        if internal {
            self.doctype_external = Some((system, public));
            self.phase = Phase::Subset;
        } else {
            self.close_doctype(system, public, close_at);
        }
        Ok(true)
    }

    fn close_doctype(&mut self, system: Option<String>, public: Option<String>, at: usize) {
        let standalone = self.dtd.borrow().standalone;
        if system.is_some() && self.param_parsing != 0 && !(self.param_parsing == 1 && standalone) {
            self.push(
                Kind::ExternalEntityRef {
                    context: None,
                    system,
                    public,
                },
                at,
                None,
            );
            if !standalone {
                self.push(Kind::NotStandalone, at, None);
            }
        }
        self.push(Kind::EndDoctype, at, None);
        self.phase = Phase::AfterDoctype;
    }

    /// One construct of the internal or external subset (or of a parameter entity).
    fn subset_step(&mut self, options: &Options, fin: bool, base: Option<usize>) -> Res<bool> {
        if self.mode == Mode::ExternalSubset && self.decl_allowed && base.is_none() {
            self.decl_allowed = false;
            if self.starts_xml_decl() {
                return self.text_decl(fin);
            }
        }
        self.decl_allowed = false;
        let _ = options;
        let at = |index: usize| base.unwrap_or(index);
        let scanned = self.scan(base, fin, |src, pos| dtd::token(src, pos).map(TokenEnd))?;
        let Some((TokenEnd(token), raw, start)) = scanned else {
            return Ok(false);
        };
        match token.tok {
            Tok::S => {
                self.advance(base, token.end);
                self.push(
                    Kind::Default,
                    at(start),
                    Some(super::scan::lines(&raw.chars().collect::<Vec<_>>())),
                );
            }
            Tok::Comment(text) => {
                self.advance(base, token.end);
                self.push(Kind::Comment(text), at(start), Some(raw));
            }
            Tok::Pi(target, data) => {
                self.advance(base, token.end);
                self.push(Kind::Pi { target, data }, at(start), Some(raw));
            }
            Tok::Rsqb if self.phase == Phase::Subset && base.is_none() => {
                let scanned = self.declaration_tokens(None, fin, |cursor| {
                    let rsqb = dtd::token(cursor.src, cursor.index)?;
                    cursor.index = rsqb.end;
                    cursor.tokens.push((rsqb.start, rsqb.end));
                    let token = cursor.next_spaced()?.0;
                    match token.tok {
                        Tok::Gt => Ok(token.start),
                        _ => Err(Fail::Err(code::SYNTAX, token.start)),
                    }
                })?;
                let Some((close_at, tokens, end)) = scanned else {
                    return Ok(false);
                };
                self.pos = end;
                for (text, at) in tokens {
                    self.push_default(text, at, &[Handler::EndDoctypeDecl]);
                }
                let (system, public) = self.doctype_external.take().unwrap_or((None, None));
                self.close_doctype(system, public, close_at);
            }
            Tok::Rsqb if self.include_depth > 0 => {
                let scanned = self.declaration_tokens(base, fin, |cursor| {
                    for expected in [']', ']', '>'] {
                        if cursor.src.at(cursor.index)? != expected {
                            return Err(Fail::Err(code::SYNTAX, cursor.index));
                        }
                        cursor.index += 1;
                    }
                    Ok(())
                })?;
                let Some(((), _, end)) = scanned else {
                    return Ok(false);
                };
                self.include_depth -= 1;
                self.advance(base, end);
            }
            Tok::CondOpen if self.mode == Mode::ExternalSubset => {
                return self.conditional(base, fin);
            }
            Tok::PeRef(name) => {
                self.advance(base, token.end);
                self.parameter_reference(name, at(start), raw)?;
            }
            Tok::DeclOpen(keyword) => {
                let scanned = self.declaration_tokens(base, fin, |cursor| {
                    let open = dtd::token(cursor.src, cursor.index)?;
                    cursor.index = open.end;
                    cursor.tokens.push((open.start, open.end));
                    dtd::declaration(cursor, &keyword, open.start)
                })?;
                let Some((decl, tokens, end)) = scanned else {
                    return Ok(false);
                };
                self.advance(base, end);
                self.declare(decl, tokens, base)?;
            }
            _ => return Err((code::SYNTAX, at(start))),
        }
        Ok(true)
    }

    /// `<![INCLUDE[` or `<![IGNORE[` in the external subset.
    fn conditional(&mut self, base: Option<usize>, fin: bool) -> Res<bool> {
        let scanned = self.declaration_tokens(base, fin, |cursor| {
            cursor.index += 3;
            let token = cursor.next_spaced()?.0;
            let include = match token.tok {
                Tok::Name(keyword) if keyword == "INCLUDE" => true,
                Tok::Name(keyword) if keyword == "IGNORE" => false,
                _ => return Err(Fail::Err(code::SYNTAX, token.start)),
            };
            let token = cursor.next_spaced()?.0;
            if !matches!(token.tok, Tok::Lsqb) {
                return Err(Fail::Err(code::SYNTAX, token.start));
            }
            if !include {
                let mut depth = 1;
                let mut index = cursor.index;
                while depth > 0 {
                    let window = (
                        cursor.src.at(index)?,
                        cursor.src.at(index + 1)?,
                        cursor.src.at(index + 2)?,
                    );
                    match window {
                        ('<', '!', '[') => {
                            depth += 1;
                            index += 3;
                        }
                        (']', ']', '>') => {
                            depth -= 1;
                            index += 3;
                        }
                        _ => index += 1,
                    }
                }
                cursor.index = index;
            }
            Ok(include)
        })?;
        let Some((include, _, end)) = scanned else {
            return Ok(false);
        };
        if include {
            self.include_depth += 1;
        }
        self.advance(base, end);
        Ok(true)
    }

    fn parameter_reference(&mut self, name: String, at: usize, raw: String) -> Res<()> {
        let (standalone, entity) = {
            let mut dtd = self.dtd.borrow_mut();
            dtd.has_param_entity_refs = true;
            let entity = dtd.parameter.get(&name).map(|entity| {
                (
                    entity.text.clone(),
                    entity.system.clone(),
                    entity.public.clone(),
                )
            });
            (dtd.standalone, entity)
        };
        if self.param_parsing == 0 {
            if !standalone {
                self.dtd.borrow_mut().keep_processing = false;
                self.push(Kind::NotStandalone, at, None);
            }
            self.push(Kind::Default, at, Some(raw));
            return Ok(());
        }
        match entity {
            None => {
                if !standalone {
                    self.dtd.borrow_mut().keep_processing = false;
                }
                self.push(
                    Kind::SkippedEntity {
                        name,
                        parameter: true,
                    },
                    at,
                    Some(raw),
                );
            }
            Some(_) if self.open_entities.contains(&name) => {
                return Err((code::RECURSIVE_ENTITY_REF, at));
            }
            Some((Some(text), _, _)) => {
                self.amplify(text.len(), at)?;
                self.frames.push(Frame {
                    chars: text,
                    pos: 0,
                    ref_at: at,
                    depth: self.stack.len(),
                    dtd: true,
                });
                self.open_entities.push(name);
            }
            Some((None, system, public)) => {
                self.push(
                    Kind::ExternalEntityRef {
                        context: None,
                        system,
                        public,
                    },
                    at,
                    Some(raw),
                );
            }
        }
        Ok(())
    }

    fn declare(
        &mut self,
        decl: Decl,
        tokens: Vec<(String, usize)>,
        base: Option<usize>,
    ) -> Res<()> {
        let at = |index: usize| base.unwrap_or(index);
        let keep = self.dtd.borrow().keep_processing;
        let unless: &'static [Handler] = if keep {
            match &decl {
                Decl::Element { .. } => &[Handler::ElementDecl],
                Decl::Attlist { .. } => &[Handler::AttlistDecl],
                Decl::Notation { .. } => &[Handler::NotationDecl],
                Decl::Entity {
                    notation: Some(_), ..
                } => &[Handler::EntityDecl, Handler::UnparsedEntityDecl],
                Decl::Entity { .. } => &[Handler::EntityDecl],
            }
        } else {
            &[]
        };
        if keep {
            match decl {
                Decl::Element {
                    name,
                    model,
                    at: position,
                } => {
                    self.push(Kind::ElementDecl { name, model }, at(position), None);
                }
                Decl::Notation {
                    name,
                    system,
                    public,
                    at: position,
                } => self.push(
                    Kind::NotationDecl {
                        name,
                        system,
                        public,
                    },
                    at(position),
                    None,
                ),
                Decl::Entity {
                    name,
                    parameter,
                    value,
                    system,
                    public,
                    notation,
                    at: position,
                } => {
                    let text = match value {
                        Some((chars, value_at)) => {
                            let expanded = if base.is_some() || self.mode == Mode::ExternalSubset {
                                entity_value_external(&chars)
                            } else {
                                dtd::entity_value(&chars, value_at).map_err(
                                    |failure| match failure {
                                        Fail::Err(code, k) => (code, k),
                                        Fail::More => (code::INVALID_TOKEN, value_at),
                                    },
                                )?
                            };
                            Some(Rc::<[char]>::from(expanded))
                        }
                        None => None,
                    };
                    let fresh = {
                        let mut dtd = self.dtd.borrow_mut();
                        let table = if parameter {
                            &mut dtd.parameter
                        } else {
                            &mut dtd.general
                        };
                        if table.contains_key(&name) {
                            false
                        } else {
                            table.insert(
                                name.clone(),
                                Entity {
                                    text: text.clone(),
                                    system: system.clone(),
                                    public: public.clone(),
                                    notation: notation.clone(),
                                },
                            );
                            true
                        }
                    };
                    if fresh {
                        let value = text.map(|text| text.iter().collect());
                        if let Some(notation) = notation.clone() {
                            self.push(
                                Kind::UnparsedEntityDecl {
                                    name: name.clone(),
                                    system: system.clone(),
                                    public: public.clone(),
                                    notation,
                                },
                                at(position),
                                None,
                            );
                        }
                        self.push(
                            Kind::EntityDecl {
                                name,
                                parameter,
                                value,
                                system,
                                public,
                                notation,
                            },
                            at(position),
                            None,
                        );
                    }
                }
                Decl::Attlist {
                    element,
                    attributes,
                } => {
                    for attribute in attributes {
                        let default = match attribute.default {
                            Some((chars, value_at)) => {
                                let mut value = String::new();
                                self.normalize(
                                    &chars,
                                    at(value_at),
                                    at(value_at),
                                    false,
                                    &mut value,
                                )?;
                                if attribute.kind != "CDATA" {
                                    value = value
                                        .split(' ')
                                        .filter(|part| !part.is_empty())
                                        .collect::<Vec<_>>()
                                        .join(" ");
                                }
                                Some(value)
                            }
                            None => None,
                        };
                        {
                            let mut dtd = self.dtd.borrow_mut();
                            let list = dtd.attributes.entry(element.clone()).or_default();
                            if !list.iter().any(|entry| entry.name == attribute.name) {
                                list.push(AttributeDefault {
                                    name: attribute.name.clone(),
                                    default: default.clone(),
                                    cdata: attribute.kind == "CDATA",
                                });
                            }
                        }
                        self.push(
                            Kind::AttlistDecl {
                                element: element.clone(),
                                attribute: attribute.name,
                                kind: attribute.kind,
                                default,
                                required: attribute.required,
                            },
                            at(attribute.at),
                            None,
                        );
                    }
                }
            }
        }
        for (text, position) in tokens {
            self.push_default(text, at(position), unless);
        }
        Ok(())
    }
}

/// Entity values from parameter entities or the external subset: references kept as written,
/// character references expanded where well-formed.
fn entity_value_external(chars: &[char]) -> Vec<char> {
    dtd::entity_value(chars, 0).unwrap_or_else(|_| chars.to_vec())
}

/// The `encoding` pseudo-attribute of a declaration's bytes, if any.
fn declared_encoding(head: &[u8]) -> Option<String> {
    let text = core::str::from_utf8(head).ok()?;
    let rest = &text[text.find("encoding")? + "encoding".len()..];
    let rest = rest.trim_start().strip_prefix('=')?.trim_start();
    let quote = rest.chars().next().filter(|&c| c == '"' || c == '\'')?;
    let rest = &rest[1..];
    Some(rest[..rest.find(quote)?].to_owned())
}

/// Anything scanned that knows where it ends.
trait Ended {
    fn end(&self) -> usize;
}

impl Ended for Unit {
    fn end(&self) -> usize {
        Self::end(self)
    }
}

struct DeclEnd(dtd::XmlDecl);

impl Ended for DeclEnd {
    fn end(&self) -> usize {
        self.0.end
    }
}

struct TokenEnd(dtd::Token);

impl Ended for TokenEnd {
    fn end(&self) -> usize {
        self.0.end
    }
}
