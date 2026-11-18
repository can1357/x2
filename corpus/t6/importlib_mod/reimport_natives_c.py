# tier: 6
# features: import, native_modules
# expect: stdout
# Native modules imported again after `del sys.modules[name]` (part 3 of 3): objects
# made before still work with the module imported again; interpreter-wide settings are kept.
import sys
import importlib


def again(name):
    del sys.modules[name]
    return importlib.import_module(name)


import _random
rng = _random.Random(1)
first = rng.random()
_random2 = again("_random")
print("_random:", round(first, 6), round(_random2.Random(1).random(), 6))

import _operator
getter = _operator.itemgetter(1)
_operator2 = again("_operator")
print("_operator:", getter("abc"), _operator2.add(2, 3), _operator2.attrgetter("real")(3))

import _queue
queue = _queue.SimpleQueue()
queue.put(1)
_queue2 = again("_queue")
queue.put(2)
print("_queue:", queue.get(), queue.get(), queue.empty(), _queue2.SimpleQueue().empty())

import _json
scanner = _json.make_scanner
_json2 = again("_json")
import json
print("_json:", json.loads('{"a": [1, 2.5, null]}'), _json2.encode_basestring_ascii("é"))

import atexit
atexit.register(print, "atexit: registered before the re-import ran")
again("atexit")


