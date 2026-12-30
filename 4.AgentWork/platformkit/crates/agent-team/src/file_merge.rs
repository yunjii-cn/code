// 文件级 diff 合并策略与工作目录检查点（§12）
//
// 语义边界：工作目录租约仍是主保护机制（同一时刻仅一个客户端持有写租约）。
// 本模块不绕过租约做实时并发写，而是处理「多客户端各自产生改动后，如何安全地
// 把差异合并回被租约保护的目录」这一显式流程：
//   1. `save_checkpoint` 把某时刻的工作目录保存为只读检查点（基线 / 客户端副本）；
//   2. `merge_directories` 以 base / ours / theirs 三路 diff 逐文件计算合并结果，
//      不重叠改动自动合并，同区域分歧产生冲突标记与结构化报告；
//   3. 仅冲突文件可按 `MergeStrategy`（Auto/Ours/Theirs/Markers）逐文件指定解决策略；
//   4. `apply=true` 才写入 ours 目录，写文件使用临时文件 + rename，且绝不越出 ours 根。

use crate::error::{Result, TeamError};
use crate::workspace_snapshot::WorkspaceSnapshot;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// 冲突文件的解决策略
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStrategy {
    /// 仅预览/报告冲突，不覆盖 ours 文件（默认，最安全）
    #[default]
    Auto,
    /// 保留 ours 版本
    Ours,
    /// 采用 theirs 版本
    Theirs,
    /// 写入带 `<<<<<<< / ======= / >>>>>>>` 冲突标记的合并文本
    Markers,
}

impl MergeStrategy {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "ours" => Ok(Self::Ours),
            "theirs" => Ok(Self::Theirs),
            "markers" => Ok(Self::Markers),
            other => Err(TeamError::Config(format!("未知合并策略: {other}"))),
        }
    }
}

/// 单文件合并结果状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStatus {
    /// 三方一致
    Identical,
    /// 仅 ours 有该文件
    OursOnly,
    /// 仅 theirs 有该文件
    TheirsOnly,
    /// 无冲突自动合并（含一侧未改、双方相同修改、不重叠修改）
    AutoMerged,
    /// 双方对同一区域做了不同修改
    Conflict,
    /// 一方删除、另一方修改
    DeleteVsModify,
    /// 二进制或不可读文件，跳过
    Binary,
    /// 超过体积/行数上限，跳过
    Skipped,
    /// 用户手工编辑后的最终内容
    Custom,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileMergeEntry {
    pub path: String,
    pub status: MergeStatus,
    pub strategy: MergeStrategy,
    /// 该文件的冲突块数量
    pub conflicts: usize,
    /// 合并后内容；None 表示删除或不写入
    pub content: Option<String>,
    /// 说明（跳过原因、冲突摘要等）
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeReport {
    pub base: String,
    pub ours: String,
    pub theirs: String,
    /// 是否已实际写入 ours 目录
    pub applied: bool,
    pub entries: Vec<FileMergeEntry>,
    /// apply=true 时自动生成的合并前备份检查点名（可用于回滚）
    #[serde(default)]
    pub backup_checkpoint: Option<String>,
}

impl MergeReport {
    pub fn conflict_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| matches!(e.status, MergeStatus::Conflict | MergeStatus::DeleteVsModify))
            .count()
    }

    pub fn auto_merged_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| e.status == MergeStatus::AutoMerged)
            .count()
    }

    pub fn has_conflicts(&self) -> bool {
        self.conflict_count() > 0
    }
}

/// 检查点元信息（桌面端 DTO 使用 camelCase）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointInfo {
    pub name: String,
    pub created_at: String,
    pub file_count: usize,
    /// 仅合并自动备份包含受影响路径清单；普通检查点为 None
    #[serde(default)]
    pub paths: Option<Vec<String>>,
}

/// 单个文件上限（与 WorkspaceSnapshot 对齐）
pub const MAX_MERGE_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// 超过该行数则不做自动行级三路合并，直接报冲突（避免 LCS DP 内存爆炸）
pub const MAX_MERGE_LINES: usize = 800;
/// 检查点根目录（相对于工作目录）
pub const CHECKPOINT_SUBDIR: &str = ".aw/workspace-checkpoints";

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".aw",
    "__pycache__",
    ".venv",
    "dist",
];

fn err(msg: impl Into<String>) -> TeamError {
    TeamError::Config(msg.into())
}

fn safe_checkpoint_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || name == "."
        || name == ".."
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return Err(err(format!(
            "非法检查点名称（仅允许 1~64 位字母数字与 _ - .）: {name}"
        )));
    }
    Ok(())
}

fn safe_rel_key(key: &str) -> Result<()> {
    if key.is_empty()
        || key.starts_with('/')
        || key.contains('\\')
        || key.split('/').any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(err(format!("非法相对路径: {key}")));
    }
    Ok(())
}

