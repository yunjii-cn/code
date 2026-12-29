// AgentLoop 工具审批端到端示例（真实本地 Qwen4 / Strata-T8）
//
// 运行：
//   APPROVAL_DECISION=deny  cargo run -p agent-team --example agent_loop_approval_strata
//   APPROVAL_DECISION=allow cargo run -p agent-team --example agent_loop_approval_strata
//
// 与桌面端同构：审批请求经 agent_stream 的 approval_required 事件推送，
// 用户决策通过 oneshot 回传；拒绝时工具不会执行，拒绝原因回填给模型继续答复。

use agent_team::{
    AgentLoop, AgentLoopConfig, ApprovalDecision, ApprovalRequest, EventEmitter, FileToolProvider,
    StreamEvent, ToolApprover, ToolRegistry,
};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use timeflow_ai::{AiConfig, LlmProvider, create_engine};

type Pending = Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<ApprovalDecision>>>>;

struct ChannelApprover {
    pending: Pending,
    receivers: Mutex<HashMap<String, tokio::sync::oneshot::Receiver<ApprovalDecision>>>,
}

#[async_trait]
impl ToolApprover for ChannelApprover {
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

    async fn approve(&self, request: ApprovalRequest) -> agent_team::Result<ApprovalDecision> {
        let rx = self.receivers.lock().unwrap().remove(&request.approval_id);
        match rx {
            Some(r) => Ok(r.await.unwrap_or(ApprovalDecision::Deny)),
            None => Ok(ApprovalDecision::Deny),
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let base_url = std::env::var("STRATA_BASE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:18080/v1".to_string());
    let model = std::env::var("STRATA_MODEL")
        .unwrap_or_else(|_| "qwen4-35b-a3b-ud-q4_k_xl".to_string());
    let decision = match std::env::var("APPROVAL_DECISION").as_deref() {
        Ok("allow") => ApprovalDecision::Allow,
        _ => ApprovalDecision::Deny,
    };

    let dir = std::env::temp_dir().join("aw_approval_demo");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("demo.txt"), "AgentWork 审批验证码：AW-AP-3351\n")?;

    let cfg = AiConfig {
        provider: LlmProvider::OpenAi,
        base_url,
        api_key: Some("local-strata".to_string()),
        model,
        timeout: Duration::from_secs(180),
        max_tokens: 2048,
        temperature: 0.2,
        ..Default::default()
    };
    let engine = create_engine(cfg)?;

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FileToolProvider::new(&dir)));
    let config = AgentLoopConfig {
        workflow_id: "wf_approval_demo".to_string(),
        session_db: Some(dir.join(".aw/sessions/state.db")),
        ..Default::default()
    };

    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let pending_emitter = pending.clone();
    let emitter: EventEmitter = Arc::new(move |evt| {
        println!("[event] {}", evt.event_type());
        if let StreamEvent::ApprovalRequired {
            approval_id,
            tool_name,
            arguments,
            ..
        } = evt
        {
            println!("[approval] id={approval_id} tool={tool_name} args={arguments} -> {decision:?}");
            if let Some(tx) = pending_emitter.lock().unwrap().remove(&approval_id) {
                let _ = tx.send(decision);
            }
        }
    });

    let loop_ = AgentLoop::new(engine.as_ref(), Arc::new(registry), config)
        .with_emitter(emitter)
        .with_approver(Arc::new(ChannelApprover {
            pending,
            receivers: Mutex::new(HashMap::new()),
        }));

    let result = loop_
        .run("请用 file/read 工具读取 demo.txt，然后在答复中逐字写出里面的验证码。")
        .await?;

    println!(
        "decision={decision:?} rounds={} tool_calls={} elapsed_ms={}",
        result.rounds,
        result.tool_calls.len(),
        result.elapsed_ms
    );
    for trace in &result.tool_calls {
        println!("tool: {} status={}", trace.tool_name, trace.status);
    }
    println!("content={}", result.content);
    Ok(())
}
