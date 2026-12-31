// 用户认证命令（UM 统一身份系统 · OAuth 2.1 + OIDC）
//
// 对接入口：云集开放平台 https://open.yunjii.cn/in 一键建档（自动落地 UM OAuth 客户端，
// 拿到 appid/appkey），在控制台把本机回调域名 127.0.0.1 加入应用白名单。
// 标准端点（OIDC Discovery: https://open.yunjii.cn/.well-known/openid-configuration）：
//   authorize https://um.yunjii.cn/php/oauth/authorize.php
//   token     https://um.yunjii.cn/php/oauth/token.php
//   userinfo  https://um.yunjii.cn/php/oauth/userinfo.php
//
// 流程（Authorization Code + PKCE S256）：
// 1. 启动本地 127.0.0.1 回调服务器（随机端口）；
// 2. 生成 state + code_verifier，拼授权 URL，返回给前端在系统浏览器打开（UM 授权页可扫码）；
// 3. UM 回跳 /callback?code=&state= → 校验 state → 用 code + code_verifier 换 token → userinfo；
// 4. 发 um:login-success 事件，前端落用户态。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use tauri::Emitter;

use crate::AppResult;

const UM_AUTHORIZE_URL_DEFAULT: &str = "https://um.yunjii.cn/php/oauth/authorize.php";
const UM_TOKEN_URL_DEFAULT: &str = "https://um.yunjii.cn/php/oauth/token.php";
const UM_USERINFO_URL_DEFAULT: &str = "https://um.yunjii.cn/php/oauth/userinfo.php";
const UM_SCOPE_DEFAULT: &str = "openid profile";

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
    let client_id = read_required_env(&["UM_CLIENT_ID", "UM_APPID", "um_appid"], "UM_APPID")?;
    let client_secret =
        read_required_env(&["UM_CLIENT_SECRET", "UM_APPKEY", "um_appkey"], "UM_APPKEY")?;

    let authorize_url = env_or(&["UM_AUTHORIZE_URL"], UM_AUTHORIZE_URL_DEFAULT);
    let token_url = env_or(&["UM_TOKEN_URL"], UM_TOKEN_URL_DEFAULT);
    let userinfo_url = env_or(&["UM_USERINFO_URL"], UM_USERINFO_URL_DEFAULT);
    let scope = env_or(&["UM_SCOPE"], UM_SCOPE_DEFAULT);

    let session_id = uuid::Uuid::new_v4().to_string();
    let oauth_state = uuid::Uuid::new_v4().to_string();
    let code_verifier = generate_code_verifier();
    let code_challenge = pkce_s256(&code_verifier);

    // 启动本地 HTTP 回调服务器
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await
        .map_err(|e| crate::AppError::Other(format!("启动本地回调服务器失败: {e}")))?;
    let addr: SocketAddr = listener.local_addr()
        .map_err(|e| crate::AppError::Other(format!("获取本地地址失败: {e}")))?;
    let redirect_uri = format!("http://127.0.0.1:{}/callback", addr.port());

    let callback_state = CallbackState {
        client_id: client_id.clone(),
        client_secret: client_secret.clone(),
        redirect_uri: redirect_uri.clone(),
        token_url: token_url.clone(),
        userinfo_url: userinfo_url.clone(),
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
    let login_url = build_authorize_url(
        &authorize_url,
        &client_id,
        &redirect_uri,
        &oauth_state,
        &scope,
        &code_challenge,
    );

    Ok(UmLoginStartResult {
        session_id,
        login_url,
        qrcode_url: String::new(),
        qr_image_url: String::new(),
        redirect_uri,
        oauth_code: String::new(),
    })
}

