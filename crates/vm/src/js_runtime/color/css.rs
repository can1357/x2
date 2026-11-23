//! Byte-valued CSS colors accepted by Bun.color. Consume the first color token,
//! as Bun does; trailing top-level tokens aren't part of the color.
pub(super) fn parse_css(text: &str) -> Option<[u8; 4]> {
    color(&mut Cursor(text), 0)
}

/// Parse non-byte colors without quantizing the coordinates needed for CSS
/// serialization. Missing components are represented by NaN.
pub(super) fn parse_space(text: &str) -> Option<(&'static str, [f32; 4])> {
    let mut c = Cursor(text);
    c.skip();
    let function = c.name();
    c.0 = c.0.strip_prefix('(')?;
    let (space, coords) = if function.eq_ignore_ascii_case("color") {
        c.skip();
        let name = c.name();
        let space = if name.eq_ignore_ascii_case("xyz-d65") {
            "xyz"
        } else if name.eq_ignore_ascii_case("a99-rgb") {
            // Bun 1.4.4 accepts a99-rgb but serializes it as a98-rgb.
            "a98-rgb"
        } else {
            ["srgb", "srgb-linear", "display-p3", "prophoto-rgb", "rec2020", "xyz", "xyz-d50"]
                .into_iter()
                .find(|s| name.eq_ignore_ascii_case(s))?
        };
        (space, [c.component()?.unit()?, c.component()?.unit()?, c.component()?.unit()?])
    } else {
        let space = ["lab", "oklab", "lch", "oklch"]
            .into_iter()
            .find(|s| function.eq_ignore_ascii_case(s))?;
        let l = match c.component()? {
            Component::Percent(p) => (p / 100.0).clamp(0.0, f32::MAX),
            Component::None => f32::NAN,
            _ => return None,
        };
        let a = c.component()?.number()?;
        if matches!(space, "lch" | "oklch") {
            (space, [l, a.clamp(0.0, f32::MAX), c.component()?.degrees()?])
        } else {
            (space, [l, a, c.component()?.number()?])
        }
    };
    let alpha = if c.eat('/') { c.component()?.unit()?.clamp(0.0, 1.0) } else { 1.0 };
    if !c.eat(')') && !c.0.is_empty() { return None; }
    Some((space, [coords[0], coords[1], coords[2], alpha]))
}

struct Cursor<'a>(&'a str);

fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_') || b >= 0x80
}

impl<'a> Cursor<'a> {
    fn skip(&mut self) {
        loop {
            self.0 = self.0.trim_start_matches([' ', '\t', '\n', '\r', '\x0c']);
            let Some(rest) = self.0.strip_prefix("/*") else { return };
            self.0 = rest.split_once("*/").map_or("", |(_, tail)| tail);
        }
    }

    fn eat(&mut self, ch: char) -> bool {
        self.skip();
        if let Some(rest) = self.0.strip_prefix(ch) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn name(&mut self) -> &'a str {
        let n = self.0.bytes().take_while(|&b| name_byte(b)).count();
        let (name, rest) = self.0.split_at(n);
        self.0 = rest;
        name
    }

    fn component(&mut self) -> Option<Component<'a>> {
        self.skip();
        if self.0.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
            return self.name().eq_ignore_ascii_case("none").then_some(Component::None);
        }
        let bytes = self.0.as_bytes();
        let mut i = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
        let start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) { i += 1; }
        if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
            i += 1;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) { i += 1; }
        }
        if i == start { return None; }
        if matches!(bytes.get(i), Some(b'e' | b'E')) {
            let digit = i + 1 + usize::from(matches!(bytes.get(i + 1), Some(b'+' | b'-')));
            if bytes.get(digit).is_some_and(u8::is_ascii_digit) {
                i = digit + 1;
                while bytes.get(i).is_some_and(u8::is_ascii_digit) { i += 1; }
            }
        }
        let number = self.0[..i].parse().ok()?;
        self.0 = &self.0[i..];
        if let Some(rest) = self.0.strip_prefix('%') {
            self.0 = rest;
            Some(Component::Percent(number))
        } else if self.0.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
            Some(Component::Angle(number, self.name()))
        } else {
            Some(Component::Number(number))
        }
    }
}

