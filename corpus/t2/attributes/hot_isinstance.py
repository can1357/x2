# tier: 2
# features: quickening, isinstance
# expect: stdout


class Base:
    pass


class Child(Base):
    pass


class Liar:
    @property
    def __class__(self):
        return int


class Meta(type):
    def __instancecheck__(cls, instance):
        return instance == 42


class Checked(metaclass=Meta):
    pass


def check(value, cls):
    return isinstance(value, cls)


samples = [1, "s", 2.5, True, None, [], Child(), Base(), Liar(), 42]
classes = [int, str, (int, float), Base, Child, object, bool, Checked, (list, Base), (str, Checked)]
rows = []
for _ in range(40):
    for cls in classes:
        rows.append(tuple(check(value, cls) for value in samples))
print(rows[-len(classes):] == rows[: len(classes)])
for row in rows[: len(classes)]:
    print(row)
for value, cls in [("s", (int, "a")), (1, (int, "a")), (1, "a"), (Liar(), (str, "a"))]:
    for _ in range(3):
        try:
            print(check(value, cls))
        except TypeError as error:
            print("TypeError", error)
