# `gwm` (`gemini-web-mcp`)

[English](README.md) | [简体中文](README.zh-CN.md) | [安全策略](SECURITY.md) | [性能基准](docs/BENCHMARK_RUST.md) | [MIT 许可证](LICENSE)

**把 Gemini 网页端订阅额度无损接入 Claude Code / Codex / Pi / AGY / Magpie：单一 Rust 二进制桥接 MCP 与主流协议，真实 Chrome 手工登录、零 Cookie 抽取、无逆向封号风险，3 条命令即刻开用。**

![gwm 架构概览：Gemini 网页端 <-> gwm 桥接 <-> MCP 接入 Harness（Pi / AGY / Codex / Claude）或 Magpie](docs/assets/overview-zh.svg?v=2)

### 解决什么痛点？

1. **把 Gemini Web 额度直接接入各类 Harness，充分利用订阅额度**：将 Gemini Web 无损接入 **AGY / Codex CLI / Pi Agent / Claude Code / OpenCode / Magpie / MCP** 等主流编程客户端，原生兼容 OpenAI / Anthropic / Gemini 协议，默认实时流式输出 + 多槽位并行，不再浪费网页端额度。
2. **真实 Chrome 手动登录，零 Cookie 抽取，避免逆向封号风险**：全程在独立真实 Chrome 配置目录中由本人手动登录，**绝不读取或解密浏览器 Cookie / Keychain**、不走逆向私有接口，默认启用跨进程单调节流与 429 自动冷却，贴近真实浏览器行为，最大程度降低风控与封号风险。
3. **单文件零依赖，3 条命令即可开箱上手**：编译为单个 **`3.71 MiB` Rust 二进制**（空闲内存仅 `4.7 MiB`，零 Python / 零 Node 运行时依赖，原生支持 Linux 与 macOS）：

```bash
# 1. 一键安装、初始化并启动专用 Chrome + 本地网关（无桌面 Linux 会自动安装 xvfb 并以完整 X11 Chrome 模式运行，避免 HeadlessChrome 触发 Google“浏览器不安全”拦截）
./install.sh && gwm init && gwm up

# 2. 手动登录 Google 账号（远端无桌面/无开放端口服务器，直接手机扫码在手机浏览器登录，登完自动销毁隧道进程！）
gwm login --tunnel                # 自动下载官方校验版 cloudflared 并生成二维码，零手动安装，登完即毁
# 本地桌面或内网直连: gwm login  /  gwm login --web --web-host <LAN-IP>

# 3. 一键接入你的 Harness（支持 claude / codex / pi / opencode / agy / mcp）
gwm connect claude --write        # 或: gwm launch claude | gwm connect codex --write | gwm connect mcp --write
```

`gwm`（`v0.2.0`）同时兼容本机直连 Chromium 与远程 SSH/VPS 浏览器宿主机，默认开启实时增量流式输出，严守零 Cookie 抽取与诚实记账（`usage: null`）安全红线（仅 Magpie 桌面端薄适配器保留轻量 Node 22 UI 壳）。

---

## 生态系统全貌

| 组件 | 路径 | 语言 | 核心职责 |
| :--- | :--- | :--- | :--- |
| **单一 Rust 二进制 `gwm`** | `rust/`（`Cargo.toml`） | Rust（原生异步） | 统一 `3.71 MiB` 单文件（空闲 RSS `4.7 MiB`）：内置 `gwm gateway`（OpenAI Chat/Responses、Anthropic `/v1/messages` + `count_tokens`、Gemini SSE、`/raw/*`、`--allow-prompt-ref`、`--tool-bridge`）、`gwm worker`（原生 Rust CDP + 内嵌 `page.js` 与中英 `selectors.json`）、`gwm login --web`（内置一键 CDP 网页登录桥接）、`gwm mcp`（`gemini_ask`、持久化 `gemini_task_*`）、`gwm agents`（`gemini_delegate` `1..12` 角色并行）、`gwm remote-mcp` 以及产品级 CLI（`up`/`down`/`status`/`login`/`init`/`doctor`/`connect`/`launch`/`relay`/`ask`）。 |
| **轻量 Magpie 插件** | `magpie-plugin/` | Node.js 22 ESM | 薄壳 Magpie Provider（`GwmPlugin`，默认控制台端口 `14330`，支持 `local` 托管本地 Rust `gwm gateway` 与 `remote` 远程 SSH 网关转发），提供侧边栏 Console UI 与 `GW-MCP-03` 只读状态面板。 |
| **Antigravity 原生插件** | `extensions/antigravity/` | 声明式插件包 | 一行 `agy plugin install` 直接为 Antigravity 装好 `gwm mcp`、内置 `gwm-worker` 子代理、安全规则与 `gwm` Skill（零 Node/Python 依赖）。 |
| **一键安装与脱敏模板** | `install.sh`、`templates/` | Bash / systemd | 一键编译安装脚本 `./install.sh`，以及本地 Xvfb Chromium、远程 SSH 槽位启动器（`worker.sh.example` + 直接调用 `gwm worker` 的 `run-next.sh.example`）和安全加固 systemd 单元（`UMask=0077`）。 |

