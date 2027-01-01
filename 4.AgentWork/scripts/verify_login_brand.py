"""AW 登录页「站内品牌化」运行态验收：真实 WebView2 里读 computed style。

静态构建只能证明 CSS 里写了令牌；本脚本在真实 aw-desktop.exe 的登录页上读取
`getComputedStyle`，断言实际渲染色就是 site-shared/styles/tokens.css 的站内品牌值。

复用 verify_desktop_runtime.py 的 conf 注入 / 构建 / CDP / 清理套路；
不点「游客进入」，保持在登录页。finally 还原 conf 并按还原后的配置重编干净 exe。

用法：
    python -X utf8 scripts/verify_login_brand.py [--port 9231] [--skip-build] [--json-out PATH]
"""

from __future__ import annotations

import argparse
import asyncio
import json
import subprocess
import sys
from pathlib import Path

import websockets

from verify_desktop_runtime import (
    CONF,
    ROOT,
    DEFAULT_PORT,
    _eval,
    build_desktop,
    kill_tree,
    wait_for_cdp,
)

try:
    sys.stdout.reconfigure(encoding="utf-8")
except Exception:
    pass

# 站内令牌的期望值（site-shared/styles/tokens.css 与 aw.yunjii.cn/src/index.css 同款）
AW_PRIMARY = "#1e6cf0"
AW_HOVER = "#1553c7"
AW_SOFT = "#5b9bff"
YJ_RED = "#e61912"
COLOR_BG_DARK = "rgb(11, 13, 18)"
COLOR_SURFACE_DARK = "rgb(18, 22, 32)"
YJ_RED_RGB = "rgb(230, 25, 18)"

PROBE_EXPR = r"""JSON.stringify((() => {
  const cs = getComputedStyle(document.documentElement);
  const tok = (n) => cs.getPropertyValue(n).trim();
  const all = (sel) => [...document.querySelectorAll(sel)];
  const root = all('div').find(d => typeof d.className === 'string'
    && d.className.includes('fixed inset-0') && d.className.includes('overflow-hidden')
    && d.className.includes('bg-aw-mesh'));
  const aw = all('div').find(d => d.textContent.trim() === 'AW'
    && typeof d.className === 'string' && d.className.includes('bg-gradient-to-br'));
  const badge = all('span').find(s => s.textContent.trim() === '云集');
  const card = all('div').find(d => typeof d.className === 'string'
    && d.className.includes('rounded-3xl') && d.className.includes('backdrop-blur-xl'));
  const style = (el, prop) => el ? getComputedStyle(el)[prop] : null;
  return {
    title: document.title,
    text: document.body ? document.body.innerText.slice(0, 400) : '',
    tokens: {
      awPrimary: tok('--aw-primary'), awHover: tok('--aw-hover'),
      awSoft: tok('--aw-soft'), yjRed: tok('--yj-red'),
      colorBg: tok('--color-bg'), colorSurface: tok('--color-surface'),
      brandPrimary: tok('--brand-primary')
    },
    root: root ? { cls: root.className, bg: style(root, 'backgroundColor'),
                   bgImage: style(root, 'backgroundImage') } : null,
    awBlock: aw ? { bgImage: style(aw, 'backgroundImage'), color: style(aw, 'color') } : null,
    badge: badge ? { bg: style(badge, 'backgroundColor'), text: badge.textContent.trim() } : null,
    card: card ? { bg: style(card, 'backgroundColor'), border: style(card, 'borderColor') } : null
  };
})())"""


async def inspect(ws_url: str) -> tuple[dict, list[str]]:
    errors: list[str] = []
    async with websockets.connect(ws_url, max_size=8 * 1024 * 1024) as ws:
        await ws.send(json.dumps({"id": 1, "method": "Runtime.enable"}))
        await ws.send(json.dumps({"id": 2, "method": "Log.enable"}))
        # exe 可能复用上次验收残留的 localStorage 游客态而直接进主界面；
        # 备份 → clear + reload 让页面回到登录页 → 验收结束前原样还原。
        saved = await _eval(ws, "JSON.stringify(localStorage)", 3, errors)
        await _eval(ws, "(() => { localStorage.clear(); location.reload(); return 'ok'; })()", 4, errors)
        await asyncio.sleep(2.5)
        snap = None
        for i in range(30):
            raw = await _eval(ws, PROBE_EXPR, 100 + i, errors)
            try:
                snap = json.loads(raw)
            except ValueError:
                await asyncio.sleep(0.4)
                continue
            if snap.get("root") and snap.get("awBlock") and snap.get("card"):
                break
            await asyncio.sleep(0.4)
        if not snap:
            raise RuntimeError("登录页品牌探针未拿到 DOM")
        await asyncio.sleep(0.5)
        restore_js = (
            "(() => { const saved = " + json.dumps(saved) + "; localStorage.clear(); "
            "for (const [k, v] of Object.entries(JSON.parse(saved || '{}'))) localStorage.setItem(k, v); "
            "return 'ok'; })()"
        )
        await _eval(ws, restore_js, 900, errors)
        return snap, errors


