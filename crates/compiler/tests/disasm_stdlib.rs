//! An exact code-unit round trip over the pinned CPython standard library.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use compiler::disasm::parse;
use compiler::{Options, compile_source, disassemble};
use frontend::ast::Mode;

fn stdlib() -> PathBuf {
    if let Some(dir) = env::var_os("X2_STDLIB") {
        return dir.into();
    }
    // The same pin and lookup as the VM build's frozen stdlib compilation.
    let pin = include_str!("../../../corpus/ORACLE").trim();
    let oracle = Command::new("uv").args(["python", "find", pin]).output().expect("locate the pinned CPython");
    assert!(oracle.status.success(), "{}", String::from_utf8_lossy(&oracle.stderr));
    let executable = String::from_utf8(oracle.stdout).expect("oracle path is UTF-8");
    let library = Command::new(executable.trim()).args([
        "-I",
        "-c",
        "import sys, sysconfig; assert sys.implementation.name == 'cpython' and '.'.join(map(str, sys.version_info[:3])) == sys.argv[1]; print(sysconfig.get_path('stdlib'))",
        pin,
    ]).output().expect("locate the pinned stdlib");
    assert!(library.status.success(), "{}", String::from_utf8_lossy(&library.stderr));
    PathBuf::from(String::from_utf8(library.stdout).expect("stdlib path is UTF-8").trim())
}

fn sources(root: &Path) -> Vec<PathBuf> {
    let mut directories = vec![root.to_path_buf()];
    let mut sources = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(&directory).unwrap_or_else(|error| panic!("{}: {error}", directory.display())) {
            let entry = entry.expect("read stdlib directory entry");
            let path = entry.path();
            let kind = entry.file_type().expect("read stdlib entry type");
            if kind.is_dir() {
                let name = entry.file_name();
                // Test suites contain deliberately invalid input. Installed packages and
                // system configuration are not part of the library's Python sources.
                if !matches!(name.to_str(), Some("test" | "tests" | "site-packages" | "__pycache__"))
                    && !name.to_string_lossy().starts_with("config-")
                {
                    directories.push(path);
                }
            } else if kind.is_file() && path.extension().is_some_and(|extension| extension == "py") {
                sources.push(path);
            }
        }
    }
    sources.sort_unstable();
    sources
}

#[test]
fn every_compiled_stdlib_unit_round_trips() {
    let root = stdlib();
    let files = sources(&root);
    assert!(!files.is_empty(), "no Python stdlib sources under {}", root.display());
    for path in files {
        let filename = path.to_str().expect("stdlib source path is UTF-8");
        let bytes = fs::read(&path).unwrap_or_else(|error| panic!("{filename}: {error}"));
        let source = frontend::lex::decode(&bytes).unwrap_or_else(|error| panic!("{filename}: {error}"));
        let (unit, _) = compile_source(&source, Mode::Module, filename, Options::default());
        let unit = unit.unwrap_or_else(|error| panic!("{filename}: {error}"));
        let listing = disassemble(&unit);
        let parsed = parse(&listing).unwrap_or_else(|error| panic!("{filename}: {error}"));
        // CodeUnit equality includes every child, recursively, and all metadata tables.
        assert_eq!(parsed, unit, "{filename}");
    }
}
