//! UM OAuth 2.1 + OIDC 客户端（与启动器 `yunjii_launcher_core::um_sso` 同协议、同会话格式）。
//!
//! 对接入口：云集开放平台 `https://open.yunjii.cn/in` 自助建档（自动落地 UM OAuth 客户端）。
//! 标准端点（OIDC Discovery: `https://open.yunjii.cn/.well-known/openid-configuration`）：
//! - authorize `https://um.yunjii.cn/php/oauth/authorize.php`
//! - token     `https://um.yunjii.cn/php/oauth/token.php`
//! - userinfo  `https://um.yunjii.cn/php/oauth/userinfo.php`
//! - revoke    `https://um.yunjii.cn/php/oauth/revoke.php`
//!
//! 本模块只负责协议：PKCE S256、授权 URL、授权码换令牌、refresh 轮换、userinfo、撤销，
//! 产出 [`UmCredentials`]（可用 `um_credentials::save_session` 写回启动器共享会话文件）。
//! 前端永远只拿 `redacted()` 视图，不回传 token 原文。

use std::time::Duration;

use serde_json::Value;

use crate::um_credentials::{now_ms, UmCredentialSource, UmCredentials};

pub const DEFAULT_AUTHORIZE_URL: &str = "https://um.yunjii.cn/php/oauth/authorize.php";
pub const DEFAULT_TOKEN_URL: &str = "https://um.yunjii.cn/php/oauth/token.php";
pub const DEFAULT_USERINFO_URL: &str = "https://um.yunjii.cn/php/oauth/userinfo.php";
pub const DEFAULT_REVOKE_URL: &str = "https://um.yunjii.cn/php/oauth/revoke.php";
pub const DEFAULT_SCOPE: &str = "openid profile";
/// access_token 缺省有效期（UM 默认 7 天），仅当 token 响应缺 `expires_in` 时兜底。
pub const DEFAULT_EXPIRES_IN_SECS: u64 = 604_800;

/// UM OAuth 客户端配置（由环境变量或测试显式构造）。
#[derive(Debug, Clone)]
pub struct UmOAuthConfig {
    pub authorize_url: String,
    pub token_url: String,
    pub userinfo_url: String,
    pub revoke_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub scope: String,
}

fn env_any(keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Ok(v) = std::env::var(k) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn env_or(keys: &[&str], default: &str) -> String {
    env_any(keys).unwrap_or_else(|| default.to_string())
}

impl UmOAuthConfig {
    /// 从环境变量读取：`UM_CLIENT_ID|UM_APPID`、`UM_CLIENT_SECRET|UM_APPKEY`；
    /// 端点可用 `UM_AUTHORIZE_URL` / `UM_TOKEN_URL` / `UM_USERINFO_URL` / `UM_REVOKE_URL` 覆盖。
    pub fn from_env() -> Result<Self, String> {
        let client_id = env_any(&["UM_CLIENT_ID", "UM_APPID", "um_appid"]).ok_or_else(|| {
            "缺少 UM 凭据：环境变量 UM_CLIENT_ID（或 UM_APPID）未设置。请到 https://open.yunjii.cn/in 建档获取"
                .to_string()
        })?;
        let client_secret =
            env_any(&["UM_CLIENT_SECRET", "UM_APPKEY", "um_appkey"]).ok_or_else(|| {
                "缺少 UM 凭据：环境变量 UM_CLIENT_SECRET（或 UM_APPKEY）未设置。请到 https://open.yunjii.cn/in 建档获取"
                    .to_string()
            })?;
        Ok(Self {
            authorize_url: env_or(&["UM_AUTHORIZE_URL"], DEFAULT_AUTHORIZE_URL),
            token_url: env_or(&["UM_TOKEN_URL"], DEFAULT_TOKEN_URL),
            userinfo_url: env_or(&["UM_USERINFO_URL"], DEFAULT_USERINFO_URL),
            revoke_url: env_or(&["UM_REVOKE_URL"], DEFAULT_REVOKE_URL),
            client_id,
            client_secret,
            scope: env_or(&["UM_SCOPE"], DEFAULT_SCOPE),
        })
    }
}

/// token 端点解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenGrant {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// 毫秒过期时间戳；`expires_in=0` 视为无过期时间（`None`）。
    pub expires_at: Option<u64>,
    pub openid: String,
    pub nickname: String,
    pub avatar: String,
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("构建 HTTP 客户端失败: {e}"))
}

/// 生成 PKCE `code_verifier`（64 位 hex，满足 RFC 7636 43–128 字符 unreserved 要求）。
pub fn generate_code_verifier() -> String {
    format!(
        "{}{}",
        uuid_like_hex(),
        uuid_like_hex()
    )
}

