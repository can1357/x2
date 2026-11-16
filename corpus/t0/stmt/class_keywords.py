class C(Base, metaclass=Meta):
    pass
class D(Base, flag=True, **options):
    pass
pass
