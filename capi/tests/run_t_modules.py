# modules: t_multiphase, t_singlephase, t_export
import importlib
import importlib.util
import sys

sys.path.insert(0, sys.argv[1])


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


import t_multiphase as mp

show("multiphase", lambda: (mp.ANSWER, mp.history, mp.created_by, mp.__doc__, mp.__name__))
show("multiphase bump", lambda: (mp.bump(), mp.bump()))
show("def", lambda: mp.def_name())
show("spec", lambda: (mp.__spec__.name, type(mp.__spec__.loader).__name__, mp.__file__.endswith(".so")))
spec = importlib.util.find_spec("t_multiphase")
fresh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fresh)
show("fresh module", lambda: (fresh is mp, fresh.bump(), mp.bump(), fresh.history))
reloaded = importlib.reload(mp)
show("reload", lambda: (reloaded is mp, mp.bump()))
show("bump doc", lambda: mp.bump.__doc__)

import t_singlephase as sp

show("singlephase", lambda: (sp.INIT_CALLS, sp.counters(), sp.__doc__))
del sys.modules["t_singlephase"]
import t_singlephase as sp2

show("singlephase reimport", lambda: (sp2.INIT_CALLS, sp2.counters()[0], sp2 is sp))

import t_export as ex

show("export", lambda: (ex.__name__, ex.__doc__, ex.STYLE, ex.state_value(), ex.state_value()))
show("export spec", lambda: ex.__spec__.name)
