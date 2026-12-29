// DAG 真实规划、执行分发与自动验收（AW L2 执行层的编排粘合）
//
// 语义边界：
//   - Orchestrator 用 AW 自己的 LlmEngine 做任务拆解与验收，不是把需求派给另一个 AI 协调者；
//   - DagExecutor 把 DagScheduler 的 AssignTask / RetryTask 动作交给内部 ExecutorAdapter
//     （Claude Code / OpenCode / Codex）执行，并把真实进度与结果回写调度状态机；
//   - 协调、判停、验收写权威仍归 TK/PM，本模块只负责 AW 本地执行与回执。
//
// 设计：调度逻辑保持纯逻辑，执行器/验收器/事件汇通过闭包或 trait 注入，便于离线单测；
// 生产入口 `execute_step` 直接绑定 `ExecutorAdapter::run` 与 `OrchestratorReviewer`。

use crate::coder::Coder;
use crate::context::AgentContext;
use crate::dag::{Task, TaskDag};
use crate::error::{Result, TeamError};
use crate::executor::{ExecutorAdapter, ExecutorKind, ExecutorRequest, ExecutorResult};
use crate::orchestrator::{Orchestrator, OrchestratorConfig, review_with_engine};
use crate::scheduler::{DagScheduler, ScheduleEvent, ScheduleAction};
use crate::stream::StreamEvent;
use crate::team_template::Role;
use crate::workspace_snapshot::WorkspaceSnapshot;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use timeflow_ai::LlmEngine;

/// 进度事件汇（桌面端把真实 StreamEvent 转发到 `agent_stream`）
pub type EventSink = Arc<dyn Fn(StreamEvent) + Send + Sync>;

/// DAG 任务验收器（由 AW 自有 LlmEngine 驱动 Orchestrator::review）
#[async_trait]
pub trait DagReviewer: Send + Sync {
    /// 返回 (是否通过, 反馈)
    async fn review(&self, task: &Task, artifact: &str) -> Result<(bool, String)>;
}

/// 基于 Orchestrator 的自动验收器
pub struct OrchestratorReviewer {
    engine: Box<dyn LlmEngine>,
    model: String,
}

impl OrchestratorReviewer {
    /// 创建自动验收器
    pub fn new(engine: Box<dyn LlmEngine>, model: impl Into<String>) -> Self {
        Self {
            engine,
            model: model.into(),
        }
    }
}

#[async_trait]
impl DagReviewer for OrchestratorReviewer {
    async fn review(&self, task: &Task, artifact: &str) -> Result<(bool, String)> {
        let system = if let Some(custom) = &orchestrator_role(&self.model).system_prompt {
            custom.clone()
        } else {
            "你是 AW 项目负责人，负责按验收标准严格判断任务产出是否达标。\n\
             第一行只输出 PASS 或 FAIL，第二行起给出具体反馈。".to_string()
        };
        let criteria = if task.acceptance_criteria.is_empty() {
            task.title.clone()
        } else {
            task.acceptance_criteria.clone()
        };
        review_with_engine(
            self.engine.as_ref(),
            &system,
            &task.title,
            &criteria,
            artifact,
        )
        .await
    }
}

/// 构造 Orchestrator 默认角色（规划与验收共用）
fn orchestrator_role(model: &str) -> Role {
    Role {
        id: "orchestrator".to_string(),
        name: "项目负责人".to_string(),
        description: "需求分析、任务拆分、DAG 生成与验收".to_string(),
        model: model.to_string(),
        model_fallback: vec![],
        skills: vec!["planning".to_string()],
        knowledge: vec![],
        permissions: vec!["review".to_string()],
        system_prompt: None,
    }
}