def main() -> int:
    ap = argparse.ArgumentParser(description="AW 登录页站内品牌化运行态验收")
    ap.add_argument("--port", type=int, default=DEFAULT_PORT + 2)
    ap.add_argument("--skip-build", action="store_true", help="复用已有带 CDP 端口的 exe")
    ap.add_argument("--json-out", type=Path, default=None)
    args = ap.parse_args()

    exe = ROOT / "target" / "debug" / "aw-desktop.exe"
    original_conf = CONF.read_bytes()
    proc = None
    report: dict = {"port": args.port, "passed": False, "checks": {}}
    log_path = ROOT / "target" / "login-brand-acceptance.log"

    try:
        conf = json.loads(original_conf.decode("utf-8"))
        conf["app"]["windows"][0]["additionalBrowserArgs"] = f"--remote-debugging-port={args.port}"
        CONF.write_text(json.dumps(conf, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        if not args.skip_build:
            build_desktop(False)
        if not exe.exists():
            raise FileNotFoundError(f"exe not found: {exe}")

        log_path.parent.mkdir(parents=True, exist_ok=True)
        with log_path.open("wb") as log:
            proc = subprocess.Popen([str(exe)], cwd=ROOT, stdout=log, stderr=subprocess.STDOUT)
            report["pid"] = proc.pid
            target = wait_for_cdp(args.port, timeout=90.0)
            report["cdpTarget"] = {"type": target.get("type"), "url": target.get("url")}
            snap, errors = asyncio.run(inspect(target["webSocketDebuggerUrl"]))
            report["brand"] = snap
            report["consoleErrors"] = errors

            t = snap.get("tokens") or {}
            root = snap.get("root") or {}
            aw = snap.get("awBlock") or {}
            badge = snap.get("badge") or {}
            card = snap.get("card") or {}
            text = snap.get("text") or ""
            brand_primary = t.get("brandPrimary", "")
            checks = {
                "login_page_rendered": "云集智能体工作台" in text and "AgentWork" in text,
                "token_aw_primary": t.get("awPrimary") == AW_PRIMARY,
                "token_aw_hover_soft": t.get("awHover") == AW_HOVER and t.get("awSoft") == AW_SOFT,
                "token_yj_red": t.get("yjRed") == YJ_RED,
                "token_color_bg_surface": t.get("colorBg") == "#0b0d12" and t.get("colorSurface") == "#121620",
                "brand_primary_follows_token": brand_primary in (
                    AW_PRIMARY, "rgb(30, 108, 240)", "var(--aw-primary)"
                ),
                "root_uses_station_mesh": "bg-aw-mesh" in (root.get("cls") or "")
                and (root.get("bg") == COLOR_BG_DARK or COLOR_BG_DARK in (root.get("bgImage") or "")),
                "brand_block_aw_gradient": "linear-gradient" in (aw.get("bgImage") or "")
                and ("30, 108, 240" in (aw.get("bgImage") or "") or "91, 155, 255" in (aw.get("bgImage") or "")),
                "yunjii_red_badge": (badge.get("text") == "云集" and badge.get("bg") == YJ_RED_RGB),
                "card_uses_surface": card.get("bg") == COLOR_SURFACE_DARK,
                "no_old_blue_500": "#3b82f6" not in brand_primary and "59, 130, 246" not in brand_primary,
                "no_console_errors": not [e for e in errors if "favicon" not in e.lower()],
            }
            report["checks"] = checks
            report["passed"] = all(checks.values())
    except Exception as exc:  # noqa: BLE001
        report["error"] = f"{type(exc).__name__}: {exc}"
    finally:
        if proc is not None:
            kill_tree(proc.pid)
        CONF.write_bytes(original_conf)
        report["configRestored"] = CONF.read_bytes() == original_conf
        if not args.skip_build:
            try:
                build_desktop(False)
                report["exeRebuiltClean"] = True
            except Exception as exc:  # noqa: BLE001
                report["exeRebuiltClean"] = False
                report["rebuildError"] = str(exc)

    out = args.json_out or ROOT / "target" / "login-brand-acceptance.json"
    out.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    for k, v in report["checks"].items():
        print(f"[{'PASS' if v else 'FAIL'}] {k}")
    if report.get("error"):
        print("ERROR:", report["error"])
    print("REPORT:", out)
    print("RESULT:", "PASS" if report["passed"] else "FAIL")
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
