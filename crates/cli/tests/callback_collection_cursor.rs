use std::process::Command;

#[test]
fn collection_callbacks_keep_the_live_cursor_in_every_tier() {
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=ir"],
        &["--jit=on", "--baseline=on", "--jit-hotloop=3", "--deopt-stress"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_x2"))
            .args(flags)
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/callback_collection_cursor.js"))
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{flags:?}: {stderr}\n{stdout}");
        assert!(stdout.lines().any(|line| line == "collection cursor ok"), "{flags:?}: {stdout}");
        if flags.contains(&"--jit-dump=ir") {
            assert!(stdout.contains(":collectionForEachStep"), "no traced collection cursor step\n{stdout}");
            assert!(stdout.split("[jit] ir").any(|trace|
                trace.contains("call:js_table_first") && !trace.contains("call:js_table_iter")
            ), "no trace reads the first item without allocating an iterator or result\n{stdout}");
        }
    }
}
