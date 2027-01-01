// AgentWork 桌面端 - Tauri 库
// 所有 Tauri command 和后端逻辑放这里

use serde::Serialize;
use tauri::Manager;

mod commands;
mod config_store;

/// 应用初始化错误
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("TimeFlow 错误: {0}")]
    Timeflow(#[from] timeflow_core::Error),
    #[error("Git 兼容层错误: {0}")]
    Git(#[from] aw_git::GitError),
    #[error("AI 错误: {0}")]
    Ai(#[from] timeflow_ai::AiError),
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("序列化错误: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

// 让 AppError 可序列化传给前端
impl Serialize for AppError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.to_string().as_ref())
    }
}

pub type AppResult<T> = Result<T, AppError>;

/// 应用全局状态
pub struct AppState {
    /// TimeFlow 引擎实例
    pub timeflow: std::sync::Mutex<Option<std::sync::Arc<timeflow_core::TimeFlow>>>,
    /// 文件监控器
    pub watcher: std::sync::Mutex<Option<timeflow_core::Watcher>>,
    /// Git 兼容层适配器（Box<dyn> 因为 trait object）
    pub git_adapter: std::sync::Mutex<Option<Box<dyn aw_git::GitAdapter>>>,
    /// 当前仓库路径（用于 GitModeManager）
    pub repo_path: std::sync::Mutex<Option<std::path::PathBuf>>,
    /// AI 引擎（可选，未配置时为 None）
    pub ai_engine: std::sync::Mutex<Option<Box<dyn timeflow_ai::LlmEngine>>>,
    /// AI 配置
    pub ai_config: std::sync::Mutex<timeflow_ai::AiConfig>,
    /// 是否启用 AI 自动生成 commit msg
    pub ai_enabled: std::sync::Mutex<bool>,
    /// 团队协作状态（W7 M3.1）
    pub team: commands::team::TeamState,
    /// UM 登录会话状态
    pub um_login_session: tokio::sync::Mutex<commands::auth::UmLoginSession>,
}

impl Default for AppState {
    fn default() -> Self {
        // 读取 LLM Gateway 环境变量（M4.0 D7）
        // 若设置 LLM_GATEWAY_URL，则默认 ai_config 走 Gateway 反代
        let gateway_url = std::env::var("LLM_GATEWAY_URL").ok().filter(|s| !s.is_empty());
        let gateway_token = std::env::var("LLM_GATEWAY_TOKEN").ok().filter(|s| !s.is_empty());

        let ai_config = if let Some(url) = gateway_url.as_deref() {
            tracing::info!(
                "LLM Gateway 已配置（LLM_GATEWAY_URL={}），默认 AI 配置走 Gateway",
                url
            );
            timeflow_ai::AiConfig {
                provider: timeflow_ai::LlmProvider::OpenAi,
                base_url: url.trim_end_matches('/').to_string(),
                api_key: gateway_token.clone(),
                model: "glm5.2".to_string(), // 默认走智谱 GLM（Gateway 反代）
                ..Default::default()
            }
        } else {
            timeflow_ai::AiConfig::default()
        };

        Self {
            timeflow: std::sync::Mutex::new(None),
            watcher: std::sync::Mutex::new(None),
            git_adapter: std::sync::Mutex::new(None),
            repo_path: std::sync::Mutex::new(None),
            ai_engine: std::sync::Mutex::new(None),
            ai_config: std::sync::Mutex::new(ai_config),
            ai_enabled: std::sync::Mutex::new(false),
            team: commands::team::TeamState::default(),
            um_login_session: tokio::sync::Mutex::new(commands::auth::UmLoginSession::default()),
        }
    }
}

/// 启动 Tauri 应用
pub fn run() {
    // 初始化日志
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,aw_desktop=debug")),
        )
        .with_target(true)
        .init();

    tracing::info!("AgentWork 桌面端启动中...");

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_store::Builder::default().build())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            // 系统命令
            commands::system::get_app_info,
            commands::system::get_system_info,
            commands::system::get_default_repo_path,
            commands::system::open_folder,
            commands::system::export_logs,
            // TimeFlow 命令
            commands::timeflow::init_repository,
            commands::timeflow::list_snapshots,
            commands::timeflow::get_snapshot_detail,
            commands::timeflow::create_snapshot,
            commands::timeflow::rollback_snapshot,
            commands::timeflow::diff_snapshots,
            commands::timeflow::list_branches,
            commands::timeflow::current_branch,
            commands::timeflow::create_branch,
            commands::timeflow::switch_branch,
            commands::timeflow::delete_branch,
            // 文件监控命令
            commands::timeflow::start_watcher,
            commands::timeflow::stop_watcher,
            commands::timeflow::watcher_status,
            // Git 兼容层命令（W4 M1.4）
            commands::git::get_git_mode,
            commands::git::set_git_mode,
            commands::git::get_git_status,
            commands::git::git_push,
            commands::git::init_git_repo,
            // AI 命令（W5 M2.1）
            commands::ai::get_ai_config,
            commands::ai::set_ai_config,
            commands::ai::set_ai_enabled,
            commands::ai::generate_commit_msg,
            // AI 命令（W6 M2.2）
            commands::ai::semantic_search,
            commands::ai::detect_candidates,
            commands::ai::classify_snapshot,
            // 团队管理命令（W7 M3.1）
            commands::team::list_team_templates,
            commands::team::load_team_template,
            commands::team::get_team_config,
            commands::team::list_models,
            commands::team::register_model,
            commands::team::test_model_connection,
            commands::team::get_team_status,
            commands::team::execute_team_task,
            // 工作流管理命令（W9 M3.3 D4）
            commands::team::plan_workflow,
            commands::team::execute_workflow_step,
            commands::team::get_current_workflow,
            commands::team::step_workflow,
            commands::team::report_task_completed,
            commands::team::report_task_merged,
            commands::team::report_task_verify_failed,
            commands::team::report_task_failed,
            commands::team::reset_workflow,
            // M6.2 进化仪表盘 + 无代码工具构建器
            commands::team::get_evolution_stats,
            commands::team::preview_tool_prompt,
            commands::team::execute_tool_preview,
            // M6.2 记忆管理 + 进化包
            commands::team::list_memories,
            commands::team::delete_memory,
            commands::team::add_memory,
            commands::team::get_evolution_report,
            commands::team::export_evolution_pack,
            commands::team::import_evolution_pack,
            // M6.2 真实数据源工具执行
            commands::team::execute_tool_full,
            // 流式输出命令（M4.0 D3）
            commands::team::stream_agent_thinking,
            commands::team::cancel_agent_stream,
            commands::team::set_tool_approval,
            commands::team::approve_tool_call,
            commands::team::get_approval_policy,
            commands::team::add_approval_rule,
            commands::team::remove_approval_rule,
            commands::team::clear_approval_rules,
            commands::team::capture_workspace_baseline,
            commands::team::get_workspace_diff,
            commands::team::list_acp_sessions,
            commands::team::get_acp_session_history,
            commands::team::delete_acp_session,
            commands::team::get_workspace_lease,
            commands::team::release_workspace_lease,
            commands::team::import_acp_session_to_desktop,
            commands::team::list_desktop_sessions,
            commands::team::load_desktop_session,
            commands::team::export_chat_to_acp,
            commands::team::export_desktop_session_to_acp,
            commands::team::save_workspace_checkpoint,
            commands::team::list_workspace_checkpoints,
            commands::team::delete_workspace_checkpoint,
            commands::team::preview_file_merge,
            commands::team::apply_file_merge,
            commands::team::rollback_file_merge,
            commands::team::get_execution_settings,
            commands::team::set_execution_settings,
            commands::team::agent_chat,
            commands::team::execute_project_task,
            commands::team::stream_task_progress,
            commands::team::list_multi_entries,
            commands::team::register_multi_entry,
            commands::team::unregister_multi_entry,
            // 版本更新命令
            commands::updater::check_for_updates,
            commands::updater::download_version,
            commands::updater::switch_version,
            commands::updater::open_ver_dir,
            // UM 统一身份认证命令
            commands::auth::start_um_login,
            commands::auth::get_um_user_info,
            commands::auth::cancel_um_login,
            commands::auth::logout_um,
            // 运行态诊断
            commands::diagnostics::get_runtime_diagnostics,
            // UM 凭据（来自云集启动器 SSO 会话）
            commands::um::get_launcher_um_identity,
        ])
        .setup(|app| {
            tracing::info!("AgentWork 桌面端启动完成");

            // 设置窗口标题：软件名 + 版本号（日期时间）
            // 开发模式：以启动时间为准；EXE 模式：以封装时间为准（通过 VER_BUILD_TIME 注入）
            let version = option_env!("VER_BUILD_TIME")
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    chrono::Local::now().format("%Y.%m.%d.%H%M").to_string()
                });
            let title = format!("云集智能体工作台 v{}", version);
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_title(&title);
            }
            tracing::info!("窗口标题已设置: {}", title);

            // 从持久化存储加载配置
            let handle = app.handle();
            load_persisted_config(handle);

            // 写运行态诊断快照（供打包验收 / 报障导出）
            commands::diagnostics::write_startup_marker(handle, &version, &title);

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("运行 Tauri 应用时出错");
}

