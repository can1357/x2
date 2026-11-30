//! Library modules load on first use, possibly after the program replaced intrinsic methods
//! (`Object.defineProperty`, `Symbol.for`, `Array.prototype[Symbol.iterator]`, …). What a
//! module runs while it loads must use the realm's own intrinsics, which `internal:primordials`
//! captured at start-up (ADR 0215), as Node's library uses its primordials.
//!
//! Each library module is imported in a fresh process after every replaceable intrinsic method
//! of the standard objects has been wrapped. A wrapper records each call made from library
//! code, and the test fails on any recorded call.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Wraps the intrinsic methods, imports `__SPECIFIER__`, and prints one line per intrinsic
/// called from a library frame while the import ran (`<intrinsic> @ <frame>`).
const AUDIT: &str = r#"
const calls = new Map();
const getOwn = Object.getOwnPropertyDescriptor, define = Object.defineProperty, ownKeys = Reflect.ownKeys;
const apply = Reflect.apply, construct = Reflect.construct, ErrorCtor = Error;
const split = String.prototype.split, test = RegExp.prototype.test, find = Array.prototype.find;
const mapGet = Map.prototype.get, mapSet = Map.prototype.set, mapForEach = Map.prototype.forEach;
const library = /\((?:internal|node|bun|x2):|^\s*at (?:internal|node|bun|x2):/;
const targets = [
  ["Object", Object], ["Symbol", Symbol], ["Reflect", Reflect], ["Array", Array], ["Number", Number],
  ["String", String], ["JSON", JSON], ["Math", Math], ["Promise", Promise],
  ["Object.prototype", Object.prototype], ["Array.prototype", Array.prototype],
  ["Function.prototype", Function.prototype], ["String.prototype", String.prototype],
  ["Map.prototype", Map.prototype], ["Set.prototype", Set.prototype], ["WeakMap.prototype", WeakMap.prototype],
  ["Promise.prototype", Promise.prototype], ["RegExp.prototype", RegExp.prototype],
];
const restore = [];
let recording = false;
for (let t = 0; t < targets.length; t++) {
  const [name, target] = targets[t];
  const keys = ownKeys(target);
  for (let k = 0; k < keys.length; k++) {
    const key = keys[k];
    const descriptor = getOwn(target, key);
    if (!descriptor || typeof descriptor.value !== "function" || !descriptor.writable || key === "constructor") continue;
    const original = descriptor.value;
    const label = `${name}.${typeof key === "symbol" ? `[${key.description}]` : key}`;
    const wrapper = function (...args) {
      if (recording) {
        recording = false;
        const frames = apply(split, new ErrorCtor().stack, ["\n"]);
        const caller = frames[2] ?? "";
        if (apply(test, library, [caller])) {
          const site = `${label} @ ${caller.trim()}`;
          apply(mapSet, calls, [site, (apply(mapGet, calls, [site]) ?? 0) + 1]);
        }
        recording = true;
      }
      return new.target ? construct(original, args, new.target) : apply(original, this, args);
    };
    define(target, key, { value: wrapper, writable: true, configurable: descriptor.configurable, enumerable: descriptor.enumerable });
    restore[restore.length] = [target, key, descriptor];
  }
}
recording = true;
let failure;
try { await import("__SPECIFIER__"); } catch (error) { failure = error; }
recording = false;
for (let i = 0; i < restore.length; i++) define(restore[i][0], restore[i][1], restore[i][2]);
apply(mapForEach, calls, [(count, site) => console.log(site)]);
if (failure !== undefined) console.log(`import failed: ${failure}`);
"#;

/// Modules that need command-line flags to exist, with those flags.
const FLAGGED: &[(&str, &[&str])] = &[
    ("node:stream/iter", &["--experimental-stream-iter"]),
    ("node:zlib/iter", &["--experimental-stream-iter"]),
];

/// Every library specifier, named as `build_tslib` names them: `<package>:<path>` for each
/// `lib/ts/<package>/<path>.ts`.
fn specifiers() -> Vec<String> {
    let library = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lib/ts");
    let mut specifiers = Vec::new();
    for package in ["bun", "internal", "x2", "node"] {
        let root = library.join(package);
        let mut pending = vec![root.clone()];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(&directory).expect("read a library directory") {
                let path = entry.expect("library entry").path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|extension| extension == "ts") {
                    let relative = path.strip_prefix(&root).expect("under the package").with_extension("");
                    let components: Vec<&str> =
                        relative.iter().map(|part| part.to_str().expect("UTF-8 library path")).collect();
                    specifiers.push(format!("{package}:{}", components.join("/")));
                }
            }
        }
    }
    specifiers.sort_unstable();
    specifiers
}

/// The audit's findings for `specifier`, run from `scratch`.
fn audit(scratch: &Path, index: usize, specifier: &str) -> Vec<String> {
    let script: PathBuf = scratch.join(format!("audit_{index}.js"));
    std::fs::write(&script, AUDIT.replace("__SPECIFIER__", specifier)).expect("write the audit script");
    let flags = FLAGGED.iter().find(|(name, _)| *name == specifier).map_or(&[][..], |(_, flags)| *flags);
    let output = Command::new(support::x2())
        .args(flags)
        .arg(&script)
        .current_dir(scratch)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut findings: Vec<String> = stdout.lines().map(|line| format!("{specifier}: {line}")).collect();
    if !output.status.success() {
        findings.push(format!("{specifier}: exited {:?}: {}", output.status, String::from_utf8_lossy(&output.stderr)));
    }
    findings
}

#[test]
fn library_modules_load_with_the_realms_own_intrinsics() {
    static SCRATCH_ID: AtomicUsize = AtomicUsize::new(0);
    let scratch = std::env::temp_dir().join(format!(
        "x2_library_intrinsics_{}_{}",
        std::process::id(),
        SCRATCH_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&scratch).expect("create the scratch directory");
    let specifiers = specifiers();
    assert!(specifiers.len() > 100, "found {} library modules", specifiers.len());
    let next = AtomicUsize::new(0);
    let findings = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism().map_or(4, |count| count.get().min(8));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(specifier) = specifiers.get(index) else { break };
                    let found = audit(&scratch, index, specifier);
                    findings.lock().expect("findings").extend(found);
                }
            });
        }
    });
    let _ = std::fs::remove_dir_all(&scratch);
    let mut findings = findings.into_inner().expect("findings");
    findings.sort();
    assert!(
        findings.is_empty(),
        "library code called guest-replaceable intrinsics while loading:\n{}",
        findings.join("\n")
    );
}
