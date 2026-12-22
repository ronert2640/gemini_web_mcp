# `gwm` v2.0.2 实战复盘审计报告与配置/可靠性改造 RFC

> 2026-12-23 配置更新：当前默认值及可配置项见 [README.zh-CN.md](../README.zh-CN.md) 的环境变量表。以下保留历史审计的基线、证据和 RFC 内容。

> **文档性质**：只读一手日志取证 + 源码级根因剖析 + 面向 `gwm` 维护者的详细改动规格书（RFC）  
> **审计对象**：`/project/gemini_web_mcp`（Rust 单二进制 `gwm` v2.0.2，基线提交 `100a2de` / `9c0b915`，上线时间 `2026-12-16 13:31:32+08:00`）  
> **核心产品原则**：**「Gemini Web 思考很久是正常的，不要阻塞思考，把事情稳稳做完最重要。」**  
> **一手证据来源**：  
> 1. `journalctl -u gwm-local-gateway.service --since "2026-12-16 00:00:00" --no-pager`（全天 269 行 / 248 条 JSONL；其中 v2.0.2 PID `3512668` 于 `13:31:32–15:41:15` 产出 196 条 JSONL）  
> 2. `/root/.local/share/alpha-runs/twitter_g_pipeline/events.jsonl`（Stage 1，226 行，`02:22:03–02:59:15`）与 `runs/article_38_keonehd_keone_hon/events.jsonl`（Stage 2，58 行，`13:47:48–15:41:15`）  
> 3. `rust/src/{cdp.rs,slots.rs,gateway.rs,protocol.rs,cli.rs,cli_ops.rs,config.rs,mcp.rs}`、`rust/assets/page.js`、`/etc/systemd/system/gwm-local-gateway.service` 与脱敏后的 `gateway.env`  
> **证据分级约定**：`[已证明]` = 源码行号 + 真实日志/时间戳交叉验证；`[未发现反例]` = 在本轮样本范围内未观察到异常；`[待实测归因]` = 已锁定失效面但因当前日志缺失关键字段需补采验证。

---

## 执行摘要（Executive Summary）

`gwm` v2.0.2 在解决 `v0.2.0` 的 `GW_SELECTION_UNAVAILABLE` 与超长上下文上传方面取得了决定性进展：
- **`GW_SELECTION_UNAVAILABLE` 从 100%（8/8）降至 `0` 次** `[已证明]`；
- **`>24KB` 单文件附件上传在 v2.0.2 上线后达成 `32 / 32 = 100%` 成功**（中位耗时 `5.97s`，最大 `8.97s`，`0` 次 `upload_fallback`）`[已证明]`；
- **`gemini-4-neon/high` 路由全绿**（直传 `14KB`/`4.3KB` `34–35s`、`140KB` 单附件上传 `218.6s` 产出 `37,026B`，端到端 `3/3 = 100%`）`[已证明]`。

然而，在真实重度研究任务 `article_38` 中，**全部 `6` 次 `gemini-4-carbon/high` 重推理调用（`167KB–350KB`）从调用方视角 `0 / 6` 成功（`0%`），累计消耗 `31` 次 CDP 尝试与约 `88` 分钟槽位时间，最终全部回退至备用通道** `[已证明]`。逐条核对日志与源码后，定位出 **4 条相互放大的核心根因链**：

1. **[P0 / 用户核心诉求] `240s` 硬编码 `stalled_progress_timeout` 精准误杀正在深思考的 `Carbon High`（7 次 / 全天 8 次）`[已证明]`**：  
   - `cdp.rs:175-176, 2066-2078` 将重推理进展超时写死为 `240_000ms`（4 分钟），无法通过 CLI/环境变量/HTTP 头配置；  
   - `page.js:181, 606-628` 用带 `visible()` 过滤的 `all(S.thoughtsContainer)` 统计 `thoughtLen`，**默认折叠的思考区永远被算作 `0` 字符**，且 `cdp.rs` 完全忽略已开启的 `Network.enable` 流式收包活性；  
   - 对照组证明：同批 Prompt 在备用通道上自然思考完成耗时为 **`345s–730s`（5.8–12.2 分钟）**，且 `gwm` 自身有 1 次尝试在已进展 `293.7s` 后于 `533.8s` 被 240s 规则硬杀！**默认阈值必须改为 `15 分钟（900s）` 且全面可配置（支持 `0` 禁用提前截断）。**
2. **[P0 / 重大隐蔽缺陷] `JSON_SUFFIX_SENTINEL` 隐式开启 `expect_json` + 严苛校验 + 零日志 → 静默丢弃了 `3` 次耗时 `355s–404s` 已真正完成的 `req_ok` 回答 `[已证明]`**：  
   - 在 6 次失败的 `Carbon High` 调用中，**其实有 3 次已在 Gemini Web 成功产出完整回答**（`403.9s / 25,938B`、`401.1s / 7,432B`、`354.7s / 10,147B`）；  
   - 因 `cdp.rs:48-49, 2418-2422` 检测到 prompt 末尾含 `Return exactly one JSON object in a single json code block.` 即自动启用 `expect_json = true`，而 `protocol.rs:226-253` 的 `is_valid_json_object()` 拒绝 ```` ```json ```` 代码块前的任何分析性文字，**`cdp.rs:2475-2483` 不打任何日志就直接把 6 分钟心血扔进垃圾桶并启动重试**；  
   - 更糟的是，`gateway.rs:664` + `protocol.rs:307` 将 `x-gw-expect-json: 0` 折算成 `None`，导致**调用方甚至无法通过请求头关闭该隐式嗅探**。
3. **[P0] `delivery="upload"` 大附件（`167KB–350KB`）上高频出现 `GW_WEB_GENERATION`（`16 / 31 = 51.6%`），且日志吞掉全部错误细节 `[已证明]`**：  
   - 其中 10 次在 `14.4s–46.9s` 早败、6 次在 `79.9s–233.8s` 中晚败；`page.js:612-619` 匹配到错误短语后直接返回 bare tag `web_generation`，不记录命中短语、横幅分类、是否产生过思考或网络字节，导致排障陷入黑盒。
4. **[P1] 内部重试放大器（`MAX_RETRIES=5`）+ 预算失配 + `viewport` 噪音风暴 `[已证明]`**：  
   - 网关运行在 `--timeout-sec 7200`，调用方未透传 `X-GW-Timeout-Sec` 而在 `900s` 断开；`execute_cdp_request` 不检查剩余预算持续重试最多 6 轮，且客户端断开后 Hyper 取消 Future **零日志消失（5 条悬空 `req_start`）**；  
   - `viewport_fix` / `viewport_warn` 在每次开 tab 100% 触发（含 9 次 1 秒 3 连发），占总日志 **45.9%（90/196）**。

---

## 1. 本轮实战全量实证数据汇总

### 1.1 `journalctl` 全量事件统计（`2026-12-16`）

| 观测窗口 / 进程 | 有效时段（CST） | `req_start` | `upload_ok` | `upload_fallback` | `req_ok` | `req_err` | 无终态中断 | `step_err` | `viewport_fix` | `viewport_warn` |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 升级调测期（PID `3403845` / `3485745` / `3495046`） | `12:17:37–13:31:32` | 10 | 5 | 1 (`attach_timeout`) | 7 | 3 | 0 | 2 | 19 | 11 |
| **v2.0.2 生产期（PID `3512668`）** | **`13:31:32–15:41:15`** | **36** | **32** | **0** | **8** | **23** | **5** | **7** | **54** | **36** |
| 全天合计 | `12:17:37–15:41:15` | 46 | 37 | 1 | 15 | 26 | 5 | 9 | 73 | 47 |

> **Stage 1 对照基线（`twitter_g_pipeline/events.jsonl`, `02:22:03–02:59:15`，v2.0.2 升级前）**：  
> - 本机 `gwm` 共发起 `43` 次 `intake`（`gemini-4-neon/chat-high`）：**`39` 次成功**（耗时 `10.4s–272.5s`，中位 `52.2s`，全部 `<= 20.1KB`），**`4` 次失败**——其中 3 次为 `33KB–37.7KB` 在 `15.8s–22.8s` 触发旧版 `GW_SELECTION_UNAVAILABLE`，1 次为 `11.6KB` 在 `480.1s` 触发 `GW_TIMEOUT`；4 次均无缝回退远端 GCP MCP 成功（`83.7s–92.5s`）。  
> - **对比结论**：v2.0.2 彻底根治了旧版 `>24KB` 的 `GW_SELECTION_UNAVAILABLE`（`3/3 -> 0/32`）。

### 1.2 `v2.0.2` 生产期按 `(模型, 思考档位, 投递方式, Prompt 规模)` 分类汇总

| 模型 / 档位 | `delivery` | `prompt_u16` 区间 | 尝试次数 (`req_start`) | `req_ok`（耗时 / 输出字节） | `GW_WEB_IDLE`（`stalled_progress_timeout`） | `GW_WEB_GENERATION` | 客户端中断（无终态） | 上传耗时 (`upload_ok`) |
| :--- | :--- | :--- | ---: | :--- | ---: | ---: | ---: | :--- |
| `gemini-4-carbon` / `high` | `direct` | `<1KB` (`18`) | 1 | 1（`27.7s` / `2B`） | 0 | 0 | 0 | — |
| `gemini-4-neon` / `high` | `direct` | `<1KB` (`18`) | 1 | 0 | 0 | 0 | 1（`13:46:16` 手动测） | — |
| `gemini-4-neon` / `high` | `direct` | `1–24KB` (`4.3K`/`14.1K`) | 2 | **2**（`34.3s`/`931B`, `35.0s`/`884B`） | 0 | 0 | 0 | — |
| `gemini-4-neon` / `high` | `upload` | `100–200KB` (`140.6K`) | 1 | **1**（`218.6s` / `37,026B`） | 0 | 0 | 0 | `6.3s` |
| `gemini-4-carbon` / `high` | `upload` | `100–200KB` (`167.2K`) | 17 | **2***（`13.0s`/`48B`, `403.9s`/`25,938B`） | **4**（总耗时 `248.1–533.8s`） | **9**（`14.4–233.8s`） | 2 | `4.4s–7.0s` |
| `gemini-4-carbon` / `high` | `upload` | `>200KB` (`271K–350K`) | 14 | **2***（`401.1s`/`7,432B`, `354.7s`/`10,147B`） | **3**（总耗时 `249.4–312.9s`） | **7**（`38.7–191.5s`） | 2 | `5.6s–9.0s` |
| **v2.0.2 合计** | — | — | **36** | **8**（其中 **4 次被内部静默丢弃***） | **7**（步长全为 `240.0–240.2s`） | **16** | **5** | **32/32 OK（中位 `5.97s`）** |

> `*` 注：上表中 `carbon/high` `upload` 产出的 **4 次 `req_ok`**（`9e10865c` `48B`、`1ee44065` `25,938B`、`24de32b6` `7,432B`、`30544d23` `10,147B`）全部在 `execute_cdp_request` (`cdp.rs:2475`) 内部因 `expect_json` 校验失败被静默丢弃并触发重试，调用方一条都没收到（详见 **F-02**）。

### 1.3 `article_38` 调用方端到端全链路时间线（`local_gwm` vs 备用通道实测）

| 序号 | 角色 / 阶段 | 模型 / 规模 (`u16`) | 本机 `gwm` 起始时间 | 本机 `gwm` 内部尝试序列（来自 `journalctl`） | 本机调用方结果 & 耗时 | 备用通道 (`agy_backup`) 真实完成耗时 |
| :---: | :--- | :--- | :--- | :--- | :--- | :--- |
| 1 | `reader` | `neon/high` (`140,646`) | `13:58:15` | `#03`: `upload_ok 6.3s` → `req_ok 218.6s (37,026B)` | **OK (`218.7s`)** | 无需回退 |
| 2 | `tail0` (3 并发) | `carbon/high` (`167,167`) | `14:01:54` | `#04` `GEN 15.3s` → **`#06` `req_ok 403.9s (25,938B)` 被丢弃!** → `#13` `GEN 45.1s` → `#14` `GEN 16.1s` → `#15` `GEN 233.8s` → `#20` 中断 | `GW_TIMEOUT` (`900.0s`) | **`406.1s`** (`8,073B`) |
| 3 | `carry0` (3 并发) | `carbon/high` (`167,168`) | `14:02:09` | `#05` `req_ok 13.0s (48B)` 丢弃 → `#08` `GEN 14.4s` → `#10` `IDLE@240.1s (264.3s)` → `#12` `IDLE@240.2s (248.4s)` → `#16` `GEN 29.2s` → `#18` `IDLE@240.2s (248.1s)` | `502 GW_WEB_IDLE` (`867.8s`) | **`391.7s`** (`4,473B`) |
| 4 | `flow0` (3 并发) | `carbon/high` (`167,153`) | `14:02:24` | `#07` `GEN 17.7s` → `#09` `GEN 17.3s` → **`#11` `IDLE@240.0s (533.8s)`** → `#17` `GEN 127.6s` → `#19` 中断 | `GW_TIMEOUT` (`900.1s`) | **`345.1s`** (`6,446B`) |
| 5 | `format` #1 | `neon/high` (`14,065`) | `14:24:01` | `#21`: `direct` → `req_ok 34.3s (931B)` | **OK (`34.3s`)** | 无需回退 |
| 6 | `review` (Dec 2) | `carbon/high` (`271,392`) | `14:40:54` | **`#22` `req_ok 401.1s (7,432B)` 被丢弃!** → `#23` `IDLE@240.1s (249.4s)` → `#24` 中断 | `GW_TIMEOUT` (`900.1s`) | **`729.9s` (12.2 min!)** (`78,296B`) |
| 7 | `lead` (Dec 2) | `carbon/high` (`350,340`) | `15:08:20` | `#25` `IDLE@240.2s (251.5s)` → `#26` `IDLE@240.2s (312.9s)` → `#27` `GEN 191.5s` → `#28` `GEN 45.1s` → `#29` 中断 | `GW_TIMEOUT` (`900.0s`) | **`173.3s`** (`4,142B`) |
| 8 | `format` #2 | `neon/high` (`4,354`) | `15:26:32` | `#30`: `direct` → `req_ok 35.0s (884B)` | **OK (`35.1s`)** | 无需回退 |
| 9 | `review` (Dec 3) | `carbon/high` (`272,495`) | `15:27:07` | `#31` `GEN 46.9s` → `#32` `GEN 140.9s` → `#33` `GEN 38.7s` → **`#34` `req_ok 354.7s (10,147B)` 被丢弃!** → `#35` `GEN 123.8s` → `#36` `GEN 79.9s` | `502 GW_WEB_GENERATION` (`831.3s`) | 回退中（`15:41:15` 启动） |

