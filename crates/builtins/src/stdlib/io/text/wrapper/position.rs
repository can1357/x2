use super::*;

// CPython's 64-bit cookie layout: signed file offset, decoder flags, bytes to feed,
// characters to skip and a final-decode flag, each in native little-endian order.
// The target runtime uses the same 64-bit little-endian ABI as its CPython oracle.
struct Cookie {
    start: i64,
    flags: u32,
    feed: u32,
    skip: u32,
    eof: bool,
}

impl Cookie {
    fn pack(&self, rt: &mut Rt) -> PyResult<Value> {
        let start = int::from_i64(rt, self.start)?;
        let flags = int::from_i64(rt, i64::from(self.flags))?;
        let feed = int::from_i64(rt, i64::from(self.feed))?;
        let skip = int::from_i64(rt, i64::from(self.skip))?;
        let eof = Value::int(i64::from(self.eof)).expect("boolean fits");
        let value = int::to_big(start)
            | (int::to_big(flags) << 64usize)
            | (int::to_big(feed) << 96usize)
            | (int::to_big(skip) << 128usize)
            | (int::to_big(eof) << 160usize);
        int::from_big(rt, value)
    }

    fn unpack(rt: &mut Rt, value: Value) -> PyResult<Self> {
        if int::is_negative(value) {
            let value = repr::repr(rt, value)?;
            let value = Gc::<string::Str>::downcast(value)
                .expect("integer repr")
                .to_string();
            return Err(rt.raise(Exc::ValueError, format!("negative seek position {value}")));
        }
        let (_, data) = int::to_big(value).to_bytes_le();
        if data.len() > 21 {
            return Err(rt.raise(Exc::OverflowError, "int too big to convert"));
        }
        let mut bytes = [0u8; 21];
        bytes[..data.len()].copy_from_slice(&data);
        let start = i64::from_le_bytes(bytes[..8].try_into().expect("eight bytes"));
        let flags = u32::from_le_bytes(bytes[8..12].try_into().expect("four bytes"));
        let feed = u32::from_le_bytes(bytes[12..16].try_into().expect("four bytes"));
        let skip = u32::from_le_bytes(bytes[16..20].try_into().expect("four bytes"));
        Ok(Self {
            start,
            flags,
            feed,
            skip,
            eof: bytes[20] != 0,
        })
    }
}

fn flags_u32(rt: &mut Rt, flags: Value) -> PyResult<u32> {
    int::to_i64(flags)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| rt.raise(Exc::OverflowError, "int too big to convert"))
}

