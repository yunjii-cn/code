// AgentLoop 真实本地 Qwen4（Strata-T8）工具调用冒烟示例
//
// 运行：
//   cargo run -p agent-team --example agent_loop_strata
//
// 依赖：http://127.0.0.1:18080 已加载 qwen4-35b-a3b-ud-q4_k_xl（可用 STRATA_BASE_URL / STRATA_MODEL 覆盖）
// 验证：模型通过 function-calling 调用 file/read 读取 demo.txt，在最终答复里给出验证码，
//       并把 thinking / tool_call / done 事件推送出来、会话落到 .aw/sessions/state.db。

use agent_team::{AgentLoop, AgentLoopConfig, CancelToken, EventEmitter, FileToolProvider, ToolRegistry};
use std::sync::Arc;
use std::time::Duration;
use timeflow_ai::{AiConfig, LlmProvider, create_engine};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let base_url = std::env::var("STRATA_BASE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:18080/v1".to_string());
    let model = std::env::var("STRATA_MODEL")
        .unwrap_or_else(|_| "qwen4-35b-a3b-ud-q4_k_xl".to_string());

    let dir = std::env::temp_dir().join("aw_agent_loop_demo");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("demo.txt"), "AgentWork L2 执行层验证码：AW-L2-7749\n")?;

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
        workflow_id: "wf_agent_loop_demo".to_string(),
        role_id: "assistant".to_string(),
        session_db: Some(dir.join(".aw/sessions/state.db")),
        ..Default::default()
    };

    let emitter: EventEmitter = Arc::new(|evt| {
        println!("[event] {}", evt.event_type());
    });
    let token = CancelToken::new();
    if let Ok(ms) = std::env::var("CANCEL_AFTER_MS").map(|v| v.parse::<u64>().unwrap_or(0)) {
        if ms > 0 {
            let t = token.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                println!("[cancel] triggered after {ms}ms");
                t.cancel();
            });
        }
    }
    let loop_ = AgentLoop::new(engine.as_ref(), Arc::new(registry), config)
        .with_emitter(emitter)
        .with_cancel(token);

    let result = loop_
        .run("请用 file/read 工具读取 demo.txt，然后在答复中逐字写出里面的验证码。")
        .await?;

    println!("rounds={} tool_calls={} tokens={} elapsed_ms={} cancelled={}",
        result.rounds, result.tool_calls.len(), result.total_tokens, result.elapsed_ms, result.cancelled);
    for trace in &result.tool_calls {
        println!("tool: {} status={} duration_ms={}", trace.tool_name, trace.status, trace.duration_ms);
    }
    println!("content={}", result.content);
    Ok(())
}
