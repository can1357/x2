//! `JSON.parse` and `JSON.stringify` through the `x2` binary, against Node v26's output:
//! the parser's layout windows past their capacity, a layout shared by objects of which one
//! later gains `toJSON` or an index key, keys and strings that need escapes encoded
//! repeatedly (their no-escape answer is remembered per string), and numbers around the
//! notation cutoffs repeated past the spelling cache's sets.

mod support;

use std::path::Path;
use std::process::Command;

#[test]
fn json_caches_keep_node_output() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/js_json");
    let expected = std::fs::read_to_string(data.join("caches.out")).expect("read the expected output");
    for flags in [&["--jit=off", "--baseline=off"][..], &["--jit=on", "--baseline=on"], &["--jit-stress"]] {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(data.join("caches.js"))
            .env("PYTHONHASHSEED", "0")
            .output()
            .expect("run x2");
        assert!(
            output.status.success(),
            "{flags:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "{flags:?}");
    }
}
