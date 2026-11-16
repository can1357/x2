# tier: 6
# features: enum
# expect: stdout
from enum import StrEnum, auto
class E(StrEnum):
    HELLO = auto()
    OTHER = 'custom'
print(str(E.HELLO), E.HELLO == 'hello', isinstance(E.HELLO, str))
print(E('custom').name, [x.value for x in E])
