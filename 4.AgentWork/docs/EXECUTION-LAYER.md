# AW 执行层落地记录（L2 自主执行 + 内部执行后端）

> 2026-12-29 实施。结论先行：AW 并非「缺执行层」，而是已有 **L1 确定性命令执行（`mcp-bridge`）+ L3 编排骨架 + L4 门面**，缺的是把它们串起来的 **L2 自主 Agent 执行层**。本轮补齐 L2 与内部 CLI 执行后端，形成「通用对话 + 项目开发」两条真实链路。

## 1. 分层与文件清单

| 层 | 模块 | 状态 |
|---|---|---|
| L4 门面 | `ChatPanel.tsx`、`TaskBoard.tsx` | 真实事件与结果（DAG 展示仍为演示骨架） |
| L3 编排 | `Orchestrator` / `DagScheduler` / `Coder` | 本轮未改，仍为骨架 |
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

## 5. 尚未完成（后续迭代）

- `plan_workflow` / `step_workflow` / `StreamEvent::Done` 的 DAG 自动派发仍为演示骨架；下一阶段把 `Orchestrator` 真实规划与 `ExecutorAdapter` 接到 `DagScheduler` 的 `AssignTask` 动作上。
- `stream_task_progress` 仍模拟状态流转；`ChatPanel` 的停止按钮只改前端状态，未中断后端 AgentLoop。
- `timeflow-ai` 存在既有失败单测 `search::tests::test_search_database_query`（Mock 哈希 embedding 的 top-3 排序），与本轮改动无关。
