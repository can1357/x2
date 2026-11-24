//! `Bun.color`: parse a concrete CSS color, pack JS channels and serialize to the requested format.
mod css;
mod ansi;
mod space;

use std::io::Write;
use abi::Value;
use objects::{Gc, MethodDef, PyResult, Rt};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use super::native_entry::value_entry;
use super::{arg, borrowed_rust_text, buffers, int_value, js_error, name, number_value, ops_helpers, put, vm_of};

value_entry!(entry, color, input, format);
static SIG: objects::NativeSig = {
    // Object properties (including inherited array indices) can be guest accessors.
    let mut sig = super::native_entry::value_sig(entry as *const (), super::native_entry::V2);
    sig.effects = sig.effects.union(objects::SigEffects::CALLBACKS);
    sig
};
pub(super) const METHOD: MethodDef = super::native_entry::positional("color", 2, color).with_sig(&SIG);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format { Css, Hex, Upper, Rgb, Rgba, Hsl, Lab, Number, Array, ArrayAlpha, Object, ObjectAlpha, Ansi, Ansi16, Ansi256, AnsiRgb, Empty }

const FORMATS: &str = "format must be one of '[r,g,b,a]', '[rgb]', '[rgba]', '{r,g,b}', '{rgb}', '{rgba}', 'ansi_256', 'ansi-256', 'ansi_16', 'ansi-16', 'ansi_16m', 'ansi-16m', 'ansi-24bit', 'ansi-truecolor', 'ansi', 'ansi256', 'css', 'hex', 'HEX', 'hsl', 'lab', 'number', 'rgb' or 'rgba'";
impl Format {
    fn parse(rt: &mut Rt, value: Value) -> PyResult<Self> {
        if value.is_undefined() || value.is_none() { return Ok(Self::Css); }
        let Some(text) = Gc::<Str>::downcast(value) else {
            return Err(js_error::invalid_arguments(rt, "Expected format to be a string for 'color'."));
        };
        Ok(match string::narrow_units(&text) {
            Some(b"hex") => Self::Hex, Some(b"HEX") => Self::Upper,
            Some(b"ansi-16m" | b"ansi_16m" | b"ansi-24bit" | b"ansi-truecolor") => Self::AnsiRgb,
            Some(b"ansi-256" | b"ansi_256" | b"ansi256") => Self::Ansi256,
            Some(b"ansi-16" | b"ansi_16") => Self::Ansi16, Some(b"ansi") => Self::Ansi,
            Some(b"rgb") => Self::Rgb, Some(b"rgba") => Self::Rgba, Some(b"css") => Self::Css,
            Some(b"hsl") => Self::Hsl, Some(b"lab") => Self::Lab, Some(b"number") => Self::Number,
            Some(b"[rgb]") => Self::Array, Some(b"[rgba]" | b"[r,g,b,a]") => Self::ArrayAlpha,
            Some(b"{rgb}" | b"{r,g,b}") => Self::Object, Some(b"{rgba}") => Self::ObjectAlpha,
            _ => return Err(js_error::invalid_arguments(rt, FORMATS)),
        })
    }
}

