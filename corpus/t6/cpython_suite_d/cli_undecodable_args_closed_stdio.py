# tier: 6
# features: cli, subprocess, cpython_suite
# expect: stdout
# The command line is decoded with surrogateescape (sys.argv round-trips arbitrary bytes, a
# -c command that is not UTF-8 fails to encode back), and standard descriptors closed at
# start-up leave sys.stdin/stdout/stderr None (test_cmd_line).
import os
import subprocess
import sys

code = "import sys, os; print([ascii(a) for a in sys.argv], [os.fsencode(a) for a in sys.argv[1:]])"
bad = b"\xff" b"\xc3\xff" b"\xc3\xa9" b"\xed\xa0\x80" b"\xfd\xbf\xbf\xbb\xba\xba"
run = subprocess.run([sys.executable, "-c", code, bad, "-x", b"ok\xe9"], capture_output=True)
print(run.returncode, run.stdout.decode().strip(), run.stderr)
for command in (b'x="\xc3\xff\xfe\xc3\xa9\xff"', b"\xff", b"print(1)#\xe9\xe9"):
    for argv in (["-c", command], [b"-Ec" + command]):
        run = subprocess.run([sys.executable, *argv], capture_output=True)
        print(run.returncode, run.stdout, run.stderr.decode())
run = subprocess.run([sys.executable, "-", b"\xff"], input=b"import sys; print(ascii(sys.argv))",
                     capture_output=True)
print(run.returncode, run.stdout)

check = """if 1:
    import sys, os
    for i, s in enumerate({streams}):
        if getattr(sys, s) is not None:
            os._exit(i + 1)
    os._exit(42)"""
for streams in (["stdin"], ["stdout"], ["stderr"], ["stdin", "stdout", "stderr"]):
    fds = {"stdin": 0, "stdout": 1, "stderr": 2}
    def close_them(streams=streams):
        for name in streams:
            os.close(fds[name])
    p = subprocess.Popen([sys.executable, "-E", "-c", check.format(streams=streams)],
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                         preexec_fn=close_them)
    out, err = p.communicate()
    print(streams, p.returncode, out, err)
p = subprocess.run([sys.executable, "-c", "import sys; print(sys.stdin is None)"],
                   stdin=subprocess.DEVNULL, capture_output=True)
print(p.stdout)