/// DAG 执行选项（执行后端 + 工作目录 + 模型端点 + 可选事件汇/验收器）
#[derive(Clone)]
pub struct DagExecutionOptions {
    /// 内部执行后端
    pub kind: ExecutorKind,
    /// 任务工作目录
    pub cwd: PathBuf,
    /// 本地 OpenAI 兼容端点
    pub base_url: String,
    /// 模型 ID
    pub model: String,
    /// 上下文窗口 token 数
    pub context_tokens: u32,
    /// 单任务超时秒数
    pub timeout_secs: u64,
    /// 附加环境变量
    pub extra_env: HashMap<String, String>,
    /// 真实进度事件汇（None 表示不发射）
    pub event_sink: Option<EventSink>,
    /// 自动验收器（None 表示执行成功即 Merged）
    pub reviewer: Option<Arc<dyn DagReviewer>>,
    /// 结构化代码产出执行器（Some 时优先用 Coder 生成 CodeArtifact 并 write_artifact 落盘）
    pub artifact_coder: Option<Arc<Coder>>,
    /// 是否采集工作目录文件快照作为验收证据
    pub capture_snapshot: bool,
}

impl std::fmt::Debug for DagExecutionOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DagExecutionOptions")
            .field("kind", &self.kind)
            .field("cwd", &self.cwd)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("context_tokens", &self.context_tokens)
            .field("timeout_secs", &self.timeout_secs)
            .field("extra_env_keys", &self.extra_env.keys().collect::<Vec<_>>())
            .field("has_event_sink", &self.event_sink.is_some())
            .field("has_reviewer", &self.reviewer.is_some())
            .field("has_artifact_coder", &self.artifact_coder.is_some())
            .field("capture_snapshot", &self.capture_snapshot)
            .finish()
    }
}

/// 单个任务的执行回执
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskExecutionRecord {
    /// 任务 ID
    pub task_id: String,
    /// 任务标题
    pub title: String,
    /// 负责角色
    pub assignee: String,
    /// 实际执行后端名
    pub kind: String,
    /// 是否成功
    pub success: bool,
    /// 退出码（超时为 None）
    pub exit_code: Option<i32>,
    /// 耗时（毫秒）
    pub elapsed_ms: u64,
    /// 状态流转结果：Merged / Failed / Rejected / VerifyFailed
    pub transition: String,
    /// 执行输出或错误摘要
    pub output: String,
    /// 本任务期间工作目录内发生变动的文件（快照 diff）
    #[serde(default)]
    pub files_changed: Vec<String>,
}

/// 使用 AW 已配置的 LlmEngine，由 Orchestrator 将需求拆分为真实 DAG
pub async fn plan_dag(
    engine: Box<dyn LlmEngine>,
    model: &str,
    requirement: &str,
    max_tasks: usize,
) -> Result<TaskDag> {
    let config = OrchestratorConfig {
        workflow_id_prefix: "wf_llm_".to_string(),
        max_tasks,
        min_tasks: 1,
    };
    let orchestrator = Orchestrator::new(orchestrator_role(model), engine, model).with_config(config);
    orchestrator.plan(requirement).await
}

/// 构造单个任务的执行提示词
pub fn build_task_prompt(dag: &TaskDag, task: &Task, options: &DagExecutionOptions, errors: &[String]) -> String {
    let mut prompt = format!(
        "你是 AW 内部执行后端，正在执行工作流中的一个任务。\n\n\
         ## 上下文\n\
         - 原始需求：{}\n\
         - 任务 ID：{}\n\
         - 任务标题：{}\n\
         - 负责角色：{}\n\
         - 工作目录：{}\n\
         - 任务说明：{}\n\
         - 验收标准：{}\n\n\
         ## 约束\n\
         - 只完成本任务范围内的改动，不要修改任务外文件，不要执行 git commit/push。\n\
         - 尽量用最少的轮次完成，并在末尾简要说明改动与验证结果。",
        dag.requirement,
        task.id,
        task.title,
        task.assignee,
        options.cwd.display(),
        if task.description.is_empty() { "（无）" } else { &task.description },
        if task.acceptance_criteria.is_empty() { "（无）" } else { &task.acceptance_criteria },
    );
    if !errors.is_empty() {
        prompt.push_str("\n\n## 上次失败原因（请修复后重试）\n");
        for e in errors {
            prompt.push_str(&format!("- {e}\n"));
        }
    }
    prompt
}

/// 构造单个任务的 ExecutorRequest
pub fn build_request(
    dag: &TaskDag,
    task: &Task,
    options: &DagExecutionOptions,
    errors: &[String],
) -> ExecutorRequest {
    let mut req = ExecutorRequest {
        kind: options.kind,
        prompt: build_task_prompt(dag, task, options, errors),
        cwd: options.cwd.clone(),
        base_url: options.base_url.clone(),
        model: options.model.clone(),
        context_tokens: options.context_tokens,
        timeout_secs: options.timeout_secs,
        extra_env: options.extra_env.clone(),
    };
    req.extra_env
        .insert("AW_TASK_ID".to_string(), task.id.clone());
    req
}

