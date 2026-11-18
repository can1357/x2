# tier: 6
# features: threading, sys, sysconfig, gil
# expect: stdout
# A default (GIL) build: sys._is_gil_enabled(), sys.flags.gil, sysconfig, the abi3t
# suffixes, and -X gil / PYTHON_GIL accepted only as "1" (config_read_gil).
import importlib.machinery, os, subprocess, sys, sysconfig

print(sys._is_gil_enabled(), sys.flags.gil)
print(sysconfig.get_config_var('Py_GIL_DISABLED'), repr(sysconfig.get_config_var('ABI_THREAD')))
suffixes = importlib.machinery.EXTENSION_SUFFIXES
stable = [s for s in suffixes if '.abi3' in s]
print([s.replace(sys.implementation._multiarch, 'ARCH') for s in stable])
print(not any('315t' in s for s in suffixes))

base = {k: v for k, v in os.environ.items() if not k.startswith('PYTHON')}
code = 'import sys; print(sys._is_gil_enabled(), sys.flags.gil, sys._xoptions.get("gil"))'
cases = [
    ([], {}), (['-X', 'gil=1'], {}), (['-X', 'gil=0'], {}), (['-X', 'gil=2'], {}),
    (['-X', 'gil'], {}), (['-X', 'gil='], {}), (['-X', 'gil=01'], {}),
    ([], {'PYTHON_GIL': '1'}), ([], {'PYTHON_GIL': '0'}), ([], {'PYTHON_GIL': 'x'}),
    ([], {'PYTHON_GIL': ''}), (['-E'], {'PYTHON_GIL': '0'}), (['-I'], {'PYTHON_GIL': '2'}),
    (['-X', 'gil=1'], {'PYTHON_GIL': '0'}), (['-X', 'gil=0'], {'PYTHON_GIL': '1'}),
    (['-X', 'gil=0', '-X', 'int_max_str_digits=1'], {}),
    (['-X', 'gil=0'], {'PYTHONHASHSEED': 'x'}),
    (['-X', 'utf8=x'], {'PYTHON_GIL': '0'}),
]
for options, extra in cases:
    run = subprocess.run([sys.executable, *options, '-c', code], env={**base, **extra},
                         capture_output=True, text=True)
    print(options, extra, run.returncode, repr(run.stdout), repr(run.stderr))
