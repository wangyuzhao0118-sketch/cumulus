# 用 ComfyUI 出图、出视频

## 工作流必须是 API 格式

ComfyUI 只认 **API 格式**的工作流：每个节点写成 `"<id>": {"class_type": ..., "inputs": {...}}`。界面格式（里面有 `nodes` 和 `links`）会被拒绝，这时请用户在 ComfyUI 里用「工作流 → 导出 (API)」重新导出。

```bash
cumulus status --json              # phase=running 且 comfy_url 不是 null，ComfyUI 就能用
cumulus up                         # 没开机就开机（默认会装好并启动 ComfyUI）
cumulus comfy start                # VM 是用 up --no-comfy 开的（status 里 comfy_mode=false）时，在上面补装 ComfyUI，大约 1 分钟
cumulus run workflow_api.json      # 提交并等它跑完，打印同步回本机的文件路径
```

## 改参数

直接改 JSON 里各节点的 `inputs`，改好存成新文件，或者用 `cumulus run -` 从 stdin 传进去。常改的：

- `CLIPTextEncode` 的 `text`（提示词）
- `KSampler` 的 `seed`、`steps`、`cfg`
- `EmptyLatentImage` 的 `width`、`height`、`batch_size`

想要不同的结果就换 `seed`。同一个工作流连续提交而参数完全一样时，ComfyUI 会直接用缓存，不会重新出图。

## 看结果

- `run --json` 返回的 `outputs[].local` 是本机文件路径，可以直接用读图工具查看。
- `cumulus outputs -n 10` 列出最近同步回来的文件。
- 用户想在浏览器里自己操作，就把 `status` 里的 `comfy_url` 给用户。

## 出错时

- **提交被拒**：错误里会写出是哪个节点的问题，比如缺节点、参数不对。
- **跑的过程中出错**：会给出异常信息和出错的节点。`cumulus logs --comfy -n 80` 可以看 ComfyUI 自己的日志。
- **缺模型**：见下一节。
- **想中断**：`cumulus interrupt` 中断正在跑的任务。

## 模型

模型放在 Drive 的 `<drive_root>/models/<类别>/` 下，命令里写成 `类别/文件名`，比如 `loras/x.safetensors`。

```bash
cumulus models --json                         # 列表：key、size、on_ssd、ssd_selected
cumulus download loras <URL> [--name 文件名]   # 在 VM 上下载到 Drive（Hugging Face / Civitai / 直链）
cumulus workflows                             # ComfyUI 里保存的工作流
cumulus ssd from <工作流> --dry-run            # 列出工作流用到哪些模型、Drive 上缺哪些（缺的常附带下载地址）
cumulus tasks                                 # 下载 / 复制任务的进度；cancel <编号> 取消
```

常见类别：

- `checkpoints`
- `diffusion_models`（UNet）
- `text_encoders`（CLIP / T5）
- `vae`
- `loras`
- `controlnet`
- `upscale_models`

FLUX dev、部分 Civitai 模型要登录才能下，这些需要先配好令牌：请用户在设置里填，或者用户给你令牌后 `config set hf_token …` / `config set civitai_token …`，令牌不要回显。

## SSD 加速

从 Drive 读没缓存过的大模型很慢，每个文件只有 35–50 MB/s。复制到 VM 本地 SSD 后，ComfyUI 会优先从 SSD 读。SSD 容量有限，关机后副本清空；选过的模型会被记住，下次开机自动复制。

```bash
cumulus ssd list                             # 已选的模型，合计多大，SSD 放不放得下
cumulus ssd from <工作流>                     # 把工作流用到的模型复制到 SSD
cumulus ssd add <类别/文件名>...              # 指定模型
cumulus ssd rm <类别/文件名>...               # 不再放 SSD（Drive 上的不动）
cumulus ssd profile                          # 方案（按工作流分组的一套模型），* 是当前用的
cumulus ssd profile save <名字> --from <工作流>
cumulus ssd profile use <名字>               # 整组换上：SSD 上只留方案里的，别的删掉腾地方
```

- 放不下时命令会直接报错，不会复制一半。这时把合计多大、能放多少告诉用户，由用户决定删哪些或者换方案。
- `run` 提交前会先把工作流用到、还不在 SSD 上的模型复制过去。第一次要等复制，之后加载快很多。加 `--no-ssd` 跳过这一步。
- `ssd_learn` 设置打开时（默认开），ComfyUI 开始跑工作流也会自动把缺的模型复制到 SSD。

## 典型流程

用户说「用 Flux 出一张猫的图」：

1. `cumulus status --json`。没开机就 `cumulus up`；遇到 Drive 授权，请用户点允许，再 `drive-continue`。
2. 找到或请用户提供 Flux 的 API 工作流，改提示词和种子，存成新文件。
3. `cumulus run cat.json --json`，拿到本机图片路径，看过之后交给用户。
4. 用户不再出图了就 `cumulus down`。或者提醒用户 VM 还开着、多久后会自动关机（`idle_shutdown_in_s`）。
