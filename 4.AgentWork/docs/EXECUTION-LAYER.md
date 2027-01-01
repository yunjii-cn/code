# AW 执行层落地记录（L2 自主执行 + 内部执行后端）

> 2026-12-29 实施。结论先行：AW 并非「缺执行层」，而是已有 **L1 确定性命令执行（`mcp-bridge`）+ L3 编排骨架 + L4 门面**，缺的是把它们串起来的 **L2 自主 Agent 执行层**。本轮补齐 L2 与内部 CLI 执行后端，形成「通用对话 + 项目开发」两条真实链路。

## 1. 分层与文件清单

| 层 | 模块 | 状态 |
|---|---|---|
| L4 门面 | `ChatPanel.tsx`、`TaskBoard.tsx` | 真实事件与结果（含 DAG 执行回执、工具审批卡片、diff 回放） |
| L3 编排 | `Orchestrator` / `DagScheduler` / `Coder` | P2 已接通真实规划 + 就绪任务分发；P4 已接入 `Coder::write_artifact` 与文件快照验收；P5 桌面端可选「结构化 Coder」后端 |
| **L2 自主执行层** | `agent-team/src/{agent_loop,approval,approval_policy,acp,acp_session,workspace_lease}.rs`（新增） | **补齐**：Agent Loop + tools 调度 + 流式事件 + 可中断 + 工具审批 + 持久化策略中心 + 常驻 ACP 会话（历史落盘/重启恢复）+ 工作目录并发租约仲裁 |
| **L1 协议与工具** | `timeflow-ai/src/tools.rs`、`llm.rs`、`tool_provider.rs`（扩展） | **补齐**：OpenAI function-calling、SSE 流式解析、工具 schema 暴露 |
| **L1 内部执行后端** | `agent-team/src/executor.rs`（新增） | **补齐**：Claude Code / OpenCode / Codex 适配器 |
| L1 命令执行 | `apps/mcp-bridge/src/server.rs` | 既有生产级实现，未改 |

## 2. 关键接口

- `LlmEngine::chat_with_tools(messages, tools)`：带工具定义的补全（默认实现忽略工具，保持 Ollama/Mock 兼容）。
- `LlmEngine::chat_stream_with_tools(messages, tools, tx)`：SSE 流式 + 分片 `tool_calls` 累积；非 SSE 响应自动回退 JSON 解析。`OpenAiEngine` 覆写，兼容 Strata-T8 18080。
- `LlmMessage::to_openai_value()`：标准 `tool_call_id` / `tool_calls` 结构，避免简化 JSON 被兼容端点拒绝。
- `ToolProvider::tool_definitions()`：工具定义与执行同源；`FileToolProvider` 暴露 `file/read`、`file/write`、`file/list`（root 边界已由 `resolve()` 校验）。
- `AgentLoop::run(prompt)`：迭代 `chat_stream_with_tools → ToolRegistry::execute → tool 消息回填`，逐轮发 `StreamEvent::{Thinking, ToolCall, Error, Done}`，写 `SessionStore`（`<root>/.aw/sessions/state.db`，含 `tool_traces`），默认上限 8 轮、单次工具输出 8000 字符。
- 桌面端：`stream_agent_thinking` 由 5 句硬编码改为真实 `AgentLoop`；新增 `agent_chat` 与 `execute_project_task` 命令。

## 3. 实测（本地 Qwen4-35B-A3B UD-Q4_K_XL + MTP，32K）

| 用例 | 命令 | 结果 |
|---|---|---|
| P0 工具调用 | `cargo run -p agent-team --example agent_loop_strata` | 2 轮 / 1 次 `file/read` / 943 tokens / **1334 ms**；读出 `demo.txt` 验证码 `AW-L2-7749`，事件序 `tool_call→tool_call→thinking→done`，SQLite `sessions` + `tool_traces` 落盘正确 |
| P1 项目开发 | `cargo run -p agent-team --example executor_claude_smoke` | Claude Code SIMPLE 后端 / 4 轮 / **7393 ms**；`main.py` 41→42、删过时 BUG 注释、运行验证输出 42；1190 cache_creation + 3309 cache_read + 245 output |
| 单测 | `cargo test -p agent-team` | 全部通过（含 AgentLoop 与 ExecutorAdapter 新增单测） |
| 前端构建 | `npm run build`（`apps/desktop`） | 通过 |

## 4. 语义边界与 Windows 适配坑

- **不做第二协调者**：`ExecutorAdapter` 封装的 Claude Code / OpenCode / Codex 是 AW 执行任务时选用的**内部后端**，不是 AW 把任务派给另一个 AI 协调者；协调、判停、验收与 L0/事件写权威仍归 TK/PM（`PM-AW-DISPATCH-CONTRACT.md`）。
- **Windows `.cmd` 启动**：`where claude` 同时返回无扩展名脚本与 `claude.cmd`，`CreateProcess` 对二者均报 os error 193。`resolve_launcher()` 优先按 `exe > cmd/bat > 无扩展名` 选路径，并从 `.cmd` 内容解析出真实 `claude.exe` 或 `node + *.js`，无法解析才回退 `cmd.exe /D /S /C`。
- **Claude Code 端点**：`ANTHROPIC_BASE_URL` 不带 `/v1`，需 `CLAUDE_CODE_SIMPLE=1` 与 32K 上下文；OpenCode 钉死 `1.19.6` V1 配置，输入上限 28672 才触发压缩。

## 5. P2：真实 DAG 规划与执行分发（2026-12-29 续）

在 `agent-team/src/dag_executor.rs` 新增规划与分发粘合层，调度逻辑保持纯逻辑、执行器通过闭包注入：

| 接口 | 作用 |
|---|---|
| `plan_dag(engine, model, requirement, max_tasks)` | 用 AW 已配置的 `LlmEngine` 驱动 `Orchestrator` 输出结构化 `TaskDag` |
| `build_task_prompt` / `build_request` | 把需求、任务说明、验收标准、工作目录与失败反馈组装成执行提示词 |
| `execute_step_with` / `execute_step` | `scheduler.step()` → 对 `AssignTask` / `RetryTask` 调 `ExecutorAdapter::run` → `TaskCompleted` → `TaskMerged`（或 `TaskFailed`），产出 `TaskExecutionRecord` |

桌面端接线：
- `plan_workflow(requirement, use_llm)`：默认走真实 LLM 规划，失败时把原因写入 `action_log` 并回退 `build_demo_dag`（UI 不中断）；`use_llm=false` 显式演示。
- `execute_workflow_step(executor)`：执行所有就绪任务并回写状态机；`WorkflowState` / `WorkflowOverview` 新增 `execution_records`（最近 50 条），`TaskBoard.tsx` 新增「真实 LLM 规划」开关、「执行就绪任务」按钮与执行回执卡片。
- `execute_project_task` 与 `execute_workflow_step` 共用 `build_dag_options`，工作目录统一限制在 `repo_path` 内。