### 核心特性

- **零外部运行时依赖单文件（`3.71 MiB`，空闲 RSS `4.7 MiB`）**：用原生 Rust（`tokio` + `hyper` + `tokio-tungstenite`）统一控制面与 CDP 驱动，本地与远程 VPS 均彻底摆脱 Python virtualenv 和 Node.js 22 依赖。
- **全协议网关 + 默认实时增量流式（Live SSE）**：
  - OpenAI Chat Completions（`/v1/chat/completions`、`/raw/v1/chat/completions`）
  - OpenAI Responses（`/v1/responses`、`/raw/v1/responses`）
  - **Anthropic Messages**（`/v1/messages`、`/raw/v1/messages`、`/v1/messages/count_tokens`，支持 `x-api-key` 鉴权、`thinking` 块与诚实 `usage: null` / `input_tokens: null`）
  - Gemini 原生协议（`streamGenerateContent?alt=sse`、`generateContent`、`x-goog-api-key`）
  - **默认开启实时增量流式**：在原生 CDP 路径下边生成边推增量 delta（`X-GW-Include-Thoughts: 1` 同步流式推送思考过程）；当命中 `X-GW-Expect-Json: 1`、`X-GW-Verified-Stream: 1`、`--tool-bridge` 或 `mode="task"` 时自动切回严格校验后输出 SSE。
- **无损 Harness 网关（`/raw/` + `/text/` + Prompt-Ref 旁路）**：自动剥离 Pi 空白系统提示词、Codex `<environment_context>`、AGY `<USER_REQUEST>` 外壳并逐字节透传；多轮对话采用随机 Nonce 分隔符帧（`<<<GW_MSG_{nonce} role=...>>>`）；暴露完整 21 个模型变体目录；支持 `--allow-prompt-ref <dir>`（`GW_PROMPT_REF:<id>:<sha256>`）配合 `O_NOFOLLOW`、`0700`/UID 校验、SHA-256 与即读即删。
- **双通道原生 Rust CDP + 暖标签页池 + 默认节流**：内置中英双语 `selectors.json`（支持 `GWM_SELECTORS_FILE` 热覆盖）与 `page.js`，通过 `Network.enable` 精准被动监听顶层文档 / `StreamGenerate` HTTP 429 与未登录跳转（绝不读取 Cookie），`LocalCdpPool` 默认启用 `$GWM_STATE_DIR/pace` 共享节流防突发 429（设 `GWM_PACE_FILE=off` 可关闭），支持暖标签页池（`--warm-pool`）、24,000 UTF-16 安全分片与 UUID 确认、临时对话 5 次指数退避重试（原生 Task 与 Session 永不自动重放）、可选 `session_id` 会话复用以及含超时路径在内的 12 秒 `/json/list` 消失验证关闭（`GW_CLEANUP_FAILED`）。
- **开箱即用 CLI + 内置一键临时网页/扫码登录**：提供 `gwm init`、`gwm up`（无桌面 Linux 自动优先通过 `xvfb-run` 以完整 X11 Chrome 模式启动，避免 `HeadlessChrome` 被 Google 拦截）、`gwm login`（支持 `--tunnel` 自动拉起官方校验版 `cloudflared` 临时隧道并输出终端二维码供手机扫码登录，或 `--web --web-host <LAN-IP>` 内网直连；内置 192 位隐身路径、CSWSH Origin/Host 校验、HiDPI 精准鼠标/触屏映射，页面极简仅保留「关闭链接」单按钮——验真登录后 10 秒倒计时自动关闭并销毁隧道，手动点击立即关闭；免设备码、免 VNC/nginx）、`gwm status`、`gwm doctor --probe-ui`、`gwm connect <claude|codex|pi|opencode|agy|mcp> --write`、`gwm launch claude`、`gwm relay install` 与可选安全加固 `gwm remote-mcp`（192 位隐身路径 + HMAC-SHA256 `gwm1.` 令牌 + 5 次失败 15 分钟 Fail2Ban）。
- **诚实记账与零 Cookie 抽取**：全链路严格返回 `usage: null`，`EXECUTABLE = false`（`--tool-bridge` 仅合成供客户端人工批准的 XML 调用块），绝不抽取或解密浏览器 Cookie / Keychain。

