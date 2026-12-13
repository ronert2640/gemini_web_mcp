# `gwm` (`gemini-web-mcp`)

[English](README.md) | [简体中文](README.zh-CN.md) | [安全策略](SECURITY.md) | [MIT 许可证](LICENSE)

**面向 Gemini Web 的仅回环 MCP 桥接、无损大模型 Harness 网关、Rust 高性能核心、原生 Magpie 插件与多槽位 Chromium CDP 驱动。**

`gwm`（`gemini_web_mcp`）让本地 AI 编程与研究 Harness（`Codex`、`Pi`、`AGY`、`Magpie` 及任意 `MCP` 宿主）能够在严格的安全边界、确定性状态校验、协作式多槽位并发以及零伪造用量（严格 `usage: null`）前提下，驱动本地或经由 SSH 隧道隔离的 Chromium 浏览器访问 Gemini Web。

---

## 生态系统全貌

| 组件 | 路径 | 语言 | 核心职责 |
| :--- | :--- | :--- | :--- |
| **Python MCP 与无损网关** | `gwm/src/gwm/` | Python 3.11+ & Node 22 ESM | `gwm-mcp`（`gemini_ask`、`gemini_task_*` 持久化异步任务）、`gwm-agents`（`gemini_delegate` 最多 `1..12` 角色并行代理）、`gwm-gateway`（`/v1/*`、`/text/*`、`/raw/*`、`--allow-prompt-ref`）、`gwm-py`（`init` / `doctor`）。 |
| **Rust 高性能核心** | `gwm/rust/` | Rust（异步回环） | 高吞吐、低内存占用的 `gwm gateway`（支持 `GWM_STATE_DIR`/`GWM_SLOTS` 自动发现与 `127.0.0.1`/`localhost`/`::1` 回环绑定）与零冷启动 `gwm ask` CLI，与 Python 网关语义等价，可复现基准最高实现 44.4× CLI 调度提速、5.77× 大载荷 HTTP 解析吞吐提升与 9.98× 更低空闲 RSS 内存占用。 |
| **原生 Magpie 插件（Option A）** | `gwm/magpie-plugin/` | Node.js 22 ESM | 原生 Magpie Provider（`GwmPlugin`，默认本地侧车端口 `14330`，支持 `local` 直连 CDP 与 `remote` 远程网关转发）、协作式 `flock` 槽位池、Console 控制台以及 `GW-MCP-03` 标签页隔离不变量。 |
| **脱敏模板与 systemd 单元** | `gwm/templates/` | Bash / systemd | 无私有 IP/密钥硬编码的本地 Xvfb Chromium 启动脚本、远程 SSH 槽位脚本、`run-next.sh` 协作锁包装器与安全加固 systemd 服务模板。 |

### 核心特性

- **无损 Harness 网关（`/raw/` + `/text/` + Prompt-Ref 旁路）**：单轮用户请求自动剥离 Harness 模板样板（含 Pi 空白系统提示词、Codex `<environment_context>` 前置块、AGY `<USER_REQUEST>` 外壳）并逐字节透传；多轮对话采用无碰撞随机 Nonce 分隔符帧（`<<<GW_MSG_{nonce} role=...>>>`）替代 JSON 转义；同时提供 `/v1/models`、`/text/v1/models` 与 `/raw/v1/models`；通过可选 `--allow-prompt-ref <dir>`（`GW_PROMPT_REF:<id>:<sha256>`）绕过 AGY 192 KB 二进制输入上限，严格校验 `O_NOFOLLOW`、UID/`0700`、SHA-256 并即读即删（未启用时默认闭环拒绝）。
- **显式路由与抗重放保护**：完整支持 `gemini-4-carbon`、`gemini-4-neon`、`gemini-4-hydrogen` 及 AGY 安全显式后缀（`-task`、`-high`、`-chat`、`-chat-high`、`-chat-med`、`-chat-low`），在正常及路由后错误响应上均输出 `X-GW-Model` / `X-GW-Mode` / `X-GW-Effort` / `X-GW-Error-Tag` 响应头，支持严格 `X-GW-Expect-Json: 1|0`、截断上限的 `X-GW-Timeout-Sec` 与短窗口 `mode="task"` 在途合流及幂等去重保护。
- **可验证浏览器自动化（`worker.mjs` + `selectors.json`）**：版本化中英双语（EN + zh-CN）选择器清单、严格空白会话校验、临时对话与原生 Tasks 双模式隔离、24,000 UTF-16 安全分片与 UUID 应答确认、临时对话瞬态错误 5 次指数退避重试（原生 Task 永不盲目重放）、以及 12 秒 `/json/list` 消失验证关闭。
- **诚实记账与零 Cookie 抽取**：始终返回 `usage: null`（绝不伪造 Token 统计），绝不读取、解密或导出浏览器 Cookie。

