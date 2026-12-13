//! The `Jit` message of the crash's JIT record (`crash.proto`): the regions of machine code
//! the JIT made with their bytes and disassembly, its traces and their exits, the baseline
//! functions, the engine's options and counters, from a [`jit::crash::Snapshot`].

use jit::crash::{CodeInfo, Region, RegionKind, Snapshot};
use jit::engine::{Options, Stats};
use jit::trace::{ExitKind, Trace};
use vm::jit_api::AnchorKind;

use super::memory;
use super::proto::Writer;

/// Bytes of disassembly text the record holds at most: later regions get none.
const TEXT_BUDGET: usize = 16 << 20;

/// Writes the body of the `Jit` message describing `snapshot`.
pub fn encode(snapshot: &Snapshot, out: &mut Writer) {
    out.flag(1, snapshot.busy);
    out.message(2, |w| options(&snapshot.options, w));
    if let Some(stats) = &snapshot.stats {
        out.message(3, |w| counters(stats, w));
    }
    if let Some(recording) = &snapshot.recording {
        out.message(4, |w| {
            w.message(1, |w| code(&CodeInfo::of(recording.code), w));
            w.uint(2, u64::from(recording.pc));
        });
    }
    let mut budget = TEXT_BUDGET;
    let mut truncated = false;
    for region in &snapshot.regions {
        out.message(5, |w| code_region(region, &mut budget, &mut truncated, w));
    }
    for trace in &snapshot.traces {
        out.message(6, |w| trace_message(trace, w));
    }
    for region in &snapshot.regions {
        if let RegionKind::Baseline {
            code: function,
            entry,
            map,
            hot,
            retired,
            ..
        } = &region.kind
        {
            out.message(7, |w| {
                w.message(1, |w| code(&CodeInfo::of(*function), w));
                w.uint(2, *entry);
                w.uint(3, region.start);
                w.uint(4, region.len);
                w.packed(5, map.iter().map(|&offset| u64::from(offset)));
                w.flag(6, *retired);
                w.uint(7, *hot);
            });
        }
    }
    out.flag(8, truncated);
}

/// `JitOptions`.
fn options(options: &Options, w: &mut Writer) {
    w.flag(1, options.stress);
    w.uint(2, u64::from(options.dump()));
    w.uint(3, u64::from(options.hotexit()));
    w.uint(4, options.maxmcode() as u64);
    w.uint(5, options.seed);
    let knobs = options.knobs();
    for (set, name) in [
        (knobs.noside, "X2_JIT_NOSIDE"),
        (knobs.noentry, "X2_JIT_NOENTRY"),
        (knobs.nofast, "X2_JIT_NOFAST"),
        (knobs.noframeside, "X2_JIT_NOFRAMESIDE"),
        (knobs.nosunkside, "X2_JIT_NOSUNKSIDE"),
        (knobs.nonest, "X2_JIT_NONEST"),
        (knobs.noinline, "X2_JIT_NOINLINE"),
        (knobs.nosink, "X2_JIT_NOSINK"),
        (knobs.nopair, "X2_JIT_NOPAIR"),
        (!knobs.vec, "X2_JIT_VEC=0"),
        (knobs.noelide, "X2_JIT_NOELIDE"),
        (knobs.nostitch, "X2_JIT_NOSTITCH"),
        (knobs.nodirect, "X2_JIT_NODIRECT"),
        (knobs.noreclink, "X2_JIT_NORECLINK"),
        (knobs.nodeps, "X2_JIT_NODEPS"),
    ] {
        if set {
            w.string(6, name);
        }
    }
    for (value, name) in [
        (knobs.tracemax, "X2_JIT_TRACEMAX"),
        (knobs.skiptrace, "X2_JIT_SKIPTRACE"),
        (knobs.sidemax, "X2_JIT_SIDEMAX"),
        (knobs.fastmax, "X2_JIT_FASTMAX"),
        (knobs.ir_picos, "X2_JIT_IR_PICOS"),
        (knobs.callgmax, "X2_JIT_CALLGMAX"),
        (knobs.short_nanos, "X2_JIT_SHORT_NANOS"),
        (knobs.stress_seed, "X2_JIT_STRESS_SEED"),
        (knobs.trip_window, "X2_JIT_TRIP_WINDOW"),
    ] {
        if let Some(value) = value {
            w.string(6, &format!("{name}={value}"));
        }
    }
}

