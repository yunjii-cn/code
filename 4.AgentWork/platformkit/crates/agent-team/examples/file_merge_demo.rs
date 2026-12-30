// 文件级 diff 合并演示（配合 tests/file_merge_e2e.py）
//
// 运行：cargo run -p agent-team --example file_merge_demo -- <root>
// 在 <root> 构造 base / ours / theirs 三个版本与检查点，输出预览与应用的 JSON 报告。

use agent_team::{
    merge_directories, merge_directories_with_edits, rollback_merge_backup, save_checkpoint,
    MergeStrategy,
};
use std::collections::BTreeMap;
use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::args()
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let base = root.join("base");
    let theirs = root.join("theirs");
    let ours = root.join("ours");
    for d in [&base, &theirs, &ours] {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(base.join("app.txt"), "l1\nl2\nl3\nl4\n")?;
    std::fs::write(base.join("conflict.txt"), "base\n")?;
    std::fs::write(base.join("gone.txt"), "old\n")?;

    // theirs：改动 l4、conflict.txt、gone.txt，并新增 theirs_only.txt
    std::fs::write(theirs.join("app.txt"), "l1\nl2\nl3\nL4\n")?;
    std::fs::write(theirs.join("conflict.txt"), "theirs\n")?;
    std::fs::write(theirs.join("gone.txt"), "updated by theirs\n")?;
    std::fs::write(theirs.join("theirs_only.txt"), "new\n")?;

    // ours：改动 l1、conflict.txt，删除 gone.txt
    std::fs::write(ours.join("app.txt"), "L1\nl2\nl3\nl4\n")?;
    std::fs::write(ours.join("conflict.txt"), "ours\n")?;
    std::fs::write(ours.join("gone.txt"), "old\n")?;
    std::fs::remove_file(ours.join("gone.txt"))?;

    // 保存检查点（验证检查点命令链路）
    let cp_base = save_checkpoint(&base, "baseline")?;
    let cp_theirs = save_checkpoint(&theirs, "client_b")?;

    let preview = merge_directories(&base, &ours, &theirs, &BTreeMap::new(), false)?;
    let mut resolutions = BTreeMap::new();
    resolutions.insert("conflict.txt".to_string(), MergeStrategy::Theirs);
    resolutions.insert("gone.txt".to_string(), MergeStrategy::Markers);
    let applied = merge_directories(&base, &ours, &theirs, &resolutions, true)?;
    let merged_app = std::fs::read_to_string(Path::new(&ours).join("app.txt"))?;
    let merged_conflict = std::fs::read_to_string(Path::new(&ours).join("conflict.txt"))?;
    let merged_gone = std::fs::read_to_string(Path::new(&ours).join("gone.txt"))?;
    let merged_new = std::fs::read_to_string(Path::new(&ours).join("theirs_only.txt"))?;

    // 自动备份 + 回滚（P10c）
    let backup = applied
        .backup_checkpoint
        .clone()
        .ok_or("应用合并后缺少自动备份")?;
    let restored = rollback_merge_backup(&ours, &backup)?;

    // 手工编辑合并结果（P11c，优先于策略）
    let mut edits = BTreeMap::new();
    edits.insert("conflict.txt".to_string(), "hand merged\n".to_string());
    let custom_preview =
        merge_directories_with_edits(&base, &ours, &theirs, &resolutions, &edits, false)?;
    let custom_applied =
        merge_directories_with_edits(&base, &ours, &theirs, &resolutions, &edits, true)?;
    let custom_merged = std::fs::read_to_string(Path::new(&ours).join("conflict.txt"))?;
    let custom_backup = custom_applied
        .backup_checkpoint
        .clone()
        .ok_or("手工编辑应用合并后缺少自动备份")?;
    rollback_merge_backup(&ours, &custom_backup)?;
    let custom_rolled = std::fs::read_to_string(Path::new(&ours).join("conflict.txt"))?;

    println!(
        "{}",
        serde_json::json!({
            "checkpoints": [cp_base, cp_theirs],
            "preview": preview,
            "applied": applied,
            "mergedApp": merged_app,
            "mergedConflict": merged_conflict,
            "mergedGone": merged_gone,
            "mergedNew": merged_new,
            "backup": backup,
            "restored": restored,
            "rolledApp": std::fs::read_to_string(Path::new(&ours).join("app.txt"))?,
            "rolledConflict": std::fs::read_to_string(Path::new(&ours).join("conflict.txt"))?,
            "rolledNewExists": Path::new(&ours).join("theirs_only.txt").exists(),
            "customPreview": custom_preview,
            "customApplied": custom_applied,
            "customMergedConflict": custom_merged,
            "customBackup": custom_backup,
            "customRolledConflict": custom_rolled,
        })
    );
    Ok(())
}