实测：`cargo run -p agent-team --example dag_executor_strata`（Qwen4 规划 + Claude Code 内部后端）→ **规划 3591 ms / 执行 13497 ms / 总 17089 ms**，DAG `progress=(1,1)`、`Merged`，正确生成 `hello.txt="ok"` 与 `check.py`。注意 32K 下 Qwen4 倾向把小需求合并为 1 个任务，复杂需求仍建议拆得更明确。`cargo test -p agent-team` 771+11+10 全过，`cargo test -p timeflow-ai` 78 全过，`npm run build`（`apps/desktop`）与关键 crate check 均通过。

## 6. P3：真实进度、自动验收与 Coder 落盘（2026-12-29 续）

- `orchestrator.rs` 抽出 `review_with_engine(&dyn LlmEngine, ...)`，`Orchestrator::review` 委托给它；`dag_executor.rs` 新增 `DagReviewer` trait 与 `OrchestratorReviewer`。
- `DagExecutionOptions` 新增 `event_sink: Option<EventSink>` 与 `reviewer: Option<Arc<dyn DagReviewer>>`；`apply_result` 按真实状态发射 `StreamEvent::Progress`（Running 30 → Verifying 80 → Merged / Failed / VerifyFailed 100），验收 FAIL 时走 `TaskVerifyFailed` → `retry_task` 自动重试一次（附验收反馈），仍失败则 `VerifyFailed`。
- `commands/team.rs`：`execute_workflow_step(executor, auto_review, app_handle)` 注入 `agent_stream` 进度事件与可选 `OrchestratorReviewer`；`stream_task_progress` 改为按当前 DAG 真实状态重放进度（不再 sleep 模拟）。`TaskBoard.tsx` 新增「自动验收」开关与实时进度条。
- `coder.rs`：`Coder::write_artifact(&CodeArtifact, root)` 将 create / modify / delete 落盘到 `root` 下，复用 `ensure_within_root` 做越界校验。

实测：`AUTO_REVIEW=1 cargo run -p agent-team --example dag_executor_strata` → Qwen4 规划出 2 个任务（45607 ms），Claude Code 内部后端逐轮执行（18435 ms + 19889 ms），进度事件 `Running→Verifying→Merged` 逐任务真实发射，自动验收均 PASS，总 88619 ms，`progress=(2,2)`，`hello.txt="ok"` 与 `check.py` 正确。`cargo test -p agent-team` 774+11+10 全过，`timeflow-ai` 78 全过，`npm run build` 与关键 crate check 通过。

## 7. P4：真实中断 + 文件快照验收与 Coder 落盘（2026-12-29 续）

### P4a ChatPanel 停止 → 中断后端 AgentLoop

- `agent_loop.rs` 新增 `CancelToken`（`tokio::sync::watch`，内部保留 receiver 保证 `cancel()` 生效）；`AgentLoop::with_cancel`。
- `run()` 在**模型流式请求**与**工具执行**两处用 `select!` 竞速 `CancelToken`：中断即丢弃正在进行的 future 并 `abort` 收集任务，收尾仍落盘会话并发送 `Done { summary: "[已中断]" }`；结果新增 `cancelled: bool`。
- 桌面端 `TeamState.agent_cancels` 按 run ID 管理令牌，`stream_agent_thinking(requirement, session_id)` 绑定令牌，`cancel_agent_stream(session_id)` 触发中断；`ChatPanel` 停止按钮调用它并忽略迟到事件，`tauri.ts` 同步暴露。

实测：`CANCEL_AFTER_MS=300 cargo run -p agent-team --example agent_loop_strata` → **1359 ms 真实中断**，`cancelled=true`、`content=[已中断]`、`rounds=1`、`tool_calls=0`；非中断回归 2 轮 / 943 tokens / 5284 ms，正确读出验证码 `AW-L2-7749`。

### P4b 文件快照验收 + `Coder::write_artifact` 接入 DAG

- 新增 `workspace_snapshot.rs`：`WorkspaceSnapshot::capture(root)` 采集相对路径指纹；`diff(after, root)` 产出 Added / Modified / Deleted 与变动文件内容；`render_evidence()` 渲染为文本证据。忽略 `.git` / `target` / `node_modules` / `.aw` / `__pycache__` / `.venv` / `dist`，上限 500 文件、单文件 2 MB、证据 12000 字。
- `DagExecutionOptions` 新增 `artifact_coder: Option<Arc<Coder>>` 与 `capture_snapshot: bool`；`run_task_attempt` 在 `artifact_coder` 存在时走 `Coder::execute`（失败重试则 `retry_with_errors`）→ `Coder::write_artifact` 落盘，不再调用 CLI 执行器。
- `apply_result` 每次尝试前后采集快照，把「执行输出 + 工作目录文件快照 diff」交给 `DagReviewer::review`，`TaskExecutionRecord.files_changed` 回写变动文件；`TaskBoard.tsx` 执行回执展示文件快照标签。

实测：
| 用例 | 命令 | 结果 |
|---|---|---|
| Coder 产物 + 快照验收 | `cargo run -p agent-team --example coder_snapshot_strata` | Qwen4 Coder 生成 `CodeArtifact` → 落盘 `hello.txt="ok"` → `files_changed=["hello.txt"]` → 快照证据驱动自动验收 **PASS**，总 **9838 ms** |
| CLI 后端 + 快照验收 | `AUTO_REVIEW=1 cargo run -p agent-team --example dag_executor_strata` | Claude Code 后端执行，`files_changed=["check.py","hello.txt"]`，自动验收 **PASS**，总 **34341 ms** |

回归：`cargo test -p agent-team` 780+11+10、`cargo test -p timeflow-ai` 78、`npm run build`（`apps/desktop`）、`cargo check -p aw-desktop -p aw-brain-api -p aw-mcp-bridge` 全通过。

## 8. P5：结构化 Coder 后端、工具审批与 diff 回放（2026-12-29 续）

### P5a 桌面端接通「结构化 Coder」执行后端

- `commands/team.rs` 新增 `build_coder()`：以当前 AW 配置的 `LlmEngine` 构造 `Coder`；`build_dag_options` 识别 `executor="coder"` 时注入 `artifact_coder`，走 `Coder::execute → write_artifact` + 文件快照验收，不经 CLI 后端。
- `execute_project_task` 同样支持 `coder`，直接产出结构化 `CodeArtifact` 并落盘，返回文件清单。
- `TaskBoard.tsx` 内部执行后端下拉新增「结构化 Coder（JSON 产物落盘）」，DAG 与单需求两条链路均可选。

### P5b 工具审批（两阶段通道，消除快速回传竞态）

