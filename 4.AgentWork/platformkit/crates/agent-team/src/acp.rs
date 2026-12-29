// ACP（Agent Client Protocol）stdio 桥：AW L2 常驻会话服务
//
// 协议：JSON-RPC 2.0 + newline-delimited stdio（ACP v1 子集）
//   client → server: initialize / session/new / session/prompt / session/cancel / ping
//   server → client: session/update（流式通知）、session/request_permission（工具授权请求）
//   client → server: session/request_permission 的响应（outcome.selected.optionId）
//
// 常驻语义：进程内维持多个 session 的对话历史（LlmMessage），跨多次 session/prompt
// 复用上下文；工具审批经 ApprovalPolicyStore 优先匹配持久化规则，未命中才向客户端请求权限。
//
// 语义边界：ACP 桥是 AW 的常驻会话接入面（如编辑器 / 客户端直连本地 Qwen4），
// 不引入第二个协调者；任务派单与 L0 写权威仍归 TK/PM。

use crate::agent_loop::{AgentLoop, AgentLoopConfig, CancelToken};
use crate::approval::{ApprovalDecision, ApprovalRequest, ToolApprover};
use crate::approval_policy::{ApprovalPolicyStore, ApprovalScope};
use crate::error::{Result, TeamError};
use crate::stream::{StreamEvent, ToolCallStatus};
use crate::tool_provider::{FileToolProvider, ToolRegistry};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use timeflow_ai::{LlmEngine, LlmMessage};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

/// ACP 服务配置
#[derive(Debug, Clone)]
pub struct AcpConfig {
    /// 工作目录根（FileToolProvider 边界、会话库与策略文件路径）
    pub root: PathBuf,
    /// 协议版本（ACP v1 = 1）
    pub protocol_version: u32,
    /// 服务名
    pub server_name: String,
    /// 服务版本
    pub server_version: String,
    /// 常驻会话历史最多保留的消息条数（按 user 边界裁剪）
    pub max_history_messages: usize,
    /// 是否开启工具权限请求（关闭时跳过审批，直接执行工具）
    pub approval_enabled: bool,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            root: std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir()),
            protocol_version: 1,
            server_name: "AgentWork ACP".to_string(),
            server_version: env!("CARGO_PKG_VERSION").to_string(),
            max_history_messages: 24,
            approval_enabled: true,
        }
    }
}

/// 客户端权限决策（含可选的持久化作用域）
#[derive(Debug, Clone, Copy)]
struct AcpDecision {
    decision: ApprovalDecision,
    remember_scope: Option<&'static str>,
}

impl AcpDecision {
    fn deny() -> Self {
        Self {
            decision: ApprovalDecision::Deny,
            remember_scope: None,
        }
    }

    /// 解析 `session/request_permission` 响应中的 outcome.selected.optionId
    fn from_client_value(value: &Value) -> Self {
        let outcome = &value["result"]["outcome"];
        if outcome["outcome"] != "selected" {
            return Self::deny();
        }
        match outcome["optionId"].as_str().unwrap_or("") {
            "allow_once" => Self {
                decision: ApprovalDecision::Allow,
                remember_scope: None,
            },
            "allow_always_tool" => Self {
                decision: ApprovalDecision::Allow,
                remember_scope: Some("tool"),
            },
            "allow_always_params" => Self {
                decision: ApprovalDecision::Allow,
                remember_scope: Some("params"),
            },
            "reject_always_tool" => Self {
                decision: ApprovalDecision::Deny,
                remember_scope: Some("tool"),
            },
            _ => Self::deny(),
        }
    }
}

/// 单个常驻会话状态
struct AcpSession {
    history: Vec<LlmMessage>,
    cwd: PathBuf,
}

/// 裁剪历史消息：按 user 消息边界保留最近 max 条，避免切断 tool_calls ↔ tool 结果配对
pub fn trim_history(messages: Vec<LlmMessage>, max: usize) -> Vec<LlmMessage> {
    if max == 0 || messages.len() <= max {
        return messages;
    }
    let mut start = messages.len() - max;
    while start < messages.len() && messages[start].role != "user" {
        start += 1;
    }
    if start >= messages.len() {
        start = messages
            .iter()
            .rposition(|m| m.role == "user")
            .unwrap_or(messages.len());
    }
    messages[start..].to_vec()
}

/// ACP 协议运行时（常驻于进程，持有会话与审批通道）
struct AcpRuntime<W: AsyncWrite + Unpin + Send + 'static> {
    engine: Box<dyn LlmEngine>,
    tools: Arc<ToolRegistry>,
    policy: Arc<ApprovalPolicyStore>,
    config: AcpConfig,
    out: Arc<tokio::sync::Mutex<W>>,
    sessions: Mutex<HashMap<String, AcpSession>>,
    cancels: Mutex<HashMap<String, CancelToken>>,
    pending_permissions: Mutex<HashMap<u64, oneshot::Sender<AcpDecision>>>,
    next_request_id: AtomicU64,
    next_session_id: AtomicU64,
}

