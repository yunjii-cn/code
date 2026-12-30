// 自主 Agent 执行循环（AW L2 执行层）
//
// 把 LlmEngine（tools + stream）、ToolRegistry（工具执行）、StreamEvent（前端事件）
// 与 SessionStore（会话与 tool_traces 落盘）串成闭环。
//
// 语义边界：AgentLoop 是 AW 内部执行器，不派单给其他 AI 工具，
// 协调/判停/验收/L0 写权威仍归 TK/PM。

use crate::approval::{ApprovalDecision, ApprovalRequest, ToolApprover};
use crate::context_budget::{fit_history, DEFAULT_MAX_HISTORY_CHARS};
use crate::error::{Result, TeamError};
use crate::sessions::{SessionRecord, SessionStore, ToolCallTrace, TurnRecord};
use crate::stream::{StreamEvent, ToolCallStatus};
use crate::tool_provider::{ToolRegistry, ToolRequest};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use timeflow_ai::{LlmEngine, LlmMessage, LlmStreamEvent};
use tokio::sync::{mpsc, watch};

/// Agent 循环配置
#[derive(Debug, Clone)]
pub struct AgentLoopConfig {
    /// 工作流 / 会话 ID
    pub workflow_id: String,
    /// 任务 ID（用于流式事件）
    pub task_id: String,
    /// 角色 ID（用于流式事件与会话归属）
    pub role_id: String,
    /// 自定义 system 提示词（None 时使用内置模板）
    pub system_prompt: Option<String>,
    /// 最大工具迭代轮次（防止无限循环）
    pub max_rounds: usize,
    /// 单次工具输出最大字符数（防止撑爆上下文）
    pub max_tool_output_chars: usize,
    /// 历史上下文字符预算（0=不裁剪；默认 24000，适配本地 32K 窗口）
    pub max_history_chars: usize,
    /// 单工具执行超时秒数（0=不限制；默认 60）
    pub tool_timeout_secs: u64,
    /// 工具审批等待超时秒数（0=不限制；默认 300，超时自动拒绝并回填模型）
    pub approval_timeout_secs: u64,
    /// 会话 SQLite 路径（None 则只在内存返回）
    pub session_db: Option<PathBuf>,
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

impl Default for AgentLoopConfig {
    fn default() -> Self {
        Self {
            workflow_id: format!("wf_agent_{}", chrono::Utc::now().timestamp_millis()),
            task_id: "chat".to_string(),
            role_id: "assistant".to_string(),
            system_prompt: None,
            max_rounds: 8,
            max_tool_output_chars: 8000,
            max_history_chars: env_usize("AW_MAX_HISTORY_CHARS", DEFAULT_MAX_HISTORY_CHARS),
            tool_timeout_secs: env_u64("AW_TOOL_TIMEOUT_SECS", 60),
            approval_timeout_secs: env_u64("AW_APPROVAL_TIMEOUT_SECS", 300),
            session_db: None,
        }
    }
}

/// Agent 循环执行结果
#[derive(Debug, Clone)]
pub struct AgentLoopResult {
    /// 最终文本答复
    pub content: String,
    /// 实际迭代轮次
    pub rounds: usize,
    /// 全部工具调用轨迹
    pub tool_calls: Vec<ToolCallTrace>,
    /// 会话记录（含 turns 与工具调用）
    pub session: SessionRecord,
    /// 累计 token 消耗
    pub total_tokens: u64,
    /// 耗时（毫秒）
    pub elapsed_ms: u64,
    /// 是否被用户主动中断
    pub cancelled: bool,
    /// 本轮完整对话历史（含 system、预置历史、工具调用与结果，供常驻会话复用）
    pub messages: Vec<LlmMessage>,
    /// 是否因上下文预算触发过历史裁剪 / 协议净化
    pub history_trimmed: bool,
}

/// 中断令牌（ChatPanel 的「停止」按钮 → 中断后端 AgentLoop）
///
/// `cancel()` 可跨任务调用；`AgentLoop` 在模型请求与工具执行两处通过 `select!`
/// 竞速此令牌，触发后立即丢弃正在进行的请求/工具 future，实现真实中断。
#[derive(Debug, Clone)]
pub struct CancelToken {
    tx: watch::Sender<bool>,
    // 保持至少一个 receiver 存活，否则 watch::Sender::send 会因无订阅者而失败
    rx: watch::Receiver<bool>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    /// 创建未中断的令牌
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self { tx, rx }
    }

