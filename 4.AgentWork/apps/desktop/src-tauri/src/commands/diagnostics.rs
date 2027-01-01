// 桌面端运行态诊断：把「exe 实际跑起来了、用的哪个构建版本、连的哪个模型、
// 工作目录在哪、执行预算是多少」落成一份机器可校验的快照。
//
// 写入位置：<app_local_data_dir>/desktop-startup.json
// 用途：① 一键打包/运行态验收脚本读取；② 用户报障时直接导出，避免口头描述版本。

use agent_team::UmIdentityView;
use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::AppError;

pub const STARTUP_MARKER_FILE: &str = "desktop-startup.json";

/// 进程启动时刻（用于 uptime 与区分多次启动）
fn started_at() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// 启动诊断文件绝对路径
pub fn startup_file_path(app: &AppHandle) -> Result<std::path::PathBuf, AppError> {
    let dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| AppError::Other(format!("获取应用数据目录失败: {e}")))?;
    Ok(dir.join(STARTUP_MARKER_FILE))
}

/// 运行态诊断快照（不含 api_key 等敏感字段）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeDiagnostics {
    pub app_name: String,
    pub version: String,
    pub build_time: Option<String>,
    pub window_title: String,
    pub started_at: String,
    pub pid: u32,
    pub app_local_data_dir: String,
    pub repo_path: Option<String>,
    pub startup_file: String,
    /// 当前 AI 配置（脱敏）
    pub ai: AiDiagnostics,
    /// 执行层预算与超时设置（无效文件时为 None）
    pub execution_settings: Option<agent_team::ExecutionSettings>,
    pub acp_session_count: usize,
    pub workspace_lease_owner: Option<String>,
    /// 前端构建产物是否随 exe 打包（dist/index.html 相对 exe 或开发目录）
    pub frontend_dist_found: bool,
    /// 从云集启动器继承的 UM 身份（脱敏；未登录为 None）
    pub um: Option<UmIdentityView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiDiagnostics {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub has_api_key: bool,
    pub enabled: bool,
}

fn collect_diagnostics(
    app: &AppHandle,
    version: &str,
    build_time: Option<&str>,
    window_title: &str,
    started: &str,
) -> RuntimeDiagnostics {
    let state: tauri::State<crate::AppState> = app.state();
    let app_local_data_dir = app
        .path()
        .app_local_data_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let startup_file = startup_file_path(app)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let repo_path = state.repo_path.lock().unwrap().clone();
    let repo_ref = repo_path
        .as_deref()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    let ai_config = state.ai_config.lock().unwrap().clone();
    let ai = AiDiagnostics {
        provider: format!("{:?}", ai_config.provider),
        model: ai_config.model.clone(),
        base_url: ai_config.base_url.clone(),
        has_api_key: ai_config
            .api_key
            .as_ref()
            .map(|k| !k.trim().is_empty())
            .unwrap_or(false),
        enabled: *state.ai_enabled.lock().unwrap(),
    };

    let execution_settings = agent_team::ExecutionSettings::load_or_default(&repo_ref);
    let acp_session_count = agent_team::AcpSessionStore::open(
        agent_team::AcpSessionStore::default_dir(&repo_ref),
    )
    .ok()
    .and_then(|store| store.list().ok())
    .map(|items| items.len())
    .unwrap_or(0);

    let workspace_lease_owner =
        agent_team::WorkspaceLeaseStore::open(agent_team::WorkspaceLeaseStore::default_path(
            &repo_ref,
        ))
        .ok()
        .and_then(|store| store.current().ok().flatten())
        .map(|lease| lease.owner);

    // 检查构建时内嵌的 frontendDist（src-tauri/../dist/index.html）是否存在
    let frontend_dist_found = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../dist/index.html")
        .exists();

    RuntimeDiagnostics {
        app_name: "云集智能体工作台".to_string(),
        version: version.to_string(),
        build_time: build_time.map(str::to_string),
        window_title: window_title.to_string(),
        started_at: started.to_string(),
        pid: std::process::id(),
        app_local_data_dir,
        repo_path: repo_path.map(|p| p.to_string_lossy().to_string()),
        startup_file,
        ai,
        execution_settings: Some(execution_settings),
        acp_session_count,
        workspace_lease_owner,
        frontend_dist_found,
        um: agent_team::UmCredentials::resolve(None).map(|c| c.redacted()),
    }
}

/// 应用启动时写诊断快照；失败仅告警，绝不阻断启动。
pub fn write_startup_marker(app: &AppHandle, version: &str, window_title: &str) {
    let started = started_at();
    let build_time = option_env!("VER_BUILD_TIME");
    let diag = collect_diagnostics(app, version, build_time, window_title, &started);
    let path = startup_file_path(app);
    match path {
        Ok(path) => {
            if let Some(parent) = path.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    tracing::warn!("创建诊断目录失败: {e}");
                    return;
                }
            }
            match serde_json::to_string_pretty(&diag) {
                Ok(json) => {
                    if let Err(e) = std::fs::write(&path, json) {
                        tracing::warn!("写入启动诊断文件失败: {e}");
                    } else {
                        tracing::info!("启动诊断已写入: {}", path.display());
                    }
                }
                Err(e) => tracing::warn!("序列化启动诊断失败: {e}"),
            }
        }
        Err(e) => tracing::warn!("获取诊断文件路径失败: {e}"),
    }
}

/// 读取当前运行态诊断（设置页展示 / 外部验收）
#[tauri::command]
pub async fn get_runtime_diagnostics(
    app: AppHandle,
) -> Result<RuntimeDiagnostics, AppError> {
    let version = env!("CARGO_PKG_VERSION").to_string();
    let build_time = option_env!("VER_BUILD_TIME").map(str::to_string);
    let mut diag = collect_diagnostics(
        &app,
        &version,
        build_time.as_deref(),
        "云集智能体工作台",
        &started_at(),
    );
    if let Some(window) = app.get_webview_window("main") {
        if let Ok(title) = window.title() {
            diag.window_title = title;
        }
    }
    // 与 get_launcher_um_identity 同源：过期时自动续期，避免诊断显示“已过期未续”
    diag.um = crate::commands::um::resolve_um_identity().await;
    Ok(diag)
}
