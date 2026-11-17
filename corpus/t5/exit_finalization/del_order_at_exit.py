# tier: 5
# features: finalization, subprocess
# expect: stdout
# The order `__del__` methods run in at interpreter exit, one shape per child process.
import os, subprocess, sys

CLASS = r'''
class D:
    def __init__(self, name, other=None):
        self.name, self.other = name, other
    def __del__(self):
        print("del", self.name, flush=True)
'''

SHAPES = {
    "unrelated": 'a = D("a")\nb = D("b")\nc = D("c")\n',
    "referrer first": 'inner = D("inner")\nouter = D("outer", inner)\ndel inner\n',
    "chain": 'z = D("z")\ny = D("y", z)\nx = D("x", y)\ndel y, z\n',
    "live cycle": 'p = D("p")\nq = D("q", p)\np.other = q\n',
    "dead cycle first": 'a = D("a")\nx = D("x")\ny = D("y", x)\nx.other = y\ndel x, y\n',
}

env = dict(os.environ)
env.pop("PYTHONUNBUFFERED", None)
for label, body in SHAPES.items():
    proc = subprocess.run([sys.executable, "-c", CLASS + body], capture_output=True, text=True, env=env)
    print(label, proc.returncode, proc.stdout.split("\n")[:-1], proc.stderr)
