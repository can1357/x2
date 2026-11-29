import gc, sys
def observe():
    frame = sys._getframe(1)
    before = int("dead" in frame.f_locals)
    gc.collect(0)
    assert before == int("dead" in frame.f_locals)
    return before
def caller():
    return sys._getframe(1)
def has_dead(frame):
    return int("dead" in frame.f_locals)
def fail():
    gc.collect(0)
    raise ValueError("test")
def python_control():
    dead = object()
    gc.collect(0)
    return int("dead" in sys._getframe().f_locals)