type OutTx = mpsc::UnboundedSender<String>;

impl<W: AsyncWrite + Unpin + Send + 'static> AcpRuntime<W> {
    fn send_jsonrpc(&self, tx: &OutTx, value: Value) {
        let _ = tx.send(value.to_string());
    }

    fn respond(&self, tx: &OutTx, id: Value, result: Value) {
        self.send_jsonrpc(tx, json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn respond_error(&self, tx: &OutTx, id: Value, code: i64, message: &str) {
        self.send_jsonrpc(
            tx,
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
        );
    }

    async fn handle_message(self: Arc<Self>, msg: Value, tx: OutTx) -> Result<()> {
        let id = msg.get("id").cloned();

        // 客户端对 session/request_permission 的响应（没有 method）
        if msg.get("method").is_none() {
            if let Some(n) = id.as_ref().and_then(|v| v.as_u64()) {
                let sender = self.pending_permissions.lock().unwrap().remove(&n);
                if let Some(sender) = sender {
                    let _ = sender.send(AcpDecision::from_client_value(&msg));
                }
            }
            return Ok(());
        }

        let method = msg["method"].as_str().unwrap_or("").to_string();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        match method.as_str() {
            "initialize" => {
                self.respond(
                    &tx,
                    id.unwrap_or(Value::Null),
                    json!({
                        "protocolVersion": self.config.protocol_version,
                        "serverCapabilities": {"loadSession": false},
                        "serverInfo": {
                            "name": self.config.server_name,
                            "version": self.config.server_version
                        }
                    }),
                );
            }
            "session/new" => {
                let seq = self.next_session_id.fetch_add(1, Ordering::SeqCst);
                let session_id = format!("sess_{}", seq + 1);
                let cwd = params["cwd"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.config.root.clone());
                self.sessions.lock().unwrap().insert(
                    session_id.clone(),
                    AcpSession {
                        history: Vec::new(),
                        cwd,
                    },
                );
                self.respond(&tx, id.unwrap_or(Value::Null), json!({"sessionId": session_id}));
            }
            "session/prompt" => {
                let Some(req_id) = id else {
                    return Ok(());
                };
                let session_id = params["sessionId"].as_str().unwrap_or("").to_string();
                if !self.sessions.lock().unwrap().contains_key(&session_id) {
                    self.respond_error(&tx, req_id, -32002, "SESSION_NOT_FOUND");
                    return Ok(());
                }
                let prompt = params["prompt"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|p| p["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                if prompt.trim().is_empty() {
                    self.respond_error(&tx, req_id, -32602, "EMPTY_PROMPT");
                    return Ok(());
                }
                let token = CancelToken::new();
                self.cancels
                    .lock()
                    .unwrap()
                    .insert(session_id.clone(), token.clone());
                let runtime = Arc::clone(&self);
                tokio::spawn(async move {
                    runtime
                        .run_prompt(session_id, prompt, req_id, token, tx)
                        .await;
                });
            }
            "session/cancel" | "cancel" => {
                let cancels = self.cancels.lock().unwrap();
                if let Some(sid) = params["sessionId"].as_str() {
                    if let Some(token) = cancels.get(sid) {
                        token.cancel();
                    }
                } else {
                    for token in cancels.values() {
                        token.cancel();
                    }
                }
                if let Some(req_id) = id {
                    self.respond(&tx, req_id, json!({}));
                }
            }
            "ping" => {
                self.respond(&tx, id.unwrap_or(Value::Null), json!({}));
            }
            other => {
                if let Some(req_id) = id {
                    self.respond_error(&tx, req_id, -32601, &format!("未知方法: {other}"));
                }
            }
        }
        Ok(())
    }

    async fn run_prompt(
        self: Arc<Self>,
        session_id: String,
        prompt: String,
        req_id: Value,
        cancel: CancelToken,
        tx: OutTx,
    ) {
        let history = self
            .sessions
            .lock()
            .unwrap()
            .get(&session_id)
            .map(|s| s.history.clone())
            .unwrap_or_default();
        let config = AgentLoopConfig {
            workflow_id: session_id.clone(),
            ..Default::default()
        };
        let tc_ids: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let emitter: crate::EventEmitter = {
            let tx = tx.clone();
            let sid = session_id.clone();
            let tc_ids = Arc::clone(&tc_ids);
            Arc::new(move |evt| {
                emit_update(tx.clone(), sid.clone(), evt, tc_ids.clone());
            })
        };
        let mut loop_ = AgentLoop::new(self.engine.as_ref(), Arc::clone(&self.tools), config)
            .with_history(history)
            .with_cancel(cancel.clone())
            .with_emitter(emitter);
        if self.config.approval_enabled {
            let approver = AcpToolApprover {
                runtime: Arc::clone(&self),
                session_id: session_id.clone(),
                tx: tx.clone(),
                receivers: Mutex::new(HashMap::new()),
            };
            loop_ = loop_.with_approver(Arc::new(
                self.policy.approver(Some(Arc::new(approver))),
            ) as Arc<dyn ToolApprover>);
        }

        let result = loop_.run(&prompt).await;
        self.cancels.lock().unwrap().remove(&session_id);
        match result {
            Ok(res) => {
                let mut history: Vec<LlmMessage> = res
                    .messages
                    .into_iter()
                    .filter(|m| m.role != "system")
                    .collect();
                history = trim_history(history, self.config.max_history_messages);
                if let Some(session) = self.sessions.lock().unwrap().get_mut(&session_id) {
                    session.history = history;
                }
                let stop_reason = if res.cancelled { "cancelled" } else { "end_turn" };
                self.respond(&tx, req_id, json!({"stopReason": stop_reason}));
            }
            Err(err) => {
                self.respond_error(&tx, req_id, -32000, &err.to_string());
            }
        }
    }
}

/// 把 StreamEvent 转成 ACP `session/update` 通知
fn emit_update(tx: OutTx, session_id: String, evt: StreamEvent, tc_ids: Arc<Mutex<VecDeque<String>>>) {
    let update = match evt {
        StreamEvent::Thinking { delta, .. } => {
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": delta}})
        }
        StreamEvent::ToolCall {
            tool_name,
            arguments,
            status,
            ..
        } => {
            let raw_input: Value = serde_json::from_str(&arguments).unwrap_or(Value::Null);
            match status {
                ToolCallStatus::Started => {
                    let mut queue = tc_ids.lock().unwrap();
                    let seq = queue.len() + 1;
                    let id = format!("tc_{seq}_{tool_name}");
                    queue.push_back(id.clone());
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "title": tool_name,
                        "rawInput": raw_input,
                        "status": "in_progress"
                    })
                }
                terminal => {
                    let id = tc_ids
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| format!("tc_0_{tool_name}"));
                    match terminal {
                        ToolCallStatus::Succeeded { result_summary } => json!({
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": id,
                            "status": "completed",
                            "content": [{"type": "text", "text": result_summary}]
                        }),
                        ToolCallStatus::Failed { error } => json!({
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": id,
                            "status": "failed",
                            "content": [{"type": "text", "text": error}]
                        }),
                        ToolCallStatus::Started => unreachable!(),
                    }
                }
            }
        }
        StreamEvent::ApprovalRequired { .. } | StreamEvent::Done { .. } => return,
        StreamEvent::Error { message, .. } => json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": format!("[错误] {message}")}
        }),
        StreamEvent::Progress {
            task_title,
            new_state,
            percent,
            ..
        } => json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": format!("[{new_state} {percent}%] {task_title}")}
        }),
    };
    let _ = tx.send(
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session_id, "update": update}
        })
        .to_string(),
    );
}