fn collect_files(dir: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut files = BTreeMap::new();
    if !dir.is_dir() {
        return Ok(files);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let entries = match std::fs::read_dir(&cur) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_dir() {
                if !IGNORED_DIRS.contains(&name.as_str()) {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() || files.len() >= 500 {
                continue;
            }
            let rel = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            safe_rel_key(&rel)?;
            files.insert(rel, path);
        }
    }
    Ok(files)
}

fn read_text(path: &Path) -> Result<Option<Option<String>>> {
    // Ok(None) = 超过体积上限；Ok(Some(None)) = 二进制/不可读；Ok(Some(Some(text))) = 正常文本
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return Ok(Some(None)),
    };
    if meta.len() > MAX_MERGE_FILE_BYTES {
        return Ok(None);
    }
    Ok(Some(std::fs::read_to_string(path).ok()))
}

fn split_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split_inclusive('\n').map(|s| s.to_string()).collect()
}

fn join_lines(lines: &[String]) -> String {
    lines.concat()
}

fn render_conflict(ours: &[String], theirs: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    out.push("<<<<<<< ours\n".to_string());
    out.extend_from_slice(ours);
    if !ours.is_empty() && !ours.last().unwrap().ends_with('\n') {
        out.push("\n".to_string());
    }
    out.push("=======\n".to_string());
    out.extend_from_slice(theirs);
    if !theirs.is_empty() && !theirs.last().unwrap().ends_with('\n') {
        out.push("\n".to_string());
    }
    out.push(">>>>>>> theirs\n".to_string());
    out
}

// ===== 行级 diff3 三路合并 =====

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Ours,
    Theirs,
}

#[derive(Debug, Clone)]
struct Hunk {
    base_start: usize,
    base_end: usize,
    lines: Vec<String>,
}

#[derive(Debug, Clone)]
struct Change {
    side: Side,
    start: usize,
    end: usize,
    lines: Vec<String>,
}

#[derive(Debug, Clone)]
enum Piece {
    Content(Vec<String>),
    Conflict { ours: Vec<String>, theirs: Vec<String> },
}

