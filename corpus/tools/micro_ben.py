"""Prepare the ben-chmarks.com data structure suite (https://ben-chmarks.com/gemini-neon) for the
micro runner.

The site times nine data structures that gemini-4-neon wrote in eleven languages, each called by
the benchmark's own driver: one canonical driver ported line for line to every language. This
module pins the Python drivers and gemini-4-neon's Python solutions by SHA-256, and makes one row
per test case: ``driver.py CASE N 1 1``, a discarded warm-up repetition and then one timed
repetition at the published entry count ``N`` (times ``scale``), in a fresh process for every
check and sample as the site runs each case, so no case inherits another's JIT state (traces,
flushes, budgets). A driver times only its loop of operations, with ``time.perf_counter_ns``, and
prints that duration beside checksums of the results; the row reports the timed repetition's
duration and checks the rest against the oracle's. The JavaScript drivers are ES modules, which
micro's CommonJS node worker cannot run, so the suite is Python only.
"""

import re
from dataclasses import dataclass

import corpus_cache
import oracle
from micro_worker import Program, WorkerError

SITE = "https://ben-chmarks.com/benchmarks"
MODEL = "gemini-4-neon_high"
CACHE = oracle.ROOT / "target" / "corpus-cache" / "ben" / MODEL
# The duration in a driver's line per repetition, ``{"case":…,"warmup":false,"ops":1000,"ns":12345,…}``.
NS = re.compile(rb'"ns":(\d+),')
TIMED = re.compile(rb'"warmup":false,"ops":\d+,"ns":(\d+),')


@dataclass(frozen=True)
class Structure:
    """A data structure as published: entry count, the driver's cases in order, and the SHA-256 of
    ``lang/python/driver.py`` and of the model's solution."""

    entries: int
    cases: tuple[str, ...]
    driver: str
    solution: str


STRUCTURES = {
    "btree": Structure(
        4_000_000,
        ("insert_sequential", "insert_random", "get_hit", "get_miss", "range_short", "range_long",
         "delete_random", "delete_sequential", "mixed", "churn"),
        "774ff2a1286992c03cc0ab22b1f325a45a2afcc05c56d2bf41ad0d229f101a81",
        "9c508b97057f9d0e99b4f4de23d6f645ac4d1f79e4a40c4414511c768cb7de6e"),
    "dlist": Structure(
        3_000_000,
        ("push_back", "insert_random", "traverse", "traverse_sequential", "remove_random",
         "move_to_front", "queue", "josephus", "deque", "mixed"),
        "faa4a8c77796a877249384083de83d334837236c2c09175855da083c92bda25b",
        "f33880c7b135c41a49cda7627b8fde42e0e209bcf785e7be2a107c848d51bc90"),
    "hashmap": Structure(
        2_000_000,
        ("insert", "update", "get_hit", "get_miss", "get_dense", "scan", "delete_half", "delete_all",
         "mixed", "churn"),
        "cb6bac4a6cea5bfd978d167c43f6f8586620681cb1654da48610d0963abe2a9d",
        "c28e60050c4aca96f4562aa210ac04bc181bc9927ccfac885fb533faf7ff6f78"),
    "heap": Structure(
        3_000_000,
        ("push_random", "push_descending", "build", "pop_all", "hold", "replace", "merge", "top_k",
         "sort_blocks", "mixed"),
        "59e392e86e68be14a227c0e9288e28a32a49f99328d53cf895540eae887c54d1",
        "196fc6f14620c8b8fb694313f3073df9c80d10c57657da15d4ff386afa16474d"),
    "radix": Structure(
        1_500_000,
        ("insert", "get_hit", "get_miss", "longest_prefix", "prefix_count", "autocomplete", "scan",
         "remove", "mixed", "churn"),
        "2e2355b1962cbc9500e1f705299a1201555d54dcfc8f06c3aef80aa8c3a9a1bd",
        "faff8038f8708a0e0c37bad4afee6a4fd5db773c9381206362c7d64f856e3d95"),
    "rbtree": Structure(
        1_500_000,
        ("insert_sequential", "insert_random", "get_hit", "get_miss", "range_short", "range_long",
         "delete_random", "delete_sequential", "mixed", "churn"),
        "0d5e47f52879e224d73691922a5c408b4c69a634b58d408d42e044af1e9935a1",
        "752048657973169b61592876adc27fa8e30c2717ecea16a0080b581fea53cc17"),
    "rtree": Structure(
        400_000,
        ("insert_random", "insert_sorted", "search_small", "search_large", "search_miss", "point",
         "nearest", "remove", "move", "mixed"),
        "d1a26087ce566e1ccd26c8ea6845a2288c2d03ad97a68a6aa95a0d005b8365bc",
        "000374af52a8374974b5389dba537cd90a595905d23eae5ca9e8a23bf7d3a62e"),
    "skiplist": Structure(
        1_250_000,
        ("insert_sequential", "insert_random", "get_hit", "get_miss", "range_short", "range_long",
         "delete_random", "delete_sequential", "mixed", "churn"),
        "90669c379d76b81510fb8f9bd30de14c9108c3a2a3dce3972d1880e38be7d996",
        "004199b3c46b5f9a397b3bf50db29e51fa1a9842a2b71b964d0f0efd858ef961"),
    "unionfind": Structure(
        4_000_000,
        ("random_unions", "chain", "pairwise", "find_deep", "connected_same", "connected_random",
         "set_size", "percolation", "kruskal_small", "mixed_small"),
        "f847748ae1b025a3f5411950a76b1e1fdc654046b22f4600f775d8c41a68a57d",
        "ebc369cdbe039e41152481556b2d6dda60b0984107250d431661d99bc51b8aa3"),
}


def timed_region(stdout: bytes) -> tuple[int, bytes]:
    """The duration a driver reports for its one timed repetition, and its report without any
    repetition's duration."""
    durations = TIMED.findall(stdout)
    if len(durations) != 1:
        raise WorkerError("no time", f"expected one timed repetition, printed {stdout[:200]!r}")
    return int(durations[0]), NS.sub(b"", stdout)


def programs(names: list[str], langs: list[str], scale: float) -> list[Program]:
    """Select structures (or ``structure/case``), all of them when ``names`` is empty, at ``scale``
    times the published entry counts, preparing only their files."""
    if missing := [lang for lang in langs if lang != "py"]:
        oracle.die(f"--ben has no {', '.join(missing)} programs; it has py")
    requests = [] if names else [(label, structure.cases) for label, structure in STRUCTURES.items()]
    for name in names:
        label, slash, case = name.partition("/")
        structure = STRUCTURES.get(label)
        if structure is None:
            oracle.die(f"unknown --ben structure {label!r}; choose from {', '.join(STRUCTURES)}")
        if slash and case not in structure.cases:
            oracle.die(f"--ben {label} has no case {case!r}; choose from {', '.join(structure.cases)}")
        requests.append((label, (case,) if slash else structure.cases))

    selected = []
    for label, cases in requests:
        structure = STRUCTURES[label]
        directory = CACHE / label
        corpus_cache.fetch(f"{SITE}/{label}/solutions/{MODEL}/python/{label}.py",
                           directory / f"{label}.py", structure.solution)
        driver = corpus_cache.fetch(f"{SITE}/{label}/lang/python/driver.py", directory / "driver.py",
                                    structure.driver)
        n = str(max(1, round(structure.entries * scale)))
        selected += [Program(f"{label}/{case}", driver, args=(case, n, "1", "1"), cwd=directory,
                             fresh_worker=True, timing=timed_region) for case in cases]
    return selected
