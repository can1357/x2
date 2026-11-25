# x2-only: C code in subinterpreters with _x2.private_os_state sees their working directory and environment (ADR 0208)
import os
import sys
import tempfile
import threading

import _interpreters

path = sys.argv[1]
sys.path.insert(0, path)

import t_os_state as m

VARIABLE = "X2_T_OS_STATE"
main_cwd = os.getcwd()
assert m.cwd() == main_cwd, (m.cwd(), main_cwd)
assert m.getenv(VARIABLE) is None
os.environ.pop(VARIABLE, None)

WORKER = """
import _x2
import os
import sqlite3
import subprocess
import sys
import threading

sys.path.insert(0, {path!r})
import t_os_state as m

_x2.private_os_state(cwd={directory!r}, environ={{{variable!r}: {tag!r}, "PATH": {search!r}}})
assert os.getcwd() == {directory!r}

for index in range(60):
    text = f"{tag}-{{index}}"
    assert m.cwd() == {directory!r}, m.cwd()
    assert m.write_read("c.txt", text) == text
    assert m.getenv({variable!r}) == {tag!r}
    m.setenv("X2_T_OS_C", text)
    assert m.getenv("X2_T_OS_C") == text
    assert m.read_nogil("c.txt", 2) == text.encode()

# The C environment is the interpreter's: setenv without overwrite, unsetenv, putenv, and
# children inherit what C code set; os.environ does not see it, as in CPython.
m.setenv("X2_T_OS_C", "kept", 0)
assert m.getenv("X2_T_OS_C") == "{tag}-59"
m.putenv("X2_T_OS_PUT={tag}-put")
assert m.getenv("X2_T_OS_PUT") == "{tag}-put"
assert "X2_T_OS_C" not in os.environ
child = subprocess.run(["sh", "-c", "pwd; echo $X2_T_OS_C $X2_T_OS_PUT"],
                       capture_output=True, text=True, check=True)
assert child.stdout.split("\\n")[:2] == [{directory!r}, "{tag}-59 {tag}-put"], child.stdout
m.unsetenv("X2_T_OS_PUT")
assert m.getenv("X2_T_OS_PUT") is None
os.environ["X2_T_OS_PY"] = "py"
assert m.getenv("X2_T_OS_PY") == "py"

# os.chdir moves the C view of this interpreter, on this thread and its other threads.
os.mkdir("sub")
os.chdir("sub")
assert m.cwd() == os.path.join({directory!r}, "sub")
seen = []
thread = threading.Thread(target=lambda: seen.append((m.cwd(), m.getenv({variable!r}))))
thread.start()
thread.join()
assert seen == [(os.path.join({directory!r}, "sub"), {tag!r})], seen
os.chdir("..")
assert m.cwd() == {directory!r}

# The interpreter's natives open relative paths in its directory too.
connection = sqlite3.connect("rel.db")
connection.execute("create table t (x)")
connection.commit()
connection.close()
assert os.path.isfile(os.path.join({directory!r}, "rel.db"))
"""

errors = []
done = threading.Event()


def run(interp, source):
    try:
        failure = _interpreters.exec(interp, source)
        if failure is not None:
            errors.append(failure.formatted)
    except BaseException as error:
        errors.append(repr(error))


def watch_main():
    # Main's C view stays the process's while the subinterpreters run.
    while not done.is_set():
        if m.cwd() != main_cwd or m.getenv(VARIABLE) is not None:
            errors.append(("main", m.cwd(), m.getenv(VARIABLE)))
            return
        m.read_nogil(__file__, 1)


with tempfile.TemporaryDirectory() as root:
    root = os.path.realpath(root)
    interps = []
    threads = []
    search = os.environ.get("PATH", "/usr/bin:/bin")
    for tag in ("alpha", "beta"):
        directory = os.path.join(root, tag)
        os.mkdir(directory)
        interp = _interpreters.create()
        interps.append(interp)
        source = WORKER.format(path=path, directory=directory, variable=VARIABLE, tag=tag,
                               search=search)
        threads.append(threading.Thread(target=run, args=(interp, source)))
    watcher = threading.Thread(target=watch_main)
    watcher.start()
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    done.set()
    watcher.join()
    assert not errors, errors
    for tag in ("alpha", "beta"):
        with open(os.path.join(root, tag, "c.txt")) as file:
            assert file.read() == f"{tag}-59"
    for interp in interps:
        _interpreters.destroy(interp)

assert os.getcwd() == main_cwd
assert m.cwd() == main_cwd
assert m.getenv(VARIABLE) is None
assert m.getenv("X2_T_OS_C") is None
assert VARIABLE not in os.environ
print("ok")
