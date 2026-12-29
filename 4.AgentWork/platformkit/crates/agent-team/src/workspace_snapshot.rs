// 工作目录文件快照与 diff（AW L2 执行层的验收证据）
//
// DAG 任务执行前后各采集一次工作目录指纹，按相对路径做 Added / Modified / Deleted 对比，
// 并把变动文件内容（有上限）渲染成文本证据交给 DagReviewer。
// 这样自动验收看到的是「工作目录真实发生了什么」，而不只是 CLI 执行器的 stdout 文本。
//
// 语义边界：快照仅作本地验收证据，不做 git commit / 回滚，也不触碰快照目录之外的路径。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::Path;

/// 单个文件指纹
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileFingerprint {
    /// 内容哈希（FNV-1a 64 位，进程内稳定）
    pub hash: u64,
    /// 字节数
    pub size: u64,
}

/// 工作目录文件快照（相对路径 → 指纹）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    /// 相对路径使用 `/` 分隔
    pub files: BTreeMap<String, FileFingerprint>,
}

/// 文件变动类型
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileDiffStatus {
    /// 新增
    Added,
    /// 修改
    Modified,
    /// 删除
    Deleted,
}

impl FileDiffStatus {
    /// 简短标记（A / M / D）
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
        }
    }
}

impl fmt::Display for FileDiffStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Added => write!(f, "added"),
            Self::Modified => write!(f, "modified"),
            Self::Deleted => write!(f, "deleted"),
        }
    }
}

/// 单个文件变动（含变动后的内容摘要，Deleted 为空）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileDiff {
    /// 相对路径
    pub path: String,
    /// 变动类型
    pub status: FileDiffStatus,
    /// 变动后的文本内容（截断到上限）
    pub content: String,
}

/// 两份快照之间的差异
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceDiff {
    /// 按相对路径排序的变动列表
    pub files: Vec<FileDiff>,
    /// 内容是否因超出上限被截断
    pub truncated: bool,
}

/// 快照最多采集的文件数
pub const MAX_SNAPSHOT_FILES: usize = 500;
/// 单个文件超过该字节数则跳过指纹采集
pub const MAX_SNAPSHOT_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// 渲染成验收证据时的总字符上限
pub const MAX_DIFF_EVIDENCE_CHARS: usize = 12000;
/// 单个文件在验收证据中的字符上限
pub const MAX_DIFF_FILE_CHARS: usize = 3000;

/// 快照时忽略的目录（构建产物、依赖、会话库与版本库）
const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".aw",
    "__pycache__",
    ".venv",
    "dist",
];

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn relative_key(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

impl WorkspaceSnapshot {
    /// 采集 `root` 下的文件指纹快照
    pub fn capture(root: &Path) -> Self {
        let mut files = BTreeMap::new();
        if !root.is_dir() {
            return Self { files };
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if path.is_dir() {
                    if !IGNORED_DIRS.contains(&name.as_str()) {
                        stack.push(path);
                    }
                    continue;
                }
                if !path.is_file() || files.len() >= MAX_SNAPSHOT_FILES {
                    continue;
                }
                let meta = match entry.metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if meta.len() > MAX_SNAPSHOT_FILE_BYTES {
                    continue;
                }
                let bytes = match std::fs::read(&path) {
                    Ok(b) => b,
                    Err(_) => continue,
                };
                files.insert(
                    relative_key(root, &path),
                    FileFingerprint {
                        hash: hash_bytes(&bytes),
                        size: bytes.len() as u64,
                    },
                );
            }
        }
        Self { files }
    }

    /// 与 `after` 快照做差异对比，读取变动文件的当前内容作为验收证据
    pub fn diff(&self, after: &Self, root: &Path) -> WorkspaceDiff {
        let mut paths: Vec<&String> = Vec::new();
        for key in self.files.keys().chain(after.files.keys()) {
            if !paths.contains(&key) {
                paths.push(key);
            }
        }
        paths.sort();

        let mut files = Vec::new();
        let mut truncated = false;
        for key in paths {
            let before = self.files.get(key);
            let after_fp = after.files.get(key);
            let status = match (before, after_fp) {
                (Some(b), Some(a)) if b == a => continue,
                (None, Some(_)) => FileDiffStatus::Added,
                (Some(_), None) => FileDiffStatus::Deleted,
                (Some(_), Some(_)) => FileDiffStatus::Modified,
                (None, None) => continue,
            };
            let content = if status == FileDiffStatus::Deleted {
                String::new()
            } else {
                let full = root.join(key);
                match std::fs::read_to_string(&full) {
                    Ok(text) => {
                        let chars: String = text.chars().take(MAX_DIFF_FILE_CHARS).collect();
                        if text.chars().count() > MAX_DIFF_FILE_CHARS {
                            truncated = true;
                        }
                        chars
                    }
                    Err(_) => format!("<二进制或不可读文件，{} 字节>", after_fp.map(|f| f.size).unwrap_or(0)),
                }
            };
            files.push(FileDiff {
                path: key.clone(),
                status,
                content,
            });
        }
        WorkspaceDiff { files, truncated }
    }
}

