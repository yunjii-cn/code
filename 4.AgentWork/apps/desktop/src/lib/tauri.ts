// Tauri 后端命令封装
// 前端通过这些函数调用 Rust 后端

import { invoke } from "@tauri-apps/api/core";

// ===== 类型定义 =====

export interface SnapshotSummary {
  id: string;
  timestamp: string;
  message: string;
  snapshot_type: "wip" | "progress" | "candidate" | "release";
  build_status: "green" | "yellow" | "red" | "unknown";
  author: string;
}

export interface FileChange {
  path: string;
  status: "added" | "modified" | "deleted";
  additions: number;
  deletions: number;
}

export interface SnapshotDetail {
  id: string;
  parent_id: string | null;
  timestamp: string;
  message: string;
  ai_summary: string | null;
  snapshot_type: "wip" | "progress" | "candidate" | "release";
  build_status: "green" | "yellow" | "red" | "unknown";
  author: string;
  files_changed: FileChange[];
}

export interface AppInfo {
  name: string;
  version: string;
  description: string;
}

export interface SystemInfo {
  os: string;
  arch: string;
  cpu_count: number;
  total_memory: number;
}

export interface BranchInfo {
  name: string;
  head: string;
  created_at: string;
  is_current: boolean;
}

export interface WatcherStatus {
  running: boolean;
  repo_path: string;
}

export interface GitStatusInfo {
  mode: "stealth" | "sync" | "release";
  initialized: boolean;
  current_branch: string | null;
  remote_url: string | null;
  last_commit: string | null;
  unpushed_commits: number;
}

export interface AiConfigInfo {
  provider: "openai" | "ollama" | "mock" | "mf";
  base_url: string;
  model: string;
  has_api_key: boolean;
  max_tokens: number;
  temperature: number;
  enabled: boolean;
}

// ===== 命令调用 =====

export async function getAppInfo(): Promise<AppInfo> {
  return invoke<AppInfo>("get_app_info");
}

export async function getSystemInfo(): Promise<SystemInfo> {
  return invoke<SystemInfo>("get_system_info");
}

/// 获取默认仓库路径
export async function getDefaultRepoPath(): Promise<string> {
  return invoke<string>("get_default_repo_path");
}

/// 在系统资源管理器中打开文件夹
export async function openFolder(path: string): Promise<void> {
  return invoke<void>("open_folder", { path });
}

/// 导出诊断日志包（返回 JSON 文件路径）
export async function exportLogs(): Promise<string> {
  return invoke<string>("export_logs");
}

// ===== TimeFlow 仓库命令 =====

export async function initRepository(path: string): Promise<string> {
  return invoke<string>("init_repository", { path });
}

export async function listSnapshots(limit?: number): Promise<SnapshotSummary[]> {
  return invoke<SnapshotSummary[]>("list_snapshots", { limit });
}

export async function getSnapshotDetail(id: string): Promise<SnapshotDetail> {
  return invoke<SnapshotDetail>("get_snapshot_detail", { id });
}

export async function createSnapshot(message?: string): Promise<string> {
  return invoke<string>("create_snapshot", { message });
}

export async function rollbackSnapshot(id: string): Promise<string> {
  return invoke<string>("rollback_snapshot", { id });
}

export async function diffSnapshots(from: string, to: string): Promise<FileChange[]> {
  return invoke<FileChange[]>("diff_snapshots", { from, to });
}

// ===== 分支命令 =====

export async function listBranches(): Promise<BranchInfo[]> {
  return invoke<BranchInfo[]>("list_branches");
}

export async function currentBranch(): Promise<string> {
  return invoke<string>("current_branch");
}

export async function createBranch(name: string, from?: string): Promise<string> {
  return invoke<string>("create_branch", { name, from });
}

export async function switchBranch(name: string): Promise<void> {
  return invoke<void>("switch_branch", { name });
}

export async function deleteBranch(name: string): Promise<void> {
  return invoke<void>("delete_branch", { name });
}

// ===== 文件监控命令 =====

