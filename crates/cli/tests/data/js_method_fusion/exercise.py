# RUN: --jit=off --baseline=off --driver=threaded %s
# RUN: --jit=off --baseline=off --driver=match %s
# RUN: --jit=off --baseline=off --driver=threaded --step-reenter %s
# RUN: --jit=off --baseline=off --driver=threaded --deopt-stress %s
import gc, js_method_fusion as js
gc.set_threshold(1)
assert js.exercise() == 'ok'