- 新增 `approval.rs`：`ApprovalDecision` / `ApprovalRequest` / `ToolApprover`（`prepare` 同步准备 + `approve` 异步等待）、`ReadOnlyApprover`、`AllowAllApprover`。
- `StreamEvent` 新增 `ApprovalRequired { approval_id, tool_name, arguments }`；`AgentLoop::with_approver` 在工具执行前请求决策，拒绝时不执行工具、记录 failed trace 并把拒绝原因回填给模型继续答复。
- ⚠️ **竞态修复**：初版「先发审批事件、再由 `approve()` 注册 oneshot 通道」会在前端快速回传时丢决策并挂起；现改为 `prepare()` 在 `emit(ApprovalRequired)` **之前**同步注册通道，`approve()` 仅等待。已补单测 `agent_loop_fast_approval_reply_does_not_hang`（3s 超时守护）。
- 桌面端 `TeamState` 增 `approvals` / `approval_enabled` / `receivers`，`DesktopApprover` 实现两阶段桥；新增 `set_tool_approval`、`approve_tool_call` 命令；`ChatPanel` 增加「工具审批（写操作需确认）」开关与待审批卡片（允许 / 拒绝）。默认关闭，避免无交互时挂起。

实测（`examples/agent_loop_approval_strata.rs`，真实本地 Qwen4）：
| 决策 | 结果 |
|---|---|
| `APPROVAL_DECISION=deny` | 事件序 `tool_call→approval_required→tool_call→thinking→done`；`file/read status=failed`，工具未执行，模型依据拒绝原因给出答复（29748 ms） |
| `APPROVAL_DECISION=allow` | `file/read status=success`，正确读出验证码 `AW-AP-3351`（20248 ms） |

### P5c diff 回放

- `commands/team.rs` 新增 `capture_workspace_baseline` / `get_workspace_diff`；`execute_workflow_step` 执行前自动采集基线（`WorkspaceSnapshot::capture`），执行后由 `baseline.diff(current, root)` 回放 Added / Modified / Deleted 与文件内容。
- `TaskBoard.tsx` 新增「diff 回放」按钮与文件卡片（A/M/D 徽章 + 内容预览），无基线时首次点击自动设置基线。

回归：`cargo test -p agent-team` 783+11+10 全过、`cargo test -p timeflow-ai` 78 全过（其中 `search::tests::test_search_database_query` 偶发 flaky，Mock embedding 哈希并列所致，复测通过，本轮未改 `timeflow-ai`）、`npm run build`（含 `tsc`）、`cargo check -p aw-desktop -p aw-brain-api -p aw-mcp-bridge` 全通过。

## 9. P6：审批策略持久化与常驻 ACP 会话（2026-12-29 续）

### P6a 审批策略中心（落盘规则 + 优先级短路）

- 新增 `approval_policy.rs`：`ApprovalScope`（`global` < `tool` < `tool_params`，精度越高优先级越高）、`ApprovalRule`、`ApprovalPolicy` / `ApprovalPolicyStore`（`<root>/.aw/approval-policy.json`，自动建父目录）、`params_fingerprint`（FNV-1a 64 位，键顺序无关）、`PolicyApprover`（命中规则直接决策，未命中才回退交互审批器；无规则且无交互器时默认 Deny）。
- 桌面端 `commands/team.rs`：`TeamState.pending_approval_requests` 保存待决策请求详情；`approve_tool_call(approval_id, allowed, remember_scope)` 支持 `tool` / `params` / `global` 作用域落盘；新增 `get_approval_policy` / `add_approval_rule` / `remove_approval_rule` / `clear_approval_rules` 命令；`stream_agent_thinking` 用 `PolicyApprover(DesktopApprover)` 组合。
- `ChatPanel.tsx`：审批卡片增加「允许（仅本次）/ 总是允许该工具 / 允许此参数 / 拒绝（仅本次）/ 总是拒绝该工具」；页脚新增「审批策略中心 (N)」折叠面板，可查看、删除、清空规则。
- 实测（`examples/approval_policy_strata.rs`，真实本地 Qwen4）：首轮弹窗 `prompted=1` 并记住参数级 Allow 规则；重新打开策略文件（模拟重启）后同请求 `prompted=0`、读出验证码 `AW-POL-7749`（1259 ms + 637 ms），持久化与短路生效。

### P6b AgentLoop 常驻上下文与 ACP stdio 桥

- `agent_loop.rs`：`with_history(Vec<LlmMessage>)` 注入历史上下文，`AgentLoopResult.messages` 导出完整对话历史（含最终 assistant 消息），供常驻会话跨轮复用。
- 新增 `acp.rs` + `examples/acp_stdio.rs`：ACP v1 JSON-RPC 2.0 stdio 常驻服务。
  - client → server：`initialize` / `session/new` / `session/prompt` / `session/cancel` / `ping`；
  - server → client：`session/update` 通知（`agent_message_chunk` / `tool_call` / `tool_call_update`）与 `session/request_permission` 请求（allow_once / allow_always_tool / allow_always_params / reject_once / reject_always_tool）；
  - 会话历史按 `user` 消息边界裁剪（`trim_history`），避免切断 `tool_calls` ↔ `tool` 结果配对；
  - 权限决策经 `PolicyApprover(AcpToolApprover)` 复用 P6a 策略中心，命中规则即跳过客户端弹窗。
- 端到端实测（`tests/acp_stdio_e2e.py`，真实本地 Qwen4）：`initialize` → `session/new` → 首轮 prompt（权限请求 1 次 + 参数级规则落盘）→ 同会话次轮 prompt（权限请求 0 次）→ 第三轮追问文件名，正确继承历史上下文答出 `demo.txt`，全链路 PASS。

回归：`cargo test -p agent-team` **790+11+10**、`cargo test -p timeflow-ai` **78**、`npm run build`（含 `tsc`）、`cargo check -p aw-desktop -p aw-brain-api -p aw-mcp-bridge` 全通过。

## 10. P7：ACP 会话历史落盘与工作目录并发租约仲裁（2026-12-29 续）

### P7a 会话历史落盘 + `session/load` 恢复

- 新增 `acp_session.rs`：`AcpSessionRecord` / `AcpSessionStore`，每会话一个 `<root>/.aw/acp-sessions/<sessionId>.json`（原子写 tmp + rename），记录 `cwd`、完整 `history: Vec<LlmMessage>`、归属 `owner` 与时间戳；会话 ID 只接受 `[A-Za-z0-9_-]` 防路径穿越。
- ⚠️ **跨进程 ID 唯一性修复**：原先 `next_session_id` 每进程从 1 起，落盘后多进程会撞 `sess_2`；现改为 `sess_{timestamp_ms}_{pid}_{seq}`。
- `acp.rs`：`initialize` 声明 `serverCapabilities.loadSession: true`；`session/new` 落盘初始记录、`session/prompt` 完成后保存历史；新增 `session/load`（按 `user` 边界裁剪后恢复上下文）、`session/list`、`session/delete`，后两者按 `owner` 过滤。

