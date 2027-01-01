// 用户认证命令（UM 统一身份系统 · OAuth 2.1 + OIDC）
//
// 对接入口：云集开放平台 https://open.yunjii.cn/in 自助建档（自动落地 UM OAuth 客户端，
// 拿到 appid/appkey），并把本机回调域名加入应用白名单。
// 标准端点（OIDC Discovery: https://open.yunjii.cn/.well-known/openid-configuration）：
//   authorize https://um.yunjii.cn/php/oauth/authorize.php
//   token     https://um.yunjii.cn/php/oauth/token.php
//   userinfo  https://um.yunjii.cn/php/oauth/userinfo.php
//
// 流程（Authorization Code + PKCE S256）：
// 1. 启动本地 127.0.0.1 回调服务器（随机端口）；
// 2. 生成 state + code_verifier，拼授权 URL，返回给前端在系统浏览器打开（UM 授权页可扫码）；
// 3. UM 回跳 /callback?code=&state= → 校验 state → 用 code + code_verifier 换 token → userinfo；
// 4. **把会话写回启动器共享会话文件** `<root>/.launcher-user.json`（含 refresh_token）——
//    一次登录，启动器 / 下游引擎 / 下次启动的 AW 都复用；
// 5. 发 um:login-success 事件，前端只落脱敏身份（token 不进入前端存储）。

use agent_team::{UmCredentialSource, UmCredentials, UmOAuthConfig};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use tauri::Emitter;

use crate::AppResult;

/// UM 登录启动结果（前端拿 login_url 在系统浏览器打开）
#[derive(Serialize, Clone)]
pub struct UmLoginStartResult {
    /// 登录会话 ID
    pub session_id: String,
    /// 完整授权 URL（系统浏览器打开，UM 授权页内可扫码/登录）
    pub login_url: String,
    /// 兼容旧字段：OAuth 2.1 流程不再下发第三方二维码，保留为空串
    pub qrcode_url: String,
    /// 兼容旧字段：OAuth 2.1 流程由浏览器直接承载授权页，保留为空串
    pub qr_image_url: String,
    /// 本地回调地址
    pub redirect_uri: String,
    /// 兼容旧字段：原 oauth_code，OAuth 2.1 流程留空
    pub oauth_code: String,
}

/// UM 用户信息
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct UmUserInfo {
    pub social_uid: Option<String>,
    pub user_id: Option<u64>,
    pub nickname: Option<String>,
    pub faceimg: Option<String>,
    pub avatar: Option<String>,
    pub gender: Option<String>,
    pub location: Option<String>,
    pub access_token: Option<String>,
    pub token: Option<String>,
}