export async function startWatcher(debounceSecs?: number): Promise<string> {
  return invoke<string>("start_watcher", { debounceSecs });
}

export async function stopWatcher(): Promise<void> {
  return invoke<void>("stop_watcher");
}

export async function watcherStatus(): Promise<WatcherStatus> {
  return invoke<WatcherStatus>("watcher_status");
}

// ===== Git 兼容层命令 =====

export async function getGitMode(): Promise<string> {
  return invoke<string>("get_git_mode");
}

export async function setGitMode(mode: "stealth" | "sync" | "release"): Promise<string> {
  return invoke<string>("set_git_mode", { mode });
}

export async function getGitStatus(): Promise<GitStatusInfo> {
  return invoke<GitStatusInfo>("get_git_status");
}

export async function gitPush(): Promise<string> {
  return invoke<string>("git_push");
}

export async function initGitRepo(remoteUrl?: string): Promise<string> {
  return invoke<string>("init_git_repo", { remoteUrl });
}

// ===== AI 命令（W5 M2.1）=====

export async function getAiConfig(): Promise<AiConfigInfo> {
  return invoke<AiConfigInfo>("get_ai_config");
}

export async function setAiConfig(params: {
  provider: string;
  base_url?: string;
  api_key?: string;
  model?: string;
  max_tokens?: number;
  temperature?: number;
  enabled?: boolean;
}): Promise<string> {
  return invoke<string>("set_ai_config", params);
}

export async function setAiEnabled(enabled: boolean): Promise<void> {
  return invoke<void>("set_ai_enabled", { enabled });
}

export async function generateCommitMsg(snapshotId: string): Promise<string> {
  return invoke<string>("generate_commit_msg", { snapshotId });
}

// ===== AI 语义搜索 + 候选版本（W6 M2.2）=====

export interface SearchResultInfo {
  snapshot_id: string;
  score: number;
  message: string;
  timestamp: string;
  snapshot_type: string;
}

export interface CandidateScoreInfo {
  snapshot_id: string;
  score: number;
  build_score: number;
  scale_score: number;
  diversity_score: number;
  message_score: number;
  recommended_type: string;
  reason: string;
  message: string;
  timestamp: string;
}

export async function semanticSearch(
  query: string,
  limit?: number
): Promise<SearchResultInfo[]> {
  return invoke<SearchResultInfo[]>("semantic_search", { query, limit });
}

export async function detectCandidates(): Promise<CandidateScoreInfo[]> {
  return invoke<CandidateScoreInfo[]>("detect_candidates");
}

export async function classifySnapshot(snapshotId: string): Promise<string> {
  return invoke<string>("classify_snapshot", { snapshotId });
}

// ===== 团队管理（W7 M3.1）=====

export interface TeamTemplateInfo {
  name: string;
  team_name: string;
  description: string;
  role_count: number;
  role_ids: string[];
}

export interface RoleInfo {
  id: string;
  name: string;
  description: string;
  model: string;
  model_fallback: string[];
  skills: string[];
  permissions: string[];
}

export interface ModelInfo {
  id: string;
  provider: string;
  base_url: string;
  model_name: string;
  has_api_key: boolean;
}

export interface WorkerInfo {
  role_id: string;
  role_name: string;
  state: string;
  current_model: string;
  tasks_completed: number;
  tasks_failed: number;
  last_error: string | null;
}

export async function listTeamTemplates(): Promise<TeamTemplateInfo[]> {
  return invoke<TeamTemplateInfo[]>("list_team_templates");
}

export async function loadTeamTemplate(name: string): Promise<string> {
  return invoke<string>("load_team_template", { name });
}

export async function getTeamConfig(): Promise<RoleInfo[]> {
  return invoke<RoleInfo[]>("get_team_config");
}

export async function listModels(): Promise<ModelInfo[]> {
  return invoke<ModelInfo[]>("list_models");
}

export async function registerModel(params: {
  id: string;
  provider: string;
  base_url: string;
  api_key?: string;
  model_name: string;
}): Promise<string> {
  return invoke<string>("register_model", params);
}

