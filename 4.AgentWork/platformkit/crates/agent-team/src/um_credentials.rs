//! UM 登录凭据接入（消费云集启动器的 SSO 会话，不重复造登录体系）。
//!
//! 启动器 `yunjii_launcher_core::um_sso` 已完成 UM 回跳登录，并把有效会话以两种形态交给本地模块：
//! 1. **环境变量注入**（模块由启动器拉起时，`process::launch_once` 自动注入 `MAYHUB_UM_*`）；
//! 2. **会话文件**（`<root>/.launcher-user.json`，`YUNJII_COMFY_ROOT` 可覆盖根，默认 `~/.yunjii/comfyui`）。
//!
//! 本模块按「env 优先、文件兜底」解析凭据，并提供：
//! - [`UmCredentials::redacted`]：不含 token 的脱敏视图，供桌面诊断 / 设置页展示；
//! - [`UmCredentials::inject_env`]：显式向下游执行器 / 工具子进程透传 `MAYHUB_UM_*`。
//!
//! 安全边界：凭据只在本机进程内流转；前端与启动诊断永远只拿脱敏视图。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 凭据来源（用于排障：确认 AW 是经启动器拉起还是独立读取会话文件）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum UmCredentialSource {
    /// 启动器在 spawn 时注入的 `MAYHUB_UM_*` 环境变量。
    LauncherEnv,
    /// 本机启动器会话文件 `<root>/.launcher-user.json`。
    LauncherSession,
    /// AW 独立完成 OAuth 2.1 登录（结果同样会写回 `<root>/.launcher-user.json` 共享）。
    Standalone,
}

/// 脱敏 UM 身份视图（可安全传给前端与启动诊断文件）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UmIdentityView {
    /// UM 身份锚点（UM sub / 微信 openid 同源）。
    pub openid: String,
    /// 昵称。
    pub nickname: String,
    /// 头像 URL。
    pub avatar: String,
    /// 毫秒过期时间戳；`None` 视为长期有效。
    pub expires_at: Option<u64>,
    /// 是否持有用户级 token（不回传原文）。
    pub has_token: bool,
    /// 是否持有 access token（不回传原文）。
    pub has_access_token: bool,
    /// 凭据来源。
    pub source: UmCredentialSource,
}

/// 完整 UM 凭据（仅后端进程可见，禁止直接序列化给前端）。
#[derive(Debug, Clone)]
pub struct UmCredentials {
    /// UM 身份锚点。
    pub openid: String,
    /// 昵称。
    pub nickname: String,
    /// 头像 URL。
    pub avatar: String,
    /// UM 用户级凭证。
    pub token: String,
    /// UM access token（可为空）。
    pub access_token: String,
    /// 毫秒过期时间戳。
    pub expires_at: Option<u64>,
    /// OAuth 2.1 refresh_token（轮换制；仅内存与共享会话文件持有，绝不回传前端）。
    pub refresh_token: Option<String>,
    /// 凭据来源。
    pub source: UmCredentialSource,
}

impl UmCredentials {
    /// 是否有效：身份与 token 非空，且未过期。
    pub fn is_valid(&self) -> bool {
        if self.openid.trim().is_empty() || self.token.trim().is_empty() {
            return false;
        }
        match self.expires_at {
            Some(exp) => exp > now_ms(),
            None => true,
        }
    }

    /// 是否需要刷新：持有 `refresh_token` 且过期时间落入 `skew_ms` 窗口内（含已过期）。
    /// 无 `expires_at` 的旧版长期凭据不刷新。
    pub fn needs_refresh(&self, skew_ms: u64) -> bool {
        if self.refresh_token.as_deref().unwrap_or("").is_empty() {
            return false;
        }
        match self.expires_at {
            Some(exp) => exp <= now_ms().saturating_add(skew_ms),
            None => false,
        }
    }

    /// 保留身份、替换令牌三元组（授权码交换 / 刷新后构造新凭据）。
    pub fn with_grant(
        &self,
        access_token: String,
        refresh_token: Option<String>,
        expires_at: Option<u64>,
        source: UmCredentialSource,
    ) -> Self {
        Self {
            openid: self.openid.clone(),
            nickname: self.nickname.clone(),
            avatar: self.avatar.clone(),
            token: access_token.clone(),
            access_token,
            expires_at,
            refresh_token,
            source,
        }
    }

