//! Start-up code first and contiguous in `x2`'s text (ADR 0212).
//!
//! `startup-order/<target>.txt` lists the functions a start-up run executes, then those a
//! process's first trace compiles add, in first-entry order (`tools/startup_order/generate.py`).
//! Given to the linker (`-order_file` for ld64 and mold's Mach-O linker on macOS), it packs them
//! into ≈260 16 KiB pages instead of spreading them over the text section; every first touch of
//! a code page is a page fault (≈0.8 µs on macOS).
//!
//! Names the binary no longer defines are ignored by the linker, so a stale list places fewer
//! functions and never fails a link.
//!
//! On Linux the linker decides the form. The build script asks rustc for the target's link
//! command (`--print link-args` on an empty program, with this build's flags), so it sees the
//! linker rustc picks itself (its own `rust-lld` by default on x86-64) as well as `-Clinker`,
//! `-fuse-ld=` and `-B` choices, and runs that driver with `-Wl,--version`:
//!
//! - LLD: `--symbol-ordering-file`.
//! - GNU ld 2.43 and later: `--section-ordering-file` with a script fragment that places each
//!   function's own section (`.text.<symbol>`: rustc and the `cc` crate compile with function
//!   sections) first in `.text`.
//! - mold and others order nothing: a Cargo warning says so.

use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

/// Prints the link arguments that order start-up functions, when a list exists for the target.
pub fn configure(manifest: &Path, out: &Path) {
    let target = env::var("TARGET").expect("cargo sets TARGET");
    let relative = format!("startup-order/{target}.txt");
    println!("cargo:rerun-if-changed={relative}");
    let Ok(text) = fs::read_to_string(manifest.join(&relative)) else {
        return;
    };
    let names = symbol_names(&text);
    if names.is_empty() {
        return;
    }
    let list = out.join("startup.order");
    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => {
            fs::write(&list, lines(&names)).expect("write the start-up order list");
            println!("cargo:rustc-link-arg-bins=-Wl,-order_file,{}", list.display());
        }
        // A cross build's link command cannot be probed on this host.
        Ok("linux") if env::var("HOST").is_ok_and(|host| host != target) => {}
        Ok("linux") => match linux_linker(&target, out) {
            Linker::Lld => {
                fs::write(&list, lines(&names)).expect("write the start-up order list");
                println!("cargo:rustc-link-arg-bins=-Wl,--symbol-ordering-file={}", list.display());
                println!("cargo:rustc-link-arg-bins=-Wl,--no-warn-symbol-ordering");
            }
            Linker::GnuLdOrdering => {
                fs::write(&list, section_ordering(&names)).expect("write the start-up order list");
                println!("cargo:rustc-link-arg-bins=-Wl,--section-ordering-file,{}", list.display());
            }
            Linker::Other(version) => println!(
                "cargo:warning=start-up code is not ordered (ADR 0212): the linker ({version}) takes no symbol or section order; LLD and GNU ld 2.43+ do"
            ),
        },
        _ => {}
    }
}

/// The list's symbol names, without comments and blank lines.
fn symbol_names(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect()
}

/// `names`, one per line.
fn lines(names: &[&str]) -> String {
    names.iter().flat_map(|name| [*name, "\n"]).collect()
}

/// A GNU ld `--section-ordering-file`: each function's `.text.<name>` section, in order, first
/// in `.text`. Names with characters a linker-script pattern would read as syntax or wildcards
/// are left out.
fn section_ordering(names: &[&str]) -> String {
    let mut script = String::from(".text : {\n");
    for name in names {
        if name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_.$".contains(&byte)) {
            script.push_str("  *(.text.");
            script.push_str(name);
            script.push_str(")\n");
        }
    }
    script.push_str("}\n");
    script
}

/// The linker a Linux link of this target runs, as far as ordering goes.
enum Linker {
    /// LLD, rustc's own `rust-lld` included.
    Lld,
    /// GNU ld with `--section-ordering-file` (binutils 2.43 and later).
    GnuLdOrdering,
    /// Anything else, with the first line of its `--version` (or why it is unknown).
    Other(String),
}

