// DAG 真实规划与执行分发（AW L2 执行层的编排粘合）
//
// 语义边界：
//   - Orchestrator 用 AW 自己的 LlmEngine 做任务拆解，不是把需求派给另一个 AI 协调者；
//   - DagExecutor 把 DagScheduler 的 AssignTask / RetryTask 动作交给内部 ExecutorAdapter
//     （Claude Code / OpenCode / Codex）执行，并把结果回写调度状态机；
//   - 协调、判停、验收写权威仍归 TK/PM，本模块只负责 AW 本地执行与回执。
//
// 设计：调度逻辑保持纯逻辑，执行器通过闭包注入，便于离线单测；
// 生产入口 `execute_step` 直接绑定 `ExecutorAdapter::run`。

use crate::dag::{Task, TaskDag};
use crate::error::{Result, TeamError};
use crate::executor::{ExecutorAdapter, ExecutorKind, ExecutorRequest, ExecutorResult};
use crate::orchestrator::{Orchestrator, OrchestratorConfig};
use crate::scheduler::{DagScheduler, ScheduleEvent, ScheduleAction};
use crate::team_template::Role;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use timeflow_ai::LlmEngine;

/// DAG 执行选项（执行后端 + 工作目录 + 模型端点）
#[derive(Debug, Clone)]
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
    /// 状态流转结果：Merged / Failed / Rejected
    pub transition: String,
    /// 执行输出或错误摘要
    pub output: String,
}

/// 使用 AW 已配置的 LlmEngine，由 Orchestrator 将需求拆分为真实 DAG
pub async fn plan_dag(
    engine: Box<dyn LlmEngine>,
    model: &str,
    requirement: &str,
    max_tasks: usize,
) -> Result<TaskDag> {
    let role = Role {
        id: "orchestrator".to_string(),
        name: "项目负责人".to_string(),
        description: "需求分析、任务拆分、DAG 生成".to_string(),
        model: model.to_string(),
        model_fallback: vec![],
        skills: vec!["planning".to_string()],
        knowledge: vec![],
        permissions: vec!["review".to_string()],
        system_prompt: None,
    };
    let config = OrchestratorConfig {
        workflow_id_prefix: "wf_llm_".to_string(),
        max_tasks,
        min_tasks: 1,
    };
    let orchestrator = Orchestrator::new(role, engine, model).with_config(config);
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
    // 每个任务独立分支上下文，避免误用其他任务状态
    req.extra_env
        .insert("AW_TASK_ID".to_string(), task.id.clone());
    req
}

/// 把执行结果回写调度状态机并生成回执
fn apply_result(
    scheduler: &mut DagScheduler,
    task_id: &str,
    branch: &str,
    assignee: &str,
    kind: &str,
    result: Result<ExecutorResult>,
) -> TaskExecutionRecord {
    let (success, exit_code, elapsed_ms, output, transition) = match result {
        Ok(res) if res.exit_code == Some(0) => {
            let _ = scheduler.handle_event(ScheduleEvent::TaskCompleted {
                task_id: task_id.to_string(),
                branch: branch.to_string(),
            });
            let _ = scheduler.handle_event(ScheduleEvent::TaskMerged {
                task_id: task_id.to_string(),
                snapshot_id: format!("exec-{task_id}"),
            });
            (true, Some(0), res.elapsed_ms, res.output, "Merged".to_string())
        }
        Ok(res) => {
            let err = format!("执行器退出码 {:?}", res.exit_code);
            let actions = scheduler
                .handle_event(ScheduleEvent::TaskFailed {
                    task_id: task_id.to_string(),
                    error: err.clone(),
                })
                .unwrap_or_default();
            let transition = if actions.iter().any(|a| matches!(a, ScheduleAction::RejectTask { .. })) {
                "Rejected"
            } else {
                "Failed"
            };
            (
                false,
                res.exit_code,
                res.elapsed_ms,
                res.output,
                transition.to_string(),
            )
        }
        Err(err) => {
            let msg = err.to_string();
            let actions = scheduler
                .handle_event(ScheduleEvent::TaskFailed {
                    task_id: task_id.to_string(),
                    error: msg.clone(),
                })
                .unwrap_or_default();
            let transition = if actions.iter().any(|a| matches!(a, ScheduleAction::RejectTask { .. })) {
                "Rejected"
            } else {
                "Failed"
            };
            (false, None, 0, msg, transition.to_string())
        }
    };
    TaskExecutionRecord {
        task_id: task_id.to_string(),
        title: scheduler
            .dag
            .get_task(task_id)
            .map(|t| t.title.clone())
            .unwrap_or_default(),
        assignee: assignee.to_string(),
        kind: kind.to_string(),
        success,
        exit_code,
        elapsed_ms,
        transition,
        output,
    }
}

/// 推进一步调度并执行所有就绪任务（可注入执行器，便于单测）
pub async fn execute_step_with<F, Fut>(
    scheduler: &mut DagScheduler,
    options: &DagExecutionOptions,
    mut runner: F,
) -> Result<Vec<TaskExecutionRecord>>
where
    F: FnMut(ExecutorRequest) -> Fut,
    Fut: Future<Output = Result<ExecutorResult>>,
{
    let actions = scheduler.step()?;
    let mut records = Vec::new();
    for action in actions {
        match action {
            ScheduleAction::AssignTask { task, branch, assignee } => {
                let req = build_request(&scheduler.dag, &task, options, &[]);
                let res = runner(req).await;
                records.push(apply_result(
                    scheduler,
                    &task.id,
                    &branch,
                    &assignee,
                    options.kind.label(),
                    res,
                ));
            }
            ScheduleAction::RetryTask { task_id, branch, errors } => {
                let task = scheduler
                    .dag
                    .get_task(&task_id)
                    .cloned()
                    .ok_or_else(|| TeamError::Config(format!("重试任务 '{task_id}' 不存在")))?;
                let assignee = task.assignee.clone();
                let req = build_request(&scheduler.dag, &task, options, &errors);
                let res = runner(req).await;
                records.push(apply_result(
                    scheduler,
                    &task_id,
                    &branch,
                    &assignee,
                    options.kind.label(),
                    res,
                ));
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

    fn sample_dag() -> TaskDag {
        let mut dag = TaskDag::new("wf_test", "实现并验证 hello");
        dag.add_task(Task::new("task-1", "创建 hello.txt", "backend"))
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
        }
    }

    #[tokio::test]
    async fn test_execute_step_runs_ready_task_and_advances_dag() {
        let mut scheduler = DagScheduler::new(sample_dag()).unwrap();
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let c = calls.clone();
        let records = execute_step_with(&mut scheduler, &options(), |req| {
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

        // 第二步执行依赖任务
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
}