/// 32 位随机 hex（不引入 rand/uuid 依赖：用标准库随机种子 + 进程信息混合）。
fn uuid_like_hex() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::with_capacity(32);
    for i in 0..2u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// PKCE S256：`BASE64URL-NOPAD(SHA256(verifier))`。
pub fn pkce_s256(verifier: &str) -> String {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 构造标准 OAuth 2.1 授权 URL（含 PKCE S256 与 state）。
pub fn build_authorize_url(
    cfg: &UmOAuthConfig,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
) -> String {
    let sep = if cfg.authorize_url.contains('?') { '&' } else { '?' };
    format!(
        "{base}{sep}response_type=code&client_id={cid}&redirect_uri={redir}&state={state}&scope={scope}&code_challenge={chal}&code_challenge_method=S256",
        base = cfg.authorize_url,
        cid = url_encode(&cfg.client_id),
        redir = url_encode(redirect_uri),
        state = url_encode(state),
        scope = url_encode(&cfg.scope),
        chal = url_encode(code_challenge),
    )
}

/// 解析 token 端点响应（兼容 `{code:0, ...}` 信封与标准 OAuth 平铺字段）。
pub fn parse_token_response(json: &Value, now: u64) -> Result<TokenGrant, String> {
    if let Some(c) = json.get("code").and_then(|v| v.as_i64()) {
        if c != 0 {
            let msg = json
                .get("msg")
                .and_then(|v| v.as_str())
                .unwrap_or("token 端点返回错误");
            return Err(format!("{msg} (errcode={c})"));
        }
    }
    if let Some(err) = json.get("error").and_then(|v| v.as_str()) {
        let desc = json
            .get("error_description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return Err(format!("token 端点错误: {err} {desc}").trim().to_string());
    }
    // 信封内的 data 也可能承载令牌字段
    let body = json.get("data").filter(|d| d.get("access_token").is_some()).unwrap_or(json);
    let access_token = body
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "token 响应缺少 access_token".to_string())?
        .to_string();
    let expires_in = body
        .get("expires_in")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_EXPIRES_IN_SECS);
    let expires_at = if expires_in > 0 {
        Some(now + expires_in * 1000)
    } else {
        None
    };
    let refresh_token = body
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);
    let user = body.get("user").cloned().unwrap_or(Value::Null);
    let pick = |keys: &[&str]| -> String {
        for k in keys {
            if let Some(v) = user.get(*k).and_then(|x| x.as_str()) {
                if !v.is_empty() {
                    return v.to_string();
                }
            }
        }
        String::new()
    };
    Ok(TokenGrant {
        access_token,
        refresh_token,
        expires_at,
        openid: pick(&["openid", "sub", "social_uid"]),
        nickname: pick(&["nickname", "name"]),
        avatar: pick(&["avatar", "picture", "faceimg"]),
    })
}

/// 解析 `userinfo` OIDC claims（兼容 `{data:{...}}` 旧信封），返回 `(sub, nickname, picture)`。
pub fn parse_userinfo(json: &Value) -> (String, String, String) {
    let data = json.get("data").unwrap_or(json);
    let get = |keys: &[&str]| -> String {
        for k in keys {
            if let Some(v) = data.get(*k).and_then(|x| x.as_str()) {
                if !v.is_empty() {
                    return v.to_string();
                }
            }
        }
        String::new()
    };
    (
        get(&["sub", "openid", "social_uid"]),
        get(&["nickname", "name", "preferred_username"]),
        get(&["picture", "avatar", "faceimg"]),
    )
}

/// 调 `userinfo` 端点（Bearer access_token）。
pub async fn fetch_userinfo(
    client: &reqwest::Client,
    cfg: &UmOAuthConfig,
    access_token: &str,
) -> Result<(String, String, String), String> {
    let resp = client
        .get(&cfg.userinfo_url)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("请求 userinfo 失败: {e}"))?;
    let status = resp.status();
    let json: Value = resp
        .json()
        .await
        .map_err(|e| format!("解析 userinfo 响应失败 (HTTP {status}): {e}"))?;
    if !status.is_success() {
        return Err(format!("userinfo 返回 HTTP {status}"));
    }
    Ok(parse_userinfo(&json))
}

