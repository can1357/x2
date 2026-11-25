//! Trace shapes of the tracing JIT on small programs (`tests/data/jit_shape_*.py`, outputs from
//! CPython 3.15): a loop retired for retraining is recorded again before the entry anchors of
//! the functions it inlines; a continuation's stitch anchor inside an inlined function is
//! recorded through; `%` and `//` by a power of two kept in a local become a mask and a shift
//! (jit.md §11 "Speculated divisors") with Python's floor semantics, and stop speculating when
//! the divisor varies; a `yield` boxes no dead 64-bit temporary; JS array destructuring,
//! spread and `for … of` and Python starred unpacking record without a generic step; JS
//! `g.next()` and Python `g.__next__()`/`g.send(x)` method calls inline the generator's body;
//! a strip-unrolled loop holds a whole number of periods of a parity branch; a loop whose
//! accumulator changed type for good is retrained, once (`jit_shape_retyped*`, JS outputs
//! from node); a JS square needs no `-0` guard while other zero products keep their sign;
//! JS `sort` and `toSorted` by `a - b` or `b - a` and `reduce` by `a + b` give the general
//! path's results (outputs from node), from the comparator's first use on.
//! The `jit_shape_js_error*.js` programs (outputs from node) construct built-in JS errors in
//! the trace, without hot exits or start chains at the `new`. The `jit_shape_js_throw*.js`
//! programs (outputs from node) throw errors their `catch` clause cannot observe, which the
//! trace neither builds nor raises, and errors it observes after all.
//! `jit_shape_js_error_versions.js` (output from node) builds, throws, catches and tests
//! errors by class while the classes, the stack limit and `Symbol.hasInstance` change.
//! The `jit_shape_js_const*.js` programs (outputs from node) read module `const`s from
//! hoisted functions: folded when nothing can run before their initializer, real bindings
//! with their dead zone otherwise. `jit_shape_js_fused_compare.js` (output from node) drives
//! the compare-and-branch the interpreter runs inside the preceding instruction across the
//! immediate-int range, NaN, a dead zone, polled back edges and compiled loop headers.
//! `jit_shape_js_template_parts.js` (output from node) converts and pads every kind of
//! template part, `String(x)` argument and `padStart`/`padEnd` operand, cold and compiled.
//! `jit_shape_js_property_sites.js` (output from node) warms named loads, stores and method
//! calls on class instances, literals and builtin receivers, then changes what each site
//! cached.

use std::process::Command;

/// The path of `tests/data/NAME`.
macro_rules! data {
    ($name:literal) => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/", $name)
    };
}

/// Runs x2 with `flags` on `program`: its stdout and stderr.
fn run(flags: &[&str], program: &str) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags)
        .arg(program)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 {flags:?} failed: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
}

/// The tier combinations a program's output is checked under.
const TIERS: [&[&str]; 4] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=on", "--baseline=off"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=on", "--jit-hotloop=3"],
];

/// `program` prints `expected` under every tier combination.
fn same_everywhere(program: &str, expected: &str) {
    for flags in TIERS {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
}

/// The first `[jit] start …` line after the line retiring a trace for `reason`.
fn start_after_retire<'a>(log: &'a str, reason: &str) -> Option<&'a str> {
    let mut lines = log
        .lines()
        .skip_while(|line| !(line.contains("retire trace") && line.contains(reason)));
    lines.next()?;
    lines.find(|line| line.starts_with("[jit] start "))
}

/// The loop fills a table through two methods (every `dict.get` misses), then updates it:
/// the miss guard turns hot and the loop trace is retired for retraining. Until the loop is
/// recorded again the interpreter calls the methods, whose entry counters (the baseline
/// tier's lower threshold) are about to trip: the loop must come first, or it would end at a
/// link into an entry trace instead of inlining the calls.
#[test]
fn a_retrained_loop_is_recorded_before_its_callees_entries() {
    let program = data!("jit_shape_retrain.py");
    same_everywhere(program, "1256 11588 412\n");
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    let next = start_after_retire(&log, "dict.get miss guard became hot");
    assert!(
        next.is_some_and(|line| line.starts_with("[jit] start loop at pc ")),
        "the retired loop is not the next recording ({next:?}):\n{log}"
    );
}

/// Polymorphic own-property reads stop growing layout variants. After an own hit
/// becomes inherited or an accessor, the same sites still use JS lookup and `this`.
#[test]
fn polymorphic_reads_bound_side_traces() {
    let (stdout, log) = run(
        &["--jit=on", "--hot-func=3", "--jit-hotloop=60000", "--jit-dump=trace"],
        data!("jit_shape_js_polymorphic_reads.js"),
    );
    assert_eq!(stdout, "110592\n248832 3072\n");
    for function in ["read", "get", "method"] {
        let site = format!(" at {function} pc 1:");
        let count = log.lines().filter(|line| {
            line.starts_with("[jit] summary trace ") && line.contains(" side of ") && line.contains(&site)
        }).count();
        assert!((1..=2).contains(&count), "expected bounded sides for {function}, got {count}:\n{log}");
    }
}