/// 测试已注册模型的连接（向 {base_url}/models 发 GET 请求）
export async function testModelConnection(id: string): Promise<string> {
  return invoke<string>("test_model_connection", { id });
}

export async function getTeamStatus(): Promise<WorkerInfo[]> {
  return invoke<WorkerInfo[]>("get_team_status");
}

export async function executeTeamTask(
  roleId: string,
  task: string,
  workMode?: "learn" | "teach" | "collaborate" | "auto" | "approval"
): Promise<string> {
  return invoke<string>("execute_team_task", { roleId, task, work_mode: workMode });
}

/** 工作模式信息 */
export interface WorkModeInfo {
  id: "learn" | "teach" | "collaborate" | "auto" | "approval";
  label: string;
  icon: string;
  description: string;
  userInvolvement: string;
}

export const WORK_MODES: WorkModeInfo[] = [
  {
    id: "collaborate",
    label: "协作模式",
    icon: "🤝",
    description: "与用户一起完成任务，主动给出建议，关键决策请用户拍板",
    userInvolvement: "中",
  },
  {
    id: "auto",
    label: "自动模式",
    icon: "🚀",
    description: "全自动执行任务，完成后统一汇报结果",
    userInvolvement: "极低",
  },
  {
    id: "approval",
    label: "审批模式",
    icon: "🔒",
    description: "先输出完整计划等待用户批准，每步执行前都要确认",
    userInvolvement: "极高",
  },
  {
    id: "learn",
    label: "学习模式",
    icon: "🧠",
    description: "Agent 主动观察用户操作并记录偏好，任务结束后沉淀知识",
    userInvolvement: "低",
  },
  {
    id: "teach",
    label: "教学模式",
    icon: "👨‍🏫",
    description: "用户手把手教 Agent，结束时封装为可复用 Skill",
    userInvolvement: "高",
  },
];

// ===== 工作流管理（W9 M3.3 D4）=====

/** 任务状态信息 */
export interface TaskStateInfo {
  /** 任务 ID */
  task_id: string;
  /** 状态类型（Pending / Running / Verifying / Merged / Failed / Rejected） */
  state_type: string;
  /** 状态详情（人类可读） */
  state_detail: string;
  /** 分支 */
  branch: string | null;
  /** Agent 角色 */
  agent: string | null;
  /** 错误信息 */
  error: string | null;
  /** 重试次数 */
  retry_count: number;
  /** 快照 ID */
  snapshot_id: string | null;
}

/** 任务信息 */
export interface TaskInfo {
  id: string;
  title: string;
  assignee: string;
  dependencies: string[];
  estimated_effort: string;
  acceptance_criteria: string;
  description: string;
  state: TaskStateInfo;
}

/** 调度动作日志条目 */
export interface ActionLogEntry {
  timestamp: string;
  action_type: string;
  task_id: string;
  description: string;
}

/** 任务执行回执 */
export interface TaskExecutionRecord {
  task_id: string;
  title: string;
  assignee: string;
  kind: string;
  success: boolean;
  exit_code: number | null;
  elapsed_ms: number;
  transition: string;
  output: string;
  /** 本任务工作目录内发生变动的文件（快照 diff） */
  files_changed?: string[];
}

/** 工作流概览 */
export interface WorkflowOverview {
  workflow_id: string | null;
  requirement: string | null;
  tasks: TaskInfo[];
  completed_count: number;
  total_count: number;
  progress_percent: number;
  is_finished: boolean;
  action_log: ActionLogEntry[];
  execution_records: TaskExecutionRecord[];
}

/** 调度动作信息 */
export interface ScheduleActionInfo {
  action_type: string;
  task_id: string;
  branch: string | null;
  assignee: string | null;
  errors: string[];
  reason: string | null;
  task_title: string;
}

export async function planWorkflow(
  requirement: string,
  useLlm = true
): Promise<WorkflowOverview> {
  return invoke<WorkflowOverview>("plan_workflow", { requirement, useLlm });
}