/// 交互权限请求审批器（在 PolicyApprover 未命中规则时触发）
struct AcpToolApprover<W: AsyncWrite + Unpin + Send + 'static> {
    runtime: Arc<AcpRuntime<W>>,
    session_id: String,
    tx: OutTx,
    receivers: Mutex<HashMap<String, oneshot::Receiver<AcpDecision>>>,
}

#[async_trait]
impl<W: AsyncWrite + Unpin + Send + 'static> ToolApprover for AcpToolApprover<W> {
    fn prepare(&self, request: &ApprovalRequest) {
        let id = self.runtime.next_request_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        self.runtime.pending_permissions.lock().unwrap().insert(id, sender);
        self.receivers
            .lock()
            .unwrap()
            .insert(request.approval_id.clone(), receiver);
        self.runtime.send_jsonrpc(
            &self.tx,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/request_permission",
                "params": {
                    "sessionId": self.session_id,
                    "toolCallId": request.approval_id,
                    "toolName": request.tool_name,
                    "arguments": request.params,
                    "options": [
                        {"optionId": "allow_once", "name": "允许一次", "kind": "allow_once"},
                        {"optionId": "allow_always_tool", "name": "总是允许该工具", "kind": "allow_constant"},
                        {"optionId": "allow_always_params", "name": "允许此参数组合", "kind": "allow_constant"},
                        {"optionId": "reject_once", "name": "拒绝一次", "kind": "reject_once"},
                        {"optionId": "reject_always_tool", "name": "总是拒绝该工具", "kind": "reject_constant"}
                    ]
                }
            }),
        );
    }

    async fn approve(&self, request: ApprovalRequest) -> Result<ApprovalDecision> {
        let receiver = self.receivers.lock().unwrap().remove(&request.approval_id);
        let decision = match receiver {
            Some(r) => r.await.unwrap_or_else(|_| AcpDecision::deny()),
            None => AcpDecision::deny(),
        };
        if let Some(scope_name) = decision.remember_scope {
            let scope = ApprovalScope::from_request(&request, scope_name)?;
            self.runtime.policy.add_rule(scope, decision.decision, None)?;
        }
        Ok(decision.decision)
    }
}

