// ACP（Agent Client Protocol）stdio 桥：AW L2 常驻会话服务
//
// 协议：JSON-RPC 2.0 + newline-delimited stdio（ACP v1 子集）
//   client → server: initialize / session/new / session/prompt / session/cancel / ping
//   server → client: session/update（流式通知）、session/request_permission（工具授权请求）
//   client → server: session/request_permission 的响应（outcome.selected.optionId）
//
// 常驻语义：进程内维持多个 session 的对话历史（LlmMessage），跨多次 session/prompt
// 复用上下文；会话历史落盘 <root>/.aw/acp-sessions/<sessionId>.json，支持进程重启后
// 通过 session/load 恢复；工具审批经 ApprovalPolicyStore 优先匹配持久化规则，未命中才向客户端请求权限。
// 工作目录采用单例租约（<root>/.aw/workspace-lease.json），多客户端并发编辑时由先到者持有，
// 同 owner 可重入，其他 owner 收到 WORKSPACE_LEASE_CONFLICT，租约过期后自动接管。
//
// 语义边界：ACP 桥是 AW 的常驻会话接入面（如编辑器 / 客户端直连本地 Qwen4），
// 不引入第二个协调者；任务派单与 L0 写权威仍归 TK/PM。

use crate::agent_loop::{AgentLoop, AgentLoopConfig, CancelToken};
use crate::approval::{ApprovalDecision, ApprovalRequest, ToolApprover};
use crate::approval_policy::{ApprovalPolicyStore, ApprovalScope};
use crate::acp_session::{AcpSessionRecord, AcpSessionStore};
use crate::error::{Result, TeamError};
use crate::workspace_lease::{LeaseError, WorkspaceLeaseGuard, WorkspaceLeaseStore, DEFAULT_LEASE_TTL_SECS};
use crate::stream::{StreamEvent, ToolCallStatus};
use crate::tool_provider::{FileToolProvider, ToolRegistry};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    /// 常驻会话历史字符预算（0=不裁剪；优先取 <root>/.aw/execution-settings.json）
    pub max_history_chars: usize,
    /// 是否开启工具权限请求（关闭时跳过审批，直接执行工具）
    pub approval_enabled: bool,
    /// 客户端标识（默认取 env AW_ACP_CLIENT_ID；initialize.clientInfo.name 可覆盖）
    pub client_id: Option<String>,
    /// 工作目录租约有效期（秒，默认 60）
    pub lease_ttl_secs: u64,
    /// 是否启用工作目录并发租约仲裁（默认开启）
    pub enforce_workspace_lease: bool,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            root: std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir()),
            protocol_version: 1,
            server_name: "AgentWork ACP".to_string(),
            server_version: env!("CARGO_PKG_VERSION").to_string(),
            max_history_messages: 24,
            max_history_chars: crate::execution_settings::DEFAULT_ACP_HISTORY_CHARS,
            approval_enabled: true,
            client_id: std::env::var("AW_ACP_CLIENT_ID").ok(),
            lease_ttl_secs: DEFAULT_LEASE_TTL_SECS,
            enforce_workspace_lease: true,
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
    owner: String,
}

/// 按条数 + 字符双重预算治理历史，返回（治理后历史, 是否裁剪/净化）
///
/// 先按 user 边界保留最近 max_messages 条，再按 max_chars 字符预算压缩/裁剪，
/// 全程维持 tool_calls ↔ tool 结果配对完整。
pub fn trim_history_with_budget(
    messages: Vec<LlmMessage>,
    max_messages: usize,
    max_chars: usize,
) -> (Vec<LlmMessage>, bool) {
    let clean = crate::context_budget::sanitize_history(&messages);
    let sanitized = clean.len() != messages.len();
    let count_capped = if max_messages == 0 || clean.len() <= max_messages {
        clean
    } else {
        let mut start = clean.len() - max_messages;
        while start < clean.len() && clean[start].role != "user" {
            start += 1;
        }
        if start >= clean.len() {
            start = clean
                .iter()
                .rposition(|m| m.role == "user")
                .unwrap_or(clean.len());
        }
        clean[start..].to_vec()
    };
    let count_trimmed = count_capped.len() != messages.len();
    let (fitted, chars_trimmed) = crate::context_budget::fit_history(&count_capped, max_chars);
    (fitted, sanitized || count_trimmed || chars_trimmed)
}

