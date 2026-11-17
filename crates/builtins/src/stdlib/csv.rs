//! The native `_csv` module: dialects, the dialect registry, and `CPython` 3.14's
//! `Modules/_csv.c` reader state machine and writer, character for character.

use abi::Value;
use objects::descr::{self, MemberAccess};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Slot, Type, TypeFlags,
    attribute, call, container, dict, instance, int, intern, list, number, repr, slots, string,
    tuple,
};
use vm::{StateKey, TypeKey, VmThread};

use super::json::{Bound, missing, qualified_type_name};

/// Registry identity of `_csv.Dialect`.
pub static DIALECT_TYPE: TypeKey = TypeKey::new("_csv.Dialect");
/// Registry identity of `_csv.reader`.
pub static READER_TYPE: TypeKey = TypeKey::new("_csv.reader");
/// Registry identity of `_csv.writer`.
pub static WRITER_TYPE: TypeKey = TypeKey::new("_csv.writer");
/// Registry identity of `_csv.Error`.
pub static ERROR_TYPE: TypeKey = TypeKey::new("_csv.Error");
static DIALECTS: StateKey = StateKey::new("_csv.dialects");
static FIELD_LIMIT: StateKey = StateKey::new("_csv.field_limit");

/// `NOT_SET`: an absent dialect character.
const NOT_SET: u32 = u32::MAX;
/// `EOL`: the end-of-line pseudo character fed after each input line.
const EOL: u32 = u32::MAX - 1;
const CR: u32 = 0x0d;
const LF: u32 = 0x0a;
const SPACE: u32 = 0x20;

const QUOTE_MINIMAL: i64 = 0;
const QUOTE_ALL: i64 = 1;
const QUOTE_NONNUMERIC: i64 = 2;
const QUOTE_NONE: i64 = 3;
const QUOTE_STRINGS: i64 = 4;
const QUOTE_NOTNULL: i64 = 5;
const QUOTE_STYLES: [(&str, i64); 6] = [
    ("QUOTE_MINIMAL", QUOTE_MINIMAL),
    ("QUOTE_ALL", QUOTE_ALL),
    ("QUOTE_NONNUMERIC", QUOTE_NONNUMERIC),
    ("QUOTE_NONE", QUOTE_NONE),
    ("QUOTE_STRINGS", QUOTE_STRINGS),
    ("QUOTE_NOTNULL", QUOTE_NOTNULL),
];

// Dialect fields, in `dialect_kws` order after `dialect`.
const DELIMITER: usize = 0;
const DOUBLEQUOTE: usize = 1;
const ESCAPECHAR: usize = 2;
const LINETERMINATOR: usize = 3;
const QUOTECHAR: usize = 4;
const QUOTING: usize = 5;
const SKIPINITIALSPACE: usize = 6;
const STRICT: usize = 7;
const DIALECT_KEYWORDS: [&str; 9] = [
    "dialect",
    "delimiter",
    "doublequote",
    "escapechar",
    "lineterminator",
    "quotechar",
    "quoting",
    "skipinitialspace",
    "strict",
];

// Reader fields.
const INPUT_ITER: usize = 0;
const READER_DIALECT: usize = 1;
const LINE_NUM: usize = 2;
const FIELDS: usize = 3;

// Writer fields.
const WRITE: usize = 0;
const WRITER_DIALECT: usize = 1;

const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: builtins native functions run on their enclosing VmThread runtime.
    unsafe { VmThread::from_rt(rt) }
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    vm(rt).registered_type(key).expect("_csv initialized")
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("_csv instance").get(index)
}

fn set_field(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("_csv instance")
        .set(rt, index, value);
}

/// Raises `_csv.Error(message)`.
fn csv_error(rt: &mut Rt, message: impl Into<String>) -> Raised {
    let class = registered(rt, &ERROR_TYPE).value(rt);
    let message = message.into();
    let instance = string::from_str(rt, &message).and_then(|text| rt.call(class, &[text]));
    match instance {
        Ok(instance) => rt.raise_value(instance),
        Err(raised) => raised,
    }
}

fn dialects(rt: &mut Rt) -> Gc<dict::Dict> {
    Gc::<dict::Dict>::downcast(vm(rt).state(&DIALECTS)).expect("_csv dialect registry")
}

/// `get_dialect_from_registry`.
fn registry_lookup(rt: &mut Rt, name: Value) -> PyResult<Value> {
    let registry = dialects(rt);
    match dict::lookup(rt, registry, name)? {
        Some(dialect) => Ok(dialect),
        None => Err(csv_error(rt, "unknown dialect")),
    }
}

fn char_value(rt: &mut Rt, c: u32) -> PyResult<Value> {
    if c == NOT_SET {
        Ok(Value::NONE)
    } else {
        string::from_code_points(rt, &[c])
    }
}

fn char_of(value: Value) -> u32 {
    Gc::<string::Str>::downcast(value).map_or(NOT_SET, |text| string::code_point_at(text, 0))
}