/// LCS 对齐，返回严格递增的 (base 下标, side 下标) 匹配对
fn lcs_matches(base: &[String], side: &[String]) -> Vec<(usize, usize)> {
    let n = base.len();
    let m = side.len();
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if base[i] == side[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut matches = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if base[i] == side[j] {
            matches.push((i, j));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    matches
}

fn extract_hunks(base: &[String], side: &[String], matches: &[(usize, usize)]) -> Vec<Hunk> {
    let mut hunks = Vec::new();
    let (mut b, mut s) = (0usize, 0usize);
    for &(bi, si) in matches {
        if bi > b || si > s {
            hunks.push(Hunk {
                base_start: b,
                base_end: bi,
                lines: side[s..si].to_vec(),
            });
        }
        b = bi + 1;
        s = si + 1;
    }
    if b < base.len() || s < side.len() {
        hunks.push(Hunk {
            base_start: b,
            base_end: base.len(),
            lines: side[s..].to_vec(),
        });
    }
    hunks
}

/// 将同一重叠区间内某侧的所有改动应用到 base 切片
fn apply_change_group(base: &[String], offset: usize, changes: &[&Change]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    for ch in changes {
        let start = ch.start.saturating_sub(offset);
        let end = ch.end.saturating_sub(offset).min(base.len());
        if start > cursor {
            out.extend_from_slice(&base[cursor..start]);
        }
        out.extend_from_slice(&ch.lines);
        cursor = end;
    }
    if cursor < base.len() {
        out.extend_from_slice(&base[cursor..]);
    }
    out
}

/// 三路行级合并；返回（合并文本, 冲突块数量）
pub fn three_way_merge_lines(
    base: &[String],
    ours: &[String],
    theirs: &[String],
) -> (String, usize) {
    if base.len() > MAX_MERGE_LINES || ours.len() > MAX_MERGE_LINES || theirs.len() > MAX_MERGE_LINES {
        let note = format!("文件超过 {MAX_MERGE_LINES} 行，跳过自动三路合并\n");
        let mut out = render_conflict(ours, theirs);
        out.insert(0, note);
        return (join_lines(&out), 1);
    }

    let mut changes = Vec::new();
    for (side_own, side_lines) in [(Side::Ours, ours), (Side::Theirs, theirs)] {
        for h in extract_hunks(base, side_lines, &lcs_matches(base, side_lines)) {
            changes.push(Change {
                side: side_own,
                start: h.base_start,
                end: h.base_end,
                lines: h.lines,
            });
        }
    }
    changes.sort_by(|a, b| {
        (a.start, a.end, a.side as u8).cmp(&(b.start, b.end, b.side as u8))
    });

    let mut pieces: Vec<Piece> = Vec::new();
    let mut cursor = 0usize;
    let mut idx = 0usize;
    while idx < changes.len() {
        let start = changes[idx].start;
        let mut end = changes[idx].end;
        let mut group_end = idx + 1;
        while group_end < changes.len() && changes[group_end].start < end {
            end = end.max(changes[group_end].end);
            group_end += 1;
        }
        if start > cursor {
            pieces.push(Piece::Content(base[cursor..start].to_vec()));
        }
        let group = &changes[idx..group_end];
        let slice = &base[start..end.min(base.len())];
        let ours_changes = group.iter().filter(|c| c.side == Side::Ours).collect::<Vec<_>>();
        let theirs_changes = group.iter().filter(|c| c.side == Side::Theirs).collect::<Vec<_>>();
        match (!ours_changes.is_empty(), !theirs_changes.is_empty()) {
            (true, true) => {
                let ours_lines = apply_change_group(slice, start, &ours_changes);
                let theirs_lines = apply_change_group(slice, start, &theirs_changes);
                if ours_lines == theirs_lines {
                    pieces.push(Piece::Content(ours_lines));
                } else {
                    pieces.push(Piece::Conflict {
                        ours: ours_lines,
                        theirs: theirs_lines,
                    });
                }
            }
            (true, false) => pieces.push(Piece::Content(apply_change_group(slice, start, &ours_changes))),
            (false, true) => pieces.push(Piece::Content(apply_change_group(slice, start, &theirs_changes))),
            (false, false) => unreachable!(),
        }
        cursor = end;
        idx = group_end;
    }
    if cursor < base.len() {
        pieces.push(Piece::Content(base[cursor..].to_vec()));
    }

    let mut out = Vec::new();
    let mut conflicts = 0usize;
    for piece in pieces {
        match piece {
            Piece::Content(lines) => out.extend_from_slice(&lines),
            Piece::Conflict { ours, theirs } => {
                conflicts += 1;
                out.extend_from_slice(&render_conflict(&ours, &theirs));
            }
        }
    }
    (join_lines(&out), conflicts)
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| err(format!("创建目录失败 {}: {e}", parent.display())))?;
    }
    let tmp = path.with_extension(format!(
        "awmerge-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&tmp, content).map_err(|e| err(format!("写入临时文件失败: {e}")))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err(format!("提交合并文件失败 {}: {e}", path.display())));
    }
    Ok(())
}

/// 目录级三路合并；`apply=false` 仅产出预览报告，`apply=true` 才写入 ours 目录
pub fn merge_directories(
    base: &Path,
    ours: &Path,
    theirs: &Path,
    resolutions: &BTreeMap<String, MergeStrategy>,
    apply: bool,
) -> Result<MergeReport> {
    merge_directories_with_edits(base, ours, theirs, resolutions, &BTreeMap::new(), apply)
}

/// 与 `merge_directories` 相同，额外接受 `edits`：用户对指定路径手工编辑后的最终文本。
///
/// 手工编辑优先级高于 `MergeStrategy`，会覆盖该文件的冲突/自动合并结果；
/// 仅允许编辑出现在三方差异清单中的文本文件，并受同样的路径安全与体积上限保护。
pub fn merge_directories_with_edits(
    base: &Path,
    ours: &Path,
    theirs: &Path,
    resolutions: &BTreeMap<String, MergeStrategy>,
    edits: &BTreeMap<String, String>,
    apply: bool,
) -> Result<MergeReport> {
    let base_files = collect_files(base)?;
    let ours_files = collect_files(ours)?;
    let theirs_files = collect_files(theirs)?;
    let mut paths: BTreeSet<String> = BTreeSet::new();
    paths.extend(base_files.keys().cloned());
    paths.extend(ours_files.keys().cloned());
    paths.extend(theirs_files.keys().cloned());

    let mut entries = Vec::new();
    for path in paths {
        safe_rel_key(&path)?;
        let b_text = match base_files.get(&path) {
            Some(p) => read_text(p)?,
            None => Some(None), // base 中不存在视为空
        };
        let o_text = match ours_files.get(&path) {
            Some(p) => read_text(p)?,
            None => Some(None),
        };
        let t_text = match theirs_files.get(&path) {
            Some(p) => read_text(p)?,
            None => Some(None),
        };
        let strategy = resolutions.get(&path).copied().unwrap_or_default();
        let ours_exists = ours_files.contains_key(&path);
        let theirs_exists = theirs_files.contains_key(&path);
        let base_exists = base_files.contains_key(&path);

        let mut entry = FileMergeEntry {
            path: path.clone(),
            status: MergeStatus::Identical,
            strategy,
            conflicts: 0,
            content: None,
            note: String::new(),
        };

        if b_text.is_none() || o_text.is_none() || t_text.is_none() {
            entry.status = MergeStatus::Skipped;
            entry.note = "文件超过体积上限，跳过合并".to_string();
            entries.push(entry);
            continue;
        }
        if !(o_text.as_ref().unwrap().is_some() || !ours_exists)
            || !(t_text.as_ref().unwrap().is_some() || !theirs_exists)
        {
            entry.status = MergeStatus::Binary;
            entry.note = "二进制或不可读文件，跳过合并".to_string();
            entries.push(entry);
            continue;
        }
        let b = base_exists.then(|| b_text.unwrap().unwrap_or_default());
        let o = ours_exists.then(|| o_text.unwrap().unwrap_or_default());
        let t = theirs_exists.then(|| t_text.unwrap().unwrap_or_default());

        // 三方完全一致（含三方均删除）
        if b == o && o == t {
            entry.status = MergeStatus::Identical;
            entry.note = "三方一致".to_string();
            entries.push(entry);
            continue;
        }
        // ours 未改，theirs 变化（含 theirs 删除 / theirs 新增）
        if o == b {
            if t.is_none() {
                entry.status = MergeStatus::AutoMerged;
                entry.note = "theirs 删除文件，自动应用".to_string();
            } else {
                entry.status = if b.is_none() {
                    MergeStatus::TheirsOnly
                } else {
                    MergeStatus::AutoMerged
                };
                entry.content = t.clone();
                entry.note = "采用 theirs 改动".to_string();
            }
            entries.push(entry);
            continue;
        }
        // theirs 未改，ours 变化（含 ours 删除 / ours 新增）
        if t == b {
            if o.is_none() {
                entry.status = MergeStatus::AutoMerged;
                entry.note = "ours 删除文件，保留删除".to_string();
            } else {
                entry.status = if b.is_none() {
                    MergeStatus::OursOnly
                } else {
                    MergeStatus::AutoMerged
                };
                entry.content = o.clone();
                entry.note = "保留 ours 改动".to_string();
            }
            entries.push(entry);
            continue;
        }
        // 双方做了相同的新增/修改/删除
        if o == t {
            entry.status = MergeStatus::AutoMerged;
            entry.content = o.clone();
            entry.note = "双方改动一致，自动去重".to_string();
            entries.push(entry);
            continue;
        }
        // 删除 vs 修改
        if o.is_none() || t.is_none() {
            entry.status = MergeStatus::DeleteVsModify;
            entry.conflicts = 1;
            let survivor = o.as_ref().or(t.as_ref()).cloned().unwrap_or_default();
            entry.content = match strategy {
                MergeStrategy::Ours => o.clone(),
                MergeStrategy::Theirs => t.clone(),
                MergeStrategy::Markers => {
                    let marker = if o.is_none() {
                        "<<<<<<< ours\n（已删除）\n=======\n"
                    } else {
                        "<<<<<<< ours\n"
                    };
                    let mut out = marker.to_string() + &survivor;
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(if t.is_none() {
                        "=======\n（已删除）\n>>>>>>> theirs\n"
                    } else {
                        ">>>>>>> theirs\n"
                    });
                    Some(out)
                }
                MergeStrategy::Auto => None,
            };
            entry.note = "一方删除、另一方修改，需显式策略".to_string();
            entries.push(entry);
            continue;
        }

        // 双方对同一文件做了不同修改：行级 diff3
        let base_lines = split_lines(b.as_deref().unwrap_or(""));
        let ours_lines = split_lines(o.as_deref().unwrap_or(""));
        let theirs_lines = split_lines(t.as_deref().unwrap_or(""));
        let (merged, conflicts) = three_way_merge_lines(&base_lines, &ours_lines, &theirs_lines);
        if conflicts == 0 {
            entry.status = MergeStatus::AutoMerged;
            entry.content = Some(merged);
            entry.note = "不重叠改动自动合并".to_string();
        } else {
            entry.status = MergeStatus::Conflict;
            entry.conflicts = conflicts;
            entry.content = match strategy {
                MergeStrategy::Ours => o.clone(),
                MergeStrategy::Theirs => t.clone(),
                MergeStrategy::Markers => Some(merged),
                MergeStrategy::Auto => None,
            };
            entry.note = format!("{conflicts} 处同区域冲突，需显式策略");
        }
        entries.push(entry);
    }

    // 应用用户手工编辑：优先于策略，仅允许三方差异清单内的文本文件
    for (path, text) in edits {
        safe_rel_key(path)?;
        if text.len() as u64 > MAX_MERGE_FILE_BYTES {
            return Err(err(format!("手工编辑内容超过体积上限: {path}")));
        }
        let Some(entry) = entries.iter_mut().find(|e| e.path == *path) else {
            return Err(err(format!("手工编辑路径不在合并清单中: {path}")));
        };
        if matches!(entry.status, MergeStatus::Binary | MergeStatus::Skipped) {
            return Err(err(format!("二进制或超限文件不允许手工编辑: {path}")));
        }
        entry.status = MergeStatus::Custom;
        entry.content = Some(text.clone());
        entry.conflicts = 0;
        entry.note = "用户手工编辑合并结果".to_string();
    }

    let mut report = MergeReport {
        base: base.display().to_string(),
        ours: ours.display().to_string(),
        theirs: theirs.display().to_string(),
        applied: apply,
        entries,
        backup_checkpoint: None,
    };

    if apply {
        // 应用前先为所有受影响路径建立精确备份；备份失败则不改动 ours
        let mut affected = Vec::new();
        for entry in &report.entries {
            let target = ours.join(&entry.path);
            if !target.starts_with(ours) {
                return Err(err(format!("合并目标越出 ours 目录: {}", entry.path)));
            }
            let will_write = entry.content.is_some();
            let will_delete = entry.content.is_none()
                && entry.status == MergeStatus::AutoMerged
                && target.exists();
            if will_write || will_delete {
                affected.push(entry.path.clone());
            }
        }
        if !affected.is_empty() {
            report.backup_checkpoint = Some(create_merge_backup(ours, &affected)?);
        }
        for entry in &report.entries {
            let target = ours.join(&entry.path);
            match &entry.content {
                Some(text) => write_atomic(&target, text)?,
                None => {
                    // 仅自动合并判定为「删除」时才删文件；冲突未解决（Auto）保持 ours 原样
                    if entry.status == MergeStatus::AutoMerged && target.exists() {
                        std::fs::remove_file(&target)
                            .map_err(|e| err(format!("删除合并结果文件失败: {e}")))?;
                    }
                }
            }
        }
    }

    Ok(report)
}

// ===== 工作目录检查点 =====

fn checkpoint_root(root: &Path) -> PathBuf {
    root.join(CHECKPOINT_SUBDIR)
}

fn meta_dir(root: &Path) -> PathBuf {
    checkpoint_root(root).join("meta")
}

fn meta_file(root: &Path, name: &str) -> PathBuf {
    meta_dir(root).join(format!("{name}.json"))
}

/// 保存当前工作目录为只读检查点（可用于基线或另一客户端的改动副本）
pub fn save_checkpoint(root: &Path, name: &str) -> Result<CheckpointInfo> {
    safe_checkpoint_name(name)?;
    let snap = WorkspaceSnapshot::capture(root);
    let target = checkpoint_root(root).join(name);
    if target.exists() {
        std::fs::remove_dir_all(&target)
            .map_err(|e| err(format!("清理旧检查点失败: {e}")))?;
    }
    std::fs::create_dir_all(&target)
        .map_err(|e| err(format!("创建检查点失败: {e}")))?;
    for rel in snap.files.keys() {
        safe_rel_key(rel)?;
        let src = root.join(rel);
        let dst = target.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| err(format!("创建检查点子目录失败: {e}")))?;
        }
        std::fs::copy(&src, &dst)
            .map_err(|e| err(format!("复制检查点文件 {rel} 失败: {e}")))?;
    }
    let info = CheckpointInfo {
        name: name.to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        file_count: snap.files.len(),
        paths: None,
    };
    std::fs::create_dir_all(meta_dir(root))
        .map_err(|e| err(format!("创建检查点元数据目录失败: {e}")))?;
    write_atomic(&meta_file(root, name), &serde_json::to_string_pretty(&info)?)?;
    Ok(info)
}

