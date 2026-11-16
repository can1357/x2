use super::*;

pub(super) fn keyword_count(names: Value) -> usize {
    Gc::<Tuple>::downcast(names).map_or(0, tuple::len)
}

pub(super) fn named(value: Value, expected: &str) -> bool {
    Gc::<string::Str>::downcast(value)
        .is_some_and(|name| string::code_points(name).eq(expected.chars().map(u32::from)))
}

fn keyword_text(value: Value) -> Gc<string::Str> {
    Gc::downcast(value).expect("keyword string")
}

pub(super) fn bind<const N: usize>(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    required: usize,
    max_positional: usize,
) -> PyResult<[Value; N]> {
    let keywords = keyword_count(names);
    let positional = args.len() - keywords;
    if args.len() > N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {N} arguments ({} given)",
                args.len()
            ),
        ));
    }
    let mut result = [Value::MISSING; N];
    #[expect(
        clippy::needless_range_loop,
        reason = "preserve indexed bounds checks and short-circuit evaluation order"
    )]
    for i in 0..required {
        let present = i < positional
            || (0..keywords).any(|k| named(tuple::item(as_tuple(names), k), parameters[i]));
        if !present {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    parameters[i],
                    i + 1
                ),
            ));
        }
    }
    if positional > max_positional {
        let qualifier = if required == max_positional {
            "exactly"
        } else {
            "at most"
        };
        return Err(rt.raise(Exc::TypeError, format!("{name}() takes {qualifier} {max_positional} positional arguments ({positional} given)")));
    }
    result[..positional].copy_from_slice(&args[..positional]);
    for k in 0..keywords {
        let key = tuple::item(as_tuple(names), k);
        let Some(index) = parameters
            .iter()
            .position(|parameter| named(key, parameter))
        else {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() got an unexpected keyword argument '{}'",
                    *keyword_text(key)
                ),
            ));
        };
        if result[index] != Value::MISSING {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {name}() given by name ('{}') and position ({})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
        result[index] = args[positional + k];
    }
    Ok(result)
}

pub(super) fn positional(
    rt: &mut Rt,
    class: Value,
    name: &str,
    args: &[Value],
    names: Value,
    min: usize,
    max: usize,
) -> PyResult<usize> {
    let keywords = keyword_count(names);
    if keywords != 0 {
        let class = Gc::<Type>::downcast(class).expect("constructor class");
        if class.slot(Slot::Init) == rt.ty(BuiltinType::Object).slot(Slot::Init) {
            return Err(rt.raise(
                Exc::TypeError,
                format!("{name}() takes no keyword arguments"),
            ));
        }
    }
    let count = args.len() - keywords;
    if count < min || count > max {
        let (qualifier, expected) = if min == max {
            ("", min)
        } else if count < min {
            ("at least ", min)
        } else {
            ("at most ", max)
        };
        let noun = if expected == 1 {
            "argument"
        } else {
            "arguments"
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name} expected {qualifier}{expected} {noun}, got {count}"),
        ));
    }
    Ok(count)
}

pub(super) fn default(value: Value, fallback: Value) -> Value {
    if value == Value::MISSING {
        fallback
    } else {
        value
    }
}

pub(super) fn ssize(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let exact = number::index(rt, value)?;
    int::to_i64(exact).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        )
    })
}

pub(super) fn one_keyword(
    rt: &mut Rt,
    name: &str,
    expected: &str,
    args: &[Value],
    names: Value,
    fallback: Value,
) -> PyResult<(usize, Value)> {
    let keywords = keyword_count(names);
    let positional = args.len() - keywords;
    let mut result = fallback;
    for index in 0..keywords {
        let key = tuple::item(as_tuple(names), index);
        if !named(key, expected) {
            let message = if name == "zip_longest" {
                "zip_longest() got an unexpected keyword argument".to_owned()
            } else {
                format!(
                    "{name}() got an unexpected keyword argument '{}'",
                    *keyword_text(key)
                )
            };
            return Err(rt.raise(Exc::TypeError, message));
        }
        result = args[positional + index];
    }
    Ok((positional, result))
}
