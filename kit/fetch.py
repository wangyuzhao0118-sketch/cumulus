# 在 Colab VM 上运行：把 Drive 上的文件 / 文件夹复制到 VM 本地盘（训练数据、权重等，读本地盘比读 Drive 挂载快得多）。
# 参数：目标目录  源路径...（/content/drive/MyDrive/ 下的路径）
# 输出：@@DL <已复制字节> <总字节>   @@DONE <目标路径>   @@FAIL <原因>   其余行是说明
#
# 大文件（≥ 64 MB）交给 /content/.cumulus/cp.py：直接调 Drive API，一个文件开 16 条连接分块下载；
# 小文件（数据集里成千上万的图片、文本）用 16 个线程并行从挂载目录复制：DriveFS 每个文件只走一条连接，并行才快。
# 已经存在且大小一样的文件跳过，所以中断后再运行一次会接着复制。
import os, shutil, subprocess, sys, threading, time
from concurrent.futures import ThreadPoolExecutor

BIG = 64 << 20
dest_root = sys.argv[1]
srcs = sys.argv[2:]


def out(line):
    print(line, flush=True)


jobs = []  # (源文件, 目标文件, 大小)
for s in srcs:
    s = s.rstrip("/") or s
    if not os.path.exists(s):
        out(f"@@FAIL 找不到 {s}")
        sys.exit(1)
    base = os.path.basename(s)
    if os.path.isdir(s):
        for root, dirs, files in os.walk(s):
            dirs.sort()
            for f in sorted(files):
                p = os.path.join(root, f)
                rel = os.path.relpath(p, os.path.dirname(s))
                try:
                    jobs.append((p, os.path.join(dest_root, rel), os.path.getsize(p)))
                except OSError:
                    pass
    else:
        jobs.append((s, os.path.join(dest_root, base), os.path.getsize(s)))

total = sum(j[2] for j in jobs)
need = sum(j[2] for j in jobs if not (os.path.exists(j[1]) and os.path.getsize(j[1]) == j[2]))
os.makedirs(dest_root, exist_ok=True)
free = shutil.disk_usage(dest_root).free
if need + (2 << 30) > free:
    out(f"@@FAIL 本地盘空间不够：要 {need / 2**30:.1f} GB，只剩 {free / 2**30:.1f} GB")
    sys.exit(1)
out(f"共 {len(jobs)} 个文件，{total / 2**30:.2f} GB（要复制 {need / 2**30:.2f} GB）→ {dest_root}")

lock = threading.Lock()
done = {"bytes": total - need, "err": None, "files": 0}


def small(job):
    src, dst, size = job
    if os.path.exists(dst) and os.path.getsize(dst) == size:
        return
    if done["err"]:
        return
    try:
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        tmp = os.path.join(os.path.dirname(dst), "." + os.path.basename(dst) + ".part")
        shutil.copyfile(src, tmp)
        os.replace(tmp, dst)
        with lock:
            done["bytes"] += size
            done["files"] += 1
    except Exception as e:
        with lock:
            done["err"] = f"{src}：{e}"


def big(job):
    src, dst, size = job
    if os.path.exists(dst) and os.path.getsize(dst) == size:
        return
    base = done["bytes"]
    p = subprocess.Popen(["python3", "/content/.cumulus/cp.py", src, dst], stdout=subprocess.PIPE, text=True)
    last = 0
    for line in p.stdout:
        if line.startswith("@@DL "):
            try:
                got = int(line.split()[1])
            except (IndexError, ValueError):
                continue
            with lock:
                done["bytes"] += got - last
            last = got
        elif line.startswith("@@FAIL "):
            with lock:
                done["err"] = f"{os.path.basename(src)}：{line[7:].strip()}"
        elif not line.startswith("@@"):
            out(line.rstrip())
    p.wait()
    with lock:
        done["bytes"] += size - last if p.returncode == 0 else 0
        done["files"] += 1 if p.returncode == 0 else 0


stop = threading.Event()


def report():
    while not stop.wait(1.0):
        out(f"@@DL {done['bytes']} {total}")


t = threading.Thread(target=report, daemon=True)
t.start()
with ThreadPoolExecutor(16) as pool:
    list(pool.map(small, [j for j in jobs if j[2] < BIG]))
for j in [j for j in jobs if j[2] >= BIG]:
    if done["err"]:
        break
    big(j)
stop.set()
out(f"@@DL {done['bytes']} {total}")
if done["err"]:
    out(f"@@FAIL {done['err']}（再运行一次会接着复制）")
    sys.exit(1)
for s in srcs:
    out(f"@@DONE {os.path.join(dest_root, os.path.basename(s.rstrip('/')))}")
