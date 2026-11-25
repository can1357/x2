"""Interpreter side of micro_worker: no benchmark data travels over stdin or stdout.

x2 runs JavaScript and TypeScript programs here too, as ``x2 FILE`` does: compiled by its
``TsFileLoader``, then executed with the JS globals as builtins by ``_x2.run_js_main``, which
also runs the event loop until idle and raises ``SystemExit`` for a nonzero exit code.

The timed compilation is the front end alone, from the source bytes in memory: ``compile`` for
Python, ``TsFileLoader.source_to_code`` for JavaScript and TypeScript. Neither reads the file
nor probes or writes a code cache (``.pyc``), so the result does not depend on the cache's state.

The ``cpu`` clock is this process's user plus system time and that of the children it has
reaped (``RUSAGE_CHILDREN``), so a program that forks its work is charged for it.

Counting instructions, the parent reads this process's counter instead: at the start and the end
of compilation the worker writes a byte to the control socket and blocks until the parent, having
read the counter, writes one back (``handshake``); execution ends at the ``DONE`` byte, after the
output is flushed. Between two reads the worker runs one phase plus the fixed tail and head of a
handshake (``os.write`` returning, ``os.read`` blocking).

A self-timing program (request ``timed_region``) runs with ``time.perf_counter_ns`` replaced:
under ``cpu`` by the ``cpu`` clock, so the duration it reports is CPU time; counting by a
handshake before the real clock's reading, so the parent counts between its clock calls.
"""

import builtins
import json
import multiprocessing
import os
import posix
import resource
import sys
import time

TS_SUFFIXES = (".js", ".mjs", ".cjs", ".ts", ".mts", ".cts")


def ts_runtime():
    """x2's ``TsFileLoader`` class, the JS globals (taken from importing an empty script) and
    ``_x2.run_js_main``."""
    import importlib.machinery
    from _x2 import run_js_main
    import tempfile
    with tempfile.TemporaryDirectory() as directory:
        open(f"{directory}/_micro_globals.js", "w").close()
        spec = importlib.machinery.PathFinder.find_spec("_micro_globals", [directory])
        if spec is None:
            raise ImportError(f"{sys.implementation.name} cannot import JavaScript")
        module = type(sys)(spec.name)
        spec.loader.exec_module(module)
    return type(spec.loader), module.__builtins__, run_js_main


def measure(source, path, clock, mark, ts, region_clock):
    """Time compilation and execution in a fresh script namespace using the requested clock;
    ``mark`` starts and ends compilation (``clock``, or a ``handshake`` when counting, with a
    ``clock`` that reads 0).

    ``ts`` is ``ts_runtime()`` for a JavaScript or TypeScript program, whose loader compiles
    ``source`` (the contents of the file at ``path``) without reading the file or its code
    cache, else None. A JS program's execution time includes its event loop. ``region_clock``,
    when given, stands in for ``time.perf_counter_ns`` while the program executes.
    """
    main = type(sys)("__main__")
    main.__file__ = path
    if ts:
        loader, main.__builtins__, run_js_main = ts
        main.__loader__ = loader("__main__", path)
    else:
        main.__loader__ = type(__loader__)("__main__", path)
        main.__builtins__ = builtins
    sys.modules["__main__"] = main
    namespace = main.__dict__

    start = mark()
    if ts:
        code = main.__loader__.source_to_code(source, path)
    else:
        code = compile(source, path, "exec", dont_inherit=True)
    compiled = mark()
    perf_counter_ns = time.perf_counter_ns
    if region_clock is not None:
        time.perf_counter_ns = region_clock
    try:
        try:
            if ts:
                run_js_main(code, namespace)
            else:
                exec(code, namespace)
        finally:
            finished = clock()
            time.perf_counter_ns = perf_counter_ns
    except SystemExit as exc:
        if exc.code is not None and not (isinstance(exc.code, int) and exc.code == 0):
            raise
    return compiled - start, finished - compiled


