//! macOS: bind `x2`'s libSystem imports to the sub-libraries that define them (ADR 0212).
//!
//! Through the umbrella, every import is recorded as `libSystem/<symbol>` and dyld resolves it by
//! searching libSystem's export trie and then each of its ~39 re-exported libraries in turn
//! (`libsystem_kernel` is the 32nd), ≈1.3 ms of every launch. Linking the SDK's sub-library
//! stubs (`usr/lib/system/*.tbd`) as well records each import against the library that defines it
//! (`libsystem_kernel/_read`): one trie lookup. `-dead_strip_dylibs` keeps only the sub-libraries
//! something binds to; each unused dependent would cost dyld ≈6 µs.
//!
//! The sub-libraries are an implementation detail of libSystem: a macOS that moves a symbol to
//! another of them fails such a binary at launch. So a sub-library is linked only after a check
//! that the build host's own copy exports (itself or as a re-export) every symbol its SDK stub
//! lists, read from its export trie with `dyld_info -exports`; a library that fails the check
//! stays behind the umbrella. The check speaks for the build host only, so `X2_LIBSYSTEM_BINDING`
//! (`direct`, the default, or `umbrella`) lets distributed builds keep the umbrella binding:
//! `cargo x dist` and `cargo x pgo` pass `umbrella` unless the variable is set. Cross builds
//! (`TARGET` other than `HOST`) keep the umbrella: the host cannot check them.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The umbrella's stub, relative to the SDK.
const UMBRELLA: &str = "usr/lib/libSystem.B.tbd";

/// The stub keys that list symbols a library exports or re-exports.
const SYMBOL_KEYS: [&str; 3] = ["symbols", "weak-symbols", "thread-local-symbols"];

/// Prints the link arguments that bind `x2`'s libSystem imports directly, when they apply.
pub fn configure() {
    let stubs = direct_stubs();
    for stub in &stubs {
        println!("cargo:rustc-link-arg-bins={}", stub.display());
    }
    if !stubs.is_empty() {
        println!("cargo:rustc-link-arg-bins=-Wl,-dead_strip_dylibs");
    }
}

