//! Typed values of the vector schema (`docs/contracts/vectors.md`): parsing them from JSON,
//! building runtime values from them, and observing runtime results as them.

use core::fmt;

use abi::Value;
use objects::attribute::getattr;
use objects::container::{getitem, iter, len, next};
use objects::layout::Gc;
use objects::repr::repr;
use objects::string::{self, Str};
use objects::{BuiltinType, PyResult, Rt, bytes, complex, int, list, tuple};

use crate::json::Json;
use crate::support::{text, with_roots};

/// Sign bit of a binary64.
const SIGN: u64 = 1 << 63;
/// Quiet NaN without sign; V5's canonical NaN.
const CANONICAL_NAN: u64 = 0x7ff8_0000_0000_0000;

/// One typed value, compared structurally: floats by canonical bits, ints by their decimal
/// text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Typed {
    /// `None`
    None,
    /// An exact `bool`.
    Bool(bool),
    /// An exact `int`, as canonical decimal text.
    Int(String),
    /// A `float`, as canonical bits (V5).
    Float(u64),
    /// An exact `str`.
    Str(String),
    /// An exact `bytes`.
    Bytes(Vec<u8>),
    /// An exact `tuple`.
    Tuple(Vec<Self>),
    /// An exact `list`.
    List(Vec<Self>),
    /// An exact `complex`: real and imaginary bits.
    Complex(u64, u64),
    /// A runtime result the schema cannot describe, or a broken invariant (V3).
    Other(String),
}

/// `bits` with every NaN reduced to the canonical quiet NaN, sign kept (V5).
pub const fn canonical_float(bits: u64) -> u64 {
    if f64::from_bits(bits).is_nan() {
        (bits & SIGN) | CANONICAL_NAN
    } else {
        bits
    }
}

impl Typed {
    /// Parses a typed value object.
    pub fn from_json(json: &Json) -> Result<Self, String> {
        let tag = json
            .get("t")
            .and_then(Json::as_str)
            .ok_or("typed value without \"t\"")?;
        let field = |name: &str| {
            json.get(name)
                .ok_or_else(|| format!("{tag} value without {name:?}"))
        };
        let string_field = |name: &str| {
            field(name)?
                .as_str()
                .ok_or_else(|| format!("{tag}.{name} is not a string"))
        };
        Ok(match tag {
            "none" => Self::None,
            "bool" => match field("v")? {
                Json::Bool(value) => Self::Bool(*value),
                _ => return Err(String::from("bool.v is not a boolean")),
            },
            "int" => Self::Int(string_field("v")?.to_owned()),
            "float" => Self::Float(float_bits(string_field("v")?)?),
            "str" => Self::Str(string_field("v")?.to_owned()),
            "bytes" => Self::Bytes(hex_bytes(string_field("v")?)?),
            "tuple" | "list" => {
                let items = field("v")?
                    .as_array()
                    .ok_or_else(|| format!("{tag}.v is not an array"))?;
                let items = items
                    .iter()
                    .map(Self::from_json)
                    .collect::<Result<Vec<_>, _>>()?;
                if tag == "tuple" {
                    Self::Tuple(items)
                } else {
                    Self::List(items)
                }
            }
            "complex" => {
                let part = |name: &str| match Self::from_json(field(name)?)? {
                    Self::Float(bits) => Ok(bits),
                    _ => Err(format!("complex.{name} is not a float")),
                };
                Self::Complex(part("real")?, part("imag")?)
            }
            other => return Err(format!("unknown type tag {other:?}")),
        })
    }

    /// Builds the runtime value, through the per-type constructors.
    pub fn build(&self, rt: &mut Rt) -> PyResult<Value> {
        match self {
            Self::None => Ok(Value::NONE),
            Self::Bool(value) => Ok(Value::from_bool(*value)),
            Self::Int(text) => match text.parse::<i64>() {
                Ok(small) => int::from_i64(rt, small),
                Err(_) => int::from_str_radix(rt, text, 10),
            },
            Self::Float(bits) => Ok(Value::from_f64(f64::from_bits(*bits))),
            Self::Str(text) => string::from_str(rt, text),
            Self::Bytes(data) => bytes::from_bytes(rt, data),
            Self::Tuple(items) => build_items(rt, items, tuple::from_slice),
            Self::List(items) => build_items(rt, items, list::from_slice),
            Self::Complex(real, imag) => {
                complex::new(rt, f64::from_bits(*real), f64::from_bits(*imag))
            }
            Self::Other(what) => panic!("cannot build {what}"),
        }
    }

