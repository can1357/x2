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