/// `_set_char` (`allow_none` false) and `_set_char_or_none`: the converted character.
fn convert_char(
    rt: &mut Rt,
    name: &str,
    source: Option<Value>,
    default: u32,
    allow_none: bool,
) -> PyResult<u32> {
    let Some(source) = source else {
        return Ok(default);
    };
    if allow_none && source.is_none() {
        return Ok(NOT_SET);
    }
    let expected = if allow_none {
        "a unicode character or None"
    } else {
        "a unicode character"
    };
    let Some(text) = Gc::<string::Str>::downcast(source) else {
        let type_name = qualified_type_name(rt, source)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("\"{name}\" must be {expected}, not {type_name}"),
        ));
    };
    if string::len(text) != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "\"{name}\" must be {expected}, not a string of length {}",
                string::len(text)
            ),
        ));
    }
    Ok(string::code_point_at(text, 0))
}

fn convert_bool(rt: &mut Rt, source: Option<Value>, default: bool) -> PyResult<bool> {
    source.map_or(Ok(default), |source| number::truthy(rt, source))
}

/// One dialect's settings as the reader and writer use them.
#[derive(Clone, Copy)]
struct Settings {
    delimiter: u32,
    quotechar: u32,
    escapechar: u32,
    quoting: i64,
    doublequote: bool,
    skipinitialspace: bool,
    strict: bool,
}

impl Settings {
    fn of(rt: &Rt, dialect: Value) -> Self {
        Self {
            delimiter: char_of(field(rt, dialect, DELIMITER)),
            quotechar: char_of(field(rt, dialect, QUOTECHAR)),
            escapechar: char_of(field(rt, dialect, ESCAPECHAR)),
            quoting: field(rt, dialect, QUOTING).as_int(),
            doublequote: field(rt, dialect, DOUBLEQUOTE) == Value::TRUE,
            skipinitialspace: field(rt, dialect, SKIPINITIALSPACE) == Value::TRUE,
            strict: field(rt, dialect, STRICT) == Value::TRUE,
        }
    }
}

/// `dialect_check_char`.
fn check_char(
    rt: &mut Rt,
    name: &str,
    c: u32,
    terminator: &[u32],
    allow_space: bool,
) -> PyResult<()> {
    if c == CR || c == LF || (c == SPACE && !allow_space) {
        return Err(rt.raise(Exc::ValueError, format!("bad {name} value")));
    }
    if terminator.contains(&c) {
        return Err(rt.raise(
            Exc::ValueError,
            format!("bad {name} or lineterminator value"),
        ));
    }
    Ok(())
}

/// `dialect_check_chars`.
fn check_chars(rt: &mut Rt, first: &str, second: &str, a: u32, b: u32) -> PyResult<()> {
    if a == b && a != NOT_SET {
        return Err(rt.raise(Exc::ValueError, format!("bad {first} or {second} value")));
    }
    Ok(())
}

/// `PyArg_ParseTupleAndKeywords(args, kwargs, "|OOOOOOOOO", dialect_kws)`: an unnamed
/// function, so its messages say "function".
fn bind_dialect(rt: &mut Rt, args: &[Value], kwnames: Value) -> PyResult<[Option<Value>; 9]> {
    let keys = Gc::<tuple::Tuple>::downcast(kwnames);
    let keywords = keys.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if args.len() > DIALECT_KEYWORDS.len() {
        // bpo-31229: "keyword" when every argument was passed by keyword.
        let kind = if positional == 0 { "keyword " } else { "" };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "function takes at most {} {kind}arguments ({} given)",
                DIALECT_KEYWORDS.len(),
                args.len()
            ),
        ));
    }
    let mut values = [None; 9];
    for (slot, &value) in values.iter_mut().zip(&args[..positional]) {
        *slot = Some(value);
    }
    for index in 0..keywords {
        let key = tuple::item(keys.expect("keyword names"), index);
        let slot = DIALECT_KEYWORDS
            .iter()
            .position(|name| crate::module::name_is(key, name));
        let text = Gc::<string::Str>::downcast(key).map_or_else(String::new, |key| key.to_string());
        match slot {
            Some(slot) if slot >= positional => values[slot] = Some(args[positional + index]),
            Some(slot) => {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "argument for function given by name ('{text}') and position ({})",
                        slot + 1
                    ),
                ));
            }
            None => {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("this function got an unexpected keyword argument '{text}'"),
                ));
            }
        }
    }
    Ok(values)
}