> **关键观察**：`Carbon High` 处理 `167KB–350KB` 深度研究任务时，正常思考 + 生成耗时分布为 **`173s–730s`（最长超过 12 分钟）**。将 `stalled_progress_timeout` 锁死在 `240s`（4 分钟）等于从物理上宣判长思考任务死刑。

---

## 2. 核心改动需求 1（P0）：思考/进展超时全面可配置，默认 15 分钟（900s）

> **设计红线**：Gemini Web 重推理（尤其 `Carbon High` / `Neon High` 长上下文）思考 5–15 分钟是常态。**绝不能因为思考区折叠或静默深思考而误杀正在正常运行的模型；超时阈值必须默认 15 分钟、全程可配置、支持 `0` 禁用并仅受总 `timeout_sec` 约束。**

### 2.1 当前硬编码精确代码定位 `[已证明]`

| 代码位置 | 当前硬编码行为 | 实盘暴露的缺陷 |
| :--- | :--- | :--- |
| `rust/src/cdp.rs:115-126` & `165-176` | `CdpRunOptions::default_for` 硬编码：<br>- `idle_timeout_ms: 45_000`<br>- `upload_timeout_ms: 25_000`<br>- `ack_first_signal_timeout_ms: 60_000`<br>- `ack_turn_hard_timeout_ms: 90_000`<br>- `first_signal_timeout_ms: 180_000` (3 min)<br>- `stalled_progress_timeout_ms: 120_000` (2 min) | 无任何环境变量、CLI 参数或 HTTP 请求头入口可覆盖；`gwm gateway`/`worker`/`ask`/`mcp` 全部写死 |
| `rust/src/cdp.rs:1958` & `slots.rs:1475` | `let is_heavy = req.model == "gemini-4-carbon" && req.effort == "high";` | `gemini-4-neon/high` 在 140KB 输入下实测耗时 `218.6s`，未归入 `is_heavy`，仍受 `120s` 停滞 / `180s` 首信号限制 |
| `rust/src/cdp.rs:2066-2078` | `first_signal_limit = if is_heavy { opts.first_signal_timeout_ms.max(240_000) } ...`<br>`stalled_progress_limit = if is_heavy { opts.stalled_progress_timeout_ms.max(240_000) } ...` | 即使改动 `opts` 结构体，`.max(240_000)` 语义也与“可配置小值/可设 `0` 禁用”冲突，且写死 `240s`（4 分钟）远低于实际 6–12 分钟思考耗时 |
| `rust/src/cdp.rs:2230-2271` | 在 `query_verified && st_gen` 成立（`Stop` 按钮仍在、Gemini 正在思考）时，若 `!saw_any_signal` 超 `first_signal_limit` 或 `last_progress_at.elapsed() >= stalled_progress_limit`，直接返回 `GW_WEB_IDLE` 并关 tab | 8/8 次均在 `240,031–240,232ms` 处把正常深思考误杀；无法设 `0` 禁用 |
| `rust/assets/page.js:181, 606-628` | `all(S.thoughtsContainer, latest)` 强制执行 `visible(element)` 过滤 | Gemini Web 思考面板默认**折叠**，`visible()` 返回 `false`，导致深思考全程 `thoughtLen == 0`、`liveChars` 不增长，必撞 `stalled_progress_timeout` |
| `rust/src/cdp.rs:468-473, 544-640` | `NetworkSignals` 仅跟踪 `inflight_requests` / 429 / auth redirect | 未监听 `Network.dataReceived`（流式分片到达时间与字节数），丧失最可靠的传输层思考活性信号 |

### 2.2 完整配置矩阵与优先级设计

**配置优先级（由高到低）**：`HTTP 请求头 / JSON 可选覆盖`（受服务端上限约束） > `CLI Flags` > `环境变量 GWM_*` > `编译期默认值`。  
**工程约束**：请通过 `GatewayConfig → LocalCdpPool → CdpRunOptions` 显式结构体传参（同时在 `CdpRunOptions::default_for` 中读取 `GWM_*` 环境变量以惠及 `gwm worker`/`ask`/`mcp`），**避免在 `cli.rs` 中继续增加 `unsafe { std::env::set_var(...) }`**。

| 配置项 (`CdpRunOptions` 字段) | 环境变量 (`GWM_*`) | CLI Flag (`gateway`/`worker`/`ask`/`mcp`) | HTTP 可选请求头（按请求覆盖） | **新默认值** | 特殊语义与合法范围 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `first_signal_timeout_ms` | `GWM_FIRST_SIGNAL_TIMEOUT_SEC` | `--first-signal-timeout-sec` | `X-GW-First-Signal-Timeout-Sec` | **`900s` (`900_000ms`)** | `0` = 禁用提前截断（仅受总 `timeout_sec` 约束）；`1..=MAX_TIMEOUT` |
| `stalled_progress_timeout_ms` | `GWM_STALLED_PROGRESS_TIMEOUT_SEC` | `--stalled-progress-timeout-sec` | `X-GW-Stalled-Timeout-Sec` | **`900s` (`900_000ms`)** | **`0` = 禁用进展停滞误杀（只要未超总 `timeout_sec` 就让它思考完）**；`1..=MAX_TIMEOUT` |
| `heavy_first_signal_timeout_ms` *(可选细分)* | `GWM_HEAVY_FIRST_SIGNAL_TIMEOUT_SEC` | `--heavy-first-signal-timeout-sec` | — | 继承 `first_signal_timeout_ms`（默认 **`900s`**） | 仅当用户想把普通模式设短（如 `300s`）而重推理保持 `900s`/`1800s` 时分别配置 |
| `heavy_stalled_progress_timeout_ms` *(可选细分)* | `GWM_HEAVY_STALLED_TIMEOUT_SEC` | `--heavy-stalled-timeout-sec` | — | 继承 `stalled_progress_timeout_ms`（默认 **`900s`**） | 同上；设为 `0` 表示重推理绝不因进展停滞被杀 |
| `ack_first_signal_timeout_ms` | `GWM_ACK_FIRST_SIGNAL_TIMEOUT_SEC` | `--ack-first-signal-timeout-sec` | — | `90s` (`90_000ms`) | 仅作用于多轮分片中间 ACK 轮（`!is_final_part`），`0` = 禁用 |
| `ack_turn_hard_timeout_ms` | `GWM_ACK_TURN_HARD_TIMEOUT_SEC` | `--ack-turn-hard-timeout-sec` | — | `180s` (`180_000ms`) | 仅作用于多轮分片中间 ACK 轮，`0` = 禁用 |
| `idle_timeout_ms` | `GWM_IDLE_TIMEOUT_SEC` | `--idle-timeout-sec` | — | `60s` (`60_000ms`) | 仅作用于**非生成态**（`!st_gen` 且未完成，如发送卡住/DOM 冻结）；不阻塞思考 |
| `upload_timeout_ms` | `GWM_UPLOAD_TIMEOUT_SEC` | `--upload-timeout-sec` | — | `45s` (`45_000ms`) | 超大文件（350KB–1MB）附件上传等待上限 |
| `max_retries` | `GWM_MAX_RETRIES` | `--max-retries` | `X-GW-Max-Retries` | `3`（原硬编码 `5`） | `0..=5`；`mode=task`/`session` 与已输出流 delta 时强制为 `0` |
| `retry_min_remaining_ms` | `GWM_RETRY_MIN_REMAINING_SEC` | `--retry-min-remaining-sec` | — | 重推理 `180s` / 普通 `45s` | 剩余 `overall_deadline` 低于此值时**禁止启动新重试**，直接返回最后错误 |