### P7b 工作目录并发租约仲裁

- 新增 `workspace_lease.rs`：`WorkspaceLease` / `WorkspaceLeaseStore` / `WorkspaceLeaseGuard`，落盘 `<root>/.aw/workspace-lease.json`。
  - 原子 `create_new(true)` 抢占，避免双进程同时拿到所有权；
  - TTL（默认 60s，`AW_ACP_LEASE_TTL`）+ 心跳续期（每 TTL/3），异常退出后过期自动接管；
  - 同 `owner` 重入（保留 token，刷新 session_id 与过期时间）；
  - 续期/释放均校验 token，防止误删新持有者租约；`Drop` 自动释放。
- `acp.rs`：`initialize.clientInfo.name`（或 `AW_ACP_CLIENT_ID`）为客户端身份；`session/new` 抢占、`session/prompt` 续期、后台心跳；冲突返回 `-32009 WORKSPACE_LEASE_CONFLICT`，跨客户端 `session/load` 返回 `-32010 SESSION_OWNED_BY_OTHER_CLIENT`；`AW_ACP_NO_LEASE=1` 可关闭（仅调试）。

实测（`tests/acp_restart_lease_e2e.py`，真实本地 Qwen4）：
`client-A` 新建会话 → prompt 读 `demo.txt`（权限请求 1 次 + 参数级策略落盘、会话历史落盘）→ `client-B` 并发 `session/new` 得 `-32009`、`session/load` 得 `-32010` → `client-A` 退出释放租约 → `client-B` 抢占成功 → `client-A` 重启 `session/load` 恢复 4 条历史并追问文件名，正确答出 `demo.txt`、权限请求 0 次，全链路 PASS。原有 `acp_stdio_e2e.py` 回归 PASS。

回归：`cargo test -p agent-team` **794+11+10**、`cargo test -p timeflow-ai` **78**、`npm run build`（含 `tsc`）、`cargo check -p aw-desktop -p aw-brain-api -p aw-mcp-bridge` 全通过。

## 11. P8：协议与状态机深度打磨、桌面端统一视图（2026-12-29 续）

### P8a ACP 协议与状态机加固

- **同会话串行**：`active_prompts` 保证同一会话同时只有一个 `session/prompt`，并发请求返回 `-32008 SESSION_BUSY`（结构化 `data.sessionId`）；不同会话仍可并发。
- **结构化错误**：所有错误响应附 `error.data.code` 及上下文（owner / sessionId / pid / cwd / root / current / requested），客户端无需解析 message 文本。
- **权限请求生命周期**：`permission_owners` 记录会话→未决请求 ID，`session/cancel`、prompt 正常结束或异常时统一 `clear_session_permissions`，避免 oneshot 悬挂；stdin EOF 前先排空输出队列再释放租约。
- **边界与身份校验**：`cwd` 必须位于 `config.root` 之内（词法规范化 `..`，拒绝 `-32006 INVALID_CWD`），防止把 `.aw/workspace-lease.json` 写到 root 之外；`clientInfo.name` 限 1~64 位 `[A-Za-z0-9_.-]`；已初始化后禁止 `initialize` 静默切换身份（`-32007 CLIENT_ID_MISMATCH`）。
- **并发文件写入**：`AcpSessionStore::save` 临时文件名带 `session_id + pid + seq`，避免多会话并发保存互相踩踏。
- **租约强制接管协议**：新增 `session/lease_info` 与 `session/takeover_lease`（必须 `confirm=true`、记录 `force_reason`，写 `<root>/.aw/workspace-lease-audit.jsonl` 审计日志）。
- ⚠️ **实测修复的租约竞态**：同 owner 重入时新旧 `WorkspaceLeaseGuard` 共用同一 token，替换旧 Guard 会触发其 `Drop` 把新续期的租约文件删除。现新增 `detach()`，ACP 替换 Guard 前先 detach 旧值，并补单测。

### P8b 桌面端 ACP 会话视图与租约管理

- `commands/team.rs` 新增 `list_acp_sessions` / `get_acp_session_history` / `delete_acp_session` / `get_workspace_lease` / `release_workspace_lease(confirm, reason)`；与独立 ACP 进程共享 `<repo_path>/.aw/`，并复用强制接管审计。
- `ChatPanel.tsx` 页脚新增克制的「ACP 会话与租约」折叠面板：查看租约持有者、强制释放、浏览/删除 ACP 会话与历史。

### P8c 附带修复：消除 `timeflow-ai` 既有 flaky

- `EmbeddingIndex::search` 同分按 `snapshot_id` 升序打破平局，避免 `HashMap` 随机迭代顺序造成结果不稳定；`search::tests::test_search_database_query` 改用与目标快照完全一致的文本查询（Mock hashing-trick 不做中文语义分词）。连续 5 次运行 `cargo test -p timeflow-ai` 均 78 全过。

实测（`tests/acp_polish_e2e.py`，真实本地 Qwen4）：clientInfo 注入拦截 `-32602`、cwd 越界 `-32006`、同会话并发 `-32008 SESSION_BUSY`、身份切换 `-32007`、未确认接管 `-32602 CONFIRM_REQUIRED`、确认接管 + 审计日志、原持有者 `-32009 WORKSPACE_LEASE_LOST`、`session/cancel` 清理未决权限并使 prompt 立即 `cancelled` 收尾，全链路 PASS；原有 `acp_stdio_e2e.py` 与 `acp_restart_lease_e2e.py` 回归 PASS。

回归：`cargo test -p agent-team` **797+11+10**、`cargo test -p timeflow-ai` **78×5 稳定通过**、`npm run build`（含 `tsc`）、`cargo check -p aw-desktop -p aw-brain-api -p aw-mcp-bridge` 全通过。

## 12. P9：会话双向导入与文件级 diff 合并（2026-12-30 续，§12 剩余项收官）

### P9a 桌面端 `ChatPanel` ↔ 独立 ACP 会话历史双向导入

- 新增 core `session_bridge.rs`：`LlmMessage` ↔ `TurnRecord`、`AcpSessionRecord` ↔ `SessionRecord` 转换；
  `import_acp_session` / `export_messages_to_acp` / `export_session_to_acp` / `append_turn_to_acp`，
  以及 `AcpSessionStore::generate_id()`（`sess_{ms}_{pid}_{seq}`）。
- **身份与所有权边界**：`session/load` 要求 `record.owner == clientInfo.name`，故导入外部客户端会话时
  **原文件保持不动**，另派生一份 `owner="aw-desktop"` 的关联 ACP 会话 + SQLite 记录（`acp:<linkedId>`，
  `tags=["acp-import","source:<源ID>"]`）；桌面端导出时由调用方显式指定目标 `owner`，绝不冒充其他客户端。