fn dialect_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [dialect, mut sources @ ..] = bind_dialect(rt, args, kwnames)?;
    let dialect = match dialect {
        Some(name) if Gc::<string::Str>::downcast(name).is_some() => {
            Some(registry_lookup(rt, name)?)
        }
        other => other,
    };
    if let Some(dialect) = dialect {
        let dialect_type = registered(rt, &DIALECT_TYPE);
        let reusable = sources.iter().all(Option::is_none)
            && objects::mro::is_subtype(rt.type_of(dialect), dialect_type);
        if reusable {
            return Ok(dialect);
        }
        // Missing settings come from the base dialect; an absent attribute is skipped and
        // any other lookup error propagates (`PyObject_GetOptionalAttrString`, 3.15).
        for (source, name) in sources.iter_mut().zip(&DIALECT_KEYWORDS[1..]) {
            if source.is_none() {
                let key = intern::intern_static(rt, name)?;
                *source = attribute::getattr_opt(rt, dialect, key)?;
            }
        }
    }
    let class = Gc::<Type>::downcast(class).expect("__new__ class");
    let delimiter = convert_char(rt, "delimiter", sources[DELIMITER], u32::from(b','), false)?;
    let doublequote = convert_bool(rt, sources[DOUBLEQUOTE], true)?;
    let escapechar = convert_char(rt, "escapechar", sources[ESCAPECHAR], NOT_SET, true)?;
    let lineterminator = match sources[LINETERMINATOR] {
        None => intern::intern_static(rt, "\r\n")?,
        Some(source) if Gc::<string::Str>::downcast(source).is_some() => source,
        Some(source) => {
            let type_name = qualified_type_name(rt, source)?;
            return Err(rt.raise(
                Exc::TypeError,
                format!("\"lineterminator\" must be a string, not {type_name}"),
            ));
        }
    };
    let quotechar = convert_char(rt, "quotechar", sources[QUOTECHAR], u32::from(b'"'), true)?;
    let mut quoting = match sources[QUOTING] {
        None => QUOTE_MINIMAL,
        Some(source) => {
            if !source.is_int() && !rt.is_exact(source, BuiltinType::Int) {
                let type_name = qualified_type_name(rt, source)?;
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("\"quoting\" must be an integer, not {type_name}"),
                ));
            }
            match int::to_i64(source).and_then(|value| i32::try_from(value).ok()) {
                Some(value) => i64::from(value),
                None => {
                    return Err(rt.raise(
                        Exc::OverflowError,
                        "Python int too large to convert to C int",
                    ));
                }
            }
        }
    };
    let skipinitialspace = convert_bool(rt, sources[SKIPINITIALSPACE], false)?;
    let strict = convert_bool(rt, sources[STRICT], false)?;
    if !(QUOTE_MINIMAL..=QUOTE_NOTNULL).contains(&quoting) {
        return Err(rt.raise(Exc::TypeError, "bad \"quoting\" value"));
    }
    if sources[QUOTECHAR] == Some(Value::NONE) && sources[QUOTING].is_none() {
        quoting = QUOTE_NONE;
    }
    if quoting != QUOTE_NONE && quotechar == NOT_SET {
        return Err(rt.raise(Exc::TypeError, "quotechar must be set if quoting enabled"));
    }
    let terminator: Vec<u32> =
        string::code_points(Gc::<string::Str>::downcast(lineterminator).expect("checked str"))
            .collect();
    check_char(rt, "delimiter", delimiter, &terminator, true)?;
    check_char(rt, "escapechar", escapechar, &terminator, !skipinitialspace)?;
    check_char(rt, "quotechar", quotechar, &terminator, !skipinitialspace)?;
    check_chars(rt, "delimiter", "escapechar", delimiter, escapechar)?;
    check_chars(rt, "delimiter", "quotechar", delimiter, quotechar)?;
    check_chars(rt, "escapechar", "quotechar", escapechar, quotechar)?;
    let delimiter = char_value(rt, delimiter)?;
    let escapechar = char_value(rt, escapechar)?;
    let quotechar = char_value(rt, quotechar)?;
    let result = instance::new(rt, class)?;
    for (index, value) in [
        delimiter,
        Value::from_bool(doublequote),
        escapechar,
        lineterminator,
        quotechar,
        Value::int(quoting).expect("small int"),
        Value::from_bool(skipinitialspace),
        Value::from_bool(strict),
    ]
    .into_iter()
    .enumerate()
    {
        set_field(rt, result, index, value);
    }
    Ok(result)
}

fn dialect_reduce(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        // `_PyType_Name`: the part of `tp_name` after the last dot.
        format!(
            "cannot pickle '{}' instances",
            rt.type_name(this)
                .to_string()
                .rsplit('.')
                .next()
                .unwrap_or_default()
        ),
    ))
}

fn get_delimiter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, DELIMITER))
}

fn get_escapechar(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, ESCAPECHAR))
}

fn get_lineterminator(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, LINETERMINATOR))
}

fn get_quotechar(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, QUOTECHAR))
}

fn get_quoting(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, QUOTING))
}

/// `_call_dialect`: `Dialect(dialect, **fmtparams)` with the caller's keyword arguments.
fn call_dialect(
    rt: &mut Rt,
    dialect: Option<Value>,
    keywords: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let class = registered(rt, &DIALECT_TYPE).value(rt);
    let Some(dialect) = dialect else {
        return rt.call_kw(class, keywords, kwnames);
    };
    // Dialect() accepts at most nine arguments; more fail its own count check.
    let given = keywords.len() + 1;
    if given > DIALECT_KEYWORDS.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "function takes at most {} arguments ({given} given)",
                DIALECT_KEYWORDS.len()
            ),
        ));
    }
    // A native-stack array: conservatively scanned while the call runs.
    let mut arguments = [Value::NONE; 9];
    arguments[0] = dialect;
    arguments[1..given].copy_from_slice(keywords);
    rt.call_kw(class, &arguments[..given], kwnames)
}

/// `PyArg_UnpackTuple(args, name, 1, 2)` over the positional part of a keywords call.
fn unpack_one_or_two(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    kwnames: Value,
) -> PyResult<(Value, Option<Value>, usize)> {
    let keywords = Gc::<tuple::Tuple>::downcast(kwnames).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional == 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name} expected at least 1 argument, got 0"),
        ));
    }
    if positional > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name} expected at most 2 arguments, got {positional}"),
        ));
    }
    Ok((
        args[0],
        args.get(1).copied().filter(|_| positional == 2),
        positional,
    ))
}

