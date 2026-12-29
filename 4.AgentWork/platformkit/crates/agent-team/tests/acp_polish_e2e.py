# ACP 深度打磨端到端实测（真实本地 Qwen4）
#
# 运行：python -X utf8 tests/acp_polish_e2e.py
# 需先 cargo build -p agent-team --example acp_stdio
#
# 验证：参数校验 / cwd 越界拦截 / 同会话并发 busy / 身份不可切换 /
#       强制接管审计 / 租约失效 / 取消时清理未决权限

import json
import os
import queue
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

EXE = Path(__file__).resolve().parents[4] / "target" / "debug" / "examples" / "acp_stdio.exe"
CODE = "AW-POLISH-7749"


class AcpClient:
    def __init__(self, exe: Path, root: Path, client_id: str = "client-A"):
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

    def send_request(self, method: str, params: dict) -> int:
        req_id = self.next_id
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
        return req_id

    def pump(
        self,
        target_id: int,
        timeout: float = 180,
        auto_approve: str | None = "allow_always_params",
    ) -> dict:
        deadline = time.monotonic() + timeout
        while True:
            remain = deadline - time.monotonic()
            if remain <= 0:
                raise TimeoutError(f"等待 id={target_id} 响应超时")
            try:
                msg = self.q.get(timeout=remain)
            except queue.Empty as exc:
                raise TimeoutError(f"等待 id={target_id} 响应超时") from exc
            if msg.get("method") == "session/request_permission":
                self.permission_count += 1
                if auto_approve is not None:
                    self.send({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": {"outcome": {"outcome": "selected", "optionId": auto_approve}},
                    })
                continue
            if msg.get("method") == "session/update":
                content = msg.get("params", {}).get("update", {}).get("content", {})
                if isinstance(content, dict) and content.get("type") == "text":
                    self.texts.append(content.get("text", ""))
                continue
            if msg.get("id") == target_id:
                return msg

    def wait_permission(self, target_id: int, timeout: float = 120) -> dict:
        deadline = time.monotonic() + timeout
        while True:
            remain = deadline - time.monotonic()
            if remain <= 0:
                raise TimeoutError("等待 session/request_permission 超时")
            msg = self.q.get(timeout=remain)
            if msg.get("method") == "session/request_permission":
                return msg
            if msg.get("id") == target_id:
                raise RuntimeError(f"prompt 提前结束，未触发权限请求: {msg}")

    def request(self, method: str, params: dict, auto_approve: str | None = "allow_always_params") -> dict:
        msg = self.pump(self.send_request(method, params), auto_approve=auto_approve)
        return msg.get("result", msg)

    def initialize(self, client_id: str | None = None) -> dict:
        cid = client_id if client_id is not None else self.client_id
        return self.request("initialize", {
            "protocolVersion": 1,
            "clientInfo": {"name": cid, "version": "1.0"},
            "clientCapabilities": {},
        })

    def close(self):
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()


def expect_error(msg: dict, code: int, data_code: str) -> dict:
    err = msg.get("error")
    assert err is not None, f"预期错误 {code}，实际: {msg}"
    assert err["code"] == code, f"错误码不符: {err}"
    assert err.get("data", {}).get("code") == data_code, f"结构化 data.code 不符: {err}"
    return err