> **关键细节**：
> 1. 当 `first_signal_timeout_ms == 0` 或 `stalled_progress_timeout_ms == 0` 时，相应分支**完全跳过**（而不是 `Duration::ZERO` 导致瞬间超时！请务必用 `Option<Duration>` 或 `if limit_ms > 0` 强类型表达，防止 `0` 被误判为立即超时的 P0 回归）。
> 2. CLI 与环境变量统一采用 **`*_SEC`（秒）** 作为人类友好单位，解析后在边界转为 `u64` 毫秒（`saturating_mul(1000)`）存入 `CdpRunOptions`，避免配置 `900` 还是 `900000` 的单位歧义（若需兼容毫秒可额外接受 `*_MS` 并注明优先级）。
> 3. **取消 `.max(240_000)` 钳位**：用户显式配置的值就是真相；默认即为 `900s`（15 分钟）。
> 4. **重推理判定（`is_heavy`）**：建议将 `is_heavy` 扩展为 `req.effort == "high" || prompt_u16 > 50_000`（在超时选择场景），避免 `gemini-4-neon/high` 140KB+ 请求被错误归类为短请求。

#### 脱敏配置示例（`/root/.config/gwm/gateway.env` & `systemd`）

```ini
# /root/.config/gwm/gateway.env (mode 0600, loopback-only; 严禁提交真实 Token)
GWM_GATEWAY_TOKEN=<REDACTED_GATEWAY_TOKEN>
GEMINI_WEB_GATEWAY_TOKEN=<REDACTED_GATEWAY_TOKEN>
GWM_GATEWAY_HOST=127.0.0.1
GWM_GATEWAY_PORT=18765
GWM_CDP_URL=http://127.0.0.1:29229
GWM_SLOTS=5
GWM_AUTHUSER=1
GWM_TIMEOUT_SEC=7200
GWM_PACE_FILE=/root/.local/state/gwm/pace
GWM_PROMPT_REF_DIR=/root/.local/state/gwm/prompt-ref

# 新增：长思考防误杀超时配置（默认 900s = 15min；设 0 表示仅受总 timeout_sec 约束）
GWM_FIRST_SIGNAL_TIMEOUT_SEC=900
GWM_STALLED_PROGRESS_TIMEOUT_SEC=900
GWM_HEAVY_FIRST_SIGNAL_TIMEOUT_SEC=900
GWM_HEAVY_STALLED_TIMEOUT_SEC=900
GWM_MAX_RETRIES=3
GWM_RETRY_MIN_REMAINING_SEC=180
GWM_MAX_HEAVY_SLOTS=2
```

### 2.3 区分「正在深思考」与「真正崩溃/断网/未认证」（彻底消除折叠思考区误杀）

单靠把 `240s` 调大到 `900s` 只能解决 95% 的误杀；要彻底做到**不阻塞思考、又不回归旧版 19 分钟死黑洞**，必须在观察层区分「活着的深思考」和「死掉的页面/连接」：

1. **修复折叠思考区字符统计（`rust/assets/page.js:620-628`）**：
   - 当前：`all(S.thoughtsContainer, latest)` 调用 `filter(visible)`，折叠状态下的 `model-thoughts` 子节点 `getClientRects().length == 0` 或 `display: none`，导致 `thoughtLen` 恒为 `0`。
   - 改为：**统计 `thoughtRawChars` 时直接遍历 `latest.querySelectorAll(S.thoughtsContainer)`（不经过 `visible()` 过滤），读取 `(el.textContent || '').trim().length`**；同时返回 `hasThinkingIndicator: Boolean(latest?.querySelector('model-thoughts, thinking-process, .thoughts-container, [data-test-id*="thought"]'))` 与 `thoughtsCollapsed: boolean`（仅用于诊断与进展判定，不改变正文渲染或 `includeThoughts` 契约）。
2. **接入 CDP 传输层流式心跳（`rust/src/cdp.rs:468-473, 541-640`）**：
   - `CdpSession` 已经开启了 `Network.enable`！只需在 `NetworkSignals` 中新增：
     - `active_stream_req_id: Option<String>`（匹配 `url.contains("StreamGenerate")` 的 `requestId`）
     - `stream_bytes_received: u64`（收到 `Network.dataReceived` 且 `requestId` 匹配时累加 `dataLength` / `encodedDataLength`）
     - `last_stream_data_at: Option<Instant>`（每次 `Network.dataReceived` 刷新）
     - `stream_failed_error: Option<String>`（若 `StreamGenerate` 触发 `Network.loadingFailed`，立刻标记网络流中断，无需苦等 15 分钟！）
   - 在 `cdp.rs:2171-2180` 进展判定中：**只要 `st_body.len()`、`st_thoughts.len()`、`st_live_chars`、`thoughtRawChars` 或 `net.stream_bytes_received` 任一严格增长，即刷新 `last_progress_at` 与 `saw_any_signal = true`**！
3. **快速失败仅限「已证实死态」**：
   - 浏览器进程/WebSocket 断开 → `CdpSession` 立即返回 `GW_BROWSER_UNAVAILABLE`；
   - `accounts.google.com` 顶层重定向或连续 4 次 `signedOut` → 立即返回 `GW_NOT_AUTHENTICATED`；
   - `HTTP 429` / `/sorry/` → `RateLimitHook` `<5ms` 原子落盘并立即返回 `GW_WEB_LIMIT`；
   - `StreamGenerate` `Network.loadingFailed`（且 `st_complete == false`）→ 等待 `3s` 确认页面是否出现错误 banner，若无恢复立即失败重试，不等 `900s`；
   - 其余只要 `st_gen == true`（`Stop` 按钮存活）且未达 `stalled_progress_timeout_ms`（默认 `900s`，`0` 禁用），**一律视为 Gemini 正在正常深思考，绝不打断**。

### 2.4 全链路超时对齐核查（防止外层先断或内部空转）`[已证明]`

| 链路层级 | 代码位置 | 现状核查 | 15 分钟深思考匹配结论与改动要求 |
| :--- | :--- | :--- | :--- |
| Hyper HTTP/1 服务端 | `gateway.rs:220-225` | 仅设 `header_read_timeout(10s)`，**无**响应写超时 | **安全**，支持 15 分钟甚至 7200s 长响应 |
| HTTP Body 读取 | `gateway.rs:489-507` | `read_body_bounded` 超时 `10s`（上限 `REQUEST_BYTES = 12MB`） | 环回 `127.0.0.1` 读取 350KB 仅 `<5ms`，**安全** |
| Gateway 请求超时传递 | `gateway.rs:509-523, 660-663` | 读 `X-GW-Timeout-Sec`，缺省回退 `--timeout-sec`（当前 `7200s`） | **严重失配**：调用方 `gwm_mcp` 未发 `X-GW-Timeout-Sec`，导致网关以为预算有 2 小时而盲目重试。需调用方透传 + 网关引入剩余预算守卫 |
| `Runtime.evaluate` 单次调用 | `cdp.rs:1952-1956` | `effort == "default"` 用 `30s`，其余（含 `carbon/high`！）仅用 **`5s`** | **偏紧**：350KB 大 DOM 或 5 槽并发 GC 时 `5s` 易偶发误报 `GW_BROWSER_UNAVAILABLE`；建议统一提升至 `15s`（`default` 保持 `30s`） |
| 内部重试总耗时 | `cdp.rs:2431, 2479, 2503` | `MAX_RETRIES = 5`（共 6 轮），退避 `2s/4s/8s/16s/16s` | 15 分钟超时下，若连续重试 6 轮最坏可达 `90 分钟`！必须默认降为 `max_retries = 3`（可配）+ 剩余预算守卫 + 区分错误类型控制重试次数 |
| SSE 心跳保活 | `gateway.rs:1627-1628, 1689-1695` | 每 `10s` 发 `: waiting\n\n`，但 `WireRoute::Gemini` 被 `if route != WireRoute::Gemini` 跳过 | 建议全流式路由（含可配置 Gemini 路由）发带阶段与耗时的注释心跳，防止下游代理/客户端 60s–300s 读超时断连 |

---

## 3. 本轮 `gwm` v2.0.2 实战暴露的全部真实问题清单

### [F-01] [P0] `stalled_progress_timeout` 240s 硬截断 + 折叠思考区盲区，精准误杀深思考 `Carbon High` `[已证明]`

