// AI 互动面板（M4.0 D3 + D4）
// 设计文档: docs/IMPROVEMENT-PLAN.md § M4.0 D3 + D4
//
// 功能：
//   1. 接收 agent_stream 事件（thinking / tool_call / progress / error / done）
//   2. 流式显示 AI 思考过程（打字机效果）
//   3. 打字指示器（"AI 正在思考..."）
//   4. 可中断（停止生成）
//   5. 多轮对话上下文（D4）
//   6. 任务触发（聊天里说"修这个"/"创建任务"→ 跳转 TaskBoard）（D4）
//   7. 消息状态（发送中 / 已发送 / 失败）（D4）
//
// 执行层：stream_agent_thinking 调用真实 AgentLoop（LlmEngine tools + ToolRegistry），
// 推送真实 thinking / tool_call / done 事件；D4 阶段保留多轮上下文 + 任务触发 + 消息状态

import { useEffect, useState, useRef, useCallback } from "react";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useNavigate } from "react-router-dom";
import {
  Send,
  Square,
  Brain,
  Wrench,
  TrendingUp,
  AlertCircle,
  CheckCircle2,
  Loader2,
  ClipboardList,
  Trash2,
} from "lucide-react";
import { streamAgentThinking, cancelAgentStream, setToolApproval, approveToolCall,
  getApprovalPolicy, removeApprovalRule, clearApprovalRules,
  listAcpSessions, getAcpSessionHistory, deleteAcpSession,
  getWorkspaceLease, releaseWorkspaceLease,
  importAcpSessionToDesktop, listDesktopSessions, loadDesktopSession,
  exportChatToAcp,
  saveWorkspaceCheckpoint, listWorkspaceCheckpoints, deleteWorkspaceCheckpoint,
  previewFileMerge, applyFileMerge, rollbackFileMerge,
  type StreamEvent, type ApprovalRule,
  type AcpSessionSummary, type AcpMessageView, type WorkspaceLease,
  type DesktopSessionSummary, type CheckpointInfo,
  type MergeReport, type MergeStrategy,
} from "@/lib/tauri";
import { cn } from "@/lib/utils";
import { useI18n } from "@/i18n";
import { BRAND } from "@/lib/brand";

/** 消息角色 */
type MessageRole = "user" | "assistant" | "system";

/** 消息状态 */
type MessageStatus = "sending" | "sent" | "failed";

/** 聊天消息 */
interface ChatMessage {
  id: string;
  role: MessageRole;
  content: string;
  timestamp: number;
  /** 是否正在生成中（流式） */
  streaming?: boolean;
  /** 消息状态（D4） */
  status?: MessageStatus;
  /** 是否触发了任务（D4） */
  triggeredTask?: boolean;
}

/** 流式事件展示项 */
interface StreamItem {
  id: string;
  type: "thinking" | "tool_call" | "approval_required" | "progress" | "error" | "done";
  icon: typeof Brain;
  color: string;
  text: string;
  timestamp: number;
}

/** 待用户审批的工具调用 */
interface PendingApproval {
  approval_id: string;
  tool_name: string;
  arguments: string;
}

/** 任务触发关键词（D4） */
const TASK_TRIGGER_KEYWORDS = [
  "修这个",
  "创建任务",
  "建任务",
  "加任务",
  "拆任务",
  "新建任务",
  "添加任务",
];

/** 检测是否包含任务触发关键词 */
function detectTaskTrigger(text: string): boolean {
  return TASK_TRIGGER_KEYWORDS.some((kw) => text.includes(kw));
}

/** 初始欢迎消息 */
const WELCOME_MESSAGE: ChatMessage = {
  id: "welcome",
  role: "assistant",
  content:
    "你好！我是 AgentWork AI 助手。输入你的需求，我会拆解为任务并实时展示思考过程。\n\n例如：\n- 创建一个电商客服员工\n- 开发一个用户登录页面\n- 分析这份销售数据\n\n提示：包含「修这个」或「创建任务」的消息会自动跳转到任务看板。",
  timestamp: Date.now(),
  status: "sent",
};

