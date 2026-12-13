//! Heap images (ADR 0213): a runtime restored from an image of a freshly built one matches
//! it object by object, works under any hash seed, and a corrupt, truncated or foreign
//! image is refused before anything is restored.
//!
//! The capture mode is process-wide, so the tests run one at a time.

mod support;

use std::sync::{Mutex, PoisonError};

use objects::{Gc, dict, intern, string};
use vm::{StartError, VmConfig, VmThread, call, function};

/// Serializes the tests: [`vm::image::set_capturing`] is process-wide.
static SERIAL: Mutex<()> = Mutex::new(());

/// The key the tests capture under.
const KEY: &str = "heap image tests";

/// A configuration on the match driver with hash seed `seed`.
fn config(seed: Option<u64>) -> VmConfig {
    VmConfig {
        hash_seed: seed,
        ..support::config(vm::Driver::Match, false, false)
    }
}

/// Builds an interpreter with builtins installed as for a capture, and captures it.
fn captured(seed: Option<u64>) -> Vec<u8> {
    vm::image::set_capturing(true);
    let mut interp = support::start(config(seed));
    let vm = interp.main_context_mut();
    let installed = builtins::install(vm);
    vm::image::set_capturing(false);
    installed.unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::image::capture(vm, KEY, &[]).unwrap_or_else(|refusal| panic!("capture refused: {refusal}"))
}

/// Runs `source` as `__main__` in `vm`, panicking with the exception it raises.
fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<heap image>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let name = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let main = string::from_str(&mut vm.rt, "__main__").expect("value");
    dict::setitem(&mut vm.rt, namespace, name, main).expect("global");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn a_restored_runtime_matches_the_captured_one_object_by_object() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    vm::image::set_capturing(true);
    let mut interp = support::start(config(None));
    let vm = interp.main_context_mut();
    let installed = builtins::install(vm);
    vm::image::set_capturing(false);
    installed.unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let paired = vm::image::roundtrip(vm).unwrap_or_else(|difference| panic!("{difference}"));
    // Every builtin type with its descriptors, `sys` and `builtins` with their contents.
    assert!(paired > 3_000, "only {paired} objects paired");
    // The captured interpreter goes on after its process-bound state is installed.
    builtins::install_process_state(
        vm,
        &builtins::InstallOptions::default(),
        vm::image::Profile::Base,
    )
    .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    run(vm, "import sys\nassert sys.modules['sys'] is sys\n");
}

#[test]
fn restored_dicts_and_sets_work_under_every_hash_seed() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let image = captured(Some(7));
    // CPython 3.15's `hash('sys')`, `hash('__name__')` and `hash(b'sys')` under each seed.
    let expected: [(Option<u64>, Option<(i64, i64, i64)>); 4] = [
        (
            Some(0),
            Some((
                8_591_962_067_542_672_579,
                5_580_060_246_216_126_403,
                8_591_962_067_542_672_579,
            )),
        ),
        (
            Some(1),
            Some((
                1_166_570_314_180_368_045,
                1_703_263_040_438_242_767,
                1_166_570_314_180_368_045,
            )),
        ),
        (
            Some(12_345),
            Some((
                5_200_665_800_417_769_616,
                -3_850_918_565_825_321_115,
                5_200_665_800_417_769_616,
            )),
        ),
        (None, None),
    ];
    for (seed, hashes) in expected {
        let mut interp = vm::image::restore(config(seed), &image, KEY)
            .unwrap_or_else(|error| panic!("restore under seed {seed:?}: {error}"));
        let vm = interp.main_context_mut();
        builtins::install_process_state(
            vm,
            &builtins::InstallOptions::default(),
            vm::image::Profile::Base,
        )
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
        // Strings, dicts and sets of the image: their cached hashes and indices are this
        // process's, and lookups by fresh keys find their entries.
        run(
            vm,
            "import sys, builtins\n\
             assert sys.modules['sys'] is sys and sys.modules['builtins'] is builtins\n\
             assert all(builtins.__dict__[name] is getattr(builtins, name) for name in dir(builtins))\n\
             names = sys.stdlib_module_names\n\
             assert 'os' in names and 'json' in names and 'no such module' not in names\n\
             assert ''.join(['__na', 'me__']) in type.__dict__\n\
             assert hash(sys.__name__) == hash(''.join(['s', 'ys']))\n\
             d = dict.fromkeys(dir(builtins))\n\
             assert all(name in d for name in builtins.__dict__)\n",
        );
        if let Some((name, dunder, bytes)) = hashes {
            run(
                vm,
                &format!(
                    "import sys\n\
                     assert hash(sys.__name__) == {name}, hash(sys.__name__)\n\
                     assert hash('__name__') == {dunder}\n\
                     assert hash(b'sys') == {bytes}\n"
                ),
            );
        }
    }
}

#[test]
fn a_corrupt_truncated_or_foreign_image_is_refused() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let image = captured(None);
    let refused = |bytes: &[u8], key: &str| match vm::image::restore(config(None), bytes, key) {
        Err(StartError::Image(_) | StartError::ImageStale(_)) => {}
        Err(error) => panic!("refused, but not as an image: {error}"),
        Ok(_) => panic!("a bad image was restored"),
    };
    assert!(
        matches!(
            vm::image::restore(config(None), &image, "another start-up"),
            Err(StartError::ImageStale(_))
        ),
        "an image of another start-up is stale"
    );
    for len in [0, 7, 40, image.len() / 2, image.len() - 1] {
        refused(&image[..len], KEY);
    }
    for at in [image.len() / 3, image.len() / 2, image.len() - 9] {
        let mut corrupt = image.clone();
        corrupt[at] ^= 0x40;
        refused(&corrupt, KEY);
    }
    let mut longer = image.clone();
    longer.push(0);
    refused(&longer, KEY);
    // A cold start-up is unaffected.
    let mut interp = support::start(config(None));
    builtins::install(interp.main_context_mut()).expect("a cold install");
}
