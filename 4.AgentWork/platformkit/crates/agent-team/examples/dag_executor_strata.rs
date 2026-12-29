// DAG 真实规划 + 真实执行端到端冒烟
//
// 运行：
//   cargo run -p agent-team --example dag_executor_strata
//
// 依赖：http://127.0.0.1:18080 已加载本地 Qwen4；claude CLI 在 PATH 中。
// 流程：Qwen4 / Orchestrator 规划 DAG → Claude Code 内部后端逐轮执行就绪任务 → 回写状态机。

use agent_team::{
    DagExecutionOptions, DagScheduler, ExecutorKind, OrchestratorReviewer, execute_dag_step,
    plan_dag,
};
use std::sync::Arc;
use std::collections::HashMap;
use std::time::Instant;
use timeflow_ai::{AiConfig, LlmProvider, RoutingHint, create_engine};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join("aw_dag_executor_e2e");
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    std::fs::create_dir_all(&dir)?;

    let base_url = std::env::var("STRATA_BASE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:18080/v1".to_string());
    let model = std::env::var("STRATA_MODEL")
        .unwrap_or_else(|_| "qwen4-35b-a3b-ud-q4_k_xl".to_string());
    let requirement = "在当前目录创建 hello.txt 内容为 ok，然后创建 check.py 读取 hello.txt 并断言内容为 ok";

    let cfg = AiConfig {
        provider: LlmProvider::OpenAi,
        base_url: base_url.clone(),
        api_key: Some("local-strata".to_string()),
        model: model.clone(),
        timeout: std::time::Duration::from_secs(180),
        max_tokens: 2048,
        temperature: 0.2,
        routing_hint: RoutingHint::Code,
    };
    let engine = create_engine(cfg)?;

    let t0 = Instant::now();
    let dag = plan_dag(engine, &model, requirement, 4).await?;
    println!(
        "PLAN ok: {} ({} tasks) in {}ms",
        dag.workflow_id,
        dag.tasks.len(),
        t0.elapsed().as_millis()
    );
    for t in &dag.tasks {
        println!("  - {} [{}] deps={:?}", t.id, t.title, t.dependencies);
    }

    let auto_review = std::env::var("AUTO_REVIEW").map(|v| v == "1").unwrap_or(false);
    let mut scheduler = DagScheduler::new(dag)?;
    let options = DagExecutionOptions {
        kind: ExecutorKind::ClaudeCode,
        cwd: dir.clone(),
        base_url: base_url.clone(),
        model: model.clone(),
        context_tokens: 32768,
        timeout_secs: 600,
        extra_env: HashMap::new(),
        event_sink: Some(Arc::new(|evt| {
            if let agent_team::StreamEvent::Progress {
                task_id,
                new_state,
                percent,
                ..
            } = evt
            {
                println!("  PROGRESS {task_id} -> {new_state} ({percent}%)");
            }
        })),
        reviewer: if auto_review {
            let review_cfg = timeflow_ai::AiConfig {
                provider: timeflow_ai::LlmProvider::OpenAi,
                base_url: base_url.clone(),
                api_key: Some("local-strata".to_string()),
                model: model.clone(),
                timeout: std::time::Duration::from_secs(180),
                max_tokens: 512,
                temperature: 0.1,
                routing_hint: RoutingHint::Code,
            };
            Some(Arc::new(OrchestratorReviewer::new(
                timeflow_ai::create_engine(review_cfg)?,
                &model,
            )) as Arc<dyn agent_team::DagReviewer>)
        } else {
            None
        },
        artifact_coder: None,
        capture_snapshot: true,
    };

    let mut step = 0;
    while !scheduler.is_finished() && step < 6 {
        step += 1;
        let records = execute_dag_step(&mut scheduler, &options).await?;
        if records.is_empty() {
            println!("STEP {step}: no ready tasks");
            break;
        }
        for rec in &records {
            println!(
                "STEP {step}: {} -> {} success={} exit={:?} {}ms",
                rec.task_id, rec.transition, rec.success, rec.exit_code, rec.elapsed_ms
            );
            println!("  out: {}", rec.output.chars().take(300).collect::<String>());
            println!("  files_changed: {:?}", rec.files_changed);
        }
    }

    println!(
        "DONE progress={:?} finished={} total_ms={}",
        scheduler.progress(),
        scheduler.is_finished(),
        t0.elapsed().as_millis()
    );
    println!("hello.txt = {:?}", std::fs::read_to_string(dir.join("hello.txt")).ok());
    println!("check.py  = {:?}", std::fs::read_to_string(dir.join("check.py")).ok());
    Ok(())
}
