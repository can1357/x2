//! Compiles C with the embedded TinyCC and calls the result.

use std::ffi::{CStr, c_char, c_void};
use std::mem;

use tcc::{Compiler, Image};

fn compile(source: &str) -> Image {
    let mut compiler = Compiler::new().expect("create compiler");
    compiler.compile_string(source).expect("compile");
    compiler.relocate().expect("relocate")
}

fn symbol(image: &Image, name: &str) -> *const c_void {
    image
        .symbol(name)
        .unwrap_or_else(|| panic!("symbol {name} not found"))
}

#[test]
fn int_function() {
    let image = compile("int add(int a, int b) { return a + b; }\n");
    // SAFETY: `add` is `int add(int, int)` and the image outlives the call.
    let add = unsafe {
        mem::transmute::<*const c_void, extern "C" fn(i32, i32) -> i32>(symbol(&image, "add"))
    };
    assert_eq!(add(2, 3), 5);
    assert_eq!(add(-7, i32::MAX), i32::MAX - 7);
    assert!(image.symbol("missing").is_none());
}

#[test]
fn double_and_float() {
    let image = compile(
        "double scale(double x, float factor) { return x * factor; }\n\
         float halve(float x) { return x / 2.0f; }\n\
         double mix(int i, double d, float f, long long l) { return i + d + f + (double)l; }\n",
    );
    // SAFETY: the signatures match the C definitions and the image outlives the calls.
    unsafe {
        let scale = mem::transmute::<*const c_void, extern "C" fn(f64, f32) -> f64>(symbol(
            &image, "scale",
        ));
        let halve =
            mem::transmute::<*const c_void, extern "C" fn(f32) -> f32>(symbol(&image, "halve"));
        let mix = mem::transmute::<*const c_void, extern "C" fn(i32, f64, f32, i64) -> f64>(
            symbol(&image, "mix"),
        );
        assert_eq!(scale(1.5, 4.0), 6.0);
        assert_eq!(halve(3.0), 1.5);
        assert_eq!(mix(1, 0.25, 0.5, 1 << 40), 1.75 + (1u64 << 40) as f64);
    }
}

const extern "C" fn host_mul(a: i32, b: i32) -> i32 {
    a * b
}

#[test]
fn host_symbol() {
    let mut compiler = Compiler::new().expect("create compiler");
    // SAFETY: the C code declares `host_mul` as `int host_mul(int, int)`, its signature.
    unsafe { compiler.add_symbol("host_mul", host_mul as *const c_void) };
    compiler
        .compile_string("int host_mul(int, int);\nint triple(int x) { return host_mul(x, 3); }\n")
        .expect("compile");
    let image = compiler.relocate().expect("relocate");
    // SAFETY: `triple` is `int triple(int)` and the image outlives the call.
    let triple = unsafe {
        mem::transmute::<*const c_void, extern "C" fn(i32) -> i32>(symbol(&image, "triple"))
    };
    assert_eq!(triple(14), 42);
    assert_eq!(image.symbol("host_mul"), Some(host_mul as *const c_void));
}

#[test]
fn system_headers() {
    let mut compiler = Compiler::new().expect("create compiler");
    compiler.define("OFFSET", Some("40"));
    compiler.define("ENABLED", None);
    compiler
        .compile_string(
            "#include <stdint.h>\n\
             #include <string.h>\n\
             #include <stddef.h>\n\
             #include <stdbool.h>\n\
             size_t length(const char *s) { return strlen(s); }\n\
             uint64_t widest(void) { return UINT64_MAX; }\n\
             int32_t offset(void) { return OFFSET + ENABLED; }\n\
             bool copy(char *to, const char *from) { memcpy(to, from, strlen(from) + 1); return true; }\n",
        )
        .expect("compile");
    let image = compiler.relocate().expect("relocate");
    // SAFETY: the signatures match the C definitions, `buffer` holds the copied string and the
    // image outlives the calls.
    unsafe {
        let length = mem::transmute::<*const c_void, extern "C" fn(*const c_char) -> usize>(
            symbol(&image, "length"),
        );
        let widest =
            mem::transmute::<*const c_void, extern "C" fn() -> u64>(symbol(&image, "widest"));
        let offset =
            mem::transmute::<*const c_void, extern "C" fn() -> i32>(symbol(&image, "offset"));
        let copy = mem::transmute::<*const c_void, extern "C" fn(*mut c_char, *const c_char) -> bool>(
            symbol(&image, "copy"),
        );
        assert_eq!(length(c"hello".as_ptr()), 5);
        assert_eq!(widest(), u64::MAX);
        assert_eq!(offset(), 41);
        let mut buffer = [0 as c_char; 8];
        assert!(copy(buffer.as_mut_ptr(), c"tcc".as_ptr()));
        assert_eq!(CStr::from_ptr(buffer.as_ptr()), c"tcc");
    }
}

#[test]
fn syntax_error() {
    let mut compiler = Compiler::new().expect("create compiler");
    let error = compiler
        .compile_string("int f(void) {\n  return 1\n}\n")
        .expect_err("missing semicolon");
    assert!(
        error
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.starts_with("<string>:3: error: ")),
        "{error}"
    );
    assert!(
        compiler.relocate().is_err(),
        "a failed compiler does not relocate"
    );
}

#[test]
fn two_images_alive() {
    let first = compile("int which(void) { return 1; }\nint counter = 10;\n");
    let second = compile("int which(void) { return 2; }\nint counter = 20;\n");
    // SAFETY: `which` is `int which(void)`, `counter` an `int`, and both images outlive the
    // accesses.
    unsafe {
        let which_first =
            mem::transmute::<*const c_void, extern "C" fn() -> i32>(symbol(&first, "which"));
        let which_second =
            mem::transmute::<*const c_void, extern "C" fn() -> i32>(symbol(&second, "which"));
        assert_eq!(which_first(), 1);
        assert_eq!(which_second(), 2);
        let counter_first = symbol(&first, "counter").cast_mut().cast::<i32>();
        let counter_second = symbol(&second, "counter").cast::<i32>();
        *counter_first += 1;
        assert_eq!(*counter_first, 11);
        assert_eq!(*counter_second, 20);
    }
}

#[test]
fn compile_after_drop() {
    let image = compile("int first(void) { return 7; }\n");
    // SAFETY: `first` is `int first(void)`; the image is dropped after the call.
    let first =
        unsafe { mem::transmute::<*const c_void, extern "C" fn() -> i32>(symbol(&image, "first")) };
    assert_eq!(first(), 7);
    drop(image);
    let image = compile("int second(int x) { return x * 2; }\n");
    // SAFETY: `second` is `int second(int)` and the image outlives the call.
    let second = unsafe {
        mem::transmute::<*const c_void, extern "C" fn(i32) -> i32>(symbol(&image, "second"))
    };
    assert_eq!(second(21), 42);
}
