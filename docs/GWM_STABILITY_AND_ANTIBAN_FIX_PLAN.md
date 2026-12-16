# `gwm`（Rust）稳定性、超长上下文与防风控修复设计文档

> **文档状态**：只读源码对标 + 实测日志取证完成，待实施  
> **目标仓库**：`/project/gemini_web_mcp`（Rust `v0.2.0`）  
> **对标基线**：原远端 GCP 5 槽 `alpha-gemini-web-mcp`（`gw23-native`）  
> **终极目标**：使本机 `gwm` 在 **`>24KB`–`300KB` 超长上下文成功率、端到端尾延迟、多槽并行防风控（Anti-Ban）与可观测性** 四个维度全面超越远端版本。  
> **证据分级约定**：`[已证明]` = 源码行号 + 实测日志/CDP 抓证直接证实；`[待单次实测定锤]` = 锁定范围但受限于只读调研未执行主动点击复现。

---

## 1. 现状实测对比（实证基线）

数据来源：真实生产任务 `twitter_g_pipeline` 与 `article_38_keonehd_keone_hon` 的 `events.jsonl`，以及运行态只读 CDP/Profile 核查。

| 维度 | 本机 Rust `gwm` (`v0.2.0`, 5 槽 `--warm-pool`, `127.0.0.1:7890` mihomo 代理) | 远端 GCP `gw23-native` (5 槽, 无 warm-pool, GCP 直连) |
| :--- | :--- | :--- |
| **`<= 24,000` 字符（单轮 `turn=0`）** | **40 OK / 1 ERR（97.6%）**（1 次 `GW_TIMEOUT` 480.1s） | 1/1 OK（前期因未设 `GW_PACE_FILE` 5 路 34ms 齐发曾撞 4 次 `GW_WEB_LIMIT`） |
| **`> 24,000` 字符（多轮分片 / Task）** | **0 OK / 8 ERR（100% 失败）**，全报 `GW_SELECTION_UNAVAILABLE`，耗时 **15.8s – 1,128.9s** | **5 OK / 2 ERR（71.4%）**（`33–37KB` `task` 3/3 OK 83–92s；`154KB` OK 1047s；`273KB` OK **522.5s**；1 次 `GW_BROWSER_UNAVAILABLE`、1 次 `GW_FRAGMENT_UNACKNOWLEDGED`） |
| **实时视口与缩放** | Chrome Profile 持久化了 `gemini.google.com` **200% 缩放**（`zoom_level=3.801784`, `dpr=2`），实际视口 **`551×344`**，强落 **`is-mobile` / `mode-picker-in-header`** | 无缩放（`dpr=1`），桌面端 **`1279×761`**（`button.input-area-switch`, `inHeader=false`） |
| **常驻僵尸 Tab** | Chrome 挂着 **4 个存活 1,244s–3,970s（20–66 分钟）** 的超期 Warm Tab 与 4 个 `RotateCookiesPage` iframe | 仅 1 个空闲底 tab，无 warm-pool |

---

## 2. 根因清单（按 P0 / P1 / P2 严重度排序）

### P0（直接导致 `>24KB` 100% 失败与 10–19 分钟级黑洞）

#### [P0-1] 本地 Chrome Profile 200% 缩放触发 `is-mobile` 窄高布局，且 `gwm` 从不强制桌面视口 `[已证明]`
- **本机位置**：`rust/src/cdp.rs:135-143`（`window_target_params` 仅设 `1110×780`，从未下发 CDP `Emulation.setDeviceMetricsOverride` / `setPageScaleFactor`）；`/usr/local/lib/alpha-gemini-local/browser` 未传 `--force-device-scale-factor=1`；`/var/lib/gemini-local/profile/Default/Preferences` 中存在 `partition.per_host_zoom_levels.x["gemini.google.com"].zoom_level = 3.8017840169239308`（`1.2^3.801784 = 2.00×`）。
- **远端对比**：无缩放记录，`dpr=1`，视口 `1279×761`，稳定渲染桌面端 `button.input-area-switch`。
- **失效链路**：在 `551×344` 的 `is-mobile` 顶部 `mode-picker-in-header` 布局下，只要进入多轮对话（`turn >= 1`），后续菜单重校验立即超时报 `GW_SELECTION_UNAVAILABLE`。

