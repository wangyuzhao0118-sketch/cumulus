//! 命令行里和 ComfyUI 无关的部分：把 VM 当一台 GPU 机器用（训练、跑脚本）。
//! 传文件（本机 ↔ VM ↔ Drive）、后台任务、端口转发。文件和日志直接走掌管进程建好的 ssh 主连接，
//! 不经过控制接口（大文件不用绕一圈）。
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use crate::cli::{Args, emit, exec, vm_ssh};
use crate::control::call;
use crate::engine::{FETCH_PY, JOB_PY, Job, KIT_DIR};
use crate::remote::{Ssh, fmt_bytes, fmt_duration, sh_quote};

const MYDRIVE: &str = "/content/drive/MyDrive";

pub fn run(cmd: &str, a: &Args, tail: Option<&[String]>) -> Result<i32> {
    match cmd {
        "ls" => ls(a),
        "push" => push(a),
        "pull" => pull(a),
        "fetch" => fetch(a),
        "jobs" => job(&Args { pos: vec!["list".into()], ..clone_args(a) }, None),
        "job" => job(a, tail),
        "forward" => forward(a),
        "comfy" => comfy(a),
        _ => bail!("不认识的命令：{cmd}"),
    }
}

fn clone_args(a: &Args) -> Args {
    Args {
        pos: a.pos.clone(),
        json: a.json,
        no_wait: a.no_wait,
        follow: a.follow,
        comfy: a.comfy,
        refresh: a.refresh,
        yes: a.yes,
        dry_run: a.dry_run,
        no_ssd: a.no_ssd,
        no_comfy: a.no_comfy,
        down_after: a.down_after,
        rm: a.rm,
        from: a.from.clone(),
        n: a.n,
        gpu: a.gpu.clone(),
        name: a.name.clone(),
        timeout: a.timeout,
        cwd: a.cwd.clone(),
        pull: a.pull.clone(),
    }
}

/// drive:x → /content/drive/MyDrive/x；不以 / 开头的相对 /content
pub fn vm_path(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("drive:") {
        let rest = rest.trim_start_matches('/');
        return if rest.is_empty() { MYDRIVE.to_string() } else { format!("{MYDRIVE}/{rest}") };
    }
    if p.starts_with('/') {
        p.to_string()
    } else if p.is_empty() || p == "." {
        "/content".into()
    } else {
        format!("/content/{}", p.trim_start_matches("./"))
    }
}

fn is_drive(p: &str) -> bool {
    p.starts_with("drive:") || p == MYDRIVE || p.starts_with(&format!("{MYDRIVE}/"))
}

/// 用到 Drive 路径时先确认 Drive 挂上了
fn need_drive(s: &Value, paths: &[&str]) -> Result<()> {
    if paths.iter().any(|p| is_drive(p)) && s["drive"]["mounted"] != true {
        bail!("这台 VM 没有挂 Google Drive（设置里打开「挂载 Drive」后重新开机，或 cumulus config set mount_drive 1）");
    }
    Ok(())
}

/// 传输进度：终端里同一行刷新，否则每 15 秒一行
struct Progress {
    total: u64,
    start: Instant,
    last: Instant,
    tty: bool,
    quiet: bool,
}

impl Progress {
    fn new(total: u64, quiet: bool) -> Self {
        Progress { total, start: Instant::now(), last: Instant::now() - Duration::from_secs(60), tty: std::io::stderr().is_terminal(), quiet }
    }

    fn show(&mut self, done: u64) {
        let every = if self.tty { Duration::from_millis(300) } else { Duration::from_secs(15) };
        if self.quiet || self.last.elapsed() < every {
            return;
        }
        self.last = Instant::now();
        let secs = self.start.elapsed().as_secs_f64().max(0.1);
        let speed = done as f64 / secs;
        let pct = if self.total > 0 { format!("{:>3.0}%  ", done as f64 / self.total as f64 * 100.0) } else { String::new() };
        let line = format!("{pct}{} / {}  {}/s", fmt_bytes(done), if self.total > 0 { fmt_bytes(self.total) } else { "?".into() }, fmt_bytes(speed as u64));
        if self.tty {
            eprint!("\r\x1b[2K{line}");
        } else {
            eprintln!("{line}");
        }
    }