    /// 请求中断（幂等）
    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    /// 是否已中断
    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    /// 等待中断信号
    pub async fn cancelled(&self) {
        let mut rx = self.rx.clone();
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

/// 流式事件发射器
pub type EventEmitter = Arc<dyn Fn(StreamEvent) + Send + Sync>;

/// 自主 Agent 执行循环
pub struct AgentLoop<'a> {
    engine: &'a dyn LlmEngine,
    tools: Arc<ToolRegistry>,
    config: AgentLoopConfig,
    emitter: Option<EventEmitter>,
    cancel: Option<CancelToken>,
    approver: Option<Arc<dyn ToolApprover>>,
    history: Vec<LlmMessage>,
}

/// 等待中断令牌；无令牌时永不就绪
async fn wait_cancel(cancel: &Option<CancelToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

impl<'a> AgentLoop<'a> {
    /// 创建执行循环
    pub fn new(
        engine: &'a dyn LlmEngine,
        tools: Arc<ToolRegistry>,
        config: AgentLoopConfig,
    ) -> Self {
        Self {
            engine,
            tools,
            config,
            emitter: None,
            cancel: None,
            approver: None,
            history: Vec::new(),
        }
    }

    /// 设置事件发射器（如 Tauri `app_handle.emit`）
    pub fn with_emitter(mut self, emitter: EventEmitter) -> Self {
        self.emitter = Some(emitter);
        self
    }

    /// 绑定中断令牌（前端「停止生成」）
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// 绑定工具审批器（开启后每次工具调用前请求授权）
    pub fn with_approver(mut self, approver: Arc<dyn ToolApprover>) -> Self {
        self.approver = Some(approver);
        self
    }

    /// 注入历史对话消息（常驻会话跨轮复用上下文；不含 system 消息）
    pub fn with_history(mut self, history: Vec<LlmMessage>) -> Self {
        self.history = history;
        self
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().map(|t| t.is_cancelled()).unwrap_or(false)
    }

    fn emit(&self, event: StreamEvent) {
        if let Some(emitter) = &self.emitter {
            emitter(event);
        }
    }

    fn system_prompt(&self) -> String {
        if let Some(custom) = &self.config.system_prompt {
            return custom.clone();
        }
        let names = self
            .tools
            .tool_definitions()
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "你运行在 AgentWork（云集智能体工作台）中，当前角色：{}。\n\
             可用工具：{}。\n\
             需要读写文件或调用工具时，按 function-calling 格式返回 tool_calls；\
             不需要工具时直接给出简洁的中文最终答复。",
            self.config.role_id,
            if names.is_empty() { "无".to_string() } else { names }
        )
    }

    /// 执行用户任务，直到模型给出最终答复或达到轮次上限
    pub async fn run(&self, prompt: &str) -> Result<AgentLoopResult> {
        let started = Instant::now();
        let tool_defs = self.tools.tool_definitions();
        let mut messages = vec![LlmMessage::system(self.system_prompt())];
        messages.extend(self.history.iter().cloned());
        messages.push(LlmMessage::user(prompt));
        let mut history_trimmed = false;
        let mut session = SessionRecord::new(&self.config.workflow_id)
            .with_employee(&self.config.role_id)
            .with_title(prompt.chars().take(80).collect::<String>());
        let mut all_traces = Vec::new();
        let mut total_tokens = 0u64;
        let mut accumulated_len = 0usize;
        let mut final_content = String::new();
        let mut rounds = 0usize;

        'rounds: for round in 1..=self.config.max_rounds {
            if self.is_cancelled() {
                break 'rounds;
            }
            rounds = round;
            let (tx, mut rx) = mpsc::channel(64);
            let collector = tokio::spawn(async move {
                let mut text = String::new();
                while let Some(event) = rx.recv().await {
                    if let LlmStreamEvent::Delta(delta) = event {
                        text.push_str(&delta);
                    }
                }
                text
            });

            // 每轮调用前按预算治理上下文：净化 tool_calls ↔ tool 配对并裁剪过旧轮次
            let (fitted, trimmed) = fit_history(&messages[1..], self.config.max_history_chars);
            history_trimmed |= trimmed;
            let mut call_messages = Vec::with_capacity(fitted.len() + 1);
            call_messages.push(messages[0].clone());
            call_messages.extend(fitted);

            let response = tokio::select! {
                res = self.engine.chat_stream_with_tools(call_messages, tool_defs.clone(), tx) => {
                    match res {
                        Ok(resp) => resp,
                        Err(err) => {
                            collector.abort();
                            self.emit(StreamEvent::Error {
                                workflow_id: self.config.workflow_id.clone(),
                                task_id: Some(self.config.task_id.clone()),
                                message: err.to_string(),
                                retryable: false,
                            });
                            return Err(TeamError::Other(format!("AgentLoop 模型调用失败: {err}")));
                        }
                    }
                }
                _ = wait_cancel(&self.cancel) => {
                    collector.abort();
                    break 'rounds;
                }
            };
            let streamed = collector.await.unwrap_or_default();
            let text = if !streamed.is_empty() {
                streamed
            } else {
                response.content.clone()
            };
            let round_tokens = response.total_tokens.unwrap_or(0) as u64;
            total_tokens += round_tokens;

            if !text.trim().is_empty() {
                accumulated_len += text.chars().count();
                self.emit(StreamEvent::Thinking {
                    workflow_id: self.config.workflow_id.clone(),
                    task_id: Some(self.config.task_id.clone()),
                    role_id: self.config.role_id.clone(),
                    delta: text.clone(),
                    accumulated_len,
                });
            }

            let mut turn = TurnRecord::new("assistant", &text).with_tokens(round_tokens);
            if response.tool_calls.is_empty() {
                final_content = text.clone();
                messages.push(LlmMessage {
                    role: "assistant".to_string(),
                    content: text,
                    ..Default::default()
                });
                session.push_turn(turn);
                break;
            }

            messages.push(LlmMessage::assistant_tool_calls(response.tool_calls.clone(), text));
            for call in &response.tool_calls {
                let arguments = call.arguments.clone();
                self.emit(StreamEvent::ToolCall {
                    workflow_id: self.config.workflow_id.clone(),
                    task_id: self.config.task_id.clone(),
                    role_id: self.config.role_id.clone(),
                    tool_name: call.name.clone(),
                    arguments: arguments.clone(),
                    status: ToolCallStatus::Started,
                });

                if self.is_cancelled() {
                    break;
                }
                let request = ToolRequest {
                    tool_name: call.name.clone(),
                    params: parse_tool_params(&arguments),
                };
                let approval_id = format!("ap_{}_{}", self.config.workflow_id, all_traces.len() + 1);
                let mut denial_note: Option<String> = None;
                let decision = if let Some(approver) = &self.approver {
                    let approval_req = ApprovalRequest {
                        approval_id: approval_id.clone(),
                        tool_name: call.name.clone(),
                        params: serde_json::to_value(&request.params).unwrap_or(Value::Null),
                    };
                    // 先同步注册决策通道，再发射审批事件，避免前端快速回传时决策丢失
                    approver.prepare(&approval_req);
                    self.emit(StreamEvent::ApprovalRequired {
                        workflow_id: self.config.workflow_id.clone(),
                        task_id: self.config.task_id.clone(),
                        approval_id: approval_id.clone(),
                        tool_name: call.name.clone(),
                        arguments: arguments.clone(),
                    });
                    let timeout_secs = self.config.approval_timeout_secs;
                    let wait_approval = async move {
                        if timeout_secs == 0 {
                            std::future::pending::<()>().await;
                        } else {
                            tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)).await;
                        }
                    };
                    tokio::select! {
                        res = approver.approve(approval_req) => res?,
                        _ = wait_approval => {
                            denial_note = Some(format!("审批等待超时（{timeout_secs}s，已自动拒绝）"));
                            ApprovalDecision::Deny
                        }
                        _ = wait_cancel(&self.cancel) => {
                            self.emit(StreamEvent::ToolCall {
                                workflow_id: self.config.workflow_id.clone(),
                                task_id: self.config.task_id.clone(),
                                role_id: self.config.role_id.clone(),
                                tool_name: call.name.clone(),
                                arguments: arguments.clone(),
                                status: ToolCallStatus::Failed {
                                    error: "已中断".to_string(),
                                },
                            });
                            break;
                        }
                    }
                } else {
                    ApprovalDecision::Allow
                };

                let t0 = Instant::now();
                let output = if decision == ApprovalDecision::Deny {
                    let trace = ToolCallTrace::failed(&call.name).with_duration(0);
                    let body = denial_note.unwrap_or_else(|| {
                        format!(
                            "工具 '{}' 被用户拒绝执行（审批 {}），请改用其他方式或说明情况。",
                            call.name, approval_id
                        )
                    });
                    self.emit(StreamEvent::ToolCall {
                        workflow_id: self.config.workflow_id.clone(),
                        task_id: self.config.task_id.clone(),
                        role_id: self.config.role_id.clone(),
                        tool_name: call.name.clone(),
                        arguments: arguments.clone(),
                        status: ToolCallStatus::Failed {
                            error: "用户拒绝执行或审批超时".to_string(),
                        },
                    });
                    turn = turn.with_tool_call(trace.clone());
                    all_traces.push(trace);
                    body
                } else {
                    let timeout_secs = self.config.tool_timeout_secs;
                    let run_tool = async {
                        if timeout_secs == 0 {
                            self.tools.execute(request).await
                        } else {
                            match tokio::time::timeout(
                                std::time::Duration::from_secs(timeout_secs),
                                self.tools.execute(request),
                            ).await {
                                Ok(res) => res,
                                Err(_) => Err(TeamError::Other(format!(
                                    "工具执行超时（{timeout_secs}s）"
                                ))),
                            }
                        }
                    };
                    let result = tokio::select! {
                        res = run_tool => res,
                        _ = wait_cancel(&self.cancel) => {
                            self.emit(StreamEvent::ToolCall {
                                workflow_id: self.config.workflow_id.clone(),
                                task_id: self.config.task_id.clone(),
                                role_id: self.config.role_id.clone(),
                                tool_name: call.name.clone(),
                                arguments: arguments.clone(),
                                status: ToolCallStatus::Failed {
                                    error: "已中断".to_string(),
                                },
                            });
                            break;
                        }
                    };
                    let duration_ms = t0.elapsed().as_millis() as u64;

                    match result {
                        Ok(resp) => {
                            let trace = if resp.success {
                                ToolCallTrace::success(&call.name).with_duration(duration_ms)
                            } else {
                                ToolCallTrace::failed(&call.name).with_duration(duration_ms)
                            };
                            let body = if resp.success {
                                resp.output
                            } else {
                                format!("工具失败: {}", resp.error)
                            };
                            self.emit(StreamEvent::ToolCall {
                                workflow_id: self.config.workflow_id.clone(),
                                task_id: self.config.task_id.clone(),
                                role_id: self.config.role_id.clone(),
                                tool_name: call.name.clone(),
                                arguments: arguments.clone(),
                                status: if resp.success {
                                    ToolCallStatus::Succeeded {
                                        result_summary: body.chars().take(160).collect(),
                                    }
                                } else {
                                    ToolCallStatus::Failed {
                                        error: resp.error.clone(),
                                    }
                                },
                            });
                            turn = turn.with_tool_call(trace.clone());
                            all_traces.push(trace);
                            body
                        }
                        Err(err) => {
                            let trace = ToolCallTrace::failed(&call.name).with_duration(duration_ms);
                            let body = format!("工具执行异常: {err}");
                            self.emit(StreamEvent::ToolCall {
                                workflow_id: self.config.workflow_id.clone(),
                                task_id: self.config.task_id.clone(),
                                role_id: self.config.role_id.clone(),
                                tool_name: call.name.clone(),
                                arguments: arguments.clone(),
                                status: ToolCallStatus::Failed {
                                    error: err.to_string(),
                                },
                            });
                            turn = turn.with_tool_call(trace.clone());
                            all_traces.push(trace);
                            body
                        }
                    }
                };
                let truncated: String = output.chars().take(self.config.max_tool_output_chars).collect();
                messages.push(LlmMessage::tool_result(
                    if call.id.is_empty() {
                        format!("call_{}_{}", round, all_traces.len())
                    } else {
                        call.id.clone()
                    },
                    truncated,
                ));
            }
            session.push_turn(turn);

