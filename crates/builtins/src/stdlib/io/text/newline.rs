use super::*;

pub(super) struct Decoder {
    delegate: Cell<Value>,
    translate: Cell<bool>,
    pending_cr: Cell<bool>,
    seen: Cell<u8>,
    initialized: Cell<bool>,
}

// SAFETY: the only GC edge is the traced delegate; destruction owns no Python resources.
unsafe impl native::NativeObject for Decoder {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.delegate.get());
    }
}

fn state(this: &Value) -> &Decoder {
    native::get(this).expect("IncrementalNewlineDecoder payload")
}

fn ready(rt: &mut Rt, this: Value) -> PyResult<()> {
    if !state(&this).initialized.get() {
        return Err(rt.raise(
            Exc::ValueError,
            "IncrementalNewlineDecoder.__init__() not called",
        ));
    }
    Ok(())
}

fn new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("decoder class");
    native::alloc(
        rt,
        class,
        Decoder {
            delegate: Cell::new(Value::NONE),
            translate: Cell::new(false),
            pending_cr: Cell::new(false),
            seen: Cell::new(0),
            initialized: Cell::new(false),
        },
    )
}

fn init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [decoder, translate, _errors] = bind(
        rt,
        "IncrementalNewlineDecoder",
        args,
        names,
        ["decoder", "translate", "errors"],
        2,
        3,
    )?;
    let translate = number::truthy(rt, translate)?;
    state(&this).delegate.set(decoder);
    state(&this).translate.set(translate);
    state(&this).pending_cr.set(false);
    state(&this).seen.set(0);
    state(&this).initialized.set(true);
    barrier(rt, this);
    Ok(Value::NONE)
}

pub(super) fn decode(rt: &mut Rt, this: Value, input: Value, final_: bool) -> PyResult<Value> {
    ready(rt, this)?;
    let delegate = state(&this).delegate.get();
    let output = if delegate.is_none() {
        input
    } else {
        call_method(rt, delegate, "decode", &[input, Value::from_bool(final_)])?
    };
    let Some(output) = Gc::<string::Str>::downcast(output) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "decoder should return a string result, not '{}'",
                rt.type_name(output)
            ),
        ));
    };
    let pending = state(&this).pending_cr.get();
    if string::len(output) == 0 && !final_ {
        return Ok(output.value(rt));
    }
    let translate = state(&this).translate.get();
    if !pending {
        let mut seen = state(&this).seen.get();
        // Text without CR passes through unchanged: one byte search for each of CR and
        // (until one is seen) LF on Latin-1 storage.
        let narrow = string::narrow_units(&output);
        let has = |unit: u8| match narrow {
            Some(units) => units.contains(&unit),
            None => string::code_points(output).any(|cp| cp == u32::from(unit)),
        };
        if !has(13) {
            if seen & 2 == 0 && has(10) {
                seen |= 2;
            }
            state(&this).seen.set(seen);
            return Ok(output.value(rt));
        }
        let mut points = string::code_points(output).peekable();
        let mut has_cr = false;
        while let Some(cp) = points.next() {
            if cp == 13 {
                has_cr = true;
                if points.peek() == Some(&10) {
                    seen |= 4;
                    points.next();
                } else {
                    seen |= 1;
                }
            } else if cp == 10 {
                seen |= 2;
            }
        }
        let trailing_cr = string::len(output) != 0
            && string::code_point_at(output, string::len(output) - 1) == 13;
        if (!has_cr || !translate) && (final_ || !trailing_cr) {
            state(&this).seen.set(seen);
            return Ok(output.value(rt));
        }
    }
    let mut points = Vec::with_capacity(string::len(output) + usize::from(pending));
    if pending {
        points.push(13);
    }
    points.extend(string::code_points(output));
    state(&this).pending_cr.set(false);
    if !final_ && points.last() == Some(&13) {
        points.pop();
        state(&this).pending_cr.set(true);
    }
    let mut seen = state(&this).seen.get();
    let mut read = 0;
    let mut write = 0;
    while read < points.len() {
        let cp = points[read];
        if cp == 13 {
            if points.get(read + 1) == Some(&10) {
                seen |= 4;
                if !translate {
                    points[write] = 13;
                    write += 1;
                }
                points[write] = 10;
                write += 1;
                read += 2;
            } else {
                seen |= 1;
                points[write] = if translate { 10 } else { 13 };
                write += 1;
                read += 1;
            }
        } else {
            if cp == 10 {
                seen |= 2;
            }
            points[write] = cp;
            write += 1;
            read += 1;
        }
    }
    points.truncate(write);
    state(&this).seen.set(seen);
    string::from_code_points(rt, &points)
}