    /// 生成不含 token 的脱敏视图。
    pub fn redacted(&self) -> UmIdentityView {
        UmIdentityView {
            openid: self.openid.clone(),
            nickname: self.nickname.clone(),
            avatar: self.avatar.clone(),
            expires_at: self.expires_at,
            has_token: !self.token.trim().is_empty(),
            has_access_token: !self.access_token.trim().is_empty(),
            source: self.source,
        }
    }

    /// 把凭据显式注入下游环境变量映射（键名与启动器 `inject_mayhub_um_env_with` 完全一致）。
    pub fn inject_env(&self, env: &mut HashMap<String, String>) {
        if !self.is_valid() {
            return;
        }
        env.insert("MAYHUB_UM_SUB".into(), self.openid.clone());
        if !self.nickname.is_empty() {
            env.insert("MAYHUB_UM_NAME".into(), self.nickname.clone());
        }
        if !self.avatar.is_empty() {
            env.insert("MAYHUB_UM_PICTURE".into(), self.avatar.clone());
        }
        env.insert("MAYHUB_UM_TOKEN".into(), self.token.clone());
        if !self.access_token.is_empty() {
            env.insert("MAYHUB_UM_ACCESS_TOKEN".into(), self.access_token.clone());
        }
        if let Some(exp) = self.expires_at {
            env.insert("MAYHUB_UM_EXPIRES".into(), exp.to_string());
        }
    }

    /// 从环境变量映射解析（纯函数，便于测试）。缺身份 / token / 已过期返回 `None`。
    pub fn from_env_map(env: &HashMap<String, String>) -> Option<Self> {
        let get = |k: &str| env.get(k).map(|s| s.trim().to_string()).unwrap_or_default();
        let expires_at = get("MAYHUB_UM_EXPIRES").parse::<u64>().ok();
        let c = Self {
            openid: get("MAYHUB_UM_SUB"),
            nickname: get("MAYHUB_UM_NAME"),
            avatar: get("MAYHUB_UM_PICTURE"),
            token: get("MAYHUB_UM_TOKEN"),
            access_token: get("MAYHUB_UM_ACCESS_TOKEN"),
            expires_at,
            refresh_token: None,
            source: UmCredentialSource::LauncherEnv,
        };
        c.is_valid().then_some(c)
    }

    /// 从当前进程环境变量解析。
    pub fn from_env() -> Option<Self> {
        let env: HashMap<String, String> = std::env::vars().collect();
        Self::from_env_map(&env)
    }

    /// 读取启动器会话文件 `<root>/.launcher-user.json`（不做有效性过滤）。
    ///
    /// 供「过期但持 refresh_token → 续期」路径使用；文件缺失 / 损坏返回 `None`。
    pub fn load_session_raw(root: &Path) -> Option<Self> {
        let path = session_file_path(root);
        let text = std::fs::read_to_string(path).ok()?;
        let u: LauncherSessionUser = serde_json::from_str(&text).ok()?;
        Some(Self {
            openid: u.openid.trim().to_string(),
            nickname: u.nickname,
            avatar: u.avatar,
            token: u.token,
            access_token: u.access_token,
            expires_at: u.expires_at,
            refresh_token: u.refresh_token,
            source: UmCredentialSource::LauncherSession,
        })
    }

    /// 从启动器会话文件 `<root>/.launcher-user.json` 解析。
    /// 文件缺失 / 损坏 / 已过期均返回 `None`，绝不阻断 AW 启动。
    pub fn from_session_file(root: &Path) -> Option<Self> {
        Self::load_session_raw(root).filter(Self::is_valid)
    }

    /// 按「env > 会话文件」解析凭据。
    ///
    /// `root` 传 `None` 时使用启动器默认根（`YUNJII_COMFY_ROOT` 或 `~/.yunjii/comfyui`）。
    pub fn resolve(root: Option<&Path>) -> Option<Self> {
        if let Some(c) = Self::from_env() {
            return Some(c);
        }
        let path = root.map(Path::to_path_buf).unwrap_or_else(default_launcher_root);
        Self::from_session_file(&path)
    }
}