/// 列出全部工作目录检查点（按创建时间倒序）
pub fn list_checkpoints(root: &Path) -> Result<Vec<CheckpointInfo>> {
    let dir = meta_dir(root);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for entry in std::fs::read_dir(&dir)
        .map_err(|e| err(format!("遍历检查点失败: {e}")))?
        .flatten()
    {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(info) = serde_json::from_str::<CheckpointInfo>(&text) {
                items.push(info);
            }
        }
    }
    items.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.name.cmp(&b.name)));
    Ok(items)
}

/// 获取检查点目录路径（用于作为 merge_directories 的 base / theirs）
pub fn checkpoint_path(root: &Path, name: &str) -> Result<PathBuf> {
    safe_checkpoint_name(name)?;
    Ok(checkpoint_root(root).join(name))
}

/// 删除检查点（目录 + 元数据）
pub fn delete_checkpoint(root: &Path, name: &str) -> Result<bool> {
    safe_checkpoint_name(name)?;
    let dir = checkpoint_root(root).join(name);
    let meta = meta_file(root, name);
    let existed = dir.exists() || meta.exists();
    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .map_err(|e| err(format!("删除检查点目录失败: {e}")))?;
    }
    if meta.exists() {
        std::fs::remove_file(&meta)
            .map_err(|e| err(format!("删除检查点元数据失败: {e}")))?;
    }
    Ok(existed)
}

