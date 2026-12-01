//! Links ICU (ADR 0186).
//!
//! - macOS: the system `libicucore` (`#[link]` in `lib.rs`), the library Bun links there.
//! - Elsewhere (and on macOS with `X2_ICU_STATIC=1`, to exercise this path): ICU 78.3, the
//!   release Bun 1.4.4 bundles (oven-sh/WebKit `icu/source.json`), built here from its pinned
//!   source release as two static libraries (`common` → `icuuc`, `i18n` → `icui18n`) with
//!   unrenamed symbols (`U_DISABLE_RENAMING`), configured as Bun configures it
//!   (`UCONFIG_NO_LEGACY_CONVERSION`, no plugins). Its data, `icudt78l.dat`, is filtered as
//!   Bun's WebKit Dockerfile filters it (no converters, transliterators, StringPrep profiles,
//!   confusables, character names, and only the rule-based number formats `SimpleDateFormat`
//!   reaches) and embedded under ICU's data entry point `icudt78_dat` (`lib.rs`).
//!
//! The source release is `X2_ICU_SOURCE` (the `.tgz`, or a directory it was extracted to),
//! else a cached download (`X2_ICU_CACHE`, default `$XDG_CACHE_HOME/x2` or
//! `~/.cache/x2`), fetched with `curl` once and checked against its SHA-256 either way.
//!
//! On GNU/Linux the C++ runtime ICU needs is linked statically from `libstdc++.a` (ADR 0212):
//! `libstdc++.so` would cost every process ≈2.4 M instructions in the dynamic loader, which
//! looks up its ≈3,000 symbol relocations through the whole global scope. The archive is
//! `X2_LIBSTDCXX` when that names a file, else the one the C++ compiler finds
//! (`-print-file-name=libstdc++.a`); `X2_LIBSTDCXX=shared`, or no archive, links `libstdc++.so`
//! as before. The build log says which (a Cargo warning). libstdc++'s symbols stay out of `x2`'s
//! dynamic symbol table (`crates/cli/build.rs`), so C++ extensions keep their own runtime.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The ICU release Bun 1.4.4 bundles.
const VERSION: &str = "78.3";
/// Its major version, which names the data package and its entry point.
const MAJOR: &str = "78";
/// SHA-256 of `icu4c-78.3-sources.tgz` (oven-sh/WebKit `icu/source.json`).
const SHA256: &str = "3a2e7a47604ba702f345878308e6fefeca612ee895cf4a5f222e7955fabfe0c0";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=X2_ICU_STATIC");
    println!("cargo:rerun-if-env-changed=X2_ICU_SOURCE");
    println!("cargo:rerun-if-env-changed=X2_ICU_CACHE");
    println!("cargo::rustc-check-cfg=cfg(icu_static)");
    let os = env::var("CARGO_CFG_TARGET_OS").expect("set by Cargo");
    if os == "macos" && env::var_os("X2_ICU_STATIC").is_none_or(|value| value != "1") {
        return;
    }
    assert_eq!(
        env::var("CARGO_CFG_TARGET_ENDIAN").as_deref(),
        Ok("little"),
        "the embedded ICU data is the little-endian package (icudt{MAJOR}l)"
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("set by Cargo"));
    let root = source_root(&out);
    let source = root.join("source");

    let data = out.join(format!("icudt{MAJOR}l.dat"));
    let package = fs::read(source.join(format!("data/in/icudt{MAJOR}l.dat"))).expect("read ICU's data package");
    fs::write(&data, filter_package(&package)).expect("write the filtered ICU data");
    // `lib.rs` embeds the package with `.incbin`; forward slashes keep the path literal.
    println!("cargo:rustc-env=X2_ICU_DATA={}", data.display().to_string().replace('\\', "/"));
    println!("cargo:rustc-cfg=icu_static");

    let i18n = sources(&source.join("i18n"));
    let common = sources(&source.join("common"));
    let gnu_linux = os == "linux" && env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|abi| abi == "gnu");
    let i18n_build = compile(&source, &i18n, "U_I18N_IMPLEMENTATION", "icui18n", &os, gnu_linux);
    compile(&source, &common, "U_COMMON_IMPLEMENTATION", "icuuc", &os, gnu_linux);
    if gnu_linux {
        link_libstdcxx(&i18n_build);
    }
}

