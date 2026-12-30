"""Verify a built AgentWork desktop artifact (exe + frontend dist + version stamp).

Usage:
    python -X utf8 scripts/verify_desktop_release.py [--exe PATH] [--startup-file PATH]
                                                     [--json-out PATH]

Checks:
  1. frontend dist/index.html and hashed assets exist
  2. exe exists, has a valid PE header (MZ + PE signature), size > 1 MiB
  3. .build-version stamp is embedded in the exe (VER_BUILD_TIME injected at build time)
  4. optional startup diagnostics JSON matches build time / window title / pid
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
STAMP_FILE = ROOT / "apps" / "desktop" / ".build-version"
DIST_DIR = ROOT / "apps" / "desktop" / "dist"
STAMP_RE = re.compile(r"^\d{4}\.\d{2}\.\d{2}\.\d{4}$")


def default_exe() -> Path:
    for candidate in (
        ROOT / "target" / "release" / "aw-desktop.exe",
        ROOT / "target" / "debug" / "aw-desktop.exe",
        ROOT / "apps" / "desktop" / "src-tauri" / "target" / "release" / "aw-desktop.exe",
    ):
        if candidate.exists():
            return candidate
    return ROOT / "target" / "release" / "aw-desktop.exe"


def read_stamp() -> str | None:
    if not STAMP_FILE.exists():
        return None
    value = STAMP_FILE.read_text(encoding="utf-8").strip()
    return value if STAMP_RE.match(value) else None


def verify(exe: Path, startup_file: Path | None) -> dict:
    report: dict = {
        "exe": str(exe),
        "exeExists": exe.exists(),
        "peValid": False,
        "sizeBytes": 0,
        "buildTime": read_stamp(),
        "buildTimeEmbedded": False,
        "distIndex": (DIST_DIR / "index.html").exists(),
        "distAssets": len(list((DIST_DIR / "assets").glob("*"))) if (DIST_DIR / "assets").exists() else 0,
        "startup": None,
        "checks": {},
    }

    if report["exeExists"]:
        data = exe.read_bytes()
        report["sizeBytes"] = len(data)
        report["peValid"] = (
            len(data) > 1024
            and data[:2] == b"MZ"
            and data.find(b"PE\x00\x00", 0x40, 0x400) > 0
            and len(data) > 1024 * 1024
        )
        stamp = report["buildTime"]
        report["buildTimeEmbedded"] = bool(stamp and stamp.encode("ascii") in data)

    if startup_file and startup_file.exists():
        try:
            startup = json.loads(startup_file.read_text(encoding="utf-8"))
            report["startup"] = {
                "file": str(startup_file),
                "buildTime": startup.get("buildTime"),
                "windowTitle": startup.get("windowTitle"),
                "pid": startup.get("pid"),
                "frontendDistFound": startup.get("frontendDistFound"),
                "aiModel": (startup.get("ai") or {}).get("model"),
            }
        except (ValueError, OSError) as exc:
            report["startupError"] = str(exc)

    checks = {
        "dist_index": report["distIndex"],
        "dist_assets": report["distAssets"] > 0,
        "exe_exists": report["exeExists"],
        "pe_valid": report["peValid"],
        "stamp_present": bool(report["buildTime"]),
        "stamp_embedded": report["buildTimeEmbedded"],
    }
    if startup_file:
        checks["startup_file"] = report["startup"] is not None
        if report["startup"]:
            checks["startup_matches_build"] = report["startup"]["buildTime"] == report["buildTime"]
            checks["startup_title"] = bool(report["startup"]["windowTitle"])
            checks["startup_dist"] = bool(report["startup"]["frontendDistFound"])
    report["checks"] = checks
    report["passed"] = all(checks.values())
    return report


def main() -> int:
    parser = argparse.ArgumentParser(description="Verify AgentWork desktop release artifact")
    parser.add_argument("--exe", type=Path, default=None)
    parser.add_argument("--startup-file", type=Path, default=None)
    parser.add_argument("--json-out", type=Path, default=None)
    args = parser.parse_args()

    report = verify(args.exe or default_exe(), args.startup_file)
    text = json.dumps(report, ensure_ascii=False, indent=2)
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(text + "\n", encoding="utf-8")
    print(text)
    if not report["passed"]:
        failed = [k for k, v in report["checks"].items() if not v]
        print(f"[FAIL] checks failed: {', '.join(failed)}", file=sys.stderr)
        return 1
    print("[PASS] desktop release artifact verified")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