fn color(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let input = arg(args, 0);
    if input.is_undefined() { return Err(js_error::invalid_arguments(rt, "Expected input to be a string, number, or object for 'color'.")); }
    let format = Format::parse(rt, arg(args, 1))?;
    let format = if format == Format::Ansi { ansi::depth() } else { format };
    let channels = if let Some(text) = Gc::<Str>::downcast(input) {
        // The theme mixer normalizes even already-canonical hex. Return the original
        // immutable JS string in that common case; no conversion or allocation is needed.
        if matches!(format, Format::Hex | Format::Upper)
            && let Some([b'#', hex @ ..]) = string::narrow_units(&text)
            && hex.len() == 6
            && hex.iter().all(|&b| b.is_ascii_digit() || if format == Format::Hex {
                (b'a'..=b'f').contains(&b)
            } else {
                (b'A'..=b'F').contains(&b)
            })
        {
            return Ok(input);
        }
        let text = borrowed_rust_text(&text);
        if let Some(rgba) = css::parse_css(&text) { rgba } else { return special(rt, &text, format, 0); }
    } else if let Some(n) = ops_helpers::number_of(input) {
        let [a, r, g, b] = ((n as i64) as u32).to_be_bytes();
        [r, g, b, if a == 0 { 255 } else { a }]
    } else if let Some(len) = Gc::<List>::downcast(input).map(list::len).or_else(|| buffers::typed_array(&input).map(|a| a.length())) {
        if !matches!(len, 3 | 4) { return Err(js_error::throw(rt, js_error::ErrorKind::Error, None, "Expected array length 3 or 4")); }
        let mut rgba = [255; 4];
        for i in 0..len {
            let value = ops_helpers::js_get_elem_slow(vm_of(rt), input, int_value(i as i64))?;
            rgba[i] = channel(rt, value, ["[0]", "[1]", "[2]", "[3]"][i])?;
        }
        rgba
    } else if super::is_js_object(input) {
        let mut rgba = [255; 4];
        for (i, key) in ["r", "g", "b", "a"].into_iter().enumerate() {
            let prop = name(rt, key)?;
            let value = ops_helpers::js_get_prop_slow(vm_of(rt), input, prop)?;
            rgba[i] = if i == 3 { ops_helpers::number_of(value).map_or(255, |n| (n * 255.0) as u8) } else { channel(rt, value, key)? };
        }
        rgba
    } else if super::symbols::is_symbol_value(input) {
        return Err(super::type_error(rt, "Cannot convert a symbol to a string"));
    } else { return Ok(Value::NONE); };
    render(rt, channels, format)
}

fn channel(rt: &mut Rt, input: Value, key: &str) -> PyResult<u8> {
    ops_helpers::number_of(input).map(|n| n as u8).ok_or_else(|| js_error::invalid_arguments(rt, &format!("Expected {key} to be a integer for 'color'.")))
}

/// All concrete serializations fit in this stack buffer. Allocate only the JS result string.
fn text(rt: &mut Rt, args: std::fmt::Arguments<'_>) -> PyResult<Value> {
    let mut buf = [0; 192];
    let mut cursor = &mut buf[..];
    cursor.write_fmt(args).expect("fixed-size color serialization");
    let n = 192 - cursor.len();
    string::from_latin1(rt, &buf[..n])
}

/// Fixed-width ASCII for `hex`/`HEX`; unlike CSS this never abbreviates or includes alpha.
fn hex_text(rt: &mut Rt, [r,g,b,_]: [u8;4], upper: bool) -> PyResult<Value> {
    let digits = if upper { b"0123456789ABCDEF" } else { b"0123456789abcdef" };
    let mut out = [b'#'; 7];
    for (channel, dst) in [r,g,b].into_iter().zip(out[1..].chunks_exact_mut(2)) {
        dst[0] = digits[usize::from(channel >> 4)];
        dst[1] = digits[usize::from(channel & 15)];
    }
    string::from_latin1(rt, &out)
}

/// Write an unsigned byte and its separator in ASCII without a general-purpose formatter.
fn decimal(out: &mut [u8], v: u8, separator: u8) -> usize {
    let mut i = 0;
    if v >= 100 { out[i] = b'0' + v / 100; i += 1; }
    if v >= 10 { out[i] = b'0' + v / 10 % 10; i += 1; }
    out[i] = b'0' + v % 10;
    out[i + 1] = separator;
    i + 2
}

fn sgr(rt: &mut Rt, [r,g,b,_]: [u8;4], format: Format) -> PyResult<Value> {
    let mut out = *b"\x1b[38;2;000;000;000m";
    let n = match format {
        Format::AnsiRgb => {
            let mut i = 7;
            i += decimal(&mut out[i..], r, b';');
            i += decimal(&mut out[i..], g, b';');
            i + decimal(&mut out[i..], b, b'm')
        }
        Format::Ansi256 => {
            out[5] = b'5';
            7 + decimal(&mut out[7..], ansi::index(r,g,b), b'm')
        }
        Format::Ansi16 => 2 + decimal(&mut out[2..], ansi::sgr16(r,g,b), b'm'),
        _ => unreachable!(),
    };
    string::from_latin1(rt, &out[..n])
}

