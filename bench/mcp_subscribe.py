"""Drive the real stdio server: subscribe, commit from another process, expect one update."""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time

GESTA = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                     "target/release/gesta")
ROOT = os.path.join(tempfile.gettempdir(), f"gesta_mcp_subscribe_{os.getpid()}")
if not os.path.exists(GESTA):
    sys.exit(f"build it first: {GESTA} is missing")
shutil.rmtree(ROOT, ignore_errors=True)
os.makedirs(ROOT)


def run(*args):
    p = subprocess.run([GESTA] + list(args), cwd=ROOT, capture_output=True, text=True)
    if p.returncode != 0:
        sys.exit(f"gesta {args} failed: {p.stdout}{p.stderr}")
    return p.stdout


run("init")
with open(os.path.join(ROOT, "a.txt"), "w") as f:
    f.write("one\n")
run("commit", "-m", "one")

proc = subprocess.Popen([GESTA, "mcp"], cwd=ROOT, stdin=subprocess.PIPE,
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1)
assert proc.stdin and proc.stdout and proc.stderr
lines = []
lock = threading.Lock()


def reader():
    for line in proc.stdout:
        line = line.strip()
        if not line:
            continue
        with lock:
            lines.append(json.loads(line))


threading.Thread(target=reader, daemon=True).start()


def send(msg):
    proc.stdin.write(json.dumps(msg) + "\n")
    proc.stdin.flush()


def wait_for(pred, timeout=6.0):
    end = time.time() + timeout
    while time.time() < end:
        with lock:
            for m in lines:
                if pred(m):
                    return m
        time.sleep(0.05)
    return None


send({"jsonrpc": "2.0", "id": 1, "method": "initialize",
      "params": {"protocolVersion": "2025-06-18", "capabilities": {}}})
init = wait_for(lambda m: m.get("id") == 1)
caps = init["result"]["capabilities"]["resources"]
assert caps.get("subscribe") is True, caps

send({"jsonrpc": "2.0", "id": 2, "method": "resources/subscribe",
      "params": {"uri": "gesta://head/a.txt"}})
sub = wait_for(lambda m: m.get("id") == 2)
assert "result" in sub, sub

send({"jsonrpc": "2.0", "id": 3, "method": "resources/subscribe",
      "params": {"uri": "gesta://head/nope.txt"}})
bad = wait_for(lambda m: m.get("id") == 3)
assert "error" in bad, bad

# A commit from outside the server process is what a person editing files looks like.
with open(os.path.join(ROOT, "a.txt"), "w") as f:
    f.write("two\n")
run("commit", "-m", "two")
note = wait_for(lambda m: m.get("method") == "notifications/resources/updated")
assert note is not None, "no update arrived"
assert note["params"]["uri"] == "gesta://head/a.txt", note

# One change is one update, not one per tick.
time.sleep(1.0)
with lock:
    n = len([m for m in lines if m.get("method") == "notifications/resources/updated"])
assert n == 1, f"{n} updates for one change"

# After unsubscribe the same commit shape stays quiet.
send({"jsonrpc": "2.0", "id": 4, "method": "resources/unsubscribe",
      "params": {"uri": "gesta://head/a.txt"}})
assert "result" in wait_for(lambda m: m.get("id") == 4)
with open(os.path.join(ROOT, "a.txt"), "w") as f:
    f.write("three\n")
run("commit", "-m", "three")
time.sleep(1.2)
with lock:
    n = len([m for m in lines if m.get("method") == "notifications/resources/updated"])
assert n == 1, f"{n} updates after unsubscribe"

proc.stdin.close()
proc.wait(timeout=5)
shutil.rmtree(ROOT, ignore_errors=True)
print("4/4 subscribe checks pass: capabilities, refusal, one update per change, quiet after unsubscribe")