fn csv_reader(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let (iterable, dialect, positional) = unpack_one_or_two(rt, "reader", args, kwnames)?;
    let iterator = container::iter(rt, iterable)?;
    let dialect = call_dialect(rt, dialect, &args[positional..], kwnames)?;
    let class = registered(rt, &READER_TYPE);
    let reader = instance::new(rt, class)?;
    set_field(rt, reader, INPUT_ITER, iterator);
    set_field(rt, reader, READER_DIALECT, dialect);
    set_field(rt, reader, LINE_NUM, Value::int(0).expect("zero"));
    set_field(rt, reader, FIELDS, Value::NONE);
    Ok(reader)
}

fn csv_writer(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let (output, dialect, positional) = unpack_one_or_two(rt, "writer", args, kwnames)?;
    let name = intern::intern_static(rt, "write")?;
    let write = attribute::getattr_opt(rt, output, name)?;
    let write = match write {
        Some(write) if rt.type_of(write).slot(Slot::Call).is_some() || write.is_func() => write,
        _ => {
            return Err(rt.raise(Exc::TypeError, "argument 1 must have a \"write\" method"));
        }
    };
    let dialect = call_dialect(rt, dialect, &args[positional..], kwnames)?;
    let class = registered(rt, &WRITER_TYPE);
    let writer = instance::new(rt, class)?;
    set_field(rt, writer, WRITE, write);
    set_field(rt, writer, WRITER_DIALECT, dialect);
    Ok(writer)
}

fn register_dialect(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let (name, dialect, positional) = unpack_one_or_two(rt, "register_dialect", args, kwnames)?;
    if Gc::<string::Str>::downcast(name).is_none() {
        return Err(rt.raise(Exc::TypeError, "dialect name must be a string"));
    }
    let dialect = call_dialect(rt, dialect, &args[positional..], kwnames)?;
    let registry = dialects(rt);
    dict::setitem(rt, registry, name, dialect)?;
    Ok(Value::NONE)
}

/// Binds Argument Clinic's single `name` parameter.
fn name_argument(rt: &mut Rt, function: &str, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let bound = Bound::new(rt, function, ["name"], args, kwnames)?;
    let [name] = bound.values;
    if name.is_missing() {
        return Err(missing(rt, function, "name", 0));
    }
    bound.finish(rt, function)?;
    Ok(name)
}

fn unregister_dialect(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let name = name_argument(rt, "unregister_dialect", args, kwnames)?;
    let registry = dialects(rt);
    if dict::lookup(rt, registry, name)?.is_none() {
        return Err(csv_error(rt, "unknown dialect"));
    }
    dict::delitem(rt, registry, name)?;
    Ok(Value::NONE)
}

fn get_dialect(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let name = name_argument(rt, "get_dialect", args, kwnames)?;
    registry_lookup(rt, name)
}

fn list_dialects(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let registry = dialects(rt);
    let result = list::from_slice(rt, &[])?;
    let names = Gc::<list::List>::downcast(result).expect("new list");
    let mut cursor = 0;
    while let Some((name, _)) = dict::next_item(registry, &mut cursor) {
        list::append(rt, names, name)?;
    }
    Ok(result)
}

fn field_size_limit(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "field_size_limit";
    let bound = Bound::new(rt, NAME, ["new_limit"], args, kwnames)?;
    let [limit] = bound.values;
    bound.finish(rt, NAME)?;
    let old = vm(rt).state(&FIELD_LIMIT);
    if !limit.is_missing() {
        if !limit.is_int() && !rt.is_exact(limit, BuiltinType::Int) {
            return Err(rt.raise(Exc::TypeError, "limit must be an integer"));
        }
        if int::to_i64(limit).is_none() {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            ));
        }
        vm(rt).set_state(&FIELD_LIMIT, limit);
    }
    Ok(old)
}

/// `ParserState`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    StartRecord,
    StartField,
    EscapedChar,
    InField,
    InQuotedField,
    EscapeInQuotedField,
    QuoteInQuotedField,
    EatCrnl,
    AfterEscapedCrnl,
}

/// One `Reader.__next__` call's parser.
struct Parser {
    reader: Value,
    settings: Settings,
    limit: i64,
    state: State,
    field: Vec<u32>,
    unquoted: bool,
}

impl Parser {
    /// `parse_save_field`: appends the current field to the reader's field list.
    fn save_field(&mut self, rt: &mut Rt) -> PyResult<()> {
        let quoting = self.settings.quoting;
        let value = if self.unquoted
            && self.field.is_empty()
            && (quoting == QUOTE_NOTNULL || quoting == QUOTE_STRINGS)
        {
            Value::NONE
        } else {
            let mut value = string::from_code_points(rt, &self.field)?;
            if self.unquoted
                && !self.field.is_empty()
                && (quoting == QUOTE_NONNUMERIC || quoting == QUOTE_STRINGS)
            {
                let float = rt.ty(BuiltinType::Float).value(rt);
                value = rt.call(float, &[value])?;
            }
            self.field.clear();
            value
        };
        // A reentrant `next()` from a hook may have taken the list already.
        let Some(fields) = Gc::<list::List>::downcast(field(rt, self.reader, FIELDS)) else {
            return Err(csv_error(rt, "iterator has already advanced the reader"));
        };
        list::append(rt, fields, value)
    }

