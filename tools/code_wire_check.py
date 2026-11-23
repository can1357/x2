"""Compare cloudpickle and joblib/loky on x2 and CPython in clean venvs.

Run with Python 3.15: ``python3.15 tools/code_wire_check.py``. Pip needs access
to the packages (or cached wheels). The temporary venvs are removed afterward.
Dill 0.4.1 (the latest release) is omitted: on Python 3.15 its code reducer
reads the removed ``co_lnotab`` attribute (upstream dill issue #814).
"""

import argparse
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPT = Path(__file__).resolve()
X2 = SCRIPT.parents[1] / 'target' / 'release' / 'x2'
PACKAGES = ('cloudpickle==3.1.3', 'joblib==1.6.0')
BACKENDS = ('cloudpickle', 'loky')


def _workload():
    """Functions unavailable by module name, sharing a captured numeric loop."""
    scale = 5

    def weighted(limit):
        total = 0
        for i in range(limit):
            total += (i * i + 1) % scale
        return total

    def make_nested(offset):
        def adjusted(limit, *, bonus=4):
            return weighted(limit) + offset + bonus

        return adjusted

    return ((weighted, 1003), (lambda n: weighted(n) * scale, 205), (make_nested(17), 61))


def _evaluate(function, argument):
    """Return proof of a process boundary alongside the workload result."""
    import os

    return os.getpid(), function(argument)


def _unpickle_and_evaluate(item):
    """Spawn-pool entry point: unpickle the function in the receiver."""
    import cloudpickle

    payload, argument = item
    return _evaluate(cloudpickle.loads(payload), argument)


def _worker(backend):
    """Send the same function workload through each backend and emit just its values."""
    tasks = _workload()
    if backend == 'loky':
        from joblib import Parallel, delayed

        results = Parallel(n_jobs=2, backend='loky', timeout=30)(
            delayed(_evaluate)(function, argument) for function, argument in tasks
        )
    else:
        import multiprocessing

        import cloudpickle

        payloads = [(cloudpickle.dumps(function), argument) for function, argument in tasks]
        with multiprocessing.get_context('spawn').Pool(2) as pool:
            results = pool.map_async(_unpickle_and_evaluate, payloads).get(timeout=30)
    assert all(pid != os.getpid() for pid, _ in results), 'a task ran in the sender process'
    print(json.dumps([result for _, result in results]))


def _venv(interpreter, directory, env):
    """Create the venv with its own interpreter and install identical stock packages."""
    subprocess.run([interpreter, '-m', 'venv', directory], env=env, check=True, timeout=120)
    python = directory / ('Scripts/python.exe' if os.name == 'nt' else 'bin/python')
    subprocess.run(
        [python, '-m', 'pip', '--disable-pip-version-check', 'install',
         '--only-binary=:all:', *PACKAGES],
        env=env, check=True, timeout=120, stdout=sys.stderr,
    )
    return python


def _run(python, backend, runtime, env):
    """Keep running other backends after a failure and preserve the traceback."""
    try:
        result = subprocess.run(
            [python, SCRIPT, '--worker', backend], env=env, timeout=90,
            text=True, capture_output=True,
        )
    except subprocess.TimeoutExpired:
        print(f'{runtime}/{backend}: worker timed out', file=sys.stderr)
        return None
    if result.returncode:
        print(f'{runtime}/{backend}: worker exited {result.returncode}', file=sys.stderr)
        if result.stderr:
            print(result.stderr, file=sys.stderr, end='')
        return None
    return result.stdout.strip()


def main():
    """Build both environments and compare results backend by backend."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--x2', type=Path, default=X2)
    parser.add_argument('--oracle', default='python3.15')
    parser.add_argument('--worker', choices=BACKENDS, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.worker:
        _worker(args.worker)
        return 0

    env = {key: value for key, value in os.environ.items() if not key.startswith('PYTHON')}
    env.update(PYTHONNOUSERSITE='1', PYTHONFAULTHANDLER='1')
    failed = False
    with tempfile.TemporaryDirectory(prefix='x2-code-wire-') as directory:
        directory = Path(directory)
        oracle = _venv(args.oracle, directory / 'oracle', env)
        x2 = _venv(args.x2.resolve(), directory / 'x2', env)
        for backend in BACKENDS:
            expected = _run(oracle, backend, 'CPython', env)
            actual = _run(x2, backend, 'x2', env)
            if expected is not None and expected == actual:
                print(f'{backend}: same {expected}', flush=True)
            else:
                failed = True
                print(f'{backend}: CPython={expected!r}, x2={actual!r}', flush=True)
    return int(failed)


if __name__ == '__main__':
    sys.exit(main())
