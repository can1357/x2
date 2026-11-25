"""Profile x2 on programs: a samply CPU profile, the JIT's listings and its event stream, and x2's
own VM stack profile for each program and implementation, and a short report of where the time went.

Usage: profile.py [NAME|PATH ...] [--lang py,js,ts] [--plb | --ben [--scale F]] [--impls oracle,x2]
                  [--x2 PATH] [--out DIR] [--what samply,asm,bc,ir,trace,cpu,steps] [--rate HZ]
                  [--iterations N] [--steps N] [--warmup S] [--top N] [--timeout S]

Programs are chosen as ``micro.py`` chooses them (snippet or kernel names, paths, ``--lang``,
``--plb``, ``--ben``), and each runs as a fresh process with its arguments, directory and environment. For
every x2 implementation in ``--impls`` (default ``oracle,x2``: x2's default tiers) the tool runs:

* ``samply record --save-only --unstable-presymbolicate -- x2 <impl flags> --jit-perf FILE ARGS``
  into ``<program>.<impl>.json.gz`` and its ``.json.syms.json`` symbol sidecar; the program's own
  output and samply's messages go to ``<program>.<impl>.out.txt``. ``--jit-perf`` names trace and
  baseline frames by their listing titles and maps their code to the notes of listing files
  (``/tmp/jit-<pid>.dump`` and ``/tmp/x2-jit-<pid>/``, kept for the assembly view and the report);
* ``x2 <impl flags> --jit-dump=asm,bc,ir,trace FILE ARGS`` once more, stdout (listings and the
  program's output) into ``<program>.<impl>.listing.txt`` and stderr (``[jit]`` events) into
  ``<program>.<impl>.trace.txt``. Trace numbers match the profile's frames: recording decisions
  are deterministic. Implementations without a JIT tier (``nojit``, ``match``, ``threaded``) skip
  this run;
* ``x2 <impl flags> --cpu-prof --cpu-prof-md FILE ARGS`` a third time, its files moved from the
  program's working directory to ``<program>.<impl>.cpuprofile`` (Chrome DevTools) and
  ``.cpu.md``. Its sampler reads the VM's stack at safepoints, which makes traces leave at their
  polls, so it neither shares the other runs nor sees inside native code;
* with ``--what=steps`` only (it is not in the default), ``lldb -b -o 'steps …' -- x2 <impl flags>
  [--jit-perf] FILE ARGS`` (the ``steps`` command of ``profile_lldb.py``): ``--warmup`` seconds
  (default 1) after its launch lldb interrupts the program and single-steps its first thread
  ``--steps`` instructions (default 4000, about 2 ms each), their addresses and what lldb knows of
  each instruction into ``<program>.<impl>.steps.json``. Where the samply run gives shares of time,
  this gives exact counts: the report finds the lap the instructions repeat with (an iteration of
  the hot loop), prints each function's instructions and calls per lap (an interpreter handler, a
  helper, a trace) and the lap's path through them, and writes the lap's instructions with their
  disassembly, source lines and, in JIT code, listing notes into ``.steps.txt``. The program must
  still run its hot loop when the warm-up ends.

The ``oracle`` implementation profiles the reference instead, CPython with ``-X perf`` or node with
``--perf-basic-prof``, so that their profiles name Python functions and JavaScript functions.

The report gives, per program and implementation, the CPU time each part of x2 took (JIT trace
code, baseline code, helpers called from JIT code, garbage collection, the ``--jit-perf`` hooks
themselves, the JIT compiler, the frontend, the interpreter), the hottest frames by self CPU time,
the hottest JIT frames with, under each, its hottest instructions (the IR instruction or, in
baseline code, the bytecode instruction its listing notes there, the source line, and the native
code it calls: a sample below a JIT frame goes to the call instruction of its return address), the
native code JIT code calls with its busiest call sites, the hottest functions of x2's binary by
self time with their hottest instructions (offset, disassembly, source line and inlined function,
which lldb reads when it is installed), the program's hottest functions by ``--cpu-prof`` self time with the lines sampled in them, the JIT's events (recordings, installs,
aborts and fall backs by reason, retirements, flushes, the busiest exits with the pc, bytecode
instruction and source line each resumes at), the artifacts and the ``samply load`` command that
opens the profile.
``--what`` limits the runs to the listed outputs. Files go to ``--out`` (default
``target/profile/<time>/``). On macOS, samply records the commands it launches without setup
(``samply setup`` only matters for attaching with ``--pid``).
"""

import argparse
import bisect
import functools
import gzip
import itertools
import json
import math
import operator
import os
import re
import shlex
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path
from typing import NamedTuple

import bench
import micro
import micro_plb
import oracle
from micro_worker import RUNTIMES, Program, reference

WHAT = ("samply", "asm", "bc", "ir", "trace", "cpu", "steps")
# Single-stepping needs lldb and a program that outlasts its warm-up: only on request.
DEFAULT_WHAT = WHAT[:-1]
LLDB_COMMANDS = Path(__file__).with_name("profile_lldb.py")
DUMPS = ("asm", "bc", "ir", "trace")
# How the reference interpreters describe their own JIT or trampoline frames to samply.
REFERENCE_FLAGS = {"cpython": ["-X", "perf"], "node": ["--perf-basic-prof"]}
# Where a sample's CPU time went, in report order. A sample in JIT code is trace or baseline code;
# below a JIT frame it is a helper unless it collects garbage, runs the profiler hooks or compiles;
# elsewhere the crates on its stack decide.
BUCKETS = ("trace code", "baseline code", "jit code", "helpers", "gc", "profiler hooks", "jit compiler",
           "frontend", "interpreter", "other")
X2_CRATES = frozenset({"abi", "builtins", "capi", "compiler", "frontend", "gc", "isa", "jit", "x2",
                        "objects", "ts", "unicode", "vm", "wasm"})
FRONTEND_CRATES = frozenset({"compiler", "frontend", "ts"})
COMPILER_PREFIXES = ("isa::", "jit::record", "jit::opt", "jit::ir", "jit::asm", "jit::compile",
                     "jit::target", "jit::mcode", "jit::baseline::plan", "jit::baseline::arm64",
                     "jit::baseline::x64")