    /// `parse_add_char`.
    fn add_char(&mut self, rt: &mut Rt, c: u32) -> PyResult<()> {
        if self.field.len() as i64 >= self.limit {
            return Err(csv_error(
                rt,
                format!("field larger than field limit ({})", self.limit),
            ));
        }
        self.field.push(c);
        Ok(())
    }

    /// The state after a line ends (`EOL`) or a line break character is seen.
    const fn after_line(c: u32) -> State {
        if c == EOL {
            State::StartRecord
        } else {
            State::EatCrnl
        }
    }

    /// `parse_process_char`.
    fn process(&mut self, rt: &mut Rt, mut c: u32) -> PyResult<()> {
        let d = self.settings;
        let line_end = c == LF || c == CR || c == EOL;
        match self.state {
            State::StartRecord => {
                if c == EOL {
                    return Ok(());
                }
                if c == LF || c == CR {
                    self.state = State::EatCrnl;
                    return Ok(());
                }
                self.state = State::StartField;
                self.start_field(rt, c)?;
            }
            State::StartField => self.start_field(rt, c)?,
            State::EscapedChar => {
                if c == LF || c == CR {
                    self.add_char(rt, c)?;
                    self.state = State::AfterEscapedCrnl;
                    return Ok(());
                }
                if c == EOL {
                    c = LF;
                }
                self.add_char(rt, c)?;
                self.state = State::InField;
            }
            State::AfterEscapedCrnl if c == EOL => {}
            State::AfterEscapedCrnl | State::InField => {
                if line_end {
                    self.save_field(rt)?;
                    self.state = Self::after_line(c);
                } else if c == d.escapechar {
                    self.state = State::EscapedChar;
                } else if c == d.delimiter {
                    self.save_field(rt)?;
                    self.state = State::StartField;
                } else {
                    // C falls through from AFTER_ESCAPED_CRNL without changing state.
                    self.add_char(rt, c)?;
                }
            }
            State::InQuotedField => {
                if c == EOL {
                } else if c == d.escapechar {
                    self.state = State::EscapeInQuotedField;
                } else if c == d.quotechar && d.quoting != QUOTE_NONE {
                    self.state = if d.doublequote {
                        State::QuoteInQuotedField
                    } else {
                        State::InField
                    };
                } else {
                    self.add_char(rt, c)?;
                }
            }
            State::EscapeInQuotedField => {
                if c == EOL {
                    c = LF;
                }
                self.add_char(rt, c)?;
                self.state = State::InQuotedField;
            }
            State::QuoteInQuotedField => {
                if d.quoting != QUOTE_NONE && c == d.quotechar {
                    self.add_char(rt, c)?;
                    self.state = State::InQuotedField;
                } else if c == d.delimiter {
                    self.save_field(rt)?;
                    self.state = State::StartField;
                } else if line_end {
                    self.save_field(rt)?;
                    self.state = Self::after_line(c);
                } else if !d.strict {
                    self.add_char(rt, c)?;
                    self.state = State::InField;
                } else {
                    let shown = |c: u32| char::from_u32(c).unwrap_or('\u{fffd}');
                    return Err(csv_error(
                        rt,
                        format!(
                            "'{}' expected after '{}'",
                            shown(d.delimiter),
                            shown(d.quotechar)
                        ),
                    ));
                }
            }
            State::EatCrnl => {
                if c == LF || c == CR {
                } else if c == EOL {
                    self.state = State::StartRecord;
                } else {
                    return Err(csv_error(
                        rt,
                        "new-line character seen in unquoted field - do you need to open the file with newline=''?",
                    ));
                }
            }
        }
        Ok(())
    }

    /// The `START_FIELD` state.
    fn start_field(&mut self, rt: &mut Rt, c: u32) -> PyResult<()> {
        let d = self.settings;
        self.unquoted = true;
        if c == LF || c == CR || c == EOL {
            self.save_field(rt)?;
            self.state = Self::after_line(c);
        } else if c == d.quotechar && d.quoting != QUOTE_NONE {
            self.unquoted = false;
            self.state = State::InQuotedField;
        } else if c == d.escapechar {
            self.state = State::EscapedChar;
        } else if c == SPACE && d.skipinitialspace {
        } else if c == d.delimiter {
            self.save_field(rt)?;
        } else {
            self.add_char(rt, c)?;
            self.state = State::InField;
        }
        Ok(())
    }
}

