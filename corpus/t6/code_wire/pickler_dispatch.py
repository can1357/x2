# tier: 6
# features: pickle
# expect: stdout

import io
import pickle
from types import MemberDescriptorType


class Packet:
    pass


class Switch:
    pass


class CustomPickler(pickle.Pickler):
    dispatch_table = {Packet: lambda value: (str, ('class table',))}


output = io.BytesIO()
pickler = CustomPickler(output)


def switch_table(value):
    descriptor.__set__(pickler, {Packet: lambda packet: (str, ('later table',))})
    return str, ('switched',)


table = {Packet: lambda value: (str, ('instance table',)), Switch: switch_table}
descriptor = pickle.Pickler.dispatch_table
print(isinstance(descriptor, MemberDescriptorType))

# Assigning the shadowing attribute alone does not change the native table.
pickler.dispatch_table = table
pickler.dump(Packet())
print(pickle.loads(output.getvalue()))

# As in loky, set the base member even though the subclass shadows it.
output.seek(0)
output.truncate()
pickler.clear_memo()
descriptor.__set__(pickler, table)
pickler.dump((Packet(), Switch(), Packet()))
print(pickle.loads(output.getvalue()))