/// A dynamic-key store that may add a key proves exactly that the key is not `__proto__`:
/// other keys of the same length stay on the entry trace instead of growing a store side,
/// and a computed `__proto__` still sets the prototype.
#[test]
fn dynamic_key_store_checks_proto_spelling_exactly() {
    let (stdout, log) = run(
        &["--jit=on", "--hot-func=3", "--jit-hotloop=60000", "--jit-dump=trace"],
        data!("jit_shape_js_proto_key_store.js"),
    );
    assert_eq!(stdout, "42000 true 0\n");
    assert!(log.lines().any(|line| line.contains("Entry at make pc 0")), "{log}");
    assert!(
        !log.lines().any(|line| line.contains(" side of ") && line.contains(" at make pc 3:")),
        "a same-length key left the store trace:\n{log}"
    );
}

/// An own-property overwrite on a JS constructor's dict-subclass receiver needs
/// a whole-owner barrier, not the indexed barrier for an exact dict.
#[test]
fn js_constructor_barrier_accepts_a_dict_subclass() {
    let program = data!("jit_shape_constructor_barrier.js");
    let (out, log) = run(&["--jit=on", "--hot-func=10", "--jit-hotloop=60000", "--jit-dump=trace"], program);
    assert_eq!(out, "1536\n");
    assert!(!log.contains("invalid IR:"), "{log}");
    assert!(log.lines().any(|line| line.contains("Entry at Thing pc 0")), "{log}");
}

/// The first generic step of the copied iteration inherits a wide backedge value.
#[test]
fn callg_inherits_a_boxed_wide_loop_slot() {
    let program = data!("jit_shape_callg_wide.py");
    let (out, log) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=trace"], program);
    assert_eq!(out, "35184372088832\n");
    assert!(!log.contains("invalid IR:"), "{log}");
    assert!(log.lines().any(|line| line.contains("install trace") && line.contains(": loop at pc ")), "{log}");
}

/// The lines retiring a trace because a loop-carried slot changed type.
fn retyped(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.contains("retire trace") && line.contains("a loop-carried slot changed type"))
        .collect()
}

/// Three JS sums that pass 2**46 and are floats from then on: one whose type check exits
/// inside the iteration, one consumed from a generator whose check is the trace's first
/// guard (its exit resumes at the loop's own anchor), and a pair of recurrences feeding each
/// other. Each loop is retired once and recorded again at its next arrival, with the float:
/// the new root is entered once and runs as one looping trace to the loop's end. The
/// terminal exit is cold, so its single hit is counted by the slow stub.
#[test]
fn a_loop_whose_accumulator_changed_type_is_retrained() {
    let program = data!("jit_shape_retyped.js");
    same_everywhere(program, "20971415142400000 2666646666700000 true\n");
    // Fibonacci leaves the immediate-int range before the default JS warmup. This
    // check requires installing an integer trace first, not tracing an already-wide sum.
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-hotloop=56", "--jit-dump=trace"], program);
    assert_eq!(retyped(&log).len(), 3, "one retraining per loop:\n{log}");
    let mut lines = log.lines();
    while lines.any(|line| line.contains("a loop-carried slot changed type (penalty)")) {
        let next = lines.find(|line| line.starts_with("[jit] start "));
        assert!(
            next.is_some_and(|line| line.starts_with("[jit] start loop at pc ")),
            "the retired loop is not the next recording ({next:?}):\n{log}"
        );
    }
    for name in ["plain", "consumed", "fib"] {
        let marker = format!(" Loop at {name} pc ");
        let live: Vec<&str> = log
            .lines()
            .filter(|line| line.starts_with("[jit] summary trace ") && line.contains(&marker))
            .collect();
        assert!(
            matches!(live[..], [root] if root.contains(", 1 slow entries, 0 fast entries,")
                && root.contains(", 1 counted exits [") && root.ends_with(":1]")),
            "`{name}` does not end as one looping trace ({live:?}):\n{log}"
        );
    }
    assert!(!log.contains("blacklist"), "an anchor was given up:\n{log}");
}

/// An accumulator whose type changes again and again is retrained once per loop (later
/// changes get side traces): int and float phases in turn, a number sum that becomes a
/// string (non-ASCII, with a lone surrogate), then a float, then an int, and in Python a
/// float sum made an int and back. A loop whose item differs in type from pass to pass is
/// not retrained at all. No anchor is given up.
#[test]
fn alternating_accumulator_types_retrain_a_loop_once() {
    let program = data!("jit_shape_retyped_again.js");
    same_everywhere(program, "1400006 350000.25 [9006.5,3007]\n");
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    assert_eq!(retyped(&log).len(), 2, "`phases` and `text` once, `mixed` never:\n{log}");
    assert!(!log.contains("blacklist"), "an anchor was given up:\n{log}");

    let program = data!("jit_shape_retyped.py");
    same_everywhere(program, "(8183808, 450000) 450000\n");
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    assert_eq!(retyped(&log).len(), 2, "`flip` and `once`, once each:\n{log}");
    assert!(!log.contains("blacklist"), "an anchor was given up:\n{log}");
}

/// `x * x` on ints records no guard for the sign of a zero product (a square is never
/// `-0`); `x * 0` with a negative `x` and `x * y` with one zero and one negative factor
/// still give `-0`.
#[test]
fn javascript_zero_products_keep_their_sign() {
    same_everywhere(
        data!("jit_shape_js_square.js"),
        "[[5333333340000,0],[20000,20000],10000,[0,20000]]\n",
    );
}

