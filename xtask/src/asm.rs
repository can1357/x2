//! `cargo x asm <crate> <symbol-substring> [--target TRIPLE]`: release assembly of matching functions,
//! and the assembly checks gates assert (PLAN.md §2.7 D4, §2.3 G3/Phase 7), written as data:
//! instruction templates a gate table can tune without touching this code.

use std::fs;
use std::time::SystemTime;

use crate::process::{Failure, Warnings, cargo, root, run};

const USAGE: &str = "usage: cargo x asm <crate> <symbol-substring> [--target TRIPLE]";

/// Legacy mangling keeps symbols readable with the small demangler below.
const MANGLING: &str = "-Zunstable-options -Csymbol-mangling-version=legacy";

/// Instruction set whose assembly a check reads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Isa {
    /// `AArch64`, the primary target.
    Arm64,
    /// x86-64 (AT&T syntax, as rustc emits it).
    Amd64,
}

impl Isa {
    /// Target triple to cross-compile for, or `None` when the ISA is the host's.
    const fn target(self) -> Option<&'static str> {
        match self {
            Self::Arm64 if cfg!(target_arch = "aarch64") => None,
            Self::Arm64 => Some("aarch64-unknown-linux-gnu"),
            Self::Amd64 if cfg!(target_arch = "x86_64") => None,
            Self::Amd64 => Some("x86_64-unknown-linux-gnu"),
        }
    }

    /// The instruction as `mnemonic operands`: comment removed, whitespace runs collapsed to one space.
    fn normalize(self, line: &str) -> String {
        let markers: &[&str] = match self {
            Self::Arm64 => &[";", "//"],
            Self::Amd64 => &["#"],
        };
        let end = markers
            .iter()
            .filter_map(|marker| line.find(marker))
            .min()
            .unwrap_or(line.len());
        line[..end].split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// One instruction shape, matched against the normalized instruction (`mnemonic operands`,
/// comment removed, whitespace collapsed to single spaces). The template's first word is matched
/// against the mnemonic alone and the rest against the operands. `*` matches any text; `{name}`
/// matches one register-like token (ASCII letters, digits, `%`, `_`) and binds `name`, so a
/// later template of the same sequence must repeat that exact token. Everything else is literal.
pub type Template = &'static str;

/// What an assembly check asserts about each selected function.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rule {
    /// No instruction matches any of the templates.
    Forbid(&'static [Template]),
    /// Some instruction matches a template of `steps[0]`; each later step matches an instruction
    /// at most `window` instructions after the previous step's; and no instruction before the
    /// first step's matches a template of `not_before`.
    Require {
        /// Alternatives per step, in order.
        steps: &'static [&'static [Template]],
        /// Largest distance, in instructions, between consecutive steps.
        window: usize,
        /// Instructions that must not come before the sequence (for example a call to a cold path).
        not_before: &'static [Template],
    },
}

/// An assertion over the release assembly of selected functions of one library crate.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AsmCheck {
    /// What the check enforces, for messages.
    pub what: &'static str,
    /// Library crate under `crates/` to compile.
    pub krate: &'static str,
    /// Instruction set to compile for.
    pub isa: Isa,
    /// A function is selected when its demangled name ends with one of these; each must select one.
    pub functions: &'static [&'static str],
    /// The assertion applied to every selected function.
    pub rule: Rule,
}

/// One function's assembly.
#[derive(Debug)]
struct Function {
    symbol: String,
    name: String,
    body: Vec<String>,
}

impl Function {
    /// Whether the demangled name or raw symbol contains `pattern`, ignoring ASCII case.
    fn matches(&self, pattern: &str) -> bool {
        let pattern = pattern.to_ascii_lowercase();
        self.name.to_ascii_lowercase().contains(&pattern)
            || self.symbol.to_ascii_lowercase().contains(&pattern)
    }

    /// Body lines that are instructions rather than labels.
    fn instructions(&self) -> impl Iterator<Item = &str> {
        self.body
            .iter()
            .map(String::as_str)
            .filter(|line| !line.ends_with(':'))
    }
}

