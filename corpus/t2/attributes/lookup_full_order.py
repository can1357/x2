# tier: 2
# features: attributes, getattr
# expect: stdout
class D:
    def __get__(self, obj, owner): return 'data'
    def __set__(self, obj, value): pass
class N:
    def __get__(self, obj, owner): return 'nondata'
class C:
    data = D(); nondata = N(); plain = 'class'
    def __getattr__(self, name): return 'fallback'
c = C(); vars(c).update(data='instance', nondata='instance', plain='instance')
print(c.data, c.nondata, c.plain, c.absent)
del c.nondata; del c.plain
print(c.nondata, c.plain)