const fn reader_iter(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn reader_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let dialect = field(rt, this, READER_DIALECT);
    let fields = list::from_slice(rt, &[])?;
    set_field(rt, this, FIELDS, fields);
    let limit = vm(rt).state(&FIELD_LIMIT);
    let mut parser = Parser {
        reader: this,
        settings: Settings::of(rt, dialect),
        limit: int::to_i64(limit).expect("checked field limit"),
        state: State::StartRecord,
        field: Vec::new(),
        unquoted: false,
    };
    loop {
        let iterator = field(rt, this, INPUT_ITER);
        let Some(line) = container::next(rt, iterator)? else {
            if !parser.field.is_empty() || parser.state == State::InQuotedField {
                if parser.settings.strict {
                    return Err(csv_error(rt, "unexpected end of data"));
                }
                parser.save_field(rt)?;
                break;
            }
            return Err(rt.raise(Exc::StopIteration, ErrArg::Empty));
        };
        let Some(text) = Gc::<string::Str>::downcast(line) else {
            return Err(csv_error(
                rt,
                format!(
                    "iterator should return strings, not {} (the file should be opened in text mode)",
                    rt.type_name(line)
                ),
            ));
        };
        if field(rt, this, FIELDS).is_none() {
            return Err(csv_error(rt, "iterator has already advanced the reader"));
        }
        let line_num = field(rt, this, LINE_NUM);
        let next = int::from_i64(rt, line_num.as_int() + 1)?;
        set_field(rt, this, LINE_NUM, next);
        let points: Vec<u32> = string::code_points(text).collect();
        for c in points {
            parser.process(rt, c)?;
        }
        parser.process(rt, EOL)?;
        if parser.state == State::StartRecord {
            break;
        }
    }
    let fields = field(rt, this, FIELDS);
    set_field(rt, this, FIELDS, Value::NONE);
    Ok(fields)
}

/// The writer's record buffer for one row (`join_*`).
struct Record {
    settings: Settings,
    terminator: Vec<u32>,
    buffer: Vec<u32>,
    fields: usize,
}

impl Record {
    fn special(&self, c: u32) -> bool {
        let d = &self.settings;
        c == d.delimiter
            || c == d.escapechar
            || c == d.quotechar
            || c == LF
            || c == CR
            || self.terminator.contains(&c)
    }

    /// `join_append`: appends `field` (`None` for a null field) with `quoted` as requested.
    fn append(&mut self, rt: &mut Rt, field: Option<&[u32]>, mut quoted: bool) -> PyResult<()> {
        let d = self.settings;
        let data = field.unwrap_or(&[]);
        if data.is_empty() && d.delimiter == SPACE && d.skipinitialspace {
            if d.quoting == QUOTE_NONE
                || (field.is_none() && (d.quoting == QUOTE_STRINGS || d.quoting == QUOTE_NOTNULL))
            {
                return Err(csv_error(
                    rt,
                    "empty field must be quoted if delimiter is a space and skipinitialspace is true",
                ));
            }
            quoted = true;
        }
        // The counting pass decides quoting and finds an unescapable character first.
        for &c in data {
            if !self.special(c) {
                continue;
            }
            let escape = if d.quoting == QUOTE_NONE {
                true
            } else {
                let escape =
                    (c == d.quotechar && !d.doublequote) || (c != d.quotechar && c == d.escapechar);
                if !escape {
                    quoted = true;
                }
                escape
            };
            if escape && d.escapechar == NOT_SET {
                return Err(csv_error(rt, "need to escape, but no escapechar set"));
            }
        }
        if self.fields > 0 {
            self.buffer.push(d.delimiter);
        }
        if quoted {
            self.buffer.push(d.quotechar);
        }
        for &c in data {
            if self.special(c) {
                if d.quoting == QUOTE_NONE {
                    self.buffer.push(d.escapechar);
                } else if c == d.quotechar {
                    self.buffer.push(if d.doublequote {
                        d.quotechar
                    } else {
                        d.escapechar
                    });
                } else if c == d.escapechar {
                    self.buffer.push(d.escapechar);
                }
            }
            self.buffer.push(c);
        }
        if quoted {
            self.buffer.push(d.quotechar);
        }
        self.fields += 1;
        Ok(())
    }
}

/// `PyNumber_Check`.
fn is_number(rt: &Rt, value: Value) -> bool {
    let ty = rt.type_of(value);
    ty.slot(Slot::Index).is_some()
        || ty.slot(Slot::Int).is_some()
        || ty.slot(Slot::Float).is_some()
        || ty.slot(Slot::Complex).is_some()
}

fn writerow(rt: &mut Rt, this: Value, row: Value) -> PyResult<Value> {
    let dialect = field(rt, this, WRITER_DIALECT);
    let settings = Settings::of(rt, dialect);
    let iterator = match container::iter(rt, row) {
        Ok(iterator) => iterator,
        Err(_) if rt.catch(Exc::TypeError) => {
            return Err(csv_error(
                rt,
                format!("iterable expected, not {}", rt.type_name(row)),
            ));
        }
        Err(raised) => return Err(raised),
    };
    let terminator = field(rt, dialect, LINETERMINATOR);
    let terminator: Vec<u32> = string::code_points(
        Gc::<string::Str>::downcast(terminator).expect("dialect lineterminator"),
    )
    .collect();
    let mut record = Record {
        settings,
        terminator,
        buffer: Vec::new(),
        fields: 0,
    };
    let mut null_field = false;
    while let Some(item) = container::next(rt, iterator)? {
        let quoted = match settings.quoting {
            QUOTE_NONNUMERIC => !is_number(rt, item),
            QUOTE_ALL => true,
            QUOTE_STRINGS => Gc::<string::Str>::downcast(item).is_some(),
            QUOTE_NOTNULL => !item.is_none(),
            _ => false,
        };
        null_field = item.is_none();
        let text = if null_field {
            None
        } else if let Some(text) = Gc::<string::Str>::downcast(item) {
            Some(text)
        } else {
            let text = repr::to_str(rt, item)?;
            Some(Gc::<string::Str>::downcast(text).expect("str() result"))
        };
        let points: Option<Vec<u32>> = text.map(|text| string::code_points(text).collect());
        record.append(rt, points.as_deref(), quoted)?;
    }
    if record.fields > 0 && record.buffer.is_empty() {
        if settings.quoting == QUOTE_NONE
            || (null_field
                && (settings.quoting == QUOTE_STRINGS || settings.quoting == QUOTE_NOTNULL))
        {
            return Err(csv_error(rt, "single empty field record must be quoted"));
        }
        record.fields -= 1;
        record.append(rt, None, true)?;
    }
    let Record {
        mut buffer,
        terminator,
        ..
    } = record;
    buffer.extend_from_slice(&terminator);
    let line = string::from_code_points(rt, &buffer)?;
    let write = field(rt, this, WRITE);
    call::call(rt, write, &[line], Value::NONE)
}

