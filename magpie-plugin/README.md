# `gemini-web-mcp` (`@arnoldluo/gemini-web-mcp`)

> 直接复用你的 Google Gemini Web 订阅额度，在 Magpie 中获得轻量、多路并发、本地浏览器驱动的 Gemini 4 模型体验。
> Reuse your Google Gemini Web subscription directly in Magpie — lightweight, multi-tab concurrent, using your browser.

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
- **免导 Cookie、浏览器登录 / No Cookie Export, Direct Real Chrome Login**
  - 在 Magpie 内直接弹出交互式网页窗口登录真实 Chrome，告别手动抓包与复制 Cookie。
  - 内置登录状态实时监测（`auth.usage()`），支持一键清除/重登及多账号配置（`--authuser`）。
- **模型选择与并发**
  - 新安装默认使用 `regular`。三个固定模型会创建保存到 Gemini 历史的普通对话。已有 `chat` 配置继续使用临时对话，网页可能在回答后重置为 Auto。可在控制台更改默认模式，或直接选 `-regular`。
  - 可选 `low`、`medium`、`high`，不支持 `xhigh`。Carbon 权限以网页为准，收到明确的升级提示后，同一浏览器池 60 秒内直接返回 `GW_MODEL_UPGRADE_REQUIRED`。
  - Linux 按内存限制同时运行的标签页，默认上限 5。约 4 GiB 的主机最多同时执行两路，其余请求排队。
  - `gemini-auto` 显式使用网页的自动模型选择与自动思考等级，仅适用于临时对话。当网页无法确认指定模型时，可主动选择此选项。
- **全链路防护与稳定性机制 / Built-in Anti-Ban & Stability Protections**
  - **智能节流与冷却**：随机请求抖动（Jitter）+ HTTP `429` / `/sorry/` 实时识别与指数级退避冷却。
  - **长上下文**：超过 24,000 个 UTF-16 单元默认使用单个 `.txt` 附件。上传成功不保证模型读到全文。2026-12-24 在 Gemini 网页直接上传 617,755 字节的英文文本，Neon High 报告只读到约 384 KiB 处。此值是一次实测，不能作为通用上限。
  - **选模重试**：首次提交前若网页选项与请求不一致，GWM 会在总超时和重试次数内自动换窗口重试。发送后若网页切回 Auto 且无法核实选择，将返回 `GW_SELECTION_MISMATCH`，不会为恢复选模重复发送或把临时请求转存到历史记录。
  - Magpie 插件在首个数据帧前检查最多 8 KiB。若首帧报告 `GW_SELECTION_MISMATCH` 或 `GW_MODEL_UPGRADE_REQUIRED`，或网关用 HTTP 502 标明上述错误，插件向 Magpie 返回 HTTP 400 并保留错误码，避免上层自动重发。等待期间的心跳会延后转发。已开始输出的流保持原样。
  - **强校验与防泄漏**：抗缩放视口锁定（`1280x900`）、发送前模型/思考等级核验（杜绝静默降级）、实时流接口监控与自动标签页回收。
  - **数据去向**　插件通过本地浏览器把提示词和附件发给 Google Gemini。普通对话会保存在账号历史中。使用远程网关时，请求也会经过该网关。

---

## Quick Start / 3 步快速上手

1. 在 Magpie 插件市场安装 `@arnoldluo/gemini-web-mcp`。
2. 打开 **供应商 → gemini-web-mcp**，选择 **在 Magpie 网页内登录**。浏览器将打开同一 Magpie Web 地址下的 **GWM 登录** 页面。弹窗被拦截时可从侧边栏打开该页面。登录期间保持原授权页打开，完成后由 Magpie 自动绑定账号。
   - 插件使用 Magpie 的页面代理，登录进程临时监听回环端口 14332。插件的 `page/` 目录需可写，以便创建和清理权限为 0600 的临时会话文件。服务端可设置 `MAGPIE_WEB_URL` 或插件选项 `web_url` 指定完整的 Magpie Web 地址。
   - 页面提示「当前没有进行中的登录」时，保留授权窗口，点「重新检查」。授权已结束时，回到「供应商」重新发起登录。
   - 若专用 Chrome 已登录，选 **本机已有登录态**，在唯一的密钥框输入 `local`。本机使用需开启「启用本机 Rust 网关」并保存。
   - 使用远端网关时，选 **远端 GWM 网关**，填写 SSH 转发后的地址（如 `http://127.0.0.1:8765/raw`）。在下一步的密码框输入网关令牌。请勿在地址中拼接凭据。
   - 再次点击会复用当前登录页。无桌面 Linux 上的独立 `gwm login` 默认使用 Cloudflare Quick Tunnel。