impl WorkspaceDiff {
    /// 变动路径列表（不含内容，用于回执展示）
    pub fn paths(&self) -> Vec<String> {
        self.files.iter().map(|f| f.path.clone()).collect()
    }

    /// 渲染为交给 DagReviewer 的文本证据
    pub fn render_evidence(&self) -> String {
        if self.files.is_empty() {
            return "## 工作目录文件快照\n（本任务未产生文件变化）".to_string();
        }
        let mut out = String::from("## 工作目录文件快照（验收证据）\n");
        for diff in &self.files {
            if out.len() >= MAX_DIFF_EVIDENCE_CHARS {
                out.push_str("\n（证据已截断）\n");
                break;
            }
            let remaining = MAX_DIFF_EVIDENCE_CHARS.saturating_sub(out.len());
            out.push_str(&format!("\n- {} {} ({})\n", diff.status.symbol(), diff.path, diff.status));
            if !diff.content.is_empty() {
                out.push_str("```\n");
                let body: String = diff.content.chars().take(remaining.saturating_sub(8)).collect();
                out.push_str(&body);
                out.push_str("\n```\n");
            }
        }
        if self.truncated && !out.contains("证据已截断") {
            out.push_str("\n（部分文件内容已截断）\n");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_diff_detects_add_modify_delete_and_ignores_dirs() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join("src/a.txt"), "v1").unwrap();
        std::fs::write(root.path().join("src/old.txt"), "delete me").unwrap();
        std::fs::write(root.path().join(".git/HEAD"), "ref: refs/heads/main").unwrap();

        let before = WorkspaceSnapshot::capture(root.path());
        assert!(before.files.contains_key("src/a.txt"));
        assert!(!before.files.contains_key(".git/HEAD"));

        std::fs::write(root.path().join("src/a.txt"), "v2").unwrap();
        std::fs::write(root.path().join("src/new.txt"), "created").unwrap();
        std::fs::remove_file(root.path().join("src/old.txt")).unwrap();

        let after = WorkspaceSnapshot::capture(root.path());
        let diff = before.diff(&after, root.path());
        assert_eq!(diff.files.len(), 3);
        assert_eq!(diff.files[0].path, "src/a.txt");
        assert_eq!(diff.files[0].status, FileDiffStatus::Modified);
        assert_eq!(diff.files[0].content, "v2");
        assert_eq!(diff.files[1].path, "src/new.txt");
        assert_eq!(diff.files[1].status, FileDiffStatus::Added);
        assert_eq!(diff.files[1].content, "created");
        assert_eq!(diff.files[2].path, "src/old.txt");
        assert_eq!(diff.files[2].status, FileDiffStatus::Deleted);

        let evidence = diff.render_evidence();
        assert!(evidence.contains("M src/a.txt"));
        assert!(evidence.contains("v2"));
        assert!(evidence.contains("A src/new.txt"));
        assert!(evidence.contains("created"));
        assert!(evidence.contains("D src/old.txt"));
        assert!(!evidence.contains(".git/HEAD"));
    }

    #[test]
    fn snapshot_unchanged_renders_empty_evidence() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("hello.txt"), "ok").unwrap();
        let a = WorkspaceSnapshot::capture(root.path());
        let b = WorkspaceSnapshot::capture(root.path());
        let diff = a.diff(&b, root.path());
        assert!(diff.files.is_empty());
        assert!(diff.render_evidence().contains("未产生文件变化"));
    }
}
