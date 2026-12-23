# 内置外部系统插件：content-extractor 与 cua-sandbox

CCB 仓库本身只实现通用插件宿主；本文记录当前已接入的两个外部系统工具插件。两者都走统一的 `[[plugins]]`、Tool Registry、权限判定与审计路径，不绕过官方权限插件。

## 1. content-extractor（Agent 工具 + 人类指令）

实现位置在 content-extractor 仓库 `crates/ccb-plugin`，二进制名 `ccb-plugin-content-extractor`。它直接使用 `extractor-abi::Service`，与 `cx`/DSH host 共享平台注册表、账号与效果层。

### 打包与安装（nix-config 路径）

content-extractor 仓库提供 flake 输出 `ccb-plugin`（已用 `makeWrapper` 把 `yt-dlp`/`ffmpeg` 放入 PATH）。nix-config 的 CCB 模块把它和 `cua-cli` 放进 `environment.systemPackages`（系统 switch 后位于 `/run/current-system/sw/bin`）。当前这台机器的 system profile 只读、尚未 switch 时，用 `nix build --out-link /home/nixos/.local/share/ccb/plugins/content-extractor .#ccb-plugin` 生成稳定的 Nix 构建路径，网关配置指向该 out-link：

```toml
[[plugins]]
plugin_id = "content.extractor"
command = "/home/nixos/.local/share/ccb/plugins/content-extractor/bin/ccb-plugin-content-extractor"
args = ["--out-root", "/home/nixos/.local/state/ccb/content-extractor"]
startup_timeout_secs = 5
request_timeout_secs = 360
```

`--out-root` 可用环境变量 `CCB_CONTENT_EXTRACTOR_OUT` 代替；未配置时默认 `$XDG_STATE_HOME/ccb/content-extractor`（即 `~/.local/state/ccb/content-extractor`）。**CCB 插件不接受调用方指定输出目录**：每次提取都在该受管根目录下创建唯一子目录，并对返回的每个文件做规范化路径校验，确保仍在根目录内（不修改 content-extractor 的 `cx`/DSH/C ABI 原始能力）。

### Agent 工具

| 工具 | Class / 权限字符 | 说明 |
| --- | --- | --- |
| `content:extractors` | A / `r` | 列出注册的提取器（id、平台、kind、credentials） |
| `content:candidates` | A / `r` | 输入 `{ "url": "https://..." }`，按具体度返回候选提取器，不自动选择 |
| `content:extract` | B / `s` | 输入 `{ "extractor": "...", "url"?: "...", "id"?: "...", "params"?: {...}, "timeout_ms"?: 300000 }`，返回 `ExtractResult` JSON 并附带 `ccb_send_content` |

`content:extract` 强制显式 `extractor`；未给 `url`/`id`、传 `out_dir` 或非 http/https URL 都会返回错误。默认硬超时 300 秒，可通过 `timeout_ms` 覆盖。

`ccb_send_content` 是一份可直接传给 `ccb:send` 的规范 content：`text` 是面向人类的可读摘要（标题、类型、提取器、文件名与可读大小，不显示本地绝对路径），`segments` 以结构化 `card` 摘要段开头，后面是 `file` 段（`path` 指向受管目录内的文件，`name`/`size` 已填充）；当文件数超过 9 个时回退为文本摘要段，避免 Discord 的 10 个附件上限因 card 图片挤掉文件。适配器按目标房间 `settings.card.render` 将 card 渲染为图片或文本，`file` 段始终作为附件上传。工具调用本身不直接发布消息，Agent 下一步用 `ccb:send` 发送这份 content 即可。

### 人类指令

`/content`（插件 manifest 的 command）：

- `/content help`
- `/content extractors`
- `/content candidates <url>`
- `/content extract <extractor> <url-or-id>`

指令结果面向人类可读、不返回 JSON：`help`、`extractors`、`candidates` 和成功 `extract` 都返回结构化 `card` 段；成功提取的 content 还附带规范 `file` 段。OneBot/Discord 按目标房间 `settings.card.render`（`image` / `text`，缺省文本）渲染 card，并直接上传文件附件；渲染失败自动回退文本；ACP 强制文本。错误与用法提示保持纯文本。指令不接受额外输出路径。指令调用与工具调用共用同一 Service，但当前宿主对插件请求是同步等待：视频下载等长操作完成前会占用该次插件调用；必要时在 `gateway.toml` 调大 `request_timeout_secs`。

## 2. cua-sandbox（仅 Agent 工具面）

实现位置在 CCB 仓库 `crates/ccb-plugin-cua-sandbox`，二进制名 `ccb-plugin-cua-sandbox`。首版**不注册人类 command**，只把精选的 `cua mcp` 工具投影成 CCB 工具 `cua:<mcp_tool_name>`。

```toml
[[plugins]]
plugin_id = "cua.sandbox"
command = "/home/nixos/Documents/code/ChatChatBridge/target/release/ccb-plugin-cua-sandbox"
args = ["--cua-bin", "/home/nixos/.local/share/ccb/plugins/cua-cli/bin/cua"]
startup_timeout_secs = 20
request_timeout_secs = 120
```

插件启动时拉起一个长期运行的 `cua mcp` 子进程，完成 MCP `initialize` + `tools/list`，再按白名单声明 manifest：

- `--tools default`（默认）：41 个工具，覆盖 `list_spaces/create_space/start_space/stop_space/delete_space`、`space_bash/space_job/space_write/upload/download`、`sandbox_*` 生命周期、`computer_*` 桌面/文件操作；
- `--tools all`：暴露该 `cua` 版本的全部 MCP 工具（当前 0.33.1 为 180 个，注意 Agent 工具上下文开销）；
- `--tools a,b,c`：显式白名单；包含不存在的工具会在启动时报错。

`cua:sandbox_list`、`cua:images_list`、`cua:computer_screenshot` 等只读工具使用 Class A + `r`；写文件/桌面操作使用 Class B + `s`；shell、创建/启动/停止/删除等使用 Class C + `s`。所有工具仍然先在宿主经过统一权限判定（官方权限插件按 mergedroom 成员权限字符判定）。

MCP 返回 `isError: true` 时会转成插件 `PluginResult::Err` 并返回可读错误文本；其余返回标准 MCP `tools/call` result（含 `content`，可能含 `structuredContent`）。`cua mcp` 不启动引擎时也能启动；只有具体工具调用在缺少 Podman/engine 时失败。