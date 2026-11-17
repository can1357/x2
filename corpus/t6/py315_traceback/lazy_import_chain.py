# tier: 6
# features: py315, traceback, lazy_import
# expect: stdout
# traceback renders lazy-import failures with their chained cause.
import traceback
lazy import tb_missing_module_zz
try:
    tb_missing_module_zz.attr
except ImportError as exc:
    caught = exc
lines = traceback.format_exception(caught)
text = "".join(lines)
print(type(caught).__name__, "|", caught)
print("direct cause banner" , "The above exception was the direct cause" in text)
print([l for l in text.splitlines() if not l.startswith(" ")])
te = traceback.TracebackException.from_exception(caught)
print(te.exc_type_qualname, te.__cause__.exc_type_qualname, str(te.__cause__))
print("".join(traceback.format_exception_only(caught)).strip())
print(traceback.format_exception_only(caught.__cause__)[-1].strip())
