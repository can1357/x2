# tier: 6
# features: os
# expect: stdout
# os functions called with every optional argument omitted use their defaults
# (the current directory, None, default modes and flags, the current time).
import os
import tempfile

base = tempfile.mkdtemp()
os.chdir(base)
open("f", "w").close()
fd = os.open("f", os.O_RDWR)
calls = [
    ("listdir", lambda: os.listdir()), ("scandir", lambda: sorted(e.name for e in os.scandir())),
    ("fwalk", lambda: [entry[1:3] for entry in os.fwalk()]), ("walk", lambda: [entry[1:] for entry in os.walk(".")]),
    ("stat", lambda: os.stat("f").st_size), ("lstat", lambda: os.lstat("f").st_size),
    ("access", lambda: os.access("f", os.R_OK)), ("utime", lambda: os.utime("f")),
    ("chmod", lambda: os.chmod("f", 0o644)), ("open", lambda: os.close(os.open("g", os.O_CREAT | os.O_WRONLY))),
    ("mkdir", lambda: os.mkdir("d")), ("makedirs", lambda: os.makedirs("e/f")), ("rmdir", lambda: os.rmdir("d")),
    ("mkfifo", lambda: os.mkfifo("p")), ("symlink", lambda: os.symlink("f", "l")), ("readlink", lambda: os.readlink("l")),
    ("link", lambda: os.link("f", "h")), ("rename", lambda: os.rename("h", "h2")), ("replace", lambda: os.replace("h2", "h3")),
    ("unlink", lambda: os.unlink("h3")), ("remove", lambda: os.remove("g")), ("truncate", lambda: os.truncate("f", 0)),
    ("chown", lambda: os.chown("f", -1, -1)), ("lchown", lambda: os.lchown("f", -1, -1)),
    ("listdir again", lambda: sorted(os.listdir())), ("listdir None", lambda: sorted(os.listdir(None))),
    ("dup", lambda: os.close(os.dup(fd))), ("pipe", lambda: [os.close(x) for x in os.pipe()]),
    ("register_at_fork", lambda: os.register_at_fork()),
    ("get_exec_path", lambda: type(os.get_exec_path()).__name__),
    ("open default mode", lambda: os.close(os.open("m", os.O_CREAT | os.O_WRONLY)) or oct(os.stat("m").st_mode & 0o600)),
    ("write", lambda: os.write(fd, b"xy")), ("lseek", lambda: os.lseek(fd, 0, 0)), ("read", lambda: os.read(fd, 2)),
    ("readv", lambda: os.readv(fd, [bytearray(1)])), ("pread", lambda: os.pread(fd, 1, 0)),
    ("fstat", lambda: os.fstat(fd).st_size), ("get_blocking", lambda: os.get_blocking(fd)),
    ("set_inheritable", lambda: os.set_inheritable(fd, False)), ("isatty", lambda: os.isatty(fd)),
    ("device_encoding", lambda: os.device_encoding(fd)), ("getenv", lambda: os.getenv("NO_SUCH_X2_VAR")),
    ("stat dir_fd", lambda: os.stat("f", dir_fd=None).st_size), ("utime ns", lambda: os.utime("f", ns=(0, 0))),
    ("waitstatus", lambda: os.waitstatus_to_exitcode(0)),
]
for name, call in calls:
    try:
        print(name, "->", repr(call()))
    except Exception as exc:
        print(name, "!", type(exc).__name__, exc)
os.close(fd)
