// agent-team: AI 团队协作引擎
// 设计文档: docs/AGENT-TEAM-DESIGN.md
//
// W7 M3.1: 团队模板 + 模型路由 + Agent 工作池
//   - D1 crate 初始化
//   - D2 团队模板定义（YAML 解析 + 角色结构）
//   - D3 模型路由层（主模型 + 备用 + 故障转移）
//   - D4 Agent 工作池（每角色一个 Worker）
//   - D5 桌面端团队配置 UI
//
// W8 M3.2: DAG 调度引擎
//   - D1 TaskDag 数据结构 + 依赖解析
//   - D2 DagScheduler 调度循环
//   - D3 任务状态机
//   - D4 共享上下文池
//   - D5 调度引擎单测 + 集成测试
//
// M4.0 D2-D7: AI 员工定义 + 流式输出 + ChatPanel + 交付物预览 + LLM Gateway
// M4.1 D1: 知识库系统（RAG 检索增强）
// M4.1 D2: 规则引擎（关键词 + 逻辑运算 + 5 种动作）
// M4.1 D3: 话术训练系统（Few-shot + LLM-as-Judge）
// M4.1 D4: 培训效果评估（EvalSuite + 批量跑测试集 + 基线对比）
// M4.1 D6: 云端备份（加密上传 + 多设备同步）
// M4.2 D1: 跨岗位协作（邮件式异步消息 + 工作流模板）
// M4.2 D2: 行业模板基础设施（加载 + 安装 + 版本 + 依赖）

#![warn(missing_docs)]

mod error;
mod team_template;
mod model_router;
mod agent_worker;
mod dag;
mod task_state;
mod scheduler;
mod context;
mod orchestrator;
mod coder;
mod retry;
mod employee;
mod stream;
mod knowledge;
mod rule;
mod speech;
mod evaluation;
mod sync;
mod collaboration;
mod template_loader;
mod template_market;
mod skill_market;
mod sandbox;
mod memory;
mod sessions;
mod skills_v2;
mod prompt_builder;
mod work_mode;
mod tool_provider;
mod team_knowledge;
mod profile_manager;
mod mcp_client;
mod security;
mod multi_entry;
mod agent_loop;
mod approval;
mod approval_policy;
mod acp;
mod acp_session;
mod executor;
mod dag_executor;
mod workspace_lease;
mod workspace_snapshot;
mod session_bridge;
mod file_merge;
mod context_budget;
mod execution_settings;
mod um_credentials;
mod um_oauth;