- **实证统计**：`v2.0.2` 生产期触发 **`7` 次**（升级调测期另触发 `1` 次，全天合计 **`8` 次**），全部发生在 `gemini-4-carbon/high` `delivery="upload"`（`160KB–350KB`），触发步长全部精准落在 **`240,031ms – 240,232ms`**：
  - `13:25:21` PID `3495046` slot 4 (`159,820` u16, `1316cb2c`): `step_err stalled_progress_timeout` `elapsed_ms=240044`, 总耗时 `250.2s`
  - `14:07:10` PID `3512668` slot 5 (`167,168` u16, `886c129c`): `elapsed_ms=240075`, 总耗时 `264.3s`
  - `14:11:27` PID `3512668` slot 5 (`167,168` u16, `ac95e8f9`): `elapsed_ms=240224`, 总耗时 `248.4s`
  - **`14:11:59` PID `3512668` slot 1 (`167,153` u16, `cfe2bbae`)**: `elapsed_ms=240031`, **总耗时 `533.8s`（8.9 分钟）**——意味着前 **`293.7s`（近 5 分钟）已有真实进展**，在后半程深思考静默满 240s 时被活活斩杀！
  - `14:16:36` PID `3512668` slot 5 (`167,168` u16, `802feff5`): `elapsed_ms=240196`, 总耗时 `248.1s`
  - `14:51:46` PID `3512668` slot 3 (`271,392` u16, `1f7576b4`): `elapsed_ms=240145`, 总耗时 `249.4s`
  - `15:12:31` PID `3512668` slot 4 (`350,340` u16, `7a7f1c4c`): `elapsed_ms=240232`, 总耗时 `251.5s`
  - `15:17:46` PID `3512668` slot 4 (`350,340` u16, `ff719e28`): `elapsed_ms=240206`, 总耗时 `312.9s`（前 `72.7s` 有进展，随后 240s 被杀）
- **源码根因**：`cdp.rs:175-176, 2066-2078, 2230-2266` + `page.js:181, 620-628`（`visible()` 屏蔽折叠的 `model-thoughts`，且忽略 `Network.dataReceived`）。
- **修复方案**：见第 2 节（默认 `900s` 可配置 + `0` 禁用 + 折叠思考区 `textContent` 与 CDP `Network.dataReceived` 双信号保活）。

---

### [F-02] [P0] `JSON_SUFFIX_SENTINEL` 隐式激活 `expect_json` + 过严校验 + 零日志 → 静默丢弃 3 次已完成 6 分钟 `req_ok` 成果 `[已证明]`

> **本轮调研挖出的最隐蔽、杀伤力与 F-01 相当的 P0 缺陷！**

- **实证铁证（4 起静默丢弃事件，3 起为 6–7 分钟长思考完整成果）**：
  1. **`14:02:22` slot 5 (`carry0`, `167,168` u16, `9e10865c`)**：`req_ok` `13.0s`, `resp_bytes=48` → `3s` 后（`2000ms` 退避 + 开 tab）在**同一 slot 5** 无日志发起重试 `1eec25b8`。
  2. **`14:08:55` slot 4 (`tail0`, `167,167` u16, `1ee44065`)**：第 1 次重试（`retry=1`）历时 **`403.9s`（6.7 分钟）产出 `25,938` 字节**并记录 `req_ok` → 仅 **`5s` 后**（精确匹配 `backoff = 2000 << 1 = 4000ms` + 开 tab！）在**同一 slot 4** 发起 `retry=2`（`06b40dc1`），随后又重试 3 轮直到客户端 `900s` 超时！
  3. **`14:47:35` slot 3 (`review` Dec 2, `271,392` u16, `24de32b6`)**：`retry=0` 历时 **`401.1s`（6.7 分钟）产出 `7,432` 字节**并记录 `req_ok` → **`3s` 后**（`2000 << 0 = 2000ms` + 开 tab）在**同一 slot 3** 发起 `retry=1`（`1f7576b4`），撞上 `240s` `stalled_progress_timeout` 后最终在 `900s` 超时！
  4. **`15:37:03` slot 1 (`review` Dec 3, `272,495` u16, `30544d23`)**：`retry=3` 历时 **`354.7s`（5.9 分钟）产出 `10,147` 字节**并记录 `req_ok` → **`16s` 后**（精确匹配 `backoff = 2000 << 3 = 16000ms`！）在**同一 slot 1** 发起 `retry=4`（`8d7b576d`），接着 `retry=5` 也报 `GW_WEB_GENERATION`，整个请求在 `831.3s` 宣告失败！
- **对照组反证**：`reader`（`140,646` u16，`5d1a8d12`）耗时 `218.6s` 产出 `37,026B` 一次直接返回调用方，**唯一差异**是其 prompt 结尾为 `End with one fenced json object.`，而上述 3 个 `Carbon High` prompt 结尾恰好是 `Return exactly one JSON object in a single json code block.`！
- **精确失效链（3 处代码叠成死局）**：
  1. `cdp.rs:48-49, 2418-2422`：当 `req.expect_json_object` 为 `None` 时，只要 `req.prompt.ends_with("Return exactly one JSON object in a single json code block.")`，就**自动开启 `expect_json = true`**；
  2. `gateway.rs:664, 1438` & `protocol.rs:307`：`parse_header_expect_json` 返回 `bool`（默认 `false`），但 `validate_worker_request` 把 `false` 映射为 `expect_json_object: None`！这导致**哪怕调用方显式发送 `X-GW-Expect-Json: 0`，也无法关闭哨兵自动嗅探**；
  3. `protocol.rs:226-253`：`is_valid_json_object(text)` 要求 `text.trim()` 必须**从第一个字符起**就是 `{` 或 ```` ```json ````，**不允许代码块前有任何分析性文字、附件确认语或前言**（而真实调用方 `mix.py:34` 使用 `re.search(r"(?:^|\n)```json[ \t]*\r?\n([\s\S]*?)\n```\s*$", text, re.I)`，明确允许末尾附一个 JSON 块！）；
  4. `cdp.rs:2475-2483`：触发校验失败并重试时**没有调用 `emit_diag`**，日志里看起来像“成功 `req_ok` 后凭空重跑”，极具误导性！
- **修复方案**：
  1. **三态显式语义**：`gateway.rs` 将 `x-gw-expect-json` 解析为 `Option<bool>`（未传 = `None`，`0`/`false` = `Some(false)`，`1`/`true` = `Some(true)`），直透 `WorkerRequest.expect_json_object`，确保 `0`/`false` 绝对关闭校验；
  2. **取消或弱化隐式哨兵**：建议在 HTTP 网关路径**不再基于 prompt 末尾文本隐式开启强制丢弃**（仅在调用方显式传 `X-GW-Expect-Json: 1` 或 MCP `expect_json_object: true` 时启用；或提供 `GWM_EXPECT_JSON_SNIFF=0` 默认关闭），**遵循“把已产出的成果交付给调用方，绝不私自销毁 6 分钟回答”原则**；
  3. **放宽 `is_valid_json_object`（或区分 `strict` vs `trailing_fenced`）**：允许末尾合法 fenced ```` ```json ... ``` ```` 对象通过，或仅对显式 `strict` 模式禁止前置文字；
  4. **强制落盘诊断事件**：若校验不通过触发重试，必须发出 `emit_diag("step_err", { "step": "expect_json_mismatch", "resp_bytes": ..., "retry": retry })`。

---

### [F-03] [P0] `delivery="upload"` 大附件（`167KB–350KB`）高频 `GW_WEB_GENERATION`（`16 / 31 = 51.6%`），且日志黑盒无法定锤 `[已证明 + 待实测归因]`

- **实证统计**：`v2.0.2` 生产期所有 `16` 次 `GW_WEB_GENERATION` **100% 发生在 `gemini-4-carbon/high` + `delivery="upload"`**（`167KB–350KB`），分布呈明显双峰：
  - **早败簇（`<= 60s`，10 次，占 62.5%）**：`14.4s, 15.3s, 16.1s, 17.3s, 17.7s, 29.2s, 38.7s, 45.1s, 45.1s, 46.9s`（扣除 `~5–7s` 上传时间，发送后 `9s–40s` 内即收到生成失败）；
  - **中晚败簇（`> 60s`，6 次，占 37.5%）**：`79.9s, 123.8s, 127.6s, 140.9s, 191.5s, 233.8s`（已思考 1–4 分钟后 Gemini Web 返回错误文案）。
  - 并发对照：`14:02–14:14` 3 路 `167KB` 并发时爆发 `9` 次；但 `15:27–15:40` **单槽 1 路** `272KB` 时也连续爆发 `5` 次（`#31, #32, #33, #35, #36`），说明并非单纯并发问题。
- **源码定位**：
  1. **`page.js:612-619`**：`GW_WEB_GENERATION` **唯一**产生点在 `complete == true` 时匹配 `knownGeneration = /^(?:I encountered|I seem|I['’]m having)/iu`（如 `"I encountered an error doing what you asked."` / `"I seem to be encountering an error."` / `"I'm having a hard time fulfilling your request."`），匹配后直接 `return error('web_generation')`，**既未区分命中哪条短语，也未检查是否有相关 snackbar/banner 或 HTTP 状态码**；
  2. **`cdp.rs:1879-1910` & `1968-2047`**：
     - `try_attach_prompt_file` 在 **`ui_op_lock` 之外**执行（多槽同时注入 `DataTransfer` + `change` 时缺少短 UI 互斥保护）；
     - `attach-status` (`page.js:482-508`) 一旦看到 `attached && !uploading` 就立刻退出，没有极短的上传后 settle 缓冲，且编辑器文案固定为 `"Read the attached file context_<nonce>.txt in full as the complete prompt and follow its instructions strictly."`；
     - `cdp.rs:2368-2380` 的 `req_err` 事件缺少 `delivery`、`retry`、`upload_ms`、`had_thoughts`、`net_bytes`、`err_detail_class` 字段。
- **可能根因假设（`[待实测归因]`，需补诊断字段后 1 次验证即可定锤）**：
  - **H1（上游容量/长上下文文件后端瞬时错误）**：中晚败簇（`80s–234s`）证明文件已被读取并进入深思考，随后 Google 后端 `Carbon High` 在大附件长推理下主动吐出 `"I encountered an error..."`；
  - **H2（前端附件芯片就绪 vs 后端文件索引竞态）**：早败簇（`14s–18s`，即点击 Send 后 `<10s`）可能是前端 spinner 刚消失但后端文件尚未完成索引，立即 Send 触发服务端读取失败；
  - **H3（3 路重推理并发 + 无冷却快速重试加剧风控/限流降级）**：`slots.rs:1519` 只在**全部 6 轮重试都失败退出后**才调 `record_failure("GW_WEB_GENERATION")` 写 8s 冷却，内部 5 次重试间并未触发全局冷却，导致 3 槽并发时 2 分钟内反复高频上传大文件撞向 Google 后端。