fn writerows(rt: &mut Rt, this: Value, rows: Value) -> PyResult<Value> {
    let iterator = container::iter(rt, rows)?;
    while let Some(row) = container::next(rt, iterator)? {
        writerow(rt, this, row)?;
    }
    Ok(Value::NONE)
}

static DIALECT_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(dialect_new)),
    MethodDef::method(
        "__reduce__",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: dialect_reduce,
        },
    )
    .with_doc("raises an exception to avoid pickling"),
    MethodDef::method(
        "__reduce_ex__",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: dialect_reduce,
        },
    )
    .with_doc("raises an exception to avoid pickling"),
    MethodDef::getter("delimiter", get_delimiter),
    MethodDef::getter("escapechar", get_escapechar),
    MethodDef::getter("lineterminator", get_lineterminator),
    MethodDef::getter("quotechar", get_quotechar),
    MethodDef::getter("quoting", get_quoting),
];

static READER_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(reader_iter)).with_doc("Implement iter(self)."),
    MethodDef::method("__next__", NativeFn::NoArgs(reader_next)).with_doc("Implement next(self)."),
];

static WRITER_METHODS: &[MethodDef] = &[
    MethodDef::method("writerow", NativeFn::OneArg(writerow)).with_doc(
        "writerow($self, row, /)\n--\n\nConstruct and write a CSV record from an iterable of fields.\n\nNon-string elements will be converted to string.",
    ),
    MethodDef::method("writerows", NativeFn::OneArg(writerows)).with_doc(
        "writerows($self, rows, /)\n--\n\nConstruct and write a series of iterables to a csv file.\n\nNon-string elements will be converted to string.",
    ),
];

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("reader", NativeFn::Keywords(csv_reader)).with_doc(
        "reader($module, iterable, /, dialect='excel', **fmtparams)\n--\n\nReturn a reader object that will process lines from the given iterable.\n\nThe \"iterable\" argument can be any object that returns a line\nof input for each iteration, such as a file object or a list.  The\noptional \"dialect\" argument defines a CSV dialect.  The function\nalso accepts optional keyword arguments which override settings\nprovided by the dialect.\n\nThe returned object is an iterator.  Each iteration returns a row\nof the CSV file (which can span multiple input lines).\n",
    ),
    MethodDef::method("writer", NativeFn::Keywords(csv_writer)).with_doc(
        "writer($module, fileobj, /, dialect='excel', **fmtparams)\n--\n\nReturn a writer object that will write user data on the given file object.\n\nThe \"fileobj\" argument can be any object that supports the file API.\nThe optional \"dialect\" argument defines a CSV dialect.  The function\nalso accepts optional keyword arguments which override settings\nprovided by the dialect.\n",
    ),
    MethodDef::method("register_dialect", NativeFn::Keywords(register_dialect)).with_doc(
        "register_dialect($module, name, /, dialect='excel', **fmtparams)\n--\n\nCreate a mapping from a string name to a CVS dialect.\n\nThe optional \"dialect\" argument specifies the base dialect instance\nor the name of the registered dialect.  The function also accepts\noptional keyword arguments which override settings provided by the\ndialect.\n",
    ),
    MethodDef::method("list_dialects", NativeFn::NoArgs(list_dialects)).with_doc(
        "list_dialects($module, /)\n--\n\nReturn a list of all known dialect names.",
    ),
    MethodDef::method("unregister_dialect", NativeFn::Keywords(unregister_dialect)).with_doc(
        "unregister_dialect($module, /, name)\n--\n\nDelete the name/dialect mapping associated with a string name.",
    ),
    MethodDef::method("get_dialect", NativeFn::Keywords(get_dialect)).with_doc(
        "get_dialect($module, /, name)\n--\n\nReturn the dialect instance associated with name.",
    ),
    MethodDef::method("field_size_limit", NativeFn::Keywords(field_size_limit)).with_doc(
        "field_size_limit($module, /, new_limit=<unrepresentable>)\n--\n\nSets an upper limit on parsed fields.\n\nReturns old limit. If limit is not given, no new limit is set and\nthe old limit is returned",
    ),
];

