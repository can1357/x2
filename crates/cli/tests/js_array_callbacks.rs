//! Native JIT trace and specialization checks for callback-array kernels.

mod support;

use std::process::Command;

#[test]
fn map_kernels_distinguish_caller_pc_and_callback_code_but_use_live_captures() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/callback_kernel_sites.js");
    let flags = ["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=trace,asm"];
    let output = Command::new(support::x2()).args(flags).arg(script).output().expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{flags:?}: {stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.lines().any(|line| line == "callback sites ok"));
    assert!(stdout.split("=== trace ").any(|block| block.starts_with(|c: char| c.is_ascii_digit())
        && block.lines().next().is_some_and(|line| line.contains(" loop at map "))
        && block.contains(" LOOP") && block.contains(" ASTORE ")
        && !block.contains(":defineResultIndex")), "no closed map loop with a direct result store");

    let first = stderr.find("initial forwarded traversal complete").expect("traversal marker");
    let trial = stderr.find("[jit] callback kernel map at forwarded pc ").expect("forwarding trial");
    assert!(first < trial, "an untrained interprocedural callback got an eager kernel: {stderr}");
    let mut shift = std::collections::BTreeSet::new();
    let mut scale = std::collections::BTreeSet::new();
    for line in stderr.lines() {
        let Some(event) = line.strip_prefix("[jit] callback kernel map at ") else { continue; };
        let (site, callback) = event.rsplit_once(": ").expect("site and callback");
        let (caller, pc) = site.rsplit_once(" pc ").expect("caller and PC");
        if !caller.contains("project") { continue; }
        let pc = pc.parse::<u32>().expect("bytecode PC");
        if callback.contains("shift") { shift.insert(pc); }
        if callback.contains("scale") { scale.insert(pc); }
    }
    assert!(shift.len() == 2 && scale.len() == 1 && scale.is_subset(&shift),
        "expected shift kernels at two map PCs and a scale kernel at their shared site: {stderr}");
}

#[test]
fn filter_appends_accepted_values_without_recording_growth_in_the_loop() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/filter_result.js");
    let flags = ["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=trace,asm"];
    let output = Command::new(support::x2()).args(flags).arg(script).output().expect("run x2");
    assert!(output.status.success(), "{flags:?}: {}", String::from_utf8_lossy(&output.stderr));
    {
        let listing = String::from_utf8_lossy(&output.stdout);
        assert!(listing.split("=== trace ").any(|block| {
            block.lines().next().is_some_and(|header| header.contains(" loop at filter ") && header.contains("internal:callback-array"))
                && block.contains(" LOOP") && block.contains(" ASTORE ")
                && block.contains("list.cap") && !block.contains("call:list_append") && !block.contains(":appendResult")
        }), "no closed filter loop with an in-capacity append");
    }
}

/// Builtins whose callbacks have pure bodies (window methods over an array longer than a
/// window body, `reduce`, `flatMap`, `Array.from`, typed array methods): the loop trace
/// answers them through `js_pure_call` (an array's `forEach` with guards alone), never calls
/// the native method, and keeps every closure made for the calls sunk.
#[test]
fn pure_callbacks_are_answered_in_traces_without_calls_or_closures() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/js_array_callbacks/pure_calls.js");
    let flags = ["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=asm"];
    let out = Command::new(support::x2()).args(flags).arg(script).output().expect("run x2");
    assert!(out.status.success(), "{flags:?}: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.lines().any(|line| line == "pure calls 108000"));
    let trace = stdout.split("=== trace ")
        .find(|block| block.lines().next().is_some_and(|header| header.contains(" loop at run ")))
        .expect("a loop trace of `run`");
    assert!(trace.contains("call:js_pure_call"), "no pure answer:\n{trace}");
    assert!(!trace.contains("call:js_receiver_call"), "a native method was called:\n{trace}");
    assert!(trace.lines().filter(|line| line.contains(" NEWFUNC ")).all(|line| line.ends_with("@sink")),
        "a closure was made:\n{trace}");
}