/// `cargo x asm`.
pub fn run_command(args: &[String]) -> Result<(), Failure> {
    let (krate, pattern, target) = match args {
        [krate, pattern] => (krate, pattern, None),
        [krate, pattern, flag, triple] if flag == "--target" => {
            (krate, pattern, Some(triple.as_str()))
        }
        [krate, pattern, flag] if flag.starts_with("--target=") => {
            (krate, pattern, flag.strip_prefix("--target="))
        }
        _ => return Err(Failure::new(USAGE)),
    };
    let text = emit(krate, target)?;
    let found: Vec<Function> = functions(&text)
        .into_iter()
        .filter(|function| function.matches(pattern))
        .collect();
    if found.is_empty() {
        return Err(Failure::new(format!(
            "no function in `{krate}` has a symbol containing `{pattern}`"
        )));
    }
    for function in &found {
        println!(
            "== {}  [{}]  {} instructions",
            function.name,
            function.symbol,
            function.instructions().count()
        );
        for line in &function.body {
            if line.ends_with(':') {
                println!("{line}");
            } else {
                println!("    {line}");
            }
        }
        println!();
    }
    Ok(())
}

/// Compiles the crate for the check's ISA and applies its rule to every selected function.
pub fn check(check: AsmCheck) -> Result<(), Failure> {
    let text = emit(check.krate, check.isa.target())?;
    let all = functions(&text);
    let unmatched: Vec<&str> = check
        .functions
        .iter()
        .copied()
        .filter(|selector| !all.iter().any(|function| function.name.ends_with(selector)))
        .collect();
    if !unmatched.is_empty() {
        return Err(Failure::new(format!(
            "{} ({:?}): no function in `{}` is named …{}; if handlers were renamed, update the gate table",
            check.what,
            check.isa,
            check.krate,
            unmatched.join(", …")
        )));
    }
    let selected: Vec<&Function> = all
        .iter()
        .filter(|function| {
            check
                .functions
                .iter()
                .any(|selector| function.name.ends_with(selector))
        })
        .collect();
    let problems: Vec<String> = selected
        .iter()
        .filter_map(|function| {
            let code: Vec<String> = function
                .instructions()
                .map(|line| check.isa.normalize(line))
                .collect();
            apply(check.rule, &code)
                .err()
                .map(|problem| format!("{}: {problem}", function.name))
        })
        .collect();
    println!(
        "{} ({:?}): checked {} functions",
        check.what,
        check.isa,
        selected.len()
    );
    if problems.is_empty() {
        Ok(())
    } else {
        Err(Failure::new(format!(
            "{} ({:?}):\n  {}",
            check.what,
            check.isa,
            problems.join("\n  ")
        )))
    }
}

/// Applies `rule` to one function's normalized instructions.
fn apply(rule: Rule, code: &[String]) -> Result<(), String> {
    match rule {
        Rule::Forbid(templates) => {
            let hits: Vec<&str> = code
                .iter()
                .filter(|line| {
                    templates
                        .iter()
                        .any(|template| matches(template, line, &mut Vec::new()))
                })
                .map(String::as_str)
                .collect();
            if hits.is_empty() {
                Ok(())
            } else {
                Err(format!("forbidden instruction `{}`", hits.join("`, `")))
            }
        }
        Rule::Require {
            steps,
            window,
            not_before,
        } => {
            let start = (0..code.len())
                .find(|&at| sequence_at(code, steps, window, at))
                .ok_or_else(|| {
                    format!("no instruction sequence matching {steps:?} (window {window})")
                })?;
            match code[..start].iter().find(|line| {
                not_before
                    .iter()
                    .any(|template| matches(template, line, &mut Vec::new()))
            }) {
                Some(line) => Err(format!("`{line}` comes before the required sequence")),
                None => Ok(()),
            }
        }
    }
}

/// Whether `steps` match starting with instruction `at`.
fn sequence_at(code: &[String], steps: &[&[Template]], window: usize, at: usize) -> bool {
    let Some((first, rest)) = steps.split_first() else {
        return true;
    };
    first.iter().any(|template| {
        let mut bound = Vec::new();
        matches(template, &code[at], &mut bound) && continues(code, rest, window, at, &bound)
    })
}