---

## 系统架构图

### 1. 端到端架构拓扑

```mermaid
flowchart LR
    subgraph Clients["受信任本地客户端与 Harness"]
        CLAUDE["Claude Code (Anthropic /v1/messages)"]
        CODEX["Codex CLI (Responses API)"]
        PI["Pi Agent (Chat Completions)"]
        AGY["AGY CLI (Gemini SSE + Prompt-Ref)"]
        MCPHOST["MCP 宿主 (stdio JSON-RPC)"]
        MAGPIE["Magpie IDE / Agent"]
    end

    subgraph RustBin["单一 Rust 二进制 gwm (3.71 MiB, 空闲 4.7 MiB RSS)"]
        GW["gwm gateway (/v1, /raw, /text, /v1/messages, /v1beta, /mcp)"]
        REF["Prompt-Ref 旁路目录 (0700, O_NOFOLLOW, SHA-256)"]
        MCP["gwm mcp 与 gwm agents (gemini_ask, 持久化任务, gemini_delegate)"]
        LOCALCDP["LocalCdpPool (alpha-mcp*.lock + GWM_PACE_FILE + WarmTabPool)"]
        EXTPOOL["ExternalWorkers (posix_spawn + pidfd SSH 启动器)"]
        MPLUG["gwm-magpie-plugin (薄适配器, GwmPlugin, 端口 14330)"]
    end

    subgraph Browser["专用 Chromium 宿主机 (本地或远程 VPS)"]
        LOCKS["统一宿主机锁 (alpha-mcp.lock + alpha-mcp-N.lock + 登录租约)"]
        WRAP["run-next.sh -> gwm worker (VPS 零 Node/Python 依赖)"]
        CDP["Chromium CDP (127.0.0.1:29229)"]
    end

    subgraph Upstream["Gemini Web 上游服务"]
        TEMP["临时对话 Temporary Chat (mode=chat, low/medium/high)"]
        TASK["原生任务 Native Tasks (mode=task, 持久化历史)"]
    end

    CLAUDE --> GW
    CODEX --> GW
    PI --> GW
    AGY --> GW
    AGY -. "GW_PROMPT_REF (>180 KB)" .-> REF
    REF -. "O_NOFOLLOW + SHA-256" .-> GW
    MCPHOST --> MCP
    MAGPIE --> MPLUG
    MPLUG --> GW

    GW --> LOCALCDP
    GW -. "SSH 模式" .-> EXTPOOL
    MCP --> LOCALCDP
    LOCALCDP --> LOCKS
    LOCKS --> CDP
    EXTPOOL --> WRAP
    WRAP --> LOCKS
    CDP --> TEMP
    CDP --> TASK
```

### 2. 多槽位协作 `flock` + `GWM_PACE_FILE` 冷却与登录租约流程

