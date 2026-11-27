//! AW 大脑对外任务 API
//!
//! 作用：把 AW 桌面端已配置的 LLM 引擎（MF / OpenAI / Ollama / Mock）暴露成 HTTP 任务接口，
//! 让 TK 可以用自然语言派单，而不是只能走 mcp-bridge 的命令执行。
//!
//! 接口：
//!   GET  /health            → 引擎状态
//!   POST /api/tasks         → {prompt, system?} → {task_id, status:"queued"}
//!   GET  /api/tasks/{id}    → {status, result, error, ...}
//!
//! 配置来源（优先级从高到低）：
//!   1. 环境变量 AW_BRAIN_PROVIDER / AW_BRAIN_BASE_URL / AW_BRAIN_API_KEY / AW_BRAIN_MODEL
//!   2. AW 桌面端配置：%APPDATA%/ai.yunji.agentwork/settings.json 的 ai_config
//!   3. AW_BRAIN_MOCK=1 → Mock 引擎（仅用于联调）
//!
//! 安全：只监听 127.0.0.1；设置 AW_BRAIN_TOKEN 后要求 Bearer / X-Brain-Token。

use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use timeflow_ai::{create_engine, AiConfig, LlmEngine, LlmProvider, MockEngine};

#[derive(Clone)]
struct BrainState {
    engine: Option<Arc<dyn LlmEngine>>,
    engine_error: Option<String>,
    tasks: Arc<Mutex<HashMap<String, TaskRecord>>>,
    token: Option<String>,
    provider: String,
    model: String,
    started_at: i64,
}

#[derive(Clone, Serialize)]
struct TaskRecord {
    task_id: String,
    status: String,
    prompt: String,
    result: Option<String>,
    error: Option<String>,
    created_at: i64,
    finished_at: Option<i64>,
}

#[derive(Deserialize)]
struct CreateTask {
    prompt: String,
    #[serde(default)]
    system: Option<String>,
    #[serde(default)]
    metadata: Option<Value>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn settings_path() -> PathBuf {
    if let Ok(appdata) = env::var("APPDATA") {
        return PathBuf::from(appdata)
            .join("ai.yunji.agentwork")
            .join("settings.json");
    }
    PathBuf::from(env::var("HOME").unwrap_or_default())
        .join(".config")
        .join("ai.yunji.agentwork")
        .join("settings.json")
}

fn load_settings_config() -> Result<AiConfig, String> {
    let path = settings_path();
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("读取 {} 失败：{}", path.display(), e))?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("解析 settings.json 失败：{}", e))?;
    let cfg = value
        .get("ai_config")
        .ok_or_else(|| "settings.json 缺少 ai_config".to_string())?;
    serde_json::from_value(cfg.clone()).map_err(|e| format!("ai_config 反序列化失败：{}", e))
}

fn config_from_env() -> Option<AiConfig> {
    let provider = env::var("AW_BRAIN_PROVIDER").ok()?;
    let parsed: LlmProvider = provider.parse().ok()?;
    let mut cfg = AiConfig::default();
    cfg.provider = parsed;
    cfg.base_url = env::var("AW_BRAIN_BASE_URL").unwrap_or_else(|_| match parsed {
        LlmProvider::Mf => "https://mf.yunjii.cn/v1".to_string(),
        LlmProvider::OpenAi => "https://api.openai.com/v1".to_string(),
        LlmProvider::Ollama => "http://localhost:11434".to_string(),
        LlmProvider::Mock => "mock://localhost".to_string(),
    });
    cfg.api_key = env::var("AW_BRAIN_API_KEY").ok();
    cfg.model = env::var("AW_BRAIN_MODEL").unwrap_or_else(|_| match parsed {
        LlmProvider::Mf => "deepseek-coder".to_string(),
        LlmProvider::OpenAi => "gpt-4o-mini".to_string(),
        LlmProvider::Ollama => "qwen2.5-coder:7b".to_string(),
        LlmProvider::Mock => "mock-model".to_string(),
    });
    Some(cfg)
}

fn build_engine() -> (Option<Arc<dyn LlmEngine>>, Option<String>, String, String) {
    if env::var("AW_BRAIN_MOCK").ok().as_deref() == Some("1") {
        return (
            Some(Arc::new(MockEngine::new("aw-brain-mock")) as Arc<dyn LlmEngine>),
            None,
            "mock".to_string(),
            "mock-model".to_string(),
        );
    }
    let cfg = config_from_env().or_else(|| load_settings_config().ok());
    match cfg {
        None => (
            None,
            Some(format!(
                "未找到 AI 配置：请设置 AW_BRAIN_PROVIDER，或先启动 AW 桌面端保存配置（{}）",
                settings_path().display()
            )),
            "none".to_string(),
            "".to_string(),
        ),
        Some(cfg) => {
            let provider = cfg.provider.to_string();
            let model = cfg.model.clone();
            match create_engine(cfg) {
                Ok(engine) => (Some(Arc::from(engine)), None, provider, model),
                Err(e) => (None, Some(format!("创建 LLM 引擎失败：{}", e)), provider, model),
            }
        }
    }
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    if let Some(v) = headers.get("x-brain-token").and_then(|v| v.to_str().ok()) {
        return v == token;
    }
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == format!("Bearer {}", token))
        .unwrap_or(false)
}

