# tier: 6
# features: decimal
# expect: stdout
# decimal is the C accelerator (_decimal over libmpdec): its types, messages and context.
import decimal
from decimal import Decimal, Context, localcontext, getcontext

print(decimal.Decimal.__module__, type(decimal.Decimal).__name__, decimal.HAVE_CONTEXTVAR)
print(Decimal.__mro__, decimal.InvalidOperation.__mro__)
print(getcontext())
print(Decimal("1.1") + Decimal("2.2"), Decimal(1) / Decimal(7), Decimal(2).sqrt())
print(Decimal(0.1), Decimal.from_float(1.5), Decimal("1.30").normalize(), Decimal("-0"))
print(repr(Decimal("NaN")), repr(Decimal("-Infinity")))
print(Decimal("7.325").quantize(Decimal(".01"), rounding=decimal.ROUND_DOWN))
print(hash(Decimal("1.5")) == hash(1.5), hash(Decimal(10**30)) == hash(10**30))
print(Decimal("3.14159").as_integer_ratio(), Decimal(255).to_integral_value(), int(Decimal("-7.9")))
print(format(Decimal("1234567.891"), ",.2f"), format(Decimal("0.000123"), ".2e"), f"{Decimal('5'):>6}")
for bad in ["abc", "1.2.3", ""]:
    try:
        Decimal(bad)
    except decimal.InvalidOperation as e:
        print(type(e).__name__, e.args)
with localcontext() as ctx:
    ctx.prec = 5
    ctx.traps[decimal.Inexact] = True
    try:
        Decimal(1) / Decimal(3)
    except decimal.Inexact as e:
        print("Inexact", e.args, sorted(k.__name__ for k, v in ctx.flags.items() if v))
    print(ctx.prec, getcontext().prec)
c = Context(prec=3, rounding=decimal.ROUND_UP, Emin=-9, Emax=9, traps=[])
print(c, c.add(Decimal("1.234"), 1), c.divide(1, 0), c.flags[decimal.DivisionByZero])
for args in [(1, "x"), ("1", 2.5)]:
    try:
        print(Decimal(args[0]) + args[1])
    except TypeError as e:
        print("TypeError", e)
try:
    Context(prec=0)
except ValueError as e:
    print("ValueError", e)
try:
    getcontext().rounding = "bogus"
except TypeError as e:
    print("TypeError", e)
print(Decimal("1.5").__round__(), round(Decimal("2.675"), 2), divmod(Decimal(7), Decimal(-2)))
print(Decimal("12.5").compare_total(Decimal("12.50")), Decimal(10).logb(), Decimal(8).ln())
print(sorted([Decimal("2"), Decimal("1.5"), Decimal("-1")]), max(Decimal(1), 2), Decimal(3) ** 3)