---

## 系统架构图

### 1. 端到端架构拓扑

```mermaid
flowchart LR
    subgraph Clients["受信任本地客户端与 Harness"]
        CODEX["Codex CLI (Responses API)"]
        PI["Pi Agent (Chat Completions)"]
        AGY["AGY CLI (Gemini SSE + Prompt-Ref)"]
        MCPHOST["MCP 宿主 (stdio JSON-RPC)"]
        MAGPIE["Magpie IDE / Agent"]
    end

    subgraph Control["仅回环控制平面 (127.0.0.1 / localhost / ::1)"]
        GW["gwm-gateway / Rust gwm gateway (/v1, /text, /raw, /mcp)"]
        REF["Prompt-Ref 旁路目录 (0700, SHA-256, 即读即删)"]
        MCP["gwm-mcp 与 gwm-agents (gemini_ask, gemini_delegate)"]
        MPLUG["gwm-magpie-plugin (GwmPlugin, 端口 14330)"]
    end

    subgraph Pool["调用侧多槽位池 (1..12 槽位)"]
        SLOTS["worker-N flock inode + GWM_PACE_FILE 冷却节流"]
        LAUNCH["本地 worker-N 或 SSH BatchMode 启动器"]
    end

    subgraph Browser["专用 Chromium 宿主机 (本地 Xvfb 或远程 VPS)"]
        LOCKS["统一宿主机锁 (alpha-mcp.lock + alpha-mcp-N.lock + 登录租约)"]
        WRAP["run-next.sh (SSH / 网关协作锁包装器)"]
        DRIVER["worker.mjs + page.mjs + selectors.json (EN/zh-CN)"]
        CDP["Chromium CDP (127.0.0.1:29229)"]
    end

    subgraph Upstream["Gemini Web 上游服务"]
        TEMP["临时对话 Temporary Chat (mode=chat, low/medium/high)"]
        TASK["原生任务 Native Tasks (mode=task, 持久化历史)"]
    end

    CODEX --> GW
    PI --> GW
    AGY --> GW
    AGY -. "GW_PROMPT_REF (>180 KB)" .-> REF
    REF -. "O_NOFOLLOW + SHA-256" .-> GW
    MCPHOST --> MCP
    MAGPIE --> MPLUG

    GW --> SLOTS
    MCP --> SLOTS
    MPLUG -. "remote 模式转发" .-> GW
    MPLUG -. "local 模式直持 flock" .-> LOCKS
    SLOTS --> LAUNCH
    LAUNCH --> WRAP
    WRAP --> LOCKS
    LOCKS --> DRIVER
    DRIVER --> CDP
    CDP --> TEMP
    CDP --> TASK
```

### 2. 多槽位协作 `flock` + `GWM_PACE_FILE` 冷却与登录租约流程

