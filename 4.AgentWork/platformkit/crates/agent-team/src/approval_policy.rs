// 审批策略持久化与策略中心（AW L2 执行层）
//
// 在 ToolApprover 之上提供「一次决策 → 持久化规则」能力：
// - 规则作用域：global / tool / tool_params（按工具参数指纹），精度越高优先级越高；
// - 落盘到 <root>/.aw/approval-policy.json，重启桌面端或 ACP 常驻进程后仍生效；
// - PolicyApprover 先查持久化规则，未命中再回退交互审批器（DesktopApprover / ACP 权限请求）。
//
// 安全默认：没有任何匹配规则且无交互审批器时一律 Deny，绝不静默放行写工具。

use crate::approval::{ApprovalDecision, ApprovalRequest, ToolApprover};
use crate::error::{Result, TeamError};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// 规则作用域（精度从低到高：global → tool → tool_params）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalScope {
    /// 所有工具
    Global,
    /// 指定工具名
    Tool { tool_name: String },
    /// 指定工具名 + 参数指纹
    ToolParams {
        tool_name: String,
        params_fingerprint: String,
    },
}

impl ApprovalScope {
    /// 按作用域名构造（tool / params / global）
    pub fn from_request(req: &ApprovalRequest, scope: &str) -> Result<Self> {
        match scope {
            "global" => Ok(Self::Global),
            "tool" => Ok(Self::Tool {
                tool_name: req.tool_name.clone(),
            }),
            "params" => Ok(Self::ToolParams {
                tool_name: req.tool_name.clone(),
                params_fingerprint: params_fingerprint(&req.params),
            }),
            other => Err(TeamError::Config(format!(
                "未知审批作用域: {other}（支持 tool / params / global）"
            ))),
        }
    }

    /// 匹配优先级（数值越大越优先）
    pub fn specificity(&self) -> u8 {
        match self {
            Self::Global => 1,
            Self::Tool { .. } => 2,
            Self::ToolParams { .. } => 3,
        }
    }

    /// 展示标签
    pub fn label(&self) -> String {
        match self {
            Self::Global => "所有工具".to_string(),
            Self::Tool { tool_name } => format!("工具 {tool_name}"),
            Self::ToolParams {
                tool_name,
                params_fingerprint,
            } => format!("工具 {tool_name}（参数 {params_fingerprint}）"),
        }
    }

    /// 是否匹配本次审批请求
    pub fn matches(&self, req: &ApprovalRequest) -> bool {
        match self {
            Self::Global => true,
            Self::Tool { tool_name } => tool_name == &req.tool_name,
            Self::ToolParams {
                tool_name,
                params_fingerprint: fp,
            } => tool_name == &req.tool_name && fp == &params_fingerprint(&req.params),
        }
    }
}