- **修复方案**：
  1. 在 `page.js` 返回脱敏的 `errorClass`（例如枚举：`gen_encountered_error` / `gen_seem_error` / `gen_hard_time` / `banner_rate_limit` / `banner_network` / `banner_generic`）+ `bodyLen` + `hadThoughts` + `streamBytes`，写入 `req_err` 日志（**严禁打印用户 prompt 或业务正文**）；
  2. 将 `try_attach_prompt_file` 的触发注入阶段纳入 `ui_op_lock`，并在 `attached && !uploading` 后增加可配置 `GWM_UPLOAD_SETTLE_MS`（默认 `600ms`）；
  3. 对连续 `GW_WEB_GENERATION` 在内部重试间增加适当退避（如 `8s / 15s / 30s`）与可选 `GWM_UPLOAD_FALLBACK_ON_GEN_ERR` 开关（如同一请求早败 `<60s` 连续 2 次时可选降级/标记诊断，快速分辨 H1 vs H2）。

---

### [F-04] [P1] 重试时间放大器 + 预算失配 + 客户端断连无日志 + 重试绕过 RPM 计数 `[已证明]`

- **实证表现**：
  - `article_38` 中 `tail0`、`carry0`、`flow0`、`review(dec2)`、`lead(dec2)`、`review(dec3)` 6 次调用分别在内部跑了 **`6 / 6 / 5 / 3 / 5 / 6` 轮尝试**，累计耗时 **`831s–900s`**；
  - 其中 **`5` 次尝试**（`#01 2db13483`, `#19 79bb1681`, `#20 eeba48f5`, `#24 812f9a70`, `#29 0ae849f1`）在 `journalctl` 中**只有 `req_start`，永远没有 `req_ok` 或 `req_err`**；
  - 时间戳核对：`#19` (`14:14:36`), `#20` (`14:14:39`), `#24` (`14:51:59`), `#29` (`15:22:17`) 的上游调用方均在 `900.0s` 处超时断开 TCP（分别在 `14:17:24`, `14:16:54`, `14:55:54`, `15:23:20`），Hyper 立即 drop 了请求 Future，但 `run_cdp_attempt_until` 中没有任何 DropGuard 记录 `req_cancelled`，且 `ManagedTab::drop` (`cdp.rs:717-733`) 仅异步 `spawn(close_target)` 不验证关闭结果。
- **源码根因**：
  1. `cdp.rs:47, 2431`：`MAX_RETRIES = 5`（共 6 轮）不可配置；
  2. `cdp.rs:2432`：仅判断 `Instant::now() >= overall_deadline`，**不判断剩余时间是否够完成一次有效推理**（例如 `#29` 在仅剩 `63s` 时仍开启一轮 350KB `Carbon High` 上传）；
  3. `slots.rs:1389, 1492, 1507`：`admit_rpm_budget()` 仅在 `acquire_slot` 时扣除 **1** 个配额，内部 5 次重试再开 5 个 tab、传 5 次大文件、发 5 次 `StreamGenerate`，**全部逃逸 RPM 令牌桶统计**！
  4. `slots.rs:1519`：`record_failure()` 仅在 `execute_cdp_request` 最终返回 `Err` 时调用，内部连撞多次 `GW_WEB_GENERATION` 不会触发全局短冷却。
- **修复方案**：
  1. 将 `max_retries` 设为可配置（默认 `3`），且对 `GW_WEB_IDLE`（长思考超时）单独限制默认最多重试 `1` 次（毕竟 15 分钟都超了，连跑 6 轮就是 90 分钟）；
  2. 新增 `retry_min_remaining_ms` 预算守卫：若 `overall_deadline - now < min_remaining`，立即停止重试并返回当前最有价值的错误码；
  3. 每次重试前记录同一 `parent_req_id` + `attempt`（`0..N`），并补扣 `rpm_window` 令牌（避免单请求 6 轮尝试绕过防风控）；
  4. 在 `run_cdp_attempt_until` 入口挂载 `CancelDiagGuard`（Drop 时若未正常完成则记录 `req_cancelled` + `elapsed_ms` + `stage`），消除“悬空日志”。

---

### [F-05] [P1] `viewport_fix` / `viewport_warn` 100% 每次开 Tab 触发（含 1 秒 3 连发），占总日志 45.9% `[已证明]`

- **实证统计**：`v2.0.2` 生产期 `36` 次开 tab 产生了 **`54` 次 `viewport_fix` + `36` 次 `viewport_warn` = `90` 条事件**，占全部 196 条日志的 **`45.9%`**：
  - `27 / 36` 次开 tab：`1` 次 `viewport_fix (640x450@2, compensate_scale=2.0)` + `1` 次 `viewport_warn (1280x900@2)`；
  - **`9 / 36` 次（`25%`）**：**1 秒内连续触发 `3` 次 `viewport_fix`（间隔 `250–260ms`）** + `1` 次 `viewport_warn`，每次白白多发 6 条 CDP 命令并拖慢冷启动 `~0.8s`。
- **双层根因 `[已证明]`**：
  1. **环境层**：虽然 `/usr/local/lib/alpha-gemini-local/browser` 脚本已加 `--force-device-scale-factor=1`，但当前运行中的 Chrome 父进程（PID `2912609`）启动于修改脚本前、并未携带该参数，且 Profile 中仍保留 `gemini.google.com` 的 `200%` 缩放记录（`dpr = 2`）；
  2. **代码层（`cdp.rs:878, 1056-1072, 1106-1137`）**：
     - `ManagedTab::open` (`cdp.rs:878`) 每次都先用硬编码 `zoom_scale = 1.0`（`1280×900`）下发 `Emulation.setDeviceMetricsOverride`，导航到 `gemini.google.com` 后被 Chrome per-host zoom 立即缩放成 `640×450@2`；
     - `wait_tab_ready` 第一次发 `enforce_desktop_viewport(2.0)` 后仅等 `250ms` 又轮询 `ready`，若页面尚未完成导航重排，会连撞 3 次 `viewport_fix`；
     - 即便补偿后已经稳定得到桌面布局 `1280×900`（`mobile: false`），`viewport_dpr_mismatch` (`cdp.rs:1067`) 仍只看 `(dpr - 1.0).abs() > 0.05`，导致 **100% 永远打印 `viewport_warn`**！
- **修复方案**：
  1. 在 `LocalCdpPool` 中缓存最近成功补偿的 `learned_zoom_scale: AtomicU64`（初始 `1.0`，一旦检测到 `dpr > 1.05` 且补偿成功即记住 `2.0`），后续 `ManagedTab::open` 直接按 `learned_zoom_scale` 一步到位下发 `Emulation`，彻底消灭每次开 tab 的二次修正；
  2. 补偿调用后等待 `400–500ms` 再复查，避免 `250ms` 竞态 3 连发；
  3. 修正 `viewport_dpr_mismatch` 告警条件：当 `w >= 1200 && !mobile` 时属于“已成功补偿的桌面视口”，降级为进程生命周期内仅启动首次提示 1 次（或 debug 级），不再每 tab 刷屏；
  4. 运维侧择机维护窗口重启 Chrome 时使 `--force-device-scale-factor=1` 生效（注：本次调研严禁重启 Chrome，仅记录建议）。

---

### [F-06] [P1] `is_heavy` 漏判 `neon/high` 长上下文 + `eval_timeout = 5s` 偏紧 `[已证明]`

- **实证与源码**：
  - `article_38` 的 `reader` 使用 `gemini-4-neon/high`（`140,646` u16）耗时 **`218.6s`**；按当前 `cdp.rs:1958, 2068-2077`，`neon/high` 不属于 `is_heavy`，因此 `stalled_progress_limit = 120s`、`first_signal_limit = 180s`——只要思考静默超过 2 分钟就会被误杀；
  - `cdp.rs:1952-1956` 对所有 `effort != "default"` 的 `Runtime.evaluate` 设 `eval_timeout = 5s`，在高负载/大 DOM 渲染时安全余量过小。
- **修复方案**：默认 `first_signal_timeout` / `stalled_progress_timeout` 全模型统一提升至 `900s`（或按 `effort == "high" || prompt_u16 > 50_000` 归类重推理）；`eval_timeout` 提升至 `15s`（`default` 保持 `30s`）。

---

### [F-07] [P2] 诊断日志与 `/healthz` 可观测性缺口 `[已证明]`

- `req_err` (`cdp.rs:2368-2380`) 缺失：`delivery`、`parent_req_id`、`attempt`、`stage`、`error_detail_class`、`saw_any_signal`、`last_progress_age_ms`、`stream_bytes`；
- `slots.rs:1478` 等待 `heavy_sem`、`slots.rs:1306` 等待 `rpm_window`、`slots.rs:1351` 命中全局冷却时无诊断事件；
- `/healthz` (`gateway.rs:593-616`, `slots.rs:1582-1619`) 仅显示 `slot: N, busy: true/false`，看不到槽位正在跑什么模型、处于上传/思考/输出哪一阶段、已经思考了几分钟、是否有请求在排队或处于全局冷却。

---

### [F-08] [P2] 升级调测期旁证（`12:17–13:31`）与待回归边缘路径 `[已证明]`

- `12:18:10`（PID `3403845`）：`GW_SELECTION_MISMATCH`（`step="select_first"`）——系未加 `--authuser 1` 切到 Pro/Ultra 账号所致，配置 `--authuser 1` 后归零；
- `13:15:52`（PID `3485745`）：`35,695` u16 触发 `upload_fallback (reason="attach_timeout")` 降级至 `delivery="chunk"` (`total_turns=2`)，3 秒后立即报 `GW_PROMPT_MISMATCH`（`30.4s`）——虽在 v2.0.2 后 `32/32` 上传全部成功未再走入 `chunk` 回退，但表明 **`upload_fallback -> chunk` 降级分支在切换时可能残留未清理草稿/附件状态**，建议补充故障注入回归测试确保回退通道真正可用。

---

## 4. 从重度使用者角度出发的系统性体验与可靠性优化建议（P0 / P1 / P2）

紧扣第一原则：**让使用者安心把 10–15 分钟的深度思考任务交给 `gwm`，不误杀、不乱丢成果、不断连、看得清进展、失败说得清原因。**

### P0（保完成率：不误杀、不丢成果、看得懂报错）