/// 裁剪历史消息：按 user 消息边界保留最近 max 条，避免切断 tool_calls ↔ tool 结果配对
pub fn trim_history(messages: Vec<LlmMessage>, max: usize) -> Vec<LlmMessage> {
    trim_history_with_budget(messages, max, 0).0
}

/// ACP 协议运行时（常驻于进程，持有会话与审批通道）
struct AcpRuntime<W: AsyncWrite + Unpin + Send + 'static> {
    engine: Box<dyn LlmEngine>,
    tools: Arc<ToolRegistry>,
    policy: Arc<ApprovalPolicyStore>,
    session_store: Arc<AcpSessionStore>,
    lease_store: Arc<WorkspaceLeaseStore>,
    lease: Mutex<Option<WorkspaceLeaseGuard>>,
    client_id: Mutex<String>,
    config: AcpConfig,
    out: Arc<tokio::sync::Mutex<W>>,
    sessions: Mutex<HashMap<String, AcpSession>>,
    cancels: Mutex<HashMap<String, CancelToken>>,
    /// 正在执行 prompt 的会话（同一会话串行，不同会话可并发）
    active_prompts: Mutex<HashSet<String>>,
    /// 未决权限请求（request_id → 决策发送者）
    pending_permissions: Mutex<HashMap<u64, oneshot::Sender<AcpDecision>>>,
    /// 会话 → 其未决权限请求 ID，便于 cancel / 结束时清理
    permission_owners: Mutex<HashMap<String, Vec<u64>>>,
    initialized: AtomicBool,
    next_request_id: AtomicU64,
    next_session_id: AtomicU64,
}

type OutTx = mpsc::UnboundedSender<String>;

/// JSON-RPC 错误码（ACP 标准范围 -32000 ~ -32099 为服务端自定义）
pub const ERR_SESSION_NOT_FOUND: i64 = -32002;
pub const ERR_SESSION_BUSY: i64 = -32008;
pub const ERR_LEASE_CONFLICT: i64 = -32009;
pub const ERR_SESSION_OWNER: i64 = -32010;
pub const ERR_CLIENT_ID_MISMATCH: i64 = -32007;
pub const ERR_INVALID_CWD: i64 = -32006;
pub const ERR_INVALID_PARAMS: i64 = -32602;

/// 词法规范化路径（不访问文件系统），用于越界判断
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                // 绝对路径在根目录处截断多余的 `..`，相对路径保留
                if !out.pop() && !out.has_root() {
                    out.push(comp);
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 判断 candidate 是否位于 root 之内（允许相对路径与 `..`，拒绝逃逸）
fn within_root(root: &Path, candidate: &Path) -> bool {
    let root_n = normalize_lexical(root);
    let cand_n = if candidate.is_absolute() {
        normalize_lexical(candidate)
    } else {
        normalize_lexical(&root_n.join(candidate))
    };
    cand_n.starts_with(&root_n)
}

/// 校验客户端标识（防路径/日志注入）
fn validate_client_id(raw: &str) -> std::result::Result<String, String> {
    let cleaned = raw.trim();
    if cleaned.is_empty() || cleaned.len() > 64 {
        return Err("CLIENT_ID_INVALID: 长度须为 1~64".to_string());
    }
    if !cleaned
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return Err("CLIENT_ID_INVALID: 仅允许字母数字与 _ - .".to_string());
    }
    Ok(cleaned.to_string())
}

