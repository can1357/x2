"""Interpreter side of micro_worker: no benchmark data travels over stdin or stdout."""

import builtins
import posix
import sys
import time


def measure(source, path, clock):
    """Time compilation and execution in a fresh script namespace using the requested clock."""
    main = type(sys)("__main__")
    main.__file__ = path
    main.__loader__ = type(__loader__)("__main__", path)
    main.__builtins__ = builtins
    sys.modules["__main__"] = main
    namespace = main.__dict__

    start = clock()
    code = compile(source, path, "exec", dont_inherit=True)
    compiled = clock()
    try:
        try:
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
            parse_ns, eval_ns = measure(source, path, clock)
            sys.modules["__main__"] = worker_main
            # Flush the real output descriptors even if the program replaced sys.stdout/stderr.
            for stream in (*stdio[1:], sys.stdout, sys.stderr):
                if stream is not None and not getattr(stream, "closed", False):
                    stream.flush()
            replies.write(parse_ns.to_bytes(8, "big") + eval_ns.to_bytes(8, "big"))
            replies.flush()


if __name__ == "__main__":
    serve()
