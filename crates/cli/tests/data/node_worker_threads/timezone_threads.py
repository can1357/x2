# RUN: %s
# STDOUT: ../ok.out
# ONLY: macos linux
# ENV: TZ=America/New_York

import threading
import time

count = 8
start = threading.Barrier(count)
completed = [False] * count
expected = time.tzname
local = time.localtime(0)
plain = tuple(local)


def refresh(index):
    start.wait()
    for _ in range(100):
        time.tzset()
        assert time.tzname == expected
        assert time.localtime(0).tm_zone == local.tm_zone
        assert time.strftime('%Z', plain) == local.tm_zone
        assert time.mktime(plain) == 0
    completed[index] = True


threads = [threading.Thread(target=refresh, args=(index,)) for index in range(count)]
for thread in threads:
    thread.start()
for thread in threads:
    thread.join()
assert all(completed)
print('ok')