# What `--jit-perf` itself costs, inside the compiler: building each listing, writing it and the
# jitdump records, the marker spans. Without the profiler none of it runs.
HOOK_PREFIXES = ("jit::perf", "jit::listing")
# Categories of frames samply names from what an interpreter's JIT or trampolines describe.
CODE_FRAMES = frozenset({"JIT", "Python"})
# Bits of the per-stack summaries below.
GC, COMPILER, FRONTEND, X2, HOOKS = 1, 2, 4, 8, 16
NUMBER = re.compile(r"\d+")
# Hottest instructions shown under each JIT frame, and call sites under each helper; functions of
# x2's binary shown, and hottest instructions under each.
SPOTS, SITES = 4, 3
NATIVE, HOT = 6, 6
# A lap is a period at least this share of the stepped instructions repeat with.
LAP_MATCH = 0.75
# The longest lap path printed, in functions.
PATH = 40
# Where build caches and toolchains put the sources lldb names: the workspace's crates, the
# standard library, crates.io.
SOURCE_ROOT = re.compile(r"^.*?/(?=crates/)|^/rustc/[0-9a-f]+/|^.*/registry/src/[^/]+/")
PLAIN_PATH = re.compile(r"\w+(?:::\w+)+")
# The `--jit-perf` jitdump file samply names a library after; its record ids.
JITDUMP = re.compile(r"/jit-\d+\.dump$")
CODE_LOAD, DEBUG_INFO = 0, 2
# Notes of a JIT listing (crates/jit/src/listing.rs): a source line, a bytecode instruction, an exit.
SOURCE_NOTE = re.compile(r";; (\S+:\d+)  ")
BYTECODE_NOTE = re.compile(r";; +(\d+) +\d+  (\S.*)$")
EXIT_NOTE = re.compile(r";; exit (\d+): pc (\d+)$")
TRACE_TITLE = re.compile(r"=== trace (\d+) ")
TITLE_PLACE = re.compile(r" \([^()]*:\d+\)")
# What `--cpu-prof --cpu-prof-md` prints on exit for each file it wrote into the working directory.
CPU_WROTE = re.compile(r"x2: wrote (CPU\.\S+\.(cpuprofile|md))$")


def samply_binary() -> str:
    """samply from PATH or cargo's bin directory; dies with the install command when missing."""
    found = shutil.which("samply") or shutil.which("samply", path=str(Path.home() / ".cargo" / "bin"))
    if found is None:
        oracle.die("samply is not installed; install it with `cargo install --locked samply`")
    return found


def short(text: str) -> str:
    """``text`` with the PLB cache shortened to ``plb/`` and the repository root's absolute path removed."""
    return text.replace(f"{micro_plb.CACHE}/", "plb/").replace(f"{oracle.ROOT}/", "")


def source_path(path: str) -> str:
    """A source path lldb names, from the workspace (``crates/vm/src/ops/js.rs:110``), the standard
    library (``library/core/…``) or the crate (``hashbrown-0.15.2/src/…``) on."""
    return SOURCE_ROOT.sub("", short(path), count=1)


def lldb_batch(lldb: str, command: str) -> list[str]:
    """lldb running ``command`` of ``profile_lldb.py`` on the target the arguments after it name."""
    return [lldb, "-b", "-o", f"command script import {shlex.quote(str(LLDB_COMMANDS))}", "-o", command, "--"]


@dataclass
class Run:
    """One program under one implementation: the files it wrote and what failed."""

    program: Program
    impl: bench.Impl
    stem: Path
    problems: list[str] = field(default_factory=list)

    @property
    def profile(self) -> Path:
        return self.stem.with_name(f"{self.stem.name}.json.gz")

    @property
    def symbols(self) -> Path:
        return self.stem.with_name(f"{self.stem.name}.json.syms.json")

    @property
    def output(self) -> Path:
        return self.stem.with_name(f"{self.stem.name}.out.txt")

    @property
    def listing(self) -> Path:
        return self.stem.with_name(f"{self.stem.name}.listing.txt")

    @property
    def trace(self) -> Path:
        return self.stem.with_name(f"{self.stem.name}.trace.txt")

    @property
    def cpu_profile(self) -> Path:
        return self.stem.with_name(f"{self.stem.name}.cpuprofile")

    @property
    def cpu_markdown(self) -> Path:
        return self.stem.with_name(f"{self.stem.name}.cpu.md")

    @property
    def steps_data(self) -> Path:
        return self.stem.with_name(f"{self.stem.name}.steps.json")

    @property
    def steps_listing(self) -> Path:
        return self.stem.with_name(f"{self.stem.name}.steps.txt")

    @property
    def jitted(self) -> bool:
        """Whether the implementation has a JIT tier whose listings and events mean something."""
        return not self.impl.is_oracle and not {"--jit=off", "--baseline=off"} <= set(self.impl.flags)

    def interpreter(self) -> list[str]:
        """The command before the program's own arguments: x2 with the implementation's flags, or
        the reference interpreter with its profiler flags."""
        if not self.impl.is_oracle:
            return list(self.impl.cmd)
        name = reference(self.program.lang, "node")
        if name == "node":
            if (node := RUNTIMES[name].executable) is None:
                oracle.die("node is not on PATH")
            return [node, *REFERENCE_FLAGS[name]]
        return [*self.impl.cmd, *REFERENCE_FLAGS[name]]


def execute(label: str, cmd: list[str], run: Run, stdout: Path, stderr: Path | None, timeout: float) -> None:
    """Run ``cmd`` as ``run``'s program would run, its output in ``stdout`` and ``stderr`` (both in
    ``stdout`` when that is None); a failure or timeout becomes one of ``run``'s problems, named
    by ``label``."""
    argv, extra = run.program.fresh_process(run.impl)
    env = {**bench.bench_env(run.impl), **extra}
    with open(stdout, "wb") as out, open(stderr or os.devnull, "wb") as err:
        proc = subprocess.Popen([*cmd, *argv], cwd=run.program.cwd, env=env, stdin=subprocess.DEVNULL,
                                stdout=out, stderr=err if stderr else subprocess.STDOUT,
                                start_new_session=True)
        try:
            status = proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
            run.problems.append(f"{label}: timed out after {timeout:g}s")
            return
        except BaseException:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
            raise
    if status:
        lines = (stderr or stdout).read_text(errors="replace").splitlines()
        tail = "\n".join(line for line in lines[-200:] if not line.startswith("[jit] "))[-600:].strip()
        run.problems.append(f"{label}: exit {status}: {tail}")


