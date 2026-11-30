//! `tests/data/callback_collection_cursor.js` must print `collection cursor ok` in the
//! interpreter, the tracing JIT and the baseline tier under deopt stress, and the JIT run must
//! step the forEach cursor in IR and trace a first-item read without an iterator or result.

use std::process::Command;

#[test]
fn trace_reads_the_first_item_without_materializing_the_cursor() {
    let flags = ["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=asm"];
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags)
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/callback_collection_cursor.js"))
        .output()
        .expect("run x2");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{flags:?}: {stderr}\n{stdout}");
    assert!(stdout.lines().any(|line| line == "collection cursor ok"), "{flags:?}: {stdout}");
    // The forEach kernel's cursor step runs in IR: no call steps the private iterator.
    assert!(!stdout.contains(":collectionForEachStep"), "a traced collection cursor step call\n{stdout}");
    // `hotFirst` reads the table's live count and head in IR: no iterator, result or table call.
    assert!(stdout.split("=== trace ").any(|trace| trace.contains(" at hotFirst ")
        && trace.contains("i64 XLOAD") && !trace.contains("call:js_table") && !trace.contains(" NEWOBJ ")
    ), "no trace reads the first item without allocating an iterator or result\n{stdout}");
}