```mermaid
sequenceDiagram
    participant Client as "客户端 / Gateway / MCP"
    participant SlotPool as "槽位池 (worker-1..N flock)"
    participant PaceFile as "GWM_PACE_FILE / GW_PACE_FILE"
    participant Lease as "人工登录租约与浏览器锁 (alpha-mcp*.lock)"
    participant Chrome as "Chromium Worker (worker.mjs)"

    Client->>SlotPool: "申请空闲槽位 (LOCK_EX | LOCK_NB)"
    SlotPool->>PaceFile: "读取单调时钟准入时间戳"
    alt "处于冷却窗口内 (2s / 8s / 60s)"
        PaceFile-->>SlotPool: "延迟准入 (等待 50ms)"
    else "准入通过"
        PaceFile-->>SlotPool: "推进单调时间戳 (+2s 基础间隔)"
        SlotPool->>Lease: "启动 worker-N -> run-next.sh"
        alt "人工交互登录租约生效中 (/run/gemini-console/approved)"
            Lease-->>SlotPool: "退出码 75 (GW_BUSY)"
            SlotPool->>PaceFile: "写入 +2s 退避"
            SlotPool-->>Client: "返回 GW_BUSY (HTTP 429)"
        else "获取共享浏览器锁与独占槽位锁"
            Lease->>Chrome: "打开独立 CDP 窗口 (GWM_SLOT=N)"
            alt "执行成功"
                Chrome-->>Client: "返回校验信封 (usage: null)"
            else "GW_WEB_LIMIT (限流 / 配额上限)"
                Chrome-->>SlotPool: "返回 web_limit"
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

### 3. CDP 窗口生命周期、24k 分片、5 次重试与校验清理状态机

```mermaid
flowchart TD
    START(["接收请求 (stdin 单行 JSON)"]) --> VALIDATE["校验请求参数与回环 CDP URL"]
    VALIDATE --> OPEN["Target.createTarget (about:blank#gw-mcp-uuid)"]
    OPEN --> NAV["Page.navigate -> gemini.google.com/app"]
    NAV --> READY["轮询就绪 (连续 4 次未登录 -> GW_NOT_AUTHENTICATED)"]
    READY --> MODE{"请求模式?"}
    MODE -- "chat" --> TEMP["开启临时对话 (12s 稳定等待)"]
    MODE -- "task" --> TASK["切换原生 Tasks (仅允许 effort=default)"]
    TEMP --> CHUNK{"Prompt 长度 > 24,000 UTF-16?"}
    CHUNK -- "是 (仅 chat 模式)" --> SPLIT["24k 分片 + UUID 确认 (GEMINI_ACK_uuid_n)"]
    CHUNK -- "否" --> SINGLE["单分片直发"]
    TASK --> SINGLE
    SPLIT --> SELECT["选择并回读校验模型与思考等级"]
    SINGLE --> SELECT
    SELECT --> FILL["写入 Quill 编辑器并逐字回读校验"]
    FILL --> SEND["点击发送并等待用户消息入页确认"]
    SEND --> POLL["轮询生成态 (Stop 按钮 / 错误横幅 / 连续两次正文稳定)"]
    POLL --> ACK{"还有后续分片?"}
    ACK -- "是且 ACK 精确匹配" --> SELECT
    ACK -- "否" --> JSONCHK{"expect_json_object?"}
    JSONCHK -- "合法或未启用" --> CLEANOK["校验关闭 closeTarget (12s /json/list 消失确认)"]
    JSONCHK -- "非法 JSON" --> RETRYDEC
    POLL -- "可重试错误" --> RETRYDEC{"mode==chat 且重试 < 5?"}
    RETRYDEC -- "是" --> CLEANRETRY["clearDraft + closeTarget + 指数退避"]
    CLEANRETRY --> OPEN
    RETRYDEC -- "否 (或 mode==task)" --> CLEANFAIL["clearDraft + 校验关闭 closeTarget"]
    CLEANOK --> DONE(["输出 JSON 信封 (stdout) 并退出 0"])
    CLEANFAIL --> ERR(["输出错误标签 (stderr) 并退出 1"])
```

---

## 5 分钟快速上手

### 环境依赖

- Linux（需要 POSIX `flock` 与 `memfd_create`）
- Python `>= 3.11`（依赖 `aiohttp`）
- Node.js `>= 22`（内置 `WebSocket`、`fetch`、`AbortSignal.any`）
- Chromium 或 Google Chrome（无头服务器搭配 `xvfb-run`）

### 方式 A：本地 Chrome + Xvfb

```bash
# 1. 安装 Python 包
cd gwm
python3 -m pip install -e .

# 2. 初始化 0700 状态目录、0600 网关令牌与 5 个槽位启动器
gwm-py init --slots 5 --port 8765

# 3. 在 Xvfb 下启动专用仅回环 Chromium
mkdir -p ~/.local/bin
cp templates/browser-local.sh.example ~/.local/bin/gwm-browser-local.sh
chmod 0700 ~/.local/bin/gwm-browser-local.sh
~/.local/bin/gwm-browser-local.sh &

