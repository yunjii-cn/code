# AW · UM 登录凭据接入（消费云集启动器 SSO 会话）

> 与启动器跨仓对接见 `E:/软件开发/云集启动器/docs/agentwork-module-integration.md` §5。
> 桌面端 P12 验收见 `docs/P12-DESKTOP-ACCEPTANCE.md`。

---

## 0. 结论先行

AW 不再要求用户二次扫码登录：由云集启动器统一持有 UM SSO 会话，AW 按
**「启动器注入的 `MAYHUB_UM_*` 环境变量 > 本机 `<root>/.launcher-user.json` 会话文件」**
解析身份与凭据；前端与启动诊断只能拿到脱敏视图，token 原文不越出后端进程。

AW 既有的 `commands/auth.rs` 独立二维码登录（`UM_APPID` / `UM_APPKEY`）保留作为**独立运行兜底**，
不删除、不改变既有行为。

---

## 1. 跨仓数据流

```
UM 登录页 ──302 redirect_uri──> 启动器 127.0.0.1:8787/um-callback?yunji_user=<base64(JSON)>
                                   │ yunjii_launcher_core::um_sso::save_session
                                   ▼
                         <root>/.launcher-user.json  (LauncherUser)
                                   │ process::launch_once → inject_mayhub_um_env
                                   ▼
     启动器 modules.run ──spawn──> cmd.exe /C 4.AgentWork\scripts\launch-desktop.bat
                                   │ start /wait 继承环境变量
                                   ▼
                        aw-desktop.exe (MAYHUB_UM_*)
                                   │ agent_team::UmCredentials::resolve
                        ┌──────────┴───────────┐
                        ▼                      ▼
              UmIdentityView（脱敏）     inject_env（透传下游执行器）
              · Login.tsx storeUser     · AgentLoop / ExecutorAdapter 子进程
              · Settings 诊断区
              · desktop-startup.json
```

`MAYHUB_UM_*` 键集合与启动器 `um_sso::inject_mayhub_um_env_with` 逐字一致：
`MAYHUB_UM_SUB / NAME / PICTURE / TOKEN / ACCESS_TOKEN / EXPIRES`。

---

## 2. 代码落点

| 文件 | 改动 |
|---|---|
| `platformkit/crates/agent-team/src/um_credentials.rs`（新增） | `UmCredentials`（`from_env_map` / `from_env` / `from_session_file` / `resolve` / `redacted` / `inject_env`）、`UmIdentityView`、`UmCredentialSource`、`session_file_path`、`default_launcher_root`；3 个单测覆盖环境变量、过期拒绝、会话文件损坏/过期容错与脱敏断言 |
| `platformkit/crates/agent-team/src/lib.rs` | 声明 `mod um_credentials` 并导出上述公共类型与函数 |
| `apps/desktop/src-tauri/src/commands/um.rs`（新增） | `get_launcher_um_identity` 命令，返回脱敏 `Option<UmIdentityView>` |
| `apps/desktop/src-tauri/src/commands/diagnostics.rs` | `RuntimeDiagnostics` 新增 `um: Option<UmIdentityView>`，启动快照同步落盘 |
| `apps/desktop/src-tauri/src/commands/mod.rs`、`src-tauri/src/lib.rs` | 注册 `um` 模块与命令 |
| `apps/desktop/src/lib/tauri.ts` | 新增 `UmIdentityView`、`UmCredentialSource`、`getLauncherUmIdentity`；`RuntimeDiagnostics.um` |
| `apps/desktop/src/views/Login.tsx` | 初始化时优先读启动器身份并 `storeUser` 直通主界面；失败再回退既有二维码登录 |
| `apps/desktop/src/views/Settings.tsx` | 诊断快照新增「UM 身份（启动器）」行，展示昵称/openid、来源与凭据状态 |

---

## 3. 安全与失效边界

- **脱敏硬约束**：`UmIdentityView` 只有 `hasToken` / `hasAccessToken` 布尔值；单测断言序列化结果不含 token 原文。
- **有效性校验**：`openid` 与 `token` 均非空，且 `expires_at` 未过期；过期、坏 JSON、缺文件一律返回 `None`，不阻断 AW 启动。
- **来源可观测**：`source = launcherEnv | launcherSession`，便于判断 AW 是否经启动器拉起。
- **退出登录权威在启动器**：`127.0.0.1:8787/logout` 清除 `<root>/.launcher-user.json`；AW 重启后即不再继承身份（若进程 env 仍含旧值，需重启启动器会话）。
- **外部依赖（非本仓可代劳）**：UM 侧须登记 `http://127.0.0.1:8787/um-callback` 为允许回跳 URI 并携带 `yunji_user`，详见启动器 `um_sso.rs` 顶部说明。

---

## 4. 验证

- `cargo test -p agent-team --lib um_credentials`：**3 passed / 0 failed**（新增 3 项）；
  `agent-team` 全量单测 822+11+10。
- 桌面端 `npm run build` / `tsc --noEmit`、`cargo check -p aw-desktop` 通过。
- P12 真实 release exe CDP 验收复跑：**14/14 PASS**，`desktop-startup.json` 含 `um: null`（未登录态），
  `consoleErrors: []`，配置与 exe 已还原。

> 未覆盖：真实 UM 回跳登录（需 UM 侧回跳白名单与真实账号），本轮以本地会话文件与 env 注入的
> 单元/端到端断言验证解析链路。