fn decode_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [input, final_] = bind(rt, "decode", args, names, ["input", "final"], 1, 2)?;
    let final_ = number::truthy(rt, default(final_, Value::FALSE))?;
    decode(rt, this, input, final_)
}

fn flag_bits(rt: &mut Rt, value: Value, message: &'static str) -> PyResult<u64> {
    let value = match number::index(rt, value) {
        Ok(value) => value,
        Err(_) if rt.catch(Exc::TypeError) => return Err(rt.raise(Exc::TypeError, message)),
        Err(error) => return Err(error),
    };
    let mask = (int::to_big(Value::int(1).expect("one")) << 64usize) - 1u8;
    let value = int::to_big(value) & mask;
    let (_, digits) = value.to_u64_digits();
    Ok(digits.first().copied().unwrap_or(0))
}

pub(super) fn getstate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ready(rt, this)?;
    let delegate = state(&this).delegate.get();
    let (buffer, flags) = if delegate.is_none() {
        (rt.shared().consts.empty_bytes, Value::int(0).expect("zero"))
    } else {
        let result = call_method(rt, delegate, "getstate", &[])?;
        let Some(result) = Gc::<tuple::Tuple>::downcast(result) else {
            return Err(rt.raise(Exc::TypeError, "illegal decoder state"));
        };
        if tuple::len(result) != 2 {
            return Err(rt.raise(Exc::TypeError, "illegal decoder state"));
        }
        (tuple::item(result, 0), tuple::item(result, 1))
    };
    let flags = flag_bits(rt, flags, "illegal decoder state")?;
    let flags = flags.wrapping_shl(1) | u64::from(state(&this).pending_cr.get());
    let flags = int::from_i128(rt, i128::from(flags))?;
    tuple::from_slice(rt, &[buffer, flags])
}

pub(super) fn setstate(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    ready(rt, this)?;
    let (buffer, flags) = tuple_state(rt, value)?;
    let flags = flag_bits(rt, flags, "setstate(): illegal state argument")?;
    state(&this).pending_cr.set(flags & 1 != 0);
    let delegate = state(&this).delegate.get();
    if delegate.is_none() {
        return Ok(Value::NONE);
    }
    let flags = int::from_i128(rt, i128::from(flags >> 1))?;
    let value = tuple::from_slice(rt, &[buffer, flags])?;
    call_method(rt, delegate, "setstate", &[value])
}

pub(super) fn reset(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ready(rt, this)?;
    state(&this).pending_cr.set(false);
    state(&this).seen.set(0);
    let delegate = state(&this).delegate.get();
    if delegate.is_none() {
        Ok(Value::NONE)
    } else {
        call_method(rt, delegate, "reset", &[])
    }
}

pub(super) fn newlines(rt: &mut Rt, this: Value) -> PyResult<Value> {
    ready(rt, this)?;
    let seen = state(&this).seen.get();
    if seen == 0 {
        return Ok(Value::NONE);
    }
    let mut values = [Value::NONE; 3];
    let mut count = 0;
    for (bit, newline) in [(1, "\r"), (2, "\n"), (4, "\r\n")] {
        if seen & bit != 0 {
            values[count] = string::from_str(rt, newline)?;
            count += 1;
        }
    }
    if count == 1 {
        Ok(values[0])
    } else {
        tuple::from_slice(rt, &values[..count])
    }
}

/// `IncrementalNewlineDecoder`'s payload allocator: CPython's class inherits
/// `object.__new__`.
pub(super) static ALLOCATOR: MethodDef = MethodDef::new(NativeFn::Keywords(new));

pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", io_keywords!(Decoder, init)),
    MethodDef::method("decode", io_keywords!(Decoder, decode_method)),
    MethodDef::method("getstate", io_noargs!(Decoder, getstate)),
    MethodDef::method("setstate", io_onearg!(Decoder, setstate)),
    MethodDef::method("reset", io_noargs!(Decoder, reset)),
    MethodDef::getter("newlines", io_get!(Decoder, newlines)),
];
