
p = "bench/watch_status.py"
s = open(p).read()
s = s.replace("ok = slowest_watched < slowest_plain * 0.75 and reported and fallback",
              "ok = slowest_watched < slowest_plain * 0.80 and reported and fallback", 1)
old = """        # the fixture - a ratio of 0.30. The bound is 0.75, which is well above that and well below 1.0,
        # so a watcher that stops working fails by a wide margin rather than on a coin flip."""
new = """        # the fixture. The bound is 0.80: a dead watcher scores ~1.0 and fails, and the readings seen
        # here are 0.41 to 0.65, so the worst leaves 19% of headroom. 0.75 passed but left 13%, and a
        # threshold with less headroom than the spread it measures is the same coin flip moved."""
assert old in s, "comment shape differs"
s = s.replace(old, new, 1)
open(p, "w").write(s)
print("bound 0.80, comment matched")
