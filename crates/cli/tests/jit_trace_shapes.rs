//! Inspect the trace events, IR, assembly and bytecode of the `jit_shape_*` regressions.
//! Non-dumping tier runs compare guest output in the fixtures themselves.

use std::process::Command;

/// The path of `tests/data/NAME`.
macro_rules! data {
    ($name:literal) => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/", $name)
    };
}

/// Runs x2 with `flags` on `program`, verifying every closed recording's IR: its stdout and
/// stderr.
fn run(flags: &[&str], program: &str) -> (String, String) {
    run_env(flags, &[], program)
}

fn run_env(flags: &[&str], envs: &[(&str, &str)], program: &str) -> (String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_x2"));
    cmd.args(flags)
        .arg(program)
        .env_remove("X2_JIT_VEC")
        .env("PYTHONHASHSEED", "0")
        .env("X2_JIT_VERIFY", "1");
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 {flags:?} {envs:?} failed: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
}

/// The tier combinations a program's output is checked under.
const TIERS: [&[&str]; 4] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=on", "--baseline=off"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=on", "--jit-hotloop=3"],
];

/// A call continuation linked into the scheduler's loop must grow its own path after blacklisting.
#[test]
fn a_stitch_tail_grows_a_side_at_a_blacklisted_header() {
    let source = include_str!("../../../bench/richards.py");
    let (source, _) = source.rsplit_once("\nmain()").expect("benchmark entry");
    let probe = r"
import _jit as jit
from _x2 import code_info

jit.events()
for _ in range(2):
    scheduler = Scheduler()
    Idle(scheduler, 10000)
    Worker(scheduler)
    Handler(scheduler, 2, 4)
    Handler(scheduler, 3, 5)
    Device(scheduler, 4)
    Device(scheduler, 5)
    scheduler.run()
    assert (scheduler.queued, scheduler.holds) == (23246, 9297)

header, = code_info(Scheduler.run)['loops']
events = jit.events()
blacklist = next(i for i, e in enumerate(events)
                 if e['text'] == 'blacklist anchor at pc %d' % header)
assert jit.trace_at(Scheduler.run, header) is None
stitch = next(e for e in reversed(events[:blacklist])
              if e['kind'] == 'install' and e['trace_kind'] == 'stitch'
              and e['code'] is Scheduler.run.__code__)
assert stitch['link'] == 'root', 'the stitch must originally link to the loop root'
tail = jit.trace(stitch['trace']).exits()[-1]
assert tail['pc'] == header and tail['kind'] == 'guard' and tail['count'] > 0, tail
current = jit.trace_at(Scheduler.run, stitch['pc'])
assert current is not None and any(e['side'] for e in current.exits())
";
    run(&["--jit=on", "-c"], &format!("{source}\n{probe}"));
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

/// `hot` creates closures on every iteration over an environment already in the
/// frame. An allocation exit must be able to replay the whole MAKE_FUNCTION.
#[test]
fn shared_closures_reuse_the_environment_in_native_code() {
    for baseline in ["--baseline=off", "--baseline=on"] {
        let (out, log) = run(
            &["--jit=on", baseline, "--jit-hotloop=3", "--jit-dump=trace"],
            data!("js_shared_environment_jit.js"),
        );
        assert_eq!(out, include_str!("data/js_shared_environment_jit.out"));
        assert!(!log.contains("invalid IR:"), "{log}");
        assert!(log.lines().any(|line| {
            line.starts_with("[jit] summary trace ") && line.contains(" at hot pc ")
                && (summary_count(line, " slow entries") > 0 || summary_count(line, " fast entries") > 0)
        }), "no native entry for hot under {baseline}:\n{log}");
    }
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
    // Fibonacci leaves the immediate-int range soon after the JS warmup, and at the default
    // threshold a loop's first trip in its code's first activation waits longer still. This
    // check requires installing an integer trace first, not tracing an already-wide sum: a
    // chosen threshold records at the trip.
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-hotloop=50", "--jit-dump=trace"], program);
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
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    assert_eq!(retyped(&log).len(), 2, "`phases` and `text` once, `mixed` never:\n{log}");
    assert!(!log.contains("blacklist"), "an anchor was given up:\n{log}");

    let program = data!("jit_shape_retyped.py");
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    assert_eq!(retyped(&log).len(), 2, "`flip` and `once`, once each:\n{log}");
    assert!(!log.contains("blacklist"), "an anchor was given up:\n{log}");
}

/// The lines retiring a trace because a loop's item changed type.
fn item_retyped(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.contains("retire trace") && line.contains("a loop's item changed type"))
        .collect()
}

/// Whether `log` ends with a live root loop trace at `name`, and the loop's root was retired
/// before it (the retraining).
fn retrained_root(log: &str, name: &str) -> bool {
    let marker = format!(" Loop at {name} pc ");
    let roots: Vec<&str> = log
        .lines()
        .filter(|line| line.starts_with("[jit] summary trace ") && line.contains(&marker))
        .collect();
    roots.iter().any(|root| !root.contains("(retired)"))
        && log.lines().any(|line| {
            line.starts_with("[jit] summary trace ")
                && line.contains(&format!(" Loop (retired) at {name} pc "))
        })
}

/// Pairing across guards can make several exits replay at the same instruction. The
/// per-site cap then refuses a third side, without blacklisting the loop's anchor.
fn check_item_anchors(log: &str) {
    for line in log.lines().filter(|line| line.contains("blacklist")) {
        assert!(line.starts_with("[jit] abort side trace ")
            && line.ends_with(": side trace site budget (blacklisted)"), "an anchor was given up:\n{log}");
    }
    assert!(log.lines().any(|line| line.starts_with("[jit] summary trace ")
        && line.contains(" Loop at flipping pc ")), "no live flipping root:\n{log}");
}