    fn end(&self) {
        if self.tty && !self.quiet {
            eprint!("\r\x1b[2K");
        }
    }

    fn speed(&self, done: u64) -> String {
        format!("{}/s", fmt_bytes((done as f64 / self.start.elapsed().as_secs_f64().max(0.1)) as u64))
    }
}

// ------------------------------------------------------------------ 文件

fn ls(a: &Args) -> Result<i32> {
    let (ssh, s) = vm_ssh()?;
    let raw = a.pos.first().map(String::as_str).unwrap_or("/content");
    need_drive(&s, &[raw])?;
    let path = vm_path(raw);
    let script = r#"
import json, os, sys
p = sys.argv[1]
if not os.path.exists(p):
    print(json.dumps({"error": "VM 上没有 " + p})); sys.exit(1)
items = []
names = sorted(os.listdir(p)) if os.path.isdir(p) else [os.path.basename(p)]
base = p if os.path.isdir(p) else os.path.dirname(p)
for n in names:
    f = os.path.join(base, n)
    try:
        st = os.stat(f)
        items.append({"name": n, "dir": os.path.isdir(f), "size": st.st_size, "mtime": int(st.st_mtime)})
    except OSError:
        pass
print(json.dumps({"path": p, "items": items}))
"#;
    let out = ssh.run(&format!("python3 - {}", sh_quote(&path)), Some(script.as_bytes()), Duration::from_secs(60)).map_err(|e| anyhow!("{e}"))?;
    let v: Value = serde_json::from_str(out.lines().last().unwrap_or("")).map_err(|_| anyhow!("读不懂 VM 的输出：{out}"))?;
    if let Some(e) = v["error"].as_str() {
        bail!("{e}");
    }
    emit(a, &v, || {
        let items = v["items"].as_array().cloned().unwrap_or_default();
        if items.is_empty() {
            return format!("{}（空）", v["path"].as_str().unwrap_or(""));
        }
        items
            .iter()
            .map(|x| {
                let dir = x["dir"] == true;
                format!("{:>10}  {}{}", if dir { "-".into() } else { fmt_bytes(x["size"].as_u64().unwrap_or(0)) }, x["name"].as_str().unwrap_or(""), if dir { "/" } else { "" })
            })
            .collect::<Vec<_>>()
            .join("\n")
    });
    Ok(0)
}

fn push(a: &Args) -> Result<i32> {
    if a.pos.len() < 2 {
        bail!("用法：cumulus push <本机路径>... <VM目录>（目录可以写 drive:…）");
    }
    let (srcs, dest) = a.pos.split_at(a.pos.len() - 1);
    let locals: Vec<PathBuf> = srcs.iter().map(PathBuf::from).collect();
    let mut total = 0u64;
    for p in &locals {
        if !p.exists() {
            bail!("本机没有 {}", p.display());
        }
        total += local_size(p);
    }
    let (ssh, s) = vm_ssh()?;
    need_drive(&s, &[dest[0].as_str()])?;
    let dest = vm_path(&dest[0]);
    if !a.json {
        eprintln!("上传 {} 个，共 {} → {dest}", locals.len(), fmt_bytes(total));
    }
    let mut pr = Progress::new(total, a.json);
    let sent = ssh.push(&locals, &dest, |n| pr.show(n));
    pr.end();
    let sent = sent?;
    let to_drive = is_drive(&dest);
    let v = json!({"dest": dest, "bytes": sent, "files": srcs, "drive": to_drive});
    emit(a, &v, || {
        let mut t = format!("已上传到 {dest}（{}，{}）", fmt_bytes(sent), pr.speed(sent));
        if to_drive {
            t.push_str("\nDrive 会在后台慢慢上传到云端；cumulus down 关机前会等它传完");
        }
        t
    });
    Ok(0)
}

