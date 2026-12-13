//! Identical scalar IR, spill pressure and controlled poll checks on each native ISA.
use super::*;
#[cfg(target_arch = "aarch64")]
use jit::asm::arm64 as native;
#[cfg(target_arch = "x86_64")]
use jit::asm::x64 as native;

/// Builds a canonical `S=1` post-test `a[i] = a[i] + k` IR trace with `extra_gprs` live `i64`
/// invariants and `extra_fprs` live `flt` invariants held in `POLL`'s snapshot to test register
/// pressure boundaries and controlled poll resumption.
fn vector_add_trace(header: u32, exit_pc: u32, extra_gprs: usize, extra_fprs: usize) -> String {
    let total_slots = 4 + extra_gprs + extra_fprs;
    let mut out = String::new();
    let _ = writeln!(out, "trace 1 start {header}");
    out.push_str("k K001 none KPRI\n");
    out.push_str("k K002 false KPRI\n");
    out.push_str("k K003 true KPRI\n");
    out.push_str("k K004 i64 KI64 1\n");
    out.push_str("0000 ptr BASE #0 #0\n");
    out.push_str("0001 ptr TH\n");
    let _ = writeln!(
        out,
        "snap 0 ins 0002 pc {header} top {total_slots} depth 0 flags 0 count 0 mcofs 0 [ ]"
    );
    out.push_str("0002 > obj SLOAD #0 #0x21\n");
    out.push_str("0003 > int SLOAD #1 #0x21\n");
    out.push_str("0004 i64 CONV 0003 int.i64\n");
    out.push_str("0005 > int SLOAD #2 #0x21\n");
    out.push_str("0006 + i64 CONV 0005 int.i64\n");
    out.push_str("0007 > flt SLOAD #3 #0x21\n");
    out.push_str("0008 ptr FLOAD 0002 jsta.cell\n");
    out.push_str("0009 i64 FLOAD 0002 jsta.byte_offset\n");
    out.push_str("0010 ptr FLOAD 0008 backing.data\n");
    out.push_str("0011 ptr ADD 0010 0009\n");

    let mut next = 12_u32;
    let mut poll_extras = String::new();
    for g in 0..extra_gprs {
        let slot = 4 + g;
        let _ = writeln!(out, "{next:04} > int SLOAD #{slot} #0x21");
        let _ = write!(poll_extras, " {slot}:{next:04}");
        next += 1;
    }
    for f in 0..extra_fprs {
        let slot = 4 + extra_gprs + f;
        let _ = writeln!(out, "{next:04} > flt SLOAD #{slot} #0x21");
        let _ = write!(poll_extras, " {slot}:{next:04}");
        next += 1;
    }

    let lp = next;
    let _ = writeln!(
        out,
        "snap 1 ins {lp:04} pc {header} top {total_slots} depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]"
    );
    let _ = writeln!(out, "{lp:04} > nil LOOP");
    next += 1;
    let aref = next;
    let _ = writeln!(out, "{aref:04} ptr AREF 0011 0006");
    next += 1;
    let xload = next;
    let _ = writeln!(out, "{xload:04} flt XLOAD {aref:04} #0x3");
    next += 1;
    let fadd = next;
    let _ = writeln!(out, "{fadd:04} flt ADD {xload:04} 0007");
    next += 1;
    let _ = writeln!(out, "{next:04} nil XSTORE {aref:04} {fadd:04}");
    next += 1;
    let adv = next;
    let _ = writeln!(out, "{adv:04} + i64 ADD 0006 K004");
    next += 1;
    let _ = writeln!(
        out,
        "snap 2 ins {next:04} pc {exit_pc} top {total_slots} depth 0 flags 16 count 0 mcofs 0 [ 2:{adv:04} ]"
    );
    let _ = writeln!(out, "{next:04} > nil LT {adv:04} 0004");
    next += 1;
    let _ = writeln!(
        out,
        "snap 3 ins {next:04} pc {header} top {total_slots} depth 0 flags 0 count 0 mcofs 0 [ 2:{adv:04}{poll_extras} ]"
    );
    let _ = writeln!(out, "{next:04} > nil POLL");
    next += 1;
    let _ = writeln!(out, "{next:04} i64 PHI 0006 {adv:04}");
    out
}

/// Stand-in memory matching the exact `Field::JsTa*` and `BackingCell` byte offsets for
/// direct native execution tests.
#[repr(C, align(8))]
struct FakeBackingCell {
    bytes: [u8; 64],
}

#[repr(C, align(8))]
struct FakeTypedArray {
    bytes: [u8; 96],
}

