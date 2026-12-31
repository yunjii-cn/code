// UM 登录凭据接入：消费云集启动器的 SSO 会话（不重复造登录体系）。
//
// 启动器 `um_sso` 在登录成功后把会话落在 <root>/.launcher-user.json，并在
// spawn 本地模块时注入 MAYHUB_UM_* 环境变量；agent_team::UmCredentials 按
// 「env 优先、会话文件兜底」解析，仅向前端/诊断回传脱敏视图。

use agent_team::{UmCredentials, UmIdentityView};

use crate::AppResult;

/// 读取当前可从启动器继承的 UM 身份（未登录返回 null；不含 token 原文）。
#[tauri::command]
pub async fn get_launcher_um_identity() -> AppResult<Option<UmIdentityView>> {
    Ok(UmCredentials::resolve(None).map(|c| c.redacted()))
}
