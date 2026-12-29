// 工作目录并发租约仲裁（ACP 多客户端协作）
//
// 同一工作目录可能被多个 ACP 客户端（编辑器 / 桌面端 / CLI 代理）同时打开，
// 若并发写文件会互相覆盖。本模块以 <root>/.aw/workspace-lease.json 作为
// 「单例租约」：
//   - 原子 create_new 抢占，避免两个进程同时拿到所有权；
//   - 租约带 TTL 与心跳续期，进程异常退出后过期可被接管；
//   - 同一 owner 重入（同客户端多开会话）允许并刷新租约；
//   - 释放 / 续期均校验 token，防止误删新持有者的租约。

use crate::error::TeamError;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

/// 默认租约有效期（秒）
pub const DEFAULT_LEASE_TTL_SECS: u64 = 60;

/// 工作目录租约内容
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceLease {
    /// 本次持有的唯一令牌（续期/释放的身份凭据）
    pub token: String,
    /// 客户端标识（initialize.clientInfo.name / AW_ACP_CLIENT_ID）
    pub owner: String,
    pub session_id: String,
    pub cwd: PathBuf,
    pub pid: u32,
    pub acquired_at: String,
    pub heartbeat_at: String,
    /// 过期时间（Unix 毫秒）
    pub expires_at_ms: i64,
}

impl WorkspaceLease {
    pub fn is_expired(&self) -> bool {
        now_ms() >= self.expires_at_ms
    }
}

/// 租约错误
#[derive(Debug)]
pub enum LeaseError {
    /// 已被其他客户端持有
    Conflict(WorkspaceLease),
    /// 本客户端租约已丢失（文件被移除或 token 变更）
    Lost,
    /// IO / 解析错误
    Io(TeamError),
}

impl From<TeamError> for LeaseError {
    fn from(e: TeamError) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict(lease) => write!(
                f,
                "工作目录租约由其他客户端持有: owner={} session={} pid={}",
                lease.owner, lease.session_id, lease.pid
            ),
            Self::Lost => write!(f, "工作目录租约已丢失或被接管"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn write_atomic(path: &Path, lease: &WorkspaceLease) -> Result<(), TeamError> {
    let text = serde_json::to_string_pretty(lease)
        .map_err(|e| TeamError::Config(format!("序列化工作目录租约失败: {e}")))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)
        .map_err(|e| TeamError::Config(format!("写入租约临时文件失败: {e}")))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| TeamError::Config(format!("提交租约文件失败: {e}")))?;
    Ok(())
}

/// 工作目录租约仓库
#[derive(Debug, Clone)]
pub struct WorkspaceLeaseStore {
    path: PathBuf,
}

impl WorkspaceLeaseStore {
    /// 默认路径：<root>/.aw/workspace-lease.json
    pub fn default_path(root: impl AsRef<Path>) -> PathBuf {
        root.as_ref().join(".aw").join("workspace-lease.json")
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self, LeaseError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                LeaseError::Io(TeamError::Config(format!(
                    "创建租约目录失败 {}: {e}",
                    parent.display()
                )))
            })?;
        }
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 读取当前租约；文件刚创建时短暂等待写入完成
    pub fn current(&self) -> Result<Option<WorkspaceLease>, LeaseError> {
        for attempt in 0..8 {
            if !self.path.exists() {
                return Ok(None);
            }
            let text = std::fs::read_to_string(&self.path)
                .map_err(|e| LeaseError::Io(TeamError::Config(format!("读取租约失败: {e}"))))?;
            if !text.trim().is_empty() {
                let lease: WorkspaceLease = serde_json::from_str(&text).map_err(|e| {
                    LeaseError::Io(TeamError::Config(format!("解析租约失败: {e}")))
                })?;
                return Ok(Some(lease));
            }
            if attempt < 7 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        Ok(None)
    }

    /// 抢占租约（同 owner 重入、过期接管、其他 owner 冲突）
    pub fn acquire(
        &self,
        owner: String,
        session_id: String,
        cwd: PathBuf,
        ttl_secs: u64,
    ) -> Result<WorkspaceLeaseGuard, LeaseError> {
        for _ in 0..3 {
            // 原子创建：两个进程同时调用时只有一个能成功
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&self.path);
            match file.as_mut() {
                Ok(f) => {
                    let now = chrono::Utc::now().to_rfc3339();
                    let lease = WorkspaceLease {
                        token: format!("lease_{}_{}", now_ms(), std::process::id()),
                        owner,
                        session_id,
                        cwd,
                        pid: std::process::id(),
                        acquired_at: now.clone(),
                        heartbeat_at: now,
                        expires_at_ms: now_ms() + (ttl_secs as i64) * 1000,
                    };
                    let text = serde_json::to_string_pretty(&lease).map_err(|e| {
                        LeaseError::Io(TeamError::Config(format!("序列化租约失败: {e}")))
                    })?;
                    f.write_all(text.as_bytes()).map_err(|e| {
                        LeaseError::Io(TeamError::Config(format!("写入租约失败: {e}")))
                    })?;
                    f.flush().map_err(|e| {
                        LeaseError::Io(TeamError::Config(format!("刷新租约失败: {e}")))
                    })?;
                    return Ok(WorkspaceLeaseGuard {
                        store: self.clone(),
                        lease,
                        ttl_secs,
                    });
                }
                Err(_) => {}
            }
            drop(file);

            let Some(existing) = self.current()? else {
                // 文件已被删除，直接重试抢占
                continue;
            };
            if existing.is_expired() {
                // 二次确认 token 未变，避免删掉刚被别人续期的租约
                if self.current()?.map(|l| l.token) == Some(existing.token.clone()) {
                    let _ = std::fs::remove_file(&self.path);
                }
                continue;
            }
            if existing.owner == owner {
                // 同客户端重入：保留 token，刷新 session_id 与过期时间
                let mut renewed = existing;
                renewed.session_id = session_id;
                renewed.cwd = cwd;
                renewed.heartbeat_at = chrono::Utc::now().to_rfc3339();
                renewed.expires_at_ms = now_ms() + (ttl_secs as i64) * 1000;
                write_atomic(&self.path, &renewed)?;
                return Ok(WorkspaceLeaseGuard {
                    store: self.clone(),
                    lease: renewed,
                    ttl_secs,
                });
            }
            return Err(LeaseError::Conflict(existing));
        }
        Err(LeaseError::Io(TeamError::Config(
            "工作目录租约抢占失败，请重试".to_string(),
        )))
    }
}