/// Runs the link command rustc builds for an empty program of `target` with this build's
/// `RUSTFLAGS`, up to its linker-selecting arguments, with `-Wl,--version` (and `-Wl,--help`
/// for GNU ld's options).
fn linux_linker(target: &str, out: &Path) -> Linker {
    println!("cargo:rerun-if-env-changed=RUSTC_LINKER");
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    let probe = out.join("linker-probe");
    let source = out.join("linker-probe.rs");
    fs::write(&source, "fn main() {}\n").expect("write the linker probe");
    let mut command = Command::new(&rustc);
    command
        .args(["--crate-name", "linker_probe", "--crate-type", "bin", "--edition", "2021"])
        .args(["--target", target, "--print", "link-args", "-o"])
        .arg(&probe)
        .arg(&source)
        .args(flags.split('\x1f').filter(|flag| !flag.is_empty()));
    if let Ok(linker) = env::var("RUSTC_LINKER") {
        command.arg(format!("-Clinker={linker}"));
    }
    let Ok(output) = command.output() else {
        return Linker::Other(format!("{rustc} did not run"));
    };
    let printed = String::from_utf8_lossy(&output.stdout);
    let Some(line) = printed.lines().find(|line| line.contains("\"-o\"")) else {
        return Linker::Other("rustc printed no link command".to_owned());
    };
    let (environment, arguments) = link_command(line);
    let Some((driver, rest)) = arguments.split_first() else {
        return Linker::Other("rustc printed no link command".to_owned());
    };
    let chooser: Vec<&String> = rest
        .iter()
        .filter(|argument| LINKER_CHOICE.iter().any(|prefix| argument.starts_with(prefix)))
        .collect();
    let ask = |question: &str| {
        Command::new(driver)
            .envs(environment.iter().map(|(name, value)| (name, value)))
            .args(&chooser)
            .arg(question)
            .output()
            .map(|output| {
                let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                text.push_str(&String::from_utf8_lossy(&output.stderr));
                text
            })
            .unwrap_or_default()
    };
    let version = ask("-Wl,--version");
    if version.contains("LLD") {
        Linker::Lld
    } else if version.contains("GNU ld") && ask("-Wl,--help").contains("--section-ordering-file") {
        Linker::GnuLdOrdering
    } else {
        let first = version
            .lines()
            .find(|line| line.contains("ld") || line.contains("mold"))
            .unwrap_or("unknown")
            .trim()
            .to_owned();
        Linker::Other(format!("{driver}: {first}"))
    }
}

/// Prefixes of the link arguments that pick the linker a compiler driver runs.
const LINKER_CHOICE: [&str; 3] = ["-fuse-ld=", "--ld-path=", "-B"];

/// Splits a link command as `rustc --print link-args` prints it (`NAME="value" … "driver" "arg"
/// …`, values escaped as Rust string literals) into its environment and its argument vector.
fn link_command(line: &str) -> (Vec<(String, String)>, Vec<String>) {
    let mut environment = Vec::new();
    let mut arguments = Vec::new();
    let mut rest = line.trim_start();
    while !rest.is_empty() {
        let (name, quoted) = match rest.find('"') {
            Some(0) => (None, rest),
            Some(at) if rest[..at].ends_with('=') && !rest[..at].contains(' ') => {
                (Some(rest[..at - 1].to_owned()), &rest[at..])
            }
            _ => break,
        };
        let Some((value, after)) = unquote(quoted) else {
            break;
        };
        match name {
            Some(name) => environment.push((name, value)),
            None => arguments.push(value),
        }
        rest = after.trim_start();
    }
    (environment, arguments)
}

/// The string literal at the start of `text` (which starts with `"`), unescaped, and what
/// follows it.
fn unquote(text: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut characters = text.char_indices().skip(1);
    while let Some((at, character)) = characters.next() {
        match character {
            '"' => return Some((value, &text[at + 1..])),
            '\\' => match characters.next()?.1 {
                'n' => value.push('\n'),
                't' => value.push('\t'),
                other => value.push(other),
            },
            other => value.push(other),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{link_command, section_ordering, symbol_names};

    #[test]
    fn symbol_names_drop_comments_and_blank_lines() {
        assert_eq!(symbol_names("# header\n_main\n\n  _start  \n"), ["_main", "_start"]);
    }

    #[test]
    fn section_ordering_skips_names_that_are_not_plain_patterns() {
        assert_eq!(
            section_ordering(&["main", "_RNvCs1_2x24main", "a*b", "_ZN3foo$LT$T$GT$3bar17h0E"]),
            ".text : {\n  *(.text.main)\n  *(.text._RNvCs1_2x24main)\n  *(.text._ZN3foo$LT$T$GT$3bar17h0E)\n}\n"
        );
    }

    #[test]
    fn link_command_splits_environment_and_arguments() {
        let line = r#"LC_ALL="C" PATH="/sysroot/bin:/usr/bin" "cc" "-m64" "/tmp/a b.o" "-B/sysroot/gcc-ld" "-fuse-ld=lld" "-Wl,--quote=\"x\"" "-o" "probe""#;
        let (environment, arguments) = link_command(line);
        assert_eq!(
            environment,
            [("LC_ALL".to_owned(), "C".to_owned()), ("PATH".to_owned(), "/sysroot/bin:/usr/bin".to_owned())]
        );
        assert_eq!(
            arguments,
            ["cc", "-m64", "/tmp/a b.o", "-B/sysroot/gcc-ld", "-fuse-ld=lld", "-Wl,--quote=\"x\"", "-o", "probe"]
        );
    }
}
