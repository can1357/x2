"""Interpreter side of micro_worker: no benchmark data travels over stdin or stdout.

x2 runs JavaScript and TypeScript programs here too, as ``x2 FILE`` does: compiled by its
``TsFileLoader``, then executed with the JS globals as builtins by ``_x2.run_js_main``, which
also runs the event loop until idle and raises ``SystemExit`` for a nonzero exit code.

The timed compilation is the front end alone, from the source bytes in memory: ``compile`` for
Python, ``TsFileLoader.source_to_code`` for JavaScript and TypeScript. Neither reads the file
nor probes or writes a code cache (``.pyc``), so the result does not depend on the cache's state.
"""

import builtins
import posix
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


def measure(source, path, clock, ts):
    """Time compilation and execution in a fresh script namespace using the requested clock.

    ``ts`` is ``ts_runtime()`` for a JavaScript or TypeScript program, whose loader compiles
    ``source`` (the contents of the file at ``path``) without reading the file or its code
    cache, else None. A JS program's execution time includes its event loop.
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

    start = clock()
    if ts:
        code = main.__loader__.source_to_code(source, path)
    else:
        code = compile(source, path, "exec", dont_inherit=True)
    compiled = clock()
    try:
        try:
            if ts:
                run_js_main(code, namespace)
            else:
                exec(code, namespace)
        finally:
            finished = clock()
    except SystemExit as exc:
        if exc.code is not None and not (isinstance(exc.code, int) and exc.code == 0):
            raise
    return compiled - start, finished - compiled


def serve():
    """Read the source once, then return two nanosecond counters per sample on the control FD."""
    _, descriptor, length, metric, start_method, path, *args = sys.argv
    fd, size = int(descriptor), int(length)
    posix.set_inheritable(fd, False)
    if start_method:
        import multiprocessing
        multiprocessing.set_start_method(start_method)
    clock = time.process_time_ns if metric == "cpu" else time.perf_counter_ns
    ts = ts_runtime() if path.lower().endswith(TS_SUFFIXES) else None
    search_path = [path.rpartition("/")[0] or "/", *sys.path[1:]]
    argv = [path, *args]
    orig_argv = [*sys.orig_argv[:-len(sys.argv)], *argv]
    cwd = posix.getcwd()
    stdio = sys.stdin, sys.stdout, sys.stderr
    worker_main = sys.modules["__main__"]
    with open(fd, "rb", closefd=False) as requests, open(fd, "wb") as replies:
        source = requests.read(size)
        if len(source) != size:
            raise EOFError("incomplete benchmark source")
        while requests.read(1):
            sys.argv = argv.copy()
            sys.orig_argv = orig_argv.copy()
            sys.path = search_path.copy()
            sys.stdin, sys.stdout, sys.stderr = stdio
            posix.chdir(cwd)
            parse_ns, eval_ns = measure(source, path, clock, ts)
            sys.modules["__main__"] = worker_main
            # Flush the real output descriptors even if the program replaced sys.stdout/stderr.
            for stream in (*stdio[1:], sys.stdout, sys.stderr):
                if stream is not None and not getattr(stream, "closed", False):
                    stream.flush()
            replies.write(parse_ns.to_bytes(8, "big") + eval_ns.to_bytes(8, "big"))
            replies.flush()


if __name__ == "__main__":
    serve()