3. 如需固定模型与思考等级，选择相应的 **(Saved Chat)** 模型及 `low`、`medium`、`high`；临时对话可显式选择 `gemini-auto`，如需切换或清理账号，在 **Usage → gemini-web-mcp** 点击 **Clear Google Sign-In**。

**升级提示**　Magpie 新启动的浏览器使用插件数据目录内的 `browser/chrome-profile`。原有 CLI 浏览器目录保持原样。重启浏览器后可能需要在 Magpie 重新登录。清除登录时若无法连接 Chrome 或未收到完整确认，请检查浏览器再重试。

新的插件启动与更新机制会合并并发启动请求，配置变化等待正在执行的请求完成（冲突的新请求返回可重试的 `GW_BUSY`）。支持识别并安全接管具有版本验证能力的旧网关。从早期版本升级时请按界面提示完全退出并重启 Magpie。控制台支持设置请求超时上限、`pace_sec`（2–120 秒）及默认模式，测试时需明确选择模型，使用与推理相同的超时上限，默认 3600 秒。

**Magpie 网页测试。** 登录后可直接提问，无需先测试模型。资源有限时，Magpie 0.1.7041 并发测试可能在排队时耗尽单项的一分钟。启用下方可选配置后，仍然点击原来的 **测试模型**。按钮显示当前进度，可随时停止。各项使用真实的单测结果，权限不足仍会显示错误。单项本身超过一分钟仍可能超时。测试会产生实际请求，可能消耗额度并保存到历史。

<details>
<summary>管理员可选配置 · nginx 反向代理</summary>

若已使用 nginx 代理 Magpie Web，且支持 `ngx_http_sub_module`，在同一受保护的 `server` 中为首页单独使用 `location = /`。保留现有代理的鉴权、访问控制、`proxy_pass`、`proxy_set_header` 和超时设置。在此精确匹配块内加入 `include /etc/nginx/gwm-model-tests.inc;`，其中该文件是 [model-tests.nginx](docs/model-tests.nginx) 的副本。检查 `nginx -t` 后平滑重载，刷新已打开的页面。移除该 include 并重载即可撤销。不要放宽内容安全策略或开放推理端口。

此配置只匹配已核对的前端资源 `app.js?v=02dabd70db8f`，只拆分本供应商的多模型探测。单测、其他供应商和正常对话沿用原路径。前端资源改变或内联脚本被禁用时沿用 Magpie 默认行为。升级时先核对接口和停止逻辑，再决定是否继续启用。

</details>

未启用上述配置时，可右键单个模型测试，或在 GWM 控制台点击 **逐个测试全部模型**。确认后依次发送固定的短提示，保留草稿。结果显示各模型用时或错误。账号受限、登录失效或点击停止时会中止队列。单个模型需要升级时会继续下一项。

通过 GWM 接口创建普通对话时，成功的 HTTP 响应会返回 `X-GW-Session-Id`，SSE 可通过 `: gwm-session-id /app/<id>` 注释获得已核验的 ID（Gemini SSE 需显式 `X-GW-Session-Receipt: 1`）。后续用基础模型 ID、该请求头和新增消息即可继续对应历史会话。Magpie 通用接口可能不转发回执，CLI 续聊时也可能重新发送上下文。原生 worker 对同一会话的重叠写入返回 `GW_BUSY`。

---

## Comparison / 与已收录同渠道插件的区别

与 `@magpie-community/opencode-gemini-web-auth`、`gemini-mcp-bridge` 共享同一 Google Gemini Web 账号额度池，差异如下：

| Dimension / 对比维度 | `@magpie-community/opencode-gemini-web-auth` | `gemini-mcp-bridge` | `@arnoldluo/gemini-web-mcp` |
| :--- | :--- | :--- | :--- |
| **登录与驱动** | Cookie / 访客直调 HTTP 端点 | Chrome CDP (`29229`)，Node/JS 驱动 | Chrome CDP (`29329`，不冲突)，原生 Rust `gwm` + 交互式弹窗登录与失效监测 |
| **并发与模式** | 仅临时对话 | 单标签页，保存在历史记录 | 新安装默认普通对话，支持临时对话及任务。Linux 并发受内存限制，长输入整段上传。 |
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