# 4. 在该专用浏览器配置文件中手动登录一次 https://gemini.google.com/app
#    （切勿抽取或导出 Cookie）

# 5. 运行起飞前自检（未 source gateway.env 时 doctor 会自动回退读取 ~/.config/gwm/gateway.env）
gwm-py doctor

# 6. 启动仅回环 HTTP/SSE 网关（或替换为 Rust `gwm gateway`，同样支持读取 GWM_STATE_DIR/GWM_SLOTS）
set -a; source ~/.config/gwm/gateway.env; set +a
gwm-gateway --allow-prompt-ref "$GWM_PROMPT_REF_DIR"
```

### 方式 B：远程 SSH / VPS 浏览器宿主机

1. 在**远程浏览器宿主机**：
   - 安装 Node.js 22 与 Chromium + Xvfb。
   - 将 `src/gwm/worker.mjs`、`src/gwm/page.mjs`、`src/gwm/selectors.json` 与 `templates/run-next.sh.example` 部署至 `/usr/local/lib/gwm/`。
   - 将 `templates/browser-local.sh.example` 复制至 `~/.local/bin/gwm-browser-local.sh`（`chmod 0700`），参考 `templates/systemd/gwm-browser.service.example` 启动浏览器守护进程，并在专用配置目录完成人工登录。
2. 在**本地开发机**：
   - 执行 `gwm-py init --slots 5`（会自动将绝对路径写入 `~/.config/gwm/gateway.env`，因为 `systemd` 的 `EnvironmentFile=` **不会**展开 `$HOME`）。
   - 用 `templates/worker.sh.example` 替换 `~/.local/state/gwm/workers/worker-1` .. `worker-5`（每个槽位必须为独立常规文件以保证唯一 inode），填入 `GWM_REMOTE_USER`、`GWM_REMOTE_HOST` 与 `GWM_SSH_KEY`。
   - 使用 `templates/systemd/gwm-gateway.service.example` 在本地回环启动 `gwm-gateway`（或 Rust `gwm gateway`）。

---

## Harness 集成示例

以下配置均优先使用 `/raw` 路由，实现零转义、零冗余的逐字节透传（支持 `/raw/v1/models` 与 `/text/v1/models` 模型目录查询）。

### 1. Codex CLI（OpenAI Responses 协议）

```bash
set -a; source ~/.config/gwm/gateway.env; set +a
codex exec --skip-git-repo-check --ephemeral --sandbox read-only \
  -c 'model_provider="gwm"' \
  -c 'model_providers.gwm={name="GWM",base_url="http://127.0.0.1:8765/raw/v1",wire_api="responses",request_max_retries=0,stream_max_retries=0,env_key="GWM_GATEWAY_TOKEN"}' \
  -c 'model_context_window=1000000' \
  -c 'model_auto_compact_token_limit=900000' \
  -m gemini-4-carbon-chat-high -
```

### 2. Pi Agent（`models.json`）

```json
{
  "providers": {
    "gwm": {
      "api": "openai-completions",
      "baseUrl": "http://127.0.0.1:8765/raw/v1",
      "apiKey": "REPLACE_WITH_GWM_GATEWAY_TOKEN",
      "models": [
        {
          "id": "gemini-4-carbon-chat-high",
          "name": "Gemini 4 Carbon (High)",
          "reasoning": true,
          "contextWindow": 1000000,
          "maxTokens": 65536,
          "compat": { "supportsReasoningEffort": true }
        }
      ]
    }
  }
}
```

配合 `--system-prompt " "` 与对应的 `--thinking`（`-task` 用 `off`，`-chat-low` 用 `low`，`-chat-med` 用 `medium`，`-chat-high` 用 `high`）避免冗余系统提示词注入：
```bash
pi --no-extensions --no-skills --no-mcp --no-session --no-context-files --no-tools \
  --system-prompt " " --thinking high --model gwm/gemini-4-carbon-chat-high -p
