# AW 执行层落地记录（L2 自主执行 + 内部执行后端）

> 2026-12-29 实施。结论先行：AW 并非「缺执行层」，而是已有 **L1 确定性命令执行（`mcp-bridge`）+ L3 编排骨架 + L4 门面**，缺的是把它们串起来的 **L2 自主 Agent 执行层**。本轮补齐 L2 与内部 CLI 执行后端，形成「通用对话 + 项目开发」两条真实链路。

## 1. 分层与文件清单

| 层 | 模块 | 状态 |
|---|---|---|
| L4 门面 | `ChatPanel.tsx`、`TaskBoard.tsx` | 真实事件与结果（含 DAG 执行回执） |
| L3 编排 | `Orchestrator` / `DagScheduler` / `Coder` | P2 已接通真实规划 + 就绪任务分发（`dag_executor.rs`）；`Coder` 落盘仍待后续 |
| **L2 自主执行层** | `agent-team/src/agent_loop.rs`（新增） | **补齐**：Agent Loop + tools 调度 + 流式事件 + 会话落盘 |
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

## 6. 尚未完成（后续迭代）

- `stream_task_progress` 仍模拟状态流转；`ChatPanel` 的停止按钮只改前端状态，未中断后端 AgentLoop。
- `Coder` 产物落盘与 `Orchestrator::review` 自动验收尚未接入 DAG 状态机（当前执行成功即 `Merged`）。
- 常驻 ACP 会话与审批 / diff 回放（P2 长期项）。
