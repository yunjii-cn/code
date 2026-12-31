# P12 桌面端打包与真实运行态验收报告

> 对应实现：`docs/EXECUTION-LAYER.md` §15（P12）；提交 `e3593ad`（分支 `agentwork`）。
> 验收日期：2026-12-30。验收对象：AgentWork（AW）真实桌面 exe，非 `cargo check` / 单测 / stdio 模拟。

---

## 0. 结论先行

P0–P11 的验证此前停在编译检查、单元测试与 ACP stdio E2E，桌面 exe 从未被真正拉起。P12 把
**「一键打包 → 产物校验 → 真实 exe 启动 → WebView2 CDP 检查 → 诊断 IPC → 清理还原」**闭环成可重复执行的验收链。

- **release 真实 exe 14 项 CDP 验收全部 PASS**，`consoleErrors: []`，`configRestored: true`，`exeRebuiltClean: true`。
- 首次实机验收暴露并修复了 **2 处被 `cargo check` 掩盖的真实缺陷**（`devUrl` 导致 `about:blank`、缺 Tauri capabilities 导致 ACL 拒绝）。
- 代码回归全绿：`agent-team` 819+11+10、`timeflow-ai` 78、前端构建与类型检查、关键 crate check、5 个 E2E。

---

## 1. 验收环境与对象

| 项 | 实测值 |
|---|---|
| 系统 / 运行时 | Windows，WebView2，Tauri v2 |
| exe 路径 | `4.AgentWork/target/release/aw-desktop.exe` |
| 产物体积 | 16,822,272 字节（约 16.0 MiB），PE 头 `MZ` + `PE\0\0` 有效 |
| 构建时间戳 `VER_BUILD_TIME` | `2026.12.30.1807`（验收当时） |
| 窗口标题 | `云集智能体工作台 v2026.12.30.1807` |
| AI 配置（脱敏） | `OpenAi` / `qwen4-35b-a3b-ud-q4_k_xl` / `http://127.0.0.1:18080/v1` / `hasApiKey: true` / `enabled: false` |
| 执行预算 | `max_history_chars=24000`、`acp_history_chars=12000`、`tool_timeout_secs=60`、`approval_timeout_secs=300` |
| 启动诊断文件 | `%LOCALAPPDATA%/ai.yunji.agentwork/desktop-startup.json` |

---

## 2. 三项可复现产物

| 脚本 | 职责 | 关键保障 |
|---|---|---|
| `scripts/build-desktop.bat`（纯 ASCII） | 检测 cargo/node → `npm run build` 生成 `.build-version` → 默认 `cargo build --release -p aw-desktop`；设 `AW_DESKTOP_BUNDLES=nsis\|msi` 时改走 `npx tauri build --bundles` → 调产物校验 | Tauri CLI 2.11.4 不接受 `--bundles none`，故默认直出独立 exe；`CARGO_BUILD_JOBS` 默认 1 防并发 OOM |
| `scripts/verify_desktop_release.py` | 校验 `dist/index.html` + assets、exe PE 头与体积、`VER_BUILD_TIME` 嵌入 exe、可选启动诊断一致性，输出 JSON | 将「打包成功」与「产物真的可用」拆开验证 |
| `scripts/verify_desktop_runtime.py` | 临时向 `tauri.conf.json` 注入 `--remote-debugging-port=9229`，编译并拉起真实 exe，经 CDP 检查 DOM/console/启动快照，模拟游客进入并跳转 `/settings` 验证诊断 IPC；`finally` 清进程树、按原始字节还原配置并重编干净 exe | `--release` 验 release exe；备份/还原 localStorage，验收不污染用户本机状态 |

启动诊断由 `apps/desktop/src-tauri/src/commands/diagnostics.rs` 负责：启动时写
`<app_local_data_dir>/desktop-startup.json`（buildTime、窗口标题、PID、repoPath、AI 脱敏配置、
执行预算、ACP 会话数、租约归属、frontendDist 标记），并暴露 `get_runtime_diagnostics` 命令供
Settings 页「诊断」区块实时刷新；写盘失败仅告警、不阻断启动。

---

## 3. 14 项 CDP 验收明细（release exe）

原始报告：`target/desktop-runtime-acceptance-release.json`（PID `19072`）。
CDP 页面：`http://tauri.localhost/`，`readyState: complete`，`htmlLen: 3773`。

