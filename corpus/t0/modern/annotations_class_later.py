class Forward:
    first: Later
    second: list[Later]
    Later = int
    def method(self, value: Later) -> Later:
        return value