/// 用授权码换令牌（PKCE verifier 随表单提交），并合并 userinfo 补全身份。
///
/// 返回的凭据 `source` 为 [`UmCredentialSource::Standalone`]；调用方可 `save_session` 写回共享会话。
pub async fn exchange_code(
    client: &reqwest::Client,
    cfg: &UmOAuthConfig,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<UmCredentials, String> {
    let resp = client
        .post(&cfg.token_url)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", cfg.client_id.as_str()),
            ("client_secret", cfg.client_secret.as_str()),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
        ])
        .send()
        .await
        .map_err(|e| format!("请求 token 端点失败: {e}"))?;
    let status = resp.status();
    let json: Value = resp
        .json()
        .await
        .map_err(|e| format!("解析 token 响应失败 (HTTP {status}): {e}"))?;
    let grant = parse_token_response(&json, now_ms())?;

    let (sub, nick, pic) = match fetch_userinfo(client, cfg, &grant.access_token).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("UM userinfo 拉取失败（退回 token.user）: {e}");
            (String::new(), String::new(), String::new())
        }
    };
    let openid = if !grant.openid.is_empty() { grant.openid } else { sub };
    if openid.is_empty() {
        return Err("无法确定 UM 身份：token 响应与 userinfo 均未返回 openid/sub".into());
    }
    Ok(UmCredentials {
        openid,
        nickname: if !grant.nickname.is_empty() { grant.nickname } else { nick },
        avatar: if !grant.avatar.is_empty() { grant.avatar } else { pic },
        token: grant.access_token.clone(),
        access_token: grant.access_token,
        expires_at: grant.expires_at,
        refresh_token: grant.refresh_token,
        source: UmCredentialSource::Standalone,
    })
}

/// 用 `refresh_token` 续期（轮换制：返回新 `refresh_token` 时旧的立即失效）。
pub async fn refresh_credentials(
    client: &reqwest::Client,
    cfg: &UmOAuthConfig,
    current: &UmCredentials,
) -> Result<UmCredentials, String> {
    let rt = current
        .refresh_token
        .clone()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "会话缺少 refresh_token".to_string())?;
    let resp = client
        .post(&cfg.token_url)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", rt.as_str()),
            ("client_id", cfg.client_id.as_str()),
            ("client_secret", cfg.client_secret.as_str()),
        ])
        .send()
        .await
        .map_err(|e| format!("请求 refresh_token 失败: {e}"))?;
    let status = resp.status();
    let json: Value = resp
        .json()
        .await
        .map_err(|e| format!("解析刷新响应失败 (HTTP {status}): {e}"))?;
    let grant = parse_token_response(&json, now_ms())?;
    Ok(current.with_grant(
        grant.access_token,
        // 轮换：新 refresh_token 优先，缺省沿用旧值。
        grant.refresh_token.or(Some(rt)),
        grant.expires_at,
        current.source,
    ))
}

/// 尽力撤销令牌（RFC 7009，失败忽略；退出登录时调用）。
pub async fn revoke_token(client: &reqwest::Client, cfg: &UmOAuthConfig, token: &str) {
    if token.is_empty() {
        return;
    }
    let res = client
        .post(&cfg.revoke_url)
        .form(&[
            ("token", token),
            ("client_id", cfg.client_id.as_str()),
            ("client_secret", cfg.client_secret.as_str()),
        ])
        .send()
        .await;
    if let Err(e) = res {
        tracing::warn!("撤销 UM token 失败（忽略）: {e}");
    }
}

