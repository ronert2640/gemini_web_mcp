# `gemini-web-mcp` (`@arnoldluo/gemini-web-mcp`)

> 直接复用你的 Google Gemini Web 订阅额度，在 Magpie 中获得轻量、多路并发、100% 本地化的 Gemini 4 模型体验。
> Reuse your Google Gemini Web subscription directly in Magpie — lightweight, multi-tab concurrent, and 100% local.

[更新日志 / Changelog](./CHANGELOG.md)

## Architecture / 原理架构

```text
+-----------------------------------------+
|   Magpie / Claude Code / Codex / Pi     |
+--------------------+--------------------+
                     | OpenAI / Anthropic / Gemini local API
                     | (127.0.0.1:14330, prompts stay local)
                     v
+-----------------------------------------+
|    gwm  (Single Rust Binary Engine)     |
|  - 5-Tab Concurrent Pool + Warm Tabs    |
|  - Anti-Ban Pace, Jitter & 429 Cooldown |
|  - >24KB Single-File Upload + Retries   |
+--------------------+--------------------+
                     | Local Chrome CDP (127.0.0.1:29329)
                     | Real browser sign-in, zero cookie export
                     v
+-----------------------------------------+
|       Google Gemini Web (Chrome)        |
|    Carbon  /  Neon  /  Hydrogen (4.x)   |
+-----------------------------------------+
```

<p align="center">
  <img src="./docs/architecture.svg" alt="gemini-web-mcp Architecture" width="100%" />
</p>

---

## Why `gemini-web-mcp` / 核心优势

- **纯 Rust 单二进制、极致轻量 / Lightweight Pure-Rust Binary**
  - 插件内置原生 `gwm` 单二进制，零 Python / Playwright 依赖，安装即用。
  - 严格惰性启动：未登录前不写配置、不占端口、不启后台进程。
- **免导 Cookie、真浏览器一键登录 / No Cookie Export, Direct Real Chrome Login**
  - 在 Magpie 内直接弹出交互式网页窗口登录真实 Chrome，告别手动抓包与复制 Cookie。
  - 内置登录状态实时监测（`auth.usage()`），支持一键清除/重登及多账号配置（`--authuser`）。
- **5 路并发、清晰的模型选择 / 5-Tab Concurrency & Model Selection**
  - 预热标签页池（WarmTabPool）+ 跨进程 `flock` 槽位锁，默认支持 **5 路并发请求**互不干扰。
  - 精简呈现 3 个清晰模型（`gemini-4-carbon`、`gemini-4-neon`、`gemini-4-hydrogen`）：默认走 **Temporary Chat（临时对话，不污染侧边栏历史）** 并自动跟随客户端思考等级（`reasoning_effort`）；需要保存进 Gemini 任务历史时，显式使用 `-task`（如 `gemini-4-carbon-task`）即可（旧 `-chat*` / `-high` 别名全兼容）。
  - 需要精确指定模型与思考等级时，在模型列表选择带 **(Saved Chat)** 的 `gemini-4-carbon-regular`、`gemini-4-neon-regular` 或 `gemini-4-hydrogen-regular`，再选择 `low`、`medium` 或 `high`。普通对话保存在 Gemini 网页历史记录中。原有模型 ID 仍默认使用临时对话。
  - `gemini-auto` 显式使用网页的自动模型选择与自动思考等级，仅适用于临时对话。当网页无法确认指定模型时，可主动选择此选项。
- **全链路防护与稳定性机制 / Built-in Anti-Ban & Stability Protections**
  - **智能节流与冷却**：随机请求抖动（Jitter）+ HTTP `429` / `/sorry/` 实时识别与指数级退避冷却。
  - **超长提示词稳定送达**：超过 `24KB` 自动以单文件 `.txt` 附件上传，遇瞬时生成错误自动换干净标签页同模式重试（退避 `8s / 16s / 30s`）。
  - **强校验与防泄漏**：抗缩放视口锁定（`1280x900`）、发送前模型/思考等级核验（杜绝静默降级）、实时流接口监控与自动标签页回收。
  - **隐私留在本地**：所有提示词仅走本地回环 `127.0.0.1:14330`（附带令牌保护网页控制台），绝不经第三方公网中继；本地状态文件权限 `0600`，无需额外 Magpie 权限。

---

## Quick Start / 3 步快速上手

1. 在 Magpie 插件市场安装 `@arnoldluo/gemini-web-mcp`。
2. 打开 **Providers → gemini-web-mcp → Sign in**，点击 **Interactive Web Login** 在弹出窗口中完成 Google 登录。
3. 如需固定模型与思考等级，选择相应的 **(Saved Chat)** 模型及 `low`、`medium`、`high`；临时对话可显式选择 `gemini-auto`，如需切换或清理账号，在 **Usage → gemini-web-mcp** 点击 **Clear Google Sign-In**。

---

## Comparison / 与已收录同渠道插件的区别

与 `@magpie-community/opencode-gemini-web-auth`、`gemini-mcp-bridge` 共享同一 Google Gemini Web 账号额度池，差异如下：

| Dimension / 对比维度 | `@magpie-community/opencode-gemini-web-auth` | `gemini-mcp-bridge` | `@arnoldluo/gemini-web-mcp` |
| :--- | :--- | :--- | :--- |
| **登录与驱动** | Cookie / 访客直调 HTTP 端点 | Chrome CDP (`29229`)，Node/JS 驱动 | Chrome CDP (`29329`，不冲突)，原生 Rust `gwm` + 交互式弹窗登录与失效监测 |
| **并发与模式** | 仅临时对话 | 单标签页，保存在历史记录 | **5 路并发标签页**；默认临时对话（跟随思考等级），可选 `-regular` 普通对话与 `-task` 任务模式；`>24KB` 单文件上传 + 干净标签页重试 |
| **提示词传输** | 直连 Google HTTP | 可选通过公网 `trycloudflare.com` 转发 | **100% 留在本机 `127.0.0.1:14330`**（不经公网转发提示词） |
| **本地界面** | 无 | Magpie 侧边栏页面 (`14328`) | 令牌保护本地控制台 `http://127.0.0.1:14330/`（无额外 Magpie 权限） |
| **支持平台** | 跨平台 | 跨平台 | macOS (`arm64`/`x64`) & Linux (`x64`/`arm64`) |

---

## Platform Support & Requirements / 支持平台与运行限制

- **支持系统**：仅支持 **macOS (`arm64` / `x64`)** 与 **Linux (`x64` / `arm64`)**，**暂不支持 Windows**（Windows is not supported）。
- **本地依赖**：需本机已安装 Google Chrome 或 Chromium；默认占用本地回环端口 `127.0.0.1:14330`（网关与控制台）与 `127.0.0.1:29329`（Chrome CDP）。

---

## Disclaimer & Source / 免责声明与源码

- **免责声明 / Disclaimer**：本插件为**非官方**社区项目（Unofficial Google Gemini Web bridge），通过浏览器自动化复用 Google 消费级网页服务，使用过程可能存在账号风控或服务变更风险，相关风险须由用户自行承担（account risk is the user's own responsibility）。
- **源码与维护者 / Source & Maintainer**：[https://github.com/ronert2640/gemini_web_mcp](https://github.com/ronert2640/gemini_web_mcp)（GitHub `ronert2640` 与 npm `arnoldluo` 为同一维护者；问题反馈请提交至 [Issues](https://github.com/ronert2640/gemini_web_mcp/issues)）。
