"""Behavior of isolated and shared benchmark samples."""

import sys
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path

import bench
import counters
import oracle
from micro_worker import Program, RUNTIMES, Worker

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
            for metric in ("wall", "instructions"):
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


if __name__ == "__main__":
    unittest.main()
