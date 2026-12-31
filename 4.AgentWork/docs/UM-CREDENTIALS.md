# AW · UM 登录凭据接入（消费云集启动器 SSO 会话）

> 与启动器跨仓对接见 `E:/软件开发/云集启动器/docs/agentwork-module-integration.md` §5。
> 桌面端 P12 验收见 `docs/P12-DESKTOP-ACCEPTANCE.md`。

---

## 0. 结论先行

AW 不再要求用户二次扫码登录：由云集启动器统一持有 UM SSO 会话，AW 按
**「启动器注入的 `MAYHUB_UM_*` 环境变量 > 本机 `<root>/.launcher-user.json` 会话文件」**
解析身份与凭据；前端与启动诊断只能拿到脱敏视图，token 原文不越出后端进程。

AW 既有的 `commands/auth.rs` 独立登录已从旧版 `connect.php` 迁到同一套 **OAuth 2.1 + OIDC**
（见 §5），保留作为**独立运行兜底**；对接入口统一走云集开放平台 `https://open.yunjii.cn/in`。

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
- **外部依赖（非本仓可代劳）**：在 `https://open.yunjii.cn/in` 一键创建应用（自动落地 UM OAuth 客户端），
  在控制台把回调域名（`127.0.0.1`）加入应用 `domains` 白名单，并用该应用的 `appid`/`appkey`
  配置启动器（`UM_CLIENT_ID`/`UM_CLIENT_SECRET`，兼容 `UM_APPID`/`UM_APPKEY`）。
  启动器侧协议细节见 `E:/软件开发/云集启动器/docs/um-oauth-open-platform.md`。

---

## 5. 独立登录迁移：OAuth 2.1 + OIDC（走 open.yunjii.cn/in）

- **对接入口**：`https://open.yunjii.cn/in`（开放平台自助建档）→ 自动落地 UM OAuth 客户端 →
  拿 `appid`（client_id）/ `appkey`（client_secret），控制台 `domains` 白名单加入 `127.0.0.1`。
- **标准端点**（OIDC Discovery：`https://open.yunjii.cn/.well-known/openid-configuration`）：
  - authorize `https://um.yunjii.cn/php/oauth/authorize.php`
  - token `https://um.yunjii.cn/php/oauth/token.php`
  - userinfo `https://um.yunjii.cn/php/oauth/userinfo.php`
  - 环境变量可覆盖：`UM_AUTHORIZE_URL` / `UM_TOKEN_URL` / `UM_USERINFO_URL` / `UM_SCOPE`。
- **流程**（`commands/auth.rs`）：
  1. `start_um_login`：读 `UM_CLIENT_ID`/`UM_APPID` + `UM_CLIENT_SECRET`/`UM_APPKEY` → 起本机
     `127.0.0.1:0/callback` 回调服务 → 生成 `state` 与 PKCE `code_verifier`（64 位 hex）→
     返回含 `response_type=code`、`client_id`、`redirect_uri`、`state`、`scope=openid profile`、
     `code_challenge=S256(verifier)`、`code_challenge_method=S256` 的 `login_url`。
  2. 前端 `Login.tsx`：识别 `login_url` 含 `/oauth/authorize` 时自动用系统浏览器打开授权页
     （UM 授权页内可扫码/登录），登录区显示「已在浏览器打开登录页」，不再展示本地二维码/iframe；
     回跳事件 `um:login-success` / `um:login-failed` 不变。
  3. 回调 `/callback?code=&state=`：校验 `state` → POST token（`grant_type=authorization_code`、
     `code`、`client_id`、`client_secret`、`redirect_uri`、`code_verifier`）→ 解析 `code==0`、
     `access_token`、`refresh_token`、`expires_in`、`user{openid,nickname,avatar}` →
     再调 userinfo（Bearer）补全 OIDC claims → 合并出 `UmUserInfo` 并 emit 事件。
  4. `get_um_user_info(token)` 改走 userinfo 端点（`sub`/`nickname`/`picture`，兼容旧 `data` 包裹）。
- **移除**：旧版 `connect.php?act=login` / `act=callback` / `check_token.php` 调用与本地二维码生成；
  `UmLoginStartResult` 的 `qrcode_url` / `qr_image_url` / `oauth_code` 字段保留为空串以兼容前端 DTO。
- **验证**：`cargo test -p aw-desktop --lib` **12 passed**，其中 `auth::tests` 覆盖 RFC 7636 官方向量
  `dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk → E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM`、
  授权 URL 参数与转义、verifier 长度/字符集、凭据缺失显式失败；前端 `npm run build` / `tsc --noEmit` 通过。

---

## 4. 验证

- `cargo test -p agent-team --lib um_credentials`：**3 passed / 0 failed**（新增 3 项）；
  `agent-team` 全量单测 822+11+10。
- 桌面端 `npm run build` / `tsc --noEmit`、`cargo check -p aw-desktop` 通过。
- P12 真实运行态验收复跑（OAuth 登录页改造后）：**14/14 PASS**，`desktop-startup.json` 含 `um: null`（未登录态），
  `consoleErrors: []`，配置与 exe 已还原。

> 未覆盖：真实 UM 回跳登录（需 UM 侧回跳白名单与真实账号），本轮以本地会话文件与 env 注入的
> 单元/端到端断言验证解析链路。


---

## 6. AI 全流程接入实测（domain-proof 自助发号，2026-12-31）

按 `open.yunjii.cn/.well-known/agent.json` 的 `site-self-onboard` 技能，站点 AI 自己走完 open+UM 对接，
无需真人会话、无需填表、无需令牌：

| 步骤 | 动作 | 结果 |
|---|---|---|
| 1 | `node web/scripts/site-self-onboard.mjs plan aw.yunjii.cn --project 4.AgentWork` | 生成 `4.AgentWork/.well-known/yunjii.json` |
| 2 | 部署声明到 `aw.yunjii.cn` 站点根 | `https://aw.yunjii.cn/.well-known/yunjii.json` → 200 |
| 3 | `finish aw.yunjii.cn`（联邦 join 回抓自证） | `status=1` verified |
| 4 | onboard（domain-proof 档） | UM `appid=100023`，`appkey` 仅经响应回传；`admission=green` |
| 5 | 回调域名白名单 | UM `um_apps.domains` 扩为 `["aw.yunjii.cn","127.0.0.1","localhost"]`，应用名 `AgentWork · AI 智能体工作台` |

- 声明文件 `4.AgentWork/.well-known/yunjii.json` 为公开字段（name/type/protocols/capabilities/mcp_endpoint/repo/verify），
  不含任何凭据；`verify` 由平台下发用于域名自证。
- 凭据落点：云集库 `site/aw/UM_CLIENT_ID` / `site/aw/UM_CLIENT_SECRET`；本机用户级环境变量
  `UM_CLIENT_ID` / `UM_CLIENT_SECRET`（AW 独立登录与启动器共用同一 OAuth 客户端）。
- 实测：`GET /login`（启动器 CLI web）→ 302 到 `um.yunjii.cn/php/oauth/authorize.php?client_id=100023&redirect_uri=http://127.0.0.1:8787/um-callback&...`；
  UM 授权页对 `127.0.0.1` / `localhost` / `aw.yunjii.cn` 三个回调均返回「授权登录 - AgentWork · AI 智能体工作台」。

> 未覆盖：真实账号在授权页完成登录后的 code 换 token 回跳（需真人扫码/登录一次）。
