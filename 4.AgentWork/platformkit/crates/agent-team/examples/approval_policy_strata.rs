// 审批策略持久化端到端示例（真实本地 Qwen4 / Strata-T8）
//
// 运行：cargo run -p agent-team --example approval_policy_strata
//
// 流程：
//   1. 第一次 AgentLoop：无策略 → 触发 approval_required → 交互审批 Allow 并记住「参数级」规则落盘；
//   2. 重新打开 ApprovalPolicyStore（模拟重启），再次发起相同请求 → 命中策略直接放行，
//      交互审批器零触发（prompted=0），验证规则持久化与短路生效。

use agent_team::{
    AgentLoop, AgentLoopConfig, ApprovalDecision, ApprovalPolicyStore, ApprovalRequest,
    ApprovalScope, EventEmitter, FileToolProvider, StreamEvent, ToolApprover,
    ToolRegistry,
};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use timeflow_ai::{AiConfig, LlmProvider, create_engine};

type Pending = Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<ApprovalDecision>>>>;

struct ChannelApprover {
    pending: Pending,
    receivers: Mutex<HashMap<String, tokio::sync::oneshot::Receiver<ApprovalDecision>>>,
    prompted: Arc<AtomicUsize>,
}

#[async_trait]
impl ToolApprover for ChannelApprover {
    fn prepare(&self, request: &ApprovalRequest) {
        self.prompted.fetch_add(1, Ordering::SeqCst);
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

fn make_engine() -> anyhow::Result<Box<dyn timeflow_ai::LlmEngine>> {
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
    Ok(create_engine(cfg)?)
}

fn make_registry(dir: &std::path::Path) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FileToolProvider::new(dir)));
    Arc::new(registry)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join("aw_policy_demo");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("demo.txt"), "AgentWork 策略验证码：AW-POL-7749\n")?;
    let policy_path = ApprovalPolicyStore::default_path(&dir);
    let _ = std::fs::remove_file(&policy_path);

    let engine = make_engine()?;
    let registry = make_registry(&dir);
    let prompt = "请用 file/read 工具读取 demo.txt，然后在答复中逐字写出里面的验证码。";

    // 第 1 轮：无策略 → 弹窗审批 → 记住「参数级 Allow」规则
    let store1 = Arc::new(ApprovalPolicyStore::open(&policy_path)?);
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let prompted = Arc::new(AtomicUsize::new(0));
    let store_for_rule = Arc::clone(&store1);
    let pending_for_evt = Arc::clone(&pending);
    let emitter: EventEmitter = Arc::new(move |evt| {
        if let StreamEvent::ApprovalRequired {
            approval_id,
            tool_name,
            arguments,
            ..
        } = evt
        {
            println!("[approval-1] id={approval_id} tool={tool_name} args={arguments}");
            let params: serde_json::Value =
                serde_json::from_str(&arguments).unwrap_or(serde_json::Value::Null);
            let req = ApprovalRequest {
                approval_id: approval_id.clone(),
                tool_name: tool_name.clone(),
                params,
            };
            let scope = ApprovalScope::from_request(&req, "params").unwrap();
            store_for_rule
                .add_rule(scope, ApprovalDecision::Allow, Some("演示记住参数".into()))
                .unwrap();
            if let Some(tx) = pending_for_evt.lock().unwrap().remove(&approval_id) {
                let _ = tx.send(ApprovalDecision::Allow);
            }
        }
    });
    let interactive1 = Arc::new(ChannelApprover {
        pending,
        receivers: Mutex::new(HashMap::new()),
        prompted: Arc::clone(&prompted),
    });
    let approver1 = store1.approver(Some(interactive1));
    let loop1 = AgentLoop::new(engine.as_ref(), Arc::clone(&registry), AgentLoopConfig {
        workflow_id: "wf_policy_1".into(),
        ..Default::default()
    })
    .with_emitter(emitter)
    .with_approver(Arc::new(approver1) as Arc<dyn ToolApprover>);
    let r1 = loop1.run(prompt).await?;
    println!(
        "[run-1] rounds={} tool_calls={} prompted={} elapsed_ms={}",
        r1.rounds,
        r1.tool_calls.len(),
        prompted.load(Ordering::SeqCst),
        r1.elapsed_ms
    );
    assert_eq!(prompted.load(Ordering::SeqCst), 1);
    assert!(r1.content.contains("AW-POL-7749"), "首轮应读出验证码");
    assert_eq!(store1.policy().rules.len(), 1);

    // 第 2 轮：重新打开策略文件（模拟重启）→ 命中规则，交互审批器零触发
    let store2 = Arc::new(ApprovalPolicyStore::open(&policy_path)?);
    let prompted2 = Arc::new(AtomicUsize::new(0));
    let interactive2 = Arc::new(ChannelApprover {
        pending: Arc::new(Mutex::new(HashMap::new())),
        receivers: Mutex::new(HashMap::new()),
        prompted: Arc::clone(&prompted2),
    });
    let approver2 = store2.approver(Some(interactive2));
    let loop2 = AgentLoop::new(engine.as_ref(), registry, AgentLoopConfig {
        workflow_id: "wf_policy_2".into(),
        ..Default::default()
    })
    .with_approver(Arc::new(approver2) as Arc<dyn ToolApprover>);
    let r2 = loop2.run(prompt).await?;
    println!(
        "[run-2] rounds={} tool_calls={} prompted={} elapsed_ms={}",
        r2.rounds,
        r2.tool_calls.len(),
        prompted2.load(Ordering::SeqCst),
        r2.elapsed_ms
    );
    assert_eq!(prompted2.load(Ordering::SeqCst), 0, "命中持久化策略应跳过交互审批");
    assert!(r2.content.contains("AW-POL-7749"), "次轮应读出验证码");
    println!("policy_file={}", policy_path.display());
    println!("PASS: 审批策略持久化与短路生效");
    Ok(())
}