/// Predicating immediate products must not turn JS multiplication into integer multiplication
/// modulo 2^32, erase negative zero, or skip effects on an early bounds/overflow exit.
#[test]
fn counted_products_match_binary64_before_truncation() {
    let path = data!("jit_shape_counted_product.js");
    let (expected, _) = run(TIERS[0], path);
    assert_eq!(expected.lines().count(), 14);
    for flags in &TIERS[1..] {
        assert_eq!(run(flags, path).0, expected, "under {flags:?}");
    }
}

/// A cache of a dict and a linked list, driven from one loop: function-entry and
/// continuation traces of its methods exist by the time the loop's side traces are recorded.
/// A stitch anchor inside an inlined method is recorded through, so no side trace is given
/// up as an inner loop, and the retrained loop comes before the entries.
#[test]
fn side_traces_inline_through_continuation_anchors() {
    let program = data!("jit_shape_cache.py");
    same_everywhere(program, "764 3079167 50 228 344\n");
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    let given_up: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("abort") && line.contains("inner loop"))
        .collect();
    assert!(
        given_up.is_empty(),
        "recordings given up: {given_up:?}\n{log}"
    );
    let next = start_after_retire(&log, "dict.get miss guard became hot");
    assert!(
        next.is_none_or(|line| line.starts_with("[jit] start loop at pc ")),
        "the retired loop is not the next recording ({next:?}):\n{log}"
    );
}

/// A real map-sum kernel in installed machine code, followed by side exits which must
/// deliver a real iterator to a replaced consumer and never repeat a callback effect.
#[test]
fn unary_map_sum_fuses_and_replays_before_effects() {
    let (listing, _) = run(
        &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=asm"],
        data!("jit_shape_map_sum.py"),
    );
    assert!(listing.contains("call:map_sum"), "no map/sum kernel:\n{listing}");
    assert!(listing.lines().any(|line| line == "map-sum exits ok"));
}

#[test]
fn python_constant_dict_slots_revalidate_layout_and_equality() {
    same_everywhere(data!("jit_shape_dict_slot.py"), "dict slot guards ok\n");
}

#[test]
fn javascript_array_search_and_front() {
    let program = data!("jit_array_search_front.js");
    same_everywhere(program, "array intrinsics ok\n");
    let (stdout, _) = run(&["--jit=off", "--baseline=always"], program);
    assert_eq!(stdout, "array intrinsics ok\n");
}

/// Guarded stdlib calls execute direct native leaves, but a lookup or coercion change falls
/// back to the runtime without replaying an effect.
#[test]
fn javascript_native_leaves_trace() {
    let program = data!("jit_js_native_leaves.js");
    let (interpreted, _) = run(&["--jit=off", "--baseline=off"], program);
    assert_eq!(interpreted, "native leaves ok\n");
    let (listing, _) = run(
        &["--jit=on", "--baseline=off", "--jit-hotloop=7", "--jit-dump=asm"],
        program,
    );
    assert!(listing.lines().any(|line| line == "native leaves ok"));
    assert!(listing.split("=== trace ").any(|block| block.contains(" at objectProbes ")
        && block.contains("val.i64") && block.contains(" TPROBE ")),
        "missing native identity-key probe");
    assert!(listing.split("=== trace ").any(|block| block.contains(" at integerUnits ")
        && block.contains("call:js_utf16_unit") && !block.contains("call:js_leaf")),
        "four-byte integer charCodeAt still takes the coercive call path");
    assert!(listing.split("=== trace ").any(|block| block.contains(" at scanUnits ")
        && block.contains("str.utf16_back") && block.contains("u16 XLOAD")
        && !block.contains("call:js_utf16_unit") && !block.contains("call:js_utf16_len")),
        "missing layout-polymorphic length and unit load in the range loop");
    for helper in [
        "js_leaf",
        "js_numeric_leaf",
        "js_extreme",
        "js_extreme_step",
        "js_primitive_number",
        "js_array_push",
        "js_array_push_packed",
        "js_array_pop",
        "js_table_read",
        "js_table_store",
        "js_table_delete",
        "js_table_first",
        "js_table_iter",
        "js_table_iter_next",
    ] {
        assert!(listing.contains(&format!("call:{helper}")), "missing {helper}");
    }
}

/// The whole program: divisors of both signs of the dividend, wide ints, a divisor that
/// varies at every pass, one that changes between calls, a zero divisor, an attribute.
const DIVISORS: &str = "12037000
943381120589522
4066830912183763560
5350541242 5225264903
2050890
-788129934789892731
-4000 -4000
5999000 11993000
";

#[test]
fn divisors_keep_floor_semantics_under_every_tier() {
    let program = data!("jit_shape_divisors.py");
    same_everywhere(program, DIVISORS);
    // A divisor that varies gives the speculation up: its loop is recorded again.
    let (stdout, log) = run(&["--jit=on", "--jit-dump=trace"], program);
    assert_eq!(stdout, DIVISORS);
    assert!(
        log.contains("speculated value varies"),
        "no speculation was given up:\n{log}"
    );
}

