# tier: 6
# features: subprocess
# expect: stdout
import subprocess
r = subprocess.run(["/bin/echo", "hello", "world"], capture_output=True)
print(r.returncode, r.stdout, r.stderr, r.args)
r = subprocess.run(["/bin/cat"], input=b"through stdin\n", stdout=subprocess.PIPE)
print(r.stdout)
r = subprocess.run(["/bin/sh", "-c", "echo out; echo err >&2; exit 3"], capture_output=True, text=True)
print(r.returncode, repr(r.stdout), repr(r.stderr))
try:
    subprocess.run(["/bin/sh", "-c", "exit 2"], check=True)
except subprocess.CalledProcessError as error:
    print("CalledProcessError:", error)
print(subprocess.check_output(["/bin/echo", "-n", "x"]))
p = subprocess.Popen(["/bin/cat"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
out, _ = p.communicate(b"popen")
print(out, p.returncode)
try:
    subprocess.run(["/nonexistent/program"])
except FileNotFoundError as error:
    print("FileNotFoundError:", error.errno, error.filename)