```mermaid
sequenceDiagram
    participant Client as "客户端 / Gateway / MCP"
    participant SlotPool as "LocalCdpPool / ExternalWorkers (1..12 槽位)"
    participant PaceFile as "GWM_PACE_FILE / GW_PACE_FILE"
    participant Lease as "人工登录租约与浏览器锁 (alpha-mcp*.lock)"
    participant Chrome as "原生 Rust CDP 引擎 (cdp.rs)"

    Client->>SlotPool: "申请空闲槽位 (LOCK_EX | LOCK_NB)"
    SlotPool->>PaceFile: "读取单调时钟准入时间戳"
    alt "处于冷却窗口内 (2s / 8s / 60s)"
        PaceFile-->>SlotPool: "延迟准入 (等待 50ms)"
    else "准入通过"
        PaceFile-->>SlotPool: "推进单调时间戳 (+2s 基础间隔)"
        SlotPool->>Lease: "检查登录租约并获取共享锁与槽位独占锁"
        alt "人工交互登录租约生效中 (/run/gemini-console/approved)"
            Lease-->>SlotPool: "让出 (GW_BUSY)"
            SlotPool->>PaceFile: "写入 +2s 退避"
            SlotPool-->>Client: "返回 GW_BUSY (HTTP 429)"
        else "获取共享浏览器锁与独占槽位锁"
            Lease->>Chrome: "打开独立 CDP 窗口 (Network.enable + DOM)"
            alt "执行成功"
                Chrome-->>Client: "实时流式增量 + 校验信封 (usage: null)"
            else "GW_WEB_LIMIT (被动 HTTP 429 或配额横幅)"
                Chrome-->>SlotPool: "快速失败 web_limit"
                SlotPool->>PaceFile: "写入 +60s 全槽位共享冷却"
                SlotPool-->>Client: "返回 GW_WEB_LIMIT (HTTP 502)"
            else "瞬态 web_network / web_generation"
                Chrome-->>SlotPool: "返回瞬态错误标签"
                SlotPool->>PaceFile: "写入 +8s 全槽位共享冷却"
                SlotPool-->>Client: "返回 GW_WEB_* 错误标签"
            end
        end
    end
```

### 3. CDP 窗口生命周期、实时流式、24k 分片与校验清理状态机

```mermaid
flowchart TD
    START(["接收请求"]) --> VALIDATE["校验请求参数与回环 CDP URL"]
    VALIDATE --> OPEN["复用暖标签页或 Target.createTarget (about:blank#gw-mcp-uuid)"]
    OPEN --> NET["Network.enable (被动监听 429 与未登录跳转)"]
    NET --> NAV["Page.navigate -> gemini.google.com/app"]
    NAV --> READY["轮询就绪 (连续 4 次未登录 -> GW_NOT_AUTHENTICATED)"]
    READY --> MODE{"请求模式?"}
    MODE -- "chat" --> TEMP["开启临时对话 (12s 稳定等待)"]
    MODE -- "task" --> TASK["切换原生 Tasks (仅允许 effort=default)"]
    MODE -- "session" --> SINGLE
    TEMP --> CHUNK{"Prompt 长度 > 24,000 UTF-16?"}
    CHUNK -- "是 (仅 chat 模式)" --> SPLIT["24k 分片 + UUID 确认 (GEMINI_ACK_uuid_n)"]
    CHUNK -- "否" --> SINGLE["单分片直发"]
    TASK --> SINGLE
    SPLIT --> SELECT["选择并回读校验模型与思考等级"]
    SINGLE --> SELECT
    SELECT --> FILL["写入 Quill 编辑器并逐字回读校验"]
    FILL --> SEND["点击发送并等待用户消息入页确认"]
    SEND --> POLL["轮询生成态并实时推送稳定增量 (正文与可选思考过程)"]
    POLL --> ACK{"还有后续分片?"}
    ACK -- "是且 ACK 精确匹配" --> SELECT
    ACK -- "否" --> JSONCHK{"expect_json_object?"}
    JSONCHK -- "合法或未启用" --> CLEANOK["校验关闭 closeTarget (12s /json/list 消失确认)"]
    JSONCHK -- "非法 JSON" --> RETRYDEC
    POLL -- "可重试错误" --> RETRYDEC{"mode==chat 且未发出增量且重试 < 5?"}
    RETRYDEC -- "是" --> CLEANRETRY["clearDraft + closeTarget + 指数退避"]
    CLEANRETRY --> OPEN
    RETRYDEC -- "否 (或 mode==task)" --> CLEANFAIL["clearDraft + 校验关闭 closeTarget"]
    CLEANOK --> DONE(["输出最终信封 (usage: null)"])
    CLEANFAIL --> ERR(["返回 GW_* 错误标签"])
```

---

## 2 分钟快速上手

### 环境依赖

