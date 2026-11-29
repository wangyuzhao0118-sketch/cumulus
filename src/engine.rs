//! 后台引擎：开机 / 关机流程、状态轮询、自动关机、出图同步、模型下载。
//!
//! 所有耗时操作都在后台线程里做，结果写进共享的 `State`；界面定时读取 `State::version`，
//! 变了就重绘。界面只调用这里的方法发指令，不直接碰 colab / ssh。
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::accounts::{self, Account};
use crate::config::Config;
use crate::workflow::{self, Plan};
use crate::remote::{self, Ssh, Usage, fmt_bytes, sh_quote};

const BOOT_SH: &str = include_str!("../kit/boot.sh");
const POLL_PY: &str = include_str!("../kit/poll.py");
const DL_PY: &str = include_str!("../kit/dl.py");
pub const CP_PY: &str = include_str!("../kit/cp.py");
pub const JOB_PY: &str = include_str!("../kit/job.py");
pub const FETCH_PY: &str = include_str!("../kit/fetch.py");
/// VM 上放客户端小脚本的目录（job.py、cp.py，poll.py 和命令行会用）
pub const KIT_DIR: &str = "/content/.cumulus";
/// VM 本地 SSD 上的模型目录（boot.sh 把它排在 Drive 前面，同名模型优先从这里读）
pub const SSD_ROOT: &str = "/content/cumulus_ssd";
/// 往 SSD 复制时留出的余量（ComfyUI 运行、出图、临时文件要用）
pub const SSD_RESERVE: u64 = 3 << 30;
/// 同时复制到 SSD 的文件数。cp.py 走 Drive API 时一个文件就有约 300 MB/s，再多也快不了多少；
/// 退回从挂载目录复制时（每个文件 35–50 MB/s）多几个会合计更快
const SSD_PARALLEL: usize = 2;

enum DriveResult {
    Mounted,
    AuthFailed(String),
    Error(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// 启动时查询 colab 上有没有已经在跑的会话
    Checking,
    Off,
    /// colab new
    Creating,
    /// 建立 ssh 连接和端口转发
    Connecting,
    /// 挂载 Google Drive（可能要在浏览器里授权）
    Mounting,
    /// 运行 boot.sh：安装、启动 ComfyUI
    Booting,
    Running,
    Stopping,
    Failed(String),
}

impl Phase {
    pub fn label(&self) -> String {
        match self {
            Phase::Checking => "正在查询…".into(),
            Phase::Off => "未开机".into(),
            Phase::Creating => "正在分配 VM…".into(),
            Phase::Connecting => "正在连接…".into(),
            Phase::Mounting => "正在挂载 Google Drive…".into(),
            Phase::Booting => "正在启动 ComfyUI…".into(),
            Phase::Running => "运行中".into(),
            Phase::Stopping => "正在关机…".into(),
            Phase::Failed(m) => format!("出错：{m}"),
        }
    }