#[derive(Clone, Copy)]
enum Component<'a> {
    Number(f32),
    Percent(f32),
    Angle(f32, &'a str),
    None,
}

impl Component<'_> {
    fn fraction(self, number_scale: f32) -> Option<f32> {
        Some(match self {
            Self::Number(n) => n / number_scale,
            Self::Percent(p) => p / 100.0,
            Self::None => 0.0,
            Self::Angle(..) => return None,
        }.clamp(0.0, 1.0))
    }

    fn percent(self) -> Option<f32> {
        if matches!(self, Self::Percent(_) | Self::None) { self.fraction(1.0) } else { None }
    }

    fn number(self) -> Option<f32> {
        match self {
            Self::None => Some(f32::NAN),
            Self::Number(n) => Some(n),
            _ => None,
        }
    }

    fn unit(self) -> Option<f32> {
        match self {
            Self::Percent(n) => Some(n / 100.0),
            other => other.number(),
        }
    }

    fn degrees(self) -> Option<f32> {
        Some(match self {
            Self::None => f32::NAN,
            Self::Number(n) => n,
            Self::Angle(n, u) if u.eq_ignore_ascii_case("deg") => n,
            Self::Angle(n, u) if u.eq_ignore_ascii_case("turn") => n * 360.0,
            Self::Angle(n, u) if u.eq_ignore_ascii_case("rad") => n.to_degrees(),
            Self::Angle(n, u) if u.eq_ignore_ascii_case("grad") => n * 0.9,
            _ => return None,
        })
    }
}

fn hex(name: &str) -> Option<[u8; 4]> {
    if !matches!(name.len(), 3 | 4 | 6 | 8) { return None; }
    let width = if name.len() <= 4 { 1 } else { 2 };
    let mut bytes = [255; 4];
    for (channel, chunk) in bytes.iter_mut().zip(name.as_bytes().chunks(width)) {
        let digit = |b: u8| (b as char).to_digit(16).map(|n| n as u8);
        let high = digit(chunk[0])?;
        *channel = high * 16 + if width == 1 { high } else { digit(chunk[1])? };
    }
    Some(bytes)
}

fn byte(x: f32) -> u8 { (x * 255.0).round() as u8 }

fn color(c: &mut Cursor<'_>, depth: u8) -> Option<[u8; 4]> {
    c.skip();
    if c.eat('#') { return hex(c.name()); }
    let name = c.name();
    let Some(rest) = c.0.strip_prefix('(') else {
        if name.eq_ignore_ascii_case("transparent") { return Some([0; 4]); }
        let [_, r, g, b] = named(name)?.to_be_bytes();
        return Some([r, g, b, 255]);
    };
    c.0 = rest;
    let rgba = if name.eq_ignore_ascii_case("color-mix") && depth < 32 {
        mix(c, depth + 1)?
    } else {
        let rgb = name.eq_ignore_ascii_case("rgb") || name.eq_ignore_ascii_case("rgba");
        let hwb = name.eq_ignore_ascii_case("hwb");
        if !rgb && !hwb && !name.eq_ignore_ascii_case("hsl") && !name.eq_ignore_ascii_case("hsla") { return None; }
        let x = c.component()?;
        let legacy = c.eat(',');
        let y = c.component()?;
        if legacy && !c.eat(',') { return None; }
        let z = c.component()?;
        if legacy && (hwb || [x, y, z].iter().any(|v| matches!(v, Component::None))) { return None; }
        let alpha = if c.eat(if legacy { ',' } else { '/' }) { byte(c.component()?.fraction(1.0)?) } else { 255 };
        let channels = if rgb {
            if legacy && [x, z].iter().any(|v| matches!(v, Component::Percent(_)) != matches!(y, Component::Percent(_))) { return None; }
            [x.fraction(255.0)?, y.fraction(255.0)?, z.fraction(255.0)?]
        } else {
            let h = match x {
                Component::None => 0.0,
                _ => x.degrees()?.rem_euclid(360.0) / 60.0,
            };
            let y = y.percent()?;
            let z = z.percent()?;
            let (chroma, base) = if hwb {
                if y + z >= 1.0 { (0.0, y / (y + z)) } else { (1.0 - y - z, y) }
            } else {
                let a = y * z.min(1.0 - z);
                (2.0 * a, z - a)
            };
            let middle = chroma * (1.0 - (h % 2.0 - 1.0).abs());
            match h as u8 {
                0 => [chroma, middle, 0.0], 1 => [middle, chroma, 0.0],
                2 => [0.0, chroma, middle], 3 => [0.0, middle, chroma],
                4 => [middle, 0.0, chroma], _ => [chroma, 0.0, middle],
            }.map(|v| v + base)
        };
        let [r, g, b] = channels.map(byte);
        [r, g, b, alpha]
    };
    // CSS closes any unclosed function at EOF.
    (c.eat(')') || c.0.is_empty()).then_some(rgba)
}