fn local_size(p: &std::path::Path) -> u64 {
    let Ok(m) = std::fs::symlink_metadata(p) else { return 0 };
    if m.is_dir() {
        std::fs::read_dir(p).map(|r| r.flatten().map(|e| local_size(&e.path())).sum()).unwrap_or(0)
    } else {
        m.len()
    }
}

fn pull(a: &Args) -> Result<i32> {
    if a.pos.is_empty() {
        bail!("用法：cumulus pull <VM路径>... [本机目录]（VM 路径可以写 drive:…）");
    }
    let (remotes, local) = if a.pos.len() >= 2 { (&a.pos[..a.pos.len() - 1], PathBuf::from(&a.pos[a.pos.len() - 1])) } else { (&a.pos[..], PathBuf::from(".")) };
    let (ssh, s) = vm_ssh()?;
    need_drive(&s, &remotes.iter().map(String::as_str).collect::<Vec<_>>())?;
    let paths: Vec<String> = remotes.iter().map(|r| vm_path(r)).collect();
    let quoted: Vec<String> = paths.iter().map(|p| sh_quote(p)).collect();
    let du = ssh.run(&format!("du -sbc {} | tail -n 1", quoted.join(" ")), None, Duration::from_secs(120)).map_err(|e| anyhow!("VM 上找不到要拉的文件：{e}"))?;
    let total: u64 = du.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
    if !a.json {
        eprintln!("下载 {} 个，共 {} → {}", paths.len(), fmt_bytes(total), local.display());
    }
    let mut pr = Progress::new(total, a.json);
    let got = ssh.pull(&paths, &local, |n| pr.show(n));
    pr.end();
    let got = got?;
    let abs = std::fs::canonicalize(&local).unwrap_or(local.clone());
    let locals: Vec<String> = paths.iter().map(|p| abs.join(p.trim_end_matches('/').rsplit('/').next().unwrap_or("")).to_string_lossy().into_owned()).collect();
    let v = json!({"local": locals, "bytes": got});
    emit(a, &v, || format!("已下载（{}，{}）：\n{}", fmt_bytes(got), pr.speed(got), locals.join("\n")));
    Ok(0)
}

fn fetch(a: &Args) -> Result<i32> {
    let mut srcs: Vec<&String> = a.pos.iter().collect();
    let dest = match srcs.last() {
        Some(l) if srcs.len() >= 2 && !is_drive(l) => vm_path(srcs.pop().unwrap()),
        _ => "/content/data".to_string(),
    };
    if srcs.is_empty() {
        bail!("用法：cumulus fetch <drive:路径>... [VM目录]（默认复制到 /content/data）");
    }
    if let Some(bad) = srcs.iter().find(|s| !is_drive(s)) {
        bail!("{bad} 不是 Drive 上的路径（写成 drive:文件夹/文件）");
    }
    let (ssh, s) = vm_ssh()?;
    need_drive(&s, &srcs.iter().map(|x| x.as_str()).collect::<Vec<_>>())?;
    // cp.py 开机时已经放好了；旧版本开的 VM 上没有，补一份
    ssh.run(&format!("mkdir -p {KIT_DIR} && cat > {KIT_DIR}/cp.py"), Some(crate::engine::CP_PY.as_bytes()), Duration::from_secs(30)).map_err(|e| anyhow!("{e}"))?;
    let args: Vec<String> = srcs.iter().map(|x| sh_quote(&vm_path(x))).collect();
    let mut pr: Option<Progress> = None;
    let mut done_paths = Vec::new();
    let mut fail = None;
    let quiet = a.json;
    let ok = ssh.stream(&format!("python3 - {} {}", sh_quote(&dest), args.join(" ")), Some(FETCH_PY.as_bytes().to_vec()), |line| {
        if let Some(x) = line.strip_prefix("@@DL ") {
            let mut it = x.split_whitespace().filter_map(|n| n.parse::<u64>().ok());
            if let (Some(d), Some(t)) = (it.next(), it.next()) {
                pr.get_or_insert_with(|| Progress::new(t, quiet)).show(d);
            }
        } else if let Some(x) = line.strip_prefix("@@DONE ") {
            done_paths.push(x.trim().to_string());
        } else if let Some(x) = line.strip_prefix("@@FAIL ") {
            fail = Some(x.trim().to_string());
        } else if !quiet {
            eprintln!("  {line}");
        }
    })?;
    if let Some(p) = &pr {
        p.end();
    }
    if let Some(f) = fail {
        bail!("{f}");
    }
    if !ok {
        bail!("复制没有完成");
    }
    let v = json!({"dest": dest, "paths": done_paths});
    emit(a, &v, || format!("已复制到 VM 本地盘：\n{}", done_paths.join("\n")));
    Ok(0)
}