```

### 3. AGY CLI（Gemini SSE + Prompt-Ref 绕过 192 KB 上限）

```json
{
  "modelProvider": "gemini",
  "model": "gemini-4-carbon-chat-high",
  "customModelsConfig": {
    "customModels": {
      "gemini-4-carbon-chat-high": {
        "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
        "modelName": "gemini-4-carbon-chat-high",
        "label": "Gemini 4 Carbon (High)"
      }
    }
  }
}
```

```bash
GEMINI_API_KEY="$GWM_GATEWAY_TOKEN" \
GOOGLE_GEMINI_BASE_URL="http://127.0.0.1:8765/raw" \
agy --settings ./settings.json --mode plan --model gemini-4-carbon-chat-high
```

当单次 Prompt 超过 AGY 192 KB 内联上限时，将正文以 `0600` 权限写入 `$GWM_PROMPT_REF_DIR/<32位十六进制ID>`，再通过 `/raw/` 发送约 80 字节指针 `GW_PROMPT_REF:<id>:<sha256>`，网关校验 SHA-256 后即读即删并原样下发。

### 4. Magpie 原生插件（Option A）

将 `gwm/magpie-plugin/`（导出 `GwmPlugin`，默认本地侧车端口 `14330`）注册到 Magpie 插件目录，按需选择 `local`（本地直连回环 CDP，与 `run-next.sh` 共享统一的 `${XDG_RUNTIME_DIR}/alpha-mcp*.lock` 锁文件与 `/run/gemini-console/approved` 登录租约）或 `remote`（经 Bearer Token 转发至远程网关）。详细清单参数见 `gwm/magpie-plugin/README.md`。

### 5. MCP 宿主配置（`gwm-mcp` 与 `gwm-agents`）

```json
{
  "mcpServers": {
    "gwm": {
      "command": "gwm-mcp",
      "args": ["--serve"],
      "env": {
        "GWM_STATE_DIR": "/home/user/.local/state/gwm",
        "GWM_SLOTS": "5"
      }
    },
    "gwm-agents": {
      "command": "gwm-agents",
      "env": {
        "GWM_STATE_DIR": "/home/user/.local/state/gwm",
        "GWM_SLOTS": "5"
      }
    }
  }
}
```

---

## 配置与环境变量清单

| 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `GWM_CDP_URL` | `http://127.0.0.1:29229` | 仅限回环的 Chrome DevTools Protocol 地址，拒绝任何非回环主机。 |
| `GWM_STATE_DIR` | `~/.local/state/gwm` | 私有 `0700` 运行态根目录（包含 `workers/`、`inbox/`、`outbox/`、`tasks/`、`pace`、`prompt-ref/`）。 |
| `GWM_CONFIG_DIR` | `~/.config/gwm` | 私有 `0700` 配置目录，保存 `0600` 权限的 `gateway.env`。 |
| `GWM_GATEWAY_HOST` | `127.0.0.1` | 网关监听地址，Python `gwm-gateway` 与 Rust `gwm gateway` 均仅允许 `127.0.0.1`、`localhost`、`::1`。 |
| `GWM_GATEWAY_PORT` | `8765` | 回环 HTTP/SSE 网关端口（`1..65535`）。 |
| `GWM_GATEWAY_TOKEN` | *（必填）* | 32 位以上可见 ASCII 鉴权令牌（兼容别名：`GEMINI_WEB_GATEWAY_TOKEN`）。 |
| `GWM_SLOTS` | `5` | 并行槽位数量（`1..12`）。 |
| `GWM_PACE_FILE` | `$GWM_STATE_DIR/pace` | 跨进程共享 `0600` 单调时钟节流与冷却文件（兼容别名：`GW_PACE_FILE`）。 |
| `GWM_PROXY_URL` | *（空）* | 可选本地 Chromium 代理地址（支持 `http://`、`https://`、`socks5://`、`socks5h://`，拒绝空白与 Shell 元字符）。 |
| `GWM_TIMEOUT_SEC` | `600` | 默认单请求超时秒数（`1..7200`），可通过 `X-GW-Timeout-Sec` 按请求下调。 |
| `GWM_PROMPT_REF_DIR` | *（未启用）* | 可选私有 `0700` 目录，用于在 `/raw/` 路由上解析 `GW_PROMPT_REF:<id>:<sha256>`。 |
| `GWM_SELECTORS_FILE` | *（内置）* | 可选外部 `selectors.json` 路径，用于覆盖内置 EN + zh-CN 页面选择器（`run-next.sh` 自动透传）。 |
| `GWM_SLOT` | `1` | 当前 Worker 窗口槽位号（`1..12`，兼容别名：`GW_SLOT`）。 |
| `GWM_NODE_BIN` | `node` | `gwm-py init` 与 `doctor` 使用的 Node.js `>= 22` 可执行文件路径。 |

