// 团队管理命令（W7 M3.1 D5 + W9 M3.3 D4）
// - 列出内置团队模板
// - 加载/保存团队配置
// - 列出已注册模型
// - 获取 Worker 池状态
// - 工作流管理（W9 M3.3 D4）：plan / step / 报告事件

use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use tauri::Emitter;

use crate::AppResult;
use agent_team::{
    builtin_router, builtin_templates, DagExecutionOptions, DagScheduler, ModelConfig,
    ModelRouter, ScheduleAction, ScheduleEvent, Task, TaskDag, TaskExecutionRecord, TaskState,
    TeamTemplate, MultiEntryRegistry, MultiEntry,
};

/// 团队模板信息（前端展示用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamTemplateInfo {
    /// 模板名（如 "fullstack"）
    pub name: String,
    /// 团队名称
    pub team_name: String,
    /// 团队描述
    pub description: String,
    /// 角色数量
    pub role_count: usize,
    /// 角色 ID 列表
    pub role_ids: Vec<String>,
}

/// 角色信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub model: String,
    pub model_fallback: Vec<String>,
    pub skills: Vec<String>,
    pub permissions: Vec<String>,
}

/// 模型信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    pub base_url: String,
    pub model_name: String,
    pub has_api_key: bool,
}

/// Worker 状态信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub role_id: String,
    pub role_name: String,
    pub state: String,
    pub current_model: String,
    pub tasks_completed: u32,
    pub tasks_failed: u32,
    pub last_error: Option<String>,
}

/// 全局团队状态（存于 AppState）
pub struct TeamState {
    /// 当前团队模板
    pub template: Mutex<Option<TeamTemplate>>,
    /// 模型路由器
    pub router: Mutex<ModelRouter>,
    // 注：WorkerPool 持有对 router 的引用，无法直接存 Mutex<WorkerPool>
    // 所以这里只存配置，执行时临时创建 WorkerPool
    /// 当前工作流（W9 M3.3 D4）
    pub workflow: Mutex<WorkflowState>,
    /// 长期记忆库（M6.2）
    pub memory_store: Mutex<agent_team::MemoryStore>,
    /// 技能注册表（M6.2）
    pub skill_registry: Mutex<agent_team::SkillRegistry>,
    /// 多入口注册表（M6.4 W16）
    pub multi_entry: Mutex<MultiEntryRegistry>,
    /// 进行中的 AgentLoop 中断令牌（key = 前端会话/run ID）
    pub agent_cancels: Mutex<std::collections::HashMap<String, agent_team::CancelToken>>,
    /// 待用户审批的工具调用（approval_id → oneshot 决策发送者）
    pub approvals: std::sync::Arc<
        Mutex<
            std::collections::HashMap<
                String,
                tokio::sync::oneshot::Sender<agent_team::ApprovalDecision>,
            >,
        >,
    >,
    /// 是否开启工具审批（默认关闭，避免无交互时挂起）
    pub approval_enabled: std::sync::atomic::AtomicBool,
    /// 待决策的审批请求（approval_id → 请求详情，用于生成持久化规则）
    pub pending_approval_requests: std::sync::Arc<
        Mutex<std::collections::HashMap<String, agent_team::ApprovalRequest>>,
    >,
    /// diff 回放的基线快照（执行前自动采集）
    pub snapshot_baseline: Mutex<Option<agent_team::WorkspaceSnapshot>>,
}

impl Default for TeamState {
    fn default() -> Self {
        Self {
            template: Mutex::new(None),
            router: Mutex::new(builtin_router()),
            workflow: Mutex::new(WorkflowState::default()),
            memory_store: Mutex::new(agent_team::MemoryStore::new()),
            skill_registry: Mutex::new(agent_team::SkillRegistry::default()),
            multi_entry: Mutex::new(MultiEntryRegistry::new()),
            agent_cancels: Mutex::new(std::collections::HashMap::new()),
            approvals: std::sync::Arc::new(Mutex::new(std::collections::HashMap::new())),
            approval_enabled: std::sync::atomic::AtomicBool::new(false),
            pending_approval_requests: std::sync::Arc::new(Mutex::new(
                std::collections::HashMap::new(),
            )),
            snapshot_baseline: Mutex::new(None),
        }
    }
}

/// 桌面端工具审批桥：AgentLoop 发 `approval_required` 事件后，等待前端回传决策
struct DesktopApprover {
    approvals: std::sync::Arc<
        Mutex<
            std::collections::HashMap<
                String,
                tokio::sync::oneshot::Sender<agent_team::ApprovalDecision>,
            >,
        >,
    >,
    receivers: Mutex<
        std::collections::HashMap<
            String,
            tokio::sync::oneshot::Receiver<agent_team::ApprovalDecision>,
        >,
    >,
    /// 与 TeamState 共享的待决策请求详情
    pending: std::sync::Arc<
        Mutex<std::collections::HashMap<String, agent_team::ApprovalRequest>>,
    >,
}

impl agent_team::ToolApprover for DesktopApprover {
    fn prepare(&self, request: &agent_team::ApprovalRequest) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.approvals
            .lock()
            .unwrap()
            .insert(request.approval_id.clone(), tx);
        self.receivers
            .lock()
            .unwrap()
            .insert(request.approval_id.clone(), rx);
        self.pending
            .lock()
            .unwrap()
            .insert(request.approval_id.clone(), request.clone());
    }

    fn approve<'life0, 'async_trait>(
        &'life0 self,
        request: agent_team::ApprovalRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = agent_team::Result<agent_team::ApprovalDecision>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let rx = self.receivers.lock().unwrap().remove(&request.approval_id);
            // 前端未响应 / channel 关闭时默认拒绝，避免危险写操作静默放行
            match rx {
                Some(r) => Ok(r.await.unwrap_or(agent_team::ApprovalDecision::Deny)),
                None => Ok(agent_team::ApprovalDecision::Deny),
            }
        })
    }
}

/// 列出内置团队模板
#[tauri::command]
pub async fn list_team_templates() -> AppResult<Vec<TeamTemplateInfo>> {
    let templates = builtin_templates();
    let mut out = Vec::with_capacity(templates.len());
    for (name, template) in templates {
        out.push(TeamTemplateInfo {
            name,
            team_name: template.team.name.clone(),
            description: template.team.description.clone(),
            role_count: template.team.roles.len(),
            role_ids: template.team.role_ids(),
        });
    }
    Ok(out)
}