fn env_or(keys: &[&str], default: &str) -> String {
    for k in keys {
        if let Ok(v) = std::env::var(k) {
            let t = v.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    default.to_string()
}

/// 生成 PKCE code_verifier（64 位 hex，满足 RFC 7636 43–128 字符 unreserved 要求）。
fn generate_code_verifier() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// PKCE S256：`BASE64URL-NOPAD(SHA256(verifier))`
fn pkce_s256(verifier: &str) -> String {
    use base64::Engine;
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn build_authorize_url(
    authorize_url: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    scope: &str,
    code_challenge: &str,
) -> String {
    let sep = if authorize_url.contains('?') { '&' } else { '?' };
    format!(
        "{base}{sep}response_type=code&client_id={cid}&redirect_uri={redir}&state={state}&scope={scope}&code_challenge={chal}&code_challenge_method=S256",
        base = authorize_url,
        cid = url_encode(client_id),
        redir = url_encode(redirect_uri),
        state = url_encode(state),
        scope = url_encode(scope),
        chal = url_encode(code_challenge),
    )
}

#[derive(Clone)]
struct CallbackState {
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    token_url: String,
    userinfo_url: String,
    expected_state: String,
    code_verifier: String,
    session_id: String,
    app_handle: tauri::AppHandle,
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

    let client = reqwest::Client::new();
    let token_res = client
        .post(&state.token_url)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("client_id", state.client_id.as_str()),
            ("client_secret", state.client_secret.as_str()),
            ("redirect_uri", state.redirect_uri.as_str()),
            ("code_verifier", state.code_verifier.as_str()),
        ])
        .send()
        .await;

    let token_json: serde_json::Value = match token_res {
        Ok(resp) => match resp.json::<serde_json::Value>().await {
            Ok(j) => j,
            Err(e) => {
                let _ = state
                    .app_handle
                    .emit("um:login-failed", format!("解析 token 响应失败: {e}"));
                return (
                    axum::http::StatusCode::OK,
                    format!("解析 token 响应失败: {e}"),
                );
            }
        },
        Err(e) => {
            let _ = state
                .app_handle
                .emit("um:login-failed", format!("网络错误: {e}"));
            return (axum::http::StatusCode::OK, format!("网络错误: {e}"));
        }
    };

    if token_json.get("code").and_then(|v| v.as_i64()) != Some(0) {
        let msg = token_json
            .get("msg")
            .or_else(|| token_json.get("error"))
            .and_then(|v| v.as_str())
            .unwrap_or("token 端点返回错误")
            .to_string();
        let _ = state.app_handle.emit("um:login-failed", msg.clone());
        return (axum::http::StatusCode::OK, msg);
    }

    let access_token = token_json
        .get("access_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if access_token.is_empty() {
        let _ = state
            .app_handle
            .emit("um:login-failed", "token 响应缺少 access_token");
        return (
            axum::http::StatusCode::OK,
            "token 响应缺少 access_token".to_string(),
        );
    }

    // token 响应里的 user 字段 + userinfo OIDC claims 合并（user 非空优先）
    let token_user = token_json.get("user").cloned().unwrap_or(serde_json::Value::Null);
    let claims = fetch_userinfo(&client, &state.userinfo_url, &access_token).await;

    let pick = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(v) = token_user.get(*k).and_then(|x| x.as_str()) {
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
        for k in keys {
            if let Some(v) = claims.get(*k).and_then(|x| x.as_str()) {
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
        None
    };

    let user = UmUserInfo {
        social_uid: pick(&["openid", "sub", "social_uid"]),
        user_id: token_user
            .get("id")
            .and_then(|v| v.as_u64())
            .or_else(|| claims.get("user_id").and_then(|v| v.as_u64())),
        nickname: pick(&["nickname", "name", "preferred_username"]),
        faceimg: pick(&["avatar", "picture", "faceimg"]),
        avatar: pick(&["avatar", "picture"]),
        gender: pick(&["gender"]),
        location: pick(&["location"]),
        access_token: Some(access_token.clone()),
        token: Some(access_token),
    };

    let _ = state.app_handle.emit("um:login-success", serde_json::json!({
        "session_id": state.session_id,
        "state": recv_state,
        "user": user,
    }));
    (axum::http::StatusCode::OK, "登录成功，请返回应用".to_string())
}

/// 调 userinfo 端点（Bearer），失败返回空对象（退回 token.user 字段）。
async fn fetch_userinfo(client: &reqwest::Client, url: &str, access_token: &str) -> serde_json::Value {
    let res = client
        .get(url)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Accept", "application/json")
        .send()
        .await;
    match res {
        Ok(resp) => resp.json::<serde_json::Value>().await.unwrap_or(serde_json::Value::Null),
        Err(e) => {
            tracing::warn!("拉取 UM userinfo 失败: {}", e);
            serde_json::Value::Null
        }
    }
}

/// 用 token 获取 UM 用户信息（OIDC userinfo 端点）
#[tauri::command]
pub async fn get_um_user_info(token: String) -> AppResult<UmUserInfo> {
    let userinfo_url = env_or(&["UM_USERINFO_URL"], UM_USERINFO_URL_DEFAULT);
    let client = reqwest::Client::new();
    let res = client
        .get(&userinfo_url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| crate::AppError::Other(format!("请求 UM 用户信息失败: {e}")))?;

    if !res.status().is_success() {
        return Err(crate::AppError::Other(format!(
            "UM 用户信息接口返回 HTTP {}",
            res.status()
        )));
    }
    let data: serde_json::Value = res.json().await
        .map_err(|e| crate::AppError::Other(format!("解析 UM 用户信息失败: {e}")))?;
    let data = data.get("data").cloned().unwrap_or(data);

    let s = |k: &str| data.get(k).and_then(|v| v.as_str()).map(String::from);
    Ok(UmUserInfo {
        social_uid: s("sub").or_else(|| s("openid")).or_else(|| s("social_uid")),
        user_id: data.get("user_id").and_then(|v| v.as_u64()),
        nickname: s("nickname").or_else(|| s("name")),
        faceimg: s("picture").or_else(|| s("avatar")),
        avatar: s("picture").or_else(|| s("avatar")),
        gender: s("gender"),
        location: s("location"),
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

/// 读取必需的环境变量（按候选名依次尝试，兼容大小写写法）。
/// 缺失或为空时返回显式错误，不使用任何内置默认值。
fn read_required_env(names: &[&str], label: &str) -> Result<String, crate::AppError> {
    for name in names {
        if let Ok(value) = std::env::var(name) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
    }
    Err(crate::AppError::Other(format!(
        "缺少 UM 凭据：环境变量 {label} 未设置或为空。请到 https://open.yunjii.cn/in 创建应用获取 appid/appkey，并通过启动脚本或系统环境变量注入后再登录"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 凭据缺失时必须是显式失败，而不是回落到内置值或空字符串
    #[test]
    fn missing_env_must_fail_explicitly() {
        // 该变量名在真实环境中不存在，保证测试稳定
        let names = ["AW_TEST_UNSET_APPKEY_A"];
        match read_required_env(&names, "UM_APPKEY") {
            Ok(v) => panic!("缺少环境变量时不应成功，实际返回长度 {}", v.len()),
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("UM_APPKEY"),
                    "错误信息必须指明缺失的变量名，实际: {msg}"
                );
            }
        }
    }

    /// 变量存在时应原样使用（去掉首尾空白），不被默认值覆盖
    #[test]
    fn present_env_is_used() {
        let names = ["AW_TEST_PRESENT_APPKEY_B"];
        std::env::set_var(names[0], "  dummy-value  ");
        let got = read_required_env(&names, "UM_APPKEY");
        std::env::remove_var(names[0]);
        assert_eq!(got.expect("变量已设置时应成功"), "dummy-value");
    }

    /// PKCE S256 对齐 RFC 7636 附录 B 官方向量
    #[test]
    fn pkce_s256_matches_rfc7636_vector() {
        assert_eq!(
            pkce_s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    /// 授权 URL 必须带齐 OAuth 2.1 + PKCE 参数，且 redirect_uri 被正确转义
    #[test]
    fn authorize_url_has_required_oauth_params() {
        let url = build_authorize_url(
            UM_AUTHORIZE_URL_DEFAULT,
            "app_1",
            "http://127.0.0.1:4567/callback",
            "st_1",
            "openid profile",
            "chal_1",
        );
        assert!(url.starts_with("https://um.yunjii.cn/php/oauth/authorize.php?"), "{url}");
        assert!(url.contains("response_type=code"), "{url}");
        assert!(url.contains("client_id=app_1"), "{url}");
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A4567%2Fcallback"), "{url}");
        assert!(url.contains("state=st_1"), "{url}");
        assert!(url.contains("scope=openid%20profile"), "{url}");
        assert!(url.contains("code_challenge=chal_1"), "{url}");
        assert!(url.contains("code_challenge_method=S256"), "{url}");
    }

    /// 生成的 verifier 满足 RFC 7636 长度与字符集要求
    #[test]
    fn generated_verifier_is_rfc7636_compliant() {
        let v = generate_code_verifier();
        assert!(v.len() >= 43 && v.len() <= 128, "len={}", v.len());
        assert!(v.chars().all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c)));
    }
}