    /// VM 是否（可能）在计费
    pub fn busy(&self) -> bool {
        matches!(self, Phase::Creating | Phase::Connecting | Phase::Mounting | Phase::Booting | Phase::Running | Phase::Stopping)
    }
}

/// 开机流程的步骤，界面上画成进度条
pub const STEPS: &[(&str, &str)] = &[
    ("create", "分配 VM"),
    ("connect", "连接"),
    ("drive", "挂载 Drive"),
    ("install", "安装 ComfyUI"),
    ("nodes", "自定义节点"),
    ("start", "启动"),
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Gpu {
    pub name: String,
    pub util: f32,
    pub mem_used: f32,
    pub mem_total: f32,
    pub temp: f32,
    pub power: f32,
}

#[derive(Clone, Debug)]
pub struct Output {
    pub rel: String,
    pub size: u64,
    pub local: PathBuf,
    pub at: SystemTime,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DlStatus {
    /// 排队等前面的任务（复制到 SSD 同时最多做 SSD_PARALLEL 个）
    Queued,
    Running,
    Done,
    Failed(String),
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct Download {
    pub id: u64,
    pub url: String,
    pub category: String,
    pub name: String,
    pub done: u64,
    pub total: u64,
    pub speed: f64,
    pub status: DlStatus,
    /// true = 从 Drive 复制到本地 SSD；false = 从网上下载
    pub to_ssd: bool,
    pub(crate) cancel: Arc<AtomicBool>,
}

impl Download {
    pub fn active(&self) -> bool {
        matches!(self.status, DlStatus::Queued | DlStatus::Running)
    }
}

/// VM 上的后台任务（kit/job.py 管理）
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub cmd: String,
    /// running / done / killed / lost
    pub state: String,
    pub exit: Option<i64>,
    pub started: f64,
    pub ended: Option<f64>,
    /// 跑完后关机（还没处理过）
    pub down_after: bool,
    /// 跑完后拉回本机的 VM 路径（还没处理过）
    pub pull: Option<String>,
    /// 日志最后一行
    pub last: String,
    pub log_size: u64,
}

impl Job {
    pub fn from_json(v: &serde_json::Value) -> Option<Job> {
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let id = s("id");
        if id.is_empty() {
            return None;
        }
        Some(Job {
            id,
            name: s("name"),
            cmd: s("cmd"),
            state: s("state"),
            exit: v.get("exit").and_then(|x| x.as_i64()),
            started: v.get("started").and_then(|x| x.as_f64()).unwrap_or(0.0),
            ended: v.get("ended").and_then(|x| x.as_f64()),
            down_after: v.get("down_after").and_then(|x| x.as_bool()).unwrap_or(false),
            pull: v.get("pull").and_then(|x| x.as_str()).map(String::from),
            last: s("last"),
            log_size: v.get("log_size").and_then(|x| x.as_u64()).unwrap_or(0),
        })
    }

    pub fn running(&self) -> bool {
        self.state == "running"
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id, "name": self.name, "cmd": self.cmd, "state": self.state, "exit": self.exit,
            "started": self.started, "ended": self.ended, "down_after": self.down_after, "pull": self.pull,
            "last": self.last, "log_size": self.log_size,
        })
    }

    /// 「运行中」「完成（0）」这样的说明
    pub fn state_label(&self) -> String {
        match self.state.as_str() {
            "running" => "运行中".into(),
            "done" if self.exit == Some(0) => "完成".into(),
            "done" => format!("出错退出（{}）", self.exit.map(|c| c.to_string()).unwrap_or("?".into())),
            "killed" => "已停止".into(),
            "lost" => "进程没了（可能内存不够被杀）".into(),
            x => x.to_string(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Model {
    pub category: String,
    pub name: String,
    pub size: u64,
    /// 已经复制到本地 SSD
    pub ssd: bool,
}

impl Model {
    pub fn key(&self) -> String {
        format!("{}/{}", self.category, self.name)
    }
}

#[derive(Default)]
pub struct State {
    pub version: u64,
    pub phase: Option<Phase>,
    /// 当前进行到的步骤 key，以及已完成的步骤和耗时
    pub step: Option<String>,
    pub steps_done: Vec<(String, f32)>,
    pub step_started: Option<Instant>,
    pub boot_started: Option<Instant>,
    pub boot_secs: Option<f32>,
    pub hardware: String,
    /// 本次开机时间（本机时钟）；重新接上已有会话时为接上的时间
    pub up_since: Option<Instant>,
    pub usage: Usage,
    pub usage_at: Option<Instant>,
    pub gpu: Option<Gpu>,
    pub mem: (u64, u64),
    pub disk: (u64, u64),
    pub comfy_up: bool,
    pub queue: (u32, u32),
    /// 最近一次有活动（排队、GPU 在算）的时间
    pub last_active: Option<Instant>,
    pub drive_auth_url: Option<String>,
    pub drive_ok: bool,
    pub log: VecDeque<String>,
    /// 一共写过多少行日志（命令行按它增量取日志）
    pub log_seq: u64,
    pub comfy_log: Vec<String>,
    pub outputs: Vec<Output>,
    pub syncing: Option<String>,
    pub downloads: Vec<Download>,
    pub models: Vec<Model>,
    pub models_loading: bool,
    pub models_error: Option<String>,
    /// 见过的模型大小（类别/文件名 → 字节），存在本机，关机时也能估算 SSD 方案多大
    pub known_sizes: HashMap<String, u64>,
    /// ComfyUI 里保存的工作流（相对路径, 修改时间），None = 还没读
    pub workflows: Option<Result<Vec<(String, f64)>, String>>,
    /// 「从工作流导入 SSD」的预览：(工作流名字, 结果)；None + wf_busy 表示正在分析
    pub wf_plan: Option<(String, Result<Plan, String>)>,
    pub wf_busy: bool,
    pub notices: Vec<(String, bool)>,
    /// 自动关机的原因（关机后在界面上显示）
    pub auto_stopped: Option<String>,
    pub local_port: u16,
    /// Colab 账号和各自的 CU 余额
    pub accounts: Vec<Account>,
    /// 正在查所有账号的余额
    pub accounts_busy: bool,
    /// 正在登录的账号
    pub login: Option<Login>,
    /// 这台 VM 跑不跑 ComfyUI（up --no-comfy 时为 false，只当一台 GPU 机器用）
    pub comfy_mode: bool,
    /// 正在 VM 上安装 / 启动 ComfyUI（comfy start）
    pub comfy_booting: bool,
    /// VM 上的后台任务
    pub jobs: Vec<Job>,
    /// 额外的端口转发：(本机端口, VM 端口)
    pub forwards: Vec<(u16, u16)>,
}

/// 登录一个 Colab 账号：拿到授权地址 → 用户在浏览器里登录、复制授权码 → 贴回来
#[derive(Clone, Debug, Default)]
pub struct Login {
    pub id: String,
    pub name: String,
    /// 重新登录已有的账号（令牌过期了）
    pub existing: bool,
    pub url: Option<String>,
    /// 授权码已提交，正在换令牌
    pub busy: bool,
    pub error: Option<String>,
    pub started: Option<Instant>,
}

impl State {
    pub fn phase(&self) -> Phase {
        self.phase.clone().unwrap_or(Phase::Checking)
    }
}

#[derive(Clone)]
pub struct Engine {
    st: Arc<Mutex<State>>,
    cfg: Arc<Mutex<Config>>,
    ssh: Arc<Mutex<Option<Arc<Ssh>>>>,
    master: Arc<Mutex<Option<Child>>>,
    drive_stdin: Arc<Mutex<Option<ChildStdin>>>,
    /// 每次开机 / 关机递增；后台线程发现代数变了就退出
    gen_: Arc<AtomicU64>,
    want_log: Arc<AtomicBool>,
    seq: Arc<AtomicU64>,
    /// 复制到 SSD 的并发名额
    ssd_slots: Arc<(Mutex<usize>, Condvar)>,
    /// 已经检查过（自动预热过）的 ComfyUI 任务
    warmed: Arc<Mutex<HashSet<String>>>,
    warm_busy: Arc<AtomicBool>,
    /// 登录进程（等着输入授权码）
    login_child: Arc<Mutex<Option<Child>>>,
    login_stdin: Arc<Mutex<Option<ChildStdin>>>,
    /// 这次开机要不要装 ComfyUI（start 时设）
    want_comfy: Arc<AtomicBool>,
    /// 正在处理「跑完后拉回 / 关机」的任务
    job_handling: Arc<Mutex<HashSet<String>>>,
}

/// 一组模型放 SSD 要多大：bytes 是已知大小的合计，unknown 是不知道大小的个数，
/// room 是能拿来放模型的 SSD 空间（开着时实测，关着时用这种 GPU 上次量的）
#[derive(Clone, Copy, Debug, Default)]
pub struct Budget {
    pub bytes: u64,
    pub unknown: usize,
    pub room: Option<u64>,
}

impl Budget {
    pub fn fits(&self) -> bool {
        self.room.map(|r| self.bytes + SSD_RESERVE <= r).unwrap_or(true)
    }
}

fn size_cache_path() -> PathBuf {
    crate::config::dir().join("models_cache")
}

fn load_size_cache() -> HashMap<String, u64> {
    std::fs::read_to_string(size_cache_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (k, n) = l.rsplit_once('\t')?;
            Some((k.to_string(), n.parse().ok()?))
        })
        .collect()
}

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

impl Engine {
    pub fn new(cfg: Config) -> Self {
        let e = Engine {
            st: Arc::new(Mutex::new(State::default())),
            cfg: Arc::new(Mutex::new(cfg)),
            ssh: Arc::new(Mutex::new(None)),
            master: Arc::new(Mutex::new(None)),
            drive_stdin: Arc::new(Mutex::new(None)),
            gen_: Arc::new(AtomicU64::new(0)),
            want_log: Arc::new(AtomicBool::new(false)),
            seq: Arc::new(AtomicU64::new(1)),
            ssd_slots: Arc::new((Mutex::new(SSD_PARALLEL), Condvar::new())),
            warmed: Arc::new(Mutex::new(HashSet::new())),
            warm_busy: Arc::new(AtomicBool::new(false)),
            login_child: Arc::new(Mutex::new(None)),
            login_stdin: Arc::new(Mutex::new(None)),
            want_comfy: Arc::new(AtomicBool::new(true)),
            job_handling: Arc::new(Mutex::new(HashSet::new())),
        };
        let list = accounts::load();
        let acct = e.config().account;
        if list.iter().any(|a| a.id == acct) {
            remote::set_account(&acct);
        } else {
            e.update_config(|c| c.account = remote::DEFAULT_ACCOUNT.into());
            remote::set_account(remote::DEFAULT_ACCOUNT);
        }
        e.edit(|s| {
            s.known_sizes = load_size_cache();
            s.accounts = list;
        });
        e.load_local_outputs();
        e
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap()
    }

    pub fn config(&self) -> Config {
        self.cfg.lock().unwrap().clone()
    }

    pub fn set_config(&self, c: Config) {
        c.save();
        *self.cfg.lock().unwrap() = c;
        self.load_local_outputs();
    }

    /// 改设置并保存（不像 set_config 那样重新扫描出图目录，后台线程里用）
    fn update_config(&self, f: impl FnOnce(&mut Config)) {
        {
            let mut c = self.cfg.lock().unwrap();
            f(&mut c);
            c.save();
        }
        self.edit(|_| {});
    }

    fn edit(&self, f: impl FnOnce(&mut State)) {
        let mut s = self.st.lock().unwrap();
        f(&mut s);
        s.version += 1;
    }

    fn set_phase(&self, p: Phase) {
        // 调试：CUMULUS_TRACE=1 时把状态变化打到终端（窗口不在屏幕上时界面不重绘，用它确认进度）
        if std::env::var_os("CUMULUS_TRACE").is_some() {
            eprintln!("[phase] {}", p.label());
        }
        self.edit(|s| s.phase = Some(p));
    }

    pub fn notify(&self, text: impl Into<String>, err: bool) {
        let t = text.into();
        self.edit(|s| s.notices.push((t, err)));
    }

    fn log(&self, line: impl Into<String>) {
        let l = line.into();
        self.edit(|s| {
            s.log.push_back(l);
            s.log_seq += 1;
            while s.log.len() > 3000 {
                s.log.pop_front();
            }
        });
    }

    fn step(&self, key: &str) {
        let k = key.to_string();
        self.edit(|s| {
            if let (Some(prev), Some(t)) = (s.step.take(), s.step_started) {
                if prev != k {
                    s.steps_done.push((prev, t.elapsed().as_secs_f32()));
                } else {
                    s.step = Some(prev);
                }
            }
            if s.step.is_none() {
                s.step = Some(k);
                s.step_started = Some(Instant::now());
            }
        });
    }

    fn finish_steps(&self) {
        self.edit(|s| {
            if let (Some(prev), Some(t)) = (s.step.take(), s.step_started) {
                s.steps_done.push((prev, t.elapsed().as_secs_f32()));
            }
            s.boot_secs = s.boot_started.map(|t| t.elapsed().as_secs_f32());
        });
    }

    fn alive(&self, g: u64) -> bool {
        self.gen_.load(Ordering::SeqCst) == g
    }

    pub fn set_want_log(&self, on: bool) {
        self.want_log.store(on, Ordering::SeqCst);
    }

    fn ssh(&self) -> Option<Arc<Ssh>> {
        self.ssh.lock().unwrap().clone()
    }

    // ------------------------------------------------------------ 生命周期

    /// 启动时：看 colab 上是不是已经有我们的会话在跑，有就接上
    pub fn check_existing(&self) {
        let e = self.clone();
        let g = self.gen_.fetch_add(1, Ordering::SeqCst) + 1;
        self.set_phase(Phase::Checking);
        std::thread::spawn(move || {
            e.refresh_usage();
            if !remote::colab_installed() {
                e.set_phase(Phase::Failed("没有找到 colab 命令，请先安装：uv tool install google-colab-cli".into()));
                return;
            }
            let name = e.config().session;
            match remote::sessions() {
                Ok(list) => match list.into_iter().find(|s| s.name == name) {
                    Some(info) if e.alive(g) => {
                        e.edit(|s| {
                            s.hardware = info.hardware.clone();
                            s.up_since = Some(Instant::now());
                        });
                        e.log(format!("发现正在运行的会话 {name}（{}），重新接上", info.hardware));
                        e.boot(g, false);
                    }
                    _ => e.set_phase(Phase::Off),
                },
                Err(err) => {
                    let m = err.to_string();
                    if m.contains("auth") || m.contains("credential") || m.contains("token") || m.contains("EOF when reading") {
                        let id = remote::account();
                        e.set_phase(Phase::Failed(if id == remote::DEFAULT_ACCOUNT {
                            "colab 未登录：在终端运行一次 colab sessions 完成登录".to_string()
                        } else {
                            "这个账号需要重新登录：到「设置 → Colab 账号」点「重新登录」".to_string()
                        }));
                        e.log(m);
                    } else {
                        e.log(format!("查询会话失败：{m}"));
                        e.set_phase(Phase::Off);
                    }
                }
            }
        });
    }

    /// 开机：分配 VM → 连接 → 挂载 Drive → 安装并启动 ComfyUI（设置里关了就不装）
    pub fn start(&self) {
        let comfy = self.config().comfy;
        self.start_with(comfy);
    }

    /// 开机；comfy = false 时只开 VM（挂 Drive），不装 ComfyUI，当一台 GPU 机器用（训练、跑脚本）
    pub fn start_with(&self, comfy: bool) {
        self.want_comfy.store(comfy, Ordering::SeqCst);
        let p = self.state().phase();
        if p.busy() && p != Phase::Stopping {
            return;
        }
        let g = self.gen_.fetch_add(1, Ordering::SeqCst) + 1;
        let e = self.clone();
        self.edit(|s| {
            s.phase = Some(Phase::Creating);
            s.step = None;
            s.steps_done.clear();
            s.boot_started = Some(Instant::now());
            s.boot_secs = None;
            s.auto_stopped = None;
            s.drive_ok = false;
            s.drive_auth_url = None;
            s.log.clear();
            s.comfy_up = false;
            s.gpu = None;
            s.jobs.clear();
            s.forwards.clear();
        });
        std::thread::spawn(move || {
            let cfg = e.config();
            e.step("create");
            e.log(format!("$ colab new -s {} {}", cfg.session, if cfg.gpu == "CPU" { String::new() } else { format!("--gpu {}", cfg.gpu) }));
            let existing = remote::sessions().ok().and_then(|l| l.into_iter().find(|s| s.name == cfg.session));
            if let Some(info) = existing {
                e.log(format!("会话已存在（{}），直接使用", info.hardware));
                e.edit(|s| s.hardware = info.hardware);
            } else if let Err(err) = remote::new_session(&cfg.session, &cfg.gpu) {
                let m = err.to_string();
                e.log(m.clone());
                let hint = if m.contains("quota") || m.contains("unavailable") || m.contains("capacity") || m.contains("Unavailable") {
                    format!("{} 暂时分配不到，可以换一种 GPU 再试", cfg.gpu)
                } else {
                    remote::last_lines(&m, 2)
                };
                e.set_phase(Phase::Failed(hint));
                return;
            } else {
                e.edit(|s| s.hardware = cfg.gpu.clone());
            }
            e.edit(|s| s.up_since = Some(Instant::now()));
            if !e.alive(g) {
                return;
            }
            e.refresh_usage();
            e.boot(g, true);
        });
    }

    /// 连接 + 挂载 + 启动 ComfyUI（新开机和重新接上都走这里），成功后进入监控循环
    fn boot(&self, g: u64, fresh: bool) {
        let cfg = self.config();
        if !fresh {
            self.edit(|s| {
                s.boot_started = Some(Instant::now());
                s.steps_done.clear();
                s.step = None;
            });
        }
        self.set_phase(Phase::Connecting);
        self.step("connect");
        let ssh = match Ssh::new(&cfg.session) {
            Ok(s) => Arc::new(s),
            Err(err) => return self.set_phase(Phase::Failed(err.to_string())),
        };
        // 先关掉之前留下的连接（它可能还占着本机端口），再选端口：被别的程序占用时往后找
        ssh.cleanup();
        let mut port = cfg.local_port;
        while !remote::port_free(port) && port < cfg.local_port + 50 {
            port += 1;
        }
        if port != cfg.local_port {
            self.log(format!("本机端口 {} 被占用，改用 {port}", cfg.local_port));
        }
        let mut last_err = String::new();
        let mut master = None;
        for attempt in 1..=4 {
            if !self.alive(g) {
                return;
            }
            self.log(format!("ssh 连接（第 {attempt} 次）…"));
            match ssh.connect(port) {
                Ok(c) => {
                    master = Some(c);
                    break;
                }
                Err(err) => {
                    last_err = err.to_string();
                    self.log(last_err.clone());
                    std::thread::sleep(Duration::from_secs(4));
                }
            }
        }
        let Some(master) = master else {
            return self.set_phase(Phase::Failed(format!("连不上 VM：{last_err}")));
        };
        *self.master.lock().unwrap() = Some(master);
        *self.ssh.lock().unwrap() = Some(ssh.clone());
        self.edit(|s| s.local_port = port);
        self.log(format!("已连接（ComfyUI 用本机端口 {port}）"));

        if cfg.mount_drive {
            self.set_phase(Phase::Mounting);
            self.step("drive");
            if !self.mount_drive(g, &ssh) {
                return;
            }
        }
        if !self.alive(g) {
            return;
        }

        // 客户端小脚本放到 VM 上（poll.py 列后台任务、fetch 复制大文件用）；记下这台 VM 跑不跑 ComfyUI
        let mode = ssh.run(&format!("cat {KIT_DIR}/mode 2>/dev/null"), None, Duration::from_secs(20)).unwrap_or_default();
        let comfy = if fresh { self.want_comfy.load(Ordering::SeqCst) } else { mode.trim() != "bare" };
        let kit = format!(
            "mkdir -p {KIT_DIR} && cd {KIT_DIR} && echo {} > mode && python3 -c 'import sys,json; [open(n,\"w\").write(t) for n,t in json.load(sys.stdin).items()]'",
            if comfy { "comfy" } else { "bare" }
        );
        let files = serde_json::json!({"job.py": JOB_PY, "cp.py": CP_PY});
        if let Err(err) = ssh.run(&kit, Some(files.to_string().as_bytes()), Duration::from_secs(30)) {
            self.log(format!("写入辅助脚本失败：{err}"));
        }
        self.edit(|s| s.comfy_mode = comfy);
        if !comfy {
            self.finish_steps();
            self.edit(|s| {
                s.last_active = Some(Instant::now());
                if s.up_since.is_none() {
                    s.up_since = Some(Instant::now());
                }
            });
            self.set_phase(Phase::Running);
            self.log("VM 就绪（没有启动 ComfyUI；需要时运行 cumulus comfy start）");
            self.notify("VM 已就绪", false);
            self.monitor(g);
            return;
        }
        if !self.run_comfy(g, &ssh, true) {
            return;
        }
        self.monitor(g);
    }

    /// 在已经开着的 VM 上装并启动 ComfyUI（up --no-comfy 开的机）
    pub fn start_comfy(&self) -> anyhow::Result<()> {
        let (phase, mode, booting) = {
            let s = self.state();
            (s.phase(), s.comfy_mode, s.comfy_booting)
        };
        if phase != Phase::Running {
            anyhow::bail!("VM 还没开好");
        }
        if mode || booting {
            anyhow::bail!("ComfyUI 已经在运行或正在启动");
        }
        let Some(ssh) = self.ssh() else { anyhow::bail!("没有连接到 VM") };
        let g = self.gen_.load(Ordering::SeqCst);
        let e = self.clone();
        self.edit(|s| s.comfy_booting = true);
        std::thread::spawn(move || {
            let _ = ssh.run(&format!("mkdir -p {KIT_DIR} && echo comfy > {KIT_DIR}/mode"), None, Duration::from_secs(20));
            let ok = e.run_comfy(g, &ssh, false);
            e.edit(|s| {
                s.comfy_booting = false;
                s.comfy_mode = ok;
            });
            if !ok {
                let _ = ssh.run(&format!("echo bare > {KIT_DIR}/mode"), None, Duration::from_secs(20));
            }
        });
        Ok(())
    }

    /// 在 VM 上跑 boot.sh：安装、启动 ComfyUI。in_boot = 开机流程的一部分（失败时整个开机算失败）
    fn run_comfy(&self, g: u64, ssh: &Ssh, in_boot: bool) -> bool {
        let cfg = self.config();
        if in_boot {
            self.set_phase(Phase::Booting);
        }
        self.step("install");
        let nodes = cfg.custom_nodes.split_whitespace().collect::<Vec<_>>().join("\n");
        let mut script = String::new();
        let drive_root = if cfg.mount_drive { cfg.drive_root.clone() } else { String::new() };
        script.push_str(&format!("export DRIVE_ROOT={}\n", sh_quote(&drive_root)));
        script.push_str(&format!("export CUSTOM_NODES={}\n", sh_quote(&nodes)));
        script.push_str(&format!("export EXTRA_ARGS={}\n", sh_quote(&cfg.extra_args)));
        script.push_str(&format!("export OUTPUT_DRIVE={}\n", if cfg.output_to_drive { 1 } else { 0 }));
        // 记录开机时刻，出图同步只拿这之后的文件（重新接上时沿用原来的）
        script.push_str(
            "mkdir -p /content/.cumulus; [ -f /content/.cumulus/since ] || cp /content/.nimbus/since /content/.cumulus/since 2>/dev/null || date +%s > /content/.cumulus/since\n",
        );
        script.push_str(BOOT_SH);
        let mut ready = false;
        let mut fail = None;
        let me = self.clone();
        let res = ssh.stream("bash -s", Some(script.into_bytes()), |line| {
            if let Some(rest) = line.strip_prefix("@@STAGE ") {
                let (key, label) = rest.split_once(' ').unwrap_or((rest, ""));
                me.step(key);
                me.log(format!("── {label}"));
            } else if line.starts_with("@@READY") {
                ready = true;
            } else if let Some(m) = line.strip_prefix("@@FAIL ") {
                fail = Some(m.to_string());
            } else {
                me.log(line.to_string());
            }
        });
        if !self.alive(g) {
            return false;
        }
        if !ready {
            let m = fail.or_else(|| res.err().map(|e| e.to_string())).unwrap_or_else(|| "启动脚本中断".into());
            self.log(format!("失败：{m}"));
            if in_boot {
                self.set_phase(Phase::Failed(m));
            } else {
                self.notify(format!("ComfyUI 没有启动：{m}"), true);
            }
            return false;
        }
        if in_boot {
            self.finish_steps();
        }
        self.edit(|s| {
            s.comfy_up = true;
            s.last_active = Some(Instant::now());
            if s.up_since.is_none() {
                s.up_since = Some(Instant::now());
            }
        });
        if in_boot {
            self.set_phase(Phase::Running);
        }
        let secs = self.state().boot_secs.unwrap_or(0.0);
        self.log(if in_boot { format!("ComfyUI 就绪，用时 {secs:.0} 秒") } else { "ComfyUI 就绪".to_string() });
        self.notify("ComfyUI 已就绪", false);
        let cfg = self.config();
        if cfg.ssd_enabled() && cfg.ssd_auto && !cfg.ssd_models.is_empty() {
            self.log(format!("把选中的 {} 个模型复制到本地 SSD", cfg.ssd_models.len()));
            self.ssd_sync();
        }
        true
    }

    /// 挂载 Drive。需要授权时把地址交给界面，等用户点「我已授权」；
    /// 授权没完成（Colab 返回 400）就重新请求一次授权，而不是直接失败
    fn mount_drive(&self, g: u64, ssh: &Ssh) -> bool {
        let cfg = self.config();
        let mounted = || ssh.run("mountpoint -q /content/drive && echo yes", None, Duration::from_secs(30)).map(|o| o.contains("yes")).unwrap_or(false);
        if mounted() {
            self.log("Google Drive 已挂载");
            self.edit(|s| s.drive_ok = true);
            return true;
        }
        let mut last_err = String::from("没有完成授权");
        for attempt in 1..=4 {
            if !self.alive(g) {
                return false;
            }
            if attempt > 1 {
                self.log(format!("授权还没完成，重新请求授权（第 {attempt} 次）"));
            }
            match self.drivemount_once(&cfg.session) {
                DriveResult::Mounted => break,
                DriveResult::AuthFailed(m) => last_err = m,
                DriveResult::Error(m) => {
                    last_err = m;
                    break;
                }
            }
        }
        if !self.alive(g) {
            return false;
        }
        if mounted() {
            self.edit(|s| s.drive_ok = true);
            self.log("Google Drive 已挂载");
            let root = cfg.drive_root.clone();
            if ssh.run(&format!("test -d {}", sh_quote(&root)), None, Duration::from_secs(30)).is_err() {
                self.log(format!("注意：Drive 上没有 {root}，会自动创建；模型请放到它下面的 models/<类别>/"));
                let _ = ssh.run(&format!("mkdir -p {}/models/checkpoints", sh_quote(&root)), None, Duration::from_secs(30));
            }
            true
        } else {
            self.set_phase(Phase::Failed(format!("挂载 Google Drive 失败：{last_err}。可以点「开机」重试（不会重开 VM），或在设置里关掉 Drive")));
            false
        }
    }

    /// 跑一次 `colab drivemount`
    fn drivemount_once(&self, session: &str) -> DriveResult {
        self.log(format!("$ colab drivemount -s {session}"));
        let mut child = match remote::drivemount(session) {
            Ok(c) => c,
            Err(err) => return DriveResult::Error(err.to_string()),
        };
        *self.drive_stdin.lock().unwrap() = child.stdin.take();
        // stderr 也要读掉，不然缓冲区满了会卡住
        if let Some(err) = child.stderr.take() {
            let me = self.clone();
            std::thread::spawn(move || {
                for l in BufReader::new(err).lines().map_while(Result::ok) {
                    let l = remote::strip_ansi(&l);
                    if !l.trim().is_empty() {
                        me.log(l);
                    }
                }
            });
        }
        let mut mounted = false;
        let mut auth_failed = None;
        let mut error = None;
        if let Some(out) = child.stdout.take() {
            // CLI 打印 "Press Enter after you have granted access... " 不带换行，按字节读
            let mut r = BufReader::new(out);
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                match std::io::Read::read(&mut r, &mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if byte[0] != b'\n' {
                    line.push(byte[0]);
                    if !line.ends_with(b"... ") {
                        continue;
                    }
                }
                let l = remote::strip_ansi(&String::from_utf8_lossy(&line)).trim().to_string();
                line.clear();
                if l.is_empty() {
                    continue;
                }
                if l.starts_with("https://accounts.google.com") {
                    self.edit(|s| s.drive_auth_url = Some(l.clone()));
                    self.log("需要在浏览器里授权 Google Drive（已自动打开授权页）");
                    continue;
                }
                if l.contains("Mounted at") {
                    mounted = true;
                }
                if l.contains("Error propagating") {
                    auth_failed = Some("浏览器里还没点「允许」".to_string());
                    // 后面是一大段 HTML 错误页，不显示
                    self.log(l);
                    break;
                }
                if l.contains("ValueError") || l.contains("Error:") {
                    error = Some(l.clone());
                }
                if l.starts_with('<') || l.contains("{margin:") {
                    continue;
                }
                self.log(l);
            }
        }
        if auth_failed.is_some() {
            let _ = child.kill();
        }
        let _ = child.wait();
        *self.drive_stdin.lock().unwrap() = None;
        self.edit(|s| s.drive_auth_url = None);
        if mounted {
            DriveResult::Mounted
        } else if let Some(m) = auth_failed {
            DriveResult::AuthFailed(m)
        } else {
            DriveResult::Error(error.unwrap_or_else(|| "colab drivemount 没有成功".into()))
        }
    }

    /// 用户在浏览器里授权完成
    pub fn drive_continue(&self) {
        if let Some(i) = self.drive_stdin.lock().unwrap().as_mut() {
            let _ = i.write_all(b"\n");
            let _ = i.flush();
        }
        self.edit(|s| s.drive_auth_url = None);
        self.log("继续挂载…");
    }

    /// 关机：先把最后的出图同步回来，再释放 VM
    pub fn stop(&self, reason: Option<String>) {
        let g = self.gen_.fetch_add(1, Ordering::SeqCst) + 1;
        let e = self.clone();
        self.edit(|s| {
            s.phase = Some(Phase::Stopping);
            s.auto_stopped = reason.clone();
            s.drive_auth_url = None;
        });
        if let Some(r) = &reason {
            self.log(format!("自动关机：{r}"));
        }
        std::thread::spawn(move || {
            if let Some(ssh) = e.ssh() {
                if ssh.alive() {
                    e.log("关机前同步出图…");
                    let deadline = Instant::now() + Duration::from_secs(90);
                    let _ = e.sync_outputs(&ssh, Some(deadline));
                }
            }
            // 写进 Drive 的文件（训练结果、下载的模型、push 到 drive: 的文件）是后台慢慢上传的，
            // 关机前让 Drive 把排队的上传做完，不然 VM 一释放就丢了
            if e.state().drive_ok {
                e.log("关机前把还没上传完的文件写回 Google Drive…");
                let session = e.config().session;
                match remote::kernel_exec(&session, "from google.colab import drive\ndrive.flush_and_unmount()", 900) {
                    Ok(_) => e.log("Drive 已同步"),
                    Err(err) => e.log(format!("同步 Drive 没有完成：{err}")),
                }
                e.edit(|s| s.drive_ok = false);
            }
            if let Some(mut i) = e.drive_stdin.lock().unwrap().take() {
                let _ = i.write_all(b"\n");
            }
            let cfg = e.config();
            e.log(format!("$ colab stop -s {}", cfg.session));
            let res = remote::stop_session(&cfg.session);
            e.disconnect();
            if !e.alive(g) {
                return;
            }
            match res {
                Ok(()) => {
                    e.edit(|s| {
                        s.phase = Some(Phase::Off);
                        s.comfy_up = false;
                        s.gpu = None;
                        s.up_since = None;
                        s.queue = (0, 0);
                        s.jobs.clear();
                        s.forwards.clear();
                        s.comfy_mode = false;
                    });
                    e.log("VM 已释放");
                    e.notify(if reason.is_some() { "已自动关机" } else { "已关机" }, false);
                }
                Err(err) => e.set_phase(Phase::Failed(format!("关机失败：{err}。请再点一次关机，或运行 colab stop -s {}", cfg.session))),
            }
            e.refresh_usage();
        });
    }

    fn disconnect(&self) {
        if let Some(ssh) = self.ssh.lock().unwrap().take() {
            ssh.disconnect();
        }
        if let Some(mut m) = self.master.lock().unwrap().take() {
            let _ = m.kill();
            let _ = m.wait();
        }
    }

    /// 退出程序时调用：只断开连接，不关 VM
    pub fn shutdown_local(&self) {
        self.gen_.fetch_add(1, Ordering::SeqCst);
        self.disconnect();
    }

    /// 推迟自动关机（重新计算闲置时间）
    pub fn extend(&self) {
        self.edit(|s| s.last_active = Some(Instant::now()));
    }

    pub fn refresh_usage(&self) {
        let acct = remote::account();
        if let Ok(u) = remote::usage() {
            self.edit(|s| {
                s.usage = u;
                s.usage_at = Some(Instant::now());
            });
            self.edit_account(&acct, |a| {
                a.balance = u.balance;
                a.rate = u.rate;
                a.checked = now_secs() as u64;
                a.error = None;
            });
        }
    }

    // ------------------------------------------------------------ 账号

    /// 改一个账号的记录并存盘
    fn edit_account(&self, id: &str, f: impl FnOnce(&mut Account)) {
        let list = {
            let mut s = self.st.lock().unwrap();
            let Some(a) = s.accounts.iter_mut().find(|a| a.id == id) else { return };
            f(a);
            s.version += 1;
            s.accounts.clone()
        };
        accounts::save(&list);
    }

    pub fn accounts(&self) -> Vec<Account> {
        self.state().accounts.clone()
    }

    /// 查所有账号的余额（各自一个 colab usage，并行），顺便补上不知道的邮箱
    pub fn refresh_accounts(&self) {
        {
            let mut s = self.state();
            if s.accounts_busy {
                return;
            }
            s.accounts_busy = true;
            s.version += 1;
        }
        let e = self.clone();
        std::thread::spawn(move || {
            let active = remote::account();
            let list = e.accounts();
            let handles: Vec<_> = list
                .into_iter()
                .map(|a| {
                    std::thread::spawn(move || {
                        let u = remote::usage_of(&a.id);
                        let email = if a.email.is_empty() && u.is_ok() { remote::whoami(&a.id).ok() } else { None };
                        (a.id, u, email)
                    })
                })
                .collect();
            for h in handles {
                let Ok((id, u, email)) = h.join() else { continue };
                if id == active {
                    if let Ok(u) = &u {
                        let u = *u;
                        e.edit(|s| {
                            s.usage = u;
                            s.usage_at = Some(Instant::now());
                        });
                    }
                }
                e.edit_account(&id, |a| {
                    match &u {
                        Ok(u) => {
                            a.balance = u.balance;
                            a.rate = u.rate;
                            a.checked = now_secs() as u64;
                            a.error = None;
                        }
                        Err(err) => a.error = Some(err.to_string()),
                    }
                    if let Some(m) = email {
                        a.email = m;
                    }
                });
            }
            e.edit(|s| s.accounts_busy = false);
        });
    }

    /// 后台每 15 分钟查一次所有账号的余额（开着的账号另外每分钟查）
    pub fn start_account_poller(&self) {
        let e = self.clone();
        std::thread::spawn(move || loop {
            e.refresh_accounts();
            std::thread::sleep(Duration::from_secs(15 * 60));
        });
    }

    /// 换开机用的账号（关机状态才能换），换完查一下新账号有没有在跑的 VM
    pub fn account_use(&self, id: &str) -> anyhow::Result<()> {
        if self.state().phase().busy() {
            anyhow::bail!("VM 正在运行，先关机再换账号");
        }
        let a = self.accounts().into_iter().find(|a| a.id == id).ok_or_else(|| anyhow::anyhow!("没有这个账号"))?;
        if remote::account() == a.id {
            return Ok(());
        }
        self.update_config(|c| c.account = a.id.clone());
        remote::set_account(&a.id);
        self.edit(|s| {
            s.usage = Usage { balance: a.balance, rate: None };
            s.usage_at = None;
            s.auto_stopped = None;
            s.models.clear();
            s.models_error = None;
            s.workflows = None;
            s.wf_plan = None;
        });
        self.log(format!("换成账号 {}", a.label()));
        self.check_existing();
        Ok(())
    }

    pub fn account_rename(&self, id: &str, name: &str) -> anyhow::Result<()> {
        if !accounts::valid_name(name) {
            anyhow::bail!("名字不能为空，最多 30 个字");
        }
        if self.accounts().iter().any(|a| a.id != id && a.name == name.trim()) {
            anyhow::bail!("已经有叫「{}」的账号了", name.trim());
        }
        if !self.accounts().iter().any(|a| a.id == id) {
            anyhow::bail!("没有这个账号");
        }
        self.edit_account(id, |a| a.name = name.trim().to_string());
        Ok(())
    }

    /// 删掉一个账号（钥匙串里的令牌一起删；主账号不能删，正在用的要先换走）
    pub fn account_remove(&self, id: &str) -> anyhow::Result<()> {
        if id == remote::DEFAULT_ACCOUNT {
            anyhow::bail!("主账号（colab 命令行自己登录的那个）不能删");
        }
        if remote::account() == id {
            anyhow::bail!("这个账号正在用，先换成别的账号");
        }
        let list = {
            let mut s = self.state();
            let n = s.accounts.len();
            s.accounts.retain(|a| a.id != id);
            if s.accounts.len() == n {
                anyhow::bail!("没有这个账号");
            }
            s.version += 1;
            s.accounts.clone()
        };
        accounts::save(&list);
        remote::forget(id);
        Ok(())
    }

    /// 开始登录：新加账号（id = None）或重新登录已有账号。授权地址出来后在 state.login.url 里
    pub fn login_start(&self, id: Option<&str>, name: &str) -> anyhow::Result<String> {
        if self.state().login.as_ref().is_some_and(|l| l.error.is_none()) {
            anyhow::bail!("已经有一个账号在登录，先完成或取消");
        }
        self.login_cancel();
        let list = self.accounts();
        let (id, name, existing) = match id {
            Some(id) => {
                let a = list.iter().find(|a| a.id == id).ok_or_else(|| anyhow::anyhow!("没有这个账号"))?;
                (a.id.clone(), a.name.clone(), true)
            }
            None => {
                let name = name.trim();
                if !accounts::valid_name(name) {
                    anyhow::bail!("给账号起个名字（最多 30 个字）");
                }
                if list.iter().any(|a| a.name == name) {
                    anyhow::bail!("已经有叫「{name}」的账号了");
                }
                (accounts::new_id(&list), name.to_string(), false)
            }
        };
        let mut child = remote::login(&id)?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        *self.login_stdin.lock().unwrap() = stdin;
        *self.login_child.lock().unwrap() = Some(child);
        self.edit(|s| s.login = Some(Login { id: id.clone(), name: name.clone(), existing, started: Some(Instant::now()), ..Default::default() }));

        let out = Arc::new(Mutex::new(String::new()));
        let readers: Vec<_> = [stdout.map(|o| Box::new(o) as Box<dyn std::io::Read + Send>), stderr.map(|o| Box::new(o) as Box<dyn std::io::Read + Send>)]
            .into_iter()
            .flatten()
            .map(|r| {
                let (e, out, id) = (self.clone(), out.clone(), id.clone());
                std::thread::spawn(move || {
                    for line in BufReader::new(r).lines().map_while(Result::ok) {
                        let l = remote::strip_ansi(&line);
                        if let Some(u) = l.split_whitespace().find(|w| w.starts_with("https://accounts.google.com/")) {
                            let u = u.to_string();
                            e.edit(|s| {
                                if let Some(lg) = s.login.as_mut().filter(|lg| lg.id == id) {
                                    lg.url = Some(u);
                                }
                            });
                        } else {
                            out.lock().unwrap().push_str(&l);
                            out.lock().unwrap().push('\n');
                        }
                    }
                })
            })
            .collect();

        let e = self.clone();
        let id2 = id.clone();
        std::thread::spawn(move || {
            for r in readers {
                let _ = r.join();
            }
            let ok = loop {
                let mut g = e.login_child.lock().unwrap();
                let Some(c) = g.as_mut() else { return }; // 取消了
                match c.try_wait() {
                    Ok(Some(st)) => {
                        *g = None;
                        break st.success();
                    }
                    Ok(None) => {}
                    Err(_) => {
                        *g = None;
                        break false;
                    }
                }
                drop(g);
                std::thread::sleep(Duration::from_millis(200));
            };
            *e.login_stdin.lock().unwrap() = None;
            if e.state().login.as_ref().map(|l| l.id.as_str()) != Some(id2.as_str()) {
                return;
            }
            let text = out.lock().unwrap().clone();
            let u = remote::parse_usage(&text);
            if !ok || u.balance.is_none() {
                let why = if text.contains("invalid_grant") || text.contains("Malformed") {
                    "授权码不对或已过期，重新打开登录页再试".to_string()
                } else {
                    remote::last_lines(&text, 2)
                };
                e.edit(|s| {
                    if let Some(lg) = s.login.as_mut() {
                        lg.busy = false;
                        lg.error = Some(if why.is_empty() { "登录没有成功".into() } else { why });
                    }
                });
                if !existing {
                    remote::forget(&id2);
                }
                return;
            }
            let email = remote::whoami(&id2).unwrap_or_default();
            // 同一个 Google 账号加了两次
            if !existing {
                if let Some(dup) = e.accounts().into_iter().find(|a| !email.is_empty() && a.email.eq_ignore_ascii_case(&email)) {
                    remote::forget(&id2);
                    e.edit(|s| {
                        if let Some(lg) = s.login.as_mut() {
                            lg.busy = false;
                            lg.error = Some(format!("这个 Google 账号已经添加过了（{}）", dup.name));
                        }
                    });
                    return;
                }
            }
            let acct = Account {
                id: id2.clone(),
                name: name.clone(),
                email,
                balance: u.balance,
                rate: u.rate,
                checked: now_secs() as u64,
                error: None,
            };
            let list = {
                let mut s = e.st.lock().unwrap();
                match s.accounts.iter_mut().find(|a| a.id == id2) {
                    Some(a) => *a = Account { name: a.name.clone(), email: if acct.email.is_empty() { a.email.clone() } else { acct.email.clone() }, ..acct.clone() },
                    None => s.accounts.push(acct.clone()),
                }
                s.login = None;
                s.version += 1;
                s.accounts.clone()
            };
            accounts::save(&list);
            if remote::account() == id2 {
                e.refresh_usage();
                if matches!(e.state().phase(), Phase::Failed(_)) {
                    e.check_existing();
                }
            }
            e.notify(format!("{}：{} 登录成功，余额 {:.1} CU", if existing { "重新登录" } else { "已添加账号" }, acct.name, acct.balance.unwrap_or(0.0)), false);
        });
        Ok(id)
    }

    /// 提交浏览器里拿到的授权码
    pub fn login_code(&self, code: &str) -> anyhow::Result<()> {
        let code = code.trim();
        if code.is_empty() || code.contains(char::is_whitespace) {
            anyhow::bail!("授权码不对");
        }
        let mut g = self.login_stdin.lock().unwrap();
        let Some(mut w) = g.take() else { anyhow::bail!("没有在等授权码的登录") };
        w.write_all(format!("{code}\n").as_bytes())?;
        w.flush()?;
        drop(w);
        self.edit(|s| {
            if let Some(lg) = s.login.as_mut() {
                lg.busy = true;
                lg.error = None;
            }
        });
        Ok(())
    }

    pub fn login_cancel(&self) {
        if let Some(mut c) = self.login_child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        *self.login_stdin.lock().unwrap() = None;
        let l = self.state().login.take();
        if let Some(l) = l {
            if !l.existing {
                remote::forget(&l.id);
            }
            self.edit(|_| {});
        }
    }

    // ------------------------------------------------------------ 监控

    fn monitor(&self, g: u64) {
        // 出图同步单独一个线程，不拖慢状态刷新
        {
            let e = self.clone();
            std::thread::spawn(move || {
                while e.alive(g) {
                    if let Some(ssh) = e.ssh() {
                        if let Err(err) = e.sync_outputs(&ssh, None) {
                            e.log(format!("同步出图失败：{err}"));
                        }
                    }
                    std::thread::sleep(Duration::from_secs(4));
                }
            });
        }
        let mut last_usage = Instant::now();
        let mut last_beat = Instant::now();
        let mut fails = 0;
        let mut warned = false;
        while self.alive(g) {
            std::thread::sleep(Duration::from_secs(3));
            if !self.alive(g) {
                break;
            }
            let Some(ssh) = self.ssh() else { break };
            // 主连接断了就重连
            let master_dead = self.master.lock().unwrap().as_mut().map(|m| m.try_wait().ok().flatten().is_some()).unwrap_or(true);
            if master_dead || !ssh.alive() {
                fails += 1;
                self.log("连接断开，正在重连…");
                self.edit(|s| s.comfy_up = false);
                let port = self.state().local_port;
                match ssh.connect(port) {
                    Ok(c) => {
                        *self.master.lock().unwrap() = Some(c);
                        self.log("已重新连接");
                        fails = 0;
                        // 额外的端口转发挂在主连接上，重连后补上
                        for (l, r) in self.state().forwards.clone() {
                            if let Err(err) = ssh.forward(l, r, false) {
                                self.log(format!("恢复端口转发 {l} → {r} 失败：{err}"));
                            }
                        }
                    }
                    Err(err) => {
                        self.log(format!("重连失败：{err}"));
                        if fails >= 5 {
                            // 可能 VM 已经被 Colab 回收
                            let still = remote::sessions().map(|l| l.iter().any(|s| s.name == ssh.session)).unwrap_or(true);
                            if !still {
                                self.disconnect();
                                self.edit(|s| {
                                    s.phase = Some(Phase::Off);
                                    s.comfy_up = false;
                                    s.gpu = None;
                                    s.up_since = None;
                                });
                                self.notify("VM 已被 Colab 回收", true);
                                break;
                            }
                        }
                        continue;
                    }
                }
            }
            self.poll(&ssh);
            if last_usage.elapsed() > Duration::from_secs(60) {
                last_usage = Instant::now();
                self.refresh_usage();
            }
            if last_beat.elapsed() > Duration::from_secs(600) {
                last_beat = Instant::now();
                let name = ssh.session.clone();
                let me = self.clone();
                std::thread::spawn(move || {
                    if let Err(err) = remote::heartbeat(&name) {
                        me.log(format!("内核心跳失败：{err}"));
                    }
                });
            }
            // 自动关机
            if let Some(reason) = self.auto_stop_reason() {
                self.stop(Some(reason));
                break;
            }
            let left = self.idle_left();
            match left {
                Some(l) if l <= Duration::from_secs(120) && !warned => {
                    warned = true;
                    self.notify(format!("闲置太久，{} 后自动关机（点「延长」可以推迟）", remote::fmt_duration(l.as_secs())), true);
                }
                Some(l) if l > Duration::from_secs(120) => warned = false,
                _ => {}
            }
        }
    }

    fn poll(&self, ssh: &Ssh) {
        // 出图在单独的线程里同步，这里给一个不存在的目录，不列文件
        let want_log = self.want_log.load(Ordering::SeqCst);
        let cmd = format!("python3 - /nonexistent 0 {}", if want_log { 1 } else { 0 });
        let Ok(out) = ssh.run(&cmd, Some(POLL_PY.as_bytes()), Duration::from_secs(20)) else { return };
        let p = parse_poll(&out);
        self.edit(|s| {
            if let Some(g) = p.gpu.clone() {
                s.gpu = Some(g);
            }
            if p.mem.1 > 0 {
                s.mem = p.mem;
            }
            if p.disk.1 > 0 {
                s.disk = p.disk;
            }
            s.comfy_up = p.comfy_up;
            s.queue = p.queue;
            // 后台任务在跑（哪怕只用 CPU，比如处理数据）也不算闲置
            let busy = p.queue.0 + p.queue.1 > 0 || p.gpu.as_ref().map(|g| g.util >= 20.0).unwrap_or(false) || p.jobs.iter().any(Job::running);
            if busy || s.last_active.is_none() {
                s.last_active = Some(Instant::now());
            }
            if want_log {
                s.comfy_log = p.log;
            }
        });
        self.remember_room();
        self.maybe_warm(p.queued);
        self.update_jobs(p.jobs);
    }

    // ------------------------------------------------------------ 后台任务

    /// 记下任务状态；刚结束的提示一下；要拉回结果、跑完关机的去处理
    fn update_jobs(&self, jobs: Vec<Job>) {
        let old = std::mem::replace(&mut self.state().jobs, jobs.clone());
        for j in &jobs {
            if !j.running() && old.iter().any(|o| o.id == j.id && o.running()) {
                let t = format!("任务 {}（{}）{}", j.id, j.name, j.state_label());
                self.log(t.clone());
                self.notify(t, j.exit != Some(0));
            }
        }
        self.edit(|_| {});
        let any_running = jobs.iter().any(Job::running);
        for j in jobs.iter().filter(|j| !j.running() && (j.pull.is_some() || j.down_after)) {
            // 要关机的任务等其他任务都跑完再处理
            if j.down_after && any_running {
                continue;
            }
            if !self.job_handling.lock().unwrap().insert(j.id.clone()) {
                continue;
            }
            let (e, j) = (self.clone(), j.clone());
            std::thread::spawn(move || {
                e.finish_job(&j);
                e.job_handling.lock().unwrap().remove(&j.id);
            });
        }
    }

    /// 任务跑完：拉回 --pull 指定的结果，标记已处理；带 --down-after 的接着关机
    fn finish_job(&self, j: &Job) {
        let Some(ssh) = self.ssh() else { return };
        let mut pulled_ok = true;
        if let Some(path) = &j.pull {
            let dir = PathBuf::from(self.config().output_local).join("jobs").join(format!("{}-{}", j.id, safe_name(&j.name)));
            self.log(format!("任务 {} 结束，把 {path} 拉回 {}", j.id, dir.display()));
            match ssh.pull(std::slice::from_ref(path), &dir, |_| {}) {
                Ok(n) => {
                    self.log(format!("已拉回 {}（{}）", dir.display(), fmt_bytes(n)));
                    self.notify(format!("任务 {} 的结果已拉回本机", j.id), false);
                }
                Err(err) => {
                    pulled_ok = false;
                    self.log(format!("拉回任务 {} 的结果失败：{err}", j.id));
                    self.notify(format!("拉回任务 {} 的结果失败，VM 先不关", j.id), true);
                }
            }
        }
        let _ = ssh.run(&format!("python3 {KIT_DIR}/job.py handled {}", sh_quote(&j.id)), None, Duration::from_secs(20));
        if j.down_after && pulled_ok && self.state().phase() == Phase::Running {
            self.stop(Some(format!("任务 {}（{}）跑完了", j.id, j.name)));
        }
    }

    /// 停掉一个后台任务（界面上的「停止」）
    pub fn job_kill(&self, id: &str) {
        let Some(ssh) = self.ssh() else { return };
        let (e, id) = (self.clone(), id.to_string());
        std::thread::spawn(move || {
            if let Err(err) = ssh.run(&format!("python3 {KIT_DIR}/job.py kill {}", sh_quote(&id)), None, Duration::from_secs(60)) {
                e.notify(format!("停止任务 {id} 失败：{err}"), true);
            }
        });
    }

    // ------------------------------------------------------------ 端口转发

    /// 把 VM 上的端口转发到本机（TensorBoard、Jupyter、自己的 Web 界面等）。返回本机端口
    pub fn forward_add(&self, remote_port: u16, local: Option<u16>) -> anyhow::Result<u16> {
        let Some(ssh) = self.ssh().filter(|_| self.state().phase() == Phase::Running) else { anyhow::bail!("VM 没有开着") };
        if let Some(&(l, _)) = self.state().forwards.iter().find(|f| f.1 == remote_port) {
            return Ok(l);
        }
        let mut port = local.unwrap_or(remote_port);
        let taken = |p: u16| p == self.state().local_port || self.state().forwards.iter().any(|f| f.0 == p) || !remote::port_free(p);
        if local.is_some() && taken(port) {
            anyhow::bail!("本机端口 {port} 被占用");
        }
        while taken(port) && port < u16::MAX - 1 {
            port += 1;
        }
        ssh.forward(port, remote_port, false)?;
        self.edit(|s| s.forwards.push((port, remote_port)));
        self.log(format!("端口转发：http://127.0.0.1:{port} → VM {remote_port}"));
        Ok(port)
    }

    pub fn forward_remove(&self, remote_port: u16) -> anyhow::Result<()> {
        let Some(&(l, r)) = self.state().forwards.iter().find(|f| f.1 == remote_port) else { anyhow::bail!("没有转发 VM 端口 {remote_port}") };
        if let Some(ssh) = self.ssh() {
            let _ = ssh.forward(l, r, true);
        }
        self.edit(|s| s.forwards.retain(|f| f.1 != remote_port));
        Ok(())
    }

    /// 开着时量出这种 GPU 的 VM 上能放多少模型，记进设置（变化超过 1 GB 才写）
    fn remember_room(&self) {
        let Some(room) = self.ssd_room_now() else { return };
        let cfg_gpu = self.config().gpu;
        let gpu = {
            let s = self.state();
            if s.phase() != Phase::Running || !s.models.iter().any(|m| !m.name.is_empty()) {
                return;
            }
            if s.hardware.is_empty() { cfg_gpu } else { s.hardware.clone() }
        };
        let old = self.config().ssd_room.get(&gpu).copied().unwrap_or(0);
        if old.abs_diff(room) > 1 << 30 {
            self.update_config(|c| {
                c.ssd_room.insert(gpu, room);
            });
        }
    }

    /// 离闲置关机还剩多久
    pub fn idle_left(&self) -> Option<Duration> {
        let cfg = self.config();
        let s = self.state();
        if cfg.idle_min == 0 || s.phase() != Phase::Running {
            return None;
        }
        let limit = Duration::from_secs(cfg.idle_min as u64 * 60);
        Some(limit.saturating_sub(s.last_active?.elapsed()))
    }

    /// 离最长开机时间还剩多久
    pub fn max_left(&self) -> Option<Duration> {
        let cfg = self.config();
        let s = self.state();
        if cfg.max_hours <= 0.0 || !s.phase().busy() {
            return None;
        }
        let limit = Duration::from_secs_f32(cfg.max_hours * 3600.0);
        Some(limit.saturating_sub(s.up_since?.elapsed()))
    }

    fn auto_stop_reason(&self) -> Option<String> {
        let cfg = self.config();
        if self.idle_left() == Some(Duration::ZERO) {
            return Some(format!("闲置超过 {} 分钟", cfg.idle_min));
        }
        if self.max_left() == Some(Duration::ZERO) {
            return Some(format!("开机超过 {} 小时", cfg.max_hours));
        }
        let bal = self.state().usage.balance;
        if let Some(b) = bal {
            if cfg.min_cu > 0.0 && b < cfg.min_cu {
                return Some(format!("CU 余额 {b:.1} 低于 {}", cfg.min_cu));
            }
        }
        None
    }

    // ------------------------------------------------------------ 出图同步

    fn session_dir(&self) -> PathBuf {
        PathBuf::from(self.config().output_local)
    }

    /// 本机出图目录里已有的文件（最新的在前）
    pub fn load_local_outputs(&self) {
        let root = self.session_dir();
        let mut list = Vec::new();
        walk(&root, &root, &mut list, 0);
        list.sort_by(|a, b| b.at.cmp(&a.at));
        list.truncate(2000);
        self.edit(|s| s.outputs = list);
    }

    /// 把 VM 上新生成的文件拉回本机：~/Pictures/Cumulus/<开机日期时间>/<相对路径>
    fn sync_outputs(&self, ssh: &Ssh, deadline: Option<Instant>) -> anyhow::Result<()> {
        let cfg = self.config();
        let since: f64 = ssh
            .run("cat /content/.cumulus/since 2>/dev/null", None, Duration::from_secs(20))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0.0);
        let cmd = format!("python3 - {} {} 0", sh_quote(&cfg.remote_output()), since);
        let out = ssh.run(&cmd, Some(POLL_PY.as_bytes()), Duration::from_secs(30))?;
        let folder = session_folder(since);
        let root = PathBuf::from(&cfg.output_local).join(&folder);
        let mut files: Vec<(String, u64, f64)> = out
            .lines()
            .filter_map(|l| l.strip_prefix("out "))
            .filter_map(|l| {
                let mut it = l.split('\t');
                Some((it.next()?.to_string(), it.next()?.parse().ok()?, it.next()?.parse().ok()?))
            })
            .collect();
        files.sort_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal));
        let have: HashSet<PathBuf> = self.state().outputs.iter().map(|o| o.local.clone()).collect();
        for (rel, size, mtime) in files {
            if deadline.is_some_and(|d| Instant::now() > d) {
                break;
            }
            // 刚写出来的文件可能还没写完，等 2 秒后再拿
            if now_secs() - mtime < 2.0 && deadline.is_none() {
                continue;
            }
            let local = root.join(&rel);
            if have.contains(&local) || std::fs::metadata(&local).map(|m| m.len() == size).unwrap_or(false) {
                continue;
            }
            self.edit(|s| s.syncing = Some(rel.clone()));
            let remote_path = format!("{}/{}", cfg.remote_output().trim_end_matches('/'), rel);
            let res = ssh.download(&remote_path, &local);
            self.edit(|s| s.syncing = None);
            match res {
                Ok(n) => {
                    self.edit(|s| {
                        s.outputs.retain(|o| o.local != local);
                        s.outputs.insert(0, Output { rel: format!("{folder}/{rel}"), size: n, local: local.clone(), at: SystemTime::now() });
                    });
                }
                Err(err) => self.log(format!("下载 {rel} 失败：{err}")),
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ 模型

    pub fn load_models(&self) {
        let Some(ssh) = self.ssh() else {
            self.edit(|s| s.models_error = Some("开机后才能查看 Drive 上的模型".into()));
            return;
        };
        let root = self.config().models_root();
        self.edit(|s| {
            s.models_loading = true;
            s.models_error = None;
        });
        let e = self.clone();
        std::thread::spawn(move || {
            let cmd = format!(
                "mkdir -p {r}; cd {r} && for d in */; do echo \"dir ${{d%/}}\"; done; find -L . -mindepth 2 -maxdepth 3 -type f ! -name '.*' ! -name 'put_*_here' -printf 'f %P\\t%s\\n' 2>/dev/null; {ssd}",
                r = sh_quote(&root),
                ssd = SSD_LIST
            );
            let res = ssh.run(&cmd, None, Duration::from_secs(120));
            e.edit(|s| {
                s.models_loading = false;
                match res {
                    Ok(out) => {
                        let on_ssd = parse_ssd_list(&out);
                        let mut list = Vec::new();
                        for l in out.lines() {
                            if let Some(d) = l.strip_prefix("dir ") {
                                list.push(Model { category: d.to_string(), name: String::new(), size: 0, ssd: false });
                            } else if let Some(f) = l.strip_prefix("f ") {
                                let Some((path, size)) = f.split_once('\t') else { continue };
                                let Some((cat, name)) = path.split_once('/') else { continue };
                                list.push(Model { category: cat.into(), name: name.into(), size: size.parse().unwrap_or(0), ssd: on_ssd.contains(path) });
                            }
                        }
                        list.sort_by(|a, b| a.category.cmp(&b.category).then(a.name.cmp(&b.name)));
                        for m in list.iter().filter(|m| !m.name.is_empty()) {
                            s.known_sizes.insert(m.key(), m.size);
                        }
                        let cache: String = s.known_sizes.iter().map(|(k, n)| format!("{k}\t{n}\n")).collect();
                        let _ = std::fs::write(size_cache_path(), cache);
                        s.models = list;
                    }
                    Err(err) => s.models_error = Some(err.to_string()),
                }
            });
        });
    }

    /// 在 VM 上把模型下载到 models/<类别>/（接了 Drive 就是 Drive 上，永久保存）
    pub fn download_model(&self, url: String, category: String, name: String) -> Option<u64> {
        let Some(ssh) = self.ssh() else {
            self.notify("开机后才能下载模型", true);
            return None;
        };
        let cfg = self.config();
        let id = self.seq.fetch_add(1, Ordering::SeqCst);
        let cancel = Arc::new(AtomicBool::new(false));
        let shown = if name.is_empty() { url.rsplit('/').next().unwrap_or(&url).split('?').next().unwrap_or("").to_string() } else { name.clone() };
        self.edit(|s| {
            s.downloads.insert(
                0,
                Download { id, url: url.clone(), category: category.clone(), name: shown, done: 0, total: 0, speed: 0.0, status: DlStatus::Queued, to_ssd: false, cancel: cancel.clone() },
            )
        });
        let e = self.clone();
        std::thread::spawn(move || {
            let dest = format!("{}/{}", cfg.models_root(), category);
            let mut script = String::new();
            script.push_str(&format!("export HF_TOKEN={} CIVITAI_TOKEN={}\n", sh_quote(&cfg.hf_token), sh_quote(&cfg.civitai_token)));
            script.push_str(&format!("cat > /content/.cumulus/dl.py <<'CUMULUS_EOF'\n{DL_PY}\nCUMULUS_EOF\n"));
            script.push_str(&format!(
                "exec python3 /content/.cumulus/dl.py {} {} {}\n",
                sh_quote(&url),
                sh_quote(&dest),
                sh_quote(&name)
            ));
            if e.run_task(id, &ssh, script, &cancel) {
                let name = e.state().downloads.iter().find(|d| d.id == id).map(|d| d.name.clone()).unwrap_or_default();
                e.notify(format!("{name} 下载完成（{category}）"), false);
                e.load_models();
            }
        });
        Some(id)
    }

    /// 在 VM 上跑一个带 @@NAME / @@DL / @@DONE / @@FAIL 输出的任务，把进度写进对应的 Download。
    /// 成功返回 true
    fn run_task(&self, id: u64, ssh: &Ssh, script: String, cancel: &AtomicBool) -> bool {
        let upd = |f: &dyn Fn(&mut Download)| {
            self.edit(|s| {
                if let Some(d) = s.downloads.iter_mut().find(|d| d.id == id) {
                    f(d);
                }
            })
        };
        upd(&|d| d.status = DlStatus::Running);
        let mut last = (Instant::now(), 0u64);
        let mut started = false;
        let mut result: Option<Result<String, String>> = None;
        let res = ssh.stream("mkdir -p /content/.cumulus && bash -s", Some(script.into_bytes()), |line| {
            if cancel.load(Ordering::SeqCst) {
                return;
            }
            if let Some(n) = line.strip_prefix("@@NAME ") {
                let n = n.to_string();
                upd(&|d| d.name = n.clone());
            } else if let Some(p) = line.strip_prefix("@@DL ") {
                let mut it = p.split_whitespace();
                let done: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                let total: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                // 第一条进度只当起点（续传时 done 一开始就很大，不能算进速度）
                if !started {
                    started = true;
                    last = (Instant::now(), done);
                    upd(&|d| {
                        d.done = done;
                        d.total = total;
                    });
                    return;
                }
                let dt = last.0.elapsed().as_secs_f64();
                let speed = if dt > 0.2 { (done.saturating_sub(last.1)) as f64 / dt } else { -1.0 };
                if dt > 0.2 {
                    last = (Instant::now(), done);
                }
                upd(&|d| {
                    d.done = done;
                    d.total = total;
                    if speed >= 0.0 {
                        d.speed = if d.speed > 0.0 { d.speed * 0.6 + speed * 0.4 } else { speed };
                    }
                });
            } else if let Some(p) = line.strip_prefix("@@DONE ") {
                result = Some(Ok(p.to_string()));
            } else if let Some(m) = line.strip_prefix("@@FAIL ") {
                result = Some(Err(m.to_string()));
            }
        });
        if cancel.load(Ordering::SeqCst) {
            upd(&|d| d.status = DlStatus::Cancelled);
            return false;
        }
        match result {
            Some(Ok(_)) => {
                upd(&|d| {
                    d.status = DlStatus::Done;
                    d.done = d.done.max(d.total);
                });
                true
            }
            Some(Err(m)) => {
                upd(&|d| d.status = DlStatus::Failed(m.clone()));
                false
            }
            None => {
                let m = res.err().map(|e| e.to_string()).unwrap_or_else(|| "连接中断".into());
                upd(&|d| d.status = DlStatus::Failed(m.clone()));
                false
            }
        }
    }

    pub fn cancel_download(&self, id: u64) {
        let Some(d) = self.state().downloads.iter().find(|d| d.id == id).cloned() else { return };
        d.cancel.store(true, Ordering::SeqCst);
        self.edit(|s| {
            if let Some(x) = s.downloads.iter_mut().find(|x| x.id == id) {
                x.status = DlStatus::Cancelled;
            }
        });
        if d.status == DlStatus::Queued {
            return;
        }
        if let Some(ssh) = self.ssh() {
            let url = d.url.clone();
            let pat = if d.to_ssd { format!("cp.py {url}") } else { format!("dl.py {}", url.split('?').next().unwrap_or(&url)) };
            std::thread::spawn(move || {
                // 按地址找到进程结束掉（留下的 .part 下次可以接着下 / 接着复制）
                let _ = ssh.run(&format!("pkill -f -- {}", sh_quote(&regex_escape(&pat))), None, Duration::from_secs(20));
            });
        }
    }

    pub fn clear_finished_downloads(&self) {
        self.edit(|s| s.downloads.retain(|d| d.active()));
    }

    pub fn delete_model(&self, category: String, name: String) {
        let Some(ssh) = self.ssh() else { return };
        let path = format!("{}/{}/{}", self.config().models_root(), category, name);
        let ssd = format!("{SSD_ROOT}/models/{category}/{name}");
        self.ssd_select(&category, &name, false);
        let e = self.clone();
        std::thread::spawn(move || {
            match ssh.run(&format!("rm -f -- {} {}", sh_quote(&path), sh_quote(&ssd)), None, Duration::from_secs(60)) {
                Ok(_) => e.notify(format!("已删除 {name}（在 Drive 回收站里还能找回）"), false),
                Err(err) => e.notify(format!("删除失败：{err}"), true),
            }
            e.load_models();
        });
    }
}

impl Engine {
    // ------------------------------------------------------------ 本地 SSD

    /// 勾选 / 取消一个模型放 SSD。勾选：记进设置并开始复制；取消：停掉复制、删掉 SSD 上的副本
    pub fn ssd_select(&self, category: &str, name: &str, on: bool) {
        let key = format!("{category}/{name}");
        let mut cfg = self.config();
        let had = cfg.ssd_models.contains(&key);
        if on && !had {
            cfg.ssd_models.push(key.clone());
        } else if !on && had {
            cfg.ssd_models.retain(|k| *k != key);
        }
        if had != on {
            self.set_config(cfg);
        }
        if on {
            self.copy_to_ssd(category.to_string(), name.to_string());
            return;
        }
        self.ssd_drop(category, name);
    }

    /// 停掉这个模型排队 / 进行中的复制，删掉 SSD 上的副本（不改设置里的选择）
    fn ssd_drop(&self, category: &str, name: &str) {
        let active: Vec<u64> = self
            .state()
            .downloads
            .iter()
            .filter(|d| d.to_ssd && d.active() && d.category == category && d.name == name)
            .map(|d| d.id)
            .collect();
        for id in active {
            self.cancel_download(id);
        }
        self.edit(|s| {
            if let Some(m) = s.models.iter_mut().find(|m| m.category == category && m.name == name) {
                m.ssd = false;
            }
        });
        if let Some(ssh) = self.ssh() {
            let dir = format!("{SSD_ROOT}/models/{category}");
            let base = name.rsplit('/').next().unwrap_or(name);
            let sub = name.rsplit_once('/').map(|x| format!("/{}", x.0)).unwrap_or_default();
            let files = [format!("{dir}/{name}"), format!("{dir}{sub}/.{base}.part")];
            std::thread::spawn(move || {
                // 等 pkill 先生效，避免删完又被写出来
                std::thread::sleep(Duration::from_secs(2));
                let _ = ssh.run(&format!("rm -f -- {} {}", sh_quote(&files[0]), sh_quote(&files[1])), None, Duration::from_secs(30));
            });
        }
    }

    /// 选中但还不在 SSD 上的模型全部排队复制（开机后自动调用）
    pub fn ssd_sync(&self) {
        let Some(ssh) = self.ssh() else { return };
        let e = self.clone();
        std::thread::spawn(move || {
            let have = match ssh.run(SSD_LIST, None, Duration::from_secs(60)) {
                Ok(out) => parse_ssd_list(&out),
                Err(err) => {
                    e.notify(format!("读取 SSD 上的模型失败：{err}"), true);
                    return;
                }
            };
            for key in e.config().ssd_models {
                if have.contains(&key) {
                    continue;
                }
                if let Some((cat, name)) = key.split_once('/') {
                    e.copy_to_ssd(cat.to_string(), name.to_string());
                }
            }
        });
    }

    // ------------------------------------------------------------ SSD 空间和方案

    /// 一个模型的大小：先看这次读到的模型列表，再看本机记住的
    pub fn size_of(&self, key: &str) -> Option<u64> {
        let s = self.state();
        s.models.iter().find(|m| !m.name.is_empty() && m.key() == key).map(|m| m.size).or_else(|| s.known_sizes.get(key).copied())
    }

    /// 能拿来放模型的 SSD 空间：开着时 = 剩余 + 已复制的 + 正在复制已写下的；关着时用这种 GPU 上次量的
    pub fn ssd_room_now(&self) -> Option<u64> {
        let cfg = self.config();
        let s = self.state();
        if s.phase() == Phase::Running && s.disk.1 > 0 && s.models.iter().any(|m| !m.name.is_empty()) {
            let on: u64 = s.models.iter().filter(|m| m.ssd).map(|m| m.size).sum();
            let partial: u64 = s.downloads.iter().filter(|d| d.to_ssd && d.active()).map(|d| d.done).sum();
            return Some(s.disk.1.saturating_sub(s.disk.0) + on + partial);
        }
        let gpu = if s.hardware.is_empty() { cfg.gpu.clone() } else { s.hardware.clone() };
        cfg.ssd_room.get(&gpu).or_else(|| cfg.ssd_room.get(&cfg.gpu)).copied()
    }

    pub fn budget(&self, keys: &[String]) -> Budget {
        let mut b = Budget { room: self.ssd_room_now(), ..Default::default() };
        for k in keys {
            match self.size_of(k) {
                Some(n) => b.bytes += n,
                None => b.unknown += 1,
            }
        }
        b
    }

    /// 把一组模型存成方案（同名覆盖）
    pub fn profile_save(&self, name: &str, keys: Vec<String>) -> anyhow::Result<()> {
        if !crate::config::valid_profile_name(name) {
            anyhow::bail!("方案名不能为空、不能超过 40 个字，也不能有 = | 换行");
        }
        if keys.is_empty() {
            anyhow::bail!("方案里没有模型");
        }
        let n = name.trim().to_string();
        self.update_config(|c| {
            c.ssd_profiles.insert(n, keys);
        });
        Ok(())
    }

    pub fn profile_delete(&self, name: &str) -> bool {
        let had = self.config().ssd_profiles.contains_key(name);
        if had {
            self.update_config(|c| {
                c.ssd_profiles.remove(name);
            });
        }
        had
    }

    /// 切换到一个方案：SSD 上只留方案里的模型（别的删掉腾地方），缺的开始复制。
    /// 开着时空间不够直接报错；关着时只换选择，空间按上次量的估算，不够也照换但给提示。阻塞
    pub fn profile_use(&self, name: &str) -> anyhow::Result<String> {
        let cfg = self.config();
        let keys = cfg.ssd_profiles.get(name).cloned().ok_or_else(|| anyhow::anyhow!("没有叫「{name}」的方案"))?;
        let running = self.state().phase() == Phase::Running && self.ssh().is_some();
        if running {
            self.ensure_models()?;
        }
        let b = self.budget(&keys);
        let mut warn = String::new();
        if !b.fits() {
            let m = format!(
                "方案「{name}」要 {}，这台 VM 的 SSD 只能放约 {}",
                fmt_bytes(b.bytes),
                fmt_bytes(b.room.unwrap_or(0).saturating_sub(SSD_RESERVE))
            );
            if running {
                anyhow::bail!(m);
            }
            warn = format!("；注意：{m}");
        }
        let want: HashSet<&String> = keys.iter().collect();
        // 不在方案里的：选择里的、以及实际在 SSD 上的，都去掉
        let mut drop: Vec<String> = cfg.ssd_models.iter().filter(|k| !want.contains(k)).cloned().collect();
        let on_ssd: Vec<String> = self.state().models.iter().filter(|m| m.ssd).map(|m| m.key()).collect();
        let mut removed = 0;
        for k in on_ssd.iter().filter(|k| !want.contains(k)) {
            removed += 1;
            if !drop.contains(k) {
                drop.push(k.clone());
            }
        }
        self.update_config(|c| c.ssd_models = keys.clone());
        let mut queued = 0;
        let mut bytes = 0;
        if running {
            for k in &drop {
                if let Some((c, n)) = k.split_once('/') {
                    self.ssd_drop(c, n);
                }
            }
            self.edit(|s| {
                for m in s.models.iter_mut() {
                    if m.ssd && !want.contains(&m.key()) {
                        m.ssd = false;
                    }
                }
            });
            for k in &keys {
                if on_ssd.contains(k) {
                    continue;
                }
                if let Some((c, n)) = k.split_once('/') {
                    self.copy_to_ssd(c.to_string(), n.to_string());
                    queued += 1;
                    bytes += self.size_of(k).unwrap_or(0);
                }
            }
        }
        Ok(if running {
            format!("已切换到「{name}」：复制 {queued} 个（{}），从 SSD 删掉 {removed} 个", fmt_bytes(bytes))
        } else {
            let when = if cfg.ssd_auto { "开机后自动复制" } else { "开机后点「传输未完成的」复制（开机自动传输关着）" };
            format!("已切换到「{name}」（{} 个模型，{}），{when}{warn}", keys.len(), fmt_bytes(b.bytes))
        })
    }

    /// 界面用：后台切换方案，结果用通知显示
    pub fn profile_use_bg(&self, name: String) {
        let e = self.clone();
        std::thread::spawn(move || match e.profile_use(&name) {
            Ok(m) => e.notify(m, false),
            Err(err) => e.notify(err.to_string(), true),
        });
    }

    /// ComfyUI 开始跑的工作流里，有模型不在 SSD 上：自动复制过去（这次照旧从 Drive 读，下次就快了）
    fn maybe_warm(&self, queued: Vec<(String, String)>) {
        if queued.is_empty() || self.warm_busy.load(Ordering::SeqCst) {
            return;
        }
        let cfg = self.config();
        if !cfg.ssd_learn || !cfg.ssd_enabled() {
            return;
        }
        let names: Vec<String> = {
            let mut seen = self.warmed.lock().unwrap();
            let fresh: HashSet<String> = queued.iter().map(|q| q.0.clone()).filter(|id| !seen.contains(id)).collect();
            if fresh.is_empty() {
                return;
            }
            seen.extend(fresh.iter().cloned());
            queued.into_iter().filter(|q| fresh.contains(&q.0)).map(|q| q.1).collect()
        };
        self.warm_busy.store(true, Ordering::SeqCst);
        let e = self.clone();
        std::thread::spawn(move || {
            let refs: Vec<workflow::ModelRef> = names.into_iter().map(|n| workflow::ModelRef { name: n, ..Default::default() }).collect();
            if e.ensure_models().is_ok() {
                let plan = workflow::plan(&refs, &e.state().models, &e.config().ssd_models);
                let n = plan.to_copy().count();
                if n > 0 {
                    match e.apply_plan(&plan) {
                        Ok(_) => e.notify(format!("这个工作流有 {n} 个模型不在 SSD 上，开始复制（{}），下次加载就快了", fmt_bytes(plan.copy_bytes())), false),
                        Err(err) => e.notify(format!("这个工作流的 {n} 个模型没有自动复制到 SSD：{err}"), true),
                    }
                }
            }
            e.warm_busy.store(false, Ordering::SeqCst);
        });
    }

    // ------------------------------------------------------------ 从工作流导入 SSD

    /// 读出 ComfyUI 里保存的工作流列表（接了 Drive 就是 Drive 上的 workflows/）
    pub fn load_workflows(&self) {
        let e = self.clone();
        std::thread::spawn(move || {
            let _ = e.workflows_now();
        });
    }

    /// 同步读工作流列表（同时更新 State::workflows）
    pub fn workflows_now(&self) -> Result<Vec<(String, f64)>, String> {
        let r = match self.ssh() {
            Some(ssh) => list_workflows(&ssh, &self.config().workflows_dir()),
            None => Err("没有连接 VM".into()),
        };
        self.edit(|s| s.workflows = Some(r.clone()));
        r
    }

    /// 读 VM 上保存的一个工作流（相对 workflows 目录）
    pub fn read_workflow(&self, rel: &str) -> anyhow::Result<String> {
        let ssh = self.ssh().ok_or_else(|| anyhow::anyhow!("没有连接 VM"))?;
        if rel.split('/').any(|x| x == "..") {
            anyhow::bail!("工作流名字不对：{rel}");
        }
        let path = format!("{}/{}", self.config().workflows_dir(), rel);
        ssh.run(&format!("cat -- {}", sh_quote(&path)), None, Duration::from_secs(60))
    }

    /// 模型列表没读过就读一遍（阻塞，后台线程里用）
    pub fn ensure_models(&self) -> anyhow::Result<()> {
        if self.state().models.is_empty() {
            self.load_models();
            std::thread::sleep(Duration::from_millis(200));
            let t = Instant::now();
            while self.state().models_loading && t.elapsed() < Duration::from_secs(150) {
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        match self.state().models_error.clone() {
            Some(e) => anyhow::bail!("读取模型列表失败：{e}"),
            None => Ok(()),
        }
    }

    /// 分析工作流用到的模型，和 Drive 上的对上（阻塞）
    pub fn plan_workflow(&self, text: &str) -> anyhow::Result<Plan> {
        let wf: serde_json::Value = serde_json::from_str(text).map_err(|e| anyhow::anyhow!("不是合法的 JSON 工作流：{e}"))?;
        let refs = workflow::refs(&wf);
        if refs.is_empty() {
            anyhow::bail!("这个工作流里没有找到模型文件");
        }
        self.ensure_models()?;
        let selected = self.config().ssd_models;
        Ok(workflow::plan(&refs, &self.state().models, &selected))
    }

    /// 界面用：在后台分析，结果放进 State::wf_plan。source 是界面上显示的名字；
    /// text 为 None 时从 VM 的 workflows 目录读 source
    pub fn preview_workflow(&self, source: String, text: Option<String>) {
        self.edit(|s| {
            s.wf_plan = None;
            s.wf_busy = true;
        });
        let e = self.clone();
        std::thread::spawn(move || {
            let r = match text {
                Some(t) => Ok(t),
                None => e.read_workflow(&source),
            }
            .and_then(|t| e.plan_workflow(&t))
            .map_err(|err| err.to_string());
            e.edit(|s| {
                s.wf_busy = false;
                s.wf_plan = Some((source, r));
            });
        });
    }

    /// 把计划里还不在 SSD 上的模型全部勾选并开始复制。空间不够时报错，什么也不做。
    /// 返回新开始复制的任务编号
    pub fn apply_plan(&self, plan: &Plan) -> anyhow::Result<Vec<u64>> {
        let (busy, free) = {
            let s = self.state();
            let busy: HashSet<String> = s.downloads.iter().filter(|d| d.to_ssd && d.active()).map(|d| format!("{}/{}", d.category, d.name)).collect();
            (busy, s.disk.1.saturating_sub(s.disk.0))
        };
        let todo: Vec<&(String, u64, bool, bool)> = plan.to_copy().filter(|f| !busy.contains(&f.0)).collect();
        let need: u64 = todo.iter().map(|f| f.1).sum();
        let pending: u64 = self.state().downloads.iter().filter(|d| d.to_ssd && d.active()).map(|d| d.total.saturating_sub(d.done)).sum();
        if free > 0 && need + pending + (3 << 30) > free {
            anyhow::bail!("本地 SSD 空间不够：要复制 {}（加上正在复制的 {}），只剩 {}", fmt_bytes(need), fmt_bytes(pending), fmt_bytes(free));
        }
        for (key, ..) in &todo {
            if let Some((cat, name)) = key.split_once('/') {
                self.ssd_select(cat, name, true);
            }
        }
        let keys: HashSet<&str> = todo.iter().map(|f| f.0.as_str()).collect();
        Ok(self
            .state()
            .downloads
            .iter()
            .filter(|d| d.to_ssd && d.active() && keys.contains(format!("{}/{}", d.category, d.name).as_str()))
            .map(|d| d.id)
            .collect())
    }

    fn copy_to_ssd(&self, category: String, name: String) {
        let Some(ssh) = self.ssh() else { return };
        let busy = self.state().downloads.iter().any(|d| d.to_ssd && d.active() && d.category == category && d.name == name);
        if busy {
            return;
        }
        let src = format!("{}/{}/{}", self.config().models_root(), category, name);
        let dst = format!("{SSD_ROOT}/models/{category}/{name}");
        let id = self.seq.fetch_add(1, Ordering::SeqCst);
        let cancel = Arc::new(AtomicBool::new(false));
        let size = self.state().models.iter().find(|m| m.category == category && m.name == name).map(|m| m.size).unwrap_or(0);
        self.edit(|s| {
            s.downloads.insert(
                0,
                Download {
                    id,
                    url: src.clone(),
                    category: category.clone(),
                    name: name.clone(),
                    done: 0,
                    total: size,
                    speed: 0.0,
                    status: DlStatus::Queued,
                    to_ssd: true,
                    cancel: cancel.clone(),
                },
            )
        });
        let e = self.clone();
        std::thread::spawn(move || {
            // 等一个并发名额
            {
                let (n, cv) = &*e.ssd_slots;
                let mut free = n.lock().unwrap();
                while *free == 0 {
                    free = cv.wait(free).unwrap();
                }
                *free -= 1;
            }
            let _slot = SlotGuard(e.ssd_slots.clone());
            if cancel.load(Ordering::SeqCst) {
                return;
            }
            let script = format!(
                "cat > /content/.cumulus/cp.py <<'CUMULUS_EOF'\n{CP_PY}\nCUMULUS_EOF\nexec python3 /content/.cumulus/cp.py {} {}\n",
                sh_quote(&src),
                sh_quote(&dst)
            );
            if e.run_task(id, &ssh, script, &cancel) {
                e.edit(|s| {
                    if let Some(m) = s.models.iter_mut().find(|m| m.category == category && m.name == name) {
                        m.ssd = true;
                    }
                });
                e.notify(format!("{name} 已复制到本地 SSD"), false);
            }
        });
    }
}

/// 用完（包括取消、失败）归还 SSD 复制名额
struct SlotGuard(Arc<(Mutex<usize>, Condvar)>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let (n, cv) = &*self.0;
        *n.lock().unwrap() += 1;
        cv.notify_one();
    }
}

/// pkill -f 的参数是正则；模型名里的 ( ) + [ 等要转义
/// 用在本机文件夹名里：去掉路径分隔符等
fn safe_name(s: &str) -> String {
    let t: String = s.chars().map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' }).take(40).collect();
    if t.is_empty() { "job".into() } else { t }
}

fn regex_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if "\\.^$|?*+()[]{}".contains(c) {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

fn list_workflows(ssh: &Ssh, dir: &str) -> Result<Vec<(String, f64)>, String> {
    let cmd = format!("cd {} 2>/dev/null && find . -type f -name '*.json' ! -name '.*' -printf '%T@\\t%P\\n'; true", sh_quote(dir));
    let out = ssh.run(&cmd, None, Duration::from_secs(60)).map_err(|e| e.to_string())?;
    let mut list: Vec<(String, f64)> = out
        .lines()
        .filter_map(|l| {
            let (t, p) = l.split_once('\t')?;
            Some((p.to_string(), t.parse().unwrap_or(0.0)))
        })
        .collect();
    list.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    Ok(list)
}

/// 列出 SSD 上已经复制好的模型：每行 "s 类别/文件名"
const SSD_LIST: &str = "cd /content/cumulus_ssd/models 2>/dev/null && find . -mindepth 2 -maxdepth 3 -type f ! -name '.*' -printf 's %P\\n' 2>/dev/null; true";

fn parse_ssd_list(out: &str) -> HashSet<String> {
    out.lines().filter_map(|l| l.strip_prefix("s ")).map(|x| x.trim_end().to_string()).collect()
}

/// 开机时刻 → 本机出图子文件夹名，如 2026-11-23_1605
fn session_folder(since: f64) -> String {
    let t = if since > 0.0 { since as i64 } else { now_secs() as i64 };
    let out = std::process::Command::new("/bin/date")
        .args(["-r", &t.to_string(), "+%Y-%m-%d_%H%M"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if out.is_empty() { format!("session-{t}") } else { out }
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<Output>, depth: usize) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for ent in rd.flatten() {
        let p = ent.path();
        let name = ent.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let Ok(md) = ent.metadata() else { continue };
        if md.is_dir() {
            walk(root, &p, out, depth + 1);
        } else if is_media(&name) {
            out.push(Output {
                rel: p.strip_prefix(root).unwrap_or(&p).to_string_lossy().into_owned(),
                size: md.len(),
                local: p.clone(),
                at: md.modified().unwrap_or(UNIX_EPOCH),
            });
        }
    }
}

pub fn is_media(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp", ".gif", ".mp4", ".webm", ".mov", ".mkv", ".wav", ".mp3", ".flac", ".glb", ".obj"].iter().any(|e| n.ends_with(e))
}

pub fn is_image(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp"].iter().any(|e| n.ends_with(e))
}

#[derive(Default, Debug)]
pub struct Poll {
    pub gpu: Option<Gpu>,
    pub mem: (u64, u64),
    pub disk: (u64, u64),
    pub comfy_up: bool,
    pub queue: (u32, u32),
    pub log: Vec<String>,
    /// 排队 / 运行中的任务用到的模型：(prompt_id, 文件名)
    pub queued: Vec<(String, String)>,
    pub jobs: Vec<Job>,
}

pub fn parse_poll(out: &str) -> Poll {
    let mut p = Poll::default();
    let two = |s: &str| -> (u64, u64) {
        let mut it = s.split('\t');
        (it.next().and_then(|v| v.trim().parse().ok()).unwrap_or(0), it.next().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
    };
    for l in out.lines() {
        if let Some(g) = l.strip_prefix("gpu ") {
            let f: Vec<&str> = g.split('\t').collect();
            let n = |i: usize| f.get(i).and_then(|v| v.trim().parse::<f32>().ok()).unwrap_or(0.0);
            p.gpu = Some(Gpu { util: n(0), mem_used: n(1), mem_total: n(2), temp: n(3), power: n(4), name: f.get(5).map(|s| s.trim().to_string()).unwrap_or_default() });
        } else if let Some(m) = l.strip_prefix("mem ") {
            p.mem = two(m);
        } else if let Some(d) = l.strip_prefix("disk ") {
            p.disk = two(d);
        } else if let Some(c) = l.strip_prefix("comfy ") {
            p.comfy_up = c.trim() == "up";
        } else if let Some(q) = l.strip_prefix("queue ") {
            let (a, b) = two(q);
            p.queue = (a as u32, b as u32);
        } else if let Some(x) = l.strip_prefix("qmodel ") {
            if let Some((id, n)) = x.split_once('\t') {
                p.queued.push((id.to_string(), n.to_string()));
            }
        } else if let Some(x) = l.strip_prefix("job ") {
            if let Some(j) = serde_json::from_str(x).ok().as_ref().and_then(Job::from_json) {
                p.jobs.push(j);
            }
        } else if let Some(x) = l.strip_prefix("log ") {
            p.log.push(x.to_string());
        } else if l == "log" {
            p.log.push(String::new());
        }
    }
    p
}

pub fn fmt_speed(bps: f64) -> String {
    format!("{}/s", fmt_bytes(bps.max(0.0) as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_parse() {
        let p = parse_poll("gpu 37\t1200\t23034\t51\t72.5\tNVIDIA L4\nmem 100\t200\ndisk 5\t10\ncomfy up\nqueue 1\t2\nlog hello\n");
        assert_eq!(p.gpu.as_ref().unwrap().util, 37.0);
        assert_eq!(p.gpu.as_ref().unwrap().name, "NVIDIA L4");
        assert_eq!(p.mem, (100, 200));
        assert!(p.comfy_up);
        assert_eq!(p.queue, (1, 2));
        assert_eq!(p.log, vec!["hello"]);
        assert_eq!(parse_poll("qmodel abc\tloras/x y.safetensors\n").queued, vec![("abc".to_string(), "loras/x y.safetensors".to_string())]);
        assert!(!parse_poll("comfy down\n").comfy_up);
    }

    #[test]
    fn escape() {
        assert_eq!(regex_escape("cp.py /a/b (1)+x.safetensors"), "cp\\.py /a/b \\(1\\)\\+x\\.safetensors");
        assert!(parse_ssd_list("s vae/ae.safetensors\nother\ns loras/x y.safetensors\n").contains("loras/x y.safetensors"));
    }

    #[test]
    fn media() {
        assert!(is_media("a/ComfyUI_00001_.PNG"));
        assert!(!is_media("x.json"));
        assert!(is_image("x.webp") && !is_image("x.mp4"));
    }
}
