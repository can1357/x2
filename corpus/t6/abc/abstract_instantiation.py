# tier: 6
# features: abc
# expect: stdout
from abc import ABC, abstractmethod
class Base(ABC):
    @abstractmethod
    def run(self): return 'base'
try: Base()
except Exception as e: print(type(e).__name__)
class Child(Base):
    def run(self): return super().run() + '-child'
print(Child().run())
