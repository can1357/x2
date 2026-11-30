"""Behavior of isolated and shared benchmark samples."""

import sys
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path

import bench
import counters
import oracle
from micro_worker import Program, RUNTIMES, Worker, WorkerError

X2 = oracle.ROOT / "target/release/x2"
# A loop of N iterations in each language: its instruction count grows with N.
LOOPS = {".py": "total = 0\nfor i in range({n}):\n    total += i\nprint(total)\n",
         ".cjs": "let total = 0; for (let i = 0; i < {n}; i++) total += i; console.log(total)\n"}


class WorkerIsolation(unittest.TestCase):
    @unittest.skipUnless(RUNTIMES["node"].executable, "node is not installed")
    def test_fresh_js_samples_leave_the_warm_isolate_untouched(self):
        source = b"globalThis.seen = (globalThis.seen || 0) + 1; console.log(globalThis.seen)"
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "counter.cjs"
            path.write_bytes(source)
            shared = Program("counter", path, cwd=path.parent)
            fresh = replace(shared, fresh_worker=True)
            oracle = bench.Impl("oracle", [], [])
            for metric in ("wall", "cpu", "instructions"):
                if metric == "instructions" and counters.unavailable():
                    continue
                with self.subTest(metric=metric), Worker(oracle, shared, metric, js="node") as worker:
                    outputs = [worker.sample(row, source, 10).stdout
                               for row in (shared, shared, fresh, fresh, shared)]
                    self.assertEqual(outputs, [b"1\n", b"2\n", b"1\n", b"1\n", b"3\n"])


@unittest.skipIf(counters.unavailable(), counters.unavailable())
class InstructionCounts(unittest.TestCase):
    def assert_counts_follow_the_loop(self, suffix: str, impl: bench.Impl, jitless: bool = False) -> None:
        """Execution counts grow with the loop and repeat closely; compilation counts are positive
        and far smaller; fresh workers count too."""
        with tempfile.TemporaryDirectory() as directory:
            samples = {}
            for n in (10_000, 1_000_000):
                path = Path(directory) / f"loop{n}{suffix}"
                source = LOOPS[suffix].format(n=n).encode()
                path.write_bytes(source)
                shared = Program(path.stem, path, cwd=path.parent)
                with Worker(impl, shared, "instructions", js="node", jitless=jitless) as worker:
                    got = [worker.sample(row, source, 30)
                           for row in (shared, shared, shared, replace(shared, fresh_worker=True))]
                self.assertEqual({sample.stdout for sample in got}, {f"{n * (n - 1) // 2}\n".encode()})
                samples[n] = got[1:]
            small, large = samples[10_000][0], samples[1_000_000][0]
            self.assertGreater(small.parse_cost, 0)
            self.assertGreater(large.eval_cost, 10 * small.eval_cost)
            self.assertLess(large.parse_cost, large.eval_cost / 10)
            warm, again, fresh = samples[1_000_000]
            self.assertAlmostEqual(again.eval_cost / warm.eval_cost, 1, delta=0.05)
            self.assertGreater(fresh.eval_cost, 10 * small.eval_cost)  # cold: no warm JIT or caches

    def test_python_worker(self):
        self.assert_counts_follow_the_loop(".py", bench.Impl("oracle", [sys.executable], []))

    @unittest.skipUnless(X2.is_file(), f"{X2} is not built")
    def test_x2_runs_python_and_javascript(self):
        for suffix in LOOPS:
            with self.subTest(suffix=suffix):
                self.assert_counts_follow_the_loop(suffix, bench.make_impls("static", str(X2))[0])

    @unittest.skipUnless(RUNTIMES["node"].executable, "node is not installed")
    def test_node_worker(self):
        # Jitless, as interpreted x2 is compared: V8's JIT would make a short loop's count mostly
        # the run's fixed overhead, and tier up on other threads at varying times.
        self.assert_counts_follow_the_loop(".cjs", bench.Impl("oracle", [], []), jitless=True)