/// 从持久化存储加载配置到 AppState
fn load_persisted_config(app: &tauri::AppHandle) {
    // 加载 AI 配置
    if let Some(ai_config) = config_store::load::<timeflow_ai::AiConfig>(app, config_store::keys::AI_CONFIG) {
        tracing::info!("已加载持久化 AI 配置: provider={}", ai_config.provider);

        // 用加载的配置重建 AI 引擎
        if let Ok(engine) = timeflow_ai::create_engine(ai_config.clone()) {
            let state: tauri::State<AppState> = app.state();
            *state.ai_config.lock().unwrap() = ai_config;
            *state.ai_engine.lock().unwrap() = Some(engine);
        }
    }

    // 加载 AI 启用状态
    if let Some(enabled) = config_store::load::<bool>(app, config_store::keys::AI_ENABLED) {
        let state: tauri::State<AppState> = app.state();
        *state.ai_enabled.lock().unwrap() = enabled;
        tracing::info!("已加载 AI 启用状态: {}", enabled);
    }

    // 加载仓库路径，如果没有则自动初始化默认仓库
    let repo_path = config_store::load::<String>(app, config_store::keys::REPO_PATH);
    let repo_path = match repo_path {
        Some(p) if std::path::Path::new(&p).exists() => {
            // 持久化路径有效，重建 TimeFlow 引擎实例
            match timeflow_core::TimeFlow::new(&p) {
                Ok(tf) => {
                    let state: tauri::State<AppState> = app.state();
                    *state.timeflow.lock().unwrap() = Some(std::sync::Arc::new(tf));
                    *state.repo_path.lock().unwrap() = Some(std::path::PathBuf::from(&p));
                    tracing::info!("已加载仓库: {}", p);
                    Some(p)
                }
                Err(e) => {
                    tracing::warn!("加载仓库失败，将尝试默认路径: {}", e);
                    // 走默认路径分支
                    let default_path = match app.path().app_local_data_dir() {
                        Ok(dir) => dir.join("data").join("workspace"),
                        Err(e) => {
                            tracing::warn!("获取应用目录失败: {}", e);
                            return;
                        }
                    };
                    let _ = std::fs::create_dir_all(&default_path);
                    let path_str = default_path.to_string_lossy().to_string();
                    match timeflow_core::TimeFlow::new(&default_path) {
                        Ok(tf) => {
                            let state: tauri::State<AppState> = app.state();
                            *state.timeflow.lock().unwrap() = Some(std::sync::Arc::new(tf));
                            *state.repo_path.lock().unwrap() = Some(default_path.clone());
                            config_store::save(app, config_store::keys::REPO_PATH, &path_str);
                            Some(path_str)
                        }
                        Err(e) => {
                            tracing::warn!("默认仓库初始化失败: {}", e);
                            None
                        }
                    }
                }
            }
        }
        _ => {
            // 没有持久化路径或路径不存在，自动初始化默认仓库
            let default_path = match app.path().app_local_data_dir() {
                Ok(dir) => dir.join("data").join("workspace"),
                Err(e) => {
                    tracing::warn!("获取应用目录失败，跳过默认仓库初始化: {}", e);
                    return;
                }
            };

            // 创建目录（如果不存在）
            if let Err(e) = std::fs::create_dir_all(&default_path) {
                tracing::warn!("创建默认仓库目录失败: {}", e);
                return;
            }

            let path_str = default_path.to_string_lossy().to_string();
            tracing::info!("自动初始化默认仓库: {}", path_str);

            // 初始化 TimeFlow 仓库
            match timeflow_core::TimeFlow::new(&default_path) {
                Ok(tf) => {
                    let state: tauri::State<AppState> = app.state();
                    *state.timeflow.lock().unwrap() = Some(std::sync::Arc::new(tf));
                    *state.repo_path.lock().unwrap() = Some(default_path.clone());

                    // 持久化默认路径
                    config_store::save(app, config_store::keys::REPO_PATH, &path_str);
                    Some(path_str)
                }
                Err(e) => {
                    tracing::warn!("默认仓库初始化失败: {}", e);
                    None
                }
            }
        }
    };

    if let Some(path) = repo_path {
        tracing::info!("已加载仓库路径: {}", path);
    }
}