async fn health(State(st): State<BrainState>) -> impl IntoResponse {
    Json(json!({
        "status": if st.engine.is_some() { "ok" } else { "degraded" },
        "provider": st.provider,
        "model": st.model,
        "engine_ready": st.engine.is_some(),
        "engine_error": st.engine_error,
        "tasks": st.tasks.lock().map(|m| m.len()).unwrap_or(0),
        "started_at": st.started_at,
    }))
}

async fn create_task(
    State(st): State<BrainState>,
    headers: HeaderMap,
    Json(req): Json<CreateTask>,
) -> impl IntoResponse {
    if let Some(tok) = &st.token {
        if !authorized(&headers, tok) {
            return (StatusCode::UNAUTHORIZED,
                    Json(json!({"error": "unauthorized"}))).into_response();
        }
    }
    if req.prompt.trim().is_empty() {
        return (StatusCode::BAD_REQUEST,
                Json(json!({"error": "prompt 不能为空"}))).into_response();
    }

    let task_id = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
    let record = TaskRecord {
        task_id: task_id.clone(),
        status: "queued".to_string(),
        prompt: req.prompt.clone(),
        result: None,
        error: None,
        created_at: now_ms(),
        finished_at: None,
    };
    if let Ok(mut m) = st.tasks.lock() {
        m.insert(task_id.clone(), record);
    }

    let engine = st.engine.clone();
    let tasks = st.tasks.clone();
    let system = req.system.unwrap_or_else(|| {
        "你是 AW（AgentWork）的任务执行端。请给出可执行、可验收的结果；缺少信息时明确说明缺什么。"
            .to_string()
    });
    let prompt = req.prompt.clone();
    let meta = req.metadata.clone();
    let id_for_task = task_id.clone();

    tokio::spawn(async move {
        if let Ok(mut m) = tasks.lock() {
            if let Some(t) = m.get_mut(&id_for_task) {
                t.status = "running".to_string();
            }
        }
        let (status, result, error) = match engine {
            Some(engine) => match engine.complete(&system, &prompt).await {
                Ok(text) => ("done", Some(text), None),
                Err(e) => ("failed", None, Some(e.to_string())),
            },
            None => ("failed", None, Some("LLM 引擎未就绪".to_string())),
        };
        if let Ok(mut m) = tasks.lock() {
            if let Some(t) = m.get_mut(&id_for_task) {
                t.status = status.to_string();
                t.result = result;
                t.error = error;
                t.finished_at = Some(now_ms());
            }
        }
        if let Some(meta) = meta {
            tracing::info!(task_id = %id_for_task, metadata = %meta, "任务完成");
        }
    });

    (StatusCode::ACCEPTED,
     Json(json!({"task_id": task_id, "status": "queued"}))).into_response()
}

async fn get_task(State(st): State<BrainState>, axum::extract::Path(id): axum::extract::Path<String>)
    -> impl IntoResponse
{
    match st.tasks.lock().ok().and_then(|m| m.get(&id).cloned()) {
        Some(t) => (StatusCode::OK, Json(json!(t))).into_response(),
        None => (StatusCode::NOT_FOUND,
                 Json(json!({"error": "task not found"}))).into_response(),
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "aw_brain_api=info".into()),
        )
        .init();

    let (engine, engine_error, provider, model) = build_engine();
    if let Some(err) = &engine_error {
        tracing::warn!("{}", err);
    }
    let state = BrainState {
        engine,
        engine_error,
        tasks: Arc::new(Mutex::new(HashMap::new())),
        token: env::var("AW_BRAIN_TOKEN").ok().filter(|s| !s.trim().is_empty()),
        provider,
        model,
        started_at: now_ms(),
    };

    let port: u16 = env::var("AW_BRAIN_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(17871);

    let app = Router::new()
        .route("/health", get(health))
        .route("/api/tasks", post(create_task))
        .route("/api/tasks/:id", get(get_task))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap_or_else(|e| panic!("监听 127.0.0.1:{} 失败：{}", port, e));
    tracing::info!("AW brain API 已启动：http://127.0.0.1:{}", port);
    axum::serve(listener, app).await.expect("brain api 退出");
}