/// 对工具参数计算稳定指纹（FNV-1a 64 位 → 16 位 hex）
///
/// serde_json::Map 默认按 BTreeMap 有序序列化，键顺序不影响结果。
pub fn params_fingerprint(params: &Value) -> String {
    let text = serde_json::to_string(params).unwrap_or_default();
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// 一条持久化审批规则
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRule {
    pub id: String,
    pub scope: ApprovalScope,
    pub decision: ApprovalDecision,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 审批策略文件内容
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalPolicy {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub rules: Vec<ApprovalRule>,
}

fn default_version() -> u32 {
    1
}

impl Default for ApprovalPolicy {
    fn default() -> Self {
        Self {
            version: default_version(),
            rules: Vec::new(),
        }
    }
}

impl ApprovalPolicy {
    /// 从 JSON 文件加载；不存在时返回空策略
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| TeamError::Config(format!("读取审批策略失败 {}: {e}", path.display())))?;
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(&text)
            .map_err(|e| TeamError::Config(format!("解析审批策略失败 {}: {e}", path.display())))
    }

    /// 写入 JSON 文件（自动创建父目录）
    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    TeamError::Config(format!("创建审批策略目录失败 {}: {e}", parent.display()))
                })?;
            }
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| TeamError::Config(format!("序列化审批策略失败: {e}")))?;
        std::fs::write(path, text)
            .map_err(|e| TeamError::Config(format!("写入审批策略失败 {}: {e}", path.display())))
    }

    /// 查找本次调用命中的最高优先级规则（同优先级取最新追加的一条）
    pub fn match_rule(&self, req: &ApprovalRequest) -> Option<&ApprovalRule> {
        self.rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| rule.scope.matches(req))
            .max_by_key(|(idx, rule)| (rule.scope.specificity(), *idx))
            .map(|(_, rule)| rule)
    }

    /// 查询决策
    pub fn decide(&self, req: &ApprovalRequest) -> Option<ApprovalDecision> {
        self.match_rule(req).map(|rule| rule.decision)
    }

    /// 追加一条规则（同作用域同决策去重，避免重复点击产生冗余）
    pub fn add_rule(
        &mut self,
        scope: ApprovalScope,
        decision: ApprovalDecision,
        note: Option<String>,
    ) -> ApprovalRule {
        if let Some(existing) = self.rules.iter_mut().find(|r| {
            r.scope == scope
                && r.decision == decision
                && r.note.as_deref().unwrap_or("") == note.as_deref().unwrap_or("")
        }) {
            existing.created_at = chrono::Utc::now().to_rfc3339();
            return existing.clone();
        }
        let stamp = chrono::Utc::now().timestamp_millis();
        let suffix = match &scope {
            ApprovalScope::ToolParams {
                params_fingerprint, ..
            } => &params_fingerprint[..4.min(params_fingerprint.len())],
            _ => "0000",
        };
        let rule = ApprovalRule {
            id: format!("rule_{stamp}_{suffix}"),
            scope,
            decision,
            created_at: chrono::Utc::now().to_rfc3339(),
            note,
        };
        self.rules.push(rule.clone());
        rule
    }

    /// 删除规则
    pub fn remove_rule(&mut self, id: &str) -> bool {
        let before = self.rules.len();
        self.rules.retain(|r| r.id != id);
        before != self.rules.len()
    }
}

/// 带文件持久化的策略中心
#[derive(Debug, Clone)]
pub struct ApprovalPolicyStore {
    path: PathBuf,
    policy: Arc<Mutex<ApprovalPolicy>>,
}

impl ApprovalPolicyStore {
    /// 打开（或创建）策略文件
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let policy = ApprovalPolicy::load(&path)?;
        Ok(Self {
            path,
            policy: Arc::new(Mutex::new(policy)),
        })
    }

    /// 默认路径：<root>/.aw/approval-policy.json
    pub fn default_path(root: impl AsRef<Path>) -> PathBuf {
        root.as_ref().join(".aw").join("approval-policy.json")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 获取当前策略快照
    pub fn policy(&self) -> ApprovalPolicy {
        self.policy.lock().unwrap().clone()
    }

    /// 按当前策略查询决策
    pub fn decide(&self, req: &ApprovalRequest) -> Option<ApprovalDecision> {
        self.policy.lock().unwrap().decide(req)
    }

    /// 新增规则并立即落盘
    pub fn add_rule(
        &self,
        scope: ApprovalScope,
        decision: ApprovalDecision,
        note: Option<String>,
    ) -> Result<ApprovalRule> {
        let mut policy = self.policy.lock().unwrap();
        let rule = policy.add_rule(scope, decision, note);
        policy.save(&self.path)?;
        Ok(rule)
    }

    /// 删除规则并立即落盘
    pub fn remove_rule(&self, id: &str) -> Result<bool> {
        let mut policy = self.policy.lock().unwrap();
        let removed = policy.remove_rule(id);
        if removed {
            policy.save(&self.path)?;
        }
        Ok(removed)
    }

    /// 清空全部规则并立即落盘
    pub fn clear(&self) -> Result<()> {
        let mut policy = self.policy.lock().unwrap();
        policy.rules.clear();
        policy.save(&self.path)
    }

    /// 构造策略优先审批器：命中规则直接决策，否则回退到交互审批器
    pub fn approver(
        self: &Arc<Self>,
        fallback: Option<Arc<dyn ToolApprover>>,
    ) -> PolicyApprover {
        PolicyApprover {
            store: Arc::clone(self),
            fallback,
        }
    }
}

/// 策略优先审批器
pub struct PolicyApprover {
    store: Arc<ApprovalPolicyStore>,
    fallback: Option<Arc<dyn ToolApprover>>,
}

