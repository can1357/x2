# tier: 6
# features: py315, enum
# expect: stdout
# enum.__all__ now exports show_flag_values and bin.
import enum
print("show_flag_values" in enum.__all__, "bin" in enum.__all__)
print(enum.bin(5), enum.bin(-5), enum.bin(5, 8), enum.bin(0))
class F(enum.Flag):
    A = 1
    B = 2
    AB = 3
    C = 8
print(enum.show_flag_values(11), enum.show_flag_values(0), enum.show_flag_values(F.AB.value))
print(list(F), [m.name for m in F.AB], F.AB in F.__members__.values())
print(hasattr(enum, "_stdlib_enums"))
class Shape(enum.StrEnum):
    SQUARE = enum.auto()
    ROUND = "circle"
print(list(Shape), Shape.SQUARE.upper(), Shape("circle"))
print(repr(enum.FlagBoundary.KEEP), enum.EnumCheck.UNIQUE)
