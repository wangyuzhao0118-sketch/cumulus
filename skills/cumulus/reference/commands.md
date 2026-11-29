# 命令参考

所有命令都可以加 `--json`。成功时 stdout 是一个 JSON 对象，失败时是 `{"ok": false, "error": "..."}`，退出码 1。`cumulus help` 打印同样的命令列表。

## 开关机和状态

| 命令 | 说明 |
|---|---|
| `status` | 当前状态（字段见下） |
| `up [--gpu L4] [--no-comfy] [--no-wait]` | 开机。默认装好并启动 ComfyUI，等到就绪；`--no-comfy` 只开 VM、挂 Drive。已经开着时直接返回 `{"started": false}` |
| `down [--no-wait]` | 关机：先同步出图、等 Drive 写完，再释放 VM |
| `drive-continue` | 用户在浏览器里授权 Drive 之后，通知继续挂载 |
| `extend` | 重新计算闲置时间，推迟自动关机。返回 `idle_left_s` |
| `logs [-n 50] [-f] [--comfy]` | Cumulus 的运行日志；`--comfy` 看 ComfyUI 自己的日志 |
| `config` / `config get <键>` / `config set <键> <值>` | 查看或修改设置 |
| `exec <命令...>` | 在 VM 上以 root 执行 shell 命令。stdin、stdout 直通，退出码原样返回。适合几分钟内能结束的命令 |
| `comfy start` | 在 `--no-comfy` 开的 VM 上安装并启动 ComfyUI |

### `status --json` 字段

| 字段 | 含义 |
|---|---|
| `phase` | `off` `checking` `creating` `connecting` `mounting` `booting` `running` `stopping` `failed` |
| `phase_label`、`step`、`error` | 中文说明、当前步骤、失败原因（`phase=failed` 时） |
| `billing` | 是否正在计费（VM 开着就是 true） |
| `hardware`、`gpu_setting` | 实际分到的机器、设置里的 GPU |
| `gpu` | `name` `util`（%）`mem_used_mb` `mem_total_mb` `temp_c` `power_w`，没开机时为 null |
| `mem`、`disk` | `{used, total}`，单位字节 |
| `cu` | `balance` 余额，`rate_per_hour` 每小时消耗 |
| `account` | 开机用的账号 `{id, name, email}` |
| `drive` | `enabled` 是否挂 Drive，`mounted` 是否已挂好，`root` 模型和出图在 Drive 上的根目录，`auth_url` 等用户授权时的地址 |
| `comfy_mode`、`comfy_booting`、`comfy_up`、`comfy_url` | 这台 VM 装没装 ComfyUI、正在装、正在运行、本机访问地址（没有 ComfyUI 时为 null） |
| `jobs` | 后台任务列表（字段同 `job list`） |
| `forwards` | 端口转发 `[{local, remote, url}]` |
| `uptime_s`、`idle_shutdown_in_s`、`max_shutdown_in_s` | 开机多久了、几秒后闲置关机、几秒后到最长开机时间 |
| `auto_stopped` | 上次是不是被自动关机的（原因字符串） |
| `output_dir` | 本机出图目录；`job --pull` 的结果在它下面的 `jobs/` |
| `queue` | ComfyUI 队列 `{running, pending}` |
| `tasks_active` | 正在进行的下载 / 复制任务数 |

### 常用设置（`config set`）

| 键 | 含义 |
|---|---|
| `gpu` | 默认 GPU：`T4` `L4` `A100` `H100` `G4` `CPU` |
| `comfy` | 开机时装不装 ComfyUI（`1` / `0`） |
| `mount_drive` | 开机时挂不挂 Drive |
| `drive_root` | Drive 上放 models / output / workflows 的目录 |
| `idle_min` | 闲置多少分钟自动关机 |
| `max_hours` | 最长开机小时数，`0` 表示不限 |
| `min_cu` | CU 余额低于多少就关机 |
| `output_local` | 本机出图目录 |
| `output_to_drive` | ComfyUI 出图存不存 Drive |
| `hf_token`、`civitai_token` | 下载用的令牌（不会被 `config` 显示出来） |
| `ssd_learn` | ComfyUI 运行时自动把用到的模型复制到 SSD |

改 `gpu`、`comfy`、`mount_drive` 之类开机参数，下次开机才生效。

## 文件

路径写法：`drive:<路径>` 是 Drive 的 `MyDrive/<路径>`；VM 上不以 `/` 开头的路径相对 `/content`。