fn install_member(rt: &mut Rt, class: Gc<Type>, name: &'static str, index: u16) -> PyResult<()> {
    let name = intern::intern_static(rt, name)?;
    let member =
        descr::new_native_member(rt, class, name, index, MemberAccess::ReadOnly, Value::NONE)?;
    let namespace = Gc::<dict::Dict>::downcast(class.dict.get()).expect("type namespace");
    dict::setitem(rt, namespace, name, member)
}

fn install_types(vm: &mut VmThread) -> PyResult<()> {
    let specs: [(&'static TypeKey, StaticTypeSpec); 3] = [
        (
            &DIALECT_TYPE,
            StaticTypeSpec {
                name: "Dialect",
                module: "_csv",
                doc: Some(
                    "CSV dialect\n\nThe Dialect type records CSV parsing and generation options.\n",
                ),
                layout: instance::layout(8),
                flags: TypeFlags::BASE_TYPE,
                methods: DIALECT_METHODS,
            },
        ),
        (
            &READER_TYPE,
            StaticTypeSpec {
                name: "reader",
                module: "_csv",
                doc: Some(
                    "CSV reader\n\nReader objects are responsible for reading and parsing tabular data\nin CSV format.\n",
                ),
                layout: instance::layout(4),
                flags: TypeFlags::BASE_TYPE.union(TypeFlags::DISALLOW_INSTANTIATION),
                methods: READER_METHODS,
            },
        ),
        (
            &WRITER_TYPE,
            StaticTypeSpec {
                name: "writer",
                module: "_csv",
                doc: Some(
                    "CSV writer\n\nWriter objects are responsible for generating tabular data\nin CSV format from sequence input.\n",
                ),
                layout: instance::layout(2),
                flags: TypeFlags::BASE_TYPE.union(TypeFlags::DISALLOW_INSTANTIATION),
                methods: WRITER_METHODS,
            },
        ),
    ];
    for (key, spec) in specs {
        let ty = typeops::new_static_type(&mut vm.rt, &spec, &[])?;
        vm.register_type(key, ty);
    }
    let dialect = vm.registered_type(&DIALECT_TYPE).expect("Dialect");
    for (name, index) in [
        ("skipinitialspace", SKIPINITIALSPACE),
        ("doublequote", DOUBLEQUOTE),
        ("strict", STRICT),
    ] {
        install_member(&mut vm.rt, dialect, name, index as u16)?;
    }
    slots::type_modified(&mut vm.rt, dialect, slots::Change::Attribute)?;
    let reader = vm.registered_type(&READER_TYPE).expect("reader");
    install_member(&mut vm.rt, reader, "dialect", READER_DIALECT as u16)?;
    install_member(&mut vm.rt, reader, "line_num", LINE_NUM as u16)?;
    slots::type_modified(&mut vm.rt, reader, slots::Change::Attribute)?;
    let writer = vm.registered_type(&WRITER_TYPE).expect("writer");
    install_member(&mut vm.rt, writer, "dialect", WRITER_DIALECT as u16)?;
    slots::type_modified(&mut vm.rt, writer, slots::Change::Attribute)?;
    // PyType_FromModuleAndSpec(error_spec, (Exception,)): a mutable heap class.
    let exception = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
    let bases = tuple::from_slice(&mut vm.rt, &[exception])?;
    let namespace = dict::new(&mut vm.rt)?;
    let entries = Gc::<dict::Dict>::downcast(namespace).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__module__")?;
    let module_name = intern::intern_static(&mut vm.rt, "_csv")?;
    dict::setitem(&mut vm.rt, entries, key, module_name)?;
    let name = intern::intern_static(&mut vm.rt, "Error")?;
    let metaclass = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
    let error = call::call(
        &mut vm.rt,
        metaclass,
        &[name, bases, namespace],
        Value::NONE,
    )?;
    vm.register_type(
        &ERROR_TYPE,
        Gc::<Type>::downcast(error).expect("exception class"),
    );
    Ok(())
}

/// Creates `_csv` with a fresh dialect registry and the default field size limit.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&DIALECT_TYPE).is_none() {
        install_types(vm)?;
    }
    let module = crate::module::new(vm, "_csv")?;
    let doc = string::from_str(&mut vm.rt, "CSV parsing and writing.\n")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for (name, key) in [
        ("Dialect", &DIALECT_TYPE),
        ("Reader", &READER_TYPE),
        ("Writer", &WRITER_TYPE),
    ] {
        let ty = vm.registered_type(key).expect("_csv type").value(&vm.rt);
        crate::module::add(vm, module, name, ty)?;
    }
    vm.set_state(&FIELD_LIMIT, Value::int(128 * 1024).expect("small int"));
    let registry = dict::new(&mut vm.rt)?;
    vm.set_state(&DIALECTS, registry);
    crate::module::add(vm, module, "_dialects", registry)?;
    for (name, style) in QUOTE_STYLES {
        crate::module::add(vm, module, name, Value::int(style).expect("small int"))?;
    }
    let error = vm
        .registered_type(&ERROR_TYPE)
        .expect("Error")
        .value(&vm.rt);
    crate::module::add(vm, module, "Error", error)?;
    for definition in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    Ok(module)
}
