"""Offline symbol and instruction lookup for the x2 executable, without running a debugger."""

import bisect
import functools
import re
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import NamedTuple

SYMBOL = re.compile(r"^([0-9a-fA-F]+) ([tTwW]) (.+)$")
INSTRUCTION = re.compile(r"^\s*([0-9a-fA-F]+):\s+(\S.*)$")
LOAD_ADDRESS = re.compile(r"^\s*LOAD\s+off\s+\S+\s+vaddr 0x([0-9a-fA-F]+)", re.MULTILINE)
ATOS_FRAME = re.compile(r"^(.+) \(in .+\) \((.*:\d+)\)$")


def output(*command: str, stdin: str = "") -> str:
    """Run a binutils command; unavailable tools leave their annotations blank."""
    try:
        return subprocess.run(command, input=stdin, capture_output=True, encoding="utf-8",
                              errors="replace", timeout=15, check=True).stdout
    except (OSError, subprocess.SubprocessError):
        return ""


class Location(NamedTuple):
    """The innermost source location and, if inlined, the function at that location."""

    source: str = ""
    inlined: str = ""


class Binary:
    """An executable's linked addresses, text symbols and offline annotations."""

    def __init__(self, path: str) -> None:
        self.path = path
        self.symbols = {}
        for line in output("nm", "-n", "-C", path).splitlines():
            if match := SYMBOL.fullmatch(line):
                address, _, name = match.groups()
                self.symbols.setdefault(int(address, 16), name)
        self.starts = sorted(self.symbols)
        if sys.platform == "darwin":
            self.base = next((address for address in self.starts
                              if self.symbols[address] == "__mh_execute_header"), None)
        else:
            self.base = min((int(address, 16) for address in LOAD_ADDRESS.findall(output("objdump", "-p", path))),
                            default=None)

    def symbol(self, address: int) -> tuple[str, int] | None:
        """Nearest text symbol and the displacement from it at a linked address."""
        index = bisect.bisect_right(self.starts, address) - 1
        if index >= 0:
            start = self.starts[index]
            return self.symbols[start], address - start
        return None

    def instructions(self, addresses: set[int]) -> dict[int, str]:
        """Disassemble the requested linked addresses, batching contiguous addresses."""
        groups: list[list[int]] = []
        for address in sorted(addresses):
            if not groups or address - groups[-1][-1] > 64:
                groups.append([])
            groups[-1].append(address)
        found = {}
        for group in groups:
            # Each group starts at a sampled instruction, including on variable-width x86.
            start, end = group[0], group[-1] + 16
            text = output("objdump", "-d", "--no-show-raw-insn", f"--start-address={start}",
                          f"--stop-address={end}", self.path)
            for line in text.splitlines():
                if match := INSTRUCTION.fullmatch(line):
                    address = int(match[1], 16)
                    if address in addresses:
                        found[address] = match[2]
        return found

    def locations(self, addresses: set[int]) -> dict[int, Location]:
        """Source locations for linked addresses, using DWARF when available."""
        if not addresses:
            return {}
        ordered = sorted(addresses)
        lines = "\n".join(hex(address) for address in ordered) + "\n"
        if sys.platform == "darwin":
            if self.base is None:
                return {}
            with tempfile.TemporaryDirectory() as directory:
                tmp = Path(directory)
                dwarf = tmp / "debug.dSYM"
                output("dsymutil", "-o", str(dwarf), self.path)
                if not dwarf.is_dir():
                    return {}
                pcs = tmp / "addresses"
                pcs.write_text(lines)
                text = output("atos", "-o", str(dwarf), "-l", hex(self.base), "-i", "-fullPath", "-f", str(pcs))
            blocks = text.strip().split("\n\n")
            if len(blocks) != len(ordered):
                return {}
            locations = {}
            for address, block in zip(ordered, blocks, strict=True):
                frames = block.splitlines()
                if frames and (match := ATOS_FRAME.fullmatch(frames[0])):
                    locations[address] = Location(match[2], match[1] if len(frames) > 1 else "")
            return locations
        text = output("addr2line", "-a", "-f", "-C", "-i", "-e", self.path, stdin=lines)
        blocks = re.split(r"(?m)^0x([0-9a-fA-F]+)\n", text)
        locations = {}
        for address, block in zip(blocks[1::2], blocks[2::2], strict=True):
            frames = block.splitlines()
            if len(frames) >= 2 and not frames[1].startswith("??"):
                locations[int(address, 16)] = Location(frames[1], frames[0] if len(frames) > 2 else "")
        return locations


@functools.cache
def binary(path: str) -> Binary:
    """Read a binary's symbol table once per profiling invocation."""
    return Binary(path)
