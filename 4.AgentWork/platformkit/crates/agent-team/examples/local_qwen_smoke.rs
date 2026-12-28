//! 本地 Qwen4（Strata-T8）团队任务冒烟测试
//!
//! 复现 Team 页「执行任务」的真实调用链：
//!   `execute_team_task` → `ModelRouter` → `AgentWorker::execute` → `OpenAiEngine`
//!
//! 与桌面端的差别只有两点：这里用命令行代替 Tauri State；
//! 以及通过覆盖角色主模型 ID（默认 `glm5.2`）把路由指向本地端点。
//!
//! 用法（先启动 Strata-T8，18080 就绪）：
//!   cargo run -p agent-team --example local_qwen_smoke -- "用一句话解释 Rust 所有权"
//!
//! 环境变量：
//!   LOCAL_LLM_BASE_URL  默认 http://127.0.0.1:18080/v1
//!   LOCAL_LLM_MODEL     默认 qwen4-35b-a3b-ud-q4_k_xl
//!   LOCAL_LLM_MODEL_ID  默认 glm5.2（覆盖内置 solo 模板角色的主模型，触发故障转移前先命中本地）
//!   LOCAL_LLM_ROLE      默认 fullstack（solo 模板唯一角色）
//!   LOCAL_LLM_TEMPLATE  默认 solo（solo / fullstack / backend）

use std::time::Instant;

use agent_team::{builtin_templates, AgentWorker, ModelConfig, ModelRouter};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let prompt = std::env::args().nth(1).unwrap_or_else(|| {
        "用一句话解释 Rust 的所有权规则。".to_string()
    });
    let base_url = std::env::var("LOCAL_LLM_BASE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:18080/v1".to_string());
    let model_name = std::env::var("LOCAL_LLM_MODEL")
        .unwrap_or_else(|_| "qwen4-35b-a3b-ud-q4_k_xl".to_string());
    let template_name = std::env::var("LOCAL_LLM_TEMPLATE").unwrap_or_else(|_| "solo".to_string());
    let role_id = std::env::var("LOCAL_LLM_ROLE").unwrap_or_else(|_| "fullstack".to_string());

    let templates = builtin_templates();
    let template = templates
        .get(&template_name)
        .ok_or_else(|| format!("未知团队模板: {template_name}"))?;
    let role = template
        .team
        .get_role(&role_id)
        .ok_or_else(|| format!("模板 {template_name} 不含角色 {role_id}"))?
        .clone();

    // 用角色主模型 ID 注册本地端点：与桌面端 register_model 走同一条路，
    // 注册表命中后 AgentWorker 的 create_engine_for_role 会直接拿到本地 OpenAiEngine。
    let model_id = std::env::var("LOCAL_LLM_MODEL_ID").unwrap_or_else(|_| role.model.clone());
    let mut router = ModelRouter::new();
    let mut cfg = ModelConfig::openai(
        model_id.clone(),
        base_url.clone(),
        "local-strata",
        model_name.clone(),
    );
    cfg.timeout_secs = 180;
    cfg.max_tokens = 1024;
    cfg.temperature = 0.3;
    router.register(cfg);

    println!("团队模板: {template_name} / 角色: {} ({role_id})", role.name);
    println!("角色原主模型: {} → 本地点: {base_url} / {model_name}", role.model);

    let mut worker = AgentWorker::new(role, &router)?;
    println!("Worker 实际模型: {}", worker.current_model());
    println!("工作模式: {:?}", worker.work_mode());

    let t0 = Instant::now();
    let out = worker.execute(&prompt).await?;
    println!("耗时: {:.2}s", t0.elapsed().as_secs_f64());
    println!("--- 输出 ---\n{out}");

    Ok(())
}