- `stream_agent_thinking` 新增 `acp_session_id`：关联会话时用 `AgentLoop::with_history` 注入真实历史
  （而非仅前端文本上下文），每轮结束后写回 ACP 会话文件与 SQLite；非关联会话行为不变。
- 桌面命令：`import_acp_session_to_desktop` / `list_desktop_sessions` / `load_desktop_session` /
  `export_chat_to_acp` / `export_desktop_session_to_acp`。`ChatPanel` ACP 面板每条会话增加「导入对话」，
  页脚增加「导出当前对话」与桌面 SQLite 会话重载列表，标题栏显示关联状态与「解除」。
- 实测（`tests/session_bridge_e2e.py` + 示例 `session_bridge_demo`）：外部 `dyt` 会话导入派生后，
  `aw-desktop` 可 `session/load`、`dyt` 被 `-32010` 拦截；桌面导出的会话反之；原会话文件字节不变。

### P9b 文件级 diff 合并策略（保留租约独占）

- 新增 core `file_merge.rs`：目录检查点（`save_checkpoint` / `list_checkpoints` /
  `checkpoint_path` / `delete_checkpoint`，落在 `<root>/.aw/workspace-checkpoints/`）与
  行级 diff3 三路合并（`three_way_merge_lines` / `merge_directories`）。
- **不绕过租约**：租约仍保证写独占；多客户端改动以检查点形式显式带入，由持有租约的桌面端
  逐文件预览/决策/应用。`apply=false` 仅产出报告，`apply=true` 才以临时文件 + rename 写入 ours 目录。
- 状态机：`identical` / `ours_only` / `theirs_only` / `auto_merged` / `conflict` /
  `delete_vs_modify` / `binary` / `skipped`；冲突文件支持逐文件策略 `auto`（不覆盖，默认）/
  `ours` / `theirs` / `markers`（冲突标记），单侧删除可自动传播，二进制与超限文件安全跳过。
- 桌面命令：`save_workspace_checkpoint` / `list_workspace_checkpoints` /
  `delete_workspace_checkpoint` / `preview_file_merge` / `apply_file_merge`；`ChatPanel` 页脚新增
  「文件合并」折叠面板（保存检查点、选基线/对方、预览、逐文件策略、应用）。
- 实测（`tests/file_merge_e2e.py` + 示例 `file_merge_demo`）：检查点元数据、不重叠改动自动合并、
  同区域冲突与删除/修改冲突按策略应用、新增文件合入全链路 PASS。

回归：`cargo test -p agent-team` **805+11+10**、`cargo test -p timeflow-ai` **78**、
`npm run build`（含 `tsc`）、`cargo check -p aw-desktop -p aw-brain-api -p aw-mcp-bridge` 全通过；
原有三个 ACP 端到端脚本回归通过。§12 两项剩余项已全部完成。

## 13. P10：生产可靠性深度打磨（2026-12-30 续）

围绕「长会话不炸窗口、坏工具不挂死、误合并可回滚、重复导入不堆积」四项生产风险加固。

### P10a 上下文预算与历史协议治理

- 新增 `context_budget.rs`：`sanitize_history` 修复 OpenAI 兼容端点要求的 `tool_calls ↔ tool` 严格配对
  （去孤立 tool / 去重 id / 补齐缺失结果 / 丢弃未完成的工具调用组 / 空 `tool_calls` 归一为文本 assistant / 剥离重复 system），
  `fit_history` 按字符预算与 `user` 轮次边界裁剪，最近一轮超预算时仅压缩 `tool` 输出与过长文本，
  **绝不切断工具调用配对**。
- `AgentLoopConfig` 新增 `max_history_chars`（默认 `24000`，env `AW_MAX_HISTORY_CHARS`，`0` 关闭裁剪），
  每轮模型调用前治理，`AgentLoopResult.history_trimmed` 暴露是否裁剪；`acp::trim_history` 复用 `sanitize_history`，
  ACP `session/load` 与桌面导入历史同享协议保护。适配本地 32K Qwen4 窗口。

### P10b 工具执行与审批等待超时

- `AgentLoopConfig` 新增 `tool_timeout_secs`（默认 `60`，env `AW_TOOL_TIMEOUT_SECS`）与
  `approval_timeout_secs`（默认 `300`，env `AW_APPROVAL_TIMEOUT_SECS`），`0` 表示不限制。
- 工具超时与审批无回传均**不终止会话**：统一产出 `ToolCallStatus::Failed` 并把失败原因回填给模型继续答复，
  同时保持 tool 结果配对完整；审批超时语义为「自动拒绝」，与策略中心 Deny 路径一致。

### P10c 合并应用自动备份与回滚

- `merge_directories(apply=true)` 写 ours 前，自动为所有受影响路径生成精确备份检查点
  `pre_merge_<ms>_<pid>`（`<root>/.aw/workspace-checkpoints/`），`CheckpointInfo.paths` 记录清单；
  备份失败则不改动 ours。`MergeReport.backup_checkpoint` 返回备份名（DTO 统一 camelCase）。
- 新增 `rollback_merge_backup`：恢复备份中保存的文件、删除备份时不存在的（合并新增）文件、不触碰清单外文件；
  先全量读入再写，避免半回滚。
- 桌面端新增 `rollback_file_merge` 命令与 ChatPanel「回滚合并」按钮，应用成功后提示备份名。

### P10d 会话导入幂等

- `import_acp_session` 按 `source:<源ID>` + `acp-import` 标签查找既有派生会话，
  若关联 ACP 文件存在且 owner 匹配则复用 ID 并刷新历史，重复点击「导入对话」不再堆积重复会话与文件；
  `ImportedSession.deduplicated` 标识是否复用。

实测与回归：新增单测 9 项（上下文预算 4、AgentLoop 超时与预算 3、合并备份回滚 1、导入幂等 1），
`file_merge_e2e.py` 与 `session_bridge_e2e.py` 扩展覆盖回滚与幂等；
`cargo test -p agent-team` **814+11+10**、`timeflow-ai` **78**、
`npm run build` / `npm run check`、`cargo check -p aw-desktop -p aw-brain-api -p aw-mcp-bridge` 与全部 E2E 通过。

## 14. P11：设置可视化、ACP 字符预算与手工冲突编辑（2026-12-30 续）

把 P10 的「命令行参数级」能力收敛成用户可控设置，并补齐历史预算与冲突解决最后两处体验缺口。

### P11a 执行层预算与超时设置 UI

- 新增 `execution_settings.rs`：`ExecutionSettings { max_history_chars, acp_history_chars, tool_timeout_secs, approval_timeout_secs }`，
  持久化至 `<root>/.aw/execution-settings.json`（原子写、支持部分字段、范围校验、`0` 表示关闭限制）。
  优先级：内置默认 < 环境变量 < 用户设置文件；损坏文件在对话链路降级默认、在设置页显式报错。