- **Linux 或 macOS**
- **Rust 工具链（`cargo`）**用于源码编译（运行期零 Python / 零 Node.js 依赖）
- **Chromium 或 Google Chrome**
- **无桌面 Linux 服务器建议安装 `xvfb`**（`./install.sh` 会在具备权限时自动安装；也可手动执行 `sudo apt-get install -y xvfb` 或 `sudo dnf install -y xorg-x11-server-Xvfb`）。`gwm up` 检测到 `xvfb-run` 后会自动以**完整 X11 Chrome 模式**启动，不会暴露 `HeadlessChrome` UA，避免 Google 登录报“此浏览器或应用可能不安全”。

### 机器内存与资源建议

`gwm` 单二进制自身空闲常驻内存仅约 **`4.7 MiB`**，真正的内存与 CPU 开销来自 **Chrome 渲染 Gemini Web 页面**（单个活跃标签页通常占用 **250–400 MiB**）：

| 机器内存规格 | 推荐 `GWM_SLOTS` | Swap 要求 | 实测体验说明 |
| :--- | :---: | :--- | :--- |
| **`>= 2 GiB` 物理内存**（推荐 / 本机开发机） | `3` – `5`（开 `--warm-pool`） | 可选 | 零 Swap 换页，Hydrogen 端到端约 `14–21s`（Carbon 深度思考耗时取决于 Google 服务端排队） |
| **`1 GiB` 及以下低配 VPS**（最低可用，如 `768 MiB`） | **`1` – `2`**（`gwm init --slots 2`） | **强烈建议至少开启 `2 GiB` Swap** | 内存不足会导致 Chrome 频繁换页（单次延迟升至 `50–75s`），若 Swap 过小（如 `512 MiB`）多标签页并发极易触发 `GW_BROWSER_UNAVAILABLE` 卡死或 OOM |

- **低配 VPS 快速开启 2 GiB Swap**（需预留 ≥ 3.5 GiB 可用磁盘给 Chrome + Swap）：
  ```bash
  sudo fallocate -l 2G /swapfile && sudo chmod 600 /swapfile && sudo mkswap /swapfile && sudo swapon /swapfile
  echo '/swapfile swap swap defaults 0 0' | sudo tee -a /etc/fstab
  ```

### 方式 A：本地开发机（Linux / macOS）

```bash
# 1. 一键编译安装单一 Rust 二进制（3.71 MiB -> ~/.local/bin/gwm）
./install.sh

# 2. 初始化 0700 状态/配置目录与 0600 网关令牌
gwm init --slots 5 --port 8765

# 3. 一键拉起专用回环 Chromium 与 gwm gateway
gwm up

# 4. 在专用浏览器配置目录完成人工交互登录（绝不抽取 Cookie）
gwm login
# 远端无桌面、无开放端口的服务器（自动下载校验版 cloudflared + 终端二维码，手机浏览器扫码即登，登完自动销毁进程）：
# gwm login --tunnel
# 已登录状态下切换 Google 账号：
# gwm login --force --tunnel        # 或内网直连: gwm login --force --web --web-host <LAN-IP>

# 5. 运行全链路自检与实时页面选择器探测
gwm doctor --probe-ui

# 6. 自动生成或写入主流 AI CLI 配置（不加 --write 默认 dry-run 预览）
gwm connect claude --write      # Claude Code (Anthropic /v1/messages)
gwm connect codex --write       # Codex CLI (OpenAI Responses)
gwm connect mcp --write         # Stdio MCP + 持久化任务
```

### 方式 B：远程 SSH / VPS 浏览器宿主机

1. 在**远程浏览器宿主机**：
   - 将单一 `gwm` 二进制复制至 `/usr/local/bin/gwm`（远端不再需要安装 Node.js 22 或 Python！）。
   - 将 `templates/run-next.sh.example` 部署至 `/usr/local/lib/gwm/run-next.sh`（`chmod 0700`），并将 `templates/browser-local.sh.example` 部署至 `~/.local/bin/gwm-browser-local.sh`（`chmod 0700`）。
   - 参考 `templates/systemd/gwm-browser.service.example` 启动浏览器并在专用配置目录完成人工登录。
