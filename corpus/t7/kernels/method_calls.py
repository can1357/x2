# tier: 7
# features: kernel, classes, inheritance, methods
# expect: stdout
class Base:
    offset = 7

    def inherited(self, value):
        return value + self.offset


class Middle(Base):
    pass


class Worker(Middle):
    def instance(self, value):
        return value + 1

    @staticmethod
    def static(value):
        return value * 2

    @classmethod
    def class_method(cls, value):
        return value + cls.offset


def main():
    worker = Worker()
    bound = worker.instance
    total = 0
    for i in range(193):
        value = i % 101
        total += worker.instance(value)
        total += worker.inherited(value)
        total += worker.static(value)
        total += worker.class_method(value)
        total += bound(value)
    print(total)


main()