class Spot(NamedTuple):
    """Where in JIT code a sample is: the note of the code's listing in effect there (an IR
    instruction; a bytecode instruction in baseline code) and the source line it is under."""

    note: str
    source: str


@dataclass
class Profile:
    """CPU time of a saved samply profile by bucket, leaf frame and nearest JIT frame."""

    total: float = 0.0
    samples: int = 0
    buckets: Counter = field(default_factory=Counter)
    leaves: Counter = field(default_factory=Counter)  # (bucket, name)
    code_self: Counter = field(default_factory=Counter)  # by innermost JIT or Python frame
    code_total: Counter = field(default_factory=Counter)
    # By innermost JIT frame: (Spot, the native frame it calls, "" for its own code) → time.
    spots: defaultdict[str, Counter] = field(default_factory=lambda: defaultdict(Counter))
    jit_files: list[str] = field(default_factory=list)  # the jitdumps and listing directories read
    binary: str = ""  # x2's binary, "" for the reference
    # Self time in x2's binary, by function: its address relative to the binary's base → time.
    hot: defaultdict[str, Counter] = field(default_factory=lambda: defaultdict(Counter))


@dataclass
class Code:
    """One ``JIT_CODE_LOAD`` of a jitdump file: a trace body, its fast exit blocks or a baseline
    function."""

    start: int  # its address in samply's library of the dump
    addr: int
    size: int
    name: str
    lines: list[tuple[int, int, str]]  # its JIT_CODE_DEBUG_INFO: (address, line, listing file)

    def note(self, address: int) -> Spot | None:
        """The listing note its line table maps the process address ``address`` to."""
        line = bisect.bisect_right(self.lines, address, key=lambda entry: entry[0]) - 1
        if line < 0:
            return None
        _, number, path = self.lines[line]
        notes = listing_notes(path)
        return notes[number - 1] if 0 < number <= len(notes) else None


@dataclass
class JitDump:
    """The code a jitdump file describes, laid out as samply lays it out: one library whose
    addresses are the code sizes of the loads before, summed (samply's ``jitdump_manager.rs``)."""

    path: str
    codes: list[Code]

    def spot(self, address: int, name: str) -> Spot | None:
        """The listing note at ``address`` of the library, which is in code called ``name``. A
        caller's address is its return address minus one, inside the call instruction."""
        index = bisect.bisect_right(self.codes, address, key=lambda code: code.start) - 1
        if index < 0:
            return None
        code = self.codes[index]
        offset = address - code.start
        if offset >= code.size or code.name != name:
            return None
        return code.note(code.addr + offset)

    def at(self, address: int) -> Code | None:
        """The code loaded last at the process address ``address``."""
        return next((code for code in reversed(self.codes) if code.addr <= address < code.addr + code.size), None)

    def listing_dirs(self) -> list[str]:
        """The directories of the listing files its line tables name (``/tmp/x2-jit-<pid>``)."""
        return sorted({str(Path(code.lines[0][2]).parent) for code in self.codes if code.lines})


def jitdump(path: str) -> JitDump:
    """The code loads of the ``--jit-perf`` jitdump file ``path`` (crates/jit/src/perf.rs) with the
    line tables mapping their addresses to listing files; none when it is gone or not a jitdump."""
    try:
        data = Path(path).read_bytes()
    except OSError:
        return JitDump(path, [])
    order = {b"DTiJ": "<", b"JiTD": ">"}.get(data[:4])
    if order is None or len(data) < 12:
        return JitDump(path, [])
    codes: list[Code] = []
    tables: dict[int, list[tuple[int, int, str]]] = {}
    pos = struct.unpack_from(order + "I", data, 8)[0]
    while pos + 16 <= len(data):
        kind, size = struct.unpack_from(order + "II", data, pos)
        end = pos + size
        if size < 16 or end > len(data):
            break  # cut short by a killed process
        body = pos + 16
        if kind == CODE_LOAD:
            addr, length = struct.unpack_from(order + "QQ", data, body + 16)
            name = data[body + 40:data.index(b"\0", body + 40, end)].decode(errors="replace")
            start = codes[-1].start + codes[-1].size if codes else 0
            codes.append(Code(start, addr, length, name, tables.pop(addr, [])))
        elif kind == DEBUG_INFO:
            addr, count = struct.unpack_from(order + "QQ", data, body)
            at, lines = body + 16, []
            for _ in range(count):
                line_addr, line = struct.unpack_from(order + "QI", data, at)
                name_end = data.index(b"\0", at + 16, end)
                lines.append((line_addr, line, data[at + 16:name_end].decode(errors="replace")))
                at = name_end + 1
            tables[addr] = lines
        pos = end
    return JitDump(path, codes)


@functools.cache
def listing_notes(path: str) -> list[Spot]:
    """The lines of a ``--jit-perf`` listing file, ``;;`` dropped, each with the source line it is
    under; none when the file is gone."""
    try:
        text = Path(path).read_text(errors="replace")
    except OSError:
        return []
    notes, source = [], ""
    for line in text.splitlines():
        if match := SOURCE_NOTE.match(line):
            source = short(match.group(1))
        notes.append(Spot(short(line.removeprefix(";; ")), source))
    return notes


def symbol_tables(path: Path) -> dict[tuple[str, str], dict[int, str]]:
    """The ``--unstable-presymbolicate`` sidecar: per library (debug name, code id), the symbol of
    each sampled address."""
    try:
        sidecar = json.loads(path.read_text())
    except FileNotFoundError:
        return {}
    strings = sidecar["string_table"]
    tables = {}
    for lib in sidecar["data"]:
        entries = lib["symbol_table"]
        tables[(lib["debug_name"], lib["code_id"])] = {
            address: strings[entries[index]["symbol"]] for address, index in lib["known_addresses"]}
    return tables


