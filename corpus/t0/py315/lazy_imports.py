lazy import json
lazy import os.path
lazy import xml.etree.ElementTree as ET
lazy import a, b.c as d, e.f
lazy from collections import OrderedDict
lazy from collections.abc import (Mapping, Sequence,)
lazy from . import sibling
lazy from .. import parent as p
lazy from .package.module import name as alias
lazy from ... import top
lazy  import   spaced
lazy\
import continued
if flag:
    lazy import conditional
else:
    lazy from conditional import other
while flag:
    lazy import looped
    break
for item in items:
    lazy from loop import body
with manager:
    lazy import inside_with
match subject:
    case 1:
        lazy import in_case
import eager; lazy import lazy_after_semicolon
