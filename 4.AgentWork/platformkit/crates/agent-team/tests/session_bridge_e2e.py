# 桌面端 SQLite ↔ 独立 ACP 会话双向导入端到端实测
#
# 运行：python -X utf8 tests/session_bridge_e2e.py
# 需先 cargo build -p agent-team --example acp_stdio --example session_bridge_demo
#
# 验证：
#   1. 外部客户端 ACP 会话可导入为桌面端 aw-desktop 关联会话（不改动原文件）
#   2. 派生会话可被独立 ACP 进程以 clientInfo.name=aw-desktop 执行 session/load
#   3. 桌面端导出的会话可被目标 owner（dyt）session/load，其他 owner 被拒绝

import json
import os
import queue
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

BASE = Path(__file__).resolve().parents[4]
EXAMPLES = BASE / "target" / "debug" / "examples"
ACP_EXE = EXAMPLES / "acp_stdio.exe"
DEMO_EXE = EXAMPLES / "session_bridge_demo.exe"


class AcpClient:
    def __init__(self, exe: Path, root: Path, client_id: str):
        env = os.environ.copy()
        env["AW_ACP_ROOT"] = str(root)
        self.proc = subprocess.Popen(
            [str(exe)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            env=env,
            bufsize=1,
        )
        self.q: queue.Queue[dict] = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()
        self.next_id = 1
        self.client_id = client_id

    def _read(self):
        assert self.proc.stdout is not None
        for line in self.proc.stdout:
            line = line.strip()
            if not line:
                continue
            try:
                self.q.put(json.loads(line))
            except json.JSONDecodeError:
                pass

    def request(self, method: str, params: dict, timeout: float = 20) -> dict:
        assert self.proc.stdin is not None
        req_id = self.next_id
        self.next_id += 1
        self.proc.stdin.write(
            json.dumps({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}, ensure_ascii=False) + "\n"
        )
        self.proc.stdin.flush()
        while True:
            msg = self.q.get(timeout=timeout)
            if msg.get("id") == req_id:
                return msg

    def initialize(self):
        return self.request("initialize", {
            "protocolVersion": 1,
            "clientInfo": {"name": self.client_id, "version": "1.0"},
            "clientCapabilities": {},
        })

    def close(self):
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()


def expect_error(msg: dict, code: int, data_code: str):
    err = msg.get("error")
    assert err is not None, f"预期错误 {code}，实际: {msg}"
    assert err["code"] == code, f"错误码不符: {err}"
    assert err.get("data", {}).get("code") == data_code, f"data.code 不符: {err}"


def main():
    for exe in (ACP_EXE, DEMO_EXE):
        if not exe.exists():
            print(f"缺少可执行文件: {exe}，请先 cargo build -p agent-team --example acp_stdio --example session_bridge_demo")
            return 1

    root = Path(tempfile.mkdtemp(prefix="aw_bridge_e2e_"))
    out = subprocess.check_output([str(DEMO_EXE), str(root)], text=True, encoding="utf-8").strip()
    info = json.loads(out)
    assert info["sourceOwner"] == "dyt"
    assert info["importedHistoryLen"] == 2
    assert info["exportedOwner"] == "dyt" and info["exportedHistoryLen"] == 2
    print(f"[bridge] 导入 SQLite={info['importedSqliteId']}，派生 ACP={info['linkedAcpSessionId']}")

    desktop = AcpClient(ACP_EXE, root, "aw-desktop")
    external = AcpClient(ACP_EXE, root, "dyt")
    try:
        desktop.initialize()
        external.initialize()

        # 派生会话：桌面身份可加载，外部身份不可加载
        ok = desktop.request("session/load", {"sessionId": info["linkedAcpSessionId"], "cwd": str(root)})
        assert "error" not in ok, f"桌面端 session/load 失败: {ok}"
        expect_error(
            external.request("session/load", {"sessionId": info["linkedAcpSessionId"], "cwd": str(root)}),
            -32010, "SESSION_OWNED_BY_OTHER_CLIENT",
        )
        print("[bridge] ACP → 桌面派生会话：aw-desktop 可 load，dyt 被身份校验拦截 (-32010)")

        # 桌面导出会话：目标 owner dyt 可加载，aw-desktop 不可加载
        expect_error(
            desktop.request("session/load", {"sessionId": info["exportedAcpSessionId"], "cwd": str(root)}),
            -32010, "SESSION_OWNED_BY_OTHER_CLIENT",
        )
        # 关闭 aw-desktop 进程释放工作目录租约，再由目标客户端加载导出会话
        desktop.close()
        ok = external.request("session/load", {"sessionId": info["exportedAcpSessionId"], "cwd": str(root)})
        assert "error" not in ok, f"dyt session/load 失败: {ok}"
        print("[bridge] 桌面 → ACP 导出会话：dyt 可 load，aw-desktop 被身份校验拦截 (-32010)")

        # 原外部会话未被导入过程改写
        src_file = root / ".aw" / "acp-sessions" / f"{info['sourceSessionId']}.json"
        src = json.loads(src_file.read_text(encoding="utf-8"))
        assert src["owner"] == "dyt" and len(src["history"]) == 2
        print("[bridge] 原外部 ACP 会话文件保持不变")

        assert info["reimportDeduplicated"] is True
        assert info["reimportSameSqliteId"] is True
        assert info["sqliteSessionCount"] == 1
        print("[bridge] 重复导入幂等（复用派生会话、无堆积）PASS")
    finally:
        desktop.close()
        external.close()

    # P11b: ACP session/load 字符预算治理（execution-settings.json 生效）
    exported_file = root / ".aw" / "acp-sessions" / f"{info['exportedAcpSessionId']}.json"
    rec = json.loads(exported_file.read_text(encoding="utf-8"))
    base_len = len(rec["history"])
    rec["history"].extend([
        {"role": "user", "content": "早期问题：" + "甲" * 200},
        {"role": "assistant", "content": "早期答复"},
        {"role": "user", "content": "晚期问题：" + "乙" * 200},
        {"role": "assistant", "content": "晚期答复"},
    ])
    exported_file.write_text(json.dumps(rec, ensure_ascii=False), encoding="utf-8")
    settings_file = root / ".aw" / "execution-settings.json"
    settings_file.write_text(json.dumps({"acp_history_chars": 200}), encoding="utf-8")
    budget_client = AcpClient(ACP_EXE, root, "dyt")
    try:
        budget_client.initialize()
        loaded = budget_client.request("session/load", {
            "sessionId": info["exportedAcpSessionId"], "cwd": str(root)
        })
        assert "error" not in loaded, loaded
        result = loaded.get("result", loaded)
        assert result["historyTrimmed"] is True, result
        assert result["historyLength"] < len(rec["history"]), result
        assert result["historyLength"] >= 2, result
        print(f"[bridge] ACP session/load 字符预算治理 PASS "
              f"({len(rec['history'])} → {result['historyLength']} 条, base={base_len})")
    finally:
        budget_client.close()
        settings_file.unlink(missing_ok=True)
    print("双向导入端到端实测 PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