/// 持有的工作目录租约（Drop 时按 token 自动释放）
#[derive(Debug)]
pub struct WorkspaceLeaseGuard {
    store: WorkspaceLeaseStore,
    lease: WorkspaceLease,
    ttl_secs: u64,
}

impl WorkspaceLeaseGuard {
    pub fn lease(&self) -> &WorkspaceLease {
        &self.lease
    }

    /// 心跳续期；若租约丢失或已被其他 token 接管则返回 Lost
    pub fn renew(&mut self) -> Result<(), LeaseError> {
        let Some(current) = self.store.current()? else {
            return Err(LeaseError::Lost);
        };
        if current.token != self.lease.token || current.owner != self.lease.owner {
            return Err(LeaseError::Lost);
        }
        self.lease.heartbeat_at = chrono::Utc::now().to_rfc3339();
        self.lease.expires_at_ms = now_ms() + (self.ttl_secs as i64) * 1000;
        write_atomic(&self.store.path, &self.lease)?;
        Ok(())
    }

    /// 显式释放（仅当仍是本 token 持有者）
    pub fn release(&self) {
        if let Ok(Some(current)) = self.store.current() {
            if current.token == self.lease.token {
                let _ = std::fs::remove_file(&self.store.path);
            }
        }
    }
}

impl Drop for WorkspaceLeaseGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_acquire_reentrant_renew_and_release() {
        let dir = tempfile::tempdir().unwrap();
        let store = WorkspaceLeaseStore::open(WorkspaceLeaseStore::default_path(dir.path())).unwrap();
        let mut guard = store
            .acquire("client-A".into(), "sess_1".into(), dir.path().into(), 60)
            .unwrap();
        assert_eq!(guard.lease().owner, "client-A");
        assert!(store.current().unwrap().is_some());

        // 同 owner 重入
        let mut guard2 = store
            .acquire("client-A".into(), "sess_2".into(), dir.path().into(), 60)
            .unwrap();
        assert_eq!(guard2.lease().session_id, "sess_2");
        let _ = guard.renew(); // 允许，token 相同

        // 其他 owner 冲突
        let err = store
            .acquire("client-B".into(), "sess_3".into(), dir.path().into(), 60)
            .unwrap_err();
        match err {
            LeaseError::Conflict(lease) => assert_eq!(lease.owner, "client-A"),
            other => panic!("预期冲突，实际 {other:?}"),
        }

        guard2.release();
        assert!(store.current().unwrap().is_none());
        assert!(matches!(guard.renew(), Err(LeaseError::Lost)));

        // 释放后 client-B 可抢占
        let guard_b = store
            .acquire("client-B".into(), "sess_3".into(), dir.path().into(), 60)
            .unwrap();
        assert_eq!(guard_b.lease().owner, "client-B");
    }

    #[test]
    fn expired_lease_can_be_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let store = WorkspaceLeaseStore::open(WorkspaceLeaseStore::default_path(dir.path())).unwrap();
        let mut stale = store
            .acquire("client-A".into(), "sess_1".into(), dir.path().into(), 60)
            .unwrap();
        stale.lease.expires_at_ms = now_ms() - 1000;
        write_atomic(&store.path, stale.lease()).unwrap();
        drop(stale);

        let takeover = store
            .acquire("client-B".into(), "sess_2".into(), dir.path().into(), 60)
            .unwrap();
        assert_eq!(takeover.lease().owner, "client-B");
    }
}
