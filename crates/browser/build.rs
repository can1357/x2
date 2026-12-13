//! Configures the Emscripten JavaScript loader and the interpreter's Asyncify root scanner.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("emscripten") {
        return;
    }
    for arg in [
        // Rust has already optimized each object; skip Emscripten's full optimizer.
        "-O1",
        "-sASYNCIFY",
        // These compiler passes operate on Rust-owned source and IR only. Keep VM source
        // decoding (which can call Python codecs) and the CPython twin's Fold callbacks
        // instrumented. Saving locals in the recursive lowering frames exhausts the
        // browser engine's call stack long before the linear-memory stack runs out.
        concat!(
            "-sASYNCIFY_REMOVE=[",
            "*frontend::parse::*,*frontend::symtable::*,",
            "compiler::stmt::*,compiler::expr::*,compiler::definition::*,compiler::exception::*,",
            "*ts::codegen::*,*ts::parser::*,*ts::scope::*,",
            "*sui::parser::*,*sui::compile::*",
            "]",
        ),
        // Reuse Wasm locals whose lifetimes don't overlap after Asyncify rewrites the code.
        "-sBINARYEN_EXTRA_PASSES=coalesce-locals",
        "-sASYNCIFY_STACK_SIZE=1048576",
        "-sSTACK_SIZE=4194304",
        "-sSTACK_OVERFLOW_CHECK=2",
        "-sALLOW_MEMORY_GROWTH",
        "-sMODULARIZE",
        "-sEXPORT_ES6",
        "-sFORCE_FILESYSTEM",
        "-sUSE_ZLIB=1",
        "-sDEFAULT_TO_CXX=1", // ICU needs Emscripten's libc++ and libc++abi.
        "-sEXPORTED_FUNCTIONS=[_x2_browser_run,_x2_browser_compile,_x2_browser_free_compile_text,_x2_ui_init,_x2_ui_write_file,_x2_ui_mount_sui,_x2_ui_mount_tsx,_x2_ui_dispatch_event,_x2_ui_dispatch_input,_x2_ui_dispatch_shortcut,_x2_ui_reload_sui,_x2_ui_inspect,_x2_ui_free_text,_malloc,_free]",
        "-sEXPORTED_RUNTIME_METHODS=[ccall,HEAPU8,FS]",
    ] {
        println!("cargo:rustc-link-arg={arg}");
    }
}
