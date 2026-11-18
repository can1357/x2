# tier: 6
# features: import, native_modules
# expect: stdout
# Native modules imported again after `del sys.modules[name]` (part 2 of 3): objects
# made before still work with the module imported again; interpreter-wide settings are kept.
import sys
import importlib


def again(name):
    del sys.modules[name]
    return importlib.import_module(name)


import _struct
st = _struct.Struct("<ih")
_struct2 = again("_struct")
print("_struct:", st.pack(1, 2), _struct2.unpack("<ih", st.pack(3, 4)), _struct2.calcsize("<ih"))

import _contextvars
var = _contextvars.ContextVar("var", default=0)
_contextvars2 = again("_contextvars")
token = var.set(7)
print("_contextvars:", var.get(), _contextvars2.copy_context().run(var.get), type(var) is _contextvars2.ContextVar)
var.reset(token)

import _datetime
day = _datetime.date(2024, 2, 28)
_datetime2 = again("_datetime")
print("_datetime:", day + _datetime2.timedelta(days=2), type(day) is _datetime2.date)

import array
arr = array.array("i", [1, 2])
again("array")
arr.append(3)
print("array:", arr.tolist(), arr.tobytes() == array.array("i", [1, 2, 3]).tobytes())