fn emit_progress(options: &DagExecutionOptions, workflow_id: &str, task: &Task, state: &str, percent: u8) {
    if let Some(sink) = &options.event_sink {
        sink(StreamEvent::progress(
            workflow_id,
            &task.id,
            &task.title,
            state,
            percent,
        ));
    }
}

fn mark_failed(
    scheduler: &mut DagScheduler,
    task_id: &str,
    error: &str,
) -> String {
    let actions = scheduler
        .handle_event(ScheduleEvent::TaskFailed {
            task_id: task_id.to_string(),
            error: error.to_string(),
        })
        .unwrap_or_default();
    if actions.iter().any(|a| matches!(a, ScheduleAction::RejectTask { .. })) {
        "Rejected"
    } else {
        "Failed"
    }
    .to_string()
}

/// 单次任务执行尝试：优先走 Coder 结构化 CodeArtifact 落盘，否则走 CLI 执行后端
async fn run_task_attempt<F, Fut>(
    dag: &TaskDag,
    options: &DagExecutionOptions,
    task: &Task,
    errors: &[String],
    runner: &mut F,
) -> Result<ExecutorResult>
where
    F: FnMut(ExecutorRequest) -> Fut,
    Fut: Future<Output = Result<ExecutorResult>>,
{
    if let Some(coder) = &options.artifact_coder {
        let started = Instant::now();
        let context = AgentContext::default();
        let artifact = if errors.is_empty() {
            coder.execute(task, &context).await?
        } else {
            coder.retry_with_errors(task, &context, errors).await?
        };
        let paths = coder.write_artifact(&artifact, &options.cwd)?;
        let mut output = format!("Coder 产出：{}\n", artifact.summary);
        if !paths.is_empty() {
            output.push_str("落盘文件：\n");
            for path in &paths {
                output.push_str(&format!("- {}\n", path.display()));
            }
        }
        return Ok(ExecutorResult {
            kind: "coder".to_string(),
            output,
            exit_code: Some(0),
            elapsed_ms: started.elapsed().as_millis() as u64,
            command: "Coder::write_artifact".to_string(),
        });
    }
    runner(build_request(dag, task, options, errors)).await
}