export default function ChatPanel() {
  const { t } = useI18n();
  const [messages, setMessages] = useState<ChatMessage[]>([
    {
      id: "welcome",
      role: "assistant",
      content: t("chat.welcome"),
      timestamp: Date.now(),
      status: "sent",
    } as ChatMessage,
  ]);
  const [input, setInput] = useState("");
  const [isGenerating, setIsGenerating] = useState(false);
  const [streamItems, setStreamItems] = useState<StreamItem[]>([]);
  /** 工具审批开关（开启后每次工具调用需用户允许/拒绝） */
  const [approvalEnabled, setApprovalEnabled] = useState(false);
  const [pendingApprovals, setPendingApprovals] = useState<PendingApproval[]>([]);
  /** 审批策略中心（持久化规则） */
  const [policyRules, setPolicyRules] = useState<ApprovalRule[]>([]);
  const [policyOpen, setPolicyOpen] = useState(false);
  const [acpOpen, setAcpOpen] = useState(false);
  const [acpSessions, setAcpSessions] = useState<AcpSessionSummary[]>([]);
  const [acpLease, setAcpLease] = useState<WorkspaceLease | null>(null);
  const [acpHistory, setAcpHistory] = useState<{ sessionId: string; items: AcpMessageView[] } | null>(null);
  const [desktopSessions, setDesktopSessions] = useState<DesktopSessionSummary[]>([]);
  const [linkedAcpSessionId, setLinkedAcpSessionId] = useState<string | null>(null);
  const [bridgeNotice, setBridgeNotice] = useState<string | null>(null);
  const [mergeOpen, setMergeOpen] = useState(false);
  const [checkpoints, setCheckpoints] = useState<CheckpointInfo[]>([]);
  const [checkpointName, setCheckpointName] = useState("");
  const [baseName, setBaseName] = useState("");
  const [theirsName, setTheirsName] = useState("");
  const [mergeReport, setMergeReport] = useState<MergeReport | null>(null);
  const [resolutions, setResolutions] = useState<Record<string, MergeStrategy>>({});
  /** 手工编辑的合并结果（路径 → 最终文本，优先于策略） */
  const [mergeEdits, setMergeEdits] = useState<Record<string, string>>({});
  const [editingPath, setEditingPath] = useState<string | null>(null);
  /** 对话轮次（D4 多轮上下文） */
  const [roundCount, setRoundCount] = useState(0);

  const navigate = useNavigate();
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const unlistenRef = useRef<UnlistenFn | null>(null);
  const cancelRef = useRef(false);
  /** 当前对话 run ID（用于中断后端对应 AgentLoop） */
  const runIdRef = useRef<string>("");
  /** 多轮对话上下文（最近 N 条消息摘要，D4） */
  const contextRef = useRef<string[]>([]);

  // 自动滚动到底部
  const scrollToBottom = useCallback(() => {
    if (scrollRef.current) {
      scrollRef.current.scrollTop = scrollRef.current.scrollHeight;
    }
  }, []);

  useEffect(() => {
    scrollToBottom();
  }, [messages, streamItems, scrollToBottom]);

  // 监听 agent_stream 事件
  useEffect(() => {
    const setupListener = async () => {
      unlistenRef.current = await listen<StreamEvent>(
        "agent_stream",
        (event) => {
          // 已中断的 run 不再接收迟到事件，避免覆盖「已中断」状态
          if (cancelRef.current) return;
          const evt = event.payload;
          const now = Date.now();

          switch (evt.type) {
            case "thinking": {
              setStreamItems((prev) => [
                ...prev,
                {
                  id: `think-${now}-${Math.random()}`,
                  type: "thinking",
                  icon: Brain,
                  color: "text-purple-400",
                  text: evt.delta,
                  timestamp: now,
                },
              ]);
              break;
            }
            case "tool_call": {
              const statusText =
                typeof evt.status === "string"
                  ? evt.status
                  : "succeeded" in evt.status
                    ? `成功: ${evt.status.succeeded.result_summary}`
                    : `失败: ${evt.status.failed.error}`;
              setStreamItems((prev) => [
                ...prev,
                {
                  id: `tool-${now}`,
                  type: "tool_call",
                  icon: Wrench,
                  color: "text-blue-400",
                  text: `${evt.tool_name}(${evt.arguments}) → ${statusText}`,
                  timestamp: now,
                },
              ]);
              break;
            }
            case "approval_required": {
              setPendingApprovals((prev) => [
                ...prev,
                {
                  approval_id: evt.approval_id,
                  tool_name: evt.tool_name,
                  arguments: evt.arguments,
                },
              ]);
              setStreamItems((prev) => [
                ...prev,
                {
                  id: `ap-${evt.approval_id}`,
                  type: "approval_required",
                  icon: AlertCircle,
                  color: "text-amber-400",
                  text: `等待审批：${evt.tool_name}(${evt.arguments})`,
                  timestamp: now,
                },
              ]);
              break;
            }
            case "progress": {
              setStreamItems((prev) => [
                ...prev,
                {
                  id: `prog-${now}`,
                  type: "progress",
                  icon: TrendingUp,
                  color: "text-amber-400",
                  text: `${evt.task_title} → ${evt.new_state} (${evt.percent}%)`,
                  timestamp: now,
                },
              ]);
              break;
            }
            case "error": {
              setStreamItems((prev) => [
                ...prev,
                {
                  id: `err-${now}`,
                  type: "error",
                  icon: AlertCircle,
                  color: "text-red-400",
                  text: evt.message + (evt.retryable ? "（可重试）" : ""),
                  timestamp: now,
                },
              ]);
              break;
            }
            case "done": {
              setStreamItems((prev) => [
                ...prev,
                {
                  id: `done-${now}`,
                  type: "done",
                  icon: CheckCircle2,
                  color: "text-green-400",
                  text: `${evt.summary}（${evt.tasks_completed}/${evt.tasks_total} 任务，${evt.elapsed_ms}ms）`,
                  timestamp: now,
                },
              ]);
              // 结束生成状态
              setIsGenerating(false);
              setPendingApprovals([]);
              // 把流式内容合并为一条 assistant 消息
              setMessages((prev) => {
                const last = prev[prev.length - 1];
                if (last?.streaming) {
                  const newMsg = {
                    ...last,
                    streaming: false,
                    status: "sent" as MessageStatus,
                    content: last.content + "\n\n" + evt.summary,
                  };
                  // 更新上下文（D4）
                  contextRef.current.push(`AI: ${evt.summary}`);
                  if (contextRef.current.length > 10) {
                    contextRef.current.shift();
                  }
                  return [...prev.slice(0, -1), newMsg];
                }
                return prev;
              });
              break;
            }
          }
        },
      );
    };
    setupListener();

    return () => {
      if (unlistenRef.current) {
        unlistenRef.current();
      }
    };
  }, []);

  /** 读取持久化审批策略 */
  const refreshPolicy = useCallback(async () => {
    try {
      const view = await getApprovalPolicy();
      setPolicyRules(view.rules);
    } catch (err) {
      console.warn("读取审批策略失败:", err);
    }
  }, []);

  useEffect(() => {
    void refreshPolicy();
  }, [refreshPolicy]);

  /** 读取 ACP 常驻会话、桌面 SQLite 会话与工作目录租约状态 */
  const refreshAcp = useCallback(async () => {
    try {
      const [sessions, lease, desk] = await Promise.all([
        listAcpSessions(),
        getWorkspaceLease(),
        listDesktopSessions(),
      ]);
      setAcpSessions(sessions);
      setAcpLease(lease);
      setDesktopSessions(desk);
    } catch (err) {
      console.warn("读取 ACP 会话/租约失败:", err);
    }
  }, []);

  /** 将消息历史载入聊天面板（导入 ACP / 重开桌面会话共用） */
  const applyImportedMessages = useCallback(
    (items: AcpMessageView[], linkedId: string | null) => {
      const now = Date.now();
      const loaded: ChatMessage[] = items
        .filter((m) => (m.role === "user" || m.role === "assistant") && m.content.trim())
        .map((m, i) => ({
          id: `imp-${now}-${i}`,
          role: m.role as MessageRole,
          content: m.content,
          timestamp: now + i,
          status: "sent" as MessageStatus,
        }));
      setMessages(loaded.length > 0 ? loaded : [WELCOME_MESSAGE]);
      setLinkedAcpSessionId(linkedId);
      setStreamItems([]);
      setRoundCount(Math.floor(loaded.length / 2));
      contextRef.current = loaded
        .slice(-10)
        .map((m) => `${m.role === "user" ? "用户" : "AI"}: ${m.content}`);
      setBridgeNotice(linkedId ? `已关联 ACP 会话 ${linkedId}` : "已载入桌面会话（未关联 ACP）");
    },
    []
  );

  /** ACP → 桌面：派生桌面归属的关联会话并载入聊天框 */
  const handleImportAcpSession = useCallback(
    async (sessionId: string) => {
      try {
        const view = await importAcpSessionToDesktop(sessionId);
        applyImportedMessages(view.messages, view.linkedAcpSessionId);
        await refreshAcp();
      } catch (err) {
        setBridgeNotice(`导入失败：${err}`);
      }
    },
    [applyImportedMessages, refreshAcp]
  );

  /** 重开桌面 SQLite 会话，若存在 aw-desktop 归属的关联 ACP 会话则自动关联 */
  const handleLoadDesktopSession = useCallback(
    async (sessionId: string) => {
      try {
        const view = await loadDesktopSession(sessionId);
        const own = acpSessions.some(
          (s) => s.sessionId === view.linkedAcpSessionId && s.owner === "aw-desktop"
        );
        applyImportedMessages(view.messages, own ? view.linkedAcpSessionId : null);
      } catch (err) {
        setBridgeNotice(`载入失败：${err}`);
      }
    },
    [acpSessions, applyImportedMessages]
  );

  /** 桌面 → ACP：把当前聊天记录导出为 ACP 会话文件 */
  const handleExportChatToAcp = useCallback(async () => {
    const payload: AcpMessageView[] = messages
      .filter((m) => m.id !== "welcome" && !m.streaming && m.content.trim())
      .map((m) => ({ role: m.role, content: m.content }));
    if (payload.length === 0) {
      setBridgeNotice("当前没有可导出的对话内容");
      return;
    }
    try {
      const rec = await exportChatToAcp(payload, "aw-desktop");
      setBridgeNotice(`已导出 ACP 会话 ${rec.sessionId}（owner=${rec.owner}，${rec.historyLength} 条）`);
      await refreshAcp();
    } catch (err) {
      setBridgeNotice(`导出失败：${err}`);
    }
  }, [messages, refreshAcp]);

  /** 刷新工作目录检查点列表，并给出默认基线/对方版本 */
  const refreshCheckpoints = useCallback(async () => {
    try {
      const items = await listWorkspaceCheckpoints();
      setCheckpoints(items);
      setBaseName((prev) => prev || items[items.length - 1]?.name || "");
      setTheirsName((prev) => prev || items[0]?.name || "");
    } catch (err) {
      console.warn("读取检查点失败:", err);
    }
  }, []);

  const handleSaveCheckpoint = useCallback(async () => {
    const name = checkpointName.trim();
    if (!name) return;
    try {
      const info = await saveWorkspaceCheckpoint(name);
      setCheckpointName("");
      setBaseName((prev) => prev || info.name);
      setTheirsName(info.name);
      await refreshCheckpoints();
      setBridgeNotice(`已保存检查点 ${info.name}（${info.fileCount} 个文件）`);
    } catch (err) {
      setBridgeNotice(`保存检查点失败：${err}`);
    }
  }, [checkpointName, refreshCheckpoints]);

  const handleDeleteCheckpoint = useCallback(
    async (name: string) => {
      try {
        await deleteWorkspaceCheckpoint(name);
        setMergeReport(null);
        await refreshCheckpoints();
      } catch (err) {
        setBridgeNotice(`删除检查点失败：${err}`);
      }
    },
    [refreshCheckpoints]
  );

  const showMergeReport = useCallback((report: MergeReport) => {
    setMergeReport(report);
    const initial: Record<string, MergeStrategy> = {};
    report.entries
      .filter((e) => e.status === "conflict" || e.status === "delete_vs_modify")
      .forEach((e) => {
        initial[e.path] = "markers";
      });
    setResolutions(initial);
    if (report.applied) {
      setMergeEdits({});
      setEditingPath(null);
    }
  }, []);

  const handlePreviewMerge = useCallback(async () => {
    if (!baseName || !theirsName) {
      setBridgeNotice("请先选择基线与对方版本检查点");
      return;
    }
    try {
      setMergeEdits({});
      setEditingPath(null);
      showMergeReport(await previewFileMerge(baseName, theirsName));
      setBridgeNotice("已生成三路合并预览（未写入文件）");
    } catch (err) {
      setBridgeNotice(`预览合并失败：${err}`);
    }
  }, [baseName, theirsName, showMergeReport]);

  const handleApplyMerge = useCallback(async () => {
    if (!mergeReport) return;
    try {
      const report = await applyFileMerge(baseName, theirsName, resolutions, mergeEdits);
      showMergeReport(report);
      await refreshCheckpoints();
      const auto = report.entries.filter((e) => e.status === "auto_merged").length;
      const custom = report.entries.filter((e) => e.status === "custom").length;
      const conflicts = report.entries.filter(
        (e) => e.status === "conflict" || e.status === "delete_vs_modify"
      ).length;
      setBridgeNotice(
        `合并已应用（自动合并 ${auto} 个，手工编辑 ${custom} 个，冲突 ${conflicts} 个）` +
          (report.backupCheckpoint ? ` · 已自动备份 ${report.backupCheckpoint}，可随时回滚` : "")
      );
    } catch (err) {
      setBridgeNotice(`应用合并失败：${err}`);
    }
  }, [mergeReport, resolutions, mergeEdits, baseName, theirsName, showMergeReport, refreshCheckpoints]);

  const handleDiscardEdit = useCallback(async (path: string) => {
    const next = { ...mergeEdits };
    delete next[path];
    setMergeEdits(next);
    setEditingPath(null);
    try {
      showMergeReport(await previewFileMerge(baseName, theirsName, next));
    } catch (err) {
      setBridgeNotice(`还原自动合并结果失败：${err}`);
    }
  }, [mergeEdits, baseName, theirsName, showMergeReport]);

  const handleRollbackMerge = useCallback(async (backupName: string) => {
    try {
      const restored = await rollbackFileMerge(backupName);
      setBridgeNotice(`已从 ${backupName} 回滚 ${restored.length} 个文件`);
      setMergeReport(null);
      setMergeEdits({});
      setEditingPath(null);
      await refreshCheckpoints();
    } catch (err) {
      setBridgeNotice(`回滚失败：${err}`);
    }
  }, [refreshCheckpoints]);

  const handleReleaseLease = useCallback(async () => {
    try {
      await releaseWorkspaceLease();
      await refreshAcp();
    } catch (err) {
      console.warn("释放工作目录租约失败:", err);
    }
  }, [refreshAcp]);

  const handleDeleteAcpSession = useCallback(
    async (sessionId: string) => {
      try {
        await deleteAcpSession(sessionId);
        setAcpHistory((prev) =>
          prev?.sessionId === sessionId ? null : prev
        );
        await refreshAcp();
      } catch (err) {
        console.warn("删除 ACP 会话失败:", err);
      }
    },
    [refreshAcp]
  );

  const handleViewAcpHistory = useCallback(async (sessionId: string) => {
    try {
      const items = await getAcpSessionHistory(sessionId);
      setAcpHistory({ sessionId, items });
    } catch (err) {
      console.warn("读取 ACP 会话历史失败:", err);
    }
  }, []);

  /** 回传工具审批决策（可选落盘为持久化规则） */
  const handleApproval = useCallback(
    async (approvalId: string, allowed: boolean, rememberScope?: string) => {
      setPendingApprovals((prev) => prev.filter((a) => a.approval_id !== approvalId));
      try {
        await approveToolCall(approvalId, allowed, rememberScope);
        if (rememberScope) void refreshPolicy();
      } catch (err) {
        console.warn("回传审批决策失败:", err);
      }
    },
    [refreshPolicy]
  );

  /** 删除 / 清空审批策略规则 */
  const handleRemoveRule = useCallback(
    async (ruleId: string) => {
      try {
        await removeApprovalRule(ruleId);
        await refreshPolicy();
      } catch (err) {
        console.warn("删除审批规则失败:", err);
      }
    },
    [refreshPolicy]
  );
  const handleClearRules = useCallback(async () => {
    try {
      await clearApprovalRules();
      await refreshPolicy();
    } catch (err) {
      console.warn("清空审批规则失败:", err);
    }
  }, [refreshPolicy]);

  /** 切换工具审批开关并同步后端 */
  const handleToggleApproval = useCallback(async (enabled: boolean) => {
    setApprovalEnabled(enabled);
    try {
      await setToolApproval(enabled);
    } catch (err) {
      console.warn("设置工具审批失败:", err);
    }
  }, []);

  /** 发送消息 */
  const handleSend = useCallback(async () => {
    const trimmed = input.trim();
    if (!trimmed || isGenerating) return;

    // 发送前同步审批开关到后端，避免前后端状态不一致
    void setToolApproval(approvalEnabled).catch(() => {});

    // 检测任务触发（D4）
    const shouldTriggerTask = detectTaskTrigger(trimmed);

    // 添加用户消息
    const userMsg: ChatMessage = {
      id: `user-${Date.now()}`,
      role: "user",
      content: trimmed,
      timestamp: Date.now(),
      status: "sent",
      triggeredTask: shouldTriggerTask,
    };

    // 添加占位 assistant 消息（流式）
    const assistantMsg: ChatMessage = {
      id: `assistant-${Date.now()}`,
      role: "assistant",
      content: "",
      timestamp: Date.now(),
      streaming: true,
      status: "sending",
    };

    setMessages((prev) => [...prev, userMsg, assistantMsg]);
    setStreamItems([]);
    setInput("");
    setIsGenerating(true);
    setRoundCount((c) => c + 1);
    cancelRef.current = false;
    runIdRef.current = `chat-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;

    // 更新上下文（D4 多轮对话）
    contextRef.current.push(`用户: ${trimmed}`);
    if (contextRef.current.length > 10) {
      contextRef.current.shift();
    }

    // 如果触发任务，延迟跳转 TaskBoard（D4）
    if (shouldTriggerTask) {
      setTimeout(() => {
        navigate("/tasks");
      }, 2000);
    }

    try {
      // 关联 ACP 会话时由后端 with_history 注入真实历史；非关联会话沿用文本上下文前缀
      const contextPrefix =
        !linkedAcpSessionId && contextRef.current.length > 2
          ? `[对话上下文（最近${Math.min(contextRef.current.length, 6)}轮）]\n${contextRef.current.slice(-6).join("\n")}\n\n[当前需求]\n`
          : "";
      await streamAgentThinking(
        contextPrefix + trimmed,
        runIdRef.current,
        linkedAcpSessionId
      );
    } catch (err) {
      setIsGenerating(false);
      setMessages((prev) => {
        const last = prev[prev.length - 1];
        if (last?.streaming) {
          return [
            ...prev.slice(0, -1),
            {
              ...last,
              streaming: false,
              status: "failed" as MessageStatus,
              content: `调用失败：${err}`,
            },
          ];
        }
        return prev;
      });
    }
  }, [input, isGenerating, navigate, approvalEnabled, linkedAcpSessionId]);

  /** 中断生成（同步中断后端 AgentLoop，而非仅改前端状态） */
  const handleStop = useCallback(() => {
    cancelRef.current = true;
    void cancelAgentStream(runIdRef.current).catch(() => {});
    setIsGenerating(false);
    setPendingApprovals([]);
    setMessages((prev) => {
      const last = prev[prev.length - 1];
      if (last?.streaming) {
        return [
          ...prev.slice(0, -1),
          {
            ...last,
            streaming: false,
            status: "sent" as MessageStatus,
            content: last.content + "\n\n[已中断]",
          },
        ];
      }
      return prev;
    });
  }, []);

  /** 清空对话（D4） */
  const handleClear = useCallback(() => {
    setMessages([WELCOME_MESSAGE]);
    setStreamItems([]);
    setRoundCount(0);
    contextRef.current = [];
  }, []);

  /** 键盘事件：Enter 发送，Shift+Enter 换行 */
  const handleKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      handleSend();
    }
  };

  /** 消息状态图标（D4） */
  const renderStatusIcon = (msg: ChatMessage) => {
    if (msg.role !== "user") return null;
    if (msg.status === "sending") {
      return <Loader2 className="w-3 h-3 animate-spin text-zinc-500" />;
    }
    if (msg.status === "failed") {
      return <AlertCircle className="w-3 h-3 text-red-400" />;
    }
    return <CheckCircle2 className="w-3 h-3 text-zinc-600" />;
  };

  return (
    <div className="flex flex-col h-full bg-zinc-950 text-zinc-100">
      {/* 顶部标题栏 */}
      <header className="flex items-center px-4 sm:px-6 py-3 border-b border-zinc-800 bg-zinc-900/50">
        <h1 className="text-lg font-semibold">{t("chat.title")}</h1>
        <span className="text-xs text-zinc-500 ml-2">
          {t("chat.subtitle", { round: roundCount })}
        </span>
        <div className="flex-1" />
        {linkedAcpSessionId && (
          <span className="flex items-center gap-1.5 mr-3 text-xs text-zinc-500">
            <span className="w-1.5 h-1.5 rounded-full bg-brand-500" />
            ACP 已关联
            <button
              type="button"
              onClick={() => {
                setLinkedAcpSessionId(null);
                setBridgeNotice("已解除 ACP 关联，后续对话写入独立桌面会话");
              }}
              className="text-zinc-400 hover:text-zinc-200 underline-offset-2 hover:underline"
            >
              解除
            </button>
          </span>
        )}
        <button
          onClick={handleClear}
          className="flex items-center gap-1 text-xs text-zinc-500 hover:text-zinc-300 transition-colors"
          title={t("chat.clearTitle")}
        >
          <Trash2 className="w-3.5 h-3.5" />
          {t("chat.clear")}
        </button>
      </header>

      {/* 消息列表 + 流式事件 */}
      <div ref={scrollRef} className="flex-1 overflow-y-auto px-6 py-4 space-y-4">
        {messages.map((msg) => (
          <div
            key={msg.id}
            className={cn(
              "flex gap-3",
              msg.role === "user" ? "justify-end" : "justify-start"
            )}
          >
            {msg.role === "assistant" && (
              <img src={BRAND.logo} alt={BRAND.name} className="w-8 h-8 rounded-full flex-shrink-0" />
            )}
            <div className="flex flex-col items-end gap-1 max-w-[70%]">
              <div
                className={cn(
                  "rounded-2xl px-4 py-2.5",
                  msg.role === "user"
                    ? "bg-brand-600 text-white"
                    : "bg-zinc-800 text-zinc-100",
                  msg.streaming && "border border-brand-500/50",
                  msg.status === "failed" && "border border-red-500/50"
                )}
              >
                <p className="whitespace-pre-wrap text-sm leading-relaxed">
                  {msg.content || (msg.streaming ? "" : "(空)")}
                  {msg.streaming && (
                    <span className="inline-block w-2 h-4 ml-1 bg-brand-400 animate-pulse" />
                  )}
                </p>
              </div>
              {/* 消息底部状态行（D4） */}
              <div className="flex items-center gap-2 text-xs text-zinc-600">
                {renderStatusIcon(msg)}
                {msg.triggeredTask && (
                  <span className="flex items-center gap-1 text-amber-400">
                    <ClipboardList className="w-3 h-3" />
                    {t("chat.triggersTask")}
                  </span>
                )}
                {msg.status === "failed" && (
                  <span className="flex items-center gap-1 text-red-400">
                    <AlertCircle className="w-3 h-3" />
                    {t("chat.sendFailed")}
                  </span>
                )}
              </div>
            </div>
            {msg.role === "user" && (
              <div className="w-8 h-8 rounded-full bg-zinc-700 flex items-center justify-center flex-shrink-0">
                <span className="text-xs text-zinc-300">我</span>
              </div>
            )}
          </div>
        ))}

        {/* 流式事件展示区（生成中显示） */}
        {isGenerating && streamItems.length > 0 && (
          <div className="ml-11 space-y-1.5 border-l-2 border-brand-500/30 pl-4">
            {streamItems.map((item) => {
              const Icon = item.icon;
              return (
                <div key={item.id} className="flex items-start gap-2 text-sm">
                  <Icon className={cn("w-4 h-4 mt-0.5 flex-shrink-0", item.color)} />
                  <span className="text-zinc-400">{item.text}</span>
                </div>
              );
            })}
            {/* 打字指示器 */}
            <div className="flex items-center gap-2 text-xs text-zinc-500">
              <Loader2 className="w-3 h-3 animate-spin" />
              <span>{t("chat.aiThinking")}</span>
            </div>
          </div>
        )}

        {/* 待审批工具调用卡片 */}
        {pendingApprovals.length > 0 && (
          <div className="ml-11 mt-3 space-y-2 border-l-2 border-amber-500/50 pl-4">
            {pendingApprovals.map((ap) => (
              <div
                key={ap.approval_id}
                className="rounded-xl bg-zinc-900 border border-amber-500/40 p-3 text-xs space-y-2"
              >
                <div className="flex items-center gap-2 text-amber-400">
                  <AlertCircle className="w-4 h-4" />
                  <span>工具调用需要授权：{ap.tool_name}</span>
                </div>
                <pre className="text-zinc-500 whitespace-pre-wrap max-h-24 overflow-auto">
                  {ap.arguments.slice(0, 1000)}
                </pre>
                <div className="flex flex-wrap items-center gap-1.5">
                  <button
                    onClick={() => void handleApproval(ap.approval_id, true)}
                    className="px-2.5 py-1 rounded-lg bg-green-700 hover:bg-green-600 text-white"
                  >
                    允许（仅本次）
                  </button>
                  <button
                    onClick={() => void handleApproval(ap.approval_id, true, "tool")}
                    className="px-2.5 py-1 rounded-lg bg-green-900/70 hover:bg-green-800 border border-green-700/60 text-green-200"
                    title="保存规则：总是允许该工具"
                  >
                    总是允许该工具
                  </button>
                  <button
                    onClick={() => void handleApproval(ap.approval_id, true, "params")}
                    className="px-2.5 py-1 rounded-lg bg-green-900/40 hover:bg-green-900 border border-green-700/40 text-green-300"
                    title="保存规则：仅允许此工具 + 此参数组合"
                  >
                    允许此参数
                  </button>
                  <button
                    onClick={() => void handleApproval(ap.approval_id, false)}
                    className="px-2.5 py-1 rounded-lg bg-zinc-800 hover:bg-zinc-700 border border-zinc-700 text-zinc-300"
                  >
                    拒绝（仅本次）
                  </button>
                  <button
                    onClick={() => void handleApproval(ap.approval_id, false, "tool")}
                    className="px-2.5 py-1 rounded-lg bg-red-900/50 hover:bg-red-900 border border-red-800/50 text-red-200"
                    title="保存规则：总是拒绝该工具"
                  >
                    总是拒绝该工具
                  </button>
                </div>
              </div>
            ))}
          </div>
        )}
      </div>

      {/* 输入区 */}
      <div className="border-t border-zinc-800 bg-zinc-900/50 px-6 py-4">
        <div className="flex items-end gap-2">
          <textarea
            ref={inputRef}
            value={input}
            onChange={(e) => setInput(e.target.value)}
            onKeyDown={handleKeyDown}
            placeholder={t("chat.placeholder")}
            rows={1}
            className={cn(
              "flex-1 resize-none rounded-xl bg-zinc-800 border border-zinc-700",
              "px-4 py-2.5 text-sm text-zinc-100 placeholder-zinc-500",
              "focus:outline-none focus:border-brand-500 focus:ring-1 focus:ring-brand-500",
              "max-h-32 overflow-y-auto"
            )}
            style={{ minHeight: "44px" }}
            disabled={isGenerating}
          />
          {isGenerating ? (
            <button
              onClick={handleStop}
              className={cn(
                "flex items-center gap-1.5 rounded-xl px-4 py-2.5",
                "bg-red-600 hover:bg-red-700 text-white text-sm font-medium",
                "transition-colors"
              )}
            >
              <Square className="w-4 h-4" />
              停止
            </button>
          ) : (
            <button
              onClick={handleSend}
              disabled={!input.trim()}
              className={cn(
                "flex items-center gap-1.5 rounded-xl px-4 py-2.5",
                "bg-brand-600 hover:bg-brand-700 text-white text-sm font-medium",
                "transition-colors disabled:opacity-40 disabled:cursor-not-allowed"
              )}
            >
              <Send className="w-4 h-4" />
              发送
            </button>
          )}
        </div>
        <div className="mt-2 flex items-center justify-between gap-2 text-xs text-zinc-600">
          <p>{t("chat.footer", { n: 6 })}</p>
          <div className="flex items-center gap-3">
            <button
              type="button"
              onClick={() => {
                setPolicyOpen((v) => !v);
                void refreshPolicy();
              }}
              className="text-zinc-400 hover:text-zinc-200 underline-offset-2 hover:underline"
            >
              审批策略中心 ({policyRules.length})
            </button>
            <button
              type="button"
              onClick={() => {
                setAcpOpen((v) => !v);
                void refreshAcp();
              }}
              className="text-zinc-400 hover:text-zinc-200 underline-offset-2 hover:underline"
            >
              ACP 会话与租约 ({acpSessions.length})
            </button>
            <button
              type="button"
              onClick={() => {
                setMergeOpen((v) => !v);
                void refreshCheckpoints();
              }}
              className="text-zinc-400 hover:text-zinc-200 underline-offset-2 hover:underline"
            >
              文件合并 ({checkpoints.length})
            </button>
            <label className="flex items-center gap-1.5 cursor-pointer text-zinc-400">
              <input
                type="checkbox"
                checked={approvalEnabled}
                onChange={(e) => void handleToggleApproval(e.target.checked)}
                className="accent-brand-500"
              />
              工具审批（写操作需确认）
            </label>
          </div>
        </div>
        {bridgeNotice && (
          <div className="mt-2 flex items-center justify-between gap-2 rounded-md border border-zinc-800 bg-zinc-900/70 px-2.5 py-1 text-xs text-zinc-400">
            <span className="truncate">{bridgeNotice}</span>
            <button
              type="button"
              onClick={() => setBridgeNotice(null)}
              className="text-zinc-500 hover:text-zinc-200 shrink-0"
            >
              ×
            </button>
          </div>
        )}
        {policyOpen && (
          <div className="mt-2 rounded-lg border border-zinc-700 bg-zinc-900 p-2.5 text-xs space-y-1.5 max-h-40 overflow-auto">
            <div className="flex items-center justify-between text-zinc-400">
              <span>已落盘规则（命中时自动决策，无需再次弹窗）</span>
              {policyRules.length > 0 && (
                <button
                  type="button"
                  onClick={() => void handleClearRules()}
                  className="text-red-400 hover:text-red-300"
                >
                  清空
                </button>
              )}
            </div>
            {policyRules.length === 0 ? (
              <div className="text-zinc-600">暂无规则。审批时选「总是允许/拒绝」即可保存。</div>
            ) : (
              policyRules.map((r) => (
                <div
                  key={r.id}
                  className="flex items-center justify-between gap-2 rounded bg-zinc-800/60 px-2 py-1"
                >
                  <span className="flex items-center gap-1.5 min-w-0">
                    <span
                      className={
                        r.decision === "allow"
                          ? "text-green-400 font-medium"
                          : "text-red-400 font-medium"
                      }
                    >
                      {r.decision === "allow" ? "允许" : "拒绝"}
                    </span>
                    <span className="text-zinc-300 truncate">
                      {r.scope.kind === "global"
                        ? "所有工具"
                        : r.scope.kind === "tool"
                          ? `工具 ${r.scope.tool_name}`
                          : `工具 ${r.scope.tool_name}（参数 ${r.scope.params_fingerprint}）`}
                    </span>
                  </span>
                  <button
                    type="button"
                    onClick={() => void handleRemoveRule(r.id)}
                    className="text-zinc-500 hover:text-red-400 shrink-0"
                    title="删除规则"
                  >
                    <Trash2 className="w-3.5 h-3.5" />
                  </button>
                </div>
              ))
            )}
          </div>
        )}
        {acpOpen && (
          <div className="mt-2 rounded-lg border border-zinc-700 bg-zinc-900 p-2.5 text-xs space-y-2 max-h-48 overflow-auto">
            <div className="flex items-center justify-between gap-2 text-zinc-400">
              <span>工作目录租约：{acpLease ? `${acpLease.owner} · ${acpLease.session_id}` : "空闲"}</span>
              <span className="flex items-center gap-2 shrink-0">
                <button
                  type="button"
                  onClick={() => void handleExportChatToAcp()}
                  className="text-brand-400 hover:text-brand-300"
                  title="把当前对话导出为 ACP 会话（owner=aw-desktop）"
                >
                  导出当前对话
                </button>
                {acpLease && (
                  <button
                    type="button"
                    onClick={() => void handleReleaseLease()}
                    className="text-amber-400 hover:text-amber-300"
                    title="写入审计日志并释放租约（需确认）"
                  >
                    强制释放
                  </button>
                )}
              </span>
            </div>
            {acpSessions.length === 0 ? (
              <div className="text-zinc-600">暂无 ACP 常驻会话记录。</div>
            ) : (
              acpSessions.map((s) => (
                <div key={s.sessionId} className="rounded bg-zinc-800/60 px-2 py-1 space-y-1">
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-zinc-300 truncate" title={s.sessionId}>
                      {s.sessionId} <span className="text-zinc-500">· {s.owner} · {s.historyLength} 条</span>
                    </span>
                    <span className="flex items-center gap-2 shrink-0">
                      <button
                        type="button"
                        onClick={() => void handleImportAcpSession(s.sessionId)}
                        className="text-brand-400 hover:text-brand-300"
                        title="导入到桌面聊天并派生 aw-desktop 关联会话"
                      >
                        导入对话
                      </button>
                      <button
                        type="button"
                        onClick={() => void handleViewAcpHistory(s.sessionId)}
                        className="text-zinc-400 hover:text-zinc-200"
                      >
                        历史
                      </button>
                      <button
                        type="button"
                        onClick={() => void handleDeleteAcpSession(s.sessionId)}
                        className="text-zinc-500 hover:text-red-400"
                        title="删除会话记录"
                      >
                        <Trash2 className="w-3.5 h-3.5" />
                      </button>
                    </span>
                  </div>
                  {acpHistory?.sessionId === s.sessionId && (
                    <div className="border-t border-zinc-700 pt-1 space-y-0.5 max-h-24 overflow-auto">
                      {acpHistory.items.map((m, i) => (
                        <div key={i} className="text-zinc-500 truncate" title={m.content}>
                          <span className="text-zinc-400">{m.role}:</span> {m.content}
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              ))
            )}
            {desktopSessions.length > 0 && (
              <div className="border-t border-zinc-700 pt-1.5 space-y-1">
                <div className="text-zinc-500">桌面 SQLite 会话（可重新载入）</div>
                {desktopSessions.slice(0, 8).map((s) => (
                  <div key={s.sessionId} className="flex items-center justify-between gap-2 rounded bg-zinc-800/40 px-2 py-0.5">
                    <span className="text-zinc-400 truncate" title={s.sessionId}>
                      {s.title || s.sessionId} <span className="text-zinc-600">· {s.turnCount} 条</span>
                    </span>
                    <button
                      type="button"
                      onClick={() => void handleLoadDesktopSession(s.sessionId)}
                      className="text-zinc-400 hover:text-zinc-200 shrink-0"
                    >
                      载入
                    </button>
                  </div>
                ))}
              </div>
            )}
          </div>
        )}
        {mergeOpen && (
          <div className="mt-2 rounded-lg border border-zinc-700 bg-zinc-900 p-2.5 text-xs space-y-2 max-h-64 overflow-auto">
            <div className="flex items-center gap-1.5">
              <input
                value={checkpointName}
                onChange={(e) => setCheckpointName(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void handleSaveCheckpoint();
                }}
                placeholder="检查点名称（如 base / client-b）"
                className="flex-1 rounded bg-zinc-800 px-2 py-1 text-zinc-200 placeholder:text-zinc-600 outline-none"
              />
              <button
                type="button"
                onClick={() => void handleSaveCheckpoint()}
                className="rounded bg-zinc-800 px-2 py-1 text-zinc-300 hover:text-white shrink-0"
              >
                保存当前目录
              </button>
            </div>
            {checkpoints.length === 0 ? (
              <div className="text-zinc-600">暂无检查点。先保存基线，再在另一客户端改动后保存对方版本。</div>
            ) : (
              <div className="space-y-1">
                {checkpoints.map((cp) => (
                  <div key={cp.name} className="flex items-center justify-between gap-2 rounded bg-zinc-800/60 px-2 py-0.5">
                    <span className="text-zinc-300 truncate">
                      {cp.name} <span className="text-zinc-500">· {cp.fileCount} 文件</span>
                    </span>
                    <span className="flex items-center gap-2 shrink-0">
                      <button
                        type="button"
                        onClick={() => {
                          setBaseName(cp.name);
                          setMergeEdits({});
                          setEditingPath(null);
                        }}
                        className={cn(baseName === cp.name ? "text-brand-400" : "text-zinc-500 hover:text-zinc-200")}
                      >
                        基线
                      </button>
                      <button
                        type="button"
                        onClick={() => {
                          setTheirsName(cp.name);
                          setMergeEdits({});
                          setEditingPath(null);
                        }}
                        className={cn(theirsName === cp.name ? "text-brand-400" : "text-zinc-500 hover:text-zinc-200")}
                      >
                        对方
                      </button>
                      <button
                        type="button"
                        onClick={() => void handleDeleteCheckpoint(cp.name)}
                        className="text-zinc-500 hover:text-red-400"
                        title="删除检查点"
                      >
                        <Trash2 className="w-3.5 h-3.5" />
                      </button>
                    </span>
                  </div>
                ))}
                <div className="flex items-center gap-2 pt-1 text-zinc-500">
                  <span>基线 {baseName || "—"} · 对方 {theirsName || "—"}</span>
                  <span className="flex-1" />
                  <button
                    type="button"
                    onClick={() => void handlePreviewMerge()}
                    className="text-zinc-300 hover:text-white"
                  >
                    预览合并
                  </button>
                  <button
                    type="button"
                    onClick={() => void handleApplyMerge()}
                    className="text-brand-400 hover:text-brand-300"
                  >
                    应用合并
                  </button>
                </div>
              </div>
            )}
            {mergeReport && (
              <div className="border-t border-zinc-700 pt-1.5 space-y-1">
                <div className="flex items-center gap-2 text-zinc-500">
                  <span>
                    {mergeReport.applied ? "已应用" : "预览"} · {mergeReport.entries.length} 个文件
                  </span>
                  {mergeReport.applied && mergeReport.backupCheckpoint && (
                    <>
                      <span className="flex-1" />
                      <button
                        type="button"
                        onClick={() => void handleRollbackMerge(mergeReport.backupCheckpoint!)}
                        className="text-amber-400 hover:text-amber-300 shrink-0"
                        title="将受影响文件恢复到合并前状态"
                      >
                        回滚合并
                      </button>
                    </>
                  )}
                </div>
                {mergeReport.entries
                  .filter((e) => e.status !== "identical")
                  .map((e) => {
                    const isConflict = e.status === "conflict" || e.status === "delete_vs_modify";
                    const isEditable = e.status !== "binary" && e.status !== "skipped";
                    const isCustom = e.status === "custom" || Object.prototype.hasOwnProperty.call(mergeEdits, e.path);
                    const displayText = mergeEdits[e.path] ?? e.content ?? "";
                    return (
                      <div key={e.path} className="rounded bg-zinc-800/40 px-2 py-1 space-y-0.5">
                        <div className="flex items-center justify-between gap-2">
                          <span className="text-zinc-300 truncate" title={e.note}>
                            {e.path} <span className="text-zinc-500">· {isCustom ? "custom" : e.status}</span>
                          </span>
                          <span className="flex items-center gap-1.5 shrink-0">
                            {isConflict && !isCustom && (
                              <select
                                value={resolutions[e.path] ?? "auto"}
                                onChange={(ev) =>
                                  setResolutions((prev) => ({
                                    ...prev,
                                    [e.path]: ev.target.value as MergeStrategy,
                                  }))
                                }
                                className="rounded bg-zinc-800 text-zinc-200 px-1 py-0.5 outline-none"
                              >
                                <option value="markers">冲突标记</option>
                                <option value="ours">保留 ours</option>
                                <option value="theirs">采用 theirs</option>
                                <option value="auto">不覆盖</option>
                              </select>
                            )}
                            {!isConflict && !isCustom && <span className="text-zinc-600">自动</span>}
                            {isCustom && (
                              <button
                                type="button"
                                onClick={() => void handleDiscardEdit(e.path)}
                                className="text-zinc-500 hover:text-amber-300"
                                title="放弃手工编辑，恢复策略/自动合并结果"
                              >
                                还原
                              </button>
                            )}
                            {isEditable && (
                              <button
                                type="button"
                                onClick={() => setEditingPath(editingPath === e.path ? null : e.path)}
                                className="text-brand-400 hover:text-brand-300"
                                title="手工编辑最终合并内容（优先于策略）"
                              >
                                {editingPath === e.path ? "收起" : "编辑"}
                              </button>
                            )}
                          </span>
                        </div>
                        {editingPath === e.path ? (
                          <div className="space-y-1 pt-1">
                            <textarea
                              value={displayText}
                              onChange={(ev) =>
                                setMergeEdits((prev) => ({ ...prev, [e.path]: ev.target.value }))
                              }
                              rows={7}
                              spellCheck={false}
                              className="w-full bg-zinc-900 border border-zinc-700 rounded px-2 py-1.5 font-mono text-[11px] text-zinc-200 focus:outline-none focus:border-brand-500 resize-y"
                            />
                            <div className="flex items-center gap-3 text-[11px] text-zinc-500">
                              <button
                                type="button"
                                onClick={() => setEditingPath(null)}
                                className="text-brand-400 hover:text-brand-300"
                              >
                                完成编辑
                              </button>
                              <button
                                type="button"
                                onClick={() => void handleDiscardEdit(e.path)}
                                className="hover:text-amber-300"
                              >
                                还原自动结果
                              </button>
                            </div>
                          </div>
                        ) : (
                          (isConflict || isCustom) && displayText && (
                            <pre className="max-h-20 overflow-auto text-[10px] text-zinc-500 whitespace-pre-wrap">
                              {displayText.slice(0, 600)}
                            </pre>
                          )
                        )}
                      </div>
                    );
                  })}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