def cpu_ns():
    """User plus system nanoseconds of this process and of the children it has reaped."""
    children = resource.getrusage(resource.RUSAGE_CHILDREN)
    return time.process_time_ns() + round((children.ru_utime + children.ru_stime) * 1e9)


def serve():
    """Read framed programs and reply two nanosecond durations per request (``DONE`` when counting
    instructions, whose phase boundaries are handshakes)."""
    _, descriptor, metric = sys.argv
    fd = int(descriptor)
    posix.set_inheritable(fd, False)
    write, read = os.write, os.read

    def handshake():
        """Signal a phase boundary and wait until the parent has read the counter."""
        write(fd, b"\0")
        if not read(fd, 1):
            raise EOFError("benchmark parent went away")
        return 0

    perf_counter_ns = time.perf_counter_ns
    if metric == "instructions":
        clock, mark = int, handshake

        def region_clock():
            handshake()
            return perf_counter_ns()
    else:
        clock = cpu_ns if metric == "cpu" else perf_counter_ns
        mark = clock
        region_clock = cpu_ns if metric == "cpu" else None
    base_path = sys.path.copy()
    environ = os.environ
    base_env = environ.copy()
    base_digit_limit = sys.get_int_max_str_digits()
    base_start_method = multiprocessing.get_start_method(allow_none=True)
    orig_argv_prefix = sys.orig_argv[:-len(sys.argv)]
    stdio = sys.stdin, sys.stdout, sys.stderr
    worker_main = sys.modules["__main__"]
    ts = None

    def read_exact(stream, size):
        data = stream.read(size)
        if len(data) != size:
            raise EOFError("incomplete benchmark request")
        return data

    with open(fd, "rb", closefd=False) as requests, open(fd, "wb") as replies:
        while True:
            header = requests.read(8)
            if not header:
                break
            if len(header) != 8:
                raise EOFError("incomplete benchmark request")
            metadata = json.loads(read_exact(requests, int.from_bytes(header, "big")))
            source_size = int.from_bytes(read_exact(requests, 8), "big")
            source = read_exact(requests, source_size)

            isolated = metadata["fresh_worker"]
            try:
                path = metadata["path"]
                argv = [path, *metadata["args"]]
                sys.argv = argv
                sys.orig_argv = [*orig_argv_prefix, *argv]
                sys.path = [path.rpartition("/")[0] or "/", *base_path[1:]]
                sys.stdin, sys.stdout, sys.stderr = stdio
                os.environ = environ
                environ.clear()
                environ.update(base_env)
                environ.update(metadata["env"])
                # The interpreter reads this environment setting only at startup.
                digit_limit = environ.get("PYTHONINTMAXSTRDIGITS")
                sys.set_int_max_str_digits(base_digit_limit if digit_limit is None else int(digit_limit))
                posix.chdir(metadata["cwd"])
                multiprocessing.set_start_method(
                    "fork" if metadata["fork_workers"] else base_start_method, force=True
                )
                if path.lower().endswith(TS_SUFFIXES):
                    if ts is None:
                        ts = ts_runtime()
                    runtime = ts
                else:
                    runtime = None
                parse_ns, eval_ns = measure(source, path, clock, mark, runtime,
                                            region_clock if metadata.get("timed_region") else None)
                sys.modules["__main__"] = worker_main
                # Flush real output descriptors even if the program replaced sys.stdout/stderr.
                for stream in (*stdio[1:], sys.stdout, sys.stderr):
                    if stream is not None and not getattr(stream, "closed", False):
                        stream.flush()
                replies.write(b"\1" if metric == "instructions"
                              else parse_ns.to_bytes(8, "big") + eval_ns.to_bytes(8, "big"))
                replies.flush()
            except BaseException:
                if isolated:
                    import traceback
                    traceback.print_exc(file=stdio[2])
                    os._exit(1)
                raise


if __name__ == "__main__":
    serve()
