"""Reject program tests whose output could differ between CPython and x2 for reasons outside the language.

Usage: lint.py [TIER|PATH ...]      (default: every tier)

Checks (PLAN.md §3.2): header lines; at most 60 lines outside t7; and, on the
AST, ``id()``, ``hash()`` of non-numbers whose value can be printed, ``is`` on
numbers or strings, ``sys.getrefcount``/``sys.getsizeof``, ``__del__``,
``weakref``/``gc``, wall-clock time, unseeded or OS randomness, process ids,
and printing a set/frozenset (or turning one into an ordered sequence) directly.
Default object reprs (``<… at 0x…>``) are caught on the output by ``bless.py``.
Also reports ``.out`` files with no test next to them. Exit 1 when anything is found.
"""

import argparse
import ast
import sys
from pathlib import Path

import oracle
from testfile import (HEADER_FORMS, MAX_LINES, TIERS, UNLIMITED_TIER, HeaderError, discover,
                      is_test, parse_header, test_of_expectation, tier_dir, tier_of)

BANNED_MODULES = {
    "gc": "gc calls depend on the collector (PLAN §3.2)",
    "weakref": "weakref timing depends on the collector (PLAN §3.2)",
    "_weakref": "weakref timing depends on the collector (PLAN §3.2)",
    "secrets": "OS randomness is not reproducible",
    "tracemalloc": "allocation tracking is implementation-specific",
}
WALL_CLOCK = {
    "time.time", "time.time_ns", "time.perf_counter", "time.perf_counter_ns", "time.monotonic",
    "time.monotonic_ns", "time.process_time", "time.process_time_ns", "time.thread_time",
    "time.thread_time_ns", "time.clock_gettime", "time.clock_gettime_ns", "time.sleep", "os.times",
    "datetime.datetime.now", "datetime.datetime.today", "datetime.datetime.utcnow",
    "datetime.date.today",
}
# These read the clock only when called without a time argument.
WALL_CLOCK_WITHOUT_ARGS = {"time.localtime", "time.gmtime", "time.ctime", "time.asctime", "time.strftime"}
NONDETERMINISTIC = {
    "sys.getrefcount": "sys.getrefcount is refcount-visible behaviour (PLAN §3.2)",
    "sys.getsizeof": "object sizes are implementation-specific",
    "os.urandom": "OS randomness is not reproducible",
    "os.getrandom": "OS randomness is not reproducible",
    "random.SystemRandom": "OS randomness is not reproducible",
    "uuid.uuid1": "uuid1/uuid4 are not reproducible",
    "uuid.uuid4": "uuid1/uuid4 are not reproducible",
    "os.getpid": "process ids differ between runs",
    "os.getppid": "process ids differ between runs",
}
SET_CONSTRUCTORS = {"set", "frozenset"}
SET_METHODS = {"union", "intersection", "difference", "symmetric_difference", "copy"}
SET_OPERATORS = (ast.BitOr, ast.BitAnd, ast.Sub, ast.BitXor)
VIEW_METHODS = {"keys", "items"}
TEXT_SINKS = {"str", "repr", "ascii", "format"}
ORDERING_SINKS = {"list", "tuple", "enumerate", "zip", "iter", "reversed"}
ORDER_FREE_CONSUMERS = {"sorted", "set", "frozenset", "len", "sum", "min", "max", "any", "all"}
VALUE_PRODUCERS = {"int", "float", "complex", "str", "bytes", "repr", "format", "len", "abs", "round",
                   "ord", "chr", "hex", "oct", "bin", "sum", "ascii"}


def qualified(node: ast.expr, aliases: dict[str, str], bound: set[str]) -> str | None:
    """Dotted name an expression refers to: imports resolved through aliases, unbound names as builtins."""
    if isinstance(node, ast.Name):
        if node.id in aliases:
            return aliases[node.id]
        return None if node.id in bound else node.id
    if isinstance(node, ast.Attribute):
        base = qualified(node.value, aliases, bound)
        return f"{base}.{node.attr}" if base else None
    return None


def is_numeric_literal(node: ast.expr) -> bool:
    """A number written in the source, possibly signed or combined arithmetically with other numbers."""
    if isinstance(node, ast.Constant):
        return isinstance(node.value, (int, float, complex)) and not isinstance(node.value, bool)
    if isinstance(node, ast.UnaryOp):
        return is_numeric_literal(node.operand)
    if isinstance(node, ast.BinOp):
        return is_numeric_literal(node.left) and is_numeric_literal(node.right)
    return False


