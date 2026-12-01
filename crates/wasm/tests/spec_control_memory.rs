//! Control flow, memory, tables, globals, host callbacks and WASI of compiled `WebAssembly`
//! on the host backend: multi-value blocks, every branch form, recursion and clean
//! `StackOverflow` recovery, every load/store width with exact bounds checks, bulk memory,
//! indirect calls (in-instance and cross-instance), re-entrant host callbacks, and an
//! end-to-end WASI preview1 program. Modules are encoded in-tree with `wasm::test_builder`.

use std::cell::{Cell, RefCell};
use std::ptr;
use std::rc::Rc;

use wasm::test_builder::{FuncBuilder, ModuleBuilder};
use wasm::types::{BlockType, GlobalType, InitExpr, MemArg, Op};
use wasm::{
    CompiledModule, Engine, ExternVal, FuncType, Global, HostCallback, HostCaller, HostTrap, Imports,
    Instance, TrapCode, ValType, WasiCtx, WasmError, WasmVal,
};

use ValType::{F32, F64, FuncRef, I32, I64};

const PAGE: i32 = 65_536;

// ─────────────────────────────────────────────────────────────────────────────
// Harness
// ─────────────────────────────────────────────────────────────────────────────

fn compile(m: &ModuleBuilder) -> CompiledModule {
    Engine::new()
        .compile(&m.build())
        .unwrap_or_else(|e| panic!("compile failed: {e}"))
}

fn instantiate_with(m: &ModuleBuilder, imports: &Imports) -> Instance {
    Instance::new(&compile(m), imports).unwrap_or_else(|e| panic!("instantiate failed: {e}"))
}

fn instantiate(m: &ModuleBuilder) -> Instance {
    instantiate_with(m, &Imports::new())
}

/// The trap code of a failed instantiation.
fn instantiate_trap(m: &ModuleBuilder, imports: &Imports) -> TrapCode {
    match Instance::new(&compile(m), imports) {
        Err(WasmError::Trap(trap)) => trap.code,
        Err(other) => panic!("instantiation failed without trapping: {other}"),
        Ok(_) => panic!("instantiation succeeded but should trap"),
    }
}

/// Calls export `name`, reducing a trap to its code.
fn call(inst: &Instance, name: &str, args: &[WasmVal]) -> Result<Vec<WasmVal>, TrapCode> {
    match inst.call(name, args) {
        Ok(results) => Ok(results),
        Err(WasmError::Trap(trap)) => Err(trap.code),
        Err(other) => panic!("`{name}` failed without trapping: {other}"),
    }
}

/// Calls export `name`, which must return one `i32`.
fn call_i32(inst: &Instance, name: &str, args: &[WasmVal]) -> i32 {
    match call(inst, name, args).as_deref() {
        Ok([WasmVal::I32(v)]) => *v,
        other => panic!("`{name}({args:?})` returned {other:?}, expected one i32"),
    }
}

/// Calls export `name`, which must trap.
fn trap(inst: &Instance, name: &str, args: &[WasmVal]) -> TrapCode {
    match call(inst, name, args) {
        Err(code) => code,
        Ok(results) => panic!("`{name}({args:?})` returned {results:?} instead of trapping"),
    }
}

const fn v32(v: i32) -> WasmVal {
    WasmVal::I32(v)
}

const fn v64(v: i64) -> WasmVal {
    WasmVal::I64(v)
}

const fn mem_arg(offset: u32) -> MemArg {
    MemArg { align: 0, offset }
}

/// A copy of `len` bytes of memory 0 at `start`.
fn mem_bytes(inst: &Instance, start: usize, len: usize) -> Vec<u8> {
    let memory = inst.default_memory().expect("instance has a memory");
    let memory = memory.borrow();
    memory.as_slice()[start..start + len].to_vec()
}

/// Writes `bytes` into memory 0 at `offset` from the host.
fn write_mem(inst: &Instance, offset: usize, bytes: &[u8]) {
    let memory = inst.default_memory().expect("instance has a memory");
    memory.borrow_mut().write(offset, bytes).expect("host write in bounds");
}

/// A host callback (gives the closure its higher-ranked signature).
fn host(
    f: impl Fn(&mut HostCaller<'_>, &[WasmVal], &mut [WasmVal]) -> Result<(), HostTrap> + 'static,
) -> HostCallback {
    Box::new(f)
}

/// Unwraps an `i32` argument of a host callback.
fn arg_i32(args: &[WasmVal], idx: usize) -> Result<i32, HostTrap> {
    match args.get(idx) {
        Some(WasmVal::I32(v)) => Ok(*v),
        _ => Err(HostTrap::HostError),
    }
}

/// Emits a recursive call to `self_idx` with argument `local.get 0 - delta`.
fn call_self_minus(f: &mut FuncBuilder, self_idx: u32, delta: i32) {
    f.local_get(0).i32_const(delta).op(Op::I32Sub).call(self_idx);
}

// ─────────────────────────────────────────────────────────────────────────────
// Control flow
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn blocks_loops_and_ifs_with_multi_value_params_and_results() {
    let mut m = ModuleBuilder::new();
    let t_2_2 = m.type_index(&[I32, I32], &[I32, I32]);
    let t_5_5 = m.type_index(&[I32; 5], &[I32; 5]);
    let t_2_1 = m.type_index(&[I32, I32], &[I32]);

    // Zero-value blocks, loops and ifs.
    let zero = m.func(&[I32], &[I32], |f| {
        f.block(BlockType::Empty).op(Op::Nop);
        f.block(BlockType::Empty).br(1).end();
        f.end();
        f.loop_(BlockType::Empty).end();
        f.local_get(0).if_(BlockType::Empty).op(Op::Nop).else_().op(Op::Nop).end();
        f.local_get(0);
    });
    m.export_func("zero", zero);

    let one = m.func(&[I32], &[I32], |f| {
        f.block(BlockType::Value(I32)).local_get(0).i32_const(1).op(Op::I32Add).end();
    });
    m.export_func("one", one);

    let two = m.func(&[I32, I32], &[I32, I32], |f| {
        f.local_get(0).local_get(1);
        f.block(BlockType::TypeIdx(t_2_2)).op(Op::I32Add).i32_const(3).end();
    });
    m.export_func("two", two);

    let five = m.func(&[I32; 5], &[I32; 5], |f| {
        for i in 0..5 {
            f.local_get(i);
        }
        f.block(BlockType::TypeIdx(t_5_5));
        f.block(BlockType::TypeIdx(t_5_5)).br(1).end();
        f.op(Op::Unreachable);
        f.end();
    });
    m.export_func("five", five);

    // Loop with two parameters: (n, acc) -> (0, n + (n - 1) + ... + 1).
    let sum_loop = m.func(&[I32], &[I32, I32], |f| {
        let n = f.local(I32);
        let acc = f.local(I32);
        f.local_get(0).i32_const(0);
        f.loop_(BlockType::TypeIdx(t_2_2));
        f.local_set(acc).local_set(n);
        f.local_get(n).local_get(acc).op(Op::I32Add).local_set(acc);
        f.local_get(n).i32_const(1).op(Op::I32Sub).local_tee(n);
        f.local_get(acc).local_get(n).br_if(0);
        f.end();
    });
    m.export_func("sum_loop", sum_loop);

    let if_params = m.func(&[I32, I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).local_get(2);
        f.if_(BlockType::TypeIdx(t_2_1)).op(Op::I32Add).else_().op(Op::I32Sub).end();
    });
    m.export_func("if_params", if_params);

    let nested = m.func(&[I32], &[I32], |f| {
        f.block(BlockType::Value(I32));
        f.loop_(BlockType::Empty);
        f.block(BlockType::Empty);
        f.local_get(0).op(Op::I32Eqz).br_if(0);
        f.i32_const(77).br(2);
        f.end();
        f.i32_const(5);
        f.local_get(0).op(Op::I32Eqz);
        f.if_(BlockType::Value(I32)).i32_const(100).else_().i32_const(200).end();
        f.op(Op::I32Add).br(1);
        f.end();
        f.op(Op::Unreachable);
        f.end();
    });
    m.export_func("nested", nested);

    let inst = instantiate(&m);
    assert_eq!(call(&inst, "zero", &[v32(1)]), Ok(vec![v32(1)]));
    assert_eq!(call(&inst, "zero", &[v32(0)]), Ok(vec![v32(0)]));
    assert_eq!(call_i32(&inst, "one", &[v32(41)]), 42);
    assert_eq!(call(&inst, "two", &[v32(4), v32(5)]), Ok(vec![v32(9), v32(3)]));
    let five_args = [v32(1), v32(2), v32(3), v32(4), v32(5)];
    assert_eq!(call(&inst, "five", &five_args), Ok(five_args.to_vec()));
    assert_eq!(call(&inst, "sum_loop", &[v32(10)]), Ok(vec![v32(0), v32(55)]));
    assert_eq!(call(&inst, "sum_loop", &[v32(1)]), Ok(vec![v32(0), v32(1)]));
    assert_eq!(call_i32(&inst, "if_params", &[v32(7), v32(3), v32(1)]), 10);
    assert_eq!(call_i32(&inst, "if_params", &[v32(7), v32(3), v32(0)]), 4);
    assert_eq!(call_i32(&inst, "nested", &[v32(0)]), 105);
    assert_eq!(call_i32(&inst, "nested", &[v32(3)]), 77);
}