// ------------------------------------------------------------------ 后台任务

fn b64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn job_py(ssh: &Ssh, args: &str) -> Result<String> {
    // 顺便把 job.py 放到 VM 上（poll.py 靠它列任务；旧版本开的 VM 上没有）
    let cmd = format!("mkdir -p {KIT_DIR} && tee {KIT_DIR}/job.py >/dev/null && python3 {KIT_DIR}/job.py {args}");
    ssh.run(&cmd, Some(JOB_PY.as_bytes()), Duration::from_secs(60)).map_err(|e| {
        let m = e.to_string();
        // job.py 出错时最后一行是 {"error": ...}
        let inner = m.split(" / ").filter_map(|l| serde_json::from_str::<Value>(l).ok()).find_map(|v| v["error"].as_str().map(String::from));
        anyhow!("{}", inner.unwrap_or(m))
    })
}

fn list_jobs(ssh: &Ssh) -> Result<Vec<Job>> {
    let out = job_py(ssh, "list")?;
    Ok(out.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter_map(|v| Job::from_json(&v)).collect())
}

fn job_line(j: &Job) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let dur = (j.ended.unwrap_or(now) - j.started).max(0.0) as u64;
    let mut t = format!("{:>3}  {:<16} {:<10} {:>8}", j.id, j.name, j.state_label(), fmt_duration(dur));
    if j.down_after {
        t.push_str("  [跑完关机]");
    }
    if let Some(p) = &j.pull {
        t.push_str(&format!("  [跑完拉回 {p}]"));
    }
    if !j.last.is_empty() {
        t.push_str(&format!("\n     {}", j.last));
    }
    t
}

fn find_job(ssh: &Ssh, id: &str) -> Result<Job> {
    list_jobs(ssh)?.into_iter().find(|j| j.id == id).ok_or_else(|| anyhow!("没有任务 {id}（cumulus job list 查看）"))
}

