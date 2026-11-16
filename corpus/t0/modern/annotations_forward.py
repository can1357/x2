module_value: Later
def function(value: Later) -> Later:
    return value
class Later:
    member: Later
    def method(self, x: Later) -> Later: return x
