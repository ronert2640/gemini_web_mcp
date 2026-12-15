# `gwm-magpie-plugin` — `gemini-web-mcp` for Magpie

> **GitHub 源码与文档 / Source & Docs**：[https://github.com/ronert2640/gemini_web_mcp](https://github.com/ronert2640/gemini_web_mcp)

<p align="center">
  <img src="./docs/architecture.svg" alt="gemini-web-mcp Architecture" width="100%" />
</p>

```text
[ Google Gemini Web 网页版 ]  <── 本机回环 CDP ──>  [ 纯 Rust gwm 单二进制 ]  <── 标准接口 ──>  [ Magpie / Claude Code / Codex / Pi / OpenCode ]
  真实 Chrome 手工登录                                 内置随包发布 · 轻量免依赖                  一键选模型直接使用网页版额度
  零 Cookie 抽取 · 无封号风险                          一键弹窗登录 · 掉线自动提醒
```

---

## 解决什么问题？ / Why This Plugin?

1. **直接复用 Gemini Web 额度** — 把你已有的 Google Gemini 网页版订阅额度（`Gemini 4 Carbon` / `Neon` / `Hydrogen`）直接接入 Magpie，供 Claude Code、Codex、Pi、OpenCode、Cursor 等各类 AI 编程工具调用。
2. **纯 Rust 架构，极致轻量化** — 核心引擎由纯 Rust 单一二进制驱动并随插件内置打包，下载即用，无需额外安装 Go / Python / Camoufox 等重型运行时，内存占用极低。
3. **纯真实网页登录，零封号风险** — 与逆向私有接口或手动 F12 粘贴 Cookie 的方案不同，本插件只通过本机回环控制你自己的真实 Chrome 浏览器并弹出网页手工登录：**不抽取、不上传、不存储任何浏览器 Cookie**，行为与真人使用网页版完全一致。

> **English Summary**
> - **Reuse Gemini Web Quota Directly**: Use your existing Gemini Web subscription (`Gemini 4 Carbon` / `Neon` / `Hydrogen`) in Magpie across Claude Code, Codex, Pi, OpenCode, and Cursor.
> - **Lightweight Pure-Rust Architecture**: Powered by a bundled single-binary Rust engine (`gwm`). Works offline right after install with tiny memory footprint and zero external runtimes.
> - **Pure Web Sign-In, Zero Ban Risk**: Unlike reverse-engineered API / cookie-paste plugins, sign-in happens manually inside a dedicated real Chrome browser — zero cookie extraction, zero private-API spoofing.

---

## 3 步快速上手 / Quick Start

1. **安装插件**：在 Magpie 插件市场搜索并安装 **`gwm-magpie-plugin`**（内置二进制，零额外依赖）。
2. **一键网页登录**：在 Magpie 进入 **Providers（供应商）→ gemini-web-mcp → 登录（Sign in）**，选择第 1 项 **「弹出网页登录 Google 账号（推荐）」**，在弹出的页面中输入 Google 账号密码后关闭页面，Magpie 会自动变为 **已登录（signed in）**。
3. **选用模型 & 状态管理**：
   - 在 Magpie 中直接选用 `gwm-magpie-plugin/gemini-4-*` 模型即可对话；
   - 登录态自动监测：若网页会话过期，Magpie 会自动标红提示 **「需要重新登录（Sign-in required）」** 并提供一键 **「重新登录（Sign in again）」**；
   - 需要切换或清除登录状态时，在 Magpie **Usage（用量）→ gemini-web-mcp** 卡片上点击 **「清除登录状态（Clear Google Sign-In）」** 即可一键清空。

---

## 差异化与隐私声明 / Marketplace Notes

- **与 `magpie-gemini-web` 的区别**：`magpie-gemini-web` 基于逆向接口与粘贴 Cookie（及 AI Studio）；`gwm-magpie-plugin` 专注 **真实 Chrome 手工网页登录 + 纯 Rust 单二进制**，主打零 Cookie 抽取、零抓包上手与账号安全。两者共享同一 Google Gemini Web 账号额度池。
- **隐私与安全**：本插件仅在 `127.0.0.1` 回环地址运行，不申请任何额外的 Magpie 数据读取权限，不读取任何 Magpie 密钥文件或浏览器 Cookie，仅在独立 `0600` 数据目录保存本机运行状态。

## 源码与本地打包 / Source & Development

- **GitHub 仓库 / Repository**：[https://github.com/ronert2640/gemini_web_mcp](https://github.com/ronert2640/gemini_web_mcp)
- **问题反馈 / Issues**：[https://github.com/ronert2640/gemini_web_mcp/issues](https://github.com/ronert2640/gemini_web_mcp/issues)

```bash
node --test test/*.test.mjs
npm run pack:local   # 将本机编译好的 Rust gwm 二进制打入 bin/ 并生成 .tgz
```
