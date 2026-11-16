# tier: 7
# features: program, classes, exceptions, property
# expect: stdout
class InsufficientFunds(Exception):
    pass

class Account:
    def __init__(self, name, cents=0):
        self.name = name
        self._balance = cents
        self.history = []

    @property
    def balance(self):
        return self._balance

    def change(self, amount):
        if self._balance + amount < 0:
            raise InsufficientFunds(self.name, -amount)
        self._balance += amount
        self.history.append(amount)

    def transfer(self, other, amount):
        if amount < 0:
            raise ValueError('negative transfer')
        self.change(-amount)
        try:
            other.change(amount)
        except Exception:
            self.change(amount)
            raise

class FrozenAccount(Account):
    def change(self, amount):
        raise PermissionError('frozen')

a, b = Account('Ada', 1000), Account('Bob')
for amount in (250, 0, 800, -1):
    try:
        a.transfer(b, amount)
        print('sent', amount)
    except (InsufficientFunds, ValueError) as error:
        print(type(error).__name__, error.args)
    print('balances', a.balance, b.balance, 'total', a.balance + b.balance)
try:
    a.transfer(FrozenAccount('ice'), 100)
except PermissionError as error:
    print('rollback', type(error).__name__, a.balance)
print('history', a.history, b.history)
try:
    a.balance = 1
except AttributeError as error:
    print('readonly', type(error).__name__)