/// 把执行结果、工作目录文件快照、自动验收与真实进度回写调度状态机并生成回执
async fn apply_result<F, Fut>(
    scheduler: &mut DagScheduler,
    options: &DagExecutionOptions,
    task: &Task,
    branch: &str,
    assignee: &str,
    initial_errors: &[String],
    runner: &mut F,
) -> TaskExecutionRecord
where
    F: FnMut(ExecutorRequest) -> Fut,
    Fut: Future<Output = Result<ExecutorResult>>,
{
    let wf_id = scheduler.dag.workflow_id.clone();
    let backend_label = if options.artifact_coder.is_some() {
        "coder".to_string()
    } else {
        options.kind.label().to_string()
    };
    emit_progress(options, &wf_id, task, "Running", 30);

    let mut errors: Vec<String> = initial_errors.to_vec();
    let mut attempt = 0usize;

    loop {
        let before = if options.capture_snapshot {
            Some(WorkspaceSnapshot::capture(&options.cwd))
        } else {
            None
        };
        let current = run_task_attempt(&scheduler.dag, options, task, &errors, runner).await;

        match current {
            Ok(mut res) => {
                let diff = before
                    .map(|b| b.diff(&WorkspaceSnapshot::capture(&options.cwd), &options.cwd));
                let files_changed = diff.as_ref().map(|d| d.paths()).unwrap_or_default();
                if !files_changed.is_empty() {
                    res.output
                        .push_str(&format!("\n\n[文件快照] {}", files_changed.join(", ")));
                }
                let evidence = match &diff {
                    Some(d) => format!("{}\n\n{}", res.output, d.render_evidence()),
                    None => res.output.clone(),
                };

                if res.exit_code == Some(0) {
                    emit_progress(options, &wf_id, task, "Verifying", 80);
                    let _ = scheduler.handle_event(ScheduleEvent::TaskCompleted {
                        task_id: task.id.clone(),
                        branch: branch.to_string(),
                    });

                    if let Some(reviewer) = &options.reviewer {
                        match reviewer.review(task, &evidence).await {
                            Ok((true, _)) => {
                                let _ = scheduler.handle_event(ScheduleEvent::TaskMerged {
                                    task_id: task.id.clone(),
                                    snapshot_id: format!("exec-{}", task.id),
                                });
                                emit_progress(options, &wf_id, task, "Merged", 100);
                                return TaskExecutionRecord {
                                    task_id: task.id.clone(),
                                    title: task.title.clone(),
                                    assignee: assignee.to_string(),
                                    kind: backend_label,
                                    success: true,
                                    exit_code: Some(0),
                                    elapsed_ms: res.elapsed_ms,
                                    transition: "Merged".to_string(),
                                    output: res.output,
                                    files_changed,
                                };
                            }
                            Ok((false, feedback)) => {
                                let feedback = if feedback.is_empty() {
                                    "自动验收未通过".to_string()
                                } else {
                                    feedback
                                };
                                let actions = scheduler
                                    .handle_event(ScheduleEvent::TaskVerifyFailed {
                                        task_id: task.id.clone(),
                                        errors: vec![feedback.clone()],
                                    })
                                    .unwrap_or_default();
                                let can_retry = attempt < 1
                                    && actions.iter().any(|a| matches!(a, ScheduleAction::RetryTask { .. }));
                                if can_retry {
                                    attempt += 1;
                                    errors.push(feedback.clone());
                                    if let Err(e) = scheduler.retry_task(&task.id, assignee, branch) {
                                        let transition = mark_failed(scheduler, &task.id, &e.to_string());
                                        emit_progress(options, &wf_id, task, &transition, 100);
                                        return TaskExecutionRecord {
                                            task_id: task.id.clone(),
                                            title: task.title.clone(),
                                            assignee: assignee.to_string(),
                                            kind: backend_label,
                                            success: false,
                                            exit_code: Some(0),
                                            elapsed_ms: res.elapsed_ms,
                                            transition,
                                            output: e.to_string(),
                                            files_changed,
                                        };
                                    }
                                    emit_progress(options, &wf_id, task, "Running", 45);
                                    continue;
                                }
                                let transition = if actions.iter().any(|a| matches!(a, ScheduleAction::RejectTask { .. })) {
                                    "Rejected"
                                } else {
                                    "VerifyFailed"
                                };
                                emit_progress(options, &wf_id, task, transition, 100);
                                return TaskExecutionRecord {
                                    task_id: task.id.clone(),
                                    title: task.title.clone(),
                                    assignee: assignee.to_string(),
                                    kind: backend_label,
                                    success: false,
                                    exit_code: Some(0),
                                    elapsed_ms: res.elapsed_ms,
                                    transition: transition.to_string(),
                                    output: format!("自动验收失败：{feedback}\n\n执行输出：\n{}", evidence),
                                    files_changed,
                                };
                            }
                            Err(e) => {
                                let msg = format!("自动验收调用失败：{e}");
                                let transition = mark_failed(scheduler, &task.id, &msg);
                                emit_progress(options, &wf_id, task, &transition, 100);
                                return TaskExecutionRecord {
                                    task_id: task.id.clone(),
                                    title: task.title.clone(),
                                    assignee: assignee.to_string(),
                                    kind: backend_label,
                                    success: false,
                                    exit_code: Some(0),
                                    elapsed_ms: res.elapsed_ms,
                                    transition,
                                    output: msg,
                                    files_changed,
                                };
                            }
                        }
                    }

                    let _ = scheduler.handle_event(ScheduleEvent::TaskMerged {
                        task_id: task.id.clone(),
                        snapshot_id: format!("exec-{}", task.id),
                    });
                    emit_progress(options, &wf_id, task, "Merged", 100);
                    return TaskExecutionRecord {
                        task_id: task.id.clone(),
                        title: task.title.clone(),
                        assignee: assignee.to_string(),
                        kind: backend_label,
                        success: true,
                        exit_code: Some(0),
                        elapsed_ms: res.elapsed_ms,
                        transition: "Merged".to_string(),
                        output: res.output,
                        files_changed,
                    };
                }

                let err = format!("执行器退出码 {:?}", res.exit_code);
                let transition = mark_failed(scheduler, &task.id, &err);
                emit_progress(options, &wf_id, task, &transition, 100);
                return TaskExecutionRecord {
                    task_id: task.id.clone(),
                    title: task.title.clone(),
                    assignee: assignee.to_string(),
                    kind: backend_label,
                    success: false,
                    exit_code: res.exit_code,
                    elapsed_ms: res.elapsed_ms,
                    transition,
                    output: res.output,
                    files_changed,
                };
            }
            Err(err) => {
                let msg = err.to_string();
                let transition = mark_failed(scheduler, &task.id, &msg);
                emit_progress(options, &wf_id, task, &transition, 100);
                return TaskExecutionRecord {
                    task_id: task.id.clone(),
                    title: task.title.clone(),
                    assignee: assignee.to_string(),
                    kind: backend_label,
                    success: false,
                    exit_code: None,
                    elapsed_ms: 0,
                    transition,
                    output: msg,
                    files_changed: vec![],
                };
            }
        }
    }
}