#[test]
fn br_br_if_br_table_and_dead_code() {
    let mut m = ModuleBuilder::new();
    let table = m.func(&[I32], &[I32], |f| {
        f.block(BlockType::Value(I32));
        f.block(BlockType::Value(I32));
        f.block(BlockType::Value(I32));
        f.block(BlockType::Value(I32));
        f.i32_const(100).local_get(0);
        f.op(Op::BrTable {
            targets: [0, 1, 2].into(),
            default: 3,
        });
        f.end();
        f.i32_const(1).op(Op::I32Add).br(2);
        f.end();
        f.i32_const(2).op(Op::I32Add).br(1);
        f.end();
        f.i32_const(3).op(Op::I32Add);
        f.end();
    });
    m.export_func("br_table", table);

    // A value-less `br_table` inside a loop: index 0 leaves the loop, any other index
    // (in range or the default) counts one iteration and decrements.
    let table_loop = m.func(&[I32], &[I32], |f| {
        let count = f.local(I32);
        f.block(BlockType::Empty);
        f.loop_(BlockType::Empty);
        f.block(BlockType::Empty);
        f.local_get(0);
        f.op(Op::BrTable {
            targets: [2, 0].into(),
            default: 0,
        });
        f.end();
        f.local_get(count).i32_const(1).op(Op::I32Add).local_set(count);
        f.local_get(0).i32_const(1).op(Op::I32Sub).local_set(0);
        f.br(0);
        f.end();
        f.end();
        f.local_get(count);
    });
    m.export_func("br_table_loop", table_loop);

    let br_if_value = m.func(&[I32], &[I32], |f| {
        f.block(BlockType::Value(I32));
        f.i32_const(10).local_get(0).br_if(0);
        f.op(Op::Drop).i32_const(20);
        f.end();
    });
    m.export_func("br_if_value", br_if_value);

    let after_br = m.func(&[], &[I32], |f| {
        f.block(BlockType::Value(I32));
        f.i32_const(5).br(0);
        f.i32_const(6).op(Op::I32Add).op(Op::Unreachable);
        f.end();
    });
    m.export_func("after_br", after_br);

    let after_return = m.func(&[], &[I32], |f| {
        f.i32_const(9).op(Op::Return);
        f.i32_const(1).op(Op::Unreachable);
    });
    m.export_func("after_return", after_return);

    let only_unreachable = m.func(&[], &[I32], |f| {
        f.op(Op::Unreachable).op(Op::F64Add).op(Op::Drop).i32_const(1);
    });
    m.export_func("unreachable", only_unreachable);

    let inst = instantiate(&m);
    for (idx, want) in [(0, 101), (1, 102), (2, 103), (3, 100), (4, 100), (-1, 100), (1000, 100)] {
        assert_eq!(call_i32(&inst, "br_table", &[v32(idx)]), want, "br_table({idx})");
    }
    assert_eq!(call_i32(&inst, "br_table_loop", &[v32(5)]), 5);
    assert_eq!(call_i32(&inst, "br_table_loop", &[v32(1)]), 1);
    assert_eq!(call_i32(&inst, "br_table_loop", &[v32(0)]), 0);
    assert_eq!(call_i32(&inst, "br_if_value", &[v32(1)]), 10);
    assert_eq!(call_i32(&inst, "br_if_value", &[v32(-7)]), 10);
    assert_eq!(call_i32(&inst, "br_if_value", &[v32(0)]), 20);
    assert_eq!(call_i32(&inst, "after_br", &[]), 5);
    assert_eq!(call_i32(&inst, "after_return", &[]), 9);
    assert_eq!(trap(&inst, "unreachable", &[]), TrapCode::Unreachable);
    assert_eq!(call_i32(&inst, "after_br", &[]), 5, "usable after a trap");
}

#[test]
fn recursion_and_iteration() {
    let mut m = ModuleBuilder::new();
    let fib_iter = m.func(&[I32], &[I64], |f| {
        let a = f.local(I64);
        let b = f.local(I64);
        f.i64_const(1).local_set(b);
        f.block(BlockType::Empty).loop_(BlockType::Empty);
        f.local_get(0).op(Op::I32Eqz).br_if(1);
        f.local_get(a).local_get(b).op(Op::I64Add);
        f.local_get(b).local_set(a);
        f.local_set(b);
        f.local_get(0).i32_const(1).op(Op::I32Sub).local_set(0);
        f.br(0);
        f.end().end();
        f.local_get(a);
    });
    m.export_func("fib_iter", fib_iter);

    let fib_rec = m.next_func_index();
    m.func(&[I32], &[I32], |f| {
        f.local_get(0).i32_const(2).op(Op::I32LtS);
        f.if_(BlockType::Value(I32)).local_get(0).else_();
        call_self_minus(f, fib_rec, 1);
        call_self_minus(f, fib_rec, 2);
        f.op(Op::I32Add).end();
    });
    m.export_func("fib_rec", fib_rec);

    let even = m.next_func_index();
    let odd = even + 1;
    m.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::I32Eqz).if_(BlockType::Value(I32)).i32_const(1).else_();
        call_self_minus(f, odd, 1);
        f.end();
    });
    m.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::I32Eqz).if_(BlockType::Value(I32)).i32_const(0).else_();
        call_self_minus(f, even, 1);
        f.end();
    });
    m.export_func("even", even).export_func("odd", odd);

    // Infinite recursion with a few live locals per frame.
    let runaway = m.next_func_index();
    m.func(&[I32], &[I32], |f| {
        let tmp = f.local(I64);
        f.local_get(0).op(Op::I64ExtendI32S).local_set(tmp);
        f.local_get(0).i32_const(1).op(Op::I32Add).call(runaway);
        f.local_get(tmp).op(Op::I32WrapI64).op(Op::I32Add);
    });
    m.export_func("runaway", runaway);

    let inst = instantiate(&m);
    let fib = |n: u32| (0..n).fold((0_i64, 1_i64), |(a, b), _| (b, a.wrapping_add(b))).0;
    for n in [0, 1, 2, 10, 50, 90] {
        assert_eq!(call(&inst, "fib_iter", &[v32(n as i32)]), Ok(vec![v64(fib(n))]), "fib_iter({n})");
    }
    for n in [0, 1, 2, 10, 20, 25] {
        assert_eq!(i64::from(call_i32(&inst, "fib_rec", &[v32(n as i32)])), fib(n), "fib_rec({n})");
    }
    assert_eq!(call_i32(&inst, "even", &[v32(10)]), 1);
    assert_eq!(call_i32(&inst, "odd", &[v32(10)]), 0);
    assert_eq!(call_i32(&inst, "odd", &[v32(7777)]), 1);
    for _ in 0..3 {
        assert_eq!(trap(&inst, "runaway", &[v32(0)]), TrapCode::StackOverflow);
        assert_eq!(call_i32(&inst, "fib_rec", &[v32(15)]), 610, "normal call after overflow");
        assert_eq!(call_i32(&inst, "even", &[v32(1000)]), 1);
    }
}

