//! `x2 DIR` and `x2 app.zip` run the path's `__main__` module (CPython's
//! `pymain_get_importer`): the path is `sys.path[0]`, `__main__.__spec__.name` is `__main__`.

mod support;

use std::path::Path;
use std::process::{Command, Output};

fn x2(args: &[&str], cwd: &Path) -> Output {
    Command::new(support::x2())
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("run x2")
}

#[test]
fn directories_and_zip_files_run_their_main_module() {
    let root = std::env::temp_dir().join(format!("x2_main_importer_{}", std::process::id()));
    let app = root.join("app");
    std::fs::create_dir_all(&app).expect("make the app directory");
    std::fs::create_dir_all(root.join("empty")).expect("make the empty directory");
    std::fs::write(
        app.join("__main__.py"),
        "import sys\nprint(__name__, __spec__.name, sys.path[0] == __file__.rsplit('/', 1)[0], sys.argv[1:])\n",
    )
    .expect("write __main__");
    let zipped = x2(
        &[
            "-c",
            "import zipfile\nwith zipfile.ZipFile('app.zip', 'w') as z: z.write('app/__main__.py', '__main__.py')",
        ],
        &root,
    );
    assert!(
        zipped.status.success(),
        "{}",
        String::from_utf8_lossy(&zipped.stderr)
    );

    for target in ["app", "app.zip"] {
        let output = x2(&[target, "x"], &root);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{target}: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "__main__ __main__ True ['x']\n",
            "{target}: {stderr}"
        );
    }
    let missing = x2(&["empty"], &root);
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains(": can't find '__main__' module in '"),
        "{stderr}"
    );
    assert!(stderr.trim_end().ends_with("/empty'"), "{stderr}");
    let _ = std::fs::remove_dir_all(&root);
}