/// 推进一步调度并执行所有就绪任务（可注入执行器，便于单测）
pub async fn execute_step_with<F, Fut>(
    scheduler: &mut DagScheduler,
    options: &DagExecutionOptions,
    runner: F,
) -> Result<Vec<TaskExecutionRecord>>
where
    F: FnMut(ExecutorRequest) -> Fut,
    Fut: Future<Output = Result<ExecutorResult>>,
{
    let mut runner = runner;
    let actions = scheduler.step()?;
    let mut records = Vec::new();
    for action in actions {
        match action {
            ScheduleAction::AssignTask { task, branch, assignee } => {
                records.push(
                    apply_result(scheduler, options, &task, &branch, &assignee, &[], &mut runner).await,
                );
            }
            ScheduleAction::RetryTask { task_id, branch, errors } => {
                let task = scheduler
                    .dag
                    .get_task(&task_id)
                    .cloned()
                    .ok_or_else(|| TeamError::Config(format!("重试任务 '{task_id}' 不存在")))?;
                let assignee = task.assignee.clone();
                records.push(
                    apply_result(scheduler, options, &task, &branch, &assignee, &errors, &mut runner).await,
                );
            }
            ScheduleAction::RejectTask { task_id, reason } => {
                let task = scheduler.dag.get_task(&task_id);
                records.push(TaskExecutionRecord {
                    task_id: task_id.clone(),
                    title: task.map(|t| t.title.clone()).unwrap_or_default(),
                    assignee: task.map(|t| t.assignee.clone()).unwrap_or_default(),
                    kind: options.kind.label().to_string(),
                    success: false,
                    exit_code: None,
                    elapsed_ms: 0,
                    transition: "Rejected".to_string(),
                    output: reason,
                    files_changed: vec![],
                });
            }
        }
    }
    Ok(records)
}

