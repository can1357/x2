# tier: 6
# features: importlib
# expect: stdout
# The import system's finder, loader and spec classes are ordinary mutable classes.
import _frozen_importlib
import _frozen_importlib_external
import importlib.machinery as machinery

classes = [
    _frozen_importlib.BuiltinImporter,
    _frozen_importlib.FrozenImporter,
    _frozen_importlib.ModuleSpec,
    _frozen_importlib_external.PathFinder,
    _frozen_importlib_external.FileFinder,
    _frozen_importlib_external.SourceFileLoader,
    _frozen_importlib_external.SourcelessFileLoader,
    _frozen_importlib_external.ExtensionFileLoader,
    _frozen_importlib_external.NamespaceLoader,
    _frozen_importlib_external._NamespacePath,
]
for cls in classes:
    cls.probe_attribute = cls.__name__
    print(cls.__name__, cls.probe_attribute)
    del cls.probe_attribute
    print(hasattr(cls, "probe_attribute"))
print(machinery.SourceFileLoader is _frozen_importlib_external.SourceFileLoader)