fn job(a: &Args, tail: Option<&[String]>) -> Result<i32> {
    let sub = a.pos.first().map(String::as_str).unwrap_or("list");
    let id_arg = || a.pos.get(1).cloned().ok_or_else(|| anyhow!("用法：cumulus job {sub} <编号>"));
    match sub {
        "start" | "run" => {
            let command = match tail {
                Some(t) if !t.is_empty() => t.join(" "),
                _ => a.pos[1..].join(" "),
            };
            if command.trim().is_empty() {
                bail!("用法：cumulus job start [--name 名字] [--cwd 目录] [--pull 路径] [--down-after] -- <命令...>");
            }
            let (ssh, s) = vm_ssh()?;
            let cwd = a.cwd.as_deref().map(vm_path).unwrap_or_else(|| "/content".into());
            let pull = a.pull.as_deref().map(vm_path);
            need_drive(&s, &[cwd.as_str(), pull.as_deref().unwrap_or("")])?;
            let args = format!(
                "start {} {} {} {} {}",
                sh_quote(a.name.as_deref().unwrap_or("")),
                sh_quote(&cwd),
                if a.down_after { 1 } else { 0 },
                sh_quote(pull.as_deref().unwrap_or("-")),
                b64(command.as_bytes())
            );
            let out = job_py(&ssh, &args)?;
            let v: Value = serde_json::from_str(out.lines().last().unwrap_or("")).map_err(|_| anyhow!("启动失败：{out}"))?;
            let j = Job::from_json(&v).ok_or_else(|| anyhow!("启动失败：{out}"))?;
            emit(a, &v, || {
                let mut t = format!("已在后台启动任务 {}（{}）\n看日志：cumulus job logs {} -f\n等结束：cumulus job wait {}", j.id, j.name, j.id, j.id);
                if a.down_after {
                    t.push_str("\n跑完后自动关机（掌管进程要开着：窗口或后台守护进程）");
                }
                t
            });
            Ok(0)
        }
        "list" | "ls" => {
            let (ssh, _) = vm_ssh()?;
            let jobs = list_jobs(&ssh)?;
            let v = json!({"jobs": jobs.iter().map(Job::to_json).collect::<Vec<_>>()});
            emit(a, &v, || if jobs.is_empty() { "还没有后台任务（cumulus job start -- <命令>）".into() } else { jobs.iter().map(job_line).collect::<Vec<_>>().join("\n") });
            Ok(0)
        }
        "logs" | "log" => {
            let id = id_arg()?;
            if !id.chars().all(|c| c.is_ascii_digit()) {
                bail!("任务编号是数字");
            }
            let n = a.n.unwrap_or(100);
            let dir = format!("/content/cumulus_jobs/{id}");
            let follow = if a.follow { format!("-f --pid=$(cat {dir}/pid)") } else { String::new() };
            // 不是终端时把进度条的 \r 换成换行，免得一行里叠一堆
            let fix = if std::io::stdout().is_terminal() { "" } else { " | stdbuf -o0 tr '\\r' '\\n'" };
            exec(&format!("test -f {dir}/log || {{ echo '没有任务 {id}' >&2; exit 1; }}; tail -n {n} {follow} {dir}/log{fix}"))
        }
        "wait" => {
            let id = id_arg()?;
            let (ssh, _) = vm_ssh()?;
            let limit = Duration::from_secs(a.timeout.unwrap_or(7 * 24 * 3600));
            let t = Instant::now();
            let mut last_note = Instant::now();
            let j = loop {
                let j = find_job(&ssh, &id)?;
                if !j.running() {
                    break j;
                }
                if t.elapsed() > limit {
                    bail!("等了 {}，任务 {id} 还在跑", fmt_duration(limit.as_secs()));
                }
                if !a.json && last_note.elapsed() > Duration::from_secs(30) {
                    last_note = Instant::now();
                    eprintln!("[{}] {}", fmt_duration(t.elapsed().as_secs()), j.last);
                }
                std::thread::sleep(Duration::from_secs(5));
            };
            let v = j.to_json();
            emit(a, &v, || job_line(&j));
            Ok(match (j.state.as_str(), j.exit) {
                ("done", Some(c)) => c.clamp(0, 255) as i32,
                _ => 1,
            })
        }
        "kill" | "stop" => {
            let id = id_arg()?;
            let (ssh, _) = vm_ssh()?;
            let out = job_py(&ssh, &format!("kill {}", sh_quote(&id)))?;
            let v: Value = serde_json::from_str(out.lines().last().unwrap_or("")).unwrap_or(json!({}));
            emit(a, &v, || format!("已停掉任务 {id}"));
            Ok(0)
        }
        _ => bail!("用法：cumulus job start|list|logs|wait|kill"),
    }
}