fn render(rt: &mut Rt, rgba: [u8; 4], format: Format) -> PyResult<Value> {
    let [r, g, b, a] = rgba;
    match format {
        Format::Hex | Format::Upper => hex_text(rt, rgba, format == Format::Upper),
        Format::AnsiRgb | Format::Ansi256 | Format::Ansi16 => sgr(rt, rgba, format),
        Format::Empty => string::from_latin1(rt, b""), Format::Ansi => unreachable!(),
        Format::Css => css_bytes(rt, rgba),
        Format::Rgb => text(rt, format_args!("rgb({r}, {g}, {b})")),
        Format::Rgba => text(rt, format_args!("rgba({r}, {g}, {b}, {})", f32::from(a) / 255.0)),
        Format::Hsl | Format::Lab => {
            let rgb = [r, g, b].map(|v| f32::from(v) / 255.0);
            if format == Format::Hsl { hsl_text(rt, rgb) } else { lab_text(rt, space::rgb_lab(rgb)) }
        }
        Format::Number => Ok(int_value(i64::from(u32::from_be_bytes([0, r, g, b])))),
        Format::Array | Format::ArrayAlpha => {
            let values = rgba.map(|v| int_value(i64::from(v)));
            list::from_slice(rt, &values[..if format == Format::Array { 3 } else { 4 }])
        }
        Format::Object | Format::ObjectAlpha => {
            let object = dict::new(rt)?;
            abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, object);
                let storage = Gc::<Dict>::exact(object).expect("fresh dict");
                for (k, v) in [("r",r), ("g",g), ("b",b)] { put(rt, storage, k, int_value(i64::from(v)))?; }
                if format == Format::ObjectAlpha { put(rt, storage, "a", number_value(f64::from(f32::from(a) / 255.0)))?; }
                Ok(object)
            })
        }
    }
}

fn hsl_text(rt: &mut Rt, rgb: [f32; 3]) -> PyResult<Value> {
    let [h, s, l] = space::hsl(rgb);
    text(rt, format_args!("hsl({h}, {s}%, {l}%)"))
}
fn lab_text(rt: &mut Rt, [l,a,b]: [f32; 3]) -> PyResult<Value> {
    text(rt, format_args!("lab({}% {a} {b})", l * 100.0))
}

fn css_bytes(rt: &mut Rt, [r,g,b,a]: [u8;4]) -> PyResult<Value> {
    let short = |v: u8| v >> 4 == v & 15;
    if a == 255 {
        if let Some(keyword) = short_name(u32::from_be_bytes([0,r,g,b])) { return string::from_latin1(rt, keyword.as_bytes()); }
        if short(r) && short(g) && short(b) { return text(rt, format_args!("#{:x}{:x}{:x}",r>>4,g>>4,b>>4)); }
        text(rt, format_args!("#{r:02x}{g:02x}{b:02x}"))
    } else if short(r) && short(g) && short(b) && short(a) {
        text(rt, format_args!("#{:x}{:x}{:x}{:x}",r>>4,g>>4,b>>4,a>>4))
    } else { text(rt, format_args!("#{r:02x}{g:02x}{b:02x}{a:02x}")) }
}

fn short_name(rgb: u32) -> Option<&'static str> {
    Some(match rgb {
        0x000080=>"navy",0x008000=>"green",0x008080=>"teal",0x4b0082=>"indigo",0x800000=>"maroon",
        0x800080=>"purple",0x808000=>"olive",0x808080=>"gray",0xa0522d=>"sienna",0xa52a2a=>"brown",
        0xc0c0c0=>"silver",0xcd853f=>"peru",0xd2b48c=>"tan",0xda70d6=>"orchid",0xdda0dd=>"plum",
        0xee82ee=>"violet",0xf0e68c=>"khaki",0xf0ffff=>"azure",0xf5deb3=>"wheat",0xf5f5dc=>"beige",
        0xfa8072=>"salmon",0xfaf0e6=>"linen",0xff0000=>"red",0xff6347=>"tomato",0xff7f50=>"coral",
        0xffa500=>"orange",0xffc0cb=>"pink",0xffd700=>"gold",0xffe4c4=>"bisque",0xfffafa=>"snow",
        0xfffff0=>"ivory",_=>return None,
    })
}

