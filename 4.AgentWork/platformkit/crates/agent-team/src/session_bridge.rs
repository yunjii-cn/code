// 桌面端 SQLite 会话 ↔ 独立 ACP 会话历史双向桥接（§12）
//
// 背景：桌面端 ChatPanel 的对话原本只驱动本进程 AgentLoop（SQLite `SessionStore`），
// 而独立 ACP stdio 进程的历史落在 `<root>/.aw/acp-sessions/<id>.json`（`AcpSessionStore`）。
// 两套存储互不相通，导致「在 ACP 客户端聊到一半，桌面端看不到；在桌面端聊的会话，
// ACP 客户端也 session/load 不到」。
//
// 本模块只做**显式导入/导出**，不隐式改写外部客户端拥有的会话文件：
//   - `import_acp_session`：把任意 owner 的 ACP 会话读到 SQLite，同时派生一份
//     owner = `aw-desktop`（或调用方指定）的新 ACP 会话供桌面端继续对话，原文件不动。
//   - `export_messages_to_acp` / `export_session_to_acp`：把桌面端消息或 SQLite 会话
//     写成 ACP 会话文件，owner 由调用方指定，供匹配 clientInfo.name 的 ACP 进程 `session/load`。
//
// 身份边界：`session/load` 要求 `record.owner == clientInfo.name`，所以导出时必须显式指定
// 目标客户端标识；默认 `aw-desktop`，桌面端绝不冒充其他客户端身份回写其会话。

use crate::acp_session::{AcpSessionRecord, AcpSessionStore};
use crate::error::{Result, TeamError};
use crate::sessions::{SessionRecord, SessionStore, ToolCallTrace, TurnRecord};
use serde::{Deserialize, Serialize};
use std::path::Path;
use timeflow_ai::LlmMessage;

/// 桌面端与 ACP 共用的最小消息视图（避免 core 依赖桌面端 DTO）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BridgeMessage {
    pub role: String,
    pub content: String,
}

/// 桌面端导入 ACP 会话的结果
#[derive(Debug, Clone)]
pub struct ImportedSession {
    /// SQLite 会话 ID（`acp:<原 ACP 会话 ID>`）
    pub session_id: String,
    /// 派生出的桌面归属 ACP 会话 ID（可交给 `stream_agent_thinking` 继续对话）
    pub linked_acp_session_id: String,
    /// 导入后的完整历史（供前端直接渲染）
    pub messages: Vec<BridgeMessage>,
    /// 是否复用了此前导入的关联会话（重复导入不会产生重复会话堆积）
    pub deduplicated: bool,
}

/// 把一条 `LlmMessage` 转为 SQLite `TurnRecord`
///
/// `tool_calls` 保留为 `ToolCallTrace`（name + status=success），`tool_call_id` 不进入
/// SQLite 表结构；若需要严格的 tool-call 协议回执，请以 ACP 会话文件为准。
pub fn llm_message_to_turn(msg: &LlmMessage) -> TurnRecord {
    let mut turn = TurnRecord::new(&msg.role, &msg.content);
    if let Some(calls) = &msg.tool_calls {
        for call in calls {
            turn.tool_calls
                .push(ToolCallTrace::success(if call.name.is_empty() {
                    "unknown_tool"
                } else {
                    &call.name
                }));
        }
    }
    turn
}

/// 把 SQLite `TurnRecord` 转回 `LlmMessage`
pub fn turn_to_llm_message(turn: &TurnRecord) -> LlmMessage {
    LlmMessage {
        role: turn.role.clone(),
        content: turn.content.clone(),
        tool_call_id: None,
        tool_calls: None,
    }
}

/// `LlmMessage` 列表 → `BridgeMessage` 列表（前端展示用，过滤空 system 噪声由前端决定）
pub fn history_to_messages(history: &[LlmMessage]) -> Vec<BridgeMessage> {
    history
        .iter()
        .map(|m| BridgeMessage {
            role: m.role.clone(),
            content: m.content.clone(),
        })
        .collect()
}