/// The sub-library stubs a macOS image links (with `-Wl,-dead_strip_dylibs`) so that its
/// libSystem imports bind directly; empty when they bind through the umbrella. The C
/// extension modules link them too (`crates/vm/build_cext.rs`).
pub fn direct_stubs() -> Vec<PathBuf> {
    println!("cargo:rerun-if-env-changed=X2_LIBSYSTEM_BINDING");
    println!("cargo:rerun-if-env-changed=SDKROOT");
    match env::var("X2_LIBSYSTEM_BINDING").as_deref() {
        Err(_) | Ok("" | "direct") => {}
        Ok("umbrella") => return Vec::new(),
        Ok(other) => panic!("X2_LIBSYSTEM_BINDING is `direct` or `umbrella`, not `{other}`"),
    }
    if env::var("TARGET").ok() != env::var("HOST").ok() {
        return Vec::new();
    }
    // The tbd target names the SDK lists symbols under; arm64 links against arm64e stubs where
    // a library lists no plain arm64 slice.
    let targets: &[&str] = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => &["arm64-macos", "arm64e-macos"],
        Ok("x86_64") => &["x86_64-macos"],
        _ => return Vec::new(),
    };
    let umbrella_binding = "libSystem imports bind through the umbrella";
    let (Some(sdk), Some(dyld_info)) = (sdk_path(), tool_path("dyld_info")) else {
        println!("cargo:warning=no macOS SDK or dyld_info (xcrun): {umbrella_binding}");
        return Vec::new();
    };
    let umbrella = sdk.join(UMBRELLA);
    println!("cargo:rerun-if-changed={}", umbrella.display());
    // An OS update can move symbols between sub-libraries: check again.
    let version = Path::new("/System/Library/CoreServices/SystemVersion.plist");
    if version.exists() {
        println!("cargo:rerun-if-changed={}", version.display());
    }
    let Some(text) = fs::read_to_string(&umbrella).ok().filter(|text| is_tbd_v4(text)) else {
        println!(
            "cargo:warning={} is missing or not a version 4 text stub: {umbrella_binding}",
            umbrella.display()
        );
        return Vec::new();
    };
    // (install name, stub, symbols the stub lists, what the host's library exports)
    let mut libraries = Vec::new();
    for install_name in exported(&text, "reexported-libraries", &["libraries"], targets) {
        let Some(stem) = install_name
            .strip_prefix("/usr/lib/system/")
            .and_then(|name| name.strip_suffix(".dylib"))
        else {
            continue;
        };
        let stub = sdk.join("usr/lib/system").join(format!("{stem}.tbd"));
        let Some(text) = fs::read_to_string(&stub).ok().filter(|text| is_tbd_v4(text)) else {
            continue;
        };
        let mut symbols = exported(&text, "exports", &SYMBOL_KEYS, targets);
        symbols.extend(exported(&text, "reexports", &SYMBOL_KEYS, targets));
        // `$ld$` names are linker directives, not symbols.
        symbols.retain(|symbol| !symbol.starts_with("$ld$"));
        let runtime = host_exports(&dyld_info, &install_name);
        libraries.push((install_name, stub, symbols, runtime));
    }
    // A symbol no library of the host exports is one an SDK newer than the host added: the
    // umbrella would not find it either, so it does not count against a library.
    let anywhere: HashSet<&str> = libraries
        .iter()
        .filter_map(|(_, _, _, runtime)| runtime.as_ref())
        .flatten()
        .map(String::as_str)
        .collect();
    let mut linked = Vec::new();
    for (install_name, stub, symbols, runtime) in &libraries {
        let Some(runtime) = runtime else {
            println!("cargo:warning=dyld_info cannot list {install_name}'s exports: its imports bind through the umbrella");
            continue;
        };
        let moved: Vec<&str> = symbols
            .iter()
            .map(String::as_str)
            .filter(|symbol| !runtime.contains(*symbol) && anywhere.contains(symbol))
            .collect();
        if moved.is_empty() {
            linked.push(stub.clone());
        } else {
            println!(
                "cargo:warning={install_name} on this host does not export {} of the symbols its SDK stub lists ({}): its imports bind through the umbrella",
                moved.len(),
                moved[..moved.len().min(4)].join(", ")
            );
        }
    }
    linked
}

/// The names in the host library `install_name`'s export trie, its own and re-exported
/// (`dyld_info -exports`, which reads libraries in the shared cache too); `None` if it cannot
/// list them.
fn host_exports(dyld_info: &Path, install_name: &str) -> Option<HashSet<String>> {
    let output = Command::new(dyld_info)
        .args(["-exports", install_name])
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let names: HashSet<String> = export_names(&String::from_utf8_lossy(&output.stdout))
        .map(str::to_owned)
        .collect();
    (!names.is_empty()).then_some(names)
}

/// The symbol names of a `dyld_info -exports` listing: `0x<offset>  <name>` and
/// `[re-export] <name> (<target> from <library>)` lines.
fn export_names(listing: &str) -> impl Iterator<Item = &str> {
    listing.lines().filter_map(|line| {
        let line = line.trim_start();
        let rest = line.strip_prefix("[re-export] ").or_else(|| {
            let (_, rest) = line.strip_prefix("0x")?.split_once(char::is_whitespace)?;
            Some(rest)
        })?;
        rest.split_whitespace().next()
    })
}

/// `xcrun -f <name>`, else `<name>` if it is on `PATH`.
fn tool_path(name: &str) -> Option<PathBuf> {
    let found = Command::new("xcrun")
        .args(["-f", name])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|path| PathBuf::from(path.trim()));
    found.or_else(|| {
        Command::new(name)
            .arg("-help")
            .output()
            .is_ok()
            .then(|| PathBuf::from(name))
    })
}

