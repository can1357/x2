//! Heap image files (ADR 0213): a start-up restored from the `base` (`-S`) or `site` image
//! behaves as a cold one under another working directory, arguments, environment variables,
//! time zone, locale and hash seed; a missing, corrupt or stale image falls back to a cold
//! start-up; `verify` finds the written image equal to a cold build; the writer never runs
//! the program; user code in `site` keeps a start-up out of images.

#![cfg(all(unix, not(target_os = "emscripten")))]

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Prints what the process-bound start-up decides, under `-S`.
const PROBE: &str = "\
import sys, os, time
print(sys.argv)
print(sys.orig_argv[1:])
print(os.getcwd())
print(os.environ.get('HEAP_IMAGE_TEST_PROBE'))
print(time.tzname)
print(hash('heap image'), hash(b'heap image'), hash(('a', 1)))
print({'b': 1, 'a': 2, 'heap image': 3})
print(sys.flags)
print(sys.path[0], sys.executable)
print(sys.stdout.encoding, sys.stdout.errors, sys.stdin is not None)
print(sorted(sys.modules))
print(sys.getdefaultencoding(), sys.getfilesystemencoding())
";

/// Prints what the process-bound start-up and `site` decide.
const SITE_PROBE: &str = "\
import sys, os, time, site
print(sys.argv)
print(os.getcwd())
print(os.environ.get('HEAP_IMAGE_TEST_PROBE'), os.environ.get('HOME'), len(os.environ) == len(os.environb))
print(time.tzname)
print(hash('heap image'), hash(b'heap image'))
print(sys.path[1:])
print(sys.prefix, sys.executable, site.ENABLE_USER_SITE, site.USER_SITE)
print(sorted(sys.modules))
print(sys.flags)
print(type(__builtins__.help).__name__, repr(quit))
";

/// A scratch cache directory (and, for the `site` profile, a home directory), removed on
/// drop.
struct Cache {
    root: PathBuf,
    /// Whether the start-ups run `site` (the `site` profile) or not (`-S`, `base`).
    site: bool,
}

impl Drop for Cache {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Cache {
    fn new(tag: &str) -> Self {
        Self::make(tag, false)
    }

    fn site(tag: &str) -> Self {
        Self::make(tag, true)
    }