/// Loops whose items (an array's or list's, unpacked from `enumerate`, fed to `sum` by a
/// generator) or invariant factor are ints in their first runs and floats from then on are
/// retrained once each and end on a live root recorded on floats, instead of running every
/// pass through the old root's failing check and a side trace. A loop given int and float
/// lists in turn is retrained at most once. No anchor is given up.
#[test]
fn a_loop_whose_items_changed_type_is_retrained_once() {
    let program = data!("jit_shape_item_retyped.py");
    let (out, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    assert_eq!(out, "666666.6666666666 666666.6666666666 2000000.0 666666.6666666666 1333000.0\n");
    let retrained = item_retyped(&log).len();
    assert!(
        (4..=5).contains(&retrained),
        "`fed`, `plain`, `weighted`, `counted` once, `flipping` at most once:\n{log}"
    );
    for name in ["fed.<locals>.<genexpr>", "plain", "weighted.<locals>.<genexpr>", "counted"] {
        assert!(retrained_root(&log, name), "`{name}` was not retrained:\n{log}");
    }
    check_item_anchors(&log);

    let program = data!("jit_shape_item_retyped.js");
    let (out, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    assert_eq!(out, "666666.6666666666 999500 1333000\n");
    let retrained = item_retyped(&log).len();
    assert!((2..=3).contains(&retrained), "`total`, `scaled` once, `flipping` at most once:\n{log}");
    for name in ["total", "scaled"] {
        assert!(retrained_root(&log, name), "`{name}` was not retrained:\n{log}");
    }
    check_item_anchors(&log);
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

/// Guarded stdlib calls execute direct native leaves, but a lookup or coercion change falls
/// back to the runtime without replaying an effect.
#[test]
fn javascript_native_leaves_trace() {
    let program = data!("jit_js_native_leaves.js");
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
    assert!(listing.split("=== trace ").any(|block| block.contains(" at keepIterator ")
        && block.contains(" obj NEWOBJ ") && block.contains("call:js_table_iter_next ")),
        "missing native iterator creation and step");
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
    ] {
        assert!(listing.contains(&format!("call:{helper} ")), "missing {helper}");
    }
}

/// Map and Set operations on keys a float LCG computes (integral floats, which SameValueZero
/// makes ints) and on computed word-sized `BigInt`s probe the table in the trace, with no
/// table helper but the bookkeeping of a proved insertion or deletion; the fixture checks
/// iteration order, live iterators, `-0`/NaN keys and a patched `Map.prototype.get` itself.
#[test]
fn javascript_map_keys_probe_inline() {
    let program = data!("jit_js_map_keys.js");
    for tier in TIERS {
        assert_eq!(run(tier, program).0, "map keys ok\n", "under {tier:?}");
    }
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=7", "--jit-dump=asm"], program);
    assert!(listing.lines().any(|line| line == "map keys ok"));
    let inline = |function: &str| {
        listing.split("=== trace ").any(|block| block.contains(&format!(" at {function} "))
            && block.contains(" TPROBE ")
            && !["call:js_table_read", "call:js_table_store", "call:js_table_delete"]
                .iter()
                .any(|helper| block.contains(helper)))
    };
    assert!(inline("floatLru"), "float keys still call the table helpers:\n{listing}");
    assert!(inline("bigLru"), "BigInt keys still call the table helpers:\n{listing}");
    assert!(inline("bigReads"), "BigInt reads still call the table helpers:\n{listing}");
    assert!(inline("bigFromNumber"), "BigInt(n) keys still call the table helpers:\n{listing}");
    assert!(listing.split("=== trace ").any(|block| block.contains(" at subclassOps ") && block.contains(" TPROBE ")),
        "a Map subclass's inherited builtins do not probe its table:\n{listing}");
    // WeakMap/WeakSet methods run on their guarded table, not through the generic native call.
    assert!(listing.split("=== trace ").any(|block| block.contains(" at weakOps ")
        && block.contains("call:js_table_read") && block.contains("call:js_table_store")
        && !block.contains("call:trace_native")),
        "WeakMap/WeakSet still take the generic native call:\n{listing}");
}

/// `Set.add`/`has` of class instances loaded untyped from an array probe the table in the
/// trace (the key guarded an object and no `BigInt`); reads of an array with holes test its
/// hole bitmap without the `js_list_own` call, and filling a hole (not the last) updates the
/// bitmap and count in the trace without `js_list_set`; `get`/`has` of a key built afresh
/// compare it with the entry the table hints, without the table helper.
#[test]
fn javascript_identity_keys_and_holes_inline() {
    let program = data!("jit_shape_identity_keys.js");
    for tier in TIERS {
        assert_eq!(run(tier, program).0, "identity keys ok\n", "under {tier:?}");
    }
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=7", "--jit-dump=asm"], program);
    let traced = |function: &str, wanted: &[&str], unwanted: &[&str]| {
        listing.split("=== trace ").any(|block| block.contains(&format!(" at {function} "))
            && wanted.iter().all(|text| block.contains(text))
            && !unwanted.iter().any(|text| block.contains(text)))
    };
    assert!(traced("observe", &[" TPROBE "], &["call:js_table_read", "call:js_table_store"]),
        "object keys still call the table helpers:\n{listing}");
    assert!(traced("lazyFill", &[" XSTORE "], &["call:js_list_own", "call:js_list_set"]),
        "holey reads or hole fills still call js_list_own or js_list_set:\n{listing}");
    let lookup_loops: Vec<&str> = listing.split("=== trace ")
        .filter(|block| block.split('\n').next().is_some_and(|head| head.contains(" loop at paintLookup ")))
        .collect();
    assert!(!lookup_loops.is_empty() && lookup_loops.iter().all(|block| !block.contains("call:js_table_read")),
        "fresh string keys still call the table helper:\n{listing}");
}

/// A method with a loop of its own that returns before the loop (a computed's clean
/// `refresh`) and already has an entry trace is inlined along that early return by the hot
/// loop's trace, which then needs no link into the entry trace and no stitch trace after the
/// call (`Stitch at Node.read`).
#[test]
fn javascript_loop_callee_inlines_its_early_return() {
    let program = data!("jit_shape_loop_callee.js");
    let flags = ["--jit=on", "--baseline=off", "--hot-func=20", "--hot-loop=300"];
    assert_eq!(run(&flags, program).0, "loop callee ok\n");
    let traced = [&flags[..], &["--jit-dump=trace"]].concat();
    let (out, err) = run(&traced, program);
    assert_eq!(out, "loop callee ok\n");
    assert!(err.contains("Entry at Node.refresh "), "refresh has no entry trace to link to:\n{err}");
    assert!(!err.contains("Stitch at Node.read "), "the early return still links and stitches:\n{err}");
}

/// A method with a loop of its own and an entry trace whose taken path is long (past
/// `LOOP_LINK_BUDGET` instructions) is linked, not inlined: the hot loop's trace ends at the
/// call and a stitch trace resumes after it.
#[test]
fn javascript_long_loop_callee_path_links() {
    let program = data!("jit_shape_loop_callee_budget.js");
    let flags = ["--jit=on", "--baseline=off", "--hot-func=20", "--hot-loop=300", "--jit-dump=trace"];
    let (out, err) = run(&flags, program);
    assert_eq!(out, "loop callee budget ok\n");
    assert!(err.contains("Entry at Cell.render "), "render has no entry trace to link to:\n{err}");
    assert!(err.contains("Stitch at sweep "), "the long path was inlined instead of linked:\n{err}");
}

/// Python dict and `OrderedDict` LRUs: `k in d` and `d.get(k, default)` probe the table in
/// the trace (an `OrderedDict` too), and `next(iter(d))` steps the fresh dict iterator
/// without the generic call; the fixture checks order, equal keys of other types, leading
/// holes and size changes itself.
/// Overwriting a present key of an `OrderedDict` (whose `__setitem__` is dict's for an
/// overwrite) stores into its entry in the trace, without the native setter's call.
#[test]
fn python_odict_overwrite_stores_inline() {
    let program = data!("jit_odict_overwrite.py");
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-dump=asm"], program);
    assert!(listing.lines().any(|line| line == "odict overwrite ok"), "{listing}");
    assert!(listing.split("=== trace ").any(|block| block.contains(" loop at overwrite ")
        && block.contains(" DPROBE ") && !block.contains("call:trace_native")),
        "an OrderedDict overwrite still calls its setter:\n{listing}");
}

#[test]
fn python_dict_lru_probes_inline() {
    let program = data!("jit_dict_lru.py");
    for tier in TIERS {
        assert_eq!(run(tier, program).0, "dict lru ok\n", "under {tier:?}");
    }
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=7", "--jit-dump=asm"], program);
    let traced = |function: &str, wanted: &[&str], unwanted: &[&str]| {
        listing.split("=== trace ").any(|block| block.contains(&format!(" at {function} "))
            && wanted.iter().all(|text| block.contains(text))
            && !unwanted.iter().any(|text| block.contains(text)))
    };
    assert!(traced("dict_lru", &[" DPROBE ", "call:dict_iter_next"], &["call:contains"]),
        "dict LRU still calls `contains` or steps next() generically:\n{listing}");
    assert!(traced("odict_lru", &[" DPROBE "], &["call:contains", "call:dict_lookup"]),
        "OrderedDict membership or get still calls the helpers:\n{listing}");
}

/// The number before `what` in a `[jit] summary trace` line (`4649 fast entries`).
fn summary_count(line: &str, what: &str) -> u64 {
    line.split(what)
        .next()
        .and_then(|head| head.rsplit(' ').next())
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("no {what:?} count in {line}"))
}

/// Counter loops (`defaultdict(int)` and `Counter` subscription, `d.get(k, 0) + 1`, and a
/// short inner loop over `(dict, mask)` pairs) whose keys miss, then hit, then miss again
/// stay in compiled code: a loop recorded on misses is recorded again at most once, when its
/// keys start hitting (its counters' miss guards), and they are entered from the interpreter
/// or baseline code only a few times, not at every pass that changes between a hit and a miss.
#[test]
fn mixed_hit_and_miss_counters_stay_in_their_traces() {
    let program = data!("jit_shape_counters.py");
    for tier in TIERS {
        assert_eq!(run(tier, program).0, "counters ok\n", "under {tier:?}");
    }
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    for function in ["by_default", "by_counter", "by_get", "nested"] {
        let at = format!(" at {function} pc ");
        let traces: Vec<&str> = log
            .lines()
            .filter(|line| line.starts_with("[jit] summary trace ") && line.contains(&at))
            .collect();
        assert!(!traces.is_empty(), "no trace of {function}:\n{log}");
        let retired = traces.iter().filter(|line| line.contains("(retired)")).count();
        assert!(retired <= 1, "{function} was recorded again {retired} times:\n{log}");
        let reentries: u64 = traces.iter().map(|line| summary_count(line, " fast entries")).sum();
        assert!(reentries <= 64, "{function} left its traces {reentries} times:\n{log}");
    }
}

/// Members of `Buffer` and user typed-array subclass instances (metadata, elements, a subclass
/// method, `%TypedArray%.prototype.at`) compile without generic calls; the fixture checks
/// methods patched on the subclass, kind and `Buffer` prototypes, own properties shadowing
/// methods and getters, a prototype getter, a detached buffer and a replaced `[[Prototype]]`.
#[test]
fn typed_array_subclass_members_compile_inline() {
    let program = data!("jit_typed_subclass_members.js");
    for tier in TIERS {
        assert_eq!(run(tier, program).0, "typed subclass members ok\n", "under {tier:?}");
    }
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=7", "--jit-dump=asm"], program);
    assert!(listing.split("=== trace ").any(|block| block.contains(" loop at hot ") && !block.contains(" CALLG ")),
        "typed-array subclass members still take generic calls:\n{listing}");
}

/// Members of instances of JS classes extending `Array` (subclass and `Array.prototype`
/// methods, `length`, element reads and writes) compile without generic calls; the fixture
/// checks methods patched on the subclass and `Array.prototype`, own properties stored by a
/// constructor or shadowing a method, a prototype accessor, holes and truncation.
#[test]
fn array_subclass_members_compile_inline() {
    let program = data!("jit_array_subclass_members.js");
    for tier in TIERS {
        assert_eq!(run(tier, program).0, "array subclass members ok\n", "under {tier:?}");
    }
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=7", "--jit-dump=asm"], program);
    assert!(listing.split("=== trace ").any(|block| block.contains(" loop at hot ") && !block.contains(" CALLG ")),
        "Array subclass members still take generic calls:\n{listing}");
}

/// Method loads on builtin subclass instances (dict, int, `OrderedDict`, str, list, tuple,
/// bytes, set, exceptions … in each representation) check the instance `__dict__` field in
/// place instead of calling `attr_lookup`; the fixture checks a method patched on the class,
/// an instance attribute shadowing it, a materialised `__dict__`, `__getattr__` and
/// `__getattribute__` hooks added mid-loop, and `__slots__` reads.
#[test]
fn builtin_subclass_method_loads_check_the_dict_field_inline() {
    let program = data!("jit_builtin_subclass_attrs.py");
    for tier in TIERS {
        assert_eq!(run(tier, program).0, "builtin subclass attrs ok\n", "under {tier:?}");
    }
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=7", "--jit-dump=asm"], program);
    assert!(listing.split("=== trace ").any(|block| block.contains(" at methods ")
        && !block.contains("call:attr_lookup")),
        "dict/int subclass method loads still call attr_lookup:\n{listing}");
    assert!(listing.split("=== trace ").any(|block| block.contains(" at families ")
        && !block.contains("call:attr_lookup")),
        "list/str/tuple subclass method loads still call attr_lookup:\n{listing}");
}

/// The whole program: divisors of both signs of the dividend, wide ints, a divisor that
/// varies at every pass, one that changes between calls, a zero divisor, an attribute.
const DIVISORS: &str = include_str!("data/jit_shape_divisors.py.out");

#[test]
fn divisors_keep_floor_semantics_under_every_tier() {
    let program = data!("jit_shape_divisors.py");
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

/// Divisors in locals that are not powers of two, one negative, over dividends of both
/// signs: the loop multiplies by their reciprocals (`UMULH`) instead of dividing, with
/// Python's floor semantics.
#[test]
fn other_divisors_in_locals_multiply_by_their_reciprocals() {
    let path = std::env::temp_dir().join(format!("x2_jit_recip_{}.py", std::process::id()));
    let source = "\
def recips(n, m, q):
    total = 0
    x = -n
    for i in range(2 * n):
        total += (x % m) * 3 + (x // q)
        x += 7
    return total

print(recips(5000, 7, -10))
";
    std::fs::write(&path, source).expect("write the program");
    let (stdout, _) = run(
        &["--jit=on", "--jit-dump=ir"],
        path.to_str().expect("a UTF-8 path"),
    );
    let _ = std::fs::remove_file(&path);
    assert!(stdout.ends_with("-29851000\n"), "{stdout}");
    let has = |op: &str| stdout.lines().any(|line| line.contains(op));
    assert!(has(" UMULH "), "no reciprocal:\n{stdout}");
    assert!(!has(" MOD ") && !has(" FLOORDIV "), "still divides:\n{stdout}");
}

/// JavaScript's integer `%` by loaded divisors of both signs over dividends of both signs,
/// negative zero counted: the reciprocal keeps the truncating remainder and its sign.
#[test]
fn javascript_remainders_by_loaded_divisors_multiply_by_their_reciprocals() {
    let path = std::env::temp_dir().join(format!("x2_jit_recip_{}.js", std::process::id()));
    let source = "\
function rems(n, m, q) {
  let t = 0;
  let negZero = 0;
  for (let x = -n; x < n; x += 3) {
    const r = x % m;
    if (Object.is(r, -0)) negZero++;
    t += r * 3 + (x % q);
  }
  return [t, negZero];
}
console.log(JSON.stringify(rems(30000, 7, -10)));
";
    std::fs::write(&path, source).expect("write the program");
    for flags in [&["--jit=on", "--baseline=on"][..], &["--jit=on", "--baseline=off", "--deopt-stress"]] {
        let (stdout, _) = run(flags, path.to_str().expect("a UTF-8 path"));
        assert_eq!(stdout, "[-15,1428]\n", "{flags:?}");
    }
    let (listing, _) = run(&["--jit=on", "--jit-dump=ir"], path.to_str().expect("a UTF-8 path"));
    let _ = std::fs::remove_file(&path);
    let has = |op: &str| listing.lines().any(|line| line.contains(op));
    assert!(has(" UMULH "), "no reciprocal:\n{listing}");
}

/// `seed = (a * seed + c) % m; yield seed`: the product is a 64-bit temporary in the yield's
/// send slot, dead while the generator is suspended. The trace stores `None` there and
/// allocates no big int per `next()`; locals stay visible in `gi_frame.f_locals`.
#[test]
fn a_yield_boxes_no_dead_temporary() {
    let program = data!("jit_shape_sendslot.py");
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

/// A counter over `str` keys the dict already holds (equal, not identical, strings) counts
/// each item inline in its trace: a `DPROBE` on the string's cached hash, no counter call.
#[test]
fn str_counter_hits_probe_inline() {
    let program = data!("jit_shape_str_counter_hits.py");
    for tier in TIERS {
        assert_eq!(run(tier, program).0, "200 100 100 20000\n", "under {tier:?}");
    }
    let listing = ir_listing(program);
    assert!(listing.contains("DPROBE"), "no inline probe:\n{listing}");
    assert!(!listing.contains("call:trace_native_direct"), "a counter call:\n{listing}");
}

/// The seventeen big-int operations of a Myers step become one fused region in the pre-roll
/// and one in the loop body, whose copy names its site with the donation bit set (its
/// outputs reuse the storage of earlier iterations' values); no per-operator helper stays.
#[test]
fn python_bigint_chains_fuse_into_one_limb_loop() {
    let program = data!("jit_shape_bigint_fused.py");
    for tier in TIERS {
        assert_eq!(run(tier, program).0, "4000 1009 246912 138498\n", "under {tier:?}");
    }
    let listing = ir_listing(program);
    assert_eq!(listing.matches("call:int_fused5").count(), 2, "{listing}");
    for helper in ["call:int_and", "call:int_or", "call:int_xor", "call:int_add", "call:int_lshift"] {
        assert!(!listing.contains(helper), "{helper} left:\n{listing}");
    }
    assert_eq!(donating_sites(&listing), 1, "the body copy donates:\n{listing}");
}

/// A six-input region takes eight integer-class arguments including the thread and site.
/// An uninstalled IR dump would also contain the calls, but not execute them.
#[test]
fn six_input_bigint_region_installs_and_keeps_its_operands() {
    let (listing, log) = run(
        &["--jit=on", "--baseline=off", "--jit-dump=ir,trace"],
        data!("jit_shape_bigint_six_inputs.py"),
    );
    assert!(listing.lines().any(|line| line == "687942 212 600223 175988 417064 511525"));
    assert_eq!(listing.matches("call:int_fused6").count(), 2, "{listing}");
    assert!(log.contains(" Loop at mix pc "), "six-input trace did not install:\n{log}");
}

/// Fused regions whose body copy reuses its outputs' storage: their site constant is tagged.
fn donating_sites(listing: &str) -> usize {
    listing
        .lines()
        .filter(|l| l.contains(" KPTR 0x"))
        .filter_map(|l| l.rsplit(" 0x").next()?.split_whitespace().next())
        .filter(|hex| u64::from_str_radix(hex, 16).is_ok_and(|a| a & 1 == 1))
        .count()
}

/// The same chain on JS BigInts fuses too, and its body copy donates although the loop
/// re-checks its carried BigInts' types first. The counted loop records one iteration (no
/// strip group of big-int operations), so the body holds the one copy that donates.
#[test]
fn javascript_bigint_chains_fuse_and_reuse_storage() {
    let program = data!("jit_shape_bigint_fused.js");
    for tier in TIERS {
        assert_eq!(run(tier, program).0, "4000 1009 246912n 138498n\n", "under {tier:?}");
    }
    let listing = ir_listing(program);
    assert_eq!(listing.matches("call:int_fused5").count(), 2, "{listing}");
    assert!(!listing.contains("call:js_bigint_binary"), "an operator left:\n{listing}");
    assert_eq!(donating_sites(&listing), 1, "the body copy donates:\n{listing}");
}

#[test]
fn javascript_bigint_products_cross_pure_calls_without_boxes() {
    let program = data!("jit_shape_bigint_product_call.js");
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
    let listing = ir_listing(shape);
    assert!(!listing.contains("CALLG"), "a generic step:\n{listing}");
}

/// LRU caches on a Map and a Set: an eviction of the key just read at the table's head
/// deletes it without a probe.
#[test]
fn javascript_lru_evictions_delete_the_front() {
    let listing = ir_listing(data!("jit_shape_js_lru.js"));
    assert!(listing.lines().any(|line| line == "lru ok"), "{listing}");
    assert!(listing.contains("call:js_table_delete_front"), "no front eviction:\n{listing}");
}

/// `for … of` over Map/Set iterators steps the table in IR: no generic interpreter step and
/// no call steps an iterator.
#[test]
fn javascript_map_set_loops_step_in_ir() {
    let listing = ir_listing(data!("jit_shape_map_set_loops.js"));
    assert!(listing.lines().any(|line| line == "2970000 1980000"), "{listing}");
    for call in ["CALLG", "call:js_table_iter"] {
        assert!(!listing.contains(call), "{call} in a Map/Set loop:\n{listing}");
    }
}

/// JS counter idioms on a Map (`?? 0`, `|| 0`, `has ? get + 1 : 1`) and on plain and
/// null-prototype objects, whose keys miss, then hit, then miss again: one step for hit and
/// miss alike, so no trace of theirs is retired and their loops leave a trace only to end.
#[test]
fn javascript_mixed_counters_stay_in_their_traces() {
    let program = data!("jit_shape_js_counters.js");
    let (stdout, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    assert_eq!(stdout, "counters ok\n");
    for function in ["mapNullish", "mapOr", "mapHas", "objectOr", "objectNullish"] {
        let at = format!(" at {function} pc ");
        let traces: Vec<&str> = log
            .lines()
            .filter(|line| line.starts_with("[jit] summary trace ") && line.contains(&at))
            .collect();
        assert!(!traces.is_empty(), "no trace of {function}:\n{log}");
        // The fixture replaces `Map.prototype.set` at its end, which invalidates every trace
        // depending on it; a retirement for its exits would be logged as `retire trace N`.
        for line in &traces {
            let id = line.trim_start_matches("[jit] summary trace ").split(' ').next().expect("trace id");
            let retire = format!("[jit] retire trace {id}:");
            assert!(!log.lines().any(|event| event.starts_with(&retire)), "trace {id} of {function} was retired:\n{log}");
        }
        let exits: u64 = traces
            .iter()
            .map(|line| {
                let head = line.split(" counted exits").next().expect("summary line");
                head.rsplit(' ').next().and_then(|count| count.parse::<u64>().ok()).expect("exit count")
            })
            .sum();
        assert!(exits <= 8, "{function} left its traces {exits} times:\n{log}");
    }
}

/// Starred unpacking of lists and tuples records without a generic interpreter step, and a
/// list growing keeps its slice right.
#[test]
fn python_starred_unpacking_traces() {
    let program = data!("jit_shape_star_unpack.py");
    let listing = ir_listing(program);
    assert!(!listing.contains("CALLG"), "a generic step:\n{listing}");
}

/// Word arithmetic inside a callee, exits across the word boundary, and wide comparisons.
#[test]
fn javascript_bigint_words_stay_in_traces() {
    let program = data!("jit_shape_bigint_words.js");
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
    let listing = ir_listing(program);
    assert!(listing.contains("call:js_bigint_add_if_negative"), "{listing}");
}

/// Integer powers and true division on non-immediate ints use the exact numeric kernels.
#[test]
fn python_wide_integer_division_and_power_stay_in_traces() {
    let program = data!("jit_shape_wide_arith.py");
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
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    let chains = start_chains(&log);
    assert!(chains.is_empty(), "side traces chained at their start {chains:?}:\n{log}");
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
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-dump=ir"], program);
    let left: Vec<&str> = RAISING
        .into_iter()
        .filter(|helper| listing.contains(helper))
        .collect();
    assert!(left.is_empty(), "the traces still call {left:?}:\n{listing}");
}

/// A clause that takes a step through the interpreter, which only the recording finds: the
/// elision is given up once, and the next recording of the loop raises there natively
/// instead of being given up again.
#[test]
fn a_clause_found_observing_is_recorded_without_the_elision() {
    let program = data!("jit_shape_js_throw_stepped.js");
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

/// A counted loop of about fifteen instructions an iteration branching on the counter's
/// parity, in Python and JavaScript. The strip unroll records a whole number of the
/// branch's periods (two iterations): with three, the loop body's first copy expects the
/// parity of the pre-roll's first iteration and fails at every entry, leaving through a
/// side trace every fourth iteration.
#[test]
fn a_strip_unrolled_loop_stays_in_phase_with_a_parity_branch() {
    for program in [data!("jit_shape_parity.py"), data!("jit_shape_parity.js")] {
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
    let (_, stats) = run(&["--jit=off", "--baseline=off", "--cache-stats"], program);
    assert!(
        binop_hits(&stats).is_some_and(|hits| hits < 3999),
        "the comparators were called:\n{stats}"
    );
    let (_, log) = run(&["--jit=on", "--baseline=on", "--jit-dump=trace"], program);
    assert!(!log.contains("callback kernel"), "a kernel was selected:\n{log}");
}

/// A JavaScript loop joining an array it holds unchanged takes the join plan Python's
/// `str.join` has: one `list_items_match` against the recorded items, the result a sunk
/// `NEWSTR`, and the case conversions and split lengths of that fixed content folded, so no
/// string builtin is called in the loop.
#[test]
fn a_javascript_join_of_an_unchanged_array_leaves_the_loop() {
    let program = data!("jit_shape_join_plan.js");
    let listing = ir_listing(program);
    assert!(listing.contains("call:list_items_match"), "no join plan:\n{listing}");
    assert!(
        !listing.contains("call:js_leaf") && !listing.contains("call:js_split_length"),
        "a string builtin is still called:\n{listing}"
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
    let cells = cell_lines(program);
    assert!(cells.iter().any(|line| line.contains(" N ")), "`N` was folded: {cells:?}");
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
    let (_, log) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=trace"], program);
    let headers = log.lines().filter(|line| line.contains(" Loop at header pc ")).count();
    assert!(headers >= 3, "the compares at loop headers were not compiled:\n{log}");
}

#[test]
fn javascript_numeric_comparisons_store_both_outcomes() {
    let program = data!("jit_shape_js_numeric_values.js");
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=ir"], program);
    let predicates = ["flt XLOAD", "bool CMPEQ", "bool CMPNE", "bool CMPLT", "bool CMPLE"];
    assert!(listing.split("\ntrace ").any(|trace| predicates.iter().all(|op| trace.contains(op))),
        "missing numeric predicates in the floating-point loop:\n{listing}");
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
/// `slice` of one-byte strings with negative, past-the-end, reversed, `undefined` and absent
/// bounds, then of strings that turn two-byte, astral or shared under the compiled code,
/// prints what node prints; the hot one-byte cuts clamp their bounds in the trace and call
/// `js_str_range`.
#[test]
fn javascript_narrow_slices_clamp_in_the_trace() {
    let program = data!("jit_shape_js_slice_bounds.js");
    let expected = r####"606191 "Prose","se with **bo","words.\n","words","","Prose with *","","Pros","ose with **b","","Prose with *","ds.\n",
602526 "rose ","e with **bol","words.\n","words","","rose with **","","rose","se with **bo","","rose with **","s.\n",
454750 "Prose","se with **bö","words.\n","words","","Prose with *","","Pros","ose with **b","","Prose with *","ds.\n",
454750 "Prose","se with **b語","words.\n","words","","Prose with *","","Pros","ose with **b","","Prose with *","ds.\n",
456000 "Prose","se with **b\ud83d","words.\n","words","","Prose with *","","Pros","ose with **b","","Prose with *","rds.\n",
37
"####;
    for tier in TIERS {
        assert_eq!(run(tier, program).0, expected, "under {tier:?}");
    }
    let listing = ir_listing(program);
    assert!(listing.contains("call:js_str_range"), "no trace-clamped slice:\n{listing}");
}

/// Anchored and sticky `test`/`exec` calls that fail on the subject's first character print
/// what node prints, and the traces decide those misses without a regex call.
#[test]
fn javascript_regexp_first_character_misses_stay_in_the_trace() {
    let program = data!("jit_shape_js_regexp_start_miss.js");
    for tier in TIERS {
        assert_eq!(run(tier, program).0, "0 0 0 2000\n", "under {tier:?}");
    }
    let listing = ir_listing(program);
    for helper in ["call:js_regexp_match_end", "call:js_regexp_find", "call:js_regexp_exec"] {
        assert!(!listing.contains(helper), "{helper} in a trace:\n{listing}");
    }
}

/// Object spread, rest and literal definition, private writes and reads, `new` of a class
/// constructor that reads `arguments`, and native leaves all record inside inlined frames.
#[test]
fn javascript_inline_intrinsics() {
    let program = data!("jit_shape_js_inline_intrinsics.js");
    let listing = ir_listing(program);
    for helper in ["js_original_arguments", "js_native_four", "js_numeric_leaf"] {
        assert!(listing.contains(&format!("call:{helper}")), "missing {helper}\n{listing}");
    }
    // A class instance keeps its private fields in fields of its own: no record lookup.
    for helper in ["js_private_record", "js_private_read"] {
        assert!(!listing.contains(&format!("call:{helper}")), "{helper} in a trace\n{listing}");
    }
}

/// Instances of classes with `#private` fields keep them in fields of their own: hot reads,
/// stores, brand checks and constructions (inherited names included) record as guarded
/// instance-field loads and stores, without the private-name helper's checked body (a
/// store through `js_native_four` or `trace_native`) or a record lookup (`js_private_*`).
#[test]
fn javascript_private_fields_are_instance_fields() {
    let listing = ir_listing(data!("jit_shape_js_private_fields.js"));
    for helper in ["js_private", "js_native_four", "trace_native"] {
        assert!(!listing.contains(&format!("call:{helper}")), "{helper} in a trace\n{listing}");
    }
    assert!(listing.contains("ISTORE"), "no inline private store\n{listing}");
}

/// Small numeric diamonds record both arms: values merge with SELECT (floats, ints, bools)
/// and the typed element stores of an arm become load-select-store of the raw element
/// (binary32 bits, int32), instead of a guard on the observed outcome.
#[test]
fn javascript_numeric_diamonds_select_both_arms() {
    let (dump, _) = run(
        &["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=ir"],
        data!("jit_js_diamonds.js"),
    );
    for select in ["flt SELECT", "int SELECT", "bool SELECT", "u32 SELECT", "i32 SELECT"] {
        assert!(dump.contains(select), "no {select}:\n{dump}");
    }
}

/// The early returns and numeric tail of an inlined squareAdd-like kernel merge into SELECTs
/// (its rare binary32-overflow path stays behind a guard): no outcome leaves the loop trace
/// through a side trace, and the guarded tail returns the interpreter's values.
#[test]
fn javascript_numeric_tails_leave_no_side_traces() {
    let program = data!("jit_shape_js_tail.js");
    let (stdout, log) = run(&["--jit=on", "--baseline=off", "--jit-dump=trace"], program);
    assert_eq!(stdout, "tail 250237280 1531 0\n");
    let sides: Vec<&str> = log
        .lines()
        .filter(|line| line.starts_with("[jit] summary trace ") && line.contains(" side of "))
        .collect();
    assert!(sides.is_empty(), "side traces of the converted tail: {sides:?}\n{log}");
}

/// A nested loop whose inner loop runs every outer iteration: the inner loop's trace takes
/// the rows and its exit's side trace records the outer latch, header and row setup back to
/// the inner anchor. The outer header gets no root trace that would only link into the inner
/// one (two transitions per row).
#[test]
fn javascript_rows_link_back_into_the_inner_loop() {
    let program = data!("jit_shape_js_rows.js");
    let (stdout, log) = run(&["--jit=on", "--baseline=off", "--jit-dump=trace"], program);
    assert_eq!(stdout, "rows 906.75 28000 700\nrebound 7600 15200\n");
    let outer = log
        .lines()
        .find_map(|line| {
            line.strip_prefix("[jit] abort at pc ")?
                .strip_suffix(": outer loop runs into its inner loop's trace (blacklisted)")
        })
        .unwrap_or_else(|| panic!("the outer loop was recorded as a root:\n{log}"));
    let outer_root = format!(" Loop at grid pc {outer}:");
    assert!(
        !log.lines().any(|line| line.starts_with("[jit] summary trace ") && line.contains(&outer_root)),
        "a root trace at the outer header:\n{log}"
    );
    assert!(
        log.lines().any(|line| line.starts_with("[jit] summary trace ") && line.contains(" side of 1.")
            && line.contains(" at grid pc ")),
        "no side trace of the inner loop's trace:\n{log}"
    );
}

/// The `[jit] fall back …` lines of `log` that end an inlined callee named in `callees` for
/// a reason containing `reason`.
fn inline_fall_backs<'a>(log: &'a str, reason: &str, callees: &[&str]) -> Vec<&'a str> {
    log.lines()
        .filter(|line| line.starts_with("[jit] fall back at pc ") && line.contains(reason))
        .filter(|line| callees.iter().any(|callee| line.contains(&format!("[{callee} "))))
        .collect()
}

/// Inlined callees reading a missing symbol-keyed cache on a class instance, `at` past
/// either end of an array, `Object.is` through a field, a non-global `exec` and its result's
/// `index`, and `lastIndex` stores and loads around global and sticky steps: each is
/// recorded in the caller's trace instead of ending its recording before the call.
#[test]
fn javascript_leaves_record_inside_inlined_frames() {
    let program = data!("jit_shape_inline_leaves.js");
    let expected = "347655 9000 374 136200 16203 570\n";
    for flags in TIERS {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
    let (stdout, log) = run(&["--jit=on", "--baseline=off", "--jit-dump=trace"], program);
    assert_eq!(stdout, expected);
    let callees = ["cached", "last", "past", "Signal.write", "rule", "Stops.schemeFrom", "Stops.opener"];
    for reason in ["generic instruction in an inlined frame", "frame-exposing helper"] {
        let ended = inline_fall_backs(&log, reason, &callees);
        assert!(ended.is_empty(), "inlined callees still end the recording: {ended:?}\n{log}");
    }
}

/// Short loops inside inlined callees: an early-exit scan whose own recordings leave its
/// loop is unrolled once the engine knows that (at most the first recording, made before,
/// ends at it), and a counted loop of at most three trips is unrolled in any recording,
/// side traces included.
#[test]
fn javascript_short_loops_unroll_inside_inlined_frames() {
    let program = data!("jit_shape_inline_short_loop.js");
    let expected = "short loops 25350000\n";
    for flags in TIERS {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
    let (stdout, log) = run(&["--jit=on", "--baseline=off", "--jit-dump=trace"], program);
    assert_eq!(stdout, expected);
    let scans = inline_fall_backs(&log, "inner loop", &["isBlank"]);
    assert!(scans.len() <= 1, "recordings keep ending at the scan: {scans:?}\n{log}");
    let counted = inline_fall_backs(&log, "inner loop", &["lead"]);
    assert!(counted.is_empty(), "recordings end at the counted loop: {counted:?}\n{log}");
}

/// A closure the loop makes and calls only through `map` is sunk by the loop's trace. The
/// side trace of a guard inside the function the closure calls inherits the sunk closure
/// and returns into the closure's frame: its `LOAD_CELL k` must read the replayed closure,
/// not the stack word under the frame's header that the side head never writes (a stale
/// closure of an earlier iteration, or zero: a crash at `[0 + 0x58]`).
#[test]
fn side_trace_returns_into_a_frame_of_a_sunk_closure() {
    let program = data!("jit_shape_sunk_closure_frame.js");
    let expected = "sunk closure 400412000\n";
    let stress: [&[&str]; 4] = [
        &["--jit=on", "--baseline=off"],
        &["--jit=on", "--baseline=off", "--jit-hotloop=3"],
        &["--jit=on", "--baseline=off", "--deopt-stress"],
        &["--jit=on", "--baseline=off", "--gc-stress"],
    ];
    for flags in TIERS.iter().chain(stress.iter()) {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
    let (_, log) = run(&["--jit=on", "--baseline=off", "--jit-dump=trace"], program);
    assert!(
        log.lines().any(|line| line.starts_with("[jit] install side trace ")),
        "no side trace exercises the inherited closure frame:\n{log}"
    );
}

/// RegExp `exec` and `test` on string subjects run the compiled program from the trace: the
/// class, the instance's dict, the compiled payload and an integer `lastIndex` guarded in
/// place, then `js_regexp_match_end` (a `test`, allocating nothing; the trace writes a sticky
/// or global RegExp's `lastIndex`) or `js_regexp_find` (an `exec`, its match array virtual),
/// never the generic leaf and its checks.
#[test]
fn regexp_steps_run_the_compiled_program_directly() {
    let program = data!("jit_shape_regexp_direct.js");
    let expected = "regexp direct 137500 2500 62675 1117350\n";
    for flags in TIERS {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-dump=ir"], program);
    assert!(listing.starts_with(expected) || listing.contains(expected), "output:\n{listing}");
    for helper in ["call:js_regexp_match_end", "call:js_regexp_find"] {
        assert!(listing.contains(helper), "no trace calls {helper}:\n{listing}");
    }
    let generic: Vec<&str> = listing
        .lines()
        .filter(|line| line.ends_with("call:js_leaf") || line.ends_with("call:js_leaf_store"))
        .collect();
    assert!(generic.is_empty(), "RegExp steps through the generic leaf: {generic:?}\n{listing}");
    // `test` reads and writes `lastIndex` in the trace: no store helper for it.
    let stores = listing.lines().filter(|line| line.contains(" ISTORE ")).count();
    assert!(stores > 0, "no inline lastIndex store:\n{listing}");
}

/// An inner loop recorded at a rare iteration (a blank row whose hoisted blank test then
/// rejects every pass over another row) gets a sibling root recorded on such a pass, which
/// the side trace of the rejecting exit links to; every tier prints what node prints.
#[test]
fn a_root_rejecting_most_passes_gets_a_sibling() {
    let program = data!("jit_shape_sibling_root.js");
    for flags in TIERS {
        assert_eq!(run(flags, program).0, "sibling root 10200\n", "under {flags:?}");
    }
    for flags in [&["--jit=on", "--baseline=off", "--jit-hotloop=3"][..], &["--jit=on", "--baseline=off", "--jit-stress"]] {
        assert_eq!(run(flags, program).0, "sibling root 10200\n", "under {flags:?}");
    }
    let (stdout, log) = run(&["--jit=on", "--baseline=off", "--jit-dump=trace"], program);
    assert_eq!(stdout, "sibling root 10200\n");
    assert!(log.contains(": sibling of trace "), "no sibling root:\n{log}");
}

/// Replacing a side after its sibling root installs leaves room at that site for another guard.
#[test]
fn replacing_a_sibling_side_keeps_room_for_another_exit() {
    let (stdout, log) = run(
        &["--jit=on", "--jit-dump=trace"],
        data!("jit_shape_sibling_side_budget.js"),
    );
    assert_eq!(stdout, "wwwww3- wwwww10- wwwww4f-\n");

    let (before, after) = log.split_once(": sibling of trace ").expect("sibling installs");
    let (root, after) = after.split_once(" at pc ").expect("sibling has a parent root");
    let installs = format!(" of trace {root} exit ");
    let sides_at_root = |log: &str| {
        log.lines()
            .filter(|line| line.starts_with("[jit] install side trace "))
            .filter_map(|line| {
                let (_, tail) = line.split_once(&installs)?;
                let (exit, pc) = tail.split_once(" at pc ")?;
                Some((exit.parse::<u32>().ok()?, pc.split_once(',')?.0.parse::<u32>().ok()?))
            })
            .collect::<Vec<_>>()
    };
    let initial = sides_at_root(before);
    let &(first_exit, pc) = initial.last().expect("side installed before sibling");
    let grown = sides_at_root(after);
    assert!(grown.contains(&(first_exit, pc)), "first side was not replaced:\n{log}");
    assert!(
        grown.iter().any(|&(exit, site)| site == pc && exit != first_exit),
        "replacing a side blocked another hot guard at the same resume PC:\n{log}"
    );
}

/// An array with named properties (a lexer's token list carrying its `links` table) finds
/// `push` and `at` on `Array.prototype` in the trace, its property table guarded to lack the
/// name, instead of a generic step per method load; an own method, a getter or a replaced
/// prototype added later is still honoured (every tier prints what node prints).
#[test]
fn arrays_with_named_properties_load_prototype_methods_in_the_trace() {
    let program = data!("jit_shape_array_props_methods.js");
    for flags in TIERS {
        assert_eq!(run(flags, program).0, "array props methods 282501\n", "under {flags:?}");
    }
    for flags in [&["--jit=on", "--baseline=off", "--jit-hotloop=3"][..], &["--jit=on", "--baseline=off", "--deopt-stress"]] {
        assert_eq!(run(flags, program).0, "array props methods 282501\n", "under {flags:?}");
    }
    let program = data!("jit_shape_array_props_push.js");
    for flags in TIERS {
        assert_eq!(run(flags, program).0, "array props push 280500\n", "under {flags:?}");
    }
    let listing = ir_listing(program);
    // (The store of `links` steps once inside the frame the round loop inlines: `CALLG k #d`.)
    let steps = |line: &str| line.contains(" CALLG ") && line.trim_end().ends_with(" #0");
    assert!(!listing.lines().any(steps), "a method load steps the interpreter:\n{listing}");
}

/// A loop whose bool flag one item sets and the next iteration clears: a recording that
/// starts right after such an item enters with the flag true, which no iteration ends with,
/// so its loop cannot close. It is given up and recorded again from another iteration
/// instead of staying a trace that leaves to the interpreter at every iteration (whichever
/// iteration the hot count trips at).
#[test]
fn a_loop_entered_with_a_rare_flag_value_closes() {
    let program = data!("jit_shape_bool_flag_loop.js");
    for hotloop in 3..=8 {
        let flag = format!("--jit-hotloop={hotloop}");
        let (stdout, _) = run(&["--jit=on", "--baseline=off", &flag], program);
        assert_eq!(stdout, "flag loop 375440 closed\n", "under {flag}");
    }
}

/// An if-converted ternary whose other successor cannot convert keeps the outcome behind a
/// guard with the branch's own snapshot, even when the abandoned successor took (and rolled
/// back) one: an older snapshot from before the sticky `test` would run the `test` again from
/// the `lastIndex` the trace already stored.
#[test]
fn if_converted_tail_guards_exit_at_their_branch() {
    let program = data!("jit_shape_tail_guard_snapshot.js");
    for flags in TIERS {
        assert_eq!(run(flags, program).0, "tail snapshot 810\n", "under {flags:?}");
    }
}

/// A loop that execs a RegExp and reads only `index`, `length` and a group keeps the match
/// array virtual: the trace reads the positions `js_regexp_find` leaves, its `NEWMATCH` is sunk
/// (`@129`, `RID_SINK`) and no array or properties dict is allocated.
#[test]
fn regexp_exec_results_read_in_place_allocate_no_array() {
    let program = data!("jit_shape_regexp_match_virtual.js");
    let expected = "match virtual 405829\n";
    for flags in TIERS {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
    let listing = ir_listing(program);
    assert!(listing.contains("call:js_regexp_find"), "the search does not leave positions:\n{listing}");
    let arrays: Vec<&str> = listing.lines().filter(|line| line.contains(" NEWMATCH ")).collect();
    assert!(!arrays.is_empty(), "no virtual match array:\n{listing}");
    assert!(
        arrays.iter().all(|line| line.contains(" @129/")),
        "a match array is allocated: {arrays:?}\n{listing}"
    );
    for allocation in ["call:js_regexp_exec", " NEWLIST ", " NEWDICT ", "call:new_match"] {
        assert!(!listing.contains(allocation), "the loop allocates ({allocation}):\n{listing}");
    }
}

/// Match arrays kept virtual and made real when they escape (pushed to an array), are
/// mutated (an element, `index`, `push`), carry named groups, or an exit needs them (a deopt
/// in the callee that reads them, the stress modes): every tier prints what node prints.
#[test]
fn virtual_regexp_match_arrays_materialise_exactly() {
    let program = data!("jit_shape_regexp_match_sink.js");
    let expected = "match sink 379757 220000 21070 82750 126962 398329 19600 50000\n";
    let stress: [&[&str]; 4] = [
        &["--jit=on", "--baseline=off", "--jit-hotloop=3"],
        &["--jit=on", "--baseline=off", "--deopt-stress"],
        &["--jit=on", "--baseline=off", "--jit-stress"],
        &["--jit=on", "--baseline=off", "--gc-stress"],
    ];
    for flags in TIERS.iter().chain(stress.iter()) {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
}

/// Code exec'd into a dict literal has a globals dict whose table lives outside the object
/// (the literal is allocated compact, the names `exec` adds detach it). Its traces load a
/// global through the dict's table, not with a `global_lookup` call per read, and every tier
/// prints what the interpreter prints while the dict is rebound, shrunk, grown, rebuilt,
/// cleared and given a lazy import under the hot loops, from outside and by the loops.
#[test]
fn globals_of_code_execd_into_a_dict_literal_load_through_its_table() {
    let program = data!("jit_shape_detached_globals.py");
    let (expected, _) = run(TIERS[0], program);
    assert!(expected.ends_with("'module', 'cmath')\n"), "the last case ran: {expected}");
    let early: &[&str] = &["--jit=on", "--baseline=off", "--jit-hotloop=3"];
    for flags in TIERS[1..].iter().chain([&early]) {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
    let probe = r"
import _jit as jit
source = '''
def fib(n):
    if n < 2:
        return n
    return fib(n - 1) + fib(n - 2)

def total(n):
    s = 0
    for i in range(n):
        s += step + len(seq)
    return s
'''
namespace = {'__name__': 'literal', 'step': 2, 'seq': (1, 2, 3)}
exec(compile(source, 'literal', 'exec'), namespace)
jit.retain('ir')
print(namespace['fib'](24), namespace['total'](20000))
for trace in jit.traces():
    if not trace.retired and trace.code.co_filename == 'literal':
        print(trace.code.co_qualname, trace.kind)
        print(trace.ir())
";
    for baseline in ["--baseline=off", "--baseline=on"] {
        let (listing, _) = run(&["--jit=on", baseline, "-c"], probe);
        assert!(listing.starts_with("46368 100000\n"), "under {baseline}: {listing}");
        for function in ["fib", "total"] {
            assert!(
                listing.lines().any(|line| line.starts_with(function)),
                "no live trace of {function} under {baseline}:\n{listing}"
            );
        }
        assert!(
            !listing.contains("call:global_lookup"),
            "a global read calls the lookup helper under {baseline}:\n{listing}"
        );
        assert!(
            listing.lines().any(|line| line.contains(" FLOAD ") && line.contains("dict.table")),
            "no global is loaded through the detached table under {baseline}:\n{listing}"
        );
    }
}

/// `while (d < n && a[d] === b[d]) d++` with `n` the arrays' length: the loop's range guard
/// admits the index it just tested (`n <= len`), so the trace runs the whole scan instead of
/// leaving at its own header every iteration (a side trace there, or the loop retired).
#[test]
fn javascript_loop_tested_at_its_step_keeps_its_trace() {
    let program = data!("jit_shape_prefix_loop.js");
    for baseline in ["--baseline=off", "--baseline=on"] {
        let (out, err) = run(&["--jit=on", baseline, "--jit-dump=trace"], program);
        assert_eq!(out, "prefix ok\n");
        let root = err
            .lines()
            .find_map(|line| {
                let rest = line.split_once("summary trace ")?.1;
                let (id, rest) = rest.split_once(" Loop at prefix pc ")?;
                Some((id.to_owned(), rest.split_once(':')?.0.to_owned()))
            })
            .unwrap_or_else(|| panic!("no live loop trace in prefix:\n{err}"));
        let (id, pc) = root;
        let (side, header) = (format!("side of {id}."), format!(" at prefix pc {pc}:"));
        assert!(
            !err.lines().any(|line| line.contains(&side) && line.contains(&header)),
            "exits of the loop trace resume at its header:\n{err}"
        );
        assert!(!err.contains("exits keep returning to the anchor"), "{err}");
    }
}

/// Extracts the listing block for each trace matching `name` from `--jit-dump=asm` output.
fn trace_listing_for<'a>(asm: &'a str, fn_name: &str) -> Option<&'a str> {
    let needle = format!(" loop at {fn_name} ");
    let mut rest = asm;
    while let Some(pos) = rest.find("=== trace ") {
        let block = &rest[pos..];
        let next = block[10..].find("=== ").map_or(block.len(), |n| n + 10);
        let chunk = &block[..next];
        if chunk.lines().next().is_some_and(|hdr| hdr.contains(&needle)) {
            return Some(chunk);
        }
        rest = &block[next..];
    }
    None
}

/// Extracts all `exit N: pc P` lines from a trace's assembly listing.
fn exit_pcs(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|line| line.strip_prefix(";; exit ").map(str::to_owned))
        .collect()
}

fn assert_scalar_memory(name: &str, listing: &str) {
    for op in ["ldr q", "str q", ".2d", "movupd ", "movdqu "] {
        assert!(!listing.contains(op), "{name}: unexpected {op}:\n{listing}");
    }
}

fn assert_packed(name: &str, on: &str, off: &str, tag: &str) {
    assert_scalar_memory(name, off);
    assert!(!off.contains(";; vector:"), "{name}: note with vec=0:\n{off}");
    assert!(on.contains(tag), "{name}: missing {tag}:\n{on}");
    let fp = tag.contains("f64x2x2");
    let slp = tag.contains("slp4");
    let require = |op: &str| assert!(on.contains(op), "{name}: missing {op}:\n{on}");

    #[cfg(target_arch = "aarch64")]
    {
        require("str q");
        if name != "i32_ramp" { require("ldr q"); }
        if slp {
            assert!(on.contains(".16b") || on.contains(".4s"), "{name}: missing word ops:\n{on}");
        } else {
            require(if fp { ".2d" } else { ".4s" });
            require("b.hs #-");
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        let mov = if fp { "movupd" } else { "movdqu" };
        require(&format!("{mov} xmmword ptr ["));
        if name != "i32_ramp" {
            assert!(on.lines().any(|l| l.contains(mov) && l.contains(", xmmword ptr [")),
                "{name}: missing packed load:\n{on}");
        }
        if !slp { require("jae -"); }
        match name {
            "f64_add" => require("addpd "),
            "i32_add" | "i32_ramp" => require("paddd "),
            "i32_xor_mix" => require("pxor "),
            "u32_imul_xor" => require("pmulld "),
            "u32_shifts_all" => {
                require("pslld ");
                require("psrad ");
                require("psrld ");
            }
            _ if slp => {
                require("pxor ");
                require("paddd ");
            }
            _ => require("mulpd "),
        }
    }
    let body = on.split("-- tail").next().unwrap_or(on);
    for line in body.lines().filter(|l| l.starts_with("  ")) {
        assert!(!line.contains(".word") && !line.contains(".byte"), "{name}: undecoded: {line}");
    }
    assert_eq!(exit_pcs(on), exit_pcs(off), "{name}: exit PCs changed");
}

fn supports_word_mul() -> bool {
    #[cfg(target_arch = "x86_64")]
    return std::is_x86_feature_detected!("sse4.1");
    #[cfg(not(target_arch = "x86_64"))]
    true
}

/// Increment 1 (F5): private in-place Float64Array maps vectorize when `X2_JIT_VEC=1`,
/// stay scalar when `X2_JIT_VEC=0`, preserve original exit PCs, and match scalar JIT bit-for-bit
/// and the interpreter across all tiers and `--deopt-stress`.
#[test]
fn javascript_vector_map_emits_simd_and_matches_scalar_across_tiers() {
    let program = data!("jit_shape_js_vector_map.js");

    let (interp_out, _) = run_env(&["--jit=off", "--baseline=off"], &[("X2_JIT_VEC", "0")], program);
    let interp_lang = interp_out
        .lines()
        .find(|l| l.starts_with("LANG="))
        .expect("interp LANG");
    let interp_tail = interp_out
        .lines()
        .find(|l| l.starts_with("TAIL="))
        .expect("interp TAIL");

    let (scalar_jit_out, _) =
        run_env(&["--jit=on", "--baseline=off"], &[("X2_JIT_VEC", "0")], program);
    let (vec_jit_out, _) =
        run_env(&["--jit=on", "--baseline=off"], &[("X2_JIT_VEC", "1")], program);
    // Bit-for-bit match (including raw NaN payload and signed-zero bits) against same-target scalar JIT.
    assert_eq!(vec_jit_out, scalar_jit_out, "vector JIT vs scalar JIT output");

    // Verify across all tiers and `--deopt-stress` with both knob off and on.
    let extra_tiers: [&[&str]; 6] = [
        TIERS[0],
        TIERS[1],
        TIERS[2],
        TIERS[3],
        &["--jit=on", "--baseline=off", "--deopt-stress"],
        &["--jit=on", "--baseline=on", "--deopt-stress"],
    ];
    for flags in extra_tiers {
        for knob in ["0", "1"] {
            let (out, _) = run_env(flags, &[("X2_JIT_VEC", knob)], program);
            let lang = out.lines().find(|l| l.starts_with("LANG=")).expect("LANG");
            let tail = out.lines().find(|l| l.starts_with("TAIL=")).expect("TAIL");
            assert_eq!(tail, interp_tail, "TAIL mismatch under {flags:?} vec={knob}");
            assert_eq!(lang, interp_lang, "LANG mismatch under {flags:?} vec={knob}");
            if flags.contains(&"--jit=on") && !flags.contains(&"--deopt-stress") {
                assert_eq!(
                    out, scalar_jit_out,
                    "raw BITS mismatch under {flags:?} vec={knob}"
                );
            }
        }
    }

    // Inspect assembly listings with knob explicitly off (negative control) vs default on.
    let (asm_off, _) = run_env(
        &["--jit=on", "--baseline=off", "--jit-dump=asm"],
        &[("X2_JIT_VEC", "0")],
        program,
    );
    let (asm_on, _) = run(&["--jit=on", "--baseline=off", "--jit-dump=asm"], program);

    for name in ["square", "affine", "affineLen", "scale", "chain4"] {
        let off = trace_listing_for(&asm_off, name)
            .unwrap_or_else(|| panic!("missing scalar trace for {name}"));
        let on = trace_listing_for(&asm_on, name)
            .unwrap_or_else(|| panic!("missing vector trace for {name}"));

        assert_packed(name, on, off, ";; vector: f64x2x2 ");
    }
}

/// Increment 1 (F5): fixed-seed differential fuzzing across chain lengths 1-4, both operand
/// orientations, distinct starts, negative/zero/OOB n, all residues around S/threshold/4k+/-1,
/// unaligned subviews, canaries, and special IEEE-754 / tag-like bit patterns.
#[test]
fn javascript_vector_map_differential_fuzz_matches_scalar_jit_and_interpreter() {
    let program = data!("jit_shape_js_vector_fuzz.js");

    let (interp_out, _) = run_env(&["--jit=off", "--baseline=off"], &[("X2_JIT_VEC", "0")], program);
    let interp_lang = interp_out
        .lines()
        .find(|l| l.starts_with("FUZZ_LANG="))
        .expect("interp FUZZ_LANG");

    // Compare every raw bit against the scalar JIT in the same tier. The
    // interpreter boxes NaNs, so FUZZ_LANG normalizes only NaNs across tiers.
    for flags in [
        TIERS[1],
        TIERS[2],
        TIERS[3],
        &["--jit=on", "--baseline=off", "--deopt-stress"][..],
        &["--jit=on", "--baseline=on", "--deopt-stress"][..],
    ] {
        let (scalar, _) = run_env(flags, &[("X2_JIT_VEC", "0")], program);
        let (out, _) = run_env(flags, &[("X2_JIT_VEC", "1")], program);
        assert_eq!(out, scalar, "raw FUZZ mismatch under {flags:?}");
        let lang = out
            .lines()
            .find(|l| l.starts_with("FUZZ_LANG="))
            .expect("FUZZ_LANG");
        assert_eq!(lang, interp_lang, "FUZZ_LANG mismatch under {flags:?}");
    }
}

/// Increment 2: bounded affine streams (up to 2 reads, 1 write) and 4x32 integer maps hit on
/// both targets (`f64_add`, `f64_axpy`, `f64_axpy3`, `i32_add`, `i32_xor_mix`, `u32_imul_xor`,
/// `u32_shifts_all`, `i32_ramp`), reject mixed widths, preserve original exit PCs, and match
/// scalar JIT + interpreter across all Step 2 risk cases (overlaps at +/-1 & +/-VF, distinct
/// views over identical bytes, detached/shrunk/short views, high-bit shifts 0/31/32/63, tails).
#[test]
fn javascript_vector_streams_and_w32_maps_hit_and_handle_risks() {
    let program = data!("jit_shape_js_vector_streams.js");

    let (interp_out, _) = run_env(&["--jit=off", "--baseline=off"], &[("X2_JIT_VEC", "0")], program);
    let (scalar_out, _) = run_env(&["--jit=on", "--baseline=off"], &[("X2_JIT_VEC", "0")], program);
    let (vec_out, _) = run_env(&["--jit=on", "--baseline=off"], &[("X2_JIT_VEC", "1")], program);
    assert_eq!(scalar_out, interp_out, "scalar JIT vs interpreter");
    assert_eq!(vec_out, scalar_out, "vector JIT vs scalar JIT");

    for flags in [
        TIERS[2],
        TIERS[3],
        &["--jit=on", "--baseline=off", "--deopt-stress"][..],
        &["--jit=on", "--baseline=on", "--deopt-stress"][..],
    ] {
        let (out, _) = run_env(flags, &[("X2_JIT_VEC", "1")], program);
        assert_eq!(out, interp_out, "mismatch under {flags:?}");
    }

    let (asm_off, _) = run_env(
        &["--jit=on", "--baseline=off", "--jit-dump=asm"],
        &[("X2_JIT_VEC", "0")],
        program,
    );
    let (asm_on, _) = run_env(
        &["--jit=on", "--baseline=off", "--jit-dump=asm"],
        &[("X2_JIT_VEC", "1")],
        program,
    );

    {
        for (name, mode_tag) in [
            ("f64_add", ";; vector: f64x2x2 "),
            ("f64_axpy", ";; vector: f64x2x2 "),
            ("f64_axpy3", ";; vector: f64x2x2 "),
            ("i32_add", ";; vector: w32x4 "),
            ("i32_xor_mix", ";; vector: w32x4 "),
            ("u32_imul_xor", ";; vector: w32x4 "),
            ("u32_shifts_all", ";; vector: w32x4 "),
            ("i32_ramp", ";; vector: w32x4 "),
        ] {
            let off = trace_listing_for(&asm_off, name)
                .unwrap_or_else(|| panic!("missing scalar trace for {name}"));
            let on = trace_listing_for(&asm_on, name)
                .unwrap_or_else(|| panic!("missing vector trace for {name}"));

            if name == "u32_imul_xor" && !supports_word_mul() {
                assert_scalar_memory(name, on);
            } else {
                assert_packed(name, on, off, mode_tag);
            }
        }

        // Mixed-width negative control must remain scalar.
        let mixed = trace_listing_for(&asm_on, "mixed_width_copy")
            .expect("missing trace for mixed_width_copy");
        assert_scalar_memory("mixed_width_copy", mixed);
        assert!(mixed.contains(";; vector: rejected"), "expected rejection note:\n{mixed}");
    }
}

/// Increment 2: fixed-seed differential fuzzing over randomized 32-bit word DAGs, 2-read/1-write
/// streams, overlaps (+/-1, +/-VF, identical), shifts (0/1/13/31/32/63), ramps, and red zones.
#[test]
fn javascript_vector_w32_and_streams_differential_fuzz() {
    let program = data!("jit_shape_js_vector_w32_fuzz.js");

    let (interp_out, _) = run_env(&["--jit=off", "--baseline=off"], &[("X2_JIT_VEC", "0")], program);
    let (scalar_out, _) = run_env(&["--jit=on", "--baseline=off"], &[("X2_JIT_VEC", "0")], program);
    let (vec_out, _) = run_env(&["--jit=on", "--baseline=off"], &[("X2_JIT_VEC", "1")], program);
    assert_eq!(scalar_out, interp_out, "scalar JIT vs interpreter");
    assert_eq!(vec_out, scalar_out, "vector JIT vs scalar JIT");

    for flags in [
        TIERS[2],
        TIERS[3],
        &["--jit=on", "--baseline=off", "--deopt-stress"][..],
        &["--jit=on", "--baseline=on", "--deopt-stress"][..],
    ] {
        let (scalar, _) = run_env(flags, &[("X2_JIT_VEC", "0")], program);
        let (out, _) = run_env(flags, &[("X2_JIT_VEC", "1")], program);
        assert_eq!(out, scalar, "scalar mismatch under {flags:?}");
        assert_eq!(out, interp_out, "mismatch under {flags:?}");
    }

    {
        let (asm_on, _) = run_env(
            &["--jit=on", "--baseline=off", "--jit-dump=asm"],
            &[("X2_JIT_VEC", "1")],
            program,
        );
        for (name, tag) in [
            ("w_dag1", ";; vector: w32x4 "),
            ("w_dag2", ";; vector: w32x4 "),
            ("w_dag3_u32", ";; vector: w32x4 "),
            ("w_ramp_mix", ";; vector: w32x4 "),
            ("f_axpy_full", ";; vector: f64x2x2 "),
        ] {
            let listing = trace_listing_for(&asm_on, name)
                .unwrap_or_else(|| panic!("missing trace for fuzz kernel {name}"));
            if matches!(name, "w_dag2" | "w_dag3_u32") && !supports_word_mul() {
                assert_scalar_memory(name, listing);
                continue;
            }
            assert!(
                listing.contains(tag),
                "fuzz kernel {name} did not vectorize ({tag}):\n{listing}"
            );
        }
    }
}

/// Increment 3: bounded 4-lane SLP for independent Myers SoA pattern lanes (2-output & 3-output),
/// permuted store orders, overlapping subarrays, shared/resizable/detached backings, boundary
/// lengths 31/32/33 and 63/64/65, ties, and Unicode fallback against exact DP reference.
#[test]
fn javascript_vector_slp_hits_and_handles_aliasing_and_fallback() {
    let program = data!("jit_shape_js_vector_slp.js");

    let (interp_out, _) = run_env(&["--jit=off", "--baseline=off"], &[("X2_JIT_VEC", "0")], program);
    let (scalar_out, _) = run_env(&["--jit=on", "--baseline=off"], &[("X2_JIT_VEC", "0")], program);
    let (vec_out, _) = run_env(&["--jit=on", "--baseline=off"], &[("X2_JIT_VEC", "1")], program);
    assert!(interp_out.contains("SLP_RESULT="), "missing SLP_RESULT:\n{interp_out}");
    assert_eq!(scalar_out, interp_out, "scalar JIT vs interpreter");
    assert_eq!(vec_out, scalar_out, "SLP vector JIT vs scalar JIT");

    for flags in [
        &["--jit=on", "--baseline=on"][..],
        &["--jit=on", "--baseline=on", "--jit-hotloop=3"][..],
        &["--jit=on", "--baseline=off", "--deopt-stress"][..],
    ] {
        let (out, _) = run_env(flags, &[("X2_JIT_VEC", "1")], program);
        assert_eq!(out, interp_out, "SLP mismatch under {flags:?}");
    }

    {
        let (asm_on, _) = run_env(
            &["--jit=on", "--baseline=off", "--jit-dump=asm"],
            &[("X2_JIT_VEC", "1")],
            program,
        );
        let (asm_off, _) = run_env(
            &["--jit=on", "--baseline=off", "--jit-dump=asm"],
            &[("X2_JIT_VEC", "0")],
            program,
        );
        for (name, expected_outs) in [
            ("soaFlat1", "outputs=2"),
            ("soaStack", "outputs=3"),
            ("soaPermOverlap", "outputs=2"),
            ("slp2Interleaved", "outputs=2"),
            ("slpSingleViewDyn", "outputs=2"),
            ("slp3Interleaved", "outputs=3"),
            ("slpConstView", "outputs=1"),
        ] {
            let on = trace_listing_for(&asm_on, name)
                .unwrap_or_else(|| panic!("missing vec=1 trace for {name}"));
            let off = trace_listing_for(&asm_off, name)
                .unwrap_or_else(|| panic!("missing vec=0 trace for {name}"));
            assert_packed(name, on, off, ";; vector: slp4 ");
            assert!(on.contains(expected_outs), "{name}: expected {expected_outs}:\n{on}");
        }
    }
}

/// Regression & differential fuzzing for SLP interleaved cross-output fallback stores
/// (2-out/3-out subarrays, single-view dynamic offsets) and module-level const `KGC` views.
#[test]
fn javascript_vector_slp_interleaved_and_const_view_differential_fuzz() {
    let program = data!("jit_shape_js_vector_slp_fuzz.js");

    let (interp_out, _) = run_env(&["--jit=off", "--baseline=off"], &[("X2_JIT_VEC", "0")], program);
    let (scalar_out, _) = run_env(&["--jit=on", "--baseline=off"], &[("X2_JIT_VEC", "0")], program);
    let (vec_out, _) = run_env(&["--jit=on", "--baseline=off"], &[("X2_JIT_VEC", "1")], program);
    assert!(interp_out.contains("SLP_FUZZ="), "missing SLP_FUZZ:\n{interp_out}");
    assert_eq!(scalar_out, interp_out, "scalar JIT vs interpreter");
    assert_eq!(vec_out, scalar_out, "SLP vector JIT vs scalar JIT");

    for flags in [
        &["--jit=on", "--baseline=on"][..],
        &["--jit=on", "--baseline=on", "--jit-hotloop=3"][..],
        &["--jit=on", "--baseline=off", "--deopt-stress"][..],
    ] {
        let (out, _) = run_env(flags, &[("X2_JIT_VEC", "1")], program);
        assert_eq!(out, interp_out, "SLP fuzz mismatch under {flags:?}");
    }

    {
        let (asm_on, _) = run_env(
            &["--jit=on", "--baseline=off", "--jit-dump=asm"],
            &[("X2_JIT_VEC", "1")],
            program,
        );
        let (asm_off, _) = run_env(
            &["--jit=on", "--baseline=off", "--jit-dump=asm"],
            &[("X2_JIT_VEC", "0")],
            program,
        );
        for (name, expected_outs) in [
            ("k2_inter", "outputs=2"),
            ("k3_inter", "outputs=3"),
            ("k2_single_dyn", "outputs=2"),
            ("k2_const_views", "outputs=2"),
        ] {
            let on = trace_listing_for(&asm_on, name)
                .unwrap_or_else(|| panic!("missing vec=1 trace for {name}"));
            let off = trace_listing_for(&asm_off, name)
                .unwrap_or_else(|| panic!("missing vec=0 trace for {name}"));
            assert_packed(name, on, off, ";; vector: slp4 ");
            assert!(on.contains(expected_outs), "{name}: expected {expected_outs}:\n{on}");
        }
    }
}
