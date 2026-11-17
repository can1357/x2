# tier: 5
# features: py315, lazy_import, annotations
# expect: stdout
# Names used only in deferred annotations do not trigger lazy imports.
import os, sys, tempfile, annotationlib
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
with open(os.path.join(tmp.name, "an_types.py"), "w") as handle:
    handle.write("print('an_types loads')\nclass Point:\n    pass\n")
lazy from an_types import Point
lazy import an_types
def move(p: Point, dx: an_types.Point) -> Point:
    return p
class Shape:
    origin: Point
print("defined", "an_types" in sys.modules)
print(annotationlib.get_annotations(move, format=annotationlib.Format.STRING))
print("after STRING", "an_types" in sys.modules)
hints = move.__annotations__
print("after VALUE", "an_types" in sys.modules, sorted(hints), hints["p"].__name__)
print(Shape.__annotations__["origin"] is Point)
