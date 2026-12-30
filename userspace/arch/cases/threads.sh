# SPDX-License-Identifier: MIT OR Apache-2.0
# Threads of glibc: sort sorts in several of them, and Python's own.

seq 600000 | sort -R > mixed; for n in 1 2 4 8; do sort -n --parallel=$n -S 40M mixed | cksum; done
sort --parallel=4 -S 40M -u -k1.3 mixed | wc -l; sort -c -n <(sort -n --parallel=3 -S 40M mixed); echo "$?"
for i in 1 2 3 4 5 6 7 8; do sort -n --parallel=4 -S 40M mixed | sed -n 300000p & done; wait

python3 - <<'END'
import concurrent.futures, os, queue, subprocess, threading, time

total, lock, line = 0, threading.Lock(), queue.Queue(maxsize=3)

def add():
    global total
    for _ in range(20000):
        with lock:
            total += 1

threads = [threading.Thread(target=add) for _ in range(6)]
for thread in threads: thread.start()
for thread in threads: thread.join()
print("counted", total)

def work():
    while (item := line.get()) is not None: results.append(item * item)

results = []
worker = threading.Thread(target=work, name="worker")
worker.start()
for i in range(100): line.put(i)
line.put(None); worker.join()
print("through a queue", sum(results))

event = threading.Event()
threading.Timer(0.02, event.set).start()
print("a timer", event.wait(10), event.wait(0))
try: queue.Queue().get(timeout=0.02)
except queue.Empty: print("nothing came")

# Without the interpreter's lock while they hash: really at the same time.
import hashlib
data = bytes(3_000_000)
with concurrent.futures.ThreadPoolExecutor(4) as pool:
    print(len(set(pool.map(lambda _: hashlib.sha256(data).hexdigest(), range(12)))), "digest")
    # Each starts a program (vfork, in a process with threads) and reads what it says.
    run = lambda i: int(subprocess.run(["expr", str(i), "+", "1"], capture_output=True).stdout)
    print("programs", sum(pool.map(run, range(40))))
print("the main thread has the ID of the process", threading.get_native_id() == os.getpid(), threading.active_count())
END
echo "$?"