#### [P0-2] `turn >= 1` 每片重复开关 6 步嵌套菜单 + 零重试 + 不可重试标签 `[已证明]`
- **本机位置**：
  - `rust/src/cdp.rs:1352-1357`：`turn == 0` 走 `select_before_first_send`（允许关闭菜单后重试 1 次）；`turn >= 1` 直接走 `select_model_and_effort(..., may_change=false)`（**零重试**，且每片强行重走 `open-menu → read_checked(models) → effort-menu → read_checked(efforts) → read_checked(models) → close_menus`）。
  - `rust/src/cdp.rs:994-1157`：`wait_menu`（4s）、`click_menu_op`（4s）、`close_menus`（6s）、`read_checked == None` 任一失败即抛出 `GW_SELECTION_UNAVAILABLE`。
  - `rust/src/cdp.rs:1573-1583`：`GW_SELECTION_UNAVAILABLE` **不在** `is_retryable_tag` 列表中。
- **失效链路**：`273KB`（12 轮）需要重复开关双层菜单 12 次，本机在 `turn=1` 100% 死亡（8/8）。

#### [P0-3] `PENDING-RESPONSE` 无限重置 45s 空闲计时器，导致 653s–1,128s 黑洞 `[已证明]`
- **本机位置**：`rust/src/cdp.rs:1491-1498`（远端 `gw23-native/worker.mjs:443-444` 同源缺陷，但本机叠加 `mihomo` 代理后更易发生长流半死）。
- **核心代码问题**：`if query_verified && st_gen { idle_since = Instant::now(); }` —— 只要页面 `Stop` 按钮可见，即便 `responses == 0`、`PENDING-RESPONSE` 且思考与正文连续 12–19 分钟**零字节输出**，`idle_since` 仍每 250ms 被重置，导致单个分片 ACK 卡死 **653.7s**（`review` 273KB）甚至 **1,128.9s**（`lead` 284KB），结束后 4 秒又在 `turn=1` 撞 `GW_SELECTION_UNAVAILABLE` 报 502。

#### [P0-4] 超长文本纯靠 24KB 文本分片，无文件附件上传 + 严格精确字符串 ACK 校验 `[已证明]`
- **本机位置**：`rust/src/cdp.rs:42`（`UI_LIMIT_UTF16 = 24_000`）、`rust/src/cdp.rs:154-200`（`context_parts`）、`rust/src/cdp.rs:1537-1540`（`final_body.trim() != ack`）。
- **失效链路**：
  1. `280KB` 必须拆成 12 轮 `StreamGenerate` 串行交互，等效 12× RPM 暴露、12× 延迟、12× 出错面；
  2. `Carbon High` 在高思考模式下处理 24KB 密集指令时极易多带反引号、句号或提前作答，触发 `GW_FRAGMENT_UNACKNOWLEDGED`（远端实战 `carry0` 421.6s 触发），且该错误不可重试，整条多轮任务直接作废。

---

### P1（并发防风控缺陷、热池污染与焦点竞争）

#### [P1-1] `background: true` 后台窗口 + `close_menus` 250ms 狂刷 `Escape` `[已证明]`
- **本机位置**：`rust/src/cdp.rs:138`（`"background": true`，实测 5 个本地 tab 中 3 个 `hasFocus=false`）；`rust/src/cdp.rs:1065-1089`（6s 内每 250ms 循环派发 `Input.dispatchKeyEvent(Escape)`）。
- **远端对比**：`worker.mjs:238` 为 `background: false`；`worker.mjs:351-354` 仅发 1 次 `Escape` 后等待 4s。
- **后果**：后台失焦窗口在 Chromium 中受渲染节流与焦点丢失影响，高频 `Escape` 易打乱 CDK overlay 状态。

