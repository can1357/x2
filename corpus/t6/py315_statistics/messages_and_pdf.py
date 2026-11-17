# tier: 6
# features: py315, statistics
# expect: stdout
# statistics messages and NormalDist.pdf in 3.15.
import statistics as st
for thunk in (lambda: st.geometric_mean([1, -2]), lambda: st.harmonic_mean([1, -1]),
              lambda: st.geometric_mean([]), lambda: st.fmean([]), lambda: st.mean([])):
    try:
        print(thunk())
    except st.StatisticsError as exc:
        print("StatisticsError", exc, exc.args)
print(st.fmean([1, 2, 3, 4]), st.fmean(iter([1.5, 2.5])), st.fmean([1, 2], weights=[3, 1]))
print(st.fmean(x for x in range(1, 101)))
nd = st.NormalDist(10, 2)
print(round(nd.pdf(10), 15), round(nd.pdf(12), 15), round(nd.pdf(4), 15))
print(st.NormalDist(0, 1).pdf(0) == 1 / (2 * 3.141592653589793) ** 0.5)
try:
    st.NormalDist(0, 0).pdf(0)
except st.StatisticsError as exc:
    print("StatisticsError", exc)
print(st.geometric_mean([1, 4]), st.median([3, 1, 2]), st.mode("aab"))
