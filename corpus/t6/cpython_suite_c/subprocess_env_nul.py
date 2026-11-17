# tier: 6
# features: subprocess, cpython_suite
# expect: stdout
# Popen rejects NUL bytes in environment names and values ("embedded null byte",
# _posixsubprocess's PyBytes_AsStringAndSize) and '=' in names (test_subprocess).
import os, subprocess, sys

for key, value in [("FRUIT\0VEGETABLE", "cabbage"), ("FRUIT", "orange\0VEGETABLE=cabbage"),
                   ("FRUIT=ORANGE", "lemon"), ("FRUIT", "lemon")]:
    env = dict(os.environ)
    env[key] = value
    try:
        code = subprocess.Popen([sys.executable, "-c", "pass"], env=env).wait()
        print(repr(key), "exit", code)
    except ValueError as error:
        print(repr(key), "ValueError:", error)