/// `JitStats`.
fn counters(stats: &Stats, w: &mut Writer) {
    let values = [
        stats.loop_trips,
        stats.entry_trips,
        stats.starts,
        stats.aborts,
        stats.blacklisted,
        stats.installed,
        stats.entries,
        stats.declined,
        stats.exits,
        stats.step_exits,
        stats.hot_exits,
        stats.retired,
        stats.side_starts,
        stats.flushes,
        stats.invalidated,
        stats.links_moved,
        stats.links_cut,
    ];
    for (field, value) in (1..).zip(values) {
        w.uint(field, value);
    }
}

/// `Code`.
fn code(info: &CodeInfo, w: &mut Writer) {
    w.uint(1, info.address);
    w.string(2, &info.qualname);
    w.string(3, &info.file);
    w.uint(4, u64::from(info.first_line));
    w.string(
        5,
        if info.javascript {
            "javascript"
        } else {
            "python"
        },
    );
}

/// `CodeRegion`: its bytes copied through [`memory::read`], its disassembly while `budget`
/// lasts (else `truncated` is set and later regions get none).
fn code_region(region: &Region, budget: &mut usize, truncated: &mut bool, w: &mut Writer) {
    w.uint(1, region.start);
    w.uint(2, region.len);
    w.string(3, &region.title);
    let (kind, trace, exit) = match &region.kind {
        RegionKind::Trace(trace) => (1, trace.id, 0),
        RegionKind::FastExit { trace, exit } => (2, trace.id, *exit),
        RegionKind::Baseline { .. } => (3, 0, 0),
        RegionKind::Runtime { .. } => (4, 0, 0),
    };
    w.uint(4, kind);
    w.uint(5, u64::from(trace));
    w.uint(6, u64::from(exit));
    let mut bytes = vec![0; usize::try_from(region.len).unwrap_or(0)];
    let copied = memory::read(region.start, &mut bytes);
    bytes.truncate(copied);
    w.bytes(7, &bytes);
    if *truncated {
        return;
    }
    let mut text = String::new();
    for line in region.lines_of(&bytes) {
        text.push_str(&line.text);
        text.push('\n');
    }
    if text.len() > *budget {
        *truncated = true;
        return;
    }
    *budget -= text.len();
    w.string(8, &text);
}

/// `Trace`.
fn trace_message(trace: &Trace, w: &mut Writer) {
    w.uint(1, u64::from(trace.id));
    let kind = match (trace.parent, trace.kind) {
        (Some(_), _) => 4,
        (None, AnchorKind::Loop) => 1,
        (None, AnchorKind::Entry) => 2,
        (None, AnchorKind::Stitch) => 3,
    };
    w.uint(2, kind);
    w.message(3, |w| code(&CodeInfo::of(trace.code), w));
    w.uint(4, u64::from(trace.anchor));
    w.uint(5, trace.entry.addr() as u64);
    w.uint(6, trace.start.addr() as u64);
    w.uint(7, trace.len as u64);
    w.uint(8, trace.exit_stubs as u64);
    if let Some(parent) = trace.parent {
        w.uint(9, u64::from(parent.trace));
        w.uint(10, u64::from(parent.exit));
    }
    w.uint(11, trace.entries.get());
    w.flag(12, trace.generation.retired.get());
    for (number, snapshot) in trace.snapshots.iter().enumerate() {
        w.message(13, |w| {
            w.uint(1, number as u64);
            w.uint(2, u64::from(snapshot.pc));
            let line = jit::crash::resume(trace, number).map_or(0, |(_, line)| line);
            w.uint(3, u64::from(line));
            let kind = match snapshot.kind {
                ExitKind::Guard => 1,
                ExitKind::LinkPoll => 2,
                ExitKind::Sync => 3,
                ExitKind::Raise => 4,
            };
            w.uint(4, kind);
            w.uint(
                5,
                trace
                    .exit_counts
                    .get(number)
                    .map_or(0, |count| u64::from(count.get())),
            );
            w.uint(
                6,
                trace
                    .linked
                    .get(number)
                    .map_or(0, |side| u64::from(side.get())),
            );
            for frame in &snapshot.frames {
                w.message(7, |w| {
                    if let Some(callee) = frame.function.code() {
                        w.message(1, |w| code(&CodeInfo::of(callee), w));
                    }
                    w.uint(2, u64::from(frame.ret_pc));
                    w.uint(3, u64::from(frame.base_slot));
                });
            }
        });
    }
    w.string(
        14,
        &jit::listing::trace_title(trace.id, trace.code, trace.kind, trace.anchor, trace.parent),
    );
}
