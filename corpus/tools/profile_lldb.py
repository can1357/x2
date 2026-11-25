"""lldb commands ``profile.py`` runs in lldb's own Python, which need not be the uv-pinned one (Xcode's
lldb embeds Python 3.9): this module is imported by lldb, never by the tools.

``steps OUT WARMUP COUNT`` launches the target lldb was given after ``--`` with its arguments, in
lldb's working directory and environment, lets it run WARMUP seconds, interrupts it and
single-steps its first thread COUNT instructions. ``describe OUT RVA...`` describes the code of the
target binary at addresses relative to its image base (its Mach-O header, its ELF base), as samply
records them::

    lldb -b -o 'command script import profile_lldb.py' -o 'steps OUT 1 4000' -- x2 FILE ARGS
    lldb -b -o 'command script import profile_lldb.py' -o 'describe OUT 0x2b0c 0x2b10' -- x2

Both write JSON to OUT: ``{"code": {ADDRESS: INSTRUCTION}}``, the address in decimal (the load
address for ``steps``, the RVA for ``describe``), the instruction an object with what lldb knows
of it: ``text`` (its disassembly), ``symbol`` and ``offset`` (the symbol it is in and its offset
from the symbol's start), ``source`` (``file:line``) and ``inlined`` (the innermost inlined
function). ``steps`` adds ``pcs`` (the stepped thread's pc before each step), ``pid``, ``warmup``
and ``stop`` (why stepping ended early, "" when it did not). A failure writes
``{"error": TEXT}`` instead.
"""

import json
import os
import shlex
import time

import lldb

# Seconds the interrupted program has to report its stop.
STOP_TIMEOUT = 10.0
ENDED = (lldb.eStateExited, lldb.eStateCrashed, lldb.eStateDetached)


def instruction(target, address):
    """What lldb knows of the instruction at ``address`` (an ``SBAddress``)."""
    info = {}
    found = target.ReadInstructions(address, 1)
    if found.GetSize():
        insn = found.GetInstructionAtIndex(0)
        text = ("%s %s" % (insn.GetMnemonic(target), insn.GetOperands(target))).strip()
        comment = insn.GetComment(target)
        info["text"] = "%s  ; %s" % (text, comment) if comment else text
    symbol = address.GetSymbol()
    if symbol.IsValid():
        info["symbol"] = symbol.GetName()
        info["offset"] = address.GetFileAddress() - symbol.GetStartAddress().GetFileAddress()
    entry = address.GetLineEntry()
    if entry.IsValid() and entry.GetLine():
        info["source"] = "%s:%d" % (entry.GetFileSpec().fullpath, entry.GetLine())
    block = address.GetBlock().GetContainingInlinedBlock()
    if block.IsValid() and block.GetInlinedName():
        info["inlined"] = block.GetInlinedName()
    return info


def pump(listener, process):
    """Handle the pending process events, so that ``process``'s state is current; its state."""
    event = lldb.SBEvent()
    while listener.GetNextEvent(event):
        pass
    return process.GetState()


def step(debugger, warmup, count):
    """Launch, warm up, interrupt and single-step the selected target as ``steps`` describes."""
    target = debugger.GetSelectedTarget()
    info = target.GetLaunchInfo()
    info.SetWorkingDirectory(os.getcwd())
    error = lldb.SBError()
    debugger.SetAsync(True)
    process = target.Launch(info, error)
    if not error.Success():
        return {"error": "launch failed: %s" % error.GetCString()}
    try:
        listener = debugger.GetListener()
        start = time.monotonic()
        while time.monotonic() - start < warmup:
            state = pump(listener, process)
            if state in ENDED:
                return {"error": "the program ended (%s, exit status %d) %.2f s after its launch, before the %g s "
                                 "warm-up did: give it more work or a shorter --warmup"
                                 % (lldb.SBDebugger.StateAsCString(state), process.GetExitStatus(),
                                    time.monotonic() - start, warmup)}
            time.sleep(0.01)
        process.Stop()
        deadline = time.monotonic() + STOP_TIMEOUT
        while pump(listener, process) != lldb.eStateStopped:
            if time.monotonic() > deadline or process.GetState() in ENDED:
                return {"error": "the program did not stop when interrupted (%s)"
                                 % lldb.SBDebugger.StateAsCString(process.GetState())}
            time.sleep(0.01)
        debugger.SetAsync(False)
        thread = process.GetThreadAtIndex(0)
        pcs, stop = [], ""
        for _ in range(count):
            pcs.append(thread.GetFrameAtIndex(0).GetPC())
            thread.StepInstruction(False, error)
            if not error.Success() or process.GetState() != lldb.eStateStopped:
                stop = "stepping ended after %d instructions: %s" % (
                    len(pcs), error.GetCString() or lldb.SBDebugger.StateAsCString(process.GetState()))
                break
        code = {str(pc): instruction(target, lldb.SBAddress(pc, target)) for pc in set(pcs)}
        return {"pid": process.GetProcessID(), "warmup": warmup, "stop": stop, "pcs": pcs, "code": code}
    finally:
        process.Kill()


def steps(debugger, command, result, internal_dict):
    """The ``steps OUT WARMUP COUNT`` command."""
    out, warmup, count = shlex.split(command)
    try:
        data = step(debugger, float(warmup), int(count))
    except Exception as error:  # any failure becomes the report's problem
        data = {"error": "%s: %s" % (type(error).__name__, error)}
    with open(out, "w") as stream:
        json.dump(data, stream)


def describe(debugger, command, result, internal_dict):
    """The ``describe OUT RVA...`` command."""
    words = shlex.split(command)
    target = debugger.GetSelectedTarget()
    try:
        base = target.GetModuleAtIndex(0).GetObjectFileHeaderAddress().GetFileAddress()
        data = {"code": {str(rva): instruction(target, target.ResolveFileAddress(base + rva))
                         for rva in (int(word, 0) for word in words[1:])}}
    except Exception as error:
        data = {"error": "%s: %s" % (type(error).__name__, error)}
    with open(words[0], "w") as stream:
        json.dump(data, stream)


def __lldb_init_module(debugger, internal_dict):
    for name in ("steps", "describe"):
        debugger.HandleCommand("command script add -f %s.%s %s" % (__name__, name, name))