def crate_flags(symbol: str) -> int:
    """The bucket bits a native frame contributes, from the crate and module of its symbol."""
    path = symbol.lstrip("<&*")
    crate = path.partition("::")[0] if "::" in path else ""
    flags = X2 if crate in X2_CRATES else 0
    if crate == "gc":
        flags |= GC
    elif crate in FRONTEND_CRATES:
        flags |= FRONTEND
    if path.startswith(COMPILER_PREFIXES):
        flags |= COMPILER
    elif path.startswith(HOOK_PREFIXES):
        flags |= HOOKS
    return flags


def analyze(run: Run) -> Profile:
    """Attribute every sample's CPU time (samply's per-thread CPU delta, so idle threads count
    nothing) of every thread and process in ``run``'s profile. A sample in or below JIT code
    also goes to the listing note of the JIT frame's address, read from the run's jitdump."""
    with gzip.open(run.profile) as stream:
        data = json.load(stream)
    tables = symbol_tables(run.symbols)
    categories = [category["name"] for category in data["meta"]["categories"]]
    libs = data["libs"]
    dumps = {index: jitdump(lib["path"]) for index, lib in enumerate(libs) if JITDUMP.search(lib["path"] or "")}
    binary = "" if run.impl.is_oracle else os.path.realpath(run.impl.cmd[0])
    own = {index for index, lib in enumerate(libs) if binary and lib["path"] and os.path.realpath(lib["path"]) == binary}
    result = Profile(binary=binary)
    for dump in dumps.values():
        if dump.codes:
            result.jit_files += [dump.path, *dump.listing_dirs()]
    for thread in data["threads"]:
        strings = thread["stringArray"]
        frames, funcs, stacks = thread["frameTable"], thread["funcTable"], thread["stackTable"]
        resources = thread["resourceTable"]
        names, kinds, bits, spots, rvas = [], [], [], [], []
        for index in range(frames["length"]):
            func = frames["func"][index]
            name = strings[funcs["name"][func]]
            kind = categories[frames["category"][index]]
            resource = funcs["resource"][func]
            lib = resources["lib"][resource] if resource is not None and resource >= 0 else None
            spot = None
            if lib is not None and name.startswith("0x"):
                symbol = tables.get((libs[lib]["debugName"], libs[lib]["codeId"]), {}).get(frames["address"][index])
                name = symbol or f"{libs[lib]['debugName']} {name}"
            elif kind == "JIT" and lib in dumps:
                spot = dumps[lib].spot(frames["address"][index], name)
            names.append(short(name))
            kinds.append(kind)
            bits.append(0 if kind in ("JIT", "Trampoline") else crate_flags(name))
            spots.append(spot)
            rvas.append(frames["address"][index] if lib in own else None)
        # Per stack: its leaf frame, the bits of the frames below the innermost JIT frame (all of
        # them without one), its innermost JIT or Python frame and the frame that one calls. A
        # prefix always precedes its stacks.
        leaf, region, nearest, called = [], [], [], []
        for index in range(stacks["length"]):
            frame, prefix = stacks["frame"][index], stacks["prefix"][index]
            jit = kinds[frame] in ("JIT", "Trampoline")
            leaf.append(frame)
            region.append(0 if jit else bits[frame] | (region[prefix] if prefix is not None else 0))
            if kinds[frame] in CODE_FRAMES or prefix is None or nearest[prefix] is None:
                called.append(None)
            else:
                called.append(frame if called[prefix] is None else called[prefix])
            nearest.append(frame if kinds[frame] in CODE_FRAMES else nearest[prefix] if prefix is not None else None)
        samples = thread["samples"]
        weights = samples.get("threadCPUDelta") or [1] * samples["length"]
        for stack, weight in zip(samples["stack"], weights, strict=True):
            if stack is None or not weight:
                continue
            frame, code = leaf[stack], nearest[stack]
            name, kind, flags = names[frame], kinds[frame], region[stack]
            if kind == "JIT":
                bucket = ("trace code" if name.startswith("trace ") else
                          "baseline code" if name.startswith("baseline ") else "jit code")
            elif flags & GC:
                bucket = "gc"
            elif flags & HOOKS:
                bucket = "profiler hooks"
            elif flags & COMPILER:
                bucket = "jit compiler"
            elif kind == "Trampoline" or code is not None:
                bucket = "helpers"
            elif flags & FRONTEND:
                bucket = "frontend"
            elif flags & X2:
                bucket = "interpreter"
            else:
                bucket = "other"
            result.total += weight
            result.samples += 1
            result.buckets[bucket] += weight
            result.leaves[(bucket, name)] += weight
            if rvas[frame] is not None:
                result.hot[name][rvas[frame]] += weight
            if code is not None:
                result.code_total[names[code]] += weight
                if frame == code:
                    result.code_self[names[code]] += weight
                if spots[code] is not None:
                    callee = called[stack]
                    result.spots[names[code]][(spots[code], "" if callee is None else names[callee])] += weight
    return result


@dataclass
class JitEvents:
    """The ``--jit-dump=trace`` stream, counted."""

    starts: Counter = field(default_factory=Counter)
    installs: int = 0
    code_bytes: int = 0
    aborts: Counter = field(default_factory=Counter)
    fall_backs: Counter = field(default_factory=Counter)
    retires: Counter = field(default_factory=Counter)
    flushes: Counter = field(default_factory=Counter)
    hot_exits: int = 0
    traces: dict[str, str] = field(default_factory=dict)  # id → "Loop at advance pc 22"
    exits: dict[tuple[str, str], int] = field(default_factory=dict)  # (trace, exit) → slow exits
    other: Counter = field(default_factory=Counter)


SUMMARY_TRACE = re.compile(r"summary trace (\d+) (.*?): .*\[(.*)\]$")


