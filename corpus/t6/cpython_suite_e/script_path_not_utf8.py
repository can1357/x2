# tier: 6
# features: cli, filesystem, subprocess, cpython_suite
# expect: stdout
# A script whose path is not UTF-8 (where the file system allows such names; a non-ASCII
# UTF-8 name elsewhere) runs, with `__file__` the surrogate-escaped absolute path and
# `sys.argv[0]` the path as given (test_cmd_line_script test_non_ascii).
import os
import subprocess
import sys
import tempfile

source = "import sys\nprint(ascii(__file__))\nprint(ascii(sys.argv[0]))\n"
with tempfile.TemporaryDirectory() as directory:
    names = [os.fsdecode(b"s\xff\xfe.py"), "sä.py"]
    for name in names:
        path = os.path.join(directory, name)
        try:
            with open(path, "w", encoding="utf-8") as file:
                file.write(source)
        except (OSError, UnicodeEncodeError):
            continue
        result = subprocess.run([sys.executable, path], capture_output=True, cwd=directory)
        out = result.stdout.decode("ascii").split()
        print(result.returncode, out == [ascii(path), ascii(path)], result.stderr[:60])
        relative = subprocess.run([sys.executable, name], capture_output=True, cwd=directory)
        out = relative.stdout.decode("ascii").split()
        print(relative.returncode, out == [ascii(os.path.realpath(path)), ascii(name)])
        break