    /// Describes a runtime value; `Other` for anything outside the schema or for an int that
    /// breaks V3 (immediate range held in a big int).
    pub fn observe(rt: &mut Rt, value: Value) -> PyResult<Self> {
        if value.is_none() {
            return Ok(Self::None);
        }
        if value.is_bool() {
            return Ok(Self::Bool(value.as_bool()));
        }
        if value.is_int() {
            return Ok(Self::Int(value.as_int().to_string()));
        }
        if value.is_float() {
            return Ok(Self::Float(canonical_float(value.as_f64().to_bits())));
        }
        if value.is_bigint() {
            let digits = text(repr(rt, value)?);
            if digits
                .parse::<i64>()
                .is_ok_and(|small| Value::int(small).is_some())
            {
                return Ok(Self::Other(format!(
                    "big int {digits} inside the immediate range (V3)"
                )));
            }
            return Ok(Self::Int(digits));
        }
        if let Some(text) = Gc::<Str>::exact(value) {
            return Ok(Self::Str(text.to_string()));
        }
        if value.is_tuple() {
            return observe_items(rt, value).map(Self::Tuple);
        }
        if value.is_list() {
            return observe_items(rt, value).map(Self::List);
        }
        if rt.is_exact(value, BuiltinType::Bytes) {
            let iterator = iter(rt, value)?;
            let mut data = Vec::new();
            while let Some(byte) = next(rt, iterator)? {
                data.push(byte.as_int() as u8);
            }
            return Ok(Self::Bytes(data));
        }
        if rt.is_exact(value, BuiltinType::Complex) {
            let real = string::from_str(rt, "real")?;
            let real = getattr(rt, value, real)?;
            let imag = string::from_str(rt, "imag")?;
            let imag = getattr(rt, value, imag)?;
            if real.is_float() && imag.is_float() {
                let bits = |part: Value| canonical_float(part.as_f64().to_bits());
                return Ok(Self::Complex(bits(real), bits(imag)));
            }
            return Ok(Self::Other(String::from("complex with non-float parts")));
        }
        Ok(Self::Other(format!(
            "an object of type '{}'",
            rt.type_name(value)
        )))
    }
}

impl fmt::Display for Typed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let float = |bits: u64| f64::from_bits(bits);
        match self {
            Self::None => f.write_str("None"),
            Self::Bool(value) => f.write_str(if *value { "True" } else { "False" }),
            Self::Int(text) => write!(f, "int {text}"),
            Self::Float(bits) => write!(f, "float {:?} ({bits:016x})", float(*bits)),
            Self::Str(text) => write!(f, "str {text:?}"),
            Self::Bytes(data) => write!(f, "bytes {data:02x?}"),
            Self::Tuple(items) | Self::List(items) => {
                f.write_str(if matches!(self, Self::Tuple(_)) {
                    "tuple("
                } else {
                    "list["
                })?;
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{item}")?;
                }
                f.write_str(if matches!(self, Self::Tuple(_)) {
                    ")"
                } else {
                    "]"
                })
            }
            Self::Complex(real, imag) => {
                write!(f, "complex({:?}, {:?})", float(*real), float(*imag))
            }
            Self::Other(what) => f.write_str(what),
        }
    }
}

/// Builds the items of a tuple or list, rooted while they are built (G1), then the container.
fn build_items(
    rt: &mut Rt,
    items: &[Typed],
    make: fn(&mut Rt, &[Value]) -> PyResult<Value>,
) -> PyResult<Value> {
    with_roots(rt, items.len(), |rt, slots| {
        for (slot, item) in slots.iter_mut().zip(items) {
            *slot = item.build(rt)?;
        }
        make(rt, slots)
    })
}

/// Observes every item of an exact tuple or list through `len` and `getitem`.
fn observe_items(rt: &mut Rt, container: Value) -> PyResult<Vec<Typed>> {
    let count = len(rt, container)?;
    let mut items = Vec::with_capacity(count);
    for index in 0..count {
        let key = Value::int(index as i64).expect("test containers are small");
        let item = getitem(rt, container, key)?;
        items.push(Typed::observe(rt, item)?);
    }
    Ok(items)
}

/// Decodes the schema's 16-hex-digit float bits.
fn float_bits(text: &str) -> Result<u64, String> {
    if text.len() != 16 {
        return Err(format!("float bits {text:?} are not 16 hex digits"));
    }
    u64::from_str_radix(text, 16)
        .map(canonical_float)
        .map_err(|_| format!("bad float bits {text:?}"))
}

/// Decodes the schema's lowercase hex bytes.
fn hex_bytes(text: &str) -> Result<Vec<u8>, String> {
    if text.len() % 2 != 0 {
        return Err(format!("odd-length bytes {text:?}"));
    }
    (0..text.len())
        .step_by(2)
        .map(|at| {
            u8::from_str_radix(&text[at..at + 2], 16).map_err(|_| format!("bad bytes {text:?}"))
        })
        .collect()
}