def jit_events(path: Path) -> JitEvents:
    """Count the ``[jit]`` lines of ``path``. The last summary of a trace (one is printed before
    each flush) gives its counted slow exits."""
    events = JitEvents()
    for line in path.read_text(errors="replace").splitlines():
        if not line.startswith("[jit] "):
            continue
        event = line.removeprefix("[jit] ")
        head, _, reason = event.partition(": ")
        if event.startswith("start side trace "):
            events.starts["side"] += 1
        elif event.startswith("start "):
            events.starts[event.split()[1]] += 1
        elif event.startswith("install "):
            events.installs += 1
            events.code_bytes += int(event.rsplit(", ", 1)[1].split()[0])
        elif event.startswith("abort "):
            events.aborts[reason] += 1
        elif event.startswith("fall back "):
            events.fall_backs[reason] += 1
        elif event.startswith("retire "):
            events.retires[reason] += 1
        elif event.startswith("flush ("):
            events.flushes[event.removeprefix("flush").strip(" ()")] += 1
        elif event.startswith("hot exit "):
            events.hot_exits += 1
        elif match := SUMMARY_TRACE.match(event):
            trace, where, busiest = match.groups()
            events.traces[trace] = where
            for item in busiest.split():
                exit_, _, count = item.partition(":")
                events.exits[(trace, exit_)] = int(count)
        elif not event.startswith("summary ") and event != "flush":  # the engine's teardown
            events.other[NUMBER.sub("N", head)] += 1
    return events


def exit_sites(path: Path) -> dict[tuple[str, str], str]:
    """Where each exit of each trace in the ``--jit-dump=asm`` listing ``path`` resumes, keyed
    like ``JitEvents.exits``: ``pc 16 BUILD_SLICE r13, r13, #2 (bench/nbody.py:7)``, its pc, the
    bytecode instruction there and the source line."""
    sites: dict[tuple[str, str], str] = {}
    trace, source, bytecode = None, "", ("", "")
    for line in path.read_text(errors="replace").splitlines():
        if line.startswith(("===", "[jit] ")):
            match = TRACE_TITLE.match(line)
            trace, source, bytecode = match and match.group(1), "", ("", "")
        elif trace is None or not line.startswith(";; "):
            continue
        elif match := SOURCE_NOTE.match(line):
            source = short(match.group(1))
        elif match := BYTECODE_NOTE.match(line):
            bytecode = match.groups()
        elif match := EXIT_NOTE.match(line):
            exit_, pc = match.groups()
            instruction = f" {bytecode[1]}" if bytecode[0] == pc else ""
            sites.setdefault((trace, exit_), f"pc {pc}{instruction}" + (f" ({source})" if source else ""))
    return sites


@dataclass
class VmProfile:
    """x2's ``--cpu-prof`` samples of the VM's stack, taken at safepoints: the program's functions
    by self and inclusive time, and the lines their samples were at."""

    total: float = 0.0
    samples: int = 0
    own: Counter = field(default_factory=Counter)  # "qualname (file:line)" → time
    inclusive: Counter = field(default_factory=Counter)  # each function once per sample
    lines: defaultdict[str, Counter] = field(default_factory=lambda: defaultdict(Counter))  # → line → samples


def vm_profile(path: Path) -> VmProfile:
    """Read a DevTools CPU profile. A sample's time runs to the next sample (to the end for the
    last), as ``--cpu-prof-md`` counts it."""
    data = json.loads(path.read_text())
    nodes = {node["id"]: node for node in data["nodes"]}
    parents = {child: node["id"] for node in data["nodes"] for child in node.get("children", ())}

    def function(node: dict) -> str:
        frame = node["callFrame"]
        return f"{frame['functionName'] or '(anonymous)'} ({short(frame['url'])}:{frame['lineNumber'] + 1})"

    names = {id_: function(node) for id_, node in nodes.items()}
    result = VmProfile(samples=len(data["samples"]))
    times = [data["startTime"]]
    for delta in data["timeDeltas"]:
        times.append(times[-1] + delta)
    times.append(max(data["endTime"], times[-1]))
    for index, leaf in enumerate(data["samples"]):
        span = times[index + 2] - times[index + 1]
        result.total += span
        result.own[names[leaf]] += span
        seen, node = set(), leaf
        while node in parents:  # the root has none and stands for no function
            if names[node] not in seen:
                seen.add(names[node])
                result.inclusive[names[node]] += span
            node = parents[node]
    for id_, node in nodes.items():
        for tick in node.get("positionTicks", ()):
            result.lines[names[id_]][tick["line"]] += tick["ticks"]
    return result


def report_vm(vm: VmProfile, top: int) -> None:
    """Print the program's hottest functions by ``--cpu-prof`` self time with their hottest lines."""
    print(f"  program  (--cpu-prof: self, total of {vm.total / 1e6:.3f} s in {vm.samples} samples of the VM's"
          " stack at safepoints and frame changes; function, lines by samples)")
    for name, time in vm.own.most_common(min(top, 8)):
        lines = " · ".join(f":{line} {percent(count, vm.samples).strip()}"
                           for line, count in vm.lines[name].most_common(SITES))
        print(f"  {percent(time, vm.total)} {percent(vm.inclusive[name], vm.total)}  {name[:120]}  {lines}".rstrip())


def cpu_run(run: Run, timeout: float) -> None:
    """Run ``run``'s program once more under x2's VM stack sampler, which writes its files into the
    program's working directory and names them on stderr, and move them next to the others. The
    sampler makes traces leave at their polls, so it gets a run of its own."""
    log = run.stem.with_name(f"{run.stem.name}.cpu.txt")
    run.cpu_profile.unlink(missing_ok=True)
    run.cpu_markdown.unlink(missing_ok=True)
    execute("cpu-prof run", [*run.interpreter(), "--cpu-prof", "--cpu-prof-md"], run, log, None, timeout)
    wrote = [match.groups() for line in log.read_text(errors="replace").splitlines()
             if (match := CPU_WROTE.match(line))]
    log.unlink()
    for name, kind in wrote:
        shutil.move(run.program.cwd / name, run.cpu_profile if kind == "cpuprofile" else run.cpu_markdown)
    if not wrote and not run.problems:
        run.problems.append("cpu-prof run: no profile written")


def percent(part: float, whole: float) -> str:
    return f"{100 * part / whole:5.1f}%" if whole else "    -"