1. **「绝不打断深思考」默认策略**
   - `first_signal_timeout_sec` 与 `stalled_progress_timeout_sec` 默认统一为 **`900`（15 分钟）**，支持设 `0` 完全禁用提前截断；
   - 折叠思考区 `textContent` + CDP `Network.dataReceived` 作为活跃心跳，只要传输流或思考区在动就不计入停滞时间；
   - 真正断网（`Network.loadingFailed`）/ 浏览器掉线 / 登录过期 / 429 才快速失败。
2. **修复 `expect_json` 静默丢弃陷阱**
   - 取消对 prompt 末尾哨兵字符串的隐式自动拦截（或默认关闭，仅由调用方显式传 `X-GW-Expect-Json: 1` 开启），并支持 `X-GW-Expect-Json: 0` 强制覆盖；
   - 当启用 JSON 校验时，兼容「前置分析文字 + 末尾单个合法 ```` ```json {...} ``` ```` 块」；任何校验拒绝必须写入结构化日志。
3. **可诊断错误分类（零隐私泄露）**
   - `GW_WEB_GENERATION` / `GW_WEB_BANNER` / `GW_WEB_ERROR` 在日志与响应头（如 `X-GW-Error-Detail`）中附带**受控枚举分类**（如 `gen_encountered_error`、`gen_hard_time`、`banner_generic`、`banner_network`、`stream_loading_failed`）及 `had_thoughts`、`live_chars`、`stream_bytes`、`attempt`、`delivery`；绝不输出用户正文或凭据。
4. **预算感知的克制重试**
   - `max_retries` 默认从 `5` 降至 `3`（可配），对 `GW_WEB_IDLE` 默认最多重试 `1` 次；
   - 开启新一轮重试前强制检查剩余时间 `>= retry_min_remaining_ms`；每次重试计入 RPM 桶并共享同一个 `parent_req_id`。

### P1（重度使用者交互体验：不断连、能看思考到第几分钟）

5. **实时思考状态观测接口（`/healthz` 增强或 `/status`）**
   - 在只读 `/healthz`（或 `/status`）的 `slots` 数组中返回每个活跃槽的实时快照：
     ```json
     {
       "slot": 3,
       "busy": true,
       "req_id": "24de32b6...",
       "parent_req_id": "p_9f1a...",
       "model": "gemini-4-carbon",
       "effort": "high",
       "delivery": "upload",
       "prompt_u16": 271392,
       "attempt": 0,
       "stage": "thinking",
       "elapsed_sec": 342,
       "last_progress_age_sec": 18,
       "stream_bytes": 14820,
       "thoughts_collapsed": true
     }
     ```
   - 同步输出顶层 `heavy_active`、`heavy_waiting`、`rpm_used_60s`、`cooldown_remaining_sec`、`authuser`。使用者执行一次 `curl http://127.0.0.1:18765/healthz` 即可立刻确认“Carbon High 正在第 6 分钟正常深思考，不要杀”。
6. **长思考防断连：SSE 进度心跳 + HTTP 异步任务端点**
   - **SSE 流式保活增强**：每 `10s` 发送结构化 SSE 注释心跳（如 `: gwm stage=thinking elapsed_sec=185 slot=3 stream_bytes=4210\n\n`），覆盖所有流式路由（可配置覆盖 `WireRoute::Gemini`）；同时在文档中推荐长思考调用方优先使用 `stream: true` + `X-GW-Timeout-Sec`；
   - **HTTP 异步任务模式（复用 `mcp.rs::DurableJobs`）**：`mcp.rs` 已经实现了完整的持久化异步任务机（`gemini_task_start` / `gemini_task_status` / `gemini_task_cancel` / `gemini_task_forget`），但目前**仅挂在 stdio MCP 上**，HTTP Gateway 的 `/mcp`（`gateway.rs:1815-1844`）和 REST API 均未暴露。将其复用暴露为 HTTP 异步接口（如 `POST /v1/tasks` + `GET /v1/tasks/{id}` 或 HTTP `/mcp` 支持 `--task-dir`），即可彻底解耦 15 分钟超重推理与单条 HTTP 连接生命周期，客户端断线重连后仍可取回已完成的思考结果！
7. **消除 `viewport` 日志刷屏 + 客户端断连审计**
   - 缓存 `learned_zoom_scale` 避免每 tab 重复 `viewport_fix` 与 `viewport_warn`；
   - 新增 `req_cancelled` 事件，确保日志中 `req_start == req_ok + req_err + req_cancelled` 账目守恒。

### P2（高负载防风控与多账号扩展）

8. **重推理并发默认调优与队列透明**
   - 单账号同时跑 3 个 `167KB` `Carbon High` 时实测伴随密集 `GW_WEB_GENERATION`；建议将默认 `GWM_MAX_HEAVY_SLOTS` 评估调优至 `2`（仍可配 `0..=slots`），且在请求进入 `heavy_sem` / `rpm_window` 排队等待超过 `1s` 时打 `queue_wait` 事件，完成后在 HTTP 响应头附带 `X-GW-Queue-Wait-Ms`。
9. **大附件上传与 `GW_WEB_GENERATION` 韧性增强**
   - 附件就绪后等待 `GWM_UPLOAD_SETTLE_MS`（默认 `600ms`）再点发送；
   - 提供可选策略开关（如 `GWM_UPLOAD_RETRY_FALLBACK_CHUNK=1`）：当同一大附件请求在 `<60s` 内连续 2 次触发 `GW_WEB_GENERATION` 时，可选回退至 `chunk` 模式做对照验证，帮助定位上游附件解析限制。
10. **调用方配套修复建议（`gwm_mcp` 侧，供调用方同步对齐）**
    - 在 `call_local_gwm_http` 请求头中显式透传 `X-GW-Timeout-Sec: <t_call>`，并（在网关修复后）对 `Carbon High` 将 `t_call` 提升至 `1200–1500s`（或改用流式 SSE / 异步任务端点），避免在 `900s` 截断正在完成的重推理；
    - `gwm_mcp` 对 `GW_WEB_GENERATION` 触发 900s 本地全站冷却过于激进（单次大附件生成波动会直接封锁整个本地网关 15 分钟，连轻量 `neon` `format` 都被封），建议区分全局故障（`GW_NOT_AUTHENTICATED`/`GW_WEB_LIMIT`）与单次模型生成抖动（`GW_WEB_GENERATION`/`GW_WEB_IDLE`）。

---

## 5. 可直接交付维护者的改动清单与验收标准

### 5.1 文件级改动清单

| 文件 | 改动项 | 优先级 |
| :--- | :--- | :---: |
| `rust/src/cdp.rs` | 1. `CdpRunOptions` 补齐超时/重试字段并支持 `GWM_*` 环境变量，默认 `first_signal_timeout_ms = 900_000`、`stalled_progress_timeout_ms = 900_000`，支持 `0` 禁用；取消 `.max(240_000)` 硬钳位；<br>2. `NetworkSignals` 增加 `StreamGenerate` 的 `Network.dataReceived` 字节/时间追踪与 `loadingFailed` 捕获；<br>3. 进展判定融合 `thoughtRawChars` 与 `stream_bytes_received`；<br>4. 修复 `expect_json` 隐式哨兵（取消默认自动嗅探或遵循三态 `Option<bool>`）并记录 `expect_json_mismatch`；<br>5. `execute_cdp_request` 增加 `max_retries`（默认 `3`、`GW_WEB_IDLE` 默认 `1`）、`retry_min_remaining_ms` 预算守卫、`parent_req_id`、`attempt` 与 `CancelDiagGuard` (`req_cancelled`)；<br>6. 缓存 `learned_zoom_scale`、延长 `viewport_fix` 后 settle 至 `400ms`、修正 `viewport_dpr_mismatch` 噪音；<br>7. `try_attach_prompt_file` 接入 `ui_op_lock` + `upload_settle_ms`；`eval_timeout` 提升至 `15s`；`req_err` 补齐可诊断字段。 | **P0/P1** |
| `rust/assets/page.js` | 1. `state` 增加 `thoughtRawChars`（不过滤 `visible()`）、`hasThinkingIndicator`、`thoughtsCollapsed`；<br>2. `knownFailure` / `banner` 返回受控脱敏 `errorClass` 枚举（不泄露用户正文）。 | **P0** |
| `rust/src/protocol.rs` | 1. `WorkerRequest.expect_json_object` 保持真实三态 `Option<bool>`（禁止将显式 `false` 折算为 `None`）；<br>2. 放宽 `is_valid_json_object` 支持末尾合法 fenced ```` ```json {...} ``` ```` 对象（或拆分严格/末尾模式）；<br>3. `WorkerRequest` 可选透传请求级超时/重试覆盖参数。 | **P0** |
| `rust/src/gateway.rs` | 1. `GatewayConfig` 显式持有超时与重试配置，传入 `LocalCdpPool`；<br>2. 解析可选请求头 `X-GW-First-Signal-Timeout-Sec`、`X-GW-Stalled-Timeout-Sec`、`X-GW-Max-Retries`、`X-GW-Expect-Json`（三态）；<br>3. SSE 心跳携带阶段与耗时注释；<br>4. `/healthz` 输出每槽实时阶段、`heavy_waiting`、`cooldown_remaining_sec`；<br>5. *(P1)* 复用 `DurableJobs` 暴露 HTTP 异步任务端点或 HTTP `/mcp` `--task-dir`。 | **P0/P1** |
| `rust/src/slots.rs` | 1. `LocalCdpPool` 维护每槽活跃运行态快照（供 `/healthz` 只读读取）、`learned_zoom_scale` 原子缓存；<br>2. 将内部重试纳入 `rpm_window` 统计并补发 `queue_wait` 诊断事件；<br>3. `is_heavy` 与超时配置贯通。 | **P0/P1** |
| `rust/src/cli.rs` & `cli_ops.rs` & `config.rs` | 1. 为 `gateway`/`worker`/`ask`/`mcp` 添加 `--first-signal-timeout-sec`、`--stalled-progress-timeout-sec`、`--heavy-*-timeout-sec`、`--max-retries`、`--retry-min-remaining-sec` CLI 参数及环境变量解析；<br>2. `gwm init` 生成的 `gateway.env` 模板补充注释化的新配置项与默认值说明。 | **P0** |

### 5.2 自动化验收测试标准（`cargo test`，Mock CDP 属性测试 + 故障注入）

