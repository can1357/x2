//! Compiles or runs editor source with x2 in a browser, and drives live `.sui`/`.tsx` UI sessions.

#[cfg(target_os = "emscripten")]
mod dom_host;
#[cfg(target_os = "emscripten")]
mod ui_bridge;
#[cfg(target_os = "emscripten")]
mod uv_shims;

#[cfg(target_os = "emscripten")]
mod emscripten {
    use std::{slice, str};

    use vm::{Driver, Interpreter, VmConfig, import, program, traceback};

    // Synthetic filename for the JavaScript editor's diagnostics and bytecode listing.
    const JS_FILENAME: &str = "playground.mjs";

    enum Language {
        Python,
        JavaScript,
    }

    fn input(bytes: &[u8], language: u32) -> Result<(&str, Language), &'static str> {
        let language = match language {
            0 => Language::Python,
            1 => Language::JavaScript,
            _ => return Err("x2: unsupported source language\n"),
        };
        let source = str::from_utf8(bytes).map_err(|_| "x2: source must be UTF-8\n")?;
        Ok((source, language))
    }

    fn interpreter(gc_stress: bool) -> Result<Box<Interpreter>, String> {
        let config = VmConfig {
            driver: Driver::Match,
            gc_stress,
            gc_verify: gc_stress,
            ..VmConfig::default()
        };
        let mut interpreter = Interpreter::new(config).map_err(|error| format!("x2: {error}\n"))?;
        let vm = interpreter.main_context_mut();
        let options = builtins::InstallOptions {
            path: Some(vec![
                String::new(),
                import::default_stdlib_path().display().to_string(),
            ]),
            argv: vec!["-c".to_owned()],
            ..builtins::InstallOptions::default()
        };
        builtins::install_with_options(vm, &options).map_err(|_| {
            let exception = vm.rt.take_exception();
            traceback::format_exception(vm, exception)
        })?;
        Ok(interpreter)
    }

    /// Runs UTF-8 source with browser standard streams and returns its exit status.
    ///
    /// # Safety
    /// `source..source+len` must remain readable until the async invocation returns. The host
    /// must not enter this module concurrently or reenter it while Asyncify has suspended it.
    #[unsafe(no_mangle)]
    unsafe extern "C" fn x2_browser_run(
        source: *const u8,
        len: usize,
        gc_stress: u32,
        language: u32,
    ) -> u32 {
        // SAFETY: the loader keeps this region readable across the invocation.
        let bytes = unsafe { slice::from_raw_parts(source, len) };
        let (source, language) = match input(bytes, language) {
            Ok(input) => input,
            Err(error) => {
                eprint!("{error}");
                return 2;
            }
        };
        let mut interpreter = match interpreter(gc_stress != 0) {
            Ok(interpreter) => interpreter,
            Err(error) => {
                eprint!("{error}");
                return 1;
            }
        };
        let target = match language {
            Language::Python => program::Target::Command(source.to_owned()),
            Language::JavaScript => program::Target::JsSource {
                filename: JS_FILENAME.to_owned(),
                source: source.to_owned(),
            },
        };
        u32::from(program::run(interpreter.main_context_mut(), &target))
    }

    /// Owned UTF-8 compile output in the wasm32 ABI: three consecutive 32-bit words.
    #[repr(C)]
    struct CompileText {
        ptr: *mut u8,
        len: usize,
        capacity: usize,
    }

    fn compile(bytes: &[u8], language: u32) -> (u32, String) {
        let (source, language) = match input(bytes, language) {
            Ok(input) => input,
            Err(error) => return (2, error.to_owned()),
        };
        let mut interpreter = match interpreter(false) {
            Ok(interpreter) => interpreter,
            Err(error) => return (1, error),
        };
        let vm = interpreter.main_context_mut();
        let result = match language {
            Language::Python => program::compile_command(vm, source),
            Language::JavaScript => import::compile_js_snippet(vm, source, JS_FILENAME),
        };
        let output = match result {
            Ok(unit) => (0, compiler::disassemble(&unit)),
            Err(_) => {
                let exception = vm.rt.take_exception();
                (1, traceback::format_exception(vm, exception))
            }
        };
        vm.flush_std_streams();
        output
    }

    /// Compiles without running source. The owned text is the canonical bytecode listing on
    /// success (status zero), and a diagnostic otherwise. Warnings go to stderr.
    ///
    /// # Safety
    /// The same source lifetime and Asyncify constraints as [`x2_browser_run`] apply.
    /// `output` must point to a distinct, writable, aligned [`CompileText`] slot. The caller
    /// must release its contents exactly once with [`x2_browser_free_compile_text`].
    #[unsafe(no_mangle)]
    unsafe extern "C" fn x2_browser_compile(
        source: *const u8,
        len: usize,
        language: u32,
        output: *mut CompileText,
    ) -> u32 {
        // SAFETY: the loader keeps the source and result slots live across the invocation.
        let bytes = unsafe { slice::from_raw_parts(source, len) };
        let (status, text) = compile(bytes, language);
        let (ptr, len, capacity) = text.into_bytes().into_raw_parts();
        // SAFETY: this is a distinct, aligned slot for the result.
        unsafe { output.write(CompileText { ptr, len, capacity }) };
        status
    }

    /// Releases the text recorded by [`x2_browser_compile`].
    ///
    /// # Safety
    /// `output` must be a live slot written by that function, with the original fields intact.
    /// Its contents must not have been released before.
    #[unsafe(no_mangle)]
    unsafe extern "C" fn x2_browser_free_compile_text(output: *const CompileText) {
        // SAFETY: the slot holds the exact raw parts of the still-live byte vector.
        let CompileText { ptr, len, capacity } = unsafe { output.read() };
        drop(unsafe { Vec::from_raw_parts(ptr, len, capacity) });
    }
}

#[cfg(target_os = "emscripten")]
fn main() {}

#[cfg(not(target_os = "emscripten"))]
fn main() -> std::process::ExitCode {
    eprintln!("x2-browser requires --target wasm32-unknown-emscripten");
    std::process::ExitCode::FAILURE
}
