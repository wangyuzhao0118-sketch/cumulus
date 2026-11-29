---
name: cumulus
description: 用 Cumulus 命令行（cumulus）操作 Google Colab 上的 GPU VM。可以跑 ComfyUI 出图、出视频；也可以只把 VM 当 GPU 机器用，做模型训练、微调、跑脚本、处理数据。还能在本机、VM、Google Drive 之间传文件，后台跑长任务（跑完自动拉回结果、自动关机），转发 TensorBoard / Jupyter 等端口，查看各个 Colab 账号的 CU 余额。用户提到 Colab、云端 GPU、在 Colab 上训练 / fine-tune / LoRA、上传或下载 Google Drive 里的数据和模型、用 ComfyUI 或 Flux / SDXL 生成图片或视频，或者想用 GPU 跑一段 Python 时使用。Use for Colab GPU, ComfyUI, model training, Drive file transfer.
---

# Cumulus：Colab 上的 GPU

`cumulus` 是 Cumulus（macOS 应用）自带的命令行。命令都交给正在掌管 VM 的进程去执行：窗口开着时就是窗口里的程序，没开窗口时会自动起一个后台进程。所以命令行和窗口互不冲突，你做的事在界面上会同步显示。

VM 是 Google Colab 分配的一台 Linux 机器（Ubuntu，root，带 GPU，预装 Python 3 / PyTorch / CUDA）。Google Drive 挂在 `/content/drive/MyDrive`。**VM 关机后，除了 Drive 以外的东西全部清空。**

## 第一步：确认能用

```bash
cumulus status --json
```

- 提示找不到命令时，可执行文件在 `/Applications/Cumulus.app/Contents/MacOS/cumulus`。直接用完整路径，或者请用户 `ln -sf` 到 PATH 里。
- `phase` 是 `off` 就是没开机；是 `running` 才能传文件、跑任务。各字段的含义见 [reference/commands.md](reference/commands.md)。

## 约定

- **加 `--json`**：stdout 只有一个 JSON 对象。出错时输出 `{"ok": false, "error": "..."}`，退出码 1。进度和日志都在 stderr，解析时只读 stdout。
- **有些命令会一直等到完成**：`up`、`down`、`run`、`push`、`pull`、`fetch`、`download`、`comfy start`、`ssd add/from/sync`、`ssd profile use`、`job wait`。这些可能要好几分钟，要设足够长的超时（10 分钟起），或者放后台跑。很多命令可以加 `--no-wait`，提交后马上返回。
- **退出码**：`exec` 返回 VM 上那条命令的退出码，`job wait` 返回任务的退出码，可以直接拿来判断成没成功。
- **路径**：
  - `drive:<路径>` 指 Drive「我的云端硬盘」里的路径，对应 VM 上的 `/content/drive/MyDrive/<路径>`。
  - VM 上不以 `/` 开头的路径都相对于 `/content`。
  - `push` / `pull` / `fetch` 的最后一个参数是**放进哪个目录**，源文件夹会带着自己的名字放进去：`pull runs ./out` 会得到 `./out/runs`。

## 必须遵守

1. **开着机就在花 CU（钱）。** 只在真有活要干时才 `cumulus up`。活干完，除非用户说要留着，否则就 `cumulus down`。要查余额和自动关机时间，看 `status` 里的 `cu.balance`、`cu.rate_per_hour`、`idle_shutdown_in_s`。
2. **GPU 由用户决定。** 用户没说就用设置里的那块（`status` 里的 `gpu_setting`）。不要自己换成更贵的 `--gpu A100` 或 `H100`。可选的 GPU：`T4`、`L4`、`A100`、`H100`、`G4`、`CPU`。
3. **授权和登录只能用户自己来。**
   - Drive 授权：首次挂 Drive 时，`up` 会打印授权地址（`status --json` 的 `drive.auth_url` 里也有）。把地址交给用户，等用户说点好了，再运行 `cumulus drive-continue`。
   - 添加账号：`account add` / `account login` 会打印 Google 登录地址。用户登录后拿到授权码，由用户告诉你，你再运行 `cumulus account code <授权码>`。
   - 这两种页面都不要自己去打开或操作。
4. **删除、覆盖之前先问用户。** 包括：
   - `rm-model`（要加 `--yes`）
   - `account rm`
   - `ssd profile use`（会删掉 SSD 上不在方案里的副本）
   - 用 `exec` 跑 `rm`
   - `push` 到 Drive 上已经有同名文件的位置
5. **不要回显令牌。** `config set hf_token …` 设好后，不要把令牌值写进回复里。
6. **不要擅自换账号。** `account use` 要先关机，而且会改成扣另一个账号的 CU。用户没说就别换。
7. **`exec` 以 root 身份执行。** 查看类的命令可以直接跑（`nvidia-smi`、`ls`、`df -h`、`tail`）。会改东西、装东西、删东西的命令，第一次要先告诉用户。