            if round == self.config.max_rounds {
                final_content = "达到最大工具调用轮次上限，已停止执行。".to_string();
                self.emit(StreamEvent::Error {
                    workflow_id: self.config.workflow_id.clone(),
                    task_id: Some(self.config.task_id.clone()),
                    message: format!("达到最大工具调用轮次上限（{}）", self.config.max_rounds),
                    retryable: false,
                });
            }
        }

        let cancelled = self.is_cancelled();
        if cancelled {
            final_content = "[已中断]".to_string();
        }
        session.total_tokens = total_tokens;
        if let Some(db_path) = &self.config.session_db {
            if let Some(parent) = db_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match SessionStore::open(db_path) {
                Ok(store) => {
                    if let Err(err) = store.save(&session) {
                        tracing::warn!("AgentLoop 会话落盘失败: {err}");
                    }
                }
                Err(err) => tracing::warn!("AgentLoop 会话库打开失败: {err}"),
            }
        }

        let elapsed_ms = started.elapsed().as_millis() as u64;
        self.emit(StreamEvent::Done {
            workflow_id: self.config.workflow_id.clone(),
            elapsed_ms,
            tasks_completed: 1,
            tasks_total: 1,
            summary: final_content.clone(),
        });

        Ok(AgentLoopResult {
            content: final_content,
            rounds,
            tool_calls: all_traces,
            session,
            total_tokens,
            elapsed_ms,
            cancelled,
            messages,
            history_trimmed,
        })
    }
}