| 命令 | 说明 | `--json` 返回 |
|---|---|---|
| `ls [VM路径]` | 列目录，默认 `/content` | `{path, items: [{name, dir, size, mtime}]}` |
| `push <本机路径>... <VM目录>` | 上传文件或文件夹，放进 VM 目录下（保留名字） | `{dest, bytes, files, drive}` |
| `pull <VM路径>... [本机目录]` | 下载到本机目录下（保留名字），默认当前目录 | `{local: [本机路径...], bytes}` |
| `fetch <drive:路径>... [VM目录]` | Drive → VM 本地盘，默认 `/content/data`；中断后重跑会接着复制 | `{dest, paths}` |

- `push` / `pull` 走 ssh 通道，大约 5–15 MB/s。几 GB 以上的数据放 Drive，用 `fetch`。
- 往 `drive:` 写的东西，Drive 在后台上传，`down` 时会等它传完。

## 后台任务

| 命令 | 说明 |
|---|---|
| `job start [--name 名字] [--cwd VM目录] [--pull VM路径] [--down-after] -- <命令...>` | 在 VM 后台跑。`--json` 返回任务对象，里面有 `id` |
| `job list` | 所有任务，返回 `{jobs: [...]}` |
| `job logs <编号> [-n 100] [-f]` | 最后几行日志；`-f` 一直跟到任务结束 |
| `job wait <编号> [--timeout 秒]` | 等任务结束。退出码就是任务的退出码；被停掉或丢失时退出码 1；超时报错 |
| `job kill <编号>` | 停掉整个进程组 |

任务对象的字段：

| 字段 | 含义 |
|---|---|
| `id`、`name`、`cmd` | 编号、名字、命令 |
| `state` | `running` `done` `killed` `lost` |
| `exit` | 退出码（`done` 时才有） |
| `started`、`ended` | Unix 时间戳（秒） |
| `last` | 日志最后一行（进度条取最后一帧） |
| `log_size` | 日志大小，单位字节 |
| `down_after`、`pull` | 还没处理的「跑完关机」「跑完拉回」；处理过就变成 false / null |

## 端口转发

| 命令 | 说明 |
|---|---|
| `forward <VM端口> [本机端口]` | 把 VM 的 `127.0.0.1:<端口>` 转发到本机，返回 `{local, remote, url}`；本机端口默认尽量和 VM 端口一样 |
| `forward` | 列出所有转发 |
| `forward --rm <VM端口>` | 取消转发 |

VM 重连后，转发会自动恢复；关机后全部清掉。

## 账号

| 命令 | 说明 |
|---|---|
| `account [--refresh]` | 返回 `{accounts: [{id, name, email, balance, rate, checked, error, active}], active, total_balance}` |
| `account use <名字>` | 换开机用的账号（要先关机） |
| `account add <名字>` / `account login <名字>` | 打印 Google 登录地址（交给用户） |
| `account code <授权码>` | 提交用户给的授权码 |
| `account cancel` | 取消正在进行的登录 |
| `account rename <名字> <新名字>` | 改名 |
| `account rm <名字> --yes` | 删除账号（先问用户） |

## ComfyUI、模型、SSD

| 命令 | 说明 |
|---|---|
| `run <workflow.json\|-> [--timeout 1800] [--no-wait] [--no-ssd]` | 提交 API 格式的工作流并等结果。返回 `{prompt_id, seconds, outputs: [{filename, subfolder, local, view_url}]}` |
| `interrupt` | 中断正在跑的工作流 |
| `outputs [-n 20]` | 本机最近同步回来的出图 |
| `workflows` | ComfyUI 里保存的工作流 |
| `models [--refresh]` | Drive 上的模型 `{root, categories, models: [{key, category, name, size, on_ssd, ssd_selected}]}` |
| `download <类别> <地址> [--name 文件名] [--no-wait]` | 在 VM 上下载模型到 Drive |
| `tasks` / `cancel <编号>` | 下载 / 复制任务，取消任务 |
| `rm-model <键> --yes` | 从 Drive 删除模型（进回收站，先问用户） |
| `ssd add/rm <键>...`、`ssd from <工作流> [--dry-run]`、`ssd sync`、`ssd list` | 本地 SSD 上放哪些模型 |
| `ssd profile [save <名字> [--from <工作流>] \| use <名字> \| rm <名字>]` | SSD 方案 |

详细用法见 [comfyui.md](comfyui.md)。
