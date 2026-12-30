"""Real desktop runtime acceptance: launch the actual Tauri exe, attach to WebView2 via CDP,
verify the rendered DOM/console and startup diagnostics, then restore config and clean up.

Why patch tauri.conf.json temporarily:
  WebView2 additional browser args are read at window creation from tauri.conf.json;
  environment variables are ignored by Tauri 2. The patch is applied only for the
  acceptance build and restored in a finally block (original bytes are preserved).

Usage:
    python -X utf8 scripts/verify_desktop_runtime.py [--port 9229] [--json-out PATH]
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import subprocess
import sys
import time
from pathlib import Path

import requests
import websockets

ROOT = Path(__file__).resolve().parents[1]
CONF = ROOT / "apps" / "desktop" / "src-tauri" / "tauri.conf.json"
STAMP = ROOT / "apps" / "desktop" / ".build-version"
DEFAULT_PORT = 9229


def build_desktop(release: bool = False) -> None:
    env = os.environ.copy()
    env["CARGO_BUILD_JOBS"] = env.get("CARGO_BUILD_JOBS", "2")
    cmd = ["cargo", "build", "-p", "aw-desktop"]
    if release:
        cmd.insert(2, "--release")
    proc = subprocess.run(
        cmd,
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if proc.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)} failed:\n{proc.stdout[-3000:]}\n{proc.stderr[-3000:]}")


def pid_alive(pid: int) -> bool:
    try:
        out = subprocess.check_output(
            ["tasklist", "/FI", f"PID eq {pid}", "/NH"],
            text=True,
            errors="replace",
        )
        return str(pid) in out
    except Exception:
        return False


def kill_tree(pid: int) -> None:
    subprocess.run(["taskkill", "/F", "/T", "/PID", str(pid)], capture_output=True)


def wait_for_cdp(port: int, timeout: float = 90.0) -> dict:
    """Wait until a real app page (not about:blank) is available."""
    deadline = time.time() + timeout
    last_err = None
    blank = None
    while time.time() < deadline:
        try:
            resp = requests.get(f"http://127.0.0.1:{port}/json", timeout=1.5)
            for target in resp.json():
                if target.get("type") != "page":
                    continue
                url = target.get("url") or ""
                if url and url != "about:blank":
                    return target
                blank = target
        except Exception as exc:
            last_err = exc
        time.sleep(0.6)
    if blank is not None:
        return blank
    raise TimeoutError(f"WebView2 CDP not ready on port {port}: {last_err}")


def _record_cdp_error(msg: dict, errors: list[str]) -> None:
    method = msg.get("method")
    if method == "Runtime.exceptionThrown":
        desc = msg.get("params", {}).get("exceptionDetails", {})
        errors.append(
            f"exception: {desc.get('text')} | url={desc.get('url')} line={desc.get('lineNumber')}:{desc.get('columnNumber')} | "
            f"{desc.get('exception', {}).get('description') or desc.get('exception', {}).get('value') or ''}"
        )
    elif method == "Runtime.consoleAPICalled" and msg.get("params", {}).get("type") == "error":
        args = msg.get("params", {}).get("args", [])
        errors.append("console.error: " + " ".join(str(a.get("value") or a.get("description") or "") for a in args))
    elif method == "Log.entryAdded":
        entry = msg.get("params", {}).get("entry", {})
        if entry.get("level") == "error":
            errors.append(f"log.error: {entry.get('text')}")


async def _eval(ws, expr: str, req_id: int, errors: list[str] | None = None) -> str:
    await ws.send(
        json.dumps(
            {
                "id": req_id,
                "method": "Runtime.evaluate",
                "params": {"expression": expr, "returnByValue": True, "awaitPromise": True},
            }
        )
    )
    deadline = time.time() + 12
    while time.time() < deadline:
        raw = await asyncio.wait_for(ws.recv(), timeout=4.0)
        msg = json.loads(raw)
        if msg.get("id") == req_id:
            if msg.get("result", {}).get("exceptionDetails"):
                desc = msg["result"]["exceptionDetails"]
                if errors is not None:
                    errors.append(f"eval exception: {desc.get('text')} {desc.get('exception', {}).get('description', '')}")
            return str(msg.get("result", {}).get("result", {}).get("value") or "")
        if errors is not None:
            _record_cdp_error(msg, errors)
    raise TimeoutError(f"CDP evaluate #{req_id} timed out")


async def cdp_inspect(ws_url: str, probe_guest: bool = True) -> dict:
    errors: list[str] = []
    async with websockets.connect(ws_url, max_size=8 * 1024 * 1024) as ws:
        await ws.send(json.dumps({"id": 1, "method": "Runtime.enable"}))
        await ws.send(json.dumps({"id": 2, "method": "Log.enable"}))
        dom_expr = "JSON.stringify({title: document.title, text: document.body ? document.body.innerText : '', htmlLen: document.documentElement ? document.documentElement.outerHTML.length : 0, readyState: document.readyState})"
        req_id = 100
        deadline = time.time() + 20
        dom = None
        while time.time() < deadline:
            raw_dom = await _eval(ws, dom_expr, req_id, errors)
            req_id += 1
            try:
                dom = json.loads(raw_dom)
            except ValueError:
                raise RuntimeError(f"unexpected DOM payload: {raw_dom}")
            if dom.get("htmlLen", 0) > 1000 and dom.get("readyState") == "complete":
                break
            await asyncio.sleep(0.6)
        if dom is None or dom.get("htmlLen", 0) <= 1000:
            raise RuntimeError(f"WebView DOM did not render: {dom}")

        probe: dict = {"guestEntered": False, "settingsRendered": False, "settingsHasDiagnostics": False}
        if probe_guest:
            # 备份并清理上次验收残留的本地登录/向导状态并重载，保证验收可重复执行
            saved_local = await _eval(ws, "JSON.stringify(localStorage)", 4, errors)
            await _eval(ws, "(() => { localStorage.clear(); location.reload(); return 'ok'; })()", 5, errors)
            await asyncio.sleep(2.5)
            clicked = await _eval(
                ws,
                "(() => { const b = [...document.querySelectorAll('button')].find(x => x.innerText.includes('游客')); if (b) { b.click(); return 'ok'; } return ''; })()",
                6,
                errors,
            )
            probe["guestEntered"] = clicked == "ok"
            await asyncio.sleep(1.5)
            nav = await _eval(
                ws,
                "(() => { localStorage.setItem('yunji-onboarded', '1'); window.history.pushState({}, '', '/settings'); window.dispatchEvent(new PopStateEvent('popstate')); return location.pathname; })()",
                7,
                errors,
            )
            await asyncio.sleep(2.5)
            settings_text = await _eval(
                ws,
                "document.body ? document.body.innerText : ''",
                8,
                errors,
            )
            probe["settingsRoute"] = nav
            probe["settingsRendered"] = "执行层预算与超时" in settings_text
            probe["settingsHasDiagnostics"] = "运行态快照" in settings_text
            probe["settingsTextHead"] = settings_text[:180]
            # 还原 localStorage，避免验收改变用户本机登录/向导状态
            restore_js = (
                "(() => { const saved = " + json.dumps(saved_local) + "; localStorage.clear(); "
                "for (const [k, v] of Object.entries(JSON.parse(saved || '{}'))) localStorage.setItem(k, v); "
                "return 'ok'; })()"
            )
            await _eval(ws, restore_js, 9, errors)

        # 收一段异步控制台错误
        try:
            while True:
                raw = await asyncio.wait_for(ws.recv(), timeout=0.8)
                _record_cdp_error(json.loads(raw), errors)
        except asyncio.TimeoutError:
            pass
    return {"dom": dom, "errors": errors, "probe": probe}


def main() -> int:
    parser = argparse.ArgumentParser(description="AgentWork desktop runtime acceptance")
    parser.add_argument("--port", type=int, default=DEFAULT_PORT)
    parser.add_argument("--skip-build", action="store_true", help="skip cargo build (use existing exe)")
    parser.add_argument("--release", action="store_true", help="accept release exe instead of debug exe")
    parser.add_argument("--json-out", type=Path, default=None)
    args = parser.parse_args()

    exe = ROOT / ("target/release" if args.release else "target/debug") / "aw-desktop.exe"
    original_conf = CONF.read_bytes()
    original_exe_bytes = exe.read_bytes() if exe.exists() else None
    proc = None
    report: dict = {"port": args.port, "passed": False, "checks": {}}
    log_path = ROOT / "target" / "desktop-runtime-acceptance.log"

    try:
        conf = json.loads(original_conf.decode("utf-8"))
        if not conf.get("app", {}).get("windows"):
            raise RuntimeError("tauri.conf.json has no app.windows entry")
        conf["app"]["windows"][0]["additionalBrowserArgs"] = f"--remote-debugging-port={args.port}"
        CONF.write_text(json.dumps(conf, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

        if not args.skip_build:
            build_desktop(args.release)
        if not exe.exists():
            raise FileNotFoundError(f"exe not found: {exe}")

        log_path.parent.mkdir(parents=True, exist_ok=True)
        with log_path.open("wb") as log:
            proc = subprocess.Popen(
                [str(exe)],
                cwd=ROOT,
                stdout=log,
                stderr=subprocess.STDOUT,
            )
            report["pid"] = proc.pid
            target = wait_for_cdp(args.port, timeout=90.0)
            report["cdpTarget"] = {"type": target.get("type"), "url": target.get("url"), "title": target.get("title")}
            cdp = asyncio.run(cdp_inspect(target["webSocketDebuggerUrl"]))
            report["dom"] = cdp["dom"]
            report["probe"] = cdp["probe"]
            report["consoleErrors"] = cdp["errors"]

            startup_file = (
                Path(os.environ.get("LOCALAPPDATA", ""))
                / "ai.yunji.agentwork"
                / "desktop-startup.json"
            )
            startup = None
            if startup_file.exists():
                try:
                    startup = json.loads(startup_file.read_text(encoding="utf-8"))
                except ValueError:
                    pass
            report["startup"] = startup
            stamp = STAMP.read_text(encoding="utf-8").strip() if STAMP.exists() else None
            report["buildTime"] = stamp

            dom = cdp["dom"]
            title = dom.get("title") or ""
            text = dom.get("text") or ""
            # 过滤 WebView2 自身无关的 favicon / 资源 404 噪音，但保留 JS 异常与普通 console.error
            fatal_errors = [e for e in cdp["errors"] if "favicon" not in e.lower()]

            checks = {
                "process_alive": pid_alive(proc.pid),
                "cdp_page": bool(target.get("url")),
                "dom_rendered": dom.get("htmlLen", 0) > 1000 and len(text.strip()) > 20,
                "window_title": "云集智能体工作台" in title,
                "title_has_build": bool(stamp and startup and stamp in str(startup.get("windowTitle"))),
                "startup_file": startup is not None,
                "startup_pid": bool(startup and startup.get("pid") == proc.pid),
                "startup_build": bool(startup and stamp and startup.get("buildTime") == stamp),
                "startup_title": bool(startup and "云集智能体工作台" in str(startup.get("windowTitle"))),
                "startup_dist": bool(startup and startup.get("frontendDistFound")),
                "guest_entered": cdp["probe"]["guestEntered"],
                "settings_rendered": cdp["probe"]["settingsRendered"],
                "settings_diagnostics_ipc": cdp["probe"]["settingsHasDiagnostics"],
                "no_fatal_console_errors": len(fatal_errors) == 0,
            }
            report["checks"] = checks
            report["passed"] = all(checks.values())
    except Exception as exc:
        report["error"] = f"{type(exc).__name__}: {exc}"
    finally:
        if proc is not None:
            kill_tree(proc.pid)
            proc.wait(timeout=10)
            report["cleanedUp"] = True
        CONF.write_bytes(original_conf)
        report["configRestored"] = CONF.read_bytes() == original_conf
        # 用还原后的配置重编，确保交付的 exe 不残留 CDP 调试端口
        if original_exe_bytes is not None:
            try:
                build_desktop(args.release)
                report["exeRebuiltClean"] = True
            except Exception as exc:
                report["exeRebuiltClean"] = False
                report["rebuildError"] = str(exc)

    text = json.dumps(report, ensure_ascii=False, indent=2)
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(text + "\n", encoding="utf-8")
    print(text)
    if report["passed"] and report.get("configRestored") and report.get("exeRebuiltClean"):
        print("[PASS] desktop runtime acceptance")
        return 0
    print("[FAIL] desktop runtime acceptance", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
