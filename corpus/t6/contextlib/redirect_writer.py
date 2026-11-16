# tier: 6
# features: contextlib
# expect: stdout
from contextlib import redirect_stdout
class Writer:
    def __init__(self): self.parts = []
    def write(self, s): self.parts.append(s)
w = Writer()
with redirect_stdout(w) as target:
    print('hello', 3)
    same = target is w
print(same, w.parts)
