//! `v128` values crossing the embedding boundary: [`Instance::call`] arguments and results
//! through the export trampolines, host imports through `call_host`, and `v128` globals read
//! and written by compiled code, all in the raw value layout (a `v128` takes two words).

use wasm::test_builder::ModuleBuilder;
use wasm::types::{GlobalType, InitExpr};
use wasm::{Engine, ExternVal, FuncType, Global, HostTrap, Imports, Instance, ValType, WasmVal};

use ValType::{F64, I32, V128};

/// Ten `v128`s: more than either backend passes in vector registers.
const MANY: usize = 10;

fn instantiate(m: &ModuleBuilder, imports: &Imports) -> Instance {
    let module = Engine::new().compile(&m.build()).expect("compile");
    Instance::new(&module, imports).expect("instantiate")
}

/// A distinct `v128` per index, with both halves and every byte different.
fn vec(i: u8) -> u128 {
    u128::from_le_bytes(core::array::from_fn(|byte| u8::try_from(byte).expect("byte").wrapping_mul(17) ^ i.wrapping_mul(0x3B)))
}

/// Calls export `name`, which must succeed.
fn call(inst: &Instance, name: &str, args: &[WasmVal]) -> Vec<WasmVal> {
    inst.call(name, args).unwrap_or_else(|error| panic!("`{name}` failed: {error}"))
}

/// The `v128` argument `i` of a host call.
fn v128_arg(args: &[WasmVal], i: usize) -> Result<u128, HostTrap> {
    match args.get(i) {
        Some(&WasmVal::V128(bits)) => Ok(bits),
        _ => Err(HostTrap::HostError),
    }
}

#[test]
fn v128_params_and_results_cross_calls_and_host_imports() {
    let mut m = ModuleBuilder::new();
    // `swap(x: i32, v: v128) -> (v128, i32)`: returns `(!v, x + 1)`.
    let swap = m.import_func("env", "swap", &[I32, V128], &[V128, I32]);
    let many_params = [V128; MANY];
    // `pick(v0..v9) -> v128`: returns the last one (passed on the stack on both backends).
    let pick = m.import_func("env", "pick", &many_params, &[V128]);
    // `mix(a, x, b, y) -> (b, y, a, x)`.
    let mix = m.func(&[V128, I32, V128, F64], &[V128, F64, V128, I32], |f| {
        f.local_get(2).local_get(3).local_get(0).local_get(1);
    });
    m.export_func("mix", mix);
    let via_host = m.func(&[I32, V128], &[V128, I32], |f| {
        f.local_get(0).local_get(1).call(swap);
    });
    m.export_func("via_host", via_host);
    let last = m.func(&many_params, &[V128], |f| {
        f.local_get(u32::try_from(MANY - 1).expect("index"));
    });
    m.export_func("last", last);
    let forward = m.func(&many_params, &[V128, V128], |f| {
        for i in 0..MANY {
            f.local_get(u32::try_from(i).expect("index"));
        }
        f.call(last);
        for i in 0..MANY {
            f.local_get(u32::try_from(i).expect("index"));
        }
        f.call(pick);
    });
    m.export_func("forward", forward);

    let mut imports = Imports::new();
    imports.define_func(
        "env",
        "swap",
        FuncType::new(&[I32, V128], &[V128, I32]),
        Box::new(|_, args, results| {
            let WasmVal::I32(x) = args[0] else { return Err(HostTrap::HostError) };
            results[0] = WasmVal::V128(!v128_arg(args, 1)?);
            results[1] = WasmVal::I32(x + 1);
            Ok(())
        }),
    );
    imports.define_func(
        "env",
        "pick",
        FuncType::new(&many_params, &[V128]),
        Box::new(|_, args, results| {
            for (i, expected) in (0..MANY).map(|i| vec(u8::try_from(i).expect("index"))).enumerate() {
                if v128_arg(args, i)? != expected {
                    return Err(HostTrap::HostError);
                }
            }
            results[0] = WasmVal::V128(v128_arg(args, MANY - 1)?.rotate_left(8));
            Ok(())
        }),
    );
    let inst = instantiate(&m, &imports);

    let (a, b) = (vec(1), vec(2));
    assert_eq!(
        call(&inst, "mix", &[WasmVal::V128(a), WasmVal::I32(-3), WasmVal::V128(b), WasmVal::F64(0.5)]),
        vec![WasmVal::V128(b), WasmVal::F64(0.5), WasmVal::V128(a), WasmVal::I32(-3)]
    );
    assert_eq!(
        call(&inst, "via_host", &[WasmVal::I32(41), WasmVal::V128(a)]),
        vec![WasmVal::V128(!a), WasmVal::I32(42)]
    );
    let args: Vec<WasmVal> = (0..MANY).map(|i| WasmVal::V128(vec(u8::try_from(i).expect("index")))).collect();
    let tenth = vec(u8::try_from(MANY - 1).expect("index"));
    assert_eq!(call(&inst, "last", &args), vec![WasmVal::V128(tenth)]);
    assert_eq!(
        call(&inst, "forward", &args),
        vec![WasmVal::V128(tenth), WasmVal::V128(tenth.rotate_left(8))]
    );
}

#[test]
fn compiled_code_reads_and_writes_v128_globals() {
    let mut m = ModuleBuilder::new();
    let imported = m.import_global("env", "shared", V128, true);
    let own = m.global(V128, true, InitExpr::V128Const(vec(5).to_le_bytes()));
    let get = m.func(&[], &[V128, V128], |f| {
        f.global_get(imported).global_get(own);
    });
    m.export_func("get", get);
    // `set(v)`: `shared = own`, `own = v`.
    let set = m.func(&[V128], &[], |f| {
        f.global_get(own).global_set(imported).local_get(0).global_set(own);
    });
    m.export_func("set", set);
    m.export_global("own", own);

    let shared = Global::new(
        GlobalType {
            val_type: V128,
            mutable: true,
        },
        WasmVal::V128(vec(4)),
    )
    .expect("global");
    let mut imports = Imports::new();
    imports.define("env", "shared", ExternVal::Global(shared.clone()));
    let inst = instantiate(&m, &imports);

    assert_eq!(call(&inst, "get", &[]), vec![WasmVal::V128(vec(4)), WasmVal::V128(vec(5))]);
    assert_eq!(call(&inst, "set", &[WasmVal::V128(vec(6))]), vec![]);
    assert_eq!(shared.get(), WasmVal::V128(vec(5)));
    assert_eq!(inst.global_get("own").expect("own"), WasmVal::V128(vec(6)));
}