/// One loop dividing by two locals that hold powers of two: its IR has a mask and a shift
/// and no division.
#[test]
fn power_of_two_divisors_in_locals_are_masked_and_shifted() {
    let path = std::env::temp_dir().join(format!("x2_jit_pow2_{}.py", std::process::id()));
    let source = "\
def masks(n, m, q):
    total = 0
    x = -n
    for i in range(2 * n):
        total += (x % m) * 3 + (x // q)
        x += 7
    return total

print(masks(5000, 8, 4))
";
    std::fs::write(&path, source).expect("write the program");
    let (stdout, _) = run(
        &["--jit=on", "--jit-dump=ir"],
        path.to_str().expect("a UTF-8 path"),
    );
    let _ = std::fs::remove_file(&path);
    assert!(stdout.ends_with("75092500\n"), "{stdout}");
    let has = |op: &str| stdout.lines().any(|line| line.contains(op));
    assert!(
        has(" BAND ") && has(" PSAR "),
        "no mask or shift:\n{stdout}"
    );
    assert!(
        !has(" MOD ") && !has(" FLOORDIV "),
        "still divides:\n{stdout}"
    );
}

/// `seed = (a * seed + c) % m; yield seed`: the product is a 64-bit temporary in the yield's
/// send slot, dead while the generator is suspended. The trace stores `None` there and
/// allocates no big int per `next()`; locals stay visible in `gi_frame.f_locals`.
#[test]
fn a_yield_boxes_no_dead_temporary() {
    let program = data!("jit_shape_sendslot.py");
    same_everywhere(program, "86368517632 ['a', 'c', 'm', 'seed'] 31996000\n");
    let (listing, _) = run(&["--jit=on", "--jit-dump=asm"], program);
    assert!(
        !listing.contains("call:box_wide"),
        "a trace boxes a wide int:\n{listing}"
    );
}

/// A loop that carries twenty ints, some into each other. Where the registers suffice
/// (arm64) it is an optimised loop; where they do not (x86-64: twelve) the assembler gives
/// the loop's `PHI`s up, and the recorded iteration is installed without `LOOP`, its tail
/// entering it again. Either way the loop anchor keeps a trace: it is not given up to the
/// interpreter, and not retired for leaving at every pass.
#[test]
fn a_loop_carrying_more_values_than_registers_keeps_a_trace() {
    let program = data!("jit_shape_carried.py");
    same_everywhere(program, "552381\n");
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    assert!(
        !log.contains("PHI shuffling too complex"),
        "the loop was given up:\n{log}"
    );
    assert!(
        log.lines()
            .any(|line| line.starts_with("[jit] install trace") && line.contains(": loop at pc ")),
        "no trace at the loop anchor:\n{log}"
    );
    assert!(
        !log.contains("retire trace"),
        "the loop's trace was retired:\n{log}"
    );
}

/// The IR listing of `program` recorded with `flags`: every trace's `[jit] ir` dump.
fn ir_listing(program: &str) -> String {
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-dump=ir"], program);
    listing
}

#[test]
fn javascript_bigint_products_cross_pure_calls_without_boxes() {
    let program = data!("jit_shape_bigint_product_call.js");
    same_everywhere(program, "product calls ok\n");
    let listing = ir_listing(program);
    assert!(listing.contains("call:js_bigint_normalized_product"), "{listing}");
}

/// Array destructuring (the direct-indexing pattern, defaults, rest, member targets),
/// spread and `for … of` over arrays record without a generic interpreter step; holes, own
/// and replaced `@@iterator`s, a `return` method appearing and arrays changing length keep
/// the interpreter's results.
#[test]
fn javascript_array_destructuring_traces() {
    let shape = data!("jit_js_destructuring_shape.js");
    same_everywhere(shape, "986196 690404 42000 32\n");
    let listing = ir_listing(shape);
    assert!(!listing.contains("CALLG"), "a generic step:\n{listing}");
    same_everywhere(data!("jit_js_destructuring.js"), DESTRUCTURING_EDGES);
}

/// The output of `jit_js_destructuring.js` (from node).
const DESTRUCTURING_EDGES: &str = "144764\n18606\n49,48,47,46,45,44,43,42,41,40,39,38,37,36,35,34,33,32,31,30,29,28,27,26,25,24,23,22,21,20,19,18,17,16,15,14,13,12,11,10,9,8,7,6,5,4,3,2,1,0\n10500\n6600\n21000\n132249true\n549313\n3060\n1000:499\n1003000\nxy12\n";

/// Starred unpacking of lists and tuples records without a generic interpreter step, and a
/// list growing keeps its slice right.
#[test]
fn python_starred_unpacking_traces() {
    let program = data!("jit_shape_star_unpack.py");
    same_everywhere(program, "2039997\n");
    let listing = ir_listing(program);
    assert!(!listing.contains("CALLG"), "a generic step:\n{listing}");
}

/// Word arithmetic inside a callee, exits across the word boundary, and wide comparisons.
#[test]
fn javascript_bigint_words_stay_in_traces() {
    let program = data!("jit_shape_bigint_words.js");
    same_everywhere(program, "63 599 true false\n9223372036854776157 349 1\n300 true -721\n");
    let (listing, log) = run(
        &["--jit=on", "--baseline=off", "--jit-dump=ir,asm,trace"],
        program,
    );
    for operation in [" MULOV ", " NEWBIGINT ", "js_bigint_binary", "js_bigint_compare", "js_bigint_mulmod",
        "js_bigint_square", "js_bigint_add", "js_bigint_mul"] {
        assert!(listing.contains(operation), "missing {operation}:\n{listing}\n{log}");
    }
    for refusal in ["generic instruction in an inlined frame", "mostly fallback"] {
        assert!(!log.contains(refusal), "{log}");
    }
}

/// The sign-adjustment diamond doesn't exit when the sign changes. Type changes
/// replay the comparison; they must not coerce the untaken addition's operand.
#[test]
fn javascript_bigint_conditional_add() {
    let program = data!("jit_shape_bigint_adjust.js");
    same_everywhere(program, "true true true true true\ntrue 0 true 1\ntrue true\n");
    let listing = ir_listing(program);
    assert!(listing.contains("call:js_bigint_add_if_negative"), "{listing}");
}

/// Comparisons of BigInts with zero and their truth agree with node in every representation,
/// as do two's-complement bitwise operators and shifts on multi-limb values.
#[test]
fn javascript_bigint_signs_and_bits() {
    same_everywhere(
        data!("jit_shape_bigint_signs.js"),
        "1500 1750 1250 1500 250 2750 250 2750 0 1500 1500 2750 250 1500\n-52b445fe70870d4e7baa85d6d41c72eb\n",
    );
}

/// Integer powers and true division on non-immediate ints use the exact numeric kernels.
#[test]
fn python_wide_integer_division_and_power_stay_in_traces() {
    let program = data!("jit_shape_wide_arith.py");
    same_everywhere(program, "(893.75, 1950)\n");
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-dump=asm"], program);
    assert!(listing.contains("call:num_arith") && !listing.contains(" CALLG "), "{listing}");
}

/// The `--jit-dump=asm` listing sections of the traces recorded in function `name`.
fn traces_in<'a>(listing: &'a str, name: &str) -> Vec<&'a str> {
    let marker = format!(" at {name} (");
    listing
        .split("=== trace ")
        .skip(1)
        .filter(|section| section.lines().next().is_some_and(|head| head.contains(&marker)))
        .collect()
}