/// 把模型输出的 JSON 参数对象转为 ToolRequest 的字符串参数表
fn parse_tool_params(raw: &str) -> HashMap<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return HashMap::new();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => map
            .into_iter()
            .map(|(k, v)| {
                let s = match v {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                (k, s)
            })
            .collect(),
        _ => HashMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_provider::FileToolProvider;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use timeflow_ai::{LlmResponse, ToolCall, ToolDefinition};

    struct ScriptedEngine {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl LlmEngine for ScriptedEngine {
        fn name(&self) -> &str {
            "scripted"
        }

        async fn chat(&self, _messages: Vec<LlmMessage>) -> timeflow_ai::Result<LlmResponse> {
            unreachable!()
        }

        async fn chat_with_tools(
            &self,
            _messages: Vec<LlmMessage>,
            _tools: Vec<ToolDefinition>,
        ) -> timeflow_ai::Result<LlmResponse> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(LlmResponse {
                    content: String::new(),
                    total_tokens: Some(10),
                    tool_calls: vec![ToolCall {
                        id: "call_1".to_string(),
                        name: "file/read".to_string(),
                        arguments: r#"{"path":"hello.txt"}"#.to_string(),
                    }],
                })
            } else {
                Ok(LlmResponse {
                    content: "已读取文件内容".to_string(),
                    total_tokens: Some(20),
                    tool_calls: Vec::new(),
                })
            }
        }
    }

    #[tokio::test]
    async fn agent_loop_executes_tool_and_finishes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "AW L2 ready").unwrap();

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FileToolProvider::new(dir.path())));
        let engine = ScriptedEngine {
            calls: AtomicUsize::new(0),
        };
        let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let events_clone = events.clone();
        let emitter: EventEmitter = Arc::new(move |evt| {
            events_clone.lock().unwrap().push(evt.event_type().to_string());
        });

        let config = AgentLoopConfig {
            session_db: Some(dir.path().join("sessions/state.db")),
            ..Default::default()
        };
        let loop_ = AgentLoop::new(&engine, Arc::new(registry), config).with_emitter(emitter);
        let result = loop_.run("读取 hello.txt").await.unwrap();

        assert_eq!(result.content, "已读取文件内容");
        assert_eq!(result.rounds, 2);
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].tool_name, "file/read");
        assert!(result.tool_calls[0].is_success());
        assert_eq!(result.total_tokens, 30);
        assert_eq!(result.session.total_tool_calls(), 1);
        assert_eq!(
            *events.lock().unwrap(),
            vec!["tool_call", "tool_call", "thinking", "done"]
        );
        let store = SessionStore::open(dir.path().join("sessions/state.db")).unwrap();
        assert_eq!(store.session_count().unwrap(), 1);
        assert_eq!(store.total_tool_calls().unwrap(), 1);
    }

    struct RecordingEngine {
        seen: std::sync::Mutex<Vec<LlmMessage>>,
    }

    #[async_trait]
    impl LlmEngine for RecordingEngine {
        fn name(&self) -> &str {
            "recording"
        }

        async fn chat(&self, _messages: Vec<LlmMessage>) -> timeflow_ai::Result<LlmResponse> {
            unreachable!()
        }

        async fn chat_with_tools(
            &self,
            messages: Vec<LlmMessage>,
            _tools: Vec<ToolDefinition>,
        ) -> timeflow_ai::Result<LlmResponse> {
            *self.seen.lock().unwrap() = messages;
            Ok(LlmResponse {
                content: "已收到历史".to_string(),
                total_tokens: Some(5),
                tool_calls: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn agent_loop_reuses_history_and_exports_messages() {
        let engine = RecordingEngine {
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let history = vec![
            LlmMessage::user("验证码是 AW-HIST-42"),
            LlmMessage::assistant_tool_calls(Vec::new(), "已记住"),
        ];
        let loop_ = AgentLoop::new(&engine, Arc::new(ToolRegistry::new()), AgentLoopConfig::default())
            .with_history(history);
        let result = loop_.run("验证码是什么？").await.unwrap();
        let seen = engine.seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[0].role, "system");
        assert_eq!(seen[1].content, "验证码是 AW-HIST-42");
        assert_eq!(seen[3].content, "验证码是什么？");
        assert_eq!(result.messages.len(), 5);
        assert_eq!(result.messages[4].content, "已收到历史");
    }

    #[tokio::test]
    async fn agent_loop_cancel_stops_before_tool_execution() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "should not be read").unwrap();

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FileToolProvider::new(dir.path())));
        let engine = ScriptedEngine {
            calls: AtomicUsize::new(0),
        };
        let token = CancelToken::new();
        let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let events_clone = events.clone();
        let cancel_clone = token.clone();
        let emitter: EventEmitter = Arc::new(move |evt| {
            events_clone.lock().unwrap().push(evt.event_type().to_string());
            // 第一次 tool_call（Started）即触发中断，工具不应真正执行
            if evt.event_type() == "tool_call" {
                cancel_clone.cancel();
            }
        });

        let loop_ = AgentLoop::new(&engine, Arc::new(registry), AgentLoopConfig::default())
            .with_emitter(emitter)
            .with_cancel(token.clone());
        let result = loop_.run("读取 hello.txt").await.unwrap();

        assert!(result.cancelled);
        assert_eq!(result.content, "[已中断]");
        assert_eq!(result.tool_calls.len(), 0);
        assert!(token.is_cancelled());
        assert!(events.lock().unwrap().contains(&"done".to_string()));
    }

    struct DenyApprover {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl ToolApprover for DenyApprover {
        async fn approve(&self, request: ApprovalRequest) -> Result<ApprovalDecision> {
            self.seen.lock().unwrap().push(request.tool_name.clone());
            Ok(ApprovalDecision::Deny)
        }
    }

    #[tokio::test]
    async fn agent_loop_denied_tool_does_not_execute() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FileToolProvider::new(dir.path())));
        let engine = ScriptedEngine {
            calls: AtomicUsize::new(0),
        };
        let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let events_clone = events.clone();
        let emitter: EventEmitter = Arc::new(move |evt| {
            events_clone.lock().unwrap().push(evt.event_type().to_string());
        });
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let approver = Arc::new(DenyApprover { seen: seen.clone() });

        let loop_ = AgentLoop::new(&engine, Arc::new(registry), AgentLoopConfig::default())
            .with_emitter(emitter)
            .with_approver(approver);
        let result = loop_.run("读取 hello.txt").await.unwrap();

        assert_eq!(result.content, "已读取文件内容");
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].status, "failed");
        assert_eq!(*seen.lock().unwrap(), vec!["file/read".to_string()]);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "tool_call",
                "approval_required",
                "tool_call",
                "thinking",
                "done"
            ]
        );
    }

    struct FastChannelApprover {
        pending: Arc<
            std::sync::Mutex<
                HashMap<String, tokio::sync::oneshot::Sender<ApprovalDecision>>,
            >,
        >,
        receivers: std::sync::Mutex<
            HashMap<String, tokio::sync::oneshot::Receiver<ApprovalDecision>>,
        >,
    }

    #[async_trait]
    impl ToolApprover for FastChannelApprover {
        fn prepare(&self, request: &ApprovalRequest) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.pending
                .lock()
                .unwrap()
                .insert(request.approval_id.clone(), tx);
            self.receivers
                .lock()
                .unwrap()
                .insert(request.approval_id.clone(), rx);
        }

        async fn approve(&self, request: ApprovalRequest) -> Result<ApprovalDecision> {
            let rx = self.receivers.lock().unwrap().remove(&request.approval_id);
            match rx {
                Some(r) => Ok(r.await.unwrap_or(ApprovalDecision::Deny)),
                None => Ok(ApprovalDecision::Deny),
            }
        }
    }

    #[tokio::test]
    async fn agent_loop_fast_approval_reply_does_not_hang() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FileToolProvider::new(dir.path())));
        let engine = ScriptedEngine {
            calls: AtomicUsize::new(0),
        };
        let pending = Arc::new(std::sync::Mutex::new(
            HashMap::<String, tokio::sync::oneshot::Sender<ApprovalDecision>>::new(),
        ));
        let emitter_pending = pending.clone();
        // 前端在事件回调里立即回传决策，必须不丢、不挂起
        let emitter: EventEmitter = Arc::new(move |evt| {
            if let StreamEvent::ApprovalRequired { approval_id, .. } = evt {
                if let Some(tx) = emitter_pending.lock().unwrap().remove(&approval_id) {
                    let _ = tx.send(ApprovalDecision::Deny);
                }
            }
        });
        let loop_ = AgentLoop::new(&engine, Arc::new(registry), AgentLoopConfig::default())
            .with_emitter(emitter)
            .with_approver(Arc::new(FastChannelApprover {
                pending,
                receivers: std::sync::Mutex::new(HashMap::new()),
            }));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            loop_.run("读取 hello.txt"),
        )
        .await
        .expect("审批快速回传不应挂起")
        .unwrap();
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].status, "failed");
    }

    #[tokio::test]
    async fn agent_loop_pre_cancelled_skips_model_call() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ScriptedEngine {
            calls: AtomicUsize::new(0),
        };
        let token = CancelToken::new();
        token.cancel();

        let loop_ = AgentLoop::new(
            &engine,
            Arc::new(ToolRegistry::new()),
            AgentLoopConfig::default(),
        )
        .with_cancel(token);
        let result = loop_.run("任意问题").await.unwrap();

        assert!(result.cancelled);
        assert_eq!(result.rounds, 0);
        assert_eq!(result.content, "[已中断]");
        assert_eq!(engine.calls.load(Ordering::SeqCst), 0);
    }

    struct SlowProvider;

    #[async_trait]
    impl crate::tool_provider::ToolProvider for SlowProvider {
        fn name(&self) -> &str {
            "file"
        }
        fn kind(&self) -> crate::tool_provider::ToolProviderKind {
            crate::tool_provider::ToolProviderKind::File
        }
        async fn execute(&self, _request: crate::tool_provider::ToolRequest) -> Result<crate::tool_provider::ToolResponse> {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            Ok(crate::tool_provider::ToolResponse::success("late"))
        }
    }

    struct SilentApprover;

    #[async_trait]
    impl ToolApprover for SilentApprover {
        async fn approve(&self, _request: ApprovalRequest) -> Result<ApprovalDecision> {
            std::future::pending::<()>().await;
            Ok(ApprovalDecision::Deny)
        }
    }

    #[tokio::test]
    async fn agent_loop_tool_timeout_returns_error_and_continues() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(SlowProvider));
        let engine = ScriptedEngine {
            calls: AtomicUsize::new(0),
        };
        let config = AgentLoopConfig {
            tool_timeout_secs: 1,
            ..Default::default()
        };
        let loop_ = AgentLoop::new(&engine, Arc::new(registry), config);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            loop_.run("读取 hello.txt"),
        )
        .await
        .expect("慢工具不应挂起 AgentLoop")
        .unwrap();

        assert_eq!(result.content, "已读取文件内容");
        assert_eq!(result.rounds, 2);
        assert_eq!(result.tool_calls.len(), 1);
        assert!(!result.tool_calls[0].is_success());
        assert!(result
            .messages
            .iter()
            .any(|m| m.role == "tool" && m.content.contains("工具执行超时")));
    }

    #[tokio::test]
    async fn agent_loop_approval_timeout_denies_and_continues() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "should stay untouched").unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FileToolProvider::new(dir.path())));
        let engine = ScriptedEngine {
            calls: AtomicUsize::new(0),
        };
        let config = AgentLoopConfig {
            approval_timeout_secs: 1,
            ..Default::default()
        };
        let loop_ = AgentLoop::new(&engine, Arc::new(registry), config)
            .with_approver(Arc::new(SilentApprover));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            loop_.run("读取 hello.txt"),
        )
        .await
        .expect("审批无回传不应挂起 AgentLoop")
        .unwrap();

        assert_eq!(result.content, "已读取文件内容");
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].status, "failed");
        assert!(result
            .messages
            .iter()
            .any(|m| m.role == "tool" && m.content.contains("审批等待超时")));
    }

    #[tokio::test]
    async fn agent_loop_budget_trims_before_model_call() {
        let engine = RecordingEngine {
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let history = (0..20)
            .flat_map(|i| {
                vec![
                    LlmMessage::user(format!("问题{i}：{}", "甲".repeat(80))),
                    LlmMessage {
                        role: "assistant".to_string(),
                        content: format!("答复{i}"),
                        ..Default::default()
                    },
                ]
            })
            .collect::<Vec<_>>();
        let config = AgentLoopConfig {
            max_history_chars: 500,
            ..Default::default()
        };
        let loop_ = AgentLoop::new(&engine, Arc::new(ToolRegistry::new()), config)
            .with_history(history);
        let result = loop_.run("新问题").await.unwrap();

        assert!(result.history_trimmed);
        let seen = engine.seen.lock().unwrap();
        assert_eq!(seen[0].role, "system");
        assert!(seen.len() < 20);
        assert_eq!(seen.last().unwrap().content, "新问题");
    }
}