impl FakeTypedArray {
    fn new(
        cell: &mut FakeBackingCell,
        data: *mut f64,
        byte_offset: usize,
        len: usize,
        total_bytes: usize,
    ) -> Self {
        use jit::ir::Field;
        use vm::js_runtime::buffers::BackingCell;
        let write_u64 = |buf: &mut [u8], off: usize, v: u64| {
            buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
        };
        cell.bytes.fill(0);
        write_u64(
            &mut cell.bytes,
            Field::BackingData.offset() as usize,
            data as u64,
        );
        write_u64(
            &mut cell.bytes,
            Field::BackingByteLen.offset() as usize,
            total_bytes as u64,
        );
        cell.bytes[BackingCell::STATE_OFFSET] = BackingCell::PRIVATE_STATE;
        write_u64(&mut cell.bytes, BackingCell::EXPORT_COUNT_OFFSET, 0);

        let mut view = Self { bytes: [0; 96] };
        write_u64(
            &mut view.bytes,
            Field::JsTaCell.offset() as usize,
            (cell as *mut FakeBackingCell) as u64,
        );
        write_u64(
            &mut view.bytes,
            Field::JsTaByteOffset.offset() as usize,
            byte_offset as u64,
        );
        write_u64(
            &mut view.bytes,
            Field::JsTaLength.offset() as usize,
            len as u64,
        );
        write_u64(
            &mut view.bytes,
            Field::JsTaByteEnd.offset() as usize,
            (byte_offset + len * 8) as u64,
        );
        view.bytes[Field::JsTaFlags.offset() as usize] = 0;
        view
    }
}

#[test]
fn vector_map_respects_register_pressure_and_falls_back_cleanly() {
    use jit::asm::{VectorReject, VectorStatus};

    #[cfg(target_arch = "aarch64")]
    let (gprs, fprs) = (17, 28);
    #[cfg(target_arch = "x86_64")]
    let (gprs, fprs) = (7, 11);
    for (extra_gprs, extra_fprs, expect_vec) in [
        (0, 0, true), (gprs, 0, true), (gprs + 1, 0, false),
        (0, fprs, true), (0, fprs + 1, false),
    ] {
        let text = vector_add_trace(4, 16, extra_gprs, extra_fprs);
        let mut ir = jit::ir::parse::parse(&text).expect("parses");
        let mut buffer = vec![0_u8; 1 << 15];
        let origin = buffer.as_ptr() as u64;
        let input = Input {
            calls: &[],
            code_addr: 0x1000,
            parent: None,
            link: None,
            rebase: false,
            job_end: false,
            uprec: None,
            downrec: None,
            alloc: None,
            room_check: None,
            marks: true,
            samples: 0,
            vector_header: Some(4),
        };
        let (assembled, exit_stubs) = native::assemble_into(&mut ir, &mut buffer, origin, 1, input)
            .expect("assembles without error under pressure");
        let marks = assembled.marks.expect("marks");
        let (_, status) = marks.vector.expect("vector status recorded");
        let code = &buffer[assembled.code_start..assembled.code_start + exit_stubs];
        let mut has_vec_insn = false;
        let mut pos = 0;
        while pos < code.len() {
            let dec = isa::decode(&code[pos..], origin + (assembled.code_start + pos) as u64);
            pos += dec.len;
            if dec.text.starts_with("ldr q") || dec.text.starts_with("str q")
                || dec.text.contains(".2d") || dec.text.starts_with("movupd ")
                || dec.text.starts_with("addpd ")
            {
                has_vec_insn = true;
            }
        }
        if expect_vec {
            assert!(
                matches!(status, VectorStatus::Emitted { .. }),
                "expected Emitted for ({extra_gprs}, {extra_fprs}), got {status:?}"
            );
            assert!(
                has_vec_insn,
                "expected packed instructions for ({extra_gprs}, {extra_fprs})"
            );
        } else {
            assert_eq!(
                status,
                VectorStatus::Rejected(VectorReject::Pressure),
                "expected Pressure for ({extra_gprs}, {extra_fprs})"
            );
            assert!(
                !has_vec_insn,
                "unexpected packed instructions after Pressure decline for ({extra_gprs}, {extra_fprs})"
            );
        }
    }
}