#[test]
fn many_parameters_and_multi_value_returns() {
    let mut m = ModuleBuilder::new();
    let params = [I32, I64, F32, F64, I32, I64, F32, F64, I32, I64, F64, F64];
    let results = [I64, F64, I32, F32, I64];
    // Positional weights catch swapped arguments: ints = a0 + 2a1 + 4a4 + 8a5 + 16a8 + 32a9,
    // floats = a2 + 2a3 + 4a6 + 8a7 + 16a10 + 32a11.
    let many = m.func(&params, &results, |f| {
        f.local_get(9);
        for (k, widen) in [(8, true), (5, false), (4, true), (1, false), (0, true)] {
            f.i64_const(2).op(Op::I64Mul).local_get(k);
            if widen {
                f.op(Op::I64ExtendI32S);
            }
            f.op(Op::I64Add);
        }
        f.local_get(11);
        for (k, promote) in [(10, false), (7, false), (6, true), (3, false), (2, true)] {
            f.f64_const(2.0).op(Op::F64Mul).local_get(k);
            if promote {
                f.op(Op::F64PromoteF32);
            }
            f.op(Op::F64Add);
        }
        f.local_get(8).local_get(6);
        f.local_get(9).i64_const(1000).op(Op::I64Mul);
    });
    m.export_func("many", many);

    let push_args = |f: &mut FuncBuilder| {
        f.i32_const(1).i64_const(2).f32_const(3.0).f64_const(4.0);
        f.i32_const(5).i64_const(6).f32_const(7.0).f64_const(8.0);
        f.i32_const(9).i64_const(10).f64_const(11.0).f64_const(12.0);
    };
    let forward = m.func(&[], &results, |f| {
        push_args(f);
        f.call(many);
    });
    m.export_func("forward", forward);

    let checksum = m.func(&[], &[I64], |f| {
        let r0 = f.local(I64);
        let r1 = f.local(F64);
        let r2 = f.local(I32);
        let r3 = f.local(F32);
        let r4 = f.local(I64);
        push_args(f);
        f.call(many);
        f.local_set(r4).local_set(r3).local_set(r2).local_set(r1).local_set(r0);
        f.local_get(r0);
        f.local_get(r1).op(Op::I64TruncF64S).op(Op::I64Add);
        f.local_get(r2).op(Op::I64ExtendI32S).op(Op::I64Add);
        f.local_get(r3).op(Op::I64TruncF32S).op(Op::I64Add);
        f.local_get(r4).op(Op::I64Add);
    });
    m.export_func("checksum", checksum);

    // Ten parameters of one register class (the tail spills to the stack on both ABIs),
    // called through an internal call chain.
    let ints10 = m.func(&[I32; 10], &[I32], |f| {
        f.local_get(9);
        for k in (0..9).rev() {
            f.i32_const(3).op(Op::I32Mul).local_get(k).op(Op::I32Add);
        }
    });
    let floats10 = m.func(&[F64; 10], &[F64], |f| {
        f.local_get(9);
        for k in (0..9).rev() {
            f.f64_const(3.0).op(Op::F64Mul).local_get(k).op(Op::F64Add);
        }
    });
    let chain = m.func(&[], &[I32, F64], |f| {
        for k in 1..=10 {
            f.i32_const(k);
        }
        f.call(ints10);
        for k in 1..=10 {
            f.f64_const(f64::from(k));
        }
        f.call(floats10);
    });
    m.export_func("ints10", ints10).export_func("floats10", floats10).export_func("chain", chain);

    let inst = instantiate(&m);
    let want = vec![v64(537), WasmVal::F64(663.0), v32(9), WasmVal::F32(7.0), v64(10_000)];
    let args = [
        v32(1),
        v64(2),
        WasmVal::F32(3.0),
        WasmVal::F64(4.0),
        v32(5),
        v64(6),
        WasmVal::F32(7.0),
        WasmVal::F64(8.0),
        v32(9),
        v64(10),
        WasmVal::F64(11.0),
        WasmVal::F64(12.0),
    ];
    assert_eq!(call(&inst, "many", &args), Ok(want.clone()));
    assert_eq!(call(&inst, "forward", &[]), Ok(want));
    assert_eq!(call(&inst, "checksum", &[]), Ok(vec![v64(537 + 663 + 9 + 7 + 10_000)]));
    let horner = (1..=10).rev().fold(0_i32, |acc, k| acc * 3 + k);
    let ints: Vec<WasmVal> = (1..=10).map(v32).collect();
    let floats: Vec<WasmVal> = (1..=10).map(|k| WasmVal::F64(f64::from(k))).collect();
    assert_eq!(call_i32(&inst, "ints10", &ints), horner);
    assert_eq!(call(&inst, "floats10", &floats), Ok(vec![WasmVal::F64(f64::from(horner))]));
    assert_eq!(call(&inst, "chain", &[]), Ok(vec![v32(horner), WasmVal::F64(f64::from(horner))]));
}

// ─────────────────────────────────────────────────────────────────────────────
// Memory
// ─────────────────────────────────────────────────────────────────────────────

/// The value a load named `name` reads from `bytes` (little-endian, starting at the address).
fn expected_load(name: &str, b: &[u8]) -> WasmVal {
    let u16_at = || u16::from_le_bytes([b[0], b[1]]);
    let u32_at = || u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let u64_at = || u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    match name {
        "i32.load" => v32(u32_at() as i32),
        "i64.load" => v64(u64_at() as i64),
        "f32.load" => WasmVal::F32(f32::from_bits(u32_at())),
        "f64.load" => WasmVal::F64(f64::from_bits(u64_at())),
        "i32.load8_s" => v32(i32::from(b[0] as i8)),
        "i32.load8_u" => v32(i32::from(b[0])),
        "i32.load16_s" => v32(i32::from(u16_at() as i16)),
        "i32.load16_u" => v32(i32::from(u16_at())),
        "i64.load8_s" => v64(i64::from(b[0] as i8)),
        "i64.load8_u" => v64(i64::from(b[0])),
        "i64.load16_s" => v64(i64::from(u16_at() as i16)),
        "i64.load16_u" => v64(i64::from(u16_at())),
        "i64.load32_s" => v64(i64::from(u32_at() as i32)),
        "i64.load32_u" => v64(i64::from(u32_at())),
        other => panic!("unknown load {other}"),
    }
}

