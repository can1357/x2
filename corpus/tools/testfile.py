"""Program tests (corpus/t1 … t7): discovery, headers and the ``.out`` expectation format.

Expectation file ``name.out`` next to ``name.py``, written only by ``bless.py``. Where the oracle
itself behaves differently on another platform (signal numbers, ``strerror`` texts, the C
library's or a bundled library's output), ``bless.py`` run there also writes
``name.<sys.platform>.out`` (``name.linux.out``), which ``run.py`` on that platform compares
with instead; ``name.out`` belongs to the primary platform, macOS, where tests are written::

    x2-expect 1
    source <sha256 of name.py, lowercase hex>
    exit <exit status>
    exception <uncaught exception type, or ->
    stdout <N>
    <exactly N raw stdout bytes, then end of file>

The five header lines are ASCII and end in ``\\n``. The stdout payload is copied
byte for byte, so any output (no trailing newline, NUL, invalid UTF-8) is held
exactly; a reader rejects a file whose payload length differs from ``N``.
"""

import hashlib
import re
import sys
from dataclasses import dataclass
from pathlib import Path

from oracle import CORPUS, ROOT, rel

TIERS = tuple(range(1, 8))
PRIMARY_PLATFORM = "darwin"
PLATFORM_OUT_RE = re.compile(r"(?:\.(?:darwin|linux))?\.out$")
MAX_LINES = 60
UNLIMITED_TIER = 7
MAGIC = "x2-expect 1"

TIER_RE = re.compile(r"# tier: ([1-7])")
FEATURES_RE = re.compile(r"# features: ([a-z0-9_.-]+(?:, [a-z0-9_.-]+)*)")
EXPECT_RE = re.compile(r"# expect: (stdout|error: ([A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*))")
XFAIL_RE = re.compile(r"# xfail: (\S.*)")
HEADER_FORMS = (
    "# tier: <1-7>",
    "# features: <tag>, <tag>, ...   (lowercase tags: a-z 0-9 _ . -)",
    "# expect: stdout   or   # expect: error: <ExceptionType>",
    "# xfail: <reason>   (optional)",
)


class HeaderError(Exception):
    """A missing or malformed header line."""


class ExpectationError(Exception):
    """An unreadable expectation file."""


@dataclass(frozen=True)
class Header:
    """The parsed header of one test file."""

    tier: int
    features: tuple[str, ...]
    error: str | None
    xfail: str | None


def parse_header(text: str) -> Header:
    """Parse the header lines that must open every test file, in this order: tier, features, expect, [xfail]."""
    lines = text.splitlines()

    def line(index: int, pattern: re.Pattern[str], form: str) -> re.Match[str]:
        found = pattern.fullmatch(lines[index].rstrip()) if index < len(lines) else None
        if found is None:
            seen = lines[index] if index < len(lines) else "end of file"
            raise HeaderError(f"line {index + 1}: expected `{form}`, found {seen!r}")
        return found

    tier = line(0, TIER_RE, HEADER_FORMS[0])
    features = line(1, FEATURES_RE, HEADER_FORMS[1])
    expect = line(2, EXPECT_RE, HEADER_FORMS[2])
    xfail = XFAIL_RE.fullmatch(lines[3].rstrip()) if len(lines) > 3 else None
    if xfail is None and len(lines) > 3 and lines[3].startswith("# xfail"):
        raise HeaderError(f"line 4: expected `{HEADER_FORMS[3]}`, found {lines[3]!r}")
    return Header(
        tier=int(tier.group(1)),
        features=tuple(features.group(1).split(", ")),
        error=expect.group(2),
        xfail=xfail.group(1) if xfail else None,
    )


def tier_of(path: Path) -> int | None:
    """The tier a test belongs to by location (``corpus/t<N>/…``), or None outside the tiers."""
    try:
        parts = path.resolve().relative_to(CORPUS).parts
    except ValueError:
        return None
    if len(parts) >= 2 and re.fullmatch(r"t[1-7]", parts[0]):
        return int(parts[0][1:])
    return None


