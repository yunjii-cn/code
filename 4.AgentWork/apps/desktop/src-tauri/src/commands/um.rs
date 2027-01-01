// UM 登录凭据接入：消费/共享云集启动器的 SSO 会话（不重复造登录体系）。
//
// 启动器 `um_sso` 把登录会话落在 <root>/.launcher-user.json，并在 spawn 本地模块时
// 注入 MAYHUB_UM_* 环境变量；AW 独立 OAuth 2.1 登录成功后也会把同一会话写回该文件
// （见 commands::auth），实现「任一侧登录、两侧共享」。agent_team::UmCredentials 按
// 「env 优先、会话文件兜底」解析，仅向前端/诊断回传脱敏视图。
//
// 本模块额外负责**过期续期**：会话过期（或临期）且持 refresh_token 时，用 OAuth 2.1
// refresh 端点轮换新令牌并回写共享会话文件，用户无需重新扫码。

use std::path::Path;

use agent_team::{UmCredentials, UmIdentityView, UmOAuthConfig};

use crate::AppResult;

/// 临期阈值：距过期不足 60 秒即视为需要续期。
const REFRESH_SKEW_MS: u64 = 60_000;

/// 解析当前 UM 身份（脱敏）：env > 有效会话文件；临期/过期但持 refresh_token 则就地续期并回写。
pub async fn resolve_um_identity() -> Option<UmIdentityView> {
    // 1) 启动器注入的环境变量（spawn 时注入，未过期即有效）
    if let Some(c) = UmCredentials::from_env() {
        return Some(c.redacted());
    }

    let root = agent_team::default_launcher_root();

    // 2) 共享会话文件
    if let Some(raw) = UmCredentials::load_session_raw(&root) {
        let valid = raw.is_valid();
        if valid && !raw.needs_refresh(REFRESH_SKEW_MS) {
            return Some(raw.redacted());
        }
        if raw.needs_refresh(REFRESH_SKEW_MS) {
            if let Some(newc) = try_refresh(&root, &raw).await {
                return Some(newc.redacted());
            }
        }
        if valid {
            // 续期失败但旧令牌仍有效：先用着，过期后再处理
            return Some(raw.redacted());
        }
    }
    None
}

/// 用 refresh_token 续期并回写共享会话；任何失败只记日志、返回 `None`。
async fn try_refresh(root: &Path, current: &UmCredentials) -> Option<UmCredentials> {
    let cfg = UmOAuthConfig::from_env().ok()?;
    let client = agent_team::build_um_http_client().ok()?;
    match agent_team::refresh_um_credentials(&client, &cfg, current).await {
        Ok(newc) => {
            if let Err(e) = agent_team::save_um_session(root, &newc) {
                tracing::warn!("UM 续期后写回共享会话失败: {e}");
            }
            Some(newc)
        }
        Err(e) => {
            tracing::warn!("UM refresh 续期失败: {e}");
            None
        }
    }
}

/// 读取当前可用的 UM 身份（未登录返回 null；不含 token 原文）。
/// 会话过期但持 refresh_token 时会自动续期。
#[tauri::command]
pub async fn get_launcher_um_identity() -> AppResult<Option<UmIdentityView>> {
    Ok(resolve_um_identity().await)
}
