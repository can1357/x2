def double(x):
    return x * 2

class Box:
    def __init__(self, v):
        self.v = v
    def get(self):
        return self.v

def fail(msg):
    raise ValueError(msg)