/// Every load: name, constructor, result type, access width.
fn loads() -> [(&'static str, fn(MemArg) -> Op, ValType, usize); 14] {
    [
        ("i32.load", Op::I32Load, I32, 4),
        ("i64.load", Op::I64Load, I64, 8),
        ("f32.load", Op::F32Load, F32, 4),
        ("f64.load", Op::F64Load, F64, 8),
        ("i32.load8_s", Op::I32Load8S, I32, 1),
        ("i32.load8_u", Op::I32Load8U, I32, 1),
        ("i32.load16_s", Op::I32Load16S, I32, 2),
        ("i32.load16_u", Op::I32Load16U, I32, 2),
        ("i64.load8_s", Op::I64Load8S, I64, 1),
        ("i64.load8_u", Op::I64Load8U, I64, 1),
        ("i64.load16_s", Op::I64Load16S, I64, 2),
        ("i64.load16_u", Op::I64Load16U, I64, 2),
        ("i64.load32_s", Op::I64Load32S, I64, 4),
        ("i64.load32_u", Op::I64Load32U, I64, 4),
    ]
}

/// Every store: name, constructor, value type, access width.
fn stores() -> [(&'static str, fn(MemArg) -> Op, ValType, usize); 9] {
    [
        ("i32.store", Op::I32Store, I32, 4),
        ("i64.store", Op::I64Store, I64, 8),
        ("f32.store", Op::F32Store, F32, 4),
        ("f64.store", Op::F64Store, F64, 8),
        ("i32.store8", Op::I32Store8, I32, 1),
        ("i32.store16", Op::I32Store16, I32, 2),
        ("i64.store8", Op::I64Store8, I64, 1),
        ("i64.store16", Op::I64Store16, I64, 2),
        ("i64.store32", Op::I64Store32, I64, 4),
    ]
}

/// One page of memory with every load and store exported, plain (`name`) and with
/// `memarg.offset = 3` (`name+3`), plus wrap-around probes.
fn memory_module() -> Instance {
    let mut m = ModuleBuilder::new();
    let mem = m.memory(1, Some(1));
    m.export_memory("mem", mem);
    m.active_data(0, 0, &[0x01, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88]);
    for (name, load, ty, _) in loads() {
        for offset in [0, 3] {
            let f = m.func(&[I32], &[ty], |f| {
                f.local_get(0).op(load(mem_arg(offset)));
            });
            let export = if offset == 0 { name.to_owned() } else { format!("{name}+{offset}") };
            m.export_func(&export, f);
        }
    }
    for (name, store, ty, _) in stores() {
        for offset in [0, 3] {
            let f = m.func(&[I32, ty], &[], |f| {
                f.local_get(0).local_get(1).op(store(mem_arg(offset)));
            });
            let export = if offset == 0 { name.to_owned() } else { format!("{name}+{offset}") };
            m.export_func(&export, f);
        }
    }
    for (name, offset) in [("load_off1", 1), ("load_offmax", u32::MAX)] {
        let f = m.func(&[I32], &[I32], |f| {
            f.local_get(0).op(Op::I32Load8U(mem_arg(offset)));
        });
        m.export_func(name, f);
    }
    let store_off1 = m.func(&[I32, I32], &[], |f| {
        f.local_get(0).local_get(1).op(Op::I32Store8(mem_arg(1)));
    });
    m.export_func("store_off1", store_off1);
    instantiate(&m)
}

#[test]
fn every_load_width_and_sign_aligned_and_unaligned() {
    let inst = memory_module();
    // The active segment initialised the first bytes.
    assert_eq!(mem_bytes(&inst, 0, 8), [0x01, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88]);
    assert_eq!(call_i32(&inst, "i32.load", &[v32(0)]), 0x8483_8201_u32 as i32);

    let pattern: Vec<u8> = (0..64_u32).map(|i| (i.wrapping_mul(0x9E) ^ 0x5A) as u8 | ((i & 1) << 7) as u8).collect();
    write_mem(&inst, 0, &pattern);
    for (name, _, _, width) in loads() {
        for addr in [0_usize, 1, 2, 3, 5, 7, 13, 30] {
            for offset in [0, 3] {
                let export = if offset == 0 { name.to_owned() } else { format!("{name}+{offset}") };
                let want = expected_load(name, &mem_bytes(&inst, addr + offset, width));
                let got = call(&inst, &export, &[v32(addr as i32)]);
                assert_eq!(
                    got.map(|r| r[0].to_bits()),
                    Ok(want.to_bits()),
                    "{export} at {addr}"
                );
            }
        }
    }

    // Bounds: the last fully in-bounds access succeeds, one byte further traps.
    let end = PAGE as usize;
    for (name, _, _, width) in loads() {
        let last = (end - width) as i32;
        assert!(call(&inst, name, &[v32(last)]).is_ok(), "{name} at {last}");
        assert_eq!(trap(&inst, name, &[v32(last + 1)]), TrapCode::MemoryOutOfBounds, "{name} at {}", last + 1);
        assert_eq!(trap(&inst, name, &[v32(-1)]), TrapCode::MemoryOutOfBounds, "{name} at -1");
        let with_offset = format!("{name}+3");
        assert!(call(&inst, &with_offset, &[v32(last - 3)]).is_ok(), "{with_offset} at {}", last - 3);
        assert_eq!(trap(&inst, &with_offset, &[v32(last - 2)]), TrapCode::MemoryOutOfBounds);
    }
}

#[test]
fn every_store_width_with_exact_footprint() {
    let inst = memory_module();
    let value_for = |ty: ValType| match ty {
        I32 => v32(0x1122_3344),
        I64 => v64(0x1122_3344_5566_7788),
        F32 => WasmVal::F32(f32::from_bits(0x7FA0_0001)),
        F64 => WasmVal::F64(f64::from_bits(0x7FF4_0000_0000_0001)),
        other => panic!("no store of {other:?}"),
    };
    for (name, _, ty, width) in stores() {
        for addr in [100_usize, 101, 103, 105] {
            for offset in [0, 3] {
                write_mem(&inst, 90, &[0xEE; 32]);
                let export = if offset == 0 { name.to_owned() } else { format!("{name}+{offset}") };
                let val = value_for(ty);
                assert_eq!(call(&inst, &export, &[v32(addr as i32), val]), Ok(vec![]), "{export} at {addr}");
                let at = addr + offset;
                let bytes = mem_bytes(&inst, 90, 32);
                let written = &bytes[at - 90..at - 90 + width];
                assert_eq!(written, &val.to_bits().to_le_bytes()[..width], "{export} at {addr}");
                assert!(bytes[..at - 90].iter().all(|&b| b == 0xEE), "{export} wrote below {at}");
                assert!(bytes[at - 90 + width..].iter().all(|&b| b == 0xEE), "{export} wrote past its width");
            }
        }
        let last = (PAGE as usize - width) as i32;
        assert_eq!(call(&inst, name, &[v32(last), value_for(ty)]), Ok(vec![]));
        assert_eq!(trap(&inst, name, &[v32(last + 1), value_for(ty)]), TrapCode::MemoryOutOfBounds);
    }
    // A trapping store writes nothing.
    write_mem(&inst, (PAGE - 4) as usize, &[0; 4]);
    assert_eq!(trap(&inst, "i64.store", &[v32(PAGE - 4), v64(-1)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(mem_bytes(&inst, (PAGE - 4) as usize, 4), [0; 4]);
}

#[test]
fn memarg_offset_never_wraps_around_32_bits() {
    let inst = memory_module();
    write_mem(&inst, 0, &[0x77]);
    assert_eq!(call_i32(&inst, "load_off1", &[v32(0)]), 0x82);
    assert_eq!(trap(&inst, "load_off1", &[v32(-1)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(trap(&inst, "load_off1", &[v32(PAGE - 1)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(trap(&inst, "load_offmax", &[v32(1)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(trap(&inst, "load_offmax", &[v32(0)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(trap(&inst, "store_off1", &[v32(-1), v32(0x55)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(mem_bytes(&inst, 0, 1), [0x77], "a wrapped store must not hit address 0");
    assert_eq!(trap(&inst, "i32.load+3", &[v32(-3)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(trap(&inst, "i64.store+3", &[v32(-3), v64(1)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(mem_bytes(&inst, 0, 1), [0x77]);
}

#[test]
fn memory_size_and_grow() {
    let mut m = ModuleBuilder::new();
    let mem = m.memory(1, Some(3));
    m.export_memory("mem", mem);
    let size = m.func(&[], &[I32], |f| {
        f.op(Op::MemorySize(0));
    });
    let grow = m.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::MemoryGrow(0));
    });
    let load = m.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::I32Load(mem_arg(0)));
    });
    let store = m.func(&[I32, I32], &[], |f| {
        f.local_get(0).local_get(1).op(Op::I32Store(mem_arg(0)));
    });
    // Grows inside the function, then accesses the new page: the cached base and size must
    // be reloaded after `memory.grow`.
    let grow_store_load = m.func(&[I32, I32], &[I32], |f| {
        f.i32_const(1).op(Op::MemoryGrow(0)).op(Op::Drop);
        f.local_get(0).local_get(1).op(Op::I32Store(mem_arg(0)));
        f.local_get(0).op(Op::I32Load(mem_arg(0)));
    });
    m.export_func("size", size)
        .export_func("grow", grow)
        .export_func("load", load)
        .export_func("store", store)
        .export_func("grow_store_load", grow_store_load);
    let inst = instantiate(&m);

    assert_eq!(call_i32(&inst, "size", &[]), 1);
    assert_eq!(trap(&inst, "store", &[v32(PAGE + 8), v32(1)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(call_i32(&inst, "grow", &[v32(0)]), 1);

    // Host-side growth is visible to compiled code.
    let memory = inst.default_memory().expect("memory");
    assert_eq!(memory.borrow_mut().grow(1), 1);
    assert_eq!(call_i32(&inst, "size", &[]), 2);
    assert_eq!(call(&inst, "store", &[v32(PAGE + 8), v32(0x1234)]), Ok(vec![]));
    assert_eq!(call_i32(&inst, "load", &[v32(PAGE + 8)]), 0x1234);

    assert_eq!(call_i32(&inst, "grow_store_load", &[v32(2 * PAGE + 16), v32(77)]), 77);
    assert_eq!(call_i32(&inst, "size", &[]), 3);
    assert_eq!(memory.borrow().size_pages(), 3);
    assert_eq!(memory.borrow().size_bytes(), 3 * PAGE as usize);
    assert_eq!(call_i32(&inst, "load", &[v32(3 * PAGE - 4)]), 0, "new pages are zeroed");
    assert_eq!(trap(&inst, "load", &[v32(3 * PAGE - 3)]), TrapCode::MemoryOutOfBounds);

    // Past the maximum: -1 and nothing changes.
    assert_eq!(call_i32(&inst, "grow", &[v32(1)]), -1);
    assert_eq!(call_i32(&inst, "grow", &[v32(-1)]), -1);
    assert_eq!(call_i32(&inst, "grow", &[v32(0)]), 3);
    assert_eq!(call_i32(&inst, "grow_store_load", &[v32(16), v32(5)]), 5);
    assert_eq!(call_i32(&inst, "size", &[]), 3);
    assert_eq!(call_i32(&inst, "load", &[v32(2 * PAGE + 16)]), 77);
    assert_eq!(trap(&inst, "load", &[v32(3 * PAGE)]), TrapCode::MemoryOutOfBounds);
}

/// Memory with bulk-memory exports over passive segment `"hello"` and an active segment of
/// `1..=10` at 100.
fn bulk_module() -> Instance {
    let mut m = ModuleBuilder::new();
    m.memory(1, None);
    m.active_data(0, 100, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    let seg = m.passive_data(b"hello");
    let copy = m.func(&[I32, I32, I32], &[], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::MemoryCopy { dst: 0, src: 0 });
    });
    let fill = m.func(&[I32, I32, I32], &[], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::MemoryFill(0));
    });
    let init = m.func(&[I32, I32, I32], &[], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::MemoryInit {
            data_idx: seg,
            mem_idx: 0,
        });
    });
    let drop = m.func(&[], &[], |f| {
        f.op(Op::DataDrop(seg));
    });
    m.export_func("copy", copy)
        .export_func("fill", fill)
        .export_func("init", init)
        .export_func("drop", drop);
    instantiate(&m)
}

#[test]
fn memory_copy_overlapping_and_bounds() {
    let inst = bulk_module();
    let original: Vec<u8> = (1..=10).collect();
    assert_eq!(mem_bytes(&inst, 100, 10), original);

    // dst > src: must copy backwards.
    call(&inst, "copy", &[v32(102), v32(100), v32(8)]).unwrap();
    assert_eq!(mem_bytes(&inst, 100, 10), [1, 2, 1, 2, 3, 4, 5, 6, 7, 8]);

    // dst < src: must copy forwards.
    write_mem(&inst, 100, &original);
    call(&inst, "copy", &[v32(100), v32(102), v32(8)]).unwrap();
    assert_eq!(mem_bytes(&inst, 100, 10), [3, 4, 5, 6, 7, 8, 9, 10, 9, 10]);

    // Large overlapping copy (beyond any small-copy fast path).
    let big: Vec<u8> = (0..=255).collect();
    write_mem(&inst, 1000, &big);
    call(&inst, "copy", &[v32(1001), v32(1000), v32(256)]).unwrap();
    let mut want = vec![0_u8];
    want.extend_from_slice(&big);
    assert_eq!(mem_bytes(&inst, 1000, 257), want);

    write_mem(&inst, PAGE as usize - 8, &[0; 8]);
    assert_eq!(trap(&inst, "copy", &[v32(PAGE - 6), v32(100), v32(7)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(mem_bytes(&inst, PAGE as usize - 8, 8), [0; 8], "out-of-bounds copy writes nothing");
    assert_eq!(trap(&inst, "copy", &[v32(0), v32(PAGE - 6), v32(7)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(trap(&inst, "copy", &[v32(0), v32(0), v32(-1)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(call(&inst, "copy", &[v32(PAGE), v32(PAGE), v32(0)]), Ok(vec![]));
    assert_eq!(trap(&inst, "copy", &[v32(PAGE + 1), v32(0), v32(0)]), TrapCode::MemoryOutOfBounds);
}

#[test]
fn memory_fill_and_bounds() {
    let inst = bulk_module();
    write_mem(&inst, 198, &[0; 10]);
    call(&inst, "fill", &[v32(200), v32(0xAB), v32(5)]).unwrap();
    assert_eq!(mem_bytes(&inst, 198, 10), [0, 0, 0xAB, 0xAB, 0xAB, 0xAB, 0xAB, 0, 0, 0]);
    call(&inst, "fill", &[v32(200), v32(0x1FF), v32(2)]).unwrap();
    assert_eq!(mem_bytes(&inst, 200, 3), [0xFF, 0xFF, 0xAB], "only the low byte fills");
    call(&inst, "fill", &[v32(4096), v32(7), v32(1000)]).unwrap();
    assert!(mem_bytes(&inst, 4096, 1000).iter().all(|&b| b == 7));
    assert_eq!(mem_bytes(&inst, 5096, 1), [0]);
    assert_eq!(trap(&inst, "fill", &[v32(PAGE - 1), v32(1), v32(2)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(mem_bytes(&inst, PAGE as usize - 1, 1), [0], "out-of-bounds fill writes nothing");
    assert_eq!(call(&inst, "fill", &[v32(PAGE), v32(1), v32(0)]), Ok(vec![]));
    assert_eq!(trap(&inst, "fill", &[v32(PAGE + 1), v32(1), v32(0)]), TrapCode::MemoryOutOfBounds);
}

#[test]
fn memory_init_and_data_drop() {
    let inst = bulk_module();
    call(&inst, "init", &[v32(300), v32(1), v32(3)]).unwrap();
    assert_eq!(mem_bytes(&inst, 300, 3), *b"ell");
    call(&inst, "init", &[v32(400), v32(0), v32(5)]).unwrap();
    assert_eq!(mem_bytes(&inst, 400, 5), *b"hello");
    assert_eq!(trap(&inst, "init", &[v32(300), v32(3), v32(3)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(trap(&inst, "init", &[v32(PAGE - 2), v32(0), v32(3)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(call(&inst, "init", &[v32(300), v32(5), v32(0)]), Ok(vec![]));
    assert_eq!(trap(&inst, "init", &[v32(300), v32(6), v32(0)]), TrapCode::MemoryOutOfBounds);

    call(&inst, "drop", &[]).unwrap();
    assert_eq!(trap(&inst, "init", &[v32(300), v32(0), v32(1)]), TrapCode::MemoryOutOfBounds);
    assert_eq!(call(&inst, "init", &[v32(300), v32(0), v32(0)]), Ok(vec![]), "len 0 after drop succeeds");
    call(&inst, "drop", &[]).unwrap();
    assert_eq!(mem_bytes(&inst, 300, 3), *b"ell");
}

#[test]
fn active_data_segments_initialise_and_trap_out_of_bounds() {
    let mut m = ModuleBuilder::new();
    m.memory(1, None);
    m.active_data(0, 8, b"abc");
    m.active_data(0, PAGE - 2, b"xy");
    let inst = instantiate(&m);
    assert_eq!(mem_bytes(&inst, 8, 3), *b"abc");
    assert_eq!(mem_bytes(&inst, PAGE as usize - 2, 2), *b"xy");

    let mut bad = ModuleBuilder::new();
    bad.memory(1, None);
    bad.active_data(0, PAGE - 1, b"ab");
    assert_eq!(instantiate_trap(&bad, &Imports::new()), TrapCode::MemoryOutOfBounds);
}

// ─────────────────────────────────────────────────────────────────────────────
// Tables and indirect calls
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn call_indirect_and_table_operations() {
    let mut m = ModuleBuilder::new();
    let t_bin = m.type_index(&[I32, I32], &[I32]);
    let t_dup = m.push_type(&[I32, I32], &[I32]);
    let t_konst = m.type_index(&[], &[I32]);
    let tab = m.table(FuncRef, 4, Some(8));
    m.export_table("tab", tab);
    let add = m.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).op(Op::I32Add);
    });
    let sub = m.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).op(Op::I32Sub);
    });
    let konst = m.func(&[], &[I32], |f| {
        f.i32_const(42);
    });
    m.active_elem(tab, 0, &[add, sub, konst]);
    let passive = m.passive_elem(&[sub, add]);

    for (name, type_idx) in [("call_ind", t_bin), ("call_dup", t_dup)] {
        let f = m.func(&[I32, I32, I32], &[I32], |f| {
            f.local_get(0).local_get(1).local_get(2);
            f.op(Op::CallIndirect { type_idx, table_idx: 0 });
        });
        m.export_func(name, f);
    }
    let call_konst = m.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::CallIndirect {
            type_idx: t_konst,
            table_idx: 0,
        });
    });
    let size = m.func(&[], &[I32], |f| {
        f.op(Op::TableSize(0));
    });
    let grow = m.func(&[I32], &[I32], |f| {
        f.op(Op::RefNull(FuncRef)).local_get(0).op(Op::TableGrow(0));
    });
    let is_null = m.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::TableGet(0)).op(Op::RefIsNull);
    });
    let set_konst = m.func(&[I32], &[], |f| {
        f.local_get(0).op(Op::RefFunc(konst)).op(Op::TableSet(0));
    });
    let set_null = m.func(&[I32], &[], |f| {
        f.local_get(0).op(Op::RefNull(FuncRef)).op(Op::TableSet(0));
    });
    let fill_add = m.func(&[I32, I32], &[], |f| {
        f.local_get(0).op(Op::RefFunc(add)).local_get(1).op(Op::TableFill(0));
    });
    let copy = m.func(&[I32, I32, I32], &[], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::TableCopy { dst: 0, src: 0 });
    });
    let init = m.func(&[I32, I32, I32], &[], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::TableInit {
            elem_idx: passive,
            table_idx: 0,
        });
    });
    let drop = m.func(&[], &[], |f| {
        f.op(Op::ElemDrop(passive));
    });
    let ref_checks = m.func(&[], &[I32], |f| {
        f.op(Op::RefFunc(add)).op(Op::RefIsNull).i32_const(10).op(Op::I32Mul);
        f.op(Op::RefNull(FuncRef)).op(Op::RefIsNull).op(Op::I32Add);
    });
    m.export_func("call_konst", call_konst)
        .export_func("size", size)
        .export_func("grow", grow)
        .export_func("is_null", is_null)
        .export_func("set_konst", set_konst)
        .export_func("set_null", set_null)
        .export_func("fill_add", fill_add)
        .export_func("copy", copy)
        .export_func("init", init)
        .export_func("drop", drop)
        .export_func("ref_checks", ref_checks);
    let inst = instantiate(&m);
    let ind = |a: i32, b: i32, idx: i32| call(&inst, "call_ind", &[v32(a), v32(b), v32(idx)]);

    // Hits, structurally equal type, and each failure mode.
    assert_eq!(ind(5, 3, 0), Ok(vec![v32(8)]));
    assert_eq!(ind(5, 3, 1), Ok(vec![v32(2)]));
    assert_eq!(call_i32(&inst, "call_dup", &[v32(5), v32(3), v32(0)]), 8);
    assert_eq!(call_i32(&inst, "call_konst", &[v32(2)]), 42);
    assert_eq!(ind(5, 3, 2), Err(TrapCode::IndirectCallTypeMismatch));
    assert_eq!(trap(&inst, "call_konst", &[v32(0)]), TrapCode::IndirectCallTypeMismatch);
    assert_eq!(ind(5, 3, 3), Err(TrapCode::IndirectCallNull));
    assert_eq!(ind(5, 3, 4), Err(TrapCode::TableOutOfBounds));
    assert_eq!(ind(5, 3, -1), Err(TrapCode::TableOutOfBounds));

    // size / grow.
    assert_eq!(call_i32(&inst, "size", &[]), 4);
    assert_eq!(call_i32(&inst, "grow", &[v32(2)]), 4);
    assert_eq!(call_i32(&inst, "size", &[]), 6);
    assert_eq!(ind(5, 3, 5), Err(TrapCode::IndirectCallNull));
    assert_eq!(call_i32(&inst, "grow", &[v32(3)]), -1);
    assert_eq!(call_i32(&inst, "grow", &[v32(2)]), 6);
    assert_eq!(call_i32(&inst, "grow", &[v32(0)]), 8);
    assert_eq!(inst.table("tab").expect("exported table").borrow().len(), 8);
    assert_eq!(ind(5, 3, 8), Err(TrapCode::TableOutOfBounds));

    // get / set.
    assert_eq!(call_i32(&inst, "is_null", &[v32(0)]), 0);
    assert_eq!(call_i32(&inst, "is_null", &[v32(3)]), 1);
    assert_eq!(trap(&inst, "is_null", &[v32(8)]), TrapCode::TableOutOfBounds);
    call(&inst, "set_konst", &[v32(3)]).unwrap();
    assert_eq!(call_i32(&inst, "call_konst", &[v32(3)]), 42);
    call(&inst, "set_null", &[v32(3)]).unwrap();
    assert_eq!(trap(&inst, "call_konst", &[v32(3)]), TrapCode::IndirectCallNull);
    assert_eq!(trap(&inst, "set_null", &[v32(8)]), TrapCode::TableOutOfBounds);

    // fill.
    call(&inst, "fill_add", &[v32(4), v32(4)]).unwrap();
    assert_eq!(ind(2, 2, 7), Ok(vec![v32(4)]));
    assert_eq!(trap(&inst, "fill_add", &[v32(7), v32(2)]), TrapCode::TableOutOfBounds);
    assert_eq!(call(&inst, "fill_add", &[v32(8), v32(0)]), Ok(vec![]));

    // copy (overlapping, src < dst after this: [add, sub, konst] -> [sub, konst, konst]).
    call(&inst, "copy", &[v32(0), v32(1), v32(2)]).unwrap();
    assert_eq!(ind(5, 3, 0), Ok(vec![v32(2)]));
    assert_eq!(call_i32(&inst, "call_konst", &[v32(1)]), 42);
    assert_eq!(trap(&inst, "copy", &[v32(7), v32(0), v32(2)]), TrapCode::TableOutOfBounds);

    // init / elem.drop.
    call(&inst, "init", &[v32(0), v32(0), v32(2)]).unwrap();
    assert_eq!(ind(5, 3, 0), Ok(vec![v32(2)]));
    assert_eq!(ind(5, 3, 1), Ok(vec![v32(8)]));
    assert_eq!(trap(&inst, "init", &[v32(0), v32(1), v32(2)]), TrapCode::TableOutOfBounds);
    call(&inst, "drop", &[]).unwrap();
    assert_eq!(trap(&inst, "init", &[v32(0), v32(0), v32(1)]), TrapCode::TableOutOfBounds);
    assert_eq!(call(&inst, "init", &[v32(0), v32(0), v32(0)]), Ok(vec![]));

    assert_eq!(call_i32(&inst, "ref_checks", &[]), 1);
}

#[test]
fn cross_instance_tables_and_function_imports() {
    let mut a = ModuleBuilder::new();
    let t_bin = a.type_index(&[I32, I32], &[I32]);
    let tab = a.table(FuncRef, 2, None);
    let mul = a.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).op(Op::I32Mul);
    });
    a.active_elem(tab, 0, &[mul]);
    let call_slot = a.func(&[I32, I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::CallIndirect {
            type_idx: t_bin,
            table_idx: 0,
        });
    });
    a.export_table("tab", tab).export_func("mul", mul).export_func("call_slot", call_slot);
    let inst_a = instantiate(&a);

    let mut b = ModuleBuilder::new();
    let imported_mul = b.import_func("a", "mul", &[I32, I32], &[I32]);
    b.import_table("a", "tab", FuncRef, 2, None);
    let t_bin_b = b.type_index(&[I32, I32], &[I32]);
    let bias = b.global(I32, false, InitExpr::I32Const(100));
    // Reads its own instance's global: proves the callee runs with its own context.
    let b_add = b.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).op(Op::I32Add).global_get(bias).op(Op::I32Add);
    });
    b.declare_funcs(&[b_add]);
    let ind = b.func(&[I32, I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::CallIndirect {
            type_idx: t_bin_b,
            table_idx: 0,
        });
    });
    let direct = b.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).call(imported_mul);
    });
    let install = b.func(&[], &[], |f| {
        f.i32_const(1).op(Op::RefFunc(b_add)).op(Op::TableSet(0));
    });
    b.export_func("ind", ind).export_func("direct", direct).export_func("install", install);

    let mut imports = Imports::new();
    imports.define("a", "mul", inst_a.exported_func("mul").expect("mul export"));
    imports.define("a", "tab", inst_a.export("tab").expect("tab export"));
    let inst_b = instantiate_with(&b, &imports);

    assert_eq!(call_i32(&inst_b, "direct", &[v32(6), v32(7)]), 42);
    assert_eq!(call_i32(&inst_b, "ind", &[v32(6), v32(7), v32(0)]), 42);
    assert_eq!(trap(&inst_b, "ind", &[v32(6), v32(7), v32(1)]), TrapCode::IndirectCallNull);
    call(&inst_b, "install", &[]).unwrap();
    assert_eq!(call_i32(&inst_a, "call_slot", &[v32(2), v32(3), v32(1)]), 105);
    assert_eq!(call_i32(&inst_b, "ind", &[v32(2), v32(3), v32(1)]), 105);
    assert_eq!(call_i32(&inst_a, "call_slot", &[v32(2), v32(3), v32(0)]), 6);
    assert_eq!(trap(&inst_a, "call_slot", &[v32(2), v32(3), v32(2)]), TrapCode::TableOutOfBounds);
    assert_eq!(call_i32(&inst_b, "ind", &[v32(1), v32(1), v32(1)]), 102);
}

/// Element segments and start functions that store into an imported table before
/// instantiation fails stay stored (the v2 spec), and so do the functions of an instance
/// dropped afterwards: each slot runs its function with that function's own context.
#[test]
fn functions_stored_into_an_imported_table_outlive_their_instance() {
    let mut owner = ModuleBuilder::new();
    let t_get = owner.type_index(&[], &[I32]);
    let tab = owner.table(FuncRef, 10, None);
    let call_slot = owner.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::CallIndirect { type_idx: t_get, table_idx: 0 });
    });
    owner.export_table("tab", tab).export_func("call_slot", call_slot);
    let owner = instantiate(&owner);
    let mut imports = Imports::new();
    imports.define("m", "tab", owner.export("tab").expect("tab export"));

    // Each writer returns one of its own globals, so a freed context would show.
    let writer = |value: i32, build: &dyn Fn(&mut ModuleBuilder, u32)| {
        let mut m = ModuleBuilder::new();
        m.import_table("m", "tab", FuncRef, 10, None);
        let global = m.global(I32, false, InitExpr::I32Const(value));
        let get = m.func(&[], &[I32], |f| {
            f.global_get(global);
        });
        build(&mut m, get);
        m
    };
    // An element segment, then an out-of-bounds data segment.
    let data_fails = writer(7, &|m, get| {
        m.active_elem(0, 7, &[get]);
        let memory = m.memory(1, None);
        m.active_data(memory, 0x10000, b"d");
    });
    assert_eq!(instantiate_trap(&data_fails, &imports), TrapCode::MemoryOutOfBounds);
    // `table.set` in a start function that then traps.
    let start_fails = writer(8, &|m, get| {
        m.declare_funcs(&[get]);
        let start = m.func(&[], &[], |f| {
            f.i32_const(8).op(Op::RefFunc(get)).op(Op::TableSet(0)).op(Op::Unreachable);
        });
        m.start(start);
    });
    assert_eq!(instantiate_trap(&start_fails, &imports), TrapCode::Unreachable);
    // A successful instance, dropped right away.
    drop(instantiate_with(&writer(9, &|m, get| { m.active_elem(0, 9, &[get]); }), &imports));

    for slot in [7, 8, 9] {
        assert_eq!(call_i32(&owner, "call_slot", &[v32(slot)]), slot);
    }
    assert_eq!(trap(&owner, "call_slot", &[v32(6)]), TrapCode::IndirectCallNull);
}

#[test]
fn select_and_typed_select() {
    let mut m = ModuleBuilder::new();
    let target = m.func(&[], &[], |_| {});
    m.declare_funcs(&[target]);
    let sel_i32 = m.func(&[I32, I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::Select);
    });
    let sel_f64 = m.func(&[F64, F64, I32], &[F64], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::Select);
    });
    let sel_i64 = m.func(&[I64, I64, I32], &[I64], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::SelectTyped(I64));
    });
    let sel_ref = m.func(&[I32], &[I32], |f| {
        f.op(Op::RefFunc(target)).op(Op::RefNull(FuncRef)).local_get(0);
        f.op(Op::SelectTyped(FuncRef)).op(Op::RefIsNull);
    });
    m.export_func("sel_i32", sel_i32)
        .export_func("sel_f64", sel_f64)
        .export_func("sel_i64", sel_i64)
        .export_func("sel_ref", sel_ref);
    let inst = instantiate(&m);
    assert_eq!(call_i32(&inst, "sel_i32", &[v32(1), v32(2), v32(1)]), 1);
    assert_eq!(call_i32(&inst, "sel_i32", &[v32(1), v32(2), v32(0)]), 2);
    assert_eq!(call_i32(&inst, "sel_i32", &[v32(1), v32(2), v32(-1)]), 1);
    let f64_sel = |c: i32| match call(&inst, "sel_f64", &[WasmVal::F64(-0.0), WasmVal::F64(0.0), v32(c)]).as_deref() {
        Ok([WasmVal::F64(v)]) => v.to_bits(),
        other => panic!("sel_f64 returned {other:?}"),
    };
    assert_eq!(f64_sel(1), (-0.0_f64).to_bits());
    assert_eq!(f64_sel(0), 0.0_f64.to_bits());
    assert_eq!(call(&inst, "sel_i64", &[v64(i64::MIN), v64(7), v32(0)]), Ok(vec![v64(7)]));
    assert_eq!(call(&inst, "sel_i64", &[v64(i64::MIN), v64(7), v32(9)]), Ok(vec![v64(i64::MIN)]));
    assert_eq!(call_i32(&inst, "sel_ref", &[v32(1)]), 0);
    assert_eq!(call_i32(&inst, "sel_ref", &[v32(0)]), 1);
}

// ─────────────────────────────────────────────────────────────────────────────
// Globals and start
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn globals_shared_imports_and_start_function() {
    let mut m = ModuleBuilder::new();
    let shared = m.import_global("env", "shared", I32, true);
    let imm = m.global(I32, false, InitExpr::I32Const(42));
    let mutable = m.global(I64, true, InitExpr::I64Const(7));
    let float = m.global(F64, true, InitExpr::F64Const(1.5_f64.to_bits()));
    m.memory(1, None);
    let start = m.func(&[], &[], |f| {
        f.i64_const(99).global_set(mutable);
        f.i32_const(16).i32_const(0xABCD).op(Op::I32Store(mem_arg(0)));
    });
    m.start(start);
    let get_imm = m.func(&[], &[I32], |f| {
        f.global_get(imm);
    });
    let get_mut = m.func(&[], &[I64], |f| {
        f.global_get(mutable);
    });
    let set_mut = m.func(&[I64], &[], |f| {
        f.local_get(0).global_set(mutable);
    });
    let get_shared = m.func(&[], &[I32], |f| {
        f.global_get(shared);
    });
    let set_shared = m.func(&[I32], &[], |f| {
        f.local_get(0).global_set(shared);
    });
    let bump = m.func(&[], &[F64], |f| {
        f.global_get(float).f64_const(1.0).op(Op::F64Add).global_set(float);
        f.global_get(float);
    });
    m.export_global("imm", imm)
        .export_global("mut", mutable)
        .export_global("shared", shared)
        .export_func("get_imm", get_imm)
        .export_func("get_mut", get_mut)
        .export_func("set_mut", set_mut)
        .export_func("get_shared", get_shared)
        .export_func("set_shared", set_shared)
        .export_func("bump", bump);

    let cell = Global::new(
        GlobalType {
            val_type: I32,
            mutable: true,
        },
        v32(5),
    )
    .expect("global");
    let mut imports = Imports::new();
    imports.define("env", "shared", ExternVal::Global(cell.clone()));
    let module = compile(&m);
    let one = Instance::new(&module, &imports).expect("first instance");
    let two = Instance::new(&module, &imports).expect("second instance");

    // The start function ran for each instance.
    for inst in [&one, &two] {
        assert_eq!(call(inst, "get_mut", &[]), Ok(vec![v64(99)]));
        assert_eq!(inst.global_get("mut").expect("mut"), v64(99));
        let memory = inst.default_memory().expect("memory");
        assert_eq!(memory.borrow().read_u32(16).expect("in bounds"), 0xABCD);
    }

    assert_eq!(call_i32(&one, "get_imm", &[]), 42);
    assert_eq!(one.global_get("imm").expect("imm"), v32(42));
    assert!(one.global_set("imm", v32(1)).is_err(), "immutable global");
    assert!(one.global_set("mut", v32(1)).is_err(), "wrong type");
    one.global_set("mut", v64(-5)).expect("mutable global");
    assert_eq!(call(&one, "get_mut", &[]), Ok(vec![v64(-5)]));
    call(&one, "set_mut", &[v64(123)]).unwrap();
    assert_eq!(one.global_get("mut").expect("mut"), v64(123));
    assert_eq!(call(&two, "get_mut", &[]), Ok(vec![v64(99)]), "instances own their globals");

    assert_eq!(call(&one, "bump", &[]), Ok(vec![WasmVal::F64(2.5)]));
    assert_eq!(call(&one, "bump", &[]), Ok(vec![WasmVal::F64(3.5)]));

    // The imported global is one cell shared by the host and both instances.
    assert_eq!(call_i32(&two, "get_shared", &[]), 5);
    call(&one, "set_shared", &[v32(9)]).unwrap();
    assert_eq!(call_i32(&two, "get_shared", &[]), 9);
    assert_eq!(cell.get(), v32(9));
    cell.set(v32(11)).expect("host set");
    assert_eq!(call_i32(&one, "get_shared", &[]), 11);
    assert_eq!(two.global_get("shared").expect("shared"), v32(11));
    two.global_set("shared", v32(12)).expect("set through export");
    assert_eq!(cell.get(), v32(12));
}

#[test]
fn trapping_start_function_fails_instantiation() {
    let mut m = ModuleBuilder::new();
    let start = m.func(&[], &[], |f| {
        f.op(Op::Unreachable);
    });
    m.start(start);
    assert_eq!(instantiate_trap(&m, &Imports::new()), TrapCode::Unreachable);

    let mut div = ModuleBuilder::new();
    let start = div.func(&[], &[], |f| {
        f.i32_const(1).i32_const(0).op(Op::I32DivU).op(Op::Drop);
    });
    div.start(start);
    assert_eq!(instantiate_trap(&div, &Imports::new()), TrapCode::IntDivideByZero);
}

// ─────────────────────────────────────────────────────────────────────────────
// Host callbacks and re-entrancy
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn host_callbacks_memory_access_and_reentrancy() {
    let mut m = ModuleBuilder::new();
    let host_add = m.import_func("env", "host_add", &[I32, I32], &[I32]);
    let host_mem = m.import_func("env", "host_mem", &[I32], &[]);
    let reenter = m.import_func("env", "reenter", &[I32], &[I32]);
    let guarded_div = m.import_func("env", "guarded_div", &[I32, I32], &[I32]);
    let fail = m.import_func("env", "fail", &[], &[]);
    let many_results = m.import_func("env", "many_results", &[I32], &[I32, I64, F64]);
    let mem = m.memory(1, None);
    m.export_memory("memory", mem);

    let call_add = m.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).call(host_add);
    });
    let mem_roundtrip = m.func(&[I32], &[I32], |f| {
        f.i32_const(64).local_get(0).op(Op::I32Store(mem_arg(0)));
        f.i32_const(64).call(host_mem);
        f.i32_const(68).op(Op::I32Load(mem_arg(0)));
    });
    let square = m.func(&[I32], &[I32], |f| {
        f.local_get(0).local_get(0).op(Op::I32Mul);
    });
    let via_host = m.func(&[I32], &[I32], |f| {
        f.local_get(0).call(reenter).i32_const(1000).op(Op::I32Add);
    });
    let div = m.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).op(Op::I32DivS);
    });
    let outer = m.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).call(guarded_div).i32_const(10).op(Op::I32Add);
    });
    let call_fail = m.func(&[], &[], |f| {
        f.call(fail);
    });
    let sum_many = m.func(&[I32], &[F64], |f| {
        let i = f.local(I64);
        let d = f.local(F64);
        f.local_get(0).call(many_results);
        f.local_set(d).local_set(i);
        f.op(Op::F64ConvertI32S);
        f.local_get(i).op(Op::F64ConvertI64S).op(Op::F64Add);
        f.local_get(d).op(Op::F64Add);
    });
    m.export_func("call_add", call_add)
        .export_func("mem_roundtrip", mem_roundtrip)
        .export_func("square", square)
        .export_func("via_host", via_host)
        .export_func("div", div)
        .export_func("outer", outer)
        .export_func("call_fail", call_fail)
        .export_func("sum_many", sum_many);

    let slot: Rc<RefCell<Option<Instance>>> = Rc::default();
    let caught = Rc::new(Cell::new(0_u32));
    let mut imports = Imports::new();
    let bin = FuncType::new(&[I32, I32], &[I32]);
    imports.define_func(
        "env",
        "host_add",
        bin.clone(),
        host(|_, args, results| {
            results[0] = v32(arg_i32(args, 0)?.wrapping_add(arg_i32(args, 1)?));
            Ok(())
        }),
    );
    imports.define_func(
        "env",
        "host_mem",
        FuncType::new(&[I32], &[]),
        host(|caller, args, _| {
            let ptr = arg_i32(args, 0)? as usize;
            let memory = caller.memory_mut().ok_or(HostTrap::HostError)?;
            let value = memory.read_u32(ptr)?;
            memory.write_u32(ptr + 4, value.wrapping_mul(2))?;
            Ok(())
        }),
    );
    let reenter_slot = Rc::clone(&slot);
    imports.define_func(
        "env",
        "reenter",
        FuncType::new(&[I32], &[I32]),
        host(move |_, args, results| {
            let inst = reenter_slot.borrow().clone().ok_or(HostTrap::HostError)?;
            let squared = inst.call("square", &[v32(arg_i32(args, 0)?)]).map_err(|_| HostTrap::HostError)?;
            let WasmVal::I32(squared) = squared[0] else {
                return Err(HostTrap::HostError);
            };
            results[0] = v32(squared + 1);
            Ok(())
        }),
    );
    let div_slot = Rc::clone(&slot);
    let div_caught = Rc::clone(&caught);
    imports.define_func(
        "env",
        "guarded_div",
        bin,
        host(move |_, args, results| {
            let inst = div_slot.borrow().clone().ok_or(HostTrap::HostError)?;
            results[0] = match inst.call("div", &[v32(arg_i32(args, 0)?), v32(arg_i32(args, 1)?)]) {
                Ok(values) => values[0],
                Err(WasmError::Trap(trap)) if trap.code == TrapCode::IntDivideByZero => {
                    div_caught.set(div_caught.get() + 1);
                    v32(-1)
                }
                Err(_) => return Err(HostTrap::HostError),
            };
            Ok(())
        }),
    );
    imports.define_func("env", "fail", FuncType::new(&[], &[]), host(|_, _, _| Err(HostTrap::HostError)));
    imports.define_func(
        "env",
        "many_results",
        FuncType::new(&[I32], &[I32, I64, F64]),
        host(|_, args, results| {
            let x = arg_i32(args, 0)?;
            results[0] = v32(x);
            results[1] = v64(i64::from(x) * 1_000_000_000_000);
            results[2] = WasmVal::F64(0.5);
            Ok(())
        }),
    );

    let inst = instantiate_with(&m, &imports);
    *slot.borrow_mut() = Some(inst.clone());

    assert_eq!(call_i32(&inst, "call_add", &[v32(2), v32(3)]), 5);
    assert_eq!(
        inst.call_func_idx(host_add, &[v32(20), v32(22)], ptr::null_mut()).expect("direct host call"),
        vec![v32(42)]
    );

    // The host reads and writes linear memory.
    assert_eq!(call_i32(&inst, "mem_roundtrip", &[v32(21)]), 42);
    let memory = inst.default_memory().expect("memory");
    assert_eq!(memory.borrow().read_u32(68).expect("in bounds"), 42);

    // WASM -> host -> WASM -> back.
    assert_eq!(call_i32(&inst, "via_host", &[v32(7)]), 1050);

    // The inner WASM call traps, the host catches it, the outer WASM call finishes.
    assert_eq!(call_i32(&inst, "outer", &[v32(10), v32(2)]), 15);
    assert_eq!(call_i32(&inst, "outer", &[v32(1), v32(0)]), 9);
    assert_eq!(caught.get(), 1);
    assert_eq!(call_i32(&inst, "outer", &[v32(9), v32(3)]), 13);
    assert_eq!(trap(&inst, "div", &[v32(1), v32(0)]), TrapCode::IntDivideByZero);
    assert_eq!(call_i32(&inst, "via_host", &[v32(3)]), 1010);

    // A failing host function traps the calling WASM.
    assert_eq!(trap(&inst, "call_fail", &[]), TrapCode::HostError);
    assert_eq!(call_i32(&inst, "call_add", &[v32(-1), v32(1)]), 0);

    // Multi-value results from the host.
    assert_eq!(call(&inst, "sum_many", &[v32(2)]), Ok(vec![WasmVal::F64(2_000_000_000_002.5)]));

    // Break the instance -> import -> callback -> instance cycle.
    *slot.borrow_mut() = None;
}