---

## `GW_*` 错误码排查速查表

| 错误码 | 常见 HTTP | 含义与根因 | 排查与处理建议 |
| :--- | :---: | :--- | :--- |
| `GW_UNAUTHORIZED` | 401 | 缺少或不匹配的 Bearer / `x-goog-api-key` 令牌。 | 核对 `GWM_GATEWAY_TOKEN` 与 `gateway.env`（`0600`）。 |
| `GW_INVALID_REQUEST` | 400 / 403 | 参数/Schema 非法、非回环 Host 或携带 `Origin` 头、后缀冲突、Prompt-Ref 校验失败或未启用。 | 检查模型后缀（`-task`、`-chat-high` 等）、去除 `Origin` 头、确认目录 `0700` 权限。 |
| `GW_INVALID_RESPONSE` | 502 | Worker 输出非预期信封、模型/等级不匹配、`usage` 非空或函数调用 JSON 非法。 | 检查 `worker.mjs` 与 `selectors.json` 版本一致性并重试。 |
| `GW_PROTOCOL_ERROR` | 502 | JSON-RPC 2.0 帧损坏或 MCP 初始化顺序错误。 | 确保先完成 `initialize` 与 `notifications/initialized`。 |
| `GW_WORKER_FAILED` | 502 | Worker 非零退出且未输出单一已知错误标签。 | 运行 `gwm-py doctor` 检查 Node.js 22 与 SSH 通道。 |
| `GW_LIMIT` | 413 / 429 | 请求超过 2 MiB、并发容量已满或持久化任务表达到上限（512 总量 / 16 活跃）。 | 精简输入、启用 `--allow-prompt-ref` 或清理已结束任务。 |
| `GW_TIMEOUT` | 504 | 超出 `timeout_sec` 或 `X-GW-Timeout-Sec` 预算。 | 调大超时（深度 Task 最高 `7200` 秒）并检查浏览器响应状态。 |
| `GW_CANCELLED` | 499 / 502 | 客户端断连、收到 MCP 取消通知或进程终止信号。 | 正常中止行为；Worker 会自动清理草稿并关闭窗口。 |
| `GW_BUSY` | 429 | 槽位锁被占用或人工登录租约生效（退出码 75）。 | 等待登录租约释放或等待退避窗口结束。 |
| `GW_BROWSER_UNAVAILABLE` | 502 | Chromium CDP 不可达、崩溃或 WebSocket 断开。 | 用 `gwm-py doctor` 检查 `127.0.0.1:29229` 与 `gwm-browser.service`。 |
| `GW_UNSAFE_PAGE` | 502 | 标签页跳转离开 `https://gemini.google.com/app` 或出现非预期轮次计数。 | 清理专用浏览器中的多余标签页，避免与人工浏览混用。 |
| `GW_NOT_AUTHENTICATED` | 502 | 连续 4 次检测到登录按钮或跳转 `accounts.google.com`。 | 申请登录租约并在专用配置文件中重新交互登录。 |
| `GW_FRESH_CHAT_REQUIRED` | 502 | 新建 `/app` 标签页已包含历史对话或非空编辑器内容。 | 确保 Chromium 不自动恢复旧标签页。 |
| `GW_SELECTION_UNAVAILABLE` | 502 | 无法打开或识别模型选择器与思考等级菜单。 | 确认 Gemini Web 界面语言为 EN 或 zh-CN，必要时更新 `selectors.json`。 |
| `GW_SELECTION_MISMATCH` | 502 | 按钮回读校验显示实际选中模型/等级与请求不符。 | 确认账号具备目标模型档位（`Carbon`/`Neon`/`Hydrogen`）权限。 |
| `GW_UNSAFE_UI` | 502 | 页面出现未预期的模态框、工具授权卡片或权限请求。 | 在专用浏览器中手动关闭弹窗；`gwm` 绝不自动点击批准按钮。 |
| `GW_PROMPT_MISMATCH` | 502 | 编辑器内容或页面记录的 `user-query` 与发送文本不完全一致。 | 瞬态 DOM 异常，chat 模式会自动重试，或检查特殊控制字符。 |
| `GW_TEMPORARY_UNAVAILABLE` | 502 | 12 秒内未能确认进入临时对话模式。 | 确认账号支持 Temporary Chat 且界面选择器匹配。 |
| `GW_TASK_UNAVAILABLE` | 502 | 原生 Tasks 切换按钮缺失、禁用或与临时对话冲突。 | 确认账号已开通 Gemini Native Tasks，或改用 `-chat-high`。 |
| `GW_TASK_INCOMPLETE` | 502 | 20 秒内未能确认原生任务成功提交。 | 先在 Gemini 历史中确认未重复创建后再重试。 |
| `GW_TASK_PERMISSION` | 502 | 原生任务暂停并请求人工接管/授权（“接管”/“允许”）。 | 前往 Gemini Web 查看任务；`gwm` 绝不自动授权工具执行。 |
| `GW_TASK_REMOTE_UNKNOWN` | — | 原生任务已提交后在本地被取消，远端状态未知。 | 在 Gemini Web 历史记录中确认远端任务最终结果。 |
| `GW_WEB_LIMIT` | 502 | 触发 Google 限流、配额横幅或 `/sorry/` 拦截页；自动写入 60 秒全槽位共享冷却。 | 等待冷却结束并降低 `GWM_SLOTS` 并发或请求频次。 |
| `GW_WEB_BLOCKED` | 502 | 上游安全策略拦截该回复。 | 调整提示词，系统不会自动重试。 |
| `GW_WEB_REFUSAL` | 502 | 模型返回已知拒答模板。 | 调整提示词，系统不会自动重试。 |
| `GW_WEB_NETWORK` | 502 | 页面出现网络错误横幅（写入 8 秒冷却，chat 模式最多自动重试 5 次）。 | 检查宿主机网络与 `GWM_PROXY_URL` 稳定性。 |
| `GW_WEB_BANNER` | 502 | Gemini Web 通用错误横幅（写入 8 秒冷却，chat 模式最多自动重试 5 次）。 | 常见为上游瞬态抖动，持续出现请检查浏览器日志。 |
| `GW_WEB_GENERATION` | 502 | 上游生成中断或未通过 `expect_json_object` 校验（chat 模式最多重试 5 次）。 | 重试或简化输出结构约束。 |
| `GW_WEB_ERROR` | 502 | 短响应正文命中已知上游错误文案（写入 8 秒冷却）。 | 检查 Gemini Web 服务状态与账号健康度。 |
| `GW_WEB_IDLE` | 502 | 页面启动超过 60 秒或非生成态停滞超过 45 秒。 | 检查 Chromium CPU/内存、代理延迟或 Xvfb 状态。 |
| `GW_RESPONSE_INCOMPLETE` | 502 | 响应为空、超过 512 KiB 或最终仍未输出合法 JSON 对象。 | 要求模型精简输出或检查 JSON 格式指令。 |
| `GW_FRAGMENT_UNACKNOWLEDGED` | 502 | 超过 24k 字符的分片未收到精确 `GEMINI_ACK_<uuid>_<n>` 确认。 | 重试或缩短输入长度（`mode=task` 不做分片）。 |
| `GW_CLEANUP_FAILED` | 502 | 创建的 CDP 标签页 12 秒内未能从 `/json/list` 消失。 | 检查 Chromium 是否卡死并视情况重启浏览器服务。 |
| `GW_INTERNAL_ERROR` | 502 | 内部异常或 `selectors.json` 无法读取。 | 运行 `gwm-py doctor` 验证包文件完整性。 |

---

## 测试与开发

```bash
# 运行 Python 单元测试、CLI、网关与防泄露卫生检查（完全离线）
cd gwm
pytest tests/ -v

# 运行 Node.js Worker 与页面逻辑单元测试
node --test tests/*.test.mjs

# 运行 Rust 核心测试（需安装 Rust 工具链）
cargo test --manifest-path rust/Cargo.toml --release
```
