# tier: 6
# features: pyexpat, cpython_suite
# expect: stdout
# An ExternalEntityParserCreate() child is not a root parser: the amplification setters
# raise "parser must be a root parser" (after checking the argument), and it inherits the
# parent's reparse deferral (test_pyexpat).
from xml.parsers import expat

parser = expat.ParserCreate()
child = parser.ExternalEntityParserCreate(None)
for name, value in [("SetBillionLaughsAttackProtectionActivationThreshold", 12345),
                    ("SetBillionLaughsAttackProtectionMaximumAmplification", 123.45),
                    ("SetBillionLaughsAttackProtectionMaximumAmplification", 0.5),
                    ("SetAllocTrackerActivationThreshold", 12345),
                    ("SetAllocTrackerActivationThreshold", -5),
                    ("SetAllocTrackerMaximumAmplification", 123.45),
                    ("SetAllocTrackerMaximumAmplification", float("nan"))]:
    for target in (parser, child):
        try:
            print(name, getattr(target, name)(value))
        except (expat.ExpatError, ValueError, TypeError) as e:
            print(name, type(e).__name__, e, getattr(e, "code", None))
for enabled in (True, False):
    parser = expat.ParserCreate()
    parser.SetReparseDeferralEnabled(enabled)
    child = parser.ExternalEntityParserCreate(None)
    grandchild = child.ExternalEntityParserCreate("ctx")
    print(enabled, child.GetReparseDeferralEnabled(), grandchild.GetReparseDeferralEnabled())
