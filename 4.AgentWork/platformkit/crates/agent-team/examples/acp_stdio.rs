// ACP 常驻会话服务入口（stdio JSON-RPC 2.0，默认接本地 Qwen4 / Strata-T8）
//
// 环境变量：
//   STRATA_BASE_URL  默认 http://127.0.0.1:18080/v1
//   STRATA_MODEL     默认 qwen4-35b-a3b-ud-q4_k_xl
//   AW_ACP_ROOT      工作目录根（工具边界 + .aw/approval-policy.json + .aw/acp-sessions/
//                    + .aw/workspace-lease.json），默认当前目录
//   AW_ACP_APPROVAL  0 关闭工具权限请求，默认开启
//   AW_ACP_CLIENT_ID 默认客户端标识（initialize.clientInfo.name 优先）
//   AW_ACP_LEASE_TTL 工作目录租约有效期秒数，默认 60
//   AW_ACP_NO_LEASE  1 关闭工作目录租约仲裁（仅调试用）
//
// 运行：cargo run -p agent-team --example acp_stdio

use agent_team::{AcpConfig, DEFAULT_LEASE_TTL_SECS};
use std::time::Duration;
use timeflow_ai::{AiConfig, LlmProvider, create_engine};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let root = std::env::var("AW_ACP_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir()));
    let cfg = AiConfig {
        provider: LlmProvider::OpenAi,
        base_url: std::env::var("STRATA_BASE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:18080/v1".to_string()),
        api_key: Some("local-strata".to_string()),
        model: std::env::var("STRATA_MODEL")
            .unwrap_or_else(|_| "qwen4-35b-a3b-ud-q4_k_xl".to_string()),
        timeout: Duration::from_secs(180),
        max_tokens: 2048,
        temperature: 0.2,
        ..Default::default()
    };
    let engine = create_engine(cfg)?;
    let acp = AcpConfig {
        root,
        approval_enabled: std::env::var("AW_ACP_APPROVAL").as_deref() != Ok("0"),
        lease_ttl_secs: std::env::var("AW_ACP_LEASE_TTL")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_LEASE_TTL_SECS),
        enforce_workspace_lease: std::env::var("AW_ACP_NO_LEASE").as_deref() != Ok("1"),
        ..Default::default()
    };
    agent_team::serve_stdio(engine, acp).await?;
    Ok(())
}
