
p = "bench/watch_status.py"
s = open(p).read()
old = """        # the fixture - a ratio of 0.30. The bound is 0.75, which is well above that and well below 1.0,
        # so a watcher that stops working fails by a wide margin rather than on a coin flip."""
new = """        # the fixture. The bound is 0.80: a dead watcher scores ~1.0 and fails, and the worst reading
        # seen here is 0.65, which leaves 19% of headroom. A tighter bound (0.75) passed on this
        # machine but left only 13%, and a threshold with less headroom than the spread it measures is
        # the same coin flip in a new place."""
assert old in s
s = s.replace(old, new, 1)
s = s.replace("ok = slowest_watched < slowest_plain * 0.75 and reported and fallback",
              "ok = slowest_watched < slowest_plain * 0.80 and reported and fallback", 1)
open(p, "w").write(s)
print("bound at 0.80")