/// 启动器 `.launcher-user.json` 的结构（字段与 `um_sso::LauncherUser` 同构，snake_case）。
#[derive(Debug, Clone, Deserialize, Serialize)]
struct LauncherSessionUser {
    openid: String,
    #[serde(default)]
    nickname: String,
    #[serde(default)]
    avatar: String,
    token: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
}

/// 启动器会话文件路径：`<root>/.launcher-user.json`。
pub fn session_file_path(root: &Path) -> PathBuf {
    root.join(".launcher-user.json")
}

/// 把凭据写入共享会话文件 `<root>/.launcher-user.json`（与启动器同格式、原子替换）。
///
/// 这样 AW 独立登录后，启动器 `/auth/me`、下游引擎与下次启动的 AW 都能读到同一会话。
pub fn save_session(root: &Path, cred: &UmCredentials) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|e| format!("创建会话目录失败: {e}"))?;
    let path = session_file_path(root);
    let raw = LauncherSessionUser {
        openid: cred.openid.clone(),
        nickname: cred.nickname.clone(),
        avatar: cred.avatar.clone(),
        token: cred.token.clone(),
        access_token: cred.access_token.clone(),
        expires_at: cred.expires_at,
        refresh_token: cred.refresh_token.clone(),
    };
    let body = serde_json::to_string_pretty(&raw)
        .map_err(|e| format!("序列化会话失败: {e}"))?;
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    std::fs::write(&tmp, &body).map_err(|e| format!("写临时会话文件失败: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        // Windows 上目标文件被占用时 rename 可能失败，退化为直接写入。
        std::fs::write(&path, &body).map_err(|_| format!("写入会话文件失败: {e}"))?;
    }
    Ok(())
}

/// 清除共享会话文件（退出登录）；文件不存在不算错误。
pub fn clear_session(root: &Path) -> Result<bool, String> {
    let path = session_file_path(root);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("清除会话文件失败: {e}")),
    }
}