## 用户想做什么 → 用哪个命令

| 用户想要 | 做法 |
|---|---|
| 出图、出视频 | `up`，再 `run workflow_api.json`。流程见 [reference/comfyui.md](reference/comfyui.md) |
| 训练、微调、跑脚本 | `up --no-comfy`、`push` 代码、`fetch` 数据，再 `job start`。流程见 [reference/training.md](reference/training.md) |
| 把本机文件放到 Drive | `push <本机路径> drive:<目录>`（要先开机） |
| 把 Drive 上的东西拉回本机 | `pull drive:<路径> <本机目录>` |
| 看 Drive 或 VM 上有什么 | `ls drive:<路径>`、`ls <VM路径>` |
| 跑一条快命令、查看状态 | `exec '<命令>'`（几分钟内能结束的） |
| 跑长任务（超过几分钟） | `job start -- <命令>`，**不要用 `exec`** |
| 访问 VM 上的网页服务 | `forward <VM端口>`，然后打开返回的 `url` |
| 看余额、换账号 | `account --refresh`、`account use <名字>` |
| 不让它自动关机 | `extend`（只推迟闲置关机），或者 `config set idle_min <分钟>` |

## 三个最常见的流程

**出一张图**（详见 [reference/comfyui.md](reference/comfyui.md)）
```bash
cumulus up                          # 已经开着会直接返回
cumulus run flux_api.json --json    # 返回结果里的 outputs[].local 是同步回本机的图片路径
```

**训练，跑完就关机**（详见 [reference/training.md](reference/training.md)）
```bash
cumulus up --no-comfy
cumulus push ./proj .                                   # 代码 → /content/proj
cumulus fetch drive:datasets/cats                       # 数据 → /content/data/cats
cumulus job start --name setup --cwd proj -- pip install -r requirements.txt
cumulus job wait <编号>                                  # 编号在 job start 的输出里；装依赖也可能很久，同样用 job
cumulus job start --name train --cwd proj --pull proj/runs --down-after -- python train.py --data /content/data/cats
cumulus job logs <编号> -n 30                            # 隔一阵看一眼
```

**只传文件**
```bash
cumulus up --no-comfy               # 传文件要先开机；只传文件 CPU 就够（--gpu CPU，换 GPU 要用户同意）
cumulus push ./photos drive:backup
cumulus down                        # 关机前会先等 Drive 把文件传完
```

## 后台任务（job）要点

- `job start` 起的任务在 VM 后台跑。ssh 断了、命令行退出了、电脑睡眠了都不影响。输出写在 `/content/cumulus_jobs/<编号>/log`。
- 命令写在 `--` 后面。命令里有 `&&`、`|`、`>`、引号或带空格的参数时，把整条命令用单引号包成一个参数：`-- 'python a.py > out.txt && python b.py'`。
- `job list --json` 里每个任务的 `state`：
  - `running`：正在跑
  - `done`：已结束，看 `exit`，0 表示成功
  - `killed`：被 `job kill` 停掉了
  - `lost`：进程没了却没有退出码，多半是内存不够被系统杀了
- `--pull <VM路径>`：任务结束后自动拉回本机的 `<出图目录>/jobs/<编号>-<名字>/`。出图目录就是 `status` 里的 `output_dir`。
- `--down-after`：任务结束并且拉回结果后自动关机。
  - 要等 VM 上**其他任务也都结束**才会拉回并关机。开着 TensorBoard 这类常驻任务时，它会一直等。
  - 拉回失败就不关机，被 `job kill` 停掉的任务也不会触发。
  - 这一步由 Cumulus 进程执行，Mac 要醒着、Cumulus 要在运行。
- 有任务在跑时不会因为闲置自动关机。但「最长开机小时数」（`max_hours`）和「CU 余额下限」（`min_cu`）照样会让 VM 关机。跑长任务前先 `cumulus config` 看一下，需要放宽时跟用户确认。

## 出问题时

| 现象 | 处理 |
|---|---|
| `phase` 是 `failed` | 看 `error` 和 `cumulus logs -n 50`。常见原因是 GPU 没货（换个时间再试，或者问用户换不换 GPU）、余额不够 |
| 提示 Drive 没挂 / 用了 `drive:` 报错 | `status` 里 `drive.mounted` 为 false。等 `up` 完成，或者按规则 3 请用户授权 |
| 授权失效、要求重新登录 | 让用户自己 `cumulus account login <名字>`（规则 3） |
| 任务 `lost` | 多半是内存或显存爆了。看 `job logs <编号> -n 50`，减小 batch size 再跑 |
| `exec` 卡住或被中断 | 长命令改用 `job start` |
| VM 被 Colab 回收、突然关机 | `status` 会显示 `auto_stopped` 或 `off`。本地盘上的东西已经没了，只能从 Drive 上的 checkpoint 续训 |

完整的命令、参数、JSON 字段见 [reference/commands.md](reference/commands.md)。
