# tier: 6
# features: enum
# expect: stdout
from enum import Enum
class Direction(Enum):
    LEFT = -1
    RIGHT = 1
    def move(self, x): return x + self.value
    @property
    def label(self): return self.name.lower()
print(Direction.LEFT.move(4), Direction.RIGHT.label)