// ─────────────────────────────────────────────────────────────────────────────
// WASI
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn wasi_preview1_program_end_to_end() {
    const WASI: &str = "wasi_snapshot_preview1";
    let mut m = ModuleBuilder::new();
    let args_sizes_get = m.import_func(WASI, "args_sizes_get", &[I32, I32], &[I32]);
    let args_get = m.import_func(WASI, "args_get", &[I32, I32], &[I32]);
    let environ_sizes_get = m.import_func(WASI, "environ_sizes_get", &[I32, I32], &[I32]);
    let clock_time_get = m.import_func(WASI, "clock_time_get", &[I32, I64, I32], &[I32]);
    let fd_write = m.import_func(WASI, "fd_write", &[I32, I32, I32, I32], &[I32]);
    let proc_exit = m.import_func(WASI, "proc_exit", &[I32], &[]);
    let mem = m.memory(1, None);
    m.export_memory("memory", mem);
    m.active_data(0, 64, b"hello from wasi\n");
    m.active_data(0, 32, &[64, 0, 0, 0, 16, 0, 0, 0]);

    // Every errno-returning call must succeed, else `unreachable`.
    let check = |f: &mut FuncBuilder| {
        f.if_(BlockType::Empty).op(Op::Unreachable).end();
    };
    let start = m.func(&[], &[], |f| {
        f.i32_const(0).i32_const(4).call(args_sizes_get);
        check(f);
        f.i32_const(256).i32_const(512).call(args_get);
        check(f);
        f.i32_const(8).i32_const(12).call(environ_sizes_get);
        check(f);
        f.i32_const(1).i64_const(1000).i32_const(16).call(clock_time_get);
        check(f);
        f.i32_const(1).i32_const(32).i32_const(1).i32_const(48).call(fd_write);
        check(f);
        f.i32_const(42).call(proc_exit);
        f.op(Op::Unreachable);
    });
    m.export_func("_start", start);

    let (ctx, stdout, stderr) = WasiCtx::captured();
    let ctx = ctx
        .with_args(vec!["prog".to_owned(), "a".to_owned(), "bc".to_owned()])
        .with_env(vec![("K".to_owned(), "V".to_owned())]);
    let mut imports = Imports::new();
    imports.define_wasi(&ctx);
    let inst = instantiate_with(&m, &imports);

    match inst.call("_start", &[]) {
        Err(WasmError::Trap(trap)) => {
            assert_eq!(trap.code, TrapCode::ProcExit);
            assert_eq!(trap.detail, 42);
            assert_eq!(trap.exit_code(), Some(42));
        }
        Err(other) => panic!("_start failed without proc_exit: {other}"),
        Ok(results) => panic!("_start returned {results:?} instead of exiting"),
    }
    assert_eq!(stdout.borrow().as_slice(), b"hello from wasi\n");
    assert!(stderr.borrow().is_empty());

    let memory = inst.default_memory().expect("memory");
    let memory = memory.borrow();
    let u32_at = |offset: usize| memory.read_u32(offset).expect("in bounds");
    assert_eq!(u32_at(0), 3, "argc");
    assert_eq!(u32_at(4), 10, "argv buffer size");
    assert_eq!([u32_at(256), u32_at(260), u32_at(264)], [512, 517, 519]);
    assert_eq!(memory.read(512, 10).expect("in bounds"), b"prog\0a\0bc\0");
    assert_eq!(u32_at(8), 1, "environ count");
    assert_eq!(u32_at(12), 4, "environ buffer size");
    let clock = memory.read(16, 8).expect("in bounds");
    assert_ne!(u64::from_le_bytes(clock.try_into().expect("8 bytes")), 0, "clock_time_get wrote a time");
    assert_eq!(u32_at(48), 16, "fd_write reported every byte");
}