/// ACP 会话记录 → SQLite 会话记录
///
/// ID 使用 `acp:<session_id>` 命名空间，避免与桌面端原生会话撞 ID；
/// `source_acp_session_id` 可选，写入 `source:<id>` 标签以便溯源。
pub fn acp_to_session(record: &AcpSessionRecord, source_acp_session_id: Option<&str>) -> SessionRecord {
    let title = record
        .history
        .iter()
        .find(|m| m.role == "user")
        .map(|m| m.content.chars().take(60).collect::<String>())
        .unwrap_or_else(|| format!("ACP 会话 {}", record.session_id));
    let mut session = SessionRecord::new(format!("acp:{}", record.session_id))
        .with_title(title)
        .with_employee(&record.owner)
        .with_tag("acp-import");
    if let Some(src) = source_acp_session_id {
        session.tags.push(format!("source:{src}"));
    }
    for msg in &record.history {
        session.push_turn(llm_message_to_turn(msg));
    }
    session
}


/// SQLite 会话记录 → ACP 会话记录
pub fn session_to_acp(
    session: &SessionRecord,
    session_id: String,
    cwd: &Path,
    owner: impl Into<String>,
) -> AcpSessionRecord {
    let mut record = AcpSessionRecord::new(session_id, cwd.to_path_buf(), owner.into());
    record.history = session.turns.iter().map(turn_to_llm_message).collect();
    record
}

/// 把消息视图列表转为 ACP `LlmMessage` 历史
pub fn messages_to_history(messages: &[BridgeMessage]) -> Vec<LlmMessage> {
    messages
        .iter()
        .filter(|m| m.role == "user" || m.role == "assistant")
        .map(|m| LlmMessage {
            role: m.role.clone(),
            content: m.content.clone(),
            tool_call_id: None,
            tool_calls: None,
        })
        .collect()
}

/// 导入某个 ACP 会话到桌面端：写 SQLite + 派生桌面归属 ACP 会话，原会话保持不变
pub fn import_acp_session(
    acp_dir: &Path,
    session_store: &SessionStore,
    acp_session_id: &str,
    cwd: &Path,
    desktop_owner: &str,
) -> Result<ImportedSession> {
    let acp_store = AcpSessionStore::open(acp_dir)?;
    let source = acp_store
        .load(acp_session_id)
        .map_err(|e| TeamError::Config(format!("读取 ACP 会话失败: {e}")))?
        .ok_or_else(|| TeamError::Config(format!("ACP 会话不存在: {acp_session_id}")))?;

    // 幂等：同一来源重复导入时复用既有派生会话，避免桌面端堆积重复会话与 ACP 文件
    let source_tag = format!("source:{acp_session_id}");
    let existing = session_store.list_recent(500)?.into_iter().find(|s| {
        s.tags.iter().any(|t| t == "acp-import")
            && s.tags.iter().any(|t| t == &source_tag)
            && s.session_id.starts_with("acp:")
    });
    let reused = existing.as_ref().and_then(|s| {
        let id = s.session_id.strip_prefix("acp:")?.to_string();
        acp_store
            .load(&id)
            .ok()
            .flatten()
            .map(|rec| rec.owner == desktop_owner)
            .unwrap_or(false)
            .then_some(id)
    });
    let deduplicated = reused.is_some();
    let linked_id = reused.unwrap_or_else(AcpSessionStore::generate_id);
    let mut derived =
        AcpSessionRecord::new(linked_id.clone(), cwd.to_path_buf(), desktop_owner.to_string());
    derived.history = source.history.clone();
    acp_store.save(&derived)?;

    let session = acp_to_session(&derived, Some(acp_session_id));
    session_store.save(&session)?;
    Ok(ImportedSession {
        session_id: session.session_id,
        linked_acp_session_id: linked_id,
        messages: history_to_messages(&source.history),
        deduplicated,
    })
}