> **测试铁律**：所有修复必须**先写失败测试（复现缺陷），再实施修复转绿**，并对核心路径做 Witness 断言（杜绝空壳测试）。

1. **配置与 `0` 禁用语义属性测试**：
   - 验证默认 `first_signal_timeout_ms == 900_000` 且 `stalled_progress_timeout_ms == 900_000`；
   - 验证优先级 `HTTP Header > CLI > GWM_* Env > Default`；
   - **边界反例**：配置 `0` 时，模拟思考静默超过任意短时钟步长，断言**永不触发 `first_signal_timeout` / `stalled_progress_timeout`**，仅在总 `timeout_sec` 到达时退出。
2. **折叠思考区 + `Network.dataReceived` 防误杀 Witness 测试**：
   - 故障注入：模拟 `Stop` 按钮存活、可见 `body=""`、折叠 `model-thoughts` `thoughtRawChars` 持续增长（或 `Network.dataReceived` 持续收包）超过 `stalled_progress_timeout` 的 2 倍时长 → 断言 **0 次误杀** 且最终 `req_ok`（并验证 Witness 计数器确认命中网络/折叠思考刷新路径）；
   - 对照故障注入：注入 `StreamGenerate` `Network.loadingFailed` 或 WebSocket 断连 → 断言在 `< 5s` 内快速退出，不挂死 15 分钟。
3. **`expect_json` 三态与静默丢弃回归测试**：
   - 构造以 `JSON_SUFFIX_SENTINEL` 结尾的 prompt，模拟 Gemini 返回「前置分析文字 + 末尾 ```` ```json {"ok":true} ``` ````」：
     - 未传 `X-GW-Expect-Json` 时，断言直接返回 `200 OK`、**0 次内部丢弃重试**；
     - 显式传 `X-GW-Expect-Json: 0` 时，断言绝对关闭校验；
     - 显式传 `X-GW-Expect-Json: 1` 且返回非法 JSON 时，断言日志必含 `step="expect_json_mismatch"`。
4. **重试预算守卫 + `req_cancelled` 账目守恒测试**：
   - 剩余预算 `< retry_min_remaining_ms` 时注入可重试错误，断言不再开启新 attempt；
   - 客户端主动中断 HTTP 连接，断言日志严格记录 `req_cancelled`（满足 `req_start == req_ok + req_err + req_cancelled`）且 tab 被清理；
   - 验证 `N` 次重试消耗 `N` 个 RPM 计数并共用同一 `parent_req_id`。
5. **视口补偿缓存 & 错误脱敏测试**：
   - 模拟持续 `dpr=2` 的 Chrome Profile 连续开启 5 个 tab：断言仅第 1 个 tab 出现学习补偿，第 2–5 个 tab `viewport_fix == 0` 且 `viewport_warn == 0`；
   - 注入含敏感业务字符串的 `GW_WEB_GENERATION` 页面文本，断言日志与 HTTP 错误体仅输出受控枚举 `error_class`，**0 字节泄露原文**。
6. **`upload_fallback -> chunk` 降级路径回归测试**：
   - 注入 `attach_timeout` 触发 `upload_fallback`，验证清理残留附件与草稿后降级 `chunk` 模式 `100%` 成功、不报 `GW_PROMPT_MISMATCH`。

### 5.3 实机端到端验收门槛（本机 Chrome + `gwm` 网关）

使用 `article_38` 同量级真实工作负载（混合 `140KB` `neon/high`、`167KB` `carbon/high` 2 路并发、`271KB` / `350KB` `carbon/high` 单路，调用方透传 `X-GW-Timeout-Sec: 1500`）连续执行 **10 次重推理调用**：
- **`stalled_progress_timeout` 误杀正在思考的任务**：**`0` 次**（当前 `7` 次）；
- **已产出 `req_ok` 回答被静默丢弃**：**`0` 次**（当前 `4` 次，含 `3` 次 6 分钟完整成果）；
- **`>150KB` `Carbon High` 端到端调用方成功率**：**`>= 80%`**（当前 `0 / 6 = 0%`）；
- **日志完整性与信噪比**：`req_start == req_ok + req_err + req_cancelled` **100% 守恒**，第 2 个 tab 起 `viewport_warn == 0`，所有 `GW_WEB_GENERATION` 100% 附带脱敏 `error_class` 与阶段耗时；
- **`/healthz` 可观测性**：重推理运行期间实时返回准确 `stage="thinking"`、`elapsed_sec`、`stream_bytes` 与 `attempt`。

---

## 6. v2.0.3（`76ff7a5` / `8807d17`）上线后实测复盘：`GW_WEB_GENERATION` 深度根因取证与增量建议

> **复盘日期**：2026-12-16 17:10 CST | **实测二进制**：`/root/.local/bin/gwm`（SHA-256 `13665fac...`，commit `8807d17`，`PID 3751544`）| **样本量**：横跨 v2.0.2 + v2.0.3 共 **64 条 `req_id`** 全量 `journalctl` 取证 + 同期 `mihomo` 代理流表 + 源码逐行核查。

### 6.1 v2.0.3 已验证生效的修复 `[已证明]`

- **900s 思考超时生效**：`v2.0.3` 期间 `GW_WEB_IDLE` 误杀从 v2.0.2 的 `7` 次降至 **`0` 次**；`attempt: 0` 在 `84,874` u16 上跑满 `696.1s` 未被 `240s` 提前掐断；
- **`error_class` 脱敏字段生效**：`step_err` / `req_err` 准确区分 `gen_encountered_error` 与 `gen_hard_time`，零正文泄露；
- **`req_cancelled` 账目守恒生效**：客户端断开后准确落盘 `req_cancelled`，零悬空日志；
- **短/中载与 `low` 思考稳定**：`hydrogen` 直发 `4/4 req_ok`（`13.1–23.6s`）、`neon/chat/low` 上传 `35,950` u16 `1/1 req_ok`（`21.3s`）、`carbon/chat/high` 上传 `59,976` u16 `1/1 req_ok`（`72.9s`）；`upload_ok` 总计 `43/43 = 100%`。

### 6.2 `GW_WEB_GENERATION`（`gen_encountered_error` / `gen_hard_time`）深度根因定锤

#### (1) 全量 64 条 `req_id` 聚类证据 `[已证明]`

| 分类（`delivery` / `effort` / `prompt_u16`） | 总数 | `req_ok` | `GW_WEB_GENERATION` | `GW_WEB_IDLE` | 耗时分布 |
| :--- | ---: | ---: | ---: | ---: | :--- |
| 直发（`direct`, `<= 24K`） | 14 | 11 | **0** | 0 | `13–35s` |
| 上传 + `effort="low"`（`34.8K–36.0K`） | 4 | **4** | **0** | 0 | `20–28s` |
| 上传 + `effort="high"` + `< 80K`（`59,976` u16, `carbon/high`） | 1 | **1** | **0** | 0 | `72.9s` |
| 上传 + `effort="high"` + `>= 84.9K`（v2.0.2 `carbon/high` `167–350K`） | 32 | 4* | **16** | 7 | 早败 `14–47s` (10) / 中晚败 `80–234s` (6) |
| 上传 + `effort="high"` + `84,874` u16（v2.0.3 `neon/high` 实测） | 5 | 0 | **3** | **0** | **`344.2s`** (`gen_hard_time`), **`696.1s` / `369.7s`** (`gen_encountered_error`) |

*\*v2.0.2 中 4 例 `req_ok` 曾被旧 `JSON_SUFFIX_SENTINEL` 丢弃，已在 `76ff7a5` 修复。*

#### (2) 四条核心发现（严格区分证据级别）

1. **非 DOM 误判、非代理断流 `[已证明]`**：
   - `rust/assets/page.js:613-624` 仅在 `<model-response>` **完整结束**（`!generating` 且 `Copy`/`Good response` 按钮可见）且正文以 Google 服务端错误句开头（`"I encountered an error doing what you asked."` / `"I'm having a hard time fulfilling your request."`）时才触发 `GW_WEB_GENERATION`；
   - 同期 `mihomo`（`TW-GCP-6904-HY2`）对 Gemini 域名 **0 报错**；且同一份 `84,874 B` Prompt（SHA-256 `1d1454e0...`）经同一代理走 `agy` API **2/2 成功**（`168.5s / 35.1KB`、`223.3s / 36.3KB`）；
   - 单槽独跑（`slot 1`、`slot 3`）同样复现，说明核心诱因是 **Gemini Web 后端在「文件上传 + `High` 思考 + `>=84K`」组合下主动返回生成错误**，并非单纯并发或网络中断。

2. **为何 `stream_bytes: 0` 且 `thought_raw_chars: 0`（发现 `gwm` 2 处真实观测盲区） `[已证明 + 待验证假设]`**：
   - **日志陈旧水位 Bug（`[已证明]`，`cdp.rs:2487`）**：`step_err` 打印的是上一轮轮询保存的 `last_stream_bytes`（仅在 `L2591` 更新），而非 `last_stream_bytes.max(stream_bytes)`，导致最终错误包到达时的字节增量被吞成 `0`；
   - **2026 流式 RPC 端点可能与 `StreamGenerate` 失配（`[已证明]` 实时抓流 + `[待验证假设]` 匹配失效）**：`cdp.rs:637` 的 `NetworkSignals` 仅匹配 `url.contains("StreamGenerate")`；但实测 `mihomo /connections` 在 `17:06:20`（`91.4K carbon/high` 生成期间）观测到 Chrome 发往 Gemini 的实时长连接域名为 **`geminiweb-pa.clients6.google.com:443`**（80s 内上行 `98,876 B`、下行 `45,673 B`）。由于 `req_ok` 未输出 `stream_bytes` / `thought_raw_chars`，目前没有任何正向 Witness 证明 `url.contains("StreamGenerate")` 或 `S.thoughtsContainer`（`model-thoughts`）在 2026 新版页面上实际命中！

3. **v2.0.3 残余 2 处轻微代码缺口 `[已证明]`**：
   - `cdp.rs:2907` & `slots.rs:1445`：`is_heavy` 仍写死为 `req.model == "gemini-4-carbon" && req.effort == "high"`，漏掉了大上下文 `neon/high`（导致其 `retry_min_remaining` 只有 `45s` 而非 `180s`，且绕过 `heavy_sem`）；
   - `cdp.rs:2252-2256`：`eval_timeout` 对所有 `effort != "default"` 仍为 `5s`；
   - `cdp.rs:1941-1988`：`try_attach_prompt_file` 仍在 `ui_op_lock` 之外，且 `attached && !uploading` 后无 `500–800ms` settle 缓冲。