fn reconstruct(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let decoder = state(&this).decoder.get();
    let bytes = state(&this).snapshot.borrow().clone();
    let mut remaining = state(&this).used.get();
    let flags = state(&this).snapshot_flags.get();
    let mut cookie = Cookie {
        start: state(&this).snapshot_pos.get(),
        flags: flags_u32(rt, flags)?,
        feed: 0,
        skip: 0,
        eof: false,
    };
    set_decoder_state(rt, decoder, flags)?;
    if remaining == 0 {
        return cookie.pack(rt);
    }
    // Match CPython's byte/character heuristic, then retreat exponentially if a
    // variable-width codec or newline translation takes the guess too far.
    let mut skip_bytes =
        ((state(&this).bytes_per_char.get() * remaining as f64) as usize).min(bytes.len());
    let mut skip_back = 1usize;
    while skip_bytes > 0 {
        set_decoder_state(rt, decoder, flags)?;
        let input = bytes::from_bytes(rt, &bytes[..skip_bytes])?;
        let output = call_method(rt, decoder, "decode", &[input])?;
        let Some(output) = Gc::<string::Str>::downcast(output) else {
            return Err(rt.raise(Exc::TypeError, "decoder should return a string result"));
        };
        let length = string::len(output);
        if length <= remaining {
            let (buffer, flags) = decoder_state(rt, decoder)?;
            if buffer.is_empty() {
                cookie.flags = flags_u32(rt, flags)?;
                remaining -= length;
                break;
            }
            skip_bytes = skip_bytes.saturating_sub(buffer.len());
            skip_back = 1;
        } else {
            skip_bytes = skip_bytes.saturating_sub(skip_back);
            skip_back = skip_back.saturating_mul(2);
        }
    }
    if skip_bytes == 0 {
        set_decoder_state(rt, decoder, flags)?;
    }
    cookie.start = cookie
        .start
        .checked_add(skip_bytes as i64)
        .ok_or_else(|| rt.raise(Exc::OverflowError, "position overflow"))?;
    if remaining == 0 {
        return cookie.pack(rt);
    }
    let mut produced = 0;
    let mut fed = 0usize;
    for &byte in &bytes[skip_bytes..] {
        let input = bytes::from_bytes(rt, &[byte])?;
        let output = call_method(rt, decoder, "decode", &[input, Value::FALSE])?;
        let Some(output) = Gc::<string::Str>::downcast(output) else {
            return Err(rt.raise(Exc::TypeError, "decoder should return a string result"));
        };
        produced += string::len(output);
        fed += 1;
        if produced > remaining {
            break;
        }
        let (buffer, flags) = decoder_state(rt, decoder)?;
        if buffer.is_empty() {
            cookie.start = cookie
                .start
                .checked_add(fed as i64)
                .ok_or_else(|| rt.raise(Exc::OverflowError, "position overflow"))?;
            cookie.flags = flags_u32(rt, flags)?;
            fed = 0;
            remaining -= produced;
            produced = 0;
            if remaining == 0 {
                return cookie.pack(rt);
            }
        }
    }
    if produced < remaining {
        let output = call_method(
            rt,
            decoder,
            "decode",
            &[rt.shared().consts.empty_bytes, Value::TRUE],
        )?;
        let Some(output) = Gc::<string::Str>::downcast(output) else {
            return Err(rt.raise(Exc::TypeError, "decoder should return a string result"));
        };
        produced += string::len(output);
        cookie.eof = true;
        if produced < remaining {
            return Err(rt.raise(Exc::OSError, "can't reconstruct logical file position"));
        }
    }
    cookie.feed =
        u32::try_from(fed).map_err(|_| rt.raise(Exc::OverflowError, "int too big to convert"))?;
    cookie.skip = u32::try_from(remaining)
        .map_err(|_| rt.raise(Exc::OverflowError, "int too big to convert"))?;
    cookie.pack(rt)
}

fn tell_impl(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = open(rt, this)?;
    if !state(&this).seekable.get() {
        return Err(unsupported(rt, "underlying stream is not seekable"));
    }
    if !state(&this).telling.get() {
        return Err(rt.raise(Exc::OSError, "telling position disabled by next() call"));
    }
    flush_pending(rt, this)?;
    flush_stream(rt, this)?;
    let position = call_method(rt, buffer, "tell", &[])?;
    if !state(&this).snapshot_valid.get() || state(&this).decoder.get().is_none() {
        return Ok(position);
    }
    let position = integer(rt, position)?;
    let start = position
        .checked_sub(state(&this).snapshot.borrow().len() as i64)
        .ok_or_else(|| rt.raise(Exc::OSError, "can't reconstruct logical file position"))?;
    state(&this).snapshot_pos.set(start);
    let decoder = state(&this).decoder.get();
    let saved = call_method(rt, decoder, "getstate", &[])?;
    let result = reconstruct(rt, this);
    let exception = if result.is_err() {
        rt.take_exception()
    } else {
        Value::NONE
    };
    call_method(rt, decoder, "setstate", &[saved])?;
    if exception.is_none() {
        result
    } else {
        Err(rt.raise_value(exception))
    }
}

pub(super) fn tell(rt: &mut Rt, this: Value) -> PyResult<Value> {
    guarded(rt, this, |rt| tell_impl(rt, this))
}

fn reset_encoder(rt: &mut Rt, this: Value, at_start: bool) -> PyResult<()> {
    let encoder = state(&this).encoder.get();
    if !encoder.is_none() {
        if at_start {
            call_method(rt, encoder, "reset", &[])?;
        } else {
            call_method(rt, encoder, "setstate", &[Value::int(0).expect("zero")])?;
        }
    }
    Ok(())
}

