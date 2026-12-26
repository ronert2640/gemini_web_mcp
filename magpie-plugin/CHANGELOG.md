# Changelog / 更新日志

## 2.1.1

- 修正 Magpie 的本机与远端绑定。密钥只需填写一次。远端账号按保存的地址路由。布尔开关不再覆盖对话模式、端口、并发和节流设置。
- 登录页支持重新检查。取消登录后清理临时会话。网关能区分登录失效、账号权限限制与普通回答中提及的错误码。
- 修复 Codex、Pi 和 agy 的接入及连续对话问题，保留 Gemini 非流式响应与长时间 SSE 流。仅在启用实验性桥接时翻译工具请求。
- 改进模型选择核验、取消任务和清理浏览器标签页的行为。控制台增加可操作的错误提示，避免刷新时覆盖尚未保存的设置。
- 控制台可逐个测试全部模型，分别显示耗时与权限提示。测试中可随时停止。
- 控制台按配置的超时时间等待长任务，避免运行时在五分钟时提前断开。返回的 JSON 不完整时显示失败。
- 提供可选的 nginx 配置。Magpie 0.1.7041 网页原有的「测试模型」按钮可逐项检查 GWM 模型，显示进度并支持停止。

## 2.1.0

### 升级须知

- 新安装的 Magpie 固定模型默认创建普通对话，**会保存到 Gemini 网页历史**。已有 `chat` 配置可继续使用临时对话。需要普通对话时，选择 `-regular` 或将默认模式设为 `regular`。独立网关仍默认使用临时对话。
- 固定模型支持 low、medium、high。发送后如遇选择器重绘，重新核对会话、提问、回答及选中档位。无法核实则报错，不自动切到 Auto 或重复发送普通对话。网页不支持 xhigh。
- Linux 根据主机和容器内存限制并发。约 4 GiB 的主机可同时提交五条请求，最多两个浏览器槽执行。Carbon 出现升级提示后，同一浏览器池 60 秒内直接返回权限错误。
- 支持在 Magpie 子页面登录。改进连接、会话恢复、进程清理及超时处理。独立的插件浏览器配置可能需要重新登录。

### Upgrade notes

- **New Magpie installations save fixed-model chats in Gemini history by default.** Existing `chat` configurations can still use temporary chat. Select a `-regular` model or set the default mode to `regular` for saved chats. Standalone gateways still default to temporary chat.
- Select low, medium or high. If the picker redraws, GWM checks the saved turn and selection before returning a result. It rejects unverifiable selections without falling back to Auto or replaying a submitted saved turn. The website does not offer xhigh.
- Linux limits active tabs using host and container memory. Five requests can queue on a 4 GiB host with two active tabs. The browser pool remembers explicit Carbon upgrade errors for 60 seconds.
- Sign in inside Magpie Web. The dedicated browser profile may require a new login. This release also improves connection setup, session recovery, process cleanup and timeout handling.

## 2.0.8

### 修复与改进

- 适配 Gemini 网页新版悬浮选模控件及二级思考等级菜单。识别 Carbon、Neon 和兼容 ID Hydrogen（网页 Helium），处理控件重绘、禁用选项及响应 DOM/Markdown 变化，修复 `GW_SELECTION_MISMATCH` 误报。无法核验选择时仍返回明确错误。
- 新增显式 `regular` 普通对话模式和 Magpie 的三个 **Saved Chat** 模型选项（`-regular`）。支持 `low`、`medium`、`high`，对话保存在网页历史；本地 MCP 和非流式 CLI 返回 `session_id` 供后续复用。`gemini-auto` 单独提供临时对话的网页自动选择。固定模型的临时对话可能重置为 Auto，暂不支持 `xhigh`。
- 普通对话在总请求预算内可恢复窗口。发送前可重试新窗口；发送后仅在已核对问题并绑定会话的情况下只读重开同一条会话，核验选择及回答，避免重复提交。
- HTTP、MCP、CLI 推理请求默认超时统一为 3600 秒，允许在配置上限内显式调整；首响应/停滞等待默认跟随请求预算，登录及短控制操作保留独立时限。修复远程 MCP 在活跃调用期间的空闲关闭及过期任务提交问题，严格拒绝非法类型的模型思考等级与模式参数。
- 更新跨平台插件元数据、模型目录、使用文档及回归测试。实际验证了五条独立会话的并发请求，涵盖三种固定模型和不同思考等级；网页选择与会话历史均参与核验。

### Fixes and improvements

- Adapt to the redesigned Gemini hover model picker, nested thinking menu and response DOM. Verify fixed selections across transient control redraws and fail closed on genuine mismatches.
- Add explicit saved regular conversations and Magpie `-regular` model choices supporting low, medium and high thinking effort. Existing model IDs retain the temporary-chat default; `gemini-auto` explicitly delegates model and effort selection to the website. Temporary fixed selections can reset to Auto; xhigh is unsupported.
- Recover ordinary-chat windows within the original request budget. Retry before submission; after submission reopen only the verified saved thread read-only, without resending the turn.
- Default inference requests to 3600 seconds across HTTP, MCP and CLI, with configurable upper limits and independent login/control deadlines. Fix active remote MCP idle shutdown and expired durable-job submission. Reject malformed mode and effort values before dispatch.
- Update plugin metadata, documentation and regression coverage. Live validation covered five concurrent requests across independent saved sessions with three fixed models and different thinking levels; verification uses the visible web UI and saved history.