/// Links the C++ runtime for GNU/Linux: `libstdc++.a` when there is one, else `libstdc++.so`.
fn link_libstdcxx(build: &cc::Build) {
    println!("cargo:rerun-if-env-changed=X2_LIBSTDCXX");
    let choice = env::var("X2_LIBSTDCXX").unwrap_or_default();
    let archive = match choice.as_str() {
        "shared" => None,
        "" => {
            let mut command = build.get_compiler().to_command();
            command.arg("-print-file-name=libstdc++.a");
            command
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .map(|path| PathBuf::from(path.trim()))
                // The driver prints the bare name when it finds no such file.
                .filter(|path| path.is_absolute() && path.is_file())
        }
        path => {
            let path = PathBuf::from(path);
            assert!(path.is_file(), "X2_LIBSTDCXX={} is not `shared` or an archive", path.display());
            println!("cargo:rerun-if-changed={}", path.display());
            Some(path)
        }
    };
    match archive {
        Some(archive) => {
            let directory = archive.parent().expect("an archive path has a directory");
            let file = archive.file_name().expect("an archive path names a file").to_string_lossy();
            println!("cargo:rustc-link-search=native={}", directory.display());
            // The archive itself (`-l:libstdc++.a`), not whichever of the `.so` and the `.a` the
            // linker would pick for `-lstdc++`.
            println!("cargo:rustc-link-lib=static:-bundle,+verbatim={file}");
            println!("cargo:warning=C++ runtime: libstdc++ linked statically from {} (ADR 0212)", archive.display());
        }
        None => {
            println!("cargo:rustc-link-lib=stdc++");
            let reason = if choice == "shared" {
                "X2_LIBSTDCXX=shared".to_owned()
            } else {
                "the C++ compiler finds no libstdc++.a (Fedora: libstdc++-static; or set X2_LIBSTDCXX to one)".to_owned()
            };
            println!(
                "cargo:warning=C++ runtime: libstdc++.so linked dynamically, ≈2.4 M more instructions at every start, because {reason} (ADR 0212)"
            );
        }
    }
}

