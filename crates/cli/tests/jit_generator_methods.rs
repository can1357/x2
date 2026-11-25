//! JS generators stepped with `gen.next()` from hot loops (`tests/data/jit_gen_next.js`,
//! output from node): the loop's trace inlines the generator bodies and builds the
//! `{ value, done }` results virtually, and the exits rebuild them. A body whose yielded type
//! changes mid-run (exits inside the inlined body), a generator that returns, results kept
//! past the loop and a `Generator.prototype.next` replaced mid-loop give node's answers under
//! every tier.

use std::process::Command;

/// The path of `tests/data/NAME`.
macro_rules! data {
    ($name:literal) => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/", $name)
    };
}

/// The tier combinations the program's output is checked under.
const TIERS: [&[&str]; 4] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=on", "--baseline=off"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=on", "--jit-hotloop=3"],
];

#[test]
fn js_generator_next_results_survive_exits() {
    let expected = "63080\n44850 135000 1200 end true \n\
         12005 value,done undefined:true undefined:true undefined:true 3:false undefined:true undefined:true\n\
         737812 2000\n";
    for flags in TIERS {
        let output = Command::new(env!("CARGO_BIN_EXE_x2"))
            .args(flags)
            .arg(data!("jit_gen_next.js"))
            .output()
            .expect("run x2");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "x2 {flags:?} failed: {stderr}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "under {flags:?}");
    }
}

/// Spread, `Array.from`, destructuring and a handler-bearing `for…of` of generators
/// (`tests/data/js_generator_records.js`, output from bun) step records whose captured `next`
/// is the pristine `Generator.prototype.next` without result objects: a `next` patched before
/// or after acquisition, an own or getter `next`, early-exit `return()` and `finally`, the
/// `undefined` sent to the body and exhaustion give bun's answers under every tier.
#[test]
fn js_generator_records_match_bun() {
    let expected = "[ 1, 2 ] [ 1, 2 ] [ 2, 4 ]
1 2 undefined undefined
0 [ 1, 2, 3 ] [ \"fin4\" ]
0 [ \"fin5\" ]
[ \"fin3\" ]
boom0 [ \"fin3\" ]
[ 1, 2, \"f\" ]
[ 1, \"f\" ]
captured [ 1, 2 ]
[ 1, 2 ] 3
[]
[ 1, 2 ] 1
0 [ \"ret\", \"fin3\", \"ret\", \"fin3\" ]
gen
[] []
[ 1, \"f\" ]
1
[ undefined ]
2 2 1 {
  a: 1,
}
1150902 2001
";
    for flags in TIERS {
        let output = Command::new(env!("CARGO_BIN_EXE_x2"))
            .args(flags)
            .arg(data!("js_generator_records.js"))
            .output()
            .expect("run x2");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "x2 {flags:?} failed: {stderr}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "under {flags:?}");
    }
}