def tally(counts: Counter, limit: int) -> str:
    """``3× reason · 1× other`` for the ``limit`` commonest entries."""
    shown = [f"{count}× {what or '(none)'}" for what, count in counts.most_common(limit)]
    rest = len(counts) - len(shown)
    return " · ".join(shown) + (f" · {rest} more" if rest > 0 else "")


def brief(title: str) -> str:
    """A JIT frame's title without its code object's place: ``trace 14 side of 11/1 at advance pc 16``."""
    return TITLE_PLACE.sub("", title, count=1)


def report_code(profile: Profile, top: int) -> None:
    """Print the innermost JIT or Python frames, under a JIT frame its hottest instructions, then
    the native code JIT code calls with its busiest call sites."""
    print("  code     (self, total with what it calls: innermost JIT or Python frames; under a JIT frame,"
          " its hottest instructions)")
    for name, time in profile.code_total.most_common(min(top, 8)):
        print(f"  {percent(profile.code_self[name], profile.total)} {percent(time, profile.total)}  {name[:140]}")
        own, total, calls = Counter(), Counter(), defaultdict(Counter)
        for (spot, callee), weight in profile.spots.get(name, {}).items():
            total[spot] += weight
            if callee:
                calls[spot][callee] += weight
            else:
                own[spot] += weight
        hottest = total.most_common(SPOTS)
        width = max((len(spot.source) for spot, _ in hottest), default=0)
        for spot, weight in hottest:
            callee = f" → {calls[spot].most_common(1)[0][0]}" if calls[spot] else ""
            print(f"  {percent(own[spot], profile.total)} {percent(weight, profile.total)}    "
                  f"{spot.source:<{width}}  {spot.note}{callee}"[:180])
    helpers, sites = Counter(), defaultdict(Counter)
    for name, spots in profile.spots.items():
        for (spot, callee), weight in spots.items():
            if callee:
                helpers[callee] += weight
                sites[callee][(name, spot)] += weight
    if helpers:
        print("  helpers  (total with what they call: native code called from JIT code; its busiest call sites)")
        for callee, time in helpers.most_common(min(top, 8)):
            print(f"  {percent(time, profile.total)}  {callee[:140]}")
            for (name, spot), weight in sites[callee].most_common(SITES):
                place = f" ({spot.source})" if spot.source else ""
                print(f"  {percent(weight, profile.total)}    {brief(name)}: {spot.note}{place}"[:180])


def describe(lldb: str, binary: str, rvas: list[int]) -> dict[int, dict]:
    """What lldb knows of the instructions of ``binary`` at ``rvas`` (addresses relative to its base),
    as the ``describe`` command of ``profile_lldb.py`` writes it; none when lldb fails."""
    with tempfile.TemporaryDirectory() as directory:
        out = Path(directory) / "code.json"
        command = f"describe {shlex.quote(str(out))} {' '.join(map(str, rvas))}"
        try:
            subprocess.run([*lldb_batch(lldb, command), binary], stdin=subprocess.DEVNULL,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120, check=False)
            data = json.loads(out.read_text())
        except (subprocess.TimeoutExpired, FileNotFoundError, json.JSONDecodeError):
            return {}
    return {int(address): info for address, info in data.get("code", {}).items()}


def place(info: dict) -> str:
    """The source line and inlined function of an instruction lldb describes."""
    return "  ".join(filter(None, (source_path(info.get("source", "")), info.get("inlined", ""))))


def report_native(profile: Profile, lldb: str | None, top: int) -> None:
    """Print the hottest functions of x2's binary by self time, under each its hottest instructions."""
    hottest = sorted(profile.hot.items(), key=lambda item: -sum(item[1].values()))[:min(top, NATIVE)]
    rvas = sorted({rva for _, counts in hottest for rva, _ in counts.most_common(HOT)})
    code = describe(lldb, profile.binary, rvas) if lldb else {}
    missing = "" if code else f"; addresses only: {'lldb described none' if lldb else 'lldb is not installed'}"
    print(f"  native   (self: x2's hottest functions, under each its hottest instructions: offset, instruction, "
          f"source line, inlined function{missing})")
    for name, counts in hottest:
        print(f"  {percent(sum(counts.values()), profile.total)}  {name[:140]}")
        for rva, weight in counts.most_common(HOT):
            info = code.get(rva, {})
            where = f"+{info['offset']}" if "offset" in info else f"0x{rva:x}"
            text = info.get("text", "").partition("  ; ")[0]  # without lldb's comment
            print(f"  {percent(weight, profile.total)}    {where:<7} {text:<36} {place(info)}"[:180].rstrip())


class Step(NamedTuple):
    """An instruction the stepped thread ran."""

    function: str  # its symbol, the title of its JIT code, or "(unknown code)"
    offset: int | None  # from the function's start
    text: str  # its disassembly
    place: str  # its source line and inlined function; in JIT code, its listing's note


@dataclass
class Stepping:
    """``--what=steps``: the instructions lldb single-stepped the program's first thread through."""

    pcs: list[int]
    steps: dict[int, Step]
    warmup: float
    stop: str  # why stepping ended early, "" when it did not
    jit_files: list[str]  # the jitdump and listing directories read


def stepping(run: Run) -> Stepping:
    """Read ``run``'s steps data, naming JIT code with the jitdump ``--jit-perf`` wrote."""
    data = json.loads(run.steps_data.read_text())
    dump = jitdump(f"/tmp/jit-{data['pid']}.dump")
    steps = {}
    for key, info in data["code"].items():
        pc = int(key)
        code = None if "symbol" in info else dump.at(pc)
        if code is not None:
            spot = code.note(pc)
            note = "  ".join(filter(None, (spot.source, spot.note))) if spot else ""
            steps[pc] = Step(code.name, pc - code.addr, info.get("text", ""), note)
        elif "symbol" in info:
            steps[pc] = Step(short(info["symbol"]), info["offset"], info.get("text", ""), place(info))
        else:
            steps[pc] = Step("(unknown code)", None, info.get("text", ""), f"0x{pc:x}")
    files = [dump.path, *dump.listing_dirs()] if dump.codes else []
    return Stepping(data["pcs"], steps, data["warmup"], data["stop"], files)