/// JS `g.next()` and `g.next(v)` in a hot loop: the method lookup through
/// `Generator.prototype` (whose `[[Prototype]]` is a metadata override) and both generator
/// bodies are in the trace, no generic step; exhausted generators, a throw in a body and a
/// prototype override changed under a trace keep the interpreter's answers.
#[test]
fn javascript_generator_next_inlines_the_body() {
    let program = data!("jit_shape_gen_next.js");
    same_everywhere(
        program,
        "1490058 0 0end0true,0end1true,1end2true,3end3true 244650 boom 700 true 8991\n",
    );
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-dump=asm"], program);
    let steps = traces_in(&listing, "steps");
    assert!(!steps.is_empty(), "no trace of the loop:\n{listing}");
    for trace in steps {
        assert!(!trace.contains("CALLG"), "a generic step:\n{trace}");
    }
}

/// Python `g.__next__()` and `g.send(x)` as method calls: the bodies are inlined as for
/// `next(g)`; exhaustion, a fresh generator sent a value and a raise in a body keep the
/// interpreter's answers.
#[test]
fn python_generator_method_calls_inline_the_body() {
    let program = data!("jit_shape_gen_send.py");
    same_everywhere(
        program,
        "1487237 [3, 6, \"can't send non-None value to a just-started generator\"] (244650, (700,))\n",
    );
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-dump=asm"], program);
    let steps = traces_in(&listing, "steps");
    assert!(!steps.is_empty(), "no trace of the loop:\n{listing}");
    for trace in steps {
        assert!(!trace.contains("CALLG"), "a generic step:\n{trace}");
    }
}

/// The `[jit] start side trace …` lines of `log` that start a side trace of a side trace at
/// the pc that side trace started at: a guard failing at every start (a start chain).
fn start_chains(log: &str) -> Vec<&str> {
    let mut started = std::collections::HashMap::new();
    let mut chains = Vec::new();
    for line in log.lines() {
        // `[jit] install side trace N of trace P exit E at pc C, …`
        if let Some(rest) = line.strip_prefix("[jit] install side trace ")
            && let Some((id, rest)) = rest.split_once(' ')
            && let Some((_, pc)) = rest.split_once(" at pc ")
        {
            started.insert(id.to_owned(), pc.split(',').next().unwrap_or("").to_owned());
        }
        // `[jit] start side trace of trace P exit E at pc C`
        if let Some(rest) = line.strip_prefix("[jit] start side trace of trace ")
            && let Some((parent, rest)) = rest.split_once(' ')
            && let Some((_, pc)) = rest.split_once(" at pc ")
            && started.get(parent).is_some_and(|start| start == pc)
        {
            chains.push(line);
        }
    }
    chains
}

/// `new RangeError(i)` thrown on every pass of a hot loop: the trace constructs each error
/// itself (`js_new_error`, through the class's own `__new__`), so no guard after the `new`
/// fails and no exit of the loop turns hot.
#[test]
fn a_hot_loop_constructs_builtin_errors_in_the_trace() {
    let program = data!("jit_shape_js_error.js");
    same_everywhere(program, "88890\n");
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    assert!(
        !log.contains("[jit] hot exit"),
        "an exit of the loop turned hot:\n{log}"
    );
}

/// The same error thrown from a function inlined two calls deep: the inlined frames' stack
/// locations reach the error, and no side trace starts again where its parent started (the
/// chain a helper declining at every pass grew).
#[test]
fn errors_constructed_in_inlined_frames_keep_their_stack() {
    let program = data!("jit_shape_js_error_frames.js");
    same_everywhere(program, "88890 d>c>main\n");
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    let chains = start_chains(&log);
    assert!(chains.is_empty(), "side traces chained at their start {chains:?}:\n{log}");
}

