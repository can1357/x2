//! The global context's object and lexical declarations have separate lifetimes and
//! visibility. Keep the observable transcript in sync with Bun 1.4.4's `node:vm`.

mod support;

#[test]
fn scripts_and_contexts() {
    let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let expected = std::fs::read(data.join("node_vm.out")).expect("read oracle");
    for flags in [&["--jit=off", "--baseline=off"][..], &[]] {
        let out = std::process::Command::new(support::x2())
            .args(flags)
            .arg(data.join("node_vm.ts"))
            .output().expect("run x2");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&expected));
    }
}
