//! `cargo x asm <crate> <symbol-substring> [--target TRIPLE]`: release assembly of matching functions,
//! and the PLAN.md §2.7 D4 check that branch handlers never conditionally select the PC.

use std::fs;
use std::time::SystemTime;

use crate::process::{Failure, Warnings, cargo, root, run};

const USAGE: &str = "usage: cargo x asm <crate> <symbol-substring> [--target TRIPLE]";

/// Legacy mangling keeps symbols readable with the small demangler below.
const MANGLING: &str = "-Zunstable-options -Csymbol-mangling-version=legacy";

/// Arm64 conditional-select family: every form can write a register from a condition.
const ARM_SELECTS: &[&str] = &[
    "csel", "csinc", "csinv", "csneg", "cset", "csetm", "cinc", "cinv", "cneg",
];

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

    /// Registers holding the PC in threaded handlers: the first `rust-preserve-none` argument.
    const fn pc_registers(self) -> &'static [&'static str] {
        match self {
            Self::Arm64 => &["x20", "w20"],
            Self::Amd64 => &["%r12", "%r12d"],
        }
    }

    /// The instruction text without a trailing comment.
    fn strip_comment(self, line: &str) -> &str {
        let markers: &[&str] = match self {
            Self::Arm64 => &[";", "//"],
            Self::Amd64 => &["#"],
        };
        let end = markers
            .iter()
            .filter_map(|marker| line.find(marker))
            .min()
            .unwrap_or(line.len());
        line[..end].trim()
    }

    /// Whether `instruction` is a conditional select whose destination is the PC register.
    fn selects_pc(self, instruction: &str) -> bool {
        let code = self.strip_comment(instruction);
        let mut parts = code.splitn(2, char::is_whitespace);
        let mnemonic = parts.next().unwrap_or_default();
        let operands: Vec<&str> = parts
            .next()
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .collect();
        let (select, destination) = match self {
            Self::Arm64 => (ARM_SELECTS.contains(&mnemonic), operands.first()),
            Self::Amd64 => (mnemonic.starts_with("cmov"), operands.last()),
        };
        select && destination.is_some_and(|register| self.pc_registers().contains(register))
    }
}

/// D4 check: in the crate's functions whose symbols contain one of `handlers`, no conditional select writes the PC.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SelectCheck {
    /// Library crate to compile.
    pub krate: &'static str,
    /// Instruction set to compile for.
    pub isa: Isa,
    /// Case-insensitive symbol substrings naming the branch handlers.
    pub handlers: &'static [&'static str],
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

/// Runs a D4 check.
pub fn check_no_select(check: SelectCheck) -> Result<(), Failure> {
    let text = emit(check.krate, check.isa.target())?;
    let handlers: Vec<Function> = functions(&text)
        .into_iter()
        .filter(|function| {
            check
                .handlers
                .iter()
                .any(|handler| function.matches(handler))
        })
        .collect();
    if handlers.is_empty() {
        return Err(Failure::new(format!(
            "no function in `{}` matches the branch handlers {:?}; if the handler names changed, update the gate table",
            check.krate, check.handlers
        )));
    }
    let violations: Vec<String> = handlers
        .iter()
        .flat_map(|function| {
            function
                .instructions()
                .filter(|instruction| check.isa.selects_pc(instruction))
                .map(|instruction| format!("{}: {instruction}", function.name))
        })
        .collect();
    println!(
        "checked {} branch handlers ({:?}) for conditional selects of the PC register",
        handlers.len(),
        check.isa
    );
    if violations.is_empty() {
        Ok(())
    } else {
        Err(Failure::new(format!(
            "conditional select writes the PC register (PLAN.md §2.7 D4):\n  {}",
            violations.join("\n  ")
        )))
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
    fn detects_selects_of_the_pc() {
        assert!(Isa::Arm64.selects_pc("csel\tx20, x9, x20, eq"));
        assert!(!Isa::Arm64.selects_pc("csel\tx8, x9, x20, eq"));
        assert!(!Isa::Arm64.selects_pc("cmp\tx8, #1"));
        assert!(Isa::Amd64.selects_pc("cmovneq\t8(%rax,%rbx), %r12"));
        assert!(!Isa::Amd64.selects_pc("cmovneq\t%r12, %rax # comment"));
    }
}
