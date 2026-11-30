//! Precompiled Python members of native library modules (ADR 0217).
//!
//! What a port keeps as Python (generator and coroutine functions, functions whose identity as
//! a Python function is API, members it leaves in Python on purpose) lives in
//! `src/stdlib/<dir>/members.py`, derived from the upstream source (the format is in
//! `port/prepare.rs`). The build script prepares and verifies every such file and embeds it as
//! a [`Members`] static named after the directory in capitals (`src/stdlib/enum_/members.py`
//! becomes `ENUM_`, a nested `src/stdlib/multiprocessing/pool/members.py` becomes
//! `MULTIPROCESSING_POOL`); a port passes its static to [`instantiate`] from its `exec`.

use std::borrow::Cow;

use compiler::cache::Blob;
use frontend::ast::Mode;
use objects::PyResult;
use vm::VmThread;
use vm::import::{PortModule, exec_members, load_members};

/// One port's precompiled members.
#[derive(Debug)]
pub struct Members {
    /// The upstream module's dotted name.
    module: Cow<'static, str>,
    /// The compiled text (the file with its line directives applied).
    text: Cow<'static, str>,
    /// Its verified image at the default optimization level.
    image: Cow<'static, [u8]>,
}

impl Members {
    /// The upstream module's dotted name, from the file's `# port:` line.
    pub fn module(&self) -> &str {
        &self.module
    }
}

// The build script's statics: each holds the image it prepared from the text beside it.
include!(concat!(env!("OUT_DIR"), "/port_members.rs"));

/// Prepares members from `source` (a members file) at run time, as the build script does, for
/// members that are not part of the binary: the port kit's tests keep them in a static.
///
/// # Errors
/// What the build script would reject in the file.
pub fn compile(source: &str) -> Result<Members, String> {
    let prepared = super::prepare::prepare(source)?;
    Ok(Members {
        module: Cow::Owned(prepared.module),
        text: Cow::Owned(prepared.text),
        image: Cow::Owned(prepared.image),
    })
}

/// Creates `members` in the port's module.
///
/// Runs their unit with the module's dict as globals, so each function and class is made as
/// the upstream module body makes it (decorators, defaults and class bodies evaluated against
/// the port's globals) and every code object carries `target.filename`. At the default optimization level the prepared image loads; under
/// `-O`/`-OO` the text is compiled at that level, as the source module would be.
///
/// # Errors
/// Whatever a decorator, default value or class body raises.
pub fn instantiate(
    vm: &mut VmThread,
    target: &PortModule<'_>,
    members: &'static Members,
) -> PyResult<()> {
    let options = vm::source::compile_options(vm);
    let code = if options == compiler::Options::default() {
        // SAFETY: a `Members` holds an image this build's compiler prepared and verified, at
        // build time (the included statics) or in this process (`compile`), and never
        // changes it.
        let blob = unsafe { Blob::from_embedded(&members.image) };
        load_members(vm, blob, target.filename)?
    } else {
        let (unit, _) = frontend::with_int_max_str_digits(640, || {
            compiler::compile_source(&members.text, Mode::Module, target.filename, options)
        });
        let unit = unit.expect("members compile: prepare compiled the same text");
        vm.load_code(&unit)?
    };
    exec_members(vm, target, code)
}