/// Whether the remaining `steps` match within `window` instructions after `previous`, honouring `bound`.
fn continues(
    code: &[String],
    steps: &[&[Template]],
    window: usize,
    previous: usize,
    bound: &Bindings,
) -> bool {
    let Some((step, rest)) = steps.split_first() else {
        return true;
    };
    let last = previous
        .saturating_add(window)
        .min(code.len().saturating_sub(1));
    (previous + 1..=last).any(|at| {
        step.iter().any(|template| {
            let mut extended = bound.clone();
            matches(template, &code[at], &mut extended)
                && continues(code, rest, window, at, &extended)
        })
    })
}

/// Template variable bindings: `(name, token)`.
type Bindings = Vec<(String, String)>;

/// Whether `text` matches `template`; on success `bound` holds the new bindings, on failure it is unchanged.
///
/// The mnemonic (up to the first space) and the operands are matched separately, so `cs*`
/// stands for a mnemonic family and can never reach into the operands.
fn matches(template: &str, text: &str, bound: &mut Bindings) -> bool {
    let (template_mnemonic, template_operands) = template.split_once(' ').unwrap_or((template, ""));
    let (mnemonic, operands) = text.split_once(' ').unwrap_or((text, ""));
    let before = bound.len();
    if glob(template_mnemonic.as_bytes(), mnemonic.as_bytes(), bound)
        && glob(template_operands.as_bytes(), operands.as_bytes(), bound)
    {
        return true;
    }
    bound.truncate(before);
    false
}

fn glob(template: &[u8], text: &[u8], bound: &mut Bindings) -> bool {
    match template.first() {
        None => text.is_empty(),
        Some(b'*') => (0..=text.len()).any(|skip| glob(&template[1..], &text[skip..], bound)),
        Some(b'{') if template.contains(&b'}') => {
            let close = template
                .iter()
                .position(|&byte| byte == b'}')
                .unwrap_or_default();
            let name = String::from_utf8_lossy(&template[1..close]).into_owned();
            let rest = &template[close + 1..];
            let len = text
                .iter()
                .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'%' | b'_'))
                .count();
            if len == 0 {
                return false;
            }
            let token = String::from_utf8_lossy(&text[..len]).into_owned();
            if let Some((_, value)) = bound.iter().find(|(bound_name, _)| *bound_name == name) {
                return *value == token && glob(rest, &text[len..], bound);
            }
            bound.push((name, token));
            if glob(rest, &text[len..], bound) {
                true
            } else {
                bound.pop();
                false
            }
        }
        Some(&byte) => text.first() == Some(&byte) && glob(&template[1..], &text[1..], bound),
    }
}

/// Compiles library crate `krate` in release with assembly output and returns the `.s` text.
fn emit(krate: &str, target: Option<&str>) -> Result<String, Failure> {
    if !root()
        .join("crates")
        .join(krate)
        .join("src/lib.rs")
        .is_file()
    {
        return Err(Failure::new(format!(
            "`{krate}` is not a library crate under crates/ (asm reads src/lib.rs crates)"
        )));
    }
    let target_dir = root().join("target/asm");
    let mut args = vec!["rustc", "--release", "-p", krate, "--lib"];
    if let Some(triple) = target {
        args.extend(["--target", triple]);
    }
    args.extend(["--", "--emit=asm,link"]);
    let mut cmd = cargo(&args, Warnings::Allow);
    cmd.env("CARGO_TARGET_DIR", &target_dir)
        .env("RUSTFLAGS", MANGLING);
    run(&mut cmd)?;
    let deps = target
        .map_or_else(|| target_dir.clone(), |triple| target_dir.join(triple))
        .join("release/deps");
    let prefix = format!("{}-", krate.replace('-', "_"));
    let entries = fs::read_dir(&deps)
        .map_err(|err| Failure::new(format!("cannot read {}: {err}", deps.display())))?;
    let newest = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "s")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(&prefix))
        })
        .max_by_key(|path| {
            fs::metadata(path)
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        })
        .ok_or_else(|| Failure::new(format!("no {prefix}*.s in {}", deps.display())))?;
    fs::read_to_string(&newest)
        .map_err(|err| Failure::new(format!("cannot read {}: {err}", newest.display())))
}

/// Whether a section directive switches into (`Some(true)`) or out of (`Some(false)`) executable code.
fn section_kind(directive: &str) -> Option<bool> {
    let mut words = directive.split_whitespace();
    match words.next()? {
        ".text" => Some(true),
        ".section" => {
            let name = words.next().unwrap_or_default();
            Some(name.starts_with("__TEXT,__text") || name.starts_with(".text"))
        }
        ".data" | ".bss" | ".const" | ".const_data" | ".rodata" | ".cstring" | ".literal4"
        | ".literal8" | ".literal16" => Some(false),
        _ => None,
    }
}

