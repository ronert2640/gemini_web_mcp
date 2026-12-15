# `@arnoldluo/gemini-web-mcp` — `gemini-web-mcp` for Magpie

> **Unofficial / 非官方声明**：本插件为非官方 Google Gemini 网页端桥接工具，自动化消费级网页存在 Google 账号风险，请自行评估并承担风险。
> **支持平台 / Platforms**：**macOS (`arm64` / `x64`)** 与 **Linux (`x64` / `arm64`)**；**暂不支持 Windows**。
> **维护者与源码 / Maintainer & Source**：npm 发布者 `arnoldluo` 与 GitHub 仓库作者 `ronert2640` 为同一维护者，源码与 CI 构建溯源见 [https://github.com/ronert2640/gemini_web_mcp](https://github.com/ronert2640/gemini_web_mcp)。

<p align="center">
  <img src="./docs/architecture.svg" alt="gemini-web-mcp Architecture" width="100%" />
</p>

```text
[ Google Gemini Web 网页版 ]  <── 本机回环 CDP :29329 ──>  [ 纯 Rust gwm 单二进制 ]  <── 本机回环 :14330 ──>  [ Magpie / Claude Code / Codex / Pi / OpenCode ]
  真实 Chrome 手工登录                                        5 槽位并发暖池 · 免外部依赖                   21 变体（原生 Tasks + 临时对话思考强度）
  不抽取 Cookie · 账号风险自负                                按需启动 · 掉线自动提醒                       提示词全程不经过任何公网隧道
```

---

## 核心特性 / Highlights

1. **直接复用 Gemini Web 额度** — 将已有的 Google Gemini 网页版订阅额度（`Gemini 4 Carbon` / `Neon` / `Hydrogen`）接入 Magpie，供 Claude Code、Codex、Pi、OpenCode、Cursor 等 AI 编程工具调用。
2. **纯 Rust 单二进制 + 5 槽位并发暖池** — 随包内置 macOS/Linux 4 平台纯 Rust `gwm` 单二进制（免装 Python/Playwright），使用独立 `127.0.0.1:29329` 回环 CDP 端口与 5 槽位 `flock` 并发标签页池，支持请求节流与按需懒启动（未登录时不写配置、不占端口、不跑后台探测）。
3. **真实 Chrome 手工网页登录，提示词全程本地回环** — 通过本机独立 Chrome 弹出网页手工登录，不抽取/不存储任何浏览器 Cookie；提示词仅在 `127.0.0.1:14330` 本地流转，不经公网隧道传输。

---

## 与已收录同渠道插件的区别 / Differences from Existing Gemini Web Plugins

本插件与以下两个已收录的同渠道插件 **共享同一 Google Gemini Web 账号额度池**，但在架构、协议路径与交互方式上不同：

| 对比维度 | `@magpie-community/opencode-gemini-web-auth` (`gemini-web`) | `gemini-mcp-bridge` | `@arnoldluo/gemini-web-mcp` (`gemini-web-mcp`) |
| :--- | :--- | :--- | :--- |
| **登录与调用路径** | 直接调用 Gemini 内部 `StreamGenerate` HTTP 接口（Cookie / 访客） | Node/JS 驱动本机 Chrome CDP（`127.0.0.1:29229`），对话进入历史 | **纯 Rust 单二进制 (`gwm`)** 驱动本机 Chrome CDP（**独立端口 `127.0.0.1:29329`**，零端口冲突），不抽取 Cookie |
| **并发与模式支持** | 临时对话单次请求 | 单标签页历史对话 | **5 槽位并发暖池标签页** + **21 个模型/模式变体**，同时支持 **原生 Gemini Tasks (`-task`)** 与 **临时对话显式思考强度 (`-chat-high` / `-chat-med` / `-chat-low`)** |
| **提示词隐私与隧道** | 直连 Google | 可选 MCP 模式会将完整提示词通过公网 `trycloudflare.com` URL 给 Google 拉取 | **提示词 100% 仅走本机回环 `127.0.0.1:14330`**，绝不经公网隧道发送提示词（可选 `cloudflared` 仅用于无头 CLI 远程登录） |
| **Magpie 集成体验** | Magpie 原生供应商 | 独立侧边栏控制台（`127.0.0.1:14328`） | **无独立侧边栏、零额外权限**；按需懒启动，原生集成一键网页登录弹窗、`auth.usage()` 掉线提醒与一键 `Clear Google Sign-In` |
| **支持平台** | 跨平台 | 跨平台 | **仅支持 macOS (`arm64`/`x64`) 与 Linux (`x64`/`arm64`)，不支持 Windows** |

> **English Summary**: Unofficial Google Gemini Web bridge (account risk is your own; macOS arm64/x64 & Linux x64/arm64 only — Windows is not supported). Shares the same Google Gemini Web quota pool with `@magpie-community/opencode-gemini-web-auth` and `gemini-mcp-bridge`. Unlike `opencode-gemini-web-auth` (direct HTTP `StreamGenerate` via cookies/guest in temporary chats) and `gemini-mcp-bridge` (single-tab Node/JS bridge on `14328`/`29229` with a sidebar console and optional public `trycloudflare.com` MCP prompt tunnel), `@arnoldluo/gemini-web-mcp` bundles a pure-Rust single binary (`gwm`) with 5 concurrent `flock`-locked warm Chrome tabs on `127.0.0.1:29329`, exposes 21 variants covering both native Gemini Tasks (`-task`) and Temporary Chat with explicit thinking effort (`-chat-high`/`-med`/`-low`), keeps all prompts strictly on loopback `127.0.0.1:14330` (never over a public tunnel), starts lazily only after sign-in or first request, and integrates natively into Magpie without a sidebar page.

---

## 3 步快速上手 / Quick Start

1. **安装插件**：在 Magpie 插件市场搜索或输入 **`@arnoldluo/gemini-web-mcp`** 一键安装（内置 macOS/Linux 二进制，零额外依赖）。
2. **一键网页登录**：在 Magpie 进入 **Providers（供应商）→ gemini-web-mcp → 登录（Sign in）**，选择第 1 项 **「弹出网页登录 Google 账号（推荐）」**，在弹出的页面中输入 Google 账号密码后关闭页面，Magpie 会自动变为 **已登录（signed in）**。
3. **选用模型 & 状态管理**：
   - 在 Magpie 中直接选用 `gemini-web-mcp/gemini-4-*` 模型即可对话；
   - 登录态自动监测：若网页会话过期，Magpie 会自动标红提示 **「需要重新登录（Sign-in required）」** 并提供一键 **「重新登录（Sign in again）」**；
   - 需要切换或清除登录状态时，在 Magpie **Usage（用量）→ gemini-web-mcp** 卡片上点击 **「清除登录状态（Clear Google Sign-In）」** 即可一键清空。

---

## 隐私与安全 / Privacy & Security

- 本插件仅在 `127.0.0.1` 回环地址运行（默认网关端口 `14330`，默认 CDP 端口 `29329`），未登录前不创建任何配置文件、不监听端口、不执行后台探测。
- 不申请任何额外的 Magpie 数据读取权限，不读取任何 Magpie 密钥文件或浏览器 Cookie，仅在独立 `0600` 数据目录保存本机运行状态。

## 源码与本地打包 / Source & Development

- **GitHub 仓库 / Repository**：[https://github.com/ronert2640/gemini_web_mcp](https://github.com/ronert2640/gemini_web_mcp)（维护者 `ronert2640` / npm `arnoldluo`）
- **问题反馈 / Issues**：[https://github.com/ronert2640/gemini_web_mcp/issues](https://github.com/ronert2640/gemini_web_mcp/issues)

```bash
node --test test/*.test.mjs
npm run pack:local   # 将本机编译好的 Rust gwm 二进制打入 bin/ 并生成 .tgz
```
