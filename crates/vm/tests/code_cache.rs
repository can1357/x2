//! The code cache's serialised form (`compiler::cache`): every benchmark kernel and a sample
//! of standard-library modules round-trip exactly and verify; corrupt blobs are rejected
//! without panicking.

use std::path::{Path, PathBuf};

use compiler::cache::{decode, encode};
use compiler::{CodeUnit, Options};
use frontend::ast::Mode;
use frontend::{lex, parse, symtable};

/// Compiles `path` as the importer would (no runtime needed).
fn compile_file(path: &Path) -> CodeUnit {
    let raw = std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let source = lex::decode(&raw).unwrap_or_else(|_| panic!("{}: decode", path.display()));
    let mut ast =
        parse::parse(&source, Mode::Module).unwrap_or_else(|_| panic!("{}: parse", path.display()));
    let symbols =
        symtable::build(&mut ast).unwrap_or_else(|_| panic!("{}: symtable", path.display()));
    compiler::compile_with_options(&ast, &symbols, &path.to_string_lossy(), Options::default())
        .unwrap_or_else(|_| panic!("{}: compile", path.display()))
}

fn assert_round_trip(path: &Path) {
    let unit = compile_file(path);
    let blob = encode(&unit);
    let decoded = decode(&blob).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert_eq!(decoded, unit, "{}", path.display());
    assert_eq!(encode(&decoded), blob, "{}", path.display());
    // The loader takes each unit's step sites from the blob instead of decoding its code.
    fn same_steps(view: compiler::cache::UnitView<'_>, unit: &CodeUnit) {
        assert_eq!(view.step_sites(), compiler::step_sites(&unit.code), "{}", unit.qualname);
        for (index, child) in unit.children.iter().enumerate() {
            same_steps(view.child(index).expect("indexed child"), child);
        }
    }
    let blob = compiler::cache::Blob::new(blob).expect("an indexed blob");
    same_steps(blob.root(), &unit);
    blob.verify().unwrap_or_else(|error| panic!("{}: {error}", path.display()));
}

#[test]
fn every_benchmark_kernel_round_trips() {
    // Cargo's value when the test runs: it does not recompile the test for a target directory
    // copied from another checkout, whose compiled-in path names that checkout.
    let bench = std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
        .join("../../bench");
    let mut kernels: Vec<PathBuf> = Vec::new();
    for directory in [bench.clone(), bench.join("micro")] {
        for entry in std::fs::read_dir(&directory).expect("bench directory") {
            let path = entry.expect("entry").path();
            if path.extension().is_some_and(|extension| extension == "py") {
                kernels.push(path);
            }
        }
    }
    assert!(kernels.len() > 20, "found {} kernels", kernels.len());
    for kernel in &kernels {
        assert_round_trip(kernel);
    }
}

#[test]
fn standard_library_modules_round_trip() {
    let stdlib = vm::import::default_stdlib_path();
    for module in [
        "os.py",
        "site.py",
        "typing.py",
        "dataclasses.py",
        "json/__init__.py",
        "json/decoder.py",
        "re/_parser.py",
        "collections/__init__.py",
        "_collections_abc.py",
        "enum.py",
        "functools.py",
        "inspect.py",
        "asyncio/base_events.py",
        "string/templatelib.py",
    ] {
        let path = stdlib.join(module);
        if path.exists() {
            assert_round_trip(&path);
        }
    }
}

/// A small unit with constants of most kinds, cells, call keywords and an exception table.
fn sample_blob() -> Vec<u8> {
    let source = "\
import sys
def outer(a, *rest, key=(1, 2.5, 'x\\ud800', b'y', 10**40, -10**30, 3j), **extra):
    total = a
    def inner():
        return total + len(rest)
    try:
        return inner() + sys.maxsize
    except (ValueError, TypeError) as error:
        return f'{error!r:>{a}}'
    finally:
        print(sep='', end='')
class C:
    '''doc'''
    x: int = 1
    async def m(self):
        async for item in self:
            yield item
";
    let mut ast = parse::parse(source, Mode::Module).expect("parse");
    let symbols = symtable::build(&mut ast).expect("symtable");
    let unit = compiler::compile_with_options(&ast, &symbols, "<sample>", Options::default())
        .expect("compile");
    let blob = encode(&unit);
    assert_eq!(decode(&blob).expect("valid sample"), unit);
    blob
}

#[test]
fn embedded_bootstrap_agrees_with_the_checked_blob() {
    let image = include_bytes!(concat!(env!("OUT_DIR"), "/_bootstrap_external.x2c"));
    // SAFETY: build_frozen verified and indexed the embedded image.
    let embedded = unsafe { compiler::cache::Blob::from_embedded(image) };
    let unit = decode(embedded.bytes()).expect("checked ordinary blob prefix");
    assert!(!unit.children.is_empty());
    assert_eq!(compiler::cache::encode_embedded(&unit).unwrap(), image.as_slice());
    // Reconstructs and verifies the tree using the borrowed unit offsets, not a fresh index.
    embedded.verify().expect("preindexed nested units");
}