/** 推进一步 DAG 调度并用内部执行后端真实执行就绪任务 */
export async function executeWorkflowStep(
  executor: string,
  autoReview = false
): Promise<WorkflowOverview> {
  return invoke<WorkflowOverview>("execute_workflow_step", {
    executor,
    autoReview,
  });
}

export async function getCurrentWorkflow(): Promise<WorkflowOverview> {
  return invoke<WorkflowOverview>("get_current_workflow");
}

export async function stepWorkflow(): Promise<
  [WorkflowOverview, ScheduleActionInfo[]]
> {
  return invoke<[WorkflowOverview, ScheduleActionInfo[]]>("step_workflow");
}

export async function reportTaskCompleted(
  taskId: string
): Promise<WorkflowOverview> {
  return invoke<WorkflowOverview>("report_task_completed", { taskId });
}

export async function reportTaskMerged(
  taskId: string,
  snapshotId: string
): Promise<WorkflowOverview> {
  return invoke<WorkflowOverview>("report_task_merged", { taskId, snapshotId });
}

export async function reportTaskVerifyFailed(
  taskId: string,
  errors: string[]
): Promise<[WorkflowOverview, ScheduleActionInfo[]]> {
  return invoke<[WorkflowOverview, ScheduleActionInfo[]]>(
    "report_task_verify_failed",
    { taskId, errors }
  );
}

export async function reportTaskFailed(
  taskId: string,
  error: string
): Promise<WorkflowOverview> {
  return invoke<WorkflowOverview>("report_task_failed", { taskId, error });
}

export async function resetWorkflow(): Promise<string> {
  return invoke<string>("reset_workflow");
}

// ===== 流式输出（M4.0 D3）=====

/** 流式事件类型 */
export type StreamEvent =
  | {
      type: "thinking";
      workflow_id: string;
      task_id: string | null;
      role_id: string;
      delta: string;
      accumulated_len: number;
    }
  | {
      type: "tool_call";
      workflow_id: string;
      task_id: string;
      role_id: string;
      tool_name: string;
      arguments: string;
      status: "started" | { succeeded: { result_summary: string } } | { failed: { error: string } };
    }
  | {
      type: "approval_required";
      workflow_id: string;
      task_id: string;
      approval_id: string;
      tool_name: string;
      arguments: string;
    }
  | {
      type: "progress";
      workflow_id: string;
      task_id: string;
      task_title: string;
      new_state: string;
      percent: number;
    }
  | {
      type: "error";
      workflow_id: string;
      task_id: string | null;
      message: string;
      retryable: boolean;
    }
  | {
      type: "done";
      workflow_id: string;
      elapsed_ms: number;
      tasks_completed: number;
      tasks_total: number;
      summary: string;
    };

/** AgentLoop 非流式结果 */
export interface AgentChatResult {
  content: string;
  rounds: number;
  tool_calls: number;
  total_tokens: number;
  elapsed_ms: number;
}

/** 流式推送 Agent 思考过程（真实 LLM + 工具调用） */
export async function streamAgentThinking(
  requirement: string,
  sessionId?: string,
  acpSessionId?: string | null
): Promise<string> {
  return invoke<string>("stream_agent_thinking", {
    requirement,
    sessionId,
    acpSessionId: acpSessionId ?? null,
  });
}

/** 中断后端 AgentLoop（ChatPanel「停止」按钮） */
export async function cancelAgentStream(sessionId?: string): Promise<string> {
  return invoke<string>("cancel_agent_stream", { sessionId });
}

/** 开启 / 关闭工具审批 */
export async function setToolApproval(enabled: boolean): Promise<boolean> {
  return invoke<boolean>("set_tool_approval", { enabled });
}

/** 回传工具审批决策（rememberScope: "tool" / "params" / "global" / undefined 仅本次） */
export async function approveToolCall(
  approvalId: string,
  allowed: boolean,
  rememberScope?: string
): Promise<boolean> {
  return invoke<boolean>("approve_tool_call", {
    approvalId,
    allowed,
    rememberScope: rememberScope ?? null,
  });
}