- 桌面端新增 `get_execution_settings` / `set_execution_settings` 命令，
  `prepare_agent_context` 读取设置并应用到 `AgentLoopConfig`；Settings 页新增「执行层预算与超时」区块（四项数字输入 + 保存/重载）。

### P11b ACP `session/load` 字符预算治理

- `acp.rs` 新增 `trim_history_with_budget(messages, max_messages, max_chars) -> (Vec<LlmMessage>, bool)`：
  先按 `user` 边界做条数裁剪，再用 `fit_history` 做字符预算裁剪，全程维持 `tool_calls ↔ tool` 配对。
  `trim_history` 保留为兼容包装。
- `AcpConfig.max_history_chars`（默认 12000，env `AW_ACP_HISTORY_CHARS`）；
  `serve` 若发现 `<root>/.aw/execution-settings.json` 则以 `acp_history_chars` 覆盖。
  `session/load` 响应新增 `historyTrimmed` 布尔字段（向后兼容），`session/prompt` 结束后同样按双重预算治理会话历史。

### P11c 合并冲突交互式编辑

- `file_merge.rs` 新增 `merge_directories_with_edits(..., edits, apply)` 与 `MergeStatus::Custom`：
  用户手工编辑的最终文本优先于 `MergeStrategy`，仅允许差异清单内文本文件，复用路径安全校验、
  体积上限与 `apply=true` 自动备份/回滚；原 `merge_directories` 委托空 edits 保持不变。
- 桌面 `preview_file_merge` / `apply_file_merge` 增加可选 `edits` 参数；
  ChatPanel 合并面板为可编辑文件增加「编辑」内联文本域、「还原自动结果」与 `custom` 状态显示，
  应用后自动清空编辑态并统计手工编辑文件数。

实测与回归：新增单测 5 项（设置 3、ACP 字符预算 1、手工编辑合并 1）；
`session_bridge_e2e.py` 扩展验证 `session/load` 字符预算治理（6 → 2 条 + `historyTrimmed=true`），
`file_merge_e2e.py` 扩展验证手工编辑优先于策略且可回滚；
`cargo test -p agent-team` **819+11+10**、`timeflow-ai` **78**、`npm run build` / `tsc --noEmit`、
`cargo check -p aw-desktop -p aw-brain-api -p aw-mcp-bridge` 与 5 个 E2E 全部通过。

## 15. P12：真实桌面端打包与运行态验收（2026-12-30 续）

P0–P11 的验证都停在 `cargo check` / 单测 / ACP stdio E2E，桌面 exe 从未真正被拉起。
P12 把「打包 → 启动 → WebView2 渲染 → 命令与权限 → 关闭清理」闭环成可重复执行的验收。

### P12a 运行态诊断快照

- 桌面端新增 `commands/diagnostics.rs`：`get_runtime_diagnostics` 命令 + 启动时写
  `<app_local_data_dir>/desktop-startup.json`（含 buildTime、窗口标题、PID、仓库路径、AI 配置脱敏、
  执行预算、ACP 会话数、租约归属、前端 dist 标记），写入失败仅告警不阻断启动。
- Settings 页「诊断」区块展示运行态快照并支持刷新，便于报障与打包自检。

### P12b 一键打包与产物校验

- `scripts/build-desktop.bat`（纯 ASCII）：检测 cargo/node → `npm run build` 生成 `.build-version`
  → 默认 `cargo build --release -p aw-desktop` 产出独立 exe；设置 `AW_DESKTOP_BUNDLES=nsis|msi`
  时改走 `npx tauri build --bundles <...>` 产出安装器（Tauri CLI 2.11.4 不接受 `none`）
  → 调用产物校验。
- `scripts/verify_desktop_release.py`：校验 `dist/index.html`、assets、PE 头（MZ/PE）、
  构建时间戳是否嵌入 exe、可选启动诊断与构建版本一致性，输出 JSON 报告。

### P12c 真实运行态验收与两处缺陷修复

- `scripts/verify_desktop_runtime.py`：临时给 `tauri.conf.json` 注入
  `additionalBrowserArgs: --remote-debugging-port=<port>`，编译并拉起真实 exe，
  通过 CDP 检查 WebView2 页面 URL/DOM 渲染/窗口标题/console 异常/启动快照，
  并模拟点击「以游客身份进入」→ 跳转 `/settings` 验证 `get_runtime_diagnostics` IPC 与诊断面板；
  最后 `taskkill /F /T` 清进程树、按原始字节还原配置并重编无调试端口的 exe。
- 首次实测暴露两处被 `cargo check` 掩盖的真实缺陷，均已修复：
  1. `tauri.conf.json` 配了 `devUrl: http://localhost:1420` → 独立运行的 debug exe 仍试图连 vite，
     WebView 停在 `about:blank`（DOM 仅 413 字节）。已移除 `devUrl`，`beforeDevCommand` 改为
     `npm run build`，dev/debug/独立 exe 统一加载内嵌 `frontendDist`。
  2. 缺少 `src-tauri/capabilities/default.json`（`gen/schemas/capabilities.json` 为空 `{}`）→
     前端 `event.listen` 抛 `event.listen not allowed`（×2），设置持久化插件同样被 ACL 拒绝。
     已补 `core:default` + `shell:default` + `store:default`。
- 修复后实测 PASS：页面 `http://tauri.localhost/`，DOM 9808 字节、完整渲染登录页，
  `consoleErrors: []`，窗口标题 `云集智能体工作台 v2026.12.30.1756` 与 `desktop-startup.json`
  的 PID / buildTime / frontendDistFound 全部一致。

### 回归与交付

> 完整的 14 项检查明细、原始 JSON 报告数据、缺陷现象与复现命令见独立验收报告
> [`docs/P12-DESKTOP-ACCEPTANCE.md`](P12-DESKTOP-ACCEPTANCE.md)。

- `scripts/build-desktop.bat` 实测产出 `target/release/aw-desktop.exe`（`VER_BUILD_TIME=2026.12.30.1807`），
  `verify_desktop_release.py` 校验 PE / 时间戳嵌入 / 前端 dist / 启动快照一致，全部 PASS。
- `verify_desktop_runtime.py --release` 对**真实 release exe** 14 项检查全绿：
  进程存活、CDP 页面、DOM 渲染、窗口标题与构建版本、启动快照 PID/buildTime/dist、
  游客登录进入主界面、跳转 `/settings` 后 `get_runtime_diagnostics` IPC 与诊断面板渲染、
  `consoleErrors: []`；验收结束自动清进程树并还原配置与干净 exe。
- 代码回归：`cargo test -p agent-team` **819+11+10**、`timeflow-ai` **78**、
  `npm run build` / `tsc --noEmit`、`cargo check -p aw-desktop -p aw-brain-api -p aw-mcp-bridge`
  与 5 个 E2E 全部通过。

## 16. UM 登录凭据接入与启动器模块跨仓对接（2026-12-31 续）

### 结论