class Linter(ast.NodeVisitor):
    """Collects problems in one parsed test file."""

    def __init__(self, tree: ast.Module) -> None:
        self.problems: list[tuple[int, str]] = []
        self.aliases: dict[str, str] = {}
        self.bound: set[str] = set()
        self.parents: dict[ast.AST, ast.AST] = {}
        for node in ast.walk(tree):
            for child in ast.iter_child_nodes(node):
                self.parents[child] = node
            self.collect_binding(node)
        self.set_names = self.infer_set_names(tree)
        self.seeded = any(
            isinstance(node, ast.Call) and node.args and self.name(node.func) == "random.seed"
            for node in ast.walk(tree)
        )

    def collect_binding(self, node: ast.AST) -> None:
        """Record import aliases and every other name the file binds (which then shadows a builtin)."""
        if isinstance(node, ast.Import):
            for alias in node.names:
                top = alias.name.partition(".")[0]
                self.aliases[alias.asname or top] = alias.name if alias.asname else top
        elif isinstance(node, ast.ImportFrom) and node.module and node.level == 0:
            for alias in node.names:
                if alias.name != "*":
                    self.aliases[alias.asname or alias.name] = f"{node.module}.{alias.name}"
        elif isinstance(node, ast.Name) and isinstance(node.ctx, (ast.Store, ast.Del)):
            self.bound.add(node.id)
        elif isinstance(node, ast.arg):
            self.bound.add(node.arg)
        elif isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            self.bound.add(node.name)

    def name(self, node: ast.expr) -> str | None:
        """Qualified name of ``node`` in this file."""
        return qualified(node, self.aliases, self.bound - self.aliases.keys())

    def infer_set_names(self, tree: ast.Module) -> set[str]:
        """Names assigned a set-valued expression anywhere in the file (a deliberate over-approximation)."""
        names: set[str] = set()
        assignments = [(target.id, node.value) for node in ast.walk(tree) if isinstance(node, ast.Assign)
                       for target in node.targets if isinstance(target, ast.Name)]
        assignments += [(node.target.id, node.value) for node in ast.walk(tree)
                        if isinstance(node, (ast.AnnAssign, ast.NamedExpr)) and node.value is not None
                        and isinstance(node.target, ast.Name)]
        changed = True
        while changed:
            changed = False
            for target, value in assignments:
                if target not in names and self.is_set(value, names):
                    names.add(target)
                    changed = True
        return names

    def is_set(self, node: ast.expr, names: set[str] | None = None) -> bool:
        """Whether ``node`` evaluates to a set or frozenset as far as the file shows."""
        names = self.set_names if names is None else names
        match node:
            case ast.Set() | ast.SetComp():
                return True
            case ast.Name(id=ident):
                return ident in names
            case ast.Call(func=ast.Attribute(attr=attr, value=receiver)) if attr in SET_METHODS:
                return self.is_set(receiver, names)
            case ast.Call(func=func):
                return self.name(func) in SET_CONSTRUCTORS
            case ast.BinOp(op=op, left=left, right=right) if isinstance(op, SET_OPERATORS):
                return any(self.is_set(side, names) or self.is_view(side) for side in (left, right))
            case ast.IfExp(body=body, orelse=orelse):
                return self.is_set(body, names) or self.is_set(orelse, names)
        return False

    @staticmethod
    def is_view(node: ast.expr) -> bool:
        """A ``.keys()``/``.items()`` view, which turns into a set under ``| & - ^``."""
        return (isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute)
                and node.func.attr in VIEW_METHODS and not node.args)

    def holds_set(self, node: ast.expr) -> bool:
        """A set, or a list/tuple/dict display or starred item containing one."""
        if self.is_set(node):
            return True
        if isinstance(node, (ast.List, ast.Tuple)):
            return any(self.holds_set(item) for item in node.elts)
        if isinstance(node, ast.Dict):
            return any(self.holds_set(item) for item in [*node.values, *filter(None, node.keys)])
        if isinstance(node, ast.Starred):
            return self.holds_set(node.value)
        return False

    def report(self, node: ast.AST, message: str) -> None:
        """Record a problem at ``node``'s line."""
        self.problems.append((getattr(node, "lineno", 0), message))

    def visit_Import(self, node: ast.Import) -> None:
        for alias in node.names:
            self.check_module(node, alias.name)

    def visit_ImportFrom(self, node: ast.ImportFrom) -> None:
        if node.module and node.level == 0:
            self.check_module(node, node.module)
            for alias in node.names:
                self.check_reference(node, f"{node.module}.{alias.name}")

    def check_module(self, node: ast.AST, module: str) -> None:
        """Reject importing a banned module."""
        top = module.partition(".")[0]
        if top in BANNED_MODULES:
            self.report(node, f"import of `{top}`: {BANNED_MODULES[top]}")

    def check_reference(self, node: ast.AST, name: str) -> None:
        """Reject a reference to a wall-clock or otherwise non-reproducible function."""
        if name in WALL_CLOCK:
            self.report(node, f"`{name}` reads wall-clock time or depends on timing (PLAN §3.2)")
        elif name in NONDETERMINISTIC:
            self.report(node, f"`{name}`: {NONDETERMINISTIC[name]}")

    def visit_Attribute(self, node: ast.Attribute) -> None:
        name = self.name(node)
        if name is not None and not isinstance(self.parents.get(node), ast.Attribute):
            self.check_reference(node, name)
        self.generic_visit(node)

    def visit_FunctionDef(self, node: ast.FunctionDef) -> None:
        if node.name == "__del__":
            self.report(node, "`__del__`: finalizer timing depends on the collector (PLAN §3.2)")
        self.generic_visit(node)

    visit_AsyncFunctionDef = visit_FunctionDef

    def visit_Compare(self, node: ast.Compare) -> None:
        operands = [node.left, *node.comparators]
        for index, op in enumerate(node.ops):
            if isinstance(op, (ast.Is, ast.IsNot)) and any(
                    self.is_value_object(side) for side in operands[index:index + 2]):
                self.report(node, "`is` on a number or string: identity of equal values differs (PLAN §2.2 V6)")
        self.generic_visit(node)

    def is_value_object(self, node: ast.expr) -> bool:
        """A number or string whose identity is unspecified."""
        if isinstance(node, ast.Constant):
            return isinstance(node.value, (int, float, complex, str, bytes)) and not isinstance(node.value, bool)
        if isinstance(node, (ast.JoinedStr, ast.BinOp)) or is_numeric_literal(node):
            return True
        return isinstance(node, ast.Call) and self.name(node.func) in VALUE_PRODUCERS

    def visit_Call(self, node: ast.Call) -> None:
        name = self.name(node.func)
        if name == "id":
            self.report(node, "`id()`: object ids differ between implementations (PLAN §3.2)")
        elif name == "hash":
            self.check_hash(node)
        elif name == "print":
            self.check_printed(node, [*node.args, *(kw.value for kw in node.keywords if kw.arg is None)])
        elif name in TEXT_SINKS and node.args:
            self.check_printed(node, node.args[:1])
        elif name in ORDERING_SINKS and any(self.is_set(arg) for arg in node.args):
            self.report(node, f"`{name}()` of a set exposes set iteration order; use sorted(...)")
        elif name in WALL_CLOCK_WITHOUT_ARGS and len(node.args) < (2 if name == "time.strftime" else 1):
            self.report(node, f"`{name}()` without a time argument reads the wall clock (PLAN §3.2)")
        elif name and name.startswith("random."):
            self.check_random(node, name)
        elif isinstance(node.func, ast.Attribute):
            self.check_method(node)
        self.generic_visit(node)

    def check_hash(self, node: ast.Call) -> None:
        """``hash(x)`` is fine for numbers, or when only compared; anything else may print a salted or address hash."""
        literal = len(node.args) == 1 and is_numeric_literal(node.args[0])
        if not literal and not isinstance(self.parents.get(node), ast.Compare):
            self.report(node, "`hash()` of a non-number whose value can be printed (PLAN §3.2); "
                              "compare hashes instead of printing them")

    def check_random(self, node: ast.Call, name: str) -> None:
        """Randomness must come from an explicitly seeded generator."""
        if name in ("random.Random", "random.seed"):
            if not node.args:
                self.report(node, f"`{name}()` without a seed is not reproducible (PLAN §3.2)")
        elif not self.seeded:
            self.report(node, f"`{name}()` without a `random.seed(<value>)` call is unseeded (PLAN §3.2)")

    def check_method(self, node: ast.Call) -> None:
        """Set ``.pop()`` and ``str.join(set)`` expose iteration order; ``"...".format(set)`` prints a set."""
        func = node.func
        assert isinstance(func, ast.Attribute)
        if func.attr == "pop" and not node.args and self.is_set(func.value):
            self.report(node, "`set.pop()` returns an arbitrary element")
        elif func.attr == "join" and any(self.is_set(arg) for arg in node.args):
            self.report(node, "`join()` over a set exposes set iteration order; use sorted(...)")
        elif func.attr == "format" and isinstance(func.value, ast.Constant):
            self.check_printed(node, [*node.args, *(kw.value for kw in node.keywords)])

    def check_printed(self, node: ast.AST, values: list[ast.expr]) -> None:
        """Values converted to text must not contain a set."""
        if any(self.holds_set(value) for value in values):
            self.report(node, "printing a set/frozenset directly; print sorted(s) instead (PLAN §3.2)")

    def visit_FormattedValue(self, node: ast.FormattedValue) -> None:
        self.check_printed(node, [node.value])
        self.generic_visit(node)

    def visit_Interpolation(self, node: ast.AST) -> None:
        self.check_printed(node, [node.value])
        self.generic_visit(node)

    def visit_BinOp(self, node: ast.BinOp) -> None:
        if isinstance(node.op, ast.Mod) and isinstance(node.left, ast.Constant) and isinstance(node.left.value, str):
            self.check_printed(node, [node.right])
        self.generic_visit(node)

    def visit_For(self, node: ast.For) -> None:
        if self.is_set(node.iter):
            self.report(node, "`for` over a set exposes set iteration order; iterate over sorted(s)")
        self.generic_visit(node)

    visit_AsyncFor = visit_For

    def visit_comprehension(self, node: ast.comprehension) -> None:
        owner = self.parents.get(node)
        consumer = self.parents.get(owner) if isinstance(owner, ast.GeneratorExp) else None
        order_free = (isinstance(owner, ast.SetComp) or isinstance(consumer, ast.Call)
                      and self.name(consumer.func) in ORDER_FREE_CONSUMERS)
        if self.is_set(node.iter) and not order_free:
            self.report(node.iter, "comprehension over a set exposes set iteration order; use sorted(s)")
        self.generic_visit(node)