/** 审批策略规则 */
export interface ApprovalRule {
  id: string;
  scope:
    | { kind: "global" }
    | { kind: "tool"; tool_name: string }
    | { kind: "tool_params"; tool_name: string; params_fingerprint: string };
  decision: "allow" | "deny";
  created_at: string;
  note?: string;
}

/** 审批策略视图 */
export interface ApprovalPolicyView {
  path: string;
  version: number;
  rules: ApprovalRule[];
}

/** 读取审批策略与规则列表 */
export async function getApprovalPolicy(): Promise<ApprovalPolicyView> {
  return invoke<ApprovalPolicyView>("get_approval_policy");
}

/** 手动新增审批策略规则（scope: tool / global；decision: allow / deny） */
export async function addApprovalRule(
  toolName: string,
  scope: string,
  decision: string,
  note?: string
): Promise<ApprovalRule> {
  return invoke<ApprovalRule>("add_approval_rule", {
    toolName,
    scope,
    decision,
    note: note ?? null,
  });
}

/** 删除审批策略规则 */
export async function removeApprovalRule(ruleId: string): Promise<boolean> {
  return invoke<boolean>("remove_approval_rule", { ruleId });
}

/** 清空审批策略规则 */
export async function clearApprovalRules(): Promise<boolean> {
  return invoke<boolean>("clear_approval_rules");
}

/** 工作目录文件 diff（diff 回放） */
export interface WorkspaceDiff {
  files: Array<{
    path: string;
    status: "added" | "modified" | "deleted";
    content: string;
  }>;
  truncated: boolean;
}

/** 采集当前工作目录快照作为 diff 基线，返回文件数 */
export async function captureWorkspaceBaseline(): Promise<number> {
  return invoke<number>("capture_workspace_baseline");
}

/** 回放自基线以来的工作目录文件 diff */
export async function getWorkspaceDiff(): Promise<WorkspaceDiff> {
  return invoke<WorkspaceDiff>("get_workspace_diff");
}

/** ACP 常驻会话摘要（与独立 ACP 进程共享 <root>/.aw/） */
export interface AcpSessionSummary {
  sessionId: string;
  cwd: string;
  owner: string;
  updatedAt: string;
  historyLength: number;
}

export interface AcpMessageView {
  role: string;
  content: string;
}

export interface WorkspaceLease {
  token: string;
  owner: string;
  session_id: string;
  cwd: string;
  pid: number;
  acquired_at: string;
  heartbeat_at: string;
  expires_at_ms: number;
  force_taken?: boolean;
  force_reason?: string | null;
}

export async function listAcpSessions(): Promise<AcpSessionSummary[]> {
  return invoke<AcpSessionSummary[]>("list_acp_sessions");
}

export async function getAcpSessionHistory(
  sessionId: string
): Promise<AcpMessageView[]> {
  return invoke<AcpMessageView[]>("get_acp_session_history", { sessionId });
}

export async function deleteAcpSession(sessionId: string): Promise<boolean> {
  return invoke<boolean>("delete_acp_session", { sessionId });
}

export async function getWorkspaceLease(): Promise<WorkspaceLease | null> {
  return invoke<WorkspaceLease | null>("get_workspace_lease");
}

export async function releaseWorkspaceLease(
  reason?: string
): Promise<boolean> {
  return invoke<boolean>("release_workspace_lease", {
    confirm: true,
    reason: reason ?? "桌面端用户手动释放",
  });
}

/** 桌面端 SQLite 会话 ↔ 独立 ACP 会话双向导入（§12） */
export interface ImportedSessionView {
  sessionId: string;
  linkedAcpSessionId: string;
  messages: AcpMessageView[];
}

export interface DesktopSessionSummary {
  sessionId: string;
  title: string;
  employeeId: string;
  tags: string[];
  turnCount: number;
}

export async function importAcpSessionToDesktop(
  sessionId: string,
  owner?: string
): Promise<ImportedSessionView> {
  return invoke<ImportedSessionView>("import_acp_session_to_desktop", {
    sessionId,
    owner: owner ?? null,
  });
}

export async function listDesktopSessions(): Promise<DesktopSessionSummary[]> {
  return invoke<DesktopSessionSummary[]>("list_desktop_sessions");
}