AW 作为云集启动器的本地模块被拉起，直接继承启动器的 UM SSO 会话，不再要求二次扫码登录；
同时补齐启动器模块契约（`gpu_mode` 不抢 GPU 令牌、`idle_exit_secs` 常驻不休眠），把 AW 登记为
路由层可发现的桌面模块。

### 改动落点

- **启动器侧**（仓 `E:/软件开发/云集启动器`，commit `09fd96c`）：`module.rs` 补 `gpu_mode` / `idle_exit_secs`
  映射与单测；`modules.catalog.json` 新增 `agentwork` 条目（`commit` 钉死 AW 侧提交）；
  新增 `docs/agentwork-module-integration.md`；`docs/discovery-module-contract.md` 增补两字段。
- **AW 侧**：`4.AgentWork/yunjii.module.json` 声明模块契约，`scripts/launch-desktop.bat` 为启动入口。
- **AW 凭据解析**：`agent-team::um_credentials`（`env > 会话文件`、`redacted()`、`inject_env()`），
  桌面端新增 `get_launcher_um_identity` 命令、`Login.tsx` 自动继承身份、`Settings` 诊断区展示来源。

> 详细数据流、安全边界与验证记录见 [`docs/UM-CREDENTIALS.md`](UM-CREDENTIALS.md)。

### 回归与交付

- `cargo test -p agent-team`：**822+11+10 全过**（新增 `um_credentials` 3 项）。
- 桌面端 `npm run build` / `tsc --noEmit`、`cargo check -p aw-desktop` 通过。
- `verify_desktop_runtime.py` 复跑 **14/14 PASS**，`desktop-startup.json` 含 `um: null`（未登录态）、
  `consoleErrors: []`，配置与 exe 已还原。
- 未覆盖：真实 UM 回跳登录（需 UM 侧回跳白名单与真实账号）。

## 17. UM 对接统一走 open.yunjii.cn/in（OAuth 2.1 + OIDC，2026-12-31 续）

### 结论

UM 登录对接统一收敛到云集开放平台 `https://open.yunjii.cn/in` 自助建档（填应用名自动落地
UM OAuth 客户端，拿 `appid`/`appkey`），协议采用官方标准 **OAuth 2.1 + OIDC（Authorization Code +
PKCE S256）**，Issuer `https://um.yunjii.cn`，端点来自
`https://open.yunjii.cn/.well-known/openid-configuration`。

### 改动落点

- **启动器侧**（仓 `E:/软件开发/云集启动器`）：`um_sso.rs` 新增 `UmOAuthConfig`、pending state 存储、
  PKCE S256（无依赖 SHA-256/base64url）、`build_authorize_url`、`exchange_code`、`fetch_userinfo`、
  `refresh_session_with`、`revoke_token`，`LauncherUser` 增 `refresh_token`；`sso_http.rs` 的 `/login`
  302 到标准授权端点、`/um-callback` 优先 `code+state`（保留 `yunji_user` 兼容）、`/auth/me` 过期自动续期、
  `/logout` 尽力撤销；新增 `docs/um-oauth-open-platform.md`。
- **AW 侧**：`apps/desktop/src-tauri/src/commands/auth.rs` 独立登录从旧版 `connect.php` 迁到同一套
  OAuth 2.1 + PKCE（本地随机端口回调 + state 校验 + token 交换 + userinfo），`get_um_user_info` 改走
  userinfo 端点；`Login.tsx` 识别授权 URL 自动用系统浏览器打开并显示「已在浏览器打开登录页」，
  不再展示本地二维码/iframe；`UmLoginStartResult` 旧字段保留空串兼容。

### 回归与交付

- 启动器 `cargo test --lib`：**225 passed**（新增 PKCE RFC 7636 向量、授权 URL 参数、state 单次/过期、
  token/userinfo 解析、本地 mock OAuth 服务真实 HTTP 交换与 refresh 轮换、`/login` 302 + 伪造 state 400）；
  `yunjii-launcher-cli` 与 `yunjii-launcher` Tauri `cargo check` 通过。
- AW：`cargo test -p aw-desktop --lib` **12 passed**（新增 PKCE 向量、授权 URL、verifier 合规）；
  `npm run build` + `tsc --noEmit` 通过；`verify_desktop_runtime.py` **14/14 PASS**。
- 未覆盖：真实账号下的 UM 授权回跳（需在 `open.yunjii.cn/in` 创建应用并把 `127.0.0.1` 加入
  控制台域名白名单，本机无该凭据；以 mock OAuth 服务验证协议链路）。


## 18. UM OAuth 客户端 AI 全流程自助发号（2026-12-31 续）

- 走 open 平台 `site-self-onboard`（domain-proof）：`aw.yunjii.cn` 部署 `/.well-known/yunjii.json` → 联邦 join `status=1`
  → onboard 自动发号 UM `appid=100023`；回调白名单扩为 `aw.yunjii.cn / 127.0.0.1 / localhost`。
- 凭据落云集库 `site/aw/UM_CLIENT_ID` / `site/aw/UM_CLIENT_SECRET`，本机用户级 env 同名注入；明文不入 git。
- 实测：启动器 CLI `GET /login` → 302 到 `um.yunjii.cn/php/oauth/authorize.php?client_id=100023&redirect_uri=http://127.0.0.1:8787/um-callback&code_challenge_method=S256`；
  UM 授权页对三个回调均正常渲染。详见 [`docs/UM-CREDENTIALS.md`](UM-CREDENTIALS.md) §6。

## 19. UM 会话共享回写 + 自动续期 + 登出，启动器模块实跑验证（2027-01-01）

- **会话共享**：AW 独立 OAuth 2.1 登录成功后把凭据写回启动器共享会话文件 `<root>/.launcher-user.json`
  （同格式、含 `refresh_token`），`um:login-success` 载荷剥离 token；启动器 `/auth/me` 与下游引擎立即可见。
- **自动续期**：`commands/um.rs::resolve_um_identity` 临期 60 秒或已过期且持 `refresh_token` 时调 token 端点
  轮换并回写；运行态诊断与登录页同源。登出 `logout_um` 撤销令牌 + 清共享会话 + cancel 登录 + 事件。
- **代码复用**：新增 `agent-team::um_oauth`（PKCE/授权 URL/换令牌/刷新/撤销/userinfo），桌面端 `auth.rs` 改为复用。
- **回归**：`agent-team` **829+11+10**、`aw-desktop` **8**、前端 build+tsc、`verify_desktop_runtime.py` **14/14 PASS**
  （`consoleErrors: []`、`um: null`）。
- **跨仓实跑**：启动器 `modules --catalog` 发现 6 项（AW 可安装）；`module-install com.yunjii.agentwork.desktop`
  按 catalog 钉死 commit 拉取至 `%TEMP%/yunjii-modcache-aw`，`yunjii.module.json` 解析出 `gpu_mode=off`、`idle_exit_secs=0`。