/// Every built-in Error class, constructed in a hot loop with each kind of primitive message
/// and none, and an `Error` with a `cause`: the same names, messages, strings, classes and
/// stack headings (node's) under every tier.
#[test]
fn builtin_errors_have_the_same_fields_under_every_tier() {
    same_everywhere(
        data!("jit_shape_js_error_fields.js"),
        "35 224291674\nError|\"7\"|Error: 7|true|true|Error: 7\n\
         Error|\"outer\"|Error: outer|true|true|Error: outer 5\n\
         message 0 3999 2 3\n",
    );
}

/// The helpers a trace calls to build, raise and catch an exception.
const RAISING: [&str; 5] = [
    "call:js_new_error",
    "call:raise_caught",
    "call:raise_through",
    "call:exc_swap",
    "call:exc_set",
];

/// `throw new RangeError(i)` caught by a clause that only tests the error's class or ignores
/// it, in the loop's frame and through inlined calls: nothing of the exception is left in
/// any trace (jit.md §11 "Elided exceptions").
#[test]
fn a_throw_its_catch_clause_cannot_observe_is_elided() {
    let program = data!("jit_shape_js_throw_elided.js");
    same_everywhere(program, "15000 30000 90000 20000/10000\n");
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-dump=ir"], program);
    let left: Vec<&str> = RAISING
        .into_iter()
        .filter(|helper| listing.contains(helper))
        .collect();
    assert!(left.is_empty(), "the traces still call {left:?}:\n{listing}");
}

/// The same throws when the error is observed after all, or stops being unobservable while
/// the loop runs (the clause's class replaced, `Symbol.hasInstance` defined, the message
/// turned into an object, arithmetic leaving the int range inside the clause): node's output
/// under every tier, with the `catch` parameter's scoping unchanged.
#[test]
fn observed_throws_are_raised_for_real() {
    same_everywhere(
        data!("jit_shape_js_throw_observed.js"),
        "20000/10000 20000/10000 70368744187664 30000/10000 30000\n\
         30000:29999:true:RangeError: 29999\n\
         30000:29999 15000/15000 10000/20000/30000\n\
         undefined,c0c1c2,r,0,2,outer,f,t,ab,a\n\
         30000\n",
    );
}

/// A clause that takes a step through the interpreter, which only the recording finds: the
/// elision is given up once, and the next recording of the loop raises there natively
/// instead of being given up again.
#[test]
fn a_clause_found_observing_is_recorded_without_the_elision() {
    let program = data!("jit_shape_js_throw_stepped.js");
    same_everywhere(program, "60000\n");
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    let given_up = log
        .lines()
        .filter(|line| line.starts_with("[jit] abort") && line.contains("elided exception observed"))
        .count();
    assert_eq!(given_up, 1, "{log}");
    assert!(
        log.contains("[jit] install trace 1: loop at pc "),
        "the loop was not recorded again:\n{log}"
    );
}

/// What the interpreter remembers about error classes by their versions (which `new` only
/// fills the prepared layout, the stack limit, which thrown types a clause takes as they
/// are, `instanceof` answers) follows every change a program makes to them, and errors
/// built from one stack and one layout stay independent: a deleted or redefined `message`,
/// a replaced `stack` and a late `Symbol.hasInstance` show on that error or class alone.
#[test]
fn remembered_error_classes_follow_their_changes() {
    same_everywhere(
        data!("jit_shape_js_error_versions.js"),
        include_str!("data/jit_shape_js_error_versions.js.out"),
    );
}

/// A counted loop of about fifteen instructions an iteration branching on the counter's
/// parity, in Python and JavaScript. The strip unroll records a whole number of the
/// branch's periods (two iterations): with three, the loop body's first copy expects the
/// parity of the pre-roll's first iteration and fails at every entry, leaving through a
/// side trace every fourth iteration.
#[test]
fn a_strip_unrolled_loop_stays_in_phase_with_a_parity_branch() {
    for program in [data!("jit_shape_parity.py"), data!("jit_shape_parity.js")] {
        same_everywhere(program, "20000 280000\n");
        let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
        assert!(
            log.lines()
                .any(|line| line.starts_with("[jit] install trace") && line.contains(": loop at pc ")),
            "no trace at the loop anchor of {program}:\n{log}"
        );
        assert!(
            !log.contains("hot exit") && !log.contains("side trace"),
            "a parity guard of {program} exits:\n{log}"
        );
    }
}

/// `sort` and `toSorted` by the comparators `a - b` and `b - a`, which sort numbers natively,
/// and `reduce` by `a + b`, which folds them in one loop. The natively sorted inputs: ints
/// in a narrow and a wide range, floats, both zeros and floats equal to ints (whose order
/// `Object.is` tells), infinities, the neighbours of the immediate-int bounds, 3000
/// elements of each kind against a comparator that is called, and an `Array` subclass
/// sorted where it is. The inputs left to the general path: `NaN`, `undefined`, holes,
/// strings, objects, BigInt, frozen and accessor elements, array-likes and a proxy; and
/// stability under comparators of another shape. `reduce` resumes its calls at the element
/// that stops the loop with the sum so far, and still throws on an empty array.
#[test]
fn numeric_comparators_sort_and_fold_as_the_general_path_does() {
    same_everywhere(
        data!("jit_shape_numeric_sort.js"),
        include_str!("data/jit_shape_numeric_sort.js.out"),
    );
}