2. 在**本地开发机**：
   - 执行 `gwm init --slots 5`。
   - 将 `templates/worker.sh.example` 复制为 `~/.local/state/gwm/workers/worker-1` .. `worker-5`（独立常规文件以保证唯一 `flock` inode），填入 `GWM_REMOTE_USER`、`GWM_REMOTE_HOST` 与 `GWM_SSH_KEY`。
   - 本地运行 `gwm gateway`（会自动发现 `workers/worker-1..N` 并切入 SSH `ExternalWorkers` 模式，或使用 `templates/systemd/gwm-gateway.service.example`）。

---

## Harness 集成示例

### 1. Claude Code（Anthropic Messages 协议）

```bash
# 临时注入环境变量并直接拉起 Claude Code：
gwm launch claude --model gemini-4-carbon-chat-high
# 或执行 `gwm connect claude --write` 写入受控配置块
```

### 2. Codex CLI（OpenAI Responses 协议）

```bash
set -a; source ~/.config/gwm/gateway.env; set +a
codex exec --skip-git-repo-check --ephemeral --sandbox read-only \
  -c 'model_provider="gwm"' \
  -c 'model_providers.gwm={name="GWM",base_url="http://127.0.0.1:8765/raw/v1",wire_api="responses",request_max_retries=0,stream_max_retries=0,env_key="GWM_GATEWAY_TOKEN"}' \
  -c 'model_context_window=1000000' \
  -c 'model_auto_compact_token_limit=900000' \
  -m gemini-4-carbon-chat-high -
```

### 3. Pi Agent 与 AGY CLI（原生插件一键安装 / Gemini SSE + Prompt-Ref 旁路）

```bash
# Antigravity 一行安装原生插件（自动挂载 gwm mcp + 内置 gwm-worker 子代理 + Skill）：
agy plugin install https://github.com/ronert2640/gemini_web_mcp/tree/main/extensions/antigravity

# 或生成网关接入配置：
gwm connect pi
gwm connect agy
```

详情见 [extensions/antigravity/README.md](extensions/antigravity/README.md)。当单次 Prompt 超过 AGY 192 KB 内联上限时，将正文以 `0600` 权限写入 `$GWM_PROMPT_REF_DIR/<32位十六进制ID>`，再通过 `/raw/` 发送约 80 字节指针 `GW_PROMPT_REF:<id>:<sha256>`。

### 4. Magpie 原生插件

将 `magpie-plugin/`（导出 `GwmPlugin`，默认控制台端口 `14330`）链接至 Magpie 插件目录。插件作为薄适配层，本地托管 Rust `gwm gateway` 或经 SSH 转发至远程网关。详见 [magpie-plugin/README.md](magpie-plugin/README.md)。

### 5. MCP 宿主（`gwm mcp` 与 `gwm agents`）及轻量子代理中继

```json
{
  "mcpServers": {
    "gwm": {
      "command": "gwm",
      "args": ["mcp", "--task-dir", "/home/user/.local/state/gwm/tasks"],
      "env": {
        "GWM_CDP_URL": "http://127.0.0.1:29229",
        "GWM_SLOTS": "5"
      }
    },
    "gwm-agents": {
      "command": "gwm",
      "args": ["agents"],
      "env": {
        "GWM_STATE_DIR": "/home/user/.local/state/gwm",
        "GWM_SLOTS": "5"
      }
    }
  }
}
```

运行 `gwm relay install` 可一键安装省配额 `flash_lite` 子代理中继规则。

---