impl<W: AsyncWrite + Unpin + Send + 'static> AcpRuntime<W> {
    fn send_jsonrpc(&self, tx: &OutTx, value: Value) {
        let _ = tx.send(value.to_string());
    }

    fn respond(&self, tx: &OutTx, id: Value, result: Value) {
        self.send_jsonrpc(tx, json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn respond_error(&self, tx: &OutTx, id: Value, code: i64, message: &str) {
        self.respond_error_data(tx, id, code, message, Value::Null);
    }

    /// 结构化错误：error.data 携带机器可读的错误名与上下文
    fn respond_error_data(&self, tx: &OutTx, id: Value, code: i64, message: &str, data: Value) {
        let name = message
            .split(':')
            .next()
            .unwrap_or(message)
            .trim()
            .to_string();
        let mut data = if data.is_null() { json!({}) } else { data };
        if data.get("code").is_none() {
            data["code"] = json!(name);
        }
        self.send_jsonrpc(
            tx,
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message, "data": data}}),
        );
    }

    fn client_id(&self) -> String {
        self.client_id.lock().unwrap().clone()
    }

    /// 抢占/重入工作目录租约；冲突返回结构化错误供客户端程序化处理
    fn acquire_lease(
        &self,
        session_id: &str,
        cwd: &Path,
    ) -> std::result::Result<(), (i64, String, Value)> {
        if !self.config.enforce_workspace_lease {
            return Ok(());
        }
        let owner = self.client_id();
        match self.lease_store.acquire(
            owner,
            session_id.to_string(),
            cwd.to_path_buf(),
            self.config.lease_ttl_secs,
        ) {
            Ok(guard) => {
                // 同 owner 重入会复用 token，必须先 detach 旧 Guard，否则旧 Guard 的 Drop 会删掉新租约
                let mut slot = self.lease.lock().unwrap();
                if let Some(old) = slot.as_mut() {
                    old.detach();
                }
                *slot = Some(guard);
                Ok(())
            }
            Err(LeaseError::Conflict(lease)) => Err((
                ERR_LEASE_CONFLICT,
                format!(
                    "WORKSPACE_LEASE_CONFLICT: owner={} session={} pid={}",
                    lease.owner, lease.session_id, lease.pid
                ),
                json!({
                    "code": "WORKSPACE_LEASE_CONFLICT",
                    "owner": lease.owner,
                    "sessionId": lease.session_id,
                    "pid": lease.pid,
                    "expiresAtMs": lease.expires_at_ms
                }),
            )),
            Err(e) => Err((
                ERR_LEASE_CONFLICT,
                format!("WORKSPACE_LEASE_ERROR: {e}"),
                json!({"code": "WORKSPACE_LEASE_ERROR"}),
            )),
        }
    }

    /// 心跳/执行前续期；租约丢失时返回结构化错误
    fn renew_lease(&self) -> std::result::Result<(), (i64, String, Value)> {
        if !self.config.enforce_workspace_lease {
            return Ok(());
        }
        let mut slot = self.lease.lock().unwrap();
        match slot.as_mut() {
            Some(guard) => guard.renew().map_err(|e| {
                (
                    ERR_LEASE_CONFLICT,
                    format!("WORKSPACE_LEASE_LOST: {e}"),
                    json!({"code": "WORKSPACE_LEASE_LOST"}),
                )
            }),
            None => Err((
                ERR_LEASE_CONFLICT,
                "WORKSPACE_LEASE_LOST: 未持有工作目录租约".to_string(),
                json!({"code": "WORKSPACE_LEASE_LOST"}),
            )),
        }
    }

    /// 清理某会话全部未决权限请求（cancel / prompt 结束 / 异常时调用）
    fn clear_session_permissions(&self, session_id: &str) {
        let ids = self
            .permission_owners
            .lock()
            .unwrap()
            .remove(session_id)
            .unwrap_or_default();
        let mut pending = self.pending_permissions.lock().unwrap();
        for id in ids {
            pending.remove(&id);
        }
    }

    /// 把内存会话落盘
    fn persist_session(&self, session_id: &str) {
        let sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions.get(session_id) {
            let now = chrono::Utc::now().to_rfc3339();
            let mut record = self
                .session_store
                .load(session_id)
                .ok()
                .flatten()
                .unwrap_or_else(|| {
                    AcpSessionRecord::new(
                        session_id.to_string(),
                        session.cwd.clone(),
                        session.owner.clone(),
                    )
                });
            record.history = session.history.clone();
            record.cwd = session.cwd.clone();
            record.owner = session.owner.clone();
            record.updated_at = now;
            let _ = self.session_store.save(&record);
        }
    }

    /// 后台心跳：定时续期工作目录租约
    fn spawn_heartbeat(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        let interval_secs = (self.config.lease_ttl_secs / 3).max(1);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
            loop {
                ticker.tick().await;
                if self.renew_lease().is_err() {
                    break;
                }
            }
        })
    }

    async fn handle_message(self: Arc<Self>, msg: Value, tx: OutTx) -> Result<()> {
        let id = msg.get("id").cloned();

        // 客户端对 session/request_permission 的响应（没有 method）
        if msg.get("method").is_none() {
            if let Some(n) = id.as_ref().and_then(|v| v.as_u64()) {
                let sender = self.pending_permissions.lock().unwrap().remove(&n);
                for owners in self.permission_owners.lock().unwrap().values_mut() {
                    owners.retain(|v| *v != n);
                }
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
                let req_id = id.unwrap_or(Value::Null);
                // ACP initialize.clientInfo.name 决定会话归属与租约身份；
                // 未携带时回退 config.client_id（AW_ACP_CLIENT_ID），再回退本机 pid。
                let raw = params["clientInfo"]["name"]
                    .as_str()
                    .or_else(|| params["clientId"].as_str())
                    .map(str::to_string)
                    .or_else(|| self.config.client_id.clone())
                    .unwrap_or_else(|| format!("pid-{}", std::process::id()));
                let client_name = match validate_client_id(&raw) {
                    Ok(name) => name,
                    Err(msg) => {
                        self.respond_error(&tx, req_id, ERR_INVALID_PARAMS, &msg);
                        return Ok(());
                    }
                };
                // 已初始化后不允许静默切换身份，否则会制造跨 owner 的孤儿会话
                let mut current = self.client_id.lock().unwrap();
                if self.initialized.load(Ordering::SeqCst) && *current != client_name {
                    self.respond_error_data(
                        &tx,
                        req_id,
                        ERR_CLIENT_ID_MISMATCH,
                        &format!(
                            "CLIENT_ID_MISMATCH: current={} requested={}",
                            *current, client_name
                        ),
                        json!({"code": "CLIENT_ID_MISMATCH", "current": *current, "requested": client_name}),
                    );
                    return Ok(());
                }
                *current = client_name;
                drop(current);
                self.initialized.store(true, Ordering::SeqCst);
                self.respond(
                    &tx,
                    req_id,
                    json!({
                        "protocolVersion": self.config.protocol_version,
                        "serverCapabilities": {"loadSession": true},
                        "serverInfo": {
                            "name": self.config.server_name,
                            "version": self.config.server_version
                        }
                    }),
                );
            }
            "session/new" => {
                let req_id = id.unwrap_or(Value::Null);
                // 会话历史落盘后可能跨进程恢复，ID 必须全局唯一（时间戳 + PID + 进程内序号）
                let seq = self.next_session_id.fetch_add(1, Ordering::SeqCst);
                let session_id = format!(
                    "sess_{}_{}_{}",
                    chrono::Utc::now().timestamp_millis(),
                    std::process::id(),
                    seq + 1
                );
                let cwd = params["cwd"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.config.root.clone());
                // 防止通过 cwd 把 .aw/workspace-lease.json 写到 root 之外
                if !within_root(&self.config.root, &cwd) {
                    self.respond_error_data(
                        &tx,
                        req_id,
                        ERR_INVALID_CWD,
                        &format!("INVALID_CWD: {} 位于工作目录根之外", cwd.display()),
                        json!({"code": "INVALID_CWD", "cwd": cwd, "root": self.config.root}),
                    );
                    return Ok(());
                }
                if let Err((code, msg, data)) = self.acquire_lease(&session_id, &cwd) {
                    self.respond_error_data(&tx, req_id, code, &msg, data);
                    return Ok(());
                }
                let owner = self.client_id();
                self.sessions.lock().unwrap().insert(
                    session_id.clone(),
                    AcpSession {
                        history: Vec::new(),
                        cwd: cwd.clone(),
                        owner: owner.clone(),
                    },
                );
                let record = AcpSessionRecord::new(session_id.clone(), cwd, owner);
                self.session_store.save(&record).map_err(|e| TeamError::Other(e.to_string()))?;
                self.respond(&tx, req_id, json!({"sessionId": session_id}));
            }
            "session/load" => {
                let req_id = id.unwrap_or(Value::Null);
                let session_id = params["sessionId"].as_str().unwrap_or("").to_string();
                let Some(record) = self.session_store.load(&session_id)? else {
                    self.respond_error(&tx, req_id, ERR_SESSION_NOT_FOUND, "SESSION_NOT_FOUND");
                    return Ok(());
                };
                let owner = self.client_id();
                if record.owner != owner {
                    self.respond_error_data(
                        &tx,
                        req_id,
                        ERR_SESSION_OWNER,
                        &format!(
                            "SESSION_OWNED_BY_OTHER_CLIENT: owner={} session={}",
                            record.owner, session_id
                        ),
                        json!({
                            "code": "SESSION_OWNED_BY_OTHER_CLIENT",
                            "owner": record.owner,
                            "sessionId": session_id
                        }),
                    );
                    return Ok(());
                }
                if let Err((code, msg, data)) = self.acquire_lease(&session_id, &record.cwd) {
                    self.respond_error_data(&tx, req_id, code, &msg, data);
                    return Ok(());
                }
                let (history, trimmed) = trim_history_with_budget(
                    record.history.clone(),
                    self.config.max_history_messages,
                    self.config.max_history_chars,
                );
                self.sessions.lock().unwrap().insert(
                    session_id.clone(),
                    AcpSession {
                        history: history.clone(),
                        cwd: record.cwd.clone(),
                        owner: owner.clone(),
                    },
                );
                self.respond(
                    &tx,
                    req_id,
                    json!({
                        "sessionId": session_id,
                        "cwd": record.cwd,
                        "historyLength": history.len(),
                        "historyTrimmed": trimmed
                    }),
                );
            }
            "session/list" => {
                let items = self
                    .session_store
                    .list()?
                    .into_iter()
                    .filter(|r| r.owner == self.client_id())
                    .map(|r| json!({
                        "sessionId": r.session_id,
                        "cwd": r.cwd,
                        "owner": r.owner,
                        "updatedAt": r.updated_at,
                        "historyLength": r.history.len()
                    }))
                    .collect::<Vec<_>>();
                self.respond(&tx, id.unwrap_or(Value::Null), json!({"sessions": items}));
            }
            "session/delete" => {
                let req_id = id.unwrap_or(Value::Null);
                let session_id = params["sessionId"].as_str().unwrap_or("").to_string();
                match self.session_store.load(&session_id)? {
                    Some(record) if record.owner == self.client_id() => {
                        self.session_store.delete(&session_id)?;
                        self.sessions.lock().unwrap().remove(&session_id);
                        self.respond(&tx, req_id, json!({"deleted": true}));
                    }
                    Some(_) => self.respond_error(
                        &tx,
                        req_id,
                        ERR_SESSION_OWNER,
                        "SESSION_OWNED_BY_OTHER_CLIENT",
                    ),
                    None => self.respond_error(&tx, req_id, ERR_SESSION_NOT_FOUND, "SESSION_NOT_FOUND"),
                }
            }
            "session/lease_info" => {
                let lease = self.lease_store.current().map_err(|e| TeamError::Other(e.to_string()))?;
                self.respond(&tx, id.unwrap_or(Value::Null), json!({"lease": lease}));
            }
            "session/takeover_lease" => {
                // 管理员显式强制接管：必须 confirm=true，并写入审计原因
                let req_id = id.unwrap_or(Value::Null);
                if params["confirm"].as_bool() != Some(true) {
                    self.respond_error(
                        &tx,
                        req_id,
                        ERR_INVALID_PARAMS,
                        "CONFIRM_REQUIRED: 强制接管需 confirm=true",
                    );
                    return Ok(());
                }
                let cwd = params["cwd"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.config.root.clone());
                if !within_root(&self.config.root, &cwd) {
                    self.respond_error_data(
                        &tx,
                        req_id,
                        ERR_INVALID_CWD,
                        &format!("INVALID_CWD: {} 位于工作目录根之外", cwd.display()),
                        json!({"code": "INVALID_CWD", "cwd": cwd, "root": self.config.root}),
                    );
                    return Ok(());
                }
                let owner = self.client_id();
                let sid = params["sessionId"]
                    .as_str()
                    .unwrap_or("manual-takeover")
                    .to_string();
                let reason = params["reason"].as_str().map(str::to_string);
                match self.lease_store.force_takeover(
                    owner,
                    sid,
                    cwd,
                    self.config.lease_ttl_secs,
                    reason,
                ) {
                    Ok(guard) => {
                        let summary = json!({
                            "token": guard.lease().token,
                            "owner": guard.lease().owner,
                            "forceTaken": true,
                            "forceReason": guard.lease().force_reason
                        });
                        let mut slot = self.lease.lock().unwrap();
                        if let Some(old) = slot.as_mut() {
                            old.detach();
                        }
                        *slot = Some(guard);
                        self.respond(&tx, req_id, json!({"takenOver": true, "lease": summary}));
                    }
                    Err(e) => self.respond_error(&tx, req_id, ERR_LEASE_CONFLICT, &e.to_string()),
                }
            }
            "session/prompt" => {
                let Some(req_id) = id else {
                    return Ok(());
                };
                let session_id = params["sessionId"].as_str().unwrap_or("").to_string();
                if !self.sessions.lock().unwrap().contains_key(&session_id) {
                    self.respond_error(&tx, req_id, ERR_SESSION_NOT_FOUND, "SESSION_NOT_FOUND");
                    return Ok(());
                }
                // 同一会话串行执行，防止两个 prompt 同时读写同一 history / 工具目录
                if !self
                    .active_prompts
                    .lock()
                    .unwrap()
                    .insert(session_id.clone())
                {
                    self.respond_error_data(
                        &tx,
                        req_id,
                        ERR_SESSION_BUSY,
                        "SESSION_BUSY: 同一会话已有执行中的 prompt",
                        json!({"code": "SESSION_BUSY", "sessionId": session_id}),
                    );
                    return Ok(());
                }
                if let Err((code, msg, data)) = self.renew_lease() {
                    self.active_prompts.lock().unwrap().remove(&session_id);
                    self.respond_error_data(&tx, req_id, code, &msg, data);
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
                    self.active_prompts.lock().unwrap().remove(&session_id);
                    self.respond_error(&tx, req_id, ERR_INVALID_PARAMS, "EMPTY_PROMPT");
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
                    drop(cancels);
                    self.clear_session_permissions(sid);
                } else {
                    let sids: Vec<String> = cancels.keys().cloned().collect();
                    for token in cancels.values() {
                        token.cancel();
                    }
                    drop(cancels);
                    for sid in sids {
                        self.clear_session_permissions(&sid);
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
        self.active_prompts.lock().unwrap().remove(&session_id);
        self.clear_session_permissions(&session_id);
        match result {
            Ok(res) => {
                let mut history: Vec<LlmMessage> = res
                    .messages
                    .into_iter()
                    .filter(|m| m.role != "system")
                    .collect();
                history = trim_history_with_budget(
                    history,
                    self.config.max_history_messages,
                    self.config.max_history_chars,
                )
                .0;
                if let Some(session) = self.sessions.lock().unwrap().get_mut(&session_id) {
                    session.history = history;
                }
                self.persist_session(&session_id);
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
        self.runtime
            .permission_owners
            .lock()
            .unwrap()
            .entry(self.session_id.clone())
            .or_default()
            .push(id);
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
pub async fn serve<R, W>(engine: Box<dyn LlmEngine>, mut config: AcpConfig, reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // 若工作目录存在用户设置文件，ACP 历史预算以设置为准（与桌面端设置 UI 一致）
    if crate::execution_settings::ExecutionSettings::path(&config.root).exists() {
        config.max_history_chars =
            crate::execution_settings::ExecutionSettings::load_or_default(&config.root)
                .acp_history_chars;
    }
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FileToolProvider::new(&config.root)));
    let policy = Arc::new(
        ApprovalPolicyStore::open(ApprovalPolicyStore::default_path(&config.root))
            .map_err(|e| TeamError::Other(e.to_string()))?,
    );
    let session_store = Arc::new(
        AcpSessionStore::open(AcpSessionStore::default_dir(&config.root))
            .map_err(|e| TeamError::Other(e.to_string()))?,
    );
    let lease_store = Arc::new(
        WorkspaceLeaseStore::open(WorkspaceLeaseStore::default_path(&config.root))
            .map_err(|e| TeamError::Other(e.to_string()))?,
    );
    let default_client_id = config
        .client_id
        .clone()
        .unwrap_or_else(|| format!("pid-{}", std::process::id()));
    let runtime = Arc::new(AcpRuntime {
        engine,
        tools: Arc::new(registry),
        policy,
        session_store,
        lease_store,
        lease: Mutex::new(None),
        client_id: Mutex::new(default_client_id),
        config,
        out: Arc::new(tokio::sync::Mutex::new(writer)),
        sessions: Mutex::new(HashMap::new()),
        cancels: Mutex::new(HashMap::new()),
        active_prompts: Mutex::new(HashSet::new()),
        pending_permissions: Mutex::new(HashMap::new()),
        permission_owners: Mutex::new(HashMap::new()),
        initialized: AtomicBool::new(false),
        next_request_id: AtomicU64::new(1),
        next_session_id: AtomicU64::new(1),
    });
    let heartbeat = Arc::clone(&runtime).spawn_heartbeat();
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
    // stdin EOF 前可能仍有未刷出的最终响应，先排空输出队列再释放租约
    while let Ok(msg) = out_rx.try_recv() {
        let mut out = runtime.out.lock().await;
        let _ = out.write_all(msg.as_bytes()).await;
        let _ = out.write_all(b"\n").await;
        let _ = out.flush().await;
    }
    heartbeat.abort();
    runtime.lease.lock().unwrap().take();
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
    fn trim_history_with_budget_respects_chars_and_tool_pairs() {
        let long = "甲".repeat(400);
        let mut msgs = Vec::new();
        for i in 0..4 {
            msgs.push(LlmMessage::user(format!("问题{i}：{long}")));
            msgs.push(LlmMessage::assistant_tool_calls(
                vec![timeflow_ai::ToolCall {
                    id: format!("c{i}"),
                    name: "file/read".to_string(),
                    arguments: "{}".to_string(),
                }],
                String::new(),
            ));
            msgs.push(LlmMessage::tool_result(
                format!("c{i}"),
                format!("结果{i}：{long}"),
            ));
            msgs.push(LlmMessage::assistant_tool_calls(Vec::new(), format!("答复{i}")));
        }
        let (fitted, trimmed) = trim_history_with_budget(msgs.clone(), 100, 1500);
        assert!(trimmed);
        assert!(crate::context_budget::history_chars(&fitted) <= 1500 + 200);
        assert_eq!(fitted[0].role, "user");
        assert_eq!(fitted[0].content, "问题3：".to_string() + &long);
        // 保留 tool_calls 时必须有对应 tool 结果
        for (i, m) in fitted.iter().enumerate() {
            if let Some(calls) = &m.tool_calls {
                let expected: Vec<&str> = calls.iter().map(|c| c.id.as_str()).collect();
                let actual: Vec<&str> = fitted[i + 1..]
                    .iter()
                    .filter(|x| x.role == "tool")
                    .filter_map(|x| x.tool_call_id.as_deref())
                    .take(calls.len())
                    .collect();
                assert_eq!(actual, expected);
            }
        }
        // 预算为 0 时只做条数与协议净化
        let (unlimited, _) = trim_history_with_budget(msgs, 0, 0);
        assert_eq!(unlimited.len(), 16);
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

    #[test]
    fn cwd_guard_rejects_parent_escape_and_allows_subdir() {
        let root = PathBuf::from("D:/work/aw");
        assert!(within_root(&root, Path::new("D:/work/aw")));
        assert!(within_root(&root, Path::new("D:/work/aw/sub")));
        assert!(within_root(&root, Path::new("D:/work/aw/sub/../other")));
        assert!(within_root(&root, Path::new("sub/..")));
        assert!(!within_root(&root, Path::new("D:/work/other")));
        assert!(!within_root(&root, Path::new("../escape")));
        assert!(!within_root(&root, Path::new("D:/work/aw-other")));
    }

    #[test]
    fn client_id_validation_blocks_injection() {
        assert_eq!(validate_client_id(" client-A ").unwrap(), "client-A");
        assert!(validate_client_id("").is_err());
        assert!(validate_client_id("../evil").is_err());
        assert!(validate_client_id("a".repeat(65).as_str()).is_err());
    }
}
