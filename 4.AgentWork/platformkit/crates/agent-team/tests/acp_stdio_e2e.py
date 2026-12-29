# ACP stdio 常驻会话端到端实测（真实本地 Qwen4 / Strata-T8）
#
# 运行：python -X utf8 tests/acp_stdio_e2e.py
# 需先 cargo build -p agent-team --example acp_stdio
#
# 验证：initialize → session/new → 首轮 prompt（工具权限请求 + 记住参数规则）
#       → 同会话次轮 prompt（策略命中，零权限请求）+ 上下文连续性

import json
import os
import queue
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

EXE = Path(__file__).resolve().parents[4] / "target" / "debug" / "examples" / "acp_stdio.exe"
CODE = "AW-ACP-7749"


class AcpClient:
    def __init__(self, exe: Path, root: Path):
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
        self._reader = threading.Thread(target=self._read, daemon=True)
        self._reader.start()
        self.next_id = 1
        self.permission_count = 0
        self.texts: list[str] = []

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

    def send(self, obj: dict):
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(obj, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()

    def request(self, method: str, params: dict, auto_approve: str = "allow_always_params") -> dict:
        req_id = self.next_id
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
        while True:
            try:
                msg = self.q.get(timeout=180)
            except queue.Empty as exc:
                raise TimeoutError(f"{method} 等待响应超时") from exc
            if msg.get("method") == "session/request_permission":
                self.permission_count += 1
                self.send({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": auto_approve}},
                })
                continue
            if msg.get("method") == "session/update":
                update = msg.get("params", {}).get("update", {})
                content = update.get("content", {})
                if isinstance(content, dict) and content.get("type") == "text":
                    self.texts.append(content.get("text", ""))
                elif isinstance(content, list):
                    for item in content:
                        if item.get("type") == "text":
                            self.texts.append(item.get("text", ""))
                continue
            if msg.get("id") == req_id:
                if "error" in msg:
                    raise RuntimeError(f"{method} 返回错误: {msg['error']}")
                return msg.get("result", {})

    def close(self):
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()


def main():
    if not EXE.exists():
        print(f"缺少可执行文件: {EXE}，请先 cargo build -p agent-team --example acp_stdio")
        return 1
    root = Path(tempfile.mkdtemp(prefix="aw_acp_e2e_"))
    (root / "demo.txt").write_text(f"AgentWork ACP 验证码：{CODE}\n", encoding="utf-8")
    policy_path = root / ".aw" / "approval-policy.json"
    if policy_path.exists():
        policy_path.unlink()

    client = AcpClient(EXE, root)
    try:
        init = client.request("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        assert init["protocolVersion"] == 1
        assert "AgentWork" in init["serverInfo"]["name"]
        print(f"[init] server={init['serverInfo']['name']} v{init['serverInfo']['version']}")

        sess = client.request("session/new", {"cwd": str(root), "mcpServers": []})
        sid = sess["sessionId"]
        print(f"[session/new] {sid}")

        prompt = "请用 file/read 工具读取 demo.txt，然后在答复中逐字写出里面的验证码。"
        r1 = client.request("session/prompt", {
            "sessionId": sid,
            "prompt": [{"type": "text", "text": prompt}],
        })
        assert r1["stopReason"] == "end_turn"
        assert client.permission_count == 1, f"首轮应触发 1 次权限请求，实际 {client.permission_count}"
        assert CODE in "".join(client.texts), "首轮答复应包含验证码"
        assert policy_path.exists(), "权限决策应落盘为策略文件"
        rules = json.loads(policy_path.read_text(encoding="utf-8"))["rules"]
        assert len(rules) == 1 and rules[0]["scope"]["kind"] == "tool_params"
        print(f"[prompt-1] stopReason=end_turn permissions=1 policy_rules={len(rules)}")

        client.texts.clear()
        r2 = client.request("session/prompt", {
            "sessionId": sid,
            "prompt": [{"type": "text", "text": prompt}],
        })
        assert r2["stopReason"] == "end_turn"
        assert client.permission_count == 1, f"命中策略后不应再弹权限请求，实际 {client.permission_count}"
        assert CODE in "".join(client.texts), "次轮答复应包含验证码"
        print("[prompt-2] stopReason=end_turn permissions=0（策略命中短路）")

        client.texts.clear()
        r3 = client.request("session/prompt", {
            "sessionId": sid,
            "prompt": [{"type": "text", "text": "我刚才让你读的文件名是什么？只回答文件名。"}],
        })
        assert r3["stopReason"] == "end_turn"
        assert "demo.txt" in "".join(client.texts), "常驻会话应继承历史上下文"
        print("[prompt-3] 历史上下文继承 PASS: demo.txt")
        print("PASS: ACP 常驻会话 + 权限策略 + 上下文复用")
        return 0
    finally:
        client.close()


if __name__ == "__main__":
    sys.exit(main())
