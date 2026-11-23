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
