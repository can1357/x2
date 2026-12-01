//! `site`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.5; ADR 0217).
//!
//! The source's imports (the lazy ones stay lazy), its functions and `StartupState` are the
//! members file `site_/members.py`; `PREFIXES`, `ENABLE_USER_SITE`, `USER_SITE`, `USER_BASE`
//! and the two module-level calls (`main()` unless `-S`, `_script()` when run as `__main__`)
//! run in Rust. `main()` and the steps it takes stay the source's Python: `sitecustomize`
//! and `usercustomize` are imported, `.pth` files read and `sys.path` changed exactly as the
//! source does (the start-up heap image reads the results afterwards).

use objects::{PyResult, list, string};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, call, import, lookup, members, reserve};

/// The `site` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "site",
    doc: Some("Append module search paths for third-party packages to sys.path.\n\n****************************************************************\n* This module is automatically imported during initialization. *\n****************************************************************\n\nThis will append site-specific paths to the module search path.  On\nUnix (including Mac OSX), it starts with sys.prefix and\nsys.exec_prefix (if different) and appends\nlib/python<version>/site-packages.\nOn other platforms (such as Windows), it tries each of the\nprefixes directly, as well as with lib/site-packages appended.  The\nresulting directories, if they exist, are appended to sys.path, and\nalso inspected for path configuration files.\n\nIf a file named \"pyvenv.cfg\" exists one directory above sys.executable,\nsys.prefix and sys.exec_prefix are set to that directory and\nit is also checked for site-packages (sys.base_prefix and\nsys.base_exec_prefix will always be the \"real\" prefixes of the Python\ninstallation). If \"pyvenv.cfg\" (a bootstrap configuration file) contains\nthe key \"include-system-site-packages\" set to \"true\" (case-insensitive),\nthe system-level prefixes will still also be searched for site-packages;\notherwise they won't.\n\nTwo kinds of configuration files are processed in each site-packages\ndirectory:\n\n- <name>.pth files extend sys.path with additional directories (one per\n  line).  Lines starting with \"import\" are deprecated (see PEP 829).\n\n- <name>.start files specify startup entry points using the pkg.mod:callable\n  syntax.  These are resolved via pkgutil.resolve_name() and called with no\n  arguments.\n\nWhen called from main(), all .pth path extensions are applied before any\n.start entry points are executed, ensuring that paths are available before\nstartup code runs.\n\nSee the documentation for the site module for full details:\nhttps://docs.python.org/3/library/site.html\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// The names the source binds before its functions, in its order: the imports and the
/// module-level variables.
const HEAD: [&str; 15] = [
    "sys",
    "os",
    "builtins",
    "_sitebuiltins",
    "io",
    "stat",
    "errno",
    "locale",
    "pkgutil",
    "traceback",
    "warnings",
    "PREFIXES",
    "ENABLE_USER_SITE",
    "USER_SITE",
    "USER_BASE",
];

/// Builds `site` in `target` and runs its start-up work.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    // The imports are the members' first statements; the assignments after them bind their
    // reserved places now.
    reserve(vm, namespace, &HEAD)?;
    let sys = import(vm, "sys")?;
    // PREFIXES = [sys.prefix, sys.exec_prefix]
    let prefix = attr(vm, sys, "prefix")?;
    let exec_prefix = attr(vm, sys, "exec_prefix")?;
    let prefixes = list::from_slice(&mut vm.rt, &[prefix, exec_prefix])?;
    bind(vm, namespace, "PREFIXES", prefixes)?;
    for name in ["ENABLE_USER_SITE", "USER_SITE", "USER_BASE"] {
        bind(vm, namespace, name, Value::NONE)?;
    }
    members::instantiate(vm, target, &members::SITE_)?;
    // if not sys.flags.no_site: main()
    let flags = attr(vm, sys, "flags")?;
    let no_site = attr(vm, flags, "no_site")?;
    if !objects::number::truthy(&mut vm.rt, no_site)? {
        let main = lookup(vm, namespace, "main")?.expect("a member");
        call(vm, main, &[])?;
    }
    // if __name__ == '__main__': _script()
    let name = lookup(vm, namespace, "__name__")?.unwrap_or(Value::NONE);
    let main_name = string::from_str(&mut vm.rt, "__main__")?;
    if objects::compare::eq(&mut vm.rt, name, main_name)? {
        let script = lookup(vm, namespace, "_script")?.expect("a member");
        call(vm, script, &[])?;
    }
    Ok(())
}