/// 启动 stdio ACP 常驻服务（读 stdin / 写 stdout）
pub async fn serve_stdio(engine: Box<dyn LlmEngine>, config: AcpConfig) -> Result<()> {
    serve(engine, config, tokio::io::stdin(), tokio::io::stdout()).await
}

/// 启动 ACP 服务（可注入任意 AsyncBufRead / AsyncWrite，便于测试）
pub async fn serve<R, W>(engine: Box<dyn LlmEngine>, config: AcpConfig, reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FileToolProvider::new(&config.root)));
    let policy = Arc::new(
        ApprovalPolicyStore::open(ApprovalPolicyStore::default_path(&config.root))
            .map_err(|e| TeamError::Other(e.to_string()))?,
    );
    let runtime = Arc::new(AcpRuntime {
        engine,
        tools: Arc::new(registry),
        policy,
        config,
        out: Arc::new(tokio::sync::Mutex::new(writer)),
        sessions: Mutex::new(HashMap::new()),
        cancels: Mutex::new(HashMap::new()),
        pending_permissions: Mutex::new(HashMap::new()),
        next_request_id: AtomicU64::new(1),
        next_session_id: AtomicU64::new(1),
    });
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let mut lines = BufReader::new(reader);
    let mut line = String::new();

    loop {
        tokio::select! {
            n = lines.read_line(&mut line) => {
                match n {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim().to_string();
                        line.clear();
                        if trimmed.is_empty() { continue; }
                        let msg: Value = match serde_json::from_str(&trimmed) {
                            Ok(v) => v,
                            Err(err) => {
                                runtime.send_jsonrpc(&out_tx, json!({
                                    "jsonrpc": "2.0", "id": Value::Null,
                                    "error": {"code": -32700, "message": format!("解析失败: {err}")}
                                }));
                                continue;
                            }
                        };
                        Arc::clone(&runtime).handle_message(msg, out_tx.clone()).await?;
                    }
                    Err(err) => return Err(TeamError::Other(format!("ACP 读取失败: {err}"))),
                }
            }
            Some(msg) = out_rx.recv() => {
                let mut out = runtime.out.lock().await;
                out.write_all(msg.as_bytes()).await
                    .map_err(|e| TeamError::Other(format!("ACP 写入失败: {e}")))?;
                out.write_all(b"\n").await
                    .map_err(|e| TeamError::Other(format!("ACP 写入失败: {e}")))?;
                out.flush().await
                    .map_err(|e| TeamError::Other(format!("ACP 刷新失败: {e}")))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_history_keeps_user_boundary_and_tool_pairs() {
        let msgs = vec![
            LlmMessage::user("q1"),
            LlmMessage::assistant_tool_calls(Vec::new(), "a1"),
            LlmMessage::tool_result("c1", "r1"),
            LlmMessage::user("q2"),
            LlmMessage::assistant_tool_calls(Vec::new(), "a2"),
        ];
        let trimmed = trim_history(msgs, 3);
        assert!(trimmed.len() <= 3);
        assert_eq!(trimmed[0].role, "user");
        assert_eq!(trimmed[0].content, "q2");
        assert!(trimmed.iter().all(|m| m.role != "tool"));
    }

    #[test]
    fn acp_decision_maps_option_ids() {
        let allow = AcpDecision::from_client_value(&json!({
            "result": {"outcome": {"outcome": "selected", "optionId": "allow_always_params"}}
        }));
        assert_eq!(allow.decision, ApprovalDecision::Allow);
        assert_eq!(allow.remember_scope, Some("params"));
        let deny = AcpDecision::from_client_value(&json!({
            "result": {"outcome": {"outcome": "selected", "optionId": "reject_always_tool"}}
        }));
        assert_eq!(deny.decision, ApprovalDecision::Deny);
        assert_eq!(deny.remember_scope, Some("tool"));
        assert_eq!(AcpDecision::from_client_value(&json!({})).decision, ApprovalDecision::Deny);
    }
}
