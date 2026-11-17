# tier: 6
# features: symtable
# expect: stdout
import symtable

SOURCE = '''
import mod
counter = 0
def make(n, *rest, key=None):
    total = n
    def add(k):
        nonlocal total
        total += k + counter
        return total
    return add
class Box:
    size = 1
    def get(self):
        return self.size
    def put(self, v): pass
type Pair[A] = tuple[A, A]
'''
top = symtable.symtable(SOURCE, "api.py", "exec")
print(top.get_type(), top.get_name(), top.get_lineno(), top.is_optimized(), top.is_nested())
print(sorted(top.get_identifiers()), top.has_children())
for child in top.get_children():
    print(child.get_type(), child.get_name(), child.get_lineno(), type(child).__name__)
make = top.lookup("make").get_namespace()
print(make.get_parameters(), make.get_locals(), make.get_globals(), make.get_frees())
add = make.lookup("add").get_namespace()
print(add.get_frees(), add.get_nonlocals(), add.get_locals(), add.get_globals())
for name in ("total", "k", "counter"):
    sym = add.lookup(name)
    print(name, sym.is_referenced(), sym.is_parameter(), sym.is_global(), sym.is_nonlocal(),
          sym.is_declared_global(), sym.is_local(), sym.is_free(), sym.is_assigned(),
          sym.is_namespace(), sym.is_annotated())
print(make.lookup("total").is_cell(), make.lookup("rest").is_parameter())
box = top.lookup("Box").get_namespace()
print([c.get_name() for c in box.get_children()], box.lookup("size").is_assigned())
print(top.lookup("mod").is_imported(), top.lookup("make").is_namespace())
print(repr(top.lookup("counter")))
print(len(top.lookup("Pair").get_namespaces()))
try:
    top.lookup("missing")
except KeyError as e:
    print("KeyError", e)
print(str(top.get_children()[0]).split("(")[0])
