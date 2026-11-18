# tier: 6
# features: codecs, subprocess, cpython_suite
# expect: stdout
# In development mode (-X dev) `str(bytes, …)`, `bytes.decode()` and `str.encode()` look up
# a named codec and error handler even for empty data; `preexec_fn` is refused once the
# interpreter finalizes (test_str, test_subprocess).
import subprocess
import sys

probe = r'''
for call in (lambda: str(b"", encoding="Boom"), lambda: str(b"x", errors="Boom"),
             lambda: b"".decode("Boom"), lambda: b"".decode(errors="Boom"),
             lambda: "".encode("Boom"), lambda: "x".encode(errors="Boom"),
             lambda: "".encode("utf-8", "strict"), lambda: b"".decode("latin1", "ignore")):
    try:
        print(repr(call()))
    except LookupError as exc:
        print("LookupError", exc)
'''
for flags in ([], ["-X", "dev"]):
    result = subprocess.run([sys.executable, *flags, "-c", probe], capture_output=True, text=True)
    print(flags, result.returncode)
    print(result.stdout, end="")

shutdown = r'''
import subprocess, sys
class AtFinalization:
    def __del__(self):
        print("OK")
        subprocess.Popen([sys.executable, "-c", "pass"], preexec_fn=lambda: None)
        print("shouldn't be printed")
at_finalization = AtFinalization()
'''
result = subprocess.run([sys.executable, "-c", shutdown], capture_output=True, text=True)
print(result.returncode, result.stdout.strip(),
      "preexec_fn not supported at interpreter shutdown" in result.stderr)
