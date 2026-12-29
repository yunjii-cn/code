// 工具审批（AW L2 执行层）
//
// AgentLoop 在调用工具前可通过可插拔 ToolApprover 请求授权：
// - 库侧默认 ReadOnlyApprover（只读工具放行，其余拒绝），适合自动化/单测；
// - 桌面端注入 ChannelApprover，把审批请求经 agent_stream 事件推给前端，
//   用户点击允许/拒绝后由 approve_tool_call 命令唤醒等待中的 oneshot。
//
// 语义边界：审批器只决定「本次工具调用是否执行」；
// 持久化规则与策略中心由 approval_policy.rs 提供，二者通过 PolicyApprover 组合。

use crate::error::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 审批决策
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// 允许执行
    Allow,
    /// 拒绝执行（工具结果回填拒绝原因，由模型继续生成答复）
    Deny,
}

/// 一次工具调用审批请求
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    /// 审批 ID（与前端事件、回传命令一一对应）
    pub approval_id: String,
    /// 工具名称（如 file/read、file/write）
    pub tool_name: String,
    /// 工具参数（JSON 对象）
    pub params: Value,
}

/// 可插拔工具审批器
///
/// 生命周期：`prepare` 在 `ApprovalRequired` 事件发射**之前**同步调用，
/// 用于先注册决策通道，避免前端快速回传时决策早于 `approve` 等待而丢失；
/// `approve` 随后异步等待决策结果。
#[async_trait]
pub trait ToolApprover: Send + Sync {
    /// 发射审批事件前同步准备（默认空实现）
    fn prepare(&self, _request: &ApprovalRequest) {}

    /// 对一次工具调用作出决策
    async fn approve(&self, request: ApprovalRequest) -> Result<ApprovalDecision>;
}

/// 只读白名单审批器：白名单内工具自动放行，其余拒绝
#[derive(Debug, Clone)]
pub struct ReadOnlyApprover {
    /// 自动放行的工具名
    pub auto_allow: Vec<String>,
}

impl Default for ReadOnlyApprover {
    fn default() -> Self {
        Self {
            auto_allow: vec!["file/read".to_string(), "file/list".to_string()],
        }
    }
}

#[async_trait]
impl ToolApprover for ReadOnlyApprover {
    async fn approve(&self, request: ApprovalRequest) -> Result<ApprovalDecision> {
        Ok(if self.auto_allow.iter().any(|t| t == &request.tool_name) {
            ApprovalDecision::Allow
        } else {
            ApprovalDecision::Deny
        })
    }
}

/// 始终放行的审批器（用于显式开启审批但自动通过的场景）
#[derive(Debug, Clone, Default)]
pub struct AllowAllApprover;

#[async_trait]
impl ToolApprover for AllowAllApprover {
    async fn approve(&self, _request: ApprovalRequest) -> Result<ApprovalDecision> {
        Ok(ApprovalDecision::Allow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn readonly_approver_allows_whitelist_and_denies_write() {
        let approver = ReadOnlyApprover::default();
        let allow = approver
            .approve(ApprovalRequest {
                approval_id: "a1".into(),
                tool_name: "file/read".into(),
                params: Value::Null,
            })
            .await
            .unwrap();
        assert_eq!(allow, ApprovalDecision::Allow);
        let deny = approver
            .approve(ApprovalRequest {
                approval_id: "a2".into(),
                tool_name: "file/write".into(),
                params: Value::Null,
            })
            .await
            .unwrap();
        assert_eq!(deny, ApprovalDecision::Deny);
    }
}