/// 为合并应用建立精确备份：只保存受影响路径在 ours 中的合并前内容，
/// 并记录路径清单（缺失路径表示合并后被新增，回滚时应删除）。
pub fn create_merge_backup(root: &Path, affected: &[String]) -> Result<String> {
    let mut name = format!(
        "pre_merge_{}_{}",
        chrono::Utc::now().timestamp_millis(),
        std::process::id()
    );
    let mut seq = 1usize;
    while checkpoint_root(root).join(&name).exists() || meta_file(root, &name).exists() {
        name = format!(
            "pre_merge_{}_{}_{}",
            chrono::Utc::now().timestamp_millis(),
            std::process::id(),
            seq
        );
        seq += 1;
    }
    safe_checkpoint_name(&name)?;
    let dir = checkpoint_root(root).join(&name);
    std::fs::create_dir_all(&dir)
        .map_err(|e| err(format!("创建合并备份目录失败: {e}")))?;
    let mut saved = 0usize;
    for rel in affected {
        safe_rel_key(rel)?;
        let src = root.join(rel);
        if !src.starts_with(root) {
            return Err(err(format!("合并备份路径越出工作目录: {rel}")));
        }
        if src.is_file() {
            let bytes = std::fs::read(&src)
                .map_err(|e| err(format!("读取合并备份源文件失败 {rel}: {e}")))?;
            let dst = dir.join(rel);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| err(format!("创建合并备份子目录失败: {e}")))?;
            }
            std::fs::write(&dst, bytes)
                .map_err(|e| err(format!("写入合并备份文件失败 {rel}: {e}")))?;
            saved += 1;
        }
    }
    let info = CheckpointInfo {
        name: name.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        file_count: saved,
        paths: Some(affected.to_vec()),
    };
    std::fs::create_dir_all(meta_dir(root))
        .map_err(|e| err(format!("创建合并备份元数据目录失败: {e}")))?;
    write_atomic(&meta_file(root, &name), &serde_json::to_string_pretty(&info)?)?;
    Ok(name)
}