/// Every function in an assembly file: a global label in a code section up to `.cfi_endproc` or the next one.
///
/// LLVM may follow a label with a comment (`name: ; @name`), so a label is the line's first word ending in `:`.
fn functions(text: &str) -> Vec<Function> {
    let macho = text.contains("__TEXT,__text");
    let mut found = Vec::new();
    let mut current: Option<Function> = None;
    let mut in_code = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(code) = section_kind(trimmed) {
            in_code = code;
            continue;
        }
        let first = trimmed.split_whitespace().next().unwrap_or_default();
        let label = first.strip_suffix(':');
        let local = label
            .is_some_and(|name| name.starts_with('.') || (macho && name.starts_with(['L', 'l'])));
        if let Some(symbol) = label
            && !local
            && !line.starts_with(char::is_whitespace)
        {
            found.extend(current.take());
            if in_code {
                current = Some(Function {
                    symbol: symbol.to_owned(),
                    name: demangle(symbol),
                    body: Vec::new(),
                });
            }
            continue;
        }
        let Some(function) = current.as_mut() else {
            continue;
        };
        if trimmed == ".cfi_endproc" {
            found.extend(current.take());
        } else if label.is_some() {
            function.body.push(first.to_owned());
        } else if !(trimmed.is_empty()
            || trimmed.starts_with(['.', ';', '#'])
            || trimmed.starts_with("//"))
        {
            function.body.push(trimmed.to_owned());
        }
    }
    found.extend(current);
    found
}