/// 加载团队模板（按名称）
#[tauri::command]
pub async fn load_team_template(
    name: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<String> {
    let templates = builtin_templates();
    let template = templates
        .get(&name)
        .ok_or_else(|| crate::AppError::Other(format!("未知团队模板: {name}")))?
        .clone();

    let info = format!(
        "已加载团队 '{}'（{} 个角色）",
        template.team.name,
        template.team.roles.len()
    );

    *state.team.template.lock().unwrap() = Some(template);
    tracing::info!("团队模板已加载: {}", name);
    Ok(info)
}

/// 获取当前团队配置
#[tauri::command]
pub async fn get_team_config(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<Vec<RoleInfo>> {
    let template = state.team.template.lock().unwrap();
    match template.as_ref() {
        Some(t) => {
            let roles: Vec<RoleInfo> = t
                .team
                .roles
                .iter()
                .map(|r| RoleInfo {
                    id: r.id.clone(),
                    name: r.name.clone(),
                    description: r.description.clone(),
                    model: r.model.clone(),
                    model_fallback: r.model_fallback.clone(),
                    skills: r.skills.clone(),
                    permissions: r.permissions.clone(),
                })
                .collect();
            Ok(roles)
        }
        None => Ok(vec![]),
    }
}

/// 列出已注册模型
#[tauri::command]
pub async fn list_models(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<Vec<ModelInfo>> {
    let router = state.team.router.lock().unwrap();
    let mut out = Vec::new();
    for id in router.list_models() {
        if let Some(config) = router.get(&id) {
            out.push(ModelInfo {
                id: config.id.clone(),
                provider: format!("{:?}", config.provider).to_lowercase(),
                base_url: config.base_url.clone(),
                model_name: config.model_name.clone(),
                has_api_key: config.api_key.is_some() && !config.api_key.as_ref().unwrap().is_empty(),
            });
        }
    }
    Ok(out)
}

/// 注册自定义模型
#[tauri::command]
pub async fn register_model(
    id: String,
    provider: String,
    base_url: String,
    api_key: Option<String>,
    model_name: String,
    state: tauri::State<'_, crate::AppState>,
    app: tauri::AppHandle,
) -> AppResult<String> {
    let provider_parsed: timeflow_ai::LlmProvider = provider
        .parse()
        .map_err(|e: timeflow_ai::AiError| crate::AppError::Other(e.to_string()))?;

    let config = ModelConfig {
        id: id.clone(),
        provider: provider_parsed,
        base_url,
        api_key: api_key.filter(|k| !k.is_empty()),
        model_name,
        timeout_secs: 60,
        max_tokens: 4096,
        temperature: 0.3,
        routing_hint: timeflow_ai::RoutingHint::Chat,
    };

    let mut router = state.team.router.lock().unwrap();
    router.register(config);
    tracing::info!("模型已注册: {}", id);

    // 持久化：保存当前所有模型列表
    let models: Vec<ModelConfig> = router.list_models().into_iter().map(|mid| {
        router.get(&mid).cloned().unwrap()
    }).collect();
    crate::config_store::save(&app, "custom_models", &models);

    Ok(format!("模型 {id} 已注册"))
}

/// 测试模型连接
///
/// 向 `{base_url}/models` 发送 GET 请求，检查模型服务是否可达。
/// 返回成功/失败消息。
#[tauri::command]
pub async fn test_model_connection(
    id: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<String> {
    // 将 router 访问放入块作用域，确保 MutexGuard 在 await 前释放（Send 约束）
    let (base_url, api_key) = {
        let router = state.team.router.lock().unwrap();
        let config = router
            .get(&id)
            .ok_or_else(|| crate::AppError::Other(format!("模型 {} 未注册", id)))?;
        (
            config.base_url.trim_end_matches('/').to_string(),
            config.api_key.clone(),
        )
    };

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| crate::AppError::Other(format!("HTTP 客户端创建失败: {}", e)))?;

    let mut req = client.get(format!("{}/models", base_url));
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }

    match req.send().await {
        Ok(resp) => {
            if resp.status().is_success() {
                Ok(format!("模型 {} 连接成功", id))
            } else {
                let status = resp.status();
                Err(crate::AppError::Other(format!(
                    "模型 {} 返回 HTTP {}",
                    id, status
                )))
            }
        }
        Err(e) => Err(crate::AppError::Other(format!(
            "模型 {} 连接失败: {}",
            id, e
        ))),
    }
}

/// 获取 Worker 池状态
///
/// 注：由于 WorkerPool 生命周期问题，这里只返回模板中定义的角色信息
/// 实际运行状态需在任务执行后查询
#[tauri::command]
pub async fn get_team_status(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<Vec<WorkerInfo>> {
    let template = state.team.template.lock().unwrap();
    match template.as_ref() {
        Some(t) => {
            let workers: Vec<WorkerInfo> = t
                .team
                .roles
                .iter()
                .map(|r| WorkerInfo {
                    role_id: r.id.clone(),
                    role_name: r.name.clone(),
                    state: "idle".to_string(),
                    current_model: r.model.clone(),
                    tasks_completed: 0,
                    tasks_failed: 0,
                    last_error: None,
                })
                .collect();
            Ok(workers)
        }
        None => Ok(vec![]),
    }
}

/// 执行团队任务（单角色，测试用）
///
/// W8 M3.2 将实现完整的 DAG 调度
/// M6.2：新增 work_mode 参数，支持用户选择工作模式并注入 prompt
#[tauri::command]
pub async fn execute_team_task(
    role_id: String,
    task: String,
    work_mode: Option<String>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<String> {
    let template = state
        .team
        .template
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| crate::AppError::Other("未加载团队模板".to_string()))?;

    let role = template
        .team
        .get_role(&role_id)
        .ok_or_else(|| crate::AppError::Other(format!("角色 {role_id} 不存在")))?
        .clone();

    // 先 clone router 释放 guard，避免 MutexGuard 跨 await（Send 问题）
    let router = state.team.router.lock().unwrap().clone();
    let mut worker = agent_team::AgentWorker::new(role, &router)
        .map_err(|e| crate::AppError::Other(e.to_string()))?;

    // M6.2：应用工作模式
    let mode = work_mode
        .as_deref()
        .map(agent_team::WorkMode::from_str_lossy)
        .unwrap_or_default();
    worker.set_work_mode(mode);
    tracing::info!("执行任务使用工作模式: {:?}", mode);

    let result = worker
        .execute(&task)
        .await
        .map_err(|e| crate::AppError::Other(e.to_string()))?;

    Ok(result)
}

// ===== 工作流管理（W9 M3.3 D4）=====

/// 工作流状态（内存中维护，MVP 不持久化）
#[derive(Default)]
pub struct WorkflowState {
    /// 当前 DAG
    pub dag: Option<TaskDag>,
    /// 调度器
    pub scheduler: Option<DagScheduler>,
    /// 工作流 ID
    pub workflow_id: Option<String>,
    /// 原始需求
    pub requirement: Option<String>,
    /// 调度动作日志（最近 N 条）
    pub action_log: Vec<ActionLogEntry>,
    /// 任务真实执行回执
    pub execution_records: Vec<TaskExecutionRecord>,
}

/// 调度动作日志条目
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionLogEntry {
    /// 时间戳（ISO 8601）
    pub timestamp: String,
    /// 动作类型
    pub action_type: String,
    /// 任务 ID
    pub task_id: String,
    /// 描述
    pub description: String,
}

/// 任务状态信息（前端展示用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStateInfo {
    /// 任务 ID
    pub task_id: String,
    /// 状态类型（Pending / Running / Verifying / Merged / Failed / Rejected）
    pub state_type: String,
    /// 状态详情（人类可读）
    pub state_detail: String,
    /// 分支（Running / Verifying 状态有）
    pub branch: Option<String>,
    /// Agent 角色（Running 状态有）
    pub agent: Option<String>,
    /// 错误信息（Failed 状态有）
    pub error: Option<String>,
    /// 重试次数（Failed 状态有）
    pub retry_count: u32,
    /// 快照 ID（Merged 状态有）
    pub snapshot_id: Option<String>,
}

/// 任务信息（前端展示用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskInfo {
    /// 任务 ID
    pub id: String,
    /// 任务标题
    pub title: String,
    /// 分配给哪个角色
    pub assignee: String,
    /// 依赖的任务 ID 列表
    pub dependencies: Vec<String>,
    /// 预估工作量
    pub estimated_effort: String,
    /// 验收标准
    pub acceptance_criteria: String,
    /// 任务描述
    pub description: String,
    /// 当前状态
    pub state: TaskStateInfo,
}

/// 工作流概览（前端展示用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowOverview {
    /// 工作流 ID
    pub workflow_id: Option<String>,
    /// 原始需求
    pub requirement: Option<String>,
    /// 任务列表（含状态）
    pub tasks: Vec<TaskInfo>,
    /// 已完成任务数
    pub completed_count: usize,
    /// 总任务数
    pub total_count: usize,
    /// 进度百分比（0-100）
    pub progress_percent: u32,
    /// 是否已完成（所有任务终态）
    pub is_finished: bool,
    /// 调度动作日志
    pub action_log: Vec<ActionLogEntry>,
    /// 任务真实执行回执
    pub execution_records: Vec<TaskExecutionRecord>,
}

/// 调度动作信息（前端展示用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleActionInfo {
    /// 动作类型（AssignTask / RetryTask / RejectTask）
    pub action_type: String,
    /// 任务 ID
    pub task_id: String,
    /// 分支
    pub branch: Option<String>,
    /// 分配给的角色
    pub assignee: Option<String>,
    /// 错误信息（RetryTask 有）
    pub errors: Vec<String>,
    /// 拒绝原因（RejectTask 有）
    pub reason: Option<String>,
    /// 任务标题
    pub task_title: String,
}

/// 将 ScheduleAction 转换为前端可读结构
fn action_to_info(action: &ScheduleAction) -> ScheduleActionInfo {
    match action {
        ScheduleAction::AssignTask {
            task,
            branch,
            assignee,
        } => ScheduleActionInfo {
            action_type: "AssignTask".to_string(),
            task_id: task.id.clone(),
            branch: Some(branch.clone()),
            assignee: Some(assignee.clone()),
            errors: vec![],
            reason: None,
            task_title: task.title.clone(),
        },
        ScheduleAction::RetryTask {
            task_id,
            branch,
            errors,
        } => ScheduleActionInfo {
            action_type: "RetryTask".to_string(),
            task_id: task_id.clone(),
            branch: Some(branch.clone()),
            assignee: None,
            errors: errors.clone(),
            reason: None,
            task_title: String::new(),
        },
        ScheduleAction::RejectTask { task_id, reason } => ScheduleActionInfo {
            action_type: "RejectTask".to_string(),
            task_id: task_id.clone(),
            branch: None,
            assignee: None,
            errors: vec![],
            reason: Some(reason.clone()),
            task_title: String::new(),
        },
    }
}

/// 将 TaskState 转换为前端可读结构
fn state_to_info(task_id: &str, state: &TaskState) -> TaskStateInfo {
    match state {
        TaskState::Pending => TaskStateInfo {
            task_id: task_id.to_string(),
            state_type: "Pending".to_string(),
            state_detail: "待执行".to_string(),
            branch: None,
            agent: None,
            error: None,
            retry_count: 0,
            snapshot_id: None,
        },
        TaskState::Running {
            agent,
            branch,
            started_at,
        } => TaskStateInfo {
            task_id: task_id.to_string(),
            state_type: "Running".to_string(),
            state_detail: format!("执行中（{agent} @ {branch}，开始于 {started_at}）"),
            branch: Some(branch.clone()),
            agent: Some(agent.clone()),
            error: None,
            retry_count: 0,
            snapshot_id: None,
        },
        TaskState::Verifying { branch } => TaskStateInfo {
            task_id: task_id.to_string(),
            state_type: "Verifying".to_string(),
            state_detail: format!("验证中（分支 {branch}）"),
            branch: Some(branch.clone()),
            agent: None,
            error: None,
            retry_count: 0,
            snapshot_id: None,
        },
        TaskState::Merged {
            snapshot_id,
            merged_at,
        } => TaskStateInfo {
            task_id: task_id.to_string(),
            state_type: "Merged".to_string(),
            state_detail: format!("已合并（快照 {snapshot_id} @ {merged_at}）"),
            branch: None,
            agent: None,
            error: None,
            retry_count: 0,
            snapshot_id: Some(snapshot_id.clone()),
        },
        TaskState::Failed {
            error,
            retry_count,
            failed_at,
        } => TaskStateInfo {
            task_id: task_id.to_string(),
            state_type: "Failed".to_string(),
            state_detail: format!(
                "失败（重试 {retry_count}/3 @ {failed_at}）：{error}"
            ),
            branch: None,
            agent: None,
            error: Some(error.clone()),
            retry_count: *retry_count,
            snapshot_id: None,
        },
        TaskState::Rejected {
            reason,
            rejected_at,
        } => TaskStateInfo {
            task_id: task_id.to_string(),
            state_type: "Rejected".to_string(),
            state_detail: format!("已拒绝（{reason} @ {rejected_at}）"),
            branch: None,
            agent: None,
            error: Some(reason.clone()),
            retry_count: 3,
            snapshot_id: None,
        },
    }
}

/// 构建工作流概览
fn build_overview(workflow: &WorkflowState) -> WorkflowOverview {
    let (tasks, completed_count, total_count, progress_percent, is_finished) =
        match (&workflow.dag, &workflow.scheduler) {
            (Some(dag), Some(scheduler)) => {
                let tasks: Vec<TaskInfo> = dag
                    .tasks
                    .iter()
                    .map(|t| {
                        let state = scheduler
                            .task_state(&t.id)
                            .cloned()
                            .unwrap_or(TaskState::Pending);
                        TaskInfo {
                            id: t.id.clone(),
                            title: t.title.clone(),
                            assignee: t.assignee.clone(),
                            dependencies: t.dependencies.clone(),
                            estimated_effort: t.estimated_effort.clone(),
                            acceptance_criteria: t.acceptance_criteria.clone(),
                            description: t.description.clone(),
                            state: state_to_info(&t.id, &state),
                        }
                    })
                    .collect();
                let (completed, total) = scheduler.progress();
                (
                    tasks,
                    completed,
                    total,
                    scheduler.progress_percent(),
                    scheduler.is_finished(),
                )
            }
            _ => (vec![], 0, 0, 0, false),
        };

    WorkflowOverview {
        workflow_id: workflow.workflow_id.clone(),
        requirement: workflow.requirement.clone(),
        tasks,
        completed_count,
        total_count,
        progress_percent,
        is_finished,
        action_log: workflow.action_log.clone(),
        execution_records: workflow.execution_records.clone(),
    }
}

