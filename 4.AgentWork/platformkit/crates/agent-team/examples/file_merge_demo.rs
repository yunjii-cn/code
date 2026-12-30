// 文件级 diff 合并演示（配合 tests/file_merge_e2e.py）
//
// 运行：cargo run -p agent-team --example file_merge_demo -- <root>
// 在 <root> 构造 base / ours / theirs 三个版本与检查点，输出预览与应用的 JSON 报告。

use agent_team::{merge_directories, save_checkpoint, MergeStrategy};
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

    println!(
        "{}",
        serde_json::json!({
            "checkpoints": [cp_base, cp_theirs],
            "preview": preview,
            "applied": applied,
            "mergedApp": std::fs::read_to_string(Path::new(&ours).join("app.txt"))?,
            "mergedConflict": std::fs::read_to_string(Path::new(&ours).join("conflict.txt"))?,
            "mergedGone": std::fs::read_to_string(Path::new(&ours).join("gone.txt"))?,
            "mergedNew": std::fs::read_to_string(Path::new(&ours).join("theirs_only.txt"))?,
        })
    );
    Ok(())
}