/// The `hits=` count of the `--cache-stats` line for `JS_BINOP` sites.
fn binop_hits(stats: &str) -> Option<u64> {
    let line = stats.lines().find(|line| line.starts_with("cache-stats kind=js-binop "))?;
    line.split_whitespace().find_map(|field| field.strip_prefix("hits="))?.parse().ok()
}

/// Two comparators and a reducer used once each, over 4000 numbers: they are classified
/// from their instructions before they have ever run. The interpreter executes fewer of
/// their operations than the `n - 1` calls any sort by comparisons makes, and the JIT
/// selects no self-hosted kernel for them.
#[test]
fn a_comparator_is_classified_before_its_first_call() {
    let program = data!("jit_shape_first_comparator.js");
    same_everywhere(program, "0 4000 4000 0 8001917\n");
    let (_, stats) = run(&["--jit=off", "--baseline=off", "--cache-stats"], program);
    assert!(
        binop_hits(&stats).is_some_and(|hits| hits < 3999),
        "the comparators were called:\n{stats}"
    );
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    assert!(!log.contains("callback kernel"), "a kernel was selected:\n{log}");
}

/// `String.prototype.split` with a literal separator cuts at UTF-16 units and honours its
/// limit, and `Array.prototype.join` pairs lone surrogates across its parts, whatever width
/// the strings are stored in: Latin-1 and UCS-2 operands take the code-point kernels Python's
/// `str.split` and `str.join` use, astral ones, an empty or absent separator, holes and
/// non-string elements the UTF-16 paths.
#[test]
fn js_split_and_join_keep_utf16_units_on_the_code_point_kernels() {
    same_everywhere(
        data!("jit_shape_split_join_units.js"),
        include_str!("data/jit_shape_split_join_units.out"),
    );
}

/// A JavaScript loop joining an array it holds unchanged takes the join plan Python's
/// `str.join` has: one `list_items_match` against the recorded items, the result a sunk
/// `NEWSTR`, and the case conversions and split lengths of that fixed content folded, so no
/// string builtin is called in the loop.
#[test]
fn a_javascript_join_of_an_unchanged_array_leaves_the_loop() {
    let program = data!("jit_shape_join_plan.js");
    same_everywhere(program, "7680000\n");
    let listing = ir_listing(program);
    assert!(listing.contains("call:list_items_match"), "no join plan:\n{listing}");
    assert!(
        !listing.contains("call:js_leaf") && !listing.contains("call:js_split_length"),
        "a string builtin is still called:\n{listing}"
    );
}

/// The join plan gives way to the real calls whenever its witness or a guard fails: an item
/// replaced (even by an equal string that is another object), the length set, pushes, pops,
/// holes, non-string items and items or separators whose `toString` changes the array, a
/// varying, absent or non-string separator, surrogates pairing across parts, case mappings
/// that change length, an escaping result, and own or patched `join`, `split` and case
/// methods.
#[test]
fn the_javascript_join_plan_follows_every_change_of_the_array() {
    same_everywhere(
        data!("jit_shape_join_plan_edges.js"),
        include_str!("data/jit_shape_join_plan_edges.out"),
    );
}

/// The `cells:` lines of `program`'s bytecode listing: the bindings its code reads as cells.
fn cell_lines(program: &str) -> Vec<String> {
    let (listing, _) = run(&["--dump=bc"], program);
    listing.lines().filter(|line| line.trim_start().starts_with("cells:")).map(str::to_owned).collect()
}

/// Primitive `const`s declared before any statement that can run code are constants in the
/// hoisted functions too: no code object keeps a cell for `N` or `LIMIT`, while `AFTER`,
/// declared after a `let`, stays a binding. Parameters, locals and block bindings of the
/// same name shadow them, and generators, async functions and class bodies read them.
#[test]
fn prefix_constants_fold_into_hoisted_functions() {
    let program = data!("jit_shape_js_const_prefix.js");
    same_everywhere(
        program,
        "10,-2.5,s,true,,,5000,4,5 1 2 inner numberstringundefinedobject 11 10\n\
         10,11 10 10 6 10,-2.5,s,true,,,5000,4,6\n25010 25010 4990 4990\n10\n",
    );
    let cells = cell_lines(program);
    assert!(
        !cells.iter().any(|line| line.contains(" N ") || line.contains(" LIMIT ")),
        "a prefix constant is still read through a cell: {cells:?}"
    );
    assert!(cells.iter().any(|line| line.contains(" AFTER ")), "`AFTER` was folded: {cells:?}");
}

/// A hoisted function called before a `const`'s initializer (from a statement, a class
/// static block, a later declarator of the same list) throws `ReferenceError`, and returns
/// the value afterwards: such constants stay cells.
#[test]
fn a_const_a_hoisted_function_can_reach_early_keeps_its_dead_zone() {
    let program = data!("jit_shape_js_const_tdz.js");
    same_everywhere(
        program,
        "ReferenceError 1 ReferenceError number ReferenceError 8 ReferenceError 4 85000\n",
    );
    let cells = cell_lines(program);
    assert!(cells.iter().any(|line| line.contains(" N ")), "`N` was folded: {cells:?}");
}