fn mix(c: &mut Cursor<'_>, depth: u8) -> Option<[u8; 4]> {
    c.skip();
    if !c.name().eq_ignore_ascii_case("in") { return None; }
    c.skip();
    if !c.name().eq_ignore_ascii_case("srgb") || !c.eat(',') { return None; }
    fn weight(c: &mut Cursor<'_>) -> Option<f32> {
        let mut probe = Cursor(c.0);
        let Component::Percent(n) = probe.component()? else { return None };
        if !(0.0..=100.0).contains(&n) { return None; }
        c.0 = probe.0;
        Some(n / 100.0)
    }
    let stop = |c: &mut Cursor<'_>| -> Option<_> {
        let before = weight(c);
        let rgba = color(c, depth)?;
        Some((rgba, before.or_else(|| weight(c))))
    };
    let (a, wa) = stop(c)?;
    if !c.eat(',') { return None; }
    let (b, wb) = stop(c)?;
    let wa = wa.unwrap_or_else(|| 1.0 - wb.unwrap_or(0.5));
    let wb = wb.unwrap_or(1.0 - wa);
    let total = wa + wb;
    if total == 0.0 { return None; }
    let aa = a[3] as f32 * wa;
    let ab = b[3] as f32 * wb;
    let sum = aa + ab;
    let mut out = [0; 4];
    if sum > 0.0 {
        for i in 0..3 { out[i] = ((a[i] as f32 * aa + b[i] as f32 * ab) / sum).round() as u8; }
        out[3] = (sum / total.max(1.0)).round() as u8;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::parse_css;

    #[test]
    fn bun_byte_colors() {
        for (text, rgba) in [
            ("#abb2bf", [171, 178, 191, 255]),
            ("#0Fa", [0, 255, 170, 255]),
            ("#c0f8", [204, 0, 255, 136]),
            ("#01020304", [1, 2, 3, 4]),
            ("hsl(225.5 86% 69%)", [108, 141, 244, 255]),
            ("hsl(-.25turn, 100%, 50%, .25)", [128, 0, 255, 64]),
            ("rgb(300 -10 50% / 30%)", [255, 0, 128, 77]),
            ("rgba(1e2, 127.5, 128.5, 0)", [100, 128, 129, 0]),
            ("rgb(none 10 none / none)", [0, 10, 0, 0]),
            ("hwb(.25turn 20% 30%)", [115, 179, 51, 255]),
            ("color-mix(in srgb, transparent, red)", [255, 0, 0, 128]),
            ("lightgoldenrodyellow", [250, 250, 210, 255]),
            ("transparent", [0; 4]),
            (" /* ignored */ rebeccapurple;", [102, 51, 153, 255]),
        ] {
            assert_eq!(parse_css(text), Some(rgba), "{text}");
        }
    }

    #[test]
    fn preserves_non_byte_color_coordinates() {
        use super::parse_space;
        assert_eq!(parse_space("color(XYZ-d65 130% -.1 0 / 3)"), Some(("xyz", [1.3, -0.1, 0.0, 1.0])));
        assert_eq!(parse_space("LCH(120% -5 -.25turn)"), Some(("lch", [1.2, 0.0, -90.0, 1.0])));
        let (space, [l, a, b, alpha]) = parse_space("oklab(none .2 -.3 / none)").unwrap();
        assert_eq!((space, a, b), ("oklab", 0.2, -0.3));
        assert!(l.is_nan() && alpha.is_nan());
        for invalid in ["lab(50 2 3)", "lch(50% 30% 0)", "color(srgb 0 0)", "color(a98-rgb 0 0 1)"] {
            assert_eq!(parse_space(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn malformed_colors() {
        for text in [
            "", "#ab", "#abcdefff0", "#xyz", "123456", "#abcé", "Red",
            "rgb(2. 3 4)", "rgba(0,0,0/.5)", "rgb(0%,0,0)", "rgb(1 2)",
            "hsl(0 40 40)", "rgb(none,1,2)", "rgb(inf 0 0)", "red()",
        ] {
            assert_eq!(parse_css(text), None, "{text}");
        }
    }
}

// CSS Color 4 named sRGB colors. Bun matches these names case-sensitively.
fn named(name: &str) -> Option<u32> {
    Some(match name {
        "aliceblue" => 0xf0f8ff,
        "antiquewhite" => 0xfaebd7,
        "aqua" | "cyan" => 0x00ffff,
        "aquamarine" => 0x7fffd4,
        "azure" => 0xf0ffff,
        "beige" => 0xf5f5dc,
        "bisque" => 0xffe4c4,
        "black" => 0x000000,
        "blanchedalmond" => 0xffebcd,
        "blue" => 0x0000ff,
        "blueviolet" => 0x8a2be2,
        "brown" => 0xa52a2a,
        "burlywood" => 0xdeb887,
        "cadetblue" => 0x5f9ea0,
        "chartreuse" => 0x7fff00,
        "chocolate" => 0xd2691e,
        "coral" => 0xff7f50,
        "cornflowerblue" => 0x6495ed,
        "cornsilk" => 0xfff8dc,
        "crimson" => 0xdc143c,
        "darkblue" => 0x00008b,
        "darkcyan" => 0x008b8b,
        "darkgoldenrod" => 0xb8860b,
        "darkgray" | "darkgrey" => 0xa9a9a9,
        "darkgreen" => 0x006400,
        "darkkhaki" => 0xbdb76b,
        "darkmagenta" => 0x8b008b,
        "darkolivegreen" => 0x556b2f,
        "darkorange" => 0xff8c00,
        "darkorchid" => 0x9932cc,
        "darkred" => 0x8b0000,
        "darksalmon" => 0xe9967a,
        "darkseagreen" => 0x8fbc8f,
        "darkslateblue" => 0x483d8b,
        "darkslategray" | "darkslategrey" => 0x2f4f4f,
        "darkturquoise" => 0x00ced1,
        "darkviolet" => 0x9400d3,
        "deeppink" => 0xff1493,
        "deepskyblue" => 0x00bfff,
        "dimgray" | "dimgrey" => 0x696969,
        "dodgerblue" => 0x1e90ff,
        "firebrick" => 0xb22222,
        "floralwhite" => 0xfffaf0,
        "forestgreen" => 0x228b22,
        "fuchsia" | "magenta" => 0xff00ff,
        "gainsboro" => 0xdcdcdc,
        "ghostwhite" => 0xf8f8ff,
        "gold" => 0xffd700,
        "goldenrod" => 0xdaa520,
        "gray" | "grey" => 0x808080,
        "green" => 0x008000,
        "greenyellow" => 0xadff2f,
        "honeydew" => 0xf0fff0,
        "hotpink" => 0xff69b4,
        "indianred" => 0xcd5c5c,
        "indigo" => 0x4b0082,
        "ivory" => 0xfffff0,
        "khaki" => 0xf0e68c,
        "lavender" => 0xe6e6fa,
        "lavenderblush" => 0xfff0f5,
        "lawngreen" => 0x7cfc00,
        "lemonchiffon" => 0xfffacd,
        "lightblue" => 0xadd8e6,
        "lightcoral" => 0xf08080,
        "lightcyan" => 0xe0ffff,
        "lightgoldenrodyellow" => 0xfafad2,
        "lightgray" | "lightgrey" => 0xd3d3d3,
        "lightgreen" => 0x90ee90,
        "lightpink" => 0xffb6c1,
        "lightsalmon" => 0xffa07a,
        "lightseagreen" => 0x20b2aa,
        "lightskyblue" => 0x87cefa,
        "lightslategray" | "lightslategrey" => 0x778899,
        "lightsteelblue" => 0xb0c4de,
        "lightyellow" => 0xffffe0,
        "lime" => 0x00ff00,
        "limegreen" => 0x32cd32,
        "linen" => 0xfaf0e6,
        "maroon" => 0x800000,
        "mediumaquamarine" => 0x66cdaa,
        "mediumblue" => 0x0000cd,
        "mediumorchid" => 0xba55d3,
        "mediumpurple" => 0x9370db,
        "mediumseagreen" => 0x3cb371,
        "mediumslateblue" => 0x7b68ee,
        "mediumspringgreen" => 0x00fa9a,
        "mediumturquoise" => 0x48d1cc,
        "mediumvioletred" => 0xc71585,
        "midnightblue" => 0x191970,
        "mintcream" => 0xf5fffa,
        "mistyrose" => 0xffe4e1,
        "moccasin" => 0xffe4b5,
        "navajowhite" => 0xffdead,
        "navy" => 0x000080,
        "oldlace" => 0xfdf5e6,
        "olive" => 0x808000,
        "olivedrab" => 0x6b8e23,
        "orange" => 0xffa500,
        "orangered" => 0xff4500,
        "orchid" => 0xda70d6,
        "palegoldenrod" => 0xeee8aa,
        "palegreen" => 0x98fb98,
        "paleturquoise" => 0xafeeee,
        "palevioletred" => 0xdb7093,
        "papayawhip" => 0xffefd5,
        "peachpuff" => 0xffdab9,
        "peru" => 0xcd853f,
        "pink" => 0xffc0cb,
        "plum" => 0xdda0dd,
        "powderblue" => 0xb0e0e6,
        "purple" => 0x800080,
        "rebeccapurple" => 0x663399,
        "red" => 0xff0000,
        "rosybrown" => 0xbc8f8f,
        "royalblue" => 0x4169e1,
        "saddlebrown" => 0x8b4513,
        "salmon" => 0xfa8072,
        "sandybrown" => 0xf4a460,
        "seagreen" => 0x2e8b57,
        "seashell" => 0xfff5ee,
        "sienna" => 0xa0522d,
        "silver" => 0xc0c0c0,
        "skyblue" => 0x87ceeb,
        "slateblue" => 0x6a5acd,
        "slategray" | "slategrey" => 0x708090,
        "snow" => 0xfffafa,
        "springgreen" => 0x00ff7f,
        "steelblue" => 0x4682b4,
        "tan" => 0xd2b48c,
        "teal" => 0x008080,
        "thistle" => 0xd8bfd8,
        "tomato" => 0xff6347,
        "turquoise" => 0x40e0d0,
        "violet" => 0xee82ee,
        "wheat" => 0xf5deb3,
        "white" => 0xffffff,
        "whitesmoke" => 0xf5f5f5,
        "yellow" => 0xffff00,
        "yellowgreen" => 0x9acd32,
        _ => return None,
    })
}