/// A singleton filter runs the guest predicate, with ordinary callback
/// arguments and `this`, inside the caller's trace. Guards precede side effects.
#[test]
fn singleton_filter_records_arbitrary_predicates_without_replay() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/js_array_callbacks/singleton_filter.js");
    let out = Command::new(support::x2())
        .args(["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=ir"]).arg(&script).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.lines().any(|line| line == "single ok"));
    // Entering the window body guards the native recursion headroom it needs.
    assert!(stdout.contains(" th.recursion_limit"), "no guest singleton implementation:\n{stdout}");
}

/// `Array.from` over a plain array-like object reads its missing indices as `undefined`
/// without a lookup each, and sees an element a callback adds to the object or to
/// `Object.prototype`, a getter it defines, or a prototype it sets: every tier prints what
/// node prints.
#[test]
fn array_from_array_like_sees_elements_its_callback_adds() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/js_array_callbacks/from_array_like.js");
    let expected = "[[\"u\",0],[\"u\",1],[\"u\",2],[\"u\",3]]\n[\"u\",\"u\",\"u\",\"own\",\"u\"]\n\
[\"u\",\"u\",\"inherited\",\"u\",\"u\"]\n[\"u\",\"u\",\"getter\",\"u\"]\n[\"u\",\"p1\",\"u\",\"p3\"]\n\
[\"u\",\"b\",\"u\"]\n[\"zero\",\"u\"]\n[[\"t\",2],[\"t\",2]]\n[\"u\",\"u\",\"u\"]\n67477500\n";
    for flags in [&["--jit=off", "--baseline=off"][..], &["--jit=on", "--baseline=off", "--jit-hotloop=4"], &["--jit=on"]] {
        let out = Command::new(support::x2()).args(flags).arg(script).output().unwrap();
        assert!(out.status.success(), "{flags:?}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "under {flags:?}");
    }
}

/// Callback methods over arrays of a few dozen items (past what a window body unrolls) take
/// their site's kernel, a traced loop, instead of the native loop's call per item; a filter
/// whose loop leaves at its branch until a side trace grows there keeps its kernel.
#[test]
fn medium_length_callback_methods_run_in_kernels() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/js_array_callbacks/medium_kernels.js");
    for flags in [&["--jit=off", "--baseline=off"][..], &["--jit=on"]] {
        let out = Command::new(support::x2()).args(flags).arg(script).output().unwrap();
        assert!(out.status.success(), "{flags:?}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "medium kernels 552500\n", "under {flags:?}");
    }
    let flags = ["--jit=on", "--baseline=off", "--jit-dump=trace"];
    let out = Command::new(support::x2()).args(flags).arg(script).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "medium kernels 552500\n");
    for kernel in ["map", "filter", "forEach", "test", "find", "reduce"] {
        assert!(stderr.contains(&format!("[jit] callback kernel {kernel} at main ")), "no {kernel} kernel:\n{stderr}");
    }
    assert!(!stderr.contains(" to baseline: ") && !stderr.contains(" to native: "), "a kernel was given up:\n{stderr}");
}

/// A map kernel whose callback inlines to nothing that can exit (a register move) keeps
/// its kernel: the guard of the inlined call is the evidence that the loop covers it.
#[test]
fn a_kernel_covering_a_trivial_callback_is_kept() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/js_array_callbacks/trivial_kernel.js");
    let flags = ["--jit=on", "--baseline=off", "--jit-dump=trace"];
    let out = Command::new(support::x2()).args(flags).arg(script).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "trivial kernel 9800\n");
    assert!(stderr.contains("[jit] callback kernel map at project "), "no map kernel:\n{stderr}");
    assert!(!stderr.contains("covered=false"), "the kernel was given up:\n{stderr}");
}