/// Readable form of a legacy-mangled Rust symbol (`_ZN…E`, with Mach-O's extra `_`); other symbols unchanged.
fn demangle(symbol: &str) -> String {
    let Some(mut rest) = symbol
        .strip_prefix("__ZN")
        .or_else(|| symbol.strip_prefix("_ZN"))
    else {
        return symbol.to_owned();
    };
    let mut parts = Vec::new();
    while !rest.starts_with('E') {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let Some(len) = rest
            .get(..digits)
            .and_then(|text| text.parse::<usize>().ok())
        else {
            return symbol.to_owned();
        };
        let Some(part) = rest.get(digits..digits + len) else {
            return symbol.to_owned();
        };
        parts.push(part);
        rest = &rest[digits + len..];
    }
    if parts.last().is_some_and(|last| {
        last.len() == 17
            && last.starts_with('h')
            && last[1..].bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        parts.pop();
    }
    parts
        .into_iter()
        .map(unescape)
        .collect::<Vec<_>>()
        .join("::")
}

/// Undoes legacy mangling's escapes (`$LT$`, `$u20$`, `..`, …) in one path segment.
fn unescape(part: &str) -> String {
    // A segment that would start with `$` is mangled with a leading `_`.
    let mut text = part
        .strip_prefix('_')
        .filter(|rest| rest.starts_with('$'))
        .unwrap_or(part);
    let mut out = String::new();
    while !text.is_empty() {
        if let Some(rest) = text.strip_prefix("..") {
            out.push_str("::");
            text = rest;
        } else if let Some((code, rest)) =
            text.strip_prefix('$').and_then(|tail| tail.split_once('$'))
        {
            if let Some(ch) = escape(code) {
                out.push(ch);
            } else {
                out.push('$');
                out.push_str(code);
                out.push('$');
            }
            text = rest;
        } else {
            let ch = text.chars().next().unwrap_or_default();
            out.push(ch);
            text = &text[ch.len_utf8()..];
        }
    }
    out
}

/// The character a legacy escape code stands for.
fn escape(code: &str) -> Option<char> {
    match code {
        "SP" => Some('@'),
        "BP" => Some('*'),
        "RF" => Some('&'),
        "LT" => Some('<'),
        "GT" => Some('>'),
        "LP" => Some('('),
        "RP" => Some(')'),
        "C" => Some(','),
        _ => code
            .strip_prefix('u')
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .and_then(char::from_u32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MACHO: &str = "\t.section\t__TEXT,__text,regular,pure_instructions
\t.globl\t__ZN2vm8threaded7br_true17h0123456789abcdefE
\t.p2align\t2
__ZN2vm8threaded7br_true17h0123456789abcdefE:
\t.cfi_startproc
\tldr\tx8, [x21]
\tcmp\tx8, #1
\tcsel\tx20, x9, x20, eq
LBB0_1:
\tbr\tx10 ; tail call
\t.cfi_endproc
\t.section\t__TEXT,__const
__ZN2vm5TABLE17h3333333333333333E:
\t.quad\t0
";

    #[test]
    fn demangles_legacy_symbols() {
        assert_eq!(
            demangle("_ZN2vm3ops6op_add17h0123456789abcdefE"),
            "vm::ops::op_add"
        );
        assert_eq!(
            demangle(
                "__ZN4core3ptr42drop_in_place$LT$alloc..string..String$GT$17h1111111111111111E"
            ),
            "core::ptr::drop_in_place<alloc::string::String>"
        );
        assert_eq!(
            demangle(
                "_ZN47_$LT$vm..Thread$u20$as$u20$core..fmt..Debug$GT$3fmt17h2222222222222222E"
            ),
            "<vm::Thread as core::fmt::Debug>::fmt"
        );
        assert_eq!(demangle("_x2_entry"), "_x2_entry");
    }

    #[test]
    fn finds_code_functions_only() {
        let found = functions(MACHO);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "vm::threaded::br_true");
        assert!(found[0].matches("BR_TRUE"));
        assert_eq!(found[0].instructions().count(), 4);
    }

    #[test]
    fn forbids_selects_of_the_pc() {
        const PC: Rule = Rule::Forbid(&["cs* x20, *", "cs* w20, *", "cmov* *, %r12"]);
        let code = |lines: &[&str]| -> Vec<String> {
            lines
                .iter()
                .map(|line| Isa::Arm64.normalize(line))
                .collect()
        };
        assert!(apply(PC, &code(&["csel\tx20, x9, x20, eq"])).is_err());
        assert!(apply(PC, &code(&["csel\tx8, x9, x20, eq", "cmp\tx8, #1 ; x20"])).is_ok());
        assert!(apply(PC, &code(&["csel\tx8, x20, x9, eq", "cset\tw8, eq"])).is_ok());
        assert!(apply(PC, &code(&["cset\tx20, eq"])).is_err());
        assert!(apply(PC, &[Isa::Amd64.normalize("cmovneq\t8(%rax,%rbx), %r12")]).is_err());
        assert!(apply(PC, &[Isa::Amd64.normalize("cmovneq\t%r12, %rax # comment")]).is_ok());
    }

    #[test]
    fn requires_an_inline_barrier_test() {
        const BARRIER: Rule = Rule::Require {
            steps: &[&["ldrb {r}, *"], &["tbnz {r}, #0, *", "tbz {r}, #0, *"]],
            window: 3,
            not_before: &["bl *remember*"],
        };
        let code = |lines: &[&str]| -> Vec<String> {
            lines
                .iter()
                .map(|line| Isa::Arm64.normalize(line))
                .collect()
        };
        let inline = code(&[
            "str\tx1, [x0, #16]",
            "ldrb\tw8, [x0, #8]",
            "add x9, x9, #1",
            "tbnz\tw8, #0, LBB3_2",
        ]);
        assert!(apply(BARRIER, &inline).is_ok());
        let other_register = code(&["ldrb\tw8, [x0, #8]", "tbnz\tw9, #0, LBB3_2"]);
        assert!(apply(BARRIER, &other_register).is_err());
        let other_bit = code(&["ldrb\tw8, [x0, #8]", "tbnz\tw8, #1, LBB3_2"]);
        assert!(apply(BARRIER, &other_bit).is_err());
        let too_far = code(&["ldrb\tw8, [x0]", "nop", "nop", "nop", "tbz\tw8, #0, LBB3_2"]);
        assert!(apply(BARRIER, &too_far).is_err());
        let called_first = code(&[
            "bl\t__ZN2gc4heap4Heap8remember17h0123456789abcdefE",
            "ldrb\tw8, [x0]",
            "tbz\tw8, #0, L1",
        ]);
        assert!(apply(BARRIER, &called_first).is_err());
    }
}