pub use error::{TeamError, Result};
pub use agent_loop::{AgentLoop, AgentLoopConfig, AgentLoopResult, CancelToken, EventEmitter};
pub use approval::{
    AllowAllApprover, ApprovalDecision, ApprovalRequest, ReadOnlyApprover, ToolApprover,
};
pub use approval_policy::{
    ApprovalPolicy, ApprovalPolicyStore, ApprovalRule, ApprovalScope, PolicyApprover,
    params_fingerprint,
};
pub use acp::{AcpConfig, serve, serve_stdio, trim_history};
pub use acp_session::{AcpSessionRecord, AcpSessionStore};
pub use session_bridge::{
    acp_to_session, append_turn_to_acp, export_messages_to_acp, export_session_to_acp,
    history_to_messages, import_acp_session, source_acp_id, llm_message_to_turn,
    messages_to_history, session_to_acp, turn_to_llm_message, BridgeMessage, ImportedSession,
};
pub use workspace_lease::{
    LeaseError, WorkspaceLease, WorkspaceLeaseGuard, WorkspaceLeaseStore, DEFAULT_LEASE_TTL_SECS,
};
pub use dag_executor::{
    DagExecutionOptions, DagReviewer, EventSink, OrchestratorReviewer, TaskExecutionRecord,
    build_request as build_dag_task_request, build_task_prompt,
    execute_step as execute_dag_step, execute_step_with as execute_dag_step_with,
    plan_dag,
};
pub use workspace_snapshot::{
    FileDiff, FileDiffStatus, FileFingerprint, WorkspaceDiff, WorkspaceSnapshot,
    MAX_DIFF_EVIDENCE_CHARS, MAX_SNAPSHOT_FILES,
};
pub use file_merge::{
    checkpoint_path, delete_checkpoint, list_checkpoints, merge_directories,
    merge_directories_with_edits, rollback_merge_backup, save_checkpoint, three_way_merge_lines,
    CheckpointInfo, FileMergeEntry, MergeReport, MergeStatus, MergeStrategy, MAX_MERGE_LINES,
    MAX_MERGE_FILE_BYTES,
};
pub use context_budget::{
    fit_history, history_chars, message_chars, sanitize_history, DEFAULT_MAX_HISTORY_CHARS,
};
pub use execution_settings::{
    ExecutionSettings, DEFAULT_ACP_HISTORY_CHARS, SETTINGS_FILE as EXECUTION_SETTINGS_FILE,
};
pub use um_credentials::{
    clear_session as clear_um_session, default_launcher_root, save_session as save_um_session,
    session_file_path, UmCredentialSource, UmCredentials, UmIdentityView,
};
pub use um_oauth::{
    build_authorize_url as build_um_authorize_url, build_client as build_um_http_client,
    exchange_code as exchange_um_code, fetch_userinfo as fetch_um_userinfo,
    generate_code_verifier, parse_token_response,
    parse_userinfo, pkce_s256, refresh_credentials as refresh_um_credentials,
    revoke_token as revoke_um_token, TokenGrant as UmTokenGrant, UmOAuthConfig,
};
pub use executor::{
    ExecutorAdapter, ExecutorKind, ExecutorRequest, ExecutorResult,
    ensure_within_root, find_executable,
};
pub use team_template::{
    TeamTemplate, TeamInfo, Role, RoleId,
    builtin_fullstack, builtin_backend, builtin_solo, builtin_templates,
};
pub use model_router::{
    ModelConfig, ModelRouter, ModelCaller, builtin_router,
};
pub use agent_worker::{
    AgentWorker, WorkerPool, WorkerState, WorkerStats, WorkerTaskResult,
};
pub use dag::{Task, TaskDag, TaskId};
pub use task_state::{TaskState, TaskStates, MAX_RETRIES};
pub use scheduler::{DagScheduler, ScheduleEvent, ScheduleAction};
pub use context::{
    SharedContext, ContextEntry, ContextCategory, AgentContext, Artifact, ArtifactType,
};
pub use orchestrator::{Orchestrator, OrchestratorConfig, extract_json, review_with_engine};
pub use coder::{Coder, CoderConfig, CodeArtifact, FileChange, FileAction};
pub use retry::{RetryPolicy, RetryExecutor, RetryResult, ErrorClassifier, ErrorKind};
pub use employee::{
    EmployeeDefinition, Example,
    builtin_customer_service, builtin_developer, builtin_assistant,
    builtin_education_teacher, builtin_sales_followup, builtin_finance_auditor,
    builtin_employees, builtin_by_id, builtin_general_employees, builtin_industry_employees,
};
pub use stream::{StreamEvent, ToolCallStatus, StreamCallback};
pub use knowledge::{
    KnowledgeSource, KnowledgeChunk, KnowledgeBase,
    TextChunker, DocumentParser, SensitiveFilter,
    KnowledgeStore, RagRetriever, RagResult,
    DEFAULT_CHUNK_SIZE, DEFAULT_CHUNK_OVERLAP,
    estimate_tokens, is_cjk_char,
};
pub use rule::{
    LogicOp, RuleCondition, RuleAction, Rule, RuleSet, RuleMatchResult,
    RuleEngine, EngineResult,
    builtin_finance_rules, builtin_education_rules, builtin_medical_rules,
    builtin_all_rules, builtin_by_industry,
};
pub use speech::{
    SpeechStyle, SpeechExample, SpeechConstraints, ConstraintCheckResult, ConstraintViolation,
    SpeechTraining, FewShotBuilder, ConstraintChecker, JudgeResult, SpeechJudge,
    builtin_customer_service_speech, builtin_finance_advisor_speech, builtin_medical_consult_speech,
    builtin_all_speech,
};
pub use evaluation::{
    EvalCase, EvalSuite, EvalResult, EvalReport, CategoryStat,
    BaselineComparison, CaseComparison, EvaluationRunner,
    builtin_customer_service_eval, builtin_finance_advisor_eval, builtin_medical_consult_eval,
    builtin_all_evals, builtin_eval_by_employee,
};
pub use sync::{
    SyncConfig, FileEntry, SyncManifest, SyncPackage, CryptoUtil,
    SyncClient, SyncResult, ManifestDiff,
};
pub use collaboration::{
    MessageId, AgentId, MessagePriority, MessageStatus, MessagePayload,
    AgentMessage, MessageBus,
    StepTrigger, StepAction, WorkflowStep, WorkflowTemplate,
    WorkflowStatus, WorkflowInstance, WorkflowRunner,
    builtin_marketing_workflow, builtin_complaint_workflow, builtin_sales_followup_workflow,
    builtin_workflows, builtin_workflow_by_id,
};
pub use template_loader::{
    TemplateManifest, TemplateFileEntry, TemplateFileGroup, TemplateDependency,
    TemplateLoader, TemplateInstallResult, TemplateInstallReport,
    TemplateVersion, TemplateVersionCompat,
    builtin_template_registry, builtin_template_by_id,
};
pub use template_market::{
    MarketId, AuthorId, PricingType, ReviewStatus,
    TemplateRating, RatingSummary,
    TemplateMarketEntry, TemplateSubmission,
    AutoReviewDimension, AutoReviewResult, ManualReviewResult,
    TemplateMarketplace,
};
pub use skill_market::{
    SkillId, ToolId, SkillCategory, SkillTool, ToolParameter,
    Skill, SkillMarket, SkillMarketStats,
    builtin_skills, builtin_skill_by_id,
    builtin_developer_skill, builtin_customer_service_skill,
};
pub use sandbox::{
    SandboxId, SandboxStatus, SandboxResources, SandboxImage, Sandbox,
    CommandWhitelist, CommandCheckResult, CommandResult,
    AuditLogEntry, AuditEvent, AuditLog,
    SandboxManager, SandboxManagerStats,
};
pub use memory::{MemoryLayer, MemoryKind, MemoryEntry, MemoryStore};
pub use sessions::{SessionRecord, TurnRecord, ToolCallTrace, SessionStore};
pub use skills_v2::{SkillManifest, SkillStep, SkillV2, SkillRegistry};
pub use prompt_builder::{PromptBuilder, PromptBudget, PromptLayer, PromptSection};
pub use work_mode::WorkMode;
pub use tool_provider::{
    ToolProvider, ToolProviderKind, ToolRequest, ToolResponse,
    EchoProvider, FileToolProvider, ToolRegistry,
};
pub use team_knowledge::{
    KnowledgeLayer, KnowledgeEntry, TeamKnowledge, TeamKnowledgeManager,
    ConflictResolution, KnowledgeSyncMode,
};
pub use profile_manager::{Profile, ProfileManager};
pub use mcp_client::{
    McpServerType, McpServerConfig, McpTool, McpClientState, McpClient,
};
pub use security::{
    SecurityLevel, SecurityCheckResult, SecurityChecker,
};
pub use multi_entry::{
    MultiEntry, MultiEntryRegistry, EntryKind,
};

/// 便捷函数：从内置模板 + 内置路由器创建 Worker 池
pub fn create_pool_from_builtin(template_name: &str) -> Result<WorkerPool<'static>> {
    // 注：此函数返回 'static 生命周期需要 Box::leak，实际使用时
    // 推荐显式管理 router 生命周期
    Err(TeamError::Other(
        format!("请显式创建 ModelRouter 并调用 WorkerPool::from_template。template_name={template_name}")
    ))
}