/// 构建默认 HTTP 客户端（给桌面端复用，避免重复配置超时）。
pub fn build_client() -> Result<reqwest::Client, String> {
    http_client()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn test_cfg(port: u16) -> UmOAuthConfig {
        UmOAuthConfig {
            authorize_url: format!("http://127.0.0.1:{port}/authorize"),
            token_url: format!("http://127.0.0.1:{port}/token"),
            userinfo_url: format!("http://127.0.0.1:{port}/userinfo"),
            revoke_url: format!("http://127.0.0.1:{port}/revoke"),
            client_id: "100023".into(),
            client_secret: "secret_x".into(),
            scope: DEFAULT_SCOPE.into(),
        }
    }

    #[test]
    fn pkce_s256_matches_rfc7636_vector() {
        assert_eq!(
            pkce_s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn verifier_is_rfc7636_compliant_and_varied() {
        let a = generate_code_verifier();
        let b = generate_code_verifier();
        assert!(a.len() >= 43 && a.len() <= 128, "len={}", a.len());
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c)));
        assert_ne!(a, b, "两次生成不应相同");
    }

    #[test]
    fn authorize_url_carries_all_oauth_params() {
        let cfg = test_cfg(18080);
        let url = build_authorize_url(
            &cfg,
            "http://127.0.0.1:4567/callback",
            "st_1",
            "chal_1",
        );
        assert!(url.starts_with("http://127.0.0.1:18080/authorize?"), "{url}");
        assert!(url.contains("response_type=code"));
        assert!(url.contains("client_id=100023"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A4567%2Fcallback"));
        assert!(url.contains("state=st_1"));
        assert!(url.contains("scope=openid%20profile"));
        assert!(url.contains("code_challenge=chal_1"));
        assert!(url.contains("code_challenge_method=S256"));
    }

    #[test]
    fn token_response_parsing_covers_success_and_errors() {
        let now = 1_000_000u64;
        let ok = serde_json::json!({
            "code": 0, "msg": "succ",
            "access_token": "at_1", "expires_in": 3600, "refresh_token": "rt_1",
            "user": { "openid": "um_abc", "nickname": "张三", "avatar": "https://a/b.png" }
        });
        let g = parse_token_response(&ok, now).unwrap();
        assert_eq!(g.access_token, "at_1");
        assert_eq!(g.refresh_token.as_deref(), Some("rt_1"));
        assert_eq!(g.expires_at, Some(now + 3_600_000));
        assert_eq!(g.openid, "um_abc");
        assert_eq!(g.nickname, "张三");

        let bad = serde_json::json!({ "error": "invalid_grant", "error_description": "code expired" });
        let err = parse_token_response(&bad, now).unwrap_err();
        assert!(err.contains("invalid_grant"), "{err}");

        let missing = serde_json::json!({ "code": 0 });
        assert!(parse_token_response(&missing, now).is_err());
    }

    /// 本地 mock UM OAuth 服务：真实 HTTP 走完 授权码换令牌 → userinfo → refresh 轮换 → 撤销。
    #[tokio::test]
    async fn oauth_flow_against_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut seen: Vec<String> = Vec::new();
            // 4 次请求：token(authorization_code) → userinfo → token(refresh_token) → revoke
            for _ in 0..4 {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 8192];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                seen.push(req.clone());
                let body = if req.starts_with("POST /token") {
                    if req.contains("grant_type=refresh_token") {
                        assert!(req.contains("refresh_token=rt_1"), "{req}");
                        r#"{"code":0,"msg":"succ","access_token":"at_2","token_type":"Bearer","expires_in":3600,"refresh_token":"rt_2"}"#
                    } else {
                        assert!(req.contains("grant_type=authorization_code"), "{req}");
                        assert!(req.contains("code=code_abc"), "{req}");
                        assert!(req.contains("code_verifier=verifier_xyz"), "{req}");
                        assert!(req.contains("client_id=100023"), "{req}");
                        assert!(req.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A4567%2Fcallback"), "{req}");
                        r#"{"code":0,"msg":"succ","access_token":"at_1","token_type":"Bearer","expires_in":3600,"refresh_token":"rt_1"}"#
                    }
                } else if req.starts_with("GET /userinfo") {
                    assert!(req.to_lowercase().contains("authorization: bearer at_1"), "{req}");
                    r#"{"sub":"um_mock","nickname":"模拟用户","picture":"https://img/a.png"}"#
                } else if req.starts_with("POST /revoke") {
                    assert!(req.contains("token=at_2"), "{req}");
                    r#"{"ok":true}"#
                } else {
                    r#"{}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
            seen
        });

        let cfg = test_cfg(port);
        let client = build_client().unwrap();

        let cred = exchange_code(
            &client,
            &cfg,
            "code_abc",
            "verifier_xyz",
            "http://127.0.0.1:4567/callback",
        )
        .await
        .expect("授权码交换应成功");
        assert_eq!(cred.openid, "um_mock");
        assert_eq!(cred.nickname, "模拟用户");
        assert_eq!(cred.avatar, "https://img/a.png");
        assert_eq!(cred.access_token, "at_1");
        assert_eq!(cred.refresh_token.as_deref(), Some("rt_1"));
        assert!(cred.source == UmCredentialSource::Standalone);
        assert!(cred.is_valid());

        let refreshed = refresh_credentials(&client, &cfg, &cred).await.expect("刷新应成功");
        assert_eq!(refreshed.access_token, "at_2");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("rt_2"));
        assert_eq!(refreshed.openid, "um_mock", "刷新不应丢失身份");

        revoke_token(&client, &cfg, &refreshed.access_token).await;

        let seen = handle.join().unwrap();
        assert_eq!(seen.len(), 4);
    }

    #[tokio::test]
    async fn exchange_reports_error_envelope() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let body = r#"{"code":40001,"msg":"invalid code"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        });
        let cfg = test_cfg(port);
        let client = build_client().unwrap();
        let err = exchange_code(&client, &cfg, "bad", "v", "http://127.0.0.1:4567/callback")
            .await
            .unwrap_err();
        assert!(err.contains("invalid code") && err.contains("40001"), "{err}");
    }
}
