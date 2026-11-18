# modules: t_subinterp, t_subinterp_single, t_subinterp_unsup, t_subinterp_default
import sys

import _interpreters
from concurrent import interpreters

path = sys.argv[1]
sys.path.insert(0, path)

import t_subinterp as m

print("main", m.bump(), m.bump(), m.interp_id(), m.is_main(), m.consistent(), flush=True)
print("main types", m.value_error() is ValueError, m.float_type() is float, m.long_ok(),
      flush=True)
print("main dict", m.interp_dict("k", "main"), flush=True)
thing = m.Thing()
print("main thing", type(thing).__name__, thing.count(), thing.module() is m, flush=True)
print("main static", m.Static().ping(), flush=True)
start = m.counts()

PROBE = f"""
import sys
sys.path.insert(0, {path!r})
import t_subinterp as m
print("sub", m.bump(), m.bump(), m.bump(), m.interp_id() == ID, m.is_main(), m.consistent(),
      flush=True)
print("sub types", m.value_error() is ValueError, m.float_type() is float, m.long_ok(),
      flush=True)
print("sub dict", m.interp_dict("k", "sub"), flush=True)
thing = m.Thing()
print("sub thing", type(thing).__name__, thing.count(), thing.module() is m,
      type(thing) is m.Thing, flush=True)
print("sub static", m.Static().ping(), type(m.Static()).__name__, flush=True)
"""
first = interpreters.create()
second = interpreters.create()
for interp in (first, second):
    interp.prepare_main(ID=interp.id)
    interp.exec(PROBE)
print("main again", m.bump(), m.interp_dict("k", "other"), thing.count(), m.long_ok(),
      flush=True)
first.close()
after_first = m.counts()
second.close()
after_second = m.counts()
print("freed", after_first[1] - start[1], after_second[1] - start[1], flush=True)
print("cleared", after_first[0] > start[0], after_second[0] > after_first[0], flush=True)

ATTEMPT = """
import sys
sys.path.insert(0, {path!r})
try:
    import {name} as module
except ImportError as error:
    print({label!r}, type(error).__name__, error, flush=True)
else:
    print({label!r}, "loaded", getattr(module, "ANSWER", None), flush=True)
"""


def attempt(label, name, config):
    interp = _interpreters.create(config)
    try:
        _interpreters.exec(interp, ATTEMPT.format(path=path, name=name, label=label))
    finally:
        _interpreters.destroy(interp)


attempt("single isolated", "t_subinterp_single", "isolated")
attempt("unsupported isolated", "t_subinterp_unsup", "isolated")
attempt("default isolated", "t_subinterp_default", "isolated")
attempt("default legacy", "t_subinterp_default", "legacy")
attempt("unsupported legacy", "t_subinterp_unsup", "legacy")
import t_subinterp_single

print("main single", t_subinterp_single.hello(), flush=True)
attempt("single isolated again", "t_subinterp_single", "isolated")
print("main finally", m.bump(), m.counts()[1] - start[1], flush=True)
