# tier: 7
# features: py315, lazy_import, import, sys, exceptions
# expect: stdout
# A plugin host that builds a package of plugins in a temporary directory and
# loads them lazily, recording when each module actually executes.
import os
import sys
import tempfile

tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
events = []
sys.modules["plugin_events"] = type(sys)("plugin_events")
sys.modules["plugin_events"].events = events


def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)


PLUGIN = """from plugin_events import events
events.append('load {name}')
NAME = '{name}'
def run(value):
    return {expr}
"""
write("plugins/__init__.py", "from plugin_events import events\nevents.append('load plugins')\n")
write("plugins/upper.py", PLUGIN.format(name="upper", expr="value.upper()"))
write("plugins/reverse.py", PLUGIN.format(name="reverse", expr="value[::-1]"))
write("plugins/count.py", PLUGIN.format(name="count", expr="len(value)"))
write("plugins/broken.py", "from plugin_events import events\nevents.append('load broken')\nraise RuntimeError('plugin broken at import')\n")
write("plugins/cyclic.py", "import __main__\nfrom plugin_events import events\nevents.append('load cyclic')\nSELF = __main__.cyclic\n")
write("plugins/registry.py", "lazy from plugins import upper, reverse\nfrom plugin_events import events\nevents.append('load registry')\nORDER = ('upper', 'reverse')\ndef pipeline(value):\n    for plugin in (upper, reverse):\n        value = plugin.run(value)\n    return value\n")

lazy from plugins import upper, reverse, count, broken
lazy from plugins import cyclic
lazy import plugins.registry
lazy import plugins_not_installed

print("after statements:", events)
print("lazy:", sorted(n for n in sys.lazy_modules if n.startswith("plugins")))


def call(name, plugin_thunk, value):
    try:
        plugin = plugin_thunk()
        result = plugin.run(value)
        print(f"{name}: {result!r}")
    except ImportCycleError as exc:
        print(f"{name}: cycle -> {exc}")
    except ModuleNotFoundError as exc:
        print(f"{name}: not installed ({exc.name})")
    except ImportError as exc:
        print(f"{name}: import error {type(exc).__name__}")
    except RuntimeError as exc:
        print(f"{name}: failed -> {exc} (cause: {exc.__cause__})")


call("upper", lambda: upper, "hello")
print("events:", events)
call("count", lambda: count, "hello")
call("broken", lambda: broken, "x")
call("broken again", lambda: broken, "x")
call("cyclic", lambda: cyclic, "x")
call("missing", lambda: plugins_not_installed, "x")
print("events:", events)

events.clear()
print(plugins.registry.pipeline("abc"))
print("events:", events)
print("reverse bound as:", type(globals()["reverse"]).__name__)
print(reverse.NAME, type(globals()["reverse"]).__name__)

# Second phase: the filter forces specific plugins to load eagerly.
write("plugins/eager_one.py", PLUGIN.format(name="eager_one", expr="1"))
write("plugins/lazy_two.py", PLUGIN.format(name="lazy_two", expr="2"))
import importlib
importlib.invalidate_caches()
seen = []


def keep_lazy(importer, name, fromlist):
    seen.append((importer, name, fromlist))
    return not (fromlist and "eager_one" in fromlist)


events.clear()
sys.set_lazy_imports_filter(keep_lazy)
lazy from plugins import eager_one
lazy from plugins import lazy_two
sys.set_lazy_imports_filter(None)
print("filter calls:", seen)
print("events:", events)
print(eager_one.run(None), lazy_two.run(None), events)

loaded = sorted(n for n in sys.modules if n.startswith("plugins"))
print("loaded:", loaded)
print("still lazy:", sorted(n for n in sys.lazy_modules if n.startswith("plugins")))
