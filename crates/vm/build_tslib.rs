//! Builds the embedded JavaScript library with the same compiler as a user module.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// Compiles every library source and writes a sorted specifier-to-blob table for the VM loader.
pub fn build(root: &Path, out: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let frontend = root.join("crates/ts");
    println!("cargo:rerun-if-changed={}", frontend.display());
    let mut sources = vec![frontend.join("Cargo.toml")];
    let mut pending = vec![frontend.join("src")];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            } else {
                sources.push(entry.path());
            }
        }
    }
    sources.sort_unstable();
    let mut hashes = Vec::with_capacity(sources.len() * 16);
    for path in sources {
        let relative = path.strip_prefix(&frontend)?;
        hashes.extend_from_slice(&compiler::cache::fnv1a64(relative.as_os_str().as_encoded_bytes()).to_le_bytes());
        hashes.extend_from_slice(&compiler::cache::fnv1a64(&fs::read(path)?).to_le_bytes());
    }
    fs::write(
        out.join("ts-codegen.hash"),
        compiler::cache::fnv1a64(&hashes).to_le_bytes(),
    )?;

    let library = root.join("lib/ts");
    let mut modules = Vec::new();
    for package in ["bun", "internal", "node"] {
        let package_dir = library.join(package);
        if !package_dir.is_dir() {
            continue;
        }
        let mut pending = vec![package_dir.clone()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|ext| ext == "ts") {
                    // Registry keys join components with `/` on every host.
                    let relative = path.strip_prefix(&package_dir)?.with_extension("");
                    let components = relative
                        .iter()
                        .map(|component| component.to_str().ok_or("library path is not UTF-8"))
                        .collect::<Result<Vec<_>, _>>()?;
                    modules.push((format!("{package}:{}", components.join("/")), path));
                }
            }
        }
    }
    modules.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    write_table(out, &modules)
}

fn write_table(out: &Path, modules: &[(String, PathBuf)]) -> Result<(), Box<dyn std::error::Error>> {
    let mut table = String::from("&[\n");
    for (index, (name, path)) in modules.iter().enumerate() {
        let source = fs::read_to_string(path)?;
        let unit = ts::compile_module(&source, name, &ts::JsxOptions::default())
            .map_err(|error| format!("{}:{}:{}: {}", path.display(), error.line, error.column, error.message))?;
        let file = format!("tslib-{index}.x2c");
        let bytes = compiler::cache::encode(&unit);
        // Verify the exact bytes the runtime loads from the executable: release builds of
        // `ts::compile_module` leave the verifier to the code that persists their units.
        compiler::cache::decode(&bytes).map_err(|error| format!("{}: {error}", path.display()))?;
        fs::write(out.join(&file), bytes)?;
        writeln!(table, "    ({name:?}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/\", {file:?}))),")?;
    }
    table.push_str("]\n");
    fs::write(out.join("tslib.rs"), table)?;
    Ok(())
}