#[test]
fn truncated_blobs_are_rejected() {
    let blob = sample_blob();
    for len in 0..blob.len() {
        assert!(
            decode(&blob[..len]).is_err(),
            "prefix of {len} bytes accepted"
        );
    }
    let mut longer = blob;
    longer.push(0);
    assert!(decode(&longer).is_err(), "trailing byte accepted");
}

#[test]
fn flipped_bytes_never_panic() {
    let blob = sample_blob();
    // Every header and early byte, then a spread of positions: a debug build verifies each
    // decodable corruption, so the whole blob times three masks would take minutes.
    let stride = (blob.len() / 512).max(1);
    let positions = (0..blob.len()).filter(|&index| index < 256 || index % stride == 0);
    for index in positions {
        for mask in [0x01, 0x80, 0xff] {
            let mut corrupt = blob.clone();
            corrupt[index] ^= mask;
            // Either a clean error or a unit that still verifies; never a panic.
            if let Ok(unit) = decode(&corrupt) {
                assert!(compiler::verify(&unit).is_ok());
            }
        }
    }
    // The tag and the magic are always checked.
    for index in 0..12 {
        let mut corrupt = blob.clone();
        corrupt[index] ^= 0x01;
        assert!(decode(&corrupt).is_err(), "header byte {index}");
    }
}

#[test]
fn oversized_frames_are_rejected() {
    let blob = sample_blob();
    let unit = decode(&blob).expect("valid sample");
    // The largest frame the encoding can address still verifies; anything above it (a flipped
    // high bit of the stored frame size) is rejected before the vm could allocate it.
    for (framesize, valid) in [
        (unit.framesize, true),
        (compiler::MAX_FRAMESIZE, true),
        (compiler::MAX_FRAMESIZE + 1, false),
        (unit.framesize ^ 0x0100_0000, false),
        (unit.framesize ^ 0x8000_0000, false),
        (u32::MAX, false),
    ] {
        let mut corrupt = unit.clone();
        corrupt.framesize = framesize;
        let result = decode(&encode(&corrupt));
        assert_eq!(result.is_ok(), valid, "framesize {framesize}: {result:?}");
        if !valid {
            let error = compiler::verify(&corrupt).expect_err("an oversized frame");
            assert_eq!(error.rule, "frame", "{error}");
        }
    }
}

#[test]
fn indexing_rejects_a_forward_reference_in_a_deferred_unit() {
    use compiler::cache::Blob;
    use compiler::{ConstIdx, Constant};

    let mut root = decode(&sample_blob()).unwrap();
    let mut leaf = &mut root;
    while !leaf.children.is_empty() {
        leaf = leaf.children.last_mut().unwrap();
    }
    leaf.consts.push(Constant::None);
    let index = u32::try_from(leaf.consts.len()).unwrap();
    leaf.consts.push(Constant::Tuple(Box::new([ConstIdx::new(index - 1)])));
    let mut bytes = encode(&root);
    assert!(Blob::new(bytes.clone()).is_ok());

    // This last leaf's final constant ends the blob. Its element must refer to an
    // earlier constant, even if the VM never materializes the leaf.
    bytes.last_chunk_mut::<4>().unwrap().copy_from_slice(&index.to_le_bytes());
    assert!(Blob::new(bytes).is_err());
}

#[test]
fn huge_counts_are_rejected_before_allocating() {
    let blob = sample_blob();
    // The name length right after the header claims 4 GiB.
    let mut corrupt = blob[..12].to_vec();
    corrupt.extend_from_slice(&u32::MAX.to_le_bytes());
    corrupt.extend_from_slice(&blob[16..]);
    assert!(decode(&corrupt).is_err());
}

#[test]
fn unverified_decoding_round_trips_and_the_checksum_sees_every_flip() {
    let blob = sample_blob();
    let unit = compiler::cache::decode_unverified(&blob).expect("valid sample");
    assert_eq!(decode(&blob).expect("valid sample"), unit);
    let sum = compiler::cache::checksum(&blob);
    for index in 0..blob.len() {
        let mut corrupt = blob.clone();
        corrupt[index] ^= 0x10;
        assert_ne!(compiler::cache::checksum(&corrupt), sum, "flip at {index}");
        // The strict parse alone never panics either.
        let _ = compiler::cache::decode_unverified(&corrupt);
    }
    assert_ne!(compiler::cache::checksum(&blob[..blob.len() - 1]), sum);
}