def lint_source(path: Path, text: str) -> list[str]:
    """Problems in one test's source text, each as ``path:line: message``."""
    shown = oracle.rel(path)
    problems: list[str] = []
    try:
        header = parse_header(text)
    except HeaderError as err:
        problems.append(f"{shown}: header {err}; the file must open with:\n    " + "\n    ".join(HEADER_FORMS))
        header = None
    tier = tier_of(path)
    if header is not None and tier is not None and header.tier != tier:
        problems.append(f"{shown}:1: `# tier: {header.tier}` but the file is in t{tier}")
    line_count = len(text.splitlines())
    if tier != UNLIMITED_TIER and line_count > MAX_LINES:
        problems.append(f"{shown}: {line_count} lines; tests outside t7 hold one behaviour in at most {MAX_LINES}")
    try:
        tree = ast.parse(text, filename=shown)
    except SyntaxError as err:
        problems.append(f"{shown}:{err.lineno}: does not parse: {err.msg}")
        return problems
    linter = Linter(tree)
    linter.visit(tree)
    problems += [f"{shown}:{line}: {message}" for line, message in sorted(set(linter.problems))]
    return problems


def lint_file(path: Path) -> list[str]:
    """Problems in one test file."""
    try:
        text = path.read_bytes().decode("utf-8")
    except UnicodeDecodeError:
        return [f"{oracle.rel(path)}: not valid UTF-8"]
    return lint_source(path, text)


def orphans(tests: list[Path], targets: list[str]) -> list[str]:
    """``.out`` files in the scanned tiers with no test next to them."""
    dirs = {tier_dir(int(t.lstrip("tT"))) for t in targets if t.lstrip("tT").isdigit()} if targets else {
        tier_dir(t) for t in TIERS}
    dirs |= {test.parent for test in tests}
    found = set()
    for folder in dirs:
        if folder.is_dir():
            for out in folder.rglob("*.out"):
                test = test_of_expectation(out)
                if not (test.exists() and is_test(test)):
                    found.add(f"{oracle.rel(out)}: expectation without a test next to it; delete it")
    return sorted(found)


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Lint corpus program tests (PLAN.md §3.2).")
    parser.add_argument("targets", nargs="*", help="tiers (1-7 or t1-t7), files or directories")
    args = parser.parse_args()
    tests = discover(args.targets)
    problems = [problem for test in tests for problem in lint_file(test)]
    problems += orphans(tests, args.targets)
    for problem in problems:
        print(problem)
    print(f"lint: {len(tests)} files, {len(problems)} problems")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