/// 从合并自动备份回滚 ours 目录：恢复备份中保存的文件，删除备份时不存在
/// （即合并新增）的受影响文件；不影响备份清单之外的其他文件。
pub fn rollback_merge_backup(root: &Path, name: &str) -> Result<Vec<String>> {
    safe_checkpoint_name(name)?;
    let backup_dir = checkpoint_path(root, name)?;
    let meta = meta_file(root, name);
    let text = std::fs::read_to_string(&meta)
        .map_err(|e| err(format!("读取合并备份元数据失败: {e}")))?;
    let info: CheckpointInfo =
        serde_json::from_str(&text).map_err(|e| err(format!("解析合并备份元数据失败: {e}")))?;
    let paths = info
        .paths
        .ok_or_else(|| err(format!("检查点 {name} 不是合并自动备份，不可回滚")))?;

    // 先全部读入内存，避免中途失败留下半回滚状态
    let mut plan = Vec::new();
    for rel in &paths {
        safe_rel_key(rel)?;
        let target = root.join(rel);
        if !target.starts_with(root) {
            return Err(err(format!("回滚路径越出工作目录: {rel}")));
        }
        let src = backup_dir.join(rel);
        let content = if src.is_file() {
            Some(std::fs::read_to_string(&src).map_err(|e| err(format!("读取备份文件失败: {e}")))?)
        } else {
            None
        };
        plan.push((target, content, rel.clone()));
    }
    let mut restored = Vec::new();
    for (target, content, rel) in plan {
        match content {
            Some(text) => {
                write_atomic(&target, &text)?;
            }
            None => {
                if target.exists() {
                    std::fs::remove_file(&target)
                        .map_err(|e| err(format!("删除回滚文件失败: {e}")))?;
                }
            }
        }
        restored.push(rel);
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let ours = tmp.path().join("ours");
        let theirs = tmp.path().join("theirs");
        for d in [&base, &ours, &theirs] {
            std::fs::create_dir_all(d).unwrap();
        }
        (tmp, base, ours, theirs)
    }

    #[test]
    fn three_way_merge_disjoint_edits_and_identical_edits() {
        let base = vec!["line1\n".into(), "line2\n".into(), "line3\n".into(), "line4\n".into()];
        let ours = vec!["OURS1\n".into(), "line2\n".into(), "line3\n".into(), "line4\n".into()];
        let theirs = vec!["line1\n".into(), "line2\n".into(), "line3\n".into(), "THEIRS4\n".into()];
        let (merged, conflicts) = three_way_merge_lines(&base, &ours, &theirs);
        assert_eq!(conflicts, 0);
        assert_eq!(merged, "OURS1\nline2\nline3\nTHEIRS4\n");

        let (merged_same, c2) = three_way_merge_lines(&base, &ours, &ours);
        assert_eq!(c2, 0);
        assert_eq!(merged_same, join_lines(&ours));
    }

    #[test]
    fn three_way_merge_marks_same_region_divergence() {
        let base = vec!["a\n".into(), "base\n".into(), "z\n".into()];
        let ours = vec!["a\n".into(), "ours\n".into(), "z\n".into()];
        let theirs = vec!["a\n".into(), "theirs\n".into(), "z\n".into()];
        let (merged, conflicts) = three_way_merge_lines(&base, &ours, &theirs);
        assert_eq!(conflicts, 1);
        assert!(merged.contains("<<<<<<< ours\nours\n=======\ntheirs\n>>>>>>> theirs\n"));
        assert!(merged.starts_with("a\n") && merged.ends_with("z\n"));
    }

    #[test]
    fn merge_directories_applies_strategies_and_reports_delete_vs_modify() {
        let (_tmp, base, ours, theirs) = dirs();
        std::fs::write(base.join("disjoint.txt"), "a\nb\nc\n").unwrap();
        std::fs::write(ours.join("disjoint.txt"), "A\nb\nc\n").unwrap();
        std::fs::write(theirs.join("disjoint.txt"), "a\nb\nC\n").unwrap();

        std::fs::write(base.join("conflict.txt"), "base\n").unwrap();
        std::fs::write(ours.join("conflict.txt"), "ours\n").unwrap();
        std::fs::write(theirs.join("conflict.txt"), "theirs\n").unwrap();

        std::fs::write(base.join("dv.txt"), "old\n").unwrap();
        // ours 删除 dv.txt、theirs 修改 dv.txt
        std::fs::write(theirs.join("dv.txt"), "updated\n").unwrap();

        std::fs::write(theirs.join("new_from_theirs.txt"), "new\n").unwrap();

        let preview = merge_directories(&base, &ours, &theirs, &BTreeMap::new(), false).unwrap();
        assert!(!preview.applied);
        assert_eq!(preview.conflict_count(), 2);
        assert_eq!(preview.auto_merged_count(), 1);
        assert_eq!(
            preview.entries.iter().filter(|e| e.status == MergeStatus::TheirsOnly).count(),
            1
        );
        // 预览不改动 ours
        assert_eq!(std::fs::read_to_string(ours.join("disjoint.txt")).unwrap(), "A\nb\nc\n");

        let mut res = BTreeMap::new();
        res.insert("conflict.txt".into(), MergeStrategy::Theirs);
        res.insert("dv.txt".into(), MergeStrategy::Markers);
        let report = merge_directories(&base, &ours, &theirs, &res, true).unwrap();
        assert!(report.applied);
        assert_eq!(
            std::fs::read_to_string(ours.join("disjoint.txt")).unwrap(),
            "A\nb\nC\n"
        );
        assert_eq!(std::fs::read_to_string(ours.join("conflict.txt")).unwrap(), "theirs\n");
        assert!(std::fs::read_to_string(ours.join("dv.txt")).unwrap().contains(">>>>>>> theirs"));
        assert_eq!(std::fs::read_to_string(ours.join("new_from_theirs.txt")).unwrap(), "new\n");
    }

    #[test]
    fn merge_directories_propagates_single_side_deletions() {
        let (_tmp, base, ours, theirs) = dirs();
        for d in [&base, &ours, &theirs] {
            std::fs::write(d.join("ours_del.txt"), "old\n").unwrap();
            std::fs::write(d.join("theirs_del.txt"), "old\n").unwrap();
        }
        std::fs::remove_file(ours.join("ours_del.txt")).unwrap();
        std::fs::remove_file(theirs.join("theirs_del.txt")).unwrap();

        let report = merge_directories(&base, &ours, &theirs, &BTreeMap::new(), true).unwrap();
        assert!(!report.has_conflicts());
        assert!(!ours.join("ours_del.txt").exists());
        assert!(!ours.join("theirs_del.txt").exists());
    }

    #[test]
    fn checkpoints_roundtrip_and_reject_bad_names() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/a.txt"), "v1").unwrap();
        let info = save_checkpoint(tmp.path(), "baseline").unwrap();
        assert_eq!(info.file_count, 1);
        assert_eq!(list_checkpoints(tmp.path()).unwrap().len(), 1);
        assert_eq!(
            std::fs::read_to_string(checkpoint_path(tmp.path(), "baseline").unwrap().join("src/a.txt")).unwrap(),
            "v1"
        );
        std::fs::write(tmp.path().join("src/a.txt"), "v2").unwrap();
        let theirs = checkpoint_path(tmp.path(), "baseline").unwrap();
        let report = merge_directories(&theirs, tmp.path(), &theirs, &BTreeMap::new(), false).unwrap();
        assert!(report.entries.iter().any(|e| e.path == "src/a.txt" && e.status == MergeStatus::AutoMerged));
        assert!(delete_checkpoint(tmp.path(), "baseline").unwrap());
        assert!(list_checkpoints(tmp.path()).unwrap().is_empty());
        assert!(save_checkpoint(tmp.path(), "../evil").is_err());
        assert!(rollback_merge_backup(tmp.path(), "baseline").is_err());
    }

    #[test]
    fn merge_apply_creates_backup_and_rollback_restores_ours() {
        let (tmp, base, ours, theirs) = dirs();
        std::fs::write(base.join("shared.txt"), "one\n").unwrap();
        std::fs::write(theirs.join("shared.txt"), "one\ntwo\n").unwrap();
        std::fs::write(base.join("drop.txt"), "delete me\n").unwrap();
        std::fs::write(theirs.join("added.txt"), "from theirs\n").unwrap();

        std::fs::write(ours.join("shared.txt"), "one\n").unwrap();
        std::fs::write(ours.join("drop.txt"), "delete me\n").unwrap();
        std::fs::write(ours.join("untouched.txt"), "stay\n").unwrap();

        let report = merge_directories(&base, &ours, &theirs, &BTreeMap::new(), true).unwrap();
        assert!(report.applied);
        let backup = report.backup_checkpoint.expect("应用合并应产生备份");
        assert!(backup.starts_with("pre_merge_"));
        assert_eq!(std::fs::read_to_string(ours.join("shared.txt")).unwrap(), "one\ntwo\n");
        assert!(!ours.join("drop.txt").exists());
        assert_eq!(std::fs::read_to_string(ours.join("added.txt")).unwrap(), "from theirs\n");

        let restored = rollback_merge_backup(&ours, &backup).unwrap();
        assert!(restored.contains(&"shared.txt".to_string()));
        assert!(restored.contains(&"drop.txt".to_string()));
        assert!(restored.contains(&"added.txt".to_string()));
        assert_eq!(std::fs::read_to_string(ours.join("shared.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(ours.join("drop.txt")).unwrap(), "delete me\n");
        assert!(!ours.join("added.txt").exists());
        assert_eq!(std::fs::read_to_string(ours.join("untouched.txt")).unwrap(), "stay\n");
    }

    #[test]
    fn manual_edits_resolve_conflicts_and_reject_unsafe_paths() {
        let (tmp, base, ours, theirs) = dirs();
        let _ = tmp;
        std::fs::write(base.join("conflict.txt"), "line1\n").unwrap();
        std::fs::write(ours.join("conflict.txt"), "ours\n").unwrap();
        std::fs::write(theirs.join("conflict.txt"), "theirs\n").unwrap();

        let mut edits = BTreeMap::new();
        edits.insert("conflict.txt".to_string(), "hand merged\n".to_string());
        let res = merge_directories_with_edits(&base, &ours, &theirs, &BTreeMap::new(), &edits, false).unwrap();
        assert!(!res.has_conflicts());
        let entry = res.entries.iter().find(|e| e.path == "conflict.txt").unwrap();
        assert_eq!(entry.status, MergeStatus::Custom);
        assert_eq!(entry.content.as_deref(), Some("hand merged\n"));
        assert_eq!(std::fs::read_to_string(ours.join("conflict.txt")).unwrap(), "ours\n");

        let res = merge_directories_with_edits(&base, &ours, &theirs, &BTreeMap::new(), &edits, true).unwrap();
        let backup = res.backup_checkpoint.unwrap();
        assert_eq!(std::fs::read_to_string(ours.join("conflict.txt")).unwrap(), "hand merged\n");
        rollback_merge_backup(&ours, &backup).unwrap();
        assert_eq!(std::fs::read_to_string(ours.join("conflict.txt")).unwrap(), "ours\n");

        let mut bad = BTreeMap::new();
        bad.insert("../escape.txt".to_string(), "pwn".to_string());
        assert!(merge_directories_with_edits(&base, &ours, &theirs, &BTreeMap::new(), &bad, false).is_err());
        let mut unknown = BTreeMap::new();
        unknown.insert("not_in_diff.txt".to_string(), "x".to_string());
        assert!(merge_directories_with_edits(&base, &ours, &theirs, &BTreeMap::new(), &unknown, false).is_err());
    }
}
