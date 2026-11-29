# 在 Colab VM 上运行：后台任务（训练、数据处理等长时间命令）。客户端通过 ssh 以 `python3 - <子命令> ...` 送进来。
#
# 每个任务一个目录 /content/cumulus_jobs/<编号>/：
#   cmd name cwd started pid   启动时写
#   log                        stdout + stderr
#   exit                       结束时写退出码；被 kill 时写 killed
#   down                       跑完后关机（--down-after）
#   pull                       跑完后把这个 VM 路径拉回本机（--pull）
#   handled                    客户端已经处理过 down / pull（避免重复关机、重复拉取）
# 任务用 setsid 起在新会话里，ssh 断开、客户端退出都不影响它。
#
# 子命令：
#   start <name> <cwd> <down 0/1> <pull 或 -> <base64 命令>   → 输出一行 JSON {"id": ...}
#   list                                                    → 每行一个 JSON
#   kill <编号>                                              → 先 SIGTERM 整个进程组，10 秒后还在就 SIGKILL
import base64, json, os, signal, subprocess, sys, time

ROOT = "/content/cumulus_jobs"


def rd(p, f, default=None):
    try:
        with open(os.path.join(p, f)) as fh:
            return fh.read().strip()
    except OSError:
        return default


def wr(p, f, text):
    with open(os.path.join(p, f), "w") as fh:
        fh.write(text)


def alive(pid):
    if not pid:
        return False
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    # 僵尸进程不算
    try:
        with open(f"/proc/{pid}/stat") as fh:
            return fh.read().split(")")[-1].split()[0] != "Z"
    except OSError:
        return True


def last_line(path, limit=4096):
    try:
        with open(path, "rb") as fh:
            fh.seek(0, 2)
            size = fh.tell()
            fh.seek(max(0, size - limit))
            tail = fh.read().decode("utf-8", "replace")
    except OSError:
        return "", 0
    # 进度条常用 \r 刷新同一行
    lines = [x.split("\r")[-1].strip() for x in tail.splitlines()]
    lines = [x for x in lines if x]
    return (lines[-1][:300] if lines else ""), size


def info(jid):
    p = os.path.join(ROOT, jid)
    pid = int(rd(p, "pid", "0") or 0)
    ex = rd(p, "exit")
    if ex == "killed":
        state, code = "killed", None
    elif ex is not None:
        state, code = "done", int(ex) if ex.lstrip("-").isdigit() else None
    elif alive(pid):
        state, code = "running", None
    else:
        state, code = "lost", None  # 进程没了但没写退出码（比如内存不够被系统杀掉）
    started = float(rd(p, "started", "0") or 0)
    ended = None
    if ex is not None:
        try:
            ended = os.path.getmtime(os.path.join(p, "exit"))
        except OSError:
            pass
    line, size = last_line(os.path.join(p, "log"))
    handled = os.path.exists(os.path.join(p, "handled"))
    return {
        "id": jid,
        "name": rd(p, "name", ""),
        "cmd": rd(p, "cmd", ""),
        "cwd": rd(p, "cwd", ""),
        "pid": pid,
        "state": state,
        "exit": code,
        "started": started,
        "ended": ended,
        "down_after": os.path.exists(os.path.join(p, "down")) and not handled,
        "pull": (rd(p, "pull") or None) if not handled else None,
        "log": os.path.join(p, "log"),
        "log_size": size,
        "last": line,
    }


def ids():
    if not os.path.isdir(ROOT):
        return []
    return sorted((x for x in os.listdir(ROOT) if x.isdigit()), key=int)


def main():
    cmd = sys.argv[1] if len(sys.argv) > 1 else "list"
    if cmd == "start":
        name, cwd, down, pull, b64 = sys.argv[2:7]
        command = base64.b64decode(b64).decode()
        cwd = cwd or "/content"
        if not os.path.isdir(cwd):
            print(json.dumps({"error": f"VM 上没有这个目录：{cwd}"}))
            sys.exit(1)
        os.makedirs(ROOT, exist_ok=True)
        jid = str(max((int(x) for x in ids()), default=0) + 1)
        p = os.path.join(ROOT, jid)
        os.makedirs(p)
        wr(p, "cmd", command)
        wr(p, "name", name or command.split()[0].split("/")[-1][:40])
        wr(p, "cwd", cwd)
        wr(p, "started", str(time.time()))
        if down == "1":
            wr(p, "down", "")
        if pull not in ("", "-"):
            wr(p, "pull", pull)
        # 外面一层 bash 负责写退出码（先写临时文件再改名，读的一方不会读到一半）
        wrapper = 'cd "$2" || exit 1; bash -c "$1"; rc=$?; echo $rc > "$3/exit.tmp"; mv "$3/exit.tmp" "$3/exit"'
        env = dict(os.environ, PYTHONUNBUFFERED="1")
        with open(os.path.join(p, "log"), "ab") as log:
            proc = subprocess.Popen(["bash", "-c", wrapper, "job", command, cwd, p], stdout=log, stderr=subprocess.STDOUT,
                                    stdin=subprocess.DEVNULL, start_new_session=True, env=env)
        wr(p, "pid", str(proc.pid))
        print(json.dumps(info(jid)))
    elif cmd == "list":
        for j in ids():
            print(json.dumps(info(j)))
    elif cmd == "kill":
        jid = sys.argv[2]
        p = os.path.join(ROOT, jid)
        if not os.path.isdir(p):
            print(json.dumps({"error": f"没有任务 {jid}"}))
            sys.exit(1)
        pid = int(rd(p, "pid", "0") or 0)
        if alive(pid):
            try:
                os.killpg(pid, signal.SIGTERM)
            except OSError:
                pass
            for _ in range(50):
                if not alive(pid):
                    break
                time.sleep(0.2)
            if alive(pid):
                try:
                    os.killpg(pid, signal.SIGKILL)
                except OSError:
                    pass
        if rd(p, "exit") is None:
            wr(p, "exit", "killed")
        # 手动停掉的任务不再自动拉回、不再触发关机
        wr(p, "handled", "")
        print(json.dumps(info(jid)))
    elif cmd == "handled":
        p = os.path.join(ROOT, sys.argv[2])
        if os.path.isdir(p):
            wr(p, "handled", "")
    else:
        print(json.dumps({"error": f"不认识的子命令：{cmd}"}))
        sys.exit(2)


main()