/// 从 SQLite 会话中找回导入时记录的来源 ACP 会话 ID
pub fn source_acp_id(session: &SessionRecord) -> Option<&str> {
    session
        .tags
        .iter()
        .find_map(|tag| tag.strip_prefix("source:"))
}

/// 把桌面端消息导出为 ACP 会话文件（供匹配 owner 的独立 ACP 进程 `session/load`）
pub fn export_messages_to_acp(
    acp_dir: &Path,
    messages: &[BridgeMessage],
    cwd: &Path,
    owner: &str,
    session_id: Option<String>,
) -> Result<AcpSessionRecord> {
    let acp_store = AcpSessionStore::open(acp_dir)?;
    let mut record = AcpSessionRecord::new(
        session_id.unwrap_or_else(AcpSessionStore::generate_id),
        cwd.to_path_buf(),
        owner.to_string(),
    );
    record.history = messages_to_history(messages);
    acp_store.save(&record)?;
    Ok(record)
}

/// 把 SQLite 桌面会话导出为 ACP 会话文件
pub fn export_session_to_acp(
    acp_dir: &Path,
    session_store: &SessionStore,
    session_id: &str,
    cwd: &Path,
    owner: &str,
) -> Result<AcpSessionRecord> {
    let session = session_store
        .load(session_id)
        .map_err(|e| TeamError::Config(format!("读取桌面会话失败: {e}")))?
        .ok_or_else(|| TeamError::Config(format!("桌面会话不存在: {session_id}")))?;
    let acp_store = AcpSessionStore::open(acp_dir)?;
    let record = session_to_acp(&session, AcpSessionStore::generate_id(), cwd, owner);
    acp_store.save(&record)?;
    Ok(record)
}