/// `SDKROOT`, else `xcrun --sdk macosx --show-sdk-path`.
fn sdk_path() -> Option<PathBuf> {
    if let Some(root) = env::var_os("SDKROOT").filter(|root| !root.is_empty()) {
        return Some(PathBuf::from(root));
    }
    let output = Command::new("xcrun")
        .args(["--sdk", "macosx", "--show-sdk-path"])
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let path = String::from_utf8(output.stdout).ok()?;
    Some(PathBuf::from(path.trim())).filter(|path| path.is_dir())
}

/// Whether `text` is a text-based stub in the YAML format (`tbd-version: 4`) that
/// [`exported`] reads.
fn is_tbd_v4(text: &str) -> bool {
    text.starts_with("--- !tapi-tbd")
        && text.lines().any(|line| {
            line.strip_prefix("tbd-version:").is_some_and(|version| version.trim() == "4")
        })
}

/// The entries of `keys` in the first document's top-level `section` (a list of
/// `- targets: [...]` blocks) whose targets include one of `targets`. Quotes are removed.
fn exported(text: &str, section: &str, keys: &[&str], targets: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    let mut current = "";
    let mut block_targets: Vec<String> = Vec::new();
    // A key whose bracketed list continues on the following lines, and its text so far.
    let mut pending: Option<(&str, String)> = None;
    for (number, line) in text.lines().enumerate() {
        if (number > 0 && line.starts_with("---")) || line.starts_with("...") {
            break;
        }
        if !line.starts_with(' ') && !line.starts_with('-') {
            current = line.split(':').next().unwrap_or("");
            pending = None;
            continue;
        }
        if current != section {
            continue;
        }
        let (key, mut value) = match pending.take() {
            Some((key, mut value)) => {
                value.push(' ');
                value.push_str(line.trim());
                (key, value)
            }
            None => {
                let entry = line.trim_start().trim_start_matches('-').trim_start();
                let Some((key, value)) = entry.split_once(':') else {
                    continue;
                };
                (key, value.trim().to_owned())
            }
        };
        if value.starts_with('[') && !value.ends_with(']') {
            pending = Some((key, value));
            continue;
        }
        value = value.trim_start_matches('[').trim_end_matches(']').to_owned();
        let items = value
            .split(',')
            .map(|item| item.trim().trim_matches('\'').to_owned())
            .filter(|item| !item.is_empty());
        if key == "targets" {
            block_targets = items.collect();
        } else if keys.contains(&key)
            && block_targets.iter().any(|target| targets.contains(&target.as_str()))
        {
            found.extend(items);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::{export_names, exported};

    #[test]
    fn export_names_read_own_and_reexported_symbols() {
        let listing = "/usr/lib/system/libsystem_c.dylib [arm64e]:
    -exports:
        offset      symbol
        0x6AAC7728  __CurrentRuneLocale
        [re-export] _memcpy (__platform_memmove from libsystem_platform)
        0x0002DD7C  _printf
";
        assert_eq!(
            export_names(listing).collect::<Vec<_>>(),
            ["__CurrentRuneLocale", "_memcpy", "_printf"]
        );
    }

    #[test]
    fn exported_reads_multiline_lists_for_matching_targets_only() {
        let stub = "--- !tapi-tbd
tbd-version:     4
targets:         [ x86_64-macos, arm64e-macos ]
install-name:    '/usr/lib/system/libsystem_demo.dylib'
exports:
  - targets:         [ x86_64-macos ]
    symbols:         [ '_stat$INODE64', _i386_only ]
  - targets:         [ x86_64-macos, arm64e-macos ]
    symbols:         [ _read, _write,
                       '_open$NOCANCEL' ]
    weak-symbols:    [ _weak ]
reexports:
  - targets:         [ arm64e-macos ]
    symbols:         [ _elsewhere ]
--- !tapi-tbd
exports:
  - targets:         [ arm64e-macos ]
    symbols:         [ _second_document ]
...
";
        assert_eq!(
            exported(stub, "exports", &["symbols", "weak-symbols"], &["arm64-macos", "arm64e-macos"]),
            ["_read", "_write", "_open$NOCANCEL", "_weak"]
        );
    }
}