    fn make(tag: &str, site: bool) -> Self {
        let root = std::env::temp_dir().join(format!("x2_heap_image_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).expect("make the cache directory");
        Self { root, site }
    }

    /// The user site-packages directory of the cache's home, made.
    fn user_site(&self) -> PathBuf {
        let output = Command::new(support::x2())
            .args(["-c", "import site; print(site.USER_SITE)"])
            .env("HOME", self.root.join("home"))
            .env("X2_HEAP_IMAGE", "0")
            .output()
            .expect("run x2");
        let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        std::fs::create_dir_all(&path).expect("make the user site directory");
        // The writer refuses an image while a file it records may still be changing.
        std::thread::sleep(std::time::Duration::from_millis(2100));
        path
    }

    /// The one image file written under this cache, if any.
    fn image(&self) -> Option<PathBuf> {
        let heap = self.root.join("x2").join("heap");
        std::fs::read_dir(heap).ok()?.flatten().find_map(|build| {
            std::fs::read_dir(build.path())
                .ok()?
                .flatten()
                .map(|entry| entry.path())
                .find(|path| path.extension().is_some_and(|extension| extension == "img"))
        })
    }

    /// Runs `x2 -S -c PROBE arguments…` (`x2 -c SITE_PROBE arguments…` for the `site`
    /// profile) in `cwd` with the image mode and extra variables.
    fn run(&self, mode: &str, cwd: &Path, arguments: &[&str], variables: &[(&str, &str)]) -> Output {
        self.run_code(if self.site { SITE_PROBE } else { PROBE }, mode, cwd, arguments, variables)
    }

    /// Runs `code` as [`Self::run`] runs its probe.
    fn run_code(&self, code: &str, mode: &str, cwd: &Path, arguments: &[&str], variables: &[(&str, &str)]) -> Output {
        let mut command = Command::new(support::x2());
        if !self.site {
            command.arg("-S");
        }
        command
            .args(["-c", code])
            .args(arguments)
            .current_dir(cwd)
            .env("XDG_CACHE_HOME", &self.root)
            .env("HOME", self.root.join("home"))
            .env("X2_HEAP_IMAGE", mode)
            .env_remove("PYTHONHASHSEED")
            .env_remove("PYTHONUNBUFFERED")
            .env_remove("PYTHONIOENCODING");
        for (name, value) in variables {
            command.env(name, value);
        }
        command.output().expect("run x2")
    }

    /// Writes the image as the detached writer would.
    fn write(&self) -> PathBuf {
        settle_executable();
        let output = self.run("write", &self.root, &[], &[]);
        assert!(output.status.success(), "the writer failed: {output:?}");
        assert!(output.stdout.is_empty(), "the writer runs no program: {output:?}");
        self.image().expect("the writer wrote an image")
    }
}

/// Waits until the executable under test changed more than the writer's timestamp tick ago:
/// a writer refuses an image while a probed file may still be changing (a fresh build).
fn settle_executable() {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(support::x2()).expect("stat the executable");
    let changed = std::time::UNIX_EPOCH
        + std::time::Duration::new(metadata.ctime().unsigned_abs(), metadata.ctime_nsec().unsigned_abs() as u32);
    let age = std::time::SystemTime::now().duration_since(changed).unwrap_or_default();
    if let Some(wait) = std::time::Duration::from_secs(3).checked_sub(age) {
        std::thread::sleep(wait);
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_restored_start_up_matches_a_cold_one_under_another_environment() {
    let cache = Cache::new("env");
    cache.write();
    let elsewhere = std::env::temp_dir();
    let variations: [(&Path, &[&str], &[(&str, &str)]); 4] = [
        (&cache.root, &[], &[("PYTHONHASHSEED", "5")]),
        (&elsewhere, &["one", "two"], &[("HEAP_IMAGE_TEST_PROBE", "set"), ("PYTHONHASHSEED", "12345")]),
        (&elsewhere, &["x"], &[("TZ", "Asia/Tokyo"), ("LANG", "C"), ("LC_ALL", "C"), ("PYTHONHASHSEED", "1")]),
        (&cache.root, &[], &[("PYTHONIOENCODING", "latin-1:replace"), ("PYTHONHASHSEED", "7")]),
    ];
    for (cwd, arguments, variables) in variations {
        let restored = cache.run("info", cwd, arguments, variables);
        assert!(
            stderr(&restored).contains("heap image base: hit"),
            "restored from the image under {variables:?}: {}",
            stderr(&restored)
        );
        let cold = cache.run("0", cwd, arguments, variables);
        assert!(cold.status.success(), "the cold start-up failed: {cold:?}");
        assert_eq!(restored.status.code(), cold.status.code());
        assert_eq!(
            String::from_utf8_lossy(&restored.stdout),
            String::from_utf8_lossy(&cold.stdout),
            "restored and cold start-ups differ under {cwd:?} {arguments:?} {variables:?}"
        );
    }
}

#[test]
fn a_random_hash_seed_is_drawn_per_process_after_a_restore() {
    let cache = Cache::new("seed");
    cache.write();
    let hashes: Vec<String> = (0..2)
        .map(|_| {
            let output = cache.run("on", &cache.root, &[], &[]);
            assert!(output.status.success(), "{output:?}");
            String::from_utf8_lossy(&output.stdout).lines().nth(5).unwrap_or_default().to_owned()
        })
        .collect();
    assert_ne!(hashes[0], hashes[1], "two restored processes drew the same hash key");
}

#[test]
fn the_written_image_verifies_against_a_cold_build() {
    let cache = Cache::new("verify");
    cache.write();
    let output = cache.run("verify", &cache.root, &[], &[]);
    assert!(output.status.success(), "verify found a difference: {}", stderr(&output));
    assert!(stderr(&output).contains("heap image base verified"), "{}", stderr(&output));
}

#[test]
fn a_corrupt_image_falls_back_to_a_cold_start_up() {
    let cache = Cache::new("corrupt");
    let image = cache.write();
    let mut bytes = std::fs::read(&image).expect("read the image");
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x5a;
    std::fs::write(&image, &bytes).expect("corrupt the image");
    let cold = cache.run("0", &cache.root, &[], &[("PYTHONHASHSEED", "5")]);
    let fallback = cache.run("info", &cache.root, &[], &[("PYTHONHASHSEED", "5")]);
    assert!(stderr(&fallback).contains("heap image base: failed"), "{}", stderr(&fallback));
    assert_eq!(fallback.stdout, cold.stdout);
    assert!(cache.image().is_none(), "the corrupt image is removed");
    // The failure is recorded: later start-ups run cold without starting the writer.
    let again = cache.run("info", &cache.root, &[], &[("PYTHONHASHSEED", "5")]);
    assert!(stderr(&again).contains("heap image base: refused"), "{}", stderr(&again));
    assert_eq!(again.stdout, cold.stdout);
}

#[test]
fn a_missing_image_falls_back_to_a_cold_start_up() {
    let cache = Cache::new("missing");
    // A file where the cache's `x2` directory would be: no image can be read, and the
    // writer, which cannot make its directory, is not started behind the test's back.
    std::fs::write(cache.root.join("x2"), b"").expect("block the cache directory");
    let cold = cache.run("0", &cache.root, &[], &[("PYTHONHASHSEED", "5")]);
    let missing = cache.run("info", &cache.root, &[], &[("PYTHONHASHSEED", "5")]);
    assert!(stderr(&missing).contains("heap image base: miss"), "{}", stderr(&missing));
    assert_eq!(missing.stdout, cold.stdout);
}

#[test]
fn a_restored_site_start_up_matches_a_cold_one_under_another_environment() {
    let cache = Cache::site("site_env");
    cache.user_site();
    cache.write();
    let elsewhere = std::env::temp_dir();
    let variations: [(&Path, &[&str], &[(&str, &str)]); 3] = [
        (&cache.root, &[], &[("PYTHONHASHSEED", "5")]),
        (&elsewhere, &["one"], &[("HEAP_IMAGE_TEST_PROBE", "set"), ("PYTHONHASHSEED", "12345")]),
        (&elsewhere, &[], &[("TZ", "Asia/Tokyo"), ("LANG", "C"), ("LC_ALL", "C"), ("PYTHONHASHSEED", "1")]),
    ];
    for (cwd, arguments, variables) in variations {
        let restored = cache.run("info", cwd, arguments, variables);
        assert!(
            stderr(&restored).contains("heap image site: hit"),
            "restored from the image under {variables:?}: {}",
            stderr(&restored)
        );
        let cold = cache.run("0", cwd, arguments, variables);
        assert!(cold.status.success(), "the cold start-up failed: {cold:?}");
        assert_eq!(restored.status.code(), cold.status.code());
        assert_eq!(
            String::from_utf8_lossy(&restored.stdout),
            String::from_utf8_lossy(&cold.stdout),
            "restored and cold start-ups differ under {cwd:?} {arguments:?} {variables:?}"
        );
    }
}

#[test]
fn the_site_image_verifies_and_round_trips() {
    let cache = Cache::site("site_verify");
    cache.write();
    let output = cache.run("verify", &cache.root, &[], &[]);
    assert!(output.status.success(), "verify found a difference: {}", stderr(&output));
    assert!(stderr(&output).contains("heap image site verified"), "{}", stderr(&output));
    let output = cache.run("roundtrip", &cache.root, &[], &[]);
    assert!(output.status.success(), "the round trip found a difference: {}", stderr(&output));
}

#[test]
fn a_new_pth_file_makes_the_site_image_stale() {
    let cache = Cache::site("site_stale");
    let user_site = cache.user_site();
    cache.write();
    std::fs::write(user_site.join("extra.pth"), "extra-directory\n").expect("write a .pth file");
    let stale = cache.run("info", &cache.root, &[], &[("PYTHONHASHSEED", "5")]);
    assert!(stderr(&stale).contains("heap image site: stale"), "{}", stderr(&stale));
    let cold = cache.run("0", &cache.root, &[], &[("PYTHONHASHSEED", "5")]);
    assert_eq!(stale.stdout, cold.stdout);
}

#[test]
fn a_pth_file_that_imports_keeps_the_start_up_out_of_images() {
    let cache = Cache::site("site_pth");
    let user_site = cache.user_site();
    std::fs::write(user_site.join("hook.pth"), "import os\n").expect("write a .pth file");
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let output = cache.run("write", &cache.root, &[], &[]);
    assert!(output.status.success(), "{output:?}");
    assert!(cache.image().is_none(), "no image of a start-up that ran user code");
    let refused = cache.run("info", &cache.root, &[], &[]);
    assert!(stderr(&refused).contains("heap image site: refused"), "{}", stderr(&refused));
}

#[test]
fn the_writer_never_runs_the_program() {
    for cache in [Cache::new("writer_base"), Cache::site("writer_site")] {
        let marker = cache.root.join("marker");
        let code = format!("open({:?}, 'w').close()", marker.display().to_string());
        settle_executable();
        let output = cache.run_code(&code, "write", &cache.root, &[], &[]);
        assert!(output.status.success(), "{output:?}");
        assert!(cache.image().is_some(), "the writer wrote an image");
        assert!(!marker.exists(), "the writer ran the program");
    }
}
