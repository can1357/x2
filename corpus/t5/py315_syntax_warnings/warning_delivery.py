# tier: 5
# features: syntaxwarning, warnings, subprocess, import
# expect: stdout
# Delivery of compile-time warnings: module attribution, exec/eval, -W, imports and caching.
import os, subprocess, sys, tempfile, warnings

with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    warnings.filterwarnings("error", module="strict_mod")
    try:
        compile("x = y is 1", "<m>", "exec", module="strict_mod")
    except SyntaxError as err:
        print("strict_mod:", err.msg)
    compile("x = y is 2", "<m>", "exec", module="lenient_mod")
    exec("z = 3\nw = 4 is 4")
    eval("'\\q'")
    print([(w.filename, w.lineno, str(w.message)[:22]) for w in caught])

def run(*args, cwd=None):
    env = dict(os.environ)
    for name in ("PYTHONDONTWRITEBYTECODE", "PYTHONWARNINGS", "X2_CODE_CACHE"):
        env.pop(name, None)
    proc = subprocess.run([sys.executable, *args], capture_output=True, text=True, cwd=cwd, env=env)
    return proc.returncode, proc.stdout, proc.stderr.replace(cwd or "", "<dir>")

with tempfile.TemporaryDirectory() as tmp:
    tmp = os.path.realpath(tmp)
    with open(os.path.join(tmp, "noisy.py"), "w") as f:
        f.write("value = 1\nif value is 1:\n    print('one')\n")
    with open(os.path.join(tmp, "main.py"), "w") as f:
        f.write("import noisy\nprint('done', noisy.value)\n")
    print(run("main.py", cwd=tmp))
    # The second run loads the cached code: no warning.
    print(run("main.py", cwd=tmp))
    print(run("-W", "error::SyntaxWarning", "-c", "x = 'a' is 'a'", cwd=tmp))
    print(run("-W", "ignore::SyntaxWarning", "-c", "x = 'a' is 'a'; print('quiet')", cwd=tmp))
    print(run("-c", "x = 'a' is 'a'\nprint('loud')", cwd=tmp))
