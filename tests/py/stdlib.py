#!/usr/bin/python3
# CPython as an ABI workout: threads, subprocess, select, mmap, signals, files.
import os, sys, threading, subprocess, json, hashlib, time, tempfile, signal, mmap, select, struct, zlib, queue, socket
print("python", sys.version_info[:2] >= (3, 8))
# threads + queue + locks
q = queue.Queue(); out = []
def w(i):
    s = sum(range(i * 10000)); q.put((i, s))
ts = [threading.Thread(target=w, args=(i,)) for i in range(8)]
[t.start() for t in ts]; [t.join() for t in ts]
while not q.empty(): out.append(q.get())
print("threads", sorted(out)[-1])
# subprocess via fork/exec + pipes
r = subprocess.run(["/bin/sh", "-c", "echo hi; echo err >&2; exit 3"], capture_output=True, text=True)
print("subprocess", r.returncode, r.stdout.strip(), r.stderr.strip())
p = subprocess.Popen(["cat"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
o, _ = p.communicate(b"x" * 200000)
print("communicate", len(o), p.returncode)
# files, tempdir, os.walk, json, hashing, zlib
with tempfile.TemporaryDirectory() as d:
    for i in range(20):
        os.makedirs(f"{d}/a/b{i % 3}", exist_ok=True)
        with open(f"{d}/a/b{i % 3}/f{i}.json", "w") as f: json.dump({"i": i, "v": list(range(i))}, f)
    n = sum(len(fs) for _, _, fs in os.walk(d))
    h = hashlib.sha256()
    for root, _, fs in sorted(os.walk(d)):
        for fn in sorted(fs):
            with open(os.path.join(root, fn), "rb") as f: h.update(f.read())
    print("files", n, h.hexdigest()[:16])
    with open(f"{d}/m", "wb") as f: f.write(b"\0" * 8192)
    with open(f"{d}/m", "r+b") as f:
        m = mmap.mmap(f.fileno(), 8192); m[100:105] = b"hello"; m.flush(); m.close()
    with open(f"{d}/m", "rb") as f: print("mmap", f.read()[100:105])
print("zlib", zlib.crc32(zlib.compress(b"abc" * 1000)) & 0xffff)
# signals + timers
got = []
signal.signal(signal.SIGALRM, lambda s, f: got.append(s))
signal.setitimer(signal.ITIMER_REAL, 0.05)
time.sleep(0.2)
print("sigalrm", got)
# select on a pipe
r, w2 = os.pipe()
os.write(w2, b"z")
print("select", select.select([r], [], [], 1)[0] == [r])
ep = select.epoll(); ep.register(r, select.EPOLLIN); print("epoll", len(ep.poll(1)))
# unix sockets
a, b = socket.socketpair()
a.sendall(b"ping"); print("socketpair", b.recv(10))
print("struct", struct.calcsize("P"), os.cpu_count() >= 1)