export async function loadDesktopSession(
  sessionId: string
): Promise<ImportedSessionView> {
  return invoke<ImportedSessionView>("load_desktop_session", { sessionId });
}

export async function exportChatToAcp(
  messages: AcpMessageView[],
  owner?: string,
  sessionId?: string
): Promise<AcpSessionSummary> {
  return invoke<AcpSessionSummary>("export_chat_to_acp", {
    messages,
    owner: owner ?? null,
    sessionId: sessionId ?? null,
  });
}

export async function exportDesktopSessionToAcp(
  sessionId: string,
  owner?: string
): Promise<AcpSessionSummary> {
  return invoke<AcpSessionSummary>("export_desktop_session_to_acp", {
    sessionId,
    owner: owner ?? null,
  });
}

/** 文件级 diff 合并与工作目录检查点（§12） */
export interface CheckpointInfo {
  name: string;
  createdAt: string;
  fileCount: number;
}

export type MergeStatus =
  | "identical"
  | "ours_only"
  | "theirs_only"
  | "auto_merged"
  | "conflict"
  | "delete_vs_modify"
  | "binary"
  | "skipped"
  | "custom";

export type MergeStrategy = "auto" | "ours" | "theirs" | "markers";

export interface FileMergeEntry {
  path: string;
  status: MergeStatus;
  strategy: MergeStrategy;
  conflicts: number;
  content: string | null;
  note: string;
}

export interface MergeReport {
  base: string;
  ours: string;
  theirs: string;
  applied: boolean;
  entries: FileMergeEntry[];
  backupCheckpoint?: string | null;
}

export async function saveWorkspaceCheckpoint(name: string): Promise<CheckpointInfo> {
  return invoke<CheckpointInfo>("save_workspace_checkpoint", { name });
}

export async function listWorkspaceCheckpoints(): Promise<CheckpointInfo[]> {
  return invoke<CheckpointInfo[]>("list_workspace_checkpoints");
}

export async function deleteWorkspaceCheckpoint(name: string): Promise<boolean> {
  return invoke<boolean>("delete_workspace_checkpoint", { name });
}

export async function previewFileMerge(
  baseName: string,
  theirsName: string,
  edits?: Record<string, string>
): Promise<MergeReport> {
  return invoke<MergeReport>("preview_file_merge", { baseName, theirsName, edits: edits ?? {} });
}

export async function applyFileMerge(
  baseName: string,
  theirsName: string,
  resolutions: Record<string, MergeStrategy>,
  edits?: Record<string, string>
): Promise<MergeReport> {
  return invoke<MergeReport>("apply_file_merge", {
    baseName,
    theirsName,
    resolutions,
    edits: edits ?? {},
  });
}

export async function rollbackFileMerge(
  backupName: string
): Promise<string[]> {
  return invoke<string[]>("rollback_file_merge", { backupName });
}

/** 执行层预算与超时设置（0 = 关闭裁剪 / 不限制超时） */
export interface ExecutionSettings {
  maxHistoryChars: number;
  acpHistoryChars: number;
  toolTimeoutSecs: number;
  approvalTimeoutSecs: number;
}

export async function getExecutionSettings(): Promise<ExecutionSettings> {
  return invoke<ExecutionSettings>("get_execution_settings");
}

export async function setExecutionSettings(
  settings: ExecutionSettings
): Promise<ExecutionSettings> {
  return invoke<ExecutionSettings>("set_execution_settings", { settings });
}

/** 非流式调用 AgentLoop */
export async function agentChat(prompt: string): Promise<AgentChatResult> {
  return invoke<AgentChatResult>("agent_chat", { prompt });
}

/** 内部执行器结果 */
export interface ExecutorResult {
  kind: string;
  output: string;
  exit_code: number | null;
  elapsed_ms: number;
  command: string;
}

/** 通过内部执行器适配层执行项目开发任务 */
export async function executeProjectTask(
  executor: string,
  prompt: string,
  cwd?: string
): Promise<ExecutorResult> {
  return invoke<ExecutorResult>("execute_project_task", { executor, prompt, cwd });
}