pub(super) fn seek(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let mut value = number::index(rt, args[0])?;
    let whence = if let Some(value) = args.get(1) {
        integer(rt, *value)?
    } else {
        0
    };
    guarded(rt, this, |rt| {
        let buffer = open(rt, this)?;
        if !state(&this).seekable.get() {
            return Err(unsupported(rt, "underlying stream is not seekable"));
        }
        match whence {
            0 => {}
            1 => {
                if int::to_i64(value) != Some(0) {
                    return Err(unsupported(rt, "can't do nonzero cur-relative seeks"));
                }
                value = state(&this)
                    .lock
                    .unlocked(rt, |rt| call_method(rt, this, "tell", &[]))?;
            }
            2 => {
                if int::to_i64(value) != Some(0) {
                    return Err(unsupported(rt, "can't do nonzero end-relative seeks"));
                }
                flush_stream(rt, this)?;
                let result = call_method(
                    rt,
                    buffer,
                    "seek",
                    &[Value::int(0).expect("zero"), Value::int(2).expect("two")],
                )?;
                clear_read(this);
                let decoder = state(&this).decoder.get();
                if !decoder.is_none() {
                    call_method(rt, decoder, "reset", &[])?;
                }
                reset_encoder(rt, this, int::to_i64(result) == Some(0))?;
                return Ok(result);
            }
            _ => {
                return Err(rt.raise(
                    Exc::ValueError,
                    format!("invalid whence ({whence}, should be 0, 1 or 2)"),
                ));
            }
        }
        let cookie = Cookie::unpack(rt, value)?;
        flush_stream(rt, this)?;
        let position = int::from_i64(rt, cookie.start)?;
        call_method(rt, buffer, "seek", &[position])?;
        clear_read(this);
        let decoder = state(&this).decoder.get();
        if !decoder.is_none() {
            let flags = int::from_i64(rt, i64::from(cookie.flags))?;
            if cookie.start == 0 && cookie.flags == 0 {
                call_method(rt, decoder, "reset", &[])?;
            } else {
                set_decoder_state(rt, decoder, flags)?;
            }
            if cookie.skip != 0 {
                let amount = int::from_i64(rt, i64::from(cookie.feed))?;
                let input = call_method(rt, buffer, "read", &[amount])?;
                let Some(input_bytes) = Gc::<bytes::Bytes>::downcast(input) else {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format!(
                            "underlying read() should have returned a bytes object, not '{}'",
                            rt.type_name(input)
                        ),
                    ));
                };
                if bytes::as_bytes(&input_bytes).len() != cookie.feed as usize {
                    return Err(rt.raise(Exc::OSError, "can't restore logical file position"));
                }
                let output = call_method(
                    rt,
                    decoder,
                    "decode",
                    &[input, Value::from_bool(cookie.eof)],
                )?;
                let Some(output) = Gc::<string::Str>::downcast(output) else {
                    return Err(rt.raise(Exc::TypeError, "decoder should return a string result"));
                };
                if string::len(output) < cookie.skip as usize {
                    return Err(rt.raise(Exc::OSError, "can't restore logical file position"));
                }
                state(&this).decoded.set(output.value(rt));
                barrier(rt, this);
                state(&this).used.set(cookie.skip as usize);
                *state(&this).snapshot.borrow_mut() = bytes::as_bytes(&input_bytes).to_vec();
                state(&this).has_read.set(true);
                super::super::super::sync_payload::<Text>(rt, this)?;
            }
            state(&this).snapshot_flags.set(flags);
            state(&this).snapshot_pos.set(cookie.start);
            state(&this).snapshot_valid.set(true);
            barrier(rt, this);
        }
        reset_encoder(rt, this, cookie.start == 0 && cookie.flags == 0)?;
        Ok(value)
    })
}

pub(super) fn truncate(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    guarded(rt, this, |rt| {
        let buffer = open(rt, this)?;
        flush_stream(rt, this)?;
        call_method(
            rt,
            buffer,
            "truncate",
            &[args.first().copied().unwrap_or(Value::NONE)],
        )
    })
}