/// 启动器默认数据根：`YUNJII_COMFY_ROOT` 或 `~/.yunjii/comfyui`（与 `yunjii_launcher_core::instance::default_root` 对齐）。
pub fn default_launcher_root() -> PathBuf {
    if let Some(v) = std::env::var_os("YUNJII_COMFY_ROOT") {
        return PathBuf::from(v);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .unwrap_or_else(|| ".".into());
    Path::new(&home).join(".yunjii").join("comfyui")
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn future_ms() -> u64 {
        now_ms() + 3_600_000
    }

    #[test]
    fn env_map_parses_and_injects_full_set() {
        let mut env = HashMap::new();
        env.insert("MAYHUB_UM_SUB".into(), "o44abc".into());
        env.insert("MAYHUB_UM_NAME".into(), "小明".into());
        env.insert("MAYHUB_UM_PICTURE".into(), "https://img/a.png".into());
        env.insert("MAYHUB_UM_TOKEN".into(), "tkn".into());
        env.insert("MAYHUB_UM_ACCESS_TOKEN".into(), "at".into());
        env.insert("MAYHUB_UM_EXPIRES".into(), future_ms().to_string());

        let c = UmCredentials::from_env_map(&env).expect("应解析出有效凭据");
        assert_eq!(c.source, UmCredentialSource::LauncherEnv);
        assert!(c.is_valid());

        let view = c.redacted();
        assert_eq!(view.openid, "o44abc");
        assert_eq!(view.nickname, "小明");
        assert!(view.has_token && view.has_access_token);
        let view_json = serde_json::to_string(&view).unwrap();
        assert!(!view_json.contains("tkn"), "脱敏视图不得含 token 原文");

        let mut downstream = HashMap::new();
        c.inject_env(&mut downstream);
        assert_eq!(downstream.get("MAYHUB_UM_SUB").map(String::as_str), Some("o44abc"));
        assert_eq!(downstream.get("MAYHUB_UM_TOKEN").map(String::as_str), Some("tkn"));
        assert_eq!(downstream.get("MAYHUB_UM_ACCESS_TOKEN").map(String::as_str), Some("at"));
    }

    #[test]
    fn expired_env_is_rejected() {
        let mut env = HashMap::new();
        env.insert("MAYHUB_UM_SUB".into(), "o44".into());
        env.insert("MAYHUB_UM_TOKEN".into(), "tk".into());
        env.insert("MAYHUB_UM_EXPIRES".into(), "1".into());
        assert!(UmCredentials::from_env_map(&env).is_none());
    }

    #[test]
    fn session_file_roundtrip_and_invalid_cases() {
        let tmp = std::env::temp_dir().join(format!("aw-um-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&tmp).unwrap();
        let p = session_file_path(&tmp);

        // 缺失 → None
        assert!(UmCredentials::from_session_file(&tmp).is_none());

        // 有效会话
        std::fs::write(
            &p,
            serde_json::json!({
                "openid": "o44file", "nickname": "文件用户", "avatar": "a",
                "token": "tkf", "access_token": "atf", "expires_at": future_ms()
            })
            .to_string(),
        )
        .unwrap();
        let c = UmCredentials::from_session_file(&tmp).expect("应读出");
        assert_eq!(c.openid, "o44file");
        assert_eq!(c.source, UmCredentialSource::LauncherSession);
        assert_eq!(c.redacted().nickname, "文件用户");

        // 过期会话 → None
        std::fs::write(
            &p,
            serde_json::json!({"openid": "o44old", "token": "tk", "expires_at": 1}).to_string(),
        )
        .unwrap();
        assert!(UmCredentials::from_session_file(&tmp).is_none());

        // 坏 JSON → None（不崩）
        std::fs::write(&p, "{broken").unwrap();
        assert!(UmCredentials::from_session_file(&tmp).is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn save_session_roundtrip_keeps_refresh_token_and_clear_works() {
        let tmp = std::env::temp_dir().join(format!(
            "aw-um-save-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let cred = UmCredentials {
            openid: "o44save".into(),
            nickname: "落盘用户".into(),
            avatar: "https://a/b.png".into(),
            token: "at_1".into(),
            access_token: "at_1".into(),
            expires_at: Some(future_ms()),
            refresh_token: Some("rt_1".into()),
            source: UmCredentialSource::Standalone,
        };
        save_session(&tmp, &cred).expect("应写入成功");

        // 字段名与启动器 LauncherUser 同构（snake_case）
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(session_file_path(&tmp)).unwrap()).unwrap();
        assert_eq!(raw["openid"], "o44save");
        assert_eq!(raw["access_token"], "at_1");
        assert_eq!(raw["refresh_token"], "rt_1");

        let back = UmCredentials::from_session_file(&tmp).expect("应读回有效会话");
        assert_eq!(back.openid, "o44save");
        assert_eq!(back.refresh_token.as_deref(), Some("rt_1"));
        assert_eq!(back.source, UmCredentialSource::LauncherSession);
        assert!(!back.needs_refresh(60_000), "未过期不应触发刷新");

        // 过期但持 refresh_token：load_session_raw 能读回，needs_refresh 为真
        let expired = UmCredentials {
            expires_at: Some(now_ms().saturating_sub(1)),
            ..cred.clone()
        };
        save_session(&tmp, &expired).unwrap();
        assert!(UmCredentials::from_session_file(&tmp).is_none(), "过期不应算有效");
        let raw_expired = UmCredentials::load_session_raw(&tmp).expect("过期会话仍可读原始凭据");
        assert!(raw_expired.needs_refresh(60_000));
        assert_eq!(raw_expired.refresh_token.as_deref(), Some("rt_1"));

        // 清除 → 不再存在；重复清除幂等
        assert!(clear_session(&tmp).unwrap());
        assert!(!clear_session(&tmp).unwrap());
        assert!(UmCredentials::load_session_raw(&tmp).is_none());

        // 无 refresh_token 的凭据不触发刷新
        let legacy = UmCredentials { refresh_token: None, ..cred };
        assert!(!legacy.needs_refresh(60_000));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