def main():
    if not EXE.exists():
        print(f"缺少可执行文件: {EXE}，请先 cargo build -p agent-team --example acp_stdio")
        return 1
    root = Path(tempfile.mkdtemp(prefix="aw_acp_p8_"))
    (root / "demo.txt").write_text(f"验证码：{CODE}\n", encoding="utf-8")
    (root / "other.txt").write_text("另一份文件内容\n", encoding="utf-8")
    audit = root / ".aw" / "workspace-lease-audit.jsonl"

    a = AcpClient(EXE, root, "client-A")
    b = AcpClient(EXE, root, "client-B")
    try:
        # 1. 客户端标识注入拦截
        expect_error(
            a.request("initialize", {"protocolVersion": 1, "clientInfo": {"name": "../evil"}}),
            -32602, "CLIENT_ID_INVALID",
        )
        print("[guard-1] clientInfo.name 路径注入被拦截 (-32602)")

        init = a.initialize()
        assert init["serverCapabilities"]["loadSession"] is True
        b.initialize()

        # 2. cwd 越界拦截（防止把租约文件写到 root 外）
        expect_error(
            a.request("session/new", {"cwd": str(root.parent)}),
            -32006, "INVALID_CWD",
        )
        print("[guard-2] cwd 越界被拦截 (-32006)")

        sid = a.request("session/new", {"cwd": str(root)})["sessionId"]
        info = a.request("session/lease_info", {})["lease"]
        assert info["owner"] == "client-A" and info["session_id"] == sid
        print(f"[lease-info] owner={info['owner']} session={sid}")

        # 3. 同会话并发 prompt 互斥（先发长 prompt，不等响应）
        p1 = "请用 file/read 读取 demo.txt，逐字写出验证码，并解释文件内容。"
        id1 = a.send_request("session/prompt", {
            "sessionId": sid,
            "prompt": [{"type": "text", "text": p1}],
        })
        err_busy = expect_error(
            a.request("session/prompt", {
                "sessionId": sid,
                "prompt": [{"type": "text", "text": "并发请求"}],
            }),
            -32008, "SESSION_BUSY",
        )
        assert err_busy["data"]["sessionId"] == sid
        r1 = a.pump(id1)
        assert r1["result"]["stopReason"] == "end_turn" and CODE in "".join(a.texts)
        assert a.permission_count == 1
        print("[guard-3] 同会话并发 prompt 被拒绝 (-32008 SESSION_BUSY)，首轮正常完成")

        # 4. 身份不可静默切换
        err_mismatch = expect_error(
            a.initialize("client-B"), -32007, "CLIENT_ID_MISMATCH"
        )
        assert err_mismatch["data"]["current"] == "client-A"
        print("[guard-4] initialize 切换客户端身份被拒绝 (-32007)")

        # 5. 强制接管需 confirm=true + 审计日志
        err_confirm = expect_error(
            b.request("session/takeover_lease", {"reason": "测试"}), -32602, "CONFIRM_REQUIRED"
        )
        takeover = b.request("session/takeover_lease", {
            "confirm": True,
            "reason": "client-A 卡死，管理员接管",
        })
        assert takeover["takenOver"] is True and takeover["lease"]["forceTaken"] is True
        assert takeover["lease"]["forceReason"] == "client-A 卡死，管理员接管"
        assert audit.exists()
        line = json.loads(audit.read_text(encoding="utf-8").strip().splitlines()[-1])
        assert line["previousOwner"] == "client-A" and line["newOwner"] == "client-B"
        print(f"[takeover] forceTaken=true audit_previous={line['previousOwner']}")

        # 6. 原持有者租约失效（下一次 prompt 被拒）
        expect_error(
            a.request("session/prompt", {
                "sessionId": sid,
                "prompt": [{"type": "text", "text": "继续"}],
            }),
            -32009, "WORKSPACE_LEASE_LOST",
        )
        print("[guard-5] 原持有者失去租约后 prompt 被拒 (-32009 WORKSPACE_LEASE_LOST)")

        # 7. session/cancel 清理未决权限请求：不回复权限，prompt 应立即以 cancelled 结束
        sid_b = b.request("session/new", {"cwd": str(root)})["sessionId"]
        id_p = b.send_request("session/prompt", {
            "sessionId": sid_b,
            "prompt": [{"type": "text", "text": "请用 file/read 读取 other.txt 并回答内容。"}],
        })
        perm = b.wait_permission(id_p, timeout=120)
        assert perm["params"]["toolName"] == "file/read"
        b.request("session/cancel", {"sessionId": sid_b})
        r_cancel = b.pump(id_p, timeout=30, auto_approve=None)
        assert r_cancel.get("result", {}).get("stopReason") == "cancelled", r_cancel
        print("[guard-6] session/cancel 清理未决权限请求，prompt 立即 cancelled 收尾")

        print("PASS: ACP 深度打磨（参数/cwd/busy/身份/强制接管审计/租约失效/取消清理）")
        return 0
    finally:
        a.close()
        b.close()


if __name__ == "__main__":
    sys.exit(main())