/// An assignment to a prefix `const` throws `TypeError` and direct `eval` reads it by name,
/// beside functions that only read it.
#[test]
fn a_written_or_evaluated_prefix_const_stays_one_binding() {
    same_everywhere(data!("jit_shape_js_const_observed.js"), "true 10 5010 s10 21 50000 50000\n");
}

/// `++`/`--`, `x + k`, `k + x`, `x - k` and a closure variable read, each followed by the
/// compare-and-branch the interpreter runs inside them: counters crossing 2**46 in both
/// directions (floats from there on), every comparison with NaN, -0, the range bounds and
/// non-numbers on either side as taken and untaken branches, a closure variable read in its
/// dead zone, 4000 allocating back edges per pair, and compares that are loop headers
/// entered from the instruction before them once the JIT has compiled them.
#[test]
fn a_compare_run_inside_the_instruction_before_it_keeps_every_edge() {
    let program = data!("jit_shape_js_fused_compare.js");
    same_everywhere(program, include_str!("data/jit_shape_js_fused_compare.js.out"));
    let (_, log) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=trace"], program);
    let headers = log.lines().filter(|line| line.contains(" Loop at header pc ")).count();
    assert!(headers >= 3, "the compares at loop headers were not compiled:\n{log}");
}

/// Template literals of one to twenty parts, `String(x)` and `padStart`/`padEnd` over ints of
/// every digit count and both ends of the immediate range, floats, BigInts, symbols, objects
/// with conversion methods (the order and count of their calls, what they throw), Latin-1,
/// two-byte, astral and lone-surrogate text, a shadowed, reassigned and subclassed `String`,
/// a replaced `padStart` and pad lengths past the longest string: cold, and in loops whose
/// part kinds change under the compiled code. The traces still join hot templates by a plan
/// and measure the ones only their length is taken of, so the loops reach those helpers.
#[test]
fn javascript_template_parts_convert_and_pad_as_node_does() {
    let program = data!("jit_shape_js_template_parts.js");
    let expected = include_str!("data/jit_shape_js_template_parts.js.out");
    same_everywhere(program, expected);
    let (stdout, _) = run(&["--jit=off", "--baseline=always"], program);
    assert_eq!(stdout, expected, "under the baseline tier alone");
    let listing = ir_listing(program);
    for helper in ["call:js_plan_length", "call:str_plan"] {
        assert!(listing.contains(helper), "no {helper} in the traces");
    }
    // Two to four typed parts join through `js_concatN`; other builds through `str_build`.
    assert!(
        listing.contains("call:str_build") || listing.contains("call:js_concat"),
        "no string build in the traces"
    );
}
/// Named loads, stores and method calls whose site is warm on one receiver and then meets
/// what its cached way must not serve: an accessor or a read-only descriptor put on the
/// instance or the literal, a frozen, sealed or non-extensible receiver, a field deleted and
/// added again, a method replaced, shadowed, deleted or turned into a getter along the
/// prototype chain, other classes (same fields in another order, subclasses with more),
/// literals, arrays, functions, natives, primitives, `null` and proxies at the same site, a
/// setter put on `Object.prototype` after an add-property site is warm, an instance that
/// outgrows its inline fields, and a replaced method read again after allocation churn.
#[test]
fn a_warm_property_site_rechecks_what_it_cached() {
    let program = data!("jit_shape_js_property_sites.js");
    let expected = include_str!("data/jit_shape_js_property_sites.js.out");
    same_everywhere(program, expected);
    // The baseline tier alone, declined trace entries, poisoned site caches, the `match`
    // driver, and a collection at every allocation (a site holds its method weakly).
    for flags in [
        &["--jit=off", "--baseline=always"][..],
        &["--jit=on", "--baseline=off", "--jit-stress"],
        &["--jit=off", "--baseline=off", "--deopt-stress"],
        &["--jit=off", "--baseline=off", "--driver=match"],
        &["--jit=off", "--baseline=off", "--gc-stress"],
    ] {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
}

/// Builtin methods the interpreter answers inside the call instruction (array push and pop,
/// `charCodeAt`, Map and Set lookups and stores, scans) on receivers and arguments that take
/// the leaf and on ones that must not; the expected output is node's.
#[test]
fn javascript_method_leaves_answer_as_the_native_bodies_do() {
    let program = data!("jit_shape_js_method_leaves.js");
    let expected = include_str!("data/jit_shape_js_method_leaves.js.out");
    same_everywhere(program, expected);
    for flags in [
        &["--jit=off", "--baseline=always"][..],
        &["--jit=on", "--baseline=off", "--jit-stress"],
        &["--jit=off", "--baseline=off", "--deopt-stress"],
        &["--jit=off", "--baseline=off", "--driver=match"],
        &["--jit=off", "--baseline=off", "--gc-stress"],
    ] {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
}

/// Object spread, rest and literal definition, private writes, `new` of a class constructor
/// that reads `arguments`, and native leaves all record inside inlined frames.
#[test]
fn javascript_inline_intrinsics() {
    let program = data!("jit_shape_js_inline_intrinsics.js");
    same_everywhere(program, "inline intrinsics ok\n");
    let listing = ir_listing(program);
    for helper in ["js_original_arguments", "js_native_four", "js_private_read", "js_numeric_leaf"] {
        assert!(listing.contains(&format!("call:{helper}")), "missing {helper}\n{listing}");
    }
}