/// 当前登录会话状态
#[derive(Default)]
pub struct UmLoginSession {
    pub session_id: Option<String>,
    pub user_info: Option<UmUserInfo>,
    pub server_handle: Option<tokio::task::JoinHandle<()>>,
    pub shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

/// 启动 UM 登录流程（OAuth 2.1 授权码 + PKCE S256）
#[tauri::command]
pub async fn start_um_login(
    state: tauri::State<'_, crate::AppState>,
    app: tauri::AppHandle,
) -> AppResult<UmLoginStartResult> {
    let cfg = UmOAuthConfig::from_env().map_err(|e| crate::AppError::Other(e))?;

    let session_id = uuid::Uuid::new_v4().to_string();
    let oauth_state = uuid::Uuid::new_v4().to_string();
    let code_verifier = agent_team::generate_code_verifier();
    let code_challenge = agent_team::pkce_s256(&code_verifier);

    // 启动本地 HTTP 回调服务器
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await
        .map_err(|e| crate::AppError::Other(format!("启动本地回调服务器失败: {e}")))?;
    let addr: SocketAddr = listener.local_addr()
        .map_err(|e| crate::AppError::Other(format!("获取本地地址失败: {e}")))?;
    let redirect_uri = format!("http://127.0.0.1:{}/callback", addr.port());

    let callback_state = CallbackState {
        cfg: cfg.clone(),
        redirect_uri: redirect_uri.clone(),
        expected_state: oauth_state.clone(),
        code_verifier: code_verifier.clone(),
        session_id: session_id.clone(),
        app_handle: app.clone(),
    };

    let server_handle = tokio::spawn(async move {
        let app = axum::Router::new()
            .route("/callback", axum::routing::get(handle_um_callback))
            .layer(axum::Extension(callback_state));

        let server = axum::serve(listener, app);
        let server = server.with_graceful_shutdown(async {
            let _ = rx.await;
        });

        if let Err(e) = server.await {
            tracing::warn!("本地回调服务器异常退出: {}", e);
        }
    });

    // 保存会话状态
    {
        let mut session = state.um_login_session.lock().await;
        if let Some(prev) = session.server_handle.take() {
            let _ = prev.abort();
        }
        session.session_id = Some(session_id.clone());
        session.user_info = None;
        session.server_handle = Some(server_handle);
        session.shutdown_tx = Some(tx);
    }

    // 构造标准 OAuth 2.1 授权 URL（含 PKCE S256 与 state）
    let login_url =
        agent_team::build_um_authorize_url(&cfg, &redirect_uri, &oauth_state, &code_challenge);

    Ok(UmLoginStartResult {
        session_id,
        login_url,
        qrcode_url: String::new(),
        qr_image_url: String::new(),
        redirect_uri,
        oauth_code: String::new(),
    })
}

#[derive(Clone)]
struct CallbackState {
    cfg: UmOAuthConfig,
    redirect_uri: String,
    expected_state: String,
    code_verifier: String,
    session_id: String,
    app_handle: tauri::AppHandle,
}

/// 事件里的用户载荷：只含身份展示字段，**绝不携带 token 原文**。
pub(crate) fn event_user_payload(cred: &UmCredentials) -> serde_json::Value {
    serde_json::json!({
        "social_uid": cred.openid,
        "nickname": cred.nickname,
        "avatar": cred.avatar,
        "faceimg": cred.avatar,
    })
}

async fn handle_um_callback(
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
    axum::Extension(state): axum::Extension<CallbackState>,
) -> impl axum::response::IntoResponse {
    if let Some(err) = params.get("error").filter(|s| !s.is_empty()) {
        let desc = params.get("error_description").cloned().unwrap_or_default();
        let msg = format!("UM 授权失败: {err} {desc}");
        let _ = state.app_handle.emit("um:login-failed", msg.clone());
        return (axum::http::StatusCode::BAD_REQUEST, msg);
    }

    let code = params.get("code").cloned().unwrap_or_default();
    let recv_state = params.get("state").cloned().unwrap_or_default();

    if code.is_empty() {
        let _ = state.app_handle.emit("um:login-failed", "回调缺少 code");
        return (
            axum::http::StatusCode::BAD_REQUEST,
            "Missing code parameter".to_string(),
        );
    }
    if recv_state != state.expected_state {
        let _ = state
            .app_handle
            .emit("um:login-failed", "state 校验失败（可能为 CSRF 或会话已刷新）");
        return (
            axum::http::StatusCode::BAD_REQUEST,
            "Invalid state parameter".to_string(),
        );
    }

    let client = match agent_team::build_um_http_client() {
        Ok(c) => c,
        Err(e) => {
            let _ = state.app_handle.emit("um:login-failed", e.clone());
            return (axum::http::StatusCode::OK, e);
        }
    };

    let cred = match agent_team::exchange_um_code(
        &client,
        &state.cfg,
        &code,
        &state.code_verifier,
        &state.redirect_uri,
    )
    .await
    {
        Ok(c) => c,
        Err(msg) => {
            let _ = state.app_handle.emit("um:login-failed", msg.clone());
            return (axum::http::StatusCode::OK, msg);
        }
    };

    // 写回启动器共享会话文件：一次登录，启动器 / 下游引擎 / 下次启动的 AW 均复用。
    let root = agent_team::default_launcher_root();
    if let Err(e) = agent_team::save_um_session(&root, &cred) {
        tracing::warn!("写入共享 UM 会话失败（本次登录仍有效）: {e}");
    }

    let _ = state.app_handle.emit(
        "um:login-success",
        serde_json::json!({
            "session_id": state.session_id,
            "state": recv_state,
            "user": event_user_payload(&cred),
            "source": UmCredentialSource::Standalone,
            "hasRefreshToken": cred.refresh_token.is_some(),
        }),
    );
    (axum::http::StatusCode::OK, "登录成功，请返回应用".to_string())
}

/// 用 token 获取 UM 用户信息（OIDC userinfo 端点）
#[tauri::command]
pub async fn get_um_user_info(token: String) -> AppResult<UmUserInfo> {
    let cfg = UmOAuthConfig::from_env().map_err(crate::AppError::Other)?;
    let client = agent_team::build_um_http_client().map_err(crate::AppError::Other)?;
    let (sub, nick, pic) = agent_team::fetch_um_userinfo(&client, &cfg, &token)
        .await
        .map_err(crate::AppError::Other)?;
    Ok(UmUserInfo {
        social_uid: (!sub.is_empty()).then_some(sub),
        user_id: None,
        nickname: (!nick.is_empty()).then_some(nick),
        faceimg: (!pic.is_empty()).then_some(pic.clone()),
        avatar: (!pic.is_empty()).then_some(pic),
        gender: None,
        location: None,
        access_token: Some(token.clone()),
        token: Some(token),
    })
}

/// 取消当前登录会话
#[tauri::command]
pub async fn cancel_um_login(
    state: tauri::State<'_, crate::AppState>,
) -> AppResult<()> {
    let mut session = state.um_login_session.lock().await;
    if let Some(tx) = session.shutdown_tx.take() {
        let _ = tx.send(());
    }
    if let Some(handle) = session.server_handle.take() {
        handle.abort();
    }
    session.session_id = None;
    session.user_info = None;
    Ok(())
}

/// 退出登录：尽力撤销令牌 → 清除共享会话文件 → 取消进行中的登录 → 通知前端。
///
/// 返回是否确实清掉了一个已落盘的共享会话。
#[tauri::command]
pub async fn logout_um(
    state: tauri::State<'_, crate::AppState>,
    app: tauri::AppHandle,
) -> AppResult<bool> {
    let root = agent_team::default_launcher_root();
    // 1) 尽力撤销（网络失败不阻断登出）
    if let (Ok(client), Ok(cfg)) = (
        agent_team::build_um_http_client(),
        UmOAuthConfig::from_env(),
    ) {
        if let Some(cred) = UmCredentials::load_session_raw(&root) {
            agent_team::revoke_um_token(&client, &cfg, &cred.access_token).await;
            if let Some(rt) = cred.refresh_token.as_deref() {
                agent_team::revoke_um_token(&client, &cfg, rt).await;
            }
        }
    }
    // 2) 清除共享会话
    let cleared = agent_team::clear_um_session(&root)
        .map_err(crate::AppError::Other)?;
    // 3) 取消进行中的登录会话
    {
        let mut session = state.um_login_session.lock().await;
        if let Some(tx) = session.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = session.server_handle.take() {
            handle.abort();
        }
        session.session_id = None;
        session.user_info = None;
    }
    let _ = app.emit("um:logout", ());
    Ok(cleared)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cred() -> UmCredentials {
        UmCredentials {
            openid: "um_mock".into(),
            nickname: "模拟用户".into(),
            avatar: "https://img/a.png".into(),
            token: "secret_access_token".into(),
            access_token: "secret_access_token".into(),
            expires_at: Some(9_999_999_999_999),
            refresh_token: Some("secret_refresh_token".into()),
            source: UmCredentialSource::Standalone,
        }
    }

    /// 发给前端的载荷必须只含身份展示字段，绝不能泄露 token / refresh_token
    #[test]
    fn event_payload_never_leaks_tokens() {
        let cred = sample_cred();
        let payload = event_user_payload(&cred);
        assert_eq!(payload["social_uid"], "um_mock");
        assert_eq!(payload["nickname"], "模拟用户");
        assert_eq!(payload["avatar"], "https://img/a.png");
        let raw = payload.to_string();
        assert!(!raw.contains("secret_access_token"), "载荷泄露了 access_token: {raw}");
        assert!(!raw.contains("secret_refresh_token"), "载荷泄露了 refresh_token: {raw}");
        assert!(payload.get("token").is_none());
        assert!(payload.get("access_token").is_none());
    }
}