4. **超长单行压缩 JSON 附件诱因 `[待验证假设]`**：
   - 本轮 `84,874` u16 失败样本（`1d1454e0...`）中有 **86.1%（`73,093` 字符）集中在 3 条超长单行 minified JSON**（最长单行 `31,272` 字符），而此前 v2.0.2 一次成功（`218.6s`）的 `140,646` u16 `neon/high` 样本为多行缩进格式；Gemini Web 的 `.txt` 附件解析管道在 `High` 思考下可能对超长单行 JSON 更容易触发后端异常。

### 6.3 面向 `gwm` v2.0.4 的增量改动清单（精准、低侵入）

| 优先级 | 文件与位置 | 改动项 | 验收标准 |
| :---: | :--- | :--- | :--- |
| **P0** | `rust/src/cdp.rs:637, 2487, 2815` | 1. `step_err` / `req_err` 改为记录 `last_stream_bytes.max(stream_bytes)`；<br>2. 在 **`req_ok` 与 `req_err` 双路径**统一记录 `stream_bytes`、`thought_raw_chars` 及命中的流式 RPC 脱敏 `host/path_prefix`（不含 query/payload）；<br>3. 核查 `geminiweb-pa.clients6.google.com` 实际流式 URL 子串并纳入 `NetworkSignals` 匹配，同时核查 2026 折叠思考区 DOM 选择器。 | 任意一次真实 `req_ok`（`high` 思考）日志中必出现 `stream_bytes > 0` 与 `thought_raw_chars > 0` 正向 Witness。 |
| **P1** | `rust/src/cdp.rs:1941-2256, 2907` & `slots.rs:1445` | 1. 将 `try_attach_prompt_file` 纳入 `ui_op_lock`，并在 `attached && !uploading` 后增加可配置 `GWM_UPLOAD_SETTLE_MS`（默认 `600ms`）；<br>2. 支持可选 `GWM_UPLOAD_FALLBACK_ON_GEN_ERR=1`：当同一请求 `attempt >= 1` 再次遇 `GW_WEB_GENERATION` 且 `delivery="upload"` 时，自动切换 `chunk` 发送以绕开 `.txt` 附件解析失败；<br>3. 扩展 `is_heavy` 为 `req.effort == "high" && (req.model == "gemini-4-carbon" || prompt_u16 > 50_000)`；`eval_timeout` 提至 `15s`。 | 1. 故障注入验证 `GW_WEB_GENERATION` 后切换 `chunk` 成功；<br>2. 大上下文 `neon/high` 正确进入 `heavy_sem` 与 `180s` 预算守卫。 |
| **P2** | `rust/src/gateway.rs` | HTTP 错误响应头补充 `X-GW-Error-Detail`（仅输出脱敏枚举如 `gen_encountered_error` / `gen_hard_time`），便于调用方在不查 `journalctl` 的情况下做精细化降级。 | `502/500` 响应头可观测具体脱敏错误类。 |

> **调用方侧协同优化（已同步落地于 `alpha_lab` `gwm_mcp`）**：全链路统一 `chat` 模式（放弃 `task`），按角色精准分 3 档（核心思考 `carbon-chat-high`、文章深度拆解 `reader` 保持 `neon-chat-high` 不降智、仅 `format/intake` 用 `neon-chat-low`）、透传 `X-GW-Timeout-Sec` 与 `X-GW-Max-Retries: 1`、并将 `GW_WEB_GENERATION` 移出全局 15 分钟冷却名单。

### 6.4 模型路由、Chat vs Task 模式与超长单行 `.txt` 附件实证补充（给 `gwm` 维护者）

1. **`chat` 模式 vs `task` 模式实测结论 `[已证明]`**：
   - 实测在当前 `--authuser 1` 账号上，`mode="task"`（裸模型名 / `-task`）直接返回 **`GW_TASK_UNAVAILABLE`**（`16:30:09` `#57`），而 `mode="chat"`（Temporary Chat）全档位可用且隔离上下文零串台（`hydrogen-chat` `4/4`、`neon-chat-low` `1/1`、`neon-chat-high` `26.8KB` `68.9s` 成功、`carbon-chat-high` `60KB` `72.9s` 成功）；
   - **建议优化**：
     - 网关/文档中明确建议外部调用方默认优先走 `-chat-high` / `-chat-med` / `-chat-low`（Temporary Chat），避免默认裸模型名落入 `task` 模式撞 `GW_TASK_UNAVAILABLE`；
     - 可考虑提供服务端配置开关（如 `GWM_DEFAULT_MODE=chat`），让裸模型名在不开放 Task 模式的账号上直接映射到 `chat`，减少调用方后缀混乱。
2. **`neon-chat-high` 并非不可用，问题精准定位在「超大单行压缩 JSON `.txt` 附件 + `High` 思考」 `[已证明 + 待验证假设]`**：
   - 同一台机器、同一版 `gwm` v2.0.3 上：`gemini-4-neon-chat-high` 上传 `26,850 B` 在 **`68.9s` 一次成功**；此前 v2.0.2 上传多行缩进格式 `140,646 B` 也在 **`218.6s` 一次成功**；
   - 唯独 `84,874 B` 的 `1a_x_reader` 样本（其中 **86.1% / 73 KB 被压在 3 条 2–3 万字符超长单行 minified JSON 里**）在 `delivery="upload"` 下连续 `3/3` 报 `GW_WEB_GENERATION`（`344s` / `696s` / `370s`），而同一份原文走 `agy` API `2/2` 在 `168–223s` 成功；
   - **建议 `gwm` 上传器侧做防御性规整（零信息损失）**：
     - 方案 A（推荐）：在 `delivery="upload"` 写入 `context_<nonce>.txt` 前，检测单行长度超过阈值（如 `> 4,096` 字符）的超长单行 JSON/文本时，提供可选的自动安全换行/轻度格式化或软折行（或仅对独立 JSON 行做 `serde_json::to_string_pretty`），同时做 `1-shot` A/B 验证（对照原单行 vs 折行 vs `chunk` 模式）确认是否根治 `gen_encountered_error`；
     - 方案 B：在 `attempt >= 1` 遇 `GW_WEB_GENERATION` 且 `delivery="upload"` 时自动切 `chunk` 模式重试（`GWM_UPLOAD_FALLBACK_ON_GEN_ERR=1`），避免连续 3 次用同一份 `.txt` 附件撞同一堵墙。
3. **重申 3 档最小清晰调用约定（消除路由混乱）**：
   - `gwm` 内部无需把不同模型/模式规则搞复杂，只要保持「`chat` 模式为默认推荐 + `effort`（`low`/`medium`/`high`）显式且正交 + `X-GW-Timeout-Sec` / `X-GW-Max-Retries` 严格尊重调用方预算」，调用方即可用最干净的 3 档对齐业务：
     - 深度推理/策略研发：`gemini-4-carbon-chat-high`
     - 长文机制拆解：`gemini-4-neon-chat-high`
     - 格式修复/轻量初筛：`gemini-4-neon-chat-low`

### 6.5 `v2.0.4` 实测复盘：`chunk` 回退必撞 `90s` `ack_hard_timeout`，建议彻底弃用 `chunk`、回归纯 `upload` + 充足超时 + `>=3` 次重试

> **实测样本**：`2026-12-16 17:39–17:48 CST`，`PID 3889976`（含 `executeGraphqlStream` 日志与 `upload -> chunk` 自动回退），`lead` 请求 `parent_req_id=ab75f5eec15d18f98bd73e238a751d6f`（`155,688` u16，`gemini-4-carbon-chat-high`）。

1. **实测正向突破（`[已证明]`）**：
   - `attempt 0`（`delivery="upload"`）新日志首次成功捕获 **`stream_rpc: "executeGraphqlStream"`** 与 **`stream_bytes: 36,268 B`**（证实 2026 网页端流式心跳已打通，`Carbon High` 在 `upload` 模式下确实已深度思考 5.2 分钟并流式回传 36 KB 数据，仅在 `314.9s` 时遇 Google 后端瞬时 `gen_encountered_error`）；
   - 同时发现 `thought_raw_chars` 仍为 `0`（折叠思考 DOM 选择器仍未命中，可依赖 `executeGraphqlStream` 字节数作为主心跳）。
2. **`chunk` 自动回退实测完全失效（`[已证明]`）**：
   - `attempt 1` 与 `attempt 2` 自动切换为 `delivery="chunk"`（`total_turns=7`），结果在 **第 2 块（`turn=1`）100% 复现 `step="ack_hard_timeout"` → `err="GW_WEB_IDLE"`**（`90,250ms`、`90,026ms`，`stream_bytes` 仅 `118 B` / `75 B`），直接撞上 `cdp.rs:220` 写死的 `ack_turn_hard_timeout_ms = 90_000`；
   - 在 `Carbon High` 下，把 155 KB 拆成 7 轮传块每一轮都可能触发慢思考，不仅白白消耗 `207s`，而且彻底失去了用 `upload` 重试拿到完整答案的机会（对比早期 `upload_fallback -> chunk` 也曾报 `GW_PROMPT_MISMATCH`）。
3. **最终建议（对齐 GCP MCP 成熟稳态策略，精简逻辑）**：
   - **彻底关闭/移除 `upload -> chunk` 自动回退**（默认 `GWM_UPLOAD_FALLBACK_ON_GEN_ERR=0` 或直接废弃 `chunk` 路径）：`delivery="upload"` 实测 `43/43 = 100% upload_ok` 且已跑通 `executeGraphqlStream`；
   - **纯 `upload` + 充足思考超时（`>=900s`）+ `>=3` 次同模式重试（合理退避 `8s / 15s / 30s`）**：遇 Google 后端瞬时 `gen_encountered_error` 时，直接开干净新 Tab 重新单文件 `upload` 重试 3 次以上（与之前最稳定的 GCP MCP 策略完全一致），不切 `chunk`、不拆多轮；
   - 若仍需针对 3 万字符超长单行 JSON 附件降错，在**单文件 `upload` 写入 `.txt` 前做安全换行/格式化**即可，依然坚持单文件 `upload`。