| # | 检查项 | 结果 | 依据 |
|---|---|---|---|
| 1 | `process_alive` | PASS | `tasklist` 命中 PID 19072 |
| 2 | `cdp_page` | PASS | `http://tauri.localhost/` |
| 3 | `dom_rendered` | PASS | DOM 3773 字节，登录/向导页完整渲染 |
| 4 | `window_title` | PASS | 含「云集智能体工作台」 |
| 5 | `title_has_build` | PASS | `v2026.12.30.1807` 与 `.build-version` 一致 |
| 6 | `startup_file` | PASS | `desktop-startup.json` 存在且可解析 |
| 7 | `startup_pid` | PASS | `startup.pid == 19072` |
| 8 | `startup_build` | PASS | `startup.buildTime == 2026.12.30.1807` |
| 9 | `startup_title` | PASS | `云集智能体工作台 v2026.12.30.1807` |
| 10 | `startup_dist` | PASS | `frontendDistFound: true`（内嵌前端已随 exe 发布） |
| 11 | `guest_entered` | PASS | 点击「以游客身份进入」成功进入主界面 |
| 12 | `settings_rendered` | PASS | `/settings` 渲染「执行层预算与超时」 |
| 13 | `settings_diagnostics_ipc` | PASS | 页面出现「运行态快照」，即 `get_runtime_diagnostics` IPC 成功 |
| 14 | `no_fatal_console_errors` | PASS | `consoleErrors: []` |

附加收尾断言：`cleanedUp: true`（进程树已清）、`configRestored: true`（配置按原始字节还原）、
`exeRebuiltClean: true`（交付 exe 不残留 CDP 调试端口）。
debug exe 同样完成一轮 14 项全绿（`target/desktop-runtime-acceptance.json`，DOM 36131 字节，
主界面含「审批策略中心 / ACP 会话与租约 / 文件合并」执行层面板）。

---

## 4. 实机暴露并修复的两处缺陷

这两处均为**静态检查与单元测试完全无法发现**的运行态问题：

1. **`tauri.conf.json` 配置 `devUrl: http://localhost:1420`**
   - 现象：独立 debug exe 仍尝试连接 vite dev server，WebView 停在 `about:blank`，DOM 仅 413 字节。
   - 修复：删除 `devUrl`，`beforeDevCommand` 改为 `npm run build`，dev/debug/独立 exe 统一加载内嵌 `frontendDist`。
2. **缺少 `src-tauri/capabilities/default.json`**
   - 现象：`gen/schemas/capabilities.json` 为 `{}`，前端 `event.listen not allowed` ×2，设置持久化插件同样被 ACL 拒绝。
   - 修复：新建 `capabilities/default.json`，补 `core:default`、`shell:default`、`store:default`。

> 经验固化：Tauri v2 桌面端独立运行红线已写入项目长期笔记，与 AW P12 验收脚本配套，后续任何桌面改动须重跑
> `verify_desktop_runtime.py --release`，不得只凭 `cargo check` 判定通过。

---

## 5. 回归矩阵

| 项目 | 命令 / 范围 | 结果 |
|---|---|---|
| 执行层单测 | `cargo test -p agent-team` | 819 + 11 + 10 全部通过 |
| 相邻 crate | `cargo test -p timeflow-ai` | 78 通过 |
| 前端 | `npm run build`、`tsc --noEmit` | 通过 |
| 关键 crate | `cargo check -p aw-desktop -p aw-brain-api -p aw-mcp-bridge` | 通过 |
| E2E | 5 个执行层 E2E 脚本 | 全部通过 |
| 产物 | `scripts/build-desktop.bat` + `verify_desktop_release.py` | PASS |
| 运行态 | `verify_desktop_runtime.py --release` | 14/14 PASS |

交付：AW 仓 commit `e3593ad`，分支 `agentwork`，`origin`（GitHub）与 `gitee` 双推与本地 HEAD 一致。

---

## 6. 复现命令

```bash
cd 4.AgentWork
scripts\build-desktop.bat
python -X utf8 scripts\verify_desktop_release.py --exe target\release\aw-desktop.exe
python -X utf8 scripts\verify_desktop_runtime.py --release --json-out target\desktop-runtime-acceptance-release.json
```

> **一致性提示**：`.build-version` 由 `npm run build` 重写。若之后单独执行过前端构建而未重新编译 Rust exe，
> `verify_desktop_release.py` 会因「新时间戳 vs 旧 exe」报 `stamp_embedded: false`——这不是运行态退化，
> 重新运行 `scripts\build-desktop.bat` 使时间戳与 exe 同步即可。

---

## 7. 诚实边界（本次未覆盖）

- 未执行 NSIS / MSI 安装器实测（仅验证独立 release exe；`AW_DESKTOP_BUNDLES=nsis|msi` 为可选路径）。
- 未接入 UM 登录态（验收以「游客身份进入」覆盖主界面与设置页 IPC）。
- 未从云集启动器「发现应用」面板拉起 AW 模块（属下一步跨仓对接范围）。
- 未做多机 / 多 Windows 版本兼容矩阵，仅在开发机 RTX 3090 + WebView2 环境实测。