# A self-timing program as micro_ben's drivers are: a warm-up and a timed repetition, each between
# two calls of perf_counter_ns imported by name, the timed one N times longer.
TIMED = """from time import perf_counter_ns
for reps in (1, {n}):
    t0 = perf_counter_ns()
    total = 0
    for i in range(reps * 20_000):
        total += i
    print(f'"ns":{{perf_counter_ns() - t0}},total={{total}}')
"""


def timed_region(stdout: bytes) -> tuple[int, bytes]:
    lines = stdout.splitlines(keepends=True)
    return int(lines[-1].split(b",")[0].split(b":")[1]), b"".join(line.split(b",")[1] for line in lines)


class SelfTiming(unittest.TestCase):
    def sample(self, metric: str, n: int, fresh: bool = False):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "timed.py"
            source = TIMED.format(n=n).encode()
            path.write_bytes(source)
            program = Program("timed", path, cwd=path.parent, fresh_worker=fresh, timing=timed_region)
            with Worker(bench.Impl("oracle", [sys.executable], []), program, metric, js="node") as worker:
                return worker.sample(program, source, 30)

    @unittest.skipIf(counters.unavailable(), counters.unavailable())
    def test_counts_the_last_region(self):
        """The timed repetition's count follows its size, excludes the warm-up and the rest of the
        run, and the reported durations are stripped from the output."""
        small, large = self.sample("instructions", 5), self.sample("instructions", 50, fresh=True)
        self.assertEqual(small.stdout, f"total={20_000 * 19_999 // 2}\ntotal={100_000 * 99_999 // 2}\n".encode())
        self.assertEqual(small.eval_cost, small.region_cost)
        self.assertAlmostEqual(large.region_cost / small.region_cost, 10, delta=1.5)

    def test_cpu_clock_replaces_the_programs_clock(self):
        got = self.sample("cpu", 50)
        self.assertGreater(got.eval_cost, 0)
        self.assertIsNone(got.region_cost)


class ChildCpu(unittest.TestCase):
    def test_cpu_includes_reaped_children(self):
        """CPU time charges the work of a joined child process to the run; wall and the counter
        alone would not see it (the parent sleeps meanwhile)."""
        source = (b"import os\npid = os.fork()\nif pid == 0:\n    total = 0\n"
                  b"    for i in range(3_000_000):\n        total += i\n    os._exit(0)\n"
                  b"os.waitpid(pid, 0)\nprint('done')\n")
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "child.py"
            path.write_bytes(source)
            program = Program("child", path, cwd=path.parent, fresh_worker=True)
            with Worker(bench.Impl("oracle", [sys.executable], []), program, "cpu", js="node") as worker:
                got = worker.sample(program, source, 30)
        self.assertEqual(got.stdout, b"done\n")
        self.assertGreater(got.eval_cost, 20_000_000)  # 3M additions: tens of milliseconds


class ColdStart(unittest.TestCase):
    def sample(self, worker: Worker, directory: str, name: str, source: str):
        path = Path(directory) / f"import_{name}.py"
        path.write_text(source)
        program = Program(path.stem, path, cwd=path.parent, cold_start=True)
        return worker.sample(program, path.read_bytes(), 60)

    def test_imports_are_cold_and_charged_beyond_the_bare_start(self):
        """A cold-start row pays for modules the worker itself has imported (json, multiprocessing):
        importing them costs far more than an empty program, whose cost is little beyond the
        bare start; a failed run is an error."""
        metric = "cpu" if counters.unavailable() else "instructions"
        impl = bench.Impl("oracle", [sys.executable], [])
        with tempfile.TemporaryDirectory() as directory, \
                Worker(impl, Program("cold", Path(directory) / "x.py"), metric, js="node") as worker:
            empty = self.sample(worker, directory, "empty", "print('ok')\n")
            heavy = self.sample(worker, directory, "heavy", "import json, multiprocessing.pool, asyncio\nprint('ok')\n")
            with self.assertRaises(WorkerError):
                self.sample(worker, directory, "failing", "raise SystemExit(3)\n")
        self.assertEqual((empty.stdout, heavy.stdout), (b"ok\n", b"ok\n"))
        self.assertEqual((empty.parse_cost, heavy.parse_cost), (0, 0))
        self.assertGreater(heavy.eval_cost, 3 * empty.eval_cost)


if __name__ == "__main__":
    unittest.main()
