// ACP 常驻会话历史持久化（AW L2 执行层）
//
// P6b 的会话历史仅保存在 ACP 常驻进程内存中，进程重启后需重建会话。
// 本模块把每个会话的 cwd、完整对话历史与归属客户端落盘到
// <root>/.aw/acp-sessions/<sessionId>.json，配合 ACP `session/load` 跨进程恢复上下文。
//
// 写入采用「临时文件 + rename」原子替换，避免进程崩溃留下半截 JSON；
// 会话文件名只由受控的 session_id 构造，拒绝路径穿越。

use crate::error::{Result, TeamError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use timeflow_ai::LlmMessage;

/// 落盘的一条 ACP 会话记录
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpSessionRecord {
    pub session_id: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub history: Vec<LlmMessage>,
    /// 归属客户端标识（initialize.clientInfo.name / AW_ACP_CLIENT_ID）
    #[serde(default)]
    pub owner: String,
    pub created_at: String,
    pub updated_at: String,
}

impl AcpSessionRecord {
    pub fn new(session_id: String, cwd: PathBuf, owner: String) -> Self {
        let now = chrono::Utc::now().to_rfc3339();
        Self {
            session_id,
            cwd,
            history: Vec::new(),
            owner,
            created_at: now.clone(),
            updated_at: now,
        }
    }
}

/// ACP 会话仓库（每会话一个 JSON 文件）
#[derive(Debug, Clone)]
pub struct AcpSessionStore {
    dir: PathBuf,
}

impl AcpSessionStore {
    /// 默认目录：<root>/.aw/acp-sessions
    pub fn default_dir(root: impl AsRef<Path>) -> PathBuf {
        root.as_ref().join(".aw").join("acp-sessions")
    }

    /// 生成跨进程唯一的 ACP 会话 ID：`sess_{timestamp_ms}_{pid}_{seq}`
    pub fn generate_id() -> String {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("sess_{ms}_{}_{seq}", std::process::id())
    }

    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir).map_err(|e| {
            TeamError::Config(format!("创建 ACP 会话目录失败 {}: {e}", dir.display()))
        })?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file_for(&self, session_id: &str) -> Result<PathBuf> {
        if session_id.is_empty()
            || !session_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(TeamError::Config(format!(
                "非法 ACP 会话 ID: {session_id}"
            )));
        }
        Ok(self.dir.join(format!("{session_id}.json")))
    }

    /// 保存（或覆盖）会话记录；临时文件带会话与调用唯一后缀，避免并发写互相踩踏
    pub fn save(&self, record: &AcpSessionRecord) -> Result<()> {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let path = self.file_for(&record.session_id)?;
        let text = serde_json::to_string_pretty(record)
            .map_err(|e| TeamError::Config(format!("序列化 ACP 会话失败: {e}")))?;
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = self.dir.join(format!(
            ".{}.{}.{}.tmp",
            record.session_id,
            std::process::id(),
            seq
        ));
        std::fs::write(&tmp, text)
            .map_err(|e| TeamError::Config(format!("写入 ACP 会话临时文件失败: {e}")))?;
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(TeamError::Config(format!(
                "提交 ACP 会话文件失败: {e}"
            )));
        }
        Ok(())
    }

    /// 加载会话记录；不存在返回 None
    pub fn load(&self, session_id: &str) -> Result<Option<AcpSessionRecord>> {
        let path = self.file_for(session_id)?;
        if !path.exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| TeamError::Config(format!("读取 ACP 会话失败 {}: {e}", path.display())))?;
        if text.trim().is_empty() {
            return Ok(None);
        }
        let record: AcpSessionRecord = serde_json::from_str(&text)
            .map_err(|e| TeamError::Config(format!("解析 ACP 会话失败 {}: {e}", path.display())))?;
        Ok(Some(record))
    }

    /// 列出全部会话（按 updated_at 倒序）
    pub fn list(&self) -> Result<Vec<AcpSessionRecord>> {
        let mut items = Vec::new();
        let entries = std::fs::read_dir(&self.dir)
            .map_err(|e| TeamError::Config(format!("遍历 ACP 会话目录失败: {e}")))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            match self.load(stem) {
                Ok(Some(rec)) => items.push(rec),
                // 忽略损坏或残留的单个会话文件，不影响列表
                _ => continue,
            }
        }
        items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(items)
    }

    /// 删除会话；不存在返回 false
    pub fn delete(&self, session_id: &str) -> Result<bool> {
        let path = self.file_for(session_id)?;
        if !path.exists() {
            return Ok(false);
        }
        std::fs::remove_file(&path)
            .map_err(|e| TeamError::Config(format!("删除 ACP 会话失败: {e}")))?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_store_roundtrip_and_list() {
        let dir = tempfile::tempdir().unwrap();
        let store = AcpSessionStore::open(dir.path().join(".aw/acp-sessions")).unwrap();
        let mut rec = AcpSessionRecord::new(
            "sess_1".to_string(),
            dir.path().to_path_buf(),
            "client-A".to_string(),
        );
        rec.history.push(LlmMessage::user("问题一"));
        rec.history.push(LlmMessage::assistant_tool_calls(
            Vec::new(),
            "答复一",
        ));
        store.save(&rec).unwrap();

        let loaded = store.load("sess_1").unwrap().unwrap();
        assert_eq!(loaded.owner, "client-A");
        assert_eq!(loaded.history.len(), 2);
        assert_eq!(loaded.history[0].content, "问题一");
        assert_eq!(store.list().unwrap().len(), 1);
        assert!(store.delete("sess_1").unwrap());
        assert!(store.load("sess_1").unwrap().is_none());
    }

    #[test]
    fn session_store_rejects_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let store = AcpSessionStore::open(dir.path()).unwrap();
        assert!(store.load("../../evil").is_err());
        assert!(store.delete("sess/../x").is_err());
    }
}
