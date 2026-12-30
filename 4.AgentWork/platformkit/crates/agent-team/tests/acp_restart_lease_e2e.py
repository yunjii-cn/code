# ACP 会话历史落盘重启恢复 + 工作目录并发租约仲裁端到端实测（真实本地 Qwen4）
#
# 运行：python -X utf8 tests/acp_restart_lease_e2e.py
# 需先 cargo build -p agent-team --example acp_stdio
#
# 验证链路：
#   client-A 新建会话 → prompt 读文件（权限策略落盘 + 会话历史落盘）
#   → client-B 并发请求被租约拒绝（-32009）且跨客户端加载被拒（-32010）
#   → client-A 退出释放租约 → client-B 抢占成功
#   → client-A 重启后 session/load 恢复上下文并追问文件名（零权限请求）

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
        self._reader = threading.Thread(target=self._read, daemon=True)
        self._reader.start()
        self.next_id = 1
        self.permission_count = 0
        self.texts: list[str] = []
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

    def send(self, obj: dict):
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(obj, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()

    def request(
        self,
        method: str,
        params: dict,
        auto_approve: str = "allow_always_params",
        expect_error: bool = False,
    ) -> dict:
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
                    if expect_error:
                        return msg["error"]
                    raise RuntimeError(f"{method} 返回错误: {msg['error']}")
                if expect_error:
                    raise AssertionError(f"{method} 预期返回错误，实际成功: {msg}")
                return msg.get("result", {})

    def initialize(self) -> dict:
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


def read_json_retry(path, attempts=20):
    """Windows 原子 rename 期间短暂禁止读取，重试消除偶发 PermissionError。"""
    import time
    last = None
    for _ in range(attempts):
        try:
            return json.loads(path.read_text(encoding="utf-8"))
        except (PermissionError, OSError) as e:
            last = e
            time.sleep(0.05)
    raise last


def main():
    if not EXE.exists():
        print(f"缺少可执行文件: {EXE}，请先 cargo build -p agent-team --example acp_stdio")
        return 1
    root = Path(tempfile.mkdtemp(prefix="aw_acp_p7_"))
    (root / "demo.txt").write_text(f"AgentWork ACP 验证码：{CODE}\n", encoding="utf-8")
    session_file = root / ".aw" / "acp-sessions"
    lease_file = root / ".aw" / "workspace-lease.json"

    a = AcpClient(EXE, root, "client-A")
    try:
        init = a.initialize()
        assert init["serverCapabilities"]["loadSession"] is True
        print(f"[init-A] loadSession=true server={init['serverInfo']['name']}")

        sid = a.request("session/new", {"cwd": str(root), "mcpServers": []})["sessionId"]
        lease = read_json_retry(lease_file)
        assert lease["owner"] == "client-A" and lease["session_id"] == sid
        print(f"[session/new] {sid} lease_owner={lease['owner']}")

        prompt = "请用 file/read 工具读取 demo.txt，然后在答复中逐字写出里面的验证码。"
        r1 = a.request("session/prompt", {
            "sessionId": sid,
            "prompt": [{"type": "text", "text": prompt}],
        })
        assert r1["stopReason"] == "end_turn"
        assert a.permission_count == 1
        assert CODE in "".join(a.texts)
        assert (session_file / f"{sid}.json").exists(), "会话历史应落盘"
        print(f"[prompt-1] permissions=1 code={CODE} session_persisted=true")

        # 并发客户端 B 尝试抢占同一工作目录
        b = AcpClient(EXE, root, "client-B")
        try:
            b.initialize()
            err_new = b.request("session/new", {"cwd": str(root), "mcpServers": []}, expect_error=True)
            assert err_new["code"] == -32009 and "WORKSPACE_LEASE_CONFLICT" in err_new["message"], err_new
            print(f"[lease-conflict] code={err_new['code']} {err_new['message']}")

            err_load = b.request("session/load", {"sessionId": sid}, expect_error=True)
            assert err_load["code"] == -32010 and "SESSION_OWNED_BY_OTHER_CLIENT" in err_load["message"], err_load
            print(f"[session-owner] code={err_load['code']} {err_load['message']}")
        finally:
            b.close()

        # A 关闭释放租约
        a.close()
        assert not lease_file.exists(), "客户端退出应释放租约"
        print("[release] 租约已释放")

        # B 现在可以抢占
        b2 = AcpClient(EXE, root, "client-B")
        try:
            b2.initialize()
            sid_b = b2.request("session/new", {"cwd": str(root), "mcpServers": []})["sessionId"]
            assert sid_b != sid
            assert read_json_retry(lease_file)["owner"] == "client-B"
            print(f"[takeover] client-B acquired lease session={sid_b}")
        finally:
            b2.close()

        # A 重启并恢复会话
        a2 = AcpClient(EXE, root, "client-A")
        try:
            a2.initialize()
            loaded = a2.request("session/load", {"sessionId": sid})
            assert loaded["sessionId"] == sid and loaded["historyLength"] > 0, loaded
            listed = a2.request("session/list", {})["sessions"]
            assert any(s["sessionId"] == sid for s in listed)
            print(f"[session/load] historyLength={loaded['historyLength']} listed={len(listed)}")

            a2.texts.clear()
            r2 = a2.request("session/prompt", {
                "sessionId": sid,
                "prompt": [{"type": "text", "text": "我刚才让你读的文件名是什么？只回答文件名。"}],
            })
            assert r2["stopReason"] == "end_turn"
            assert a2.permission_count == 0, "策略持久化后重启不应再弹权限请求"
            assert "demo.txt" in "".join(a2.texts), "重启恢复后应继承历史上下文"
            print("[prompt-2] 重启后上下文继承 PASS: demo.txt, permissions=0")
        finally:
            a2.close()

        print("PASS: ACP 会话历史落盘/重启恢复 + 工作目录并发租约仲裁")
        return 0
    finally:
        try:
            a.close()
        except Exception:
            pass


if __name__ == "__main__":
    sys.exit(main())