/// 规划工作流（默认调用 Orchestrator 真实拆分，失败时回退示例 DAG）
///
/// `use_llm = Some(false)` 可显式走内置演示 DAG。
/// Orchestrator 使用 AW 自身已配置的 LlmEngine，不是把需求派给其他协调者。
#[tauri::command]
pub async fn plan_workflow(
    requirement: String,
    use_llm: Option<bool>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<WorkflowOverview> {
    let mut fallback_reason: Option<String> = None;
    let dag = if use_llm.unwrap_or(true) {
        let cfg = state.ai_config.lock().unwrap().clone();
        match timeflow_ai::create_engine(cfg.clone()).map_err(|e| e.to_string()) {
            Ok(engine) => match agent_team::plan_dag(engine, &cfg.model, &requirement, 8).await {
                Ok(dag) => dag,
                Err(e) => {
                    fallback_reason = Some(format!("LLM 规划失败，已回退示例 DAG：{e}"));
                    build_demo_dag(&requirement)
                }
            },
            Err(e) => {
                fallback_reason = Some(format!("LLM 引擎不可用，已回退示例 DAG：{e}"));
                build_demo_dag(&requirement)
            }
        }
    } else {
        build_demo_dag(&requirement)
    };

    let scheduler = DagScheduler::new(dag.clone())
        .map_err(|e| crate::AppError::Other(format!("DAG 校验失败: {e}")))?;

    let mut workflow = state.team.workflow.lock().unwrap();
    workflow.dag = Some(dag.clone());
    workflow.scheduler = Some(scheduler);
    workflow.workflow_id = Some(dag.workflow_id.clone());
    workflow.requirement = Some(requirement.clone());
    workflow.action_log.clear();
    workflow.execution_records.clear();
    workflow.action_log.push(ActionLogEntry {
        timestamp: chrono::Utc::now().to_rfc3339(),
        action_type: "PlanWorkflow".to_string(),
        task_id: "-".to_string(),
        description: format!(
            "工作流 {} 已规划（{} 个任务，{}）：{}",
            dag.workflow_id,
            dag.tasks.len(),
            if use_llm.unwrap_or(true) && fallback_reason.is_none() {
                "LLM 真实规划"
            } else {
                "示例 DAG"
            },
            requirement
        ),
    });
    if let Some(reason) = fallback_reason {
        workflow.action_log.push(ActionLogEntry {
            timestamp: chrono::Utc::now().to_rfc3339(),
            action_type: "PlanFallback".to_string(),
            task_id: "-".to_string(),
            description: reason.clone(),
        });
        tracing::warn!("{reason}");
    }

    tracing::info!(
        "工作流已规划: {} ({} 个任务)",
        dag.workflow_id,
        dag.tasks.len()
    );
    Ok(build_overview(&workflow))
}

/// 构建示例 DAG（用于 MVP 演示）
///
/// 场景："添加健康检查接口"
///   task-1 (backend) → task-2 (tester)
fn build_demo_dag(requirement: &str) -> TaskDag {
    let mut dag = TaskDag::new("wf_demo_001", requirement);
    dag.add_task(
        Task::new("task-1", "实现健康检查接口", "backend")
            .with_description("实现 GET /api/health 接口，返回 {\"status\":\"ok\"}")
            .with_acceptance("接口可访问，返回 200 + {\"status\":\"ok\"}"),
    )
    .ok();
    dag.add_task(
        Task::new(
            "task-2",
            "编写健康检查测试",
            "tester",
        )
        .with_dependencies(vec!["task-1".to_string()])
        .with_description("编写测试用例 test_health_check_returns_ok")
        .with_acceptance("测试通过，覆盖 200 和 503 两种情况"),
    )
    .ok();
    dag
}

/// 获取当前工作流概览
#[tauri::command]
pub async fn get_current_workflow(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<WorkflowOverview> {
    let workflow = state.team.workflow.lock().unwrap();
    Ok(build_overview(&workflow))
}

/// 推进一步调度（找出 ready 任务并分配）
///
/// 返回本次调度产生的动作列表（AssignTask / RetryTask / RejectTask）。
#[tauri::command]
pub async fn step_workflow(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<(WorkflowOverview, Vec<ScheduleActionInfo>)> {
    let mut workflow = state.team.workflow.lock().unwrap();

    let scheduler = workflow
        .scheduler
        .as_mut()
        .ok_or_else(|| crate::AppError::Other("未规划工作流，请先调用 plan_workflow".to_string()))?;

    let actions = scheduler
        .step()
        .map_err(|e| crate::AppError::Other(format!("调度失败: {e}")))?;

    let now = chrono::Utc::now().to_rfc3339();
    for action in &actions {
        let info = action_to_info(action);
        let desc = match action {
            ScheduleAction::AssignTask {
                task, branch, ..
            } => format!(
                "分配任务 '{}' 给 {} @ 分支 {}",
                task.title, info.assignee.as_deref().unwrap_or("?"), branch
            ),
            ScheduleAction::RetryTask {
                task_id, errors, ..
            } => format!(
                "重试任务 {}（错误: {}）",
                task_id,
                errors.join("; ")
            ),
            ScheduleAction::RejectTask {
                task_id, reason, ..
            } => format!("拒绝任务 {task_id}：{reason}"),
        };
        workflow.action_log.push(ActionLogEntry {
            timestamp: now.clone(),
            action_type: info.action_type.clone(),
            task_id: info.task_id.clone(),
            description: desc,
        });
    }

    // 限制日志条数
    if workflow.action_log.len() > 50 {
        let drain = workflow.action_log.len() - 50;
        workflow.action_log.drain(0..drain);
    }

    let overview = build_overview(&workflow);
    let action_infos = actions.iter().map(action_to_info).collect();
    Ok((overview, action_infos))
}

/// 报告任务执行完成（Running → Verifying）
#[tauri::command]
pub async fn report_task_completed(
    task_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<WorkflowOverview> {
    let mut workflow = state.team.workflow.lock().unwrap();
    let scheduler = workflow
        .scheduler
        .as_mut()
        .ok_or_else(|| crate::AppError::Other("未规划工作流".to_string()))?;

    let branch = scheduler
        .task_state(&task_id)
        .and_then(|s| s.branch().map(|b| b.to_string()))
        .unwrap_or_else(|| format!("task/{task_id}"));

    scheduler
        .handle_event(ScheduleEvent::TaskCompleted {
            task_id: task_id.clone(),
            branch: branch.clone(),
        })
        .map_err(|e| crate::AppError::Other(format!("处理事件失败: {e}")))?;

    workflow.action_log.push(ActionLogEntry {
        timestamp: chrono::Utc::now().to_rfc3339(),
        action_type: "TaskCompleted".to_string(),
        task_id: task_id.clone(),
        description: format!("任务 {task_id} 执行完成，进入验证（分支 {branch}）"),
    });

    Ok(build_overview(&workflow))
}

/// 报告任务验证通过（Verifying → Merged）
#[tauri::command]
pub async fn report_task_merged(
    task_id: String,
    snapshot_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<WorkflowOverview> {
    let mut workflow = state.team.workflow.lock().unwrap();
    let scheduler = workflow
        .scheduler
        .as_mut()
        .ok_or_else(|| crate::AppError::Other("未规划工作流".to_string()))?;

    scheduler
        .handle_event(ScheduleEvent::TaskMerged {
            task_id: task_id.clone(),
            snapshot_id: snapshot_id.clone(),
        })
        .map_err(|e| crate::AppError::Other(format!("处理事件失败: {e}")))?;

    workflow.action_log.push(ActionLogEntry {
        timestamp: chrono::Utc::now().to_rfc3339(),
        action_type: "TaskMerged".to_string(),
        task_id: task_id.clone(),
        description: format!(
            "任务 {task_id} 验证通过，已合并（快照 {snapshot_id}）"
        ),
    });

    Ok(build_overview(&workflow))
}

/// 报告任务验证失败（Verifying → Failed，可能触发重试）
#[tauri::command]
pub async fn report_task_verify_failed(
    task_id: String,
    errors: Vec<String>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<(WorkflowOverview, Vec<ScheduleActionInfo>)> {
    let mut workflow = state.team.workflow.lock().unwrap();
    let scheduler = workflow
        .scheduler
        .as_mut()
        .ok_or_else(|| crate::AppError::Other("未规划工作流".to_string()))?;

    let actions = scheduler
        .handle_event(ScheduleEvent::TaskVerifyFailed {
            task_id: task_id.clone(),
            errors: errors.clone(),
        })
        .map_err(|e| crate::AppError::Other(format!("处理事件失败: {e}")))?;

    workflow.action_log.push(ActionLogEntry {
        timestamp: chrono::Utc::now().to_rfc3339(),
        action_type: "TaskVerifyFailed".to_string(),
        task_id: task_id.clone(),
        description: format!(
            "任务 {} 验证失败（错误: {}）→ 触发 {} 个动作",
            task_id,
            errors.join("; "),
            actions.len()
        ),
    });

    let overview = build_overview(&workflow);
    let action_infos = actions.iter().map(action_to_info).collect();
    Ok((overview, action_infos))
}

/// 报告任务执行失败（Running → Failed）
#[tauri::command]
pub async fn report_task_failed(
    task_id: String,
    error: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<WorkflowOverview> {
    let mut workflow = state.team.workflow.lock().unwrap();
    let scheduler = workflow
        .scheduler
        .as_mut()
        .ok_or_else(|| crate::AppError::Other("未规划工作流".to_string()))?;

    scheduler
        .handle_event(ScheduleEvent::TaskFailed {
            task_id: task_id.clone(),
            error: error.clone(),
        })
        .map_err(|e| crate::AppError::Other(format!("处理事件失败: {e}")))?;

    workflow.action_log.push(ActionLogEntry {
        timestamp: chrono::Utc::now().to_rfc3339(),
        action_type: "TaskFailed".to_string(),
        task_id: task_id.clone(),
        description: format!("任务 {task_id} 执行失败：{error}"),
    });

    Ok(build_overview(&workflow))
}

/// 重置工作流
#[tauri::command]
pub async fn reset_workflow(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<String> {
    let mut workflow = state.team.workflow.lock().unwrap();
    *workflow = WorkflowState::default();
    Ok("工作流已重置".to_string())
}

// ===== M6.2 进化仪表盘 + 无代码工具构建器 =====

/// 进化统计数据（前端展示用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvolutionStats {
    pub evolution_index: u32,
    pub memory_count: u32,
    pub session_count: u32,
    pub skill_mastery: u32,
    pub success_rate: u32,
    pub active_employees: u32,
}

/// 获取进化统计数据
///
/// MVP：根据当前已加载的团队模板返回模拟聚合数据。
/// 后续接入真实的 memory / session / skill 统计。
#[tauri::command]
pub async fn get_evolution_stats(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<EvolutionStats> {
    let template = state.team.template.lock().unwrap();
    let role_count = template.as_ref().map(|t| t.team.roles.len()).unwrap_or(0);

    Ok(EvolutionStats {
        evolution_index: 60 + role_count as u32 * 3,
        memory_count: 120 + role_count as u32 * 6,
        session_count: 30 + role_count as u32 * 2,
        skill_mastery: 75 + role_count as u32 * 2,
        success_rate: 88 + role_count as u32,
        active_employees: role_count.max(3) as u32,
    })
}

/// 工具参数定义（前端输入）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolParameterInput {
    pub name: String,
    #[serde(rename = "type")]
    pub param_type: String,
    pub description: String,
    pub required: bool,
}

/// 工具定义（前端输入）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinitionInput {
    pub name: String,
    pub description: String,
    pub parameters: Vec<ToolParameterInput>,
    pub template: String,
}

/// 工具预览执行结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolPreviewResult {
    pub success: bool,
    pub output: String,
}

/// 预览工具 Prompt
///
/// 使用简单占位符替换生成 prompt，支持：
///   - {{tool.name}}
///   - {{tool.description}}
///   - {{#each params}} ... {{name}} / {{value}} ... {{/each}}
#[tauri::command]
pub async fn preview_tool_prompt(tool: ToolDefinitionInput) -> AppResult<String> {
    let mut prompt = tool.template.clone();
    prompt = prompt.replace("{{tool.name}}", &tool.name);
    prompt = prompt.replace("{{tool.description}}", &tool.description);

    // 简单处理 {{#each params}} ... {{/each}}
    if let Some(start) = prompt.find("{{#each params}}") {
        if let Some(end) = prompt.find("{{/each}}") {
            let loop_body = &prompt[start + "{{#each params}}".len()..end];
            let mut rendered = String::new();
            for param in &tool.parameters {
                let item = loop_body
                    .replace("{{name}}", &param.name)
                    .replace("{{value}}", &format!("<{}>", param.name));
                rendered.push_str(&item);
            }
            prompt.replace_range(start..end + "{{/each}}".len(), &rendered);
        }
    }

    Ok(prompt)
}

/// 执行工具预览
///
/// MVP：不实际调用 LLM，根据工具名和参数返回模拟结果。
/// 后续可接入真实工具执行引擎（Python/Rust function / HTTP endpoint）。
#[tauri::command]
pub async fn execute_tool_preview(
    tool: ToolDefinitionInput,
    values: std::collections::HashMap<String, String>,
) -> AppResult<ToolPreviewResult> {
    // 校验必填参数
    for param in &tool.parameters {
        if param.required && values.get(&param.name).map(|s| s.is_empty()).unwrap_or(true) {
            return Ok(ToolPreviewResult {
                success: false,
                output: format!("缺少必填参数: {}", param.name),
            });
        }
    }

    // 生成模拟结果
    let param_summary: Vec<String> = tool
        .parameters
        .iter()
        .map(|p| {
            let v = values.get(&p.name).cloned().unwrap_or_else(|| "-".to_string());
            format!("{}: {}", p.name, v)
        })
        .collect();

    let output = format!(
        "工具 [{}] 执行成功。\n参数：\n{}\n\n模拟返回结果：\n{{\n  \"success\": true,\n  \"tool\": \"{}\",\n  \"result\": \"已根据输入完成处理\"\n}}",
        tool.name,
        param_summary.join("\n"),
        tool.name
    );

    Ok(ToolPreviewResult { success: true, output })
}

// ===== M6.2 进化仪表盘：记忆管理 =====

/// 记忆条目（前端展示用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryEntryInfo {
    pub id: String,
    pub scope_id: String,
    pub layer: String,
    pub kind: String,
    pub tags: Vec<String>,
    pub content: String,
    pub priority: u8,
}

/// 进化报告（前端展示用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvolutionReport {
    pub employee_id: String,
    pub memory_count: u32,
    pub session_count: u32,
    pub skill_count: u32,
    pub success_rate: f32,
    pub memories: Vec<MemoryEntryInfo>,
    pub skills: Vec<SkillInfo>,
}

/// 技能信息（前端展示用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillInfo {
    pub id: String,
    pub name: String,
    pub tags: Vec<String>,
    pub description: String,
    pub success_count: u64,
    pub failure_count: u64,
    pub success_rate: f32,
}

/// 进化包（导出/导入用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvolutionPack {
    pub version: String,
    pub exported_at: String,
    pub employee_id: String,
    pub memories: Vec<agent_team::MemoryEntry>,
    pub skills: Vec<agent_team::SkillV2>,
}

/// 列出指定员工的记忆
#[tauri::command]
pub async fn list_memories(
    employee_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<Vec<MemoryEntryInfo>> {
    let store = state.team.memory_store.lock().unwrap();
    let entries: Vec<MemoryEntryInfo> = store
        .by_scope(&employee_id)
        .into_iter()
        .map(|e| MemoryEntryInfo {
            id: e.id.clone(),
            scope_id: e.scope_id.clone(),
            layer: format!("{:?}", e.layer),
            kind: format!("{:?}", e.kind),
            tags: e.tags.clone(),
            content: e.content.clone(),
            priority: e.priority,
        })
        .collect();
    Ok(entries)
}

/// 删除指定记忆
#[tauri::command]
pub async fn delete_memory(
    memory_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<bool> {
    let mut store = state.team.memory_store.lock().unwrap();
    let removed = store.remove(&memory_id);
    Ok(removed)
}

/// 添加记忆
#[tauri::command]
pub async fn add_memory(
    employee_id: String,
    content: String,
    kind: String,
    priority: Option<u8>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<MemoryEntryInfo> {
    let memory_id = format!("mem_{}", chrono::Utc::now().timestamp_millis());
    let entry = agent_team::MemoryEntry::new(
        &memory_id,
        &employee_id,
        agent_team::MemoryLayer::Employee,
        agent_team::MemoryKind::from_str_lossy(&kind),
        &content,
    )
    .with_priority(priority.unwrap_or(50));

    let info = MemoryEntryInfo {
        id: entry.id.clone(),
        scope_id: entry.scope_id.clone(),
        layer: format!("{:?}", entry.layer),
        kind: format!("{:?}", entry.kind),
        tags: entry.tags.clone(),
        content: entry.content.clone(),
        priority: entry.priority,
    };

    let mut store = state.team.memory_store.lock().unwrap();
    store.add(entry);
    Ok(info)
}

/// 获取进化报告（聚合记忆 + 技能 + 统计）
#[tauri::command]
pub async fn get_evolution_report(
    employee_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<EvolutionReport> {
    let memory_store = state.team.memory_store.lock().unwrap();
    let memories: Vec<MemoryEntryInfo> = memory_store
        .by_scope(&employee_id)
        .into_iter()
        .map(|e| MemoryEntryInfo {
            id: e.id.clone(),
            scope_id: e.scope_id.clone(),
            layer: format!("{:?}", e.layer),
            kind: format!("{:?}", e.kind),
            tags: e.tags.clone(),
            content: e.content.clone(),
            priority: e.priority,
        })
        .collect();

    let skill_registry = state.team.skill_registry.lock().unwrap();
    let skills: Vec<SkillInfo> = skill_registry
        .all()
        .into_iter()
        .map(|s| {
            let total = s.success_count + s.failure_count;
            let rate = if total > 0 {
                s.success_count as f32 / total as f32
            } else {
                1.0
            };
            SkillInfo {
                id: s.manifest.id.clone(),
                name: s.manifest.name.clone(),
                tags: s.manifest.tags.clone(),
                description: s.manifest.description.clone(),
                success_count: s.success_count,
                failure_count: s.failure_count,
                success_rate: rate,
            }
        })
        .collect();

    let total_tool_calls: u64 = skills.iter().map(|s| s.success_count + s.failure_count).sum();
    let total_success: u64 = skills.iter().map(|s| s.success_count).sum();
    let success_rate = if total_tool_calls > 0 {
        total_success as f32 / total_tool_calls as f32
    } else {
        1.0
    };

    Ok(EvolutionReport {
        employee_id,
        memory_count: memories.len() as u32,
        session_count: 0, // 后续接入 SessionStore
        skill_count: skills.len() as u32,
        success_rate,
        memories,
        skills,
    })
}

/// 导出进化包（JSON 格式）
#[tauri::command]
pub async fn export_evolution_pack(
    employee_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<String> {
    let memory_store = state.team.memory_store.lock().unwrap();
    let memories: Vec<agent_team::MemoryEntry> = memory_store
        .by_scope(&employee_id)
        .into_iter()
        .cloned()
        .collect();

    let skill_registry = state.team.skill_registry.lock().unwrap();
    let skills: Vec<agent_team::SkillV2> = skill_registry.all().into_iter().cloned().collect();

    let pack = EvolutionPack {
        version: "1.0".to_string(),
        exported_at: chrono::Utc::now().to_rfc3339(),
        employee_id,
        memories,
        skills,
    };

    let json = serde_json::to_string_pretty(&pack)
        .map_err(|e| crate::AppError::Other(e.to_string()))?;
    Ok(json)
}

/// 导入进化包
#[tauri::command]
pub async fn import_evolution_pack(
    pack_json: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<String> {
    let pack: EvolutionPack = serde_json::from_str(&pack_json)
        .map_err(|e| crate::AppError::Other(format!("进化包格式错误: {}", e)))?;

    let mut memory_store = state.team.memory_store.lock().unwrap();
    let memory_count = pack.memories.len();
    for entry in pack.memories {
        memory_store.add(entry);
    }

    let mut skill_registry = state.team.skill_registry.lock().unwrap();
    let skill_count = pack.skills.len();
    for skill in pack.skills {
        skill_registry.register(skill);
    }

    Ok(format!(
        "已导入进化包：{} 条记忆，{} 个技能（员工 {}）",
        memory_count, skill_count, pack.employee_id
    ))
}

// ===== M6.2 无代码工具构建器：Real HTTP 数据源 =====

/// 工具数据源类型
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolDataSource {
    /// HTTP API
    HttpApi {
        url: String,
        method: String,
        headers: Option<std::collections::HashMap<String, String>>,
    },
    /// 文件读取
    File {
        path: String,
        format: String,
    },
    /// 模拟数据
    Mock,
}

/// 工具定义（含数据源）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinitionFull {
    pub name: String,
    pub description: String,
    pub parameters: Vec<ToolParameterInput>,
    pub template: String,
    pub data_source: Option<ToolDataSource>,
}

/// 执行工具（真实数据源）
///
/// 支持 HTTP API（GET/POST）和文件读取。
/// 参数通过 URL 占位符 `{param_name}` 替换。
#[tauri::command]
pub async fn execute_tool_full(
    tool: ToolDefinitionFull,
    values: std::collections::HashMap<String, String>,
) -> AppResult<ToolPreviewResult> {
    // 校验必填参数
    for param in &tool.parameters {
        if param.required && values.get(&param.name).map(|s| s.is_empty()).unwrap_or(true) {
            return Ok(ToolPreviewResult {
                success: false,
                output: format!("缺少必填参数: {}", param.name),
            });
        }
    }

    match tool.data_source.as_ref() {
        Some(ToolDataSource::HttpApi { url, method, headers }) => {
            // 替换 URL 占位符
            let mut resolved_url = url.clone();
            for (key, val) in &values {
                resolved_url = resolved_url.replace(&format!("{{{}}}", key), val);
            }

            let client = reqwest::Client::new();
            let mut req = match method.to_uppercase().as_str() {
                "GET" => client.get(&resolved_url),
                "POST" => client.post(&resolved_url),
                "PUT" => client.put(&resolved_url),
                "DELETE" => client.delete(&resolved_url),
                _ => {
                    return Ok(ToolPreviewResult {
                        success: false,
                        output: format!("不支持的 HTTP 方法: {}", method),
                    })
                }
            };

            // 设置 headers
            if let Some(hdrs) = headers {
                for (k, v) in hdrs {
                    req = req.header(k, v);
                }
            }

            // POST/PUT 携带 JSON body
            if method.to_uppercase() == "POST" || method.to_uppercase() == "PUT" {
                req = req.json(&values);
            }

            match req.timeout(std::time::Duration::from_secs(10)).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    let success = status.is_success();
                    Ok(ToolPreviewResult {
                        success,
                        output: format!("HTTP {} {}\n响应: {}", status.as_u16(), status.canonical_reason().unwrap_or(""), body),
                    })
                }
                Err(e) => Ok(ToolPreviewResult {
                    success: false,
                    output: format!("HTTP 请求失败: {}", e),
                }),
            }
        }
        Some(ToolDataSource::File { path, format: _ }) => {
            match std::fs::read_to_string(path) {
                Ok(content) => Ok(ToolPreviewResult {
                    success: true,
                    output: content,
                }),
                Err(e) => Ok(ToolPreviewResult {
                    success: false,
                    output: format!("文件读取失败: {}", e),
                }),
            }
        }
        _ => {
            // Mock 或无数据源：回退到模拟结果
            let param_summary: Vec<String> = tool
                .parameters
                .iter()
                .map(|p| {
                    let v = values.get(&p.name).cloned().unwrap_or_else(|| "-".to_string());
                    format!("{}: {}", p.name, v)
                })
                .collect();

            let output = format!(
                "工具 [{}] 执行成功（模拟）。\n参数：\n{}\n\n模拟返回结果：\n{{\n  \"success\": true,\n  \"tool\": \"{}\",\n  \"result\": \"已根据输入完成处理\"\n}}",
                tool.name,
                param_summary.join("\n"),
                tool.name
            );

            Ok(ToolPreviewResult { success: true, output })
        }
    }
}

// ===== 流式输出（M4.0 D3）=====

/// 对话结果（非流式入口返回）
#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentChatResult {
    /// 最终文本答复
    pub content: String,
    /// 工具迭代轮次
    pub rounds: usize,
    /// 工具调用次数
    pub tool_calls: usize,
    /// 累计 token
    pub total_tokens: u64,
    /// 耗时（毫秒）
    pub elapsed_ms: u64,
}

/// 当前工作目录根（审批策略、会话库、diff 基线共用）
fn workspace_root(state: &tauri::State<'_, crate::AppState>) -> std::path::PathBuf {
    state
        .repo_path
        .lock()
        .unwrap()
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::env::temp_dir())
}

/// 打开当前工作目录下的审批策略中心（<root>/.aw/approval-policy.json）
fn open_approval_policy(
    state: &tauri::State<'_, crate::AppState>,
) -> AppResult<agent_team::ApprovalPolicyStore> {
    let path = agent_team::ApprovalPolicyStore::default_path(workspace_root(state));
    agent_team::ApprovalPolicyStore::open(&path)
        .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 构造真实 AgentLoop 所需的引擎、工具注册表与配置
fn prepare_agent_context(
    state: &tauri::State<'_, crate::AppState>,
) -> AppResult<(
    Box<dyn timeflow_ai::LlmEngine>,
    std::sync::Arc<agent_team::ToolRegistry>,
    agent_team::AgentLoopConfig,
)> {
    let cfg = state.ai_config.lock().unwrap().clone();
    let engine = timeflow_ai::create_engine(cfg).map_err(|e| crate::AppError::Ai(e))?;

    let root = state
        .repo_path
        .lock()
        .unwrap()
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::env::temp_dir());

    let mut registry = agent_team::ToolRegistry::new();
    registry.register(std::sync::Arc::new(agent_team::FileToolProvider::new(&root)));

    let mut config = agent_team::AgentLoopConfig {
        workflow_id: format!("wf_agent_{}", chrono::Utc::now().timestamp_millis()),
        task_id: "chat".to_string(),
        role_id: "assistant".to_string(),
        system_prompt: None,
        max_rounds: 8,
        max_tool_output_chars: 8000,
        session_db: Some(root.join(".aw").join("sessions").join("state.db")),
        ..Default::default()
    };
    // 用户设置覆盖内置默认与环境变量（文件损坏时降级默认，不阻断对话）
    agent_team::ExecutionSettings::load_or_default(&root).apply_to(&mut config);
    Ok((engine, std::sync::Arc::new(registry), config))
}

/// 流式推送 Agent 思考过程（真实 LLM + 工具调用）
///
/// 通过 AgentLoop 调用已配置的 LlmEngine（支持 tools / SSE 流式），
/// 真实执行 ToolRegistry 中的文件工具，并把 thinking / tool_call / done
/// 事件推送到前端 `agent_stream` 通道；会话与 tool_traces 落盘到 `<root>/.aw/sessions/state.db`。
#[tauri::command]
pub async fn stream_agent_thinking(
    requirement: String,
    session_id: Option<String>,
    acp_session_id: Option<String>,
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<String> {
    let root = workspace_root(&state);
    let acp_dir = agent_team::AcpSessionStore::default_dir(&root);
    // 关联桌面归属的 ACP 会话时，用其完整历史驱动 AgentLoop（而非仅前端文本上下文）
    let linked_history = match &acp_session_id {
        Some(id) => {
            let store = agent_team::AcpSessionStore::open(&acp_dir)
                .map_err(|e| crate::AppError::Other(e.to_string()))?;
            let record = store
                .load(id)
                .map_err(|e| crate::AppError::Other(e.to_string()))?
                .ok_or_else(|| crate::AppError::Other(format!("关联 ACP 会话不存在: {id}")))?;
            if record.owner != "aw-desktop" {
                return Err(crate::AppError::Other(format!(
                    "ACP 会话 {} 归属其他客户端（{}），请先通过「导入对话」派生桌面会话",
                    id, record.owner
                )));
            }
            Some(record.history)
        }
        None => None,
    };
    let (engine, tools, mut config) = prepare_agent_context(&state)?;
    if linked_history.is_some() {
        // 历史由 session_bridge 统一回写，避免 AgentLoop 的独立会话库覆盖同一条记录
        config.session_db = None;
    }
    let emitter: agent_team::EventEmitter = std::sync::Arc::new(move |evt| {
        let _ = app_handle.emit("agent_stream", &evt);
    });
    let key = session_id.unwrap_or_else(|| "default".to_string());
    let token = agent_team::CancelToken::new();
    state.team.agent_cancels.lock().unwrap().insert(key.clone(), token.clone());
    let mut loop_ = agent_team::AgentLoop::new(engine.as_ref(), tools, config)
        .with_emitter(emitter)
        .with_cancel(token);
    if let Some(history) = linked_history {
        loop_ = loop_.with_history(history);
    }
    let approval_on = state
        .team
        .approval_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    if approval_on {
        let policy_store = std::sync::Arc::new(open_approval_policy(&state)?);
        let interactive = std::sync::Arc::new(DesktopApprover {
            approvals: std::sync::Arc::clone(&state.team.approvals),
            receivers: Mutex::new(std::collections::HashMap::new()),
            pending: std::sync::Arc::clone(&state.team.pending_approval_requests),
        });
        loop_ = loop_.with_approver(std::sync::Arc::new(
            policy_store.approver(Some(interactive)),
        ) as std::sync::Arc<dyn agent_team::ToolApprover>);
    }
    let result = loop_.run(&requirement).await;
    state.team.agent_cancels.lock().unwrap().remove(&key);
    state.team.approvals.lock().unwrap().clear();
    state.team.pending_approval_requests.lock().unwrap().clear();
    let result = result.map_err(|e| crate::AppError::Other(e.to_string()))?;
    // 关联 ACP 会话：追加本轮问答并同步到 SQLite（双向导入的写回端）
    if let Some(acp_id) = acp_session_id {
        let record = agent_team::append_turn_to_acp(&acp_dir, &acp_id, &requirement, &result.content)
            .map_err(|e| crate::AppError::Other(e.to_string()))?;
        let db_path = agent_team::SessionStore::default_db_path(&root);
        let store = agent_team::SessionStore::open(&db_path)
            .map_err(|e| crate::AppError::Other(e.to_string()))?;
        let source = store
            .load(&format!("acp:{acp_id}"))
            .map_err(|e| crate::AppError::Other(e.to_string()))?
            .as_ref()
            .and_then(agent_team::source_acp_id)
            .map(str::to_string);
        let session = agent_team::acp_to_session(&record, source.as_deref());
        store
            .save(&session)
            .map_err(|e| crate::AppError::Other(e.to_string()))?;
    }
    Ok(result.content)
}

/// 开启 / 关闭工具审批（开启后 AgentLoop 的每次工具调用都需要用户允许）
#[tauri::command]
pub async fn set_tool_approval(
    enabled: bool,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<bool> {
    state
        .team
        .approval_enabled
        .store(enabled, std::sync::atomic::Ordering::Relaxed);
    if !enabled {
        state.team.approvals.lock().unwrap().clear();
    }
    Ok(enabled)
}

/// 审批策略视图（供前端策略中心展示）
#[derive(serde::Serialize)]
pub struct ApprovalPolicyView {
    pub path: String,
    pub version: u32,
    pub rules: Vec<agent_team::ApprovalRule>,
}

/// 回传工具审批决策（approval_id 来自 approval_required 事件）
///
/// `remember_scope`：Some("tool"/"params"/"global") 时把本次决策落盘为持久化规则，
/// 后续同类工具调用无需再次弹窗；None 表示仅本次生效。
#[tauri::command]
pub async fn approve_tool_call(
    approval_id: String,
    allowed: bool,
    remember_scope: Option<String>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<bool> {
    let request = state
        .team
        .pending_approval_requests
        .lock()
        .unwrap()
        .remove(&approval_id);
    let tx = state.team.approvals.lock().unwrap().remove(&approval_id);
    match tx {
        Some(tx) => {
            let decision = if allowed {
                agent_team::ApprovalDecision::Allow
            } else {
                agent_team::ApprovalDecision::Deny
            };
            if let (Some(scope_name), Some(req)) = (remember_scope, request) {
                let scope = agent_team::ApprovalScope::from_request(&req, &scope_name)
                    .map_err(|e| crate::AppError::Other(e.to_string()))?;
                let store = open_approval_policy(&state)?;
                store
                    .add_rule(scope, decision, None)
                    .map_err(|e| crate::AppError::Other(e.to_string()))?;
            }
            let _ = tx.send(decision);
            Ok(true)
        }
        None => Ok(false),
    }
}

/// 读取审批策略规则列表与落盘路径
#[tauri::command]
pub async fn get_approval_policy(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<ApprovalPolicyView> {
    let store = open_approval_policy(&state)?;
    let policy = store.policy();
    Ok(ApprovalPolicyView {
        path: store.path().display().to_string(),
        version: policy.version,
        rules: policy.rules,
    })
}

/// 手动新增审批策略规则（scope: tool / params / global；decision: allow / deny）
#[tauri::command]
pub async fn add_approval_rule(
    tool_name: String,
    scope: String,
    decision: String,
    note: Option<String>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<agent_team::ApprovalRule> {
    let decision = match decision.as_str() {
        "allow" => agent_team::ApprovalDecision::Allow,
        "deny" => agent_team::ApprovalDecision::Deny,
        other => {
            return Err(crate::AppError::Other(format!(
                "未知审批决策: {other}（支持 allow / deny）"
            )))
        }
    };
    let scope = match scope.as_str() {
        "global" => agent_team::ApprovalScope::Global,
        "tool" => agent_team::ApprovalScope::Tool { tool_name },
        other => {
            return Err(crate::AppError::Other(format!(
                "手动添加规则仅支持 tool / global 作用域（params 规则请在审批时选择记住参数）: {other}"
            )))
        }
    };
    let store = open_approval_policy(&state)?;
    store
        .add_rule(scope, decision, note)
        .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 删除一条审批策略规则
#[tauri::command]
pub async fn remove_approval_rule(
    rule_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<bool> {
    let store = open_approval_policy(&state)?;
    store
        .remove_rule(&rule_id)
        .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 清空全部审批策略规则
#[tauri::command]
pub async fn clear_approval_rules(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<bool> {
    let store = open_approval_policy(&state)?;
    store
        .clear()
        .map_err(|e| crate::AppError::Other(e.to_string()))?;
    Ok(true)
}

/// 采集当前工作目录快照作为 diff 回放基线，返回文件数
#[tauri::command]
pub async fn capture_workspace_baseline(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<usize> {
    let root = state
        .repo_path
        .lock()
        .unwrap()
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::env::temp_dir());
    let snapshot = agent_team::WorkspaceSnapshot::capture(&root);
    let count = snapshot.files.len();
    *state.team.snapshot_baseline.lock().unwrap() = Some(snapshot);
    Ok(count)
}

/// 回放自基线以来的工作目录文件 diff（Added / Modified / Deleted + 内容）
#[tauri::command]
pub async fn get_workspace_diff(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<agent_team::WorkspaceDiff> {
    let root = state
        .repo_path
        .lock()
        .unwrap()
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::env::temp_dir());
    let baseline = state.team.snapshot_baseline.lock().unwrap().clone();
    let baseline = baseline.ok_or_else(|| {
        crate::AppError::Other("尚未采集基线快照，请先执行任务或点击「设置 diff 基线」".to_string())
    })?;
    let current = agent_team::WorkspaceSnapshot::capture(&root);
    Ok(baseline.diff(&current, &root))
}

/// 中断指定会话的后端 AgentLoop（ChatPanel「停止」按钮）
///
/// 通过 `CancelToken` 通知循环放弃正在进行的模型请求与工具执行，
/// 前端随后收到 `Done { summary: "[已中断]" }` 事件收尾。
#[tauri::command]
pub async fn cancel_agent_stream(
    session_id: Option<String>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<String> {
    let key = session_id.unwrap_or_else(|| "default".to_string());
    let token = state.team.agent_cancels.lock().unwrap().get(&key).cloned();
    match token {
        Some(token) => {
            token.cancel();
            Ok("已请求中断当前对话".to_string())
        }
        None => Ok("当前没有进行中的对话".to_string()),
    }
}

/// 非流式调用真实 AgentLoop（供测试与脚本化调用）
#[tauri::command]
pub async fn agent_chat(
    prompt: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<AgentChatResult> {
    let (engine, tools, config) = prepare_agent_context(&state)?;
    let loop_ = agent_team::AgentLoop::new(engine.as_ref(), tools, config);
    let result = loop_.run(&prompt).await.map_err(|e| crate::AppError::Other(e.to_string()))?;
    Ok(AgentChatResult {
        content: result.content,
        rounds: result.rounds,
        tool_calls: result.tool_calls.len(),
        total_tokens: result.total_tokens,
        elapsed_ms: result.elapsed_ms,
    })
}

/// 为 OpenCode 写入本地模型配置（钉死 1.19.6 V1 结构，指向当前 AI 端点）
fn ensure_opencode_config(base_url: &str, model: &str) -> AppResult<std::path::PathBuf> {
    let dir = std::env::var("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("ai.yunji.agentwork");
    std::fs::create_dir_all(&dir)
        .map_err(|e| crate::AppError::Other(format!("创建配置目录失败: {e}")))?;
    let path = dir.join("opencode.json");
    let cfg = serde_json::json!({
        "$schema": "https://opencode.ai/config.json",
        "model": format!("strata/{model}"),
        "small_model": format!("strata/{model}"),
        "autoupdate": false,
        "compaction": { "auto": true, "buffer": 13672 },
        "share": "disabled",
        "provider": {
            "strata": {
                "npm": "@ai-sdk/openai-compatible",
                "name": "Strata (local)",
                "options": { "baseURL": base_url, "apiKey": "strata-local" },
                "models": {
                    model: {
                        "name": "Qwen4 / local compatible",
                        "tool_call": true,
                        "reasoning": true,
                        "limit": { "context": 32768, "input": 28672, "output": 4096 }
                    }
                }
            }
        }
    });
    std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap())
        .map_err(|e| crate::AppError::Other(format!("写入 OpenCode 配置失败: {e}")))?;
    Ok(path)
}

/// 构造结构化 Coder（executor="coder"：由当前 LLM 产出 CodeArtifact 并落盘）
fn build_coder(cfg: &timeflow_ai::AiConfig) -> AppResult<std::sync::Arc<agent_team::Coder>> {
    let engine = timeflow_ai::create_engine(cfg.clone()).map_err(|e| crate::AppError::Ai(e))?;
    let role = agent_team::Role {
        id: "coder".to_string(),
        name: "代码工程师".to_string(),
        description: "结构化代码产物执行后端（JSON CodeArtifact → 工作目录落盘）".to_string(),
        model: cfg.model.clone(),
        model_fallback: vec![],
        skills: vec![],
        knowledge: vec![],
        permissions: vec!["file/write".to_string()],
        system_prompt: None,
    };
    Ok(std::sync::Arc::new(agent_team::Coder::new(
        role,
        engine,
        cfg.model.clone(),
    )))
}

/// 通过内部执行器适配层执行项目开发任务
///
/// `executor` 支持 claude / opencode / codex / coder；这是 AW 执行任务时选用的内部后端，
/// 不是把任务派给另一个 AI 协调者。工作目录限制在 repo_path 之内。
#[tauri::command]
pub async fn execute_project_task(
    executor: String,
    prompt: String,
    cwd: Option<String>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<agent_team::ExecutorResult> {
    let options = build_dag_options(&executor, cwd.as_deref(), &state)?;
    if let Some(coder) = &options.artifact_coder {
        let t0 = std::time::Instant::now();
        let mut task = agent_team::Task::new("direct-coder", "执行当前需求", "coder");
        task.description = prompt.clone();
        let artifact = coder
            .execute(&task, &agent_team::AgentContext::default())
            .await
            .map_err(|e| crate::AppError::Other(format!("结构化 Coder 生成失败: {e}")))?;
        let written = coder
            .write_artifact(&artifact, &options.cwd)
            .map_err(|e| crate::AppError::Other(format!("结构化 Coder 落盘失败: {e}")))?;
        let files: Vec<String> = written
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        return Ok(agent_team::ExecutorResult {
            kind: "coder".to_string(),
            output: format!(
                "{}\n\n落盘文件（{}）：\n{}",
                artifact.summary,
                files.len(),
                files.join("\n")
            ),
            exit_code: Some(0),
            elapsed_ms: t0.elapsed().as_millis() as u64,
            command: "coder:structured-artifact".to_string(),
        });
    }
    let req = agent_team::ExecutorRequest {
        kind: options.kind,
        prompt,
        cwd: options.cwd,
        base_url: options.base_url,
        model: options.model,
        context_tokens: options.context_tokens,
        timeout_secs: options.timeout_secs,
        extra_env: options.extra_env,
    };
    agent_team::ExecutorAdapter::run(req)
        .await
        .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 构造 DAG / 项目任务共用的执行选项（工作目录限制在 repo_path 内）
fn build_dag_options(
    executor: &str,
    cwd: Option<&str>,
    state: &tauri::State<'_, crate::AppState>,
) -> AppResult<DagExecutionOptions> {
    let is_coder = executor == "coder";
    let kind = if is_coder {
        // 结构化 Coder 不经 CLI 后端，此字段仅作类型占位；apply_result 会优先显示 "coder"
        agent_team::ExecutorKind::ClaudeCode
    } else {
        agent_team::ExecutorKind::parse_lossy(executor).ok_or_else(|| {
            crate::AppError::Other(format!(
                "未知执行器: {executor}（支持 claude / opencode / codex / coder）"
            ))
        })?
    };
    let cfg = state.ai_config.lock().unwrap().clone();
    let root = state
        .repo_path
        .lock()
        .unwrap()
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::env::temp_dir());
    let work_dir = match cwd {
        Some(path) => agent_team::ensure_within_root(&root, std::path::Path::new(path))
            .map_err(|e| crate::AppError::Other(e.to_string()))?,
        None => root.clone(),
    };

    let mut extra_env = std::collections::HashMap::new();
    if kind == agent_team::ExecutorKind::OpenCode {
        let path = ensure_opencode_config(&cfg.base_url, &cfg.model)?;
        extra_env.insert("OPENCODE_CONFIG".to_string(), path.to_string_lossy().to_string());
    }
    let artifact_coder = if is_coder {
        Some(build_coder(&cfg)?)
    } else {
        None
    };
    Ok(DagExecutionOptions {
        kind,
        cwd: work_dir,
        base_url: cfg.base_url,
        model: cfg.model,
        context_tokens: 32768,
        timeout_secs: 600,
        extra_env,
        event_sink: None,
        reviewer: None,
        artifact_coder,
        capture_snapshot: true,
    })
}

/// 推进一步 DAG 调度，用内部执行后端真实执行所有就绪任务并回写状态机
#[tauri::command]
pub async fn execute_workflow_step(
    executor: String,
    auto_review: Option<bool>,
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<WorkflowOverview> {
    let mut options = build_dag_options(&executor, None, &state)?;
    // 执行前采集工作目录基线，执行完成后可回放本次真实文件 diff
    *state.team.snapshot_baseline.lock().unwrap() =
        Some(agent_team::WorkspaceSnapshot::capture(&options.cwd));
    options.event_sink = Some(std::sync::Arc::new(move |evt| {
        let _ = app_handle.emit("agent_stream", &evt);
    }));
    if auto_review.unwrap_or(false) {
        let cfg = state.ai_config.lock().unwrap().clone();
        let engine = timeflow_ai::create_engine(cfg.clone()).map_err(|e| crate::AppError::Ai(e))?;
        options.reviewer = Some(std::sync::Arc::new(agent_team::OrchestratorReviewer::new(
            engine, &cfg.model,
        )));
    }

    // 短暂持锁取出 scheduler，执行期不阻塞其他只读命令，结束无论成败都放回
    let mut scheduler = {
        let mut workflow = state.team.workflow.lock().unwrap();
        workflow
            .scheduler
            .take()
            .ok_or_else(|| crate::AppError::Other("未规划工作流，请先调用 plan_workflow".to_string()))?
    };

    let records = agent_team::execute_dag_step(&mut scheduler, &options)
        .await
        .map_err(|e| {
            state.team.workflow.lock().unwrap().scheduler = Some(scheduler.clone());
            crate::AppError::Other(format!("DAG 执行失败: {e}"))
        })?;

    let now = chrono::Utc::now().to_rfc3339();
    let mut workflow = state.team.workflow.lock().unwrap();
    workflow.scheduler = Some(scheduler);
    for rec in &records {
        workflow.action_log.push(ActionLogEntry {
            timestamp: now.clone(),
            action_type: "ExecuteTask".to_string(),
            task_id: rec.task_id.clone(),
            description: format!(
                "任务 '{}' 经 {} 执行：{}（{}ms，退出码 {:?}）",
                rec.title,
                rec.kind,
                rec.transition,
                rec.elapsed_ms,
                rec.exit_code
            ),
        });
    }
    workflow.execution_records.extend(records);
    if workflow.execution_records.len() > 50 {
        let drain = workflow.execution_records.len() - 50;
        workflow.execution_records.drain(0..drain);
    }
    if workflow.action_log.len() > 50 {
        let drain = workflow.action_log.len() - 50;
        workflow.action_log.drain(0..drain);
    }
    Ok(build_overview(&workflow))
}

/// 按真实调度状态推送任务进度事件
///
/// 不再模拟状态流转：`execute_workflow_step` 已实时发射 `agent_stream` 的 Progress 事件；
/// 本命令供前端在需要时按当前 DAG 状态重放一次真实进度。
#[tauri::command]
pub async fn stream_task_progress(
    task_id: String,
    task_title: String,
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<String> {
    use agent_team::StreamEvent;

    let wf = state.team.workflow.lock().unwrap();
    let wf_id = wf.workflow_id.clone().unwrap_or_else(|| "wf_none".to_string());
    let percent = wf
        .scheduler
        .as_ref()
        .map(|s| s.progress_percent() as u8)
        .unwrap_or(0);

    let events: Vec<(String, String, String)> = match (&wf.dag, &wf.scheduler) {
        (Some(dag), Some(scheduler)) => {
            if let Some(task) = dag.tasks.iter().find(|t| t.id == task_id) {
                let st = scheduler
                    .task_state(&task.id)
                    .map(|s| s.to_string().split('(').next().unwrap_or("Pending").to_string())
                    .unwrap_or_else(|| "Pending".to_string());
                vec![(task.id.clone(), task.title.clone(), st)]
            } else {
                dag.tasks
                    .iter()
                    .map(|t| {
                        let st = scheduler
                            .task_state(&t.id)
                            .map(|s| s.to_string().split('(').next().unwrap_or("Pending").to_string())
                            .unwrap_or_else(|| "Pending".to_string());
                        (t.id.clone(), t.title.clone(), st)
                    })
                    .collect()
            }
        }
        _ => vec![(task_id, task_title, "Pending".to_string())],
    };

    for (id, title, st) in events {
        let event = StreamEvent::progress(&wf_id, &id, &title, &st, percent);
        app_handle
            .emit("agent_stream", &event)
            .map_err(|e| crate::AppError::Other(format!("推送进度失败: {e}")))?;
    }
    Ok(wf_id)
}

/// 列出所有多入口
#[tauri::command]
pub async fn list_multi_entries(state: tauri::State<'_, TeamState>) -> AppResult<Vec<MultiEntry>> {
    Ok(state.multi_entry.lock().unwrap().list())
}

/// 注册一个新入口
#[tauri::command]
pub async fn register_multi_entry(
    state: tauri::State<'_, TeamState>,
    entry: MultiEntry,
) -> AppResult<()> {
    state.multi_entry.lock().unwrap().register(entry);
    Ok(())
}

/// 注销一个入口
#[tauri::command]
pub async fn unregister_multi_entry(
    state: tauri::State<'_, TeamState>,
    id: String,
) -> AppResult<()> {
    state.multi_entry.lock().unwrap().unregister(&id);
    Ok(())
}

// ===== ACP 常驻会话视图与工作目录租约管理（与独立 ACP 进程共享 <root>/.aw/） =====

/// ACP 会话摘要（桌面端只读展示）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionSummary {
    pub session_id: String,
    pub cwd: String,
    pub owner: String,
    pub updated_at: String,
    pub history_length: usize,
}

/// 会话历史中的一条消息（前端展示用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpMessageView {
    pub role: String,
    pub content: String,
}

fn aw_root(state: &tauri::State<'_, crate::AppState>) -> std::path::PathBuf {
    state
        .repo_path
        .lock()
        .unwrap()
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::env::temp_dir())
}

/// 列出当前工作目录下的 ACP 常驻会话（含其他客户端进程创建的会话）
#[tauri::command]
pub async fn list_acp_sessions(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<Vec<AcpSessionSummary>> {
    let store = agent_team::AcpSessionStore::open(agent_team::AcpSessionStore::default_dir(
        aw_root(&state),
    ))
    .map_err(|e| crate::AppError::Other(e.to_string()))?;
    Ok(store
        .list()
        .map_err(|e| crate::AppError::Other(e.to_string()))?
        .into_iter()
        .map(|r| AcpSessionSummary {
            session_id: r.session_id,
            cwd: r.cwd.to_string_lossy().to_string(),
            owner: r.owner,
            updated_at: r.updated_at,
            history_length: r.history.len(),
        })
        .collect())
}

/// 读取某个 ACP 会话的历史消息
#[tauri::command]
pub async fn get_acp_session_history(
    session_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<Vec<AcpMessageView>> {
    let store = agent_team::AcpSessionStore::open(agent_team::AcpSessionStore::default_dir(
        aw_root(&state),
    ))
    .map_err(|e| crate::AppError::Other(e.to_string()))?;
    let record = store
        .load(&session_id)
        .map_err(|e| crate::AppError::Other(e.to_string()))?
        .ok_or_else(|| crate::AppError::Other(format!("ACP 会话不存在: {session_id}")))?;
    Ok(record
        .history
        .into_iter()
        .map(|m| AcpMessageView {
            role: m.role,
            content: m.content,
        })
        .collect())
}

/// 删除某个 ACP 会话记录
#[tauri::command]
pub async fn delete_acp_session(
    session_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<bool> {
    let store = agent_team::AcpSessionStore::open(agent_team::AcpSessionStore::default_dir(
        aw_root(&state),
    ))
    .map_err(|e| crate::AppError::Other(e.to_string()))?;
    store
        .delete(&session_id)
        .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 查看当前工作目录租约持有者（无租约返回 null）
#[tauri::command]
pub async fn get_workspace_lease(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<Option<agent_team::WorkspaceLease>> {
    let store = agent_team::WorkspaceLeaseStore::open(agent_team::WorkspaceLeaseStore::default_path(
        aw_root(&state),
    ))
    .map_err(|e| crate::AppError::Other(e.to_string()))?;
    store
        .current()
        .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 管理员强制释放工作目录租约（需 confirm=true；写入审计日志）
#[tauri::command]
pub async fn release_workspace_lease(
    confirm: bool,
    reason: Option<String>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<bool> {
    if !confirm {
        return Err(crate::AppError::Other(
            "强制释放租约需要显式确认（confirm=true）".to_string(),
        ));
    }
    let root = aw_root(&state);
    let store = agent_team::WorkspaceLeaseStore::open(agent_team::WorkspaceLeaseStore::default_path(
        &root,
    ))
    .map_err(|e| crate::AppError::Other(e.to_string()))?;
    if store
        .current()
        .map_err(|e| crate::AppError::Other(e.to_string()))?
        .is_none()
    {
        return Ok(false);
    }
    // 先以审计身份强制接管，再立即释放，让其他客户端可重新抢占
    let guard = store
        .force_takeover(
            "aw-desktop-admin".to_string(),
            "manual-release".to_string(),
            root,
            agent_team::DEFAULT_LEASE_TTL_SECS,
            reason,
        )
        .map_err(|e| crate::AppError::Other(e.to_string()))?;
    guard.release();
    Ok(true)
}

// ===== 桌面端 SQLite 会话 ↔ 独立 ACP 会话双向导入（§12） =====

/// 导入后的会话视图（前端可直接渲染并关联继续对话）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedSessionView {
    pub session_id: String,
    pub linked_acp_session_id: String,
    pub messages: Vec<AcpMessageView>,
}

/// 桌面端 SQLite 会话摘要
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopSessionSummary {
    pub session_id: String,
    pub title: String,
    pub employee_id: String,
    pub tags: Vec<String>,
    pub turn_count: usize,
}

fn desktop_session_store(state: &tauri::State<'_, crate::AppState>) -> AppResult<agent_team::SessionStore> {
    let path = agent_team::SessionStore::default_db_path(&aw_root(state));
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    agent_team::SessionStore::open(&path).map_err(|e| crate::AppError::Other(e.to_string()))
}

fn acp_dir(state: &tauri::State<'_, crate::AppState>) -> std::path::PathBuf {
    agent_team::AcpSessionStore::default_dir(aw_root(state))
}

fn to_message_views(messages: Vec<agent_team::BridgeMessage>) -> Vec<AcpMessageView> {
    messages
        .into_iter()
        .map(|m| AcpMessageView {
            role: m.role,
            content: m.content,
        })
        .collect()
}

/// 把独立 ACP 会话导入桌面端：写 SQLite + 派生 owner=aw-desktop 的关联会话，原会话不动
#[tauri::command]
pub async fn import_acp_session_to_desktop(
    session_id: String,
    owner: Option<String>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<ImportedSessionView> {
    let imported = agent_team::import_acp_session(
        &acp_dir(&state),
        &desktop_session_store(&state)?,
        &session_id,
        &aw_root(&state),
        owner.as_deref().unwrap_or("aw-desktop"),
    )
    .map_err(|e| crate::AppError::Other(e.to_string()))?;
    Ok(ImportedSessionView {
        session_id: imported.session_id,
        linked_acp_session_id: imported.linked_acp_session_id,
        messages: to_message_views(imported.messages),
    })
}

/// 列出桌面端 SQLite 会话（最近更新优先）
#[tauri::command]
pub async fn list_desktop_sessions(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<Vec<DesktopSessionSummary>> {
    let store = desktop_session_store(&state)?;
    Ok(store
        .list_recent(50)
        .map_err(|e| crate::AppError::Other(e.to_string()))?
        .into_iter()
        .map(|s| {
            let turn_count = s.turn_count();
            DesktopSessionSummary {
                session_id: s.session_id,
                title: s.title,
                employee_id: s.employee_id,
                tags: s.tags,
                turn_count,
            }
        })
        .collect())
}

/// 加载桌面端 SQLite 会话历史（含此前从 ACP 导入的会话）
#[tauri::command]
pub async fn load_desktop_session(
    session_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<ImportedSessionView> {
    let store = desktop_session_store(&state)?;
    let session = store
        .load(&session_id)
        .map_err(|e| crate::AppError::Other(e.to_string()))?
        .ok_or_else(|| crate::AppError::Other(format!("桌面会话不存在: {session_id}")))?;
    let linked = session_id.strip_prefix("acp:").unwrap_or("").to_string();
    let messages = agent_team::history_to_messages(
        &session
            .turns
            .iter()
            .map(agent_team::turn_to_llm_message)
            .collect::<Vec<_>>(),
    );
    Ok(ImportedSessionView {
        session_id,
        linked_acp_session_id: linked,
        messages: to_message_views(messages),
    })
}

/// 把当前聊天消息导出为 ACP 会话文件（供匹配 owner 的独立 ACP 进程 `session/load`）
#[tauri::command]
pub async fn export_chat_to_acp(
    messages: Vec<AcpMessageView>,
    owner: Option<String>,
    session_id: Option<String>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<AcpSessionSummary> {
    let owner = owner.unwrap_or_else(|| "aw-desktop".to_string());
    let records = messages
        .into_iter()
        .map(|m| agent_team::BridgeMessage {
            role: m.role,
            content: m.content,
        })
        .collect::<Vec<_>>();
    let rec = agent_team::export_messages_to_acp(
        &acp_dir(&state),
        &records,
        &aw_root(&state),
        &owner,
        session_id,
    )
    .map_err(|e| crate::AppError::Other(e.to_string()))?;
    Ok(AcpSessionSummary {
        session_id: rec.session_id,
        cwd: rec.cwd.to_string_lossy().to_string(),
        owner: rec.owner,
        updated_at: rec.updated_at,
        history_length: rec.history.len(),
    })
}

/// 把桌面端 SQLite 会话导出为 ACP 会话文件
#[tauri::command]
pub async fn export_desktop_session_to_acp(
    session_id: String,
    owner: Option<String>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<AcpSessionSummary> {
    let rec = agent_team::export_session_to_acp(
        &acp_dir(&state),
        &desktop_session_store(&state)?,
        &session_id,
        &aw_root(&state),
        owner.as_deref().unwrap_or("aw-desktop"),
    )
    .map_err(|e| crate::AppError::Other(e.to_string()))?;
    Ok(AcpSessionSummary {
        session_id: rec.session_id,
        cwd: rec.cwd.to_string_lossy().to_string(),
        owner: rec.owner,
        updated_at: rec.updated_at,
        history_length: rec.history.len(),
    })
}

// ===== 文件级 diff 合并与工作目录检查点（§12） =====

/// 保存当前工作目录为只读检查点（基线 / 客户端改动副本）
#[tauri::command]
pub async fn save_workspace_checkpoint(
    name: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<agent_team::CheckpointInfo> {
    agent_team::save_checkpoint(&aw_root(&state), &name)
        .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 列出工作目录检查点
#[tauri::command]
pub async fn list_workspace_checkpoints(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<Vec<agent_team::CheckpointInfo>> {
    agent_team::list_checkpoints(&aw_root(&state))
        .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 删除检查点
#[tauri::command]
pub async fn delete_workspace_checkpoint(
    name: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<bool> {
    agent_team::delete_checkpoint(&aw_root(&state), &name)
        .map_err(|e| crate::AppError::Other(e.to_string()))
}

fn merge_checkpoint_dirs(
    base_name: &str,
    theirs_name: &str,
    state: &tauri::State<'_, crate::AppState>,
) -> AppResult<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    let root = aw_root(state);
    let base = agent_team::checkpoint_path(&root, base_name)
        .map_err(|e| crate::AppError::Other(e.to_string()))?;
    let theirs = agent_team::checkpoint_path(&root, theirs_name)
        .map_err(|e| crate::AppError::Other(e.to_string()))?;
    if !base.is_dir() || !theirs.is_dir() {
        return Err(crate::AppError::Other(
            "基线与对方版本检查点都必须存在".to_string(),
        ));
    }
    Ok((base, root, theirs))
}

/// 预览三路合并（base / 当前工作目录 ours / theirs），不写任何文件
#[tauri::command]
pub async fn preview_file_merge(
    base_name: String,
    theirs_name: String,
    edits: Option<std::collections::BTreeMap<String, String>>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<agent_team::MergeReport> {
    let (base, ours, theirs) = merge_checkpoint_dirs(&base_name, &theirs_name, &state)?;
    agent_team::merge_directories_with_edits(
        &base,
        &ours,
        &theirs,
        &std::collections::BTreeMap::new(),
        &edits.unwrap_or_default(),
        false,
    )
    .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 应用三路合并到当前工作目录；resolutions 为逐文件策略（auto/ours/theirs/markers），
/// edits 为用户手工编辑后的最终内容（优先于策略）
#[tauri::command]
pub async fn apply_file_merge(
    base_name: String,
    theirs_name: String,
    resolutions: std::collections::BTreeMap<String, String>,
    edits: Option<std::collections::BTreeMap<String, String>>,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<agent_team::MergeReport> {
    let (base, ours, theirs) = merge_checkpoint_dirs(&base_name, &theirs_name, &state)?;
    let mut parsed = std::collections::BTreeMap::new();
    for (path, strategy) in resolutions {
        parsed.insert(path, agent_team::MergeStrategy::parse(&strategy)
            .map_err(|e| crate::AppError::Other(e.to_string()))?);
    }
    agent_team::merge_directories_with_edits(
        &base,
        &ours,
        &theirs,
        &parsed,
        &edits.unwrap_or_default(),
        true,
    )
    .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 从合并自动备份回滚当前工作目录（仅回滚备份清单中的受影响路径）
#[tauri::command]
pub async fn rollback_file_merge(
    backup_name: String,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<Vec<String>> {
    agent_team::rollback_merge_backup(&aw_root(&state), &backup_name)
        .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 读取执行层预算/超时设置（<root>/.aw/execution-settings.json）
#[tauri::command]
pub async fn get_execution_settings(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<agent_team::ExecutionSettings> {
    agent_team::ExecutionSettings::load(aw_root(&state))
        .map_err(|e| crate::AppError::Other(e.to_string()))
}

/// 保存执行层预算/超时设置（0 = 关闭裁剪 / 不限制超时）
#[tauri::command]
pub async fn set_execution_settings(
    settings: agent_team::ExecutionSettings,
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<agent_team::ExecutionSettings> {
    settings
        .save(aw_root(&state))
        .map_err(|e| crate::AppError::Other(e.to_string()))?;
    Ok(settings)
}
