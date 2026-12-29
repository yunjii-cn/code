// Coder 结构化产物落盘 + 工作目录文件快照验收冒烟
//
// 运行：
//   cargo run -p agent-team --example coder_snapshot_strata
//
// 依赖：http://127.0.0.1:18080 已加载本地 Qwen4（可用 STRATA_BASE_URL / STRATA_MODEL 覆盖）。
// 流程：Qwen4 Coder 生成 CodeArtifact → coder.write_artifact 落盘 → 采集文件快照 diff
//       → OrchestratorReviewer 基于「执行输出 + 文件快照内容」自动验收。

use agent_team::{
    Coder, CoderConfig, DagExecutionOptions, DagScheduler, ExecutorKind, OrchestratorReviewer,
    Role, Task, TaskDag, execute_dag_step,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use timeflow_ai::{AiConfig, LlmProvider, RoutingHint, create_engine};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let base_url = std::env::var("STRATA_BASE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:18080/v1".to_string());
    let model = std::env::var("STRATA_MODEL")
        .unwrap_or_else(|_| "qwen4-35b-a3b-ud-q4_k_xl".to_string());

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

    let role = Role {
        id: "coder".to_string(),
        name: "代码工程师".to_string(),
        description: "按任务生成结构化代码改动".to_string(),
        model: model.clone(),
        model_fallback: vec![],
        skills: vec!["coding".to_string()],
        knowledge: vec![],
        permissions: vec!["write_code".to_string()],
        system_prompt: None,
    };
    let coder = Coder::new(role, create_engine(cfg.clone())?, &model).with_config(CoderConfig {
        max_tokens: 2048,
        temperature: 0.1,
        include_context: false,
    });
    let review_engine = create_engine(AiConfig {
        max_tokens: 512,
        temperature: 0.1,
        ..cfg.clone()
    })?;

    let mut dag = TaskDag::new("wf_coder_snapshot", "创建 hello.txt 内容为 ok");
    dag.add_task(
        Task::new("task-1", "创建 hello.txt 内容为 ok", "coder")
            .with_description("在当前工作目录创建 hello.txt，文件内容严格为 ok")
            .with_acceptance("hello.txt 存在且内容为 ok"),
    )?;
    let mut scheduler = DagScheduler::new(dag)?;

    let options = DagExecutionOptions {
        kind: ExecutorKind::ClaudeCode, // artifact_coder 存在时不会调用 CLI 执行器
        cwd: dir.path().to_path_buf(),
        base_url: cfg.base_url,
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
        reviewer: Some(Arc::new(OrchestratorReviewer::new(
            review_engine,
            &model,
        ))),
        artifact_coder: Some(Arc::new(coder)),
        capture_snapshot: true,
    };

    let t0 = Instant::now();
    let records = execute_dag_step(&mut scheduler, &options).await?;
    for rec in &records {
        println!(
            "RECORD {} -> kind={} success={} transition={} files_changed={:?} {}ms",
            rec.task_id, rec.kind, rec.success, rec.transition, rec.files_changed, rec.elapsed_ms
        );
        println!("  output: {}", rec.output.chars().take(500).collect::<String>());
    }
    println!(
        "DONE progress={:?} total_ms={} hello.txt={:?}",
        scheduler.progress(),
        t0.elapsed().as_millis(),
        std::fs::read_to_string(dir.path().join("hello.txt")).ok()
    );
    Ok(())
}