## 配置与环境变量清单

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `GWM_CDP_URL` | `http://127.0.0.1:29229` | 仅限回环的 Chrome DevTools Protocol 地址，拒绝非回环主机。 |
| `GWM_STATE_DIR` | `~/.local/state/gwm` | 私有 `0700` 运行态根目录（`workers/`、`inbox/`、`outbox/`、`tasks/`、`pace`、`prompt-ref/`）。 |
| `GWM_CONFIG_DIR` | `~/.config/gwm` | 私有 `0700` 配置目录，保存 `0600` 权限的 `gateway.env`。 |
| `GWM_GATEWAY_HOST` | `127.0.0.1` | 网关监听地址，仅允许 `127.0.0.1`、`localhost`、`::1`。 |
| `GWM_GATEWAY_PORT` | `8765` | 回环 HTTP/SSE 网关端口（`1..65535`）。 |
| `GWM_GATEWAY_TOKEN` | *（必填）* | 32 位以上可见 ASCII 鉴权令牌（兼容别名：`GEMINI_WEB_GATEWAY_TOKEN`）。 |
| `GWM_SLOTS` | `5` | 并行浏览器槽位数量（`1..12`）。 |
| `GWM_PACE_FILE` | `$GWM_STATE_DIR/pace` | 跨进程共享 `0600` 单调时钟节流与冷却文件，`LocalCdpPool` 默认自动开启（设 `off` 或 `none` 可关闭；兼容别名：`GW_PACE_FILE`）。 |
| `GWM_PROXY_URL` | *（空）* | 可选本地 Chromium 代理地址（支持 `http://`、`https://`、`socks5://`、`socks5h://`）。 |
| `GWM_TIMEOUT_SEC` | `600` | 默认单请求超时秒数（`1..7200`），可通过 `X-GW-Timeout-Sec` 按请求下调。 |
| `GWM_PROMPT_REF_DIR` | *（未启用）* | 可选私有 `0700` 目录，用于在 `/raw/` 路由上解析 `GW_PROMPT_REF:<id>:<sha256>`。 |
| `GWM_SELECTORS_FILE` | *（内置）* | 可选外部 `selectors.json` 路径，覆盖内置 EN + zh-CN 页面选择器。 |

---

## `GW_*` 错误码排查速查表

| 错误码 | 常见 HTTP | 含义与根因 | 排查与处理建议 |
| :--- | :---: | :--- | :--- |
| `GW_UNAUTHORIZED` | 401 | 缺少或不匹配的 Bearer / `x-api-key` / `x-goog-api-key` 令牌。 | 核对 `GWM_GATEWAY_TOKEN` 与 `gateway.env`（`0600`）。 |
| `GW_INVALID_REQUEST` | 400 / 403 | 参数/Schema 非法、非回环 Host 或携带 `Origin` 头、后缀冲突、Prompt-Ref 校验失败或未启用。 | 检查模型后缀（`-task`、`-chat-high` 等）、去除 `Origin` 头、确认目录 `0700` 权限。 |
| `GW_BUSY` | 429 | 槽位锁被占用或人工登录租约（`/run/gemini-console/approved`）生效。 | 等待登录租约释放或退避窗口结束。 |
| `GW_TIMEOUT` | 504 | 超出 `timeout_sec` 或 `X-GW-Timeout-Sec` 预算。 | 调大超时（深度 Task 最高 `7200` 秒）并检查浏览器响应状态。 |
| `GW_CANCELLED` | 499 / 502 | 客户端断连、收到 MCP 取消通知或进程终止信号。 | 正常中止行为；驱动会自动清理草稿并关闭窗口。 |
| `GW_BROWSER_UNAVAILABLE` | 502 | Chromium CDP 不可达或 WebSocket 断开。 | 运行 `gwm doctor` 或 `gwm up` 检查 `127.0.0.1:29229`。 |
| `GW_NOT_AUTHENTICATED` | 502 | 检测到登录按钮或跳转 `accounts.google.com`。 | 运行 `gwm login` 在专用配置目录重新交互登录。 |
| `GW_WEB_LIMIT` | 502 | 被动捕获 HTTP 429、配额横幅或 `/sorry/` 拦截页；自动写入 60 秒全槽位共享冷却。 | 等待冷却结束并降低 `GWM_SLOTS` 并发。 |
| `GW_CLEANUP_FAILED` | 502 | 创建的 CDP 标签页 12 秒内未能从 `/json/list` 消失。 | 检查 Chromium 状态，必要时执行 `gwm down && gwm up`。 |
| `GW_TASK_REMOTE_UNKNOWN` | — | 原生任务已提交后在本地被取消，远端状态未知。 | 前往 Gemini Web 历史记录确认远端任务最终结果。 |

---

## 测试与基准验证

```bash
# 运行完整离线 Rust 测试套件（单元测试、proptest 属性测试、Mock CDP、E2E、卫生门禁）
cargo test --release

# 运行纯主机 CPU 微基准
cargo run --release --example microbench

# 运行薄壳 Magpie 插件测试（Node 22）
node --test magpie-plugin/test/*.test.mjs
```

详尽的体积（`3.71 MiB`）、空闲常驻内存（`4.69 MiB`）与微基准数据见 [docs/BENCHMARK_RUST.md](docs/BENCHMARK_RUST.md)。