def is_test(path: Path) -> bool:
    """Whether ``path`` is a program test: a ``.py`` under a tier whose name does not start with ``_``."""
    return path.suffix == ".py" and not path.name.startswith("_") and tier_of(path) is not None


def tier_dir(tier: int) -> Path:
    """Directory of a tier."""
    return CORPUS / f"t{tier}"


def discover(targets: list[str]) -> list[Path]:
    """Test files named by ``targets`` (tiers like ``1``/``t1``, files or directories); all tiers when empty."""
    found: set[Path] = set()
    for target in targets or [str(t) for t in TIERS]:
        tier = re.fullmatch(r"[tT]?([1-7])", target)
        path = tier_dir(int(tier.group(1))) if tier else Path(target)
        if not path.is_absolute():
            path = (ROOT / path) if not path.exists() else path.resolve()
        if path.is_dir():
            found.update(p.resolve() for p in path.rglob("*.py") if is_test(p))
        elif path.is_file():
            if not is_test(path):
                raise SystemExit(f"error: {target} is not a test (corpus/t<1-7>/**/*.py, not starting with _)")
            found.add(path.resolve())
        elif not tier:
            raise SystemExit(f"error: no such test file, directory or tier: {target}")
    return sorted(found, key=rel)


def expectation_path(test: Path) -> Path:
    """The expectation file a test is compared with on this platform: its platform file when one exists."""
    specific = platform_expectation_path(test)
    return specific if specific.exists() else test.with_suffix(".out")


def platform_expectation_path(test: Path) -> Path:
    """This platform's own expectation file of a test (``name.linux.out``), for platforms other than the primary."""
    return test.with_suffix(f".{sys.platform}.out")


def test_of_expectation(out: Path) -> Path:
    """The test an expectation file (``name.out`` or ``name.<platform>.out``) belongs to."""
    return out.with_name(PLATFORM_OUT_RE.sub(".py", out.name))


def source_hash(test: Path) -> str:
    """SHA-256 of the test file's bytes."""
    return hashlib.sha256(test.read_bytes()).hexdigest()


@dataclass(frozen=True)
class Expectation:
    """What the oracle produced for a test: stdout bytes, exit status, uncaught exception type."""

    source: str
    exit: int
    exception: str | None
    stdout: bytes

    def encode(self) -> bytes:
        """Serialize in the ``x2-expect 1`` format."""
        head = (f"{MAGIC}\nsource {self.source}\nexit {self.exit}\n"
                f"exception {self.exception or '-'}\nstdout {len(self.stdout)}\n")
        return head.encode("ascii") + self.stdout

    @staticmethod
    def decode(data: bytes) -> "Expectation":
        """Parse the ``x2-expect 1`` format, rejecting anything malformed."""
        fields: list[str] = []
        rest = data
        for key in ("", "source", "exit", "exception", "stdout"):
            line, newline, rest = rest.partition(b"\n")
            if not newline:
                raise ExpectationError("truncated header")
            text = line.decode("ascii", "replace")
            if not key:
                if text != MAGIC:
                    raise ExpectationError(f"first line must be {MAGIC!r}")
                continue
            name, _, value = text.partition(" ")
            if name != key or not value:
                raise ExpectationError(f"expected a `{key} <value>` line, found {text!r}")
            fields.append(value)
        source, exit_text, exception, size_text = fields
        if not re.fullmatch(r"[0-9a-f]{64}", source):
            raise ExpectationError("source must be a sha256 hex digest")
        if not re.fullmatch(r"-?[0-9]+", exit_text) or not size_text.isdigit():
            raise ExpectationError("exit and stdout must be integers")
        if int(size_text) != len(rest):
            raise ExpectationError(f"stdout declares {size_text} bytes but {len(rest)} follow")
        return Expectation(source, int(exit_text), None if exception == "-" else exception, rest)