// ------------------------------------------------------------------ 端口转发、ComfyUI

fn forward(a: &Args) -> Result<i32> {
    let port = |s: &String| s.parse::<u16>().map_err(|_| anyhow!("端口要是数字：{s}"));
    if a.rm {
        let r = port(a.pos.first().ok_or_else(|| anyhow!("用法：cumulus forward --rm <VM端口>"))?)?;
        let v = call(json!({"cmd": "forward_rm", "remote": r}))?;
        emit(a, &v, || format!("已取消转发 VM 端口 {r}"));
        return Ok(0);
    }
    match a.pos.first() {
        None => {
            let s = call(json!({"cmd": "status"}))?;
            let f = s["forwards"].clone();
            emit(a, &json!({"forwards": f}), || {
                let list = f.as_array().cloned().unwrap_or_default();
                if list.is_empty() {
                    "没有额外的端口转发（cumulus forward <VM端口>）".into()
                } else {
                    list.iter().map(|x| format!("{} → VM {}", x["url"].as_str().unwrap_or(""), x["remote"])).collect::<Vec<_>>().join("\n")
                }
            });
            Ok(0)
        }
        Some(r) => {
            let mut req = json!({"cmd": "forward", "remote": port(r)?});
            if let Some(l) = a.pos.get(1) {
                req["local"] = json!(port(l)?);
            }
            let v = call(req)?;
            emit(a, &v, || format!("{} → VM 端口 {r}", v["url"].as_str().unwrap_or("")));
            Ok(0)
        }
    }
}

fn comfy(a: &Args) -> Result<i32> {
    match a.pos.first().map(String::as_str) {
        Some("start") => {
            call(json!({"cmd": "comfy_start"}))?;
            if a.no_wait {
                emit(a, &json!({"ok": true}), || "正在安装并启动 ComfyUI（cumulus logs -f 看进度）".into());
                return Ok(0);
            }
            let before = call(json!({"cmd": "status"}))?;
            let mut since = before["log_seq"].as_u64().unwrap_or(0).saturating_sub(5);
            let t = Instant::now();
            loop {
                let l = call(json!({"cmd": "logs", "since": since}))?;
                if !a.json {
                    for line in l["lines"].as_array().into_iter().flatten() {
                        eprintln!("  {}", line.as_str().unwrap_or(""));
                    }
                }
                since = l["next"].as_u64().unwrap_or(since);
                let s = call(json!({"cmd": "status"}))?;
                if s["comfy_booting"] != true {
                    let ok = s["comfy_mode"] == true;
                    emit(a, &s, || if ok { format!("ComfyUI 已就绪：{}", s["comfy_url"].as_str().unwrap_or("")) } else { "ComfyUI 没有启动成功（看上面的日志）".into() });
                    return Ok(if ok { 0 } else { 1 });
                }
                if t.elapsed() > Duration::from_secs(a.timeout.unwrap_or(1800)) {
                    bail!("等太久了，ComfyUI 还没起来");
                }
                std::thread::sleep(Duration::from_millis(800));
            }
        }
        _ => bail!("用法：cumulus comfy start"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_b64() {
        assert_eq!(vm_path("drive:datasets/a"), "/content/drive/MyDrive/datasets/a");
        assert_eq!(vm_path("drive:"), "/content/drive/MyDrive");
        assert_eq!(vm_path("out"), "/content/out");
        assert_eq!(vm_path("/root/x"), "/root/x");
        assert!(is_drive("drive:x") && is_drive("/content/drive/MyDrive/x") && !is_drive("/content/x"));
        assert_eq!(b64(b"python train.py --lr 1e-4"), "cHl0aG9uIHRyYWluLnB5IC0tbHIgMWUtNA==");
        assert_eq!(b64(b"ab"), "YWI=");
        assert_eq!(b64("中".as_bytes()), "5Lit");
    }
}
