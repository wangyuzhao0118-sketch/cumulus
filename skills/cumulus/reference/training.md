# 训练、微调、跑脚本（不用 ComfyUI）

## 整体思路

1. `cumulus up --no-comfy` 开一台只挂 Drive 的 GPU 机器，十几秒就好。
2. 准备代码和数据：
   - 代码用 `push` 从本机传上去。
   - 数据最好事先放在 Drive，再用 `fetch` 复制到 VM 本地盘。
3. 用 `job start` 在后台跑：先装依赖，再训练。
4. 结果存到 Drive（`drive:` 路径），或者用 `--pull` 拉回本机。
5. 跑完关机：加 `--down-after` 自动关，或者手动 `cumulus down`。

开始之前先跟用户确认三件事：
- 用哪块 GPU。用户没说就用设置里的。
- 大概要跑多久、会花多少 CU：`status` 里的 `cu.rate_per_hour` 乘以小时数。
- 跑完要不要自动关机。

## 环境

- VM 预装了 Python 3、PyTorch、CUDA 和常用库（numpy、pandas、transformers 等）。**不要重装 torch**，除非项目明确要特定版本：重装又慢，还可能和 CUDA 对不上。可以先看一眼现有版本：
  ```bash
  cumulus exec 'python -c "import torch;print(torch.__version__, torch.cuda.is_available())"; nvidia-smi --query-gpu=name,memory.total --format=csv'
  ```
- 每次开机都是全新的机器，依赖要重新装。装依赖可能要好几分钟，也用 `job`：
  ```bash
  cumulus job start --name setup --cwd proj -- pip install -q -r requirements.txt
  cumulus job wait <编号>          # 退出码非 0 就看 job logs <编号> -n 50
  ```
- 在 VM 上直接从 Hugging Face、pip、GitHub 下载都很快（走的是 Google 的网络）。比先下到本机再 `push` 上去快得多。

## 数据

- **在 Drive 上的数据**：`cumulus fetch drive:datasets/xxx` 会复制到 `/content/data/xxx`，第二个参数可以换目标目录。训练时读本地盘，比直接读 `/content/drive/...` 快得多。
  - 大文件走多连接下载，小文件并行复制。
  - 中断后再运行一次会接着复制，已经复制好的跳过。
  - 复制前会检查本地盘空间，不够就直接报错。
- **小文件特别多的数据集**（几万张图）：在 Drive 上存成一个 zip 或 tar 最快。`fetch` 之后在 VM 上解压：`cumulus exec 'cd /content/data && unzip -q xxx.zip'`。
- **在本机的数据**：`cumulus push ./data .` 传到 `/content/data`。这条路只有几到十几 MB/s，几 GB 以上的数据请用户先放进 Drive。
- VM 本地盘大小看 `status` 里的 `disk.total`；`cumulus exec 'df -h /content'` 也可以。

## 跑训练

```bash
cumulus job start --name train --cwd proj --pull proj/outputs --down-after -- \
  'python train.py --data /content/data/cats --out /content/proj/outputs --epochs 10'
```

- 用 `--cwd` 指定工作目录。相对路径都相对 `/content`，目录必须已经存在。
- 环境变量直接写在命令里：`-- 'WANDB_MODE=offline python train.py'`。
- 日志里看不到实时输出时，多半是程序自己缓冲了。Python 已经默认不缓冲（`PYTHONUNBUFFERED=1`），其他程序就自己处理。
- 可以同时起多个任务，比如训练和 TensorBoard 各一个。

## 看进度

- **`cumulus job list`**：每个任务的状态、跑了多久、日志最后一行。进度条的最后一帧也会显示在这里。
- **`cumulus job logs <编号> -n 50`**：看最近的日志。`-f` 会一直跟到任务结束，可能好几个小时，**AI 不要用 `-f`**。改用 `-n` 隔一阵看一次，或者用 `job wait <编号> --timeout 600` 等一段再看。
- **`cumulus status --json`**：`gpu.util`、`gpu.mem_used_mb` 看 GPU 用满了没有；`mem` 看内存。
- **TensorBoard**：
  ```bash
  cumulus job start --name tb -- tensorboard --logdir /content/proj/outputs --port 6006
  cumulus forward 6006                 # 返回 http://127.0.0.1:6006，交给用户打开
  ```
  TensorBoard 这个任务会一直在跑，**有它在 VM 就不会闲置关机，训练任务的 `--down-after` 也会一直等它**。用完要 `job kill <编号>`，再 `forward --rm 6006`。

## 结果别丢

VM 一关（手动关、自动关、被 Colab 回收），`/content` 下除 Drive 以外的东西就全没了。至少要做到下面一条：

- 让程序把 checkpoint、日志直接写到 Drive：`--out /content/drive/MyDrive/experiments/run1`。这是最稳的，VM 被回收也不会丢。
- 用 `--pull <VM路径>`：任务结束时自动拉回本机的 `<output_dir>/jobs/<编号>-<名字>/`。程序出错退出时也会拉回。
- 跑完后手动拉回：`cumulus pull proj/outputs ~/Desktop` 得到 `~/Desktop/outputs`。或者存进 Drive：`cumulus push` 只能从本机传，所以 VM 到 Drive 要用 `exec 'cp -r /content/proj/outputs /content/drive/MyDrive/experiments/'`。

注意：
- 写进 Drive 的文件是后台慢慢上传到云端的。用 `cumulus down` 关机时，会先等 Drive 传完再释放 VM。**不要用其他方式直接释放 VM。**
- 训练要跑很久时，让程序定期存 checkpoint 到 Drive，并且支持从 checkpoint 续训。Colab 可能在任何时候回收 VM。

## 时长和自动关机

- 后台任务在跑时，**不会**因为闲置自动关机。
- 但下面两个设置照样生效，跑长任务前用 `cumulus config` 看一下：
  - `max_hours`：开机超过这个小时数就关机。
  - `min_cu`：CU 余额低于这个值就关机。
- 预计会超过 `max_hours` 时，跟用户确认后再 `config set max_hours <小时>`，`0` 表示不限。
- `--down-after` 需要 Cumulus 进程在运行，Mac 不能睡着太久。所以长训练还是要把结果写进 Drive，不能只靠 `--pull`。

## 出问题

| 情况 | 处理 |
|---|---|
| `state` 是 `done`，`exit` 不为 0 | `job logs <编号> -n 80` 看报错，改代码后重新 `push` 再跑 |
| `state` 是 `lost` | 进程被系统杀了，一般是内存（RAM）爆了。看 `status` 的 `mem`，减小数据加载的 worker 数或 batch |
| `CUDA out of memory` | 显存不够：减小 batch size，开混合精度、梯度累积；或者问用户换大显存的 GPU |
| 想停掉 | `job kill <编号>`：先 SIGTERM 整个进程组，10 秒后还在就 SIGKILL。停掉后不会触发 `--pull` 和 `--down-after` |
| 改了代码想重跑 | 本机改好后 `push ./proj .` 覆盖上去，再 `job start` |