def find_lap(pcs: list[int], entries: set[int]) -> tuple[int, int] | None:
    """The start and length of the first lap of ``pcs``; None when they repeat with no period.

    A lap is the shortest period that nearly as many instructions repeat with as with the best one
    (2 % fewer at most, ``LAP_MATCH`` at least): an excursion (a collection, a slow path) does not
    hide it and an inner loop of a few instructions does not pass for it. It starts where the same
    lap follows it, at a function's entry (one of ``entries``) when it can.
    """
    count = len(pcs)
    probes = range(0, count // 2, max(1, count // 32))
    shares = {}
    for length in range(1, count // 2 + 1):
        if 2 * sum(pcs[probe] == pcs[probe + length] for probe in probes) >= len(probes):
            shares[length] = sum(map(operator.eq, pcs, pcs[length:])) / (count - length)
    best = max(shares.values(), default=0.0)
    if best < LAP_MATCH:
        return None
    length = min(length for length, share in shares.items() if share >= best - 0.02)
    first = None
    for start in range(count - 2 * length + 1):
        if first is not None and start >= first + length:
            break
        if pcs[start:start + length] == pcs[start + length:start + 2 * length]:
            if pcs[start] in entries:
                return start, length
            first = start if first is None else first
    return None if first is None else (first, length)


def tail(name: str) -> str:
    """A function's name from its last module on (``threaded::JS_UNARY``); a JIT title without its place."""
    return "::".join(name.rsplit("::", 2)[-2:]) if PLAIN_PATH.fullmatch(name) else brief(name)


def report_steps(run: Run, top: int) -> list[str]:
    """Print the instructions and calls of each function per lap of ``run``'s stepped instructions
    (of all of them when they do not repeat) and the lap's path, and write the lap's instructions
    into the run's steps listing; the JIT files read."""
    stepped = stepping(run)
    pcs, steps = stepped.pcs, stepped.steps
    lap = find_lap(pcs, {pc for pc, step in steps.items() if step.offset == 0})
    stepped_from = f"{len(pcs)} instructions of the first thread stepped from {stepped.warmup:g} s on"
    if lap is None:
        start, length = 0, len(pcs)
        title = f"{stepped_from}, no lap repeating in them"
        print(f"  steps    {title} (step more with --steps)")
        print("           (instructions, calls of all of them; function)")
    else:
        start, length = lap
        body = pcs[start:start + length]
        laps = (len(pcs) - start) // length
        alike = sum(pcs[start + index * length:start + (index + 1) * length] == body for index in range(laps))
        title = f"{stepped_from}, a lap of {length} instructions from step {start} on, {alike} of {laps} laps alike"
        print(f"  steps    {title}")
        print("           (instructions, calls per lap; function)")
    if stepped.stop:
        print(f"           {stepped.stop}")
    body = [steps[pc] for pc in pcs[start:start + length]]
    instructions = Counter(step.function for step in body)
    calls = Counter(step.function for step in body if step.offset == 0)
    for function, count in instructions.most_common(top):
        print(f"  {count:7} {calls[function]:5}  {function[:140]}")
    if lap is not None:
        path = [tail(function) for function, _ in itertools.groupby(step.function for step in body)]
        print("  lap      " + " > ".join(path[:PATH]) + (f" > … {len(path) - PATH} more" if len(path) > PATH else ""))
    lines, where = [f"# {title}"], None
    for index, step in enumerate(body, start):
        if step.place != where:
            lines.append(f";; {step.place}")
            where = step.place
        name = tail(step.function) + ("" if step.offset is None else f"+{step.offset}")
        lines.append(f"{index:6}  {name:<48}  {step.text}")
    run.steps_listing.write_text("\n".join(lines) + "\n")
    return stepped.jit_files


def report(run: Run, what: set[str], top: int, lldb: str | None) -> None:
    """Print ``run``'s summary: problems, CPU split, hottest frames, the program's hottest functions,
    the stepped instructions, JIT events, artifacts."""
    label = run.impl.label if not run.impl.is_oracle else reference(run.program.lang, "node")
    print(f"\n== {run.program.name} [{run.impl.name}: {label}]")
    for problem in run.problems:
        print("  error    " + problem.replace("\n", "\n           "))
    profile = analyze(run) if "samply" in what and run.profile.is_file() else None
    if profile is not None:
        print(f"  cpu      {profile.total / 1e6:.3f} s in {profile.samples} samples")
        if not run.impl.is_oracle:
            split = [(bucket, profile.buckets[bucket]) for bucket in BUCKETS if profile.buckets[bucket]]
            print("  split    " + " · ".join(f"{bucket} {percent(time, profile.total).strip()}"
                                             for bucket, time in split))
        # x2's buckets only: the reference's leaves are merged across them.
        leaves = profile.leaves
        if run.impl.is_oracle:
            leaves = Counter()
            for (_, name), time in profile.leaves.items():
                leaves[("", name)] += time
        print("  self     (CPU share, " + ("" if run.impl.is_oracle else "bucket, ") + "frame)")
        for (bucket, name), time in leaves.most_common(top):
            print(f"  {percent(time, profile.total)}  {f'{bucket:<13} ' if bucket else ''}{name[:140]}")
        if profile.code_total:
            report_code(profile, top)
        if profile.hot:
            report_native(profile, lldb, top)
    if "cpu" in what and run.cpu_profile.is_file():
        report_vm(vm_profile(run.cpu_profile), top)
    stepped_files = report_steps(run, top) if "steps" in what and run.steps_data.is_file() else []
    if run.jitted and "trace" in what and run.trace.is_file():
        events = jit_events(run.trace)
        starts = sum(events.starts.values())
        if not starts and not events.installs and not events.other:
            print("  events   none: nothing was recorded")
        else:
            kinds = ", ".join(f"{count} {kind}" for kind, count in events.starts.most_common())
            print(f"  events   {starts} starts ({kinds}), {events.installs} installs "
                  f"({events.code_bytes / 1024:.1f} KiB), {sum(events.aborts.values())} aborts, "
                  f"{sum(events.fall_backs.values())} fall backs, {sum(events.retires.values())} retired, "
                  f"{events.hot_exits} hot exits, {sum(events.flushes.values())} flushes")
        for title, counts in (("aborts", events.aborts), ("fallback", events.fall_backs),
                              ("retired", events.retires), ("flushes", events.flushes),
                              ("other", events.other)):
            if counts:
                print(f"  {title:<8} {tally(counts, 6)}")
        sites = exit_sites(run.listing) if events.exits and run.listing.is_file() else {}
        busiest = sorted(events.exits.items(), key=lambda item: -item[1])[:6]
        for index, ((trace, exit_), count) in enumerate(busiest):
            site = f" → {sites[trace, exit_]}" if (trace, exit_) in sites else ""
            print(f"  {'' if index else 'exits':<8} {count}× trace {trace} ({events.traces[trace]}) exit {exit_}{site}")
    files = [oracle.rel(path) for path in (run.profile, run.symbols, run.output, run.listing, run.trace,
                                           run.cpu_profile, run.cpu_markdown, run.steps_data, run.steps_listing)
             if path.is_file()]
    print("  files    " + "\n           ".join(files + (profile.jit_files if profile else []) + stepped_files))
    if run.profile.is_file():
        print(f"  view     samply load {oracle.rel(run.profile)}")


def steps_run(run: Run, lldb: str, warmup: float, count: int, timeout: float) -> None:
    """Single-step ``run``'s program under lldb into the run's steps data, with ``--jit-perf`` naming
    its JIT code; a failure becomes one of ``run``'s problems and leaves lldb's log."""
    log = run.stem.with_name(f"{run.stem.name}.steps.log")
    run.steps_data.unlink(missing_ok=True)
    perf = ["--jit-perf"] if run.jitted else []
    command = f"steps {shlex.quote(str(run.steps_data))} {warmup!r} {count}"
    execute("steps run", [*lldb_batch(lldb, command), *run.interpreter(), *perf], run, log, None, timeout)
    try:
        error = json.loads(run.steps_data.read_text()).get("error")
    except (FileNotFoundError, json.JSONDecodeError):
        error = "lldb wrote no steps"
    if error is None:
        log.unlink()
        return
    run.steps_data.unlink(missing_ok=True)
    run.problems.append(f"steps run: {error} (lldb's output: {oracle.rel(log)})")


def profile_run(run: Run, args: argparse.Namespace, what: set[str], samply: str, lldb: str | None) -> None:
    """Record ``run``'s profile, then its listings and JIT events, then its VM stack samples, then
    its single steps, as ``what`` asks and with ``args``' rate, iterations, warm-up, steps and
    timeout."""
    if "samply" in what:
        perf = [] if run.impl.is_oracle else ["--jit-perf"]
        cmd = [samply, "record", "--save-only", "--no-open", "--unstable-presymbolicate",
               "--rate", str(args.rate), "--iteration-count", str(args.iterations), "-o", str(run.profile), "--",
               *run.interpreter(), *perf]
        execute("profile run", cmd, run, run.output, None, args.timeout * args.iterations)
    dumps = [kind for kind in DUMPS if kind in what]
    if run.jitted and dumps:
        cmd = [*run.interpreter(), f"--jit-dump={','.join(dumps)}"]
        execute("listing run", cmd, run, run.listing, run.trace if "trace" in dumps else None, args.timeout)
    if "cpu" in what and not run.impl.is_oracle:
        cpu_run(run, args.timeout)
    if "steps" in what and lldb and not run.impl.is_oracle:
        steps_run(run, lldb, args.warmup, args.steps, args.timeout)


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Profile x2 on programs with samply and the JIT's listings.")
    micro.add_program_arguments(parser)
    parser.add_argument("--impls", default="oracle,x2",
                        help=f"comma list of {', '.join(bench.IMPLS)} (default oracle,x2: the reference "
                             "and x2's default tiers)")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--out", type=Path, help="output directory (default target/profile/<time>)")
    parser.add_argument("--what", default=",".join(DEFAULT_WHAT),
                        help=f"comma list of outputs, from {', '.join(WHAT)} (default all but steps)")
    parser.add_argument("--rate", type=int, default=4000, help="samples per second (default 4000)")
    parser.add_argument("--iterations", type=int, default=1,
                        help="profile this many runs of each program into one profile (default 1)")
    parser.add_argument("--steps", type=int, default=4000,
                        help="instructions --what=steps single-steps, about 2 ms each (default 4000)")
    parser.add_argument("--warmup", type=float, default=1.0,
                        help="seconds the program runs before --what=steps interrupts it (default 1)")
    parser.add_argument("--top", type=int, default=12, help="hottest frames shown (default 12)")
    parser.add_argument("--timeout", type=float, default=300.0, help="seconds allowed per run")
    args = parser.parse_args()
    what = {item.strip() for item in args.what.split(",") if item.strip()}
    if not what or not what <= set(WHAT):
        parser.error(f"--what wants a comma list of {', '.join(WHAT)}, got {args.what!r}")
    if args.rate <= 0 or args.iterations <= 0 or args.steps <= 0 or args.top <= 0:
        parser.error("--rate, --iterations, --steps and --top must be positive")
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("--timeout must be positive and finite")
    if not math.isfinite(args.warmup) or args.warmup < 0:
        parser.error("--warmup must be finite and not negative")
    programs = micro.selected_programs(parser, args)
    impls = bench.make_impls(args.impls, args.x2)
    samply = samply_binary() if "samply" in what else ""
    lldb = shutil.which("lldb")
    if "steps" in what and lldb is None:
        oracle.die("lldb is not installed; --what=steps single-steps under it (Xcode's command line tools "
                   "on macOS, the lldb package on Linux)")
    out = args.out or oracle.ROOT / "target" / "profile" / datetime.now().strftime("%Y%m%d-%H%M%S")
    out.mkdir(parents=True, exist_ok=True)

    failed = False
    try:
        for program in programs:
            for impl in impls:
                run = Run(program, impl, out.resolve() / f"{program.name.replace('/', '-')}.{impl.name}")
                print(f"profiling {program.name} [{impl.name}] …", file=sys.stderr, flush=True)
                profile_run(run, args, what, samply, lldb)
                report(run, what, args.top, lldb)
                failed |= bool(run.problems)
    except KeyboardInterrupt:
        return 130
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
