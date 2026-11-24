"""Behavior of isolated and shared benchmark samples."""

import tempfile
import unittest
from dataclasses import replace
from pathlib import Path

import bench
from micro_worker import Program, RUNTIMES, Worker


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
            with Worker(oracle, shared, "wall", js="node") as worker:
                outputs = [worker.sample(row, source, 10).stdout for row in (shared, shared, fresh, fresh, shared)]
        self.assertEqual(outputs, [b"1\n", b"2\n", b"1\n", b"1\n", b"3\n"])