- 文档：`docs/UM-CREDENTIALS.md` §7；启动器 `docs/agentwork-module-integration.md` §6。

## 20. 启动器模块真实拉起 + UM 环境注入闭环（2027-01-01）

补齐 §19 留下的「`module-install` 之后的实际 start」，不改动启动器核心逻辑，仅加固 AW 侧启动/构建脚本并做端到端实测。

- **脚本加固（commit `5dba730`）**
  - `scripts/launch-desktop.bat`：新增 `AW_DESKTOP_EXE` 显式覆盖（预构建复用 / CI / 验收）；按 `CARGO_TARGET_DIR\release` 找 exe；
    缺失时冷启动前按需 `pnpm install --frozen-lockfile`（缺 pnpm 显式失败），再调 `build-desktop.bat`。
  - `scripts/build-desktop.bat`：改为桌面端定向构建 `pnpm --filter @aw/desktop build`（原根 `npm run build` 会连带 web/cli
    且要求整个 workspace 已装依赖）；缺失 `apps/desktop/node_modules` 时先 `pnpm install`；定位 exe 兼容 `CARGO_TARGET_DIR`。
- **端到端实测**（启动器 `web --addr 127.0.0.1:8799` + 隔离根 `YUNJII_COMFY_ROOT` 下模拟 UM 会话 +
  `AW_DESKTOP_EXE` 指向本机 `target/release/aw-desktop.exe`，全程走 `POST /invoke` 的 `ctrl` 桥）：
  - `launcher.modules.run` 冷启 **27.3s**（含 gitee SSH 克隆）/ 热启 **1.8s** → 实例 `云集智能体工作台（aw）-1`，
    `launcher.instances.list` 显示 `phase=ready`、`stage=running`；
  - 子进程 `aw-desktop.exe` 窗口标题 `云集智能体工作台 v2027.01.01.1201`；
  - `desktop-startup.json` 的 `um = { openid: om_launcher_e2e_user, nickname: "E2E Launcher User", hasToken: true, source: "launcherEnv" }`
    —— 启动器 `inject_mayhub_um_env` 注入的 `MAYHUB_UM_*` 被 AW 消费且只沉淀脱敏视图；
  - `launcher.instance.stop` 返回 `stopped: true`，`aw-desktop.exe` 随进程树清除，实例 `phase=stopped`。
- **回归**：`scripts/build-desktop.bat` 实跑通过（`verify_desktop_release.py` 六项全绿，buildTime `2027.01.01.1201`）。
- **边界**：干净克隆下的冷构建（`pnpm install` + 全量 release 编译）只做脚本审查与 `pnpm --filter @aw/desktop build` 本地验证，
  未在无缓存目录跑完整轮（已由 §21 补齐）；实例表由常驻服务（web / 网关 / 桌面端）持有，一次性 CLI `ctrl` 起的进程不托管。
- 文档：启动器 `docs/agentwork-module-integration.md` §8。

## 21. 干净克隆冷构建实跑（2027-01-01）

补齐 §20 遗留的「干净克隆下完整冷构建」边界。启动器核心零改动，只修 AW 侧脚本的路径兜底与显示串。

- **前置修正**
  - `scripts/build-desktop.bat`：exe 兜底路径 `src-tauri\target\release` 修正为 `apps\desktop\src-tauri\target\release`；
    当 `CARGO_TARGET_DIR` 已定义时只在该 target 内查找，不再回落到仓库旧 `target\release`（避免复用过期产物）。
  - `scripts/launch-desktop.bat`：同源收敛（`CARGO_TARGET_DIR` 定义时只查该 target）；冷启动三行提示（首次 release 用 LTO、可能 10 分钟以上、
    进度镜像到启动器实例日志 `launcher.instance.logs`）；`Launching` 显示串不再拼 `%ROOT%`（此前 `CARGO_TARGET_DIR` 为绝对路径时会显示成
    `C:\...\4.AgentWork\D:/AppData/...`）。
- **实验条件**：`%LOCALAPPDATA%\yunjii\modcache\git_gitee.com_yunjii_code.git` 重命名为 `.bak-cold20270101`（等价无克隆缓存）；
  `CARGO_TARGET_DIR=D:\AppData\aw-cold-target`（空目录，C 盘仅余 8.8G）；`CARGO_BUILD_JOBS=12`；**不设** `AW_DESKTOP_EXE`；
  隔离根 `YUNJII_COMFY_ROOT=E:/软件开发/temp/aw-cold-root` 放模拟 UM 会话；启动器 `web --addr 127.0.0.1:8799`，全程 `POST /invoke` ctrl 桥。
- **实测时间线（本地时间 2027-01-01）**：

| 阶段 | 实测 | 证据 |
|---|---|---|
| `launcher.modules.run` 同步返回（含 gitee SSH 克隆 + 钉死校验 + spawn） | 16.0s | 克隆目录创建 12:20:40；返回实例 `云集智能体工作台（aw）-0` |
| `pnpm install --frozen-lockfile` | 至 12:21:18（约 34s） | 日志 `Packages: +149` → `Progress: resolved 149 … added 149` |
| `pnpm --filter @aw/desktop build`（tsc + vite） | 至 12:21:41（约 23s） | `build-version: 2027.01.01.1221`；`dist/index.html` mtime 12:21:41 |
| `cargo build --release -p aw-desktop`（空 target、LTO thin、codegen-units=1） | 12:21:41 → 12:31:41 = **10m00s** | `[PASS] desktop release artifact verified` → `[DONE] Desktop build ready: D:\AppData\aw-cold-target\release\aw-desktop.exe`；target 体积 2.11 GB |
| `aw-desktop.exe` 拉起 | 12:31:45（+4s） | `desktop-startup.json` version/buildTime `2027.01.01.1221`、`um.source="launcherEnv"`、pid 27280 |
| `launcher.instance.stop` | 即时 | `stopped: true, port_released: true`；`aw-desktop.exe` 与监督 `cmd.exe`(80208) 均清除，实例 `phase=stopped` |

- **结论**：无克隆、无 node_modules、空 target 的前提下，`launcher.modules.run` 一条调用即完成
  克隆 → 依赖安装 → 前端构建 → release 编译 → 产物自验 → 拉起 → UM 注入，全程无人工介入；
  从调用到窗口出现约 **11 分 17 秒**（16s + 34s + 23s + 600s + 4s），主要成本在 `lto="thin"` + `codegen-units=1` 的全量 release。
- **边界**：默认 `CARGO_TARGET_DIR` 未设时 target 落在克隆目录内 `4.AgentWork\target`（约 2.1 GB），C 盘余量小的机器建议显式设到其他盘；
  冷构建日志镜像到启动器实例日志环形缓冲（500 行），最早输出会被滚动覆盖，构建中可用 `launcher.instance.logs` 观察阶段。