/** 流式推送任务执行进度 */
export async function streamTaskProgress(
  taskId: string,
  taskTitle: string
): Promise<string> {
  return invoke<string>("stream_task_progress", { taskId, taskTitle });
}

// ===== M6.2 进化仪表盘 + 无代码工具构建器 =====

/** 进化统计数据 */
export interface EvolutionStats {
  evolution_index: number;
  memory_count: number;
  session_count: number;
  skill_mastery: number;
  success_rate: number;
  active_employees: number;
}

/** 工具定义（前端） */
export interface ToolDefinitionInput {
  name: string;
  description: string;
  parameters: {
    name: string;
    type: "string" | "number" | "boolean";
    description: string;
    required: boolean;
  }[];
  template: string;
}

/** 工具预览执行结果 */
export interface ToolPreviewResult {
  success: boolean;
  output: string;
}

export async function getEvolutionStats(): Promise<EvolutionStats> {
  return invoke<EvolutionStats>("get_evolution_stats");
}

export async function previewToolPrompt(tool: ToolDefinitionInput): Promise<string> {
  return invoke<string>("preview_tool_prompt", { tool });
}

export async function executeToolPreview(
  tool: ToolDefinitionInput,
  values: Record<string, string>
): Promise<ToolPreviewResult> {
  return invoke<ToolPreviewResult>("execute_tool_preview", { tool, values });
}

// ===== M6.2 记忆管理 + 进化包 =====

/** 记忆条目 */
export interface MemoryEntryInfo {
  id: string;
  scope_id: string;
  layer: string;
  kind: string;
  tags: string[];
  content: string;
  priority: number;
}

/** 技能信息 */
export interface SkillInfo {
  id: string;
  name: string;
  tags: string[];
  description: string;
  success_count: number;
  failure_count: number;
  success_rate: number;
}

/** 进化报告 */
export interface EvolutionReport {
  employee_id: string;
  memory_count: number;
  session_count: number;
  skill_count: number;
  success_rate: number;
  memories: MemoryEntryInfo[];
  skills: SkillInfo[];
}

/** 工具数据源类型 */
export interface ToolDataSourceHttp {
  type: "http_api";
  url: string;
  method: string;
  headers?: Record<string, string>;
}

export interface ToolDataSourceFile {
  type: "file";
  path: string;
  format: string;
}

export type ToolDataSource = ToolDataSourceHttp | ToolDataSourceFile | { type: "mock" };

/** 完整工具定义（含数据源） */
export interface ToolDefinitionFull {
  name: string;
  description: string;
  parameters: {
    name: string;
    type: "string" | "number" | "boolean";
    description: string;
    required: boolean;
  }[];
  template: string;
  data_source?: ToolDataSource;
}

export async function listMemories(employeeId: string): Promise<MemoryEntryInfo[]> {
  return invoke<MemoryEntryInfo[]>("list_memories", { employeeId });
}

export async function deleteMemory(memoryId: string): Promise<boolean> {
  return invoke<boolean>("delete_memory", { memoryId });
}

export async function addMemory(
  employeeId: string,
  content: string,
  kind: string,
  priority?: number
): Promise<MemoryEntryInfo> {
  return invoke<MemoryEntryInfo>("add_memory", { employeeId, content, kind, priority });
}

export async function getEvolutionReport(employeeId: string): Promise<EvolutionReport> {
  return invoke<EvolutionReport>("get_evolution_report", { employeeId });
}

export async function exportEvolutionPack(employeeId: string): Promise<string> {
  return invoke<string>("export_evolution_pack", { employeeId });
}

export async function importEvolutionPack(packJson: string): Promise<string> {
  return invoke<string>("import_evolution_pack", { packJson });
}

export async function executeToolFull(
  tool: ToolDefinitionFull,
  values: Record<string, string>
): Promise<ToolPreviewResult> {
  return invoke<ToolPreviewResult>("execute_tool_full", { tool, values });
}

// ===== 版本更新 =====

