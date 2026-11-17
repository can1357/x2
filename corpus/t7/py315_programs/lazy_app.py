# tier: 7
# features: py315, lazy_import, import, packages, sys
# expect: stdout
# An application package whose modules use lazy imports throughout; startup
# executes only what is needed, and 'all' mode makes plain imports lazy.
import os
import sys
import tempfile

tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
trace = []
sys.modules["app_trace"] = type(sys)("app_trace")
sys.modules["app_trace"].trace = trace


def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write("from app_trace import trace\ntrace.append(__name__)\n" + text)


write("app/__init__.py", "lazy from .cli import main\nlazy from . import db, web\nVERSION = '1.0'\n")
write("app/cli.py", "lazy from .commands import serve, migrate\nlazy import app.util\n"
      "def main(argv):\n    cmd = {'serve': serve, 'migrate': migrate}[argv[0]]\n    return cmd.run(app.util.normalize(argv[1:]))\n")
write("app/commands/__init__.py", "")
write("app/commands/serve.py", "lazy from app import web\ndef run(args):\n    return web.start(args)\n")
write("app/commands/migrate.py", "lazy from app import db\ndef run(args):\n    return db.migrate(args)\n")
write("app/util.py", "def normalize(args):\n    return [a.lower() for a in args]\n")
write("app/web.py", "lazy import app.db as database\ndef start(args):\n    return f'web on {args} with {database.NAME}'\n")
write("app/db.py", "NAME = 'sqlite'\ndef migrate(args):\n    return f'migrated {args}'\n")
write("app/heavy.py", "DATA = list(range(5))\n")
write("app/eager_user.py", "import app.heavy\nfrom app.util import normalize\ndef go():\n    return app.heavy.DATA[-1], normalize(['X'])\n")

import app
print("after import app:", trace, app.VERSION)
print(app.main(["migrate", "V2", "Fast"]))
print("trace:", trace)
trace.clear()
print(app.main(["serve", "PORT80"]))
print("trace:", trace)
print("app.db proxy?", type(app.__dict__["db"]).__name__, "web:", type(app.__dict__["web"]).__name__)
print(app.db.NAME, type(app.__dict__["db"]).__name__)

trace.clear()
sys.set_lazy_imports("all")
import app.eager_user
print("all-mode import:", trace)
print(app.eager_user.go(), trace)
sys.set_lazy_imports("normal")

modules = sorted(m for m in sys.modules if m == "app" or m.startswith("app."))
print("loaded:", modules)
print("pending lazy:", sorted(m for m in sys.lazy_modules if m.startswith("app")))
counts = {}
for name in trace:
    counts[name] = counts.get(name, 0) + 1
print("each module executed once:", all(v == 1 for v in counts.values()))

# Third phase: a module opting in through __lazy_modules__, and a lazy
# self-reference that is reported as ImportCycleError.
write("app/plugins.py", "__lazy_modules__ = ['app.optional']\nimport app.optional\nimport app.util\n"
      "def describe():\n    return (type(globals()['app']).__name__, app.optional.FEATURE)\n")
write("app/optional.py", "FEATURE = 'optional feature'\n")
write("app/selfish.py", "import app\nME = app.selfish_proxy\n")
import importlib
importlib.invalidate_caches()
trace.clear()
import app.plugins
print("plugins import ran:", trace)
print(app.plugins.describe(), trace)
lazy import app.selfish as selfish_proxy
app.selfish_proxy = globals()["selfish_proxy"]
try:
    selfish_proxy.ME
except ImportCycleError as exc:
    print("cycle:", type(exc).__name__, exc)
except ImportError as exc:
    print("import error:", type(exc).__name__, exc)
print("selfish loaded:", "app.selfish" in sys.modules)

# Removing a module from sys.modules makes the next lazy import run it again.
del sys.modules["app.db"]
trace.clear()
lazy import app.db as fresh_db
print("before use:", trace)
print(fresh_db.NAME, trace, fresh_db is not app.__dict__["db"])