#[async_trait]
impl ToolApprover for PolicyApprover {
    fn prepare(&self, request: &ApprovalRequest) {
        // 命中持久化规则时无需注册交互通道；仅走 fallback 时提前准备
        if self.store.decide(request).is_none() {
            if let Some(fallback) = &self.fallback {
                fallback.prepare(request);
            }
        }
    }

    async fn approve(&self, request: ApprovalRequest) -> Result<ApprovalDecision> {
        if let Some(decision) = self.store.decide(&request) {
            return Ok(decision);
        }
        match &self.fallback {
            Some(fallback) => fallback.approve(request).await,
            None => Ok(ApprovalDecision::Deny),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn req(tool: &str, params: Value) -> ApprovalRequest {
        ApprovalRequest {
            approval_id: "a1".into(),
            tool_name: tool.into(),
            params,
        }
    }

    #[test]
    fn params_fingerprint_is_order_independent() {
        let a = json!({"path": "demo.txt", "content": "ok"});
        let b = json!({"content": "ok", "path": "demo.txt"});
        assert_eq!(params_fingerprint(&a), params_fingerprint(&b));
        assert_ne!(params_fingerprint(&a), params_fingerprint(&json!({"path": "other.txt"})));
    }

    #[test]
    fn policy_priority_tool_params_over_tool_over_global() {
        let mut policy = ApprovalPolicy::default();
        policy.add_rule(ApprovalScope::Global, ApprovalDecision::Deny, None);
        policy.add_rule(
            ApprovalScope::Tool { tool_name: "file/read".into() },
            ApprovalDecision::Allow,
            None,
        );
        let specific = policy.add_rule(
            ApprovalScope::ToolParams {
                tool_name: "file/read".into(),
                params_fingerprint: params_fingerprint(&json!({"path": "secret.txt"})),
            },
            ApprovalDecision::Deny,
            Some("禁止读 secret".into()),
        );
        assert_eq!(
            policy.decide(&req("file/read", json!({"path": "demo.txt"}))),
            Some(ApprovalDecision::Allow)
        );
        assert_eq!(
            policy.decide(&req("file/read", json!({"path": "secret.txt"}))),
            Some(ApprovalDecision::Deny)
        );
        assert_eq!(
            policy.decide(&req("file/write", json!({"path": "a.txt"}))),
            Some(ApprovalDecision::Deny)
        );
        assert!(policy.remove_rule(&specific.id));
        assert_eq!(
            policy.decide(&req("file/read", json!({"path": "secret.txt"}))),
            Some(ApprovalDecision::Allow)
        );
    }

    #[test]
    fn store_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = ApprovalPolicyStore::default_path(dir.path());
        let store = ApprovalPolicyStore::open(&path).unwrap();
        store
            .add_rule(
                ApprovalScope::from_request(
                    &req("file/write", json!({"path": "a.txt"})),
                    "params",
                )
                .unwrap(),
                ApprovalDecision::Allow,
                None,
            )
            .unwrap();
        assert_eq!(store.policy().rules.len(), 1);
        let reopened = ApprovalPolicyStore::open(&path).unwrap();
        assert_eq!(
            reopened.decide(&req("file/write", json!({"path": "a.txt"}))),
            Some(ApprovalDecision::Allow)
        );
        assert_eq!(
            reopened.decide(&req("file/write", json!({"path": "b.txt"}))),
            None
        );
    }

    #[tokio::test]
    async fn policy_approver_short_circuits_and_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            ApprovalPolicyStore::open(ApprovalPolicyStore::default_path(dir.path())).unwrap(),
        );
        store
            .add_rule(
                ApprovalScope::Tool { tool_name: "file/write".into() },
                ApprovalDecision::Allow,
                None,
            )
            .unwrap();
        let approver = store.approver(None);
        assert_eq!(
            approver
                .approve(req("file/write", json!({"path": "a.txt"})))
                .await
                .unwrap(),
            ApprovalDecision::Allow
        );
        // 无规则、无交互器 → 默认拒绝
        assert_eq!(
            approver
                .approve(req("shell/exec", json!({"cmd": "rm"})))
                .await
                .unwrap(),
            ApprovalDecision::Deny
        );
    }
}