/// The `.cpp` files of one ICU library directory, sorted.
fn sources(directory: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(directory)
        .expect("list ICU sources")
        .map(|entry| entry.expect("read ICU source entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "cpp"))
        .collect();
    files.sort();
    files
}

/// Compiles one ICU library as a static archive, as ICU's `configure` would for a static
/// build without renaming, and returns its build. With `own_cxx_runtime`, the C++ runtime is
/// left to [`link_libstdcxx`].
fn compile(
    source: &Path,
    files: &[PathBuf],
    implementation: &str,
    name: &str,
    os: &str,
    own_cxx_runtime: bool,
) -> cc::Build {
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .files(files)
        .include(source.join("common"))
        .include(source.join("i18n"))
        .define(implementation, None)
        .define("U_STATIC_IMPLEMENTATION", None)
        .define("U_DISABLE_RENAMING", "1")
        .define("UCONFIG_NO_LEGACY_CONVERSION", "1")
        .define("U_ENABLE_DYLOAD", "0")
        .define("U_ATTRIBUTE_DEPRECATED", Some(""))
        .define("U_HAVE_STRTOD_L", "1")
        // ICU is vendored unmodified; its warnings are upstream's.
        .warnings(false)
        .flag_if_supported("-w");
    if os == "windows" {
        build.flag_if_supported("/utf-8").flag_if_supported("/Zc:__cplusplus");
    }
    if own_cxx_runtime {
        build.cpp_link_stdlib(None);
    }
    build.compile(name);
    build
}

/// The extracted release (the directory holding `source/`).
fn source_root(out: &Path) -> PathBuf {
    if let Some(given) = env::var_os("X2_ICU_SOURCE") {
        let given = PathBuf::from(given);
        if given.is_dir() {
            assert!(given.join("source/common").is_dir(), "X2_ICU_SOURCE={} has no source/common", given.display());
            println!("cargo:rerun-if-changed={}", given.display());
            return given;
        }
        verify(&given);
        return extract(&given, out);
    }
    let tarball = cached_tarball();
    extract(&tarball, out)
}

/// The cached source release, downloaded when missing or corrupt.
fn cached_tarball() -> PathBuf {
    let cache = env::var_os("X2_ICU_CACHE").map_or_else(
        || {
            let base = env::var_os("XDG_CACHE_HOME").map_or_else(
                || {
                    let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")).expect("HOME or USERPROFILE");
                    PathBuf::from(home).join(".cache")
                },
                PathBuf::from,
            );
            base.join("x2")
        },
        PathBuf::from,
    );
    fs::create_dir_all(&cache).expect("create the ICU download cache");
    let name = format!("icu4c-{VERSION}-sources.tgz");
    let tarball = cache.join(&name);
    if tarball.is_file() && sha256_hex(&fs::read(&tarball).expect("read cached ICU")) == SHA256 {
        return tarball;
    }
    // Each builder downloads to its own file, so concurrent cache misses never share one.
    let partial = cache.join(format!("{name}.{}.part", std::process::id()));
    let url = format!("https://github.com/unicode-org/icu/releases/download/release-{VERSION}/{name}");
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(&partial)
        .arg(&url)
        .status()
        .unwrap_or_else(|error| panic!("run curl to fetch {url} (or set X2_ICU_SOURCE): {error}"));
    assert!(status.success(), "downloading {url} failed; set X2_ICU_SOURCE to the release tarball or its extracted directory");
    verify(&partial);
    // Publish atomically; where the rename cannot replace a file (Windows), another builder
    // has already published the same verified archive.
    if let Err(error) = fs::rename(&partial, &tarball) {
        assert!(tarball.is_file(), "store the ICU download: {error}");
        fs::remove_file(&partial).expect("remove the duplicate ICU download");
    }
    tarball
}

/// Panics unless `tarball` has the pinned SHA-256.
fn verify(tarball: &Path) {
    let bytes = fs::read(tarball).unwrap_or_else(|error| panic!("read {}: {error}", tarball.display()));
    let digest = sha256_hex(&bytes);
    assert_eq!(digest, SHA256, "{} is not icu4c-{VERSION}-sources.tgz (SHA-256 mismatch)", tarball.display());
}

/// Extracts the release into `out/icu` (the tarball's top directory is `icu/`).
fn extract(tarball: &Path, out: &Path) -> PathBuf {
    let root = out.join("icu");
    if root.join("source/common").is_dir() {
        return root;
    }
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(tarball)
        .arg("-C")
        .arg(out)
        .status()
        .expect("run tar to extract ICU");
    assert!(status.success(), "extracting {} failed", tarball.display());
    assert!(root.join("source/common").is_dir(), "{} did not extract to icu/source", tarball.display());
    root
}

// ---------------------------------------------------------------------------------------
// The data package.
// ---------------------------------------------------------------------------------------

/// Whether Bun's Dockerfile drops a package item: converters, StringPrep profiles,
/// confusables, the converter alias table, transliterators, character names, and the
/// rule-based number formats other than the ones `SimpleDateFormat` reaches.
fn dropped(item: &str) -> bool {
    if matches!(item.rsplit_once('.'), Some((_, "cnv" | "spp" | "cfu"))) {
        return true;
    }
    if item == "cnvalias.icu" || item == "unames.icu" || item.starts_with("translit/") {
        return true;
    }
    if let Some(rest) = item.strip_prefix("rbnf/") {
        return !matches!(rest, "root.res" | "res_index.res" | "ja.res" | "zh.res" | "zh_Hant.res");
    }
    false
}

const fn read_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

/// Rewrites an ICU common data package (`CmnD`, table of contents type 1) without the
/// dropped items, as `icupkg -r` does: same header, items in name order, each 16-byte
/// aligned.
fn filter_package(package: &[u8]) -> Vec<u8> {
    let header_size = usize::from(read_u16(package, 0));
    assert!(package[2] == 0xda && package[3] == 0x27, "not an ICU data package");
    assert_eq!(&package[12..16], b"CmnD", "not an ICU common data package");
    let toc = header_size;
    let count = read_u32(package, toc) as usize;
    let prefix = format!("icudt{MAJOR}l/");
    let mut items: Vec<(&str, &[u8])> = Vec::with_capacity(count);
    for index in 0..count {
        let name_offset = toc + read_u32(package, toc + 4 + index * 8) as usize;
        let data_offset = toc + read_u32(package, toc + 8 + index * 8) as usize;
        let end = if index + 1 < count { toc + read_u32(package, toc + 8 + (index + 1) * 8) as usize } else { package.len() };
        let name_end = name_offset + package[name_offset..].iter().position(|&byte| byte == 0).expect("terminated item name");
        let name = std::str::from_utf8(&package[name_offset..name_end]).expect("ASCII item name");
        let short = name.strip_prefix(&prefix).unwrap_or(name);
        if !dropped(short) {
            items.push((name, &package[data_offset..end]));
        }
    }
    items.sort_by(|a, b| a.0.cmp(b.0));

    let mut out = package[..header_size].to_vec();
    let entries = 4 + items.len() * 8;
    let mut names = Vec::new();
    let mut name_offsets = Vec::with_capacity(items.len());
    for (name, _) in &items {
        name_offsets.push(entries + names.len());
        names.extend_from_slice(name.as_bytes());
        names.push(0);
    }
    let mut data_start = entries + names.len();
    data_start = data_start.next_multiple_of(16);
    let mut data = Vec::new();
    let mut data_offsets = Vec::with_capacity(items.len());
    for (_, bytes) in &items {
        data_offsets.push(data_start + data.len());
        data.extend_from_slice(bytes);
        data.resize(data.len().next_multiple_of(16), 0xaa);
    }
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for (name, offset) in name_offsets.iter().zip(&data_offsets) {
        out.extend_from_slice(&(*name as u32).to_le_bytes());
        out.extend_from_slice(&(*offset as u32).to_le_bytes());
    }
    out.extend_from_slice(&names);
    out.resize(header_size + data_start, 0xaa);
    out.extend_from_slice(&data);
    out
}

// ---------------------------------------------------------------------------------------
// SHA-256 (FIPS 180-4), for checking the download without a tool dependency.
// ---------------------------------------------------------------------------------------

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
    0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
    0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
    0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
    0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
    0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

fn sha256_hex(input: &[u8]) -> String {
    let mut state: [u32; 8] =
        [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut message = input.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&((input.len() as u64) * 8).to_be_bytes());
    for block in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (index, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[index] = u32::from_be_bytes(*word);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7) ^ w[index - 15].rotate_right(18) ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17) ^ w[index - 2].rotate_right(19) ^ (w[index - 2] >> 10);
            w[index] = w[index - 16].wrapping_add(s0).wrapping_add(w[index - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(choice).wrapping_add(K[index]).wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut hex = String::with_capacity(64);
    for word in state {
        let _ = write!(hex, "{word:08x}");
    }
    hex
}
