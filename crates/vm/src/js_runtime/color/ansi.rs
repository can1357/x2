//! Foreground SGR palette selection. Bun uses tmux's xterm cube/grey quantizer.
use super::Format;
use std::sync::LazyLock;

pub(super) fn index(r: u8, g: u8, b: u8) -> u8 {
    const LEVELS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let cube = |c: u8| if c < 48 { 0 } else if c < 114 { 1 } else { (c - 35) / 40 };
    let [x, y, z] = [r, g, b].map(cube);
    let [r, g, b] = [r, g, b].map(i32::from);
    let grey_index = (((r + g + b) / 3 - 3) / 10).clamp(0, 23);
    let grey = 8 + 10 * grey_index;
    let distance = |x: i32, y: i32, z: i32| (r - x).pow(2) + (g - y).pow(2) + (b - z).pow(2);
    if distance(grey, grey, grey) < distance(LEVELS[x as usize], LEVELS[y as usize], LEVELS[z as usize]) {
        232 + grey_index as u8
    } else { 16 + 36 * x + 6 * y + z }
}

pub(super) fn sgr16(r: u8, g: u8, b: u8) -> u8 {
    // The 216 entries of Bun's xterm→ANSI table, indexed in red/green/blue order.
    // Digits are ANSI color slots (a..f are the bright slots); each row fixes red.
    const CUBE: [&[u8;36];6] = [
        b"0444cc2644cc2264cc2226ccaaaaecaaaaae",
        b"1544cc3844cc2264cc2226ccaaaaecaaaaae",
        b"1154cc1154cc3384cc2226ccaaaaecaaaaae",
        b"1115cc1115cc1115cc3337ccaaaaecaaaaae",
        b"9999dc9999dc9999dc9999dcbbbb7caaaaae",
        b"99999d99999d99999d99999d99999dbbbbbf",
    ];
    let idx = index(r,g,b);
    let slot = if idx >= 232 {
        [0,8,7,15][usize::from(idx - 232) / 6]
    } else {
        let i = usize::from(idx - 16);
        let digit = CUBE[i / 36][i % 36];
        if digit <= b'9' { digit-b'0' } else { digit-b'a'+10 }
    };
    if slot < 8 { 30 + slot } else { 82 + slot }
}

/// Bun detects the default depth once, even when output is a pipe. Explicit ANSI formats
/// never consult the environment.
pub(super) fn depth() -> Format {
    static DEPTH: LazyLock<Format> = LazyLock::new(|| {
        use std::env::{var, var_os};
        if let Ok(v) = var("FORCE_COLOR") {
            return match v.as_str() {
                "false" | "0" => Format::Empty,
                value => match value.parse::<u32>().unwrap_or(1) {
                    0 => Format::Empty, 1 => Format::Ansi16, 2 => Format::Ansi256, _ => Format::AnsiRgb,
                },
            };
        }
        let term = var("TERM").unwrap_or_default();
        if term == "dumb" || var("NO_COLOR").is_ok_and(|v| !matches!(v.as_str(), "0" | "false")) { return Format::Empty; }
        if var_os("TMUX").is_some() { return Format::AnsiRgb; }
        if var_os("CI").is_some() { return Format::Ansi16; }
        if var("TERM_PROGRAM").is_ok_and(|v| matches!(v.as_str(), "ghostty"|"MacTerm"|"WezTerm"|"HyperTerm"|"iTerm.app")) { return Format::AnsiRgb; }
        let colorterm = var("COLORTERM").ok();
        if matches!(colorterm.as_deref(), Some("truecolor" | "24bit")) { return Format::AnsiRgb; }
        if term.starts_with("xterm-256") { return Format::Ansi256; }
        if matches!(term.as_str(), "mosh"|"terminator"|"xterm-ghostty"|"rxvt-unicode-24bit") { return Format::AnsiRgb; }
        if matches!(term.as_str(), "st"|"hurd"|"eterm"|"gnome"|"kterm"|"putty"|"cons25"|"cygwin"|"dtterm"|"mlterm"|"jfbterm"|"konsole") ||
            ["con","ansi","rxvt","color","linux","vt100","xterm","screen"].iter().any(|word| term.contains(word)) || colorterm.is_some() {
            Format::Ansi16
        } else { Format::Empty }
    });
    *DEPTH
}