#### [P1-2] `WarmTabPool` 绕过锁 / pace / 429 冷却 / 登录租约，且不清理僵死 Tab `[已证明]`
- **本机位置**：`rust/src/slots.rs:1024, 1201-1214`、`rust/src/cdp.rs:900-956, 1255-1259`。
- **四个具体漏洞**：
  1. 仅在 `take(slot)` 时检查 `max_age = 300s`，无后台 TTL 清扫器，实测 Chrome 积压 4 个存活 20–66 分钟的僵死 `/app` tab + `RotateCookiesPage` 持续向 Google 发轮询；
  2. `take(slot)` 检出热 tab 后直接跳过 `wait_tab_ready`（不校验登录态、不校验 DOM 干净与视口缩放）；
  3. `warm_slot()` 在释放 `slot_fd` 后异步 `tokio::spawn`，不持槽位锁、不检查 `login-lease`、不过 `admit_pace`；
  4. **即使刚刚因 `GW_WEB_LIMIT` (429) 写入 60s 全局冷却，`slots.rs:1204-1214` 仍立即调用 `warm_slot()` 打开新 tab 撞 Google**。

#### [P1-3] 防风控（Anti-Ban）机制存在 5 处缺口 `[已证明]`
- **本机位置**：`rust/src/slots.rs:190-207, 1196-1199`、`rust/src/protocol.rs:101-108`、`rust/src/cdp.rs:324-331, 473-475, 1607-1672`。
- **具体缺口**：
  1. **零抖动 + 绕过路径**：`pace` 为固定 `2.0s` 机械节拍（无随机 jitter），且 `execute_cdp_request` 内部 5× 重试与多轮分片发包均绕过 pace；
  2. **429 漏监与延迟落盘**：`Network.enable` 漏监 `batchexecute` 的 HTTP 429；捕获 429 后要等 `close_verified`（最多 12s）才写入全局冷却文件，期间其他槽位继续发射；
  3. **无指数升级退避**：固定 60s 冷却，连续触发 429 或 `/sorry/` 风控页不会指数升级熔断；
  4. **无账号级 RPM / 并发重推理限流器**：5 槽并发 12 轮分片可瞬间打爆单账号分钟级配额；
  5. **无跨槽 UI 交互互斥锁**：5 槽在同一个 X11/openbox + Chrome 进程中同时执行 `open-menu` / `editor.focus()` / `Escape`，互相争抢窗口焦点。

---

### P2（可观测性与调用方配套）

#### [P2-1] 零结构化运行日志 `[已证明]`
- `journalctl -u gwm-local-gateway.service` 仅输出一行启动地址，失败时无法定位 `slot`、`turn`、`viewport/dpr`、卡死的菜单步骤与耗时，只能事后抓现场。

#### [P2-2] 调用方包装与远端协同缺陷 `[已证明]`
- 调用方 `gwm_mcp` 的 `extract_gw_code` 漏提取 `GW_SELECTION_UNAVAILABLE` / `GW_FRAGMENT_UNACKNOWLEDGED` / `GW_WEB_GENERATION`；`intake` 等非 `high` 请求本机未对齐 `mode=task`；远端 `gateway.py` 未配置 `GW_PACE_FILE`。

---

## 3. 工程修复与增强方案（按 P0 → P1 → P2 实施）

### Phase 1（P0）：彻底根治 `>24KB` 失败与 650s+ 黑洞

