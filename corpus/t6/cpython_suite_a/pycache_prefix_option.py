# tier: 6
# features: sys, cmdline, subprocess
# expect: stdout
# sys.pycache_prefix keeps the given path; -X pycache_prefix without a path
# disables PYTHONPYCACHEPREFIX (test_cmd_line.test_set_pycache_prefix).
import os
import subprocess
import sys

for env_value, option in [(None, None), ("foo", None), (None, "bar"), ("foo", "bar"),
                          ("foo", ""), ("foo", True)]:
    env = {key: value for key, value in os.environ.items() if key != "PYTHONPYCACHEPREFIX"}
    if env_value is not None:
        env["PYTHONPYCACHEPREFIX"] = env_value
    args = [sys.executable]
    if option is True:
        args += ["-X", "pycache_prefix"]
    elif option is not None:
        args += ["-X", f"pycache_prefix={option}"]
    args += ["-c", "import sys; print(repr(sys.pycache_prefix))"]
    result = subprocess.run(args, env=env, capture_output=True, text=True)
    print(env_value, option, result.stdout.strip(), result.returncode)
