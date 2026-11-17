# tier: 6
# features: cmath, complex
# expect: stdout
import cmath
for z in [0j, 1 + 1j, -1 + 0j, -1 - 0j, complex(0, -2), 1e-300 + 1e300j]:
    print(z, cmath.sqrt(z), cmath.exp(z) if abs(z) < 100 else "skip", cmath.phase(z), cmath.polar(z))
print(cmath.log(-1), cmath.log(100, 10), cmath.log10(1j), cmath.rect(2, cmath.pi / 2))
print(cmath.isclose(1 + 1j, 1 + 1.0000000001j), cmath.isinf(complex("inf+1j")), cmath.isnan(complex("nan")))
print(cmath.acos(2), cmath.atanh(0.5), cmath.sinh(1j), cmath.tau, cmath.infj)
for bad in [lambda: cmath.log(0), lambda: cmath.sqrt("x"), lambda: cmath.exp(1000)]:
    try:
        bad()
    except (ValueError, TypeError, OverflowError) as error:
        print(type(error).__name__ + ":", error)