export interface VersionInfo {
  version: string;
  date: string;
  message: string;
  changes: string[];
  name: string;
  download_url?: string;
  sha256?: string;
  size?: number;
}

export interface UpdateCheckResult {
  current_version: string;
  latest_version: string | null;
  has_update: boolean;
  versions: VersionInfo[];
  source: string;
  local_versions: string[];
}

export interface DownloadProgress {
  version: string;
  downloaded: number;
  total: number;
  percent: number;
}

export async function checkForUpdates(
  source?: string
): Promise<UpdateCheckResult> {
  return invoke<UpdateCheckResult>("check_for_updates", { source });
}

export async function downloadVersion(
  version: string,
  downloadUrl: string,
  sha256?: string
): Promise<string> {
  return invoke<string>("download_version", { version, downloadUrl, sha256 });
}

export async function switchVersion(version: string): Promise<string> {
  return invoke<string>("switch_version", { version });
}

export async function openVerDir(): Promise<void> {
  return invoke<void>("open_ver_dir");
}

// ===== UM 统一身份认证 =====

export interface UmLoginStartResult {
  session_id: string;
  login_url: string;
  qrcode_url: string;
  qr_image_url: string;
  redirect_uri: string;
  oauth_code: string;
}

export interface UmUserInfo {
  social_uid?: string;
  user_id?: number;
  nickname?: string;
  faceimg?: string;
  avatar?: string;
  gender?: string;
  location?: string;
  access_token?: string;
  token?: string;
}

export async function startUmLogin(): Promise<UmLoginStartResult> {
  return invoke<UmLoginStartResult>("start_um_login");
}

export async function cancelUmLogin(): Promise<void> {
  return invoke<void>("cancel_um_login");
}

export async function getUmUserInfo(token: string): Promise<UmUserInfo> {
  return invoke<UmUserInfo>("get_um_user_info", { token });
}

// 打开外部链接（系统默认浏览器）
export async function openExternalUrl(url: string): Promise<void> {
  // 必须使用 Tauri 自带的 shell.open 才会在系统默认浏览器里打开
  // 不要用 window.open —— Tauri webview 会拦截成新页面
  const { open } = await import("@tauri-apps/plugin-shell");
  try {
    await open(url);
  } catch (err) {
    console.warn("[tauri] shell.open failed, fallback to invoke:", err);
    await invoke<void>("plugin:shell|open", { path: url });
  }
}

// 运行态诊断（桌面端启动自检 + 报障导出）
export interface AiDiagnostics {
  provider: string;
  model: string;
  baseUrl: string;
  hasApiKey: boolean;
  enabled: boolean;
}

export type UmCredentialSource = "launcherEnv" | "launcherSession" | "standalone";

/** 脱敏 UM 身份（不含 token 原文） */
export interface UmIdentityView {
  openid: string;
  nickname: string;
  avatar: string;
  expiresAt: number | null;
  hasToken: boolean;
  hasAccessToken: boolean;
  source: UmCredentialSource;
}

export interface RuntimeDiagnostics {
  appName: string;
  version: string;
  buildTime: string | null;
  windowTitle: string;
  startedAt: string;
  pid: number;
  appLocalDataDir: string;
  repoPath: string | null;
  startupFile: string;
  ai: AiDiagnostics;
  executionSettings: ExecutionSettings | null;
  acpSessionCount: number;
  workspaceLeaseOwner: string | null;
  frontendDistFound: boolean;
  um: UmIdentityView | null;
}

export async function getRuntimeDiagnostics(): Promise<RuntimeDiagnostics> {
  return invoke<RuntimeDiagnostics>("get_runtime_diagnostics");
}

/** 读取从云集启动器继承的 UM 身份（未登录返回 null） */
export async function getLauncherUmIdentity(): Promise<UmIdentityView | null> {
  return invoke<UmIdentityView | null>("get_launcher_um_identity");
}

/** 退出登录：撤销 UM 令牌并清除共享会话文件（返回是否清掉了已落盘会话） */
export async function logoutUm(): Promise<boolean> {
  return invoke<boolean>("logout_um");
}
