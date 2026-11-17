# tier: 7
# features: py315, functools, dataclasses, frozendict, sentinel
# expect: stdout
# Memoised pricing over immutable records: lru_cache keyed by frozendicts,
# singledispatchmethod with staticmethod/classmethod variants, dataclasses
# holding frozendict fields and the MISSING sentinel.
from dataclasses import dataclass, field, asdict, fields, MISSING, KW_ONLY, replace
from functools import lru_cache, singledispatchmethod

NO_DISCOUNT = sentinel("NO_DISCOUNT")


@dataclass(frozen=True)
class Product:
    sku: str
    price: int
    _: KW_ONLY
    attrs: frozendict = field(default_factory=frozendict)
    discount: object = NO_DISCOUNT


@dataclass(frozen=True)
class Basket:
    owner: str
    lines: frozendict = field(default_factory=frozendict)

    def add(self, sku, qty=1):
        return replace(self, lines=self.lines | {sku: self.lines.get(sku, 0) + qty})


CATALOGUE = frozendict({
    "pen": Product("pen", 120, attrs=frozendict(color="blue")),
    "pad": Product("pad", 300, discount=10),
    "ink": Product("ink", 450, attrs=frozendict(volume=50), discount=25),
})

calls = []


@lru_cache(maxsize=None)
def basket_total(lines):
    calls.append(tuple(lines))
    total = 0
    for sku, qty in lines.items():
        product = CATALOGUE[sku]
        price = product.price
        if product.discount is not NO_DISCOUNT:
            price = price * (100 - product.discount) // 100
        total += price * qty
    return total


class Formatter:
    @singledispatchmethod
    def show(self, value):
        return f"<{type(value).__name__}>"

    @show.register
    def _(self, value: int):
        return f"{value // 100}.{value % 100:02d}"

    @show.register
    @staticmethod
    def _(value: frozendict):
        return ", ".join(f"{k}x{v}" for k, v in value.items()) or "(empty)"

    @show.register(Product)
    @classmethod
    def _(cls, value):
        return f"{cls.__name__}:{value.sku}"


fmt = Formatter()
b = Basket("ann")
for sku, qty in [("pen", 2), ("ink", 1), ("pen", 1), ("pad", 3)]:
    b = b.add(sku, qty)
    print(fmt.show(b.lines), "=", fmt.show(basket_total(b.lines)))

same = Basket("bob", frozendict(pad=3, pen=3, ink=1))
print("reordered lines equal:", same.lines == b.lines, fmt.show(basket_total(same.lines)))
print("cache:", basket_total.cache_info(), "computations:", len(calls))
print(fmt.show(CATALOGUE["ink"]), fmt.show(None), fmt.show(Basket("x").lines))

print(asdict(b))
print(asdict(CATALOGUE["ink"]))
for f in fields(Product):
    default = "MISSING" if f.default is MISSING else repr(f.default)
    factory = "MISSING" if f.default_factory is MISSING else f.default_factory.__name__
    print(f"  {f.name:9} kw_only={f.kw_only!s:5} default={default:12} factory={factory}")
print(Product.__doc__)

try:
    b.lines["pen"] = 0
except TypeError as exc:
    print("TypeError", exc)
try:
    basket_total(dict(b.lines))
except TypeError as exc:
    print("TypeError", exc)

baskets = {b: "ann's", same: "bob's", Basket("ann", b.lines): "ann again"}
print(len(baskets), sorted(baskets.values()))
print(hash(b) == hash(Basket("ann", frozendict(dict(b.lines)))))
