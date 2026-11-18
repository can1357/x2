# tier: 6
# features: dict, unpacking
# expect: stdout
# {**x}: an AttributeError becomes "not a mapping" only when x has no `keys`
# attribute (CPython 3.15 DICT_UPDATE; test_unpack_ex).
class KeysFails:
    def keys(self):
        raise AttributeError("keys method failed")


class ItemFails:
    def keys(self):
        return ["a"]

    def __getitem__(self, key):
        raise AttributeError("item failed")


class NoAttributes:
    def __getattribute__(self, name):
        raise AttributeError("keys attribute failed")


for cls in (KeysFails, ItemFails, NoAttributes, int):
    for build in (lambda: {**cls()}, lambda: {"z": 0, **cls()}, lambda: dict(**cls())):
        try:
            print(build())
        except Exception as error:
            print(cls.__name__, type(error).__name__, error, error.__context__)