/// 生产入口：调用内部 ExecutorAdapter 执行就绪任务
pub async fn execute_step(
    scheduler: &mut DagScheduler,
    options: &DagExecutionOptions,
) -> Result<Vec<TaskExecutionRecord>> {
    execute_step_with(scheduler, options, |req| ExecutorAdapter::run(req)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn sample_dag() -> TaskDag {
        let mut dag = TaskDag::new("wf_test", "实现并验证 hello");
        dag.add_task(
            Task::new("task-1", "创建 hello.txt", "backend")
                .with_acceptance("输出包含 created"),
        )
        .unwrap();
        dag.add_task(
            Task::new("task-2", "验证 hello.txt", "tester")
                .with_dependencies(vec!["task-1".to_string()]),
        )
        .unwrap();
        dag
    }

    fn options() -> DagExecutionOptions {
        DagExecutionOptions {
            kind: ExecutorKind::ClaudeCode,
            cwd: PathBuf::from("."),
            base_url: "http://127.0.0.1:18080/v1".to_string(),
            model: "qwen4-35b-a3b-ud-q4_k_xl".to_string(),
            context_tokens: 32768,
            timeout_secs: 60,
            extra_env: HashMap::new(),
            event_sink: None,
            reviewer: None,
            artifact_coder: None,
            capture_snapshot: false,
        }
    }

    struct MockReviewer {
        passes: Mutex<Vec<bool>>,
        evidences: Mutex<Vec<String>>,
    }

    impl MockReviewer {
        fn new(passes: Vec<bool>) -> Self {
            Self {
                passes: Mutex::new(passes),
                evidences: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl DagReviewer for MockReviewer {
        async fn review(&self, _task: &Task, artifact: &str) -> Result<(bool, String)> {
            self.evidences.lock().unwrap().push(artifact.to_string());
            let pass = self.passes.lock().unwrap().remove(0);
            Ok((pass, "验收反馈".to_string()))
        }
    }

    #[tokio::test]
    async fn test_execute_step_runs_ready_task_and_advances_dag() {
        let mut scheduler = DagScheduler::new(sample_dag()).unwrap();
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut opts = options();
        let c = calls.clone();
        let e = events.clone();
        opts.event_sink = Some(Arc::new(move |evt| {
            if let StreamEvent::Progress { new_state, .. } = evt {
                e.lock().unwrap().push(new_state);
            }
        }));

        let records = execute_step_with(&mut scheduler, &opts, |req| {
            let c = c.clone();
            async move {
                c.lock().unwrap().push(req.prompt.clone());
                Ok(ExecutorResult {
                    kind: "claude".to_string(),
                    output: "created hello.txt".to_string(),
                    exit_code: Some(0),
                    elapsed_ms: 1234,
                    command: "claude -p".to_string(),
                })
            }
        })
        .await
        .unwrap();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].task_id, "task-1");
        assert!(records[0].success);
        assert_eq!(records[0].transition, "Merged");
        assert_eq!(scheduler.progress(), (1, 2));
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(calls.lock().unwrap()[0].contains("创建 hello.txt"));
        assert_eq!(*events.lock().unwrap(), vec!["Running", "Verifying", "Merged"]);

        let records2 = execute_step_with(&mut scheduler, &options(), |_req| async move {
            Ok(ExecutorResult {
                kind: "claude".to_string(),
                output: "verified".to_string(),
                exit_code: Some(0),
                elapsed_ms: 900,
                command: "claude -p".to_string(),
            })
        })
        .await
        .unwrap();
        assert_eq!(records2.len(), 1);
        assert_eq!(records2[0].task_id, "task-2");
        assert!(scheduler.is_finished());
        assert_eq!(scheduler.progress(), (2, 2));
    }

    #[tokio::test]
    async fn test_execute_step_marks_failure() {
        let mut scheduler = DagScheduler::new(sample_dag()).unwrap();
        let records = execute_step_with(&mut scheduler, &options(), |_req| async move {
            Ok(ExecutorResult {
                kind: "claude".to_string(),
                output: "boom".to_string(),
                exit_code: Some(1),
                elapsed_ms: 50,
                command: "claude -p".to_string(),
            })
        })
        .await
        .unwrap();
        assert_eq!(records.len(), 1);
        assert!(!records[0].success);
        assert_eq!(records[0].transition, "Failed");
        assert_eq!(scheduler.progress(), (0, 2));
    }

    #[tokio::test]
    async fn test_reviewer_pass_and_retry_then_pass() {
        let mut scheduler = DagScheduler::new(sample_dag()).unwrap();
        let mut opts = options();
        opts.reviewer = Some(Arc::new(MockReviewer::new(vec![false, true])));
        let calls = Arc::new(Mutex::new(0usize));
        let c = calls.clone();
        let records = execute_step_with(&mut scheduler, &opts, |req| {
            let c = c.clone();
            async move {
                *c.lock().unwrap() += 1;
                Ok(ExecutorResult {
                    kind: "claude".to_string(),
                    output: format!("attempt {} output", req.prompt.matches("上次失败原因").count() + 1),
                    exit_code: Some(0),
                    elapsed_ms: 100,
                    command: "claude -p".to_string(),
                })
            }
        })
        .await
        .unwrap();
        assert_eq!(records.len(), 1);
        assert!(records[0].success);
        assert_eq!(records[0].transition, "Merged");
        assert_eq!(scheduler.progress(), (1, 2));
        assert_eq!(*calls.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn test_reviewer_failure_marks_verify_failed() {
        let mut scheduler = DagScheduler::new(sample_dag()).unwrap();
        let mut opts = options();
        opts.reviewer = Some(Arc::new(MockReviewer::new(vec![false, false])));
        let records = execute_step_with(&mut scheduler, &opts, |_req| async move {
            Ok(ExecutorResult {
                kind: "claude".to_string(),
                output: "bad".to_string(),
                exit_code: Some(0),
                elapsed_ms: 100,
                command: "claude -p".to_string(),
            })
        })
        .await
        .unwrap();
        assert!(!records[0].success);
        assert_eq!(records[0].transition, "VerifyFailed");
        assert!(records[0].output.contains("自动验收失败"));
    }

    #[tokio::test]
    async fn test_snapshot_evidence_passed_to_reviewer() {
        let dir = tempfile::tempdir().unwrap();
        let mut scheduler = DagScheduler::new(sample_dag()).unwrap();
        let mut opts = options();
        opts.cwd = dir.path().to_path_buf();
        opts.capture_snapshot = true;
        let reviewer = Arc::new(MockReviewer::new(vec![true]));
        opts.reviewer = Some(reviewer.clone());

        let cwd = opts.cwd.clone();
        let records = execute_step_with(&mut scheduler, &opts, move |_req| {
            let cwd = cwd.clone();
            async move {
                std::fs::write(cwd.join("hello.txt"), "ok").unwrap();
                Ok(ExecutorResult {
                    kind: "claude".to_string(),
                    output: "created hello.txt".to_string(),
                    exit_code: Some(0),
                    elapsed_ms: 100,
                    command: "claude -p".to_string(),
                })
            }
        })
        .await
        .unwrap();

        assert!(records[0].success);
        assert_eq!(records[0].files_changed, vec!["hello.txt".to_string()]);
        assert!(records[0].output.contains("[文件快照] hello.txt"));
        let evidence = &reviewer.evidences.lock().unwrap()[0];
        assert!(evidence.contains("A hello.txt"));
        assert!(evidence.contains("ok"));
    }

    #[tokio::test]
    async fn test_coder_artifact_execution_writes_files_and_supplies_snapshot() {
        use crate::team_template::Role;
        use timeflow_ai::MockEngine;

        let dir = tempfile::tempdir().unwrap();
        let mut scheduler = DagScheduler::new(sample_dag()).unwrap();
        let mut opts = options();
        opts.cwd = dir.path().to_path_buf();
        opts.capture_snapshot = true;
        let response = r#"{
            "files": [{"path": "src/hello.txt", "content": "ok", "action": "create"}],
            "summary": "创建了 hello.txt",
            "commit_message": "feat: create hello"
        }"#;
        let role = Role {
            id: "coder".to_string(),
            name: "代码工程师".to_string(),
            description: "测试".to_string(),
            model: "mock".to_string(),
            model_fallback: vec![],
            skills: vec![],
            knowledge: vec![],
            permissions: vec!["write_code".to_string()],
            system_prompt: None,
        };
        opts.artifact_coder = Some(Arc::new(Coder::new(
            role,
            Box::new(MockEngine::new(response)),
            "mock",
        )));
        let reviewer = Arc::new(MockReviewer::new(vec![true]));
        opts.reviewer = Some(reviewer.clone());

        let calls = Arc::new(Mutex::new(0usize));
        let c = calls.clone();
        let records = execute_step_with(&mut scheduler, &opts, move |_req| {
            let c = c.clone();
            async move {
                *c.lock().unwrap() += 1;
                unreachable!("artifact_coder 存在时不应调用 CLI 执行器")
            }
        })
        .await
        .unwrap();

        assert_eq!(*calls.lock().unwrap(), 0);
        assert_eq!(std::fs::read_to_string(dir.path().join("src/hello.txt")).unwrap(), "ok");
        assert!(records[0].success);
        assert_eq!(records[0].kind, "coder");
        assert_eq!(records[0].files_changed, vec!["src/hello.txt".to_string()]);
        let evidence = &reviewer.evidences.lock().unwrap()[0];
        assert!(evidence.contains("A src/hello.txt"));
        assert!(evidence.contains("ok"));
    }
}