/// 向已有 ACP 会话追加一轮问答（桌面端关联会话写回）
pub fn append_turn_to_acp(
    acp_dir: &Path,
    acp_session_id: &str,
    prompt: &str,
    reply: &str,
) -> Result<AcpSessionRecord> {
    let acp_store = AcpSessionStore::open(acp_dir)?;
    let mut record = acp_store
        .load(acp_session_id)
        .map_err(|e| TeamError::Config(format!("读取 ACP 会话失败: {e}")))?
        .ok_or_else(|| TeamError::Config(format!("ACP 会话不存在: {acp_session_id}")))?;
    record.history.push(LlmMessage::user(prompt));
    record
        .history
        .push(LlmMessage::assistant_tool_calls(Vec::new(), reply));
    record.updated_at = chrono::Utc::now().to_rfc3339();
    acp_store.save(&record)?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::ToolCallTrace;

    fn sqlite_store() -> SessionStore {
        SessionStore::open_in_memory().unwrap()
    }

    #[test]
    fn acp_import_creates_sqlite_and_derived_session_without_touching_source() {
        let dir = tempfile::tempdir().unwrap();
        let acp_dir = dir.path().join(".aw/acp-sessions");
        let store = AcpSessionStore::open(&acp_dir).unwrap();
        let mut src = AcpSessionRecord::new(
            "sess_external_1".to_string(),
            dir.path().to_path_buf(),
            "dyt".to_string(),
        );
        src.history.push(LlmMessage::user("读一下 README"));
        src.history.push(LlmMessage::assistant_tool_calls(
            vec![timeflow_ai::ToolCall {
                id: "c1".to_string(),
                name: "file/read".to_string(),
                arguments: "{}".to_string(),
            }],
            "已读取",
        ));
        store.save(&src).unwrap();

        let sqlite = sqlite_store();
        let imported = import_acp_session(
            &acp_dir,
            &sqlite,
            "sess_external_1",
            dir.path(),
            "aw-desktop",
        )
        .unwrap();

        assert_eq!(imported.session_id, format!("acp:{}", imported.linked_acp_session_id));
        assert_eq!(imported.messages.len(), 2);
        let loaded = sqlite.load(&imported.session_id).unwrap().unwrap();
        assert_eq!(loaded.turns.len(), 2);
        assert_eq!(loaded.turns[1].tool_calls[0].tool_name, "file/read");
        assert_eq!(source_acp_id(&loaded), Some("sess_external_1"));

        let derived = store.load(&imported.linked_acp_session_id).unwrap().unwrap();
        assert_eq!(derived.owner, "aw-desktop");
        assert_eq!(derived.history.len(), 2);
        // 原外部客户端会话保持不变
        let source_after = store.load("sess_external_1").unwrap().unwrap();
        assert_eq!(source_after.owner, "dyt");
        assert_eq!(source_after.history.len(), 2);
        assert!(!imported.deduplicated);
    }

    #[test]
    fn repeated_import_reuses_derived_session_and_refreshes_history() {
        let dir = tempfile::tempdir().unwrap();
        let acp_dir = dir.path().join(".aw/acp-sessions");
        let store = AcpSessionStore::open(&acp_dir).unwrap();
        let mut src = AcpSessionRecord::new(
            "sess_external_dup".to_string(),
            dir.path().to_path_buf(),
            "dyt".to_string(),
        );
        src.history.push(LlmMessage::user("第一轮"));
        store.save(&src).unwrap();

        let sqlite = sqlite_store();
        let first = import_acp_session(&acp_dir, &sqlite, "sess_external_dup", dir.path(), "aw-desktop")
            .unwrap();
        src.history.push(LlmMessage::user("第二轮"));
        store.save(&src).unwrap();
        let second = import_acp_session(&acp_dir, &sqlite, "sess_external_dup", dir.path(), "aw-desktop")
            .unwrap();

        assert!(!first.deduplicated);
        assert!(second.deduplicated);
        assert_eq!(first.session_id, second.session_id);
        assert_eq!(first.linked_acp_session_id, second.linked_acp_session_id);
        assert_eq!(sqlite.session_count().unwrap(), 1);
        assert_eq!(sqlite.load(&second.session_id).unwrap().unwrap().turns.len(), 2);
        assert_eq!(store.load(&second.linked_acp_session_id).unwrap().unwrap().history.len(), 2);
    }

    #[test]
    fn sqlite_session_exports_to_acp_and_appends_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let acp_dir = dir.path().join(".aw/acp-sessions");
        let sqlite = sqlite_store();
        let mut session = SessionRecord::new("desk-1").with_title("桌面对话");
        session.push_turn(
            TurnRecord::new("user", "写一个文件").with_tool_call(ToolCallTrace::success("file/write")),
        );
        session.push_turn(TurnRecord::new("assistant", "已写入 demo.txt"));
        sqlite.save(&session).unwrap();

        let exported = export_session_to_acp(&acp_dir, &sqlite, "desk-1", dir.path(), "dyt").unwrap();
        assert_eq!(exported.owner, "dyt");
        assert_eq!(exported.cwd, dir.path());
        assert_eq!(exported.history.len(), 2);

        let after = append_turn_to_acp(&acp_dir, &exported.session_id, "再读一次", "内容如下").unwrap();
        assert_eq!(after.history.len(), 4);
        assert_eq!(after.history[2].content, "再读一次");
        assert_eq!(after.history[3].content, "内容如下");
    }

    #[test]
    fn export_messages_filters_system_and_role_noise() {
        let dir = tempfile::tempdir().unwrap();
        let acp_dir = dir.path().join(".aw/acp-sessions");
        let rec = export_messages_to_acp(
            &acp_dir,
            &[
                BridgeMessage { role: "assistant".into(), content: "欢迎".into() },
                BridgeMessage { role: "user".into(), content: "你好".into() },
                BridgeMessage { role: "assistant".into(), content: "在".into() },
                BridgeMessage { role: "system".into(), content: "忽略".into() },
            ],
            dir.path(),
            "aw-desktop",
            Some("sess_manual_1".into()),
        )
        .unwrap();
        assert_eq!(rec.session_id, "sess_manual_1");
        assert_eq!(rec.history.len(), 3);
    }
}