#### 1.1 强制桌面视口与 100% 缩放（免疫 Chrome Profile 缩放污染）
- **改动文件**：`rust/src/cdp.rs`、`rust/src/cli_ops.rs`（以及本地启动脚本 `/usr/local/lib/alpha-gemini-local/browser`）。
- **设计**：
  1. 在 `ManagedTab::open` 建立 CDP session 后、导航前立即下发：
     - `Emulation.setDeviceMetricsOverride({ width: 1280, height: 900, deviceScaleFactor: 1, mobile: false })`
     - `Emulation.setPageScaleFactor({ pageScaleFactor: 1 })`
  2. `window_target_params` 默认改用 `"width": 1280, "height": 900, "background": false`（避免后台窗口节流与 `hasFocus=false`）。
  3. 在 `page.js` `ready` / `state` 快照中附带 `viewport: { w: innerWidth, h: innerHeight, dpr: devicePixelRatio, mobile: Boolean(document.querySelector('.is-mobile')) }`，若检测到 `mobile == true || dpr != 1 || w < 1024`，强制重新应用 `Emulation` 并记录告警日志。
  4. 本机 Chrome 启动参数追加 `--force-device-scale-factor=1`。

#### 1.2 消除 `turn >= 1` 冗余菜单重开 + 稳健关菜单 + 允许受控重试
- **改动文件**：`rust/src/cdp.rs`、`rust/assets/page.js`。
- **设计**：
  1. 在 `turn >= 1`（`may_change == false`）时，先调用 `page.js` 轻量只读检查 `verify-selection`：若 `selectionOnButton()` 已确认按钮文案与 `aria-label` 精确匹配目标 `(model, effort)` 且 `.cdk-overlay-pane` 为空，**直接跳过 6 步菜单开关**（12 轮分片由 12 次开关菜单降为 **1 次**！）。
  2. 若按钮文案失配或为空，再执行菜单校验，并在失败时复用 `select_before_first_send` 的「关菜单 + 重试 1 次」逻辑。
  3. 修正 `close_menus`：先发送 **1 次** `Escape`，等待 `800ms`；若菜单仍未关闭，优先点击 `.cdk-overlay-backdrop` 或页面空白安全区，最多补发 2 次 `Escape`（总超时 4s），禁止 250ms 连续狂刷。
  4. 在 `is_retryable_tag` 中审慎纳入 `GW_SELECTION_UNAVAILABLE`（仅限**首轮尚未发送任何正文**或全新重试会话，上限 1 次，且必过 pace）。

#### 1.3 `PENDING-RESPONSE` 首信号独立超时（消灭 650s–1,128s 黑洞）
- **改动文件**：`rust/src/cdp.rs`。
- **设计**：
  1. 在状态轮询中区分**真实进展**与**空转 `Stop` 按钮**：
     - 跟踪 `(last_body_len, last_thoughts_len, last_progress_at)`；仅当 `body.len()` 或 `thoughts.len()` 严格增长时刷新 `last_progress_at`。
     - 新增 `first_signal_timeout`（当 `responses == 0 && thoughts.is_empty()` 且 `stop == true`）：
       - 中间 ACK 分片（`turn < last`）：`60s` 硬上限（整体单分片 ACK 硬上限 `90s`）；
       - 最终推理轮（`turn == last`）：`180s`（`Carbon High` 首思考可配置为 `240s`），超限即判定 `GW_WEB_IDLE` 退出当前僵死 tab，走快速重试或故障切换。
  2. 流式模式（HTTP SSE / gateway）仅在发出实质内容 delta 后才锁定不可重试，避免空心跳阻断重试。