fn css_skip(mut s: &str) -> &str {
    loop {
        s = s.trim_start_matches([' ', '\t', '\r', '\n', '\x0c']);
        let Some(comment) = s.strip_prefix("/*") else { return s };
        s = comment.split_once("*/").map_or("", |(_, tail)| tail);
    }
}

/// Locate the comma outside the two color arguments; skip parentheses in CSS comments.
fn light_dark_parts(mut s: &str) -> Option<(&str, &str)> {
    let whole = s;
    let mut nesting = 0;
    let mut split = None;
    while !s.is_empty() {
        let i = whole.len() - s.len();
        if let Some(comment) = s.strip_prefix("/*") {
            s = comment.split_once("*/").map_or("", |(_, tail)| tail);
            continue;
        }
        let ch = s.chars().next()?;
        match ch {
            '(' => nesting += 1,
            ')' if nesting == 0 => return split.map(|j:usize| (&whole[..j], &whole[j+1..i])),
            ')' => nesting -= 1,
            ',' if nesting == 0 && split.replace(i).is_some() => return None,
            _ => {}
        }
        s = &s[ch.len_utf8()..];
    }
    split.map(|j| (&whole[..j], &whole[j+1..]))
}

/// Nested light-dark functions flatten by selecting their corresponding light/dark arms.
fn arm(rt: &mut Rt, input: &str, light: bool, depth: u8) -> PyResult<Value> {
    if depth >= 32 { return Ok(Value::NONE); }
    let s = css_skip(input);
    if let Some((fun, body)) = s.split_once('(')
        && fun.eq_ignore_ascii_case("light-dark")
        && let Some((a,b)) = light_dark_parts(body)
    {
        // Both alternatives must parse, even though only one is serialized.
        let unused = arm(rt, if light { b } else { a }, !light, depth+1)?;
        if unused.is_none() { return Ok(Value::NONE); }
        return arm(rt, if light { a } else { b }, light, depth+1);
    }
    if let Some(v) = css::parse_css(s) { css_bytes(rt,v) } else { special(rt,s,Format::Css,depth+1) }
}

fn special(rt: &mut Rt, input: &str, format: Format, depth: u8) -> PyResult<Value> {
    let s = css_skip(input);
    if let Some((space, channels)) = css::parse_space(s) {
        return space::render(rt, space, channels, format);
    }
    let n = s.bytes().take_while(|b| !b.is_ascii() || b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_').count();
    let (identifier, rest) = s.split_at(n);
    if identifier.eq_ignore_ascii_case("light-dark") && depth < 32 && let Some(rest) = rest.strip_prefix('(') {
        let Some((light_arm, dark_arm)) = light_dark_parts(rest) else { return Ok(Value::NONE) };
        let light = arm(rt, light_arm, true, depth+1)?;
        let Some(light_text) = Gc::<Str>::downcast(light) else {return Ok(Value::NONE)};
        return abi::rooted(rt,1,|rt,roots| {
            roots.set(0,light);
            let dark = arm(rt, dark_arm, false, depth+1)?;
            let Some(dark_text) = Gc::<Str>::downcast(dark) else {return Ok(Value::NONE)};
            if format == Format::Empty { return string::from_latin1(rt,b""); }
            super::new_str(rt,&format!("light-dark({}, {})",borrowed_rust_text(&light_text),borrowed_rust_text(&dark_text)))
        });
    }
    if rest.starts_with('(') {return Ok(Value::NONE);}
    const SYSTEM: &[&str] = &["currentColor","accentcolor","accentcolortext","activetext","buttonborder","buttonface","buttontext","canvas","canvastext","field","fieldtext","graytext","highlight","highlighttext","linktext","mark","marktext","selecteditem","selecteditemtext","visitedtext","activeborder","activecaption","appworkspace","background","buttonhighlight","buttonshadow","captiontext","inactiveborder","inactivecaption","inactivecaptiontext","infobackground","infotext","menu","menutext","scrollbar","threeddarkshadow","threedface","threedhighlight","threedlightshadow","threedshadow","window","windowframe","windowtext"];
    match SYSTEM.iter().find(|word| identifier.eq_ignore_ascii_case(word)) {
        Some(word) => string::from_latin1(rt,if format == Format::Empty {b""} else {word.as_bytes()}),
        None => Ok(Value::NONE),
    }
}
