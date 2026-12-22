# Changelog / 更新日志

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