#[test]
fn vector_map_pending_poll_and_controlled_mid_chunk_poll_resume_precisely() {
    use jit::asm::VectorStatus;
    use jit::ir::Field;

    const EXIT_PC: u32 = 16;
    const N: usize = 24;

    #[cfg(target_arch = "aarch64")]
    let (mut fixture, code) = {
        let mut fixture = Fixture::new(config(Driver::Threaded));
        let code = fixture.code("g");
        (fixture, code)
    };
    #[cfg(target_arch = "x86_64")]
    let (mut fixture, code) = {
        let fixture = Machine::new();
        let code = fixture.code;
        (fixture, code)
    };
    let header = code.loops()[0];
    let code_addr = code.at(0).addr() as u64;
    let text = vector_add_trace(header, EXIT_PC, 0, 0);
    let ir = jit::ir::parse::parse(&text).expect("parses");

    let poll_countdown = core::sync::atomic::AtomicI64::new(1000);
    let counter_addr = poll_countdown.as_ptr() as u64;

    let spec = TraceSpec {
        code,
        anchor: header,
        kind: AnchorKind::Loop,
    };
    let trace_id = fixture
        .engine()
        .install_trace(spec, &mut |reservation, id| {
            let mut ir = ir.clone();
            let origin = reservation.lo() as u64;
            let input = Input {
                calls: jit::helpers::table(),
                code_addr,
                parent: None,
                link: None,
                rebase: false,
                job_end: false,
                uprec: None,
                downrec: None,
                alloc: None,
                room_check: None,
                marks: true,
                samples: 0,
                vector_header: Some(header),
            };
            let (assembled, stubs) =
                native::assemble_into(&mut ir, reservation.buffer(), origin, id, input)
                    .map_err(|error: AsmError| Abort(error.reason()))?;
            let marks = assembled.marks.expect("marks");
            let (adv_ref, status) = marks.vector.expect("vector status");
            assert!(matches!(
                status,
                VectorStatus::Emitted {
                    scalar_strip: 1,
                    op_count: 1,
                    ..
                }
            ));

            // Locate the single backward branch inside `advance`'s code region.
            let idx = marks.ins.iter().position(|&(r, _)| r == adv_ref).unwrap();
            let adv_start = marks.ins[idx].1;
            let adv_end = if idx == 0 {
                marks.tail
            } else {
                marks.ins[idx - 1].1
            };
            let mut back_pos = None;
            let mut again_pos = None;
            let buf = reservation.buffer();
            let mut pos = adv_start;
            while pos < adv_end {
                let dec = isa::decode(&buf[pos..adv_end], origin + pos as u64);
                assert!(!dec.text.starts_with(".byte") && !dec.text.starts_with(".word"));
                if let Some(target) = dec.target {
                    let to = (target - origin) as usize;
                    if to < pos {
                        assert!(back_pos.replace(pos).is_none(), "one internal backedge");
                        assert!(to > adv_start);
                        again_pos = Some(to);
                    } else {
                        assert_eq!(to, adv_end, "bypass must reach the common continuation");
                    }
                }
                pos += dec.len;
            }
            let back_pos = back_pos.expect("vector backedge");
            let again_pos = again_pos.expect("vector again label");

            // Emit a test-only controlled poll trampoline immediately below `assembled.code_start`:
            // decrements `poll_countdown`; on 0 sets `th.poll = 1` before branching to `again:`.
            #[cfg(target_arch = "aarch64")]
            let tramp_start = {
                use isa::arm64::{self as enc, AddSub, Addr, Cond, Gpr, IntMem, Width};
                let mut tramp: Vec<u32> = Vec::new();
                let seq = enc::imm_sequence(Gpr::X16, counter_addr).unwrap();
                tramp.extend_from_slice(seq.words());
                tramp.push(enc::ldst(IntMem::LdrX, Gpr::X17, Addr::Scaled(Gpr::X16, 0)).unwrap());
                tramp.push(
                    enc::add_imm(AddSub::Subs, Width::X, Gpr::X17, Gpr::X17, 1, false).unwrap(),
                );
                tramp.push(enc::ldst(IntMem::StrX, Gpr::X17, Addr::Scaled(Gpr::X16, 0)).unwrap());
                tramp.push(enc::b_cond(Cond::Ne, 12).unwrap());
                // Set `Thread::POLL_ASYNC_EXC` (4) so `service_poll` raises the armed test
                // exception when present, or clears cleanly when none is armed.
                tramp.push(
                    enc::move_wide(
                        enc::MoveWide::Movz,
                        Width::W,
                        Gpr::X17,
                        abi::Thread::POLL_ASYNC_EXC as u16,
                        0,
                    )
                    .unwrap(),
                );
                tramp.push(
                    enc::ldst(
                        IntMem::Strh,
                        Gpr::X17,
                        Addr::Scaled(Gpr::X20, Field::ThPoll.offset() as i64),
                    )
                    .unwrap(),
                );
                let tramp_bytes = (tramp.len() + 1) * 4;
                let tramp_start = assembled.code_start - tramp_bytes;
                let b_again_pos = tramp_start + tramp.len() * 4;
                tramp.push(enc::b(again_pos as i64 - b_again_pos as i64).unwrap());
                for (i, word) in tramp.iter().enumerate() {
                    let at = tramp_start + i * 4;
                    buf[at..at + 4].copy_from_slice(&word.to_le_bytes());
                }
                let old_word = u32::from_le_bytes(buf[back_pos..back_pos + 4].try_into().unwrap());
                let new_word = enc::with_branch_offset(old_word, tramp_start as i64 - back_pos as i64)
                    .expect("trampoline in b.cond range");
                buf[back_pos..back_pos + 4].copy_from_slice(&new_word.to_le_bytes());
                tramp_start
            };
            #[cfg(target_arch = "x86_64")]
            let tramp_start = {
                use isa::x64::{Alu, Cond, Emitter, Gpr, Mem, Width};
                let mut e = Emitter::new(&mut buf[..assembled.code_start], origin);
                e.jmp(origin + again_pos as u64).unwrap();
                let skip = e.addr();
                e.alu_mi(Alu::Or, Width::W32, Mem::base(Gpr::R12, Field::ThPoll.offset() as i32),
                    abi::Thread::POLL_ASYNC_EXC as i32);
                e.jcc(Cond::Ne, skip).unwrap();
                e.alu_mi(Alu::Sub, Width::W64, Mem::base(Gpr::R11, 0), 1);
                e.mov_ri64(Gpr::R11, counter_addr);
                let start = e.pos();
                isa::x64::retarget(buf, origin, back_pos, origin + start as u64).unwrap();
                start
            };

            Ok(Placed {
                start: tramp_start,
                entry: assembled.start,
                exit_stubs: assembled.code_start + stubs - tramp_start,
                fast_exits: Default::default(),
                snapshots: assembled.snapshots,
                roots: assembled.roots,
                samples: Box::default(),
                fused: Box::default(),
            })
        })
        .expect("installs vector poll trace");

    let trace = fixture.engine().trace(trace_id).expect("installed");
    let th = fixture.interpreter.main_context_mut().thread_ptr();

    let mut backing = vec![0.0_f64; N + 2];
    let canary_lo = f64::from_bits(0xdead_beef_1234_5678);
    let canary_hi = f64::from_bits(0xfeed_face_8765_4321);
    let orig: Vec<f64> = (0..N).map(|i| (i as f64) * 1.5 - 3.25).collect();
    let reset = |backing: &mut [f64]| {
        backing[0] = canary_lo;
        backing[1..1 + N].copy_from_slice(&orig);
        backing[1 + N] = canary_hi;
    };

    let mut cell = FakeBackingCell { bytes: [0; 64] };
    let view = FakeTypedArray::new(&mut cell, backing.as_mut_ptr(), 8, N, (N + 2) * 8);
    let view_val = Value::from_bits(
        jit::ir::types::box_bits(
            jit::ir::IrType::OBJ,
            (&view as *const FakeTypedArray) as u64,
        )
        .unwrap(),
    );

    let run_once = |start_i: i64| -> (u64, i64) {
        unsafe {
            let base = (*th).stack_start.add(8);
            base.add(0).write(view_val);
            base.add(1).write(Value::int(N as i64).unwrap());
            base.add(2).write(Value::int(start_i).unwrap());
            base.add(3).write(Value::from_f64(1.0));
            let word = jit::entry::x2_jit_enter(th, base, trace.entry, core::ptr::null());
            (word, base.add(2).read().as_int())
        }
    };

    let exc = {
        let rt = &mut fixture.interpreter.main_context_mut().rt;
        let _ = rt.raise(objects::error::Exc::RuntimeError, "poll stop");
        rt.take_exception()
    };

    // Case 1: pending poll already set before entering vector loop (armed async exc stops
    // right at the POLL exit so we can inspect the exact interrupted state before resuming).
    reset(&mut backing);
    poll_countdown.store(1000, core::sync::atomic::Ordering::Relaxed);
    fixture
        .interpreter
        .main_context_mut()
        .request_async_exception(exc);
    let (word, resumed) = run_once(0);
    assert_eq!(word, vm::jit_api::EXIT_RAISE, "poll exit stops via async exception");
    assert_eq!(
        unsafe { (*th).pc },
        code.at(header),
        "poll exit resumes at loop header PC"
    );
    assert_eq!(
        resumed, 1,
        "poll before first vector chunk stops right after S=1 scalar strip"
    );
    assert_eq!(backing[0].to_bits(), canary_lo.to_bits());
    assert_eq!(backing[1].to_bits(), (orig[0] + 1.0).to_bits());
    for i in 1..N {
        assert_eq!(
            backing[1 + i].to_bits(),
            orig[i].to_bits(),
            "untouched suffix at {i}"
        );
    }
    assert_eq!(backing[1 + N].to_bits(), canary_hi.to_bits());
    let _ = fixture.interpreter.main_context_mut().rt.take_exception();
    unsafe {
        (*th).poll.store(0, core::sync::atomic::Ordering::Relaxed);
    }
    let (word, done_i) = run_once(resumed);
    assert_eq!(word, vm::jit_api::EXIT_CONTINUE);
    assert_eq!(done_i, N as i64);
    for i in 0..N {
        assert_eq!(
            backing[1 + i].to_bits(),
            (orig[i] + 1.0).to_bits(),
            "element {i} after resume"
        );
    }
    assert_eq!(backing[0].to_bits(), canary_lo.to_bits());
    assert_eq!(backing[1 + N].to_bits(), canary_hi.to_bits());

    // Case 2: controlled poll requested AFTER 2 committed vector chunks (1 + 2*4 = 9).
    // Arm the async exception, clear the poll bit until the trampoline fires after 2 chunks.
    reset(&mut backing);
    poll_countdown.store(2, core::sync::atomic::Ordering::Relaxed);
    fixture
        .interpreter
        .main_context_mut()
        .request_async_exception(exc);
    unsafe {
        (*th).poll.store(0, core::sync::atomic::Ordering::Relaxed);
    }
    let (word, resumed) = run_once(0);
    assert_eq!(word, vm::jit_api::EXIT_RAISE, "controlled mid-chunk poll stopped");
    assert_eq!(
        poll_countdown.load(core::sync::atomic::Ordering::Relaxed),
        0,
        "controlled poll fired after exactly 2 vector chunks"
    );
    assert_eq!(
        unsafe { (*th).pc },
        code.at(header),
        "mid-chunk poll exit resumes at loop header PC"
    );
    assert_eq!(
        resumed, 9,
        "controlled poll after 2 vector chunks must resume at i = 9"
    );
    assert_eq!(backing[0].to_bits(), canary_lo.to_bits());
    for i in 0..9 {
        assert_eq!(
            backing[1 + i].to_bits(),
            (orig[i] + 1.0).to_bits(),
            "committed prefix element {i}"
        );
    }
    for i in 9..N {
        assert_eq!(
            backing[1 + i].to_bits(),
            orig[i].to_bits(),
            "untouched suffix element {i}"
        );
    }
    assert_eq!(backing[1 + N].to_bits(), canary_hi.to_bits());

    // Clear exception and resume from i = 9: must finish [9..24) with zero duplicate writes.
    let _ = fixture.interpreter.main_context_mut().rt.take_exception();
    unsafe {
        (*th).poll.store(0, core::sync::atomic::Ordering::Relaxed);
    }
    poll_countdown.store(1000, core::sync::atomic::Ordering::Relaxed);
    let (word, done_i) = run_once(resumed);
    assert_eq!(word, vm::jit_api::EXIT_CONTINUE);
    assert_eq!(done_i, N as i64);
    for i in 0..N {
        assert_eq!(
            backing[1 + i].to_bits(),
            (orig[i] + 1.0).to_bits(),
            "non-idempotent transform applied once at {i}"
        );
    }
    assert_eq!(backing[0].to_bits(), canary_lo.to_bits());
    assert_eq!(backing[1 + N].to_bits(), canary_hi.to_bits());

    // Case 3: seamless native poll resumption (no async exception armed, poll fires after
    // 2 chunks, Engine::exit services poll and re-enters trace natively with zero duplicates).
    reset(&mut backing);
    poll_countdown.store(2, core::sync::atomic::Ordering::Relaxed);
    unsafe {
        (*th).poll.store(0, core::sync::atomic::Ordering::Relaxed);
    }
    let (word, done_i) = run_once(0);
    assert_eq!(word, vm::jit_api::EXIT_CONTINUE);
    assert!(
        poll_countdown.load(core::sync::atomic::Ordering::Relaxed) < 0,
        "controlled poll fired and resumed natively through subsequent vector chunks"
    );
    assert_eq!(done_i, N as i64);
    for i in 0..N {
        assert_eq!(
            backing[1 + i].to_bits(),
            (orig[i] + 1.0).to_bits(),
            "seamless poll resume applied non-idempotent transform once at {i}"
        );
    }
    assert_eq!(backing[0].to_bits(), canary_lo.to_bits());
    assert_eq!(backing[1 + N].to_bits(), canary_hi.to_bits());
}
