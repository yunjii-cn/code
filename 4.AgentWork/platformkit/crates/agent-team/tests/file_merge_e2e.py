# 文件级 diff 合并与检查点端到端实测
#
# 运行：python -X utf8 tests/file_merge_e2e.py
# 需先 cargo build -p agent-team --example file_merge_demo
#
# 验证：检查点序列化 / 预览不落盘 / 不重叠改动自动合并 /
#       同区域冲突与删除-修改冲突按策略解决 / 新增文件合入

import json
import subprocess
import sys
import tempfile
from pathlib import Path

EXE = Path(__file__).resolve().parents[4] / "target" / "debug" / "examples" / "file_merge_demo.exe"


def main():
    if not EXE.exists():
        print(f"缺少可执行文件: {EXE}，请先 cargo build -p agent-team --example file_merge_demo")
        return 1
    root = Path(tempfile.mkdtemp(prefix="aw_merge_e2e_"))
    info = json.loads(
        subprocess.check_output([str(EXE), str(root)], text=True, encoding="utf-8")
    )

    # 检查点元数据与 JSON 命名（桌面端 camelCase）
    cps = info["checkpoints"]
    assert [c["name"] for c in cps] == ["baseline", "client_b"]
    assert all("createdAt" in c and "fileCount" in c for c in cps)
    assert (root / "base" / ".aw" / "workspace-checkpoints" / "meta" / "baseline.json").exists()
    print("[merge] 检查点保存与元数据 PASS")

    preview = info["preview"]
    assert preview["applied"] is False
    statuses = {e["path"]: e["status"] for e in preview["entries"]}
    assert statuses["app.txt"] == "auto_merged"
    assert statuses["conflict.txt"] == "conflict"
    assert statuses["gone.txt"] == "delete_vs_modify"
    assert statuses["theirs_only.txt"] == "theirs_only"
    app_entry = next(e for e in preview["entries"] if e["path"] == "app.txt")
    assert app_entry["content"] == "L1\nl2\nl3\nL4\n"
    theirs_entry = next(e for e in preview["entries"] if e["path"] == "theirs_only.txt")
    assert theirs_entry["content"] == "new\n"
    print("[merge] 预览报告（applied=false）、三路差异分类 PASS")

    applied = info["applied"]
    assert applied["applied"] is True
    assert info["mergedApp"] == "L1\nl2\nl3\nL4\n"
    assert info["mergedConflict"] == "theirs\n"
    assert "<<<<<<< ours\n（已删除）" in info["mergedGone"]
    assert ">>>>>>> theirs\n" in info["mergedGone"]
    assert info["mergedNew"] == "new\n"
    print("[merge] 策略应用（theirs / markers / 自动合并 / 新增）PASS")

    assert applied["backupCheckpoint"].startswith("pre_merge_")
    assert info["backup"] == applied["backupCheckpoint"]
    assert set(info["restored"]) >= {"app.txt", "conflict.txt", "gone.txt", "theirs_only.txt"}
    assert info["rolledApp"] == "L1\nl2\nl3\nl4\n"
    assert info["rolledConflict"] == "ours\n"
    assert info["rolledNewExists"] is False
    print("[merge] 自动备份与回滚恢复 ours PASS")

    # P11c: 手工编辑优先于策略，且同样受自动备份/回滚保护
    cp = info["customPreview"]
    assert cp["applied"] is False
    custom_entry = next(e for e in cp["entries"] if e["path"] == "conflict.txt")
    assert custom_entry["status"] == "custom" and custom_entry["content"] == "hand merged\n"
    assert any(e["path"] == "gone.txt" and e["status"] == "delete_vs_modify" for e in cp["entries"])
    assert (root / "ours" / "conflict.txt").read_text(encoding="utf-8") == "ours\n"
    assert info["customApplied"]["applied"] is True
    assert info["customMergedConflict"] == "hand merged\n"
    assert info["customBackup"].startswith("pre_merge_")
    assert info["customRolledConflict"] == "ours\n"
    print("[merge] 手工编辑冲突解决 + 备份回滚 PASS")
    print("文件级 diff 合并端到端实测 PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
