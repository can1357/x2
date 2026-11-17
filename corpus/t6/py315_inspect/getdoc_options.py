# tier: 6
# features: py315, inspect
# expect: stdout
# inspect.getdoc gained fallback_to_class_doc and inherit_class_doc in 3.15.
import inspect
print(inspect.signature(inspect.getdoc))
class Base:
    """Base docstring."""
    def method(self):
        """Base method doc."""
class Child(Base):
    def method(self):
        pass
class Grand(Child):
    """Grand docstring."""
for obj in (Base, Child, Grand, Base(), Child(), Child.method, Child().method):
    label = getattr(obj, "__qualname__", type(obj).__qualname__ + "()")
    print(label, "|", inspect.getdoc(obj), "|", inspect.getdoc(obj, inherit_class_doc=False),
          "|", inspect.getdoc(obj, fallback_to_class_doc=False))
print(inspect.getdoc(3, fallback_to_class_doc=False), inspect.getdoc(3)[:20])
print(inspect.signature(inspect.getfullargspec))
def f(a: "int", *, b: list[int] = []) -> None:
    pass
print(inspect.getfullargspec(f).annotations)
print(inspect.getfullargspec(f, annotation_format=inspect.Format.STRING).annotations)