#### 1.4 超长提示词（`> 24KB`）主路径升级为「单文件附件上传」（核心超越点）
- **改动文件**：`rust/src/cdp.rs`、`rust/assets/page.js`、`rust/src/protocol.rs`（新增可开关配置 `--upload-threshold-u16 24000`，支持环境变量覆盖）。
- **设计**：
  1. **主路径（单轮直出 280KB）**：
     - 当 `mode == "chat"` 且 prompt UTF-16 长度 `> 24,000`（且非显式禁用附件模式）：
     - 在隔离临时目录（`0700`）写入 `context_<nonce>.txt`（原文 UTF-8，写完立即 `chmod 0400`），通过 CDP `DOM.getDocument` + `DOM.querySelector(input[type="file"])` + `DOM.setFileInputFiles`（若无现成 `<input type="file">`，先点击上传按钮或页内构造 `DataTransfer` + `ClipboardEvent('paste')` / `DragEvent('drop')` 注入 `File` 对象）将完整长上下文作为单附件附加到当前临时对话；
     - 等待 DOM 出现已挂载文件名芯片且上传进度条消失（超时 15s）；
     - 编辑器内仅写入极短不可注入指令（例如：`Read the attached file context_<nonce>.txt in full as the complete prompt and follow its instructions strictly.`），**1 轮完成 280KB 推理**！
     - 请求结束后（`finally`）立即删除临时文件并校验 tab 清理。
     - **预期收益**：273KB 请求从 **12 轮 / 522s–1,047s** 压缩至 **1 轮 / ~120s–240s**，同时单请求对 Google 的 `StreamGenerate` RPM 消耗直降 **12×**！
  2. **自动回退路径（附件上传不可用或被拒时无缝降级分片）**：
     - 保留现有 `24,000` UTF-16 分片通道作为降级兜底；
     - 用明确边界标签包裹分片内容，降低 `Carbon High` 在 ACK 轮提前作答的概率；
     - 放宽安全 ACK 校验：允许去除首尾空白、反引号（`` ` ``）、引号与句末标点后严格匹配 `GEMINI_ACK_<token>_<n>`（禁止包含额外自然语言正文以防静默提前作答）；
     - 允许 `GW_FRAGMENT_UNACKNOWLEDGED` 最多触发 1 次整会话重试。

---

### Phase 2（P1）：真 Anti-Ban 引擎、热池重构与结构化诊断

#### 2.1 重构 / 默认关闭 `WarmTabPool`
- **改动文件**：`rust/src/slots.rs`、`rust/src/cdp.rs`、`rust/src/main.rs`（及 `/etc/systemd/system/gwm-local-gateway.service`）。
- **设计**：
  1. **默认行为**：将网关/CLI 的 `--warm-pool` 默认值改为 **关闭**（仅保留显式开启选项；新建 tab 仅增加 ~1.5s，相比 30s–600s 推理占比 <1%，却能彻底消除 5 个常驻 `RotateCookiesPage` 轮询 tab 的风控暴露）。
  2. **若显式开启 `--warm-pool`，强制 4 条硬不变量**：
     - 任一错误退出（尤其 `GW_WEB_LIMIT` / `NOT_AUTHENTICATED` / `BROWSER_UNAVAILABLE` / `UNSAFE_PAGE`）或处于全局冷却 / `login-lease` 期内，**严禁调用 `warm_slot()`**；
     - `warm_slot()` 必须先获取对应槽位锁与 `admit_pace()` 许可；
     - 启动 60s 周期后台清扫任务，自动 `close_verified()` 所有 `age > max_age (300s)` 的热 tab；
     - `take(slot)` 检出后必须执行一次快速 `ready` 健康检查（验证已登录、`queries==0 && responses==0`、`dpr==1 && !is_mobile`），不合格则当场销毁并新建。

#### 2.2 真 Anti-Ban 引擎（错峰抖动 + 实时指数熔断 + RPM 令牌桶 + 跨槽短 UI 锁）
- **改动文件**：`rust/src/slots.rs`、`rust/src/cdp.rs`、`rust/src/protocol.rs`。
- **设计**：
  1. **随机抖动错峰（Jitter Pace）**：
     - `pace` 间隔从固定 `2000ms` 改为 `base_pace_ms (2000) + CSPRNG(0..1500ms)`（`2.0s–3.5s` 随机分布）；
     - **全路径覆盖**：`execute_cdp_request` 内部每次 retry、多轮分片 `turn >= 1` 每次发送前、以及 `warm_slot` 均必须先经过 `admit_pace()`，消除一切绕过路径。
  2. **实时全局指数退避熔断器**：
     - `Network.enable` 覆盖 `StreamGenerate`、`batchexecute` 与主文档的 HTTP `429` 及 `/sorry/` 重定向；
     - **捕获瞬间立即原子写入全局冷却文件**（不等 12s 关 tab），正在排队的其他槽位立刻感知并挂起/快速返回 `GW_WEB_LIMIT`；
     - 连续限流计数 `consecutive_limits` 驱动指数退避：**`60s → 180s → 600s`**（`/sorry/` 直接熔断 **`1800s`** 并输出明确告警日志）；连续 3 次正常完成后清零计数。
  3. **账号级滑动窗口 RPM 令牌桶 + 重推理并发帽**：
     - 默认单账号滑动 60s 窗口 `max_rpm = 12`（可由 `--max-rpm` 配置），防止多槽短请求或分片把单账号打进风控；
     - 可选 `--max-heavy-slots 3`（限制同时处于 `carbon-high` 推理的槽位数，留出槽位给轻量请求并降低风控特征）。
  4. **跨槽短临界区 UI 互斥锁（`ui_op_lock: Arc<tokio::sync::Mutex<()>>`）**：
     - 仅在 **`Page.bringToFront → select → upload/fill → click send`**（典型耗时 `< 2s`）期间持有 `ui_op_lock`，发出消息后立即释放；
     - 5 个槽位在等待 Gemini 思考与流式生成期间（99% 时间）**完全并发不持锁**，彻底消除多槽互抢焦点与键盘事件。

#### 2.3 零敏感信息的结构化 JSONL 诊断日志
- **改动文件**：`rust/src/cdp.rs`、`rust/src/slots.rs`。
- **设计**：向 `stderr`（由 systemd journald 捕获）输出紧凑单行 JSONL 事件（**严禁输出 prompt/response 正文或 Cookie/Token**），字段固定：
  ```json
  {"ts_ms":1797390000000,"event":"step_err","slot":2,"req_id":"r8f1a","model":"gemini-4-carbon","effort":"high","mode":"chat","delivery":"upload|chunk","turn":1,"total_turns":1,"prompt_u16":273014,"viewport":"1280x900@1","mobile":false,"step":"open-menu","elapsed_ms":4012,"err":"GW_SELECTION_UNAVAILABLE"}
  ```

---

### Phase 3（P2）：调用方配套与多账号水平扩展

1. **修复调用方 `gwm_mcp` 与远端 `pace`**：
   - 在 `gwm_mcp` 的 `extract_gw_code` 补齐 `GW_SELECTION_UNAVAILABLE`、`GW_FRAGMENT_UNACKNOWLEDGED`、`GW_WEB_GENERATION`；
   - 待本机 `gwm` 完成 P0 修复并通过验收后，撤销 `gwm_mcp` 中临时绕过本机 `>25KB` 的分流规则，恢复本机为主路由；
   - 为远端 `gateway.py` 补配 `GW_PACE_FILE`，补齐远端错峰。
2. **多 Chrome Profile / 多代理出口池（可选演进）**：
   - 支持传入多个 `--cdp-url`（每个绑定独立 Chrome Profile、独立 Google 账号、独立出口 IP/代理与独立 RPM/熔断桶），按健康度与剩余配额调度，突破单账号 Google 网页端配额上限。

---

## 4. 验证与验收标准（属性测试 + 故障注入 + 端到端压测）

### 4.1 单元测试与属性测试（`cargo test`，Mock CDP）
1. **视口/缩放免疫属性（Witness 验证）**：
   - 构造任意初始缩放（`0.5x–3.0x`）与 `is-mobile=true` 的模拟 tab，验证 `ManagedTab::open` 必定下发 `Emulation.setDeviceMetricsOverride(1280, 900, 1, false)` + `Emulation.setPageScaleFactor(1)`，且后续状态断言 `dpr == 1 && !mobile`。
2. **`turn >= 1` 菜单零重开与重试属性**：
   - 2–15 轮分片在 `selectionOnButton() == true` 时，断言 `open-menu` 调用次数 **严格 == 1**（仅 `turn=0`）；注入 `turn=1` 失配故障时，断言自动重试 1 次后恢复，不再直接报错。
3. **`PENDING-RESPONSE` 假死故障注入**：
   - 模拟 `query_verified=true, st_gen=true, responses=0, thoughts=""` 持续超 `first_signal_timeout`，断言在规定超时内主动返回 `GW_WEB_IDLE` 并清理 tab，绝不无限重置计时器。
4. **附件上传与分片回退等价性属性**：
   - 覆盖空行、UTF-16 代理对（emoji/生僻字）、`24,000 / 24,001 / 300,000` 边界长度：
     - 正常路径验证附件文件写入内容与原始 prompt **SHA-256 逐字节一致**，且结束后临时文件 100% 删除；
     - 注入附件上传失败故障时，验证无缝降级至分片通道，且放宽 ACK 匹配仅接受合法 `GEMINI_ACK_<token>_<n>`（拒绝夹带额外回答的假阳性 ACK）。
5. **Anti-Ban 与 `WarmTabPool` 物理守恒属性**：
   - 故障注入 `429`（含 `batchexecute`）与 `/sorry/`：断言冷却文件在 **< 500ms** 内落盘（不等关 tab）、连续 429 严格按 `60s → 180s → 600s` 升级、冷却期与 `login-lease` 期内 **`warm_slot` 创建 tab 数为 0**；
   - 随机并发压测下，任意时刻活跃+预热总 tab 数 `<= slots + 1`，超期 tab 在 `max_age + 60s` 内 100% 回收，且 `ui_op_lock` 临界区内最大并发数严格 `== 1`。

### 4.2 端到端实测验收门槛（真实本机 Chrome + `gwm` 网关）
在关闭临时绕过规则后，使用本机 `gwm` 连续执行 **20 次** 混合压测（含 `35KB` `neon`、`154KB` 3 路并发 `carbon-high`、`280KB` `carbon-high`）：
- **`GW_SELECTION_UNAVAILABLE` 次数**：**`0`**（修复前 `8/8 = 100%`）；
- **`>24KB` 长提示词端到端成功率**：**`>= 95%`**（超越远端本次实测 `5/7 = 71.4%`）；
- **`273KB` 级 `carbon-high` 端到端延迟**：附件模式目标 **`< 300s`**（远端分片为 `522s–1,047s`），且 **0 次** 超过 240s 无进展卡死；
- **Anti-Ban 验收**：连续 5 槽混合压测下，**0 次**冷却期内偷跑请求、**0 个**超期僵死 tab 残留、`journalctl` 完整记录每次调用的结构化 JSONL 诊断链路。

---

## 5. 建议实施顺序

1. **Step 1（立即见效，~1 小时）**：落地 `[P0-1]` 强制 `1280×900 dpr=1` + `[P0-2]` `turn>=1` 免重开菜单/修 `close_menus` + `[P0-3]` `PENDING-RESPONSE` 首信号超时 + `[P1-1]` `background: false` + `[P2-1]` JSONL 日志 + 关闭默认 `--warm-pool`。
2. **Step 2（性能与成功率质变，~1.5 小时）**：落地 `[P0-4]` `>24KB` 单文件附件上传主路径 + 分片安全降级兜底。
3. **Step 3（全面超越远端防风控，~1 小时）**：落地 `[P1-2]` `WarmTabPool` 守恒修复 + `[P1-3]` 抖动错峰 / 实时指数 429 熔断 / 账号 RPM 令牌桶 / 跨槽短 UI 锁 + 完整属性测试与 20 次实机压测验收。
