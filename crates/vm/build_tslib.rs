//! Builds the embedded JavaScript library with the same compiler as a user module.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// Compiles every library source and writes a sorted specifier-to-blob table for the VM loader.
pub fn build(root: &Path, out: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let library = root.join("lib/ts");
    let mut modules = Vec::new();
    for package in ["node", "internal"] {
        let package_dir = library.join(package);
        let mut pending = vec![package_dir.clone()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|ext| ext == "ts") {
                    let relative = path.strip_prefix(&package_dir)?.with_extension("");
                    let suffix = relative.to_str().ok_or("library path is not UTF-8")?;
                    modules.push((format!("{package}:{suffix}"), path));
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
        let unit = ts::compile_module(&source, name)
            .map_err(|error| format!("{}:{}:{}: {}", path.display(), error.line, error.column, error.message))?;
        let file = format!("tslib-{index}.x2c");
        fs::write(out.join(&file), compiler::cache::encode(&unit))?;
        writeln!(table, "    ({name:?}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/\", {file:?}))),")?;
    }
    table.push_str("]\n");
    fs::write(out.join("tslib.rs"), table)?;
    Ok(())
}
